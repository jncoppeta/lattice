/**
 * Lattice machine mesh: `m:w:t:p` addressing + hub relay.
 *
 * Every host (Web UI or headless `lattice host`) has a stable identity
 * (`machine_id`, short `name`, display `label`). A pane address is
 *
 *   m:w:t:p          4 segments — machine, workspace, tab, pane (always machine-qualified)
 *   <query>@m        any local target form (label, harness, w:t:p, …) on machine `m`
 *   m:<query>        convenience form; only treated as a machine when `m` names a known
 *                    machine AND the whole string does not already resolve locally
 *   w:t:p / <query>  unqualified — resolved on the machine handling the request
 *
 * Routing from any host:
 *   self    -> handled locally
 *   tunnel  -> this host connected to `m` (SSH/Tailcat) and forwards `/api/rpc` to it
 *   relay   -> `m` is known through an upstream hub that polls this host
 *              (`POST /api/mesh/poll`); requests are queued for that hub, which routes them
 *              to itself or to any of its own tunnels. This is what lets a remote host reach
 *              the hub's agents, and lets two remotes reach each other through the hub.
 */

import crypto from 'node:crypto'
import os from 'node:os'

export const LOCAL_MACHINE_ALIASES = new Set(['local', 'self', '.', 'this', 'localhost'])
export const MAX_MESH_HOPS = 4
const MACHINE_TOKEN_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/
const DEFAULT_LOCAL_LABEL = 'This computer'
const CROCKFORD32 = '0123456789abcdefghjkmnpqrstvwxyz'

/**
 * Deterministic 4-char Crockford Base32 immutable machine code (`m<id>`, e.g. `m7k2`)
 * derived from the machine's persistent UUID so every host in the mesh agrees on the
 * exact same `m<id>` regardless of tunnel order, reconnects, or label renames.
 */
export function machineCodeFor(seed) {
	const raw = String(seed || '').trim()
	if (!raw) return 'm0000'
	const h = crypto.createHash('sha256').update(raw).digest()
	// Pack first 20 bits into 4 unambiguous 5-bit Crockford Base32 chars
	const bits = ((h[0] << 16) | (h[1] << 8) | h[2]) >>> 4
	return (
		'm' +
		CROCKFORD32[(bits >>> 15) & 31] +
		CROCKFORD32[(bits >>> 10) & 31] +
		CROCKFORD32[(bits >>> 5) & 31] +
		CROCKFORD32[bits & 31]
	)
}

/** Lowercase, `[a-z0-9._-]` only, so a machine name never contains `:` or `@`. */
export function machineSlug(label) {
	return String(label || '')
		.trim()
		.toLowerCase()
		.replace(/[^a-z0-9._-]+/g, '-')
		.replace(/^[-.]+|[-.]+$/g, '')
		.slice(0, 48)
}

/**
 * The short machine name used in addresses: the custom label when the user set one,
 * otherwise the hostname (so two hosts never both default to `this-computer`).
 */
export function machineNameFor(label, hostname = os.hostname()) {
	const custom = String(label || '').trim()
	if (custom && custom !== DEFAULT_LOCAL_LABEL) {
		const slug = machineSlug(custom)
		if (slug) return slug
	}
	return machineSlug(hostname) || 'local'
}

export function newMachineId() {
	return crypto.randomUUID()
}

/**
 * Split a raw target into `{ machine, rest, explicit }`.
 * `explicit` means the syntax itself demands a machine (`@m` or 4 segments).
 */
export function parseAddress(raw) {
	const s = String(raw || '').trim()
	if (!s) return { machine: null, rest: '', explicit: false }
	const at = s.lastIndexOf('@')
	if (at > 0 && at < s.length - 1) {
		const machine = s.slice(at + 1).trim()
		const rest = s.slice(0, at).trim()
		if (rest && MACHINE_TOKEN_RE.test(machine)) return { machine, rest, explicit: true }
	}
	const parts = s.split(':')
	if (parts.length >= 2 && MACHINE_TOKEN_RE.test(parts[0])) {
		const rest = parts.slice(1).join(':')
		if (rest) return { machine: parts[0], rest, explicit: parts.length >= 4 }
	}
	return { machine: null, rest: s, explicit: false }
}

export function formatAddress(machineName, target) {
	const t = String(target || '')
	if (!machineName || !t) return t
	return `${machineName}:${t}`
}

