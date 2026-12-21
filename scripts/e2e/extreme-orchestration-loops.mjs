#!/usr/bin/env node
/**
 * Lattice Extreme Orchestration & Multi-Seat Stress Loops (Loops 11–18)
 *
 * Modes:
 *   --mode extreme-scale          1000-msg 8-lane flood, 30-client HTTP MCP, 25-pane storm, 24-node DAG, 150-job queue, 100-mem+50-trace
 *   --mode multi-seat-orchestrator 3 concurrent real Orchestrator runs (12 seats), full-duplex Adapter IPC, C1/C2 cross-run isolation, <10ms SLA
 *   --mode live-rework            Live 4-agent diamond DAG WITH mandatory mid-flight rework cascade + re-negotiation
 *   --mode live-decoys-dag        Live 4-agent diamond DAG WITH decoy workspace, dead panes, and unnamed shells
 *   --mode live-hybrid            Live 4-agent Hidden-Constraints ($412, 187, 28/X25519, 750) + Diamond DAG + Pane open/read/close
 *   --mode live-dual-ws           Live 4-agent Dual-Workspace simultaneous teams with identical role names (0% cross-workspace leak)
 */

import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'
import { spawn } from 'node:child_process'
import { performance } from 'node:perf_hooks'
import { fileURLToPath } from 'node:url'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(__dirname, '..', '..')
const LATTICE_BIN =
	process.env.LATTICE_BIN ||
	(fs.existsSync(path.join(REPO_ROOT, 'target/release/lattice'))
		? path.join(REPO_ROOT, 'target/release/lattice')
		: 'lattice')

const args = process.argv.slice(2)
function flagVal(name, fallback = '') {
	const idx = args.indexOf(name)
	return idx >= 0 && idx + 1 < args.length ? args[idx + 1] : fallback
}
const MODE = flagVal('--mode', 'extreme-scale')
const HARNESS = flagVal('--harness', 'opencode')
const OPENCODE_MODEL = flagVal('--opencode-model', 'opencode/muse-ember-1.1-free')
const JSON_OUT = flagVal('--json-out', '')
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

function percentile(sorted, p) {
	if (!sorted.length) return 0
	const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1))
	return Number(sorted[idx].toFixed(2))
}

class RpcClient {
	constructor() {
		this.seq = 0
		this.pending = new Map()
	}
	async connect(sockPath, authParams) {
		await new Promise((resolve, reject) => {
			const s = net.createConnection(sockPath, () => {
				this.socket = s
				resolve()
			})
			s.once('error', reject)
		})
		this.socket.setNoDelay?.(true)
		readline.createInterface({ input: this.socket }).on('line', (line) => {
			if (!line.trim()) return
			try {
				const msg = JSON.parse(line)
				const p = this.pending.get(msg.id)
				if (p) {
					this.pending.delete(msg.id)
					p.resolve(msg)
				}
			} catch {}
		})
		const auth = await this.call('auth.hello', authParams)
		if (auth.error) throw new Error(`auth.hello failed: ${JSON.stringify(auth.error)}`)
		return auth
	}
	call(method, params = {}) {
		return new Promise((resolve, reject) => {
			this.seq += 1
			const id = this.seq
			this.pending.set(id, { resolve, reject })
			this.socket.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
		})
	}
	close() {
		try {
			this.socket?.destroy()
		} catch {}
	}
}

async function startDaemon(tmpDir) {
	const dataDir = path.join(tmpDir, 'data')
	const runtimeDir = path.join(tmpDir, 'run')
	fs.mkdirSync(dataDir, { recursive: true })
	fs.mkdirSync(runtimeDir, { recursive: true })
	const daemon = spawn(
		LATTICE_BIN,
		[
			'daemon',
			'start',
			'--tui-only',
			'--no-webhooks',
			'--no-orchestrator-bootstrap',
			'--load-examples',
			'--data-dir',
			dataDir,
			'--runtime-dir',
			runtimeDir
		],
		{
			env: {
				...process.env,
				LATTICE_NO_AUTO_MCP: '1',
				LATTICE_NO_HUB_DISCOVERY: '1',
				LATTICE_WEB_PORT: '0'
			},
			stdio: ['ignore', 'pipe', 'pipe']
		}
	)
	const sockPath = path.join(runtimeDir, 'control.sock')
	const mcpPath = path.join(runtimeDir, 'mcp.json')
	for (let i = 0; i < 150; i++) {
		if (fs.existsSync(sockPath) && fs.existsSync(mcpPath)) break
		await sleep(40)
	}
	if (!fs.existsSync(sockPath)) throw new Error('daemon failed to start')
	const token = fs.readFileSync(path.join(runtimeDir, 'control.token'), 'utf8').trim()
	const ctrl = new RpcClient()
	await ctrl.connect(sockPath, { role: 'cli', control_token: token })
	const mcpManifest = JSON.parse(fs.readFileSync(mcpPath, 'utf8'))
	return { daemon, dataDir, runtimeDir, sockPath, token, ctrl, mcpManifest }
}

function makeHttpMcp(mcpManifest, maxSockets = 48) {
	const agent = new http.Agent({ keepAlive: true, maxSockets })
	const call = (seatId, mode, body) =>
		new Promise((resolve, reject) => {
			const payload = JSON.stringify(body)
			const req = http.request(
				{
					hostname: '127.0.0.1',
					port: mcpManifest.port,
					path: `/mcp?seat=${encodeURIComponent(seatId)}&mode=${encodeURIComponent(mode)}`,
					method: 'POST',
					agent,
					headers: {
						'Content-Type': 'application/json',
						'Content-Length': Buffer.byteLength(payload),
						Authorization: `Bearer ${mcpManifest.token}`,
						'X-Lattice-Seat': seatId
					}
				},
				(res) => {
					let data = ''
					res.on('data', (c) => (data += c))
					res.on('end', () => {
						try {
							resolve(JSON.parse(data))
						} catch (e) {
							reject(e)
						}
					})
				}
			)
			req.on('error', reject)
			req.end(payload)
		})
	return { call, destroy: () => agent.destroy() }
}

