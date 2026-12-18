#!/usr/bin/env node
/**
 * Direct Unix-socket CLI for Lattice pane targeting & cross-agent communication.
 * Connects directly to `control.sock` and `pty.sock` using `control.token` (same UID).
 *
 * Supported targets:
 *   - Canonical stable ID: `w1:t5:p6`
 *   - 1-based positional:  `1:3:1` (1st workspace, 3rd tab, 1st pane) or `1:3`
 *   - Herdr 2-part handle: `w1:p6` (workspace:pane) or `w1:t5` (workspace:tab)
 *   - Named path / unique agent: `machine:Codex`, `Codex`, `OpenCode`, `Grok Build`
 *   - Direct seat ID: `pane-6` or `--current` (`$LATTICE_TARGET` / `$LATTICE_SEAT_ID`)
 *
 * Cross-agent / cross-pane commands:
 *   lattice-pane list
 *   lattice-pane get <target>
 *   lattice-pane read <target> [--lines N]
 *   lattice-pane tell <target> <message> [--from <sender>] [--no-enter] [--raw]
 *   lattice-pane ask <target> <message> [--from <sender>] [--timeout ms] [--settle ms]
 *   lattice-pane wait <target> [--match <text>] [--regex <re>] [--idle] [--timeout ms] [--settle ms]
 *   lattice-pane broadcast <workspace|target1,target2> <message> [--from <sender>]
 *   lattice-pane send-text <target> <text> [--bracketed] [--enter]
 *   lattice-pane send-keys <target> <key>...
 *   lattice-pane run <target> <command>
 *   lattice-pane open [--workspace w1] [--tab t1] [--program sh] [--cwd /path]
 *   lattice-pane rename|close|move <target> ...
 *   lattice-pane workspace <rename|close|move> ...
 *   lattice-pane tab <rename|close|move> ...
 */

import fs from 'node:fs'
import net from 'node:net'
import path from 'node:path'
import {
	PtyFrameParser,
	PtyFrameType,
	defaultRuntimeDir,
	encodePtyFrame,
	parseOsc7501FromRawChunk,
	resolvePaneTarget
} from '../pty-raw.mjs'
import { enrichSessionWithLiveHarnesses } from '../harness-detect.mjs'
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
} from '../session-store.mjs'

const runtimeDir = defaultRuntimeDir()
const ANSI_STRIP_RE =
	/\x1b(?:\][^\x07\x1b]*(?:\x07|\x1b\\)|\[[0-?]*[ -/]*[@-~]|[@-Z\\-_])/g

function stripAnsi(text) {
	return String(text || '').replace(ANSI_STRIP_RE, '')
}

function readToken() {
	return fs.readFileSync(path.join(runtimeDir, 'control.token'), 'utf8').trim()
}

