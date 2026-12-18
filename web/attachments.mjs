/**
 * Image & file attachment storage for Lattice (Ovis pattern).
 *
 * Files are written into `<pane cwd>/.lattice/attachments/` with an exclusive
 * `.gitignore` (`*\n`) so attachments stay inside the workspace (avoiding agent
 * read-permission prompts) while remaining invisible to `git status`.
 * If `cwd` is `/` or non-writable, falls back cleanly to `<tmpdir>/lattice-attachments/`.
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

export const MAX_ATTACHMENT_BYTES = 32 * 1024 * 1024 // 32 MiB

const RASTER_EXT = {
	'image/png': 'png',
	'image/jpeg': 'jpg',
	'image/gif': 'gif',
	'image/webp': 'webp'
}

const EXT_TO_MIME = {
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
	mp4: 'video/mp4',
	webm: 'video/webm',
	zip: 'application/zip'
}

export function detectDocumentMime(buf) {
	if (!Buffer.isBuffer(buf) || buf.length < 4) return null
	// PDF: %PDF-
	if (buf.length >= 5 && buf.subarray(0, 5).toString('ascii') === '%PDF-') {
		return 'application/pdf'
	}
	// BMP: BM
	if (buf[0] === 0x42 && buf[1] === 0x4d && buf.length >= 26) {
		return 'image/bmp'
	}
	// SVG: leading whitespace/XML declaration followed by <svg
	const head = buf.subarray(0, Math.min(buf.length, 512)).toString('utf8').trimStart()
	if (/^(?:<\?xml[^>]*>\s*)?(?:<!DOCTYPE\s+svg[^>]*>\s*)?<svg[\s>]/i.test(head)) {
		return 'image/svg+xml'
	}
	return null
}

export class AttachmentError extends Error {
	constructor(code, message, status) {
		super(message)
		this.code = code
		this.status = status
	}
}

/**
 * Magic-byte detection for PNG, JPEG, GIF, and WebP.
 */
export function detectRasterMime(buf) {
	if (!Buffer.isBuffer(buf) || buf.length < 12) return null
	// PNG: 89 50 4E 47 0D 0A 1A 0A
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
	// JPEG: FF D8 FF
	if (buf[0] === 0xff && buf[1] === 0xd8 && buf[2] === 0xff) {
		return 'image/jpeg'
	}
	// GIF: GIF87a or GIF89a
	const gif = buf.subarray(0, 6).toString('ascii')
	if (gif === 'GIF87a' || gif === 'GIF89a') {
		return 'image/gif'
	}
	// WebP: RIFF....WEBP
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

// Opaque ID -> { path, mime, name } registry for preview serving (never serves arbitrary paths)
const registry = new Map()
const MAX_REGISTRY = 256

export function saveAttachment({ cwd, contentType, dataBase64, name }) {
	if (typeof dataBase64 !== 'string' || dataBase64.length === 0) {
		throw new AttachmentError('empty_attachment', 'attachment is empty', 400)
	}
	const maxB64 = Math.ceil(MAX_ATTACHMENT_BYTES / 3) * 4 + 16
	if (dataBase64.length > maxB64) {
		throw new AttachmentError('attachment_too_large', `file exceeds ${MAX_ATTACHMENT_BYTES} bytes`, 413)
	}

	const data = Buffer.from(dataBase64, 'base64')
	if (data.length === 0) {
		throw new AttachmentError('empty_attachment', 'attachment is empty', 400)
	}
	if (data.length > MAX_ATTACHMENT_BYTES) {
		throw new AttachmentError('attachment_too_large', `file exceeds ${MAX_ATTACHMENT_BYTES} bytes`, 413)
	}

	const claimed = String(contentType || '').toLowerCase().split(';')[0].trim()
	const detected = detectRasterMime(data)
	const detectedDoc = detected ? null : detectDocumentMime(data)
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
		const ext =
			sanitized.ext !== 'bin'
				? sanitized.ext
				: detectedDoc === 'application/pdf'
					? 'pdf'
					: detectedDoc === 'image/svg+xml'
						? 'svg'
						: detectedDoc === 'image/bmp'
							? 'bmp'
							: 'bin'
		filename = `${sanitized.base}-${stamp}-${id}.${ext}`
		const inferredMime =
			detectedDoc ||
			(claimed && claimed !== 'application/octet-stream' ? claimed : EXT_TO_MIME[ext]) ||
			'application/octet-stream'
		mime = inferredMime
	}

	const dir = resolveAttachmentDir(cwd)
	const filePath = path.join(dir, filename)
	fs.writeFileSync(filePath, data, { flag: 'wx', mode: 0o600 })

	registry.set(id, { path: filePath, mime, name: name || filename })
	if (registry.size > MAX_REGISTRY) {
		const oldest = registry.keys().next().value
		if (oldest) registry.delete(oldest)
	}

	return {
		id,
		path: filePath,
		url: `/api/attachments/${id}`,
		name: name || filename,
		mime,
		size: data.length
	}
}

export function getRegisteredAttachment(id) {
	if (!/^[a-f0-9]{12}$/.test(String(id || ''))) return null
	return registry.get(id) ?? null
}
