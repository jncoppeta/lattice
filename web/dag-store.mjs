/**
 * Lattice Ultra-Light Live Task DAG Store (`web/dag-store.mjs`)
 *
 * Designed for:
 *  - 0ms perceived latency: 100% synchronous in-memory mutations (~0.02ms),
 *    immediate WS push callbacks, non-blocking debounced atomic persistence.
 *  - Maximum agent token efficiency: 1-line shorthand declaration
 *    (`schema:DB schema,api:Routes>schema@Core,tests>api+ui`), atomic batch updates
 *    (`done:schema,start:api@Core`), automatic active-DAG inference (zero IDs needed),
 *    and compact `ready` next-step calculation returned on every transition.
 *  - Strict DAG guarantees: instant cycle detection with exact cycle path,
 *    automatic topological layer assignment, and ready/blocked propagation.
 */

import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const VALID_STATES = new Set(['pending', 'running', 'done', 'failed', 'skipped'])

export function defaultDagFile() {
	const dataDir =
		process.env.LATTICE_DATA_DIR ||
		path.join(process.env.XDG_DATA_HOME || path.join(os.homedir(), '.local', 'share'), 'lattice')
	return path.join(dataDir, 'dag-state.json')
}

/**
 * Parse ultra-compact inline node spec:
 *   "schema:DB schema, api:Auth routes>schema@Core, ui>schema, tests:Run suite>api+ui"
 * Also accepts an array of node objects `{ id, title?, deps?, owner?, state?, note? }`.
 */
export function parseNodesSpec(raw) {
	if (Array.isArray(raw)) {
		return raw.map((n, idx) => {
			if (typeof n === 'string') return parseSingleNodeToken(n, idx)
			const id = String(n?.id || `n${idx + 1}`).trim()
			if (!id) throw new Error(`node #${idx + 1} requires an id`)
			const deps = Array.isArray(n.deps)
				? n.deps.map((d) => String(d).trim()).filter(Boolean)
				: typeof n.deps === 'string'
					? n.deps.split(/[+,|\s]+/).map((d) => d.trim()).filter(Boolean)
					: []
			return {
				id,
				title: String(n.title || n.label || id).trim(),
				deps: Array.from(new Set(deps)),
				owner: String(n.owner || '').trim(),
				state: VALID_STATES.has(String(n.state || '').toLowerCase())
					? String(n.state).toLowerCase()
					: 'pending',
				note: String(n.note || '').trim()
			}
		})
	}
	const text = String(raw || '').trim()
	if (!text) return []
	if (text.startsWith('[')) {
		const parsed = JSON.parse(text)
		return parseNodesSpec(parsed)
	}
	const tokens = text
		.split(/[,;\n]+/)
		.map((s) => s.trim())
		.filter(Boolean)
	return tokens.map((tok, idx) => parseSingleNodeToken(tok, idx))
}

function parseSingleNodeToken(token, idx) {
	let rest = String(token || '').trim()
	if (!rest) throw new Error(`empty node spec at position ${idx + 1}`)

	// Extract optional trailing @owner
	let owner = ''
	const atIdx = rest.lastIndexOf('@')
	if (atIdx > 0) {
		const maybeOwner = rest.slice(atIdx + 1).trim()
		if (maybeOwner && !maybeOwner.includes(' ') && !maybeOwner.includes('>')) {
			owner = maybeOwner
			rest = rest.slice(0, atIdx).trim()
		}
	}

	// Extract optional >dep1+dep2 (or <-dep1+dep2)
	let deps = []
	const gtIdx = rest.indexOf('>')
	const arrIdx = gtIdx === -1 ? rest.indexOf('<-') : -1
	if (gtIdx !== -1) {
		const depPart = rest.slice(gtIdx + 1).trim()
		rest = rest.slice(0, gtIdx).trim()
		deps = depPart
			.split(/[+|\s]+/)
			.map((s) => s.trim())
			.filter(Boolean)
	} else if (arrIdx !== -1) {
		const depPart = rest.slice(arrIdx + 2).trim()
		rest = rest.slice(0, arrIdx).trim()
		deps = depPart
			.split(/[+|\s]+/)
			.map((s) => s.trim())
			.filter(Boolean)
	}

	// Extract id[:Title]
	let id = rest
	let title = ''
	const colonIdx = rest.indexOf(':')
	if (colonIdx !== -1) {
		id = rest.slice(0, colonIdx).trim()
		title = rest.slice(colonIdx + 1).trim()
	}
	id = id.replace(/\s+/g, '-')
	if (!id) throw new Error(`missing node id in "${token}"`)
	return {
		id,
		title: title || id,
		deps: Array.from(new Set(deps)),
		owner,
		state: 'pending',
		note: ''
	}
}

