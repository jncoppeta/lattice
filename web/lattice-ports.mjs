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

export function isValidPort(value) {
	const n = Number(value)
	return Number.isInteger(n) && n >= 1 && n <= 65535
}

export function normalizePort(value, fallback = DEFAULT_LATTICE_PORT) {
	return isValidPort(value) ? Number(value) : fallback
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
	return {
		listen_port: normalizePort(saved.listen_port),
		default_remote_port: normalizePort(saved.default_remote_port)
	}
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
