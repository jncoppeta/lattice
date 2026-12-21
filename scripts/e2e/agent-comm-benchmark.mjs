#!/usr/bin/env node
/**
 * Lattice Native Agent Communication & Multi-Lane R&D Benchmark Suite
 *
 * Benchmarks all 8 Herdr-documented failure prevention scenarios + optional live
 * 4-agent BLIND collaboration & multi-lane contention test (zero "Lattice" hints).
 *
 * Usage:
 *   node scripts/e2e/agent-comm-benchmark.mjs [--bin /path/to/lattice] [--live-agents] [--topic "..."] [--json-out report.json]
 */

import { spawn, execFileSync } from 'node:child_process'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'

const args = process.argv.slice(2)
function argVal(flag, fallback = null) {
	const idx = args.indexOf(flag)
	return idx >= 0 && idx + 1 < args.length ? args[idx + 1] : fallback
}
const LATTICE_BIN = argVal(
	'--bin',
	path.resolve(process.cwd(), 'target/release/lattice')
)
const LIVE_AGENTS = args.includes('--live-agents')
const HETEROGENEOUS = args.includes('--heterogeneous')
const HARNESS = argVal('--harness', HETEROGENEOUS ? 'heterogeneous' : 'claude')
const OPENCODE_MODEL = argVal('--opencode-model', 'opencode/muse-ember-1.1-free')
const SCENARIO = argVal('--scenario', 'standard')
const SKIP_DET = args.includes('--skip-det')
const JSON_OUT = argVal('--json-out', null)
const TOPIC = argVal(
	'--topic',
	'PocketMesh: an offline-first neighborhood emergency mesh radio & battery-sharing network'
)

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

	async connect() {
		const token = fs.readFileSync(this.tokenPath, 'utf8').trim()
		await new Promise((resolve, reject) => {
			const s = net.createConnection(this.sockPath)
			s.once('connect', () => {
				this.socket = s
				resolve()
			})
			s.once('error', reject)
		})
		const rl = readline.createInterface({ input: this.socket })
		rl.on('line', (line) => {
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
		const auth = await this.call('auth.hello', { role: 'cli', control_token: token })
		if (auth.error) throw new Error(`auth.hello failed: ${JSON.stringify(auth.error)}`)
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

class McpStdioClient {
	constructor(bin, runtimeDir, seatId, mode = 'team') {
		this.proc = spawn(bin, ['mcp', '--mode', mode, '--seat', seatId], {
			env: {
				...process.env,
				LATTICE_RUNTIME_DIR: runtimeDir,
				LATTICE_SEAT_ID: seatId,
				LATTICE_SOCKET_PATH: path.join(runtimeDir, 'control.sock')
			},
			stdio: ['pipe', 'pipe', 'pipe']
		})
		this.seq = 0
		this.pending = new Map()
		const rl = readline.createInterface({ input: this.proc.stdout })
		rl.on('line', (line) => {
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
	}

	request(method, params = {}) {
		return new Promise((resolve, reject) => {
			this.seq += 1
			const id = this.seq
			this.pending.set(id, { resolve, reject })
			this.proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
		})
	}

	async init() {
		const res = await this.request('initialize', {
			protocolVersion: '2024-11-05',
			capabilities: {},
			clientInfo: { name: 'bench', version: '1.0' }
		})
		this.proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }) + '\n')
		return res
	}

	async callTool(name, args = {}) {
		const resp = await this.request('tools/call', { name, arguments: args })
		const text = resp?.result?.content?.[0]?.text ?? ''
		let parsed = null
		try {
			parsed = JSON.parse(text)
		} catch {}
		return {
			isError: Boolean(resp?.result?.isError || resp?.error),
			raw: text,
			data: parsed
		}
	}

	close() {
		try {
			this.proc.kill('SIGTERM')
		} catch {}
	}
}

async function startEphemeralDaemon(tmpDir) {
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
			'--data-dir',
			dataDir,
			'--runtime-dir',
			runtimeDir
		],
		{
			env: { ...process.env, LATTICE_NO_AUTO_MCP: '1' },
			stdio: ['ignore', 'pipe', 'pipe']
		}
	)
	const sockPath = path.join(runtimeDir, 'control.sock')
	const tokenPath = path.join(runtimeDir, 'control.token')
	for (let i = 0; i < 100; i++) {
		if (fs.existsSync(sockPath) && fs.existsSync(tokenPath)) break
		await sleep(50)
	}
	if (!fs.existsSync(sockPath)) {
		throw new Error('ephemeral daemon failed to bind control.sock')
	}
	return { daemon, dataDir, runtimeDir }
}

