/**
 * Zero-database Excalidraw-style live presence & multi-device viewer hub (`/ws/presence`).
 *
 * - Each connected browser tab keeps an ephemeral Excalidraw-style name (e.g. "Calm Fox",
 *   "Bright Otter") pinned to `sessionStorage` while open; closing and returning issues a new one.
 * - Each enrolled device gets its unique enrolled device color (or a distinct fallback palette
 *   color for un-enrolled sessions) so every viewer is immediately distinguishable.
 * - Tracks what `{ workspaceId, tabId, paneId, target, lens }` each viewer is looking at
 *   independently (multiple devices can view different workspaces/tabs simultaneously).
 * - Also fans out live server-detected agent status updates (`idle|working|blocked|done|error`)
 *   to every connected browser in real time.
 */

import crypto from 'node:crypto'
import { DEVICE_COLORS } from './devices.mjs'

const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'

export const EPHEMERAL_ADJECTIVES = [
	'Calm',
	'Bright',
	'Swift',
	'Quiet',
	'Bold',
	'Clever',
	'Silver',
	'Amber',
	'Crisp',
	'Velvet',
	'Noble',
	'Gentle',
	'Lively',
	'Steady',
	'Keen',
	'Warm',
	'Clear',
	'Misty',
	'Solar',
	'Nordic',
	'Cedar',
	'Coral',
	'Indigo',
	'Lunar'
]

export const EPHEMERAL_ANIMALS = [
	'Fox',
	'Otter',
	'Falcon',
	'Lynx',
	'Heron',
	'Owl',
	'Wolf',
	'Bear',
	'Jay',
	'Crow',
	'Hawk',
	'Seal',
	'Wren',
	'Elk',
	'Orca',
	'Panda',
	'Badger',
	'Crane',
	'Finch',
	'Kestrel',
	'Marten',
	'Puffin',
	'Robin',
	'Stag'
]

export function generateEphemeralName(existingNames = new Set()) {
	for (let attempt = 0; attempt < 24; attempt++) {
		const adj = EPHEMERAL_ADJECTIVES[crypto.randomInt(0, EPHEMERAL_ADJECTIVES.length)]
		const animal = EPHEMERAL_ANIMALS[crypto.randomInt(0, EPHEMERAL_ANIMALS.length)]
		const candidate = `${adj} ${animal}`
		if (!existingNames.has(candidate)) return candidate
	}
	const adj = EPHEMERAL_ADJECTIVES[crypto.randomInt(0, EPHEMERAL_ADJECTIVES.length)]
	const animal = EPHEMERAL_ANIMALS[crypto.randomInt(0, EPHEMERAL_ANIMALS.length)]
	return `${adj} ${animal}`
}

function encodeWsText(text) {
	const payload = Buffer.from(text, 'utf8')
	if (payload.length < 126) {
		const out = Buffer.allocUnsafe(2 + payload.length)
		out[0] = 0x81
		out[1] = payload.length
		payload.copy(out, 2)
		return out
	}
	if (payload.length < 65536) {
		const out = Buffer.allocUnsafe(4 + payload.length)
		out[0] = 0x81
		out[1] = 126
		out.writeUInt16BE(payload.length, 2)
		payload.copy(out, 4)
		return out
	}
	const out = Buffer.allocUnsafe(10 + payload.length)
	out[0] = 0x81
	out[1] = 127
	out.writeBigUInt64BE(BigInt(payload.length), 2)
	payload.copy(out, 10)
	return out
}

const MAX_PRESENCE_WS_BYTES = 256 * 1024

function encodeWsControl(opcode, payload = Buffer.alloc(0)) {
	const safe = payload.length > 125 ? payload.subarray(0, 125) : payload
	const out = Buffer.allocUnsafe(2 + safe.length)
	out[0] = 0x80 | opcode
	out[1] = safe.length
	safe.copy(out, 2)
	return out
}

