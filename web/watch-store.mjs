/**
 * Lattice Native Watch / Timed Goal Loop Engine (`lattice.watch/v1`).
 *
 * Inspired by Shepard and rebuilt natively inside Lattice's Control Bus:
 *  - Zero extra OS daemon processes: single event-driven in-memory scheduler with
 *    atomic disk persistence (`~/.local/state/lattice/watches/`).
 *  - Idle-gated prompting: fires ONLY when target pane's agent is `idle` or `done`;
 *    never interrupts `working` or `blocked` (blocked emits 1 notification per episode).
 *  - Supports single repeating goal prompts, multi-step staged sequences (`steps[]`),
 *    reactive `on-idle` mode, native DAG progress injection + `--until-dag-done`
 *    auto-completion, `--stop-on` screen regex auto-completion, live mid-sleep `set`,
 *    one-shot instance-bound scheduled kills, append-only event logs, and full
 *    run-definition history + one-command `restart`.
 */

import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

export const WATCH_SCHEMA_VERSION = 'lattice.watch/v1'
export const MAX_PENDING_KILLS = 16
export const MIN_KILL_LEAD_MS = 5_000
export const MAX_KILL_LEAD_MS = 30 * 24 * 60 * 60 * 1000
export const DEFAULT_INTERVAL_SECS = 600
export const DEFAULT_MAX_MISSES = 5

const VALID_ID_RE = /^[a-z0-9][a-z0-9_-]{0,31}$/

export function defaultWatchStateDir() {
	if (process.env.LATTICE_WATCH_DIR) return process.env.LATTICE_WATCH_DIR
	if (process.env.LATTICE_STATE_DIR) return path.join(process.env.LATTICE_STATE_DIR, 'watches')
	const stateBase = process.env.XDG_STATE_HOME || path.join(os.homedir(), '.local', 'state')
	return path.join(stateBase, 'lattice', 'watches')
}

export function minIntervalSecs() {
	const raw = Number(process.env.LATTICE_WATCH_MIN_INTERVAL_SECS)
	if (Number.isFinite(raw) && raw >= 1) return Math.floor(raw)
	return 5
}

export function validWatchId(id) {
	return typeof id === 'string' && VALID_ID_RE.test(id)
}

export function slugifyWatchId(source, fallback = 'watch') {
	const raw = String(source || '')
		.toLowerCase()
		.replace(/[^a-z0-9]+/g, '-')
		.replace(/^-+|-+$/g, '')
		.slice(0, 26)
	const base = raw && /^[a-z0-9]/.test(raw) ? raw : fallback
	return base.slice(0, 32)
}

/**
 * Parse duration strings: `30s`, `5m`, `2h`, `1d`, `1h30m`, or bare seconds (`120`).
 * Returns integer seconds.
 */
export function parseDurationSecs(raw) {
	if (typeof raw === 'number' && Number.isFinite(raw) && raw > 0) {
		return Math.floor(raw)
	}
	const s = String(raw || '').trim().toLowerCase()
	if (!s) throw new Error('duration is required (e.g. 30s, 5m, 1h, 24h)')
	if (/^\d+$/.test(s)) {
		const n = Number(s)
		if (n <= 0) throw new Error(`duration must be > 0 (got "${raw}")`)
		return n
	}
	const re = /(\d+)\s*(d|h|m|s)/g
	let total = 0
	let matchedLen = 0
	let m
	while ((m = re.exec(s)) !== null) {
		const val = Number(m[1])
		const unit = m[2]
		if (unit === 'd') total += val * 86400
		else if (unit === 'h') total += val * 3600
		else if (unit === 'm') total += val * 60
		else total += val
		matchedLen += m[0].length
	}
	if (matchedLen !== s.replace(/\s+/g, '').length || total <= 0) {
		throw new Error(`invalid duration "${raw}" (expected e.g. 30s, 5m, 1h, 24h, or seconds)`)
	}
	return total
}

export function formatDurationShort(secs) {
	const n = Math.max(0, Math.round(Number(secs) || 0))
	if (n < 60) return `${n}s`
	if (n < 3600) {
		const m = Math.floor(n / 60)
		const s = n % 60
		return s ? `${m}m${s}s` : `${m}m`
	}
	if (n < 86400) {
		const h = Math.floor(n / 3600)
		const m = Math.floor((n % 3600) / 60)
		return m ? `${h}h${m}m` : `${h}h`
	}
	const d = Math.floor(n / 86400)
	const h = Math.floor((n % 86400) / 3600)
	return h ? `${d}d${h}h` : `${d}d`
}

/**
 * Parse RFC3339-ish timestamp (`YYYY-MM-DDTHH:MM[:SS][Z|±HH:MM]`) into epoch ms.
 * Bare timestamps without offset default to UTC (matching Shepard).
 */
export function parseTimestampMs(raw) {
	const s = String(raw || '').trim()
	if (!s) throw new Error('timestamp is required')
	const normalized = /(?:Z|[+-]\d{2}:?\d{2})$/i.test(s) ? s : `${s}Z`
	const ms = Date.parse(normalized)
	if (!Number.isFinite(ms)) {
		throw new Error(`invalid timestamp "${raw}" (expected YYYY-MM-DDTHH:MM[:SS][Z|±HH:MM])`)
	}
	return ms
}

export function buildWatchPrompt(watch, { dag = null, isShell = false } = {}) {
	const nextTick = (watch.tick_count || 0) + 1
	const steps = Array.isArray(watch.steps) ? watch.steps : []
	let activeMsg = watch.message || ''
	let stepTag = ''
	if (steps.length > 0) {
		const idx = Math.min(Math.max(0, watch.step_index || 0), steps.length - 1)
		activeMsg = steps[idx]
		stepTag = ` step ${idx + 1}/${steps.length}`
	}
	// Plain shell panes (`--allow-shell`): send raw message verbatim without wrapper/backticks!
	if (isShell) {
		return String(activeMsg).trim()
	}
	const maxPart = watch.max_ticks ? `/${watch.max_ticks}` : ''
	const lines = [`[lattice-watch ${watch.id}] tick ${nextTick}${maxPart}${stepTag}`]
	if (watch.goal && String(watch.goal).trim()) {
		lines.push(`Goal: ${String(watch.goal).trim()}`)
	}
	if (dag && Array.isArray(dag.nodes) && dag.nodes.length > 0) {
		const readyStr = dag.ready?.length ? ` ready:${dag.ready.join(',')}` : ''
		lines.push(`DAG: "${dag.title || 'Task DAG'}" [${dag.done_count}/${dag.total} ${dag.pct}% ${dag.state}]${readyStr}`)
	}
	lines.push(`Message: ${String(activeMsg).trim()}`)
	lines.push(
		`Self-service: lattice watch set ${watch.id} --message "..." | Done? lattice watch stop ${watch.id} --reason "<evidence>"`
	)
	return lines.join('\n')
}

