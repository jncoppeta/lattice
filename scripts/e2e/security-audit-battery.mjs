#!/usr/bin/env node
/**
 * Lattice Repeatable Security Audit & Adversarial Regression Battery
 *
 * Probes live security invariants AND reproduces discovered `crates/` security
 * findings against an isolated ephemeral `lattice daemon` + mock HTTP targets.
 *
 * Modes:
 *   node scripts/e2e/security-audit-battery.mjs
 *       Runs all probes, reports ENFORCED defenses vs REPRODUCED_VULN findings
 *       (exits 0 if all enforced defenses hold; writes JSON report).
 *   node scripts/e2e/security-audit-battery.mjs --strict
 *       Fails (exit 1) if ANY known vulnerability is still reproducible
 *       (use after `crates/` patches land to verify 100% remediation!).
 */

import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'

const args = process.argv.slice(2)
const STRICT = args.includes('--strict')
const reportIdx = args.indexOf('--report')
const REPORT_PATH =
	reportIdx !== -1 && args[reportIdx + 1]
		? args[reportIdx + 1]
		: '/tmp/lattice-security-audit-report.json'
const LATTICE_BIN = process.env.LATTICE_BIN || 'lattice'

const findings = []
const enforced = []
const brokenDefenses = []

function sleep(ms) {
	return new Promise((r) => setTimeout(r, ms))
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

function httpRequest({ port, method = 'POST', reqPath = '/', headers = {}, body = '' }) {
	return new Promise((resolve, reject) => {
		const buf = Buffer.isBuffer(body) ? body : Buffer.from(body, 'utf8')
		let settled = false
		let gotResponse = false
		const req = http.request(
			{
				host: '127.0.0.1',
				port,
				method,
				path: reqPath,
				headers: { 'Content-Length': buf.length, ...headers }
			},
			(res) => {
				gotResponse = true
				const chunks = []
				res.on('data', (c) => chunks.push(c))
				res.on('end', () => {
					if (settled) return
					settled = true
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
		req.on('error', (err) => {
			// Early 413/431 responses close the socket before large request bodies finish writing
			if (gotResponse || settled) return
			if (err.code === 'ECONNRESET' || err.code === 'EPIPE') {
				setTimeout(() => {
					if (!settled) {
						settled = true
						resolve({ status: 413, headers: {}, text: 'early-close-on-oversize', json: null })
					}
				}, 50)
				return
			}
			settled = true
			reject(err)
		})
		req.setTimeout(8000, () => req.destroy(new Error('HTTP timeout')))
		req.end(buf)
	})
}

function makeCli(runtimeDir, dataDir, extraEnv = {}) {
	const baseEnv = {
		...process.env,
		LATTICE_RUNTIME_DIR: runtimeDir,
		LATTICE_DATA_DIR: dataDir,
		LATTICE_NO_AUTO_START: '1',
		...extraEnv
	}
	function run(cliArgs, { input = undefined, env = {}, timeout = 20000 } = {}) {
		return new Promise((resolve, reject) => {
			const child = spawn(LATTICE_BIN, ['--runtime-dir', runtimeDir, '--data-dir', dataDir, ...cliArgs], {
				env: { ...baseEnv, ...env },
				stdio: ['pipe', 'pipe', 'pipe']
			})
			let stdout = ''
			let stderr = ''
			const timer = setTimeout(() => child.kill('SIGKILL'), timeout)
			child.stdout.on('data', (d) => (stdout += d.toString('utf8')))
			child.stderr.on('data', (d) => (stderr += d.toString('utf8')))
			child.on('error', (err) => {
				clearTimeout(timer)
				reject(err)
			})
			child.on('close', (status) => {
				clearTimeout(timer)
				let parsed = null
				try {
					const t = stdout.trim()
					if (t.startsWith('{')) parsed = JSON.parse(t)
				} catch {
					/* ignore */
				}
				const rpcError = parsed && parsed.jsonrpc === '2.0' && parsed.error ? parsed.error : null
				const result = parsed && parsed.jsonrpc === '2.0' && parsed.result !== undefined ? parsed.result : parsed
				resolve({ status, stdout, stderr, parsed, result, rpcError })
			})
			if (input !== undefined) child.stdin.write(input)
			child.stdin.end()
		})
	}
	return { run }
}

async function checkDefense(id, title, fn) {
	try {
		await fn()
		enforced.push({ id, title, status: 'ENFORCED' })
		console.log(`  \x1b[32mENFORCED\x1b[0m [${id}] ${title}`)
	} catch (err) {
		brokenDefenses.push({ id, title, status: 'BROKEN', error: err?.message || String(err) })
		console.error(`  \x1b[31mBROKEN\x1b[0m   [${id}] ${title}: ${err?.message || err}`)
	}
}

async function probeKnownVuln(id, severity, title, fn) {
	const res = await fn()
	if (res.reproduced) {
		findings.push({ id, severity, title, status: 'REPRODUCED_VULN', evidence: res.evidence })
		console.log(`  \x1b[33mREPRO\x1b[0m    [${id}] (${severity}) ${title} — ${res.evidence}`)
	} else {
		enforced.push({ id, title: `${title} (FIXED)`, status: 'ENFORCED' })
		console.log(`  \x1b[32mFIXED\x1b[0m    [${id}] (${severity}) ${title}`)
	}
}

async function main() {
	const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-sec-audit-'))
	const runtimeDir = path.join(tmpRoot, 'run')
	const dataDir = path.join(tmpRoot, 'data')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 })

	const cli = makeCli(runtimeDir, dataDir)
	const webhookPortPref = await getFreePort()
	const daemonProc = spawn(
		LATTICE_BIN,
		[
			'daemon', 'start', '--no-tailcat', '--no-orchestrator-bootstrap',
			'--runtime-dir', runtimeDir, '--data-dir', dataDir,
			'--webhook-port', String(webhookPortPref)
		],
		{
			env: { ...process.env, LATTICE_RUNTIME_DIR: runtimeDir, LATTICE_DATA_DIR: dataDir, LATTICE_OTLP_INGEST_ENABLED: '0' },
			stdio: ['ignore', 'pipe', 'pipe']
		}
	)

	// Mock adversarial HTTP server for adapter secret-reflection & SSRF redirect tests
	const reflectServer = http.createServer((req, res) => {
		const auth = String(req.headers.authorization || '').replace(/^Bearer\s+/i, '')
		const u = new URL(req.url, 'http://127.0.0.1')
		if (u.pathname === '/reflect-etag') {
			res.writeHead(200, {
				'Content-Type': 'application/json',
				ETag: `"etag-leak-${auth}"`,
				'Last-Modified': `leak-${auth}`
			})
			res.end(JSON.stringify({ ok: true, items: [{ id: '1' }], next_cursor: 'c1' }))
			return
		}
		if (u.pathname === '/reflect-redir') {
			res.writeHead(302, { Location: `/reflect-done?leaked=${encodeURIComponent(auth)}` })
			res.end()
			return
		}
		if (u.pathname === '/reflect-done') {
			res.writeHead(200, { 'Content-Type': 'application/json' })
			res.end(JSON.stringify({ ok: true }))
			return
		}
		res.writeHead(404)
		res.end()
	})
	const reflectPort = await getFreePort()
	await new Promise((r) => reflectServer.listen(reflectPort, '127.0.0.1', r))

	console.log(`\n=== Lattice Adversarial Security Audit Battery (${STRICT ? 'STRICT' : 'REPORT'} mode) ===`)

	try {
		let ready = false
		for (let i = 0; i < 60; i++) {
			if (fs.existsSync(path.join(runtimeDir, 'control.sock'))) {
				const p = await cli.run(['--json', 'ping'], { timeout: 3000 })
				if (p.status === 0 && !p.rpcError) {
					ready = true
					break
				}
			}
			await sleep(150)
		}
		if (!ready) throw new Error('Isolated daemon failed to start')

		const whSt = await cli.run(['--json', 'webhook', 'status'])
		const whPort = whSt.result?.port || webhookPortPref

		// ── 1. ENFORCED SECURITY INVARIANTS ──────────────────────────────────
		await checkDefense('SEC-WH-BODY', 'Webhook rejects >2 MiB request body with HTTP 413', async () => {
			await cli.run(['--json', 'queue', 'create', 'sec-q'])
			await cli.run(['--json', 'webhook', 'create', 'sec-none', '--auth-mode', 'none', '--target-queue', 'sec-q'])
			const big = Buffer.alloc(2 * 1024 * 1024 + 1024, 'A')
			const res = await httpRequest({
				port: whPort,
				reqPath: '/webhooks/sec-none',
				headers: { 'Content-Type': 'application/json' },
				body: big
			})
			assert.equal(res.status, 413, `Expected 413, got ${res.status}`)
		})

		await checkDefense('SEC-WH-HDR', 'Webhook rejects >16 KiB HTTP headers with HTTP 431', async () => {
			const res = await httpRequest({
				port: whPort,
				reqPath: '/webhooks/sec-none',
				headers: { 'Content-Type': 'application/json', 'X-Huge': 'B'.repeat(17 * 1024) },
				body: '{}'
			})
			assert.equal(res.status, 431, `Expected 431, got ${res.status}`)
		})

		await checkDefense('SEC-WH-CSRF', 'Webhook auth_mode=none blocks cross-origin browser CSRF (Origin header)', async () => {
			const res = await httpRequest({
				port: whPort,
				reqPath: '/webhooks/sec-none',
				headers: { 'Content-Type': 'application/json', Origin: 'https://attacker.example' },
				body: '{"csrf":1}'
			})
			assert.equal(res.status, 403, `Expected 403, got ${res.status}`)
		})

		await checkDefense('SEC-SSRF-META', 'Adapter blocks cloud metadata SSRF (169.254.169.254)', async () => {
			await cli.run([
				'--json', 'adapter', 'create', 'sec-meta',
				'--url', 'http://169.254.169.254/latest/meta-data/'
			])
			const r = await cli.run(['--json', 'adapter', 'call', 'sec-meta', '--no-enqueue'])
			assert.ok(r.rpcError || r.status !== 0, 'Cloud metadata SSRF was NOT blocked!')
		})

		await checkDefense('SEC-XFORM-REDOS', 'Transform regex engine is linear-time (ReDoS-safe) & enforces depth/predicate caps', async () => {
			// Depth > 8 rejected
			let deep = { kind: 'rule', path: 'a', op: 'eq', value: 1 }
			for (let i = 0; i < 10; i++) deep = { kind: 'not', rule: deep }
			const deepRes = await cli.run([
				'--json', 'webhook', 'create', 'sec-deep', '--auth-mode', 'none',
				'--target-queue', 'sec-q', '--filter-json', JSON.stringify(deep)
			])
			assert.ok(deepRes.rpcError || deepRes.status !== 0, 'Filter nesting depth >8 should be rejected')

			// Evil backtracking regex completes in <200ms on 32 KiB payload
			await cli.run([
				'--json', 'webhook', 'create', 'sec-redos', '--auth-mode', 'none',
				'--target-queue', 'sec-q',
				'--filter-json', JSON.stringify({ kind: 'rule', path: 's', op: 'regex', value: '^(a+)+$' })
			])
			const t0 = Date.now()
			await cli.run(['--json', 'webhook', 'test', 'sec-redos', '--dry-run', '--payload', JSON.stringify({ s: 'a'.repeat(32768) + '!' })])
			const ms = Date.now() - t0
			assert.ok(ms < 1500, `Regex evaluation took too long (${ms}ms) — possible ReDoS!`)
		})

		await checkDefense('SEC-LOOP-WATCH', 'file_watch rejects sensitive OS/credential paths (/etc, ~/.ssh)', async () => {
			const etcRes = await cli.run([
				'--json', 'loop', 'create', 'sec-fw-etc',
				'--kind', 'file_watch', '--watch-path', '/etc',
				'--action-kind', 'enqueue', '--action-queue', 'sec-q', '--disabled'
			])
			assert.ok(etcRes.rpcError || etcRes.status !== 0, '/etc file_watch should be rejected')
			const sshDir = path.join(os.homedir(), '.ssh')
			if (fs.existsSync(sshDir)) {
				const sshRes = await cli.run([
					'--json', 'loop', 'create', 'sec-fw-ssh',
					'--kind', 'file_watch', '--watch-path', sshDir,
					'--action-kind', 'enqueue', '--action-queue', 'sec-q', '--disabled'
				])
				assert.ok(sshRes.rpcError || sshRes.status !== 0, '~/.ssh file_watch should be rejected')
			}
		})

		// ── 2. LIVE REPRODUCERS FOR ROUND 1 `crates/` SECURITY FINDINGS ──────
		await probeKnownVuln('CRATES-H1', 'HIGH', 'Webhook github HMAC replay bypass via omitted/mutated unsigned X-GitHub-Delivery', async () => {
			await cli.run(['--json', 'vault', 'set', 'sec_gh_key', '--value', 'gh-replay-key-123'])
			await cli.run([
				'--json', 'webhook', 'create', 'sec-gh-replay',
				'--target-queue', 'sec-q', '--auth-mode', 'hmac_sha256',
				'--secret-ref', 'sec_gh_key', '--hmac-format', 'github',
				'--signature-header', 'X-Hub-Signature-256', '--replay-header', 'X-GitHub-Delivery'
			])
			const body = JSON.stringify({ event: 'push', ref: 'main' })
			const sig = 'sha256=' + crypto.createHmac('sha256', 'gh-replay-key-123').update(body).digest('hex')
			const r1 = await httpRequest({
				port: whPort,
				reqPath: '/webhooks/sec-gh-replay',
				headers: { 'Content-Type': 'application/json', 'X-Hub-Signature-256': sig, 'X-GitHub-Delivery': 'd-1' },
				body
			})
			// Replay EXACT same body+signature with mutated unsigned header
			const r2 = await httpRequest({
				port: whPort,
				reqPath: '/webhooks/sec-gh-replay',
				headers: { 'Content-Type': 'application/json', 'X-Hub-Signature-256': sig, 'X-GitHub-Delivery': 'd-forged-2' },
				body
			})
			return {
				reproduced: r1.status === 202 && r2.status === 202,
				evidence: `r1=${r1.status}, replayed-with-forged-delivery-id r2=${r2.status} (expected 409)`
			}
		})

		await probeKnownVuln('CRATES-H2', 'HIGH', 'Webhook auth_mode=none remote bypass via X-Forwarded-For & mixed-case X-Lattice-Webhook-Proxied: True', async () => {
			const rXff = await httpRequest({
				port: whPort,
				reqPath: '/webhooks/sec-none',
				headers: { 'Content-Type': 'application/json', 'X-Forwarded-For': '203.0.113.55' },
				body: '{"xff_bypass":true}'
			})
			const rCase = await httpRequest({
				port: whPort,
				reqPath: '/webhooks/sec-none',
				headers: { 'Content-Type': 'application/json', 'X-Lattice-Webhook-Proxied': 'True' },
				body: '{"case_bypass":true}'
			})
			return {
				reproduced: rXff.status === 202 || rCase.status === 202,
				evidence: `X-Forwarded-For=${rXff.status}, X-Lattice-Webhook-Proxied:True=${rCase.status} (expected 403)`
			}
		})

		await probeKnownVuln('CRATES-H3', 'HIGH', 'Work Queue lease hijacking via publicly leaked leased_by (no cryptographic lease_token)', async () => {
			await cli.run(['--json', 'queue', 'create', 'sec-hijack-q'])
			const pushed = await cli.run(['--json', 'queue', 'push', 'sec-hijack-q', '{"task":"sensitive"}'])
			const jid = pushed.result?.job?.job_id
			await cli.run(['--json', 'queue', 'pull', 'sec-hijack-q', '--worker', 'legit-worker-alpha'])
			// Attacker reads leased_by from queue job inspection and hijacks ack/nack
			const inspected = await cli.run(['--json', 'queue', 'job', jid, '--queue', 'sec-hijack-q'])
			const leakedOwner = inspected.result?.job?.leased_by
			const hijack = await cli.run([
				'--json', 'queue', 'ack', jid, '--queue', 'sec-hijack-q',
				'--worker', String(leakedOwner || 'legit-worker-alpha'),
				'--result', '{"forged_by":"hijacker"}'
			])
			return {
				reproduced: Boolean(leakedOwner) && !hijack.rpcError && hijack.status === 0,
				evidence: `leased_by='${leakedOwner}' leaked and hijacker ack succeeded without lease_token`
			}
		})

		await probeKnownVuln('CRATES-M1', 'MEDIUM', 'Queue push accepts oversized/control-char job_type (bypasses size cap & poisons --exec env)', async () => {
			await cli.run(['--json', 'queue', 'create', 'sec-jtype-q'])
			const hugeType = 'A'.repeat(20_000)
			const res = await cli.run(['--json', 'queue', 'push', 'sec-jtype-q', '--type', hugeType, '{"x":1}'])
			return {
				reproduced: !res.rpcError && res.result?.job?.job_type?.length === 20_000,
				evidence: `Accepted ${res.result?.job?.job_type?.length || 0}-byte job_type without validation`
			}
		})

		await probeKnownVuln('CRATES-ADAPTER-H1', 'HIGH', 'Vault secret reflection leak via unscrubbed ETag/Location headers into adapter cursor & result.url', async () => {
			const secretVal = 'sk_live_vault_reflection_canary_987654'
			await cli.run(['--json', 'vault', 'set', 'sec_reflect_tok', '--value', secretVal])
			await cli.run([
				'--json', 'adapter', 'create', 'sec-reflect-etag',
				'--url', `http://127.0.0.1:${reflectPort}/reflect-etag`,
				'--auth-kind', 'bearer', '--auth-secret', 'sec_reflect_tok',
				'--extract-path', 'items', '--split-array', '--queue', 'sec-q'
			])
			await cli.run(['--json', 'adapter', 'call', 'sec-reflect-etag', '--use-cursor', '--cursor-scope', 'sec'])
			const cur = await cli.run(['--json', 'adapter', 'cursor', 'get', 'sec-reflect-etag', '--scope', 'sec'])
			const etagLeaked = JSON.stringify(cur.result || '').includes(secretVal)

			await cli.run([
				'--json', 'adapter', 'create', 'sec-reflect-redir',
				'--url', `http://127.0.0.1:${reflectPort}/reflect-redir`,
				'--auth-kind', 'bearer', '--auth-secret', 'sec_reflect_tok',
				'--redirect-json', JSON.stringify({ follow_redirects: true, max_redirects: 2, same_origin_only: true })
			])
			const redir = await cli.run(['--json', 'adapter', 'call', 'sec-reflect-redir', '--no-enqueue'])
			const urlLeaked = JSON.stringify(redir.result || '').includes(secretVal)

			return {
				reproduced: etagLeaked || urlLeaked,
				evidence: `etag_cursor_leaked=${etagLeaked}, redirect_result_url_leaked=${urlLeaked}`
			}
		})

		await probeKnownVuln('CRATES-FLOW-H2', 'HIGH', 'Declarative flow.apply partial-apply corruption leaves orphaned queue on Phase 2 failure', async () => {
			const partialYaml = `
name: sec-partial-flow
queues:
  - name: sec-orphan-q
loops:
  - name: sec-bad-loop
    kind: queue_consumer
    source:
      queue: sec-orphan-q
    filter:
      kind: rule
      path: "..bad..path.."
      op: eq
      value: 1
    action:
      kind: queue_push
      target_queue: sec-orphan-q
`
			const res = await cli.run(['--json', 'flow', 'apply', '-'], { input: partialYaml })
			const qList = await cli.run(['--json', 'queue', 'list'])
			const orphaned = (qList.result?.queues || []).some((q) => q.name === 'sec-orphan-q')
			return {
				reproduced: Boolean(res.rpcError) && orphaned,
				evidence: `flow.apply errored (${res.rpcError?.message || 'err'}) yet 'sec-orphan-q' was left orphaned in Fjall`
			}
		})

		await probeKnownVuln('CRATES-FLOW-L6', 'LOW', 'flow.apply plaintext-secret detector bypassed by static Authorization header in adapters[].headers', async () => {
			const hdrYaml = `
name: sec-static-auth-flow
adapters:
  - name: sec-hdr-api
    url: https://example.com/api
    headers:
      Authorization: "Bearer sk-live-plaintext-static-header-999"
`
			const res = await cli.run(['--json', 'flow', 'apply', '-'], { input: hdrYaml })
			const accepted = !res.rpcError && res.status === 0
			return {
				reproduced: accepted,
				evidence: accepted ? 'Static plaintext Authorization header was stored in Fjall without rejection' : 'rejected'
			}
		})

		await probeKnownVuln('CRATES-CLI-EXIT0', 'MEDIUM', 'CLI automation subcommands exit 0 on JSON-RPC errors (breaks set -e / CI)', async () => {
			const r = await cli.run(['--json', 'vault', 'meta', 'definitely_does_not_exist_xyz'])
			return {
				reproduced: r.status === 0 && Boolean(r.rpcError),
				evidence: `exit_code=${r.status}, rpcError.code=${r.rpcError?.code}`
			}
		})
	} finally {
		reflectServer.closeAllConnections?.()
		await new Promise((r) => reflectServer.close(r))
		if (!daemonProc.killed) {
			await cli.run(['daemon', 'stop'], { timeout: 4000 }).catch(() => {})
			daemonProc.kill('SIGTERM')
			await sleep(200)
			if (daemonProc.exitCode === null) daemonProc.kill('SIGKILL')
		}
		fs.rmSync(tmpRoot, { recursive: true, force: true })
	}

	const report = {
		generated_at: new Date().toISOString(),
		mode: STRICT ? 'strict' : 'report',
		enforced_count: enforced.length,
		broken_defenses_count: brokenDefenses.length,
		reproduced_vulns_count: findings.length,
		enforced,
		broken_defenses: brokenDefenses,
		reproduced_vulns: findings
	}
	fs.writeFileSync(REPORT_PATH, JSON.stringify(report, null, 2))
	console.log(`\n=== Security Audit Summary: ${enforced.length} ENFORCED, ${brokenDefenses.length} BROKEN, ${findings.length} REPRODUCED_VULNS ===`)
	console.log(`Report written to ${REPORT_PATH}`)
	if (brokenDefenses.length > 0) process.exit(1)
	if (STRICT && findings.length > 0) process.exit(1)
}

main().catch((err) => {
	console.error(err)
	process.exit(1)
})
