/**
 * Lattice High-Speed Control & Event Bus (`web/control-bus.mjs`)
 *
 * Unifies:
 *   1. A persistent pipelined Unix-socket RPC client directly to `lattice daemon`'s `control.sock`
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

import crypto from 'node:crypto'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import tls from 'node:tls'
import { readNetworkSettings } from './lattice-ports.mjs'
import {
	buildMtlsServerOptions,
	connectDaemonControl,
	resolveMtlsPolicy,
	socketReadyEvent,
	updateLocalEndpoints
} from './tls-config.mjs'
import {
	closeSeatHub,
	defaultRuntimeDir,
	ensureSafeUnixRuntimeDir,
	getActiveSeatHub,
	isInvalidPtyError,
	isUnixSocketPathTooLong,
	parseOsc7501FromRawChunk,
	probeSeatPtyAlive,
	readControlTokenCached,
	readSeatPassiveHistory,
	readSeatScreenLines,
	mergeVisibleOntoHistory,
	resolvePaneTarget,
	subscribeSeatOutput,
	writeToSeatFast
} from './pty-raw.mjs'
import {
	detectHarnessFromScreen,
	enrichSessionWithLiveHarnesses,
	exportSeatPids,
	findSeatIdForCallerPid,
	forgetSeatPid,
	getSeatPid,
	listDaemonChildPids,
	loadSeededSeatPids,
	recordSeatPid
} from './harness-detect.mjs'
import { evaluateHarnessStatus, extractOscSignalsFromRawChunk } from './agent-status.mjs'
import {
	buildAgentRoster,
	extractCleanReply,
	fuzzyScorePane,
	isCodingHarness,
	normalizeHarnessAlias,
	resolveSmartAgentTarget
} from './agent-comms.mjs'
import { MAX_ATTACHMENT_BYTES, saveAttachment } from './attachments.mjs'
import {
	LOCAL_MACHINE_ALIASES,
	MAX_MESH_HOPS,
	formatAddress,
	meshTimeoutFor,
	parseAddress,
	remoteSenderKey,
	stripCallerHints
} from './mesh.mjs'
import { createDagStore } from './dag-store.mjs'
import { createWatchStore } from './watch-store.mjs'
import { createSecretPromptStore } from './secret-prompt-store.mjs'
import {
	clampSplitRatio,
	closePaneInDoc,
	closeTabInDoc,
	closeWorkspaceInDoc,
	defaultSessionFile,
	loadLayoutState,
	loadSessionDoc,
	movePaneInDoc,
	moveTabInDoc,
	moveWorkspaceInDoc,
	normalizeRatios,
	renamePaneInDoc,
	renameTabInDoc,
	renameWorkspaceInDoc,
	saveLayoutState,
	saveSessionDoc
} from './session-store.mjs'
import {
	findDirectionalNeighbor,
	layoutFromSplitTree,
	normalizeSplitDirection,
	normalizeSplitTree,
	removeLeafFromTree,
	resizePaneInTree,
	setSplitRatioInTree,
	splitLeafInTree,
	swapLeavesInTree
} from './split-tree.mjs'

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
 * Adaptive daemon RPC passthrough timeout:
 *   - Long-poll queue/inbox calls (`queue.pull`, `msg.inbox`): max(8000, wait_ms + 5000)
 *   - Slow automation invocations (`adapter.invoke`, `loop.run_now`, `flow.apply`, `webhook.test`): max(30000, timeout_ms + 10000)
 *   - Overview queries (`*.overview`): max(10000, timeout_ms + 5000)
 *   - Default: max(8000, timeout_ms + 2000)
 */
export function daemonTimeoutFor(method, p = {}) {
	const m = String(method || '').trim().toLowerCase()
	const timeoutMs = Number(p?.timeout_ms) || 0
	const waitMs = Number(p?.wait_ms) || 0
	if (m === 'queue.pull' || m === 'msg.inbox') {
		return Math.max(8_000, waitMs + 5_000)
	}
	if (m === 'adapter.invoke' || m === 'loop.run_now' || m === 'flow.apply' || m === 'webhook.test') {
		return Math.max(30_000, timeoutMs + 10_000)
	}
	if (m.endsWith('.overview')) {
		return Math.max(10_000, timeoutMs + 5_000)
	}
	return Math.max(8_000, timeoutMs + 2_000)
}

