import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Readable, Writable } from 'node:stream'
import test from 'node:test'
import { extractZipArchiveSafe } from '../attachments.mjs'
import {
	FsError,
	abortFsChunkedUpload,
	appendFsUploadChunkStream,
	buildContentDisposition,
	createDownloadTicket,
	createFsDirectory,
	deleteFsEntries,
	finishFsChunkedUpload,
	formatPermissions,
	listDirectory,
	renameFsEntry,
	saveFsUploadRaw,
	startFsChunkedUpload,
	streamFileDownload,
	streamZipArchive,
	verifyDownloadTicket
} from '../fs-explorer.mjs'
import { resolveLiveSeatCwd } from '../harness-detect.mjs'

function makeMockRes() {
	const chunks = []
	let statusCode = 200
	let headers = {}
	let ended = false
	const res = new Writable({
		write(chunk, _enc, cb) {
			chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk))
			cb()
		},
		final(cb) {
			ended = true
			cb()
		}
	})
	res.writeHead = (code, hdrs = {}) => {
		statusCode = code
		headers = Object.fromEntries(Object.entries(hdrs).map(([k, v]) => [k.toLowerCase(), v]))
	}
	res.getResult = () => ({
		statusCode,
		headers,
		ended,
		body: Buffer.concat(chunks)
	})
	return res
}

