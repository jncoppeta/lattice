import { execFile } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import https from 'node:https'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import zlib from 'node:zlib'
import {
	conflictErrorMessage,
	findHostConflict,
	isBlockedByTailcat,
	machineMode,
	normalizeTailcatAddress
} from './machines-policy.mjs'
import {
	AttachmentError,
	MAX_ATTACHMENT_BYTES,
	abortChunkedUpload,
	appendUploadChunkStream,
	finishChunkedUploadAsync,
	getRegisteredAttachment,
	saveAttachment,
	saveAttachmentStream,
	startChunkedUpload
} from './attachments.mjs'
import {
	defaultRuntimeDir,
	handleRawPtyWs,
	handleScreenStateWs,
	readSeatScreenLines,
	resolvePaneTarget
} from './pty-raw.mjs'
import {
	detectHarnessFromScreen,
	detectLiveSeatProgramFast,
	detectLiveSeatPrograms,
	resolveLiveSeatCwd
} from './harness-detect.mjs'
import {
	FsError,
	abortFsChunkedUpload,
	appendFsUploadChunkStream,
	createDownloadTicket,
	createFsDirectory,
	deleteFsEntries,
	encodeCompactListing,
	finishFsChunkedUpload,
	listDirectory,
	renameFsEntry,
	saveFsUploadRaw,
	startFsChunkedUpload,
	streamFileDownload,
	streamZipArchive,
	verifyDownloadTicket
} from './fs-explorer.mjs'
import {
	disconnectHostTailcat,
	establishHostTailcat,
	getHostTailcatStatus,
	isValidTailcatTarget,
	onHostTailcatChange,
	onHostTailcatWake,
	resolveLatticeCliBinary
} from './tailcat-host.mjs'
import { createMachineSupervisor } from './machine-supervisor.mjs'
import { createWakeDetector } from './wake-detector.mjs'
import { createDeviceRegistry } from './devices.mjs'
import { createPresenceHub } from './presence.mjs'
import { createUsageService } from './usage-metrics.mjs'
import { AgentStatusTracker, extractOscSignalsFromRawChunk } from './agent-status.mjs'
import { createControlBus } from './control-bus.mjs'
import {
	MAX_MESH_HOPS,
	createMeshLinks,
	createRelayEndpoint,
	machineCodeFor,
	machineNameFor,
	machineSlug,
	matchMachine,
	meshTimeoutFor,
	newMachineId
} from './mesh.mjs'
import { syncHarnessIntegrations } from './harness-integration.mjs'
import {
	DEFAULT_LATTICE_PORT,
	defaultRemotePort,
	readNetworkSettings,
	resolveListenPort,
	writeNetworkSettings
} from './lattice-ports.mjs'
import { ensureLocalDaemon } from './ensure-daemon.mjs'

// The SvelteKit UI is optional. The all-in-one `lattice` CLI runs this server
// headless (LATTICE_HEADLESS=1) as the host that remote Web UIs connect to over
// Tailcat/SSH, so it must start without `./build` (ADR-0022). The computed path
// keeps `bun build --compile` from bundling the UI into the host binary.
const headless = process.env.LATTICE_HEADLESS === '1'
let handler = (_req, res) =>
	sendJson(res, 200, {
		lattice_host: true,
		headless: true,
		message: 'Lattice host is running. Connect to it from the Lattice Web UI on another computer.'
	})
if (!headless) {
	const uiHandlerPath = ['.', 'build', 'handler.js'].join('/')
	try {
		;({ handler } = await import(uiHandlerPath))
	} catch (err) {
		console.warn(`lattice: Web UI assets unavailable (${err?.message || err}); serving API only`)
	}
}

if (process.env.LATTICE_SKIP_HARNESS_SYNC !== '1') {
	try {
		syncHarnessIntegrations()
	} catch {
		/* non-fatal startup sync */
	}
}

const bindHost = String(process.env.LATTICE_HOST || process.env.HOST || '127.0.0.1').trim() || '127.0.0.1'
const port = resolveListenPort()
const webSocketPath =
	process.env.LATTICE_WEB_SOCKET === '0' || process.env.LATTICE_WEB_SOCKET === 'off'
		? ''
		: process.env.LATTICE_WEB_SOCKET || path.join(defaultRuntimeDir(), 'web.sock')

function classifyBindScope(host) {
	if (host === '127.0.0.1' || host === '::1' || host === 'localhost') return 'loopback'
	if (/^100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\./.test(host) || /^fd7a:115c:a1e0:/i.test(host)) return 'tailnet'
	if (host === '0.0.0.0' || host === '::') return 'all'
	return 'lan'
}
const bindScope = classifyBindScope(bindHost)

function networkSettingsView(saved = readNetworkSettings()) {
	const envOverride = Boolean(process.env.PORT)
	const effectiveNext = envOverride ? port : saved.listen_port
	return {
		default_port: DEFAULT_LATTICE_PORT,
		active_port: port,
		listen_port: saved.listen_port,
		default_remote_port: saved.default_remote_port,
		env_override: envOverride,
		restart_required: effectiveNext !== port,
		cli_flag: saved.listen_port === DEFAULT_LATTICE_PORT ? null : `--web-port ${saved.listen_port}`
	}
}
const stateDir =
	process.env.LATTICE_STATE_DIR ||
	path.join(process.env.XDG_STATE_HOME || path.join(process.env.HOME || '/tmp', '.local/state'), 'lattice')
const tunnelFile = process.env.LATTICE_TUNNELS || path.join(stateDir, 'web/tunnels.json')
const localMachineFile = path.join(path.dirname(tunnelFile), 'local-machine.json')

function readLocalMachineFile() {
	try {
		const raw = JSON.parse(fs.readFileSync(localMachineFile, 'utf8'))
		return raw && typeof raw === 'object' ? raw : {}
	} catch {
		return {}
	}
}

function writeLocalMachineFile(next) {
	fs.mkdirSync(path.dirname(localMachineFile), { recursive: true, mode: 0o700 })
	fs.writeFileSync(localMachineFile, JSON.stringify(next, null, 2), { mode: 0o600 })
}

function readLocalMachineLabel() {
	const label = String(readLocalMachineFile().label || '').trim().slice(0, 80)
	return label || 'This computer'
}

function writeLocalMachineLabel(label) {
	const clean = String(label || '').trim().slice(0, 80) || 'This computer'
	writeLocalMachineFile({ ...readLocalMachineFile(), label: clean })
	localIdentityCache = null
	broadcastMachinesCatalogNow()
	return clean
}

/**
 * Stable mesh identity of this host: `machine_id` (persisted UUID), `name` (address prefix in
 * `m:w:t:p`; custom label slug, else hostname; `LATTICE_MACHINE_NAME` overrides), and `label`.
 */
let localIdentityCache = null
function localIdentity() {
	if (localIdentityCache) return localIdentityCache
	const raw = readLocalMachineFile()
	let machineId = String(raw.machine_id || '').trim()
	if (!machineId) {
		machineId = newMachineId()
		try {
			writeLocalMachineFile({ ...raw, machine_id: machineId })
		} catch {
			/* read-only state dir: identity lasts for this process */
		}
	}
	const label = readLocalMachineLabel()
	const envName = machineSlug(process.env.LATTICE_MACHINE_NAME || '')
	localIdentityCache = {
		machine_id: machineId,
		code: machineCodeFor(machineId),
		name: envName || machineNameFor(label),
		label,
		hostname: os.hostname()
	}
	return localIdentityCache
}

// Reuse sockets where supported and always disable Nagle's algorithm to avoid 40ms Delayed ACK spikes
const httpAgent = new http.Agent({
	keepAlive: true,
	keepAliveMsecs: 10_000,
	maxSockets: 64,
	maxFreeSockets: 16,
	noDelay: true
})
const httpsAgent = new https.Agent({
	keepAlive: true,
	keepAliveMsecs: 10_000,
	maxSockets: 64,
	maxFreeSockets: 16,
	noDelay: true
})

/**
 * Low-latency pooled HTTP/HTTPS JSON helper backed by `httpAgent`/`httpsAgent`
 * (`keepAlive: true, noDelay: true`). Eliminates per-request TCP handshake RTT (~40ms+
 * over Tailcat/SSH tunnels) on health probes, cross-machine RPCs, and mesh relay traffic.
 * Retries once automatically on stale keep-alive socket resets before any bytes arrive.
 */
function pooledHttpJson(targetUrl, opts = {}, retryCount = 0) {
	const url = targetUrl instanceof URL ? targetUrl : new URL(String(targetUrl))
	const method = String(opts.method || 'GET').toUpperCase()
	const timeoutMs = Math.max(250, Number(opts.timeoutMs) || 15_000)
	const signal = opts.signal || null
	const payload =
		opts.body == null
			? null
			: typeof opts.body === 'string' || Buffer.isBuffer(opts.body)
				? opts.body
				: JSON.stringify(opts.body)
	const reqHeaders = {
		accept: 'application/json',
		...(opts.headers || {})
	}
	if (payload != null) {
		if (!reqHeaders['content-type'] && !reqHeaders['Content-Type']) {
			reqHeaders['content-type'] = 'application/json'
		}
		reqHeaders['content-length'] = String(Buffer.byteLength(payload))
	}
	const isHttps = url.protocol === 'https:'
	const lib = isHttps ? https : http
	const agent = isHttps ? httpsAgent : httpAgent

	return new Promise((resolve, reject) => {
		if (signal?.aborted) {
			reject(signal.reason || new Error('aborted'))
			return
		}
		const t0 = performance.now()
		let settled = false
		let responseStarted = false
		let abortedBySignal = false

		const cleanup = () => {
			if (signal && onAbort) {
				try {
					signal.removeEventListener('abort', onAbort)
				} catch {
					/* ignore */
				}
			}
		}
		const finishOk = (value) => {
			if (settled) return
			settled = true
			cleanup()
			resolve(value)
		}
		const finishErr = (err) => {
			if (settled) return
			settled = true
			cleanup()
			reject(err)
		}

		const req = lib.request(
			url,
			{
				method,
				agent,
				headers: reqHeaders,
				timeout: timeoutMs
			},
			(res) => {
				responseStarted = true
				const chunks = []
				res.on('data', (chunk) => chunks.push(chunk))
				res.on('end', () => {
					const latencyMs = Math.round(performance.now() - t0)
					const raw = Buffer.concat(chunks).toString('utf8')
					let parsed = {}
					if (raw) {
						try {
							parsed = JSON.parse(raw)
						} catch {
							parsed = {}
						}
					}
					const status = res.statusCode || 502
					finishOk({
						ok: status >= 200 && status < 300,
						status,
						body: parsed,
						raw,
						latencyMs
					})
				})
				res.on('error', (err) => finishErr(err))
			}
		)
		req.setNoDelay(true)

		const onAbort = () => {
			abortedBySignal = true
			req.destroy(signal?.reason || new Error('request aborted'))
		}
		if (signal) {
			signal.addEventListener('abort', onAbort, { once: true })
		}

		req.on('timeout', () => {
			req.destroy(new Error(`pooled HTTP timeout after ${timeoutMs}ms`))
		})
		req.on('error', (err) => {
			const code = err?.code || ''
			const staleReset =
				!responseStarted &&
				!abortedBySignal &&
				retryCount === 0 &&
				(code === 'ECONNRESET' || code === 'EPIPE' || /socket hang up/i.test(err?.message || ''))
			if (staleReset) {
				if (settled) return
				settled = true
				cleanup()
				pooledHttpJson(url, opts, 1).then(resolve, reject)
				return
			}
			finishErr(err)
		})

		if (payload != null) req.end(payload)
		else req.end()
	})
}

/** fetch()-compatible adapter backed by `pooledHttpJson` for `createMeshLinks`. */
async function pooledFetchJson(url, init = {}) {
	const res = await pooledHttpJson(url, {
		method: init.method || 'GET',
		headers: init.headers || {},
		body: init.body ?? null,
		timeoutMs: init.timeoutMs || 60_000,
		signal: init.signal || null
	})
	return {
		ok: res.ok,
		status: res.status,
		json: async () => res.body
	}
}

let tunnelsCache = null
let tunnelsMtimeMs = -1
let tunnelsCheckedAt = 0

function readTunnels() {
	const now = Date.now()
	if (tunnelsCache !== null && now - tunnelsCheckedAt < 2_000) {
		return tunnelsCache
	}
	tunnelsCheckedAt = now
	try {
		const stat = fs.statSync(tunnelFile)
		if (tunnelsCache !== null && stat.mtimeMs === tunnelsMtimeMs) {
			return tunnelsCache
		}
		tunnelsCache = JSON.parse(fs.readFileSync(tunnelFile, 'utf8'))
		tunnelsMtimeMs = stat.mtimeMs
		return tunnelsCache
	} catch {
		tunnelsCache = []
		tunnelsMtimeMs = -1
		return tunnelsCache
	}
}

function writeTunnels(list) {
	fs.mkdirSync(path.dirname(tunnelFile), { recursive: true, mode: 0o700 })
	fs.writeFileSync(tunnelFile, JSON.stringify(list, null, 2), { mode: 0o600 })
	tunnelsCache = list
	tunnelsCheckedAt = Date.now()
	try {
		tunnelsMtimeMs = fs.statSync(tunnelFile).mtimeMs
	} catch {
		tunnelsMtimeMs = -1
	}
	broadcastMachinesCatalogNow()
}

function nextTunnelId(list, prefix) {
	for (let n = 1; n < 1000; n += 1) {
		const id = `${prefix}${n}`
		if (!list.some((item) => item.id === id)) return id
	}
	return `${prefix}${Date.now()}`
}

function validSsh(target) {
	return (
		typeof target === 'string' &&
		target.length > 0 &&
		target.length <= 200 &&
		!target.startsWith('-') &&
		(target.match(/@/g) || []).length <= 1 &&
		/^[A-Za-z0-9._@:-]+$/.test(target) &&
		/[A-Za-z0-9]/.test(target)
	)
}

function allocPort(list) {
	let p = 17327
	while (list.some((item) => item.local_port === p)) p += 1
	return p
}

function startTunnel(machine, allMachines = readTunnels()) {
	return machineSupervisor.startTunnel(machine, allMachines)
}

function stopTunnel(id) {
	machineSupervisor.stopMachine(id)
}

function portOpen(p) {
	return new Promise((resolve) => {
		const socket = net.connect({ host: '127.0.0.1', port: p })
		const done = (open) => {
			socket.destroy()
			resolve(open)
		}
		socket.setTimeout(250, () => done(false))
		socket.on('connect', () => done(true))
		socket.on('error', () => done(false))
	})
}

