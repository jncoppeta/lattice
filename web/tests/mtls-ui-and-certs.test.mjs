import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import https from 'node:https'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import tls from 'node:tls'

import {
	buildMtlsServerOptions,
	loadPeerTlsMaterial,
	normalizeSha256Fingerprint,
	removePeerCertBundle,
	resolveMtlsPolicy,
	storePeerCertBundle,
	testMtlsHandshake,
	validatePeerCertBundle
} from '../tls-config.mjs'

function runOpenSsl(args, cwd) {
	execFileSync('openssl', args, { cwd, stdio: ['ignore', 'pipe', 'pipe'] })
}

function getFreePort() {
	return new Promise((resolve, reject) => {
		const srv = net.createServer()
		srv.once('error', reject)
		srv.once('listening', () => {
			const addr = srv.address()
			const p = typeof addr === 'object' && addr ? addr.port : 0
			srv.close(() => resolve(p))
		})
		srv.listen(0, '127.0.0.1')
	})
}

function generateTestBundleSet(baseDir) {
	const dir = path.join(baseDir, 'pki')
	const otherDir = path.join(baseDir, 'other-pki')
	fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(otherDir, { recursive: true, mode: 0o700 })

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

	// Primary CA
	runOpenSsl(['ecparam', '-name', 'prime256v1', '-genkey', '-noout', '-out', path.join(dir, 'ca.key')], baseDir)
	runOpenSsl(
		['req', '-x509', '-new', '-nodes', '-key', path.join(dir, 'ca.key'), '-sha256', '-days', '7', '-subj', '/CN=lattice-ui-test-ca', '-out', path.join(dir, 'ca.crt')],
		baseDir
	)

	// Leaf 1 (server/ui) & Leaf 2 (client/peer)
	for (const role of ['ui', 'client']) {
		const keyPath = path.join(dir, `${role}.key`)
		const csrPath = path.join(baseDir, `${role}.csr`)
		const crtPath = path.join(dir, `${role}.crt`)
		runOpenSsl(['ecparam', '-name', 'prime256v1', '-genkey', '-noout', '-out', keyPath], baseDir)
		fs.chmodSync(keyPath, 0o600)
		runOpenSsl(['req', '-new', '-key', keyPath, '-subj', `/CN=localhost`, '-out', csrPath], baseDir)
		runOpenSsl(
			['x509', '-req', '-in', csrPath, '-CA', path.join(dir, 'ca.crt'), '-CAkey', path.join(dir, 'ca.key'), '-CAcreateserial', '-out', crtPath, '-days', '7', '-sha256', '-extfile', extFile],
			baseDir
		)
	}

	// Expired leaf cert (signed by Primary CA, using OpenSSL ca or backdated cert)
	// Generate a backdated self-signed + CA-signed expired cert using openssl ca index
	const caDbDir = path.join(baseDir, 'cadb')
	fs.mkdirSync(caDbDir, { recursive: true, mode: 0o700 })
	fs.writeFileSync(path.join(caDbDir, 'index.txt'), '')
	fs.writeFileSync(path.join(caDbDir, 'serial'), '1000\n')
	const caConf = path.join(caDbDir, 'ca.cnf')
	fs.writeFileSync(
		caConf,
		[
			'[ca]',
			'default_ca = CA_default',
			'[CA_default]',
			`dir = ${caDbDir}`,
			'database = $dir/index.txt',
			'new_certs_dir = $dir',
			`certificate = ${path.join(dir, 'ca.crt')}`,
			'serial = $dir/serial',
			`private_key = ${path.join(dir, 'ca.key')}`,
			'default_md = sha256',
			'policy = policy_any',
			'x509_extensions = leaf_ext',
			'[policy_any]',
			'commonName = supplied',
			'[leaf_ext]',
			'basicConstraints = CA:FALSE',
			'subjectAltName = DNS:localhost,IP:127.0.0.1'
		].join('\n') + '\n'
	)
	const expKey = path.join(dir, 'expired.key')
	const expCsr = path.join(baseDir, 'expired.csr')
	const expCrt = path.join(dir, 'expired.crt')
	runOpenSsl(['ecparam', '-name', 'prime256v1', '-genkey', '-noout', '-out', expKey], baseDir)
	runOpenSsl(['req', '-new', '-key', expKey, '-subj', '/CN=expired.local', '-out', expCsr], baseDir)
	runOpenSsl(
		['ca', '-batch', '-config', caConf, '-startdate', '20200101000000Z', '-enddate', '20200102000000Z', '-in', expCsr, '-out', expCrt],
		baseDir
	)

	// Other untrusted CA + leaf
	runOpenSsl(['ecparam', '-name', 'prime256v1', '-genkey', '-noout', '-out', path.join(otherDir, 'ca.key')], baseDir)
	runOpenSsl(
		['req', '-x509', '-new', '-nodes', '-key', path.join(otherDir, 'ca.key'), '-sha256', '-days', '7', '-subj', '/CN=other-ca', '-out', path.join(otherDir, 'ca.crt')],
		baseDir
	)
	runOpenSsl(['ecparam', '-name', 'prime256v1', '-genkey', '-noout', '-out', path.join(otherDir, 'client.key')], baseDir)
	runOpenSsl(['req', '-new', '-key', path.join(otherDir, 'client.key'), '-subj', '/CN=localhost', '-out', path.join(baseDir, 'other.csr')], baseDir)
	runOpenSsl(
		['x509', '-req', '-in', path.join(baseDir, 'other.csr'), '-CA', path.join(otherDir, 'ca.crt'), '-CAkey', path.join(otherDir, 'ca.key'), '-CAcreateserial', '-out', path.join(otherDir, 'client.crt'), '-days', '7', '-sha256', '-extfile', extFile],
		baseDir
	)

	return {
		dir,
		ca_pem: fs.readFileSync(path.join(dir, 'ca.crt'), 'utf8'),
		ui_cert_pem: fs.readFileSync(path.join(dir, 'ui.crt'), 'utf8'),
		ui_key_pem: fs.readFileSync(path.join(dir, 'ui.key'), 'utf8'),
		client_cert_pem: fs.readFileSync(path.join(dir, 'client.crt'), 'utf8'),
		client_key_pem: fs.readFileSync(path.join(dir, 'client.key'), 'utf8'),
		expired_cert_pem: fs.readFileSync(expCrt, 'utf8'),
		expired_key_pem: fs.readFileSync(expKey, 'utf8'),
		other_ca_pem: fs.readFileSync(path.join(otherDir, 'ca.crt'), 'utf8'),
		other_cert_pem: fs.readFileSync(path.join(otherDir, 'client.crt'), 'utf8'),
		other_key_pem: fs.readFileSync(path.join(otherDir, 'client.key'), 'utf8')
	}
}

