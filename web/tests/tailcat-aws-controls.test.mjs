import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'

async function getFreePort() {
	return new Promise((resolve, reject) => {
		const s = net.createServer()
		s.listen(0, '127.0.0.1', () => {
			const port = s.address().port
			s.close(() => resolve(port))
		})
		s.on('error', reject)
	})
}

async function waitForHttp(url, timeoutMs = 8000) {
	const deadline = Date.now() + timeoutMs
	while (Date.now() < deadline) {
		try {
			const res = await fetch(url)
			if (res.status > 0) return true
		} catch {
			/* wait */
		}
		await new Promise((r) => setTimeout(r, 80))
	}
	throw new Error(`Timed out waiting for ${url}`)
}

test('Tailcat Web UI API enforces single-peer registry, revocation, DERP private validation, and blocks bad/MITM tc... addresses', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-tc-aws-ui-'))
	const port = await getFreePort()
	const runtimeDir = path.join(tmpDir, 'runtime')
	const stateDir = path.join(tmpDir, 'state')
	const dataDir = path.join(tmpDir, 'data')
	const xdgConfig = path.join(tmpDir, 'config')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(xdgConfig, { recursive: true, mode: 0o700 })

	// Minimal mock daemon UDS so server.mjs completes startup in <100ms
	const token = 'test-aws-ctrl-token'
	fs.writeFileSync(path.join(runtimeDir, 'control.token'), `${token}\n`, { mode: 0o600 })
	const daemonServer = net.createServer((sock) => {
		let buf = ''
		sock.on('data', (chunk) => {
			buf += chunk.toString('utf8')
			let nl
			while ((nl = buf.indexOf('\n')) !== -1) {
				const line = buf.slice(0, nl).trim()
				buf = buf.slice(nl + 1)
				if (!line) continue
				const msg = JSON.parse(line)
				sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { ok: true, policy: {} } })}\n`)
			}
		})
	})
	await new Promise((resolve) => daemonServer.listen(path.join(runtimeDir, 'control.sock'), resolve))

	const repoRoot = path.resolve(import.meta.dirname, '..', '..')
	const releaseBin = path.join(repoRoot, 'target', 'release', 'lattice')
	const debugBin = path.join(repoRoot, 'target', 'debug', 'lattice')
	const latticeBin = fs.existsSync(releaseBin) ? releaseBin : debugBin

	const child = spawn(process.execPath, [path.join(repoRoot, 'web', 'server.mjs')], {
		env: {
			...process.env,
			PORT: String(port),
			LATTICE_HOST: '127.0.0.1',
			LATTICE_MTLS: '0',
			LATTICE_HEADLESS: '0',
			LATTICE_RUNTIME_DIR: runtimeDir,
			LATTICE_STATE_DIR: stateDir,
			LATTICE_DATA_DIR: dataDir,
			LATTICE_NETWORK_SETTINGS: path.join(tmpDir, 'network.json'),
			LATTICE_SKIP_DAEMON_START: '1',
			LATTICE_SKIP_HARNESS_SYNC: '1',
			LATTICE_SKIP_USAGE_POLLER: '1',
			LATTICE_MESH: '0',
			XDG_CONFIG_HOME: xdgConfig,
			LATTICE_TAILCAT_PEERS_FILE: path.join(xdgConfig, 'lattice', 'tailcat', 'peers.json'),
			LATTICE_TAILCAT_DERP_CONFIG: path.join(xdgConfig, 'lattice', 'tailcat', 'derp-config.json'),
			...(fs.existsSync(latticeBin) ? { LATTICE_BIN: latticeBin } : {})
		},
		stdio: ['ignore', 'pipe', 'pipe']
	})

	try {
		const base = `http://127.0.0.1:${port}`
		await waitForHttp(`${base}/api/health`)

		// 1. Pair window + single-peer allowlist + 2nd-peer 409 conflict + live revoke
		const pairRes = await fetch(`${base}/api/tailcat/pair`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ window_secs: 300, allow_multi: false })
		})
		assert.equal(pairRes.status, 200)
		const pairJson = await pairRes.json()
		assert.equal(pairJson.mode, 'pair_once')
		assert.ok(pairJson.pair_window_remaining_secs >= 295)

		const k1 = `nodekey:${'11'.repeat(32)}`
		const k2 = `nodekey:${'22'.repeat(32)}`

		const allow1 = await fetch(`${base}/api/tailcat/allow`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ pubkey: k1, label: 'aws-controller-1' })
		})
		assert.equal(allow1.status, 200)
		const allow1Json = await allow1.json()
		assert.equal(allow1Json.pair_window_until_unix, 0, 'pair_once closes window after 1st peer')

		// Second peer MUST be rejected with 409 in pair_once mode
		const allow2 = await fetch(`${base}/api/tailcat/allow`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ pubkey: k2, label: 'unauthorized-ui-2' })
		})
		assert.equal(allow2.status, 409)

		// Revoking peer 1 succeeds and allows onboarding replacement peer 2
		const rev = await fetch(`${base}/api/tailcat/revoke`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ target: 'aws-controller-1' })
		})
		assert.equal(rev.status, 200)
		assert.equal((await rev.json()).revoked, 1)

		const allow2After = await fetch(`${base}/api/tailcat/allow`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ pubkey: k2, label: 'replacement-ui-2' })
		})
		assert.equal(allow2After.status, 200)

		// 2. Private DERP fails closed without servers & blocks AWS IMDS 169.254.169.254
		const privFail = await fetch(`${base}/api/tailcat/derp`, {
			method: 'PUT',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ mode: 'private' })
		})
		assert.equal(privFail.status, 400)

		const imdsFail = await fetch(`${base}/api/tailcat/derp/servers`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ name: 'evil-imds', hostname: 'derp.corp.internal', ipv4: '169.254.169.254' })
		})
		assert.equal(imdsFail.status, 400)

		const addCorp = await fetch(`${base}/api/tailcat/derp/servers`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({
				name: 'aws-vpc-derp',
				hostname: 'derp.internal.vpc',
				ipv4: '10.10.20.30',
				allow_private_ip: true
			})
		})
		assert.equal(addCorp.status, 200)

		const privOk = await fetch(`${base}/api/tailcat/derp`, {
			method: 'PUT',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ mode: 'private', active_server: 'aws-vpc-derp' })
		})
		assert.equal(privOk.status, 200)

		// 3. Real `lattice tailcat parse` synchronous validation in POST /api/machines rejects garbage tc... CBOR
		if (fs.existsSync(latticeBin)) {
			const whoami = await fetch(`${base}/api/tailcat/whoami`)
			assert.equal(whoami.status, 200)
			const whoJson = await whoami.json()
			assert.match(String(whoJson.public_key || ''), /^nodekey:[0-9a-f]{64}$/)

			const badTc = await fetch(`${base}/api/machines`, {
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({
					label: 'bad-aws-node',
					mode: 'tailcat',
					tailcat: `tc${'A'.repeat(64)}`
				})
			})
			assert.equal(badTc.status, 400, 'corrupt CBOR tc... address MUST be rejected synchronously with HTTP 400')
		}
	} finally {
		child.kill('SIGTERM')
		daemonServer.close()
		await new Promise((r) => setTimeout(r, 150))
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})
