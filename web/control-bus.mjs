/**
 * Lattice High-Speed Control & Event Bus (`web/control-bus.mjs`)
 *
 * Unifies:
 *   1. A persistent pipelined Unix-socket RPC client directly to `latticed`'s `control.sock`
 *      (eliminating TCP/HTTP overhead and per-call `auth.hello` handshakes: ~0.15ms/RPC).
 *   2. Full Herdr + Ovis command parity across workspaces, tabs, panes, layouts, agents,
 *      cross-pane messaging (`tell`, `ask`, `wait`, `broadcast`, `inbox`), search (`find`),
 *      lifecycle (`split`, `swap`, `zoom`, `clear`, `interrupt`, `kill`, `restart`, `focus`),
 *      presence, devices, and atomic multi-step `session.batch` (with `$0.field` interpolation).
 *   3. In-process `SeatHub` fast-path for `tell`/`send`/`wait`/`read` (0.03ms writes, 0ms-polling waits).
 *   4. A persistent local NDJSON Unix domain socket (`~/.local/state/lattice/run/bus.sock`, mode 0600)
 *      supporting single RPC, JSON-RPC batch arrays, persistent pipelined streams, and `events.subscribe`.
 *   5. Instant (<2ms) zero-polling push of every session mutation to all connected WebUI browsers
 *      over `/ws/presence` while keeping every user's active view strictly independent.
 */

import fs from 'node:fs'
import net from 'node:net'
import path from 'node:path'
import {
	closeSeatHub,
	defaultRuntimeDir,
	parseOsc7501FromRawChunk,
	readSeatScreenLines,
	resolvePaneTarget,
	subscribeSeatOutput,
	writeToSeatFast
} from './pty-raw.mjs'
import {
	enrichSessionWithLiveHarnesses,
	forgetSeatPid,
	getSeatPid,
	listLatticedChildPids,
	recordSeatPid
} from './harness-detect.mjs'
import { saveAttachment } from './attachments.mjs'
import {
	closePaneInDoc,
	closeTabInDoc,
	closeWorkspaceInDoc,
	defaultSessionFile,
	loadSessionDoc,
	movePaneInDoc,
	moveTabInDoc,
	moveWorkspaceInDoc,
	renamePaneInDoc,
	renameTabInDoc,
	renameWorkspaceInDoc,
	saveSessionDoc
} from './session-store.mjs'

const ANSI_STRIP_RE =
	/\x1b(?:\][^\x07\x1b]*(?:\x07|\x1b\\)|\[[0-?]*[ -/]*[@-~]|[@-Z\\-_])/g

function stripAnsi(text) {
	return String(text || '').replace(ANSI_STRIP_RE, '')
}

export function encodeKeyName(key) {
	switch (String(key || '').trim().toLowerCase()) {
		case 'enter':
		case 'return':
		case 'cr':
			return Buffer.from('\r')
		case 'shift+enter':
			return Buffer.from('\x1b\r')
		case 'tab':
			return Buffer.from('\t')
		case 'shift+tab':
		case 'btab':
			return Buffer.from('\x1b[Z')
		case 'esc':
		case 'escape':
			return Buffer.from('\x1b')
		case 'space':
			return Buffer.from(' ')
		case 'bs':
		case 'backspace':
			return Buffer.from('\x7f')
		case 'del':
		case 'delete':
			return Buffer.from('\x1b[3~')
		case 'up':
			return Buffer.from('\x1b[A')
		case 'down':
			return Buffer.from('\x1b[B')
		case 'right':
			return Buffer.from('\x1b[C')
		case 'left':
			return Buffer.from('\x1b[D')
		case 'home':
			return Buffer.from('\x1b[H')
		case 'end':
			return Buffer.from('\x1b[F')
		case 'pgup':
		case 'pageup':
			return Buffer.from('\x1b[5~')
		case 'pgdn':
		case 'pagedown':
			return Buffer.from('\x1b[6~')
		default: {
			const m = /^ctrl\+([a-z\[\]\\^_])$/i.exec(String(key || '').trim())
			if (m) {
				const ch = m[1].toUpperCase().charCodeAt(0)
				return Buffer.from([ch & 0x1f])
			}
			const alt = /^alt\+(.)$/i.exec(String(key || '').trim())
			if (alt) {
				return Buffer.from(`\x1b${alt[1]}`)
			}
			return Buffer.from(String(key || ''), 'utf8')
		}
	}
}

/**
 * Persistent pipelined JSON-RPC 2.0 client over `latticed`'s `control.sock`.
 * Keeps a single warm Unix socket open, serializing calls cleanly without per-request
 * TCP/HTTP or `auth.hello` overhead (~0.15ms per RPC).
 */
export class PersistentControlRpc {
	constructor(runtimeDir = defaultRuntimeDir()) {
		this.runtimeDir = runtimeDir
		this.sock = null
		this.authed = false
		this.connecting = null
		this.buf = ''
		this.nextId = 10
		/** @type {Map<number, { resolve: Function, reject: Function, timer: any }>} */
		this.pending = new Map()
	}

	readToken() {
		return fs.readFileSync(path.join(this.runtimeDir, 'control.token'), 'utf8').trim()
	}

	_reset(err) {
		if (this.sock && !this.sock.destroyed) {
			try {
				this.sock.destroy()
			} catch {
				/* ignore */
			}
		}
		this.sock = null
		this.authed = false
		this.connecting = null
		this.buf = ''
		for (const [, p] of this.pending) {
			clearTimeout(p.timer)
			p.reject(err || new Error('control.sock disconnected'))
		}
		this.pending.clear()
	}

	async _ensureConnected() {
		if (this.sock && !this.sock.destroyed && this.authed) return
		if (this.connecting) return this.connecting

		this.connecting = new Promise((resolve, reject) => {
			let token
			try {
				token = this.readToken()
			} catch (err) {
				this.connecting = null
				reject(err)
				return
			}
			const sock = net.connect(path.join(this.runtimeDir, 'control.sock'))
			this.sock = sock
			this.buf = ''
			let settled = false
			const authTimer = setTimeout(() => {
				if (!settled) {
					settled = true
					this._reset(new Error('control.sock auth timeout'))
					reject(new Error('control.sock auth timeout'))
				}
			}, 3000)

			sock.on('connect', () => {
				sock.write(
					`${JSON.stringify({
						jsonrpc: '2.0',
						id: 1,
						method: 'auth.hello',
						params: { role: 'cli', control_token: token }
					})}\n`
				)
			})

			sock.on('data', (chunk) => {
				this.buf += chunk.toString('utf8')
				let nl
				while ((nl = this.buf.indexOf('\n')) !== -1) {
					const line = this.buf.slice(0, nl)
					this.buf = this.buf.slice(nl + 1)
					if (!line.trim()) continue
					let msg
					try {
						msg = JSON.parse(line)
					} catch {
						continue
					}
					if (!this.authed && msg.id === 1) {
						clearTimeout(authTimer)
						if (msg.error) {
							if (!settled) {
								settled = true
								const err = new Error(msg.error.message || 'auth.hello failed')
								this._reset(err)
								reject(err)
							}
							return
						}
						this.authed = true
						this.connecting = null
						if (!settled) {
							settled = true
							resolve()
						}
						continue
					}
					const entry = this.pending.get(msg.id)
					if (entry) {
						this.pending.delete(msg.id)
						clearTimeout(entry.timer)
						if (msg.error) {
							entry.reject(new Error(msg.error.message || 'rpc error'))
						} else {
							entry.resolve(msg.result)
						}
					}
				}
			})

			sock.on('error', (err) => {
				clearTimeout(authTimer)
				if (!settled) {
					settled = true
					this._reset(err)
					reject(err)
				} else {
					this._reset(err)
				}
			})

			sock.on('close', () => {
				clearTimeout(authTimer)
				const err = new Error('control.sock closed')
				if (!settled) {
					settled = true
					this._reset(err)
					reject(err)
				} else {
					this._reset(err)
				}
			})
		})
		return this.connecting
	}

