import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import https from 'node:https'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import zlib from 'node:zlib'
import { buildMtlsServerOptions, loadTlsMaterial } from '../tls-config.mjs'

function getFreePort() {
	return new Promise((resolve, reject) => {
		const s = net.createServer()
		s.once('error', reject)
		s.listen(0, '127.0.0.1', () => {
			const addr = s.address()
			const p = typeof addr === 'object' && addr ? addr.port : 0
			s.close(() => resolve(p))
		})
	})
}

function generateTestPki(dir, { caCn = 'Lattice Fallback Test CA', leafCn = 'localhost' } = {}) {
	fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
	const run = (args) => execFileSync('openssl', args, { stdio: 'pipe' })
	const caKey = path.join(dir, 'ca.key')
	const caCrt = path.join(dir, 'ca.crt')
	run(['ecparam', '-name', 'prime256v1', '-genkey', '-noout', '-out', caKey])
	run([
		'req',
		'-new',
		'-x509',
		'-days',
		'30',
		'-key',
		caKey,
		'-subj',
		`/CN=${caCn}`,
		'-addext',
		'basicConstraints=critical,CA:TRUE',
		'-addext',
		'keyUsage=critical,keyCertSign,cRLSign',
		'-out',
		caCrt
	])
	const leafExt = path.join(dir, 'leaf.ext')
	fs.writeFileSync(
		leafExt,
		'basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth,clientAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1\n'
	)
	for (const role of ['ui', 'daemon']) {
		const key = path.join(dir, `${role}.key`)
		const csr = path.join(dir, `${role}.csr`)
		const crt = path.join(dir, `${role}.crt`)
		run(['ecparam', '-name', 'prime256v1', '-genkey', '-noout', '-out', key])
		run(['req', '-new', '-key', key, '-subj', `/CN=${leafCn}`, '-out', csr])
		run([
			'x509',
			'-req',
			'-days',
			'30',
			'-in',
			csr,
			'-CA',
			caCrt,
			'-CAkey',
			caKey,
			'-CAcreateserial',
			'-extfile',
			leafExt,
			'-out',
			crt
		])
		fs.chmodSync(key, 0o600)
	}
	fs.chmodSync(caKey, 0o600)
}

function httpReq(url, { method = 'GET', headers = {}, body = null, agent = undefined } = {}) {
	return new Promise((resolve, reject) => {
		const u = new URL(url)
		const lib = u.protocol === 'https:' ? https : http
		const payload = body == null ? null : typeof body === 'string' ? body : JSON.stringify(body)
		const reqHeaders = { ...headers }
		if (payload != null) {
			if (!reqHeaders['content-type']) reqHeaders['content-type'] = 'application/json'
			reqHeaders['content-length'] = String(Buffer.byteLength(payload))
		}
		const req = lib.request(u, { method, headers: reqHeaders, agent, timeout: 6000 }, (res) => {
			const chunks = []
			res.on('data', (c) => chunks.push(c))
			res.on('end', () => {
				const buf = Buffer.concat(chunks)
				let decoded = buf
				const enc = String(res.headers['content-encoding'] || '').toLowerCase()
				try {
					if (enc === 'br') decoded = zlib.brotliDecompressSync(buf)
					else if (enc === 'gzip') decoded = zlib.gunzipSync(buf)
				} catch {
					decoded = buf
				}
				const text = decoded.toString('utf8')
				let json = null
				try {
					json = JSON.parse(text)
				} catch {
					json = null
				}
				resolve({ status: res.statusCode, headers: res.headers, rawBuf: buf, text, json })
			})
		})
		req.on('error', reject)
		req.on('timeout', () => req.destroy(new Error('request timeout')))
		if (payload != null) req.end(payload)
		else req.end()
	})
}

async function waitForHealth(port, timeoutMs = 8000) {
	const deadline = Date.now() + timeoutMs
	while (Date.now() < deadline) {
		try {
			const res = await httpReq(`http://127.0.0.1:${port}/api/health`)
			if (res.status === 200) return
		} catch {
			/* wait */
		}
		await new Promise((r) => setTimeout(r, 100))
	}
	throw new Error(`server on port ${port} did not become healthy in ${timeoutMs}ms`)
}

