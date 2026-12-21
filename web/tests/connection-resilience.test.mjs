import test from 'node:test'
import assert from 'node:assert/strict'
import { computeWsBackoffMs, ResilientWebSocket } from '../src/lib/net/ws-resilience.ts'
import { createWakeDetector } from '../wake-detector.mjs'
import { computeMachineBackoffMs, createMachineSupervisor } from '../machine-supervisor.mjs'

test('computeWsBackoffMs uses deterministic fast retries then jittered exponential cap and gentler background floor', () => {
	assert.equal(computeWsBackoffMs(0), 0)
	assert.equal(computeWsBackoffMs(1), 250)
	assert.equal(computeWsBackoffMs(2), 500)
	assert.equal(computeWsBackoffMs(3), 1000)
	assert.equal(computeWsBackoffMs(4), 2000)
	const jittered = computeWsBackoffMs(6, { rand: () => 0.5 })
	assert.equal(jittered, 10000)
	const bg = computeWsBackoffMs(0, { background: true, rand: () => 0.5 })
	assert.equal(bg, 2000)
	const machineDelay = computeMachineBackoffMs(2, () => 0.5)
	assert.equal(machineDelay, 1400)
})

test('createWakeDetector detects forward wall-clock sleep jumps and ignores backwards NTP adjustments', () => {
	let wall = 1_000_000
	let mono = 1_000
	let woke = 0
	const det = createWakeDetector({
		nowWall: () => wall,
		nowMono: () => mono,
		onWake: () => {
			woke += 1
		}
	})
	// Normal 5s tick
	wall += 5_000
	mono += 5_000
	assert.equal(det.check(), false)
	assert.equal(woke, 0)

	// Backwards NTP jump should NOT trigger wake
	wall -= 30_000
	mono += 5_000
	assert.equal(det.check(), false)
	assert.equal(woke, 0)

	// Host suspended for 60s (wall jumps +60s while mono advances +5s)
	wall += 60_000
	mono += 5_000
	assert.equal(det.check(), true)
	assert.equal(woke, 1)
})

test('createMachineSupervisor supervises Tailcat/SSH tunnels with 2-strike hysteresis, offline escalation, and retryNow recovery', async () => {
	let reachable = true
	let daemonOk = true
	let fakeNow = 100_000
	const transitions = []
	const spawned = []
	const mockSpawn = (cmd, args) => {
		spawned.push({ cmd, args })
		const handlers = new Map()
		return {
			killed: false,
			exitCode: null,
			stderr: { on: () => {} },
			on: (ev, fn) => handlers.set(ev, fn),
			kill: function () {
				this.killed = true
				this.exitCode = 0
			}
		}
	}
	const sup = createMachineSupervisor({
		getMachines: () => [
			{
				id: 'tc1',
				label: 'remote-box',
				mode: 'tailcat',
				tailcat: 'tcMockAddr12345678901234567890',
				local_port: 19331,
				remote_port: 3478
			}
		],
		localBridgeUrl: 'local://lattice',
		spawnFn: mockSpawn,
		now: () => fakeNow,
		probeHealth: async () => ({
			reachable,
			daemon_ok: daemonOk,
			latency_ms: reachable ? 12 : null
		}),
		onChange: (snap) => {
			if (snap.tc1) transitions.push(snap.tc1.status)
		}
	})

	await sup.startTailcatTunnel({
		id: 'tc1',
		label: 'remote-box',
		mode: 'tailcat',
		tailcat: 'tcMockAddr12345678901234567890',
		local_port: 19331,
		remote_port: 3478
	})
	assert.equal(spawned.length, 1)
	assert.equal(spawned[0].args[0], 'tailcat')
	assert.equal(spawned[0].args[1], 'forward')
	assert.equal(spawned[0].args[4], 'tcMockAddr12345678901234567890')

	await sup.probeMachine('tc1')
	assert.equal(sup.getState('tc1').status, 'connected')

	// Single transient failure enters `reconnecting` (not immediately `offline`)
	reachable = false
	daemonOk = false
	await sup.probeMachine('tc1')
	assert.equal(sup.getState('tc1').status, 'reconnecting')

	// Sustained outage (>12s + 2nd failure) escalates to `offline`
	fakeNow += 15_000
	await sup.probeMachine('tc1')
	assert.equal(sup.getState('tc1').status, 'offline')

	// Remote comes back online -> retryNow recovers immediately to `connected`
	reachable = true
	daemonOk = true
	fakeNow += 3_000
	const recovered = await sup.retryNow('tc1')
	assert.equal(recovered.status, 'connected')
	assert.equal(recovered.daemon_ok, true)
	assert.equal(recovered.last_error, null)
	assert.ok(transitions.includes('reconnecting'))
	assert.ok(transitions.includes('offline'))
	sup.stopAll()
})