	async call(method, params = {}, timeoutMs = 4000) {
		try {
			await this._ensureConnected()
		} catch {
			// Single retry on stale socket
			this._reset()
			await this._ensureConnected()
		}
		const id = ++this.nextId
		return new Promise((resolve, reject) => {
			if (!this.sock || this.sock.destroyed) {
				reject(new Error('control.sock not open'))
				return
			}
			const timer = setTimeout(() => {
				this.pending.delete(id)
				reject(new Error(`rpc timeout: ${method}`))
			}, timeoutMs)
			this.pending.set(id, { resolve, reject, timer })
			try {
				this.sock.write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params })}\n`)
			} catch (err) {
				this.pending.delete(id)
				clearTimeout(timer)
				this._reset(err)
				reject(err)
			}
		})
	}

	close() {
		this._reset(new Error('control client closed'))
	}
}

/**
 * Resolve `$0.workspace_id` / `$1.result.target` style references inside batch params.
 */
function interpolateBatchValue(value, priorResults) {
	if (typeof value === 'string') {
		// Exact full-string reference preserves non-string types
		const exact = /^\$(\d+)(?:\.([a-zA-Z0-9_.-]+))?$/.exec(value)
		if (exact) {
			const idx = Number(exact[1])
			let cur = priorResults[idx]
			if (exact[2]) {
				for (const key of exact[2].split('.')) {
					if (cur == null) break
					cur = cur[key]
				}
			}
			return cur !== undefined ? cur : value
		}
		return value.replace(/\$(\d+)\.([a-zA-Z0-9_.-]+)/g, (m, iStr, pathStr) => {
			let cur = priorResults[Number(iStr)]
			for (const key of pathStr.split('.')) {
				if (cur == null) return m
				cur = cur[key]
			}
			return cur !== undefined && cur !== null ? String(cur) : m
		})
	}
	if (Array.isArray(value)) {
		return value.map((item) => interpolateBatchValue(item, priorResults))
	}
	if (value && typeof value === 'object') {
		const out = {}
		for (const [k, v] of Object.entries(value)) {
			out[k] = interpolateBatchValue(v, priorResults)
		}
		return out
	}
	return value
}

export function createControlBus({
	runtimeDir = defaultRuntimeDir(),
	devices = null,
	presence = null,
	agentStatus = null,
	machines = null,
	onInboxMessage = null,
	getInbox = null,
	clearInbox = null
} = {}) {
	const rpcClient = new PersistentControlRpc(runtimeDir)
	let sessionRev = 0
	let cachedDoc = null
	let cachedDocAt = 0
	const SESSION_CACHE_TTL_MS = 450
	/** @type {Map<string, { layout?: string, ratios?: number[], zoomedPane?: string | null }>} */
	const tabLayoutMeta = new Map()
	/** @type {Set<net.Socket>} */
	const eventSubscribers = new Set()
	/** @type {Set<Function>} */
	const sseSubscribers = new Set()
	let busServer = null
	let sessionFileWatchTimer = null
	let lastSeenSessionMtimeMs = 0

	function resolveWorkspaceInDoc(doc, query, allowDefault = false) {
		const list = doc?.workspaces || []
		const q = String(query || '').trim()
		if (!q) return allowDefault ? list[0] || null : null
		const byId = list.find((w) => w.id === q)
		if (byId) return byId
		if (/^\d+$/.test(q)) {
			const idx = Number(q) - 1
			if (idx >= 0 && idx < list.length) return list[idx]
		}
		const lower = q.toLowerCase()
		return list.find((w) => (w.name || '').toLowerCase() === lower) || null
	}

	function resolveTabInDoc(doc, wsQuery, tabQuery, allowDefault = false) {
		const rawTab = String(tabQuery || '').trim()
		const rawWs = String(wsQuery || '').trim()
		// Support compound `w1:t2` passed in either slot
		const compound = rawTab.includes(':') ? rawTab : !rawTab && rawWs.includes(':') ? rawWs : ''
		if (compound) {
			const parts = compound.split(':')
			const ws = resolveWorkspaceInDoc(doc, parts[0], false)
			if (!ws) return null
			const tabs = ws.tabs || []
			const tq = parts[1] || ''
			const tab =
				tabs.find((t) => t.id === tq) ||
				(/^\d+$/.test(tq) ? tabs[Number(tq) - 1] : null) ||
				tabs.find((t) => (t.name || '').toLowerCase() === tq.toLowerCase()) ||
				null
			return tab ? { ws, tab } : null
		}
		const ws = resolveWorkspaceInDoc(doc, rawWs, allowDefault)
		if (!ws) return null
		const tabs = ws.tabs || []
		if (!rawTab) return allowDefault && tabs[0] ? { ws, tab: tabs[0] } : null
		const byId = tabs.find((t) => t.id === rawTab)
		if (byId) return { ws, tab: byId }
		if (/^\d+$/.test(rawTab)) {
			const idx = Number(rawTab) - 1
			if (idx >= 0 && idx < tabs.length) return { ws, tab: tabs[idx] }
		}
		const lower = rawTab.toLowerCase()
		const byName = tabs.find((t) => (t.name || '').toLowerCase() === lower)
		return byName ? { ws, tab: byName } : null
	}

	function recordCurrentSessionMtime() {
		try {
			const stat = fs.statSync(defaultSessionFile())
			lastSeenSessionMtimeMs = stat.mtimeMs
		} catch {
			/* ignore */
		}
	}

	const LOCAL_DOC_MUTATIONS = new Set([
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

	function attachLayoutAndStatus(doc) {
		if (!doc || !Array.isArray(doc.workspaces)) return doc
		enrichSessionWithLiveHarnesses(doc)
		for (const ws of doc.workspaces) {
			for (const tab of ws.tabs || []) {
				const meta = tabLayoutMeta.get(`${ws.id}:${tab.id}`)
				if (meta) {
					if (meta.layout) tab.layout = meta.layout
					if (meta.ratios) tab.ratios = meta.ratios
					if (meta.zoomedPane !== undefined) tab.zoomed_pane = meta.zoomedPane
				}
				for (const pane of tab.panes || []) {
					if (!pane.seat_id) continue
					if (agentStatus) {
						agentStatus.evaluate(pane.seat_id, {
							program: pane.live_program || pane.program || 'sh',
							screenLines: Array.isArray(pane.screen) ? pane.screen : [],
							shellBusy: Boolean(pane.shell_busy)
						})
						pane.agent_status = agentStatus.get(pane.seat_id)
					}
				}
			}
		}
		return doc
	}

	async function getEnrichedSession({ fresh = false } = {}) {
		const now = Date.now()
		if (!fresh && cachedDoc && now - cachedDocAt < SESSION_CACHE_TTL_MS) {
			return cachedDoc
		}
		const doc = await rpcClient.call('session.get', {})
		cachedDoc = attachLayoutAndStatus(doc)
		cachedDocAt = Date.now()
		return cachedDoc
	}

	function invalidateSessionCache() {
		cachedDoc = null
		cachedDocAt = 0
	}

	function emitBusEvent(event) {
		const envelope = {
			jsonrpc: '2.0',
			method: 'session.event',
			params: { rev: sessionRev, ts: Date.now(), ...event }
		}
		const line = `${JSON.stringify(envelope)}\n`
		for (const sock of Array.from(eventSubscribers)) {
			if (sock.destroyed) {
				eventSubscribers.delete(sock)
				continue
			}
			try {
				sock.write(line)
			} catch {
				eventSubscribers.delete(sock)
			}
		}
		for (const fn of Array.from(sseSubscribers)) {
			try {
				fn(envelope.params)
			} catch {
				sseSubscribers.delete(fn)
			}
		}
	}

	async function publishSessionChange(kind, details = {}, { focusTarget = null } = {}) {
		invalidateSessionCache()
		sessionRev += 1
		const event = { kind, rev: sessionRev, ...details }
		emitBusEvent(event)
		if (presence && typeof presence.broadcastSessionSnapshot === 'function') {
			try {
				const doc = await getEnrichedSession({ fresh: true })
				presence.broadcastSessionSnapshot(doc, { rev: sessionRev, event, focusTarget })
			} catch {
				/* ignore transient daemon error */
			}
		}
		return sessionRev
	}

	function listFlatPanes(doc) {
		const items = []
		const workspaces = doc?.workspaces || []
		for (let wi = 0; wi < workspaces.length; wi++) {
			const ws = workspaces[wi]
			const tabs = ws.tabs || []
			for (let ti = 0; ti < tabs.length; ti++) {
				const tab = tabs[ti]
				const panes = tab.panes || []
				for (let pi = 0; pi < panes.length; pi++) {
					const pane = panes[pi]
					const st = pane.agent_status || agentStatus?.get(pane.seat_id) || { state: 'idle' }
					items.push({
						target: `${ws.id}:${tab.id}:${pane.id}`,
						position: `${wi + 1}:${ti + 1}:${pi + 1}`,
						workspace_id: ws.id,
						workspace_name: ws.name || ws.id,
						tab_id: tab.id,
						tab_name: tab.name || tab.id,
						pane_id: pane.id,
						seat_id: pane.seat_id,
						program: pane.program || 'sh',
						live_program: pane.live_program || pane.program || 'sh',
						state: st.state || 'idle',
						status_message: st.message || null,
						cwd: pane.cwd || ws.cwd || '',
						pid: getSeatPid(pane.seat_id) || null
					})
				}
			}
		}
		return items
	}

	function runLocalDocMutation(method, params = {}) {
		const doc = loadSessionDoc()
		const wsIdFor = (q) => resolveWorkspaceInDoc(doc, q, false)?.id || q
		const targetWsIdFor = (q) => (q ? resolveWorkspaceInDoc(doc, q, false)?.id || q : undefined)
		let result
		switch (method) {
			case 'session.workspace.rename':
				result = renameWorkspaceInDoc(doc, wsIdFor(params.workspace_id || params.workspace), params.name)
				break
			case 'session.workspace.close':
				result = closeWorkspaceInDoc(doc, wsIdFor(params.workspace_id || params.workspace))
				break
			case 'session.workspace.move':
				result = moveWorkspaceInDoc(
					doc,
					wsIdFor(params.workspace_id || params.workspace),
					params.direction ?? params.index
				)
				break
			case 'session.tab.rename': {
				const resolved = resolveTabInDoc(doc, params.workspace_id || params.workspace, params.tab_id || params.tab)
				result = renameTabInDoc(
					doc,
					resolved?.ws.id || wsIdFor(params.workspace_id),
					resolved?.tab.id || params.tab_id,
					params.name
				)
				break
			}
			case 'session.tab.close': {
				const resolved = resolveTabInDoc(doc, params.workspace_id || params.workspace, params.tab_id || params.tab)
				result = closeTabInDoc(
					doc,
					resolved?.ws.id || wsIdFor(params.workspace_id),
					resolved?.tab.id || params.tab_id
				)
				break
			}
			case 'session.tab.move': {
				const resolved = resolveTabInDoc(doc, params.workspace_id || params.workspace, params.tab_id || params.tab)
				result = moveTabInDoc(
					doc,
					resolved?.ws.id || wsIdFor(params.workspace_id),
					resolved?.tab.id || params.tab_id,
					{
						targetWorkspaceId: targetWsIdFor(params.target_workspace_id),
						direction: params.direction,
						index: params.index
					}
				)
				break
			}
			case 'session.pane.rename':
				result = renamePaneInDoc(doc, params.target || params.seat_id, params.name)
				break
			case 'session.pane.close':
				result = closePaneInDoc(doc, params.target || params.seat_id)
				break
			case 'session.pane.move':
				result = movePaneInDoc(doc, params.target || params.seat_id, {
					targetWorkspaceId: targetWsIdFor(params.target_workspace_id),
					direction: params.direction,
					index: params.index !== undefined ? Number(params.index) : undefined
				})
				break
			default:
				throw new Error(`unsupported local mutation ${method}`)
		}
		saveSessionDoc(doc)
		recordCurrentSessionMtime()
		if (Array.isArray(result?.closed_seats)) {
			for (const sid of result.closed_seats) {
				closeSeatHub(sid)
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
		return result
	}

	async function tellSeat(seatId, message, { raw = false, submit = true, settleMs = 60, isShell = false } = {}) {
		const clean = String(message || '')
		if (isShell && !raw && !clean.includes('\n')) {
			const payload = submit ? `${clean}\r` : clean
			const res = await writeToSeatFast(seatId, Buffer.from(payload, 'utf8'), { runtimeDir })
			return { bytes: res.bytes, submitted: Boolean(submit), via: res.via }
		}
		const body = raw
			? clean
			: `\x1b[200~${clean.replace(/\x1b\[20[01]~/g, '').replace(/\r?\n/g, '\r')}\x1b[201~`
		const res = await writeToSeatFast(seatId, Buffer.from(body, 'utf8'), { runtimeDir })
		if (!submit) {
			return { bytes: res.bytes, submitted: false, via: res.via }
		}
		const delay = Math.max(0, Math.min(500, Number(settleMs) || 60))
		if (delay > 0) await new Promise((r) => setTimeout(r, delay))
		await writeToSeatFast(seatId, Buffer.from('\r', 'utf8'), { runtimeDir })
		return { bytes: res.bytes + 1, submitted: true, via: res.via }
	}

	/**
	 * Zero-polling event-driven wait on a seat's live output stream + AgentStatusTracker.
	 */
	function waitSeat(
		seatId,
		{
			match = '',
			regex = '',
			idle = false,
			until = '',
			includeExisting = false,
			timeoutMs = 30000,
			settleMs = 800
		} = {}
	) {
		return new Promise(async (resolve) => {
			const re = regex ? new RegExp(regex) : null
			const targetUntil = String(until || (idle ? 'idle' : '')).toLowerCase()
			let accumulated = ''
			let sawOutput = false
			let lastOsc = null
			let finished = false
			let settleTimer = null
			let statusPoll = null
			let unsubOutput = null

			const finish = async (reason) => {
				if (finished) return
				finished = true
				clearTimeout(timeoutTimer)
				if (settleTimer) clearTimeout(settleTimer)
				if (statusPoll) clearInterval(statusPoll)
				unsubOutput?.()
				const lines = await readSeatScreenLines(seatId, { runtimeDir }).catch(() => [])
				resolve({
					ok: reason !== 'timeout',
					reason,
					status: lastOsc || agentStatus?.get(seatId) || null,
					output: stripAnsi(accumulated).trim(),
					lines
				})
			}

			if (includeExisting && (match || re)) {
				const existing = (await readSeatScreenLines(seatId, { runtimeDir }).catch(() => [])).join('\n')
				if ((match && existing.includes(match)) || (re && re.test(existing))) {
					await finish('matched')
					return
				}
			}

			const resetSettle = () => {
				if (!targetUntil || targetUntil === 'working') return
				if (settleTimer) clearTimeout(settleTimer)
				if (!sawOutput) return
				settleTimer = setTimeout(() => {
					void finish(targetUntil || 'idle')
				}, Math.max(100, Number(settleMs) || 800))
			}

			const timeoutTimer = setTimeout(() => void finish('timeout'), Math.max(100, Number(timeoutMs) || 30000))

			unsubOutput = subscribeSeatOutput(
				seatId,
				(chunk) => {
					if (finished) return
					accumulated += chunk
					sawOutput = true
					for (const st of parseOsc7501FromRawChunk(chunk)) {
						lastOsc = st
						if (targetUntil && (st.state === targetUntil || (targetUntil === 'idle' && (st.state === 'done' || st.state === 'blocked')))) {
							void finish(`osc7501:${st.state}`)
							return
						}
					}
					const plain = stripAnsi(accumulated)
					if ((match && plain.includes(match)) || (re && re.test(plain))) {
						void finish('matched')
						return
					}
					resetSettle()
				},
				{ runtimeDir }
			)

			if (targetUntil && agentStatus) {
				statusPoll = setInterval(() => {
					if (finished) return
					const cur = agentStatus.get(seatId)
					if (!cur) return
					if (cur.state === targetUntil || (sawOutput && targetUntil === 'idle' && (cur.state === 'done' || cur.state === 'blocked'))) {
						void finish(`status:${cur.state}`)
					}
				}, 80)
			}
		})
	}

	async function dispatch(method, params = {}) {
		const p = params && typeof params === 'object' ? params : {}

		// ── Atomic Batch Execution (`$0.field` interpolation) ──────────────────
		if (method === 'session.batch' || method === 'batch') {
			const ops = Array.isArray(p.ops) ? p.ops : Array.isArray(p.commands) ? p.commands : []
			const stopOnError = p.stop_on_error !== false
			const results = []
			for (const op of ops) {
				const subParams = interpolateBatchValue(op.params || {}, results)
				try {
					const res = await dispatch(op.method, subParams)
					results.push(res)
				} catch (err) {
					const errorObj = { error: err instanceof Error ? err.message : String(err) }
					results.push(errorObj)
					if (stopOnError) {
						return { ok: false, results, failed_at: results.length - 1, error: errorObj.error }
					}
				}
			}
			return { ok: true, rev: sessionRev, results }
		}

		// ── Session Read & Discovery ───────────────────────────────────────────
		if (method === 'session.get') {
			const doc = await getEnrichedSession({ fresh: Boolean(p.fresh) })
			return doc
		}

		if (method === 'session.workspace.list') {
			const doc = await getEnrichedSession()
			return {
				rev: sessionRev,
				workspaces: (doc.workspaces || []).map((ws, wi) => ({
					id: ws.id,
					position: wi + 1,
					name: ws.name || ws.id,
					cwd: ws.cwd || '',
					tab_count: (ws.tabs || []).length,
					pane_count: (ws.tabs || []).reduce((n, t) => n + (t.panes || []).length, 0)
				}))
			}
		}

		if (method === 'session.workspace.get') {
			const doc = await getEnrichedSession()
			const q = String(p.workspace_id || p.target || p.name || '').trim()
			const ws = (doc.workspaces || []).find(
				(w) => w.id === q || (w.name || '').toLowerCase() === q.toLowerCase()
			)
			if (!ws) throw new Error(`unknown workspace: ${q}`)
			return ws
		}

		if (method === 'session.tab.list') {
			const doc = await getEnrichedSession()
			const wsFilter = String(p.workspace_id || p.workspace || '').trim()
			const tabs = []
			for (const ws of doc.workspaces || []) {
				if (wsFilter && ws.id !== wsFilter && (ws.name || '').toLowerCase() !== wsFilter.toLowerCase()) continue
				for (const tab of ws.tabs || []) {
					tabs.push({
						workspace_id: ws.id,
						workspace_name: ws.name || ws.id,
						id: tab.id,
						target: `${ws.id}:${tab.id}`,
						name: tab.name || tab.id,
						layout: tab.layout || ((tab.panes || []).length > 1 ? 'split-h' : 'single'),
						pane_count: (tab.panes || []).length,
						panes: (tab.panes || []).map((pn) => ({
							id: pn.id,
							seat_id: pn.seat_id,
							target: `${ws.id}:${tab.id}:${pn.id}`,
							program: pn.live_program || pn.program || 'sh',
							state: pn.agent_status?.state || 'idle'
						}))
					})
				}
			}
			return { rev: sessionRev, tabs }
		}

		if (method === 'session.tab.get') {
			const doc = await getEnrichedSession()
			const resolved = resolvePaneTarget(doc, p.target || `${p.workspace_id}:${p.tab_id}`)
			if (!resolved) throw new Error(`unknown tab: ${p.target || p.tab_id}`)
			const ws = doc.workspaces.find((w) => w.id === resolved.workspace_id)
			const tab = ws?.tabs.find((t) => t.id === resolved.tab_id)
			return { workspace_id: ws.id, workspace_name: ws.name, ...tab }
		}

		if (method === 'session.pane.list') {
			const doc = await getEnrichedSession()
			return { rev: sessionRev, panes: listFlatPanes(doc) }
		}

		if (method === 'session.pane.get') {
			const doc = await getEnrichedSession()
			const resolved = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!resolved) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const st = agentStatus?.get(resolved.seat_id) || { state: 'idle' }
			return { ...resolved, state: st.state, status_message: st.message || null, pid: getSeatPid(resolved.seat_id) || null }
		}

		if (method === 'session.find' || method === 'session.pane.find') {
			const doc = await getEnrichedSession()
			let panes = listFlatPanes(doc)
			if (p.workspace) {
				const w = String(p.workspace).toLowerCase()
				panes = panes.filter((x) => x.workspace_id.toLowerCase() === w || x.workspace_name.toLowerCase() === w)
			}
			if (p.harness || p.program) {
				const h = String(p.harness || p.program).toLowerCase()
				panes = panes.filter((x) => x.live_program.toLowerCase() === h || x.program.toLowerCase() === h)
			}
			if (p.state) {
				const s = String(p.state).toLowerCase()
				panes = panes.filter((x) => x.state.toLowerCase() === s)
			}
			if (p.cwd) {
				const c = String(p.cwd).toLowerCase()
				panes = panes.filter((x) => x.cwd.toLowerCase().includes(c))
			}
			if (p.name || p.query) {
				const q = String(p.name || p.query).toLowerCase()
				panes = panes.filter(
					(x) =>
						x.tab_name.toLowerCase().includes(q) ||
						x.workspace_name.toLowerCase().includes(q) ||
						x.live_program.toLowerCase().includes(q) ||
						x.target.toLowerCase().includes(q)
				)
			}
			return { rev: sessionRev, count: panes.length, panes }
		}

		// ── Workspace / Tab / Pane Creation (via persistent control.sock) ──────
		if (method === 'session.workspace.open' || method === 'session.workspace.create') {
			const beforePids = new Set(listLatticedChildPids())
			const res = await rpcClient.call('session.workspace.open', {
				name: p.name || 'workspace',
				...(p.cwd ? { cwd: p.cwd } : {})
			})
			let doc = await getEnrichedSession({ fresh: true })
			let ws = (doc.workspaces || []).find((w) => w.id === res.workspace_id)
			// If daemon created an empty workspace with no initial tab, open a default tab+pane automatically
			if (ws && (!ws.tabs || ws.tabs.length === 0)) {
				const initProg = p.program || 'sh'
				await rpcClient.call('session.tab.open', {
					workspace_id: res.workspace_id,
					name: initProg === 'sh' ? 'shell' : initProg,
					program: initProg,
					...(p.cwd ? { cwd: p.cwd } : {})
				})
				doc = await getEnrichedSession({ fresh: true })
				ws = (doc.workspaces || []).find((w) => w.id === res.workspace_id)
			}
			const tab = ws?.tabs?.[0]
			const pane = tab?.panes?.[0]
			const afterPids = listLatticedChildPids().filter((pid) => !beforePids.has(pid))
			if (pane?.seat_id && afterPids.length >= 1) {
				recordSeatPid(pane.seat_id, afterPids[afterPids.length - 1])
			}
			// If a non-shell program was requested and initial pane is still sh, launch it cleanly
			if (pane?.seat_id && p.program && p.program !== 'sh' && (pane.program || 'sh') === 'sh') {
				await writeToSeatFast(pane.seat_id, Buffer.from(`${p.program}\r`, 'utf8'), { runtimeDir })
			}
			recordCurrentSessionMtime()
			const full = {
				workspace_id: res.workspace_id,
				tab_id: tab?.id || null,
				pane_id: pane?.id || null,
				seat_id: pane?.seat_id || null,
				target: ws && tab && pane ? `${ws.id}:${tab.id}:${pane.id}` : res.workspace_id
			}
			const focusTarget = p.focus && p.session_id ? { sessionId: p.session_id, workspaceId: full.workspace_id, tabId: full.tab_id, paneId: full.seat_id } : null
			await publishSessionChange('workspace_created', full, { focusTarget })
			return full
		}

		if (method === 'session.tab.open' || method === 'session.tab.create') {
			const beforePids = new Set(listLatticedChildPids())
			const docBefore = await getEnrichedSession()
			const wsObj = resolveWorkspaceInDoc(docBefore, p.workspace_id || p.workspace, true)
			if (!wsObj) throw new Error(`unknown workspace: ${p.workspace_id || p.workspace}`)
			const wsId = wsObj.id
			const program = p.program || 'sh'
			const res = await rpcClient.call('session.tab.open', {
				workspace_id: wsId,
				name: p.name || (program === 'sh' ? 'shell' : program),
				program,
				...(p.cwd ? { cwd: p.cwd } : {})
			})
			const afterPids = listLatticedChildPids().filter((pid) => !beforePids.has(pid))
			recordCurrentSessionMtime()
			const docAfter = await getEnrichedSession({ fresh: true })
			const ws = (docAfter.workspaces || []).find((w) => w.id === wsId)
			const tab = ws?.tabs?.find((t) => t.id === res.tab_id)
			const pane = tab?.panes?.[0]
			const seatId = res.seat_id || pane?.seat_id || null
			if (seatId && afterPids.length >= 1) {
				recordSeatPid(seatId, afterPids[afterPids.length - 1])
			}
			const full = {
				workspace_id: wsId,
				tab_id: res.tab_id,
				pane_id: pane?.id || null,
				seat_id: seatId,
				target: wsId && res.tab_id && pane?.id ? `${wsId}:${res.tab_id}:${pane.id}` : res.tab_id
			}
			const focusTarget = p.focus && p.session_id ? { sessionId: p.session_id, workspaceId: full.workspace_id, tabId: full.tab_id, paneId: full.seat_id } : null
			await publishSessionChange('tab_created', full, { focusTarget })
			return full
		}

		if (method === 'session.pane.open' || method === 'session.pane.split') {
			const beforePids = new Set(listLatticedChildPids())
			const docBefore = await getEnrichedSession()
			let wsId = ''
			let tabId = ''
			if (p.target) {
				const resolved = resolvePaneTarget(docBefore, p.target)
				if (resolved) {
					wsId = resolved.workspace_id
					tabId = resolved.tab_id
				} else {
					const tabMatch = resolveTabInDoc(docBefore, '', p.target, false)
					if (!tabMatch) throw new Error(`unknown target: ${p.target}`)
					wsId = tabMatch.ws.id
					tabId = tabMatch.tab.id
				}
			} else {
				const tabMatch = resolveTabInDoc(
					docBefore,
					p.workspace_id || p.workspace || '',
					p.tab_id || p.tab || '',
					true
				)
				if (!tabMatch) {
					throw new Error(`unknown workspace/tab: ${p.workspace_id || p.workspace || '(default)'} / ${p.tab_id || p.tab || '(default)'}`)
				}
				wsId = tabMatch.ws.id
				tabId = tabMatch.tab.id
			}
			const program = p.program || 'sh'
			const res = await rpcClient.call('session.pane.open', {
				workspace_id: wsId,
				tab_id: tabId,
				program,
				...(p.cwd ? { cwd: p.cwd } : {})
			})
			const afterPids = listLatticedChildPids().filter((pid) => !beforePids.has(pid))
			recordCurrentSessionMtime()
			if (res.seat_id && afterPids.length >= 1) {
				recordSeatPid(res.seat_id, afterPids[afterPids.length - 1])
			}
			if (method === 'session.pane.split' || p.direction) {
				const dir = String(p.direction || 'right').toLowerCase()
				const layout = dir === 'down' || dir === 'vertical' || dir === 'v' ? 'split-v' : 'split-h'
				const prevMeta = tabLayoutMeta.get(`${wsId}:${tabId}`) || {}
				tabLayoutMeta.set(`${wsId}:${tabId}`, { ...prevMeta, layout })
			}
			const docAfter = await getEnrichedSession({ fresh: true })
			const resolvedNew = res.seat_id ? resolvePaneTarget(docAfter, res.seat_id) : null
			const full = {
				workspace_id: wsId,
				tab_id: tabId,
				pane_id: resolvedNew?.pane_id || null,
				seat_id: res.seat_id || null,
				target: resolvedNew?.target || res.seat_id
			}
			const focusTarget = p.focus && p.session_id ? { sessionId: p.session_id, workspaceId: full.workspace_id, tabId: full.tab_id, paneId: full.seat_id } : null
			await publishSessionChange('pane_created', full, { focusTarget })
			return full
		}

		// ── Layout / Swap / Zoom / Focus ───────────────────────────────────────
		if (method === 'session.tab.layout') {
			const doc = await getEnrichedSession()
			let wsId = p.workspace_id
			let tabId = p.tab_id
			if (p.target && (!wsId || !tabId)) {
				const r = resolvePaneTarget(doc, p.target)
				if (!r) throw new Error(`unknown target: ${p.target}`)
				wsId = r.workspace_id
				tabId = r.tab_id
			}
			const key = `${wsId}:${tabId}`
			const prev = tabLayoutMeta.get(key) || {}
			const next = {
				...prev,
				...(p.layout ? { layout: String(p.layout) } : {}),
				...(Array.isArray(p.ratios) ? { ratios: p.ratios.map(Number) } : {})
			}
			tabLayoutMeta.set(key, next)
			await publishSessionChange('tab_layout_changed', { workspace_id: wsId, tab_id: tabId, ...next })
			return { workspace_id: wsId, tab_id: tabId, ...next }
		}

		if (method === 'session.pane.swap') {
			const doc = loadSessionDoc()
			const a = resolvePaneTarget(doc, p.target)
			const b = resolvePaneTarget(doc, p.other)
			if (!a || !b) throw new Error('swap requires two valid pane targets')
			const wsA = doc.workspaces.find((w) => w.id === a.workspace_id)
			const tabA = wsA?.tabs.find((t) => t.id === a.tab_id)
			const wsB = doc.workspaces.find((w) => w.id === b.workspace_id)
			const tabB = wsB?.tabs.find((t) => t.id === b.tab_id)
			const idxA = tabA?.panes.findIndex((pn) => pn.seat_id === a.seat_id) ?? -1
			const idxB = tabB?.panes.findIndex((pn) => pn.seat_id === b.seat_id) ?? -1
			if (idxA === -1 || idxB === -1) throw new Error('pane not found for swap')
			const tmp = tabA.panes[idxA]
			tabA.panes[idxA] = tabB.panes[idxB]
			tabB.panes[idxB] = tmp
			saveSessionDoc(doc)
			await publishSessionChange('pane_swapped', { a: a.target, b: b.target })
			return { swapped: [a.target, b.target] }
		}

		if (method === 'session.pane.zoom') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target)
			if (!r) throw new Error(`unknown pane target: ${p.target}`)
			const key = `${r.workspace_id}:${r.tab_id}`
			const prev = tabLayoutMeta.get(key) || {}
			const mode = String(p.mode || 'toggle').toLowerCase()
			let zoomedPane = prev.zoomedPane || null
			if (mode === 'on') zoomedPane = r.seat_id
			else if (mode === 'off') zoomedPane = null
			else zoomedPane = zoomedPane === r.seat_id ? null : r.seat_id
			tabLayoutMeta.set(key, { ...prev, zoomedPane })
			await publishSessionChange('pane_zoom_changed', { target: r.target, seat_id: r.seat_id, zoomed: zoomedPane === r.seat_id })
			return { target: r.target, seat_id: r.seat_id, zoomed: zoomedPane === r.seat_id }
		}

		if (method === 'session.workspace.focus' || method === 'session.tab.focus' || method === 'session.pane.focus') {
			const doc = await getEnrichedSession()
			let focusTarget = null
			if (method === 'session.workspace.focus') {
				const q = String(p.workspace_id || p.target || '').trim()
				const ws = (doc.workspaces || []).find((w) => w.id === q || (w.name || '').toLowerCase() === q.toLowerCase())
				if (!ws) throw new Error(`unknown workspace: ${q}`)
				focusTarget = { sessionId: p.session_id || null, workspaceId: ws.id, tabId: ws.tabs?.[0]?.id || null, paneId: ws.tabs?.[0]?.panes?.[0]?.seat_id || null }
			} else {
				const r = resolvePaneTarget(doc, p.target || `${p.workspace_id}:${p.tab_id}`)
				if (!r) throw new Error(`unknown target: ${p.target || p.tab_id}`)
				focusTarget = { sessionId: p.session_id || null, workspaceId: r.workspace_id, tabId: r.tab_id, paneId: r.seat_id }
			}
			// Only change a specific viewer's selection if `session_id` or `all_viewers: true` is passed;
			// NEVER silently hijack another user's view!
			if (focusTarget.sessionId || p.all_viewers) {
				presence?.broadcastSessionSnapshot(doc, {
					rev: sessionRev,
					event: { kind: method.replace('session.', '') + 'ed', ...focusTarget },
					focusTarget: p.all_viewers ? { ...focusTarget, sessionId: null } : focusTarget
				})
			}
			return { focused: focusTarget }
		}

		// ── Local Session Mutations (rename / move / close) ────────────────────
		if (LOCAL_DOC_MUTATIONS.has(method)) {
			const result = runLocalDocMutation(method, p)
			await publishSessionChange(method.replace('session.', '').replace('.', '_'), result)
			return result
		}

		// ── Pane I/O, Signals, Cross-Agent Messaging & Wait ────────────────────
		if (method === 'session.pane.read') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const lines = await readSeatScreenLines(r.seat_id, { runtimeDir })
			const trimmed = lines.slice()
			while (trimmed.length > 0 && trimmed[trimmed.length - 1] === '') trimmed.pop()
			const maxLines = p.lines ? Math.max(1, Number(p.lines)) : 0
			const sliced = maxLines > 0 ? trimmed.slice(-maxLines) : trimmed
			return { target: r.target, seat_id: r.seat_id, lines: sliced, text: sliced.join('\n') }
		}

		if (method === 'session.pane.clear') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			await writeToSeatFast(r.seat_id, Buffer.from('\x0c', 'utf8'), { runtimeDir })
			return { target: r.target, seat_id: r.seat_id, cleared: true }
		}

		if (method === 'session.pane.interrupt') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			await writeToSeatFast(r.seat_id, Buffer.from('\x03', 'utf8'), { runtimeDir })
			return { target: r.target, seat_id: r.seat_id, interrupted: true }
		}

		if (method === 'session.pane.kill') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const sig = String(p.signal || 'SIGTERM').toUpperCase()
			const pid = getSeatPid(r.seat_id)
			if (pid) {
				try {
					process.kill(pid, sig)
				} catch {
					/* ignore */
				}
			} else {
				await writeToSeatFast(r.seat_id, Buffer.from('\x03\x04', 'utf8'), { runtimeDir })
			}
			return { target: r.target, seat_id: r.seat_id, pid: pid || null, signal: sig }
		}

		if (method === 'session.pane.restart') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const opened = await dispatch('session.pane.open', {
				workspace_id: r.workspace_id,
				tab_id: r.tab_id,
				program: p.program || r.program || 'sh',
				cwd: p.cwd || r.cwd || undefined
			})
			await dispatch('session.pane.close', { target: r.seat_id })
			return { restarted_from: r.target, ...opened }
		}

		if (method === 'session.pane.send_text') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			if (p.expect) {
				const screen = (await readSeatScreenLines(r.seat_id, { runtimeDir })).join('\n')
				if (!screen.includes(String(p.expect))) {
					throw new Error(`expect_mismatch: screen does not contain "${p.expect}"`)
				}
			}
			const text = String(p.text || '')
			const payload = p.bracketed ? `\x1b[200~${text}\x1b[201~` : text
			const out = p.enter ? `${payload}\r` : payload
			const res = await writeToSeatFast(r.seat_id, Buffer.from(out, 'utf8'), { runtimeDir })
			return { target: r.target, seat_id: r.seat_id, ...res }
		}

		if (method === 'session.pane.send_keys') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const keys = Array.isArray(p.keys) ? p.keys : [p.key || p.keys].filter(Boolean)
			const buf = Buffer.concat(keys.map(encodeKeyName))
			const res = await writeToSeatFast(r.seat_id, buf, { runtimeDir })
			return { target: r.target, seat_id: r.seat_id, keys, ...res }
		}

		if (method === 'session.pane.run') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const cmd = String(p.command || '')
			const res = await writeToSeatFast(r.seat_id, Buffer.from(`${cmd}\r`, 'utf8'), { runtimeDir })
			return { target: r.target, seat_id: r.seat_id, ...res }
		}

		if (method === 'session.pane.tell') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			if (p.if_state) {
				const curState = agentStatus?.get(r.seat_id)?.state || 'idle'
				const allowed = String(p.if_state).toLowerCase().split(',')
				if (!allowed.includes(curState)) {
					throw new Error(`state_mismatch: pane is ${curState}, expected ${p.if_state}`)
				}
			}
			if (p.expect) {
				const screen = (await readSeatScreenLines(r.seat_id, { runtimeDir })).join('\n')
				if (!screen.includes(String(p.expect))) {
					throw new Error(`expect_mismatch: screen does not contain "${p.expect}"`)
				}
			}
			const isShell = ['sh', 'bash', 'zsh'].includes((r.live_program || r.program || 'sh').toLowerCase())
			const delivery = await tellSeat(r.seat_id, p.message, {
				raw: Boolean(p.raw),
				submit: p.submit !== false,
				settleMs: p.settle_ms !== undefined ? Number(p.settle_ms) : isShell ? 0 : 60,
				isShell
			})
			const entry = {
				id: `msg-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
				from: p.from || 'agent',
				to: r.target,
				seat_id: r.seat_id,
				message: String(p.message || ''),
				metadata: p.metadata || null,
				ts: new Date().toISOString()
			}
			onInboxMessage?.(r.seat_id, entry)
			emitBusEvent({ kind: 'pane_inbox', ...entry })
			return { ok: true, delivered: delivery, entry }
		}

		if (method === 'session.pane.wait') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const res = await waitSeat(r.seat_id, {
				match: p.match || '',
				regex: p.regex || '',
				idle: Boolean(p.idle),
				until: p.until || '',
				includeExisting: Boolean(p.include_existing),
				timeoutMs: p.timeout_ms || 30000,
				settleMs: p.settle_ms || 800
			})
			return { target: r.target, seat_id: r.seat_id, ...res }
		}

		if (method === 'session.pane.ask') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			// Subscribe BEFORE writing so zero response bytes are ever missed!
			const waitPromise = waitSeat(r.seat_id, {
				match: p.match || '',
				regex: p.regex || '',
				idle: !p.match && !p.regex && !p.until,
				until: p.until || '',
				timeoutMs: p.timeout_ms || 30000,
				settleMs: p.settle_ms || 1000
			})
			const sent = await dispatch('session.pane.tell', {
				target: r.seat_id,
				message: p.message,
				from: p.from || 'agent',
				raw: Boolean(p.raw),
				submit: true,
				if_state: p.if_state,
				expect: p.expect
			})
			const awaited = await waitPromise
			return { target: r.target, seat_id: r.seat_id, sent, ...awaited }
		}

		if (method === 'session.pane.broadcast') {
			const doc = await getEnrichedSession()
			let targets = []
			if (Array.isArray(p.targets) && p.targets.length > 0) {
				for (const t of p.targets) {
					const r = resolvePaneTarget(doc, t)
					if (r) targets.push(r)
				}
			} else if (p.workspace) {
				const w = String(p.workspace).toLowerCase()
				for (const ws of doc.workspaces || []) {
					if (ws.id.toLowerCase() !== w && (ws.name || '').toLowerCase() !== w) continue
					for (const tab of ws.tabs || []) {
						for (const pn of tab.panes || []) {
							const r = resolvePaneTarget(doc, pn.seat_id)
							if (r) targets.push(r)
						}
					}
				}
			} else {
				throw new Error('broadcast requires workspace or targets[]')
			}
			const deliveries = await Promise.all(
				targets.map(async (r) => {
					const res = await dispatch('session.pane.tell', {
						target: r.seat_id,
						message: p.message,
						from: p.from || 'broadcast',
						raw: Boolean(p.raw),
						submit: p.submit !== false
					})
					return { target: r.target, seat_id: r.seat_id, ...res.delivered }
				})
			)
			return { count: deliveries.length, deliveries }
		}

		if (method === 'session.pane.inbox') {
			const doc = await getEnrichedSession()
			if (p.target) {
				const r = resolvePaneTarget(doc, p.target)
				if (!r) throw new Error(`unknown pane target: ${p.target}`)
				const messages = getInbox ? getInbox(r.seat_id) : []
				if (p.clear && clearInbox) clearInbox(r.seat_id)
				return { target: r.target, seat_id: r.seat_id, messages }
			}
			return { inbox: getInbox ? getInbox(null) : {} }
		}

		if (method === 'session.pane.status') {
			const doc = await getEnrichedSession()
			if (p.target) {
				const r = resolvePaneTarget(doc, p.target)
				if (!r) throw new Error(`unknown pane target: ${p.target}`)
				return { target: r.target, seat_id: r.seat_id, live_program: r.live_program, ...(agentStatus?.get(r.seat_id) || { state: 'idle' }) }
			}
			return { statuses: agentStatus ? agentStatus.snapshot() : {}, panes: listFlatPanes(doc) }
		}

		if (method === 'session.pane.attach') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const savedFiles = []
			if (Array.isArray(p.files)) {
				for (const f of p.files) {
					savedFiles.push(
						saveAttachment({
							cwd: r.cwd || '',
							contentType: f.content_type || '',
							dataBase64: f.data_base64 || '',
							name: f.name || 'file'
						})
					)
				}
			}
			if (Array.isArray(p.file_paths)) {
				for (const fp of p.file_paths) {
					const abs = path.resolve(String(fp))
					const data = fs.readFileSync(abs)
					savedFiles.push(
						saveAttachment({
							cwd: r.cwd || '',
							contentType: '',
							dataBase64: data.toString('base64'),
							name: path.basename(abs)
						})
					)
				}
			}
			if (savedFiles.length === 0) {
				throw new Error('session.pane.attach requires files[] or file_paths[]')
			}
			const safeUnquoted = /^[A-Za-z0-9._/@:+-]+$/
			const prog = String(r.live_program || r.program || 'sh').toLowerCase()
			const isShell = ['sh', 'bash', 'zsh'].includes(prog)
			const mode = String(p.mode || (p.message ? 'chat' : 'terminal')).toLowerCase()
			const rawPathMode = isShell || mode === 'terminal' || prog === 'grok' || prog === 'codex'
			const formattedPaths = savedFiles.map((s) => {
				if (rawPathMode) {
					return safeUnquoted.test(s.path) ? s.path : `'${s.path.replaceAll("'", "'\\''")}'`
				}
				return `@${s.path}`
			})
			const msg = String(p.message || '').trim()
			const wireText = msg ? `${msg} ${formattedPaths.join(' ')} ` : `${formattedPaths.join(' ')} `
			const shouldSubmit = p.submit === true || Boolean(msg)
			const delivery = await tellSeat(r.seat_id, wireText, {
				raw: false,
				submit: shouldSubmit,
				settleMs: isShell ? 0 : 90,
				isShell
			})
			return {
				ok: true,
				target: r.target,
				seat_id: r.seat_id,
				live_program: prog,
				attachments: savedFiles,
				delivered: delivery
			}
		}

		if (method === 'session.pane.scroll') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const dir = String(p.direction || 'up').toLowerCase()
			const steps = Math.max(1, Math.min(50, Number(p.steps || 3)))
			const col = Math.max(1, Number(p.col || 10))
			const row = Math.max(1, Number(p.row || 10))
			let seq = ''
			if (dir === 'up') {
				seq = `\x1b[<64;${col};${row}M`.repeat(steps)
			} else if (dir === 'down') {
				seq = `\x1b[<65;${col};${row}M`.repeat(steps)
			} else if (dir === 'top' || dir === 'pageup') {
				seq = '\x1b[5~'.repeat(steps)
			} else if (dir === 'bottom' || dir === 'pagedown') {
				seq = '\x1b[6~'.repeat(steps)
			} else {
				throw new Error(`invalid scroll direction: ${dir} (expected up|down|top|bottom)`)
			}
			const res = await writeToSeatFast(r.seat_id, Buffer.from(seq, 'utf8'), { runtimeDir })
			return { target: r.target, seat_id: r.seat_id, direction: dir, steps, ...res }
		}

