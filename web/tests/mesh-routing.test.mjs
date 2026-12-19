import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { createControlBus } from '../control-bus.mjs'
import { matchMachine } from '../mesh.mjs'

const HUB = { machine_id: 'id-hub', name: 'hub', label: 'Hub', hostname: 'hub-host' }

function withBus(fn) {
	return async () => {
		const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mesh-routing-'))
		const prevDataDir = process.env.LATTICE_DATA_DIR
		process.env.LATTICE_DATA_DIR = tmpDir
		const doc = {
				schema_version: 1,
				workspaces: [
					{
						id: 'w1',
						name: 'main',
						cwd: '/repo',
						tabs: [
							{ id: 't1', name: 'Reviewer', panes: [{ id: 'p1', seat_id: 'pane-1', program: 'codex', name: 'Reviewer' }] },
							{ id: 't2', name: 'shell', panes: [{ id: 'p2', seat_id: 'pane-2', program: 'sh' }] }
						]
					}
				]
		}
		const fakeRpc = {
			call: async (method) => (method === 'session.get' ? structuredClone(doc) : {}),
			close() {}
		}
		const calls = []
		const dir = {
			self: HUB,
			tunnels: [{ id: 's1', label: 'Laptop', identity: { machine_id: 'id-lap', name: 'laptop' } }],
			peers: [{ machine_id: 'id-far', name: 'far', via: 'id-up', hops: 1 }]
		}
		const remoteHandlers = {}
		const mesh = {
			identity: () => HUB,
			resolveMachine: (ref) => matchMachine(ref, dir),
			forward: async (match, method, params, opts) => {
				calls.push({ match, method, params, opts })
				const h = remoteHandlers[`${match.name}:${method}`] || remoteHandlers[method]
				return h ? h(params, match) : { ok: true, target: params.target, seat_id: 'pane-9' }
			},
			listMachines: () => [
				{ kind: 'tunnel', id: 's1', name: 'laptop', machine_id: 'id-lap' },
				{ kind: 'relay', via: 'id-up', name: 'far', machine_id: 'id-far' }
			],
			describe: () => [],
			describeNames: () => 'hub, laptop, far'
		}
		const forwarded = []
		const bus = createControlBus({
			runtimeDir: tmpDir,
			rpcClient: fakeRpc,
			mesh,
			forwardToMachine: async (ref, method, params, opts) => {
				forwarded.push({ ref, method, params, opts })
				return { ok: true }
			}
		})
		try {
			await fn({ bus, calls, remoteHandlers, forwarded })
		} finally {
			bus.shutdown?.()
			if (prevDataDir === undefined) delete process.env.LATTICE_DATA_DIR
			else process.env.LATTICE_DATA_DIR = prevDataDir
			fs.rmSync(tmpDir, { recursive: true, force: true })
		}
	}
}

test(
	'm:w:t:p to a tunnel machine forwards with the machine stripped, caller hints removed, sender attached',
	withBus(async ({ bus, calls }) => {
		const res = await bus.dispatch('agent.tell', {
			target: 'laptop:w1:t1:p1',
			message: 'hi',
			_caller_seat_id: 'pane-1',
			_caller_pid: 4242,
			_caller_cwd: '/repo'
		})
		assert.equal(calls.length, 1)
		const { match, method, params, opts } = calls[0]
		assert.equal(match.kind, 'tunnel')
		assert.equal(match.id, 's1')
		assert.equal(method, 'agent.tell')
		assert.equal(params.target, 'w1:t1:p1')
		assert.equal(params._hops, 1)
		assert.equal(params._caller_pid, undefined)
		assert.equal(params._caller_cwd, undefined)
		assert.equal(params._caller_seat_id, undefined)
		assert.equal(params._from.address, 'hub:w1:t1:p1')
		assert.equal(params._from.machine_id, 'id-hub')
		assert.equal(params._from.seat_id, 'pane-1')
		assert.ok(opts.timeoutMs >= 15_000)
		assert.equal(res.address, 'laptop:w1:t1:p1')
		assert.equal(res.machine, 'laptop')
	})
)

