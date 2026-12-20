/**
 * High-speed, zero-copy image, video & file attachment storage for Lattice.
 *
 * Supports lossless passthrough up to 512 MiB across every format coding harnesses accept
 * (images, videos MP4/MOV/WebM/MKV, audio, PDFs, archives, code/data files):
 *   - Direct binary streaming (`saveAttachmentStream`) — zero base64 bloat, zero RAM spikes
 *   - Chunked binary uploads (`startChunkedUpload` / `appendUploadChunk` / `finishChunkedUpload`)
 *     using 512 KiB binary frames so multi-hundred-MB videos & screenshots sail cleanly through
 *     any reverse proxy (including Nginx default 1m limits, OpenTunnel, Cloudflare, etc.)
 *   - Backward-compatible JSON base64 (`saveAttachment`) for legacy callers
 *
 * Files are written into `<pane cwd>/.lattice/attachments/` with an exclusive `.gitignore`
 * (`*\n`) so attachments stay inside the workspace (avoiding agent read-permission prompts)
 * while remaining invisible to `git status`. Falls back cleanly to `<tmpdir>/lattice-attachments/`.
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import fsp from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { promisify } from 'node:util'
import zlib from 'node:zlib'

const inflateRawAsync = promisify(zlib.inflateRaw)

export const MAX_ATTACHMENT_BYTES = 512 * 1024 * 1024 // 512 MiB lossless passthrough
export const DEFAULT_UPLOAD_CHUNK_BYTES = 768 * 1024 // 768 KiB proxy-safe default; server.mjs upgrades direct/Tailcat to 2 MiB
export const DIRECT_UPLOAD_CHUNK_BYTES = 2 * 1024 * 1024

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

const RASTER_EXT = {
	'image/png': 'png',
	'image/jpeg': 'jpg',
	'image/gif': 'gif',
	'image/webp': 'webp'
}

export const EXT_TO_MIME = {
	png: 'image/png',
	jpg: 'image/jpeg',
	jpeg: 'image/jpeg',
	gif: 'image/gif',
	webp: 'image/webp',
	svg: 'image/svg+xml',
	bmp: 'image/bmp',
	avif: 'image/avif',
	heic: 'image/heic',
	heif: 'image/heif',
	tiff: 'image/tiff',
	tif: 'image/tiff',
	ico: 'image/x-icon',
	pdf: 'application/pdf',
	txt: 'text/plain',
	log: 'text/plain',
	md: 'text/markdown',
	markdown: 'text/markdown',
	json: 'application/json',
	jsonl: 'application/x-ndjson',
	csv: 'text/csv',
	tsv: 'text/tab-separated-values',
	yaml: 'text/yaml',
	yml: 'text/yaml',
	toml: 'application/toml',
	xml: 'application/xml',
	html: 'text/html',
	htm: 'text/html',
	css: 'text/css',
	js: 'text/javascript',
	mjs: 'text/javascript',
	cjs: 'text/javascript',
	jsx: 'text/javascript',
	ts: 'text/typescript',
	tsx: 'text/typescript',
	py: 'text/x-python',
	rs: 'text/x-rust',
	go: 'text/x-go',
	sh: 'text/x-shellscript',
	sql: 'application/sql',
	mp3: 'audio/mpeg',
	wav: 'audio/wav',
	ogg: 'audio/ogg',
	m4a: 'audio/mp4',
	aac: 'audio/aac',
	flac: 'audio/flac',
	opus: 'audio/opus',
	mp4: 'video/mp4',
	m4v: 'video/mp4',
	mov: 'video/quicktime',
	webm: 'video/webm',
	mkv: 'video/x-matroska',
	avi: 'video/x-msvideo',
	'3gp': 'video/3gpp',
	zip: 'application/zip',
	gz: 'application/gzip',
	tgz: 'application/gzip',
	tar: 'application/x-tar',
	'7z': 'application/x-7z-compressed',
	docx: 'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
	xlsx: 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet',
	pptx: 'application/vnd.openxmlformats-officedocument.presentationml.presentation',
	parquet: 'application/vnd.apache.parquet',
	sqlite: 'application/x-sqlite3',
	db: 'application/x-sqlite3'
}

export class AttachmentError extends Error {
	constructor(code, message, status) {
		super(message)
		this.code = code
		this.status = status
	}
}

export function detectDocumentMime(buf) {
	if (!Buffer.isBuffer(buf) || buf.length < 4) return null
	if (buf.length >= 5 && buf.subarray(0, 5).toString('ascii') === '%PDF-') {
		return 'application/pdf'
	}
	if (buf[0] === 0x42 && buf[1] === 0x4d && buf.length >= 26) {
		return 'image/bmp'
	}
	// TIFF little-endian (`II*\0`) and big-endian (`MM\0*`) — common on macOS Preview/clipboard
	if (
		(buf[0] === 0x49 && buf[1] === 0x49 && buf[2] === 0x2a && buf[3] === 0x00) ||
		(buf[0] === 0x4d && buf[1] === 0x4d && buf[2] === 0x00 && buf[3] === 0x2a)
	) {
		return 'image/tiff'
	}
	// ISO BMFF video/image containers (`....ftyp`)
	if (buf.length >= 12 && buf.subarray(4, 8).toString('ascii') === 'ftyp') {
		const brand = buf.subarray(8, 12).toString('ascii').toLowerCase()
		if (brand.startsWith('qt')) return 'video/quicktime'
		if (brand === 'avif' || brand === 'avis') return 'image/avif'
		if (brand === 'heic' || brand === 'heix' || brand === 'mif1') return 'image/heic'
		if (brand === 'm4a ') return 'audio/mp4'
		return 'video/mp4'
	}
	// EBML (WebM / Matroska): 1A 45 DF A3
	if (buf[0] === 0x1a && buf[1] === 0x45 && buf[2] === 0xdf && buf[3] === 0xa3) {
		const headStr = buf.subarray(0, Math.min(buf.length, 64)).toString('latin1').toLowerCase()
		return headStr.includes('webm') ? 'video/webm' : 'video/x-matroska'
	}
	// RIFF WAVE / AVI
	if (buf.length >= 12 && buf.subarray(0, 4).toString('ascii') === 'RIFF') {
		const tag = buf.subarray(8, 12).toString('ascii')
		if (tag === 'WAVE') return 'audio/wav'
		if (tag === 'AVI ') return 'video/x-msvideo'
	}
	// FLAC / OGG / GZIP
	if (buf.subarray(0, 4).toString('ascii') === 'fLaC') return 'audio/flac'
	if (buf.subarray(0, 4).toString('ascii') === 'OggS') return 'audio/ogg'
	if (buf[0] === 0x1f && buf[1] === 0x8b) return 'application/gzip'
	// SVG: leading whitespace/XML declaration followed by <svg
	const head = buf.subarray(0, Math.min(buf.length, 512)).toString('utf8').trimStart()
	if (/^(?:<\?xml[^>]*>\s*)?(?:<!DOCTYPE\s+svg[^>]*>\s*)?<svg[\s>]/i.test(head)) {
		return 'image/svg+xml'
	}
	return null
}

/**
 * Magic-byte detection for PNG, JPEG, GIF, and WebP.
 */
