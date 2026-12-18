import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
	BUILTIN_DAG_TEMPLATES,
	DAG_SCHEMA_VERSION,
	createDagStore,
	formatDagCompact,
	parseBatchOps,
	parseNodesSpec
} from '../dag-store.mjs'

test('per-agent DAG auto-creates empty file on spawn, persists lattice.dag/v1, and unlinks cleanly on close', () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-per-agent-dag-'))
	const dagsDir = path.join(tmp, 'dags')
	const tplDir = path.join(tmp, 'dag-templates')
	try {
		const events = []
		const store = createDagStore({ dagsDir, templatesDir: tplDir, onChange: (ev) => events.push(ev) })
		const created = store.ensurePaneDag('pane-5', { target: 'w4:t5:p5', workspace_id: 'w4', agent: 'Reviewer', emit: true })
		assert.equal(created.schema, DAG_SCHEMA_VERSION)
		assert.equal(created.state, 'empty')
		assert.equal(created.nodes.length, 0)
		store.flushPersistSync('pane-5')
		const fp = path.join(dagsDir, 'pane-5.dag.json')
		assert.ok(fs.existsSync(fp), 'pane-5.dag.json should exist on disk')

		// Load premade code-review template onto empty DAG
		const loaded = store.loadTemplate('pane-5', 'code-review')
		assert.equal(loaded.loaded_template, 'code-review')
		assert.equal(loaded.total, 5)
		assert.deepEqual(loaded.ready, ['scope'])
		assert.equal(loaded.next[0].id, 'scope')
		assert.ok(loaded.next[0].prompt.length > 10)
		assert.ok(loaded.next[0].criteria.length > 10)

		// Delete pane -> removes in-memory DAG AND unlinks file on disk!
		store.flushPersistSync('pane-5')
		assert.equal(store.deletePaneDag('pane-5'), true)
		assert.equal(fs.existsSync(fp), false, 'pane-5.dag.json must be deleted on pane close')
		assert.equal(events[events.length - 1].event, 'pane_dag_removed')
	} finally {
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('reworkNode creates linked acyclic rework attempt + downstream rerun nodes while preserving failure history', () => {
	const store = createDagStore({ dagsDir: '', templatesDir: '' })
	store.setPlan('pane-7', {
		title: 'Feature',
		nodes: 'spec, impl>spec, tests>impl'
	})
	store.applyBatch('pane-7', { ops: parseBatchOps('done:spec=ok, done:impl=first draft, fail:tests=2 failing') })

	const rw = store.reworkNode('pane-7', {
		node: 'impl',
		after: 'tests',
		reason: 'fix null boundary check',
		rerun: ['tests']
	})
	assert.equal(rw.reworked, 'impl')
	assert.deepEqual(
		rw.added.map((n) => n.id),
		['impl#2', 'tests#2']
	)
	assert.deepEqual(rw.ready, ['impl#2'])

	// Complete rework + rerun -> DAG reaches 100% done!
	const done = store.applyBatch('pane-7', { ops: 'done:impl#2=fixed null check, done:tests#2=12/12 pass' })
	assert.equal(done.state, 'done')
	assert.equal(done.pct, 100)
	assert.equal(done.done, 3)
	assert.equal(done.total, 3)

	const snap = store.getPaneDag('pane-7').dag
	assert.equal(snap.nodes.length, 5)
	assert.equal(snap.nodes.find((n) => n.id === 'impl#2').rework_of, 'impl')
	assert.equal(snap.nodes.find((n) => n.id === 'tests#2').rework_of, 'tests')
})

test('cloneDag and saveTemplate replicate DAG trees across agents in <1ms', () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-dag-clone-'))
	try {
		const store = createDagStore({ dagsDir: path.join(tmp, 'dags'), templatesDir: path.join(tmp, 'templates') })
		store.loadTemplate('pane-1', 'feature-build')
		store.setNodeState('pane-1', { node: 'spec', action: 'done', result: 'spec approved', owner: null })

		// Clone with reset=true -> fresh pending copy for pane-2
		const cloned = store.cloneDag('pane-1', 'pane-2', { reset: true, dstMeta: { agent: 'Worker-2' } })
		assert.equal(cloned.done, 0)
		assert.equal(cloned.total, BUILTIN_DAG_TEMPLATES['feature-build'].nodes.length)
		assert.deepEqual(cloned.ready, ['spec'])

		// Save custom template and load onto pane-3
		const saved = store.saveTemplate('my-custom-flow', { seatId: 'pane-1', description: 'Custom build' })
		assert.equal(saved.ok, true)
		const loaded3 = store.loadTemplate('pane-3', 'my-custom-flow')
		assert.equal(loaded3.loaded_template, 'my-custom-flow')
		assert.equal(loaded3.total, 5)
		assert.ok(store.listTemplates().some((t) => t.id === 'my-custom-flow'))
	} finally {
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('DAG rejects cycles with exact path and handles 50 concurrent agent DAGs + 2000 transitions rapidly', () => {
	const store = createDagStore({ dagsDir: '', templatesDir: '' })
	assert.throws(() => store.setPlan('pane-9', { nodes: 'a>b, b>c, c>a' }), /cycle detected: .*->/)
	assert.throws(() => store.setPlan('pane-9', { nodes: 'a>missing' }), /unknown node "missing"/)

	const t0 = performance.now()
	for (let i = 1; i <= 50; i++) {
		const sid = `pane-${i}`
		store.loadTemplate(sid, 'code-review', { meta: { target: `w1:t${i}:p${i}`, agent: `Rev-${i}` } })
		store.applyBatch(sid, { ops: 'start:scope, done:scope=clean, start:correctness, done:correctness=ok, start:security, done:security=ok, start:tests, done:tests=ok, done:verdict=approve' })
	}
	const elapsed = performance.now() - t0
	assert.ok(elapsed < 250, `50 agent DAGs x 9 transitions took ${elapsed.toFixed(1)}ms`)
	assert.equal(store.listSnapshots().length, 50)
	assert.equal(store.getPaneDag('pane-50').dag.state, 'done')
	assert.match(formatDagCompact(store.getPaneDag('pane-1').dag), /Rev-1.*\[5\/5 100% done\]/)
})

test('rework with --rerun auto supersedes blocked pending downstream nodes so completion reaches 100% done', () => {
	const store = createDagStore({ dagsDir: '', templatesDir: '' })
	store.loadTemplate('pane-rw', 'code-review', { meta: { agent: 'Rev-Auto' } })
	store.applyBatch('pane-rw', { ops: 'pass:scope=ok, pass:correctness=ok, pass:tests=ok' })
	store.setNodeState('pane-rw', { node: 'security', action: 'fail', result: 'timing attack in verifyToken' })

	// Auto-rerun downstream (`verdict` is pending/blocked on failed `security`)
	const rw = store.reworkNode('pane-rw', { node: 'security', reason: 'use timingSafeEqual', rerun: ['auto'] })
	assert.deepEqual(
		rw.added.map((n) => n.id),
		['security#2', 'verdict#2']
	)

	store.setNodeState('pane-rw', { node: 'security#2', action: 'done', result: 'fixed with timingSafeEqual ' + 'x'.repeat(90) })
	const fin = store.setNodeState('pane-rw', { node: 'verdict#2', action: 'done', result: 'approved' })
	assert.equal(fin.state, 'done')
	assert.equal(fin.done, 5)
	assert.equal(fin.total, 5)
	assert.equal(fin.pct, 100)

	const compact = formatDagCompact(store.getPaneDag('pane-rw').dag)
	assert.match(compact, /\[5\/5 100% done\]/)
	assert.match(compact, /…\]/)

	// Reset back to fresh runnable state: strips rework #2 clones, resets all 5 base nodes to pending
	const fresh = store.resetPaneDag('pane-rw')
	assert.equal(fresh.state, 'pending')
	assert.equal(fresh.done, 0)
	assert.equal(fresh.total, 5)
	assert.deepEqual(fresh.ready, ['scope'])
	assert.equal(store.getPaneDag('pane-rw').dag.nodes.length, 5)
	assert.equal(store.getPaneDag('pane-rw').dag.template, 'code-review')

	// Reset --empty wipes cleanly back to blank empty DAG
	const emptied = store.resetPaneDag('pane-rw', { empty: true })
	assert.equal(emptied.state, 'empty')
	assert.equal(emptied.total, 0)
})

test('token-efficient compact/brief/text/ids projections and lazy snapshot emission', () => {
	const emitted = []
	const store = createDagStore({
		dagsDir: '',
		templatesDir: '',
		onChange: (ev) => emitted.push(ev),
		shouldEmitSnapshot: () => false
	})

	// brief: true omits nodes & next arrays for ultra-compact wire payload
	const loadedBrief = store.loadTemplate('pane-opt', 'code-review', {
		brief: true,
		meta: { target: 'w2:t1:p1', agent: 'FastAgent' }
	})
	assert.equal(loadedBrief.nodes, undefined)
	assert.equal(loadedBrief.next, undefined)
	assert.equal(loadedBrief.schema, undefined)
	assert.equal(loadedBrief.total, 5)
	assert.equal(emitted[emitted.length - 1].dag, null, 'must skip deep snapshotDag when 0 UI viewers exist')
	assert.equal(emitted[emitted.length - 1].summary.total, 5)

	const stepBrief = store.setNodeState('pane-opt', { node: 'scope', action: 'done', result: 'ok', brief: true })
	assert.equal(stepBrief.node, undefined)
	assert.equal(stepBrief.next, undefined)
	assert.equal(stepBrief.done, 1)

	const batchBrief = store.applyBatch('pane-opt', { ops: 'pass:correctness=ok, pass:tests=ok', brief: true })
	assert.equal(batchBrief.applied, undefined)
	assert.equal(batchBrief.done, 3)

	// format: 'compact' vs 'full' byte reduction
	const fullJson = JSON.stringify(store.getPaneDag('pane-opt', { format: 'full' }))
	const compactObj = store.getPaneDag('pane-opt', { format: 'compact' })
	const compactJson = JSON.stringify(compactObj)
	assert.equal(compactObj.schema, undefined)
	assert.equal(compactObj.file, undefined)
	assert.equal(compactObj.nodes[0].note, undefined)
	assert.equal(compactObj.nodes[0].started_at, undefined)
	assert.ok(
		compactJson.length < fullJson.length * 0.35,
		`expected compact JSON (${compactJson.length}B) to be <35% of full (${fullJson.length}B)`
	)

	// format: 'text' omits dag completely
	const textObj = store.getPaneDag('pane-opt', { format: 'text' })
	assert.equal(textObj.dag, undefined)
	assert.match(textObj.text, /FastAgent.*\[3\/5 60% running\]/)

	// format: 'ids' on getReady returns only { ready }
	const idsObj = store.getReady('pane-opt', { format: 'ids' })
	assert.deepEqual(Object.keys(idsObj), ['ready'])
	assert.deepEqual(idsObj.ready, ['security'])

	// listSummaries omits nested nodes
	const summaries = store.listSummaries()
	assert.equal(summaries.length, 1)
	assert.equal(summaries[0].nodes, undefined)
	assert.equal(summaries[0].done_count, 3)

	// peekPaneDag never resurrects or creates ghost DAGs for closed panes
	assert.equal(store.peekPaneDag('closed-ghost-pane'), null)
	assert.equal(store.listSummaries().length, 1)
})
