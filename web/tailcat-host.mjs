/**
 * Host Tailcat server manager (`web/tailcat-host.mjs`).
 *
 * 100% native via the embedded Tailcat WireGuard/DERP engine built directly inside
 * the `lattice` CLI binary (`crates/lattice-tailcat`) — ZERO external `tailcat` binary,
 * ZERO Tailscale account or control plane required.
 *
 * Uses:
 *   - Persistent identity key at `$XDG_CONFIG_HOME/lattice/tailcat/<keyName>.json`
 *   - `lattice tailcat serve --standalone --key <keyName> --port <targetPort> [--regenerate]`
 *   - `lattice tailcat forward --bind 127.0.0.1 <tc-addr> <local>:<remote>` (in machine-supervisor)
 */

import { execFile, spawn } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { DEFAULT_LATTICE_PORT, resolveListenPort } from './lattice-ports.mjs'

const DEFAULT_PORT = resolveListenPort()
const DEFAULT_KEY_NAME =
	process.env.LATTICE_TAILCAT_KEY || (DEFAULT_PORT === DEFAULT_LATTICE_PORT ? 'lattice' : `lattice-${DEFAULT_PORT}`)

export function withMacOsPathEnv(env = process.env, { home = env.HOME || os.homedir(), platform = process.platform } = {}) {
	if (platform !== 'darwin') return env
	const extra = [
		path.join(home, '.local', 'bin'),
		path.join(home, '.cargo', 'bin'),
		'/opt/homebrew/bin',
		'/opt/homebrew/sbin',
		'/usr/local/bin',
		'/usr/bin',
		'/bin'
	]
	const existing = String(env.PATH || '')
		.split(path.delimiter)
		.filter(Boolean)
	const seen = new Set(existing)
	const merged = [...existing]
	for (const dir of extra) {
		if (dir && !seen.has(dir)) {
			seen.add(dir)
			merged.push(dir)
		}
	}
	return { ...env, PATH: merged.join(path.delimiter) }
}

let cachedLatticeBin = null
export function resolveLatticeCliBinary() {
	const explicit = String(process.env.LATTICE_BIN || '').trim()
	if (explicit && fs.existsSync(explicit)) return explicit
	if (cachedLatticeBin) return cachedLatticeBin
	const home = process.env.HOME || os.homedir()
	const repoRoot = path.resolve(import.meta.dirname, '..')
	const candidates = [
		path.join(home, '.local', 'bin', 'lattice'),
		path.join(home, '.cargo', 'bin', 'lattice'),
		path.join(repoRoot, 'target', 'release', 'lattice'),
		path.join(repoRoot, 'target', 'debug', 'lattice'),
		'/opt/homebrew/bin/lattice',
		'/usr/local/bin/lattice',
		'/usr/bin/lattice'
	]
	for (const p of candidates) {
		try {
			fs.accessSync(p, fs.constants.X_OK)
			cachedLatticeBin = p
			return p
		} catch {
			/* try next */
		}
	}
	return 'lattice'
}

export function tailcatKeyPath(keyName = DEFAULT_KEY_NAME) {
	const configBase =
		process.env.XDG_CONFIG_HOME || path.join(process.env.HOME || os.homedir(), '.config')
	return path.join(configBase, 'lattice', 'tailcat', `${keyName}.json`)
}

export function tailcatDesiredStatePath(keyName = DEFAULT_KEY_NAME) {
	const configBase =
		process.env.XDG_CONFIG_HOME || path.join(process.env.HOME || os.homedir(), '.config')
	return path.join(configBase, 'lattice', 'tailcat', `${keyName}.desired.json`)
}

function readDesiredTailcatState(keyName = state.keyName) {
	try {
		const raw = fs.readFileSync(tailcatDesiredStatePath(keyName), 'utf8')
		const parsed = JSON.parse(raw)
		return parsed && typeof parsed === 'object' ? parsed : null
	} catch {
		return null
	}
}