class SimpleWsParser {
	constructor(maxBytes = MAX_PRESENCE_WS_BYTES) {
		this.buf = Buffer.alloc(0)
		this.maxBytes = maxBytes
	}
	push(chunk) {
		if (this.buf.length + chunk.length > this.maxBytes) {
			throw new Error('presence websocket buffer limit exceeded')
		}
		this.buf = this.buf.length === 0 ? chunk : Buffer.concat([this.buf, chunk])
		const frames = []
		while (this.buf.length >= 2) {
			const b0 = this.buf[0]
			const b1 = this.buf[1]
			const opcode = b0 & 0x0f
			const masked = (b1 & 0x80) !== 0
			let len = b1 & 0x7f
			let offset = 2
			if (len === 126) {
				if (this.buf.length < 4) break
				len = this.buf.readUInt16BE(2)
				offset = 4
			} else if (len === 127) {
				if (this.buf.length < 10) break
				len = Number(this.buf.readBigUInt64BE(2))
				offset = 10
			}
			if (len > this.maxBytes || (opcode >= 0x08 && len > 125)) {
				throw new Error('presence websocket frame too large')
			}
			const maskLen = masked ? 4 : 0
			if (this.buf.length < offset + maskLen + len) break
			let payload = Buffer.from(this.buf.subarray(offset + maskLen, offset + maskLen + len))
			if (masked) {
				const mask = this.buf.subarray(offset, offset + 4)
				for (let i = 0; i < payload.length; i++) payload[i] ^= mask[i & 3]
			}
			this.buf = this.buf.subarray(offset + maskLen + len)
			frames.push({ opcode, payload })
		}
		return frames
	}
}