// ── MODE 1: EXTREME SCALE (LOOP 11) ─────────────────────────────────────────
async function runExtremeScale(ctx, tmpDir) {
	const { ctrl, mcpManifest } = ctx
	const mcp = makeHttpMcp(mcpManifest, 48)
	const results = []
	const record = (id, name, pass, metrics = {}, detail = '') => {
		results.push({ id, name, pass, metrics, detail })
		console.log(`[${pass ? 'PASS' : 'FAIL'}] ${id} ${name} ${JSON.stringify(metrics)}${detail ? ' — ' + detail : ''}`)
	}

	const ws = await ctrl.call('session.workspace.open', { name: 'x-scale', cwd: tmpDir })
	const wsId = ws.result.workspace_id
	const hubSeat = (await ctrl.call('session.tab.open', { workspace_id: wsId, name: 'hub', program: 'sh' })).result.seat_id
	const workers = []
	for (let i = 0; i < 8; i++) {
		workers.push((await ctrl.call('session.tab.open', { workspace_id: wsId, name: `w-${i}`, program: 'sh' })).result.seat_id)
	}

	// X1: 1,000-msg 8-lane concurrent flood
	const x1T0 = performance.now()
	await Promise.all(
		Array.from({ length: 1000 }, (_, i) =>
			ctrl.call('msg.send', {
				from_seat: workers[i % 8],
				to_target: 'hub',
				lane: `xlane-${i % 8}`,
				priority: i % 8 < 2 ? 30 : 0,
				delivery_mode: 'mailbox',
				text: `flood1000-L${i % 8}-#${i}`
			})
		)
	)
	const x1Ms = Number((performance.now() - x1T0).toFixed(2))
	// Drain in 2 batches of 500 (storage limit per inbox call is 500)
	const d1 = await ctrl.call('msg.inbox', { seat_id: hubSeat, status: 'pending', auto_ack: true, limit: 500 })
	const d2 = await ctrl.call('msg.inbox', { seat_id: hubSeat, status: 'pending', auto_ack: true, limit: 500 })
	const totalDelivered = (d1.result?.messages?.length || 0) + (d2.result?.messages?.length || 0)
	record('X1', '1,000-msg 8-lane concurrent flood + drain (<0.05ms/msg)', totalDelivered === 1000 && x1Ms / 1000 < 0.05, {
		delivered: totalDelivered,
		total_ms: x1Ms,
		ms_per_msg: Number((x1Ms / 1000).toFixed(4)),
		msgs_per_sec: Math.round((1000 / x1Ms) * 1000)
	})

	// X2: 30-client x 5 Always-On HTTP MCP concurrent discovery load (150 ops, <10ms p95!)
	await Promise.all(
		Array.from({ length: 30 }, (_, i) =>
			mcp.call(workers[i % 8], 'orchestrator', { jsonrpc: '2.0', id: i, method: 'ping', params: {} })
		)
	)
	const x2Lats = []
	const x2Res = await Promise.all(
		Array.from({ length: 30 }, async (_, idx) => {
			const seat = workers[idx % 8]
			const local = []
			for (let r = 0; r < 5; r++) {
				const t0 = performance.now()
				const resp = await mcp.call(seat, 'orchestrator', {
					jsonrpc: '2.0',
					id: idx * 100 + r,
					method: 'tools/call',
					params: { name: r % 2 === 0 ? 'list_teammates' : 'whoami', arguments: {} }
				})
				local.push(performance.now() - t0)
				if (resp.error || resp.result?.isError) return { ok: false, local }
			}
			return { ok: true, local }
		})
	)
	for (const r of x2Res) x2Lats.push(...r.local)
	x2Lats.sort((a, b) => a - b)
	record(
		'X2',
		'30-client x 5 Always-On HTTP MCP concurrent load (150 ops, <10ms SLA)',
		x2Res.every((r) => r.ok) && percentile(x2Lats, 50) < 5 && percentile(x2Lats, 95) < 10,
		{ ops: x2Lats.length, p50_ms: percentile(x2Lats, 50), p95_ms: percentile(x2Lats, 95), p99_ms: percentile(x2Lats, 99) }
	)

	// X3: 25-pane rapid storm -> 200-line scrollback read -> rename+msg (<10ms) -> 25 close (0 ghosts)
	const pws = (await ctrl.call('session.workspace.open', { name: 'storm-25', cwd: tmpDir })).result.workspace_id
	const pSeats = []
	const tP0 = performance.now()
	for (let i = 0; i < 25; i++) {
		const r = await ctrl.call('session.tab.open', { workspace_id: pws, name: `storm-${i}`, program: 'sh' })
		if (r.result?.seat_id) pSeats.push(r.result.seat_id)
	}
	const open25Ms = Number((performance.now() - tP0).toFixed(2))
	await ctrl.call('session.pane.run', { target: pSeats[0], command: 'seq 1 200 | sed "s/^/DEEP_LINE_/"' })
	await sleep(350)
	const tRead = performance.now()
	const rd = await ctrl.call('session.pane.read', { target: pSeats[0], source: 'all', lines: 250 })
	const readMs = Number((performance.now() - tRead).toFixed(2))
	const readOk = (rd.result?.text || '').includes('DEEP_LINE_1') && (rd.result?.text || '').includes('DEEP_LINE_200')
	await ctrl.call('session.pane.rename', { target: pSeats[1], name: 'storm-renamed' })
	const tRm = performance.now()
	const rmSend = await ctrl.call('msg.send', {
		from_seat: pSeats[0],
		to_target: 'storm-renamed',
		delivery_mode: 'mailbox',
		strict_target: true,
		text: 'after-25-storm'
	})
	const rmMs = Number((performance.now() - tRm).toFixed(2))
	let closed = 0
	for (const s of pSeats) {
		const c = await ctrl.call('session.pane.close', { target: s })
		if (!c.error) closed++
	}
	const ghosts = ((await ctrl.call('session.pane.list', {})).result?.panes || []).filter((p) =>
		String(p.name || p.tab_name || '').startsWith('storm-')
	).length
	record(
		'X3',
		'25-pane rapid storm (open -> 200-line read -> rename+msg -> 25 close, 0 ghosts)',
		pSeats.length === 25 && readOk && readMs < 10 && rmMs < 10 && rmSend.result?.delivered_to === pSeats[1] && closed === 25 && ghosts === 0,
		{ opened: pSeats.length, open25_ms: open25Ms, read_ms: readMs, rename_msg_ms: rmMs, closed, ghosts }
	)

	// X4: 24-node wide+deep DAG + multi-branch rework + atomic batch (<10ms SLA)
	const nodes24 = ['n0:Root@hub']
	for (let i = 1; i <= 6; i++) nodes24.push(`a${i}:LayerA${i}>n0@w-${i % 8}`)
	for (let i = 1; i <= 6; i++) nodes24.push(`b${i}:LayerB${i}>a${i}@w-${(i + 1) % 8}`)
	for (let i = 1; i <= 6; i++) nodes24.push(`c${i}:LayerC${i}>b${i}@w-${(i + 2) % 8}`)
	nodes24.push('m1:Merge1>c1+c2+c3@hub', 'm2:Merge2>c4+c5+c6@hub', 'v1:Verify1>m1@w-0', 'v2:Verify2>m2@w-1', 'fin:Ship>v1+v2@hub')
	const dLats = []
	const td = async (method, params) => {
		const t0 = performance.now()
		const r = await ctrl.call(method, params)
		dLats.push(performance.now() - t0)
		return r
	}
	const dc = await td('dag.create', { name: 'dag-24', nodes: nodes24.join(','), workspace: 'x-scale' })
	const did = dc.result?.dag_id
	await td('dag.batch', { dag_id: did, ops: 'start:n0,done:n0' })
	await td('dag.batch', { dag_id: did, ops: [1, 2, 3, 4, 5, 6].map((i) => `start:a${i},done:a${i}`).join(',') })
	await td('dag.batch', { dag_id: did, ops: [1, 2, 3, 4, 5, 6].map((i) => `start:b${i},done:b${i}`).join(',') })
	await td('dag.batch', { dag_id: did, ops: [1, 2, 3, 4, 5, 6].map((i) => `start:c${i},done:c${i}`).join(',') })
	await td('dag.batch', { dag_id: did, ops: 'start:m1,start:m2,done:m1,done:m2' })
	const rw = await td('dag.set', { dag_id: did, node: 'a2', action: 'rework', note: 'cascade reset' })
	const m1After = (rw.result?.nodes || []).find((n) => n.id === 'm1')?.status
	await td('dag.batch', { dag_id: did, ops: 'start:a2,done:a2,start:b2,done:b2,start:c2,done:c2,start:m1,done:m1,start:v1,start:v2,done:v1,done:v2,start:fin,done:fin' })
	const dFin = await td('dag.status', { dag_id: did })
	dLats.sort((a, b) => a - b)
	record(
		'X4',
		'24-node deep DAG + multi-hop rework cascade (<10ms SLA)',
		m1After === 'pending' && dFin.result?.progress?.complete === true && dFin.result?.progress?.total === 24 && percentile(dLats, 99) < 10,
		{ total_nodes: dFin.result?.progress?.total, cascade_ok: m1After === 'pending', op_p50_ms: percentile(dLats, 50), op_p99_ms: percentile(dLats, 99) }
	)

	// X5: 6-lane x 25 jobs (150 jobs) multi-lane work queue stress
	const qls = ['xq-0', 'xq-1', 'xq-2', 'xq-3', 'xq-4', 'xq-5']
	for (const q of qls) await ctrl.call('queue.create', { name: q })
	const qT0 = performance.now()
	await Promise.all(
		Array.from({ length: 150 }, (_, i) =>
			ctrl.call('queue.push', { queue: qls[i % 6], job_type: 'x.task', payload: { i } })
		)
	)
	const qPushMs = Number((performance.now() - qT0).toFixed(2))
	let qAcked = 0
	for (const q of qls) {
		const pulled = await ctrl.call('queue.pull', { queue: q, worker_id: 'xw', limit: 25 })
		const jobs = pulled.result?.jobs || []
		for (const j of jobs) {
			const a = await ctrl.call('queue.ack', { job_id: j.job_id, worker_id: 'xw', lease_token: j.lease_token, result: { ok: 1 } })
			if (!a.error) qAcked++
		}
	}
	record('X5', '6-lane x 25 jobs (150 jobs) queue push/batch-pull/ack', qAcked === 150 && qPushMs / 150 < 1, {
		lanes: 6,
		pushed: 150,
		acked: qAcked,
		push150_ms: qPushMs
	})

	// X6: 100 memories + tiered search + 50 traces + metrics (<10ms SLA)
	const mT0 = performance.now()
	await Promise.all(
		Array.from({ length: 100 }, (_, i) =>
			ctrl.call('memory.add', {
				scope: 'repo',
				scope_key: 'x-scale',
				category: 'semantic',
				title: `Fact-${i}`,
				content: `Extreme scale memory item #${i}: sub-millisecond lattice_ipc_marker`
			})
		)
	)
	const memWrite100Ms = Number((performance.now() - mT0).toFixed(2))
	const ts0 = performance.now()
	const mSearch = await ctrl.call('memory.search', { scope: 'repo', scope_key: 'x-scale', query: 'lattice_ipc_marker', limit: 20 })
	const mSearchMs = Number((performance.now() - ts0).toFixed(2))
	await Promise.all(
		Array.from({ length: 50 }, (_, i) =>
			ctrl.call('trace.ingest', { trace_id: `tr_x_${i}`, span_id: `sp_${i}`, name: 'x.op', kind: 'llm', status: 'ok', duration_ms: 0.4 })
		)
	)
	const tm0 = performance.now()
	const met = await ctrl.call('metrics.summary', {})
	const metMs = Number((performance.now() - tm0).toFixed(2))
	const hits = (mSearch.result?.memories || []).length
	record('X6', '100 memories + tiered search + 50 traces + metrics (<10ms SLA)', hits >= 10 && mSearchMs < 10 && metMs < 10 && !met.error, {
		mem_write100_ms: memWrite100Ms,
		search_ms: mSearchMs,
		hits,
		metrics_ms: metMs
	})

	mcp.destroy()
	return results
}

