/**
 * Ovis-inspired device enrollment, 6-digit pairing codes, unique device colors,
 * and SQLite-backed device registry (`lattice-db.mjs` via built-in `node:sqlite`).
 *
 * Security & durability properties adopted from Ovis:
 * - 6-digit zero-padded pairing code (`crypto.randomInt`) + 32-hex pairing ID
 * - Dual-clock 10-minute TTL (wall clock + monotonic `performance.now()`)
 * - Constant-time digit comparison (`crypto.timingSafeEqual`), single-use, max 5 attempts
 * - SHA-256 hashed device tokens stored atomically in zero-dependency SQLite (`0600`)
 * - Revoked token tombstones (`revoked_tokens`) so any removed browser ALWAYS hits the
 *   6-digit registration prompt when navigating back (even on loopback!)
 * - One-way `gate_closed_at` (revoking all devices keeps remote gate closed)
 * - Unconfirmed first-pair buffer: first browser pairing does not close the gate until
 *   the browser sends the `lattice_device` cookie back on a follow-up request
 * - Unique high-contrast presence color assigned deterministically on device enrollment
 * - Live revocation callbacks so active WebSockets close immediately (`1008`) on revoke
 */

import crypto from 'node:crypto'
import path from 'node:path'
import { createLatticeDb, defaultWebDbPath } from './lattice-db.mjs'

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

export function isLoopbackAddress(addr) {
	const raw = String(addr || '').trim()
	return raw === '127.0.0.1' || raw === '::1' || raw === '::ffff:127.0.0.1'
}

export function isLoopbackAuthority(hostHeader) {
	const raw = String(hostHeader || '').trim().toLowerCase()
	if (!raw || raw.includes('@') || raw.includes('/')) return false
	const m = /^(\[[0-9a-f:.]+\]|[a-z0-9.-]+)(?::\d{1,5})?$/.exec(raw)
	if (!m) return false
	const name = m[1].replace(/\.$/, '')
	return (
		name === 'localhost' ||
		name.endsWith('.localhost') ||
		name === '[::1]' ||
		/^127(?:\.\d{1,3}){3}$/.test(name) ||
		/^\[::ffff:127(?:\.\d{1,3}){3}\]$/.test(name)
	)
}

const PROXY_FORWARDING_HEADERS = [
	'x-forwarded-for',
	'x-forwarded-host',
	'x-forwarded-proto',
	'x-forwarded-port',
	'x-forwarded-server',
	'x-forwarded-scheme',
	'x-original-forwarded-for',
	'x-real-ip',
	'forwarded',
	'via',
	'cf-connecting-ip',
	'true-client-ip',
	'x-client-ip',
	'fly-client-ip',
	'x-envoy-external-address',
	'cdn-loop',
	'tailscale-user-login',
	'tailscale-funnel-request'
]

export function isDirectLoopbackRequest(req) {
	const isLocalWebSock = req?._latticeWebSock === true
	const remote = req?.socket?.remoteAddress || ''
	if (!isLocalWebSock && !isLoopbackAddress(remote)) return false
	const h = req?.headers || {}
	for (const header of PROXY_FORWARDING_HEADERS) {
		if (h[header] !== undefined && String(h[header]).trim() !== '') {
			return false
		}
	}
	return isLoopbackAuthority(h.host)
}

