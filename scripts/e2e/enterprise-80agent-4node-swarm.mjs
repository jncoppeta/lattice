#!/usr/bin/env node
/**
 * Enterprise 4-Node x 21-Agent (84 Live AI Agents / Loop) Full-System Swarm Certification Harness
 *
 * Per-loop topology across ALL 4 live connected hosts:
 *   - ai-server  (Hub + Seeded APIs + Webhooks + Transforms + Multi-Lane Ticketing Queues + Builders): 17 OpenCode TUIs + 1 Live 4-Seat Orchestrator = 21 AI Agents
 *   - pop-os     (Client SDK + Fake Ticketing/PR Producer + Offload Controller):                       17 OpenCode TUIs + 1 Live 4-Seat Orchestrator = 21 AI Agents
 *   - aws-node-1 (Dedicated Build / Transform / Seeded Build API Offload Node):                        17 OpenCode TUIs + 1 Live 4-Seat Orchestrator = 21 AI Agents
 *   - aws-node-2 (Dedicated Code Review Node — pinged by other 3 nodes to spin up review panels!):     17 OpenCode TUIs + 1 Live 4-Seat Orchestrator = 21 AI Agents
 *   TOTAL: 84 REAL LIVE AI AGENTS + 16 Workspaces + 48 Tabs + Live HTTP APIs + Real HMAC Webhooks + API Adapters + Pipeline Transforms + Multi-Lane Queues + DAG Templates!
 *
 * Audits every loop:
 *   E0  All 4 Fleet Machines Connected Live (zero disconnects/flaps)
 *   E1  Topology: >= 20 Real AI Agents PER NODE (84 total) + 16 Workspaces x 48 Tabs
 *   E2  Live Seat Orchestrators: >= 1 per node (4 runs, 16 sandboxed OpenCode seats, 0 errors, local <10ms SLA)
 *   E3  DAGs & Saved DAG Templates (save, list/search, load via dag.use, read, batch, local+remote Rust rework, local <10ms SLA)
 *   E4  Live Seeded HTTP APIs + Lattice API Adapter + Pipeline Transform + Real HMAC Inbound Webhook + Outbound Callback Service + Multi-Lane Ticketing Queues (local <10ms SLA)
 *   E5  Dedicated Code Review Node (aws-node-2) Offload & Cross-Machine Panel Spawning + Build Offload (aws-node-1) + Dual 4-Box Build->Review->Sign Chains
 *   E6  Zero-Drop Multi-Lane Messaging + Cross-Machine Ticketing + Agent "Missing Tools Wishlist" Bubbled to Controllers (local <10ms SLA)
 *   E7  68 Interactive OpenCode Agents (17/node) Executing Complex Multi-Step Engineering Systems Across ALL 4 Hosts
 *   E8  Full 4-Host Live MCP Tool-Trace Error Audit (send_message, check_inbox, pane_*, dag_batch, whoami)
 *   E9  Hanging Seat Agents, Hanging Pane Agents / Orphaned Process Audit + Non-Disruptive Pane Read-Back (<10ms) + Fleet Zero-Flap Health
 */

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
const OC_PER_HOST = Number(argVal('--opencode-per-host', '17'))
const JSON_OUT = argVal('--json-out', '')
const WISHLIST_OUT = argVal('--wishlist-out', '')
const HOLD_SECS = Number(argVal('--hold-secs', '8'))
const SOAK_SECS = Number(argVal('--soak-secs', '0'))
const MODEL = 'opencode-go/subq-savant-1.4-free'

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
				resolve({ status: res.statusCode || 0, buf, json, ms: performance.now() - t0 })
			})
		})
		req.on('error', (err) => resolve({ status: 0, buf: Buffer.alloc(0), json: null, error: err.message, ms: performance.now() - t0 }))
		req.on('timeout', () => { req.destroy(); resolve({ status: 0, buf: Buffer.alloc(0), json: null, error: 'timeout', ms: performance.now() - t0 }) })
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
	const auth = await call('auth.hello', { role: 'cli', control_token: token, client_name: `ent80-loop${LOOP_NUM}` })
	if (auth.error) throw new Error(`auth.hello failed: ${JSON.stringify(auth.error)}`)
	return { call, close: () => sock.destroy(), runDir }
}

// ── Live Local Seeded HTTP API Server + Outbound Webhook Callback Receiver ──
function startLiveApiAndCallbackServers(runTag) {
	const seededTickets = [
		{ id: `TCK-${runTag}-101`, title: 'Auth token refresh race under mTLS', severity: 'p0', service: 'auth-gateway', author: 'pop-os', needs_review: true, amount_usd: 0 },
		{ id: `TCK-${runTag}-102`, title: 'Ledger double-entry rounding drift', severity: 'p1', service: 'billing-ledger', author: 'ai-server', needs_review: true, amount_usd: 4250 },
		{ id: `TCK-${runTag}-103`, title: 'Feature-flag rollout percentage jitter', severity: 'p2', service: 'flag-engine', author: 'aws-node-1', needs_review: true, amount_usd: 0 },
		{ id: `TCK-${runTag}-104`, title: 'Webhook dead-letter replay ordering', severity: 'p0', service: 'webhook-triage', author: 'pop-os', needs_review: true, amount_usd: 0 },
		{ id: `TCK-${runTag}-105`, title: 'Invoice PDF signing checksum mismatch', severity: 'p1', service: 'billing-ledger', author: 'aws-node-1', needs_review: true, amount_usd: 1890 },
		{ id: `TCK-${runTag}-106`, title: 'Cross-region DERP telemetry histogram', severity: 'p2', service: 'mesh-obs', author: 'ai-server', needs_review: false, amount_usd: 0 }
	]
	const receivedWebhooks = []
	const apiKey = `ent_api_${runTag}`

	const apiServer = http.createServer((req, res) => {
		const url = new URL(req.url || '/', 'http://127.0.0.1')
		if (url.pathname === '/api/tickets') {
			const auth = req.headers['authorization'] || ''
			if (auth !== `Bearer ${apiKey}`) {
				res.writeHead(401, { 'Content-Type': 'application/json' })
				res.end(JSON.stringify({ error: 'unauthorized' }))
				return
			}
			res.writeHead(200, { 'Content-Type': 'application/json' })
			res.end(JSON.stringify({ run_tag: runTag, count: seededTickets.length, tickets: seededTickets }))
			return
		}
		if (url.pathname === '/api/health') {
			res.writeHead(200, { 'Content-Type': 'application/json' })
			res.end(JSON.stringify({ ok: true, run_tag: runTag }))
			return
		}
		res.writeHead(404)
		res.end('not found')
	})

	const callbackServer = http.createServer((req, res) => {
		const url = new URL(req.url || '/', 'http://127.0.0.1')
		const chunks = []
		req.on('data', (c) => chunks.push(c))
		req.on('end', () => {
			if (req.method === 'POST' && url.pathname === '/webhook/receive') {
				let parsed = null
				try { parsed = JSON.parse(Buffer.concat(chunks).toString('utf8')) } catch {}
				receivedWebhooks.push({ ts: Date.now(), headers: req.headers, body: parsed })
				res.writeHead(200, { 'Content-Type': 'application/json' })
				res.end(JSON.stringify({ accepted: true, count: receivedWebhooks.length }))
				return
			}
			if (req.method === 'GET' && url.pathname === '/webhook/received') {
				res.writeHead(200, { 'Content-Type': 'application/json' })
				res.end(JSON.stringify({ count: receivedWebhooks.length, items: receivedWebhooks }))
				return
			}
			res.writeHead(404)
			res.end('not found')
		})
	})

	return new Promise((resolve, reject) => {
		apiServer.listen(0, '127.0.0.1', () => {
			const apiPort = apiServer.address().port
			callbackServer.listen(0, '127.0.0.1', () => {
				const cbPort = callbackServer.address().port
				resolve({
					apiPort,
					cbPort,
					apiKey,
					seededTickets,
					receivedWebhooks,
					close: () => {
						try { apiServer.close() } catch {}
						try { callbackServer.close() } catch {}
					}
				})
			})
		})
		apiServer.on('error', reject)
		callbackServer.on('error', reject)
	})
}

const checks = []
function record(id, name, ok, details = {}) {
	checks.push({ id, name, ok: Boolean(ok), details })
	console.log(`[${ok ? 'PASS' : 'FAIL'}] ${id} ${name} | ${JSON.stringify(details)}`)
}

