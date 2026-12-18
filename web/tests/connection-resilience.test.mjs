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
	assert.equal(machineDelay, 4000)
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
				remote_port: 7330
			}
		],
		localBridgeUrl: 'http://127.0.0.1:7327',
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
		remote_port: 7330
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
		getUrl: () => 'ws://127.0.0.1:7330/ws/raw?seat_id=pane-9',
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