function keysFor(entry, extra = []) {
	const out = new Set()
	const add = (v) => {
		const s = String(v || '').trim().toLowerCase()
		if (s) out.add(s)
	}
	add(entry?.machine_id)
	add(entry?.code)
	if (entry?.machine_id) add(machineCodeFor(entry.machine_id))
	add(entry?.name)
	add(entry?.label)
	add(machineSlug(entry?.label))
	for (const a of entry?.aliases || []) add(a)
	for (const e of extra) add(e)
	return out
}

/**
 * Resolve a machine reference against this host's view of the mesh.
 *
 * @param {string} ref
 * @param {{
 *   self: { machine_id: string, name: string, code?: string, label?: string, hostname?: string },
 *   tunnels?: Array<{ id: string, label?: string, identity?: { machine_id?: string, name?: string, code?: string, label?: string } | null }>,
 *   peers?: Array<{ machine_id: string, name: string, code?: string, label?: string, aliases?: string[], via: string, hops?: number }>
 * }} dir
 * @returns {null | { kind: 'self', name: string, code: string } | { kind: 'tunnel', id: string, name: string, code: string, machine_id: string | null } | { kind: 'relay', via: string, name: string, code: string, machine_id: string }}
 */
export function matchMachine(ref, { self, tunnels = [], peers = [] }) {
	const q = String(ref || '').trim().toLowerCase()
	if (!q) return null
	const selfCode = self?.code || machineCodeFor(self?.machine_id || self?.name || 'local')
	const selfKeys = keysFor(self, [selfCode, machineSlug(self?.hostname)])
	if (LOCAL_MACHINE_ALIASES.has(q) || selfKeys.has(q)) {
		return { kind: 'self', name: self?.name || 'local', code: selfCode }
	}
	for (const t of tunnels) {
		const ident = t.identity || null
		// Always compute `tCode` deterministically from machine_id/id — never trust remote-supplied `code`!
		const tCode = machineCodeFor(ident?.machine_id || t.id || t.label)
		const safeIdent = ident
			? { machine_id: ident.machine_id, name: ident.name, label: ident.label }
			: {}
		const keys = keysFor(safeIdent, [tCode, t.id, t.label, machineSlug(t.label)])
		if (!keys.has(q)) continue
		if (ident?.machine_id && self?.machine_id && ident.machine_id === self.machine_id) {
			return { kind: 'self', name: self.name, code: selfCode }
		}
		return {
			kind: 'tunnel',
			id: t.id,
			name: ident?.name || machineSlug(t.label) || t.id,
			code: tCode,
			machine_id: ident?.machine_id || null
		}
	}
	// Prefer the shortest relay path when several hubs advertise the same machine
	const relayHits = peers
		.filter((p) => p.machine_id !== self?.machine_id && keysFor(p).has(q))
		.sort((a, b) => (a.hops || 1) - (b.hops || 1))
	if (relayHits.length > 0) {
		const p = relayHits[0]
		return {
			kind: 'relay',
			via: p.via,
			name: p.name,
			code: p.code || machineCodeFor(p.machine_id || p.name),
			machine_id: p.machine_id
		}
	}
	return null
}

const MESH_LONG_METHOD_RE =
	/^(?:agent|session\.pane)\.(?:ask|wait|run)$|^agent\.(?:open|spawn)$|^session\.(?:workspace|tab|pane)\.open$|^adapter\.invoke$|^loop\.run_now$|^flow\.apply$|^queue\.pull$|^msg\.inbox$/

/** Forward deadline: long-running comms & automation RPCs get their own timeout/wait_ms plus slack (never a flat 15s). */
export function meshTimeoutFor(method, params) {
	const t = Math.max(Number(params?.timeout_ms) || 0, Number(params?.wait_ms) || 0)
	const m = String(method || '').trim().toLowerCase()
	if (m === 'queue.pull' || m === 'msg.inbox') {
		return Math.max(15_000, t + 10_000)
	}
	if (m === 'adapter.invoke' || m === 'loop.run_now' || m === 'flow.apply') {
		return Math.max(t || 60_000, 30_000) + 15_000
	}
	if (MESH_LONG_METHOD_RE.test(m)) return Math.max(t || 125_000, 30_000) + 15_000
	return Math.max(15_000, t + 5_000)
}

/** Strip same-host caller hints before a request leaves this machine. */
export function stripCallerHints(params) {
	const out = { ...(params || {}) }
	delete out._caller_pid
	delete out._caller_cwd
	delete out._caller_seat_id
	delete out.caller_pid
	delete out.caller_cwd
	delete out.caller_seat_id
	delete out._machine
	return out
}