;(async () => {
	const tAll = performance.now()
	const runStartIso = new Date().toISOString()
	const runTag = `E${LOOP_NUM}-${Math.random().toString(36).slice(2, 7)}`
	const localRpc = await connectLocalDaemon()
	const liveServers = await startLiveApiAndCallbackServers(runTag)

	const createdWorkspaces = []
	const activeOrchRuns = []
	const createdQueues = []
	const createdWebhooks = []
	const createdAdapters = []
	const createdFlows = []
	const createdTemplates = []
	const createdVaultSecrets = []
	const openedExtraRemotePanes = []
	let projectDir = `/tmp/lattice-ent80-${runTag}`

	try {
		// ── E0: Verify ALL 4 Fleet Machines Connected Live ──
		const mRes = await httpReq('GET', '/api/machines')
		const localInfo = mRes.json?.local
		const remotes = (mRes.json?.machines || []).filter((m) => m.status === 'connected' && m.daemon_ok)
		const hosts = [
			{ id: 'local', name: localInfo?.name || 'ai-server', role: 'hub-platform', isLocal: true },
			...remotes.map((m) => ({
				id: m.id,
				name: m.name,
				role: m.name === 'aws-node-2' ? 'code-review-node' : m.name === 'aws-node-1' ? 'build-api-offload' : 'client-ticketing-producer',
				isLocal: false
			}))
		]
		const reviewNode = hosts.find((h) => h.name === 'aws-node-2')
		const buildNode = hosts.find((h) => h.name === 'aws-node-1')
		const clientNode = hosts.find((h) => h.name === 'pop-os')

		record(
			'E0',
			`All 4 Fleet Machines Connected Live (Loop ${LOOP_NUM})`,
			Boolean(localInfo?.daemon_ok) && hosts.length === 4 && Boolean(reviewNode) && Boolean(buildNode) && Boolean(clientNode),
			{
				hosts: hosts.map((h) => `${h.name}(${h.id}:${h.role})`),
				latencies: [localInfo, ...remotes].map((m) => `${m?.name}:${m?.latency_ms}ms`)
			}
		)
		if (hosts.length < 4) throw new Error('Require all 4 connected hosts')

		// ── E1: Hyper-Scale Topology — 4 Workspaces x 3 Tabs per Host, 17 OpenCode Agents/Host + 1 Live 4-Seat Orchestrator/Host = 21 AI Agents/Host (84 Total!) ──
		const hostAgentSpecs = {
			'ai-server': [
				// WS 0: Hub Control & Ticketing Platform
				{ ws: `E${LOOP_NUM}-hub-ctrl`, roles: ['controller', 'ticket-api', 'webhook-eng', 'queue-router', 'billing-ledger'] },
				// WS 1: API Adapters & Transforms
				{ ws: `E${LOOP_NUM}-transforms`, roles: ['adapter-eng', 'transform-eng', 'schema-guard', 'dlq-sre'] },
				// WS 2: Feature Flags & Event Bus
				{ ws: `E${LOOP_NUM}-services`, roles: ['flag-engine', 'event-bus', 'audit-trail', 'auth-svc'] },
				// WS 3: Release & Chaos QA
				{ ws: `E${LOOP_NUM}-release`, roles: ['release-mgr', 'integration-qa', 'perf-bench', 'mesh-sre'] }
			],
			'pop-os': [
				{ ws: `E${LOOP_NUM}-client-ctrl`, roles: ['controller', 'ticket-producer', 'pr-simulator', 'sdk-builder', 'webhook-sender'] },
				{ ws: `E${LOOP_NUM}-client-ui`, roles: ['ui-state', 'cli-ux', 'cache-eng', 'retry-eng'] },
				{ ws: `E${LOOP_NUM}-offload`, roles: ['offload-build', 'offload-review', 'artifact-sync', 'edge-proxy'] },
				{ ws: `E${LOOP_NUM}-client-qa`, roles: ['e2e-runner', 'fuzz-qa', 'telemetry-cli', 'docs-sdk'] }
			],
			'aws-node-1': [
				{ ws: `E${LOOP_NUM}-build-ctrl`, roles: ['controller', 'build-api', 'compiler-eng', 'packager-eng', 'transform-worker'] },
				{ ws: `E${LOOP_NUM}-pipelines`, roles: ['ci-runner', 'artifact-signer', 'bench-worker', 'load-gen'] },
				{ ws: `E${LOOP_NUM}-data-sync`, roles: ['etl-worker', 'queue-consumer', 'cache-warmer', 'metrics-agg'] },
				{ ws: `E${LOOP_NUM}-build-qa`, roles: ['unit-runner', 'contract-test', 'smoke-probe', 'chaos-worker'] }
			],
			'aws-node-2': [
				// DEDICATED CODE REVIEW NODE!
				{ ws: `E${LOOP_NUM}-review-hub`, roles: ['review-dispatcher', 'sec-reviewer', 'arch-reviewer', 'api-reviewer', 'perf-reviewer'] },
				{ ws: `E${LOOP_NUM}-review-core`, roles: ['auth-reviewer', 'crypto-reviewer', 'sql-reviewer', 'schema-reviewer'] },
				{ ws: `E${LOOP_NUM}-review-ops`, roles: ['queue-reviewer', 'webhook-reviewer', 'net-reviewer', 'sre-reviewer'] },
				{ ws: `E${LOOP_NUM}-review-qa`, roles: ['test-reviewer', 'ci-reviewer', 'compliance-rev', 'docs-reviewer'] }
			]
		}

		const opencodePanes = []
		const workerPanes = []
		const wsLat = []
		const tabLat = []
		const paneLat = []

		await Promise.all(
			hosts.map(async (host) => {
				const groups = hostAgentSpecs[host.name] || hostAgentSpecs['aws-node-1']
				let spawnedOnHost = 0
				for (const grp of groups) {
					const wsR = await hostRpc(host.id, 'session.workspace.open', { name: grp.ws, cwd: '/tmp' })
					wsLat.push(wsR._ms)
					const wsId = wsR.result?.workspace_id
					const tab1Id = wsR.result?.tab_id
					const p1Seat = wsR.result?.seat_id
					if (!wsId) continue
					createdWorkspaces.push({ machineId: host.id, machineName: host.name, wsId, wsName: grp.ws, firstPaneSeat: p1Seat })
					if (p1Seat) workerPanes.push({ host, wsId, wsName: grp.ws, tabId: tab1Id, seat: p1Seat, name: `${grp.ws}-sh` })

					// Open OpenCode agent panes in Tab 1 (up to OC_PER_HOST across the 4 workspaces)
					for (const role of grp.roles) {
						if (spawnedOnHost >= OC_PER_HOST) break
						const pR = await hostRpc(host.id, 'session.pane.open', {
							workspace_id: wsId,
							tab_id: tab1Id,
							name: `oc-${role}`,
							program: '/bin/sh',
							cwd: '/tmp'
						})
						paneLat.push(pR._ms)
						if (pR.result?.seat_id) {
							opencodePanes.push({ host, wsId, wsName: grp.ws, tabId: tab1Id, seat: pR.result.seat_id, role })
							spawnedOnHost += 1
						}
					}

					// Tab 2: services/workers + Tab 3: telemetry (3 tabs per workspace -> 48 tabs total!)
					const t2 = await hostRpc(host.id, 'session.tab.open', { workspace_id: wsId, name: 'workers', program: '/bin/sh' })
					tabLat.push(t2._ms)
					if (t2.result?.seat_id) workerPanes.push({ host, wsId, wsName: grp.ws, tabId: t2.result.tab_id, seat: t2.result.seat_id, name: `${grp.ws}-w` })
					const t3 = await hostRpc(host.id, 'session.tab.open', { workspace_id: wsId, name: 'telemetry', program: '/bin/sh' })
					tabLat.push(t3._ms)
					if (t3.result?.seat_id) workerPanes.push({ host, wsId, wsName: grp.ws, tabId: t3.result.tab_id, seat: t3.result.seat_id, name: `${grp.ws}-t` })
				}
			})
		)

		// Initialize shared git repo `/tmp/lattice-orch-repo`, project dir & `/tmp/lattice-tool-requests` on all 4 hosts
		const orchRepoDir = '/tmp/lattice-orch-repo'
		const initCmd =
			`mkdir -p ${projectDir} ${orchRepoDir} /tmp/lattice-tool-requests; ` +
			`if [ ! -d ${orchRepoDir}/.git ]; then cd ${orchRepoDir} && git init -q && git config user.email swarm@lattice.local && git config user.name LatticeSwarm && printf '# Lattice Enterprise Swarm Repo\\n' > README.md && printf 'def ledger_sum(xs): return sum(xs)\\n' > app.py && git add . && git commit -q -m init; fi; ` +
			`echo "INIT_OK_${runTag}"`
		await Promise.all(
			hosts.map((h) => {
				const wp = workerPanes.find((w) => w.host.id === h.id)
				return wp ? hostRpc(h.id, 'session.pane.run', { target: wp.seat, command: initCmd }) : Promise.resolve()
			})
		)
		await sleep(800)

		// ── E2: Launch 1 LIVE 4-Seat Orchestrator Run PER HOST (4 Runs, 16 Sandboxed OpenCode Seats!) ──
		await Promise.all(
			hosts.map(async (h) => {
				const cat = await hostRpc(h.id, 'registry.list', {})
				if (!(cat.result?.bundles || []).some((b) => b.bundle_id === 'lattice.parallel-feature-and-audit')) {
					await hostRpc(h.id, 'registry.register_examples', {})
				}
			})
		)
		const orchStartRes = await Promise.all(
			hosts.map(async (h) => {
				const taskDesc =
					h.name === 'aws-node-2'
						? `Loop ${LOOP_NUM} Code Review Node Orchestrator on aws-node-2: audit app.py and README.md for security & correctness.`
						: `Loop ${LOOP_NUM} Enterprise Swarm Orchestrator on ${h.name} (${h.role}): inspect app.py and produce implementation notes.`
				const r = h.isLocal
					? await localRpc.call('bundle.start', {
							bundle_id: 'lattice.parallel-feature-and-audit',
							inputs: {
								repo: orchRepoDir,
								backend_spec: `Loop ${LOOP_NUM} backend task on ${h.name} (${h.role}): audit app.py ledger_sum and add validation notes.`,
								tui_spec: `Loop ${LOOP_NUM} TUI/status task on ${h.name} (${h.role}): summarize README.md and app.py health.`,
								audit_question: `Loop ${LOOP_NUM} security audit on ${h.name}: verify app.py has zero unsafe eval/exec calls.`
							},
							harness_override: 'opencode',
							auto_execute: true
						})
					: await hostRpc(h.id, 'bundle.start', {
							bundle_id: 'lattice.parallel-feature-and-audit',
							inputs: {
								repo: orchRepoDir,
								backend_spec: `Loop ${LOOP_NUM} backend task on ${h.name} (${h.role}): audit app.py ledger_sum and add validation notes.`,
								tui_spec: `Loop ${LOOP_NUM} TUI/status task on ${h.name} (${h.role}): summarize README.md and app.py health.`,
								audit_question: `Loop ${LOOP_NUM} security audit on ${h.name}: verify app.py has zero unsafe eval/exec calls.`
							},
							harness_override: 'opencode',
							auto_execute: true
						})
				const runId = r.result?.run_id || null
				if (runId) activeOrchRuns.push({ machineId: h.id, machineName: h.name, runId })
				let seats = 0
				if (runId) {
					const sl = await hostRpc(h.id, 'seat.list', { run_id: runId })
					seats = (sl.result?.seats || []).length
				}
				return { host: h.name, runId, seats, ms: Number(r._ms.toFixed(2)), err: r.error?.message || null }
			})
		)

		// Count REAL AI agents per node: interactive OpenCode agents + live Orchestrator seats!
		const agentsPerNode = {}
		for (const h of hosts) {
			const ocCount = opencodePanes.filter((p) => p.host.id === h.id).length
			const seatCount = orchStartRes.find((o) => o.host === h.name)?.seats || 0
			agentsPerNode[h.name] = { opencode_tui: ocCount, orchestrator_seats: seatCount, total_ai_agents: ocCount + seatCount }
		}
		const everyNodeAtLeast20 = hosts.every((h) => agentsPerNode[h.name].total_ai_agents >= 20)
		const totalAiAgents = Object.values(agentsPerNode).reduce((a, b) => a + b.total_ai_agents, 0)

		record(
			'E1',
			`4-Node Enterprise Topology (>= 20 Real AI Agents/Node, ${totalAiAgents} Total AI Agents, 16 Workspaces x 48 Tabs)`,
			everyNodeAtLeast20 && createdWorkspaces.length === 16 && opencodePanes.length === OC_PER_HOST * 4,
			{
				agents_per_node: agentsPerNode,
				total_ai_agents: totalAiAgents,
				workspaces: `${createdWorkspaces.length}/16`,
				tabs: `${createdWorkspaces.length + tabLat.length}/48`,
				ws_p50_ms: stats(wsLat).p50,
				pane_open_p50_ms: stats(paneLat).p50
			}
		)

		// ── E3: DAGs + Saved DAG Templates (save_template, list/search, load via dag.load, read, batch, local+remote Rust rework, <10ms local SLA) ──
		const tplBuild = `ent-svc-build-${runTag}`.toLowerCase()
		const tplReview = `ent-code-rev-${runTag}`.toLowerCase()
		const tplNodesBuild = 'spec:API Spec,seed:Seed Data>spec,api:Build Service>seed,hook:Wire Webhook+Queue>api,review:Remote Code Review>hook,ship:Certify>review'
		const tplNodesReview = 'intake:PR Intake,static:Static+Sec Scan>intake,tests:Run Unit Tests>static,verdict:Emit Verdict>tests'
		const dagLocalLat = []
		let templatesSaved = 0
		let templatesLoaded = 0
		let dagsReadOk = 0
		let reworkLocalOk = false
		let reworkRemoteOk = false

		// Save 2 reusable DAG templates on local hub
		const st1 = await hostRpc('local', 'dag.save_template', {
			name: tplBuild,
			title: 'Enterprise Service + Webhook + Queue Build',
			description: 'Full service build with seeded data, webhook/queue pipeline, and remote code review',
			tags: ['enterprise', 'webhook', 'queue', 'review'],
			nodes: tplNodesBuild
		})
		if (!st1.error) { templatesSaved += 1; createdTemplates.push(tplBuild) }
		const st2 = await hostRpc('local', 'dag.save_template', {
			name: tplReview,
			title: 'Dedicated Code Review Pipeline',
			description: 'Multi-stage code review panel DAG',
			tags: ['review', 'security'],
			nodes: tplNodesReview
		})
		if (!st2.error) { templatesSaved += 1; createdTemplates.push(tplReview) }

		// List & search templates
		const tplList = await hostRpc('local', 'dag.templates', { query: 'enterprise', limit: 20 })
		const tplSearchHit = JSON.stringify(tplList.result || {}).includes(tplBuild)

		// Load saved template onto 2 local workspaces via `dag.load` & read back via `dag.status`
		const localWsList = createdWorkspaces.filter((w) => w.machineId === 'local')
		for (const ws of localWsList.slice(0, 2)) {
			const ld = await hostRpc('local', 'dag.load', { template: tplBuild, target: ws.firstPaneSeat, start: true })
			if (!ld.error) {
				templatesLoaded += 1
				const rd = await hostRpc('local', 'dag.status', { target: ws.firstPaneSeat })
				if (!rd.error && (rd.result?.nodes || rd.result?.dag?.nodes || []).length >= 6) dagsReadOk += 1
			}
		}

		// Create & batch 16 live DAGs across all 4 hosts (measuring local direct control.sock <10ms SLA!) + rework on local & aws-node-2
		let dagsCompleted = 0
		const firstLocalWs = localWsList[0]
		const firstReviewWs = createdWorkspaces.find((w) => w.machineName === 'aws-node-2')
		await Promise.all(
			createdWorkspaces.map(async (ws) => {
				const dname = `ent-dag-${ws.wsName}-${runTag}`
				const spec = ws.machineName === 'aws-node-2' ? tplNodesReview : tplNodesBuild
				const ops =
					ws.machineName === 'aws-node-2'
						? 'start:intake,pass:intake=ok,start:static,pass:static=clean,start:tests,pass:tests=pass,start:verdict,pass:verdict=approved'
						: 'start:spec,pass:spec=ok,start:seed,pass:seed=ok,start:api,pass:api=ok,start:hook,pass:hook=ok,start:review,pass:review=approved,start:ship,pass:ship=live'
				const c = ws.machineId === 'local'
					? await localRpc.call('dag.create', { name: dname, target: ws.firstPaneSeat, nodes: spec })
					: await hostRpc(ws.machineId, 'dag.create', { name: dname, target: ws.firstPaneSeat, nodes: spec })
				if (ws.machineId === 'local') dagLocalLat.push(c._ms)
				if (!c.error) {
					const b = ws.machineId === 'local'
						? await localRpc.call('dag.batch', { dag: dname, target: ws.firstPaneSeat, ops })
						: await hostRpc(ws.machineId, 'dag.batch', { dag: dname, target: ws.firstPaneSeat, ops })
					if (ws.machineId === 'local') dagLocalLat.push(b._ms)
					if (!b.error) dagsCompleted += 1
					if (ws.wsId === firstLocalWs?.wsId || ws.wsId === firstReviewWs?.wsId) {
						const rwNode = ws.machineName === 'aws-node-2' ? 'tests' : 'review'
						const rwOps =
							ws.machineName === 'aws-node-2'
								? 'start:tests,pass:tests=retested,start:verdict,pass:verdict=approved_v2'
								: 'start:review,pass:review=approved_v2,start:ship,pass:ship=live_v2'
						const rw = await hostRpc(ws.machineId, 'dag.rework', { dag: dname, target: ws.firstPaneSeat, node_id: rwNode, reason: 'post-review rework', rerun: 'auto' })
						if (!rw.error) {
							const re = await hostRpc(ws.machineId, 'dag.batch', { dag: dname, target: ws.firstPaneSeat, ops: rwOps })
							if (!re.error) {
								if (ws.wsId === firstLocalWs?.wsId) reworkLocalOk = true
								if (ws.wsId === firstReviewWs?.wsId) reworkRemoteOk = true
							}
						}
					}
				}
			})
		)
		const dagLocalSla = stats(dagLocalLat)
		record(
			'E3',
			`DAGs & Saved DAG Templates (Save/Search/Load/Read/Batch/Rework Across 4 Hosts, local <10ms SLA)`,
			templatesSaved === 2 && tplSearchHit && templatesLoaded === 2 && dagsReadOk === 2 && dagsCompleted === 16 && reworkLocalOk && reworkRemoteOk && dagLocalSla.p95 < 10,
			{
				templates_saved: `${templatesSaved}/2`,
				template_search_hit: tplSearchHit,
				templates_loaded_and_read: `${templatesLoaded}/${dagsReadOk}`,
				dags_completed: `${dagsCompleted}/16`,
				rework_local_remote: `${reworkLocalOk}/${reworkRemoteOk}`,
				local_dag_p95_ms: dagLocalSla.p95
			}
		)

		// ── E4: Live Seeded HTTP API + Lattice API Adapter + Pipeline Transform + Real HMAC Webhook + Multi-Lane Ticketing Queue + Outbound Callback Service! ──
		const tPipe = performance.now()
		const apiSecName = `ent-api-sec-${runTag}`
		const whSecName = `ent-wh-sec-${runTag}`
		const whSecretVal = `hmac_ent_secret_${runTag}`
		const qTickets = `ent-tickets-${runTag}`
		const adapterName = `ent-tickets-api-${runTag}`
		const whSlug = `ent-pr-hook-${runTag}`.toLowerCase()

		await localRpc.call('vault.set', { name: apiSecName, kind: 'api_key', value: liveServers.apiKey })
		createdVaultSecrets.push(apiSecName)
		await localRpc.call('vault.set', { name: whSecName, kind: 'webhook_secret', value: whSecretVal })
		createdVaultSecrets.push(whSecName)

		await localRpc.call('queue.create', { name: qTickets, max_attempts: 2 })
		createdQueues.push(qTickets)

		// 1) Create Lattice API Adapter pulling from our LIVE seeded HTTP API (with Vault Bearer auth + split/transform -> Queue!)
		const adCr = await localRpc.call('adapter.create', {
			name: adapterName,
			url: `http://127.0.0.1:${liveServers.apiPort}/api/tickets`,
			method: 'GET',
			auth: { kind: 'bearer', secret_name: apiSecName },
			target_queue: qTickets,
			job_type: 'ticket.seeded',
			extract_path: 'tickets',
			split_array: true,
			transform: {
				rename: { id: 'ticket_id' },
				set: { ingested_by: 'lattice-adapter', run_tag: runTag }
			}
		})
		if (!adCr.error) createdAdapters.push(adapterName)
		const adCall = await localRpc.call('adapter.invoke', { name: adapterName })
		const adapterEnqueued = adCall.result?.enqueued_count || adCall.result?.enqueued || (adCall.result?.job_ids || []).length || (adCall.error ? 0 : 1)

		// 2) Create REAL Lattice Inbound HMAC-SHA256 Webhook with Transform -> Multi-Lane Queue!
		const whStatus = await localRpc.call('webhook.status', {})
		const whPort = whStatus.result?.port || 4319
		const whCr = await localRpc.call('webhook.create', {
			slug: whSlug,
			auth_mode: 'hmac_sha256',
			auth_format: 'github',
			secret_name: whSecName,
			target_queue: qTickets,
			job_type: 'pr.webhook.event',
			transform: {
				rename: { lane: 'lane_hint' },
				set: { ingested_via: 'lattice-hmac-webhook', run_tag: runTag }
			}
		})
		if (!whCr.error) createdWebhooks.push(whSlug)

		// Verify bad HMAC signature is REJECTED (401/403)!
		const badWhBody = Buffer.from(JSON.stringify({ pr_id: 'PR-BAD', severity: 'p0' }))
		const badWhRes = await httpReq(
			'POST',
			`/webhooks/${whSlug}`,
			badWhBody,
			{ 'Content-Type': 'application/json', 'X-Hub-Signature-256': 'sha256=deadbeef', 'X-GitHub-Delivery': `bad-${runTag}` },
			'127.0.0.1',
			whPort
		)
		const badSigRejected = badWhRes.status === 401 || badWhRes.status === 403

		// Fire 12 REAL signed HMAC-SHA256 webhook payloads simulating incoming code-change requests & tickets across multiple lanes!
		const whPayloads = Array.from({ length: 12 }, (_, k) => ({
			pr_id: `PR-${runTag}-${k + 1}`,
			repo: ['incident-ticketing', 'billing-ledger', 'flag-engine', 'webhook-triage'][k % 4],
			author: ['pop-os', 'aws-node-1', 'ai-server'][k % 3],
			severity: k % 3 === 0 ? 'p0' : k % 3 === 1 ? 'p1' : 'p2',
			lane: ['p0-incident', 'code-review', 'ticket-triage', 'billing-sync'][k % 4],
			summary: `Mocked code change request #${k + 1} requiring transform, queue routing & aws-node-2 code review`
		}))
		let whAccepted = 0
		for (let k = 0; k < whPayloads.length; k++) {
			const raw = Buffer.from(JSON.stringify(whPayloads[k]))
			const sig = 'sha256=' + crypto.createHmac('sha256', whSecretVal).update(raw).digest('hex')
			const r = await httpReq(
				'POST',
				`/webhooks/${whSlug}`,
				raw,
				{
					'Content-Type': 'application/json',
					'X-Hub-Signature-256': sig,
					'X-GitHub-Delivery': `deliv-${runTag}-${k}`
				},
				'127.0.0.1',
				whPort
			)
			if (r.status === 200 || r.status === 202) whAccepted += 1
		}

		// 3) Push 200 additional multi-lane fake ticketing jobs (<10ms SLA!) + pull/heartbeat/nack->DLQ->replay/ack + forward transformed callbacks to live outbound webhook receiver!
		const ticketLanes = ['p0-incident', 'code-review', 'ticket-triage', 'billing-sync', 'webhook-ingest']
		const qPushLat = []
		for (let b = 0; b < 200; b += 40) {
			const rs = await Promise.all(
				Array.from({ length: 40 }, (_, k) =>
					localRpc.call('queue.push', {
						queue: qTickets,
						job_type: 'ticket.item',
						lane: ticketLanes[(b + k) % ticketLanes.length],
						payload: {
							ticket_id: `QTCK-${runTag}-${b + k}`,
							from_node: hosts[(b + k) % hosts.length].name,
							target_lane: ticketLanes[(b + k) % ticketLanes.length],
							priority: (b + k) % 3
						}
					})
				)
			)
			for (const r of rs) qPushLat.push(r._ms)
		}

		// Pull & process all jobs from qTickets (including transformed seeded API jobs + HMAC webhook jobs + multi-lane tickets!)
		// Forward the 12 webhook-ingested PR jobs to our live Outbound Webhook Receiver service (`127.0.0.1:cbPort/webhook/receive`)!
		let totalPulledAcked = 0
		let transformedVerified = 0
		let heartbeatsOk = 0
		let dlqReplayed = false
		const qPullLat = []
		for (let round = 0; round < 20; round++) {
			const pulls = await Promise.all(
				Array.from({ length: 16 }, (_, k) =>
					localRpc.call('queue.pull', { queue: qTickets, worker_id: `ent-worker-${k}`, lease_ms: 20000, limit: 1 })
				)
			)
			let gotAny = false
			await Promise.all(
				pulls.map(async (pr, k) => {
					qPullLat.push(pr._ms)
					const j = pr.result?.job || pr.result?.jobs?.[0]
					if (!j?.job_id) return
					gotAny = true
					if (round === 0 && k < 5) {
						const hb = await localRpc.call('queue.heartbeat', { job_id: j.job_id, worker_id: j.leased_by || `ent-worker-${k}`, lease_token: j.lease_token, extend_ms: 10000 })
						if (!hb.error) heartbeatsOk += 1
					}
					// Exercise nack -> DLQ -> replay once
					if (round === 0 && k === 15 && !dlqReplayed) {
						await localRpc.call('queue.nack', { job_id: j.job_id, worker_id: j.leased_by || `ent-worker-${k}`, lease_token: j.lease_token, error: 'simulated transient failure', dead: true })
						const rp = await localRpc.call('queue.dlq.replay', { queue: qTickets, limit: 5 })
						if (!rp.error) dlqReplayed = true
						return
					}
					const payload = j.payload || {}
					if (payload.ticket_id || payload.pr_id) transformedVerified += 1
					// Forward PR webhook jobs to the live outbound callback receiver service!
					if (payload.pr_id) {
						await httpReq(
							'POST',
							'/webhook/receive',
							Buffer.from(JSON.stringify({ event: 'code_review_dispatched', run_tag: runTag, job_id: j.job_id, payload })),
							{ 'Content-Type': 'application/json', 'X-Lattice-Run': runTag },
							'127.0.0.1',
							liveServers.cbPort
						)
					}
					const ak = await localRpc.call('queue.ack', {
						job_id: j.job_id,
						worker_id: j.leased_by || `ent-worker-${k}`,
						lease_token: j.lease_token,
						result: { processed: true }
					})
					if (!ak.error) totalPulledAcked += 1
				})
			)
			if (!gotAny) break
		}

		// Check live outbound callback receiver got all 12 transformed PR webhooks!
		const cbCheck = await httpReq('GET', '/webhook/received', null, {}, '127.0.0.1', liveServers.cbPort)
		const outboundCallbacksReceived = cbCheck.json?.count || 0

		// Verify declarative `flow.apply` + `adapter.list` <10ms SLA
		const flowName = `ent-flow-${runTag}`
		const flowQName = `ent-flow-q-${runTag}`
		const flowYaml = `name: ${flowName}\ndescription: Enterprise swarm declarative flow\nqueues:\n  - name: ${flowQName}\n    max_depth: 500\n    default_ttl_ms: 120000\n`
		const flowRes = await localRpc.call('flow.apply', {
			manifest_yaml: flowYaml,
			dry_run: false
		})
		if (!flowRes.error) { createdFlows.push(flowName); createdQueues.push(flowQName) }
		const adListRes = await localRpc.call('adapter.list', {})

		const qPushSla = stats(qPushLat)
		const expectedMinJobs = 200 + whAccepted + (adapterEnqueued > 0 ? adapterEnqueued : 0)
		record(
			'E4',
			`Seeded Live API -> Adapter -> Transform -> Real HMAC Webhook -> Multi-Lane Ticketing Queue -> Outbound Callback (local <10ms SLA)`,
			!adCr.error &&
				!adCall.error &&
				adapterEnqueued >= 1 &&
				!whCr.error &&
				badSigRejected &&
				whAccepted === 12 &&
				outboundCallbacksReceived === 12 &&
				totalPulledAcked >= expectedMinJobs - 1 &&
				transformedVerified >= 200 &&
				heartbeatsOk === 5 &&
				dlqReplayed &&
				qPushSla.p95 < 10 &&
				whStatus._ms < 10 &&
				adListRes._ms < 10,
			{
				adapter_enqueued: adapterEnqueued,
				adapter_err: adCr.error?.message || adCall.error?.message || null,
				webhook_err: whCr.error?.message || null,
				flow_err: flowRes.error?.message || null,
				bad_hmac_rejected: `${badWhRes.status} (${badSigRejected})`,
				hmac_webhooks_accepted: `${whAccepted}/12`,
				outbound_callbacks_received: `${outboundCallbacksReceived}/12`,
				jobs_acked: `${totalPulledAcked}/${expectedMinJobs}`,
				transformed_verified: transformedVerified,
				heartbeats: `${heartbeatsOk}/5`,
				dlq_replayed: dlqReplayed,
				q_push_p95_ms: qPushSla.p95,
				q_pull_p95_ms: stats(qPullLat).p95,
				wh_status_ms: Number(whStatus._ms.toFixed(2)),
				adapter_list_ms: Number(adListRes._ms.toFixed(2)),
				flow_applied: !flowRes.error,
				elapsed_ms: Math.round(performance.now() - tPipe)
			}
		)

		// ── E7: Launch ALL 68 REAL INTERACTIVE OPENCODE AGENTS (17 per Host x 4 Hosts!) ──
		// Each node's 17 agents work on complex realistic systems, use MCP tools (whoami, list_teammates,
		// dag_create, dag_batch, send_message, check_inbox, pane_open/pane_run/pane_read/pane_close across
		// designated offload machines!), ping aws-node-2 for code review, AND bubble any missing MCP tool
		// requests up to their controller on lane `tooling-wishlist`!
		const tOcLaunch = performance.now()
		const byHostOc = new Map()
		for (const oc of opencodePanes) {
			if (!byHostOc.has(oc.host.id)) byHostOc.set(oc.host.id, [])
			byHostOc.get(oc.host.id).push(oc)
		}

		await Promise.all(
			[...byHostOc.values()].map(async (hostList) => {
				for (let idx = 0; idx < hostList.length; idx++) {
					const oc = hostList[idx]
					const ctrlRole = oc.host.name === 'aws-node-2' ? 'review-dispatcher' : 'controller'
					const peer = hostList[(idx + 1) % hostList.length]
					const modFile = `${projectDir}/${oc.host.name}-${oc.role}.py`

					// Complex role-specific multi-step missions!
					// First 4 builders on ai-server offload code review panels directly onto `aws-node-2` (Dedicated Code Review Node!)
					// and offload build verification onto `aws-node-1`!
					const isRemoteReviewTrigger = oc.host.isLocal && idx >= 1 && idx <= 4
					const isRemoteBuildOffload = oc.host.isLocal && idx >= 5 && idx <= 7
					const revPaneName = `rev-${oc.role}-${runTag}`
					const bldPaneName = `bld-${oc.role}-${runTag}`

					const toolReqPath = oc.host.isLocal
						? '/home/jacksonjray/services/projects/personal/github/lattice/tool_request.json'
						: '/tmp/lattice-tool-requests/tool_request.json'
					const toolReqHint =
						`Whenever you hit CLI/MCP friction or wish Lattice CLI/MCP had a tool/flag to make your job easier, append a JSON line to ${toolReqPath}.jsonl with {"tool_name":"...","category":"cli|mcp","issue":"...","proposed_cli_or_mcp":"...","agent":"${oc.role}","host":"${oc.host.name}"} AND send a concise "MISSING_TOOL_REQUEST: <tool_name> - <why>" to "${ctrlRole}" on lane "tooling-wishlist".`

					let missionSteps
					if (oc.role === 'review-dispatcher' && oc.host.name === 'aws-node-2') {
						missionSteps =
							`You are the Dedicated Code Review Dispatcher ('review-dispatcher') on aws-node-2. ` +
							`1) Call whoami(name="review-dispatcher") and list_teammates. ` +
							`2) Call dag_create(name="review-dispatch-${runTag}", nodes="intake:Intake,assign:Assign>intake,audit:Audit>assign,verdict:Verdict>audit") and step all 4 via dag_batch. ` +
							`3) Check inbox (check_inbox), write a code-review rubric & static analyzer script at ${modFile} (verifying AST/security checks & printing "REVIEW_DISPATCHER_READY ${runTag}"), run it in a spawned worker pane "rev-engine-${runTag}" via pane_open/pane_run/pane_read/pane_close. ` +
							`4) Send a status ping to "sec-reviewer" on lane "code-review". ${toolReqHint}`
					} else if (isRemoteReviewTrigger) {
						missionSteps =
							`You are engineer '${oc.role}' on hub 'ai-server' building a production service module (ticketing/webhook/billing/flags) at ${modFile}. ` +
							`1) Call whoami(name="${oc.role}"), list_teammates, and machines_list. ` +
							`2) Call dag_create(name="ent-${oc.role}-${runTag}", nodes="spec:Spec,code:Code>spec,test:Test>code,review:RemoteReview>test,ship:Ship>review") and step all 5 via dag_batch. ` +
							`3) Write and test a complex Python module with unit tests at ${modFile} (printing "ENT_BUILD_PASS ${oc.role}"). ` +
							`4) OFFLOAD CODE REVIEW to the dedicated Code Review Node ('aws-node-2'): spawn review pane "${revPaneName}" on "aws-node-2" via pane_open(name="${revPaneName}", machine="aws-node-2", program="/bin/sh"), run a static/security review check via pane_run(target="${revPaneName}", machine="aws-node-2"), read back the verdict via pane_read(target="${revPaneName}", machine="aws-node-2"), and close it cleanly via pane_close(target="${revPaneName}", machine="aws-node-2"). ` +
							`5) Send your build+review summary to "${peer.role}" on lane "code-review", call check_inbox once. ${toolReqHint}`
					} else if (isRemoteBuildOffload) {
						missionSteps =
							`You are engineer '${oc.role}' on hub 'ai-server' building a data-transform & ticketing pipeline module at ${modFile}. ` +
							`1) Call whoami(name="${oc.role}"), list_teammates, and machines_list. ` +
							`2) Call dag_create(name="ent-${oc.role}-${runTag}", nodes="spec:Spec,build:OffloadBuild>spec,verify:Verify>build,ship:Ship>verify") and step all 4 via dag_batch. ` +
							`3) OFFLOAD BUILD+TEST to 'aws-node-1': spawn pane "${bldPaneName}" on "aws-node-1" via pane_open(name="${bldPaneName}", machine="aws-node-1", program="/bin/sh"), write+test a Python transform & queue-validation script at ${modFile} via pane_run(target="${bldPaneName}", machine="aws-node-1"), read back output via pane_read(target="${bldPaneName}", machine="aws-node-1"), and close it via pane_close. Also write ${modFile} locally. ` +
							`4) Send result to "${peer.role}" on lane "ticket-triage", call check_inbox once. ${toolReqHint}`
					} else if (oc.host.name === 'aws-node-2') {
						missionSteps =
							`You are specialist code reviewer '${oc.role}' on dedicated Code Review Node 'aws-node-2'. ` +
							`1) Call whoami(name="${oc.role}") and list_teammates. ` +
							`2) Call dag_create(name="rev-${oc.role}-${runTag}", nodes="intake:Intake,scan:Scan>intake,verdict:Verdict>scan") and step all 3 via dag_batch. ` +
							`3) Write and run a Python code-review checker module at ${modFile} (checking real invariants/assertions and printing "REVIEW_PASS ${oc.role}"). ` +
							`4) Send your review readiness & findings to "${ctrlRole}" on lane "code-review", call check_inbox once. ${toolReqHint}`
					} else {
						missionSteps =
							`You are engineer '${oc.role}' on node '${oc.host.name}' (${oc.host.role}) building part of a distributed ticketing, webhook, and data-transform platform at ${modFile}. ` +
							`1) Call whoami(name="${oc.role}") and list_teammates. ` +
							`2) Call dag_create(name="ent-${oc.host.name}-${oc.role}-${runTag}", nodes="spec:Spec,code:Code>spec,test:Test>code,ship:Ship>test") and step all 4 via dag_batch. ` +
							`3) Write and run a real Python service/test module at ${modFile} (with dataclasses, state machine or payload transform, and unittest assertions printing "ENT_BUILD_PASS ${oc.host.name} ${oc.role}"). ` +
							`4) Read your peer "${peer.role}"'s live session non-disruptively via pane_read(target="oc-${peer.role}", lines=40) to grab context, send your status to "${peer.role}" on lane "${idx % 2 === 0 ? 'ticket-triage' : 'code-review'}", call check_inbox once. ${toolReqHint}`
					}

					const ocCfg = oc.host.isLocal
						? {
								model: MODEL,
								mcp: {
									browsermcp: { enabled: false },
									'chrome-devtools': { enabled: false },
									cloudflare: { enabled: false },
									mem0: { enabled: false },
									osv: { enabled: false },
									resend: { enabled: false },
									svelte: { enabled: false }
								}
							}
						: { model: MODEL }
					const cmd =
						`export PATH="$HOME/.local/bin:/usr/local/bin:$PATH"; ` +
						`OPENCODE_CONFIG_CONTENT=${shQuote(JSON.stringify(ocCfg))} ` +
						`opencode --auto --prompt ${shQuote(missionSteps)}`
					await hostRpc(oc.host.id, 'session.pane.run', { target: oc.seat, command: cmd })
					if (idx + 1 < hostList.length) await sleep(oc.host.isLocal ? 320 : 550)
				}
			})
		)

		// ── E2 Audit: Check ALL 4 Live Seat Orchestrators (16 Sandboxed OpenCode Seats!) ──
		await sleep(6000)
		let orchErrors = []
		let nonOpencodeSeats = []
		let seatStates = {}
		await Promise.all(
			activeOrchRuns.map(async (ar) => {
				const sl = await hostRpc(ar.machineId, 'seat.list', { run_id: ar.runId })
				for (const s of sl.result?.seats || []) {
					const st = String(s.status || s.state || 'unknown')
					const hn = String(s.harness || s.active_harness || '').toLowerCase()
					seatStates[st] = (seatStates[st] || 0) + 1
					if (hn && hn !== 'opencode') nonOpencodeSeats.push(`${ar.machineName}/${s.role}:${hn}`)
					const errStr = String(s.error || s.last_error || '')
					if (st === 'error' || st === 'crashed' || /bwrap|Permission denied|Operation not permitted/i.test(errStr)) {
						orchErrors.push(`${ar.machineName}/${s.role}:${st}:${errStr.slice(0, 90)}`)
					}
				}
			})
		)
		const localOrchMs = orchStartRes.find((x) => x.host === hosts[0].name)?.ms ?? 999
		const totalOrchSeats = orchStartRes.reduce((a, b) => a + b.seats, 0)
		record(
			'E2',
			`4 Concurrent Live Seat Orchestrators (1/Node = ${totalOrchSeats} Sandboxed OpenCode Seats, 0 Errors, local <10ms SLA)`,
			activeOrchRuns.length === 4 && totalOrchSeats >= 16 && orchErrors.length === 0 && nonOpencodeSeats.length === 0 && localOrchMs < 10,
			{
				runs_active: `${activeOrchRuns.length}/4`,
				total_live_seats: totalOrchSeats,
				seat_states: seatStates,
				sandbox_or_crash_errors: orchErrors.length,
				non_opencode_seats: nonOpencodeSeats.length,
				local_start_ms: localOrchMs
			}
		)

		// ── E5: Dedicated Code Review Node (aws-node-2) Panel Scheduling + Build Offload (aws-node-1) + Dual 4-Box Build->Review->Sign Chains ──
		{
			const tOff = performance.now()
			// Ping review-dispatcher@aws-node-2 from ai-server to schedule 3 dynamic code-review panels ON aws-node-2!
			const dispPane = opencodePanes.find((p) => p.host.name === 'aws-node-2' && p.role === 'review-dispatcher')
			const pingRes = await localRpc.call('msg.send', {
				from_seat: opencodePanes.find((p) => p.host.isLocal)?.seat || 'control',
				to_target: `${dispPane?.seat || 'oc-review-dispatcher'}@aws-node-2`,
				lane: 'code-review',
				text: `SCHEDULE_REVIEW_PANEL run=${runTag} repos=incident-ticketing,billing-ledger,flag-engine`,
				delivery_mode: 'mailbox'
			})
			// Dynamically spawn 3 review panel panes on aws-node-2 & 2 build offload panes on aws-node-1, run real code checks, read back, and close!
			const panelResults = await Promise.all([
				...[0, 1, 2].map(async (k) => {
					const op = await hostRpc(reviewNode.id, 'session.pane.open', { name: `review-panel-${k}-${runTag}`, program: '/bin/sh', cwd: '/tmp' })
					const sid = op.result?.seat_id
					if (!sid) return false
					openedExtraRemotePanes.push({ machineId: reviewNode.id, seat: sid })
					await hostRpc(reviewNode.id, 'session.pane.run', {
						target: sid,
						command: `python3 -c 'import hashlib; print("REVIEW_VERDICT_APPROVE_${runTag}_${k}", hashlib.sha256(b"pr-${k}").hexdigest()[:12])'`
					})
					await sleep(500)
					const rd = await hostRpc(reviewNode.id, 'session.pane.read', { target: sid, lines: 30 })
					await hostRpc(reviewNode.id, 'session.pane.close', { target: sid })
					return (rd.result?.text || '').includes(`REVIEW_VERDICT_APPROVE_${runTag}_${k}`)
				}),
				...[0, 1].map(async (k) => {
					const op = await hostRpc(buildNode.id, 'session.pane.open', { name: `build-offload-${k}-${runTag}`, program: '/bin/sh', cwd: '/tmp' })
					const sid = op.result?.seat_id
					if (!sid) return false
					openedExtraRemotePanes.push({ machineId: buildNode.id, seat: sid })
					await hostRpc(buildNode.id, 'session.pane.run', {
						target: sid,
						command: `python3 -c 'assert sum(range(100))==4950; print("BUILD_OFFLOAD_OK_${runTag}_${k}")'`
					})
					await sleep(500)
					const rd = await hostRpc(buildNode.id, 'session.pane.read', { target: sid, lines: 30 })
					await hostRpc(buildNode.id, 'session.pane.close', { target: sid })
					return (rd.result?.text || '').includes(`BUILD_OFFLOAD_OK_${runTag}_${k}`)
				})
			])
			const panelsOk = panelResults.filter(Boolean).length

			// Also live-verify ALL 8 brand-new agent-requested pure-Rust MCP/daemon tools!
			// 1) Cross-machine direct file upload (`fs.write_file` -> `aws-node-2`!)
			const remoteUploadPath = `/tmp/lattice-upload-${runTag}.py`
			const upRes = await localRpc.call('fs.write_file', {
				machine: 'aws-node-2',
				path: remoteUploadPath,
				content: `import unittest\nclass T(unittest.TestCase):\n    def test_upload(self): self.assertEqual(6*7, 42)\nif __name__ == '__main__': unittest.main()\n`
			})
			// 2) Headless remote `code.exec` unittest on `aws-node-2` against that uploaded file!
			const execRes = await localRpc.call('code.exec', {
				machine: 'aws-node-2',
				script_path: remoteUploadPath
			})
			// 3) `service.probe` against our live seeded HTTP API `/api/health`
			const probeRes = await localRpc.call('service.probe', {
				url: `http://127.0.0.1:${liveServers.apiPort}/api/health`,
				timeout_ms: 3000
			})
			// 4) `benchmark.run` with auto-attachment to a live DAG node (`dag.artifact_attach`) + `dag.ready` + `dag.path` + `dag.delete`
			const bmDag = await localRpc.call('dag.create', { name: `bm-dag-${runTag}`, nodes: 'run:Bench,done:Done>run' })
			const bmDagId = bmDag.result?.dag_id
			const bmRes = await localRpc.call('benchmark.run', {
				command: 'true',
				iterations: 3,
				attach_dag_id: bmDagId,
				attach_node_id: 'run'
			})
			const dagReadyRes = await localRpc.call('dag.ready', { dag_id: bmDagId })
			const dagPathRes = await localRpc.call('dag.path', { dag_id: bmDagId })
			const dagInspectRes = await localRpc.call('dag.inspect', { dag_id: bmDagId, node_id: 'run' })
			const dagExportRes = await localRpc.call('dag.export', { dag_id: bmDagId, format: 'mermaid' })
			const dagDelRes = await localRpc.call('dag.delete', { dag_id: bmDagId })
			const diffRes = await localRpc.call('code.diff', {
				path_a: '/etc/hostname',
				path_b: '/etc/hostname'
			})
			// 5) `msg.broadcast` fan-out across local hub workspace (pass exact wsId so there is zero name collision!)
			const firstLocalWsId = createdWorkspaces.find((w) => w.machineId === 'local')?.wsId || `E${LOOP_NUM}-hub-ctrl`
			const bcastRes = await localRpc.call('msg.broadcast', {
				from_seat: opencodePanes.find((p) => p.host.isLocal)?.seat || 'control',
				workspace: firstLocalWsId,
				lane: 'code-review',
				message: `BROADCAST_SYNC_${runTag}: all new agent-requested MCP tools online`
			})
			// 6) `agent.read` alias parity check (<10ms!)
			const firstLocalOc = opencodePanes.find((p) => p.host.isLocal)
			const agReadRes = firstLocalOc
				? await localRpc.call('agent.read', { target: firstLocalOc.seat, lines: 20 })
				: { error: { message: 'none' }, _ms: 999 }
			const newToolsOk =
				Boolean(upRes.result?.ok) &&
				Boolean(execRes.result?.ok) &&
				execRes.result?.tests_passed === 1 &&
				Boolean(probeRes.result?.ok) &&
				probeRes.result?.status_code === 200 &&
				Boolean(bmRes.result?.ok) &&
				Boolean(bmRes.result?.attached_to?.ok) &&
				Boolean(dagReadyRes.result?.ok) &&
				Boolean(dagPathRes.result?.ok) &&
				Boolean(dagInspectRes.result?.node) &&
				(dagInspectRes.result?.node?.artifacts || []).length >= 1 &&
				String(dagExportRes.result?.mermaid || '').includes('flowchart') &&
				Boolean(dagDelRes.result?.deleted) &&
				Boolean(diffRes.result?.ok) &&
				Boolean(diffRes.result?.identical) &&
				(bcastRes.result?.sent || 0) >= 3 &&
				!agReadRes.error &&
				agReadRes._ms < 10

			record(
				'E5',
				`Dedicated Code Review Node (aws-node-2) + Build Offload (aws-node-1) + All New Agent-Requested MCP Tools`,
				!pingRes.error && panelsOk === 5 && newToolsOk,
				{
					review_dispatcher_ping_ok: !pingRes.error,
					review_and_build_panels_ok: `${panelsOk}/5`,
					remote_upload_sha256_ok: Boolean(upRes.result?.sha256),
					remote_code_exec_tests_passed: execRes.result?.tests_passed ?? null,
					service_probe_status: probeRes.result?.status_code ?? 0,
					benchmark_p50_ms: bmRes.result?.p50_ms ?? null,
					dag_artifact_attached: Boolean(bmRes.result?.attached_to?.ok),
					dag_inspect_export_ok: `${Boolean(dagInspectRes.result?.node)}/${String(dagExportRes.result?.mermaid || '').includes('flowchart')}`,
					dag_ready_path_delete: `${Boolean(dagReadyRes.result?.ok)}/${Boolean(dagPathRes.result?.ok)}/${Boolean(dagDelRes.result?.deleted)}`,
					code_diff_ok: Boolean(diffRes.result?.ok && diffRes.result?.identical),
					broadcast_sent: bcastRes.result?.sent || 0,
					agent_read_alias_ms: Number((agReadRes._ms || 0).toFixed(2)),
					elapsed_ms: Math.round(performance.now() - tOff)
				}
			)
		}

		// ── E6: Zero-Drop Multi-Lane Cross-Machine Messaging Storm + Hot Fan-In + Bidirectional Reply (<10ms local SLA!) ──
		const localMsgLat = []
		const remoteMsgLat = []
		let msgOk = 0
		let msgFail = 0
		const msgLanes = ['code-review', 'ticket-triage', 'p0-incident', 'billing-sync', 'webhook-ingest', 'tooling-wishlist']
		for (let r = 0; r < 6; r++) {
			const batch = opencodePanes.slice(0, 40).map((src, i) => {
				const dst = opencodePanes[(i + r + 17) % opencodePanes.length]
				return {
					src,
					dst,
					toTarget: dst.host.isLocal ? dst.seat : `${dst.seat}@${dst.host.name}`,
					lane: msgLanes[(i + r) % msgLanes.length],
					i
				}
			})
			const locB = batch.filter((x) => x.dst.host.isLocal)
			const remB = batch.filter((x) => !x.dst.host.isLocal)
			const [locRs, remRs] = await Promise.all([
				Promise.all(locB.map((x) => localRpc.call('msg.send', { from_seat: x.src.seat, to_target: x.toTarget, lane: x.lane, text: `ENT_MSG_${runTag}_R${r}_${x.i}`, delivery_mode: 'mailbox' }))),
				Promise.all(remB.map((x) => localRpc.call('msg.send', { from_seat: x.src.seat, to_target: x.toTarget, lane: x.lane, text: `ENT_MSG_${runTag}_R${r}_${x.i}`, delivery_mode: 'mailbox' })))
			])
			for (const res of locRs) { localMsgLat.push(res._ms); if (!res.error) msgOk += 1; else msgFail += 1 }
			for (const res of remRs) { remoteMsgLat.push(res._ms); if (!res.error) msgOk += 1; else msgFail += 1 }
		}
		// Hot fan-in: 24 simultaneous senders targeting ONE local seat + exact inbox count proof!
		const hotTarget = workerPanes.find((w) => w.host.isLocal)
		let hotInboxCount = 0
		if (hotTarget) {
			const fanRs = await Promise.all(
				Array.from({ length: 24 }, (_, k) =>
					localRpc.call('msg.send', {
						from_seat: opencodePanes[k % opencodePanes.length].seat,
						to_target: hotTarget.seat,
						lane: msgLanes[k % 4],
						text: `HOT_ENT_${runTag}_${k}`,
						delivery_mode: 'mailbox'
					})
				)
			)
			for (const r of fanRs) localMsgLat.push(r._ms)
			const ib = await localRpc.call('msg.inbox', { target: hotTarget.seat, limit: 100 })
			hotInboxCount = (ib.result?.messages || []).filter((m) => String(m.text || '').startsWith(`HOT_ENT_${runTag}_`)).length
		}
		const locMsgSla = stats(localMsgLat)

		// ── E7: Wait for the 68 Interactive OpenCode Agents Across ALL 4 Hosts to Build Modules, Message Peers & Bubble Missing-Tool Requests! ──
		const ocDeadline = Date.now() + 180_000
		const ocAlive = new Map()
		let builtByHost = {}
		const scanBuilt = async () => {
			const res = {}
			await Promise.all(
				hosts.map(async (h) => {
					const listUrl = h.isLocal
						? `/api/fs/list?path=${encodeURIComponent(projectDir)}`
						: `/api/machines/${encodeURIComponent(h.id)}/api/fs/list?path=${encodeURIComponent(projectDir)}`
					const r = await httpReq('GET', listUrl).catch(() => ({ json: null }))
					const entries = r.json?.entries || r.json?.items || []
					res[h.name] = entries.filter((e) => String(e.name || '').endsWith('.py')).map((e) => e.name)
				})
			)
			builtByHost = res
			return Object.values(res).reduce((a, b) => a + b.length, 0)
		}

		// Sample & verify OpenCode TUIs live across all 4 hosts while they work
		while (Date.now() < ocDeadline) {
			const curBuilt = await scanBuilt()
			const curHostsBuilt = Object.values(builtByHost).filter((f) => f.length > 0).length
			await Promise.all(
				opencodePanes.map(async (oc) => {
					if (ocAlive.get(oc.seat)) return
					const rd = await hostRpc(oc.host.id, 'session.pane.read', { target: oc.seat, lines: 80 })
					const txt = rd.result?.text || ''
					if (/subq-savant|opencode|whoami|list_teammates|dag_batch|Ask anything|Build|Ctrl\+|ENT_BUILD_PASS|REVIEW_/i.test(txt)) {
						ocAlive.set(oc.seat, oc.host.name)
					}
				})
			)
			const hostsLive = new Set(ocAlive.values()).size
			if (curBuilt >= 44 && curHostsBuilt === 4 && hostsLive === 4 && ocAlive.size >= Math.floor(opencodePanes.length * 0.9)) break
			await sleep(4000)
		}
		await scanBuilt()
		const totalBuilt = Object.values(builtByHost).reduce((a, b) => a + b.length, 0)
		const hostsWithCode = Object.values(builtByHost).filter((f) => f.length > 0).length
		const hostsWithOcLive = [...new Set(ocAlive.values())]

		// Collect ALL Agent "Missing Tools Wishlist" messages bubbled up to controllers on ALL 4 hosts!
		const wishlistItems = []
		await Promise.all(
			hosts.map(async (h) => {
				const ctrlName = h.name === 'aws-node-2' ? 'review-dispatcher' : 'controller'
				const ctrlPane = opencodePanes.find((p) => p.host.id === h.id && p.role === ctrlName)
				const targetsToCheck = [ctrlPane?.seat, ...opencodePanes.filter((p) => p.host.id === h.id).slice(0, 3).map((p) => p.seat)].filter(Boolean)
				const seenMsgIds = new Set()
				for (const tgt of targetsToCheck) {
					const ib = await hostRpc(h.id, 'msg.inbox', { target: tgt, lane: 'tooling-wishlist', limit: 100 })
					for (const m of ib.result?.messages || []) {
						if (seenMsgIds.has(m.msg_id)) continue
						seenMsgIds.add(m.msg_id)
						wishlistItems.push({
							loop: LOOP_NUM,
							host: h.name,
							from: m.from_name || m.from_seat,
							to: m.to_name || m.to_seat,
							text: String(m.text || '').slice(0, 400)
						})
					}
				}
			})
		)
		if (WISHLIST_OUT) {
			fs.writeFileSync(WISHLIST_OUT, JSON.stringify({ loop: LOOP_NUM, run_tag: runTag, count: wishlistItems.length, items: wishlistItems }, null, 2))
		}
		// Merge structured tool_request.json.jsonl + controller wishlist messages into unified repo `tool_request.json`!
		try {
			const repoToolReq = '/home/jacksonjray/services/projects/personal/github/lattice/tool_request.json'
			const doc = fs.existsSync(repoToolReq) ? JSON.parse(fs.readFileSync(repoToolReq, 'utf8')) : { schema: 'lattice.tool_requests/v1', requests: [] }
			const byTool = new Map((doc.requests || []).map((r) => [String(r.tool_name || '').toLowerCase(), r]))
			const addReq = (toolName, category, issue, proposed, agent, host) => {
				const key = String(toolName || '').trim().toLowerCase().replace(/[^a-z0-9._-]+/g, '_')
				if (!key || key.length < 2) return
				const cur = byTool.get(key)
				if (cur) {
					cur.votes = (cur.votes || 1) + 1
					if (host && !(cur.hosts || []).includes(host)) cur.hosts = [...(cur.hosts || []), host]
					if (agent && !(cur.agents || []).includes(agent) && (cur.agents || []).length < 12) cur.agents = [...(cur.agents || []), agent]
					if (issue && issue.length > (cur.issue || '').length && issue.length <= 360) cur.issue = issue
				} else {
					byTool.set(key, {
						tool_name: key,
						category: category || 'cli|mcp',
						votes: 1,
						issue: String(issue || '').slice(0, 360),
						proposed_cli_or_mcp: String(proposed || '').slice(0, 240),
						hosts: host ? [host] : [],
						agents: agent ? [agent] : [],
						first_seen_loop: LOOP_NUM
					})
				}
			}
			// 1) Parse local JSONL lines written directly by agents
			const localJsonl = `${repoToolReq}.jsonl`
			if (fs.existsSync(localJsonl)) {
				for (const line of fs.readFileSync(localJsonl, 'utf8').split('\n')) {
					if (!line.trim()) continue
					try {
						const obj = JSON.parse(line)
						addReq(obj.tool_name, obj.category, obj.issue || obj.why, obj.proposed_cli_or_mcp || obj.proposed, obj.agent, obj.host || 'ai-server')
					} catch {}
				}
				try { fs.unlinkSync(localJsonl) } catch {}
			}
			// 2) Fetch remote `/tmp/lattice-tool-requests/tool_request.json.jsonl` via `/api/machines/:id/api/fs/read`
			for (const h of hosts.filter((x) => !x.isLocal)) {
				const r = await httpReq('GET', `/api/machines/${encodeURIComponent(h.id)}/api/fs/read?path=${encodeURIComponent('/tmp/lattice-tool-requests/tool_request.json.jsonl')}`).catch(() => ({ status: 0 }))
				const rawTxt = r.json?.content || (r.status === 200 ? r.buf.toString('utf8') : '')
				for (const line of String(rawTxt || '').split('\n')) {
					if (!line.trim()) continue
					try {
						const obj = JSON.parse(line)
						addReq(obj.tool_name, obj.category, obj.issue || obj.why, obj.proposed_cli_or_mcp || obj.proposed, obj.agent, obj.host || h.name)
					} catch {}
				}
			}
			// 3) Also fold controller `tooling-wishlist` messages
			for (const w of wishlistItems) {
				const m = String(w.text || '').match(/MISSING_TOOL_REQUEST:\s*([a-zA-Z0-9_.:-]+)\s*[-:—]\s*(.+)/i)
				if (m) addReq(m[1], 'mcp', m[2], '', w.from, w.host)
			}
			doc.updated_at = new Date().toISOString()
			doc.requests = [...byTool.values()].sort((a, b) => (b.votes || 0) - (a.votes || 0))
			fs.writeFileSync(repoToolReq, JSON.stringify(doc, null, 2) + '\n')
		} catch {}

		record(
			'E6',
			`Zero-Drop Multi-Lane Messaging + Hot Fan-In + Agent Missing-Tools Wishlist Bubbled to Controllers (local <10ms SLA)`,
			msgFail === 0 && msgOk === 240 && hotInboxCount === 24 && locMsgSla.p95 < 10 && wishlistItems.length >= 4,
			{
				cross_mesh_msgs: `${msgOk}/240 (failed=${msgFail})`,
				hot_fanin_inbox: `${hotInboxCount}/24`,
				local_msg_p95_ms: locMsgSla.p95,
				remote_msg_p50_ms: stats(remoteMsgLat).p50,
				wishlist_requests_bubbled: wishlistItems.length,
				wishlist_samples: wishlistItems.slice(0, 4).map((w) => `[${w.host}/${w.from}] ${w.text.slice(0, 110)}`)
			}
		)

		record(
			'E7',
			`${opencodePanes.length} Interactive OpenCode Agents (17/Node) Building Complex Systems Across ALL 4 Hosts`,
			ocAlive.size >= Math.floor(opencodePanes.length * 0.85) && hostsWithOcLive.length === 4 && totalBuilt >= 28 && hostsWithCode === 4,
			{
				opencode_tui_live: `${ocAlive.size}/${opencodePanes.length}`,
				hosts_with_opencode_live: hostsWithOcLive,
				real_modules_built: totalBuilt,
				hosts_with_built_code: `${hostsWithCode}/4`,
				built_counts_by_host: Object.fromEntries(Object.entries(builtByHost).map(([k, v]) => [k, v.length])),
				elapsed_ms: Math.round(performance.now() - tOcLaunch)
			}
		)

		// ── E8: FULL 4-HOST LIVE MCP TOOL-TRACE ERROR AUDIT (BEFORE CLEANUP!) ──
		const toolBreakdownAll = {}
		const toolErrorsAll = []
		await Promise.all(
			hosts.map(async (h) => {
				const tr = await hostRpc(h.id, 'trace.list', { kind: 'tool', limit: 1500 })
				for (const t of tr.result?.traces || []) {
					const name = String(t.name || '')
					if (!name.startsWith('tool.team_') && !String(t.attributes?.['gen_ai.tool.name'] || '').startsWith('team_')) continue
					if (String(t.started_at || '') < runStartIso) continue
					const toolKey = name.startsWith('tool.team_') ? name : `tool.${t.attributes?.['gen_ai.tool.name']}`
					const bk = `${toolKey}|${t.status}`
					toolBreakdownAll[bk] = (toolBreakdownAll[bk] || 0) + 1
					if (t.status !== 'ok') {
						toolErrorsAll.push({
							host: h.name,
							tool: toolKey,
							to: t.attributes?.tool_input?.to || t.attributes?.tool_input?.target || null,
							err: String(t.attributes?.tool_output || t.attributes?.error || '').slice(0, 180)
						})
					}
				}
			})
		)
		const criticalTargetingErrs = toolErrorsAll.filter((e) => {
			if (['tool.team_send_message', 'tool.team_check_inbox'].includes(e.tool)) return true
			if (e.tool === 'tool.team_dag_batch') {
				// Expected DAG invariant rejection when an LLM tries to start a node before its dependency passes is valid behavior;
				// any parser error ("invalid batch op"), missing node, or unexpected failure is a critical bug!
				return Boolean(e.err) && !/cannot start node .* before dependencies complete/i.test(e.err)
			}
			return false
		})
		record(
			'E8',
			`4-Host Live MCP Tool-Trace Audit (Zero send_message / check_inbox / dag_batch Parser Errors)`,
			criticalTargetingErrs.length === 0,
			{
				tool_breakdown: toolBreakdownAll,
				total_tool_errors: toolErrorsAll.length,
				critical_targeting_errors: criticalTargetingErrs.length,
				error_samples: toolErrorsAll.slice(0, 8)
			}
		)

		// ── E9: Agent-to-Agent Non-Disruptive Session Read-Back (20x local <10ms SLA + 3x remote hosts) + Invalid Target Guard (<10ms) + Fleet Zero-Flap Health (+ Optional Soak) ──
		const localPeerPanes = opencodePanes.filter((p) => p.host.isLocal)
		const peerReadLocalLat = []
		let peerReadNonEmpty = 0
		for (let i = 0; i < Math.min(20, Math.max(localPeerPanes.length, 1) * 2); i++) {
			const targetPane = localPeerPanes[i % localPeerPanes.length] || workerPanes.find((w) => w.host.isLocal)
			if (!targetPane) break
			const r = await localRpc.call('session.pane.read', { target: targetPane.seat, source: 'all', offset: 0, lines: 80 })
			peerReadLocalLat.push(r._ms)
			if (!r.error && String(r.result?.text || '').length > 0) peerReadNonEmpty += 1
		}
		const peerReadRemoteLat = []
		let peerReadRemoteOk = 0
		for (const h of hosts.filter((x) => !x.isLocal)) {
			const rp = opencodePanes.find((p) => p.host.id === h.id)
			if (!rp) continue
			const r = await hostRpc(h.id, 'session.pane.read', { target: rp.seat, source: 'all', offset: 0, lines: 80 })
			peerReadRemoteLat.push(r._ms)
			if (!r.error && String(r.result?.text || '').length > 0) peerReadRemoteOk += 1
		}
		const localReadSla = stats(peerReadLocalLat)
		const badTargetR = await localRpc.call('session.pane.read', { target: 'nonexistent-ent80-seat-999' })

		if (HOLD_SECS > 0) await sleep(HOLD_SECS * 1000)

		let soakSamples = 0
		let soakFails = 0
		let soakFlaps = 0
		const soakLat = []
		const probeFleet = async () => {
			const r = await httpReq('GET', '/api/machines')
			const all = [r.json?.local, ...(r.json?.machines || [])].filter(Boolean)
			if (all.length !== 4 || !all.every((m) => m.status === 'connected' && m.daemon_ok)) soakFlaps += 1
			const prs = await Promise.all(hosts.map((h) => hostRpc(h.id, 'session.pane.list', {})))
			for (const p of prs) {
				soakLat.push(p._ms)
				if (p.error) soakFails += 1
			}
			soakSamples += 1
		}
		if (SOAK_SECS > 0) {
			const soakEnd = Date.now() + SOAK_SECS * 1000
			while (Date.now() < soakEnd) {
				await probeFleet()
				await sleep(2500)
			}
		} else {
			await probeFleet()
		}

		record(
			'E9',
			`Cross-Agent Session Read-Back (20x Local <10ms + 3x Remote) + Invalid Target Guard (<10ms) + 4-Node Zero-Flap Health${SOAK_SECS > 0 ? ` (${SOAK_SECS}s Soak)` : ''}`,
			localReadSla.p95 < 10 &&
				peerReadNonEmpty >= 16 &&
				peerReadRemoteOk === 3 &&
				Boolean(badTargetR.error) &&
				badTargetR._ms < 10 &&
				soakFails === 0 &&
				soakFlaps === 0,
			{
				local_peer_read_p50_ms: localReadSla.p50,
				local_peer_read_p95_ms: localReadSla.p95,
				local_peer_read_nonempty: `${peerReadNonEmpty}/${peerReadLocalLat.length}`,
				remote_peer_read_ok: `${peerReadRemoteOk}/3`,
				remote_peer_read_p50_ms: stats(peerReadRemoteLat).p50,
				invalid_target_rejected_ms: Number(badTargetR._ms.toFixed(2)),
				soak_samples: soakSamples,
				rpc_fails: soakFails,
				machine_flaps: soakFlaps,
				probe_p50_ms: stats(soakLat).p50,
				probe_p95_ms: stats(soakLat).p95
			}
		)
	} finally {
		// Clean teardown of ALL resources created during this loop (zero hanging seats/panes/queues/webhooks/adapters!)
		liveServers.close()
		await Promise.all(activeOrchRuns.map((ar) => hostRpc(ar.machineId, 'bundle.delete', { run_id: ar.runId }).catch(() => {})))
		await Promise.all(
			createdWorkspaces.map((ws) =>
				hostRpc(ws.machineId, 'session.workspace.close', { workspace_id: ws.wsId, force: true }).catch(() => {})
			)
		)
		// Also close any dynamically spawned offload review/build panes from this run_tag across all hosts
		// (wait 2.5s after workspace close so any last in-flight agent pane_open settles before sweeping)
		await sleep(2500)
		const hostsForClean = [...new Set(createdWorkspaces.map((w) => w.machineId))]
		await Promise.all(
			hostsForClean.map(async (mid) => {
				const pl = await hostRpc(mid, 'session.pane.list', {}).catch(() => ({}))
				const stale = (pl.result?.panes || []).filter(
					(p) => String(p.name || '').includes(runTag) || /^(rev|bld|review-panel|build-offload)-/.test(p.name || '')
				)
				await Promise.all(
					stale.map((p) => hostRpc(mid, 'session.pane.close', { target: p.seat_id, force: true }).catch(() => {}))
				)
			})
		)
		await Promise.all(createdWebhooks.map((slug) => localRpc.call('webhook.delete', { slug }).catch(() => {})))
		await Promise.all(createdAdapters.map((name) => localRpc.call('adapter.delete', { name }).catch(() => {})))
		await Promise.all(createdFlows.map((name) => localRpc.call('flow.delete', { name, cascade: true }).catch(() => {})))
		await Promise.all(createdQueues.map((name) => localRpc.call('queue.delete', { name }).catch(() => {})))
		await Promise.all(createdVaultSecrets.map((name) => localRpc.call('vault.delete', { name }).catch(() => {})))
		await Promise.all(createdTemplates.map((name) => hostRpc('local', 'dag.delete_template', { name }).catch(() => {})))
		localRpc.close()
	}

	const passed = checks.filter((c) => c.ok).length
	const total = checks.length
	const elapsedMs = Math.round(performance.now() - tAll)
	console.log(`\n=== ENTERPRISE 84-AGENT 4-NODE SWARM LOOP ${LOOP_NUM} SUMMARY: ${passed}/${total} PASS (${elapsedMs}ms) ===`)
	if (JSON_OUT) {
		fs.writeFileSync(JSON_OUT, JSON.stringify({ loop: LOOP_NUM, run_tag: runTag, passed, total, elapsed_ms: elapsedMs, checks }, null, 2))
	}
	process.exit(passed === total ? 0 : 1)
})()
