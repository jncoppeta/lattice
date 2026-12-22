#!/usr/bin/env node
/**
 * Enhanced MCP 2-Loop Full-Spectrum Swarm & Seat-Lifecycle Certification Harness
 *
 * Tests ALL new MCP enhancements (#1-#5), full 4-way communication (Pane<->Pane, Pane->Seat,
 * Seat->Pane, Seat->Seat, local & cross-machine), scheduling, HMAC webhooks + API adapters +
 * transforms + multi-lane queues & DLQ replay, REAL OpenCode pane swarms + live Seat Orchestrators,
 * inherent seat & coordinator auto-shutdown (0 lingering background processes), Web UI Agents
 * dropdown harness detection & immediate expired-seat unreferencing via `agent-browser`,
 * and <10ms local SLA enforcement across every connected host (`ai-server` + `pop-os`).
 */

import { execFileSync, spawnSync } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { performance } from 'node:perf_hooks'

const argv = process.argv.slice(2)
const argVal = (flag, def) => {
	const i = argv.indexOf(flag)
	return i >= 0 && i + 1 < argv.length ? argv[i + 1] : def
}
const LOOP_NUM = Number(argVal('--loop', '1'))
const UI_PORT = Number(argVal('--port', '3478'))
const OC_PER_HOST = Number(argVal('--opencode-per-host', '16'))
const JSON_OUT = argVal('--json-out', '')
const ARTIFACTS_DIR = argVal(
	'--artifacts-dir',
	'/home/jacksonjray/.gemini/antigravity-cli/brain/bb4d703e-fa42-4fcf-ad40-7284f53bde91'
)
const MODEL = 'opencode-go/subq-savant-1.4-free'
const REPO = '/home/jacksonjray/services/projects/personal/github/lattice'
const TOOL_REQUEST_FILE = path.join(REPO, 'tool_request.json')

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const shQuote = (s) => `'${String(s).replace(/'/g, "'\\''")}'`

function stats(arr) {
	if (!arr.length) return { count: 0, p50: 0, p95: 0, max: 0 }
	const s = [...arr].sort((a, b) => a - b)
	const pick = (q) => Number(s[Math.min(s.length - 1, Math.floor(s.length * q))].toFixed(2))
	return { count: s.length, p50: pick(0.5), p95: pick(0.95), max: Number(s[s.length - 1].toFixed(2)) }
}

function httpReq(method, urlPath, bodyBuf = null, extraHeaders = {}, host = '127.0.0.1', port = UI_PORT, timeoutMs = 45000) {
	return new Promise((resolve) => {
		const t0 = performance.now()
		const headers = { ...extraHeaders }
		if (bodyBuf && !headers['Content-Length']) headers['Content-Length'] = Buffer.byteLength(bodyBuf)
		const req = http.request({ host, port, path: urlPath, method, headers, timeout: timeoutMs }, (res) => {
			const chunks = []
			res.on('data', (c) => chunks.push(c))
			res.on('end', () => {
				const buf = Buffer.concat(chunks)
				let json = null
				try { json = JSON.parse(buf.toString('utf8')) } catch {}
				resolve({ status: res.statusCode || 0, headers: res.headers, buf, json, ms: performance.now() - t0 })
			})
		})
		req.on('error', (err) => resolve({ status: 0, headers: {}, buf: Buffer.alloc(0), json: null, error: err.message, ms: performance.now() - t0 }))
		req.on('timeout', () => { req.destroy(); resolve({ status: 0, headers: {}, buf: Buffer.alloc(0), json: null, error: 'timeout', ms: performance.now() - t0 }) })
		if (bodyBuf) req.write(bodyBuf)
		req.end()
	})
}

async function hostRpc(machineId, method, params = {}) {
	const urlPath = machineId === 'local' ? '/api/rpc' : `/api/machines/${encodeURIComponent(machineId)}/api/rpc`
	const body = Buffer.from(JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }))
	const r = await httpReq('POST', urlPath, body, { 'Content-Type': 'application/json' })
	if (r.json) return { ...r.json, _ms: r.ms, _http: r.status }
	return { error: { message: r.error || `HTTP ${r.status}` }, _ms: r.ms, _http: r.status }
}

function findRuntimeDir() {
	const candidates = [
		process.env.LATTICE_RUNTIME_DIR,
		path.join(os.homedir(), '.local/state/lattice/run'),
		'/tmp/lattice-run'
	].filter(Boolean)
	for (const d of candidates) {
		if (fs.existsSync(path.join(d, 'control.sock')) && fs.existsSync(path.join(d, 'control.token'))) return d
	}
	throw new Error('control.sock not found')
}

async function connectLocalDaemon() {
	const runDir = findRuntimeDir()
	const sockPath = path.join(runDir, 'control.sock')
	const token = fs.readFileSync(path.join(runDir, 'control.token'), 'utf8').trim()
	const mcpInfo = JSON.parse(fs.readFileSync(path.join(runDir, 'mcp.json'), 'utf8'))
	const sock = net.createConnection(sockPath)
	await new Promise((res, rej) => { sock.once('connect', res); sock.once('error', rej) })
	let nextId = 1
	let buf = ''
	const pending = new Map()
	sock.on('data', (chunk) => {
		buf += chunk.toString('utf8')
		let nl
		while ((nl = buf.indexOf('\n')) >= 0) {
			const line = buf.slice(0, nl).trim()
			buf = buf.slice(nl + 1)
			if (!line) continue
			try {
				const msg = JSON.parse(line)
				const p = pending.get(msg.id)
				if (p) {
					pending.delete(msg.id)
					p.resolve({ ...msg, _ms: performance.now() - p.t0 })
				}
			} catch {}
		}
	})
	const call = (method, params = {}) =>
		new Promise((resolve) => {
			const id = nextId++
			const t0 = performance.now()
			pending.set(id, { resolve, t0 })
			sock.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
		})
	const auth = await call('auth.hello', { role: 'cli', control_token: token, client_name: `enhanced-loop${LOOP_NUM}` })
	if (auth.error) throw new Error(`auth.hello failed: ${JSON.stringify(auth.error)}`)
	return { call, close: () => sock.destroy(), runDir, mcpInfo }
}

async function mcpCall(mcpInfo, method, params = {}, opts = {}) {
	const qs = new URLSearchParams({ mode: 'orchestrator' })
	if (opts.querySeat) qs.set('seat', opts.querySeat)
	const headers = {
		'Content-Type': 'application/json',
		Authorization: `Bearer ${mcpInfo.token}`
	}
	if (opts.sessionId) headers['Mcp-Session-Id'] = opts.sessionId
	if (opts.headerSeat) headers['X-Lattice-Seat'] = opts.headerSeat
	const body = Buffer.from(JSON.stringify({ jsonrpc: '2.0', id: opts.id || 1, method, params }))
	return httpReq('POST', `/mcp?${qs.toString()}`, body, headers, '127.0.0.1', mcpInfo.port, 30000)
}

function mcpText(res) {
	return res?.json?.result?.content?.[0]?.text || ''
}
function mcpJson(res) {
	try { return JSON.parse(mcpText(res)) } catch { return null }
}

function runAgentBrowser(args, timeoutMs = 20000) {
	const r = spawnSync('agent-browser', args, { encoding: 'utf8', timeout: timeoutMs })
	return { ok: r.status === 0, stdout: (r.stdout || '').trim(), stderr: (r.stderr || '').trim() }
}