async function waitForPort(p, timeoutMs = 1500) {
	const deadline = Date.now() + timeoutMs
	while (Date.now() < deadline) {
		if (await portOpen(p)) return true
		await new Promise((r) => setTimeout(r, 80))
	}
	return false
}

function cleanTailcatTarget(raw) {
	const cleaned = normalizeTailcatAddress(raw)
	if (!cleaned || !isValidTailcatTarget(cleaned)) return null
	return cleaned
}

async function probeDaemonFingerprint(baseUrl, timeoutMs = 1200) {
	try {
		const res = await fetch(new URL('/api/rpc', baseUrl), {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ method: 'system.info', params: {} }),
			signal: AbortSignal.timeout(timeoutMs)
		})
		if (!res.ok) return null
		const body = await res.json().catch(() => null)
		const info = body?.result
		if (!info || typeof info !== 'object') return null
		if (info.started_at && info.pid && info.runtime_dir) {
			return `${info.runtime_dir}|${info.pid}|${info.started_at}`
		}
		return null
	} catch {
		return null
	}
}

async function fetchUpstreamMachines() {
	// Lattice UI manages remote machines directly with lattice CLI (zero sidecar needed)
	return []
}

const BROTLI_FAST_OPTS = { params: { [zlib.constants.BROTLI_PARAM_QUALITY]: 2 } }
const GZIP_FAST_OPTS = { level: 4 }

function sendJson(res, status, body, req = null) {
	const raw = Buffer.from(JSON.stringify(body), 'utf8')
	const ae = req ? String(req.headers['accept-encoding'] || '') : ''
	if (raw.length >= 2048 && ae.includes('br')) {
		zlib.brotliCompress(raw, BROTLI_FAST_OPTS, (err, compressed) => {
			if (res.writableEnded || res.destroyed) return
			if (err || !compressed) {
				res.writeHead(status, { 'content-type': 'application/json', 'content-length': raw.length })
				res.end(raw)
				return
			}
			res.writeHead(status, {
				'content-type': 'application/json',
				'content-encoding': 'br',
				vary: 'Accept-Encoding',
				'content-length': compressed.length
			})
			res.end(compressed)
		})
		return
	}
	if (raw.length >= 2048 && ae.includes('gzip')) {
		zlib.gzip(raw, GZIP_FAST_OPTS, (err, compressed) => {
			if (res.writableEnded || res.destroyed) return
			if (err || !compressed) {
				res.writeHead(status, { 'content-type': 'application/json', 'content-length': raw.length })
				res.end(raw)
				return
			}
			res.writeHead(status, {
				'content-type': 'application/json',
				'content-encoding': 'gzip',
				vary: 'Accept-Encoding',
				'content-length': compressed.length
			})
			res.end(compressed)
		})
		return
	}
	res.writeHead(status, {
		'content-type': 'application/json',
		'content-length': raw.length
	})
	res.end(raw)
}

async function readBody(req, maxBytes = 4 * 1024 * 1024) {
	const chunks = []
	let total = 0
	for await (const chunk of req) {
		total += chunk.length
		if (total > maxBytes) {
			throw new AttachmentError('body_too_large', `request exceeds ${maxBytes} bytes`, 413)
		}
		chunks.push(chunk)
	}
	return Buffer.concat(chunks)
}

const REMOTE_STRIP_HEADERS = new Set([
	'cookie',
	'x-forwarded-for',
	'x-forwarded-host',
	'x-forwarded-proto',
	'x-real-ip',
	'forwarded',
	'via',
	'keep-alive',
	'proxy-connection'
])

function sanitizeRemoteProxyHeaders(rawHeaders, targetHost, { isUpgrade = false, hasBufferedBody = false } = {}) {
	const out = {}
	for (const [k, v] of Object.entries(rawHeaders || {})) {
		if (v == null) continue
		const lower = k.toLowerCase()
		if (REMOTE_STRIP_HEADERS.has(lower)) continue
		if (!isUpgrade && lower === 'connection') continue
		if (hasBufferedBody && lower === 'transfer-encoding') continue
		out[k] = v
	}
	out.host = targetHost
	return out
}

function isStreamingProxyPath(pathname) {
	return (
		pathname.startsWith('/api/fs/download') ||
		pathname.startsWith('/api/fs/upload') ||
		pathname.startsWith('/api/attachments/')
	)
}

function proxyRequest(req, res, target, body, machineId = null, retryAttempt = 0) {
	const lib = target.protocol === 'https:' ? https : http
	const agent = target.protocol === 'https:' ? httpsAgent : httpAgent
	const headers = machineId
		? sanitizeRemoteProxyHeaders(req.headers, target.host, { hasBufferedBody: Boolean(body) })
		: { ...req.headers, host: target.host }
	if (body) headers['content-length'] = String(body.length)
	const streaming = isStreamingProxyPath(target.pathname)
	const timeoutMs = streaming ? 300_000 : 15_000
	let clientAborted = false
	const canRetryStaleSocket =
		retryAttempt === 0 && (body !== null || req.method === 'GET' || req.method === 'HEAD' || req.method === 'OPTIONS')
	const preq = lib.request(target, { method: req.method, headers, agent, timeout: timeoutMs }, (pres) => {
		const resHeaders = { ...pres.headers }
		if (streaming) resHeaders['x-accel-buffering'] = 'no'
		res.writeHead(pres.statusCode || 502, resHeaders)
		pres.pipe(res)
	})
	preq.setNoDelay(true)
	preq.on('timeout', () => {
		preq.destroy(new Error('remote bridge request timed out'))
	})
	res.on('close', () => {
		if (!res.writableEnded) {
			clientAborted = true
			preq.destroy()
		}
	})
	preq.on('error', (err) => {
		const code = err?.code || ''
		if (
			canRetryStaleSocket &&
			!clientAborted &&
			!res.headersSent &&
			(code === 'ECONNRESET' || code === 'EPIPE' || /socket hang up/i.test(err?.message || ''))
		) {
			// Reused keep-alive socket closed by peer — retry once cleanly without flapping machine health
			proxyRequest(req, res, target, body, machineId, 1)
			return
		}
		if (!clientAborted && machineId) {
			machineSupervisor.noteProxyFailure(machineId, err?.message || 'remote bridge unreachable')
		}
		if (!res.headersSent) sendJson(res, 502, { error: err?.message || 'remote bridge unreachable' })
	})
	if (body) preq.end(body)
	else if (req.method === 'GET' || req.method === 'HEAD') preq.end()
	else req.pipe(preq)
}

function proxyUpgrade(req, socket, head, target, machineId = null) {
	socket.setNoDelay(true)
	socket.setKeepAlive(true, 15_000)
	// Fail fast if a remote machine is offline OR its WebSocket upgrades are known-broken,
	// so Chromium's per-origin WebSocket handshake queue is NEVER stalled behind a dead remote!
	if (machineId) {
		const mState = machineSupervisor.getState(machineId)
		if (mState && (mState.status === 'offline' || mState.ws_ok === false)) {
			try {
				if (!socket.destroyed) {
					socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
				}
			} catch {
				/* ignore */
			}
			socket.destroy()
			return
		}
	}
	const isRemotePresence = Boolean(machineId && target.pathname === '/ws/presence')
	const lib = target.protocol === 'https:' ? https : http
	const headers = machineId
		? sanitizeRemoteProxyHeaders(req.headers, target.host, { isUpgrade: true })
		: { ...req.headers, host: target.host }
	// Keep remote WS upgrade timeout generous enough for Tailcat DERP paths (5s for presence, 6s for PTY)
	// while still failing before stalling Chromium's same-origin WS handshake queue.
	const preq = lib.request(target, {
		method: 'GET',
		headers,
		agent: false,
		timeout: isRemotePresence ? 5_000 : 6_000
	})
	preq.setNoDelay(true)
	let upgraded = false
	const fail = (statusCode, statusText) => {
		if (upgraded) return
		// Never flap or kill a healthy Tailcat/SSH tunnel over a single WS upgrade failure or
		// an older remote lacking WS support; keep-alive `probeBridgeHealth` owns tunnel health.
		try {
			if (!socket.destroyed) {
				socket.write(`HTTP/1.1 ${statusCode} ${statusText}\r\nConnection: close\r\n\r\n`)
			}
		} catch {
			/* ignore */
		}
		socket.destroy()
	}
	preq.on('timeout', () => {
		if (machineId) {
			machineSupervisor.noteWsFailure(
				machineId,
				'Remote WebSocket upgrade timed out — update remote lattice binary and restart host'
			)
		}
		preq.destroy(new Error('remote websocket upgrade timed out'))
	})
	preq.on('upgrade', (pres, remote, remoteHead) => {
		upgraded = true
		remote.setNoDelay(true)
		remote.setKeepAlive(true, 15_000)
		remote.setTimeout(0)
		socket.setTimeout(0)
		let headText = `HTTP/1.1 ${pres.statusCode} ${pres.statusMessage}\r\n`
		for (const [key, value] of Object.entries(pres.headers)) {
			if (value == null) continue
			for (const item of Array.isArray(value) ? value : [value]) headText += `${key}: ${item}\r\n`
		}
		socket.write(`${headText}\r\n`)
		if (remoteHead.length) socket.write(remoteHead)
		if (head.length) remote.write(head)
		remote.pipe(socket)
		socket.pipe(remote)
		remote.on('error', () => socket.destroy())
		socket.on('error', () => remote.destroy())
		remote.on('close', () => socket.destroy())
		socket.on('close', () => remote.destroy())
	})
	preq.on('response', (pres) => {
		pres.resume()
		fail(pres.statusCode || 502, pres.statusMessage || 'Bad Gateway')
	})
	preq.on('error', () => {
		fail(502, 'Bad Gateway')
	})
	preq.end()
}

function tunnelTarget(id, suffix, query) {
	const tunnel = readTunnels().find((item) => item.id === id)
	if (!tunnel) return null
	const cleanSuffix = String(suffix || '').replace(/^\/+/, '')
	const pathName = cleanSuffix ? `/${cleanSuffix}` : '/'
	const queryText = query ? `?${query}` : ''
	const needsWebPort =
		cleanSuffix.startsWith('api/fs/') ||
		cleanSuffix.startsWith('api/attachments/') ||
		cleanSuffix === 'api/panes' ||
		cleanSuffix === 'api/bootstrap' ||
		cleanSuffix === 'api/rpc' ||
		cleanSuffix === 'api/system/metrics' ||
		cleanSuffix === 'api/mesh/poll' ||
		cleanSuffix === 'api/mesh/result' ||
		cleanSuffix === 'api/usage' ||
		cleanSuffix === 'ws/raw' ||
		cleanSuffix === 'ws/presence'
	const effectivePort = needsWebPort
		? machineSupervisor.getEffectiveWebLocalPort(id, tunnel.local_port)
		: machineSupervisor.getEffectiveLocalPort(id, tunnel.local_port)
	return new URL(`http://127.0.0.1:${effectivePort}${pathName}${queryText}`)
}

async function probeLocalDaemonHealth() {
	const t0 = performance.now()
	try {
		const info = await controlBus.dispatch('system.info', {})
		const latencyMs = Math.round(performance.now() - t0)
		return {
			reachable: true,
			daemon_ok: true,
			latency_ms: latencyMs,
			runtime_dir: info?.runtime_dir || defaultRuntimeDir(),
			pid: info?.pid ?? null,
			started_at: info?.started_at ?? null
		}
	} catch (err) {
		return {
			reachable: true,
			daemon_ok: false,
			latency_ms: Math.round(performance.now() - t0),
			runtime_dir: defaultRuntimeDir(),
			error: err instanceof Error ? err.message : 'lattice daemon unreachable'
		}
	}
}

/** `lattice tailcat ping` a remote address: is the peer itself online? */
function pingTailcatPeer(address) {
	return new Promise((resolve) => {
		execFile(
			resolveLatticeCliBinary(),
			['tailcat', 'ping', '--timeout-ms', '5000', address],
			{ timeout: 8000, maxBuffer: 64 * 1024 },
			(err, stdout) => {
				if (err) {
					resolve({ reachable: false, error: err.message })
					return
				}
				try {
					const out = JSON.parse(String(stdout).trim().split('\n').pop() || '{}')
					resolve({ reachable: true, direct: Boolean(out.direct), latency_ms: out.latency_ms ?? null })
				} catch {
					resolve({ reachable: true })
				}
			}
		)
	})
}

function probeWebSocketUpgrade(baseUrl, timeoutMs = 2000) {
	return new Promise((resolve) => {
		let parsed
		try {
			parsed = new URL(baseUrl)
		} catch {
			resolve({ ok: false, error: 'Invalid host URL' })
			return
		}
		const port = Number(parsed.port) || (parsed.protocol === 'https:' ? 443 : 80)
		const host = parsed.hostname || '127.0.0.1'
		let settled = false
		let buf = ''
		const sock = net.connect({ host, port })
		const finish = (ok, error = null) => {
			if (settled) return
			settled = true
			clearTimeout(timer)
			try {
				sock.destroy()
			} catch {
				/* ignore */
			}
			resolve({ ok, error })
		}
		const timer = setTimeout(() => {
			finish(
				false,
				'Remote host HTTP responded, but WebSocket upgrade timed out — update remote lattice binary and restart host'
			)
		}, Math.max(500, Math.min(timeoutMs, 2500)))
		timer.unref?.()
		sock.setNoDelay(true)
		sock.once('connect', () => {
			sock.write(
				`GET /ws/presence HTTP/1.1\r\n` +
					`Host: ${host}:${port}\r\n` +
					`Upgrade: websocket\r\n` +
					`Connection: Upgrade\r\n` +
					`Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n` +
					`Sec-WebSocket-Version: 13\r\n\r\n`
			)
		})
		sock.on('data', (chunk) => {
			buf += chunk.toString('latin1')
			const lineEnd = buf.indexOf('\r\n')
			if (lineEnd === -1 && buf.length < 64) return
			const firstLine = (lineEnd === -1 ? buf : buf.slice(0, lineEnd)).trim()
			if (/^HTTP\/1\.[01]\s+101\b/i.test(firstLine)) {
				finish(true, null)
			} else {
				finish(false, `Remote host rejected WebSocket upgrade (${firstLine || 'empty response'})`)
			}
		})
		sock.once('end', () => {
			finish(
				false,
				'Remote host closed WebSocket upgrade with empty response — update remote lattice binary and restart host'
			)
		})
		sock.once('error', (err) => {
			finish(false, `WebSocket probe failed: ${err.message}`)
		})
	})
}