export function detectRasterMime(buf) {
	if (!Buffer.isBuffer(buf) || buf.length < 12) return null
	if (
		buf[0] === 0x89 &&
		buf[1] === 0x50 &&
		buf[2] === 0x4e &&
		buf[3] === 0x47 &&
		buf[4] === 0x0d &&
		buf[5] === 0x0a &&
		buf[6] === 0x1a &&
		buf[7] === 0x0a
	) {
		return 'image/png'
	}
	if (buf[0] === 0xff && buf[1] === 0xd8 && buf[2] === 0xff) {
		return 'image/jpeg'
	}
	const gif = buf.subarray(0, 6).toString('ascii')
	if (gif === 'GIF87a' || gif === 'GIF89a') {
		return 'image/gif'
	}
	if (
		buf.subarray(0, 4).toString('ascii') === 'RIFF' &&
		buf.subarray(8, 12).toString('ascii') === 'WEBP'
	) {
		return 'image/webp'
	}
	return null
}

function sanitizeFilename(name) {
	const clean = String(name || '')
		.normalize('NFC')
		.replace(/[^A-Za-z0-9._-]+/g, '_')
		.replace(/^[._]+/, '')
		.slice(-80)
	const dot = clean.lastIndexOf('.')
	const ext = dot > 0 ? clean.slice(dot + 1).toLowerCase() : ''
	return {
		base: (dot > 0 ? clean.slice(0, dot) : clean) || 'file',
		ext: /^[a-z0-9]{1,10}$/.test(ext) ? ext : 'bin'
	}
}

function tryPrepareDir(dir, writeGitignore) {
	fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
	fs.accessSync(dir, fs.constants.W_OK)
	if (writeGitignore && !fs.lstatSync(dir).isSymbolicLink()) {
		try {
			fs.writeFileSync(path.join(dir, '.gitignore'), '*\n', { flag: 'wx', mode: 0o600 })
		} catch (err) {
			if (err && err.code !== 'EEXIST') throw err
		}
	}
	return dir
}

export function resolveAttachmentDir(cwd) {
	const override = process.env.LATTICE_ATTACH_DIR?.trim()
	if (override) {
		const expanded = override.startsWith('~/')
			? path.join(os.homedir(), override.slice(2))
			: path.resolve(override)
		return tryPrepareDir(expanded, false)
	}

	const cleanCwd = typeof cwd === 'string' ? cwd.trim() : ''
	if (cleanCwd && cleanCwd !== '/' && path.isAbsolute(cleanCwd)) {
		try {
			const target = path.join(cleanCwd, '.lattice', 'attachments')
			return tryPrepareDir(target, true)
		} catch {
			// Fall back to user-writable temp dir if workspace cwd isn't writable
		}
	}

	const fallback = path.join(os.tmpdir(), `lattice-attachments-${process.getuid?.() ?? 'user'}`)
	return tryPrepareDir(fallback, false)
}

