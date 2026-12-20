/**
 * Start the daemon packaged in the `lattice` CLI when this Web UI is the
 * only Lattice process on the machine (ADR-0022). systemd units set
 * `LATTICE_SKIP_DAEMON_START=1` so they remain the owner of the daemon.
 */
import fs from 'node:fs'
import net from 'node:net'
import path from 'node:path'
import { spawn } from 'node:child_process'
import { defaultRuntimeDir } from './pty-raw.mjs'
import { resolveLatticeCliBinary, withMacOsPathEnv } from './tailcat-host.mjs'
import { connectDaemonControl, readMtlsDiscovery, socketReadyEvent } from './tls-config.mjs'

export function controlSockPath(runtimeDir = defaultRuntimeDir()) {
	return path.join(runtimeDir, 'control.sock')
}

export function probeDaemon(runtimeDir = defaultRuntimeDir(), timeoutMs = 400) {
	return new Promise((resolve) => {
		let disc = null
		try {
			disc = readMtlsDiscovery(runtimeDir)
		} catch {
			// Symlinked or invalid mtls.json fails closed
			resolve(false)
			return
		}
		const envMtls =
			process.env.LATTICE_MTLS === '1' ||
			process.env.LATTICE_MTLS === 'true' ||
			process.env.LATTICE_MTLS_REQUIRED === '1' ||
			process.env.LATTICE_MTLS_REQUIRED === 'true'
		const useMtls = Boolean(disc?.control_tls_port || disc?.required || envMtls)

		let sock
		try {
			sock = useMtls
				? connectDaemonControl(runtimeDir)
				: net.createConnection(controlSockPath(runtimeDir))
		} catch {
			resolve(false)
			return
		}

		let settled = false
		const done = (ok) => {
			if (settled) return
			settled = true
			try {
				sock.destroy()
			} catch {
				/* ignore */
			}
			resolve(ok)
		}
		const effectiveTimeout = sock.encrypted ? Math.max(timeoutMs, 1000) : timeoutMs
		sock.setTimeout(effectiveTimeout)
		sock.once(socketReadyEvent(sock), () => done(true))
		sock.once('error', () => done(false))
		sock.once('timeout', () => done(false))
	})
}

function sleep(ms) {
	return new Promise((resolve) => setTimeout(resolve, ms))
}

/**
 * @returns {Promise<{ started: boolean, skipped: boolean, timedOut?: boolean, pid?: number }>}
 */
export async function ensureLocalDaemon(opts = {}) {
	const runtimeDir = opts.runtimeDir || defaultRuntimeDir()
	const timeoutMs = opts.timeoutMs || 10_000
	const skipStart = process.env.LATTICE_SKIP_DAEMON_START === '1' || opts.skipStart === true

	if (await probeDaemon(runtimeDir)) {
		return { started: false, skipped: skipStart }
	}

	if (skipStart) {
		const deadline = Date.now() + timeoutMs
		while (Date.now() < deadline) {
			if (await probeDaemon(runtimeDir)) return { started: false, skipped: true }
			await sleep(100)
		}
		return { started: false, skipped: true, timedOut: true }
	}

	const bin = resolveLatticeCliBinary()
	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	const logPath = path.join(runtimeDir, 'lattice-daemon.log')
	try {
		if (fs.lstatSync(logPath).isSymbolicLink()) {
			throw new Error(`refusing to open symlinked daemon log: ${logPath}`)
		}
	} catch (err) {
		if (err?.code !== 'ENOENT') throw err
	}
	const logFd = fs.openSync(logPath, 'a', 0o600)
	try {
		fs.chmodSync(logPath, 0o600)
	} catch {
		/* ignore */
	}
	const args = ['daemon', 'start', '--tui-only', '--runtime-dir', runtimeDir]
	const dataDir = opts.dataDir || process.env.LATTICE_DATA_DIR
	if (dataDir) args.push('--data-dir', dataDir)
	const harness = opts.harness || process.env.LATTICE_ORCHESTRATOR_HARNESS
	if (harness) args.push('--orchestrator-harness', harness)
	if (process.env.LATTICE_NO_ORCHESTRATOR_BOOTSTRAP !== '0') {
		args.push('--no-orchestrator-bootstrap')
	}
	if (
		process.env.LATTICE_MTLS === '1' ||
		process.env.LATTICE_MTLS === 'true' ||
		opts.mtls === true
	) {
		args.push('--mtls')
	}
	if (
		process.env.LATTICE_MTLS_REQUIRED === '1' ||
		process.env.LATTICE_MTLS_REQUIRED === 'true' ||
		opts.mtlsRequired === true
	) {
		args.push('--mtls-required')
	}

	const child = spawn(bin, args, {
		detached: true,
		stdio: ['ignore', logFd, logFd],
		env: withMacOsPathEnv(process.env)
	})
	child.unref()
	fs.closeSync(logFd)

	const deadline = Date.now() + timeoutMs
	while (Date.now() < deadline) {
		if (await probeDaemon(runtimeDir)) {
			return { started: true, skipped: false, pid: child.pid }
		}
		await sleep(100)
	}
	console.warn(`lattice: bundled daemon did not come up within ${timeoutMs}ms (log: ${logPath})`)
	return { started: true, skipped: false, timedOut: true, pid: child.pid }
}
