#!/usr/bin/env node
/**
 * Lattice Exhaustive All-Agent-Features <10ms SLA Benchmark Suite
 *
 * Exercises EVERY agent-actionable feature across ALL 11 Lattice subsystems
 * (80+ distinct RPC & Always-On HTTP MCP actions) in an isolated ephemeral
 * daemon and HARD-FAILS any action that errors OR exceeds the strict 10ms SLA!
 *
 * Usage:
 *   node scripts/e2e/all-agent-features-sla.mjs [--sla-ms 10] [--json-out <path>]
 */

import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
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
const SLA_MS = Number(flagVal('--sla-ms', '10'))
const JSON_OUT = flagVal('--json-out', '')
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

class ControlClient {
	constructor(sockPath, token) {
		this.sockPath = sockPath
		this.token = token
		this.nextId = 1
		this.pending = new Map()
		this.buf = ''
	}
	async connect() {
		this.sock = net.createConnection(this.sockPath)
		await new Promise((res, rej) => {
			this.sock.once('connect', res)
			this.sock.once('error', rej)
		})
		this.sock.setNoDelay?.(true)
		this.sock.on('data', (chunk) => {
			this.buf += chunk.toString('utf8')
			let nl
			while ((nl = this.buf.indexOf('\n')) >= 0) {
				const line = this.buf.slice(0, nl).trim()
				this.buf = this.buf.slice(nl + 1)
				if (!line) continue
				try {
					const msg = JSON.parse(line)
					if (msg.id != null && this.pending.has(msg.id)) {
						const { resolve } = this.pending.get(msg.id)
						this.pending.delete(msg.id)
						resolve(msg)
					}
				} catch {}
			}
		})
		const auth = await this.call('auth.hello', { role: 'cli', control_token: this.token })
		if (auth.error) throw new Error(`auth.hello failed: ${JSON.stringify(auth.error)}`)
	}
	call(method, params = {}) {
		const id = this.nextId++
		return new Promise((resolve, reject) => {
			const timer = setTimeout(() => {
				this.pending.delete(id)
				reject(new Error(`RPC timeout (${method})`))
			}, 15_000)
			this.pending.set(id, {
				resolve: (v) => {
					clearTimeout(timer)
					resolve(v)
				}
			})
			this.sock.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
		})
	}
	close() {
		try {
			this.sock?.destroy()
		} catch {}
	}
}

async function startEphemeralDaemon() {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lt-all-sla-'))
	const runtimeDir = path.join(tmpDir, 'run')
	const dataDir = path.join(tmpDir, 'data')
	fs.mkdirSync(runtimeDir, { recursive: true })
	fs.mkdirSync(dataDir, { recursive: true })
	const proc = spawn(
		LATTICE_BIN,
		[
			'daemon',
			'start',
			'--tui-only',
			'--no-webhooks',
			'--no-orchestrator-bootstrap',
			'--load-examples',
			'--runtime-dir',
			runtimeDir,
			'--data-dir',
			dataDir
		],
		{
			stdio: 'ignore',
			env: {
				...process.env,
				LATTICE_NO_AUTO_MCP: '1',
				LATTICE_NO_HUB_DISCOVERY: '1',
				LATTICE_WEB_PORT: '0',
				LATTICE_RUNTIME_DIR: runtimeDir,
				LATTICE_DATA_DIR: dataDir
			}
		}
	)
	const sockPath = path.join(runtimeDir, 'control.sock')
	const tokPath = path.join(runtimeDir, 'control.token')
	const mcpPath = path.join(runtimeDir, 'mcp.json')
	for (let i = 0; i < 150; i++) {
		if (fs.existsSync(sockPath) && fs.existsSync(tokPath) && fs.existsSync(mcpPath)) break
		await sleep(40)
	}
	const token = fs.readFileSync(tokPath, 'utf8').trim()
	const mcpCfg = JSON.parse(fs.readFileSync(mcpPath, 'utf8'))
	const ctrl = new ControlClient(sockPath, token)
	await ctrl.connect()
	return { proc, tmpDir, runtimeDir, dataDir, ctrl, mcpCfg }
}