function createMockPeerServer({ tlsOptions = null } = {}) {
	const onReq = (req, res) => {
		if (req.url === '/api/bridge') {
			const payload = JSON.stringify({
				ok: true,
				daemon_ok: true,
				runtime_dir: '/tmp/mock-peer',
				encryption: {
					inner_mtls: Boolean(tlsOptions),
					daemon_ipc_mtls: Boolean(tlsOptions)
				}
			})
			res.writeHead(200, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(payload) })
			res.end(payload)
			return
		}
		if (req.url === '/api/rpc' && req.method === 'POST') {
			const chunks = []
			req.on('data', (c) => chunks.push(c))
			req.on('end', () => {
				const payload = JSON.stringify({
					jsonrpc: '2.0',
					id: 1,
					result: {
						ok: true,
						via: tlsOptions ? 'mtls-https' : 'primary-http'
					}
				})
				res.writeHead(200, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(payload) })
				res.end(payload)
			})
			return
		}
		res.writeHead(404)
		res.end()
	}
	const srv = tlsOptions ? https.createServer(tlsOptions, onReq) : http.createServer(onReq)
	const openSockets = new Set()
	srv.on('connection', (sock) => {
		openSockets.add(sock)
		sock.once('close', () => openSockets.delete(sock))
	})
	srv.on('upgrade', (_req, socket) => {
		openSockets.add(socket)
		socket.once('close', () => openSockets.delete(socket))
		socket.write(
			'HTTP/1.1 101 Switching Protocols\r\n' +
				'Upgrade: websocket\r\n' +
				'Connection: Upgrade\r\n' +
				'Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n'
		)
	})
	srv._destroyAllSockets = () => {
		for (const s of openSockets) {
			try {
				s.destroy()
			} catch {
				/* ignore */
			}
		}
		openSockets.clear()
	}
	return srv
}

function listenOnPort(server, port) {
	return new Promise((resolve, reject) => {
		server.once('error', reject)
		server.listen(port, '127.0.0.1', () => {
			server.removeListener('error', reject)
			resolve()
		})
	})
}

function closeServer(server) {
	return new Promise((resolve) => {
		if (!server) return resolve()
		let done = false
		const finish = () => {
			if (done) return
			done = true
			clearTimeout(t)
			resolve()
		}
		const t = setTimeout(finish, 400)
		try {
			server.close(() => finish())
			server.closeAllConnections?.()
			server._destroyAllSockets?.()
		} catch {
			finish()
		}
	})
}

function createMockControlSock(runtimeDir) {
	const sockPath = path.join(runtimeDir, 'control.sock')
	try {
		fs.unlinkSync(sockPath)
	} catch {
		/* ignore */
	}
	const srv = net.createServer((socket) => {
		let buf = ''
		socket.on('data', (chunk) => {
			buf += chunk.toString('utf8')
			let nl
			while ((nl = buf.indexOf('\n')) !== -1) {
				const line = buf.slice(0, nl).trim()
				buf = buf.slice(nl + 1)
				if (!line) continue
				let req
				try {
					req = JSON.parse(line)
				} catch {
					continue
				}
				const id = req.id ?? 1
				let result = {}
				if (req.method === 'auth.hello') {
					result = { role: 'control', machine_id: 'test-local' }
				} else if (req.method === 'system.info') {
					result = { runtime_dir: runtimeDir, pid: process.pid, started_at: new Date().toISOString() }
				} else if (req.method === 'session.get') {
					result = { workspaces: [], active_workspace_id: null }
				} else if (req.method === 'policy.list') {
					result = { policy: {}, entries: [] }
				}
				socket.write(JSON.stringify({ jsonrpc: '2.0', id, result }) + '\n')
			}
		})
	})
	return new Promise((resolve, reject) => {
		srv.once('error', reject)
		srv.listen(sockPath, () => resolve(srv))
	})
}

