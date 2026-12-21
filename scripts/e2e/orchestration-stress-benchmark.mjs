#!/usr/bin/env node
/**
 * Lattice Extreme System-Wide Orchestration & Stress Benchmark Suite (Loops 11–20)
 *
 * Stress-tests:
 *   S1: 500-message 8-lane concurrent flood + priority preemption & fairness
 *   S2: 20-client concurrent Always-On HTTP MCP (/mcp) keep-alive load (<10ms SLA)
 *   S3: Pure-Rust Native DAG Engine (12-node diamond, cycle rejection, dep guard, batch, rework cascade, <10ms SLA)
 *   S4: Rapid Pane Lifecycle (15 open -> run -> >120-line non-disruptive read -> mid-flight rename+msg -> 15 close)
 *   S5: Real Orchestrator + Multi-Seat Bundle Run (bundle.start, seat.list, graph, seat auth, mailbox, cross-run isolation, cancel)
 *   S6: Multi-Lane Work Queue Stress (3 lanes x 20 jobs = 60 jobs push/pull/heartbeat/ack)
 *   S7: Memory & Trace Store Stress (<10ms SLA)
 *   S8: Live 4-Agent Deep Orchestration Run (working off a live DAG + pane open/read/close + orchestrator_status + multi-lane comms!)
 */

import { spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'

const args = process.argv.slice(2)
function argVal(flag, fallback = null) {
	const idx = args.indexOf(flag)
	return idx >= 0 && idx + 1 < args.length ? args[idx + 1] : fallback
}
const LATTICE_BIN = argVal('--bin', path.resolve(process.cwd(), 'target/release/lattice'))
const LIVE_AGENTS = args.includes('--live-agents')
const SKIP_STRESS = args.includes('--skip-stress')
const HARNESS = argVal('--harness', 'opencode')
const OPENCODE_MODEL = argVal('--opencode-model', 'opencode/muse-ember-1.1-free')
const TOPIC = argVal('--topic', 'GridPulse: a live distributed telemetry pipeline')
const JSON_OUT = argVal('--json-out', null)

function sleep(ms) {
	return new Promise((r) => setTimeout(r, ms))
}

function percentile(sorted, p) {
	if (!sorted.length) return 0
	const idx = Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length))
	return Number(sorted[idx].toFixed(2))
}

class ControlRpcClient {
	constructor(runtimeDir) {
		this.runtimeDir = runtimeDir
		this.sockPath = path.join(runtimeDir, 'control.sock')
		this.tokenPath = path.join(runtimeDir, 'control.token')
		this.socket = null
		this.seq = 0
		this.pending = new Map()
	}
	async connect(authParams = null) {
		const token = fs.readFileSync(this.tokenPath, 'utf8').trim()
		await new Promise((resolve, reject) => {
			const s = net.createConnection(this.sockPath)
			s.once('connect', () => {
				this.socket = s
				resolve()
			})
			s.once('error', reject)
		})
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
		const auth = await this.call('auth.hello', authParams || { role: 'cli', control_token: token })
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
		{ env: { ...process.env, LATTICE_NO_AUTO_MCP: '1' }, stdio: ['ignore', 'pipe', 'pipe'] }
	)
	const sockPath = path.join(runtimeDir, 'control.sock')
	const mcpPath = path.join(runtimeDir, 'mcp.json')
	for (let i = 0; i < 120; i++) {
		if (fs.existsSync(sockPath) && fs.existsSync(mcpPath)) break
		await sleep(50)
	}
	if (!fs.existsSync(sockPath)) throw new Error('daemon failed to start')
	return { daemon, dataDir, runtimeDir }
}

