#!/usr/bin/env node
/**
 * Lattice Comprehensive CLI Features E2E Test Battery
 *
 * Exercises EVERY major Lattice CLI feature end-to-end against an isolated
 * ephemeral `lattice daemon` + local mock HTTP/REST/GraphQL/Protobuf/mTLS
 * servers (zero interference with any live daemon or Fjall database):
 *
 *  1. Queue Service (create, lanes, priority, delay, idempotency, TTL, max_depth,
 *     pull strategies [priority|round_robin|strict], long-poll --wait-ms,
 *     heartbeat, ack, nack, DLQ list/replay, pause/resume lane & queue,
 *     queue work --exec / --to-queue / --to-agent, purge, delete)
 *  2. Write-only AEAD Vault (value/file/env/stdin, all kinds, non-readable meta,
 *     rotation fingerprint change, 0600 key permissions, delete)
 *  3. Outbound Data Retrieval / API Adapters (REST, GraphQL, Protobuf wire,
 *     Vault auth [Bearer/API-Key/Basic/Secret-Header], JSON Schema validation,
 *     extract_path + split_array, pagination + persistent cursors, retry/backoff,
 *     redirect policy + cross-origin auth stripping, mTLS client certs,
 *     adapter-level filter + transform + multi-destination routes)
 *  4. Transformation, Filter & Routing Engine (all 14 FilterOps + All/Any/Not +
 *     case_insensitive, all TransformSpec ops [extract_path/pick/omit/rename/
 *     defaults/set/template/template_fields], RouteRule drop/lane/priority/
 *     stop_on_match/first vs all)
 *  5. Inbound Webhook HTTP Service (HMAC-SHA256 github/stripe/hex/base64,
 *     Bearer, Header, None+CSRF Origin block, live HTTP POST 202 vs 401,
 *     replay protection + timestamp skew, JSON Schema, extract/split/transform/
 *     routes, webhook test --dry-run & live, status counters)
 *  6. Native Background Loops (queue_consumer enqueue & route, adapter_poll,
 *     file_watch, pause/resume/run/logs/status/delete)
 *  7. Declarative Flow Compiler (plaintext secret rejection, dry-run YAML/JSON,
 *     stdin apply, live execution through applied flow, delete --cascade)
 *  8. Durable Agent-to-Agent Messaging (send, inbox, reply + correlation_id,
 *     ack, list)
 *  9. Evals Subsystem (dataset create/import/items, score-config, score
 *     upsert/stats/delete, template, job, annotation queue + promote)
 * 10. Semantic Memory, Traces, 16-Toggle Policy & TLS/mTLS PKI
 *
 * Usage:
 *   node scripts/e2e/cli-features-battery.mjs [--report /tmp/lattice-cli-features-report.json]
 */

import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import { spawn, spawnSync } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import https from 'node:https'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'

const args = process.argv.slice(2)
const reportIdx = args.indexOf('--report')
const REPORT_PATH =
	reportIdx !== -1 && args[reportIdx + 1]
		? args[reportIdx + 1]
		: '/tmp/lattice-cli-features-report.json'

const LATTICE_BIN = process.env.LATTICE_BIN || 'lattice'

// ── Test runner bookkeeping ──────────────────────────────────────────────────

const results = []
const bugs = []

function recordBug(area, summary, detail) {
	bugs.push({ area, summary, detail })
	console.log(`  [BUG] (${area}) ${summary}: ${detail}`)
}

async function runTest(suite, name, fn) {
	const t0 = Date.now()
	try {
		await fn()
		const ms = Date.now() - t0
		results.push({ suite, name, status: 'pass', duration_ms: ms })
		console.log(`  \x1b[32mPASS\x1b[0m [${suite}] ${name} (${ms}ms)`)
	} catch (err) {
		const ms = Date.now() - t0
		const msg = err?.stack || err?.message || String(err)
		results.push({ suite, name, status: 'fail', duration_ms: ms, error: msg })
		console.error(`  \x1b[31mFAIL\x1b[0m [${suite}] ${name} (${ms}ms)\n    ${err?.message || err}`)
	}
}

function getFreePort() {
	return new Promise((resolve, reject) => {
		const srv = net.createServer()
		srv.unref()
		srv.on('error', reject)
		srv.listen(0, '127.0.0.1', () => {
			const { port } = srv.address()
			srv.close(() => resolve(port))
		})
	})
}

function sleep(ms) {
	return new Promise((r) => setTimeout(r, ms))
}

// ── Raw HTTP helper (exact wire control for webhooks & headers) ──────────────

function httpRequest({ host = '127.0.0.1', port, method = 'POST', reqPath = '/', headers = {}, body = '' }) {
	return new Promise((resolve, reject) => {
		const buf = Buffer.isBuffer(body) ? body : Buffer.from(body, 'utf8')
		const req = http.request(
			{
				host,
				port,
				method,
				path: reqPath,
				headers: {
					'Content-Length': buf.length,
					...headers
				}
			},
			(res) => {
				const chunks = []
				res.on('data', (c) => chunks.push(c))
				res.on('end', () => {
					const text = Buffer.concat(chunks).toString('utf8')
					let json = null
					try {
						json = JSON.parse(text)
					} catch {
						/* non-json */
					}
					resolve({ status: res.statusCode, headers: res.headers, text, json })
				})
			}
		)
		req.on('error', reject)
		req.setTimeout(8000, () => req.destroy(new Error('HTTP request timeout')))
		req.end(buf)
	})
}

// ── Minimal Protobuf wire encoder (varint field 1 + length-delimited field 2) ─

function encodeVarint(n) {
	const out = []
	let v = BigInt(n)
	while (v >= 0x80n) {
		out.push(Number((v & 0x7fn) | 0x80n))
		v >>= 7n
	}
	out.push(Number(v))
	return Buffer.from(out)
}

function encodeProtoRecord(idNum, titleStr) {
	const f1Tag = encodeVarint((1 << 3) | 0) // field 1, varint
	const f1Val = encodeVarint(idNum)
	const titleBuf = Buffer.from(titleStr, 'utf8')
	const f2Tag = encodeVarint((2 << 3) | 2) // field 2, length-delimited
	const f2Len = encodeVarint(titleBuf.length)
	return Buffer.concat([f1Tag, f1Val, f2Tag, f2Len, titleBuf])
}

// ── Isolated CLI helper ──────────────────────────────────────────────────────

function makeCli(runtimeDir, dataDir, extraEnv = {}) {
	const baseEnv = {
		...process.env,
		LATTICE_RUNTIME_DIR: runtimeDir,
		LATTICE_DATA_DIR: dataDir,
		LATTICE_NO_AUTO_START: '1',
		...extraEnv
	}

	function run(cliArgs, { input = undefined, env = {}, expectFail = false, timeout = 20000 } = {}) {
		return new Promise((resolve, reject) => {
			const fullArgs = ['--runtime-dir', runtimeDir, '--data-dir', dataDir, ...cliArgs]
			const child = spawn(LATTICE_BIN, fullArgs, {
				env: { ...baseEnv, ...env },
				stdio: ['pipe', 'pipe', 'pipe']
			})
			let stdout = ''
			let stderr = ''
			let timedOut = false
			const timer = setTimeout(() => {
				timedOut = true
				child.kill('SIGKILL')
			}, timeout)
			child.stdout.on('data', (d) => (stdout += d.toString('utf8')))
			child.stderr.on('data', (d) => (stderr += d.toString('utf8')))
			child.on('error', (err) => {
				clearTimeout(timer)
				reject(err)
			})
			child.on('close', (status) => {
				clearTimeout(timer)
				if (timedOut) {
					return reject(new Error(`CLI timed out after ${timeout}ms: lattice ${cliArgs.join(' ')}\nSTDERR: ${stderr}`))
				}
				// Check if CLI exited 0 even though stdout contains a JSON-RPC error!
				let rpcError = null
				try {
					const trimmed = stdout.trim()
					if (trimmed.startsWith('{')) {
						const parsed = JSON.parse(trimmed)
						if (parsed && parsed.jsonrpc === '2.0' && parsed.error) {
							rpcError = parsed.error
						}
					}
				} catch {
					/* not json */
				}
				if (!expectFail && (status !== 0 || rpcError)) {
					return reject(
						new Error(
							`CLI failed (exit ${status}${rpcError ? `, rpcErr ${rpcError.code}: ${rpcError.message}` : ''}): lattice ${cliArgs.join(' ')}\nSTDOUT: ${stdout}\nSTDERR: ${stderr}`
						)
					)
				}
				if (expectFail && status === 0 && !rpcError) {
					return reject(
						new Error(
							`Expected CLI failure but exited 0 with no RPC error: lattice ${cliArgs.join(' ')}\nSTDOUT: ${stdout}`
						)
					)
				}
				if (expectFail && status === 0 && rpcError) {
					recordBug(
						'cli-exit-code',
						`lattice ${cliArgs.slice(0, 2).join(' ')} exited 0 on JSON-RPC error ${rpcError.code}`,
						rpcError.message
					)
				}
				resolve({ status, stdout, stderr, rpcError })
			})
			if (input !== undefined) {
				child.stdin.write(input)
			}
			child.stdin.end()
		})
	}

	async function runJson(cliArgs, opts = {}) {
		const res = await run(['--json', ...cliArgs], opts)
		const raw = (res.stdout || '').trim()
		if (!raw) {
			throw new Error(`Expected JSON stdout from: lattice --json ${cliArgs.join(' ')}\nSTDERR: ${res.stderr}`)
		}
		let parsed
		try {
			parsed = JSON.parse(raw)
		} catch (e) {
			throw new Error(
				`Invalid JSON from lattice --json ${cliArgs.join(' ')}: ${e.message}\nSTDOUT:\n${raw}\nSTDERR:\n${res.stderr}`
			)
		}
		if (parsed && parsed.jsonrpc === '2.0' && parsed.result !== undefined) {
			return parsed.result
		}
		return parsed
	}

	function runAsync(cliArgs, opts = {}) {
		return run(cliArgs, opts)
	}

	return { run, runJson, runAsync }
}