/**
 * Parse ultra-compact batch transitions:
 *   "done:schema=3 files, start:api@Core, start:ui@UI, fail:lint=2 errs"
 */
export function parseBatchOps(raw) {
	if (Array.isArray(raw)) {
		return raw.map((op) => ({
			action: normalizeStateAction(op.action || op.state),
			node: String(op.node || op.id || '').trim(),
			owner: op.owner !== undefined ? String(op.owner).trim() : undefined,
			note: op.note !== undefined ? String(op.note).trim() : undefined
		}))
	}
	const text = String(raw || '').trim()
	if (!text) return []
	if (text.startsWith('[')) return parseBatchOps(JSON.parse(text))
	return text
		.split(/[,;\n]+/)
		.map((s) => s.trim())
		.filter(Boolean)
		.map((tok) => {
			const colon = tok.indexOf(':')
			if (colon === -1) {
				throw new Error(`invalid batch op "${tok}" (expected action:node[@owner][=note])`)
			}
			const action = normalizeStateAction(tok.slice(0, colon).trim())
			let rest = tok.slice(colon + 1).trim()
			let note
			const eq = rest.indexOf('=')
			if (eq !== -1) {
				note = rest.slice(eq + 1).trim()
				rest = rest.slice(0, eq).trim()
			}
			let owner
			const at = rest.lastIndexOf('@')
			if (at > 0) {
				owner = rest.slice(at + 1).trim()
				rest = rest.slice(0, at).trim()
			}
			if (!rest) throw new Error(`missing node id in batch op "${tok}"`)
			return { action, node: rest, owner, note }
		})
}

export function normalizeStateAction(raw) {
	const s = String(raw || '').trim().toLowerCase()
	if (s === 'start' || s === 'run' || s === 'running' || s === 'claim' || s === 'active') return 'running'
	if (s === 'done' || s === 'ok' || s === 'complete' || s === 'completed' || s === 'pass') return 'done'
	if (s === 'fail' || s === 'failed' || s === 'err' || s === 'error') return 'failed'
	if (s === 'skip' || s === 'skipped') return 'skipped'
	if (s === 'pending' || s === 'reset' || s === 'todo' || s === 'reopen') return 'pending'
	if (s === 'note' || s === 'log') return 'note'
	throw new Error(`unknown dag state/action "${raw}" (use start|done|fail|skip|pending|note)`)
}

/**
 * Validate DAG acyclicity, verify dependencies exist, and compute topological layers.
 * Throws descriptive errors with exact cycle paths (`a -> b -> a`).
 */
export function validateAndLayoutDag(nodes) {
	const byId = new Map()
	for (const n of nodes) {
		if (byId.has(n.id)) throw new Error(`duplicate node id "${n.id}"`)
		byId.set(n.id, n)
	}
	for (const n of nodes) {
		for (const d of n.deps || []) {
			if (!byId.has(d)) {
				throw new Error(`node "${n.id}" depends on unknown node "${d}"`)
			}
			if (d === n.id) {
				throw new Error(`cycle detected: ${n.id} -> ${n.id}`)
			}
		}
	}

	// DFS cycle detection + longest-path topological layer calculation
	const color = new Map() // 0=unvisited, 1=visiting, 2=done
	const stack = []
	const layers = new Map()

	function visit(id) {
		const c = color.get(id) || 0
		if (c === 2) return layers.get(id) || 0
		if (c === 1) {
			const idx = stack.indexOf(id)
			const cycle = [...stack.slice(idx), id].join(' -> ')
			throw new Error(`cycle detected: ${cycle}`)
		}
		color.set(id, 1)
		stack.push(id)
		const node = byId.get(id)
		let maxDepLayer = -1
		for (const d of node.deps || []) {
			const dl = visit(d)
			if (dl > maxDepLayer) maxDepLayer = dl
		}
		stack.pop()
		color.set(id, 2)
		const myLayer = maxDepLayer + 1
		layers.set(id, myLayer)
		return myLayer
	}

	for (const n of nodes) {
		visit(n.id)
	}
	for (const n of nodes) {
		n.layer = layers.get(n.id) || 0
	}
	return nodes
}

