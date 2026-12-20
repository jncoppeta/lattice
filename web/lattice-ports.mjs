/**
 * Lattice port settings (ADR-0022).
 *
 * One port per computer: the Web UI listens on it, the all-in-one `lattice`
 * CLI's host API listens on it, and remote connections forward to it. The
 * default is 3478 (STUN/TURN), which outbound firewalls almost never block.
 *
 * Resolution for this server's listening port: `PORT` env > saved setting
 * (`<state>/web/network.json`, edited from the gear menu) > 3478.
 * If the port changes, the CLI on this computer needs `--web-port <port>`
 * (or `LATTICE_WEB_PORT`) and remote CLIs serving this UI are unaffected.
 */
import fs from 'node:fs'
import path from 'node:path'

export const DEFAULT_LATTICE_PORT = 3478
export const DEFAULT_MTLS_PORT = DEFAULT_LATTICE_PORT + 1
export const DEFAULT_AUTO_REMOVE_OFFLINE_HOURS = 96

export function isValidPort(value) {
	const n = Number(value)
	return Number.isInteger(n) && n >= 1 && n <= 65535
}

export function isValidMtlsPort(value, listenPort = DEFAULT_LATTICE_PORT) {
	const n = Number(value)
	return (
		Number.isInteger(n) &&
		n >= 1024 &&
		n <= 65535 &&
		n !== 22 &&
		n !== Number(listenPort)
	)
}

export function isValidOfflineHours(value) {
	const n = Number(value)
	return Number.isFinite(n) && n >= 1 && n <= 8760
}

export function normalizePort(value, fallback = DEFAULT_LATTICE_PORT) {
	return isValidPort(value) ? Number(value) : fallback
}

export function normalizeOfflineHours(value, fallback = DEFAULT_AUTO_REMOVE_OFFLINE_HOURS) {
	return isValidOfflineHours(value) ? Math.round(Number(value)) : fallback
}

function stateDir() {
	return (
		process.env.LATTICE_STATE_DIR ||
		path.join(process.env.XDG_STATE_HOME || path.join(process.env.HOME || '/tmp', '.local/state'), 'lattice')
	)
}

export function networkSettingsPath() {
	return process.env.LATTICE_NETWORK_SETTINGS || path.join(stateDir(), 'web', 'network.json')
}

export function readNetworkSettings() {
	let saved = {}
	try {
		saved = JSON.parse(fs.readFileSync(networkSettingsPath(), 'utf8')) || {}
	} catch {
		saved = {}
	}
	const listen_port = normalizePort(saved.listen_port)
	const out = {
		listen_port,
		default_remote_port: normalizePort(saved.default_remote_port),
		auto_remove_offline_enabled:
			typeof saved.auto_remove_offline_enabled === 'boolean' ? saved.auto_remove_offline_enabled : true,
		auto_remove_offline_hours: normalizeOfflineHours(saved.auto_remove_offline_hours)
	}
	if (typeof saved.mtls_enabled === 'boolean') out.mtls_enabled = saved.mtls_enabled
	if (typeof saved.mtls_required === 'boolean') out.mtls_required = saved.mtls_required
	if (isValidMtlsPort(saved.mtls_port, listen_port)) out.mtls_port = Number(saved.mtls_port)
	if (typeof saved.mtls_default_for_peers === 'boolean') {
		out.mtls_default_for_peers = saved.mtls_default_for_peers
	}
	if (typeof saved.mtls_strict_web === 'boolean') out.mtls_strict_web = saved.mtls_strict_web
	if (typeof saved.pqc_required === 'boolean') out.pqc_required = saved.pqc_required
	if (typeof saved.mtls_tls_dir === 'string' && saved.mtls_tls_dir.trim()) {
		out.mtls_tls_dir = saved.mtls_tls_dir.trim()
	}
	return out
}

export function writeNetworkSettings(patch = {}) {
	const current = readNetworkSettings()
	const next = { ...current }
	for (const key of ['listen_port', 'default_remote_port']) {
		if (patch[key] === undefined || patch[key] === null || patch[key] === '') continue
		if (!isValidPort(patch[key])) {
			const err = new Error(`${key} must be a port number between 1 and 65535`)
			err.status = 400
			throw err
		}
		next[key] = Number(patch[key])
	}
	if (patch.auto_remove_offline_enabled !== undefined) {
		next.auto_remove_offline_enabled = Boolean(patch.auto_remove_offline_enabled)
	}
	if (patch.auto_remove_offline_hours !== undefined && patch.auto_remove_offline_hours !== null && patch.auto_remove_offline_hours !== '') {
		if (!isValidOfflineHours(patch.auto_remove_offline_hours)) {
			const err = new Error('auto_remove_offline_hours must be between 1 and 8760 hours')
			err.status = 400
			throw err
		}
		next.auto_remove_offline_hours = Math.round(Number(patch.auto_remove_offline_hours))
	}
	for (const boolKey of ['mtls_enabled', 'mtls_required', 'mtls_default_for_peers', 'mtls_strict_web', 'pqc_required']) {
		if (patch[boolKey] !== undefined) {
			next[boolKey] = Boolean(patch[boolKey])
		}
	}
	if (patch.mtls_port !== undefined) {
		if (patch.mtls_port === null || patch.mtls_port === '') {
			delete next.mtls_port
		} else {
			if (!isValidMtlsPort(patch.mtls_port, next.listen_port)) {
				const err = new Error(
					'mtls_port must be an integer between 1024 and 65535, not 22, and must not equal listen_port'
				)
				err.status = 400
				throw err
			}
			next.mtls_port = Number(patch.mtls_port)
		}
	} else if (next.mtls_port !== undefined && !isValidMtlsPort(next.mtls_port, next.listen_port)) {
		const err = new Error('listen_port cannot equal configured mtls_port')
		err.status = 400
		throw err
	}
	if (patch.mtls_tls_dir !== undefined) {
		if (patch.mtls_tls_dir === null || String(patch.mtls_tls_dir).trim() === '') {
			delete next.mtls_tls_dir
		} else {
			const cleanDir = String(patch.mtls_tls_dir).trim()
			if (cleanDir.includes('\0') || cleanDir.length > 512) {
				const err = new Error('mtls_tls_dir must be a valid filesystem path')
				err.status = 400
				throw err
			}
			next.mtls_tls_dir = cleanDir
		}
	}
	const file = networkSettingsPath()
	fs.mkdirSync(path.dirname(file), { recursive: true })
	const tmp = `${file}.${process.pid}.tmp`
	fs.writeFileSync(tmp, JSON.stringify(next, null, 2) + '\n', { mode: 0o600 })
	fs.renameSync(tmp, file)
	return next
}

/** The port this server should listen on. */
export function resolveListenPort() {
	if (isValidPort(process.env.PORT)) return Number(process.env.PORT)
	return readNetworkSettings().listen_port
}

/** Default port to connect to on remote computers when none is given. */
export function defaultRemotePort() {
	return readNetworkSettings().default_remote_port
}