/**
 * Persistent pipelined JSON-RPC 2.0 client over `lattice daemon`'s `control.sock`
 * (or TLS 1.3 mTLS `mtls.json.control_tls_port` when mTLS is active/required).
 * Keeps a single warm socket open, serializing calls cleanly without per-request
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

	readToken(forceReload = false) {
		return readControlTokenCached(this.runtimeDir, forceReload)
	}

	_reset(err, reloadToken = false) {
		if (reloadToken) {
			try {
				readControlTokenCached(this.runtimeDir, true)
			} catch {
				/* ignore */
			}
		}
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
			let sock
			try {
				sock = connectDaemonControl(this.runtimeDir)
			} catch (err) {
				this.connecting = null
				reject(err)
				return
			}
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

			sock.on(socketReadyEvent(sock), () => {
				sock.write(
					`${JSON.stringify({
						jsonrpc: '2.0',
						id: 1,
						method: 'auth.hello',
						params: { role: 'control-bus', client_name: 'control-bus', control_token: token }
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
							const rpcErr = new Error(msg.error.message || 'rpc error')
							if (msg.error.code !== undefined) rpcErr.code = msg.error.code
							if (msg.error.code === -32003) rpcErr.status = 403
							const pk = msg.error.data?.policy_key || msg.error.policy_key
							if (typeof pk === 'string' && pk) rpcErr.policy_key = pk
							if (pk === 'policy_read') rpcErr.read_disabled = true
							entry.reject(rpcErr)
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
			// Reload control.token & retry once in case lattice daemon restarted and rotated its token
			this._reset(null, true)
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
const FORBIDDEN_INTERP_KEYS = new Set(['__proto__', 'constructor', 'prototype'])

function interpolateBatchValue(value, priorResults) {
	if (typeof value === 'string') {
		// Exact full-string reference preserves non-string types
		const exact = /^\$(\d+)(?:\.([a-zA-Z0-9_.-]+))?$/.exec(value)
		if (exact) {
			const idx = Number(exact[1])
			let cur = priorResults[idx]
			if (exact[2]) {
				for (const key of exact[2].split('.')) {
					if (cur == null || FORBIDDEN_INTERP_KEYS.has(key) || !Object.prototype.hasOwnProperty.call(cur, key)) {
						cur = undefined
						break
					}
					cur = cur[key]
				}
			}
			return cur !== undefined ? cur : value
		}
		return value.replace(/\$(\d+)\.([a-zA-Z0-9_.-]+)/g, (m, iStr, pathStr) => {
			let cur = priorResults[Number(iStr)]
			for (const key of pathStr.split('.')) {
				if (cur == null || FORBIDDEN_INTERP_KEYS.has(key) || !Object.prototype.hasOwnProperty.call(cur, key)) {
					return m
				}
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
			if (FORBIDDEN_INTERP_KEYS.has(k)) continue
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
	forwardToMachine = null,
	/** Machine mesh (`m:w:t:p` routing); see web/mesh.mjs and server.mjs `meshBridge` */
	mesh = null,
	getBindingsInfo = null,
	onInboxMessage = null,
	getInbox = null,
	clearInbox = null,
	/** Optional pre-dispatch hook enforced on local bus.sock requests (e.g. files_upload policy gate) */
	beforeBusOp = null,
	/** Test seam: replaces the daemon `control.sock` client */
	rpcClient: injectedRpcClient = null
} = {}) {
	const rpcClient = injectedRpcClient || new PersistentControlRpc(runtimeDir)
	const POLICY_LOCAL_CLI_ONLY_MSG =
		'POLICY_LOCAL_CLI_ONLY: Mesh RBAC policies can only be changed locally via `lattice policy set|reset` on this host and cannot be mutated over the control bus.'

	function containsForbiddenPolicyMutation(method, params = null, depth = 0) {
		if (depth > 4) return false
		const m = typeof method === 'string' ? method.trim().toLowerCase() : ''
		if (m === 'policy.set' || m === 'policy.reset') return true
		if (m === 'session.batch' || m === 'batch') {
			const ops = Array.isArray(params?.ops)
				? params.ops
				: Array.isArray(params?.commands)
					? params.commands
					: []
			return ops.some((op) => containsForbiddenPolicyMutation(op?.method, op?.params, depth + 1))
		}
		return false
	}

	function callDaemon(rpcMethod, rpcParams = {}, timeoutMs = undefined, meshRemote = false) {
		const base = rpcParams && typeof rpcParams === 'object' ? rpcParams : {}
		const forwarded = meshRemote ? { ...base, _mesh_remote: true } : base
		return timeoutMs !== undefined
			? rpcClient.call(rpcMethod, forwarded, timeoutMs)
			: rpcClient.call(rpcMethod, forwarded)
	}
	let sessionRev = 0
	let cachedDoc = null
	let cachedDocAt = 0
	let bgRefreshInFlight = false
	let lastProcEnrichAt = 0
	const SESSION_CACHE_TTL_MS = 800
	const PROC_ENRICH_MIN_INTERVAL_MS = 600
	const initialLayoutState = loadLayoutState()
	loadSeededSeatPids(initialLayoutState.seat_pids)
	/** @type {Map<string, { name?: string }>} */
	const workspaceLayoutMeta = new Map(Object.entries(initialLayoutState.workspaces || {}))
	/** @type {Map<string, { name?: string, layout?: string, ratios?: number[], grid_ratios?: { col: number, col_bottom: number, row: number }, zoomedPane?: string | null }>} */
	const tabLayoutMeta = new Map(Object.entries(initialLayoutState.tabs || {}))
	/** @type {Map<string, { lens?: string, cols?: number, rows?: number, name?: string }>} */
	const paneLayoutMeta = new Map(Object.entries(initialLayoutState.panes || {}))
	const uiLayoutMeta = {
		sidebar_width: Number(initialLayoutState.ui?.sidebar_width) || 240
	}

	let layoutPersistTimer = null
	let layoutPersistDirty = false
	function flushLayoutStateSync() {
		if (layoutPersistTimer) {
			clearTimeout(layoutPersistTimer)
			layoutPersistTimer = null
		}
		if (!layoutPersistDirty) return
		layoutPersistDirty = false
		try {
			saveLayoutState({
				version: 1,
				ui: { ...uiLayoutMeta },
				workspaces: Object.fromEntries(workspaceLayoutMeta.entries()),
				tabs: Object.fromEntries(tabLayoutMeta.entries()),
				panes: Object.fromEntries(paneLayoutMeta.entries()),
				seat_pids: exportSeatPids()
			})
		} catch {
			/* ignore persistence errors in read-only test dirs */
		}
	}
	function persistLayoutState() {
		layoutPersistDirty = true
		if (layoutPersistTimer) return
		layoutPersistTimer = setTimeout(() => {
			layoutPersistTimer = null
			flushLayoutStateSync()
		}, 25)
		layoutPersistTimer.unref?.()
	}

	// Serialize PTY spawn + PID binding so concurrent `agent open` / `tab open` calls
	// never race on `listDaemonChildPids()` and assign the same PID to two seats.
	let spawnLockTail = Promise.resolve()
	function withSpawnLock(fn) {
		const next = spawnLockTail.then(fn, fn)
		spawnLockTail = next.catch(() => {})
		return next
	}

	let watchStore = null
	// In-memory pkexec-style secret prompt broker (local bus.sock only, zero disk persistence, zero PTY echo)
	const secretPromptStore = createSecretPromptStore({
		getViewerCount: () => (presence ? presence.snapshotViewers().length : 0),
		onChange: (prompts) => {
			presence?.broadcastSecretPrompts?.(prompts)
		},
		resolvePaneContext: ({ seatId, paneId }) => {
			const doc = cachedDoc
			if (!doc || !Array.isArray(doc.workspaces)) return null
			for (const ws of doc.workspaces) {
				for (const tab of ws.tabs || []) {
					for (const pn of tab.panes || []) {
						const matchSeat = seatId && (pn.seat_id === seatId || pn.id === seatId)
						const matchPane = paneId && (pn.id === paneId || pn.seat_id === paneId)
						if (matchSeat || matchPane) {
							return {
								seat_id: pn.seat_id || seatId || '',
								pane_id: pn.id || paneId || '',
								workspace_id: ws.id || '',
								workspace_name: ws.name || ws.id || '',
								tab_id: tab.id || '',
								tab_title: tab.title || tab.id || '',
								pane_title: pn.name || pn.title || pn.id || '',
								harness: pn.live_program || pn.program || ''
							}
						}
					}
				}
			}
			return null
		}
	})

	// Per-agent 0ms Live Task DAG store (~2µs/mutation, standardized ~/.local/share/lattice/dags/<seat_id>.dag.json!)
	const dagStore = createDagStore({
		shouldEmitSnapshot: () => Boolean(presence && presence.snapshotViewers().length > 0),
		onChange: (ev) => {
			if (ev.dag !== null || ev.event === 'pane_dag_removed') {
				presence?.broadcastDagUpdate?.(ev)
			}
			const sum = ev.summary || ev.dag
			if (watchStore && ev.seat_id && sum) {
				watchStore.noteDagUpdate(ev.seat_id, sum)
			}
			if (eventSubscribers.size > 0 || sseSubscribers.size > 0) {
				emitBusEvent({
					kind: ev.event,
					rev: ev.rev,
					seat_id: ev.seat_id || null,
					target: sum?.target || null,
					state: sum?.state || null,
					done: sum?.done_count ?? null,
					total: sum?.total ?? null
				})
			}
		}
	})

	// Native Shepard-grade + event-driven Timed Watch / Goal Loop Engine (`lattice.watch/v1`)
	watchStore = createWatchStore({
		resolvePane: async (seatId) => {
			const doc = await getEnrichedSession({ fresh: false })
			const flat = listFlatPanes(doc)
			const pn = flat.find((x) => x.seat_id === seatId)
			if (!pn) return null
			const live = pn.live_program || pn.program || 'sh'
			return { ...pn, is_agent: isCodingHarness(live) }
		},
		getLiveSeatIds: async () => {
			const doc = await getEnrichedSession({ fresh: true, skipProc: true }).catch(() => null)
			if (!doc || !Array.isArray(doc.workspaces) || doc.workspaces.length === 0) return []
			return listFlatPanes(doc).map((pn) => pn.seat_id)
		},
		deliverPrompt: async (seatId, text, { pane }) => {
			const live = String(pane?.live_program || pane?.program || 'sh').toLowerCase()
			const isShell = ['sh', 'bash', 'zsh', 'fish', 'dash'].includes(live)
			await tellSeat(seatId, text, {
				raw: false,
				submit: true,
				settleMs: isShell ? 0 : 120,
				isShell
			})
		},
		readScreen: async (seatId, lines = 60) => {
			const out = await readSeatScreenLines(seatId, { runtimeDir, lines }).catch(() => null)
			return out?.lines || []
		},
		getDagForSeat: (seatId) => {
			try {
				return dagStore.peekPaneDag(seatId, { format: 'full' })?.dag || null
			} catch {
				return null
			}
		},
		onNotify: (n) => {
			presence?.broadcastNotification?.({
				id: `watch-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
				seatId: n.seat_id || null,
				target: n.target || null,
				kind: n.kind || 'info',
				headline: n.headline || 'Watch update',
				title: n.title || '',
				message: n.message || '',
				ts: Date.now()
			})
		},
		onChange: (ev) => {
			presence?.broadcastWatchesUpdate?.(ev)
			if (eventSubscribers.size > 0 || sseSubscribers.size > 0) {
				emitBusEvent({
					kind: ev.kind,
					rev: ev.rev,
					watch_id: ev.id || ev.watch_id || null
				})
			}
		}
	})

	if (agentStatus && typeof agentStatus.subscribe === 'function') {
		agentStatus.subscribe((seatId, st) => {
			watchStore?.noteAgentStatusChange?.(seatId, st?.state)
		})
	}

	/**
	 * Lightweight projection of SessionDoc for WebUI HTTP/WS pushes: strips redundant `pane.screen`
	 * arrays (~8x smaller payload; live screens stream over binary `/ws/raw`).
	 */
	function stripScreensForUi(doc) {
		if (!doc || !Array.isArray(doc.workspaces)) return doc
		return {
			...doc,
			workspaces: doc.workspaces.map((ws) => ({
				...ws,
				tabs: (ws.tabs || []).map((tab) => ({
					...tab,
					panes: (tab.panes || []).map(({ screen: _screen, ...rest }) => rest)
				}))
			}))
		}
	}
	/** @type {Set<net.Socket>} */
	const eventSubscribers = new Set()
	/** @type {Set<Function>} */
	const sseSubscribers = new Set()
	/** @type {Map<string, { seat_id: string, target: string, harness: string, ts: number }>} */
	const lastSenderBySeat = new Map()
	/** @type {Map<string, Set<{ callerSeatId: string | null, resolve: Function }>>} */
	const pendingReplyWaiters = new Map()
	let busServer = null
	let busTcpServer = null
	let busSockActivePath = ''
	let busSockDisabled = false
	let busTcpActiveAddr = null
	let sessionFileWatcher = null
	let sessionFileWatchTimer = null
	let sessionWatchDebounce = null
	let lastSeenSessionMtimeMs = 0
	let lastStructuralFingerprint = ''

	/**
	 * Lightweight structural fingerprint of a SessionDoc (workspace/tab/pane IDs,
	 * titles, programs, cwds, and active indices — EXCLUDING `pane.screen` bytes)
	 * so periodic daemon screen captures never trigger external session broadcast storms.
	 */
	function sessionStructuralFingerprint(doc) {
		if (!doc || !Array.isArray(doc.workspaces)) return ''
		return JSON.stringify(
			doc.workspaces.map((ws) => ({
				id: ws.id || '',
				name: ws.name || '',
				cwd: ws.cwd || '',
				active_tab: ws.active_tab ?? 0,
				tabs: (ws.tabs || []).map((tab) => ({
					id: tab.id || '',
					name: tab.name || '',
					focused: tab.focused ?? 0,
					panes: (tab.panes || []).map((pn) => ({
						id: pn.id || '',
						seat_id: pn.seat_id || '',
						name: pn.name || '',
						cwd: pn.cwd || '',
						program: pn.program || ''
					}))
				}))
			}))
		)
	}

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

	function copyPrevLiveHints(prevDoc, nextDoc) {
		if (!prevDoc?.workspaces || !nextDoc?.workspaces) return
		const prevBySeat = new Map()
		for (const ws of prevDoc.workspaces) {
			for (const tab of ws.tabs || []) {
				for (const pn of tab.panes || []) {
					if (pn.seat_id) prevBySeat.set(pn.seat_id, pn)
				}
			}
		}
		for (const ws of nextDoc.workspaces) {
			for (const tab of ws.tabs || []) {
				for (const pn of tab.panes || []) {
					const old = prevBySeat.get(pn.seat_id)
					if (!old) continue
					if (!pn.live_program && old.live_program) pn.live_program = old.live_program
					if (pn.shell_busy === undefined && old.shell_busy !== undefined) pn.shell_busy = old.shell_busy
					if (!pn.screen && old.screen) pn.screen = old.screen
				}
			}
		}
	}

	function attachLayoutAndStatus(doc, { runProcScan = true, screenHints = null } = {}) {
		if (!doc || !Array.isArray(doc.workspaces)) return doc
		const now = Date.now()
		if (!cachedDoc || (runProcScan && now - lastProcEnrichAt >= PROC_ENRICH_MIN_INTERVAL_MS)) {
			enrichSessionWithLiveHarnesses(doc, { screenHints })
			lastProcEnrichAt = now
		} else {
			copyPrevLiveHints(cachedDoc, doc)
		}
		doc.ui = { ...uiLayoutMeta }
		for (const ws of doc.workspaces) {
			const wsMeta = workspaceLayoutMeta.get(ws.id)
			if (wsMeta?.name) ws.name = wsMeta.name
			for (const tab of ws.tabs || []) {
				const meta = tabLayoutMeta.get(`${ws.id}:${tab.id}`)
				const seatIds = (tab.panes || []).map((pn) => pn.seat_id).filter(Boolean)
				if (meta) {
					if (meta.name) tab.name = meta.name
					if (meta.layout) tab.layout = meta.layout
					if (Array.isArray(meta.ratios) && meta.ratios.length > 0) tab.ratios = meta.ratios
					if (meta.grid_ratios) tab.grid_ratios = { ...meta.grid_ratios }
					if (meta.zoomedPane !== undefined) tab.zoomed_pane = meta.zoomedPane
				}
				const fallbackAxis = (meta?.layout || tab.layout) === 'split-v' ? 'v' : 'h'
				const splitTree = normalizeSplitTree(meta?.split_tree, seatIds, {
					fallbackAxis,
					legacyRatios: meta?.ratios || tab.ratios,
					legacyGridRatios: meta?.grid_ratios || tab.grid_ratios
				})
				if (splitTree) {
					tab.split_tree = splitTree
					if (seatIds.length <= 1) tab.layout = 'single'
					else if (!tab.layout || tab.layout === 'single') {
						tab.layout = splitTree.axis === 'v' ? 'split-v' : 'split-h'
					}
				} else {
					tab.split_tree = null
				}
				if (tab.zoomed_pane && !seatIds.includes(tab.zoomed_pane)) {
					tab.zoomed_pane = null
				}
				for (const pane of tab.panes || []) {
					if (!pane.seat_id) continue
					const pmeta = paneLayoutMeta.get(pane.seat_id)
					if (pmeta) {
						if (pmeta.lens) pane.lens = pmeta.lens
						if (pmeta.cols) pane.cols = pmeta.cols
						if (pmeta.rows) pane.rows = pmeta.rows
						if (pmeta.name) pane.name = pmeta.name
						if (pmeta.cwd) pane.cwd = pmeta.cwd
					} else if (pane.name) {
						// Seed layout-state meta if session.json already has a persisted pane name
						paneLayoutMeta.set(pane.seat_id, { name: String(pane.name).trim() })
					}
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

	function scheduleBackgroundRefresh() {
		if (bgRefreshInFlight) return
		bgRefreshInFlight = true
		void rpcClient
			.call('session.get', {})
			.then((doc) => {
				cachedDoc = attachLayoutAndStatus(doc, { runProcScan: true })
				cachedDocAt = Date.now()
			})
			.catch(() => {})
			.finally(() => {
				bgRefreshInFlight = false
			})
	}

	async function getEnrichedSession({ fresh = false, skipProc = false, trackFingerprint = true } = {}) {
		const now = Date.now()
		if (!fresh && cachedDoc) {
			if (now - cachedDocAt >= SESSION_CACHE_TTL_MS) {
				scheduleBackgroundRefresh()
			}
			return cachedDoc
		}
		const doc = await rpcClient.call('session.get', {})
		// For panes whose daemon-recorded program is `sh` and have no cached screen lines in `session.get`,
		// cheaply read their live screen (0.04ms via seatScreenPool) so legacy/remote seats immediately
		// reflect live coding harnesses launched inside shells!
		let screenHints = null
		if (!skipProc && Array.isArray(doc?.workspaces)) {
			const missingScreenPanes = []
			for (const ws of doc.workspaces) {
				for (const tab of ws.tabs || []) {
					for (const pn of tab.panes || []) {
						if (!pn.seat_id) continue
						const hasDaemonScreen = Array.isArray(pn.screen) && pn.screen.length > 0
						if (!hasDaemonScreen && (!pn.program || pn.program === 'sh')) {
							missingScreenPanes.push(pn)
						}
					}
				}
			}
			if (missingScreenPanes.length > 0) {
				await Promise.all(
					missingScreenPanes.map(async (pn) => {
						const lines = await readSeatScreenLines(pn.seat_id, { runtimeDir }).catch(() => [])
						if (lines.length > 0) {
							pn.screen = lines
							const hint = detectHarnessFromScreen(lines)
							if (hint) {
								if (!screenHints) screenHints = new Map()
								screenHints.set(pn.seat_id, hint)
							}
						}
					})
				)
			}
		}
		cachedDoc = attachLayoutAndStatus(doc, { runProcScan: !skipProc, screenHints })
		cachedDocAt = Date.now()
		if (trackFingerprint) {
			lastStructuralFingerprint = sessionStructuralFingerprint(cachedDoc)
		}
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

	async function publishSessionChange(kind, details = {}, { focusTarget = null, prebuiltDoc = null } = {}) {
		sessionRev += 1
		let doc = prebuiltDoc
		if (doc) {
			cachedDoc = attachLayoutAndStatus(doc, { runProcScan: false })
			cachedDocAt = Date.now()
			doc = cachedDoc
		} else {
			invalidateSessionCache()
		}
		const event = { kind, rev: sessionRev, ...details }
		let uiDoc = null
		try {
			if (!doc) doc = await getEnrichedSession({ fresh: true, skipProc: true })
			lastStructuralFingerprint = sessionStructuralFingerprint(doc)
			uiDoc = stripScreensForUi(doc)
		} catch {
			/* ignore transient daemon error */
		}
		emitBusEvent(uiDoc ? { ...event, doc: uiDoc } : event)
		if (uiDoc && presence && typeof presence.broadcastSessionSnapshot === 'function') {
			try {
				presence.broadcastSessionSnapshot(uiDoc, { rev: sessionRev, event, focusTarget })
			} catch {
				/* ignore transient broadcast error */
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
					const customName = String(pane.name || '').trim()
					const liveProg = pane.live_program || pane.program || 'sh'
					items.push({
						target: `${ws.id}:${tab.id}:${pane.id}`,
						position: `${wi + 1}:${ti + 1}:${pi + 1}`,
						workspace_id: ws.id,
						workspace_name: ws.name || ws.id,
						tab_id: tab.id,
						tab_name: tab.name || tab.id,
						pane_id: pane.id,
						seat_id: pane.seat_id,
						name: customName,
						display_name: customName || liveProg,
						harness: String(liveProg).toLowerCase(),
						program: pane.program || 'sh',
						live_program: liveProg,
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

	function assertNoOtherViewersForClose(doc, method, params = {}) {
		if (params.force === true || params.force === 'true' || params.force === 1) return
		if (!presence || typeof presence.getOtherViewersFor !== 'function') return
		const excludeSessionId = params.session_id ? String(params.session_id) : null
		let others = []
		if (method === 'session.workspace.close') {
			const ws = resolveWorkspaceInDoc(doc, params.workspace_id || params.workspace || params.target, false)
			if (!ws) return
			others = presence.getOtherViewersFor({ workspaceId: ws.id, excludeSessionId })
		} else if (method === 'session.tab.close') {
			const resolved = resolveTabInDoc(doc, params.workspace_id || params.workspace, params.tab_id || params.tab)
			if (!resolved) return
			others = presence.getOtherViewersFor({
				workspaceId: resolved.ws.id,
				tabId: resolved.tab.id,
				excludeSessionId
			})
		} else if (method === 'session.pane.close') {
			const resolved = resolvePaneTarget(doc, params.target || params.seat_id)
			if (!resolved) return
			others = presence.getOtherViewersFor({
				workspaceId: resolved.workspace_id,
				tabId: resolved.tab_id,
				seatId: resolved.seat_id,
				excludeSessionId
			})
		}
		if (others.length > 0) {
			const names = others.map((v) => v.name).join(', ')
			const err = new Error(
				`Cannot close — currently viewed by ${names}. Wait for them to leave or use Force close.`
			)
			err.code = 'VIEWER_CONFLICT'
			err.status = 409
			err.viewers = others
			throw err
		}
	}

	function inspectLastWorkspaceClose(doc, method, params = {}) {
		const workspaces = doc?.workspaces || []
		if (workspaces.length === 0 || workspaces.length > 1) return { wouldEmpty: false, lastCwd: '' }
		const onlyWs = workspaces[0]
		if (method === 'session.workspace.close') {
			const ws = resolveWorkspaceInDoc(doc, params.workspace_id || params.workspace || params.target, false)
			if (ws && ws.id === onlyWs.id) return { wouldEmpty: true, lastCwd: onlyWs.cwd || '' }
			return { wouldEmpty: false, lastCwd: '' }
		}
		if (method === 'session.tab.close') {
			const resolved = resolveTabInDoc(doc, params.workspace_id || params.workspace, params.tab_id || params.tab)
			if (resolved && resolved.ws.id === onlyWs.id && (onlyWs.tabs || []).length <= 1) {
				return { wouldEmpty: true, lastCwd: onlyWs.cwd || '' }
			}
			return { wouldEmpty: false, lastCwd: '' }
		}
		if (method === 'session.pane.close') {
			const resolved = resolvePaneTarget(doc, params.target || params.seat_id)
			if (resolved && resolved.workspace_id === onlyWs.id && (onlyWs.tabs || []).length <= 1) {
				const tab = (onlyWs.tabs || []).find((t) => t.id === resolved.tab_id)
				if (tab && (tab.panes || []).length <= 1) {
					return { wouldEmpty: true, lastCwd: tab.panes?.[0]?.cwd || onlyWs.cwd || '' }
				}
			}
			return { wouldEmpty: false, lastCwd: '' }
		}
		return { wouldEmpty: false, lastCwd: '' }
	}

	function runLocalDocMutation(method, params = {}, { allowLast = false } = {}) {
		const doc = loadSessionDoc()
		if (
			method === 'session.workspace.close' ||
			method === 'session.tab.close' ||
			method === 'session.pane.close'
		) {
			assertNoOtherViewersForClose(doc, method, params)
		}
		const wsIdFor = (q) => resolveWorkspaceInDoc(doc, q, false)?.id || q
		const targetWsIdFor = (q) => (q ? resolveWorkspaceInDoc(doc, q, false)?.id || q : undefined)
		let result
		switch (method) {
			case 'session.workspace.rename': {
				const targetWsId = wsIdFor(params.workspace_id || params.workspace)
				result = renameWorkspaceInDoc(doc, targetWsId, params.name)
				if (result?.workspace_id && result?.name) {
					workspaceLayoutMeta.set(result.workspace_id, {
						...(workspaceLayoutMeta.get(result.workspace_id) || {}),
						name: result.name
					})
					persistLayoutState()
				}
				break
			}
			case 'session.workspace.close': {
				const targetWsId = wsIdFor(params.workspace_id || params.workspace || params.target)
				result = closeWorkspaceInDoc(doc, targetWsId, { allowLast })
				if (result?.workspace_id) {
					workspaceLayoutMeta.delete(result.workspace_id)
					const prefix = `${result.workspace_id}:`
					for (const key of Array.from(tabLayoutMeta.keys())) {
						if (key.startsWith(prefix)) tabLayoutMeta.delete(key)
					}
					persistLayoutState()
				}
				break
			}
			case 'session.workspace.move':
				result = moveWorkspaceInDoc(
					doc,
					wsIdFor(params.workspace_id || params.workspace),
					params.direction ?? params.index
				)
				break
			case 'session.tab.rename': {
				const resolved = resolveTabInDoc(doc, params.workspace_id || params.workspace, params.tab_id || params.tab)
				const resolvedWsId = resolved?.ws.id || wsIdFor(params.workspace_id)
				const resolvedTabId = resolved?.tab.id || params.tab_id
				result = renameTabInDoc(doc, resolvedWsId, resolvedTabId, params.name)
				if (result?.workspace_id && result?.tab_id && result?.name) {
					const key = `${result.workspace_id}:${result.tab_id}`
					tabLayoutMeta.set(key, { ...(tabLayoutMeta.get(key) || {}), name: result.name })
					persistLayoutState()
				}
				break
			}
			case 'session.tab.close': {
				const resolved = resolveTabInDoc(doc, params.workspace_id || params.workspace, params.tab_id || params.tab)
				const resolvedWsId = resolved?.ws.id || wsIdFor(params.workspace_id)
				const resolvedTabId = resolved?.tab.id || params.tab_id
				result = closeTabInDoc(doc, resolvedWsId, resolvedTabId, { allowLast })
				if (result?.workspace_id && result?.tab_id) {
					tabLayoutMeta.delete(`${result.workspace_id}:${result.tab_id}`)
					if (result.closed_workspace) {
						workspaceLayoutMeta.delete(result.workspace_id)
					}
					persistLayoutState()
				}
				break
			}
			case 'session.tab.move': {
				const resolved = resolveTabInDoc(doc, params.workspace_id || params.workspace, params.tab_id || params.tab)
				const srcWsId = resolved?.ws.id || wsIdFor(params.workspace_id)
				const srcTabId = resolved?.tab.id || params.tab_id
				result = moveTabInDoc(
					doc,
					srcWsId,
					srcTabId,
					{
						targetWorkspaceId: targetWsIdFor(params.target_workspace_id),
						direction: params.direction,
						index: params.index
					}
				)
				if (result?.workspace_id && result.workspace_id !== srcWsId) {
					const oldKey = `${srcWsId}:${srcTabId}`
					const newKey = `${result.workspace_id}:${srcTabId}`
					const meta = tabLayoutMeta.get(oldKey)
					if (meta) {
						tabLayoutMeta.set(newKey, meta)
						tabLayoutMeta.delete(oldKey)
						persistLayoutState()
					}
				}
				break
			}
			case 'session.pane.rename': {
				const clear = Boolean(params.clear) || String(params.name ?? '').trim() === ''
				result = renamePaneInDoc(doc, params.target || params.seat_id, params.name ?? '', { clear })
				if (result?.seat_id) {
					const prevMeta = { ...(paneLayoutMeta.get(result.seat_id) || {}) }
					if (clear || !result.name) delete prevMeta.name
					else prevMeta.name = result.name
					if (Object.keys(prevMeta).length > 0) paneLayoutMeta.set(result.seat_id, prevMeta)
					else paneLayoutMeta.delete(result.seat_id)
					persistLayoutState()
					dagStore.ensurePaneDag(result.seat_id, { agent: clear ? '' : result.name || '' })
				}
				break
			}
			case 'session.pane.close': {
				const preResolved = resolvePaneTarget(doc, params.target || params.seat_id)
				let preferredNextSeatId = null
				let prunedTree = null
				let tabKey = null
				if (preResolved) {
					tabKey = `${preResolved.workspace_id}:${preResolved.tab_id}`
					const wsObj = doc.workspaces?.find((w) => w.id === preResolved.workspace_id)
					const tabObj = wsObj?.tabs?.find((t) => t.id === preResolved.tab_id)
					if (tabObj && (tabObj.panes || []).length > 1) {
						const prevMeta = tabLayoutMeta.get(tabKey) || {}
						const seatIds = (tabObj.panes || []).map((pn) => pn.seat_id).filter(Boolean)
						const curTree = normalizeSplitTree(prevMeta.split_tree, seatIds, {
							fallbackAxis: prevMeta.layout === 'split-v' ? 'v' : 'h',
							legacyRatios: prevMeta.ratios,
							legacyGridRatios: prevMeta.grid_ratios
						})
						const removed = removeLeafFromTree(curTree, preResolved.seat_id)
						prunedTree = removed.tree
						preferredNextSeatId = removed.neighborSeatId
					}
				}
				result = closePaneInDoc(doc, params.target || params.seat_id, {
					allowLast,
					preferredNextSeatId
				})
				if (tabKey) {
					if (result?.closed_workspace) {
						tabLayoutMeta.delete(tabKey)
						workspaceLayoutMeta.delete(preResolved.workspace_id)
					} else if (result?.tab_id && !result?.target) {
						// Last pane of tab closed the tab itself
						tabLayoutMeta.delete(tabKey)
					} else if (prunedTree) {
						const prevMeta = tabLayoutMeta.get(tabKey) || {}
						const nextZoomed =
							prevMeta.zoomedPane === preResolved.seat_id || prunedTree.type === 'leaf'
								? null
								: prevMeta.zoomedPane ?? null
						tabLayoutMeta.set(tabKey, {
							...prevMeta,
							layout: prunedTree.type === 'leaf' ? 'single' : prunedTree.axis === 'v' ? 'split-v' : 'split-h',
							split_tree: prunedTree,
							zoomedPane: nextZoomed
						})
					}
					persistLayoutState()
				}
				break
			}
			case 'session.pane.move': {
				const preResolved = resolvePaneTarget(doc, params.target || params.seat_id)
				const dstWsId = targetWsIdFor(params.target_workspace_id)
				const preWs = preResolved ? doc.workspaces?.find((w) => w.id === preResolved.workspace_id) : null
				const preTab = preWs?.tabs?.find((t) => t.id === preResolved?.tab_id)
				const preOrder = (preTab?.panes || []).map((pn) => pn.seat_id)
				result = movePaneInDoc(doc, params.target || params.seat_id, {
					targetWorkspaceId: dstWsId,
					direction: params.direction,
					index: params.index !== undefined ? Number(params.index) : undefined
				})
				if (preResolved && preTab) {
					const key = `${preResolved.workspace_id}:${preResolved.tab_id}`
					const prevMeta = tabLayoutMeta.get(key) || {}
					if (dstWsId && dstWsId !== preResolved.workspace_id) {
						if (preOrder.length > 1) {
							const curTree = normalizeSplitTree(prevMeta.split_tree, preOrder, {
								fallbackAxis: prevMeta.layout === 'split-v' ? 'v' : 'h',
								legacyRatios: prevMeta.ratios,
								legacyGridRatios: prevMeta.grid_ratios
							})
							const { tree: pruned } = removeLeafFromTree(curTree, preResolved.seat_id)
							tabLayoutMeta.set(key, {
								...prevMeta,
								layout: !pruned || pruned.type === 'leaf' ? 'single' : pruned.axis === 'v' ? 'split-v' : 'split-h',
								split_tree: pruned
							})
							persistLayoutState()
						}
					} else if (preOrder.length > 1) {
						const afterOrder = (preTab.panes || []).map((pn) => pn.seat_id)
						const oldIdx = preOrder.indexOf(preResolved.seat_id)
						const newIdx = afterOrder.indexOf(preResolved.seat_id)
						if (oldIdx !== -1 && newIdx !== -1 && oldIdx !== newIdx) {
							const curTree = normalizeSplitTree(prevMeta.split_tree, preOrder, {
								fallbackAxis: prevMeta.layout === 'split-v' ? 'v' : 'h',
								legacyRatios: prevMeta.ratios,
								legacyGridRatios: prevMeta.grid_ratios
							})
							const swapped = swapLeavesInTree(curTree, preOrder[oldIdx], preOrder[newIdx])
							tabLayoutMeta.set(key, { ...prevMeta, split_tree: swapped })
							persistLayoutState()
						}
					}
				}
				break
			}
			default:
				throw new Error(`unsupported local mutation ${method}`)
		}
		saveSessionDoc(doc)
		recordCurrentSessionMtime()
		if (Array.isArray(result?.closed_seats)) {
			// Immediately stop any active/paused watches targeting closed panes (0ms!)
			watchStore?.noteSeatsClosed?.(result.closed_seats, 'target pane closed')
			for (const sid of result.closed_seats) {
				closeSeatHub(sid)
				dagStore.deletePaneDag(sid)
				paneLayoutMeta.delete(sid)
				const pid = forgetSeatPid(sid)
				if (pid) {
					try {
						process.kill(pid, 'SIGHUP')
					} catch {
						/* ignore */
					}
				}
			}
			persistLayoutState()
		}
		return { result, doc }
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

	function resolveCallerSeat(doc, params = {}) {
		const explicit = String(params._caller_seat_id || params.caller_seat_id || '').trim()
		if (explicit) {
			const exact = resolvePaneTarget(doc, explicit)
			if (exact) return exact
		}
		const callerPid = Number(params._caller_pid || params.caller_pid)
		if (Number.isInteger(callerPid) && callerPid > 1) {
			const sid = findSeatIdForCallerPid(callerPid, doc)
			if (sid) {
				const exact = resolvePaneTarget(doc, sid)
				if (exact) return exact
			}
		}
		// Fallback for detached shell daemons (e.g., OpenCode 2.6 `opencode-pty`):
		// match active coding-agent panes running in the exact same non-root working directory,
		// preferring the pane currently in `working` state (the one executing this CLI command!).
		const callerCwd = String(params._caller_cwd || params.caller_cwd || '').trim()
		if (callerCwd && callerCwd !== '/' && callerCwd !== os.homedir()) {
			const flat = listFlatPanes(doc)
			const matches = flat.filter((pn) => {
				const pCwd = String(pn.cwd || '').trim()
				if (!pCwd || pCwd === '/') return false
				return callerCwd === pCwd || callerCwd.startsWith(`${pCwd}/`)
			})
			const agentMatches = matches.filter((pn) => isCodingHarness(pn.live_program || pn.program))
			const pool = agentMatches.length > 0 ? agentMatches : matches
			if (pool.length === 1) {
				return resolvePaneTarget(doc, pool[0].seat_id)
			}
			if (pool.length > 1) {
				const working = pool.filter((pn) => (agentStatus?.get(pn.seat_id)?.state || pn.state) === 'working')
				if (working.length === 1) {
					return resolvePaneTarget(doc, working[0].seat_id)
				}
			}
		}
		return null
	}

	function isPidLiveOnOs(pid) {
		const n = Number(pid)
		if (!Number.isInteger(n) || n <= 1) return false
		try {
			process.kill(n, 0)
			return true
		} catch (err) {
			return err?.code === 'EPERM'
		}
	}

	const inflightRespawns = new Map()
	const recentRespawns = new Map()

	async function respawnPaneInPlace(r, pane = null, opts = {}) {
		const seatId = r.seat_id
		const isAuto = Boolean(opts?.auto)
		if (isAuto) {
			const existing = inflightRespawns.get(seatId)
			if (existing) return await existing
			const recent = recentRespawns.get(seatId)
			if (recent && Date.now() - recent.ts < 2500) {
				return { ...recent.result, coalesced: true }
			}
		}

		const run = (async () => {
			closeSeatHub(seatId)
			forgetSeatPid(seatId)
			const spawned = await callDaemon(
				'session.pane.respawn',
				{ target: seatId },
				undefined,
				Boolean(opts?.meshRemote)
			)
			if (spawned?.pid) recordSeatPid(seatId, spawned.pid)
			agentStatus?.seats?.delete(seatId)
			await publishSessionChange('pane.respawn', { seat_id: seatId, target: r.target })
			const result = {
				ok: true,
				seat_id: seatId,
				target: r.target,
				program: spawned?.program || pane?.base_program || pane?.program || r.program || 'sh',
				cwd: spawned?.cwd || pane?.cwd || r.cwd || os.homedir(),
				pid: spawned?.pid ?? null
			}
			recentRespawns.set(seatId, { ts: Date.now(), result })
			return result
		})()

		inflightRespawns.set(seatId, run)
		try {
			return await run
		} finally {
			if (inflightRespawns.get(seatId) === run) {
				inflightRespawns.delete(seatId)
			}
		}
	}

	async function writeToSeatWithRecovery(r, payloadBuf, doc = null) {
		try {
			return await writeToSeatFast(r.seat_id, payloadBuf, { runtimeDir })
		} catch (err) {
			if (!isInvalidPtyError(err)) throw err
			closeSeatHub(r.seat_id)
			forgetSeatPid(r.seat_id)
			agentStatus?.seats?.delete(r.seat_id)
			const flat = doc ? listFlatPanes(doc) : []
			const paneInfo = flat.find((pn) => pn.seat_id === r.seat_id) || null
			const prog = String(paneInfo?.live_program || paneInfo?.program || r.program || '').toLowerCase()
			if (isCodingHarness(prog)) {
				// Clean up dead/invalid coding-agent ghost pane so it doesn't linger with a broken PTY
				const hasViewers = Boolean(
					presence && typeof presence.getOtherViewersFor === 'function' && presence.getOtherViewersFor(r.seat_id).length > 0
				)
				if (flat.length > 1 && !hasViewers) {
					try {
						await dispatch('session.pane.close', { target: r.seat_id, force: true })
					} catch {
						/* ignore */
					}
				} else {
					try {
						await respawnPaneInPlace(r, paneInfo)
					} catch {
						/* ignore */
					}
				}
				throw new Error(
					`pane "${paneInfo?.display_name || r.target}" had an invalid/exited PTY and was cleaned up — open a fresh agent pane to talk to it`
				)
			}
			// Plain shell pane with invalid PTY -> seamlessly respawn shell & retry write once!
			await respawnPaneInPlace(r, paneInfo)
			await new Promise((resolve) => setTimeout(resolve, 120))
			return await writeToSeatFast(r.seat_id, payloadBuf, { runtimeDir })
		}
	}

	let ptySweepInFlight = false
	async function cleanupInvalidPtys({ pruneDeadPanes = true } = {}) {
		if (ptySweepInFlight) return { skipped: true, cleaned: [], respawned: [] }
		ptySweepInFlight = true
		const cleaned = []
		const respawned = []
		try {
			const doc = await getEnrichedSession({ fresh: true })
			const flat = listFlatPanes(doc)
			if (flat.length === 0) return { checked: 0, cleaned, respawned }
			const panesPerWorkspace = new Map()
			for (const pn of flat) {
				panesPerWorkspace.set(pn.workspace_id, (panesPerWorkspace.get(pn.workspace_id) || 0) + 1)
			}
			for (const pn of flat) {
				if (pn.pid && isPidLiveOnOs(pn.pid)) continue
				const probe = await probeSeatPtyAlive(pn.seat_id, { runtimeDir, timeoutMs: 500 })
				if (probe.alive || probe.skipped) continue
				closeSeatHub(pn.seat_id)
				forgetSeatPid(pn.seat_id)
				agentStatus?.seats?.delete(pn.seat_id)
				if (!pruneDeadPanes) continue
				const isDead = probe.reason === 'invalid_pty' || probe.reason === 'exited'
				if (!isDead) continue
				const wsCount = panesPerWorkspace.get(pn.workspace_id) || 1
				const hasViewers = Boolean(
					presence &&
						typeof presence.getOtherViewersFor === 'function' &&
						presence.getOtherViewersFor(pn.seat_id).length > 0
				)
				if (wsCount > 1 && !hasViewers) {
					try {
						await dispatch('session.pane.close', { target: pn.seat_id, force: true })
						panesPerWorkspace.set(pn.workspace_id, wsCount - 1)
						cleaned.push({ seat_id: pn.seat_id, target: pn.target, program: pn.live_program || pn.program, reason: probe.reason })
					} catch {
						/* ignore */
					}
				} else {
					try {
						await respawnPaneInPlace({ seat_id: pn.seat_id, target: pn.target, program: pn.program, cwd: pn.cwd }, pn)
						respawned.push({ seat_id: pn.seat_id, target: pn.target, reason: probe.reason })
					} catch {
						/* ignore */
					}
				}
			}
			return { checked: flat.length, cleaned, respawned }
		} catch {
			return { checked: 0, cleaned, respawned }
		} finally {
			ptySweepInFlight = false
		}
	}

	const ptyBootSweep = setTimeout(() => {
		void cleanupInvalidPtys({ pruneDeadPanes: true })
	}, 5_000)
	ptyBootSweep.unref?.()
	const ptyIntervalSweep = setInterval(() => {
		void cleanupInvalidPtys({ pruneDeadPanes: true })
	}, 60_000)
	ptyIntervalSweep.unref?.()

	function resolveTargetOrThrow(doc, rawTarget, callerSeatId = null, { allowSelf = false } = {}) {
		const lastEntry = callerSeatId ? lastSenderBySeat.get(callerSeatId) || null : null
		const lastSenderSeatId = lastEntry && !lastEntry.remote ? lastEntry.seat_id : null
		const res = resolveSmartAgentTarget(doc, rawTarget, {
			callerSeatId,
			lastSenderSeatId,
			agentStatus,
			allowSelf,
			machine: selfMachineName()
		})
		if (!res.resolved) {
			const err = new Error(res.error || `unknown pane target: ${rawTarget}`)
			if (res.ambiguous) {
				err.code = 'AMBIGUOUS_TARGET'
				err.candidates = res.candidates
			}
			throw err
		}
		return res.resolved
	}

	// `callerSeatId` / `toSeatId` below are sender keys: a local seat id, or `<machine_id>/<seat_id>`
	// for a caller on another machine (see `remoteSenderKey`).
	function registerReplyWaiter(targetSeatId, callerSeatId, resolveFn) {
		let set = pendingReplyWaiters.get(targetSeatId)
		if (!set) {
			set = new Set()
			pendingReplyWaiters.set(targetSeatId, set)
		}
		const entry = { callerSeatId: callerSeatId || null, resolve: resolveFn }
		set.add(entry)
		return () => {
			set.delete(entry)
			if (set.size === 0) pendingReplyWaiters.delete(targetSeatId)
		}
	}

	function wakeReplyWaiters(fromSeatId, toSeatId, message) {
		const set = pendingReplyWaiters.get(fromSeatId)
		if (!set || set.size === 0) return 0
		let woken = 0
		for (const waiter of Array.from(set)) {
			if (!toSeatId || !waiter.callerSeatId || waiter.callerSeatId === toSeatId) {
				set.delete(waiter)
				woken++
				try {
					waiter.resolve(message)
				} catch {
					/* ignore */
				}
			}
		}
		if (set.size === 0) pendingReplyWaiters.delete(fromSeatId)
		return woken
	}

	/**
	 * Zero-polling, harness-aware event-driven wait on a seat's live output stream,
	 * `AgentStatusTracker`, live `libghostty-vt` screen evaluation, and `<1ms` direct `reply` bus.
	 */
	function waitSeat(
		seatId,
		{
			match = '',
			regex = '',
			idle = false,
			bootReady = false,
			until = '',
			includeExisting = false,
			includeRawOutput = false,
			timeoutMs = 120000,
			settleMs = 800,
			program = '',
			beforeLines = null,
			sentMessage = '',
			callerSeatId = null
		} = {}
	) {
		let compiledRegex = null
		if (regex) {
			const pat = String(regex)
			if (pat.length > 256) {
				throw new Error('regex exceeds 256-character limit')
			}
			if (
				/\\[1-9]/.test(pat) ||
				/\(\?[=!<]/.test(pat) ||
				/\([^)]*[+*?{|][^)]*\)[+*?{]/.test(pat) ||
				/\([^)]*\([^)]*\)[+*?{]/.test(pat)
			) {
				throw new Error('regex rejected: unsafe backtracking / lookaround / backreference construct')
			}
			compiledRegex = new RegExp(pat)
		}
		return new Promise(async (resolve) => {
			const startedAt = Date.now()
			const prog = String(program || '').trim().toLowerCase()
			const harnessMode = isCodingHarness(prog)
			const re = compiledRegex
			const targetUntil = String(until || (idle ? 'idle' : '')).toLowerCase()
			let accumulated = ''
			let sawOutput = false
			let sawWorking = false
			let nudgedEnter = false
			let lastOsc = null
			let lastOscAt = 0
			let lastOscTitle = ''
			let lastOscTitleAt = 0
			let lastOscProgress = ''
			let idleSinceMs = 0
			let finished = false
			let settleTimer = null
			let checkTimer = null
			let bootInterval = null
			let harnessInterval = null
			let bootConfirmTimer = null
			let confirmTimer = null
			let unsubStatus = null
			let unsubOutput = null
			let unsubReply = null
			let checkInFlight = false

			const finish = async (reason, directReplyText = null) => {
				if (finished) return
				finished = true
				clearTimeout(timeoutTimer)
				if (settleTimer) clearTimeout(settleTimer)
				if (checkTimer) clearTimeout(checkTimer)
				if (bootInterval) clearInterval(bootInterval)
				if (harnessInterval) clearInterval(harnessInterval)
				if (bootConfirmTimer) clearTimeout(bootConfirmTimer)
				if (confirmTimer) clearTimeout(confirmTimer)
				unsubStatus?.()
				unsubOutput?.()
				unsubReply?.()
				const lines = await readSeatScreenLines(seatId, { runtimeDir }).catch(() => [])
				const trimmedLines = lines.slice()
				while (trimmedLines.length > 0 && !String(trimmedLines[trimmedLines.length - 1] || '').trim()) {
					trimmedLines.pop()
				}
				const compactLines = trimmedLines.slice(-60)
				const cleanReply =
					directReplyText !== null
						? String(directReplyText).trim()
						: extractCleanReply(beforeLines || [], lines, sentMessage, prog)
				// For coding harnesses, NEVER fall back to raw spinner-polluted `accumulated` PTY bytes!
				const rawText = stripAnsi(accumulated).trim()
				const finalReply = harnessMode ? cleanReply : cleanReply || rawText
				const resObj = {
					ok: reason !== 'timeout',
					reason,
					from_reply_bus: directReplyText !== null,
					duration_ms: Date.now() - startedAt,
					status: lastOsc || agentStatus?.get(seatId) || null,
					reply: finalReply,
					lines: compactLines
				}
				if (!harnessMode || includeRawOutput) {
					resObj.output = rawText.length > 16384 ? rawText.slice(-16384) : rawText
				}
				resolve(resObj)
			}

			// Fast-path: if target agent calls `lattice reply "..."`, resolve in <1ms!
			if (targetUntil && targetUntil !== 'working') {
				unsubReply = registerReplyWaiter(seatId, callerSeatId, (replyText) => {
					void finish('direct_reply', replyText)
				})
			}

			if (includeExisting && (match || re)) {
				const existing = (await readSeatScreenLines(seatId, { runtimeDir }).catch(() => [])).join('\n')
				if ((match && existing.includes(match)) || (re && re.test(existing))) {
					await finish('matched')
					return
				}
			}

			const runHarnessCheck = async () => {
				if (finished || checkInFlight || !harnessMode || !targetUntil) return
				checkInFlight = true
				try {
					const lines = await readSeatScreenLines(seatId, { runtimeDir }).catch(() => [])
					const now = Date.now()
					// Screen-only truth first (never let stale startup OSCs wedge bootReady or settled screens!)
					const freshTitle = now - lastOscTitleAt < 2200 ? lastOscTitle : ''
					const freshOsc = now - lastOscAt < 2200 ? lastOsc : null
					const ev = evaluateHarnessStatus({
						program: prog,
						screenLines: lines,
						oscTitle: bootReady ? '' : freshTitle,
						oscProgress: bootReady ? '' : lastOscProgress,
						osc7501: bootReady ? null : freshOsc,
						shellBusy: false
					})
					agentStatus?.evaluate(seatId, {
						program: prog,
						screenLines: lines,
						shellBusy: false
					})
					if (finished) return
					// Fast boot-ready path for `agent open --wait-ready` / `workspace open --wait-ready`:
					// resolve 120ms after the harness TUI prompt is visibly rendered on screen,
					// immune to cursor blinks or MCP status ticks (`bootConfirmTimer` is never cancelled by resetSettle).
					if (bootReady) {
						if (ev.visibleIdle && ev.state !== 'working') {
							if (!bootConfirmTimer) {
								bootConfirmTimer = setTimeout(() => {
									bootConfirmTimer = null
									if (!finished) void finish('ready')
								}, 120)
							}
						}
						return
					}
					if (ev.state === 'working') {
						sawWorking = true
						idleSinceMs = 0
						if (confirmTimer) {
							clearTimeout(confirmTimer)
							confirmTimer = null
						}
						if (targetUntil === 'working') {
							void finish('status:working')
							return
						}
						// Re-check in 450ms in case spinner clears quietly
						if (checkTimer) clearTimeout(checkTimer)
						checkTimer = setTimeout(() => void runHarnessCheck(), 450)
						return
					}
					if (ev.state === 'blocked') {
						if (targetUntil === 'blocked' || targetUntil === 'idle' || targetUntil === 'done') {
							void finish('status:blocked')
							return
						}
					}
					if (ev.state === 'error') {
						if (checkTimer) clearTimeout(checkTimer)
						checkTimer = setTimeout(() => void runHarnessCheck(), 500)
						return
					}
					if (ev.state === 'idle' || ev.state === 'done') {
						if (targetUntil === 'idle' || targetUntil === 'done') {
							const elapsed = now - startedAt
							const extracted = beforeLines ? extractCleanReply(beforeLines, lines, sentMessage, prog) : ''
							if (sawWorking) {
								if (!idleSinceMs) idleSinceMs = now
								// When a real reply has already appeared on screen, confirm after 900ms of steady idle.
								// When ZERO reply text is visible yet (typical mid-tool-call pause in OpenCode),
								// require 3200ms of steady idle so multi-step tool turns never abort prematurely!
								const requiredStableMs = extracted.length > 0 ? 900 : 3200
								const stableFor = now - idleSinceMs
								if (stableFor >= requiredStableMs) {
									void finish(ev.state === 'done' ? 'status:done' : 'status:idle')
									return
								}
								if (checkTimer) clearTimeout(checkTimer)
								checkTimer = setTimeout(
									() => void runHarnessCheck(),
									Math.min(350, Math.max(120, requiredStableMs - stableFor))
								)
								return
							}
							// Ultra-fast model completed before a spinner frame was sampled
							if (ev.visibleIdle && extracted.length > 0 && elapsed >= 900) {
								if (!confirmTimer) {
									confirmTimer = setTimeout(() => {
										confirmTimer = null
										void finish('settled_reply')
									}, 350)
								}
								return
							}
							// Auto-nudge Enter ONCE if the pasted prompt is still sitting unsubmitted on the input line
							if (
								!nudgedEnter &&
								!sawWorking &&
								sentMessage &&
								elapsed >= 1200 &&
								ev.visibleIdle !== false
							) {
								const firstLine = String(sentMessage).trim().split(/\r?\n/)[0].slice(0, 40)
								const tail = lines.slice(-10).join('\n')
								if (firstLine.length >= 4 && tail.includes(firstLine) && extracted.length === 0) {
									nudgedEnter = true
									void writeToSeatFast(seatId, Buffer.from('\r', 'utf8'), { runtimeDir }).catch(() => {})
								}
							}
							// Still waiting for LLM first token / working transition — do NOT settle prematurely!
							const maxInitialWait = Math.min(8000, Math.max(3500, Number(timeoutMs) / 3))
							if (elapsed < maxInitialWait) {
								if (checkTimer) clearTimeout(checkTimer)
								checkTimer = setTimeout(() => void runHarnessCheck(), 400)
								return
							}
							// Fallback settle after maxInitialWait if output was observed
							if (sawOutput) {
								void finish('idle')
							} else {
								if (checkTimer) clearTimeout(checkTimer)
								checkTimer = setTimeout(() => void runHarnessCheck(), 500)
							}
						}
					}
				} finally {
					checkInFlight = false
				}
			}

			const resetSettle = () => {
				if (!targetUntil || targetUntil === 'working' || bootReady) return
				if (confirmTimer) {
					clearTimeout(confirmTimer)
					confirmTimer = null
				}
				if (harnessMode) {
					// Throttle (never debounce-starve!) harness checks when cursor blinks or spinner ticks arrive
					if (!checkTimer) {
						checkTimer = setTimeout(() => {
							checkTimer = null
							void runHarnessCheck()
						}, 320)
					}
					return
				}
				if (settleTimer) clearTimeout(settleTimer)
				if (!sawOutput) return
				settleTimer = setTimeout(() => {
					void finish(targetUntil || 'idle')
				}, Math.max(120, Number(settleMs) || 650))
			}

			const timeoutTimer = setTimeout(() => void finish('timeout'), Math.max(200, Number(timeoutMs) || 120000))

			if (bootReady && !harnessMode) {
				// Plain shell (`sh`/`bash`/`zsh`): never wait 25s for a coding-agent TUI banner!
				const existing = await readSeatScreenLines(seatId, { runtimeDir }).catch(() => [])
				if (existing.some((l) => /[$#%>❯]\s*$/.test(l.trim()))) {
					await finish('idle')
					return
				}
				settleTimer = setTimeout(() => {
					void finish('idle')
				}, 150)
			}

			unsubOutput = subscribeSeatOutput(
				seatId,
				(chunk) => {
					if (finished) return
					// Cap raw accumulated buffer to 64 KiB (we read live screen state via libghostty-vt!)
					if (accumulated.length < 65536) {
						accumulated += chunk
					} else if (!harnessMode) {
						accumulated = (accumulated + chunk).slice(-65536)
					}
					sawOutput = true
					const now = Date.now()
					const oscSig = extractOscSignalsFromRawChunk(chunk)
					if (oscSig.title) {
						lastOscTitle = oscSig.title
						lastOscTitleAt = now
					}
					if (oscSig.progress) lastOscProgress = oscSig.progress
					for (const st of parseOsc7501FromRawChunk(chunk)) {
						lastOsc = st
						lastOscAt = now
						if (st.state === 'working') {
							sawWorking = true
							idleSinceMs = 0
						}
						if (
							!bootReady &&
							targetUntil &&
							(st.state === targetUntil || (targetUntil === 'idle' && (st.state === 'done' || st.state === 'blocked')))
						) {
							if (!harnessMode || sawWorking || st.state === 'done' || st.state === 'blocked') {
								if (harnessMode) {
									void runHarnessCheck()
								} else if (!confirmTimer) {
									confirmTimer = setTimeout(() => {
										confirmTimer = null
										void finish(`osc7501:${st.state}`)
									}, 90)
								}
								return
							}
						}
					}
					if (match || re) {
						const plain = stripAnsi(accumulated)
						if ((match && plain.includes(match)) || (re && re.test(plain))) {
							void finish('matched')
							return
						}
					}
					resetSettle()
				},
				{ runtimeDir }
			)

			if (targetUntil && !bootReady && agentStatus && typeof agentStatus.subscribe === 'function') {
				unsubStatus = agentStatus.subscribe(seatId, (cur) => {
					if (finished || !cur) return
					if (cur.state === 'working') {
						sawWorking = true
						idleSinceMs = 0
						if (confirmTimer) {
							clearTimeout(confirmTimer)
							confirmTimer = null
						}
					}
					if (
						cur.state === targetUntil ||
						(sawOutput && targetUntil === 'idle' && (cur.state === 'done' || cur.state === 'blocked'))
					) {
						if (harnessMode && (targetUntil === 'idle' || targetUntil === 'done')) {
							if (sawWorking || cur.state === 'done' || cur.state === 'blocked') {
								void runHarnessCheck()
							}
						} else if (!harnessMode || sawWorking || cur.state === 'done' || cur.state === 'blocked' || targetUntil === 'working') {
							void finish(`status:${cur.state}`)
						}
					}
				})
			}

			// Dedicated un-starvable interval for `bootReady` and coding-harness waits (~0.005ms RAM read!)
			if (bootReady && harnessMode) {
				bootInterval = setInterval(() => void runHarnessCheck(), 220)
				checkTimer = setTimeout(() => {
					checkTimer = null
					void runHarnessCheck()
				}, 180)
			} else if (harnessMode && targetUntil) {
				harnessInterval = setInterval(() => void runHarnessCheck(), 450)
				checkTimer = setTimeout(() => {
					checkTimer = null
					void runHarnessCheck()
				}, 400)
			}
		})
	}

	// ── Machine mesh routing (`m:w:t:p`, `<query>@m`) ─────────────────────────
	function selfMachineName() {
		try {
			return mesh?.identity?.()?.name || null
		} catch {
			return null
		}
	}

	const NOT_ROUTED = Symbol('not-routed')
	const MESH_LOCAL_METHODS = new Set([
		'agent.reply',
		'session.pane.reply',
		'agent.list',
		'agent.roster',
		'agent.whoami',
		'agent.find',
		'agent.resolve',
		'session.batch',
		'batch',
		'events.subscribe',
		'bindings.info',
		'notifications.push'
	])
	const MESH_FALLBACK_METHODS = new Set([
		'agent.ask',
		'agent.tell',
		'agent.read',
		'agent.wait',
		'session.pane.read',
		'session.pane.ask',
		'session.pane.tell',
		'session.pane.wait'
	])
	function isMeshLocalMethod(method) {
		return (
			MESH_LOCAL_METHODS.has(method) ||
			method.startsWith('machines.') ||
			method.startsWith('mesh.') ||
			method.startsWith('devices.') ||
			method.startsWith('system.update.') ||
			method.startsWith('secret.prompt')
		)
	}

	/** Sender identity that travels with a cross-machine request (`_from`). */
	function buildFromIdentity(caller) {
		const ident = mesh?.identity?.() || null
		if (!caller || !ident) return null
		const prefix = ident.code || ident.name
		return {
			machine_id: ident.machine_id,
			machine_code: ident.code || null,
			machine: ident.name,
			seat_id: caller.seat_id,
			target: caller.target,
			address: formatAddress(prefix, caller.target),
			name: caller.name || '',
			harness: caller.live_program || caller.program || 'agent'
		}
	}

	function remoteFromParams(p, caller) {
		if (caller) return null
		const f = p?._from
		return f && typeof f === 'object' && f.seat_id ? f : null
	}

	function describeSender(caller, remoteFrom) {
		if (caller) {
			return caller.name
				? `${caller.name} (${caller.live_program || caller.program} ${caller.address || caller.target})`
				: `${caller.live_program || caller.program} ${caller.address || caller.target}`
		}
		if (remoteFrom) {
			return remoteFrom.name
				? `${remoteFrom.name} (${remoteFrom.harness || 'agent'} ${remoteFrom.address})`
				: `${remoteFrom.harness || 'agent'} ${remoteFrom.address}`
		}
		return ''
	}

	function senderEntryFor(caller, remoteFrom) {
		if (caller) {
			return {
				seat_id: caller.seat_id,
				target: caller.target,
				address: caller.address || caller.target,
				harness: caller.live_program || caller.program || 'agent',
				key: caller.seat_id,
				remote: null,
				ts: Date.now()
			}
		}
		if (remoteFrom) {
			return {
				seat_id: remoteFrom.seat_id,
				target: remoteFrom.address,
				address: remoteFrom.address,
				harness: remoteFrom.harness || 'agent',
				key: remoteSenderKey(remoteFrom),
				remote: { machine_id: remoteFrom.machine_id || null, name: remoteFrom.machine || null },
				ts: Date.now()
			}
		}
		return null
	}

	function hasRemoteSenders() {
		for (const v of lastSenderBySeat.values()) if (v.remote) return true
		return false
	}

	function decorateRemoteResult(result, name, code = null) {
		if (!result || typeof result !== 'object' || Array.isArray(result)) return result
		const prefix = code || name
		const out = { ...result, machine: result.machine || name, machine_code: result.machine_code || code || null }
		if (typeof result.target === 'string' && result.target) {
			out.address = formatAddress(prefix, result.target)
			out.host_address = formatAddress(name, result.target)
		}
		return out
	}

	/**
	 * Classify a raw target against the mesh.
	 * @returns {Promise<null | { self: true, rest: string } | { self: false, match: any, rest: string, address: string }>}
	 */
	async function resolveMachineRef(value, docHint = null) {
		if (!mesh) return null
		const parsed = parseAddress(value)
		if (!parsed.machine) return null
		const match = mesh.resolveMachine(parsed.machine)
		if (!match) {
			if (parsed.explicit) {
				throw new Error(
					`unknown machine "${parsed.machine}" in target "${value}" — known machines: ${mesh.describeNames?.() || 'local'}`
				)
			}
			return null
		}
		if (!parsed.explicit) {
			// `m:<query>` is a convenience form: anything that already resolves locally wins
			const doc = docHint || (await getEnrichedSession())
			if (resolvePaneTarget(doc, value)) return null
		}
		if (match.kind === 'self') return { self: true, rest: parsed.rest }
		return { self: false, match, rest: parsed.rest, address: formatAddress(match.name, parsed.rest) }
	}

	async function forwardRemote(match, method, params, { field = 'target', rest = null, caller = null } = {}) {
		const rawHops = params._hops === undefined ? 0 : Number(params._hops)
		if (!Number.isInteger(rawHops) || rawHops < 0 || rawHops >= MAX_MESH_HOPS) {
			throw new Error(`mesh hop limit exceeded routing ${method} to ${match.name}`)
		}
		const hops = rawHops + 1
		const out = stripCallerHints(params)
		if (field && rest !== null) out[field] = rest
		out._hops = hops
		const from = params._from || buildFromIdentity(caller)
		if (from) out._from = from
		const result = await mesh.forward(match, method, out, { timeoutMs: meshTimeoutFor(method, params) })
		return decorateRemoteResult(result, match.name)
	}

	async function maybeRouteRemote(method, p) {
		if (!mesh || p._machine || isMeshLocalMethod(method)) return NOT_ROUTED
		// Explicit `machine` param lets any agent on any machine spawn workspaces/tabs/agents or run RPCs
		// on any other connected peer across SSH + Tailcat relays!
		const explicitMachine = String(p.machine || p.target_machine || '').trim()
		if (explicitMachine) {
			const match = mesh.resolveMachine(explicitMachine)
			if (!match) {
				throw new Error(
					`unknown machine "${explicitMachine}" — known machines: ${mesh.describeNames?.() || 'local'}`
				)
			}
			if (match.kind === 'self') {
				delete p.machine
				delete p.target_machine
				return NOT_ROUTED
			}
			const cleanP = { ...p }
			delete cleanP.machine
			delete cleanP.target_machine
			return forwardRemote(match, method, cleanP, { field: null, rest: null, caller: null })
		}
		let field = null
		if (typeof p.target === 'string' && p.target.trim()) field = 'target'
		else if (typeof p.seat_id === 'string' && /[:@]/.test(p.seat_id)) field = 'seat_id'
		if (!field) return NOT_ROUTED
		let value = p[field].trim()
		let doc = null
		let caller = null
		const loadCaller = async () => {
			if (!doc) {
				doc = await getEnrichedSession()
				caller = resolveCallerSeat(doc, p)
			}
			return caller
		}
		// `last` / `sender` when the last message came from another machine
		if (/^(?:last|sender|reply)$/i.test(value) && hasRemoteSenders()) {
			await loadCaller()
			const last = caller ? lastSenderBySeat.get(caller.seat_id) : null
			if (last?.remote) value = last.address
		}
		const ref = await resolveMachineRef(value, doc)
		if (!ref) return NOT_ROUTED
		if (ref.self) {
			p[field] = ref.rest
			return NOT_ROUTED
		}
		if (!p._from) await loadCaller()
		return forwardRemote(ref.match, method, p, { field, rest: ref.rest, caller })
	}

	/** Unqualified target that matched nothing locally: look for exactly one match on other machines. */
	async function meshFindUnique(query) {
		const machines = mesh?.listMachines?.() || []
		if (machines.length === 0) return null
		const results = await Promise.all(
			machines.map(async (m) => {
				try {
					const r = await mesh.forward(m, 'agent.resolve', { target: query, _hops: 1 }, { timeoutMs: 4_000 })
					return r?.resolved ? { m, r: r.resolved } : null
				} catch {
					return null
				}
			})
		)
		const hits = results.filter(Boolean)
		if (hits.length === 1) return formatAddress(hits[0].m.name, hits[0].r.target)
		if (hits.length > 1) {
			const list = hits
				.map((h) => `${formatAddress(h.m.name, h.r.target)} (${h.r.name || h.r.harness || 'pane'})`)
				.join('; ')
			throw new Error(`"${query}" matches panes on several machines: ${list} — use an m:w:t:p address`)
		}
		return null
	}

	async function dispatch(method, params = {}, opts = {}) {
		const p = params && typeof params === 'object' ? params : {}
		const dispatchOpts = opts && typeof opts === 'object' ? opts : {}
		if (!dispatchOpts.meshRemote) {
			const routed = await maybeRouteRemote(method, p)
			if (routed !== NOT_ROUTED) return routed
		}
		try {
			return await dispatchCore(method, p, dispatchOpts)
		} catch (err) {
			if (
				mesh &&
				MESH_FALLBACK_METHODS.has(method) &&
				!p._hops &&
				!p._machine &&
				!dispatchOpts.meshRemote &&
				typeof p.target === 'string' &&
				/^no agent or pane matching/.test(err?.message || '')
			) {
				const hit = await meshFindUnique(p.target)
				if (hit) return dispatch(method, { ...p, target: hit }, dispatchOpts)
			}
			throw err
		}
	}

	async function dispatchCore(method, params = {}, opts = {}) {
		const p = params && typeof params === 'object' ? params : {}
		const dispatchOpts = opts && typeof opts === 'object' ? opts : {}
		const meshRemote = Boolean(dispatchOpts.meshRemote)
		const beforeOp = typeof dispatchOpts.beforeOp === 'function' ? dispatchOpts.beforeOp : null
		const allowPolicyMutation = Boolean(dispatchOpts.allowPolicyMutation)

		if (!allowPolicyMutation && containsForbiddenPolicyMutation(method, p)) {
			const err = new Error(POLICY_LOCAL_CLI_ONLY_MSG)
			err.code = 'POLICY_LOCAL_CLI_ONLY'
			err.status = 403
			throw err
		}

		// Remote machine forwarding (`--machine <id-or-label>` works from BOTH hub and spoke machines via mesh relay!)
		if (!meshRemote && p._machine && (forwardToMachine || mesh)) {
			const machineRef = String(p._machine).trim()
			let caller = null
			if (!p._from) {
				const doc = await getEnrichedSession().catch(() => null)
				caller = doc ? resolveCallerSeat(doc, p) : null
			}
			const match = mesh?.resolveMachine?.(machineRef)
			if (match && match.kind === 'self') {
				delete p._machine
			} else if (match && match.kind === 'relay') {
				const cleanParams = stripCallerHints(p)
				delete cleanParams._machine
				return forwardRemote(match, method, cleanParams, { field: null, rest: null, caller })
			} else if (forwardToMachine) {
				const from = p._from || buildFromIdentity(caller)
				const cleanParams = stripCallerHints(p)
				if (from) cleanParams._from = from
				const result = await forwardToMachine(machineRef, method, cleanParams, { timeoutMs: meshTimeoutFor(method, p) })
				return match && match.kind !== 'self' ? decorateRemoteResult(result, match.name, match.code) : result
			} else if (match) {
				const cleanParams = stripCallerHints(p)
				delete cleanParams._machine
				return forwardRemote(match, method, cleanParams, { field: null, rest: null, caller })
			}
		}

		// ── Notifications & Bindings Discovery ─────────────────────────────────
		if (method === 'notifications.push') {
			const doc = await getEnrichedSession()
			const r = p.target || p.seat_id ? resolvePaneTarget(doc, p.target || p.seat_id) : null
			const notification = {
				seat_id: r?.seat_id || p.seat_id || '',
				workspace_id: r?.workspace_id || p.workspace_id || '',
				workspace_name: r?.workspace_name || p.workspace_name || '',
				tab_id: r?.tab_id || p.tab_id || '',
				title: p.title || r?.tab_name || 'Lattice',
				target: r?.target || p.target || '',
				harness: p.harness || (r?.live_program === 'sh' ? 'terminal' : r?.live_program) || 'terminal',
				model: p.model || r?.live_program || 'Agent',
				kind: p.kind || 'done',
				headline: p.headline || '',
				message: p.message || p.detail || 'Finished work',
				duration_ms: p.duration_ms ?? null,
				hold_ms: p.hold_ms ?? undefined
			}
			presence?.broadcastNotification(notification)
			emitBusEvent({ kind: 'agent_notification', notification })
			return { ok: true, notification }
		}

		if (method === 'bindings.info') {
			return {
				runtime_dir: runtimeDir,
				session: process.env.LATTICE_SESSION || 'default',
				control_sock: path.join(runtimeDir, 'control.sock'),
				pty_sock: path.join(runtimeDir, 'pty.sock'),
				bus_sock: busSockDisabled ? null : busSockActivePath || path.join(runtimeDir, 'bus.sock'),
				bus_tcp: busTcpActiveAddr,
				...(getBindingsInfo ? getBindingsInfo() : {})
			}
		}

		// ── Atomic Batch Execution (`$0.field` interpolation) ──────────────────
		if (method === 'session.batch' || method === 'batch') {
			const ops = Array.isArray(p.ops) ? p.ops : Array.isArray(p.commands) ? p.commands : []
			if (ops.length > 64) {
				throw new Error('session.batch exceeds maximum of 64 operations')
			}
			const stopOnError = p.stop_on_error !== false
			const results = []
			for (const op of ops) {
				const opMethod = String(op?.method || '').trim()
				const opMethodLower = opMethod.toLowerCase()
				if (opMethodLower === 'session.batch' || opMethodLower === 'batch') {
					throw new Error('nested session.batch calls are not permitted')
				}
				const subParams = interpolateBatchValue(op.params || {}, results)
				const cleanSubParams = meshRemote ? stripCallerHints(subParams) : subParams
				if (beforeOp) {
					await beforeOp(opMethod, cleanSubParams)
				}
				try {
					const res = await dispatch(opMethod, cleanSubParams, dispatchOpts)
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
		if (method === 'session.pty.cleanup') {
			return await cleanupInvalidPtys({ pruneDeadPanes: p.prune !== false })
		}
		if (method === 'pane.respawn') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`pane not found: ${p.target || p.seat_id}`)
			const ws = (doc.workspaces || []).find((w) => w.id === r.workspace_id)
			const tab = (ws?.tabs || []).find((t) => t.id === r.tab_id)
			const pane = (tab?.panes || []).find((pn) => pn.seat_id === r.seat_id)
			return await respawnPaneInPlace(r, pane, { auto: p.auto === true, meshRemote })
		}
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
				const q = String(p.name || p.query).trim()
				panes = panes
					.map((x) => ({ item: x, score: fuzzyScorePane(x, q) }))
					.filter((x) => x.score >= 360)
					.sort((a, b) => b.score - a.score)
					.map((x) => ({ ...x.item, match_score: x.score }))
			}
			return { rev: sessionRev, count: panes.length, panes }
		}

		// ── Workspace / Tab / Pane Creation (via persistent control.sock) ──────
		async function bindNewSeatPid(seatId, beforePids = null) {
			if (!seatId) return null
			const assigned = new Set(Object.values(exportSeatPids() || {}).map(Number))
			const backoffs = [2, 4, 8, 12, 18]
			for (let attempt = 0; attempt <= backoffs.length; attempt++) {
				const after = listDaemonChildPids()
				const spawned = after.filter((pid) => (!beforePids || !beforePids.has(pid)) && !assigned.has(pid))
				if (spawned.length > 0) {
					const newest = spawned[spawned.length - 1]
					recordSeatPid(seatId, newest)
					persistLayoutState()
					return newest
				}
				if (attempt < backoffs.length) {
					await new Promise((r) => setTimeout(r, backoffs[attempt]))
				}
			}
			return null
		}

		async function bindSpawnedSeatPid(seatId, pid) {
			if (!seatId) return null
			if (Number.isInteger(pid) && pid > 1) {
				recordSeatPid(seatId, pid)
				persistLayoutState()
				return pid
			}
			return bindNewSeatPid(seatId, null)
		}

		if (method === 'session.workspace.open' || method === 'session.workspace.create') {
			const rawProg = p.program || p.harness || 'sh'
			const initProg = normalizeHarnessAlias(rawProg) || String(rawProg || 'sh').trim() || 'sh'
			const effectiveCwd = String(p.cwd || '').trim() || os.homedir()
			if (/[\x00-\x1f\x7f]/.test(initProg)) {
				throw new Error('invalid program name (contains control characters)')
			}
			if (/[\x00-\x1f\x7f]/.test(effectiveCwd)) {
				throw new Error('invalid cwd (contains control characters)')
			}
			const quoteWsArg = (a) => (/^[A-Za-z0-9._:=@/-]+$/.test(a) ? a : `'${a.replace(/'/g, "'\\''")}'`)
			const { full, doc } = await withSpawnLock(async () => {
				const res = await callDaemon(
					'session.workspace.open',
					{
						name: p.name || 'workspace',
						cwd: effectiveCwd
					},
					undefined,
					meshRemote
				)
				let spawnedPid = res?.pid
				// Clear any stale recycled tab metadata for this new workspace ID
				const wsPrefix = `${res.workspace_id}:`
				for (const key of Array.from(tabLayoutMeta.keys())) {
					if (key.startsWith(wsPrefix)) tabLayoutMeta.delete(key)
				}
				let docInner = await getEnrichedSession({ fresh: true, skipProc: true })
				let ws = (docInner.workspaces || []).find((w) => w.id === res.workspace_id)
				if (ws && (!ws.tabs || ws.tabs.length === 0)) {
					const tabRes = await callDaemon(
						'session.tab.open',
						{
							workspace_id: res.workspace_id,
							name: p.tab_name || (initProg === 'sh' ? 'shell' : initProg),
							program: initProg,
							cwd: effectiveCwd
						},
						undefined,
						meshRemote
					)
					spawnedPid = tabRes?.pid
					docInner = await getEnrichedSession({ fresh: true, skipProc: true })
					ws = (docInner.workspaces || []).find((w) => w.id === res.workspace_id)
				}
				const tab = ws?.tabs?.[0]
				const pane = tab?.panes?.[0]
				if (pane?.seat_id) {
					await bindSpawnedSeatPid(pane.seat_id, spawnedPid)
					const customLabel = String(p.label || p.pane_name || '').trim()
					if (customLabel) {
						paneLayoutMeta.set(pane.seat_id, { ...(paneLayoutMeta.get(pane.seat_id) || {}), name: customLabel })
						pane.name = customLabel
						persistLayoutState()
					}
				}
				if (pane?.seat_id && initProg !== 'sh' && (pane.program || 'sh') === 'sh') {
					if (initProg.startsWith('-')) {
						throw new Error(`Invalid program name: ${initProg}`)
					}
					if (tab?.id && tab.name === 'shell') {
						const tName = p.tab_name || String(p.label || p.pane_name || '').trim() || initProg
						const tKey = `${res.workspace_id}:${tab.id}`
						tabLayoutMeta.set(tKey, { ...(tabLayoutMeta.get(tKey) || {}), name: tName })
						tab.name = tName
						persistLayoutState()
					}
					await writeToSeatFast(pane.seat_id, Buffer.from(`exec -- ${quoteWsArg(initProg)}\r`, 'utf8'), { runtimeDir })
					pane.live_program = initProg
					setTimeout(() => {
						void getEnrichedSession({ fresh: true }).then((d) => publishSessionChange('harness_changed', { seat_id: pane.seat_id }, { prebuiltDoc: d })).catch(() => {})
					}, 900)
				}
				recordCurrentSessionMtime()
				return {
					doc: docInner,
					full: {
						workspace_id: res.workspace_id,
						tab_id: tab?.id || null,
						pane_id: pane?.id || null,
						seat_id: pane?.seat_id || null,
						cwd: effectiveCwd,
						program: initProg,
						label: pane?.name || '',
						target: ws && tab && pane ? `${ws.id}:${tab.id}:${pane.id}` : res.workspace_id
					}
				}
			})
			const focusTarget = p.focus && p.session_id ? { sessionId: p.session_id, workspaceId: full.workspace_id, tabId: full.tab_id, paneId: full.seat_id } : null
			if (full.seat_id) {
				dagStore.ensurePaneDag(full.seat_id, {
					target: full.target,
					workspace_id: full.workspace_id,
					agent: full.label || initProg,
					emit: true
				})
				if (p.template || p.dag_template) {
					dagStore.loadTemplate(full.seat_id, p.template || p.dag_template)
				}
			}
			await publishSessionChange('workspace_created', full, { focusTarget, prebuiltDoc: doc })
			if (p.wait_ready && full.seat_id && isCodingHarness(initProg)) {
				const ready = await waitSeat(full.seat_id, {
					idle: true,
					bootReady: true,
					program: initProg,
					timeoutMs: Number(p.timeout_ms) || 25000
				})
				return { ...full, dag_file: dagStore.dagFileFor(full.seat_id), ready: ready.ok, spinup_ms: ready.duration_ms, status: ready.status }
			}
			return { ...full, dag_file: full.seat_id ? dagStore.dagFileFor(full.seat_id) : '' }
		}

		if (method === 'session.tab.open' || method === 'session.tab.create') {
			const { full, docAfter } = await withSpawnLock(async () => {
				const docBefore = await getEnrichedSession()
				const wsObj = resolveWorkspaceInDoc(docBefore, p.workspace_id || p.workspace, true)
				if (!wsObj) throw new Error(`unknown workspace: ${p.workspace_id || p.workspace}`)
				const wsId = wsObj.id
				const program = normalizeHarnessAlias(p.program) || String(p.program || 'sh').trim() || 'sh'
				if (/[\x00-\x1f\x7f]/.test(program)) {
					throw new Error('invalid program name (contains control characters)')
				}
				const safeArgs = Array.isArray(p.args)
					? p.args
							.slice(0, 24)
							.map((a) => String(a ?? '').trim())
							.filter((a) => a && !/[\x00-\x1f\x7f]/.test(a) && !/^(--mcp-config|--additional-mcp-config|mcp|mcp_servers\.)/i.test(a))
					: []
				const quoteArg = (a) => (/^[A-Za-z0-9._:=@/-]+$/.test(a) ? a : `'${a.replace(/'/g, "'\\''")}'`)
				const wsCwd = wsObj.cwd && wsObj.cwd !== '/' ? wsObj.cwd : ''
				const explicitCwd = String(p.cwd || '').trim()
				if (/[\x00-\x1f\x7f]/.test(explicitCwd)) {
					throw new Error('invalid cwd (contains control characters)')
				}
				const effectiveCwd = explicitCwd || wsCwd || os.homedir()
				if (/[\x00-\x1f\x7f]/.test(effectiveCwd)) {
					throw new Error('invalid workspace cwd (contains control characters)')
				}
				const needsCustomCwd = Boolean(explicitCwd && explicitCwd !== wsCwd)
				const needsShellExec = needsCustomCwd || (program !== 'sh' && safeArgs.length > 0)
				const res = await callDaemon(
					'session.tab.open',
					{
						workspace_id: wsId,
						name: p.name || (program === 'sh' ? 'shell' : program),
						program: needsShellExec ? 'sh' : program,
						cwd: effectiveCwd
					},
					undefined,
					meshRemote
				)
				recordCurrentSessionMtime()
				const docInner = await getEnrichedSession({ fresh: true, skipProc: true })
				const ws = (docInner.workspaces || []).find((w) => w.id === wsId)
				const tab = ws?.tabs?.find((t) => t.id === res.tab_id)
				const pane = tab?.panes?.[0]
				const seatId = res.seat_id || pane?.seat_id || null
				if (seatId) {
					await bindSpawnedSeatPid(seatId, res?.pid)
					if (needsShellExec) {
						if (needsCustomCwd) {
							paneLayoutMeta.set(seatId, { ...(paneLayoutMeta.get(seatId) || {}), cwd: effectiveCwd })
							if (pane) pane.cwd = effectiveCwd
							persistLayoutState()
						}
						if (program !== 'sh' && program.startsWith('-')) {
							throw new Error(`Invalid program name: ${program}`)
						}
						if (pane && program !== 'sh') pane.live_program = program
						const escapedCwd = effectiveCwd.replace(/'/g, "'\\''")
						const argStr = safeArgs.length > 0 ? ` ${safeArgs.map(quoteArg).join(' ')}` : ''
						const launchCmd =
							program === 'sh'
								? `cd -- '${escapedCwd}'\r`
								: needsCustomCwd
									? `cd -- '${escapedCwd}' && exec -- ${quoteArg(program)}${argStr}\r`
									: `exec -- ${quoteArg(program)}${argStr}\r`
						await writeToSeatFast(seatId, Buffer.from(launchCmd, 'utf8'), { runtimeDir })
						if (program !== 'sh') {
							setTimeout(() => {
								void getEnrichedSession({ fresh: true })
									.then((d) => publishSessionChange('harness_changed', { seat_id: seatId }, { prebuiltDoc: d }))
									.catch(() => {})
							}, 900)
						}
					}
				}
				return {
					docAfter: docInner,
					full: {
						workspace_id: wsId,
						tab_id: res.tab_id,
						pane_id: pane?.id || null,
						seat_id: seatId,
						cwd: effectiveCwd,
						target: wsId && res.tab_id && pane?.id ? `${wsId}:${res.tab_id}:${pane.id}` : res.tab_id
					}
				}
			})
			const focusTarget = p.focus && p.session_id ? { sessionId: p.session_id, workspaceId: full.workspace_id, tabId: full.tab_id, paneId: full.seat_id } : null
			if (full.seat_id) {
				dagStore.ensurePaneDag(full.seat_id, {
					target: full.target,
					workspace_id: full.workspace_id,
					agent: p.name || p.program || 'sh',
					emit: true
				})
			}
			await publishSessionChange('tab_created', full, { focusTarget, prebuiltDoc: docAfter })
			return { ...full, dag_file: full.seat_id ? dagStore.dagFileFor(full.seat_id) : '' }
		}

		if (method === 'session.pane.open' || method === 'session.pane.split') {
			const { full, docAfter } = await withSpawnLock(async () => {
				const docBefore = await getEnrichedSession({ fresh: true, skipProc: true })
				let wsId = ''
				let tabId = ''
				let anchorSeatId = ''
				const explicitTarget = p.target || p.target_pane_id || p.anchor_seat_id || ''
				if (explicitTarget) {
					const resolved = resolvePaneTarget(docBefore, explicitTarget)
					if (resolved) {
						wsId = resolved.workspace_id
						tabId = resolved.tab_id
						anchorSeatId = resolved.seat_id
					} else {
						const tabMatch = resolveTabInDoc(docBefore, p.workspace_id || p.workspace || '', explicitTarget, false)
						if (!tabMatch) throw new Error(`unknown target: ${explicitTarget}`)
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
				const prevWs = (docBefore.workspaces || []).find((w) => w.id === wsId)
				const prevTab = (prevWs?.tabs || []).find((t) => t.id === tabId)
				const prevSeatIds = (prevTab?.panes || []).map((pn) => pn.seat_id).filter(Boolean)
				if (!anchorSeatId && prevSeatIds.length > 0) {
					const focusedIdx = Math.max(0, Math.min(prevTab?.focused || 0, prevSeatIds.length - 1))
					anchorSeatId = prevSeatIds[focusedIdx] || prevSeatIds[prevSeatIds.length - 1]
				}
				const program = normalizeHarnessAlias(p.program) || String(p.program || 'sh').trim() || 'sh'
				if (/[\x00-\x1f\x7f]/.test(program)) {
					throw new Error('invalid program name (contains control characters)')
				}
				if (p.cwd && /[\x00-\x1f\x7f]/.test(String(p.cwd))) {
					throw new Error('invalid cwd (contains control characters)')
				}
				const safeArgs = Array.isArray(p.args)
					? p.args
							.slice(0, 24)
							.map((a) => String(a ?? '').trim())
							.filter((a) => a && !/[\x00-\x1f\x7f]/.test(a) && !/^(--mcp-config|--additional-mcp-config|mcp|mcp_servers\.)/i.test(a))
					: []
				const quoteArg = (a) => (/^[A-Za-z0-9._:=@/-]+$/.test(a) ? a : `'${a.replace(/'/g, "'\\''")}'`)
				const needsShellExec = program !== 'sh' && safeArgs.length > 0
				const res = await callDaemon(
					'session.pane.open',
					{
						workspace_id: wsId,
						tab_id: tabId,
						program: needsShellExec ? 'sh' : program,
						...(p.cwd ? { cwd: p.cwd } : {})
					},
					undefined,
					meshRemote
				)
				recordCurrentSessionMtime()
				if (res.seat_id) {
					await bindSpawnedSeatPid(res.seat_id, res?.pid)
					if (needsShellExec) {
						if (program.startsWith('-')) {
							throw new Error(`Invalid program name: ${program}`)
						}
						const launchCmd = `exec -- ${quoteArg(program)} ${safeArgs.map(quoteArg).join(' ')}\r`
						await writeToSeatFast(res.seat_id, Buffer.from(launchCmd, 'utf8'), { runtimeDir })
						setTimeout(() => {
							void getEnrichedSession({ fresh: true })
								.then((d) => publishSessionChange('harness_changed', { seat_id: res.seat_id }, { prebuiltDoc: d }))
								.catch(() => {})
						}, 900)
					}
				}
				const dirRaw = p.direction || (p.layout === 'split-v' ? 'down' : 'right')
				const dirInfo = normalizeSplitDirection(dirRaw)
				const ratio = p.ratio !== undefined && p.ratio !== null ? Number(p.ratio) : 0.5
				const layoutKey = `${wsId}:${tabId}`
				const prevMeta = tabLayoutMeta.get(layoutKey) || {}
				const fallbackAxis = (prevMeta.layout || prevTab?.layout) === 'split-v' ? 'v' : 'h'
				const nextTree = res.seat_id
					? splitLeafInTree(prevMeta.split_tree, prevSeatIds, anchorSeatId, res.seat_id, dirInfo.canonical, ratio, {
							fallbackAxis,
							legacyRatios: prevMeta.ratios,
							legacyGridRatios: prevMeta.grid_ratios
						})
					: prevMeta.split_tree || null
				tabLayoutMeta.set(layoutKey, {
					...prevMeta,
					layout: !nextTree || nextTree.type === 'leaf' ? 'single' : nextTree.axis === 'v' ? 'split-v' : 'split-h',
					split_tree: nextTree,
					zoomedPane: null
				})
				persistLayoutState()
				const docInner = await getEnrichedSession({ fresh: true, skipProc: true })
				const resolvedNew = res.seat_id ? resolvePaneTarget(docInner, res.seat_id) : null
				return {
					docAfter: docInner,
					full: {
						workspace_id: wsId,
						tab_id: tabId,
						pane_id: resolvedNew?.pane_id || null,
						seat_id: res.seat_id || null,
						target: resolvedNew?.target || res.seat_id,
						anchor_seat_id: anchorSeatId || null,
						direction: dirInfo.canonical,
						split_tree: nextTree
					}
				}
			})
			const focusTarget = p.focus && p.session_id ? { sessionId: p.session_id, workspaceId: full.workspace_id, tabId: full.tab_id, paneId: full.seat_id } : null
			if (full.seat_id) {
				dagStore.ensurePaneDag(full.seat_id, {
					target: full.target,
					workspace_id: full.workspace_id,
					agent: p.name || p.program || 'sh',
					emit: true
				})
			}
			await publishSessionChange('pane_created', full, { focusTarget, prebuiltDoc: docAfter })
			return { ...full, dag_file: full.seat_id ? dagStore.dagFileFor(full.seat_id) : '' }
		}

		// ── Layout / Panel Sizing / Declarative Session State / Swap / Zoom / Focus ──
		if (method === 'session.ui.set') {
			if (p.sidebar_width !== undefined) {
				uiLayoutMeta.sidebar_width = Math.round(Math.max(180, Math.min(480, Number(p.sidebar_width) || 240)))
			}
			persistLayoutState()
			await publishSessionChange('ui_changed', { ...uiLayoutMeta })
			return { ok: true, ui: { ...uiLayoutMeta } }
		}

		if (method === 'session.tab.layout') {
			const doc = await getEnrichedSession()
			let wsId = p.workspace_id
			let tabId = p.tab_id
			if (p.target && (!wsId || !tabId)) {
				const r = resolvePaneTarget(doc, p.target)
				if (r) {
					wsId = r.workspace_id
					tabId = r.tab_id
				} else {
					const tm = resolveTabInDoc(doc, '', p.target, false)
					if (!tm) throw new Error(`unknown target: ${p.target}`)
					wsId = tm.ws.id
					tabId = tm.tab.id
				}
			}
			const tm = resolveTabInDoc(doc, wsId || '', tabId || '', false)
			if (tm) {
				wsId = tm.ws.id
				tabId = tm.tab.id
			}
			if (!wsId || !tabId) throw new Error('workspace_id and tab_id (or target) required')
			const seatIds = (tm?.tab?.panes || []).map((pn) => pn.seat_id).filter(Boolean)
			const paneCount = seatIds.length
			const key = `${wsId}:${tabId}`
			const prev = tabLayoutMeta.get(key) || {}
			const prevGrid = prev.grid_ratios || { col: 0.5, col_bottom: 0.5, row: 0.5 }
			const nextGrid = { ...prevGrid }
			if (p.grid_ratios && typeof p.grid_ratios === 'object') {
				if (p.grid_ratios.col !== undefined) nextGrid.col = clampSplitRatio(p.grid_ratios.col, 0.1, 0.9)
				if (p.grid_ratios.col_bottom !== undefined) nextGrid.col_bottom = clampSplitRatio(p.grid_ratios.col_bottom, 0.1, 0.9)
				if (p.grid_ratios.row !== undefined) nextGrid.row = clampSplitRatio(p.grid_ratios.row, 0.1, 0.9)
			}
			if (p.col !== undefined) nextGrid.col = clampSplitRatio(p.col, 0.1, 0.9)
			if (p.col_bottom !== undefined) nextGrid.col_bottom = clampSplitRatio(p.col_bottom, 0.1, 0.9)
			if (p.row !== undefined) nextGrid.row = clampSplitRatio(p.row, 0.1, 0.9)

			const fallbackAxis = (prev.layout || tm?.tab?.layout) === 'split-v' ? 'v' : 'h'
			let nextTree = normalizeSplitTree(prev.split_tree, seatIds, {
				fallbackAxis,
				legacyRatios: prev.ratios,
				legacyGridRatios: prev.grid_ratios
			})

			if (p.split_tree && typeof p.split_tree === 'object') {
				nextTree = normalizeSplitTree(p.split_tree, seatIds, { fallbackAxis })
			} else if (((p.split_id != null && p.split_id !== '') || Array.isArray(p.path)) && p.ratio != null) {
				const targetNode = Array.isArray(p.path) ? p.path : p.split_id
				const updated = setSplitRatioInTree(nextTree, targetNode, p.ratio)
				nextTree = updated.tree
			} else if (p.layout === 'split-h' || p.layout === 'split-v') {
				const targetAxis = p.layout === 'split-v' ? 'v' : 'h'
				nextTree = normalizeSplitTree(null, seatIds, {
					fallbackAxis: targetAxis,
					legacyRatios: p.ratios !== undefined ? normalizeRatios(p.ratios, paneCount) : undefined
				})
			} else if (p.col !== undefined || p.row !== undefined || (p.grid_ratios && typeof p.grid_ratios === 'object')) {
				if (nextTree?.type === 'split') {
					if (p.col !== undefined && nextTree.axis === 'h') {
						nextTree = setSplitRatioInTree(nextTree, 's', nextGrid.col).tree
					} else if (p.row !== undefined && nextTree.axis === 'v') {
						nextTree = setSplitRatioInTree(nextTree, 's', nextGrid.row).tree
					}
				}
			}

			const next = {
				...prev,
				layout: !nextTree || nextTree.type === 'leaf' ? 'single' : nextTree.axis === 'v' ? 'split-v' : 'split-h',
				...(p.ratios !== undefined ? { ratios: normalizeRatios(p.ratios, paneCount) } : {}),
				grid_ratios: nextGrid,
				split_tree: nextTree,
				...(p.zoomed_pane !== undefined ? { zoomedPane: p.zoomed_pane || null } : {})
			}
			tabLayoutMeta.set(key, next)
			persistLayoutState()
			await publishSessionChange('tab_layout_changed', { workspace_id: wsId, tab_id: tabId, ...next })
			return { workspace_id: wsId, tab_id: tabId, ...next }
		}

		if (method === 'session.pane.resize') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const ws = doc.workspaces.find((w) => w.id === r.workspace_id)
			const tab = ws?.tabs.find((t) => t.id === r.tab_id)
			const panes = tab?.panes || []
			const seatIds = panes.map((pn) => pn.seat_id).filter(Boolean)
			const key = `${r.workspace_id}:${r.tab_id}`
			const prevTab = tabLayoutMeta.get(key) || {}
			const prevGrid = { col: 0.5, col_bottom: 0.5, row: 0.5, ...(prevTab.grid_ratios || {}) }
			let nextTab = { ...prevTab, grid_ratios: { ...prevGrid } }

			const parseVal = (raw) => {
				if (raw === undefined || raw === null || raw === '') return null
				const s = String(raw).trim()
				const isPct = s.endsWith('%')
				const n = Number(isPct ? s.slice(0, -1) : s)
				if (!Number.isFinite(n)) return null
				return isPct || (n > 1 && n <= 100) ? n / 100 : n
			}

			const ratioVal = parseVal(p.ratio)
			const widthVal = parseVal(p.width)
			const heightVal = parseVal(p.height)
			const deltaVal = parseVal(p.delta)
			const amountVal = parseVal(p.amount)

			let treeResizeRes = { tree: prevTab.split_tree || null, changed: false, splitId: null, ratio: null }
			if (
				seatIds.length >= 2 &&
				(p.direction || (p.split_id != null && p.split_id !== '') || Array.isArray(p.path) || ratioVal !== null || widthVal !== null || heightVal !== null || deltaVal !== null || amountVal !== null)
			) {
				const fallbackAxis = (prevTab.layout || tab?.layout) === 'split-v' ? 'v' : 'h'
				const curTree = normalizeSplitTree(prevTab.split_tree, seatIds, {
					fallbackAxis,
					legacyRatios: prevTab.ratios,
					legacyGridRatios: prevTab.grid_ratios
				})
				treeResizeRes = resizePaneInTree(curTree, r.seat_id, {
					splitId: p.split_id,
					path: Array.isArray(p.path) ? p.path : undefined,
					direction: p.direction,
					amount: amountVal ?? undefined,
					ratio: ratioVal,
					width: widthVal,
					height: heightVal,
					delta: deltaVal,
					axis: p.axis
				})
				nextTab.split_tree = treeResizeRes.tree
				if (treeResizeRes.tree?.type === 'split') {
					nextTab.layout = treeResizeRes.tree.axis === 'v' ? 'split-v' : 'split-h'
					if (seatIds.length === 2) {
						nextTab.ratios = [treeResizeRes.tree.ratio, Math.round((1 - treeResizeRes.tree.ratio) * 1000) / 1000]
						if (treeResizeRes.tree.axis === 'h') nextTab.grid_ratios.col = treeResizeRes.tree.ratio
						else nextTab.grid_ratios.row = treeResizeRes.tree.ratio
					}
				}
				tabLayoutMeta.set(key, nextTab)
			}

			const prevPane = paneLayoutMeta.get(r.seat_id) || {}
			const nextPane = { ...prevPane }
			if (p.lens === 'chat' || p.lens === 'terminal') {
				nextPane.lens = p.lens
			}
			const colsNum = p.cols !== undefined ? Math.max(10, Math.min(500, Math.floor(Number(p.cols)))) : null
			const rowsNum = p.rows !== undefined ? Math.max(4, Math.min(200, Math.floor(Number(p.rows)))) : null
			if (colsNum && Number.isFinite(colsNum)) nextPane.cols = colsNum
			if (rowsNum && Number.isFinite(rowsNum)) nextPane.rows = rowsNum
			if (Object.keys(nextPane).length > 0) {
				paneLayoutMeta.set(r.seat_id, nextPane)
			}
			if (colsNum || rowsNum) {
				const hub = getActiveSeatHub(r.seat_id)
				if (hub) {
					hub.sendPtyResize(colsNum || hub.currentCols || 120, rowsNum || hub.currentRows || 36, false)
				}
			}
			persistLayoutState()
			await publishSessionChange('pane_resized', {
				target: r.target,
				seat_id: r.seat_id,
				workspace_id: r.workspace_id,
				tab_id: r.tab_id,
				layout: nextTab,
				pane: nextPane
			})
			return {
				ok: true,
				target: r.target,
				seat_id: r.seat_id,
				changed: treeResizeRes.changed,
				split_id: treeResizeRes.splitId,
				ratio: treeResizeRes.ratio,
				layout: nextTab.layout || tab?.layout || (panes.length > 1 ? 'split-h' : 'single'),
				split_tree: nextTab.split_tree || null,
				ratios: nextTab.ratios || null,
				grid_ratios: nextTab.grid_ratios,
				lens: nextPane.lens || null,
				cols: nextPane.cols || null,
				rows: nextPane.rows || null
			}
		}

		if (method === 'session.state' || method === 'session.export') {
			const doc = await getEnrichedSession({ fresh: Boolean(p.fresh) })
			return {
				version: 1,
				rev: sessionRev,
				ui: { ...uiLayoutMeta },
				workspaces: (doc.workspaces || []).map((ws) => ({
					id: ws.id,
					name: ws.name || ws.id,
					cwd: ws.cwd || '',
					tabs: (ws.tabs || []).map((tab) => ({
						id: tab.id,
						target: `${ws.id}:${tab.id}`,
						name: tab.name || tab.id,
						layout: tab.layout || ((tab.panes || []).length > 1 ? 'split-h' : 'single'),
						split_tree: tab.split_tree || null,
						layout_rects: tab.split_tree ? layoutFromSplitTree(tab.split_tree) : null,
						ratios: tab.ratios || null,
						grid_ratios: tab.grid_ratios || { col: 0.5, col_bottom: 0.5, row: 0.5 },
						zoomed_pane: tab.zoomed_pane || null,
						panes: (tab.panes || []).map((pn) => ({
							id: pn.id,
							seat_id: pn.seat_id,
							target: `${ws.id}:${tab.id}:${pn.id}`,
							program: pn.live_program || pn.program || 'sh',
							cwd: pn.cwd || ws.cwd || '',
							lens: pn.lens || 'terminal',
							cols: pn.cols || null,
							rows: pn.rows || null,
							state: pn.agent_status?.state || 'idle'
						}))
					}))
				}))
			}
		}

		if (method === 'session.apply') {
			const spec = p.spec && typeof p.spec === 'object' ? p.spec : p
			if (!spec || !Array.isArray(spec.workspaces)) {
				throw new Error('session.apply requires { workspaces: [...] }')
			}
			if (spec.ui?.sidebar_width !== undefined) {
				uiLayoutMeta.sidebar_width = Math.round(Math.max(180, Math.min(480, Number(spec.ui.sidebar_width) || 240)))
			}
			const applied = { workspaces: [], tabs: 0, panes: 0 }
			let doc = await getEnrichedSession({ fresh: true })

			for (const wsSpec of spec.workspaces) {
				const wsName = String(wsSpec.name || wsSpec.id || 'workspace').trim()
				let wsObj =
					(doc.workspaces || []).find(
						(w) => (wsSpec.id && w.id === wsSpec.id) || (w.name || '').toLowerCase() === wsName.toLowerCase()
					) || null
				let createdWsFresh = false
				if (!wsObj) {
					const openedWs = await dispatch(
						'session.workspace.open',
						{
							name: wsName,
							cwd: wsSpec.cwd || undefined,
							program: wsSpec.tabs?.[0]?.panes?.[0]?.program || 'sh'
						},
						dispatchOpts
					)
					doc = await getEnrichedSession({ fresh: true })
					wsObj = (doc.workspaces || []).find((w) => w.id === openedWs.workspace_id)
					createdWsFresh = true
				}
				if (!wsObj) continue
				applied.workspaces.push({ id: wsObj.id, name: wsObj.name })

				const tabSpecs = Array.isArray(wsSpec.tabs) ? wsSpec.tabs : []
				for (let ti = 0; ti < tabSpecs.length; ti++) {
					const tSpec = tabSpecs[ti]
					const tName = String(tSpec.name || `tab-${ti + 1}`).trim()
					let tabObj =
						(wsObj.tabs || []).find(
							(t) => (tSpec.id && t.id === tSpec.id) || (t.name || '').toLowerCase() === tName.toLowerCase()
						) || null
					// Reuse the workspace's initial default tab for tab 0 when freshly created
					if (!tabObj && createdWsFresh && ti === 0 && wsObj.tabs?.[0]) {
						tabObj = wsObj.tabs[0]
						if (tabObj.name !== tName) {
							await dispatch(
								'session.tab.rename',
								{ workspace_id: wsObj.id, tab_id: tabObj.id, name: tName },
								dispatchOpts
							)
						}
					}
					const paneSpecs = Array.isArray(tSpec.panes) && tSpec.panes.length > 0 ? tSpec.panes : [{ program: 'sh' }]
					if (!tabObj) {
						const openedTab = await dispatch(
							'session.tab.open',
							{
								workspace_id: wsObj.id,
								name: tName,
								program: paneSpecs[0].program || 'sh',
								cwd: paneSpecs[0].cwd || wsSpec.cwd || undefined
							},
							dispatchOpts
						)
						doc = await getEnrichedSession({ fresh: true })
						wsObj = (doc.workspaces || []).find((w) => w.id === wsObj.id)
						tabObj = wsObj?.tabs?.find((t) => t.id === openedTab.tab_id) || null
					}
					if (!tabObj) continue
					applied.tabs += 1

					// Ensure declared split panes exist (infinite splits supported!)
					const targetCount = paneSpecs.length
					while ((tabObj.panes || []).length < targetCount) {
						const nextSpec = paneSpecs[(tabObj.panes || []).length] || { program: 'sh' }
						await dispatch(
							'session.pane.open',
							{
								workspace_id: wsObj.id,
								tab_id: tabObj.id,
								program: nextSpec.program || 'sh',
								cwd: nextSpec.cwd || wsSpec.cwd || undefined
							},
							dispatchOpts
						)
						doc = await getEnrichedSession({ fresh: true })
						wsObj = (doc.workspaces || []).find((w) => w.id === wsObj.id)
						tabObj = wsObj?.tabs?.find((t) => t.id === tabObj.id) || null
						if (!tabObj) break
					}
					if (!tabObj) continue

					// Apply layout + split_tree + ratios + grid_ratios + zoomed_pane
					const layoutKey = `${wsObj.id}:${tabObj.id}`
					const seatIds = (tabObj.panes || []).map((pn) => pn.seat_id).filter(Boolean)
					const desiredAxis = tSpec.layout === 'split-v' ? 'v' : 'h'
					const nextTree = normalizeSplitTree(tSpec.split_tree || tabLayoutMeta.get(layoutKey)?.split_tree, seatIds, {
						fallbackAxis: desiredAxis,
						legacyRatios: tSpec.ratios ? normalizeRatios(tSpec.ratios, seatIds.length) : undefined,
						legacyGridRatios: tSpec.grid_ratios
					})
					const nextMeta = {
						layout: !nextTree || nextTree.type === 'leaf' ? 'single' : nextTree.axis === 'v' ? 'split-v' : 'split-h',
						split_tree: nextTree,
						...(tSpec.ratios ? { ratios: normalizeRatios(tSpec.ratios, tabObj.panes.length) } : {}),
						grid_ratios: {
							col: clampSplitRatio(tSpec.grid_ratios?.col ?? (Array.isArray(tSpec.ratios) ? tSpec.ratios[0] : 0.5)),
							col_bottom: clampSplitRatio(tSpec.grid_ratios?.col_bottom ?? 0.5),
							row: clampSplitRatio(tSpec.grid_ratios?.row ?? 0.5)
						},
						zoomedPane: tSpec.zoomed_pane || null
					}
					tabLayoutMeta.set(layoutKey, nextMeta)

					// Apply per-pane lens, cols, rows, and optional startup command
					for (let pi = 0; pi < Math.min(paneSpecs.length, tabObj.panes.length); pi++) {
						const pSpec = paneSpecs[pi]
						const pn = tabObj.panes[pi]
						applied.panes += 1
						const pMeta = { ...(paneLayoutMeta.get(pn.seat_id) || {}) }
						if (pSpec.lens === 'chat' || pSpec.lens === 'terminal') pMeta.lens = pSpec.lens
						if (pSpec.cols) pMeta.cols = Math.max(10, Math.min(500, Math.floor(Number(pSpec.cols))))
						if (pSpec.rows) pMeta.rows = Math.max(4, Math.min(200, Math.floor(Number(pSpec.rows))))
						if (Object.keys(pMeta).length > 0) paneLayoutMeta.set(pn.seat_id, pMeta)
						if (pSpec.command) {
							await writeToSeatFast(pn.seat_id, Buffer.from(`${pSpec.command}\r`, 'utf8'), { runtimeDir })
						}
					}
				}
			}

			persistLayoutState()
			const finalDoc = await getEnrichedSession({ fresh: true })
			await publishSessionChange('session_applied', applied, { prebuiltDoc: finalDoc })
			return { ok: true, applied }
		}

		if (method === 'session.pane.swap') {
			const doc = loadSessionDoc()
			const a = resolvePaneTarget(doc, p.target)
			if (!a) throw new Error('swap requires a valid target pane')
			let b = p.other ? resolvePaneTarget(doc, p.other) : null
			if (!b && p.direction) {
				const wsA0 = doc.workspaces.find((w) => w.id === a.workspace_id)
				const tabA0 = wsA0?.tabs.find((t) => t.id === a.tab_id)
				const keyA0 = `${a.workspace_id}:${a.tab_id}`
				const prevMeta = tabLayoutMeta.get(keyA0) || {}
				const seatIds = (tabA0?.panes || []).map((pn) => pn.seat_id).filter(Boolean)
				const tree = normalizeSplitTree(prevMeta.split_tree, seatIds, {
					fallbackAxis: prevMeta.layout === 'split-v' ? 'v' : 'h',
					legacyRatios: prevMeta.ratios,
					legacyGridRatios: prevMeta.grid_ratios
				})
				const neighborSeat = findDirectionalNeighbor(tree, a.seat_id, p.direction)
				if (!neighborSeat) return { ok: true, changed: false, reason: 'no_neighbor', swapped: [] }
				b = resolvePaneTarget(doc, neighborSeat)
			}
			if (!b) throw new Error('swap requires two valid pane targets (or direction)')
			if (a.seat_id === b.seat_id) return { ok: true, changed: false, reason: 'same_pane', swapped: [] }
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
			if (a.workspace_id === b.workspace_id && a.tab_id === b.tab_id) {
				const key = `${a.workspace_id}:${a.tab_id}`
				const prevMeta = tabLayoutMeta.get(key) || {}
				const seatIds = (tabA.panes || []).map((pn) => pn.seat_id).filter(Boolean)
				const tree = normalizeSplitTree(prevMeta.split_tree, seatIds, {
					fallbackAxis: prevMeta.layout === 'split-v' ? 'v' : 'h',
					legacyRatios: prevMeta.ratios,
					legacyGridRatios: prevMeta.grid_ratios
				})
				tabLayoutMeta.set(key, { ...prevMeta, split_tree: swapLeavesInTree(tree, a.seat_id, b.seat_id) })
				persistLayoutState()
			}
			saveSessionDoc(doc)
			recordCurrentSessionMtime()
			await publishSessionChange('pane_swapped', { a: a.target, b: b.target })
			return { ok: true, changed: true, swapped: [a.target, b.target] }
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
			persistLayoutState()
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

		// ── Local Session Mutations (rename / move / close + last-workspace auto-respawn) ──
		if (LOCAL_DOC_MUTATIONS.has(method)) {
			const isClose =
				method === 'session.workspace.close' ||
				method === 'session.tab.close' ||
				method === 'session.pane.close'
			if (isClose) {
				const outcome = await withSpawnLock(async () => {
					const docBefore = loadSessionDoc()
					assertNoOtherViewersForClose(docBefore, method, p)
					const { wouldEmpty, lastCwd } = inspectLastWorkspaceClose(docBefore, method, p)
					if (!wouldEmpty) {
						return runLocalDocMutation(method, p, { allowLast: false })
					}
					// Closing the LAST workspace / tab / pane on this host:
					// - workspace close -> fresh blank workspace (with fresh tab + blank shell)
					// - tab close       -> fresh blank tab inside the SAME workspace
					// - pane close      -> fresh blank pane inside the SAME tab & workspace
					const effectiveCwd = String(lastCwd || '').trim() || os.homedir()
					const onlyWs = (docBefore.workspaces || [])[0] || null
					const onlyTab = onlyWs?.tabs?.[0] || null

					if (method === 'session.pane.close' && onlyWs && onlyTab) {
						const opened = await callDaemon(
							'session.pane.open',
							{
								workspace_id: onlyWs.id,
								tab_id: onlyTab.id,
								program: '',
								cwd: effectiveCwd
							},
							undefined,
							meshRemote
						)
						const newSeatId = opened?.seat_id || null
						const newPaneId = opened?.pane_id || null
						if (newSeatId) {
							await bindSpawnedSeatPid(newSeatId, opened?.pid)
							dagStore.ensurePaneDag(newSeatId, {
								target: `${onlyWs.id}:${onlyTab.id}:${newPaneId || newSeatId}`,
								workspace_id: onlyWs.id,
								agent: 'sh',
								emit: true
							})
						}
						// Now close the original pane cleanly (tab now has 2 panes -> removes old pane, keeps workspace & tab!)
						const { result, doc } = runLocalDocMutation(method, p, { allowLast: true })
						const nextFocus = {
							workspace_id: onlyWs.id,
							tab_id: onlyTab.id,
							seat_id: newSeatId
						}
						return {
							doc,
							result: {
								...result,
								respawned: true,
								respawned_workspace_id: onlyWs.id,
								respawned_tab_id: onlyTab.id,
								respawned_pane_id: newPaneId,
								respawned_seat_id: newSeatId,
								next_focus: nextFocus
							}
						}
					}

					if (method === 'session.tab.close' && onlyWs) {
						const opened = await callDaemon(
							'session.tab.open',
							{
								workspace_id: onlyWs.id,
								name: '1',
								program: '',
								cwd: effectiveCwd
							},
							undefined,
							meshRemote
						)
						const newTabId = opened?.tab_id || null
						const spawnedDoc = await getEnrichedSession({ fresh: true, skipProc: true })
						const wsNow = (spawnedDoc.workspaces || []).find((w) => w.id === onlyWs.id)
						const newTab = (wsNow?.tabs || []).find((t) => t.id === newTabId) || null
						const newPane = newTab?.panes?.[0] || null
						if (newPane?.seat_id) {
							await bindSpawnedSeatPid(newPane.seat_id, opened?.pid)
							dagStore.ensurePaneDag(newPane.seat_id, {
								target: `${onlyWs.id}:${newTab.id}:${newPane.id}`,
								workspace_id: onlyWs.id,
								agent: 'sh',
								emit: true
							})
						}
						// Now close the original tab cleanly (workspace now has 2 tabs -> removes old tab, keeps workspace!)
						const { result, doc } = runLocalDocMutation(method, p, { allowLast: true })
						const nextFocus = {
							workspace_id: onlyWs.id,
							tab_id: newTab?.id || newTabId,
							seat_id: newPane?.seat_id || null
						}
						return {
							doc,
							result: {
								...result,
								respawned: true,
								respawned_workspace_id: onlyWs.id,
								respawned_tab_id: newTab?.id || newTabId,
								respawned_seat_id: newPane?.seat_id || null,
								next_focus: nextFocus
							}
						}
					}

					const opened = await callDaemon(
						'session.workspace.open',
						{
							name: 'shell',
							cwd: effectiveCwd
						},
						undefined,
						meshRemote
					)
					let spawnedPid = opened?.pid
					const newWsId = opened?.workspace_id
					let spawnedDoc = await getEnrichedSession({ fresh: true, skipProc: true })
					let newWs = (spawnedDoc.workspaces || []).find((w) => w.id === newWsId)
					if (newWs && (!newWs.tabs || newWs.tabs.length === 0)) {
						const openedTab = await callDaemon(
							'session.tab.open',
							{
								workspace_id: newWsId,
								name: 'shell',
								program: 'sh',
								cwd: effectiveCwd
							},
							undefined,
							meshRemote
						)
						spawnedPid = openedTab?.pid
						spawnedDoc = await getEnrichedSession({ fresh: true, skipProc: true })
						newWs = (spawnedDoc.workspaces || []).find((w) => w.id === newWsId)
					}
					const newTab = newWs?.tabs?.[0] || null
					const newPane = newTab?.panes?.[0] || null
					if (newPane?.seat_id) {
						await bindSpawnedSeatPid(newPane.seat_id, spawnedPid)
						dagStore.ensurePaneDag(newPane.seat_id, {
							target: newWs && newTab ? `${newWs.id}:${newTab.id}:${newPane.id}` : newPane.seat_id,
							workspace_id: newWs?.id || '',
							agent: 'sh',
							emit: true
						})
					}
					// Now close the original workspace cleanly (doc now has 2 workspaces -> removes old one)
					const { result, doc } = runLocalDocMutation(method, p, { allowLast: true })
					const nextFocus =
						newWs
							? {
									workspace_id: newWs.id,
									tab_id: newTab?.id || null,
									seat_id: newPane?.seat_id || null
								}
							: result.next_focus || null
					return {
						doc,
						result: {
							...result,
							respawned: true,
							respawned_workspace_id: newWs?.id || null,
							respawned_tab_id: newTab?.id || null,
							respawned_seat_id: newPane?.seat_id || null,
							next_focus: nextFocus
						}
					}
				})
				const focusTarget =
					outcome.result?.next_focus && p.session_id
						? {
								sessionId: p.session_id,
								workspaceId: outcome.result.next_focus.workspace_id,
								tabId: outcome.result.next_focus.tab_id,
								paneId: outcome.result.next_focus.seat_id
							}
						: null
				await publishSessionChange(method.replace('session.', '').replace('.', '_'), outcome.result, {
					focusTarget,
					prebuiltDoc: outcome.doc
				})
				return outcome.result
			}
			const { result, doc } = runLocalDocMutation(method, p)
			await publishSessionChange(method.replace('session.', '').replace('.', '_'), result, {
				prebuiltDoc: doc
			})
			return result
		}

		function sliceLinesForRead(allLines, { lines: maxCount = 0, offset = null, all = false } = {}) {
			const total = allLines.length
			const hasOffset = offset !== null && offset !== undefined && offset !== '' && Number.isFinite(Number(offset))
			const lim = maxCount > 0 ? Math.max(1, Math.min(20000, Math.floor(Number(maxCount)))) : 0
			let sliced = allLines
			let truncated = false
			if (hasOffset) {
				const start = Math.max(0, Math.floor(Number(offset)))
				sliced = lim > 0 ? allLines.slice(start, start + lim) : allLines.slice(start)
				truncated = start + sliced.length < total
			} else if (!all && lim > 0 && total > lim) {
				sliced = allLines.slice(total - lim)
				truncated = true
			} else if (total > 20000) {
				sliced = allLines.slice(total - 20000)
				truncated = true
			}
			return { lines: sliced, total_lines: total, truncated }
		}

		async function readPaneFull(r, params = {}) {
			const validSources = new Set(['auto', 'visible', 'recent', 'recent_unwrapped', 'all', 'transcript'])
			const rawSource = String(params.source || '').trim().toLowerCase()
			const wantAll = params.all === true || params.all === '1' || params.all === 'true'
			const source = validSources.has(rawSource) ? rawSource : wantAll ? 'all' : 'auto'
			const format = String(params.format || 'text').trim().toLowerCase() === 'ansi' ? 'ansi' : 'text'
			const maxLines = params.lines !== undefined && params.lines !== null && params.lines !== ''
				? Math.max(1, Math.min(20000, Math.floor(Number(params.lines) || 0)))
				: 0
			const hasOffset =
				params.offset !== undefined &&
				params.offset !== null &&
				params.offset !== '' &&
				Number.isFinite(Number(params.offset))
			const offset = hasOffset ? Math.max(0, Math.floor(Number(params.offset))) : undefined
			const harvestAltScreen = params.harvest_alt_screen === true || params.harvest_alt_screen === '1'
			const program = r.live_program || r.program || 'shell'

			// 1. Prefer authoritative Rust daemon `session.pane.read` (full in-RAM scrollback, unwrapped, transcripts)
			let daemonRes = null
			try {
				const rpcParams = {
					seat_id: r.seat_id,
					target: r.target,
					source,
					format,
					all: wantAll || source === 'all',
					harvest_alt_screen: harvestAltScreen
				}
				if (maxLines > 0) rpcParams.lines = maxLines
				if (offset !== undefined) rpcParams.offset = offset
				const res = await callDaemon('session.pane.read', rpcParams, 5000)
				if (res && typeof res === 'object' && (Array.isArray(res.lines) || typeof res.text === 'string')) {
					daemonRes = res
				}
			} catch {
				/* fall back gracefully to warm screen_state + passive SeatHub ring buffer on older daemons */
			}

			// If daemon returned rich full-pane result, check if passive alt-screen history has even more context
			if (daemonRes) {
				const daemonLines = Array.isArray(daemonRes.lines)
					? daemonRes.lines
					: String(daemonRes.text || '').split('\n')
				const viewportRows = Number(daemonRes.viewport_rows) || daemonLines.length
				const totalLines = Number(daemonRes.total_lines) || daemonLines.length
				const isAlt = Boolean(daemonRes.alt_screen)
				const passive =
					format === 'text' && source !== 'visible' && isAlt && totalLines <= viewportRows
						? readSeatPassiveHistory(r.seat_id, { all: true })
						: null
				if (passive && passive.total_lines > totalLines) {
					const merged = mergeVisibleOntoHistory(passive.lines, daemonLines)
					const paged = sliceLinesForRead(merged, {
						lines: maxLines,
						offset,
						all: wantAll || source === 'all' || (source === 'auto' && maxLines === 0)
					})
					return {
						target: r.target,
						address: r.address || r.target,
						seat_id: r.seat_id,
						program,
						harness: program,
						source,
						resolved_source: 'alt_screen_passive',
						format: 'text',
						alt_screen: true,
						total_lines: paged.total_lines,
						scrollback_lines: Math.max(0, paged.total_lines - viewportRows),
						viewport_rows: viewportRows,
						truncated: paged.truncated,
						lines: paged.lines,
						text: paged.lines.join('\n')
					}
				}
				return {
					target: r.target,
					address: r.address || r.target,
					seat_id: r.seat_id,
					program: daemonRes.program || program,
					harness: daemonRes.program || program,
					source: daemonRes.source || source,
					resolved_source: daemonRes.resolved_source || (source === 'visible' ? 'visible' : 'scrollback'),
					format: daemonRes.format || format,
					alt_screen: isAlt,
					total_lines: totalLines,
					scrollback_lines:
						Number.isFinite(Number(daemonRes.scrollback_lines))
							? Number(daemonRes.scrollback_lines)
							: Math.max(0, totalLines - viewportRows),
					viewport_rows: viewportRows,
					truncated: Boolean(daemonRes.truncated),
					lines: daemonLines,
					text: typeof daemonRes.text === 'string' ? daemonRes.text : daemonLines.join('\n')
				}
			}

			// 2. Fallback: combine warm screen_state viewport + SeatHub passive history ring buffer
			const visibleRaw = await readSeatScreenLines(r.seat_id, { runtimeDir })
			const viewportRows = visibleRaw.length
			const visible = visibleRaw.slice()
			while (visible.length > 0 && visible[visible.length - 1] === '') visible.pop()

			const passive = source === 'visible' ? null : readSeatPassiveHistory(r.seat_id, { all: true })
			let fullLines = visible
			let resolvedSource = 'visible'
			if (passive && passive.total_lines > 0 && source !== 'visible') {
				fullLines = mergeVisibleOntoHistory(passive.lines, visible)
				resolvedSource = passive.alt_screen ? 'alt_screen_passive' : 'scrollback'
			}
			const paged = sliceLinesForRead(fullLines, {
				lines: maxLines,
				offset,
				all: wantAll || source === 'all' || (source === 'auto' && maxLines === 0)
			})
			return {
				target: r.target,
				address: r.address || r.target,
				seat_id: r.seat_id,
				program,
				harness: program,
				source,
				resolved_source: resolvedSource,
				format: 'text',
				alt_screen: Boolean(passive?.alt_screen),
				total_lines: paged.total_lines,
				scrollback_lines: Math.max(0, paged.total_lines - viewportRows),
				viewport_rows: viewportRows,
				truncated: paged.truncated,
				lines: paged.lines,
				text: paged.lines.join('\n')
			}
		}

		// ── Pane I/O, Signals, Cross-Agent Messaging & Wait ────────────────────
		if (method === 'session.pane.read') {
			const doc = await getEnrichedSession()
			const caller = resolveCallerSeat(doc, p)
			const rawTarget = p.target || p.seat_id
			let r = resolvePaneTarget(doc, rawTarget)
			if (!r && rawTarget) {
				r = resolveSmartAgentTarget(doc, rawTarget, {
					callerSeatId: caller?.seat_id || null,
					agentStatus,
					machine: selfMachineName(),
					allowSelf: true
				}).resolved
			}
			if (!r) throw new Error(`unknown pane target: ${rawTarget}`)
			return readPaneFull(r, p)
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
			const opened = await dispatch(
				'session.pane.open',
				{
					workspace_id: r.workspace_id,
					tab_id: r.tab_id,
					program: p.program || r.program || 'sh',
					cwd: p.cwd || r.cwd || undefined
				},
				dispatchOpts
			)
			await dispatch('session.pane.close', { target: r.seat_id, force: true }, dispatchOpts)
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
			const res = await writeToSeatWithRecovery(r, Buffer.from(out, 'utf8'), doc)
			return { target: r.target, seat_id: r.seat_id, ...res }
		}

		if (method === 'session.pane.send_keys') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const keys = Array.isArray(p.keys) ? p.keys : [p.key || p.keys].filter(Boolean)
			const buf = Buffer.concat(keys.map(encodeKeyName))
			const res = await writeToSeatWithRecovery(r, buf, doc)
			return { target: r.target, seat_id: r.seat_id, keys, ...res }
		}

		if (method === 'session.pane.run') {
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const cmd = String(p.command || '')
			const res = await writeToSeatWithRecovery(r, Buffer.from(`${cmd}\r`, 'utf8'), doc)
			return { target: r.target, seat_id: r.seat_id, ...res }
		}

		// ── First-Class Zero-ID Multi-Agent Discovery & Messaging (`agent.*`) ───
		if (method === 'agent.list' || method === 'agent.roster') {
			const doc = await getEnrichedSession({ fresh: Boolean(p.fresh) })
			const caller = resolveCallerSeat(doc, p)
			const all = buildAgentRoster(doc, {
				callerSeatId: caller?.seat_id || null,
				agentStatus,
				getInbox,
				getSeatPid,
				machine: selfMachineName(),
				machineCode: mesh?.identity?.()?.code || null
			})
			let agents = p.include_shells ? all : all.filter((x) => x.is_agent)
			if (p.peers_only && caller) {
				agents = agents.filter((x) => x.seat_id !== caller.seat_id)
			}
			const selfCode = mesh?.identity?.()?.code || null
			const machineReport = [{ name: selfMachineName() || 'local', code: selfCode, kind: 'self', ok: true, count: agents.length }]
			// `lattice agents --mesh`: merge rosters from every reachable machine (tunnels + relay peers)
			if ((p.mesh || p.all_machines) && mesh && !p._hops && !meshRemote) {
				const remotes = mesh.listMachines?.() || []
				const subs = await Promise.all(
					remotes.map(async (m) => {
						try {
							const r = await mesh.forward(m, 'agent.list', { include_shells: Boolean(p.include_shells), _hops: 1 }, { timeoutMs: 5_000 })
							return { m, r }
						} catch (err) {
							return { m, err }
						}
					})
				)
				for (const { m, r, err } of subs) {
					if (err) {
						machineReport.push({ name: m.name, code: m.code || null, kind: m.kind, ok: false, count: 0, error: err?.message || String(err) })
						continue
					}
					const mPrefix = m.code || m.name
					const items = (Array.isArray(r?.agents) ? r.agents : []).map((x) => ({
						...x,
						machine: m.name,
						machine_code: m.code || x.machine_code || null,
						address: formatAddress(mPrefix, x.target),
						host_address: formatAddress(m.name, x.target),
						is_self: false
					}))
					agents = agents.concat(items)
					machineReport.push({ name: m.name, code: m.code || null, kind: m.kind, ok: true, count: items.length })
				}
			}
			return {
				rev: sessionRev,
				machine: mesh?.identity?.() || null,
				self: caller
					? all.find((x) => x.seat_id === caller.seat_id) || caller
					: null,
				agents,
				panes: all,
				machines: machineReport,
				peer_count: agents.filter((x) => x.is_agent && !x.is_self).length
			}
		}

		if (method === 'agent.resolve') {
			const doc = await getEnrichedSession()
			const res = resolveSmartAgentTarget(doc, p.target || p.query || '', {
				agentStatus,
				allowSelf: true,
				machine: selfMachineName()
			})
			if (!res.resolved) return { resolved: null, ambiguous: Boolean(res.ambiguous), error: res.error || 'no match' }
			return { resolved: res.resolved }
		}

		if (method === 'mesh.identity') {
			return mesh?.identity?.() || null
		}

		if (method === 'mesh.peers' || method === 'machines.mesh') {
			return {
				self: mesh?.identity?.() || null,
				machines: mesh?.describe?.() || []
			}
		}

		if (method === 'agent.whoami') {
			const doc = await getEnrichedSession({ fresh: Boolean(p.fresh) })
			const caller = resolveCallerSeat(doc, p)
			const all = buildAgentRoster(doc, {
				callerSeatId: caller?.seat_id || null,
				agentStatus,
				getInbox,
				getSeatPid,
				machine: selfMachineName()
			})
			const self = caller ? all.find((x) => x.seat_id === caller.seat_id) || caller : null
			const peers = all.filter((x) => x.is_agent && (!caller || x.seat_id !== caller.seat_id))
			const lastSender = caller ? lastSenderBySeat.get(caller.seat_id) || null : null
			return {
				rev: sessionRev,
				machine: mesh?.identity?.() || null,
				in_lattice_pane: Boolean(self),
				self,
				peers,
				last_sender: lastSender,
				inbox_count: self ? self.inbox_count : 0
			}
		}

		if (method === 'agent.find') {
			const doc = await getEnrichedSession({ fresh: Boolean(p.fresh) })
			const caller = resolveCallerSeat(doc, p)
			const all = buildAgentRoster(doc, {
				callerSeatId: caller?.seat_id || null,
				agentStatus,
				getInbox,
				getSeatPid,
				machine: selfMachineName()
			})
			const q = String(p.query || p.target || p.harness || '').trim().replace(/^@+/, '')
			let matches = p.include_self ? all : all.filter((x) => !caller || x.seat_id !== caller.seat_id)
			if (p.workspace) {
				const w = String(p.workspace).toLowerCase()
				matches = matches.filter((x) => x.workspace_id.toLowerCase() === w || x.workspace_name.toLowerCase() === w)
			}
			if (p.state) {
				const s = String(p.state).toLowerCase()
				matches = matches.filter((x) => x.state.toLowerCase() === s)
			}
			if (q && q.toLowerCase() !== 'all' && q.toLowerCase() !== '*') {
				const lower = q.toLowerCase()
				if (lower === 'other' || lower === 'peer') {
					matches = matches.filter((x) => x.is_agent)
				} else {
					matches = matches
						.map((x) => ({ item: x, score: fuzzyScorePane(x, q) }))
						.filter((x) => x.score >= 360)
						.sort((a, b) => {
							if (b.score !== a.score) return b.score - a.score
							if (a.item.is_agent !== b.item.is_agent) return a.item.is_agent ? -1 : 1
							return 0
						})
						.map((x) => ({ ...x.item, match_score: x.score }))
				}
			} else if (!p.include_shells) {
				matches = matches.filter((x) => x.is_agent)
			}
			return { rev: sessionRev, self: caller?.target || null, count: matches.length, matches }
		}

		if (method === 'agent.open' || method === 'agent.spawn') {
			const prog = normalizeHarnessAlias(p.harness || p.program || 'opencode') || String(p.harness || p.program || 'opencode')
			const customLabel = String(p.label || p.name || '').trim()
			const docBefore = await getEnrichedSession()
			const caller = resolveCallerSeat(docBefore, p)
			// Idempotent `--reuse`: if an agent with this exact label is already live, rebind & return in <2ms!
			if (p.reuse && customLabel) {
				const flat = listFlatPanes(docBefore)
				const existing = flat.find(
					(pn) => (pn.name || '').toLowerCase() === customLabel.toLowerCase() || (pn.tab_name || '').toLowerCase() === customLabel.toLowerCase()
				)
				if (existing) {
					const dagMeta = { target: existing.target, workspace_id: existing.workspace_id, agent: existing.name || customLabel }
					dagStore.ensurePaneDag(existing.seat_id, dagMeta)
					if (p.template || p.dag_template) {
						dagStore.loadTemplate(existing.seat_id, p.template || p.dag_template, { meta: dagMeta })
					}
					return {
						workspace_id: existing.workspace_id,
						tab_id: existing.tab_id,
						pane_id: existing.pane_id,
						seat_id: existing.seat_id,
						target: existing.target,
						label: existing.name || customLabel,
						program: existing.live_program || existing.program,
						dag_file: dagStore.dagFileFor(existing.seat_id),
						reused: true,
						ready: true,
						spinup_ms: 0
					}
				}
			}
			let targetWsRef = String(p.workspace_id || p.workspace || '').trim()
			let resolvedCwd = String(p.cwd || '').trim()
			if (!resolvedCwd && caller?.cwd && caller.cwd !== '/') {
				resolvedCwd = caller.cwd
			}
			if (!resolvedCwd && p._caller_cwd && p._caller_cwd !== '/' && p._caller_cwd !== os.homedir()) {
				resolvedCwd = String(p._caller_cwd).trim()
			}
			if (!targetWsRef && caller?.workspace_id) {
				// Default sub-agent to the calling controller's workspace!
				targetWsRef = caller.workspace_id
			}
			if (!targetWsRef && resolvedCwd && resolvedCwd !== '/' && resolvedCwd !== os.homedir()) {
				const cwdWs = (docBefore.workspaces || []).find(
					(w) => w.cwd && w.cwd !== '/' && (resolvedCwd === w.cwd || resolvedCwd.startsWith(`${w.cwd}/`))
				)
				if (cwdWs) targetWsRef = cwdWs.id
			}
			let opened
			if (targetWsRef && !resolveWorkspaceInDoc(docBefore, targetWsRef, false)) {
				// Auto-create named workspace if it does not exist yet
				opened = await dispatch(
					'session.workspace.open',
					{
						name: targetWsRef,
						program: prog,
						tab_name: customLabel || prog,
						label: customLabel,
						cwd: resolvedCwd || os.homedir(),
						focus: Boolean(p.focus),
						session_id: p.session_id
					},
					dispatchOpts
				)
			} else {
				opened = await dispatch(
					'session.tab.open',
					{
						workspace_id: targetWsRef || undefined,
						name: customLabel || prog,
						program: prog,
						cwd: resolvedCwd || undefined,
						focus: Boolean(p.focus),
						session_id: p.session_id
					},
					dispatchOpts
				)
				// Persist custom label as permanent searchable pane.name so `lattice agents`,
				// `lattice find <partial>`, and `lattice ask <partial>` match it immediately!
				if (opened?.seat_id && customLabel && customLabel.toLowerCase() !== prog.toLowerCase()) {
					paneLayoutMeta.set(opened.seat_id, { ...(paneLayoutMeta.get(opened.seat_id) || {}), name: customLabel })
					persistLayoutState()
					const refreshed = await getEnrichedSession({ fresh: true, skipProc: true })
					await publishSessionChange('pane_renamed', { seat_id: opened.seat_id, target: opened.target, name: customLabel }, { prebuiltDoc: refreshed })
				}
			}
			let dagSummary = null
			if (opened?.seat_id) {
				const dagMeta = {
					target: opened.target,
					workspace_id: opened.workspace_id,
					agent: customLabel || prog,
					emit: true
				}
				dagStore.ensurePaneDag(opened.seat_id, dagMeta)
				if (p.template || p.dag_template) {
					dagSummary = dagStore.loadTemplate(opened.seat_id, p.template || p.dag_template, { meta: dagMeta })
				}
			}
			if (p.wait_ready && opened?.seat_id) {
				const ready = await waitSeat(opened.seat_id, {
					idle: true,
					bootReady: true,
					program: prog,
					timeoutMs: Number(p.timeout_ms) || 25000
				})
				return {
					...opened,
					label: customLabel || '',
					program: prog,
					dag_file: dagStore.dagFileFor(opened.seat_id),
					...(dagSummary ? { dag: dagSummary } : {}),
					ready: ready.ok,
					spinup_ms: ready.duration_ms,
					status: ready.status
				}
			}
			return {
				...opened,
				label: customLabel || '',
				program: prog,
				dag_file: opened?.seat_id ? dagStore.dagFileFor(opened.seat_id) : '',
				...(dagSummary ? { dag: dagSummary } : {})
			}
		}

		if (method === 'agent.reply' || method === 'session.pane.reply') {
			const doc = await getEnrichedSession()
			const caller = resolveCallerSeat(doc, p)
			const remoteFrom = remoteFromParams(p, caller)
			const msg = String(p.message || '').trim()
			if (!msg) throw new Error('reply message is required')
			const explicitTo = String(p.target || p.to || '').trim()
			const last = caller ? lastSenderBySeat.get(caller.seat_id) || null : null

			// Recipient on another machine: explicit `--to m:w:t:p` / `x@m`, or the last sender was remote.
			// Inbound remote mesh peers MUST NOT pivot laterally or enumerate known machines!
			let localExplicitTo = explicitTo
			let remoteRoute = null
			if (meshRemote) {
				if (explicitTo) {
					const parsedAddr = parseAddress(explicitTo)
					if (parsedAddr.explicit && parsedAddr.machine) {
						const mLower = parsedAddr.machine.toLowerCase()
						const selfIdent = mesh?.identity?.()
						const isSelfRef =
							LOCAL_MACHINE_ALIASES.has(mLower) ||
							(selfIdent &&
								[selfIdent.name, selfIdent.code, selfIdent.machine_id, selfIdent.id]
									.filter(Boolean)
									.some((k) => String(k).trim().toLowerCase() === mLower))
						if (!isSelfRef) {
							const err = new Error('Remote peers cannot pivot via agent.reply target machine')
							err.status = 403
							err.code = 'FORBIDDEN_REMOTE_PIVOT'
							throw err
						}
						localExplicitTo = parsedAddr.rest
					}
				} else if (last?.remote) {
					const err = new Error('Remote peers cannot pivot via agent.reply to another machine')
					err.status = 403
					err.code = 'FORBIDDEN_REMOTE_PIVOT'
					throw err
				}
			} else {
				if (explicitTo) {
					const ref = await resolveMachineRef(explicitTo, doc)
					if (ref && !ref.self) {
						const key = last?.remote && last.address === ref.address ? last.key : null
						remoteRoute = { match: ref.match, rest: ref.rest, address: ref.address, key }
					} else if (ref?.self) {
						localExplicitTo = ref.rest
					}
				} else if (last?.remote) {
					const match =
						(last.remote.machine_id && mesh?.resolveMachine(last.remote.machine_id)) ||
						(last.remote.name && mesh?.resolveMachine(last.remote.name)) ||
						null
					if (!match || match.kind === 'self') {
						throw new Error(`last sender ${last.address} is on a machine that is no longer connected`)
					}
					remoteRoute = { match, rest: last.seat_id, address: last.address, key: last.key }
				}
				if (remoteRoute) {
					// 1. A relayed `lattice ask` from that machine is waiting on this pane → wake it in <1ms
					const woken = caller && remoteRoute.key ? wakeReplyWaiters(caller.seat_id, remoteRoute.key, msg) : 0
					if (woken > 0) {
						return { ok: true, target: remoteRoute.address, address: remoteRoute.address, woken_waiters: woken, via: 'reply_bus' }
					}
					// 2. Async conversation → deliver into the remote pane as a reply
					const delivered = await forwardRemote(
						remoteRoute.match,
						'session.pane.tell',
						{
							message: msg,
							_reply: true,
							raw: Boolean(p.raw),
							submit: p.submit !== false,
							no_header: p.no_header === true,
							_from: remoteFrom || undefined,
							_hops: p._hops
						},
						{ rest: remoteRoute.rest, caller }
					)
					return {
						ok: true,
						target: remoteRoute.address,
						address: remoteRoute.address,
						seat_id: delivered?.seat_id || null,
						woken_waiters: 0,
						via: 'mesh',
						delivered
					}
				}
			}

			let recipient = null
			if (localExplicitTo) {
				recipient = resolveTargetOrThrow(doc, localExplicitTo, caller?.seat_id || null)
			} else if (last && !last.remote) {
				recipient = resolvePaneTarget(doc, last.seat_id)
			} else {
				// If only one pending waiter exists globally (e.g. external CLI caller), wake it
				if (caller && pendingReplyWaiters.has(caller.seat_id)) {
					const woken = wakeReplyWaiters(caller.seat_id, null, msg)
					if (woken > 0) {
						return { ok: true, woken_waiters: woken, from: caller.target, message: msg, via: 'reply_bus' }
					}
				}
				throw new Error('no recent sender to reply to — specify --to <agent-or-target>')
			}
			if (!recipient) throw new Error('reply target is no longer open')

			// 1. Always wake any synchronous `lattice ask` waiter in <1ms!
			const woken = caller ? wakeReplyWaiters(caller.seat_id, recipient.seat_id, msg) : 0
			const entry = {
				id: `reply-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
				kind: 'reply',
				from: caller
					? `${caller.live_program || caller.program} (${caller.target})`
					: remoteFrom
						? `${remoteFrom.harness || 'agent'} (${remoteFrom.address})`
						: p.from || 'agent',
				from_seat_id: caller?.seat_id || remoteFrom?.seat_id || null,
				from_target: caller?.target || remoteFrom?.address || null,
				to: recipient.target,
				seat_id: recipient.seat_id,
				message: msg,
				ts: new Date().toISOString()
			}
			if (caller || remoteFrom) {
				lastSenderBySeat.set(recipient.seat_id, senderEntryFor(caller, remoteFrom))
			}
			onInboxMessage?.(recipient.seat_id, entry)
			emitBusEvent({ kind: 'agent_reply', ...entry })

			// 2. If nobody was synchronously waiting in `ask` (async `tell` conversation), inject into recipient's PTY!
			let delivered = null
			if (woken === 0 && p.deliver_pty !== false) {
				const recipProg = (recipient.live_program || recipient.program || 'sh').toLowerCase()
				const isShell = ['sh', 'bash', 'zsh', 'fish', 'dash'].includes(recipProg)
				const senderTag = describeSender(caller, remoteFrom)
				const header = !isShell && senderTag && p.no_header !== true ? `[reply from ${senderTag}]: ` : ''
				delivered = await tellSeat(recipient.seat_id, `${header}${msg}`, {
					raw: Boolean(p.raw),
					submit: p.submit !== false,
					settleMs: isShell ? 0 : 40,
					isShell
				})
			}
			return {
				ok: true,
				target: recipient.target,
				address: recipient.address || recipient.target,
				seat_id: recipient.seat_id,
				woken_waiters: woken,
				via: woken > 0 ? 'reply_bus' : delivered?.via || 'inbox',
				entry
			}
		}

		if (method === 'session.pane.tell' || method === 'agent.tell') {
			const doc = await getEnrichedSession()
			const caller = resolveCallerSeat(doc, p)
			const remoteFrom = remoteFromParams(p, caller)
			const r = resolveTargetOrThrow(doc, p.target || p.seat_id, caller?.seat_id || null, {
				allowSelf: Boolean(p.allow_self)
			})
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
			const targetProg = (r.live_program || r.program || 'sh').toLowerCase()
			const isShell = ['sh', 'bash', 'zsh', 'fish', 'dash'].includes(targetProg)
			const rawMsg = String(p.message || '')
			// For async `tell` between coding harnesses, optionally include a tiny sender tag so
			// the recipient immediately knows who sent it and can answer in 1 shot via `lattice reply`!
			const shouldAddHeader =
				!isShell &&
				!p.raw &&
				p.no_header !== true &&
				p._from_ask !== true &&
				Boolean(caller || remoteFrom) &&
				!rawMsg.startsWith('[')
			const callerTag = describeSender(caller, remoteFrom)
			const wireMsg = shouldAddHeader
				? p._reply === true
					? `[reply from ${callerTag}]: ${rawMsg}`
					: `[from ${callerTag} — reply via: lattice reply "<msg>"]: ${rawMsg}`
				: rawMsg

			const delivery = await tellSeat(r.seat_id, wireMsg, {
				raw: Boolean(p.raw),
				submit: p.submit !== false,
				settleMs: p.settle_ms !== undefined ? Number(p.settle_ms) : isShell ? 0 : 140,
				isShell
			})
			const fromLabel =
				p.from ||
				(caller
					? `${caller.live_program || caller.program} (${caller.target})`
					: remoteFrom
						? `${remoteFrom.harness || 'agent'} (${remoteFrom.address})`
						: 'agent')
			const entry = {
				id: `msg-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
				kind: p._reply === true ? 'reply' : undefined,
				from: fromLabel,
				from_seat_id: caller?.seat_id || remoteFrom?.seat_id || null,
				from_target: caller?.target || remoteFrom?.address || null,
				from_machine: remoteFrom?.machine || null,
				to: r.target,
				to_address: r.address || r.target,
				seat_id: r.seat_id,
				message: rawMsg,
				metadata: p.metadata || null,
				ts: new Date().toISOString()
			}
			if ((caller && caller.seat_id !== r.seat_id) || remoteFrom) {
				lastSenderBySeat.set(r.seat_id, senderEntryFor(caller, remoteFrom))
			}
			onInboxMessage?.(r.seat_id, entry)
			emitBusEvent({ kind: 'pane_inbox', ...entry })
			return {
				ok: true,
				target: r.target,
				address: r.address || r.target,
				seat_id: r.seat_id,
				harness: targetProg,
				tab_name: r.tab_name,
				delivered: delivery,
				entry
			}
		}

		if (method === 'session.pane.wait' || method === 'agent.wait') {
			const doc = await getEnrichedSession()
			const caller = resolveCallerSeat(doc, p)
			const r = resolveTargetOrThrow(doc, p.target || p.seat_id, caller?.seat_id || null, {
				allowSelf: true
			})
			const res = await waitSeat(r.seat_id, {
				match: p.match || '',
				regex: p.regex || '',
				idle: Boolean(p.idle) || (!p.match && !p.regex && !p.until),
				until: p.until || '',
				includeExisting: Boolean(p.include_existing),
				timeoutMs: p.timeout_ms || 120000,
				settleMs: p.settle_ms || 800,
				program: r.live_program || r.program || 'sh',
				callerSeatId: caller?.seat_id || remoteSenderKey(remoteFromParams(p, caller))
			})
			return { target: r.target, address: r.address || r.target, seat_id: r.seat_id, harness: r.live_program || r.program, ...res }
		}

		if (method === 'session.pane.ask' || method === 'agent.ask') {
			const doc = await getEnrichedSession()
			const caller = resolveCallerSeat(doc, p)
			const r = resolveTargetOrThrow(doc, p.target || p.seat_id, caller?.seat_id || null, {
				allowSelf: Boolean(p.allow_self)
			})
			const targetProg = (r.live_program || r.program || 'sh').toLowerCase()
			// Snapshot screen BEFORE sending so we can extract a clean, noise-free reply diff!
			const beforeLines = await readSeatScreenLines(r.seat_id, { runtimeDir }).catch(() => [])
			// Subscribe BEFORE writing so zero response bytes or <1ms direct replies are ever missed!
			const waitPromise = waitSeat(r.seat_id, {
				match: p.match || '',
				regex: p.regex || '',
				idle: !p.match && !p.regex && !p.until,
				until: p.until || '',
				timeoutMs: p.timeout_ms || 120000,
				settleMs: p.settle_ms || 800,
				program: targetProg,
				beforeLines,
				sentMessage: String(p.message || ''),
				// Remote askers are keyed `<machine_id>/<seat_id>` so their `lattice reply` wakes this wait
				callerSeatId: caller?.seat_id || remoteSenderKey(remoteFromParams(p, caller))
			})
			const remoteAsker = remoteFromParams(p, caller)
			const sent = await dispatch(
				'session.pane.tell',
				{
					target: r.seat_id,
					message: p.message,
					from:
						p.from ||
						(caller
							? `${caller.live_program || caller.program} (${caller.target})`
							: remoteAsker
								? `${remoteAsker.harness || 'agent'} (${remoteAsker.address})`
								: 'agent'),
					_caller_seat_id: caller?.seat_id || undefined,
					_from: remoteAsker || undefined,
					_from_ask: true,
					raw: Boolean(p.raw),
					submit: true,
					if_state: p.if_state,
					expect: p.expect
				},
				dispatchOpts
			)
			const awaited = await waitPromise
			return {
				target: r.target,
				address: r.address || r.target,
				seat_id: r.seat_id,
				matched_label: r.name || r.tab_name || targetProg,
				resolved_from: String(p.target || p.seat_id || ''),
				harness: targetProg,
				tab_name: r.tab_name,
				workspace_name: r.workspace_name,
				sent,
				...awaited
			}
		}

		if (method === 'agent.read') {
			const doc = await getEnrichedSession()
			const caller = resolveCallerSeat(doc, p)
			const r = resolveTargetOrThrow(doc, p.target || p.seat_id, caller?.seat_id || null, { allowSelf: true })
			return readPaneFull(r, p)
		}

		if (method === 'session.pane.broadcast' || method === 'agent.broadcast') {
			const doc = await getEnrichedSession()
			const caller = resolveCallerSeat(doc, p)
			let targets = []
			if (Array.isArray(p.targets) && p.targets.length > 0) {
				for (const t of p.targets) {
					const r = resolveSmartAgentTarget(doc, t, { callerSeatId: caller?.seat_id || null, agentStatus, machine: selfMachineName() }).resolved
					if (r) targets.push(r)
				}
			} else if (p.workspace === 'all' || p.workspace === 'peers' || p.peers_only) {
				const roster = buildAgentRoster(doc, { callerSeatId: caller?.seat_id || null, agentStatus, machine: selfMachineName() })
				targets = roster.filter((x) => x.is_agent && (!caller || x.seat_id !== caller.seat_id))
			} else if (p.workspace) {
				const w = String(p.workspace).toLowerCase()
				for (const ws of doc.workspaces || []) {
					if (ws.id.toLowerCase() !== w && (ws.name || '').toLowerCase() !== w) continue
					for (const tab of ws.tabs || []) {
						for (const pn of tab.panes || []) {
							if (caller && pn.seat_id === caller.seat_id && !p.include_self) continue
							const r = resolvePaneTarget(doc, pn.seat_id)
							if (r) targets.push(r)
						}
					}
				}
			} else {
				throw new Error('broadcast requires workspace, peers, or targets[]')
			}
			const deliveries = await Promise.all(
				targets.map(async (r) => {
					const res = await dispatch(
						'session.pane.tell',
						{
							target: r.seat_id,
							message: p.message,
							from: p.from || (caller ? `${caller.live_program || caller.program} (${caller.target})` : 'broadcast'),
							_caller_seat_id: caller?.seat_id || undefined,
							raw: Boolean(p.raw),
							no_header: p.no_header,
							submit: p.submit !== false
						},
						dispatchOpts
					)
					return { target: r.target, seat_id: r.seat_id, ...res.delivered }
				})
			)
			return { count: deliveries.length, deliveries }
		}

		if (method === 'session.pane.inbox' || method === 'agent.inbox') {
			const doc = await getEnrichedSession()
			const caller = resolveCallerSeat(doc, p)
			const targetArg = p.target || (method === 'agent.inbox' && caller ? caller.seat_id : null)
			if (targetArg) {
				const r = resolveTargetOrThrow(doc, targetArg, caller?.seat_id || null, { allowSelf: true })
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
			if (meshRemote && Array.isArray(p.file_paths) && p.file_paths.length > 0) {
				const err = new Error(
					'session.pane.attach does not allow local file_paths from remote mesh peers; stage files via /api/attachments/upload/* or files[]'
				)
				err.status = 403
				err.code = 'FORBIDDEN_REMOTE_FILE_PATHS'
				throw err
			}
			const doc = await getEnrichedSession()
			const r = resolvePaneTarget(doc, p.target || p.seat_id)
			if (!r) throw new Error(`unknown pane target: ${p.target || p.seat_id}`)
			const MAX_ATTACH_FILES = 16
			const MAX_ATTACH_SYNC_TOTAL_BYTES = 32 * 1024 * 1024
			const totalRequested =
				(Array.isArray(p.files) ? p.files.length : 0) +
				(Array.isArray(p.file_paths) ? p.file_paths.length : 0) +
				(Array.isArray(p.saved_paths) ? p.saved_paths.length : 0)
			if (totalRequested > MAX_ATTACH_FILES) {
				throw new Error(`session.pane.attach accepts at most ${MAX_ATTACH_FILES} files per call`)
			}
			const savedFiles = []
			let syncBytesTotal = 0
			if (Array.isArray(p.files)) {
				for (const f of p.files) {
					const b64 = String(f.data_base64 || '')
					const estBytes = Math.ceil((b64.length * 3) / 4)
					if (syncBytesTotal + estBytes > MAX_ATTACH_SYNC_TOTAL_BYTES) {
						throw new Error('session.pane.attach total payload exceeds 32 MiB limit')
					}
					syncBytesTotal += estBytes
					savedFiles.push(
						saveAttachment({
							cwd: r.cwd || '',
							contentType: f.content_type || '',
							dataBase64: b64,
							name: f.name || 'file'
						})
					)
				}
			}
			if (Array.isArray(p.file_paths)) {
				for (const fp of p.file_paths) {
					const abs = path.resolve(String(fp))
					const st = fs.lstatSync(abs)
					if (st.isSymbolicLink() || !st.isFile()) {
						throw new Error(`session.pane.attach only accepts non-symlink regular files: ${abs}`)
					}
					if (st.size > MAX_ATTACH_SYNC_TOTAL_BYTES || syncBytesTotal + st.size > MAX_ATTACH_SYNC_TOTAL_BYTES) {
						throw new Error(`session.pane.attach total file size exceeds 32 MiB limit: ${abs}`)
					}
					syncBytesTotal += st.size
					const data = fs.readFileSync(abs)
					savedFiles.push(
						saveAttachment({
							cwd: r.cwd || '',
							contentType: '',
							dataBuffer: data,
							name: path.basename(abs)
						})
					)
				}
			}
			if (Array.isArray(p.saved_paths)) {
				for (const item of p.saved_paths) {
					if (typeof item === 'string' && item.trim()) {
						savedFiles.push({
							path: item.trim(),
							name: path.basename(item.trim())
						})
					} else if (item && typeof item === 'object' && item.path) {
						savedFiles.push(item)
					}
				}
			}
			if (savedFiles.length === 0) {
				throw new Error('session.pane.attach requires files[], file_paths[], or saved_paths[]')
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

		// ── Remote Machines & Tailcat / SSH Tunnels ──────────────────────────
		if (method === 'machines.list' && machines) {
			return machines.list()
		}
		if (method === 'machines.add' && machines?.add) {
			return machines.add(p)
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
		if (method === 'machines.tailcat.status' && machines?.tailcatStatus) {
			return machines.tailcatStatus()
		}
		if (method === 'machines.tailcat.start' && machines?.tailcatStart) {
			return machines.tailcatStart(p)
		}
		if (method === 'machines.tailcat.stop' && machines?.tailcatStop) {
			return machines.tailcatStop(p)
		}

		// ── Presence & Devices ─────────────────────────────────────────────────
		if (method === 'presence.list') {
			return { viewers: presence ? presence.snapshotViewers() : [] }
		}
		if (method === 'devices.list' && devices) {
			return { devices: devices.listDevices(), pairing: devices.getPairingStatus?.() ?? null }
		}
		if (method === 'devices.pair' && devices) {
			return devices.startPairing()
		}
		if (method === 'devices.cancel' && devices) {
			return { cancelled: devices.cancelPairing(p) }
		}
		if (method === 'devices.rename' && devices) {
			return { device: devices.updateDevice(p.id, { name: p.name ?? p.label }) }
		}
		if (method === 'devices.revoke' && devices) {
			return { revoked: devices.revokeDevice(p.id) }
		}

		// ── Per-Agent 0ms Built-in Live Task DAG (`dag.*`) ────────────────────
		if (method.startsWith('dag.')) {
			if (method === 'dag.templates' || method === 'dag.search') {
				return dagStore.searchTemplates({
					query: p.query ?? p.q ?? '',
					limit: p.limit ?? 10,
					offset: p.offset ?? 0,
					tag: p.tag ?? p.category ?? '',
					forceSync: Boolean(p.refresh)
				})
			}
			if (method === 'dag.inspect_template' || method === 'dag.template_inspect') {
				return dagStore.inspectTemplate(p.template || p.id || p.name || '')
			}
			if (method === 'dag.delete_template' || method === 'dag.rm_template') {
				return dagStore.deleteTemplate(p.template || p.id || p.name || '')
			}
			if (method === 'dag.list') {
				const doc = cachedDoc || (await getEnrichedSession())
				const liveIds = listFlatPanes(doc).map((pn) => pn.seat_id)
				dagStore.pruneClosedSeats(liveIds)
				if (p.format === 'summary' || p.format === 'compact') {
					return { rev: dagStore.getRev(), dags: dagStore.listSummaries() }
				}
				return { rev: dagStore.getRev(), paneDags: dagStore.snapshotMap(), dags: dagStore.listSnapshots() }
			}
			const doc = cachedDoc || (await getEnrichedSession())
			// Lazy caller detection: skip `/proc` parent-PID walks completely when an explicit target is given!
			let callerResolved = false
			let callerCached = null
			const getCaller = () => {
				if (!callerResolved) {
					callerResolved = true
					callerCached = resolveCallerSeat(doc, p)
				}
				return callerCached
			}
			const resolveDagPane = (rawTarget) => {
				const q = String(rawTarget || '').trim()
				if (!q || q.toLowerCase() === 'self' || q === 'current') {
					const caller = getCaller()
					if (caller) return caller
					const flat = listFlatPanes(doc)
					// External CLI fallback: if exactly 1 coding agent pane exists, pick it
					const agents = flat.filter((pn) => isCodingHarness(pn.live_program || pn.program))
					if (agents.length === 1) return resolvePaneTarget(doc, agents[0].seat_id)
					const workingAgents = agents.filter((pn) => (agentStatus?.get(pn.seat_id)?.state || pn.state) === 'working')
					if (workingAgents.length === 1) return resolvePaneTarget(doc, workingAgents[0].seat_id)
					const callerCwd = String(p._caller_cwd || '').trim()
					const cwdPeers = callerCwd ? agents.filter((pn) => pn.cwd === callerCwd) : []
					const pool = cwdPeers.length > 0 ? cwdPeers : workingAgents.length > 0 ? workingAgents : agents
					const hints = pool
						.slice(0, 6)
						.map((pn) => `-t ${pn.name || pn.tab_name || pn.target} (${pn.target})`)
						.join(', ')
					throw new Error(
						hints
							? `multiple panes share this CWD — pass explicit target: ${hints}`
							: 'no caller pane detected — specify `-t <agent-label-or-w:t:p>`'
					)
				}
				// O(1) structural fast-path for exact seat_id (`pane-12`) or canonical `w:t:p` before fuzzy roster scan!
				if (/^(?:pane-\d+|w\d+:t\d+:p\d+|\d+:\d+:\d+)$/i.test(q)) {
					const direct = resolvePaneTarget(doc, q)
					if (direct) return direct
				}
				return resolveTargetOrThrow(doc, q, getCaller()?.seat_id || null, { allowSelf: true })
			}

			const GENERIC_SHELL_NAMES = new Set(['shell', 'sh', 'bash', 'zsh', 'fish', 'dash'])
			const agentLabelForPane = (pn) => {
				const custom = String(pn.name || '').trim()
				if (custom) return custom
				const live = String(pn.live_program || pn.program || '').trim()
				const tab = String(pn.tab_name || '').trim()
				if (tab && !GENERIC_SHELL_NAMES.has(tab.toLowerCase())) return tab
				return live || tab || 'shell'
			}

			if (method === 'dag.reset') {
				const pane = resolveDagPane(p.target || p.seat_id || p.dag_id)
				return dagStore.resetPaneDag(pane.seat_id, {
					empty: Boolean(p.empty),
					brief: Boolean(p.brief),
					meta: {
						target: pane.target,
						workspace_id: pane.workspace_id,
						agent: agentLabelForPane(pane)
					}
				})
			}

			if (method === 'dag.rm' || method === 'dag.delete' || method === 'dag.clear') {
				if (p.all || method === 'dag.clear') {
					const snapshots = dagStore.listSnapshots()
					for (const s of snapshots) dagStore.clearPaneDag(s.seat_id)
					return { ok: true, cleared: snapshots.length, rev: dagStore.getRev() }
				}
				const pane = resolveDagPane(p.target || p.seat_id || p.dag_id)
				return dagStore.clearPaneDag(pane.seat_id, {
					target: pane.target,
					workspace_id: pane.workspace_id,
					agent: agentLabelForPane(pane)
				})
			}

			if (method === 'dag.clone') {
				const srcPane = resolveDagPane(p.source || p.from)
				const dstPane = resolveDagPane(p.target || p.to || '')
				return dagStore.cloneDag(srcPane.seat_id, dstPane.seat_id, {
					reset: p.reset !== false,
					title: p.title || '',
					brief: Boolean(p.brief),
					dstMeta: {
						target: dstPane.target,
						workspace_id: dstPane.workspace_id,
						agent: agentLabelForPane(dstPane)
					}
				})
			}

			if (method === 'dag.save_template') {
				const pane = p.nodes ? null : resolveDagPane(p.target || p.seat_id || '')
				return dagStore.saveTemplate(p.name || p.template, {
					seatId: pane ? pane.seat_id : '',
					title: p.title || '',
					description: p.description || '',
					category: p.category || '',
					tags: p.tags || [],
					nodes: p.nodes || null
				})
			}

			if (method === 'dag.import') {
				const shouldLoad = p.load !== false
				const pane = shouldLoad ? resolveDagPane(p.target || p.seat_id || p.dag_id) : null
				const importMeta = pane
					? {
							target: pane.target,
							workspace_id: pane.workspace_id,
							agent: agentLabelForPane(pane)
						}
					: {}
				return dagStore.importDag(pane ? pane.seat_id : '', {
					raw: p.raw ?? p.content ?? p.dag ?? p.json ?? null,
					filename: p.filename || '',
					title: p.title || '',
					description: p.description || '',
					category: p.category || '',
					tags: p.tags || [],
					save_as: p.save_as || p.save || '',
					load: shouldLoad,
					merge: Boolean(p.merge),
					brief: Boolean(p.brief),
					meta: importMeta
				})
			}

			const pane = resolveDagPane(p.target || p.seat_id || p.dag_id)
			const meta = {
				target: pane.target,
				workspace_id: pane.workspace_id,
				agent: agentLabelForPane(pane)
			}
			if (method === 'dag.path') {
				const d = dagStore.ensurePaneDag(pane.seat_id, meta)
				return {
					schema: d.schema,
					seat_id: d.seat_id,
					target: d.target,
					agent: d.agent,
					file: dagStore.dagFileFor(d.seat_id)
				}
			}
			if (method === 'dag.create' || method === 'dag.new' || method === 'dag.plan') {
				return dagStore.setPlan(pane.seat_id, {
					title: p.title || p.name || '',
					nodes: p.nodes || [],
					template: p.template ?? null,
					brief: Boolean(p.brief),
					meta
				})
			}
			if (method === 'dag.load') {
				return dagStore.loadTemplate(pane.seat_id, p.template || p.name, {
					title: p.title || '',
					merge: Boolean(p.merge),
					brief: Boolean(p.brief),
					best: Boolean(p.best || p.search),
					start: Boolean(p.start),
					meta
				})
			}
			if (method === 'dag.add') {
				const nodesArg =
					p.nodes !== undefined
						? p.nodes
						: p.id
							? [{ id: p.id, title: p.title || p.id, deps: p.deps || [], prompt: p.prompt || '', criteria: p.criteria || '' }]
							: []
				return dagStore.addNodes(pane.seat_id, { nodes: nodesArg, brief: Boolean(p.brief), meta })
			}
			if (method === 'dag.rework') {
				return dagStore.reworkNode(pane.seat_id, {
					node: p.node || p.node_id || '',
					reason: p.reason || p.note || p.result || '',
					after: p.after || '',
					rerun: p.rerun || [],
					prompt: p.prompt || '',
					criteria: p.criteria || '',
					brief: Boolean(p.brief),
					meta
				})
			}
			if (
				method === 'dag.set' ||
				method === 'dag.start' ||
				method === 'dag.done' ||
				method === 'dag.fail' ||
				method === 'dag.skip' ||
				method === 'dag.note'
			) {
				const inferredAction = method === 'dag.set' ? p.action || p.state : method.slice(4)
				return dagStore.setNodeState(pane.seat_id, {
					node: p.node || p.node_id || '',
					action: inferredAction,
					owner: p.owner,
					note: p.note,
					result: p.result,
					prompt: p.prompt,
					criteria: p.criteria,
					brief: Boolean(p.brief),
					meta
				})
			}
			if (method === 'dag.batch') {
				return dagStore.applyBatch(pane.seat_id, { ops: p.ops || [], brief: Boolean(p.brief), meta })
			}
			if (method === 'dag.status' || method === 'dag.get') {
				return dagStore.getPaneDag(pane.seat_id, {
					...meta,
					format: p.format || (p.compact ? 'compact' : p.text_only ? 'text' : 'full')
				})
			}
			if (method === 'dag.ready') {
				return dagStore.getReady(pane.seat_id, {
					...meta,
					format: p.format || 'json'
				})
			}
		}

		// ── Native Timed Goal Watches / Loops (`watch.*`) ──────────────────────
		if (method.startsWith('watch.')) {
			const doc = await getEnrichedSession()
			const resolveWatchPane = (rawTarget, allowSelf = true) => {
				const q = String(rawTarget || '').trim()
				if (!q) throw new Error('target pane is required (see `lattice watch panes`)')
				const caller = resolveCallerSeat(doc, p)
				const resolved = resolveTargetOrThrow(doc, q, caller?.seat_id || null, { allowSelf })
				const flat = listFlatPanes(doc)
				const pn = flat.find((x) => x.seat_id === resolved.seat_id)
				if (!pn) throw new Error(`unknown target pane: ${q}`)
				return { ...pn, is_agent: isCodingHarness(pn.live_program || pn.program) }
			}
			const actorTag = () => {
				const caller = resolveCallerSeat(doc, p)
				return caller ? caller.target : String(p.actor || 'cli')
			}

			if (method === 'watch.panes' || method === 'watch.list_all') {
				const flat = listFlatPanes(doc).map((pn) => {
					const isAg = isCodingHarness(pn.live_program || pn.program)
					return {
						...pn,
						is_agent: isAg,
						hint: isAg
							? `lattice watch start ${pn.name || pn.target} --goal "..." --message "..." --interval 3m`
							: `launch agent first or pass --allow-shell (${pn.target})`
					}
				})
				const q = String(p.search || p.query || '').trim()
				if (q) {
					const matches = flat
						.map((pn) => ({ pn, score: fuzzyScorePane(pn, q) }))
						.filter((x) => x.score >= 300)
						.sort((a, b) => b.score - a.score)
						.map((x) => ({ ...x.pn, match_score: x.score }))
					return { query: q, panes_total: flat.length, matches }
				}
				return {
					panes_total: flat.length,
					workspaces: (doc.workspaces || []).map((ws) => ({
						id: ws.id,
						name: ws.name || ws.id,
						cwd: ws.cwd || '',
						tabs: (ws.tabs || []).map((tab) => ({
							id: tab.id,
							name: tab.name || tab.id,
							panes: flat.filter((pn) => pn.workspace_id === ws.id && pn.tab_id === tab.id)
						}))
					})),
					panes: flat
				}
			}

			if (method === 'watch.start') {
				const pane = resolveWatchPane(p.target || p.seat_id, true)
				const watch = watchStore.startWatch({
					id: p.id || '',
					pane,
					message: p.message || '',
					steps: Array.isArray(p.steps) ? p.steps : [],
					step_loop: p.step_loop || 'once',
					goal: p.goal ?? null,
					interval: p.interval ?? p.interval_secs ?? 600,
					mode: p.on_idle ? 'on-idle' : p.mode || 'interval',
					ttl: p.ttl ?? null,
					max_ticks: p.max_ticks ?? null,
					max_misses: p.max_misses ?? 5,
					no_initial_tick: Boolean(p.no_initial_tick),
					until_dag_done: Boolean(p.until_dag_done),
					stop_on_regex: p.stop_on || p.stop_on_regex || null,
					allow_shell: Boolean(p.allow_shell),
					force: Boolean(p.force),
					actor: actorTag()
				})
				return { ok: true, watch }
			}

			if (method === 'watch.set') {
				const id = String(p.id || '').trim()
				if (!id) throw new Error('watch id is required')
				const updates = {
					message: p.message,
					steps: p.steps,
					goal: p.goal,
					clear_goal: Boolean(p.clear_goal),
					interval: p.interval ?? p.interval_secs,
					ttl: p.ttl,
					clear_ttl: Boolean(p.clear_ttl),
					max_ticks: p.max_ticks,
					clear_max_ticks: Boolean(p.clear_max_ticks),
					mode: p.on_idle ? 'on-idle' : p.mode,
					until_dag_done: p.until_dag_done
				}
				if (p.target) {
					updates.pane = resolveWatchPane(p.target, true)
				}
				return { ok: true, watch: watchStore.setWatch(id, updates, actorTag()) }
			}

			if (method === 'watch.pause') {
				if (p.all) return watchStore.pauseAll(p.reason || 'paused all', actorTag())
				return { ok: true, watch: watchStore.pauseWatch(String(p.id || '').trim(), p.reason || '', actorTag()) }
			}
			if (method === 'watch.resume') {
				if (p.all) return watchStore.resumeAll(actorTag())
				return { ok: true, watch: watchStore.resumeWatch(String(p.id || '').trim(), actorTag()) }
			}
			if (method === 'watch.stop') {
				if (p.all) return watchStore.stopAll(p.reason || 'stopped all', actorTag())
				return { ok: true, watch: watchStore.stopWatch(String(p.id || '').trim(), p.reason || '', actorTag()) }
			}
			if (method === 'watch.on' || method === 'watch.enable') {
				if (p.all) return watchStore.resumeAll(actorTag())
				const id = String(p.id || '').trim()
				const existing = watchStore.getWatch(id)
				const pane = p.target
					? resolveWatchPane(p.target, true)
					: existing
						? resolveWatchPane(existing.target_seat_id, true)
						: null
				return { ok: true, watch: watchStore.enableWatch(id, { pane, actor: actorTag() }) }
			}
			if (method === 'watch.off' || method === 'watch.disable') {
				if (p.all) return watchStore.pauseAll(p.reason || 'turned off', actorTag())
				return { ok: true, watch: watchStore.pauseWatch(String(p.id || '').trim(), p.reason || 'turned off', actorTag()) }
			}
			if (method === 'watch.toggle') {
				const id = String(p.id || '').trim()
				const existing = watchStore.getWatch(id)
				let pane = null
				if (existing && existing.status !== 'running') {
					pane = resolveWatchPane(p.target || existing.target_seat_id, true)
				}
				return { ok: true, watch: watchStore.toggleWatch(id, { pane, actor: actorTag() }) }
			}
			if (method === 'watch.global') {
				if (p.enabled === undefined) {
					return { ok: true, global_enabled: watchStore.isGlobalEnabled() }
				}
				return { ok: true, ...watchStore.setGlobalEnabled(Boolean(p.enabled), actorTag()) }
			}
			if (method === 'watch.remove' || method === 'watch.rm') {
				return { ok: true, removed: watchStore.removeWatch(String(p.id || '').trim()) }
			}
			if (method === 'watch.remove_all' || method === 'watch.clear') {
				return { ok: true, removed: watchStore.removeAllWatches() }
			}
			if (method === 'watch.once') {
				const res = await watchStore.tickWatch(String(p.id || '').trim(), {
					force: Boolean(p.force),
					actor: actorTag()
				})
				return { ok: true, ...res }
			}
			if (method === 'watch.status') {
				const flat = listFlatPanes(doc)
				const bySeat = new Map(flat.map((pn) => [pn.seat_id, pn]))
				const enrich = (w) => {
					const pn = bySeat.get(w.target_seat_id)
					let dagSum = null
					if (pn) {
						try {
							const d = dagStore.peekPaneDag(w.target_seat_id, { format: 'compact' })
							if (d && d.total > 0) dagSum = { state: d.state, done: d.done, total: d.total, pct: d.pct }
						} catch {
							/* ignore */
						}
					}
					return {
						...w,
						live_agent_state: pn ? pn.state : 'missing',
						live_target: pn ? pn.target : w.target,
						live_dag: dagSum
					}
				}
				if (p.id) {
					const w = watchStore.getWatch(String(p.id).trim())
					if (!w) throw new Error(`watch not found: ${p.id}`)
					return { watch: enrich(w) }
				}
				return {
					rev: watchStore.getRev(),
					global_enabled: watchStore.isGlobalEnabled(),
					watches: watchStore.snapshotWatches().map(enrich)
				}
			}
			if (method === 'watch.jobs') {
				const flat = listFlatPanes(doc)
				const bySeat = new Map(flat.map((pn) => [pn.seat_id, pn]))
				return {
					rev: watchStore.getRev(),
					global_enabled: watchStore.isGlobalEnabled(),
					watches: watchStore.snapshotWatches().map((w) => ({
						...w,
						live_agent_state: bySeat.get(w.target_seat_id)?.state || 'missing'
					})),
					kills: watchStore.snapshotKills()
				}
			}
			if (method === 'watch.logs') {
				const id = String(p.id || '').trim()
				if (!id) throw new Error('watch id is required')
				return { id, events: watchStore.readLogs(id, { lines: Number(p.lines) || 50 }) }
			}
			if (method === 'watch.history') {
				return { runs: watchStore.listHistory({ id: p.id || '', limit: Number(p.limit) || 50 }) }
			}
			if (method === 'watch.restart') {
				const run = watchStore.findHistoryRun(p.ref || p.id || '')
				const targetRef = p.target || run.target_seat_id || run.target
				const pane = resolveWatchPane(targetRef, true)
				const nextId = p.id || run.watch_id
				const nextInterval = p.interval ?? run.interval_secs
				const nextTtl = p.clear_ttl ? null : p.ttl ?? run.ttl_secs
				const nextMaxTicks = p.clear_max_ticks ? null : p.max_ticks ?? run.max_ticks
				if (p.dry_run) {
					return {
						dry_run: true,
						restarted_from: run.run_id,
						id: nextId,
						target: pane.target,
						interval_secs: nextInterval,
						ttl_secs: nextTtl,
						max_ticks: nextMaxTicks
					}
				}
				const watch = watchStore.startWatch({
					id: nextId,
					pane,
					message: run.message,
					steps: run.steps || [],
					step_loop: run.step_loop || 'once',
					goal: run.goal ?? null,
					interval: nextInterval,
					mode: run.mode || 'interval',
					ttl: nextTtl,
					max_ticks: nextMaxTicks,
					max_misses: run.max_misses ?? 5,
					no_initial_tick: Boolean(run.no_initial_tick),
					until_dag_done: Boolean(run.until_dag_done),
					stop_on_regex: run.stop_on_regex || null,
					allow_shell: Boolean(run.allow_shell),
					force: Boolean(p.force),
					source: `restart:${run.run_id}`,
					actor: actorTag()
				})
				return { ok: true, restarted_from: run.run_id, watch }
			}
			if (method === 'watch.kill.schedule') {
				const rec = watchStore.scheduleKill({
					watchId: String(p.watch_id || p.id || '').trim(),
					inDuration: p.in || p.in_duration || null,
					atTimestamp: p.at || p.at_timestamp || null,
					scheduleId: p.schedule_id || p.schedule || '',
					reason: p.reason || '',
					dryRun: Boolean(p.dry_run),
					actor: actorTag()
				})
				return { ok: true, kill: rec }
			}
			if (method === 'watch.kill.list') {
				return { kills: watchStore.snapshotKills() }
			}
			if (method === 'watch.kill.cancel') {
				return { ok: true, kill: watchStore.cancelKill(String(p.schedule_id || p.id || '').trim(), actorTag()) }
			}
		}

		if (method === 'secret.prompt') {
			throw new Error('secret.prompt is only permitted over the local Unix bus socket')
		}
		if (method === 'secret.status') {
			return secretPromptStore.status()
		}

		// ── Fallback passthrough straight over persistent control channel (UDS or TLS 1.3 mTLS) ──
		return callDaemon(method, p, daemonTimeoutFor(method, p), meshRemote)
	}

	/**
	 * Start the persistent high-speed NDJSON Unix domain socket (`bus.sock`, mode 0600)
	 * so CLI & agent bursts run at ~0.15-0.4ms per operation without HTTP or TCP overhead.
	 */
	function startBusSocket() {
		const rawSockPath = process.env.LATTICE_BUS_SOCKET || path.join(runtimeDir, 'bus.sock')
		const sockPath = isUnixSocketPathTooLong(rawSockPath)
			? path.join(ensureSafeUnixRuntimeDir(path.dirname(rawSockPath), { sockName: path.basename(rawSockPath) }), path.basename(rawSockPath))
			: rawSockPath
		const mtlsPolicy = resolveMtlsPolicy({
			runtimeDir,
			networkSettings: readNetworkSettings()
		})
		const staleBusSocks = new Set([sockPath, path.join(runtimeDir, 'bus.sock')].filter(Boolean))
		for (const stalePath of staleBusSocks) {
			try {
				fs.unlinkSync(stalePath)
			} catch {
				/* ignore */
			}
		}

		const MAX_BUS_LINE_BYTES = 4 * 1024 * 1024
		const MAX_TCP_PREAUTH_BYTES = 4096
		const TCP_PREAUTH_TIMEOUT_MS = 5000
		const attachSocketHandler = (isUnix) => (socket) => {
			socket.setNoDelay?.(true)
			let buf = ''
			let tcpAuthenticated = isUnix
			if (!isUnix) {
				socket.setTimeout(TCP_PREAUTH_TIMEOUT_MS, () => {
					if (!tcpAuthenticated) socket.destroy()
				})
			}
			socket.on('data', (chunk) => {
				buf += chunk.toString('utf8')
				const limit = tcpAuthenticated ? MAX_BUS_LINE_BYTES : MAX_TCP_PREAUTH_BYTES
				if (buf.length > limit) {
					socket.destroy()
					return
				}
				let nl
				while ((nl = buf.indexOf('\n')) !== -1) {
					const line = buf.slice(0, nl)
					buf = buf.slice(nl + 1)
					if (!line.trim()) continue
					// Block HTTP-to-TCP cross-protocol smuggling on non-Unix TCP bus sockets immediately!
					if (!isUnix && !line.trimStart().startsWith('{') && !line.trimStart().startsWith('[')) {
						socket.destroy()
						return
					}
					if (!tcpAuthenticated) {
						let authReq
						try {
							authReq = JSON.parse(line)
						} catch {
							socket.destroy()
							return
						}
						const supplied = String(authReq?.params?.control_token || authReq?.params?.token || '').trim()
						let expected = String(process.env.LATTICE_BUS_TOKEN || '').trim()
						if (!expected) {
							try {
								expected = fs.readFileSync(path.join(runtimeDir, 'control.token'), 'utf8').trim()
							} catch {
								expected = ''
							}
						}
						const a = Buffer.from(supplied, 'utf8')
						const b = Buffer.from(expected, 'utf8')
						if (
							authReq?.method !== 'auth.hello' ||
							!expected ||
							a.length !== b.length ||
							!crypto.timingSafeEqual(a, b)
						) {
							if (!socket.destroyed) {
								socket.write(
									`${JSON.stringify({ jsonrpc: '2.0', id: authReq?.id ?? null, error: { code: -32001, message: 'TCP bus requires auth.hello with valid control_token' } })}\n`
								)
							}
							socket.destroy()
							return
						}
						tcpAuthenticated = true
						socket.setTimeout(0)
						if (!socket.destroyed) {
							socket.write(`${JSON.stringify({ jsonrpc: '2.0', id: authReq?.id ?? null, result: { authenticated: true } })}\n`)
						}
						continue
					}
					void handleBusLine(socket, line, { isUnix })
				}
			})
			socket.on('close', () => {
				eventSubscribers.delete(socket)
			})
			socket.on('error', () => {
				eventSubscribers.delete(socket)
			})
		}

		if (mtlsPolicy.required) {
			// MEDIUM-4: Refuse binding plaintext Unix bus.sock when mTLS is required
			busSockDisabled = true
			busSockActivePath = ''
			busServer = null
		} else if (process.platform === 'win32') {
			busSockDisabled = false
			busSockActivePath = ''
			busServer = net.createServer(attachSocketHandler(true))
			busServer.listen(0, '127.0.0.1', () => {
				const addr = busServer?.address?.()
				const port = addr && typeof addr === 'object' ? addr.port : 0
				if (port > 0) {
					busSockActivePath = `127.0.0.1:${port}`
					updateLocalEndpoints(runtimeDir, { bus_port: port })
				}
			})
			busServer.on('error', () => {
				/* ignore non-fatal socket error */
			})
		} else {
			busSockDisabled = false
			busSockActivePath = sockPath
			try {
				fs.mkdirSync(path.dirname(sockPath), { recursive: true, mode: 0o700 })
			} catch {
				/* ignore */
			}
			busServer = net.createServer(attachSocketHandler(true))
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
		}

		// Optional TCP binding for containers (`LATTICE_BUS_TCP=127.0.0.1:7331`) — loopback-only unless explicitly allowed
		// When mTLS is enabled, upgrade busTcpServer to TLS 1.3 mTLS (fail-closed if certs missing/invalid).
		const busTcpSpec = String(process.env.LATTICE_BUS_TCP || '').trim()
		if (busTcpSpec) {
			const lastColon = busTcpSpec.lastIndexOf(':')
			const rawTcpHost = lastColon > 0 ? busTcpSpec.slice(0, lastColon) : '127.0.0.1'
			const tcpPort = lastColon > 0 ? Number(busTcpSpec.slice(lastColon + 1)) : Number(busTcpSpec)
			const isLoopback = rawTcpHost === '127.0.0.1' || rawTcpHost === '::1' || rawTcpHost === 'localhost'
			const tcpHost = isLoopback || process.env.LATTICE_BUS_TCP_ALLOW_NON_LOOPBACK === '1' ? rawTcpHost : '127.0.0.1'
			if (Number.isFinite(tcpPort) && tcpPort > 0) {
				if (mtlsPolicy.enabled) {
					const tlsOpts = buildMtlsServerOptions({
						tlsDir: mtlsPolicy.tlsDir,
						role: 'ui',
						material: mtlsPolicy.material,
						policy: mtlsPolicy
					})
					busTcpServer = tls.createServer(tlsOpts, attachSocketHandler(false))
					busTcpServer.on('tlsClientError', () => {})
				} else {
					busTcpServer = net.createServer(attachSocketHandler(false))
				}
				busTcpServer.maxConnections = 128
				busTcpServer.listen(tcpPort, tcpHost, () => {
					busTcpActiveAddr = `${tcpHost}:${tcpPort}`
				})
				busTcpServer.on('error', () => {})
			}
		}
		// Kernel inotify (`fs.watch`) on session.json directory: 0% idle CPU, instant push on
		// external control.sock mutations (falls back to slow stat check only if fs.watch fails).
		recordCurrentSessionMtime()
		let externalCheckInFlight = false
		const checkExternalSessionFile = () => {
			const hasViewers = Boolean(presence && presence.snapshotViewers().length > 0)
			const hasActiveWatches = watchStore.snapshotWatches().some((w) => w.status === 'running' || w.status === 'paused')
			if (!hasViewers && !hasActiveWatches) return
			try {
				const stat = fs.statSync(defaultSessionFile())
				if (stat.mtimeMs !== lastSeenSessionMtimeMs) {
					lastSeenSessionMtimeMs = stat.mtimeMs
					if (externalCheckInFlight) return
					externalCheckInFlight = true
					void getEnrichedSession({ fresh: true, skipProc: true, trackFingerprint: false })
						.then((doc) => {
							const nextFp = sessionStructuralFingerprint(doc)
							const changed = !lastStructuralFingerprint || nextFp !== lastStructuralFingerprint
							lastStructuralFingerprint = nextFp
							if (!changed) return
							if (hasActiveWatches && doc?.workspaces?.length > 0) {
								const liveIds = listFlatPanes(doc).map((pn) => pn.seat_id)
								watchStore.reconcileLiveSeats(liveIds)
								dagStore.pruneClosedSeats(liveIds)
							}
							if (hasViewers) {
								return publishSessionChange('external_session_change', {}, { prebuiltDoc: doc })
							}
						})
						.catch(() => {})
						.finally(() => {
							externalCheckInFlight = false
						})
				}
			} catch {
				/* ignore */
			}
		}
		if (!sessionFileWatcher) {
			try {
				const sessionFile = defaultSessionFile()
				const sessionDir = path.dirname(sessionFile)
				const sessionBase = path.basename(sessionFile)
				fs.mkdirSync(sessionDir, { recursive: true, mode: 0o700 })
				sessionFileWatcher = fs.watch(sessionDir, { persistent: false }, (_eventType, filename) => {
					if (filename && filename !== sessionBase) return
					if (sessionWatchDebounce) clearTimeout(sessionWatchDebounce)
					sessionWatchDebounce = setTimeout(() => {
						sessionWatchDebounce = null
						checkExternalSessionFile()
					}, 25)
				})
				sessionFileWatcher.on('error', () => {
					/* ignore transient watch errors */
				})
			} catch {
				if (!sessionFileWatchTimer) {
					sessionFileWatchTimer = setInterval(checkExternalSessionFile, 1500)
					sessionFileWatchTimer.unref?.()
				}
			}
		}
		return busSockDisabled ? null : sockPath
	}

	async function handleBusLine(socket, line, { isUnix = true } = {}) {
		let req
		try {
			req = JSON.parse(line)
		} catch {
			if (!socket.destroyed) {
				socket.write(`${JSON.stringify({ jsonrpc: '2.0', id: null, error: { code: -32700, message: 'invalid json' } })}\n`)
			}
			if (!isUnix) socket.destroy()
			return
		}

		// Support JSON-RPC 2.0 batch arrays in one write (capped at 64 ops)!
		if (Array.isArray(req)) {
			if (req.length > 64) {
				if (!socket.destroyed) {
					socket.write(`${JSON.stringify({ jsonrpc: '2.0', id: null, error: { code: -32600, message: 'batch exceeds maximum of 64 operations' } })}\n`)
				}
				return
			}
			const out = []
			const priorResults = []
			for (const item of req) {
				const id = item?.id ?? null
				if (containsForbiddenPolicyMutation(item?.method, item?.params)) {
					priorResults.push({ error: POLICY_LOCAL_CLI_ONLY_MSG })
					out.push({
						jsonrpc: '2.0',
						id,
						error: {
							code: -32003,
							data: { code: 'POLICY_LOCAL_CLI_ONLY' },
							message: POLICY_LOCAL_CLI_ONLY_MSG
						}
					})
					continue
				}
				try {
					const subParams = interpolateBatchValue(item?.params || {}, priorResults)
					if (typeof beforeBusOp === 'function') {
						await beforeBusOp(item?.method, subParams)
					}
					const result = await dispatch(
						item?.method,
						subParams,
						typeof beforeBusOp === 'function' ? { beforeOp: beforeBusOp } : {}
					)
					priorResults.push(result)
					out.push({ jsonrpc: '2.0', id, result })
				} catch (err) {
					const msg = err instanceof Error ? err.message : String(err)
					priorResults.push({ error: msg })
					const isForbidden = err?.status === 403 || Boolean(err?.policy_key)
					out.push({
						jsonrpc: '2.0',
						id,
						error: {
							code: isForbidden ? -32003 : -32000,
							...(err?.code || err?.policy_key
								? {
										data: {
											...(err?.code ? { code: err.code } : {}),
											...(err?.policy_key ? { policy_key: err.policy_key } : {})
										}
									}
								: {}),
							message: msg
						}
					})
				}
			}
			if (!socket.destroyed) socket.write(`${JSON.stringify(out)}\n`)
			return
		}

		const id = req?.id ?? null
		if (containsForbiddenPolicyMutation(req?.method, req?.params)) {
			if (!socket.destroyed) {
				socket.write(
					`${JSON.stringify({
						jsonrpc: '2.0',
						id,
						error: {
							code: -32003,
							data: { code: 'POLICY_LOCAL_CLI_ONLY' },
							message: POLICY_LOCAL_CLI_ONLY_MSG
						}
					})}\n`
				)
			}
			return
		}
		if (req?.method === 'events.subscribe') {
			eventSubscribers.add(socket)
			if (!socket.destroyed) {
				socket.write(`${JSON.stringify({ jsonrpc: '2.0', id, result: { subscribed: true, rev: sessionRev } })}\n`)
			}
			return
		}

		if (req?.method === 'secret.prompt') {
			if (!isUnix) {
				if (!socket.destroyed) {
					socket.write(
						`${JSON.stringify({
							jsonrpc: '2.0',
							id,
							error: { code: -32000, message: 'secret.prompt is only permitted over the local Unix bus socket' }
						})}\n`
					)
				}
				return
			}
			const params = { ...(req?.params || {}) }
			// Best-effort refresh of cachedDoc when empty so the modal shows workspace/tab/pane provenance
			if (!cachedDoc) {
				await getEnrichedSession({ fresh: false, skipProc: true }).catch(() => null)
			}
			if (!params.seat_id && !params._caller_seat_id && Number.isInteger(Number(params.caller_pid))) {
				try {
					const inferredSeat = findSeatIdForCallerPid(Number(params.caller_pid))
					if (inferredSeat) params.seat_id = inferredSeat
				} catch {
					/* ignore */
				}
			}
			const ac = new AbortController()
			const onDisconnect = () => ac.abort()
			socket.once('close', onDisconnect)
			socket.once('error', onDisconnect)
			try {
				const handle = secretPromptStore.request(params, { abortSignal: ac.signal })
				const result = await handle.promise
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
			} finally {
				socket.off('close', onDisconnect)
				socket.off('error', onDisconnect)
			}
			return
		}

		try {
			const reqParams = req?.params || {}
			if (typeof beforeBusOp === 'function') {
				await beforeBusOp(req?.method, reqParams)
			}
			const result = await dispatch(
				req?.method,
				reqParams,
				typeof beforeBusOp === 'function' ? { beforeOp: beforeBusOp } : {}
			)
			if (!socket.destroyed) {
				socket.write(`${JSON.stringify({ jsonrpc: '2.0', id, result })}\n`)
			}
		} catch (err) {
			if (!socket.destroyed) {
				const isForbidden = err?.status === 403 || Boolean(err?.policy_key)
				socket.write(
					`${JSON.stringify({
						jsonrpc: '2.0',
						id,
						error: {
							code: isForbidden ? -32003 : -32000,
							...(err?.code || err?.policy_key
								? {
										data: {
											...(err?.code ? { code: err.code } : {}),
											...(err?.policy_key ? { policy_key: err.policy_key } : {})
										}
									}
								: {}),
							message: err instanceof Error ? err.message : String(err)
						}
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
		if (sessionWatchDebounce) {
			clearTimeout(sessionWatchDebounce)
			sessionWatchDebounce = null
		}
		if (sessionFileWatcher) {
			try {
				sessionFileWatcher.close()
			} catch {
				/* ignore */
			}
			sessionFileWatcher = null
		}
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
		if (busTcpServer) {
			try {
				busTcpServer.close()
			} catch {
				/* ignore */
			}
		}
		clearTimeout(ptyBootSweep)
		clearInterval(ptyIntervalSweep)
		flushLayoutStateSync()
		watchStore?.close?.()
		secretPromptStore.shutdown()
		rpcClient.close()
	}

	async function notifyProgramChanged(seatId, liveProgram) {
		if (!seatId || !liveProgram) return
		const prog = String(liveProgram).trim().toLowerCase()
		let changed = false
		if (cachedDoc?.workspaces) {
			for (const ws of cachedDoc.workspaces) {
				for (const tab of ws.tabs || []) {
					for (const pn of tab.panes || []) {
						if (pn.seat_id === seatId) {
							if (pn.live_program !== prog) {
								pn.live_program = prog
								changed = true
							}
						}
					}
				}
			}
		}
		if (changed && cachedDoc) {
			await publishSessionChange('pane_harness_changed', { seat_id: seatId, live_program: prog }, { prebuiltDoc: cachedDoc })
		}
	}

	return {
		dispatch,
		getEnrichedSession,
		getUiSession: async (opts = {}) => stripScreensForUi(await getEnrichedSession(opts)),
		stripScreensForUi,
		publishSessionChange,
		notifyProgramChanged,
		startBusSocket,
		subscribeSse,
		shutdown,
		getSessionRev: () => sessionRev,
		getDags: () => dagStore.listSnapshots(),
		getDagMap: () => dagStore.snapshotMap(),
		getDagTemplates: () => dagStore.listTemplates(),
		getWatches: () => watchStore.snapshotWatches(),
		getWatchKills: () => watchStore.snapshotKills(),
		isWatchesEnabled: () => watchStore.isGlobalEnabled(),
		getSecretPrompts: () => secretPromptStore.snapshot(),
		getSecretPromptStatus: () => secretPromptStore.status(),
		respondSecretPrompt: (id, payload) => secretPromptStore.respond(id, payload),
		rpcClient
	}
}
