import assert from 'node:assert/strict'
import test from 'node:test'
import {
	createMeshLinks,
	createRelayEndpoint,
	formatAddress,
	machineNameFor,
	machineSlug,
	matchMachine,
	parseAddress,
	remoteSenderKey,
	stripCallerHints
} from '../mesh.mjs'

test('parseAddress: 4-segment m:w:t:p is always machine-qualified', () => {
	assert.deepEqual(parseAddress('laptop:w1:t2:p3'), { machine: 'laptop', rest: 'w1:t2:p3', explicit: true })
	assert.deepEqual(parseAddress('devbox:1:2:1'), { machine: 'devbox', rest: '1:2:1', explicit: true })
})

test('parseAddress: query@machine is explicit, leading @harness is not', () => {
	assert.deepEqual(parseAddress('reviewer@laptop'), { machine: 'laptop', rest: 'reviewer', explicit: true })
	assert.deepEqual(parseAddress('w1:t1:p1@devbox'), { machine: 'devbox', rest: 'w1:t1:p1', explicit: true })
	assert.equal(parseAddress('@codex').machine, null)
	assert.equal(parseAddress('codex@').machine, null)
})

test('parseAddress: 2-3 segments are only machine candidates; plain labels have none', () => {
	assert.deepEqual(parseAddress('laptop:reviewer'), { machine: 'laptop', rest: 'reviewer', explicit: false })
	assert.deepEqual(parseAddress('w1:t1:p1'), { machine: 'w1', rest: 't1:p1', explicit: false })
	assert.deepEqual(parseAddress('reviewer'), { machine: null, rest: 'reviewer', explicit: false })
	assert.deepEqual(parseAddress(''), { machine: null, rest: '', explicit: false })
})

test('formatAddress + parseAddress round-trip for every w:t:p', () => {
	for (const name of ['laptop', 'dev-box', 'h.local']) {
		for (const t of ['w1:t1:p1', 'w12:t3:p40']) {
			const parsed = parseAddress(formatAddress(name, t))
			assert.equal(parsed.machine, name)
			assert.equal(parsed.rest, t)
			assert.equal(parsed.explicit, true)
		}
	}
})

test('machineSlug never yields address separators', () => {
	for (const label of ['My Laptop', 'a:b@c', '  Dev Box #2 ', 'Ünïcode']) {
		const s = machineSlug(label)
		assert.ok(!s.includes(':') && !s.includes('@') && !s.includes(' '), s)
	}
	assert.equal(machineSlug('My Laptop'), 'my-laptop')
})

test('machineNameFor falls back to hostname for the default label', () => {
	assert.equal(machineNameFor('This computer', 'Box-1'), 'box-1')
	assert.equal(machineNameFor('', 'box-1'), 'box-1')
	assert.equal(machineNameFor('Laptop', 'box-1'), 'laptop')
})

const dir = {
	self: { machine_id: 'id-hub', name: 'hub', label: 'Hub', hostname: 'hub-host' },
	tunnels: [
		{ id: 's1', label: 'Laptop', identity: { machine_id: 'id-lap', name: 'jr-laptop' } },
		{ id: 'tc1', label: 'Loop', identity: { machine_id: 'id-hub', name: 'hub' } }
	],
	peers: [
		{ machine_id: 'id-far', name: 'far', via: 'id-up', hops: 2 },
		{ machine_id: 'id-far', name: 'far', via: 'id-up2', hops: 1 },
		{ machine_id: 'id-hub', name: 'hub', via: 'id-up', hops: 1 }
	]
}

test('matchMachine: self aliases, tunnel id/label/identity, relay by shortest hops', () => {
	assert.equal(matchMachine('local', dir).kind, 'self')
	assert.equal(matchMachine('hub-host', dir).kind, 'self')
	assert.equal(matchMachine('HUB', dir).kind, 'self')
	for (const ref of ['s1', 'laptop', 'jr-laptop', 'id-lap']) {
		const m = matchMachine(ref, dir)
		assert.equal(m.kind, 'tunnel', ref)
		assert.equal(m.id, 's1')
		assert.equal(m.name, 'jr-laptop')
	}
	// A tunnel that loops back to this host is self, never a forward
	assert.equal(matchMachine('tc1', dir).kind, 'self')
	const far = matchMachine('far', dir)
	assert.equal(far.kind, 'relay')
	assert.equal(far.via, 'id-up2')
	assert.equal(matchMachine('nope', dir), null)
})

test('stripCallerHints removes same-host caller identity', () => {
	const out = stripCallerHints({ target: 'x', _caller_pid: 1, _caller_cwd: '/a', _caller_seat_id: 'pane-1', _machine: 's1' })
	assert.deepEqual(out, { target: 'x' })
	assert.equal(remoteSenderKey({ machine_id: 'm', seat_id: 'pane-2' }), 'm/pane-2')
	assert.equal(remoteSenderKey(null), null)
})

