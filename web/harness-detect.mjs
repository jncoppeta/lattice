/**
 * Real-time foreground coding harness detection for Lattice PTY seats.
 *
 * Inspects `/proc/<pid>/stat` (`tpgid`) and `/proc/<tpgid>/{comm,cmdline}` of
 * `lattice daemon`'s child PTY processes so that launching `codex`, `claude`, `opencode`,
 * `grok`, `agy`, or `gemini` inside a shell pane dynamically promotes the pane from
 * `shell` to that harness — and closing the harness reverts it cleanly back to `shell`.
 */

import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const IS_DARWIN = process.platform === 'darwin'
const DARWIN_PS_TTL_MS = 250

let darwinProcCache = { ts: 0, byPid: new Map(), childrenByPpid: new Map(), list: [] }
let darwinTtyIds = new Map()
let nextDarwinTtyId = 1

function ttyNameToNr(ttyRaw) {
	const t = String(ttyRaw || '').trim()
	if (!t || t === '?' || t === '??' || t === '-') return 0
	let id = darwinTtyIds.get(t)
	if (!id) {
		id = nextDarwinTtyId++
		darwinTtyIds.set(t, id)
	}
	return id
}

/**
 * Pure parser for macOS `ps -axo pid=,ppid=,pgid=,tpgid=,uid=,stat=,tty=,comm=,args=` output.
 * Produces Linux-compatible proc stat entries (`pid, ppid, pgrp, tpgid, uid, state, ttyNr, comm, cmdline`).
 */
export function parseDarwinPsOutput(stdout) {
	const byPid = new Map()
	const childrenByPpid = new Map()
	const list = []
	const lines = String(stdout || '').split(/\r?\n/)
	for (const rawLine of lines) {
		const line = rawLine.trim()
		if (!line) continue
		const m = line.match(/^(\d+)\s+(\d+)\s+(\d+)\s+(-?\d+)\s+(\d+)\s+(\S+)\s+(\S+)\s+(\S+)(?:\s+(.*))?$/)
		if (!m) continue
		const pid = Number(m[1])
		const ppid = Number(m[2])
		const pgrp = Number(m[3])
		const tpgid = Number(m[4])
		const uid = Number(m[5])
		const statStr = m[6] || ''
		const ttyStr = m[7] || ''
		const rawComm = m[8] || ''
		const argsStr = (m[9] || rawComm).trim()
		const comm = path.basename(rawComm.replace(/^-/, ''))
		const entry = {
			pid,
			comm,
			cmdline: argsStr,
			state: statStr[0] || '',
			ppid,
			pgrp,
			session: 0,
			ttyNr: ttyNameToNr(ttyStr),
			tpgid: tpgid > 0 ? tpgid : 0,
			uid,
			numThreads: 1
		}
		byPid.set(pid, entry)
		list.push(entry)
		let kids = childrenByPpid.get(ppid)
		if (!kids) {
			kids = []
			childrenByPpid.set(ppid, kids)
		}
		kids.push(pid)
	}
	return { byPid, childrenByPpid, list }
}

/**
 * Pure parser for macOS `lsof -a -p <pid> -d cwd -Fn` output.
 * Returns the directory path after the `n` field prefix, or empty string.
 */
export function parseDarwinLsofCwdOutput(stdout) {
	const lines = String(stdout || '').split(/\r?\n/)
	for (const line of lines) {
		if (line.startsWith('n') && line.length > 1) {
			return line.slice(1).trim()
		}
	}
	return ''
}

function getDarwinProcTable(force = false) {
	const now = Date.now()
	if (!force && now - darwinProcCache.ts < DARWIN_PS_TTL_MS && darwinProcCache.list.length > 0) {
		return darwinProcCache
	}
	try {
		const raw = execFileSync(
			'/bin/ps',
			['-axo', 'pid=,ppid=,pgid=,tpgid=,uid=,stat=,tty=,comm=,args='],
			{ encoding: 'utf8', timeout: 1500, maxBuffer: 4 * 1024 * 1024, stdio: ['ignore', 'pipe', 'ignore'] }
		)
		const parsed = parseDarwinPsOutput(raw)
		darwinProcCache = { ts: now, ...parsed }
	} catch {
		darwinProcCache = { ts: now, byPid: new Map(), childrenByPpid: new Map(), list: [] }
	}
	return darwinProcCache
}

