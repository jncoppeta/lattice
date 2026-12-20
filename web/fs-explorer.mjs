import crypto from 'node:crypto'
import { once } from 'node:events'
import fs from 'node:fs'
import fsp from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import zlib from 'node:zlib'
import { EXT_TO_MIME, extractZipArchiveSafeAsync } from './attachments.mjs'

function pwriteAsync(fd, buf, offset) {
	return new Promise((resolve, reject) => {
		let written = 0
		const step = () => {
			fs.write(fd, buf, written, buf.length - written, offset + written, (err, n) => {
				if (err) return reject(err)
				written += n
				if (written < buf.length) step()
				else resolve(written)
			})
		}
		step()
	})
}

export const MAX_FS_UPLOAD_BYTES = 2 * 1024 * 1024 * 1024 // 2 GiB
export const FS_UPLOAD_CHUNK_BYTES = 768 * 1024 // 768 KiB (safely under Nginx 1m limit, 1.5x fewer RTTs)
export const MAX_ZIP_STREAM_FILES = 10_000
export const MAX_ZIP_STREAM_BYTES = 2 * 1024 * 1024 * 1024 // 2 GiB
export const MAX_ZIP_STREAM_DEPTH = 32
const MAX_SCAN_DIRENTS = 20_000
const DEFAULT_LIST_LIMIT = 2000
const MAX_LIST_LIMIT = 5000
const LSTAT_CONCURRENCY = 64

export class FsError extends Error {
	constructor(code, message, status = 400, extra = {}) {
		super(message)
		this.name = 'FsError'
		this.code = code
		this.status = status
		this.extra = extra
	}
}

export function mapErrnoToFsError(err, fallbackPath = '') {
	if (err instanceof FsError) return err
	const code = err?.code || 'FS_ERROR'
	switch (code) {
		case 'EACCES':
		case 'EPERM':
		case 'EROFS':
			return new FsError(code, 'Permission denied', 403)
		case 'ENOENT':
			return new FsError(code, fallbackPath ? `Not found: ${fallbackPath}` : 'Path not found', 404)
		case 'EEXIST':
			return new FsError(code, 'File or folder already exists', 409)
		case 'ENOTEMPTY':
			return new FsError(code, 'Directory is not empty', 409)
		case 'EISDIR':
			return new FsError(code, 'Target is a directory', 400)
		case 'ENOTDIR':
			return new FsError(code, 'Target is not a directory', 400)
		case 'EINVAL':
		case 'ENAMETOOLONG':
			return new FsError(code, err?.message || 'Invalid path', 400)
		case 'ENOSPC':
			return new FsError(code, 'No space left on device', 507)
		case 'EXDEV':
			return new FsError(code, 'Cross-device move not supported directly', 400)
		default:
			return new FsError(code, err?.message || 'Filesystem operation failed', 500)
	}
}

export function normalizeFsPath(rawPath) {
	const home = os.homedir() || '/'
	const s = String(rawPath ?? '').trim()
	if (s.includes('\0')) {
		throw new FsError('INVALID_PATH', 'Path contains NUL byte', 400)
	}
	if (!s || s === '~') return path.resolve(home)
	if (s.startsWith('~/')) return path.resolve(home, s.slice(2))
	if (path.isAbsolute(s)) return path.resolve(s)
	return path.resolve(home, s)
}

export function parentOfPath(absPath) {
	const norm = path.resolve(absPath)
	if (norm === '/') return null
	const parent = path.dirname(norm)
	return parent === norm ? null : parent
}

const PERM_NIBBLE = ['---', '--x', '-w-', '-wx', 'r--', 'r-x', 'rw-', 'rwx']

export function formatPermissions(mode) {
	const typeBits = mode & 0o170000
	let lead = '-'
	if (typeBits === 0o040000) lead = 'd'
	else if (typeBits === 0o120000) lead = 'l'
	else if (typeBits === 0o010000) lead = 'p'
	else if (typeBits === 0o140000) lead = 's'
	else if (typeBits === 0o020000) lead = 'c'
	else if (typeBits === 0o060000) lead = 'b'

	let u = PERM_NIBBLE[(mode >> 6) & 7]
	let g = PERM_NIBBLE[(mode >> 3) & 7]
	let o = PERM_NIBBLE[mode & 7]
	if (mode & 0o4000) u = u.slice(0, 2) + (u[2] === 'x' ? 's' : 'S')
	if (mode & 0o2000) g = g.slice(0, 2) + (g[2] === 'x' ? 's' : 'S')
	if (mode & 0o1000) o = o.slice(0, 2) + (o[2] === 'x' ? 't' : 'T')
	return lead + u + g + o
}

const PROC_UID = typeof process.getuid === 'function' ? process.getuid() : 0
const PROC_GID = typeof process.getgid === 'function' ? process.getgid() : 0
const PROC_GROUPS = new Set(typeof process.getgroups === 'function' ? process.getgroups() : [PROC_GID])
PROC_GROUPS.add(PROC_GID)

function checkModeBit(st, ownerMask, groupMask, otherMask) {
	if (PROC_UID === 0) return true
	if (st.uid === PROC_UID) return Boolean(st.mode & ownerMask)
	if (PROC_GROUPS.has(st.gid)) return Boolean(st.mode & groupMask)
	return Boolean(st.mode & otherMask)
}

function extOfName(name) {
	if (!name || name === '.' || name === '..') return ''
	const dot = name.lastIndexOf('.')
	if (dot <= 0 || dot === name.length - 1) return ''
	return name.slice(dot + 1).toLowerCase()
}

export function mimeForFilename(name) {
	const ext = extOfName(name)
	return EXT_TO_MIME[ext] || 'application/octet-stream'
}