test('listDirectory lists dirs, files, hidden items, permissions, and broken symlinks cleanly', async () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-fs-list-'))
	try {
		fs.mkdirSync(path.join(tmp, 'sub'))
		fs.writeFileSync(path.join(tmp, 'hello.rs'), 'fn main() {}\n')
		fs.writeFileSync(path.join(tmp, '.env'), 'SECRET=1\n')
		fs.symlinkSync(path.join(tmp, 'hello.rs'), path.join(tmp, 'link-ok.rs'))
		fs.symlinkSync(path.join(tmp, 'does-not-exist'), path.join(tmp, 'link-broken'))

		const withHidden = await listDirectory(tmp, { hidden: true })
		assert.equal(withHidden.path, tmp)
		assert.equal(withHidden.parent, path.dirname(tmp))
		assert.equal(withHidden.entries.length, 5)
		const byName = Object.fromEntries(withHidden.entries.map((e) => [e.name, e]))
		assert.equal(byName.sub.kind, 'dir')
		assert.equal(byName['hello.rs'].kind, 'file')
		assert.equal(byName['hello.rs'].ext, 'rs')
		assert.equal(byName['.env'].isHidden, true)
		assert.equal(byName['link-ok.rs'].kind, 'symlink_file')
		assert.equal(byName['link-broken'].kind, 'broken_symlink')
		assert.equal(byName['link-broken'].readable, false)
		assert.match(byName['hello.rs'].permissions, /^-[rwx-]{9}$/)

		const noHidden = await listDirectory(tmp, { hidden: false })
		assert.equal(noHidden.entries.some((e) => e.name === '.env'), false)
		assert.equal(noHidden.hiddenCount, 1)
	} finally {
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('streamFileDownload supports full stream, HTTP Range 206, RFC 5987 unicode names, and blocks directories', async () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-fs-dl-'))
	try {
		const f = path.join(tmp, 'report café.txt')
		const payload = Buffer.from('0123456789abcdefghijklmnopqrstuvwxyz')
		fs.writeFileSync(f, payload)

		const resFull = makeMockRes()
		await streamFileDownload({ headers: {} }, resFull, f)
		await new Promise((r) => resFull.once('finish', r))
		const outFull = resFull.getResult()
		assert.equal(outFull.statusCode, 200)
		assert.equal(outFull.body.toString('utf8'), payload.toString('utf8'))
		assert.ok(outFull.headers['content-disposition'].includes("filename*=UTF-8''report%20caf%C3%A9.txt"))

		const resRange = makeMockRes()
		await streamFileDownload({ headers: { range: 'bytes=5-14' } }, resRange, f)
		await new Promise((r) => resRange.once('finish', r))
		const outRange = resRange.getResult()
		assert.equal(outRange.statusCode, 206)
		assert.equal(outRange.body.toString('utf8'), '56789abcde')
		assert.equal(outRange.headers['content-range'], `bytes 5-14/${payload.length}`)

		await assert.rejects(() => streamFileDownload({ headers: {} }, makeMockRes(), tmp), (err) => {
			assert.ok(err instanceof FsError)
			assert.equal(err.code, 'IS_DIRECTORY')
			return true
		})
	} finally {
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('streamZipArchive streams nested folders cleanly without following directory symlink loops', async () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-fs-zip-'))
	const extractDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-fs-zip-out-'))
	try {
		const rootFolder = path.join(tmp, 'proj')
		fs.mkdirSync(path.join(rootFolder, 'src'), { recursive: true })
		fs.writeFileSync(path.join(rootFolder, 'README.md'), '# Lattice Explorer\n')
		fs.writeFileSync(path.join(rootFolder, 'src', 'app.ts'), 'export const ok = true\n')
		// Symlink cycle pointing back to parent — must NOT infinite loop!
		fs.symlinkSync(rootFolder, path.join(rootFolder, 'src', 'loop'))

		const res = makeMockRes()
		await streamZipArchive(res, [rootFolder], 'proj.zip')
		const out = res.getResult()
		assert.equal(out.statusCode, 200)
		assert.equal(out.headers['content-type'], 'application/zip')

		const zipFile = path.join(tmp, 'out.zip')
		fs.writeFileSync(zipFile, out.body)
		const extracted = extractZipArchiveSafe(zipFile, extractDir, { writeManifest: false })
		assert.equal(extracted.file_count, 2)
		assert.equal(fs.readFileSync(path.join(extractDir, 'proj', 'README.md'), 'utf8'), '# Lattice Explorer\n')
		assert.equal(fs.readFileSync(path.join(extractDir, 'proj', 'src', 'app.ts'), 'utf8'), 'export const ok = true\n')
	} finally {
		fs.rmSync(tmp, { recursive: true, force: true })
		fs.rmSync(extractDir, { recursive: true, force: true })
	}
})

test('raw upload, chunked upload, conflict rename, mkdir, rename, delete, and protected-path guards work end-to-end', async () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-fs-mut-'))
	try {
		// 1. Raw upload + nested rel_path + conflict auto-rename
		const r1 = await saveFsUploadRaw(Readable.from([Buffer.from('alpha')]), {
			dir: tmp,
			name: 'notes.md',
			relPath: 'docs/notes.md'
		})
		assert.equal(r1.ok, true)
		assert.equal(fs.readFileSync(path.join(tmp, 'docs', 'notes.md'), 'utf8'), 'alpha')

		const r2 = await saveFsUploadRaw(Readable.from([Buffer.from('beta')]), {
			dir: tmp,
			name: 'notes.md',
			relPath: 'docs/notes.md',
			conflict: 'rename'
		})
		assert.equal(r2.entry.name, 'notes (1).md')
		assert.equal(fs.readFileSync(path.join(tmp, 'docs', 'notes (1).md'), 'utf8'), 'beta')

		// 2. Chunked upload (multi-chunk)
		const started = await startFsChunkedUpload({ dir: tmp, name: 'big.bin', size: 10 })
		await appendFsUploadChunkStream(started.upload_id, Readable.from([Buffer.from('12345')]), 0)
		await appendFsUploadChunkStream(started.upload_id, Readable.from([Buffer.from('67890')]), 5)
		const finished = await finishFsChunkedUpload(started.upload_id)
		assert.equal(finished.entry.size, 10)
		assert.equal(fs.readFileSync(path.join(tmp, 'big.bin'), 'utf8'), '1234567890')

		// Abort cleanup check
		const aborted = await startFsChunkedUpload({ dir: tmp, name: 'temp.bin', size: 5 })
		assert.equal(abortFsChunkedUpload(aborted.upload_id), true)

		// 3. mkdir, rename (with no-clobber default), delete
		const mk = await createFsDirectory({ dir: tmp, name: 'assets' })
		assert.equal(mk.entry.kind, 'dir')

		await assert.rejects(
			() => renameFsEntry({ path: path.join(tmp, 'big.bin'), new_name: 'assets' }),
			(err) => err instanceof FsError && err.code === 'EEXIST'
		)
		const rn = await renameFsEntry({ path: path.join(tmp, 'big.bin'), new_name: 'renamed.bin' })
		assert.equal(rn.entry.name, 'renamed.bin')

		// 4. Protected paths refused
		await assert.rejects(
			() => deleteFsEntries({ paths: ['/'], recursive: true }),
			(err) => err instanceof FsError && err.code === 'PROTECTED_PATH'
		)
		await assert.rejects(
			() => deleteFsEntries({ paths: [os.homedir()], recursive: true }),
			(err) => err instanceof FsError && err.code === 'PROTECTED_PATH'
		)

		const del = await deleteFsEntries({ paths: [path.join(tmp, 'renamed.bin'), path.join(tmp, 'docs')], recursive: true })
		assert.equal(del.ok, true)
		assert.equal(fs.existsSync(path.join(tmp, 'renamed.bin')), false)
		assert.equal(fs.existsSync(path.join(tmp, 'docs')), false)
	} finally {
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})

test('HMAC download tickets verify matching path/kind and reject tampering', () => {
	const f = createDownloadTicket({ kind: 'file', path: '/tmp/test.txt' })
	assert.ok(verifyDownloadTicket(f.ticket, { kind: 'file', path: '/tmp/test.txt' }))
	assert.equal(verifyDownloadTicket(f.ticket, { kind: 'file', path: '/tmp/other.txt' }), null)

	const z = createDownloadTicket({ kind: 'zip', paths: ['/tmp/a', '/tmp/b'], name: 'bundle.zip' })
	const verifiedZip = verifyDownloadTicket(z.ticket, { kind: 'zip' })
	assert.deepEqual(verifiedZip.paths, ['/tmp/a', '/tmp/b'])
	assert.equal(verifiedZip.name, 'bundle.zip')

	assert.equal(formatPermissions(0o100755), '-rwxr-xr-x')
	assert.equal(formatPermissions(0o040750), 'drwxr-x---')
	assert.ok(buildContentDisposition('hello "world".txt').includes('filename="hello _world_.txt"'))

	const cwdInfo = resolveLiveSeatCwd(null, { fallbackCwd: os.tmpdir() })
	assert.equal(cwdInfo.cwd, os.tmpdir())
	assert.equal(cwdInfo.exists, true)
})
