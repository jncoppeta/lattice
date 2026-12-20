/**
 * In-memory, zero-persistence pkexec-style secret prompt broker for Lattice.
 *
 * Security invariants:
 * - Secrets NEVER touch disk, SQLite, session.json, logs, SSE/WebSocket events,
 *   or any pane PTY.
 * - Pending prompt creation (`request`) is ONLY exposed over the local `0600`
 *   Unix domain socket (`bus.sock`), never over HTTP `/api/rpc`.
 * - UI clients receive ONLY public metadata (`id`, `program`, `caller_comm`,
 *   `title`, `prompt`, `hint`, `file`, `kind`, originating workspace/tab/pane,
 *   timestamps) and submit secrets write-only via `POST /api/secret-prompts/:id/respond`.
 * - Each prompt is strictly one-shot: the entry is deleted before the waiter
 *   resolves, and an abort signal (e.g. requester socket closed) immediately
 *   dismisses the modal across all connected browsers.
 */

import { execFileSync } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'

export const MAX_PENDING_PROMPTS = 16
export const MAX_SECRET_BYTES = 4096
export const MIN_TIMEOUT_MS = 1_000
export const MAX_TIMEOUT_MS = 600_000
export const DEFAULT_TIMEOUT_MS = 120_000

const VALID_KINDS = new Set(['open', 'new', 'confirm', 'password'])

function cleanText(raw, maxLen) {
	if (typeof raw !== 'string') return ''
	return raw
		.replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/g, '')
		.replace(/\r\n?/g, '\n')
		.trim()
		.slice(0, maxLen)
}

function cleanSingleLine(raw, maxLen) {
	return cleanText(raw, maxLen).replace(/\n+/g, ' ').trim().slice(0, maxLen)
}

export function parseDarwinPsComm(stdout) {
	const raw = cleanSingleLine(String(stdout || ''), 256)
	if (!raw) return null
	const base = path.basename(raw.replace(/^-/, ''))
	return cleanSingleLine(base, 64) || null
}

function readProcessComm(pid) {
	const num = Number(pid)
	if (!Number.isInteger(num) || num <= 1) return null
	if (process.platform === 'linux') {
		try {
			const raw = fs.readFileSync(`/proc/${num}/comm`, 'utf8')
			const trimmed = cleanSingleLine(raw, 64)
			return trimmed || null
		} catch {
			return null
		}
	}
	if (process.platform === 'darwin') {
		try {
			const raw = execFileSync('/bin/ps', ['-p', String(num), '-o', 'comm='], {
				encoding: 'utf8',
				timeout: 1000,
				stdio: ['ignore', 'pipe', 'ignore']
			})
			return parseDarwinPsComm(raw)
		} catch {
			return null
		}
	}
	return null
}

function normalizeKind(raw) {
	const k = String(raw || '').trim().toLowerCase()
	return VALID_KINDS.has(k) ? k : 'password'
}

function clampTimeoutMs(raw) {
	const n = Number(raw)
	if (!Number.isFinite(n) || n <= 0) return DEFAULT_TIMEOUT_MS
	return Math.max(MIN_TIMEOUT_MS, Math.min(MAX_TIMEOUT_MS, Math.round(n)))
}

function publicPrompt(entry) {
	return {
		id: entry.id,
		program: entry.program,
		caller_comm: entry.caller_comm,
		caller_pid: entry.caller_pid,
		title: entry.title,
		prompt: entry.prompt,
		hint: entry.hint,
		file: entry.file,
		kind: entry.kind,
		cwd: entry.cwd,
		seat_id: entry.seat_id,
		pane_id: entry.pane_id,
		workspace_id: entry.workspace_id,
		workspace_name: entry.workspace_name,
		tab_id: entry.tab_id,
		tab_title: entry.tab_title,
		pane_title: entry.pane_title,
		harness: entry.harness,
		created_at: entry.created_at,
		expires_at: entry.expires_at,
		timeout_ms: entry.timeout_ms
	}
}