test('createMachineSupervisor zero-flap: noteProxyFailure probes calmly without SIGUSR1 or premature child respawn', async () => {
	let reachable = true
	let fakeNow = 200_000
	const signals = []
	const spawned = []
	const mockSpawn = (cmd, args) => {
		const child = {
			killed: false,
			exitCode: null,
			stderr: { on: () => {} },
			stdout: { on: () => {} },
			on: () => {},
			kill: function (sig = 'SIGTERM') {
				signals.push(sig)
				if (sig !== 'SIGUSR1') {
					this.killed = true
					this.exitCode = 0
				}
			}
		}
		spawned.push(child)
		return child
	}
	const sup = createMachineSupervisor({
		getMachines: () => [
			{
				id: 'tc1',
				label: 'laptop',
				mode: 'tailcat',
				tailcat: 'tcMockAddr12345678901234567890',
				local_port: 19332,
				remote_port: 3478
			}
		],
		localBridgeUrl: 'local://lattice',
		spawnFn: mockSpawn,
		now: () => fakeNow,
		probeHealth: async () => ({
			reachable,
			daemon_ok: reachable,
			latency_ms: reachable ? 18 : null
		})
	})

	await sup.startTailcatTunnel({
		id: 'tc1',
		label: 'laptop',
		mode: 'tailcat',
		tailcat: 'tcMockAddr12345678901234567890',
		local_port: 19332,
		remote_port: 3478
	})
	await sup.probeMachine('tc1')
	assert.equal(sup.getState('tc1').status, 'connected')

	// Single proxy failure while tunnel is actually healthy must NEVER send SIGUSR1 or kill the child
	sup.noteProxyFailure('tc1', 'upstream WS HTTP 502')
	await new Promise((r) => setTimeout(r, 30))
	assert.equal(signals.length, 0, 'no SIGUSR1 or SIGTERM on healthy tunnel proxy error')
	assert.equal(spawned.length, 1, 'tailcat forward process not respawned')
	assert.equal(sup.getState('tc1').status, 'connected')

	// Even 4 consecutive failed probes must NOT kill/respawn the live Tailcat child (< 5 threshold)
	reachable = false
	for (let i = 0; i < 4; i++) {
		fakeNow += 2_000
		await sup.probeMachine('tc1')
	}
	assert.equal(spawned[0].killed, false, 'child kept alive through 4 transient failures')
	assert.equal(spawned.length, 1)
	sup.stopAll()
})

test('ResilientWebSocket stops retrying on permanent close code 4004 and correlates pong probes', () => {
	const instances = []
	class MockWs {
		constructor(url) {
			this.url = url
			this.readyState = 0
			this.sent = []
			this.listeners = new Map()
			instances.push(this)
		}
		addEventListener(type, fn) {
			const arr = this.listeners.get(type) || []
			arr.push(fn)
			this.listeners.set(type, arr)
		}
		emit(type, ev = {}) {
			for (const fn of this.listeners.get(type) || []) fn(ev)
		}
		send(d) {
			this.sent.push(d)
		}
		close() {
			this.readyState = 3
		}
	}

	const states = []
	const client = new ResilientWebSocket({
		getUrl: () => 'ws://127.0.0.1:3478/ws/raw?seat_id=pane-9',
		onMessage: () => {},
		onStateChange: (s) => states.push(s.state),
		WebSocketImpl: MockWs
	})

	client.connect()
	assert.equal(instances.length, 1)
	const sock = instances[0]
	sock.readyState = 1
	sock.emit('open')
	assert.equal(client.isOpen, true)

	// Trigger wake probe -> sends ping with id, pong with matching id restores 'open'
	client.wake()
	assert.equal(client.snapshot().state, 'probing')
	const ping = JSON.parse(sock.sent[0])
	assert.equal(ping.type, 'ping')
	sock.emit('message', { data: JSON.stringify({ type: 'pong', id: ping.id, ts: Date.now() }) })
	assert.equal(client.snapshot().state, 'open')

	// Permanent close 4004 (seat deleted) must enter 'closed' and NOT schedule reconnect
	sock.readyState = 3
	sock.emit('close', { code: 4004, reason: 'Seat not found' })
	assert.equal(client.snapshot().state, 'closed')
	assert.equal(client.snapshot().nextRetryAt, null)
	client.dispose()
})