test('Part 1: PATCH /api/machines/local { mtls: false } over mtlsServer replies 200 cleanly before stopping listener', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mtls-graceful-'))
	const runtimeDir = path.join(tmpDir, 'runtime')
	const configDir = path.join(tmpDir, 'config')
	const tlsDir = path.join(tmpDir, 'tls')
	fs.mkdirSync(runtimeDir, { recursive: true })
	fs.mkdirSync(configDir, { recursive: true })
	const mockControl = await createMockControlSock(runtimeDir)
	generateTestPki(tlsDir)

	const httpPort = await getFreePort()
	const mtlsPort = await getFreePort()
	const serverPath = path.resolve(import.meta.dirname, '..', 'server.mjs')

	const child = spawn(process.execPath, [serverPath], {
		env: {
			...process.env,
			HOME: tmpDir,
			XDG_CONFIG_HOME: configDir,
			LATTICE_STATE_DIR: path.join(tmpDir, 'state'),
			LATTICE_DATA_DIR: path.join(tmpDir, 'data'),
			LATTICE_RUNTIME_DIR: runtimeDir,
			LATTICE_HEADLESS: '0',
			LATTICE_HOST: '127.0.0.1',
			PORT: String(httpPort),
			LATTICE_MTLS: '0',
			LATTICE_MTLS_REQUIRED: '0',
			LATTICE_TLS_DIR: tlsDir,
			LATTICE_MESH: '0',
			LATTICE_SKIP_HARNESS_SYNC: '1',
			LATTICE_SKIP_USAGE_POLLER: '1',
			LATTICE_SKIP_DAEMON_START: '1',
			LATTICE_WEB_SOCKET: '0'
		},
		stdio: ['ignore', 'pipe', 'pipe']
	})
	const mat = loadTlsMaterial({ tlsDir, role: 'ui' })
	const mtlsAgent = new https.Agent({
		ca: mat.ca,
		cert: mat.cert,
		key: mat.key,
		minVersion: 'TLSv1.3',
		maxVersion: 'TLSv1.3',
		servername: 'localhost',
		keepAlive: false
	})

	try {
		await waitForHealth(httpPort)

		// Enable live mTLS listener on mtlsPort via PATCH /api/machines/local
		// Fail-shut default: enabling mTLS defaults mtls_required=true (no fallback)
		const en = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/local`, {
			method: 'PATCH',
			body: { mtls: true, mtls_port: mtlsPort }
		})
		assert.equal(en.status, 200, `enable mTLS failed: ${en.status} ${en.text}`)
		assert.equal(en.json?.mtls, true)
		assert.equal(en.json?.mtls_required, true, 'enabling local mTLS must default to fail-shut (mtls_required=true)')

		// Verify mTLS listener is live first
		const pre = await httpReq(`https://127.0.0.1:${mtlsPort}/api/health`, { agent: mtlsAgent })
		assert.equal(pre.status, 200)

		// Turn mTLS OFF via the mTLS listener itself — must NOT cause UnexpectedEof / ECONNRESET
		// and must cleanly clear mtls_required=false (when not locked by LATTICE_MTLS_REQUIRED=1)!
		const res = await httpReq(`https://127.0.0.1:${mtlsPort}/api/machines/local`, {
			method: 'PATCH',
			agent: mtlsAgent,
			body: { mtls: false }
		})
		assert.equal(res.status, 200, `expected 200 over mtlsServer, got ${res.status}: ${res.text}`)
		assert.equal(res.json?.id, 'local')
		assert.equal(res.json?.mtls, false)
		assert.equal(res.json?.mtls_required, false)

		// Give deferred listener shutdown a moment, then verify mtlsPort is closed & discovery cleared
		await new Promise((r) => setTimeout(r, 350))
		await assert.rejects(
			() => httpReq(`https://127.0.0.1:${mtlsPort}/api/health`, { agent: mtlsAgent }),
			/ECONNREFUSED|ECONNRESET|socket hang up/i
		)
		const netRes = await httpReq(`http://127.0.0.1:${httpPort}/api/settings/network`)
		assert.equal(netRes.status, 200)
		assert.equal(netRes.json?.mtls_enabled, false)
		assert.equal(netRes.json?.mtls_active, false)
	} finally {
		mtlsAgent.destroy()
		await closeServer(mockControl)
		child.kill('SIGTERM')
		await new Promise((r) => {
			const t = setTimeout(() => {
				try {
					child.kill('SIGKILL')
				} catch {
					/* ignore */
				}
				r()
			}, 1500)
			child.once('exit', () => {
				clearTimeout(t)
				r()
			})
		})
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('Part 2: fail-shut default when mtls:true (no fallback), explicit mtls_required:false allows safe fallback & auto-recovery', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mtls-fallback-'))
	const runtimeDir = path.join(tmpDir, 'runtime')
	const configDir = path.join(tmpDir, 'config')
	const tlsDir = path.join(tmpDir, 'tls')
	fs.mkdirSync(runtimeDir, { recursive: true })
	fs.mkdirSync(path.join(configDir, 'lattice'), { recursive: true })
	const mockControl = await createMockControlSock(runtimeDir)
	generateTestPki(tlsDir)

	const httpPort = await getFreePort()
	const optPeerPort = await getFreePort()
	const strictPeerPort = await getFreePort()
	const optLocalPort = await getFreePort()
	const strictLocalPort = await getFreePort()

	// Tiny fake `lattice` CLI implementing `tailcat forward --bind 127.0.0.1 <addr> <local>:<remote>`
	// via a real local TCP proxy so machineSupervisor runs the real production tunnel lifecycle!
	const fakeCliPath = path.join(tmpDir, 'fake-lattice.mjs')
	fs.writeFileSync(
		fakeCliPath,
		`#!${process.execPath}
import net from 'node:net';
const args = process.argv.slice(2);
if (args[0] === 'tailcat' && args[1] === 'forward') {
  const pair = args.find((a) => /^\\d+:\\d+$/.test(a));
  if (!pair) process.exit(1);
  const [localP, remoteP] = pair.split(':').map(Number);
  const srv = net.createServer((client) => {
    const up = net.connect({ host: '127.0.0.1', port: remoteP });
    client.pipe(up);
    up.pipe(client);
    const kill = () => { client.destroy(); up.destroy(); };
    client.on('error', kill);
    up.on('error', kill);
  });
  srv.listen(localP, '127.0.0.1', () => {
    process.stdout.write(JSON.stringify({ event: 'ready', local_port: localP, remote_port: remoteP }) + '\\n');
  });
  process.on('SIGTERM', () => { srv.close(() => process.exit(0)); setTimeout(() => process.exit(0), 200); });
} else if (args[0] === 'tailcat' && args[1] === 'ping') {
  process.stdout.write(JSON.stringify({ reachable: true, direct: true, latency_ms: 1 }) + '\\n');
  process.exit(0);
} else {
  process.exit(0);
}
`,
		{ mode: 0o755 }
	)

	// Pre-populate tunnels.json with:
	//  - tc1: explicit allow-fallback (`mtls: true, mtls_required: false`) pointing at an HTTP-only mock peer
	//  - tc2: default fail-shut (`mtls: true`, NO mtls_required field!) pointing at an HTTP-only mock peer
	const tunnelsPath = path.join(configDir, 'lattice', 'tunnels.json')
	fs.writeFileSync(
		tunnelsPath,
		JSON.stringify(
			[
				{
					id: 'tc1',
					label: 'Explicit Fallback Peer',
					mode: 'tailcat',
					tailcat: 'tc-opt-peer.local',
					endpoint: 'tc-opt-peer.local',
					remote_port: optPeerPort,
					local_port: optLocalPort,
					mtls: true,
					mtls_required: false
				},
				{
					id: 'tc2',
					label: 'Default Fail-Shut Peer',
					mode: 'tailcat',
					tailcat: 'tc-strict-peer.local',
					endpoint: 'tc-strict-peer.local',
					remote_port: strictPeerPort,
					local_port: strictLocalPort,
					mtls: true
				}
			],
			null,
			2
		),
		{ mode: 0o600 }
	)

	let optPeerServer = createMockPeerServer({ tlsOptions: null })
	let strictPeerServer = createMockPeerServer({ tlsOptions: null })
	await listenOnPort(optPeerServer, optPeerPort)
	await listenOnPort(strictPeerServer, strictPeerPort)

	const serverPath = path.resolve(import.meta.dirname, '..', 'server.mjs')
	const child = spawn(process.execPath, [serverPath], {
		env: {
			...process.env,
			HOME: tmpDir,
			XDG_CONFIG_HOME: configDir,
			LATTICE_STATE_DIR: path.join(tmpDir, 'state'),
			LATTICE_DATA_DIR: path.join(tmpDir, 'data'),
			LATTICE_RUNTIME_DIR: runtimeDir,
			LATTICE_TUNNELS: tunnelsPath,
			LATTICE_BIN: fakeCliPath,
			LATTICE_HEADLESS: '0',
			LATTICE_HOST: '127.0.0.1',
			PORT: String(httpPort),
			LATTICE_MTLS: '0',
			LATTICE_MTLS_REQUIRED: '0',
			LATTICE_TLS_DIR: tlsDir,
			LATTICE_MESH: '0',
			LATTICE_SKIP_HARNESS_SYNC: '1',
			LATTICE_SKIP_USAGE_POLLER: '1',
			LATTICE_SKIP_DAEMON_START: '1',
			LATTICE_WEB_SOCKET: '0'
		},
		stdio: ['ignore', 'pipe', 'pipe']
	})

	try {
		await waitForHealth(httpPort)
		// Wait briefly for fake tailcat forwarders to bind local_port
		await new Promise((r) => setTimeout(r, 350))

		// 1. Optional-mTLS machine: TLS handshake fails -> safely falls back to primary transport!
		const optStatus = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/tc1/status`)
		assert.equal(optStatus.status, 200)
		assert.equal(optStatus.json?.reachable, true, 'optional-mTLS machine must stay reachable via primary fallback')
		assert.equal(optStatus.json?.daemon_ok, true)
		assert.equal(optStatus.json?.mtls, true)
		assert.equal(optStatus.json?.mtls_fallback_active, true)
		assert.ok(typeof optStatus.json?.mtls_fallback_reason === 'string' && optStatus.json.mtls_fallback_reason.length > 0)
		assert.equal(optStatus.json?.encryption?.fallback_active, true)
		assert.equal(optStatus.json?.encryption?.inner_mtls, false)
		assert.equal(optStatus.json?.encryption?.outer_transport, 'tailcat-wireguard')

		// GET /api/machines exposes fallback status & encryption metadata
		const catalogRes = await httpReq(`http://127.0.0.1:${httpPort}/api/machines`)
		assert.equal(catalogRes.status, 200)
		const tc1Entry = catalogRes.json?.machines?.find((m) => m.id === 'tc1')
		assert.ok(tc1Entry)
		assert.equal(tc1Entry.mtls_fallback_active, true)
		assert.ok(tc1Entry.mtls_fallback_reason)
		assert.equal(tc1Entry.encryption?.fallback_active, true)
		assert.equal(tc1Entry.encryption?.inner_mtls, false)
		assert.equal(tc1Entry.encryption?.outer_transport, 'tailcat-wireguard')

		// Proxied RPC call over /api/machines/tc1/api/rpc succeeds seamlessly via primary transport
		const rpcRes = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/tc1/api/rpc`, {
			method: 'POST',
			body: { method: 'system.info', params: {} }
		})
		assert.equal(rpcRes.status, 200)
		assert.equal(rpcRes.json?.result?.via, 'primary-http')

		// POST /api/machines/tc1/test-mtls reports primary_transport_ok: true + fallback_available: true
		const testFailRes = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/tc1/test-mtls`, {
			method: 'POST',
			body: {}
		})
		assert.equal(testFailRes.status, 200)
		assert.equal(testFailRes.json?.ok, false)
		assert.equal(testFailRes.json?.primary_transport_ok, true)
		assert.equal(testFailRes.json?.fallback_available, true)
		assert.equal(testFailRes.json?.fallback_active, true)
		assert.equal(testFailRes.json?.fallback_transport, 'tailcat-wireguard')

		// 2. Default fail-shut machine (mtls: true without mtls_required) MUST refuse fallback and fail closed!
		const strictStatus = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/tc2/status`)
		assert.equal(strictStatus.status, 200)
		assert.equal(strictStatus.json?.reachable, false, 'default fail-shut mtls:true machine MUST fail closed')
		assert.equal(strictStatus.json?.mtls_required, true)
		assert.equal(strictStatus.json?.mtls_fallback_active, false)
		assert.equal(strictStatus.json?.encryption?.fallback_active, false)
		assert.equal(strictStatus.json?.encryption?.mtls_required, true)

		const strictRpc = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/tc2/api/rpc`, {
			method: 'POST',
			body: { method: 'system.info', params: {} }
		})
		assert.equal(strictRpc.status, 502, 'default fail-shut mtls:true proxy MUST fail closed with 502')

		const strictTest = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/tc2/test-mtls`, {
			method: 'POST',
			body: {}
		})
		assert.equal(strictTest.status, 200)
		assert.equal(strictTest.json?.ok, false)
		assert.equal(strictTest.json?.fallback_available, false)
		assert.equal(strictTest.json?.fallback_active, false)
		assert.equal(strictTest.json?.primary_transport_ok, false)

		// Turning mTLS OFF from UI on a default fail-shut machine works cleanly and clears mtls_required
		const disableTc2 = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/tc2`, {
			method: 'PATCH',
			body: { mtls: false }
		})
		assert.equal(disableTc2.status, 200, `expected 200 disabling mTLS on tc2, got ${disableTc2.status}: ${disableTc2.text}`)
		assert.equal(disableTc2.json?.mtls, false)
		assert.equal(disableTc2.json?.mtls_required, false)

		// Turning mTLS back ON defaults mtls_required=true (fail-shut) again!
		const reenableTc2 = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/tc2`, {
			method: 'PATCH',
			body: { mtls: true }
		})
		assert.equal(reenableTc2.status, 200)
		assert.equal(reenableTc2.json?.mtls, true)
		assert.equal(reenableTc2.json?.mtls_required, true)

		// 3. Auto-recovery: upgrade tc1 mock peer to valid TLS 1.3 mTLS and verify recovery!
		await closeServer(optPeerServer)
		const peerMat = loadTlsMaterial({ tlsDir, role: 'daemon' })
		const peerTlsOpts = buildMtlsServerOptions({
			material: peerMat,
			policy: { pqcRequired: false }
		})
		optPeerServer = createMockPeerServer({ tlsOptions: peerTlsOpts })
		await listenOnPort(optPeerServer, optPeerPort)

		const testRecoverRes = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/tc1/test-mtls`, {
			method: 'POST',
			body: {}
		})
		assert.equal(testRecoverRes.status, 200)
		assert.equal(testRecoverRes.json?.ok, true, `expected mTLS recovery test ok, got: ${testRecoverRes.text}`)
		assert.equal(testRecoverRes.json?.handshake_ok, true)
		assert.equal(testRecoverRes.json?.bridge_ok, true)
		assert.equal(testRecoverRes.json?.fallback_active, false)

		const recoveredStatus = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/tc1/status`)
		assert.equal(recoveredStatus.status, 200)
		assert.equal(recoveredStatus.json?.reachable, true)
		assert.equal(recoveredStatus.json?.mtls_fallback_active, false)
		assert.equal(recoveredStatus.json?.mtls_fallback_reason, null)
		assert.equal(recoveredStatus.json?.encryption?.fallback_active, false)
		assert.equal(recoveredStatus.json?.encryption?.inner_mtls, true)
		assert.equal(recoveredStatus.json?.encryption?.tls_version, 'TLSv1.3')

		const recoveredRpc = await httpReq(`http://127.0.0.1:${httpPort}/api/machines/tc1/api/rpc`, {
			method: 'POST',
			body: { method: 'system.info', params: {} }
		})
		assert.equal(recoveredRpc.status, 200)
		assert.equal(recoveredRpc.json?.result?.via, 'mtls-https')

		// 4. Live static asset Brotli compression + immutable Cache-Control + ETag 304 + sendJson >=512B compression!
		const buildClientImmutable = path.resolve(import.meta.dirname, '..', 'build', 'client', '_app', 'immutable')
		if (fs.existsSync(buildClientImmutable)) {
			const entryDir = path.join(buildClientImmutable, 'chunks')
			const sampleJs = fs.readdirSync(entryDir).find((f) => f.endsWith('.js'))
			assert.ok(sampleJs, 'expected built chunk in build/client/_app/immutable/chunks')
			const assetUrl = `http://127.0.0.1:${httpPort}/_app/immutable/chunks/${sampleJs}`
			const brRes = await httpReq(assetUrl, { headers: { 'accept-encoding': 'br, gzip' } })
			assert.equal(brRes.status, 200)
			assert.equal(brRes.headers['content-encoding'], 'br')
			assert.equal(brRes.headers.vary, 'Accept-Encoding')
			assert.equal(brRes.headers['cache-control'], 'public, max-age=31536000, immutable')
			assert.ok(brRes.headers.etag)
			assert.ok(brRes.rawBuf.length < Buffer.byteLength(brRes.text), 'brotli payload must be smaller than raw JS')

			const notMod = await httpReq(assetUrl, {
				headers: { 'accept-encoding': 'br, gzip', 'if-none-match': brRes.headers.etag }
			})
			assert.equal(notMod.status, 304)

			// Verify JSON compression at >=512 bytes on /api/machines
			const brJson = await httpReq(`http://127.0.0.1:${httpPort}/api/machines`, {
				headers: { 'accept-encoding': 'br' }
			})
			assert.equal(brJson.status, 200)
			assert.equal(brJson.headers['content-encoding'], 'br')
			assert.equal(brJson.headers.vary, 'Accept-Encoding')
		}
	} finally {
		await closeServer(optPeerServer)
		await closeServer(strictPeerServer)
		await closeServer(mockControl)
		child.kill('SIGTERM')
		await new Promise((r) => {
			const t = setTimeout(() => {
				try {
					child.kill('SIGKILL')
				} catch {
					/* ignore */
				}
				r()
			}, 1500)
			child.once('exit', () => {
				clearTimeout(t)
				r()
			})
		})
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('Part 3: createStaticAssetHandler unit tests (Brotli/Gzip, ETag 304, no woff2 re-compression, bounded LRU, symlink & traversal guard)', async () => {
	process.env.LATTICE_SERVER_NO_LISTEN = '1'
	const { createStaticAssetHandler, isMtlsFailureError } = await import('../server.mjs')

	// Verify isMtlsFailureError classification
	assert.equal(isMtlsFailureError({ code: 'ERR_TLS_CERT_ALTNAME_INVALID' }), true)
	assert.equal(isMtlsFailureError({ code: 'CERT_HAS_EXPIRED' }), true)
	assert.equal(isMtlsFailureError({ code: 'ERR_SSL_WRONG_VERSION_NUMBER' }), true)
	assert.equal(isMtlsFailureError({ message: 'peer certificate fingerprint mismatch' }), true)
	assert.equal(
		isMtlsFailureError({ code: 'ECONNREFUSED' }, { remote_port: 3478, mtls_port: 3479 }),
		true
	)
	assert.equal(
		isMtlsFailureError({ code: 'ECONNREFUSED' }, { remote_port: 3478, mtls_port: 3478 }),
		false
	)

	const root = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-static-cache-'))
	try {
		fs.mkdirSync(path.join(root, '_app', 'immutable', 'chunks'), { recursive: true })
		fs.mkdirSync(path.join(root, 'fonts'), { recursive: true })
		const jsBody = `export const hello = ${JSON.stringify('lattice slow 4g optimization '.repeat(120))};\n`
		const jsPath = path.join(root, '_app', 'immutable', 'chunks', 'chunk1.js')
		fs.writeFileSync(jsPath, jsBody)
		const woffPath = path.join(root, 'fonts', 'Geist.woff2')
		const woffData = Buffer.from('wOF2' + 'A'.repeat(256))
		fs.writeFileSync(woffPath, woffData)
		const outsidePath = path.join(os.tmpdir(), `lattice-outside-${Date.now()}.js`)
		fs.writeFileSync(outsidePath, 'secret')
		const symlinkPath = path.join(root, '_app', 'immutable', 'chunks', 'link.js')
		fs.symlinkSync(outsidePath, symlinkPath)

		const staticSrv = createStaticAssetHandler({ rootDir: root, maxEntries: 2 })
		const srv = http.createServer((req, res) => {
			const pathname = new URL(req.url, 'http://localhost').pathname
			if (staticSrv.serve(req, res, pathname)) return
			res.writeHead(404)
			res.end('not found')
		})
		const p = await getFreePort()
		await listenOnPort(srv, p)

		try {
			// Brotli compression + immutable cache header
			const r1 = await httpReq(`http://127.0.0.1:${p}/_app/immutable/chunks/chunk1.js`, {
				headers: { 'accept-encoding': 'br' }
			})
			assert.equal(r1.status, 200)
			assert.equal(r1.headers['content-encoding'], 'br')
			assert.equal(r1.headers.vary, 'Accept-Encoding')
			assert.equal(r1.headers['cache-control'], 'public, max-age=31536000, immutable')
			assert.equal(r1.text, jsBody)
			assert.ok(r1.rawBuf.length < Buffer.byteLength(jsBody))

			// Gzip fallback
			const r2 = await httpReq(`http://127.0.0.1:${p}/_app/immutable/chunks/chunk1.js`, {
				headers: { 'accept-encoding': 'gzip' }
			})
			assert.equal(r2.status, 200)
			assert.equal(r2.headers['content-encoding'], 'gzip')
			assert.equal(r2.text, jsBody)

			// 304 Not Modified on ETag match
			const r3 = await httpReq(`http://127.0.0.1:${p}/_app/immutable/chunks/chunk1.js`, {
				headers: { 'accept-encoding': 'br', 'if-none-match': r1.headers.etag }
			})
			assert.equal(r3.status, 304)

			// WOFF2 gets immutable cache header and is NOT re-compressed
			const rFont = await httpReq(`http://127.0.0.1:${p}/fonts/Geist.woff2`, {
				headers: { 'accept-encoding': 'br, gzip' }
			})
			assert.equal(rFont.status, 200)
			assert.equal(rFont.headers['content-encoding'], undefined)
			assert.equal(rFont.headers['cache-control'], 'public, max-age=31536000, immutable')
			assert.deepEqual(rFont.rawBuf, woffData)

			// Symlink and traversal blocked
			const rSym = await httpReq(`http://127.0.0.1:${p}/_app/immutable/chunks/link.js`)
			assert.equal(rSym.status, 404)
			const rTrav = await httpReq(`http://127.0.0.1:${p}/..%2f..%2fetc%2fpasswd`)
			assert.equal(rTrav.status, 404)

			// Bounded cache size respected (maxEntries: 2)
			fs.writeFileSync(path.join(root, '_app', 'immutable', 'chunks', 'chunk2.js'), 'export const b = 2;')
			await httpReq(`http://127.0.0.1:${p}/_app/immutable/chunks/chunk2.js`, {
				headers: { 'accept-encoding': 'br' }
			})
			assert.ok(staticSrv.cacheSize() <= 2)
		} finally {
			await closeServer(srv)
			fs.rmSync(outsidePath, { force: true })
		}
	} finally {
		fs.rmSync(root, { recursive: true, force: true })
	}
})

test('Part 2 & 3 UI wiring: fallback badges/notes and Slow-4G deferred boot helpers present', () => {
	const webRoot = path.resolve(import.meta.dirname, '..')
	const mtlsSection = fs.readFileSync(path.join(webRoot, 'src/lib/components/MtlsConnectionSection.svelte'), 'utf8')
	const machineModal = fs.readFileSync(path.join(webRoot, 'src/lib/components/MachineModal.svelte'), 'utf8')
	const settingsModal = fs.readFileSync(path.join(webRoot, 'src/lib/components/SettingsModal.svelte'), 'utf8')
	const latticeState = fs.readFileSync(path.join(webRoot, 'src/lib/state/lattice.svelte.ts'), 'utf8')
	const updatesState = fs.readFileSync(path.join(webRoot, 'src/lib/state/updates.svelte.ts'), 'utf8')

	assert.match(mtlsSection, /primary_transport_ok === true/)
	assert.match(mtlsSection, /data-mtls-fallback-note/)
	assert.match(mtlsSection, /data-mtls-fail-shut-note/)
	assert.match(mtlsSection, /data-mtls-require-toggle/)
	assert.match(machineModal, /mTLS fallback · primary only/)
	assert.match(machineModal, /data-machine-mtls-fallback-banner/)
	assert.match(settingsModal, /data-computer-mtls-fallback-badge/)
	assert.match(settingsModal, /data-settings-computer-test-mtls/)
	assert.match(settingsModal, /data-settings-mtls-test-result/)
	assert.match(settingsModal, /mTLS fallback · primary only/)
	assert.match(latticeState, /mtlsFallbackActive/)
	assert.match(latticeState, /isConstrainedNetwork/)
	assert.match(latticeState, /document\.hidden/)
	assert.match(updatesState, /delayMs = 2500/)
})