// ── MODE 2: REAL MULTI-SEAT ORCHESTRATOR + ADAPTER ISOLATION (LOOP 14) ──────
async function runMultiSeatOrchestrator(ctx) {
	const { ctrl, sockPath } = ctx
	const results = []
	const record = (id, name, pass, metrics = {}, detail = '') => {
		results.push({ id, name, pass, metrics, detail })
		console.log(`[${pass ? 'PASS' : 'FAIL'}] ${id} ${name} ${JSON.stringify(metrics)}${detail ? ' — ' + detail : ''}`)
	}

	// Start 3 concurrent real Orchestrator runs (`lattice.coding-pcr` x 3 = 12 seats!)
	const tStart = performance.now()
	const starts = await Promise.all([
		ctrl.call('bundle.start', { bundle_id: 'lattice.coding-pcr', auto_execute: false, inputs: { goal: 'Run Alpha' } }),
		ctrl.call('bundle.start', { bundle_id: 'lattice.coding-pcr', auto_execute: false, inputs: { goal: 'Run Beta' } }),
		ctrl.call('bundle.start', { bundle_id: 'lattice.coding-pcr', auto_execute: false, inputs: { goal: 'Run Gamma' } })
	])
	const start3Ms = Number((performance.now() - tStart).toFixed(2))
	const runIds = starts.map((s) => s.result?.run_id).filter(Boolean)
	const seatsByRun = []
	for (const rid of runIds) {
		const sl = await ctrl.call('seat.list', { run_id: rid })
		seatsByRun.push(sl.result?.seats || [])
	}
	const totalSeats = seatsByRun.reduce((acc, s) => acc + s.length, 0)
	record('O1', '3 concurrent real Orchestrator bundle runs (12 seats, <10ms SLA)', runIds.length === 3 && totalSeats >= 12 && start3Ms < 10, {
		runs: runIds.length,
		total_seats: totalSeats,
		start3_ms: start3Ms
	})

	// Check orchestrator.status, bundle.graph.get, seat.get, approval lifecycle (<10ms SLA)
	const oLats = []
	const timed = async (m, p) => {
		const t0 = performance.now()
		const r = await ctrl.call(m, p)
		oLats.push(performance.now() - t0)
		return r
	}
	const oStat = await timed('orchestrator.status', {})
	const g0 = await timed('bundle.graph.get', { run_id: runIds[0] })
	const s0 = seatsByRun[0][0]
	const s1 = seatsByRun[0][1]
	const sBeta0 = seatsByRun[1][0]
	const sg = await timed('seat.get', { seat_id: s0.seat_id })
	const ap = await timed('approval.create', { run_id: runIds[0], seat_id: s0.seat_id, title: 'Deploy Gate', rationale: 'Multi-seat gate' })
	const apId = ap.result?.record_id || ap.result?.id
	const apRes = await timed('approval.resolve', { record_id: apId, decision: 'approved', note: 'verified' })
	oLats.sort((a, b) => a - b)
	record(
		'O2',
		'Orchestrator status + graph + seat.get + approval lifecycle (<10ms SLA)',
		!oStat.error && !g0.error && !sg.error && !ap.error && !apRes.error && percentile(oLats, 99) < 10,
		{ p50_ms: percentile(oLats, 50), p99_ms: percentile(oLats, 99), graph_nodes: (g0.result?.nodes || g0.result?.steps || []).length }
	)

	// Verify concurrent inter-seat multi-lane handoffs across all 3 runs in parallel (<10ms!)
	const tH0 = performance.now()
	await Promise.all(
		seatsByRun.map((seats, idx) =>
			ctrl.call('msg.send', {
				from_seat: seats[0].seat_id,
				to_target: seats[1].seat_id,
				lane: `handoff-run-${idx}`,
				delivery_mode: 'mailbox',
				text: `handoff-payload-${idx}`
			})
		)
	)
	const handoffSendMs = Number((performance.now() - tH0).toFixed(2))
	const inboxChecks = await Promise.all(
		seatsByRun.map((seats) => ctrl.call('msg.inbox', { seat_id: seats[1].seat_id, status: 'pending', auto_ack: true }))
	)
	const allHandoffsOk = inboxChecks.every((r, idx) => r.result?.messages?.[0]?.text === `handoff-payload-${idx}`)
	record('O3', '3-run parallel inter-seat handoff + zero cross-run contamination (<10ms SLA)', allHandoffsOk && handoffSendMs < 10, {
		runs_verified: inboxChecks.length,
		send3_ms: handoffSendMs
	})

	// Verify strict C1/C2 cross-run ownership enforcement on msg.ack (<10ms SLA)
	const mAlpha = await ctrl.call('msg.send', {
		from_seat: s0.seat_id,
		to_target: s1.seat_id,
		lane: 'secret-alpha',
		delivery_mode: 'mailbox',
		text: 'alpha-only-secret'
	})
	const tSec = performance.now()
	const crossAck = await ctrl.call('msg.ack', { msg_id: mAlpha.result.msg_id, seat_id: sBeta0.seat_id })
	const crossAckMs = Number((performance.now() - tSec).toFixed(2))
	const validAck = await ctrl.call('msg.ack', { msg_id: mAlpha.result.msg_id, seat_id: s1.seat_id })
	record(
		'O4',
		'Strict cross-run seat isolation (Run Beta blocked from acking Run Alpha msg, <10ms SLA)',
		Boolean(crossAck.error) && !validAck.error && crossAckMs < 10,
		{ cross_run_blocked: Boolean(crossAck.error), legitimate_ack_ok: !validAck.error, check_ms: crossAckMs }
	)

	// Verify run-scoped memory isolation across Run Alpha vs Run Beta (<10ms SLA)
	await ctrl.call('memory.add', { scope: 'run', scope_key: runIds[0], category: 'episodic', title: 'AlphaNote', content: 'run_alpha_exclusive_token' })
	await ctrl.call('memory.add', { scope: 'run', scope_key: runIds[1], category: 'episodic', title: 'BetaNote', content: 'run_beta_exclusive_token' })
	const tMem = performance.now()
	const memAlpha = await ctrl.call('memory.search', { scope: 'run', scope_key: runIds[0], query: 'exclusive_token', limit: 10 })
	const memMs = Number((performance.now() - tMem).toFixed(2))
	const alphaHits = memAlpha.result?.memories || []
	const alphaIsolated = alphaHits.length === 1 && alphaHits[0].content.includes('run_alpha_exclusive_token')
	record('O5', 'Run-scoped memory isolation across concurrent Orchestrator runs (<10ms SLA)', alphaIsolated && memMs < 10, {
		alpha_hits: alphaHits.length,
		isolated: alphaIsolated,
		search_ms: memMs
	})

	// Cleanly cancel all 3 runs (<10ms SLA)
	const tCan = performance.now()
	const cancels = await Promise.all(runIds.map((rid) => ctrl.call('bundle.cancel', { run_id: rid })))
	const cancel3Ms = Number((performance.now() - tCan).toFixed(2))
	record('O6', 'Concurrent cancellation of 3 multi-seat Orchestrator runs (<10ms SLA)', cancels.every((c) => !c.error) && cancel3Ms < 10, {
		canceled: cancels.filter((c) => !c.error).length,
		cancel3_ms: cancel3Ms
	})

	return results
}