async function probeBridgeHealth(baseUrl, timeoutMs = 2000) {
	if (!baseUrl || baseUrl === 'local://lattice') {
		return probeLocalDaemonHealth()
	}
	try {
		const res = await pooledHttpJson(new URL('/api/bridge', baseUrl), {
			method: 'GET',
			timeoutMs
		})
		const daemonOk = Boolean(res.body?.daemon_ok)
		let wsOk = true
		let wsError = null
		if (res.ok && daemonOk) {
			const wsRes = await probeWebSocketUpgrade(baseUrl, Math.min(timeoutMs, 2200))
			wsOk = wsRes.ok
			wsError = wsRes.error
		}
		return {
			reachable: res.ok,
			daemon_ok: daemonOk,
			ws_ok: wsOk,
			ws_error: wsError,
			latency_ms: res.latencyMs,
			runtime_dir: res.body?.runtime_dir || null
		}
	} catch {
		return {
			reachable: false,
			daemon_ok: false,
			ws_ok: false,
			ws_error: null,
			latency_ms: null,
			runtime_dir: null
		}
	}
}

const paneInbox = new Map() // seat_id -> Array<{ id, from, to, message, metadata, ts }>

function pushInboxMessage(seatId, entry) {
	const list = paneInbox.get(seatId) || []
	list.push(entry)
	if (list.length > 100) list.splice(0, list.length - 100)
	paneInbox.set(seatId, list)
}

const serverBootId = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 7)}`
const devices = createDeviceRegistry()
let presenceRef = null
const globalSseListeners = new Set()

function emitGlobalSseEvent(ev) {
	if (!ev || globalSseListeners.size === 0) return
	for (const fn of Array.from(globalSseListeners)) {
		try {
			fn(ev)
		} catch {
			globalSseListeners.delete(fn)
		}
	}
}

function buildMachinesCatalogPayload() {
	const saved = readTunnels()
	const states = machineSupervisor ? machineSupervisor.snapshot() : {}
	const extra = saved.map((item) => {
		const mode = machineMode(item)
		const rt = states[item.id]
		const ident = meshLinks?.getIdentity(item.id) || item.mesh_identity || null
		const code = ident?.code || machineCodeFor(ident?.machine_id || item.id)
		return {
			id: item.id,
			code,
			label: item.label,
			name: ident?.name || machineSlug(item.label) || item.id,
			machine_id: ident?.machine_id || null,
			mode,
			ssh: item.ssh,
			tailcat: item.tailcat || (mode === 'tailcat' ? item.endpoint : undefined),
			endpoint: item.tailcat || item.endpoint,
			remote_port: item.remote_port || DEFAULT_LATTICE_PORT,
			enabled: true,
			status: rt?.status || 'reconnecting',
			tunnel_open: rt ? rt.tunnel_open : false,
			daemon_ok: rt ? rt.daemon_ok : false,
			ws_ok: rt ? rt.ws_ok !== false : true,
			latency_ms: rt?.latency_ms ?? null,
			direct: rt?.direct ?? null,
			peer_endpoint: rt?.peer_endpoint ?? null,
			derp_region: rt?.derp_region ?? null,
			last_error: rt?.last_error ?? null,
			retry_in_ms: rt?.retry_in_ms ?? null,
			last_seen_at: rt?.last_seen_at ?? null
		}
	})
	const localRt = states.local
	const self = localIdentity()
	return {
		local: {
			id: 'local',
			code: self.code,
			label: readLocalMachineLabel(),
			name: self.name,
			machine_id: self.machine_id,
			status: localRt?.status || 'connected',
			daemon_ok: localRt ? localRt.daemon_ok : true,
			latency_ms: localRt?.latency_ms ?? null,
			last_error: localRt?.last_error ?? null,
			last_seen_at: localRt?.last_seen_at ?? null
		},
		machines: extra
	}
}

function broadcastMachinesCatalogNow() {
	if (!presenceRef) return
	presenceRef.broadcastMachinesCatalog(buildMachinesCatalogPayload())
}

function broadcastDevicesUpdateNow(action = 'updated') {
	if (!presenceRef) return
	presenceRef.broadcastDevicesUpdate({ action })
}

const usageService = createUsageService({
	cacheFile: path.join(path.dirname(tunnelFile), 'usage-cache.json'),
	onUpdate: (report) => presenceRef?.broadcastUsage(report)
})
const agentStatus = new AgentStatusTracker({
	onChange: (statuses) => presence.broadcastStatuses(statuses)
})
let machineSupervisor = null
let controlBusRef = null
/** Hub-side relay links to connected remotes (see web/mesh.mjs) */
let meshLinks = null
const presence = createPresenceHub({
	devices,
	getBootId: () => serverBootId,
	getAgentStatuses: () => agentStatus.snapshot(),
	getMachineStates: () => (machineSupervisor ? machineSupervisor.snapshot() : {}),
	getMachinesCatalog: () => buildMachinesCatalogPayload(),
	getDags: () => (controlBusRef ? controlBusRef.getDagMap() : {}),
	getWatches: () =>
		controlBusRef
			? {
					global_enabled: controlBusRef.isWatchesEnabled(),
					watches: controlBusRef.getWatches(),
					kills: controlBusRef.getWatchKills()
				}
			: { global_enabled: true, watches: [], kills: [] },
	getUsage: () => usageService.cachedReport(),
	onBroadcast: (msg) => {
		// Mirror all live presence/machine/device/usage/status/dag/watch broadcasts onto SSE `/api/events`
		// (skip `session_snapshot` since `controlBus.publishSessionChange` already emits it on SSE with `doc`)
		if (!msg || msg.type === 'session_snapshot') return
		emitGlobalSseEvent({ kind: msg.type, ...msg, boot_id: serverBootId, ts: Date.now() })
	}
})
presenceRef = presence
machineSupervisor = createMachineSupervisor({
	getMachines: () => readTunnels(),
	localBridgeUrl: 'local://lattice',
	probeHealth: probeBridgeHealth,
	onChange: (machines) => {
		// Only push lightweight machine_states on health transitions (catalog is pushed on
		// add/rename/remove) so the UI never rebuilds its computers array or flickers on probes!
		presence.broadcastMachineStates(machines)
		meshLinks?.sync()
	},
	hasViewers: () => presence.snapshotViewers().length > 0,
	pingTailcat: pingTailcatPeer
})
const wakeDetector = createWakeDetector({
	onWake: () => {
		machineSupervisor.onHostWake()
		onHostTailcatWake()
		usageService.refreshInBackground(false)
	}
})
onHostTailcatChange(() => {
	void machineSupervisor.probeMachine('local')
	broadcastMachinesCatalogNow()
})

async function addRemoteMachine(payload) {
	const list = readTunnels()
	const upstreamMachines = await fetchUpstreamMachines()
	const allExisting = [...upstreamMachines, ...list]
	const label = String(payload.label || 'remote').trim().slice(0, 80)
	if (!label) {
		const err = new Error('label is required')
		err.status = 400
		throw err
	}

	const rawMode = String(payload.mode || '').trim().toLowerCase()
	if (rawMode === 'opentunnel') {
		const err = new Error('OpenTunnel has been removed; connect via ssh or tailcat instead')
		err.status = 400
		throw err
	}

	const mode = rawMode === 'tailcat' || (!rawMode && (payload.tailcat || payload.endpoint)) ? 'tailcat' : 'ssh'
	const remotePort = Number(payload.remote_port) || defaultRemotePort()

	if (mode === 'tailcat') {
		const tailcatAddr = cleanTailcatTarget(payload.tailcat || payload.endpoint || payload.target || '')
		if (!tailcatAddr) {
			const err = new Error('Tailcat requires a valid tc... address or DNS name')
			err.status = 400
			throw err
		}
		const candidate = {
			id: nextTunnelId(list, 'tc'),
			label,
			mode: 'tailcat',
			tailcat: tailcatAddr,
			endpoint: tailcatAddr,
			remote_port: remotePort,
			local_port: allocPort(list)
		}
		const preConflict = findHostConflict(allExisting, candidate)
		if (preConflict) {
			const err = new Error(conflictErrorMessage(preConflict, 'tailcat'))
			err.status = 409
			throw err
		}
		const next = [...list, candidate]
		writeTunnels(next)
		await startTunnel(candidate, allExisting)
		const effectivePort = machineSupervisor.getEffectiveLocalPort(candidate.id, candidate.local_port)
		if (await waitForPort(effectivePort, 3500)) {
			const fingerprint = await probeDaemonFingerprint(`http://127.0.0.1:${effectivePort}`, 1500)
			if (fingerprint) {
				candidate.daemon_fingerprint = fingerprint
				const fpConflict = findHostConflict(allExisting, candidate)
				if (fpConflict) {
					stopTunnel(candidate.id)
					writeTunnels(list)
					const err = new Error(conflictErrorMessage(fpConflict, 'tailcat'))
					err.status = 409
					throw err
				}
				writeTunnels([...list, candidate])
			}
		}
		const live = await machineSupervisor.probeMachine(candidate.id)
		return { ...candidate, ...(live || {}) }
	}

	const sshTarget = String(payload.ssh || payload.target || '').trim()
	if (!validSsh(sshTarget)) {
		const err = new Error('ssh target must be a valid host (e.g. user@host)')
		err.status = 400
		throw err
	}
	const candidate = {
		id: nextTunnelId(list, 's'),
		label,
		mode: 'ssh',
		ssh: sshTarget,
		remote_port: remotePort,
		local_port: allocPort(list)
	}
	const preConflict = findHostConflict(allExisting, candidate)
	if (preConflict) {
		const err = new Error(conflictErrorMessage(preConflict, 'ssh'))
		err.status = 409
		throw err
	}
	const next = [...list, candidate]
	writeTunnels(next)
	await startTunnel(candidate, allExisting)
	const effectivePort = machineSupervisor.getEffectiveLocalPort(candidate.id, candidate.local_port)
	if (await waitForPort(effectivePort, 2000)) {
		const fingerprint = await probeDaemonFingerprint(`http://127.0.0.1:${effectivePort}`, 1000)
		if (fingerprint) {
			candidate.daemon_fingerprint = fingerprint
			const fpConflict = findHostConflict(allExisting, candidate)
			if (fpConflict) {
				stopTunnel(candidate.id)
				writeTunnels(list)
				const err = new Error(conflictErrorMessage(fpConflict, 'ssh'))
				err.status = 409
				throw err
			}
			writeTunnels([...list, candidate])
		}
	}
	const live = await machineSupervisor.probeMachine(candidate.id)
	return { ...candidate, ...(live || {}) }
}

// ── Machine mesh: `m:w:t:p` routing across hosts ─────────────────────────────
// Downstream: an upstream hub long-polls `/api/mesh/poll` and executes what this host queues.
// Upstream: this host polls every connected remote so those remotes can route through it.
const MESH_ENABLED = process.env.LATTICE_MESH !== '0'
const relayEndpoint = createRelayEndpoint()

function tunnelIsOpen(id) {
	const st = machineSupervisor ? machineSupervisor.snapshot()[id] : null
	return Boolean(st && (st.tunnel_open || st.status === 'connected' || st.status === 'degraded'))
}

function meshTunnelDirectory() {
	return readTunnels().map((t) => ({
		id: t.id,
		label: t.label,
		identity: meshLinks?.getIdentity(t.id) || t.mesh_identity || null
	}))
}

function meshDirectory() {
	return { self: localIdentity(), tunnels: meshTunnelDirectory(), peers: relayEndpoint.listPeers() }
}

async function forwardViaTunnelOnce(tunnelId, method, params, timeoutMs) {
	if (!tunnelIsOpen(tunnelId)) throw new Error(`machine ${tunnelId} is not connected`)
	const target = tunnelTarget(tunnelId, '/api/rpc', '')
	if (!target) throw new Error(`machine ${tunnelId} has no active tunnel endpoint`)
	const res = await pooledHttpJson(target, {
		method: 'POST',
		body: { method, params },
		timeoutMs: Math.max(1_000, timeoutMs || meshTimeoutFor(method, params))
	})
	const body = res.body || {}
	if (!res.ok || body.error) {
		throw new Error(body?.error?.message || body?.error || `remote HTTP ${res.status}`)
	}
	return body.result ?? body
}

async function forwardViaTunnel(tunnelId, method, params, timeoutMs) {
	try {
		return await forwardViaTunnelOnce(tunnelId, method, params, timeoutMs)
	} catch (err) {
		const isClose =
			method === 'session.workspace.close' ||
			method === 'session.tab.close' ||
			method === 'session.pane.close'
		if (!isClose || !/cannot close the last/i.test(err?.message || '')) {
			throw err
		}
		// Compatibility fallback for older remote hosts: open a fresh workspace + shell first, then close.
		const opened = await forwardViaTunnelOnce(
			tunnelId,
			'session.workspace.open',
			{ name: 'shell' },
			timeoutMs
		)
		const retried = await forwardViaTunnelOnce(tunnelId, method, params, timeoutMs)
		return {
			...(retried && typeof retried === 'object' ? retried : { ok: true }),
			respawned: true,
			respawned_workspace_id: opened?.workspace_id || null
		}
	}
}

/** Deliver `method` to a resolved machine (self / tunnel / relay-through-hub). */
async function meshForward(match, method, params, { timeoutMs } = {}) {
	const deadline = timeoutMs || meshTimeoutFor(method, params)
	if (match.kind === 'self') return controlBus.dispatch(method, params)
	if (match.kind === 'tunnel') return forwardViaTunnel(match.id, method, params, deadline)
	if (match.kind === 'relay') {
		return relayEndpoint.request(match.via, { to: match.machine_id, method, params }, { timeoutMs: deadline })
	}
	throw new Error(`cannot route to machine kind ${match.kind}`)
}

