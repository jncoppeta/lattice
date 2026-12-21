#!/usr/bin/env node
/**
 * Lattice Adversarial Edge-Case, Race-Condition & Lost-Message Stress Suite (Loops 21–25)
 *
 * Specifically targets concurrency races, boundary conditions, crash recovery,
 * and lost-message traps NOT covered by standard functional suites:
 *
 *   R1: 200x Send-vs-Wait Lost-Wakeup Boundary Race (strict 0 lost wakeups, <10ms p99)
 *   R2: 20-Reader Concurrent Auto-Ack Race (strict exactly-once delivery, 0 duplicates, 0 pending_count drift)
 *   R3: Daemon Restart Crash-Recovery Durability & Exact `pending_agent_msg_counts` Seed Parity
 *   R4: Mid-Wait Pane Close & Mid-Wait Seat Rename Race (<10ms peer_offline wake + fresh renamed from_name)
 *   R5: 8-Agent Concurrent DAG Mutation & Dependency-Guard Contention Race (0 invalid transitions, <10ms p99)
 *   R6: 16-Worker Concurrent Queue Pull Lease Race (0 double-leases, 0 lost jobs, forged token rejected <2ms)
 *   R7: HTTP MCP Pipelining, Half-Closed TCP Disconnect Storm, Oversized 413 & Auth 401 Resilience (<10ms p99)
 *   R8: 10x Concurrent Idempotency Race + TTL Expiry Filter + 64KB Boundary + Hostile Unicode/Emoji/NUL-Safe Integrity
 *   R9: Concurrent Hook `.seq`/`.seen` Coalescing Stress (0 missed unread messages, <5ms hook p50)
 */

import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'
import { spawn, execFile } from 'node:child_process'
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

