import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
	buildUpdateNotices,
	compareSemver,
	createUpdatesService,
	detectJustUpdated,
	evaluateWebUpdateSafety,
	normalizeGitHubRepo,
	parseCliVersion,
	parseSemver,
	pickLatestSemverTag,
	validateTarEntries,
	verifySha256Content
} from '../updates-service.mjs'
import crypto from 'node:crypto'

test('semver parsing, comparison, CLI version, GitHub slug, and tag picking', () => {
	assert.deepEqual(parseSemver('v1.2.3'), { major: 1, minor: 2, patch: 3, prerelease: '' })
	assert.equal(compareSemver('0.2.0', '0.1.9') > 0, true)
	assert.equal(compareSemver('0.1.0', '0.1.0'), 0)
	assert.equal(compareSemver('0.2.0-rc.1', '0.2.0') < 0, true)

	assert.deepEqual(parseCliVersion('lattice 0.3.1 (deadbee)'), {
		version: '0.3.1',
		revision: 'deadbee',
		raw: 'lattice 0.3.1 (deadbee)'
	})
	assert.equal(normalizeGitHubRepo('https://github.com/jncoppeta/lattice.git'), 'jncoppeta/lattice')
	assert.equal(normalizeGitHubRepo('git@github.com:jncoppeta/lattice.git'), 'jncoppeta/lattice')

	const tags = [
		'1111111111111111111111111111111111111111\trefs/tags/v0.1.0',
		'2222222222222222222222222222222222222222\trefs/tags/v0.3.2',
		'3333333333333333333333333333333333333333\trefs/tags/v0.3.2^{}',
		'4444444444444444444444444444444444444444\trefs/tags/v0.2.9'
	].join('\n')
	assert.equal(pickLatestSemverTag(tags), '0.3.2')
})

test('evaluateWebUpdateSafety enforces Ovis clean main-branch invariants', () => {
	assert.deepEqual(evaluateWebUpdateSafety({ isGitRepo: true, branch: 'main', dirty: false }), {
		canAutoUpdate: true,
		blockedReason: null
	})
	const dirty = evaluateWebUpdateSafety({ isGitRepo: true, branch: 'main', dirty: true })
	assert.equal(dirty.canAutoUpdate, false)
	assert.match(dirty.blockedReason || '', /uncommitted changes/i)

	const nonMain = evaluateWebUpdateSafety({ isGitRepo: true, branch: 'feat/test', dirty: false })
	assert.equal(nonMain.canAutoUpdate, false)
	assert.match(nonMain.blockedReason || '', /main branch/i)

	const nonGit = evaluateWebUpdateSafety({ isGitRepo: false, branch: null, dirty: false })
	assert.equal(nonGit.canAutoUpdate, false)
})

test('detectJustUpdated and buildUpdateNotices track unread and ack state', () => {
	const notices = detectJustUpdated(
		{ lastWebVersion: '0.1.0', lastWebRevision: 'aaaa111', lastCliVersion: '0.1.0' },
		{ version: '0.1.0', revision: 'bbbb222' },
		{ version: '0.2.0', revision: null },
		'2026-12-19T20:00:00Z'
	)
	assert.equal(notices.length, 2)
	assert.match(notices[0].title, /Lattice Web UI was updated/)
	assert.match(notices[1].title, /Lattice CLI was updated/)

	const built = buildUpdateNotices({
		web: {
			currentVersion: '0.1.0',
			latestVersion: '0.1.0',
			latestRevision: 'cccc333',
			updateAvailable: true,
			canAutoUpdate: true,
			checkedAt: '2026-12-19T20:00:00Z'
		},
		cli: {
			currentVersion: '0.2.0',
			latestVersion: '0.2.0',
			updateAvailable: false
		},
		recentNotices: notices,
		ackedKeys: [notices[0].key]
	})
	// Acknowledged notices are removed from the visible queue
	assert.equal(built.length, 2)
	assert.equal(built[0].kind, 'update_available')
	assert.equal(built[0].unread, true)
	assert.equal(built.find((n) => n.key === notices[0].key), undefined)
	assert.equal(built.find((n) => n.key === notices[1].key)?.unread, true)

	// Duplicate persisted notices with different mtime keys but identical component+title collapse to one
	const deduped = buildUpdateNotices({
		web: { currentVersion: '0.1.0', latestVersion: '0.1.0', updateAvailable: false },
		cli: { currentVersion: '0.1.0', latestVersion: '0.1.0', updateAvailable: false },
		recentNotices: [
			{ key: 'just_updated:cli:0.1.0:100', kind: 'just_updated', component: 'cli', title: 'Lattice CLI was updated to v0.1.0', detail: 'Updated from v0.1.0.' },
			{ key: 'just_updated:cli:0.1.0:200', kind: 'just_updated', component: 'cli', title: 'Lattice CLI was updated to v0.1.0', detail: 'Updated from v0.1.0.' },
			{ key: 'just_updated:cli:0.1.0:300', kind: 'just_updated', component: 'cli', title: 'Lattice CLI was updated to v0.1.0', detail: 'Updated from v0.1.0.' }
		],
		ackedKeys: []
	})
	assert.equal(deduped.length, 1)
})