async function main() {
	const { proc, tmpDir, ctrl, mcpCfg } = await startEphemeralDaemon()
	const checks = []
	let slowCount = 0
	let errCount = 0

	async function measure(category, name, fn, { allowSlowMs = null, skipSla = false } = {}) {
		const limit = allowSlowMs ?? SLA_MS
		const t0 = performance.now()
		try {
			const res = await fn()
			const ms = Number((performance.now() - t0).toFixed(2))
			const rpcErr = res && typeof res === 'object' && 'error' in res && res.error
			const ok = !rpcErr && (skipSla || ms <= limit)
			if (rpcErr) errCount++
			else if (!skipSla && ms > limit) slowCount++
			checks.push({
				category,
				name,
				ok,
				ms,
				limit_ms: limit,
				error: rpcErr ? JSON.stringify(rpcErr) : null
			})
			const tag = ok ? 'PASS' : rpcErr ? 'ERR ' : 'SLOW'
			console.log(`[${tag}] ${category.padEnd(14)} ${name.padEnd(36)} ${String(ms).padStart(6)}ms (<= ${limit}ms)${rpcErr ? ' — ' + JSON.stringify(rpcErr) : ''}`)
			return res
		} catch (e) {
			const ms = Number((performance.now() - t0).toFixed(2))
			errCount++
			checks.push({ category, name, ok: false, ms, limit_ms: limit, error: String(e?.message || e) })
			console.log(`[ERR ] ${category.padEnd(14)} ${name.padEnd(36)} ${String(ms).padStart(6)}ms — ${e?.message || e}`)
			return null
		}
	}

	async function httpMcp(seatId, mode, body) {
		const url = `${mcpCfg.url}?seat=${encodeURIComponent(seatId)}&mode=${mode}`
		const res = await fetch(url, {
			method: 'POST',
			headers: {
				'Content-Type': 'application/json',
				Authorization: `Bearer ${mcpCfg.token}`,
				'X-Lattice-Seat': seatId
			},
			body: JSON.stringify(body)
		})
		const json = await res.json()
		if (json.error || json.result?.isError) return { error: json.error || json.result }
		return json
	}

	try {
		// Warm up HTTP keep-alive socket once
		await fetch(mcpCfg.health_url)

		// ── 1. SESSION / WORKSPACE / TAB / PANE LIFECYCLE ──
		const wsOpen = await measure('session', 'session.workspace.open', () =>
			ctrl.call('session.workspace.open', { name: 'sla-ws', cwd: tmpDir })
		)
		const wsId = wsOpen?.result?.workspace_id
		await measure('session', 'session.workspace.rename', () =>
			ctrl.call('session.workspace.rename', { workspace_id: wsId, name: 'sla-ws-renamed' })
		)
		const t1 = await measure('session', 'session.tab.open (alpha)', () =>
			ctrl.call('session.tab.open', { workspace_id: wsId, name: 'alpha', program: 'sh' })
		)
		const t2 = await measure('session', 'session.tab.open (beta)', () =>
			ctrl.call('session.tab.open', { workspace_id: wsId, name: 'beta', program: 'sh' })
		)
		const seatA = t1?.result?.seat_id
		const seatB = t2?.result?.seat_id
		const tabB = t2?.result?.tab_id
		await measure('session', 'session.tab.rename', () =>
			ctrl.call('session.tab.rename', { workspace_id: wsId, tab_id: tabB, name: 'beta' })
		)
		const pSplit = await measure('session', 'session.pane.open (split)', () =>
			ctrl.call('session.pane.open', { workspace_id: wsId, tab_id: tabB, name: 'gamma', program: 'sh' })
		)
		const seatC = pSplit?.result?.seat_id
		await measure('session', 'session.get', () => ctrl.call('session.get', {}))
		await measure('session', 'session.pane.list', () => ctrl.call('session.pane.list', {}))
		await measure('session', 'session.pane.get', () => ctrl.call('session.pane.get', { target: seatA }))
		await measure('session', 'session.pane.rename', () =>
			ctrl.call('session.pane.rename', { target: seatC, name: 'gamma-peer' })
		)
		await measure('session', 'session.pane.resize', () =>
			ctrl.call('session.pane.resize', { target: seatA, cols: 120, rows: 40 })
		)
		await measure('session', 'session.pane.send_text', () =>
			ctrl.call('session.pane.send_text', { target: seatA, text: 'echo SLA_MARKER\n' })
		)
		await measure('session', 'session.pane.send_keys', () =>
			ctrl.call('session.pane.send_keys', { target: seatA, keys: ['Enter'] })
		)
		await measure('session', 'session.pane.run', () =>
			ctrl.call('session.pane.run', { target: seatA, command: 'echo RUN_OK' })
		)
		await measure('session', 'session.pane.read (visible)', () =>
			ctrl.call('session.pane.read', { target: seatA, source: 'visible', lines: 50 })
		)
		await measure('session', 'session.pane.read (all scrollback)', () =>
			ctrl.call('session.pane.read', { target: seatA, source: 'all', lines: 200 })
		)
		await measure('session', 'session.focus', () =>
			ctrl.call('session.focus', { workspace_id: wsId, tab_id: tabB })
		)
		await measure('session', 'session.pane.move', () =>
			ctrl.call('session.pane.move', { target: seatC, direction: 'left' })
		)
		await measure('session', 'session.tab.move', () =>
			ctrl.call('session.tab.move', { workspace_id: wsId, tab_id: tabB, direction: 'left' })
		)
		await measure('session', 'session.workspace.move', () =>
			ctrl.call('session.workspace.move', { workspace_id: wsId, direction: 'up' })
		)
		await measure('session', 'session.pane.respawn', () =>
			ctrl.call('session.pane.respawn', { target: seatC })
		)

		// ── 2. MESSAGING & AGENT.* MULTI-LANE IPC ──
		await measure('messaging', 'msg.whoami', () => ctrl.call('msg.whoami', { seat_id: seatA }))
		await measure('messaging', 'msg.peers', () => ctrl.call('msg.peers', { seat_id: seatA }))
		await measure('messaging', 'agent.whoami', () => ctrl.call('agent.whoami', { seat_id: seatA }))
		await measure('messaging', 'agent.list', () => ctrl.call('agent.list', { seat_id: seatA }))
		await measure('messaging', 'agent.roster', () => ctrl.call('agent.roster', { seat_id: seatA }))
		await measure('messaging', 'agent.find', () => ctrl.call('agent.find', { seat_id: seatA, query: 'beta' }))
		const m1 = await measure('messaging', 'msg.send (lane-a)', () =>
			ctrl.call('msg.send', {
				from_seat: seatA,
				to_target: 'beta',
				lane: 'lane-a',
				delivery_mode: 'mailbox',
				text: 'hello beta'
			})
		)
		const m1Id = m1?.result?.msg_id
		await measure('messaging', 'msg.inbox (unread)', () =>
			ctrl.call('msg.inbox', { seat_id: seatB, status: 'pending', auto_ack: false })
		)
		await measure('messaging', 'msg.reply', () =>
			ctrl.call('msg.reply', { seat_id: seatB, msg_id: m1Id, text: 'reply from beta' })
		)
		await measure('messaging', 'msg.ack', () => ctrl.call('msg.ack', { msg_id: m1Id, caller_seat: seatB }))
		await measure('messaging', 'msg.list', () => ctrl.call('msg.list', { recipient: seatB, limit: 20 }))
		await measure('messaging', 'msg.overview', () => ctrl.call('msg.overview', {}))
		await measure('messaging', 'agent.tell', () =>
			ctrl.call('agent.tell', { _caller_seat_id: seatA, target: 'beta', message: 'quick tell' })
		)
		await measure('messaging', 'session.pane.tell', () =>
			ctrl.call('session.pane.tell', { _caller_seat_id: seatA, target: 'beta', message: 'pane tell' })
		)
		await measure('messaging', 'msg.wait (instant ready)', () =>
			ctrl.call('msg.wait', { seat_id: seatB, timeout_ms: 500, auto_ack: true })
		)
		// Event-driven msg.wait wakeup latency (<10ms!)
		await measure('messaging', 'msg.wait (live async wake)', async () => {
			const w = ctrl.call('msg.wait', { seat_id: seatB, timeout_ms: 2000, auto_ack: true })
			await sleep(2)
			const tSend = performance.now()
			await ctrl.call('msg.send', {
				from_seat: seatA,
				to_target: 'beta',
				lane: 'wake',
				delivery_mode: 'mailbox',
				text: 'wake-now'
			})
			const r = await w
			const wakeMs = performance.now() - tSend
			if (!r.result?.messages?.length || wakeMs > SLA_MS) {
				return { error: `wake took ${wakeMs.toFixed(2)}ms` }
			}
			return r
		})

		// ── 3. ALWAYS-ON HTTP MCP (ALL 14 TOOLS) ──
		await measure('mcp-http', 'mcp initialize', () =>
			httpMcp(seatA, 'orchestrator', { jsonrpc: '2.0', id: 1, method: 'initialize', params: {} })
		)
		await measure('mcp-http', 'mcp tools/list (14 tools)', () =>
			httpMcp(seatA, 'orchestrator', { jsonrpc: '2.0', id: 2, method: 'tools/list', params: {} })
		)
		await measure('mcp-http', 'mcp tool: whoami', () =>
			httpMcp(seatA, 'orchestrator', { jsonrpc: '2.0', id: 3, method: 'tools/call', params: { name: 'whoami', arguments: {} } })
		)
		await measure('mcp-http', 'mcp tool: list_teammates', () =>
			httpMcp(seatA, 'orchestrator', { jsonrpc: '2.0', id: 4, method: 'tools/call', params: { name: 'list_teammates', arguments: {} } })
		)
		await measure('mcp-http', 'mcp tool: send_message', () =>
			httpMcp(seatA, 'orchestrator', {
				jsonrpc: '2.0',
				id: 5,
				method: 'tools/call',
				params: { name: 'send_message', arguments: { to: 'beta', lane: 'mcp-lane', message: 'hi via http mcp' } }
			})
		)
		await measure('mcp-http', 'mcp tool: check_inbox', () =>
			httpMcp(seatB, 'orchestrator', { jsonrpc: '2.0', id: 6, method: 'tools/call', params: { name: 'check_inbox', arguments: {} } })
		)
		await measure('mcp-http', 'mcp tool: reply_message', () =>
			httpMcp(seatB, 'orchestrator', {
				jsonrpc: '2.0',
				id: 7,
				method: 'tools/call',
				params: { name: 'reply_message', arguments: { message: 'mcp reply ok' } }
			})
		)
		await measure('mcp-http', 'mcp tool: wait_for_message', () =>
			httpMcp(seatA, 'orchestrator', {
				jsonrpc: '2.0',
				id: 8,
				method: 'tools/call',
				params: { name: 'wait_for_message', arguments: { timeout_ms: 500 } }
			})
		)
		await measure('mcp-http', 'mcp tool: dag_create', () =>
			httpMcp(seatA, 'orchestrator', {
				jsonrpc: '2.0',
				id: 9,
				method: 'tools/call',
				params: { name: 'dag_create', arguments: { name: 'mcp-dag', nodes: 'a:Init@alpha,b:Work>a@beta' } }
			})
		)
		await measure('mcp-http', 'mcp tool: dag_status', () =>
			httpMcp(seatA, 'orchestrator', { jsonrpc: '2.0', id: 10, method: 'tools/call', params: { name: 'dag_status', arguments: {} } })
		)
		await measure('mcp-http', 'mcp tool: dag_update', () =>
			httpMcp(seatA, 'orchestrator', {
				jsonrpc: '2.0',
				id: 11,
				method: 'tools/call',
				params: { name: 'dag_update', arguments: { node: 'a', action: 'start' } }
			})
		)
		await measure('mcp-http', 'mcp tool: dag_batch', () =>
			httpMcp(seatA, 'orchestrator', {
				jsonrpc: '2.0',
				id: 12,
				method: 'tools/call',
				params: { name: 'dag_batch', arguments: { ops: 'done:a,start:b,done:b' } }
			})
		)
		const mcpPane = await measure('mcp-http', 'mcp tool: pane_open', () =>
			httpMcp(seatA, 'orchestrator', {
				jsonrpc: '2.0',
				id: 13,
				method: 'tools/call',
				params: { name: 'pane_open', arguments: { name: 'mcp-helper', program: 'sh', workspace_id: wsId } }
			})
		)
		await measure('mcp-http', 'mcp tool: pane_read', () =>
			httpMcp(seatA, 'orchestrator', {
				jsonrpc: '2.0',
				id: 14,
				method: 'tools/call',
				params: { name: 'pane_read', arguments: { target: 'mcp-helper', lines: 20 } }
			})
		)
		await measure('mcp-http', 'mcp tool: pane_close', () =>
			httpMcp(seatA, 'orchestrator', {
				jsonrpc: '2.0',
				id: 15,
				method: 'tools/call',
				params: { name: 'pane_close', arguments: { target: 'mcp-helper' } }
			})
		)
		await measure('mcp-http', 'mcp tool: orchestrator_status', () =>
			httpMcp(seatA, 'orchestrator', {
				jsonrpc: '2.0',
				id: 16,
				method: 'tools/call',
				params: { name: 'orchestrator_status', arguments: {} }
			})
		)
		// GET /mcp SSE live server-push (<10ms!)
		await measure('mcp-http', 'mcp GET /mcp SSE push', async () => {
			return await new Promise((resolve) => {
				let resolved = false
				let sendTime = 0
				const req = http.request(
					{
						hostname: '127.0.0.1',
						port: mcpCfg.port,
						path: `/mcp?seat=${encodeURIComponent(seatB)}`,
						method: 'GET',
						headers: { Authorization: `Bearer ${mcpCfg.token}` }
					},
					(res) => {
						let buf = ''
						res.on('data', (chunk) => {
							buf += chunk.toString('utf8')
							if (buf.includes(': connected') && !sendTime) {
								sendTime = performance.now()
								ctrl.call('msg.send', {
									from_seat: seatA,
									to_target: seatB,
									lane: 'sse-sla',
									delivery_mode: 'mailbox',
									text: 'sse-push-ping'
								})
							}
							if (buf.includes('notifications/message') && !resolved) {
								resolved = true
								req.destroy()
								resolve({ ok: true, push_ms: performance.now() - sendTime })
							}
						})
					}
				)
				req.on('error', (e) => {
					if (!resolved) {
						resolved = true
						resolve({ error: String(e) })
					}
				})
				req.end()
				setTimeout(() => {
					if (!resolved) {
						resolved = true
						req.destroy()
						resolve({ error: 'SSE push timed out' })
					}
				}, 2000)
			})
		})
		await ctrl.call('msg.inbox', { seat_id: seatB, status: 'pending', auto_ack: true })

		// ── 4. PURE-RUST NATIVE DAG ENGINE ──
		const dCreate = await measure('dag', 'dag.create', () =>
			ctrl.call('dag.create', { name: 'sla-dag', nodes: 'd1:A@alpha,d2:B>d1@beta,d3:C>d1@gamma-peer,d4:D>d2+d3@alpha' })
		)
		const dagId = dCreate?.result?.dag_id
		await measure('dag', 'dag.list', () => ctrl.call('dag.list', {}))
		await measure('dag', 'dag.status', () => ctrl.call('dag.status', { dag_id: dagId }))
		await measure('dag', 'dag.set (start)', () => ctrl.call('dag.set', { dag_id: dagId, node: 'd1', action: 'start' }))
		await measure('dag', 'dag.batch (done+unlock)', () =>
			ctrl.call('dag.batch', { dag_id: dagId, ops: 'done:d1,start:d2,start:d3,done:d2,done:d3,start:d4,done:d4' })
		)
		await measure('dag', 'dag.set (rework cascade)', () =>
			ctrl.call('dag.set', { dag_id: dagId, node: 'd2', action: 'rework', note: 'redo' })
		)
		await measure('dag', 'dag.reset', () => ctrl.call('dag.reset', { dag_id: dagId }))

		// ── 5. ORCHESTRATOR, BUNDLES, SEATS, ARTIFACTS, APPROVALS, ESCALATIONS ──
		await measure('orchestrator', 'orchestrator.status', () => ctrl.call('orchestrator.status', {}))
		await measure('orchestrator', 'registry.list', () => ctrl.call('registry.list', {}))
		await measure('orchestrator', 'registry.get', () => ctrl.call('registry.get', { bundle_id: 'lattice.coding-pcr' }))
		const bStart = await measure('orchestrator', 'bundle.start (coding-pcr)', () =>
			ctrl.call('bundle.start', { bundle_id: 'lattice.coding-pcr', auto_execute: false, inputs: { goal: 'sla test' } })
		)
		const runId = bStart?.result?.run_id
		await measure('orchestrator', 'bundle.list', () => ctrl.call('bundle.list', { limit: 20 }))
		await measure('orchestrator', 'bundle.get', () => ctrl.call('bundle.get', { run_id: runId }))
		await measure('orchestrator', 'bundle.graph.get', () => ctrl.call('bundle.graph.get', { run_id: runId }))
		const sList = await measure('orchestrator', 'seat.list', () => ctrl.call('seat.list', { run_id: runId }))
		const seat0 = sList?.result?.seats?.[0]?.seat_id
		if (seat0) {
			await measure('orchestrator', 'seat.get', () => ctrl.call('seat.get', { seat_id: seat0 }))
			await measure('orchestrator', 'seat.activity', () => ctrl.call('seat.activity', { seat_id: seat0 }))
			await measure('orchestrator', 'seat.transcript.list', () => ctrl.call('seat.transcript.list', { seat_id: seat0 }))
			await measure('orchestrator', 'artifact.list', () => ctrl.call('artifact.list', { run_id: runId }))
		}
		const appr = await measure('orchestrator', 'approval.create', () =>
			ctrl.call('approval.create', { run_id: runId, seat_id: seat0 || 'seat', title: 'SLA gate', rationale: 'approve test' })
		)
		await measure('orchestrator', 'approval.list', () => ctrl.call('approval.list', { run_id: runId }))
		const apprId = appr?.result?.record_id || appr?.result?.id
		if (apprId) {
			await measure('orchestrator', 'approval.resolve', () =>
				ctrl.call('approval.resolve', { record_id: apprId, decision: 'approved', note: 'ok' })
			)
		}
		await measure('orchestrator', 'escalation.list', () => ctrl.call('escalation.list', {}))
		await measure('orchestrator', 'bundle.cancel', () => ctrl.call('bundle.cancel', { run_id: runId }))

		// ── 6. MULTI-LANE WORK QUEUES & DLQ ──
		await measure('queue', 'queue.create', () => ctrl.call('queue.create', { name: 'sla-q', max_attempts: 1 }))
		await measure('queue', 'queue.list', () => ctrl.call('queue.list', {}))
		await measure('queue', 'queue.stats', () => ctrl.call('queue.stats', { name: 'sla-q' }))
		const qPush = await measure('queue', 'queue.push', () =>
			ctrl.call('queue.push', { queue: 'sla-q', job_type: 'task', payload: { x: 1 } })
		)
		await measure('queue', 'queue.peek', () => ctrl.call('queue.peek', { queue: 'sla-q', limit: 5 }))
		const qPull = await measure('queue', 'queue.pull', () =>
			ctrl.call('queue.pull', { queue: 'sla-q', worker_id: 'w1', limit: 1 })
		)
		const job = qPull?.result?.jobs?.[0] || qPull?.result?.job
		await measure('queue', 'queue.heartbeat', () =>
			ctrl.call('queue.heartbeat', { job_id: job.job_id, worker_id: 'w1', lease_token: job.lease_token })
		)
		await measure('queue', 'queue.job.get', () => ctrl.call('queue.job.get', { job_id: job.job_id }))
		await measure('queue', 'queue.job.list', () => ctrl.call('queue.job.list', { queue: 'sla-q', limit: 10 }))
		await measure('queue', 'queue.nack (->DLQ)', () =>
			ctrl.call('queue.nack', { job_id: job.job_id, worker_id: 'w1', lease_token: job.lease_token, error: 'boom' })
		)
		await measure('queue', 'queue.dlq.list', () => ctrl.call('queue.dlq.list', { queue: 'sla-q' }))
		await measure('queue', 'queue.dlq.replay', () => ctrl.call('queue.dlq.replay', { queue: 'sla-q', job_id: job.job_id }))
		const qPull2 = await ctrl.call('queue.pull', { queue: 'sla-q', worker_id: 'w1', limit: 1 })
		const job2 = qPull2?.result?.jobs?.[0] || qPull2?.result?.job
		await measure('queue', 'queue.ack', () =>
			ctrl.call('queue.ack', { job_id: job2.job_id, worker_id: 'w1', lease_token: job2.lease_token, result: { ok: true } })
		)
		await measure('queue', 'queue.pause', () => ctrl.call('queue.pause', { name: 'sla-q' }))
		await measure('queue', 'queue.resume', () => ctrl.call('queue.resume', { name: 'sla-q' }))
		await measure('queue', 'queue.overview', () => ctrl.call('queue.overview', {}))
		await measure('queue', 'queue.purge', () => ctrl.call('queue.purge', { name: 'sla-q' }))
		await measure('queue', 'queue.delete', () => ctrl.call('queue.delete', { name: 'sla-q' }))

		// ── 7. MEMORY STORE ──
		const memAdd = await measure('memory', 'memory.add', () =>
			ctrl.call('memory.add', {
				scope: 'repo',
				scope_key: 'sla-ws',
				category: 'fact',
				title: 'IPC SLA',
				content: 'All agent actions must complete in under 10ms'
			})
		)
		const memId = memAdd?.result?.memory?.memory_id || memAdd?.result?.memory_id
		await measure('memory', 'memory.list', () =>
			ctrl.call('memory.list', { scope: 'repo', scope_key: 'sla-ws', limit: 10 })
		)
		await measure('memory', 'memory.search', () =>
			ctrl.call('memory.search', { scope: 'repo', scope_key: 'sla-ws', query: 'under 10ms', limit: 10 })
		)
		if (memId) {
			await measure('memory', 'memory.pin', () => ctrl.call('memory.pin', { memory_id: memId, pinned: true }))
			await measure('memory', 'memory.delete', () => ctrl.call('memory.delete', { memory_id: memId }))
		}
		await measure('memory', 'memory.maintain', () => ctrl.call('memory.maintain', {}))

		// ── 8. TRACES & METRICS ──
		await measure('traces', 'trace.status', () => ctrl.call('trace.status', {}))
		await measure('traces', 'trace.ingest', () =>
			ctrl.call('trace.ingest', {
				trace_id: 'tr_sla_001',
				span_id: 'sp_001',
				name: 'agent.action',
				kind: 'llm',
				status: 'ok',
				duration_ms: 1.2,
				attributes: { model: 'test' }
			})
		)
		await measure('traces', 'trace.list', () => ctrl.call('trace.list', { limit: 10 }))
		await measure('traces', 'metrics.summary', () => ctrl.call('metrics.summary', {}))

		// ── 9. EVALS (DATASETS, SCORES, TEMPLATES, QUEUES, TARGETS, FLAGS) ──
		const ds = await measure('evals', 'eval.dataset.create', () =>
			ctrl.call('eval.dataset.create', { name: 'sla-ds', description: 'sla test dataset' })
		)
		const dsId = ds?.result?.dataset_id || ds?.result?.dataset?.dataset_id
		await measure('evals', 'eval.dataset.list', () => ctrl.call('eval.dataset.list', {}))
		if (dsId) {
			await measure('evals', 'eval.dataset.get', () => ctrl.call('eval.dataset.get', { dataset_id: dsId }))
			await measure('evals', 'eval.dataset.add_items', () =>
				ctrl.call('eval.dataset.add_items', {
					dataset_id: dsId,
					items: [{ input: 'What is 2+2?', expected_output: '4' }]
				})
			)
			await measure('evals', 'eval.dataset.items', () => ctrl.call('eval.dataset.items', { dataset_id: dsId }))
			await measure('evals', 'eval.dataset.delete', () => ctrl.call('eval.dataset.delete', { dataset_id: dsId }))
		}
		const sc = await measure('evals', 'eval.score_config.create', () =>
			ctrl.call('eval.score_config.create', { name: 'sla_acc', data_type: 'numeric', min_value: 0, max_value: 1 })
		)
		await measure('evals', 'eval.score_config.list', () => ctrl.call('eval.score_config.list', {}))
		await measure('evals', 'eval.score.upsert', () =>
			ctrl.call('eval.score.upsert', { name: 'sla_acc', value: 0.99, trace_id: 'tr_sla_001', source: 'api' })
		)
		await measure('evals', 'eval.score.list', () => ctrl.call('eval.score.list', { trace_id: 'tr_sla_001' }))
		await measure('evals', 'eval.score.stats', () => ctrl.call('eval.score.stats', {}))
		await measure('evals', 'eval.flag.list', () => ctrl.call('eval.flag.list', {}))
		const tpl = await measure('evals', 'eval.template.create', () =>
			ctrl.call('eval.template.create', { name: 'sla-tpl', prompt: 'Score {{output}}', score_name: 'sla_acc' })
		)
		await measure('evals', 'eval.template.list', () => ctrl.call('eval.template.list', {}))
		const tplId = tpl?.result?.template?.template_id || tpl?.result?.template_id
		if (tplId) {
			await measure('evals', 'eval.template.get', () => ctrl.call('eval.template.get', { template_id: tplId }))
		}
		const eq = await measure('evals', 'eval.queue.create', () =>
			ctrl.call('eval.queue.create', { name: 'sla-aq', description: 'annotation queue' })
		)
		await measure('evals', 'eval.queue.list', () => ctrl.call('eval.queue.list', {}))
		const eqId = eq?.result?.queue?.queue_id || eq?.result?.queue_id
		if (eqId) {
			const eqItem = await measure('evals', 'eval.queue.enqueue', () =>
				ctrl.call('eval.queue.enqueue', { queue_id: eqId, object_type: 'trace', object_id: 'tr_sla_001' })
			)
			await measure('evals', 'eval.queue.items', () => ctrl.call('eval.queue.items', { queue_id: eqId }))
			const itemId = eqItem?.result?.item?.item_id || eqItem?.result?.item_id
			if (itemId) {
				await measure('evals', 'eval.queue.complete', () =>
					ctrl.call('eval.queue.complete', { item_id: itemId, note: 'reviewed' })
				)
			}
		}
		const et = await measure('evals', 'eval.target.create', () =>
			ctrl.call('eval.target.create', { name: 'sla-target', check_message: 'Output must contain ok', evaluator: 'contains', config: { expected: 'ok' }, enabled: true })
		)
		await measure('evals', 'eval.target.list', () => ctrl.call('eval.target.list', {}))
		const etId = et?.result?.target?.target_id || et?.result?.target_id
		if (etId) {
			await measure('evals', 'eval.target.get', () => ctrl.call('eval.target.get', { target_id: etId }))
			await measure('evals', 'eval.target.toggle', () => ctrl.call('eval.target.toggle', { target_id: etId, enabled: false }))
			await measure('evals', 'eval.target.delete', () => ctrl.call('eval.target.delete', { target_id: etId }))
		}

		// ── 10. AUTOMATION (VAULT, ADAPTER, LOOP, WEBHOOK, FLOW, SCHEDULE) ──
		await measure('automation', 'vault.set', () => ctrl.call('vault.set', { name: 'sla-tok', value: 'secret-123' }))
		await measure('automation', 'vault.list', () => ctrl.call('vault.list', {}))
		await measure('automation', 'vault.meta', () => ctrl.call('vault.meta', { name: 'sla-tok' }))
		await measure('automation', 'vault.overview', () => ctrl.call('vault.overview', {}))
		await measure('automation', 'vault.delete', () => ctrl.call('vault.delete', { name: 'sla-tok' }))
		await measure('automation', 'adapter.create', () =>
			ctrl.call('adapter.create', { name: 'sla-http', url: 'https://example.com', auth_type: 'none' })
		)
		await measure('automation', 'adapter.list', () => ctrl.call('adapter.list', {}))
		await measure('automation', 'adapter.get', () => ctrl.call('adapter.get', { name: 'sla-http' }))
		await measure('automation', 'adapter.overview', () => ctrl.call('adapter.overview', {}))
		await measure('automation', 'adapter.delete', () => ctrl.call('adapter.delete', { name: 'sla-http' }))
		await ctrl.call('queue.create', { name: 'sla-loop-q' })
		const lp = await measure('automation', 'loop.create', () =>
			ctrl.call('loop.create', {
				name: 'sla-loop',
				kind: 'queue_consumer',
				interval_ms: 60000,
				source: { queue: 'sla-loop-q' },
				action: { kind: 'noop' },
				enabled: false
			})
		)
		const lpName = lp?.result?.loop?.name || 'sla-loop'
		await measure('automation', 'loop.list', () => ctrl.call('loop.list', {}))
		await measure('automation', 'loop.get', () => ctrl.call('loop.get', { name: lpName }))
		await measure('automation', 'loop.pause', () => ctrl.call('loop.pause', { name: lpName }))
		await measure('automation', 'loop.resume', () => ctrl.call('loop.resume', { name: lpName }))
		await measure('automation', 'loop.status', () => ctrl.call('loop.status', { name: lpName }))
		await measure('automation', 'loop.overview', () => ctrl.call('loop.overview', {}))
		await measure('automation', 'loop.delete', () => ctrl.call('loop.delete', { name: lpName }))
		await measure('automation', 'webhook.status', () => ctrl.call('webhook.status', {}))
		await measure('automation', 'webhook.create', () =>
			ctrl.call('webhook.create', { slug: 'sla-wh', auth_mode: 'none', target_queue: 'sla-loop-q' })
		)
		await measure('automation', 'webhook.get', () => ctrl.call('webhook.get', { slug: 'sla-wh' }))
		await measure('automation', 'webhook.list', () => ctrl.call('webhook.list', {}))
		await measure('automation', 'webhook.overview', () => ctrl.call('webhook.overview', {}))
		await measure('automation', 'webhook.delete', () => ctrl.call('webhook.delete', { slug: 'sla-wh' }))
		await measure('automation', 'flow.apply', () =>
			ctrl.call('flow.apply', {
				spec: {
					name: 'sla-flow',
					queues: [{ name: 'sla-flow-q' }],
					loops: [{ name: 'sla-flow-loop', kind: 'queue_consumer', interval_ms: 60000, source: { queue: 'sla-flow-q' }, action: { kind: 'noop' }, enabled: false }]
				}
			})
		)
		await measure('automation', 'flow.get', () => ctrl.call('flow.get', { name: 'sla-flow' }))
		await measure('automation', 'flow.list', () => ctrl.call('flow.list', {}))
		await measure('automation', 'flow.overview', () => ctrl.call('flow.overview', {}))
		await measure('automation', 'flow.delete (--cascade)', () =>
			ctrl.call('flow.delete', { name: 'sla-flow', cascade: true })
		)
		const sch = await measure('automation', 'schedule.upsert', () =>
			ctrl.call('schedule.upsert', {
				name: 'sla-sched',
				cron_expr: '0 * * * *',
				bundle_id: 'lattice.coding-pcr',
				enabled: false
			})
		)
		await measure('automation', 'schedule.list', () => ctrl.call('schedule.list', {}))
		const schId = sch?.result?.schedule?.schedule_id || sch?.result?.schedule_id
		if (schId) {
			await measure('automation', 'schedule.toggle', () =>
				ctrl.call('schedule.toggle', { schedule_id: schId, enabled: false })
			)
			await measure('automation', 'schedule.delete', () =>
				ctrl.call('schedule.delete', { schedule_id: schId })
			)
		}

		// ── 11. POLICY, PROFILES, AUDIT & SYSTEM INTROSPECTION ──
		await measure('governance', 'policy.get', () => ctrl.call('policy.get', {}))
		await measure('governance', 'policy.overview', () => ctrl.call('policy.overview', {}))
		await measure('governance', 'profile.save', () =>
			ctrl.call('profile.save', { name: 'sla-prof', description: 'sla profile' })
		)
		await measure('governance', 'profile.get', () => ctrl.call('profile.get', { name: 'sla-prof' }))
		await measure('governance', 'profile.list', () => ctrl.call('profile.list', {}))
		await measure('governance', 'profile.delete', () => ctrl.call('profile.delete', { name: 'sla-prof' }))
		await measure('governance', 'audit.tail', () => ctrl.call('audit.tail', { limit: 10 }))
		await measure('governance', 'audit.verify', () => ctrl.call('audit.verify', {}))
		await measure('governance', 'system.info', () => ctrl.call('system.info', {}))
		await measure('governance', 'tls.status', () => ctrl.call('tls.status', {}))
		await measure('governance', 'settings.get', () => ctrl.call('settings.get', {}))
		await measure('governance', 'harness.list', () => ctrl.call('harness.list', {}))
		await measure('governance', 'endpoint.list', () => ctrl.call('endpoint.list', {}))

		// Clean up panes & workspace (<10ms!)
		await measure('session', 'session.pane.close', () => ctrl.call('session.pane.close', { target: seatC }))
		await measure('session', 'session.tab.close', () =>
			ctrl.call('session.tab.close', { workspace_id: wsId, tab_id: tabB })
		)
		await measure('session', 'session.workspace.close', () =>
			ctrl.call('session.workspace.close', { workspace_id: wsId })
		)

		const passed = checks.filter((c) => c.ok).length
		const lats = checks.map((c) => c.ms).sort((a, b) => a - b)
		const p50 = lats[Math.floor(lats.length * 0.5)] || 0
		const p95 = lats[Math.min(lats.length - 1, Math.floor(lats.length * 0.95))] || 0
		const p99 = lats[Math.min(lats.length - 1, Math.floor(lats.length * 0.99))] || 0
		const maxMs = lats[lats.length - 1] || 0
		const slowest = [...checks].sort((a, b) => b.ms - a.ms).slice(0, 8)
		const summary = {
			timestamp: new Date().toISOString(),
			sla_ms: SLA_MS,
			total: checks.length,
			passed,
			failed_errors: errCount,
			failed_slow: slowCount,
			p50_ms: p50,
			p95_ms: p95,
			p99_ms: p99,
			max_ms: maxMs,
			slowest,
			checks
		}
		console.log(
			`\nAll-Agent-Features <${SLA_MS}ms SLA Suite: ${passed}/${checks.length} PASS (errors=${errCount}, slow>${SLA_MS}ms=${slowCount}, p50=${p50}ms, p95=${p95}ms, p99=${p99}ms, max=${maxMs}ms)`
		)
		if (slowest.length) {
			console.log('Top slowest operations:')
			for (const s of slowest) {
				console.log(`  - ${s.category}:${s.name} = ${s.ms}ms${s.error ? ' [ERR]' : ''}`)
			}
		}
		if (JSON_OUT) {
			fs.mkdirSync(path.dirname(JSON_OUT), { recursive: true })
			fs.writeFileSync(JSON_OUT, JSON.stringify(summary, null, 2))
		}
		process.exitCode = passed === checks.length ? 0 : 1
	} finally {
		ctrl.close()
		try {
			proc.kill('SIGTERM')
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
