import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

import { assertSafeWebhookUrl, isPrivateOrBlockedIp } from '../alert-webhook.mjs'
import { createDeviceRegistry } from '../devices.mjs'
import { createFsDirectory } from '../fs-explorer.mjs'
import { extractZipArchiveSafe, extractZipArchiveSafeAsync, saveAttachment } from '../attachments.mjs'
import { sanitizeSeatKey, createDagStore } from '../dag-store.mjs'
import { createWatchStore } from '../watch-store.mjs'
import { createLatticeDb } from '../lattice-db.mjs'
import { matchMachine } from '../mesh.mjs'

function buildStoreZip(entries) {
	const locals = []
	const centrals = []
	let offset = 0
	for (const { name, content } of entries) {
		const nameBuf = Buffer.from(name, 'utf8')
		const dataBuf = Buffer.isBuffer(content) ? content : Buffer.from(content, 'utf8')
		const local = Buffer.alloc(30 + nameBuf.length + dataBuf.length)
		local.writeUInt32LE(0x04034b50, 0)
		local.writeUInt16LE(20, 4)
		local.writeUInt16LE(0, 8)
		local.writeUInt32LE(dataBuf.length, 18)
		local.writeUInt32LE(dataBuf.length, 22)
		local.writeUInt16LE(nameBuf.length, 26)
		nameBuf.copy(local, 30)
		dataBuf.copy(local, 30 + nameBuf.length)
		locals.push(local)

		const cd = Buffer.alloc(46 + nameBuf.length)
		cd.writeUInt32LE(0x02014b50, 0)
		cd.writeUInt16LE(20, 4)
		cd.writeUInt16LE(20, 6)
		cd.writeUInt16LE(0, 10)
		cd.writeUInt32LE(dataBuf.length, 20)
		cd.writeUInt32LE(dataBuf.length, 24)
		cd.writeUInt16LE(nameBuf.length, 28)
		cd.writeUInt32LE(offset, 42)
		nameBuf.copy(cd, 46)
		centrals.push(cd)
		offset += local.length
	}
	const cdBuf = Buffer.concat(centrals)
	const eocd = Buffer.alloc(22)
	eocd.writeUInt32LE(0x06054b50, 0)
	eocd.writeUInt16LE(entries.length, 8)
	eocd.writeUInt16LE(entries.length, 10)
	eocd.writeUInt32LE(cdBuf.length, 12)
	eocd.writeUInt32LE(offset, 16)
	return Buffer.concat([...locals, cdBuf, eocd])
}

test('security: alert-webhook blocks IPv4-mapped, IPv4-compatible, link-local, NAT64, 6to4, Teredo, and cloud IMDS SSRF', async () => {
	const blockedIps = [
		'127.0.0.1',
		'10.0.0.1',
		'169.254.169.254',
		'100.100.100.200',
		'::1',
		'::ffff:127.0.0.1',
		'::ffff:7f00:1',
		'::ffff:169.254.169.254',
		'::127.0.0.1',
		'::169.254.169.254',
		'fe80::1',
		'fe90::1',
		'fc00::1',
		'64:ff9b::127.0.0.1',
		'2002:7f00:0001::1',
		'2001:0000::1'
	]
	for (const ip of blockedIps) {
		assert.equal(isPrivateOrBlockedIp(ip), true, `expected ${ip} to be blocked`)
	}
	assert.equal(isPrivateOrBlockedIp('8.8.8.8'), false)
	assert.equal(isPrivateOrBlockedIp('2606:4700:4700::1111'), false)

	for (const badUrl of [
		'http://hooks.example.com/hook',
		'https://[::ffff:127.0.0.1]/hook',
		'https://[::127.0.0.1]/hook',
		'https://[fe90::1]/hook',
		'https://[64:ff9b::127.0.0.1]/hook',
		'https://user:pass@hooks.example.com/hook',
		'https://metadata.google.internal/computeMetadata/v1/'
	]) {
		await assert.rejects(
			() => assertSafeWebhookUrl(badUrl, { resolveDns: false }),
			/blocked|https|credentials|Invalid/i,
			`expected ${badUrl} to be rejected`
		)
	}
})