export function createPresenceHub({
	devices = null,
	getAgentStatuses = null,
	getMachineStates = null,
	getMachinesCatalog = null,
	getDags = null,
	getWatches = null,
	getSecretPrompts = null,
	getUsage = null,
	getBootId = null,
	getRemotePolicy = null,
	onBroadcast = null
} = {}) {
	/** @type {Map<string, any>} */
	const clients = new Map()

	function pickSessionColor(preferred, usedColors, startIndex = 0) {
		if (preferred && DEVICE_COLORS.includes(preferred) && !usedColors.has(preferred)) {
			return preferred
		}
		for (let i = 0; i < DEVICE_COLORS.length; i++) {
			const c = DEVICE_COLORS[(startIndex + i) % DEVICE_COLORS.length]
			if (!usedColors.has(c)) return c
		}
		return preferred && DEVICE_COLORS.includes(preferred)
			? preferred
			: DEVICE_COLORS[clients.size % DEVICE_COLORS.length]
	}

	function snapshotViewers() {
		return Array.from(clients.values()).map((c) => ({
			sessionId: c.sessionId,
			name: c.name,
			color: c.color,
			deviceId: c.deviceId,
			deviceLabel: c.deviceLabel,
			deviceKind: c.deviceKind,
			workspaceId: c.workspaceId,
			tabId: c.tabId,
			paneId: c.paneId,
			target: c.target,
			lens: c.lens,
			active: c.active,
			connectedAt: c.connectedAt
		}))
	}

	function getOtherViewersFor({ workspaceId = null, tabId = null, seatId = null, excludeSessionId = null } = {}) {
		const excludeClient = excludeSessionId ? clients.get(excludeSessionId) : null
		const excludeDeviceId = excludeClient?.deviceId || null
		const others = []
		for (const c of clients.values()) {
			if (c.closed || c.socket.destroyed) continue
			if (c.isRemote) continue
			if (c.active === false) continue
			if (excludeSessionId && c.sessionId === excludeSessionId) continue
			if (excludeDeviceId && excludeDeviceId !== 'local-host' && c.deviceId && c.deviceId === excludeDeviceId) continue
			let matches = false
			if (seatId) {
				// Any other active viewer looking at this pane (or viewing the tab containing this pane)
				matches =
					c.paneId === seatId ||
					(Boolean(workspaceId && tabId) && c.workspaceId === workspaceId && c.tabId === tabId)
			} else if (tabId) {
				matches = c.workspaceId === workspaceId && c.tabId === tabId
			} else if (workspaceId) {
				matches = c.workspaceId === workspaceId
			}
			if (matches) {
				others.push({
					sessionId: c.sessionId,
					name: c.name,
					color: c.color,
					deviceLabel: c.deviceLabel,
					workspaceId: c.workspaceId,
					tabId: c.tabId,
					paneId: c.paneId
				})
			}
		}
		return others
	}

	function countSessionsForDevice(deviceId) {
		if (!deviceId) return 0
		let n = 0
		for (const c of clients.values()) {
			if (c.deviceId === deviceId) n += 1
		}
		return n
	}

	function isWatchNotification(notification) {
		if (!notification || typeof notification !== 'object') return false
		const id = String(notification.id || '').toLowerCase()
		const src = String(notification.source || '').toLowerCase()
		return id.startsWith('watch-') || src === 'watch'
	}

	function stripLocalMtlsFields(localObj) {
		if (!localObj || typeof localObj !== 'object') return localObj
		const out = {}
		for (const [k, v] of Object.entries(localObj)) {
			if (k === 'mtls' || k.startsWith('mtls_') || k === 'encryption') continue
			out[k] = v
		}
		return out
	}

	function isMessageAllowedForClient(client, obj) {
		if (!client) return false
		const type = String(obj?.type || '').trim().toLowerCase()
		if (!type) return false
		if (type === 'secret_prompts_update' && !client.isHostAdmin) {
			return false
		}
		if (!client.isRemote) return true
		if (
			type === 'machines_catalog' ||
			type === 'machine_states' ||
			type === 'devices_update' ||
			type === 'preferences_updated'
		) {
			return false
		}
		const policy = typeof getRemotePolicy === 'function' ? getRemotePolicy() : null
		if (type === 'hello' || type === 'pong') return true
		if (
			type === 'session_snapshot' ||
			type === 'agent_statuses' ||
			type === 'session_event' ||
			type === 'presence'
		) {
			return !policy || policy.panes_view !== false
		}
		if (type === 'pane_dag_update') {
			return !policy || policy.dags_templates !== false
		}
		if (type === 'watches_update') {
			return !policy || policy.loops_expose !== false
		}
		if (type === 'usage_update') {
			return !policy || policy.traces_evals_expose !== false
		}
		if (type === 'agent_notification') {
			if (!policy) return true
			if (isWatchNotification(obj?.notification)) {
				return policy.loops_expose !== false
			}
			return policy.messaging_expose !== false
		}
		// Fail closed for any unknown remote message type
		return false
	}

	function sendTo(client, obj) {
		if (!client || client.closed || client.socket.destroyed) return
		try {
			client.socket.write(encodeWsText(JSON.stringify(obj)))
		} catch {
			/* ignore broken pipe */
		}
	}

	function broadcast(obj) {
		if (typeof onBroadcast === 'function') {
			try {
				onBroadcast(obj)
			} catch {
				/* ignore */
			}
		}
		const frame = encodeWsText(JSON.stringify(obj))
		let nonAdminFrame = null
		const needsLocalMtlsStrip = obj?.type === 'machines_catalog' || obj?.type === 'machine_states'
		for (const c of clients.values()) {
			if (c.closed || c.socket.destroyed) continue
			if (!isMessageAllowedForClient(c, obj)) continue
			let outFrame = frame
			if (needsLocalMtlsStrip && !c.isHostAdmin && !c.isRemote) {
				if (nonAdminFrame === null) {
					const sanitized = { ...obj }
					if (sanitized.catalog && typeof sanitized.catalog === 'object' && sanitized.catalog.local) {
						sanitized.catalog = { ...sanitized.catalog, local: stripLocalMtlsFields(sanitized.catalog.local) }
					}
					if (sanitized.machines && typeof sanitized.machines === 'object' && sanitized.machines.local) {
						sanitized.machines = { ...sanitized.machines, local: stripLocalMtlsFields(sanitized.machines.local) }
					}
					nonAdminFrame = encodeWsText(JSON.stringify(sanitized))
				}
				outFrame = nonAdminFrame
			}
			try {
				c.socket.write(outFrame)
			} catch {
				/* ignore */
			}
		}
	}

	function broadcastPresence() {
		broadcast({ type: 'presence', viewers: snapshotViewers() })
	}

	function broadcastStatuses(statuses) {
		broadcast({ type: 'agent_statuses', statuses })
	}

	function broadcastMachineStates(machines) {
		broadcast({ type: 'machine_states', machines })
	}

	function broadcastMachinesCatalog(catalog) {
		if (!catalog) return
		broadcast({ type: 'machines_catalog', catalog })
	}

	function broadcastDevicesUpdate(payload = {}) {
		broadcast({ type: 'devices_update', ts: Date.now(), ...payload })
	}

	function broadcastNotification(notification) {
		broadcast({ type: 'agent_notification', notification })
	}

	function broadcastSessionSnapshot(doc, { rev = 0, event = null, focusTarget = null } = {}) {
		const bootId = typeof getBootId === 'function' ? getBootId() : null
		if (!focusTarget || !focusTarget.sessionId) {
			broadcast({
				type: 'session_snapshot',
				bootId,
				rev,
				doc,
				event,
				focus: focusTarget || null
			})
			return
		}
		if (typeof onBroadcast === 'function') {
			try {
				onBroadcast({
					type: 'session_snapshot',
					bootId,
					rev,
					doc,
					event,
					focus: null
				})
			} catch {
				/* ignore */
			}
		}
		// Targeted focus: every viewer gets the fresh workspace/tab/pane tree,
		// while ONLY the explicitly targeted viewer session gets `focus` so nobody else's view changes!
		for (const client of clients.values()) {
			const payload = {
				type: 'session_snapshot',
				bootId,
				rev,
				doc,
				event,
				focus: client.sessionId === focusTarget.sessionId ? focusTarget : null
			}
			if (!isMessageAllowedForClient(client, payload)) continue
			sendTo(client, payload)
		}
	}

	function broadcastSessionEvent(event) {
		broadcast({ type: 'session_event', event })
	}

	function broadcastDagUpdate(payload) {
		broadcast({ type: 'pane_dag_update', ...payload })
	}

	function broadcastWatchesUpdate(payload) {
		broadcast({ type: 'watches_update', ...payload })
	}

	function broadcastSecretPrompts(prompts) {
		broadcast({ type: 'secret_prompts_update', prompts: Array.isArray(prompts) ? prompts : [] })
	}

	function broadcastUsage(usage) {
		if (!usage) return
		broadcast({ type: 'usage_update', usage })
	}

	const MAX_PRESENCE_CLIENTS = 128

	function handleUpgrade(req, socket, head, auth, { isRemote = false } = {}) {
		const key = req.headers['sec-websocket-key']
		if (!key) {
			socket.write('HTTP/1.1 400 Bad Request\r\n\r\n')
			socket.destroy()
			return
		}
		if (clients.size >= MAX_PRESENCE_CLIENTS) {
			socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
			socket.destroy()
			return
		}
		const accept = crypto.createHash('sha1').update(`${key}${WS_GUID}`).digest('base64')
		socket.setNoDelay(true)
		socket.write(
			'HTTP/1.1 101 Switching Protocols\r\n' +
				'Upgrade: websocket\r\n' +
				'Connection: Upgrade\r\n' +
				`Sec-WebSocket-Accept: ${accept}\r\n\r\n`
		)

		const url = new URL(req.url || '/', 'http://127.0.0.1')
		const existingNames = new Set(Array.from(clients.values()).map((c) => c.name))
		const usedColors = new Set(Array.from(clients.values()).map((c) => c.color))

		const requestedSession = String(url.searchParams.get('session') || '').trim().slice(0, 64)
		const requestedName = String(url.searchParams.get('name') || '')
			.replace(/[\r\n\t]+/g, ' ')
			.trim()
			.slice(0, 40)

		const sessionId =
			requestedSession && !clients.has(requestedSession)
				? requestedSession
				: crypto.randomBytes(8).toString('hex')
		const name = requestedName || generateEphemeralName(existingNames)
		const deviceColor = auth?.device?.color || null
		// Keep enrolled devices on their assigned device color, local-host on palette[0],
		// and un-enrolled guest browsers starting at palette[2] so concurrent users never collide.
		const color =
			auth?.via === 'device' && deviceColor
				? deviceColor
				: auth?.via === 'local'
					? pickSessionColor(DEVICE_COLORS[0], usedColors, 0)
					: pickSessionColor(null, usedColors, 2)

		const client = {
			sessionId,
			name,
			color,
			deviceId: auth?.device?.id || null,
			deviceLabel: auth?.device?.label || (auth?.via === 'local' ? 'This computer' : 'Guest browser'),
			deviceKind: auth?.device?.kind || 'computer',
			workspaceId: '',
			tabId: '',
			paneId: '',
			target: '',
			lens: 'terminal',
			active: true,
			connectedAt: new Date().toISOString(),
			isRemote: Boolean(isRemote),
			isHostAdmin: !isRemote && (auth?.via === 'local' || auth?.via === 'device'),
			socket,
			closed: false,
			alive: true,
			missedPings: 0,
			pingTimer: null,
			unsubRevoke: null
		}

		clients.set(sessionId, client)

		// Keep reverse proxies alive every 25s and reap genuinely dead sockets after 2 missed pongs (50s)
		client.pingTimer = setInterval(() => {
			if (client.closed || socket.destroyed) {
				cleanup()
				return
			}
			if (!client.alive) {
				client.missedPings = (client.missedPings || 0) + 1
				if (client.missedPings >= 2) {
					cleanup()
					try {
						socket.destroy()
					} catch {
						/* ignore */
					}
					return
				}
			} else {
				client.missedPings = 0
			}
			client.alive = false
			try {
				socket.write(encodeWsControl(0x09, Buffer.alloc(0)))
			} catch {
				cleanup()
			}
		}, 25_000)
		client.pingTimer.unref?.()

		if (devices && auth?.via === 'device' && auth.device?.id) {
			client.unsubRevoke = devices.onRevoke(auth.device.id, () => {
				if (client.closed) return
				try {
					const reason = Buffer.from('Device access revoked', 'utf8')
					const body = Buffer.allocUnsafe(2 + reason.length)
					body.writeUInt16BE(1008, 0)
					reason.copy(body, 2)
					socket.write(encodeWsControl(0x08, body))
				} catch {
					/* ignore */
				}
				cleanup()
				socket.destroy()
			})
		}

		const cleanup = () => {
			if (client.closed) return
			client.closed = true
			if (client.pingTimer) {
				clearInterval(client.pingTimer)
				client.pingTimer = null
			}
			client.unsubRevoke?.()
			client.unsubRevoke = null
			if (clients.get(sessionId) === client) {
				clients.delete(sessionId)
				broadcastPresence()
			}
		}

		const parser = new SimpleWsParser()
		const handleChunk = (chunk) => {
			let frames
			try {
				frames = parser.push(chunk)
			} catch {
				cleanup()
				socket.destroy()
				return
			}
			for (const frame of frames) {
				client.alive = true
				client.missedPings = 0
				if (frame.opcode === 0x08) {
					cleanup()
					socket.end()
					return
				}
				if (frame.opcode === 0x09) {
					try {
						socket.write(encodeWsControl(0x0a, frame.payload))
					} catch {
						/* ignore */
					}
					continue
				}
				if (frame.opcode === 0x0a) continue
				if (frame.opcode !== 0x01) continue
				try {
					const msg = JSON.parse(frame.payload.toString('utf8'))
					if (msg.type === 'view') {
						const curRemotePolicy =
							client.isRemote && typeof getRemotePolicy === 'function' ? getRemotePolicy() : null
						if (client.isRemote && curRemotePolicy?.panes_view === false) {
							continue
						}
						client.workspaceId = String(msg.workspaceId || '').slice(0, 64)
						client.tabId = String(msg.tabId || '').slice(0, 64)
						client.paneId = String(msg.paneId || '').slice(0, 64)
						client.target = String(msg.target || '').slice(0, 64)
						client.lens = msg.lens === 'chat' ? 'chat' : 'terminal'
						if (typeof msg.active === 'boolean') client.active = msg.active
						broadcastPresence()
					} else if (msg.type === 'rename' && typeof msg.name === 'string') {
						const curRemotePolicy =
							client.isRemote && typeof getRemotePolicy === 'function' ? getRemotePolicy() : null
						if (client.isRemote && curRemotePolicy?.panes_view === false) {
							continue
						}
						const clean = msg.name.replace(/[\r\n\t]+/g, ' ').trim().slice(0, 40)
						if (clean) {
							client.name = clean
							sendTo(client, {
								type: 'hello',
								self: {
									sessionId: client.sessionId,
									name: client.name,
									color: client.color,
									deviceId: client.deviceId,
									deviceLabel: client.deviceLabel,
									deviceKind: client.deviceKind
								}
							})
							broadcastPresence()
						}
					} else if (msg.type === 'ping') {
						sendTo(client, { type: 'pong', id: msg.id ?? null, ts: Date.now() })
					}
				} catch {
					/* ignore malformed json */
				}
			}
		}

		socket.on('data', handleChunk)
		socket.on('end', cleanup)
		socket.on('close', cleanup)
		socket.on('error', cleanup)

		// Send assigned self identity + current viewers + current live agent statuses immediately
		const remotePolicy = client.isRemote && typeof getRemotePolicy === 'function' ? getRemotePolicy() : null
		const rawMachineStates = typeof getMachineStates === 'function' ? getMachineStates() : {}
		const safeMachineStates = client.isRemote
			? rawMachineStates && rawMachineStates.local
				? { local: stripLocalMtlsFields(rawMachineStates.local) }
				: {}
			: !client.isHostAdmin && rawMachineStates && rawMachineStates.local
				? { ...rawMachineStates, local: stripLocalMtlsFields(rawMachineStates.local) }
				: rawMachineStates
		const rawMachinesCatalog = typeof getMachinesCatalog === 'function' ? getMachinesCatalog() : null
		const safeMachinesCatalog =
			client.isRemote && rawMachinesCatalog
				? { local: stripLocalMtlsFields(rawMachinesCatalog.local || null), machines: [] }
				: !client.isHostAdmin && rawMachinesCatalog
					? { ...rawMachinesCatalog, local: stripLocalMtlsFields(rawMachinesCatalog.local || null) }
					: rawMachinesCatalog
		sendTo(client, {
			type: 'hello',
			bootId: typeof getBootId === 'function' ? getBootId() : null,
			self: {
				sessionId: client.sessionId,
				name: client.name,
				color: client.color,
				deviceId: client.deviceId,
				deviceLabel: client.deviceLabel,
				deviceKind: client.deviceKind
			},
			viewers: client.isRemote && remotePolicy?.panes_view === false ? [] : snapshotViewers(),
			statuses:
				client.isRemote && remotePolicy?.panes_view === false
					? {}
					: typeof getAgentStatuses === 'function'
						? getAgentStatuses()
						: {},
			machines: safeMachineStates,
			machinesCatalog: safeMachinesCatalog,
			paneDags:
				client.isRemote && remotePolicy?.dags_templates === false
					? {}
					: typeof getDags === 'function'
						? getDags()
						: {},
			watches:
				client.isRemote && remotePolicy?.loops_expose === false
					? { global_enabled: false, watches: [], kills: [] }
					: typeof getWatches === 'function'
						? getWatches()
						: { watches: [], kills: [] },
			secretPrompts: client.isHostAdmin
				? typeof getSecretPrompts === 'function'
					? getSecretPrompts()
					: []
				: [],
			usage:
				client.isRemote && remotePolicy?.traces_evals_expose === false
					? null
					: typeof getUsage === 'function'
						? getUsage()
						: null
		})
		broadcastPresence()

		if (head && head.length > 0) handleChunk(head)
	}

	return {
		handleUpgrade,
		snapshotViewers,
		getOtherViewersFor,
		countSessionsForDevice,
		broadcastPresence,
		broadcastStatuses,
		broadcastMachineStates,
		broadcastMachinesCatalog,
		broadcastDevicesUpdate,
		broadcastNotification,
		broadcastSessionSnapshot,
		broadcastSessionEvent,
		broadcastDagUpdate,
		broadcastWatchesUpdate,
		broadcastSecretPrompts,
		broadcastUsage
	}
}
