import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
	DEFAULT_LATTICE_PORT,
	defaultRemotePort,
	readNetworkSettings,
	resolveListenPort,
	writeNetworkSettings
} from '../lattice-ports.mjs'
import { createMachineSupervisor } from '../machine-supervisor.mjs'

function withTempSettings(fn) {
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-ports-'))
	const saved = { file: process.env.LATTICE_NETWORK_SETTINGS, port: process.env.PORT }
	process.env.LATTICE_NETWORK_SETTINGS = path.join(dir, 'network.json')
	delete process.env.PORT
	try {
		return fn(dir)
	} finally {
		if (saved.file === undefined) delete process.env.LATTICE_NETWORK_SETTINGS
		else process.env.LATTICE_NETWORK_SETTINGS = saved.file
		if (saved.port === undefined) delete process.env.PORT
		else process.env.PORT = saved.port
		fs.rmSync(dir, { recursive: true, force: true })
	}
}

test('default Lattice port is 3478 for listening and remote connections', () => {
	withTempSettings(() => {
		assert.equal(DEFAULT_LATTICE_PORT, 3478)
		assert.equal(resolveListenPort(), 3478)
		assert.equal(defaultRemotePort(), 3478)
	})
})

test('saved settings change the listen and remote ports; PORT env wins over saved settings', () => {
	withTempSettings(() => {
		writeNetworkSettings({ listen_port: 4100, default_remote_port: 4200 })
		assert.deepEqual(readNetworkSettings(), {
			listen_port: 4100,
			default_remote_port: 4200,
			auto_remove_offline_enabled: true,
			auto_remove_offline_hours: 96
		})
		writeNetworkSettings({ auto_remove_offline_enabled: false, auto_remove_offline_hours: 168 })
		assert.equal(readNetworkSettings().auto_remove_offline_enabled, false)
		assert.equal(readNetworkSettings().auto_remove_offline_hours, 168)
		assert.equal(resolveListenPort(), 4100)
		assert.equal(defaultRemotePort(), 4200)
		process.env.PORT = '5000'
		assert.equal(resolveListenPort(), 5000)
	})
})

test('invalid ports are rejected and leave saved settings untouched', () => {
	withTempSettings(() => {
		writeNetworkSettings({ listen_port: 4100 })
		for (const bad of [0, 65536, -1, 'abc', 3.5]) {
			assert.throws(() => writeNetworkSettings({ listen_port: bad }), /between 1 and 65535/)
		}
		assert.equal(readNetworkSettings().listen_port, 4100)
	})
})

function fakeSpawn() {
	return {
		killed: false,
		exitCode: null,
		stderr: { on: () => {} },
		on: () => {},
		kill() {
			this.killed = true
		}
	}
}

async function failingTailcatError(pingResult) {
	const machine = {
		id: 'tc1',
		label: 'laptop',
		mode: 'tailcat',
		tailcat: 'tcMockAddr12345678901234567890',
		local_port: 19441,
		remote_port: 3478
	}
	const sup = createMachineSupervisor({
		getMachines: () => [machine],
		localBridgeUrl: 'local://lattice',
		spawnFn: fakeSpawn,
		probeHealth: async () => ({ reachable: false, daemon_ok: false, latency_ms: null }),
		pingTailcat: pingResult === undefined ? null : async () => pingResult
	})
	await sup.startTailcatTunnel(machine)
	await sup.probeMachine('tc1')
	const err = sup.getState('tc1').last_error
	sup.stopAll()
	return err
}

test('a reachable Tailcat peer with no host tells the user to run `lattice tailcat serve` there', async () => {
	const err = await failingTailcatError({ reachable: true })
	assert.match(err, /peer is online, but no Lattice host/)
	assert.match(err, /lattice tailcat serve$/)
})

test('an unreachable Tailcat peer is reported as offline, not as a missing host', async () => {
	const err = await failingTailcatError({ reachable: false })
	assert.match(err, /offline or unreachable/)
	assert.doesNotMatch(err, /peer is online/)
})

test('without a ping helper the error still names the port and the command', async () => {
	const err = await failingTailcatError(undefined)
	assert.match(err, /port 3478/)
	assert.match(err, /lattice tailcat serve/)
})