/** Remote-sender key used by reply waiters and last-sender tracking. */
export function remoteSenderKey(from) {
	if (!from || !from.seat_id) return null
	return `${from.machine_id || from.machine || 'remote'}/${from.seat_id}`
}

function timingSafeTokenEqual(a, b) {
	if (typeof a !== 'string' || typeof b !== 'string' || !a || !b) return false
	const ba = Buffer.from(a, 'utf8')
	const bb = Buffer.from(b, 'utf8')
	if (ba.length !== bb.length) return false
	return crypto.timingSafeEqual(ba, bb)
}

/**
 * Downstream side of the relay: an upstream hub long-polls this host and receives
 * the requests this host wants routed through it.
 */
export function createRelayEndpoint({ now = () => Date.now(), peerTtlMs = 75_000, maxUpstreams = 32 } = {}) {
	/** @type {Map<string, { hub: any, peers: any[], lastSeen: number, queue: any[], waiter: null | ((reqs: any[]) => void), owner: string | null, sessionToken: string | null }>} */
	const upstreams = new Map()
	/** @type {Map<string, { resolve: Function, reject: Function, timer: any, hubId: string, owner: string | null, sessionToken: string | null }>} */
	const pending = new Map()
	const MAX_UPSTREAMS = Math.max(1, Math.min(32, Number(maxUpstreams) || 32))
	const MAX_PEERS_PER_HUB = 64
	const MAX_ALIASES_PER_PEER = 8
	const MAX_QUEUE_PER_HUB = 128
	const MAX_PENDING_REQUESTS = 256

	function pruneExpiredUpstreams() {
		for (const [hubId, u] of upstreams) {
			if (!alive(u) && u.queue.length === 0) upstreams.delete(hubId)
		}
	}

	function upstream(hubId) {
		let u = upstreams.get(hubId)
		if (!u) {
			pruneExpiredUpstreams()
			if (upstreams.size >= MAX_UPSTREAMS) {
				throw new Error('maximum connected relay hubs exceeded')
			}
			u = { hub: null, peers: [], lastSeen: 0, queue: [], waiter: null, owner: null, sessionToken: null }
			upstreams.set(hubId, u)
		}
		return u
	}

	function alive(u) {
		return u.waiter !== null || now() - u.lastSeen < peerTtlMs
	}

	/**
	 * Called by `POST /api/mesh/poll`. Resolves with queued requests (immediately when
	 * any are waiting) or `[]` after `timeoutMs`.
	 */
	function poll(
		{ hub, peers = [], session_token: bodySessionToken = null } = {},
		{
			timeoutMs = 25_000,
			owner = null,
			sessionToken: optSessionToken = null,
			requireSessionToken = false,
			reservedMachineIds = null
		} = {}
	) {
		const hubId = String(hub?.machine_id || '').trim().slice(0, 128)
		if (!hubId) return Promise.reject(new Error('mesh poll requires hub.machine_id'))
		if (reservedMachineIds) {
			const collides =
				typeof reservedMachineIds.has === 'function'
					? reservedMachineIds.has(hubId)
					: Array.isArray(reservedMachineIds) && reservedMachineIds.includes(hubId)
			if (collides) {
				const err = new Error(`relay hub '${hubId}' collides with local host or active direct tunnel`)
				err.status = 403
				err.code = 'FORBIDDEN_HUB_COLLISION'
				return Promise.reject(err)
			}
		}
		const normalizedOwner = typeof owner === 'string' && owner.trim() ? owner.trim() : null
		const providedToken =
			(typeof optSessionToken === 'string' && optSessionToken.trim()) ||
			(typeof bodySessionToken === 'string' && bodySessionToken.trim()) ||
			null
		const existing = upstreams.get(hubId)
		if (existing && alive(existing)) {
			if (existing.owner && (!normalizedOwner || existing.owner !== normalizedOwner)) {
				const err = new Error(`relay hub '${hubId}' is already owned by another peer`)
				err.status = 403
				err.code = 'FORBIDDEN_HUB_TAKEOVER'
				return Promise.reject(err)
			}
			if (existing.sessionToken) {
				if (requireSessionToken) {
					if (!timingSafeTokenEqual(existing.sessionToken, providedToken)) {
						const err = new Error(`relay hub '${hubId}' requires a valid session token`)
						err.status = 403
						err.code = 'FORBIDDEN_HUB_TAKEOVER'
						return Promise.reject(err)
					}
				} else if (providedToken && !timingSafeTokenEqual(existing.sessionToken, providedToken)) {
					const err = new Error(`relay hub '${hubId}' rejected invalid session token`)
					err.status = 403
					err.code = 'FORBIDDEN_HUB_TAKEOVER'
					return Promise.reject(err)
				}
			}
		}
		let u
		try {
			u = upstream(hubId)
		} catch (err) {
			return Promise.reject(err)
		}
		if (!existing || !alive(existing)) {
			u.owner = normalizedOwner
			u.sessionToken = crypto.randomBytes(32).toString('hex')
		} else if (!u.owner && normalizedOwner) {
			u.owner = normalizedOwner
		}
		if (!u.sessionToken) {
			u.sessionToken = crypto.randomBytes(32).toString('hex')
		}
		u.hub = {
			machine_id: hubId,
			name: String(hub.name || '').slice(0, 96),
			label: String(hub.label || '').slice(0, 96)
		}
		u.peers = (Array.isArray(peers) ? peers : [])
			.filter((p) => p && p.machine_id && p.name)
			.slice(0, MAX_PEERS_PER_HUB)
			.map((p) => ({
				machine_id: String(p.machine_id).slice(0, 128),
				name: String(p.name).slice(0, 96),
				label: String(p.label || '').slice(0, 96),
				aliases: Array.isArray(p.aliases)
					? p.aliases.slice(0, MAX_ALIASES_PER_PEER).map((a) => String(a).slice(0, 96))
					: [],
				hops: Number(p.hops) || 1
			}))
		u.lastSeen = now()
		if (u.waiter) {
			// A newer poll supersedes an older one from the same hub
			const prev = u.waiter
			u.waiter = null
			prev([])
		}
		if (u.queue.length > 0) {
			const reqs = u.queue.splice(0, 32)
			return Promise.resolve(reqs)
		}
		return new Promise((resolve) => {
			const timer = setTimeout(() => {
				if (u.waiter === deliver) u.waiter = null
				u.lastSeen = now()
				resolve([])
			}, Math.max(50, timeoutMs))
			const deliver = (reqs) => {
				clearTimeout(timer)
				u.lastSeen = now()
				resolve(reqs)
			}
			u.waiter = deliver
		})
	}

	/** Return the current bound session token for `hubId` (if connected). */
	function getSessionToken(hubId) {
		const u = upstreams.get(String(hubId || '').trim())
		if (!u || !alive(u)) return null
		return u.sessionToken || null
	}

	/** Queue a request for `hubId` and wait for its result. */
	function request(hubId, { to, method, params }, { timeoutMs = 30_000 } = {}) {
		const u = upstreams.get(hubId)
		if (!u || !alive(u)) return Promise.reject(new Error(`relay hub ${hubId} is not connected`))
		if (u.queue.length >= MAX_QUEUE_PER_HUB || pending.size >= MAX_PENDING_REQUESTS) {
			return Promise.reject(new Error(`relay queue saturated for hub ${hubId}`))
		}
		const id = `mr-${now().toString(36)}-${crypto.randomBytes(16).toString('hex')}`
		const req = { id, to, method, params }
		return new Promise((resolve, reject) => {
			const timer = setTimeout(() => {
				pending.delete(id)
				const idx = u.queue.indexOf(req)
				if (idx !== -1) u.queue.splice(idx, 1)
				reject(new Error(`relay request ${method} to ${to} timed out after ${timeoutMs}ms`))
			}, Math.max(100, timeoutMs))
			pending.set(id, {
				resolve,
				reject,
				timer,
				hubId,
				owner: u.owner || null,
				sessionToken: u.sessionToken || null
			})
			if (u.waiter) {
				const w = u.waiter
				u.waiter = null
				w([req])
			} else {
				u.queue.push(req)
			}
		})
	}

	/** Called by `POST /api/mesh/result`. */
	function result({ id, result: value, error, session_token: bodySessionToken = null } = {}, callerOpts = {}) {
		const opts = typeof callerOpts === 'string' ? { owner: callerOpts } : callerOpts || {}
		const entry = pending.get(String(id || ''))
		if (!entry) return false
		const normalizedOwner = typeof opts.owner === 'string' && opts.owner.trim() ? opts.owner.trim() : null
		const providedToken =
			(typeof opts.sessionToken === 'string' && opts.sessionToken.trim()) ||
			(typeof bodySessionToken === 'string' && bodySessionToken.trim()) ||
			null
		if (entry.owner && (!normalizedOwner || entry.owner !== normalizedOwner)) {
			if (opts.throwOnUnauthorized) {
				const err = new Error('relay result rejected: peer does not own pending request')
				err.status = 403
				err.code = 'FORBIDDEN_RESULT_OWNER'
				throw err
			}
			return false
		}
		if (entry.sessionToken) {
			if (opts.requireSessionToken) {
				if (!timingSafeTokenEqual(entry.sessionToken, providedToken)) {
					if (opts.throwOnUnauthorized) {
						const err = new Error('relay result rejected: invalid session token')
						err.status = 403
						err.code = 'FORBIDDEN_RESULT_OWNER'
						throw err
					}
					return false
				}
			} else if (providedToken && !timingSafeTokenEqual(entry.sessionToken, providedToken)) {
				if (opts.throwOnUnauthorized) {
					const err = new Error('relay result rejected: invalid session token')
					err.status = 403
					err.code = 'FORBIDDEN_RESULT_OWNER'
					throw err
				}
				return false
			}
		}
		pending.delete(String(id))
		clearTimeout(entry.timer)
		if (error) entry.reject(new Error(typeof error === 'string' ? error : error.message || 'relay error'))
		else entry.resolve(value)
		return true
	}

	/** Machines reachable through upstream hubs (the hub itself + what it advertises). */
	function listPeers() {
		const out = []
		for (const [hubId, u] of upstreams) {
			if (!alive(u) || !u.hub) continue
			out.push({ ...u.hub, aliases: [], hops: 1, via: hubId })
			for (const p of u.peers) {
				if (p.machine_id === hubId) continue
				out.push({ ...p, via: hubId })
			}
		}
		return out
	}

	/** Put requests back when the poll response could not be written (client went away). */
	function requeue(hubId, reqs) {
		const u = upstreams.get(String(hubId || ''))
		if (!u || !Array.isArray(reqs) || reqs.length === 0) return
		const live = reqs.filter((r) => pending.has(r.id))
		if (live.length === 0) return
		if (u.waiter) {
			const w = u.waiter
			u.waiter = null
			w(live)
		} else {
			u.queue.unshift(...live)
		}
	}

	function listHubs() {
		return Array.from(upstreams.values())
			.filter((u) => u.hub)
			.map((u) => ({ ...u.hub, connected: alive(u), last_seen_at: u.lastSeen ? new Date(u.lastSeen).toISOString() : null }))
	}

	function shutdown() {
		for (const u of upstreams.values()) {
			if (u.waiter) {
				const w = u.waiter
				u.waiter = null
				w([])
			}
		}
		for (const [id, entry] of pending) {
			clearTimeout(entry.timer)
			entry.reject(new Error('relay shutting down'))
			pending.delete(id)
		}
	}

	return { poll, request, result, requeue, getSessionToken, listPeers, listHubs, shutdown }
}

