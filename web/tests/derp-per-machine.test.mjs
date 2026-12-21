import test from 'node:test'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

process.env.LATTICE_SERVER_NO_LISTEN = '1'
const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-derp-test-'))
const derpCfgPath = path.join(tmpDir, 'derp-config.json')
process.env.LATTICE_TAILCAT_DERP_CONFIG = derpCfgPath

const { classifyTailcatDerpNode, validateMachineDerpPatch, readDerpConfigSync } = await import('../server.mjs')
const { createMachineSupervisor } = await import('../machine-supervisor.mjs')

test('validateMachineDerpPatch validates per-machine public, private, and hybrid DERP settings', () => {
	// Empty config rejects private DERP until a server is registered
	assert.throws(() => validateMachineDerpPatch({ derp_mode: 'private' }), /Add a self-hosted DERP server/i)
	assert.throws(
		() => validateMachineDerpPatch({ derp_mode: 'private', derp_server: 'missing-srv' }),
		/Unknown private DERP server/i
	)

	// Register a saved private DERP server in derp-config.json
	fs.writeFileSync(
		derpCfgPath,
		JSON.stringify({
			version: 1,
			mode: 'public',
			active_server: 'aws-derp',
			servers: [
				{
					id: 'aws-derp',
					name: 'AWS Self-Hosted',
					hostname: 'derp.example.com',
					region_id: 901,
					derp_port: 443,
					stun_port: 3478
				}
			]
		})
	)

	assert.equal(readDerpConfigSync().servers.length, 1)

	// Per-machine private DERP resolves server ID cleanly
	assert.deepEqual(validateMachineDerpPatch({ derp_mode: 'private', derp_server: 'aws-derp' }), {
		derp_mode: 'private',
		derp_server: 'aws-derp'
	})

	// Per-machine hybrid DERP resolves server by display name too
	assert.deepEqual(validateMachineDerpPatch({ derp_mode: 'hybrid', derp_server: 'AWS Self-Hosted' }), {
		derp_mode: 'hybrid',
		derp_server: 'aws-derp'
	})

	// Switching a machine back to public clears stale derp_server automatically
	assert.deepEqual(
		validateMachineDerpPatch(
			{ derp_mode: 'public' },
			{ derp_mode: 'private', derp_server: 'aws-derp' }
		),
		{ derp_mode: 'public', derp_server: null }
	)

	// Invalid mode rejected
	assert.throws(() => validateMachineDerpPatch({ derp_mode: 'bogus' }), /derp_mode must be/)
})

test('createMachineSupervisor isolates LATTICE_TAILCAT_DERP_MODE & LATTICE_TAILCAT_DERP_SERVER per machine for mixed public + self-hosted fleets', async () => {
	const spawned = []
	const fakeSpawn = (bin, args, opts) => {
		const child = new EventEmitter()
		child.stdout = new EventEmitter()
		child.stderr = new EventEmitter()
		child.killed = false
		child.exitCode = null
		child.kill = () => {
			child.killed = true
			child.exitCode = 0
		}
		spawned.push({ bin, args, env: opts?.env || {} })
		setTimeout(() => {
			child.stdout.emit('data', Buffer.from('{"event":"ready","latency_ms":25}\n'))
		}, 10)
		return child
	}

	const machines = [
		{
			id: 'tc-public',
			label: 'public-node',
			mode: 'tailcat',
			tailcat: 'tcpPUBLICADDR1234567890',
			remote_port: 3478,
			derp_mode: 'public',
			derp_server: null
		},
		{
			id: 'tc-private',
			label: 'selfhosted-node',
			mode: 'tailcat',
			tailcat: 'tcpPRIVATEADDR1234567890',
			remote_port: 3478,
			derp_mode: 'private',
			derp_server: 'aws-derp'
		}
	]

	const sup = createMachineSupervisor({
		getMachines: () => machines,
		probeLocal: async () => ({ reachable: true, daemon_ok: true, latency_ms: 1 }),
		probeRemote: async () => ({ reachable: true, daemon_ok: true, ws_ok: true, latency_ms: 25 }),
		probeTailcatPeer: async () => ({ ok: true, latency_ms: 25 }),
		spawnFn: fakeSpawn,
		isPortBindable: async () => true,
		allocateFreePort: async () => 19000 + spawned.length,
		onStateChange: () => {}
	})

	await Promise.all([sup.startTunnel(machines[0]), sup.startTunnel(machines[1])])
	await new Promise((r) => setTimeout(r, 40))

	assert.equal(spawned.length, 2)
	const pubSpawn = spawned.find((s) => s.args.includes('tcpPUBLICADDR1234567890'))
	const privSpawn = spawned.find((s) => s.args.includes('tcpPRIVATEADDR1234567890'))

	assert.ok(pubSpawn, 'public machine tunnel spawned')
	assert.ok(privSpawn, 'private-DERP machine tunnel spawned')

	assert.equal(pubSpawn.env.LATTICE_TAILCAT_DERP_MODE, 'public')
	assert.equal(pubSpawn.env.LATTICE_TAILCAT_DERP_SERVER, undefined)

	assert.equal(privSpawn.env.LATTICE_TAILCAT_DERP_MODE, 'private')
	assert.equal(privSpawn.env.LATTICE_TAILCAT_DERP_SERVER, 'aws-derp')

	sup.stopAll()
	fs.rmSync(tmpDir, { recursive: true, force: true })
})

test('classifyTailcatDerpNode auto-detects public vs self-hosted DERP nodes and matches saved servers', () => {
	const cfg = {
		mode: 'public',
		servers: [{ id: 'aws-derp', name: 'AWS Relay', hostname: 'derp.corp.example', derp_port: 8443 }]
	}

	const pub = classifyTailcatDerpNode(
		{ has_preshared_key: true, regions: [{ region_id: 1, nodes: [{ host_name: 'tc301a.ipn.dev', derp_port: 443 }] }] },
		cfg
	)
	assert.equal(pub.is_self_hosted, false)
	assert.equal(pub.matched_server_id, null)

	const privMatched = classifyTailcatDerpNode(
		{ has_preshared_key: true, regions: [{ region_id: 901, nodes: [{ host_name: 'derp.corp.example', derp_port: 8443 }] }] },
		cfg
	)
	assert.equal(privMatched.is_self_hosted, true)
	assert.equal(privMatched.derp_url, 'https://derp.corp.example:8443')
	assert.equal(privMatched.matched_server_id, 'aws-derp')
	assert.equal(privMatched.matched_server_name, 'AWS Relay')

	const privUnsaved = classifyTailcatDerpNode(
		{ has_preshared_key: true, regions: [{ region_id: 902, nodes: [{ host_name: 'relay2.example.org', derp_port: 9443 }] }] },
		cfg
	)
	assert.equal(privUnsaved.is_self_hosted, true)
	assert.equal(privUnsaved.derp_url, 'https://relay2.example.org:9443')
	assert.equal(privUnsaved.matched_server_id, null)
})