const KNOWN_HARNESS_MATCHERS = [
	{ program: 'codex', re: /(?:^|\/|\s)(?:@openai\/)?codex(?:\.js|\.mjs|\.cjs|\.exe)?(?:\s|$)/i },
	{ program: 'claude', re: /(?:^|\/|\s)(?:@anthropic-ai\/)?claude(?:-code)?(?:\.js|\.mjs|\.cjs|\.exe)?(?:\s|$)/i },
	{ program: 'opencode', re: /(?:^|\/|\s)opencode(?:\.real|\.exe)?(?:\s|$)/i },
	{ program: 'grok', re: /(?:^|\/|\s)(?:grok|xai-grok(?:-agent-host)?)(?:\.cjs|\.js|\.exe)?(?:\s|$)/i },
	{ program: 'agy', re: /(?:^|\/|\s)agy(?:\.real|\.exe)?(?:\s|$)/i },
	{ program: 'gemini', re: /(?:^|\/|\s)(?:@google\/)?gemini(?:-cli)?(?:\.js|\.mjs|\.exe)?(?:\s|$)/i }
]

const SHELL_NAMES = new Set(['sh', 'bash', 'zsh', 'dash', 'ash', 'fish', 'ksh', 'tcsh', 'csh'])

export function classifyProcessCommand(comm, cmdline = '') {
	const cleanComm = String(comm || '').trim().toLowerCase()
	const cleanCmd = String(cmdline || '').trim()
	const combined = `${cleanComm} ${cleanCmd}`.trim()

	for (const { program, re } of KNOWN_HARNESS_MATCHERS) {
		if (cleanComm === program || cleanComm === `${program}.real` || re.test(combined)) {
			return program
		}
	}
	if (SHELL_NAMES.has(cleanComm)) return 'sh'
	return null
}

function parseProcStat(pid) {
	if (IS_DARWIN) {
		return getDarwinProcTable().byPid.get(Number(pid)) || null
	}
	try {
		const raw = fs.readFileSync(`/proc/${pid}/stat`, 'utf8')
		const rparen = raw.lastIndexOf(')')
		if (rparen === -1) return null
		const lparen = raw.indexOf('(')
		const comm = raw.slice(lparen + 1, rparen)
		const fields = raw.slice(rparen + 2).trim().split(/\s+/)
		// fields[0]=state, [1]=ppid, [2]=pgrp, [3]=session, [4]=tty_nr, [5]=tpgid, [17]=num_threads
		return {
			pid,
			comm,
			state: fields[0] || '',
			ppid: Number(fields[1]) || 0,
			pgrp: Number(fields[2]) || 0,
			session: Number(fields[3]) || 0,
			ttyNr: Number(fields[4]) || 0,
			tpgid: Number(fields[5]) || 0,
			numThreads: Number(fields[17]) || 1
		}
	} catch {
		return null
	}
}

function readProcCmdline(pid) {
	if (IS_DARWIN) {
		return getDarwinProcTable().byPid.get(Number(pid))?.cmdline || ''
	}
	try {
		return fs.readFileSync(`/proc/${pid}/cmdline`, 'utf8').replace(/\0+/g, ' ').trim()
	} catch {
		return ''
	}
}

function readProcCwd(pid) {
	if (IS_DARWIN) {
		try {
			const raw = execFileSync('/usr/sbin/lsof', ['-a', '-p', String(pid), '-d', 'cwd', '-Fn'], {
				encoding: 'utf8',
				timeout: 1000,
				stdio: ['ignore', 'pipe', 'ignore']
			})
			return parseDarwinLsofCwdOutput(raw)
		} catch {
			return ''
		}
	}
	try {
		return fs.readlinkSync(`/proc/${pid}/cwd`)
	} catch {
		return ''
	}
}

function scanAllProcs() {
	if (IS_DARWIN) {
		return getDarwinProcTable(true).list
	}
	const procs = []
	let entries = []
	try {
		entries = fs.readdirSync('/proc')
	} catch {
		return procs
	}
	for (const name of entries) {
		if (!/^\d+$/.test(name)) continue
		const stat = parseProcStat(Number(name))
		if (stat) procs.push(stat)
	}
	return procs
}