/** Remote machines this host can reach right now (deduped; direct tunnels win over relays). */
function meshListMachines() {
	const dir = meshDirectory()
	const out = []
	const seen = new Set([dir.self.machine_id])
	for (const t of dir.tunnels) {
		if (!tunnelIsOpen(t.id)) continue
		const mid = t.identity?.machine_id || null
		if (mid && seen.has(mid)) continue
		if (mid) seen.add(mid)
		out.push({
			kind: 'tunnel',
			id: t.id,
			code: t.identity?.code || machineCodeFor(mid || t.id),
			name: t.identity?.name || machineSlug(t.label) || t.id,
			machine_id: mid,
			label: t.label
		})
	}
	const relays = dir.peers.slice().sort((a, b) => (a.hops || 1) - (b.hops || 1))
	for (const p of relays) {
		if (seen.has(p.machine_id)) continue
		seen.add(p.machine_id)
		out.push({
			kind: 'relay',
			via: p.via,
			code: p.code || machineCodeFor(p.machine_id || p.name),
			name: p.name,
			machine_id: p.machine_id,
			label: p.label || ''
		})
	}
	return out
}

function meshDescribe() {
	const self = localIdentity()
	const hubs = new Map(relayEndpoint.listHubs().map((h) => [h.machine_id, h]))
	const reachable = meshListMachines()
	const rows = [{ name: self.name, code: self.code, kind: 'self', machine_id: self.machine_id, label: self.label, connected: true }]
	for (const t of meshTunnelDirectory()) {
		rows.push({
			name: t.identity?.name || machineSlug(t.label) || t.id,
			code: t.identity?.code || machineCodeFor(t.identity?.machine_id || t.id),
			kind: 'tunnel',
			id: t.id,
			label: t.label,
			machine_id: t.identity?.machine_id || null,
			connected: tunnelIsOpen(t.id)
		})
	}
	for (const m of reachable) {
		if (m.kind !== 'relay') continue
		rows.push({ ...m, via_name: hubs.get(m.via)?.name || m.via, connected: true })
	}
	return rows
}

/** What this hub tells remote `remoteId` it can route to on its behalf. */
function meshAdvertisePeers(remoteId, remoteIdentity) {
	const self = localIdentity()
	const byId = new Map()
	const put = (p) => {
		if (!p.machine_id || p.machine_id === remoteIdentity?.machine_id) return
		const prev = byId.get(p.machine_id)
		if (!prev || (p.hops || 1) < (prev.hops || 1)) byId.set(p.machine_id, p)
	}
	put({ machine_id: self.machine_id, name: self.name, label: self.label, aliases: [], hops: 1 })
	for (const t of meshTunnelDirectory()) {
		if (t.id === remoteId || !t.identity?.machine_id || !tunnelIsOpen(t.id)) continue
		put({ machine_id: t.identity.machine_id, name: t.identity.name, label: t.label, aliases: [machineSlug(t.label)], hops: 2 })
	}
	for (const p of relayEndpoint.listPeers()) {
		put({ machine_id: p.machine_id, name: p.name, label: p.label, aliases: p.aliases || [], hops: (p.hops || 1) + 1 })
	}
	return Array.from(byId.values())
}

/** A remote asked this hub to route a request (`to` = destination machine_id or name). */
async function meshExecuteRelayed(req) {
	const params = req?.params && typeof req.params === 'object' ? req.params : {}
	const hops = Number(params._hops) || 0
	if (hops > MAX_MESH_HOPS) throw new Error('mesh hop limit exceeded')
	const match = matchMachine(req.to, meshDirectory())
	if (!match) throw new Error(`${localIdentity().name} cannot route to machine ${req.to}`)
	return meshForward(match, String(req.method || ''), { ...params, _hops: hops + 1 })
}

meshLinks = createMeshLinks({
	listRemotes: () =>
		readTunnels()
			.filter((t) => tunnelIsOpen(t.id))
			.map((t) => {
				const u = tunnelTarget(t.id, 'api/mesh/poll', '')
				return u ? { id: t.id, baseUrl: u.origin } : null
			})
			.filter(Boolean),
	identity: () => localIdentity(),
	advertisePeers: meshAdvertisePeers,
	execute: meshExecuteRelayed,
	fetchImpl: pooledFetchJson,
	onIdentity: (remoteId, ident) => {
		// Persist so routing by the remote's own name works before the first poll after a restart
		const list = readTunnels()
		const t = list.find((x) => x.id === remoteId)
		if (!t) return
		if (t.mesh_identity?.machine_id === ident.machine_id && t.mesh_identity?.name === ident.name) return
		t.mesh_identity = { machine_id: ident.machine_id, name: ident.name, label: ident.label || '' }
		writeTunnels(list)
	},
	log: (line) => {
		if (process.env.LATTICE_MESH_DEBUG === '1') console.warn(line)
	}
})

const meshBridge = {
	identity: () => localIdentity(),
	resolveMachine: (ref) => matchMachine(ref, meshDirectory()),
	forward: meshForward,
	listMachines: meshListMachines,
	describe: meshDescribe,
	describeNames: () => meshDescribe().map((m) => m.name).join(', ')
}

const controlBus = createControlBus({
	devices,
	presence,
	agentStatus,
	machines: {
		list: async () => {
			const list = readTunnels()
			const snap = machineSupervisor.snapshot()
			const hostTailcat = await getHostTailcatStatus()
			const self = localIdentity()
			return {
				local: {
					id: 'local',
					code: self.code,
					name: self.name,
					machine_id: self.machine_id,
					label: readLocalMachineLabel(),
					host_tailcat: hostTailcat,
					...(snap.local || { status: 'connected', daemon_ok: true })
				},
				machines: list.map((m) => {
					const ident = meshLinks?.getIdentity(m.id) || m.mesh_identity || null
					return {
						...m,
						code: ident?.code || machineCodeFor(ident?.machine_id || m.id),
						name: ident?.name || machineSlug(m.label) || m.id,
						machine_id: ident?.machine_id || null,
						...(snap[m.id] || {})
					}
				})
			}
		},
		add: (payload) => addRemoteMachine(payload || {}),
		status: async (id) => {
			if (id === 'local') {
				const [st, hostTailcat] = await Promise.all([
					machineSupervisor.probeMachine('local'),
					getHostTailcatStatus()
				])
				return { id: 'local', label: readLocalMachineLabel(), host_tailcat: hostTailcat, ...st }
			}
			const list = readTunnels()
			const m = list.find((item) => item.id === id || String(item.label || '').toLowerCase() === String(id).toLowerCase())
			if (!m) throw new Error(`unknown machine: ${id}`)
			const st = await machineSupervisor.probeMachine(m.id)
			return { ...m, ...st }
		},
		reconnect: async (id) => {
			if (!id) throw new Error('machine id required')
			const list = readTunnels()
			const found = id === 'local' ? null : list.find((item) => item.id === id || String(item.label || '').toLowerCase() === String(id).toLowerCase())
			const resolvedId = found ? found.id : id
			if (resolvedId === 'local') onHostTailcatWake()
			const st = await machineSupervisor.retryNow(resolvedId)
			return { id: resolvedId, ...st }
		},
		rename: (id, label) => {
			const clean = String(label || '').trim()
			if (!clean) throw new Error('label required')
			if (id === 'local') {
				return { id: 'local', label: writeLocalMachineLabel(clean) }
			}
			const list = readTunnels()
			const m = list.find((item) => item.id === id || String(item.label || '').toLowerCase() === String(id).toLowerCase())
			if (!m) throw new Error(`unknown machine: ${id}`)
			m.label = clean.slice(0, 80)
			writeTunnels(list)
			return m
		},
		remove: (id) => {
			if (!id || id === 'local') throw new Error('cannot remove local machine')
			const list = readTunnels()
			const idx = list.findIndex((item) => item.id === id || String(item.label || '').toLowerCase() === String(id).toLowerCase())
			if (idx === -1) throw new Error(`unknown machine: ${id}`)
			const [removed] = list.splice(idx, 1)
			writeTunnels(list)
			machineSupervisor.stopMachine(removed.id)
			return { removed }
		},
		tailcatStatus: () => getHostTailcatStatus(),
		tailcatStart: ({ regenerate = false, target_port } = {}) =>
			establishHostTailcat({
				targetPort: Number(target_port) || port,
				regenerate: Boolean(regenerate)
			}),
		tailcatStop: ({ remove_identity = false } = {}) =>
			disconnectHostTailcat({ removeIdentity: Boolean(remove_identity) })
	},
	mesh: MESH_ENABLED ? meshBridge : null,
	forwardToMachine: async (machineRef, method, params, { timeoutMs } = {}) => {
		const match = matchMachine(machineRef, meshDirectory())
		if (!match) throw new Error(`unknown machine: ${machineRef} (known: ${meshBridge.describeNames()})`)
		return meshForward(match, method, params, { timeoutMs })
	},
	getBindingsInfo: () => ({
		web_http: `http://${bindHost}:${port}`,
		web_sock: webSocketPath || null,
		bind_host: bindHost,
		bind_scope: bindScope
	}),
	onInboxMessage: (seatId, entry) => pushInboxMessage(seatId, entry),
	getInbox: (seatId) => {
		if (!seatId) {
			const out = {}
			for (const [k, v] of paneInbox.entries()) out[k] = v.slice()
			return out
		}
		return (paneInbox.get(seatId) || []).slice()
	},
	clearInbox: (seatId) => {
		if (seatId) paneInbox.delete(seatId)
		else paneInbox.clear()
	}
})
controlBusRef = controlBus
controlBus.startBusSocket()
if (MESH_ENABLED) {
	meshLinks.start()
	const meshSyncTimer = setInterval(() => meshLinks.sync(), 5_000)
	meshSyncTimer.unref?.()
}

// Adaptive Event-Driven Status Monitor:
// - 450ms cadence while any seat is working/blocked or had live PTY activity within 6s
// - Relaxes to 8000ms idle safety sweep when 0 seats are working and no PTY bytes moved
// - Sleeps completely (0 timer wakeups) when 0 viewers are connected; wakes in 160ms on PTY activity
let statusPollInFlight = false
let statusMonitorTimer = null
let statusMonitorDueAt = 0
let lastPtyActivityAt = 0
let lastPolledPtyActivityAt = -1
let lastStatusPollAt = 0

function noteLivePtyActivity() {
	const now = Date.now()
	lastPtyActivityAt = now
	if (presence.snapshotViewers().length === 0 || statusPollInFlight) return
	// Avoid clearing & re-arming setTimeout on every keystroke/chunk during active bursts:
	// only accelerate when no timer is armed or the next scheduled sweep is >260ms away!
	if (!statusMonitorTimer || statusMonitorDueAt > now + 260) {
		scheduleStatusMonitor(160)
	}
}

function nextStatusDelayMs() {
	const recentlyActive = Date.now() - lastPtyActivityAt < 6000
	if (agentStatus.hasWorkingSeats() || recentlyActive) return 450
	return 8000
}

function scheduleStatusMonitor(overrideMs = null) {
	if (presence.snapshotViewers().length === 0) {
		if (statusMonitorTimer) {
			clearTimeout(statusMonitorTimer)
			statusMonitorTimer = null
			statusMonitorDueAt = 0
		}
		return
	}
	const delay = overrideMs ?? nextStatusDelayMs()
	if (statusMonitorTimer) {
		if (overrideMs === null) return
		clearTimeout(statusMonitorTimer)
	}
	statusMonitorDueAt = Date.now() + delay
	statusMonitorTimer = setTimeout(async () => {
		statusMonitorTimer = null
		statusMonitorDueAt = 0
		await pollAgentStatuses()
		scheduleStatusMonitor()
	}, delay)
	statusMonitorTimer.unref?.()
}

async function pollAgentStatuses({ force = false } = {}) {
	if (statusPollInFlight) return agentStatus.snapshot()
	const now = Date.now()
	if (
		!force &&
		lastStatusPollAt > 0 &&
		lastPtyActivityAt === lastPolledPtyActivityAt &&
		!agentStatus.hasWorkingSeats() &&
		now - lastStatusPollAt < 7500
	) {
		return agentStatus.snapshot()
	}
	statusPollInFlight = true
	try {
		const doc = await controlBus.getEnrichedSession({ fresh: true })
		lastPolledPtyActivityAt = lastPtyActivityAt
		lastStatusPollAt = Date.now()
		if (!doc || !Array.isArray(doc.workspaces)) return agentStatus.snapshot()
		const validSeats = new Set()
		for (const ws of doc.workspaces) {
			for (const tab of ws.tabs || []) {
				for (const pane of tab.panes || []) {
					if (!pane.seat_id) continue
					validSeats.add(pane.seat_id)
				}
			}
		}
		agentStatus.pruneSeats(validSeats)
		return agentStatus.snapshot()
	} catch {
		return agentStatus.snapshot()
	} finally {
		statusPollInFlight = false
	}
}

function publicOriginForRequest(req) {
	const proto =
		String(req.headers['x-forwarded-proto'] || '').split(',')[0].trim() ||
		(req.socket?.encrypted ? 'https' : 'http')
	const host =
		String(req.headers['x-forwarded-host'] || '').split(',')[0].trim() ||
		String(req.headers.host || `127.0.0.1:${port}`).trim()
	return `${proto}://${host}`
}