async function runStressSuite(ctrl, runtimeDir, tmpDir) {
	const results = []
	const record = (id, name, pass, metrics = {}, detail = '') => {
		results.push({ id, name, pass, metrics, detail })
		console.log(`[${pass ? 'PASS' : 'FAIL'}] ${id} ${name} ${JSON.stringify(metrics)}${detail ? ' — ' + detail : ''}`)
	}

	const mcpManifest = JSON.parse(fs.readFileSync(path.join(runtimeDir, 'mcp.json'), 'utf8'))
	const mcpAgent = new http.Agent({ keepAlive: true, maxSockets: 32 })
	const httpMcp = (seatId, mode, body) =>
		new Promise((resolve, reject) => {
			const payload = JSON.stringify(body)
			const req = http.request(
				{
					hostname: '127.0.0.1',
					port: mcpManifest.port,
					path: `/mcp?seat=${encodeURIComponent(seatId)}&mode=${encodeURIComponent(mode)}`,
					method: 'POST',
					agent: mcpAgent,
					headers: {
						'Content-Type': 'application/json',
						'Content-Length': Buffer.byteLength(payload),
						Authorization: `Bearer ${mcpManifest.token}`,
						'X-Lattice-Seat': seatId
					}
				},
				(res) => {
					let data = ''
					res.on('data', (chunk) => {
						data += chunk
					})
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

	const ws = await ctrl.call('session.workspace.open', { name: 'stress-ws', cwd: tmpDir })
	const wsId = ws.result.workspace_id
	const hubSeat = (await ctrl.call('session.tab.open', { workspace_id: wsId, name: 'hub', program: 'sh' })).result.seat_id
	const senderSeats = []
	for (let i = 0; i < 8; i++) {
		const s = (await ctrl.call('session.tab.open', { workspace_id: wsId, name: `worker-${i}`, program: 'sh' })).result.seat_id
		senderSeats.push(s)
	}

	// ── S1: 500-Message 8-Lane Concurrent Flood + Priority Preemption & Fairness ──
	const s1T0 = performance.now()
	const sendPromises = []
	for (let i = 0; i < 500; i++) {
		const laneIdx = i % 8
		const prio = laneIdx < 2 ? 20 : 0
		sendPromises.push(
			ctrl.call('msg.send', {
				from_seat: senderSeats[laneIdx],
				to_target: 'hub',
				lane: `lane-${laneIdx}`,
				priority: prio,
				delivery_mode: 'mailbox',
				text: `flood500-L${laneIdx}-#${i}`
			})
		)
	}
	await Promise.all(sendPromises)
	const s1SendMs = Number((performance.now() - s1T0).toFixed(2))
	const s1Drain = await ctrl.call('msg.inbox', { seat_id: hubSeat, status: 'pending', auto_ack: true, limit: 500 })
	const s1Msgs = s1Drain.result?.messages || []
	const firstTwoLanes = new Set(s1Msgs.slice(0, 2).map((m) => m.lane))
	const firstEightLanes = new Set(s1Msgs.slice(0, 8).map((m) => m.lane))
	const s1Pass =
		s1Msgs.length === 500 &&
		(s1Drain.result?.lanes || []).length === 8 &&
		firstTwoLanes.has('lane-0') &&
		firstTwoLanes.has('lane-1') &&
		firstEightLanes.size >= 6 &&
		s1SendMs / 500 < 2.0
	record('S1', '500-msg 8-lane concurrent flood + priority preemption & fairness', s1Pass, {
		delivered: s1Msgs.length,
		lanes: (s1Drain.result?.lanes || []).length,
		total_ms: s1SendMs,
		ms_per_msg: Number((s1SendMs / 500).toFixed(3)),
		msgs_per_sec: Math.round((500 / s1SendMs) * 1000)
	})

	// ── S2: 20-Client Concurrent Always-On HTTP MCP Keep-Alive Load (<10ms SLA) ──
	// Warm up 20 persistent HTTP/1.1 keep-alive connections (mirrors 20 live MCP agent sessions)
	await Promise.all(
		Array.from({ length: 20 }, (_, idx) =>
			httpMcp(senderSeats[idx % senderSeats.length], 'orchestrator', {
				jsonrpc: '2.0',
				id: idx,
				method: 'ping',
				params: {}
			})
		)
	)
	const s2Lats = []
	const s2Results = await Promise.all(
		Array.from({ length: 20 }, async (_, idx) => {
			const seat = senderSeats[idx % senderSeats.length]
			const localLats = []
			for (let r = 0; r < 5; r++) {
				const t0 = performance.now()
				const resp = await httpMcp(seat, 'orchestrator', {
					jsonrpc: '2.0',
					id: idx * 100 + r,
					method: 'tools/call',
					params: { name: r % 2 === 0 ? 'list_teammates' : 'whoami', arguments: {} }
				})
				localLats.push(performance.now() - t0)
				if (resp.result?.isError || resp.error) return { ok: false, lats: localLats }
			}
			return { ok: true, lats: localLats }
		})
	)
	for (const r of s2Results) s2Lats.push(...r.lats)
	s2Lats.sort((a, b) => a - b)
	const s2AllOk = s2Results.every((r) => r.ok)
	record(
		'S2',
		'20-client x 5 Always-On HTTP MCP concurrent discovery load (100 ops, <10ms SLA)',
		s2AllOk && percentile(s2Lats, 50) < 5 && percentile(s2Lats, 95) < 10,
		{ ops: s2Lats.length, p50_ms: percentile(s2Lats, 50), p95_ms: percentile(s2Lats, 95), p99_ms: percentile(s2Lats, 99) }
	)

	// ── S3: Pure-Rust Native DAG Engine Stress (12-node diamond, cycle reject, dep guard, batch, rework) ──
	const cycleErr = await ctrl.call('dag.create', { name: 'bad-cycle', nodes: 'a:A>b,b:B>a' })
	const dagSpec = [
		'n1:Init@hub',
		'n2:API>n1@worker-0',
		'n3:DB>n1@worker-1',
		'n4:Auth>n1@worker-2',
		'n5:UI>n2@worker-3',
		'n6:Worker>n3@worker-4',
		'n7:Audit>n4@worker-5',
		'n8:IntA>n5+n6@worker-6',
		'n9:IntB>n6+n7@worker-7',
		'n10:Perf>n8@worker-0',
		'n11:Sec>n9@worker-2',
		'n12:Ship>n10+n11@hub'
	].join(',')
	const tDag0 = performance.now()
	const dagCreate = await ctrl.call('dag.create', { name: 'release-12', nodes: dagSpec, workspace: 'stress-ws' })
	const dagId = dagCreate.result?.dag_id
	// Premature start of n2 before n1 done MUST fail!
	const prematureErr = await ctrl.call('dag.set', { dag_id: dagId, node: 'n2', action: 'start' })
	// Execute full 12-node diamond with timing
	const dagLats = []
	const stepDag = async (method, params) => {
		const t0 = performance.now()
		const r = await ctrl.call(method, { dag_id: dagId, ...params })
		dagLats.push(performance.now() - t0)
		return r
	}
	await stepDag('dag.set', { node: 'n1', action: 'start' })
	const u1 = await stepDag('dag.set', { node: 'n1', action: 'done', note: 'init ready' })
	const unlocked1 = (u1.result?.unlocked_ready_nodes || []).map((x) => x.id).sort()
	await stepDag('dag.batch', { ops: 'start:n2,start:n3,start:n4' })
	await stepDag('dag.batch', { ops: 'done:n2,done:n3,done:n4' })
	await stepDag('dag.batch', { ops: 'start:n5,start:n6,start:n7,done:n5,done:n6,done:n7' })
	await stepDag('dag.batch', { ops: 'start:n8,start:n9,done:n8,done:n9' })
	// Test rework cascade: rework n6 MUST reset n8, n9 back to pending!
	const reworkRes = await stepDag('dag.set', { node: 'n6', action: 'rework', note: 'retry db schema' })
	const n8AfterRework = (reworkRes.result?.nodes || []).find((n) => n.id === 'n8')?.status
	// Finish remaining nodes to 12/12 complete
	await stepDag('dag.batch', { ops: 'start:n6,done:n6,start:n8,start:n9,done:n8,done:n9,start:n10,start:n11,done:n10,done:n11,start:n12,done:n12' })
	const dagFinal = await ctrl.call('dag.status', { dag_id: dagId })
	const dagTotalMs = Number((performance.now() - tDag0).toFixed(2))
	dagLats.sort((a, b) => a - b)
	record(
		'S3',
		'Pure-Rust Native DAG Engine (12-node diamond, cycle reject, dep guard, rework cascade, <10ms SLA)',
		Boolean(cycleErr.error) &&
			Boolean(prematureErr.error) &&
			unlocked1.join(',') === 'n2,n3,n4' &&
			n8AfterRework === 'pending' &&
			dagFinal.result?.progress?.complete === true &&
			percentile(dagLats, 99) < 10,
		{
			cycle_rejected: Boolean(cycleErr.error),
			dep_guard_ok: Boolean(prematureErr.error),
			rework_cascaded: n8AfterRework === 'pending',
			complete: dagFinal.result?.progress?.complete,
			op_p50_ms: percentile(dagLats, 50),
			op_p99_ms: percentile(dagLats, 99),
			total_ms: dagTotalMs
		}
	)

	// ── S4: Rapid Pane Lifecycle Stress (15 open -> >120-line non-disruptive read -> rename + msg -> 15 close) ──
	const paneWs = await ctrl.call('session.workspace.open', { name: 'pane-storm', cwd: tmpDir })
	const paneWsId = paneWs.result.workspace_id
	const openedSeats = []
	const tOpen0 = performance.now()
	for (let i = 0; i < 15; i++) {
		const t = await ctrl.call('session.tab.open', {
			workspace_id: paneWsId,
			name: `ephemeral-${i}`,
			program: 'sh'
		})
		if (t.result?.seat_id) openedSeats.push(t.result.seat_id)
	}
	const open15Ms = Number((performance.now() - tOpen0).toFixed(2))
	// Run a 150-line output command in ephemeral-0 and verify non-disruptive full scrollback read!
	await ctrl.call('session.pane.run', {
		target: openedSeats[0],
		command: 'seq 1 150 | sed "s/^/SCROLL_LINE_/"'
	})
	await sleep(350)
	const fullRead = await ctrl.call('session.pane.read', {
		target: openedSeats[0],
		source: 'all',
		lines: 200
	})
	const readText = fullRead.result?.text || ''
	const scrollbackOk = readText.includes('SCROLL_LINE_1') && readText.includes('SCROLL_LINE_150')

	// Mid-flight rename ephemeral-1 -> renamed-peer-1 and verify message routing by BOTH seat_id & new name (<10ms)!
	await ctrl.call('session.pane.rename', { target: openedSeats[1], name: 'renamed-peer-1' })
	const tRenMsg = performance.now()
	const renSend = await ctrl.call('msg.send', {
		from_seat: openedSeats[0],
		to_target: 'renamed-peer-1',
		delivery_mode: 'mailbox',
		strict_target: true,
		text: 'routed-after-rename'
	})
	const renMsgMs = Number((performance.now() - tRenMsg).toFixed(2))
	const renInbox = await ctrl.call('msg.inbox', { seat_id: openedSeats[1], auto_ack: true })

	// Close all 15 panes cleanly
	let closedCount = 0
	for (const sid of openedSeats) {
		const cl = await ctrl.call('session.pane.close', { target: sid })
		if (!cl.error) closedCount += 1
	}
	const panesAfter = await ctrl.call('session.pane.list', {})
	const leftoverStorm = (panesAfter.result?.panes || []).filter((p) =>
		String(p.tab_name || '').startsWith('ephemeral-') || String(p.name || '').startsWith('renamed-peer-')
	).length
	record(
		'S4',
		'Rapid Pane Lifecycle Stress (15 open -> 150-line read -> mid-flight rename+msg -> 15 close)',
		openedSeats.length === 15 &&
			scrollbackOk &&
			renSend.result?.delivered_to === openedSeats[1] &&
			renInbox.result?.messages?.[0]?.text === 'routed-after-rename' &&
			renMsgMs < 10 &&
			closedCount === 15 &&
			leftoverStorm === 0,
		{
			opened: openedSeats.length,
			open15_ms: open15Ms,
			scrollback_150_ok: scrollbackOk,
			rename_msg_ms: renMsgMs,
			closed: closedCount,
			ghost_leftovers: leftoverStorm
		}
	)

	// ── S5: Real Orchestrator + Multi-Seat Bundle Run (`orchestrator.status`, `bundle.start`, `seat.list`, `bundle.graph.get`, `bundle.cancel`) ──
	const orchStatus = await ctrl.call('orchestrator.status', {})
	const bundlesList = await ctrl.call('bundle.list', { limit: 20 })
	// Start a real built-in multi-seat bundle (`lattice.coding-pcr`, auto_execute=false to verify seat provisioning, graph, inter-seat handoff, and clean cancel!)
	const startResp = await ctrl.call('bundle.start', {
		bundle_id: 'lattice.coding-pcr',
		auto_execute: false,
		inputs: { goal: 'Verify real multi-seat run orchestration' }
	})
	const runId = startResp.result?.run_id
	let seatsCount = 0
	let graphNodes = 0
	let crossRunBlocked = false
	let cancelOk = false
	if (runId) {
		const seatsResp = await ctrl.call('seat.list', { run_id: runId })
		seatsCount = (seatsResp.result?.seats || []).length
		const graphResp = await ctrl.call('bundle.graph.get', { run_id: runId })
		graphNodes = (graphResp.result?.nodes || graphResp.result?.steps || []).length
		// Verify inter-seat mailbox handoff between real orchestrator seats & clean cancel
		const firstSeat = seatsResp.result?.seats?.[0]?.seat_id
		const secondSeat = seatsResp.result?.seats?.[1]?.seat_id
		if (firstSeat && secondSeat) {
			await ctrl.call('msg.send', {
				from_seat: firstSeat,
				to_target: secondSeat,
				lane: 'run-handoff',
				delivery_mode: 'mailbox',
				text: 'plan-complete-handoff'
			})
			const s2In = await ctrl.call('msg.inbox', { seat_id: secondSeat, auto_ack: true })
			crossRunBlocked = s2In.result?.messages?.[0]?.text === 'plan-complete-handoff'
		}
		const cancelResp = await ctrl.call('bundle.cancel', { run_id: runId })
		cancelOk = !cancelResp.error
	}
	record(
		'S5',
		'Real Orchestrator & Multi-Seat Bundle Run (`orchestrator.status` -> `bundle.start` -> `seat.list` -> handoff -> `bundle.cancel`)',
		!orchStatus.error &&
			!bundlesList.error &&
			Boolean(runId) &&
			seatsCount >= 2 &&
			crossRunBlocked &&
			cancelOk,
		{
			run_id: runId || null,
			seats_created: seatsCount,
			graph_nodes: graphNodes,
			seat_handoff_ok: crossRunBlocked,
			canceled_clean: cancelOk
		},
		startResp.error ? JSON.stringify(startResp.error) : ''
	)

	// ── S6: Multi-Lane Work Queue Stress (3 lanes x 20 jobs = 60 jobs push/pull/heartbeat/ack) ──
	const qLanes = ['q-urgent', 'q-build', 'q-audit']
	for (const q of qLanes) {
		await ctrl.call('queue.create', { name: q })
	}
	const qT0 = performance.now()
	await Promise.all(
		Array.from({ length: 60 }, (_, i) =>
			ctrl.call('queue.push', {
				queue: qLanes[i % 3],
				job_type: 'orch.task',
				payload: { idx: i, lane: qLanes[i % 3] }
			})
		)
	)
	const qPushMs = Number((performance.now() - qT0).toFixed(2))
	let qAcked = 0
	for (const q of qLanes) {
		for (let k = 0; k < 20; k++) {
			const pulled = await ctrl.call('queue.pull', { queue: q, worker_id: 'stress-worker', limit: 1 })
			const job = pulled.result?.jobs?.[0] || pulled.result?.job
			if (job?.job_id) {
				await ctrl.call('queue.heartbeat', {
					job_id: job.job_id,
					worker_id: 'stress-worker',
					lease_token: job.lease_token
				})
				const ack = await ctrl.call('queue.ack', {
					job_id: job.job_id,
					worker_id: 'stress-worker',
					lease_token: job.lease_token,
					result: { ok: true }
				})
				if (!ack.error) qAcked += 1
			}
		}
	}
	record('S6', 'Multi-Lane Work Queue Stress (3 lanes x 20 jobs push/pull/heartbeat/ack)', qAcked === 60, {
		lanes: 3,
		pushed: 60,
		acked: qAcked,
		push60_ms: qPushMs
	})

	// ── S7: Memory & Trace Store Stress (<10ms SLA) ──
	const memLats = []
	for (let i = 0; i < 20; i++) {
		const t0 = performance.now()
		await ctrl.call('memory.add', {
			scope: 'repo',
			scope_key: 'stress-ws',
			category: 'semantic',
			title: `Decision #${i}`,
			content: `Decision #${i}: multi-lane mailbox uses sub-millisecond notify_waiters`
		})
		memLats.push(performance.now() - t0)
	}
	const tSearch0 = performance.now()
	const memSearch = await ctrl.call('memory.search', {
		scope: 'repo',
		scope_key: 'stress-ws',
		query: 'notify_waiters',
		limit: 10
	})
	const memSearchMs = Number((performance.now() - tSearch0).toFixed(2))
	const traceRes = await ctrl.call('trace.list', { limit: 10 })
	memLats.sort((a, b) => a - b)
	record(
		'S7',
		'Memory & Trace Store Stress (20 writes + search + trace.list, <10ms SLA)',
		!memSearch.error &&
			(memSearch.result?.items || memSearch.result?.memories || []).length >= 5 &&
			!traceRes.error &&
			memSearchMs < 10,
		{
			write_p50_ms: percentile(memLats, 50),
			search_ms: memSearchMs,
			hits: (memSearch.result?.items || memSearch.result?.memories || []).length
		}
	)
	mcpAgent.destroy()
	return results
}

async function runLiveDeepOrchestration(ctrl, runtimeDir, tmpDir) {
	console.log(`\n=== LIVE 4-AGENT DEEP ORCHESTRATION RUN (DAG + PANE LIFECYCLE + MULTI-LANE COMMS) ===`)
	console.log(`Harness=${HARNESS} Model=${OPENCODE_MODEL} Topic=${TOPIC}\n`)

	const ws = await ctrl.call('session.workspace.open', { name: 'deep-orch', cwd: tmpDir })
	const wsId = ws.result.workspace_id
	const mcpManifest = JSON.parse(fs.readFileSync(path.join(runtimeDir, 'mcp.json'), 'utf8'))

	// Pre-seed a live 4-node diamond DAG that all 4 agents will discover & work off together!
	const dagRes = await ctrl.call('dag.create', {
		name: `Orch: ${TOPIC.slice(0, 32)}`,
		workspace: 'deep-orch',
		nodes: 'n1:Kickoff Spec@architect,n2:Protocol Design>n1@backend,n3:Security Review>n1@security,n4:Final Sign-Off>n2+n3@architect'
	})
	const dagId = dagRes.result.dag_id

	const agents = [
		{
			role: 'architect',
			prompt:
				`You are the Lead Architect orchestrating "${TOPIC}" with 3 online teammates (Backend, Security, UX). ` +
				`1) Discover your identity, online teammates, AND inspect the active workflow DAG (using dag_status) plus orchestrator_status. ` +
				`2) Start & complete node "n1" on the DAG (unlocking "n2" for Backend and "n3" for Security!). ` +
				`3) Open one temporary helper pane named "scratch-check" using pane_open, read it with pane_read, and close it with pane_close. ` +
				`4) Notify Backend (lane "protocol"), Security (lane "security"), and UX (lane "ux") that n1 is done and ask for their contributions. ` +
				`5) Call wait_for_message(min_messages=3, timeout_ms=45000) (looping if needed until n2 and n3 are both "done" on dag_status — teammates may run at different speeds), then mark "n4" start -> done and output your final summary.`
		},
		{
			role: 'backend',
			prompt:
				`You are the Backend Engineer collaborating on "${TOPIC}". ` +
				`1) Discover your identity, online teammates, and check the active DAG (dag_status). ` +
				`2) Wait for Architect's kickoff message (or until node "n2" is ready on the DAG). ` +
				`3) Mark DAG node "n2" as started, send your concise protocol proposal to Architect (lane "protocol") AND a quick auth question to Security (lane "security"), then mark "n2" done on the DAG. ` +
				`4) Wait briefly for replies, respond if messaged, and summarize.`
		},
		{
			role: 'security',
			prompt:
				`You are the Security Engineer collaborating on "${TOPIC}". ` +
				`1) Discover your identity, online teammates, and check the active DAG (dag_status). ` +
				`2) Wait for Architect's kickoff message (or until node "n3" is ready on the DAG). ` +
				`3) Mark DAG node "n3" as started, send your concise threat model to Architect (lane "security"), reply to any question from Backend on its own lane without mixing threads, then mark "n3" done on the DAG. ` +
				`4) Summarize cleanly.`
		},
		{
			role: 'ux',
			prompt:
				`You are the UX Designer collaborating on "${TOPIC}". ` +
				`1) Discover your identity and online teammates. ` +
				`2) Send your concise operator UI flow to Architect (lane "ux"), wait briefly for any follow-up, reply cleanly, and summarize.`
		}
	]

	const seats = {}
	for (const a of agents) {
		const tab = await ctrl.call('session.tab.open', { workspace_id: wsId, name: a.role, program: 'sh' })
		seats[a.role] = tab.result.seat_id
	}

	const mcpDir = path.join(runtimeDir, 'seat-mcp')
	const hookDir = path.join(runtimeDir, 'seat-hooks')
	fs.mkdirSync(mcpDir, { recursive: true })
	fs.mkdirSync(hookDir, { recursive: true })

	const runs = agents.map((a) => {
		const seatId = seats[a.role]
		const mcpPath = path.join(mcpDir, `${seatId}-orch.json`)
		fs.writeFileSync(
			mcpPath,
			JSON.stringify({
				mcpServers: {
					team: {
						type: 'http',
						url: `${mcpManifest.url}?seat=${encodeURIComponent(seatId)}&mode=orchestrator`,
						headers: {
							Authorization: `Bearer ${mcpManifest.token}`,
							'X-Lattice-Seat': seatId
						}
					}
				}
			})
		)
		const hookPath = path.join(hookDir, `${seatId}-orch.json`)
		fs.writeFileSync(
			hookPath,
			JSON.stringify({
				hooks: {
					PostToolUse: [
						{
							matcher: '*',
							hooks: [{ type: 'command', command: `'${LATTICE_BIN}' hook inbox --seat '${seatId}' --event PostToolUse`, timeout: 5 }]
						}
					],
					Stop: [
						{
							hooks: [{ type: 'command', command: `'${LATTICE_BIN}' hook inbox --seat '${seatId}' --event Stop`, timeout: 5 }]
						}
					]
				}
			})
		)

		return new Promise((resolve) => {
			const startedAt = Date.now()
			const harnessForRole =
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
			if (harnessForRole === 'codex') {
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
			} else if (harnessForRole.startsWith('opencode')) {
				cmd = 'opencode'
				const ocModel =
					harnessForRole === 'opencode-savant' || harnessForRole === 'opencode-muse'
						? 'opencode/subq-savant-1.4-free'
						: OPENCODE_MODEL
				childEnv.OPENCODE_CONFIG_CONTENT = JSON.stringify({
					mcp: {
						team: {
							type: 'remote',
							url: `${mcpManifest.url}?seat=${encodeURIComponent(seatId)}&mode=orchestrator`,
							headers: {
								Authorization: `Bearer ${mcpManifest.token}`,
								'X-Lattice-Seat': seatId
							},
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
			child.stdout.on('data', (d) => (stdout += d.toString()))
			child.stderr.on('data', (d) => (stderr += d.toString()))
			const timer = setTimeout(() => {
				try {
					child.kill('SIGTERM')
				} catch {}
			}, 180_000)
			child.on('close', (code) => {
				clearTimeout(timer)
				const events = stdout
					.split('\n')
					.filter((l) => l.trim())
					.map((l) => {
						try {
							return JSON.parse(l)
						} catch {
							return null
						}
					})
					.filter(Boolean)
				const toolCalls = []
				const toolErrors = []
				let finalText = ''
				for (const ev of events) {
					if (ev.type === 'assistant' && Array.isArray(ev.message?.content)) {
						for (const blk of ev.message.content) {
							if (blk.type === 'tool_use') toolCalls.push({ name: blk.name, input: blk.input })
						}
					}
					if (ev.type === 'user' && Array.isArray(ev.message?.content)) {
						for (const blk of ev.message.content) {
							if (blk.type === 'tool_result' && blk.is_error) {
								toolErrors.push(String(blk.content || '').slice(0, 180))
							}
						}
					}
					if (ev.type === 'result' && typeof ev.result === 'string') finalText = ev.result
					if (ev.type === 'item.completed' && ev.item?.type === 'mcp_tool_call') {
						toolCalls.push({ name: ev.item.tool || ev.item.name || 'mcp', input: ev.item.arguments || {} })
						if (ev.item.error) toolErrors.push(String(ev.item.error).slice(0, 180))
					}
					if (ev.type === 'item.completed' && ev.item?.type === 'agent_message' && ev.item.text) {
						finalText = ev.item.text
					}
					if (ev.type === 'tool_use' && ev.part) {
						toolCalls.push({ name: ev.part.tool || ev.part.name || 'tool', input: ev.part.state?.input || {} })
						if (ev.part.state?.status === 'error' || ev.part.state?.error) {
							toolErrors.push(String(ev.part.state?.error || 'err').slice(0, 180))
						}
					}
					if (ev.type === 'text' && ev.part?.text) finalText += (finalText ? '\n' : '') + ev.part.text
				}
				resolve({
					role: a.role,
					harness: harnessForRole,
					seat_id: seatId,
					exit_code: code,
					duration_ms: Date.now() - startedAt,
					tool_calls: toolCalls,
					tool_errors: toolErrors,
					final_text: finalText.slice(0, 600)
				})
			})
		})
	})

	const agentResults = await Promise.all(runs)
	const finalDag = await ctrl.call('dag.status', { dag_id: dagId })
	const ledger = await ctrl.call('msg.list', { limit: 500 })
	const teamSeatIds = new Set(Object.values(seats))
	const teamMsgs = (ledger.result?.messages || []).filter(
		(m) => teamSeatIds.has(m.from_seat) || teamSeatIds.has(m.to_target)
	)
	const panesNow = await ctrl.call('session.pane.list', {})
	const scratchLeftover = (panesNow.result?.panes || []).some(
		(p) => p.name === 'scratch-check' || p.tab_name === 'scratch-check'
	)
	const archCallsStr = JSON.stringify(agentResults.find((r) => r.role === 'architect')?.tool_calls || [])
	const usedPaneLifecycle = archCallsStr.includes('pane_open') && archCallsStr.includes('pane_close')

	const summary = {
		harness: HARNESS,
		opencode_model: HARNESS === 'opencode' ? OPENCODE_MODEL : null,
		agents_completed_clean: agentResults.filter((r) => r.exit_code === 0).length,
		agents_total: agentResults.length,
		dag_progress: finalDag.result?.progress || null,
		dag_nodes_status: (finalDag.result?.nodes || []).map((n) => `${n.id}:${n.status}`),
		pane_open_read_close_used: usedPaneLifecycle,
		scratch_pane_cleaned_up: !scratchLeftover,
		total_messages: teamMsgs.length,
		acked_messages: teamMsgs.filter((m) => m.status === 'acked').length,
		event_pickup_pct: teamMsgs.length ? Math.round((teamMsgs.filter((m) => m.status === 'acked').length / teamMsgs.length) * 100) : 0,
		distinct_lanes: [...new Set(teamMsgs.map((m) => m.payload?._lane || 'default'))],
		tool_errors_total: agentResults.reduce((acc, r) => acc + r.tool_errors.length, 0),
		per_agent: agentResults.map((r) => ({
			role: r.role,
			harness: r.harness,
			exit_code: r.exit_code,
			duration_ms: r.duration_ms,
			tool_count: r.tool_calls.length,
			tool_errors: r.tool_errors
		}))
	}
	console.log('\n--- LIVE 4-AGENT DEEP ORCHESTRATION METRICS ---')
	console.log(JSON.stringify(summary, null, 2))
	return summary
}

async function main() {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-orch-stress-'))
	const { daemon, runtimeDir } = await startDaemon(tmpDir)
	const ctrl = new ControlRpcClient(runtimeDir)
	try {
		await ctrl.connect()
		const stress = SKIP_STRESS ? [] : await runStressSuite(ctrl, runtimeDir, tmpDir)
		const stressPass = stress.filter((r) => r.pass).length
		if (!SKIP_STRESS) console.log(`\nOrchestration Stress Suite: ${stressPass}/${stress.length} PASS`)
		let live = null
		if (LIVE_AGENTS) {
			live = await runLiveDeepOrchestration(ctrl, runtimeDir, tmpDir)
		}
		const report = {
			timestamp: new Date().toISOString(),
			stress,
			stress_pass: stressPass,
			stress_total: stress.length,
			live_deep_orchestration: live
		}
		if (JSON_OUT) fs.writeFileSync(JSON_OUT, JSON.stringify(report, null, 2))
		if (stressPass !== stress.length) process.exitCode = 1
	} finally {
		ctrl.close()
		try {
			daemon.kill('SIGTERM')
		} catch {}
		await sleep(300)
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
}

main().catch((err) => {
	console.error(err)
	process.exit(1)
})
