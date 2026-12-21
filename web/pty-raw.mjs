/**
 * Direct same-UID loopback raw PTY bridge over `lattice daemon`'s `pty.sock`.
 *
 * Speaks Lattice's 16-byte big-endian `PtyFrame` binary wire protocol (ADR-0013 / ADR-0021)
 * in `mode: "raw_pty"`, converting the initial compact binary `ScreenSnapshot` into
 * full-color ANSI SGR bytes so reattaching to an existing TUI paints immediately,
 * then streaming raw `PtyOutput` bytes with 0ms delay and forwarding `input`, `resize`,
 * and `scroll` frames.
 *
 * Also supports Herdr-style `w:t:p` pane targeting (e.g. `w1:t1:p1`, `1:1:1`, `pane-1`).
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { connectDaemonPty, socketReadyEvent } from './tls-config.mjs'

const OSC7501_RE = /\x1b\]7501;([^\x07\x1b]*)(?:\x07|\x1b\\)/g
const VALID_OSC7501_STATES = new Set(['idle', 'working', 'blocked', 'done', 'error', 'clear'])

export function parseOsc7501FromRawChunk(chunk) {
	if (!chunk || !chunk.includes('\x1b]7501;')) return []
	const out = []
	OSC7501_RE.lastIndex = 0
	let match
	while ((match = OSC7501_RE.exec(chunk)) !== null) {
		const fields = new Map()
		for (const part of match[1].split(':')) {
			const eq = part.indexOf('=')
			if (eq <= 0) continue
			fields.set(part.slice(0, eq).trim().toLowerCase(), part.slice(eq + 1).trim())
		}
		const state = (fields.get('state') || '').toLowerCase()
		if (!VALID_OSC7501_STATES.has(state)) continue
		const item = { state }
		if (fields.has('kind')) item.kind = fields.get('kind')
		if (fields.has('app')) item.app = fields.get('app')
		if (fields.has('progress')) {
			const n = Number(fields.get('progress'))
			if (Number.isFinite(n)) item.progress = Math.max(0, Math.min(100, Math.round(n)))
		}
		if (fields.has('msg')) {
			try {
				item.message = Buffer.from(fields.get('msg') || '', 'base64').toString('utf8')
			} catch {
				/* ignore bad base64 */
			}
		}
		out.push(item)
	}
	return out
}

export const PTY_MAGIC = 0x4c54 // "LT"
export const PTY_VERSION = 1
export const PTY_HEADER_LEN = 16
export const MAX_PTY_PAYLOAD = 16 * 1024 * 1024

export const PtyFrameType = {
	AuthAttach: 0x01,
	AuthOk: 0x02,
	PtyOutput: 0x03,
	PtyInput: 0x04,
	PtyResize: 0x05,
	ScreenSnapshot: 0x06,
	ScreenDiff: 0x07,
	StreamEof: 0x08,
	Error: 0x09,
	PtyScroll: 0x0a
}

const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'

/**
 * macOS `struct sockaddr_un.sun_path` is strictly 104 bytes (103 chars + NUL) vs 108 on Linux.
 * Exceeding this causes `bind()`/`connect()` to fail with EINVAL / ENAMETOOLONG.
 */
export function maxUnixSocketPathBytes(platform = process.platform) {
	return platform === 'darwin' ? 103 : 107
}

export function isUnixSocketPathTooLong(sockPath, platform = process.platform) {
	if (!sockPath) return false
	return Buffer.byteLength(String(sockPath), 'utf8') > maxUnixSocketPathBytes(platform)
}

/**
 * Ensure `path.join(dir, sockName)` fits within the OS Unix domain socket `sun_path` limit.
 * If it exceeds the macOS 104-byte limit (common with long usernames or `$TMPDIR` `/var/folders/...`),
 * falls back deterministically to a compact `/tmp/lt-<uid>` or `/tmp/lt-<uid>-<hash8>` directory.
 */
export function ensureSafeUnixRuntimeDir(
	preferredDir,
	{ sockName = 'control.sock', platform = process.platform, uid = typeof process.getuid === 'function' ? process.getuid() : 'user', sessionName = '' } = {}
) {
	const dir = String(preferredDir || '')
	if (!dir) return path.join('/tmp', `lt-${uid}`)
	const probePath = path.join(dir, sockName)
	if (!isUnixSocketPathTooLong(probePath, platform)) {
		return dir
	}
	const tag = sessionName
		? crypto.createHash('sha256').update(`${dir}:${sessionName}`).digest('hex').slice(0, 8)
		: crypto.createHash('sha256').update(dir).digest('hex').slice(0, 8)
	const shortDir = path.join('/tmp', `lt-${uid}-${tag}`)
	return shortDir
}

export function defaultRuntimeDir(opts = {}) {
	const platform = opts.platform || process.platform
	const uid = opts.uid ?? (typeof process.getuid === 'function' ? process.getuid() : 'user')
	const explicitSocket = opts.socket || process.env.LATTICE_BUS_SOCKET || process.env.LATTICE_SOCKET
	if (explicitSocket) {
		return path.dirname(path.resolve(explicitSocket))
	}
	const explicitDir = opts.runtimeDir || process.env.LATTICE_RUNTIME_DIR
	if (explicitDir) return explicitDir

	const sessionName = String(opts.session || process.env.LATTICE_SESSION || '').trim()
	if (sessionName && sessionName !== 'default') {
		if (!/^[A-Za-z0-9_.-]{1,64}$/.test(sessionName)) {
			throw new Error(`invalid LATTICE_SESSION name: ${sessionName}`)
		}
		const stateBase = process.env.XDG_STATE_HOME || path.join(process.env.HOME || '/tmp', '.local', 'state')
		return ensureSafeUnixRuntimeDir(path.join(stateBase, 'lattice', 'sessions', sessionName, 'run'), {
			platform,
			uid,
			sessionName
		})
	}

	const candidates = []
	if (process.env.XDG_STATE_HOME) {
		candidates.push(path.join(process.env.XDG_STATE_HOME, 'lattice', 'run'))
	}
	if (process.env.HOME) {
		candidates.push(path.join(process.env.HOME, '.local', 'state', 'lattice', 'run'))
	}
	if (platform === 'win32') {
		const localAppData = process.env.LOCALAPPDATA
		if (localAppData) {
			candidates.push(path.join(localAppData, 'lattice', 'run'))
		}
		const sysTmp = os.tmpdir()
		if (sysTmp) {
			candidates.push(path.join(sysTmp, 'lattice'))
		}
	} else {
		if (process.env.XDG_RUNTIME_DIR) {
			candidates.push(path.join(process.env.XDG_RUNTIME_DIR, 'lattice'))
		}
		// On macOS, Rust `default_runtime_dir()` falls back to `env::temp_dir().join("lattice-<uid>")`
		// and our short sun_path fallback uses `/tmp/lattice-<uid>` or `/tmp/lt-<uid>-<hash>`.
		const sysTmp = os.tmpdir()
		if (sysTmp) {
			candidates.push(path.join(sysTmp, `lattice-${uid}`))
		}
		candidates.push(path.join('/tmp', `lattice-${uid}`))
		if (candidates.length > 0) {
			const primarySafe = ensureSafeUnixRuntimeDir(candidates[0], { platform, uid })
			if (!candidates.includes(primarySafe)) candidates.push(primarySafe)
		}
	}

	const testGuard = Boolean(process.env.LATTICE_TEST_SESSION && process.env.LATTICE_ALLOW_LIVE !== '1')
	if (testGuard) {
		if (platform === 'win32') {
			return path.join(os.tmpdir(), `lattice-test-${process.env.LATTICE_TEST_SESSION}`)
		}
		return ensureSafeUnixRuntimeDir(path.join('/tmp', `lattice-test-${uid}-${process.env.LATTICE_TEST_SESSION}`), {
			platform,
			uid,
			sessionName: process.env.LATTICE_TEST_SESSION
		})
	}
	const deduped = [...new Set(candidates)]
	for (const dir of deduped) {
		try {
			if (
				fs.existsSync(path.join(dir, 'control.sock')) ||
				fs.existsSync(path.join(dir, 'bus.sock')) ||
				fs.existsSync(path.join(dir, 'endpoints.json')) ||
				fs.existsSync(path.join(dir, 'mtls.json'))
			) {
				return dir
			}
		} catch {
			/* ignore */
		}
	}
	if (deduped.length > 0) {
		return platform === 'win32' ? deduped[0] : ensureSafeUnixRuntimeDir(deduped[0], { platform, uid })
	}
	return platform === 'win32' ? path.join(os.tmpdir(), 'lattice') : path.join('/tmp', `lattice-${uid}`)
}

const tokenCache = new Map()
export function readControlTokenCached(runtimeDir, forceReload = false) {
	const tokenPath = path.join(runtimeDir, 'control.token')
	if (!forceReload && tokenCache.has(tokenPath)) {
		return tokenCache.get(tokenPath)
	}
	const tok = fs.readFileSync(tokenPath, 'utf8').trim()
	tokenCache.set(tokenPath, tok)
	return tok
}

export function invalidateControlTokenCache(runtimeDir = null) {
	if (!runtimeDir) tokenCache.clear()
	else tokenCache.delete(path.join(runtimeDir, 'control.token'))
}

export function encodePtyFrame(frameType, payload, streamId = 1, flags = 0) {
	const buf = Buffer.isBuffer(payload) ? payload : Buffer.from(payload)
	const out = Buffer.allocUnsafe(PTY_HEADER_LEN + buf.length)
	out.writeUInt16BE(PTY_MAGIC, 0)
	out.writeUInt8(PTY_VERSION, 2)
	out.writeUInt8(frameType, 3)
	out.writeUInt16BE(flags, 4)
	out.writeUInt16BE(0, 6)
	out.writeUInt32BE(streamId, 8)
	out.writeUInt32BE(buf.length, 12)
	buf.copy(out, PTY_HEADER_LEN)
	return out
}

const EMPTY_BUF = Buffer.alloc(0)

export class PtyFrameParser {
	constructor() {
		this.buf = EMPTY_BUF
	}

	push(chunk) {
		this.buf = this.buf.length === 0 ? chunk : Buffer.concat([this.buf, chunk])
		const frames = []
		let offset = 0
		const bufLen = this.buf.length
		while (bufLen - offset >= PTY_HEADER_LEN) {
			const magic = this.buf.readUInt16BE(offset)
			if (magic !== PTY_MAGIC) {
				throw new Error(`Invalid PTY frame magic: 0x${magic.toString(16)}`)
			}
			const version = this.buf.readUInt8(offset + 2)
			if (version !== PTY_VERSION) {
				throw new Error(`Unsupported PTY frame version: ${version}`)
			}
			const frameType = this.buf.readUInt8(offset + 3)
			const flags = this.buf.readUInt16BE(offset + 4)
			const streamId = this.buf.readUInt32BE(offset + 8)
			const len = this.buf.readUInt32BE(offset + 12)
			if (len > MAX_PTY_PAYLOAD) {
				throw new Error(`PTY payload too large: ${len}`)
			}
			const total = PTY_HEADER_LEN + len
			if (bufLen - offset < total) break
			const payload = this.buf.subarray(offset + PTY_HEADER_LEN, offset + total)
			frames.push({ frameType, flags, streamId, payload })
			offset += total
		}
		if (offset === bufLen) {
			this.buf = EMPTY_BUF
		} else if (offset > 0) {
			// Copy only the small incomplete tail so we don't pin the whole read slab
			this.buf = Buffer.from(this.buf.subarray(offset))
		}
		return frames
	}
}

function readColor(buf, state) {
	if (state.pos >= buf.length) return null
	const tag = buf[state.pos++]
	if (tag === 0) return { kind: 0 }
	if (tag === 1) {
		if (state.pos >= buf.length) return null
		return { kind: 1, index: buf[state.pos++] }
	}
	if (tag === 2) {
		if (state.pos + 3 > buf.length) return null
		const r = buf[state.pos++]
		const g = buf[state.pos++]
		const b = buf[state.pos++]
		return { kind: 2, r, g, b }
	}
	return null
}