test('createUpdatesService detects behind/ahead commits, blocks dirty install, and runs clean auto-update', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-updates-test-'))
	const webDir = path.join(tmpDir, 'web')
	fs.mkdirSync(webDir, { recursive: true })
	fs.writeFileSync(path.join(webDir, 'package.json'), JSON.stringify({ version: '0.1.0' }))
	const stateFile = path.join(tmpDir, 'update-state.json')

	let dirty = true
	let headSha = '1111111111111111111111111111111111111111'
	let remoteMainSha = '2222222222222222222222222222222222222222'
	let remoteIsAncestor = false
	let restarted = false
	const ran = []

	const execCmd = async (cmd, args) => {
		ran.push(`${cmd} ${args.join(' ')}`)
		if (cmd === 'git' && args[0] === 'rev-parse') return { stdout: `${headSha}\n`, stderr: '' }
		if (cmd === 'git' && args[0] === 'branch') return { stdout: 'main\n', stderr: '' }
		if (cmd === 'git' && args[0] === 'status') return { stdout: dirty ? ' M foo.ts\n' : '', stderr: '' }
		if (cmd === 'git' && args[0] === 'remote') {
			return { stdout: 'https://github.com/jncoppeta/lattice.git\n', stderr: '' }
		}
		if (cmd === 'git' && args[0] === 'ls-remote' && args[1] === 'origin') {
			return { stdout: `${remoteMainSha}\trefs/heads/main\n`, stderr: '' }
		}
		if (cmd === 'git' && args[0] === 'ls-remote' && args[1] === '--tags') {
			return { stdout: '', stderr: '' }
		}
		if (cmd === 'git' && args[0] === 'merge-base') {
			if (remoteIsAncestor) return { stdout: '', stderr: '' }
			throw new Error('not ancestor')
		}
		if (cmd === 'git' && args[0] === 'pull') {
			headSha = remoteMainSha
			return { stdout: 'Fast-forward\n', stderr: '' }
		}
		if (cmd === 'git' && args[0] === 'diff') return { stdout: '', stderr: '' }
		if (cmd === 'npm' && args[0] === 'run' && args[1] === 'build') return { stdout: 'built\n', stderr: '' }
		if (cmd === 'lattice' && args[0] === '--version') return { stdout: 'lattice 0.1.0\n', stderr: '' }
		throw new Error(`unexpected cmd: ${cmd} ${args.join(' ')}`)
	}

	const svc = createUpdatesService({
		stateFile,
		repoDir: tmpDir,
		webDir,
		resolveCliBinary: () => 'lattice',
		dispatchRpc: async () => {
			throw new Error('Method not found: system.update.status')
		},
		execCmd,
		onRestart: () => {
			restarted = true
		}
	})

	// 1. Dirty repo sees update available, but blocks auto-install with 409
	const snap1 = await svc.check({ force: true })
	assert.equal(snap1.web.updateAvailable, true)
	assert.equal(snap1.web.canAutoUpdate, false)
	assert.equal(snap1.unreadCount, 1)

	const blockedRes = await svc.install({ target: 'web' })
	assert.equal(blockedRes.ok, false)
	assert.equal(blockedRes.status, 409)

	// 2. Ack clears unread count AND removes messages from queue
	const acked = svc.ack({})
	assert.equal(acked.unreadCount, 0)
	assert.equal(acked.notices.length, 0)

	// 3. Unpushed local commits ahead of origin/main should NOT falsely claim updateAvailable
	remoteIsAncestor = true
	const aheadSnap = await svc.check({ force: true })
	assert.equal(aheadSnap.web.updateAvailable, false)

	// 4. Clean main behind origin/main succeeds through pull -> build -> restart
	remoteIsAncestor = false
	dirty = false
	const okRes = await svc.install({ target: 'web' })
	assert.equal(okRes.ok, true)
	assert.equal(okRes.status, 202)
	await new Promise((r) => setTimeout(r, 30))
	assert.equal(restarted, true)
	assert.ok(ran.some((c) => c === 'git pull --ff-only origin main'))
	assert.ok(ran.some((c) => c === 'npm run build'))

	// 5. Next boot detects new revision and surfaces "just updated" unread notice
	const snapAfter = await svc.check({ force: true })
	assert.equal(snapAfter.web.updateAvailable, false)
	assert.ok(snapAfter.notices.some((n) => n.kind === 'just_updated' && n.component === 'web' && n.unread))

	fs.rmSync(tmpDir, { recursive: true, force: true })
})