test('createMachineSupervisor rejects false connected state when ws_ok is false and trips degraded on noteWsFailure', async () => {
	let fakeNow = 1_700_000_000_000
	let wsHealthy = false
	const spawnFn = () => {
		const child = {
			stdout: { on() {} },
			stderr: { on() {} },
			exitCode: null,
			signalCode: null,
			on() {},
			kill() {
				this.exitCode = 0
			}
		}
		return child
	}
	const sup = createMachineSupervisor({
		getMachines: () => [
			{ id: 'tc-ws', label: 'laptop', mode: 'tailcat', tailcat: 'tc-addr-1', local_port: 19410, remote_port: 3478 }
		],
		localBridgeUrl: 'local://lattice',
		probeHealth: async () => ({
			reachable: true,
			daemon_ok: true,
			ws_ok: wsHealthy,
			ws_error: wsHealthy ? null : 'Remote WebSocket upgrade timed out',
			latency_ms: 8
		}),
		spawnFn,
		now: () => fakeNow
	})

	await sup.startTunnel({
		id: 'tc-ws',
		label: 'laptop',
		mode: 'tailcat',
		tailcat: 'tc-addr-1',
		local_port: 19410,
		remote_port: 3478
	})
	const st1 = await sup.probeMachine('tc-ws')
	assert.equal(st1.status, 'degraded', 'HTTP 200 with broken WS must NEVER report connected')
	assert.equal(st1.ws_ok, false)
	assert.match(st1.last_error, /WebSocket upgrade timed out/)

	// Once remote WS recovers, probe promotes cleanly to connected
	wsHealthy = true
	const st2 = await sup.probeMachine('tc-ws')
	assert.equal(st2.status, 'connected')
	assert.equal(st2.ws_ok, true)
	assert.equal(st2.last_error, null)

	// Runtime proxy WS failure immediately trips degraded + ws_ok=false
	wsHealthy = false
	sup.noteWsFailure('tc-ws', 'Remote WebSocket upgrade timed out')
	const st3 = sup.getState('tc-ws')
	assert.equal(st3.status, 'degraded')
	assert.equal(st3.ws_ok, false)
	sup.stopAll()
})

test('ResilientWebSocket recovers dead socket on notifyVisibility(true) without manual refresh, while respecting permanent 4004 stop', () => {
	const instances = []
	class MockWs {
		constructor(url) {
			this.url = url
			this.readyState = 0
			this.sent = []
			this.listeners = new Map()
			instances.push(this)
		}
		addEventListener(type, fn) {
			const arr = this.listeners.get(type) || []
			arr.push(fn)
			this.listeners.set(type, arr)
		}
		emit(type, ev = {}) {
			for (const fn of this.listeners.get(type) || []) fn(ev)
		}
		send(d) {
			this.sent.push(d)
		}
		close() {
			this.readyState = 3
		}
	}

	const client = new ResilientWebSocket({
		getUrl: () => 'ws://127.0.0.1:3478/ws/presence',
		onMessage: () => {},
		WebSocketImpl: MockWs
	})

	client.connect()
	assert.equal(instances.length, 1)
	const sock1 = instances[0]
	sock1.readyState = 1
	sock1.emit('open')
	assert.equal(client.isOpen, true)

	// Simulate silent OS sleep leaving the underlying socket CLOSED (readyState=3)
	sock1.readyState = 3
	client.notifyVisibility(true)
	assert.equal(instances.length, 2, 'notifyVisibility(true) immediately opens a fresh socket when previous socket died')

	const sock2 = instances[1]
	sock2.readyState = 1
	sock2.emit('open')
	assert.equal(client.isOpen, true)

	// Permanent 4004 must still NEVER auto-reconnect on visibility resume
	sock2.readyState = 3
	sock2.emit('close', { code: 4004, reason: 'Seat not found' })
	client.notifyVisibility(true)
	assert.equal(instances.length, 2, 'permanent close code 4004 stays stopped across visibility changes')
	client.dispose()
})