test('relay endpoint: queued request is delivered on poll and resolved by result', async () => {
	const relay = createRelayEndpoint()
	const hub = { machine_id: 'id-hub', name: 'hub' }
	await relay.poll({ hub, peers: [{ machine_id: 'id-x', name: 'x' }] }, { timeoutMs: 10 })
	const names = relay.listPeers().map((p) => p.name).sort()
	assert.deepEqual(names, ['hub', 'x'])
	const pending = relay.request('id-hub', { to: 'id-hub', method: 'agent.tell', params: { target: 'w1:t1:p1' } })
	const reqs = await relay.poll({ hub }, { timeoutMs: 1000 })
	assert.equal(reqs.length, 1)
	assert.equal(reqs[0].method, 'agent.tell')
	assert.equal(relay.result({ id: reqs[0].id, result: { ok: true } }), true)
	assert.deepEqual(await pending, { ok: true })
})

test('relay endpoint: waiting poll wakes immediately; errors propagate; requeue survives a dead poll', async () => {
	const relay = createRelayEndpoint()
	const hub = { machine_id: 'h' }
	const polling = relay.poll({ hub }, { timeoutMs: 5000 })
	const p = relay.request('h', { to: 'h', method: 'm', params: {} })
	const [req] = await polling
	relay.requeue('h', [req])
	const [again] = await relay.poll({ hub }, { timeoutMs: 1000 })
	assert.equal(again.id, req.id)
	relay.result({ id: req.id, error: 'boom' })
	await assert.rejects(p, /boom/)
})

test('relay endpoint: unknown hub rejects and timeouts reject', async () => {
	const relay = createRelayEndpoint()
	await assert.rejects(relay.request('nobody', { to: 'x', method: 'm' }), /not connected/)
	await relay.poll({ hub: { machine_id: 'h' } }, { timeoutMs: 10 })
	await assert.rejects(relay.request('h', { to: 'h', method: 'm' }, { timeoutMs: 120 }), /timed out/)
})

test('mesh links: hub polls remote, learns identity, executes and posts result', async () => {
	const relay = createRelayEndpoint()
	const remoteSelf = { machine_id: 'id-remote', name: 'remote' }
	// Fake HTTP: route the hub's poll/result posts into the remote's relay endpoint
	const fetchImpl = async (url, init) => {
		const body = JSON.parse(init.body)
		const u = new URL(url)
		let out
		if (u.pathname === '/api/mesh/poll') {
			const requests = await relay.poll(body, { timeoutMs: 200 })
			out = { self: remoteSelf, requests }
		} else {
			relay.result(body)
			out = { ok: true }
		}
		return { ok: true, status: 200, json: async () => out }
	}
	const executed = []
	let learned = null
	const links = createMeshLinks({
		listRemotes: () => [{ id: 's1', baseUrl: 'http://127.0.0.1:1' }],
		identity: () => ({ machine_id: 'id-hub', name: 'hub' }),
		advertisePeers: () => [],
		execute: async (req) => {
			executed.push(req)
			return { echoed: req.params.target }
		},
		fetchImpl,
		pollTimeoutMs: 200,
		onIdentity: (id, ident) => {
			learned = { id, ident }
		}
	})
	links.start()
	try {
		// Wait for the first poll to register the hub
		for (let i = 0; i < 50 && relay.listHubs().length === 0; i++) await new Promise((r) => setTimeout(r, 10))
		const res = await relay.request('id-hub', { to: 'id-hub', method: 'agent.read', params: { target: 'w1:t1:p1' } }, { timeoutMs: 2000 })
		assert.deepEqual(res, { echoed: 'w1:t1:p1' })
		assert.equal(executed.length, 1)
		assert.equal(learned.id, 's1')
		assert.equal(links.getIdentity('s1').name, 'remote')
	} finally {
		links.stop()
		relay.shutdown()
	}
})

test('mesh links: backs off calmly to 60s when older remote returns 404 on /api/mesh/poll', async () => {
	const logs = []
	let calls = 0
	const links = createMeshLinks({
		listRemotes: () => [{ id: 'tc1', baseUrl: 'http://127.0.0.1:1' }],
		identity: () => ({ machine_id: 'id-hub', name: 'hub' }),
		advertisePeers: () => [],
		execute: async () => null,
		fetchImpl: async () => {
			calls += 1
			return { ok: false, status: 404, json: async () => ({ error: 'unknown api route: /api/mesh/poll' }) }
		},
		log: (line) => logs.push(line)
	})
	links.start()
	try {
		for (let i = 0; i < 30 && logs.length === 0; i++) await new Promise((r) => setTimeout(r, 10))
		assert.equal(calls, 1)
		assert.match(logs[0] || '', /retry in 60000ms/)
	} finally {
		links.stop()
	}
})
