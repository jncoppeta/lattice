/**
 * Accurate live agent status detection (`idle` | `working` | `blocked` | `done` | `error`)
 * modeled directly on Herdr's per-harness screen/OSC manifest rules and Ovis's hysteresis
 * and completion tracker.
 *
 * Authority tiers (highest -> lowest):
 *   1. OSC 7501 structured status (`\x1b]7501;state=...`) emitted by modern TUIs (OpenCode, AGY)
 *   2. OSC 0/2 terminal title & OSC 9;4 progress emitted in live raw PTY bytes
 *   3. Anchored per-harness VT screen rules (Claude, Codex, OpenCode, Grok Build, AGY)
 *   4. Foreground process inspection (`tpgid != rootPid`) for plain shells (`sh`/`bash`/`zsh`)
 *
 * Anti-false-positive rules:
 * - Never treats cursor blinks, clock ticks, or resize redraws as `working`
 * - Asymmetric hysteresis: immediate on explicit working/blocked/visible_idle;
 *   debounced (700ms / 3 polls) on working -> fallback-idle; 2-poll debounce on blocked -> clear
 * - Tracks `working -> idle` completions as `done` until cleared via `markPaneSeen(seatId)`
 */

import { detectLiveSeatPrograms } from './harness-detect.mjs'

const OSC_TITLE_RE = /\x1b\](?:0|2);([^\x07\x1b]*)(?:\x07|\x1b\\)/g
const OSC_PROGRESS_RE = /\x1b\]9;4;([^\x07\x1b]*)(?:\x07|\x1b\\)/g

const BRAILLE_SPINNER_RE = /[\u2801-\u28FF]/
const CLAUDE_TITLE_SPIN_RE = /^[\u2800-\u28FF\u25D0-\u25D3]\s/
const CODEX_TITLE_SPIN_RE = /(?:^|\s)[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏](?:\s|$)/

const WORKING_TO_IDLE_DEBOUNCE_MS = 700
const WORKING_TO_IDLE_POLLS = 3
const BLOCKED_CLEAR_POLLS = 2

export function extractOscSignalsFromRawChunk(chunk) {
	if (!chunk || !chunk.includes('\x1b]')) return { title: null, progress: null }
	let title = null
	let progress = null

	OSC_TITLE_RE.lastIndex = 0
	let m
	while ((m = OSC_TITLE_RE.exec(chunk)) !== null) {
		title = m[1]
	}

	OSC_PROGRESS_RE.lastIndex = 0
	while ((m = OSC_PROGRESS_RE.exec(chunk)) !== null) {
		progress = `4;${m[1]}`
	}

	return { title, progress }
}

function nonEmptyLines(lines) {
	return (lines || []).map((l) => String(l || '')).filter((l) => l.trim().length > 0)
}

function tailNonEmpty(lines, count) {
	const ne = nonEmptyLines(lines)
	return ne.slice(-count)
}

/**
 * Pure per-harness screen + OSC classifier (Herdr manifest + Ovis rules).
 * Returns `{ state, visibleIdle?, skipUpdate?, kind?, message? }`.
 */
