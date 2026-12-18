#!/usr/bin/env node
/**
 * Lattice High-Speed Control CLI (`lattice-pane`)
 *
 * Connects directly to `~/.local/state/lattice/run/bus.sock` (persistent NDJSON UDS,
 * ~0.2ms/RPC, zero HTTP overhead, instant <2ms WebUI push sync) with full Herdr + Ovis
 * parity across workspaces, tabs, panes, cross-agent messaging, event streaming,
 * atomic multi-op batching, persistent `rpc --stdio`, and native `mcp` stdio server.
 */

import fs from 'node:fs'
import net from 'node:net'
import path from 'node:path'
import readline from 'node:readline'
import { defaultRuntimeDir } from '../pty-raw.mjs'

let activeMachine = null
let activeBusSockPath = process.env.LATTICE_BUS_SOCKET || process.env.LATTICE_SOCKET || path.join(defaultRuntimeDir(), 'bus.sock')

function configureBusTarget(flags) {
	if (flags.socket) {
		activeBusSockPath = path.resolve(String(flags.socket))
	} else if (flags['runtime-dir'] || flags.session) {
		activeBusSockPath = path.join(
			defaultRuntimeDir({ runtimeDir: flags['runtime-dir'], session: flags.session }),
			'bus.sock'
		)
	}
	if (flags.machine) activeMachine = String(flags.machine)
}

function busCall(method, params = {}, timeoutMs = 35000) {
	const wireParams = activeMachine ? { _machine: activeMachine, ...params } : params
	return new Promise((resolve, reject) => {
		const sock = net.connect(activeBusSockPath)
		let buf = ''
		let settled = false
		const timer = setTimeout(() => {
			if (!settled) {
				settled = true
				if (!sock.destroyed) sock.destroy()
				reject(new Error(`bus.sock timeout on ${method}`))
			}
		}, timeoutMs)

		const done = (err, val) => {
			if (settled) return
			settled = true
			clearTimeout(timer)
			if (!sock.destroyed) sock.destroy()
			if (err) reject(err)
			else resolve(val)
		}

		sock.on('connect', () => {
			sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: 1, method, params: wireParams })}\n`)
		})
		sock.on('data', (chunk) => {
			buf += chunk.toString('utf8')
			const nl = buf.indexOf('\n')
			if (nl === -1) return
			const line = buf.slice(0, nl)
			try {
				const msg = JSON.parse(line)
				if (msg.error) done(new Error(msg.error.message || 'rpc error'))
				else done(null, msg.result)
			} catch (err) {
				done(err)
			}
		})
		sock.on('error', (err) => {
			done(new Error(`lattice bus unavailable (${activeBusSockPath}): ${err.message}`))
		})
	})
}

function busBatchRaw(ops, timeoutMs = 35000) {
	return busCall('session.batch', { ops }, timeoutMs)
}

function parseFlags(args) {
	const flags = {}
	const pos = []
	for (let i = 0; i < args.length; i++) {
		const a = args[i]
		if (a === '--') {
			pos.push(...args.slice(i + 1))
			break
		}
		if (a.startsWith('--')) {
			const eq = a.indexOf('=')
			if (eq !== -1) {
				flags[a.slice(2, eq)] = a.slice(eq + 1)
			} else {
				const key = a.slice(2)
				const next = args[i + 1]
				if (
					next !== undefined &&
					!next.startsWith('--') &&
					![
						'json',
						'raw',
						'no-enter',
						'enter',
						'bracketed',
						'idle',
						'include-existing',
						'clear',
						'left',
						'right',
						'up',
						'down',
						'focus',
						'all-viewers',
						'stdio',
						'current'
					].includes(key)
				) {
					flags[key] = next
					i++
				} else {
					flags[key] = true
				}
			}
		} else {
			pos.push(a)
		}
	}
	return { flags, pos }
}

function printOut(data, asJson = true) {
	if (asJson || typeof data === 'object') {
		console.log(JSON.stringify(data, null, 2))
	} else {
		console.log(String(data))
	}
}

function resolveCurrentFlag(target, flags) {
	if (flags.current || target === '--current' || target === 'current') {
		return (
			process.env.LATTICE_TARGET ||
			process.env.LATTICE_SEAT_ID ||
			process.env.HERDR_PANE_ID ||
			'--current'
		)
	}
	return target
}

function runWatchEvents() {
	return new Promise((resolve, reject) => {
		const sock = net.connect(activeBusSockPath)
		let buf = ''
		sock.on('connect', () => {
			sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'events.subscribe', params: {} })}\n`)
		})
		sock.on('data', (chunk) => {
			buf += chunk.toString('utf8')
			let nl
			while ((nl = buf.indexOf('\n')) !== -1) {
				const line = buf.slice(0, nl)
				buf = buf.slice(nl + 1)
				if (!line.trim()) continue
				process.stdout.write(`${line}\n`)
			}
		})
		sock.on('close', () => resolve())
		sock.on('error', reject)
		process.on('SIGINT', () => {
			sock.destroy()
			resolve()
		})
	})
}