function candidateDaemonPidFiles() {
	const out = []
	if (process.env.LATTICE_RUNTIME_DIR) {
		out.push(path.join(process.env.LATTICE_RUNTIME_DIR, 'daemon.pid'))
	}
	const xdgState = process.env.XDG_STATE_HOME || path.join(os.homedir(), '.local', 'state')
	out.push(path.join(xdgState, 'lattice', 'run', 'daemon.pid'))
	if (process.env.XDG_RUNTIME_DIR) {
		out.push(path.join(process.env.XDG_RUNTIME_DIR, 'lattice', 'daemon.pid'))
	}
	const uid = typeof process.getuid === 'function' ? process.getuid() : 1000
	const sysTmp = os.tmpdir()
	if (sysTmp) {
		out.push(path.join(sysTmp, `lattice-${uid}`, 'daemon.pid'))
	}
	out.push(path.join('/tmp', `lattice-${uid}`, 'daemon.pid'))
	out.push(path.join('/tmp', `lt-${uid}`, 'daemon.pid'))
	return [...new Set(out)]
}

function readLiveDaemonPidFromFile() {
	for (const p of candidateDaemonPidFiles()) {
		try {
			const pid = Number(fs.readFileSync(p, 'utf8').trim())
			if (!Number.isInteger(pid) || pid <= 0) continue
			const st = parseProcStat(pid)
			if (st && st.state !== 'Z') return pid
		} catch {
			/* ignore missing pidfile */
		}
	}
	return null
}

function isLatticeDaemonProc(p) {
	if (!p || p.state === 'Z') return false
	if (p.comm === 'lattice-daemon') return true
	if (p.comm === 'lattice') {
		const cmd = readProcCmdline(p.pid)
		return /\bdaemon\b/.test(cmd) && /\bstart\b/.test(cmd)
	}
	return false
}

function findDaemonPid(procs) {
	const fromFile = readLiveDaemonPidFromFile()
	if (fromFile) return fromFile
	// Fallback: prefer a `lattice daemon start` owned by current UID
	const myUid = typeof process.getuid === 'function' ? process.getuid() : null
	const candidates = procs.filter(isLatticeDaemonProc)
	if (candidates.length === 0) return null
	if (myUid == null || candidates.length === 1) return candidates[0].pid
	for (const c of candidates) {
		if (typeof c.uid === 'number') {
			if (c.uid === myUid) return c.pid
			continue
		}
		try {
			const st = fs.statSync(`/proc/${c.pid}`)
			if (st.uid === myUid) return c.pid
		} catch {
			/* ignore */
		}
	}
	return candidates[0].pid
}

// Persistent seat_id -> child PID cache for newly opened and matched seats
const seatPidCache = new Map()

export function recordSeatPid(seatId, pid) {
	if (seatId && Number.isInteger(pid) && pid > 0) {
		seatPidCache.set(seatId, pid)
	}
}

export function loadSeededSeatPids(pidMap) {
	if (!pidMap || typeof pidMap !== 'object') return
	const daemonPid = findDaemonPidFast()
	for (const [seatId, rawPid] of Object.entries(pidMap)) {
		const pid = Number(rawPid)
		if (!seatId || !Number.isInteger(pid) || pid <= 0) continue
		const st = parseProcStat(pid)
		if (st && st.ttyNr > 0 && st.state !== 'Z' && (!daemonPid || st.ppid === daemonPid)) {
			seatPidCache.set(seatId, pid)
		}
	}
}

export function exportSeatPids() {
	const out = {}
	for (const [seatId, pid] of seatPidCache.entries()) {
		if (seatId && Number.isInteger(pid) && pid > 0) out[seatId] = pid
	}
	return out
}

/**
 * High-confidence VT screen-based harness detector (0.04ms via seatScreenPool).
 * Used to disambiguate legacy/pre-restart seats with orphaned shell PIDs and to
 * detect coding harnesses running inside SSH/containers where `/proc` cannot inspect them.
 * Returns `null` whenever a plain shell prompt is visible so exiting a harness cleanly reverts to `sh`.
 */
