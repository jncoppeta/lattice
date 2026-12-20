import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createLatticeDb } from '../lattice-db.mjs'
import { createDeviceRegistry } from '../devices.mjs'

test('lattice-db persists registered devices and isolates per-device settings in SQLite without cross-user overwrites', () => {
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-db-test-'))
	const dbPath = path.join(dir, 'lattice.db')
	try {
		const db1 = createLatticeDb({ dbPath })
		const info = db1.getInfo()
		assert.ok(['node:sqlite', 'bun:sqlite'].includes(info.engine), `unexpected sqlite engine: ${info.engine}`)
		assert.equal(info.dependencies, 0)
		assert.match(info.sqlite_version, /^\d+\.\d+\.\d+/)

		const reg1 = createDeviceRegistry({ db: db1, filePath: null })

		// Register Browser A (Chrome on Laptop) via 6-digit pairing code
		const codeA = reg1.startPairing()
		const browserA = reg1.redeemPairingCode({
			code: codeA.code,
			label: 'Chrome (Laptop)',
			userAgent: 'Mozilla/5.0 Chrome/135.0',
			confirmImmediately: true
		})

		// Register Browser B (Chrome on Desktop) via 6-digit pairing code
		const codeB = reg1.startPairing()
		const browserB = reg1.redeemPairingCode({
			code: codeB.code,
			label: 'Chrome (Desktop)',
			userAgent: 'Mozilla/5.0 Chrome/135.0',
			confirmImmediately: true
		})

		// Save distinct settings for A and B
		const savedA = db1.saveDeviceSettings(browserA.device.id, {
			themeMode: 'light',
			lightTheme: 'catppuccin-latte',
			terminalFontSize: 16
		})
		assert.equal(savedA.revision, 1)

		const savedB = db1.saveDeviceSettings(browserB.device.id, {
			themeMode: 'dark',
			darkTheme: 'tokyo-night',
			terminalFontSize: 12
		})
		assert.equal(savedB.revision, 1)

		// Updating B does NOT touch A
		const savedB2 = db1.saveDeviceSettings(browserB.device.id, { density: 'compact' })
		assert.equal(savedB2.revision, 2)
		assert.equal(savedB2.settings.darkTheme, 'tokyo-night')
		assert.equal(savedB2.settings.density, 'compact')

		const checkA = db1.getDeviceSettings(browserA.device.id)
		assert.equal(checkA.settings.themeMode, 'light')
		assert.equal(checkA.settings.lightTheme, 'catppuccin-latte')
		assert.equal(checkA.settings.terminalFontSize, 16)
		assert.equal(checkA.settings.density, undefined)

		db1.close()

		// Re-open DB from disk (simulating server restart): both devices and their isolated settings survive!
		const db2 = createLatticeDb({ dbPath })
		const reg2 = createDeviceRegistry({ db: db2, filePath: null })
		assert.equal(reg2.listDevices().devices.length, 2)
		assert.equal(db2.getDeviceSettings(browserA.device.id).settings.lightTheme, 'catppuccin-latte')
		assert.equal(db2.getDeviceSettings(browserB.device.id).settings.darkTheme, 'tokyo-night')
		db2.close()
	} finally {
		fs.rmSync(dir, { recursive: true, force: true })
	}
})