function colorKey(c) {
	if (c.kind === 0) return '0'
	if (c.kind === 1) return `1:${c.index}`
	return `2:${c.r},${c.g},${c.b}`
}

function sgrForStyle(flags, fg, bg) {
	const parts = ['0']
	if (flags & 1) parts.push('1')
	if (flags & 2) parts.push('3')
	if (flags & 4) parts.push('4')
	if (flags & 8) parts.push('7')
	if (fg.kind === 1) parts.push(`38;5;${fg.index}`)
	else if (fg.kind === 2) parts.push(`38;2;${fg.r};${fg.g};${fg.b}`)
	if (bg.kind === 1) parts.push(`48;5;${bg.index}`)
	else if (bg.kind === 2) parts.push(`48;2;${bg.r};${bg.g};${bg.b}`)
	return `\x1b[${parts.join(';')}m`
}

/**
 * Decode Lattice's compact binary ScreenSnapshot into full-color ANSI escape sequences
 * suitable for writing straight into xterm.js on attach/reattach.
 */
export function decodeScreenSnapshotToAnsi(buf) {
	if (!buf || buf.length < 10) return null
	const cols = buf.readUInt16BE(0)
	const rows = buf.readUInt16BE(2)
	const cursorX = buf.readUInt16BE(4)
	const cursorY = buf.readUInt16BE(6)
	const numRows = buf.readUInt16BE(8)
	const state = { pos: 10 }

	// Cleanly reset alt-screen, scroll margins, and SGR attributes before replaying snapshot
	const out = ['\x1b[?1049l\x1b[r\x1b[0m\x1b[2J\x1b[H']
	let lastStyle = '0|0|0'

	for (let r = 0; r < numRows; r++) {
		if (state.pos + 2 > buf.length) return null
		const count = buf.readUInt16BE(state.pos)
		state.pos += 2
		if (r > 0) out.push('\r\n')

		const cells = []
		let lastNonBlank = -1
		for (let c = 0; c < count; c++) {
			if (state.pos >= buf.length) return null
			const head = buf[state.pos++]
			let cell
			if ((head & 0x80) !== 0) {
				cell = {
					flags: 0,
					fg: { kind: 0 },
					bg: { kind: 0 },
					text: String.fromCharCode(head & 0x7f)
				}
			} else {
				const fg = readColor(buf, state)
				const bg = readColor(buf, state)
				if (!fg || !bg || state.pos >= buf.length) return null
				const len = buf[state.pos++]
				if (state.pos + len > buf.length) return null
				const text = buf.subarray(state.pos, state.pos + len).toString('utf8')
				state.pos += len
				cell = { flags: head & 0x0f, fg, bg, text }
			}
			cells.push(cell)
			if (cell.text !== ' ' || cell.flags !== 0 || cell.bg.kind !== 0 || cell.fg.kind !== 0) {
				lastNonBlank = c
			}
		}

		for (let c = 0; c <= lastNonBlank; c++) {
			const cell = cells[c]
			const styleKey = `${cell.flags}|${colorKey(cell.fg)}|${colorKey(cell.bg)}`
			if (styleKey !== lastStyle) {
				out.push(sgrForStyle(cell.flags, cell.fg, cell.bg))
				lastStyle = styleKey
			}
			out.push(cell.text)
		}
		if (lastStyle !== '0|0|0') {
			out.push('\x1b[0m')
			lastStyle = '0|0|0'
		}
	}

	// Position cursor (1-indexed ANSI CUP)
	out.push(`\x1b[${cursorY + 1};${cursorX + 1}H`)
	return { cols, rows, cursorX, cursorY, ansi: out.join('') }
}

function formatResolvedPane(ws, wi, tab, ti, pane, pi) {
	return {
		workspace_id: ws.id,
		workspace_name: ws.name || ws.id,
		tab_id: tab.id,
		tab_name: tab.name || tab.id,
		pane_id: pane.id,
		seat_id: pane.seat_id,
		target: `${ws.id}:${tab.id}:${pane.id}`,
		position: `${wi + 1}:${ti + 1}:${pi + 1}`,
		cwd: pane.cwd || ws.cwd || '',
		program: pane.program || 'sh',
		live_program: pane.live_program || pane.program || 'sh'
	}
}

/**
 * Resolve any pane target against a Lattice `SessionDoc`:
 *  1. Direct `seat_id` (`pane-6`) or `pane.id` (`p6`)
 *  2. Canonical 3-part stable ID (`w1:t5:p6`)
 *  3. Herdr-style 2-part stable ID (`w1:p6` workspace:pane, or `w1:t5` workspace:tab -> focused pane)
 *  4. 1-based positional coordinates (`1:3:1` = 1st workspace, 3rd tab, 1st pane; or `1:3` -> focused pane),
 *     falling back to `wW:tT:pP` if positional lookup is out of range
 *  5. Named paths (`machine:Codex`, `machine:shell:2`)
 *  6. Unique tab or live agent name (`Codex`, `OpenCode`, `Grok Build`, `AGY`, `Claude`)
 */
export function resolvePaneTarget(doc, rawTarget) {
	let target = String(rawTarget || '').trim()
	if (target === '--current' || target === 'current') {
		target = (
			process.env.LATTICE_TARGET ||
			process.env.LATTICE_SEAT_ID ||
			process.env.HERDR_PANE_ID ||
			''
		).trim()
	}
	if (!target || !doc || !Array.isArray(doc.workspaces)) return null

	const workspaces = doc.workspaces
	// Accept 4-part `m<id>:w<id>:t<id>:p<id>` by stripping the leading machine segment when resolving locally
	const rawParts = target.split(':')
	if (rawParts.length === 4) {
		target = `${rawParts[1]}:${rawParts[2]}:${rawParts[3]}`
	}
	const targetLower = target.toLowerCase()

	// 1. Direct seat_id or globally-unique pane.id match (case-insensitive)
	for (let wi = 0; wi < workspaces.length; wi++) {
		const ws = workspaces[wi]
		const tabs = ws.tabs || []
		for (let ti = 0; ti < tabs.length; ti++) {
			const tab = tabs[ti]
			const panes = tab.panes || []
			for (let pi = 0; pi < panes.length; pi++) {
				const pane = panes[pi]
				if (
					String(pane.seat_id || '').toLowerCase() === targetLower ||
					String(pane.id || '').toLowerCase() === targetLower
				) {
					return formatResolvedPane(ws, wi, tab, ti, pane, pi)
				}
			}
		}
	}

	const parts = target.split(':')

	// 2. 3-part targets: canonical `w<id>:t<id>:p<id>`, 1-based positional `1:3:1`, or named `machine:shell:2`
	if (parts.length === 3) {
		const [wRaw, tRaw, pRaw] = parts
		const wLower = wRaw.toLowerCase()
		const tLower = tRaw.toLowerCase()
		const pLower = pRaw.toLowerCase()

		// 2a. Exact immutable IDs first (`w4k2:t8x1:p5q9` or legacy `w1:t5:p6`, case-insensitive)
		for (let wi = 0; wi < workspaces.length; wi++) {
			const ws = workspaces[wi]
			if (String(ws.id || '').toLowerCase() !== wLower) continue
			const tabs = ws.tabs || []
			for (let ti = 0; ti < tabs.length; ti++) {
				const tab = tabs[ti]
				if (String(tab.id || '').toLowerCase() !== tLower) continue
				const panes = tab.panes || []
				for (let pi = 0; pi < panes.length; pi++) {
					const pane = panes[pi]
					if (
						String(pane.id || '').toLowerCase() === pLower ||
						String(pane.seat_id || '').toLowerCase() === pLower
					) {
						return formatResolvedPane(ws, wi, tab, ti, pane, pi)
					}
				}
			}
		}

		// 2a-bis. Moved-pane fallback: if a pane moved workspaces/tabs, its immutable `p<id>` still locks to it!
		if (/^p[a-z0-9]{2,}$/i.test(pRaw)) {
			for (let wi = 0; wi < workspaces.length; wi++) {
				const ws = workspaces[wi]
				const tabs = ws.tabs || []
				for (let ti = 0; ti < tabs.length; ti++) {
					const tab = tabs[ti]
					const panes = tab.panes || []
					for (let pi = 0; pi < panes.length; pi++) {
						const pane = panes[pi]
						if (String(pane.id || '').toLowerCase() === pLower) {
							return formatResolvedPane(ws, wi, tab, ti, pane, pi)
						}
					}
				}
			}
		}

		// 2b. Pure 1-based positional coordinates (`1:3:1` = ws #1, tab #3, pane #1)
		if (/^\d+$/.test(wRaw) && /^\d+$/.test(tRaw) && /^\d+$/.test(pRaw)) {
			const wi = Number(wRaw) - 1
			const ti = Number(tRaw) - 1
			const pi = Number(pRaw) - 1
			const ws = workspaces[wi]
			const tab = ws?.tabs?.[ti]
			const pane = tab?.panes?.[pi]
			if (ws && tab && pane) {
				return formatResolvedPane(ws, wi, tab, ti, pane, pi)
			}
		}

		// 2c. Mixed IDs or names (`1:3:1` -> `w1:t3:p1` fallback, or `machine:shell:2`)
		const wId = /^\d+$/.test(wRaw) ? `w${wRaw}` : wRaw
		const tId = /^\d+$/.test(tRaw) ? `t${tRaw}` : tRaw
		const pId = /^\d+$/.test(pRaw) ? `p${pRaw}` : pRaw

		const wi = workspaces.findIndex(
			(w) => w.id === wId || (w.name || '').toLowerCase() === wRaw.toLowerCase()
		)
		if (wi !== -1) {
			const ws = workspaces[wi]
			const tabs = ws.tabs || []
			const ti = tabs.findIndex(
				(t) => t.id === tId || (t.name || '').toLowerCase() === tRaw.toLowerCase()
			)
			if (ti !== -1) {
				const tab = tabs[ti]
				const panes = tab.panes || []
				let pi = panes.findIndex((p) => p.id === pId || p.seat_id === pRaw)
				if (pi === -1 && /^\d+$/.test(pRaw)) {
					const idx = Number(pRaw) - 1
					if (idx >= 0 && idx < panes.length) pi = idx
				}
				if (pi !== -1) {
					return formatResolvedPane(ws, wi, tab, ti, panes[pi], pi)
				}
			}
		}
		return null
	}

	// 3. 2-part targets: Herdr `w1:p6`, tab `w1:t5`, positional `1:3`, or named `machine:Codex`
	if (parts.length === 2) {
		const [wRaw, secondRaw] = parts
		const wi = /^\d+$/.test(wRaw)
			? Number(wRaw) - 1 >= 0 && Number(wRaw) - 1 < workspaces.length
				? Number(wRaw) - 1
				: workspaces.findIndex((w) => w.id === `w${wRaw}`)
			: workspaces.findIndex(
					(w) => w.id === wRaw || (w.name || '').toLowerCase() === wRaw.toLowerCase()
				)
		if (wi !== -1) {
			const ws = workspaces[wi]
			const tabs = ws.tabs || []

			// 3a. Herdr-style `w1:p6` (workspace + pane id directly)
			for (let ti = 0; ti < tabs.length; ti++) {
				const tab = tabs[ti]
				const panes = tab.panes || []
				const pi = panes.findIndex((p) => p.id === secondRaw || p.seat_id === secondRaw)
				if (pi !== -1) {
					return formatResolvedPane(ws, wi, tab, ti, panes[pi], pi)
				}
			}

			// 3b. Positional `1:3` or tab ID/name `w1:t5` / `machine:Codex` -> tab's focused/first pane
			let ti = tabs.findIndex(
				(t) => t.id === secondRaw || (t.name || '').toLowerCase() === secondRaw.toLowerCase()
			)
			if (ti === -1 && /^\d+$/.test(secondRaw)) {
				const idx = Number(secondRaw) - 1
				if (idx >= 0 && idx < tabs.length) ti = idx
				else ti = tabs.findIndex((t) => t.id === `t${secondRaw}`)
			}
			if (ti !== -1) {
				const tab = tabs[ti]
				const panes = tab.panes || []
				const pi = Math.min(tab.focused || 0, Math.max(0, panes.length - 1))
				if (panes[pi]) return formatResolvedPane(ws, wi, tab, ti, panes[pi], pi)
			}
		}
		return null
	}

	// 4. Unique tab name or live agent program match (e.g. `Codex`, `OpenCode`, `Grok Build`)
	const needle = target.toLowerCase()
	const matches = []
	for (let wi = 0; wi < workspaces.length; wi++) {
		const ws = workspaces[wi]
		const tabs = ws.tabs || []
		for (let ti = 0; ti < tabs.length; ti++) {
			const tab = tabs[ti]
			const panes = tab.panes || []
			for (let pi = 0; pi < panes.length; pi++) {
				const pane = panes[pi]
				const tabMatch = (tab.name || '').toLowerCase() === needle
				const progMatch =
					(pane.live_program || pane.program || '').toLowerCase() === needle
				if (tabMatch || progMatch) {
					matches.push(formatResolvedPane(ws, wi, tab, ti, pane, pi))
				}
			}
		}
	}
	if (matches.length === 1) return matches[0]

	return null
}

