import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'

import {
	classifyProcessCommand,
	parseDarwinLsofCwdOutput,
	parseDarwinPsOutput
} from '../harness-detect.mjs'
import {
	ensureSafeUnixRuntimeDir,
	isUnixSocketPathTooLong,
	maxUnixSocketPathBytes
} from '../pty-raw.mjs'
import { parseDarwinPsComm } from '../secret-prompt-store.mjs'
import { withMacOsPathEnv } from '../tailcat-host.mjs'
import { macAliasPaths } from '../fs-explorer.mjs'
import { detectDocumentMime, extractZipArchiveSafeAsync } from '../attachments.mjs'
import { buildStoreZipBytes } from '../src/lib/terminal/zip-bundle.ts'
import {
	formatPlatformShortcut,
	isMacPlatform,
	isSafariBrowser,
	pickPreferredClipboardImageType,
	shouldCopyTerminalSelection
} from '../src/lib/platform.ts'
import {
	MESH_POLICY_CATALOG,
	MESH_POLICY_CATEGORIES,
	MeshPolicyError,
	createPolicyAwareHttpError,
	extractPolicyKey,
	formatPolicyBlockedMessage,
	isMeshPolicyError,
	resolveFilePolicySummary
} from '../src/lib/mesh-policy.ts'

test('macOS ps parser parses BSD ps rows, login shells, Homebrew harnesses, and zombies', () => {
	const sample = [
		'  100    1  100   -1 501 Ss   ??      /opt/homebrew/bin/lattice /opt/homebrew/bin/lattice daemon start --tui-only',
		'  201  100  201  205 501 Ss   ttys003 -zsh -zsh',
		'  205  201  205  205 501 S+   ttys003 /opt/homebrew/bin/node /opt/homebrew/bin/claude --model haiku',
		'  206  100  206  206 501 Z+   ttys004 /bin/bash /bin/bash'
	].join('\n')

	const parsed = parseDarwinPsOutput(sample)
	assert.equal(parsed.list.length, 4)

	const daemon = parsed.byPid.get(100)
	assert.equal(daemon.comm, 'lattice')
	assert.equal(daemon.ttyNr, 0)
	assert.equal(daemon.uid, 501)
	assert.deepEqual(parsed.childrenByPpid.get(100), [201, 206])

	const shell = parsed.byPid.get(201)
	assert.equal(shell.comm, 'zsh')
	assert.equal(classifyProcessCommand(shell.comm, shell.cmdline), 'sh')
	assert.equal(shell.tpgid, 205)
	assert.ok(shell.ttyNr > 0)

	const claude = parsed.byPid.get(205)
	assert.equal(claude.ttyNr, shell.ttyNr)
	assert.equal(classifyProcessCommand(claude.comm, claude.cmdline), 'claude')

	const zombie = parsed.byPid.get(206)
	assert.equal(zombie.state, 'Z')
})

test('macOS lsof CWD parser and ps comm parser extract clean values', () => {
	const lsofOut = 'p205\nfcwd\nn/Users/alice/projects/lattice\n'
	assert.equal(parseDarwinLsofCwdOutput(lsofOut), '/Users/alice/projects/lattice')
	assert.equal(parseDarwinLsofCwdOutput('p205\nfcwd\n'), '')

	assert.equal(parseDarwinPsComm('/opt/homebrew/bin/pogo\n'), 'pogo')
	assert.equal(parseDarwinPsComm('-zsh\n'), 'zsh')
	assert.equal(parseDarwinPsComm('   '), null)
})

test('macOS 104-byte Unix socket sun_path guard compacts oversized runtime dirs deterministically', () => {
	assert.equal(maxUnixSocketPathBytes('darwin'), 103)
	assert.equal(maxUnixSocketPathBytes('linux'), 107)

	const shortDir = '/Users/alice/.local/state/lattice/run'
	assert.equal(isUnixSocketPathTooLong(path.join(shortDir, 'control.sock'), 'darwin'), false)
	assert.equal(ensureSafeUnixRuntimeDir(shortDir, { platform: 'darwin', uid: 501 }), shortDir)

	const longMacDir =
		'/var/folders/ab/cdefghijklmnopqrstuvwxyz0123456789/T/lattice-sessions/very-long-session-name-here/run'
	assert.equal(isUnixSocketPathTooLong(path.join(longMacDir, 'control.sock'), 'darwin'), true)
	const safe = ensureSafeUnixRuntimeDir(longMacDir, {
		platform: 'darwin',
		uid: 501,
		sessionName: 'very-long-session-name-here'
	})
	assert.ok(safe.startsWith('/tmp/lt-501-'))
	assert.equal(isUnixSocketPathTooLong(path.join(safe, 'control.sock'), 'darwin'), false)
	// Deterministic across repeated calls
	assert.equal(
		ensureSafeUnixRuntimeDir(longMacDir, {
			platform: 'darwin',
			uid: 501,
			sessionName: 'very-long-session-name-here'
		}),
		safe
	)
})

