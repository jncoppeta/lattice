import assert from 'node:assert/strict'
import { execFile, execFileSync, spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import https from 'node:https'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import tls from 'node:tls'

import {
	PQC_PREFERRED_GROUPS,
	PQC_STRICT_GROUPS,
	PQC_TLS13_CIPHERS,
	buildMtlsServerOptions,
	buildMtlsTlsOptions,
	connectDaemonControl,
	connectDaemonPty,
	createMtlsHttpsAgent,
	inspectTlsSocketPqc,
	loadTlsMaterial,
	readMtlsDiscovery,
	resolveMtlsPolicy,
	socketReadyEvent
} from '../tls-config.mjs'
import { PersistentControlRpc, createControlBus, daemonTimeoutFor } from '../control-bus.mjs'
import { PtyFrameParser, PtyFrameType, encodePtyFrame } from '../pty-raw.mjs'
import { probeDaemon } from '../ensure-daemon.mjs'
import { meshTimeoutFor } from '../mesh.mjs'
import { readNetworkSettings, writeNetworkSettings } from '../lattice-ports.mjs'

function runOpenSsl(args, cwd) {
	execFileSync('openssl', args, { cwd, stdio: ['ignore', 'pipe', 'pipe'] })
}

/**
 * Generate an ephemeral P-256 test PKI:
 *   - Trusted CA (`ca.crt`, `ca.key`)
 *   - UI/server cert (`ui.crt`, `ui.key`) with SAN DNS:localhost, IP:127.0.0.1
 *   - CLI/peer cert (`cli.crt`, `cli.key`) signed by the same trusted CA
 *   - Untrusted CA + untrusted client cert (`untrusted.crt`, `untrusted.key`)
 */
function generateTestPki(baseDir) {
	const tlsDir = path.join(baseDir, 'tls')
	const untrustedDir = path.join(baseDir, 'untrusted')
	fs.mkdirSync(tlsDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(untrustedDir, { recursive: true, mode: 0o700 })

	const extFile = path.join(baseDir, 'leaf.ext')
	fs.writeFileSync(
		extFile,
		[
			'basicConstraints=CA:FALSE',
			'keyUsage=digitalSignature,keyEncipherment',
			'extendedKeyUsage=serverAuth,clientAuth',
			'subjectAltName=DNS:localhost,IP:127.0.0.1'
		].join('\n') + '\n',
		{ mode: 0o600 }
	)

	// 1. Trusted Root CA (P-256)
	runOpenSsl(['ecparam', '-name', 'prime256v1', '-genkey', '-noout', '-out', path.join(tlsDir, 'ca.key')], baseDir)
	runOpenSsl(
		[
			'req', '-x509', '-new', '-nodes',
			'-key', path.join(tlsDir, 'ca.key'),
			'-sha256', '-days', '7',
			'-subj', '/CN=lattice-test-ca',
			'-out', path.join(tlsDir, 'ca.crt')
		],
		baseDir
	)

	// 2. UI/Server leaf cert + CLI/Client leaf cert signed by Trusted CA
	for (const role of ['ui', 'cli']) {
		const keyPath = path.join(tlsDir, `${role}.key`)
		const csrPath = path.join(baseDir, `${role}.csr`)
		const crtPath = path.join(tlsDir, `${role}.crt`)
		runOpenSsl(['ecparam', '-name', 'prime256v1', '-genkey', '-noout', '-out', keyPath], baseDir)
		fs.chmodSync(keyPath, 0o600)
		const subj = role === 'cli' ? '/CN=lattice-cli' : '/CN=localhost'
		runOpenSsl(['req', '-new', '-key', keyPath, '-subj', subj, '-out', csrPath], baseDir)
		runOpenSsl(
			[
				'x509', '-req', '-in', csrPath,
				'-CA', path.join(tlsDir, 'ca.crt'),
				'-CAkey', path.join(tlsDir, 'ca.key'),
				'-CAcreateserial',
				'-out', crtPath,
				'-days', '7', '-sha256',
				'-extfile', extFile
			],
			baseDir
		)
	}

	// 3. Separate Untrusted CA + Untrusted leaf cert
	runOpenSsl(['ecparam', '-name', 'prime256v1', '-genkey', '-noout', '-out', path.join(untrustedDir, 'ca.key')], baseDir)
	runOpenSsl(
		[
			'req', '-x509', '-new', '-nodes',
			'-key', path.join(untrustedDir, 'ca.key'),
			'-sha256', '-days', '7',
			'-subj', '/CN=evil-ca',
			'-out', path.join(untrustedDir, 'ca.crt')
		],
		baseDir
	)
	runOpenSsl(['ecparam', '-name', 'prime256v1', '-genkey', '-noout', '-out', path.join(untrustedDir, 'cli.key')], baseDir)
	fs.chmodSync(path.join(untrustedDir, 'cli.key'), 0o600)
	runOpenSsl(
		['req', '-new', '-key', path.join(untrustedDir, 'cli.key'), '-subj', '/CN=localhost', '-out', path.join(baseDir, 'evil.csr')],
		baseDir
	)
	runOpenSsl(
		[
			'x509', '-req', '-in', path.join(baseDir, 'evil.csr'),
			'-CA', path.join(untrustedDir, 'ca.crt'),
			'-CAkey', path.join(untrustedDir, 'ca.key'),
			'-CAcreateserial',
			'-out', path.join(untrustedDir, 'cli.crt'),
			'-days', '7', '-sha256',
			'-extfile', extFile
		],
		baseDir
	)

	return { tlsDir, untrustedDir }
}

function httpsGetJson(url, opts = {}) {
	return new Promise((resolve, reject) => {
		const req = https.request(url, { method: 'GET', ...opts }, (res) => {
			const protocol = res.socket?.getProtocol?.() || null
			const chunks = []
			res.on('data', (c) => chunks.push(c))
			res.on('end', () => {
				try {
					resolve({
						status: res.statusCode,
						body: JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}'),
						protocol
					})
				} catch (err) {
					reject(err)
				}
			})
		})
		req.on('error', reject)
		req.end()
	})
}

function getFreePort() {
	return new Promise((resolve, reject) => {
		const srv = net.createServer()
		srv.once('error', reject)
		srv.listen(0, '127.0.0.1', () => {
			const port = srv.address().port
			srv.close(() => resolve(port))
		})
	})
}

test('TLS 1.3 mTLS server accepts valid CA-signed client cert, enforces fingerprint pin, and rejects missing/untrusted/TLS-1.2 clients', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mtls-srv-'))
	const { tlsDir, untrustedDir } = generateTestPki(tmpDir)

	const serverMat = loadTlsMaterial({ tlsDir, role: 'ui' })
	assert.equal(serverMat.subjectCN, 'localhost')
	assert.match(serverMat.caFingerprintSha256, /^[0-9a-f]{64}$/)
	assert.match(serverMat.certFingerprintSha256, /^[0-9a-f]{64}$/)
	assert.ok(Date.parse(serverMat.certNotAfter) > Date.now())

	const server = https.createServer(
		buildMtlsServerOptions({ tlsDir, role: 'ui' }),
		(req, res) => {
			const peer = req.socket.getPeerCertificate()
			res.writeHead(200, { 'content-type': 'application/json' })
			res.end(
				JSON.stringify({
					ok: true,
					authorized: req.socket.authorized,
					tlsVersion: req.socket.getProtocol(),
					peerCN: peer?.subject?.CN || null
				})
			)
		}
	)
	server.on('tlsClientError', () => {})

	await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
	const port = server.address().port
	const url = `https://127.0.0.1:${port}/api/bridge`

	try {
		// 1. Valid CA-signed client cert succeeds over TLSv1.3
		const validAgent = createMtlsHttpsAgent({ tlsDir, role: 'cli', serverName: 'localhost' })
		const okRes = await httpsGetJson(url, { agent: validAgent })
		assert.equal(okRes.status, 200)
		assert.equal(okRes.body.ok, true)
		assert.equal(okRes.body.authorized, true)
		assert.equal(okRes.body.tlsVersion, 'TLSv1.3')
		assert.equal(okRes.protocol, 'TLSv1.3')
		validAgent.destroy()

		// 2. Valid matching SHA-256 fingerprint pin succeeds
		const pinnedAgent = createMtlsHttpsAgent({
			tlsDir,
			role: 'cli',
			serverName: 'localhost',
			fingerprint: `sha256:${serverMat.certFingerprintSha256.toUpperCase()}`
		})
		const pinnedRes = await httpsGetJson(url, { agent: pinnedAgent })
		assert.equal(pinnedRes.status, 200)
		assert.equal(pinnedRes.body.ok, true)
		pinnedAgent.destroy()

		// 3. Mismatched SHA-256 fingerprint pin is REJECTED
		const wrongPin = '0'.repeat(64)
		const badPinAgent = createMtlsHttpsAgent({
			tlsDir,
			role: 'cli',
			serverName: 'localhost',
			fingerprint: wrongPin
		})
		await assert.rejects(() => httpsGetJson(url, { agent: badPinAgent }), /fingerprint mismatch/i)
		badPinAgent.destroy()

		// 4. Raw `buildMtlsTlsOptions` with `agent: false` (used by proxyUpgrade) succeeds & enforces pin
		const rawOpts = buildMtlsTlsOptions({
			tlsDir,
			role: 'cli',
			serverName: 'localhost',
			fingerprint: serverMat.certFingerprintSha256
		})
		const rawRes = await httpsGetJson(url, { agent: false, ...rawOpts })
		assert.equal(rawRes.status, 200)
		assert.equal(rawRes.protocol, 'TLSv1.3')

		// 5. Missing client cert is REJECTED by mTLS server
		const noClientCertAgent = new https.Agent({
			ca: serverMat.ca,
			minVersion: 'TLSv1.3',
			maxVersion: 'TLSv1.3',
			servername: 'localhost',
			rejectUnauthorized: true
		})
		await assert.rejects(() => httpsGetJson(url, { agent: noClientCertAgent }))
		noClientCertAgent.destroy()

		// 6. Untrusted-CA client cert is REJECTED by mTLS server
		const evilCert = fs.readFileSync(path.join(untrustedDir, 'cli.crt'))
		const evilKey = fs.readFileSync(path.join(untrustedDir, 'cli.key'))
		const untrustedAgent = new https.Agent({
			ca: serverMat.ca,
			cert: evilCert,
			key: evilKey,
			minVersion: 'TLSv1.3',
			maxVersion: 'TLSv1.3',
			servername: 'localhost',
			rejectUnauthorized: true
		})
		await assert.rejects(() => httpsGetJson(url, { agent: untrustedAgent }))
		untrustedAgent.destroy()

		// 7. TLS 1.2 client (even with valid cert!) is REJECTED by TLS 1.3-only server
		const cliMat = loadTlsMaterial({ tlsDir, role: 'cli' })
		const tls12Agent = new https.Agent({
			ca: cliMat.ca,
			cert: cliMat.cert,
			key: cliMat.key,
			minVersion: 'TLSv1.2',
			maxVersion: 'TLSv1.2',
			servername: 'localhost',
			rejectUnauthorized: true
		})
		await assert.rejects(() => httpsGetJson(url, { agent: tls12Agent }))
		tls12Agent.destroy()
	} finally {
		await new Promise((resolve) => server.close(resolve))
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('connectDaemonControl & connectDaemonPty speak TLS 1.3 mTLS via mtls.json and fail closed when required', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mtls-daemon-'))
	const runtimeDir = path.join(tmpDir, 'run')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	const { tlsDir } = generateTestPki(tmpDir)
	const token = 'test-control-token-123456'
	fs.writeFileSync(path.join(runtimeDir, 'control.token'), token, { mode: 0o600 })

	// Mock daemon control TLS 1.3 mTLS server
	const controlServer = tls.createServer(
		buildMtlsServerOptions({ tlsDir, role: 'ui' }),
		(socket) => {
			let buf = ''
			let authed = false
			socket.on('data', (chunk) => {
				buf += chunk.toString('utf8')
				let nl
				while ((nl = buf.indexOf('\n')) !== -1) {
					const line = buf.slice(0, nl)
					buf = buf.slice(nl + 1)
					if (!line.trim()) continue
					const msg = JSON.parse(line)
					if (msg.method === 'auth.hello' && msg.params?.control_token === token) {
						authed = true
						socket.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { ok: true } })}\n`)
					} else if (authed && msg.method === 'system.info') {
						socket.write(
							`${JSON.stringify({
								jsonrpc: '2.0',
								id: msg.id,
								result: { runtime_dir: runtimeDir, pid: process.pid, tls: socket.getProtocol() }
							})}\n`
						)
					}
				}
			})
		}
	)
	controlServer.on('tlsClientError', () => {})

	// Mock daemon PTY TLS 1.3 mTLS server
	const ptyServer = tls.createServer(
		buildMtlsServerOptions({ tlsDir, role: 'ui' }),
		(socket) => {
			const parser = new PtyFrameParser()
			socket.on('data', (chunk) => {
				for (const frame of parser.push(chunk)) {
					if (frame.frameType === PtyFrameType.AuthAttach) {
						const req = JSON.parse(frame.payload.toString('utf8'))
						if (req.control_token === token) {
							socket.write(
								encodePtyFrame(
									PtyFrameType.AuthOk,
									Buffer.from(JSON.stringify({ ok: true, tls: socket.getProtocol() }), 'utf8'),
									0
								)
							)
						}
					}
				}
			})
		}
	)
	ptyServer.on('tlsClientError', () => {})

	await new Promise((resolve) => controlServer.listen(0, '127.0.0.1', resolve))
	await new Promise((resolve) => ptyServer.listen(0, '127.0.0.1', resolve))
	const controlPort = controlServer.address().port
	const ptyPort = ptyServer.address().port

	const mat = loadTlsMaterial({ tlsDir, role: 'ui' })
	fs.writeFileSync(
		path.join(runtimeDir, 'mtls.json'),
		JSON.stringify({
			control_tls_port: controlPort,
			pty_tls_port: ptyPort,
			required: true,
			unix_sockets_enabled: false,
			ca_fingerprint_sha256: mat.caFingerprintSha256,
			tls_dir: tlsDir
		}),
		{ mode: 0o600 }
	)

	// Also create a decoy Unix socket at control.sock to prove we NEVER fall back to it!
	let decoyControlHits = 0
	const decoyUnix = net.createServer((s) => {
		decoyControlHits += 1
		s.end()
	})
	await new Promise((resolve) => decoyUnix.listen(path.join(runtimeDir, 'control.sock'), resolve))

	try {
		// 1. probeDaemon succeeds over TLS 1.3 mTLS
		assert.equal(await probeDaemon(runtimeDir, 1000), true)

		// 2. PersistentControlRpc connects via connectDaemonControl over TLSv1.3
		const rpc = new PersistentControlRpc(runtimeDir)
		const info = await rpc.call('system.info', {})
		assert.equal(info.runtime_dir, runtimeDir)
		assert.equal(info.tls, 'TLSv1.3')
		rpc.close()

		// 3. connectDaemonPty connects over TLSv1.3 and exchanges PtyFrame AuthAttach -> AuthOk
		const ptyOk = await new Promise((resolve, reject) => {
			const sock = connectDaemonPty(runtimeDir)
			assert.equal(sock.encrypted, true)
			assert.equal(socketReadyEvent(sock), 'secureConnect')
			const parser = new PtyFrameParser()
			sock.once('secureConnect', () => {
				assert.equal(sock.getProtocol(), 'TLSv1.3')
				sock.write(
					encodePtyFrame(
						PtyFrameType.AuthAttach,
						Buffer.from(JSON.stringify({ control_token: token, seat_id: 'pane-1', mode: 'raw_pty' }), 'utf8'),
						0
					)
				)
			})
			sock.on('data', (chunk) => {
				for (const frame of parser.push(chunk)) {
					if (frame.frameType === PtyFrameType.AuthOk) {
						const parsed = JSON.parse(frame.payload.toString('utf8'))
						sock.destroy()
						resolve(parsed)
					}
				}
			})
			sock.once('error', reject)
		})
		assert.equal(ptyOk.ok, true)
		assert.equal(ptyOk.tls, 'TLSv1.3')
		assert.equal(decoyControlHits, 0)

		// 4. Close mTLS servers so ports are unreachable -> MUST fail closed and NEVER touch decoy control.sock!
		await new Promise((resolve) => controlServer.close(resolve))
		await new Promise((resolve) => ptyServer.close(resolve))

		await assert.rejects(
			() =>
				new Promise((resolve, reject) => {
					const s = connectDaemonControl(runtimeDir)
					s.once('secureConnect', () => {
						s.destroy()
						resolve()
					})
					s.once('error', reject)
				}),
			/ECONNREFUSED/i
		)
		await assert.rejects(
			() =>
				new Promise((resolve, reject) => {
					const s = connectDaemonPty(runtimeDir)
					s.once('secureConnect', () => {
						s.destroy()
						resolve()
					})
					s.once('error', reject)
				}),
			/ECONNREFUSED/i
		)
		assert.equal(decoyControlHits, 0, 'mTLS required must NEVER fall back to Unix socket')

		// 5. mtls.json with required: true and missing ports throws synchronously (fail closed)
		fs.writeFileSync(
			path.join(runtimeDir, 'mtls.json'),
			JSON.stringify({ required: true, unix_sockets_enabled: false, tls_dir: tlsDir }),
			{ mode: 0o600 }
		)
		assert.throws(() => connectDaemonControl(runtimeDir), /refusing Unix socket fallback/i)
		assert.throws(() => connectDaemonPty(runtimeDir), /refusing Unix socket fallback/i)
		assert.equal(decoyControlHits, 0)

		// 6. Symlink rejection on mtls.json and TLS key files
		const targetJson = path.join(tmpDir, 'real-mtls.json')
		fs.writeFileSync(targetJson, JSON.stringify({ control_tls_port: 12345 }))
		fs.unlinkSync(path.join(runtimeDir, 'mtls.json'))
		fs.symlinkSync(targetJson, path.join(runtimeDir, 'mtls.json'))
		assert.throws(() => readMtlsDiscovery(runtimeDir), /symlink/i)

		const symTlsDir = path.join(tmpDir, 'sym-tls')
		fs.mkdirSync(symTlsDir, { recursive: true })
		fs.copyFileSync(path.join(tlsDir, 'ca.crt'), path.join(symTlsDir, 'ca.crt'))
		fs.copyFileSync(path.join(tlsDir, 'ui.crt'), path.join(symTlsDir, 'ui.crt'))
		fs.symlinkSync(path.join(tlsDir, 'ui.key'), path.join(symTlsDir, 'ui.key'))
		assert.throws(() => loadTlsMaterial({ tlsDir: symTlsDir, role: 'ui' }), /symlink/i)

		// 7. resolveMtlsPolicy fails closed when mTLS is enabled and certs are missing
		const emptyDir = path.join(tmpDir, 'empty-tls')
		fs.mkdirSync(emptyDir, { recursive: true })
		assert.throws(
			() =>
				resolveMtlsPolicy({
					networkSettings: { mtls_enabled: true, mtls_tls_dir: emptyDir }
				}),
			/ENOENT/i
		)
	} finally {
		await new Promise((resolve) => decoyUnix.close(resolve))
		try {
			controlServer.close()
		} catch {
			/* already closed */
		}
		try {
			ptyServer.close()
		} catch {
			/* already closed */
		}
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('busTcpServer upgrades to TLS 1.3 mTLS when LATTICE_MTLS=1', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mtls-bustcp-'))
	const runtimeDir = path.join(tmpDir, 'run')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	const { tlsDir } = generateTestPki(tmpDir)
	const token = 'bus-tcp-secret-token'
	fs.writeFileSync(path.join(runtimeDir, 'control.token'), token, { mode: 0o600 })

	const freePort = await getFreePort()
	const savedEnv = {
		LATTICE_BUS_TCP: process.env.LATTICE_BUS_TCP,
		LATTICE_BUS_SOCKET: process.env.LATTICE_BUS_SOCKET,
		LATTICE_MTLS: process.env.LATTICE_MTLS,
		LATTICE_TLS_DIR: process.env.LATTICE_TLS_DIR,
		LATTICE_DATA_DIR: process.env.LATTICE_DATA_DIR
	}
	process.env.LATTICE_BUS_TCP = `127.0.0.1:${freePort}`
	process.env.LATTICE_BUS_SOCKET = path.join(runtimeDir, 'bus.sock')
	process.env.LATTICE_MTLS = '1'
	process.env.LATTICE_TLS_DIR = tlsDir
	process.env.LATTICE_DATA_DIR = tmpDir

	const fakeRpc = {
		call: async (method) => (method === 'session.get' ? { schema_version: 1, workspaces: [] } : { ok: true }),
		close() {}
	}
	const bus = createControlBus({ runtimeDir, rpcClient: fakeRpc })
	bus.startBusSocket()

	try {
		await new Promise((r) => setTimeout(r, 80))
		const tlsOpts = buildMtlsTlsOptions({ tlsDir, role: 'cli', serverName: 'localhost' })
		const authResp = await new Promise((resolve, reject) => {
			const sock = tls.connect({ host: '127.0.0.1', port: freePort, ...tlsOpts })
			let buf = ''
			sock.once('secureConnect', () => {
				assert.equal(sock.getProtocol(), 'TLSv1.3')
				sock.write(
					`${JSON.stringify({
						jsonrpc: '2.0',
						id: 1,
						method: 'auth.hello',
						params: { control_token: token }
					})}\n`
				)
			})
			sock.on('data', (chunk) => {
				buf += chunk.toString('utf8')
				if (buf.includes('\n')) {
					const parsed = JSON.parse(buf.split('\n')[0])
					sock.destroy()
					resolve(parsed)
				}
			})
			sock.once('error', reject)
		})
		assert.equal(authResp.result?.authenticated, true)
	} finally {
		bus.shutdown()
		for (const [k, v] of Object.entries(savedEnv)) {
			if (v === undefined) delete process.env[k]
			else process.env[k] = v
		}
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('meshTimeoutFor, daemonTimeoutFor, and lattice-ports mTLS settings validation', () => {
	// meshTimeoutFor handles wait_ms and automation methods
	assert.ok(meshTimeoutFor('queue.pull', { wait_ms: 25_000 }) >= 35_000)
	assert.ok(meshTimeoutFor('msg.inbox', { wait_ms: 40_000 }) >= 50_000)
	assert.ok(meshTimeoutFor('adapter.invoke', {}) >= 45_000)
	assert.ok(meshTimeoutFor('adapter.invoke', { timeout_ms: 90_000 }) >= 105_000)
	assert.ok(meshTimeoutFor('loop.run_now', {}) >= 45_000)
	assert.ok(meshTimeoutFor('flow.apply', {}) >= 45_000)
	assert.ok(meshTimeoutFor('agent.ask', { timeout_ms: 180_000 }) > 180_000)

	// daemonTimeoutFor adaptive timeouts
	assert.equal(daemonTimeoutFor('queue.pull', { wait_ms: 20_000 }), 25_000)
	assert.equal(daemonTimeoutFor('msg.inbox', { wait_ms: 1_000 }), 8_000)
	assert.equal(daemonTimeoutFor('adapter.invoke', {}), 30_000)
	assert.equal(daemonTimeoutFor('adapter.invoke', { timeout_ms: 45_000 }), 55_000)
	assert.equal(daemonTimeoutFor('loop.run_now', {}), 30_000)
	assert.equal(daemonTimeoutFor('flow.apply', {}), 30_000)
	assert.equal(daemonTimeoutFor('webhook.test', {}), 30_000)
	assert.equal(daemonTimeoutFor('vault.overview', {}), 10_000)
	assert.equal(daemonTimeoutFor('queue.list', {}), 8_000)

	// lattice-ports mTLS settings persistence & validation
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-ports-mtls-'))
	const prev = process.env.LATTICE_NETWORK_SETTINGS
	process.env.LATTICE_NETWORK_SETTINGS = path.join(tmpDir, 'network.json')
	try {
		const saved = writeNetworkSettings({
			listen_port: 3478,
			mtls_enabled: true,
			mtls_required: false,
			mtls_port: 3479,
			mtls_default_for_peers: true,
			mtls_strict_web: false,
			mtls_tls_dir: '/tmp/custom-tls'
		})
		assert.equal(saved.mtls_enabled, true)
		assert.equal(saved.mtls_port, 3479)
		assert.equal(saved.mtls_default_for_peers, true)
		assert.equal(readNetworkSettings().mtls_tls_dir, '/tmp/custom-tls')

		// Invalid mtls_port values must be rejected
		assert.throws(() => writeNetworkSettings({ mtls_port: 22 }), /mtls_port/)
		assert.throws(() => writeNetworkSettings({ mtls_port: 80 }), /mtls_port/)
		assert.throws(() => writeNetworkSettings({ mtls_port: 3478 }), /mtls_port/)
		assert.throws(() => writeNetworkSettings({ mtls_port: 70000 }), /mtls_port/)
	} finally {
		if (prev === undefined) delete process.env.LATTICE_NETWORK_SETTINGS
		else process.env.LATTICE_NETWORK_SETTINGS = prev
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

function httpRequestRaw(url, { method = 'GET', headers = {}, body = null, agent = undefined } = {}) {
	return new Promise((resolve, reject) => {
		const u = new URL(url)
		const lib = u.protocol === 'https:' ? https : http
		const req = lib.request(u, { method, headers, agent }, (res) => {
			const protocol = res.socket?.getProtocol?.() || null
			const chunks = []
			res.on('data', (c) => chunks.push(c))
			res.on('end', () => {
				const raw = Buffer.concat(chunks)
				let json = null
				try {
					json = JSON.parse(raw.toString('utf8'))
				} catch {
					/* non-json */
				}
				resolve({ status: res.statusCode, headers: res.headers, raw, json, protocol })
			})
		})
		req.on('error', reject)
		if (body != null) req.end(body)
		else req.end()
	})
}

test('server.mjs end-to-end: split-listener TLS 1.3 mTLS, /api/bridge encryption metadata, /api/tls/reload, and opt-in /webhooks/<slug> proxy', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-srv-e2e-'))
	const runtimeDir = path.join(tmpDir, 'run')
	const stateDir = path.join(tmpDir, 'state')
	const dataDir = path.join(tmpDir, 'data')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 })

	const { tlsDir } = generateTestPki(tmpDir)
	const token = 'e2e-control-token-xyz'
	fs.writeFileSync(path.join(runtimeDir, 'control.token'), token, { mode: 0o600 })

	// Mock local webhook HTTP receiver
	let receivedWebhook = null
	const webhookReceiver = http.createServer((req, res) => {
		const chunks = []
		req.on('data', (c) => chunks.push(c))
		req.on('end', () => {
			receivedWebhook = {
				url: req.url,
				headers: req.headers,
				rawBody: Buffer.concat(chunks)
			}
			res.writeHead(202, { 'content-type': 'application/json' })
			res.end(JSON.stringify({ accepted: true }))
		})
	})
	await new Promise((resolve) => webhookReceiver.listen(0, '127.0.0.1', resolve))
	const webhookPort = webhookReceiver.address().port

	// Mock daemon control TLS 1.3 mTLS server
	const controlServer = tls.createServer(
		buildMtlsServerOptions({ tlsDir, role: 'ui' }),
		(socket) => {
			let buf = ''
			let authed = false
			socket.on('data', (chunk) => {
				buf += chunk.toString('utf8')
				let nl
				while ((nl = buf.indexOf('\n')) !== -1) {
					const line = buf.slice(0, nl)
					buf = buf.slice(nl + 1)
					if (!line.trim()) continue
					const msg = JSON.parse(line)
					if (msg.method === 'auth.hello' && msg.params?.control_token === token) {
						authed = true
						socket.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { ok: true } })}\n`)
					} else if (authed && msg.method === 'system.info') {
						socket.write(
							`${JSON.stringify({
								jsonrpc: '2.0',
								id: msg.id,
								result: { runtime_dir: runtimeDir, pid: process.pid, started_at: '2026-12-20T00:00:00Z' }
							})}\n`
						)
					} else if (authed && msg.method === 'session.get') {
						socket.write(
							`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { schema_version: 1, workspaces: [] } })}\n`
						)
					} else if (authed && msg.method === 'webhook.get') {
						const slug = msg.params?.slug
						if (slug === 'github-ci') {
							socket.write(
								`${JSON.stringify({
									jsonrpc: '2.0',
									id: msg.id,
									result: { webhook: { slug, enabled: true, expose_via_hub: true } }
								})}\n`
							)
						} else if (slug === 'private-hook') {
							socket.write(
								`${JSON.stringify({
									jsonrpc: '2.0',
									id: msg.id,
									result: { webhook: { slug, enabled: true, expose_via_hub: false } }
								})}\n`
							)
						} else {
							socket.write(
								`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, error: { code: -32000, message: 'not found' } })}\n`
							)
						}
					} else if (authed && msg.method === 'webhook.status') {
						socket.write(
							`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { port: webhookPort } })}\n`
						)
					} else {
						socket.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { ok: true } })}\n`)
					}
				}
			})
		}
	)
	controlServer.on('tlsClientError', () => {})
	await new Promise((resolve) => controlServer.listen(0, '127.0.0.1', resolve))
	const controlPort = controlServer.address().port

	fs.writeFileSync(
		path.join(runtimeDir, 'mtls.json'),
		JSON.stringify({
			control_tls_port: controlPort,
			pty_tls_port: controlPort,
			required: true,
			unix_sockets_enabled: false,
			tls_dir: tlsDir
		}),
		{ mode: 0o600 }
	)

	// Pre-plant stale plaintext sockets to prove MEDIUM-4 unlinks them and skips binding when mTLS is required
	const staleWebSock = path.join(runtimeDir, 'web.sock')
	const staleBusSock = path.join(runtimeDir, 'bus.sock')
	fs.writeFileSync(staleWebSock, 'stale-web', { mode: 0o600 })
	fs.writeFileSync(staleBusSock, 'stale-bus', { mode: 0o600 })

	const httpPort = await getFreePort()
	const mtlsPort = await getFreePort()
	const serverPath = path.resolve(import.meta.dirname, '..', 'server.mjs')

	const child = spawn(process.execPath, [serverPath], {
		env: {
			...process.env,
			PORT: String(httpPort),
			LATTICE_HOST: '127.0.0.1',
			LATTICE_MTLS: '1',
			LATTICE_MTLS_PORT: String(mtlsPort),
			LATTICE_TLS_DIR: tlsDir,
			LATTICE_RUNTIME_DIR: runtimeDir,
			LATTICE_STATE_DIR: stateDir,
			LATTICE_DATA_DIR: dataDir,
			LATTICE_SKIP_DAEMON_START: '1',
			LATTICE_SKIP_HARNESS_SYNC: '1',
			LATTICE_SKIP_USAGE_POLLER: '1',
			LATTICE_MESH: '0'
		},
		stdio: ['ignore', 'pipe', 'pipe']
	})

	let stderr = ''
	child.stderr.on('data', (c) => {
		stderr += c.toString('utf8')
	})

	let childExited = false
	const childExitPromise = new Promise((resolve) =>
		child.once('exit', () => {
			childExited = true
			resolve()
		})
	)

	try {
		// Wait for both HTTP and mTLS listeners to come up
		const mtlsAgent = createMtlsHttpsAgent({ tlsDir, role: 'cli', serverName: 'localhost' })
		let ready = false
		for (let i = 0; i < 60; i++) {
			try {
				const h = await httpRequestRaw(`https://127.0.0.1:${mtlsPort}/api/health`, { agent: mtlsAgent })
				if (h.status === 200 && h.json?.ok) {
					ready = true
					break
				}
			} catch {
				/* retry */
			}
			await new Promise((r) => setTimeout(r, 80))
		}
		assert.equal(ready, true, `server did not start cleanly: ${stderr}`)

		// 0a. HIGH-2: mtls.json advertises real bound web_mtls_port with 0o600 and preserves daemon fields
		const liveDisc = JSON.parse(fs.readFileSync(path.join(runtimeDir, 'mtls.json'), 'utf8'))
		const liveMode = fs.statSync(path.join(runtimeDir, 'mtls.json')).mode & 0o777
		assert.equal(liveMode, 0o600)
		assert.equal(liveDisc.web_mtls_port, mtlsPort)
		assert.equal(liveDisc.control_tls_port, controlPort)
		assert.equal(liveDisc.pty_tls_port, controlPort)
		assert.equal(liveDisc.required, true)

		// 0b. MEDIUM-4: plaintext web.sock & bus.sock were unlinked and NOT bound when mTLS is required
		assert.equal(fs.existsSync(staleWebSock), false, 'stale web.sock must be unlinked and skipped when mTLS is required')
		assert.equal(fs.existsSync(staleBusSock), false, 'stale bus.sock must be unlinked and skipped when mTLS is required')

		// 1. Dedicated split mTLS listener speaks TLSv1.3 and surfaces encryption + PQC metadata on /api/bridge & /api/machines/local/status
		const bridge = await httpRequestRaw(`https://127.0.0.1:${mtlsPort}/api/bridge`, { agent: mtlsAgent })
		assert.equal(bridge.status, 200)
		assert.equal(bridge.protocol, 'TLSv1.3')
		assert.equal(bridge.json.daemon_ok, true)
		assert.equal(bridge.json.encryption.inner_mtls, true)
		assert.equal(bridge.json.encryption.tls_version, 'TLSv1.3')
		assert.equal(bridge.json.encryption.daemon_ipc_mtls, true)
		assert.match(bridge.json.encryption.ca_fingerprint_sha256, /^[0-9a-f]{64}$/)
		assert.match(bridge.json.encryption.cert_fingerprint_sha256, /^[0-9a-f]{64}$/)
		assert.equal(bridge.json.encryption.pqc.preferred_group, 'X25519MLKEM768')
		assert.equal(bridge.json.encryption.pqc.strict_groups, PQC_STRICT_GROUPS)
		assert.deepEqual(bridge.json.encryption.pqc.ciphers, [
			'TLS_AES_256_GCM_SHA384',
			'TLS_CHACHA20_POLY1305_SHA256'
		])
		assert.equal(bridge.json.encryption.pqc.required, false)
		assert.equal(bridge.json.encryption.pqc.negotiated_cipher, 'TLS_AES_256_GCM_SHA384')

		const localStatus = await httpRequestRaw(`https://127.0.0.1:${mtlsPort}/api/machines/local/status`, {
			agent: mtlsAgent
		})
		assert.equal(localStatus.status, 200)
		assert.equal(localStatus.json.encryption.pqc.preferred_group, 'X25519MLKEM768')
		assert.equal(localStatus.json.encryption.pqc.strict_groups, PQC_STRICT_GROUPS)
		assert.deepEqual(localStatus.json.encryption.pqc.ciphers, [
			'TLS_AES_256_GCM_SHA384',
			'TLS_CHACHA20_POLY1305_SHA256'
		])
		assert.equal(localStatus.json.encryption.pqc.required, false)

		// 2. POST /api/tls/reload succeeds on local host
		const reloaded = await httpRequestRaw(`http://127.0.0.1:${httpPort}/api/tls/reload`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: '{}'
		})
		assert.equal(reloaded.status, 200)
		assert.equal(reloaded.json.ok, true)
		assert.match(reloaded.json.cert_fingerprint_sha256, /^[0-9a-f]{64}$/)

		// 3. Opt-in inbound webhook proxy: private-hook (expose_via_hub=false) -> 404
		const privRes = await httpRequestRaw(`http://127.0.0.1:${httpPort}/webhooks/private-hook`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: '{"event":"secret"}'
		})
		assert.equal(privRes.status, 404)
		assert.equal(receivedWebhook, null)

		// 4. Opt-in inbound webhook proxy: github-ci (enabled && expose_via_hub) -> 202 with exact bytes + HMAC sig + proxy header!
		const exactWireBody = Buffer.from('{"action":"opened","n":  42}\n', 'utf8')
		const pubRes = await httpRequestRaw(`http://127.0.0.1:${httpPort}/webhooks/github-ci?src=gh`, {
			method: 'POST',
			headers: {
				'content-type': 'application/json',
				'x-hub-signature-256': 'sha256=deadbeef',
				'x-github-delivery': 'deliv-1'
			},
			body: exactWireBody
		})
		assert.equal(pubRes.status, 202)
		assert.equal(pubRes.json.accepted, true)
		assert.ok(receivedWebhook)
		assert.equal(receivedWebhook.url, '/webhooks/github-ci?src=gh')
		assert.deepEqual(receivedWebhook.rawBody, exactWireBody)
		assert.equal(receivedWebhook.headers['x-hub-signature-256'], 'sha256=deadbeef')
		assert.equal(receivedWebhook.headers['x-github-delivery'], 'deliv-1')
		assert.equal(receivedWebhook.headers['x-lattice-webhook-proxied'], '1')

		// 5. POST /api/rpc?machine=... validates slug and rejects unknown remote machines
		const badSlug = await httpRequestRaw(`http://127.0.0.1:${httpPort}/api/rpc?machine=bad/slug!`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ method: 'queue.list', params: {} })
		})
		assert.equal(badSlug.status, 400)

		const unknownMach = await httpRequestRaw(`http://127.0.0.1:${httpPort}/api/rpc?machine=ghost-box`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ method: 'queue.list', params: {} })
		})
		assert.equal(unknownMach.status, 404)

		mtlsAgent.destroy()

		// 6. HIGH-2 shutdown: SIGTERM clears web_mtls_port: null while preserving daemon control_tls_port/pty_tls_port
		child.kill('SIGTERM')
		await childExitPromise
		const afterDisc = JSON.parse(fs.readFileSync(path.join(runtimeDir, 'mtls.json'), 'utf8'))
		assert.equal(afterDisc.web_mtls_port, null)
		assert.equal(afterDisc.control_tls_port, controlPort)
		assert.equal(afterDisc.pty_tls_port, controlPort)
		assert.equal(fs.statSync(path.join(runtimeDir, 'mtls.json')).mode & 0o777, 0o600)
	} finally {
		if (!childExited) {
			child.kill('SIGTERM')
			await childExitPromise
		}
		await new Promise((resolve) => controlServer.close(resolve))
		await new Promise((resolve) => webhookReceiver.close(resolve))
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

let cachedServerHelpers = null
async function loadServerSecurityHelpers() {
	if (cachedServerHelpers) return cachedServerHelpers
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-srv-helpers-'))
	const saved = {
		LATTICE_SERVER_NO_LISTEN: process.env.LATTICE_SERVER_NO_LISTEN,
		LATTICE_HEADLESS: process.env.LATTICE_HEADLESS,
		LATTICE_SKIP_HARNESS_SYNC: process.env.LATTICE_SKIP_HARNESS_SYNC,
		LATTICE_SKIP_DAEMON_START: process.env.LATTICE_SKIP_DAEMON_START,
		LATTICE_SKIP_USAGE_POLLER: process.env.LATTICE_SKIP_USAGE_POLLER,
		LATTICE_MESH: process.env.LATTICE_MESH,
		LATTICE_MTLS: process.env.LATTICE_MTLS,
		LATTICE_MTLS_REQUIRED: process.env.LATTICE_MTLS_REQUIRED,
		LATTICE_RUNTIME_DIR: process.env.LATTICE_RUNTIME_DIR,
		LATTICE_STATE_DIR: process.env.LATTICE_STATE_DIR,
		LATTICE_DATA_DIR: process.env.LATTICE_DATA_DIR,
		LATTICE_NETWORK_SETTINGS: process.env.LATTICE_NETWORK_SETTINGS
	}
	process.env.LATTICE_SERVER_NO_LISTEN = '1'
	process.env.LATTICE_HEADLESS = '1'
	process.env.LATTICE_SKIP_HARNESS_SYNC = '1'
	process.env.LATTICE_SKIP_DAEMON_START = '1'
	process.env.LATTICE_SKIP_USAGE_POLLER = '1'
	process.env.LATTICE_MESH = '0'
	process.env.LATTICE_MTLS = '0'
	delete process.env.LATTICE_MTLS_REQUIRED
	process.env.LATTICE_RUNTIME_DIR = path.join(tmpDir, 'run')
	process.env.LATTICE_STATE_DIR = path.join(tmpDir, 'state')
	process.env.LATTICE_DATA_DIR = path.join(tmpDir, 'data')
	process.env.LATTICE_NETWORK_SETTINGS = path.join(tmpDir, 'network.json')
	fs.mkdirSync(process.env.LATTICE_RUNTIME_DIR, { recursive: true, mode: 0o700 })
	fs.mkdirSync(process.env.LATTICE_STATE_DIR, { recursive: true, mode: 0o700 })
	fs.mkdirSync(process.env.LATTICE_DATA_DIR, { recursive: true, mode: 0o700 })
	try {
		cachedServerHelpers = await import('../server.mjs')
	} finally {
		for (const [k, v] of Object.entries(saved)) {
			if (v === undefined) delete process.env[k]
			else process.env[k] = v
		}
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
	return cachedServerHelpers
}

test('CRITICAL-2: REMOTE_FORBIDDEN_RPC_PREFIXES & assertAllowedRemoteRpcPayload block dangerous remote RPCs while allowing mesh queues/msgs/overview lists', async () => {
	const {
		REMOTE_FORBIDDEN_RPC_PREFIXES,
		isAllowedRemoteRpcMethod,
		assertAllowedRemoteRpcPayload
	} = await loadServerSecurityHelpers()

	assert.ok(Array.isArray(REMOTE_FORBIDDEN_RPC_PREFIXES))

	const mustBlock = [
		'adapter.create',
		'adapter.upsert',
		'adapter.delete',
		'adapter.cursor.reset',
		'harness.upsert',
		'harness.delete',
		'endpoint.upsert',
		'endpoint.delete',
		'schedule.upsert',
		'schedule.toggle',
		'schedule.delete',
		'schedule.run_now',
		'registry.register',
		'registry.delete',
		'registry.clear',
		'registry.set_default',
		'registry.rename',
		'flow.apply',
		'flow.delete',
		'loop.create',
		'loop.upsert',
		'loop.delete',
		'loop.pause',
		'loop.resume',
		'loop.run_now',
		'settings.update',
		'settings.set',
		'webhook.create',
		'webhook.upsert',
		'webhook.delete',
		'webhook.test',
		'tls.reload',
		'tls.enable',
		'tls.disable',
		'vault.set',
		'vault.get',
		'vault.list',
		'vault.overview',
		'vault.delete',
		'vault.meta',
		'queue.create',
		'queue.delete',
		'queue.purge',
		'queue.pause',
		'queue.resume',
		'queue.dlq.replay',
		'trace.enable',
		'trace.disable',
		'trace.purge',
		'trace.prune',
		'eval.judge.set',
		'eval.target.create',
		'eval.target.upsert',
		'eval.target.delete',
		'system.update.check',
		'system.update.install',
		'secret.prompt',
		'secret.prompt.respond'
	]
	for (const method of mustBlock) {
		assert.equal(isAllowedRemoteRpcMethod(method), false, `${method} must be blocked remotely`)
		assert.throws(
			() => assertAllowedRemoteRpcPayload({ method, params: {} }),
			(err) => err?.status === 403 && err?.code === 'FORBIDDEN_PROXY_RPC',
			`assertAllowedRemoteRpcPayload must reject ${method}`
		)
		// Nested inside session.batch and /api/batch must ALSO be blocked
		assert.throws(
			() =>
				assertAllowedRemoteRpcPayload({
					method: 'session.batch',
					params: { ops: [{ method, params: {} }] }
				}),
			(err) => err?.status === 403 && err?.code === 'FORBIDDEN_PROXY_RPC',
			`nested session.batch must reject ${method}`
		)
		assert.throws(
			() => assertAllowedRemoteRpcPayload({ ops: [{ method, params: {} }] }, { isBatchEndpoint: true }),
			(err) => err?.status === 403 && err?.code === 'FORBIDDEN_PROXY_RPC',
			`/api/batch must reject ${method}`
		)
	}

	const mustAllow = [
		'queue.push',
		'queue.pull',
		'queue.ack',
		'queue.nack',
		'queue.heartbeat',
		'queue.list',
		'msg.send',
		'msg.list',
		'adapter.list',
		'adapter.get',
		'loop.list',
		'webhook.list',
		'flow.list'
	]
	for (const method of mustAllow) {
		assert.equal(isAllowedRemoteRpcMethod(method), true, `${method} must be allowed remotely`)
		assert.doesNotThrow(
			() => assertAllowedRemoteRpcPayload({ method, params: {} }),
			`assertAllowedRemoteRpcPayload must allow ${method}`
		)
	}
})

test('CRITICAL-2: HOST_ADMIN_RPC_RE & isHostAdminRpc guard settings.update/set, webhook.test, tls.reload, flow.apply', async () => {
	const { HOST_ADMIN_RPC_RE, isHostAdminRpc } = await loadServerSecurityHelpers()

	const mustMatch = [
		'settings.update',
		'settings.set',
		'system.update.check',
		'system.update.install',
		'secret.prompt',
		'secret.prompt.respond',
		'webhook.test',
		'webhook.create',
		'webhook.upsert',
		'webhook.delete',
		'tls.reload',
		'tls.enable',
		'tls.disable',
		'flow.apply',
		'flow.delete',
		'vault.set',
		'vault.delete',
		'vault.meta',
		'adapter.create',
		'adapter.upsert',
		'adapter.delete',
		'adapter.cursor.reset',
		'harness.upsert',
		'harness.delete',
		'endpoint.upsert',
		'endpoint.delete',
		'schedule.upsert',
		'schedule.toggle',
		'schedule.delete',
		'schedule.run_now',
		'registry.register',
		'registry.delete',
		'registry.clear',
		'registry.set_default',
		'registry.rename',
		'loop.create',
		'loop.upsert',
		'loop.delete',
		'loop.pause',
		'loop.resume',
		'loop.run_now',
		'queue.create',
		'queue.delete',
		'queue.purge',
		'queue.pause',
		'queue.resume',
		'queue.dlq.replay',
		'trace.enable',
		'trace.disable',
		'trace.purge',
		'trace.prune',
		'eval.judge.set',
		'eval.target.create',
		'eval.target.upsert',
		'eval.target.delete',
		'settings.get',
		'vault.list',
		'tls.status',
		'memory.delete',
		'eval.run.start',
		'watch.global'
	]
	for (const method of mustMatch) {
		assert.equal(HOST_ADMIN_RPC_RE.test(method), true, `HOST_ADMIN_RPC_RE must match ${method}`)
		assert.equal(isHostAdminRpc(method, {}), true, `isHostAdminRpc must match ${method}`)
		assert.equal(
			isHostAdminRpc('session.batch', { ops: [{ method, params: {} }] }),
			true,
			`nested session.batch must match host-admin ${method}`
		)
	}

	const mustNotMatch = ['queue.push', 'queue.pull', 'adapter.list', 'msg.send']
	for (const method of mustNotMatch) {
		assert.equal(HOST_ADMIN_RPC_RE.test(method), false, `HOST_ADMIN_RPC_RE must not match ${method}`)
		assert.equal(isHostAdminRpc(method, {}), false, `isHostAdminRpc must not match ${method}`)
	}
})

test('HIGH-2: updateMtlsDiscoveryWebPort writes 0o600 atomically, preserves daemon fields, clears cleanly, and rejects symlinks', async () => {
	const { updateMtlsDiscoveryWebPort } = await loadServerSecurityHelpers()
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mtls-disc-'))
	const runtimeDir = path.join(tmpDir, 'run')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	const mtlsPath = path.join(runtimeDir, 'mtls.json')

	try {
		// 1. Clearing when mtls.json does not exist must be a clean no-op
		assert.equal(updateMtlsDiscoveryWebPort(runtimeDir, null), null)
		assert.equal(fs.existsSync(mtlsPath), false)

		// 2. Preserves daemon-owned fields (control_tls_port, pty_tls_port, control_addr, pty_addr, fingerprints)
		fs.writeFileSync(
			mtlsPath,
			JSON.stringify({
				version: 1,
				enabled: true,
				required: true,
				control_tls_port: 41001,
				pty_tls_port: 41002,
				control_addr: '127.0.0.1:41001',
				pty_addr: '127.0.0.1:41002',
				ca_fingerprint_sha256: 'a'.repeat(64)
			}),
			{ mode: 0o644 }
		)

		const updated = updateMtlsDiscoveryWebPort(runtimeDir, 3479)
		assert.equal(updated.web_mtls_port, 3479)
		assert.equal(updated.control_tls_port, 41001)
		assert.equal(updated.pty_tls_port, 41002)
		assert.equal(updated.control_addr, '127.0.0.1:41001')
		assert.equal(updated.pty_addr, '127.0.0.1:41002')
		assert.equal(updated.ca_fingerprint_sha256, 'a'.repeat(64))
		assert.equal(fs.statSync(mtlsPath).mode & 0o777, 0o600)
		// No leftover tmp files
		const leftover = fs.readdirSync(runtimeDir).filter((f) => f.startsWith('.mtls.json.tmp.'))
		assert.deepEqual(leftover, [])

		// 3. Clearing web_mtls_port to null preserves all daemon fields and 0o600 permissions
		const cleared = updateMtlsDiscoveryWebPort(runtimeDir, null)
		assert.equal(cleared.web_mtls_port, null)
		assert.equal(cleared.control_tls_port, 41001)
		assert.equal(cleared.pty_tls_port, 41002)
		assert.equal(cleared.control_addr, '127.0.0.1:41001')
		assert.equal(cleared.pty_addr, '127.0.0.1:41002')
		assert.equal(fs.statSync(mtlsPath).mode & 0o777, 0o600)

		// 4. Rejects symlinks and never modifies the symlink target
		const decoyTarget = path.join(tmpDir, 'decoy.json')
		fs.writeFileSync(decoyTarget, '{"decoy":true}\n', { mode: 0o600 })
		fs.unlinkSync(mtlsPath)
		fs.symlinkSync(decoyTarget, mtlsPath)
		assert.throws(() => updateMtlsDiscoveryWebPort(runtimeDir, 3479), /symlink/i)
		assert.equal(fs.readFileSync(decoyTarget, 'utf8'), '{"decoy":true}\n')
	} finally {
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('MEDIUM-4: control-bus skips binding plaintext bus.sock and unlinks stale bus.sock when mTLS is required', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mtls-bus-req-'))
	const runtimeDir = path.join(tmpDir, 'run')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	const { tlsDir } = generateTestPki(tmpDir)

	fs.writeFileSync(
		path.join(runtimeDir, 'mtls.json'),
		JSON.stringify({
			control_tls_port: 41010,
			pty_tls_port: 41011,
			required: true,
			unix_sockets_enabled: false,
			tls_dir: tlsDir
		}),
		{ mode: 0o600 }
	)

	const staleBusSock = path.join(runtimeDir, 'bus.sock')
	fs.writeFileSync(staleBusSock, 'stale-bus-socket', { mode: 0o600 })

	const savedEnv = {
		LATTICE_BUS_SOCKET: process.env.LATTICE_BUS_SOCKET,
		LATTICE_BUS_TCP: process.env.LATTICE_BUS_TCP,
		LATTICE_TLS_DIR: process.env.LATTICE_TLS_DIR,
		LATTICE_DATA_DIR: process.env.LATTICE_DATA_DIR,
		LATTICE_NETWORK_SETTINGS: process.env.LATTICE_NETWORK_SETTINGS
	}
	delete process.env.LATTICE_BUS_SOCKET
	delete process.env.LATTICE_BUS_TCP
	process.env.LATTICE_TLS_DIR = tlsDir
	process.env.LATTICE_DATA_DIR = tmpDir
	process.env.LATTICE_NETWORK_SETTINGS = path.join(tmpDir, 'network.json')

	const fakeRpc = {
		call: async (method) => (method === 'session.get' ? { schema_version: 1, workspaces: [] } : { ok: true }),
		close() {}
	}
	const bus = createControlBus({ runtimeDir, rpcClient: fakeRpc })
	try {
		const startedSock = bus.startBusSocket()
		assert.equal(startedSock, null)
		await new Promise((r) => setTimeout(r, 50))
		assert.equal(fs.existsSync(staleBusSock), false, 'stale bus.sock must be unlinked and not rebound')
		const bindings = await bus.dispatch('bindings.info', {})
		assert.equal(bindings.bus_sock, null)
	} finally {
		bus.shutdown()
		for (const [k, v] of Object.entries(savedEnv)) {
			if (v === undefined) delete process.env[k]
			else process.env[k] = v
		}
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('PQC TLS 1.3 mTLS negotiates X25519MLKEM768 + 256-bit TLS_AES_256_GCM_SHA384 and rejects 128-bit TLS_AES_128_GCM_SHA256', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-pqc-tls-'))
	const { tlsDir } = generateTestPki(tmpDir)

	assert.equal(PQC_TLS13_CIPHERS, 'TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256')
	assert.equal(PQC_PREFERRED_GROUPS, 'X25519MLKEM768:SecP384r1MLKEM1024:X25519')
	assert.equal(PQC_STRICT_GROUPS, 'X25519MLKEM768:SecP384r1MLKEM1024')

	const srvOpts = buildMtlsServerOptions({ tlsDir, role: 'ui' })
	assert.equal(srvOpts.ciphers, PQC_TLS13_CIPHERS)
	assert.equal(srvOpts.ecdhCurve, PQC_PREFERRED_GROUPS)

	const server = tls.createServer(srvOpts, (sock) => {
		sock.write(JSON.stringify({ proto: sock.getProtocol(), cipher: sock.getCipher()?.name }) + '\n')
		sock.end()
	})
	server.on('tlsClientError', () => {})
	await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
	const port = server.address().port

	try {
		// 1. Default PQC client + server negotiate X25519MLKEM768 + TLS_AES_256_GCM_SHA384 (never AES-128)
		const cliOpts = buildMtlsTlsOptions({ tlsDir, role: 'cli', serverName: 'localhost' })
		assert.equal(cliOpts.ciphers, PQC_TLS13_CIPHERS)
		assert.equal(cliOpts.ecdhCurve, PQC_PREFERRED_GROUPS)

		const pqcInfo = await new Promise((resolve, reject) => {
			const sock = tls.connect({ host: '127.0.0.1', port, ...cliOpts })
			sock.once('secureConnect', () => {
				const inspected = inspectTlsSocketPqc(sock)
				sock.end()
				resolve(inspected)
			})
			sock.once('error', reject)
		})
		assert.equal(pqcInfo.protocol, 'TLSv1.3')
		assert.equal(pqcInfo.cipher, 'TLS_AES_256_GCM_SHA384')
		assert.notEqual(pqcInfo.cipher, 'TLS_AES_128_GCM_SHA256')
		assert.equal(pqcInfo.keyExchange, 'pqc-kem-hybrid')
		assert.equal(pqcInfo.pqc, true)

		// 2. Wire-level verification via openssl s_client confirms X25519MLKEM768 + TLS_AES_256_GCM_SHA384
		const sClientOut = await new Promise((resolve, reject) => {
			const child = execFile(
				'openssl',
				[
					's_client',
					'-connect',
					`127.0.0.1:${port}`,
					'-CAfile',
					path.join(tlsDir, 'ca.crt'),
					'-cert',
					path.join(tlsDir, 'cli.crt'),
					'-key',
					path.join(tlsDir, 'cli.key'),
					'-groups',
					PQC_PREFERRED_GROUPS,
					'-tls1_3'
				],
				{ timeout: 5000 },
				(_err, stdout, stderr) => resolve(`${stdout}\n${stderr}`)
			)
			child.once('error', reject)
			child.stdin.end()
		})
		assert.match(sClientOut, /Negotiated TLS1\.3 group:\s*X25519MLKEM768/i)
		assert.match(sClientOut, /Cipher is TLS_AES_256_GCM_SHA384/i)

		// 3. Classical-only X25519 client succeeds in non-strict interop mode & inspectTlsSocketPqc marks pqc=false
		const cliMat = loadTlsMaterial({ tlsDir, role: 'cli' })
		const classicalInfo = await new Promise((resolve, reject) => {
			const sock = tls.connect({
				host: '127.0.0.1',
				port,
				ca: cliMat.ca,
				cert: cliMat.cert,
				key: cliMat.key,
				servername: 'localhost',
				minVersion: 'TLSv1.3',
				maxVersion: 'TLSv1.3',
				ciphers: PQC_TLS13_CIPHERS,
				ecdhCurve: 'X25519'
			})
			sock.once('secureConnect', () => {
				const inspected = inspectTlsSocketPqc(sock)
				sock.end()
				resolve(inspected)
			})
			sock.once('error', reject)
		})
		assert.equal(classicalInfo.protocol, 'TLSv1.3')
		assert.equal(classicalInfo.cipher, 'TLS_AES_256_GCM_SHA384')
		assert.equal(classicalInfo.keyExchange, 'X25519')
		assert.equal(classicalInfo.pqc, false)

		// 4. 128-bit-only TLS_AES_128_GCM_SHA256 client MUST be rejected (no shared cipher)
		await assert.rejects(
			() =>
				new Promise((resolve, reject) => {
					const sock = tls.connect({
						host: '127.0.0.1',
						port,
						ca: cliMat.ca,
						cert: cliMat.cert,
						key: cliMat.key,
						servername: 'localhost',
						minVersion: 'TLSv1.3',
						maxVersion: 'TLSv1.3',
						ciphers: 'TLS_AES_128_GCM_SHA256',
						ecdhCurve: PQC_PREFERRED_GROUPS
					})
					sock.once('secureConnect', () => {
						sock.destroy()
						resolve()
					})
					sock.once('error', reject)
				})
		)
	} finally {
		await new Promise((resolve) => server.close(resolve))
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('PQC strict mode (pqcRequired: true) rejects classical-only X25519 clients at TLS handshake', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-pqc-strict-'))
	const { tlsDir } = generateTestPki(tmpDir)

	const prevEnv = process.env.LATTICE_PQC_REQUIRED
	try {
		delete process.env.LATTICE_PQC_REQUIRED
		const policyFromSettings = resolveMtlsPolicy({
			networkSettings: { pqc_required: true }
		})
		assert.equal(policyFromSettings.pqcRequired, true)
		assert.equal(policyFromSettings.pqcGroups, PQC_STRICT_GROUPS)
		assert.equal(policyFromSettings.pqcCiphers, PQC_TLS13_CIPHERS)

		process.env.LATTICE_PQC_REQUIRED = '1'
		const policyFromEnv = resolveMtlsPolicy({})
		assert.equal(policyFromEnv.pqcRequired, true)
		assert.equal(policyFromEnv.pqcGroups, PQC_STRICT_GROUPS)

		process.env.LATTICE_PQC_REQUIRED = 'on'
		const policyFromOn = resolveMtlsPolicy({})
		assert.equal(policyFromOn.pqcRequired, true)
		assert.equal(policyFromOn.pqcGroups, PQC_STRICT_GROUPS)
		delete process.env.LATTICE_PQC_REQUIRED

		const strictSrvOpts = buildMtlsServerOptions({
			tlsDir,
			role: 'ui',
			policy: { pqcRequired: true }
		})
		assert.equal(strictSrvOpts.ecdhCurve, PQC_STRICT_GROUPS)
		assert.equal(strictSrvOpts.ciphers, PQC_TLS13_CIPHERS)

		const server = https.createServer(strictSrvOpts, (_req, res) => {
			res.writeHead(200, { 'content-type': 'application/json' })
			res.end(JSON.stringify({ ok: true }))
		})
		server.on('tlsClientError', () => {})
		await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
		const port = server.address().port
		const url = `https://127.0.0.1:${port}/api/health`

		try {
			// 1. Classical-only X25519 client (even with valid CA-signed cert & 256-bit cipher!) is REJECTED
			const cliMat = loadTlsMaterial({ tlsDir, role: 'cli' })
			const classicalAgent = new https.Agent({
				ca: cliMat.ca,
				cert: cliMat.cert,
				key: cliMat.key,
				servername: 'localhost',
				minVersion: 'TLSv1.3',
				maxVersion: 'TLSv1.3',
				ciphers: PQC_TLS13_CIPHERS,
				ecdhCurve: 'X25519',
				rejectUnauthorized: true
			})
			await assert.rejects(() => httpsGetJson(url, { agent: classicalAgent }))
			classicalAgent.destroy()

			// 2. PQC client via createMtlsHttpsAgent succeeds over TLSv1.3 + X25519MLKEM768 + TLS_AES_256_GCM_SHA384
			const pqcAgent = createMtlsHttpsAgent({
				tlsDir,
				role: 'cli',
				serverName: 'localhost',
				policy: { pqcRequired: true }
			})
			const res = await new Promise((resolve, reject) => {
				const req = https.request(url, { method: 'GET', agent: pqcAgent }, (r) => {
					const socketPqc = inspectTlsSocketPqc(r.socket)
					const chunks = []
					r.on('data', (c) => chunks.push(c))
					r.on('end', () =>
						resolve({
							status: r.statusCode,
							body: JSON.parse(Buffer.concat(chunks).toString('utf8')),
							socketPqc
						})
					)
				})
				req.on('error', reject)
				req.end()
			})
			assert.equal(res.status, 200)
			assert.equal(res.body.ok, true)
			assert.equal(res.socketPqc.protocol, 'TLSv1.3')
			assert.equal(res.socketPqc.cipher, 'TLS_AES_256_GCM_SHA384')
			assert.equal(res.socketPqc.keyExchange, 'pqc-kem-hybrid')
			assert.equal(res.socketPqc.pqc, true)
			pqcAgent.destroy()
		} finally {
			await new Promise((resolve) => server.close(resolve))
		}
	} finally {
		if (prevEnv === undefined) delete process.env.LATTICE_PQC_REQUIRED
		else process.env.LATTICE_PQC_REQUIRED = prevEnv
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('SSH PQC KEX probe detects mlkem768x25519-sha256 / sntrup761x25519-sha512@openssh.com, supports pqcRequired strict mode, and safely injects -o KexAlgorithms', async () => {
	const { resolveSshPqcKexAlgorithms, injectSshPqcKexArgs, spawnWithSshPqc } =
		await loadServerSecurityHelpers()

	const both = resolveSshPqcKexAlgorithms({
		probeFn: () => 'curve25519-sha256\nsntrup761x25519-sha512@openssh.com\nmlkem768x25519-sha256\n'
	})
	assert.equal(both, 'mlkem768x25519-sha256,sntrup761x25519-sha512@openssh.com,curve25519-sha256')

	// MEDIUM-3: pqcRequired: true omits classical curve25519-sha256 fallback
	const bothStrict = resolveSshPqcKexAlgorithms({
		pqcRequired: true,
		probeFn: () => 'curve25519-sha256\nsntrup761x25519-sha512@openssh.com\nmlkem768x25519-sha256\n'
	})
	assert.equal(bothStrict, 'mlkem768x25519-sha256,sntrup761x25519-sha512@openssh.com')
	assert.equal(bothStrict.includes('curve25519-sha256'), false)

	const sntrupOnly = resolveSshPqcKexAlgorithms({
		probeFn: () => 'curve25519-sha256\nsntrup761x25519-sha512@openssh.com\n'
	})
	assert.equal(sntrupOnly, 'sntrup761x25519-sha512@openssh.com,curve25519-sha256')

	const sntrupOnlyStrict = resolveSshPqcKexAlgorithms({
		pqcRequired: true,
		probeFn: () => 'curve25519-sha256\nsntrup761x25519-sha512@openssh.com\n'
	})
	assert.equal(sntrupOnlyStrict, 'sntrup761x25519-sha512@openssh.com')

	const classicalOnly = resolveSshPqcKexAlgorithms({
		probeFn: () => 'curve25519-sha256\ndiffie-hellman-group14-sha256\n'
	})
	assert.equal(classicalOnly, null)

	const classicalOnlyStrict = resolveSshPqcKexAlgorithms({
		pqcRequired: true,
		probeFn: () => 'curve25519-sha256\ndiffie-hellman-group14-sha256\n'
	})
	assert.equal(classicalOnlyStrict, null)

	// MEDIUM-3: spawnWithSshPqc fails closed when pqcRequired=true and ssh lacks PQC KEX
	let spawnedCalls = 0
	const mockSpawn = (cmd, args, opts) => {
		spawnedCalls += 1
		return { cmd, args, opts }
	}
	assert.throws(
		() =>
			spawnWithSshPqc('ssh', ['-N', 'user@example.com'], {}, {
				pqcRequired: true,
				probeFn: () => 'curve25519-sha256\n',
				spawnImpl: mockSpawn
			}),
		/PQC is required/i
	)
	assert.equal(spawnedCalls, 0, 'must never spawn classical-only ssh when pqcRequired=true')

	const strictSpawned = spawnWithSshPqc('ssh', ['-N', '--', 'user@example.com'], {}, {
		pqcRequired: true,
		probeFn: () => 'mlkem768x25519-sha256\ncurve25519-sha256\n',
		spawnImpl: mockSpawn
	})
	assert.equal(spawnedCalls, 1)
	assert.deepEqual(strictSpawned.args.slice(0, 2), ['-o', 'KexAlgorithms=mlkem768x25519-sha256'])

	const baseArgs = ['-N', '-T', '-L', '127.0.0.1:17327:127.0.0.1:3478', '--', 'user@example.com']
	const injected = injectSshPqcKexArgs(baseArgs, both)
	assert.deepEqual(injected.slice(0, 2), ['-o', `KexAlgorithms=${both}`])
	assert.deepEqual(injected.slice(2), baseArgs)

	// Must not duplicate if KexAlgorithms is already present via -o KexAlgorithms=...
	assert.deepEqual(injectSshPqcKexArgs(injected, both), injected)
	// LOW-1: must also recognize -o KexAlgorithms <val> (space) and attached -oKexAlgorithms=... / -oKexAlgorithms <val>
	const spaceForm = ['-o', 'KexAlgorithms mlkem768x25519-sha256', '-N', 'user@example.com']
	assert.deepEqual(injectSshPqcKexArgs(spaceForm, both), spaceForm)
	const attachedEq = ['-oKexAlgorithms=mlkem768x25519-sha256', '-N', 'user@example.com']
	assert.deepEqual(injectSshPqcKexArgs(attachedEq, both), attachedEq)
	const attachedSpace = ['-oKexAlgorithms mlkem768x25519-sha256', '-N', 'user@example.com']
	assert.deepEqual(injectSshPqcKexArgs(attachedSpace, both), attachedSpace)

	// LOW-1: stop scanning at `--` so positional args after `--` never suppress KEX injection
	const afterDoubleDash = ['-N', '--', '-oKexAlgorithms=evil', 'KexAlgorithms=evil', 'user@example.com']
	const injectedAfterDash = injectSshPqcKexArgs(afterDoubleDash, both)
	assert.deepEqual(injectedAfterDash.slice(0, 2), ['-o', `KexAlgorithms=${both}`])
	assert.deepEqual(injectedAfterDash.slice(2), afterDoubleDash)

	// LOW-1: reject invalid kexAlgorithms characters cleanly
	for (const bad of [
		'',
		'mlkem768x25519-sha256;id',
		'mlkem768x25519-sha256\nProxyCommand=evil',
		'mlkem768x25519-sha256 foo',
		'mlkem768x25519-sha256,,curve25519-sha256',
		',mlkem768x25519-sha256'
	]) {
		assert.throws(() => injectSshPqcKexArgs(baseArgs, bad), /invalid SSH KexAlgorithms/i)
	}

	// Must pass through unchanged when null
	assert.deepEqual(injectSshPqcKexArgs(baseArgs, null), baseArgs)
})

test('LOW-2 & MEDIUM-2: inspectTlsSocketPqc honesty (SecP384r1MLKEM1024, server sockets, unauthorized guard) and busTcpServer pqc_required policy', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-pqc-audit-'))
	const runtimeDir = path.join(tmpDir, 'run')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	const { tlsDir } = generateTestPki(tmpDir)
	const token = 'bus-pqc-strict-token'
	fs.writeFileSync(path.join(runtimeDir, 'control.token'), token, { mode: 0o600 })

	// 1. LOW-2: inspectTlsSocketPqc on real SecP384r1MLKEM1024 client socket & server socket
	let serverInspectedNonStrict = null
	let serverInspectedStrict = null
	let resolveServerInspected = null
	const serverInspectedReady = new Promise((resolve) => {
		resolveServerInspected = resolve
	})
	const server = tls.createServer(
		buildMtlsServerOptions({ tlsDir, role: 'ui', policy: { pqcRequired: true } }),
		(sock) => {
			serverInspectedNonStrict = inspectTlsSocketPqc(sock, { pqcRequired: false })
			serverInspectedStrict = inspectTlsSocketPqc(sock, {
				pqcRequired: true,
				configuredGroups: PQC_STRICT_GROUPS
			})
			resolveServerInspected?.()
			sock.end()
		}
	)
	server.on('tlsClientError', () => {})
	await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
	const srvPort = server.address().port

	try {
		const cliMat = loadTlsMaterial({ tlsDir, role: 'cli' })
		const { genericInfo, soleGroupInfo } = await new Promise((resolve, reject) => {
			const sock = tls.connect({
				host: '127.0.0.1',
				port: srvPort,
				ca: cliMat.ca,
				cert: cliMat.cert,
				key: cliMat.key,
				servername: 'localhost',
				minVersion: 'TLSv1.3',
				maxVersion: 'TLSv1.3',
				ciphers: PQC_TLS13_CIPHERS,
				ecdhCurve: 'SecP384r1MLKEM1024'
			})
			sock.once('secureConnect', () => {
				const generic = inspectTlsSocketPqc(sock)
				const sole = inspectTlsSocketPqc(sock, { configuredGroups: 'SecP384r1MLKEM1024' })
				sock.end()
				resolve({ genericInfo: generic, soleGroupInfo: sole })
			})
			sock.once('error', reject)
		})
		await serverInspectedReady

		// Never fabricates X25519MLKEM768 for SecP384r1MLKEM1024!
		assert.equal(genericInfo.protocol, 'TLSv1.3')
		assert.equal(genericInfo.pqc, true)
		assert.equal(genericInfo.keyExchange, 'pqc-kem-hybrid')
		assert.notEqual(genericInfo.keyExchange, 'X25519MLKEM768')

		// Sole configured PQC group is reported accurately
		assert.equal(soleGroupInfo.pqc, true)
		assert.equal(soleGroupInfo.keyExchange, 'SecP384r1MLKEM1024')

		// Server sockets return keyExchange: null and policy-based pqc + serverPolicyGroups
		assert.equal(serverInspectedNonStrict.protocol, 'TLSv1.3')
		assert.equal(serverInspectedNonStrict.keyExchange, null)
		assert.equal(serverInspectedNonStrict.pqc, null)
		assert.equal(serverInspectedNonStrict.serverPolicyGroups, PQC_PREFERRED_GROUPS)

		assert.equal(serverInspectedStrict.protocol, 'TLSv1.3')
		assert.equal(serverInspectedStrict.keyExchange, null)
		assert.equal(serverInspectedStrict.pqc, true)
		assert.equal(serverInspectedStrict.serverPolicyGroups, PQC_STRICT_GROUPS)

		// Mock server socket with isServer: true also returns honest server policy result
		const mockServerRes = inspectTlsSocketPqc(
			{
				isServer: true,
				getProtocol: () => 'TLSv1.3',
				getCipher: () => ({ standardName: 'TLS_AES_256_GCM_SHA384' }),
				getEphemeralKeyInfo: () => ({})
			},
			{ pqcRequired: false, configuredGroups: PQC_PREFERRED_GROUPS }
		)
		assert.equal(mockServerRes.keyExchange, null)
		assert.equal(mockServerRes.pqc, null)
		assert.equal(mockServerRes.serverPolicyGroups, PQC_PREFERRED_GROUPS)

		// Mock client socket without `authorized` defined must NOT set pqc: true from `{}`
		const unauthedMockRes = inspectTlsSocketPqc({
			getProtocol: () => 'TLSv1.3',
			getCipher: () => ({ standardName: 'TLS_AES_256_GCM_SHA384' }),
			getEphemeralKeyInfo: () => ({})
		})
		assert.equal(unauthedMockRes.pqc, false)
		assert.equal(unauthedMockRes.keyExchange, null)
	} finally {
		await new Promise((resolve) => server.close(resolve))
	}

	// 2. MEDIUM-2: busTcpServer enforces pqc_required from mtls.json via policy: mtlsPolicy (even with LATTICE_PQC_REQUIRED unset)
	const freePort = await getFreePort()
	fs.writeFileSync(
		path.join(runtimeDir, 'mtls.json'),
		JSON.stringify({
			control_tls_port: 41020,
			pty_tls_port: 41021,
			required: false,
			pqc_required: true,
			tls_dir: tlsDir
		}),
		{ mode: 0o600 }
	)
	const netSettingsPath = path.join(tmpDir, 'network.json')
	fs.writeFileSync(
		netSettingsPath,
		JSON.stringify({ mtls_enabled: true, mtls_tls_dir: tlsDir }),
		{ mode: 0o600 }
	)
	const savedEnv = {
		LATTICE_BUS_TCP: process.env.LATTICE_BUS_TCP,
		LATTICE_BUS_SOCKET: process.env.LATTICE_BUS_SOCKET,
		LATTICE_MTLS: process.env.LATTICE_MTLS,
		LATTICE_PQC_REQUIRED: process.env.LATTICE_PQC_REQUIRED,
		LATTICE_TLS_DIR: process.env.LATTICE_TLS_DIR,
		LATTICE_DATA_DIR: process.env.LATTICE_DATA_DIR,
		LATTICE_NETWORK_SETTINGS: process.env.LATTICE_NETWORK_SETTINGS
	}
	process.env.LATTICE_BUS_TCP = `127.0.0.1:${freePort}`
	process.env.LATTICE_BUS_SOCKET = path.join(runtimeDir, 'bus.sock')
	delete process.env.LATTICE_MTLS
	delete process.env.LATTICE_PQC_REQUIRED
	process.env.LATTICE_TLS_DIR = tlsDir
	process.env.LATTICE_DATA_DIR = tmpDir
	process.env.LATTICE_NETWORK_SETTINGS = netSettingsPath

	const fakeRpc = {
		call: async (method) => (method === 'session.get' ? { schema_version: 1, workspaces: [] } : { ok: true }),
		close() {}
	}
	const bus = createControlBus({ runtimeDir, rpcClient: fakeRpc })
	bus.startBusSocket()

	try {
		await new Promise((r) => setTimeout(r, 80))
		const cliMat = loadTlsMaterial({ tlsDir, role: 'cli' })

		// Classical-only X25519 client MUST be rejected by busTcpServer when network.json has pqc_required: true
		await assert.rejects(
			() =>
				new Promise((resolve, reject) => {
					const sock = tls.connect({
						host: '127.0.0.1',
						port: freePort,
						ca: cliMat.ca,
						cert: cliMat.cert,
						key: cliMat.key,
						servername: 'localhost',
						minVersion: 'TLSv1.3',
						maxVersion: 'TLSv1.3',
						ciphers: PQC_TLS13_CIPHERS,
						ecdhCurve: 'X25519'
					})
					sock.once('secureConnect', () => {
						sock.destroy()
						resolve()
					})
					sock.once('error', reject)
				})
		)

		// PQC client succeeds and authenticates cleanly
		const tlsOpts = buildMtlsTlsOptions({
			tlsDir,
			role: 'cli',
			serverName: 'localhost',
			pqcRequired: true
		})
		const authResp = await new Promise((resolve, reject) => {
			const sock = tls.connect({ host: '127.0.0.1', port: freePort, ...tlsOpts })
			let buf = ''
			sock.once('secureConnect', () => {
				sock.write(
					`${JSON.stringify({
						jsonrpc: '2.0',
						id: 1,
						method: 'auth.hello',
						params: { control_token: token }
					})}\n`
				)
			})
			sock.on('data', (chunk) => {
				buf += chunk.toString('utf8')
				if (buf.includes('\n')) {
					const parsed = JSON.parse(buf.split('\n')[0])
					sock.destroy()
					resolve(parsed)
				}
			})
			sock.once('error', reject)
		})
		assert.equal(authResp.result?.authenticated, true)
	} finally {
		bus.shutdown()
		for (const [k, v] of Object.entries(savedEnv)) {
			if (v === undefined) delete process.env[k]
			else process.env[k] = v
		}
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})