test('createUpdatesService integrates daemon system.update.* RPCs when supported', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-updates-cli-rpc-'))
	const webDir = path.join(tmpDir, 'web')
	fs.mkdirSync(webDir, { recursive: true })
	fs.writeFileSync(path.join(webDir, 'package.json'), JSON.stringify({ version: '0.1.0' }))

	let installedViaRpc = false
	const svc = createUpdatesService({
		stateFile: path.join(tmpDir, 'update-state.json'),
		repoDir: tmpDir,
		webDir,
		execCmd: async (cmd, args) => {
			if (cmd === 'lattice' && args[0] === '--version') return { stdout: 'lattice 0.1.0\n', stderr: '' }
			throw new Error('not a git repo')
		},
		dispatchRpc: async (method) => {
			if (method === 'system.update.check' || method === 'system.update.status') {
				return {
					current_version: '0.1.0',
					latest_version: '0.2.0',
					current_revision: '01a980a',
					latest_revision: '9999999',
					available: true,
					phase: 'update_available',
					source: 'github_release',
					release_url: 'https://github.com/jncoppeta/lattice/releases/tag/v0.2.0',
					rollback_available: false
				}
			}
			if (method === 'system.update.install') {
				installedViaRpc = true
				return { ok: true, upgraded_to: '0.2.0' }
			}
			throw new Error(`unexpected rpc ${method}`)
		}
	})

	const snap = await svc.check({ force: true })
	assert.equal(snap.cli.updateAvailable, true)
	assert.equal(snap.cli.latestVersion, '0.2.0')
	assert.equal(snap.cli.canAutoUpdate, true)
	assert.equal(snap.cli.rpcSupported, true)

	const res = await svc.install({ target: 'cli' })
	assert.equal(res.ok, true)
	assert.equal(installedViaRpc, true)

	fs.rmSync(tmpDir, { recursive: true, force: true })
})

test('createUpdatesService fans out CLI upgrades across linked machines and respects system_remote_upgrade policy', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-updates-fleet-'))
	const webDir = path.join(tmpDir, 'web')
	fs.mkdirSync(webDir, { recursive: true })
	fs.writeFileSync(path.join(webDir, 'package.json'), JSON.stringify({ version: '0.2.8' }))

	const remoteCalls = []
	const svc = createUpdatesService({
		stateFile: path.join(tmpDir, 'update-state.json'),
		repoDir: tmpDir,
		webDir,
		execCmd: async (cmd, args) => {
			if (cmd === 'lattice' && args[0] === '--version') return { stdout: 'lattice 0.2.7\n', stderr: '' }
			throw new Error('not a git repo')
		},
		dispatchRpc: async (method) => {
			if (method === 'system.update.check' || method === 'system.update.status') {
				return { current_version: '0.2.7', latest_version: '0.2.8', available: true }
			}
			if (method === 'system.update.install') {
				return { ok: true, phase: 'installed' }
			}
			throw new Error(`unexpected local rpc ${method}`)
		},
		listLinkedMachines: () => [
			{ id: 'tc1', name: 'laptop-outdated', online: true },
			{ id: 'tc2', name: 'server-locked', online: true },
			{ id: 'tc3', name: 'mac-uptodate', online: true }
		],
		dispatchMachineRpc: async (machineId, method) => {
			remoteCalls.push(`${machineId}:${method}`)
			if (machineId === 'tc2') {
				const err = new Error('Remote CLI upgrades are disabled (system_remote_upgrade=off)')
				err.policy_key = 'system_remote_upgrade'
				throw err
			}
			if (machineId === 'tc3') {
				if (method === 'system.update.check' || method === 'system.update.status') {
					return { current_version: '0.2.8', latest_version: '0.2.8', available: false }
				}
				throw new Error('up-to-date machine tc3 must NOT receive system.update.install!')
			}
			if (method === 'system.update.check' || method === 'system.update.status') {
				return { current_version: '0.2.7', latest_version: '0.2.8', available: true }
			}
			if (method === 'system.update.install') {
				return { ok: true, phase: 'installed' }
			}
			throw new Error(`unexpected remote rpc ${machineId}:${method}`)
		}
	})

	const snap = await svc.check({ force: true })
	assert.equal(snap.cli.fleetUpdateAvailable, true)
	assert.equal(snap.cli.updatableMachineCount, 2)
	assert.equal(snap.cli.linkedMachines.length, 3)
	assert.equal(snap.cli.linkedMachines[0].status, 'available')
	assert.equal(snap.cli.linkedMachines[1].blockedByPolicy, true)
	assert.equal(snap.cli.linkedMachines[1].status, 'blocked_by_policy')
	assert.equal(snap.cli.linkedMachines[2].status, 'up_to_date')

	const res = await svc.install({ target: 'cli' })
	assert.equal(res.ok, true)
	assert.ok(remoteCalls.includes('tc1:system.update.install'))
	assert.ok(!remoteCalls.includes('tc2:system.update.install'), 'policy-blocked tc2 must not receive install')
	assert.ok(!remoteCalls.includes('tc3:system.update.install'), 'already-up-to-date tc3 must not receive install')
	assert.equal(res.machineResults.find((m) => m.id === 'tc1')?.status, 'updated')
	assert.equal(res.machineResults.find((m) => m.id === 'tc2')?.status, 'blocked_by_policy')
	assert.match(res.install.message || '', /1 linked updated/)
	assert.match(res.install.message || '', /1 skipped by policy/)

	fs.rmSync(tmpDir, { recursive: true, force: true })
})