export function createDeviceRegistry({
	db = null,
	dbPath = null,
	filePath = defaultDevicesFile(),
	now = () => Date.now(),
	mono = () => performance.now(),
	allowOpenGate = false,
	strictLocalhostAuth = false,
	hostTokenManager = null
} = {}) {
	const resolvedDbPath =
		dbPath ||
		(db
			? db.dbPath
			: filePath && filePath !== defaultDevicesFile()
				? path.join(path.dirname(filePath), `${path.basename(filePath, path.extname(filePath))}.sqlite`)
				: defaultWebDbPath())

	const ownsDb = !db
	const store = db || createLatticeDb({ dbPath: resolvedDbPath, now })

	if (filePath) {
		store.migrateLegacyDevicesJson(filePath)
	}

	let pending = null // { id, code, createdAt, expiresAt, deadlineMono, attempts }
	let codeIssuedAt = []
	let failedRedemptionsAt = []
	const failedRedemptionsByIp = new Map() // ip -> number[] (per-IP rate limit prevents global DoS)
	const unconfirmedFirstPairs = new Map() // tokenHash -> { device, expiresAt }
	const revokeListeners = new Map() // deviceId -> Set<() => void>
	const lastSeenWrittenAt = new Map()

	function isGated() {
		const closedAt = store.getMeta('gate_closed_at')
		if (closedAt) return true
		return store.listDevices().length > 0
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

		const devices = store.listDevices()
		for (const d of devices) {
			if (!d.token_hash || d.token_hash.length !== h.length) continue
			if (crypto.timingSafeEqual(Buffer.from(d.token_hash, 'utf8'), Buffer.from(h, 'utf8'))) {
				const t = now()
				const prevWrite = lastSeenWrittenAt.get(d.id) || 0
				if (t - prevWrite >= LAST_SEEN_WRITE_MS) {
					const iso = new Date(t).toISOString()
					d.last_seen_at = iso
					lastSeenWrittenAt.set(d.id, t)
					try {
						store.touchDeviceLastSeen(d.id, iso)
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
			const iso = new Date(now()).toISOString()
			const confirmed = {
				...pendingEntry.device,
				last_seen_at: iso
			}
			store.insertDevice(confirmed)
			if (!store.getMeta('gate_closed_at')) {
				store.setMeta('gate_closed_at', iso)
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
				pairing_required: false,
				revoked: false
			}
		}

		// If this browser holds a revoked device cookie, ALWAYS require re-registration with a code
		// (even on loopback), so removing a browser from the registered list locks it out immediately!
		if (rawToken && rawToken.length >= 16 && store.isTokenRevoked(hashToken(rawToken))) {
			return {
				authenticated: false,
				via: null,
				device: null,
				gate_closed: true,
				pairing_required: true,
				revoked: true
			}
		}

		const authHeader = String(req?.headers?.authorization || '').trim()
		if (/^Bearer\s+/i.test(authHeader) && hostTokenManager) {
			const bearer = authHeader.replace(/^Bearer\s+/i, '').trim()
			if (hostTokenManager.verifyBearerToken(bearer)) {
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
					pairing_required: false,
					revoked: false
				}
			}
		}

		if (isDirectLoopbackRequest(req)) {
			const isUds = req?._latticeWebSock === true
			const isMtlsAuthorized = req?.socket?.encrypted === true && req?.socket?.authorized === true
			if (!strictLocalhostAuth || isUds || isMtlsAuthorized) {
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
					pairing_required: false,
					revoked: false
				}
			}
			return {
				authenticated: false,
				via: null,
				device: null,
				gate_closed: true,
				pairing_required: true,
				localhost_token_required: true,
				revoked: false
			}
		}

		// Before any device has enrolled (gate open), only allow unauthenticated open access when
		// `allowOpenGate` is enabled (loopback default; non-loopback binds fail closed until paired!).
		if (!isGated() && allowOpenGate) {
			return {
				authenticated: true,
				via: 'open',
				device: null,
				gate_closed: false,
				pairing_required: false,
				revoked: false
			}
		}

		return {
			authenticated: false,
			via: null,
			device: null,
			gate_closed: true,
			pairing_required: true,
			revoked: false
		}
	}

	function startPairing() {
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

	function createEnrolledDeviceRecord({ label, kind, userAgent = '', t = now() }) {
		const token = crypto.randomBytes(32).toString('hex')
		const tokenHash = hashToken(token)
		const allKnown = [
			...store.listDevices(),
			...Array.from(unconfirmedFirstPairs.values()).map((u) => u.device)
		]
		const resolvedLabel = normalizeLabel(label || inferBrowserLabel(userAgent), 'Device')
		const resolvedKind = inferDeviceKind(kind, userAgent, resolvedLabel)
		const iso = new Date(t).toISOString()
		const device = {
			id: crypto.randomBytes(8).toString('hex'),
			label: resolvedLabel,
			kind: resolvedKind,
			color: pickNextColor(allKnown),
			token_hash: tokenHash,
			user_agent: String(userAgent || '').slice(0, 240),
			created_at: iso,
			last_seen_at: iso
		}
		return { token, tokenHash, device }
	}

	function redeemPairingCode({ code, label, kind, userAgent = '', confirmImmediately = false, clientIp = '' }) {
		const t = now()
		const ipKey = String(clientIp || 'unknown').trim() || 'unknown'
		const ipArr = (failedRedemptionsByIp.get(ipKey) || []).filter((ts) => t - ts < PAIR_RATE_WINDOW_MS)
		if (ipArr.length >= MAX_CODE_ATTEMPTS * 2) {
			failedRedemptionsByIp.set(ipKey, ipArr)
			const retryAfter = Math.max(1, Math.ceil((PAIR_RATE_WINDOW_MS - (t - ipArr[0])) / 1000))
			const err = new Error('Too many failed pairing attempts; wait a few minutes and try again.')
			err.status = 429
			err.retryAfter = retryAfter
			throw err
		}
		failedRedemptionsAt = failedRedemptionsAt.filter((ts) => t - ts < PAIR_RATE_WINDOW_MS)
		if (failedRedemptionsAt.length >= MAX_FAILED_PAIRS_PER_WINDOW * 5) {
			const retryAfter = Math.max(1, Math.ceil((PAIR_RATE_WINDOW_MS - (t - failedRedemptionsAt[0])) / 1000))
			const err = new Error('Too many failed pairing attempts; wait a few minutes and try again.')
			err.status = 429
			err.retryAfter = retryAfter
			throw err
		}

		const recordFailure = () => {
			failedRedemptionsAt.push(t)
			ipArr.push(t)
			if (!failedRedemptionsByIp.has(ipKey) && failedRedemptionsByIp.size >= 1024) {
				const oldest = failedRedemptionsByIp.keys().next().value
				if (oldest !== undefined) failedRedemptionsByIp.delete(oldest)
			}
			failedRedemptionsByIp.set(ipKey, ipArr)
		}

		prunePending()
		const digits = String(code || '').replace(/\D/g, '')
		if (!pending || digits.length !== 6) {
			recordFailure()
			const err = new Error('Invalid or expired pairing code. Generate a new code on the host.')
			err.status = 401
			throw err
		}

		const ok = crypto.timingSafeEqual(Buffer.from(digits, 'utf8'), Buffer.from(pending.code, 'utf8'))
		if (!ok) {
			pending.attempts += 1
			recordFailure()
			if (pending.attempts >= MAX_CODE_ATTEMPTS) {
				pending = null
			}
			const err = new Error('Invalid or expired pairing code. Generate a new code on the host.')
			err.status = 401
			throw err
		}

		// Valid single-use code! Void immediately.
		pending = null

		const { token, tokenHash, device } = createEnrolledDeviceRecord({ label, kind, userAgent, t })
		const isFirstBrowserPair = !isGated() && !confirmImmediately
		if (isFirstBrowserPair) {
			pruneUnconfirmed()
			if (unconfirmedFirstPairs.size >= 8) {
				const oldestKey = unconfirmedFirstPairs.keys().next().value
				if (oldestKey) unconfirmedFirstPairs.delete(oldestKey)
			}
			unconfirmedFirstPairs.set(tokenHash, { device, expiresAt: t + UNCONFIRMED_TTL_MS })
		} else {
			store.insertDevice(device)
			if (!store.getMeta('gate_closed_at')) {
				store.setMeta('gate_closed_at', new Date(t).toISOString())
			}
		}

		return {
			token,
			unconfirmed: isFirstBrowserPair,
			device: formatPublicDevice(device, device.id)
		}
	}

	/**
	 * Enrolls an already-authenticated local browser (e.g. Chrome on this host) as a first-class
	 * named device in SQLite so it gets its own isolated device settings & revocable identity.
	 * MUST only be called when `authenticateRequest(req).via === 'local'`.
	 */
	function enrollLocalBrowser({ label, kind, userAgent = '' } = {}) {
		const t = now()
		const { token, device } = createEnrolledDeviceRecord({ label, kind, userAgent, t })
		store.insertDevice(device)
		if (!store.getMeta('gate_closed_at')) {
			store.setMeta('gate_closed_at', new Date(t).toISOString())
		}
		return {
			token,
			device: formatPublicDevice(device, device.id)
		}
	}

	function listDevices(currentId = null) {
		pruneUnconfirmed()
		const devices = store.listDevices()
		return {
			gate_closed: isGated(),
			gate_closed_at: store.getMeta('gate_closed_at'),
			devices: devices.map((d) => formatPublicDevice(d, currentId))
		}
	}

	function updateDevice(id, patch = {}) {
		const existing = store.getDeviceById(id)
		if (!existing) return null
		const nextLabel = patch.label !== undefined ? normalizeLabel(patch.label, existing.label) : existing.label
		const nextColor = patch.color && DEVICE_COLORS.includes(patch.color) ? patch.color : existing.color
		store.updateDevice(id, { label: nextLabel, color: nextColor })
		return formatPublicDevice({ ...existing, label: nextLabel, color: nextColor }, null)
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
		const removed = store.deleteDeviceAndRecordRevoked(id, new Date(now()).toISOString())
		if (!removed) return false
		// Keep gate_closed_at set once closed (Ovis one-way gate)
		if (!store.getMeta('gate_closed_at')) {
			store.setMeta('gate_closed_at', new Date(now()).toISOString())
		}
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

	function isHttpsRequest(req) {
		if (req?.socket?.encrypted) return true
		const firstProto = String(req?.headers?.['x-forwarded-proto'] || '')
			.split(',')[0]
			.trim()
			.toLowerCase()
		if (firstProto === 'https' && (process.env.LATTICE_TRUST_PROXY === '1' || isLoopbackAddress(req?.socket?.remoteAddress))) {
			return true
		}
		return false
	}

	function buildCookieHeader(token, req) {
		const isHttps = isHttpsRequest(req)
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

	function buildClearCookieHeader(req) {
		const isHttps = isHttpsRequest(req)
		const parts = [
			`${DEVICE_COOKIE_NAME}=`,
			'Path=/',
			'HttpOnly',
			'SameSite=Strict',
			'Max-Age=0'
		]
		if (isHttps) parts.push('Secure')
		return parts.join('; ')
	}

	return {
		db: store,
		authenticateRequest,
		startPairing,
		cancelPairing,
		getPairingStatus,
		redeemPairingCode,
		enrollLocalBrowser,
		listDevices,
		updateDevice,
		revokeDevice,
		onRevoke,
		buildCookieHeader,
		buildClearCookieHeader,
		isGated,
		close: () => {
			if (ownsDb) store.close()
		}
	}
}