test(
	'query@machine routes through a relay hub; ask gets a long deadline',
	withBus(async ({ bus, calls }) => {
		await bus.dispatch('agent.ask', { target: 'reviewer@far', message: 'q', timeout_ms: 180_000, _from: { seat_id: 'x', machine_id: 'm', address: 'm:w1:t1:p1' } })
		assert.equal(calls[0].match.kind, 'relay')
		assert.equal(calls[0].match.via, 'id-up')
		assert.equal(calls[0].params.target, 'reviewer')
		assert.ok(calls[0].opts.timeoutMs > 180_000)
	})
)

test(
	'unknown explicit machine fails loudly; self prefix resolves locally',
	withBus(async ({ bus, calls }) => {
		await assert.rejects(bus.dispatch('agent.tell', { target: 'nowhere:w1:t1:p1', message: 'x' }), /unknown machine "nowhere".*hub, laptop, far/)
		const pane = await bus.dispatch('session.pane.get', { target: 'hub:w1:t1:p1' })
		assert.equal(pane.seat_id, 'pane-1')
		const pane2 = await bus.dispatch('session.pane.get', { target: 'w1:t2:p2@local' })
		assert.equal(pane2.seat_id, 'pane-2')
		assert.equal(calls.length, 0)
	})
)

test(
	'2-segment m:<query> is local-first: w1:t1 never becomes a machine',
	withBus(async ({ bus, calls }) => {
		const pane = await bus.dispatch('session.pane.get', { target: 'w1:t1' })
		assert.equal(pane.seat_id, 'pane-1')
		await bus.dispatch('agent.read', { target: 'laptop:reviewer', _from: { seat_id: 'x', address: 'a' } })
		assert.equal(calls.length, 1)
		assert.equal(calls[0].params.target, 'reviewer')
	})
)

test(
	'agent.list --mesh merges remote rosters with m:w:t:p addresses',
	withBus(async ({ bus, remoteHandlers }) => {
		remoteHandlers['laptop:agent.list'] = () => ({ agents: [{ target: 'w2:t1:p3', harness: 'claude', is_agent: true, seat_id: 'pane-3' }] })
		remoteHandlers['far:agent.list'] = () => {
			throw new Error('offline')
		}
		const res = await bus.dispatch('agent.list', { mesh: true })
		const local = res.agents.find((a) => a.seat_id === 'pane-1')
		assert.equal(local.address, 'hub:w1:t1:p1')
		assert.equal(local.machine, 'hub')
		const remote = res.agents.find((a) => a.machine === 'laptop')
		assert.equal(remote.address, 'laptop:w2:t1:p3')
		assert.equal(res.machines.find((m) => m.name === 'far').ok, false)
		assert.equal(res.machines.find((m) => m.name === 'laptop').count, 1)
	})
)

test(
	'reply --to a remote address delivers as a reply tell on that machine',
	withBus(async ({ bus, calls }) => {
		const res = await bus.dispatch('agent.reply', { to: 'laptop:w2:t1:p3', message: 'done', _caller_seat_id: 'pane-1' })
		assert.equal(res.via, 'mesh')
		assert.equal(calls[0].method, 'session.pane.tell')
		assert.equal(calls[0].params.target, 'w2:t1:p3')
		assert.equal(calls[0].params._reply, true)
		assert.equal(calls[0].params._from.address, 'hub:w1:t1:p1')
	})
)

test(
	'unqualified target with no local match falls back to a unique match on another machine',
	withBus(async ({ bus, calls, remoteHandlers }) => {
		remoteHandlers['laptop:agent.resolve'] = () => ({ resolved: { target: 'w3:t1:p1', name: 'Planner' } })
		remoteHandlers['far:agent.resolve'] = () => ({ resolved: null })
		await bus.dispatch('agent.tell', { target: 'planner-xyz', message: 'go', _from: { seat_id: 's', address: 'a' } })
		const tell = calls.find((c) => c.method === 'agent.tell')
		assert.equal(tell.match.name, 'laptop')
		assert.equal(tell.params.target, 'w3:t1:p1')
	})
)

test(
	'--machine forwarding strips same-host caller hints and carries sender identity',
	withBus(async ({ bus, forwarded }) => {
		await bus.dispatch('agent.tell', { _machine: 'laptop', target: 'codex', message: 'x', _caller_seat_id: 'pane-1', _caller_pid: 1 })
		assert.equal(forwarded[0].ref, 'laptop')
		assert.equal(forwarded[0].params._caller_pid, undefined)
		assert.equal(forwarded[0].params._from.address, 'hub:w1:t1:p1')
	})
)