function httpJsonRequest(urlStr, { method = 'GET', headers = {}, body = null } = {}) {
	return new Promise((resolve, reject) => {
		const u = new URL(urlStr)
		const payload = body !== null && body !== undefined ? JSON.stringify(body) : null
		const req = http.request(
			{
				hostname: u.hostname,
				port: u.port,
				path: u.pathname + u.search,
				method,
				headers: {
					...(payload ? { 'content-type': 'application/json', 'content-length': Buffer.byteLength(payload) } : {}),
					...headers
				}
			},
			(res) => {
				const chunks = []
				res.on('data', (c) => chunks.push(c))
				res.on('end', () => {
					const text = Buffer.concat(chunks).toString('utf8')
					let parsed = null
					try {
						parsed = JSON.parse(text)
					} catch {
						parsed = text
					}
					resolve({ status: res.statusCode, headers: res.headers, body: parsed })
				})
			}
		)
		req.on('error', reject)
		if (payload) req.write(payload)
		req.end()
	})
}

async function waitForHttpReady(urlStr, timeoutMs = 8000) {
	const deadline = Date.now() + timeoutMs
	while (Date.now() < deadline) {
		try {
			const res = await httpJsonRequest(urlStr)
			if (res.status >= 200 && res.status < 500) return
		} catch {
			/* retry */
		}
		await new Promise((r) => setTimeout(r, 100))
	}
	throw new Error(`Timed out waiting for ${urlStr}`)
}