export function computeDagDerived(dag) {
	const byId = new Map((dag.nodes || []).map((n) => [n.id, n]))
	const ready = []
	const running = []
	const done = []
	const failed = []
	const blocked = []

	for (const n of dag.nodes || []) {
		const depStates = (n.deps || []).map((d) => byId.get(d)?.state || 'pending')
		const allDepsDone = depStates.every((st) => st === 'done' || st === 'skipped')
		const anyDepFailed = depStates.some((st) => st === 'failed')
		n.ready = n.state === 'pending' && allDepsDone
		n.blocked = n.state === 'pending' && !allDepsDone
		n.blocked_by_failure = n.state === 'pending' && anyDepFailed
		if (n.ready) ready.push(n.id)
		if (n.state === 'running') running.push(n.id)
		if (n.state === 'done' || n.state === 'skipped') done.push(n.id)
		if (n.state === 'failed') failed.push(n.id)
		if (n.blocked) blocked.push(n.id)
	}

	const total = (dag.nodes || []).length
	const doneCount = done.length
	let state = 'pending'
	if (total > 0 && doneCount === total) state = 'done'
	else if (failed.length > 0 && running.length === 0) state = 'failed'
	else if (running.length > 0 || doneCount > 0) state = 'running'

	dag.state = state
	dag.done_count = doneCount
	dag.total = total
	dag.pct = total > 0 ? Math.round((doneCount / total) * 100) : 0
	dag.ready = ready
	dag.running = running
	dag.failed = failed
	return dag
}

export function formatDagCompact(dag) {
	if (!dag) return 'No active DAG.'
	const sym = (n) => {
		if (n.state === 'done') return '✓'
		if (n.state === 'skipped') return '–'
		if (n.state === 'failed') return '✗'
		if (n.state === 'running') return '●'
		if (n.ready) return '▸'
		return '○'
	}
	const readyStr = dag.ready?.length ? ` ready:${dag.ready.join(',')}` : ''
	const failStr = dag.failed?.length ? ` fail:${dag.failed.join(',')}` : ''
	const lines = [`${dag.id} "${dag.name}" [${dag.done_count}/${dag.total} ${dag.pct}% ${dag.state}]${readyStr}${failStr}`]
	const sorted = [...(dag.nodes || [])].sort((a, b) => (a.layer || 0) - (b.layer || 0))
	for (const n of sorted) {
		const dep = n.deps?.length ? ` >${n.deps.join('+')}` : ''
		const own = n.owner ? ` @${n.owner}` : ''
		const title = n.title && n.title !== n.id ? ` — ${n.title}` : ''
		const note = n.note ? ` [${n.note}]` : ''
		const dur = n.duration_ms ? ` (${n.duration_ms}ms)` : ''
		lines.push(`  ${sym(n)} ${n.id}${dep}${own}${title}${note}${dur}`)
	}
	return lines.join('\n')
}