function controlRpc(method, params = {}) {
	return new Promise((resolve, reject) => {
		const sock = net.connect(path.join(runtimeDir, 'control.sock'))
		let buf = ''
		let step = 0
		sock.on('connect', () => {
			sock.write(
				`${JSON.stringify({
					jsonrpc: '2.0',
					id: 1,
					method: 'auth.hello',
					params: { role: 'cli', control_token: readToken() }
				})}\n`
			)
		})
		sock.on('data', (chunk) => {
			buf += chunk.toString('utf8')
			let nl
			while ((nl = buf.indexOf('\n')) !== -1) {
				const line = buf.slice(0, nl)
				buf = buf.slice(nl + 1)
				if (!line.trim()) continue
				const msg = JSON.parse(line)
				if (msg.error) {
					sock.destroy()
					reject(new Error(msg.error.message || 'rpc error'))
					return
				}
				if (step === 0) {
					step = 1
					sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: 2, method, params })}\n`)
				} else {
					sock.destroy()
					resolve(msg.result)
					return
				}
			}
		})
		sock.on('error', reject)
	})
}

function ptySend(seatId, bytes) {
	return new Promise((resolve, reject) => {
		const sock = net.connect(path.join(runtimeDir, 'pty.sock'))
		const parser = new PtyFrameParser()
		sock.on('connect', () => {
			const payload = Buffer.from(
				JSON.stringify({
					control_token: readToken(),
					seat_id: seatId,
					mode: 'raw_pty'
				})
			)
			sock.write(encodePtyFrame(PtyFrameType.AuthAttach, payload, 0))
		})
		sock.on('data', (chunk) => {
			for (const frame of parser.push(chunk)) {
				if (frame.frameType === PtyFrameType.AuthOk) {
					sock.write(encodePtyFrame(PtyFrameType.PtyInput, bytes, 1))
					setTimeout(() => {
						sock.destroy()
						resolve()
					}, 20)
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

/**
 * Deliver a chat/agent prompt reliably via bracketed paste + settle pause + Enter
 * over a single persistent `pty.sock` stream (Herdr/Ovis ordered submission pattern).
 */
function ptyTell(seatId, message, { raw = false, submit = true, settleMs = 100 } = {}) {
	return new Promise((resolve, reject) => {
		const sock = net.connect(path.join(runtimeDir, 'pty.sock'))
		const parser = new PtyFrameParser()
		const clean = String(message || '')
		const body = raw
			? clean
			: `\x1b[200~${clean.replace(/\x1b\[20[01]~/g, '').replace(/\r?\n/g, '\r')}\x1b[201~`

		sock.on('connect', () => {
			const payload = Buffer.from(
				JSON.stringify({
					control_token: readToken(),
					seat_id: seatId,
					mode: 'raw_pty'
				})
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
						}, 25)
					} else {
						setTimeout(() => {
							if (!sock.destroyed) {
								sock.write(encodePtyFrame(PtyFrameType.PtyInput, Buffer.from('\r', 'utf8'), 1))
							}
							setTimeout(() => {
								sock.destroy()
								resolve({ bytes: Buffer.byteLength(body, 'utf8') + 1, submitted: true })
							}, 25)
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

function decodeSnapshotLinesFromPayload(buf) {
	const numRows = buf.readUInt16BE(8)
	let pos = 10
	const lines = []
	for (let r = 0; r < numRows; r++) {
		const count = buf.readUInt16BE(pos)
		pos += 2
		let line = ''
		for (let c = 0; c < count; c++) {
			const head = buf[pos++]
			if ((head & 0x80) !== 0) {
				line += String.fromCharCode(head & 0x7f)
			} else {
				for (let k = 0; k < 2; k++) {
					const tag = buf[pos++]
					if (tag === 1) pos += 1
					else if (tag === 2) pos += 3
				}
				const len = buf[pos++]
				line += buf.subarray(pos, pos + len).toString('utf8')
				pos += len
			}
		}
		lines.push(line.replace(/\s+$/, ''))
	}
	while (lines.length > 0 && lines[lines.length - 1] === '') lines.pop()
	return lines
}

function ptySnapshotLines(seatId) {
	return new Promise((resolve, reject) => {
		const sock = net.connect(path.join(runtimeDir, 'pty.sock'))
		const parser = new PtyFrameParser()
		sock.on('connect', () => {
			const payload = Buffer.from(
				JSON.stringify({
					control_token: readToken(),
					seat_id: seatId,
					mode: 'screen_state'
				})
			)
			sock.write(encodePtyFrame(PtyFrameType.AuthAttach, payload, 0))
		})
		sock.on('data', (chunk) => {
			for (const frame of parser.push(chunk)) {
				if (frame.frameType === PtyFrameType.ScreenSnapshot) {
					const lines = decodeSnapshotLinesFromPayload(frame.payload)
					sock.destroy()
					resolve(lines)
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

/**
 * Event-driven streaming wait directly on `pty.sock` (zero polling).
 * Supports literal `--match`, `--regex`, or `--idle` (quiet settle / OSC 7501 idle|done|blocked).
 */
function ptyWait(
	seatId,
	{
		match = '',
		regex = '',
		idle = false,
		includeExisting = false,
		timeoutMs = 30000,
		settleMs = 1200,
		sendBeforeWait = null
	} = {}
) {
	return new Promise((resolve, reject) => {
		const sock = net.connect(path.join(runtimeDir, 'pty.sock'))
		const parser = new PtyFrameParser()
		const re = regex ? new RegExp(regex) : null
		let accumulated = ''
		let sawOutput = false
		let lastOscStatus = null
		let finished = false
		let settleTimer = null

		const finish = async (reason) => {
			if (finished) return
			finished = true
			clearTimeout(timeoutTimer)
			if (settleTimer) clearTimeout(settleTimer)
			if (!sock.destroyed) sock.destroy()
			const lines = await ptySnapshotLines(seatId).catch(() => [])
			resolve({
				ok: reason !== 'timeout',
				reason,
				status: lastOscStatus,
				output: stripAnsi(accumulated).trim(),
				lines
			})
		}

		const resetSettle = () => {
			if (!idle && !sendBeforeWait) return
			if (settleTimer) clearTimeout(settleTimer)
			if (!sawOutput) return
			settleTimer = setTimeout(() => {
				void finish('idle')
			}, settleMs)
		}

		const timeoutTimer = setTimeout(() => {
			void finish('timeout')
		}, timeoutMs)

		sock.on('connect', () => {
			const payload = Buffer.from(
				JSON.stringify({
					control_token: readToken(),
					seat_id: seatId,
					mode: 'raw_pty'
				})
			)
			sock.write(encodePtyFrame(PtyFrameType.AuthAttach, payload, 0))
		})

		sock.on('data', (chunk) => {
			for (const frame of parser.push(chunk)) {
				if (frame.frameType === PtyFrameType.AuthOk) {
					if (sendBeforeWait) {
						const { body, submit, raw } = sendBeforeWait
						const wire = raw
							? body
							: `\x1b[200~${body.replace(/\x1b\[20[01]~/g, '').replace(/\r?\n/g, '\r')}\x1b[201~`
						sock.write(encodePtyFrame(PtyFrameType.PtyInput, Buffer.from(wire, 'utf8'), 1))
						if (submit) {
							setTimeout(() => {
								if (!sock.destroyed) {
									sock.write(encodePtyFrame(PtyFrameType.PtyInput, Buffer.from('\r', 'utf8'), 1))
								}
							}, 100)
						}
					}
				} else if (frame.frameType === PtyFrameType.ScreenSnapshot) {
					if (includeExisting && !sendBeforeWait && (match || re)) {
						const initText = decodeSnapshotLinesFromPayload(frame.payload).join('\n')
						if ((match && initText.includes(match)) || (re && re.test(initText))) {
							void finish('matched')
							return
						}
					}
				} else if (frame.frameType === PtyFrameType.PtyOutput) {
					const text = frame.payload.toString('utf8')
					accumulated += text
					sawOutput = true

					for (const st of parseOsc7501FromRawChunk(text)) {
						lastOscStatus = st
						if (
							(idle || sendBeforeWait) &&
							(st.state === 'idle' || st.state === 'done' || st.state === 'blocked')
						) {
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
				} else if (frame.frameType === PtyFrameType.Error) {
					finished = true
					clearTimeout(timeoutTimer)
					if (settleTimer) clearTimeout(settleTimer)
					sock.destroy()
					reject(new Error(frame.payload.toString('utf8')))
					return
				}
			}
		})
		sock.on('error', (err) => {
			if (!finished) {
				finished = true
				clearTimeout(timeoutTimer)
				if (settleTimer) clearTimeout(settleTimer)
				reject(err)
			}
		})
	})
}

function encodeKeyName(key) {
	switch (key.trim().toLowerCase()) {
		case 'enter':
		case 'return':
		case 'cr':
			return Buffer.from('\r')
		case 'shift+enter':
			return Buffer.from('\x1b\r')
		case 'tab':
			return Buffer.from('\t')
		case 'shift+tab':
			return Buffer.from('\x1b[Z')
		case 'esc':
		case 'escape':
			return Buffer.from('\x1b')
		case 'backspace':
			return Buffer.from([0x7f])
		case 'space':
			return Buffer.from(' ')
		case 'up':
		case 'arrowup':
			return Buffer.from('\x1b[A')
		case 'down':
		case 'arrowdown':
			return Buffer.from('\x1b[B')
		case 'right':
		case 'arrowright':
			return Buffer.from('\x1b[C')
		case 'left':
		case 'arrowleft':
			return Buffer.from('\x1b[D')
		case 'ctrl+c':
		case 'c-c':
			return Buffer.from([0x03])
		case 'ctrl+d':
		case 'c-d':
			return Buffer.from([0x04])
		default:
			return Buffer.from(key, 'utf8')
	}
}

function parseFlags(rawArgs) {
	const positional = []
	const flags = {}
	for (let i = 0; i < rawArgs.length; i++) {
		const tok = rawArgs[i]
		if (tok.startsWith('--')) {
			const name = tok.slice(2)
			if (
				[
					'bracketed',
					'enter',
					'no-enter',
					'raw',
					'idle',
					'include-existing',
					'current'
				].includes(name)
			) {
				flags[name] = true
			} else {
				flags[name] = rawArgs[i + 1] ?? ''
				i += 1
			}
		} else {
			positional.push(tok)
		}
	}
	return { positional, flags }
}

async function main() {
	const [cmd, ...args] = process.argv.slice(2)
	const doc = enrichSessionWithLiveHarnesses(await controlRpc('session.get'))

	if (cmd === 'list') {
		const panes = []
		const workspaces = doc.workspaces || []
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
						workspace: ws.name,
						tab: tab.name,
						seat_id: pane.seat_id,
						program: pane.program,
						live_program: pane.live_program || pane.program,
						cwd: pane.cwd || ws.cwd
					})
				}
			}
		}
		console.log(JSON.stringify({ panes }, null, 2))
		return
	}

	if (cmd === 'get') {
		const targetArg = args[0] === '--current' ? '--current' : args[0]
		const resolved = resolvePaneTarget(doc, targetArg)
		if (!resolved) throw new Error(`pane target '${args[0]}' not found`)
		console.log(JSON.stringify(resolved, null, 2))
		return
	}

	if (cmd === 'read') {
		const { positional, flags } = parseFlags(args)
		const targetArg = flags.current ? '--current' : positional[0]
		const resolved = resolvePaneTarget(doc, targetArg)
		if (!resolved) throw new Error(`pane target '${targetArg}' not found`)
		const maxLines = flags.lines ? Number(flags.lines) : 0
		let lines = await ptySnapshotLines(resolved.seat_id)
		if (maxLines > 0 && lines.length > maxLines) {
			lines = lines.slice(lines.length - maxLines)
		}
		console.log(
			JSON.stringify(
				{ target: resolved.target, position: resolved.position, seat_id: resolved.seat_id, lines },
				null,
				2
			)
		)
		return
	}

	if (cmd === 'tell') {
		const { positional, flags } = parseFlags(args)
		const targetArg = flags.current ? '--current' : positional[0]
		const resolved = resolvePaneTarget(doc, targetArg)
		if (!resolved) throw new Error(`pane target '${targetArg}' not found`)
		const msgText = positional.slice(flags.current ? 0 : 1).join(' ')
		if (!msgText) throw new Error('Usage: lattice-pane tell <target> <message> [--from <sender>]')
		const body = flags.from ? `[from ${flags.from}] ${msgText}` : msgText
		const isShell = resolved.live_program === 'sh'
		const res = await ptyTell(resolved.seat_id, body, {
			raw: Boolean(flags.raw || isShell),
			submit: !flags['no-enter']
		})
		console.log(
			JSON.stringify({
				ok: true,
				target: resolved.target,
				position: resolved.position,
				seat_id: resolved.seat_id,
				live_program: resolved.live_program,
				...res
			})
		)
		return
	}

	if (cmd === 'ask') {
		const { positional, flags } = parseFlags(args)
		const targetArg = flags.current ? '--current' : positional[0]
		const resolved = resolvePaneTarget(doc, targetArg)
		if (!resolved) throw new Error(`pane target '${targetArg}' not found`)
		const msgText = positional.slice(flags.current ? 0 : 1).join(' ')
		if (!msgText) throw new Error('Usage: lattice-pane ask <target> <message> [--timeout ms]')
		const body = flags.from ? `[from ${flags.from}] ${msgText}` : msgText
		const isShell = resolved.live_program === 'sh'
		const result = await ptyWait(resolved.seat_id, {
			idle: true,
			timeoutMs: Number(flags.timeout) || 30000,
			settleMs: Number(flags.settle) || 1200,
			sendBeforeWait: { body, submit: true, raw: Boolean(flags.raw || isShell) }
		})
		console.log(
			JSON.stringify(
				{
					target: resolved.target,
					position: resolved.position,
					seat_id: resolved.seat_id,
					live_program: resolved.live_program,
					...result
				},
				null,
				2
			)
		)
		return
	}

	if (cmd === 'wait') {
		const { positional, flags } = parseFlags(args)
		const targetArg = flags.current ? '--current' : positional[0]
		const resolved = resolvePaneTarget(doc, targetArg)
		if (!resolved) throw new Error(`pane target '${targetArg}' not found`)
		const result = await ptyWait(resolved.seat_id, {
			match: flags.match || '',
			regex: flags.regex || '',
			idle: Boolean(flags.idle || (!flags.match && !flags.regex)),
			includeExisting: Boolean(flags['include-existing']),
			timeoutMs: Number(flags.timeout) || 30000,
			settleMs: Number(flags.settle) || 1000
		})
		console.log(
			JSON.stringify(
				{ target: resolved.target, position: resolved.position, seat_id: resolved.seat_id, ...result },
				null,
				2
			)
		)
		return
	}

	if (cmd === 'broadcast') {
		const { positional, flags } = parseFlags(args)
		const scope = positional[0] || ''
		const msgText = positional.slice(1).join(' ')
		if (!scope || !msgText) {
			throw new Error('Usage: lattice-pane broadcast <workspace_id|t1,t2> <message> [--from sender]')
		}
		const targets = []
		const ws = (doc.workspaces || []).find(
			(w) => w.id === scope || (w.name || '').toLowerCase() === scope.toLowerCase()
		)
		if (ws) {
			for (const tab of ws.tabs || []) {
				for (const pane of tab.panes || []) {
					const resolved = resolvePaneTarget(doc, pane.seat_id)
					if (resolved) targets.push(resolved)
				}
			}
		} else {
			for (const tok of scope.split(',').map((s) => s.trim()).filter(Boolean)) {
				const resolved = resolvePaneTarget(doc, tok)
				if (resolved) targets.push(resolved)
			}
		}
		if (targets.length === 0) throw new Error(`no panes matched broadcast scope '${scope}'`)
		const body = flags.from ? `[from ${flags.from}] ${msgText}` : msgText
		const delivered = await Promise.all(
			targets.map(async (t) => {
				const isShell = t.live_program === 'sh'
				await ptyTell(t.seat_id, body, { raw: Boolean(flags.raw || isShell), submit: !flags['no-enter'] })
				return { target: t.target, position: t.position, seat_id: t.seat_id }
			})
		)
		console.log(JSON.stringify({ ok: true, count: delivered.length, delivered }, null, 2))
		return
	}

	if (cmd === 'inbox') {
		const { positional, flags } = parseFlags(args)
		const targetArg = flags.current ? '--current' : positional[0]
		const resolved = resolvePaneTarget(doc, targetArg)
		if (!resolved) throw new Error(`pane target '${targetArg}' not found`)
		const base = process.env.LATTICE_UI_URL || 'http://127.0.0.1:7330'
		const clear = args.includes('--clear') ? '&clear=1' : ''
		const res = await fetch(
			`${base}/api/pane/inbox?target=${encodeURIComponent(resolved.target)}${clear}`
		)
		const body = await res.json()
		console.log(JSON.stringify(body, null, 2))
		return
	}

	if (cmd === 'send-text') {
		const { positional, flags } = parseFlags(args)
		const targetArg = flags.current ? '--current' : positional[0]
		const resolved = resolvePaneTarget(doc, targetArg)
		if (!resolved) throw new Error(`pane target '${targetArg}' not found`)
		const text = positional[flags.current ? 0 : 1] ?? ''
		const payload = flags.bracketed
			? `\x1b[200~${text.replace(/\x1b\[20[01]~/g, '').replace(/\r?\n/g, '\r')}\x1b[201~`
			: text
		const finalPayload = flags.enter ? `${payload}\r` : payload
		await ptySend(resolved.seat_id, Buffer.from(finalPayload, 'utf8'))
		console.log(
			JSON.stringify({
				ok: true,
				target: resolved.target,
				position: resolved.position,
				seat_id: resolved.seat_id,
				bytes: Buffer.byteLength(finalPayload, 'utf8')
			})
		)
		return
	}

	if (cmd === 'send-keys') {
		const resolved = resolvePaneTarget(doc, args[0])
		if (!resolved) throw new Error(`pane target '${args[0]}' not found`)
		const bytes = Buffer.concat(args.slice(1).map(encodeKeyName))
		await ptySend(resolved.seat_id, bytes)
		console.log(
			JSON.stringify({
				ok: true,
				target: resolved.target,
				position: resolved.position,
				seat_id: resolved.seat_id,
				bytes: bytes.length
			})
		)
		return
	}

	if (cmd === 'run') {
		const resolved = resolvePaneTarget(doc, args[0])
		if (!resolved) throw new Error(`pane target '${args[0]}' not found`)
		const text = `${args.slice(1).join(' ')}\n`
		await ptySend(resolved.seat_id, Buffer.from(text, 'utf8'))
		console.log(
			JSON.stringify({
				ok: true,
				target: resolved.target,
				position: resolved.position,
				seat_id: resolved.seat_id
			})
		)
		return
	}

	if (cmd === 'open') {
		const { flags } = parseFlags(args)
		const res = await controlRpc('session.pane.open', {
			workspace_id: flags.workspace || '',
			tab_id: flags.tab || '',
			program: flags.program || 'sh',
			cwd: flags.cwd || ''
		})
		console.log(JSON.stringify(res, null, 2))
		return
	}

	if (cmd === 'workspace') {
		const [sub, id, arg2] = args
		const localDoc = loadSessionDoc()
		let result
		if (sub === 'rename') result = renameWorkspaceInDoc(localDoc, id, arg2)
		else if (sub === 'close' || sub === 'delete') result = closeWorkspaceInDoc(localDoc, id)
		else if (sub === 'move') result = moveWorkspaceInDoc(localDoc, id, arg2)
		else throw new Error('Usage: lattice-pane workspace <rename|close|move> <workspace_id> [value]')
		saveSessionDoc(localDoc)
		console.log(JSON.stringify(result, null, 2))
		return
	}

	if (cmd === 'tab') {
		const [sub, wsId, tabId, arg3] = args
		const localDoc = loadSessionDoc()
		let result
		if (sub === 'rename') result = renameTabInDoc(localDoc, wsId, tabId, arg3)
		else if (sub === 'close' || sub === 'delete') result = closeTabInDoc(localDoc, wsId, tabId)
		else if (sub === 'move') {
			const toWs = args.includes('--to-workspace') ? args[args.indexOf('--to-workspace') + 1] : undefined
			result = moveTabInDoc(localDoc, wsId, tabId, { targetWorkspaceId: toWs, direction: toWs ? undefined : arg3 })
		} else throw new Error('Usage: lattice-pane tab <rename|close|move> <workspace_id> <tab_id> [value]')
		saveSessionDoc(localDoc)
		console.log(JSON.stringify(result, null, 2))
		return
	}

	if (cmd === 'rename') {
		const localDoc = loadSessionDoc()
		const result = renamePaneInDoc(localDoc, args[0], args[1])
		saveSessionDoc(localDoc)
		console.log(JSON.stringify(result, null, 2))
		return
	}

	if (cmd === 'close' || cmd === 'delete') {
		const localDoc = loadSessionDoc()
		const result = closePaneInDoc(localDoc, args[0])
		saveSessionDoc(localDoc)
		console.log(JSON.stringify(result, null, 2))
		return
	}

	if (cmd === 'move') {
		const localDoc = loadSessionDoc()
		const toWs = args.includes('--to-workspace') ? args[args.indexOf('--to-workspace') + 1] : undefined
		const result = movePaneInDoc(localDoc, args[0], { targetWorkspaceId: toWs, direction: toWs ? undefined : args[1] })
		saveSessionDoc(localDoc)
		console.log(JSON.stringify(result, null, 2))
		return
	}

	console.error(
		'Usage: lattice-pane <list|get|read|tell|ask|wait|broadcast|send-text|send-keys|run|open|rename|close|move|workspace|tab> ...'
	)
	process.exit(1)
}

main().catch((err) => {
	console.error(err.message)
	process.exit(1)
})
