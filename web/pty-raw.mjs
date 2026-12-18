/**
 * Direct same-UID loopback raw PTY bridge over `latticed`'s `pty.sock`.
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
import net from 'node:net'
import path from 'node:path'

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

export function defaultRuntimeDir() {
	if (process.env.LATTICE_RUNTIME_DIR) return process.env.LATTICE_RUNTIME_DIR
	return path.join(process.env.HOME || '/tmp', '.local/state/lattice/run')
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

export class PtyFrameParser {
	constructor() {
		this.buf = Buffer.alloc(0)
	}

	push(chunk) {
		this.buf = this.buf.length === 0 ? chunk : Buffer.concat([this.buf, chunk])
		const frames = []
		while (this.buf.length >= PTY_HEADER_LEN) {
			const magic = this.buf.readUInt16BE(0)
			if (magic !== PTY_MAGIC) {
				throw new Error(`Invalid PTY frame magic: 0x${magic.toString(16)}`)
			}
			const version = this.buf.readUInt8(2)
			if (version !== PTY_VERSION) {
				throw new Error(`Unsupported PTY frame version: ${version}`)
			}
			const frameType = this.buf.readUInt8(3)
			const flags = this.buf.readUInt16BE(4)
			const streamId = this.buf.readUInt32BE(8)
			const len = this.buf.readUInt32BE(12)
			if (len > MAX_PTY_PAYLOAD) {
				throw new Error(`PTY payload too large: ${len}`)
			}
			const total = PTY_HEADER_LEN + len
			if (this.buf.length < total) break
			const payload = this.buf.subarray(PTY_HEADER_LEN, total)
			frames.push({ frameType, flags, streamId, payload: Buffer.from(payload) })
			this.buf = this.buf.subarray(total)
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

	const out = ['\x1b[0m\x1b[2J\x1b[H']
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

	// 1. Direct seat_id or pane.id match
	for (let wi = 0; wi < workspaces.length; wi++) {
		const ws = workspaces[wi]
		const tabs = ws.tabs || []
		for (let ti = 0; ti < tabs.length; ti++) {
			const tab = tabs[ti]
			const panes = tab.panes || []
			for (let pi = 0; pi < panes.length; pi++) {
				const pane = panes[pi]
				if (pane.seat_id === target || pane.id === target) {
					return formatResolvedPane(ws, wi, tab, ti, pane, pi)
				}
			}
		}
	}

	const parts = target.split(':')

	// 2. 3-part targets: canonical `w1:t5:p6`, 1-based positional `1:3:1`, or named `machine:shell:2`
	if (parts.length === 3) {
		const [wRaw, tRaw, pRaw] = parts

		// 2a. Exact stable IDs first (`w1:t5:p6`)
		for (let wi = 0; wi < workspaces.length; wi++) {
			const ws = workspaces[wi]
			if (ws.id !== wRaw) continue
			const tabs = ws.tabs || []
			for (let ti = 0; ti < tabs.length; ti++) {
				const tab = tabs[ti]
				if (tab.id !== tRaw) continue
				const panes = tab.panes || []
				for (let pi = 0; pi < panes.length; pi++) {
					const pane = panes[pi]
					if (pane.id === pRaw || pane.seat_id === pRaw) {
						return formatResolvedPane(ws, wi, tab, ti, pane, pi)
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

export class WsFrameParser {
	constructor(maxBytes = 2 * 1024 * 1024) {
		this.buf = Buffer.alloc(0)
		this.maxBytes = maxBytes
	}

	push(chunk) {
		this.buf = this.buf.length === 0 ? chunk : Buffer.concat([this.buf, chunk])
		const frames = []
		while (this.buf.length >= 2) {
			const opcode = this.buf[0] & 0x0f
			const masked = (this.buf[1] & 0x80) !== 0
			let len = this.buf[1] & 0x7f
			let offset = 2
			if (len === 126) {
				if (this.buf.length < 4) break
				len = this.buf.readUInt16BE(2)
				offset = 4
			} else if (len === 127) {
				if (this.buf.length < 10) break
				const big = this.buf.readBigUInt64BE(2)
				if (big > BigInt(this.maxBytes)) throw new Error('WebSocket frame too large')
				len = Number(big)
				offset = 10
			}
			if (len > this.maxBytes) throw new Error('WebSocket frame too large')
			const maskLen = masked ? 4 : 0
			const total = offset + maskLen + len
			if (this.buf.length < total) break
			const payload = Buffer.from(this.buf.subarray(offset + maskLen, total))
			if (masked) {
				const mask = this.buf.subarray(offset, offset + 4)
				for (let i = 0; i < payload.length; i++) {
					payload[i] ^= mask[i & 3]
				}
			}
			frames.push({ opcode, payload })
			this.buf = this.buf.subarray(total)
		}
		return frames
	}
}

/**
 * Handle a browser WebSocket upgrade for `/ws/raw?seat_id=<id>&cols=<c>&rows=<r>`
 * by attaching directly to `latticed`'s `pty.sock` in `raw_pty` mode.
 */