/**
 * Persistent NDJSON stdio <-> bus.sock bridge (`lattice-pane rpc --stdio`).
 * Keeps ONE warm Unix socket open for 0.15ms per RPC across hundreds of commands!
 */
function runRpcStdio() {
	return new Promise((resolve, reject) => {
		const sock = net.connect(activeBusSockPath)
		let sockBuf = ''
		sock.on('data', (chunk) => {
			sockBuf += chunk.toString('utf8')
			let nl
			while ((nl = sockBuf.indexOf('\n')) !== -1) {
				const line = sockBuf.slice(0, nl)
				sockBuf = sockBuf.slice(nl + 1)
				if (line.trim()) process.stdout.write(`${line}\n`)
			}
		})
		sock.on('error', reject)
		sock.on('close', () => resolve())

		const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })
		rl.on('line', (line) => {
			const trimmed = line.trim()
			if (!trimmed) return
			if (!sock.destroyed) sock.write(`${trimmed}\n`)
		})
		rl.on('close', () => {
			sock.end()
		})
	})
}

const MCP_TOOLS = [
	{
		name: 'lattice_list_panes',
		description: 'List all Lattice workspaces, tabs, panes, live harnesses, and agent states.',
		inputSchema: { type: 'object', properties: {} }
	},
	{
		name: 'lattice_find_panes',
		description: 'Find panes/agents filtered by harness, state, workspace, cwd, or name.',
		inputSchema: {
			type: 'object',
			properties: {
				harness: { type: 'string' },
				state: { type: 'string' },
				workspace: { type: 'string' },
				cwd: { type: 'string' },
				query: { type: 'string' }
			}
		}
	},
	{
		name: 'lattice_read_pane',
		description: 'Read visible screen text from a pane target (w:t:p, 1:2:1, seat_id, or agent name).',
		inputSchema: {
			type: 'object',
			properties: { target: { type: 'string' }, lines: { type: 'number' } },
			required: ['target']
		}
	},
	{
		name: 'lattice_tell_pane',
		description: 'Send a message/prompt to a pane or agent (fast in-process SeatHub delivery).',
		inputSchema: {
			type: 'object',
			properties: {
				target: { type: 'string' },
				message: { type: 'string' },
				from: { type: 'string' },
				submit: { type: 'boolean' },
				expect: { type: 'string' },
				if_state: { type: 'string' }
			},
			required: ['target', 'message']
		}
	},
	{
		name: 'lattice_ask_pane',
		description: 'Send a message to a pane/agent and wait (zero-polling) for match/regex/idle response.',
		inputSchema: {
			type: 'object',
			properties: {
				target: { type: 'string' },
				message: { type: 'string' },
				match: { type: 'string' },
				regex: { type: 'string' },
				until: { type: 'string' },
				timeout_ms: { type: 'number' }
			},
			required: ['target', 'message']
		}
	},
	{
		name: 'lattice_wait_pane',
		description: 'Wait (zero-polling) for a pane output pattern or status transition (idle|working|blocked|done).',
		inputSchema: {
			type: 'object',
			properties: {
				target: { type: 'string' },
				match: { type: 'string' },
				regex: { type: 'string' },
				until: { type: 'string' },
				timeout_ms: { type: 'number' }
			},
			required: ['target']
		}
	},
	{
		name: 'lattice_workspace_open',
		description: 'Open/create a new Lattice workspace.',
		inputSchema: {
			type: 'object',
			properties: { name: { type: 'string' }, cwd: { type: 'string' }, program: { type: 'string' } },
			required: ['name']
		}
	},
	{
		name: 'lattice_tab_open',
		description: 'Open/create a new tab inside a workspace.',
		inputSchema: {
			type: 'object',
			properties: { workspace_id: { type: 'string' }, name: { type: 'string' }, program: { type: 'string' }, cwd: { type: 'string' } }
		}
	},
	{
		name: 'lattice_pane_split',
		description: 'Split a pane right or down with a new shell or harness.',
		inputSchema: {
			type: 'object',
			properties: { target: { type: 'string' }, direction: { type: 'string' }, program: { type: 'string' } },
			required: ['target']
		}
	},
	{
		name: 'lattice_close',
		description: 'Close a pane, tab, or workspace.',
		inputSchema: {
			type: 'object',
			properties: {
				kind: { type: 'string', enum: ['pane', 'tab', 'workspace'] },
				target: { type: 'string' },
				workspace_id: { type: 'string' },
				tab_id: { type: 'string' }
			},
			required: ['kind']
		}
	},
	{
		name: 'lattice_attach_pane',
		description: 'Upload and attach local image(s) or file(s) into a pane workspace and paste/send them into the TUI or shell.',
		inputSchema: {
			type: 'object',
			properties: {
				target: { type: 'string' },
				file_paths: { type: 'array', items: { type: 'string' } },
				message: { type: 'string' },
				mode: { type: 'string', enum: ['terminal', 'chat'] },
				submit: { type: 'boolean' }
			},
			required: ['target', 'file_paths']
		}
	},
	{
		name: 'lattice_scroll_pane',
		description: 'Scroll a pane viewport up, down, top, or bottom.',
		inputSchema: {
			type: 'object',
			properties: {
				target: { type: 'string' },
				direction: { type: 'string', enum: ['up', 'down', 'top', 'bottom'] },
				steps: { type: 'number' }
			},
			required: ['target', 'direction']
		}
	},
	{
		name: 'lattice_machines_list',
		description: 'List local and remote OpenTunnel/SSH machines with live connection status, latency, and reconnect timers.',
		inputSchema: { type: 'object', properties: {} }
	},
	{
		name: 'lattice_machine_reconnect',
		description: 'Trigger an immediate supervised reconnect probe for a remote machine.',
		inputSchema: {
			type: 'object',
			properties: { id: { type: 'string' } },
			required: ['id']
		}
	},
	{
		name: 'lattice_batch',
		description: 'Execute multiple Lattice RPC ops atomically in one sub-millisecond bus round-trip with $0.field interpolation.',
		inputSchema: {
			type: 'object',
			properties: { ops: { type: 'array', items: { type: 'object' } } },
			required: ['ops']
		}
	}
]