test('verifySha256Content and validateTarEntries enforce strict integrity and path safety', () => {
	const buf = Buffer.from('lattice-web-archive-payload')
	const digest = crypto.createHash('sha256').update(buf).digest('hex')
	const verified = verifySha256Content(buf, `${digest}  lattice-web-v0.2.12.tar.gz\n`, 'lattice-web-v0.2.12.tar.gz')
	assert.equal(verified.actual, digest)

	assert.throws(
		() => verifySha256Content(buf, `${'0'.repeat(64)}  lattice-web-v0.2.12.tar.gz\n`, 'lattice-web-v0.2.12.tar.gz'),
		/SHA-256 mismatch/
	)
	assert.throws(() => verifySha256Content(buf, 'not-a-hash'), /valid SHA-256/)

	assert.deepEqual(validateTarEntries('package.json\nbuild/handler.js\nserver.mjs\n'), [
		'package.json',
		'build/handler.js',
		'server.mjs'
	])
	assert.throws(() => validateTarEntries('/etc/passwd\n'), /absolute path/i)
	assert.throws(() => validateTarEntries('build/../../evil.mjs\n'), /path traversal/i)
	assert.throws(() => validateTarEntries(''), /empty/i)
})

test('evaluateWebUpdateSafety allows packaged release bundles and non-web-dirty repos; strategy=rebuild works when web/ is dirty', async () => {
	assert.deepEqual(
		evaluateWebUpdateSafety({ isGitRepo: false, branch: null, dirty: false, hasReleaseAsset: true }),
		{ canAutoUpdate: true, blockedReason: null }
	)
	assert.deepEqual(
		evaluateWebUpdateSafety({ isGitRepo: true, branch: 'main', dirty: true, webDirty: false }),
		{ canAutoUpdate: true, blockedReason: null }
	)

	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-updates-rebuild-'))
	const webDir = path.join(tmpDir, 'web')
	fs.mkdirSync(webDir, { recursive: true })
	fs.writeFileSync(path.join(webDir, 'package.json'), JSON.stringify({ version: '0.2.11' }))

	let rebuilt = false
	let restarted = false
	const svc = createUpdatesService({
		stateFile: path.join(tmpDir, 'update-state.json'),
		repoDir: tmpDir,
		webDir,
		execCmd: async (cmd, args) => {
			if (cmd === 'git' && args[0] === 'rev-parse') return { stdout: `${'a'.repeat(40)}\n`, stderr: '' }
			if (cmd === 'git' && args[0] === 'branch') return { stdout: 'main\n', stderr: '' }
			if (cmd === 'git' && args[0] === 'status') return { stdout: ' M web/server.mjs\n', stderr: '' }
			if (cmd === 'git' && args[0] === 'remote') return { stdout: 'https://github.com/jncoppeta/lattice.git\n', stderr: '' }
			if (cmd === 'git' && args[0] === 'ls-remote') return { stdout: '', stderr: '' }
			if (cmd === 'npm' && args[0] === 'run' && args[1] === 'build') {
				rebuilt = true
				return { stdout: 'ok', stderr: '' }
			}
			if (cmd === 'lattice') return { stdout: 'lattice 0.2.12\n', stderr: '' }
			throw new Error(`unexpected ${cmd} ${args.join(' ')}`)
		},
		onRestart: () => {
			restarted = true
		}
	})

	const snap = await svc.check({ force: true })
	assert.equal(snap.web.canAutoUpdate, false)
	assert.equal(snap.web.canRebuildLocal, true)
	assert.equal(snap.web.updateMethod, 'rebuild')

	const res = await svc.install({ target: 'web', strategy: 'rebuild' })
	assert.equal(res.ok, true)
	assert.equal(res.status, 202)
	await new Promise((r) => setTimeout(r, 30))
	assert.equal(rebuilt, true)
	assert.equal(restarted, true)

	fs.rmSync(tmpDir, { recursive: true, force: true })
})