/**
 * Upstream (hub) side: one long-poll loop per connected remote host. Each loop
 * advertises this hub + the machines it can reach, learns the remote's identity,
 * and executes the requests the remote wants routed.
 */
export function createMeshLinks({
	listRemotes,
	identity,
	advertisePeers,
	execute,
	fetchImpl = (...a) => fetch(...a),
	pollTimeoutMs = 25_000,
	onIdentity = null,
	log = () => {}
}) {
	/** @type {Map<string, { stop: boolean, baseUrl: string, failures: number, sessionToken: string | null }>} */
	const loops = new Map()
	/** @type {Map<string, any>} */
	const identities = new Map()
	let running = false

	async function postJson(url, body, timeoutMs, extraHeaders = null) {
		const headers = { 'content-type': 'application/json', ...(extraHeaders || {}) }
		const res = await fetchImpl(url, {
			method: 'POST',
			headers,
			body: JSON.stringify(body),
			signal: AbortSignal.timeout(timeoutMs)
		})
		const parsed = await res.json().catch(() => ({}))
		if (!res.ok) {
			const err = new Error(parsed?.error || `HTTP ${res.status}`)
			err.status = res.status
			throw err
		}
		return parsed
	}

	async function runRequest(remoteId, baseUrl, req, sessionToken = null) {
		let payload
		try {
			const value = await execute(req, { remoteId, identity: identities.get(remoteId) || null })
			payload = { id: req.id, result: value === undefined ? null : value }
		} catch (err) {
			payload = { id: req.id, error: err instanceof Error ? err.message : String(err) }
		}
		if (sessionToken) payload.session_token = sessionToken
		try {
			await postJson(
				new URL('/api/mesh/result', baseUrl),
				payload,
				15_000,
				sessionToken ? { 'x-lattice-mesh-session': sessionToken } : null
			)
		} catch (err) {
			log(`mesh: result for ${req.id} to ${remoteId} failed: ${err?.message || err}`)
		}
	}

	async function loop(remoteId) {
		const state = loops.get(remoteId)
		let activeReqs = 0
		const MAX_CONCURRENT_POLL_REQS = 8
		const MAX_POLL_BATCH = 32
		while (state && !state.stop && running) {
			try {
				const pollBody = {
					hub: identity(),
					peers: advertisePeers(remoteId, identities.get(remoteId) || null),
					timeout_ms: pollTimeoutMs
				}
				if (state.sessionToken) pollBody.session_token = state.sessionToken
				const body = await postJson(
					new URL('/api/mesh/poll', state.baseUrl),
					pollBody,
					pollTimeoutMs + 10_000,
					state.sessionToken ? { 'x-lattice-mesh-session': state.sessionToken } : null
				)
				state.failures = 0
				if (typeof body?.session_token === 'string' && body.session_token.trim()) {
					state.sessionToken = body.session_token.trim()
				}
				if (body?.self?.machine_id) {
					const rawMid = String(body.self.machine_id).trim().slice(0, 128)
					const selfMid = String(identity()?.machine_id || '')
					let collides = !rawMid || (selfMid && rawMid === selfMid)
					if (!collides) {
						for (const [otherId, otherIdent] of identities.entries()) {
							if (otherId !== remoteId && otherIdent?.machine_id === rawMid) {
								collides = true
								break
							}
						}
					}
					if (!collides) {
						const safeSelf = {
							machine_id: rawMid,
							code: machineCodeFor(rawMid),
							name: String(body.self.name || '').trim().slice(0, 96),
							label: String(body.self.label || '').trim().slice(0, 96)
						}
						const prev = identities.get(remoteId)
						identities.set(remoteId, safeSelf)
						if (!prev || prev.machine_id !== safeSelf.machine_id || prev.name !== safeSelf.name) {
							onIdentity?.(remoteId, safeSelf)
						}
					}
				}
				const incomingReqs = Array.isArray(body?.requests) ? body.requests.slice(0, MAX_POLL_BATCH) : []
				const activeToken = state.sessionToken
				for (const req of incomingReqs) {
					if (activeReqs >= MAX_CONCURRENT_POLL_REQS) break
					activeReqs += 1
					void runRequest(remoteId, state.baseUrl, req, activeToken).finally(() => {
						activeReqs -= 1
					})
				}
			} catch (err) {
				if (state.stop || !running) break
				if (err?.status === 403) state.sessionToken = null
				state.failures += 1
				// Older remote hosts without `/api/mesh/poll` return 404/501 — back off calmly
				// to 60s instead of spamming failed requests every few seconds (auto-heals on upgrade).
				const unsupported = err?.status === 404 || err?.status === 501
				const delay = unsupported
					? 60_000
					: Math.min(15_000, 500 * 2 ** Math.min(5, state.failures - 1))
				log(`mesh: poll ${remoteId} failed (${err?.message || err}); retry in ${delay}ms`)
				await new Promise((r) => {
					const t = setTimeout(r, delay)
					t.unref?.()
				})
			}
		}
	}

	/** Reconcile loops with the currently connected remotes (`[{ id, baseUrl }]`). */
	function sync() {
		if (!running) return
		const wanted = new Map((listRemotes() || []).filter((r) => r && r.id && r.baseUrl).map((r) => [r.id, r.baseUrl]))
		for (const [id, state] of loops) {
			if (!wanted.has(id) || wanted.get(id) !== state.baseUrl) {
				state.stop = true
				loops.delete(id)
			}
		}
		for (const [id, baseUrl] of wanted) {
			if (loops.has(id)) continue
			loops.set(id, { stop: false, baseUrl, failures: 0, sessionToken: null })
			void loop(id)
		}
	}

	function start() {
		running = true
		sync()
	}

	function stop() {
		running = false
		for (const state of loops.values()) state.stop = true
		loops.clear()
	}

	return {
		start,
		stop,
		sync,
		getIdentity: (remoteId) => identities.get(remoteId) || null,
		identities: () => new Map(identities)
	}
}