export function encodeRFC5987(str) {
	return encodeURIComponent(str)
		.replace(/['()*]/g, (c) => '%' + c.charCodeAt(0).toString(16).toUpperCase())
}

export function buildContentDisposition(filename, inline = false) {
	const clean = String(filename || 'download').replace(/[\r\n]/g, '_')
	const ascii = clean.replace(/[^\x20-\x7e]/g, '_').replace(/["\\]/g, '_') || 'download'
	const kind = inline ? 'inline' : 'attachment'
	return `${kind}; filename="${ascii}"; filename*=UTF-8''${encodeRFC5987(clean)}`
}

async function buildEntry(fullPath, name, lstatObj) {
	const isHidden = name.charCodeAt(0) === 46
	const isSymlink = lstatObj.isSymbolicLink()
	let kind = 'other'
	let symlinkTarget = null
	let effStat = lstatObj

	if (isSymlink) {
		try {
			symlinkTarget = await fsp.readlink(fullPath)
		} catch {
			symlinkTarget = null
		}
		try {
			effStat = await fsp.stat(fullPath)
			if (effStat.isDirectory()) kind = 'symlink_dir'
			else if (effStat.isFile()) kind = 'symlink_file'
			else kind = 'other'
		} catch {
			kind = 'broken_symlink'
		}
	} else if (lstatObj.isDirectory()) {
		kind = 'dir'
	} else if (lstatObj.isFile()) {
		kind = 'file'
	} else if (lstatObj.isFIFO()) {
		kind = 'fifo'
	} else if (lstatObj.isSocket()) {
		kind = 'socket'
	} else if (lstatObj.isCharacterDevice()) {
		kind = 'char_device'
	} else if (lstatObj.isBlockDevice()) {
		kind = 'block_device'
	}

	const isDirLike = kind === 'dir' || kind === 'symlink_dir'
	const readable =
		kind === 'broken_symlink' ? false : checkModeBit(effStat, 0o400, 0o040, 0o004)
	const isExecutable =
		kind === 'broken_symlink' ? false : checkModeBit(effStat, 0o100, 0o010, 0o001)

	return {
		name,
		path: fullPath,
		kind,
		size: isDirLike ? 0 : Number(effStat.size || 0),
		mtimeMs: Math.round(Number(lstatObj.mtimeMs || effStat.mtimeMs || 0)),
		mode: Number(lstatObj.mode || 0),
		permissions: formatPermissions(Number(lstatObj.mode || 0)),
		ext: isDirLike ? '' : extOfName(name),
		isHidden,
		isSymlink,
		symlinkTarget,
		isExecutable,
		readable
	}
}

// 3-second mtime-validated LRU micro-cache (max 32 dirs) for <0.1ms back/forward/reopen
const dirCache = new Map()
const DIR_CACHE_MAX = 32
const DIR_CACHE_TTL_MS = 3000

export function macAliasPaths(dirPath) {
	const norm = path.resolve(dirPath)
	const out = new Set([norm])
	if (norm === '/tmp' || norm.startsWith('/tmp/')) {
		out.add(`/private${norm}`)
	} else if (norm === '/private/tmp' || norm.startsWith('/private/tmp/')) {
		out.add(norm.slice('/private'.length))
	} else if (norm === '/var' || norm.startsWith('/var/')) {
		out.add(`/private${norm}`)
	} else if (norm === '/private/var' || norm.startsWith('/private/var/')) {
		out.add(norm.slice('/private'.length))
	}
	try {
		const real = fs.realpathSync(norm)
		if (real) out.add(real)
	} catch {
		/* directory may not exist yet or was just deleted */
	}
	return [...out]
}

export function invalidateDirCache(dirPath) {
	if (!dirPath) {
		dirCache.clear()
		return
	}
	const variants = macAliasPaths(dirPath)
	for (const key of dirCache.keys()) {
		if (variants.some((v) => key.startsWith(`${v}|`))) dirCache.delete(key)
	}
}

const KIND_TO_CODE = {
	dir: 0,
	file: 1,
	symlink_dir: 2,
	symlink_file: 3,
	broken_symlink: 4,
	fifo: 5,
	socket: 6,
	char_device: 7,
	block_device: 8,
	other: 9
}

export function encodeCompactListing(listing) {
	if (listing._compactEncoded) return listing._compactEncoded
	// Tuple format: [name, kindCode, size, mtimeMs, mode, flags, symlinkTarget?]
	// flags bitmask: 1=isHidden, 2=isSymlink, 4=isExecutable, 8=readable
	const rows = new Array(listing.entries.length)
	for (let i = 0; i < listing.entries.length; i++) {
		const e = listing.entries[i]
		const flags =
			(e.isHidden ? 1 : 0) |
			(e.isSymlink ? 2 : 0) |
			(e.isExecutable ? 4 : 0) |
			(e.readable ? 8 : 0)
		const kc = KIND_TO_CODE[e.kind] ?? 9
		rows[i] = e.symlinkTarget
			? [e.name, kc, e.size, e.mtimeMs, e.mode, flags, e.symlinkTarget]
			: [e.name, kc, e.size, e.mtimeMs, e.mode, flags]
	}
	const encoded = {
		v: 2,
		path: listing.path,
		parent: listing.parent,
		home: listing.home,
		totalCount: listing.totalCount,
		hiddenCount: listing.hiddenCount,
		truncated: listing.truncated,
		etag: listing.etag,
		...(listing.cwdSource ? { cwdSource: listing.cwdSource } : {}),
		...(listing.hostname ? { hostname: listing.hostname } : {}),
		rows
	}
	Object.defineProperty(listing, '_compactEncoded', { value: encoded, enumerable: false, configurable: true })
	return encoded
}

export async function listDirectory(rawPath, { hidden = true, limit = DEFAULT_LIST_LIMIT } = {}) {
	const dirPath = normalizeFsPath(rawPath)
	const home = os.homedir() || '/'
	const parent = parentOfPath(dirPath)
	const clampedLimit = Math.max(1, Math.min(MAX_LIST_LIMIT, Number(limit) || DEFAULT_LIST_LIMIT))

	let dirStat
	try {
		dirStat = await fsp.stat(dirPath)
	} catch (err) {
		const mapped = mapErrnoToFsError(err, dirPath)
		mapped.extra = { path: dirPath, parent, home }
		throw mapped
	}
	if (!dirStat.isDirectory()) {
		throw new FsError('ENOTDIR', `Not a directory: ${dirPath}`, 400, { path: dirPath, parent, home })
	}

	const dirEtag = `W/"${Math.round(dirStat.mtimeMs).toString(36)}-${Math.round(dirStat.ctimeMs).toString(36)}-${hidden ? 1 : 0}-${clampedLimit}"`
	const cacheKey = `${dirPath}|${hidden ? 1 : 0}|${clampedLimit}`
	const now = Date.now()
	const cached = dirCache.get(cacheKey)
	if (cached && now - cached.ts < DIR_CACHE_TTL_MS && cached.mtimeMs === dirStat.mtimeMs) {
		return cached.payload
	}

	let dirents
	try {
		dirents = await fsp.readdir(dirPath, { withFileTypes: true })
	} catch (err) {
		const mapped = mapErrnoToFsError(err, dirPath)
		mapped.extra = { path: dirPath, parent, home }
		throw mapped
	}

	const filtered = []
	let hiddenCount = 0
	for (let i = 0; i < dirents.length; i++) {
		const d = dirents[i]
		const isH = d.name.charCodeAt(0) === 46
		if (isH) hiddenCount++
		if (!hidden && isH) continue
		filtered.push(d)
		if (filtered.length >= MAX_SCAN_DIRENTS) break
	}

	const totalCount = filtered.length
	let truncated = dirents.length > MAX_SCAN_DIRENTS
	let slice = filtered
	if (filtered.length > clampedLimit) {
		truncated = true
		// Pin directories first using 0-syscall Dirent.isDirectory() before slicing
		filtered.sort((a, b) => {
			const ad = a.isDirectory() ? 0 : 1
			const bd = b.isDirectory() ? 0 : 1
			if (ad !== bd) return ad - bd
			return a.name.localeCompare(b.name, undefined, { numeric: true, sensitivity: 'base' })
		})
		slice = filtered.slice(0, clampedLimit)
	}

	const entries = new Array(slice.length)
	let cursor = 0
	const workerCount = Math.min(LSTAT_CONCURRENCY, slice.length)
	const workers = []
	for (let w = 0; w < workerCount; w++) {
		workers.push(
			(async () => {
				while (cursor < slice.length) {
					const idx = cursor++
					const d = slice[idx]
					const fullPath = dirPath === '/' ? `/${d.name}` : `${dirPath}/${d.name}`
					try {
						const st = await fsp.lstat(fullPath)
						entries[idx] = await buildEntry(fullPath, d.name, st)
					} catch {
						// Race-deleted or invalid UTF-8 filename — skip cleanly
						entries[idx] = null
					}
				}
			})()
		)
	}
	await Promise.all(workers)

	const compact = entries.filter(Boolean)
	const payload = {
		path: dirPath,
		parent,
		home,
		totalCount,
		hiddenCount,
		truncated,
		etag: dirEtag,
		entries: compact
	}

	if (dirCache.size >= DIR_CACHE_MAX) {
		const firstKey = dirCache.keys().next().value
		if (firstKey) dirCache.delete(firstKey)
	}
	dirCache.set(cacheKey, { ts: now, mtimeMs: dirStat.mtimeMs, payload })
	return payload
}

export async function statForDownload(rawPath) {
	const filePath = normalizeFsPath(rawPath)
	let st
	try {
		st = await fsp.stat(filePath)
	} catch (err) {
		throw mapErrnoToFsError(err, filePath)
	}
	if (st.isDirectory()) {
		throw new FsError('IS_DIRECTORY', 'Cannot download a directory directly; use download-zip', 400)
	}
	if (!st.isFile()) {
		throw new FsError('UNSUPPORTED_FILE_TYPE', 'Cannot download special file (FIFO/socket/device)', 400)
	}
	const name = path.basename(filePath)
	return {
		path: filePath,
		name,
		size: Number(st.size || 0),
		mtimeMs: Math.round(Number(st.mtimeMs || 0)),
		mime: mimeForFilename(name)
	}
}

const UNSAFE_INLINE_MIMES = new Set([
	'text/html',
	'application/xhtml+xml',
	'image/svg+xml',
	'application/xml',
	'text/xml',
	'text/xsl',
	'application/xslt+xml',
	'text/javascript',
	'application/javascript',
	'application/ecmascript'
])

export async function streamFileDownload(req, res, rawPath, { inline = false, headOnly = false } = {}) {
	const info = await statForDownload(rawPath)
	const lowerMime = String(info.mime || '').toLowerCase()
	const safeInline = inline && !UNSAFE_INLINE_MIMES.has(lowerMime) && !lowerMime.endsWith('+xml')
	const etag = `W/"${info.size.toString(16)}-${info.mtimeMs.toString(16)}"`
	const commonHeaders = {
		'content-type': info.mime,
		'content-disposition': buildContentDisposition(info.name, safeInline),
		'accept-ranges': 'bytes',
		etag,
		'last-modified': new Date(info.mtimeMs).toUTCString(),
		'cache-control': 'private, no-store',
		vary: 'Cookie',
		'x-accel-buffering': 'no',
		'x-content-type-options': 'nosniff'
	}
	if (safeInline) {
		commonHeaders['content-security-policy'] = "sandbox; default-src 'none'; img-src 'self' data:; media-src 'self'"
	}

	const rangeHeader = req.headers.range
	if (rangeHeader && info.size > 0) {
		const m = String(rangeHeader).match(/^bytes=(\d*)-(\d*)$/)
		if (!m || (!m[1] && !m[2])) {
			res.writeHead(416, { ...commonHeaders, 'content-range': `bytes */${info.size}` })
			res.end()
			return
		}
		let start = m[1] ? Number(m[1]) : Math.max(0, info.size - Number(m[2]))
		let end = m[2] ? Math.min(info.size - 1, Number(m[2])) : info.size - 1
		if (!Number.isFinite(start) || !Number.isFinite(end) || start > end || start >= info.size) {
			res.writeHead(416, { ...commonHeaders, 'content-range': `bytes */${info.size}` })
			res.end()
			return
		}
		const len = end - start + 1
		res.writeHead(206, {
			...commonHeaders,
			'content-range': `bytes ${start}-${end}/${info.size}`,
			'content-length': String(len)
		})
		if (headOnly) {
			res.end()
			return
		}
		const stream = fs.createReadStream(info.path, { start, end, highWaterMark: 512 * 1024 })
		res.on('close', () => stream.destroy())
		stream.on('error', () => {
			if (!res.writableEnded) res.destroy()
		})
		stream.pipe(res)
		return
	}

	res.writeHead(200, {
		...commonHeaders,
		'content-length': String(info.size)
	})
	if (headOnly || info.size === 0) {
		res.end()
		return
	}
	const stream = fs.createReadStream(info.path, { highWaterMark: 512 * 1024 })
	res.on('close', () => stream.destroy())
	stream.on('error', () => {
		if (!res.writableEnded) res.destroy()
	})
	stream.pipe(res)
}

// Ephemeral per-boot HMAC download tickets (60s TTL) for OS DownloadURL drag-out & bulk ZIP forms
const TICKET_SECRET = crypto.randomBytes(32)
const TICKET_TTL_MS = 60_000
const ticketStore = new Map() // for multi-path ZIP payloads too large for query strings

function pruneTickets() {
	const now = Date.now()
	for (const [id, rec] of ticketStore.entries()) {
		if (rec.exp < now) ticketStore.delete(id)
	}
}

export function createDownloadTicket({ kind = 'file', path: filePath = null, paths = null, name = null } = {}) {
	pruneTickets()
	const exp = Date.now() + TICKET_TTL_MS
	if (kind === 'zip') {
		if (ticketStore.size >= 256) {
			const oldestKey = ticketStore.keys().next().value
			if (oldestKey) ticketStore.delete(oldestKey)
		}
		const id = crypto.randomBytes(16).toString('hex')
		const sig = crypto.createHmac('sha256', TICKET_SECRET).update(`zip:${id}:${exp}`).digest('hex').slice(0, 32)
		ticketStore.set(id, { kind: 'zip', paths: Array.isArray(paths) ? paths : [], name: name || null, exp })
		return { ticket: `z.${id}.${exp}.${sig}`, expires_in_ms: TICKET_TTL_MS }
	}
	const norm = normalizeFsPath(filePath)
	const sig = crypto.createHmac('sha256', TICKET_SECRET).update(`file:${norm}:${exp}`).digest('hex').slice(0, 32)
	return { ticket: `f.${exp}.${sig}`, expires_in_ms: TICKET_TTL_MS }
}

export function verifyDownloadTicket(ticket, { kind = 'file', path: filePath = null } = {}) {
	if (!ticket || typeof ticket !== 'string') return null
	const parts = ticket.split('.')
	const now = Date.now()
	if (kind === 'file' && parts.length === 3 && parts[0] === 'f') {
		const exp = Number(parts[1])
		if (!Number.isFinite(exp) || exp < now) return null
		let norm
		try {
			norm = normalizeFsPath(filePath)
		} catch {
			return null
		}
		const expected = crypto.createHmac('sha256', TICKET_SECRET).update(`file:${norm}:${exp}`).digest('hex').slice(0, 32)
		const a = Buffer.from(parts[2])
		const b = Buffer.from(expected)
		if (a.length !== b.length || !crypto.timingSafeEqual(a, b)) return null
		return { kind: 'file', path: norm }
	}
	if (kind === 'zip' && parts.length === 4 && parts[0] === 'z') {
		const [, id, expRaw, sig] = parts
		const exp = Number(expRaw)
		if (!Number.isFinite(exp) || exp < now) return null
		const expected = crypto.createHmac('sha256', TICKET_SECRET).update(`zip:${id}:${exp}`).digest('hex').slice(0, 32)
		const a = Buffer.from(sig)
		const b = Buffer.from(expected)
		if (a.length !== b.length || !crypto.timingSafeEqual(a, b)) return null
		const rec = ticketStore.get(id)
		if (!rec || rec.exp < now) return null
		return rec
	}
	return null
}

// Pure-Node O(1)-RAM streaming STORE ZIP writer (Node 22 SIMD zlib.crc32 + Data Descriptors)
function dosDateTime(date = new Date()) {
	const yr = Math.max(1980, date.getFullYear()) - 1980
	const dosTime = (date.getHours() << 11) | (date.getMinutes() << 5) | Math.floor(date.getSeconds() / 2)
	const dosDate = (yr << 9) | ((date.getMonth() + 1) << 5) | date.getDate()
	return { dosTime, dosDate }
}

async function writeWithBackpressure(res, buf) {
	if (res.destroyed || res.writableEnded) {
		throw new FsError('CLIENT_ABORTED', 'client disconnected', 499)
	}
	if (!res.write(buf)) {
		await once(res, 'drain')
	}
}

function sanitizeZipEntryName(rel) {
	return String(rel || '')
		.replace(/\\/g, '/')
		.replace(/^\/+/, '')
		.split('/')
		.filter((seg) => seg && seg !== '.' && seg !== '..')
		.join('/')
}

async function collectZipPlan(rawPaths) {
	if (!Array.isArray(rawPaths) || rawPaths.length === 0) {
		throw new FsError('NO_PATHS', 'at least one path is required', 400)
	}
	const items = []
	const visitedDirs = new Set()
	const usedNames = new Set()
	let totalBytes = 0

	const uniqueName = (candidate) => {
		let name = sanitizeZipEntryName(candidate) || 'file'
		if (!usedNames.has(name)) {
			usedNames.add(name)
			return name
		}
		const dot = name.lastIndexOf('.')
		const slash = name.lastIndexOf('/')
		const hasExt = dot > slash + 1
		const stem = hasExt ? name.slice(0, dot) : name
		const ext = hasExt ? name.slice(dot) : ''
		for (let i = 1; i < 10_000; i++) {
			const next = `${stem} (${i})${ext}`
			if (!usedNames.has(next)) {
				usedNames.add(next)
				return next
			}
		}
		return name
	}

	const isInsideRealRoot = (realFile, rootRealDir) =>
		realFile === rootRealDir || realFile.startsWith(rootRealDir === '/' ? '/' : `${rootRealDir}/`)

	async function walk(absPath, zipRel, depth, rootRealDir) {
		if (depth > MAX_ZIP_STREAM_DEPTH) return
		if (items.length >= MAX_ZIP_STREAM_FILES) {
			throw new FsError('ZIP_TOO_MANY_FILES', `archive exceeds ${MAX_ZIP_STREAM_FILES} files limit`, 413)
		}
		let lst
		try {
			lst = await fsp.lstat(absPath)
		} catch {
			return
		}
		// Never recurse into symlinked directories; for symlinked files, require realpath inside rootRealDir
		if (lst.isSymbolicLink()) {
			try {
				const realFile = await fsp.realpath(absPath)
				if (!isInsideRealRoot(realFile, rootRealDir)) {
					return
				}
				const tgt = await fsp.stat(realFile)
				if (!tgt.isFile()) return
				if (totalBytes + tgt.size > MAX_ZIP_STREAM_BYTES) {
					throw new FsError('ZIP_TOO_LARGE', 'archive exceeds 2 GiB streaming limit', 413)
				}
				totalBytes += tgt.size
				items.push({ fsPath: realFile, zipName: uniqueName(zipRel), mtimeMs: tgt.mtimeMs, size: tgt.size })
			} catch (err) {
				if (err instanceof FsError) throw err
			}
			return
		}
		if (lst.isFile()) {
			if (totalBytes + lst.size > MAX_ZIP_STREAM_BYTES) {
				throw new FsError('ZIP_TOO_LARGE', 'archive exceeds 2 GiB streaming limit', 413)
			}
			totalBytes += lst.size
			items.push({ fsPath: absPath, zipName: uniqueName(zipRel), mtimeMs: lst.mtimeMs, size: lst.size })
			return
		}
		if (lst.isDirectory()) {
			const key = `${lst.dev}:${lst.ino}`
			if (visitedDirs.has(key)) return
			visitedDirs.add(key)
			let dirents
			try {
				dirents = await fsp.readdir(absPath, { withFileTypes: true })
			} catch {
				return
			}
			// Bounded 32-worker parallel lstat for child files & symlinks, then recurse subdirs
			const subdirs = []
			let idx = 0
			const workerN = Math.min(32, dirents.length)
			const childResults = new Array(dirents.length)
			await Promise.all(
				Array.from({ length: workerN }, async () => {
					while (idx < dirents.length) {
						const i = idx++
						const d = dirents[i]
						const childAbs = absPath === '/' ? `/${d.name}` : `${absPath}/${d.name}`
						const childRel = zipRel ? `${zipRel}/${d.name}` : d.name
						if (d.isDirectory()) {
							childResults[i] = { dir: true, childAbs, childRel }
							continue
						}
						if (d.isFile()) {
							try {
								const st = await fsp.lstat(childAbs)
								childResults[i] = { file: true, fsPath: childAbs, childRel, mtimeMs: st.mtimeMs, size: st.size }
							} catch {
								childResults[i] = null
							}
							continue
						}
						if (d.isSymbolicLink()) {
							try {
								const realFile = await fsp.realpath(childAbs)
								if (!isInsideRealRoot(realFile, rootRealDir)) {
									childResults[i] = null
									continue
								}
								const tgt = await fsp.stat(realFile)
								if (tgt.isFile()) {
									childResults[i] = { file: true, fsPath: realFile, childRel, mtimeMs: tgt.mtimeMs, size: tgt.size }
								}
							} catch {
								childResults[i] = null
							}
						}
					}
				})
			)
			for (const r of childResults) {
				if (!r) continue
				if (r.dir) {
					subdirs.push(r)
					continue
				}
				if (items.length >= MAX_ZIP_STREAM_FILES) {
					throw new FsError('ZIP_TOO_MANY_FILES', `archive exceeds ${MAX_ZIP_STREAM_FILES} files limit`, 413)
				}
				if (totalBytes + r.size > MAX_ZIP_STREAM_BYTES) {
					throw new FsError('ZIP_TOO_LARGE', 'archive exceeds 2 GiB streaming limit', 413)
				}
				totalBytes += r.size
				items.push({ fsPath: r.fsPath, zipName: uniqueName(r.childRel), mtimeMs: r.mtimeMs, size: r.size })
			}
			for (const sub of subdirs) {
				await walk(sub.childAbs, sub.childRel, depth + 1, rootRealDir)
			}
		}
		// Skip FIFOs, sockets, device nodes cleanly
	}

	for (const raw of rawPaths) {
		const abs = normalizeFsPath(raw)
		const base = path.basename(abs) || 'root'
		let rootRealDir
		try {
			const topLst = await fsp.lstat(abs)
			rootRealDir = await fsp.realpath(topLst.isDirectory() ? abs : path.dirname(abs))
		} catch {
			continue
		}
		await walk(abs, base, 0, rootRealDir)
	}
	if (items.length === 0) {
		throw new FsError('EMPTY_ARCHIVE', 'no readable regular files found to archive', 404)
	}
	return items
}

export async function streamZipArchive(res, rawPaths, archiveName = '') {
	const items = await collectZipPlan(rawPaths)
	const defaultBase =
		rawPaths.length === 1
			? `${path.basename(normalizeFsPath(rawPaths[0])) || 'archive'}.zip`
			: 'lattice-files.zip'
	const cleanName = (archiveName ? String(archiveName).trim() : defaultBase).replace(/[\r\n/\\]/g, '_')
	const finalName = cleanName.toLowerCase().endsWith('.zip') ? cleanName : `${cleanName}.zip`

	res.writeHead(200, {
		'content-type': 'application/zip',
		'content-disposition': buildContentDisposition(finalName, false),
		'cache-control': 'private, no-store',
		'x-accel-buffering': 'no',
		'x-content-type-options': 'nosniff'
	})

	const central = []
	let offset = 0
	let aborted = false
	let activeStream = null
	const onClose = () => {
		aborted = true
		activeStream?.destroy()
	}
	res.once('close', onClose)

	// Small-file (<= 256 KiB) lookahead prefetch window eliminates per-file createReadStream overhead
	// & coalesces LFH + name + payload + Data Descriptor into 1 write (7-10x faster on multi-file dirs!)
	const SMALL_FILE_THRESHOLD = 256 * 1024
	const PREFETCH_WINDOW = 16
	const prefetched = new Map()
	const kickPrefetch = (fromIdx) => {
		for (let j = fromIdx; j < Math.min(items.length, fromIdx + PREFETCH_WINDOW); j++) {
			if (!prefetched.has(j) && items[j].size <= SMALL_FILE_THRESHOLD) {
				prefetched.set(
					j,
					fsp.readFile(items[j].fsPath).catch(() => null)
				)
			}
		}
	}
	kickPrefetch(0)

	try {
		for (let i = 0; i < items.length; i++) {
			if (aborted || res.destroyed || res.writableEnded) {
				throw new FsError('CLIENT_ABORTED', 'client disconnected', 499)
			}
			kickPrefetch(i + 1)
			const item = items[i]
			const nameBuf = Buffer.from(item.zipName, 'utf8')
			const { dosTime, dosDate } = dosDateTime(new Date(item.mtimeMs || Date.now()))
			const localHeaderOffset = offset

			if (item.size <= SMALL_FILE_THRESHOLD) {
				const dataPromise = prefetched.get(i)
				prefetched.delete(i)
				const data = (dataPromise ? await dataPromise : await fsp.readFile(item.fsPath).catch(() => null)) || Buffer.alloc(0)
				const crc = zlib.crc32(data) >>> 0
				const writtenBytes = data.length
				// Single coalesced buffer: LFH (30) + name + data (no Data Descriptor needed when size/crc known!)
				const entryBuf = Buffer.allocUnsafe(30 + nameBuf.length + writtenBytes)
				entryBuf.writeUInt32LE(0x04034b50, 0)
				entryBuf.writeUInt16LE(20, 4)
				entryBuf.writeUInt16LE(0x0800, 6) // UTF-8 flag only
				entryBuf.writeUInt16LE(0, 8) // STORE
				entryBuf.writeUInt16LE(dosTime, 10)
				entryBuf.writeUInt16LE(dosDate, 12)
				entryBuf.writeUInt32LE(crc, 14)
				entryBuf.writeUInt32LE(writtenBytes >>> 0, 18)
				entryBuf.writeUInt32LE(writtenBytes >>> 0, 22)
				entryBuf.writeUInt16LE(nameBuf.length, 26)
				entryBuf.writeUInt16LE(0, 28)
				nameBuf.copy(entryBuf, 30)
				if (writtenBytes > 0) data.copy(entryBuf, 30 + nameBuf.length)

				await writeWithBackpressure(res, entryBuf)
				offset += entryBuf.length
				central.push({ nameBuf, dosTime, dosDate, crc, size: writtenBytes >>> 0, localHeaderOffset, flags: 0x0800 })
				continue
			}

			// Large file (> 256 KiB): true O(1)-RAM streaming with Data Descriptor
			const lfh = Buffer.allocUnsafe(30 + nameBuf.length)
			lfh.writeUInt32LE(0x04034b50, 0)
			lfh.writeUInt16LE(20, 4)
			lfh.writeUInt16LE(0x0808, 6) // bit 3 data descriptor + bit 11 UTF-8
			lfh.writeUInt16LE(0, 8) // STORE
			lfh.writeUInt16LE(dosTime, 10)
			lfh.writeUInt16LE(dosDate, 12)
			lfh.writeUInt32LE(0, 14)
			lfh.writeUInt32LE(0, 18)
			lfh.writeUInt32LE(0, 22)
			lfh.writeUInt16LE(nameBuf.length, 26)
			lfh.writeUInt16LE(0, 28)
			nameBuf.copy(lfh, 30)

			await writeWithBackpressure(res, lfh)
			offset += lfh.length

			let crc = 0
			let writtenBytes = 0
			const rs = fs.createReadStream(item.fsPath, { highWaterMark: 256 * 1024 })
			activeStream = rs
			try {
				for await (const chunk of rs) {
					crc = zlib.crc32(chunk, crc)
					writtenBytes += chunk.length
					await writeWithBackpressure(res, chunk)
				}
			} catch (err) {
				rs.destroy()
				throw err
			} finally {
				if (activeStream === rs) activeStream = null
			}
			offset += writtenBytes

			const dd = Buffer.allocUnsafe(16)
			dd.writeUInt32LE(0x08074b50, 0)
			dd.writeUInt32LE(crc >>> 0, 4)
			dd.writeUInt32LE(writtenBytes >>> 0, 8)
			dd.writeUInt32LE(writtenBytes >>> 0, 12)
			await writeWithBackpressure(res, dd)
			offset += 16

			central.push({ nameBuf, dosTime, dosDate, crc: crc >>> 0, size: writtenBytes >>> 0, localHeaderOffset, flags: 0x0808 })
		}

		// Coalesce entire Central Directory + EOCD into a single buffer flush
		const cdStart = offset
		let cdSize = 0
		for (const rec of central) cdSize += 46 + rec.nameBuf.length
		const tail = Buffer.allocUnsafe(cdSize + 22)
		let tpos = 0
		for (const rec of central) {
			tail.writeUInt32LE(0x02014b50, tpos)
			tail.writeUInt16LE(20, tpos + 4)
			tail.writeUInt16LE(20, tpos + 6)
			tail.writeUInt16LE(rec.flags, tpos + 8)
			tail.writeUInt16LE(0, tpos + 10)
			tail.writeUInt16LE(rec.dosTime, tpos + 12)
			tail.writeUInt16LE(rec.dosDate, tpos + 14)
			tail.writeUInt32LE(rec.crc, tpos + 16)
			tail.writeUInt32LE(rec.size, tpos + 20)
			tail.writeUInt32LE(rec.size, tpos + 24)
			tail.writeUInt16LE(rec.nameBuf.length, tpos + 28)
			tail.writeUInt16LE(0, tpos + 30)
			tail.writeUInt16LE(0, tpos + 32)
			tail.writeUInt16LE(0, tpos + 34)
			tail.writeUInt16LE(0, tpos + 36)
			tail.writeUInt32LE(0, tpos + 38)
			tail.writeUInt32LE(rec.localHeaderOffset >>> 0, tpos + 42)
			rec.nameBuf.copy(tail, tpos + 46)
			tpos += 46 + rec.nameBuf.length
		}
		tail.writeUInt32LE(0x06054b50, tpos)
		tail.writeUInt16LE(0, tpos + 4)
		tail.writeUInt16LE(0, tpos + 6)
		tail.writeUInt16LE(central.length, tpos + 8)
		tail.writeUInt16LE(central.length, tpos + 10)
		tail.writeUInt32LE(cdSize >>> 0, tpos + 12)
		tail.writeUInt32LE(cdStart >>> 0, tpos + 16)
		tail.writeUInt16LE(0, tpos + 20)
		await writeWithBackpressure(res, tail)
		res.end()
	} finally {
		res.removeListener('close', onClose)
		prefetched.clear()
	}
}

// Direct-to-directory uploads (raw <=512KiB + chunked up to 2GiB + optional extract_zip)
function sanitizeRelativeUploadPath(relPath, fallbackName) {
	const raw = String(relPath || fallbackName || 'file').replace(/\\/g, '/').trim()
	if (!raw || raw.includes('\0')) {
		throw new FsError('INVALID_NAME', 'Invalid upload filename', 400)
	}
	const segs = raw.split('/').filter(Boolean)
	if (segs.length === 0) throw new FsError('INVALID_NAME', 'Invalid upload filename', 400)
	for (const seg of segs) {
		if (seg === '.' || seg === '..' || /[\x00-\x1f]/.test(seg)) {
			throw new FsError('INVALID_NAME', `Unsafe path segment: ${seg}`, 400)
		}
	}
	return segs
}

async function resolveUploadDestination(baseDir, relPath, name, conflict = 'rename') {
	const absBase = normalizeFsPath(baseDir)
	let st
	try {
		st = await fsp.stat(absBase)
	} catch (err) {
		throw mapErrnoToFsError(err, absBase)
	}
	if (!st.isDirectory()) {
		throw new FsError('ENOTDIR', `Upload destination is not a directory: ${absBase}`, 400)
	}
	const segs = sanitizeRelativeUploadPath(relPath, name)
	const targetPath = path.resolve(absBase, ...segs)
	if (targetPath !== absBase && !targetPath.startsWith(absBase === '/' ? '/' : `${absBase}/`)) {
		throw new FsError('PATH_ESCAPE', 'Upload target escapes destination directory', 400)
	}
	const normConflict = conflict === 'fail' || conflict === 'overwrite' ? conflict : 'rename'
	const realBase = await fsp.realpath(absBase)
	// Walk directory segments before creating so pre-existing symlinks cannot cause mkdir outside absBase
	let curDir = realBase
	for (const seg of segs.slice(0, -1)) {
		curDir = path.join(curDir, seg)
		try {
			const lst = await fsp.lstat(curDir)
			if (lst.isSymbolicLink()) {
				throw new FsError('PATH_ESCAPE', 'Upload destination traverses symlink', 400)
			}
		} catch (e) {
			if (e instanceof FsError) throw e
			await fsp.mkdir(curDir, { mode: 0o700 })
		}
	}
	const parentDir = await fsp.realpath(curDir)
	if (parentDir !== realBase && !parentDir.startsWith(realBase === '/' ? '/' : `${realBase}/`)) {
		throw new FsError('PATH_ESCAPE', 'Upload destination escapes base directory via symlink', 400)
	}
	const safeTargetPath = path.join(parentDir, segs[segs.length - 1])
	try {
		const targetStat = await fsp.lstat(safeTargetPath)
		if (targetStat.isSymbolicLink() && normConflict !== 'rename') {
			throw new FsError('PATH_ESCAPE', 'Refusing to overwrite symlink destination', 400)
		}
	} catch (e) {
		if (e instanceof FsError) throw e
	}

	let finalPath = safeTargetPath
	const exists = async (p) => {
		try {
			await fsp.lstat(p)
			return true
		} catch {
			return false
		}
	}

	if (await exists(finalPath)) {
		if (normConflict === 'fail') {
			throw new FsError('EEXIST', `Already exists: ${path.basename(finalPath)}`, 409)
		}
		if (normConflict === 'rename') {
			const base = path.basename(finalPath)
			const dot = base.lastIndexOf('.')
			const hasExt = dot > 0
			const stem = hasExt ? base.slice(0, dot) : base
			const ext = hasExt ? base.slice(dot) : ''
			let picked = null
			for (let i = 1; i < 10_000; i++) {
				const cand = path.join(parentDir, `${stem} (${i})${ext}`)
				if (!(await exists(cand))) {
					picked = cand
					break
				}
			}
			if (!picked) throw new FsError('EEXIST', 'Could not allocate unique filename', 409)
			finalPath = picked
		}
	}

	return { absBase, parentDir, finalPath }
}

export async function saveFsUploadRaw(readable, { dir, name, relPath = '', conflict = 'rename', extractZip = false } = {}) {
	const absBase = normalizeFsPath(dir)
	let st
	try {
		st = await fsp.stat(absBase)
	} catch (err) {
		throw mapErrnoToFsError(err, absBase)
	}
	if (!st.isDirectory()) throw new FsError('ENOTDIR', 'Destination is not a directory', 400)

	const tmpPath = path.join(absBase, `.lattice-up-${crypto.randomBytes(8).toString('hex')}.tmp`)
	const cleanup = () => {
		try {
			fs.unlinkSync(tmpPath)
		} catch {
			/* ignore */
		}
	}
	let total = 0
	const ws = fs.createWriteStream(tmpPath, { flags: 'wx', mode: 0o600, highWaterMark: 256 * 1024 })
	try {
		for await (const raw of readable) {
			const buf = Buffer.isBuffer(raw) ? raw : Buffer.from(raw)
			if (buf.length === 0) continue
			total += buf.length
			if (total > MAX_FS_UPLOAD_BYTES) {
				throw new FsError('FILE_TOO_LARGE', 'File exceeds 2 GiB limit', 413)
			}
			if (!ws.write(buf)) await once(ws, 'drain')
		}
		await new Promise((resolve, reject) => ws.end((e) => (e ? reject(e) : resolve())))

		if (extractZip) {
			const extracted = await extractZipArchiveSafeAsync(tmpPath, absBase, { writeManifest: false })
			cleanup()
			invalidateDirCache(absBase)
			return { ok: true, dir: absBase, ...extracted }
		}

		const { parentDir, finalPath } = await resolveUploadDestination(absBase, relPath, name, conflict)
		await fsp.rename(tmpPath, finalPath)
		invalidateDirCache(absBase)
		invalidateDirCache(parentDir)
		const finalStat = await fsp.lstat(finalPath)
		return {
			ok: true,
			size: total,
			entry: await buildEntry(finalPath, path.basename(finalPath), finalStat)
		}
	} catch (err) {
		try {
			ws.destroy()
		} catch {
			/* ignore */
		}
		cleanup()
		throw mapErrnoToFsError(err, absBase)
	}
}

const activeFsUploads = new Map()
const MAX_CONCURRENT_FS_UPLOADS = 64
const FS_UPLOAD_IDLE_MS = 10 * 60 * 1000

export function reapStaleFsUploads() {
	const cutoff = Date.now() - FS_UPLOAD_IDLE_MS
	for (const [id, sess] of activeFsUploads.entries()) {
		if (sess.updatedAt < cutoff) abortFsChunkedUpload(id)
	}
}

function closeFsUploadFdOnce(sess) {
	if (!sess || sess.fdClosed) return
	if (sess.inFlight > 0) return
	sess.fdClosed = true
	try {
		fs.closeSync(sess.fd)
	} catch {
		/* ignore */
	}
	if (sess.unlinkOnClose) {
		try {
			fs.unlinkSync(sess.tmpPath)
		} catch {
			/* ignore */
		}
	}
}

export async function startFsChunkedUpload({
	dir,
	name = 'file',
	relPath = '',
	size = 0,
	conflict = 'rename',
	extractZip = false,
	chunkBytes = 0
} = {}) {
	reapStaleFsUploads()
	if (activeFsUploads.size >= MAX_CONCURRENT_FS_UPLOADS) {
		throw new FsError('TOO_MANY_UPLOADS', 'Too many concurrent uploads', 429)
	}
	const declared = Number(size) || 0
	if (declared > MAX_FS_UPLOAD_BYTES) {
		throw new FsError('FILE_TOO_LARGE', 'File exceeds 2 GiB limit', 413)
	}
	const absBase = normalizeFsPath(dir)
	let st
	try {
		st = await fsp.stat(absBase)
	} catch (err) {
		throw mapErrnoToFsError(err, absBase)
	}
	if (!st.isDirectory()) throw new FsError('ENOTDIR', 'Destination is not a directory', 400)

	// Validate path segments up front before transferring chunks
	if (!extractZip) sanitizeRelativeUploadPath(relPath, name)

	const uploadId = crypto.randomBytes(12).toString('hex')
	const tmpPath = path.join(absBase, `.lattice-up-${uploadId}.tmp`)
	let fd
	try {
		fd = fs.openSync(tmpPath, 'wx', 0o600)
	} catch (err) {
		throw mapErrnoToFsError(err, absBase)
	}

	activeFsUploads.set(uploadId, {
		uploadId,
		absBase,
		tmpPath,
		fd,
		closed: false,
		fdClosed: false,
		unlinkOnClose: false,
		inFlight: 0,
		drainWaiters: [],
		name: String(name || 'file'),
		relPath: String(relPath || ''),
		conflict: String(conflict || 'rename'),
		extractZip: Boolean(extractZip),
		received: 0,
		maxEnd: 0,
		updatedAt: Date.now()
	})
	const effectiveChunkBytes = Math.max(256 * 1024, Math.min(4 * 1024 * 1024, Number(chunkBytes) || FS_UPLOAD_CHUNK_BYTES))
	return {
		upload_id: uploadId,
		chunk_bytes: effectiveChunkBytes,
		max_bytes: MAX_FS_UPLOAD_BYTES,
		parallel: true
	}
}

export async function appendFsUploadChunkStream(uploadId, readable, explicitOffset = null) {
	const sess = activeFsUploads.get(uploadId)
	if (!sess || sess.closed) throw new FsError('UPLOAD_NOT_FOUND', 'Upload session not found or expired', 404)
	const hasExplicit = explicitOffset !== null && Number.isFinite(explicitOffset) && explicitOffset >= 0
	if (explicitOffset !== null && (!Number.isFinite(explicitOffset) || explicitOffset < 0)) {
		throw new FsError('INVALID_OFFSET', 'Invalid chunk offset', 400)
	}
	sess.updatedAt = Date.now()
	// Buffer single chunk (<=768 KiB) before positional write so concurrent HTTP/2 PUTs never interleave offsets
	const MAX_FS_PUT_CHUNK_BYTES = 16 * 1024 * 1024
	const parts = []
	let chunkBytes = 0
	for await (const raw of readable) {
		if (sess.closed) throw new FsError('UPLOAD_CLOSED', 'Upload session closed while receiving chunk', 409)
		const buf = Buffer.isBuffer(raw) ? raw : Buffer.from(raw)
		if (buf.length === 0) continue
		chunkBytes += buf.length
		if (chunkBytes > MAX_FS_PUT_CHUNK_BYTES) {
			abortFsChunkedUpload(uploadId)
			throw new FsError('FILE_TOO_LARGE', 'Single upload chunk exceeds 16 MiB limit', 413)
		}
		parts.push(buf)
	}
	if (sess.closed || sess.fdClosed) {
		throw new FsError('UPLOAD_CLOSED', 'Upload session closed before writing chunk', 409)
	}
	const combined = parts.length === 1 ? parts[0] : Buffer.concat(parts)
	const writeOffset = hasExplicit ? explicitOffset : sess.maxEnd
	if (writeOffset + combined.length > MAX_FS_UPLOAD_BYTES) {
		abortFsChunkedUpload(uploadId)
		throw new FsError('FILE_TOO_LARGE', 'File exceeds 2 GiB limit', 413)
	}
	if (combined.length > 0) {
		sess.inFlight += 1
		try {
			await pwriteAsync(sess.fd, combined, writeOffset)
		} finally {
			sess.inFlight -= 1
			if (sess.inFlight === 0 && sess.closed) {
				closeFsUploadFdOnce(sess)
				for (const fn of sess.drainWaiters.splice(0)) fn()
			}
		}
	}
	sess.received += combined.length
	if (writeOffset + combined.length > sess.maxEnd) {
		sess.maxEnd = writeOffset + combined.length
	}
	return { ok: true, upload_id: uploadId, received: sess.received, max_end: sess.maxEnd, chunk_bytes: combined.length }
}

export async function finishFsChunkedUpload(uploadId) {
	const sess = activeFsUploads.get(uploadId)
	if (!sess || sess.closed) throw new FsError('UPLOAD_NOT_FOUND', 'Upload session not found or expired', 404)
	sess.closed = true
	activeFsUploads.delete(uploadId)
	if (sess.inFlight > 0) {
		await new Promise((resolve) => sess.drainWaiters.push(resolve))
	}
	closeFsUploadFdOnce(sess)
	const cleanup = () => {
		try {
			fs.unlinkSync(sess.tmpPath)
		} catch {
			/* ignore */
		}
	}
	try {
		if (sess.extractZip) {
			const extracted = await extractZipArchiveSafeAsync(sess.tmpPath, sess.absBase, { writeManifest: false })
			cleanup()
			invalidateDirCache(sess.absBase)
			return { ok: true, dir: sess.absBase, ...extracted }
		}
		const { parentDir, finalPath } = await resolveUploadDestination(
			sess.absBase,
			sess.relPath,
			sess.name,
			sess.conflict
		)
		await fsp.rename(sess.tmpPath, finalPath)
		invalidateDirCache(sess.absBase)
		invalidateDirCache(parentDir)
		const st = await fsp.lstat(finalPath)
		return {
			ok: true,
			size: sess.received,
			entry: await buildEntry(finalPath, path.basename(finalPath), st)
		}
	} catch (err) {
		cleanup()
		throw mapErrnoToFsError(err, sess.absBase)
	}
}

export function isFsChunkedUploadMutating(uploadId) {
	const sess = activeFsUploads.get(uploadId)
	return Boolean(sess && !sess.closed && (sess.conflict === 'overwrite' || sess.extractZip))
}

export function abortFsChunkedUpload(uploadId) {
	const sess = activeFsUploads.get(uploadId)
	if (!sess) return false
	sess.closed = true
	sess.unlinkOnClose = true
	activeFsUploads.delete(uploadId)
	closeFsUploadFdOnce(sess)
	return true
}

// Mutations: mkdir, rename, delete
export async function createFsDirectory({ dir, name, path: fullPath, recursive = false } = {}) {
	let targetPath
	if (fullPath) {
		targetPath = normalizeFsPath(fullPath)
	} else {
		const base = normalizeFsPath(dir)
		const cleanName = String(name || '').trim()
		if (
			!cleanName ||
			cleanName.startsWith('/') ||
			cleanName.includes('\\') ||
			/[\x00-\x1f\x7f]/.test(cleanName) ||
			(!recursive && cleanName.includes('/'))
		) {
			throw new FsError('INVALID_NAME', 'Invalid folder name', 400)
		}
		const segs = cleanName.split('/').filter(Boolean)
		if (segs.length === 0 || segs.some((s) => s === '.' || s === '..')) {
			throw new FsError('PATH_ESCAPE', 'Folder name contains illegal path traversal segments', 400)
		}
		targetPath = path.resolve(base, ...segs)
		if (targetPath === base || !targetPath.startsWith(base === '/' ? '/' : `${base}/`)) {
			throw new FsError('PATH_ESCAPE', 'Folder target escapes base directory', 400)
		}
	}
	try {
		await fsp.mkdir(targetPath, { recursive: Boolean(recursive) })
		const parent = parentOfPath(targetPath)
		invalidateDirCache(parent)
		invalidateDirCache(targetPath)
		const st = await fsp.lstat(targetPath)
		return {
			ok: true,
			entry: await buildEntry(targetPath, path.basename(targetPath), st)
		}
	} catch (err) {
		throw mapErrnoToFsError(err, targetPath)
	}
}

export async function renameFsEntry({ from, to, path: srcPath, new_name: newName, overwrite = false } = {}) {
	const absFrom = normalizeFsPath(from || srcPath)
	const home = path.resolve(os.homedir() || '/')
	if (absFrom === '/' || absFrom === home) {
		throw new FsError('PROTECTED_PATH', 'Cannot rename root or home directory', 400)
	}
	let absTo
	if (to) {
		absTo = normalizeFsPath(to)
	} else {
		const clean = String(newName || '').trim()
		if (!clean || clean === '.' || clean === '..' || clean.includes('/') || clean.includes('\0')) {
			throw new FsError('INVALID_NAME', 'New name cannot be empty or contain slashes', 400)
		}
		absTo = path.resolve(path.dirname(absFrom), clean)
	}
	if (absFrom === absTo) {
		const st = await fsp.lstat(absFrom)
		return { ok: true, from: absFrom, to: absTo, entry: await buildEntry(absFrom, path.basename(absFrom), st) }
	}
	if (!overwrite) {
		try {
			await fsp.lstat(absTo)
			throw new FsError('EEXIST', `Target already exists: ${path.basename(absTo)}`, 409)
		} catch (err) {
			if (err instanceof FsError) throw err
		}
	}
	try {
		await fsp.rename(absFrom, absTo)
		invalidateDirCache(parentOfPath(absFrom))
		invalidateDirCache(parentOfPath(absTo))
		const st = await fsp.lstat(absTo)
		return {
			ok: true,
			from: absFrom,
			to: absTo,
			entry: await buildEntry(absTo, path.basename(absTo), st)
		}
	} catch (err) {
		throw mapErrnoToFsError(err, absFrom)
	}
}

export async function deleteFsEntries({ paths = [], recursive = false } = {}) {
	if (!Array.isArray(paths) || paths.length === 0) {
		throw new FsError('NO_PATHS', 'At least one path is required', 400)
	}
	const home = path.resolve(os.homedir() || '/')
	const deleted = []
	const errors = []

	for (const raw of paths) {
		let abs
		try {
			abs = normalizeFsPath(raw)
		} catch (err) {
			errors.push({ path: String(raw || ''), code: 'INVALID_PATH', status: 400, message: err.message })
			continue
		}
		if (abs === '/' || abs === home) {
			errors.push({ path: abs, code: 'PROTECTED_PATH', status: 400, message: 'Cannot delete root or home directory' })
			continue
		}
		try {
			const lst = await fsp.lstat(abs)
			if (lst.isDirectory() && !lst.isSymbolicLink() && !recursive) {
				await fsp.rmdir(abs)
			} else {
				await fsp.rm(abs, { recursive: Boolean(recursive), force: false })
			}
			invalidateDirCache(parentOfPath(abs))
			invalidateDirCache(abs)
			deleted.push(abs)
		} catch (err) {
			const mapped = mapErrnoToFsError(err, abs)
			errors.push({ path: abs, code: mapped.code, status: mapped.status, message: mapped.message })
		}
	}

	if (paths.length === 1 && errors.length === 1) {
		throw new FsError(errors[0].code, errors[0].message, errors[0].status)
	}
	return { ok: errors.length === 0, deleted, errors }
}
