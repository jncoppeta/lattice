/**
 * Host Tailcat server manager (`web/tailcat-host.mjs`).
 *
 * Exposes this Lattice host over Tailscale's data plane (WireGuard + NAT traversal + DERP)
 * without requiring a Tailscale account or control plane, using the `tailcat` CLI:
 *   - Persistent server identity key (`tailcat genkey --key=lattice`) stored in
 *     `$XDG_CONFIG_HOME/tailcat/keys/lattice.private.json`
 *   - Supervised `tailcat --key=lattice --json serve <targetPort>,<bridgePort>`
 *   - Real-time JSON `listenAddr` parsing (`tc...`), automatic backoff reconnect on
 *     unexpected exit, and immediate recovery on host wake (`onHostTailcatWake`)
 */

import { execFile, spawn } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const DEFAULT_KEY_NAME = process.env.LATTICE_TAILCAT_KEY || 'lattice'

export function resolveTailcatBinary() {
	const explicit = String(process.env.LATTICE_TAILCAT_BIN || '').trim()
	if (explicit && fs.existsSync(explicit)) return explicit
	const home = process.env.HOME || os.homedir()
	const candidates = [
		path.join(home, '.local', 'bin', 'tailcat'),
		path.join(home, 'go', 'bin', 'tailcat'),
		'/usr/local/bin/tailcat',
		'/usr/bin/tailcat'
	]
	for (const p of candidates) {
		try {
			fs.accessSync(p, fs.constants.X_OK)
			return p
		} catch {
			/* try next */
		}
	}
	return 'tailcat'
}

export function tailcatKeyPath(keyName = DEFAULT_KEY_NAME) {
	const configBase =
		process.env.XDG_CONFIG_HOME || path.join(process.env.HOME || os.homedir(), '.config')
	return path.join(configBase, 'tailcat', 'keys', `${keyName}.private.json`)
}

export function isValidTailcatTarget(raw) {
	const s = String(raw || '').trim()
	if (!s || s.length > 512 || s.startsWith('-')) return false
	// Tailcat addresses start with `tc` (base58/base32/base64url chars) or are a DNS hostname with a tailcat= TXT record
	if (/\s/.test(s)) return false
	return /^[A-Za-z0-9._-]+$/.test(s) && /[A-Za-z0-9]/.test(s)
}

function execFileAsync(bin, args, timeoutMs = 15_000) {
	return new Promise((resolve, reject) => {
		execFile(bin, args, { timeout: timeoutMs, maxBuffer: 1024 * 1024 }, (err, stdout, stderr) => {
			if (err) {
				const detail = String(stderr || stdout || err.message || 'tailcat command failed').trim()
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
let lastTargetPorts = [7330, 7327]
let generation = 0
const statusListeners = new Set()

let state = {
	keyName: DEFAULT_KEY_NAME,
	status: 'idle', // 'idle' | 'connecting' | 'reconnecting' | 'connected' | 'error'
	stage: null,
	address: null,
	ports: [7330, 7327],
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
	const bin = resolveTailcatBinary()
	const available = bin !== 'tailcat' || Boolean(activeChild)
	return {
		key_name: state.keyName,
		available,
		binary: bin,
		status: state.status,
		stage: state.stage,
		connected: Boolean(activeChild) && state.status === 'connected',
		has_identity: hasSavedKey(state.keyName) || Boolean(activeChild),
		address: state.address,
		ports: [...state.ports],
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
			targetPort: lastTargetPorts[0] || 7330,
			bridgePort: lastTargetPorts[1] || 7327,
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
	if (!activeChild && (state.address || hasSavedKey())) {
		void establishHostTailcat({
			targetPort: lastTargetPorts[0] || 7330,
			bridgePort: lastTargetPorts[1] || 7327,
			regenerate: false
		}).catch(() => {
			scheduleAutoReconnect()
		})
	}
}

export async function establishHostTailcat({
	targetPort = 7330,
	bridgePort = 7327,
	regenerate = false
} = {}) {
	if (connectingPromise && !regenerate) {
		return connectingPromise
	}
	intentionallyDisconnected = false
	const ports = Array.from(
		new Set([Number(targetPort) || 7330, Number(bridgePort) || 7327].filter((p) => p > 0 && p <= 65535))
	)
	lastTargetPorts = ports
	if (reconnectTimer) {
		clearTimeout(reconnectTimer)
		reconnectTimer = null
	}

	const run = (async () => {
		const bin = resolveTailcatBinary()
		generation += 1
		const gen = generation

		state = {
			...state,
			status: 'connecting',
			stage: 'starting',
			ports,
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
			if (regenerate || !hasSavedKey(state.keyName)) {
				state.stage = regenerate ? 'rotating-key' : 'generating-key'
				state.updatedAt = Date.now()
				emitStatus()
				const genArgs = ['genkey', `--key=${state.keyName}`]
				if (regenerate) genArgs.push('--force')
				await execFileAsync(bin, genArgs, 15_000)
			}
			if (generation !== gen) return getHostTailcatStatus()

			state.stage = 'binding-derp'
			state.updatedAt = Date.now()
			emitStatus()

			const serveSpec = ports.join(',')
			const args = ['--key', state.keyName, '--json', 'serve', serveSpec]
			const child = spawn(bin, args, { stdio: ['ignore', 'pipe', 'pipe'] })
			activeChild = child

			let stderrBuf = ''
			let stdoutBuf = ''

			const listenAddr = await new Promise((resolve, reject) => {
				let settled = false
				const timer = setTimeout(() => {
					if (settled) return
					settled = true
					reject(new Error(stderrBuf.trim() || 'tailcat serve timed out waiting for listenAddr'))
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
					finishErr(`tailcat spawn failed: ${err.message}`)
				})

				child.once('exit', (code, signal) => {
					const detail =
						stderrBuf
							.split('\n')
							.map((l) => l.trim())
							.filter(Boolean)
							.slice(-1)[0] ||
						(signal ? `tailcat terminated (${signal})` : `tailcat exited with code ${code ?? 'unknown'}`)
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
				ports,
				error: null,
				updatedAt: Date.now()
			}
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
				state.error = signal ? `tailcat exited (${signal})` : `tailcat exited (${code ?? 'unknown'})`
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

export async function disconnectHostTailcat({ removeIdentity = false } = {}) {
	intentionallyDisconnected = true
	generation += 1
	if (reconnectTimer) {
		clearTimeout(reconnectTimer)
		reconnectTimer = null
	}
	reconnectAttempts = 0
	if (activeChild) {
		const prev = activeChild
		activeChild = null
		killChild(prev)
	}
	if (removeIdentity) {
		try {
			await execFileAsync(resolveTailcatBinary(), ['genkey', '--delete', `--key=${state.keyName}`], 5_000)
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
