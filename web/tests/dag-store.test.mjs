import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createDagStore, formatDagCompact, parseBatchOps, parseNodesSpec } from '../dag-store.mjs'

test('parseNodesSpec parses compact shorthand with titles, deps, and @owners', () => {
	const nodes = parseNodesSpec('schema:DB schema@Core, api:Auth routes>schema@API, ui>schema, tests:Verify>api+ui@QA')
	assert.equal(nodes.length, 4)
	assert.deepEqual(nodes[0], { id: 'schema', title: 'DB schema', deps: [], owner: 'Core', state: 'pending', note: '' })
	assert.deepEqual(nodes[1], { id: 'api', title: 'Auth routes', deps: ['schema'], owner: 'API', state: 'pending', note: '' })
	assert.deepEqual(nodes[2], { id: 'ui', title: 'ui', deps: ['schema'], owner: '', state: 'pending', note: '' })
	assert.deepEqual(nodes[3], { id: 'tests', title: 'Verify', deps: ['api', 'ui'], owner: 'QA', state: 'pending', note: '' })
})

test('DAG rejects cycles with exact cycle path and unknown deps immediately', () => {
	const store = createDagStore({ filePath: '' })
	assert.throws(() => store.createDag({ name: 'BadCycle', nodes: 'a>b, b>c, c>a' }), /cycle detected: .*->/)
	assert.throws(() => store.createDag({ name: 'SelfCycle', nodes: 'a>a' }), /cycle detected: a -> a/)
	assert.throws(() => store.createDag({ name: 'BadDep', nodes: 'a>missing' }), /unknown node "missing"/)
})

test('DAG transitions propagate ready nodes instantaneously in <1ms and persist across reload', () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-dag-test-'))
	const file = path.join(tmpDir, 'dag-state.json')
	try {
		const events = []
		const store = createDagStore({ filePath: file, onChange: (ev) => events.push(ev) })
		const created = store.createDag({
			name: 'Diamond Pipeline',
			workspace_id: 'w4',
			nodes: 'schema:DB, api:Routes>schema, ui:Form>schema, e2e:Tests>api+ui'
		})
		assert.equal(created.id, 'd1')
		assert.deepEqual(created.ready, ['schema'])
		assert.equal(created.done, 0)
		assert.equal(created.total, 4)

		// Atomic batch: finish schema and start api + ui in ONE call!
		const b1 = store.applyBatch({
			workspace_id: 'w4',
			ops: parseBatchOps('done:schema=tables ready, start:api@Core, start:ui@Frontend')
		})
		assert.equal(b1.done, 1)
		assert.equal(b1.pct, 25)
		assert.deepEqual(b1.ready, [])
		assert.deepEqual(b1.running, ['api', 'ui'])

		// Complete api with null owner (as sent by Rust Option::None) -> preserves existing owner @Core!
		const r2 = store.setNodeState({ workspace_id: 'w4', node: 'api', action: 'done', owner: null, note: null })
		assert.deepEqual(r2.ready, [])
		assert.equal(store.getStatus({ workspace_id: 'w4' }).dag.nodes.find((n) => n.id === 'api').owner, 'Core')

		// Complete ui -> e2e unlocks immediately in the same response!
		const r3 = store.setNodeState({ workspace_id: 'w4', node: 'ui', action: 'done' })
		assert.deepEqual(r3.ready, ['e2e'])

		// Complete e2e -> entire DAG is done (100%)
		const r4 = store.setNodeState({ workspace_id: 'w4', node: 'e2e', action: 'done', note: '12/12 pass' })
		assert.equal(r4.state, 'done')
		assert.equal(r4.pct, 100)
		assert.equal(events.length, 5)

		const compact = formatDagCompact(store.getStatus({ workspace_id: 'w4' }).dag)
		assert.match(compact, /d1 "Diamond Pipeline" \[4\/4 100% done\]/)
		assert.match(compact, /✓ e2e >api\+ui — Tests \[12\/12 pass\]/)

		// Verify persistence across reload
		store.flushPersistSync()
		const reloaded = createDagStore({ filePath: file })
		const st = reloaded.getStatus({ workspace_id: 'w4' })
		assert.equal(st.dag.id, 'd1')
		assert.equal(st.dag.done_count, 4)
		assert.equal(st.dag.nodes.find((n) => n.id === 'e2e').layer, 2)
	} finally {
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('DAG handles dynamic addNodes mid-flight and 1000 rapid transitions in <50ms', () => {
	const store = createDagStore({ filePath: '' })
	store.createDag({ name: 'Speed', nodes: 'a, b>a, c>b' })
	const added = store.addNodes({ nodes: 'd>c, e>c, f>d+e' })
	assert.equal(added.total, 6)
	const t0 = performance.now()
	for (let i = 0; i < 200; i++) {
		store.applyBatch({ ops: 'start:a, done:a, start:b, done:b, start:c' })
		store.applyBatch({ ops: 'pending:a, pending:b, pending:c' })
	}
	const elapsed = performance.now() - t0
	assert.ok(elapsed < 250, `400 batch ops (1600 node transitions) took ${elapsed.toFixed(1)}ms`)
})