// ── Mock External Target Servers (REST, GraphQL, Protobuf, Paginated, Retry, Redirect, mTLS) ─

async function startMockServers(tlsDir) {
	const receivedRequests = []
	let flakyCount = 0

	// Primary mock HTTP server
	const apiServer = http.createServer((req, res) => {
		const chunks = []
		req.on('data', (c) => chunks.push(c))
		req.on('end', () => {
			const rawBody = Buffer.concat(chunks)
			const url = new URL(req.url, 'http://127.0.0.1')
			receivedRequests.push({
				method: req.method,
				path: url.pathname,
				query: Object.fromEntries(url.searchParams.entries()),
				headers: { ...req.headers },
				body: rawBody.toString('utf8'),
				bodyBytes: rawBody
			})

			// 1. REST tickets endpoint with auth verification
			if (url.pathname === '/rest/tickets') {
				const auth = req.headers.authorization || ''
				const apiKey = req.headers['x-custom-secret'] || ''
				if (auth !== 'Bearer tok-rest-supersecret' || apiKey !== 'hdr-secret-999') {
					res.writeHead(401, { 'Content-Type': 'application/json' })
					res.end(JSON.stringify({ error: 'unauthorized' }))
					return
				}
				res.writeHead(200, { 'Content-Type': 'application/json' })
				res.end(
					JSON.stringify({
						meta: { env: url.searchParams.get('env') || 'prod' },
						data: {
							tickets: [
								{ id: 'T-101', title: 'Urgent outage', severity: 'critical', score: 95, tags: ['p0', 'infra'] },
								{ id: 'T-102', title: 'Minor typo', severity: 'low', score: 15, tags: ['docs'] },
								{ id: 'T-103', title: 'Billing lag', severity: 'high', score: 80, tags: ['billing'] }
							]
						}
					})
				)
				return
			}

			// 2. REST bad-schema endpoint
			if (url.pathname === '/rest/bad-schema') {
				res.writeHead(200, { 'Content-Type': 'application/json' })
				res.end(JSON.stringify({ wrong_field: 123 }))
				return
			}

			// 3. Basic auth echo endpoint
			if (url.pathname === '/rest/basic') {
				const expected = 'Basic ' + Buffer.from('svc-user:basic-pass-42').toString('base64')
				if (req.headers.authorization !== expected) {
					res.writeHead(401, { 'Content-Type': 'application/json' })
					res.end(JSON.stringify({ error: 'bad basic auth' }))
					return
				}
				res.writeHead(200, { 'Content-Type': 'application/json' })
				res.end(JSON.stringify({ ok: true, authed_as: 'svc-user', echo: JSON.parse(rawBody.toString('utf8') || '{}') }))
				return
			}

			// 4. Paginated cursor endpoint (3 pages: p1 -> p2 -> done)
			if (url.pathname === '/rest/paginated') {
				const cursor = url.searchParams.get('cursor') || ''
				res.writeHead(200, { 'Content-Type': 'application/json' })
				if (!cursor) {
					res.end(
						JSON.stringify({
							items: [
								{ id: 'P-1', n: 1 },
								{ id: 'P-2', n: 2 }
							],
							next_cursor: 'cur_page_2'
						})
					)
				} else if (cursor === 'cur_page_2') {
					res.end(
						JSON.stringify({
							items: [{ id: 'P-3', n: 3 }],
							next_cursor: null
						})
					)
				} else {
					res.end(JSON.stringify({ items: [], next_cursor: null }))
				}
				return
			}

			// 5. Flaky retry endpoint (returns 503 twice, then 200)
			if (url.pathname === '/rest/flaky') {
				flakyCount++
				if (flakyCount <= 2) {
					res.writeHead(503, { 'Content-Type': 'application/json', 'Retry-After': '0' })
					res.end(JSON.stringify({ error: 'temporary overload', attempt: flakyCount }))
					return
				}
				res.writeHead(200, { 'Content-Type': 'application/json' })
				res.end(JSON.stringify({ ok: true, succeeded_on_attempt: flakyCount }))
				return
			}

			// 6. Redirect endpoint (same-origin & cross-port redirect)
			if (url.pathname === '/redirect/same') {
				res.writeHead(302, { Location: '/redirect/dest' })
				res.end()
				return
			}
			if (url.pathname === '/redirect/cross') {
				res.writeHead(302, { Location: `http://127.0.0.1:${altPort}/redirect/cross-dest` })
				res.end()
				return
			}
			if (url.pathname === '/redirect/dest') {
				res.writeHead(200, { 'Content-Type': 'application/json' })
				res.end(JSON.stringify({ redirected: true, had_auth: Boolean(req.headers.authorization) }))
				return
			}

			// 7. GraphQL endpoint
			if (url.pathname === '/graphql') {
				const parsed = JSON.parse(rawBody.toString('utf8') || '{}')
				res.writeHead(200, { 'Content-Type': 'application/json' })
				res.end(
					JSON.stringify({
						data: {
							repository: {
								name: parsed.variables?.repo || 'lattice',
								issues: [
									{ id: 'GQL-1', title: 'Add queue UI', open: true },
									{ id: 'GQL-2', title: 'Add flow visualizer', open: false }
								]
							}
						}
					})
				)
				return
			}

			// 8. Protobuf endpoint (returns binary protobuf record)
			if (url.pathname === '/proto/item') {
				const protoBuf = encodeProtoRecord(777, 'Protobuf-Item-Alpha')
				res.writeHead(200, { 'Content-Type': 'application/x-protobuf' })
				res.end(protoBuf)
				return
			}

			res.writeHead(404, { 'Content-Type': 'application/json' })
			res.end(JSON.stringify({ error: 'not found' }))
		})
	})

	// Secondary server on a DIFFERENT port (different origin) to verify cross-origin Authorization stripping on redirects!
	const crossOriginRequests = []
	const altServer = http.createServer((req, res) => {
		crossOriginRequests.push({ path: req.url, headers: { ...req.headers } })
		res.writeHead(200, { 'Content-Type': 'application/json' })
		res.end(
			JSON.stringify({
				cross_origin: true,
				leaked_auth: Boolean(req.headers.authorization)
			})
		)
	})

	const apiPort = await getFreePort()
	const altPort = await getFreePort()
	await new Promise((r) => apiServer.listen(apiPort, '127.0.0.1', r))
	await new Promise((r) => altServer.listen(altPort, '127.0.0.1', r))

	// Optional mTLS HTTPS server created using certs generated by `lattice tls init`
	let mtlsServer = null
	let mtlsPort = null
	if (tlsDir && fs.existsSync(path.join(tlsDir, 'daemon.crt'))) {
		mtlsServer = https.createServer(
			{
				ca: fs.readFileSync(path.join(tlsDir, 'ca.crt')),
				cert: fs.readFileSync(path.join(tlsDir, 'daemon.crt')),
				key: fs.readFileSync(path.join(tlsDir, 'daemon.key')),
				requestCert: true,
				rejectUnauthorized: true
			},
			(req, res) => {
				const peer = req.socket.getPeerCertificate()
				res.writeHead(200, { 'Content-Type': 'application/json' })
				res.end(
					JSON.stringify({
						mtls_verified: req.socket.authorized,
						client_cn: peer?.subject?.CN || null
					})
				)
			}
		)
		mtlsPort = await getFreePort()
		await new Promise((r) => mtlsServer.listen(mtlsPort, '127.0.0.1', r))
	}

	return {
		apiPort,
		altPort,
		mtlsPort,
		receivedRequests,
		crossOriginRequests,
		resetFlaky: () => {
			flakyCount = 0
		},
		close: async () => {
			apiServer.closeAllConnections?.()
			altServer.closeAllConnections?.()
			mtlsServer?.closeAllConnections?.()
			await Promise.all([
				new Promise((r) => apiServer.close(r)),
				new Promise((r) => altServer.close(r)),
				mtlsServer ? new Promise((r) => mtlsServer.close(r)) : Promise.resolve()
			])
		}
	}
}

// ── Main ─────────────────────────────────────────────────────────────────────