export function createDagStore({ filePath = defaultDagFile(), onChange = null } = {}) {
	/** @type {Map<string, any>} */
	const dags = new Map()
	let nextSeq = 1
	let rev = 0
	let saveTimer = null

	// Hydrate persisted DAGs on boot
	try {
		if (filePath && fs.existsSync(filePath)) {
			const parsed = JSON.parse(fs.readFileSync(filePath, 'utf8'))
			if (Array.isArray(parsed?.dags)) {
				for (const d of parsed.dags) {
					if (!d?.id) continue
					const m = String(d.id).match(/^d(\d+)$/)
					if (m) nextSeq = Math.max(nextSeq, Number(m[1]) + 1)
					validateAndLayoutDag(d.nodes || [])
					computeDagDerived(d)
					dags.set(d.id, d)
				}
			}
			if (Number.isInteger(parsed?.rev)) rev = parsed.rev
		}
	} catch {
		/* start fresh if state file corrupt/missing */
	}

	function schedulePersist() {
		if (!filePath) return
		if (saveTimer) return
		saveTimer = setTimeout(() => {
			saveTimer = null
			try {
				const dir = path.dirname(filePath)
				fs.mkdirSync(dir, { recursive: true })
				const tmp = `${filePath}.tmp.${process.pid}`
				const payload = JSON.stringify({
					version: 1,
					rev,
					dags: Array.from(dags.values())
				})
				fs.writeFileSync(tmp, payload, 'utf8')
				fs.renameSync(tmp, filePath)
			} catch {
				/* ignore persist errors in read-only test envs */
			}
		}, 35)
		saveTimer.unref?.()
	}

	function flushPersistSync() {
		if (saveTimer) {
			clearTimeout(saveTimer)
			saveTimer = null
		}
		if (!filePath) return
		try {
			fs.mkdirSync(path.dirname(filePath), { recursive: true })
			const tmp = `${filePath}.tmp.${process.pid}`
			fs.writeFileSync(tmp, JSON.stringify({ version: 1, rev, dags: Array.from(dags.values()) }), 'utf8')
			fs.renameSync(tmp, filePath)
		} catch {
			/* ignore */
		}
	}

	function emitChange(eventKind, dag) {
		rev += 1
		schedulePersist()
		try {
			onChange?.({
				rev,
				event: eventKind,
				dag: dag ? cloneDag(dag) : null,
				dags: listSnapshots()
			})
		} catch {
			/* ignore listener errors */
		}
	}

	function cloneDag(d) {
		return {
			...d,
			ready: [...(d.ready || [])],
			running: [...(d.running || [])],
			failed: [...(d.failed || [])],
			nodes: (d.nodes || []).map((n) => ({ ...n, deps: [...(n.deps || [])] }))
		}
	}

	function compactReply(d, extra = {}) {
		return {
			id: d.id,
			name: d.name,
			state: d.state,
			done: d.done_count,
			total: d.total,
			pct: d.pct,
			ready: [...d.ready],
			running: [...d.running],
			...(d.failed.length > 0 ? { failed: [...d.failed] } : {}),
			rev,
			...extra
		}
	}

	function resolveDag(dagId = '', { workspaceId = '' } = {}) {
		const q = String(dagId || '').trim()
		if (q) {
			if (dags.has(q)) return dags.get(q)
			const ql = q.toLowerCase()
			for (const d of dags.values()) {
				if (d.id.toLowerCase() === ql || (d.name || '').toLowerCase() === ql) return d
			}
			for (const d of dags.values()) {
				if ((d.name || '').toLowerCase().includes(ql)) return d
			}
			throw new Error(`unknown dag "${q}"`)
		}
		const all = Array.from(dags.values())
		if (all.length === 0) return null
		// Prefer most recently updated active DAG in caller's workspace
		if (workspaceId) {
			const wsMatches = all
				.filter((d) => d.workspace_id === workspaceId)
				.sort((a, b) => (b.updated_at || 0) - (a.updated_at || 0))
			const wsActive = wsMatches.find((d) => d.state !== 'done') || wsMatches[0]
			if (wsActive) return wsActive
		}
		all.sort((a, b) => (b.updated_at || 0) - (a.updated_at || 0))
		return all.find((d) => d.state !== 'done') || all[0]
	}

	function resolveNode(dag, rawNode) {
		const q = String(rawNode || '').trim()
		if (!q) throw new Error('node id is required')
		const exact = dag.nodes.find((n) => n.id === q)
		if (exact) return exact
		const ql = q.toLowerCase()
		const ci = dag.nodes.find((n) => n.id.toLowerCase() === ql)
		if (ci) return ci
		const prefix = dag.nodes.filter((n) => n.id.toLowerCase().startsWith(ql))
		if (prefix.length === 1) return prefix[0]
		const sub = dag.nodes.filter(
			(n) => n.id.toLowerCase().includes(ql) || (n.title || '').toLowerCase().includes(ql)
		)
		if (sub.length === 1) return sub[0]
		const ids = dag.nodes.map((n) => n.id).join(', ')
		throw new Error(`unknown node "${q}" in dag ${dag.id} (nodes: ${ids})`)
	}

	function createDag({ name = 'Task DAG', nodes = [], workspace_id = '', id = '' } = {}) {
		const parsedNodes = parseNodesSpec(nodes).map((n) => ({
			...n,
			layer: 0,
			started_at: n.state === 'running' ? Date.now() : null,
			finished_at: n.state === 'done' || n.state === 'failed' ? Date.now() : null,
			duration_ms: null
		}))
		validateAndLayoutDag(parsedNodes)
		const dagId = String(id || '').trim() || `d${nextSeq++}`
		if (dags.has(dagId)) {
			// Replace existing DAG of same explicit id
		}
		const now = Date.now()
		const dag = {
			id: dagId,
			name: String(name || dagId).trim(),
			workspace_id: String(workspace_id || '').trim(),
			created_at: now,
			updated_at: now,
			nodes: parsedNodes
		}
		computeDagDerived(dag)
		dags.set(dag.id, dag)
		emitChange('dag_created', dag)
		return compactReply(dag)
	}

	function addNodes({ dag_id = '', workspace_id = '', nodes = [] } = {}) {
		const dag = resolveDag(dag_id, { workspaceId: workspace_id })
		if (!dag) throw new Error('no active dag — create one with `lattice dag new "<name>" --nodes "..."`')
		const incoming = parseNodesSpec(nodes).map((n) => ({
			...n,
			layer: 0,
			started_at: null,
			finished_at: null,
			duration_ms: null
		}))
		const candidate = [...dag.nodes.map((n) => ({ ...n })), ...incoming]
		validateAndLayoutDag(candidate)
		dag.nodes = candidate
		dag.updated_at = Date.now()
		computeDagDerived(dag)
		emitChange('dag_nodes_added', dag)
		return compactReply(dag, { added: incoming.map((n) => n.id) })
	}

	function applyTransition(dag, { action, node: nodeRef, owner, note }) {
		const n = resolveNode(dag, nodeRef)
		const now = Date.now()
		const normalized = normalizeStateAction(action)
		if (owner !== undefined && owner !== null && String(owner).trim() !== '') n.owner = String(owner).trim()
		if (note !== undefined && note !== null && String(note).trim() !== '') n.note = String(note).trim()
		if (normalized !== 'note') {
			n.state = normalized
			if (normalized === 'running') {
				if (!n.started_at) n.started_at = now
				n.finished_at = null
				n.duration_ms = null
			} else if (normalized === 'done' || normalized === 'failed' || normalized === 'skipped') {
				if (!n.started_at) n.started_at = now
				n.finished_at = now
				n.duration_ms = Math.max(0, now - n.started_at)
			} else if (normalized === 'pending') {
				n.started_at = null
				n.finished_at = null
				n.duration_ms = null
			}
		}
		return n
	}

	function setNodeState({ dag_id = '', workspace_id = '', node = '', action = '', owner, note } = {}) {
		const dag = resolveDag(dag_id, { workspaceId: workspace_id })
		if (!dag) throw new Error('no active dag')
		const updated = applyTransition(dag, { action, node, owner, note })
		dag.updated_at = Date.now()
		computeDagDerived(dag)
		emitChange('dag_node_updated', dag)
		return compactReply(dag, { node: updated.id, node_state: updated.state })
	}

	function applyBatch({ dag_id = '', workspace_id = '', ops = [] } = {}) {
		const dag = resolveDag(dag_id, { workspaceId: workspace_id })
		if (!dag) throw new Error('no active dag')
		const parsed = parseBatchOps(ops)
		if (parsed.length === 0) throw new Error('batch requires at least one op')
		// Pre-validate all targets & actions before mutating
		for (const op of parsed) {
			resolveNode(dag, op.node)
			normalizeStateAction(op.action)
		}
		const changed = []
		for (const op of parsed) {
			const updated = applyTransition(dag, op)
			changed.push(`${updated.id}:${updated.state}`)
		}
		dag.updated_at = Date.now()
		computeDagDerived(dag)
		emitChange('dag_batch_updated', dag)
		return compactReply(dag, { applied: changed })
	}

	function removeDag({ dag_id = '', workspace_id = '', all = false } = {}) {
		if (all) {
			const count = dags.size
			dags.clear()
			emitChange('dag_cleared', null)
			return { ok: true, removed: count, rev }
		}
		const dag = resolveDag(dag_id, { workspaceId: workspace_id })
		if (!dag) return { ok: true, removed: 0, rev }
		dags.delete(dag.id)
		emitChange('dag_removed', null)
		return { ok: true, id: dag.id, removed: 1, rev }
	}

	function listSnapshots() {
		return Array.from(dags.values())
			.sort((a, b) => (b.updated_at || 0) - (a.updated_at || 0))
			.map(cloneDag)
	}

	function getStatus({ dag_id = '', workspace_id = '' } = {}) {
		const dag = resolveDag(dag_id, { workspaceId: workspace_id })
		if (!dag) return { rev, dag: null, dags: listSnapshots(), text: 'No active DAG.' }
		const snap = cloneDag(dag)
		return { rev, dag: snap, text: formatDagCompact(snap) }
	}

	function getReady({ dag_id = '', workspace_id = '' } = {}) {
		const dag = resolveDag(dag_id, { workspaceId: workspace_id })
		if (!dag) return { rev, id: null, ready: [] }
		return { rev, id: dag.id, state: dag.state, done: dag.done_count, total: dag.total, ready: [...dag.ready] }
	}

	return {
		createDag,
		addNodes,
		setNodeState,
		applyBatch,
		removeDag,
		getStatus,
		getReady,
		listSnapshots,
		flushPersistSync,
		getRev: () => rev
	}
}