function writeDesiredTailcatState(enabled, { keyName = state.keyName, targetPort = lastTargetPort, mtlsPort = lastMtlsPort } = {}) {
	try {
		const p = tailcatDesiredStatePath(keyName)
		fs.mkdirSync(path.dirname(p), { recursive: true, mode: 0o700 })
		const tmp = `${p}.${process.pid}.tmp`
		fs.writeFileSync(
			tmp,
			JSON.stringify({ enabled: Boolean(enabled), targetPort, mtlsPort, updatedAt: Date.now() }, null, 2),
			{ mode: 0o600 }
		)
		fs.renameSync(tmp, p)
	} catch {
		/* best-effort persistence */
	}
}

export function isValidTailcatTarget(raw) {
	const s = String(raw || '').trim()
	if (!s || s.length > 512 || s.startsWith('-')) return false
	if (/\s/.test(s)) return false
	return /^[A-Za-z0-9._-]+$/.test(s) && /[A-Za-z0-9]/.test(s)
}

function execFileAsync(bin, args, timeoutMs = 15_000) {
	return new Promise((resolve, reject) => {
		execFile(bin, args, { timeout: timeoutMs, maxBuffer: 1024 * 1024, env: withMacOsPathEnv(process.env) }, (err, stdout, stderr) => {
			if (err) {
				const detail = String(stderr || stdout || err.message || 'lattice tailcat command failed').trim()
				reject(new Error(detail))
				return
			}
			resolve({ stdout: String(stdout || ''), stderr: String(stderr || '') })
		})
	})
}

let activeChild = null
let connectingPromise = null
let intentionallyDisconnected = false
let reconnectTimer = null
let reconnectAttempts = 0
let lastTargetPort = DEFAULT_PORT
let lastMtlsPort = null
let generation = 0
const statusListeners = new Set()

let state = {
	keyName: DEFAULT_KEY_NAME,
	status: 'idle', // 'idle' | 'connecting' | 'reconnecting' | 'connected' | 'error'
	stage: null,
	address: null,
	ports: [DEFAULT_PORT],
	mtlsPort: null,
	error: null,
	updatedAt: null
}

function emitStatus() {
	const snap = buildStatusSync()
	for (const fn of statusListeners) {
		try {
			fn(snap)
		} catch {
			/* ignore */
		}
	}
}

export function onHostTailcatChange(fn) {
	statusListeners.add(fn)
	return () => statusListeners.delete(fn)
}

function killChild(child) {
	if (!child || child.killed || child.exitCode !== null) return
	try {
		child.kill('SIGTERM')
	} catch {
		/* ignore */
	}
	const t = setTimeout(() => {
		try {
			if (child.exitCode === null) child.kill('SIGKILL')
		} catch {
			/* ignore */
		}
	}, 1500)
	t.unref?.()
}

function hasSavedKey(keyName = state.keyName) {
	try {
		return fs.existsSync(tailcatKeyPath(keyName))
	} catch {
		return false
	}
}

function buildStatusSync() {
	const bin = resolveLatticeCliBinary()
	const available = bin !== 'lattice' || Boolean(activeChild)
	return {
		key_name: state.keyName,
		available,
		engine: 'lattice-native',
		binary: bin,
		status: state.status,
		stage: state.stage,
		connected: Boolean(activeChild) && state.status === 'connected',
		has_identity: hasSavedKey(state.keyName) || Boolean(activeChild),
		address: state.address,
		ports: [...state.ports],
		mtls_port: state.mtlsPort,
		error: state.error,
		updated_at: state.updatedAt
	}
}

export async function getHostTailcatStatus() {
	const snap = buildStatusSync()
	if (!snap.available) {
		try {
			await execFileAsync(snap.binary, ['version'], 3000)
			snap.available = true
		} catch {
			snap.available = false
		}
	}
	return snap
}

function scheduleAutoReconnect() {
	if (intentionallyDisconnected || reconnectTimer) return
	const delay = Math.round(
		Math.min(60_000, 1_500 * Math.pow(2, Math.min(reconnectAttempts, 6))) * (0.75 + Math.random() * 0.5)
	)
	reconnectAttempts += 1
	state = {
		...state,
		status: 'reconnecting',
		stage: `retrying-in-${Math.round(delay / 1000)}s`,
		updatedAt: Date.now()
	}
	emitStatus()
	reconnectTimer = setTimeout(() => {
		reconnectTimer = null
		if (intentionallyDisconnected) return
		void establishHostTailcat({
			targetPort: lastTargetPort,
			mtlsPort: lastMtlsPort,
			regenerate: false
		}).catch(() => {
			scheduleAutoReconnect()
		})
	}, delay)
	reconnectTimer.unref?.()
}

