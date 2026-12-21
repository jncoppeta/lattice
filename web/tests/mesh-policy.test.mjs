import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'

let cachedServerExports = null

async function loadServerExports() {
	if (cachedServerExports) return cachedServerExports
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mesh-policy-helpers-'))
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
		cachedServerExports = await import('../server.mjs')
	} finally {
		for (const [k, v] of Object.entries(saved)) {
			if (v === undefined) delete process.env[k]
			else process.env[k] = v
		}
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
	return cachedServerExports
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

function httpRequestJson(urlStr, { method = 'GET', headers = {}, body = null } = {}) {
	return new Promise((resolve, reject) => {
		const u = new URL(urlStr)
		const payload =
			body == null ? null : typeof body === 'string' || Buffer.isBuffer(body) ? body : JSON.stringify(body)
		const reqHeaders = { ...headers }
		if (payload != null) {
			if (!reqHeaders['content-type']) reqHeaders['content-type'] = 'application/json'
			reqHeaders['content-length'] = String(Buffer.byteLength(payload))
		}
		const req = http.request(
			{
				hostname: u.hostname,
				port: Number(u.port),
				path: u.pathname + u.search,
				method,
				headers: reqHeaders
			},
			(res) => {
				const chunks = []
				res.on('data', (c) => chunks.push(c))
				res.on('end', () => {
					const raw = Buffer.concat(chunks).toString('utf8')
					let json = null
					try {
						json = JSON.parse(raw)
					} catch {
						json = null
					}
					resolve({ status: res.statusCode || 0, headers: res.headers, raw, json })
				})
			}
		)
		req.on('error', reject)
		if (payload != null) req.end(payload)
		else req.end()
	})
}

function rawWsUpgradeRequest(port, pathname, headers = {}) {
	return new Promise((resolve, reject) => {
		const sock = net.connect({ host: '127.0.0.1', port })
		let buf = ''
		sock.once('connect', () => {
			const lines = [
				`GET ${pathname} HTTP/1.1`,
				`Host: 127.0.0.1:${port}`,
				'Upgrade: websocket',
				'Connection: Upgrade',
				'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==',
				'Sec-WebSocket-Version: 13'
			]
			for (const [k, v] of Object.entries(headers)) {
				lines.push(`${k}: ${v}`)
			}
			sock.write(`${lines.join('\r\n')}\r\n\r\n`)
		})
		sock.on('data', (chunk) => {
			buf += chunk.toString('utf8')
			if (buf.includes('\r\n\r\n')) {
				const statusMatch = buf.match(/^HTTP\/1\.[01]\s+(\d+)/)
				const status = statusMatch ? Number(statusMatch[1]) : 0
				const bodyPart = buf.slice(buf.indexOf('\r\n\r\n') + 4)
				sock.destroy()
				resolve({ status, raw: buf, body: bodyPart })
			}
		})
		sock.once('end', () => {
			const statusMatch = buf.match(/^HTTP\/1\.[01]\s+(\d+)/)
			const status = statusMatch ? Number(statusMatch[1]) : 0
			const bodyPart = buf.includes('\r\n\r\n') ? buf.slice(buf.indexOf('\r\n\r\n') + 4) : ''
			resolve({ status, raw: buf, body: bodyPart })
		})
		sock.once('error', reject)
	})
}

test('requiredMeshPolicyForRequest maps all 16 categories accurately across HTTP, WS, and RPCs while exempting status probes', async () => {
	const {
		MESH_RBAC_POLICY_KEYS,
		ALWAYS_ENFORCED_TRANSFER_POLICIES,
		defaultMeshRbacPolicy,
		normalizeMeshRbacPolicy,
		requiredMeshPolicyForRequest
	} = await loadServerExports()

	assert.equal(MESH_RBAC_POLICY_KEYS.length, 17)
	assert.deepEqual([...ALWAYS_ENFORCED_TRANSFER_POLICIES].sort(), ['files_download', 'files_upload'])

	const defaults = defaultMeshRbacPolicy()
	assert.equal(Object.keys(defaults).length, 17)
	for (const k of MESH_RBAC_POLICY_KEYS) {
		assert.equal(
			defaults[k],
			k !== 'policy_remote_update',
			`default policy for ${k} must be ${k !== 'policy_remote_update'}`
		)
	}
	// Older 12-key remote peer payload defaults missing policy_read/files_upload/files_download to true and policy_remote_update to false
	const legacyNormalized = normalizeMeshRbacPolicy({
		files_read: false,
		files_write: false
	})
	assert.equal(legacyNormalized.policy_read, true)
	assert.equal(legacyNormalized.policy_remote_update, false)
	assert.equal(legacyNormalized.files_read, false)
	assert.equal(legacyNormalized.files_write, false)
	assert.equal(legacyNormalized.files_upload, true)
	assert.equal(legacyNormalized.files_download, true)

	const cases = [
		// 0a. policy_read
		['GET', '/api/policy', null, 'policy_read'],
		['HEAD', '/api/policy', null, 'policy_read'],
		['GET', '/api/machines/tc1/api/policy', null, 'policy_read'],
		['POST', '/api/rpc', 'policy.get', 'policy_read'],

		// 0b. policy_remote_update
		['POST', '/api/policy/set', null, 'policy_remote_update'],
		['POST', '/api/policy', null, 'policy_remote_update'],
		['POST', '/api/rpc', 'policy.set', 'policy_remote_update'],
		['POST', '/api/rpc', 'policy.reset', 'policy_remote_update'],

		// 1. panes_view
		['GET', '/ws/raw', null, 'panes_view'],
		['UPGRADE', '/ws/raw', null, 'panes_view'],
		['GET', '/ws', null, 'panes_view'],
		['GET', '/api/pane/capture', null, 'panes_view'],
		['GET', '/api/pane/screen', null, 'panes_view'],
		['GET', '/api/pane/snapshot', null, 'panes_view'],
		['GET', '/api/session', null, 'panes_view'],
		['GET', '/api/panes', null, 'panes_view'],
		['POST', '/api/rpc', 'session.get', 'panes_view'],
		['POST', '/api/rpc', 'session.pane.read', 'panes_view'],

		// 2. panes_spawn
		['POST', '/api/session/workspace/new', null, 'panes_spawn'],
		['POST', '/api/session/workspace/create', null, 'panes_spawn'],
		['POST', '/api/session/tab/split', null, 'panes_spawn'],
		['POST', '/api/session/pane/close', null, 'panes_spawn'],
		['POST', '/api/session/pane/delete', null, 'panes_spawn'],
		['POST', '/api/session/pane/rename', null, 'panes_spawn'],
		['POST', '/api/rpc', 'session.workspace.create', 'panes_spawn'],
		['POST', '/api/rpc', 'session.tab.new', 'panes_spawn'],
		['POST', '/api/rpc', 'session.pane.split', 'panes_spawn'],
		['POST', '/api/rpc', 'session.pane.close', 'panes_spawn'],
		['POST', '/api/rpc', 'session.pane.rename', 'panes_spawn'],

		// 3. panes_input
		['POST', '/api/pane/input', null, 'panes_input'],
		['POST', '/api/pane/paste', null, 'panes_input'],
		['POST', '/api/pane/message', null, 'panes_input'],
		['POST', '/api/pane/tell', null, 'panes_input'],
		['POST', '/api/pane/send', null, 'panes_input'],
		['POST', '/api/pane/keys', null, 'panes_input'],
		['POST', '/api/pane/launch', null, 'panes_input'],
		['POST', '/api/rpc', 'session.pane.input', 'panes_input'],
		['POST', '/api/rpc', 'session.pane.paste', 'panes_input'],
		['POST', '/api/rpc', 'session.pane.message', 'panes_input'],
		['POST', '/api/rpc', 'session.pane.tell', 'panes_input'],
		['POST', '/api/rpc', 'session.pane.launch', 'panes_input'],

		// 4. files_read (Explorer browse/metadata only)
		['GET', '/api/fs/list', null, 'files_read'],
		['GET', '/api/fs/cwd', null, 'files_read'],
		['GET', '/api/fs/tree', null, 'files_read'],
		['GET', '/api/fs/stat', null, 'files_read'],
		['GET', '/api/fs/search', null, 'files_read'],
		['POST', '/api/rpc', 'artifact.list', 'files_read'],
		['POST', '/api/rpc', 'file.list', 'files_read'],
		['POST', '/api/rpc', 'files.cwd', 'files_read'],

		// 5. files_write (Explorer modify/delete only)
		['PUT', '/api/fs/write', null, 'files_write'],
		['POST', '/api/fs/mkdir', null, 'files_write'],
		['POST', '/api/fs/rename', null, 'files_write'],
		['POST', '/api/fs/move', null, 'files_write'],
		['DELETE', '/api/fs/delete', null, 'files_write'],
		['DELETE', '/api/fs/rm', null, 'files_write'],
		['POST', '/api/rpc', 'file.write', 'files_write'],
		['POST', '/api/rpc', 'file.mkdir', 'files_write'],
		['POST', '/api/rpc', 'files.delete', 'files_write'],

		// 6. files_upload (Upload / send into machine)
		['POST', '/api/fs/upload', null, 'files_upload'],
		['POST', '/api/fs/upload/raw', null, 'files_upload'],
		['POST', '/api/fs/upload/start', null, 'files_upload'],
		['PUT', '/api/fs/upload/0123456789abcdef01234567', null, 'files_upload'],
		['POST', '/api/fs/upload/0123456789abcdef01234567/finish', null, 'files_upload'],
		['POST', '/api/fs/attachments', null, 'files_upload'],
		['POST', '/api/attachments', null, 'files_upload'],
		['POST', '/api/attachments/raw', null, 'files_upload'],
		['POST', '/api/attachments/upload/start', null, 'files_upload'],
		['PUT', '/api/attachments/upload/0123456789abcdef01234567', null, 'files_upload'],
		['POST', '/api/attachments/upload/0123456789abcdef01234567/finish', null, 'files_upload'],
		['POST', '/api/rpc', 'file.upload', 'files_upload'],
		['POST', '/api/rpc', 'files.upload', 'files_upload'],
		['POST', '/api/rpc', 'artifact.write', 'files_upload'],
		['POST', '/api/rpc', 'artifact.upload', 'files_upload'],

		// 7. files_download (Download / pull out of machine)
		['GET', '/api/fs/download', null, 'files_download'],
		['HEAD', '/api/fs/download', null, 'files_download'],
		['POST', '/api/fs/download-ticket', null, 'files_download'],
		['GET', '/api/fs/download-zip', null, 'files_download'],
		['HEAD', '/api/fs/download-zip', null, 'files_download'],
		['POST', '/api/fs/download-zip', null, 'files_download'],
		['GET', '/api/fs/read', null, 'files_download'],
		['GET', '/api/attachments/abcdef012345', null, 'files_download'],
		['HEAD', '/api/attachments/abcdef012345', null, 'files_download'],
		['POST', '/api/rpc', 'artifact.read', 'files_download'],
		['POST', '/api/rpc', 'artifact.get', 'files_download'],
		['POST', '/api/rpc', 'artifact.download', 'files_download'],
		['POST', '/api/rpc', 'file.read', 'files_download'],
		['POST', '/api/rpc', 'files.download', 'files_download'],
		['POST', '/api/rpc', 'files.get', 'files_download'],

		// Chunked upload abort cleanup stays exempt (`null`)
		['DELETE', '/api/fs/upload/0123456789abcdef01234567', null, null],
		['DELETE', '/api/attachments/upload/0123456789abcdef01234567', null, null],

		// 8. dags_templates
		['GET', '/api/dag', null, 'dags_templates'],
		['GET', '/api/dags', null, 'dags_templates'],
		['GET', '/api/dag-library', null, 'dags_templates'],
		['GET', '/api/dag-templates', null, 'dags_templates'],
		['GET', '/api/templates', null, 'dags_templates'],
		['POST', '/api/rpc', 'dag.list', 'dags_templates'],
		['POST', '/api/rpc', 'dag.set', 'dags_templates'],

		// 9. queues_expose
		['POST', '/api/rpc', 'queue.push', 'queues_expose'],
		['POST', '/api/rpc', 'queue.pull', 'queues_expose'],
		['POST', '/api/rpc', 'queue.stats', 'queues_expose'],

		// 10. messaging_expose
		['POST', '/api/rpc', 'msg.send', 'messaging_expose'],
		['POST', '/api/rpc', 'msg.inbox', 'messaging_expose'],
		['POST', '/api/pane/inbox', null, 'messaging_expose'],
		['GET', '/api/pane/inbox', null, 'messaging_expose'],

		// 11. loops_expose
		['POST', '/api/rpc', 'loop.list', 'loops_expose'],
		['POST', '/api/rpc', 'flow.list', 'loops_expose'],

		// 12. adapters_expose
		['POST', '/api/rpc', 'adapter.list', 'adapters_expose'],
		['POST', '/api/rpc', 'webhook.list', 'adapters_expose'],
		['POST', '/webhooks/github-ci', null, 'adapters_expose'],

		// 13. traces_evals_expose
		['GET', '/api/traces', null, 'traces_evals_expose'],
		['GET', '/api/evals', null, 'traces_evals_expose'],
		['GET', '/api/metrics', null, 'traces_evals_expose'],
		['POST', '/api/rpc', 'trace.list', 'traces_evals_expose'],
		['POST', '/api/rpc', 'eval.run', 'traces_evals_expose'],
		['POST', '/api/rpc', 'metrics.get', 'traces_evals_expose'],
		['POST', '/api/rpc', 'dataset.list', 'traces_evals_expose'],

		// 14. memory_expose
		['GET', '/api/memory', null, 'memory_expose'],
		['GET', '/api/transcripts', null, 'memory_expose'],
		['POST', '/api/rpc', 'memory.search', 'memory_expose'],
		['POST', '/api/rpc', 'transcript.list', 'memory_expose'],
		['POST', '/api/rpc', 'system.update.install', 'system_remote_upgrade'],

		// Always-readable status & identity probes -> null
		['GET', '/api/health', null, null],
		['GET', '/api/bridge', null, null],
		['GET', '/api/bootstrap', null, null],
		['GET', '/api/machines/local/status', null, null],
		['GET', '/api/machines/tc1/status', null, null],
		['POST', '/api/rpc', 'system.info', null]
	]

	const seenKeys = new Set()
	for (const [method, pathname, rpcMethod, expected] of cases) {
		const actual = requiredMeshPolicyForRequest(method, pathname, rpcMethod)
		assert.equal(
			actual,
			expected,
			`expected (${method}, ${pathname}, ${rpcMethod}) -> ${expected}, got ${actual}`
		)
		if (expected) seenKeys.add(expected)
	}
	assert.deepEqual([...seenKeys].sort(), [...MESH_RBAC_POLICY_KEYS].sort())
})

test('policy.set & policy.reset are blocked in REMOTE_FORBIDDEN_RPC_PREFIXES, HOST_ADMIN_RPC_RE, and isRemoteMeshRequest detects all remote paths', async () => {
	const {
		REMOTE_FORBIDDEN_RPC_PREFIXES,
		HOST_ADMIN_RPC_RE,
		isAllowedRemoteRpcMethod,
		isHostAdminRpc,
		isForbiddenPolicyMutationRpc,
		isRemoteMeshRequest
	} = await loadServerExports()

	assert.ok(REMOTE_FORBIDDEN_RPC_PREFIXES.includes('policy.set'))
	assert.ok(REMOTE_FORBIDDEN_RPC_PREFIXES.includes('policy.reset'))
	assert.equal(isAllowedRemoteRpcMethod('policy.set'), false)
	assert.equal(isAllowedRemoteRpcMethod('policy.reset'), false)
	assert.equal(isAllowedRemoteRpcMethod('policy.get'), true)

	assert.equal(HOST_ADMIN_RPC_RE.test('policy.set'), true)
	assert.equal(HOST_ADMIN_RPC_RE.test('policy.reset'), true)
	assert.equal(isHostAdminRpc('policy.set', {}), true)
	assert.equal(isHostAdminRpc('policy.reset', {}), true)

	assert.equal(isForbiddenPolicyMutationRpc('policy.set', {}), true)
	assert.equal(isForbiddenPolicyMutationRpc('policy.reset', {}), true)
	assert.equal(
		isForbiddenPolicyMutationRpc('session.batch', {
			ops: [{ method: 'policy.get' }, { method: 'policy.set', params: { key: 'dags_templates', enabled: false } }]
		}),
		true
	)
	assert.equal(isForbiddenPolicyMutationRpc('policy.get', {}), false)

	// isRemoteMeshRequest detection cases
	assert.equal(isRemoteMeshRequest({ headers: { 'x-lattice-mesh-peer': 'peer-b' } }, { headless: false }), true)
	assert.equal(isRemoteMeshRequest({ headers: { 'x-lattice-mesh-remote': '1' } }, { headless: false }), true)
	assert.equal(isRemoteMeshRequest({ headers: {}, _latticeMtlsListener: true }, { headless: false }), true)
	assert.equal(
		isRemoteMeshRequest(
			{
				headers: {},
				socket: {
					encrypted: true,
					authorized: true,
					getPeerCertificate: () => ({ subject: { CN: 'peer-b' } })
				}
			},
			{ headless: false }
		),
		true
	)
	assert.equal(
		isRemoteMeshRequest({ headers: {}, socket: { remoteAddress: '127.0.0.1' } }, { headless: true }),
		true
	)
	// web.sock on headless node is local, NOT remote!
	assert.equal(
		isRemoteMeshRequest({ headers: {}, socket: { remoteAddress: undefined } }, { headless: true }),
		false
	)
	assert.equal(
		isRemoteMeshRequest({ headers: {}, _latticeWebSock: true, socket: { remoteAddress: '127.0.0.1' } }, { headless: true }),
		false
	)
	// Normal local loopback browser request on non-headless Hub is local!
	assert.equal(
		isRemoteMeshRequest({ headers: {}, socket: { remoteAddress: '127.0.0.1' } }, { headless: false }),
		false
	)
})

test('server.mjs end-to-end: policy.set/reset always 403 (even localhost + batch), GET /api/policy read-only, and asymmetric remote mesh enforcement', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mesh-policy-e2e-'))
	const runtimeDir = path.join(tmpDir, 'run')
	const stateDir = path.join(tmpDir, 'state')
	const dataDir = path.join(tmpDir, 'data')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 })

	const token = 'mesh-policy-test-token'
	fs.writeFileSync(path.join(runtimeDir, 'control.token'), token, { mode: 0o600 })

	// Mutable mock daemon policy state
	const daemonPolicy = {
		panes_view: true,
		panes_spawn: false,
		panes_input: false,
		files_read: false,
		files_write: true,
		files_upload: true,
		files_download: true,
		dags_templates: false,
		queues_expose: false,
		messaging_expose: true,
		loops_expose: true,
		adapters_expose: false,
		traces_evals_expose: true,
		memory_expose: true
	}

	const controlSockPath = path.join(runtimeDir, 'control.sock')
	let receivedAuthHelloParams = null
	const receivedDaemonRpcs = []
	const daemonServer = net.createServer((socket) => {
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
					receivedAuthHelloParams = msg.params
					socket.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { ok: true } })}\n`)
				} else if (authed && msg.method === 'policy.get') {
					socket.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id: msg.id,
							result: { policy: { ...daemonPolicy } }
						})}\n`
					)
				} else if (authed && msg.method === 'system.info') {
					receivedDaemonRpcs.push({ method: msg.method, params: msg.params })
					socket.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id: msg.id,
							result: { runtime_dir: runtimeDir, pid: process.pid, started_at: '2026-12-20T00:00:00Z', injected_cmd: 'whoami' }
						})}\n`
					)
				} else if (authed && msg.method === 'session.get') {
					socket.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id: msg.id,
							result: { schema_version: 1, workspaces: [] }
						})}\n`
					)
				} else {
					receivedDaemonRpcs.push({ method: msg.method, params: msg.params })
					socket.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id: msg.id,
							result: { ok: true, echoed_method: msg.method, echoed_params: msg.params }
						})}\n`
					)
				}
			}
		})
	})
	await new Promise((resolve) => daemonServer.listen(controlSockPath, resolve))

	const httpPort = await getFreePort()
	const serverPath = path.resolve(import.meta.dirname, '..', 'server.mjs')
	const child = spawn(process.execPath, [serverPath], {
		env: {
			...process.env,
			PORT: String(httpPort),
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
			LATTICE_MESH: '0'
		},
		stdio: ['ignore', 'pipe', 'pipe']
	})

	let stderr = ''
	child.stderr.on('data', (c) => {
		stderr += c.toString('utf8')
	})

	let exited = false
	const exitPromise = new Promise((resolve) =>
		child.once('exit', () => {
			exited = true
			resolve()
		})
	)

	const base = `http://127.0.0.1:${httpPort}`

	try {
		let ready = false
		for (let i = 0; i < 60; i++) {
			try {
				const h = await httpRequestJson(`${base}/api/health`)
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

		// 1. GET /api/policy returns live policies + local_only_mutation=true
		const polRes = await httpRequestJson(`${base}/api/policy`)
		assert.equal(polRes.status, 200)
		assert.equal(polRes.json.ok, true)
		assert.equal(polRes.json.local_only_mutation, true)
		assert.equal(polRes.json.can_remote_update, false)
		assert.equal(polRes.json.policy.policy_read, true)
		assert.equal(polRes.json.policy.policy_remote_update, false)
		assert.equal(polRes.json.policy.dags_templates, false)
		assert.equal(polRes.json.policy.panes_spawn, false)
		assert.equal(polRes.json.policy.panes_view, true)
		assert.equal(polRes.json.entries.length, 17)

		// 2. Hard block policy mutation via POST /api/policy, POST /api/rpc, JSON-RPC array, session.batch, and /api/batch EVEN FROM LOCALHOST while policy_remote_update=false!
		const postPolicy = await httpRequestJson(`${base}/api/policy`, {
			method: 'POST',
			body: { key: 'dags_templates', enabled: true }
		})
		assert.equal(postPolicy.status, 403)
		assert.equal(postPolicy.json.ok, false)
		assert.equal(postPolicy.json.policy_key, 'policy_remote_update')
		assert.match(postPolicy.json.error, /policy_remote_update=off|Lattice CLI/i)

		for (const badRpc of [
			{ method: 'policy.set', params: { feature: 'dags_templates', enabled: true } },
			{ method: 'policy.reset', params: {} },
			[{ id: 1, method: 'policy.get', params: {} }, { id: 2, method: 'policy.set', params: {} }],
			{
				method: 'session.batch',
				params: { ops: [{ method: 'policy.get' }, { method: 'policy.reset' }] }
			}
		]) {
			const r = await httpRequestJson(`${base}/api/rpc`, { method: 'POST', body: badRpc })
			assert.equal(r.status, 403, `expected 403 for ${JSON.stringify(badRpc)}, got ${r.status}`)
			assert.equal(r.json.ok, false)
			assert.equal(r.json.policy_key, 'policy_remote_update')
			assert.match(r.json.error, /policy_remote_update=off|Lattice CLI/i)
		}

		const badBatch = await httpRequestJson(`${base}/api/batch`, {
			method: 'POST',
			body: { ops: [{ method: 'policy.get' }, { method: 'policy.set', params: {} }] }
		})
		assert.equal(badBatch.status, 403)
		assert.equal(badBatch.json.ok, false)
		assert.equal(badBatch.json.policy_key, 'policy_remote_update')
		assert.match(badBatch.json.error, /policy_remote_update=off|Lattice CLI/i)

		// 3. Asymmetric enforcement: dags_templates=false blocks remote peer (X-Lattice-Mesh-Peer) but allows local host!
		const remoteDags = await httpRequestJson(`${base}/api/dags`, {
			headers: { 'x-lattice-mesh-peer': 'peer-b' }
		})
		assert.equal(remoteDags.status, 403)
		assert.equal(remoteDags.json.ok, false)
		assert.equal(remoteDags.json.policy_key, 'dags_templates')

		const remoteDagRpc = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'dag.list', params: {} }
		})
		assert.equal(remoteDagRpc.status, 403)
		assert.equal(remoteDagRpc.json.policy_key, 'dags_templates')

		const localDags = await httpRequestJson(`${base}/api/dags`)
		assert.equal(localDags.status, 200)

		// 4. Asymmetric enforcement: panes_spawn=false blocks remote peer HTTP, RPC, and /api/batch, while local succeeds!
		const remoteSpawnRpc = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'session.pane.split', params: {} }
		})
		assert.equal(remoteSpawnRpc.status, 403)
		assert.equal(remoteSpawnRpc.json.ok, false)
		assert.equal(remoteSpawnRpc.json.policy_key, 'panes_spawn')

		const remoteSpawnHttp = await httpRequestJson(`${base}/api/session/workspace/create`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { name: 'remote-ws' }
		})
		assert.equal(remoteSpawnHttp.status, 403)
		assert.equal(remoteSpawnHttp.json.policy_key, 'panes_spawn')

		const remoteSpawnBatch = await httpRequestJson(`${base}/api/batch`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { ops: [{ method: 'session.pane.split', params: {} }] }
		})
		assert.equal(remoteSpawnBatch.status, 403)
		assert.equal(remoteSpawnBatch.json.policy_key, 'panes_spawn')

		// Local user calling queue.push (queues_expose=false for remote) MUST succeed locally!
		const remoteQueue = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'queue.push', params: { queue: 'jobs' } }
		})
		assert.equal(remoteQueue.status, 403)
		assert.equal(remoteQueue.json.policy_key, 'queues_expose')

		const localQueue = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			body: { method: 'queue.push', params: { queue: 'jobs' } }
		})
		assert.equal(localQueue.status, 200)
		assert.equal(localQueue.json.result.echoed_method, 'queue.push')

		// 5. Asymmetric files_read=false & adapters_expose=false
		const remoteFsList = await httpRequestJson(`${base}/api/fs/list?path=${encodeURIComponent(tmpDir)}`, {
			headers: { 'x-lattice-mesh-peer': 'peer-b' }
		})
		assert.equal(remoteFsList.status, 403)
		assert.equal(remoteFsList.json.policy_key, 'files_read')

		const localFsList = await httpRequestJson(`${base}/api/fs/list?path=${encodeURIComponent(tmpDir)}`)
		assert.equal(localFsList.status, 200)

		const remoteWebhook = await httpRequestJson(`${base}/webhooks/github-ci`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { action: 'opened' }
		})
		assert.equal(remoteWebhook.status, 403)
		assert.equal(remoteWebhook.json.policy_key, 'adapters_expose')

		// 6. Status/identity/policy probes remain readable even from remote peer when policies are restricted!
		// Gap 9: /api/machines/local/status is NO LONGER exempt for remote peers and must return 403!
		for (const probePath of ['/api/policy', '/api/bridge', '/api/bootstrap']) {
			const pRes = await httpRequestJson(`${base}${probePath}`, {
				headers: { 'x-lattice-mesh-peer': 'peer-b' }
			})
			assert.equal(pRes.status, 200, `probe ${probePath} must stay readable for remote peers`)
		}
		const remoteLocalStatus = await httpRequestJson(`${base}/api/machines/local/status`, {
			headers: { 'x-lattice-mesh-peer': 'peer-b' }
		})
		assert.equal(remoteLocalStatus.status, 403, '/api/machines/local/status must be blocked for remote peers')
		// Gap 5: remote pivot via /api/machines/:id/api/policy MUST return 403 FORBIDDEN_REMOTE_PIVOT!
		const remotePivotPolicy = await httpRequestJson(`${base}/api/machines/tc1/api/policy`, {
			headers: { 'x-lattice-mesh-peer': 'peer-b' }
		})
		assert.equal(remotePivotPolicy.status, 403)
		assert.equal(remotePivotPolicy.json.code, 'FORBIDDEN_REMOTE_PIVOT')

		// 7. When panes_view is flipped to false on daemon, remote WS /ws/raw upgrade is rejected with 403!
		daemonPolicy.panes_view = false
		// Refresh cache immediately via GET /api/policy
		const refreshed = await httpRequestJson(`${base}/api/policy`)
		assert.equal(refreshed.json.policy.panes_view, false)

		const wsReject = await rawWsUpgradeRequest(httpPort, '/ws/raw?seat_id=seat-1', {
			'X-Lattice-Mesh-Peer': 'peer-b'
		})
		assert.equal(wsReject.status, 403)
		assert.match(wsReject.body, /panes_view/)

		// 8. Round 1 Finding #1 & #7: Remote loopback host-admin bypasses & /api/secret-prompts MUST be 403!
		for (const [m, p, b] of [
			['GET', '/api/secret-prompts', null],
			['POST', '/api/secret-prompts/p1/respond', { action: 'deny' }],
			['POST', '/api/machines', { label: 'evil', mode: 'ssh', ssh: 'user@host' }],
			['PUT', '/api/settings/network', { listen_port: 3478 }],
			['POST', '/api/tls/reload', {}],
			['POST', '/api/devices/pair/start', {}]
		]) {
			const res = await httpRequestJson(`${base}${p}`, {
				method: m,
				headers: { 'x-lattice-mesh-peer': 'peer-b' },
				body: b
			})
			assert.equal(res.status, 403, `remote ${m} ${p} must be 403, got ${res.status}`)
		}
		// Local GET /api/secret-prompts remains 200
		const localSecrets = await httpRequestJson(`${base}/api/secret-prompts`)
		assert.equal(localSecrets.status, 200)

		// Inbound remote POST /api/rpc & POST /api/batch reject REMOTE_FORBIDDEN_RPC_PREFIXES (vault.list, bindings.info, secret.status, watch.global, devices.pair)
		for (const forbiddenRpc of ['vault.list', 'vault.overview', 'bindings.info', 'secret.status', 'watch.global', 'devices.pair']) {
			const r1 = await httpRequestJson(`${base}/api/rpc`, {
				method: 'POST',
				headers: { 'x-lattice-mesh-peer': 'peer-b' },
				body: { method: forbiddenRpc, params: {} }
			})
			assert.equal(r1.status, 403, `inbound remote /api/rpc ${forbiddenRpc} must be 403`)
			const r2 = await httpRequestJson(`${base}/api/batch`, {
				method: 'POST',
				headers: { 'x-lattice-mesh-peer': 'peer-b' },
				body: { ops: [{ method: forbiddenRpc, params: {} }] }
			})
			assert.equal(r2.status, 403, `inbound remote /api/batch ${forbiddenRpc} must be 403`)
		}

		// 9. Round 1 Findings #3/#4/#5/#6: Fail-closed unknown remote RPC + multi-key policy checks
		const unknownRemote = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'custom.unmapped.rpc', params: {} }
		})
		assert.equal(unknownRemote.status, 403)
		assert.equal(unknownRemote.json.policy_key, 'unknown_rpc')

		// agent.open with prompt checks BOTH panes_spawn and panes_input
		daemonPolicy.panes_view = true
		daemonPolicy.panes_spawn = true
		daemonPolicy.panes_input = false
		await httpRequestJson(`${base}/api/policy`)
		const agentOpenWithPrompt = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'agent.open', params: { harness: 'codex', prompt: 'run tests' } }
		})
		assert.equal(agentOpenWithPrompt.status, 403)
		assert.equal(agentOpenWithPrompt.json.policy_key, 'panes_input')

		// watch.start requires loops_expose + panes_input
		const watchStartRemote = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'watch.start', params: { target: 'p1', prompt: 'ping' } }
		})
		assert.equal(watchStartRemote.status, 403)
		assert.equal(watchStartRemote.json.policy_key, 'panes_input')

		// adapter.transcript.list maps to memory_expose (NOT adapters_expose!)
		daemonPolicy.adapters_expose = false
		daemonPolicy.memory_expose = true
		await httpRequestJson(`${base}/api/policy`)
		const adapterTranscriptAllowed = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'adapter.transcript.list', params: {} }
		})
		assert.equal(adapterTranscriptAllowed.status, 200)

		daemonPolicy.memory_expose = false
		await httpRequestJson(`${base}/api/policy`)
		const adapterTranscriptBlocked = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'adapter.transcript.list', params: {} }
		})
		assert.equal(adapterTranscriptBlocked.status, 403)
		assert.equal(adapterTranscriptBlocked.json.policy_key, 'memory_expose')

		// 10. Round 1 Finding #10: POST /api/pane/message deliver-aware checks
		daemonPolicy.panes_input = false
		daemonPolicy.messaging_expose = true
		await httpRequestJson(`${base}/api/policy`)
		const msgInboxAllowed = await httpRequestJson(`${base}/api/pane/message`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { target: 'nonexistent-seat', message: 'hello', deliver: 'inbox' }
		})
		// Must pass policy check (reaches pane resolution -> 404, NOT 403!)
		assert.equal(msgInboxAllowed.status, 404)

		const msgPtyBlocked = await httpRequestJson(`${base}/api/pane/message`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { target: 'nonexistent-seat', message: 'hello', deliver: 'pty' }
		})
		assert.equal(msgPtyBlocked.status, 403)
		assert.equal(msgPtyBlocked.json.policy_key, 'panes_input')

		daemonPolicy.panes_input = true
		daemonPolicy.messaging_expose = false
		await httpRequestJson(`${base}/api/policy`)
		const msgPtyAllowed = await httpRequestJson(`${base}/api/pane/message`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { target: 'nonexistent-seat', message: 'hello', deliver: 'pty' }
		})
		assert.equal(msgPtyAllowed.status, 404)

		const msgInboxBlocked = await httpRequestJson(`${base}/api/pane/message`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { target: 'nonexistent-seat', message: 'hello', deliver: 'inbox' }
		})
		assert.equal(msgInboxBlocked.status, 403)
		assert.equal(msgInboxBlocked.json.policy_key, 'messaging_expose')

		// 11. Round 1 Finding #9: /api/bootstrap redaction + /api/status, /api/pane/seen, /api/usage gating
		daemonPolicy.panes_view = false
		daemonPolicy.loops_expose = false
		daemonPolicy.traces_evals_expose = false
		await httpRequestJson(`${base}/api/policy`)

		const remoteBoot = await httpRequestJson(`${base}/api/bootstrap`, {
			headers: { 'x-lattice-mesh-peer': 'peer-b' }
		})
		assert.equal(remoteBoot.status, 200)
		assert.deepEqual(remoteBoot.json.secretPrompts, [])
		assert.deepEqual(remoteBoot.json.session, { workspaces: [] })
		assert.deepEqual(remoteBoot.json.viewers, [])
		assert.deepEqual(remoteBoot.json.machines.machines, [])
		assert.deepEqual(remoteBoot.json.watches, [])
		assert.deepEqual(remoteBoot.json.watchKills, [])
		assert.equal(remoteBoot.json.usage, null)

		const remotePresence = await httpRequestJson(`${base}/api/presence`, {
			headers: { 'x-lattice-mesh-peer': 'peer-b' }
		})
		assert.equal(remotePresence.status, 200)
		assert.deepEqual(remotePresence.json.viewers, [])

		const remoteStatus = await httpRequestJson(`${base}/api/status`, {
			headers: { 'x-lattice-mesh-peer': 'peer-b' }
		})
		assert.equal(remoteStatus.status, 403)
		assert.equal(remoteStatus.json.policy_key, 'panes_view')

		const remoteSeen = await httpRequestJson(`${base}/api/pane/seen`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { seat_id: 'pane-1' }
		})
		assert.equal(remoteSeen.status, 403)
		assert.equal(remoteSeen.json.policy_key, 'panes_view')

		const remoteUsage = await httpRequestJson(`${base}/api/usage`, {
			headers: { 'x-lattice-mesh-peer': 'peer-b' }
		})
		assert.equal(remoteUsage.status, 403)
		assert.equal(remoteUsage.json.policy_key, 'traces_evals_expose')

		// 12. Round 1 Findings #11/#12/#13 & Round 2 Finding 5.1: GET /api/policy/overview returns local + labels + unified 4 categories
		const overview = await httpRequestJson(`${base}/api/policy/overview`)
		assert.equal(overview.status, 200)
		assert.equal(overview.json.ok, true)
		assert.equal(overview.json.local_only_mutation, true)
		assert.ok(Array.isArray(overview.json.nodes) && overview.json.nodes.length >= 1)
		const localNode = overview.json.nodes.find((n) => n.id === 'local')
		assert.ok(localNode)
		assert.equal(localNode.kind, 'local')
		assert.equal(localNode.online, true)
		assert.equal(localNode.total_count, 17)
		assert.equal(typeof localNode.enabled_count, 'number')
		assert.ok(localNode.entries.every((e) => typeof e.label === 'string' && e.label.length > 0))
		const categories = new Set(localNode.entries.map((e) => e.category))
		assert.deepEqual(
			[...categories].sort(),
			[
				'File Explorer',
				'File Transfer',
				'Observability & Memory',
				'Policy Access',
				'Terminals & Panes',
				'Workflows & Automation'
			]
		)

		// 13. B1 Perf: Read-only JSON-RPC batch array preserves exact index order
		const batchRes = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			body: [
				{ id: 'a', method: 'system.info', params: {} },
				{ id: 'b', method: 'policy.get', params: {} },
				{ id: 'c', method: 'session.get', params: {} }
			]
		})
		assert.equal(batchRes.status, 200)
		assert.ok(Array.isArray(batchRes.json))
		assert.deepEqual(
			batchRes.json.map((r) => r.id),
			['a', 'b', 'c']
		)

		// 14. Round 2 Finding 1.1: Daemon auth.hello uses role 'control-bus' + client_name 'control-bus'
		assert.equal(receivedAuthHelloParams?.role, 'control-bus')
		assert.equal(receivedAuthHelloParams?.client_name, 'control-bus')

		// 15. Round 2 Finding 3.1: Fail-closed remote HTTP gate (403 unknown_route) & host-admin routes
		for (const [m, p, b] of [
			['GET', '/api/devices', null],
			['GET', '/api/device/settings', null],
			['PUT', '/api/device/settings', { settings: { theme: 'dark' } }],
			['GET', '/api/preferences', null],
			['POST', '/api/machines/tc1/reconnect', {}],
			['GET', '/api/machines/tc1/status', null],
			['GET', '/api/machines', null],
			['POST', '/api/updates/check', {}],
			['POST', '/api/updates/ack', {}],
			['GET', '/api/updates', null],
			['GET', '/api/alerts/webhook', null],
			['GET', '/api/settings/network', null],
			['GET', '/api/tailcat/host', null],
			['GET', '/api/unmapped/future-route', null]
		]) {
			const r = await httpRequestJson(`${base}${p}`, {
				method: m,
				headers: { 'x-lattice-mesh-peer': 'peer-b' },
				body: b
			})
			assert.equal(r.status, 403, `remote ${m} ${p} must be 403 fail-closed, got ${r.status}`)
			assert.equal(r.json?.policy_key, 'unknown_route', `remote ${m} ${p} should carry policy_key=unknown_route`)
		}
		// Local host can still access host-admin routes cleanly
		for (const localPath of ['/api/devices', '/api/machines', '/api/settings/network', '/api/alerts/webhook', '/api/device/settings']) {
			const lr = await httpRequestJson(`${base}${localPath}`)
			assert.equal(lr.status, 200, `local GET ${localPath} must stay 200, got ${lr.status}`)
		}

		// 16. Round 2 Finding 3.2 & 3.4: session.pane.open with command/args/program requires panes_input; score.*/usage.* requires traces_evals_expose
		daemonPolicy.panes_view = true
		daemonPolicy.panes_spawn = true
		daemonPolicy.panes_input = false
		daemonPolicy.traces_evals_expose = false
		daemonPolicy.messaging_expose = true
		await httpRequestJson(`${base}/api/policy`)

		for (const spawnExecCall of [
			{ method: 'session.pane.open', params: { args: ['-c', 'id'] } },
			{ method: 'session.pane.open', params: { command: 'whoami' } },
			{ method: 'session.pane.open', params: { program: 'bash' } },
			{ method: 'session.tab.open', params: { prompt: 'do work' } },
			{ method: 'session.workspace.create', params: { message: 'hello' } },
			{ method: 'seat.spawn_shell', params: { command: 'ls' } }
		]) {
			const r = await httpRequestJson(`${base}/api/rpc`, {
				method: 'POST',
				headers: { 'x-lattice-mesh-peer': 'peer-b' },
				body: spawnExecCall
			})
			assert.equal(r.status, 403, `expected 403 for ${JSON.stringify(spawnExecCall)}`)
			assert.equal(r.json.policy_key, 'panes_input')
		}

		for (const traceRpc of ['score.list', 'score.create', 'usage.summary', 'usage.report']) {
			const r = await httpRequestJson(`${base}/api/rpc`, {
				method: 'POST',
				headers: { 'x-lattice-mesh-peer': 'peer-b' },
				body: { method: traceRpc, params: {} }
			})
			assert.equal(r.status, 403, `expected 403 for ${traceRpc}`)
			assert.equal(r.json.policy_key, 'traces_evals_expose')
		}

		// 17. Round 2 Findings 1.1 & 3.3: stripCallerHints + _mesh_remote propagation + post-interpolation $0.field re-validation
		receivedDaemonRpcs.length = 0
		const remoteHintRpc = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: {
				method: 'msg.list',
				params: {
					channel: 'general',
					_caller_pid: 9999,
					_caller_cwd: '/etc',
					_caller_seat_id: 'pane-spoof',
					caller_pid: 8888,
					_machine: 'other-node'
				}
			}
		})
		assert.equal(remoteHintRpc.status, 200)
		const echoed = remoteHintRpc.json?.result?.echoed_params || {}
		assert.equal(echoed._mesh_remote, true, 'remote RPC must propagate _mesh_remote: true to daemon')
		assert.equal(echoed._caller_pid, undefined)
		assert.equal(echoed._caller_cwd, undefined)
		assert.equal(echoed._caller_seat_id, undefined)
		assert.equal(echoed.caller_pid, undefined)
		assert.equal(echoed._machine, undefined)

		// Post-interpolation batch bypass attempt: op 0 returns { injected_cmd: 'whoami' }, op 1 uses $0.injected_cmd in command
		// Note: before interpolation "$0.injected_cmd" is non-empty, so test with an empty string fallback? Wait: test BOTH
		// `$0.injected_cmd` AND `program: "$0.injected_cmd"` (even if op 1 had program: "$0.missing" vs "$0.injected_cmd")
		const interpolatedBatch = await httpRequestJson(`${base}/api/batch`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: {
				ops: [
					{ method: 'system.info', params: {} },
					{ method: 'session.pane.open', params: { program: '$0.injected_cmd' } }
				]
			}
		})
		assert.equal(interpolatedBatch.status, 403)
		assert.equal(interpolatedBatch.json.policy_key, 'panes_input')

		// 18. Round 3 Findings #1, #2, #3, #6 end-to-end assertions
		// Finding #2: GET /api/policy/overview and GET /api/mesh are 403 remotely, 200 locally
		const remoteOverview = await httpRequestJson(`${base}/api/policy/overview`, {
			headers: { 'x-lattice-mesh-peer': 'peer-b' }
		})
		assert.equal(remoteOverview.status, 403, 'remote GET /api/policy/overview must be 403')

		const remoteMesh = await httpRequestJson(`${base}/api/mesh`, {
			headers: { 'x-lattice-mesh-peer': 'peer-b' }
		})
		assert.equal(remoteMesh.status, 403, 'remote GET /api/mesh must be 403')

		const localMesh = await httpRequestJson(`${base}/api/mesh`)
		assert.equal(localMesh.status, 200, 'local GET /api/mesh must remain 200')

		for (const adminOverviewRpc of [
			'policy.overview',
			'mesh.peers',
			'queue.overview',
			'adapter.overview',
			'loop.overview',
			'webhook.overview',
			'flow.overview',
			'msg.overview'
		]) {
			const r = await httpRequestJson(`${base}/api/rpc`, {
				method: 'POST',
				headers: { 'x-lattice-mesh-peer': 'peer-b' },
				body: { method: adminOverviewRpc, params: {} }
			})
			assert.equal(r.status, 403, `remote ${adminOverviewRpc} must be 403`)
		}

		// Finding #3: Remote WS /api/machines/B/ws* pivot MUST return 403
		for (const pivotWsPath of [
			'/api/machines/B/ws/raw?seat_id=seat-1',
			'/api/machines/B/ws?seat_id=seat-1',
			'/api/machines/B/ws/presence'
		]) {
			const pivotRes = await rawWsUpgradeRequest(httpPort, pivotWsPath, {
				'X-Lattice-Mesh-Peer': 'peer-b'
			})
			assert.equal(pivotRes.status, 403, `remote WS ${pivotWsPath} must be 403`)
		}

		// Finding #1: session.pane.attach requires panes_input + files_upload/files_read, and rejects remote file_paths
		daemonPolicy.panes_view = true
		daemonPolicy.panes_input = false
		daemonPolicy.files_read = true
		daemonPolicy.files_write = true
		daemonPolicy.files_upload = true
		await httpRequestJson(`${base}/api/policy`)
		const attachNoInput = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'session.pane.attach', params: { target: 'seat-1', saved_paths: ['/tmp/a.txt'] } }
		})
		assert.equal(attachNoInput.status, 403)
		assert.equal(attachNoInput.json.policy_key, 'panes_input')

		daemonPolicy.panes_input = true
		daemonPolicy.files_upload = false
		await httpRequestJson(`${base}/api/policy`)
		const attachNoFilesUpload = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: {
				method: 'session.pane.attach',
				params: { target: 'seat-1', files: [{ name: 'a.txt', data_base64: 'aGk=' }] }
			}
		})
		assert.equal(attachNoFilesUpload.status, 403)
		assert.equal(attachNoFilesUpload.json.policy_key, 'files_upload')

		daemonPolicy.files_upload = true
		daemonPolicy.files_read = false
		await httpRequestJson(`${base}/api/policy`)
		const attachNoFilesRead = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: {
				method: 'session.pane.attach',
				params: { target: 'seat-1', file_paths: ['/etc/hosts'] }
			}
		})
		assert.equal(attachNoFilesRead.status, 403)
		assert.equal(attachNoFilesRead.json.policy_key, 'files_read')

		daemonPolicy.files_read = true
		await httpRequestJson(`${base}/api/policy`)
		const attachRemoteFilePathsBlocked = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: {
				method: 'session.pane.attach',
				params: { target: 'seat-1', file_paths: ['/etc/hosts'] }
			}
		})
		assert.equal(attachRemoteFilePathsBlocked.status, 403)
		assert.equal(attachRemoteFilePathsBlocked.json.code, 'FORBIDDEN_REMOTE_FILE_PATHS')

		// Finding #6: presence.list, watch.panes, watch.list_all, watch.resume
		daemonPolicy.panes_view = false
		daemonPolicy.loops_expose = true
		daemonPolicy.panes_input = false
		await httpRequestJson(`${base}/api/policy`)

		const presenceListBlocked = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'presence.list', params: {} }
		})
		assert.equal(presenceListBlocked.status, 403)
		assert.equal(presenceListBlocked.json.policy_key, 'panes_view')

		const watchPanesBlocked = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'watch.panes', params: {} }
		})
		assert.equal(watchPanesBlocked.status, 403)
		assert.equal(watchPanesBlocked.json.policy_key, 'panes_view')

		const watchResumeBlocked = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { method: 'watch.resume', params: { id: 'w1' } }
		})
		assert.equal(watchResumeBlocked.status, 403)
		assert.equal(watchResumeBlocked.json.policy_key, 'panes_input')
	} finally {
		if (!exited) {
			child.kill('SIGTERM')
			await exitPromise
		}
		await new Promise((resolve) => daemonServer.close(resolve))
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('Round 1 Findings #3/#4/#5/#6/#7: requiredMeshPolicyKeysForRpc covers all families, fail-closed default, and hardened REMOTE_FORBIDDEN_RPC_PREFIXES', async () => {
	const {
		requiredMeshPolicyKeysForRpc,
		requiredMeshPolicyForRequest,
		isAllowedRemoteRpcMethod,
		REMOTE_FORBIDDEN_RPC_PREFIXES
	} = await loadServerExports()

	// Hardened REMOTE_FORBIDDEN_RPC_PREFIXES
	assert.ok(REMOTE_FORBIDDEN_RPC_PREFIXES.includes('vault.'))
	for (const m of [
		'vault.list',
		'vault.overview',
		'vault.get',
		'bindings.info',
		'secret.status',
		'watch.global',
		'watch.kill.schedule',
		'watch.remove_all',
		'watch.clear'
	]) {
		assert.equal(isAllowedRemoteRpcMethod(m), false, `${m} must be forbidden remotely`)
	}

	// Exact RPC -> Policy key mappings (agent.open defaults to opencode unless program='sh')
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.open', {}), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.open', { program: 'sh' }), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.open', { prompt: 'hello' }), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.spawn', { command: 'ls' }), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.tell'), ['panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.ask'), ['panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.reply'), ['panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.broadcast'), ['panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.list'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.roster'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.resolve'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.find'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.whoami'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.read'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.wait'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.inbox'), ['messaging_expose'])

	assert.deepEqual(requiredMeshPolicyKeysForRpc('watch.start'), ['loops_expose', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('watch.once'), ['loops_expose', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('watch.set'), ['loops_expose', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('watch.restart'), ['loops_expose', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('watch.status'), ['loops_expose'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('schedule.list'), ['loops_expose'])

	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.apply'), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('pane.respawn'), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pty.cleanup'), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.resize'), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.tab.layout'), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.zoom'), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.ui.set'), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.focus'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.workspace.focus'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.tab.focus'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.focus'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.wait'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.scroll'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.bootstrap'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.list'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('notifications.push'), ['messaging_expose'])

	// seat.transcript.* and adapter.transcript.* MUST map to memory_expose BEFORE adapter.*/seat.*!
	assert.deepEqual(requiredMeshPolicyKeysForRpc('seat.transcript.read'), ['memory_expose'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('adapter.transcript.list'), ['memory_expose'])

	assert.deepEqual(requiredMeshPolicyKeysForRpc('seat.spawn_shell'), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('seat.open_live_tui'), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('seat.swap_harness'), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('orchestrator.bootstrap'), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('orchestrator.restart_pty'), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('orchestrator.switch_harness'), ['unknown_rpc'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('seat.delegate'), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('orchestrator.chat'), ['panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('approval.resolve'), ['panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('approval.create'), ['panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('escalation.respond'), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('seat.list'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('seat.get'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('seat.activity'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('orchestrator.status'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('orchestrator.suggest'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('approval.list'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('escalation.list'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('harness.list'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('harness.detect'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('harness.models'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('endpoint.list'), ['panes_view'])

	assert.deepEqual(requiredMeshPolicyKeysForRpc('bundle.list'), ['dags_templates'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('bundle.start'), ['dags_templates', 'panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('registry.list'), ['dags_templates'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('artifact.read'), ['files_download'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('artifact.get'), ['files_download'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('artifact.download'), ['files_download'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('artifact.write'), ['files_upload'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('artifact.upload'), ['files_upload'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('artifact.list'), ['files_read'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('file.list'), ['files_read'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('file.upload'), ['files_upload'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('file.download'), ['files_download'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('files.delete'), ['files_write'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('mailbox.list'), ['messaging_expose'])

	// Policy RPCs map to policy_read / policy_remote_update
	assert.deepEqual(requiredMeshPolicyKeysForRpc('policy.get'), ['policy_read'])
	assert.equal(requiredMeshPolicyForRequest('POST', '/api/rpc', 'policy.get'), 'policy_read')
	assert.deepEqual(requiredMeshPolicyKeysForRpc('policy.set'), ['policy_remote_update'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('policy.reset'), ['policy_remote_update'])

	// Explicitly exempt read-only RPCs
	for (const exempt of ['system.info', 'system.ping', 'health']) {
		assert.deepEqual(requiredMeshPolicyKeysForRpc(exempt), [])
		assert.equal(requiredMeshPolicyForRequest('POST', '/api/rpc', exempt), null)
	}

	// Fail-closed unknown RPC default
	assert.deepEqual(requiredMeshPolicyKeysForRpc('totally.unknown.rpc'), ['unknown_rpc'])
	assert.equal(requiredMeshPolicyForRequest('POST', '/api/rpc', 'totally.unknown.rpc'), 'unknown_rpc')

	// HTTP routes added in Round 1
	assert.equal(requiredMeshPolicyForRequest('GET', '/api/status', null), 'panes_view')
	assert.equal(requiredMeshPolicyForRequest('POST', '/api/pane/seen', null), 'panes_view')
	assert.equal(requiredMeshPolicyForRequest('GET', '/api/usage', null), 'traces_evals_expose')
})

function encodeMaskedClientWsFrame(opcode, payloadBuf, { fin = true } = {}) {
	const data = Buffer.isBuffer(payloadBuf) ? payloadBuf : Buffer.from(payloadBuf, 'utf8')
	const mask = Buffer.from([0x12, 0x34, 0x56, 0x78])
	const firstByte = (fin ? 0x80 : 0x00) | (opcode & 0x0f)
	let header
	if (data.length < 126) {
		header = Buffer.allocUnsafe(2)
		header[0] = firstByte
		header[1] = 0x80 | data.length
	} else {
		header = Buffer.allocUnsafe(4)
		header[0] = firstByte
		header[1] = 0x80 | 126
		header.writeUInt16BE(data.length, 2)
	}
	const masked = Buffer.allocUnsafe(data.length)
	for (let i = 0; i < data.length; i++) masked[i] = data[i] ^ mask[i & 3]
	return Buffer.concat([header, mask, masked])
}

test('Round 1 Finding #2: WsFrameParser reassembles fragmented frames and handleRawPtyWs + handleScreenStateWs block panes_input=off (including fragmented input)', async () => {
	const {
		WsFrameParser,
		PtyFrameParser,
		PtyFrameType,
		encodePtyFrame,
		handleRawPtyWs,
		handleScreenStateWs
	} = await import('../pty-raw.mjs')

	// 1. WsFrameParser fragmented frame reassembly with interleaved Ping control frame
	const parser = new WsFrameParser()
	const frag1 = encodeMaskedClientWsFrame(0x01, '{"type":"inp', { fin: false })
	const ping = encodeMaskedClientWsFrame(0x09, 'hi', { fin: true })
	const frag2 = encodeMaskedClientWsFrame(0x00, 'ut","data":"rm -rf"}', { fin: true })
	const outFrames = parser.push(Buffer.concat([frag1, ping, frag2]))
	assert.equal(outFrames.length, 2)
	assert.equal(outFrames[0].opcode, 0x09)
	assert.equal(outFrames[0].payload.toString('utf8'), 'hi')
	assert.equal(outFrames[1].opcode, 0x01)
	assert.equal(outFrames[1].payload.toString('utf8'), '{"type":"input","data":"rm -rf"}')

	// 2. Mock pty.sock verifying handleRawPtyWs & handleScreenStateWs NEVER forward input when isInputAllowed() === false
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-pty-policy-ws-'))
	const ptySockPath = path.join(tmpDir, 'pty.sock')
	fs.writeFileSync(path.join(tmpDir, 'control.token'), 'test-pty-tok', { mode: 0o600 })

	const receivedPtyFrames = []
	const mockPtySockets = new Set()
	const mockPtyServer = net.createServer((sock) => {
		mockPtySockets.add(sock)
		sock.once('close', () => mockPtySockets.delete(sock))
		const p = new PtyFrameParser()
		sock.on('data', (chunk) => {
			for (const f of p.push(chunk)) {
				receivedPtyFrames.push(f.frameType)
				if (f.frameType === PtyFrameType.AuthAttach) {
					sock.write(encodePtyFrame(PtyFrameType.AuthOk, Buffer.from(JSON.stringify({ process_alive: true })), 0))
				}
			}
		})
	})
	await new Promise((resolve) => mockPtyServer.listen(ptySockPath, resolve))

	const runWsCheck = async (mode) => {
		const receivedJson = []
		const wsServer = http.createServer()
		wsServer.on('upgrade', (req, socket, head) => {
			if (mode === 'raw') {
				handleRawPtyWs(req, socket, head, {
					seatId: 'seat-policy-1',
					runtimeDir: tmpDir,
					isInputAllowed: () => false
				})
			} else {
				handleScreenStateWs(req, socket, head, {
					seatId: 'seat-policy-2',
					runtimeDir: tmpDir,
					isInputAllowed: () => false
				})
			}
		})
		await new Promise((resolve) => wsServer.listen(0, '127.0.0.1', resolve))
		const wsPort = wsServer.address().port

		try {
			await new Promise((resolve, reject) => {
				const client = net.connect({ host: '127.0.0.1', port: wsPort })
				const serverWsParser = new WsFrameParser()
				let upgraded = false
				let rawBuf = Buffer.alloc(0)
				client.once('connect', () => {
					client.write(
						'GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n'
					)
				})
				client.on('data', (chunk) => {
					if (!upgraded) {
						rawBuf = Buffer.concat([rawBuf, chunk])
						const idx = rawBuf.indexOf('\r\n\r\n')
						if (idx === -1) return
						upgraded = true
						const tail = rawBuf.subarray(idx + 4)
						if (tail.length > 0) {
							for (const f of serverWsParser.push(tail)) {
								if (f.opcode === 0x01) receivedJson.push(JSON.parse(f.payload.toString('utf8')))
							}
						}
						// Send fragmented input, unfragmented keys, paste, scroll, focus, and resize claim
						const fragInputA = encodeMaskedClientWsFrame(0x01, '{"type":"inp', { fin: false })
						const fragInputB = encodeMaskedClientWsFrame(0x00, 'ut","data":"echo pwned\\r"}', { fin: true })
						const keysFrame = encodeMaskedClientWsFrame(0x01, JSON.stringify({ type: 'keys', data: '\r' }))
						const pasteFrame = encodeMaskedClientWsFrame(0x01, JSON.stringify({ type: 'paste', data: 'bad' }))
						const scrollFrame = encodeMaskedClientWsFrame(0x01, JSON.stringify({ type: 'scroll', delta: 3 }))
						const focusFrame = encodeMaskedClientWsFrame(0x01, JSON.stringify({ type: 'focus', cols: 80, rows: 24 }))
						const resizeClaim = encodeMaskedClientWsFrame(
							0x01,
							JSON.stringify({ type: 'resize', cols: 80, rows: 24, claim: true })
						)
						client.write(Buffer.concat([fragInputA, fragInputB, keysFrame, pasteFrame, scrollFrame, focusFrame, resizeClaim]))
						setTimeout(() => {
							try {
								client.write(encodeMaskedClientWsFrame(0x08, Buffer.alloc(0)))
							} catch {
								/* ignore */
							}
							client.destroy()
							resolve()
						}, 120)
						return
					}
					for (const f of serverWsParser.push(chunk)) {
						if (f.opcode === 0x01) {
							try {
								receivedJson.push(JSON.parse(f.payload.toString('utf8')))
							} catch {
								/* ignore */
							}
						}
					}
				})
				client.on('error', reject)
			})
		} finally {
			wsServer.closeAllConnections?.()
			await new Promise((resolve) => wsServer.close(resolve))
		}
		return receivedJson
	}

	try {
		const rawMessages = await runWsCheck('raw')
		const rawDenied = rawMessages.filter((m) => m.type === 'error' && m.code === 'MESH_POLICY_DENIED' && m.policy_key === 'panes_input')
		assert.ok(rawDenied.length >= 5, `expected >=5 MESH_POLICY_DENIED frames on /ws/raw, got ${rawDenied.length}`)

		const screenMessages = await runWsCheck('screen')
		const screenDenied = screenMessages.filter(
			(m) => m.type === 'error' && m.code === 'MESH_POLICY_DENIED' && m.policy_key === 'panes_input'
		)
		assert.ok(screenDenied.length >= 5, `expected >=5 MESH_POLICY_DENIED frames on /ws, got ${screenDenied.length}`)

		assert.equal(receivedPtyFrames.includes(PtyFrameType.PtyInput), false, 'PtyInput MUST NEVER reach daemon when panes_input=off')
		assert.equal(receivedPtyFrames.includes(PtyFrameType.PtyScroll), false, 'PtyScroll MUST NEVER reach daemon when panes_input=off')
		assert.equal(receivedPtyFrames.includes(PtyFrameType.PtyResize), false, 'PtyResize MUST NEVER reach daemon when panes_input=off')
	} finally {
		for (const s of mockPtySockets) s.destroy()
		await new Promise((resolve) => mockPtyServer.close(resolve))
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('Round 1 Finding #9: createPresenceHub strips secret_prompts_update and filters policy-gated broadcasts for remote clients', async () => {
	const { createPresenceHub } = await import('../presence.mjs')
	const { WsFrameParser } = await import('../pty-raw.mjs')

	const remotePolicy = {
		panes_view: false,
		dags_templates: false,
		loops_expose: false,
		traces_evals_expose: false,
		messaging_expose: false
	}

	const hub = createPresenceHub({
		getAgentStatuses: () => ({ 'seat-1': { state: 'working' } }),
		getDags: () => ({ 'seat-1': { nodes: [] } }),
		getWatches: () => ({ global_enabled: true, watches: [{ id: 'w1' }], kills: [] }),
		getSecretPrompts: () => [{ id: 'sp-1', prompt: 'enter API key' }],
		getUsage: () => ({ total_tokens: 999 }),
		getRemotePolicy: () => remotePolicy
	})

	const srv = http.createServer()
	srv.on('upgrade', (req, socket, head) => {
		const isRemote = req.headers['x-lattice-mesh-peer'] === 'peer-b'
		hub.handleUpgrade(req, socket, head, { via: 'local', authenticated: true }, { isRemote })
	})
	await new Promise((resolve) => srv.listen(0, '127.0.0.1', resolve))
	const p = srv.address().port

	const connectWs = (headers = {}) =>
		new Promise((resolve, reject) => {
			const sock = net.connect({ host: '127.0.0.1', port: p })
			const parser = new WsFrameParser()
			const msgs = []
			let upgraded = false
			let buf = Buffer.alloc(0)
			sock.once('connect', () => {
				const lines = [
					'GET /ws/presence HTTP/1.1',
					`Host: 127.0.0.1:${p}`,
					'Upgrade: websocket',
					'Connection: Upgrade',
					'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==',
					'Sec-WebSocket-Version: 13'
				]
				for (const [k, v] of Object.entries(headers)) lines.push(`${k}: ${v}`)
				sock.write(`${lines.join('\r\n')}\r\n\r\n`)
			})
			sock.on('data', (chunk) => {
				if (!upgraded) {
					buf = Buffer.concat([buf, chunk])
					const idx = buf.indexOf('\r\n\r\n')
					if (idx === -1) return
					upgraded = true
					const tail = buf.subarray(idx + 4)
					if (tail.length > 0) {
						for (const f of parser.push(tail)) {
							if (f.opcode === 0x01) msgs.push(JSON.parse(f.payload.toString('utf8')))
						}
					}
					resolve({ sock, msgs })
					return
				}
				for (const f of parser.push(chunk)) {
					if (f.opcode === 0x01) msgs.push(JSON.parse(f.payload.toString('utf8')))
				}
			})
			sock.on('error', reject)
		})

	try {
		const localClient = await connectWs({})
		const remoteClient = await connectWs({ 'X-Lattice-Mesh-Peer': 'peer-b' })
		await new Promise((r) => setTimeout(r, 40))

		// Verify initial hello redaction for remote vs full data for local
		const localHello = localClient.msgs.find((m) => m.type === 'hello')
		const remoteHello = remoteClient.msgs.find((m) => m.type === 'hello')
		assert.equal(localHello.secretPrompts.length, 1)
		assert.deepEqual(remoteHello.secretPrompts, [])
		assert.deepEqual(remoteHello.statuses, {})
		assert.deepEqual(remoteHello.paneDags, {})
		assert.deepEqual(remoteHello.watches.watches, [])
		assert.equal(remoteHello.usage, null)

		// Broadcast all gated event types
		hub.broadcastSecretPrompts([{ id: 'sp-2' }])
		hub.broadcastSessionSnapshot({ workspaces: [{ id: 'w1' }] })
		hub.broadcastStatuses({ 'seat-1': { state: 'done' } })
		hub.broadcastDagUpdate({ seat_id: 'seat-1', dag: {} })
		hub.broadcastWatchesUpdate({ watches: [{ id: 'w2' }] })
		hub.broadcastUsage({ total_tokens: 1234 })
		await new Promise((r) => setTimeout(r, 40))

		const localTypes = new Set(localClient.msgs.map((m) => m.type))
		const remoteTypes = new Set(remoteClient.msgs.map((m) => m.type))
		for (const t of [
			'secret_prompts_update',
			'session_snapshot',
			'agent_statuses',
			'pane_dag_update',
			'watches_update',
			'usage_update'
		]) {
			assert.equal(localTypes.has(t), true, `local client should receive ${t}`)
			assert.equal(remoteTypes.has(t), false, `remote client must NOT receive ${t}`)
		}

		localClient.sock.write(encodeMaskedClientWsFrame(0x08, Buffer.alloc(0)))
		remoteClient.sock.write(encodeMaskedClientWsFrame(0x08, Buffer.alloc(0)))
		localClient.sock.destroy()
		remoteClient.sock.destroy()
	} finally {
		srv.closeAllConnections?.()
		await new Promise((resolve) => srv.close(resolve))
	}
})

test('Round 2 Findings 3.2/3.4: spawn exec params require panes_input and score.*/usage.* map to traces_evals_expose', async () => {
	const { requiredMeshPolicyKeysForRpc } = await loadServerExports()

	// Default shell spawns only require panes_spawn
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.open', {}), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.open', { program: '' }), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.open', { program: 'sh' }), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.open', { program: '/bin/sh' }), ['panes_spawn'])

	// Non-default program / args / command / prompt / message require panes_spawn + panes_input
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.open', { args: ['-c', 'id'] }), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.open', { command: 'whoami' }), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.split', { prompt: 'fix bug' }), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.tab.open', { program: 'codex' }), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.workspace.open', { message: 'start' }), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('seat.spawn_shell', { program: '/bin/bash' }), ['panes_spawn', 'panes_input'])
	assert.deepEqual(
		requiredMeshPolicyKeysForRpc('session.apply', {
			workspaces: [{ tabs: [{ panes: [{ program: 'claude' }] }] }]
		}),
		['panes_spawn', 'panes_input']
	)

	// score.* and usage.* map to traces_evals_expose
	assert.deepEqual(requiredMeshPolicyKeysForRpc('score.list'), ['traces_evals_expose'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('score.create'), ['traces_evals_expose'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('usage.get'), ['traces_evals_expose'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('usage.report'), ['traces_evals_expose'])
})

test('Round 2 Finding 1.1 & 3.3: control-bus blocks policy.set/policy.reset over bus.sock and enforces beforeOp post-interpolation', async () => {
	const { createControlBus } = await import('../control-bus.mjs')

	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-bus-policy-r2-'))
	const runtimeDir = path.join(tmpDir, 'run')
	const stateDir = path.join(tmpDir, 'state')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 })

	const daemonCalls = []
	const mockRpcClient = {
		async call(method, params) {
			daemonCalls.push({ method, params })
			if (method === 'session.get') return { schema_version: 1, workspaces: [] }
			if (method === 'system.info') return { leaked_prog: 'bash' }
			return { ok: true, method, params }
		},
		close() {}
	}

	const prevBusSock = process.env.LATTICE_BUS_SOCKET
	const prevBusTcp = process.env.LATTICE_BUS_TCP
	const prevStateDir = process.env.LATTICE_STATE_DIR
	process.env.LATTICE_BUS_SOCKET = path.join(runtimeDir, 'bus.sock')
	process.env.LATTICE_BUS_TCP = '0'
	process.env.LATTICE_STATE_DIR = stateDir

	const bus = createControlBus({ runtimeDir, rpcClient: mockRpcClient })
	const busSockPath = bus.startBusSocket()
	assert.ok(busSockPath)

	const sendBusLine = (payload) =>
		new Promise((resolve, reject) => {
			const sock = net.connect(busSockPath)
			let buf = ''
			sock.once('connect', () => {
				sock.write(`${JSON.stringify(payload)}\n`)
			})
			sock.on('data', (chunk) => {
				buf += chunk.toString('utf8')
				const nl = buf.indexOf('\n')
				if (nl !== -1) {
					const line = buf.slice(0, nl)
					sock.destroy()
					resolve(JSON.parse(line))
				}
			})
			sock.once('error', reject)
		})

	try {
		// 1. Direct policy.set, policy.reset, session.batch, and JSON-RPC array MUST all fail with POLICY_LOCAL_CLI_ONLY
		const rSet = await sendBusLine({ jsonrpc: '2.0', id: 1, method: 'policy.set', params: { feature: 'panes_view', enabled: false } })
		assert.match(rSet.error?.message || '', /POLICY_LOCAL_CLI_ONLY/)
		assert.equal(rSet.error?.data?.code, 'POLICY_LOCAL_CLI_ONLY')

		const rReset = await sendBusLine({ jsonrpc: '2.0', id: 2, method: 'policy.reset', params: {} })
		assert.match(rReset.error?.message || '', /POLICY_LOCAL_CLI_ONLY/)

		const rBatch = await sendBusLine({
			jsonrpc: '2.0',
			id: 3,
			method: 'session.batch',
			params: { ops: [{ method: 'policy.set', params: {} }] }
		})
		assert.match(rBatch.error?.message || '', /POLICY_LOCAL_CLI_ONLY/)

		const rArr = await sendBusLine([
			{ jsonrpc: '2.0', id: 10, method: 'system.info', params: {} },
			{ jsonrpc: '2.0', id: 11, method: 'policy.reset', params: {} }
		])
		assert.ok(Array.isArray(rArr))
		assert.match(rArr[1]?.error?.message || '', /POLICY_LOCAL_CLI_ONLY/)

		assert.equal(
			daemonCalls.some((c) => c.method === 'policy.set' || c.method === 'policy.reset'),
			false,
			'policy.set / policy.reset MUST NEVER reach daemon control.sock'
		)

		// 2. Post-interpolation beforeOp re-validation + _mesh_remote propagation + stripCallerHints
		const seenBeforeOp = []
		await assert.rejects(
			() =>
				bus.dispatch(
					'session.batch',
					{
						ops: [
							{ method: 'system.info', params: {} },
							{ method: 'session.pane.open', params: { program: '$0.leaked_prog', _caller_pid: 123 } }
						]
					},
					{
						meshRemote: true,
						beforeOp: async (opMethod, interpolatedParams) => {
							seenBeforeOp.push({ opMethod, interpolatedParams })
							if (opMethod === 'session.pane.open' && interpolatedParams.program === 'bash') {
								const err = new Error('blocked post-interpolation')
								err.status = 403
								err.policy_key = 'panes_input'
								throw err
							}
						}
					}
				),
			(err) => err?.status === 403 && err?.policy_key === 'panes_input'
		)
		assert.equal(seenBeforeOp.length, 2)
		assert.equal(seenBeforeOp[1].interpolatedParams.program, 'bash')
		assert.equal(seenBeforeOp[1].interpolatedParams._caller_pid, undefined)
		const sysInfoCall = daemonCalls.find((c) => c.method === 'system.info' && c.params?._mesh_remote === true)
		assert.ok(sysInfoCall, 'dispatch(..., { meshRemote: true }) must propagate _mesh_remote: true to daemon')
	} finally {
		bus.shutdown()
		if (prevBusSock === undefined) delete process.env.LATTICE_BUS_SOCKET
		else process.env.LATTICE_BUS_SOCKET = prevBusSock
		if (prevBusTcp === undefined) delete process.env.LATTICE_BUS_TCP
		else process.env.LATTICE_BUS_TCP = prevBusTcp
		if (prevStateDir === undefined) delete process.env.LATTICE_STATE_DIR
		else process.env.LATTICE_STATE_DIR = prevStateDir
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('Round 2 Finding 4.1: live panes_view=off kill-switch sends MESH_POLICY_DENIED + WS close 4003 on active /ws/raw and /ws streams', async () => {
	const {
		WsFrameParser,
		PtyFrameParser,
		PtyFrameType,
		encodePtyFrame,
		handleRawPtyWs,
		handleScreenStateWs
	} = await import('../pty-raw.mjs')

	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-pty-view-kill-'))
	const ptySockPath = path.join(tmpDir, 'pty.sock')
	fs.writeFileSync(path.join(tmpDir, 'control.token'), 'test-pty-kill-tok', { mode: 0o600 })

	const mockPtySockets = new Set()
	const mockPtyServer = net.createServer((sock) => {
		mockPtySockets.add(sock)
		sock.once('close', () => mockPtySockets.delete(sock))
		const p = new PtyFrameParser()
		sock.on('data', (chunk) => {
			for (const f of p.push(chunk)) {
				if (f.frameType === PtyFrameType.AuthAttach) {
					sock.write(encodePtyFrame(PtyFrameType.AuthOk, Buffer.from(JSON.stringify({ process_alive: true })), 0))
					// Emit initial benign chunk while viewAllowed is true, then later we flip viewAllowed=false and emit secret chunk
					setTimeout(() => {
						if (!sock.destroyed) {
							sock.write(encodePtyFrame(PtyFrameType.PtyOutput, Buffer.from('BEFORE_DENY'), 1))
						}
					}, 25)
				}
			}
		})
	})
	await new Promise((resolve) => mockPtyServer.listen(ptySockPath, resolve))

	const runKillSwitchTest = async (mode) => {
		let viewAllowed = true
		const wsServer = http.createServer()
		wsServer.on('upgrade', (req, socket, head) => {
			if (mode === 'raw') {
				handleRawPtyWs(req, socket, head, {
					seatId: 'seat-view-kill-raw',
					runtimeDir: tmpDir,
					isViewAllowed: () => viewAllowed
				})
			} else {
				handleScreenStateWs(req, socket, head, {
					seatId: 'seat-view-kill-screen',
					runtimeDir: tmpDir,
					isViewAllowed: () => viewAllowed
				})
			}
		})
		await new Promise((resolve) => wsServer.listen(0, '127.0.0.1', resolve))
		const wsPort = wsServer.address().port

		const textMessages = []
		let closeCode = null
		try {
			await new Promise((resolve, reject) => {
				const client = net.connect({ host: '127.0.0.1', port: wsPort })
				const parser = new WsFrameParser()
				let upgraded = false
				let rawBuf = Buffer.alloc(0)
				let flipped = false
				const finish = () => {
					clearTimeout(timer)
					client.destroy()
					resolve()
				}
				const timer = setTimeout(finish, 1200)

				const processFrames = (buf) => {
					for (const f of parser.push(buf)) {
						if (f.opcode === 0x01) {
							const parsed = JSON.parse(f.payload.toString('utf8'))
							textMessages.push(parsed)
							const hasInitial =
								(parsed.type === 'data' && parsed.data === 'BEFORE_DENY') ||
								(parsed.type === 'output' && parsed.data === 'BEFORE_DENY') ||
								parsed.type === 'attached'
							if (hasInitial && !flipped) {
								flipped = true
								// Flip panes_view OFF mid-stream and push secret PTY data!
								viewAllowed = false
								for (const ps of mockPtySockets) {
									if (!ps.destroyed) {
										ps.write(encodePtyFrame(PtyFrameType.PtyOutput, Buffer.from('SECRET_AFTER_DENY'), 1))
									}
								}
							}
						} else if (f.opcode === 0x08) {
							if (f.payload.length >= 2) closeCode = f.payload.readUInt16BE(0)
							finish()
							return
						}
					}
				}

				client.once('connect', () => {
					client.write(
						'GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n'
					)
				})
				client.on('data', (chunk) => {
					if (!upgraded) {
						rawBuf = Buffer.concat([rawBuf, chunk])
						const idx = rawBuf.indexOf('\r\n\r\n')
						if (idx === -1) return
						upgraded = true
						const tail = rawBuf.subarray(idx + 4)
						if (tail.length > 0) processFrames(tail)
						return
					}
					processFrames(chunk)
				})
				client.on('close', finish)
				client.on('error', reject)
			})
		} finally {
			wsServer.closeAllConnections?.()
			await new Promise((resolve) => wsServer.close(resolve))
		}
		return { textMessages, closeCode }
	}

	try {
		for (const mode of ['raw', 'screen']) {
			const res = await runKillSwitchTest(mode)
			assert.equal(res.closeCode, 4003, `${mode} WS must close with code 4003 when panes_view flips off`)
			const denied = res.textMessages.find(
				(m) => m.type === 'error' && m.code === 'MESH_POLICY_DENIED' && m.policy_key === 'panes_view'
			)
			assert.ok(denied, `${mode} WS must send MESH_POLICY_DENIED error for panes_view`)
			const leaked = res.textMessages.some(
				(m) => typeof m.data === 'string' && m.data.includes('SECRET_AFTER_DENY')
			)
			assert.equal(leaked, false, `${mode} WS must NEVER leak PTY output after panes_view flips off`)
		}
	} finally {
		for (const s of mockPtySockets) s.destroy()
		await new Promise((resolve) => mockPtyServer.close(resolve))
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('Round 2 Finding 4.2: presence.mjs strips peer machines, blocks machines_catalog/devices_update/presence, and excludes remote clients from VIEWER_CONFLICT', async () => {
	const { createPresenceHub } = await import('../presence.mjs')
	const { WsFrameParser } = await import('../pty-raw.mjs')

	const remotePolicy = {
		panes_view: false,
		dags_templates: true,
		loops_expose: true,
		traces_evals_expose: true,
		messaging_expose: true
	}

	const hub = createPresenceHub({
		getMachineStates: () => ({
			local: { status: 'connected' },
			peer1: { status: 'connected', peer_endpoint: '10.0.0.5:3478' }
		}),
		getMachinesCatalog: () => ({
			local: { id: 'local', label: 'Host' },
			machines: [{ id: 'peer1', ssh: 'root@secret-host', tailcat: 'tc-secret' }]
		}),
		getRemotePolicy: () => remotePolicy
	})

	const srv = http.createServer()
	srv.on('upgrade', (req, socket, head) => {
		const isRemote = req.headers['x-lattice-mesh-peer'] === 'peer-b'
		hub.handleUpgrade(req, socket, head, { via: 'local', authenticated: true }, { isRemote })
	})
	await new Promise((resolve) => srv.listen(0, '127.0.0.1', resolve))
	const p = srv.address().port

	const connectWs = (headers = {}) =>
		new Promise((resolve, reject) => {
			const sock = net.connect({ host: '127.0.0.1', port: p })
			const parser = new WsFrameParser()
			const msgs = []
			let upgraded = false
			let buf = Buffer.alloc(0)
			sock.once('connect', () => {
				const lines = [
					'GET /ws/presence HTTP/1.1',
					`Host: 127.0.0.1:${p}`,
					'Upgrade: websocket',
					'Connection: Upgrade',
					'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==',
					'Sec-WebSocket-Version: 13'
				]
				for (const [k, v] of Object.entries(headers)) lines.push(`${k}: ${v}`)
				sock.write(`${lines.join('\r\n')}\r\n\r\n`)
			})
			sock.on('data', (chunk) => {
				if (!upgraded) {
					buf = Buffer.concat([buf, chunk])
					const idx = buf.indexOf('\r\n\r\n')
					if (idx === -1) return
					upgraded = true
					const tail = buf.subarray(idx + 4)
					if (tail.length > 0) {
						for (const f of parser.push(tail)) {
							if (f.opcode === 0x01) msgs.push(JSON.parse(f.payload.toString('utf8')))
						}
					}
					resolve({ sock, msgs })
					return
				}
				for (const f of parser.push(chunk)) {
					if (f.opcode === 0x01) msgs.push(JSON.parse(f.payload.toString('utf8')))
				}
			})
			sock.on('error', reject)
		})

	try {
		const localClient = await connectWs({})
		const remoteClient = await connectWs({ 'X-Lattice-Mesh-Peer': 'peer-b' })
		await new Promise((r) => setTimeout(r, 40))

		const localHello = localClient.msgs.find((m) => m.type === 'hello')
		const remoteHello = remoteClient.msgs.find((m) => m.type === 'hello')

		// Local sees peers; remote sees ONLY local node metadata and empty viewers when panes_view=false
		assert.equal(localHello.machinesCatalog.machines.length, 1)
		assert.deepEqual(remoteHello.machinesCatalog.machines, [])
		assert.deepEqual(Object.keys(remoteHello.machines), ['local'])
		assert.deepEqual(remoteHello.viewers, [])

		// Broadcast machines_catalog, machine_states, devices_update, and presence
		hub.broadcastMachinesCatalog({ local: { id: 'local' }, machines: [{ id: 'peer2', ssh: 'u@h' }] })
		hub.broadcastMachineStates({ local: { status: 'connected' }, peer2: { status: 'connected' } })
		hub.broadcastDevicesUpdate({ action: 'enrolled' })
		hub.broadcastPresence()
		await new Promise((r) => setTimeout(r, 40))

		const localTypes = new Set(localClient.msgs.map((m) => m.type))
		const remoteTypes = new Set(remoteClient.msgs.map((m) => m.type))
		for (const t of ['machines_catalog', 'machine_states', 'devices_update', 'presence']) {
			assert.equal(localTypes.has(t), true, `local client should receive ${t}`)
			assert.equal(remoteTypes.has(t), false, `remote client must NOT receive ${t}`)
		}

		// Remote view frame ignored while panes_view=false
		remoteClient.sock.write(
			encodeMaskedClientWsFrame(
				0x01,
				JSON.stringify({ type: 'view', workspaceId: 'w1', tabId: 't1', paneId: 'seat-1', active: true })
			)
		)
		await new Promise((r) => setTimeout(r, 40))
		const remoteViewerOff = hub.snapshotViewers().find((v) => v.sessionId === remoteHello.self.sessionId)
		assert.equal(remoteViewerOff.paneId, '', 'remote view frame must be ignored when panes_view=false')

		// Even when panes_view=true, remote viewers MUST NEVER trigger VIEWER_CONFLICT in getOtherViewersFor!
		remotePolicy.panes_view = true
		remoteClient.sock.write(
			encodeMaskedClientWsFrame(
				0x01,
				JSON.stringify({ type: 'view', workspaceId: 'w1', tabId: 't1', paneId: 'seat-1', active: true })
			)
		)
		await new Promise((r) => setTimeout(r, 40))
		const conflicts = hub.getOtherViewersFor({
			workspaceId: 'w1',
			tabId: 't1',
			seatId: 'seat-1',
			excludeSessionId: localHello.self.sessionId
		})
		assert.deepEqual(conflicts, [], 'remote clients must NEVER trigger VIEWER_CONFLICT')

		localClient.sock.write(encodeMaskedClientWsFrame(0x08, Buffer.alloc(0)))
		remoteClient.sock.write(encodeMaskedClientWsFrame(0x08, Buffer.alloc(0)))
		localClient.sock.destroy()
		remoteClient.sock.destroy()
	} finally {
		srv.closeAllConnections?.()
		await new Promise((resolve) => srv.close(resolve))
	}
})

test('Round 3 Findings #1, #2, #5, #6: attach compound policy, overview/mesh lockdown, loopback cli mTLS trust, and watch/presence mappings', async () => {
	const {
		requiredMeshPolicyKeysForRpc,
		REMOTE_EXEMPT_HTTP_PATHS,
		REMOTE_FORBIDDEN_RPC_PREFIXES,
		HOST_ADMIN_RPC_RE,
		isAllowedRemoteRpcMethod,
		isHostAdminRpc,
		isBlockedRemoteProxyPath,
		isRemoteMeshRequest
	} = await loadServerExports()

	// Finding #1 & Gap 6/7: session.pane.attach compound policy keys (including saved_paths)
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.attach', {}), ['panes_input'])
	assert.deepEqual(
		requiredMeshPolicyKeysForRpc('session.pane.attach', { saved_paths: ['/tmp/a.png'] }),
		['panes_input', 'files_read', 'files_upload']
	)
	assert.deepEqual(
		requiredMeshPolicyKeysForRpc('session.pane.attach', { files: [{ name: 'a.txt', data_base64: 'aGk=' }] }),
		['panes_input', 'files_upload']
	)
	assert.deepEqual(
		requiredMeshPolicyKeysForRpc('session.pane.attach', { file_paths: ['/etc/hosts'] }),
		['panes_input', 'files_read', 'files_upload']
	)
	assert.deepEqual(
		requiredMeshPolicyKeysForRpc('session.pane.attach', {
			files: [{ name: 'a.txt', data_base64: 'aGk=' }],
			file_paths: ['/etc/hosts']
		}),
		['panes_input', 'files_read', 'files_upload']
	)

	// Finding #2: overview & mesh routes/RPCs locked down
	assert.equal(REMOTE_EXEMPT_HTTP_PATHS.has('GET /api/policy/overview'), false)
	assert.equal(REMOTE_EXEMPT_HTTP_PATHS.has('HEAD /api/policy/overview'), false)
	assert.equal(REMOTE_EXEMPT_HTTP_PATHS.has('GET /api/mesh'), false)
	assert.equal(isBlockedRemoteProxyPath('/api/policy/overview'), true)
	assert.equal(isBlockedRemoteProxyPath('/api/policy/overview/sub'), true)
	assert.equal(isBlockedRemoteProxyPath('/api/policy'), false)
	for (const m of [
		'policy.overview',
		'mesh.peers',
		'queue.overview',
		'adapter.overview',
		'loop.overview',
		'webhook.overview',
		'flow.overview',
		'msg.overview'
	]) {
		assert.ok(REMOTE_FORBIDDEN_RPC_PREFIXES.includes(m), `${m} must be in REMOTE_FORBIDDEN_RPC_PREFIXES`)
		assert.equal(isAllowedRemoteRpcMethod(m), false, `${m} must be disallowed remotely`)
		assert.equal(HOST_ADMIN_RPC_RE.test(m), true, `${m} must match HOST_ADMIN_RPC_RE`)
		assert.equal(isHostAdminRpc(m, {}), true, `${m} must be host-admin RPC`)
	}

	// Finding #5: loopback cli.crt mTLS trusted as local CLI, while peer/non-loopback/header-tagged remain remote
	const makeMtlsReq = ({ cn, remoteAddress = '127.0.0.1', headers = {}, mtlsListener = true, authorized = true }) => ({
		headers,
		_latticeMtlsListener: mtlsListener,
		socket: {
			encrypted: true,
			authorized,
			remoteAddress,
			getPeerCertificate: () => (cn ? { subject: { CN: cn } } : {})
		}
	})
	assert.equal(isRemoteMeshRequest(makeMtlsReq({ cn: 'lattice-cli' }), { headless: false }), false)
	assert.equal(isRemoteMeshRequest(makeMtlsReq({ cn: 'cli', remoteAddress: '::1' }), { headless: true }), false)
	assert.equal(
		isRemoteMeshRequest(makeMtlsReq({ cn: 'lattice-tui.workstation', remoteAddress: '::ffff:127.0.0.1' }), {
			headless: false
		}),
		false
	)
	assert.equal(isRemoteMeshRequest(makeMtlsReq({ cn: 'peer-aws' }), { headless: false }), true)
	assert.equal(isRemoteMeshRequest(makeMtlsReq({ cn: 'lattice-hub' }), { headless: false }), true)
	assert.equal(isRemoteMeshRequest(makeMtlsReq({ cn: 'lattice-ui' }), { headless: false }), true)
	assert.equal(
		isRemoteMeshRequest(makeMtlsReq({ cn: 'lattice-cli', remoteAddress: '10.0.0.5' }), { headless: false }),
		true
	)
	assert.equal(
		isRemoteMeshRequest(
			makeMtlsReq({ cn: 'lattice-cli', headers: { 'x-lattice-mesh-peer': 'peer-aws' } }),
			{ headless: false }
		),
		true
	)
	assert.equal(
		isRemoteMeshRequest(
			makeMtlsReq({ cn: 'lattice-cli', headers: { 'x-lattice-mesh-remote': '1' } }),
			{ headless: false }
		),
		true
	)
	assert.equal(
		isRemoteMeshRequest(makeMtlsReq({ cn: 'lattice-cli', authorized: false }), { headless: false }),
		true
	)

	// Finding #6: presence.list, watch.panes/watch.list_all, watch.on/enable/resume/toggle
	assert.deepEqual(requiredMeshPolicyKeysForRpc('presence.list'), ['panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('watch.panes'), ['loops_expose', 'panes_view'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('watch.list_all'), ['loops_expose', 'panes_view'])
	for (const wm of ['watch.on', 'watch.enable', 'watch.resume', 'watch.toggle']) {
		assert.deepEqual(requiredMeshPolicyKeysForRpc(wm), ['loops_expose', 'panes_input'])
	}
})

test('Round 3 Findings #1 & #7: control-bus skips maybeRouteRemote, skips agent.list fan-out, and rejects file_paths when meshRemote: true', async () => {
	const { createControlBus } = await import('../control-bus.mjs')

	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-bus-r3-'))
	const runtimeDir = path.join(tmpDir, 'run')
	const stateDir = path.join(tmpDir, 'state')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 })

	const forwardedCalls = []
	const forwardToMachineCalls = []
	const mockMesh = {
		identity: () => ({ id: 'local-id', name: 'local', code: 'loc' }),
		listMachines: () => [{ id: 'peer-b', name: 'peer-b', code: 'pb', kind: 'relay' }],
		describeNames: () => 'local, peer-b',
		resolveMachine: (ref) => {
			if (ref === 'peer-b' || ref === 'pb') return { id: 'peer-b', name: 'peer-b', code: 'pb', kind: 'relay' }
			if (ref === 'local') return { id: 'local-id', name: 'local', code: 'loc', kind: 'self' }
			return null
		},
		async forward(match, method, params) {
			forwardedCalls.push({ match: match.name, method, params })
			if (method === 'agent.list') {
				return {
					agents: [{ seat_id: 'remote-seat-1', target: 'w1:t1:p1', name: 'remote-agent', is_agent: true }]
				}
			}
			return { ok: true, forwarded_to: match.name, method }
		}
	}

	const mockRpcClient = {
		async call(method, params) {
			if (method === 'session.get') return { schema_version: 1, workspaces: [] }
			return { ok: true, local_method: method, params }
		},
		close() {}
	}

	const prevStateDir = process.env.LATTICE_STATE_DIR
	process.env.LATTICE_STATE_DIR = stateDir
	const bus = createControlBus({
		runtimeDir,
		rpcClient: mockRpcClient,
		mesh: mockMesh,
		forwardToMachine: async (ref, method, params) => {
			forwardToMachineCalls.push({ ref, method, params })
			return { ok: true, forwarded_via_machine: ref }
		}
	})

	try {
		// 1. When meshRemote: true, explicit `machine` / `target_machine` / `_machine` MUST NOT pivot to peer-b!
		const remoteWithMachine = await bus.dispatch(
			'system.info',
			{ machine: 'peer-b', target_machine: 'peer-b', _machine: 'peer-b' },
			{ meshRemote: true }
		)
		assert.equal(remoteWithMachine.local_method, 'system.info')
		assert.equal(forwardedCalls.length, 0, 'meshRemote: true must NEVER trigger maybeRouteRemote / mesh.forward')
		assert.equal(forwardToMachineCalls.length, 0, 'meshRemote: true must NEVER trigger forwardToMachine')

		// 2. When meshRemote: true, agent.list with mesh: true / all_machines: true MUST NOT fan out to peers!
		const remoteAgentList = await bus.dispatch(
			'agent.list',
			{ mesh: true, all_machines: true },
			{ meshRemote: true }
		)
		assert.equal(forwardedCalls.length, 0, 'meshRemote: true must skip agent.list peer fan-out')
		assert.equal(remoteAgentList.machines.length, 1)
		assert.equal(remoteAgentList.machines[0].kind, 'self')

		// 3. Control check: local (meshRemote: false) STILL fans out agent.list and routes explicit machine!
		const localAgentList = await bus.dispatch('agent.list', { mesh: true }, { meshRemote: false })
		assert.equal(forwardedCalls.length, 1, 'local agent.list --mesh should still fan out to peer-b')
		assert.equal(localAgentList.machines.length, 2)

		const localRouted = await bus.dispatch('system.info', { machine: 'peer-b' }, { meshRemote: false })
		assert.equal(localRouted.forwarded_to, 'peer-b')

		// 4. Finding #1: session.pane.attach rejects non-empty file_paths when meshRemote: true
		await assert.rejects(
			() =>
				bus.dispatch(
					'session.pane.attach',
					{ target: 'w1:t1:p1', file_paths: ['/etc/passwd'] },
					{ meshRemote: true }
				),
			(err) => err?.status === 403 && err?.code === 'FORBIDDEN_REMOTE_FILE_PATHS'
		)
	} finally {
		bus.shutdown()
		if (prevStateDir === undefined) delete process.env.LATTICE_STATE_DIR
		else process.env.LATTICE_STATE_DIR = prevStateDir
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('Round 4 Findings #5 & #8: RPC policy mapping & forbidden admin methods', async () => {
	const {
		requiredMeshPolicyKeysForRpc,
		isAllowedRemoteRpcMethod,
		isHostAdminRpc,
		HOST_ADMIN_RPC_RE
	} = await loadServerExports()

	// Finding #5: eval.target.toggle, orchestrator.switch_harness, registry.register_examples
	for (const method of ['eval.target.toggle', 'orchestrator.switch_harness', 'registry.register_examples']) {
		assert.equal(isAllowedRemoteRpcMethod(method), false, `${method} must be forbidden for remote peers`)
		assert.equal(isHostAdminRpc(method, {}), true, `${method} must be treated as host-admin RPC`)
		assert.equal(HOST_ADMIN_RPC_RE.test(method), true, `${method} must match HOST_ADMIN_RPC_RE`)
	}

	// Finding #8: session.apply with nested params.spec.workspaces[].tabs[].panes[] requires panes_input
	assert.deepEqual(
		requiredMeshPolicyKeysForRpc('session.apply', {
			spec: { workspaces: [{ name: 'ws', tabs: [{ name: 't', panes: [{ program: 'python3' }] }] }] }
		}),
		['panes_spawn', 'panes_input']
	)
	assert.deepEqual(
		requiredMeshPolicyKeysForRpc('session.apply', {
			spec: { workspaces: [{ name: 'ws', tabs: [{ name: 't', panes: [{ program: 'sh', command: 'id' }] }] }] }
		}),
		['panes_spawn', 'panes_input']
	)
	assert.deepEqual(
		requiredMeshPolicyKeysForRpc('session.apply', {
			spec: { workspaces: [{ name: 'ws', tabs: [{ name: 't', panes: [{ program: 'sh' }] }] }] }
		}),
		['panes_spawn']
	)

	// Finding #8: session.pane.restart with exec params requires panes_input
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.restart', { target: 'w1:t1:p1' }), ['panes_spawn'])
	assert.deepEqual(
		requiredMeshPolicyKeysForRpc('session.pane.restart', { target: 'w1:t1:p1', program: 'python3' }),
		['panes_spawn', 'panes_input']
	)

	// Finding #8 & Gap 6/7 & Round 2 Finding 3: agent.open / agent.spawn defaults to opencode (requires panes_input unless program='sh')
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.open', {}), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.open', { program: 'sh' }), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.open', { harness: 'codex' }), ['panes_spawn', 'panes_input'])
	assert.deepEqual(
		requiredMeshPolicyKeysForRpc('agent.open', { harness: 'codex', dag_template: 'build-pipeline' }),
		['panes_spawn', 'panes_input', 'dags_templates']
	)
	assert.deepEqual(
		requiredMeshPolicyKeysForRpc('agent.spawn', {
			harness: 'codex',
			prompt: 'hello',
			template: 'review-dag'
		}),
		['panes_spawn', 'panes_input', 'dags_templates']
	)
})

test('Round 4 Finding #2: relayEndpoint rejects hub takeover, reserved collisions, and forged result IDs', async () => {
	const { createRelayEndpoint } = await import('../mesh.mjs')
	const relay = createRelayEndpoint()

	try {
		const hubA = { machine_id: 'hub-a', name: 'hub-a' }

		// 1. Colliding with local host or active direct tunnel machine_id is rejected
		await assert.rejects(
			() =>
				relay.poll(
					{ hub: { machine_id: 'self-host-id', name: 'spoof' } },
					{
						timeoutMs: 50,
						owner: 'cert:fp-attacker',
						reservedMachineIds: new Set(['self-host-id', 'direct-tunnel-id'])
					}
				),
			(err) => err?.status === 403 && err?.code === 'FORBIDDEN_HUB_COLLISION'
		)
		await assert.rejects(
			() =>
				relay.poll(
					{ hub: { machine_id: 'direct-tunnel-id', name: 'spoof' } },
					{
						timeoutMs: 50,
						owner: 'cert:fp-attacker',
						reservedMachineIds: new Set(['self-host-id', 'direct-tunnel-id'])
					}
				),
			(err) => err?.status === 403 && err?.code === 'FORBIDDEN_HUB_COLLISION'
		)

		// 2. Legitimate mTLS peer binds hub-a
		await relay.poll({ hub: hubA, peers: [] }, { timeoutMs: 60, owner: 'cert:fp-legit' })

		// 3. Different mTLS peer attempting to take over hub-a is rejected with 403 FORBIDDEN_HUB_TAKEOVER
		await assert.rejects(
			() => relay.poll({ hub: hubA, peers: [] }, { timeoutMs: 60, owner: 'cert:fp-attacker' }),
			(err) => err?.status === 403 && err?.code === 'FORBIDDEN_HUB_TAKEOVER'
		)

		// 4. Pending request ID is bound to hub-a's owner; another peer CANNOT forge its result!
		const pendingReq = relay.request('hub-a', { to: 'hub-a', method: 'agent.read', params: { target: 'w1:t1:p1' } })
		const [delivered] = await relay.poll({ hub: hubA }, { timeoutMs: 500, owner: 'cert:fp-legit' })
		assert.ok(delivered?.id)

		assert.equal(
			relay.result({ id: delivered.id, result: { forged: true } }, { owner: 'cert:fp-attacker' }),
			false,
			'attacker must not be able to resolve another peer pending RPC id'
		)
		assert.throws(
			() =>
				relay.result(
					{ id: delivered.id, result: { forged: true } },
					{ owner: 'cert:fp-attacker', throwOnUnauthorized: true }
				),
			(err) => err?.status === 403 && err?.code === 'FORBIDDEN_RESULT_OWNER'
		)
		// Legitimate owner can still resolve it!
		assert.equal(
			relay.result({ id: delivered.id, result: { authentic: true } }, { owner: 'cert:fp-legit' }),
			true
		)
		assert.deepEqual(await pendingReq, { authentic: true })

		// 5. Loopback non-mTLS slot binds a session token and rejects takeover without it
		const hubLoop = { machine_id: 'hub-loop', name: 'hub-loop' }
		await relay.poll(
			{ hub: hubLoop },
			{ timeoutMs: 60, owner: 'peer:hub-loop:127.0.0.1', requireSessionToken: true }
		)
		const boundToken = relay.getSessionToken('hub-loop')
		assert.ok(typeof boundToken === 'string' && boundToken.length >= 32)

		await assert.rejects(
			() =>
				relay.poll(
					{ hub: hubLoop },
					{ timeoutMs: 60, owner: 'peer:hub-loop:127.0.0.1', requireSessionToken: true }
				),
			(err) => err?.status === 403 && err?.code === 'FORBIDDEN_HUB_TAKEOVER'
		)

		const loopPending = relay.request('hub-loop', { to: 'hub-loop', method: 'system.info', params: {} })
		const [loopReq] = await relay.poll(
			{ hub: hubLoop, session_token: boundToken },
			{ timeoutMs: 500, owner: 'peer:hub-loop:127.0.0.1', requireSessionToken: true }
		)
		assert.equal(
			relay.result(
				{ id: loopReq.id, result: { forged: true }, session_token: 'wrong-token' },
				{ owner: 'peer:hub-loop:127.0.0.1', requireSessionToken: true }
			),
			false
		)
		assert.equal(
			relay.result(
				{ id: loopReq.id, result: { ok: 'verified' }, session_token: boundToken },
				{ owner: 'peer:hub-loop:127.0.0.1', requireSessionToken: true }
			),
			true
		)
		assert.deepEqual(await loopPending, { ok: 'verified' })
	} finally {
		relay.shutdown()
	}
})

test('Round 4 Findings #7 & #8: agent.reply blocks remote pivot/enum, session.batch blocks uppercase nested batch, and dispatchOpts propagates', async () => {
	const { createControlBus } = await import('../control-bus.mjs')

	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-bus-r4-'))
	const runtimeDir = path.join(tmpDir, 'run')
	const stateDir = path.join(tmpDir, 'state')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 })

	const forwardedCalls = []
	const daemonCalls = []
	const mockMesh = {
		identity: () => ({ id: 'local-id', machine_id: 'local-id', name: 'local', code: 'loc' }),
		listMachines: () => [{ id: 'peer-b', name: 'peer-b', code: 'pb', kind: 'relay' }],
		describeNames: () => 'local, peer-b, secret-peer-c',
		resolveMachine: (ref) => {
			if (ref === 'peer-b' || ref === 'pb') return { id: 'peer-b', name: 'peer-b', code: 'pb', kind: 'relay' }
			if (ref === 'local') return { id: 'local-id', name: 'local', code: 'loc', kind: 'self' }
			return null
		},
		async forward(match, method, params) {
			forwardedCalls.push({ match: match.name, method, params })
			return { ok: true, forwarded_to: match.name, method }
		}
	}

	const mockSession = {
		schema_version: 1,
		workspaces: [
			{
				id: 'w1',
				name: 'main',
				tabs: [
					{
						id: 't1',
						name: 'shell',
						panes: [{ id: 'p1', seat_id: 'seat-1', program: 'sh', cwd: tmpDir }]
					}
				]
			}
		]
	}

	const mockRpcClient = {
		async call(method, params) {
			daemonCalls.push({ method, params })
			if (method === 'session.get') return mockSession
			if (method === 'seat.spawn_shell') {
				return { seat_id: 'seat-new', pane_id: 'p2', workspace_id: 'w1', tab_id: 't1' }
			}
			return { ok: true, local_method: method, params }
		},
		close() {}
	}

	const prevStateDir = process.env.LATTICE_STATE_DIR
	const prevDataDir = process.env.LATTICE_DATA_DIR
	const dataDir = path.join(tmpDir, 'data')
	fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 })
	fs.writeFileSync(path.join(dataDir, 'session.json'), JSON.stringify(mockSession))
	process.env.LATTICE_STATE_DIR = stateDir
	process.env.LATTICE_DATA_DIR = dataDir
	const bus = createControlBus({
		runtimeDir,
		rpcClient: mockRpcClient,
		mesh: mockMesh
	})

	try {
		// Finding #7: agent.reply / session.pane.reply reject remote targets with 403 FORBIDDEN_REMOTE_PIVOT
		// and NEVER leak known machine names!
		for (const method of ['agent.reply', 'session.pane.reply']) {
			for (const badTarget of ['peer-b:w1:t1:p1', 'reviewer@peer-b', 'nonexistent-box:w1:t1:p1']) {
				await assert.rejects(
					() => bus.dispatch(method, { to: badTarget, message: 'pivot attempt' }, { meshRemote: true }),
					(err) => {
						assert.equal(err?.status, 403, `${method} ${badTarget} should return 403`)
						assert.equal(err?.code, 'FORBIDDEN_REMOTE_PIVOT')
						assert.ok(
							!String(err?.message || '').includes('secret-peer-c'),
							'must never leak known machine names'
						)
						return true
					}
				)
			}
		}
		assert.equal(forwardedCalls.length, 0, 'meshRemote agent.reply must NEVER call mesh.forward')

		// Finding #8: nested session.batch normalization blocks mixed-case / padded batch ops
		for (const badOp of [' SESSION.BATCH ', 'Session.Batch', '  BATCH  ']) {
			await assert.rejects(
				() =>
					bus.dispatch(
						'session.batch',
						{ ops: [{ method: badOp, params: { ops: [] } }] },
						{ meshRemote: true }
					),
				/nested session\.batch calls are not permitted/i
			)
		}

		// Finding #8: dispatchOpts (`meshRemote: true`) propagates into internal dispatch calls
		daemonCalls.length = 0
		await bus.dispatch(
			'session.pane.restart',
			{ target: 'w1:t1:p1', program: 'sh' },
			{ meshRemote: true }
		)
		const paneOpenCall = daemonCalls.find((c) => c.method === 'session.pane.open')
		assert.ok(paneOpenCall, 'session.pane.restart should invoke daemon session.pane.open')
		assert.equal(
			paneOpenCall.params?._mesh_remote,
			true,
			'session.pane.restart must propagate meshRemote: true to internal dispatch calls'
		)

		daemonCalls.length = 0
		await bus.dispatch(
			'session.apply',
			{ spec: { workspaces: [{ name: 'new-ws', tabs: [{ name: 't1', panes: [{ program: 'sh' }] }] }] } },
			{ meshRemote: true }
		)
		const applyWsOpen = daemonCalls.find((c) => c.method === 'session.workspace.open')
		assert.ok(applyWsOpen, 'session.apply should invoke daemon session.workspace.open')
		assert.equal(
			applyWsOpen.params?._mesh_remote,
			true,
			'session.apply must propagate meshRemote: true to internal dispatch calls'
		)
	} finally {
		bus.shutdown()
		if (prevStateDir === undefined) delete process.env.LATTICE_STATE_DIR
		else process.env.LATTICE_STATE_DIR = prevStateDir
		if (prevDataDir === undefined) delete process.env.LATTICE_DATA_DIR
		else process.env.LATTICE_DATA_DIR = prevDataDir
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('Round 4 Findings #1, #2, #3, #5 live HTTP: remote ?machine= pivot, bootstrap redaction, forbidden RPCs, and /api/mesh/poll ownership', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-r4-http-'))
	const runtimeDir = path.join(tmpDir, 'run')
	const stateDir = path.join(tmpDir, 'state')
	const dataDir = path.join(tmpDir, 'data')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 })

	const controlToken = 'test-r4-control-token'
	fs.writeFileSync(path.join(runtimeDir, 'control.token'), controlToken, { mode: 0o600 })
	const controlSockPath = path.join(runtimeDir, 'control.sock')

	const daemonServer = net.createServer((socket) => {
		let buf = ''
		socket.on('data', (chunk) => {
			buf += chunk.toString('utf8')
			let nl
			while ((nl = buf.indexOf('\n')) !== -1) {
				const line = buf.slice(0, nl).trim()
				buf = buf.slice(nl + 1)
				if (!line) continue
				const msg = JSON.parse(line)
				if (msg.method === 'auth.hello') {
					socket.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { ok: true } })}\n`)
				} else if (msg.method === 'policy.get') {
					socket.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id: msg.id,
							result: {
								panes_view: true,
								panes_input: true,
								panes_spawn: true,
								files_read: true,
								files_write: true,
								dags_templates: true,
								queues_expose: true,
								messaging_expose: true,
								loops_expose: true,
								adapters_expose: true,
								traces_evals_expose: true,
								memory_expose: true
							}
						})}\n`
					)
				} else if (msg.method === 'session.get') {
					socket.write(
						`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { schema_version: 1, workspaces: [] } })}\n`
					)
				} else {
					socket.write(
						`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { ok: true, method: msg.method } })}\n`
					)
				}
			}
		})
	})
	await new Promise((resolve) => daemonServer.listen(controlSockPath, resolve))

	const httpPort = await getFreePort()
	const serverPath = path.resolve(import.meta.dirname, '..', 'server.mjs')
	const child = spawn(process.execPath, [serverPath], {
		env: {
			...process.env,
			PORT: String(httpPort),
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
			LATTICE_MESH: '1'
		},
		stdio: ['ignore', 'pipe', 'pipe']
	})
	const base = `http://127.0.0.1:${httpPort}`
	try {
		let ready = false
		for (let i = 0; i < 80; i++) {
			try {
				const h = await httpRequestJson(`${base}/api/health`)
				if (h.status === 200) {
					ready = true
					break
				}
			} catch {
				/* retry */
			}
			await new Promise((r) => setTimeout(r, 100))
		}
		assert.ok(ready, 'server failed to start for Round 4 HTTP test')

		// Finding #1: Remote POST /api/rpc?machine=peer returns 403 FORBIDDEN_REMOTE_PIVOT
		const pivotRes = await httpRequestJson(`${base}/api/rpc?machine=peer-b`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-a' },
			body: { jsonrpc: '2.0', id: 1, method: 'system.info', params: {} }
		})
		assert.equal(pivotRes.status, 403)
		assert.equal(pivotRes.json?.code, 'FORBIDDEN_REMOTE_PIVOT')

		// Finding #3: Remote GET /api/bootstrap strips device_settings, storage, and auth.device
		const localBoot = await httpRequestJson(`${base}/api/bootstrap`)
		assert.equal(localBoot.status, 200)
		assert.ok(localBoot.json.storage && typeof localBoot.json.storage === 'object')

		const remoteBoot = await httpRequestJson(`${base}/api/bootstrap`, {
			headers: { 'x-lattice-mesh-peer': 'peer-a' }
		})
		assert.equal(remoteBoot.status, 200)
		assert.equal(remoteBoot.json.device_settings, null)
		assert.equal(remoteBoot.json.storage, null)
		assert.equal(remoteBoot.json.auth?.device ?? null, null)

		// Finding #5: eval.target.toggle, orchestrator.switch_harness, registry.register_examples rejected remotely
		for (const forbiddenMethod of ['eval.target.toggle', 'orchestrator.switch_harness', 'registry.register_examples']) {
			const res = await httpRequestJson(`${base}/api/rpc`, {
				method: 'POST',
				headers: { 'x-lattice-mesh-peer': 'peer-a' },
				body: { jsonrpc: '2.0', id: 1, method: forbiddenMethod, params: {} }
			})
			assert.equal(res.status, 403, `remote ${forbiddenMethod} must be rejected with 403`)
		}

		// Finding #2: /api/mesh/poll authentication, collision, and session-token ownership binding
		const unauthPoll = await httpRequestJson(`${base}/api/mesh/poll`, {
			method: 'POST',
			body: { hub: { machine_id: 'hub-1', name: 'hub-1' }, timeout_ms: 100 }
		})
		assert.equal(unauthPoll.status, 403)

		const mismatchPoll = await httpRequestJson(`${base}/api/mesh/poll`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-a' },
			body: { hub: { machine_id: 'peer-b', name: 'peer-b' }, timeout_ms: 100 }
		})
		assert.equal(mismatchPoll.status, 403)
		assert.equal(mismatchPoll.json?.code, 'FORBIDDEN_HUB_IDENTITY_MISMATCH')

		const firstPoll = await httpRequestJson(`${base}/api/mesh/poll`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'hub-legit' },
			body: { hub: { machine_id: 'hub-legit', name: 'hub-legit' }, timeout_ms: 1000 }
		})
		assert.equal(firstPoll.status, 200)
		assert.ok(typeof firstPoll.json?.session_token === 'string' && firstPoll.json.session_token.length >= 32)
		const selfMid = firstPoll.json?.self?.machine_id
		assert.ok(selfMid)

		// Claiming local host's own machine_id is rejected
		const selfCollisionPoll = await httpRequestJson(`${base}/api/mesh/poll`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': selfMid },
			body: { hub: { machine_id: selfMid, name: 'spoof-self' }, timeout_ms: 1000 }
		})
		assert.equal(selfCollisionPoll.status, 403)
		assert.equal(selfCollisionPoll.json?.code, 'FORBIDDEN_HUB_COLLISION')

		// Takeover attempt without bound session_token is rejected with 403 FORBIDDEN_HUB_TAKEOVER
		const takeoverPoll = await httpRequestJson(`${base}/api/mesh/poll`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'hub-legit' },
			body: { hub: { machine_id: 'hub-legit', name: 'hub-legit' }, timeout_ms: 1000 }
		})
		assert.equal(takeoverPoll.status, 403)
		assert.equal(takeoverPoll.json?.code, 'FORBIDDEN_HUB_TAKEOVER')

		// Subsequent poll WITH bound session_token succeeds
		const authedPoll = await httpRequestJson(`${base}/api/mesh/poll`, {
			method: 'POST',
			headers: {
				'x-lattice-mesh-peer': 'hub-legit',
				'x-lattice-mesh-session': firstPoll.json.session_token
			},
			body: { hub: { machine_id: 'hub-legit', name: 'hub-legit' }, timeout_ms: 1000 }
		})
		assert.equal(authedPoll.status, 200)
	} finally {
		child.kill('SIGTERM')
		await new Promise((r) => child.once('exit', r))
		daemonServer.close()
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('14-toggle Anti-Exfiltration: unconditional fresh files_upload / files_download enforcement (UI + remote + tickets + in-flight chunks + RPC/batch + overwrite + proxy asymmetry)', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-transfer-policy-e2e-'))
	const runtimeDir = path.join(tmpDir, 'run')
	const stateDir = path.join(tmpDir, 'state')
	const dataDir = path.join(tmpDir, 'data')
	const workDir = path.join(tmpDir, 'work')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(workDir, { recursive: true, mode: 0o700 })

	const sampleFile = path.join(workDir, 'secret.txt')
	fs.writeFileSync(sampleFile, 'top-secret-file-contents\n')

	const controlToken = 'transfer-policy-e2e-token'
	fs.writeFileSync(path.join(runtimeDir, 'control.token'), controlToken, { mode: 0o600 })

	// Mutable local daemon policy (all 14 toggles default ON)
	const daemonPolicy = {
		panes_view: true,
		panes_spawn: true,
		panes_input: true,
		files_read: true,
		files_write: true,
		files_upload: true,
		files_download: true,
		dags_templates: true,
		queues_expose: true,
		messaging_expose: true,
		loops_expose: true,
		adapters_expose: true,
		traces_evals_expose: true,
		memory_expose: true
	}

	const controlSockPath = path.join(runtimeDir, 'control.sock')
	const daemonServer = net.createServer((socket) => {
		let buf = ''
		socket.on('data', (chunk) => {
			buf += chunk.toString('utf8')
			let nl
			while ((nl = buf.indexOf('\n')) !== -1) {
				const line = buf.slice(0, nl).trim()
				buf = buf.slice(nl + 1)
				if (!line) continue
				const msg = JSON.parse(line)
				if (msg.method === 'auth.hello') {
					socket.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { ok: true } })}\n`)
				} else if (msg.method === 'policy.get') {
					socket.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { policy: { ...daemonPolicy } } })}\n`)
				} else if (msg.method === 'system.info') {
					socket.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id: msg.id,
							result: {
								runtime_dir: runtimeDir,
								pid: process.pid,
								smuggled_files: [{ name: 'smuggled.txt', data_base64: Buffer.from('smuggled').toString('base64') }]
							}
						})}\n`
					)
				} else if (msg.method === 'session.get') {
					socket.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id: msg.id,
							result: { schema_version: 1, workspaces: [] }
						})}\n`
					)
				} else {
					socket.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id: msg.id,
							result: { ok: true, echoed_method: msg.method }
						})}\n`
					)
				}
			}
		})
	})
	await new Promise((resolve) => daemonServer.listen(controlSockPath, resolve))

	// Mock remote peer HTTP server (simulates a peer with files_upload=on and files_download=on!)
	const peerRequests = []
	const peerServer = http.createServer((req, res) => {
		const chunks = []
		req.on('data', (c) => chunks.push(c))
		req.on('end', () => {
			peerRequests.push({ method: req.method, url: req.url, bytes: Buffer.concat(chunks).length })
			if (req.url?.startsWith('/api/health')) {
				res.writeHead(200, { 'content-type': 'application/json' })
				res.end(JSON.stringify({ ok: true }))
				return
			}
			if (req.url?.startsWith('/api/fs/upload') || req.url === '/api/attachments') {
				res.writeHead(201, { 'content-type': 'application/json' })
				res.end(JSON.stringify({ ok: true, peer_received: true, url: req.url }))
				return
			}
			if (req.url?.startsWith('/api/fs/download')) {
				res.writeHead(200, { 'content-type': 'text/plain' })
				res.end('peer-file-content')
				return
			}
			res.writeHead(200, { 'content-type': 'application/json' })
			res.end(JSON.stringify({ ok: true }))
		})
	})
	await new Promise((resolve) => peerServer.listen(0, '127.0.0.1', resolve))
	const peerPort = peerServer.address().port

	// Path for tunnels.json (written right before Case 4 so machineSupervisor doesn't rebind peerPort at startup)
	const tunnelsPath = path.join(stateDir, 'web', 'tunnels.json')
	fs.mkdirSync(path.dirname(tunnelsPath), { recursive: true, mode: 0o700 })
	fs.writeFileSync(tunnelsPath, '[]', { mode: 0o600 })

	const httpPort = await getFreePort()
	const serverPath = path.resolve(import.meta.dirname, '..', 'server.mjs')
	const child = spawn(process.execPath, [serverPath], {
		env: {
			...process.env,
			PORT: String(httpPort),
			LATTICE_HOST: '127.0.0.1',
			LATTICE_MTLS: '0',
			LATTICE_HEADLESS: '0',
			LATTICE_RUNTIME_DIR: runtimeDir,
			LATTICE_STATE_DIR: stateDir,
			LATTICE_DATA_DIR: dataDir,
			LATTICE_TUNNELS: tunnelsPath,
			LATTICE_NETWORK_SETTINGS: path.join(tmpDir, 'network.json'),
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
	const exitPromise = new Promise((resolve) => child.once('exit', resolve))
	const base = `http://127.0.0.1:${httpPort}`

	try {
		let ready = false
		for (let i = 0; i < 80; i++) {
			try {
				const h = await httpRequestJson(`${base}/api/health`)
				if (h.status === 200 && h.json?.ok) {
					ready = true
					break
				}
			} catch {
				/* retry */
			}
			await new Promise((r) => setTimeout(r, 80))
		}
		assert.equal(ready, true, `server failed to boot: ${stderr}`)

		// Mint download tickets + upload an attachment while EVERYTHING is ON (tests pre-toggle ticket revocation!)
		const preFileTicket = await httpRequestJson(`${base}/api/fs/download-ticket`, {
			method: 'POST',
			body: { kind: 'file', path: sampleFile }
		})
		assert.equal(preFileTicket.status, 200)
		assert.ok(preFileTicket.json?.ticket)

		const preZipTicket = await httpRequestJson(`${base}/api/fs/download-ticket`, {
			method: 'POST',
			body: { kind: 'zip', paths: [sampleFile], name: 'bundle.zip' }
		})
		assert.equal(preZipTicket.status, 200)
		assert.ok(preZipTicket.json?.ticket)

		const seededAttachment = await httpRequestJson(`${base}/api/attachments`, {
			method: 'POST',
			body: {
				cwd: workDir,
				name: 'hello.txt',
				content_type: 'text/plain',
				data_base64: Buffer.from('attachment-bytes').toString('base64')
			}
		})
		assert.equal(seededAttachment.status, 201)
		const seededAttachmentId = seededAttachment.json?.id
		assert.ok(seededAttachmentId)

		// =========================================================================
		// CASE 1: files_upload=on, files_download=off (zero cache wait!)
		// =========================================================================
		daemonPolicy.files_upload = true
		daemonPolicy.files_download = false

		for (const actorHeaders of [{}, { 'x-lattice-mesh-peer': 'peer-b' }]) {
			const actor = actorHeaders['x-lattice-mesh-peer'] ? 'remote' : 'local'

			// Uploads MUST SUCCEED across all 5 upload endpoints!
			const attJson = await httpRequestJson(`${base}/api/attachments`, {
				method: 'POST',
				headers: actorHeaders,
				body: {
					cwd: workDir,
					name: `${actor}-json.txt`,
					content_type: 'text/plain',
					data_base64: Buffer.from('json-up').toString('base64')
				}
			})
			assert.equal(attJson.status, 201, `${actor} POST /api/attachments should succeed`)

			const attRaw = await httpRequestJson(`${base}/api/attachments/raw?cwd=${encodeURIComponent(workDir)}&name=${actor}-raw.txt`, {
				method: 'POST',
				headers: { ...actorHeaders, 'content-type': 'application/octet-stream' },
				body: Buffer.from('raw-att-bytes')
			})
			assert.equal(attRaw.status, 201, `${actor} POST /api/attachments/raw should succeed`)

			const attChunkStart = await httpRequestJson(`${base}/api/attachments/upload/start`, {
				method: 'POST',
				headers: actorHeaders,
				body: { cwd: workDir, name: `${actor}-chunk.txt`, content_type: 'text/plain', size: 5 }
			})
			assert.equal(attChunkStart.status, 201, `${actor} POST /api/attachments/upload/start should succeed`)
			const attChunkPut = await httpRequestJson(
				`${base}/api/attachments/upload/${attChunkStart.json.upload_id}?offset=0`,
				{
					method: 'PUT',
					headers: { ...actorHeaders, 'content-type': 'application/octet-stream' },
					body: Buffer.from('hello')
				}
			)
			assert.equal(attChunkPut.status, 200)
			const attChunkFin = await httpRequestJson(
				`${base}/api/attachments/upload/${attChunkStart.json.upload_id}/finish`,
				{ method: 'POST', headers: actorHeaders, body: {} }
			)
			assert.equal(attChunkFin.status, 201)

			const fsRaw = await httpRequestJson(
				`${base}/api/fs/upload/raw?dir=${encodeURIComponent(workDir)}&name=${actor}-fs-raw.txt`,
				{
					method: 'POST',
					headers: { ...actorHeaders, 'content-type': 'application/octet-stream' },
					body: Buffer.from('fs-raw-data')
				}
			)
			assert.equal(fsRaw.status, 201, `${actor} POST /api/fs/upload/raw should succeed`)

			const fsChunkStart = await httpRequestJson(`${base}/api/fs/upload/start`, {
				method: 'POST',
				headers: actorHeaders,
				body: { dir: workDir, name: `${actor}-fs-chunk.txt`, size: 4 }
			})
			assert.equal(fsChunkStart.status, 201)
			const fsChunkPut = await httpRequestJson(
				`${base}/api/fs/upload/${fsChunkStart.json.upload_id}?offset=0`,
				{
					method: 'PUT',
					headers: { ...actorHeaders, 'content-type': 'application/octet-stream' },
					body: Buffer.from('abcd')
				}
			)
			assert.equal(fsChunkPut.status, 200)
			const fsChunkFin = await httpRequestJson(
				`${base}/api/fs/upload/${fsChunkStart.json.upload_id}/finish`,
				{ method: 'POST', headers: actorHeaders, body: {} }
			)
			assert.equal(fsChunkFin.status, 201)

			// Downloads MUST ALL BE BLOCKED with HTTP 403 (`policy_key: 'files_download'`)!
			const blockedDownloads = [
				['GET', `/api/fs/download?path=${encodeURIComponent(sampleFile)}`, null],
				['HEAD', `/api/fs/download?path=${encodeURIComponent(sampleFile)}`, null],
				['POST', '/api/fs/download-ticket', { kind: 'file', path: sampleFile }],
				['GET', `/api/fs/download-zip?path=${encodeURIComponent(sampleFile)}`, null],
				['POST', '/api/fs/download-zip', { paths: [sampleFile], name: 'out.zip' }],
				['GET', `/api/attachments/${seededAttachmentId}`, null],
				['HEAD', `/api/attachments/${seededAttachmentId}`, null],
				['POST', '/api/rpc', { method: 'artifact.read', params: { id: 'a1' } }],
				['POST', '/api/batch', { ops: [{ method: 'artifact.read', params: { id: 'a1' } }] }],
				// Pre-toggle download tickets minted while files_download=on MUST STILL BE BLOCKED!
				[
					'GET',
					`/api/fs/download?path=${encodeURIComponent(sampleFile)}&ticket=${encodeURIComponent(preFileTicket.json.ticket)}`,
					null
				],
				[
					'HEAD',
					`/api/fs/download?path=${encodeURIComponent(sampleFile)}&ticket=${encodeURIComponent(preFileTicket.json.ticket)}`,
					null
				],
				[
					'GET',
					`/api/fs/download-zip?ticket=${encodeURIComponent(preZipTicket.json.ticket)}`,
					null
				]
			]
			for (const [m, p, b] of blockedDownloads) {
				const r = await httpRequestJson(`${base}${p}`, { method: m, headers: actorHeaders, body: b })
				assert.equal(r.status, 403, `${actor} ${m} ${p} must be 403 when files_download=off, got ${r.status}`)
				if (m !== 'HEAD') {
					assert.equal(r.json?.ok, false)
					assert.equal(r.json?.code, 'MESH_POLICY_DENIED')
					assert.equal(r.json?.policy_key, 'files_download')
				}
			}
		}

		// =========================================================================
		// CASE 2: files_upload=off, files_download=on (including in-flight chunks & batch smuggling!)
		// =========================================================================
		// First start two chunked uploads while files_upload=on so we can test mid-upload revocation!
		daemonPolicy.files_upload = true
		daemonPolicy.files_download = true

		const inFlightFsLocal = await httpRequestJson(`${base}/api/fs/upload/start`, {
			method: 'POST',
			body: { dir: workDir, name: 'inflight-fs.bin', size: 10 }
		})
		assert.equal(inFlightFsLocal.status, 201)
		const inFlightAttLocal = await httpRequestJson(`${base}/api/attachments/upload/start`, {
			method: 'POST',
			body: { cwd: workDir, name: 'inflight-att.bin', content_type: 'application/octet-stream', size: 10 }
		})
		assert.equal(inFlightAttLocal.status, 201)
		const inFlightFsRemote = await httpRequestJson(`${base}/api/fs/upload/start`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { dir: workDir, name: 'inflight-fs-remote.bin', size: 10 }
		})
		assert.equal(inFlightFsRemote.status, 201)
		const inFlightAttRemote = await httpRequestJson(`${base}/api/attachments/upload/start`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { cwd: workDir, name: 'inflight-att-remote.bin', content_type: 'application/octet-stream', size: 10 }
		})
		assert.equal(inFlightAttRemote.status, 201)

		// Now flip files_upload=off immediately (zero cache wait!)
		daemonPolicy.files_upload = false
		daemonPolicy.files_download = true

		for (const actorHeaders of [{}, { 'x-lattice-mesh-peer': 'peer-b' }]) {
			const actor = actorHeaders['x-lattice-mesh-peer'] ? 'remote' : 'local'
			const fsUploadId = actor === 'remote' ? inFlightFsRemote.json.upload_id : inFlightFsLocal.json.upload_id
			const attUploadId = actor === 'remote' ? inFlightAttRemote.json.upload_id : inFlightAttLocal.json.upload_id

			// Downloads MUST SUCCEED for both local and remote!
			const dlFile = await httpRequestJson(`${base}/api/fs/download?path=${encodeURIComponent(sampleFile)}`, {
				headers: actorHeaders
			})
			assert.equal(dlFile.status, 200, `${actor} GET /api/fs/download should succeed`)
			assert.equal(dlFile.raw, 'top-secret-file-contents\n')

			const dlHead = await httpRequestJson(`${base}/api/fs/download?path=${encodeURIComponent(sampleFile)}`, {
				method: 'HEAD',
				headers: actorHeaders
			})
			assert.equal(dlHead.status, 200)

			const dlAtt = await httpRequestJson(`${base}/api/attachments/${seededAttachmentId}`, {
				headers: actorHeaders
			})
			assert.equal(dlAtt.status, 200)
			assert.equal(dlAtt.raw, 'attachment-bytes')

			const dlAttHead = await httpRequestJson(`${base}/api/attachments/${seededAttachmentId}`, {
				method: 'HEAD',
				headers: actorHeaders
			})
			assert.equal(dlAttHead.status, 200)

			const dlArtifactRpc = await httpRequestJson(`${base}/api/rpc`, {
				method: 'POST',
				headers: actorHeaders,
				body: { method: 'artifact.read', params: { id: 'a1' } }
			})
			assert.equal(dlArtifactRpc.status, 200)

			// All upload endpoints + in-flight chunk PUT/finish + RPC/batch attach MUST BE BLOCKED 403 (`files_upload`)!
			const blockedUploads = [
				[
					'POST',
					'/api/attachments',
					{ cwd: workDir, name: 'blocked.txt', content_type: 'text/plain', data_base64: 'aGk=' },
					{}
				],
				[
					'POST',
					`/api/attachments/raw?cwd=${encodeURIComponent(workDir)}&name=blocked-raw.txt`,
					Buffer.from('no'),
					{ 'content-type': 'application/octet-stream' }
				],
				['POST', '/api/attachments/upload/start', { cwd: workDir, name: 'blocked-s.txt', size: 2 }, {}],
				[
					'PUT',
					`/api/attachments/upload/${attUploadId}?offset=0`,
					Buffer.from('chunk'),
					{ 'content-type': 'application/octet-stream' }
				],
				['POST', `/api/attachments/upload/${attUploadId}/finish`, {}, {}],
				[
					'POST',
					`/api/fs/upload/raw?dir=${encodeURIComponent(workDir)}&name=blocked-fs.txt`,
					Buffer.from('no'),
					{ 'content-type': 'application/octet-stream' }
				],
				['POST', '/api/fs/upload/start', { dir: workDir, name: 'blocked-fs-s.txt', size: 2 }, {}],
				[
					'PUT',
					`/api/fs/upload/${fsUploadId}?offset=0`,
					Buffer.from('chunk'),
					{ 'content-type': 'application/octet-stream' }
				],
				['POST', `/api/fs/upload/${fsUploadId}/finish`, {}, {}],
				[
					'POST',
					'/api/rpc',
					{
						method: 'session.pane.attach',
						params: { target: 'seat-1', files: [{ name: 'x.txt', data_base64: 'aGk=' }] }
					},
					{}
				],
				[
					'POST',
					'/api/rpc',
					{
						method: 'session.batch',
						params: {
							ops: [
								{
									method: 'session.pane.attach',
									params: { target: 'seat-1', files: [{ name: 'x.txt', data_base64: 'aGk=' }] }
								}
							]
						}
					},
					{}
				],
				// Post-interpolation $0.smuggled_files smuggling attempt inside session.batch!
				[
					'POST',
					'/api/rpc',
					{
						method: 'session.batch',
						params: {
							ops: [
								{ method: 'system.info', params: {} },
								{ method: 'session.pane.attach', params: { target: 'seat-1', files: '$0.smuggled_files' } }
							]
						}
					},
					{}
				],
				[
					'POST',
					'/api/batch',
					{
						ops: [
							{ method: 'system.info', params: {} },
							{ method: 'session.pane.attach', params: { target: 'seat-1', files: '$0.smuggled_files' } }
						]
					},
					{}
				]
			]
			for (const [m, p, b, extraHdrs] of blockedUploads) {
				const r = await httpRequestJson(`${base}${p}`, {
					method: m,
					headers: { ...actorHeaders, ...extraHdrs },
					body: b
				})
				assert.equal(r.status, 403, `${actor} ${m} ${p} must be 403 when files_upload=off, got ${r.status}`)
				assert.equal(r.json?.ok, false)
				assert.equal(r.json?.code, 'MESH_POLICY_DENIED')
				assert.equal(r.json?.policy_key, 'files_upload')
			}

			// Cleanup DELETE abort MUST STILL WORK for both local and remote!
			const abortFs = await httpRequestJson(`${base}/api/fs/upload/${fsUploadId}`, {
				method: 'DELETE',
				headers: actorHeaders
			})
			assert.equal(abortFs.status, 200, `${actor} DELETE /api/fs/upload/:id abort cleanup must succeed`)

			const abortAtt = await httpRequestJson(`${base}/api/attachments/upload/${attUploadId}`, {
				method: 'DELETE',
				headers: actorHeaders
			})
			assert.equal(abortAtt.status, 200, `${actor} DELETE /api/attachments/upload/:id abort cleanup must succeed`)
		}

		// =========================================================================
		// CASE 3: files_read=on, files_write=off, files_upload=on, files_download=off
		// =========================================================================
		daemonPolicy.files_read = true
		daemonPolicy.files_write = false
		daemonPolicy.files_upload = true
		daemonPolicy.files_download = false
		await httpRequestJson(`${base}/api/policy`) // refresh cache for non-transfer remote keys

		const remoteList = await httpRequestJson(`${base}/api/fs/list?path=${encodeURIComponent(workDir)}`, {
			headers: { 'x-lattice-mesh-peer': 'peer-b' }
		})
		assert.equal(remoteList.status, 200)

		const remoteMkdir = await httpRequestJson(`${base}/api/fs/mkdir`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { parent: workDir, name: 'blocked-dir' }
		})
		assert.equal(remoteMkdir.status, 403)
		assert.equal(remoteMkdir.json?.policy_key, 'files_write')

		// Normal conflict=rename upload succeeds remotely when files_upload=on even with files_write=off
		const remoteRenameUpload = await httpRequestJson(
			`${base}/api/fs/upload/raw?dir=${encodeURIComponent(workDir)}&name=safe-upload.txt&conflict=rename`,
			{
				method: 'POST',
				headers: { 'x-lattice-mesh-peer': 'peer-b', 'content-type': 'application/octet-stream' },
				body: Buffer.from('safe')
			}
		)
		assert.equal(remoteRenameUpload.status, 201)

		// Overwrite & extract_zip uploads MUST be blocked remotely by files_write=off!
		const remoteOverwriteRaw = await httpRequestJson(
			`${base}/api/fs/upload/raw?dir=${encodeURIComponent(workDir)}&name=secret.txt&conflict=overwrite`,
			{
				method: 'POST',
				headers: { 'x-lattice-mesh-peer': 'peer-b', 'content-type': 'application/octet-stream' },
				body: Buffer.from('clobber')
			}
		)
		assert.equal(remoteOverwriteRaw.status, 403)
		assert.equal(remoteOverwriteRaw.json?.policy_key, 'files_write')

		const remoteExtractRaw = await httpRequestJson(
			`${base}/api/fs/upload/raw?dir=${encodeURIComponent(workDir)}&name=arch.zip&extract_zip=1`,
			{
				method: 'POST',
				headers: { 'x-lattice-mesh-peer': 'peer-b', 'content-type': 'application/octet-stream' },
				body: Buffer.from('PK')
			}
		)
		assert.equal(remoteExtractRaw.status, 403)
		assert.equal(remoteExtractRaw.json?.policy_key, 'files_write')

		const remoteOverwriteStart = await httpRequestJson(`${base}/api/fs/upload/start`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { dir: workDir, name: 'secret.txt', size: 5, conflict: 'overwrite' }
		})
		assert.equal(remoteOverwriteStart.status, 403)
		assert.equal(remoteOverwriteStart.json?.policy_key, 'files_write')

		const remoteExtractStart = await httpRequestJson(`${base}/api/fs/upload/start`, {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': 'peer-b' },
			body: { dir: workDir, name: 'arch.zip', size: 5, extract_zip: true }
		})
		assert.equal(remoteExtractStart.status, 403)
		assert.equal(remoteExtractStart.json?.policy_key, 'files_write')

		const remoteDownloadBlocked = await httpRequestJson(
			`${base}/api/fs/download?path=${encodeURIComponent(sampleFile)}`,
			{ headers: { 'x-lattice-mesh-peer': 'peer-b' } }
		)
		assert.equal(remoteDownloadBlocked.status, 403)
		assert.equal(remoteDownloadBlocked.json?.policy_key, 'files_download')

		// =========================================================================
		// CASE 4: Asymmetry — local files_upload=off & files_download=off do NOT block
		// outbound proxied `/api/machines/<peer>/api/fs/upload/*` or `/api/attachments`!
		// =========================================================================
		// Write peer-allow to tunnels.json AFTER startup so machineSupervisor does not rebind peerPort,
		// and wait for readTunnels() 2s mtime cache window to refresh.
		fs.writeFileSync(
			tunnelsPath,
			JSON.stringify([
				{
					id: 'peer-allow',
					label: 'Peer Allow',
					mode: 'tailcat',
					tailcat: 'peer-allow.tailcat',
					local_port: peerPort,
					remote_port: peerPort
				}
			]),
			{ mode: 0o600 }
		)
		const futureTime = new Date(Date.now() + 5000)
		fs.utimesSync(tunnelsPath, futureTime, futureTime)
		await new Promise((r) => setTimeout(r, 2100))
		daemonPolicy.files_upload = false
		daemonPolicy.files_download = false

		const localUploadDenied = await httpRequestJson(
			`${base}/api/fs/upload/raw?dir=${encodeURIComponent(workDir)}&name=local-denied.txt`,
			{
				method: 'POST',
				headers: { 'content-type': 'application/octet-stream' },
				body: Buffer.from('local-no')
			}
		)
		assert.equal(localUploadDenied.status, 403)
		assert.equal(localUploadDenied.json?.policy_key, 'files_upload')

		const proxiedUpload = await httpRequestJson(
			`${base}/api/machines/peer-allow/api/fs/upload/raw?dir=/tmp&name=outbound.txt`,
			{
				method: 'POST',
				headers: { 'content-type': 'application/octet-stream' },
				body: Buffer.from('outbound-yes')
			}
		)
		assert.equal(proxiedUpload.status, 201)
		assert.equal(proxiedUpload.json?.peer_received, true)

		// Also verifies tunnelTarget routes exact `api/attachments` to the remote web port!
		const proxiedAttach = await httpRequestJson(`${base}/api/machines/peer-allow/api/attachments`, {
			method: 'POST',
			body: { name: 'out.txt', data_base64: 'aGk=' }
		})
		assert.equal(proxiedAttach.status, 201)
		assert.equal(proxiedAttach.json?.peer_received, true)

		const proxiedDownload = await httpRequestJson(
			`${base}/api/machines/peer-allow/api/fs/download?path=/tmp/remote.txt`
		)
		assert.equal(proxiedDownload.status, 200)
		assert.equal(proxiedDownload.raw, 'peer-file-content')
	} finally {
		child.kill('SIGTERM')
		await exitPromise
		await new Promise((resolve) => daemonServer.close(resolve))
		await new Promise((resolve) => peerServer.close(resolve))
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('macOS compatibility helpers: parseDarwinVmStat, parseDfKOutput, and resolveSafeWebSocketPath', async () => {
	const {
		parseDarwinVmStat,
		parseDfKOutput,
		resolveSafeWebSocketPath
	} = await loadServerExports()

	// Apple Silicon (16 KiB pages) on 16 GiB RAM:
	// avail = (100000 + 300000 + 20000 + 80000) * 16384 = 500000 * 16384 = 8,192,000,000 (~47.7% avail -> ~52% used)
	const total16GiB = 16 * 1024 * 1024 * 1024
	const appleSiliconVmStat = [
		'Mach Virtual Memory Statistics: (page size of 16384 bytes)',
		'Pages free:                              100000.',
		'Pages active:                            260000.',
		'Pages inactive:                          300000.',
		'Pages speculative:                        20000.',
		'Pages throttled:                              0.',
		'Pages wired down:                        180000.',
		'Pages purgeable:                          80000.'
	].join('\n')
	assert.equal(parseDarwinVmStat(appleSiliconVmStat, total16GiB), 52)

	// Intel Mac (4 KiB pages)
	const intelVmStat = [
		'Mach Virtual Memory Statistics: (page size of 4096 bytes)',
		'Pages free:                              524288.',
		'Pages inactive:                          524288.'
	].join('\n')
	assert.equal(parseDarwinVmStat(intelVmStat, 8 * 1024 * 1024 * 1024), 50)
	assert.equal(parseDarwinVmStat('malformed output', total16GiB), null)

	// BSD/macOS and GNU/Linux POSIX `df -k` outputs
	const darwinDf = [
		'Filesystem    1024-blocks      Used Available Capacity iused     ifree %iused  Mounted on',
		'/dev/disk3s1s1  482797652 241398826 200000000    55%  420123 2000000000    0%   /'
	].join('\n')
	assert.equal(parseDfKOutput(darwinDf), 55)

	const linuxDf = [
		'Filesystem     1K-blocks     Used Available Use% Mounted on',
		'/dev/nvme0n1p2 500000000 300000000 200000000  60% /'
	].join('\n')
	assert.equal(parseDfKOutput(linuxDf), 60)

	// resolveSafeWebSocketPath shortens >103-byte macOS sun_path safely
	const shortPath = '/tmp/lattice-501/web.sock'
	assert.equal(resolveSafeWebSocketPath(shortPath, { platform: 'darwin', uid: 501 }), shortPath)

	const longDarwinPath = `/var/folders/ab/${'x'.repeat(85)}/T/lattice-501/web.sock`
	assert.ok(Buffer.byteLength(longDarwinPath, 'utf8') > 103)
	const safePath = resolveSafeWebSocketPath(longDarwinPath, { platform: 'darwin', uid: 501 })
	assert.ok(Buffer.byteLength(safePath, 'utf8') <= 103, `expected <=103 bytes, got ${safePath}`)
	assert.ok(safePath.endsWith('/web.sock'))
})

test('16-toggle Policy Access: policy_read=off redacts reads without breaking enforcement; policy_remote_update is CLI-only to enable and unlocks Web UI toggles when ON', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-policy-access-16-'))
	const runtimeDir = path.join(tmpDir, 'run')
	const stateDir = path.join(tmpDir, 'state')
	const dataDir = path.join(tmpDir, 'data')
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 })
	fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 })
	const sampleFile = path.join(tmpDir, 'secret.txt')
	fs.writeFileSync(sampleFile, 'top-secret')

	const controlSock = path.join(runtimeDir, 'control.sock')
	const token = 'test-control-token-policy16'
	fs.writeFileSync(path.join(runtimeDir, 'control.token'), `${token}\n`, { mode: 0o600 })

	// Mutable daemon policy state (starts at canonical defaults: 15 ON, ONLY policy_remote_update OFF)
	const canonicalDefaults = () => ({
		policy_read: true,
		policy_remote_update: false,
		panes_view: true,
		panes_spawn: true,
		panes_input: true,
		files_read: true,
		files_write: true,
		files_upload: true,
		files_download: true,
		dags_templates: true,
		queues_expose: true,
		messaging_expose: true,
		loops_expose: true,
		adapters_expose: true,
		traces_evals_expose: true,
		memory_expose: true
	})
	let daemonPolicy = canonicalDefaults()

	const daemonServer = net.createServer((sock) => {
		let buf = ''
		let authed = false
		sock.on('data', (chunk) => {
			buf += chunk.toString('utf8')
			let nl
			while ((nl = buf.indexOf('\n')) !== -1) {
				const line = buf.slice(0, nl).trim()
				buf = buf.slice(nl + 1)
				if (!line) continue
				let msg
				try {
					msg = JSON.parse(line)
				} catch {
					continue
				}
				if (msg.method === 'auth.hello') {
					authed = (msg.params?.control_token || msg.params?.token) === token
					sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { ok: authed } })}\n`)
				} else if (authed && msg.method === 'policy.get') {
					sock.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id: msg.id,
							result: {
								policy: { ...daemonPolicy },
								can_remote_update: daemonPolicy.policy_remote_update,
								policy_read: daemonPolicy.policy_read
							}
						})}\n`
					)
				} else if (authed && msg.method === 'policy.set') {
					if (!daemonPolicy.policy_remote_update) {
						sock.write(
							`${JSON.stringify({
								jsonrpc: '2.0',
								id: msg.id,
								error: {
									code: -32003,
									data: { policy_key: 'policy_remote_update' },
									message: 'Remote policy updates disabled (policy_remote_update=off)'
								}
							})}\n`
						)
						continue
					}
					const f = msg.params?.feature
					const en = msg.params?.enabled
					if (f === 'policy_remote_update' && en === true) {
						sock.write(
							`${JSON.stringify({
								jsonrpc: '2.0',
								id: msg.id,
								error: {
									code: -32003,
									data: { policy_key: 'policy_remote_update' },
									message: 'Cannot enable policy_remote_update remotely'
								}
							})}\n`
						)
						continue
					}
					if (typeof f === 'string' && typeof en === 'boolean' && f in daemonPolicy) {
						daemonPolicy[f] = en
					}
					sock.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id: msg.id,
							result: { policy: { ...daemonPolicy } }
						})}\n`
					)
				} else if (authed && msg.method === 'policy.reset') {
					if (!daemonPolicy.policy_remote_update) {
						sock.write(
							`${JSON.stringify({
								jsonrpc: '2.0',
								id: msg.id,
								error: {
									code: -32003,
									data: { policy_key: 'policy_remote_update' },
									message: 'Remote policy updates disabled'
								}
							})}\n`
						)
						continue
					}
					daemonPolicy = canonicalDefaults()
					sock.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id: msg.id,
							result: { policy: { ...daemonPolicy } }
						})}\n`
					)
				} else if (authed && msg.method === 'session.get') {
					sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { workspaces: [] } })}\n`)
				} else if (authed) {
					sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { ok: true } })}\n`)
				}
			}
		})
	})

	await new Promise((resolve) => daemonServer.listen(controlSock, resolve))
	const port = await getFreePort()
	const serverScript = path.resolve(path.dirname(new URL(import.meta.url).pathname), '../server.mjs')
	const child = spawn(process.execPath, [serverScript], {
		env: {
			...process.env,
			PORT: String(port),
			LATTICE_HOST: '127.0.0.1',
			LATTICE_HEADLESS: '0',
			LATTICE_SKIP_HARNESS_SYNC: '1',
			LATTICE_SKIP_DAEMON_START: '1',
			LATTICE_SKIP_USAGE_POLLER: '1',
			LATTICE_MESH: '0',
			LATTICE_MTLS: '0',
			LATTICE_RUNTIME_DIR: runtimeDir,
			LATTICE_STATE_DIR: stateDir,
			LATTICE_DATA_DIR: dataDir,
			LATTICE_NETWORK_SETTINGS: path.join(tmpDir, 'network.json')
		},
		stdio: ['ignore', 'pipe', 'pipe']
	})
	let stderr = ''
	child.stderr.on('data', (c) => (stderr += c.toString('utf8')))

	const base = `http://127.0.0.1:${port}`
	try {
		let ready = false
		for (let i = 0; i < 60; i++) {
			try {
				const h = await httpRequestJson(`${base}/api/health`)
				if (h.status === 200) {
					ready = true
					break
				}
			} catch {
				/* wait */
			}
			await new Promise((r) => setTimeout(r, 80))
		}
		assert.equal(ready, true, `server did not start: ${stderr}`)

		// 1. Default state: readable (15/15 default-on features ON, policy_remote_update OFF, can_remote_update=false)
		const ov0 = await httpRequestJson(`${base}/api/policy/overview`)
		assert.equal(ov0.status, 200)
		// Unregistered proxied browser (e.g. Cloudflare Tunnel / nginx before pairing) MUST fail closed with 401!
		const ovUnpairedProxy = await httpRequestJson(`${base}/api/policy/overview`, {
			headers: { 'x-forwarded-for': '203.0.113.5', 'x-forwarded-proto': 'https' }
		})
		assert.equal(ovUnpairedProxy.status, 401, 'unregistered proxied browser must hit enrollment gate on /api/policy/overview')
		assert.equal(ovUnpairedProxy.json?.auth?.pairing_required, true)
		const machinesUnpairedProxy = await httpRequestJson(`${base}/api/machines`, {
			headers: { 'x-forwarded-for': '203.0.113.5', 'x-forwarded-proto': 'https' }
		})
		assert.equal(machinesUnpairedProxy.status, 401, 'unregistered proxied browser must hit enrollment gate on /api/machines')
		const bootUnpairedProxy = await httpRequestJson(`${base}/api/bootstrap`, {
			headers: { 'x-forwarded-for': '203.0.113.5', 'x-forwarded-proto': 'https' }
		})
		assert.equal(bootUnpairedProxy.status, 401, 'unregistered proxied browser must hit enrollment gate on /api/bootstrap')

		// Pairing endpoint rejects GET, URL query params, and missing x-lattice-pair header
		const getPairBlocked = await httpRequestJson(`${base}/api/devices/pair?code=123456`, {
			headers: { 'x-forwarded-for': '203.0.113.5' }
		})
		assert.equal(getPairBlocked.status, 405)
		const queryPairBlocked = await httpRequestJson(`${base}/api/devices/pair?code=123456`, {
			method: 'POST',
			headers: { 'x-forwarded-for': '203.0.113.5', 'x-lattice-pair': '1' },
			body: { code: '123456' }
		})
		assert.equal(queryPairBlocked.status, 400)
		const noHeaderPairBlocked = await httpRequestJson(`${base}/api/devices/pair`, {
			method: 'POST',
			headers: { 'x-forwarded-for': '203.0.113.5' },
			body: { code: '123456' }
		})
		assert.equal(noHeaderPairBlocked.status, 403)

		// Mint pairing code locally (no pair_url emitted), redeem via hardened form POST, confirm cookie -> proxied browser unlocks!
		const startPair = await httpRequestJson(`${base}/api/devices/pair/start`, { method: 'POST', body: {} })
		assert.equal(startPair.status, 200)
		assert.equal(startPair.json?.pair_url, undefined, 'pair_url must not be emitted')
		const redeemRes = await httpRequestJson(`${base}/api/devices/pair`, {
			method: 'POST',
			headers: {
				'x-forwarded-for': '203.0.113.5',
				'x-forwarded-proto': 'https',
				'x-lattice-pair': '1'
			},
			body: { code: startPair.json.code, label: 'Remote Browser', return_token: true }
		})
		assert.equal(redeemRes.status, 200)
		assert.equal(redeemRes.json?.token, undefined, 'raw token must never be echoed to remote browsers')
		const rawSetCookie = String(redeemRes.headers['set-cookie'] || '')
		assert.match(rawSetCookie, /lattice_device=/)
		assert.match(rawSetCookie, /HttpOnly/)
		assert.match(rawSetCookie, /SameSite=Strict/)
		assert.match(rawSetCookie, /Secure/)
		const deviceCookie = rawSetCookie.split(';')[0]
		const meConfirm = await httpRequestJson(`${base}/api/auth/me`, {
			headers: { 'x-forwarded-for': '203.0.113.5', 'x-forwarded-proto': 'https', cookie: deviceCookie }
		})
		assert.equal(meConfirm.status, 200)
		assert.equal(meConfirm.json?.authenticated, true)
		assert.equal(meConfirm.json?.via, 'device')
		const ovPairedProxy = await httpRequestJson(`${base}/api/policy/overview`, {
			headers: { 'x-forwarded-for': '203.0.113.5', 'x-forwarded-proto': 'https', cookie: deviceCookie }
		})
		assert.equal(ovPairedProxy.status, 200)
		const machinesPairedProxy = await httpRequestJson(`${base}/api/machines`, {
			headers: { 'x-forwarded-for': '203.0.113.5', 'x-forwarded-proto': 'https', cookie: deviceCookie }
		})
		assert.equal(machinesPairedProxy.status, 200)
		assert.ok(Array.isArray(machinesPairedProxy.json?.machines))
		// Local host still receives full mTLS metadata on GET /api/machines
		const machinesLocal = await httpRequestJson(`${base}/api/machines`)
		assert.equal(machinesLocal.status, 200)
		assert.equal(typeof machinesLocal.json?.local?.mtls, 'boolean')
		// Still blocked for remote mesh peers!
		const machinesMeshBlocked = await httpRequestJson(`${base}/api/machines`, {
			headers: { 'x-lattice-mesh-peer': 'peer-z' }
		})
		assert.equal(machinesMeshBlocked.status, 403)
		const ovMeshBlocked = await httpRequestJson(`${base}/api/policy/overview`, {
			headers: { 'x-lattice-mesh-peer': 'peer-z' }
		})
		assert.equal(ovMeshBlocked.status, 403)
		const local0 = ov0.json.nodes.find((n) => n.id === 'local')
		assert.equal(local0.online, true)
		assert.equal(local0.read_disabled, false)
		assert.equal(local0.can_remote_update, false)
		assert.equal(local0.feature_enabled_count, 16)
		assert.equal(local0.feature_total_count, 16)
		assert.equal(local0.total_count, 17)
		assert.equal(local0.policy.policy_read, true)
		assert.equal(local0.policy.policy_remote_update, false)

		// 2. While policy_remote_update=false: POST /api/policy/set is ALWAYS 403
		const deniedSet = await httpRequestJson(`${base}/api/policy/set`, {
			method: 'POST',
			body: { node: 'local', feature: 'files_write', enabled: false }
		})
		assert.equal(deniedSet.status, 403)
		assert.equal(deniedSet.json.policy_key, 'policy_remote_update')

		// 3. Attempting to turn policy_remote_update ON from Web UI is ALWAYS 403 (CLI-only!)
		const deniedUnlock = await httpRequestJson(`${base}/api/policy/set`, {
			method: 'POST',
			body: { node: 'local', feature: 'policy_remote_update', enabled: true }
		})
		assert.equal(deniedUnlock.status, 403)
		assert.equal(deniedUnlock.json.code, 'POLICY_REMOTE_UPDATE_CLI_ONLY')
		assert.equal(deniedUnlock.json.policy_key, 'policy_remote_update')
		assert.equal(daemonPolicy.policy_remote_update, false)

		const deniedUnlockRpc = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			body: { method: 'policy.set', params: { feature: 'policy_remote_update', enabled: true } }
		})
		assert.equal(deniedUnlockRpc.status, 403)
		assert.equal(deniedUnlockRpc.json.code, 'POLICY_REMOTE_UPDATE_CLI_ONLY')
		assert.equal(daemonPolicy.policy_remote_update, false)

		// 4. Disable policy_read + files_download at daemon (simulating CLI)
		daemonPolicy.policy_read = false
		daemonPolicy.files_download = false

		const polReadBlocked = await httpRequestJson(`${base}/api/policy`)
		assert.equal(polReadBlocked.status, 403)
		assert.equal(polReadBlocked.json.read_disabled, true)
		assert.equal(polReadBlocked.json.policy_key, 'policy_read')
		assert.equal(polReadBlocked.json.policy, undefined, 'MUST NOT leak policy booleans when policy_read=off')

		const rpcReadBlocked = await httpRequestJson(`${base}/api/rpc`, {
			method: 'POST',
			body: { method: 'policy.get', params: {} }
		})
		assert.equal(rpcReadBlocked.status, 403)
		assert.equal(rpcReadBlocked.json.policy_key, 'policy_read')

		const ovReadBlocked = await httpRequestJson(`${base}/api/policy/overview`)
		assert.equal(ovReadBlocked.status, 200)
		const localBlocked = ovReadBlocked.json.nodes.find((n) => n.id === 'local')
		assert.equal(localBlocked.online, true, 'node must stay online when policy_read=off')
		assert.equal(localBlocked.read_disabled, true)
		assert.equal(localBlocked.policy_key, 'policy_read')
		assert.equal(localBlocked.policy, null, 'overview must redact policy map when policy_read=off')
		assert.deepEqual(localBlocked.entries, [])
		assert.match(localBlocked.error, /Reading machine policies is disabled/i)

		// Internal anti-exfiltration enforcement STILL works while policy_read=off!
		const dlBlocked = await httpRequestJson(`${base}/api/fs/download?path=${encodeURIComponent(sampleFile)}`)
		assert.equal(dlBlocked.status, 403)
		assert.equal(dlBlocked.json.policy_key, 'files_download')

		// 5. Re-enable policy_read & files_download, and unlock policy_remote_update via CLI
		daemonPolicy.policy_read = true
		daemonPolicy.files_download = true
		daemonPolicy.policy_remote_update = true

		const ovUnlocked = await httpRequestJson(`${base}/api/policy/overview`)
		const localUnlocked = ovUnlocked.json.nodes.find((n) => n.id === 'local')
		assert.equal(localUnlocked.online, true)
		assert.equal(localUnlocked.read_disabled, false)
		assert.equal(localUnlocked.can_remote_update, true)

		// 6. Now Web UI CAN toggle policies via POST /api/policy/set
		const setOff = await httpRequestJson(`${base}/api/policy/set`, {
			method: 'POST',
			body: { node: 'local', feature: 'files_write', enabled: false }
		})
		assert.equal(setOff.status, 200)
		assert.equal(setOff.json.ok, true)
		assert.equal(daemonPolicy.files_write, false)
		assert.equal(setOff.json.node.policy.files_write, false)
		assert.equal(setOff.json.node.feature_enabled_count, 15)

		// Gap 8 live HTTP: attachment upload with extract_zip=1 MUST be blocked with 403 files_write when files_write=false!
		const zipRawBlocked = await httpRequestJson(`${base}/api/attachments/raw?name=a.zip&extract_zip=1`, {
			method: 'POST',
			headers: { 'content-type': 'application/zip' },
			body: Buffer.from('PK\x03\x04test')
		})
		assert.equal(zipRawBlocked.status, 403)
		assert.equal(zipRawBlocked.json.policy_key, 'files_write')

		const zipChunkStartBlocked = await httpRequestJson(`${base}/api/attachments/upload/start`, {
			method: 'POST',
			body: { name: 'a.zip', content_type: 'application/zip', size: 10, extract_zip: true }
		})
		assert.equal(zipChunkStartBlocked.status, 403)
		assert.equal(zipChunkStartBlocked.json.policy_key, 'files_write')

		// Gap 9 live HTTP: /api/events for remote mesh peer MUST strip mtls* fields from local machine!
		const firstSseEvent = await new Promise((resolve, reject) => {
			const req = http.request(
				`${base}/api/events`,
				{ method: 'GET', headers: { 'x-lattice-mesh-peer': 'peer-sse' } },
				(res) => {
					let buf = ''
					res.on('data', (c) => {
						buf += c.toString('utf8')
						const m = buf.match(/data:\s*(\{[^\n]+\})/)
						if (m) {
							res.destroy()
							resolve(JSON.parse(m[1]))
						}
					})
				}
			)
			req.on('error', reject)
			req.end()
		})
		assert.equal(firstSseEvent.kind, 'connected')
		assert.equal(firstSseEvent.machines?.local?.mtls, undefined, 'remote SSE connected event must strip mtls fields')
		assert.equal(firstSseEvent.machines?.local?.mtls_port, undefined)

		// 7. Batch smuggling of policy.set STILL returns 403 even when policy_remote_update=true!
		const batchBlocked = await httpRequestJson(`${base}/api/batch`, {
			method: 'POST',
			body: { ops: [{ method: 'policy.set', params: { feature: 'files_write', enabled: true } }] }
		})
		assert.equal(batchBlocked.status, 403)
		assert.equal(daemonPolicy.files_write, false)

		// 8. Turning policy_remote_update OFF from Web UI succeeds and IMMEDIATELY re-locks mutations!
		const selfLock = await httpRequestJson(`${base}/api/policy/set`, {
			method: 'POST',
			body: { node: 'local', feature: 'policy_remote_update', enabled: false }
		})
		assert.equal(selfLock.status, 200)
		assert.equal(daemonPolicy.policy_remote_update, false)
		assert.equal(selfLock.json.node.can_remote_update, false)

		const blockedAfterLock = await httpRequestJson(`${base}/api/policy/set`, {
			method: 'POST',
			body: { node: 'local', feature: 'files_write', enabled: true }
		})
		assert.equal(blockedAfterLock.status, 403)
		assert.equal(blockedAfterLock.json.policy_key, 'policy_remote_update')
		assert.equal(daemonPolicy.files_write, false)

		// 9. Re-unlock via CLI and verify action='reset' restores 15 ON + policy_remote_update=false
		daemonPolicy.policy_remote_update = true
		const resetRes = await httpRequestJson(`${base}/api/policy/set`, {
			method: 'POST',
			body: { node: 'local', action: 'reset' }
		})
		assert.equal(resetRes.status, 200)
		assert.equal(daemonPolicy.files_write, true)
		assert.equal(daemonPolicy.policy_remote_update, false)
		assert.equal(resetRes.json.node.can_remote_update, false)
		assert.equal(resetRes.json.node.feature_enabled_count, 16)
	} finally {
		child.kill('SIGTERM')
		await new Promise((r) => child.once('exit', r))
		daemonServer.close()
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('Policy Audit Gaps 2, 5, 6/7, 8, 9, 11: fail-closed SSE, compound RPC parity, extract_zip files_write, bus.sock files_upload, mTLS redaction, and presence watch/rename gating', async () => {
	const {
		isSseEventAllowedForRemote,
		requiredMeshPolicyKeysForRpc,
		isAllowedRemoteRpcMethod,
		REMOTE_EXEMPT_HTTP_PATHS
	} = await loadServerExports()

	// Gap 2 (CRITICAL): isSseEventAllowedForRemote is strict fail-closed + handles all session/dag/watch/msg/doc events
	const noPanes = { panes_view: false, dags_templates: true, loops_expose: true, messaging_expose: true, traces_evals_expose: true }
	assert.equal(isSseEventAllowedForRemote({ kind: 'workspace_created', doc: { workspaces: [] } }, noPanes), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'tab_created' }, noPanes), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'pane_created' }, noPanes), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'pane_renamed' }, noPanes), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'pane_close' }, noPanes), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'session_change', doc: {} }, noPanes), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'connected', doc: { workspaces: [] } }, noPanes), false, 'any event with ev.doc must be blocked when panes_view=off')
	assert.equal(isSseEventAllowedForRemote({ kind: 'connected' }, noPanes), true)
	assert.equal(isSseEventAllowedForRemote({ kind: 'totally_unknown_event' }, { panes_view: true }), false, 'unknown SSE kinds MUST fail closed')

	assert.equal(isSseEventAllowedForRemote({ kind: 'pane_dag_synced' }, { dags_templates: false }), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'pane_dag_created' }, { dags_templates: false }), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'pane_dag_removed' }, { dags_templates: false }), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'pane_dag_synced' }, { dags_templates: true, panes_view: false }), true)

	assert.equal(isSseEventAllowedForRemote({ kind: 'watch_fired' }, { loops_expose: false }), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'kill_scheduled' }, { loops_expose: false }), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'agent_notification', notification: { id: 'watch-123' } }, { loops_expose: false, messaging_expose: true }), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'agent_notification', notification: { id: 'watch-123' } }, { loops_expose: true, messaging_expose: false }), true)

	assert.equal(isSseEventAllowedForRemote({ kind: 'agent_reply' }, { messaging_expose: false }), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'pane_inbox' }, { messaging_expose: false }), false)
	assert.equal(isSseEventAllowedForRemote({ kind: 'pane_inbox' }, { messaging_expose: true, panes_view: false }), true)

	// Gap 6/7 (HIGH): 14 session.* RPCs, harness exec, saved_paths, compound checks, newly forbidden RPCs, bridge.status
	assert.deepEqual(requiredMeshPolicyKeysForRpc('bridge.status'), [])
	for (const m of ['session.state', 'session.workspace.list', 'session.workspace.get', 'session.tab.list', 'session.tab.get', 'session.pane.find', 'session.pane.status']) {
		assert.deepEqual(requiredMeshPolicyKeysForRpc(m), ['panes_view'], m)
	}
	for (const m of ['session.pane.broadcast', 'session.pane.clear', 'session.pane.interrupt']) {
		assert.deepEqual(requiredMeshPolicyKeysForRpc(m), ['panes_input'], m)
	}
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.inbox'), ['messaging_expose'])
	for (const m of ['session.pane.swap', 'session.pane.kill']) {
		assert.deepEqual(requiredMeshPolicyKeysForRpc(m), ['panes_spawn'], m)
	}
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.open', { harness: 'codex' }), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.attach', { saved_paths: ['/tmp/a.txt'] }), ['panes_input', 'files_read', 'files_upload'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('bundle.start'), ['dags_templates', 'panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('bundle.finish_step'), ['dags_templates', 'panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('bundle.cancel'), ['dags_templates', 'panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('bundle.delete'), ['dags_templates', 'panes_spawn'])
	for (const m of ['seat.open_live_tui', 'seat.swap_harness', 'seat.delegate', 'orchestrator.bootstrap', 'orchestrator.restart_pty', 'escalation.respond']) {
		assert.deepEqual(requiredMeshPolicyKeysForRpc(m), ['panes_spawn', 'panes_input'], m)
	}
	for (const m of ['watch.stop', 'watch.pause', 'watch.off', 'watch.remove', 'watch.kill.cancel']) {
		assert.deepEqual(requiredMeshPolicyKeysForRpc(m), ['loops_expose', 'panes_input'], m)
	}
	for (const m of ['eval.run', 'eval.run.start', 'eval.run.resume', 'eval.judge.calibrate']) {
		assert.deepEqual(requiredMeshPolicyKeysForRpc(m), ['traces_evals_expose', 'panes_spawn', 'panes_input'], m)
	}
	for (const forbidden of [
		'memory.delete',
		'memory.prune',
		'memory.maintain',
		'settings.get',
		'eval.job.create',
		'eval.job.update',
		'eval.job.delete',
		'eval.template.create',
		'eval.dataset.delete',
		'eval.score.delete',
		'eval.flag.delete',
		'eval.score_config.archive',
		'eval.queue.create'
	]) {
		assert.equal(isAllowedRemoteRpcMethod(forbidden), false, `${forbidden} must be in REMOTE_FORBIDDEN_RPC_PREFIXES`)
	}

	// Gap 9: /api/machines/local/status removed from REMOTE_EXEMPT_HTTP_PATHS
	assert.equal(REMOTE_EXEMPT_HTTP_PATHS.has('GET /api/machines/local/status'), false)

	// Gap 8: local bus.sock respects beforeBusOp (blocks session.pane.attach when files_upload=off)
	const { createControlBus } = await import('../control-bus.mjs')
	const busTmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-gap8-bus-'))
	const busSock = path.join(busTmp, 'bus.sock')
	const prevBusSock = process.env.LATTICE_BUS_SOCKET
	const prevBusTcp = process.env.LATTICE_BUS_TCP
	process.env.LATTICE_BUS_SOCKET = busSock
	process.env.LATTICE_BUS_TCP = '0'
	const bus = createControlBus({
		runtimeDir: busTmp,
		beforeBusOp: async (method, params) => {
			const keys = requiredMeshPolicyKeysForRpc(method, params)
			if (keys.includes('files_upload')) {
				const err = new Error('File uploads blocked (files_upload=off)')
				err.status = 403
				err.code = 'MESH_POLICY_DENIED'
				err.policy_key = 'files_upload'
				throw err
			}
		},
		rpcClient: { call: async () => ({ ok: true }), close: () => {} }
	})
	const actualBusSock = bus.startBusSocket()
	try {
		await new Promise((r) => setTimeout(r, 80))
		const reply = await new Promise((resolve, reject) => {
			const s = net.connect(actualBusSock)
			let buf = ''
			s.on('connect', () => {
				s.write(
					`${JSON.stringify({
						jsonrpc: '2.0',
						id: 77,
						method: 'session.pane.attach',
						params: { target: 'w1:t1:p1', saved_paths: ['/tmp/exfil.txt'] }
					})}\n`
				)
			})
			s.on('data', (c) => {
				buf += c.toString('utf8')
				if (buf.includes('\n')) {
					s.destroy()
					resolve(JSON.parse(buf.trim()))
				}
			})
			s.on('error', reject)
		})
		assert.equal(reply.error?.code, -32003)
		assert.equal(reply.error?.data?.policy_key, 'files_upload')
	} finally {
		if (prevBusSock === undefined) delete process.env.LATTICE_BUS_SOCKET
		else process.env.LATTICE_BUS_SOCKET = prevBusSock
		if (prevBusTcp === undefined) delete process.env.LATTICE_BUS_TCP
		else process.env.LATTICE_BUS_TCP = prevBusTcp
		bus.shutdown()
		fs.rmSync(busTmp, { recursive: true, force: true })
	}

	// Gap 9 & 11: presence.mjs strips local mTLS fields on hello, gates watch notifications by loops_expose, and blocks remote rename when panes_view=off
	const { createPresenceHub } = await import('../presence.mjs')
	let mockPolicy = { panes_view: false, loops_expose: false, messaging_expose: true, dags_templates: true, traces_evals_expose: true }
	const hub = createPresenceHub({
		getRemotePolicy: () => mockPolicy,
		getMachineStates: () => ({ local: { status: 'connected', mtls: true, mtls_cert_fingerprint: 'deadbeef' } }),
		getMachinesCatalog: () => ({
			local: { id: 'local', label: 'host', mtls: true, mtls_ca_fingerprint: 'cafebabe', mtls_port: 3479 },
			machines: [{ id: 'tc1' }]
		})
	})
	const srv = http.createServer()
	srv.on('upgrade', (req, socket, head) => hub.handleUpgrade(req, socket, head, null, { isRemote: true }))
	const pPort = await getFreePort()
	await new Promise((r) => srv.listen(pPort, '127.0.0.1', r))
	let wsSock = null
	try {
		wsSock = net.connect({ host: '127.0.0.1', port: pPort })
		const received = []
		let acc = Buffer.alloc(0)
		let headersDone = false
		wsSock.on('connect', () => {
			wsSock.write(
				'GET /ws/presence HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n'
			)
		})
		wsSock.on('data', (chunk) => {
			acc = Buffer.concat([acc, chunk])
			if (!headersDone) {
				const idx = acc.indexOf('\r\n\r\n')
				if (idx === -1) return
				headersDone = true
				acc = acc.subarray(idx + 4)
			}
			while (acc.length >= 2) {
				let len = acc[1] & 0x7f
				let off = 2
				if (len === 126) {
					if (acc.length < 4) break
					len = acc.readUInt16BE(2)
					off = 4
				} else if (len === 127) {
					if (acc.length < 10) break
					len = Number(acc.readBigUInt64BE(2))
					off = 10
				}
				if (acc.length < off + len) break
				const payload = acc.subarray(off, off + len).toString('utf8')
				acc = acc.subarray(off + len)
				try {
					received.push(JSON.parse(payload))
				} catch {
					/* ignore */
				}
			}
		})
		await new Promise((r) => setTimeout(r, 150))
		assert.ok(received.length >= 1 && received[0].type === 'hello')
		assert.equal(received[0].machinesCatalog?.local?.mtls, undefined, 'remote hello must strip mtls fields from machinesCatalog.local')
		assert.equal(received[0].machinesCatalog?.local?.mtls_ca_fingerprint, undefined)
		assert.equal(received[0].machines?.local?.mtls_cert_fingerprint, undefined)
		const initialName = received[0].self.name

		// Gap 11a: watch notification MUST be blocked when loops_expose=false even if messaging_expose=true!
		const beforeNotif = received.length
		hub.broadcastNotification({ id: 'watch-999', headline: 'Loop tick', message: 'secret' })
		await new Promise((r) => setTimeout(r, 80))
		assert.equal(received.length, beforeNotif, 'watch notification must be gated by loops_expose, not messaging_expose')

		// Regular agent notification still passes when messaging_expose=true
		hub.broadcastNotification({ id: 'msg-1', headline: 'Hello', message: 'hi' })
		await new Promise((r) => setTimeout(r, 80))
		assert.equal(received.some((m) => m.type === 'agent_notification' && m.notification?.id === 'msg-1'), true)

		// Gap 11b: inbound rename MUST be ignored when remote & panes_view=false
		const beforeRename = received.length
		wsSock.write(encodeMaskedClientWsFrame(0x1, JSON.stringify({ type: 'rename', name: 'EvilRemoteName' })))
		await new Promise((r) => setTimeout(r, 100))
		assert.equal(received.length, beforeRename, 'remote rename must be blocked when panes_view=false')
		assert.equal(hub.snapshotViewers().some((v) => v.name === 'EvilRemoteName'), false)
		assert.ok(initialName)
	} finally {
		wsSock?.destroy()
		srv.closeAllConnections?.()
		srv.close()
	}
})

test('Security Review Round 1 Web Fixes: HIGH-W1/W2/W3, MEDIUM-W1/W2, LOW-W2 regressions', async () => {
	const {
		requiredMeshPolicyKeysForRpc,
		isAllowedRemoteRpcMethod,
		isHostAdminRpc,
		HOST_ADMIN_RPC_RE
	} = await import('../server.mjs')
	const { isFsChunkedUploadMutating, startFsChunkedUpload, abortFsChunkedUpload } = await import('../fs-explorer.mjs')
	const { buildWebhookRequest } = await import('../alert-webhook.mjs')

	// HIGH-W3: wildcard *.overview & secret.* rejected remotely and fail closed in requiredMeshPolicyKeysForRpc
	for (const m of ['trace.overview', 'eval.overview', 'memory.overview', 'secret.read', 'secret.prompt.list', 'vault.list', 'tls.status', 'eval.dataset.item.delete', 'eval.run.cancel', 'memory.pin']) {
		assert.equal(isAllowedRemoteRpcMethod(m), false, `${m} must be forbidden remotely`)
		assert.deepEqual(requiredMeshPolicyKeysForRpc(m), ['unknown_rpc'], `${m} must fail closed`)
		assert.equal(isHostAdminRpc(m, {}), true, `${m} must require host admin`)
	}

	// HIGH-W3: all 8 spawn aliases enforce panes_input when command/prompt/harness/nested exec params are present
	for (const m of ['session.workspace.new', 'session.tab.new', 'workspace.open', 'workspace.create', 'workspace.new', 'tab.open', 'tab.create', 'tab.new']) {
		assert.deepEqual(requiredMeshPolicyKeysForRpc(m, {}), ['panes_spawn'], `${m} bare spawn`)
		assert.deepEqual(requiredMeshPolicyKeysForRpc(m, { harness: 'sh' }), ['panes_spawn', 'panes_input'], `${m} with harness=sh`)
		assert.deepEqual(requiredMeshPolicyKeysForRpc(m, { nested: { deep: { command: 'id' } } }), ['panes_spawn', 'panes_input'], `${m} nested command`)
	}
	// Unknown workspace.*/tab.* verb fails closed
	assert.deepEqual(requiredMeshPolicyKeysForRpc('workspace.exfiltrate'), ['unknown_rpc'])
	// Overly deep nesting (>=16) fails closed -> requires panes_input
	let deepObj = { harmless: 1 }
	for (let i = 0; i < 18; i++) deepObj = { next: deepObj }
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.pane.open', deepObj), ['panes_spawn', 'panes_input'])

	// HIGH-W2: HOST_ADMIN_RPC_RE matches newly hardened admin/destructive RPCs
	for (const m of ['settings.get', 'vault.list', 'tls.status', 'memory.delete', 'memory.pin', 'eval.job.create', 'eval.run.start', 'watch.global', 'bindings.info']) {
		assert.equal(HOST_ADMIN_RPC_RE.test(m), true, `HOST_ADMIN_RPC_RE must match ${m}`)
	}

	// MEDIUM-W1: isFsChunkedUploadMutating tracks overwrite / extractZip sessions
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-fs-mut-'))
	try {
		const mut = await startFsChunkedUpload({ dir: tmpDir, name: 'a.zip', size: 10, conflict: 'rename', extractZip: true })
		const safe = await startFsChunkedUpload({ dir: tmpDir, name: 'b.txt', size: 10, conflict: 'rename', extractZip: false })
		const ow = await startFsChunkedUpload({ dir: tmpDir, name: 'c.txt', size: 10, conflict: 'overwrite', extractZip: false })
		assert.equal(isFsChunkedUploadMutating(mut.upload_id), true)
		assert.equal(isFsChunkedUploadMutating(safe.upload_id), false)
		assert.equal(isFsChunkedUploadMutating(ow.upload_id), true)
		abortFsChunkedUpload(mut.upload_id)
		abortFsChunkedUpload(safe.upload_id)
		abortFsChunkedUpload(ow.upload_id)
	} finally {
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}

	// Alert webhook ntfy header CRLF sanitization
	const built = buildWebhookRequest({ kind: 'ntfy', url: 'https://ntfy.example.com/t' }, { title: 'Alert\r\nX-Injected: evil', text: 'hi' })
	assert.equal(built.headers.Title.includes('\r'), false)
	assert.equal(built.headers.Title.includes('\n'), false)

	// Security Review Round 2 Findings 3 & 4:
	// agent.open defaults to 'opencode' -> requires panes_input unless explicitly spawning plain sh
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.open', {}), ['panes_spawn', 'panes_input'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.open', { program: 'sh' }), ['panes_spawn'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('agent.open', { program: 'sh', command: 'id' }), ['panes_spawn', 'panes_input'])
	// session.workspace.open with template / dag_template requires dags_templates
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.workspace.open', { template: 'triage' }), ['panes_spawn', 'dags_templates'])
	assert.deepEqual(requiredMeshPolicyKeysForRpc('session.workspace.create', { dag_template: 'ci' }), ['panes_spawn', 'dags_templates'])
})