test('revoking a registered browser forces 6-digit re-registration on return (both remote and loopback)', () => {
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-revoke-test-'))
	const dbPath = path.join(dir, 'lattice.db')
	try {
		const db = createLatticeDb({ dbPath })
		const reg = createDeviceRegistry({ db, filePath: null })

		// Enroll browser locally via enrollLocalBrowser
		const enrolled = reg.enrollLocalBrowser({ label: 'Chrome Desktop', userAgent: 'Chrome/135' })
		db.saveDeviceSettings(enrolled.device.id, { themeMode: 'light' })

		// Authenticated while registered
		const okLoopback = reg.authenticateRequest({
			socket: { remoteAddress: '127.0.0.1' },
			headers: { host: '127.0.0.1:3478', cookie: `lattice_device=${enrolled.token}` }
		})
		assert.equal(okLoopback.authenticated, true)
		assert.equal(okLoopback.via, 'device')
		assert.equal(okLoopback.device.id, enrolled.device.id)

		// Remove browser from registered list
		assert.equal(reg.revokeDevice(enrolled.device.id), true)
		// Device settings for revoked device are cleaned up
		assert.deepEqual(db.getDeviceSettings(enrolled.device.id).settings, {})

		// Navigating back with the revoked cookie on LOOPBACK must still ask for a 6-digit code!
		const revokedLoopback = reg.authenticateRequest({
			socket: { remoteAddress: '127.0.0.1' },
			headers: { host: '127.0.0.1:3478', cookie: `lattice_device=${enrolled.token}` }
		})
		assert.equal(revokedLoopback.authenticated, false)
		assert.equal(revokedLoopback.pairing_required, true)
		assert.equal(revokedLoopback.revoked, true)

		// Navigating back with the revoked cookie on REMOTE must also ask for a 6-digit code!
		const revokedRemote = reg.authenticateRequest({
			socket: { remoteAddress: '198.51.100.42' },
			headers: { host: 'lattice.example.test', cookie: `lattice_device=${enrolled.token}` }
		})
		assert.equal(revokedRemote.authenticated, false)
		assert.equal(revokedRemote.pairing_required, true)
		assert.equal(revokedRemote.revoked, true)

		// Unenrolled fresh loopback admin (no revoked cookie) can still mint a new pairing code
		const adminLoopback = reg.authenticateRequest({
			socket: { remoteAddress: '127.0.0.1' },
			headers: { host: '127.0.0.1:3478' }
		})
		assert.equal(adminLoopback.authenticated, true)
		assert.equal(adminLoopback.via, 'local')

		// Re-registering with a fresh 6-digit code restores access with a brand-new token
		const code = reg.startPairing()
		const reEnrolled = reg.redeemPairingCode({
			code: code.code,
			label: 'Chrome Desktop Re-enrolled',
			confirmImmediately: true
		})
		const okAgain = reg.authenticateRequest({
			socket: { remoteAddress: '127.0.0.1' },
			headers: { host: '127.0.0.1:3478', cookie: `lattice_device=${reEnrolled.token}` }
		})
		assert.equal(okAgain.authenticated, true)
		assert.equal(okAgain.device.id, reEnrolled.device.id)
		db.close()
	} finally {
		fs.rmSync(dir, { recursive: true, force: true })
	}
})

test('migrateLegacyDevicesJson imports existing devices.json cleanly into SQLite once', () => {
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-migrate-test-'))
	const legacyPath = path.join(dir, 'devices.json')
	const dbPath = path.join(dir, 'lattice.db')
	try {
		fs.writeFileSync(
			legacyPath,
			JSON.stringify({
				gate_closed_at: '2026-12-19T00:00:00.000Z',
				devices: [
					{
						id: 'abcd1234',
						label: 'Legacy Phone',
						kind: 'phone',
						color: '#34d399',
						token_hash: 'a'.repeat(64),
						created_at: '2026-12-19T00:00:00.000Z',
						last_seen_at: '2026-12-19T01:00:00.000Z'
					}
				]
			})
		)
		const db = createLatticeDb({ dbPath })
		const res = db.migrateLegacyDevicesJson(legacyPath)
		assert.equal(res.migrated, 1)
		assert.equal(db.getMeta('gate_closed_at'), '2026-12-19T00:00:00.000Z')
		assert.equal(db.listDevices().length, 1)
		assert.equal(db.listDevices()[0].label, 'Legacy Phone')
		// Idempotent second call
		assert.equal(db.migrateLegacyDevicesJson(legacyPath).migrated, 0)
		db.close()
	} finally {
		fs.rmSync(dir, { recursive: true, force: true })
	}
})
