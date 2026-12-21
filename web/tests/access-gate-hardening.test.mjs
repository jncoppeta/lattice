import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createLatticeDb } from '../lattice-db.mjs'
import { createDeviceRegistry, isDirectLoopbackRequest, isLoopbackAuthority } from '../devices.mjs'

test('Ovis-mirrored AccessGate: every unregistered remote or proxied browser fails closed (never Guest/open)', () => {
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-gate-test-'))
	const dbPath = path.join(dir, 'lattice.db')
	try {
		const db = createLatticeDb({ dbPath })
		// Default allowOpenGate is now false (fail-closed)
		const reg = createDeviceRegistry({ db, filePath: null })

		// 1. Direct unproxied loopback host is allowed as `local`
		const localReq = reg.authenticateRequest({
			socket: { remoteAddress: '127.0.0.1' },
			headers: { host: '127.0.0.1:3478' }
		})
		assert.equal(localReq.authenticated, true)
		assert.equal(localReq.via, 'local')
		assert.equal(localReq.pairing_required, false)

		// 2. Proxied browser over loopback socket with X-Forwarded-For / CF-Connecting-IP / external Host MUST fail closed!
		const proxyCases = [
			{ socket: { remoteAddress: '127.0.0.1' }, headers: { host: 'lui.omni-project.com' } },
			{ socket: { remoteAddress: '127.0.0.1' }, headers: { host: '127.0.0.1:3478', 'x-forwarded-for': '203.0.113.42' } },
			{ socket: { remoteAddress: '127.0.0.1' }, headers: { host: '127.0.0.1:3478', 'cf-connecting-ip': '203.0.113.42' } },
			{ socket: { remoteAddress: '127.0.0.1' }, headers: { host: '127.0.0.1:3478', 'x-forwarded-proto': 'https' } },
			{ socket: { remoteAddress: '127.0.0.1' }, headers: { host: '127.0.0.1:3478', 'x-real-ip': '198.51.100.7' } },
			{ socket: { remoteAddress: '127.0.0.1' }, headers: { host: '127.0.0.1:3478', 'tailscale-user-login': 'user@example.com' } },
			{ socket: { remoteAddress: '127.0.0.1' }, headers: { host: 'evil.example@localhost:3478' } },
			{ socket: { remoteAddress: '192.168.1.50' }, headers: { host: 'localhost:3478' } },
			{ socket: { remoteAddress: '203.0.113.99' }, headers: { host: 'lui.omni-project.com' } }
		]
		for (const req of proxyCases) {
			assert.equal(isDirectLoopbackRequest(req), false, `expected non-local for ${JSON.stringify(req.headers)}`)
			const auth = reg.authenticateRequest(req)
			assert.equal(auth.authenticated, false, `must fail closed for ${JSON.stringify(req.headers)}`)
			assert.equal(auth.pairing_required, true)
			assert.equal(auth.via, null)
		}

		// 3. Host authority parser rejects spoofing tricks (Ovis hostName parity)
		assert.equal(isLoopbackAuthority('localhost:3478'), true)
		assert.equal(isLoopbackAuthority('127.0.0.1:3478'), true)
		assert.equal(isLoopbackAuthority('[::1]:3478'), true)
		assert.equal(isLoopbackAuthority('app.localhost:3478'), true)
		assert.equal(isLoopbackAuthority('evil.com@localhost:3478'), false)
		assert.equal(isLoopbackAuthority('localhost/evil'), false)
		assert.equal(isLoopbackAuthority('lui.omni-project.com'), false)

		// 4. Pairing via 6-digit code works + unconfirmed first-pair confirms only after cookie echoes back
		const minted = reg.startPairing()
		const paired = reg.redeemPairingCode({
			code: minted.code,
			label: 'MacBook Chrome',
			userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Chrome/135',
			clientIp: '203.0.113.42'
		})
		assert.equal(paired.unconfirmed, true)
		assert.equal(reg.isGated(), false)

		// Cookie header sets HttpOnly + SameSite=Strict + Secure when behind HTTPS proxy
		const cookieHdr = reg.buildCookieHeader(paired.token, {
			socket: { remoteAddress: '127.0.0.1', encrypted: false },
			headers: { 'x-forwarded-proto': 'https', host: 'lui.omni-project.com' }
		})
		assert.match(cookieHdr, /HttpOnly/)
		assert.match(cookieHdr, /SameSite=Strict/)
		assert.match(cookieHdr, /Secure/)

		// Follow-up request carrying cookie confirms device and unlocks access
		const confirmed = reg.authenticateRequest({
			socket: { remoteAddress: '127.0.0.1' },
			headers: {
				host: 'lui.omni-project.com',
				'x-forwarded-for': '203.0.113.42',
				cookie: `lattice_device=${encodeURIComponent(paired.token)}`
			}
		})
		assert.equal(confirmed.authenticated, true)
		assert.equal(confirmed.via, 'device')
		assert.equal(confirmed.device.label, 'MacBook Chrome')
		assert.equal(reg.isGated(), true)

		// 5. Brute-force protection: 5 wrong guesses voids active code immediately
		const minted2 = reg.startPairing()
		const wrong = minted2.code === '000000' ? '111111' : '000000'
		for (let i = 0; i < 5; i++) {
			assert.throws(
				() => reg.redeemPairingCode({ code: wrong, clientIp: '198.51.100.88' }),
				(err) => err?.status === 401
			)
		}
		// 6th attempt with the real code MUST fail because 5 wrong tries voided it
		assert.throws(
			() => reg.redeemPairingCode({ code: minted2.code, clientIp: '198.51.100.88' }),
			(err) => err?.status === 401
		)

		// Per-IP rate limit returns 429 with retryAfter
		for (let i = 0; i < 4; i++) {
			assert.throws(
				() => reg.redeemPairingCode({ code: wrong, clientIp: '198.51.100.88' }),
				(err) => err?.status === 401
			)
		}
		assert.throws(
			() => reg.redeemPairingCode({ code: wrong, clientIp: '198.51.100.88' }),
			(err) => err?.status === 429 && typeof err?.retryAfter === 'number' && err.retryAfter > 0
		)

		db.close()
	} finally {
		fs.rmSync(dir, { recursive: true, force: true })
	}
})

test('AccessGate source enforces no URL-path ?pair= redemption and unmounts shell while locked', () => {
	const latticeTs = fs.readFileSync(
		path.resolve(import.meta.dirname, '../src/lib/state/lattice.svelte.ts'),
		'utf8'
	)
	const pageSvelte = fs.readFileSync(
		path.resolve(import.meta.dirname, '../src/routes/+page.svelte'),
		'utf8'
	)
	const serverMjs = fs.readFileSync(path.resolve(import.meta.dirname, '../server.mjs'), 'utf8')

	// No takePairCodeFromUrl or pair_url anywhere
	assert.equal(latticeTs.includes('takePairCodeFromUrl'), false)
	assert.equal(serverMjs.includes('pair_url'), false)
	// Server rejects URL query params on /api/devices/pair and requires x-lattice-pair header
	assert.match(serverMjs, /Pairing codes must be submitted in the registration form/)
	assert.match(serverMjs, /x-lattice-pair/)
	// Frontend gates entire shell behind authChecked & !pairingRequired
	assert.match(pageSvelte, /\{#if !lattice\.authChecked\}/)
	assert.match(pageSvelte, /\{:else if lattice\.pairingRequired\}/)
	assert.match(pageSvelte, /<AccessGate \/>/)
})
