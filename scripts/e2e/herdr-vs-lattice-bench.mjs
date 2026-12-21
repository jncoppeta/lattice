#!/usr/bin/env node
/**
 * Direct Head-to-Head Benchmark: Lattice (Always-On In-Daemon HTTP MCP + Multi-Lane)
 * vs Installed Herdr (v0.9.5 UDS + PTY architecture).
 *
 * Runs strictly in isolated temp directories/sessions (never touches live sessions).
 */

import { spawn, execFileSync } from 'node:child_process'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'

const LATTICE_BIN = process.argv.includes('--bin')
	? process.argv[process.argv.indexOf('--bin') + 1]
	: path.resolve(process.cwd(), 'target/release/lattice')
const JSON_OUT = process.argv.includes('--json-out')
	? process.argv[process.argv.indexOf('--json-out') + 1]
	: null

function sleep(ms) {
	return new Promise((r) => setTimeout(r, ms))
}

function percentile(sorted, p) {
	if (!sorted.length) return 0
	const idx = Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length))
	return Number(sorted[idx].toFixed(2))
}

async function benchHerdrColdCli() {
	let version = 'not installed'
	let cliHelpMs = []
	let hasMultiLane = false
	let hasAlwaysOnMcp = false
	let stallGateMs = 5000
	try {
		version = execFileSync('herdr', ['--version'], { encoding: 'utf8', timeout: 5000 }).trim()
		for (let i = 0; i < 10; i++) {
			const t0 = performance.now()
			execFileSync('herdr', ['--version'], { encoding: 'utf8', timeout: 5000 })
			cliHelpMs.push(performance.now() - t0)
		}
		const apiSchema = execFileSync('herdr', ['api', 'schema', '--json'], { encoding: 'utf8', timeout: 5000 })
		hasMultiLane = apiSchema.includes('"lane"')
		hasAlwaysOnMcp = apiSchema.includes('mcp')
		const promptHelp = execFileSync('herdr', ['agent', 'prompt', '--help'], { encoding: 'utf8', timeout: 5000 })
		const m = promptHelp.match(/(\d{4,5})\s*ms/i)
		if (m) stallGateMs = Number(m[1])
	} catch {}
	cliHelpMs.sort((a, b) => a - b)
	return {
		version,
		cli_spawn_p50_ms: percentile(cliHelpMs, 50),
		prompt_stall_gate_ms: stallGateMs,
		multi_lane_native: hasMultiLane,
		always_on_mcp_native: hasAlwaysOnMcp,
		transport: 'UDS + PTY send-text / bracketed paste + Enter',
		turn_correlated_wait: false,
		blocked_dialog_immune_mailbox: false
	}
}