test('withMacOsPathEnv augments minimal launchd PATH on darwin and leaves linux untouched', () => {
	const minimal = { PATH: '/usr/bin:/bin' }
	const darwinEnv = withMacOsPathEnv(minimal, { home: '/Users/alice', platform: 'darwin' })
	assert.ok(darwinEnv.PATH.includes('/opt/homebrew/bin'))
	assert.ok(darwinEnv.PATH.includes('/usr/local/bin'))
	assert.ok(darwinEnv.PATH.includes('/Users/alice/.local/bin'))

	const linuxEnv = withMacOsPathEnv(minimal, { home: '/home/alice', platform: 'linux' })
	assert.equal(linuxEnv, minimal)
})

test('macAliasPaths maps /tmp <-> /private/tmp and /var <-> /private/var cleanly', () => {
	assert.ok(macAliasPaths('/tmp/foo').includes('/private/tmp/foo'))
	assert.ok(macAliasPaths('/private/tmp/foo').includes('/tmp/foo'))
	assert.ok(macAliasPaths('/var/folders/x').includes('/private/var/folders/x'))
	assert.ok(macAliasPaths('/private/var/folders/x').includes('/var/folders/x'))
})

test('detectDocumentMime recognizes macOS TIFF magic bytes and ZIP extraction skips .DS_Store & ._ AppleDouble', async () => {
	assert.equal(detectDocumentMime(Buffer.from([0x49, 0x49, 0x2a, 0x00, 0x08, 0x00, 0x00, 0x00])), 'image/tiff')
	assert.equal(detectDocumentMime(Buffer.from([0x4d, 0x4d, 0x00, 0x2a, 0x00, 0x00, 0x00, 0x08])), 'image/tiff')

	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-mac-zip-'))
	try {
		const zipBytes = buildStoreZipBytes([
			{ path: 'docs/hello.txt', bytes: Buffer.from('hello macOS') },
			{ path: 'docs/.DS_Store', bytes: Buffer.from('junk') },
			{ path: 'docs/._hello.txt', bytes: Buffer.from('appledouble') },
			{ path: '__MACOSX/docs/._hello.txt', bytes: Buffer.from('appledouble') }
		])
		const zipPath = path.join(tmpDir, 'bundle.zip')
		const outDir = path.join(tmpDir, 'out')
		fs.writeFileSync(zipPath, zipBytes)

		const res = await extractZipArchiveSafeAsync(zipPath, outDir, { writeManifest: false })
		assert.equal(res.file_count, 1)
		assert.equal(res.files[0].rel_path, 'docs/hello.txt')
		assert.equal(fs.existsSync(path.join(outDir, 'docs/.DS_Store')), false)
		assert.equal(fs.existsSync(path.join(outDir, 'docs/._hello.txt')), false)
	} finally {
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('macOS & Safari frontend platform helpers handle Cmd/Ctrl copy-vs-SIGINT and clipboard MIME priority', () => {
	const macNav = { platform: 'MacIntel', userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 14_5) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Safari/605.1.15' }
	const linuxChromeNav = { platform: 'Linux x86_64', userAgent: 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/130.0.0.0 Safari/537.36' }

	assert.equal(isMacPlatform(macNav), true)
	assert.equal(isSafariBrowser(macNav), true)
	assert.equal(isMacPlatform(linuxChromeNav), false)
	assert.equal(isSafariBrowser(linuxChromeNav), false)

	assert.equal(formatPlatformShortcut('Mod+Shift+V', macNav), '⌘⇧V')
	assert.equal(formatPlatformShortcut('Mod+L', macNav), '⌘L')
	assert.equal(formatPlatformShortcut('Mod+Shift+V', linuxChromeNav), 'Ctrl+Shift+V')

	// On macOS, bare Ctrl+C MUST NOT copy selection (must pass SIGINT to PTY!)
	const bareCtrlC = { key: 'c', ctrlKey: true, shiftKey: false, altKey: false, metaKey: false }
	const cmdC = { key: 'c', ctrlKey: false, shiftKey: false, altKey: false, metaKey: true }
	const ctrlShiftC = { key: 'c', ctrlKey: true, shiftKey: true, altKey: false, metaKey: false }

	assert.equal(shouldCopyTerminalSelection(bareCtrlC, true, true), false)
	assert.equal(shouldCopyTerminalSelection(cmdC, true, true), true)
	assert.equal(shouldCopyTerminalSelection(ctrlShiftC, true, true), true)
	assert.equal(shouldCopyTerminalSelection(bareCtrlC, true, false), true)
	assert.equal(shouldCopyTerminalSelection(cmdC, false, true), false)

	// Safari clipboard exposes TIFF + PNG together -> always pick PNG over TIFF
	assert.equal(pickPreferredClipboardImageType(['image/tiff', 'image/png', 'text/plain']), 'image/png')
	assert.equal(pickPreferredClipboardImageType(['image/tiff']), 'image/tiff')
	assert.equal(pickPreferredClipboardImageType(['text/plain']), null)
})

test('Mesh Policy 16-toggle catalog separates Policy Access, File Explorer, and File Transfer and parses HTTP 403 policy_key', () => {
	assert.equal(MESH_POLICY_CATALOG.length, 16)
	assert.ok(MESH_POLICY_CATEGORIES.includes('Policy Access'))
	assert.ok(MESH_POLICY_CATEGORIES.includes('File Explorer'))
	assert.ok(MESH_POLICY_CATEGORIES.includes('File Transfer'))

	const byKey = Object.fromEntries(MESH_POLICY_CATALOG.map((item) => [item.key, item]))
	assert.equal(byKey.policy_read.category, 'Policy Access')
	assert.equal(byKey.policy_read.defaultEnabled, true)
	assert.equal(byKey.policy_remote_update.category, 'Policy Access')
	assert.equal(byKey.policy_remote_update.defaultEnabled, false)
	assert.equal(byKey.files_read.category, 'File Explorer')
	assert.equal(byKey.files_write.category, 'File Explorer')
	assert.equal(byKey.files_upload.category, 'File Transfer')
	assert.equal(byKey.files_download.category, 'File Transfer')

	const readErr = createPolicyAwareHttpError(
		403,
		{ ok: false, read_disabled: true, error: 'Blocked by policy', policy_key: 'policy_read' },
		'Read failed',
		{ hostLabel: 'laptop-agent' }
	)
	assert.equal(isMeshPolicyError(readErr), true)
	assert.equal(readErr.policyKey, 'policy_read')
	assert.match(readErr.message, /Reading machine policies is disabled on laptop-agent/)

	const updateErr = createPolicyAwareHttpError(
		403,
		{ ok: false, error: 'Locked', policy_key: 'policy_remote_update' },
		'Update failed',
		{ hostLabel: 'laptop-agent' }
	)
	assert.equal(isMeshPolicyError(updateErr), true)
	assert.equal(updateErr.policyKey, 'policy_remote_update')
	assert.match(updateErr.message, /lattice policy set policy_remote_update on/)

	// Independent directional anti-exfiltration locks
	const noExfil = resolveFilePolicySummary({
		files_read: true,
		files_write: true,
		files_upload: true,
		files_download: false
	})
	assert.equal(noExfil.canBrowse, true)
	assert.equal(noExfil.canModify, true)
	assert.equal(noExfil.canUpload, true)
	assert.equal(noExfil.canDownload, false)
	assert.deepEqual(noExfil.lockedKeys, ['files_download'])

	const noIngest = resolveFilePolicySummary({
		files_read: true,
		files_write: false,
		files_upload: false,
		files_download: true
	})
	assert.equal(noIngest.canUpload, false)
	assert.equal(noIngest.canModify, false)
	assert.equal(noIngest.canDownload, true)
	assert.deepEqual(noIngest.lockedKeys, ['files_write', 'files_upload'])

	// HTTP 403 policy_key error parsing
	const uploadErr = createPolicyAwareHttpError(
		403,
		{ ok: false, error: 'Blocked by policy', policy_key: 'files_upload' },
		'Upload failed',
		{ hostLabel: 'prod-box' }
	)
	assert.equal(isMeshPolicyError(uploadErr), true)
	assert.ok(uploadErr instanceof MeshPolicyError)
	assert.equal(uploadErr.policyKey, 'files_upload')
	assert.match(uploadErr.message, /Uploads locked on prod-box/)
	assert.match(uploadErr.message, /lattice policy set files_upload on/)

	const dlErr = createPolicyAwareHttpError(
		403,
		{ ok: false, error: 'Blocked (files_download=off)' },
		'Download failed',
		{ hostLabel: 'vault' }
	)
	assert.equal(isMeshPolicyError(dlErr), true)
	assert.equal(dlErr.policyKey, 'files_download')
	assert.match(dlErr.message, /Downloads locked on vault/)

	assert.equal(extractPolicyKey({ error: { data: { policy_key: 'files_read' } } }), 'files_read')
	assert.match(formatPolicyBlockedMessage('files_write', { hostLabel: 'macbook' }), /files_write=off/)
})