const MCP_TOOL_MAP = {
	lattice_list_panes: 'session.pane.list',
	lattice_find_panes: 'session.pane.find',
	lattice_read_pane: 'session.pane.read',
	lattice_tell_pane: 'session.pane.tell',
	lattice_ask_pane: 'session.pane.ask',
	lattice_wait_pane: 'session.pane.wait',
	lattice_workspace_open: 'session.workspace.open',
	lattice_tab_open: 'session.tab.open',
	lattice_pane_split: 'session.pane.split',
	lattice_attach_pane: 'session.pane.attach',
	lattice_scroll_pane: 'session.pane.scroll',
	lattice_machines_list: 'machines.list',
	lattice_machine_reconnect: 'machines.reconnect',
	lattice_batch: 'session.batch'
}

/**
 * Native MCP stdio server (`lattice-pane mcp`) backed by ONE persistent pipelined `bus.sock` connection!
 */
function runMcpStdio() {
	return new Promise((resolve) => {
		const pending = new Map()
		let busSeq = 0
		let busSock = null
		let busBuf = ''

		const ensureBus = () => {
			if (busSock && !busSock.destroyed) return busSock
			busSock = net.connect(activeBusSockPath)
			busSock.setNoDelay?.(true)
			busSock.on('data', (chunk) => {
				busBuf += chunk.toString('utf8')
				let nl
				while ((nl = busBuf.indexOf('\n')) !== -1) {
					const line = busBuf.slice(0, nl)
					busBuf = busBuf.slice(nl + 1)
					if (!line.trim()) continue
					try {
						const msg = JSON.parse(line)
						const slot = pending.get(msg.id)
						if (slot) {
							pending.delete(msg.id)
							if (msg.error) slot.reject(new Error(msg.error.message || 'rpc error'))
							else slot.resolve(msg.result)
						}
					} catch {
						/* ignore */
					}
				}
			})
			busSock.on('close', () => {
				for (const slot of pending.values()) slot.reject(new Error('bus.sock closed'))
				pending.clear()
				busSock = null
			})
			busSock.on('error', (err) => {
				for (const slot of pending.values()) slot.reject(err)
				pending.clear()
				busSock = null
			})
			return busSock
		}

		const persistentCall = (method, params = {}) =>
			new Promise((res, rej) => {
				const id = ++busSeq
				const wireParams = activeMachine ? { _machine: activeMachine, ...params } : params
				pending.set(id, { resolve: res, reject: rej })
				try {
					ensureBus().write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params: wireParams })}\n`)
				} catch (err) {
					pending.delete(id)
					rej(err)
				}
			})

		const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })
		const reply = (id, result, error = null) => {
			const msg = error ? { jsonrpc: '2.0', id, error } : { jsonrpc: '2.0', id, result }
			process.stdout.write(`${JSON.stringify(msg)}\n`)
		}
		rl.on('line', async (line) => {
			if (!line.trim()) return
			let req
			try {
				req = JSON.parse(line)
			} catch {
				return
			}
			const { id, method, params } = req
			if (method === 'initialize') {
				reply(id, {
					protocolVersion: '2024-11-05',
					capabilities: { tools: {} },
					serverInfo: { name: 'lattice', version: '1.0.0' }
				})
				return
			}
			if (method === 'notifications/initialized') return
			if (method === 'tools/list') {
				reply(id, { tools: MCP_TOOLS })
				return
			}
			if (method === 'tools/call') {
				const toolName = params?.name
				const toolArgs = params?.arguments || {}
				try {
					let res
					if (toolName === 'lattice_close') {
						const rpcMethod =
							toolArgs.kind === 'workspace'
								? 'session.workspace.close'
								: toolArgs.kind === 'tab'
									? 'session.tab.close'
									: 'session.pane.close'
						res = await persistentCall(rpcMethod, toolArgs)
					} else if (MCP_TOOL_MAP[toolName]) {
						res = await persistentCall(MCP_TOOL_MAP[toolName], toolArgs)
					} else {
						throw new Error(`unknown tool: ${toolName}`)
					}
					reply(id, { content: [{ type: 'text', text: JSON.stringify(res) }] })
				} catch (err) {
					reply(id, {
						isError: true,
						content: [{ type: 'text', text: err instanceof Error ? err.message : String(err) }]
					})
				}
				return
			}
			if (id !== undefined) {
				reply(id, null, { code: -32601, message: `method not found: ${method}` })
			}
		})
		rl.on('close', () => {
			busSock?.destroy()
			resolve()
		})
	})
}

function usage() {
	console.log(`lattice-pane — High-speed Herdr-parity Lattice CLI (direct bus.sock UDS)

Pane & Agent Commands:
  list                                   List all panes with targets, live harness, and status
  get <target>                           Show details for a pane (w:t:p, 1:2:1, w1:p2, name, seat_id, --current)
  find [--harness H] [--state S] [--workspace W] [--cwd D] [--name N] [--query Q]
  read <target> [--lines N]              Read visible screen text
  tell <target> <msg> [--attach F] [--from S] [--raw] [--no-enter] [--expect T] [--if-state S]
  ask <target> <msg> [--attach F] [--match M] [--regex R] [--until S] [--timeout ms] [--settle ms]
  wait <target> [--match M] [--regex R] [--until idle|working|blocked|done] [--idle] [--timeout ms]
  attach <target> <file>... [--message M] [--mode terminal|chat] [--submit]
  scroll <target> <up|down|top|bottom> [steps]
  broadcast <workspace|t1,t2> <msg> [--from S]
  inbox [target] [--clear]               Inspect or clear pane message inbox
  send-text <target> <text> [--bracketed] [--enter] [--expect T]
  send-keys <target> <key>...            Send named keys (Enter, Shift+Enter, Tab, Esc, Ctrl+C, Up...)
  run <target> <command>                 Execute a shell command in a pane
  open [--workspace W] [--tab T] [--program sh] [--cwd D]
  split <target> [--direction right|down] [--program sh] [--cwd D]
  rename <target> <name>                 Rename pane/tab
  move <target> [--left|--right|--to-workspace W|--index N]
  swap <targetA> <targetB>               Swap two panes
  focus <target> [--session ID|--all-viewers]
  zoom <target> [toggle|on|off]
  clear|interrupt|kill|restart|close <target>
  status [target]                        Live agent status across panes

Workspace & Tab Commands:
  workspace list|get|open|create|rename|move|close|focus ...
  tab list|get|open|create|rename|move|close|layout|focus ...

Presence, Devices, Machines & High-Speed Automation:
  machines [list|status|reconnect|rename|remove] Manage remote OpenTunnel/SSH machines
  presence | who                         List live connected UI viewers
  devices list|pair|cancel|rename|revoke Manage enrolled devices
  events | watch                         Stream live NDJSON events (0ms polling)
  batch [json-ops]                       Run atomic multi-op batch ($0.field interpolation)
  rpc --stdio                            Persistent NDJSON stdin <-> bus.sock bridge
  mcp                                    Native MCP stdio tool server for coding agents`)
}

async function main() {
	const rawArgs = process.argv.slice(2)
	const cmd = rawArgs[0]
	if (!cmd || cmd === '-h' || cmd === '--help' || cmd === 'help') {
		usage()
		return
	}

	const { flags, pos } = parseFlags(rawArgs.slice(1))
	configureBusTarget(flags)

	if (cmd === 'bindings') {
		printOut(await busCall('bindings.info', {}))
		return
	}
	if (cmd === 'notify') {
		const target = resolveCurrentFlag(pos[0], flags)
		const message = pos.slice(1).join(' ') || flags.message || 'Finished work'
		printOut(
			await busCall('notifications.push', {
				target,
				message,
				kind: flags.kind || 'done',
				headline: flags.headline || '',
				title: flags.title || '',
				harness: flags.harness || ''
			})
		)
		return
	}

	if (cmd === 'events' || cmd === 'watch') {
		await runWatchEvents()
		return
	}
	if (cmd === 'rpc') {
		await runRpcStdio()
		return
	}
	if (cmd === 'mcp') {
		await runMcpStdio()
		return
	}
	if (cmd === 'batch') {
		let input = pos.join(' ').trim()
		if (!input) {
			input = fs.readFileSync(0, 'utf8').trim()
		}
		if (!input) throw new Error('batch requires JSON array or NDJSON input')
		let ops
		if (input.startsWith('[')) {
			ops = JSON.parse(input)
		} else {
			ops = input
				.split('\n')
				.map((l) => l.trim())
				.filter(Boolean)
				.map((l) => JSON.parse(l))
		}
		printOut(await busBatchRaw(ops))
		return
	}

	if (cmd === 'list') {
		const res = await busCall('session.pane.list', {})
		if (flags.json) {
			printOut(res)
		} else {
			for (const p of res.panes || []) {
				console.log(
					`${p.target.padEnd(12)} ${p.position.padEnd(8)} ${p.seat_id.padEnd(9)} ${p.live_program.padEnd(10)} ${p.state.padEnd(9)} ${p.workspace_name}/${p.tab_name}`
				)
			}
		}
		return
	}

	if (cmd === 'get') {
		const target = resolveCurrentFlag(pos[0], flags)
		printOut(await busCall('session.pane.get', { target }))
		return
	}

	if (cmd === 'find') {
		printOut(
			await busCall('session.pane.find', {
				harness: flags.harness || flags.program,
				state: flags.state,
				workspace: flags.workspace,
				cwd: flags.cwd,
				name: flags.name,
				query: flags.query || pos[0]
			})
		)
		return
	}

	if (cmd === 'read' || cmd === 'screen') {
		const target = resolveCurrentFlag(pos[0], flags)
		const res = await busCall('session.pane.read', {
			target,
			lines: flags.lines ? Number(flags.lines) : undefined
		})
		if (flags.json) printOut(res)
		else console.log(res.text)
		return
	}

	if (cmd === 'tell') {
		const target = resolveCurrentFlag(pos[0], flags)
		const message = pos.slice(1).join(' ')
		if (flags.attach) {
			const filePaths = String(flags.attach).split(',').map((s) => s.trim()).filter(Boolean)
			printOut(
				await busCall('session.pane.attach', {
					target,
					file_paths: filePaths,
					message,
					mode: flags.mode || 'chat',
					submit: !flags['no-enter']
				})
			)
			return
		}
		printOut(
			await busCall('session.pane.tell', {
				target,
				message,
				from: flags.from,
				raw: Boolean(flags.raw),
				submit: !flags['no-enter'],
				expect: flags.expect,
				if_state: flags['if-state'],
				settle_ms: flags.settle ? Number(flags.settle) : undefined
			})
		)
		return
	}

	if (cmd === 'ask') {
		const target = resolveCurrentFlag(pos[0], flags)
		const message = pos.slice(1).join(' ')
		const timeoutMs = flags.timeout ? Number(flags.timeout) : 30000
		if (flags.attach) {
			const filePaths = String(flags.attach).split(',').map((s) => s.trim()).filter(Boolean)
			const attached = await busCall('session.pane.attach', {
				target,
				file_paths: filePaths,
				message,
				mode: flags.mode || 'chat',
				submit: true
			})
			const awaited = await busCall(
				'session.pane.wait',
				{
					target,
					match: flags.match,
					regex: flags.regex,
					until: flags.until,
					idle: !flags.match && !flags.regex && !flags.until,
					timeout_ms: timeoutMs,
					settle_ms: flags.settle ? Number(flags.settle) : 1000
				},
				timeoutMs + 5000
			)
			printOut({ ...attached, ...awaited })
			return
		}
		printOut(
			await busCall(
				'session.pane.ask',
				{
					target,
					message,
					from: flags.from,
					raw: Boolean(flags.raw),
					match: flags.match,
					regex: flags.regex,
					until: flags.until,
					expect: flags.expect,
					if_state: flags['if-state'],
					timeout_ms: timeoutMs,
					settle_ms: flags.settle ? Number(flags.settle) : 1000
				},
				timeoutMs + 5000
			)
		)
		return
	}

	if (cmd === 'attach') {
		const target = resolveCurrentFlag(pos[0], flags)
		const filePaths = pos.slice(1)
		if (filePaths.length === 0) throw new Error('attach requires <target> <file...>')
		printOut(
			await busCall('session.pane.attach', {
				target,
				file_paths: filePaths,
				message: flags.message || '',
				mode: flags.mode || (flags.message ? 'chat' : 'terminal'),
				submit: Boolean(flags.submit || flags.message)
			})
		)
		return
	}

	if (cmd === 'scroll') {
		const target = resolveCurrentFlag(pos[0], flags)
		const direction = pos[1] || 'up'
		const steps = pos[2] ? Number(pos[2]) : flags.steps ? Number(flags.steps) : 3
		printOut(await busCall('session.pane.scroll', { target, direction, steps }))
		return
	}

	if (cmd === 'wait') {
		const target = resolveCurrentFlag(pos[0], flags)
		const timeoutMs = flags.timeout ? Number(flags.timeout) : 30000
		printOut(
			await busCall(
				'session.pane.wait',
				{
					target,
					match: flags.match,
					regex: flags.regex,
					idle: Boolean(flags.idle),
					until: flags.until,
					include_existing: Boolean(flags['include-existing']),
					timeout_ms: timeoutMs,
					settle_ms: flags.settle ? Number(flags.settle) : 800
				},
				timeoutMs + 5000
			)
		)
		return
	}

	if (cmd === 'broadcast') {
		const dest = pos[0] || ''
		const message = pos.slice(1).join(' ')
		const isList = dest.includes(',') || dest.includes(':')
		printOut(
			await busCall('session.pane.broadcast', {
				...(isList ? { targets: dest.split(',').map((s) => s.trim()).filter(Boolean) } : { workspace: dest }),
				message,
				from: flags.from,
				raw: Boolean(flags.raw),
				submit: !flags['no-enter']
			})
		)
		return
	}

	if (cmd === 'inbox') {
		const target = pos[0] ? resolveCurrentFlag(pos[0], flags) : undefined
		printOut(await busCall('session.pane.inbox', { target, clear: Boolean(flags.clear) }))
		return
	}

	if (cmd === 'send-text') {
		const target = resolveCurrentFlag(pos[0], flags)
		const text = pos.slice(1).join(' ')
		printOut(
			await busCall('session.pane.send_text', {
				target,
				text,
				bracketed: Boolean(flags.bracketed),
				enter: Boolean(flags.enter),
				expect: flags.expect
			})
		)
		return
	}

	if (cmd === 'send-keys') {
		const target = resolveCurrentFlag(pos[0], flags)
		printOut(await busCall('session.pane.send_keys', { target, keys: pos.slice(1) }))
		return
	}

	if (cmd === 'run') {
		const target = resolveCurrentFlag(pos[0], flags)
		const command = pos.slice(1).join(' ')
		printOut(await busCall('session.pane.run', { target, command }))
		return
	}

	if (cmd === 'open') {
		printOut(
			await busCall('session.pane.open', {
				workspace_id: flags.workspace,
				tab_id: flags.tab,
				program: flags.program || 'sh',
				cwd: flags.cwd,
				focus: Boolean(flags.focus),
				session_id: flags.session
			})
		)
		return
	}

	if (cmd === 'split') {
		const target = resolveCurrentFlag(pos[0], flags)
		printOut(
			await busCall('session.pane.split', {
				target,
				direction: flags.direction || (flags.down ? 'down' : 'right'),
				program: flags.program || 'sh',
				cwd: flags.cwd,
				focus: Boolean(flags.focus),
				session_id: flags.session
			})
		)
		return
	}

	if (cmd === 'rename') {
		const target = resolveCurrentFlag(pos[0], flags)
		printOut(await busCall('session.pane.rename', { target, name: pos.slice(1).join(' ') }))
		return
	}

	if (cmd === 'move') {
		const target = resolveCurrentFlag(pos[0], flags)
		printOut(
			await busCall('session.pane.move', {
				target,
				direction: flags.left ? 'left' : flags.right ? 'right' : flags.direction,
				target_workspace_id: flags['to-workspace'] || flags.workspace,
				index: flags.index !== undefined ? Number(flags.index) : undefined
			})
		)
		return
	}

	if (cmd === 'swap') {
		printOut(await busCall('session.pane.swap', { target: pos[0], other: pos[1] }))
		return
	}

	if (cmd === 'focus') {
		const target = resolveCurrentFlag(pos[0], flags)
		printOut(
			await busCall('session.pane.focus', {
				target,
				session_id: flags.session,
				all_viewers: Boolean(flags['all-viewers'])
			})
		)
		return
	}

	if (cmd === 'zoom') {
		const target = resolveCurrentFlag(pos[0], flags)
		printOut(await busCall('session.pane.zoom', { target, mode: pos[1] || 'toggle' }))
		return
	}

	if (cmd === 'clear') {
		printOut(await busCall('session.pane.clear', { target: resolveCurrentFlag(pos[0], flags) }))
		return
	}

	if (cmd === 'interrupt') {
		printOut(await busCall('session.pane.interrupt', { target: resolveCurrentFlag(pos[0], flags) }))
		return
	}

	if (cmd === 'kill') {
		printOut(
			await busCall('session.pane.kill', {
				target: resolveCurrentFlag(pos[0], flags),
				signal: flags.signal || 'SIGTERM'
			})
		)
		return
	}

	if (cmd === 'restart') {
		printOut(
			await busCall('session.pane.restart', {
				target: resolveCurrentFlag(pos[0], flags),
				program: flags.program,
				cwd: flags.cwd
			})
		)
		return
	}

	if (cmd === 'resize') {
		printOut(
			await busCall('session.pane.resize', {
				target: resolveCurrentFlag(pos[0], flags),
				ratio: flags.ratio,
				width: flags.width,
				height: flags.height,
				delta: flags.delta,
				axis: flags.axis,
				cols: flags.cols ? Number(flags.cols) : undefined,
				rows: flags.rows ? Number(flags.rows) : undefined,
				lens: flags.lens
			})
		)
		return
	}

	if (cmd === 'session') {
		const sub = pos[0] || 'state'
		if (sub === 'state' || sub === 'export' || sub === 'get') {
			printOut(await busCall('session.state', { fresh: Boolean(flags.fresh) }))
		} else if (sub === 'apply') {
			const src = pos[1] || '-'
			const raw = src === '-' ? fs.readFileSync(0, 'utf8') : fs.readFileSync(src, 'utf8')
			const spec = JSON.parse(raw)
			printOut(await busCall('session.apply', { spec }))
		} else if (sub === 'sidebar') {
			printOut(await busCall('session.ui.set', { sidebar_width: Number(pos[1] || flags.width || 240) }))
		} else {
			throw new Error(`unknown session subcommand: ${sub}`)
		}
		return
	}

	if (cmd === 'close') {
		printOut(
			await busCall('session.pane.close', {
				target: resolveCurrentFlag(pos[0], flags),
				force: Boolean(flags.force || flags.f)
			})
		)
		return
	}

	if (cmd === 'status') {
		const target = pos[0] ? resolveCurrentFlag(pos[0], flags) : undefined
		printOut(await busCall('session.pane.status', target ? { target } : {}))
		return
	}

	if (cmd === 'workspace' || cmd === 'ws') {
		const sub = pos[0]
		if (sub === 'list') {
			printOut(await busCall('session.workspace.list', {}))
		} else if (sub === 'get') {
			printOut(await busCall('session.workspace.get', { workspace_id: pos[1] }))
		} else if (sub === 'open' || sub === 'create') {
			printOut(
				await busCall('session.workspace.open', {
					name: pos.slice(1).join(' ') || flags.name || 'workspace',
					cwd: flags.cwd,
					program: flags.program,
					focus: Boolean(flags.focus),
					session_id: flags.session
				})
			)
		} else if (sub === 'rename') {
			printOut(await busCall('session.workspace.rename', { workspace_id: pos[1], name: pos.slice(2).join(' ') }))
		} else if (sub === 'move') {
			printOut(
				await busCall('session.workspace.move', {
					workspace_id: pos[1],
					direction: flags.up ? 'up' : flags.down ? 'down' : pos[2],
					index: flags.index !== undefined ? Number(flags.index) : undefined
				})
			)
		} else if (sub === 'close') {
			printOut(
				await busCall('session.workspace.close', {
					workspace_id: pos[1],
					force: Boolean(flags.force || flags.f)
				})
			)
		} else if (sub === 'focus') {
			printOut(
				await busCall('session.workspace.focus', {
					workspace_id: pos[1],
					session_id: flags.session,
					all_viewers: Boolean(flags['all-viewers'])
				})
			)
		} else {
			throw new Error(`unknown workspace subcommand: ${sub}`)
		}
		return
	}

	if (cmd === 'tab') {
		const sub = pos[0]
		if (sub === 'list') {
			printOut(await busCall('session.tab.list', { workspace_id: flags.workspace || pos[1] }))
		} else if (sub === 'get') {
			printOut(await busCall('session.tab.get', { target: pos[1] }))
		} else if (sub === 'open' || sub === 'create') {
			printOut(
				await busCall('session.tab.open', {
					workspace_id: flags.workspace || pos[1],
					name: flags.name || pos[2],
					program: flags.program || 'sh',
					cwd: flags.cwd,
					focus: Boolean(flags.focus),
					session_id: flags.session
				})
			)
		} else if (sub === 'rename') {
			printOut(
				await busCall('session.tab.rename', {
					workspace_id: pos[1],
					tab_id: pos[2],
					name: pos.slice(3).join(' ')
				})
			)
		} else if (sub === 'move') {
			printOut(
				await busCall('session.tab.move', {
					workspace_id: pos[1],
					tab_id: pos[2],
					direction: flags.left ? 'left' : flags.right ? 'right' : flags.direction,
					target_workspace_id: flags['to-workspace'] || flags.workspace,
					index: flags.index !== undefined ? Number(flags.index) : undefined
				})
			)
		} else if (sub === 'layout') {
			printOut(
				await busCall('session.tab.layout', {
					target: pos[1],
					layout: pos[2] || flags.layout,
					ratios: flags.ratios,
					col: flags.col !== undefined ? Number(flags.col) : undefined,
					col_bottom: flags['col-bottom'] !== undefined ? Number(flags['col-bottom']) : undefined,
					row: flags.row !== undefined ? Number(flags.row) : undefined
				})
			)
		} else if (sub === 'close') {
			printOut(
				await busCall('session.tab.close', {
					workspace_id: pos[1],
					tab_id: pos[2],
					force: Boolean(flags.force || flags.f)
				})
			)
		} else if (sub === 'focus') {
			printOut(
				await busCall('session.tab.focus', {
					target: pos[1],
					session_id: flags.session,
					all_viewers: Boolean(flags['all-viewers'])
				})
			)
		} else {
			throw new Error(`unknown tab subcommand: ${sub}`)
		}
		return
	}

	if (cmd === 'machines' || cmd === 'machine') {
		const sub = pos[0] || 'list'
		if (sub === 'list') printOut(await busCall('machines.list', {}))
		else if (sub === 'status') printOut(await busCall('machines.status', { id: pos[1] || 'local' }))
		else if (sub === 'reconnect') printOut(await busCall('machines.reconnect', { id: pos[1] }))
		else if (sub === 'rename') printOut(await busCall('machines.rename', { id: pos[1], label: pos.slice(2).join(' ') }))
		else if (sub === 'remove' || sub === 'delete') printOut(await busCall('machines.remove', { id: pos[1] }))
		else throw new Error(`unknown machines subcommand: ${sub}`)
		return
	}

	if (cmd === 'presence' || cmd === 'who') {
		printOut(await busCall('presence.list', {}))
		return
	}

	if (cmd === 'devices') {
		const sub = pos[0] || 'list'
		if (sub === 'list') printOut(await busCall('devices.list', {}))
		else if (sub === 'pair') printOut(await busCall('devices.pair', {}))
		else if (sub === 'cancel') printOut(await busCall('devices.cancel', { id: pos[1] }))
		else if (sub === 'rename') printOut(await busCall('devices.rename', { id: pos[1], label: pos.slice(2).join(' ') }))
		else if (sub === 'revoke') printOut(await busCall('devices.revoke', { id: pos[1] }))
		else throw new Error(`unknown devices subcommand: ${sub}`)
		return
	}

	throw new Error(`unknown command: ${cmd} (run 'lattice-pane --help')`)
}

main().catch((err) => {
	console.error(err instanceof Error ? err.message : String(err))
	process.exit(1)
})