export function createWatchStore({
	stateDir = defaultWatchStateDir(),
	resolvePane = null,
	getLiveSeatIds = null,
	deliverPrompt = null,
	readScreen = null,
	getDagForSeat = null,
	onNotify = null,
	onChange = null,
	nowFn = () => Date.now()
} = {}) {
	/** @type {Map<string, any>} id -> Watch */
	const watches = new Map()
	/** @type {Map<string, any>} schedule_id -> ScheduledKill */
	const kills = new Map()
	/** @type {Map<string, ReturnType<typeof setTimeout>>} */
	const watchTimers = new Map()
	/** @type {Map<string, ReturnType<typeof setTimeout>>} */
	const killTimers = new Map()
	/** @type {Set<string>} */
	const tickingIds = new Set()
	/** @type {Map<string, number>} seat_id -> consecutive missing checks in live session */
	const absentSeatStrikes = new Map()
	let globalEnabled = true
	let driftGuardTimer = null
	let persistTimer = null
	let persistDirty = false
	let rev = 0
	let closed = false

	const stateFile = stateDir ? path.join(stateDir, 'watches.json') : ''
	const eventsDir = stateDir ? path.join(stateDir, 'events') : ''
	const historyDir = stateDir ? path.join(stateDir, 'history') : ''

	function ensureDirs() {
		if (!stateDir) return
		try {
			fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 })
			fs.mkdirSync(eventsDir, { recursive: true, mode: 0o700 })
			fs.mkdirSync(historyDir, { recursive: true, mode: 0o700 })
		} catch {
			/* ignore read-only test envs */
		}
	}

	function persistStateSync() {
		if (!stateFile) return
		if (persistTimer) {
			clearTimeout(persistTimer)
			persistTimer = null
		}
		persistDirty = false
		try {
			ensureDirs()
			const payload = JSON.stringify(
				{
					schema: WATCH_SCHEMA_VERSION,
					rev,
					global_enabled: globalEnabled,
					watches: Array.from(watches.values()),
					kills: Array.from(kills.values())
				},
				null,
				2
			)
			const tmp = `${stateFile}.tmp.${process.pid}.${Math.random().toString(36).slice(2, 6)}`
			fs.writeFileSync(tmp, payload, { encoding: 'utf8', mode: 0o600 })
			fs.renameSync(tmp, stateFile)
		} catch {
			/* ignore */
		}
	}

	function persistState() {
		if (!stateFile) return
		persistDirty = true
		if (persistTimer) return
		persistTimer = setTimeout(() => {
			persistTimer = null
			if (persistDirty) persistStateSync()
		}, 20)
		persistTimer.unref?.()
	}

	function appendEvent(watchId, event, actor = 'system', extra = {}) {
		if (!eventsDir || !watchId) return
		try {
			ensureDirs()
			const now = nowFn()
			const rec = {
				ts: new Date(now).toISOString(),
				epoch_ms: now,
				event,
				id: watchId,
				actor: actor || 'system',
				...extra
			}
			const logFile = path.join(eventsDir, `${watchId}.jsonl`)
			fs.appendFileSync(logFile, `${JSON.stringify(rec)}\n`, {
				encoding: 'utf8',
				mode: 0o600
			})
			// Bounded rotation for multi-day watches: trim if log exceeds ~512 KiB
			try {
				const st = fs.statSync(logFile)
				if (st.size > 512 * 1024) {
					const kept = fs.readFileSync(logFile, 'utf8').trim().split('\n').slice(-2000).join('\n') + '\n'
					const tmp = `${logFile}.tmp.${process.pid}`
					fs.writeFileSync(tmp, kept, { encoding: 'utf8', mode: 0o600 })
					fs.renameSync(tmp, logFile)
				}
			} catch {
				/* ignore */
			}
		} catch {
			/* ignore */
		}
	}

	function saveHistorySnapshot(watch, { source = 'start', actor = 'cli' } = {}) {
		if (!historyDir || !watch?.run_id) return
		try {
			ensureDirs()
			const snap = {
				schema: WATCH_SCHEMA_VERSION,
				run_id: watch.run_id,
				watch_id: watch.id,
				source,
				actor,
				created_at: watch.created_at,
				target_seat_id: watch.target_seat_id,
				target: watch.target,
				target_label: watch.target_label,
				goal: watch.goal,
				message: watch.message,
				steps: [...(watch.steps || [])],
				step_loop: watch.step_loop || 'once',
				interval_secs: watch.interval_secs,
				mode: watch.mode || 'interval',
				ttl_secs: watch.ttl_secs ?? null,
				max_ticks: watch.max_ticks ?? null,
				max_misses: watch.max_misses,
				no_initial_tick: Boolean(watch.no_initial_tick),
				until_dag_done: Boolean(watch.until_dag_done),
				stop_on_regex: watch.stop_on_regex || null,
				allow_shell: Boolean(watch.allow_shell)
			}
			const fp = path.join(historyDir, `${watch.run_id}.json`)
			fs.writeFileSync(fp, JSON.stringify(snap, null, 2), { encoding: 'utf8', mode: 0o600 })
		} catch {
			/* ignore */
		}
	}

	function emitUpdate(kind, detail = {}) {
		rev += 1
		persistState()
		syncDriftGuard()
		try {
			onChange?.({
				rev,
				kind,
				global_enabled: globalEnabled,
				...detail,
				watches: snapshotWatches(),
				kills: snapshotKills()
			})
		} catch {
			/* ignore */
		}
	}

	function syncDriftGuard() {
		if (closed) return
		const hasActive =
			Array.from(watches.values()).some((w) => w.status === 'running') ||
			Array.from(kills.values()).some((k) => k.status === 'pending')
		if (hasActive && !driftGuardTimer) {
			driftGuardTimer = setInterval(() => {
				if (closed) return
				const now = nowFn()
				// 1. Re-arm timers after host sleep/wake or 32-bit timeout cap
				if (globalEnabled) {
					for (const w of watches.values()) {
						if (w.status !== 'running') continue
						if ((w.deadline_at && now >= w.deadline_at) || (w.next_due_at && now >= w.next_due_at)) {
							clearWatchTimer(w.id)
							void tickWatch(w.id, { force: false, actor: 'drift_guard' })
						} else if (!watchTimers.has(w.id)) {
							scheduleWatchTimer(w)
						}
					}
				}
				for (const k of kills.values()) {
					if (k.status !== 'pending') continue
					if (now >= k.fire_at) {
						clearKillTimer(k.id)
						fireScheduledKill(k.id)
					} else if (!killTimers.has(k.id)) {
						scheduleKillTimer(k)
					}
				}
				// 2. Reconcile against live panes (catches panes closed externally in TUI/lattice daemon!)
				if (typeof getLiveSeatIds === 'function') {
					void Promise.resolve(getLiveSeatIds())
						.then((ids) => {
							if (Array.isArray(ids) && ids.length > 0) reconcileLiveSeats(ids)
						})
						.catch(() => {})
				}
			}, 30_000)
			driftGuardTimer.unref?.()
		} else if (!hasActive && driftGuardTimer) {
			clearInterval(driftGuardTimer)
			driftGuardTimer = null
		}
	}

	function clearWatchTimer(id) {
		const t = watchTimers.get(id)
		if (t) {
			clearTimeout(t)
			watchTimers.delete(id)
		}
	}

	function clearKillTimer(scheduleId) {
		const t = killTimers.get(scheduleId)
		if (t) {
			clearTimeout(t)
			killTimers.delete(scheduleId)
		}
	}

	function scheduleWatchTimer(watch) {
		clearWatchTimer(watch.id)
		if (closed || !globalEnabled || watch.status !== 'running') return
		const now = nowFn()
		let dueAt = watch.next_due_at || now
		if (watch.deadline_at && watch.deadline_at < dueAt) {
			dueAt = watch.deadline_at
		}
		const delay = Math.max(25, Math.min(dueAt - now, 2_147_000_000))
		const t = setTimeout(() => {
			watchTimers.delete(watch.id)
			void tickWatch(watch.id, { force: false, actor: 'scheduler' })
		}, delay)
		t.unref?.()
		watchTimers.set(watch.id, t)
	}

	function scheduleKillTimer(killRec) {
		clearKillTimer(killRec.id)
		if (closed || killRec.status !== 'pending') return
		const delay = Math.max(25, Math.min(killRec.fire_at - nowFn(), 2_147_000_000))
		const t = setTimeout(() => {
			killTimers.delete(killRec.id)
			fireScheduledKill(killRec.id)
		}, delay)
		t.unref?.()
		killTimers.set(killRec.id, t)
	}

	function expireWatchInternal(watch, reason, actor = 'scheduler', eventName = 'expired') {
		clearWatchTimer(watch.id)
		const now = nowFn()
		watch.status = eventName === 'stopped' ? 'stopped' : 'expired'
		watch.stopped_reason = reason
		watch.last_result = `${watch.status}:${reason}`
		watch.updated_at = now
		// Cleanly abort any pending scheduled kills bound to this watch instance
		for (const k of kills.values()) {
			if (k.status === 'pending' && k.watch_id === watch.id && k.watch_created_at === watch.created_at) {
				clearKillTimer(k.id)
				k.status = 'already_ended'
				k.result = watch.status
				k.fired_at = now
			}
		}
		appendEvent(watch.id, eventName, actor, { reason, tick_count: watch.tick_count })
		onNotify?.({
			seat_id: watch.target_seat_id,
			target: watch.target,
			kind: eventName === 'stopped' ? 'done' : 'info',
			headline:
				eventName === 'stopped'
					? `Watch "${watch.id}" completed`
					: `Watch "${watch.id}" expired`,
			title: watch.target_label || watch.target,
			message: `${reason} (${watch.tick_count} tick${watch.tick_count === 1 ? '' : 's'})`
		})
		emitUpdate(eventName === 'stopped' ? 'watch_stopped' : 'watch_expired', { id: watch.id, reason })
		return watch
	}

	function fireScheduledKill(scheduleId) {
		const k = kills.get(scheduleId)
		if (!k || k.status !== 'pending') return
		const now = nowFn()
		const w = watches.get(k.watch_id)
		if (!w) {
			k.status = 'aborted'
			k.result = 'watch_not_found'
			k.fired_at = now
			emitUpdate('kill_aborted', { schedule_id: k.id, watch_id: k.watch_id })
			return
		}
		// Instance safety binding: never kill a recreated watch!
		if (w.created_at !== k.watch_created_at) {
			k.status = 'aborted'
			k.result = 'watch_recreated'
			k.fired_at = now
			appendEvent(w.id, 'kill_aborted', 'scheduler', {
				schedule_id: k.id,
				reason: 'watch was recreated after kill was scheduled'
			})
			emitUpdate('kill_aborted', { schedule_id: k.id, watch_id: w.id })
			return
		}
		if (w.status === 'stopped' || w.status === 'expired') {
			k.status = 'already_ended'
			k.result = w.status
			k.fired_at = now
			emitUpdate('kill_noop', { schedule_id: k.id, watch_id: w.id })
			return
		}
		k.status = 'fired'
		k.fired_at = now
		k.result = 'stopped'
		const reason = k.reason || `scheduled kill (${k.id})`
		appendEvent(w.id, 'kill_fired', 'scheduler', { schedule_id: k.id, reason })
		expireWatchInternal(w, reason, `kill:${k.id}`, 'stopped')
	}

	async function tickWatch(id, { force = false, actor = 'scheduler' } = {}) {
		const w = watches.get(id)
		if (!w) throw new Error(`watch not found: ${id}`)
		if (tickingIds.has(id)) {
			return { outcome: 'busy', watch: snapshotWatch(w) }
		}
		tickingIds.add(id)
		try {
			const now = nowFn()
			if (w.status === 'stopped' || w.status === 'expired') {
				return { outcome: w.status, watch: snapshotWatch(w) }
			}
			if (!globalEnabled && !force) {
				return { outcome: 'global_disabled', watch: snapshotWatch(w) }
			}
			if (w.status === 'paused') {
				w.last_result = 'paused'
				w.updated_at = now
				return { outcome: 'paused', watch: snapshotWatch(w) }
			}
			if (w.deadline_at && now >= w.deadline_at) {
				expireWatchInternal(w, 'deadline reached', actor, 'expired')
				return { outcome: 'expired', watch: snapshotWatch(w) }
			}
			if (w.max_ticks && w.tick_count >= w.max_ticks) {
				expireWatchInternal(w, 'max ticks reached', actor, 'expired')
				return { outcome: 'expired', watch: snapshotWatch(w) }
			}

			// Native DAG auto-completion check!
			const dag = typeof getDagForSeat === 'function' ? getDagForSeat(w.target_seat_id) : null
			if (w.until_dag_done && dag && dag.total > 0 && dag.state === 'done') {
				appendEvent(w.id, 'dag_done', actor, { done: dag.done_count, total: dag.total })
				expireWatchInternal(w, `DAG 100% done (${dag.done_count}/${dag.total})`, actor, 'stopped')
				return { outcome: 'dag_done', watch: snapshotWatch(w) }
			}

			w.last_attempt_at = now
			w.next_due_at = now + w.interval_secs * 1000

			// Resolve target pane live (follows pane across workspace/tab moves by pinned seat_id!)
			let pane = null
			try {
				pane = typeof resolvePane === 'function' ? await resolvePane(w.target_seat_id) : null
			} catch (err) {
				// Transient daemon/RPC hiccup: never falsely expire a long-running watch — reschedule cleanly!
				w.last_result = `transient-error:${err?.message || 'rpc'}`
				w.updated_at = now
				appendEvent(w.id, 'transient_error', actor, { error: String(err?.message || err) })
				emitUpdate('watch_transient_error', { id: w.id })
				scheduleWatchTimer(w)
				return { outcome: 'transient_error', watch: snapshotWatch(w) }
			}
			if (!pane || (!w.allow_shell && !pane.is_agent)) {
				w.miss_streak += 1
				const paneGone = !pane
				w.last_result = paneGone ? 'missed:pane_gone' : 'missed:no_agent'
				w.updated_at = now
				const effectiveMaxMisses = paneGone ? Math.min(2, w.max_misses) : w.max_misses
				appendEvent(w.id, 'miss', actor, {
					target: w.target,
					seat_id: w.target_seat_id,
					miss_streak: w.miss_streak,
					max_misses: effectiveMaxMisses,
					reason: w.last_result
				})
				if (w.miss_streak >= effectiveMaxMisses) {
					expireWatchInternal(
						w,
						paneGone ? 'target pane no longer exists' : 'target pane hosts no agent (max misses)',
						actor,
						paneGone ? 'stopped' : 'expired'
					)
					return { outcome: paneGone ? 'pane_gone' : 'expired', watch: snapshotWatch(w) }
				}
				emitUpdate('watch_missed', { id: w.id })
				scheduleWatchTimer(w)
				return { outcome: 'missed', watch: snapshotWatch(w) }
			}

			// Refresh live metadata in case pane moved or renamed
			w.target = pane.target || w.target
			w.target_label = pane.display_name || pane.name || pane.live_program || w.target_label
			w.agent_kind = pane.harness || pane.live_program || w.agent_kind
			w.workspace_id = pane.workspace_id || w.workspace_id
			w.tab_id = pane.tab_id || w.tab_id
			w.miss_streak = 0

			// Optional screen regex auto-stop check
			if (w.stop_on_regex && typeof readScreen === 'function') {
				try {
					const lines = await readScreen(w.target_seat_id, 60)
					const text = Array.isArray(lines) ? lines.join('\n') : String(lines || '')
					const re = new RegExp(w.stop_on_regex, 'm')
					const match = re.exec(text)
					if (match) {
						const matchedSnippet = String(match[0] || '').slice(0, 80)
						appendEvent(w.id, 'pattern_matched', actor, { regex: w.stop_on_regex, match: matchedSnippet })
						expireWatchInternal(w, `screen matched /${w.stop_on_regex}/ ("${matchedSnippet}")`, actor, 'stopped')
						return { outcome: 'pattern_matched', watch: snapshotWatch(w) }
					}
				} catch {
					/* ignore bad regex or transient read error */
				}
			}

			const agentState = String(pane.state || 'idle').toLowerCase()
			if (agentState === 'blocked') {
				const firstBlocked = !w.blocked_episode
				w.blocked_episode = true
				w.skip_count += 1
				w.last_result = 'skipped-blocked'
				w.updated_at = now
				appendEvent(w.id, 'skip', actor, { agent_status: agentState, blocked_episode_first: firstBlocked })
				if (firstBlocked) {
					onNotify?.({
						seat_id: w.target_seat_id,
						target: w.target,
						kind: 'blocked',
						headline: `Watch "${w.id}" blocked`,
						title: w.target_label || w.target,
						message: `Agent in ${w.target} is waiting for approval; watch skipped prompting.`
					})
				}
				emitUpdate('watch_skipped', { id: w.id, agent_status: agentState })
				scheduleWatchTimer(w)
				return { outcome: 'skipped_blocked', watch: snapshotWatch(w) }
			}

			const readyToPrompt =
				agentState === 'idle' || agentState === 'done' || (force && agentState !== 'blocked')
			if (!readyToPrompt) {
				w.skip_count += 1
				w.last_result = `skipped-${agentState || 'working'}`
				w.updated_at = now
				appendEvent(w.id, 'skip', actor, { agent_status: agentState })
				emitUpdate('watch_skipped', { id: w.id, agent_status: agentState })
				scheduleWatchTimer(w)
				return { outcome: `skipped_${agentState || 'working'}`, watch: snapshotWatch(w) }
			}

			// Fire the prompt!
			w.blocked_episode = false
			const promptText = buildWatchPrompt(w, { dag, isShell: !pane.is_agent })
			try {
				if (typeof deliverPrompt === 'function') {
					await deliverPrompt(w.target_seat_id, promptText, { pane, watch: w })
				}
				w.tick_count += 1
				w.last_prompt_at = now
				w.last_result = force ? 'prompted-force' : 'prompted'
				w.updated_at = now
				appendEvent(w.id, 'prompt', actor, {
					tick: w.tick_count,
					target: w.target,
					agent_status: agentState,
					...(force ? { forced: true } : {}),
					...(w.steps?.length > 0 ? { step: (w.step_index || 0) + 1, steps_total: w.steps.length } : {})
				})

				// Advance multi-step sequence if configured
				if (Array.isArray(w.steps) && w.steps.length > 0) {
					const nextIdx = (w.step_index || 0) + 1
					if (nextIdx >= w.steps.length) {
						if (w.step_loop === 'cycle') {
							w.step_index = 0
						} else if (w.step_loop === 'hold') {
							w.step_index = w.steps.length - 1
						} else {
							// Default 'once': all staged steps sent -> stop watch cleanly!
							expireWatchInternal(w, `completed all ${w.steps.length} staged step(s)`, actor, 'stopped')
							return { outcome: 'prompted', completed_steps: true, watch: snapshotWatch(w) }
						}
					} else {
						w.step_index = nextIdx
					}
				}

				if (w.max_ticks && w.tick_count >= w.max_ticks) {
					expireWatchInternal(w, 'max ticks reached', actor, 'expired')
					return { outcome: 'prompted', expired: true, watch: snapshotWatch(w) }
				}

				emitUpdate('watch_prompted', { id: w.id, tick: w.tick_count })
				scheduleWatchTimer(w)
				return { outcome: 'prompted', watch: snapshotWatch(w) }
			} catch (err) {
				w.last_result = `prompt-failed:${err?.message || 'error'}`
				w.updated_at = now
				appendEvent(w.id, 'prompt_failed', actor, { error: String(err?.message || err) })
				emitUpdate('watch_error', { id: w.id, error: String(err?.message || err) })
				scheduleWatchTimer(w)
				return { outcome: 'error', error: String(err?.message || err), watch: snapshotWatch(w) }
			}
		} finally {
			tickingIds.delete(id)
		}
	}

	function snapshotWatch(w) {
		const now = nowFn()
		return {
			...w,
			steps: [...(w.steps || [])],
			due_in_secs:
				w.status === 'running' && w.next_due_at ? Math.max(0, Math.round((w.next_due_at - now) / 1000)) : null,
			ttl_remaining_secs:
				w.status === 'running' && w.deadline_at ? Math.max(0, Math.round((w.deadline_at - now) / 1000)) : null
		}
	}

	function snapshotWatches() {
		return Array.from(watches.values())
			.sort((a, b) => (b.updated_at || 0) - (a.updated_at || 0))
			.map(snapshotWatch)
	}

	function snapshotKills() {
		const now = nowFn()
		return Array.from(kills.values())
			.sort((a, b) => (a.fire_at || 0) - (b.fire_at || 0))
			.map((k) => ({
				...k,
				fires_in_secs: k.status === 'pending' ? Math.max(0, Math.round((k.fire_at - now) / 1000)) : null
			}))
	}

	function allocateWatchId(requestedId, goal, message, force) {
		if (requestedId) {
			const clean = String(requestedId).trim().toLowerCase()
			if (!validWatchId(clean)) {
				throw new Error(`invalid watch id "${requestedId}" (expected [a-z0-9][a-z0-9_-]{0,31})`)
			}
			const existing = watches.get(clean)
			if (existing && (existing.status === 'running' || existing.status === 'paused') && !force) {
				throw new Error(`watch "${clean}" is already ${existing.status} (pass --force to replace)`)
			}
			return clean
		}
		const base = slugifyWatchId(goal || message, 'watch')
		if (!watches.has(base)) return base
		const existing = watches.get(base)
		if (existing && (existing.status === 'stopped' || existing.status === 'expired')) {
			return base
		}
		for (let i = 2; i < 1000; i++) {
			const candidate = `${base.slice(0, 28)}-${i}`
			if (!watches.has(candidate)) return candidate
		}
		return `w-${Date.now().toString(36)}`
	}

	function startWatch({
		id = '',
		pane,
		message = '',
		steps = [],
		step_loop = 'once',
		goal = null,
		interval = DEFAULT_INTERVAL_SECS,
		mode = 'interval',
		ttl = null,
		max_ticks = null,
		max_misses = DEFAULT_MAX_MISSES,
		no_initial_tick = false,
		until_dag_done = false,
		stop_on_regex = null,
		allow_shell = false,
		force = false,
		source = 'start',
		actor = 'cli'
	} = {}) {
		if (!pane || !pane.seat_id) {
			const err = new Error('target pane not found')
			err.code = 'TARGET_INVALID'
			throw err
		}
		if (!allow_shell && !pane.is_agent) {
			const err = new Error(
				`pane ${pane.target} (${pane.display_name || 'shell'}) hosts no coding agent — launch an agent first or pass --allow-shell`
			)
			err.code = 'TARGET_NO_AGENT'
			throw err
		}
		const cleanSteps = Array.isArray(steps)
			? steps.map((s) => String(s || '').trim()).filter(Boolean)
			: []
		const cleanMsg = String(message || '').trim() || cleanSteps[0] || ''
		if (!cleanMsg) {
			throw new Error('--message (or at least one --step) is required')
		}
		const intervalSecs = parseDurationSecs(interval)
		const floor = minIntervalSecs()
		if (intervalSecs < floor) {
			throw new Error(`--interval must be at least ${floor}s (got ${intervalSecs}s)`)
		}
		const ttlSecs = ttl !== null && ttl !== undefined && String(ttl).trim() !== '' ? parseDurationSecs(ttl) : null
		const maxTicksVal = max_ticks !== null && max_ticks !== undefined ? Math.max(1, Number(max_ticks) || 0) : null
		const maxMissesVal = Math.max(1, Number(max_misses) || DEFAULT_MAX_MISSES)
		if (stop_on_regex) {
			const pat = String(stop_on_regex)
			if (pat.length > 256) {
				throw new Error('stop_on_regex exceeds 256-character limit')
			}
			// Reject nested quantifiers, alternations inside quantified groups, lookarounds, and backreferences (ReDoS)
			if (
				/\\[1-9]/.test(pat) ||
				/\(\?[=!<]/.test(pat) ||
				/\([^)]*[+*?{|][^)]*\)[+*?{]/.test(pat) ||
				/\([^)]*\([^)]*\)[+*?{]/.test(pat)
			) {
				throw new Error('stop_on_regex rejected: unsafe backtracking / lookaround / backreference construct')
			}
			new RegExp(pat, 'm')
		}
		const cleanMode = String(mode || 'interval').toLowerCase() === 'on-idle' ? 'on-idle' : 'interval'
		const cleanStepLoop = ['once', 'hold', 'cycle'].includes(String(step_loop || '').toLowerCase())
			? String(step_loop).toLowerCase()
			: 'once'

		const watchId = allocateWatchId(id, goal, cleanMsg, force)
		if (watches.has(watchId)) {
			clearWatchTimer(watchId)
		}

		const now = nowFn()
		const runId = `${watchId}-${Math.floor(now / 1000)}`
		const cleanGoal = goal !== null && goal !== undefined && String(goal).trim() !== '' ? String(goal).trim() : null
		const watch = {
			schema: WATCH_SCHEMA_VERSION,
			id: watchId,
			run_id: runId,
			target_seat_id: pane.seat_id,
			target: pane.target || pane.seat_id,
			target_label: pane.display_name || pane.name || pane.live_program || pane.program || pane.seat_id,
			agent_kind: pane.harness || pane.live_program || pane.program || '',
			workspace_id: pane.workspace_id || '',
			tab_id: pane.tab_id || '',
			goal: cleanGoal,
			message: cleanMsg,
			steps: cleanSteps,
			step_index: 0,
			step_loop: cleanStepLoop,
			interval_secs: intervalSecs,
			mode: cleanMode,
			ttl_secs: ttlSecs,
			deadline_at: ttlSecs ? now + ttlSecs * 1000 : null,
			max_ticks: maxTicksVal,
			max_misses: maxMissesVal,
			no_initial_tick: Boolean(no_initial_tick),
			until_dag_done: Boolean(until_dag_done),
			stop_on_regex: stop_on_regex ? String(stop_on_regex) : null,
			allow_shell: Boolean(allow_shell),
			status: 'running',
			paused_reason: '',
			stopped_reason: '',
			tick_count: 0,
			skip_count: 0,
			miss_streak: 0,
			blocked_episode: false,
			last_attempt_at: null,
			last_prompt_at: null,
			last_result: 'created',
			next_due_at: no_initial_tick ? now + intervalSecs * 1000 : now,
			created_at: now,
			updated_at: now,
			actor
		}

		watches.set(watchId, watch)
		saveHistorySnapshot(watch, { source, actor })
		appendEvent(watchId, 'created', actor, {
			target: watch.target,
			seat_id: watch.target_seat_id,
			interval_secs: intervalSecs,
			mode: cleanMode,
			...(cleanGoal ? { goal: cleanGoal } : {}),
			...(cleanSteps.length > 0 ? { steps: cleanSteps.length } : {}),
			...(until_dag_done ? { until_dag_done: true } : {})
		})
		emitUpdate('watch_created', { id: watchId })
		scheduleWatchTimer(watch)
		return snapshotWatch(watch)
	}

	function setWatch(id, updates = {}, actor = 'cli') {
		const w = watches.get(id)
		if (!w) throw new Error(`watch not found: ${id}`)
		const changed = {}
		const now = nowFn()

		if (updates.message !== undefined && updates.message !== null) {
			const m = String(updates.message).trim()
			if (!m) throw new Error('message cannot be empty (only replaced)')
			w.message = m
			changed.message = m
		}
		if (Array.isArray(updates.steps)) {
			w.steps = updates.steps.map((s) => String(s || '').trim()).filter(Boolean)
			w.step_index = 0
			changed.steps = w.steps.length
		}
		if (updates.clear_goal) {
			w.goal = null
			changed.goal = null
		} else if (updates.goal !== undefined && updates.goal !== null) {
			const g = String(updates.goal).trim()
			w.goal = g || null
			changed.goal = w.goal
		}
		if (updates.interval !== undefined && updates.interval !== null) {
			const secs = parseDurationSecs(updates.interval)
			const floor = minIntervalSecs()
			if (secs < floor) throw new Error(`--interval must be at least ${floor}s`)
			w.interval_secs = secs
			// Reschedule sooner if new interval makes it due sooner!
			const base = w.last_attempt_at || w.created_at || now
			const candidate = base + secs * 1000
			w.next_due_at = Math.min(w.next_due_at || candidate, candidate)
			changed.interval_secs = secs
		}
		if (updates.clear_ttl) {
			w.ttl_secs = null
			w.deadline_at = null
			changed.ttl_secs = null
		} else if (updates.ttl !== undefined && updates.ttl !== null) {
			const secs = parseDurationSecs(updates.ttl)
			w.ttl_secs = secs
			w.deadline_at = now + secs * 1000
			changed.ttl_secs = secs
		}
		if (updates.clear_max_ticks) {
			w.max_ticks = null
			changed.max_ticks = null
		} else if (updates.max_ticks !== undefined && updates.max_ticks !== null) {
			w.max_ticks = Math.max(1, Number(updates.max_ticks) || 1)
			changed.max_ticks = w.max_ticks
		}
		if (updates.mode !== undefined && updates.mode !== null) {
			w.mode = String(updates.mode).toLowerCase() === 'on-idle' ? 'on-idle' : 'interval'
			changed.mode = w.mode
		}
		if (updates.until_dag_done !== undefined) {
			w.until_dag_done = Boolean(updates.until_dag_done)
			changed.until_dag_done = w.until_dag_done
		}
		if (updates.pane && updates.pane.seat_id) {
			w.target_seat_id = updates.pane.seat_id
			w.target = updates.pane.target || updates.pane.seat_id
			w.target_label = updates.pane.display_name || updates.pane.name || updates.pane.live_program || w.target
			w.miss_streak = 0
			changed.target = w.target
		}

		w.updated_at = now
		appendEvent(w.id, 'set', actor, { changed })
		emitUpdate('watch_updated', { id: w.id, changed })
		if (w.status === 'running') scheduleWatchTimer(w)
		return snapshotWatch(w)
	}

	function pauseWatch(id, reason = '', actor = 'cli') {
		const w = watches.get(id)
		if (!w) throw new Error(`watch not found: ${id}`)
		if (w.status === 'stopped' || w.status === 'expired') {
			throw new Error(`cannot pause ${w.status} watch "${id}"`)
		}
		clearWatchTimer(id)
		w.status = 'paused'
		w.paused_reason = String(reason || '').trim()
		w.last_result = 'paused'
		w.updated_at = nowFn()
		appendEvent(w.id, 'pause', actor, { reason: w.paused_reason })
		emitUpdate('watch_paused', { id: w.id })
		return snapshotWatch(w)
	}

	function resumeWatch(id, actor = 'cli') {
		const w = watches.get(id)
		if (!w) throw new Error(`watch not found: ${id}`)
		if (w.status === 'stopped' || w.status === 'expired') {
			throw new Error(`cannot resume ${w.status} watch "${id}" — use \`lattice watch restart ${id}\``)
		}
		const now = nowFn()
		w.status = 'running'
		w.paused_reason = ''
		// Preserve remaining countdown when toggling a `--no-initial-tick` watch before its first tick;
		// otherwise fire immediately on resume (matching Shepard).
		if (!(w.no_initial_tick && w.tick_count === 0 && w.next_due_at && w.next_due_at > now)) {
			w.next_due_at = now
		}
		w.updated_at = now
		appendEvent(w.id, 'resume', actor, {})
		emitUpdate('watch_resumed', { id: w.id })
		scheduleWatchTimer(w)
		return snapshotWatch(w)
	}

	function stopWatch(id, reason = '', actor = 'cli') {
		const w = watches.get(id)
		if (!w) throw new Error(`watch not found: ${id}`)
		if (w.status === 'stopped') return snapshotWatch(w)
		expireWatchInternal(w, String(reason || '').trim() || 'stopped', actor, 'stopped')
		return snapshotWatch(w)
	}

	function enableWatch(id, { pane = null, actor = 'cli' } = {}) {
		const w = watches.get(id)
		if (!w) throw new Error(`watch not found: ${id}`)
		if (w.status === 'running') return snapshotWatch(w)
		if (w.status === 'paused') return resumeWatch(id, actor)
		// Re-arm a stopped/expired watch with fresh deadline & counters while keeping its ID/config!
		const now = nowFn()
		if (pane?.seat_id) {
			w.target_seat_id = pane.seat_id
			w.target = pane.target || pane.seat_id
			w.target_label = pane.display_name || pane.name || pane.live_program || w.target_label
		}
		w.status = 'running'
		w.paused_reason = ''
		w.stopped_reason = ''
		w.miss_streak = 0
		w.blocked_episode = false
		w.step_index = 0
		w.created_at = now
		w.updated_at = now
		w.run_id = `${w.id}-${Math.floor(now / 1000)}`
		w.deadline_at = w.ttl_secs ? now + w.ttl_secs * 1000 : null
		w.next_due_at = w.no_initial_tick ? now + w.interval_secs * 1000 : now
		w.last_result = 'enabled'
		saveHistorySnapshot(w, { source: 're-enabled', actor })
		appendEvent(w.id, 'enabled', actor, { target: w.target })
		emitUpdate('watch_enabled', { id: w.id })
		scheduleWatchTimer(w)
		return snapshotWatch(w)
	}

	function toggleWatch(id, { pane = null, actor = 'cli' } = {}) {
		const w = watches.get(id)
		if (!w) throw new Error(`watch not found: ${id}`)
		if (w.status === 'running') return pauseWatch(id, 'toggled off', actor)
		return enableWatch(id, { pane, actor })
	}

	function setGlobalEnabled(enabled, actor = 'cli') {
		const next = Boolean(enabled)
		if (globalEnabled === next) {
			return { global_enabled: globalEnabled, changed: false, active_count: Array.from(watches.values()).filter((w) => w.status === 'running').length }
		}
		globalEnabled = next
		let affected = 0
		for (const w of watches.values()) {
			if (w.status !== 'running') continue
			affected += 1
			if (!globalEnabled) {
				clearWatchTimer(w.id)
				appendEvent(w.id, 'global_paused', actor, {})
			} else {
				appendEvent(w.id, 'global_resumed', actor, {})
				scheduleWatchTimer(w)
			}
		}
		emitUpdate(globalEnabled ? 'watches_global_on' : 'watches_global_off', { affected })
		return { global_enabled: globalEnabled, changed: true, active_count: affected }
	}

	function pauseAll(reason = 'paused all', actor = 'cli') {
		let count = 0
		for (const w of watches.values()) {
			if (w.status === 'running') {
				pauseWatch(w.id, reason, actor)
				count += 1
			}
		}
		return { ok: true, paused: count }
	}

	function resumeAll(actor = 'cli') {
		let count = 0
		for (const w of watches.values()) {
			if (w.status === 'paused') {
				resumeWatch(w.id, actor)
				count += 1
			}
		}
		return { ok: true, resumed: count }
	}

	function stopAll(reason = 'stopped all', actor = 'cli') {
		let count = 0
		for (const w of watches.values()) {
			if (w.status === 'running' || w.status === 'paused') {
				stopWatch(w.id, reason, actor)
				count += 1
			}
		}
		return { ok: true, stopped: count }
	}

	/**
	 * Immediately stop all running/paused watches targeting any explicitly closed pane(s).
	 * Zero delay — prevents orphaned loops from firing against closed panels!
	 */
	function noteSeatsClosed(seatIds, reason = 'target pane closed') {
		if (!Array.isArray(seatIds) || seatIds.length === 0) return 0
		const closedSet = new Set(seatIds.map((s) => String(s || '').trim()).filter(Boolean))
		if (closedSet.size === 0) return 0
		let stopped = 0
		for (const w of watches.values()) {
			if ((w.status === 'running' || w.status === 'paused') && closedSet.has(w.target_seat_id)) {
				expireWatchInternal(w, reason, 'pane_close_hook', 'stopped')
				stopped += 1
			}
		}
		for (const sid of closedSet) absentSeatStrikes.delete(sid)
		return stopped
	}

	/**
	 * Safe 2-strike reconciliation against live `lattice daemon` session seats:
	 * catches panes closed externally (e.g. directly in TUI or shell exit) while ignoring
	 * transient empty snapshots during daemon/tunnel reconnects.
	 */
	function reconcileLiveSeats(liveSeatIds) {
		if (!Array.isArray(liveSeatIds) || liveSeatIds.length === 0) return 0
		const live = new Set(liveSeatIds)
		let stopped = 0
		for (const w of watches.values()) {
			if (w.status !== 'running' && w.status !== 'paused') continue
			const sid = w.target_seat_id
			if (live.has(sid)) {
				absentSeatStrikes.delete(sid)
				continue
			}
			const strikes = (absentSeatStrikes.get(sid) || 0) + 1
			absentSeatStrikes.set(sid, strikes)
			if (strikes >= 2) {
				absentSeatStrikes.delete(sid)
				expireWatchInternal(w, 'target pane no longer exists', 'pane_reconcile', 'stopped')
				stopped += 1
			}
		}
		return stopped
	}

	function removeWatch(id) {
		const w = watches.get(id)
		if (!w) return false
		clearWatchTimer(id)
		for (const k of kills.values()) {
			if (k.status === 'pending' && k.watch_id === id) {
				clearKillTimer(k.id)
				k.status = 'cancelled'
				k.cancelled_at = nowFn()
			}
		}
		watches.delete(id)
		emitUpdate('watch_removed', { id })
		return true
	}

	function removeAllWatches() {
		const count = watches.size
		if (count === 0) return 0
		for (const id of Array.from(watches.keys())) {
			clearWatchTimer(id)
		}
		for (const k of kills.values()) {
			if (k.status === 'pending') {
				clearKillTimer(k.id)
				k.status = 'cancelled'
				k.cancelled_at = nowFn()
			}
		}
		watches.clear()
		emitUpdate('watches_cleared', { count })
		return count
	}

	function scheduleKill({ watchId, inDuration = null, atTimestamp = null, scheduleId = '', reason = '', dryRun = false, actor = 'cli' } = {}) {
		const w = watches.get(watchId)
		if (!w) {
			throw new Error(`watch not found: "${watchId}" (scheduled kills only accept existing watch IDs)`)
		}
		if (w.status === 'stopped' || w.status === 'expired') {
			throw new Error(`watch "${watchId}" is already ${w.status}`)
		}
		const pendingCount = Array.from(kills.values()).filter((k) => k.status === 'pending').length
		if (pendingCount >= MAX_PENDING_KILLS) {
			throw new Error(`max pending scheduled kills (${MAX_PENDING_KILLS}) reached`)
		}
		const now = nowFn()
		let fireAt
		if (inDuration && atTimestamp) {
			throw new Error('specify either --in or --at, not both')
		} else if (inDuration) {
			fireAt = now + parseDurationSecs(inDuration) * 1000
		} else if (atTimestamp) {
			fireAt = parseTimestampMs(atTimestamp)
		} else {
			throw new Error('specify --in <duration> or --at <timestamp>')
		}
		const leadMs = fireAt - now
		if (leadMs < MIN_KILL_LEAD_MS) {
			throw new Error('scheduled kill must be at least 5s in the future')
		}
		if (leadMs > MAX_KILL_LEAD_MS) {
			throw new Error('scheduled kill cannot be more than 30 days in the future')
		}
		const sid = scheduleId
			? String(scheduleId).trim().toLowerCase()
			: `kill-${Math.floor(now / 1000)}-${Math.random().toString(36).slice(2, 6)}`
		if (!validWatchId(sid)) {
			throw new Error(`invalid schedule id "${sid}"`)
		}
		if (kills.has(sid) && kills.get(sid).status === 'pending') {
			throw new Error(`schedule id "${sid}" already exists`)
		}
		const rec = {
			id: sid,
			watch_id: w.id,
			watch_created_at: w.created_at,
			fire_at: fireAt,
			fire_at_iso: new Date(fireAt).toISOString(),
			reason: String(reason || '').trim(),
			status: 'pending',
			created_at: now,
			actor
		}
		if (dryRun) {
			return { dry_run: true, ...rec, fires_in_secs: Math.round(leadMs / 1000) }
		}
		kills.set(sid, rec)
		appendEvent(w.id, 'kill_scheduled', actor, { schedule_id: sid, fire_at: rec.fire_at_iso, reason: rec.reason })
		emitUpdate('kill_scheduled', { schedule_id: sid, watch_id: w.id })
		scheduleKillTimer(rec)
		return { ...rec, fires_in_secs: Math.round(leadMs / 1000) }
	}

	function cancelKill(scheduleId, actor = 'cli') {
		const k = kills.get(scheduleId)
		if (!k) throw new Error(`scheduled kill not found: ${scheduleId}`)
		if (k.status !== 'pending') return k
		clearKillTimer(scheduleId)
		k.status = 'cancelled'
		k.cancelled_at = nowFn()
		appendEvent(k.watch_id, 'kill_cancelled', actor, { schedule_id: scheduleId })
		emitUpdate('kill_cancelled', { schedule_id: scheduleId, watch_id: k.watch_id })
		return k
	}

	function readLogs(watchId, { lines = 50 } = {}) {
		if (!validWatchId(watchId)) {
			throw new Error(`invalid watch id: ${watchId}`)
		}
		const safeFp = eventsDir ? path.resolve(eventsDir, `${watchId}.jsonl`) : null
		if (safeFp && !safeFp.startsWith(`${path.resolve(eventsDir)}${path.sep}`)) {
			throw new Error(`invalid watch id: ${watchId}`)
		}
		if (!watches.has(watchId) && (!safeFp || !fs.existsSync(safeFp))) {
			throw new Error(`watch not found: ${watchId}`)
		}
		if (!safeFp || !fs.existsSync(safeFp)) return []
		const rawLines = fs.readFileSync(safeFp, 'utf8').trim().split('\n').filter(Boolean)
		const sliced = lines > 0 ? rawLines.slice(-lines) : rawLines
		return sliced.map((l) => {
			try {
				return JSON.parse(l)
			} catch {
				return { raw: l }
			}
		})
	}

	function listHistory({ id = '', limit = 50 } = {}) {
		if (!historyDir || !fs.existsSync(historyDir)) return []
		const runs = []
		for (const f of fs.readdirSync(historyDir)) {
			if (!f.endsWith('.json')) continue
			try {
				const parsed = JSON.parse(fs.readFileSync(path.join(historyDir, f), 'utf8'))
				if (id && parsed.watch_id !== id && parsed.run_id !== id) continue
				runs.push(parsed)
			} catch {
				/* skip corrupt */
			}
		}
		runs.sort((a, b) => (b.created_at || 0) - (a.created_at || 0))
		return limit > 0 ? runs.slice(0, limit) : runs
	}

	function findHistoryRun(ref) {
		const q = String(ref || '').trim()
		if (!q) throw new Error('run-id or watch-id is required')
		const runs = listHistory({ limit: 0 })
		const exact = runs.find((r) => r.run_id === q)
		if (exact) return exact
		const byWatch = runs.find((r) => r.watch_id === q)
		if (byWatch) return byWatch
		throw new Error(`no history run found for "${q}"`)
	}

	/**
	 * Reactive hook: called whenever a pane's agent status changes (e.g. working -> idle/done).
	 * Immediately wakes `mode === 'on-idle'` watches once cooldown has elapsed!
	 */
	function noteAgentStatusChange(seatId, nextState) {
		if (closed || !globalEnabled || !seatId) return
		const st = String(nextState || '').toLowerCase()
		if (st !== 'idle' && st !== 'done') return
		const now = nowFn()
		for (const w of watches.values()) {
			if (w.status !== 'running' || w.target_seat_id !== seatId) continue
			if (w.mode !== 'on-idle') continue
			// 3s minimum post-prompt grace window prevents double-sending before agent spinner appears
			const minGapMs = Math.max(3000, minIntervalSecs() * 1000, w.interval_secs * 1000)
			if (w.last_prompt_at && now - w.last_prompt_at < minGapMs) continue
			clearWatchTimer(w.id)
			const t = setTimeout(() => {
				watchTimers.delete(w.id)
				void tickWatch(w.id, { force: false, actor: 'on_idle' })
			}, 350)
			t.unref?.()
			watchTimers.set(w.id, t)
		}
	}

	/**
	 * Reactive hook: called whenever a pane's DAG updates.
	 * Immediately completes any `--until-dag-done` watch when the pane's DAG hits 100% done!
	 */
	function noteDagUpdate(seatId, dagSummary) {
		if (closed || !seatId || !dagSummary) return
		if (dagSummary.state !== 'done' || !(dagSummary.total > 0)) return
		for (const w of watches.values()) {
			if (w.status !== 'running' || w.target_seat_id !== seatId || !w.until_dag_done) continue
			appendEvent(w.id, 'dag_done', 'dag_hook', {
				done: dagSummary.done_count ?? dagSummary.total,
				total: dagSummary.total
			})
			expireWatchInternal(
				w,
				`DAG 100% done (${dagSummary.done_count ?? dagSummary.total}/${dagSummary.total})`,
				'dag_hook',
				'stopped'
			)
		}
	}

	// Hydrate persisted watches & scheduled kills on boot
	if (stateFile && fs.existsSync(stateFile)) {
		try {
			const raw = JSON.parse(fs.readFileSync(stateFile, 'utf8'))
			if (typeof raw?.global_enabled === 'boolean') {
				globalEnabled = raw.global_enabled
			}
			if (Array.isArray(raw?.watches)) {
				let bootStaggerIdx = 0
				const bootNow = nowFn()
				for (const w of raw.watches) {
					if (!w?.id) continue
					watches.set(w.id, w)
					if (w.status === 'running') {
						// Stagger overdue post-restart ticks slightly so lattice daemon RPC & agentStatus are warm
						if (w.next_due_at && w.next_due_at < bootNow + 1500) {
							w.next_due_at = bootNow + 2000 + bootStaggerIdx * 150
							bootStaggerIdx += 1
						}
						scheduleWatchTimer(w)
					}
				}
			}
			if (Array.isArray(raw?.kills)) {
				for (const k of raw.kills) {
					if (!k?.id) continue
					kills.set(k.id, k)
					if (k.status === 'pending') scheduleKillTimer(k)
				}
			}
			syncDriftGuard()
		} catch {
			/* ignore corrupt state */
		}
	}

	function close() {
		closed = true
		if (persistDirty || persistTimer) {
			persistStateSync()
		}
		if (driftGuardTimer) {
			clearInterval(driftGuardTimer)
			driftGuardTimer = null
		}
		for (const t of watchTimers.values()) clearTimeout(t)
		watchTimers.clear()
		for (const t of killTimers.values()) clearTimeout(t)
		killTimers.clear()
	}

	return {
		startWatch,
		setWatch,
		pauseWatch,
		resumeWatch,
		stopWatch,
		enableWatch,
		toggleWatch,
		setGlobalEnabled,
		isGlobalEnabled: () => globalEnabled,
		pauseAll,
		resumeAll,
		stopAll,
		noteSeatsClosed,
		reconcileLiveSeats,
		removeWatch,
		removeAllWatches,
		tickWatch,
		scheduleKill,
		cancelKill,
		readLogs,
		listHistory,
		findHistoryRun,
		noteAgentStatusChange,
		noteDagUpdate,
		getWatch: (id) => (watches.has(id) ? snapshotWatch(watches.get(id)) : null),
		snapshotWatches,
		snapshotKills,
		getRev: () => rev,
		close
	}
}
