import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
	buildWatchPrompt,
	createWatchStore,
	formatDurationShort,
	parseDurationSecs,
	parseTimestampMs
} from '../watch-store.mjs'

test('parseDurationSecs, formatDurationShort, and parseTimestampMs validate inputs cleanly', () => {
	assert.equal(parseDurationSecs('30s'), 30)
	assert.equal(parseDurationSecs('5m'), 300)
	assert.equal(parseDurationSecs('1h30m'), 5400)
	assert.equal(parseDurationSecs('2d'), 172800)
	assert.equal(parseDurationSecs('120'), 120)
	assert.equal(formatDurationShort(90), '1m30s')
	assert.equal(formatDurationShort(3600), '1h')
	assert.throws(() => parseDurationSecs('0s'))
	assert.throws(() => parseDurationSecs('bogus'))

	const utcMs = parseTimestampMs('2026-12-20T00:00:00')
	assert.equal(utcMs, Date.parse('2026-12-20T00:00:00Z'))
	assert.throws(() => parseTimestampMs('not-a-date'))
})

test('watch store enforces idle gating, blocked deduplication, self-service set/pause/resume/stop, and audit logs', async () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-watch-test-'))
	const prevFloor = process.env.LATTICE_WATCH_MIN_INTERVAL_SECS
	process.env.LATTICE_WATCH_MIN_INTERVAL_SECS = '1'
	try {
		let paneState = 'working'
		const delivered = []
		const notifications = []
		let clock = 1_797_600_000_000

		const paneObj = {
			seat_id: 'pane-9',
			target: 'w1:t2:p9',
			display_name: 'Worker-9',
			harness: 'opencode',
			is_agent: true,
			workspace_id: 'w1',
			tab_id: 't2',
			get state() {
				return paneState
			}
		}

		const store = createWatchStore({
			stateDir: tmp,
			nowFn: () => clock,
			resolvePane: async (sid) => (sid === 'pane-9' ? paneObj : null),
			deliverPrompt: async (sid, text) => delivered.push({ sid, text }),
			getDagForSeat: () => ({
				title: 'Build App',
				state: 'running',
				done_count: 2,
				total: 5,
				pct: 40,
				ready: ['build'],
				nodes: [{ id: 'build' }]
			}),
			onNotify: (n) => notifications.push(n)
		})

		// Refuses shell-only pane without --allow-shell
		assert.throws(
			() =>
				store.startWatch({
					pane: { seat_id: 'pane-sh', target: 'w1:t1:p1', display_name: 'shell', is_agent: false },
					message: 'ping',
					interval: '10s'
				}),
			/hosts no coding agent/
		)

		const w = store.startWatch({
			id: 'fix-loop',
			pane: paneObj,
			goal: 'Ship zero lint errors',
			message: 'Run linter and fix next error',
			interval: '10s',
			no_initial_tick: true,
			ttl: '1h',
			max_ticks: 5
		})
		assert.equal(w.id, 'fix-loop')
		assert.equal(w.status, 'running')

		// Working agent -> skipped cleanly
		const r1 = await store.tickWatch('fix-loop')
		assert.equal(r1.outcome, 'skipped_working')
		assert.equal(delivered.length, 0)

		// Blocked agent -> skipped, emits 1 notification per blocked episode (even with --force!)
		paneState = 'blocked'
		const r2 = await store.tickWatch('fix-loop', { force: true })
		const r3 = await store.tickWatch('fix-loop')
		assert.equal(r2.outcome, 'skipped_blocked')
		assert.equal(r3.outcome, 'skipped_blocked')
		assert.equal(notifications.filter((n) => n.kind === 'blocked').length, 1)
		assert.equal(delivered.length, 0)

		// Idle agent -> prompts with Goal + live DAG progress + Message + self-service footer!
		paneState = 'idle'
		const r4 = await store.tickWatch('fix-loop')
		assert.equal(r4.outcome, 'prompted')
		assert.equal(delivered.length, 1)
		assert.match(delivered[0].text, /\[lattice-watch fix-loop\] tick 1\/5/)
		assert.match(delivered[0].text, /Goal: Ship zero lint errors/)
		assert.match(delivered[0].text, /DAG: "Build App" \[2\/5 40% running\] ready:build/)
		assert.match(delivered[0].text, /lattice watch stop fix-loop/)

		// Live set + pause + resume + stop
		const updated = store.setWatch('fix-loop', { message: 'Run final tests', clear_goal: true, interval: '5s' }, 'pane-9')
		assert.equal(updated.goal, null)
		assert.equal(updated.message, 'Run final tests')
		assert.equal(updated.interval_secs, 5)

		store.pauseWatch('fix-loop', 'waiting deploy')
		const pausedTick = await store.tickWatch('fix-loop', { force: true })
		assert.equal(pausedTick.outcome, 'paused')

		store.resumeWatch('fix-loop')
		const stopped = store.stopWatch('fix-loop', 'all green: 42/42 pass', 'pane-9')
		assert.equal(stopped.status, 'stopped')
		assert.equal(stopped.stopped_reason, 'all green: 42/42 pass')

		const logs = store.readLogs('fix-loop')
		assert.ok(logs.some((e) => e.event === 'created'))
		assert.ok(logs.some((e) => e.event === 'prompt'))
		assert.ok(logs.some((e) => e.event === 'set'))
		assert.ok(logs.some((e) => e.event === 'stopped'))

		const history = store.listHistory({ id: 'fix-loop' })
		assert.equal(history.length, 1)
		assert.equal(history[0].ttl_secs, 3600)

		store.close()
	} finally {
		if (prevFloor === undefined) delete process.env.LATTICE_WATCH_MIN_INTERVAL_SECS
		else process.env.LATTICE_WATCH_MIN_INTERVAL_SECS = prevFloor
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('multi-step staged prompts, --until-dag-done reactive auto-stop, --stop-on regex, and instance-bound scheduled kills', async () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-watch-adv-'))
	const prevFloor = process.env.LATTICE_WATCH_MIN_INTERVAL_SECS
	process.env.LATTICE_WATCH_MIN_INTERVAL_SECS = '1'
	try {
		const delivered = []
		let clock = 1_797_600_000_000
		let screenText = 'building...'
		const pane = { seat_id: 'pane-3', target: 'w1:t3:p3', display_name: 'Agent-3', harness: 'opencode', is_agent: true, state: 'idle' }
		const store = createWatchStore({
			stateDir: tmp,
			nowFn: () => clock,
			resolvePane: async () => pane,
			deliverPrompt: async (_sid, text) => delivered.push(text),
			readScreen: async () => [screenText]
		})

		// 1. Multi-step staged prompt sequence (3 timed steps -> auto-stops after step 3!)
		store.startWatch({
			id: 'staged-3',
			pane,
			goal: 'Build & verify app',
			steps: ['Step 1: make DAG', 'Step 2: build app', 'Step 3: test & finish'],
			step_loop: 'once',
			interval: '5s',
			no_initial_tick: true
		})
		await store.tickWatch('staged-3')
		await store.tickWatch('staged-3')
		const fin = await store.tickWatch('staged-3')
		assert.equal(fin.completed_steps, true)
		assert.equal(store.getWatch('staged-3').status, 'stopped')
		assert.match(delivered[0], /step 1\/3/)
		assert.match(delivered[1], /step 2\/3/)
		assert.match(delivered[2], /step 3\/3/)

		// 2. Native --until-dag-done reactive auto-completion
		store.startWatch({
			id: 'dag-watch',
			pane,
			message: 'Keep advancing your DAG',
			interval: '30s',
			no_initial_tick: true,
			until_dag_done: true
		})
		store.noteDagUpdate('pane-3', { state: 'running', done_count: 2, total: 5 })
		assert.equal(store.getWatch('dag-watch').status, 'running')
		store.noteDagUpdate('pane-3', { state: 'done', done_count: 5, total: 5 })
		assert.equal(store.getWatch('dag-watch').status, 'stopped')
		assert.match(store.getWatch('dag-watch').stopped_reason, /DAG 100% done/)

		// 3. --stop-on regex auto-completion
		store.startWatch({
			id: 'regex-watch',
			pane,
			message: 'Keep running tests',
			interval: '10s',
			no_initial_tick: true,
			stop_on_regex: 'ALL_TESTS_PASS'
		})
		screenText = 'Result: ALL_TESTS_PASS (24/24)'
		const regOut = await store.tickWatch('regex-watch')
		assert.equal(regOut.outcome, 'pattern_matched')
		assert.equal(store.getWatch('regex-watch').status, 'stopped')

		// 4. Instance-bound scheduled kill (rejects unknown IDs & aborts if recreated!)
		assert.throws(() => store.scheduleKill({ watchId: '12345', inDuration: '1m' }), /only accept existing watch IDs/)
		store.startWatch({ id: 'kill-me', pane, message: 'ping', interval: '30s', no_initial_tick: true })
		const sched = store.scheduleKill({ watchId: 'kill-me', inDuration: '2m', scheduleId: 'k1', reason: 'time up' })
		assert.equal(sched.status, 'pending')
		const cancelled = store.cancelKill('k1')
		assert.equal(cancelled.status, 'cancelled')

		store.close()
	} finally {
		if (prevFloor === undefined) delete process.env.LATTICE_WATCH_MIN_INTERVAL_SECS
		else process.env.LATTICE_WATCH_MIN_INTERVAL_SECS = prevFloor
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('long-running guarantees: global on/off toggle, per-watch toggle/re-arm, immediate pane-close stop, and 2-strike live-seat reconcile', async () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-watch-long-'))
	const prevFloor = process.env.LATTICE_WATCH_MIN_INTERVAL_SECS
	process.env.LATTICE_WATCH_MIN_INTERVAL_SECS = '1'
	try {
		const delivered = []
		let clock = 1_797_600_000_000
		const paneA = { seat_id: 'pane-a', target: 'w1:t1:p1', display_name: 'Agent-A', harness: 'opencode', is_agent: true, state: 'idle' }
		const paneB = { seat_id: 'pane-b', target: 'w1:t2:p2', display_name: 'Agent-B', harness: 'codex', is_agent: true, state: 'idle' }
		const store = createWatchStore({
			stateDir: tmp,
			nowFn: () => clock,
			resolvePane: async (sid) => (sid === 'pane-a' ? paneA : sid === 'pane-b' ? paneB : null),
			deliverPrompt: async (sid, text) => delivered.push({ sid, text })
		})

		store.startWatch({ id: 'loop-a', pane: paneA, message: 'keep going A', interval: '30s', no_initial_tick: true })
		store.startWatch({ id: 'loop-b', pane: paneB, message: 'keep going B', interval: '30s', no_initial_tick: true })
		store.scheduleKill({ watchId: 'loop-a', inDuration: '10m', scheduleId: 'ka' })

		// 1. Global OFF prevents ticks without mutating individual watch status, and persists across restart!
		const offRes = store.setGlobalEnabled(false, 'ui')
		assert.equal(offRes.global_enabled, false)
		const blockedByGlobal = await store.tickWatch('loop-a')
		assert.equal(blockedByGlobal.outcome, 'global_disabled')
		assert.equal(delivered.length, 0)
		store.close()

		// Reload from disk -> global_enabled=false & watches survive restart!
		const store2 = createWatchStore({
			stateDir: tmp,
			nowFn: () => clock,
			resolvePane: async (sid) => (sid === 'pane-a' ? paneA : sid === 'pane-b' ? paneB : null),
			deliverPrompt: async (sid, text) => delivered.push({ sid, text })
		})
		assert.equal(store2.isGlobalEnabled(), false)
		assert.equal(store2.getWatch('loop-a').status, 'running')

		// Turn global ON -> ticks resume
		store2.setGlobalEnabled(true, 'ui')
		const rOn = await store2.tickWatch('loop-a')
		assert.equal(rOn.outcome, 'prompted')
		assert.equal(delivered.length, 1)

		// 2. Per-watch toggle OFF -> paused, toggle ON -> running
		assert.equal(store2.toggleWatch('loop-b').status, 'paused')
		assert.equal(store2.toggleWatch('loop-b').status, 'running')

		// 3. Explicit pane close immediately stops watch AND cancels bound scheduled kill!
		const closedCount = store2.noteSeatsClosed(['pane-a'], 'target pane closed')
		assert.equal(closedCount, 1)
		assert.equal(store2.getWatch('loop-a').status, 'stopped')
		assert.equal(store2.getWatch('loop-a').stopped_reason, 'target pane closed')
		const ka = store2.snapshotKills().find((k) => k.id === 'ka')
		assert.equal(ka.status, 'already_ended')

		// 4. Safe 2-strike live-seat reconciliation ignores empty snapshots and stops after 2 confirmed absences
		assert.equal(store2.reconcileLiveSeats([]), 0)
		assert.equal(store2.getWatch('loop-b').status, 'running')
		assert.equal(store2.reconcileLiveSeats(['pane-other']), 0) // strike 1
		assert.equal(store2.getWatch('loop-b').status, 'running')
		assert.equal(store2.reconcileLiveSeats(['pane-other']), 1) // strike 2 -> stopped!
		assert.equal(store2.getWatch('loop-b').status, 'stopped')
		assert.equal(store2.getWatch('loop-b').stopped_reason, 'target pane no longer exists')

		// 5. Re-enabling a stopped watch re-arms it cleanly
		const rearmed = store2.enableWatch('loop-b', { pane: paneB })
		assert.equal(rearmed.status, 'running')

		store2.close()

		// 6. Transient RPC errors never falsely expire a long-running watch; confirmed pane_gone stops in 2 ticks
		let rpcFail = true
		let paneAlive = true
		const store3 = createWatchStore({
			stateDir: '',
			nowFn: () => clock,
			resolvePane: async () => {
				if (rpcFail) throw new Error('control.sock reconnecting')
				return paneAlive ? paneA : null
			},
			deliverPrompt: async () => {}
		})
		store3.startWatch({ id: 'resilient', pane: paneA, message: 'hi', interval: '30s', no_initial_tick: true })
		for (let i = 0; i < 6; i++) {
			const res = await store3.tickWatch('resilient')
			assert.equal(res.outcome, 'transient_error')
			assert.equal(store3.getWatch('resilient').status, 'running')
			assert.equal(store3.getWatch('resilient').miss_streak, 0)
		}
		rpcFail = false
		paneAlive = false
		assert.equal((await store3.tickWatch('resilient')).outcome, 'missed')
		assert.equal((await store3.tickWatch('resilient')).outcome, 'pane_gone')
		assert.equal(store3.getWatch('resilient').status, 'stopped')

		// 7. removeAllWatches deletes all watches and cancels pending kills atomically
		store3.startWatch({ id: 'extra-1', pane: paneA, message: 'a', interval: '30s', no_initial_tick: true })
		store3.startWatch({ id: 'extra-2', pane: paneB, message: 'b', interval: '30s', no_initial_tick: true })
		store3.scheduleKill({ watchId: 'extra-1', inDuration: '10m', scheduleId: 'k-extra' })
		assert.equal(store3.snapshotWatches().length, 3)
		const removedCount = store3.removeAllWatches()
		assert.equal(removedCount, 3)
		assert.equal(store3.snapshotWatches().length, 0)
		const kExtra = store3.snapshotKills().find((k) => k.id === 'k-extra')
		assert.equal(kExtra.status, 'cancelled')
		store3.close()
	} finally {
		if (prevFloor === undefined) delete process.env.LATTICE_WATCH_MIN_INTERVAL_SECS
		else process.env.LATTICE_WATCH_MIN_INTERVAL_SECS = prevFloor
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})
