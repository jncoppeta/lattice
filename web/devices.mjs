/**
 * Ovis-inspired device enrollment, 6-digit pairing codes, and unique device color assignment.
 *
 * Security & durability properties adopted from Ovis:
 * - 6-digit zero-padded pairing code (`crypto.randomInt`) + 32-hex pairing ID
 * - Dual-clock 10-minute TTL (wall clock + monotonic `performance.now()`)
 * - Constant-time digit comparison (`crypto.timingSafeEqual`), single-use, max 5 attempts
 * - SHA-256 hashed device tokens stored atomically (`0600` temp file + fsync + rename)
 * - One-way `gate_closed_at` (revoking all devices keeps remote gate closed)
 * - Unconfirmed first-pair buffer: first browser pairing does not close the gate until
 *   the browser sends the `lattice_device` cookie back on a follow-up request
 * - Unique high-contrast presence color assigned deterministically on device enrollment
 * - Live revocation callbacks so active WebSockets close immediately (`1008`) on revoke
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'

export const DEVICE_COOKIE_NAME = 'lattice_device'
export const CODE_TTL_MS = 10 * 60_000
export const MAX_CODE_ATTEMPTS = 5
export const PAIR_RATE_WINDOW_MS = 10 * 60_000
export const MAX_CODES_PER_WINDOW = 10
export const MAX_FAILED_PAIRS_PER_WINDOW = 20
export const LAST_SEEN_WRITE_MS = 60_000
export const UNCONFIRMED_TTL_MS = 10 * 60_000

/** High-contrast presence palette tuned for dark #0c0c0c / #141414 surfaces. */
export const DEVICE_COLORS = [
	'#38bdf8', // sky
	'#34d399', // emerald
	'#fbbf24', // amber
	'#a78bfa', // violet
	'#fb7185', // rose
	'#22d3ee', // cyan
	'#fb923c', // orange
	'#a3e635', // lime
	'#f472b6', // pink
	'#2dd4bf', // teal
	'#818cf8', // indigo
	'#facc15' // yellow
]

export function defaultDevicesFile() {
	if (process.env.LATTICE_DEVICES) return process.env.LATTICE_DEVICES
	const stateDir =
		process.env.LATTICE_STATE_DIR ||
		path.join(process.env.XDG_STATE_HOME || path.join(process.env.HOME || '/tmp', '.local/state'), 'lattice')
	return path.join(stateDir, 'web/devices.json')
}

export function hashToken(token) {
	return crypto.createHash('sha256').update(String(token || '')).digest('hex')
}

export function normalizeLabel(raw, fallback = 'Device') {
	const cleaned = String(raw || '')
		.replace(/[\r\n\t]+/g, ' ')
		.replace(/\s+/g, ' ')
		.trim()
		.slice(0, 48)
	return cleaned || fallback
}

export function inferDeviceKind(kind, userAgent = '', label = '') {
	if (kind === 'phone' || kind === 'computer') return kind
	const combined = `${userAgent} ${label}`.toLowerCase()
	if (/\b(iphone|ipad|android|mobile|phone|pixel)\b/.test(combined)) return 'phone'
	return 'computer'
}

