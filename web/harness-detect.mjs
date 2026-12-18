/**
 * Real-time foreground coding harness detection for Lattice PTY seats.
 *
 * Inspects `/proc/<pid>/stat` (`tpgid`) and `/proc/<tpgid>/{comm,cmdline}` of
 * `latticed`'s child PTY processes so that launching `codex`, `claude`, `opencode`,
 * `grok`, `agy`, or `gemini` inside a shell pane dynamically promotes the pane from
 * `shell` to that harness — and closing the harness reverts it cleanly back to `shell`.
 */

import fs from 'node:fs'
import path from 'node:path'

const KNOWN_HARNESS_MATCHERS = [
	{ program: 'codex', re: /(?:^|\/|\s)(?:@openai\/)?codex(?:\.js|\.mjs|\.cjs)?(?:\s|$)/i },
	{ program: 'claude', re: /(?:^|\/|\s)(?:@anthropic-ai\/)?claude(?:-code)?(?:\.js|\.mjs|\.cjs)?(?:\s|$)/i },
	{ program: 'opencode', re: /(?:^|\/|\s)opencode(?:\.real)?(?:\s|$)/i },
	{ program: 'grok', re: /(?:^|\/|\s)(?:grok|xai-grok(?:-agent-host)?)(?:\.cjs|\.js)?(?:\s|$)/i },
	{ program: 'agy', re: /(?:^|\/|\s)agy(?:\.real)?(?:\s|$)/i },
	{ program: 'gemini', re: /(?:^|\/|\s)(?:@google\/)?gemini(?:-cli)?(?:\.js|\.mjs)?(?:\s|$)/i }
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
	try {
		const raw = fs.readFileSync(`/proc/${pid}/stat`, 'utf8')
		const rparen = raw.lastIndexOf(')')
		if (rparen === -1) return null
		const lparen = raw.indexOf('(')
		const comm = raw.slice(lparen + 1, rparen)
		const fields = raw.slice(rparen + 2).trim().split(/\s+/)
		// fields[0]=state, [1]=ppid, [2]=pgrp, [3]=session, [4]=tty_nr, [5]=tpgid
		return {
			pid,
			comm,
			state: fields[0] || '',
			ppid: Number(fields[1]) || 0,
			pgrp: Number(fields[2]) || 0,
			session: Number(fields[3]) || 0,
			ttyNr: Number(fields[4]) || 0,
			tpgid: Number(fields[5]) || 0
		}
	} catch {
		return null
	}
}

function readProcCmdline(pid) {
	try {
		return fs.readFileSync(`/proc/${pid}/cmdline`, 'utf8').replace(/\0+/g, ' ').trim()
	} catch {
		return ''
	}
}

function readProcCwd(pid) {
	try {
		return fs.readlinkSync(`/proc/${pid}/cwd`)
	} catch {
		return ''
	}
}

