import { spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import https from 'node:https'
import net from 'node:net'
import path from 'node:path'
import { handler } from './build/handler.js'
import {
	conflictErrorMessage,
	findHostConflict,
	isBlockedByOpenTunnel,
	machineMode
} from './machines-policy.mjs'
import {
	AttachmentError,
	MAX_ATTACHMENT_BYTES,
	getRegisteredAttachment,
	saveAttachment
} from './attachments.mjs'
import {
	PtyFrameParser,
	PtyFrameType,
	defaultRuntimeDir,
	encodePtyFrame,
	handleRawPtyWs,
	handleScreenStateWs,
	resolvePaneTarget
} from './pty-raw.mjs'
import {
	detectLiveSeatPrograms,
	enrichSessionWithLiveHarnesses,
	forgetSeatPid,
	listLatticedChildPids,
	recordSeatPid
} from './harness-detect.mjs'
import {
	disconnectHostOpenTunnel,
	establishHostOpenTunnel,
	getHostOpenTunnelStatus
} from './opentunnel-host.mjs'
import {
	closePaneInDoc,
	closeTabInDoc,
	closeWorkspaceInDoc,
	loadSessionDoc,
	movePaneInDoc,
	moveTabInDoc,
	moveWorkspaceInDoc,
	renamePaneInDoc,
	renameTabInDoc,
	renameWorkspaceInDoc,
	saveSessionDoc
} from './session-store.mjs'

const bridge = new URL(process.env.LATTICE_BRIDGE_URL || 'http://127.0.0.1:7327')
const port = Number(process.env.PORT || 7330)
const tunnelFile =
	process.env.LATTICE_TUNNELS ||
	path.join(process.env.HOME || '/tmp', '.local/state/lattice/web/tunnels.json')
const localMachineFile = path.join(path.dirname(tunnelFile), 'local-machine.json')

function readLocalMachineLabel() {
	try {
		const raw = JSON.parse(fs.readFileSync(localMachineFile, 'utf8'))
		const label = String(raw?.label || '').trim().slice(0, 80)
		return label || 'This computer'
	} catch {
		return 'This computer'
	}
}

function writeLocalMachineLabel(label) {
	const clean = String(label || '').trim().slice(0, 80) || 'This computer'
	fs.mkdirSync(path.dirname(localMachineFile), { recursive: true, mode: 0o700 })
	fs.writeFileSync(localMachineFile, JSON.stringify({ label: clean }, null, 2), { mode: 0o600 })
	return clean
}

// Reuse sockets where supported and always disable Nagle's algorithm to avoid 40ms Delayed ACK spikes
const httpAgent = new http.Agent({ keepAlive: true, maxSockets: 64, noDelay: true })
const httpsAgent = new https.Agent({ keepAlive: true, maxSockets: 64, noDelay: true })

let tunnelsCache = null
let tunnelsMtimeMs = -1

function readTunnels() {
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
	try {
		tunnelsMtimeMs = fs.statSync(tunnelFile).mtimeMs
	} catch {
		tunnelsMtimeMs = -1
	}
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

const sshChildren = new Map()

function startSsh(machine, allMachines = readTunnels()) {
	if (isBlockedByOpenTunnel(allMachines, machine)) {
		return false
	}
	const child = spawn(
		'ssh',
		[
			'-N',
			'-o',
			'ExitOnForwardFailure=yes',
			'-o',
			'BatchMode=yes',
			'-o',
			'ServerAliveInterval=30',
			'-L',
			`127.0.0.1:${machine.local_port}:127.0.0.1:${machine.remote_port || 7327}`,
			machine.ssh
		],
		{ stdio: 'ignore' }
	)
	sshChildren.set(machine.id, child)
	child.on('exit', () => {
		if (sshChildren.get(machine.id) === child) sshChildren.delete(machine.id)
	})
	return true
}

function stopSsh(id) {
	const child = sshChildren.get(id)
	if (!child) return
	sshChildren.delete(id)
	child.kill()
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

function cleanEndpoint(raw) {
	const text = String(raw).trim()
	if (text.startsWith('rly_')) return null
	const withScheme = /^https?:\/\//.test(text) ? text : `https://${text}`
	let url
	try {
		url = new URL(withScheme)
	} catch {
		return null
	}
	const loopback = url.hostname === '127.0.0.1' || url.hostname === 'localhost' || url.hostname === '::1'
	if (url.protocol === 'http:' && !loopback) return null
	if (url.protocol !== 'http:' && url.protocol !== 'https:') return null
	if (!url.hostname || url.hostname.length > 200 || url.username || url.password || url.pathname !== '/') {
		return null
	}
	return { endpoint: url.host, protocol: url.protocol.replace(':', '') }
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
	try {
		const upstream = await fetch(new URL('/api/machines', bridge), {
			signal: AbortSignal.timeout(2000)
		})
		if (!upstream.ok) return []
		const body = await upstream.json()
		return Array.isArray(body.machines) ? body.machines : []
	} catch {
		return []
	}
}

function sendJson(res, status, body) {
	const raw = JSON.stringify(body)
	res.writeHead(status, {
		'content-type': 'application/json',
		'content-length': Buffer.byteLength(raw)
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

async function fetchLocalSessionDoc() {
	try {
		const res = await fetch(new URL('/api/rpc', bridge), {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ method: 'session.get', params: {} }),
			signal: AbortSignal.timeout(1500)
		})
		if (!res.ok) return null
		const body = await res.json().catch(() => null)
		return body?.result ?? null
	} catch {
		return null
	}
}

function proxyRequest(req, res, target, body) {
	const lib = target.protocol === 'https:' ? https : http
	const agent = target.protocol === 'https:' ? httpsAgent : httpAgent
	const headers = { ...req.headers, host: target.host }
	if (body) headers['content-length'] = String(body.length)
	const preq = lib.request(target, { method: req.method, headers, agent }, (pres) => {
		res.writeHead(pres.statusCode || 502, pres.headers)
		pres.pipe(res)
	})
	preq.setNoDelay(true)
	preq.on('error', () => {
		if (!res.headersSent) sendJson(res, 502, { error: 'remote bridge unreachable' })
	})
	if (body) preq.end(body)
	else if (req.method === 'GET' || req.method === 'HEAD') preq.end()
	else req.pipe(preq)
}

function proxyUpgrade(req, socket, head, target) {
	socket.setNoDelay(true)
	const lib = target.protocol === 'https:' ? https : http
	const headers = { ...req.headers, host: target.host }
	const preq = lib.request(target, { method: 'GET', headers, agent: false })
	preq.setNoDelay(true)
	preq.on('upgrade', (pres, remote, remoteHead) => {
		remote.setNoDelay(true)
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
		socket.destroy()
	})
	preq.on('error', () => socket.destroy())
	preq.end()
}

function tunnelTarget(id, suffix, query) {
	const tunnel = readTunnels().find((item) => item.id === id)
	if (!tunnel) return null
	const pathName = suffix ? `/${suffix}` : '/'
	const queryText = query ? `?${query}` : ''
	if (tunnel.mode === 'ssh') {
		return new URL(`http://127.0.0.1:${tunnel.local_port}${pathName}${queryText}`)
	}
	const protocol = tunnel.protocol === 'http' ? 'http' : 'https'
	return new URL(`${protocol}://${tunnel.endpoint}${pathName}${queryText}`)
}

const LOCAL_SESSION_METHODS = new Set([
	'session.workspace.rename',
	'session.workspace.close',
	'session.workspace.move',
	'session.tab.rename',
	'session.tab.close',
	'session.tab.move',
	'session.pane.rename',
	'session.pane.close',
	'session.pane.move'
])

function runLocalSessionMutation(method, params = {}) {
	const doc = loadSessionDoc()
	let result
	switch (method) {
		case 'session.workspace.rename':
			result = renameWorkspaceInDoc(doc, params.workspace_id, params.name)
			break
		case 'session.workspace.close':
			result = closeWorkspaceInDoc(doc, params.workspace_id)
			break
		case 'session.workspace.move':
			result = moveWorkspaceInDoc(doc, params.workspace_id, params.direction ?? params.index)
			break
		case 'session.tab.rename':
			result = renameTabInDoc(doc, params.workspace_id, params.tab_id, params.name)
			break
		case 'session.tab.close':
			result = closeTabInDoc(doc, params.workspace_id, params.tab_id)
			break
		case 'session.tab.move':
			result = moveTabInDoc(doc, params.workspace_id, params.tab_id, {
				targetWorkspaceId: params.target_workspace_id,
				direction: params.direction,
				index: params.index
			})
			break
		case 'session.pane.rename':
			result = renamePaneInDoc(doc, params.target || params.seat_id, params.name)
			break
		case 'session.pane.close':
			result = closePaneInDoc(doc, params.target || params.seat_id)
			break
		case 'session.pane.move':
			result = movePaneInDoc(doc, params.target || params.seat_id, {
				targetWorkspaceId: params.target_workspace_id,
				direction: params.direction,
				index: params.index !== undefined ? Number(params.index) : undefined
			})
			break
		default:
			throw new Error(`unsupported method ${method}`)
	}
	saveSessionDoc(doc)
	return result
}

async function probeBridgeHealth(baseUrl, timeoutMs = 1500) {
	const t0 = performance.now()
	try {
		const res = await fetch(new URL('/api/bridge', baseUrl), {
			signal: AbortSignal.timeout(timeoutMs)
		})
		const latencyMs = Math.round(performance.now() - t0)
		const body = await res.json().catch(() => ({}))
		return {
			reachable: res.ok,
			daemon_ok: Boolean(body?.daemon_ok),
			latency_ms: latencyMs,
			runtime_dir: body?.runtime_dir || null
		}
	} catch {
		return {
			reachable: false,
			daemon_ok: false,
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

function sendPtyMessageDirect(seatId, message, { raw = false, submit = true, settleMs = 100 } = {}) {
	return new Promise((resolve, reject) => {
		const runtimeDir = defaultRuntimeDir()
		let token
		try {
			token = fs.readFileSync(path.join(runtimeDir, 'control.token'), 'utf8').trim()
		} catch (err) {
			reject(err)
			return
		}
		const sock = net.connect(path.join(runtimeDir, 'pty.sock'))
		const parser = new PtyFrameParser()
		const clean = String(message || '')
		const body = raw
			? clean
			: `\x1b[200~${clean.replace(/\x1b\[20[01]~/g, '').replace(/\r?\n/g, '\r')}\x1b[201~`
		sock.on('connect', () => {
			const payload = Buffer.from(
				JSON.stringify({ control_token: token, seat_id: seatId, mode: 'raw_pty' })
			)
			sock.write(encodePtyFrame(PtyFrameType.AuthAttach, payload, 0))
		})
		sock.on('data', (chunk) => {
			for (const frame of parser.push(chunk)) {
				if (frame.frameType === PtyFrameType.AuthOk) {
					sock.write(encodePtyFrame(PtyFrameType.PtyInput, Buffer.from(body, 'utf8'), 1))
					if (!submit) {
						setTimeout(() => {
							sock.destroy()
							resolve({ bytes: Buffer.byteLength(body, 'utf8'), submitted: false })
						}, 20)
					} else {
						setTimeout(() => {
							if (!sock.destroyed) {
								sock.write(encodePtyFrame(PtyFrameType.PtyInput, Buffer.from('\r', 'utf8'), 1))
							}
							setTimeout(() => {
								sock.destroy()
								resolve({ bytes: Buffer.byteLength(body, 'utf8') + 1, submitted: true })
							}, 20)
						}, settleMs)
					}
					return
				}
				if (frame.frameType === PtyFrameType.Error) {
					sock.destroy()
					reject(new Error(frame.payload.toString('utf8')))
					return
				}
			}
		})
		sock.on('error', reject)
	})
}

const server = http.createServer(async (req, res) => {
	const url = new URL(req.url || '/', 'http://127.0.0.1')
	try {
		if (url.pathname === '/api/panes' && req.method === 'GET') {
			const doc = enrichSessionWithLiveHarnesses((await fetchLocalSessionDoc()) || loadSessionDoc())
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
							cwd: pane.cwd || ws.cwd,
							unread_inbox: (paneInbox.get(pane.seat_id) || []).length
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
			const doc = enrichSessionWithLiveHarnesses((await fetchLocalSessionDoc()) || loadSessionDoc())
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
				const isShell = resolved.live_program === 'sh'
				ptyResult = await sendPtyMessageDirect(resolved.seat_id, wireMsg, {
					raw: Boolean(payload.raw || isShell),
					submit: payload.submit !== false
				})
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
			const doc = enrichSessionWithLiveHarnesses((await fetchLocalSessionDoc()) || loadSessionDoc())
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
				const doc = await fetchLocalSessionDoc()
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
			const bytes = fs.readFileSync(item.path)
			res.writeHead(200, {
				'content-type': item.mime,
				'content-length': bytes.length,
				'cache-control': 'private, no-store',
				'x-content-type-options': 'nosniff'
			})
			res.end(bytes)
			return
		}
		if (url.pathname === '/api/machines' && req.method === 'GET') {
			const [upstreamMachines, saved] = await Promise.all([
				fetchUpstreamMachines(),
				Promise.resolve(readTunnels())
			])
			const extra = await Promise.all(
				saved.map(async (item) => {
					const mode = machineMode(item)
					return {
						id: item.id,
						label: item.label,
						mode,
						ssh: item.ssh,
						endpoint: item.endpoint,
						enabled: true,
						tunnel_open: mode === 'ssh' ? await portOpen(item.local_port) : true
					}
				})
			)
			// Never expose an upstream SSH entry if the same host is connected via OpenTunnel
			const filteredUpstream = upstreamMachines.filter(
				(item) => !isBlockedByOpenTunnel(extra, item)
			)
			sendJson(res, 200, {
				local: { id: 'local', label: readLocalMachineLabel() },
				machines: [...filteredUpstream, ...extra]
			})
			return
		}
		if (url.pathname === '/api/machines' && req.method === 'POST') {
			const payload = JSON.parse((await readBody(req)).toString() || '{}')
			const list = readTunnels()
			const upstreamMachines = await fetchUpstreamMachines()
			const allExisting = [...upstreamMachines, ...list]
			const label = String(payload.label || 'remote').trim().slice(0, 80)
			if (!label) {
				sendJson(res, 400, { error: 'label is required' })
				return
			}

			if (payload.mode === 'opentunnel') {
				const endpoint = cleanEndpoint(payload.endpoint || '')
				if (!endpoint) {
					sendJson(res, 400, {
						error: 'OpenTunnel needs the public hostname, for example the-id.opentunnel.xyz'
					})
					return
				}
				const candidate = {
					id: nextTunnelId(list, 'ot'),
					label,
					mode: 'opentunnel',
					endpoint: endpoint.endpoint,
					protocol: endpoint.protocol
				}
				const preConflict = findHostConflict(allExisting, candidate)
				if (preConflict) {
					sendJson(res, 409, { error: conflictErrorMessage(preConflict, 'opentunnel') })
					return
				}
				const probeUrl = `${endpoint.protocol}://${endpoint.endpoint}`
				const fingerprint = await probeDaemonFingerprint(probeUrl)
				if (fingerprint) {
					candidate.daemon_fingerprint = fingerprint
					const fpConflict = findHostConflict(allExisting, candidate)
					if (fpConflict) {
						sendJson(res, 409, { error: conflictErrorMessage(fpConflict, 'opentunnel') })
						return
					}
				}
				const next = [...list, candidate]
				writeTunnels(next)
				sendJson(res, 201, candidate)
				return
			}

			if (!validSsh(payload.ssh)) {
				sendJson(res, 400, { error: 'ssh target must be a host' })
				return
			}
			const candidate = {
				id: nextTunnelId(list, 's'),
				label,
				mode: 'ssh',
				ssh: String(payload.ssh).trim(),
				remote_port: Number(payload.remote_port) || 7327,
				local_port: allocPort(list)
			}
			const preConflict = findHostConflict(allExisting, candidate)
			if (preConflict) {
				sendJson(res, 409, { error: conflictErrorMessage(preConflict, 'ssh') })
				return
			}
			startSsh(candidate, allExisting)
			// If SSH tunnel opens quickly, check daemon fingerprint against existing OpenTunnel/SSH hosts
			if (await waitForPort(candidate.local_port, 1000)) {
				const fingerprint = await probeDaemonFingerprint(
					`http://127.0.0.1:${candidate.local_port}`,
					800
				)
				if (fingerprint) {
					candidate.daemon_fingerprint = fingerprint
					const fpConflict = findHostConflict(allExisting, candidate)
					if (fpConflict) {
						stopSsh(candidate.id)
						sendJson(res, 409, { error: conflictErrorMessage(fpConflict, 'ssh') })
						return
					}
				}
			}
			const next = [...list, candidate]
			writeTunnels(next)
			sendJson(res, 201, candidate)
			return
		}
		if (url.pathname === '/api/opentunnel/host' && req.method === 'GET') {
			const status = await getHostOpenTunnelStatus()
			sendJson(res, 200, status)
			return
		}
		if (url.pathname === '/api/opentunnel/host/connect' && req.method === 'POST') {
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			try {
				const status = await establishHostOpenTunnel({
					targetPort: port,
					regenerate: Boolean(payload.regenerate)
				})
				sendJson(res, 200, status)
			} catch (err) {
				sendJson(res, 502, {
					error: err instanceof Error ? err.message : 'OpenTunnel handshake failed'
				})
			}
			return
		}
		if (url.pathname === '/api/opentunnel/host/disconnect' && req.method === 'POST') {
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				payload = {}
			}
			const status = await disconnectHostOpenTunnel({
				removeIdentity: Boolean(payload.removeIdentity)
			})
			sendJson(res, 200, status)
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
			if (LOCAL_SESSION_METHODS.has(parsed.method)) {
				try {
					const result = runLocalSessionMutation(parsed.method, parsed.params || {})
					if (Array.isArray(result?.closed_seats)) {
						for (const sid of result.closed_seats) {
							const pid = forgetSeatPid(sid)
							if (pid) {
								try {
									process.kill(pid, 'SIGHUP')
								} catch {
									/* ignore */
								}
							}
						}
					}
					sendJson(res, 200, { jsonrpc: '2.0', id: 1, result })
				} catch (err) {
					sendJson(res, 400, { error: err instanceof Error ? err.message : 'session update failed' })
				}
				return
			}
			if (parsed.method === 'session.get') {
				const upstream = await fetch(new URL('/api/rpc', bridge), {
					method: 'POST',
					headers: { 'content-type': 'application/json' },
					body: raw,
					signal: AbortSignal.timeout(4000)
				})
				const body = await upstream.json().catch(() => null)
				if (upstream.ok && body?.result) {
					enrichSessionWithLiveHarnesses(body.result)
					sendJson(res, 200, body)
				} else {
					sendJson(res, upstream.status || 502, body || { error: 'bridge error' })
				}
				return
			}
			if (parsed.method === 'session.tab.open' || parsed.method === 'session.pane.open') {
				const beforePids = new Set(listLatticedChildPids())
				const upstream = await fetch(new URL('/api/rpc', bridge), {
					method: 'POST',
					headers: { 'content-type': 'application/json' },
					body: raw,
					signal: AbortSignal.timeout(5000)
				})
				const body = await upstream.json().catch(() => null)
				if (upstream.ok && body?.result) {
					const afterPids = listLatticedChildPids().filter((p) => !beforePids.has(p))
					let seatId = body.result.seat_id
					if (!seatId && body.result.tab_id) {
						const doc = await fetchLocalSessionDoc()
						for (const ws of doc?.workspaces || []) {
							const tab = (ws.tabs || []).find((t) => t.id === body.result.tab_id)
							if (tab?.panes?.[0]?.seat_id) {
								seatId = tab.panes[0].seat_id
								break
							}
						}
					}
					if (seatId && afterPids.length >= 1) {
						recordSeatPid(seatId, afterPids[afterPids.length - 1])
					}
				}
				sendJson(res, upstream.status || 502, body || { error: 'bridge error' })
				return
			}
			proxyRequest(req, res, new URL(url.pathname + url.search, bridge), raw)
			return
		}
		if (url.pathname === '/api/machines/local/status' && req.method === 'GET') {
			const [health, hostTunnel] = await Promise.all([
				probeBridgeHealth(bridge),
				getHostOpenTunnelStatus()
			])
			const forwardedHost = String(req.headers['x-forwarded-host'] || req.headers.host || '').trim()
			const isLoopbackHost = /^(127\.0\.0\.1|localhost|\[::1\])(?::\d+)?$/i.test(forwardedHost)
			const isOpenTunnelHost = /opentunnel/i.test(forwardedHost) || Boolean(hostTunnel.connected)
			const browserVia = isOpenTunnelHost
				? `via opentunnel (${hostTunnel.hostname || forwardedHost})`
				: isLoopbackHost || !forwardedHost
					? 'direct host (loopback)'
					: `via tunnel (${forwardedHost})`
			sendJson(res, 200, {
				id: 'local',
				label: readLocalMachineLabel(),
				mode: isOpenTunnelHost ? 'opentunnel' : 'local',
				connected_via: hostTunnel.connected
					? `via opentunnel (${hostTunnel.hostname})`
					: isOpenTunnelHost
						? `via opentunnel (${forwardedHost})`
						: 'Direct host bridge (127.0.0.1:7327)',
				browser_via: browserVia,
				endpoint: hostTunnel.hostname || forwardedHost || '127.0.0.1:7327',
				tunnel_open: health.reachable,
				host_opentunnel: hostTunnel,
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
		if (machine && req.method === 'GET' && machine[2] === '/status') {
			const id = machine[1]
			const saved = readTunnels().find((item) => item.id === id)
			if (saved) {
				const mode = machineMode(saved)
				const targetUrl =
					mode === 'ssh'
						? `http://127.0.0.1:${saved.local_port}`
						: `${saved.protocol === 'http' ? 'http' : 'https'}://${saved.endpoint}`
				const health = await probeBridgeHealth(targetUrl)
				sendJson(res, 200, {
					id: saved.id,
					label: saved.label,
					mode,
					ssh: saved.ssh || null,
					endpoint: saved.endpoint || null,
					local_port: saved.local_port || null,
					remote_port: saved.remote_port || null,
					connected_via:
						mode === 'opentunnel'
							? `via opentunnel (${saved.endpoint})`
							: `via ssh (${saved.ssh})`,
					tunnel_open: mode === 'ssh' ? await portOpen(saved.local_port) : health.reachable,
					...health
				})
				return
			}
			const upstream = (await fetchUpstreamMachines()).find((item) => item.id === id)
			if (upstream) {
				const mode = machineMode(upstream)
				const health = await probeBridgeHealth(new URL(`/api/machines/${encodeURIComponent(id)}`, bridge))
				sendJson(res, 200, {
					id: upstream.id,
					label: upstream.label,
					mode,
					ssh: upstream.ssh || null,
					endpoint: upstream.endpoint || null,
					connected_via:
						mode === 'opentunnel'
							? `via opentunnel (${upstream.endpoint || upstream.id})`
							: `via ssh (${upstream.ssh || upstream.id})`,
					tunnel_open: Boolean(upstream.tunnel_open ?? health.reachable),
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
			let restartSsh = false
			if (mode === 'opentunnel' && payload.endpoint !== undefined) {
				const ep = cleanEndpoint(payload.endpoint)
				if (!ep) {
					sendJson(res, 400, {
						error: 'OpenTunnel needs a valid hostname, e.g. id.opentunnel.xyz'
					})
					return
				}
				updated.endpoint = ep.endpoint
				updated.protocol = ep.protocol
			}
			if (mode === 'ssh' && payload.ssh !== undefined) {
				if (!validSsh(payload.ssh)) {
					sendJson(res, 400, { error: 'ssh target must be a valid host' })
					return
				}
				if (String(payload.ssh).trim() !== existing.ssh) {
					updated.ssh = String(payload.ssh).trim()
					restartSsh = true
				}
			}
			const others = list.filter((item) => item.id !== id)
			const conflict = findHostConflict(others, updated)
			if (conflict) {
				sendJson(res, 409, { error: conflictErrorMessage(conflict, mode) })
				return
			}
			list[idx] = updated
			writeTunnels(list)
			if (restartSsh) {
				stopSsh(id)
				startSsh(updated, others)
			}
			sendJson(res, 200, updated)
			return
		}
		if (machine && req.method === 'DELETE' && !machine[2]) {
			const list = readTunnels()
			const next = list.filter((item) => item.id !== machine[1])
			if (next.length !== list.length) {
				stopSsh(machine[1])
				writeTunnels(next)
				sendJson(res, 200, { removed: true })
				return
			}
			// Fall through to upstream lattice-web DELETE if it lives in machines.json
			proxyRequest(req, res, new URL(url.pathname + url.search, bridge), null)
			return
		}
		if (machine) {
			const target = tunnelTarget(
				machine[1],
				(machine[2] || '').replace(/^\//, ''),
				url.search.slice(1)
			)
			if (target) {
				const body = req.method === 'GET' || req.method === 'HEAD' ? null : await readBody(req)
				proxyRequest(req, res, target, body)
				return
			}
		}
		if (url.pathname.startsWith('/api/')) {
			proxyRequest(req, res, new URL(url.pathname + url.search, bridge), null)
			return
		}
	} catch (err) {
		if (err instanceof AttachmentError) {
			if (!res.headersSent) sendJson(res, err.status, { error: err.message, code: err.code })
			return
		}
		if (!res.headersSent) sendJson(res, 500, { error: 'ui proxy failed' })
		return
	}
	handler(req, res, () => sendJson(res, 404, { error: 'not found' }))
})

server.on('connection', (socket) => {
	socket.setNoDelay(true)
})

server.on('upgrade', async (req, socket, head) => {
	const url = new URL(req.url || '/', 'http://127.0.0.1')
	const machine = url.pathname.match(/^\/api\/machines\/([^/]+)\/(ws(?:\/raw)?)$/)
	if (machine) {
		const target = tunnelTarget(machine[1], machine[2], url.search.slice(1))
		if (target) {
			proxyUpgrade(req, socket, head, target)
			return
		}
	}
	if (url.pathname === '/ws') {
		let seatId = url.searchParams.get('seat_id') || ''
		const targetParam = url.searchParams.get('target') || ''
		if (!seatId && targetParam) {
			const doc = await fetchLocalSessionDoc()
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
			const doc = await fetchLocalSessionDoc()
			const resolved = resolvePaneTarget(doc, targetParam)
			seatId = resolved?.seat_id || targetParam
		}
		const cols = Number(url.searchParams.get('cols') || 120)
		const rows = Number(url.searchParams.get('rows') || 36)
		handleRawPtyWs(req, socket, head, {
			seatId,
			cols,
			rows,
			detectLiveProgram: async (sid) => {
				const doc = loadSessionDoc()
				const map = detectLiveSeatPrograms(doc)
				return map.get(sid)?.live_program || null
			}
		})
		return
	}
	proxyUpgrade(req, socket, head, new URL(url.pathname + url.search, bridge))
})

const initialTunnels = readTunnels()
for (const item of initialTunnels) {
	if (item.mode === 'ssh' && !isBlockedByOpenTunnel(initialTunnels, item)) {
		startSsh(item, initialTunnels)
	}
}

server.listen(port, '127.0.0.1', () => {
	console.log(`lattice ui http://127.0.0.1:${port}`)
})