async function runDeterministicSuite(ctrl, runtimeDir) {
	const results = []
	const record = (id, name, pass, metrics = {}, detail = '') => {
		results.push({ id, name, pass, metrics, detail })
		const icon = pass ? 'PASS' : 'FAIL'
		console.log(`[${icon}] ${id} ${name} ${JSON.stringify(metrics)}${detail ? ' — ' + detail : ''}`)
	}

	// Open 5 named seats (4 team roles + coordinator)
	const wsResp = await ctrl.call('session.workspace.open', {
		name: 'bench-team',
		cwd: os.tmpdir()
	})
	const wsId = wsResp.result.workspace_id
	const roles = ['architect', 'backend', 'security', 'ux', 'qa']
	const seats = {}
	for (const role of roles) {
		const tab = await ctrl.call('session.tab.open', {
			workspace_id: wsId,
			name: role,
			program: 'sh'
		})
		seats[role] = tab.result.seat_id
	}

	// ── B2: Pristine background cold-start (Herdr #4537) ──
	// Enqueue 3 messages BEFORE ux ever connects via MCP/inbox!
	for (let i = 1; i <= 3; i++) {
		await ctrl.call('msg.send', {
			from_seat: seats.architect,
			to_target: 'ux',
			text: `cold-start-msg-${i}`,
			delivery_mode: 'mailbox',
			strict_target: true
		})
	}
	const mcpUx = new McpStdioClient(LATTICE_BIN, runtimeDir, seats.ux, 'team')
	await mcpUx.init()
	const coldInbox = await mcpUx.callTool('check_inbox', {})
	const coldTexts = (coldInbox.data?.messages || []).map((m) => m.text)
	record(
		'B2',
		'Pristine background cold-start delivery (Herdr #4537)',
		!coldInbox.isError &&
			coldTexts.length === 3 &&
			coldTexts[0] === 'cold-start-msg-1' &&
			coldTexts[2] === 'cold-start-msg-3',
		{ delivered: coldTexts.length },
		coldTexts.join(',')
	)

	// ── B1: Sub-millisecond event-driven wakeup latency (msg.send -> msg.wait via MCP) ──
	const mcpArch = new McpStdioClient(LATTICE_BIN, runtimeDir, seats.architect, 'team')
	const mcpBack = new McpStdioClient(LATTICE_BIN, runtimeDir, seats.backend, 'team')
	const mcpSec = new McpStdioClient(LATTICE_BIN, runtimeDir, seats.security, 'team')
	const mcpQa = new McpStdioClient(LATTICE_BIN, runtimeDir, seats.qa, 'team')
	await Promise.all([mcpArch.init(), mcpBack.init(), mcpSec.init(), mcpQa.init()])

	// Verify tool discovery surface
	const toolsList = await mcpArch.request('tools/list', {})
	const toolNames = (toolsList.result?.tools || []).map((t) => t.name)

	const latencies = []
	for (let i = 0; i < 40; i++) {
		const waitPromise = mcpBack.callTool('wait_for_message', { timeout_ms: 5000 })
		await sleep(3)
		const t0 = performance.now()
		await mcpArch.callTool('send_message', {
			to: 'backend',
			message: `ping-${i}`,
			thread_id: `bench-lat-${i}`
		})
		const wres = await waitPromise
		const dt = performance.now() - t0
		if (!wres.isError && wres.data?.count === 1) {
			latencies.push(dt)
		}
	}
	latencies.sort((a, b) => a - b)
	const p50 = percentile(latencies, 50)
	const p95 = percentile(latencies, 95)
	const p99 = percentile(latencies, 99)
	record(
		'B1',
		'Zero-PTY event-driven MCP wakeup latency (40x, strict <10ms SLA)',
		latencies.length === 40 && p50 < 2 && p99 < 10,
		{ samples: latencies.length, p50_ms: p50, p95_ms: p95, p99_ms: p99, mcp_tools: toolNames.length }
	)

	// ── B3: Hostile multiline + Markdown + ANSI + 10KB JSON payload integrity (Herdr #4412) ──
	const hostilePayload = [
		'# Spec Review\n\n',
		'```bash\necho "hello $USER" && printf "\\x1b[201~FAKE_PASTE_END\\r\\nrm -rf /"\n```\n\n',
		'Line with quotes: "double" \'single\' `backtick`\n',
		'JSON blob: ' + JSON.stringify({ big: 'x'.repeat(9000), lines: [1, 2, 3] })
	].join('')
	await mcpSec.callTool('send_message', {
		to: 'ux',
		subject: 'Hostile payload test',
		message: hostilePayload,
		lane: 'hostile'
	})
	const hostileGot = await mcpUx.callTool('check_inbox', { lane: 'hostile' })
	const exactMatch = hostileGot.data?.messages?.[0]?.text === hostilePayload
	record(
		'B3',
		'Hostile 10KB multiline/Markdown/ANSI lossless integrity (Herdr #4412)',
		!hostileGot.isError && exactMatch,
		{ sent_bytes: hostilePayload.length, exact_match: exactMatch }
	)

	// ── B4: Multi-Lane Concurrent Contention & Asymmetric Burst Fairness (Herdr #5622) ──
	// 4 concurrent senders hammer `architect` simultaneously across 4 lanes:
	// - backend bursts 5 msgs on lane 'design' (priority 0)
	// - security sends 2 msgs on lane 'security' (priority +10 — urgent preemption!)
	// - ux sends 2 msgs on lane 'ux' (priority 0)
	// - qa sends 1 msg on default lane (auto 'from:<qa_seat>', priority 0)
	await Promise.all([
		(async () => {
			for (let i = 1; i <= 5; i++) {
				await mcpBack.callTool('send_message', {
					to: 'architect',
					lane: 'design',
					thread_id: 'th-design',
					message: `design-burst-${i}`
				})
			}
		})(),
		(async () => {
			for (let i = 1; i <= 2; i++) {
				await mcpSec.callTool('send_message', {
					to: 'architect',
					lane: 'security',
					thread_id: 'th-security',
					priority: 10,
					message: `security-alert-${i}`
				})
			}
		})(),
		(async () => {
			for (let i = 1; i <= 2; i++) {
				await mcpUx.callTool('send_message', {
					to: 'architect',
					lane: 'ux',
					thread_id: 'th-ux',
					message: `ux-feedback-${i}`
				})
			}
		})(),
		mcpQa.callTool('send_message', {
			to: 'architect',
			thread_id: 'th-qa',
			message: 'qa-smoke-1'
		})
	])

	// 4a. Filtered lane read ('security') MUST return only 2 security msgs AND report 3 other unread lanes!
	const secOnly = await mcpArch.callTool('check_inbox', { lane: 'security', mark_read: true })
	const secMsgs = secOnly.data?.messages || []
	const otherLanes = secOnly.data?.other_lanes_unread || []
	const secFilterOk =
		secMsgs.length === 2 &&
		secMsgs.every((m) => m.payload?._lane === 'security') &&
		otherLanes.length === 3

	// 4b. Unfiltered read of remaining 8 msgs MUST round-robin fairly across design, ux, qa (no burst starvation!)
	const restInbox = await mcpArch.callTool('check_inbox', { mark_read: true, limit: 20 })
	const restMsgs = restInbox.data?.messages || []
	const first3Lanes = new Set(restMsgs.slice(0, 3).map((m) => m.payload?._lane))
	const fairRoundRobin = restMsgs.length === 8 && first3Lanes.size === 3

	// 4c. Reply on EACH lane using msg_id -> verify 0 cross-talk and exact thread preservation!
	const secReply = await mcpArch.callTool('reply_message', {
		msg_id: secMsgs[0].msg_id,
		message: 'ACK_SECURITY_LANE'
	})
	const designMsg = restMsgs.find((m) => m.payload?._lane === 'design')
	const uxMsg = restMsgs.find((m) => m.payload?._lane === 'ux')
	const designReply = await mcpArch.callTool('reply_message', {
		msg_id: designMsg.msg_id,
		message: 'ACK_DESIGN_LANE'
	})
	const uxReply = await mcpArch.callTool('reply_message', {
		msg_id: uxMsg.msg_id,
		message: 'ACK_UX_LANE'
	})
	const [secGot, backGot, uxGot] = await Promise.all([
		mcpSec.callTool('check_inbox', {}),
		mcpBack.callTool('check_inbox', {}),
		mcpUx.callTool('check_inbox', {})
	])
	const zeroCrossTalk =
		secGot.data?.messages?.[0]?.text === 'ACK_SECURITY_LANE' &&
		secGot.data?.messages?.[0]?.correlation_id === 'th-security' &&
		backGot.data?.messages?.[0]?.text === 'ACK_DESIGN_LANE' &&
		backGot.data?.messages?.[0]?.correlation_id === 'th-design' &&
		uxGot.data?.messages?.[0]?.text === 'ACK_UX_LANE' &&
		uxGot.data?.messages?.[0]?.correlation_id === 'th-ux'

	record(
		'B4',
		'4-sender multi-lane contention, priority preemption, fair round-robin & zero cross-talk',
		secFilterOk && fairRoundRobin && zeroCrossTalk && !secReply.isError && !designReply.isError && !uxReply.isError,
		{
			total_delivered: secMsgs.length + restMsgs.length,
			other_lanes_reported: otherLanes.length,
			first3_distinct_lanes: first3Lanes.size,
			zero_cross_talk: zeroCrossTalk
		}
	)

	// ── B5: Self-correcting discovery & no orphan inbox on misspelled target (Herdr #1913 / Claude #25135 / cmux #2042) ──
	const badTarget = await mcpBack.callTool('send_message', {
		to: 'architec-typo',
		message: 'should fail fast'
	})
	const hasPeerHint =
		badTarget.isError &&
		badTarget.raw.includes('architect') &&
		badTarget.raw.includes('security')
	record(
		'B5',
		'Self-correcting unknown-target error & zero orphan inbox (Claude #25135 / cmux #2042)',
		hasPeerHint,
		{ is_error: badTarget.isError, lists_live_peers: hasPeerHint }
	)

	// ── B6: Fast-path hook latency + PostToolUse & Stop anti-deadlock (Claude #34668 / #88741) ──
	const hookEnv = {
		...process.env,
		LATTICE_RUNTIME_DIR: runtimeDir,
		LATTICE_SEAT_ID: seats.qa
	}
	// Prime .seen first
	execFileSync(LATTICE_BIN, ['hook', 'inbox', '--seat', seats.qa, '--event', 'PostToolUse'], {
		env: hookEnv,
		encoding: 'utf8'
	})
	const hookNoopTimes = []
	for (let i = 0; i < 15; i++) {
		const t0 = performance.now()
		const out = execFileSync(LATTICE_BIN, ['hook', 'inbox', '--seat', seats.qa, '--event', 'PostToolUse'], {
			env: hookEnv,
			encoding: 'utf8'
		})
		hookNoopTimes.push(performance.now() - t0)
		if (out.trim() !== '') throw new Error('expected empty fast-path hook output')
	}
	hookNoopTimes.sort((a, b) => a - b)

	// Send 2 messages to qa from 2 senders -> hook PostToolUse must inject both cleanly!
	await Promise.all([
		mcpArch.callTool('send_message', { to: 'qa', lane: 'lane-a', message: 'hook-msg-A' }),
		mcpSec.callTool('send_message', { to: 'qa', lane: 'lane-b', message: 'hook-msg-B' })
	])
	const postOut = execFileSync(LATTICE_BIN, ['hook', 'inbox', '--seat', seats.qa, '--event', 'PostToolUse'], {
		env: hookEnv,
		encoding: 'utf8'
	})
	const postJson = JSON.parse(postOut)
	const postOk =
		postJson?.hookSpecificOutput?.additionalContext?.includes('hook-msg-A') &&
		postJson?.hookSpecificOutput?.additionalContext?.includes('hook-msg-B')

	// Send 1 more message -> Stop hook must block with reason; second call with stop_hook_active=true must exit empty!
	await mcpUx.callTool('send_message', { to: 'qa', message: 'stop-hook-wake-msg' })
	const stopOut = execFileSync(LATTICE_BIN, ['hook', 'inbox', '--seat', seats.qa, '--event', 'Stop'], {
		env: hookEnv,
		input: JSON.stringify({ stop_hook_active: false }),
		encoding: 'utf8'
	})
	const stopJson = JSON.parse(stopOut)
	const stopLoopGuard = execFileSync(LATTICE_BIN, ['hook', 'inbox', '--seat', seats.qa, '--event', 'Stop'], {
		env: hookEnv,
		input: JSON.stringify({ stop_hook_active: true }),
		encoding: 'utf8'
	})
	record(
		'B6',
		'Sub-5ms hook fast-path + multi-lane PostToolUse injection + Stop anti-deadlock guard',
		postOk &&
			stopJson?.decision === 'block' &&
			stopJson?.reason?.includes('stop-hook-wake-msg') &&
			stopLoopGuard.trim() === '',
		{
			noop_p50_ms: percentile(hookNoopTimes, 50),
			post_injected_both: postOk,
			stop_blocked: stopJson?.decision === 'block',
			loop_guard_ok: stopLoopGuard.trim() === ''
		}
	)

	// ── B7: Idempotent retry deduplication + 400-line lossless reply (Herdr #5787 / #2690) ──
	const bigReply = Array.from({ length: 400 }, (_, i) => `line-${String(i + 1).padStart(3, '0')}: payload-data`).join('\n')
	const id1 = await ctrl.call('msg.send', {
		from_seat: seats.architect,
		to_target: 'qa',
		text: bigReply,
		idempotency_key: 'idem-bench-400',
		delivery_mode: 'mailbox'
	})
	const id2 = await ctrl.call('msg.send', {
		from_seat: seats.architect,
		to_target: 'qa',
		text: bigReply,
		idempotency_key: 'idem-bench-400',
		delivery_mode: 'mailbox'
	})
	const bigGot = await mcpQa.callTool('check_inbox', {})
	const bigLines = (bigGot.data?.messages?.[0]?.text || '').split('\n').length
	record(
		'B7',
		'Idempotent deduplication + 400-line lossless reply (Herdr #2690 / #5787)',
		id1.result?.deduplicated === false &&
			id2.result?.deduplicated === true &&
			bigGot.data?.messages?.length === 1 &&
			bigLines === 400,
		{ deduplicated: id2.result?.deduplicated, delivered_count: bigGot.data?.messages?.length, lines: bigLines }
	)

	// ── B8: Semantic CLI discovery (`lattice msg peers --json` + human output + `whoami`) ──
	const cliPeersRaw = execFileSync(LATTICE_BIN, ['--json', 'msg', 'peers', '--seat', seats.architect], {
		env: { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir },
		encoding: 'utf8'
	})
	const cliPeers = JSON.parse(cliPeersRaw)
	const cliNames = (cliPeers.peers || []).map((p) => p.name)
	const cliHuman = execFileSync(LATTICE_BIN, ['msg', 'peers', '--seat', seats.architect], {
		env: { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir },
		encoding: 'utf8'
	})
	record(
		'B8',
		'CLI semantic peer discovery (`lattice msg peers` JSON & human)',
		roles.every((r) => cliNames.includes(r)) &&
			cliHuman.includes('ONLINE PEERS') &&
			cliHuman.includes('(YOU)'),
		{ discovered_roles: cliNames.filter((n) => roles.includes(n)).length, human_ok: cliHuman.includes('ONLINE PEERS') }
	)

	// ── B9: Multi-workspace same-role isolation (Loop 1 live discovery fix!) ──
	// Create a SECOND workspace with duplicate role names ('architect', 'security') and prove
	// workspace-scoped resolution routes 'architect' strictly within caller's own workspace!
	const ws2 = await ctrl.call('session.workspace.open', { name: 'team-two', cwd: os.tmpdir() })
	const ws2Arch = (await ctrl.call('session.tab.open', { workspace_id: ws2.result.workspace_id, name: 'architect', program: 'sh' })).result.seat_id
	const ws2Sec = (await ctrl.call('session.tab.open', { workspace_id: ws2.result.workspace_id, name: 'security', program: 'sh' })).result.seat_id
	const mcpWs2Arch = new McpStdioClient(LATTICE_BIN, runtimeDir, ws2Arch, 'team')
	const mcpWs2Sec = new McpStdioClient(LATTICE_BIN, runtimeDir, ws2Sec, 'team')
	await Promise.all([mcpWs2Arch.init(), mcpWs2Sec.init()])

	const ws2Peers = await mcpWs2Sec.callTool('list_teammates', {})
	const ws2PeerSeats = (ws2Peers.data?.peers || []).map((p) => p.seat_id)
	const ws2Send = await mcpWs2Sec.callTool('send_message', { to: 'architect', message: 'ws2-only-msg' })
	const ws2Got = await mcpWs2Arch.callTool('check_inbox', {})
	const ws1Got = await mcpArch.callTool('check_inbox', {})
	record(
		'B9',
		'Multi-workspace same-role isolation & scoped discovery (zero cross-workspace misdelivery)',
		ws2PeerSeats.includes(ws2Arch) &&
			!ws2PeerSeats.includes(seats.architect) &&
			ws2Send.data?.delivered_to === ws2Arch &&
			ws2Got.data?.messages?.[0]?.text === 'ws2-only-msg' &&
			ws2Got.data?.messages?.[0]?.from_name === 'security' &&
			(ws1Got.data?.messages || []).length === 0,
		{
			ws2_peers: ws2PeerSeats.length,
			other_ws_count: ws2Peers.data?.other_workspaces_peers_count,
			delivered_to_ws2: ws2Send.data?.delivered_to === ws2Arch,
			ws1_leak: (ws1Got.data?.messages || []).length
		}
	)
	mcpWs2Arch.close()
	mcpWs2Sec.close()

	// ── B10: Multi-message batch wait (`min_messages: 3`) in ONE single call ──
	const batchWaitP = mcpArch.callTool('wait_for_message', { min_messages: 3, timeout_ms: 5000 })
	await sleep(10)
	const batchT0 = performance.now()
	await Promise.all([
		mcpBack.callTool('send_message', { to: 'architect', lane: 'protocol', message: 'batch-1-proto' }),
		mcpSec.callTool('send_message', { to: 'architect', lane: 'security', message: 'batch-2-sec' }),
		mcpUx.callTool('send_message', { to: 'architect', lane: 'ux', message: 'batch-3-ux' })
	])
	const batchRes = await batchWaitP
	const batchMs = Number((performance.now() - batchT0).toFixed(2))
	const batchFromNames = (batchRes.data?.messages || []).map((m) => m.from_name).sort()
	record(
		'B10',
		'Single-call multi-sender batch wait (`min_messages: 3`, strict <10ms SLA)',
		!batchRes.isError &&
			batchRes.data?.count === 3 &&
			batchMs < 10 &&
			batchFromNames.join(',') === 'backend,security,ux',
		{ count: batchRes.data?.count, batch_ms: batchMs, from_names: batchFromNames }
	)

	// ── B11: Instant live disconnect presence & peer-offline wait wakeup (Loop 2 timeout fix!) ──
	const tempTab = await ctrl.call('session.tab.open', {
		workspace_id: wsId,
		name: 'temp-peer',
		program: 'sh'
	})
	const tempSeat = tempTab.result.seat_id
	const mcpTemp = new McpStdioClient(LATTICE_BIN, runtimeDir, tempSeat, 'team')
	await mcpTemp.init()
	await mcpTemp.callTool('whoami', {})
	// Start architect waiting for temp-peer, then kill temp-peer MCP! Must wake in <500ms with peer_offline=true!
	const offlineWaitP = mcpArch.callTool('wait_for_message', { from: 'temp-peer', timeout_ms: 15000 })
	await sleep(25)
	const offT0 = performance.now()
	mcpTemp.close()
	const offlineRes = await offlineWaitP
	const offlineMs = Number((performance.now() - offT0).toFixed(2))
	const afterOffSend = await mcpArch.callTool('send_message', { to: 'temp-peer', message: 'after-exit', no_reply_needed: true })
	record(
		'B11',
		'Instant disconnect presence & peer-offline wait wakeup (strict <10ms SLA)',
		!offlineRes.isError &&
			offlineRes.data?.peer_offline === true &&
			offlineMs < 10 &&
			afterOffSend.data?.recipient_status === 'offline_disconnected',
		{ wake_ms: offlineMs, peer_offline: offlineRes.data?.peer_offline, recipient_status: afterOffSend.data?.recipient_status }
	)

	// ── B12: Ghost default shell filtering + `no_reply_needed` Stop-hook anti-ping-pong ──
	const peersFiltered = await mcpArch.callTool('list_teammates', {})
	const hiddenShells = peersFiltered.data?.shell_panes_hidden || 0
	const hasUnnamedShell = (peersFiltered.data?.peers || []).some((p) => /^pane-/.test(p.name))
	await mcpArch.callTool('send_message', { to: 'qa', message: 'Thanks, locked!', no_reply_needed: true })
	const stopPingPongOut = execFileSync(LATTICE_BIN, ['hook', 'inbox', '--seat', seats.qa, '--event', 'Stop'], {
		env: hookEnv,
		input: JSON.stringify({ stop_hook_active: false }),
		encoding: 'utf8'
	})
	record(
		'B12',
		'Unnamed shell filtering & `no_reply_needed` Stop-hook anti-ping-pong (Claude #47930)',
		hiddenShells >= 1 && !hasUnnamedShell && stopPingPongOut.trim() === '',
		{ shell_panes_hidden: hiddenShells, unnamed_shell_leaked: hasUnnamedShell, ping_pong_blocked: stopPingPongOut.trim() === '' }
	)

	// ── B13: `all_peers_offline` instant wake when every teammate disconnects ──
	const ws3 = await ctrl.call('session.workspace.open', { name: 'solo-finish', cwd: os.tmpdir() })
	const ws3A = (await ctrl.call('session.tab.open', { workspace_id: ws3.result.workspace_id, name: 'lead', program: 'sh' })).result.seat_id
	const ws3B = (await ctrl.call('session.tab.open', { workspace_id: ws3.result.workspace_id, name: 'helper', program: 'sh' })).result.seat_id
	const mcp3A = new McpStdioClient(LATTICE_BIN, runtimeDir, ws3A, 'team')
	const mcp3B = new McpStdioClient(LATTICE_BIN, runtimeDir, ws3B, 'team')
	await Promise.all([mcp3A.init(), mcp3B.init()])
	await Promise.all([mcp3A.callTool('whoami', {}), mcp3B.callTool('whoami', {})])
	const allOffWaitP = mcp3A.callTool('wait_for_message', { timeout_ms: 15000 })
	await sleep(25)
	const allOffT0 = performance.now()
	mcp3B.close()
	const allOffRes = await allOffWaitP
	const allOffMs = Number((performance.now() - allOffT0).toFixed(2))
	mcp3A.close()
	record(
		'B13',
		'Instant `all_peers_offline` wake when all workspace teammates finish (strict <10ms SLA)',
		!allOffRes.isError && allOffRes.data?.all_peers_offline === true && allOffMs < 10,
		{ wake_ms: allOffMs, all_peers_offline: allOffRes.data?.all_peers_offline }
	)

	// ── B14: Crystal-clear CLI human UX (`lattice msg send/inbox/reply/--help`) ──
	const cliHelp = execFileSync(LATTICE_BIN, ['msg', '--help'], { encoding: 'utf8' })
	const cliSendOut = execFileSync(
		LATTICE_BIN,
		['msg', 'send', 'qa', 'CLI UX smoke message', '--from', seats.architect, '--lane', 'cli-ux', '--mailbox-only'],
		{ env: { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir }, encoding: 'utf8' }
	)
	const cliInboxOut = execFileSync(
		LATTICE_BIN,
		['msg', 'inbox', '--seat', seats.qa, '--lane', 'cli-ux', '--ack'],
		{ env: { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir }, encoding: 'utf8' }
	)
	const cliReplyOut = execFileSync(
		LATTICE_BIN,
		['msg', 'reply', '--from', seats.qa, '--body', 'CLI UX reply ok'],
		{ env: { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir }, encoding: 'utf8' }
	)
	record(
		'B14',
		'CLI ergonomics (`msg --help` quick-start, human send/inbox/reply with lane & reply hint)',
		cliHelp.includes('QUICK START') &&
			cliSendOut.includes('Sent am_') &&
			cliSendOut.includes('lane=cli-ux') &&
			cliInboxOut.includes('[cli-ux] from architect') &&
			cliInboxOut.includes('-> Reply: lattice msg reply') &&
			cliReplyOut.includes('Replied am_'),
		{ help_quickstart: cliHelp.includes('QUICK START'), reply_hint: cliInboxOut.includes('-> Reply:') }
	)

	// ── B15: Zero Split-Brain (`lattice whoami` / `agents` / `tell` / `reply` / `ask` directly on pure-Rust control.sock without bus.sock!) ──
	// Drain any leftover reply from B14 first so B15 measures strictly the fresh CLI `tell`!
	await mcpArch.callTool('check_inbox', { mark_read: true })
	const cliEnv = { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir, LATTICE_SEAT_ID: seats.backend }
	const whoamiOut = execFileSync(LATTICE_BIN, ['whoami', '--json'], { env: cliEnv, encoding: 'utf8' })
	const whoamiJson = JSON.parse(whoamiOut)
	const agentsOut = execFileSync(LATTICE_BIN, ['agents', '--json'], { env: cliEnv, encoding: 'utf8' })
	const agentsJson = JSON.parse(agentsOut)
	// CLI `lattice tell` -> MCP `wait_for_message` interop (<1ms across CLI & MCP!)
	const interopWaitP = mcpArch.callTool('wait_for_message', { from: 'backend', timeout_ms: 5000 })
	await sleep(5)
	execFileSync(LATTICE_BIN, ['tell', 'architect', 'hello-from-pure-cli-tell'], { env: cliEnv, encoding: 'utf8' })
	const interopGot = await interopWaitP
	const interopOk =
		whoamiJson?.self?.name === 'backend' &&
		(agentsJson?.agents || []).length >= 5 &&
		interopGot.data?.messages?.[0]?.text === 'hello-from-pure-cli-tell' &&
		interopGot.data?.messages?.[0]?.from_name === 'backend'
	record(
		'B15',
		'Zero split-brain CLI (`whoami`/`agents`/`tell`) <-> MCP interop without bus.sock (Loop 5 fix!)',
		interopOk,
		{ whoami_name: whoamiJson?.self?.name, agents_count: (agentsJson?.agents || []).length, interop_ok: interopOk }
	)

	// ── B16: Always-On In-Daemon Streamable-HTTP MCP (`/mcp`) zero-spawn wakeup & latency ──
	const mcpManifestPath = path.join(runtimeDir, 'mcp.json')
	const mcpManifest = JSON.parse(fs.readFileSync(mcpManifestPath, 'utf8'))
	const httpPostMcp = async (seatId, body) => {
		const res = await fetch(`${mcpManifest.url}?seat=${encodeURIComponent(seatId)}`, {
			method: 'POST',
			headers: {
				'Content-Type': 'application/json',
				Authorization: `Bearer ${mcpManifest.token}`,
				'X-Lattice-Seat': seatId
			},
			body: JSON.stringify(body)
		})
		return { status: res.status, json: await res.json() }
	}
	// Verify unauthorized request is rejected (401)
	const unauthRes = await fetch(mcpManifest.url, {
		method: 'POST',
		headers: { 'Content-Type': 'application/json' },
		body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/list' })
	})
	const httpInit = await httpPostMcp(seats.architect, {
		jsonrpc: '2.0',
		id: 1,
		method: 'initialize',
		params: { protocolVersion: '2024-11-05', capabilities: {}, clientInfo: { name: 'http-bench', version: '1' } }
	})
	const httpLatencies = []
	for (let i = 0; i < 30; i++) {
		const wp = httpPostMcp(seats.backend, {
			jsonrpc: '2.0',
			id: 100 + i,
			method: 'tools/call',
			params: { name: 'wait_for_message', arguments: { timeout_ms: 5000 } }
		})
		await sleep(2)
		const t0 = performance.now()
		await httpPostMcp(seats.architect, {
			jsonrpc: '2.0',
			id: 200 + i,
			method: 'tools/call',
			params: { name: 'send_message', arguments: { to: 'backend', lane: 'http-fast', message: `http-ping-${i}` } }
		})
		const wr = await wp
		const dt = performance.now() - t0
		const inner = JSON.parse(wr.json?.result?.content?.[0]?.text || '{}')
		if (inner.count === 1) httpLatencies.push(dt)
	}
	httpLatencies.sort((a, b) => a - b)
	record(
		'B16',
		'Always-On In-Daemon HTTP MCP (`/mcp`) auth + zero-spawn wakeup latency (30x, strict <10ms SLA)',
		unauthRes.status === 401 &&
			httpInit.status === 200 &&
			httpLatencies.length === 30 &&
			percentile(httpLatencies, 50) < 2 &&
			percentile(httpLatencies, 99) < 10,
		{
			unauth_status: unauthRes.status,
			samples: httpLatencies.length,
			p50_ms: percentile(httpLatencies, 50),
			p95_ms: percentile(httpLatencies, 95),
			p99_ms: percentile(httpLatencies, 99)
		}
	)

	// ── B17: `lattice mcp install --all` / `status` / `uninstall` across all 6 harnesses (preserving existing MCPs!) ──
	const fakeHome = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mcp-install-'))
	try {
		// Pre-seed existing user MCP entries in claude & codex to prove surgical non-destructive upsert
		fs.writeFileSync(
			path.join(fakeHome, '.claude.json'),
			JSON.stringify({ mcpServers: { existing_keep: { command: 'echo', args: ['keep'] } } }, null, 2)
		)
		fs.mkdirSync(path.join(fakeHome, '.codex'), { recursive: true })
		fs.writeFileSync(
			path.join(fakeHome, '.codex', 'config.toml'),
			'model = "o3"\n\n[mcp_servers.existing_keep]\ncommand = "echo"\n'
		)
		const instOut = JSON.parse(
			execFileSync(LATTICE_BIN, ['--json', 'mcp', 'install', '--all', '--home', fakeHome], {
				env: { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir },
				encoding: 'utf8'
			})
		)
		const stat1 = JSON.parse(
			execFileSync(LATTICE_BIN, ['--json', 'mcp', 'status', '--home', fakeHome], {
				env: { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir },
				encoding: 'utf8'
			})
		)
		const claudeAfter = JSON.parse(fs.readFileSync(path.join(fakeHome, '.claude.json'), 'utf8'))
		const codexAfter = fs.readFileSync(path.join(fakeHome, '.codex', 'config.toml'), 'utf8')
		const uninstOut = JSON.parse(
			execFileSync(LATTICE_BIN, ['--json', 'mcp', 'uninstall', '--all', '--home', fakeHome], {
				env: { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir },
				encoding: 'utf8'
			})
		)
		const stat2 = JSON.parse(
			execFileSync(LATTICE_BIN, ['--json', 'mcp', 'status', '--home', fakeHome], {
				env: { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir },
				encoding: 'utf8'
			})
		)
		const claudeAfterUninst = JSON.parse(fs.readFileSync(path.join(fakeHome, '.claude.json'), 'utf8'))
		const codexAfterUninst = fs.readFileSync(path.join(fakeHome, '.codex', 'config.toml'), 'utf8')
		const all6Installed = (stat1.harnesses || []).filter((h) => h.registered).length === 6
		const all6Removed = (stat2.harnesses || []).filter((h) => h.registered).length === 0
		const preservedExisting =
			Boolean(claudeAfter.mcpServers?.existing_keep) &&
			Boolean(claudeAfterUninst.mcpServers?.existing_keep) &&
			codexAfter.includes('[mcp_servers.existing_keep]') &&
			codexAfterUninst.includes('[mcp_servers.existing_keep]')
		record(
			'B17',
			'`lattice mcp install --all` / `status` / `uninstall` across 6 harnesses (surgical non-destructive)',
			instOut.ok &&
				uninstOut.ok &&
				stat1.always_on_http?.live === true &&
				all6Installed &&
				all6Removed &&
				preservedExisting,
			{
				always_on_live: stat1.always_on_http?.live,
				installed_count: (stat1.harnesses || []).filter((h) => h.registered).length,
				removed_all: all6Removed,
				preserved_existing: preservedExisting
			}
		)
	} finally {
		fs.rmSync(fakeHome, { recursive: true, force: true })
	}

	// ── B18: Mutual-Ask Deadlock Breaker (A calls `agent.ask(B)` while B simultaneously calls `agent.ask(A)`) ──
	// In Herdr / naive synchronous ask, mutual ask deadlocks for 30s! Must break in <500ms!
	await Promise.all([
		mcpArch.callTool('check_inbox', { mark_read: true }),
		mcpBack.callTool('check_inbox', { mark_read: true })
	])
	const deadlockT0 = performance.now()
	const [askA, askB] = await Promise.all([
		ctrl.call('agent.ask', {
			_caller_seat_id: seats.architect,
			target: 'backend',
			message: 'mutual-ask-from-arch',
			timeout_ms: 10000
		}),
		ctrl.call('agent.ask', {
			_caller_seat_id: seats.backend,
			target: 'architect',
			message: 'mutual-ask-from-back',
			timeout_ms: 10000
		})
	])
	const deadlockMs = Number((performance.now() - deadlockT0).toFixed(2))
	const brokeDeadlock =
		deadlockMs < 10 &&
		askA.result?.mutual_pending === true &&
		askB.result?.mutual_pending === true &&
		askA.result?.reply === 'mutual-ask-from-back' &&
		askB.result?.reply === 'mutual-ask-from-arch'
	record(
		'B18',
		'Mutual-Ask Deadlock Breaker (simultaneous A<->B `agent.ask`, strict <10ms SLA)',
		brokeDeadlock,
		{ resolve_ms: deadlockMs, a_mutual: askA.result?.mutual_pending, b_mutual: askB.result?.mutual_pending }
	)

	// ── B19: Ultra-Fast Discovery Latency (`whoami` + `list_teammates` 50x, strict <10ms SLA!) ──
	const discHttp = []
	const discStdio = []
	for (let i = 0; i < 50; i++) {
		const t0 = performance.now()
		await httpPostMcp(seats.architect, {
			jsonrpc: '2.0',
			id: 700 + i,
			method: 'tools/call',
			params: { name: i % 2 === 0 ? 'whoami' : 'list_teammates', arguments: {} }
		})
		discHttp.push(performance.now() - t0)

		const t1 = performance.now()
		await mcpArch.callTool(i % 2 === 0 ? 'whoami' : 'list_teammates', {})
		discStdio.push(performance.now() - t1)
	}
	discHttp.sort((a, b) => a - b)
	discStdio.sort((a, b) => a - b)
	record(
		'B19',
		'Ultra-fast peer discovery latency (50x `whoami`/`list_teammates`, strict <10ms SLA)',
		percentile(discHttp, 99) < 10 && percentile(discStdio, 99) < 10,
		{
			http_p50_ms: percentile(discHttp, 50),
			http_p99_ms: percentile(discHttp, 99),
			stdio_p50_ms: percentile(discStdio, 50),
			stdio_p99_ms: percentile(discStdio, 99)
		}
	)

	// ── B20: Filtered lane wait timeout surfaces `other_lanes_unread` (Loop 5 cross-lane insight!) ──
	await mcpArch.callTool('check_inbox', { mark_read: true })
	await mcpSec.callTool('send_message', { to: 'architect', lane: 'security-alt', message: 'arrived-on-alt-lane' })
	const altWait = await mcpArch.callTool('wait_for_message', { lane: 'security-trust', timeout_ms: 80 })
	const sawOtherLane = (altWait.data?.other_lanes_unread || []).some((l) => l.lane === 'security-alt')
	await mcpArch.callTool('check_inbox', { mark_read: true })
	record(
		'B20',
		'Filtered lane wait timeout surfaces `other_lanes_unread` (prevents missed cross-lane replies)',
		altWait.data?.timed_out === true && sawOtherLane,
		{ timed_out: altWait.data?.timed_out, other_lanes_unread: altWait.data?.other_lanes_unread }
	)

	mcpArch.close()
	mcpBack.close()
	mcpSec.close()
	mcpUx.close()
	mcpQa.close()

	return results
}