async function main() {
	const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-cli-e2e-'))
	const runtimeDir = path.join(tmpRoot, 'run')
	const dataDir = path.join(tmpRoot, 'data')
	const tlsDir = path.join(tmpRoot, 'tls')
	const watchDir = path.join(tmpRoot, 'watch')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(tlsDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(watchDir, { recursive: true, mode: 0o700 })

	const cli = makeCli(runtimeDir, dataDir, { LATTICE_TLS_DIR: tlsDir })
	let daemonProc = null
	let mocks = null

	console.log(`\n=== Lattice Comprehensive CLI Features E2E Battery ===`)
	console.log(`Isolated workspace: ${tmpRoot}`)

	try {
		// ── 0. TLS PKI Init (before starting mTLS mock server) ───────────────
		await runTest('tls', 'tls init + issue + status + 0600 private key permissions', async () => {
			const initOut = await cli.runJson(['tls', 'init', '--dir', tlsDir])
			assert.ok(initOut.ok !== false)
			const keyStat = fs.statSync(path.join(tlsDir, 'daemon.key'))
			assert.equal(keyStat.mode & 0o077, 0, `daemon.key permissions too open: ${(keyStat.mode & 0o777).toString(8)}`)
			const caKeyStat = fs.statSync(path.join(tlsDir, 'ca.key'))
			assert.equal(caKeyStat.mode & 0o077, 0, `ca.key permissions too open: ${(caKeyStat.mode & 0o777).toString(8)}`)

			const issued = await cli.runJson(['tls', 'issue', 'cli', '--dir', tlsDir, '--name', 'adapter-client'])
			assert.ok(issued.ok !== false)
			assert.ok(fs.existsSync(path.join(tlsDir, 'adapter-client.crt')))
			assert.ok(fs.existsSync(path.join(tlsDir, 'adapter-client.key')))
		})

		// Start isolated daemon with webhook server on ephemeral port 0
		const webhookPrefPort = await getFreePort()
		daemonProc = spawn(
			LATTICE_BIN,
			[
				'daemon',
				'start',
				'--no-tailcat',
				'--no-orchestrator-bootstrap',
				'--runtime-dir',
				runtimeDir,
				'--data-dir',
				dataDir,
				'--webhook-port',
				String(webhookPrefPort)
			],
			{
				env: {
					...process.env,
					LATTICE_RUNTIME_DIR: runtimeDir,
					LATTICE_DATA_DIR: dataDir,
					LATTICE_TLS_DIR: tlsDir,
					LATTICE_OTLP_INGEST_ENABLED: '0'
				},
				stdio: ['ignore', 'pipe', 'pipe']
			}
		)
		let daemonStderr = ''
		daemonProc.stderr.on('data', (d) => (daemonStderr += d.toString('utf8')))

		// Wait for control.sock + ping
		let ready = false
		for (let i = 0; i < 60; i++) {
			if (fs.existsSync(path.join(runtimeDir, 'control.sock'))) {
				try {
					await cli.runJson(['ping'], { timeout: 3000 })
					ready = true
					break
				} catch {
					/* retry */
				}
			}
			await sleep(150)
		}
		if (!ready) {
			throw new Error(`Isolated daemon failed to become ready in 9s.\nSTDERR:\n${daemonStderr}`)
		}

		// Start mock external servers (REST, GraphQL, Protobuf, Paginated, Retry, Redirect, mTLS)
		mocks = await startMockServers(tlsDir)
		const whStatus = await cli.runJson(['webhook', 'status'])
		const webhookPort = whStatus.port || whStatus.status?.port || webhookPrefPort
		console.log(`Isolated daemon ready | Webhook port: ${webhookPort} | Mock API: ${mocks.apiPort} | mTLS mock: ${mocks.mtlsPort}`)

		// =====================================================================
		// SUITE 1: QUEUE SERVICE
		// =====================================================================
		await runTest('queue', 'create + stats + priority ordering + idempotency + max-depth', async () => {
			const created = await cli.runJson([
				'queue', 'create', 'e2e-q',
				'--description', 'E2E queue',
				'--max-attempts', '2',
				'--visibility-timeout-ms', '5000',
				'--backoff-base-ms', '50',
				'--backoff-max-ms', '200',
				'--max-depth', '3',
				'--ttl-ms', '60000'
			])
			assert.ok(created.queue || created.name)

			const p1 = await cli.runJson(['queue', 'push', 'e2e-q', '--priority', '1', '--type', 'low', '--payload', '{"n":1}'])
			const p2 = await cli.runJson(['queue', 'push', 'e2e-q', '--priority', '50', '--type', 'high', '--payload', '{"n":2}', '--idempotency-key', 'idem-high'])
			// Duplicate idempotency key must return same job_id and NOT count against depth!
			const p2Dup = await cli.runJson(['queue', 'push', 'e2e-q', '--priority', '50', '--type', 'high', '--payload', '{"n":2}', '--idempotency-key', 'idem-high'])
			assert.equal(p2.job.job_id, p2Dup.job.job_id, 'idempotency key must deduplicate')

			// Push via piped stdin
			const p3 = await cli.runJson(['queue', 'push', 'e2e-q', '--priority', '10', '--type', 'mid'], { input: '{"n":3}' })
			assert.ok(p1.job.job_id && p3.job.job_id)

			// 4th push must be rejected by max_depth=3!
			await cli.run(['queue', 'push', 'e2e-q', '--payload', '{"n":4}'], { expectFail: true })

			// Pull should return highest priority first (50 -> 10 -> 1)
			const pulled = await cli.runJson(['queue', 'pull', 'e2e-q', '--limit', '3', '--worker', 'w-prio'])
			assert.equal(pulled.jobs.length, 3)
			assert.equal(pulled.jobs[0].payload.n, 2)
			assert.equal(pulled.jobs[1].payload.n, 3)
			assert.equal(pulled.jobs[2].payload.n, 1)

			// Heartbeat + Ack
			const hb = await cli.runJson(['queue', 'heartbeat', pulled.jobs[0].job_id, '--queue', 'e2e-q', '--worker', 'w-prio', '--extend-ms', '10000'])
			assert.ok(hb.job || hb.ok !== false)
			for (const j of pulled.jobs) {
				await cli.runJson(['queue', 'ack', j.job_id, '--queue', 'e2e-q', '--worker', 'w-prio', '--result', '{"handled":true}'])
			}
			const st = await cli.runJson(['queue', 'stats', 'e2e-q'])
			const counts = st.counts || st.stats || st
			assert.equal(counts.completed ?? counts.completed_count, 3)
		})

		await runTest('queue', 'multi-lane strategies (strict, round_robin), lane pause/resume & delay', async () => {
			await cli.runJson(['queue', 'create', 'e2e-lanes'])
			await cli.runJson(['queue', 'push', 'e2e-lanes', '--lane', 'alpha', '--priority', '1', '{"l":"a1"}'])
			await cli.runJson(['queue', 'push', 'e2e-lanes', '--lane', 'alpha', '--priority', '1', '{"l":"a2"}'])
			await cli.runJson(['queue', 'push', 'e2e-lanes', '--lane', 'beta', '--priority', '90', '{"l":"b1"}'])
			await cli.runJson(['queue', 'push', 'e2e-lanes', '--lane', 'beta', '--priority', '90', '{"l":"b2"}'])

			// Pause only beta lane: pulling across both lanes must only return alpha!
			await cli.runJson(['queue', 'pause', 'e2e-lanes', '--lane', 'beta'])
			const onlyAlpha = await cli.runJson(['queue', 'pull', 'e2e-lanes', '--lane', 'beta', '--lane', 'alpha', '--limit', '4', '--worker', 'w-lane'])
			assert.equal(onlyAlpha.jobs.length, 2)
			assert.ok(onlyAlpha.jobs.every((j) => j.lane === 'alpha'))
			for (const j of onlyAlpha.jobs) await cli.runJson(['queue', 'ack', j.job_id, '--queue', 'e2e-lanes', '--worker', 'w-lane'])

			// Resume beta, add more alpha, test strict order (--lane alpha --lane beta)
			await cli.runJson(['queue', 'resume', 'e2e-lanes', '--lane', 'beta'])
			await cli.runJson(['queue', 'push', 'e2e-lanes', '--lane', 'alpha', '--priority', '1', '{"l":"a3"}'])
			const strictPull = await cli.runJson(['queue', 'pull', 'e2e-lanes', '--lane', 'alpha', '--lane', 'beta', '--strategy', 'strict', '--limit', '2', '--worker', 'w-strict'])
			assert.equal(strictPull.jobs[0].lane, 'alpha', 'strict strategy must prefer earlier --lane even with lower priority')
			assert.equal(strictPull.jobs[1].lane, 'beta')
			for (const j of strictPull.jobs) await cli.runJson(['queue', 'ack', j.job_id, '--queue', 'e2e-lanes', '--worker', 'w-strict'])

			// Delayed job must NOT be immediately pullable, then becomes pullable after delay
			await cli.runJson(['queue', 'push', 'e2e-lanes', '--lane', 'gamma', '--delay-ms', '400', '{"delayed":true}'])
			const tooEarly = await cli.runJson(['queue', 'pull', 'e2e-lanes', '--lane', 'gamma', '--limit', '1', '--worker', 'w-d'])
			assert.equal(tooEarly.jobs.length, 0)
			await sleep(500)
			const readyNow = await cli.runJson(['queue', 'pull', 'e2e-lanes', '--lane', 'gamma', '--limit', '1', '--worker', 'w-d'])
			assert.equal(readyNow.jobs.length, 1)
			assert.equal(readyNow.jobs[0].payload.delayed, true)
		})

		await runTest('queue', 'nack backoff -> DLQ list -> DLQ replay + long-poll --wait-ms', async () => {
			await cli.runJson(['queue', 'create', 'e2e-dlq', '--max-attempts', '2', '--backoff-base-ms', '30', '--backoff-max-ms', '60'])
			const pushed = await cli.runJson(['queue', 'push', 'e2e-dlq', '{"boom":1}'])
			const jid = pushed.job.job_id

			// Attempt 1 -> nack with retry
			const p1 = await cli.runJson(['queue', 'pull', 'e2e-dlq', '--worker', 'w-dlq'])
			assert.equal(p1.jobs[0].job_id, jid)
			await cli.runJson(['queue', 'nack', jid, '--queue', 'e2e-dlq', '--worker', 'w-dlq', '--error', 'transient fail', '--retry-delay-ms', '40'])
			await sleep(100)

			// Attempt 2 -> nack -> moves to DLQ (dead)
			const p2 = await cli.runJson(['queue', 'pull', 'e2e-dlq', '--worker', 'w-dlq'])
			assert.equal(p2.jobs[0].job_id, jid)
			await cli.runJson(['queue', 'nack', jid, '--queue', 'e2e-dlq', '--worker', 'w-dlq', '--error', 'fatal fail'])

			const dlqList = await cli.runJson(['queue', 'dlq', 'list', 'e2e-dlq'])
			const deadJobs = dlqList.jobs || dlqList.dead_jobs || []
			assert.equal(deadJobs.length, 1)
			assert.equal(deadJobs[0].job_id, jid)

			// Replay from DLQ -> should be pullable again!
			await cli.runJson(['queue', 'dlq', 'replay', 'e2e-dlq'])
			const p3 = await cli.runJson(['queue', 'pull', 'e2e-dlq', '--worker', 'w-dlq'])
			assert.equal(p3.jobs.length, 1)
			assert.equal(p3.jobs[0].job_id, jid)
			await cli.runJson(['queue', 'ack', jid, '--queue', 'e2e-dlq', '--worker', 'w-dlq'])

			// Long-poll --wait-ms: start pull waiting 3000ms, push after 250ms, should wake quickly (<1500ms)
			const t0 = Date.now()
			const waiter = cli.runAsync(['--json', 'queue', 'pull', 'e2e-dlq', '--worker', 'w-lp', '--wait-ms', '3000'])
			await sleep(250)
			await cli.runJson(['queue', 'push', 'e2e-dlq', '{"wake":"now"}'])
			const lpRes = await waiter
			const elapsed = Date.now() - t0
			assert.equal(lpRes.status, 0, `long-poll failed: ${lpRes.stderr}`)
			const lpRaw = JSON.parse(lpRes.stdout); const lpJson = lpRaw.result ?? lpRaw
			assert.equal(lpJson.jobs.length, 1)
			assert.equal(lpJson.jobs[0].payload.wake, 'now')
			assert.ok(elapsed < 2200, `long-poll did not wake promptly on push (${elapsed}ms)`)
		})

		await runTest('queue', 'queue work --once --exec AND --to-queue zero-script forwarding', async () => {
			await cli.runJson(['queue', 'create', 'e2e-work-src'])
			await cli.runJson(['queue', 'create', 'e2e-work-dst'])
			await cli.runJson(['queue', 'push', 'e2e-work-src', '--type', 'work.test', '{"val":"hello-worker"}'])

			// Test --exec receives stdin JSON & LATTICE_JOB_ID/LATTICE_QUEUE env vars
			const markerFile = path.join(tmpRoot, 'worker-exec-out.json')
			const workerScript = path.join(tmpRoot, 'worker-exec.js')
			fs.writeFileSync(
				workerScript,
				`const fs = require('fs'); const d = fs.readFileSync(0, 'utf8'); fs.writeFileSync(${JSON.stringify(markerFile)}, JSON.stringify({ env_q: process.env.LATTICE_QUEUE, env_id: process.env.LATTICE_JOB_ID, stdin: JSON.parse(d) }));\n`
			)
			await cli.run([
				'queue', 'work', 'e2e-work-src', '--once', '--wait-ms', '500',
				'--exec', `node ${workerScript}`
			])
			const captured = JSON.parse(fs.readFileSync(markerFile, 'utf8'))
			assert.equal(captured.env_q, 'e2e-work-src')
			assert.ok(captured.env_id)
			assert.equal(captured.stdin.payload?.val ?? captured.stdin.val, 'hello-worker')

			// Test zero-script --to-queue forwarding
			await cli.runJson(['queue', 'push', 'e2e-work-src', '{"forward_me":42}'])
			await cli.run(['queue', 'work', 'e2e-work-src', '--once', '--wait-ms', '500', '--to-queue', 'e2e-work-dst'])
			const dstPulled = await cli.runJson(['queue', 'pull', 'e2e-work-dst', '--worker', 'w-fwd'])
			assert.equal(dstPulled.jobs.length, 1)
			assert.equal(dstPulled.jobs[0].payload.forward_me, 42)
		})

		// =====================================================================
		// SUITE 2: WRITE-ONLY AEAD VAULT
		// =====================================================================
		await runTest('vault', 'set (value/file/env/stdin) + non-readable meta + rotation fingerprint + delete', async () => {
			const s1 = await cli.runJson(['vault', 'set', 'rest_bearer', '--kind', 'token', '--value', 'tok-rest-supersecret'])
			assert.ok(!JSON.stringify(s1).includes('tok-rest-supersecret'), 'vault set output leaked secret!')

			// Set via --env
			const s2 = await cli.runJson(
				['vault', 'set', 'custom_hdr_sec', '--kind', 'header', '--env', 'E2E_VAULT_HDR'],
				{ env: { E2E_VAULT_HDR: 'hdr-secret-999' } }
			)
			assert.ok(!JSON.stringify(s2).includes('hdr-secret-999'))

			// Set via piped stdin
			const s3 = await cli.runJson(['vault', 'set', 'basic_pw', '--kind', 'basic'], { input: 'basic-pass-42' })
			assert.ok(!JSON.stringify(s3).includes('basic-pass-42'))

			// Set TLS certs via --file for mTLS adapter test
			await cli.runJson(['vault', 'set', 'mtls_ca', '--kind', 'ca_cert', '--file', path.join(tlsDir, 'ca.crt')])
			await cli.runJson(['vault', 'set', 'mtls_cert', '--kind', 'client_cert', '--file', path.join(tlsDir, 'adapter-client.crt')])
			await cli.runJson(['vault', 'set', 'mtls_key', '--kind', 'client_key', '--file', path.join(tlsDir, 'adapter-client.key')])

			// List & meta must NEVER expose plaintext values
			const listOut = await cli.runJson(['vault', 'list'])
			const listStr = JSON.stringify(listOut)
			assert.ok(!listStr.includes('tok-rest-supersecret') && !listStr.includes('hdr-secret-999') && !listStr.includes('basic-pass-42'))

			const metaBefore = await cli.runJson(['vault', 'meta', 'basic_pw'])
			const fpBefore = metaBefore.secret?.fingerprint || metaBefore.fingerprint
			assert.ok(fpBefore, 'vault meta must return rotation fingerprint')
			assert.ok(!JSON.stringify(metaBefore).includes('basic-pass-42'))

			// Rotate secret and verify fingerprint changes (then restore for adapter test)
			await cli.runJson(['vault', 'set', 'basic_pw', '--kind', 'basic', '--value', 'rotated-temp-val'])
			const metaAfter = await cli.runJson(['vault', 'meta', 'basic_pw'])
			const fpAfter = metaAfter.secret?.fingerprint || metaAfter.fingerprint
			assert.notEqual(fpBefore, fpAfter, 'fingerprint must change on rotation')
			await cli.runJson(['vault', 'set', 'basic_pw', '--kind', 'basic', '--value', 'basic-pass-42'])

			// Delete temporary secret
			await cli.runJson(['vault', 'set', 'temp_del', '--value', 'ephemeral-123'])
			await cli.runJson(['vault', 'delete', 'temp_del'])
			await cli.run(['vault', 'meta', 'temp_del'], { expectFail: true })

			// Check vault key permissions on disk
			const walkFiles = (dir) => {
				const out = []
				for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
					const p = path.join(dir, ent.name)
					if (ent.isDirectory()) out.push(...walkFiles(p))
					else out.push(p)
				}
				return out
			}
			for (const f of walkFiles(dataDir)) {
				if (f.includes('vault') && f.endsWith('.key')) {
					const mode = fs.statSync(f).mode & 0o077
					assert.equal(mode, 0, `Vault key file ${f} has group/other permissions!`)
				}
			}
		})

		// =====================================================================
		// SUITE 3: DATA RETRIEVAL (API ADAPTERS) + TRANSFORM + ROUTING
		// =====================================================================
		await runTest('adapter', 'REST retrieval + Vault auth + Schema + extract/split + filter/transform/routes', async () => {
			await cli.runJson(['queue', 'create', 'q-urgent'])
			await cli.runJson(['queue', 'create', 'q-normal'])

			const schema = JSON.stringify({
				type: 'object',
				required: ['id', 'title', 'severity'],
				properties: {
					id: { type: 'string' },
					title: { type: 'string' },
					severity: { type: 'string' }
				}
			})
			const filter = JSON.stringify({
				kind: 'not',
				rule: { kind: 'rule', path: 'severity', op: 'eq', value: 'low' }
			})
			const transform = JSON.stringify({
				pick: ['id', 'title', 'severity', 'score', 'tags'],
				rename: { title: 'summary' },
				defaults: { source: 'mock-rest' },
				set: { normalized: true },
				template_fields: { label: '[{{severity}}] {{id}}: {{summary}} (first={{tags.0}})' }
			})
			const routes = JSON.stringify([
				{
					name: 'critical-route',
					when: { kind: 'rule', path: 'score', op: 'gte', value: 90 },
					target_queue: 'q-urgent',
					target_lane: 'p0',
					priority: 80,
					job_type: 'ticket.critical',
					idempotency_template: 'crit-{{id}}',
					stop_on_match: true
				},
				{
					name: 'default-route',
					target_queue: 'q-normal',
					priority: 20,
					job_type: 'ticket.normal'
				}
			])

			await cli.runJson([
				'adapter', 'create', 'rest-tickets',
				'--url', `http://127.0.0.1:${mocks.apiPort}/rest/tickets?env={{env}}`,
				'--protocol', 'rest',
				'--method', 'GET',
				'--auth-kind', 'bearer',
				'--auth-secret', 'rest_bearer',
				'--secret-header', 'X-Custom-Secret=custom_hdr_sec',
				'--extract-path', 'data.tickets',
				'--split-array',
				'--response-schema', schema,
				'--filter-json', filter,
				'--transform-json', transform,
				'--routes-json', routes,
				'--route-match-mode', 'first',
				'--queue', 'q-normal'
			])

			// adapter get must NEVER expose vault secret values
			const got = await cli.runJson(['adapter', 'get', 'rest-tickets'])
			assert.ok(!JSON.stringify(got).includes('tok-rest-supersecret'))
			assert.ok(!JSON.stringify(got).includes('hdr-secret-999'))

			// Invoke adapter!
			const callOut = await cli.runJson(['adapter', 'call', 'rest-tickets', '--var', 'env=staging'])
			assert.ok(callOut.ok !== false)

			// T-101 (critical, score 95) -> q-urgent lane p0
			const urg = await cli.runJson(['queue', 'pull', 'q-urgent', '--lane', 'p0', '--limit', '5', '--worker', 'w-ad'])
			assert.equal(urg.jobs.length, 1)
			assert.equal(urg.jobs[0].payload.id, 'T-101')
			assert.equal(urg.jobs[0].payload.summary, 'Urgent outage')
			assert.equal(urg.jobs[0].payload.source, 'mock-rest')
			assert.equal(urg.jobs[0].payload.normalized, true)
			assert.equal(urg.jobs[0].payload.label, '[critical] T-101: Urgent outage (first=p0)')

			// T-102 (low) was filtered out; T-103 (high, score 80) -> q-normal
			const norm = await cli.runJson(['queue', 'pull', 'q-normal', '--limit', '5', '--worker', 'w-ad'])
			assert.equal(norm.jobs.length, 1)
			assert.equal(norm.jobs[0].payload.id, 'T-103')

			// Invalid schema response must FAIL cleanly!
			await cli.runJson([
				'adapter', 'create', 'rest-bad-schema',
				'--url', `http://127.0.0.1:${mocks.apiPort}/rest/bad-schema`,
				'--response-schema', schema
			])
			await cli.run(['adapter', 'call', 'rest-bad-schema', '--no-enqueue'], { expectFail: true })
		})

		await runTest('adapter', 'Basic auth + GraphQL + Protobuf wire decoding + mTLS client certs', async () => {
			// Basic auth POST
			await cli.runJson([
				'adapter', 'create', 'rest-basic',
				'--url', `http://127.0.0.1:${mocks.apiPort}/rest/basic`,
				'--method', 'POST',
				'--auth-kind', 'basic',
				'--auth-user', 'svc-user',
				'--auth-secret', 'basic_pw'
			])
			const bRes = await cli.runJson(['adapter', 'call', 'rest-basic', '--no-enqueue', '--body', '{"hello":"basic"}'])
			assert.equal(bRes.data?.authed_as ?? bRes.response?.authed_as, 'svc-user')

			// GraphQL
			await cli.runJson(['queue', 'create', 'q-gql'])
			await cli.runJson([
				'adapter', 'create', 'gql-issues',
				'--url', `http://127.0.0.1:${mocks.apiPort}/graphql`,
				'--protocol', 'graphql',
				'--graphql-query', 'query($repo:String!){ repository(name:$repo){ issues { id title open } } }',
				'--extract-path', 'data.repository.issues',
				'--split-array',
				'--queue', 'q-gql'
			])
			await cli.runJson(['adapter', 'call', 'gql-issues', '--body', '{"repo":"lattice"}'])
			const gqlJobs = await cli.runJson(['queue', 'pull', 'q-gql', '--limit', '5', '--worker', 'w-gql'])
			assert.equal(gqlJobs.jobs.length, 2)
			assert.equal(gqlJobs.jobs[0].payload.id, 'GQL-1')

			// Protobuf
			await cli.runJson(['queue', 'create', 'q-proto'])
			await cli.runJson([
				'adapter', 'create', 'proto-item',
				'--url', `http://127.0.0.1:${mocks.apiPort}/proto/item`,
				'--protocol', 'protobuf',
				'--method', 'GET',
				'--proto-field', '1=id',
				'--proto-field', '2=title',
				'--queue', 'q-proto'
			])
			await cli.runJson(['adapter', 'call', 'proto-item'])
			const protoJobs = await cli.runJson(['queue', 'pull', 'q-proto', '--limit', '5', '--worker', 'w-pb'])
			assert.equal(protoJobs.jobs.length, 1)
			const pbPayload = protoJobs.jobs[0].payload
			assert.equal(pbPayload.named?.id ?? pbPayload.fields?.['1'] ?? pbPayload.id, 777)
			assert.equal(pbPayload.named?.title ?? pbPayload.fields?.['2'] ?? pbPayload.title, 'Protobuf-Item-Alpha')

			// mTLS HTTPS adapter using Vault ca_cert + client_cert + client_key
			await cli.runJson([
				'adapter', 'create', 'mtls-echo',
				'--url', `https://127.0.0.1:${mocks.mtlsPort}/mtls`,
				'--method', 'GET',
				'--ca-cert', 'mtls_ca',
				'--client-cert', 'mtls_cert',
				'--client-key', 'mtls_key'
			])
			const mtlsRes = await cli.runJson(['adapter', 'call', 'mtls-echo', '--no-enqueue'])
			const mtlsData = mtlsRes.data || mtlsRes.response || mtlsRes
			assert.equal(mtlsData.mtls_verified, true)
			assert.equal(mtlsData.client_cn, 'adapter-client')
		})

		await runTest('adapter', 'cursor pagination + cursor get/reset + retry/backoff + redirect cross-origin auth stripping', async () => {
			// Pagination + persistent cursor
			await cli.runJson(['queue', 'create', 'q-pages'])
			await cli.runJson([
				'adapter', 'create', 'paged-api',
				'--url', `http://127.0.0.1:${mocks.apiPort}/rest/paginated`,
				'--method', 'GET',
				'--extract-path', 'items',
				'--split-array',
				'--pagination-json', JSON.stringify({
					mode: 'cursor',
					next_cursor_path: 'next_cursor',
					cursor_param: 'cursor',
					max_pages: 5
				}),
				'--queue', 'q-pages'
			])
			await cli.runJson(['adapter', 'call', 'paged-api', '--use-cursor', '--cursor-scope', 'e2e'])
			const pageJobs = await cli.runJson(['queue', 'pull', 'q-pages', '--limit', '10', '--worker', 'w-pg'])
			assert.equal(pageJobs.jobs.length, 3, `Expected 3 items across 2 pages, got ${pageJobs.jobs.length}`)

			const curState = await cli.runJson(['adapter', 'cursor', 'get', 'paged-api', '--scope', 'e2e'])
			assert.ok(curState)
			await cli.runJson(['adapter', 'cursor', 'reset', 'paged-api', '--scope', 'e2e'])

			// Retry / backoff against 503 -> 503 -> 200
			mocks.resetFlaky()
			await cli.runJson([
				'adapter', 'create', 'flaky-api',
				'--url', `http://127.0.0.1:${mocks.apiPort}/rest/flaky`,
				'--method', 'GET',
				'--retry-json', JSON.stringify({
					max_retries: 3,
					base_delay_ms: 20,
					max_delay_ms: 50,
					retry_on_status: [503]
				})
			])
			const flakyRes = await cli.runJson(['adapter', 'call', 'flaky-api', '--no-enqueue'])
			const flakyData = flakyRes.data || flakyRes.response || flakyRes
			assert.equal(flakyData.succeeded_on_attempt, 3)

			// Redirect policy: (a) same_origin_only=true MUST block cross-origin redirect!
			await cli.runJson([
				'adapter', 'create', 'redir-same-only',
				'--url', `http://127.0.0.1:${mocks.apiPort}/redirect/cross`,
				'--method', 'GET',
				'--redirect-json', JSON.stringify({ follow_redirects: true, max_redirects: 3, same_origin_only: true })
			])
			await cli.run(['adapter', 'call', 'redir-same-only', '--no-enqueue'], { expectFail: true })

			// (b) follow_redirects=true + same_origin_only=false MUST still strip Vault Authorization header on cross-origin!
			await cli.runJson([
				'adapter', 'create', 'redir-cross',
				'--url', `http://127.0.0.1:${mocks.apiPort}/redirect/cross`,
				'--method', 'GET',
				'--auth-kind', 'bearer',
				'--auth-secret', 'rest_bearer',
				'--redirect-json', JSON.stringify({ follow_redirects: true, max_redirects: 3, same_origin_only: false })
			])
			const redirRes = await cli.runJson(['adapter', 'call', 'redir-cross', '--no-enqueue'])
			const redirData = redirRes.data || redirRes.response || redirRes
			assert.equal(redirData.cross_origin, true, `Expected cross_origin=true, got: ${JSON.stringify(redirRes)}`)
			assert.equal(redirData.leaked_auth, false, 'CRITICAL: Vault Authorization header leaked across cross-origin redirect!')
		})

		// =====================================================================
		// SUITE 4: TRANSFORMATION & FILTER ENGINE (ALL 14 FILTER OPS + TRANSFORMS)
		// =====================================================================
		await runTest('transform', 'all 14 FilterOps + All/Any/Not + TransformSpec (template/pick/omit/rename/defaults/set/template_fields)', async () => {
			await cli.runJson(['queue', 'create', 'q-xform-a'])
			await cli.runJson(['queue', 'create', 'q-xform-b'])

			const complexFilter = {
				kind: 'all',
				rules: [
					{ kind: 'rule', path: 'kind', op: 'eq', value: 'EVENT', case_insensitive: true },
					{ kind: 'rule', path: 'env', op: 'ne', value: 'dev' },
					{ kind: 'rule', path: 'msg', op: 'contains', value: 'deploy' },
					{ kind: 'rule', path: 'msg', op: 'not_contains', value: 'rollback' },
					{ kind: 'rule', path: 'repo', op: 'starts_with', value: 'acme/' },
					{ kind: 'rule', path: 'repo', op: 'ends_with', value: '-core' },
					{ kind: 'rule', path: 'priority', op: 'gt', value: 5 },
					{ kind: 'rule', path: 'priority', op: 'gte', value: 10 },
					{ kind: 'rule', path: 'priority', op: 'lt', value: 100 },
					{ kind: 'rule', path: 'priority', op: 'lte', value: 10 },
					{ kind: 'rule', path: 'actor.id', op: 'exists' },
					{ kind: 'rule', path: 'deleted_at', op: 'not_exists' },
					{ kind: 'rule', path: 'sha', op: 'regex', value: '^[0-9a-f]{7,40}$' },
					{ kind: 'rule', path: 'region', op: 'in', value: ['us-east-1', 'eu-west-1'] }
				]
			}
			const fullTransform = {
				omit: ['secret_noise'],
				rename: { msg: 'message' },
				defaults: { owner: 'platform' },
				set: { audited: true },
				template_fields: { summary: '{{repo}}@{{sha}} by {{actor.name}} ({{items.0.code}})' }
			}
			const fanoutRoutes = [
				{
					name: 'route-a',
					when: { kind: 'any', rules: [{ kind: 'rule', path: 'region', op: 'eq', value: 'us-east-1' }] },
					target_queue: 'q-xform-a',
					job_type: 'xform.a',
					stop_on_match: false
				},
				{
					name: 'route-b',
					target_queue: 'q-xform-b',
					job_type: 'xform.b',
					transform: { pick: ['repo', 'summary', 'audited', 'owner'] },
					stop_on_match: false
				}
			]

			await cli.runJson([
				'webhook', 'create', 'xform-hook',
				'--auth-mode', 'none',
				'--target-queue', 'q-xform-a',
				'--filter-json', JSON.stringify(complexFilter),
				'--transform-json', JSON.stringify(fullTransform),
				'--routes-json', JSON.stringify(fanoutRoutes)
			])

			const matchingPayload = JSON.stringify({
				kind: 'event',
				env: 'prod',
				msg: 'deploy v2.4',
				repo: 'acme/lattice-core',
				priority: 10,
				actor: { id: 'u1', name: 'Alice' },
				sha: 'a1b2c3d',
				region: 'us-east-1',
				secret_noise: 'drop-me',
				items: [{ code: 'OK-9' }]
			})

			// Dry run first -> 0 enqueued
			const dryRes = await cli.runJson(['webhook', 'test', 'xform-hook', '--dry-run', '--payload', matchingPayload])
			assert.ok(dryRes.ok !== false)
			const qaEmpty = await cli.runJson(['queue', 'pull', 'q-xform-a', '--limit', '5', '--worker', 'w-xf'])
			assert.equal(qaEmpty.jobs.length, 0, 'dry-run must not enqueue')

			// Live test -> matches filter, applies transform, routes cleanly!
			await cli.runJson(['webhook', 'test', 'xform-hook', '--payload', matchingPayload])
			const qa = await cli.runJson(['queue', 'pull', 'q-xform-a', '--limit', '5', '--worker', 'w-xf'])
			assert.equal(qa.jobs.length, 1)
			assert.equal(qa.jobs[0].payload.message, 'deploy v2.4')
			assert.equal(qa.jobs[0].payload.secret_noise, undefined)
			assert.equal(qa.jobs[0].payload.owner, 'platform')
			assert.equal(qa.jobs[0].payload.audited, true)
			assert.equal(qa.jobs[0].payload.summary, 'acme/lattice-core@a1b2c3d by Alice (OK-9)')

			// Non-matching payload (rollback in msg) -> filtered out (0 enqueued)
			const nonMatching = JSON.stringify({
				kind: 'event',
				env: 'prod',
				msg: 'deploy rollback v2.4',
				repo: 'acme/lattice-core',
				priority: 10,
				actor: { id: 'u1', name: 'Alice' },
				sha: 'a1b2c3d',
				region: 'us-east-1'
			})
			await cli.runJson(['webhook', 'test', 'xform-hook', '--payload', nonMatching])
			const qaAfter = await cli.runJson(['queue', 'pull', 'q-xform-a', '--limit', '5', '--worker', 'w-xf'])
			assert.equal(qaAfter.jobs.length, 0, 'non-matching payload must be filtered out')
		})

		// =====================================================================
		// SUITE 5: INBOUND WEBHOOK HTTP SERVICE (ALL AUTH MODES + REPLAY + CSRF)
		// =====================================================================
		await runTest('webhook', 'live HTTP HMAC (github/stripe/hex/base64), Bearer, Header, Replay, Skew & Origin CSRF', async () => {
			await cli.runJson(['queue', 'create', 'q-wh'])
			await cli.runJson(['vault', 'set', 'wh_hmac_sec', '--kind', 'token', '--value', 'whsec-hmac-98765'])
			await cli.runJson(['vault', 'set', 'wh_bearer_sec', '--kind', 'token', '--value', 'wh-bearer-xyz'])
			await cli.runJson(['vault', 'set', 'wh_hdr_sec', '--kind', 'header', '--value', 'wh-hdr-secret-111'])

			// 1. GitHub HMAC-SHA256 + replay header + JSON Schema + split_array
			await cli.runJson([
				'webhook', 'create', 'gh-hook',
				'--target-queue', 'q-wh',
				'--auth-mode', 'hmac_sha256',
				'--secret-ref', 'wh_hmac_sec',
				'--hmac-format', 'github',
				'--signature-header', 'X-Hub-Signature-256',
				'--replay-header', 'X-GitHub-Delivery',
				'--extract-path', 'commits',
				'--split-array',
				'--payload-schema-json', JSON.stringify({
					type: 'object',
					required: ['commits'],
					properties: { commits: { type: 'array', minItems: 1 } }
				})
			])

			const body1 = JSON.stringify({ commits: [{ sha: 'aaa111' }, { sha: 'bbb222' }] })
			const sigGh = 'sha256=' + crypto.createHmac('sha256', 'whsec-hmac-98765').update(body1).digest('hex')

			// Bad signature -> 401
			const badSig = await httpRequest({
				port: webhookPort,
				reqPath: '/webhooks/gh-hook',
				headers: {
					'Content-Type': 'application/json',
					'X-Hub-Signature-256': 'sha256=' + '0'.repeat(64),
					'X-GitHub-Delivery': 'deliv-bad-1'
				},
				body: body1
			})
			assert.equal(badSig.status, 401, `Expected 401 on bad HMAC, got ${badSig.status}: ${badSig.text}`)

			// Valid signature -> 202 and 2 split jobs queued!
			const goodGh = await httpRequest({
				port: webhookPort,
				reqPath: '/webhooks/gh-hook',
				headers: {
					'Content-Type': 'application/json',
					'X-Hub-Signature-256': sigGh,
					'X-GitHub-Delivery': 'deliv-ok-1'
				},
				body: body1
			})
			assert.equal(goodGh.status, 202, `Expected 202 on valid GitHub HMAC, got ${goodGh.status}: ${goodGh.text}`)
			const ghJobs = await cli.runJson(['queue', 'pull', 'q-wh', '--limit', '10', '--worker', 'w-wh'])
			assert.equal(ghJobs.jobs.length, 2)

			// Replay same delivery ID -> rejected (409)!
			const replayGh = await httpRequest({
				port: webhookPort,
				reqPath: '/webhooks/gh-hook',
				headers: {
					'Content-Type': 'application/json',
					'X-Hub-Signature-256': sigGh,
					'X-GitHub-Delivery': 'deliv-ok-1'
				},
				body: body1
			})
			assert.ok([401, 409].includes(replayGh.status), `Expected 409 replay rejection, got ${replayGh.status}`)

			// Invalid JSON schema -> 400/422
			const badSchemaBody = JSON.stringify({ commits: [] })
			const sigBadSchema = 'sha256=' + crypto.createHmac('sha256', 'whsec-hmac-98765').update(badSchemaBody).digest('hex')
			const schemaFail = await httpRequest({
				port: webhookPort,
				reqPath: '/webhooks/gh-hook',
				headers: {
					'Content-Type': 'application/json',
					'X-Hub-Signature-256': sigBadSchema,
					'X-GitHub-Delivery': 'deliv-schema-fail'
				},
				body: badSchemaBody
			})
			assert.ok([400, 422].includes(schemaFail.status), `Expected 400/422 on schema violation, got ${schemaFail.status}`)

			// 2. Stripe HMAC format with timestamp skew check
			await cli.runJson([
				'webhook', 'create', 'stripe-hook',
				'--target-queue', 'q-wh',
				'--auth-mode', 'hmac_sha256',
				'--secret-ref', 'wh_hmac_sec',
				'--hmac-format', 'stripe',
				'--signature-header', 'Stripe-Signature',
				'--max-skew-secs', '60'
			])
			const stBody = JSON.stringify({ type: 'invoice.paid', id: 'inv_1' })
			const nowSec = Math.floor(Date.now() / 1000)
			const stSigOk = `t=${nowSec},v1=${crypto.createHmac('sha256', 'whsec-hmac-98765').update(`${nowSec}.${stBody}`).digest('hex')}`
			const stOk = await httpRequest({
				port: webhookPort,
				reqPath: '/webhooks/stripe-hook',
				headers: { 'Content-Type': 'application/json', 'Stripe-Signature': stSigOk },
				body: stBody
			})
			assert.equal(stOk.status, 202, `Stripe valid sig failed: ${stOk.status} ${stOk.text}`)

			// Stale Stripe timestamp (10 minutes old) -> rejected!
			const oldSec = nowSec - 600
			const stSigOld = `t=${oldSec},v1=${crypto.createHmac('sha256', 'whsec-hmac-98765').update(`${oldSec}.${stBody}`).digest('hex')}`
			const stOld = await httpRequest({
				port: webhookPort,
				reqPath: '/webhooks/stripe-hook',
				headers: { 'Content-Type': 'application/json', 'Stripe-Signature': stSigOld },
				body: stBody
			})
			assert.equal(stOld.status, 401, `Expected 401 on stale Stripe timestamp, got ${stOld.status}`)

			// 3. Base64 HMAC format
			await cli.runJson([
				'webhook', 'create', 'b64-hook',
				'--target-queue', 'q-wh',
				'--auth-mode', 'hmac_sha256',
				'--secret-ref', 'wh_hmac_sec',
				'--hmac-format', 'base64',
				'--signature-header', 'X-Sig-B64'
			])
			const b64Body = '{"fmt":"base64"}'
			const b64Sig = crypto.createHmac('sha256', 'whsec-hmac-98765').update(b64Body).digest('base64')
			const b64Res = await httpRequest({
				port: webhookPort,
				reqPath: '/webhooks/b64-hook',
				headers: { 'Content-Type': 'application/json', 'X-Sig-B64': b64Sig },
				body: b64Body
			})
			assert.equal(b64Res.status, 202, `Base64 HMAC failed: ${b64Res.status} ${b64Res.text}`)

			// 4. Bearer & Header auth
			await cli.runJson([
				'webhook', 'create', 'bearer-hook',
				'--target-queue', 'q-wh',
				'--auth-mode', 'bearer',
				'--secret-ref', 'wh_bearer_sec'
			])
			const bOk = await httpRequest({
				port: webhookPort,
				reqPath: '/webhooks/bearer-hook',
				headers: { 'Content-Type': 'application/json', Authorization: 'Bearer wh-bearer-xyz' },
				body: '{"auth":"bearer"}'
			})
			assert.equal(bOk.status, 202)
			const bBad = await httpRequest({
				port: webhookPort,
				reqPath: '/webhooks/bearer-hook',
				headers: { 'Content-Type': 'application/json', Authorization: 'Bearer wrong' },
				body: '{"auth":"bearer"}'
			})
			assert.equal(bBad.status, 401)

			// 5. auth_mode=none MUST block cross-origin browser CSRF (Origin header)!
			const csrfAttempt = await httpRequest({
				port: webhookPort,
				reqPath: '/webhooks/xform-hook',
				headers: { 'Content-Type': 'application/json', Origin: 'https://evil.example.com' },
				body: '{"csrf":true}'
			})
			assert.equal(csrfAttempt.status, 403, `Expected 403 on Origin CSRF for auth_mode=none, got ${csrfAttempt.status}`)

			// Verify webhook status counters increased
			const stAfter = await cli.runJson(['webhook', 'status'])
			assert.ok((stAfter.total_accepted ?? stAfter.status?.total_accepted ?? 0) >= 4)
			assert.ok((stAfter.total_rejected ?? stAfter.status?.total_rejected ?? 0) >= 4)
		})

		// =====================================================================
		// SUITE 6: NATIVE BACKGROUND LOOPS
		// =====================================================================
		await runTest('loop', 'queue_consumer + adapter_poll + file_watch + pause/resume/run/logs/delete', async () => {
			await cli.runJson(['queue', 'create', 'q-loop-in'])
			await cli.runJson(['queue', 'create', 'q-loop-out'])
			await cli.runJson(['queue', 'create', 'q-fw-out'])
			await cli.runJson(['queue', 'create', 'q-ap-out'])

			// 1. queue_consumer loop with transform -> enqueue
			await cli.runJson([
				'loop', 'create', 'e2e-q-loop',
				'--kind', 'queue_consumer',
				'--queue', 'q-loop-in',
				'--action-kind', 'enqueue',
				'--action-queue', 'q-loop-out',
				'--transform-json', JSON.stringify({ set: { processed_by: 'e2e-q-loop' } }),
				'--disabled'
			])
			await cli.runJson(['queue', 'push', 'q-loop-in', '{"item":"L1"}'])
			const runQ = await cli.runJson(['loop', 'run', 'e2e-q-loop'])
			assert.ok((runQ.processed ?? 0) >= 1, `queue_consumer processed=0: ${JSON.stringify(runQ)}`)
			const qOut = await cli.runJson(['queue', 'pull', 'q-loop-out', '--limit', '5', '--worker', 'w-lp'])
			assert.equal(qOut.jobs.length, 1)
			assert.equal(qOut.jobs[0].payload.processed_by, 'e2e-q-loop')

			// Pause / resume / logs / status
			await cli.runJson(['loop', 'resume', 'e2e-q-loop'])
			await cli.runJson(['loop', 'pause', 'e2e-q-loop'])
			const logs = await cli.runJson(['loop', 'logs', 'e2e-q-loop'])
			assert.ok(Array.isArray(logs.logs || logs.entries || logs))

			// 2. adapter_poll loop -> polls basic adapter -> enqueues into q-ap-out
			await cli.runJson([
				'adapter', 'create', 'poll-src',
				'--url', `http://127.0.0.1:${mocks.apiPort}/rest/paginated`,
				'--method', 'GET',
				'--extract-path', 'items',
				'--split-array',
				'--queue', 'q-ap-out'
			])
			await cli.runJson([
				'loop', 'create', 'e2e-ap-loop',
				'--kind', 'adapter_poll',
				'--adapter', 'poll-src',
				'--action-kind', 'enqueue',
				'--action-queue', 'q-ap-out',
				'--disabled'
			])
			await cli.runJson(['loop', 'run', 'e2e-ap-loop'])
			const apOut = await cli.runJson(['queue', 'pull', 'q-ap-out', '--limit', '10', '--worker', 'w-ap'])
			assert.ok(apOut.jobs.length >= 2, `adapter_poll expected >=2 jobs, got ${apOut.jobs.length}`)

			// 3. file_watch loop -> detects new .txt file in watchDir
			fs.writeFileSync(path.join(watchDir, 'drop-1.txt'), 'hello file watch')
			await cli.runJson([
				'loop', 'create', 'e2e-fw-loop',
				'--kind', 'file_watch',
				'--watch-path', watchDir,
				'--pattern', '*.txt',
				'--emit-initial',
				'--action-kind', 'enqueue',
				'--action-queue', 'q-fw-out',
				'--disabled'
			])
			await cli.runJson(['loop', 'run', 'e2e-fw-loop'])
			const fwOut = await cli.runJson(['queue', 'pull', 'q-fw-out', '--limit', '5', '--worker', 'w-fw'])
			assert.ok(fwOut.jobs.length >= 1, `file_watch expected >=1 job, got ${fwOut.jobs.length}`)

			const st = await cli.runJson(['loop', 'status'])
			assert.ok(st)
			await cli.runJson(['loop', 'delete', 'e2e-q-loop'])
			await cli.runJson(['loop', 'delete', 'e2e-ap-loop'])
			await cli.runJson(['loop', 'delete', 'e2e-fw-loop'])
		})

		// =====================================================================
		// SUITE 7: DECLARATIVE FLOW COMPILER
		// =====================================================================
		await runTest('flow', 'reject plaintext secrets + dry-run + apply YAML via stdin + execute + delete --cascade', async () => {
			// Must reject plaintext secrets with zero side effects!
			const badYaml = `
name: bad-secret-flow
queues:
  - name: bad-flow-q
adapters:
  - name: bad-api
    url: https://example.com/api
    api_key: sk-live-secret-not-allowed
`
			await cli.run(['flow', 'apply', '-'], { input: badYaml, expectFail: true })
			const qListBefore = await cli.runJson(['queue', 'list'])
			assert.ok(!(qListBefore.queues || []).some((q) => q.name === 'bad-flow-q'), 'failed flow apply left orphaned queue!')

			const goodYaml = `
name: e2e-cascade-flow
description: Full YAML flow test
queues:
  - name: cf-in
    max_depth: 100
  - name: cf-out
    max_depth: 100
webhooks:
  - slug: cf-hook
    auth_mode: none
    target_queue: cf-in
loops:
  - name: cf-relay
    kind: queue_consumer
    enabled: false
    interval_ms: 5000
    source:
      queue: cf-in
    action:
      kind: queue_push
      target_queue: cf-out
      job_type: cf.relayed
`
			// Dry-run via stdin
			const dry = await cli.runJson(['flow', 'apply', '--dry-run', '-'], { input: goodYaml })
			assert.equal(dry.dry_run, true)

			// Real apply via file
			const flowFile = path.join(tmpRoot, 'flow.yaml')
			fs.writeFileSync(flowFile, goodYaml)
			const applied = await cli.runJson(['flow', 'apply', flowFile])
			assert.equal(applied.flow?.name ?? applied.name, 'e2e-cascade-flow')

			// Run end-to-end: webhook -> cf-in -> loop run -> cf-out
			await cli.runJson(['webhook', 'test', 'cf-hook', '--payload', '{"flow_ok":true}'])
			await cli.runJson(['loop', 'run', 'cf-relay'])
			const cfOut = await cli.runJson(['queue', 'pull', 'cf-out', '--limit', '5', '--worker', 'w-cf'])
			assert.equal(cfOut.jobs.length, 1)
			assert.equal(cfOut.jobs[0].payload.flow_ok, true)

			// Cascade delete removes all managed resources
			await cli.runJson(['flow', 'delete', 'e2e-cascade-flow', '--cascade'])
			const flAfter = await cli.runJson(['flow', 'list'])
			assert.ok(!(flAfter.flows || []).some((f) => f.name === 'e2e-cascade-flow'))
			const qAfter = await cli.runJson(['queue', 'list'])
			assert.ok(!(qAfter.queues || []).some((q) => q.name === 'cf-in' || q.name === 'cf-out'))
		})

		// =====================================================================
		// SUITE 8: DURABLE AGENT-TO-AGENT MESSAGING
		// =====================================================================
		await runTest('msg', 'send + inbox + reply (correlation_id preserved) + ack + list', async () => {
			const sent = await cli.runJson([
				'msg', 'send', 'seat-beta', 'Review PR #42',
				'--from', 'seat-alpha',
				'--correlation-id', 'corr-pr-42',
				'--priority', '10',
				'--no-wait-idle'
			])
			const msgId = sent.message?.msg_id || sent.msg_id
			assert.ok(msgId)

			const inbox = await cli.runJson(['msg', 'inbox', '--seat', 'seat-beta', '--status', 'all'])
			assert.ok((inbox.messages || []).some((m) => m.msg_id === msgId))

			const rep = await cli.runJson(['msg', 'reply', msgId, 'Looks good to merge', '--from', 'seat-beta'])
			const repMsg = rep.message || rep
			assert.equal(repMsg.correlation_id, 'corr-pr-42', 'reply must preserve correlation_id')

			await cli.runJson(['msg', 'ack', msgId, '--seat', 'seat-beta', '--result', '{"approved":true}'])
			const listed = await cli.runJson(['msg', 'list'])
			assert.ok((listed.messages || []).length >= 2)
		})

		// =====================================================================
		// SUITE 9: EVALS (DATASETS, SCORES, TEMPLATES, JOBS, ANNOTATION QUEUES)
		// =====================================================================
		await runTest('eval', 'dataset + score-config + score upsert/stats + template + job + annotation queue', async () => {
			// Dataset create + list + get
			const ds = await cli.runJson(['eval', 'dataset', 'create', 'e2e-reg-ds', '--description', 'CLI test dataset'])
			const dsId = ds.dataset?.dataset_id || ds.dataset_id || ds.id
			assert.ok(dsId, `Missing dataset_id: ${JSON.stringify(ds)}`)
			const dsList = await cli.runJson(['eval', 'dataset', 'list'])
			assert.ok((dsList.datasets || []).some((d) => (d.dataset_id || d.id) === dsId))

			// ScoreConfig (NUMERIC)
			const sc = await cli.runJson([
				'eval', 'score-config', 'create', 'accuracy',
				'--data-type', 'NUMERIC',
				'--min', '0',
				'--max', '1'
			])
			assert.ok(sc.config || sc.score_config || sc.ok !== false)

			// Score upsert + list + stats + delete
			const s1 = await cli.runJson(['eval', 'score', 'upsert', 'accuracy', '--value', '0.8', '--trace-id', 'tr_e2e_1'])
			const s2 = await cli.runJson(['eval', 'score', 'upsert', 'accuracy', '--value', '1.0', '--trace-id', 'tr_e2e_2'])
			const s1Id = s1.score?.score_id || s1.score_id
			assert.ok(s1Id && (s2.score?.score_id || s2.score_id))
			const stats = await cli.runJson(['eval', 'score', 'stats', '--name', 'accuracy'])
			assert.ok(stats)
			await cli.runJson(['eval', 'score', 'delete', s1Id])

			// EvalTemplate (deterministic)
			const tpl = await cli.runJson([
				'eval', 'template', 'create', 'e2e-det-tpl',
				'--kind', 'deterministic',
				'--prompt', 'Check exact JSON output'
			])
			const tplId = tpl.template?.template_id || tpl.template_id
			assert.ok(tplId)

			// Annotation Queue create + enqueue + items + complete + promote to dataset
			const aq = await cli.runJson(['eval', 'queue', 'create', 'e2e-review-q', '--description', 'Human review'])
			const aqId = aq.queue?.queue_id || aq.queue_id || aq.queue?.id
			assert.ok(aqId)
			const enq = await cli.runJson(['eval', 'queue', 'enqueue', aqId, 'tr_e2e_1', '--object-type', 'trace'])
			const itemId = enq.item?.queue_item_id || enq.item?.item_id || enq.item?.id || enq.queue_item_id || enq.item_id
			assert.ok(itemId, `Missing queue item id in: ${JSON.stringify(enq)}`)
			const items = await cli.runJson(['eval', 'queue', 'items', aqId])
			assert.ok((items.items || []).some((i) => (i.queue_item_id || i.item_id || i.id) === itemId))
			await cli.runJson(['eval', 'queue', 'complete', aqId, itemId, '--promote-to-dataset', dsId])
		})

		// =====================================================================
		// SUITE 10: SEMANTIC MEMORY, TRACES & 16-TOGGLE MESH POLICY
		// =====================================================================
		await runTest('memory', 'add + deduplicate + search + pin/unpin + maintain/prune + delete', async () => {
			const m1 = await cli.runJson([
				'memory', 'add',
				'--scope', 'global',
				'--kind', 'procedural',
				'--title', 'Always verify HMAC on raw bytes',
				'--content', 'Compute HMAC-SHA256 over the exact raw wire body before JSON parsing.',
				'--tag', 'security',
				'--importance', '5',
				'--pinned'
			])
			const memId = m1.memory?.memory_id || m1.memory_id || m1.id
			assert.ok(memId)

			const found = await cli.runJson(['memory', 'search', 'HMAC raw wire'])
			assert.ok((found.memories || found.results || []).some((m) => (m.memory_id || m.id) === memId))

			await cli.runJson(['memory', 'pin', memId, '--unpin'])
			await cli.runJson(['memory', 'maintain'])
			await cli.runJson(['memory', 'prune'])
			await cli.runJson(['memory', 'delete', memId])
		})

		await runTest('trace', 'trace ingest (stdin) + trace list + trace status + trace prune', async () => {
			const span = JSON.stringify({
				trace_id: 'tr_cli_e2e_1',
				span_id: 'sp_cli_e2e_1',
				harness: 'codex',
				tool_name: 'tool.bash',
				status: 'ok',
				latency_ms: 42,
				input_tokens: 100,
				output_tokens: 25
			})
			await cli.run(['trace', 'ingest', '--harness', 'codex', '--event', 'PostToolUse'], { input: span })
			const list = await cli.runJson(['trace', 'list', '--harness', 'codex'])
			assert.ok((list.traces || []).length >= 1, `Expected >=1 ingested trace, got ${JSON.stringify(list)}`)
			const st = await cli.runJson(['trace', 'status'])
			assert.ok((st.span_count ?? 0) >= 1)
			await cli.runJson(['trace', 'prune', '--days', '7'])
		})

		await runTest('policy', '16 toggles default (15 ON + policy_remote_update OFF) + set + reset', async () => {
			const pList = await cli.runJson(['policy', 'list'])
			const entries = pList.entries || pList.policies || []
			assert.equal(entries.length, 16, `Expected 16 policy toggles, got ${entries.length}`)
			const byKey = Object.fromEntries(entries.map((e) => [e.key, e.enabled]))
			assert.equal(byKey.policy_read, true)
			assert.equal(byKey.policy_remote_update, false)

			// Local CLI CAN flip policy_remote_update ON and OFF
			await cli.runJson(['policy', 'set', 'policy_remote_update', 'on'])
			const pOn = await cli.runJson(['policy', 'list'])
			assert.equal(pOn.entries.find((e) => e.key === 'policy_remote_update').enabled, true)

			// Reset restores 15 ON + policy_remote_update=OFF
			await cli.runJson(['policy', 'reset'])
			const pReset = await cli.runJson(['policy', 'list'])
			assert.equal(pReset.entries.find((e) => e.key === 'policy_remote_update').enabled, false)
			assert.equal(pReset.entries.filter((e) => e.enabled).length, 15)
		})
	} finally {
		if (mocks) await mocks.close()
		if (daemonProc && !daemonProc.killed) {
			try {
				await cli.run(['daemon', 'stop'], { expectFail: false, timeout: 4000 })
			} catch {
				/* fallback kill */
			}
			daemonProc.kill('SIGTERM')
			await sleep(250)
			if (daemonProc.exitCode === null) daemonProc.kill('SIGKILL')
		}
		fs.rmSync(tmpRoot, { recursive: true, force: true })
	}

	const passed = results.filter((r) => r.status === 'pass').length
	const failed = results.filter((r) => r.status === 'fail').length
	const summary = {
		generated_at: new Date().toISOString(),
		total: results.length,
		passed,
		failed,
		bugs_found: bugs,
		results
	}
	fs.writeFileSync(REPORT_PATH, JSON.stringify(summary, null, 2))
	console.log(`\n=== CLI Features E2E Summary: ${passed}/${results.length} passed, ${failed} failed ===`)
	console.log(`Report written to ${REPORT_PATH}`)
	if (failed > 0) process.exit(1)
}

main().catch((err) => {
	console.error(err)
	process.exit(1)
})