function classifyAndNameAttachment(headBuf, { name, contentType }) {
	const rawClaimed = String(contentType || '').toLowerCase().split(';')[0].trim()
	const claimed = /^[a-z0-9][a-z0-9!#$&^_.+-]{0,63}\/[a-z0-9][a-z0-9!#$&^_.+-]{0,63}$/.test(rawClaimed)
		? rawClaimed
		: ''
	const detected = detectRasterMime(headBuf)
	const detectedDoc = detected ? null : detectDocumentMime(headBuf)
	const claimsRaster = claimed in RASTER_EXT

	if (claimsRaster && !detected) {
		throw new AttachmentError(
			'invalid_image',
			'file does not contain a valid PNG, JPEG, GIF, or WebP image',
			400
		)
	}
	if (claimed === 'application/pdf' && detectedDoc !== 'application/pdf') {
		throw new AttachmentError('invalid_pdf', 'file does not contain a valid PDF header', 400)
	}

	const stamp = new Date().toISOString().replace(/[-:]/g, '').replace('T', '-').slice(0, 15)
	const id = crypto.randomBytes(6).toString('hex')
	const sanitized = sanitizeFilename(name)
	const isGenericPasteName =
		!name || /^(?:image|clipboard|clipboard-image|paste|blob)(?:\.[a-z0-9]+)?$/i.test(String(name).trim())

	let filename
	let mime
	if (detected) {
		const prefix = isGenericPasteName ? 'paste' : sanitized.base
		filename = `${prefix}-${stamp}-${id}.${RASTER_EXT[detected]}`
		mime = detected
	} else {
		const docExtMap = {
			'application/pdf': 'pdf',
			'image/svg+xml': 'svg',
			'image/bmp': 'bmp',
			'image/tiff': 'tiff',
			'image/heic': 'heic',
			'image/avif': 'avif',
			'video/mp4': 'mp4',
			'video/quicktime': 'mov',
			'video/webm': 'webm',
			'video/x-matroska': 'mkv',
			'audio/wav': 'wav',
			'audio/flac': 'flac',
			'audio/ogg': 'ogg'
		}
		const ext = sanitized.ext !== 'bin' ? sanitized.ext : docExtMap[detectedDoc] || 'bin'
		filename = `${sanitized.base}-${stamp}-${id}.${ext}`
		mime =
			detectedDoc ||
			(claimed && claimed !== 'application/octet-stream' ? claimed : EXT_TO_MIME[ext]) ||
			'application/octet-stream'
	}
	return { id, filename, mime }
}

// Opaque ID -> { path, mime, name, size } registry for preview serving (never serves arbitrary paths)
const registry = new Map()
const MAX_REGISTRY = 256

function registerAttachment(id, info) {
	registry.set(id, info)
	if (registry.size > MAX_REGISTRY) {
		const oldest = registry.keys().next().value
		if (oldest) registry.delete(oldest)
	}
}

export function saveAttachment({ cwd, contentType, dataBase64, dataBuffer, name }) {
	let data
	if (Buffer.isBuffer(dataBuffer)) {
		if (dataBuffer.length === 0) {
			throw new AttachmentError('empty_attachment', 'attachment is empty', 400)
		}
		if (dataBuffer.length > MAX_ATTACHMENT_BYTES) {
			throw new AttachmentError('attachment_too_large', `file exceeds ${MAX_ATTACHMENT_BYTES} bytes`, 413)
		}
		data = dataBuffer
	} else {
		if (typeof dataBase64 !== 'string' || dataBase64.length === 0) {
			throw new AttachmentError('empty_attachment', 'attachment is empty', 400)
		}
		const maxB64 = Math.ceil(MAX_ATTACHMENT_BYTES / 3) * 4 + 16
		if (dataBase64.length > maxB64) {
			throw new AttachmentError('attachment_too_large', `file exceeds ${MAX_ATTACHMENT_BYTES} bytes`, 413)
		}
		data = Buffer.from(dataBase64, 'base64')
	}
	if (data.length === 0) {
		throw new AttachmentError('empty_attachment', 'attachment is empty', 400)
	}
	if (data.length > MAX_ATTACHMENT_BYTES) {
		throw new AttachmentError('attachment_too_large', `file exceeds ${MAX_ATTACHMENT_BYTES} bytes`, 413)
	}

	const { id, filename, mime } = classifyAndNameAttachment(data.subarray(0, 512), { name, contentType })
	const dir = resolveAttachmentDir(cwd)
	const filePath = path.join(dir, filename)
	fs.writeFileSync(filePath, data, { flag: 'wx', mode: 0o600 })

	registerAttachment(id, { path: filePath, mime, name: name || filename, size: data.length })
	return {
		id,
		path: filePath,
		url: `/api/attachments/${id}`,
		name: name || filename,
		mime,
		size: data.length
	}
}

/**
 * Single-shot zero-copy raw binary stream upload directly to disk (zero base64 overhead).
 */
export async function saveAttachmentStream(readable, { cwd, contentType, name, extractZip = false } = {}) {
	const dir = resolveAttachmentDir(cwd)
	const tmpPath = path.join(dir, `.upload-${crypto.randomBytes(8).toString('hex')}.tmp`)
	const headChunks = []
	let headBytes = 0
	let totalBytes = 0
	const ws = fs.createWriteStream(tmpPath, { flags: 'wx', mode: 0o600, highWaterMark: 256 * 1024 })
	const cleanupTmp = () => {
		try {
			ws.destroy()
		} catch {
			/* ignore */
		}
		try {
			fs.unlinkSync(tmpPath)
		} catch {
			/* ignore */
		}
	}

	try {
		for await (const chunk of readable) {
			const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
			if (buf.length === 0) continue
			totalBytes += buf.length
			if (totalBytes > MAX_ATTACHMENT_BYTES) {
				throw new AttachmentError(
					'attachment_too_large',
					`file exceeds ${Math.round(MAX_ATTACHMENT_BYTES / (1024 * 1024))} MiB limit`,
					413
				)
			}
			if (headBytes < 512) {
				const take = buf.subarray(0, Math.min(buf.length, 512 - headBytes))
				headChunks.push(take)
				headBytes += take.length
			}
			if (!ws.write(buf)) {
				await new Promise((resolve, reject) => {
					ws.once('drain', resolve)
					ws.once('error', reject)
				})
			}
		}
		await new Promise((resolve, reject) => {
			ws.end((err) => (err ? reject(err) : resolve()))
		})
		if (totalBytes === 0) {
			throw new AttachmentError('empty_attachment', 'attachment is empty', 400)
		}
		const headBuf = Buffer.concat(headChunks)
		const { id, filename, mime } = classifyAndNameAttachment(headBuf, { name, contentType })
		const finalPath = path.join(dir, filename)
		await fsp.rename(tmpPath, finalPath)
		registerAttachment(id, { path: finalPath, mime, name: name || filename, size: totalBytes })
		const out = {
			id,
			path: finalPath,
			url: `/api/attachments/${id}`,
			name: name || filename,
			mime,
			size: totalBytes
		}
		if (extractZip && (mime === 'application/zip' || finalPath.toLowerCase().endsWith('.zip'))) {
			const extracted = await extractZipArchiveSafeAsync(finalPath, path.join(dir, `bundle-${id}`))
			Object.assign(out, extracted)
		}
		return out
	} catch (err) {
		cleanupTmp()
		throw err
	}
}

// Active chunked binary uploads (uploadId -> session)
const activeUploads = new Map()
const UPLOAD_IDLE_TTL_MS = 10 * 60 * 1000

function reapStaleUploads() {
	const cutoff = Date.now() - UPLOAD_IDLE_TTL_MS
	for (const [uid, sess] of activeUploads.entries()) {
		if (sess.updatedAt < cutoff) {
			abortChunkedUpload(uid)
		}
	}
}

const MAX_CONCURRENT_ATTACHMENT_UPLOADS = 64
const MAX_ATTACHMENT_PUT_CHUNK_BYTES = 16 * 1024 * 1024

function closeAttachmentSessionFdOnce(sess) {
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

export function startChunkedUpload({ cwd, name, contentType, totalSize = 0, extractZip = false, chunkBytes = DEFAULT_UPLOAD_CHUNK_BYTES } = {}) {
	reapStaleUploads()
	if (activeUploads.size >= MAX_CONCURRENT_ATTACHMENT_UPLOADS) {
		throw new AttachmentError('too_many_uploads', 'too many concurrent attachment uploads', 429)
	}
	const declared = Number(totalSize) || 0
	if (declared > MAX_ATTACHMENT_BYTES) {
		throw new AttachmentError(
			'attachment_too_large',
			`file exceeds ${Math.round(MAX_ATTACHMENT_BYTES / (1024 * 1024))} MiB limit`,
			413
		)
	}
	const dir = resolveAttachmentDir(cwd)
	const uploadId = crypto.randomBytes(12).toString('hex')
	const tmpPath = path.join(dir, `.chunked-${uploadId}.tmp`)
	const fd = fs.openSync(tmpPath, 'wx', 0o600)
	activeUploads.set(uploadId, {
		uploadId,
		dir,
		tmpPath,
		fd,
		closed: false,
		fdClosed: false,
		unlinkOnClose: false,
		inFlight: 0,
		drainWaiters: [],
		name: String(name || 'file'),
		contentType: String(contentType || 'application/octet-stream'),
		extractZip: Boolean(extractZip),
		received: 0,
		maxEnd: 0,
		headBuf: Buffer.alloc(512),
		headLen: 0,
		updatedAt: Date.now()
	})
	const effectiveChunkBytes = Math.max(256 * 1024, Math.min(4 * 1024 * 1024, Number(chunkBytes) || DEFAULT_UPLOAD_CHUNK_BYTES))
	return {
		upload_id: uploadId,
		chunk_bytes: effectiveChunkBytes,
		max_bytes: MAX_ATTACHMENT_BYTES,
		parallel: true
	}
}

export async function appendUploadChunkStream(uploadId, readable, explicitOffset = null) {
	const sess = activeUploads.get(uploadId)
	if (!sess || sess.closed) {
		throw new AttachmentError('upload_not_found', 'upload session not found or expired', 404)
	}
	const hasExplicit = explicitOffset !== null && Number.isFinite(explicitOffset) && explicitOffset >= 0
	if (explicitOffset !== null && (!Number.isFinite(explicitOffset) || explicitOffset < 0)) {
		throw new AttachmentError('invalid_offset', 'invalid chunk offset', 400)
	}
	sess.updatedAt = Date.now()
	// Buffer single chunk (<=768 KiB) before non-blocking positional pwrite so 4x parallel HTTP PUTs
	// never interleave offsets or stall the Node event loop during live PTY streaming.
	const parts = []
	let chunkTotal = 0
	for await (const raw of readable) {
		if (sess.closed) {
			throw new AttachmentError('upload_closed', 'upload session was closed while receiving chunk', 409)
		}
		const buf = Buffer.isBuffer(raw) ? raw : Buffer.from(raw)
		if (buf.length === 0) continue
		chunkTotal += buf.length
		if (chunkTotal > MAX_ATTACHMENT_PUT_CHUNK_BYTES) {
			abortChunkedUpload(uploadId)
			throw new AttachmentError(
				'attachment_too_large',
				`single upload chunk exceeds ${Math.round(MAX_ATTACHMENT_PUT_CHUNK_BYTES / (1024 * 1024))} MiB limit`,
				413
			)
		}
		parts.push(buf)
	}
	if (sess.closed || sess.fdClosed) {
		throw new AttachmentError('upload_closed', 'upload session was closed before writing chunk', 409)
	}
	const combined = parts.length === 1 ? parts[0] : Buffer.concat(parts)
	const writeOffset = hasExplicit ? explicitOffset : sess.maxEnd
	const endOffset = writeOffset + combined.length
	if (endOffset > MAX_ATTACHMENT_BYTES) {
		abortChunkedUpload(uploadId)
		throw new AttachmentError(
			'attachment_too_large',
			`file exceeds ${Math.round(MAX_ATTACHMENT_BYTES / (1024 * 1024))} MiB limit`,
			413
		)
	}
	if (combined.length > 0) {
		sess.inFlight += 1
		try {
			await pwriteAsync(sess.fd, combined, writeOffset)
		} finally {
			sess.inFlight -= 1
			if (sess.inFlight === 0 && sess.closed) {
				closeAttachmentSessionFdOnce(sess)
				for (const fn of sess.drainWaiters.splice(0)) fn()
			}
		}
		// Capture header bytes [0..512) even when parallel chunks arrive out of order
		if (writeOffset < 512) {
			const take = Math.min(combined.length, 512 - writeOffset)
			combined.copy(sess.headBuf, writeOffset, 0, take)
			if (writeOffset + take > sess.headLen) sess.headLen = writeOffset + take
		}
	}
	sess.received += combined.length
	if (endOffset > sess.maxEnd) sess.maxEnd = endOffset
	sess.updatedAt = Date.now()
	return { ok: true, upload_id: uploadId, received: sess.received, max_end: sess.maxEnd, chunk_bytes: chunkTotal }
}

export function isChunkedUploadExtractZip(uploadId) {
	const sess = activeUploads.get(uploadId)
	return Boolean(sess && !sess.closed && sess.extractZip)
}

export function finishChunkedUpload(uploadId, { extractZip } = {}) {
	const sess = activeUploads.get(uploadId)
	if (!sess || sess.closed) {
		throw new AttachmentError('upload_not_found', 'upload session not found or expired', 404)
	}
	if (sess.inFlight > 0) {
		throw new AttachmentError('upload_busy', 'upload chunks are still in flight', 409)
	}
	sess.closed = true
	activeUploads.delete(uploadId)
	closeAttachmentSessionFdOnce(sess)
	try {
		const finalSize = sess.maxEnd > 0 ? sess.maxEnd : sess.received
		if (finalSize === 0) {
			throw new AttachmentError('empty_attachment', 'attachment is empty', 400)
		}
		const headBuf = sess.headBuf.subarray(0, sess.headLen)
		const { id, filename, mime } = classifyAndNameAttachment(headBuf, {
			name: sess.name,
			contentType: sess.contentType
		})
		const finalPath = path.join(sess.dir, filename)
		fs.renameSync(sess.tmpPath, finalPath)
		registerAttachment(id, { path: finalPath, mime, name: sess.name || filename, size: finalSize })
		const out = {
			id,
			path: finalPath,
			url: `/api/attachments/${id}`,
			name: sess.name || filename,
			mime,
			size: finalSize
		}
		const wantExtract = extractZip !== undefined ? Boolean(extractZip) : Boolean(sess.extractZip)
		if (wantExtract && (mime === 'application/zip' || finalPath.toLowerCase().endsWith('.zip'))) {
			const extracted = extractZipArchiveSafe(finalPath, path.join(sess.dir, `bundle-${id}`))
			Object.assign(out, extracted)
		}
		return out
	} catch (err) {
		try {
			fs.unlinkSync(sess.tmpPath)
		} catch {
			/* ignore */
		}
		throw err
	}
}

export async function finishChunkedUploadAsync(uploadId, { extractZip } = {}) {
	const sess = activeUploads.get(uploadId)
	if (!sess || sess.closed) {
		throw new AttachmentError('upload_not_found', 'upload session not found or expired', 404)
	}
	sess.closed = true
	activeUploads.delete(uploadId)
	if (sess.inFlight > 0) {
		await new Promise((resolve) => sess.drainWaiters.push(resolve))
	}
	closeAttachmentSessionFdOnce(sess)
	try {
		const finalSize = sess.maxEnd > 0 ? sess.maxEnd : sess.received
		if (finalSize === 0) {
			throw new AttachmentError('empty_attachment', 'attachment is empty', 400)
		}
		const headBuf = sess.headBuf.subarray(0, sess.headLen)
		const { id, filename, mime } = classifyAndNameAttachment(headBuf, {
			name: sess.name,
			contentType: sess.contentType
		})
		const finalPath = path.join(sess.dir, filename)
		await fsp.rename(sess.tmpPath, finalPath)
		registerAttachment(id, { path: finalPath, mime, name: sess.name || filename, size: finalSize })
		const out = {
			id,
			path: finalPath,
			url: `/api/attachments/${id}`,
			name: sess.name || filename,
			mime,
			size: finalSize
		}
		const wantExtract = extractZip !== undefined ? Boolean(extractZip) : Boolean(sess.extractZip)
		if (wantExtract && (mime === 'application/zip' || finalPath.toLowerCase().endsWith('.zip'))) {
			const extracted = await extractZipArchiveSafeAsync(finalPath, path.join(sess.dir, `bundle-${id}`))
			Object.assign(out, extracted)
		}
		return out
	} catch (err) {
		try {
			await fsp.unlink(sess.tmpPath)
		} catch {
			/* ignore */
		}
		throw err
	}
}

export function abortChunkedUpload(uploadId) {
	const sess = activeUploads.get(uploadId)
	if (!sess) return false
	sess.closed = true
	sess.unlinkOnClose = true
	activeUploads.delete(uploadId)
	closeAttachmentSessionFdOnce(sess)
	return true
}

export function getRegisteredAttachment(id) {
	if (!/^[a-f0-9]{12}$/.test(String(id || ''))) return null
	return registry.get(id) ?? null
}

/**
 * Pure-Node, Zip-Slip & Zip-Bomb protected ZIP extractor (supports STORE method 0 and DEFLATE method 8).
 * Extracts all entries into `destDir` and writes a clean `MANIFEST.txt` so coding harnesses
 * (OpenCode, Codex, Claude, Grok Build) can inspect hundreds of documents with zero prompt overflow.
 */
export function extractZipArchiveSafe(
	zipPath,
	destDir,
	{ maxFiles = 2000, maxTotalBytes = 1024 * 1024 * 1024, writeManifest = true, fileMode = 0o600, dirMode = 0o700 } = {}
) {
	const zipStat = fs.statSync(zipPath)
	if (!zipStat.isFile()) {
		throw new AttachmentError('invalid_zip', 'ZIP path is not a regular file', 400)
	}
	const maxZipFileBytes = Math.min(maxTotalBytes, 512 * 1024 * 1024)
	if (zipStat.size > maxZipFileBytes) {
		throw new AttachmentError('zip_too_large', 'ZIP archive exceeds 512 MiB extraction limit', 413)
	}
	const buf = fs.readFileSync(zipPath)
	// Locate End of Central Directory (EOCD, signature 0x06054b50) scanning backwards from tail
	let eocdPos = -1
	const minPos = Math.max(0, buf.length - 65557)
	for (let i = buf.length - 22; i >= minPos; i--) {
		if (buf.readUInt32LE(i) === 0x06054b50) {
			eocdPos = i
			break
		}
	}
	if (eocdPos === -1) {
		throw new AttachmentError('invalid_zip', 'invalid or truncated ZIP archive (missing EOCD)', 400)
	}

	const totalEntries = buf.readUInt16LE(eocdPos + 10)
	const cdSize = buf.readUInt32LE(eocdPos + 12)
	const cdOffset = buf.readUInt32LE(eocdPos + 16)
	if (totalEntries > maxFiles) {
		throw new AttachmentError('zip_too_many_files', `ZIP exceeds ${maxFiles} file limit`, 400)
	}
	if (cdOffset + cdSize > buf.length) {
		throw new AttachmentError('invalid_zip', 'ZIP central directory out of bounds', 400)
	}

	const rootDir = path.resolve(destDir)
	fs.mkdirSync(rootDir, { recursive: true, mode: 0o700 })

	const extractedFiles = []
	let totalWritten = 0
	let pos = cdOffset

	const realRoot = fs.realpathSync(rootDir)
	for (let idx = 0; idx < totalEntries; idx++) {
		if (pos + 46 > buf.length || buf.readUInt32LE(pos) !== 0x02014b50) {
			throw new AttachmentError('invalid_zip', 'corrupt ZIP central directory entry', 400)
		}
		const method = buf.readUInt16LE(pos + 10)
		const compSize = buf.readUInt32LE(pos + 20)
		const uncompSize = buf.readUInt32LE(pos + 24)
		const nameLen = buf.readUInt16LE(pos + 28)
		const extraLen = buf.readUInt16LE(pos + 30)
		const commentLen = buf.readUInt16LE(pos + 32)
		const extAttrs = buf.readUInt32LE(pos + 38)
		const localHeaderOffset = buf.readUInt32LE(pos + 42)
		const rawName = buf.subarray(pos + 46, pos + 46 + nameLen).toString('utf8')
		pos += 46 + nameLen + extraLen + commentLen

		// Skip directories, macOS Finder / AppleDouble metadata junk, and symlinks (Unix mode 0o120000)
		const normRawZip = rawName.replace(/\\/g, '/')
		const baseZipName = normRawZip.split('/').pop() || ''
		if (
			normRawZip.endsWith('/') ||
			normRawZip.startsWith('__MACOSX/') ||
			normRawZip.includes('/__MACOSX/') ||
			baseZipName === '.DS_Store' ||
			baseZipName.startsWith('._')
		) {
			continue
		}
		const unixMode = (extAttrs >>> 16) & 0o170000
		if (unixMode === 0o120000) continue

		// Strict Zip-Slip path sanitization
		const relSegments = rawName
			.replace(/\\/g, '/')
			.replace(/^[a-zA-Z]:/, '')
			.replace(/^\/+/, '')
			.split('/')
			.filter((seg) => seg && seg !== '.' && seg !== '..')
			.map((seg) => seg.replace(/[\x00-\x1f]/g, '_'))
		if (relSegments.length === 0) continue

		const relPath = relSegments.join('/')
		const outPath = path.resolve(rootDir, relPath)
		if (outPath !== rootDir && !outPath.startsWith(`${rootDir}${path.sep}`)) {
			throw new AttachmentError('zip_slip', `unsafe archive path rejected: ${rawName}`, 400)
		}

		if (localHeaderOffset + 30 > buf.length || buf.readUInt32LE(localHeaderOffset) !== 0x04034b50) {
			throw new AttachmentError('invalid_zip', 'corrupt ZIP local file header', 400)
		}
		const lfhNameLen = buf.readUInt16LE(localHeaderOffset + 26)
		const lfhExtraLen = buf.readUInt16LE(localHeaderOffset + 28)
		const dataStart = localHeaderOffset + 30 + lfhNameLen + lfhExtraLen
		const dataEnd = dataStart + compSize
		if (dataEnd > buf.length) {
			throw new AttachmentError('invalid_zip', 'ZIP entry payload out of bounds', 400)
		}
		if (totalWritten + uncompSize > maxTotalBytes) {
			throw new AttachmentError('zip_too_large', 'ZIP uncompressed size exceeds 1 GiB limit', 413)
		}

		const compSlice = buf.subarray(dataStart, dataEnd)
		let payload
		if (method === 0) {
			payload = compSlice
		} else if (method === 8) {
			const remaining = maxTotalBytes - totalWritten
			if (remaining <= 0) {
				throw new AttachmentError('zip_too_large', 'ZIP uncompressed size exceeds 1 GiB limit', 413)
			}
			try {
				payload = zlib.inflateRawSync(compSlice, { maxOutputLength: remaining })
			} catch (err) {
				if (err?.code === 'ERR_BUFFER_TOO_LARGE' || err?.code === 'ERR_OUT_OF_RANGE') {
					throw new AttachmentError('zip_too_large', 'ZIP uncompressed size exceeds 1 GiB limit', 413)
				}
				throw err
			}
		} else {
			throw new AttachmentError('unsupported_zip_method', `unsupported ZIP compression method ${method}`, 400)
		}

		totalWritten += payload.length
		if (totalWritten > maxTotalBytes) {
			throw new AttachmentError('zip_too_large', 'ZIP uncompressed size exceeds 1 GiB limit', 413)
		}

		// Walk every directory component before creating to ensure no pre-existing symlink escapes rootDir
		const dirParts = relSegments.slice(0, -1)
		let curDir = realRoot
		for (const seg of dirParts) {
			curDir = path.join(curDir, seg)
			try {
				const st = fs.lstatSync(curDir)
				if (st.isSymbolicLink()) {
					throw new AttachmentError('zip_slip', `archive path traverses symlink: ${rawName}`, 400)
				}
			} catch (e) {
				if (e instanceof AttachmentError) throw e
				fs.mkdirSync(curDir, { mode: dirMode })
			}
		}
		const realParent = fs.realpathSync(curDir)
		if (realParent !== realRoot && !realParent.startsWith(`${realRoot}${path.sep}`)) {
			throw new AttachmentError('zip_slip', `archive directory escapes root via symlink: ${rawName}`, 400)
		}
		const safeOut = path.join(realParent, relSegments[relSegments.length - 1])
		try {
			const existing = fs.lstatSync(safeOut)
			if (existing.isSymbolicLink()) {
				throw new AttachmentError('zip_slip', `refusing to overwrite symlink: ${relPath}`, 400)
			}
		} catch (e) {
			if (e instanceof AttachmentError) throw e
		}
		fs.writeFileSync(safeOut, payload, { mode: fileMode })
		extractedFiles.push({
			rel_path: relPath,
			path: safeOut,
			size: payload.length
		})
	}

	let manifestPath = null
	if (writeManifest) {
		manifestPath = path.join(rootDir, 'MANIFEST.txt')
		const manifestLines = [
			`Lattice Attachment Bundle (${extractedFiles.length} files, ${totalWritten} bytes)`,
			`Directory: ${rootDir}`,
			`Archive: ${zipPath}`,
			'',
			...extractedFiles.map((f, i) => `${i + 1}. ${f.rel_path} (${f.size} bytes) -> ${f.path}`)
		]
		fs.writeFileSync(manifestPath, `${manifestLines.join('\n')}\n`, { mode: fileMode })
	}

	return {
		extracted_dir: rootDir,
		manifest_path: manifestPath,
		file_count: extractedFiles.length,
		total_extracted_bytes: totalWritten,
		files: extractedFiles.slice(0, 50)
	}
}

/**
 * Non-blocking parallel ZIP extractor (16 concurrent file writers + deduplicated mkdirs)
 * so extracting 200-500+ uploaded files never stalls live PTY streaming on the Node event loop.
 */
export async function extractZipArchiveSafeAsync(
	zipPath,
	destDir,
	{ maxFiles = 2000, maxTotalBytes = 1024 * 1024 * 1024, writeManifest = true, fileMode = 0o600, dirMode = 0o700 } = {}
) {
	const zipStat = await fsp.stat(zipPath)
	if (!zipStat.isFile()) {
		throw new AttachmentError('invalid_zip', 'ZIP path is not a regular file', 400)
	}
	const maxZipFileBytes = Math.min(maxTotalBytes, 512 * 1024 * 1024)
	if (zipStat.size > maxZipFileBytes) {
		throw new AttachmentError('zip_too_large', 'ZIP archive exceeds 512 MiB extraction limit', 413)
	}
	const buf = await fsp.readFile(zipPath)
	let eocdPos = -1
	const minPos = Math.max(0, buf.length - 65557)
	for (let i = buf.length - 22; i >= minPos; i--) {
		if (buf.readUInt32LE(i) === 0x06054b50) {
			eocdPos = i
			break
		}
	}
	if (eocdPos === -1) {
		throw new AttachmentError('invalid_zip', 'invalid or truncated ZIP archive (missing EOCD)', 400)
	}

	const totalEntries = buf.readUInt16LE(eocdPos + 10)
	const cdSize = buf.readUInt32LE(eocdPos + 12)
	const cdOffset = buf.readUInt32LE(eocdPos + 16)
	if (totalEntries > maxFiles) {
		throw new AttachmentError('zip_too_many_files', `ZIP exceeds ${maxFiles} file limit`, 400)
	}
	if (cdOffset + cdSize > buf.length) {
		throw new AttachmentError('invalid_zip', 'ZIP central directory out of bounds', 400)
	}

	const rootDir = path.resolve(destDir)
	await fsp.mkdir(rootDir, { recursive: true, mode: 0o700 })
	const realRoot = await fsp.realpath(rootDir)
	const createdDirs = new Set([realRoot])

	const extractedFiles = []
	let totalWritten = 0
	let pos = cdOffset

	for (let idx = 0; idx < totalEntries; idx++) {
		if (pos + 46 > buf.length || buf.readUInt32LE(pos) !== 0x02014b50) {
			throw new AttachmentError('invalid_zip', 'corrupt ZIP central directory entry', 400)
		}
		const method = buf.readUInt16LE(pos + 10)
		const compSize = buf.readUInt32LE(pos + 20)
		const uncompSize = buf.readUInt32LE(pos + 24)
		const nameLen = buf.readUInt16LE(pos + 28)
		const extraLen = buf.readUInt16LE(pos + 30)
		const commentLen = buf.readUInt16LE(pos + 32)
		const extAttrs = buf.readUInt32LE(pos + 38)
		const localHeaderOffset = buf.readUInt32LE(pos + 42)
		const rawName = buf.subarray(pos + 46, pos + 46 + nameLen).toString('utf8')
		pos += 46 + nameLen + extraLen + commentLen

		const normRawZipAsync = rawName.replace(/\\/g, '/')
		const baseZipNameAsync = normRawZipAsync.split('/').pop() || ''
		if (
			normRawZipAsync.endsWith('/') ||
			normRawZipAsync.startsWith('__MACOSX/') ||
			normRawZipAsync.includes('/__MACOSX/') ||
			baseZipNameAsync === '.DS_Store' ||
			baseZipNameAsync.startsWith('._')
		) {
			continue
		}
		const unixMode = (extAttrs >>> 16) & 0o170000
		if (unixMode === 0o120000) continue

		const relSegments = rawName
			.replace(/\\/g, '/')
			.replace(/^[a-zA-Z]:/, '')
			.replace(/^\/+/, '')
			.split('/')
			.filter((seg) => seg && seg !== '.' && seg !== '..')
			.map((seg) => seg.replace(/[\x00-\x1f]/g, '_'))
		if (relSegments.length === 0) continue

		const relPath = relSegments.join('/')
		const outPath = path.resolve(realRoot, relPath)
		if (outPath !== realRoot && !outPath.startsWith(`${realRoot}${path.sep}`)) {
			throw new AttachmentError('zip_slip', `unsafe archive path rejected: ${rawName}`, 400)
		}

		if (localHeaderOffset + 30 > buf.length || buf.readUInt32LE(localHeaderOffset) !== 0x04034b50) {
			throw new AttachmentError('invalid_zip', 'corrupt ZIP local file header', 400)
		}
		const lfhNameLen = buf.readUInt16LE(localHeaderOffset + 26)
		const lfhExtraLen = buf.readUInt16LE(localHeaderOffset + 28)
		const dataStart = localHeaderOffset + 30 + lfhNameLen + lfhExtraLen
		const dataEnd = dataStart + compSize
		if (dataEnd > buf.length) {
			throw new AttachmentError('invalid_zip', 'ZIP entry payload out of bounds', 400)
		}
		if (totalWritten + uncompSize > maxTotalBytes) {
			throw new AttachmentError('zip_too_large', 'ZIP uncompressed size exceeds 1 GiB limit', 413)
		}

		// Per-segment symlink-checked directory creation before inflating/writing this entry
		let curDir = realRoot
		for (const seg of relSegments.slice(0, -1)) {
			curDir = path.join(curDir, seg)
			if (createdDirs.has(curDir)) continue
			try {
				const st = await fsp.lstat(curDir)
				if (st.isSymbolicLink()) {
					throw new AttachmentError('zip_slip', `archive path traverses symlink: ${relPath}`, 400)
				}
			} catch (e) {
				if (e instanceof AttachmentError) throw e
				await fsp.mkdir(curDir, { mode: dirMode })
			}
			createdDirs.add(curDir)
		}
		const realParent = await fsp.realpath(curDir)
		if (realParent !== realRoot && !realParent.startsWith(`${realRoot}${path.sep}`)) {
			throw new AttachmentError('zip_slip', `archive directory escapes root via symlink: ${relPath}`, 400)
		}
		const safeTargetPath = path.join(realParent, relSegments[relSegments.length - 1])
		try {
			const existing = await fsp.lstat(safeTargetPath)
			if (existing.isSymbolicLink()) {
				throw new AttachmentError('zip_slip', `refusing to overwrite symlink: ${relPath}`, 400)
			}
		} catch (e) {
			if (e instanceof AttachmentError) throw e
		}

		// Inflate and write immediately so inflated buffers are never retained simultaneously in RAM
		const compSlice = buf.subarray(dataStart, dataEnd)
		let payload
		if (method === 0) {
			payload = compSlice
		} else if (method === 8) {
			const remaining = maxTotalBytes - totalWritten
			if (remaining <= 0) {
				throw new AttachmentError('zip_too_large', 'ZIP uncompressed size exceeds 1 GiB limit', 413)
			}
			try {
				payload = await inflateRawAsync(compSlice, { maxOutputLength: remaining })
			} catch (err) {
				if (err?.code === 'ERR_BUFFER_TOO_LARGE' || err?.code === 'ERR_OUT_OF_RANGE') {
					throw new AttachmentError('zip_too_large', 'ZIP uncompressed size exceeds 1 GiB limit', 413)
				}
				throw err
			}
		} else {
			throw new AttachmentError('unsupported_zip_method', `unsupported ZIP compression method ${method}`, 400)
		}

		totalWritten += payload.length
		if (totalWritten > maxTotalBytes) {
			throw new AttachmentError('zip_too_large', 'ZIP uncompressed size exceeds 1 GiB limit', 413)
		}

		await fsp.writeFile(safeTargetPath, payload, { mode: fileMode })
		extractedFiles.push({ rel_path: relPath, path: safeTargetPath, size: payload.length })
	}

	let manifestPath = null
	if (writeManifest) {
		manifestPath = path.join(rootDir, 'MANIFEST.txt')
		const manifestLines = [
			`Lattice Attachment Bundle (${extractedFiles.length} files, ${totalWritten} bytes)`,
			`Directory: ${rootDir}`,
			`Archive: ${zipPath}`,
			'',
			...extractedFiles.map((f, i) => `${i + 1}. ${f.rel_path} (${f.size} bytes) -> ${f.path}`)
		]
		await fsp.writeFile(manifestPath, `${manifestLines.join('\n')}\n`, { mode: fileMode })
	}

	return {
		extracted_dir: rootDir,
		manifest_path: manifestPath,
		file_count: extractedFiles.length,
		total_extracted_bytes: totalWritten,
		files: extractedFiles.slice(0, 50)
	}
}
