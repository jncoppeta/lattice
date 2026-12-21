/**
 * Single Active Controller Lock & Per-Boot Loopback Host Token (`web/controller-lock.mjs`).
 *
 * Enforces ADR-0024:
 *   1. Single-Controller Exclusivity across ALL remote transports (Tailcat + SSH + Hub relay):
 *      at most one remote UI controller may hold an active control session at any time.
 *      Any second peer attempting to connect receives HTTP 409 CONTROLLER_OCCUPIED.
 *   2. Per-boot 256-bit `host.token` (`0600`, symlink-rejected) + single-use browser
 *      bootstrap nonce to eliminate implicit TCP `127.0.0.1` auto-admin when strict
 *      localhost auth is enabled.
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'

export const DEFAULT_CONTROLLER_LEASE_TTL_MS = 30_000
export const DEFAULT_BOOTSTRAP_NONCE_TTL_MS = 5 * 60 * 1000

function timingSafeStrEq(a, b) {
	if (typeof a !== 'string' || typeof b !== 'string' || !a || !b) return false
	const ba = Buffer.from(a, 'utf8')
	const bb = Buffer.from(b, 'utf8')
	if (ba.length !== bb.length) return false
	return crypto.timingSafeEqual(ba, bb)
}

/**
 * Generates and atomically persists `<runtimeDir>/host.token` (`0600`, symlink-rejected)
 * along with a single-use browser bootstrap nonce.
 */
export function createHostTokenManager({ runtimeDir, now = () => Date.now() } = {}) {
	const token = crypto.randomBytes(32).toString('hex')
	const bootstrapNonce = crypto.randomBytes(24).toString('base64url')
	let bootstrapUsed = false
	const bootstrapExpiresAt = now() + DEFAULT_BOOTSTRAP_NONCE_TTL_MS
	let tokenPath = null

	if (runtimeDir) {
		try {
			fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
			tokenPath = path.join(runtimeDir, 'host.token')
			try {
				const st = fs.lstatSync(tokenPath)
				if (st.isSymbolicLink()) {
					throw new Error(`refusing to overwrite symlinked host.token: ${tokenPath}`)
				}
			} catch (err) {
				if (err?.code !== 'ENOENT') throw err
			}
			const tmp = path.join(runtimeDir, `.host.token.${process.pid}.tmp`)
			fs.writeFileSync(tmp, `${token}\n`, { mode: 0o600 })
			fs.renameSync(tmp, tokenPath)
			try {
				fs.chmodSync(tokenPath, 0o600)
			} catch {
				/* best effort */
			}
		} catch {
			tokenPath = null
		}
	}

	return {
		tokenPath,
		verifyBearerToken(candidate) {
			return timingSafeStrEq(String(candidate || '').trim(), token)
		},
		consumeBootstrapNonce(candidate) {
			if (bootstrapUsed || now() > bootstrapExpiresAt) return false
			if (!timingSafeStrEq(String(candidate || '').trim(), bootstrapNonce)) return false
			bootstrapUsed = true
			return true
		},
		getBootstrapNonceForBanner() {
			return bootstrapUsed ? null : bootstrapNonce
		}
	}
}

/**
 * Enforces strict single active remote controller exclusivity across Tailcat, SSH, and Hub relays.
 */