test('validatePeerCertBundle validates matching CA/cert/key and rejects mismatched key, wrong CA, expired cert, null bytes, and >128 KiB', () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-cert-val-'))
	try {
		const pki = generateTestBundleSet(tmp)

		// Valid bundle
		const meta = validatePeerCertBundle({
			ca_pem: pki.ca_pem,
			cert_pem: pki.client_cert_pem,
			key_pem: pki.client_key_pem
		})
		assert.match(meta.ca_fingerprint, /^[0-9a-f]{64}$/)
		assert.match(meta.cert_fingerprint, /^[0-9a-f]{64}$/)
		assert.equal(meta.cert_subject, 'localhost')
		assert.equal(meta.ca_subject, 'lattice-ui-test-ca')
		assert.ok(Date.parse(meta.cert_not_after) > Date.now())
		assert.equal('key_pem' in meta, false)

		// Missing PEM
		assert.throws(() => validatePeerCertBundle({ ca_pem: pki.ca_pem, cert_pem: pki.client_cert_pem }), /missing client private key/i)

		// Null bytes
		assert.throws(
			() => validatePeerCertBundle({ ca_pem: `${pki.ca_pem}\0`, cert_pem: pki.client_cert_pem, key_pem: pki.client_key_pem }),
			/null bytes/i
		)

		// Oversized PEM (> 128 KiB)
		assert.throws(
			() => validatePeerCertBundle({ ca_pem: 'A'.repeat(129 * 1024), cert_pem: pki.client_cert_pem, key_pem: pki.client_key_pem }),
			/128 KiB/i
		)

		// Mismatched private key (ui key with client cert)
		assert.throws(
			() => validatePeerCertBundle({ ca_pem: pki.ca_pem, cert_pem: pki.client_cert_pem, key_pem: pki.ui_key_pem }),
			/does not match/i
		)

		// Cert not signed by CA
		assert.throws(
			() => validatePeerCertBundle({ ca_pem: pki.other_ca_pem, cert_pem: pki.client_cert_pem, key_pem: pki.client_key_pem }),
			/not signed by/i
		)

		// Expired cert
		assert.throws(
			() => validatePeerCertBundle({ ca_pem: pki.ca_pem, cert_pem: pki.expired_cert_pem, key_pem: pki.expired_key_pem }),
			/expired/i
		)
	} finally {
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('storePeerCertBundle, loadPeerTlsMaterial, and removePeerCertBundle enforce 0o600 permissions, symlink rejection, and fallback', () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-cert-store-'))
	try {
		const pki = generateTestBundleSet(tmp)
		const tlsDir = path.join(tmp, 'tls-store')

		// Reject invalid machine IDs (traversal)
		assert.throws(
			() => storePeerCertBundle(tlsDir, '../escape', { ca_pem: pki.ca_pem, cert_pem: pki.client_cert_pem, key_pem: pki.client_key_pem }),
			/invalid machineId/i
		)

		// Store local bundle
		const localMeta = storePeerCertBundle(tlsDir, 'local', {
			ca_pem: pki.ca_pem,
			cert_pem: pki.ui_cert_pem,
			key_pem: pki.ui_key_pem
		})
		assert.equal(localMeta.cert_subject, 'localhost')
		assert.equal(fs.statSync(path.join(tlsDir, 'ui.key')).mode & 0o777, 0o600)
		assert.equal(fs.statSync(path.join(tlsDir, 'ca.crt')).mode & 0o777, 0o644)
		assert.equal(fs.statSync(path.join(tlsDir, 'ui.crt')).mode & 0o777, 0o644)

		// Fallback loadPeerTlsMaterial when peer has no custom certs yet
		const fallbackMat = loadPeerTlsMaterial({ tlsDir, machineId: 'tc1', fallbackRole: 'ui' })
		assert.equal(fallbackMat.usingCustomCerts, false)
		assert.equal(fallbackMat.role, 'ui')

		// Store peer bundle
		const peerMeta = storePeerCertBundle(tlsDir, 'tc1', {
			ca_pem: pki.ca_pem,
			cert_pem: pki.client_cert_pem,
			key_pem: pki.client_key_pem
		})
		assert.equal(peerMeta.cert_subject, 'localhost')
		const peerDir = path.join(tlsDir, 'peers', 'tc1')
		assert.equal(fs.statSync(peerDir).mode & 0o777, 0o700)
		assert.equal(fs.statSync(path.join(peerDir, 'client.key')).mode & 0o777, 0o600)

		// Load custom peer certs
		const peerMat = loadPeerTlsMaterial({ tlsDir, machineId: 'tc1', fallbackRole: 'ui' })
		assert.equal(peerMat.usingCustomCerts, true)
		assert.equal(peerMat.role, 'client')
		assert.equal(peerMat.certFingerprintSha256, peerMeta.cert_fingerprint)

		// Symlink rejection on target key file
		const symlinkPeerDir = path.join(tlsDir, 'peers', 'tc-sym')
		fs.mkdirSync(symlinkPeerDir, { recursive: true, mode: 0o700 })
		fs.symlinkSync('/etc/passwd', path.join(symlinkPeerDir, 'client.key'))
		assert.throws(
			() => storePeerCertBundle(tlsDir, 'tc-sym', { ca_pem: pki.ca_pem, cert_pem: pki.client_cert_pem, key_pem: pki.client_key_pem }),
			/symlink/i
		)
		assert.throws(() => loadPeerTlsMaterial({ tlsDir, machineId: 'tc-sym' }), /symlink/i)

		// removePeerCertBundle never deletes local, safely removes peer
		assert.deepEqual(removePeerCertBundle(tlsDir, 'local'), { removed: false })
		assert.ok(fs.existsSync(path.join(tlsDir, 'ui.key')))
		assert.deepEqual(removePeerCertBundle(tlsDir, 'tc1'), { removed: true })
		assert.equal(fs.existsSync(peerDir), false)
	} finally {
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('testMtlsHandshake verifies TLS 1.3 + PQC + /api/bridge, tolerates raw TLS ports, and reports handshake/pin/connect errors', async () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mtls-test-'))
	let httpsSrv = null
	let rawTlsSrv = null
	try {
		const pki = generateTestBundleSet(tmp)
		const serverMat = {
			ca: Buffer.from(pki.ca_pem),
			cert: Buffer.from(pki.ui_cert_pem),
			key: Buffer.from(pki.ui_key_pem)
		}
		const clientMat = {
			ca: Buffer.from(pki.ca_pem),
			cert: Buffer.from(pki.client_cert_pem),
			key: Buffer.from(pki.client_key_pem),
			usingCustomCerts: true
		}
		const wrongClientMat = {
			ca: Buffer.from(pki.other_ca_pem),
			cert: Buffer.from(pki.other_cert_pem),
			key: Buffer.from(pki.other_key_pem),
			usingCustomCerts: true
		}

		// 1. Live TLS 1.3 mTLS HTTPS bridge server
		httpsSrv = https.createServer(buildMtlsServerOptions({ material: serverMat }), (req, res) => {
			if (req.url === '/api/bridge') {
				res.writeHead(200, { 'content-type': 'application/json' })
				res.end(JSON.stringify({ ok: true, daemon_ok: true }))
				return
			}
			res.writeHead(404)
			res.end()
		})
		await new Promise((resolve) => httpsSrv.listen(0, '127.0.0.1', resolve))
		const httpsPort = httpsSrv.address().port

		const okRes = await testMtlsHandshake({
			host: '127.0.0.1',
			port: httpsPort,
			serverName: 'localhost',
			material: clientMat,
			probeBridge: true
		})
		assert.equal(okRes.ok, true)
		assert.equal(okRes.certs_valid, true)
		assert.equal(okRes.handshake_ok, true)
		assert.equal(okRes.bridge_ok, true)
		assert.equal(okRes.protocol, 'TLSv1.3')
		assert.equal(okRes.pqc, true)
		assert.equal(okRes.peer_subject, 'localhost')
		assert.match(okRes.peer_fingerprint, /^[0-9a-f]{64}$/)
		assert.equal(okRes.using_custom_certs, true)

		// Fingerprint pin mismatch fails at handshake
		const badPinRes = await testMtlsHandshake({
			host: '127.0.0.1',
			port: httpsPort,
			serverName: 'localhost',
			fingerprint: '0'.repeat(64),
			material: clientMat
		})
		assert.equal(badPinRes.ok, false)
		assert.equal(badPinRes.stage, 'handshake')
		assert.equal(badPinRes.handshake_ok, false)
		assert.match(badPinRes.error, /fingerprint mismatch/i)

		// Untrusted client fails at handshake
		const untrustedRes = await testMtlsHandshake({
			host: '127.0.0.1',
			port: httpsPort,
			serverName: 'localhost',
			material: wrongClientMat
		})
		assert.equal(untrustedRes.ok, false)
		assert.equal(untrustedRes.stage, 'handshake')
		assert.equal(untrustedRes.handshake_ok, false)

		// 2. Raw non-HTTP TLS 1.3 mTLS socket (simulates daemon IPC port)
		rawTlsSrv = tls.createServer(buildMtlsServerOptions({ material: serverMat }), (sock) => {
			sock.once('data', () => {
				sock.write('RAW-DAEMON-IPC\n')
				sock.end()
			})
		})
		await new Promise((resolve) => rawTlsSrv.listen(0, '127.0.0.1', resolve))
		const rawPort = rawTlsSrv.address().port

		const rawRes = await testMtlsHandshake({
			host: '127.0.0.1',
			port: rawPort,
			serverName: 'localhost',
			material: clientMat,
			probeBridge: true
		})
		assert.equal(rawRes.ok, true)
		assert.equal(rawRes.handshake_ok, true)
		assert.equal(rawRes.bridge_ok, false)

		// 3. Refused port fails at connect stage
		const unusedPort = await getFreePort()
		const refusedRes = await testMtlsHandshake({
			host: '127.0.0.1',
			port: unusedPort,
			serverName: 'localhost',
			material: clientMat
		})
		assert.equal(refusedRes.ok, false)
		assert.equal(refusedRes.stage, 'connect')
		assert.equal(refusedRes.handshake_ok, false)
	} finally {
		httpsSrv?.close()
		rawTlsSrv?.close()
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('server.mjs HTTP API: live PATCH /api/machines/local mTLS toggle + cert upload, POST /api/machines/:id/test-mtls, remote peer 403 gate, and peer cert lifecycle', async () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-srv-mtls-ui-'))
	let child = null
	let mockControlSrv = null
	try {
		const pki = generateTestBundleSet(tmp)
		const stateDir = path.join(tmp, 'state')
		const dataDir = path.join(tmp, 'data')
		const runtimeDir = path.join(tmp, 'runtime')
		const tlsDir = path.join(tmp, 'tls')
		fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 })
		fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 })
		fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
		fs.mkdirSync(tlsDir, { recursive: true, mode: 0o700 })

		// Tiny mock daemon control.sock so ensureLocalDaemon() succeeds immediately (<5ms)
		mockControlSrv = net.createServer((sock) => {
			let buf = ''
			sock.on('data', (chunk) => {
				buf += chunk.toString('utf8')
				let idx
				while ((idx = buf.indexOf('\n')) !== -1) {
					const line = buf.slice(0, idx).trim()
					buf = buf.slice(idx + 1)
					if (!line) continue
					try {
						const msg = JSON.parse(line)
						sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { ok: true, workspaces: [] } })}\n`)
					} catch {
						/* ignore */
					}
				}
			})
		})
		await new Promise((resolve) => mockControlSrv.listen(path.join(runtimeDir, 'control.sock'), resolve))

		const webPort = await getFreePort()
		const mtlsPort = await getFreePort()
		const baseUrl = `http://127.0.0.1:${webPort}`

		child = spawn(process.execPath, [path.resolve(import.meta.dirname, '..', 'server.mjs')], {
			env: {
				...process.env,
				PORT: String(webPort),
				LATTICE_HOST: '127.0.0.1',
				LATTICE_HEADLESS: '0',
				LATTICE_MTLS: '0',
				LATTICE_MTLS_REQUIRED: '0',
				LATTICE_TLS_DIR: tlsDir,
				LATTICE_STATE_DIR: stateDir,
				LATTICE_DATA_DIR: dataDir,
				LATTICE_RUNTIME_DIR: runtimeDir,
				LATTICE_WEB_SOCKET: '0',
				LATTICE_MESH: '0',
				LATTICE_SKIP_HARNESS_SYNC: '1',
				LATTICE_SKIP_USAGE_POLLER: '1',
				LATTICE_SKIP_DAEMON_START: '1'
			},
			stdio: ['ignore', 'pipe', 'pipe']
		})

		await waitForHttpReady(`${baseUrl}/api/machines/local/status`, 8000)

		// 1. Initially mTLS is OFF on local host
		const initStatus = await httpJsonRequest(`${baseUrl}/api/machines/local/status`)
		assert.equal(initStatus.status, 200)
		assert.equal(initStatus.body.mtls, false)

		// 2. Test mTLS while OFF (providing valid inline certs) reports listener off cleanly (HTTP 200)
		const offTest = await httpJsonRequest(`${baseUrl}/api/machines/local/test-mtls`, {
			method: 'POST',
			body: {
				ca_pem: pki.ca_pem,
				cert_pem: pki.client_cert_pem,
				key_pem: pki.client_key_pem
			}
		})
		assert.equal(offTest.status, 200)
		assert.equal(offTest.body.ok, false)
		assert.equal(offTest.body.stage, 'connect')
		assert.equal(offTest.body.certs_valid, true)
		assert.match(offTest.body.error, /currently off/i)

		// 3. Remote mesh peer is blocked (403) from toggling local mTLS or running test-mtls
		const remotePatch = await httpJsonRequest(`${baseUrl}/api/machines/local`, {
			method: 'PATCH',
			headers: { 'x-lattice-mesh-peer': 'peer-evil' },
			body: { mtls: true }
		})
		assert.equal(remotePatch.status, 403)

		const remoteTest = await httpJsonRequest(`${baseUrl}/api/machines/local/test-mtls`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-evil' },
			body: {}
		})
		assert.equal(remoteTest.status, 403)

		// 4. Partial PEM upload rejected with 400
		const partialRes = await httpJsonRequest(`${baseUrl}/api/machines/test-mtls`, {
			method: 'POST',
			body: { ca_pem: pki.ca_pem }
		})
		assert.equal(partialRes.status, 400)

		// 5. SSRF metadata host rejected with 400
		const ssrfRes = await httpJsonRequest(`${baseUrl}/api/machines/test-mtls`, {
			method: 'POST',
			body: {
				host: '169.254.169.254',
				port: 443,
				ca_pem: pki.ca_pem,
				cert_pem: pki.client_cert_pem,
				key_pem: pki.client_key_pem
			}
		})
		assert.equal(ssrfRes.status, 400)

		// 6. Live-enable local mTLS + upload certs via PATCH /api/machines/local (no restart!)
		// Fail-shut default: enabling mTLS defaults mtls_required=true!
		const enableRes = await httpJsonRequest(`${baseUrl}/api/machines/local`, {
			method: 'PATCH',
			body: {
				mtls: true,
				mtls_port: mtlsPort,
				mtls_certs: {
					ca_pem: pki.ca_pem,
					cert_pem: pki.ui_cert_pem,
					key_pem: pki.ui_key_pem
				}
			}
		})
		assert.equal(enableRes.status, 200)
		assert.equal(enableRes.body.mtls, true)
		assert.equal(enableRes.body.mtls_required, true, 'enabling local mTLS defaults to fail-shut')
		assert.equal(enableRes.body.mtls_locked_by_host, false)
		assert.equal(enableRes.body.mtls_port, mtlsPort)
		assert.equal(enableRes.body.mtls_has_custom_certs, true)
		assert.match(enableRes.body.mtls_cert_fingerprint, /^[0-9a-f]{64}$/)
		assert.equal('key_pem' in enableRes.body, false)
		assert.equal(fs.statSync(path.join(tlsDir, 'ui.key')).mode & 0o777, 0o600)

		// 6b. Explicitly toggling mtls_required=false on local host is allowed when not locked by env
		const relaxLocal = await httpJsonRequest(`${baseUrl}/api/machines/local`, {
			method: 'PATCH',
			body: { mtls_required: false }
		})
		assert.equal(relaxLocal.status, 200)
		assert.equal(relaxLocal.body.mtls, true)
		assert.equal(relaxLocal.body.mtls_required, false)

		const strictLocal = await httpJsonRequest(`${baseUrl}/api/machines/local`, {
			method: 'PATCH',
			body: { mtls_required: true }
		})
		assert.equal(strictLocal.status, 200)
		assert.equal(strictLocal.body.mtls_required, true)

		// 7. Live Test mTLS connection against newly started local listener PASSES with TLS 1.3 + PQC!
		const liveTest = await httpJsonRequest(`${baseUrl}/api/machines/local/test-mtls`, {
			method: 'POST',
			body: {}
		})
		assert.equal(liveTest.status, 200)
		assert.equal(liveTest.body.ok, true)
		assert.equal(liveTest.body.certs_valid, true)
		assert.equal(liveTest.body.handshake_ok, true)
		assert.equal(liveTest.body.bridge_ok, true)
		assert.equal(liveTest.body.protocol, 'TLSv1.3')
		assert.equal(liveTest.body.pqc, true)

		// 8. Live Test mTLS with in-memory custom client cert also passes
		const customTest = await httpJsonRequest(`${baseUrl}/api/machines/local/test-mtls`, {
			method: 'POST',
			body: {
				ca_pem: pki.ca_pem,
				cert_pem: pki.client_cert_pem,
				key_pem: pki.client_key_pem
			}
		})
		assert.equal(customTest.status, 200)
		assert.equal(customTest.body.ok, true)
		assert.equal(customTest.body.using_custom_certs, true)

		// 9. Create remote machine with custom mTLS certs; verify key_pem is NEVER in tunnels.json or API response
		const addPeer = await httpJsonRequest(`${baseUrl}/api/machines`, {
			method: 'POST',
			body: {
				mode: 'ssh',
				label: 'gpu-mtls',
				ssh: 'user@127.0.0.1',
				remote_port: 3478,
				mtls: true,
				mtls_port: mtlsPort,
				mtls_server_name: 'localhost',
				mtls_certs: {
					ca_pem: pki.ca_pem,
					cert_pem: pki.client_cert_pem,
					key_pem: pki.client_key_pem
				}
			}
		})
		assert.equal(addPeer.status, 201, `addPeer failed: ${JSON.stringify(addPeer.body)}`)
		const peerId = addPeer.body.id
		assert.ok(peerId)
		assert.equal(addPeer.body.mtls, true)
		assert.equal(addPeer.body.mtls_required, true, 'new mTLS peer defaults to fail-shut (mtls_required=true)')
		assert.equal(addPeer.body.mtls_has_custom_certs, true)
		assert.equal('mtls_certs' in addPeer.body, false)
		assert.equal('key_pem' in addPeer.body, false)

		const tunnelsRaw = fs.readFileSync(path.join(stateDir, 'web', 'tunnels.json'), 'utf8')
		assert.equal(tunnelsRaw.includes('BEGIN PRIVATE KEY'), false)
		assert.equal(tunnelsRaw.includes('BEGIN EC PRIVATE KEY'), false)
		const peerKeyPath = path.join(tlsDir, 'peers', peerId, 'client.key')
		assert.equal(fs.statSync(peerKeyPath).mode & 0o777, 0o600)

		// Test peer mTLS explicitly targeting our live mTLS port with saved peer certs
		const peerTest = await httpJsonRequest(`${baseUrl}/api/machines/${peerId}/test-mtls`, {
			method: 'POST',
			body: { port: mtlsPort }
		})
		assert.equal(peerTest.status, 200)
		assert.equal(peerTest.body.ok, true)
		assert.equal(peerTest.body.using_custom_certs, true)

		// Clear peer certs via PATCH
		const clearPeer = await httpJsonRequest(`${baseUrl}/api/machines/${peerId}`, {
			method: 'PATCH',
			body: { mtls_clear_certs: true }
		})
		assert.equal(clearPeer.status, 200)
		assert.equal(Boolean(clearPeer.body.mtls_has_custom_certs), false)
		assert.equal(fs.existsSync(peerKeyPath), false)

		// Delete peer cleanly
		const delPeer = await httpJsonRequest(`${baseUrl}/api/machines/${peerId}`, { method: 'DELETE' })
		assert.equal(delPeer.status, 200)

		// 10. Live-disable local mTLS via PATCH /api/machines/local (no restart!)
		const disableRes = await httpJsonRequest(`${baseUrl}/api/machines/local`, {
			method: 'PATCH',
			body: { mtls: false }
		})
		assert.equal(disableRes.status, 200)
		assert.equal(disableRes.body.mtls, false)
		assert.equal(disableRes.body.mtls_required, false)

		const afterOffTest = await httpJsonRequest(`${baseUrl}/api/machines/local/test-mtls`, {
			method: 'POST',
			body: {}
		})
		assert.equal(afterOffTest.status, 200)
		assert.equal(afterOffTest.body.ok, false)
		assert.match(afterOffTest.body.error, /currently off/i)
	} finally {
		if (child && child.exitCode === null) {
			child.kill('SIGTERM')
			await new Promise((r) => child.once('exit', r))
		}
		mockControlSrv?.close()
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('resolveMtlsPolicy defaults required=true (fail-shut) whenever mTLS is ON unless explicitly opted out', () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mtls-policy-'))
	const prevMtls = process.env.LATTICE_MTLS
	const prevReq = process.env.LATTICE_MTLS_REQUIRED
	try {
		const pki = generateTestBundleSet(tmp)
		delete process.env.LATTICE_MTLS
		delete process.env.LATTICE_MTLS_REQUIRED

		// 1. Persisted mtls_enabled=true without mtls_required -> defaults required=true (fail-shut)
		const polDefault = resolveMtlsPolicy({
			networkSettings: { mtls_enabled: true, mtls_tls_dir: pki.dir }
		})
		assert.equal(polDefault.enabled, true)
		assert.equal(polDefault.required, true)
		assert.equal(polDefault.envLockedRequired, false)

		// 2. Persisted mtls_enabled=true + mtls_required=false -> explicit fallback opt-in
		const polOptOut = resolveMtlsPolicy({
			networkSettings: { mtls_enabled: true, mtls_required: false, mtls_tls_dir: pki.dir }
		})
		assert.equal(polOptOut.enabled, true)
		assert.equal(polOptOut.required, false)

		// 3. Env LATTICE_MTLS=1 without LATTICE_MTLS_REQUIRED -> defaults required=true (fail-shut)
		process.env.LATTICE_MTLS = '1'
		const polEnvDefault = resolveMtlsPolicy({
			networkSettings: { mtls_tls_dir: pki.dir }
		})
		assert.equal(polEnvDefault.enabled, true)
		assert.equal(polEnvDefault.required, true)

		// 4. Env LATTICE_MTLS=1 + LATTICE_MTLS_REQUIRED=0 -> explicit fallback opt-in
		process.env.LATTICE_MTLS_REQUIRED = '0'
		const polEnvOptOut = resolveMtlsPolicy({
			networkSettings: { mtls_tls_dir: pki.dir }
		})
		assert.equal(polEnvOptOut.enabled, true)
		assert.equal(polEnvOptOut.required, false)

		// 5. Env LATTICE_MTLS_REQUIRED=1 -> locked by host policy
		process.env.LATTICE_MTLS_REQUIRED = '1'
		const polEnvLocked = resolveMtlsPolicy({
			networkSettings: { mtls_tls_dir: pki.dir }
		})
		assert.equal(polEnvLocked.enabled, true)
		assert.equal(polEnvLocked.required, true)
		assert.equal(polEnvLocked.envLockedRequired, true)
	} finally {
		if (prevMtls === undefined) delete process.env.LATTICE_MTLS
		else process.env.LATTICE_MTLS = prevMtls
		if (prevReq === undefined) delete process.env.LATTICE_MTLS_REQUIRED
		else process.env.LATTICE_MTLS_REQUIRED = prevReq
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('Web UI components wire MtlsConnectionSection with fail-shut toggle, uploads, and System menu Test mTLS button', () => {
	const compDir = path.resolve(import.meta.dirname, '..', 'src', 'lib', 'components')
	const mtlsComp = fs.readFileSync(path.join(compDir, 'MtlsConnectionSection.svelte'), 'utf8')
	assert.match(mtlsComp, /data-mtls-toggle/)
	assert.match(mtlsComp, /data-mtls-require-toggle/)
	assert.match(mtlsComp, /data-mtls-fail-shut-note/)
	assert.match(mtlsComp, /\{#if enabled\}[\s\S]*data-mtls-panel/)
	assert.match(mtlsComp, /data-mtls-upload-ca/)
	assert.match(mtlsComp, /data-mtls-upload-cert/)
	assert.match(mtlsComp, /data-mtls-upload-key/)
	assert.match(mtlsComp, /data-mtls-test-btn/)
	assert.match(mtlsComp, /data-mtls-test-result/)

	const settingsSrc = fs.readFileSync(path.join(compDir, 'SettingsModal.svelte'), 'utf8')
	assert.match(settingsSrc, /data-settings-computer-test-mtls/)
	assert.match(settingsSrc, /data-settings-mtls-test-result/)

	for (const file of ['AddComputerModal.svelte', 'MachineModal.svelte', 'SettingsModal.svelte']) {
		const src = fs.readFileSync(path.join(compDir, file), 'utf8')
		assert.match(src, /MtlsConnectionSection/, `${file} must wire MtlsConnectionSection`)
	}
})