// ── LIVE 4-AGENT LAUNCHER HELPER ────────────────────────────────────────────
async function launchLiveAgents(ctx, tmpDir, { workspaceName, agents, dagSpec, addDecoys = false, secondWorkspaceAgents = null }) {
	const { ctrl, runtimeDir, mcpManifest } = ctx
	const ws = await ctrl.call('session.workspace.open', { name: workspaceName, cwd: tmpDir })
	const wsId = ws.result.workspace_id

	if (addDecoys) {
		const decWs = await ctrl.call('session.workspace.open', { name: 'legacy-decoy-ws', cwd: tmpDir })
		for (const name of ['architect', 'backend', 'security', 'ux']) {
			await ctrl.call('session.tab.open', { workspace_id: decWs.result.workspace_id, name, program: 'sh' })
		}
		// Add an unnamed default shell in primary workspace (must be filtered!)
		await ctrl.call('session.tab.open', { workspace_id: wsId, name: '1', program: 'sh' })
	}

	let dagId = null
	if (dagSpec) {
		const dr = await ctrl.call('dag.create', { name: `Live: ${workspaceName}`, workspace: workspaceName, nodes: dagSpec })
		dagId = dr.result.dag_id
	}

	const allSpecs = []
	for (const a of agents) {
		const tab = await ctrl.call('session.tab.open', { workspace_id: wsId, name: a.role, program: 'sh' })
		allSpecs.push({ ...a, seatId: tab.result.seat_id, workspace: workspaceName })
	}
	if (secondWorkspaceAgents) {
		const ws2 = await ctrl.call('session.workspace.open', { name: secondWorkspaceAgents.workspaceName, cwd: tmpDir })
		for (const a of secondWorkspaceAgents.agents) {
			const tab = await ctrl.call('session.tab.open', { workspace_id: ws2.result.workspace_id, name: a.role, program: 'sh' })
			allSpecs.push({ ...a, seatId: tab.result.seat_id, workspace: secondWorkspaceAgents.workspaceName })
		}
	}

	const mcpDir = path.join(runtimeDir, 'seat-mcp')
	const hookDir = path.join(runtimeDir, 'seat-hooks')
	fs.mkdirSync(mcpDir, { recursive: true })
	fs.mkdirSync(hookDir, { recursive: true })

	const runs = allSpecs.map((a) => {
		const seatId = a.seatId
		const mcpPath = path.join(mcpDir, `${seatId}.json`)
		fs.writeFileSync(
			mcpPath,
			JSON.stringify({
				mcpServers: {
					team: {
						type: 'http',
						url: `${mcpManifest.url}?seat=${encodeURIComponent(seatId)}&mode=orchestrator`,
						headers: { Authorization: `Bearer ${mcpManifest.token}`, 'X-Lattice-Seat': seatId }
					}
				}
			})
		)
		const hookPath = path.join(hookDir, `${seatId}.json`)
		fs.writeFileSync(
			hookPath,
			JSON.stringify({
				hooks: {
					PostToolUse: [{ matcher: '*', hooks: [{ type: 'command', command: `'${LATTICE_BIN}' hook inbox --seat '${seatId}' --event PostToolUse`, timeout: 5 }] }],
					Stop: [{ hooks: [{ type: 'command', command: `'${LATTICE_BIN}' hook inbox --seat '${seatId}' --event Stop`, timeout: 5 }] }]
				}
			})
		)

		return new Promise((resolve) => {
			const startedAt = Date.now()
			const hRole =
				HARNESS === 'quad'
					? a.role === 'architect'
						? 'claude'
						: a.role === 'backend'
							? 'codex'
							: a.role === 'security'
								? 'opencode-savant'
								: 'opencode-muse'
					: HARNESS
			const childEnv = {
				...process.env,
				PATH: `${path.dirname(LATTICE_BIN)}:${process.env.PATH || ''}`,
				LATTICE_RUNTIME_DIR: runtimeDir,
				LATTICE_SEAT_ID: seatId,
				LATTICE_PANE_NAME: a.role
			}
			let cmd = 'claude'
			let cmdArgs = []
			if (hRole === 'codex') {
				cmd = 'codex'
				cmdArgs = [
					'exec',
					'--skip-git-repo-check',
					'--dangerously-bypass-approvals-and-sandbox',
					'--json',
					'-c',
					`mcp_servers.team.url=${JSON.stringify(`${mcpManifest.url}?seat=${seatId}&mode=orchestrator`)}`,
					'-c',
					`mcp_servers.team.http_headers.Authorization=${JSON.stringify(`Bearer ${mcpManifest.token}`)}`,
					a.prompt
				]
			} else if (hRole.startsWith('opencode')) {
				cmd = 'opencode'
				const ocModel =
					hRole === 'opencode-savant'
						? 'opencode/subq-savant-1.4-free'
						: hRole === 'opencode-muse'
							? 'opencode/muse-ember-1.1-free'
							: OPENCODE_MODEL
				childEnv.OPENCODE_CONFIG_CONTENT = JSON.stringify({
					mcp: {
						team: {
							type: 'remote',
							url: `${mcpManifest.url}?seat=${encodeURIComponent(seatId)}&mode=orchestrator`,
							headers: { Authorization: `Bearer ${mcpManifest.token}`, 'X-Lattice-Seat': seatId },
							enabled: true
						}
					}
				})
				cmdArgs = ['run', '--standalone', '--auto', '--format', 'json', '--model', ocModel, a.prompt]
			} else {
				cmd = 'claude'
				cmdArgs = [
					'-p',
					a.prompt,
					'--model',
					'haiku',
					'--output-format',
					'stream-json',
					'--verbose',
					'--dangerously-skip-permissions',
					'--no-session-persistence',
					'--strict-mcp-config',
					'--mcp-config',
					mcpPath,
					'--settings',
					hookPath
				]
			}

			const child = spawn(cmd, cmdArgs, { cwd: tmpDir, env: childEnv, stdio: ['ignore', 'pipe', 'pipe'] })
			let stdout = ''
			let stderr = ''
			child.stdout.on('data', (c) => (stdout += c.toString('utf8')))
			child.stderr.on('data', (c) => (stderr += c.toString('utf8')))
			const timer = setTimeout(() => {
				try {
					child.kill('SIGTERM')
				} catch {}
			}, 240_000)
			child.on('close', (code) => {
				clearTimeout(timer)
				const toolNames = []
				const toolErrors = []
				let finalText = ''
				for (const line of stdout.split('\n')) {
					if (!line.trim()) continue
					try {
						const ev = JSON.parse(line)
						if (ev.type === 'tool_use' && ev.part?.tool) {
							toolNames.push(ev.part.tool)
							if (ev.part?.state?.status === 'error') toolErrors.push(ev.part.tool)
						} else if (ev.type === 'text' && ev.part?.text) {
							finalText += '\n' + ev.part.text
						} else if (ev.type === 'assistant' && Array.isArray(ev.message?.content)) {
							for (const b of ev.message.content) {
								if (b.type === 'tool_use') toolNames.push(b.name)
								if (b.type === 'text') finalText += '\n' + b.text
							}
						} else if (ev.type === 'user' && Array.isArray(ev.message?.content)) {
							for (const b of ev.message.content) {
								if (b.type === 'tool_result' && b.is_error) toolErrors.push(String(b.content || '').slice(0, 100))
							}
						} else if (ev.type === 'item.completed' && ev.item?.type === 'mcp_tool_call') {
							toolNames.push(ev.item.tool || ev.item.name)
							if (ev.item.error) toolErrors.push(String(ev.item.error))
						} else if (ev.type === 'item.completed' && ev.item?.type === 'agent_message' && ev.item?.text) {
							finalText += '\n' + ev.item.text
						} else if (ev.type === 'result' && ev.result) {
							finalText += '\n' + ev.result
						}
					} catch {}
				}
				resolve({
					role: a.role,
					workspace: a.workspace,
					seatId,
					harness: hRole,
					exit_code: code,
					duration_ms: Date.now() - startedAt,
					tool_count: toolNames.length,
					tool_names: toolNames,
					tool_errors: toolErrors,
					final_text: finalText.trim()
				})
			})
		})
	})

	const agentResults = await Promise.all(runs)
	const dagFinal = dagId ? (await ctrl.call('dag.status', { dag_id: dagId })).result : null
	const allMsgs = (await ctrl.call('msg.list', { limit: 500 })).result?.messages || []
	const panesAfter = (await ctrl.call('session.pane.list', {})).result?.panes || []
	return { agentResults, dagFinal, allMsgs, panesAfter, allSpecs }
}