export function createSecretPromptStore({
	onChange = null,
	getViewerCount = () => 0,
	resolvePaneContext = null,
	readComm = readProcessComm,
	now = () => Date.now()
} = {}) {
	/** @type {Map<string, any>} */
	const pending = new Map()

	function snapshot() {
		return Array.from(pending.values())
			.sort((a, b) => a.created_at - b.created_at)
			.map(publicPrompt)
	}

	function notify() {
		if (typeof onChange !== 'function') return
		try {
			onChange(snapshot())
		} catch {
			/* ignore listener errors */
		}
	}

	function status() {
		const viewers = Math.max(0, Number(getViewerCount?.() || 0))
		return {
			ok: true,
			viewers,
			pending: pending.size
		}
	}

	function settle(entry, result) {
		if (!entry || entry.settled) return false
		entry.settled = true
		if (entry.timer) {
			clearTimeout(entry.timer)
			entry.timer = null
		}
		if (entry.cleanupAbort) {
			try {
				entry.cleanupAbort()
			} catch {
				/* ignore */
			}
			entry.cleanupAbort = null
		}
		pending.delete(entry.id)
		notify()
		entry.resolve(result)
		return true
	}

	function request(params = {}, { abortSignal = null } = {}) {
		const requireViewer = params.require_viewer !== false
		const viewers = Math.max(0, Number(getViewerCount?.() || 0))
		if (requireViewer && viewers <= 0) {
			return {
				id: null,
				cancel: () => {},
				promise: Promise.resolve({
					ok: false,
					status: 'no_viewer',
					message: 'No Lattice Web UI viewer is connected'
				})
			}
		}

		if (pending.size >= MAX_PENDING_PROMPTS) {
			return {
				id: null,
				cancel: () => {},
				promise: Promise.resolve({
					ok: false,
					status: 'too_many_pending',
					message: 'Too many pending secret prompts'
				})
			}
		}

		const id = `sec_${crypto.randomBytes(16).toString('hex')}`
		const createdAt = now()
		const timeoutMs = clampTimeoutMs(params.timeout_ms ?? (params.timeout_secs ? Number(params.timeout_secs) * 1000 : undefined))
		const callerPid = Number.isInteger(Number(params.caller_pid)) && Number(params.caller_pid) > 1
			? Number(params.caller_pid)
			: null
		const callerComm = callerPid ? readComm(callerPid) : null
		const declaredProgram = cleanSingleLine(params.program || '', 64)
		const program = declaredProgram || callerComm || 'unknown'
		const kind = normalizeKind(params.kind)
		const file = cleanSingleLine(params.file || '', 200)
		const title =
			cleanSingleLine(params.title || '', 120) ||
			(program === 'pogo' ? 'Pogo Passphrase Request' : 'Authentication Required')
		const prompt =
			cleanText(params.prompt || '', 400) ||
			(file ? `Enter passphrase for ${file}` : 'Enter secret or passphrase')
		const hint = cleanText(params.hint || '', 300)
		const cwd = cleanSingleLine(params.cwd || '', 300)

		const rawSeatId = cleanSingleLine(params.seat_id || params._caller_seat_id || '', 120)
		const rawPaneId = cleanSingleLine(params.pane_id || '', 120)
		let paneCtx = null
		if (typeof resolvePaneContext === 'function') {
			try {
				paneCtx = resolvePaneContext({ seatId: rawSeatId, paneId: rawPaneId }) || null
			} catch {
				paneCtx = null
			}
		}

		let resolveFn
		const promise = new Promise((resolve) => {
			resolveFn = resolve
		})

		const entry = {
			id,
			program,
			caller_comm: callerComm,
			caller_pid: callerPid,
			title,
			prompt,
			hint,
			file,
			kind,
			cwd,
			seat_id: paneCtx?.seat_id || rawSeatId || '',
			pane_id: paneCtx?.pane_id || rawPaneId || '',
			workspace_id: paneCtx?.workspace_id || '',
			workspace_name: paneCtx?.workspace_name || '',
			tab_id: paneCtx?.tab_id || '',
			tab_title: paneCtx?.tab_title || '',
			pane_title: paneCtx?.pane_title || '',
			harness: paneCtx?.harness || '',
			created_at: createdAt,
			expires_at: createdAt + timeoutMs,
			timeout_ms: timeoutMs,
			settled: false,
			timer: null,
			cleanupAbort: null,
			resolve: resolveFn
		}

		entry.timer = setTimeout(() => {
			settle(entry, { ok: false, status: 'timeout', message: 'Secret prompt timed out' })
		}, timeoutMs)

		if (abortSignal) {
			if (abortSignal.aborted) {
				if (entry.timer) clearTimeout(entry.timer)
				return {
					id: null,
					cancel: () => {},
					promise: Promise.resolve({ ok: false, status: 'cancelled', message: 'Requester disconnected' })
				}
			}
			const onAbort = () => {
				settle(entry, { ok: false, status: 'cancelled', message: 'Requester disconnected' })
			}
			abortSignal.addEventListener('abort', onAbort, { once: true })
			entry.cleanupAbort = () => abortSignal.removeEventListener('abort', onAbort)
		}

		pending.set(id, entry)
		notify()

		return {
			id,
			promise,
			cancel: (reason = 'cancelled') => {
				settle(entry, { ok: false, status: reason, message: 'Secret prompt cancelled' })
			}
		}
	}

	function respond(id, payload = {}) {
		const cleanId = String(id || '').trim()
		const entry = pending.get(cleanId)
		if (!entry || entry.settled) {
			return { ok: false, httpStatus: 404, error: 'Secret prompt not found or already resolved' }
		}
		const action = String(payload?.action || '').trim().toLowerCase()
		if (action !== 'submit' && action !== 'cancel') {
			return { ok: false, httpStatus: 400, error: 'action must be "submit" or "cancel"' }
		}
		if (action === 'cancel') {
			settle(entry, { ok: false, status: 'cancelled' })
			return { ok: true, httpStatus: 200, status: 'cancelled' }
		}

		const secret = payload?.secret
		if (typeof secret !== 'string') {
			return { ok: false, httpStatus: 400, error: 'secret must be a string' }
		}
		if (secret.includes('\x00')) {
			return { ok: false, httpStatus: 400, error: 'secret contains invalid NUL byte' }
		}
		const byteLen = Buffer.byteLength(secret, 'utf8')
		if (byteLen > MAX_SECRET_BYTES) {
			return { ok: false, httpStatus: 400, error: `secret exceeds ${MAX_SECRET_BYTES} bytes` }
		}

		settle(entry, { ok: true, status: 'submitted', secret })
		return { ok: true, httpStatus: 200, status: 'submitted' }
	}

	function cancel(id, reason = 'cancelled') {
		const entry = pending.get(String(id || '').trim())
		if (!entry) return false
		return settle(entry, { ok: false, status: reason })
	}

	function shutdown() {
		for (const entry of Array.from(pending.values())) {
			settle(entry, { ok: false, status: 'cancelled', message: 'Lattice server shutting down' })
		}
	}

	return {
		request,
		respond,
		cancel,
		snapshot,
		status,
		shutdown
	}
}
