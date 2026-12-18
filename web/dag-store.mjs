/**
 * Lattice Per-Agent 0ms Live Task DAG Store (`web/dag-store.mjs`)
 *
 * Schema: `lattice.dag/v1`
 * Standardized per-agent file location:
 *   `<LATTICE_DATA_DIR>/dags/<seat_id>.dag.json`
 *   (default: `~/.local/share/lattice/dags/<seat_id>.dag.json`)
 * Standardized templates directory:
 *   `<LATTICE_DATA_DIR>/dag-templates/<template_id>.dag.json`
 *
 * Architecture:
 *  - 1:1 binding: every pane/agent automatically gets an empty DAG on creation
 *    and its DAG + `.dag.json` file are automatically removed when the pane closes.
 *  - 0ms hot-path: synchronous in-memory Map mutations (~0.02ms), immediate WS push
 *    callbacks (`pane_dag_update` / `pane_dag_removed`), non-blocking debounced
 *    atomic disk writes (write tmp -> rename).
 *  - First-class rework: `reworkNode()` appends linked `<id>#2` attempts with
 *    `rework_of` provenance + optional downstream `--rerun` clones while preserving
 *    strict DAG acyclicity and full historical results.
 *  - Premade templates (`code-review`, `feature-build`, `bug-triage`, `security-audit`,
 *    `release-verify`) + custom templates + instant agent-to-agent `cloneDag()`.
 */

import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

export const DAG_SCHEMA_VERSION = 'lattice.dag/v1'
const VALID_STATES = new Set(['pending', 'running', 'done', 'failed', 'skipped'])

export function defaultLatticeDataDir() {
	return (
		process.env.LATTICE_DATA_DIR ||
		path.join(process.env.XDG_DATA_HOME || path.join(os.homedir(), '.local', 'share'), 'lattice')
	)
}

export function defaultDagsDir() {
	return path.join(defaultLatticeDataDir(), 'dags')
}

export function defaultDagTemplatesDir() {
	return path.join(defaultLatticeDataDir(), 'dag-templates')
}

export function sanitizeSeatKey(seatId) {
	return String(seatId || '')
		.trim()
		.replace(/[^a-zA-Z0-9._-]/g, '_')
}

/**
 * Built-in premade DAG templates with per-node instructions (`prompt`) and
 * explicit pass/fail verification checks (`criteria`).
 */
export const BUILTIN_DAG_TEMPLATES = {
	'code-review': {
		id: 'code-review',
		title: 'Code Review',
		description: 'Structured multi-pass code review: scope -> correctness, security, tests -> final verdict.',
		nodes: [
			{
				id: 'scope',
				title: 'Inspect diff & scope',
				deps: [],
				prompt: 'Inspect git diff/changed files; list modified modules, public API changes, and high-risk areas.',
				criteria: 'All changed files mapped with clear risk summary and scope check.'
			},
			{
				id: 'correctness',
				title: 'Logic & edge cases',
				deps: ['scope'],
				prompt: 'Trace control flow, error handling, concurrency/races, null/boundary cases, and regressions.',
				criteria: 'Zero unaddressed correctness bugs or every defect documented with file:line + repro.'
			},
			{
				id: 'security',
				title: 'Security & input safety',
				deps: ['scope'],
				prompt: 'Check auth/permissions, injection/path traversal, secret exposure, and resource limits.',
				criteria: 'No high/critical security issues or every finding logged with concrete remediation.'
			},
			{
				id: 'tests',
				title: 'Verify tests & build',
				deps: ['scope'],
				prompt: 'Run relevant unit/integration test suites and build/typecheck; verify new behavior is covered.',
				criteria: 'Tests and build pass cleanly, or failing cases recorded with exact output.'
			},
			{
				id: 'verdict',
				title: 'Review verdict & actions',
				deps: ['correctness', 'security', 'tests'],
				prompt: 'Synthesize findings into approve / request-changes with prioritized actionable items.',
				criteria: 'Clear pass/fail verdict with concise summary of findings and required fixes.'
			}
		]
	},
	'feature-build': {
		id: 'feature-build',
		title: 'Feature Build',
		description: 'End-to-end feature delivery: spec -> design -> impl + docs -> verify -> review.',
		nodes: [
			{
				id: 'spec',
				title: 'Clarify requirements',
				deps: [],
				prompt: 'Read task spec and existing code; enumerate acceptance criteria and constraints.',
				criteria: 'Unambiguous requirement checklist and target file list recorded.'
			},
			{
				id: 'design',
				title: 'Design interfaces & data',
				deps: ['spec'],
				prompt: 'Define module boundaries, data schema, and edge-case handling before writing code.',
				criteria: 'Design aligns with repo conventions and covers failure modes.'
			},
			{
				id: 'impl',
				title: 'Implement feature',
				deps: ['design'],
				prompt: 'Write clean, minimal, well-structured implementation matching the design.',
				criteria: 'Code compiles/builds cleanly with zero dead code or debug leftovers.'
			},
			{
				id: 'tests',
				title: 'Write & run tests',
				deps: ['impl'],
				prompt: 'Add focused unit/E2E tests covering happy paths and edge cases; execute test suite.',
				criteria: 'All new and existing tests pass with 0 failures.'
			},
			{
				id: 'verify',
				title: 'Final verification',
				deps: ['tests'],
				prompt: 'Verify git diff, lint/build health, and acceptance criteria end-to-end.',
				criteria: 'Every acceptance criterion verified against real execution output.'
			}
		]
	},
	'bug-triage': {
		id: 'bug-triage',
		title: 'Bug Triage & Fix',
		description: 'Disciplined bug fix workflow: reproduce -> root cause -> minimal fix -> regression test.',
		nodes: [
			{
				id: 'repro',
				title: 'Reproduce failure',
				deps: [],
				prompt: 'Create a deterministic minimal reproduction and capture exact failing output/logs.',
				criteria: 'Failure reliably reproduced before modifying production code.'
			},
			{
				id: 'root-cause',
				title: 'Isolate root cause',
				deps: ['repro'],
				prompt: 'Trace execution to the true underlying defect rather than masking symptoms.',
				criteria: 'Exact root cause mechanism identified at file:line level.'
			},
			{
				id: 'fix',
				title: 'Apply minimal fix',
				deps: ['root-cause'],
				prompt: 'Implement targeted fix addressing root cause without unintended side effects.',
				criteria: 'Original reproduction now passes cleanly.'
			},
			{
				id: 'regression',
				title: 'Regression test & suite',
				deps: ['fix'],
				prompt: 'Add automated test that fails without the fix and passes with it; run full test suite.',
				criteria: 'Regression test passes and full suite remains green.'
			}
		]
	},
	'security-audit': {
		id: 'security-audit',
		title: 'Security Audit',
		description: 'Parallel security assessment: attack surface -> auth, injection, deps -> report.',
		nodes: [
			{
				id: 'surface',
				title: 'Map attack surface',
				deps: [],
				prompt: 'Enumerate entrypoints, sockets, HTTP routes, file I/O, and trust boundaries.',
				criteria: 'All external and privilege boundaries cataloged.'
			},
			{
				id: 'auth',
				title: 'Auth & access control',
				deps: ['surface'],
				prompt: 'Audit authentication, token handling, session isolation, and privilege checks.',
				criteria: 'Auth boundaries verified or weaknesses documented with PoC.'
			},
			{
				id: 'injection',
				title: 'Injection & path safety',
				deps: ['surface'],
				prompt: 'Audit command execution, path traversal, zip-slip, XSS, and untrusted input parsing.',
				criteria: 'All untrusted sinks validated/escaped or defects documented.'
			},
			{
				id: 'deps',
				title: 'Dependency & CVE check',
				deps: ['surface'],
				prompt: 'Inspect lockfiles and dependencies for known vulnerabilities or unsafe configs.',
				criteria: 'Dependency posture verified with zero unaddressed high/critical CVEs.'
			},
			{
				id: 'report',
				title: 'Audit report & fixes',
				deps: ['auth', 'injection', 'deps'],
				prompt: 'Compile severity-ranked findings and verify remediations.',
				criteria: 'Actionable report delivered with pass/fail posture.'
			}
		]
	},
	'release-verify': {
		id: 'release-verify',
		title: 'Release Verification',
		description: 'Pre-ship release checklist: build -> unit + e2e -> live health check.',
		nodes: [
			{
				id: 'build',
				title: 'Production build',
				deps: [],
				prompt: 'Run clean release build for all targets and confirm zero compile errors.',
				criteria: 'All release artifacts build cleanly.'
			},
			{
				id: 'unit',
				title: 'Unit test suite',
				deps: ['build'],
				prompt: 'Execute full unit test suites across all packages.',
				criteria: '100% unit tests passing with 0 skipped regressions.'
			},
			{
				id: 'e2e',
				title: 'End-to-end smoke',
				deps: ['build'],
				prompt: 'Run end-to-end live workflows covering critical user paths.',
				criteria: 'All E2E assertions pass with zero runtime errors.'
			},
			{
				id: 'health',
				title: 'Service health check',
				deps: ['unit', 'e2e'],
				prompt: 'Verify live endpoints, daemon ping, and clean workspace state.',
				criteria: 'Health endpoints return 200 OK and daemon ping succeeds.'
			}
		]
	}
}