export function onHostTailcatWake() {
	if (intentionallyDisconnected) return
	if (!activeChild && state.status === 'idle') return
	if (reconnectTimer) {
		clearTimeout(reconnectTimer)
		reconnectTimer = null
	}
	reconnectAttempts = 0
	if (activeChild && !activeChild.killed && activeChild.exitCode === null) {
		try {
			activeChild.kill('SIGUSR1')
		} catch {
			/* ignore */
		}
		return
	}
	if (!activeChild && (state.address || hasSavedKey())) {
		void establishHostTailcat({
			targetPort: lastTargetPort,
			mtlsPort: lastMtlsPort,
			regenerate: false
		}).catch(() => {
			scheduleAutoReconnect()
		})
	}
}

export async function establishHostTailcat({
	targetPort = DEFAULT_PORT,
	mtlsPort = null,
	regenerate = false,
	derpMode = null,
	derpServer = null,
	ttl = null
} = {}) {
	if (connectingPromise && !regenerate) {
		return connectingPromise
	}
	intentionallyDisconnected = false
	const mtlsNum = Number(mtlsPort)
	const resolvedMtlsPort = Number.isInteger(mtlsNum) && mtlsNum >= 1 && mtlsNum <= 65535 ? mtlsNum : null
	const portNum = resolvedMtlsPort || Number(targetPort) || DEFAULT_PORT
	lastTargetPort = Number(targetPort) || DEFAULT_PORT
	lastMtlsPort = resolvedMtlsPort
	if (reconnectTimer) {
		clearTimeout(reconnectTimer)
		reconnectTimer = null
	}

	const run = (async () => {
		const bin = resolveLatticeCliBinary()
		generation += 1
		const gen = generation

		state = {
			...state,
			status: 'connecting',
			stage: regenerate ? 'rotating-key' : 'binding-derp',
			ports: [portNum],
			mtlsPort: resolvedMtlsPort,
			error: null,
			updatedAt: Date.now()
		}
		emitStatus()

		if (activeChild) {
			const prev = activeChild
			activeChild = null
			killChild(prev)
		}

		try {
			const args = [
				'tailcat',
				'serve',
				'--standalone',
				'--key',
				state.keyName,
				'--port',
				String(portNum)
			]
			if (regenerate) args.push('--regenerate')
			if (derpMode && typeof derpMode === 'string') {
				const dm = derpMode.trim().toLowerCase()
				if (['public', 'private', 'hybrid', 'off'].includes(dm)) {
					args.push('--derp-mode', dm)
				}
			}
			if (derpServer && typeof derpServer === 'string') {
				const ds = derpServer.trim()
				if (/^[A-Za-z0-9._-]{1,64}$/.test(ds) && !ds.startsWith('-')) {
					args.push('--derp-server', ds)
				}
			}
			if (ttl && typeof ttl === 'string') {
				const t = ttl.trim()
				if (/^[0-9]{1,8}[smhd]?$/i.test(t)) {
					args.push('--ttl', t)
				}
			}

			const child = spawn(bin, args, { stdio: ['ignore', 'pipe', 'pipe'], env: withMacOsPathEnv(process.env) })
			activeChild = child

			let stderrBuf = ''
			let stdoutBuf = ''

			const listenAddr = await new Promise((resolve, reject) => {
				let settled = false
				const timer = setTimeout(() => {
					if (settled) return
					settled = true
					reject(new Error(stderrBuf.trim() || 'native tailcat serve timed out waiting for listenAddr'))
				}, 20_000)
				timer.unref?.()

				const finishErr = (msg) => {
					if (settled) return
					settled = true
					clearTimeout(timer)
					reject(new Error(msg))
				}

				child.stdout?.on('data', (chunk) => {
					stdoutBuf += chunk.toString('utf8')
					const lines = stdoutBuf.split('\n')
					stdoutBuf = lines.pop() || ''
					for (const rawLine of lines) {
						const trimmed = rawLine.trim()
						if (!trimmed) continue
						try {
							const parsed = JSON.parse(trimmed)
							if (parsed?.listenAddr && !settled) {
								settled = true
								clearTimeout(timer)
								resolve(String(parsed.listenAddr).trim())
								return
							}
						} catch {
							const match = trimmed.match(/\btc[A-Za-z0-9_-]{20,}\b/)
							if (match && !settled) {
								settled = true
								clearTimeout(timer)
								resolve(match[0])
								return
							}
						}
					}
				})

				child.stderr?.on('data', (chunk) => {
					stderrBuf = (stderrBuf + chunk.toString('utf8')).slice(-4096)
				})

				child.once('error', (err) => {
					finishErr(`lattice tailcat spawn failed: ${err.message}`)
				})

				child.once('exit', (code, signal) => {
					const detail =
						stderrBuf
							.split('\n')
							.map((l) => l.trim())
							.filter(Boolean)
							.slice(-1)[0] ||
						(signal ? `lattice tailcat terminated (${signal})` : `lattice tailcat exited with code ${code ?? 'unknown'}`)
					finishErr(detail)
				})
			})

			if (generation !== gen) {
				killChild(child)
				return getHostTailcatStatus()
			}

			reconnectAttempts = 0
			state = {
				...state,
				status: 'connected',
				stage: 'connected',
				address: listenAddr,
				ports: [portNum],
				error: null,
				updatedAt: Date.now()
			}
			writeDesiredTailcatState(true, { keyName: state.keyName, targetPort: lastTargetPort, mtlsPort: resolvedMtlsPort })
			emitStatus()

			child.on('exit', (code, signal) => {
				if (activeChild !== child) return
				activeChild = null
				if (intentionallyDisconnected || generation !== gen) {
					state = {
						...state,
						status: 'idle',
						stage: 'stopped',
						updatedAt: Date.now()
					}
					emitStatus()
					return
				}
				state.error = signal ? `lattice tailcat exited (${signal})` : `lattice tailcat exited (${code ?? 'unknown'})`
				scheduleAutoReconnect()
			})

			return getHostTailcatStatus()
		} catch (err) {
			const msg = err instanceof Error ? err.message : String(err)
			if (activeChild && generation === gen) {
				killChild(activeChild)
				activeChild = null
			}
			state = {
				...state,
				status: 'error',
				stage: 'error',
				error: msg,
				updatedAt: Date.now()
			}
			emitStatus()
			throw new Error(msg)
		}
	})()

	connectingPromise = run
	try {
		return await run
	} finally {
		if (connectingPromise === run) connectingPromise = null
	}
}