export function evaluateHarnessStatus({
	program = 'sh',
	screenLines = [],
	oscTitle = '',
	oscProgress = '',
	osc7501 = null,
	shellBusy = false
}) {
	const prog = String(program || 'sh').trim().toLowerCase()
	const title = String(oscTitle || '').trim()
	const progress = String(oscProgress || '').trim()

	// Tier 1: OSC 7501 structured status (highest authority when fresh and not cleared)
	if (osc7501 && osc7501.state && osc7501.state !== 'clear') {
		// Ovis quirk fix: AGY emits blocked "Approve plan" when waiting on artifact review while prompt is live
		if (
			prog === 'agy' &&
			osc7501.state === 'blocked' &&
			/approve plan/i.test(osc7501.message || '')
		) {
			return { state: 'done', visibleIdle: true, message: osc7501.message || 'Plan ready' }
		}
		if (osc7501.state === 'working') {
			return { state: 'working', message: osc7501.message || '' }
		}
		if (osc7501.state === 'blocked') {
			return { state: 'blocked', kind: osc7501.kind, message: osc7501.message || '' }
		}
		if (osc7501.state === 'done') {
			return { state: 'done', visibleIdle: true, message: osc7501.message || '' }
		}
		if (osc7501.state === 'error') {
			return { state: 'error', message: osc7501.message || '' }
		}
		if (osc7501.state === 'idle') {
			// Fall through to check for unreported blocking dialogs on screen before trusting idle
		}
	}

	const allNonEmpty = nonEmptyLines(screenLines)
	const recentText = allNonEmpty.slice(-32).join('\n')
	const bottom2 = tailNonEmpty(screenLines, 2).join('\n')
	const bottom8 = tailNonEmpty(screenLines, 8).join('\n')
	const bottom12 = tailNonEmpty(screenLines, 12).join('\n')
	const bottom20 = tailNonEmpty(screenLines, 20).join('\n')
	const top20 = allNonEmpty.slice(0, 20).join('\n')

	// Plain shell: working strictly when a non-shell foreground child job owns the TTY (`tpgid != rootPid`)
	if (prog === 'sh' || prog === 'bash' || prog === 'zsh' || prog === 'fish' || prog === 'dash') {
		return shellBusy
			? { state: 'working', message: '' }
			: { state: 'idle', visibleIdle: true, message: '' }
	}

	// OpenCode rules (Herdr opencode.toml + live OpenCode 2.x UI)
	if (prog === 'opencode') {
		const bottom14 = tailNonEmpty(screenLines, 14).join('\n')
		const atRestFooter = /ctrl\+p\s+commands/i.test(bottom4Text(allNonEmpty))
		const activeWorkingHint =
			/(?:press\s+)?(?:esc|ctrl\+c)\s+(?:again\s+)?to\s+interrupt/i.test(bottom8) ||
			/\besc\s+interrupt\b/i.test(bottom8)
		if (
			/△\s*Permission required/i.test(recentText) ||
			(!atRestFooter &&
				!activeWorkingHint &&
				(/\bPermission required\b/i.test(bottom14) ||
					(/\bAllow once\b/i.test(bottom14) && /\b(?:Allow always|Reject)\b/i.test(bottom14)))) ||
			(/esc\s+dismiss/i.test(bottom12) &&
				/enter\s+(?:confirm|submit|toggle)/i.test(bottom12) &&
				/(?:↑↓|select|⇆\s*tab)/i.test(bottom12))
		) {
			return { state: 'blocked', kind: 'permission', message: 'Permission required' }
		}
		// Interactive OpenCode 2.6+ Question tool prompt (`→ Asked 1 question` / `Questions` / `Type your own answer`)
		if (
			!atRestFooter &&
			!activeWorkingHint &&
			(/\bType your own answer\b/i.test(bottom14) ||
				(/^\s*┃?\s*Questions\s*$/m.test(bottom14) && /\b1\.\s+\S/.test(bottom14)) ||
				(/→\s*Asked\s+\d+\s+question/i.test(bottom14) && /\b1\.\s+\S/.test(bottom14)))
		) {
			return { state: 'blocked', kind: 'question', message: 'Waiting for answer' }
		}
		if (
			/(?:press\s+)?(?:esc|ctrl\+c)\s+(?:again\s+)?to\s+interrupt/i.test(bottom14) ||
			/\besc\s+interrupt\b/i.test(bottom14) ||
			/press\s+ctrl\+b\s+to\s+move\s+running\s+work/i.test(bottom14) ||
			/\brunning\s+(?:command|skill)\b/i.test(bottom14) ||
			/\b\d+\s+shells?\b/i.test(bottom8) ||
			/[■⬝▪▫]{4,}/.test(bottom8) ||
			/^\s*[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]\s+\S/m.test(bottom14)
		) {
			return { state: 'working', message: '' }
		}
		if (title && CODEX_TITLE_SPIN_RE.test(title)) {
			return { state: 'working', message: '' }
		}
		// OpenCode at rest shows `ctrl+p commands` footer and no interrupt hint
		if (atRestFooter) {
			return { state: 'idle', visibleIdle: true, message: '' }
		}
		return { state: 'idle', visibleIdle: false, message: '' }
	}

	// Codex rules (Herdr codex.toml + live Codex 0.178+ UI)
	if (prog === 'codex') {
		if (/↑\/↓\s+to\s+scroll/i.test(bottom8) && /q\s+to\s+quit/i.test(bottom8)) {
			return { state: 'idle', skipUpdate: true }
		}
		if (
			/action required/i.test(title) ||
			(/do you trust the contents of this directory/i.test(top20) && /enter/i.test(top20)) ||
			(/update available/i.test(bottom20) && /enter\s+continue.*esc\s+skip/i.test(bottom20)) ||
			/press enter to confirm or esc to cancel/i.test(bottom12) ||
			/enter to submit (?:answer|all)/i.test(bottom12) ||
			/allow command\?/i.test(bottom12)
		) {
			return { state: 'blocked', kind: 'permission', message: 'Action required' }
		}
		// Check live VT screen working indicators FIRST (higher authority than sticky OSC title)
		const bottomLines = tailNonEmpty(screenLines, 12)
		for (const line of bottomLines) {
			if (/reconnect failed/i.test(line)) continue
			if (
				/\((?:[0-9]+[hm]\s+)*[0-9]+s\s*[•·]\s*esc\s+to\s+interrupt\)/i.test(line) ||
				/^\s*[•·⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]\s*(?:Working|Thinking|Running|Searching|Editing|Reading|Planning)\b.*\(\d+[smh]/i.test(
					line
				) ||
				/\besc\s+to\s+interrupt\b/i.test(line)
			) {
				return { state: 'working', message: '' }
			}
		}
		// Explicit visible idle screen (`Worked for 3s`, `› Ask Codex to do anything`, `? for shortcuts`)
		// overrides any stale Braille spinner left behind in OSC 0/2 title!
		if (
			/ask codex to do anything|\?\s+for\s+shortcuts|\bworked\s+for\s+\d+[smh]/i.test(bottom12)
		) {
			return { state: 'idle', visibleIdle: true, message: '' }
		}
		if (CODEX_TITLE_SPIN_RE.test(title)) {
			return { state: 'working', message: '' }
		}
		if (title && !CODEX_TITLE_SPIN_RE.test(title) && !/action required/i.test(title)) {
			return { state: 'idle', visibleIdle: true, message: '' }
		}
		return { state: 'idle', visibleIdle: false, message: '' }
	}

	// Claude Code rules (Herdr claude.toml)
	if (prog === 'claude') {
		if (
			/showing detailed transcript/i.test(bottom12) ||
			/select model/i.test(bottom12)
		) {
			return { state: 'idle', skipUpdate: true }
		}
		if (
			(/esc\s+to\s+cancel/i.test(bottom12) &&
				/enter\s+to\s+(?:confirm|select)/i.test(bottom12)) ||
			(/do you want to proceed\?/i.test(bottom12) && /1\.\s*yes/i.test(bottom12)) ||
			(/mcp server.*requests your input/i.test(bottom12) && /accept/i.test(bottom12))
		) {
			return { state: 'blocked', kind: 'permission', message: 'Confirmation required' }
		}
		if (
			/^\s*[⏸⏵].*esc\s+to\s+interrupt/im.test(bottom12) ||
			/\besc\s+to\s+interrupt\b/i.test(bottom12) ||
			/^\s*[*·✢✳✶✻✽]\s+\S.*…(?:\s+\(\d+[smh]|\s*$)/m.test(bottom12) ||
			/waiting for \d+ background agent/i.test(bottom12)
		) {
			return { state: 'working', message: '' }
		}
		if (
			/^✳\s/.test(title) ||
			progress === '4;0' ||
			progress === '4;0;0' ||
			(/^\s*❯/m.test(bottom8) && !/enter\s+to\s+select|esc\s+to\s+cancel/i.test(bottom8))
		) {
			return { state: 'idle', visibleIdle: true, message: '' }
		}
		if (CLAUDE_TITLE_SPIN_RE.test(title)) {
			return { state: 'working', message: '' }
		}
		return { state: 'idle', visibleIdle: false, message: '' }
	}

	// Grok Build rules (Herdr grok.toml)
	if (prog === 'grok') {
		if (
			/action required/i.test(title) ||
			/^\s*┃\s+[0-9a-z]+\s+\([●○]\)\s/m.test(recentText) ||
			/no,\s*quit\b/i.test(recentText) ||
			/trust\s+(?:this|the)\s+(?:folder|directory|workspace)/i.test(recentText) ||
			(/:select/i.test(bottom2) && /ctrl\+o:yolo/i.test(bottom2) && /ctrl\+c:cancel/i.test(bottom2)) ||
			(/tab:scrollback/i.test(bottom2) && /shift\+x:dismiss/i.test(bottom2))
		) {
			return { state: 'blocked', kind: 'permission', message: 'Action required' }
		}
		if (
			/^\s*[\u2801-\u28FF]\s.*\[stop\]\s*$/m.test(recentText) ||
			(/ctrl\+\.:shortcuts/i.test(bottom2) && /(?:esc|ctrl\+c):cancel/i.test(bottom2)) ||
			progress === '4;1;-1' ||
			(/(?:^|\s)[\u2801-\u28FF](?:\s|$)/.test(title))
		) {
			return { state: 'working', message: '' }
		}
		if (
			(/(?:^|\s-\s)grok$/i.test(title) && !BRAILLE_SPINNER_RE.test(title)) ||
			progress === '4;0;0' ||
			(/ctrl\+\.:shortcuts/i.test(bottom2) && !/(?:esc|ctrl\+c):cancel/i.test(bottom2))
		) {
			return { state: 'idle', visibleIdle: true, message: '' }
		}
		return { state: 'idle', visibleIdle: false, message: '' }
	}

	// AGY rules (Herdr agy.toml)
	if (prog === 'agy') {
		if (
			(/navigate/i.test(bottom2) && /tab\s+amend/i.test(bottom2)) ||
			(/navigate/i.test(bottom2) && /esc\s+skip/i.test(bottom2)) ||
			(/trust/i.test(bottom8) && /enter\s+confirm/i.test(bottom8))
		) {
			return { state: 'blocked', kind: 'permission', message: 'Confirmation required' }
		}
		if (
			/^\s*─{3,}\s*esc\s+to\s+cancel\b/im.test(bottom2) ||
			/\besc\s+to\s+(?:cancel|interrupt)\b/i.test(bottom4Text(allNonEmpty)) ||
			/^\s*[\u2801-\u28FF]+\s+\S/m.test(bottom12)
		) {
			return { state: 'working', message: '' }
		}
		if (/\?\s+for\s+shortcuts/i.test(bottom4Text(allNonEmpty))) {
			return { state: 'idle', visibleIdle: true, message: '' }
		}
		return { state: 'idle', visibleIdle: false, message: '' }
	}

	// Gemini / generic TUI fallback
	if (/\besc\s+to\s+(?:interrupt|cancel)\b/i.test(bottom8)) {
		return { state: 'working', message: '' }
	}
	return { state: 'idle', visibleIdle: false, message: '' }
}

function bottom4Text(allNonEmpty) {
	return allNonEmpty.slice(-4).join('\n')
}

/**
 * Stateful tracker with Herdr/Ovis asymmetric hysteresis and completion (`done`) memory.
 */
export class AgentStatusTracker {
	constructor({ now = () => Date.now(), onChange = null } = {}) {
		this.now = now
		this.onChange = onChange
		/** @type {Map<string, any>} */
		this.seats = new Map()
		/** @type {Map<string, Set<Function>>} */
		this.listeners = new Map()
	}

	/** Event-driven per-seat state subscription (eliminates 80ms polling in waitSeat). */
	subscribe(seatId, fn) {
		if (!seatId || typeof fn !== 'function') return () => {}
		let set = this.listeners.get(seatId)
		if (!set) {
			set = new Set()
			this.listeners.set(seatId, set)
		}
		set.add(fn)
		return () => {
			const cur = this.listeners.get(seatId)
			if (!cur) return
			cur.delete(fn)
			if (cur.size === 0) this.listeners.delete(seatId)
		}
	}

	_emitSeat(seatId) {
		const set = this.listeners.get(seatId)
		if (!set || set.size === 0) return
		const st = this.get(seatId)
		for (const fn of Array.from(set)) {
			try {
				fn(st)
			} catch {
				/* ignore listener errors */
			}
		}
	}

	hasWorkingSeats() {
		for (const e of this.seats.values()) {
			if (e.state === 'working' || e.state === 'blocked') return true
		}
		return false
	}

	_ensure(seatId) {
		if (!this.seats.has(seatId)) {
			this.seats.set(seatId, {
				state: 'idle',
				kind: '',
				message: '',
				program: 'sh',
				oscTitle: '',
				oscProgress: '',
				osc7501: null,
				workedSinceSeen: false,
				workingSince: 0,
				pendingIdleSince: 0,
				pendingIdlePolls: 0,
				pendingBlockedClearPolls: 0,
				updatedAt: this.now()
			})
		}
		return this.seats.get(seatId)
	}

	/** Ingest live OSC 7501 / OSC 0 / OSC 2 / OSC 9;4 signals from raw PTY chunks. */
	ingestRawOsc(seatId, { osc7501 = null, title = null, progress = null, program = null } = {}) {
		const entry = this._ensure(seatId)
		let touched = false
		if (program) entry.program = program
		if (title !== null && title !== entry.oscTitle) {
			entry.oscTitle = title
			touched = true
		}
		if (progress !== null && progress !== entry.oscProgress) {
			entry.oscProgress = progress
			touched = true
		}
		if (osc7501) {
			entry.osc7501 = osc7501.state === 'clear' ? null : osc7501
			touched = true
		}
		if (touched) {
			return this.evaluate(seatId, {
				program: entry.program,
				screenLines: entry.lastScreenLines || [],
				shellBusy: entry.lastShellBusy || false
			})
		}
		return false
	}

	/** Mark a pane as viewed/interacted with so `done` clears cleanly to `idle`. */
	markSeen(seatId) {
		const entry = this.seats.get(seatId)
		if (!entry) return false
		entry.workedSinceSeen = false
		if (entry.state === 'done') {
			entry.state = 'idle'
			entry.message = ''
			entry.updatedAt = this.now()
			this.onChange?.(this.snapshot())
			return true
		}
		return false
	}

	/** Evaluate a pane's latest screen snapshot + process state with Herdr/Ovis hysteresis. */
	evaluate(seatId, { program = 'sh', screenLines = [], shellBusy = false } = {}) {
		const entry = this._ensure(seatId)
		const t = this.now()
		entry.program = program || entry.program
		entry.lastScreenLines = screenLines
		entry.lastShellBusy = shellBusy

		const raw = evaluateHarnessStatus({
			program: entry.program,
			screenLines,
			oscTitle: entry.oscTitle,
			oscProgress: entry.oscProgress,
			osc7501: entry.osc7501,
			shellBusy
		})

		if (raw.skipUpdate) return false

		// Clear stale Braille spinner OSC title once the live VT screen explicitly confirms idle
		if (raw.state === 'idle' && raw.visibleIdle && entry.oscTitle) {
			if (CODEX_TITLE_SPIN_RE.test(entry.oscTitle) || CLAUDE_TITLE_SPIN_RE.test(entry.oscTitle)) {
				entry.oscTitle = ''
			}
		}

		const prevState = entry.state
		let nextState = raw.state

		// Hysteresis 1: working -> idle fallback requires 700ms or 3 consecutive polls unless visibleIdle
		if (prevState === 'working' && nextState === 'idle' && !raw.visibleIdle) {
			if (!entry.pendingIdleSince) entry.pendingIdleSince = t
			entry.pendingIdlePolls += 1
			if (t - entry.pendingIdleSince < WORKING_TO_IDLE_DEBOUNCE_MS && entry.pendingIdlePolls < WORKING_TO_IDLE_POLLS) {
				return false
			}
		} else {
			entry.pendingIdleSince = 0
			entry.pendingIdlePolls = 0
		}

		// Hysteresis 2: blocked -> non-blocked requires 2 consecutive clear reads to avoid dialog repaint flap
		if (prevState === 'blocked' && nextState !== 'blocked') {
			entry.pendingBlockedClearPolls += 1
			if (entry.pendingBlockedClearPolls < BLOCKED_CLEAR_POLLS) {
				return false
			}
		} else {
			entry.pendingBlockedClearPolls = 0
		}

		// Completion tracking: working -> idle becomes `done` if the pane actually did work
		if (nextState === 'working' || nextState === 'blocked') {
			entry.workedSinceSeen = true
			if (!entry.workingSince) entry.workingSince = t
		} else if (nextState === 'idle') {
			const workedDuration = entry.workingSince ? t - entry.workingSince : 0
			entry.workingSince = 0
			if (entry.workedSinceSeen && workedDuration >= 400) {
				nextState = 'done'
			}
		} else if (nextState === 'done') {
			entry.workingSince = 0
			entry.workedSinceSeen = true
		}

		const nextMsg = raw.message || ''
		const nextKind = raw.kind || ''
		if (entry.state === nextState && entry.message === nextMsg && entry.kind === nextKind) {
			return false
		}

		entry.state = nextState
		entry.message = nextMsg
		entry.kind = nextKind
		entry.updatedAt = t
		this._emitSeat(seatId)
		this.onChange?.(this.snapshot())
		return true
	}

	/** Remove stale seats no longer in the session doc. */
	pruneSeats(validSeatIds) {
		let changed = false
		for (const seatId of this.seats.keys()) {
			if (!validSeatIds.has(seatId)) {
				this.seats.delete(seatId)
				changed = true
			}
		}
		if (changed) this.onChange?.(this.snapshot())
	}

	get(seatId) {
		const e = this.seats.get(seatId)
		if (!e) return { state: 'idle', kind: '', message: '', updatedAt: 0 }
		return { state: e.state, kind: e.kind, message: e.message, updatedAt: e.updatedAt }
	}

	snapshot() {
		const out = {}
		for (const [seatId, e] of this.seats.entries()) {
			out[seatId] = {
				state: e.state,
				kind: e.kind,
				message: e.message,
				program: e.program,
				updatedAt: e.updatedAt
			}
		}
		return out
	}
}

/**
 * Inspect whether a shell seat currently has a non-shell foreground child job (`tpgid != pid`).
 */
export function detectShellBusyMap(sessionDoc) {
	const detected = detectLiveSeatPrograms(sessionDoc)
	const busy = new Map()
	for (const [seatId, info] of detected.entries()) {
		busy.set(seatId, Boolean(info.shell_busy))
	}
	return busy
}