/**
 * Parse ultra-compact inline node spec OR structured JSON array:
 *   "scope:Inspect diff, impl:Build>scope, tests:Verify>impl"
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
			const stateRaw = String(n.state || '').toLowerCase()
			return {
				id,
				title: String(n.title || n.label || id).trim(),
				deps: Array.from(new Set(deps)),
				owner: String(n.owner || '').trim(),
				state: VALID_STATES.has(stateRaw) ? stateRaw : 'pending',
				prompt: String(n.prompt || '').trim(),
				criteria: String(n.criteria || '').trim(),
				result: String(n.result || n.note || '').trim(),
				note: String(n.note || n.result || '').trim(),
				attempt: Math.max(1, Number(n.attempt) || 1),
				rework_of: n.rework_of ? String(n.rework_of).trim() : null
			}
		})
	}
	const text = String(raw || '').trim()
	if (!text) return []
	if (text.startsWith('[')) {
		return parseNodesSpec(JSON.parse(text))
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
		prompt: '',
		criteria: '',
		result: '',
		note: '',
		attempt: 1,
		rework_of: null
	}
}

export function normalizeStateAction(raw) {
	const s = String(raw || '').trim().toLowerCase()
	if (s === 'start' || s === 'run' || s === 'running' || s === 'claim' || s === 'active') return 'running'
	if (s === 'done' || s === 'ok' || s === 'pass' || s === 'passed' || s === 'complete' || s === 'completed') return 'done'
	if (s === 'fail' || s === 'failed' || s === 'err' || s === 'error') return 'failed'
	if (s === 'skip' || s === 'skipped') return 'skipped'
	if (s === 'pending' || s === 'reset' || s === 'todo' || s === 'reopen') return 'pending'
	if (s === 'note' || s === 'result' || s === 'log') return 'note'
	throw new Error(`unknown dag action "${raw}" (use start|done|fail|skip|pending|note)`)
}

export function parseBatchOps(raw) {
	if (Array.isArray(raw)) {
		return raw.map((op) => ({
			action: normalizeStateAction(op.action || op.state),
			node: String(op.node || op.id || '').trim(),
			owner: op.owner !== undefined && op.owner !== null ? String(op.owner).trim() : undefined,
			note: op.note !== undefined && op.note !== null ? String(op.note).trim() : undefined,
			result: op.result !== undefined && op.result !== null ? String(op.result).trim() : undefined
		}))
	}
	const text = String(raw || '').trim()
	if (!text) return []
	if (text.startsWith('[')) return parseBatchOps(JSON.parse(text))
	// Smart split: only break on `,` / `;` / newline when followed by a valid `<action>:` token,
	// so commas and semicolons inside result text (`done:scope=a, b; c,done:tests=ok`) never break batching!
	const tokens = text
		.split(/(?:[,;]\s*|\n+)(?=(?:start|run|running|claim|active|done|ok|pass|passed|complete|completed|fail|failed|err|error|skip|skipped|pending|reset|todo|reopen|note|result|log)\s*:)/i)
		.map((s) => s.trim())
		.filter(Boolean)
	return tokens
		.map((tok) => {
			const colon = tok.indexOf(':')
			if (colon === -1) {
				throw new Error(`invalid batch op "${tok}" (expected action:node[@owner][=result])`)
			}
			const action = normalizeStateAction(tok.slice(0, colon).trim())
			let rest = tok.slice(colon + 1).trim()
			let result
			const eq = rest.indexOf('=')
			if (eq !== -1) {
				result = rest.slice(eq + 1).trim()
				rest = rest.slice(0, eq).trim()
			}
			let owner
			const at = rest.lastIndexOf('@')
			if (at > 0) {
				owner = rest.slice(at + 1).trim()
				rest = rest.slice(0, at).trim()
			}
			if (!rest) throw new Error(`missing node id in batch op "${tok}"`)
			return { action, node: rest, owner, note: result, result }
		})
}

/**
 * Validate strict DAG acyclicity + dep existence and compute topological layers.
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

	const color = new Map()
	const stack = []
	const layers = new Map()

	function visit(id) {
		const c = color.get(id) || 0
		if (c === 2) return layers.get(id) || 0
		if (c === 1) {
			const idx = stack.indexOf(id)
			throw new Error(`cycle detected: ${[...stack.slice(idx), id].join(' -> ')}`)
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

	for (const n of nodes) visit(n.id)
	for (const n of nodes) n.layer = layers.get(n.id) || 0
	return nodes
}

export function computeDagDerived(dag) {
	const nodes = dag.nodes || []
	const len = nodes.length
	const byId = new Map()
	let supersededIds = null

	for (let i = 0; i < len; i++) {
		const n = nodes[i]
		byId.set(n.id, n)
		if (n.rework_of) {
			if (!supersededIds) supersededIds = new Set()
			supersededIds.add(n.rework_of)
		}
	}

	const ready = []
	const running = []
	const failed = []
	let activeTotal = 0
	let activeDone = 0
	let activeFailed = 0

	for (let i = 0; i < len; i++) {
		const n = nodes[i]
		const st = n.state
		if (st === 'pending') {
			const deps = n.deps
			let allSat = true
			let anyFail = false
			if (deps && deps.length > 0) {
				const isRework = Boolean(n.rework_of)
				for (let j = 0; j < deps.length; j++) {
					const ds = byId.get(deps[j])?.state || 'pending'
					if (ds === 'failed') {
						if (!isRework) {
							anyFail = true
							allSat = false
							break
						}
					} else if (ds !== 'done' && ds !== 'skipped') {
						allSat = false
					}
				}
			}
			const isReady = allSat && !anyFail
			n.ready = isReady
			n.blocked = !isReady
			n.blocked_by_failure = anyFail
			if (isReady) ready.push(n.id)
		} else {
			n.ready = false
			n.blocked = false
			n.blocked_by_failure = false
			if (st === 'running') running.push(n.id)
			else if (st === 'failed') failed.push(n.id)
		}

		if (!supersededIds || !supersededIds.has(n.id)) {
			activeTotal++
			if (st === 'done' || st === 'skipped') activeDone++
			else if (st === 'failed') activeFailed++
		}
	}

	let state = 'empty'
	if (activeTotal === 0) state = 'empty'
	else if (activeDone === activeTotal) state = 'done'
	else if (activeFailed > 0 && running.length === 0) state = 'failed'
	else if (running.length > 0 || activeDone > 0) state = 'running'
	else state = 'pending'

	dag.state = state
	dag.done_count = activeDone
	dag.total = activeTotal
	dag.total_nodes = len
	dag.pct = activeTotal > 0 ? Math.round((activeDone / activeTotal) * 100) : 0
	dag.ready = ready
	dag.running = running
	dag.failed = failed
	return dag
}

export function formatDagCompact(dag) {
	if (!dag) return 'No DAG.'
	const hdrTarget = dag.agent ? `${dag.agent} (${dag.target || dag.seat_id})` : dag.target || dag.seat_id
	const tpl = dag.template ? ` [${dag.template}]` : ''
	if (!dag.nodes || dag.nodes.length === 0) {
		return `${hdrTarget}${tpl} "${dag.title || 'Empty DAG'}" [0/0 empty] file:${dag.file || ''}`
	}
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
	const lines = [
		`${hdrTarget}${tpl} "${dag.title || 'Task DAG'}" [${dag.done_count}/${dag.total} ${dag.pct}% ${dag.state}]${readyStr}${failStr}`
	]
	// Avoid cloning + sorting when nodes are already in topological layer order (the common case)
	let ordered = dag.nodes
	for (let i = 1; i < ordered.length; i++) {
		if ((ordered[i].layer || 0) < (ordered[i - 1].layer || 0)) {
			ordered = [...dag.nodes].sort((a, b) => (a.layer || 0) - (b.layer || 0))
			break
		}
	}
	for (let i = 0; i < ordered.length; i++) {
		const n = ordered[i]
		const dep = n.deps?.length ? ` >${n.deps.join('+')}` : ''
		const rw = n.rework_of ? ` ↻${n.rework_of}` : ''
		const title = n.title && n.title !== n.id ? ` — ${n.title}` : ''
		const rawRes = String(n.result || n.note || '')
		const res = rawRes ? ` [${rawRes.length > 80 ? `${rawRes.slice(0, 80)}…` : rawRes}]` : ''
		const dur = n.duration_ms ? ` (${n.duration_ms}ms)` : ''
		lines.push(`  ${sym(n)} ${n.id}${dep}${rw}${title}${res}${dur}`)
	}
	return lines.join('\n')
}

export function createDagStore({
	dagsDir = defaultDagsDir(),
	templatesDir = defaultDagTemplatesDir(),
	onChange = null,
	shouldEmitSnapshot = null
} = {}) {
	/** @type {Map<string, any>} seat_id -> AgentDag */
	const bySeat = new Map()
	/** @type {Map<string, number>} seat_id -> last written mtimeMs */
	const lastWrittenMtime = new Map()
	/** @type {Map<string, ReturnType<typeof setTimeout>>} */
	const pendingWrites = new Map()
	let rev = 0

	function dagFileFor(seatId) {
		if (!dagsDir) return ''
		return path.join(dagsDir, `${sanitizeSeatKey(seatId)}.dag.json`)
	}

	function cloneNode(n) {
		return {
			id: n.id,
			title: n.title || n.id,
			deps: [...(n.deps || [])],
			owner: n.owner || '',
			state: n.state || 'pending',
			prompt: n.prompt || '',
			criteria: n.criteria || '',
			result: n.result || n.note || '',
			note: n.note || n.result || '',
			attempt: n.attempt || 1,
			rework_of: n.rework_of || null,
			layer: n.layer || 0,
			ready: Boolean(n.ready),
			blocked: Boolean(n.blocked),
			blocked_by_failure: Boolean(n.blocked_by_failure),
			started_at: n.started_at ?? null,
			finished_at: n.finished_at ?? null,
			duration_ms: n.duration_ms ?? null
		}
	}

	function snapshotDag(d) {
		return {
			schema: DAG_SCHEMA_VERSION,
			seat_id: d.seat_id,
			target: d.target || d.seat_id,
			workspace_id: d.workspace_id || '',
			agent: d.agent || '',
			template: d.template || null,
			title: d.title || '',
			file: d.file || dagFileFor(d.seat_id),
			state: d.state,
			done_count: d.done_count,
			total: d.total,
			total_nodes: d.total_nodes ?? (d.nodes || []).length,
			pct: d.pct,
			ready: [...(d.ready || [])],
			running: [...(d.running || [])],
			failed: [...(d.failed || [])],
			created_at: d.created_at,
			updated_at: d.updated_at,
			nodes: (d.nodes || []).map(cloneNode)
		}
	}

	function nextReadyHints(d) {
		const readyIds = d.ready
		if (!readyIds || readyIds.length === 0) return []
		const nodes = d.nodes || []
		const out = []
		for (let i = 0; i < readyIds.length; i++) {
			const id = readyIds[i]
			let n = null
			for (let j = 0; j < nodes.length; j++) {
				if (nodes[j].id === id) {
					n = nodes[j]
					break
				}
			}
			if (!n || (!n.prompt && !n.criteria)) continue
			const item = { id }
			if (n.title && n.title !== id) item.title = n.title
			if (n.prompt) item.prompt = n.prompt
			if (n.criteria) item.criteria = n.criteria
			out.push(item)
		}
		return out
	}

	/**
	 * Ultra-dense token-efficient DAG projection for CLI `--json` (`~6x` fewer tokens than full UI snapshot):
	 * omits null timestamps, false flags, duplicate `note`, empty strings, and default `attempt: 1`.
	 */
	function compactDagForCli(d) {
		const nodes = (d.nodes || []).map((n) => {
			const item = { id: n.id, state: n.state || 'pending' }
			if (n.title && n.title !== n.id) item.title = n.title
			if (n.deps && n.deps.length > 0) item.deps = [...n.deps]
			if (n.owner) item.owner = n.owner
			if (n.rework_of) item.rework_of = n.rework_of
			if (n.ready) item.ready = true
			if (n.result || n.note) item.result = n.result || n.note
			if (n.duration_ms != null) item.ms = n.duration_ms
			return item
		})
		const out = {
			target: d.target || d.seat_id,
			...(d.agent ? { agent: d.agent } : {}),
			...(d.template ? { template: d.template } : {}),
			...(d.title ? { title: d.title } : {}),
			state: d.state,
			done: d.done_count,
			total: d.total,
			pct: d.pct,
			...(d.ready.length > 0 ? { ready: [...d.ready] } : {}),
			...(d.running.length > 0 ? { running: [...d.running] } : {}),
			...(d.failed.length > 0 ? { failed: [...d.failed] } : {}),
			nodes
		}
		return out
	}

	function compactReply(d, extra = {}) {
		const brief = Boolean(extra.brief)
		const includeNext = extra.include_next === true && !brief
		const out = {
			target: d.target || d.seat_id,
			...(d.agent ? { agent: d.agent } : {}),
			...(d.title ? { title: d.title } : {}),
			...(d.template ? { template: d.template } : {}),
			state: d.state,
			done: d.done_count,
			total: d.total,
			pct: d.pct,
			...(d.ready.length > 0 ? { ready: [...d.ready] } : {}),
			...(d.running.length > 0 ? { running: [...d.running] } : {}),
			...(d.failed.length > 0 ? { failed: [...d.failed] } : {}),
			rev
		}
		for (const [k, v] of Object.entries(extra)) {
			if (k === 'brief' || k === 'include_next' || v === undefined) continue
			out[k] = v
		}
		if (includeNext) {
			const hints = nextReadyHints(d)
			if (hints.length > 0) out.next = hints
		}
		return out
	}

	function writeSeatSync(seatId) {
		const file = dagFileFor(seatId)
		const d = bySeat.get(seatId)
		if (!file || !d) return
		try {
			fs.mkdirSync(dagsDir, { recursive: true })
			const tmp = `${file}.tmp.${process.pid}.${Math.random().toString(36).slice(2, 6)}`
			fs.writeFileSync(tmp, JSON.stringify(d), 'utf8')
			fs.renameSync(tmp, file)
			try {
				lastWrittenMtime.set(seatId, fs.statSync(file).mtimeMs)
			} catch {
				/* ignore */
			}
		} catch {
			/* ignore read-only test envs */
		}
	}

	let ensuredDir = false
	const inFlightWrites = new Map()
	function writeSeatAsync(seatId) {
		const file = dagFileFor(seatId)
		const d = bySeat.get(seatId)
		if (!file || !d) return
		const payload = JSON.stringify(d)
		const prev = inFlightWrites.get(seatId) || Promise.resolve()
		const job = prev
			.then(async () => {
				if (!bySeat.has(seatId)) return // pane was closed before flush
				if (!ensuredDir) {
					await fs.promises.mkdir(dagsDir, { recursive: true })
					ensuredDir = true
				}
				const tmp = `${file}.tmp.${process.pid}.${Math.random().toString(36).slice(2, 6)}`
				await fs.promises.writeFile(tmp, payload, 'utf8')
				if (!bySeat.has(seatId)) {
					await fs.promises.unlink(tmp).catch(() => {})
					return
				}
				await fs.promises.rename(tmp, file)
				const st = await fs.promises.stat(file).catch(() => null)
				if (st) lastWrittenMtime.set(seatId, st.mtimeMs)
			})
			.catch(() => {})
		inFlightWrites.set(seatId, job)
	}

	function schedulePersist(seatId) {
		if (!dagsDir || !seatId) return
		if (pendingWrites.has(seatId)) return
		const t = setTimeout(() => {
			pendingWrites.delete(seatId)
			writeSeatAsync(seatId)
		}, 15)
		t.unref?.()
		pendingWrites.set(seatId, t)
	}

	function flushPersistSync(seatId = '') {
		if (seatId) {
			const t = pendingWrites.get(seatId)
			if (t) {
				clearTimeout(t)
				pendingWrites.delete(seatId)
			}
			writeSeatSync(seatId)
			return
		}
		for (const [sid, t] of Array.from(pendingWrites.entries())) {
			clearTimeout(t)
			pendingWrites.delete(sid)
			writeSeatSync(sid)
		}
	}

	function emitChange(eventKind, seatId, dag = null) {
		rev += 1
		if (dag) schedulePersist(seatId)
		if (!onChange) return
		// Skip deep node cloning when no browser/WS viewer is listening!
		const needFullSnap = dag && (typeof shouldEmitSnapshot !== 'function' || shouldEmitSnapshot())
		try {
			onChange({
				rev,
				event: eventKind,
				seat_id: seatId,
				dag: needFullSnap ? snapshotDag(dag) : null,
				summary: dag
					? { target: dag.target || dag.seat_id, state: dag.state, done_count: dag.done_count, total: dag.total }
					: null
			})
		} catch {
			/* ignore listener errors */
		}
	}

	// Hydrate existing per-pane DAG files on boot
	try {
		if (dagsDir && fs.existsSync(dagsDir)) {
			for (const entry of fs.readdirSync(dagsDir)) {
				if (!entry.endsWith('.dag.json')) continue
				const fp = path.join(dagsDir, entry)
				try {
					const raw = JSON.parse(fs.readFileSync(fp, 'utf8'))
					const seatId = String(raw?.seat_id || entry.replace(/\.dag\.json$/, '')).trim()
					if (!seatId) continue
					const nodes = parseNodesSpec(raw.nodes || [])
					validateAndLayoutDag(nodes)
					const d = {
						schema: DAG_SCHEMA_VERSION,
						seat_id: seatId,
						target: raw.target || seatId,
						workspace_id: raw.workspace_id || '',
						agent: raw.agent || '',
						template: raw.template || null,
						title: raw.title || '',
						file: fp,
						created_at: raw.created_at || Date.now(),
						updated_at: raw.updated_at || Date.now(),
						nodes: nodes.map((n, idx) => ({
							...n,
							started_at: raw.nodes?.[idx]?.started_at ?? null,
							finished_at: raw.nodes?.[idx]?.finished_at ?? null,
							duration_ms: raw.nodes?.[idx]?.duration_ms ?? null
						}))
					}
					computeDagDerived(d)
					bySeat.set(seatId, d)
					try {
						lastWrittenMtime.set(seatId, fs.statSync(fp).mtimeMs)
					} catch {
						/* ignore */
					}
				} catch {
					/* skip corrupt file */
				}
			}
		}
	} catch {
		/* ignore */
	}

	/** @type {Map<string, number>} seat_id -> last disk stat check timestamp */
	const lastStatCheckAt = new Map()

	// Sync external disk edits if an agent wrote directly to `<seat_id>.dag.json` (rate-limited, never on write hot-path!)
	function syncFromDiskIfNewer(seatId, { force = false } = {}) {
		const file = dagFileFor(seatId)
		if (!file) return
		const now = Date.now()
		if (!force && now - (lastStatCheckAt.get(seatId) || 0) < 500) return
		lastStatCheckAt.set(seatId, now)
		try {
			const st = fs.statSync(file)
			const prevMtime = lastWrittenMtime.get(seatId) || 0
			if (st.mtimeMs > prevMtime + 5) {
				const raw = JSON.parse(fs.readFileSync(file, 'utf8'))
				const nodes = parseNodesSpec(raw.nodes || [])
				validateAndLayoutDag(nodes)
				const existing = bySeat.get(seatId)
				const d = {
					schema: DAG_SCHEMA_VERSION,
					seat_id: seatId,
					target: raw.target || existing?.target || seatId,
					workspace_id: raw.workspace_id || existing?.workspace_id || '',
					agent: raw.agent || existing?.agent || '',
					template: raw.template ?? existing?.template ?? null,
					title: raw.title ?? existing?.title ?? '',
					file,
					created_at: raw.created_at || existing?.created_at || now,
					updated_at: now,
					nodes: nodes.map((n, idx) => ({
						...n,
						started_at: raw.nodes?.[idx]?.started_at ?? null,
						finished_at: raw.nodes?.[idx]?.finished_at ?? null,
						duration_ms: raw.nodes?.[idx]?.duration_ms ?? null
					}))
				}
				computeDagDerived(d)
				bySeat.set(seatId, d)
				lastWrittenMtime.set(seatId, st.mtimeMs)
				rev += 1
				onChange?.({ rev, event: 'pane_dag_synced', seat_id: seatId, dag: snapshotDag(d) })
			}
		} catch {
			/* ignore missing/partial file */
		}
	}

	function ensurePaneDag(seatId, { target = '', workspace_id = '', agent = '', emit = false, checkDisk = false } = {}) {
		const sid = String(seatId || '').trim()
		if (!sid) throw new Error('seat_id is required')
		if (checkDisk) syncFromDiskIfNewer(sid)
		let d = bySeat.get(sid)
		if (!d) {
			const now = Date.now()
			d = {
				schema: DAG_SCHEMA_VERSION,
				seat_id: sid,
				target: target || sid,
				workspace_id: workspace_id || '',
				agent: agent || '',
				template: null,
				title: '',
				file: dagFileFor(sid),
				created_at: now,
				updated_at: now,
				nodes: []
			}
			computeDagDerived(d)
			bySeat.set(sid, d)
			writeSeatAsync(sid)
			if (emit) emitChange('pane_dag_created', sid, d)
			return d
		}
		if (target) d.target = target
		if (workspace_id) d.workspace_id = workspace_id
		if (agent) d.agent = agent
		return d
	}

	function deletePaneDag(seatId) {
		const sid = String(seatId || '').trim()
		if (!sid) return false
		const t = pendingWrites.get(sid)
		if (t) {
			clearTimeout(t)
			pendingWrites.delete(sid)
		}
		const existed = bySeat.delete(sid)
		lastWrittenMtime.delete(sid)
		inFlightWrites.delete(sid)
		const file = dagFileFor(sid)
		if (file) {
			try {
				fs.unlinkSync(file)
			} catch {
				/* already gone */
			}
		}
		if (existed) {
			emitChange('pane_dag_removed', sid, null)
		}
		return existed
	}

	function pruneClosedSeats(liveSeatIds) {
		const live = new Set(liveSeatIds || [])
		let pruned = 0
		for (const sid of Array.from(bySeat.keys())) {
			if (!live.has(sid)) {
				deletePaneDag(sid)
				pruned += 1
			}
		}
		return pruned
	}

	function resolveNode(dag, rawNode) {
		const q = String(rawNode || '').trim()
		if (!q) throw new Error('node id is required')
		// Exact match
		const exact = dag.nodes.find((n) => n.id === q)
		if (exact) return exact
		// Latest rework attempt if base ID asked and multiple attempts exist? Prefer exact first, then CI
		const ql = q.toLowerCase()
		const ci = dag.nodes.find((n) => n.id.toLowerCase() === ql)
		if (ci) return ci
		const prefix = dag.nodes.filter((n) => n.id.toLowerCase().startsWith(ql))
		if (prefix.length === 1) return prefix[0]
		const sub = dag.nodes.filter(
			(n) => n.id.toLowerCase().includes(ql) || (n.title || '').toLowerCase().includes(ql)
		)
		if (sub.length === 1) return sub[0]
		const ids = dag.nodes.map((n) => n.id).join(', ') || '(empty)'
		throw new Error(`unknown node "${q}" in ${dag.target || dag.seat_id} DAG (nodes: ${ids})`)
	}

	function setPlan(seatId, { title = '', nodes = [], template = null, brief = false, meta = {} } = {}) {
		const d = ensurePaneDag(seatId, meta)
		const now = Date.now()
		const parsedNodes = parseNodesSpec(nodes).map((n) => ({
			...n,
			layer: 0,
			started_at: n.state === 'running' ? now : null,
			finished_at: n.state === 'done' || n.state === 'failed' ? now : null,
			duration_ms: null
		}))
		validateAndLayoutDag(parsedNodes)
		d.nodes = parsedNodes
		if (title) d.title = String(title).trim()
		d.template = template !== undefined ? template : d.template
		d.updated_at = now
		computeDagDerived(d)
		emitChange('pane_dag_update', d.seat_id, d)
		return compactReply(d, {
			brief,
			...(brief
				? {}
				: {
						nodes: d.nodes.map((n) => ({
							id: n.id,
							...(n.deps.length > 0 ? { deps: n.deps } : {}),
							layer: n.layer
						}))
					})
		})
	}

	function addNodes(seatId, { nodes = [], brief = false, meta = {} } = {}) {
		const d = ensurePaneDag(seatId, meta)
		const incoming = parseNodesSpec(nodes).map((n) => ({
			...n,
			layer: 0,
			started_at: null,
			finished_at: null,
			duration_ms: null
		}))
		const candidate = [...d.nodes.map((n) => ({ ...n })), ...incoming]
		validateAndLayoutDag(candidate)
		d.nodes = candidate
		d.updated_at = Date.now()
		computeDagDerived(d)
		emitChange('pane_dag_update', d.seat_id, d)
		return compactReply(d, {
			brief,
			...(brief
				? {}
				: {
						added: incoming.map((n) => ({
							id: n.id,
							...(n.title && n.title !== n.id ? { title: n.title } : {}),
							...(n.deps.length > 0 ? { deps: n.deps } : {}),
							...(n.owner ? { owner: n.owner } : {})
						}))
					})
		})
	}

	function applyTransition(dag, { action, node: nodeRef, owner, note, result, prompt, criteria }) {
		const n = resolveNode(dag, nodeRef)
		const now = Date.now()
		const normalized = normalizeStateAction(action)
		if (owner !== undefined && owner !== null && String(owner).trim() !== '') {
			n.owner = String(owner).trim()
		}
		const textVal =
			result !== undefined && result !== null && String(result).trim() !== ''
				? String(result).trim()
				: note !== undefined && note !== null && String(note).trim() !== ''
					? String(note).trim()
					: null
		if (textVal !== null) {
			n.result = textVal
			n.note = textVal
		}
		if (prompt !== undefined && prompt !== null && String(prompt).trim() !== '') {
			n.prompt = String(prompt).trim()
		}
		if (criteria !== undefined && criteria !== null && String(criteria).trim() !== '') {
			n.criteria = String(criteria).trim()
		}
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

	function setNodeState(
		seatId,
		{ node = '', action = '', owner, note, result, prompt, criteria, brief = false, meta = {} } = {}
	) {
		const d = ensurePaneDag(seatId, meta)
		const updated = applyTransition(d, { action, node, owner, note, result, prompt, criteria })
		d.updated_at = Date.now()
		computeDagDerived(d)
		emitChange('pane_dag_update', d.seat_id, d)
		return compactReply(d, {
			brief,
			...(brief
				? {}
				: {
						node: {
							id: updated.id,
							state: updated.state,
							...(updated.deps.length > 0 ? { deps: updated.deps } : {}),
							...(updated.owner ? { owner: updated.owner } : {}),
							...(updated.duration_ms !== null ? { duration_ms: updated.duration_ms } : {})
						}
					})
		})
	}

	function applyBatch(seatId, { ops = [], brief = false, meta = {} } = {}) {
		const d = ensurePaneDag(seatId, meta)
		const parsed = parseBatchOps(ops)
		if (parsed.length === 0) throw new Error('batch requires at least one op')
		for (let i = 0; i < parsed.length; i++) {
			resolveNode(d, parsed[i].node)
			normalizeStateAction(parsed[i].action)
		}
		const applied = brief ? null : []
		for (let i = 0; i < parsed.length; i++) {
			const updated = applyTransition(d, parsed[i])
			if (applied) {
				applied.push({
					id: updated.id,
					state: updated.state,
					...(updated.deps.length > 0 ? { deps: updated.deps } : {}),
					...(updated.owner ? { owner: updated.owner } : {})
				})
			}
		}
		d.updated_at = Date.now()
		computeDagDerived(d)
		emitChange('pane_dag_update', d.seat_id, d)
		return compactReply(d, brief ? { brief: true } : { applied })
	}

	/**
	 * Rework a node (creating `<baseId>#<attempt+1>` with `rework_of` linkage)
	 * and optionally cloning downstream `--rerun` nodes so rework loops remain
	 * strictly acyclic with complete visual and audit history!
	 */
	function reworkNode(
		seatId,
		{ node = '', reason = '', after = '', rerun = [], prompt = '', criteria = '', brief = false, meta = {} } = {}
	) {
		const d = ensurePaneDag(seatId, meta)
		const orig = resolveNode(d, node)
		const now = Date.now()

		// Preserve failed state on original attempt if not already failed/done
		if (orig.state !== 'failed') {
			orig.state = 'failed'
			if (!orig.started_at) orig.started_at = now
			orig.finished_at = now
			orig.duration_ms = Math.max(0, now - orig.started_at)
		}
		if (reason) {
			orig.result = orig.result ? `${orig.result}\nRework: ${reason}` : `Rework: ${reason}`
			orig.note = orig.result
		}

		const baseId = orig.id.replace(/#\d+$/, '')
		const existingAttempts = d.nodes
			.filter((n) => n.id === baseId || n.id.startsWith(`${baseId}#`))
			.map((n) => n.attempt || 1)
		const nextAttempt = Math.max(...existingAttempts, orig.attempt || 1) + 1
		const reworkId = `${baseId}#${nextAttempt}`

		// Determine trigger dep (e.g. failing test node, or original node itself)
		let triggerDep = orig.id
		if (after) {
			triggerDep = resolveNode(d, after).id
		}
		const reworkNodeObj = {
			id: reworkId,
			title: `${orig.title.replace(/\s*\(rework #\d+\)$/i, '')} (rework #${nextAttempt})`,
			deps: [triggerDep],
			owner: orig.owner || '',
			state: 'pending',
			prompt: prompt || (reason ? `Rework ${orig.id}: ${reason}` : orig.prompt || ''),
			criteria: criteria || orig.criteria || '',
			result: '',
			note: '',
			attempt: nextAttempt,
			rework_of: orig.id,
			layer: 0,
			started_at: null,
			finished_at: null,
			duration_ms: null
		}

		const addedNodes = [reworkNodeObj]
		let rerunList = Array.isArray(rerun)
			? rerun.map((s) => String(s || '').trim()).filter(Boolean)
			: typeof rerun === 'string'
				? rerun.split(/[,+\s]+/).map((s) => s.trim()).filter(Boolean)
				: []
		// Support `rerun: ['auto']` / `--rerun auto`: automatically collect downstream dependents of `orig.id` in topological order
		if (rerunList.length === 1 && rerunList[0].toLowerCase() === 'auto') {
			const downstream = []
			const seenDown = new Set([orig.id])
			const queue = [orig.id]
			while (queue.length > 0) {
				const curId = queue.shift()
				for (const n of d.nodes) {
					if (seenDown.has(n.id)) continue
					if ((n.deps || []).includes(curId) && !n.rework_of) {
						seenDown.add(n.id)
						downstream.push(n)
						queue.push(n.id)
					}
				}
			}
			downstream.sort((a, b) => (a.layer || 0) - (b.layer || 0))
			rerunList = downstream.map((n) => n.id)
		}
		let prevDepId = reworkId
		for (const rRef of rerunList) {
			const src = resolveNode(d, rRef)
			const rBase = src.id.replace(/#\d+$/, '')
			const rAttempts = d.nodes
				.filter((n) => n.id === rBase || n.id.startsWith(`${rBase}#`))
				.map((n) => n.attempt || 1)
			const rNext = Math.max(...rAttempts, src.attempt || 1) + 1
			const cloneId = `${rBase}#${rNext}`
			addedNodes.push({
				id: cloneId,
				title: `${src.title.replace(/\s*\(rework #\d+\)$/i, '')} (rerun #${rNext})`,
				deps: [prevDepId],
				owner: src.owner || '',
				state: 'pending',
				prompt: src.prompt || '',
				criteria: src.criteria || '',
				result: '',
				note: '',
				attempt: rNext,
				rework_of: src.id,
				layer: 0,
				started_at: null,
				finished_at: null,
				duration_ms: null
			})
			prevDepId = cloneId
		}

		const candidate = [...d.nodes, ...addedNodes]
		validateAndLayoutDag(candidate)
		d.nodes = candidate
		d.updated_at = now
		computeDagDerived(d)
		emitChange('pane_dag_update', d.seat_id, d)
		return compactReply(d, {
			brief,
			...(brief
				? {}
				: {
						reworked: orig.id,
						added: addedNodes.map((n) => ({
							id: n.id,
							deps: n.deps,
							rework_of: n.rework_of,
							attempt: n.attempt
						}))
					})
		})
	}

	// ── Templates & Cloning ─────────────────────────────────────────────────
	function listTemplates() {
		const map = new Map()
		for (const tpl of Object.values(BUILTIN_DAG_TEMPLATES)) {
			map.set(tpl.id, {
				id: tpl.id,
				title: tpl.title,
				description: tpl.description || '',
				builtin: true,
				node_count: tpl.nodes.length,
				nodes: tpl.nodes.map((n) => n.id)
			})
		}
		if (templatesDir && fs.existsSync(templatesDir)) {
			for (const f of fs.readdirSync(templatesDir)) {
				if (!f.endsWith('.dag.json') && !f.endsWith('.json')) continue
				try {
					const parsed = JSON.parse(fs.readFileSync(path.join(templatesDir, f), 'utf8'))
					const id = String(parsed?.id || f.replace(/\.dag\.json$|\.json$/, '')).trim()
					if (!id || !Array.isArray(parsed?.nodes)) continue
					map.set(id, {
						id,
						title: parsed.title || id,
						description: parsed.description || '',
						builtin: false,
						node_count: parsed.nodes.length,
						nodes: parsed.nodes.map((n) => n.id)
					})
				} catch {
					/* skip invalid custom template */
				}
			}
		}
		return Array.from(map.values())
	}

	const customTemplateCache = new Map()

	function getTemplate(templateId) {
		const q = String(templateId || '').trim()
		if (!q) throw new Error('template name is required')
		const lower = q.toLowerCase()
		// O(1) RAM fast-path for built-in templates (0 syscalls!) unless overridden in cache
		if (customTemplateCache.has(lower)) return customTemplateCache.get(lower)
		if (BUILTIN_DAG_TEMPLATES[lower]) return BUILTIN_DAG_TEMPLATES[lower]
		if (templatesDir) {
			for (const ext of ['.dag.json', '.json']) {
				const fp = path.join(templatesDir, `${sanitizeSeatKey(q)}${ext}`)
				if (fs.existsSync(fp)) {
					const parsed = JSON.parse(fs.readFileSync(fp, 'utf8'))
					customTemplateCache.set(lower, parsed)
					return parsed
				}
			}
		}
		const fuzzy = Object.values(BUILTIN_DAG_TEMPLATES).find(
			(t) => t.id.includes(lower) || t.title.toLowerCase().includes(lower)
		)
		if (fuzzy) return fuzzy
		const avail = listTemplates().map((t) => t.id).join(', ')
		throw new Error(`unknown dag template "${q}" (available: ${avail})`)
	}

	function saveTemplate(name, { seatId = '', title = '', description = '', nodes = null } = {}) {
		const id = sanitizeSeatKey(name).toLowerCase()
		if (!id) throw new Error('template name is required')
		let srcNodes = nodes ? parseNodesSpec(nodes) : null
		let srcTitle = title
		if (!srcNodes && seatId) {
			const d = ensurePaneDag(seatId)
			srcNodes = d.nodes.map((n) => ({
				id: n.id,
				title: n.title,
				deps: [...(n.deps || [])],
				prompt: n.prompt || '',
				criteria: n.criteria || ''
			}))
			if (!srcTitle) srcTitle = d.title || id
		}
		if (!srcNodes || srcNodes.length === 0) throw new Error('cannot save empty template')
		validateAndLayoutDag(srcNodes.map((n) => ({ ...n })))
		const tpl = {
			schema: DAG_SCHEMA_VERSION,
			id,
			title: srcTitle || id,
			description: description || '',
			nodes: srcNodes
		}
		if (templatesDir) {
			fs.mkdirSync(templatesDir, { recursive: true })
			const fp = path.join(templatesDir, `${id}.dag.json`)
			fs.writeFileSync(fp, JSON.stringify(tpl, null, 2), 'utf8')
		}
		customTemplateCache.set(id, tpl)
		return { ok: true, id, title: tpl.title, node_count: tpl.nodes.length }
	}

	// Precompute immutable layers on built-in templates once for 0ms O(N) template instantiation
	for (const tpl of Object.values(BUILTIN_DAG_TEMPLATES)) {
		validateAndLayoutDag(tpl.nodes)
	}

	function loadTemplate(seatId, templateId, { title = '', merge = false, brief = false, meta = {} } = {}) {
		const tpl = getTemplate(templateId)
		const d = ensurePaneDag(seatId, meta)
		const now = Date.now()
		const freshNodes = tpl.nodes.map((n) => ({
			id: n.id,
			title: n.title || n.id,
			deps: [...(n.deps || [])],
			owner: n.owner || '',
			state: 'pending',
			prompt: n.prompt || '',
			criteria: n.criteria || '',
			result: '',
			note: '',
			attempt: 1,
			rework_of: null,
			layer: n.layer || 0,
			started_at: null,
			finished_at: null,
			duration_ms: null
		}))
		if (merge) {
			const combined = [...d.nodes.map((n) => ({ ...n })), ...freshNodes]
			validateAndLayoutDag(combined)
			d.nodes = combined
		} else {
			if (!BUILTIN_DAG_TEMPLATES[tpl.id]) {
				validateAndLayoutDag(freshNodes)
			}
			d.nodes = freshNodes
		}
		d.template = tpl.id
		d.title = title || tpl.title || d.title || tpl.id
		d.updated_at = now
		computeDagDerived(d)
		emitChange('pane_dag_update', d.seat_id, d)
		return compactReply(d, {
			brief,
			include_next: !brief,
			loaded_template: tpl.id,
			...(brief
				? {}
				: {
						nodes: d.nodes.map((n) => ({
							id: n.id,
							...(n.title && n.title !== n.id ? { title: n.title } : {}),
							...(n.deps.length > 0 ? { deps: n.deps } : {})
						}))
					})
		})
	}

	function cloneDag(srcSeatId, dstSeatId, { reset = true, title = '', brief = false, dstMeta = {} } = {}) {
		const src = ensurePaneDag(srcSeatId)
		const dst = ensurePaneDag(dstSeatId, dstMeta)
		const now = Date.now()
		const clonedNodes = src.nodes.map((n) => ({
			...cloneNode(n),
			...(reset
				? {
						state: 'pending',
						result: '',
						note: '',
						started_at: null,
						finished_at: null,
						duration_ms: null
					}
				: {})
		}))
		validateAndLayoutDag(clonedNodes)
		dst.nodes = clonedNodes
		dst.template = src.template || null
		dst.title = title || src.title || ''
		dst.updated_at = now
		computeDagDerived(dst)
		emitChange('pane_dag_update', dst.seat_id, dst)
		return compactReply(dst, {
			brief,
			...(brief ? {} : { cloned_from: src.target || src.seat_id, reset: Boolean(reset) })
		})
	}

	function clearPaneDag(seatId, meta = {}) {
		const d = ensurePaneDag(seatId, meta)
		d.nodes = []
		d.template = null
		d.title = ''
		d.updated_at = Date.now()
		computeDagDerived(d)
		emitChange('pane_dag_update', d.seat_id, d)
		return compactReply(d, { brief: Boolean(meta.brief) })
	}

	/**
	 * Reset an agent's DAG back to a fresh runnable state:
	 * - default (`empty: false`): strips rework/rerun `#N` clones and resets every base node
	 *   back to `pending` (clearing result/note/timing) while preserving title, template, deps,
	 *   prompt, and criteria.
	 * - `empty: true`: wipes the DAG completely back to an empty blank DAG.
	 */
	function resetPaneDag(seatId, { empty = false, brief = false, meta = {} } = {}) {
		if (empty) return clearPaneDag(seatId, { ...meta, brief })
		const d = ensurePaneDag(seatId, meta)
		const now = Date.now()
		const baseNodes = (d.nodes || [])
			.filter((n) => !n.rework_of)
			.map((n) => ({
				...cloneNode(n),
				state: 'pending',
				result: '',
				note: '',
				attempt: 1,
				rework_of: null,
				started_at: null,
				finished_at: null,
				duration_ms: null
			}))
		if (baseNodes.length > 0) {
			validateAndLayoutDag(baseNodes)
		}
		d.nodes = baseNodes
		d.updated_at = now
		computeDagDerived(d)
		emitChange('pane_dag_update', d.seat_id, d)
		return compactReply(d, brief ? { brief: true } : { reset: true, empty: false })
	}

	function getPaneDag(seatId, meta = {}) {
		const d = ensurePaneDag(seatId, { ...meta, checkDisk: true })
		const format = meta.format || 'full'
		if (format === 'text') {
			return { rev, text: formatDagCompact(d) }
		}
		if (format === 'compact') {
			return compactDagForCli(d)
		}
		const snap = snapshotDag(d)
		return { rev, dag: snap, text: formatDagCompact(snap) }
	}

	/**
	 * Read-only lookup: returns null if `seatId` has no active DAG in memory,
	 * NEVER creating a ghost `.dag.json` file for a closed pane!
	 */
	function peekPaneDag(seatId, { format = 'full' } = {}) {
		const sid = String(seatId || '').trim()
		if (!sid) return null
		const d = bySeat.get(sid)
		if (!d) return null
		if (format === 'text') return { rev, text: formatDagCompact(d) }
		if (format === 'compact') return compactDagForCli(d)
		const snap = snapshotDag(d)
		return { rev, dag: snap, text: formatDagCompact(snap) }
	}

	function getReady(seatId, meta = {}) {
		const d = ensurePaneDag(seatId, { ...meta, checkDisk: true })
		if (meta.format === 'ids') {
			return { ready: [...d.ready] }
		}
		const hints = nextReadyHints(d)
		return {
			target: d.target || d.seat_id,
			state: d.state,
			done: d.done_count,
			total: d.total,
			ready: [...d.ready],
			...(hints.length > 0 ? { next: hints } : {})
		}
	}

	function snapshotMap() {
		const out = {}
		for (const [sid, d] of bySeat.entries()) {
			out[sid] = snapshotDag(d)
		}
		return out
	}

	function listSnapshots() {
		return Array.from(bySeat.values())
			.sort((a, b) => (b.updated_at || 0) - (a.updated_at || 0))
			.map(snapshotDag)
	}

	function listSummaries() {
		return Array.from(bySeat.values())
			.sort((a, b) => (b.updated_at || 0) - (a.updated_at || 0))
			.map((d) => ({
				target: d.target || d.seat_id,
				...(d.agent ? { agent: d.agent } : {}),
				...(d.template ? { template: d.template } : {}),
				...(d.title ? { title: d.title } : {}),
				state: d.state,
				done_count: d.done_count,
				total: d.total,
				pct: d.pct,
				...(d.ready.length > 0 ? { ready: [...d.ready] } : {})
			}))
	}

	return {
		ensurePaneDag,
		deletePaneDag,
		pruneClosedSeats,
		setPlan,
		addNodes,
		setNodeState,
		applyBatch,
		reworkNode,
		listTemplates,
		getTemplate,
		saveTemplate,
		loadTemplate,
		cloneDag,
		clearPaneDag,
		resetPaneDag,
		getPaneDag,
		peekPaneDag,
		getReady,
		snapshotMap,
		listSnapshots,
		listSummaries,
		flushPersistSync,
		dagFileFor,
		getRev: () => rev
	}
}