export function createControllerLock({
	maxControllers = 1,
	leaseTtlMs = DEFAULT_CONTROLLER_LEASE_TTL_MS,
	allowTakeover = false,
	now = () => Date.now(),
	onEvent = null
} = {}) {
	let activeLease = null // { controllerId, label, certFp, leaseToken, claimedAt, lastHeartbeatAt, expiresAt }

	function emit(event, detail) {
		if (typeof onEvent === 'function') {
			try {
				onEvent(event, detail)
			} catch {
				/* never break auth path on listener failure */
			}
		}
	}

	function pruneIfExpired() {
		if (activeLease && now() > activeLease.expiresAt) {
			const prev = activeLease
			activeLease = null
			emit('controller.lease_expired', { controller_id: prev.controllerId, label: prev.label })
		}
	}

	function matchesOwner(lease, { controllerId, certFp }) {
		if (!lease || !controllerId) return false
		if (lease.controllerId !== controllerId) return false
		if (lease.certFp && certFp && lease.certFp !== certFp) return false
		return true
	}

	function claim({ controllerId, label = null, certFp = null, forceTakeover = false } = {}) {
		pruneIfExpired()
		const cid = String(controllerId || '').trim().slice(0, 160)
		if (!cid) {
			return { ok: false, status: 400, code: 'INVALID_CONTROLLER_ID', error: 'controller_id required' }
		}
		const t = now()
		if (maxControllers <= 0) {
			return {
				ok: false,
				status: 403,
				code: 'REMOTE_CONTROLLERS_DISABLED',
				error: 'Remote controllers are disabled on this host'
			}
		}
		if (activeLease && !matchesOwner(activeLease, { controllerId: cid, certFp })) {
			if (!(allowTakeover && forceTakeover)) {
				emit('controller.rejected_occupied', {
					attempted_id: cid,
					active_id: activeLease.controllerId,
					active_label: activeLease.label
				})
				return {
					ok: false,
					status: 409,
					code: 'CONTROLLER_OCCUPIED',
					error: `Another UI controller (${activeLease.label || activeLease.controllerId}) already holds the active session lock on this host`,
					active_controller: {
						label: activeLease.label,
						expires_in_ms: Math.max(0, activeLease.expiresAt - t)
					}
				}
			}
			emit('controller.takeover', {
				previous_id: activeLease.controllerId,
				new_id: cid
			})
			activeLease = null
		}
		if (activeLease && matchesOwner(activeLease, { controllerId: cid, certFp })) {
			activeLease.lastHeartbeatAt = t
			activeLease.expiresAt = t + leaseTtlMs
			if (label) activeLease.label = String(label).slice(0, 80)
			return {
				ok: true,
				status: 200,
				lease_token: activeLease.leaseToken,
				controller_id: activeLease.controllerId,
				expires_at: activeLease.expiresAt,
				ttl_ms: leaseTtlMs
			}
		}
		const leaseToken = crypto.randomBytes(24).toString('hex')
		activeLease = {
			controllerId: cid,
			label: label ? String(label).slice(0, 80) : cid,
			certFp: certFp || null,
			leaseToken,
			claimedAt: t,
			lastHeartbeatAt: t,
			expiresAt: t + leaseTtlMs
		}
		emit('controller.claimed', { controller_id: cid, label: activeLease.label, cert_fp: certFp || null })
		return {
			ok: true,
			status: 200,
			lease_token: leaseToken,
			controller_id: cid,
			expires_at: activeLease.expiresAt,
			ttl_ms: leaseTtlMs
		}
	}

	function authorizeRemoteRequest({ controllerId, label = null, certFp = null, leaseToken = null } = {}) {
		pruneIfExpired()
		if (maxControllers <= 0) {
			return { ok: false, status: 403, code: 'REMOTE_CONTROLLERS_DISABLED', error: 'Remote controllers disabled' }
		}
		const cid = String(controllerId || '').trim().slice(0, 160)
		if (!cid) return { ok: true, status: 200 }
		if (!activeLease) {
			return claim({ controllerId: cid, label, certFp })
		}
		if (matchesOwner(activeLease, { controllerId: cid, certFp })) {
			if (leaseToken && !timingSafeStrEq(leaseToken, activeLease.leaseToken)) {
				return { ok: false, status: 403, code: 'INVALID_CONTROLLER_LEASE', error: 'Invalid controller lease token' }
			}
			const t = now()
			activeLease.lastHeartbeatAt = t
			activeLease.expiresAt = t + leaseTtlMs
			return { ok: true, status: 200, lease_token: activeLease.leaseToken }
		}
		emit('controller.rejected_occupied', {
			attempted_id: cid,
			active_id: activeLease.controllerId,
			active_label: activeLease.label
		})
		return {
			ok: false,
			status: 409,
			code: 'CONTROLLER_OCCUPIED',
			error: `Another UI controller (${activeLease.label || 'active session'}) already holds the active session lock on this host`
		}
	}

	function release({ controllerId, leaseToken } = {}) {
		pruneIfExpired()
		if (!activeLease) return { ok: true, released: false }
		if (
			activeLease.controllerId !== controllerId ||
			(leaseToken && !timingSafeStrEq(leaseToken, activeLease.leaseToken))
		) {
			return { ok: false, status: 403, error: 'Cannot release another controller lease' }
		}
		const prev = activeLease
		activeLease = null
		emit('controller.released', { controller_id: prev.controllerId })
		return { ok: true, released: true }
	}

	function kick(reason = 'local_operator_kick') {
		const prev = activeLease
		activeLease = null
		if (prev) {
			emit('controller.kicked', { controller_id: prev.controllerId, reason })
		}
		return { ok: true, kicked: Boolean(prev), previous_controller: prev?.label || null }
	}

	function status() {
		pruneIfExpired()
		return {
			single_controller_enabled: maxControllers === 1,
			max_controllers: maxControllers,
			occupied: Boolean(activeLease),
			active: activeLease
				? {
						controller_id: activeLease.controllerId,
						label: activeLease.label,
						has_mtls_cert: Boolean(activeLease.certFp),
						claimed_at: activeLease.claimedAt,
						expires_in_ms: Math.max(0, activeLease.expiresAt - now())
					}
				: null
		}
	}

	function checkIfOccupied({ controllerId, certFp = null, leaseToken = null } = {}) {
		pruneIfExpired()
		if (maxControllers <= 0) {
			return { ok: false, status: 403, code: 'REMOTE_CONTROLLERS_DISABLED', error: 'Remote controllers disabled' }
		}
		if (!activeLease) {
			return { ok: true, status: 200, occupied: false }
		}
		const cid = String(controllerId || '').trim().slice(0, 160)
		if (cid && matchesOwner(activeLease, { controllerId: cid, certFp })) {
			if (leaseToken && !timingSafeStrEq(leaseToken, activeLease.leaseToken)) {
				return { ok: false, status: 403, code: 'INVALID_CONTROLLER_LEASE', error: 'Invalid controller lease token' }
			}
			const t = now()
			activeLease.lastHeartbeatAt = t
			activeLease.expiresAt = t + leaseTtlMs
			return { ok: true, status: 200, occupied: true, lease_token: activeLease.leaseToken }
		}
		emit('controller.rejected_occupied', {
			attempted_id: cid || 'unknown',
			active_id: activeLease.controllerId,
			active_label: activeLease.label
		})
		return {
			ok: false,
			status: 409,
			code: 'CONTROLLER_OCCUPIED',
			error: `Another UI controller (${activeLease.label || 'active session'}) already holds the active session lock on this host`
		}
	}

	return { claim, authorizeRemoteRequest, checkIfOccupied, release, kick, status }
}