test('createMachineSupervisor clears stale tailcatPingCache on retryNow and onHostWake', async () => {
	let fakeNow = 500_000
	let pingCalls = 0
	let peerReachable = false
	const mockSpawn = () => ({
		killed: false,
		exitCode: null,
		stdout: { on: () => {} },
		stderr: { on: () => {} },
		on: () => {},
		kill() {
			this.killed = true
			this.exitCode = 0
		}
	})

	const sup = createMachineSupervisor({
		getMachines: () => [
			{
				id: 'tc-wake',
				label: 'work',
				mode: 'tailcat',
				tailcat: 'tcWakePeerAddr1234567890',
				local_port: 19412,
				remote_port: 3478
			}
		],
		localBridgeUrl: 'local://lattice',
		spawnFn: mockSpawn,
		now: () => fakeNow,
		probeHealth: async () => ({
			reachable: false,
			daemon_ok: false,
			latency_ms: null
		}),
		pingTailcat: async () => {
			pingCalls += 1
			return { reachable: peerReachable }
		}
	})

	await sup.startTailcatTunnel({
		id: 'tc-wake',
		label: 'work',
		mode: 'tailcat',
		tailcat: 'tcWakePeerAddr1234567890',
		local_port: 19412,
		remote_port: 3478
	})

	// First failed probe caches peer offline (pingCalls = 1)
	await sup.probeMachine('tc-wake')
	assert.equal(pingCalls, 1)
	assert.match(sup.getState('tc-wake').last_error, /offline or unreachable/i)

	// Within the 30s TTL, peer wakes up (now reachable, just port not serving yet) ->
	// retryNow MUST clear tailcatPingCache so it re-pings instead of returning stale "offline" error!
	peerReachable = true
	fakeNow += 1_000
	await sup.retryNow('tc-wake')
	assert.equal(pingCalls, 2, 'retryNow cleared stale tailcatPingCache and re-pinged')
	assert.match(sup.getState('tc-wake').last_error, /peer is online/i)

	sup.stopAll()
})

test('createMachineSupervisor retryNow waits for Tailcat ready event before probing (fixes premature EOF false-offline bug) and uses non-destructive SIGUSR1 first', async () => {
	const net = await import('node:net')
	const dummySrv = net.createServer((s) => s.end())
	await new Promise((r) => dummySrv.listen(0, '127.0.0.1', r))
	const boundPort = dummySrv.address().port

	let tunnelReadyEmitted = false
	let spawnCount = 0
	let usr1Count = 0
	const probeTimeline = []

	const mockSpawn = () => {
		spawnCount += 1
		let stdoutCb = null
		const child = {
			killed: false,
			exitCode: null,
			signalCode: null,
			stdout: {
				on(ev, fn) {
					if (ev === 'data') stdoutCb = fn
				}
			},
			stderr: { on() {} },
			on() {},
			kill(sig = 'SIGTERM') {
				if (sig === 'SIGUSR1') {
					usr1Count += 1
					return
				}
				this.killed = true
				this.exitCode = 0
			}
		}
		// Simulate Tailcat binding local TCP immediately while DERP MeowPing finishes 180ms later
		tunnelReadyEmitted = false
		setTimeout(() => {
			tunnelReadyEmitted = true
			stdoutCb?.(Buffer.from('{"event":"ready","latency_ms":42}\n'))
		}, 180)
		return child
	}

	const sup = createMachineSupervisor({
		getMachines: () => [
			{
				id: 'tc-ready',
				label: 'aws-node',
				mode: 'tailcat',
				tailcat: 'tcReadyTestPeer1234567890',
				local_port: boundPort,
				remote_port: 3478
			}
		],
		localBridgeUrl: 'local://lattice',
		spawnFn: mockSpawn,
		probeHealth: async () => {
			probeTimeline.push(tunnelReadyEmitted)
			return {
				reachable: tunnelReadyEmitted,
				daemon_ok: tunnelReadyEmitted,
				ws_ok: tunnelReadyEmitted,
				latency_ms: tunnelReadyEmitted ? 42 : null
			}
		}
	})

	try {
		// 1. Cold retryNow MUST wait for {"event":"ready"} instead of probing at t=2ms when TCP binds
		const st1 = await sup.retryNow('tc-ready')
		assert.equal(st1.status, 'connected', 'retryNow must succeed once Tailcat ready arrives')
		assert.equal(st1.daemon_ok, true)
		assert.equal(spawnCount, 1)
		assert.ok(probeTimeline.length >= 1)
		assert.equal(probeTimeline[0], true, 'first probe must happen AFTER Tailcat ready event, never before')

		// 2. Subsequent retryNow on already-ready Tailcat uses non-destructive SIGUSR1 without respawning
		const st2 = await sup.retryNow('tc-ready')
		assert.equal(st2.status, 'connected')
		assert.equal(usr1Count, 1, 'ready Tailcat child refreshed via SIGUSR1 without respawn')
		assert.equal(spawnCount, 1, 'live Tailcat child not killed/respawned on manual Reconnect')
	} finally {
		sup.stopAll()
		dummySrv.close()
	}
})