// ============================================================================
// Lightweight RFC 6455 WebSocket Server Framing (zero dependencies)
// ============================================================================
export function wsAcceptKey(clientKey) {
	return crypto.createHash('sha1').update(`${String(clientKey).trim()}${WS_GUID}`).digest('base64')
}

export function encodeWsFrame(opcode, payload) {
	const data = Buffer.isBuffer(payload) ? payload : Buffer.from(payload, 'utf8')
	let headerLen = 2
	if (data.length >= 126 && data.length <= 0xffff) headerLen = 4
	else if (data.length > 0xffff) headerLen = 10
	const out = Buffer.allocUnsafe(headerLen + data.length)
	out[0] = 0x80 | (opcode & 0x0f)
	if (data.length < 126) {
		out[1] = data.length
	} else if (data.length <= 0xffff) {
		out[1] = 126
		out.writeUInt16BE(data.length, 2)
	} else {
		out[1] = 127
		out.writeBigUInt64BE(BigInt(data.length), 2)
	}
	data.copy(out, headerLen)
	return out
}

function buildWsClosePayload(code, reason = '') {
	const reasonBuf = Buffer.from(String(reason || ''), 'utf8').subarray(0, 123)
	const payload = Buffer.allocUnsafe(2 + reasonBuf.length)
	payload.writeUInt16BE(code, 0)
	reasonBuf.copy(payload, 2)
	return payload
}

function sendViewDeniedAndClose(socket, shutdownFn) {
	try {
		if (!socket.destroyed) {
			socket.write(
				encodeWsFrame(
					0x1,
					JSON.stringify({
						type: 'error',
						code: 'MESH_POLICY_DENIED',
						policy_key: 'panes_view',
						error: 'Blocked by remote node Mesh RBAC policy (panes_view=off)'
					})
				)
			)
			socket.write(encodeWsFrame(0x8, buildWsClosePayload(4003, 'MESH_POLICY_DENIED: panes_view=off')))
		}
	} catch {
		/* ignore */
	}
	shutdownFn({ graceful: true })
}

export class WsFrameParser {
	constructor(maxBytes = 2 * 1024 * 1024) {
		this.buf = EMPTY_BUF
		this.maxBytes = maxBytes
		this.fragOpcode = null
		this.fragChunks = []
		this.fragBytes = 0
	}

	push(chunk) {
		if (this.buf.length + chunk.length > this.maxBytes + 64) {
			throw new Error('WebSocket buffer limit exceeded')
		}
		this.buf = this.buf.length === 0 ? chunk : Buffer.concat([this.buf, chunk])
		const frames = []
		let pos = 0
		const bufLen = this.buf.length
		while (bufLen - pos >= 2) {
			const fin = (this.buf[pos] & 0x80) !== 0
			const opcode = this.buf[pos] & 0x0f
			const masked = (this.buf[pos + 1] & 0x80) !== 0
			let len = this.buf[pos + 1] & 0x7f
			let offset = pos + 2
			if (len === 126) {
				if (bufLen - pos < 4) break
				len = this.buf.readUInt16BE(pos + 2)
				offset = pos + 4
			} else if (len === 127) {
				if (bufLen - pos < 10) break
				const big = this.buf.readBigUInt64BE(pos + 2)
				if (big > BigInt(this.maxBytes)) throw new Error('WebSocket frame too large')
				len = Number(big)
				offset = pos + 10
			}
			if (len > this.maxBytes || (opcode >= 0x08 && len > 125)) {
				throw new Error('WebSocket frame too large')
			}
			const maskLen = masked ? 4 : 0
			const end = offset + maskLen + len
			if (bufLen < end) break
			const payload = Buffer.from(this.buf.subarray(offset + maskLen, end))
			if (masked) {
				const mask = this.buf.subarray(offset, offset + 4)
				for (let i = 0; i < payload.length; i++) {
					payload[i] ^= mask[i & 3]
				}
			}
			pos = end

			// Control frames (Close/Ping/Pong) may interleave inside fragmented messages, but must NOT be fragmented themselves.
			if (opcode >= 0x08) {
				if (!fin) throw new Error('Fragmented WebSocket control frame not allowed')
				frames.push({ opcode, payload })
				continue
			}

			// Continuation frame (opcode 0x00)
			if (opcode === 0x00) {
				if (this.fragOpcode === null) {
					throw new Error('Unexpected WebSocket continuation frame')
				}
				this.fragBytes += payload.length
				if (this.fragBytes > this.maxBytes) {
					this.fragOpcode = null
					this.fragChunks = []
					this.fragBytes = 0
					throw new Error('WebSocket fragmented message too large')
				}
				this.fragChunks.push(payload)
				if (fin) {
					const fullOpcode = this.fragOpcode
					const fullPayload =
						this.fragChunks.length === 1 ? this.fragChunks[0] : Buffer.concat(this.fragChunks)
					this.fragOpcode = null
					this.fragChunks = []
					this.fragBytes = 0
					frames.push({ opcode: fullOpcode, payload: fullPayload })
				}
				continue
			}

			// Data frames (text 0x01 / binary 0x02)
			if (this.fragOpcode !== null) {
				throw new Error('Unexpected WebSocket data frame during fragmented message')
			}
			if (!fin) {
				this.fragOpcode = opcode
				this.fragChunks = [payload]
				this.fragBytes = payload.length
				if (this.fragBytes > this.maxBytes) {
					this.fragOpcode = null
					this.fragChunks = []
					this.fragBytes = 0
					throw new Error('WebSocket fragmented message too large')
				}
				continue
			}
			frames.push({ opcode, payload })
		}
		if (pos === bufLen) {
			this.buf = EMPTY_BUF
		} else if (pos > 0) {
			this.buf = Buffer.from(this.buf.subarray(pos))
		}
		return frames
	}
}

/**
 * Shared multiplexed per-seat PTY hub (Ovis `PaneAttachment` architecture).
 *
 * Maintains ONE persistent `pty.sock` connection per active `seatId` and fans out
 * every `PtyOutput`, `harness`, `status`, and `geometry` frame to ALL browsers viewing
 * the same pane simultaneously — so two or more users on the same tab see every live
 * message, keystroke, and streaming TUI update in lockstep without fighting over PTY attaches.
 */
const activeSeatHubs = new Map()
let globalActivitySeq = 0