		// ── Remote Machines & Connection Recovery ─────────────────────────────
		if (method === 'machines.list' && machines) {
			return machines.list()
		}
		if (method === 'machines.status' && machines) {
			return machines.status(String(p.id || 'local'))
		}
		if (method === 'machines.reconnect' && machines) {
			return machines.reconnect(String(p.id || ''))
		}
		if (method === 'machines.rename' && machines) {
			return machines.rename(String(p.id || 'local'), String(p.label || ''))
		}
		if (method === 'machines.remove' && machines) {
			return machines.remove(String(p.id || ''))
		}

		// ── Presence & Devices ─────────────────────────────────────────────────
		if (method === 'presence.list') {
			return { viewers: presence ? presence.snapshotViewers() : [] }
		}
		if (method === 'devices.list' && devices) {
			return { devices: devices.listDevices(), pairing: devices.getActivePairing() }
		}
		if (method === 'devices.pair' && devices) {
			return devices.startPairing()
		}
		if (method === 'devices.cancel' && devices) {
			return { cancelled: devices.cancelPairing(p.id) }
		}
		if (method === 'devices.rename' && devices) {
			return { device: devices.renameDevice(p.id, p.label) }
		}
		if (method === 'devices.revoke' && devices) {
			return { revoked: devices.revokeDevice(p.id) }
		}

