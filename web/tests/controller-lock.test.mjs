import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createControllerLock, createHostTokenManager } from '../controller-lock.mjs'
import { createDeviceRegistry } from '../devices.mjs'

test('single active controller lock blocks second remote UI until lease expires or releases', () => {
	let clock = 1_000_000
	const events = []
	const lock = createControllerLock({
		maxControllers: 1,
		leaseTtlMs: 30_000,
		allowTakeover: false,
		now: () => clock,
		onEvent: (ev, detail) => events.push({ ev, detail })
	})

	const c1 = lock.claim({ controllerId: 'ui-desktop', label: 'Desktop UI', certFp: 'aaaa' })
	assert.equal(c1.ok, true)
	assert.ok(c1.lease_token)

	// Second UI is hard-rejected with 409 CONTROLLER_OCCUPIED
	const c2 = lock.claim({ controllerId: 'ui-laptop', label: 'Laptop UI', certFp: 'bbbb' })
	assert.equal(c2.ok, false)
	assert.equal(c2.status, 409)
	assert.equal(c2.code, 'CONTROLLER_OCCUPIED')

	// Even forced takeover fails when allowTakeover=false
	const c2Force = lock.claim({ controllerId: 'ui-laptop', label: 'Laptop UI', forceTakeover: true })
	assert.equal(c2Force.ok, false)
	assert.equal(c2Force.status, 409)

	// Same controller can renew & authorize
	clock += 10_000
	const r1 = lock.authorizeRemoteRequest({ controllerId: 'ui-desktop', certFp: 'aaaa', leaseToken: c1.lease_token })
	assert.equal(r1.ok, true)

	// Second UI cannot release first UI's lease
	const badRel = lock.release({ controllerId: 'ui-laptop', leaseToken: 'wrong' })
	assert.equal(badRel.ok, false)

	// After lease TTL expires, second UI can acquire cleanly
	clock += 35_000
	const c2After = lock.claim({ controllerId: 'ui-laptop', label: 'Laptop UI', certFp: 'bbbb' })
	assert.equal(c2After.ok, true)
	assert.ok(events.some((e) => e.ev === 'controller.rejected_occupied'))
	assert.ok(events.some((e) => e.ev === 'controller.lease_expired'))
})

test('strictLocalhostAuth rejects unauthenticated 127.0.0.1 TCP and accepts host.token Bearer or UDS', () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-hosttok-'))
	const dbPath = path.join(tmpDir, 'web.sqlite')
	const htm = createHostTokenManager({ runtimeDir: tmpDir })
	assert.ok(fs.existsSync(path.join(tmpDir, 'host.token')))
	const rawTok = fs.readFileSync(path.join(tmpDir, 'host.token'), 'utf8').trim()
	assert.equal(rawTok.length, 64)

	const reg = createDeviceRegistry({
		dbPath,
		allowOpenGate: false,
		strictLocalhostAuth: true,
		hostTokenManager: htm
	})

	// Unauthenticated 127.0.0.1 TCP request MUST be rejected!
	const unauth = reg.authenticateRequest({
		socket: { remoteAddress: '127.0.0.1' },
		headers: { host: '127.0.0.1:3478' }
	})
	assert.equal(unauth.authenticated, false)
	assert.equal(unauth.localhost_token_required, true)

	// With Bearer host.token -> authenticated!
	const withTok = reg.authenticateRequest({
		socket: { remoteAddress: '127.0.0.1' },
		headers: { host: '127.0.0.1:3478', authorization: `Bearer ${rawTok}` }
	})
	assert.equal(withTok.authenticated, true)
	assert.equal(withTok.via, 'local')

	// Via 0600 web.sock UDS -> authenticated!
	const viaUds = reg.authenticateRequest({
		_latticeWebSock: true,
		socket: { remoteAddress: '' },
		headers: { host: 'localhost' }
	})
	assert.equal(viaUds.authenticated, true)
	assert.equal(viaUds.via, 'local')

	// Single-use bootstrap nonce works once and fails on replay
	const nonce = htm.getBootstrapNonceForBanner()
	assert.ok(nonce)
	assert.equal(htm.consumeBootstrapNonce(nonce), true)
	assert.equal(htm.consumeBootstrapNonce(nonce), false)

	fs.rmSync(tmpDir, { recursive: true, force: true })
})