function scanAllProcs() {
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

function findLatticedPid(procs) {
	// Prefer a latticed owned by current UID
	const myUid = typeof process.getuid === 'function' ? process.getuid() : null
	const candidates = procs.filter((p) => p.comm === 'latticed')
	if (candidates.length === 0) return null
	if (myUid == null || candidates.length === 1) return candidates[0].pid
	for (const c of candidates) {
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

export function getSeatPid(seatId) {
	return seatId ? seatPidCache.get(seatId) || null : null
}

export function forgetSeatPid(seatId) {
	const pid = seatPidCache.get(seatId)
	seatPidCache.delete(seatId)
	return pid || null
}

export function listLatticedChildPids() {
	const procs = scanAllProcs()
	const daemonPid = findLatticedPid(procs)
	if (!daemonPid) return []
	return procs
		.filter((p) => p.ppid === daemonPid && p.ttyNr > 0)
		.sort((a, b) => a.pid - b.pid)
		.map((p) => p.pid)
}

/**
 * Inspect foreground process group (`tpgid`) and descendant processes on the same TTY
 * for a given seat root PID to determine whether a coding harness or shell is active.
 */
function detectForegroundProgramForRootPid(rootStat, procsByPgrp, procsByPpid) {
	if (!rootStat) return null
	const ttyNr = rootStat.ttyNr
	const tpgid = rootStat.tpgid

	// 1. Check all processes in the controlling TTY's foreground process group
	const fgProcs = tpgid > 0 ? procsByPgrp.get(tpgid) || [] : []
	for (const p of fgProcs) {
		if (p.ttyNr !== ttyNr) continue
		const cmd = readProcCmdline(p.pid)
		const detected = classifyProcessCommand(p.comm, cmd)
		if (detected && detected !== 'sh') return detected
	}

	// 2. Check active child/descendant processes on the same TTY (handles wrappers like `sh -c ...` or node launchers)
	const queue = [...(procsByPpid.get(rootStat.pid) || [])]
	const visited = new Set([rootStat.pid])
	while (queue.length > 0) {
		const cur = queue.shift()
		if (!cur || visited.has(cur.pid)) continue
		visited.add(cur.pid)
		if (cur.state !== 'Z' && (cur.ttyNr === ttyNr || cur.pgrp === tpgid)) {
			const cmd = readProcCmdline(cur.pid)
			const detected = classifyProcessCommand(cur.comm, cmd)
			if (detected && detected !== 'sh') return detected
		}
		for (const child of procsByPpid.get(cur.pid) || []) {
			if (!visited.has(child.pid)) queue.push(child)
		}
	}

	// 3. Fall back to root process itself (e.g., pane was spawned directly as `codex` or returned to `sh`)
	const rootDetected = classifyProcessCommand(rootStat.comm, readProcCmdline(rootStat.pid))
	return rootDetected || 'sh'
}

/**
 * Map every seat in `sessionDoc` to its live foreground program (`sh`, `codex`, `claude`,
 * `opencode`, `grok`, `agy`, `gemini`) by inspecting `latticed`'s child PTY processes.
 *
 * Returns a Map<seat_id, { live_program: string, base_program: string, pid: number | null }>.
 */
export function detectLiveSeatPrograms(sessionDoc) {
	const result = new Map()
	if (!sessionDoc || !Array.isArray(sessionDoc.workspaces)) return result

	const panes = []
	for (const ws of sessionDoc.workspaces) {
		for (const tab of ws.tabs || []) {
			for (const pane of tab.panes || []) {
				panes.push({
					seat_id: pane.seat_id,
					program: pane.program || 'sh',
					cwd: pane.cwd || ws.cwd || ''
				})
			}
		}
	}
	if (panes.length === 0) return result

	const procs = scanAllProcs()
	const daemonPid = findLatticedPid(procs)
	if (!daemonPid) return result

	const procsByPid = new Map()
	const procsByPgrp = new Map()
	const procsByPpid = new Map()
	for (const p of procs) {
		procsByPid.set(p.pid, p)
		if (!procsByPgrp.has(p.pgrp)) procsByPgrp.set(p.pgrp, [])
		procsByPgrp.get(p.pgrp).push(p)
		if (!procsByPpid.has(p.ppid)) procsByPpid.set(p.ppid, [])
		procsByPpid.get(p.ppid).push(p)
	}

	const children = (procsByPpid.get(daemonPid) || [])
		.filter((p) => p.ttyNr > 0 && p.state !== 'Z')
		.sort((a, b) => a.pid - b.pid)

	const usedPids = new Set()
	const matched = new Map()

	// Pass 1: honor valid cached seat_id -> pid bindings
	for (const pane of panes) {
		const cachedPid = seatPidCache.get(pane.seat_id)
		if (cachedPid) {
			const stat = procsByPid.get(cachedPid)
			if (stat && stat.ppid === daemonPid && stat.ttyNr > 0 && stat.state !== 'Z') {
				matched.set(pane.seat_id, stat)
				usedPids.add(stat.pid)
			} else {
				seatPidCache.delete(pane.seat_id)
			}
		}
	}

	// Pass 2: match remaining panes to remaining latticed children by base program + cwd in spawn order
	const remainingChildren = children.filter((c) => !usedPids.has(c.pid))
	const childInfo = remainingChildren.map((c) => ({
		stat: c,
		baseProgram: classifyProcessCommand(c.comm, readProcCmdline(c.pid)) || c.comm,
		cwd: readProcCwd(c.pid)
	}))

	// First exact (baseProgram + cwd) matches, then baseProgram-only matches
	for (const pane of panes) {
		if (matched.has(pane.seat_id)) continue
		const wantProg = classifyProcessCommand(pane.program, pane.program) || pane.program
		const wantCwd = pane.cwd ? path.resolve(pane.cwd) : ''
		let idx = childInfo.findIndex(
			(ci) => !usedPids.has(ci.stat.pid) && ci.baseProgram === wantProg && (!wantCwd || ci.cwd === wantCwd)
		)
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

	for (const pane of panes) {
		const stat = matched.get(pane.seat_id)
		const liveProgram = stat
			? detectForegroundProgramForRootPid(stat, procsByPgrp, procsByPpid) || pane.program
			: pane.program
		let shellBusy = false
		if (stat && liveProgram === 'sh' && stat.tpgid > 0 && stat.tpgid !== stat.pid) {
			const fgGroup = procsByPgrp.get(stat.tpgid) || []
			shellBusy = fgGroup.some((p) => p.pid !== stat.pid && p.state !== 'Z')
		}
		result.set(pane.seat_id, {
			live_program: liveProgram,
			base_program: pane.program,
			pid: stat ? stat.pid : null,
			shell_busy: shellBusy
		})
	}

	return result
}

/**
 * Enrich a `session.get` document in-place with `live_program` (and `base_program`)
 * for every pane so the UI and CLI immediately reflect shells running coding harnesses.
 */
export function enrichSessionWithLiveHarnesses(sessionDoc) {
	const detected = detectLiveSeatPrograms(sessionDoc)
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