const server = http.createServer(async (req, res) => {
	const url = new URL(req.url || '/', 'http://127.0.0.1')
	try {
		// Fast local liveness check for browser offline verification (works even if lattice daemon is restarting)
		if (url.pathname === '/api/health' && req.method === 'GET') {
			sendJson(res, 200, { ok: true, ts: Date.now(), boot_id: serverBootId })
			return
		}
		// Public auth status & pairing redemption endpoints
		if (url.pathname === '/api/auth/me' && req.method === 'GET') {
			const auth = devices.authenticateRequest(req)
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, auth)
			return
		}
		if (url.pathname === '/api/devices/pair' && req.method === 'POST') {
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			try {
				const wantsToken =
					Boolean(payload.return_token) ||
					/\bapplication\/json\b/i.test(String(req.headers['x-lattice-cli'] || ''))
				const result = devices.redeemPairingCode({
					code: payload.code,
					label: payload.label,
					kind: payload.kind,
					userAgent: String(req.headers['user-agent'] || ''),
					confirmImmediately: wantsToken
				})
				res.setHeader('set-cookie', devices.buildCookieHeader(result.token, req))
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 200, {
					ok: true,
					device: result.device,
					unconfirmed: result.unconfirmed,
					...(wantsToken ? { token: result.token } : {})
				})
			} catch (err) {
				sendJson(res, err?.status || 401, {
					error: err instanceof Error ? err.message : 'pairing failed'
				})
			}
			return
		}

		// Gate all other /api/* requests (except /api/health and valid signed fs download tickets) when remote enrollment is active
		const isTicketedFsDownload =
			(req.method === 'GET' || req.method === 'HEAD') &&
			(url.pathname === '/api/fs/download' || url.pathname === '/api/fs/download-zip') &&
			Boolean(url.searchParams.get('ticket')) &&
			Boolean(
				verifyDownloadTicket(url.searchParams.get('ticket'), {
					kind: url.pathname === '/api/fs/download-zip' ? 'zip' : 'file',
					path: url.searchParams.get('path') || ''
				})
			)
		const reqAuth = url.pathname.startsWith('/api/') ? devices.authenticateRequest(req) : null
		if (
			url.pathname.startsWith('/api/') &&
			url.pathname !== '/api/health' &&
			!isTicketedFsDownload &&
			reqAuth &&
			!reqAuth.authenticated
		) {
			sendJson(res, 401, { error: 'Device enrollment required', auth: reqAuth })
			return
		}

		// --- Remote Linux File Explorer API (`/api/fs/*`) ---
		if (url.pathname.startsWith('/api/fs/')) {
			const isMutatingFs = req.method === 'POST' || req.method === 'PUT' || req.method === 'DELETE'
			if (isMutatingFs) {
				const fetchSite = String(req.headers['sec-fetch-site'] || '').toLowerCase()
				if (fetchSite === 'cross-site') {
					sendJson(res, 403, { error: 'Cross-site filesystem mutation blocked', code: 'CSRF_BLOCKED' })
					return
				}
			}

			const resolvePaneLiveDir = async (seatIdParam, targetParam, fallbackCwd) => {
				let seatId = seatIdParam || ''
				let seatCwd = fallbackCwd || null
				if (seatId || targetParam) {
					const doc = await controlBus.getEnrichedSession()
					const resolved = resolvePaneTarget(doc, targetParam || seatId)
					if (resolved) {
						seatId = resolved.seat_id || seatId
						if (!seatCwd && resolved.pane?.cwd) seatCwd = resolved.pane.cwd
						if (!seatCwd && resolved.workspace?.path) seatCwd = resolved.workspace.path
					}
					return resolveLiveSeatCwd(seatId, { fallbackCwd: seatCwd, sessionDoc: doc })
				}
				return resolveLiveSeatCwd(null, { fallbackCwd: seatCwd })
			}

			if (url.pathname === '/api/fs/cwd' && req.method === 'GET') {
				const info = await resolvePaneLiveDir(
					url.searchParams.get('seat_id') || url.searchParams.get('pane_id') || '',
					url.searchParams.get('target') || '',
					url.searchParams.get('cwd') || ''
				)
				sendJson(res, 200, info, req)
				return
			}

			if (url.pathname === '/api/fs/list' && req.method === 'GET') {
				let rawPath = url.searchParams.get('path') || ''
				let cwdInfo = null
				if (!rawPath) {
					cwdInfo = await resolvePaneLiveDir(
						url.searchParams.get('seat_id') || url.searchParams.get('pane_id') || '',
						url.searchParams.get('target') || '',
						url.searchParams.get('cwd') || ''
					)
					rawPath = cwdInfo.cwd
				}
				const hidden = url.searchParams.get('hidden') !== '0'
				const limit = Number(url.searchParams.get('limit')) || 2000
				const compact = url.searchParams.get('compact') === '1'
				const listing = await listDirectory(rawPath, { hidden, limit })
				if (cwdInfo) {
					listing.cwdSource = cwdInfo.source
					listing.hostname = cwdInfo.hostname
				}
				if (listing.etag) {
					res.setHeader('etag', listing.etag)
					if (req.headers['if-none-match'] === listing.etag && !cwdInfo) {
						res.writeHead(304, { etag: listing.etag, 'cache-control': 'no-cache' })
						res.end()
						return
					}
				}
				res.setHeader('cache-control', 'no-cache')
				sendJson(res, 200, compact ? encodeCompactListing(listing) : listing, req)
				return
			}

			if (url.pathname === '/api/fs/download' && (req.method === 'GET' || req.method === 'HEAD')) {
				const rawPath = url.searchParams.get('path') || ''
				if (!rawPath) {
					sendJson(res, 400, { error: 'path query parameter is required', code: 'MISSING_PATH' })
					return
				}
				const inline = url.searchParams.get('inline') === '1'
				await streamFileDownload(req, res, rawPath, { inline, headOnly: req.method === 'HEAD' })
				return
			}

			if (url.pathname === '/api/fs/download-ticket' && req.method === 'POST') {
				const raw = await readBody(req)
				const payload = JSON.parse(raw.toString('utf8') || '{}')
				const kind = payload.kind === 'zip' || Array.isArray(payload.paths) ? 'zip' : 'file'
				const ticket = createDownloadTicket({
					kind,
					path: payload.path,
					paths: payload.paths,
					name: payload.name
				})
				sendJson(res, 200, ticket, req)
				return
			}

			if (url.pathname === '/api/fs/download-zip' && req.method === 'GET') {
				const ticketParam = url.searchParams.get('ticket') || ''
				let paths = []
				let name = url.searchParams.get('name') || ''
				if (ticketParam) {
					const verified = verifyDownloadTicket(ticketParam, { kind: 'zip' })
					if (!verified) {
						sendJson(res, 401, { error: 'Invalid or expired download ticket', code: 'INVALID_TICKET' })
						return
					}
					paths = verified.paths
					if (!name && verified.name) name = verified.name
				} else {
					const singlePaths = url.searchParams.getAll('path')
					const jsonPaths = url.searchParams.get('paths')
					if (jsonPaths) {
						try {
							const parsed = JSON.parse(jsonPaths)
							if (Array.isArray(parsed)) paths.push(...parsed)
						} catch {
							paths.push(jsonPaths)
						}
					}
					if (singlePaths.length) paths.push(...singlePaths)
				}
				await streamZipArchive(res, paths, name)
				return
			}

			if (url.pathname === '/api/fs/download-zip' && req.method === 'POST') {
				const raw = await readBody(req)
				let payload = {}
				const ct = String(req.headers['content-type'] || '')
				if (ct.includes('application/x-www-form-urlencoded')) {
					const params = new URLSearchParams(raw.toString('utf8'))
					payload.name = params.get('name') || ''
					const rawPaths = params.get('paths') || '[]'
					try {
						payload.paths = JSON.parse(rawPaths)
					} catch {
						payload.paths = params.getAll('path')
					}
				} else {
					payload = JSON.parse(raw.toString('utf8') || '{}')
				}
				if (payload.mode === 'ticket') {
					const ticket = createDownloadTicket({ kind: 'zip', paths: payload.paths, name: payload.name })
					sendJson(res, 200, ticket, req)
					return
				}
				await streamZipArchive(res, payload.paths, payload.name || '')
				return
			}

			if (url.pathname === '/api/fs/upload/raw' && req.method === 'POST') {
				const result = await saveFsUploadRaw(req, {
					dir: url.searchParams.get('dir') || '',
					name: url.searchParams.get('name') || url.searchParams.get('filename') || 'file',
					relPath: url.searchParams.get('rel_path') || '',
					conflict: url.searchParams.get('conflict') || 'rename',
					extractZip: url.searchParams.get('extract_zip') === '1'
				})
				sendJson(res, 201, result, req)
				return
			}

			if (url.pathname === '/api/fs/upload/start' && req.method === 'POST') {
				const raw = await readBody(req)
				const payload = JSON.parse(raw.toString('utf8') || '{}')
				const directUploadChunk = reqAuth?.via === 'local' ? 2 * 1024 * 1024 : 768 * 1024
				const result = await startFsChunkedUpload({
					dir: payload.dir || '',
					name: payload.name || 'file',
					relPath: payload.rel_path || '',
					size: payload.size || 0,
					conflict: payload.conflict || 'rename',
					extractZip: Boolean(payload.extract_zip),
					chunkBytes: directUploadChunk
				})
				sendJson(res, 201, result, req)
				return
			}

			const fsUploadMatch = url.pathname.match(/^\/api\/fs\/upload\/([a-f0-9]{24})(?:\/(finish))?$/)
			if (fsUploadMatch) {
				const uploadId = fsUploadMatch[1]
				const action = fsUploadMatch[2] || ''
				if (!action && req.method === 'PUT') {
					const offsetParam = url.searchParams.get('offset')
					const expectedOffset = offsetParam !== null ? Number(offsetParam) : null
					const result = await appendFsUploadChunkStream(uploadId, req, expectedOffset)
					sendJson(res, 200, result, req)
					return
				}
				if (action === 'finish' && req.method === 'POST') {
					const result = await finishFsChunkedUpload(uploadId)
					sendJson(res, 201, result, req)
					return
				}
				if (!action && req.method === 'DELETE') {
					abortFsChunkedUpload(uploadId)
					sendJson(res, 200, { ok: true, aborted: true })
					return
				}
			}

			if (url.pathname === '/api/fs/mkdir' && req.method === 'POST') {
				const raw = await readBody(req)
				const payload = JSON.parse(raw.toString('utf8') || '{}')
				const result = await createFsDirectory(payload)
				sendJson(res, 201, result, req)
				return
			}

			if (url.pathname === '/api/fs/rename' && req.method === 'POST') {
				const raw = await readBody(req)
				const payload = JSON.parse(raw.toString('utf8') || '{}')
				const result = await renameFsEntry(payload)
				sendJson(res, 200, result, req)
				return
			}

			if (url.pathname === '/api/fs/delete' && req.method === 'POST') {
				const raw = await readBody(req)
				const payload = JSON.parse(raw.toString('utf8') || '{}')
				const result = await deleteFsEntries(payload)
				sendJson(res, 200, result, req)
				return
			}

			sendJson(res, 404, { error: 'unknown fs endpoint', code: 'NOT_FOUND' })
			return
		}

		// Single-RTT fast boot endpoint (auth + stripped session + cached machines + viewers in 1 compressed JSON!)
		if (url.pathname === '/api/bootstrap' && req.method === 'GET') {
			const [sessionDoc, saved] = await Promise.all([
				controlBus.getUiSession(),
				Promise.resolve(readTunnels())
			])
			const states = machineSupervisor.snapshot()
			const extra = saved.map((item) => {
				const mode = machineMode(item)
				const rt = states[item.id]
				return {
					id: item.id,
					label: item.label,
					mode,
					ssh: item.ssh,
					tailcat: item.tailcat || (mode === 'tailcat' ? item.endpoint : undefined),
					endpoint: item.tailcat || item.endpoint,
					remote_port: item.remote_port || DEFAULT_LATTICE_PORT,
					enabled: true,
					status: rt?.status || 'reconnecting',
					tunnel_open: rt ? rt.tunnel_open : false,
					daemon_ok: rt ? rt.daemon_ok : false,
					ws_ok: rt ? rt.ws_ok !== false : true,
					latency_ms: rt?.latency_ms ?? null,
					direct: rt?.direct ?? null,
					peer_endpoint: rt?.peer_endpoint ?? null,
					derp_region: rt?.derp_region ?? null,
					last_error: rt?.last_error ?? null,
					retry_in_ms: rt?.retry_in_ms ?? null,
					last_seen_at: rt?.last_seen_at ?? null
				}
			})
			const localRt = states.local
			res.setHeader('cache-control', 'no-store')
			sendJson(
				res,
				200,
				{
					auth: reqAuth,
					boot_id: serverBootId,
					rev: controlBus.getSessionRev(),
					session: sessionDoc,
					viewers: presence.snapshotViewers(),
					watches: controlBus.getWatches(),
					watchKills: controlBus.getWatchKills(),
					watchesEnabled: controlBus.isWatchesEnabled(),
					usage: usageService.cachedReport(),
					machines: {
						local: {
							id: 'local',
							label: readLocalMachineLabel(),
							status: localRt?.status || 'connected',
							daemon_ok: localRt ? localRt.daemon_ok : true,
							latency_ms: localRt?.latency_ms ?? null,
							last_error: localRt?.last_error ?? null,
							last_seen_at: localRt?.last_seen_at ?? null
						},
						machines: extra
					}
				},
				req
			)
			return
		}
		if (url.pathname === '/api/devices' && req.method === 'GET') {
			const listed = devices.listDevices(reqAuth?.device?.id || null)
			const enriched = listed.devices.map((d) => ({
				...d,
				online_sessions: presence.countSessionsForDevice(d.id)
			}))
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, {
				gate_closed: listed.gate_closed,
				gate_closed_at: listed.gate_closed_at,
				devices: enriched,
				pairing: devices.getPairingStatus()
			})
			return
		}
		if (url.pathname === '/api/devices/pair/start' && req.method === 'POST') {
			try {
				const started = devices.startPairing()
				broadcastDevicesUpdateNow('pair_started')
				const origin = publicOriginForRequest(req)
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 200, {
					...started,
					pair_url: `${origin}/?pair=${started.code}`
				})
			} catch (err) {
				sendJson(res, err?.status || 400, {
					error: err instanceof Error ? err.message : 'could not start pairing'
				})
			}
			return
		}
		if (url.pathname === '/api/devices/pair/cancel' && req.method === 'POST') {
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				payload = {}
			}
			const cancelled = devices.cancelPairing(payload)
			broadcastDevicesUpdateNow('pair_cancelled')
			sendJson(res, 200, cancelled)
			return
		}
		const devMatch = url.pathname.match(/^\/api\/devices\/([a-f0-9]+)$/)
		if (devMatch && req.method === 'PATCH') {
			const raw = await readBody(req)
			const payload = JSON.parse(raw.toString('utf8') || '{}')
			const updated = devices.updateDevice(devMatch[1], payload)
			if (!updated) {
				sendJson(res, 404, { error: 'device not found' })
				return
			}
			broadcastDevicesUpdateNow('updated')
			sendJson(res, 200, { device: updated })
			return
		}
		if (devMatch && req.method === 'DELETE') {
			const removed = devices.revokeDevice(devMatch[1])
			if (!removed) {
				sendJson(res, 404, { error: 'device not found' })
				return
			}
			broadcastDevicesUpdateNow('revoked')
			sendJson(res, 200, { revoked: true })
			return
		}
		if (url.pathname === '/api/presence' && req.method === 'GET') {
			sendJson(res, 200, { viewers: presence.snapshotViewers() })
			return
		}
		if (url.pathname === '/api/status' && req.method === 'GET') {
			const statuses = await pollAgentStatuses({ force: true })
			sendJson(res, 200, { statuses })
			return
		}
		if (url.pathname === '/api/usage' && req.method === 'GET') {
			const forceRefresh = url.searchParams.get('refresh') === '1'
			const cachedOnly = url.searchParams.get('cached') === '1'
			const report = cachedOnly
				? usageService.cachedReport()
				: forceRefresh
					? await usageService.report(true)
					: await usageService.instantReport()
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, report, req)
			return
		}
		if (url.pathname === '/api/pane/seen' && req.method === 'POST') {
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				payload = {}
			}
			const seatId = String(payload.seat_id || '').trim()
			const changed = seatId ? agentStatus.markSeen(seatId) : false
			sendJson(res, 200, { ok: true, changed })
			return
		}
		if (url.pathname === '/api/panes' && req.method === 'GET') {
			const doc = await controlBus.getEnrichedSession()
			const viewers = presence.snapshotViewers()
			const panes = []
			const workspaces = doc?.workspaces || []
			for (let wi = 0; wi < workspaces.length; wi++) {
				const ws = workspaces[wi]
				const tabs = ws.tabs || []
				for (let ti = 0; ti < tabs.length; ti++) {
					const tab = tabs[ti]
					const list = tab.panes || []
					for (let pi = 0; pi < list.length; pi++) {
						const pane = list[pi]
						const st = pane.agent_status || agentStatus.get(pane.seat_id)
						panes.push({
							target: `${ws.id}:${tab.id}:${pane.id}`,
							position: `${wi + 1}:${ti + 1}:${pi + 1}`,
							workspace_id: ws.id,
							workspace: ws.name,
							tab_id: tab.id,
							tab: tab.name,
							pane_id: pane.id,
							seat_id: pane.seat_id,
							program: pane.program,
							live_program: pane.live_program || pane.program,
							state: st.state || 'idle',
							status_message: st.message || '',
							cwd: pane.cwd || ws.cwd,
							unread_inbox: (paneInbox.get(pane.seat_id) || []).length,
							viewers: viewers.filter((v) => v.paneId === pane.seat_id || v.tabId === tab.id).length
						})
					}
				}
			}
			sendJson(res, 200, { panes })
			return
		}
		if (url.pathname === '/api/pane/message' && req.method === 'POST') {
			const raw = await readBody(req)
			let payload
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const doc = await controlBus.getEnrichedSession()
			const resolved = resolvePaneTarget(doc, payload.target || payload.seat_id)
			if (!resolved) {
				sendJson(res, 404, { error: `pane target '${payload.target || payload.seat_id}' not found` })
				return
			}
			const message = String(payload.message ?? payload.text ?? '')
			if (!message) {
				sendJson(res, 400, { error: 'message is required' })
				return
			}
			const from = payload.from ? String(payload.from) : null
			const deliver = String(payload.deliver || 'both') // 'pty' | 'inbox' | 'both'
			const entry = {
				id: `msg-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`,
				from,
				to: resolved.target,
				seat_id: resolved.seat_id,
				message,
				metadata: payload.metadata ?? null,
				ts: new Date().toISOString()
			}
			if (deliver === 'inbox' || deliver === 'both') {
				pushInboxMessage(resolved.seat_id, entry)
			}
			let ptyResult = null
			if (deliver === 'pty' || deliver === 'both') {
				const wireMsg = from && payload.prefix_from !== false ? `[from ${from}] ${message}` : message
				const resTell = await controlBus.dispatch('session.pane.tell', {
					target: resolved.seat_id,
					message: wireMsg,
					from: from || 'api',
					raw: Boolean(payload.raw),
					submit: payload.submit !== false,
					expect: payload.expect,
					if_state: payload.if_state
				})
				ptyResult = resTell.delivered
			}
			sendJson(res, 200, {
				ok: true,
				target: resolved.target,
				position: resolved.position,
				seat_id: resolved.seat_id,
				live_program: resolved.live_program,
				message_id: entry.id,
				pty: ptyResult
			})
			return
		}
		if (url.pathname === '/api/pane/inbox' && req.method === 'GET') {
			const targetParam = url.searchParams.get('target') || url.searchParams.get('seat_id') || ''
			const clear = url.searchParams.get('clear') === '1' || url.searchParams.get('clear') === 'true'
			const doc = await controlBus.getEnrichedSession()
			const resolved = resolvePaneTarget(doc, targetParam)
			if (!resolved) {
				sendJson(res, 404, { error: `pane target '${targetParam}' not found` })
				return
			}
			const messages = (paneInbox.get(resolved.seat_id) || []).slice()
			if (clear) paneInbox.delete(resolved.seat_id)
			sendJson(res, 200, {
				target: resolved.target,
				position: resolved.position,
				seat_id: resolved.seat_id,
				messages
			})
			return
		}
		// Zero-copy single-shot raw binary streaming upload (`POST /api/attachments/raw`)
		if (url.pathname === '/api/attachments/raw' && req.method === 'POST') {
			let cwd = url.searchParams.get('cwd') || ''
			const targetRef = url.searchParams.get('target') || url.searchParams.get('seat_id') || ''
			if (!cwd && targetRef) {
				const doc = await controlBus.getEnrichedSession()
				const resolved = resolvePaneTarget(doc, targetRef)
				if (resolved) cwd = resolved.cwd
			}
			const rawName = url.searchParams.get('name') || String(req.headers['x-file-name'] || 'file')
			let name = rawName
			try {
				name = decodeURIComponent(rawName)
			} catch {
				/* keep rawName */
			}
			const contentType =
				url.searchParams.get('content_type') ||
				String(req.headers['x-file-type'] || req.headers['content-type'] || 'application/octet-stream')
			const saved = await saveAttachmentStream(req, {
				cwd,
				name,
				contentType,
				extractZip: url.searchParams.get('extract_zip') === '1'
			})
			sendJson(res, 201, saved, req)
			return
		}
		// Chunked binary streaming upload (512 KiB chunks: lossless up to 512 MiB through ANY 1m proxy!)
		if (url.pathname === '/api/attachments/upload/start' && req.method === 'POST') {
			const raw = await readBody(req, 64 * 1024)
			let payload
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			let cwd = payload.cwd || ''
			if (!cwd && (payload.target || payload.seat_id)) {
				const doc = await controlBus.getEnrichedSession()
				const resolved = resolvePaneTarget(doc, payload.target || payload.seat_id)
				if (resolved) cwd = resolved.cwd
			}
			const directUploadChunk = reqAuth?.via === 'local' ? 2 * 1024 * 1024 : 768 * 1024
			const started = startChunkedUpload({
				cwd,
				name: payload.name,
				contentType: payload.content_type || payload.contentType || '',
				totalSize: payload.size ?? payload.total_size ?? 0,
				extractZip: Boolean(payload.extract_zip),
				chunkBytes: directUploadChunk
			})
			sendJson(res, 201, started)
			return
		}
		const chunkUploadMatch = url.pathname.match(/^\/api\/attachments\/upload\/([a-f0-9]{24})(?:\/(finish))?$/)
		if (chunkUploadMatch) {
			const uploadId = chunkUploadMatch[1]
			const sub = chunkUploadMatch[2] || ''
			if (!sub && req.method === 'PUT') {
				const offsetParam = url.searchParams.get('offset')
				const expectedOffset = offsetParam !== null ? Number(offsetParam) : null
				const out = await appendUploadChunkStream(uploadId, req, expectedOffset)
				sendJson(res, 200, out)
				return
			}
			if (sub === 'finish' && req.method === 'POST') {
				const saved = await finishChunkedUploadAsync(uploadId, {
					extractZip: url.searchParams.has('extract_zip')
						? url.searchParams.get('extract_zip') === '1'
						: undefined
				})
				sendJson(res, 201, saved, req)
				return
			}
			if (!sub && req.method === 'DELETE') {
				abortChunkedUpload(uploadId)
				sendJson(res, 200, { ok: true })
				return
			}
		}
		if (url.pathname === '/api/attachments' && req.method === 'POST') {
			const maxBody = Math.ceil(MAX_ATTACHMENT_BYTES / 3) * 4 + 1024 * 1024
			const raw = await readBody(req, maxBody)
			let payload
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			let cwd = payload.cwd
			if (!cwd && (payload.target || payload.seat_id)) {
				const doc = await controlBus.getEnrichedSession()
				const resolved = resolvePaneTarget(doc, payload.target || payload.seat_id)
				if (resolved) cwd = resolved.cwd
			}
			const saved = saveAttachment({
				cwd,
				contentType: payload.content_type || payload.contentType || '',
				dataBase64: payload.data_base64 || payload.dataBase64 || '',
				name: payload.name
			})
			sendJson(res, 201, saved)
			return
		}
		const attachMatch = url.pathname.match(/^\/api\/attachments\/([a-f0-9]{12})$/)
		if (attachMatch && req.method === 'GET') {
			const item = getRegisteredAttachment(attachMatch[1])
			if (!item || !fs.existsSync(item.path)) {
				sendJson(res, 404, { error: 'attachment not found' })
				return
			}
			const stat = fs.statSync(item.path)
			const total = stat.size
			const rangeHeader = String(req.headers.range || '')
			if (rangeHeader.startsWith('bytes=')) {
				const [sStr, eStr] = rangeHeader.slice(6).split('-')
				const start = sStr ? Math.max(0, Number(sStr)) : 0
				const end = eStr ? Math.min(total - 1, Number(eStr)) : total - 1
				if (!Number.isFinite(start) || !Number.isFinite(end) || start > end || start >= total) {
					res.writeHead(416, { 'content-range': `bytes */${total}` })
					res.end()
					return
				}
				res.writeHead(206, {
					'content-type': item.mime,
					'content-length': end - start + 1,
					'content-range': `bytes ${start}-${end}/${total}`,
					'accept-ranges': 'bytes',
					'cache-control': 'private, no-store',
					'x-content-type-options': 'nosniff'
				})
				const stream = fs.createReadStream(item.path, { start, end, highWaterMark: 256 * 1024 })
				res.on('close', () => stream.destroy())
				stream.on('error', () => {
					if (!res.headersSent) res.writeHead(500)
					res.end()
				})
				stream.pipe(res)
				return
			}
			res.writeHead(200, {
				'content-type': item.mime,
				'content-length': total,
				'accept-ranges': 'bytes',
				'cache-control': 'private, no-store',
				'x-content-type-options': 'nosniff'
			})
			const stream = fs.createReadStream(item.path, { highWaterMark: 256 * 1024 })
			res.on('close', () => stream.destroy())
			stream.on('error', () => {
				if (!res.headersSent) res.writeHead(500)
				res.end()
			})
			stream.pipe(res)
			return
		}
		if (url.pathname === '/api/machines' && req.method === 'GET') {
			const [upstreamMachines, saved] = await Promise.all([
				fetchUpstreamMachines(),
				Promise.resolve(readTunnels())
			])
			const states = machineSupervisor.snapshot()
			const extra = saved.map((item) => {
				const mode = machineMode(item)
				const rt = states[item.id]
				const ident = meshLinks?.getIdentity(item.id) || item.mesh_identity || null
				const code = ident?.code || machineCodeFor(ident?.machine_id || item.id)
				return {
					id: item.id,
					code,
					name: ident?.name || machineSlug(item.label) || item.id,
					machine_id: ident?.machine_id || null,
					label: item.label,
					mode,
					ssh: item.ssh,
					tailcat: item.tailcat || (mode === 'tailcat' ? item.endpoint : undefined),
					endpoint: item.tailcat || item.endpoint,
					remote_port: item.remote_port || DEFAULT_LATTICE_PORT,
					enabled: true,
					status: rt?.status || 'reconnecting',
					tunnel_open: rt ? rt.tunnel_open : false,
					daemon_ok: rt ? rt.daemon_ok : false,
					ws_ok: rt ? rt.ws_ok !== false : true,
					latency_ms: rt?.latency_ms ?? null,
					direct: rt?.direct ?? null,
					peer_endpoint: rt?.peer_endpoint ?? null,
					derp_region: rt?.derp_region ?? null,
					last_error: rt?.last_error ?? null,
					retry_in_ms: rt?.retry_in_ms ?? null,
					last_seen_at: rt?.last_seen_at ?? null
				}
			})
			// Never expose an upstream SSH entry if the same host is connected via Tailcat
			const filteredUpstream = upstreamMachines.filter(
				(item) => !isBlockedByTailcat(extra, item)
			)
			const localRt = states.local
			const selfId = localIdentity()
			sendJson(res, 200, {
				local: {
					id: 'local',
					code: selfId.code,
					name: selfId.name,
					machine_id: selfId.machine_id,
					label: readLocalMachineLabel(),
					status: localRt?.status || 'connected',
					daemon_ok: localRt ? localRt.daemon_ok : true,
					latency_ms: localRt?.latency_ms ?? null,
					last_error: localRt?.last_error ?? null,
					last_seen_at: localRt?.last_seen_at ?? null
				},
				machines: [...filteredUpstream, ...extra]
			})
			return
		}
		if (url.pathname === '/api/machines' && req.method === 'POST') {
			const payload = JSON.parse((await readBody(req)).toString() || '{}')
			try {
				const created = await addRemoteMachine(payload)
				sendJson(res, 201, created)
			} catch (err) {
				sendJson(res, err?.status || 400, {
					error: err instanceof Error ? err.message : 'failed to add machine'
				})
			}
			return
		}
		if (url.pathname === '/api/settings/network' && (req.method === 'GET' || req.method === 'PUT')) {
			let saved = readNetworkSettings()
			if (req.method === 'PUT') {
				let payload = {}
				try {
					payload = JSON.parse((await readBody(req)).toString('utf8') || '{}')
				} catch {
					sendJson(res, 400, { error: 'expected json body' })
					return
				}
				try {
					saved = writeNetworkSettings(payload)
				} catch (err) {
					sendJson(res, err?.status || 500, { error: err?.message || 'failed to save network settings' })
					return
				}
			}
			sendJson(res, 200, networkSettingsView(saved))
			return
		}
		if (url.pathname === '/api/bridge' && req.method === 'GET') {
			const health = await probeLocalDaemonHealth()
			sendJson(res, 200, {
				ok: health.daemon_ok,
				protocol: 'lattice.ipc/v1',
				via: 'direct-uds',
				...health
			})
			return
		}
		if (url.pathname === '/api/tailcat/host' && req.method === 'GET') {
			const status = await getHostTailcatStatus()
			sendJson(res, 200, status)
			return
		}
		if (url.pathname === '/api/tailcat/host/connect' && req.method === 'POST') {
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			try {
				const status = await establishHostTailcat({
					targetPort: Number(payload.targetPort) || port,
					regenerate: Boolean(payload.regenerate)
				})
				sendJson(res, 200, status)
			} catch (err) {
				sendJson(res, 502, {
					error: err instanceof Error ? err.message : 'Tailcat startup failed'
				})
			}
			return
		}
		if (url.pathname === '/api/tailcat/host/disconnect' && req.method === 'POST') {
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				payload = {}
			}
			const status = await disconnectHostTailcat({
				removeIdentity: Boolean(payload.removeIdentity)
			})
			sendJson(res, 200, status)
			return
		}
		if (url.pathname === '/api/events' && req.method === 'GET') {
			res.writeHead(200, {
				'content-type': 'text/event-stream; charset=utf-8',
				'cache-control': 'no-cache, no-transform',
				connection: 'keep-alive',
				'x-accel-buffering': 'no'
			})
			const writeSse = (ev) => {
				if (!res.writableEnded) {
					res.write(`data: ${JSON.stringify(ev)}\n\n`)
				}
			}
			writeSse({
				kind: 'connected',
				boot_id: serverBootId,
				rev: controlBus.getSessionRev(),
				machines: buildMachinesCatalogPayload(),
				ts: Date.now()
			})
			const unsubBus = controlBus.subscribeSse((ev) => writeSse({ boot_id: serverBootId, ...ev }))
			globalSseListeners.add(writeSse)
			const keepalive = setInterval(() => {
				if (!res.writableEnded) res.write(': ping\n\n')
			}, 20000)
			req.on('close', () => {
				clearInterval(keepalive)
				unsubBus()
				globalSseListeners.delete(writeSse)
			})
			return
		}
		if (url.pathname === '/api/batch' && req.method === 'POST') {
			const raw = await readBody(req)
			let parsed
			try {
				parsed = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const ops = Array.isArray(parsed) ? parsed : Array.isArray(parsed.ops) ? parsed.ops : []
			try {
				const result = await controlBus.dispatch('session.batch', {
					ops,
					stop_on_error: parsed.stop_on_error !== false
				})
				sendJson(res, 200, result)
			} catch (err) {
				sendJson(res, 400, { error: err instanceof Error ? err.message : 'batch failed' })
			}
			return
		}
		if (url.pathname === '/api/dags' && req.method === 'GET') {
			sendJson(res, 200, { paneDags: controlBus.getDagMap(), dags: controlBus.getDags() })
			return
		}
		if (url.pathname === '/api/dag-templates' && req.method === 'GET') {
			sendJson(res, 200, { templates: controlBus.getDagTemplates() })
			return
		}
		if (url.pathname === '/api/system/metrics' && req.method === 'GET') {
			sendJson(res, 200, sampleHostMetrics())
			return
		}
		if (url.pathname === '/api/preferences' && (req.method === 'GET' || req.method === 'PUT')) {
			const prefsFile = path.join(path.dirname(tunnelFile), 'preferences.json')
			const readPrefs = () => {
				try {
					const raw = JSON.parse(fs.readFileSync(prefsFile, 'utf8'))
					return {
						revision: Number(raw?.revision) || 0,
						preferences: raw?.preferences && typeof raw.preferences === 'object' ? raw.preferences : {}
					}
				} catch {
					return { revision: 0, preferences: {} }
				}
			}
			if (req.method === 'GET') {
				sendJson(res, 200, readPrefs())
				return
			}
			const raw = await readBody(req)
			if (raw.length > 64 * 1024) {
				sendJson(res, 413, { error: 'preferences payload exceeds 64 KiB' })
				return
			}
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const cur = readPrefs()
			const incoming = payload?.preferences && typeof payload.preferences === 'object' ? payload.preferences : {}
			const next = {
				revision: cur.revision + 1,
				preferences: { ...cur.preferences, ...incoming },
				updated_at: new Date().toISOString()
			}
			try {
				fs.mkdirSync(path.dirname(prefsFile), { recursive: true, mode: 0o700 })
				fs.writeFileSync(prefsFile, JSON.stringify(next, null, 2), { mode: 0o600 })
				emitGlobalSseEvent({ kind: 'preferences_updated', revision: next.revision, preferences: next.preferences })
			} catch (err) {
				sendJson(res, 500, { error: err instanceof Error ? err.message : 'failed to save preferences' })
				return
			}
			sendJson(res, 200, next)
			return
		}
		if (url.pathname === '/api/alerts/webhook' && (req.method === 'GET' || req.method === 'PUT')) {
			const webhookFile = path.join(path.dirname(tunnelFile), 'alert-webhook.json')
			const readWh = () => {
				try {
					const raw = JSON.parse(fs.readFileSync(webhookFile, 'utf8'))
					return raw && typeof raw === 'object' ? raw : { kind: 'off' }
				} catch {
					return { kind: 'off' }
				}
			}
			if (req.method === 'GET') {
				const cur = readWh()
				sendJson(res, 200, {
					kind: cur.kind || 'off',
					configured: Boolean(cur.url || cur.token),
					chat_id: cur.chat_id || '',
					events: cur.events || { input: true, permission: true, done: 'long', error: false },
					include_link: cur.include_link !== false,
					last_error: cur.last_error || null,
					last_sent_at: cur.last_sent_at || null
				})
				return
			}
			let payload = {}
			try {
				payload = JSON.parse((await readBody(req)).toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const prev = readWh()
			const next = {
				kind: ['off', 'ntfy', 'slack', 'discord', 'telegram', 'json'].includes(payload.kind) ? payload.kind : 'off',
				url: typeof payload.url === 'string' && payload.url.trim() ? payload.url.trim() : payload.clear_url ? '' : prev.url || '',
				token: typeof payload.token === 'string' && payload.token.trim() ? payload.token.trim() : payload.clear_url ? '' : prev.token || '',
				chat_id: typeof payload.chat_id === 'string' ? payload.chat_id.trim() : prev.chat_id || '',
				events: payload.events && typeof payload.events === 'object' ? payload.events : prev.events || { input: true, permission: true, done: 'long', error: false },
				include_link: payload.include_link !== false,
				last_error: null,
				last_sent_at: prev.last_sent_at || null
			}
			fs.mkdirSync(path.dirname(webhookFile), { recursive: true, mode: 0o700 })
			fs.writeFileSync(webhookFile, JSON.stringify(next, null, 2), { mode: 0o600 })
			sendJson(res, 200, {
				ok: true,
				kind: next.kind,
				configured: Boolean(next.url || next.token),
				chat_id: next.chat_id,
				events: next.events,
				include_link: next.include_link
			})
			return
		}
		if (url.pathname === '/api/alerts/webhook/test' && req.method === 'POST') {
			const webhookFile = path.join(path.dirname(tunnelFile), 'alert-webhook.json')
			let cur = { kind: 'off' }
			try {
				cur = JSON.parse(fs.readFileSync(webhookFile, 'utf8'))
			} catch {
				/* ignore */
			}
			if (!cur.kind || cur.kind === 'off' || (!cur.url && !cur.token)) {
				sendJson(res, 400, { error: 'No webhook destination configured' })
				return
			}
			try {
				const targetUrl =
					cur.kind === 'telegram'
						? `https://api.telegram.org/bot${encodeURIComponent(cur.token)}/sendMessage`
						: cur.url
				const body =
					cur.kind === 'slack'
						? JSON.stringify({ text: 'Lattice test alert: webhook connected.' })
						: cur.kind === 'discord'
							? JSON.stringify({ content: 'Lattice test alert: webhook connected.' })
							: cur.kind === 'telegram'
								? JSON.stringify({ chat_id: cur.chat_id, text: 'Lattice test alert: webhook connected.' })
								: cur.kind === 'ntfy'
									? 'Lattice test alert: webhook connected.'
									: JSON.stringify({ event: 'test', source: 'lattice', message: 'Lattice test alert', ts: new Date().toISOString() })
				const headers = cur.kind === 'ntfy' ? { Title: 'Lattice' } : { 'content-type': 'application/json' }
				const r = await fetch(targetUrl, { method: 'POST', headers, body, signal: AbortSignal.timeout(8000) })
				if (!r.ok) throw new Error(`HTTP ${r.status}`)
				cur.last_sent_at = new Date().toISOString()
				cur.last_error = null
				fs.writeFileSync(webhookFile, JSON.stringify(cur, null, 2), { mode: 0o600 })
				sendJson(res, 200, { ok: true, sent_at: cur.last_sent_at })
			} catch (err) {
				const msg = err instanceof Error ? err.message : String(err)
				cur.last_error = msg
				try {
					fs.writeFileSync(webhookFile, JSON.stringify(cur, null, 2), { mode: 0o600 })
				} catch {}
				sendJson(res, 502, { error: `Webhook delivery failed: ${msg}` })
			}
			return
		}
		if (url.pathname === '/api/mesh' && req.method === 'GET') {
			sendJson(res, 200, {
				enabled: MESH_ENABLED,
				self: localIdentity(),
				machines: meshDescribe(),
				hubs: relayEndpoint.listHubs()
			})
			return
		}
		if ((url.pathname === '/api/mesh/poll' || url.pathname === '/api/mesh/result') && req.method === 'POST') {
			// Only a hub reaching this host through its own SSH/Tailcat forward (loopback, no proxy
			// headers) may take relay work; paired browser devices never can.
			if (!MESH_ENABLED || reqAuth?.via !== 'local') {
				sendJson(res, 403, { error: 'mesh relay is only available to a loopback hub link' })
				return
			}
			let payload = {}
			try {
				payload = JSON.parse((await readBody(req)).toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			if (url.pathname === '/api/mesh/result') {
				sendJson(res, 200, { ok: relayEndpoint.result(payload) })
				return
			}
			let requests
			try {
				const waitMs = Math.min(30_000, Math.max(1_000, Number(payload.timeout_ms) || 25_000))
				requests = await relayEndpoint.poll(payload, { timeoutMs: waitMs })
			} catch (err) {
				sendJson(res, 400, { error: err instanceof Error ? err.message : 'bad poll' })
				return
			}
			if (res.destroyed || res.writableEnded || req.socket?.destroyed) {
				relayEndpoint.requeue(payload?.hub?.machine_id, requests)
				return
			}
			sendJson(res, 200, { self: localIdentity(), requests })
			return
		}
		if (url.pathname === '/api/rpc' && req.method === 'POST') {
			const raw = await readBody(req)
			let parsed
			try {
				parsed = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			if (Array.isArray(parsed)) {
				const out = []
				for (const item of parsed) {
					const id = item?.id ?? 1
					try {
						const result = await controlBus.dispatch(item?.method, item?.params || {})
						out.push({ jsonrpc: '2.0', id, result })
					} catch (err) {
						out.push({
							jsonrpc: '2.0',
							id,
							error: {
								code: err?.code === 'VIEWER_CONFLICT' ? -32009 : -32000,
								reason: err?.code === 'VIEWER_CONFLICT' ? 'viewer_conflict' : undefined,
								viewers: err?.viewers,
								message: err instanceof Error ? err.message : 'rpc error'
							}
						})
					}
				}
				sendJson(res, 200, out)
				return
			}
			try {
				const rawResult = await controlBus.dispatch(parsed.method, parsed.params || {})
				const result =
					parsed.method === 'session.get' && parsed.params?.include_screens !== true
						? controlBus.stripScreensForUi(rawResult)
						: rawResult
				sendJson(res, 200, { jsonrpc: '2.0', id: parsed.id ?? 1, result }, req)
			} catch (err) {
				const isConflict = err?.code === 'VIEWER_CONFLICT' || err?.status === 409
				sendJson(res, isConflict ? 409 : 400, {
					jsonrpc: '2.0',
					id: parsed.id ?? 1,
					error: {
						code: isConflict ? -32009 : -32000,
						reason: isConflict ? 'viewer_conflict' : undefined,
						viewers: err?.viewers,
						message: err instanceof Error ? err.message : 'rpc failed'
					}
				})
			}
			return
		}
		if (url.pathname === '/api/machines/local/status' && req.method === 'GET') {
			const [health, hostTailcat] = await Promise.all([
				probeLocalDaemonHealth(),
				getHostTailcatStatus()
			])
			const forwardedHost = String(req.headers['x-forwarded-host'] || req.headers.host || '').trim()
			const isLoopbackHost = /^(127\.0\.0\.1|localhost|\[::1\])(?::\d+)?$/i.test(forwardedHost)
			const browserVia = isLoopbackHost || !forwardedHost
				? 'direct host (loopback)'
				: `via ${forwardedHost}`
			sendJson(res, 200, {
				id: 'local',
				label: readLocalMachineLabel(),
				mode: hostTailcat.connected ? 'tailcat' : 'local',
				connected_via: hostTailcat.connected && hostTailcat.address
					? `Direct Lattice daemon + Tailcat (${hostTailcat.address.slice(0, 18)}…)`
					: 'Direct Lattice daemon (control.sock / pty.sock)',
				browser_via: browserVia,
				endpoint: hostTailcat.address || forwardedHost || `127.0.0.1:${port}`,
				tunnel_open: health.reachable,
				host_tailcat: hostTailcat,
				...health
			})
			return
		}
		if (url.pathname === '/api/machines/local' && req.method === 'PATCH') {
			const payload = JSON.parse((await readBody(req)).toString() || '{}')
			const newLabel = String(payload.label || '').trim().slice(0, 80)
			if (!newLabel) {
				sendJson(res, 400, { error: 'label is required' })
				return
			}
			const saved = writeLocalMachineLabel(newLabel)
			sendJson(res, 200, { id: 'local', label: saved })
			return
		}
		const machine = url.pathname.match(/^\/api\/machines\/([^/]+)(\/.*)?$/)
		if (machine && req.method === 'POST' && machine[2] === '/reconnect') {
			try {
				if (machine[1] === 'local') onHostTailcatWake()
				const state = await machineSupervisor.retryNow(machine[1])
				sendJson(res, 200, state)
			} catch (err) {
				sendJson(res, 404, { error: err instanceof Error ? err.message : 'machine not found' })
			}
			return
		}
		if (machine && req.method === 'GET' && machine[2] === '/status') {
			const id = machine[1]
			const saved = readTunnels().find((item) => item.id === id)
			if (saved) {
				const mode = machineMode(saved)
				const effectivePort = machineSupervisor.getEffectiveLocalPort(saved.id, saved.local_port)
				const targetUrl = `http://127.0.0.1:${effectivePort}`
				const health = await probeBridgeHealth(targetUrl, mode === 'tailcat' ? 4000 : 1500)
				const tailcatAddr = saved.tailcat || saved.endpoint || null
				sendJson(res, 200, {
					id: saved.id,
					label: saved.label,
					mode,
					ssh: saved.ssh || null,
					tailcat: mode === 'tailcat' ? tailcatAddr : null,
					endpoint: tailcatAddr,
					local_port: effectivePort || saved.local_port || null,
					remote_port: saved.remote_port || DEFAULT_LATTICE_PORT,
					connected_via:
						mode === 'tailcat'
							? `via tailcat (${tailcatAddr})`
							: `via ssh (${saved.ssh})`,
					tunnel_open: await portOpen(effectivePort),
					...health
				})
				return
			}
			sendJson(res, 404, { error: 'machine not found' })
			return
		}
		if (machine && req.method === 'PATCH' && !machine[2]) {
			const id = machine[1]
			const payload = JSON.parse((await readBody(req)).toString() || '{}')
			const list = readTunnels()
			const idx = list.findIndex((item) => item.id === id)
			if (idx === -1) {
				sendJson(res, 404, { error: 'machine not found' })
				return
			}
			const existing = list[idx]
			const updated = { ...existing }
			if (payload.label !== undefined) {
				const newLabel = String(payload.label || '').trim().slice(0, 80)
				if (!newLabel) {
					sendJson(res, 400, { error: 'label is required' })
					return
				}
				updated.label = newLabel
			}
			const mode = machineMode(existing)
			let restartTunnel = false
			if (mode === 'tailcat' && (payload.tailcat !== undefined || payload.endpoint !== undefined)) {
				const tc = cleanTailcatTarget(payload.tailcat ?? payload.endpoint)
				if (!tc) {
					sendJson(res, 400, {
						error: 'Tailcat requires a valid tc... address or DNS name'
					})
					return
				}
				if (tc !== (existing.tailcat || existing.endpoint)) {
					restartTunnel = true
				}
				updated.tailcat = tc
				updated.endpoint = tc
			}
			if (mode === 'ssh' && payload.ssh !== undefined) {
				if (!validSsh(payload.ssh)) {
					sendJson(res, 400, { error: 'ssh target must be a valid host' })
					return
				}
				if (String(payload.ssh).trim() !== existing.ssh) {
					updated.ssh = String(payload.ssh).trim()
					restartTunnel = true
				}
			}
			if (payload.remote_port !== undefined) {
				const nextPort = Number(payload.remote_port)
				if (!Number.isInteger(nextPort) || nextPort < 1 || nextPort > 65535) {
					sendJson(res, 400, { error: 'remote_port must be a valid TCP port (1-65535)' })
					return
				}
				if (nextPort !== (Number(existing.remote_port) || DEFAULT_LATTICE_PORT)) {
					updated.remote_port = nextPort
					restartTunnel = true
				}
			}
			const upstream = await fetchUpstreamMachines()
			const others = [...list.filter((item) => item.id !== id), ...upstream.filter((item) => item.id !== id)]
			const conflict = findHostConflict(others, updated)
			if (conflict) {
				sendJson(res, 409, { error: conflictErrorMessage(conflict, mode) })
				return
			}
			list[idx] = updated
			writeTunnels(list)
			if (restartTunnel) {
				stopTunnel(id)
				void startTunnel(updated, others)
			}
			sendJson(res, 200, updated)
			return
		}
		if (machine && req.method === 'DELETE' && !machine[2]) {
			const list = readTunnels()
			const next = list.filter((item) => item.id !== machine[1])
			if (next.length !== list.length) {
				stopTunnel(machine[1])
				writeTunnels(next)
				sendJson(res, 200, { removed: true })
				return
			}
			sendJson(res, 404, { error: 'machine not found' })
			return
		}
		if (machine) {
			const target = tunnelTarget(
				machine[1],
				(machine[2] || '').replace(/^\//, ''),
				url.search.slice(1)
			)
			if (target) {
				// Zero-copy streaming proxy (`body = null` -> `req.pipe(preq)` in proxyRequest)
				proxyRequest(req, res, target, null, machine[1])
				return
			}
		}
		if (url.pathname.startsWith('/api/')) {
			sendJson(res, 404, { error: `unknown api route: ${url.pathname}` })
			return
		}
	} catch (err) {
		if (err instanceof FsError) {
			if (!res.headersSent) {
				sendJson(res, err.status, { error: err.message, code: err.code, ...(err.extra || {}) })
			}
			return
		}
		if (err instanceof AttachmentError) {
			if (!res.headersSent) sendJson(res, err.status, { error: err.message, code: err.code })
			return
		}
		if (!res.headersSent) sendJson(res, 500, { error: 'ui proxy failed' })
		return
	}
	if (
		req.method === 'GET' &&
		(url.pathname.startsWith('/brand/') ||
			/^\/(?:favicon|apple-touch-icon|android-chrome|maskable-icon|mstile|safari-pinned-tab|og-image|twitter-card|site\.webmanifest|browserconfig\.xml)/.test(
				url.pathname
			))
	) {
		res.setHeader('cache-control', 'public, max-age=604800, stale-while-revalidate=86400')
	}
	handler(req, res, () => sendJson(res, 404, { error: 'not found' }))
})

server.on('connection', (socket) => {
	socket.setNoDelay(true)
})

server.on('upgrade', async (req, socket, head) => {
	const url = new URL(req.url || '/', 'http://127.0.0.1')
	const auth = devices.authenticateRequest(req)
	if (!auth.authenticated) {
		socket.write('HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}
	if (url.pathname === '/ws/presence') {
		presence.handleUpgrade(req, socket, head, auth)
		scheduleStatusMonitor(150)
		return
	}
	const machine = url.pathname.match(/^\/api\/machines\/([^/]+)\/(ws(?:\/(?:raw|presence))?)$/)
	if (machine) {
		const target = tunnelTarget(machine[1], machine[2], url.search.slice(1))
		if (target) {
			proxyUpgrade(req, socket, head, target, machine[1])
			return
		}
	}
	if (url.pathname === '/ws') {
		let seatId = url.searchParams.get('seat_id') || ''
		const targetParam = url.searchParams.get('target') || ''
		if (!seatId && targetParam) {
			const doc = await controlBus.getEnrichedSession()
			const resolved = resolvePaneTarget(doc, targetParam)
			seatId = resolved?.seat_id || targetParam
		}
		handleScreenStateWs(req, socket, head, { seatId })
		return
	}
	if (url.pathname === '/ws/raw') {
		let seatId = url.searchParams.get('seat_id') || ''
		const targetParam = url.searchParams.get('target') || ''
		if (!seatId && targetParam) {
			const doc = await controlBus.getEnrichedSession()
			const resolved = resolvePaneTarget(doc, targetParam)
			seatId = resolved?.seat_id || targetParam
		}
		const cols = Number(url.searchParams.get('cols') || 120)
		const rows = Number(url.searchParams.get('rows') || 36)
		const observe = url.searchParams.get('observe') === '1'
		const binary = url.searchParams.get('binary') === '1'
		handleRawPtyWs(req, socket, head, {
			seatId,
			cols,
			rows,
			observe,
			binary,
			detectLiveProgram: async (sid, forceScreen = false) => {
				const fast = detectLiveSeatProgramFast(sid)
				if (fast && fast.live_program && fast.live_program !== 'sh') return fast.live_program
				// Zero-socket fast path: bound idle plain shell with no alt-screen/OSC escape stays `sh` in ~0.03ms!
				if (fast && !fast.shell_busy && !forceScreen) return fast.live_program
				// Screen-assisted check (0.04ms via seatScreenPool): handles legacy seats & remote/nested harnesses!
				const lines = await readSeatScreenLines(sid).catch(() => [])
				const screenProg = detectHarnessFromScreen(lines)
				if (screenProg) return screenProg
				if (fast) return fast.live_program
				const doc = await controlBus.getEnrichedSession()
				const map = detectLiveSeatPrograms(doc)
				return map.get(sid)?.live_program || null
			},
			onHarnessChange: (sid, prog) => {
				void controlBus.notifyProgramChanged(sid, prog)
			},
			onRawOutput: (sid, text, oscList, prog) => {
				noteLivePtyActivity()
				const signals = extractOscSignalsFromRawChunk(text)
				const latestOsc7501 = oscList && oscList.length > 0 ? oscList[oscList.length - 1] : null
				if (latestOsc7501 || signals.title !== null || signals.progress !== null) {
					agentStatus.ingestRawOsc(sid, {
						osc7501: latestOsc7501,
						title: signals.title,
						progress: signals.progress,
						program: prog
					})
				}
			},
			onClientInput: (sid) => {
				noteLivePtyActivity()
				agentStatus.markSeen(sid)
			},
			registerRevoke:
				auth.via === 'device' && auth.device?.id
					? (fn) => devices.onRevoke(auth.device.id, fn)
					: null
		})
		return
	}
	socket.write('HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n')
	socket.destroy()
})

machineSupervisor.startMonitor()
wakeDetector.start()
if (process.env.LATTICE_SKIP_USAGE_POLLER !== '1') {
	usageService.startBackgroundPoller({ intervalMs: 30_000, initialDelayMs: 250 })
}

let webUdsServer = null
if (webSocketPath) {
	try {
		fs.mkdirSync(path.dirname(webSocketPath), { recursive: true, mode: 0o700 })
		fs.unlinkSync(webSocketPath)
	} catch {
		/* ignore */
	}
	webUdsServer = http.createServer((req, res) => server.emit('request', req, res))
	webUdsServer.on('upgrade', (req, socket, head) => server.emit('upgrade', req, socket, head))
	webUdsServer.listen(webSocketPath, () => {
		try {
			fs.chmodSync(webSocketPath, 0o600)
		} catch {
			/* ignore */
		}
	})
	webUdsServer.on('error', () => {})
}

const shutdownAll = () => {
	if (statusMonitorTimer) {
		clearTimeout(statusMonitorTimer)
		statusMonitorTimer = null
	}
	wakeDetector.stop()
	usageService.stopBackgroundPoller()
	machineSupervisor.stopAll()
	meshLinks?.stop()
	relayEndpoint.shutdown()
	void disconnectHostTailcat({ removeIdentity: false })
	controlBus.shutdown()
	try {
		webUdsServer?.close()
	} catch {
		/* ignore */
	}
}
process.on('SIGINT', () => {
	shutdownAll()
	process.exit(0)
})
process.on('SIGTERM', () => {
	shutdownAll()
	process.exit(0)
})
process.on('exit', () => {
	machineSupervisor.stopAll()
})

const daemon = await ensureLocalDaemon()
if (daemon.timedOut) {
	console.warn('lattice: continuing without a live daemon; RPCs will retry')
}

let prevCpuSample = null
let cachedMetrics = null
let cachedMetricsAt = 0

function readCpuTotals() {
	try {
		const line = fs.readFileSync('/proc/stat', 'utf8').split('\n')[0] || ''
		const parts = line.trim().split(/\s+/).slice(1).map(Number)
		if (parts.length < 4 || parts.some((n) => !Number.isFinite(n))) return null
		const idle = (parts[3] || 0) + (parts[4] || 0)
		const total = parts.reduce((a, b) => a + b, 0)
		return { idle, total }
	} catch {
		const cpus = os.cpus()
		if (!cpus || cpus.length === 0) return null
		let idle = 0
		let total = 0
		for (const c of cpus) {
			idle += c.times.idle
			total += c.times.user + c.times.nice + c.times.sys + c.times.idle + c.times.irq
		}
		return { idle, total }
	}
}

function sampleHostMetrics() {
	const now = Date.now()
	if (cachedMetrics && now - cachedMetricsAt < 2_000) return cachedMetrics

	// CPU % via delta between samples (zero subprocesses, ~0.02ms)
	let cpuPct = null
	const curCpu = readCpuTotals()
	if (curCpu && prevCpuSample && curCpu.total > prevCpuSample.total) {
		const dt = curCpu.total - prevCpuSample.total
		const di = curCpu.idle - prevCpuSample.idle
		cpuPct = Math.max(0, Math.min(100, Math.round(((dt - di) / dt) * 100)))
	} else {
		const load1 = os.loadavg()[0] || 0
		const cores = Math.max(1, os.cpus()?.length || 1)
		cpuPct = Math.max(0, Math.min(100, Math.round((load1 / cores) * 100)))
	}
	if (curCpu) prevCpuSample = curCpu

	// Memory % via /proc/meminfo MemAvailable (accurate Linux used RAM)
	let memPct = null
	try {
		const meminfo = fs.readFileSync('/proc/meminfo', 'utf8')
		const totalM = meminfo.match(/^MemTotal:\s+(\d+)/m)
		const availM = meminfo.match(/^MemAvailable:\s+(\d+)/m)
		if (totalM && availM) {
			const tot = Number(totalM[1])
			const avail = Number(availM[1])
			if (tot > 0) memPct = Math.max(0, Math.min(100, Math.round(((tot - avail) / tot) * 100)))
		}
	} catch {
		const tot = os.totalmem()
		if (tot > 0) memPct = Math.max(0, Math.min(100, Math.round(((tot - os.freemem()) / tot) * 100)))
	}

	// Disk % via native fs.statfsSync (zero `df` fork)
	let diskPct = null
	try {
		const st = fs.statfsSync(os.homedir() || '/')
		if (st && st.blocks > 0) {
			const used = st.blocks - st.bfree
			const avail = used + st.bavail
			if (avail > 0) diskPct = Math.max(0, Math.min(100, Math.round((used / avail) * 100)))
		}
	} catch {
		/* ignore */
	}

	const ident = localIdentity()
	cachedMetrics = {
		host: ident.name || os.hostname(),
		label: ident.label,
		cpu_percent: cpuPct,
		memory_percent: memPct,
		disk_percent: diskPct,
		ts: now
	}
	cachedMetricsAt = now
	return cachedMetrics
}

process.on('uncaughtException', (err) => {
	console.error('[lattice-ui] uncaughtException (kept alive):', err?.stack || err)
})
process.on('unhandledRejection', (err) => {
	console.error('[lattice-ui] unhandledRejection (kept alive):', err)
})

server.keepAliveTimeout = 65_000
server.headersTimeout = 70_000
server.requestTimeout = 0

server.listen(port, bindHost, () => {
	console.log(
		`lattice ui http://${bindHost}:${port} (scope=${bindScope}${webSocketPath ? `, uds=${webSocketPath}` : ''}${daemon.started ? ', daemon=started' : daemon.skipped ? ', daemon=systemd' : ', daemon=up'})`
	)
})