// Filter browser xterm.js query auto-replies (CPR, DA1/DA2, DECRPM, OSC 10/11) server-side too,
// since lattice daemon's libghostty-vt already answers terminal queries authoritatively.
const TERMINAL_AUTO_RESPONSE_RE =
	/^(?:\x1b\[\??\d+;\d+R|\x1b\[[?>=][\d;]*c|\x1b\[\??\d+n|\x1b\[\??\d+;\d+\$y|\x1b\]1[012];[^\x07\x1b]*(?:\x07|\x1b\\)|\x1bP>\|[^\x1b]*\x1b\\|\x1b\[\?\d+u|\x1b\[4;\d+;\d+t|\x1b\[8;\d+;\d+t)+$/

export function getActiveSeatHub(seatId) {
	const hub = activeSeatHubs.get(seatId)
	return hub && !hub.closed ? hub : null
}

/**
 * Warm headless writer socket pool (used when no browser SeatHub is open for `seatId`).
 * Keeps one authenticated `pty.sock` open per seat for 15s of inactivity so back-to-back
 * agent writes (e.g. bracketed paste + Enter, or multi-turn chats) run in ~0.03ms with
 * zero socket-destroy race conditions.
 */
const seatWriterPool = new Map()

function getOrOpenSeatWriter(seatId, runtimeDir) {
	const existing = seatWriterPool.get(seatId)
	if (existing && !existing.closed && existing.sock && !existing.sock.destroyed) {
		if (existing.idleTimer) clearTimeout(existing.idleTimer)
		existing.idleTimer = setTimeout(() => existing.close(), 15000)
		existing.idleTimer.unref?.()
		return existing.readyPromise
	}
	const entry = {
		sock: null,
		closed: false,
		idleTimer: null,
		readyPromise: null,
		close() {
			if (this.closed) return
			this.closed = true
			if (this.idleTimer) clearTimeout(this.idleTimer)
			if (seatWriterPool.get(seatId) === this) seatWriterPool.delete(seatId)
			try {
				this.sock?.end()
			} catch {
				/* ignore */
			}
		}
	}
	entry.readyPromise = new Promise((resolve, reject) => {
		let token
		try {
			token = readControlTokenCached(runtimeDir)
		} catch (err) {
			entry.close()
			reject(err)
			return
		}
		let sock
		try {
			sock = connectDaemonPty(runtimeDir)
		} catch (err) {
			entry.close()
			reject(err)
			return
		}
		entry.sock = sock
		const parser = new PtyFrameParser()
		let authed = false
		const fail = (err) => {
			entry.close()
			if (!authed) reject(err)
		}
		sock.on(socketReadyEvent(sock), () => {
			const auth = Buffer.from(
				JSON.stringify({ control_token: token, seat_id: seatId, mode: 'raw_pty' }),
				'utf8'
			)
			sock.write(encodePtyFrame(PtyFrameType.AuthAttach, auth, 0))
		})
		sock.on('data', (chunk) => {
			if (authed) return
			try {
				for (const frame of parser.push(chunk)) {
					if (frame.frameType === PtyFrameType.AuthOk) {
						authed = true
						entry.idleTimer = setTimeout(() => entry.close(), 15000)
						entry.idleTimer.unref?.()
						resolve(entry)
						return
					}
					if (frame.frameType === PtyFrameType.Error) {
						const errText = frame.payload.toString('utf8')
						if (/auth|token|unauth/i.test(errText)) invalidateControlTokenCache(runtimeDir)
						fail(new Error(errText))
						return
					}
				}
			} catch (err) {
				fail(err)
			}
		})
		sock.on('error', fail)
		sock.on('close', () => {
			entry.closed = true
			if (seatWriterPool.get(seatId) === entry) seatWriterPool.delete(seatId)
			if (!authed) reject(new Error('pty.sock closed before auth'))
		})
	})
	seatWriterPool.set(seatId, entry)
	return entry.readyPromise
}

/**
 * Ultra-fast in-process PTY write: reuses the already-open SeatHub `pty.sock` when available
 * (~0.03ms), or a warm per-seat writer socket from `seatWriterPool` (zero race, zero drops).
 */
export async function writeToSeatFast(seatId, bytes, { runtimeDir = defaultRuntimeDir() } = {}) {
	const payload = Buffer.isBuffer(bytes) ? bytes : Buffer.from(String(bytes || ''), 'utf8')
	if (payload.length === 0) return { bytes: 0, via: 'noop' }
	const hub = getActiveSeatHub(seatId)
	if (hub && !hub.ptySock.destroyed) {
		hub.ptySock.write(encodePtyFrame(PtyFrameType.PtyInput, payload, 1))
		if (typeof hub.onClientInput === 'function') {
			hub.onClientInput(seatId, payload.toString('utf8'))
		}
		if (payload.includes(0x0d) || payload.includes(0x0a) || payload.includes(0x03) || payload.includes(0x04)) {
			hub.scheduleHarnessCheck(250)
		}
		return { bytes: payload.length, via: 'seathub' }
	}
	const writer = await getOrOpenSeatWriter(seatId, runtimeDir)
	return new Promise((resolve, reject) => {
		if (writer.closed || !writer.sock || writer.sock.destroyed) {
			reject(new Error('pty writer closed'))
			return
		}
		writer.sock.write(encodePtyFrame(PtyFrameType.PtyInput, payload, 1), (err) => {
			if (err) reject(err)
			else resolve({ bytes: payload.length, via: 'pty.sock' })
		})
	})
}

/**
 * Strip ANSI/VT escape sequences (CSI, OSC, DCS, single-char escapes) while preserving
 * printable text and translating cursor-forward (`\x1b[NC`) into spaces.
 */
function stripTerminalAnsi(input) {
	if (!input) return ''
	return String(input)
		// OSC sequences (BEL or ST terminated)
		.replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, '')
		// DCS / SOS / PM / APC sequences
		.replace(/\x1b[PX^_][\s\S]*?(?:\x1b\\|$)/g, '')
		// Cursor forward -> single space so adjacent columns don't glue together
		.replace(/\x1b\[\d*C/g, ' ')
		// Other CSI sequences
		.replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, '')
		// Two-byte ESC sequences
		.replace(/\x1b[@-Z\\-_]/g, '')
		// Remaining control chars except \n, \r, \t
		.replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/g, '')
}

/**
 * Deduplicate & append `incomingLines` onto `baseLines` by finding the longest matching
 * suffix/prefix overlap (similar to Herdr's overlap stitcher) so alt-screen redraws never
 * explode the passive ring buffer with duplicate viewport frames.
 */
export function mergeVisibleOntoHistory(baseLines, incomingLines) {
	const base = Array.isArray(baseLines) ? baseLines.slice() : []
	const incoming = Array.isArray(incomingLines) ? incomingLines.slice() : []
	while (incoming.length > 0 && incoming[incoming.length - 1] === '') incoming.pop()
	if (incoming.length === 0) return base
	if (base.length === 0) return incoming

	// Trim trailing empty lines from base for overlap matching
	let baseEnd = base.length
	while (baseEnd > 0 && base[baseEnd - 1] === '') baseEnd--
	const effectiveBase = base.slice(0, baseEnd)
	if (effectiveBase.length === 0) return incoming

	// Check if incoming is an exact suffix of effectiveBase already
	const maxOverlap = Math.min(effectiveBase.length, incoming.length, 200)
	let bestOverlap = 0
	for (let k = maxOverlap; k >= 1; k--) {
		let matched = true
		for (let i = 0; i < k; i++) {
			if (effectiveBase[effectiveBase.length - k + i] !== incoming[i]) {
				matched = false
				break
			}
		}
		if (matched) {
			bestOverlap = k
			break
		}
	}
	if (bestOverlap > 0) {
		return effectiveBase.concat(incoming.slice(bestOverlap))
	}
	// If the exact incoming block already appears near the tail of effectiveBase, don't duplicate
	const searchWindowStart = Math.max(0, effectiveBase.length - Math.max(incoming.length * 2, 80))
	if (incoming.length >= 2) {
		for (let idx = effectiveBase.length - incoming.length; idx >= searchWindowStart; idx--) {
			let allSame = true
			for (let j = 0; j < incoming.length; j++) {
				if (effectiveBase[idx + j] !== incoming[j]) {
					allSame = false
					break
				}
			}
			if (allSame) return effectiveBase
		}
	}
	return effectiveBase.concat(incoming)
}

/**
 * Passive, zero-disruption per-seat terminal history ring buffer.
 * Captures both normal scrollback and alt-screen TUI output passively from the PTY stream
 * without EVER injecting mouse wheel scroll events or moving the user's viewport.
 */
export function createPassivePaneHistory({ maxLines = 4000 } = {}) {
	const limit = Math.max(100, Math.min(20000, Number(maxLines) || 4000))
	let lines = []
	let partialLine = ''
	let altScreen = false
	let lastSnapshotSig = ''

	function trimToLimit() {
		if (lines.length > limit) {
			lines = lines.slice(lines.length - limit)
		}
	}

	function pushChunk(rawText) {
		if (!rawText) return
		const str = String(rawText)
		// Track alt-screen enter/leave transitions passively
		const enterIdx = Math.max(
			str.lastIndexOf('\x1b[?1049h'),
			str.lastIndexOf('\x1b[?47h'),
			str.lastIndexOf('\x1b[?1047h')
		)
		const exitIdx = Math.max(
			str.lastIndexOf('\x1b[?1049l'),
			str.lastIndexOf('\x1b[?47l'),
			str.lastIndexOf('\x1b[?1047l')
		)
		if (enterIdx > exitIdx) altScreen = true
		else if (exitIdx > enterIdx) altScreen = false

		const clean = stripTerminalAnsi(str)
		if (!clean) return

		const combined = partialLine + clean
		const parts = combined.split('\n')
		partialLine = parts.pop() || ''

		const completed = []
		for (const rawLine of parts) {
			// Handle carriage-return progress overwrites (`foo\rbar` -> `bar`)
			const crSegments = rawLine.split('\r')
			let finalLine = ''
			for (const seg of crSegments) {
				if (seg.length > 0) finalLine = seg
			}
			completed.push(finalLine.replace(/\s+$/, ''))
		}
		if (completed.length > 0) {
			if (altScreen) {
				// Alt-screen redraws often repaint full viewports; stitch with overlap dedupe
				const nonBlank = completed.filter((l) => l.length > 0)
				if (nonBlank.length > 0) {
					lines = mergeVisibleOntoHistory(lines, nonBlank)
				}
			} else {
				for (const l of completed) {
					lines.push(l)
				}
			}
			trimToLimit()
		}
		if (partialLine.length > 16384) {
			partialLine = partialLine.slice(-4096)
		}
	}

	function pushScreenSnapshot(screenLines) {
		if (!Array.isArray(screenLines) || screenLines.length === 0) return
		const trimmed = screenLines.map((l) => String(l ?? '').replace(/\s+$/, ''))
		while (trimmed.length > 0 && trimmed[trimmed.length - 1] === '') trimmed.pop()
		if (trimmed.length === 0) return
		const sig = `${trimmed.length}:${trimmed[0]}|${trimmed[trimmed.length - 1]}`
		if (sig === lastSnapshotSig) return
		lastSnapshotSig = sig
		lines = mergeVisibleOntoHistory(lines, trimmed)
		trimToLimit()
	}

	function getAllLines() {
		const out = lines.slice()
		const tail = partialLine.split('\r').filter(Boolean).pop()
		if (tail && tail.trim().length > 0) {
			const cleanTail = tail.replace(/\s+$/, '')
			if (out.length === 0 || out[out.length - 1] !== cleanTail) {
				out.push(cleanTail)
			}
		}
		return out
	}

	function snapshot({ lines: maxCount = 0, offset = null, all = false } = {}) {
		const full = getAllLines()
		const total = full.length
		let sliced = full
		let truncated = false
		const hasOffset = offset !== null && offset !== undefined && Number.isFinite(Number(offset))
		const lim = maxCount > 0 ? Math.max(1, Math.floor(Number(maxCount))) : 0
		if (hasOffset) {
			const start = Math.max(0, Math.floor(Number(offset)))
			sliced = lim > 0 ? full.slice(start, start + lim) : full.slice(start)
			truncated = start + sliced.length < total
		} else if (!all && lim > 0 && total > lim) {
			sliced = full.slice(total - lim)
			truncated = true
		}
		return {
			total_lines: total,
			alt_screen: altScreen,
			truncated,
			lines: sliced,
			text: sliced.join('\n')
		}
	}

	return {
		pushChunk,
		pushScreenSnapshot,
		getAllLines,
		snapshot,
		isAltScreen: () => altScreen
	}
}

const MAX_PASSIVE_HISTORY_SEATS = 128
const seatPassiveHistoryMap = new Map()

function getOrCreateSeatPassiveHistory(seatId) {
	if (!seatId) return null
	let h = seatPassiveHistoryMap.get(seatId)
	if (h) {
		// Refresh LRU order
		seatPassiveHistoryMap.delete(seatId)
		seatPassiveHistoryMap.set(seatId, h)
		return h
	}
	h = createPassivePaneHistory({ maxLines: 4000 })
	seatPassiveHistoryMap.set(seatId, h)
	if (seatPassiveHistoryMap.size > MAX_PASSIVE_HISTORY_SEATS) {
		const oldest = seatPassiveHistoryMap.keys().next().value
		if (oldest) seatPassiveHistoryMap.delete(oldest)
	}
	return h
}

export function recordSeatPassiveOutput(seatId, rawText) {
	const h = getOrCreateSeatPassiveHistory(seatId)
	if (h) h.pushChunk(rawText)
}

export function readSeatPassiveHistory(seatId, opts = {}) {
	const h = seatPassiveHistoryMap.get(seatId)
	if (!h) {
		return { total_lines: 0, alt_screen: false, truncated: false, lines: [], text: '' }
	}
	return h.snapshot(opts)
}

/**
 * Warm incremental `screen_state` cache pool (`seatScreenPool`).
 * Subscribes once per recently-read seat to `lattice daemon`'s binary `ScreenSnapshot` +
 * incremental `ScreenDiff` stream (auto-closed after 30s idle), turning repeated
 * `readSeatScreenLines()` / `lattice agent read` / `waitSeat` calls from ~6.75ms
 * socket round-trips into ~0.005ms RAM reads with 100% live accuracy.
 */
const seatScreenPool = new Map()

function getOrOpenSeatScreen(seatId, runtimeDir, timeoutMs = 1500) {
	const existing = seatScreenPool.get(seatId)
	if (existing && !existing.closed && existing.sock && !existing.sock.destroyed) {
		if (existing.idleTimer) clearTimeout(existing.idleTimer)
		existing.idleTimer = setTimeout(() => existing.close(), 30000)
		existing.idleTimer.unref?.()
		if (existing.lines !== null) {
			return Promise.resolve(existing.lines.slice())
		}
		return existing.readyPromise
	}

	const entry = {
		sock: null,
		closed: false,
		lines: null,
		idleTimer: null,
		readyPromise: null,
		close() {
			if (this.closed) return
			this.closed = true
			if (this.idleTimer) clearTimeout(this.idleTimer)
			if (seatScreenPool.get(seatId) === this) seatScreenPool.delete(seatId)
			try {
				this.sock?.end()
			} catch {
				/* ignore */
			}
		}
	}

	entry.readyPromise = new Promise((resolve, reject) => {
		let token
		try {
			token = readControlTokenCached(runtimeDir)
		} catch (err) {
			entry.close()
			reject(err)
			return
		}
		let sock
		try {
			sock = connectDaemonPty(runtimeDir)
		} catch (err) {
			entry.close()
			reject(err)
			return
		}
		entry.sock = sock
		const parser = new PtyFrameParser()
		let settled = false
		const timer = setTimeout(() => {
			if (!settled) {
				settled = true
				entry.close()
				reject(new Error('timeout reading screen'))
			}
		}, timeoutMs)
		const fail = (err) => {
			clearTimeout(timer)
			entry.close()
			if (!settled) {
				settled = true
				reject(err)
			}
		}
		sock.on(socketReadyEvent(sock), () => {
			const auth = Buffer.from(
				JSON.stringify({ control_token: token, seat_id: seatId, mode: 'screen_state' }),
				'utf8'
			)
			sock.write(encodePtyFrame(PtyFrameType.AuthAttach, auth, 0))
		})
		sock.on('data', (chunk) => {
			try {
				for (const frame of parser.push(chunk)) {
					if (frame.frameType === PtyFrameType.ScreenSnapshot) {
						const decoded = decodeScreenSnapshotPlain(frame.payload)
						entry.lines = decoded?.lines ? decoded.lines.slice() : []
						getOrCreateSeatPassiveHistory(seatId)?.pushScreenSnapshot(entry.lines)
						if (!settled) {
							settled = true
							clearTimeout(timer)
							entry.idleTimer = setTimeout(() => entry.close(), 30000)
							entry.idleTimer.unref?.()
							resolve(entry.lines.slice())
						}
					} else if (frame.frameType === PtyFrameType.ScreenDiff && entry.lines) {
						const diff = decodeScreenDiffPlain(frame.payload)
						if (diff) {
							if (diff.rows > 0 && entry.lines.length > diff.rows) {
								entry.lines.length = diff.rows
							}
							for (const ch of diff.rows_changed) {
								while (entry.lines.length <= ch.row) entry.lines.push('')
								entry.lines[ch.row] = ch.text
							}
							getOrCreateSeatPassiveHistory(seatId)?.pushScreenSnapshot(entry.lines)
						}
					} else if (frame.frameType === PtyFrameType.Error || frame.frameType === PtyFrameType.StreamEof) {
						fail(new Error(frame.payload.toString('utf8') || 'seat error'))
						return
					}
				}
			} catch (err) {
				fail(err)
			}
		})
		sock.on('error', fail)
		sock.on('close', () => {
			clearTimeout(timer)
			entry.closed = true
			if (seatScreenPool.get(seatId) === entry) seatScreenPool.delete(seatId)
			if (!settled) {
				settled = true
				reject(new Error('pty.sock closed before snapshot'))
			}
		})
	})

	seatScreenPool.set(seatId, entry)
	return entry.readyPromise
}

/**
 * Read visible screen plain-text lines for a seat (~0.005ms from warm incremental `seatScreenPool`).
 */
export function readSeatScreenLines(seatId, { runtimeDir = defaultRuntimeDir(), timeoutMs = 1500 } = {}) {
	return getOrOpenSeatScreen(seatId, runtimeDir, timeoutMs)
}

/**
 * Subscribe to raw PTY output chunks for a seat (in-process zero-connect via SeatHub when warm,
 * otherwise opens a dedicated `pty.sock` stream). Returns an unsubscribe function.
 */
export function subscribeSeatOutput(seatId, onChunk, { runtimeDir = defaultRuntimeDir() } = {}) {
	const hub = getActiveSeatHub(seatId)
	if (hub) {
		hub.outputListeners.add(onChunk)
		return () => {
			hub.outputListeners.delete(onChunk)
		}
	}
	let token
	try {
		token = readControlTokenCached(runtimeDir)
	} catch {
		return () => {}
	}
	let sock
	try {
		sock = connectDaemonPty(runtimeDir)
	} catch {
		return () => {}
	}
	const parser = new PtyFrameParser()
	let closed = false
	sock.on(socketReadyEvent(sock), () => {
		const auth = Buffer.from(
			JSON.stringify({ control_token: token, seat_id: seatId, mode: 'raw_pty' }),
			'utf8'
		)
		sock.write(encodePtyFrame(PtyFrameType.AuthAttach, auth, 0))
	})
	sock.on('data', (chunk) => {
		if (closed) return
		try {
			for (const frame of parser.push(chunk)) {
				if (frame.frameType === PtyFrameType.PtyOutput) {
					onChunk(frame.payload.toString('utf8'))
				}
			}
		} catch {
			/* ignore */
		}
	})
	sock.on('error', () => {})
	return () => {
		closed = true
		if (!sock.destroyed) sock.destroy()
	}
}

export function closeSeatHub(seatId) {
	const hub = activeSeatHubs.get(seatId)
	if (hub) hub.shutdown()
	seatWriterPool.get(seatId)?.close()
	seatScreenPool.get(seatId)?.close()
	seatPassiveHistoryMap.delete(seatId)
}

export function isInvalidPtyError(err) {
	const msg = String(err instanceof Error ? err.message : err || '')
	return /no active pty|seat .* not found|NOT_FOUND|invalid pty|pty writer closed|pty\.sock closed before auth/i.test(
		msg
	)
}

/**
 * Fast (~1ms UDS) liveness probe against `pty.sock` for a single seat.
 * Distinguishes:
 *   - `{ alive: true }` (active PTY attached and not EOF)
 *   - `{ alive: false, reason: 'invalid_pty', detail }` (daemon has no PTY for seat_id)
 *   - `{ alive: false, reason: 'exited' }` (PTY child already exited; immediate StreamEof)
 *   - `{ alive: true, skipped: true }` (daemon socket temporarily unreachable; never falsely prune!)
 */
export function probeSeatPtyAlive(seatId, { runtimeDir = defaultRuntimeDir(), timeoutMs = 600 } = {}) {
	return new Promise((resolve) => {
		let token
		try {
			token = readControlTokenCached(runtimeDir)
		} catch {
			resolve({ alive: true, skipped: true })
			return
		}
		let sock
		try {
			sock = connectDaemonPty(runtimeDir)
		} catch {
			resolve({ alive: true, skipped: true })
			return
		}
		const parser = new PtyFrameParser()
		let settled = false
		let okTimer = null
		const finish = (res) => {
			if (settled) return
			settled = true
			if (okTimer) clearTimeout(okTimer)
			clearTimeout(hardTimer)
			try {
				sock.destroy()
			} catch {
				/* ignore */
			}
			resolve(res)
		}
		const hardTimer = setTimeout(() => finish({ alive: true, skipped: true }), timeoutMs)
		hardTimer.unref?.()
		sock.on(socketReadyEvent(sock), () => {
			const auth = Buffer.from(
				JSON.stringify({ control_token: token, seat_id: seatId, mode: 'raw_pty' }),
				'utf8'
			)
			sock.write(encodePtyFrame(PtyFrameType.AuthAttach, auth, 0))
		})
		sock.on('data', (chunk) => {
			try {
				for (const frame of parser.push(chunk)) {
					if (frame.frameType === PtyFrameType.Error) {
						const errText = frame.payload.toString('utf8')
						if (/auth|token|unauth/i.test(errText)) {
							invalidateControlTokenCache(runtimeDir)
							finish({ alive: true, skipped: true })
							return
						}
						finish({ alive: false, reason: 'invalid_pty', detail: errText })
						return
					}
					if (frame.frameType === PtyFrameType.StreamEof) {
						finish({ alive: false, reason: 'exited' })
						return
					}
					if (frame.frameType === PtyFrameType.AuthOk) {
						// Give the daemon 20ms to emit immediate StreamEof if the child already exited
						okTimer = setTimeout(() => finish({ alive: true }), 20)
						okTimer.unref?.()
					}
				}
			} catch {
				finish({ alive: true, skipped: true })
			}
		})
		sock.on('error', () => finish({ alive: true, skipped: true }))
		sock.on('close', () => finish({ alive: true, skipped: true }))
	})
}

function fetchReadOnlySnapshotAnsi(seatId, runtimeDir, token, timeoutMs = 2500) {
	return new Promise((resolve) => {
		let sock
		try {
			sock = connectDaemonPty(runtimeDir)
		} catch {
			resolve(null)
			return
		}
		const parser = new PtyFrameParser()
		let settled = false
		const done = (val) => {
			if (settled) return
			settled = true
			clearTimeout(timer)
			if (!sock.destroyed) sock.destroy()
			resolve(val)
		}
		const timer = setTimeout(() => done(null), timeoutMs)
		sock.on(socketReadyEvent(sock), () => {
			const payload = Buffer.from(
				JSON.stringify({
					control_token: token,
					seat_id: seatId,
					mode: 'raw_pty'
				}),
				'utf8'
			)
			sock.write(encodePtyFrame(PtyFrameType.AuthAttach, payload, 0))
		})
		sock.on('data', (chunk) => {
			try {
				for (const frame of parser.push(chunk)) {
					if (frame.frameType === PtyFrameType.ScreenSnapshot) {
						done(decodeScreenSnapshotToAnsi(frame.payload))
						return
					}
					if (frame.frameType === PtyFrameType.Error || frame.frameType === PtyFrameType.StreamEof) {
						done(null)
						return
					}
				}
			} catch {
				done(null)
			}
		})
		sock.on('error', () => done(null))
		sock.on('close', () => done(null))
	})
}

async function fetchReadOnlySnapshotAnsiWithRetry(seatId, runtimeDir, token, fallback = null) {
	const first = await fetchReadOnlySnapshotAnsi(seatId, runtimeDir, token, 2200)
	if (first) return first
	await new Promise((r) => setTimeout(r, 80))
	const second = await fetchReadOnlySnapshotAnsi(seatId, runtimeDir, token, 2500)
	return second || fallback
}

/**
 * Sticky multi-viewer PTY geometry election (`selectGeometryWinner`).
 *
 * Prevents window tearing when multiple users view or pass through the same harness:
 *   1. If `currentWinner` is still live & non-observing, it KEEPS geometry ownership unless
 *      another visible client has a STRICTLY HIGHER explicit interaction `activityStamp`
 *      (real typing `input` or deliberate terminal click `focus`).
 *   2. Passive joins, tab switches (`observe: true -> false`), `resync` on alt-tab, and
 *      window/font `resize` events leave `activityStamp` unchanged so they NEVER steal
 *      geometry from an incumbent viewer.
 *   3. When `currentWinner` leaves or hides, ownership hands cleanly to the remaining
 *      visible viewer with the highest `activityStamp`, breaking ties by earliest `joinedAt`
 *      (longest-present viewer, never a transient newcomer).
 */
export function selectGeometryWinner(clients, currentWinner = null) {
	const isEligible = (c) =>
		Boolean(c && !c.closed && !c.observe && c.wantCols >= 10 && c.wantRows >= 4)

	const stickyWinner = isEligible(currentWinner) ? currentWinner : null
	let winner = stickyWinner
	let visibleCount = 0

	for (const c of clients) {
		if (!isEligible(c)) continue
		visibleCount++
		if (!winner) {
			winner = c
			continue
		}
		if (c === winner) continue
		const cStamp = c.activityStamp || 0
		const wStamp = winner.activityStamp || 0
		if (cStamp > wStamp) {
			winner = c
		} else if (
			winner !== stickyWinner &&
			cStamp === wStamp &&
			(c.joinedAt || 0) < (winner.joinedAt || 0)
		) {
			winner = c
		}
	}

	return { winner, visibleCount }
}

function getOrCreateSeatHub({ seatId, runtimeDir, token, initialCols, initialRows, observe, detectLiveProgram, onRawOutput, onHarnessChange }) {
	const existing = activeSeatHubs.get(seatId)
	if (existing && !existing.closed) {
		if (detectLiveProgram && !existing.detectLiveProgram) existing.detectLiveProgram = detectLiveProgram
		if (onRawOutput && !existing.onRawOutput) existing.onRawOutput = onRawOutput
		if (onHarnessChange && !existing.onHarnessChange) existing.onHarnessChange = onHarnessChange
		return existing
	}

	const ptySock = connectDaemonPty(runtimeDir)
	const ptyParser = new PtyFrameParser()
	const hub = {
		seatId,
		runtimeDir,
		token,
		ptySock,
		clients: new Set(),
		outputListeners: new Set(),
		closed: false,
		ready: false,
		lastSnapshot: null,
		currentCols: initialCols,
		currentRows: initialRows,
		lastDetectedProgram: null,
		harnessCheckTimer: null,
		harnessCheckForceScreen: false,
		detectLiveProgram,
		onRawOutput,
		onHarnessChange,
		onClientInput: null,
		broadcast(obj, exclude = null) {
			const serialized = JSON.stringify(obj)
			const frame = encodeWsFrame(0x1, serialized)
			for (const c of Array.from(this.clients)) {
				if (c === exclude || c.closed || c.socket.destroyed) continue
				if (typeof c.isViewAllowed === 'function' && !c.isViewAllowed()) {
					c.revokeForViewPolicy?.()
					continue
				}
				if (!c.initialized && obj.type === 'data') {
					c.queuedFrames.push(frame)
					if (c.queuedFrames.length > 512) c.queuedFrames.shift()
					continue
				}
				try {
					c.socket.write(frame)
				} catch {
					/* ignore */
				}
			}
		},
		broadcastPtyChunk(rawPayload, getTextFallback) {
			let binFrame = null
			let textFrame = null
			for (const c of Array.from(this.clients)) {
				if (c.closed || c.socket.destroyed) continue
				if (typeof c.isViewAllowed === 'function' && !c.isViewAllowed()) {
					c.revokeForViewPolicy?.()
					continue
				}
				// Backpressure protection: skip intermediate streaming frames if a slow WAN/mobile
				// viewer has >2 MiB queued on its socket so it never lags seconds behind live output.
				if (c.initialized && c.socket.writableLength > 2 * 1024 * 1024) continue
				const frame = c.binaryMode
					? (binFrame ||= encodeWsFrame(0x2, rawPayload))
					: (textFrame ||= encodeWsFrame(0x1, JSON.stringify({ type: 'data', data: getTextFallback() })))
				if (!c.initialized) {
					c.queuedFrames.push(frame)
					if (c.queuedFrames.length > 512) c.queuedFrames.shift()
					continue
				}
				try {
					c.socket.write(frame)
				} catch {
					/* ignore */
				}
			}
		},
		sendPtyResize(c, r, forceBounce = false) {
			if (this.closed || this.ptySock.destroyed) return
			const cols = Math.max(10, Math.min(500, Math.floor(c)))
			const rows = Math.max(4, Math.min(200, Math.floor(r)))
			const changed = cols !== this.currentCols || rows !== this.currentRows
			this.currentCols = cols
			this.currentRows = rows
			if (changed || forceBounce) {
				const payload = Buffer.allocUnsafe(4)
				payload.writeUInt16BE(cols, 0)
				payload.writeUInt16BE(rows, 2)
				this.ptySock.write(encodePtyFrame(PtyFrameType.PtyResize, payload, 1))
			}
			// Keep every attached viewer's xterm grid matched to the authoritative PTY size
			let visibleCount = 0
			for (const cl of this.clients) {
				if (!cl.closed && !cl.observe) visibleCount++
			}
			for (const cl of this.clients) {
				if (cl.closed || cl.socket.destroyed) continue
				const isOwner = this.activeWinner === cl
				if (cl.ackCols === cols && cl.ackRows === rows && cl.ackOwner === isOwner && cl.ackViewers === visibleCount) {
					continue
				}
				cl.ackCols = cols
				cl.ackRows = rows
				cl.ackOwner = isOwner
				cl.ackViewers = visibleCount
				try {
					cl.socket.write(
						encodeWsFrame(
							0x1,
							JSON.stringify({ type: 'geometry', cols, rows, owner: isOwner, viewers: visibleCount })
						)
					)
				} catch {
					/* ignore */
				}
			}
		},
		recomputeGeometry(forceBounce = false) {
			if (this.closed || this.ptySock.destroyed) return false
			const { winner, visibleCount } = selectGeometryWinner(this.clients, this.activeWinner)
			if (!winner) {
				this.activeWinner = null
				return false
			}
			const cols = winner.wantCols
			const rows = winner.wantRows
			this.activeWinner = winner
			if (cols !== this.currentCols || rows !== this.currentRows || forceBounce) {
				this.sendPtyResize(cols, rows, forceBounce)
				return true
			} else if (this.currentCols && this.currentRows) {
				for (const cl of this.clients) {
					if (cl.closed || cl.observe || cl.socket.destroyed || cl.wantCols < 10 || cl.wantRows < 4) continue
					const isOwner = this.activeWinner === cl
					if (
						cl.ackCols === this.currentCols &&
						cl.ackRows === this.currentRows &&
						cl.ackOwner === isOwner &&
						cl.ackViewers === visibleCount
					) {
						continue
					}
					cl.ackCols = this.currentCols
					cl.ackRows = this.currentRows
					cl.ackOwner = isOwner
					cl.ackViewers = visibleCount
					try {
						cl.socket.write(
							encodeWsFrame(
								0x1,
								JSON.stringify({
									type: 'geometry',
									cols: this.currentCols,
									rows: this.currentRows,
									owner: isOwner,
									viewers: visibleCount
								})
							)
						)
					} catch {
						/* ignore */
					}
				}
			}
			return false
		},
		async checkLiveHarness(forceScreen = false) {
			if (this.closed || !this.detectLiveProgram) return
			try {
				const prog = await this.detectLiveProgram(seatId, forceScreen)
				if (prog && prog !== this.lastDetectedProgram) {
					this.lastDetectedProgram = prog
					this.broadcast({ type: 'harness', seat_id: seatId, program: prog })
					try {
						this.onHarnessChange?.(seatId, prog)
					} catch {
						/* ignore */
					}
				}
			} catch {
				/* ignore transient /proc errors */
			}
		},
		scheduleHarnessCheck(delayMs = 250, forceScreen = false) {
			if (this.closed || !this.detectLiveProgram) return
			if (forceScreen) this.harnessCheckForceScreen = true
			if (this.harnessCheckTimer) return
			this.harnessCheckTimer = setTimeout(() => {
				this.harnessCheckTimer = null
				const wantScreen = this.harnessCheckForceScreen
				this.harnessCheckForceScreen = false
				void this.checkLiveHarness(wantScreen)
			}, delayMs)
		},
		shutdown() {
			if (this.closed) return
			this.closed = true
			if (activeSeatHubs.get(seatId) === this) activeSeatHubs.delete(seatId)
			if (this.harnessCheckTimer) clearTimeout(this.harnessCheckTimer)
			this.harnessCheckTimer = null
			if (!this.ptySock.destroyed) this.ptySock.destroy()
			for (const c of Array.from(this.clients)) {
				c.shutdown()
			}
		}
	}

	activeSeatHubs.set(seatId, hub)

	ptySock.on(socketReadyEvent(ptySock), () => {
		const attachObj = {
			control_token: token,
			seat_id: seatId,
			mode: 'raw_pty'
		}
		if (!observe && initialCols && initialRows) {
			attachObj.cols = initialCols
			attachObj.rows = initialRows
		}
		ptySock.write(encodePtyFrame(PtyFrameType.AuthAttach, Buffer.from(JSON.stringify(attachObj), 'utf8'), 0))
	})

	ptySock.on('data', (chunk) => {
		let frames
		try {
			frames = ptyParser.push(chunk)
		} catch (err) {
			hub.broadcast({ type: 'error', message: err.message })
			hub.shutdown()
			return
		}
		// Coalesce consecutive PtyOutput frames decoded in one socket read into ONE WS binary frame
		// (cuts WS framing & Tailcat packet overhead significantly during rapid TUI redraws).
		const pendingPtyPayloads = []
		const flushPendingPty = () => {
			if (pendingPtyPayloads.length === 0) return
			const combined =
				pendingPtyPayloads.length === 1 ? pendingPtyPayloads[0] : Buffer.concat(pendingPtyPayloads)
			pendingPtyPayloads.length = 0
			let decodedText = null
			const getText = () => (decodedText === null ? (decodedText = combined.toString('utf8')) : decodedText)
			hub.broadcastPtyChunk(combined, getText)
			// Passively accumulate full history (normal + alt-screen) with zero visual scroll disruption
			recordSeatPassiveOutput(seatId, getText())
			if (hub.outputListeners.size > 0) {
				const text = getText()
				for (const listener of Array.from(hub.outputListeners)) {
					try {
						listener(text)
					} catch {
						/* ignore */
					}
				}
			}
			const hasEsc = combined.includes(0x1b)
			let oscList = []
			let forceScreenCheck = false
			if (hasEsc) {
				const text = getText()
				oscList = parseOsc7501FromRawChunk(text)
				for (const st of oscList) {
					hub.broadcast({ type: 'status', seat_id: seatId, status: st })
				}
				if (text.includes('\x1b[?1049') || text.includes('\x1b]0;') || text.includes('\x1b]2;')) {
					forceScreenCheck = true
				}
			}
			if (typeof hub.onRawOutput === 'function') {
				hub.onRawOutput(seatId, hasEsc ? getText() : '', oscList, hub.lastDetectedProgram)
			}
			if (forceScreenCheck) {
				hub.scheduleHarnessCheck(120, true)
			} else if (hasEsc) {
				hub.scheduleHarnessCheck(500, false)
			}
		}

		for (const frame of frames) {
			if (frame.frameType === PtyFrameType.PtyOutput) {
				pendingPtyPayloads.push(frame.payload)
				continue
			}
			flushPendingPty()
			if (frame.frameType === PtyFrameType.AuthOk) {
				let processAlive = true
				try {
					const okPayload = JSON.parse(frame.payload.toString('utf8'))
					if (okPayload && okPayload.process_alive === false) processAlive = false
				} catch {
					/* ignore */
				}
				hub.processAlive = processAlive
				hub.broadcast({ type: 'attached', seat_id: seatId, mode: 'raw_pty', features: ['ping'], process_alive: processAlive })
			} else if (frame.frameType === PtyFrameType.ScreenSnapshot) {
				hub.ready = true
				const decoded = decodeScreenSnapshotToAnsi(frame.payload)
				if (decoded) {
					hub.lastSnapshot = decoded
					hub.currentCols = decoded.cols
					hub.currentRows = decoded.rows
					const { winner, visibleCount } = selectGeometryWinner(hub.clients, hub.activeWinner)
					if (winner) hub.activeWinner = winner
					for (const c of Array.from(hub.clients)) {
						if (typeof c.isViewAllowed === 'function' && !c.isViewAllowed()) {
							c.revokeForViewPolicy?.()
							continue
						}
						if (!c.initialized) {
							c.initialized = true
							c.ackCols = decoded.cols
							c.ackRows = decoded.rows
							c.ackOwner = hub.activeWinner === c
							c.ackViewers = visibleCount
							c.send({
								type: 'init',
								cols: decoded.cols,
								rows: decoded.rows,
								cursor_x: decoded.cursorX,
								cursor_y: decoded.cursorY,
								owner: hub.activeWinner === c,
								viewers: visibleCount,
								data: decoded.ansi
							})
							c.flushQueue()
						}
					}
				} else {
					// Never leave waiting clients stuck uninitialized if a snapshot frame fails to decode
					for (const c of hub.clients) {
						if (!c.initialized) {
							c.initialized = true
							c.flushQueue()
						}
					}
				}
				// Only resize PTY if the attaching client's size differs from the snapshot size;
				// never force a redundant SIGWINCH bounce on initial load!
				hub.recomputeGeometry(false)
				if (hub.detectLiveProgram) {
					void hub.checkLiveHarness()
				}
				if (hub.processAlive === false) {
					hub.broadcast({ type: 'eof', reason: 'process_exited' })
					hub.shutdown()
				}
			} else if (frame.frameType === PtyFrameType.StreamEof) {
				hub.broadcast({ type: 'eof' })
				hub.shutdown()
			} else if (frame.frameType === PtyFrameType.Error) {
				const errText = frame.payload.toString('utf8')
				if (/auth|token|unauth/i.test(errText)) invalidateControlTokenCache(runtimeDir)
				hub.broadcast({ type: 'error', message: errText })
				if (/not found|unknown seat|missing seat/i.test(errText)) {
					const reason = Buffer.from('Seat not found', 'utf8')
					const closePayload = Buffer.allocUnsafe(2 + reason.length)
					closePayload.writeUInt16BE(4004, 0)
					reason.copy(closePayload, 2)
					const closeFrame = encodeWsFrame(0x8, closePayload)
					for (const cl of hub.clients) {
						try {
							if (!cl.socket.destroyed) cl.socket.write(closeFrame)
						} catch {
							/* ignore */
						}
					}
				}
				hub.shutdown()
			}
		}
		flushPendingPty()
	})

	ptySock.on('error', (err) => {
		hub.broadcast({ type: 'error', message: `pty.sock error: ${err.message}` })
		hub.shutdown()
	})
	ptySock.on('close', () => hub.shutdown())

	return hub
}

const MAX_PTY_WS_CLIENTS = 128
let activePtyWsClients = 0

/**
 * Handle a browser WebSocket upgrade for `/ws/raw?seat_id=<id>&cols=<c>&rows=<r>`
 * by attaching to the shared multiplexed `SeatHub` for `seatId`.
 */
export function handleRawPtyWs(
	req,
	socket,
	head,
	{
		seatId,
		cols = 120,
		rows = 36,
		observe = false,
		binary = false,
		runtimeDir = defaultRuntimeDir(),
		detectLiveProgram = null,
		onRawOutput = null,
		onHarnessChange = null,
		onClientInput = null,
		registerRevoke = null,
		isInputAllowed = null,
		isViewAllowed = null
	}
) {
	socket.setNoDelay(true)
	const key = req.headers['sec-websocket-key']
	if (!key || !seatId) {
		socket.write('HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}
	if (activePtyWsClients >= MAX_PTY_WS_CLIENTS) {
		socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}

	let token
	try {
		token = readControlTokenCached(runtimeDir)
	} catch {
		socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}

	const checkInputAllowed = () => (typeof isInputAllowed !== 'function' ? true : Boolean(isInputAllowed()))
	const checkViewAllowed = () => (typeof isViewAllowed !== 'function' ? true : Boolean(isViewAllowed()))
	const initialObserve = Boolean(observe) || !checkInputAllowed()
	const cleanCols = Math.max(10, Math.min(500, Number(cols) || 120))
	const cleanRows = Math.max(4, Math.min(200, Number(rows) || 36))
	const wsParser = new WsFrameParser()
	let unsubRevoke = null

	let hub
	try {
		hub = getOrCreateSeatHub({
			seatId,
			runtimeDir,
			token,
			initialCols: initialObserve ? null : cleanCols,
			initialRows: initialObserve ? null : cleanRows,
			observe: initialObserve,
			detectLiveProgram,
			onRawOutput,
			onHarnessChange
		})
	} catch {
		socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}
	if (onClientInput && !hub.onClientInput) hub.onClientInput = onClientInput

	const accept = wsAcceptKey(key)
	socket.write(
		`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`
	)

	const client = {
		socket,
		closed: false,
		initialized: false,
		observe: initialObserve,
		binaryMode: Boolean(binary),
		wantCols: cleanCols,
		wantRows: cleanRows,
		ackCols: 0,
		ackRows: 0,
		// Start passive (`0`) so joining or peeking never steals PTY geometry from an incumbent viewer
		activityStamp: 0,
		joinedAt: Date.now(),
		alive: true,
		pingTimer: null,
		queuedFrames: [],
		isViewAllowed: typeof isViewAllowed === 'function' ? isViewAllowed : null,
		revokeForViewPolicy() {
			if (this.closed) return
			sendViewDeniedAndClose(socket, (opts) => this.shutdown(opts))
		},
		send(obj) {
			if (this.closed || socket.destroyed) return
			try {
				socket.write(encodeWsFrame(0x1, JSON.stringify(obj)))
			} catch {
				/* ignore */
			}
		},
		flushQueue() {
			if (this.closed || socket.destroyed || this.queuedFrames.length === 0) return
			if (!checkViewAllowed()) {
				this.revokeForViewPolicy()
				return
			}
			const batch = this.queuedFrames
			this.queuedFrames = []
			for (const frame of batch) {
				try {
					socket.write(frame)
				} catch {
					break
				}
			}
		},
		shutdown({ graceful = false } = {}) {
			if (this.closed) return
			this.closed = true
			activePtyWsClients = Math.max(0, activePtyWsClients - 1)
			if (this.pingTimer) {
				clearInterval(this.pingTimer)
				this.pingTimer = null
			}
			unsubRevoke?.()
			unsubRevoke = null
			hub.clients.delete(this)
			if (!socket.destroyed) {
				if (graceful) {
					try {
						socket.end()
					} catch {
						/* ignore */
					}
					const killTimer = setTimeout(() => {
						if (!socket.destroyed) socket.destroy()
					}, 50)
					killTimer.unref?.()
				} else {
					socket.destroy()
				}
			}
			if (hub.clients.size === 0) {
				hub.shutdown()
			} else {
				// Immediately expand geometry back to remaining visible viewer(s)!
				hub.recomputeGeometry(false)
			}
		}
	}

	activePtyWsClients += 1

	// Keep proxies alive every 25s and tolerate 1 throttled ping before reaping after 2 missed pongs (50s)
	client.missedPings = 0
	client.pingTimer = setInterval(() => {
		if (client.closed || socket.destroyed) {
			client.shutdown()
			return
		}
		if (!checkViewAllowed()) {
			client.revokeForViewPolicy()
			return
		}
		if (!client.alive) {
			client.missedPings += 1
			if (client.missedPings >= 2) {
				client.shutdown()
				return
			}
		} else {
			client.missedPings = 0
		}
		client.alive = false
		try {
			socket.write(encodeWsFrame(0x9, Buffer.alloc(0)))
		} catch {
			client.shutdown()
		}
	}, 25000)
	client.pingTimer.unref?.()

	hub.clients.add(client)

	if (typeof registerRevoke === 'function') {
		unsubRevoke = registerRevoke(() => {
			try {
				const reason = Buffer.from('Device access revoked', 'utf8')
				const payload = Buffer.allocUnsafe(2 + reason.length)
				payload.writeUInt16BE(1008, 0)
				reason.copy(payload, 2)
				if (!socket.destroyed) socket.write(encodeWsFrame(0x8, payload))
			} catch {
				/* ignore */
			}
			client.shutdown()
		})
	}

	let resyncInFlight = false
	let lastResyncAt = 0
	const sendFreshSnapshot = () => {
		if (!checkViewAllowed()) {
			client.revokeForViewPolicy()
			return
		}
		const now = Date.now()
		if (resyncInFlight || (client.initialized && now - lastResyncAt < 250)) {
			return
		}
		resyncInFlight = true
		lastResyncAt = now
		void fetchReadOnlySnapshotAnsiWithRetry(seatId, runtimeDir, token, hub.lastSnapshot)
			.then((decoded) => {
				if (client.closed) return
				if (!checkViewAllowed()) {
					client.revokeForViewPolicy()
					return
				}
				client.initialized = true
				if (decoded) {
					hub.lastSnapshot = decoded
					const { winner, visibleCount } = selectGeometryWinner(hub.clients, hub.activeWinner)
					if (winner) hub.activeWinner = winner
					const isOwner = hub.activeWinner === client
					client.ackCols = decoded.cols
					client.ackRows = decoded.rows
					client.ackOwner = isOwner
					client.ackViewers = visibleCount
					client.send({
						type: 'init',
						cols: decoded.cols,
						rows: decoded.rows,
						cursor_x: decoded.cursorX,
						cursor_y: decoded.cursorY,
						owner: isOwner,
						viewers: visibleCount,
						data: decoded.ansi
					})
					client.flushQueue()
					hub.recomputeGeometry(false)
				} else {
					client.flushQueue()
					hub.recomputeGeometry(false)
				}
				if (hub.lastDetectedProgram) {
					client.send({ type: 'harness', seat_id: seatId, program: hub.lastDetectedProgram })
				}
			})
			.finally(() => {
				resyncInFlight = false
			})
	}

	// If joining an already-active SeatHub (2nd+ user on the same tab!), fetch a read-only
	// snapshot (with retry + lastSnapshot fallback) while queuing live output bytes, send `init`,
	// flush queued bytes, then sync geometry!
	if (hub.ready) {
		client.send({ type: 'attached', seat_id: seatId, mode: 'raw_pty', features: ['ping', 'resync'] })
		sendFreshSnapshot()
	}

	const denyMeshInput = () => {
		const wasWinner = hub.activeWinner === client
		client.observe = true
		client.send({
			type: 'error',
			code: 'MESH_POLICY_DENIED',
			policy_key: 'panes_input',
			message:
				'Blocked by remote node Mesh RBAC policy (panes_input=off). Run `lattice policy set panes_input on` locally on that node to enable.'
		})
		if (wasWinner) hub.recomputeGeometry(false)
	}

	const handleClientData = (chunk) => {
		if (!checkViewAllowed()) {
			client.revokeForViewPolicy()
			return
		}
		let frames
		try {
			frames = wsParser.push(chunk)
		} catch {
			client.shutdown()
			return
		}
		for (const frame of frames) {
			client.alive = true
			client.missedPings = 0
			if (frame.opcode === 0x8) {
				client.shutdown()
				return
			}
			if (frame.opcode === 0x9) {
				if (!socket.destroyed) socket.write(encodeWsFrame(0x0a, frame.payload))
				continue
			}
			if (frame.opcode === 0x0a) {
				continue
			}
			if (frame.opcode !== 0x1) continue
			let msg
			try {
				msg = JSON.parse(frame.payload.toString('utf8'))
			} catch {
				continue
			}
			if (msg.type === 'ping') {
				client.send({ type: 'pong', id: msg.id ?? null, ts: Date.now() })
				continue
			}
			if (hub.closed || hub.ptySock.destroyed) continue
			const inputAllowed = checkInputAllowed()
			if (
				!inputAllowed &&
				(msg.type === 'input' ||
					msg.type === 'keys' ||
					msg.type === 'paste' ||
					msg.type === 'scroll' ||
					msg.type === 'focus')
			) {
				denyMeshInput()
				continue
			}
			if ((msg.type === 'input' || msg.type === 'keys') && typeof msg.data === 'string') {
				if (msg.data.charCodeAt(0) === 0x1b && TERMINAL_AUTO_RESPONSE_RE.test(msg.data)) {
					continue
				}
				if (client.observe) {
					// Real non-auto-response user typing promotes a returning tab out of observe mode
					// immediately so keystrokes after returning from a background tab are NEVER dropped.
					client.observe = false
				}
				const wasWinner = hub.activeWinner === client
				client.activityStamp = ++globalActivitySeq
				const bytes = Buffer.from(msg.data, 'utf8')
				if (bytes.length > 0 && bytes.length <= 256 * 1024) {
					hub.ptySock.write(encodePtyFrame(PtyFrameType.PtyInput, bytes, 1))
					if (typeof onClientInput === 'function') onClientInput(seatId, msg.data)
					if (msg.data.includes('\r') || msg.data.includes('\n') || msg.data.includes('\x03') || msg.data.includes('\x04')) {
						hub.scheduleHarnessCheck(250)
					}
				}
				// Only recompute geometry if this client wasn't already the active geometry owner
				if (!wasWinner) {
					hub.recomputeGeometry(false)
				}
			} else if (msg.type === 'focus') {
				client.observe = false
				if (typeof msg.cols === 'number' && typeof msg.rows === 'number') {
					client.wantCols = Math.max(10, Math.min(500, Math.floor(msg.cols)))
					client.wantRows = Math.max(4, Math.min(200, Math.floor(msg.rows)))
				}
				client.activityStamp = ++globalActivitySeq
				hub.recomputeGeometry(false)
			} else if (msg.type === 'resync') {
				if (!inputAllowed) {
					client.observe = true
					sendFreshSnapshot()
					continue
				}
				if (typeof msg.cols === 'number' && typeof msg.rows === 'number') {
					client.observe = false
					const nextCols = Math.max(10, Math.min(500, Math.floor(msg.cols)))
					const nextRows = Math.max(4, Math.min(200, Math.floor(msg.rows)))
					client.wantCols = nextCols
					client.wantRows = nextRows
					// Never hijack an incumbent active owner during passive visibilitychange resync;
					// only resize if this client IS the owner or no other active owner exists.
					const resizedPty = hub.recomputeGeometry(false)
					if (resizedPty) {
						setTimeout(() => {
							if (!client.closed) sendFreshSnapshot()
						}, 35)
						continue
					}
				}
				sendFreshSnapshot()
			} else if (msg.type === 'observe') {
				client.observe = !inputAllowed ? true : Boolean(msg.observing)
				if (typeof msg.cols === 'number' && typeof msg.rows === 'number') {
					client.wantCols = Math.max(10, Math.min(500, Math.floor(msg.cols)))
					client.wantRows = Math.max(4, Math.min(200, Math.floor(msg.rows)))
				}
				// Passive tab switches never steal geometry from an already-active co-viewer;
				// if no other active owner exists, selectGeometryWinner promotes this client automatically.
				hub.recomputeGeometry(false)
			} else if (msg.type === 'resize') {
				const nextCols = Math.max(10, Math.min(500, Math.floor(Number(msg.cols) || 120)))
				const nextRows = Math.max(4, Math.min(200, Math.floor(Number(msg.rows) || 36)))
				client.wantCols = nextCols
				client.wantRows = nextRows
				if (!inputAllowed) {
					client.observe = true
					if (msg.claim === true) {
						denyMeshInput()
					}
					continue
				}
				client.observe = false
				if (msg.claim === true) {
					client.activityStamp = ++globalActivitySeq
				}
				hub.recomputeGeometry(false)
			} else if (msg.type === 'scroll') {
				const delta = Math.trunc(Number(msg.delta) || 0)
				const c = Math.max(1, Math.min(500, Math.floor(Number(msg.col) || 1)))
				const r = Math.max(1, Math.min(200, Math.floor(Number(msg.row) || 1)))
				const payload = Buffer.allocUnsafe(8)
				payload.writeInt32BE(delta, 0)
				payload.writeUInt16BE(c, 4)
				payload.writeUInt16BE(r, 6)
				hub.ptySock.write(encodePtyFrame(PtyFrameType.PtyScroll, payload, 1))
			}
		}
	}

	socket.on('data', handleClientData)
	if (head && head.length > 0) handleClientData(head)
	socket.on('end', () => client.shutdown())
	socket.on('error', () => client.shutdown())
	socket.on('close', () => client.shutdown())
}

function decodeRowPlainText(buf, state) {
	if (state.pos + 2 > buf.length) return null
	const count = buf.readUInt16BE(state.pos)
	state.pos += 2
	let line = ''
	for (let c = 0; c < count; c++) {
		if (state.pos >= buf.length) return null
		const head = buf[state.pos++]
		if ((head & 0x80) !== 0) {
			line += String.fromCharCode(head & 0x7f)
		} else {
			for (let k = 0; k < 2; k++) {
				if (state.pos >= buf.length) return null
				const tag = buf[state.pos++]
				if (tag === 1) state.pos += 1
				else if (tag === 2) state.pos += 3
			}
			if (state.pos >= buf.length) return null
			const len = buf[state.pos++]
			if (state.pos + len > buf.length) return null
			line += buf.subarray(state.pos, state.pos + len).toString('utf8')
			state.pos += len
		}
	}
	return line.replace(/\s+$/, '')
}

export function decodeScreenSnapshotPlain(buf) {
	if (!buf || buf.length < 10) return null
	const cols = buf.readUInt16BE(0)
	const rows = buf.readUInt16BE(2)
	const cursor_x = buf.readUInt16BE(4)
	const cursor_y = buf.readUInt16BE(6)
	const numRows = buf.readUInt16BE(8)
	const state = { pos: 10 }
	const lines = []
	for (let r = 0; r < numRows; r++) {
		const line = decodeRowPlainText(buf, state)
		if (line === null) return null
		lines.push(line)
	}
	return { cols, rows, cursor_x, cursor_y, lines }
}

export function decodeScreenDiffPlain(buf) {
	if (!buf || buf.length < 10) return null
	const cols = buf.readUInt16BE(0)
	const rows = buf.readUInt16BE(2)
	const cursor_x = buf.readUInt16BE(4)
	const cursor_y = buf.readUInt16BE(6)
	const count = buf.readUInt16BE(8)
	const state = { pos: 10 }
	const rows_changed = []
	for (let i = 0; i < count; i++) {
		if (state.pos + 2 > buf.length) return null
		const row = buf.readUInt16BE(state.pos)
		state.pos += 2
		const text = decodeRowPlainText(buf, state)
		if (text === null) return null
		rows_changed.push({ row, text })
	}
	return { cols, rows, cursor_x, cursor_y, rows_changed }
}

/**
 * Handle a browser WebSocket upgrade for `/ws?seat_id=<id>` (Chat mode screen_state).
 * Critically omits `cols`/`rows` from `AuthAttach` so flipping to Chat mode NEVER resizes
 * or corrupts the live PTY dimensions of running TUIs (OpenCode, Codex, Claude, Grok, AGY).
 */
export function handleScreenStateWs(
	req,
	socket,
	head,
	{
		seatId,
		runtimeDir = defaultRuntimeDir(),
		registerRevoke = null,
		isInputAllowed = null,
		isViewAllowed = null
	}
) {
	socket.setNoDelay(true)
	const key = req.headers['sec-websocket-key']
	if (!key || !seatId) {
		socket.write('HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}
	if (activePtyWsClients >= MAX_PTY_WS_CLIENTS) {
		socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}

	let token
	try {
		token = readControlTokenCached(runtimeDir)
	} catch {
		socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}

	const checkInputAllowed = () => (typeof isInputAllowed !== 'function' ? true : Boolean(isInputAllowed()))
	const checkViewAllowed = () => (typeof isViewAllowed !== 'function' ? true : Boolean(isViewAllowed()))

	let ptySock
	try {
		ptySock = connectDaemonPty(runtimeDir)
	} catch {
		socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}
	const accept = wsAcceptKey(key)
	socket.write(
		`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`
	)

	const ptyParser = new PtyFrameParser()
	const wsParser = new WsFrameParser()
	let closed = false
	let alive = true

	const sendWsText = (obj) => {
		if (closed || socket.destroyed) return
		socket.write(encodeWsFrame(0x1, JSON.stringify(obj)))
	}

	const revokeForViewPolicy = () => {
		if (closed) return
		sendViewDeniedAndClose(socket, shutdown)
	}

	let missedPings = 0
	const pingTimer = setInterval(() => {
		if (closed || socket.destroyed) {
			shutdown()
			return
		}
		if (!checkViewAllowed()) {
			revokeForViewPolicy()
			return
		}
		if (!alive) {
			missedPings += 1
			if (missedPings >= 2) {
				shutdown()
				return
			}
		} else {
			missedPings = 0
		}
		alive = false
		try {
			socket.write(encodeWsFrame(0x9, Buffer.alloc(0)))
		} catch {
			shutdown()
		}
	}, 25_000)
	pingTimer.unref?.()

	let unsubRevoke = null
	activePtyWsClients += 1
	const shutdown = ({ graceful = false } = {}) => {
		if (closed) return
		closed = true
		activePtyWsClients = Math.max(0, activePtyWsClients - 1)
		clearInterval(pingTimer)
		try {
			unsubRevoke?.()
		} catch {
			/* ignore */
		}
		unsubRevoke = null
		if (!ptySock.destroyed) ptySock.destroy()
		if (!socket.destroyed) {
			if (graceful) {
				try {
					socket.end()
				} catch {
					/* ignore */
				}
				const killTimer = setTimeout(() => {
					if (!socket.destroyed) socket.destroy()
				}, 50)
				killTimer.unref?.()
			} else {
				socket.destroy()
			}
		}
	}

	if (typeof registerRevoke === 'function') {
		unsubRevoke = registerRevoke(() => {
			if (closed || socket.destroyed) return
			try {
				const reason = Buffer.concat([Buffer.from([0x03, 0xf0]), Buffer.from('device_revoked', 'utf8')])
				socket.write(encodeWsFrame(0x8, reason))
			} catch {
				/* ignore */
			}
			shutdown()
		})
	}

	ptySock.on(socketReadyEvent(ptySock), () => {
		// Intentionally omit `cols` and `rows` so Chat mode observes the existing PTY size without resizing it
		const attachPayload = Buffer.from(
			JSON.stringify({
				control_token: token,
				seat_id: seatId,
				mode: 'screen_state'
			}),
			'utf8'
		)
		ptySock.write(encodePtyFrame(PtyFrameType.AuthAttach, attachPayload, 0))
	})

	ptySock.on('data', (chunk) => {
		if (!checkViewAllowed()) {
			revokeForViewPolicy()
			return
		}
		let frames
		try {
			frames = ptyParser.push(chunk)
		} catch (err) {
			sendWsText({ type: 'error', message: err.message })
			shutdown()
			return
		}
		for (const frame of frames) {
			if (frame.frameType === PtyFrameType.ScreenSnapshot) {
				const decoded = decodeScreenSnapshotPlain(frame.payload)
				if (decoded) {
					sendWsText({ type: 'snapshot', ...decoded })
				}
			} else if (frame.frameType === PtyFrameType.ScreenDiff) {
				const decoded = decodeScreenDiffPlain(frame.payload)
				if (decoded) {
					sendWsText({ type: 'diff', ...decoded })
				}
			} else if (frame.frameType === PtyFrameType.PtyOutput) {
				sendWsText({ type: 'output', data: frame.payload.toString('utf8') })
			} else if (frame.frameType === PtyFrameType.StreamEof) {
				sendWsText({ type: 'eof' })
				shutdown()
			} else if (frame.frameType === PtyFrameType.Error) {
				sendWsText({ type: 'error', message: frame.payload.toString('utf8') })
				shutdown()
			}
		}
	})

	const handleClientData = (chunk) => {
		if (!checkViewAllowed()) {
			revokeForViewPolicy()
			return
		}
		let frames
		try {
			frames = wsParser.push(chunk)
		} catch {
			shutdown()
			return
		}
		for (const frame of frames) {
			alive = true
			missedPings = 0
			if (frame.opcode === 0x8) {
				shutdown()
				return
			}
			if (frame.opcode === 0x9) {
				if (!socket.destroyed) socket.write(encodeWsFrame(0x0a, frame.payload))
				continue
			}
			if (frame.opcode === 0x0a) continue
			if (frame.opcode !== 0x1) continue
			let msg
			try {
				msg = JSON.parse(frame.payload.toString('utf8'))
			} catch {
				continue
			}
			if (msg.type === 'ping') {
				sendWsText({ type: 'pong', id: msg.id ?? null, ts: Date.now() })
				continue
			}
			if (ptySock.destroyed) continue
			if (
				(msg.type === 'input' ||
					msg.type === 'keys' ||
					msg.type === 'paste' ||
					msg.type === 'scroll' ||
					msg.type === 'focus') &&
				!checkInputAllowed()
			) {
				sendWsText({
					type: 'error',
					code: 'MESH_POLICY_DENIED',
					policy_key: 'panes_input',
					message:
						'Blocked by remote node Mesh RBAC policy (panes_input=off). Run `lattice policy set panes_input on` locally on that node to enable.'
				})
				continue
			}
			if ((msg.type === 'input' || msg.type === 'keys') && typeof msg.data === 'string') {
				const bytes = Buffer.from(msg.data, 'utf8')
				if (bytes.length > 0 && bytes.length <= 256 * 1024) {
					ptySock.write(encodePtyFrame(PtyFrameType.PtyInput, bytes, 1))
				}
			}
		}
	}

	socket.on('data', handleClientData)
	if (head && head.length > 0) handleClientData(head)

	ptySock.on('error', (err) => {
		sendWsText({ type: 'error', message: `pty.sock error: ${err.message}` })
		shutdown()
	})
	ptySock.on('close', shutdown)
	socket.on('end', shutdown)
	socket.on('error', shutdown)
	socket.on('close', shutdown)
}