export async function restoreHostTailcatIfEnabled({ targetPort = DEFAULT_PORT, mtlsPort = null } = {}) {
	const desired = readDesiredTailcatState(state.keyName)
	if (!desired?.enabled) return null
	if (!hasSavedKey(state.keyName)) return null
	try {
		return await establishHostTailcat({
			targetPort: targetPort || desired.targetPort || DEFAULT_PORT,
			mtlsPort: mtlsPort ?? desired.mtlsPort ?? null,
			regenerate: false
		})
	} catch {
		scheduleAutoReconnect()
		return getHostTailcatStatus()
	}
}

export async function disconnectHostTailcat({ removeIdentity = false, preserveDesired = false } = {}) {
	intentionallyDisconnected = true
	generation += 1
	if (reconnectTimer) {
		clearTimeout(reconnectTimer)
		reconnectTimer = null
	}
	reconnectAttempts = 0
	if (!preserveDesired) {
		writeDesiredTailcatState(false, { keyName: state.keyName })
	}
	if (activeChild) {
		const prev = activeChild
		activeChild = null
		killChild(prev)
	}
	if (removeIdentity) {
		try {
			await execFileAsync(resolveLatticeCliBinary(), ['tailcat', 'genkey', '--delete', '--key', state.keyName], 5_000)
			state.address = null
		} catch {
			/* ignore if key didn't exist */
		}
	}
	state = {
		...state,
		status: 'idle',
		stage: 'stopped',
		error: null,
		updatedAt: Date.now()
	}
	emitStatus()
	return getHostTailcatStatus()
}