export function inferBrowserLabel(userAgent = '') {
	const ua = String(userAgent || '')
	let browser = 'Browser'
	if (/edg\//i.test(ua)) browser = 'Edge'
	else if (/chrome|crios/i.test(ua) && !/edg/i.test(ua)) browser = 'Chrome'
	else if (/firefox|fxios/i.test(ua)) browser = 'Firefox'
	else if (/safari/i.test(ua) && !/chrome|crios/i.test(ua)) browser = 'Safari'

	let os = ''
	if (/iphone/i.test(ua)) os = 'iPhone'
	else if (/ipad/i.test(ua)) os = 'iPad'
	else if (/android/i.test(ua)) os = 'Android'
	else if (/mac os x|macintosh/i.test(ua)) os = 'Mac'
	else if (/windows/i.test(ua)) os = 'Windows'
	else if (/linux/i.test(ua)) os = 'Linux'

	return os ? `${browser} (${os})` : browser
}

export function parseCookies(header) {
	const out = new Map()
	const raw = String(header || '')
	if (!raw) return out
	for (const part of raw.split(';')) {
		const eq = part.indexOf('=')
		if (eq <= 0) continue
		const name = part.slice(0, eq).trim()
		const value = part.slice(eq + 1).trim()
		if (name) {
			try {
				out.set(name, decodeURIComponent(value))
			} catch {
				out.set(name, value)
			}
		}
	}
	return out
}

export function pickNextColor(existingDevices, preferredColor = null, reserveLocalDefault = true) {
	if (preferredColor && DEVICE_COLORS.includes(preferredColor)) return preferredColor
	const counts = new Map(DEVICE_COLORS.map((c) => [c, 0]))
	if (reserveLocalDefault) {
		// Reserve DEVICE_COLORS[0] for local-host so the first enrolled device always gets a distinct color
		counts.set(DEVICE_COLORS[0], 1)
	}
	for (const d of existingDevices || []) {
		if (d?.color && counts.has(d.color)) {
			counts.set(d.color, (counts.get(d.color) || 0) + 1)
		}
	}
	let best = DEVICE_COLORS[reserveLocalDefault ? 1 : 0]
	let minCount = Infinity
	for (const c of DEVICE_COLORS) {
		const n = counts.get(c) || 0
		if (n < minCount) {
			minCount = n
			best = c
		}
	}
	return best
}

function writeAtomicPrivateJson(filePath, data) {
	const dir = path.dirname(filePath)
	fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
	const tmp = path.join(dir, `.${path.basename(filePath)}.${process.pid}.${crypto.randomBytes(6).toString('hex')}.tmp`)
	const fd = fs.openSync(tmp, fs.constants.O_WRONLY | fs.constants.O_CREAT | fs.constants.O_EXCL, 0o600)
	try {
		fs.writeFileSync(fd, JSON.stringify(data, null, 2), 'utf8')
		fs.fsyncSync(fd)
	} finally {
		fs.closeSync(fd)
	}
	fs.renameSync(tmp, filePath)
}

export function isLoopbackAddress(addr) {
	const raw = String(addr || '').trim()
	return raw === '127.0.0.1' || raw === '::1' || raw === '::ffff:127.0.0.1'
}

export function isLoopbackAuthority(hostHeader) {
	const raw = String(hostHeader || '').trim().toLowerCase()
	return /^(127\.0\.0\.1|localhost|\[::1\])(?::\d+)?$/.test(raw)
}

export function isDirectLoopbackRequest(req) {
	const remote = req?.socket?.remoteAddress || ''
	if (!isLoopbackAddress(remote)) return false
	const h = req?.headers || {}
	if (
		h['x-forwarded-for'] ||
		h['x-forwarded-host'] ||
		h['x-real-ip'] ||
		h['forwarded'] ||
		h['via']
	) {
		return false
	}
	return isLoopbackAuthority(h.host)
}

export function createDeviceRegistry({ filePath = defaultDevicesFile(), now = () => Date.now(), mono = () => performance.now() } = {}) {
	let state = { gate_closed_at: null, devices: [] }
	let corrupt = false
	let pending = null // { id, code, createdAt, expiresAt, deadlineMono, attempts }
	let codeIssuedAt = []
	let failedRedemptionsAt = []
	const unconfirmedFirstPairs = new Map() // tokenHash -> { device, expiresAt }
	const revokeListeners = new Map() // deviceId -> Set<() => void>
	const lastSeenWrittenAt = new Map()

	function load() {
		try {
			if (!fs.existsSync(filePath)) {
				state = { gate_closed_at: null, devices: [] }
				corrupt = false
				return
			}
			const parsed = JSON.parse(fs.readFileSync(filePath, 'utf8'))
			if (!parsed || typeof parsed !== 'object' || !Array.isArray(parsed.devices)) {
				throw new Error('invalid devices.json structure')
			}
			state = {
				gate_closed_at: typeof parsed.gate_closed_at === 'string' ? parsed.gate_closed_at : null,
				devices: parsed.devices.map((d, i) => ({
					id: String(d.id || crypto.randomBytes(8).toString('hex')),
					label: normalizeLabel(d.label, 'Device'),
					kind: d.kind === 'phone' ? 'phone' : 'computer',
					color: DEVICE_COLORS.includes(d.color) ? d.color : DEVICE_COLORS[i % DEVICE_COLORS.length],
					token_hash: String(d.token_hash || ''),
					created_at: String(d.created_at || new Date(now()).toISOString()),
					last_seen_at: d.last_seen_at ? String(d.last_seen_at) : null
				}))
			}
			corrupt = false
		} catch {
			// Fail closed on corrupt state (Ovis pattern)
			corrupt = true
			state = { gate_closed_at: new Date(now()).toISOString(), devices: [] }
		}
	}

	function save() {
		if (corrupt) throw new Error('devices state is corrupted; refusing overwrite')
		writeAtomicPrivateJson(filePath, state)
	}

	function isGated() {
		return corrupt || state.gate_closed_at !== null || state.devices.length > 0
	}

	function prunePending() {
		if (!pending) return
		if (now() > pending.expiresAt || mono() > pending.deadlineMono) {
			pending = null
		}
	}

	function pruneUnconfirmed() {
		const t = now()
		for (const [k, entry] of unconfirmedFirstPairs.entries()) {
			if (t > entry.expiresAt) unconfirmedFirstPairs.delete(k)
		}
	}

	function formatPublicDevice(d, currentId = null) {
		return {
			id: d.id,
			label: d.label,
			kind: d.kind,
			color: d.color,
			created_at: d.created_at,
			last_seen_at: d.last_seen_at,
			current: currentId !== null && d.id === currentId
		}
	}

	function extractTokenFromRequest(req) {
		const authHeader = String(req?.headers?.authorization || '').trim()
		if (/^Device\s+/i.test(authHeader)) {
			return authHeader.replace(/^Device\s+/i, '').trim()
		}
		const cookies = parseCookies(req?.headers?.cookie)
		return cookies.get(DEVICE_COOKIE_NAME) || ''
	}

	function matchToken(rawToken) {
		if (!rawToken || rawToken.length < 16) return null
		const h = hashToken(rawToken)

		// Check confirmed devices first
		for (const d of state.devices) {
			if (!d.token_hash || d.token_hash.length !== h.length) continue
			if (crypto.timingSafeEqual(Buffer.from(d.token_hash, 'utf8'), Buffer.from(h, 'utf8'))) {
				const t = now()
				const prevWrite = lastSeenWrittenAt.get(d.id) || 0
				if (t - prevWrite >= LAST_SEEN_WRITE_MS) {
					d.last_seen_at = new Date(t).toISOString()
					lastSeenWrittenAt.set(d.id, t)
					try {
						save()
					} catch {
						/* telemetry failure never denies a valid credential */
					}
				}
				return d
			}
		}

		// Check unconfirmed first-pair buffer: sending cookie back confirms it and closes the gate!
		pruneUnconfirmed()
		const pendingEntry = unconfirmedFirstPairs.get(h)
		if (pendingEntry) {
			unconfirmedFirstPairs.delete(h)
			const confirmed = {
				...pendingEntry.device,
				last_seen_at: new Date(now()).toISOString()
			}
			state.devices.push(confirmed)
			if (!state.gate_closed_at) {
				state.gate_closed_at = new Date(now()).toISOString()
			}
			try {
				save()
			} catch {
				/* ignore */
			}
			return confirmed
		}

		return null
	}

	function authenticateRequest(req) {
		const rawToken = extractTokenFromRequest(req)
		const matched = matchToken(rawToken)
		if (matched) {
			return {
				authenticated: true,
				via: 'device',
				device: formatPublicDevice(matched, matched.id),
				gate_closed: isGated(),
				pairing_required: false
			}
		}

		if (isDirectLoopbackRequest(req)) {
			return {
				authenticated: true,
				via: 'local',
				device: {
					id: 'local-host',
					label: 'This computer',
					kind: 'computer',
					color: DEVICE_COLORS[0],
					created_at: null,
					last_seen_at: new Date(now()).toISOString(),
					current: true
				},
				gate_closed: isGated(),
				pairing_required: false
			}
		}

		// Before any device has enrolled (gate open), remote browser can access freely OR enroll
		if (!isGated()) {
			return {
				authenticated: true,
				via: 'open',
				device: null,
				gate_closed: false,
				pairing_required: false
			}
		}

		return {
			authenticated: false,
			via: null,
			device: null,
			gate_closed: true,
			pairing_required: true
		}
	}

	function startPairing() {
		if (corrupt) {
			const err = new Error('Device registry is corrupted')
			err.status = 503
			throw err
		}
		const t = now()
		codeIssuedAt = codeIssuedAt.filter((ts) => t - ts < PAIR_RATE_WINDOW_MS)
		if (codeIssuedAt.length >= MAX_CODES_PER_WINDOW) {
			const err = new Error('Too many pairing codes generated; wait a few minutes')
			err.status = 429
			throw err
		}
		codeIssuedAt.push(t)

		const code = String(crypto.randomInt(0, 1_000_000)).padStart(6, '0')
		const id = crypto.randomBytes(16).toString('hex')
		pending = {
			id,
			code,
			createdAt: t,
			expiresAt: t + CODE_TTL_MS,
			deadlineMono: mono() + CODE_TTL_MS,
			attempts: 0
		}
		return {
			id: pending.id,
			code: pending.code,
			formatted_code: `${pending.code.slice(0, 3)} ${pending.code.slice(3)}`,
			expires_at: new Date(pending.expiresAt).toISOString(),
			ttl_ms: CODE_TTL_MS
		}
	}

	function cancelPairing({ id, code } = {}) {
		prunePending()
		if (!pending) return { cancelled: false }
		if (id && pending.id !== id) return { cancelled: false }
		if (code && pending.code !== String(code).replace(/\D/g, '')) return { cancelled: false }
		pending = null
		return { cancelled: true }
	}

	function getPairingStatus() {
		prunePending()
		if (!pending) return { active: false }
		return {
			active: true,
			id: pending.id,
			code: pending.code,
			formatted_code: `${pending.code.slice(0, 3)} ${pending.code.slice(3)}`,
			expires_at: new Date(pending.expiresAt).toISOString(),
			remaining_ms: Math.max(0, pending.expiresAt - now())
		}
	}

	function redeemPairingCode({ code, label, kind, userAgent = '', confirmImmediately = false }) {
		if (corrupt) {
			const err = new Error('Device registry is unavailable')
			err.status = 503
			throw err
		}
		const t = now()
		failedRedemptionsAt = failedRedemptionsAt.filter((ts) => t - ts < PAIR_RATE_WINDOW_MS)
		if (failedRedemptionsAt.length >= MAX_FAILED_PAIRS_PER_WINDOW) {
			const err = new Error('Too many failed pairing attempts; try again later')
			err.status = 429
			throw err
		}

		prunePending()
		const digits = String(code || '').replace(/\D/g, '')
		if (!pending || digits.length !== 6) {
			failedRedemptionsAt.push(t)
			const err = new Error('Invalid or expired pairing code')
			err.status = 401
			throw err
		}

		const ok = crypto.timingSafeEqual(Buffer.from(digits, 'utf8'), Buffer.from(pending.code, 'utf8'))
		if (!ok) {
			pending.attempts += 1
			failedRedemptionsAt.push(t)
			if (pending.attempts >= MAX_CODE_ATTEMPTS) {
				pending = null
			}
			const err = new Error('Invalid pairing code')
			err.status = 401
			throw err
		}

		// Valid single-use code! Void immediately.
		pending = null

		const token = crypto.randomBytes(32).toString('hex')
		const tokenHash = hashToken(token)
		const allKnown = [
			...state.devices,
			...Array.from(unconfirmedFirstPairs.values()).map((u) => u.device)
		]
		const resolvedLabel = normalizeLabel(label || inferBrowserLabel(userAgent), 'Device')
		const resolvedKind = inferDeviceKind(kind, userAgent, resolvedLabel)
		const device = {
			id: crypto.randomBytes(8).toString('hex'),
			label: resolvedLabel,
			kind: resolvedKind,
			color: pickNextColor(allKnown),
			token_hash: tokenHash,
			created_at: new Date(t).toISOString(),
			last_seen_at: new Date(t).toISOString()
		}

		const isFirstBrowserPair = !isGated() && !confirmImmediately
		if (isFirstBrowserPair) {
			// Ovis unconfirmed first-pair guard: keep gate open until cookie comes back
			pruneUnconfirmed()
			if (unconfirmedFirstPairs.size >= 8) {
				const oldestKey = unconfirmedFirstPairs.keys().next().value
				if (oldestKey) unconfirmedFirstPairs.delete(oldestKey)
			}
			unconfirmedFirstPairs.set(tokenHash, { device, expiresAt: t + UNCONFIRMED_TTL_MS })
		} else {
			state.devices.push(device)
			if (!state.gate_closed_at) {
				state.gate_closed_at = new Date(t).toISOString()
			}
			save()
		}

		return {
			token,
			unconfirmed: isFirstBrowserPair,
			device: formatPublicDevice(device, device.id)
		}
	}

	function listDevices(currentId = null) {
		pruneUnconfirmed()
		return {
			gate_closed: isGated(),
			gate_closed_at: state.gate_closed_at,
			devices: state.devices.map((d) => formatPublicDevice(d, currentId))
		}
	}

	function updateDevice(id, patch = {}) {
		const device = state.devices.find((d) => d.id === id)
		if (!device) return null
		if (patch.label !== undefined) {
			device.label = normalizeLabel(patch.label, device.label)
		}
		if (patch.color && DEVICE_COLORS.includes(patch.color)) {
			device.color = patch.color
		}
		save()
		return formatPublicDevice(device, null)
	}

	function notifyRevoke(id) {
		const set = revokeListeners.get(id)
		if (!set) return
		revokeListeners.delete(id)
		for (const fn of set) {
			try {
				fn()
			} catch {
				/* isolate */
			}
		}
	}

	function revokeDevice(id) {
		const idx = state.devices.findIndex((d) => d.id === id)
		if (idx === -1) return false
		state.devices.splice(idx, 1)
		// Keep gate_closed_at set once closed (Ovis one-way gate)
		save()
		notifyRevoke(id)
		return true
	}

	function onRevoke(deviceId, listener) {
		if (!deviceId) return () => {}
		if (!revokeListeners.has(deviceId)) revokeListeners.set(deviceId, new Set())
		revokeListeners.get(deviceId).add(listener)
		return () => {
			const set = revokeListeners.get(deviceId)
			if (!set) return
			set.delete(listener)
			if (set.size === 0) revokeListeners.delete(deviceId)
		}
	}

	function buildCookieHeader(token, req) {
		const isHttps =
			String(req?.headers?.['x-forwarded-proto'] || '').toLowerCase() === 'https' ||
			Boolean(req?.socket?.encrypted)
		const parts = [
			`${DEVICE_COOKIE_NAME}=${encodeURIComponent(token)}`,
			'Path=/',
			'HttpOnly',
			'SameSite=Strict',
			'Max-Age=31536000'
		]
		if (isHttps) parts.push('Secure')
		return parts.join('; ')
	}

	load()

	return {
		authenticateRequest,
		startPairing,
		cancelPairing,
		getPairingStatus,
		redeemPairingCode,
		listDevices,
		updateDevice,
		revokeDevice,
		onRevoke,
		buildCookieHeader,
		isGated,
		reload: load
	}
}