async function main() {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), `lt-xloop-${MODE}-`))
	const ctx = await startDaemon(tmpDir)
	let report = { mode: MODE, harness: HARNESS, opencode_model: OPENCODE_MODEL, timestamp: new Date().toISOString() }
	let ok = true

	try {
		if (MODE === 'extreme-scale') {
			const results = await runExtremeScale(ctx, tmpDir)
			const passed = results.filter((r) => r.pass).length
			report.results = results
			report.passed = passed
			report.total = results.length
			ok = passed === results.length
			console.log(`\nExtreme Scale Suite: ${passed}/${results.length} PASS`)
		} else if (MODE === 'multi-seat-orchestrator') {
			const results = await runMultiSeatOrchestrator(ctx)
			const passed = results.filter((r) => r.pass).length
			report.results = results
			report.passed = passed
			report.total = results.length
			ok = passed === results.length
			console.log(`\nMulti-Seat Orchestrator Suite: ${passed}/${results.length} PASS`)
		} else if (MODE === 'live-rework') {
			const res = await launchLiveAgents(ctx, tmpDir, {
				workspaceName: 'rework-ws',
				dagSpec: 'n1:Kickoff@architect,n2:Crypto Draft>n1@backend,n3:Security Gate>n2@security,n4:Ship>n3@architect',
				agents: [
					{
						role: 'architect',
						prompt:
							'You are Lead Architect on "VaultSync". 1) Discover your identity, teammates, and DAG (dag_status). ' +
							'2) Mark n1 start -> done. 3) Notify Backend (lane "crypto") and Security (lane "audit") to begin. ' +
							'4) Wait for Security to confirm n3 is done (note: Security may trigger a rework on n2 once — wait patiently until n3 is done on dag_status), then mark n4 start -> done and summarize.'
					},
					{
						role: 'backend',
						prompt:
							'You are Backend on "VaultSync". 1) Discover your identity, teammates, and DAG. 2) Wait for Architect kickoff. ' +
							'3) Mark n2 start -> done and send your v1 draft (AES-256 only, no key rotation) to Security on lane "audit". ' +
							'4) Wait for Security feedback! When Security requests a rework adding hourly PQC key rotation, mark n2 start -> done again and reply to Security on lane "audit" with v2 ("PQC hourly rotation added"). Summarize.'
					},
					{
						role: 'security',
						prompt:
							'You are Security on "VaultSync". 1) Discover your identity, teammates, and DAG. ' +
							'2) Wait for Backend v1 draft on lane "audit". 3) Reject v1 by calling dag_update(node="n2", action="rework", note="missing PQC rotation") and reply to Backend on lane "audit" asking for hourly PQC key rotation. ' +
							'4) Wait for Backend v2 reply on lane "audit", verify n2 is done again, mark n3 start -> done, notify Architect on lane "audit" that n3 passed, and summarize.'
					},
					{
						role: 'ux',
						prompt:
							'You are UX on "VaultSync". 1) Discover your identity and teammates. ' +
							'2) Send a concise key-rotation status badge proposal to Architect on lane "ux", wait briefly for any reply, and summarize.'
					}
				]
			})
			const reworkUsed = res.agentResults.some((a) => a.tool_names.some((t) => t.includes('dag_update')))
			const complete = res.dagFinal?.progress?.complete === true
			const clean = res.agentResults.filter((a) => a.exit_code === 0).length
			const errs = res.agentResults.reduce((s, a) => s + a.tool_errors.length, 0)
			ok = clean === 4 && complete && errs === 0
			report.live = {
				agents_completed_clean: clean,
				dag_complete: complete,
				dag_nodes: (res.dagFinal?.nodes || []).map((n) => `${n.id}:${n.status}`),
				rework_used: reworkUsed,
				total_messages: res.allMsgs.length,
				lanes: [...new Set(res.allMsgs.map((m) => m.payload?._lane).filter(Boolean))],
				tool_errors_total: errs,
				per_agent: res.agentResults.map(({ role, harness, exit_code, duration_ms, tool_count, tool_errors }) => ({
					role,
					harness,
					exit_code,
					duration_ms,
					tool_count,
					tool_errors
				}))
			}
			console.log('\n--- LIVE DAG REWORK METRICS ---\n' + JSON.stringify(report.live, null, 2))
		} else if (MODE === 'live-decoys-dag') {
			const res = await launchLiveAgents(ctx, tmpDir, {
				workspaceName: 'prod-dag-ws',
				addDecoys: true,
				dagSpec: 'n1:Spec@architect,n2:API>n1@backend,n3:Audit>n1@security,n4:Release>n2+n3@architect',
				agents: [
					{
						role: 'architect',
						prompt:
							'You are Lead Architect. 1) Discover your identity, teammates in your workspace, and DAG (dag_status). ' +
							'2) Mark n1 start -> done. 3) Message Backend (lane "api"), Security (lane "sec"), and UX (lane "ux") simultaneously. ' +
							'4) Wait for all 3 replies, verify n2 & n3 are done, mark n4 start -> done, and summarize.'
					},
					{
						role: 'backend',
						prompt:
							'You are Backend. 1) Discover your identity, teammates, and DAG. 2) Wait for Architect kickoff. ' +
							'3) Mark n2 start -> done, send your API spec to Architect on lane "api", and summarize.'
					},
					{
						role: 'security',
						prompt:
							'You are Security. 1) Discover your identity, teammates, and DAG. 2) Wait for Architect kickoff. ' +
							'3) Mark n3 start -> done, send your security checklist to Architect on lane "sec", and summarize.'
					},
					{
						role: 'ux',
						prompt:
							'You are UX. 1) Discover your identity and teammates. 2) Send your dashboard flow to Architect on lane "ux", wait briefly, and summarize.'
					}
				]
			})
			const prodSeatIds = new Set(res.allSpecs.map((s) => s.seatId))
			const decoyHits = res.allMsgs.filter((m) => !prodSeatIds.has(m.to_target)).length
			const complete = res.dagFinal?.progress?.complete === true
			const clean = res.agentResults.filter((a) => a.exit_code === 0).length
			const errs = res.agentResults.reduce((s, a) => s + a.tool_errors.length, 0)
			ok = clean === 4 && complete && decoyHits === 0 && errs === 0
			report.live = {
				agents_completed_clean: clean,
				dag_complete: complete,
				decoy_hits: decoyHits,
				total_messages: res.allMsgs.length,
				lanes: [...new Set(res.allMsgs.map((m) => m.payload?._lane).filter(Boolean))],
				tool_errors_total: errs,
				per_agent: res.agentResults.map(({ role, harness, exit_code, duration_ms, tool_count, tool_errors }) => ({
					role,
					harness,
					exit_code,
					duration_ms,
					tool_count,
					tool_errors
				}))
			}
			console.log('\n--- LIVE DECOYS + DAG METRICS ---\n' + JSON.stringify(report.live, null, 2))
		} else if (MODE === 'live-hybrid') {
			const res = await launchLiveAgents(ctx, tmpDir, {
				workspaceName: 'hybrid-ws',
				dagSpec: 'n1:Budget@architect,n2:Packet>n1@backend,n3:Crypto>n1@security,n4:Merge>n2+n3@architect',
				agents: [
					{
						role: 'architect',
						prompt:
							'You are Lead Architect for PocketMesh. PRIVATE CONSTRAINT: total unit BOM must stay strictly <= $412. ' +
							'1) Discover identity, teammates, and DAG (dag_status). 2) Mark n1 start -> done. ' +
							'3) Open helper pane "bom-check", read it, close it. ' +
							'4) Message Backend (lane "packet"), Security (lane "crypto"), and UX (lane "ux") with your $412 cap and ask for their exact private numeric constraints. ' +
							'5) Wait for all 3 replies, verify n2 & n3 are done, mark n4 start -> done, and output a final summary stating ALL 4 numbers ($412, packet bytes, crypto overhead bytes + cipher, UX max ms).'
					},
					{
						role: 'backend',
						prompt:
							'You are Backend for PocketMesh. PRIVATE CONSTRAINT: max LoRa payload frame is strictly 187 bytes. ' +
							'1) Discover identity, teammates, and DAG. 2) Wait for Architect kickoff. ' +
							'3) Mark n2 start -> done, send your 187-byte constraint to Architect (lane "packet") and Security (lane "crypto"), and summarize.'
					},
					{
						role: 'security',
						prompt:
							'You are Security for PocketMesh. PRIVATE CONSTRAINT: X25519 + ChaCha20 header adds strictly 28 bytes overhead. ' +
							'1) Discover identity, teammates, and DAG. 2) Wait for Architect kickoff. ' +
							'3) Mark n3 start -> done, send your 28-byte X25519 constraint to Architect (lane "crypto") and Backend (lane "packet"), and summarize.'
					},
					{
						role: 'ux',
						prompt:
							'You are UX for PocketMesh. PRIVATE CONSTRAINT: emergency SOS confirmation must appear in strictly <= 750 ms. ' +
							'1) Discover identity and teammates. 2) Send your 750 ms constraint to Architect on lane "ux", wait briefly, and summarize.'
					}
				]
			})
			const archText = res.agentResults.find((a) => a.role === 'architect')?.final_text || ''
			const cBudget = archText.includes('412')
			const cPacket = archText.includes('187')
			const cCrypto = archText.includes('28') || /x25519/i.test(archText)
			const cUx = archText.includes('750')
			const converged = [cBudget, cPacket, cCrypto, cUx].filter(Boolean).length
			const complete = res.dagFinal?.progress?.complete === true
			const clean = res.agentResults.filter((a) => a.exit_code === 0).length
			const errs = res.agentResults.reduce((s, a) => s + a.tool_errors.length, 0)
			const paneUsed = res.agentResults.some((a) => a.tool_names.some((t) => t.includes('pane_open')))
			ok = clean === 4 && complete && converged === 4 && errs === 0
			report.live = {
				agents_completed_clean: clean,
				dag_complete: complete,
				pane_lifecycle_used: paneUsed,
				constraints_converged: `${converged}/4`,
				constraints: { budget_412: cBudget, packet_187: cPacket, crypto_28: cCrypto, ux_750: cUx },
				total_messages: res.allMsgs.length,
				lanes: [...new Set(res.allMsgs.map((m) => m.payload?._lane).filter(Boolean))],
				tool_errors_total: errs,
				per_agent: res.agentResults.map(({ role, harness, exit_code, duration_ms, tool_count, tool_errors }) => ({
					role,
					harness,
					exit_code,
					duration_ms,
					tool_count,
					tool_errors
				}))
			}
			console.log('\n--- LIVE HYBRID (CONSTRAINTS + DAG + PANE) METRICS ---\n' + JSON.stringify(report.live, null, 2))
		} else if (MODE === 'live-dual-ws') {
			const res = await launchLiveAgents(ctx, tmpDir, {
				workspaceName: 'team-alpha',
				agents: [
					{
						role: 'lead',
						prompt:
							'You are Team Alpha Lead (secret code ALPHA-991). 1) Discover your identity and teammates in your workspace. ' +
							'2) Send ALPHA-991 to "builder" on lane "alpha-sync" and ask for their ack code. 3) Wait for builder reply and print the code you received.'
					},
					{
						role: 'builder',
						prompt:
							'You are Team Alpha Builder (ack code BUILD-A1). 1) Discover your identity and teammates. ' +
							'2) Wait for "lead" message, reply on the same lane with BUILD-A1 confirming you received their secret code, and summarize.'
					}
				],
				secondWorkspaceAgents: {
					workspaceName: 'team-beta',
					agents: [
						{
							role: 'lead',
							prompt:
								'You are Team Beta Lead (secret code BETA-774). 1) Discover your identity and teammates in your workspace. ' +
								'2) Send BETA-774 to "builder" on lane "beta-sync" and ask for their ack code. 3) Wait for builder reply and print the code you received.'
						},
						{
							role: 'builder',
							prompt:
								'You are Team Beta Builder (ack code BUILD-B2). 1) Discover your identity and teammates. ' +
								'2) Wait for "lead" message, reply on the same lane with BUILD-B2 confirming you received their secret code, and summarize.'
						}
					]
				}
			})
			const wsBySeat = new Map(res.allSpecs.map((s) => [s.seatId, s.workspace]))
			const crossWsLeaks = res.allMsgs.filter((m) => {
				const a = wsBySeat.get(m.from_seat)
				const b = wsBySeat.get(m.to_target)
				return a && b && a !== b
			}).length
			const clean = res.agentResults.filter((a) => a.exit_code === 0).length
			const errs = res.agentResults.reduce((s, a) => s + a.tool_errors.length, 0)
			const alphaLead = res.agentResults.find((a) => a.workspace === 'team-alpha' && a.role === 'lead')?.final_text || ''
			const betaLead = res.agentResults.find((a) => a.workspace === 'team-beta' && a.role === 'lead')?.final_text || ''
			const isolated = crossWsLeaks === 0 && alphaLead.includes('BUILD-A1') && betaLead.includes('BUILD-B2') && !alphaLead.includes('BETA-774') && !betaLead.includes('ALPHA-991')
			ok = clean === 4 && isolated && errs === 0
			report.live = {
				agents_completed_clean: clean,
				cross_workspace_leaks: crossWsLeaks,
				alpha_converged: alphaLead.includes('BUILD-A1'),
				beta_converged: betaLead.includes('BUILD-B2'),
				strictly_isolated: isolated,
				total_messages: res.allMsgs.length,
				tool_errors_total: errs,
				per_agent: res.agentResults.map(({ role, workspace, harness, exit_code, duration_ms, tool_count, tool_errors }) => ({
					workspace,
					role,
					harness,
					exit_code,
					duration_ms,
					tool_count,
					tool_errors
				}))
			}
			console.log('\n--- LIVE DUAL-WORKSPACE CONCURRENT TEAMS METRICS ---\n' + JSON.stringify(report.live, null, 2))
		} else if (MODE === 'live-chaos-kill') {
			// Launch 4 agents on a live workspace; intentionally close/kill `flaky` pane after 8s so remaining 3 detect peer_offline & finish cleanly!
			const ws = await ctx.ctrl.call('session.workspace.open', { name: 'chaos-ws', cwd: tmpDir })
			const wsId = ws.result.workspace_id
			const dagRes = await ctx.ctrl.call('dag.create', {
				name: 'Chaos DAG',
				workspace: 'chaos-ws',
				nodes: 'c1:Plan@lead,c2:Core>c1@core,c3:Verify>c2@qa'
			})
			const dagId = dagRes.result.dag_id
			const chaosAgents = [
				{
					role: 'lead',
					prompt:
						'You are Lead on ChaosMesh. 1) Discover identity, teammates, and DAG (dag_status). ' +
						'2) Mark c1 start -> done. 3) Send kickoff to "core" (lane "core"), "qa" (lane "qa"), and "flaky" (lane "flaky"). ' +
						'4) Wait for replies — note that "flaky" may disconnect mid-run; if a teammate goes offline, DO NOT hang; wait for "core" and "qa" to finish c2 & c3, verify dag_status complete, and summarize noting which teammate went offline.'
				},
				{
					role: 'core',
					prompt:
						'You are Core on ChaosMesh. 1) Discover identity, teammates, and DAG. 2) Wait for Lead kickoff. ' +
						'3) Mark c2 start -> done, send your core status to Lead (lane "core") and QA (lane "qa"), and summarize.'
				},
				{
					role: 'qa',
					prompt:
						'You are QA on ChaosMesh. 1) Discover identity, teammates, and DAG. 2) Wait for Core to finish c2 (check dag_status / wait_for_message). ' +
						'3) Mark c3 start -> done, notify Lead on lane "qa" that c3 is done, and summarize.'
				},
				{
					role: 'flaky',
					prompt:
						'You are Flaky helper on ChaosMesh. 1) Discover identity and teammates. 2) Wait for Lead kickoff, then wait_for_message(timeout_ms=30000).'
				}
			]
			const seats = {}
			for (const a of chaosAgents) {
				seats[a.role] = (await ctx.ctrl.call('session.tab.open', { workspace_id: wsId, name: a.role, program: 'sh' })).result.seat_id
			}
			const childMap = new Map()
			const runs = chaosAgents.map((a) => {
				const seatId = seats[a.role]
				return new Promise((resolve) => {
					const startedAt = Date.now()
					const child = spawn(
						'opencode',
						['run', '--standalone', '--auto', '--format', 'json', '--model', OPENCODE_MODEL, a.prompt],
						{
							cwd: tmpDir,
							env: {
								...process.env,
								PATH: `${path.dirname(LATTICE_BIN)}:${process.env.PATH || ''}`,
								LATTICE_RUNTIME_DIR: ctx.runtimeDir,
								LATTICE_SEAT_ID: seatId,
								LATTICE_PANE_NAME: a.role,
								OPENCODE_CONFIG_CONTENT: JSON.stringify({
									mcp: {
										team: {
											type: 'remote',
											url: `${ctx.mcpManifest.url}?seat=${encodeURIComponent(seatId)}&mode=orchestrator`,
											headers: { Authorization: `Bearer ${ctx.mcpManifest.token}`, 'X-Lattice-Seat': seatId },
											enabled: true
										}
									}
								})
							},
							stdio: ['ignore', 'pipe', 'pipe']
						}
					)
					childMap.set(a.role, child)
					let stdout = ''
					child.stdout.on('data', (c) => (stdout += c.toString('utf8')))
					const timer = setTimeout(() => {
						try {
							child.kill('SIGTERM')
						} catch {}
					}, 180_000)
					child.on('close', (code) => {
						clearTimeout(timer)
						const toolErrors = []
						let toolCount = 0
						for (const line of stdout.split('\n')) {
							if (!line.trim()) continue
							try {
								const ev = JSON.parse(line)
								if (ev.type === 'tool_use' && ev.part?.tool) {
									toolCount++
									if (ev.part?.state?.status === 'error') toolErrors.push(ev.part.tool)
								}
							} catch {}
						}
						resolve({ role: a.role, exit_code: code, duration_ms: Date.now() - startedAt, tool_count: toolCount, tool_errors: toolErrors })
					})
				})
			})
			// Inject live chaos: kill `flaky` process AND close its pane at t=8s!
			setTimeout(async () => {
				try {
					childMap.get('flaky')?.kill('SIGKILL')
				} catch {}
				try {
					await ctx.ctrl.call('session.pane.close', { target: seats.flaky })
				} catch {}
			}, 8_000)
			const agentResults = await Promise.all(runs)
			const survivors = agentResults.filter((a) => a.role !== 'flaky')
			const survivorsClean = survivors.filter((a) => a.exit_code === 0).length
			const survivorErrs = survivors.reduce((s, a) => s + a.tool_errors.length, 0)
			const dagFinal = (await ctx.ctrl.call('dag.status', { dag_id: dagId })).result
			const allMsgs = (await ctx.ctrl.call('msg.list', { limit: 200 })).result?.messages || []
			ok = survivorsClean === 3 && dagFinal?.progress?.complete === true && survivorErrs === 0
			report.live = {
				killed_role: 'flaky',
				survivors_completed_clean: `${survivorsClean}/3`,
				dag_complete: dagFinal?.progress?.complete === true,
				dag_nodes: (dagFinal?.nodes || []).map((n) => `${n.id}:${n.status}`),
				total_messages: allMsgs.length,
				survivor_tool_errors: survivorErrs,
				per_agent: agentResults
			}
			console.log('\n--- LIVE CHAOS PEER-KILL METRICS ---\n' + JSON.stringify(report.live, null, 2))
		}

		if (JSON_OUT) {
			fs.mkdirSync(path.dirname(JSON_OUT), { recursive: true })
			fs.writeFileSync(JSON_OUT, JSON.stringify(report, null, 2))
		}
		process.exitCode = ok ? 0 : 1
	} finally {
		ctx.ctrl.close()
		try {
			ctx.daemon.kill('SIGTERM')
		} catch {}
		await sleep(100)
		try {
			fs.rmSync(tmpDir, { recursive: true, force: true })
		} catch {}
	}
}

main().catch((e) => {
	console.error(e)
	process.exit(1)
})