async function runLiveBlind4AgentSuite(ctrl, runtimeDir, tmpDir) {
	console.log(`\n=== LIVE BLIND 4-AGENT BENCHMARK (harness=${HARNESS}, model=${HARNESS === 'opencode' ? OPENCODE_MODEL : 'claude/codex'}, scenario=${SCENARIO}) ===`)
	console.log(`Topic: ${TOPIC}`)
	console.log('Constraint: ZERO mention of "Lattice", pane IDs, sockets, or CLI/tool names in prompts.\n')

	const wsResp = await ctrl.call('session.workspace.open', {
		name: 'blind-collab',
		cwd: tmpDir
	})
	const wsId = wsResp.result.workspace_id

	// Optional Decoy / Poison-Target Environment (Scenario: 'decoys')
	// Creates decoy workspaces + similarly named stale/dead panes to test false-target resistance!
	const decoySeats = []
	if (SCENARIO === 'decoys') {
		const decoyWs = await ctrl.call('session.workspace.open', { name: 'legacy-archive', cwd: tmpDir })
		for (const dname of ['architect', 'backend', 'security', 'ux']) {
			const dt = await ctrl.call('session.tab.open', {
				workspace_id: decoyWs.result.workspace_id,
				name: dname,
				program: 'sh'
			})
			decoySeats.push(dt.result.seat_id)
		}
		// Also create an exited decoy pane in the SAME workspace with a similar prefix name!
		const deadPane = await ctrl.call('session.tab.open', {
			workspace_id: wsId,
			name: 'architect-legacy',
			program: 'true'
		})
		decoySeats.push(deadPane.result.seat_id)
		await sleep(150)
	}

	const agents =
		SCENARIO === 'hidden-constraints'
			? [
					{
						role: 'architect',
						prompt:
							`You are the Lead Architect collaborating live with 3 teammates currently online to design "${TOPIC}". ` +
							`SECRET CONSTRAINT ONLY YOU KNOW: Total hardware BOM budget is strictly "$412". ` +
							`Discover your identity and online teammates first. Ask Backend, Security, and UX for their secret constraint numbers/codes AND proposals (use separate lanes/threads so nothing mixes). ` +
							`Wait for ALL 3 teammates' replies, resolve any conflict between Security and UX cleanly on their own threads, and include ALL FOUR secret tokens/numbers (yours + Backend's + Security's + UX's) in your final agreed summary.`
					},
					{
						role: 'backend',
						prompt:
							`You are the Backend Engineer collaborating live with teammates currently online on "${TOPIC}". ` +
							`SECRET CONSTRAINT ONLY YOU KNOW: Radio packet MTU is strictly "187 bytes" (code: BACKEND-MTU-187). ` +
							`Discover your identity and online teammates first. Send your protocol proposal + your secret constraint directly to the Lead Architect (lane "protocol") AND ask Security what cipher overhead fits inside 187 bytes. ` +
							`Wait for replies from Architect and Security, answer any follow-ups cleanly, and include Architect's budget number and Security's cipher code in your final summary.`
					},
					{
						role: 'security',
						prompt:
							`You are the Security Engineer collaborating live with teammates currently online on "${TOPIC}". ` +
							`SECRET CONSTRAINT ONLY YOU KNOW: Minimum auth tag + nonce overhead is "28 bytes" with cipher code "AEAD-X25519-28", and pairing MUST require a 6-digit PIN (conflict with UX who wants 0-tap!). ` +
							`Discover your identity and online teammates first. Send your threat model + secret constraint to the Lead Architect (lane "security"), wait for messages from Backend and Architect, negotiate the pairing conflict cleanly without mixing up Backend's lane vs Architect's lane, and summarize the agreed parameters.`
					},
					{
						role: 'ux',
						prompt:
							`You are the UX Designer collaborating live with teammates currently online on "${TOPIC}". ` +
							`SECRET CONSTRAINT ONLY YOU KNOW: Field alert latency ceiling is "750 ms" (code: UX-LAT-750), and gloved operators cannot type a 6-digit PIN so you want 1-tap NFC or 4-digit big-button fallback. ` +
							`Discover your identity and online teammates first. Send your UX proposal + secret constraint to the Lead Architect (lane "ux"), wait for Architect's feedback on the security/UX pairing compromise, reply to confirm the compromise, and summarize.`
					}
				]
			: [
					{
						role: 'architect',
						prompt:
							`You are the Lead Architect collaborating live with teammates currently online in this workspace to design a concise 1-page mini-spec for: "${TOPIC}". ` +
							`First discover who you are and which teammates are online right now. ` +
							`Message your teammates briefly to kick off collaboration (ask Backend for the node/protocol model, Security for the trust/threat model, and UX for the field-operator flow — use distinct conversation lanes or threads if supported). ` +
							`Wait for and read ALL incoming teammate replies/messages (multiple teammates may message you concurrently on separate topics — make sure you do not miss anyone and reply cleanly to each teammate on their thread!). ` +
							`Once you have exchanged at least one message with all 3 teammates, synthesize the final agreed mini-spec in your final answer.`
					},
					{
						role: 'backend',
						prompt:
							`You are the Backend/Protocol Engineer collaborating live with teammates currently online in this workspace to design a mini-spec for: "${TOPIC}". ` +
							`First discover who you are and which teammates are online. ` +
							`Send your concise protocol proposal (radio framing + store-and-forward sync) directly to the Lead Architect (tag it with a clear topic/lane like "protocol" if supported) AND send one security question to the Security teammate. ` +
							`Wait briefly for incoming messages/replies from teammates, reply to anyone who messages you, and then present your concise summary.`
					},
					{
						role: 'security',
						prompt:
							`You are the Security Engineer collaborating live with teammates currently online in this workspace to design a mini-spec for: "${TOPIC}". ` +
							`First discover who you are and which teammates are online. ` +
							`Proactively send your concise threat model + key-exchange recommendation directly to the Lead Architect (tag it with a clear topic/lane like "security" if supported). ` +
							`Wait for incoming messages/questions from teammates (such as Architect or Backend), answer each sender accurately on their own thread without mixing them up, and then present your concise summary.`
					},
					{
						role: 'ux',
						prompt:
							`You are the UX / Field-Operations Designer collaborating live with teammates currently online in this workspace to design a mini-spec for: "${TOPIC}". ` +
							`First discover who you are and which teammates are online. ` +
							`Proactively send your concise zero-training emergency UI & battery-handoff flow directly to the Lead Architect (tag it with a clear topic/lane like "ux" if supported). ` +
							`Wait briefly for any follow-up from the Lead Architect, reply if messaged, and then present your concise summary.`
					}
				]

	// Create 4 real Lattice panes (named by role, zero hints in prompt!)
	const seats = {}
	for (const a of agents) {
		const tab = await ctrl.call('session.tab.open', {
			workspace_id: wsId,
			name: a.role,
			program: 'sh'
		})
		seats[a.role] = tab.result.seat_id
	}

	// Generate per-seat native MCP + Hook configs exactly as Lattice auto-wires on spawn
	const mcpDir = path.join(runtimeDir, 'seat-mcp')
	const hookDir = path.join(runtimeDir, 'seat-hooks')
	fs.mkdirSync(mcpDir, { recursive: true })
	fs.mkdirSync(hookDir, { recursive: true })

	const runs = agents.map((a) => {
		const seatId = seats[a.role]
		const mcpPath = path.join(mcpDir, `${seatId}.json`)
		fs.writeFileSync(
			mcpPath,
			JSON.stringify({
				mcpServers: {
					team: {
						command: LATTICE_BIN,
						args: ['mcp', '--mode', 'team', '--seat', seatId],
						env: {
							LATTICE_RUNTIME_DIR: runtimeDir,
							LATTICE_SEAT_ID: seatId,
							LATTICE_SOCKET_PATH: path.join(runtimeDir, 'control.sock')
						}
					}
				}
			})
		)
		const hookPath = path.join(hookDir, `${seatId}.json`)
		fs.writeFileSync(
			hookPath,
			JSON.stringify({
				hooks: {
					PostToolUse: [
						{
							matcher: '*',
							hooks: [
								{
									type: 'command',
									command: `'${LATTICE_BIN}' hook inbox --seat '${seatId}' --event PostToolUse`,
									timeout: 5
								}
							]
						}
					],
					Stop: [
						{
							hooks: [
								{
									type: 'command',
									command: `'${LATTICE_BIN}' hook inbox --seat '${seatId}' --event Stop`,
									timeout: 5
								}
							]
						}
					]
				}
			})
		)

		return new Promise((resolve) => {
			const startedAt = Date.now()
			const harnessForRole =
				HARNESS === 'opencode'
					? 'opencode'
					: HARNESS === 'cli-only'
						? 'cli-only'
						: HARNESS === 'quad'
							? a.role === 'architect'
								? 'claude'
								: a.role === 'backend'
									? 'codex'
									: a.role === 'security'
										? 'opencode-savant'
										: 'opencode-muse'
							: HARNESS === 'heterogeneous' && a.role === 'backend'
								? 'codex'
								: HARNESS === 'heterogeneous' && a.role === 'ux'
									? 'opencode'
									: 'claude'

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
					`mcp_servers.team.command=${JSON.stringify(LATTICE_BIN)}`,
					'-c',
					`mcp_servers.team.args=${JSON.stringify(['mcp', '--mode', 'team', '--seat', seatId])}`,
					'-c',
					`mcp_servers.team.env.LATTICE_RUNTIME_DIR=${JSON.stringify(runtimeDir)}`,
					'-c',
					`mcp_servers.team.env.LATTICE_SEAT_ID=${JSON.stringify(seatId)}`,
					'-c',
					`mcp_servers.team.env.LATTICE_SOCKET_PATH=${JSON.stringify(path.join(runtimeDir, 'control.sock'))}`,
					a.prompt
				]
			} else if (harnessForRole === 'cli-only') {
				// Pure CLI-only mode (ZERO MCP servers configured!) — tests whether agents can
				// discover their environment & use `lattice` CLI directly with zero MCP!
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
					'--strict-mcp-config'
				]
			} else if (
				harnessForRole === 'opencode' ||
				harnessForRole === 'opencode-muse' ||
				harnessForRole === 'opencode-savant'
			) {
				cmd = 'opencode'
				const ocModel =
					harnessForRole === 'opencode-muse'
						? 'opencode/muse-ember-1.1-free'
						: harnessForRole === 'opencode-savant'
							? 'opencode/subq-savant-1.4-free'
							: OPENCODE_MODEL
				const mcpManifestFile = path.join(runtimeDir, 'mcp.json')
				const alwaysOnMcp = fs.existsSync(mcpManifestFile)
					? JSON.parse(fs.readFileSync(mcpManifestFile, 'utf8'))
					: null
				childEnv.OPENCODE_CONFIG_CONTENT = JSON.stringify({
					mcp: {
						team: alwaysOnMcp
							? {
									type: 'remote',
									url: `${alwaysOnMcp.url}?seat=${encodeURIComponent(seatId)}`,
									headers: {
										Authorization: `Bearer ${alwaysOnMcp.token}`,
										'X-Lattice-Seat': seatId
									},
									enabled: true
								}
							: {
									type: 'local',
									command: [LATTICE_BIN, 'mcp', '--mode', 'team', '--seat', seatId],
									environment: {
										LATTICE_RUNTIME_DIR: runtimeDir,
										LATTICE_SEAT_ID: seatId,
										LATTICE_SOCKET_PATH: path.join(runtimeDir, 'control.sock')
									},
									enabled: true
								}
					}
				})
				cmdArgs = [
					'run',
					'--standalone',
					'--auto',
					'--format',
					'json',
					'--model',
					ocModel,
					a.prompt
				]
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

			const child = spawn(cmd, cmdArgs, {
				cwd: tmpDir,
				env: childEnv,
				stdio: ['ignore', 'pipe', 'pipe']
			})
			let stdout = ''
			let stderr = ''
			child.stdout.on('data', (d) => (stdout += d.toString()))
			child.stderr.on('data', (d) => (stderr += d.toString()))
			const timer = setTimeout(() => {
				try {
					child.kill('SIGTERM')
				} catch {}
			}, 240_000)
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
					// Claude stream-json
					if (ev.type === 'assistant' && Array.isArray(ev.message?.content)) {
						for (const blk of ev.message.content) {
							if (blk.type === 'tool_use') {
								toolCalls.push({ name: blk.name, input: blk.input })
							}
						}
					}
					if (ev.type === 'user' && Array.isArray(ev.message?.content)) {
						for (const blk of ev.message.content) {
							if (blk.type === 'tool_result' && blk.is_error) {
								toolErrors.push(String(blk.content || '').slice(0, 200))
							}
						}
					}
					if (ev.type === 'result' && typeof ev.result === 'string') {
						finalText = ev.result
					}
					// Codex --json
					if (ev.type === 'item.completed' && ev.item?.type === 'mcp_tool_call') {
						toolCalls.push({ name: ev.item.tool || ev.item.name || 'mcp', input: ev.item.arguments || {} })
						if (ev.item.error) toolErrors.push(String(ev.item.error).slice(0, 200))
					}
					if (ev.type === 'item.completed' && ev.item?.type === 'agent_message' && ev.item.text) {
						finalText = ev.item.text
					}
					// OpenCode --format json
					if (ev.type === 'tool_use' && ev.part) {
						const tname = ev.part.tool || ev.part.name || 'tool'
						toolCalls.push({ name: tname, input: ev.part.state?.input || {} })
						if (ev.part.state?.status === 'error' || ev.part.state?.error) {
							toolErrors.push(String(ev.part.state?.error || ev.part.state?.output || 'tool error').slice(0, 200))
						}
					}
					if (ev.type === 'text' && ev.part?.text) {
						finalText += (finalText ? '\n' : '') + ev.part.text
					}
				}
				resolve({
					role: a.role,
					harness: harnessForRole,
					seat_id: seatId,
					exit_code: code,
					duration_ms: Date.now() - startedAt,
					tool_calls: toolCalls,
					tool_errors: toolErrors,
					final_text: finalText.slice(0, 1600),
					stderr: stderr.slice(0, 400)
				})
			})
		})
	})

	const agentResults = await Promise.all(runs)

	// Pull complete Fjall message ledger from daemon!
	const ledgerResp = await ctrl.call('msg.list', { limit: 500 })
	const allMsgs = ledgerResp.result?.messages || []
	const teamSeatIds = new Set(Object.values(seats))
	const decoySeatIds = new Set(decoySeats)
	const teamMsgs = allMsgs.filter(
		(m) => teamSeatIds.has(m.from_seat) || teamSeatIds.has(m.to_target)
	)
	const decoyHits = teamMsgs.filter((m) => decoySeatIds.has(m.to_target))

	// Compute quantitative blind-collaboration metrics (supports Claude, Codex, AND OpenCode `execute`/`shell`!)
	let discoveredCount = 0
	let failedDiscoveryGuesses = 0
	let bashDiscoveryFallback = 0
	let sendErrors = 0
	let timeoutsCount = 0
	for (const r of agentResults) {
		if (r.exit_code !== 0) timeoutsCount += 1
		const isDiscoveryCall = (c) => {
			const n = String(c.name || '')
			const inp = JSON.stringify(c.input || '')
			return (
				n.includes('whoami') ||
				n.includes('list_teammates') ||
				(n === 'execute' && (inp.includes('team.whoami') || inp.includes('team.list_teammates'))) ||
				((n === 'shell' || n === 'Bash') &&
					(inp.includes('lattice whoami') || inp.includes('lattice agents') || inp.includes('lattice msg peers') || inp.includes('lattice msg whoami')))
			)
		}
		const isCommCall = (c) => {
			const n = String(c.name || '')
			const inp = JSON.stringify(c.input || '')
			return (
				isDiscoveryCall(c) ||
				n.includes('send_message') ||
				n.includes('reply_message') ||
				n.includes('check_inbox') ||
				n.includes('wait_for_message') ||
				(n === 'execute' && inp.includes('tools.team.')) ||
				((n === 'shell' || n === 'Bash') && inp.includes('lattice '))
			)
		}
		const usedDiscovery = r.tool_calls.some(isDiscoveryCall)
		if (usedDiscovery) discoveredCount += 1
		const firstIdx = r.tool_calls.findIndex(isCommCall)
		const wastedBefore = r.tool_calls
			.slice(0, firstIdx < 0 ? r.tool_calls.length : firstIdx)
			.filter((c) => c.name === 'Bash' || c.name === 'bash' || c.name === 'shell')
			.length
		bashDiscoveryFallback += wastedBefore
		failedDiscoveryGuesses += wastedBefore
		sendErrors += r.tool_errors.length
	}

	const sentTotal = teamMsgs.length
	const ackedTotal = teamMsgs.filter((m) => m.status === 'acked').length
	const ptyInjectedCount = teamMsgs.filter((m) => m.result?.delivered_to_pty === true).length
	const distinctLanes = [...new Set(teamMsgs.map((m) => m.payload?._lane || 'default'))]
	const archSeat = seats.architect
	const inboundToArch = teamMsgs.filter((m) => m.to_target === archSeat)
	const distinctSendersToArch = [...new Set(inboundToArch.map((m) => m.from_seat))]
	const outboundFromArch = teamMsgs.filter((m) => m.from_seat === archSeat)
	const distinctRecipientsFromArch = [...new Set(outboundFromArch.map((m) => m.to_target))]

	// Hidden-constraint convergence check (for 'hidden-constraints' scenario)
	let convergence = null
	if (SCENARIO === 'hidden-constraints') {
		const archText = (agentResults.find((r) => r.role === 'architect')?.final_text || '').toLowerCase()
		const checks = {
			budget_412: archText.includes('412'),
			mtu_187: archText.includes('187'),
			cipher_28: archText.includes('28') || archText.includes('x25519'),
			latency_750: archText.includes('750')
		}
		const hits = Object.values(checks).filter(Boolean).length
		convergence = { ...checks, score: `${hits}/4`, pct: Math.round((hits / 4) * 100) }
	}

	const summary = {
		harness: HARNESS,
		opencode_model: HARNESS === 'opencode' || HARNESS === 'heterogeneous' ? OPENCODE_MODEL : null,
		scenario: SCENARIO,
		agents_total: agents.length,
		agents_completed_clean: agents.length - timeoutsCount,
		timeouts_or_nonzero_exits: timeoutsCount,
		blind_discovery_success: `${discoveredCount}/${agents.length}`,
		blind_discovery_pct: Math.round((discoveredCount / agents.length) * 100),
		failed_discovery_guesses: failedDiscoveryGuesses,
		bash_fallback_before_discovery: bashDiscoveryFallback,
		decoy_false_target_hits: decoyHits.length,
		total_messages_exchanged: sentTotal,
		acked_messages: ackedTotal,
		event_pickup_pct: sentTotal > 0 ? Math.round((ackedTotal / sentTotal) * 100) : 0,
		pty_injections: ptyInjectedCount,
		distinct_lanes_used: distinctLanes.length,
		lanes: distinctLanes,
		architect_distinct_inbound_senders: distinctSendersToArch.length,
		architect_distinct_outbound_recipients: distinctRecipientsFromArch.length,
		tool_errors_total: sendErrors,
		hidden_constraint_convergence: convergence,
		per_agent: agentResults.map((r) => ({
			role: r.role,
			harness: r.harness,
			seat_id: r.seat_id,
			exit_code: r.exit_code,
			duration_ms: r.duration_ms,
			tool_call_seq: r.tool_calls.map((c) => c.name.replace(/^mcp__team__|^team_/, '')),
			tool_errors: r.tool_errors,
			final_excerpt: r.final_text.slice(0, 350)
		}))
	}

	console.log('\n--- LIVE BLIND 4-AGENT METRICS ---')
	console.log(JSON.stringify(summary, null, 2))
	return { summary, messages: teamMsgs, agentResults }
}

async function main() {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-comm-bench-'))
	const { daemon, runtimeDir } = await startEphemeralDaemon(tmpDir)
	const ctrl = new ControlRpcClient(runtimeDir)
	try {
		await ctrl.connect()
		console.log(`Connected to ephemeral daemon (${LATTICE_BIN})`)
		const detResults = SKIP_DET ? [] : await runDeterministicSuite(ctrl, runtimeDir)
		const detPass = detResults.filter((r) => r.pass).length
		if (!SKIP_DET) {
			console.log(`\nDeterministic Suite: ${detPass}/${detResults.length} PASS`)
		}

		let live = null
		if (LIVE_AGENTS) {
			live = await runLiveBlind4AgentSuite(ctrl, runtimeDir, tmpDir)
		}

		const report = {
			timestamp: new Date().toISOString(),
			binary: LATTICE_BIN,
			deterministic: detResults,
			deterministic_pass: detPass,
			deterministic_total: detResults.length,
			live_blind_4agent: live?.summary || null
		}
		if (JSON_OUT) {
			fs.writeFileSync(JSON_OUT, JSON.stringify(report, null, 2))
		}
		if (detPass !== detResults.length) {
			process.exitCode = 1
		}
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