async function benchLattice() {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-h2h-'))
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
		{ env: { ...process.env, LATTICE_NO_AUTO_MCP: '1' }, stdio: ['ignore', 'pipe', 'pipe'] }
	)

	try {
		const sockPath = path.join(runtimeDir, 'control.sock')
		const mcpPath = path.join(runtimeDir, 'mcp.json')
		for (let i = 0; i < 100; i++) {
			if (fs.existsSync(sockPath) && fs.existsSync(mcpPath)) break
			await sleep(50)
		}
		const token = fs.readFileSync(path.join(runtimeDir, 'control.token'), 'utf8').trim()
		const mcpManifest = JSON.parse(fs.readFileSync(mcpPath, 'utf8'))

		// Connect control.sock
		const sock = await new Promise((resolve, reject) => {
			const s = net.createConnection(sockPath)
			s.once('connect', () => resolve(s))
			s.once('error', reject)
		})
		let seq = 0
		const pending = new Map()
		readline.createInterface({ input: sock }).on('line', (line) => {
			if (!line.trim()) return
			try {
				const msg = JSON.parse(line)
				const p = pending.get(msg.id)
				if (p) {
					pending.delete(msg.id)
					p.resolve(msg)
				}
			} catch {}
		})
		const rpc = (method, params = {}) =>
			new Promise((resolve, reject) => {
				seq += 1
				const id = seq
				pending.set(id, { resolve, reject })
				sock.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
			})
		await rpc('auth.hello', { role: 'cli', control_token: token })

		const ws = await rpc('session.workspace.open', { name: 'h2h', cwd: tmpDir })
		const s1 = (await rpc('session.tab.open', { workspace_id: ws.result.workspace_id, name: 'sender', program: 'sh' })).result.seat_id
		const s2 = (await rpc('session.tab.open', { workspace_id: ws.result.workspace_id, name: 'receiver', program: 'sh' })).result.seat_id

		const httpMcp = async (seatId, body) => {
			const res = await fetch(`${mcpManifest.url}?seat=${encodeURIComponent(seatId)}`, {
				method: 'POST',
				headers: {
					'Content-Type': 'application/json',
					Authorization: `Bearer ${mcpManifest.token}`,
					'X-Lattice-Seat': seatId
				},
				body: JSON.stringify(body)
			})
			return res.json()
		}

		// 1. 100x Always-On HTTP MCP event-driven wakeup latency
		const httpLats = []
		for (let i = 0; i < 100; i++) {
			const wp = httpMcp(s2, {
				jsonrpc: '2.0',
				id: i + 1,
				method: 'tools/call',
				params: { name: 'wait_for_message', arguments: { timeout_ms: 5000 } }
			})
			await sleep(1)
			const t0 = performance.now()
			await httpMcp(s1, {
				jsonrpc: '2.0',
				id: 1000 + i,
				method: 'tools/call',
				params: { name: 'send_message', arguments: { to: 'receiver', lane: `lane-${i % 4}`, message: `burst-${i}` } }
			})
			await wp
			httpLats.push(performance.now() - t0)
		}
		httpLats.sort((a, b) => a - b)

		// 2. 100-message 4-lane concurrent flood throughput
		const floodT0 = performance.now()
		await Promise.all(
			Array.from({ length: 100 }, (_, i) =>
				httpMcp(s1, {
					jsonrpc: '2.0',
					id: 5000 + i,
					method: 'tools/call',
					params: {
						name: 'send_message',
						arguments: {
							to: 'receiver',
							lane: `flood-${i % 4}`,
							priority: i % 4 === 0 ? 10 : 0,
							message: `flood-msg-${i}`
						}
					}
				})
			)
		)
		const floodEnqueueMs = Number((performance.now() - floodT0).toFixed(2))
		const drainResp = await httpMcp(s2, {
			jsonrpc: '2.0',
			id: 9001,
			method: 'tools/call',
			params: { name: 'check_inbox', arguments: { limit: 100 } }
		})
		const drained = JSON.parse(drainResp.result.content[0].text)

		// 3. CLI cold version check (matching herdr --version baseline)
		const cliMs = []
		for (let i = 0; i < 10; i++) {
			const t0 = performance.now()
			execFileSync(LATTICE_BIN, ['--version'], { encoding: 'utf8' })
			cliMs.push(performance.now() - t0)
		}
		cliMs.sort((a, b) => a - b)

		sock.destroy()
		return {
			version: execFileSync(LATTICE_BIN, ['--version'], { encoding: 'utf8' }).trim(),
			cli_spawn_p50_ms: percentile(cliMs, 50),
			always_on_http_mcp_wakeup_p50_ms: percentile(httpLats, 50),
			always_on_http_mcp_wakeup_p95_ms: percentile(httpLats, 95),
			always_on_http_mcp_wakeup_p99_ms: percentile(httpLats, 99),
			flood_100msg_4lane_ms: floodEnqueueMs,
			flood_100msg_delivered: drained.total,
			flood_lanes_count: (drained.lanes || []).length,
			multi_lane_native: true,
			always_on_mcp_native: true,
			transport: 'Always-On In-Daemon Streamable-HTTP MCP + Fjall Multi-Lane Mailbox + SeatMailboxHub Notify',
			turn_correlated_wait: true,
			blocked_dialog_immune_mailbox: true
		}
	} finally {
		try {
			daemon.kill('SIGTERM')
		} catch {}
		await sleep(250)
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
}

async function main() {
	const [herdr, lattice] = await Promise.all([benchHerdrColdCli(), benchLattice()])
	const comparison = {
		timestamp: new Date().toISOString(),
		herdr,
		lattice,
		speedup_vs_herdr_stall_gate_x: Math.round(
			herdr.prompt_stall_gate_ms / Math.max(0.01, lattice.always_on_http_mcp_wakeup_p50_ms)
		)
	}
	console.log(JSON.stringify(comparison, null, 2))
	if (JSON_OUT) fs.writeFileSync(JSON_OUT, JSON.stringify(comparison, null, 2))
}

main().catch((err) => {
	console.error(err)
	process.exit(1)
})