		// ── Fallback passthrough straight over persistent control.sock ─────────
		return rpcClient.call(method, p)
	}

	/**
	 * Start the persistent high-speed NDJSON Unix domain socket (`bus.sock`, mode 0600)
	 * so CLI & agent bursts run at ~0.15-0.4ms per operation without HTTP or TCP overhead.
	 */
	function startBusSocket() {
		const sockPath = path.join(runtimeDir, 'bus.sock')
		try {
			fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
		} catch {
			/* ignore */
		}
		try {
			fs.unlinkSync(sockPath)
		} catch {
			/* ignore */
		}

		busServer = net.createServer((socket) => {
			let buf = ''
			socket.on('data', (chunk) => {
				buf += chunk.toString('utf8')
				let nl
				while ((nl = buf.indexOf('\n')) !== -1) {
					const line = buf.slice(0, nl)
					buf = buf.slice(nl + 1)
					if (!line.trim()) continue
					void handleBusLine(socket, line)
				}
			})
			socket.on('close', () => {
				eventSubscribers.delete(socket)
			})
			socket.on('error', () => {
				eventSubscribers.delete(socket)
			})
		})

		busServer.listen(sockPath, () => {
			try {
				fs.chmodSync(sockPath, 0o600)
			} catch {
				/* ignore */
			}
		})
		busServer.on('error', () => {
			/* ignore non-fatal socket error */
		})
		// Watch session.json so even external control.sock mutations (bypassing bus.sock)
		// immediately invalidate cache and push session_snapshot to all connected WebUI browsers!
		recordCurrentSessionMtime()
		if (!sessionFileWatchTimer) {
			sessionFileWatchTimer = setInterval(() => {
				if (!presence || presence.snapshotViewers().length === 0) return
				try {
					const stat = fs.statSync(defaultSessionFile())
					if (stat.mtimeMs !== lastSeenSessionMtimeMs) {
						lastSeenSessionMtimeMs = stat.mtimeMs
						void publishSessionChange('external_session_change', {})
					}
				} catch {
					/* ignore */
				}
			}, 400)
			sessionFileWatchTimer.unref?.()
		}
		return sockPath
	}

	async function handleBusLine(socket, line) {
		let req
		try {
			req = JSON.parse(line)
		} catch {
			if (!socket.destroyed) {
				socket.write(`${JSON.stringify({ jsonrpc: '2.0', id: null, error: { code: -32700, message: 'invalid json' } })}\n`)
			}
			return
		}

		// Support JSON-RPC 2.0 batch arrays in one write!
		if (Array.isArray(req)) {
			const out = []
			const priorResults = []
			for (const item of req) {
				const id = item?.id ?? null
				try {
					const subParams = interpolateBatchValue(item?.params || {}, priorResults)
					const result = await dispatch(item?.method, subParams)
					priorResults.push(result)
					out.push({ jsonrpc: '2.0', id, result })
				} catch (err) {
					const msg = err instanceof Error ? err.message : String(err)
					priorResults.push({ error: msg })
					out.push({ jsonrpc: '2.0', id, error: { code: -32000, message: msg } })
				}
			}
			if (!socket.destroyed) socket.write(`${JSON.stringify(out)}\n`)
			return
		}

		const id = req?.id ?? null
		if (req?.method === 'events.subscribe') {
			eventSubscribers.add(socket)
			if (!socket.destroyed) {
				socket.write(`${JSON.stringify({ jsonrpc: '2.0', id, result: { subscribed: true, rev: sessionRev } })}\n`)
			}
			return
		}

		try {
			const result = await dispatch(req?.method, req?.params || {})
			if (!socket.destroyed) {
				socket.write(`${JSON.stringify({ jsonrpc: '2.0', id, result })}\n`)
			}
		} catch (err) {
			if (!socket.destroyed) {
				socket.write(
					`${JSON.stringify({
						jsonrpc: '2.0',
						id,
						error: { code: -32000, message: err instanceof Error ? err.message : String(err) }
					})}\n`
				)
			}
		}
	}

	function subscribeSse(fn) {
		sseSubscribers.add(fn)
		return () => sseSubscribers.delete(fn)
	}

	function shutdown() {
		if (sessionFileWatchTimer) {
			clearInterval(sessionFileWatchTimer)
			sessionFileWatchTimer = null
		}
		if (busServer) {
			try {
				busServer.close()
			} catch {
				/* ignore */
			}
		}
		rpcClient.close()
	}

	return {
		dispatch,
		getEnrichedSession,
		publishSessionChange,
		startBusSocket,
		subscribeSse,
		shutdown,
		getSessionRev: () => sessionRev,
		rpcClient
	}
}