export function handleRawPtyWs(
	req,
	socket,
	head,
	{ seatId, cols = 120, rows = 36, runtimeDir = defaultRuntimeDir(), detectLiveProgram = null }
) {
	socket.setNoDelay(true)
	const key = req.headers['sec-websocket-key']
	if (!key || !seatId) {
		socket.write('HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}

	let token
	try {
		token = fs.readFileSync(path.join(runtimeDir, 'control.token'), 'utf8').trim()
	} catch {
		socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}

	const accept = wsAcceptKey(key)
	socket.write(
		`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`
	)

	const ptySock = net.connect(path.join(runtimeDir, 'pty.sock'))
	const ptyParser = new PtyFrameParser()
	const wsParser = new WsFrameParser()
	let closed = false
	let currentCols = Math.max(10, Math.min(500, Number(cols) || 120))
	let currentRows = Math.max(4, Math.min(200, Number(rows) || 36))
	let bounceTimers = []
	let lastDetectedProgram = null
	let harnessCheckTimer = null
	let harnessInterval = null

	const checkLiveHarness = async () => {
		if (closed || !detectLiveProgram) return
		try {
			const prog = await detectLiveProgram(seatId)
			if (prog && prog !== lastDetectedProgram) {
				lastDetectedProgram = prog
				sendWsText({ type: 'harness', seat_id: seatId, program: prog })
			}
		} catch {
			/* ignore transient /proc errors */
		}
	}

	const scheduleHarnessCheck = (delayMs = 250) => {
		if (closed || !detectLiveProgram || harnessCheckTimer) return
		harnessCheckTimer = setTimeout(() => {
			harnessCheckTimer = null
			void checkLiveHarness()
		}, delayMs)
	}

	const sendPtyResize = (c, r) => {
		if (closed || ptySock.destroyed) return
		const payload = Buffer.allocUnsafe(4)
		payload.writeUInt16BE(Math.max(10, Math.min(500, c)), 0)
		payload.writeUInt16BE(Math.max(4, Math.min(200, r)), 2)
		ptySock.write(encodePtyFrame(PtyFrameType.PtyResize, payload, 1))
	}

	const scheduleSigwinchBounce = () => {
		for (const t of bounceTimers) clearTimeout(t)
		bounceTimers = []
		// Force a real TIOCSWINSZ change AFTER latticed has subscribed so full-screen / inline TUIs
		// (Codex, OpenCode, Claude, Grok Build, AGY) always repaint edge-to-edge across the full window.
		const targetCols = currentCols
		const targetRows = currentRows
		const bounceCols = targetCols > 12 ? targetCols - 1 : targetCols + 1
		bounceTimers.push(
			setTimeout(() => {
				if (!closed && currentCols === targetCols && currentRows === targetRows) {
					sendPtyResize(bounceCols, targetRows)
				}
			}, 25)
		)
		bounceTimers.push(
			setTimeout(() => {
				if (!closed && currentCols === targetCols && currentRows === targetRows) {
					sendPtyResize(targetCols, targetRows)
				}
			}, 70)
		)
	}

	const sendWsText = (obj) => {
		if (closed || socket.destroyed) return
		socket.write(encodeWsFrame(0x1, JSON.stringify(obj)))
	}

	const shutdown = () => {
		if (closed) return
		closed = true
		for (const t of bounceTimers) clearTimeout(t)
		bounceTimers = []
		if (harnessCheckTimer) clearTimeout(harnessCheckTimer)
		harnessCheckTimer = null
		if (harnessInterval) clearInterval(harnessInterval)
		harnessInterval = null
		if (!ptySock.destroyed) ptySock.destroy()
		if (!socket.destroyed) socket.destroy()
	}

	ptySock.on('connect', () => {
		const attachPayload = Buffer.from(
			JSON.stringify({
				control_token: token,
				seat_id: seatId,
				mode: 'raw_pty',
				cols: currentCols,
				rows: currentRows
			}),
			'utf8'
		)
		ptySock.write(encodePtyFrame(PtyFrameType.AuthAttach, attachPayload, 0))
	})

	ptySock.on('data', (chunk) => {
		let frames
		try {
			frames = ptyParser.push(chunk)
		} catch (err) {
			sendWsText({ type: 'error', message: err.message })
			shutdown()
			return
		}
		for (const frame of frames) {
			if (frame.frameType === PtyFrameType.AuthOk) {
				sendWsText({ type: 'attached', seat_id: seatId, mode: 'raw_pty' })
			} else if (frame.frameType === PtyFrameType.ScreenSnapshot) {
				const decoded = decodeScreenSnapshotToAnsi(frame.payload)
				if (decoded) {
					sendWsText({
						type: 'init',
						cols: decoded.cols,
						rows: decoded.rows,
						cursor_x: decoded.cursorX,
						cursor_y: decoded.cursorY,
						data: decoded.ansi
					})
				}
				scheduleSigwinchBounce()
				if (detectLiveProgram) {
					void checkLiveHarness()
					if (!harnessInterval) {
						harnessInterval = setInterval(() => void checkLiveHarness(), 1500)
					}
				}
			} else if (frame.frameType === PtyFrameType.PtyOutput) {
				// Stream raw UTF-8/ANSI bytes immediately as a JSON data frame
				const text = frame.payload.toString('utf8')
				sendWsText({ type: 'data', data: text })
				for (const st of parseOsc7501FromRawChunk(text)) {
					sendWsText({ type: 'status', seat_id: seatId, status: st })
				}
				if (text.includes('\x1b[?1049') || text.includes('\x1b]0;') || text.includes('\x1b]2;')) {
					scheduleHarnessCheck(120)
				} else {
					scheduleHarnessCheck(500)
				}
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
		let frames
		try {
			frames = wsParser.push(chunk)
		} catch {
			shutdown()
			return
		}
		for (const frame of frames) {
			if (frame.opcode === 0x8) {
				shutdown()
				return
			}
			if (frame.opcode === 0x9) {
				if (!socket.destroyed) socket.write(encodeWsFrame(0x0a, frame.payload))
				continue
			}
			if (frame.opcode !== 0x1) continue
			let msg
			try {
				msg = JSON.parse(frame.payload.toString('utf8'))
			} catch {
				continue
			}
			if (ptySock.destroyed) continue
			if ((msg.type === 'input' || msg.type === 'keys') && typeof msg.data === 'string') {
				const bytes = Buffer.from(msg.data, 'utf8')
				if (bytes.length > 0 && bytes.length <= 256 * 1024) {
					ptySock.write(encodePtyFrame(PtyFrameType.PtyInput, bytes, 1))
					if (msg.data.includes('\r') || msg.data.includes('\n') || msg.data.includes('\x03') || msg.data.includes('\x04')) {
						scheduleHarnessCheck(250)
					}
				}
			} else if (msg.type === 'resize') {
				const c = Math.max(10, Math.min(500, Math.floor(Number(msg.cols) || 120)))
				const r = Math.max(4, Math.min(200, Math.floor(Number(msg.rows) || 36)))
				currentCols = c
				currentRows = r
				for (const t of bounceTimers) clearTimeout(t)
				bounceTimers = []
				sendPtyResize(c, r)
			} else if (msg.type === 'scroll') {
				const delta = Math.trunc(Number(msg.delta) || 0)
				const c = Math.max(1, Math.min(500, Math.floor(Number(msg.col) || 1)))
				const r = Math.max(1, Math.min(200, Math.floor(Number(msg.row) || 1)))
				const payload = Buffer.allocUnsafe(8)
				payload.writeInt32BE(delta, 0)
				payload.writeUInt16BE(c, 4)
				payload.writeUInt16BE(r, 6)
				ptySock.write(encodePtyFrame(PtyFrameType.PtyScroll, payload, 1))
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
	socket.on('error', shutdown)
	socket.on('close', shutdown)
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
export function handleScreenStateWs(req, socket, head, { seatId, runtimeDir = defaultRuntimeDir() }) {
	socket.setNoDelay(true)
	const key = req.headers['sec-websocket-key']
	if (!key || !seatId) {
		socket.write('HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}

	let token
	try {
		token = fs.readFileSync(path.join(runtimeDir, 'control.token'), 'utf8').trim()
	} catch {
		socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}

	const accept = wsAcceptKey(key)
	socket.write(
		`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`
	)

	const ptySock = net.connect(path.join(runtimeDir, 'pty.sock'))
	const ptyParser = new PtyFrameParser()
	const wsParser = new WsFrameParser()
	let closed = false

	const sendWsText = (obj) => {
		if (closed || socket.destroyed) return
		socket.write(encodeWsFrame(0x1, JSON.stringify(obj)))
	}

	const shutdown = () => {
		if (closed) return
		closed = true
		if (!ptySock.destroyed) ptySock.destroy()
		if (!socket.destroyed) socket.destroy()
	}

	ptySock.on('connect', () => {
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
		let frames
		try {
			frames = wsParser.push(chunk)
		} catch {
			shutdown()
			return
		}
		for (const frame of frames) {
			if (frame.opcode === 0x8) {
				shutdown()
				return
			}
			if (frame.opcode === 0x9) {
				if (!socket.destroyed) socket.write(encodeWsFrame(0x0a, frame.payload))
				continue
			}
			if (frame.opcode !== 0x1) continue
			let msg
			try {
				msg = JSON.parse(frame.payload.toString('utf8'))
			} catch {
				continue
			}
			if (ptySock.destroyed) continue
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
	socket.on('error', shutdown)
	socket.on('close', shutdown)
}