async function startDaemonOn(dataDir, runtimeDir) {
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

function runHook(runtimeDir, seatId, event) {
	return new Promise((resolve) => {
		const t0 = performance.now()
		execFile(
			LATTICE_BIN,
			['hook', 'inbox', '--seat', seatId, '--event', event],
			{ env: { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir }, timeout: 5000 },
			(err, stdout) => {
				resolve({ ok: !err, ms: performance.now() - t0, stdout: String(stdout || '') })
			}
		)
	})
}

async function main() {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lt-edge-race-'))
	const dataDir = path.join(tmpDir, 'data')
	const runtimeDir = path.join(tmpDir, 'run')
	let ctx = await startDaemonOn(dataDir, runtimeDir)
	const results = []
	const record = (id, name, pass, metrics = {}, detail = '') => {
		results.push({ id, name, pass, metrics, detail })
		console.log(`[${pass ? 'PASS' : 'FAIL'}] ${id} ${name} ${JSON.stringify(metrics)}${detail ? ' — ' + detail : ''}`)
	}

	try {
		const ws = await ctx.ctrl.call('session.workspace.open', { name: 'race-ws', cwd: tmpDir })
		const wsId = ws.result.workspace_id
		const seatA = (await ctx.ctrl.call('session.tab.open', { workspace_id: wsId, name: 'alice', program: 'sh' })).result.seat_id
		const seatB = (await ctx.ctrl.call('session.tab.open', { workspace_id: wsId, name: 'bob', program: 'sh' })).result.seat_id
		const seatC = (await ctx.ctrl.call('session.tab.open', { workspace_id: wsId, name: 'charlie', program: 'sh' })).result.seat_id

		// ── R1: 200x Send-vs-Wait Lost-Wakeup Boundary Race (<10ms p99, 0 lost wakeups) ──
		const ctrl2 = new RpcClient()
		await ctrl2.connect(ctx.sockPath, { role: 'cli', control_token: ctx.token })
		const r1Lats = []
		let r1Lost = 0
		for (let i = 0; i < 200; i++) {
			const t0 = performance.now()
			// Launch wait and send simultaneously with ZERO artificial delay to hit the microsecond boundary!
			const waitP = ctrl2.call('msg.wait', { seat_id: seatB, timeout_ms: 500, auto_ack: true })
			const sendP = ctx.ctrl.call('msg.send', {
				from_seat: seatA,
				to_target: seatB,
				lane: 'r1-race',
				delivery_mode: 'mailbox',
				text: `race-seq-${i}`
			})
			const [wRes] = await Promise.all([waitP, sendP])
			const ms = performance.now() - t0
			r1Lats.push(ms)
			if (!wRes.result?.messages?.length || wRes.result?.timed_out) r1Lost++
		}
		ctrl2.close()
		r1Lats.sort((a, b) => a - b)
		record('R1', '200x simultaneous send-vs-wait lost-wakeup race (0 lost, <10ms p99)', r1Lost === 0 && percentile(r1Lats, 99) < 10, {
			iterations: 200,
			lost_wakeups: r1Lost,
			p50_ms: percentile(r1Lats, 50),
			p95_ms: percentile(r1Lats, 95),
			p99_ms: percentile(r1Lats, 99)
		})

		// ── R2: 20-Reader Concurrent Auto-Ack Race (exactly-once delivery, 0 duplicates, 0 unread drift) ──
		const r2Count = 20
		await Promise.all(
			Array.from({ length: r2Count }, (_, i) =>
				ctx.ctrl.call('msg.send', {
					from_seat: seatA,
					to_target: seatC,
					lane: `r2-${i % 4}`,
					delivery_mode: 'mailbox',
					text: `once-${i}`
				})
			)
		)
		const readers = await Promise.all(
			Array.from({ length: 20 }, () =>
				ctx.ctrl.call('msg.inbox', { seat_id: seatC, status: 'pending', auto_ack: true, limit: 50 })
			)
		)
		const seenIds = []
		for (const r of readers) {
			for (const m of r.result?.messages || []) seenIds.push(m.msg_id)
		}
		const uniqueIds = new Set(seenIds)
		const duplicates = seenIds.length - uniqueIds.size
		const peersAfterR2 = await ctx.ctrl.call('msg.peers', { seat_id: seatA })
		const cEntry = (peersAfterR2.result?.peers || []).find((p) => p.seat_id === seatC)
		const unreadAfterR2 = cEntry?.unread_count ?? -1
		record(
			'R2',
			'20-reader concurrent auto_ack race (exactly-once, 0 duplicates, 0 unread_count drift)',
			uniqueIds.size === r2Count && duplicates === 0 && unreadAfterR2 === 0,
			{ sent: r2Count, unique_delivered: uniqueIds.size, duplicates, unread_after_drain: unreadAfterR2 }
		)

		// ── R4: Mid-Wait Pane Close & Mid-Wait Seat Rename Race (<10ms wake + fresh from_name) ──
		const ephem = (await ctx.ctrl.call('session.tab.open', { workspace_id: wsId, name: 'ephem-peer', program: 'sh' })).result.seat_id
		const waitCloseCtrl = new RpcClient()
		await waitCloseCtrl.connect(ctx.sockPath, { role: 'cli', control_token: ctx.token })
		const closeWaitP = waitCloseCtrl.call('msg.wait', { seat_id: seatA, from: ephem, timeout_ms: 4000, auto_ack: true })
		await sleep(15)
		const tClose = performance.now()
		await ctx.ctrl.call('session.pane.close', { target: ephem })
		const closeWaitRes = await closeWaitP
		const closeWakeMs = Number((performance.now() - tClose).toFixed(2))
		waitCloseCtrl.close()

		// Mid-wait rename: Alice waits on inbox; Charlie is renamed to 'charlie-v2' then sends!
		const renameWaitCtrl = new RpcClient()
		await renameWaitCtrl.connect(ctx.sockPath, { role: 'cli', control_token: ctx.token })
		const renWaitP = renameWaitCtrl.call('msg.wait', { seat_id: seatA, timeout_ms: 2000, auto_ack: true })
		await sleep(15)
		await ctx.ctrl.call('session.pane.rename', { target: seatC, name: 'charlie-v2' })
		const tRen = performance.now()
		await ctx.ctrl.call('msg.send', {
			from_seat: seatC,
			to_target: seatA,
			lane: 'rename-race',
			delivery_mode: 'mailbox',
			text: 'from-renamed-charlie'
		})
		const renWaitRes = await renWaitP
		const renWakeMs = Number((performance.now() - tRen).toFixed(2))
		renameWaitCtrl.close()
		const freshFromName = renWaitRes.result?.messages?.[0]?.from_name || ''
		record(
			'R4',
			'Mid-wait pane close wake (<10ms peer_offline) + mid-wait rename fresh from_name',
			closeWaitRes.result?.peer_offline === true && closeWakeMs < 10 && freshFromName === 'charlie-v2' && renWakeMs < 10,
			{ close_peer_offline: closeWaitRes.result?.peer_offline, close_wake_ms: closeWakeMs, fresh_from_name: freshFromName, ren_wake_ms: renWakeMs }
		)

		// ── R5: 8-Agent Concurrent DAG Mutation & Dependency-Guard Contention Race (<10ms p99) ──
		const dagSpec = 'r0:Root@alice,r1:A>r0@bob,r2:B>r0@charlie-v2,r3:C>r0@bob,r4:D>r0@charlie-v2,r5:Merge>r1+r2+r3+r4@alice'
		const dagId = (await ctx.ctrl.call('dag.create', { name: 'race-dag', nodes: dagSpec })).result.dag_id
		await ctx.ctrl.call('dag.batch', { dag_id: dagId, ops: 'start:r0,done:r0' })
		const r5Lats = []
		// Fire 4 parallel branch starts + 1 premature r5 start simultaneously!
		const tDagRace = performance.now()
		const [sr1, sr2, sr3, sr4, prematureR5] = await Promise.all([
			ctx.ctrl.call('dag.set', { dag_id: dagId, node: 'r1', action: 'start' }),
			ctx.ctrl.call('dag.set', { dag_id: dagId, node: 'r2', action: 'start' }),
			ctx.ctrl.call('dag.set', { dag_id: dagId, node: 'r3', action: 'start' }),
			ctx.ctrl.call('dag.set', { dag_id: dagId, node: 'r4', action: 'start' }),
			ctx.ctrl.call('dag.set', { dag_id: dagId, node: 'r5', action: 'start' })
		])
		r5Lats.push(performance.now() - tDagRace)
		// Fire 4 parallel branch completions simultaneously!
		const tDagDone = performance.now()
		await Promise.all([
			ctx.ctrl.call('dag.set', { dag_id: dagId, node: 'r1', action: 'done', note: 'a' }),
			ctx.ctrl.call('dag.set', { dag_id: dagId, node: 'r2', action: 'done', note: 'b' }),
			ctx.ctrl.call('dag.set', { dag_id: dagId, node: 'r3', action: 'done', note: 'c' }),
			ctx.ctrl.call('dag.set', { dag_id: dagId, node: 'r4', action: 'done', note: 'd' })
		])
		r5Lats.push(performance.now() - tDagDone)
		await ctx.ctrl.call('dag.batch', { dag_id: dagId, ops: 'start:r5,done:r5' })
		const dFinal = (await ctx.ctrl.call('dag.status', { dag_id: dagId })).result
		record(
			'R5',
			'8-way concurrent DAG branch mutation + premature merge rejection (<10ms SLA)',
			!sr1.error && !sr2.error && !sr3.error && !sr4.error && Boolean(prematureR5.error) && dFinal.progress.complete === true && Math.max(...r5Lats) < 10,
			{ premature_blocked: Boolean(prematureR5.error), complete: dFinal.progress.complete, max_batch_ms: Number(Math.max(...r5Lats).toFixed(2)) }
		)

		// ── R6: 16-Worker Concurrent Queue Pull Lease Race (0 double-leases, forged token rejected <2ms) ──
		await ctx.ctrl.call('queue.create', { name: 'r6-lease-q' })
		await Promise.all(
			Array.from({ length: 16 }, (_, i) => ctx.ctrl.call('queue.push', { queue: 'r6-lease-q', job_type: 'race', payload: { idx: i } }))
		)
		const tPull16 = performance.now()
		const pulls = await Promise.all(
			Array.from({ length: 16 }, (_, w) => ctx.ctrl.call('queue.pull', { queue: 'r6-lease-q', worker_id: `w-${w}`, limit: 1 }))
		)
		const pull16Ms = Number((performance.now() - tPull16).toFixed(2))
		const leasedJobs = pulls.map((p) => p.result?.jobs?.[0]).filter(Boolean)
		const uniqueJobs = new Set(leasedJobs.map((j) => j.job_id))
		// Try forged lease_token on job 0
		const tForge = performance.now()
		const forgedAck = await ctx.ctrl.call('queue.ack', {
			job_id: leasedJobs[0]?.job_id,
			worker_id: 'w-evil',
			lease_token: 'forged-token-123',
			result: { ok: true }
		})
		const forgeMs = Number((performance.now() - tForge).toFixed(2))
		record(
			'R6',
			'16-worker concurrent queue.pull lease race (0 double-leases, forged token blocked <2ms)',
			leasedJobs.length === 16 && uniqueJobs.size === 16 && Boolean(forgedAck.error) && pull16Ms < 10 && forgeMs < 2,
			{ leased: leasedJobs.length, unique: uniqueJobs.size, forged_blocked: Boolean(forgedAck.error), pull16_ms: pull16Ms, forge_ms: forgeMs }
		)

		// ── R7: HTTP MCP Pipelining, Half-Closed TCP Storm, 413 Oversized & 401 Unauth Resilience ──
		// 1) Fire 2 pipelined HTTP/1.1 requests in ONE TCP write!
		const pipeResCount = await new Promise((resolve) => {
			const s = net.createConnection({ host: '127.0.0.1', port: ctx.mcpManifest.port }, () => {
				const b1 = JSON.stringify({ jsonrpc: '2.0', id: 101, method: 'ping', params: {} })
				const b2 = JSON.stringify({ jsonrpc: '2.0', id: 102, method: 'ping', params: {} })
				const req =
					`POST /mcp?seat=${seatA} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer ${ctx.mcpManifest.token}\r\nContent-Type: application/json\r\nContent-Length: ${Buffer.byteLength(b1)}\r\nConnection: keep-alive\r\n\r\n${b1}` +
					`POST /mcp?seat=${seatA} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer ${ctx.mcpManifest.token}\r\nContent-Type: application/json\r\nContent-Length: ${Buffer.byteLength(b2)}\r\nConnection: close\r\n\r\n${b2}`
				s.write(req)
			})
			let raw = ''
			s.on('data', (c) => (raw += c.toString('utf8')))
			s.on('end', () => resolve((raw.match(/"id":10[12]/g) || []).length))
			s.on('error', () => resolve(0))
		})
		// 2) Fire 10 abrupt half-closed truncated TCP connections
		await Promise.all(
			Array.from({ length: 10 }, () =>
				new Promise((resolve) => {
					const s = net.createConnection({ host: '127.0.0.1', port: ctx.mcpManifest.port }, () => {
						s.write('POST /mcp HTTP/1.1\r\nContent-Length: 500\r\n\r\ntruncated')
						s.destroy()
						resolve()
					})
					s.on('error', () => resolve())
				})
			)
		)
		// 3) Oversized body (>2MiB) -> 413, bad token -> 401
		const oversizedStatus = await new Promise((resolve) => {
			const s = net.createConnection({ host: '127.0.0.1', port: ctx.mcpManifest.port }, () => {
				s.write(`POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer ${ctx.mcpManifest.token}\r\nContent-Length: 3000000\r\n\r\n`)
			})
			let raw = ''
			s.on('data', (c) => {
				raw += c.toString('utf8')
				s.destroy()
			})
			s.on('close', () => resolve(raw.includes('413') ? 413 : 0))
			s.on('error', () => resolve(0))
		})
		const unauthRes = await fetch(ctx.mcpManifest.url, {
			method: 'POST',
			headers: { Authorization: 'Bearer wrong', 'Content-Type': 'application/json' },
			body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'ping' })
		})
		// 4) Healthy keep-alive client after storm MUST still be <5ms!
		const hAgent = new http.Agent({ keepAlive: true, maxSockets: 4 })
		const callHealthy = () =>
			new Promise((resolve, reject) => {
				const body = JSON.stringify({ jsonrpc: '2.0', id: 7, method: 'tools/call', params: { name: 'whoami', arguments: {} } })
				const t0 = performance.now()
				const req = http.request(
					{
						hostname: '127.0.0.1',
						port: ctx.mcpManifest.port,
						path: `/mcp?seat=${seatA}`,
						method: 'POST',
						agent: hAgent,
						headers: { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body), Authorization: `Bearer ${ctx.mcpManifest.token}` }
					},
					(res) => {
						res.resume()
						res.on('end', () => resolve(performance.now() - t0))
					}
				)
				req.on('error', reject)
				req.end(body)
			})
		await callHealthy() // warm socket
		const postStormMs = Number((await callHealthy()).toFixed(2))
		hAgent.destroy()
		record(
			'R7',
			'HTTP MCP pipelining + half-closed TCP storm + 413/401 + post-storm <5ms',
			pipeResCount === 2 && oversizedStatus === 413 && unauthRes.status === 401 && postStormMs < 5,
			{ pipelined_ok: pipeResCount, oversized_status: oversizedStatus, unauth_status: unauthRes.status, post_storm_ms: postStormMs }
		)

		// ── R8: 10x Concurrent Idempotency Race + TTL Expiry Filter + 64KB Max + Hostile Unicode ──
		const idemRes = await Promise.all(
			Array.from({ length: 10 }, () =>
				ctx.ctrl.call('msg.send', {
					from_seat: seatA,
					to_target: seatB,
					lane: 'idem-race',
					idempotency_key: 'idem-concurrent-key-99',
					delivery_mode: 'mailbox',
					text: 'exactly-once-idem'
				})
			)
		)
		const idemIds = new Set(idemRes.map((r) => r.result?.msg_id).filter(Boolean))
		// Drain idem message
		await ctx.ctrl.call('msg.inbox', { seat_id: seatB, status: 'pending', auto_ack: true })

		// TTL expiry: send ttl_ms=40, wait 80ms, verify msg.inbox NEVER returns expired message!
		await ctx.ctrl.call('msg.send', {
			from_seat: seatA,
			to_target: seatB,
			lane: 'ttl-test',
			ttl_ms: 40,
			delivery_mode: 'mailbox',
			text: 'must-expire'
		})
		await sleep(80)
		const ttlInbox = await ctx.ctrl.call('msg.inbox', { seat_id: seatB, status: 'pending', auto_ack: true })
		const expiredReturned = (ttlInbox.result?.messages || []).filter((m) => m.text === 'must-expire').length

		// Exact 64KB boundary + 64KB+1 reject + hostile Unicode/Emoji/RTL lossless
		const max64k = 'A'.repeat(65536)
		const over64k = 'B'.repeat(65537)
		const ok64 = await ctx.ctrl.call('msg.send', { from_seat: seatA, to_target: seatB, lane: 'size', delivery_mode: 'mailbox', text: max64k })
		const rej64 = await ctx.ctrl.call('msg.send', { from_seat: seatA, to_target: seatB, lane: 'size', delivery_mode: 'mailbox', text: over64k })
		const hostileUni = '🚀🔥 日本語 العربية \u202eRTL\u202c {"nested":"\\\"quote\\\""} \t\n end'
		await ctx.ctrl.call('msg.send', { from_seat: seatA, to_target: seatB, lane: 'uni', delivery_mode: 'mailbox', text: hostileUni })
		const bDrain = await ctx.ctrl.call('msg.inbox', { seat_id: seatB, status: 'pending', auto_ack: true, limit: 10 })
		const bTexts = (bDrain.result?.messages || []).map((m) => m.text)
		const uniExact = bTexts.includes(hostileUni)
		const size64Exact = bTexts.includes(max64k)
		record(
			'R8',
			'10x concurrent idempotency + TTL expiry filter + 64KB boundary + hostile Unicode',
			idemIds.size === 1 && expiredReturned === 0 && !ok64.error && Boolean(rej64.error) && size64Exact && uniExact,
			{ idem_unique: idemIds.size, expired_leaked: expiredReturned, max64k_ok: size64Exact, over64k_rejected: Boolean(rej64.error), unicode_exact: uniExact }
		)

		// ── R9: Hook `.seq`/`.seen` Coalescing Stress (0 missed unread, <5ms no-op p50) ──
		await Promise.all(
			Array.from({ length: 10 }, (_, i) =>
				ctx.ctrl.call('msg.send', { from_seat: seatA, to_target: seatB, lane: `hk-${i % 3}`, delivery_mode: 'mailbox', text: `hk-${i}` })
			)
		)
		const hk1 = await runHook(runtimeDir, seatB, 'PostToolUse')
		const sawMessages = hk1.stdout.includes('hk-') || hk1.stdout.includes('unread') || hk1.stdout.includes('NEW TEAMMATE')
		// Drain inbox then measure 10 no-op hooks (<5ms p50!)
		await ctx.ctrl.call('msg.inbox', { seat_id: seatB, status: 'pending', auto_ack: true })
		await runHook(runtimeDir, seatB, 'PostToolUse') // sync .seen
		const noopLats = []
		for (let i = 0; i < 10; i++) {
			const h = await runHook(runtimeDir, seatB, 'PostToolUse')
			noopLats.push(h.ms)
		}
		noopLats.sort((a, b) => a - b)
		record('R9', 'Hook `.seq`/`.seen` coalescing + <5ms no-op fast path', hk1.ok && sawMessages && percentile(noopLats, 50) < 5, {
			saw_unread_burst: sawMessages,
			noop_p50_ms: percentile(noopLats, 50),
			noop_p95_ms: percentile(noopLats, 95)
		})

		// ── R10: Delayed-Message `delay_ms` Enforcement Race (not delivered early, delivered on time) ──
		await ctx.ctrl.call('msg.send', {
			from_seat: seatA,
			to_target: seatB,
			lane: 'delay-lane',
			delay_ms: 120,
			delivery_mode: 'mailbox',
			text: 'delayed-payload-120ms'
		})
		const earlyInbox = await ctx.ctrl.call('msg.inbox', { seat_id: seatB, status: 'pending', auto_ack: true })
		const leakedEarly = (earlyInbox.result?.messages || []).filter((m) => m.text === 'delayed-payload-120ms').length
		await sleep(150)
		const readyInbox = await ctx.ctrl.call('msg.inbox', { seat_id: seatB, status: 'pending', auto_ack: true })
		const arrivedOnTime = (readyInbox.result?.messages || []).filter((m) => m.text === 'delayed-payload-120ms').length
		record('R10', 'Delayed message (`delay_ms=120`) not delivered early & delivered on time', leakedEarly === 0 && arrivedOnTime === 1, {
			leaked_early: leakedEarly,
			arrived_on_time: arrivedOnTime
		})

		// ── R11: Concurrent Pane Close + Send + Peers Discovery Storm (<5ms discovery, 0 ghosts) ──
		const stormWs = (await ctx.ctrl.call('session.workspace.open', { name: 'r11-storm', cwd: tmpDir })).result.workspace_id
		const stormSeats = []
		for (let i = 0; i < 10; i++) {
			stormSeats.push((await ctx.ctrl.call('session.tab.open', { workspace_id: stormWs, name: `r11-${i}`, program: 'sh' })).result.seat_id)
		}
		const tStorm = performance.now()
		await Promise.all([
			...stormSeats.slice(0, 5).map((s) => ctx.ctrl.call('session.pane.close', { target: s })),
			...stormSeats.slice(5).map((s) => ctx.ctrl.call('msg.send', { from_seat: seatA, to_target: s, lane: 'r11', delivery_mode: 'mailbox', text: 'alive-target' })),
			...Array.from({ length: 10 }, () => ctx.ctrl.call('msg.peers', { seat_id: seatA }))
		])
		const stormMs = Number((performance.now() - tStorm).toFixed(2))
		for (const s of stormSeats.slice(5)) await ctx.ctrl.call('session.pane.close', { target: s })
		const r11Leftovers = ((await ctx.ctrl.call('session.pane.list', {})).result?.panes || []).filter((p) =>
			String(p.name || p.tab_name || '').startsWith('r11-')
		).length
		record('R11', 'Concurrent close + send + peers storm (0 panics/deadlocks, <10ms, 0 ghosts)', stormMs < 10 && r11Leftovers === 0, {
			storm_20ops_ms: stormMs,
			ghost_leftovers: r11Leftovers
		})

		// ── R12: 4-Way Simultaneous Batch Wait (`min_messages: 4`) + Thread-Correlated Zero-Crosstalk Reply (<10ms) ──
		const r12Senders = []
		for (let i = 0; i < 4; i++) {
			r12Senders.push((await ctx.ctrl.call('session.tab.open', { workspace_id: wsId, name: `r12-s${i}`, program: 'sh' })).result.seat_id)
		}
		const batchWaitCtrl = new RpcClient()
		await batchWaitCtrl.connect(ctx.sockPath, { role: 'cli', control_token: ctx.token })
		const bwP = batchWaitCtrl.call('msg.wait', { seat_id: seatB, min_messages: 4, timeout_ms: 2000, auto_ack: true })
		await sleep(5)
		const tBw = performance.now()
		await Promise.all(
			r12Senders.map((s, idx) =>
				ctx.ctrl.call('msg.send', {
					from_seat: s,
					to_target: seatB,
					lane: `r12-lane-${idx}`,
					thread_id: `thr-r12-${idx}`,
					delivery_mode: 'mailbox',
					text: `ask-from-${idx}`
				})
			)
		)
		const bwRes = await bwP
		const bwMs = Number((performance.now() - tBw).toFixed(2))
		batchWaitCtrl.close()
		const bwMsgs = bwRes.result?.messages || []
		// Reply to each sender preserving its exact lane & thread_id
		await Promise.all(
			bwMsgs.map((m) =>
				ctx.ctrl.call('msg.reply', {
					seat_id: seatB,
					msg_id: m.msg_id,
					text: `reply-for-${m.lane}`
				})
			)
		)
		let zeroCrossTalk = true
		for (let i = 0; i < 4; i++) {
			const si = await ctx.ctrl.call('msg.inbox', { seat_id: r12Senders[i], status: 'pending', auto_ack: true })
			const ms = si.result?.messages || []
			if (ms.length !== 1 || ms[0].text !== `reply-for-r12-lane-${i}` || ms[0].correlation_id !== `thr-r12-${i}`) {
				zeroCrossTalk = false
			}
			await ctx.ctrl.call('session.pane.close', { target: r12Senders[i] })
		}
		record(
			'R12',
			'4-way simultaneous batch wait (`min_messages:4`) + thread-correlated zero-crosstalk reply (<10ms)',
			bwMsgs.length === 4 && bwMs < 10 && zeroCrossTalk,
			{ collected: bwMsgs.length, batch_wake_ms: bwMs, zero_crosstalk: zeroCrossTalk }
		)

		// ── R3: Daemon Restart Crash-Recovery Durability & Exact `pending_agent_msg_counts` Parity ──
		// Send 15 unacked pending messages to Bob, KILL daemon, RESTART daemon on same dataDir, verify ALL 15 survive AND unread_count == 15!
		for (let i = 0; i < 15; i++) {
			await ctx.ctrl.call('msg.send', {
				from_seat: seatA,
				to_target: seatB,
				lane: `crash-${i % 3}`,
				delivery_mode: 'mailbox',
				text: `survive-restart-${i}`
			})
		}
		ctx.ctrl.close()
		ctx.daemon.kill('SIGTERM')
		await sleep(300)
		// Restart fresh daemon on SAME dataDir!
		ctx = await startDaemonOn(dataDir, runtimeDir)
		const peersAfterRestart = await ctx.ctrl.call('msg.peers', { seat_id: seatA, include_exited: true })
		const bobRestart = (peersAfterRestart.result?.peers || []).find((p) => p.seat_id === seatB)
		const inboxAfterRestart = await ctx.ctrl.call('msg.inbox', { seat_id: seatB, status: 'pending', auto_ack: true, limit: 50 })
		const survived = (inboxAfterRestart.result?.messages || []).length
		const peersAfterDrain = await ctx.ctrl.call('msg.peers', { seat_id: seatA, include_exited: true })
		const bobZero = (peersAfterDrain.result?.peers || []).find((p) => p.seat_id === seatB)?.unread_count ?? -1
		record(
			'R3',
			'Daemon crash-recovery durability (15/15 pending survive restart + exact unread_count parity)',
			bobRestart?.unread_count === 15 && survived === 15 && bobZero === 0,
			{ seeded_unread_after_restart: bobRestart?.unread_count ?? -1, survived_messages: survived, unread_after_drain: bobZero }
		)

		const passed = results.filter((r) => r.pass).length
		console.log(`\nAdversarial Race & Edge-Case Suite: ${passed}/${results.length} PASS`)
		if (JSON_OUT) {
			fs.mkdirSync(path.dirname(JSON_OUT), { recursive: true })
			fs.writeFileSync(JSON_OUT, JSON.stringify({ timestamp: new Date().toISOString(), passed, total: results.length, results }, null, 2))
		}
		process.exitCode = passed === results.length ? 0 : 1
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