export function detectHarnessFromScreen(screenLines) {
	if (!Array.isArray(screenLines) || screenLines.length === 0) return null
	const nonEmpty = screenLines.map((l) => String(l || '')).filter((l) => l.trim().length > 0)
	if (nonEmpty.length === 0) return null
	const tail = nonEmpty.slice(-14).join('\n')
	const all = nonEmpty.slice(-40).join('\n')
	const lastLine = nonEmpty[nonEmpty.length - 1].trim()

	// If the very last non-empty line is a plain interactive shell prompt, do NOT override with stale scrollback!
	if (/^(?:[\w.-]+@[\w.-]+[:\s~\/a-zA-Z0-9._-]*)?[\$#%❯]\s*$/.test(lastLine)) {
		return null
	}

	// OpenCode 1.x / 2.x footer & splash
	if (
		/ctrl\+p\s+commands/i.test(tail) ||
		/shift\+tab\s+agents/i.test(tail) ||
		(/\bOpenCode\b/i.test(tail) && /\b(?:Build|Plan)\b.*\b(?:tok\/s|max|Free|Go)\b/i.test(tail)) ||
		(/Ask anything/i.test(all) && /ctrl\+p\s+commands/i.test(all))
	) {
		return 'opencode'
	}
	// Codex CLI footer & prompt
	if (
		/Ask Codex to do anything/i.test(tail) ||
		/for shortcuts/i.test(tail) && /\bGPT-[\w.-]+/i.test(tail) ||
		/\b\?\s+for\s+shortcuts\b/i.test(tail) && /\bcodex\b/i.test(all)
	) {
		return 'codex'
	}
	// Claude Code footer & prompt
	if (
		/\bClaude Code\b/i.test(all) &&
		(/(?:shift\+tab|accept edits|bypass permissions|\?\s+for\s+shortcuts)/i.test(tail) || /╭─/.test(all))
	) {
		return 'claude'
	}
	// Grok Build
	if (/\bGrok\s+Build\b/i.test(all) || (/\bgrok-/i.test(tail) && /ctrl\+/i.test(tail))) {
		return 'grok'
	}
	// Antigravity (AGY)
	if (/\bAntigravity\b/i.test(all) && /\b(?:agy|gemini|esc)\b/i.test(tail)) {
		return 'agy'
	}
	// Gemini CLI
	if (/\bGemini\s+CLI\b/i.test(all) || (/\bgemini-\d/i.test(tail) && /type your message/i.test(tail))) {
		return 'gemini'
	}
	return null
}

export function getSeatPid(seatId) {
	return seatId ? seatPidCache.get(seatId) || null : null
}

export function forgetSeatPid(seatId) {
	const pid = seatPidCache.get(seatId)
	seatPidCache.delete(seatId)
	return pid || null
}

function readExistingDir(rawPath) {
	if (!rawPath || typeof rawPath !== 'string') return null
	let p = rawPath.replace(/ \(deleted\)$/, '').trim()
	if (!p) return null
	for (let hop = 0; hop < 16; hop++) {
		try {
			if (fs.statSync(p).isDirectory()) return p
		} catch {
			/* walk up */
		}
		const parent = path.dirname(p)
		if (!parent || parent === p) break
		p = parent
	}
	return null
}

function readExistingProcCwd(pid) {
	if (!Number.isInteger(pid) || pid <= 0) return null
	const raw = readProcCwd(pid)
	return raw ? readExistingDir(raw) : null
}

/**
 * Resolve the live working directory of a Lattice pane (`seat_id`) in O(1) syscalls
 * by inspecting `/proc/<tpgid>/cwd` and `/proc/<rootPid>/cwd`, with clean fallback
 * to `fallbackCwd` and `os.homedir()`.
 */
export function resolveLiveSeatCwd(seatId, { fallbackCwd = null, sessionDoc = null } = {}) {
	const home = os.homedir() || '/'
	let rootPid = seatId ? seatPidCache.get(seatId) || null : null
	let rootStat = rootPid ? parseProcStat(rootPid) : null
	if ((!rootStat || rootStat.state === 'Z') && sessionDoc && seatId) {
		detectLiveSeatPrograms(sessionDoc)
		rootPid = seatPidCache.get(seatId) || null
		rootStat = rootPid ? parseProcStat(rootPid) : null
	}

	if (rootStat && rootStat.state !== 'Z') {
		const rootProg = classifyProcessCommand(rootStat.comm, readProcCmdline(rootStat.pid))
		const rootIsHarness = Boolean(rootProg && rootProg !== 'sh')
		const tpgid = rootStat.tpgid

		if (tpgid > 0 && tpgid !== rootStat.pid) {
			const fgStat = parseProcStat(tpgid)
			if (fgStat && fgStat.state !== 'Z' && fgStat.ttyNr === rootStat.ttyNr) {
				const fgProg = classifyProcessCommand(fgStat.comm, readProcCmdline(fgStat.pid))
				// If root itself is a coding harness (codex/opencode/claude/etc.), ignore transient non-shell tool children
				const useFg = !rootIsHarness || fgProg === 'sh' || (fgProg && fgProg !== rootProg)
				if (useFg) {
					// Check if tpgid has deeper active child in same pgrp (e.g., nested shell)
					let targetPid = tpgid
					let cur = tpgid
					const seen = new Set([cur])
					for (let depth = 0; depth < 8; depth++) {
						const kids = readDirectChildPids(cur)
						let next = null
						for (const k of kids) {
							if (seen.has(k)) continue
							const ks = parseProcStat(k)
							if (ks && ks.state !== 'Z' && ks.pgrp === tpgid && ks.ttyNr === rootStat.ttyNr) {
								next = k
								break
							}
						}
						if (!next) break
						seen.add(next)
						cur = next
						targetPid = cur
					}
					const fgCwd =
						readExistingProcCwd(targetPid) || (targetPid !== tpgid ? readExistingProcCwd(tpgid) : null)
					if (fgCwd) {
						return {
							cwd: fgCwd,
							source: 'proc_fg',
							seat_id: seatId || null,
							pid: rootStat.pid,
							fg_pid: targetPid,
							home,
							hostname: os.hostname(),
							exists: true
						}
					}
				}
			}
		}

		const rootCwd = readExistingProcCwd(rootStat.pid)
		if (rootCwd) {
			return {
				cwd: rootCwd,
				source: 'proc_root',
				seat_id: seatId || null,
				pid: rootStat.pid,
				fg_pid: tpgid > 0 ? tpgid : rootStat.pid,
				home,
				hostname: os.hostname(),
				exists: true
			}
		}
	}

	const fb = readExistingDir(fallbackCwd)
	if (fb) {
		return {
			cwd: fb,
			source: 'seat_cwd',
			seat_id: seatId || null,
			pid: rootPid,
			fg_pid: null,
			home,
			hostname: os.hostname(),
			exists: true
		}
	}

	return {
		cwd: readExistingDir(home) || '/',
		source: 'home',
		seat_id: seatId || null,
		pid: rootPid,
		fg_pid: null,
		home,
		hostname: os.hostname(),
		exists: true
	}
}

/**
 * Resolve which Lattice pane (`seat_id`) owns a calling CLI process (`callerPid`)
 * in O(process-tree depth) (~0.04ms) by walking `/proc/<pid>/stat` parent PIDs up
 * until hitting a cached seat root PID (or direct `lattice daemon` child).
 * Works on existing seats without env vars or restarting `lattice daemon`.
 */
export function findSeatIdForCallerPid(callerPid, sessionDoc = null) {
	const startPid = Number(callerPid)
	if (!Number.isInteger(startPid) || startPid <= 1) return null
	if (seatPidCache.size === 0 && sessionDoc) {
		detectLiveSeatPrograms(sessionDoc)
	}
	const pidToSeat = new Map()
	for (const [sid, pid] of seatPidCache.entries()) {
		if (pid > 0) pidToSeat.set(pid, sid)
	}
	if (pidToSeat.size === 0) return null

	let cur = startPid
	const visited = new Set()
	for (let hop = 0; hop < 32 && cur > 1; hop++) {
		if (visited.has(cur)) break
		visited.add(cur)
		const direct = pidToSeat.get(cur)
		if (direct) return direct
		const st = parseProcStat(cur)
		if (!st || !st.ppid || st.ppid === cur) break
		cur = st.ppid
	}
	return null
}

let cachedDaemonPid = null

function readDirectChildPids(pid, numThreads = 0) {
	if (IS_DARWIN) {
		return [...(getDarwinProcTable().childrenByPpid.get(Number(pid)) || [])]
	}
	const out = []
	// Fast-path for single-threaded processes (99% of sh/bash/zsh shells): skip readdirSync(/proc/<pid>/task)!
	if (numThreads === 1) {
		try {
			const raw = fs.readFileSync(`/proc/${pid}/task/${pid}/children`, 'utf8').trim()
			if (!raw) return out
			for (const tok of raw.split(/\s+/)) {
				const n = Number(tok)
				if (Number.isInteger(n) && n > 0) out.push(n)
			}
		} catch {
			/* process exited */
		}
		return out
	}
	let tids = []
	try {
		tids = fs.readdirSync(`/proc/${pid}/task`)
	} catch {
		return out
	}
	const seen = new Set()
	for (const tid of tids) {
		try {
			const raw = fs.readFileSync(`/proc/${pid}/task/${tid}/children`, 'utf8').trim()
			if (!raw) continue
			for (const tok of raw.split(/\s+/)) {
				const n = Number(tok)
				if (Number.isInteger(n) && n > 0 && !seen.has(n)) {
					seen.add(n)
					out.push(n)
				}
			}
		} catch {
			/* task exited between readdir and read */
		}
	}
	return out
}

function findDaemonPidFast() {
	if (cachedDaemonPid) {
		const st = parseProcStat(cachedDaemonPid)
		if (st && st.state !== 'Z') {
			return cachedDaemonPid
		}
		cachedDaemonPid = null
	}
	const fromFile = readLiveDaemonPidFromFile()
	if (fromFile) {
		cachedDaemonPid = fromFile
		return cachedDaemonPid
	}
	// One-time discovery fallback (runs only once per daemon lifetime)
	const procs = scanAllProcs()
	cachedDaemonPid = findDaemonPid(procs)
	return cachedDaemonPid
}

export function listDaemonChildPids() {
	const daemonPid = findDaemonPidFast()
	if (!daemonPid) return []
	const childPids = readDirectChildPids(daemonPid)
	const active = []
	for (const cpid of childPids) {
		const st = parseProcStat(cpid)
		if (st && st.ttyNr > 0 && st.state !== 'Z') active.push(st.pid)
	}
	return active.sort((a, b) => a - b)
}

/**
 * Inspect foreground process group (`tpgid`) and direct descendant subtree on the same TTY
 * using O(subtree) `/proc/<pid>/task/<tid>/children` reads instead of scanning all system PIDs.
 */
function detectForegroundInfoForRootPid(rootStat) {
	if (!rootStat) return { liveProgram: null, shellBusy: false }
	const ttyNr = rootStat.ttyNr
	const tpgid = rootStat.tpgid

	// 0. If the root process itself is already a coding harness (spawned directly as codex/opencode/claude/grok/agy/gemini),
	// NEVER downgrade it to `sh` when it executes a bash/tool subprocess!
	const rootDetectedEarly = classifyProcessCommand(rootStat.comm, readProcCmdline(rootStat.pid))
	if (rootDetectedEarly && rootDetectedEarly !== 'sh') {
		return { liveProgram: rootDetectedEarly, shellBusy: false }
	}

	// 1. Direct O(1) check on foreground process group leader (`tpgid`)
	if (tpgid > 0 && tpgid !== rootStat.pid) {
		const fgStat = parseProcStat(tpgid)
		if (fgStat && fgStat.state !== 'Z' && fgStat.ttyNr === ttyNr) {
			const detected = classifyProcessCommand(fgStat.comm, readProcCmdline(fgStat.pid))
			if (detected && detected !== 'sh') {
				return { liveProgram: detected, shellBusy: false }
			}
		}
	}

	// 2. Bounded BFS strictly over this seat's own child subtree (direct children checked first
	// so `sh -> opencode -> bash tool` ALWAYS keeps `opencode` even while a tool child holds tpgid)
	let fgNonRootAlive = false
	const queue = readDirectChildPids(rootStat.pid, rootStat.numThreads)
	const visited = new Set([rootStat.pid])
	let steps = 0
	while (queue.length > 0 && steps < 96) {
		const cpid = queue.shift()
		if (!cpid || visited.has(cpid)) continue
		visited.add(cpid)
		steps++
		const cur = parseProcStat(cpid)
		if (!cur || cur.state === 'Z') continue
		if (cur.pgrp === tpgid && cur.pid !== rootStat.pid) {
			fgNonRootAlive = true
		}
		if (cur.ttyNr === ttyNr || cur.pgrp === tpgid || cur.ppid === rootStat.pid) {
			const detected = classifyProcessCommand(cur.comm, readProcCmdline(cur.pid))
			if (detected && detected !== 'sh') {
				return { liveProgram: detected, shellBusy: false }
			}
		}
		for (const nextPid of readDirectChildPids(cur.pid, cur.numThreads)) {
			if (!visited.has(nextPid)) queue.push(nextPid)
		}
	}

	// 3. Fall back to root process itself (returned to `sh`)
	const rootDetected = rootDetectedEarly || 'sh'
	let shellBusy = false
	if (rootDetected === 'sh' && tpgid > 0 && tpgid !== rootStat.pid) {
		if (fgNonRootAlive) {
			shellBusy = true
		} else {
			const fgStat = parseProcStat(tpgid)
			shellBusy = Boolean(fgStat && fgStat.pid !== rootStat.pid && fgStat.state !== 'Z')
		}
	}
	return { liveProgram: rootDetected, shellBusy }
}

/**
 * Ultra-fast (~0.04ms) single-seat live program & shell_busy lookup using cached seat PID.
 * Returns `{ live_program, pid, shell_busy }` or `null` if the seat PID is not yet bound.
 */
export function detectLiveSeatProgramFast(seatId) {
	const pid = seatPidCache.get(seatId)
	if (!pid) return null
	const st = parseProcStat(pid)
	if (!st || st.ttyNr <= 0 || st.state === 'Z') {
		seatPidCache.delete(seatId)
		return null
	}
	const info = detectForegroundInfoForRootPid(st)
	return {
		live_program: info.liveProgram || 'sh',
		pid: st.pid,
		shell_busy: info.shellBusy
	}
}

/**
 * Map every seat in `sessionDoc` to its live foreground program (`sh`, `codex`, `claude`,
 * `opencode`, `grok`, `agy`, `gemini`) by inspecting ONLY `lattice daemon`'s child PTY subtrees.
 */
export function detectLiveSeatPrograms(sessionDoc, { screenHints = null } = {}) {
	const result = new Map()
	if (!sessionDoc || !Array.isArray(sessionDoc.workspaces)) return result

	const panes = []
	for (const ws of sessionDoc.workspaces) {
		for (const tab of ws.tabs || []) {
			for (const pane of tab.panes || []) {
				const screenHint =
					(screenHints && screenHints.get(pane.seat_id)) ||
					(Array.isArray(pane.screen) && pane.screen.length > 0 ? detectHarnessFromScreen(pane.screen) : null)
				panes.push({
					seat_id: pane.seat_id,
					program: pane.program || 'sh',
					cwd: pane.cwd || ws.cwd || '',
					screenHint: screenHint || null
				})
			}
		}
	}
	if (panes.length === 0) return result

	const daemonPid = findDaemonPidFast()
	if (!daemonPid) return result

	const usedPids = new Set()
	const matched = new Map()
	const fgMemo = new Map()
	const getFgInfo = (stat) => {
		let info = fgMemo.get(stat.pid)
		if (!info) {
			info = detectForegroundInfoForRootPid(stat)
			fgMemo.set(stat.pid, info)
		}
		return info
	}

	// Pass 1: O(seats) fast-path for already-bound seat_id -> pid bindings (zero directory scans!)
	for (const pane of panes) {
		const cachedPid = seatPidCache.get(pane.seat_id)
		if (cachedPid) {
			const stat = parseProcStat(cachedPid)
			if (stat && stat.ppid === daemonPid && stat.ttyNr > 0 && stat.state !== 'Z') {
				// If a cached binding says plain `sh` while the pane's live VT screen clearly shows a
				// coding harness (legacy orphan mismatch), allow Pass 2 to re-bind to the real PID!
				if (pane.screenHint && pane.screenHint !== 'sh') {
					const fgCheck = getFgInfo(stat)
					if (fgCheck.liveProgram === 'sh') {
						seatPidCache.delete(pane.seat_id)
						continue
					}
				}
				matched.set(pane.seat_id, stat)
				usedPids.add(stat.pid)
			} else {
				seatPidCache.delete(pane.seat_id)
			}
		}
	}

	// Pass 2: ONLY if any pane is unbound, read lattice daemon's direct child PIDs via `/proc/<pid>/task/*/children`
	if (matched.size < panes.length) {
		const childPids = readDirectChildPids(daemonPid).sort((a, b) => a - b)
		const childInfo = []
		for (const cpid of childPids) {
			if (usedPids.has(cpid)) continue
			const st = parseProcStat(cpid)
			if (!st || st.ttyNr <= 0 || st.state === 'Z') continue
			const fgInfo = getFgInfo(st)
			childInfo.push({
				stat: st,
				baseProgram: classifyProcessCommand(st.comm, readProcCmdline(st.pid)) || st.comm,
				liveProgram: fgInfo.liveProgram || 'sh',
				cwd: readProcCwd(st.pid)
			})
		}

		// Match panes with strong screenHints first so a live harness inside `sh` grabs its exact PID!
		const orderedPanes = panes.slice().sort((a, b) => {
			const ha = a.screenHint ? 1 : 0
			const hb = b.screenHint ? 1 : 0
			return hb - ha
		})

		for (const pane of orderedPanes) {
			if (matched.has(pane.seat_id)) continue
			const wantProg = classifyProcessCommand(pane.program, pane.program) || pane.program
			const wantCwd = pane.cwd ? path.resolve(pane.cwd) : ''
			let idx = -1
			if (pane.screenHint) {
				idx = childInfo.findIndex(
					(ci) => !usedPids.has(ci.stat.pid) && ci.liveProgram === pane.screenHint && (!wantCwd || ci.cwd === wantCwd)
				)
				if (idx === -1) {
					idx = childInfo.findIndex((ci) => !usedPids.has(ci.stat.pid) && ci.liveProgram === pane.screenHint)
				}
			}
			if (idx === -1) {
				idx = childInfo.findIndex(
					(ci) => !usedPids.has(ci.stat.pid) && ci.baseProgram === wantProg && (!wantCwd || ci.cwd === wantCwd)
				)
			}
			if (idx === -1) {
				idx = childInfo.findIndex((ci) => !usedPids.has(ci.stat.pid) && ci.baseProgram === wantProg)
			}
			if (idx !== -1) {
				const pick = childInfo[idx]
				matched.set(pane.seat_id, pick.stat)
				usedPids.add(pick.stat.pid)
				seatPidCache.set(pane.seat_id, pick.stat.pid)
			}
		}
	}

	for (const pane of panes) {
		const stat = matched.get(pane.seat_id)
		const info = stat ? getFgInfo(stat) : { liveProgram: pane.program, shellBusy: false }
		const resolvedLive =
			(info.liveProgram && info.liveProgram !== 'sh' ? info.liveProgram : null) ||
			pane.screenHint ||
			info.liveProgram ||
			pane.program
		result.set(pane.seat_id, {
			live_program: resolvedLive,
			base_program: pane.program,
			pid: stat ? stat.pid : null,
			shell_busy: resolvedLive === 'sh' ? info.shellBusy : false
		})
	}

	return result
}

/**
 * Enrich a `session.get` document in-place with `live_program` (and `base_program`)
 * for every pane so the UI and CLI immediately reflect shells running coding harnesses.
 */
export function enrichSessionWithLiveHarnesses(sessionDoc, opts = {}) {
	const detected = detectLiveSeatPrograms(sessionDoc, opts)
	if (!sessionDoc || !Array.isArray(sessionDoc.workspaces)) return sessionDoc
	for (const ws of sessionDoc.workspaces) {
		for (const tab of ws.tabs || []) {
			for (const pane of tab.panes || []) {
				const info = detected.get(pane.seat_id)
				if (info) {
					pane.base_program = pane.program || 'sh'
					pane.live_program = info.live_program
					pane.pid = info.pid
					pane.shell_busy = Boolean(info.shell_busy)
				}
			}
		}
	}
	return sessionDoc
}