test('security: devices fail closed on non-loopback binds (allowOpenGate=false) and rate-limit per IP', () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-sec-dev-'))
	try {
		const db = createLatticeDb({ dbPath: path.join(tmpDir, 'lattice.db') })
		const reg = createDeviceRegistry({ db, allowOpenGate: false })
		const remoteReq = { socket: { remoteAddress: '203.0.113.5' }, headers: { host: '203.0.113.5:4173' } }
		const localReq = { socket: { remoteAddress: '127.0.0.1' }, headers: { host: '127.0.0.1:4173' } }
		assert.equal(reg.authenticateRequest(remoteReq).authenticated, false)
		assert.equal(reg.authenticateRequest(localReq).authenticated, true)
		assert.equal(reg.authenticateRequest(localReq).via, 'local')

		// Brute-force from IP A (10 failed attempts) rate-limits IP A (429) without locking out IP B
		reg.startPairing()
		for (let i = 0; i < 10; i++) {
			assert.throws(() => reg.redeemPairingCode({ code: '000000', clientIp: '198.51.100.10' }))
		}
		const freshPairing = reg.startPairing()
		assert.throws(
			() => reg.redeemPairingCode({ code: freshPairing.code, clientIp: '198.51.100.10' }),
			/Too many/i
		)
		const redeemed = reg.redeemPairingCode({ code: freshPairing.code, clientIp: '198.51.100.20', label: 'Phone' })
		assert.ok(redeemed.token)
		db.close()
	} finally {
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('security: fs-explorer createFsDirectory rejects traversal and attachments ZIP extractors block pre-existing symlinks', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-sec-fs-'))
	const outsideDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-sec-out-'))
	try {
		await assert.rejects(
			() => createFsDirectory({ dir: tmpDir, name: '../../escaped', recursive: true }),
			/invalid|path|traversal/i
		)

		// Pre-plant a symlink inside extract root and ensure both sync and async ZIP extractors reject it
		const zipPath = path.join(tmpDir, 'evil.zip')
		fs.writeFileSync(zipPath, buildStoreZip([{ name: 'sub/pwn.txt', content: 'escaped!' }]))

		const destSync = path.join(tmpDir, 'extract-sync')
		fs.mkdirSync(destSync, { recursive: true })
		fs.symlinkSync(outsideDir, path.join(destSync, 'sub'))
		assert.throws(() => extractZipArchiveSafe(zipPath, destSync), /symlink|zip_slip/i)
		assert.equal(fs.existsSync(path.join(outsideDir, 'pwn.txt')), false)

		const destAsync = path.join(tmpDir, 'extract-async')
		fs.mkdirSync(destAsync, { recursive: true })
		fs.symlinkSync(outsideDir, path.join(destAsync, 'sub'))
		await assert.rejects(() => extractZipArchiveSafeAsync(zipPath, destAsync), /symlink|zip_slip/i)
		assert.equal(fs.existsSync(path.join(outsideDir, 'pwn.txt')), false)

		// Invalid MIME token is rejected cleanly (never leaks control/quote chars into Content-Type)
		const safeAtt = saveAttachment({
			cwd: tmpDir,
			contentType: 'text/plain\r\nX-Evil: 1',
			dataBuffer: Buffer.from('hello world'),
			name: 'note.txt'
		})
		assert.equal(safeAtt.mime.includes('\r'), false)
		assert.equal(safeAtt.mime.includes('\n'), false)
	} finally {
		fs.rmSync(tmpDir, { recursive: true, force: true })
		fs.rmSync(outsideDir, { recursive: true, force: true })
	}
})

test('security: watch-store rejects path traversal IDs and ReDoS stop_on_regex', () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-sec-watch-'))
	try {
		const store = createWatchStore({ dataDir: tmpDir })
		assert.throws(() => store.readLogs('../../etc/passwd'), /invalid watch id/i)
		assert.throws(
			() =>
				store.startWatch({
					pane: { seat_id: 'pane-1', target: 'pane-1', is_agent: true },
					message: 'check',
					every_secs: 30,
					stop_on_regex: '(a+)+$'
				}),
			/unsafe|complex|nested|redos/i
		)
	} finally {
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('security: dag-store sanitizeSeatKey strips leading dots and snapshotMap has null prototype; mesh ignores spoofed code', () => {
	assert.equal(sanitizeSeatKey('..'), '')
	assert.equal(sanitizeSeatKey('...evil'), 'evil')
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-sec-dag-'))
	try {
		const dag = createDagStore({ dir: path.join(tmpDir, 'dags'), templatesDir: path.join(tmpDir, 'tpls') })
		assert.equal(Object.getPrototypeOf(dag.snapshotMap()), null)
	} finally {
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}

	// Mesh routing ignores spoofed remote `code` and computes deterministic code from machine_id
	const hit = matchMachine('m9999', {
		self: { machine_id: 'self-host', name: 'self', code: 'm1111' },
		tunnels: [
			{
				id: 't1',
				label: 'remote-a',
				identity: { machine_id: 'real-remote-a', name: 'remote-a', code: 'm9999' }
			}
		],
		peers: []
	})
	assert.equal(hit, null, 'spoofed remote code must not match')
})