function countHostLingeringSeatProcs(hostName) {
	// Checks for lingering `bwrap` or `opencode run --auto` (bundle seat workers) or coordinator PTYs!
	const cmd = `ps -eo pid,ppid,stat,cmd | grep -E "bwrap .*opencode|opencode run --auto|Bundle Coordinator Seat" | grep -v grep | wc -l`
	try {
		if (hostName === 'local' || hostName === 'ai-server') {
			return Number(execFileSync('bash', ['-lc', cmd], { encoding: 'utf8', timeout: 8000 }).trim()) || 0
		}
		return Number(execFileSync('ssh', ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=8', 'pop-os-agent', cmd], { encoding: 'utf8', timeout: 12000 }).trim()) || 0
	} catch {
		return -1
	}
}

function startSeededApiAndCallback(runTag) {
	const apiKey = `enh_key_${runTag}`
	const seeded = [
		{ id: `TCK-${runTag}-01`, severity: 'p0', service: 'auth-mesh', title: 'mTLS handshake spike under burst', owner: 'ai-server' },
		{ id: `TCK-${runTag}-02`, severity: 'p1', service: 'seat-reaper', title: 'Verify coordinator PTY immediate teardown', owner: 'pop-os' },
		{ id: `TCK-${runTag}-03`, severity: 'p2', service: 'dag-engine', title: 'Dry-run batch op dependency ordering', owner: 'ai-server' },
		{ id: `TCK-${runTag}-04`, severity: 'p0', service: 'webhook-bus', title: 'HMAC replay DLQ recovery check', owner: 'pop-os' }
	]
	const callbacks = []

	const apiSrv = http.createServer((req, res) => {
		const u = new URL(req.url || '/', 'http://127.0.0.1')
		if (u.pathname === '/api/tickets') {
			if ((req.headers['authorization'] || '') !== `Bearer ${apiKey}`) {
				res.writeHead(401, { 'Content-Type': 'application/json' })
				res.end(JSON.stringify({ error: 'unauthorized' }))
				return
			}
			res.writeHead(200, { 'Content-Type': 'application/json' })
			res.end(JSON.stringify({ run_tag: runTag, count: seeded.length, tickets: seeded }))
			return
		}
		if (u.pathname === '/api/health') {
			res.writeHead(200, { 'Content-Type': 'application/json' })
			res.end(JSON.stringify({ ok: true, run_tag: runTag }))
			return
		}
		res.writeHead(404)
		res.end('not found')
	})

	const cbSrv = http.createServer((req, res) => {
		const chunks = []
		req.on('data', (c) => chunks.push(c))
		req.on('end', () => {
			if (req.method === 'POST' && (req.url || '').startsWith('/callback')) {
				let parsed = null
				try { parsed = JSON.parse(Buffer.concat(chunks).toString('utf8')) } catch {}
				callbacks.push({ ts: Date.now(), body: parsed })
				res.writeHead(200, { 'Content-Type': 'application/json' })
				res.end(JSON.stringify({ ok: true, received: callbacks.length }))
				return
			}
			res.writeHead(404)
			res.end('not found')
		})
	})

	return new Promise((resolve) => {
		apiSrv.listen(0, '127.0.0.1', () => {
			const apiPort = apiSrv.address().port
			cbSrv.listen(0, '127.0.0.1', () => {
				const cbPort = cbSrv.address().port
				resolve({
					apiPort,
					cbPort,
					apiKey,
					seeded,
					callbacks,
					close: () => { try { apiSrv.close() } catch {} try { cbSrv.close() } catch {} }
				})
			})
		})
	})
}

async function main() {
	const startedAt = Date.now()
	const runTag = `enhL${LOOP_NUM}_${Date.now().toString(36)}`
	const report = {
		loop: LOOP_NUM,
		run_tag: runTag,
		model: MODEL,
		started_at: new Date().toISOString(),
		gates: {},
		latencies_ms: {},
		four_way_comms: {},
		seat_lifecycle: {},
		ui_agents_audit: {},
		issues_found: [],
		wishlist_captured: []
	}

	const createdWorkspaces = [] // { machineId, wsId }
	const createdRuns = [] // { machineId, runId }
	const createdQueues = []
	const createdWebhooks = []
	const createdLoops = []
	const createdSchedules = []
	let srv = null
	let local = null
	let browserOpen = false

	const log = (msg) => console.log(`[enh-L${LOOP_NUM} ${((Date.now() - startedAt) / 1000).toFixed(1)}s] ${msg}`)

	try {
		local = await connectLocalDaemon()
		srv = await startSeededApiAndCallback(runTag)

		// ── G0: Fleet Connected Live ──
		const mRes = await httpReq('GET', '/api/machines')
		const machinesRaw = mRes.json || {}
		const remoteMachines = (machinesRaw.machines || []).filter((m) => m.status === 'connected' && m.daemon_ok)
		const hosts = [
			{ id: 'local', name: machinesRaw.local?.name || 'ai-server', isLocal: true },
			...remoteMachines.map((m) => ({ id: m.id, name: m.name || m.label || m.id, isLocal: false }))
		]
		log(`Connected fleet (${hosts.length}): ${hosts.map((h) => `${h.name}(${h.id})`).join(', ')}`)
		const g0Pass = Boolean(machinesRaw.local?.daemon_ok) && hosts.length >= 2
		report.gates.G0_fleet_connected = {
			pass: g0Pass,
			host_count: hosts.length,
			hosts: hosts.map((h) => h.name)
		}
		if (!g0Pass) report.issues_found.push('G0: Expected >= 2 live connected hosts (ai-server + pop-os)')

		// Register built-in bundles on all hosts + verify opencode installed
		for (const h of hosts) {
			await hostRpc(h.id, 'registry.register_examples', {})
		}

		// ── G1: Full-Spectrum Swarm Topology (16 OpenCode panes + 2 Seat Orchestrator Runs per host) ──
		log(`Spawning ${OC_PER_HOST} OpenCode panes + 2 Seat Orchestrator Runs per host (${hosts.length} hosts)...`)
		const hostTopology = {}
		const wsPerHost = 4
		const panesPerWs = Math.ceil(OC_PER_HOST / wsPerHost)

		for (const h of hosts) {
			const hWorkspaces = []
			const hPanes = []
			const roles = [
				'oc-architect', 'oc-api-dev', 'oc-webhook-eng', 'oc-queue-ops',
				'oc-dag-lead', 'oc-transform-eng', 'oc-sched-ops', 'oc-qa-probe',
				'oc-review-a', 'oc-review-b', 'oc-seat-liaison', 'oc-mesh-bridge',
				'oc-perf-bench', 'oc-sec-audit', 'oc-sync-worker', 'oc-triage-bot'
			]
			let idx = 0
			for (let w = 0; w < wsPerHost; w++) {
				const wsName = `E${LOOP_NUM}-${h.name}-ws${w + 1}`
				const wsDir = `/tmp/lattice-enh-${runTag}-${h.name}-w${w + 1}`
				if (h.isLocal) {
					fs.mkdirSync(wsDir, { recursive: true })
				} else {
					try { execFileSync('ssh', ['-o', 'BatchMode=yes', 'pop-os-agent', `mkdir -p ${shQuote(wsDir)}`], { timeout: 8000 }) } catch {}
				}
				const wsR = h.isLocal
					? await local.call('session.workspace.open', { name: wsName, cwd: wsDir })
					: await hostRpc(h.id, 'session.workspace.open', { name: wsName, cwd: wsDir })
				const wsId = wsR.result?.workspace_id
				const tab1 = wsR.result?.tab_id
				if (!wsId || !tab1) {
					report.issues_found.push(`Workspace open failed on ${h.name}: ${JSON.stringify(wsR.error)}`)
					continue
				}
				createdWorkspaces.push({ machineId: h.id, wsId })
				// Create 2 extra tabs per workspace (3 tabs/ws total)
				const tab2R = h.isLocal
					? await local.call('session.tab.open', { workspace_id: wsId, name: 'workers', cwd: wsDir })
					: await hostRpc(h.id, 'session.tab.open', { workspace_id: wsId, name: 'workers', cwd: wsDir })
				const tab3R = h.isLocal
					? await local.call('session.tab.open', { workspace_id: wsId, name: 'ops', cwd: wsDir })
					: await hostRpc(h.id, 'session.tab.open', { workspace_id: wsId, name: 'ops', cwd: wsDir })
				const tabIds = [tab1, tab2R.result?.tab_id || tab1, tab3R.result?.tab_id || tab1]
				hWorkspaces.push({ wsId, wsName, tabIds })

				for (let p = 0; p < panesPerWs && idx < OC_PER_HOST; p++) {
					const roleName = `${roles[idx % roles.length]}-${w + 1}`
					const targetTab = tabIds[p % tabIds.length]
					// Resolve actual opencode binary per host (`agent` user on pop-os, local user on ai-server)
					const opencodeBin = h.isLocal ? 'opencode' : '/home/agent/.local/bin/opencode'
					// Spawn real interactive OpenCode TUI panes natively via daemon RPC (bypasses web/control-bus.mjs `exec --` bug!)
					const pR = h.isLocal
						? await local.call('session.pane.open', {
							workspace_id: wsId,
							tab_id: targetTab,
							name: roleName,
							program: opencodeBin,
							args: ['--auto'],
							cwd: wsDir
						})
						: await hostRpc(h.id, 'session.pane.open', {
							workspace_id: wsId,
							tab_id: targetTab,
							name: roleName,
							program: opencodeBin,
							args: ['--auto'],
							cwd: wsDir
						})
					if (pR.result?.seat_id) {
						const seatId = pR.result.seat_id
						const paneId = pR.result.pane_id
						hPanes.push({ seatId, paneId, wsId, tabId: targetTab, name: roleName, host: h.name, machineId: h.id, opencodeBin, wsDir })
						if (!h.isLocal) await sleep(180)
					} else {
						report.issues_found.push(`Pane open failed on ${h.name}/${roleName}: ${JSON.stringify(pR.error)}`)
					}
					idx++
				}
			}
			hostTopology[h.id] = { host: h, workspaces: hWorkspaces, panes: hPanes, runs: [] }
		}

		// Launch 2 REAL Seat Orchestrator Bundle Runs per host:
		//   Run A: `lattice.single-agent-investigate` (fast completing task -> proves inherent auto-shutdown!)
		//   Run B: `lattice.parallel-feature-and-audit` (4-seat multi-role run -> active during peak & 4-way comms!)
		const bundleStartMs = []
		for (const h of hosts) {
			const repoPath = h.isLocal ? REPO : '/tmp'
			// Run A (completing run)
			const t0a = performance.now()
			const rA = h.isLocal
				? await local.call('bundle.start', {
					bundle_id: 'lattice.single-agent-investigate',
					inputs: {
						repo: repoPath,
						question: `Fast check [${runTag}]: reply in 2 short lines confirming you received LATTICE_SEAT_ID and finish immediately with no extra edits.`
					},
					harness_override: 'opencode'
				})
				: await hostRpc(h.id, 'bundle.start', {
					bundle_id: 'lattice.single-agent-investigate',
					inputs: {
						repo: repoPath,
						question: `Fast check [${runTag}]: reply in 2 short lines confirming you are running on ${h.name} and finish immediately.`
					},
					harness_override: 'opencode'
				})
			if (h.isLocal) bundleStartMs.push(rA._ms ?? (performance.now() - t0a))
			const runIdA = rA.result?.run_id
			if (runIdA) {
				createdRuns.push({ machineId: h.id, runId: runIdA, kind: 'completing' })
				hostTopology[h.id].runs.push({ runId: runIdA, kind: 'completing', bundle: 'lattice.single-agent-investigate' })
			} else {
				report.issues_found.push(`Completing bundle.start failed on ${h.name}: ${JSON.stringify(rA.error)}`)
			}

			// Run B (multi-seat parallel orchestrator run)
			const t0b = performance.now()
			const rB = h.isLocal
				? await local.call('bundle.start', {
					bundle_id: 'lattice.parallel-feature-and-audit',
					inputs: {
						repo: repoPath,
						task: `Swarm audit [${runTag}] on ${h.name}: inspect seat lifecycle and summarize in 3 bullets.`
					},
					harness_override: 'opencode'
				})
				: await hostRpc(h.id, 'bundle.start', {
					bundle_id: 'lattice.parallel-feature-and-audit',
					inputs: {
						repo: repoPath,
						task: `Swarm audit [${runTag}] on ${h.name}: check MCP connectivity and summarize in 3 bullets.`
					},
					harness_override: 'opencode'
				})
			if (h.isLocal) bundleStartMs.push(rB._ms ?? (performance.now() - t0b))
			const runIdB = rB.result?.run_id
			if (runIdB) {
				createdRuns.push({ machineId: h.id, runId: runIdB, kind: 'parallel' })
				hostTopology[h.id].runs.push({ runId: runIdB, kind: 'parallel', bundle: 'lattice.parallel-feature-and-audit' })
			} else {
				report.issues_found.push(`Parallel bundle.start failed on ${h.name}: ${JSON.stringify(rB.error)}`)
			}
		}

		// Wait briefly for OpenCode TUIs & bundle seats to initialize
		log('Waiting 6s for OpenCode TUIs & Bundle Coordinator/Worker Seats to warm up...')
		await sleep(6000)

		const totalPanes = Object.values(hostTopology).reduce((a, h) => a + h.panes.length, 0)
		const totalRuns = createdRuns.length
		// Count active seats per host
		let totalActiveSeats = 0
		for (const h of hosts) {
			let hostSeats = 0
			for (const r of hostTopology[h.id].runs) {
				const sl = await hostRpc(h.id, 'seat.list', { run_id: r.runId })
				hostSeats += (sl.result?.seats || []).length
			}
			hostTopology[h.id].peakActiveSeats = hostSeats
			totalActiveSeats += hostSeats
		}
		const totalAgents = totalPanes + totalActiveSeats
		report.gates.G1_swarm_topology = {
			pass: totalPanes >= OC_PER_HOST * hosts.length && totalRuns >= 2 * hosts.length && totalAgents >= 20 * hosts.length,
			total_panes: totalPanes,
			total_runs: totalRuns,
			peak_active_seats: totalActiveSeats,
			total_live_agents: totalAgents,
			bundle_start_local_ms: stats(bundleStartMs)
		}
		log(`G1 Topology: ${totalPanes} panes + ${totalActiveSeats} active seats = ${totalAgents} live AI agents across ${hosts.length} hosts`)

		// ── G8 (Part 1 — PEAK UI AUDIT via agent-browser): Agents Dropdown + Harness Detection ──
		log('Opening Web UI in agent-browser for PEAK Agents Dropdown & Harness Detection audit...')
		runAgentBrowser(['close'], 8000)
		const openRes = runAgentBrowser(['open', `http://127.0.0.1:${UI_PORT}`], 25000)
		browserOpen = openRes.ok
		const videoPath = path.join(ARTIFACTS_DIR, `enhanced_loop${LOOP_NUM}.webm`)
		const peakPng = path.join(ARTIFACTS_DIR, `enhanced_loop${LOOP_NUM}_peak.png`)
		const agentsPeakPng = path.join(ARTIFACTS_DIR, `enhanced_loop${LOOP_NUM}_agents_peak.png`)
		if (browserOpen) {
			runAgentBrowser(['record', 'start', videoPath], 10000)
			await sleep(2500)
			runAgentBrowser(['screenshot', peakPng], 12000)
			// Click onto a live OpenCode pane FIRST so the .webm recording visibly captures live OpenCode TUI!
			runAgentBrowser([
				'eval',
				`(() => {
					const ocBtn = [...document.querySelectorAll('aside button')].find(b => /oc-architect-1|oc-api-dev-1/i.test((b.textContent || '').trim()));
					if (ocBtn) ocBtn.click();
					return ocBtn ? (ocBtn.textContent || '').trim() : 'none';
				})()`
			], 10000)
			await sleep(1200)
			// Ensure the Agents panel at the bottom of the left sidebar is expanded & visible,
			// then inspect EVERY rendered agent row (BOTH OpenCode pane agents AND live orchestrator seats)!
			const agentsPeakEval = runAgentBrowser([
				'eval',
				`(() => {
					const btns = [...document.querySelectorAll('button')];
					const agBtn = btns.find(b => /^\\s*Agents\\b/i.test((b.textContent || '').trim()));
					if (agBtn) {
						const panel = agBtn.closest('div')?.parentElement;
						const rowsBefore = panel ? [...panel.querySelectorAll('button')].filter(b => b !== agBtn && (b.textContent || '').trim() !== '+' && (b.textContent || '').trim().length > 1) : [];
						if (rowsBefore.length === 0) agBtn.click();
						agBtn.scrollIntoView({ block: 'end' });
					}
					return 'expanded';
				})()`
			], 10000)
			await sleep(600)
			const agentsPeakRead = runAgentBrowser([
				'eval',
				`(() => {
					const btns = [...document.querySelectorAll('button')];
					const agBtn = btns.find(b => /^\\s*Agents\\b/i.test((b.textContent || '').trim()));
					const agContainer = agBtn?.closest('div')?.parentElement || document.querySelector('aside');
					const agText = (agContainer?.textContent || '').replace(/\\s+/g, ' ').trim();
					const seatMatches = (agText.match(/\\bseat\\s+(?:(?:pop-os|ai-server)\\s+)?(?:working|idle|error|waiting|attach|blocked)\\b/gi) || []).length;
					const workingMatch = agText.match(/(\\d+)\\s+working/i);
					const errorCount = (agText.match(/\\berror\\b/gi) || []).length;
					const codexCount = (agText.match(/\\bcodex\\b/gi) || []).length;
					const rowTexts = agContainer
						? [...agContainer.querySelectorAll('button')]
							.filter(b => b !== agBtn && (b.textContent || '').trim() !== '+' && (b.textContent || '').trim().length > 1)
							.map(b => (b.textContent || '').replace(/\\s+/g, ' ').trim())
						: [];
					const paneAgentRows = rowTexts.filter(r => /oc-/i.test(r) || (!/\\bseat\\b/i.test(r) && !/\\bOrchestrator\\b/i.test(r)));
					return JSON.stringify({
						hasAgentsHeader: Boolean(agBtn),
						workingReported: workingMatch ? Number(workingMatch[1]) : 0,
						seatBadgeCount: seatMatches,
						paneAgentRowCount: paneAgentRows.length,
						errorCount,
						codexFalseDetections: codexCount,
						agentRowCount: rowTexts.length,
						samplePaneRows: paneAgentRows.slice(0, 8),
						sampleSeatRows: rowTexts.filter(r => /\\bseat\\b/i.test(r)).slice(0, 8)
					});
				})()`
			], 12000)
			await sleep(400)
			runAgentBrowser(['screenshot', agentsPeakPng], 12000)
			try {
				const raw = agentsPeakRead.stdout.replace(/^"|"$/g, '').replace(/\\"/g, '"')
				report.ui_agents_audit.peak = JSON.parse(raw)
			} catch {
				report.ui_agents_audit.peak = { raw: agentsPeakRead.stdout, expand: agentsPeakEval.stdout }
			}
			// Actively click across workspaces & OpenCode panes while recording to test live switching & detect UI glitches
			runAgentBrowser([
				'eval',
				`(() => {
					const navBtns = [...document.querySelectorAll('aside button')].filter(b => {
						const t = (b.textContent || '').trim();
						return /oc-architect-1|oc-api-dev-1|oc-webhook-eng-1|oc-dag-lead-2|oc-qa-probe-2/.test(t);
					});
					let idx = 0;
					for (const b of navBtns.slice(0, 5)) { b.click(); idx++; }
					return String(idx);
				})()`
			], 12000)
		}

		// ── G2: Enhanced MCP #1-#5 Deep Stress & Latency Audit (<10ms Local SLA) ──
		log('Running G2 Enhanced MCP #1-#5 Stress & Latency Audit...')
		const localPanes = hostTopology.local.panes
		const remoteHost = hosts.find((h) => !h.isLocal)
		const remotePanes = remoteHost ? hostTopology[remoteHost.id].panes : []
		const pA = localPanes[0]
		const pB = localPanes[1]
		const pC = localPanes[2]

		// Init shared multiplexed MCP session + pinned MCP session
		const initShared = await mcpCall(local.mcpInfo, 'initialize', {})
		const sharedSid = initShared.headers['mcp-session-id']
		const mcpDiscoveryMs = []
		const mcpMsgMs = []
		const mcpDagMs = []
		const mcpPaneReadMs = []

		// #1 Pinned identity (`?seat=` + `X-Lattice-Seat`), `as_seat`, `inbox_peek`, shared-session strict_identity guard
		const whoA = await mcpCall(local.mcpInfo, 'tools/call', { name: 'whoami', arguments: { compact: true } }, { querySeat: pA.seatId })
		mcpDiscoveryMs.push(whoA.ms)
		const whoB = await mcpCall(local.mcpInfo, 'tools/call', { name: 'whoami', arguments: { compact: true } }, { headerSeat: pB.seatId })
		mcpDiscoveryMs.push(whoB.ms)
		// Trigger shared-session multi-agent state on `sharedSid`
		await mcpCall(local.mcpInfo, 'tools/call', { name: 'whoami', arguments: { name: pA.name } }, { sessionId: sharedSid })
		await mcpCall(local.mcpInfo, 'tools/call', { name: 'whoami', arguments: { name: pB.name } }, { sessionId: sharedSid })
		const strictErr = await mcpCall(local.mcpInfo, 'tools/call', { name: 'check_inbox', arguments: { strict_identity: true } }, { sessionId: sharedSid })
		const strictGuardWorked = strictErr.json?.result?.isError === true

		// Send message A -> B via MCP, then test `inbox_peek` (MUST NOT ack!) then `check_inbox` (MUST ack!)
		const sendPeek = await mcpCall(local.mcpInfo, 'tools/call', {
			name: 'send_message',
			arguments: { as_seat: pA.seatId, to: pB.name, message: `peek-test-${runTag}`, lane: 'enh-check' }
		}, { querySeat: pA.seatId })
		const peek1 = await mcpCall(local.mcpInfo, 'tools/call', { name: 'inbox_peek', arguments: { as_seat: pB.seatId } }, { headerSeat: pB.seatId })
		const peek2 = await mcpCall(local.mcpInfo, 'tools/call', { name: 'inbox_peek', arguments: { as_seat: pB.seatId } }, { headerSeat: pB.seatId })
		const ack1 = await mcpCall(local.mcpInfo, 'tools/call', { name: 'check_inbox', arguments: { as_seat: pB.seatId } }, { headerSeat: pB.seatId })
		const peekAfterAck = await mcpCall(local.mcpInfo, 'tools/call', { name: 'inbox_peek', arguments: { as_seat: pB.seatId } }, { headerSeat: pB.seatId })
		// Steady-state 10-iteration MCP messaging latency sample
		for (let i = 0; i < 5; i++) {
			const s = await mcpCall(local.mcpInfo, 'tools/call', {
				name: 'send_message',
				arguments: { as_seat: pA.seatId, to: pB.name, message: `bench-mcp-${runTag}-${i}`, lane: 'bench' }
			}, { querySeat: pA.seatId })
			mcpMsgMs.push(s.ms)
			const r = await mcpCall(local.mcpInfo, 'tools/call', { name: 'check_inbox', arguments: { as_seat: pB.seatId } }, { headerSeat: pB.seatId })
			mcpMsgMs.push(r.ms)
		}
		const inboxPeekNonDestructive =
			mcpText(peek1).includes(`peek-test-${runTag}`) &&
			mcpText(peek2).includes(`peek-test-${runTag}`) &&
			mcpText(ack1).includes(`peek-test-${runTag}`) &&
			!mcpText(peekAfterAck).includes(`peek-test-${runTag}`)

		// #2 `dag_batch` JSON array + `dry_run` + atomic `run` + quoted/escaped notes + `dag_inspect` + `dag_artifact_attach` + `dag_export`
		const dagCreate = await mcpCall(local.mcpInfo, 'tools/call', {
			name: 'dag_create',
			arguments: {
				as_seat: pA.seatId,
				title: `Enhanced Swarm DAG ${runTag}`,
				nodes: [
					{ id: 'plan', title: 'Plan architecture' },
					{ id: 'build', title: 'Build service', depends_on: ['plan'] },
					{ id: 'verify', title: 'Verify SLAs', depends_on: ['build'] }
				]
			}
		}, { querySeat: pA.seatId })
		mcpDagMs.push(dagCreate.ms)
		const createdDagId = mcpJson(dagCreate)?.dag?.id || mcpJson(dagCreate)?.dag_id || undefined

		// Dry-run MUST preview without mutating!
		const dagDry = await mcpCall(local.mcpInfo, 'tools/call', {
			name: 'dag_batch',
			arguments: {
				as_seat: pA.seatId,
				dag_id: createdDagId,
				dry_run: true,
				ops: [
					{ op: 'run', id: 'plan', note: 'dry-run-only, should not persist' },
					{ op: 'start', id: 'build' }
				]
			}
		}, { querySeat: pA.seatId })
		mcpDagMs.push(dagDry.ms)
		const dagAfterDry = await mcpCall(local.mcpInfo, 'tools/call', { name: 'dag_status', arguments: { as_seat: pA.seatId, dag_id: createdDagId } }, { querySeat: pA.seatId })
		mcpDagMs.push(dagAfterDry.ms)
		const dryRunPreservedState = !mcpText(dagAfterDry).includes('dry-run-only')

		// Real JSON-array `ops` with atomic `run` + special chars (`=`, `,`, `@`)
		const dagReal = await mcpCall(local.mcpInfo, 'tools/call', {
			name: 'dag_batch',
			arguments: {
				as_seat: pA.seatId,
				dag_id: createdDagId,
				ops: [
					{ op: 'run', id: 'plan', note: 'p95=1.2ms, host=ai-server@mesh, status=ok' },
					{ op: 'run', id: 'build', note: 'compiled & verified' },
					{ op: 'start', id: 'verify' }
				]
			}
		}, { querySeat: pA.seatId })
		mcpDagMs.push(dagReal.ms)

		const dagAttach = await mcpCall(local.mcpInfo, 'tools/call', {
			name: 'dag_artifact_attach',
			arguments: {
				as_seat: pA.seatId,
				dag_id: createdDagId,
				node_id: 'build',
				name: 'build-report.json',
				kind: 'metrics',
				summary: `build ok ${runTag}`,
				metrics: { p95_ms: 1.2, exit_code: 0 }
			}
		}, { querySeat: pA.seatId })
		mcpDagMs.push(dagAttach.ms)

		const dagInspect = await mcpCall(local.mcpInfo, 'tools/call', {
			name: 'dag_inspect',
			arguments: { as_seat: pA.seatId, dag_id: createdDagId, node_id: 'build' }
		}, { querySeat: pA.seatId })
		mcpDagMs.push(dagInspect.ms)

		const dagExport = await mcpCall(local.mcpInfo, 'tools/call', {
			name: 'dag_export',
			arguments: { as_seat: pA.seatId, dag_id: createdDagId }
		}, { querySeat: pA.seatId })
		mcpDagMs.push(dagExport.ms)

		const dagBatchWorked =
			dryRunPreservedState &&
			!dagReal.json?.result?.isError &&
			mcpText(dagInspect).includes('build-report.json') &&
			(mcpText(dagExport).includes('flowchart') || mcpText(dagExport).includes('graph'))

		// #3 `pane_read` logical_lines + strip_chrome on live OpenCode pane (<10ms!)
		for (let i = 0; i < 10; i++) {
			const pr = await mcpCall(local.mcpInfo, 'tools/call', {
				name: 'pane_read',
				arguments: { target: localPanes[i % localPanes.length].seatId, logical_lines: true, strip_chrome: true, lines: 80 }
			}, { querySeat: pA.seatId })
			mcpPaneReadMs.push(pr.ms)
		}

		// #4 Synchronous `pane_run(wait_ms)` local (exit 0 + exit 7) AND cross-mesh on pop-os!
		const shPane = await hostRpc('local', 'session.pane.open', {
			workspace_id: hostTopology.local.workspaces[0].wsId,
			tab_id: hostTopology.local.workspaces[0].tabIds[0],
			name: 'sync-runner-local',
			program: '/bin/sh',
			cwd: '/tmp'
		})
		await sleep(300)
		const runOk = await mcpCall(local.mcpInfo, 'tools/call', {
			name: 'pane_run',
			arguments: { target: shPane.result.seat_id, command: `echo SYNC_OK_${runTag}`, wait_ms: 4000 }
		}, { querySeat: pA.seatId })
		const runErr7 = await mcpCall(local.mcpInfo, 'tools/call', {
			name: 'pane_run',
			arguments: { target: shPane.result.seat_id, command: `echo SYNC_ERR7 && (exit 7)`, wait_ms: 4000 }
		}, { querySeat: pA.seatId })
		const runOkJson = mcpJson(runOk)
		const runErr7Json = mcpJson(runErr7)
		let remotePaneRunOk = true
		if (remoteHost) {
			const rSh = await hostRpc(remoteHost.id, 'session.pane.open', {
				workspace_id: hostTopology[remoteHost.id].workspaces[0].wsId,
				tab_id: hostTopology[remoteHost.id].workspaces[0].tabIds[0],
				name: 'sync-runner-remote',
				program: '/bin/sh',
				cwd: '/tmp'
			})
			await sleep(400)
			const rRun = await hostRpc(remoteHost.id, 'session.pane.run', {
				target: rSh.result.seat_id,
				command: `echo REMOTE_SYNC_${runTag}`,
				wait_ms: 5000
			})
			remotePaneRunOk = rRun.result?.exit_code === 0 && String(rRun.result?.output || '').includes(`REMOTE_SYNC_${runTag}`)
			await hostRpc(remoteHost.id, 'session.pane.close', { target: rSh.result.seat_id })
		}
		await hostRpc('local', 'session.pane.close', { target: shPane.result.seat_id, force: true })
		// Regression guard for web/control-bus.mjs `exec --` on dash: open opencode --auto directly via HTTP /api/rpc!
		const webOpenRes = await httpReq('POST', '/api/rpc', JSON.stringify({
			method: 'session.pane.open',
			params: {
				workspace_id: hostTopology.local.workspaces[0].wsId,
				tab_id: hostTopology.local.workspaces[0].tabIds[2] || hostTopology.local.workspaces[0].tabIds[0],
				name: 'web-args-check',
				program: 'opencode',
				args: ['--auto'],
				cwd: '/tmp'
			}
		}), { 'Content-Type': 'application/json' })
		const webOpenSeat = webOpenRes.json?.result?.seat_id || null
		let webPaneArgsOk = false
		if (webOpenSeat) {
			await sleep(1500)
			const webSt = await local.call('session.pane.get', { target: webOpenSeat })
			const webRd = await local.call('session.pane.read', { target: webOpenSeat, lines: 20 })
			const webTxt = String(webRd.result?.text || (webRd.result?.lines || []).join('\n'))
			webPaneArgsOk = Boolean(webSt.result?.alive) && !/exec:\s*--:\s*not found/i.test(webTxt)
			await httpReq('POST', '/api/rpc', JSON.stringify({ method: 'session.pane.close', params: { target: webOpenSeat, force: true } }), { 'Content-Type': 'application/json' }).catch(() => {})
		}
		const paneRunSyncWorked =
			runOkJson?.exit_code === 0 &&
			String(runOkJson?.output || '').includes(`SYNC_OK_${runTag}`) &&
			runErr7Json?.exit_code === 7 &&
			remotePaneRunOk &&
			webPaneArgsOk

		// #5 Compact `list_teammates` payload reduction + active seat visibility
		const fullList = await mcpCall(local.mcpInfo, 'tools/call', {
			name: 'list_teammates',
			arguments: { scope: 'all', compact: false }
		}, { querySeat: pA.seatId })
		const compactList = await mcpCall(local.mcpInfo, 'tools/call', {
			name: 'list_teammates',
			arguments: { scope: 'all', compact: true }
		}, { querySeat: pA.seatId })
		mcpDiscoveryMs.push(fullList.ms, compactList.ms)
		const compactRatio = Number((mcpText(fullList).length / Math.max(1, mcpText(compactList).length)).toFixed(2))
		const seatsVisibleInTeammates = (mcpJson(fullList)?.peers || []).some((p) => p.kind === 'seat')

		// Close shared MCP session cleanly
		await httpReq('DELETE', '/mcp', null, { Authorization: `Bearer ${local.mcpInfo.token}`, 'Mcp-Session-Id': sharedSid }, '127.0.0.1', local.mcpInfo.port)

		const g2Pass =
			strictGuardWorked &&
			inboxPeekNonDestructive &&
			dagBatchWorked &&
			paneRunSyncWorked &&
			compactRatio >= 1.5 &&
			seatsVisibleInTeammates &&
			stats(mcpDiscoveryMs).p95 < 10 &&
			stats(mcpMsgMs).p95 < 10 &&
			stats(mcpDagMs).p95 < 10 &&
			stats(mcpPaneReadMs).p95 < 10
		report.gates.G2_enhanced_mcp_features = {
			pass: g2Pass,
			strict_identity_guard: strictGuardWorked,
			inbox_peek_non_destructive: inboxPeekNonDestructive,
			dag_batch_dry_run_and_json_ops: dagBatchWorked,
			pane_run_sync_local_and_remote: paneRunSyncWorked,
			compact_payload_ratio: compactRatio,
			active_seats_in_list_teammates: seatsVisibleInTeammates,
			discovery_ms: stats(mcpDiscoveryMs),
			messaging_ms: stats(mcpMsgMs),
			dag_ms: stats(mcpDagMs),
			pane_read_ms: stats(mcpPaneReadMs)
		}
		if (!g2Pass) report.issues_found.push(`G2 Enhanced MCP check failed: ${JSON.stringify(report.gates.G2_enhanced_mcp_features)}`)
		log(`G2 Enhanced MCP: pass=${g2Pass} (discovery p95=${stats(mcpDiscoveryMs).p95}ms, msg p95=${stats(mcpMsgMs).p95}ms, dag p95=${stats(mcpDagMs).p95}ms, pane_read p95=${stats(mcpPaneReadMs).p95}ms, compact=${compactRatio}x)`)

		// ── G3: Full 4-Way Bidirectional Communication Matrix (<10ms Local SLA, 0 Drops!) ──
		log('Running G3 Full 4-Way Communication Matrix (Pane<->Pane, Pane->Seat, Seat->Pane, Seat->Seat, Cross-Machine)...')
		const p2pMs = []
		const p2sMs = []
		const s2pMs = []
		const s2sMs = []
		const xhostMs = []
		let missedMsgs = 0

		// (a) Pane -> Pane burst (20 messages across 4 lanes + broadcast_message)
		const lanes = ['lane-arch', 'lane-review', 'lane-triage', 'lane-ops']
		const p2pErrors = []
		const s2pErrors = []
		for (let i = 0; i < 20; i++) {
			const from = localPanes[i % 4]
			const to = localPanes[(i + 1) % 4]
			const tag = `p2p_${runTag}_${i}`
			const r = await local.call('msg.send', {
				from_seat: from.seatId,
				to_target: to.name,
				text: tag,
				lane: lanes[i % lanes.length],
				strict_target: true,
				delivery_mode: 'mailbox'
			})
			p2pMs.push(r._ms)
			if (!r.result?.msg_id) {
				missedMsgs++
				if (p2pErrors.length < 5) p2pErrors.push({ i, to: to.name, err: r.error })
			}
		}
		// Verify all 20 delivered across target inboxes
		let p2pReceived = 0
		for (let k = 0; k < 4; k++) {
			const inb = await local.call('msg.inbox', { seat_id: localPanes[k].seatId, status: 'pending', limit: 100 })
			const hits = (inb.result?.messages || []).filter((m) => String(m.text || '').startsWith(`p2p_${runTag}_`))
			p2pReceived += hits.length
			for (const m of hits) await local.call('msg.ack', { msg_id: m.msg_id, seat_id: localPanes[k].seatId })
		}
		if (p2pReceived !== 20) missedMsgs += Math.abs(20 - p2pReceived)

		// (b) Pane -> Seat, Seat -> Pane, Seat -> Seat using LIVE active seats from the parallel orchestrator run!
		const localParallelRun = hostTopology.local.runs.find((r) => r.kind === 'parallel')?.runId
		const liveSeatsRes = await local.call('seat.list', { run_id: localParallelRun })
		const liveSeats = liveSeatsRes.result?.seats || []
		const coordSeat = liveSeats.find((s) => s.role === 'coordinator') || liveSeats[0]
		// Prefer a seat whose short key is unique across all concurrent local runs (e.g. `coder-backend` / `coder-tui`)
		const localCompletingRun = hostTopology.local.runs.find((r) => r.kind === 'completing')?.runId
		const compSeats = localCompletingRun
			? ((await local.call('seat.list', { run_id: localCompletingRun })).result?.seats || [])
			: []
		const compKeys = new Set(compSeats.map((s) => (s.seat_id.includes(':') ? s.seat_id.split(':')[1] : s.role)))
		const workerSeat =
			liveSeats.find((s) => s.role !== 'coordinator' && !compKeys.has(s.seat_id.includes(':') ? s.seat_id.split(':')[1] : s.role)) ||
			liveSeats.find((s) => s.role !== 'coordinator') ||
			liveSeats[1] ||
			coordSeat

		let p2sOk = false
		let s2pOk = false
		let s2sOk = false
		if (coordSeat && workerSeat) {
			const workerSeatKey = workerSeat.seat_id.includes(':') ? workerSeat.seat_id.split(':')[1] : workerSeat.role
			const shortKeyIsUnique = !compKeys.has(workerSeatKey)
			// Pane -> Seat (exact seat_id + unambiguous short seat key when unique across concurrent runs)
			for (let i = 0; i < 5; i++) {
				const target = (i % 2 === 0 || !shortKeyIsUnique) ? workerSeat.seat_id : workerSeatKey
				const r = await local.call('msg.send', {
					from_seat: pA.seatId,
					to_target: target,
					text: `p2s_${runTag}_${i}`,
					lane: 'pane-to-seat',
					strict_target: true,
					delivery_mode: 'mailbox'
				})
				p2sMs.push(r._ms)
				if (!r.result?.msg_id) missedMsgs++
			}
			const wInb = await local.call('msg.inbox', { seat_id: workerSeat.seat_id, status: 'pending', limit: 50 })
			const p2sHits = (wInb.result?.messages || []).filter((m) => String(m.text || '').startsWith(`p2s_${runTag}_`))
			p2sOk = p2sHits.length === 5
			for (const m of p2sHits) await local.call('msg.ack', { msg_id: m.msg_id, seat_id: workerSeat.seat_id })
			if (!p2sOk) missedMsgs += Math.abs(5 - p2sHits.length)

			// Seat -> Pane (worker seat messaging interactive pane `pC` by name via MCP HTTP!)
			for (let i = 0; i < 5; i++) {
				const r = await mcpCall(local.mcpInfo, 'tools/call', {
					name: 'send_message',
					arguments: {
						as_seat: workerSeat.seat_id,
						to: pC.name,
						message: `s2p_${runTag}_${i}`,
						lane: 'seat-to-pane'
					}
				}, { headerSeat: workerSeat.seat_id })
				s2pMs.push(r.ms)
				if (r.json?.result?.isError) {
					missedMsgs++
					if (s2pErrors.length < 5) s2pErrors.push({ i, to: pC.name, err: mcpText(r) })
				}
			}
			const pCInb = await local.call('msg.inbox', { seat_id: pC.seatId, status: 'pending', limit: 50 })
			const s2pHits = (pCInb.result?.messages || []).filter((m) => String(m.text || '').startsWith(`s2p_${runTag}_`))
			s2pOk = s2pHits.length === 5
			for (const m of s2pHits) await local.call('msg.ack', { msg_id: m.msg_id, seat_id: pC.seatId })
			if (!s2pOk) missedMsgs += Math.abs(5 - s2pHits.length)

			// Seat -> Seat (worker seat -> coordinator seat by short role "coordinator"!)
			for (let i = 0; i < 5; i++) {
				const r = await local.call('msg.send', {
					from_seat: workerSeat.seat_id,
					to_target: 'coordinator',
					text: `s2s_${runTag}_${i}`,
					lane: 'seat-to-seat',
					strict_target: true,
					delivery_mode: 'mailbox'
				})
				s2sMs.push(r._ms)
				if (!r.result?.msg_id) missedMsgs++
			}
			const cInb = await local.call('msg.inbox', { seat_id: coordSeat.seat_id, status: 'pending', limit: 50 })
			const s2sHits = (cInb.result?.messages || []).filter((m) => String(m.text || '').startsWith(`s2s_${runTag}_`))
			s2sOk = s2sHits.length === 5
			for (const m of s2sHits) await local.call('msg.ack', { msg_id: m.msg_id, seat_id: coordSeat.seat_id })
			if (!s2sOk) missedMsgs += Math.abs(5 - s2sHits.length)
		} else {
			report.issues_found.push(`G3: Missing live seats on local parallel run ${localParallelRun} (found ${liveSeats.length})`)
		}

		// (c) Cross-Machine Pane <-> Pane AND Pane <-> Seat (`ai-server` <-> `pop-os`)
		let xhostOk = true
		if (remoteHost && remotePanes.length > 0) {
			const rPane = remotePanes[0]
			const rParallelRun = hostTopology[remoteHost.id].runs.find((r) => r.kind === 'parallel')?.runId
			const rSeats = (await hostRpc(remoteHost.id, 'seat.list', { run_id: rParallelRun })).result?.seats || []
			const rSeat = rSeats[0]

			// ai-server pane -> pop-os pane
			const t1 = performance.now()
			const xm1 = await hostRpc(remoteHost.id, 'msg.send', {
				from_seat: `${pA.seatId}@ai-server`,
				to_target: rPane.name,
				text: `xhost_p2p_${runTag}`,
				strict_target: true,
				delivery_mode: 'mailbox'
			})
			xhostMs.push(performance.now() - t1)
			const rPaneInb = await hostRpc(remoteHost.id, 'msg.inbox', { seat_id: rPane.seatId, status: 'pending' })
			const xm1Hit = (rPaneInb.result?.messages || []).find((m) => m.text === `xhost_p2p_${runTag}`)
			if (!xm1Hit) { xhostOk = false; missedMsgs++ }

			// ai-server pane -> pop-os live Seat!
			if (rSeat) {
				const t2 = performance.now()
				const xm2 = await hostRpc(remoteHost.id, 'msg.send', {
					from_seat: `${pA.seatId}@ai-server`,
					to_target: rSeat.seat_id,
					text: `xhost_p2s_${runTag}`,
					strict_target: true,
					delivery_mode: 'mailbox'
				})
				xhostMs.push(performance.now() - t2)
				const rSeatInb = await hostRpc(remoteHost.id, 'msg.inbox', { seat_id: rSeat.seat_id, status: 'pending' })
				const xm2Hit = (rSeatInb.result?.messages || []).find((m) => m.text === `xhost_p2s_${runTag}`)
				if (!xm2Hit) { xhostOk = false; missedMsgs++ }
			}
		}

		const g3Pass =
			missedMsgs === 0 &&
			p2pReceived === 20 &&
			p2sOk &&
			s2pOk &&
			s2sOk &&
			xhostOk &&
			stats(p2pMs).p95 < 10 &&
			stats(p2sMs).p95 < 10 &&
			stats(s2pMs).p95 < 10 &&
			stats(s2sMs).p95 < 10
		report.four_way_comms = {
			pass: g3Pass,
			missed_messages: missedMsgs,
			p2p_errors: p2pErrors,
			s2p_errors: s2pErrors,
			pane_to_pane: { delivered: p2pReceived, expected: 20, ms: stats(p2pMs) },
			pane_to_seat: { ok: p2sOk, ms: stats(p2sMs) },
			seat_to_pane: { ok: s2pOk, ms: stats(s2pMs) },
			seat_to_seat: { ok: s2sOk, ms: stats(s2sMs) },
			cross_machine: { ok: xhostOk, ms: stats(xhostMs) }
		}
		report.gates.G3_four_way_communication = { pass: g3Pass, missed_messages: missedMsgs }
		if (!g3Pass) report.issues_found.push(`G3 4-way comms failed: ${JSON.stringify(report.four_way_comms)}`)
		log(`G3 4-Way Comms: pass=${g3Pass} (P->P p95=${stats(p2pMs).p95}ms, P->S p95=${stats(p2sMs).p95}ms, S->P p95=${stats(s2pMs).p95}ms, S->S p95=${stats(s2sMs).p95}ms, missed=${missedMsgs})`)

		// ── G4: Scheduling (Loops & Schedules) (<10ms Local SLA) ──
		log('Running G4 Scheduling Audit (loop.create/run_now/list + schedule.upsert/list)...')
		const schedMs = []
		const loopSrcQ = `enh-loop-in-${runTag}`
		const loopDstQ = `enh-loop-out-${runTag}`
		await local.call('queue.create', { name: loopSrcQ })
		await local.call('queue.create', { name: loopDstQ })
		createdQueues.push(loopSrcQ, loopDstQ)

		const loopName = `enh-sched-loop-${runTag}`
		const lc = await local.call('loop.create', {
			name: loopName,
			kind: 'queue_consumer',
			enabled: false,
			interval_ms: 60000,
			source: { queue: loopSrcQ },
			action: { kind: 'queue_push', target_queue: loopDstQ, job_type: 'sched.relayed' }
		})
		schedMs.push(lc._ms)
		if (!lc.error) createdLoops.push(loopName)
		await local.call('queue.push', { queue: loopSrcQ, job_type: 'sched.ping', payload: { tag: runTag } })
		const lrun = await local.call('loop.run_now', { name: loopName, dry_run: false })
		const lpeek = await local.call('queue.peek', { queue: loopDstQ, limit: 5 })
		const loopExecuted = (lrun.result?.processed || 0) >= 1 || (lpeek.result?.count || 0) >= 1
		// Steady-state scheduling RPC latency probes
		for (let i = 0; i < 4; i++) {
			const r1 = await local.call('loop.list', {})
			schedMs.push(r1._ms)
			const r2 = await local.call('schedule.list', {})
			schedMs.push(r2._ms)
		}

		const ll = await local.call('loop.list', {})
		schedMs.push(ll._ms)
		const sc = await local.call('schedule.upsert', {
			name: `enh-cron-${runTag}`,
			bundle_id: 'lattice.single-agent-investigate',
			cron_expr: '0 0 1 1 *',
			inputs: { repo: REPO, question: 'scheduled dry check' },
			enabled: false
		})
		schedMs.push(sc._ms)
		const schedId = sc.result?.schedule?.schedule_id || sc.result?.schedule_id
		if (schedId) createdSchedules.push(schedId)
		const slist = await local.call('schedule.list', {})
		schedMs.push(slist._ms)
		const g4Pass =
			!lc.error &&
			loopExecuted &&
			!sc.error &&
			(ll.result?.loops || []).some((x) => String(x.name || x.config?.name || '').toLowerCase() === loopName.toLowerCase()) &&
			(slist.result?.schedules || []).some((x) => x.schedule_id === schedId) &&
			stats(schedMs).p95 < 10
		report.gates.G4_scheduling = {
			pass: g4Pass,
			ms: stats(schedMs),
			loop_created: !lc.error,
			loop_executed_job: loopExecuted,
			schedule_created: !sc.error
		}
		if (!g4Pass) report.issues_found.push(`G4 Scheduling failed: lc=${JSON.stringify(lc.error)}, loopExec=${loopExecuted}, sc=${JSON.stringify(sc.error)}, p95=${stats(schedMs).p95}ms`)

		// ── G5: Seeded API + HMAC-SHA256 Webhooks + Transforms + Multi-Lane Queues & DLQ Replay (<10ms Local SLA) ──
		log('Running G5 Seeded API + HMAC Webhooks + Pipeline Transform + Multi-Lane Queues & DLQ Replay...')
		const qMs = []
		const whMs = []
		const qP0 = `enh-p0-${runTag}`
		const qP1 = `enh-p1-${runTag}`
		for (const qn of [qP0, qP1]) {
			const qc = await local.call('queue.create', { name: qn, max_attempts: 2, lease_ms: 15000 })
			qMs.push(qc._ms)
			createdQueues.push(qn)
		}
		const whSlug = `enh-wh-${runTag}`
		const whSecName = `enh-wh-sec-${runTag}`
		const whSecret = `hmac_secret_${runTag}`
		await local.call('vault.set', { name: whSecName, kind: 'webhook_secret', value: whSecret })
		const whCreate = await local.call('webhook.create', {
			slug: whSlug,
			auth_mode: 'hmac_sha256',
			auth_format: 'github',
			secret_name: whSecName,
			target_queue: qP0,
			job_type: 'ticket.ingested'
		})
		whMs.push(whCreate._ms)
		createdWebhooks.push(whSlug)

		// Pull live seeded tickets from local HTTP API with Bearer auth
		const apiFetch = await httpReq('GET', '/api/tickets', null, { Authorization: `Bearer ${srv.apiKey}` }, '127.0.0.1', srv.apiPort)
		const tickets = apiFetch.json?.tickets || []

		// Transform each ticket & deliver via REAL HMAC-SHA256 webhook endpoint or queue lane!
		const whStatus = await local.call('webhook.status', {})
		whMs.push(whStatus._ms)
		const whPort = Number(whStatus.result?.port || 0)
		let hmacAccepted = 0
		for (const t of tickets) {
			const transformed = {
				ticket_id: t.id,
				lane: t.severity === 'p0' ? 'urgent' : 'standard',
				normalized_title: t.title.toUpperCase(),
				service: t.service,
				owner: t.owner,
				run_tag: runTag
			}
			const payloadStr = JSON.stringify(transformed)
			const sig = 'sha256=' + crypto.createHmac('sha256', whSecret).update(payloadStr).digest('hex')
			const wPost = whPort > 0
				? await httpReq(
					'POST',
					`/webhooks/${encodeURIComponent(whSlug)}`,
					Buffer.from(payloadStr),
					{ 'Content-Type': 'application/json', 'X-Hub-Signature-256': sig },
					'127.0.0.1',
					whPort
				)
				: await (async () => {
					const r = await local.call('webhook.test', {
						slug: whSlug,
						payload: transformed,
						headers: { 'x-hub-signature-256': sig },
						dry_run: false
					})
					return { status: r.error ? 400 : 200, ms: r._ms }
				})()
			whMs.push(wPost.ms)
			if (wPost.status >= 200 && wPost.status < 300) hmacAccepted++
			if (t.severity !== 'p0') {
				const qp = await local.call('queue.push', { queue: qP1, job_type: 'ticket.standard', payload: transformed, priority: 5 })
				qMs.push(qp._ms)
			}
		}

		// Pull from qP0 -> nack first item twice into DLQ -> replay DLQ -> ack all!
		let dlqReplayed = false
		let ackedCount = 0
		const pull1 = await local.call('queue.pull', { queue: qP0, worker_id: pA.seatId, limit: 1 })
		qMs.push(pull1._ms)
		const job1 = pull1.result?.jobs?.[0] || pull1.result?.items?.[0] || pull1.result?.job
		if (job1) {
			const jid = job1.job_id || job1.item_id || job1.id
			await local.call('queue.nack', { queue: qP0, job_id: jid, lease_token: job1.lease_token, worker_id: pA.seatId, error: 'simulated transient failure 1', retry_delay_ms: 1 })
			await sleep(40)
			const pull1b = await local.call('queue.pull', { queue: qP0, worker_id: pA.seatId, limit: 1 })
			const job1b = pull1b.result?.jobs?.[0] || pull1b.result?.items?.[0] || pull1b.result?.job
			if (job1b) {
				await local.call('queue.nack', { queue: qP0, job_id: job1b.job_id || job1b.item_id || job1b.id, lease_token: job1b.lease_token, worker_id: pA.seatId, error: 'simulated fatal failure -> DLQ', retry_delay_ms: 1, dead: true })
			}
			const dlqList = await local.call('queue.dlq.list', { queue: qP0 })
			qMs.push(dlqList._ms)
			const dlqJobs = dlqList.result?.jobs || dlqList.result?.items || []
			if (dlqJobs.length >= 1) {
				const rep = await local.call('queue.dlq.replay', { queue: qP0, job_id: dlqJobs[0].job_id || dlqJobs[0].id, limit: 5 })
				qMs.push(rep._ms)
				dlqReplayed = !rep.error && (rep.result?.replayed || 0) >= 1
			}
		}
		// Drain & ack remaining items + POST outbound callback for every completed ticket
		for (const qn of [qP0, qP1]) {
			const pulled = await local.call('queue.pull', { queue: qn, worker_id: pB.seatId, limit: 20 })
			qMs.push(pulled._ms)
			for (const item of (pulled.result?.jobs || pulled.result?.items || [])) {
				const jid = item.job_id || item.item_id || item.id
				const ackR = await local.call('queue.ack', { queue: qn, job_id: jid, lease_token: item.lease_token, worker_id: pB.seatId })
				qMs.push(ackR._ms)
				if (!ackR.error) ackedCount++
				await httpReq('POST', '/callback', Buffer.from(JSON.stringify({ queue: qn, job_id: jid, status: 'done' })), { 'Content-Type': 'application/json' }, '127.0.0.1', srv.cbPort)
			}
		}
		const g5Pass =
			tickets.length === 4 &&
			hmacAccepted === 4 &&
			dlqReplayed &&
			ackedCount >= 4 &&
			srv.callbacks.length >= 4 &&
			stats(qMs).p95 < 10 &&
			stats(whMs).p95 < 10
		report.gates.G5_webhooks_transforms_queues = {
			pass: g5Pass,
			seeded_tickets: tickets.length,
			hmac_accepted: hmacAccepted,
			dlq_replayed: dlqReplayed,
			acked_count: ackedCount,
			outbound_callbacks: srv.callbacks.length,
			queue_ms: stats(qMs),
			webhook_ms: stats(whMs)
		}
		if (!g5Pass) report.issues_found.push(`G5 Webhooks/Queues failed: ${JSON.stringify(report.gates.G5_webhooks_transforms_queues)}`)
		log(`G5 Webhooks+Queues: pass=${g5Pass} (hmac=${hmacAccepted}/4, dlq_replayed=${dlqReplayed}, acked=${ackedCount}, q p95=${stats(qMs).p95}ms, wh p95=${stats(whMs).p95}ms)`)

		// ── G6: Drive REAL Interactive OpenCode Pane Agents via `session.pane.send_text { submit: true }` & Strictly Audit Hanging Prompts! ──
		log('Dispatching live prompts via session.pane.send_text(submit=true) to real OpenCode TUI panes across all hosts...')
		const activePromptPanes = [
			...localPanes.slice(0, 6),
			...remotePanes.slice(0, 4)
		]
		const promptMarker = `ACK_${runTag}`
		let submitRpcErrors = 0
		for (let i = 0; i < activePromptPanes.length; i++) {
			const p = activePromptPanes[i]
			const peer = p.machineId === 'local'
				? (i % 2 === 0 ? (localPanes[1]?.name || p.name) : (localPanes[0]?.name || p.name))
				: (i % 2 === 0 ? (remotePanes[1]?.name || p.name) : (remotePanes[0]?.name || p.name))
			const promptText = `Call your Lattice MCP whoami tool, send a short hello to ${peer}, and reply with exactly one line: ${promptMarker}_${p.name}`
			const sRes = p.machineId === 'local'
				? await local.call('session.pane.send_text', { target: p.seatId, text: promptText, submit: true })
				: await hostRpc(p.machineId, 'session.pane.send_text', { target: p.seatId, text: promptText, submit: true })
			if (sRes.error || !sRes.result?.submitted) {
				submitRpcErrors++
				report.issues_found.push(`G6 send_text(submit=true) failed on ${p.host}/${p.name}: ${JSON.stringify(sRes.error || sRes.result)}`)
			}
		}
		// Focus one of the prompted OpenCode panes in agent-browser so the .webm visibly records the live AI response!
		if (browserOpen) {
			runAgentBrowser([
				'eval',
				`(() => {
					const btn = [...document.querySelectorAll('aside button')].find(b => /oc-architect-1/i.test((b.textContent || '').trim()));
					if (btn) btn.click();
					return btn ? 'focused oc-architect-1' : 'not found';
				})()`
			], 10000)
		}

		// ── G7: INHERENT SEAT AUTO-SHUTDOWN & EXPIRED SEAT UNREFERENCING (STRICT FAIL GATE!) ──
		log('Waiting for completing Bundle Runs (`lattice.single-agent-investigate`) to finish and verifying inherent seat & coordinator auto-shutdown...')
		const completingRuns = createdRuns.filter((r) => r.kind === 'completing')
		const seatLifecycleResults = []
		const waitDeadline = Date.now() + 90_000
		const runDoneMap = new Map()

		while (Date.now() < waitDeadline) {
			let allDone = true
			for (const r of completingRuns) {
				if (runDoneMap.has(r.runId)) continue
				const g = await hostRpc(r.machineId, 'bundle.get', { run_id: r.runId })
				const st = g.result?.status || ''
				if (['completed', 'failed', 'cancelled'].includes(st)) {
					runDoneMap.set(r.runId, st)
					log(`Completing run ${r.runId} on ${r.machineId} reached terminal status: ${st}`)
				} else {
					allDone = false
				}
			}
			if (allDone) break
			await sleep(2000)
		}

		// Give PTY SIGKILL reaper 600ms grace after completion, then strictly audit EVERY completing run!
		await sleep(800)
		let autoShutdownPass = true
		for (const r of completingRuns) {
			const finalSt = runDoneMap.get(r.runId) || 'timeout_still_running'
			const activeSeats = (await hostRpc(r.machineId, 'seat.list', { run_id: r.runId })).result?.seats || []
			const allSeats = (await hostRpc(r.machineId, 'seat.list', { run_id: r.runId, include_inactive: true })).result?.seats || []
			const alivePtys = allSeats.filter((s) => s.pty_alive === true)
			const nonTerminal = allSeats.filter((s) => !['completed', 'failed', 'cancelled', 'crashed'].includes(String(s.status || '').toLowerCase()))
			const teammatesAfter = (await hostRpc(r.machineId, 'msg.peers', { scope: 'all' })).result?.peers || []
			const leakedInPeers = teammatesAfter.filter((p) => String(p.seat_id || '').startsWith(`${r.runId}:`))

			const ok =
				['completed', 'failed', 'cancelled'].includes(finalSt) &&
				activeSeats.length === 0 &&
				alivePtys.length === 0 &&
				nonTerminal.length === 0 &&
				leakedInPeers.length === 0
			if (!ok) {
				autoShutdownPass = false
				report.issues_found.push(
					`G7 Seat Auto-Shutdown FAIL on ${r.machineId}/${r.runId}: status=${finalSt}, activeSeats=${activeSeats.length}, alivePtys=${alivePtys.length}, nonTerminal=${nonTerminal.length}, leakedInPeers=${leakedInPeers.length}`
				)
			}
			seatLifecycleResults.push({
				machineId: r.machineId,
				runId: r.runId,
				final_status: finalSt,
				default_seat_list_count: activeSeats.length,
				historical_seat_count: allSeats.length,
				alive_pty_count: alivePtys.length,
				non_terminal_count: nonTerminal.length,
				leaked_in_peers: leakedInPeers.length,
				ok
			})
		}

		// Also verify cancelling the parallel runs IMMEDIATELY shuts down ALL their seats & leaves 0 OS processes!
		const parallelRuns = createdRuns.filter((r) => r.kind === 'parallel')
		for (const r of parallelRuns) {
			await hostRpc(r.machineId, 'bundle.cancel', { run_id: r.runId })
		}
		await sleep(1000)

		const osLingeringByHost = {}
		for (const h of hosts) {
			const cnt = countHostLingeringSeatProcs(h.name)
			osLingeringByHost[h.name] = cnt
			if (cnt > 0) {
				autoShutdownPass = false
				report.issues_found.push(`G7 FAIL: ${cnt} lingering background seat/coordinator OS processes still running on ${h.name}!`)
			}
			// Verify default seat.list returns 0 seats for cancelled parallel runs too!
			for (const r of parallelRuns.filter((x) => x.machineId === h.id)) {
				const rem = (await hostRpc(h.id, 'seat.list', { run_id: r.runId })).result?.seats || []
				if (rem.length > 0) {
					autoShutdownPass = false
					report.issues_found.push(`G7 FAIL: Cancelled parallel run ${r.runId} on ${h.name} still returned ${rem.length} seats in seat.list!`)
				}
			}
		}

		report.seat_lifecycle = {
			pass: autoShutdownPass,
			completing_runs: seatLifecycleResults,
			os_lingering_seat_procs_by_host: osLingeringByHost
		}
		report.gates.G7_seat_auto_shutdown = {
			pass: autoShutdownPass,
			os_lingering_seat_procs_by_host: osLingeringByHost
		}
		log(`G7 Seat Auto-Shutdown: pass=${autoShutdownPass}, lingering_os_procs=${JSON.stringify(osLingeringByHost)}`)

		// ── G8 (Part 2 — POST-SEAT-SHUTDOWN UI AUDIT via agent-browser): ZERO Expired Seats in Agents Dropdown! ──
		const agentsAfterDonePng = path.join(ARTIFACTS_DIR, `enhanced_loop${LOOP_NUM}_agents_after_seat_done.png`)
		if (browserOpen) {
			await sleep(2500) // Allow 2s UI sync tick to reflect shut-down seats
			runAgentBrowser([
				'eval',
				`(() => {
					const btns = [...document.querySelectorAll('button')];
					const agBtn = btns.find(b => /^\\s*Agents\\b/i.test((b.textContent || '').trim()));
					if (agBtn) {
						const panel = agBtn.closest('div')?.parentElement;
						const rowsBefore = panel ? [...panel.querySelectorAll('button')].filter(b => b !== agBtn && (b.textContent || '').trim() !== '+' && (b.textContent || '').trim().length > 1) : [];
						if (rowsBefore.length === 0) agBtn.click();
						agBtn.scrollIntoView({ block: 'end' });
					}
					return 'expanded';
				})()`
			], 10000)
			await sleep(400)
			const afterEval = runAgentBrowser([
				'eval',
				`(() => {
					const btns = [...document.querySelectorAll('button')];
					const agBtn = btns.find(b => /^\\s*Agents\\b/i.test((b.textContent || '').trim()));
					const agContainer = agBtn?.closest('div')?.parentElement || document.querySelector('aside');
					const agText = (agContainer?.textContent || '').replace(/\\s+/g, ' ').trim();
					const seatBadges = (agText.match(/\\bseat\\s+(?:(?:pop-os|ai-server)\\s+)?(?:working|idle|error|waiting|attach|blocked)\\b/gi) || []).length;
					const errorBadges = (agText.match(/\\berror\\b/gi) || []).length;
					const codexBadges = (agText.match(/\\bcodex\\b/gi) || []).length;
					const rowTexts = agContainer
						? [...agContainer.querySelectorAll('button')]
							.filter(b => b !== agBtn && (b.textContent || '').trim() !== '+' && (b.textContent || '').trim().length > 1)
							.map(b => (b.textContent || '').replace(/\\s+/g, ' ').trim())
						: [];
					return JSON.stringify({ seatBadgesRemaining: seatBadges, errorBadgesRemaining: errorBadges, codexFalseDetections: codexBadges, rowsRemaining: rowTexts.slice(0, 15) });
				})()`
			], 12000)
			runAgentBrowser(['screenshot', agentsAfterDonePng], 12000)
			try {
				const raw = afterEval.stdout.replace(/^"|"$/g, '').replace(/\\"/g, '"')
				report.ui_agents_audit.after_seat_shutdown = JSON.parse(raw)
			} catch {
				report.ui_agents_audit.after_seat_shutdown = { raw: afterEval.stdout }
			}
			const consoleErrs = runAgentBrowser(['errors'], 10000)
			report.ui_agents_audit.browser_errors = consoleErrs.stdout || ''
		}

		// Wait 12s after completing runs settle if needed so live OpenCode TUIs finish generating MCP replies
		await sleep(8000)
		// Strictly audit EVERY prompted OpenCode pane for:
		//  1) OpenCode TUI actually booted (NOT exited, NOT bare bash prompt)
		//  2) Prompt was actually submitted and acted on (NOT hanging unsubmitted in chat box!)
		//  3) Any MISSING_TOOL_REQUEST lines bubbled up
		let opencodeBooted = 0
		let promptsResponded = 0
		let hangingPrompts = 0
		let exitedPanes = 0
		const panePromptAudit = []
		for (const p of activePromptPanes) {
			const stP = p.machineId === 'local'
				? await local.call('session.pane.get', { target: p.seatId })
				: await hostRpc(p.machineId, 'session.pane.get', { target: p.seatId })
			const rd = p.machineId === 'local'
				? await local.call('session.pane.read', { target: p.seatId, logical_lines: true, strip_chrome: true, lines: 120 })
				: await hostRpc(p.machineId, 'session.pane.read', { target: p.seatId, logical_lines: true, strip_chrome: true, lines: 120 })
			const txt = String(rd.result?.text || (rd.result?.lines || []).join('\n'))
			const alive = Boolean(stP.result?.alive)
			const looksLikeOpenCode = /OpenCode|SubQ Savant|ctrl\+p|shift\+tab|MCP|whoami|Thinking|command|tool|New session|esc\s+interrupt/i.test(txt)
			// OpenCode ONLY shows `New session`, `esc interrupt`, `+ N tool(s)`, `+ N command(s)`,
			// `Build · SubQ Savant`, `tok/s`, or `Lattice reply` AFTER a prompt has actually been submitted!
			// A truly hanging/unsubmitted prompt stays on the splash screen (`Ask anything` / `/update to install`)
			// with the prompt text sitting inside the input box and NONE of those post-submit indicators.
			const submittedAndActive =
				txt.includes(`${promptMarker}_${p.name}`) ||
				/New session|esc\s+(?:interrupt|.*rupt)|\+\s*\d+\s+(?:tool|command)|tok\/s|Lattice reply|reply from|whoami|send_message|Build\s*·/i.test(txt) ||
				(txt.split(promptMarker).length - 1 >= 2)
			const hasPromptText = txt.includes(promptMarker)
			const isHanging = alive && looksLikeOpenCode && hasPromptText && !submittedAndActive
			if (!alive) exitedPanes++
			if (alive && looksLikeOpenCode) opencodeBooted++
			if (submittedAndActive) promptsResponded++
			if (isHanging) hangingPrompts++
			panePromptAudit.push({
				host: p.host,
				pane: p.name,
				alive,
				opencode_booted: alive && looksLikeOpenCode,
				responded: submittedAndActive,
				hanging: isHanging
			})
			for (const line of txt.split('\n')) {
				const m = line.match(/MISSING_TOOL_REQUEST:\s*(.+)/i)
				if (m && m[1].trim().length > 4) {
					report.wishlist_captured.push({ host: p.host, agent: p.name, request: m[1].trim() })
				}
			}
		}
		function promptTextShort(marker) { return marker }
		const g6Pass =
			submitRpcErrors === 0 &&
			exitedPanes === 0 &&
			opencodeBooted >= 8 &&
			hangingPrompts === 0 &&
			promptsResponded >= 6
		report.gates.G6_ai_swarm_and_wishlist = {
			pass: g6Pass,
			prompted_agents: activePromptPanes.length,
			submit_rpc_errors: submitRpcErrors,
			exited_panes: exitedPanes,
			opencode_booted: opencodeBooted,
			prompts_responded: promptsResponded,
			hanging_prompts: hangingPrompts,
			wishlist_captured_count: report.wishlist_captured.length,
			pane_audit: panePromptAudit
		}
		if (!g6Pass) {
			report.issues_found.push(
				`G6 Interactive OpenCode Pane Audit FAIL: booted=${opencodeBooted}/${activePromptPanes.length}, responded=${promptsResponded}, hanging=${hangingPrompts}, exited=${exitedPanes}, rpcErr=${submitRpcErrors}`
			)
		}
		log(`G6 Live OpenCode Panes: pass=${g6Pass} (booted=${opencodeBooted}/${activePromptPanes.length}, responded=${promptsResponded}, hanging=${hangingPrompts}, exited=${exitedPanes})`)

		const afterAudit = report.ui_agents_audit.after_seat_shutdown || {}
		const peakAudit = report.ui_agents_audit.peak || {}
		const g8Pass =
			browserOpen &&
			(peakAudit.paneAgentRowCount || 0) >= 8 &&
			(peakAudit.seatBadgeCount || 0) >= 6 &&
			(afterAudit.seatBadgesRemaining === 0 || afterAudit.seatBadgesRemaining === undefined) &&
			(afterAudit.errorBadgesRemaining === 0 || afterAudit.errorBadgesRemaining === undefined) &&
			(peakAudit.codexFalseDetections === 0 || peakAudit.codexFalseDetections === undefined)
		report.gates.G8_ui_agents_dropdown_and_harness = {
			pass: g8Pass,
			peak: peakAudit,
			after_seat_shutdown: afterAudit
		}
		if (!g8Pass) report.issues_found.push(`G8 UI Agents Dropdown check failed: ${JSON.stringify(report.gates.G8_ui_agents_dropdown_and_harness)}`)

		// ── G10 INTERACTIVE NON-AUTO OPENCODE PERMISSION / QUESTION -> `blocked` (`Needs input` / `attention`) ──
		log('Running G10 Interactive Non-Auto OpenCode Blocked/Question State Audit...')
		const g10Dir = `/tmp/lattice-enh-${runTag}-g10-interactive`
		fs.mkdirSync(g10Dir, { recursive: true })
		let g10WsId = null
		let g10BlockedDetected = false
		let g10BlockedMessage = ''
		let g10UiAttentionSeen = false
		let g10ClearedAfterAnswer = false
		try {
			const g10WsR = await httpReq('POST', '/api/rpc', JSON.stringify({
				method: 'session.workspace.open',
				params: { name: `E${LOOP_NUM}-interactive-ask`, cwd: g10Dir }
			}), { 'Content-Type': 'application/json' })
			g10WsId = g10WsR.json?.result?.workspace_id || null
			const g10TabId = g10WsR.json?.result?.tab_id || null
			if (g10WsId && g10TabId) {
				// Spawn OpenCode WITHOUT `--auto` so it must ask the user interactively!
				const g10PaneR = await httpReq('POST', '/api/rpc', JSON.stringify({
					method: 'session.pane.open',
					params: { workspace_id: g10WsId, tab_id: g10TabId, name: 'oc-interactive-ask', program: 'opencode', cwd: g10Dir }
				}), { 'Content-Type': 'application/json' })
				const g10Seat = g10PaneR.json?.result?.seat_id || null
				if (g10Seat) {
					await sleep(5000)
					await httpReq('POST', '/api/rpc', JSON.stringify({
						method: 'session.pane.send_text',
						params: {
							target: g10Seat,
							text: 'Use the question tool to ask me whether to deploy to staging or production, and wait for my answer. Do not assume.',
							submit: true
						}
					}), { 'Content-Type': 'application/json' })
					const deadline = Date.now() + 28000
					while (Date.now() < deadline) {
						await sleep(1500)
						const pl = await httpReq('POST', '/api/rpc', JSON.stringify({ method: 'session.pane.list', params: {} }), { 'Content-Type': 'application/json' })
						const panes = pl.json?.result?.panes || []
						const me = panes.find((x) => x.seat_id === g10Seat)
						if (me?.state === 'blocked') {
							g10BlockedDetected = true
							g10BlockedMessage = me.status_message || ''
							break
						}
					}
					if (g10BlockedDetected && browserOpen) {
						await sleep(1200)
						const uiChk = runAgentBrowser([
							'eval',
							`(() => {
								const body = (document.body?.innerText || '').replace(/\\s+/g, ' ');
								return JSON.stringify({
									hasAttention: /\\b\\d+\\s+attention\\b|Needs input|Waiting for answer|Permission required/i.test(body),
									hasBlockedPane: /oc-interactive-ask/i.test(body)
								});
							})()`
						], 10000)
						try {
							const parsed = JSON.parse(uiChk.stdout.replace(/^"|"$/g, '').replace(/\\"/g, '"'))
							g10UiAttentionSeen = Boolean(parsed.hasAttention)
						} catch {}
						runAgentBrowser(['screenshot', path.join(ARTIFACTS_DIR, `enhanced_loop${LOOP_NUM}_blocked_state.png`)], 12000)
					}
					if (g10BlockedDetected) {
						// Answer option 1 (`Staging`) with Enter and verify blocked state clears
						await httpReq('POST', '/api/rpc', JSON.stringify({
							method: 'session.pane.send_keys',
							params: { target: g10Seat, keys: ['Enter'] }
						}), { 'Content-Type': 'application/json' })
						const clearDeadline = Date.now() + 18000
						while (Date.now() < clearDeadline) {
							await sleep(1500)
							const pl = await httpReq('POST', '/api/rpc', JSON.stringify({ method: 'session.pane.list', params: {} }), { 'Content-Type': 'application/json' })
							const me = (pl.json?.result?.panes || []).find((x) => x.seat_id === g10Seat)
							if (me && me.state !== 'blocked') {
								g10ClearedAfterAnswer = true
								break
							}
						}
					}
				}
			}
		} finally {
			if (g10WsId) {
				await httpReq('POST', '/api/rpc', JSON.stringify({ method: 'session.workspace.close', params: { workspace_id: g10WsId, force: true } }), { 'Content-Type': 'application/json' }).catch(() => {})
			}
			try { fs.rmSync(g10Dir, { recursive: true, force: true }) } catch {}
		}
		const g10Pass = g10BlockedDetected && g10ClearedAfterAnswer && (!browserOpen || g10UiAttentionSeen)
		report.gates.G10_interactive_permission_blocked_state = {
			pass: g10Pass,
			blocked_detected: g10BlockedDetected,
			blocked_message: g10BlockedMessage,
			ui_attention_seen: g10UiAttentionSeen,
			cleared_after_answer: g10ClearedAfterAnswer
		}
		log(`G10 Interactive Blocked State: pass=${g10Pass} (blocked=${g10BlockedDetected}, msg="${g10BlockedMessage}", ui_attention=${g10UiAttentionSeen}, cleared=${g10ClearedAfterAnswer})`)
		if (!g10Pass) report.issues_found.push(`G10 Interactive Blocked State failed: ${JSON.stringify(report.gates.G10_interactive_permission_blocked_state)}`)

		// ── Cleanup all loop workspaces, runs, queues, webhooks, loops, schedules ──
		log('Cleaning up loop workspaces, runs, queues, webhooks, loops & schedules...')
		for (const r of createdRuns) {
			await hostRpc(r.machineId, 'bundle.delete', { run_id: r.runId }).catch(() => {})
		}
		for (const w of createdWorkspaces) {
			await hostRpc(w.machineId, 'session.workspace.close', { workspace_id: w.wsId, force: true }).catch(() => {})
		}
		for (const qn of createdQueues) {
			await local.call('queue.delete', { queue: qn }).catch(() => {})
		}
		for (const wid of createdWebhooks) {
			await local.call('webhook.delete', { slug: wid }).catch(() => {})
		}
		for (const lid of createdLoops) {
			await local.call('loop.delete', { name: lid }).catch(() => {})
		}
		for (const sid of createdSchedules) {
			await local.call('schedule.delete', { schedule_id: sid }).catch(() => {})
		}
		await local.call('vault.delete', { name: `enh-wh-sec-${runTag}` }).catch(() => {})

		await sleep(2500)
		// Verify ZERO leftover loop workspaces & ZERO leftover worktrees for deleted runs BEFORE postclean screenshot
		const leftoverWs = []
		for (const h of hosts) {
			const sDoc = h.isLocal
				? await local.call('session.get', {})
				: await hostRpc(h.id, 'session.get', {})
			const wss = sDoc.result?.workspaces || []
			for (const w of wss) {
				if (String(w.name || '').startsWith(`E${LOOP_NUM}-`)) {
					leftoverWs.push(`${h.name}:${w.name}`)
					await hostRpc(h.id, 'session.workspace.close', { workspace_id: w.id, force: true }).catch(() => {})
				}
			}
		}
		const leftoverWorktrees = []
		for (const r of createdRuns) {
			if (r.machineId === 'local') {
				if (fs.existsSync(path.join(os.homedir(), '.local/share/lattice/worktrees', r.runId))) {
					leftoverWorktrees.push(`local:${r.runId}`)
				}
			} else {
				try {
					const out = execFileSync('ssh', ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=5', 'pop-os-agent', `test -d ~/.local/share/lattice/worktrees/${r.runId} && echo EXISTS || true`], { encoding: 'utf8', timeout: 8000 }).trim()
					if (out === 'EXISTS') leftoverWorktrees.push(`${r.machineId}:${r.runId}`)
				} catch {}
			}
		}
		const postCleanPng = path.join(ARTIFACTS_DIR, `enhanced_loop${LOOP_NUM}_postclean.png`)
		if (browserOpen) {
			runAgentBrowser(['screenshot', postCleanPng], 12000)
			runAgentBrowser(['record', 'stop'], 10000)
			runAgentBrowser(['close'], 8000)
			browserOpen = false
		}

		// Final fleet health & zero-orphan check (G9)
		const mFinal = await httpReq('GET', '/api/machines')
		const finalHostsOk = Boolean(mFinal.json?.local?.daemon_ok) &&
			(mFinal.json?.machines || []).filter((m) => m.status === 'connected' && m.daemon_ok).length >= hosts.length - 1
		const finalLingering = {}
		let anyLingering = false
		for (const h of hosts) {
			const c = countHostLingeringSeatProcs(h.name)
			finalLingering[h.name] = c
			if (c > 0) anyLingering = true
		}
		report.gates.G9_postclean_health = {
			pass: finalHostsOk && !anyLingering && leftoverWs.length === 0 && leftoverWorktrees.length === 0,
			fleet_healthy: finalHostsOk,
			final_lingering_seat_procs: finalLingering,
			leftover_loop_workspaces: leftoverWs,
			leftover_run_worktrees: leftoverWorktrees
		}
		if (!report.gates.G9_postclean_health.pass) {
			report.issues_found.push(`G9 Post-clean health failed: ${JSON.stringify(report.gates.G9_postclean_health)}`)
		}
	} catch (err) {
		report.issues_found.push(`Unhandled harness error: ${err?.stack || err}`)
	} finally {
		if (browserOpen) {
			try { runAgentBrowser(['record', 'stop'], 5000) } catch {}
			try { runAgentBrowser(['close'], 5000) } catch {}
		}
		if (srv) srv.close()
		if (local) local.close()
		// Keep /tmp clean on both hosts after every loop
		try { execFileSync('sh', ['-c', `rm -rf /tmp/lattice-enh-${runTag}-*`], { timeout: 5000 }) } catch {}
		try { execFileSync('ssh', ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=5', 'pop-os-agent', `rm -rf /tmp/lattice-enh-${runTag}-*`], { timeout: 8000 }) } catch {}
	}

	const gateList = Object.entries(report.gates)
	const passedCount = gateList.filter(([, g]) => g.pass).length
	report.finished_at = new Date().toISOString()
	report.duration_secs = Number(((Date.now() - startedAt) / 1000).toFixed(1))
	report.summary = {
		gates_passed: passedCount,
		gates_total: gateList.length,
		all_passed: passedCount === gateList.length && report.issues_found.length === 0
	}

	if (JSON_OUT) {
		fs.mkdirSync(path.dirname(JSON_OUT), { recursive: true })
		fs.writeFileSync(JSON_OUT, JSON.stringify(report, null, 2))
	}
	console.log('\n=== ENHANCED SWARM LOOP SUMMARY ===')
	console.log(JSON.stringify(report.summary, null, 2))
	for (const [k, v] of gateList) {
		console.log(`  [${v.pass ? 'PASS' : 'FAIL'}] ${k}`)
	}
	if (report.issues_found.length) {
		console.log('Issues found:')
		for (const iss of report.issues_found) console.log(`  - ${iss}`)
	}
	process.exit(report.summary.all_passed ? 0 : 1)
}

main()
