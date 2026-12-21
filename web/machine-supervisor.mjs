/**
 * Supervised remote machine & SSH / Tailcat tunnel health engine (`web/machine-supervisor.mjs`).
 *
 * Combines Ovis + Herdr connection supervision patterns and improves on them:
 *   - Explicit per-machine state machine: `connected | reconnecting | degraded | offline`
 *   - 2-strike health hysteresis (transient single blips mark `reconnecting`, never falsely `offline`)
 *   - Supervised SSH tunnels (`ssh -N -T -L ...`) with ConnectTimeout=10, ServerAliveInterval=10,
 *     ServerAliveCountMax=3, stderr error capture, dynamic port-occupied fallback, SIGTERM->SIGKILL teardown
 *   - Supervised Tailcat tunnels (`tailcat forward --bind=127.0.0.1 <tc-addr> <local>:<remote>`)
 *     with the exact same dynamic port allocation, stderr capture, backoff, wake recovery, and teardown
 *   - Exponential backoff with centered jitter + per-machine generation counters (zero stale-callback clobber)
 *   - Immediate `retryNow(id)` (2s rate-limit floor), `noteProxyFailure(id)`, and `onHostWake()` recovery
 *   - Real-time state snapshot push to `/ws/presence` whenever any machine transitions state
 */

import { spawn } from 'node:child_process'
import net from 'node:net'
import { DEFAULT_LATTICE_PORT } from './lattice-ports.mjs'
import { isBlockedByTailcat, machineMode } from './machines-policy.mjs'
import { resolveLatticeCliBinary, withMacOsPathEnv } from './tailcat-host.mjs'

const OFFLINE_AFTER_MS = 15_000
const RETRY_RATE_FLOOR_MS = 1_000
const MAX_BACKOFF_MS = 30_000
const BASE_BACKOFF_MS = 350
/** Old lattice-web (7327) and lattice-ui (7330) ports. Dual-forward 3478 while remotes migrate. */
const LEGACY_REMOTE_PORTS = new Set([7327, 7330])

export function computeMachineBackoffMs(attempts, rand = Math.random) {
	const exp = Math.min(MAX_BACKOFF_MS, BASE_BACKOFF_MS * Math.pow(2, Math.min(Math.max(0, attempts), 7)))
	return Math.round(exp * (0.8 + rand() * 0.4))
}

function isPortBindable(port) {
	return new Promise((resolve) => {
		const srv = net.createServer()
		srv.once('error', () => resolve(false))
		srv.once('listening', () => {
			srv.close(() => resolve(true))
		})
		srv.listen(port, '127.0.0.1')
	})
}

function allocateFreePort() {
	return new Promise((resolve, reject) => {
		const srv = net.createServer()
		srv.once('error', reject)
		srv.once('listening', () => {
			const addr = srv.address()
			const port = typeof addr === 'object' && addr ? addr.port : 0
			srv.close(() => resolve(port))
		})
		srv.listen(0, '127.0.0.1')
	})
}

function isTcpPortOpen(port) {
	return new Promise((resolve) => {
		const sock = net.connect({ host: '127.0.0.1', port })
		sock.setTimeout(350)
		sock.once('connect', () => {
			sock.destroy()
			resolve(true)
		})
		sock.once('timeout', () => {
			sock.destroy()
			resolve(false)
		})
		sock.once('error', () => resolve(false))
	})
}

async function waitForPortOpen(port, timeoutMs = 2500, shouldContinue = () => true) {
	const deadline = Date.now() + timeoutMs
	while (Date.now() < deadline) {
		if (!shouldContinue()) return false
		if (await isTcpPortOpen(port)) return true
		await new Promise((r) => setTimeout(r, 75))
	}
	return false
}

export function createMachineSupervisor({
	getMachines,
	localBridgeUrl,
	probeHealth,
	onChange = null,
	hasViewers = () => true,
	spawnFn = spawn,
	now = () => Date.now(),
	// Optional: (address) => Promise<{ reachable: boolean, direct?: boolean, error?: string }>
	// Used to tell "peer offline" apart from "peer online but no Lattice host".
	pingTailcat = null,
	resolveRemotePort = null
}) {
	function effectiveRemotePortFor(machine) {
		if (typeof resolveRemotePort === 'function') {
			const p = Number(resolveRemotePort(machine))
			if (Number.isInteger(p) && p >= 1 && p <= 65535) return p
		}
		if (machine?.mtls === true && Number.isInteger(Number(machine?.mtls_port)) && Number(machine.mtls_port) > 0) {
			return Number(machine.mtls_port)
		}
		return Number(machine?.remote_port) || DEFAULT_LATTICE_PORT
	}

	/** @type {Map<string, { at: number, result: any }>} */
	const tailcatPingCache = new Map()
	const TAILCAT_PING_TTL_MS = 30_000

	async function describeTailcatFailure(cfg) {
		const addr = String(cfg.tailcat || cfg.endpoint || '').trim()
		const port = effectiveRemotePortFor(cfg)
		const serveCmd =
			port === DEFAULT_LATTICE_PORT ? 'lattice tailcat serve' : `lattice tailcat serve --port ${port}`
		if (!pingTailcat || !addr) {
			return `No Lattice host answered through Tailcat on port ${port}. On that computer run: ${serveCmd}`
		}
		let cached = tailcatPingCache.get(addr)
		if (!cached || now() - cached.at > TAILCAT_PING_TTL_MS) {
			let result
			try {
				result = await pingTailcat(addr)
			} catch (err) {
				result = { reachable: false, error: err instanceof Error ? err.message : String(err) }
			}
			cached = { at: now(), result }
			tailcatPingCache.set(addr, cached)
		}
		if (cached.result?.reachable) {
			return `Tailcat peer is online, but no Lattice host is listening on its port ${port}. On that computer run: ${serveCmd}`
		}
		return `Tailcat peer is offline or unreachable. On that computer run: ${serveCmd}`
	}

	/** @type {Map<string, any>} */
	const runtimes = new Map()
	let monitorTimer = null
	let stopped = false

	function ensureRuntime(id, mode = 'local') {
		let rt = runtimes.get(id)
		if (!rt) {
			rt = {
				id,
				mode,
				generation: 0,
				status: 'connected', // 'connected' | 'reconnecting' | 'degraded' | 'offline'
				tunnelOpen: mode === 'local',
				daemonOk: true,
				wsOk: true,
				latencyMs: null,
				lastSeenAt: null,
				lastError: null,
				failingSince: null,
				consecutiveFailures: 0,
				attempts: 0,
				retryAt: null,
				retryTimer: null,
				lastManualRetryAt: 0,
				lastUsr1At: 0,
				probing: false,
				starting: false,
				probePromise: null,
				tunnelChild: null,
				tunnelReady: false,
				readyWaiters: [],
				tunnelStderr: '',
				tunnelStdoutBuf: '',
				direct: null,
				peerEndpoint: null,
				derpRegion: null,
				runtimeLocalPort: null,
				runtimeWebLocalPort: null,
				activeRemotePort: null
			}
			runtimes.set(id, rt)
		} else {
			rt.mode = mode
		}
		return rt
	}

	function serializeRuntime(rt) {
		const t = now()
		const retryInMs = rt.retryAt && rt.retryAt > t ? Math.max(0, rt.retryAt - t) : null
		return {
			id: rt.id,
			mode: rt.mode,
			status: rt.status,
			tunnel_open: rt.tunnelOpen,
			daemon_ok: rt.daemonOk,
			ws_ok: rt.wsOk,
			latency_ms: rt.latencyMs,
			last_seen_at: rt.lastSeenAt,
			last_error: rt.lastError,
			retry_in_ms: retryInMs,
			failing_ms: rt.failingSince ? Math.max(0, t - rt.failingSince) : null,
			attempts: rt.attempts,
			direct: rt.direct,
			peer_endpoint: rt.peerEndpoint,
			derp_region: rt.derpRegion,
			runtime_local_port: rt.runtimeLocalPort
		}
	}

	function snapshot() {
		const out = {}
		for (const [id, rt] of runtimes.entries()) {
			out[id] = serializeRuntime(rt)
		}
		return out
	}

	function notifyChange() {
		if (typeof onChange === 'function') {
			try {
				onChange(snapshot())
			} catch {
				/* ignore */
			}
		}
	}

	function getMachineConfig(id) {
		if (id === 'local') {
			return { id: 'local', mode: 'local', baseUrl: String(localBridgeUrl) }
		}
		const list = getMachines()
		const found = list.find((m) => m.id === id)
		if (!found) return null
		const mode = machineMode(found)
		const rt = runtimes.get(id)
		const effectivePort = rt?.runtimeLocalPort || found.local_port
		const baseUrl = `http://127.0.0.1:${effectivePort}`
		return { ...found, mode, baseUrl, effectivePort }
	}

	function getEffectiveLocalPort(id, fallbackPort) {
		return runtimes.get(id)?.runtimeLocalPort || fallbackPort
	}

	function getEffectiveWebLocalPort(id, fallbackPort) {
		const rt = runtimes.get(id)
		return rt?.runtimeWebLocalPort || rt?.runtimeLocalPort || fallbackPort
	}

	function killChild(child) {
		// NOTE: Never check `child.killed` here! Sending non-fatal `SIGUSR1` to Tailcat
		// sets Node's `child.killed = true` even while the child is still alive and listening.
		if (!child || child.exitCode !== null || child.signalCode !== null) return
		try {
			child.kill('SIGTERM')
		} catch {
			/* ignore */
		}
		const killTimer = setTimeout(() => {
			try {
				if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL')
			} catch {
				/* ignore */
			}
		}, 1500)
		killTimer.unref?.()
	}

	function resolveReadyWaiters(rt, ready) {
		if (!rt || !Array.isArray(rt.readyWaiters) || rt.readyWaiters.length === 0) return
		const waiters = rt.readyWaiters.splice(0, rt.readyWaiters.length)
		for (const fn of waiters) {
			try {
				fn(Boolean(ready))
			} catch {
				/* ignore */
			}
		}
	}

	function waitForTailcatReady(rt, gen, timeoutMs = 4500) {
		if (!rt || rt.generation !== gen) return Promise.resolve(false)
		if (rt.tunnelReady) return Promise.resolve(true)
		if (!rt.tunnelChild || rt.tunnelChild.exitCode !== null || rt.tunnelChild.signalCode !== null) {
			return Promise.resolve(false)
		}
		return new Promise((resolve) => {
			let settled = false
			const finish = (val) => {
				if (settled) return
				settled = true
				clearTimeout(timer)
				const idx = rt.readyWaiters.indexOf(onReady)
				if (idx !== -1) rt.readyWaiters.splice(idx, 1)
				resolve(Boolean(val))
			}
			const onReady = (val) => finish(val)
			rt.readyWaiters.push(onReady)
			const timer = setTimeout(() => finish(rt.tunnelReady), timeoutMs)
			timer.unref?.()
		})
	}

	function nudgeTailcatUsr1(rt, { force = false } = {}) {
		const t = now()
		if (!rt.tunnelChild || rt.tunnelChild.exitCode !== null || rt.tunnelChild.signalCode !== null) {
			return false
		}
		if (!force && t - (rt.lastUsr1At || 0) < 5_000) return false
		rt.lastUsr1At = t
		try {
			rt.tunnelChild.kill('SIGUSR1')
			return true
		} catch {
			return false
		}
	}

	function clearRetryTimer(rt) {
		if (rt.retryTimer) {
			clearTimeout(rt.retryTimer)
			rt.retryTimer = null
		}
		rt.retryAt = null
	}

	function recordSuccess(rt, health) {
		const prevKey = `${rt.status}|${rt.daemonOk}|${rt.wsOk}|${rt.tunnelOpen}|${rt.lastError}`
		clearRetryTimer(rt)
		rt.tunnelOpen = true
		rt.daemonOk = Boolean(health.daemon_ok)
		const wsOk = health.ws_ok !== undefined ? Boolean(health.ws_ok) : true
		rt.wsOk = wsOk
		rt.latencyMs = health.latency_ms ?? null
		rt.lastSeenAt = now()
		rt.failingSince = null
		rt.consecutiveFailures = 0
		rt.attempts = 0
		if (!health.daemon_ok) {
			rt.lastError = 'Lattice daemon unavailable on host'
			rt.status = 'degraded'
		} else if (!wsOk) {
			rt.lastError =
				health.ws_error ||
				'Remote host HTTP is up, but WebSocket terminal upgrade failed — update remote lattice binary and restart host'
			rt.status = 'degraded'
		} else {
			rt.lastError = null
			rt.status = 'connected'
		}
		const nextKey = `${rt.status}|${rt.daemonOk}|${rt.wsOk}|${rt.tunnelOpen}|${rt.lastError}`
		if (prevKey !== nextKey) notifyChange()
	}

	function scheduleReconnect(rt) {
		if (stopped || rt.retryTimer) return
		const delay = computeMachineBackoffMs(rt.attempts)
		rt.attempts += 1
		rt.retryAt = now() + delay
		const gen = rt.generation
		rt.retryTimer = setTimeout(() => {
			rt.retryTimer = null
			rt.retryAt = null
			if (stopped || rt.generation !== gen) return
			const cfg = getMachineConfig(rt.id)
			if (!cfg) return
			if ((cfg.mode === 'ssh' || cfg.mode === 'tailcat') && !rt.tunnelChild && !rt.starting) {
				void startTunnel(cfg)
			} else if (cfg.mode === 'tailcat' && rt.tunnelChild && rt.consecutiveFailures >= 5) {
				// Auto-recycle a genuinely wedged Tailcat child process only after 5 consecutive failed probes
				void startTunnel(cfg)
			} else if (cfg.mode === 'tailcat' && rt.tunnelChild) {
				// Non-destructive SIGUSR1 liveness + direct-path nudge (only swaps inside Go if Ping fails)
				nudgeTailcatUsr1(rt)
				const fastProbe = setTimeout(() => {
					if (!stopped && rt.generation === gen) void probeMachine(rt.id)
				}, 350)
				fastProbe.unref?.()
			} else {
				void probeMachine(rt.id)
			}
		}, delay)
		rt.retryTimer.unref?.()
	}

	function recordFailure(rt, reason, { immediateOffline = false } = {}) {
		const t = now()
		const prevKey = `${rt.status}|${rt.daemonOk}|${rt.wsOk}|${rt.tunnelOpen}|${rt.lastError}|${rt.retryAt ? 1 : 0}`
		rt.consecutiveFailures += 1
		if (!rt.failingSince) rt.failingSince = t
		rt.daemonOk = false
		rt.wsOk = false
		rt.tunnelOpen = false
		rt.latencyMs = null
		if (reason) rt.lastError = String(reason).trim().slice(0, 220)

		const failingMs = t - rt.failingSince
		// Hysteresis: first 1-2 blips stay `reconnecting`; escalate to `offline` only after
		// sustained outage (>=15s) or 4+ attempts with >=2 failures (or explicit immediateOffline).
		if (immediateOffline || (rt.consecutiveFailures >= 2 && (failingMs >= OFFLINE_AFTER_MS || rt.attempts >= 4))) {
			rt.status = 'offline'
		} else {
			rt.status = 'reconnecting'
		}
		if (rt.id !== 'local') {
			scheduleReconnect(rt)
		}
		const nextKey = `${rt.status}|${rt.daemonOk}|${rt.wsOk}|${rt.tunnelOpen}|${rt.lastError}|${rt.retryAt ? 1 : 0}`
		if (prevKey !== nextKey) notifyChange()
	}

	async function startTunnel(machine, allMachines = null) {
		const mode = machineMode(machine)
		if (mode === 'tailcat') {
			return startTailcatTunnel(machine)
		}
		return startSshTunnel(machine, allMachines)
	}

	async function startSshTunnel(machine, allMachines = null) {
		const list = allMachines || getMachines()
		if (isBlockedByTailcat(list, machine)) {
			return false
		}
		const rt = ensureRuntime(machine.id, 'ssh')
		rt.generation += 1
		const gen = rt.generation
		rt.starting = true
		rt.tunnelReady = false
		resolveReadyWaiters(rt, false)
		clearRetryTimer(rt)
		if (rt.tunnelChild) {
			killChild(rt.tunnelChild)
			rt.tunnelChild = null
		}
		rt.tunnelStderr = ''
		rt.status = 'reconnecting'
		rt.tunnelOpen = false
		notifyChange()

		// Verify preferred local_port is free; fall back to an ephemeral loopback port if occupied!
		let localPort = machine.local_port
		if (!localPort || !(await isPortBindable(localPort))) {
			try {
				localPort = await allocateFreePort()
			} catch (err) {
				if (rt.generation === gen) {
					recordFailure(rt, `could not allocate local port: ${err.message}`)
				}
				return false
			}
		}
		if (stopped || rt.generation !== gen) return false
		rt.runtimeLocalPort = localPort
		const remotePort = effectiveRemotePortFor(machine)
		rt.activeRemotePort = remotePort
		let webLocalPort = null
		if (LEGACY_REMOTE_PORTS.has(remotePort) && remotePort !== DEFAULT_LATTICE_PORT) {
			try {
				webLocalPort = await allocateFreePort()
			} catch {
				webLocalPort = null
			}
		}
		if (stopped || rt.generation !== gen) return false
		rt.runtimeWebLocalPort = webLocalPort

		const sshArgs = [
			'-N',
			'-T',
			'-o',
			'ExitOnForwardFailure=yes',
			'-o',
			'BatchMode=yes',
			'-o',
			'ControlMaster=no',
			'-o',
			'ControlPath=none',
			'-o',
			'ConnectTimeout=10',
			'-o',
			'ServerAliveInterval=10',
			'-o',
			'ServerAliveCountMax=3',
			'-L',
			`127.0.0.1:${localPort}:127.0.0.1:${remotePort}`
		]
		if (webLocalPort) {
			sshArgs.push('-L', `127.0.0.1:${webLocalPort}:127.0.0.1:${DEFAULT_LATTICE_PORT}`)
		}
		if (!machine.ssh || String(machine.ssh).trim().startsWith('-')) {
			rt.starting = false
			recordFailure(rt, 'invalid ssh host target')
			return false
		}
		sshArgs.push('--', String(machine.ssh).trim())

		const child = spawnFn('ssh', sshArgs, { stdio: ['ignore', 'ignore', 'pipe'], env: withMacOsPathEnv(process.env) })
		rt.tunnelChild = child
		rt.starting = false

		child.stderr?.on('data', (chunk) => {
			if (rt.generation !== gen) return
			rt.tunnelStderr = (rt.tunnelStderr + chunk.toString('utf8')).slice(-2048)
		})

		child.on('error', (err) => {
			if (rt.generation !== gen) return
			if (rt.tunnelChild === child) rt.tunnelChild = null
			recordFailure(rt, `ssh spawn failed: ${err.message}`)
		})

		child.on('exit', (code, signal) => {
			if (rt.generation !== gen) return
			if (rt.tunnelChild === child) rt.tunnelChild = null
			const detail =
				rt.tunnelStderr
					.split('\n')
					.map((l) => l.trim())
					.filter(Boolean)
					.slice(-1)[0] ||
				(signal ? `ssh terminated (${signal})` : `ssh exited with code ${code ?? 'unknown'}`)
			recordFailure(rt, detail)
		})

		// Probe shortly after spawning to confirm bridge responsiveness
		const probeTimer = setTimeout(() => {
			if (!stopped && rt.generation === gen) void probeMachine(machine.id)
		}, 450)
		probeTimer.unref?.()
		return true
	}

	async function startTailcatTunnel(machine) {
		const targetAddr = String(machine.tailcat || machine.endpoint || '').trim()
		if (!targetAddr || !/^[A-Za-z0-9][A-Za-z0-9._:=+@/-]*$/.test(targetAddr)) return false

		const rt = ensureRuntime(machine.id, 'tailcat')
		rt.generation += 1
		const gen = rt.generation
		rt.starting = true
		rt.tunnelReady = false
		resolveReadyWaiters(rt, false)
		clearRetryTimer(rt)
		if (rt.tunnelChild) {
			killChild(rt.tunnelChild)
			rt.tunnelChild = null
		}
		rt.tunnelStderr = ''
		rt.tunnelStdoutBuf = ''
		rt.direct = null
		rt.peerEndpoint = null
		rt.derpRegion = null
		rt.status = 'reconnecting'
		rt.tunnelOpen = false
		notifyChange()

		let localPort = machine.local_port
		if (!localPort || !(await isPortBindable(localPort))) {
			try {
				localPort = await allocateFreePort()
			} catch (err) {
				if (rt.generation === gen) {
					rt.starting = false
					recordFailure(rt, `could not allocate local port: ${err.message}`)
				}
				return false
			}
		}
		if (stopped || rt.generation !== gen) return false
		rt.runtimeLocalPort = localPort

		const remotePort = effectiveRemotePortFor(machine)
		rt.activeRemotePort = remotePort
		let webLocalPort = null
		if (LEGACY_REMOTE_PORTS.has(remotePort) && remotePort !== DEFAULT_LATTICE_PORT) {
			try {
				webLocalPort = await allocateFreePort()
			} catch {
				webLocalPort = null
			}
		}
		if (stopped || rt.generation !== gen) return false
		rt.runtimeWebLocalPort = webLocalPort

		const bin = resolveLatticeCliBinary()
		const tailcatArgs = [
			'tailcat',
			'forward',
			'--bind',
			'127.0.0.1',
			targetAddr,
			`${localPort}:${remotePort}`
		]
		if (webLocalPort) {
			tailcatArgs.push(`${webLocalPort}:${DEFAULT_LATTICE_PORT}`)
		}

		// Per-machine DERP isolation: lets one Web UI connect to BOTH public Tailscale DERP
		// peers AND self-hosted private DERP peers simultaneously without global mode conflicts.
		const childEnv = withMacOsPathEnv({ ...process.env })
		if (machine.derp_mode && ['public', 'private', 'hybrid', 'off'].includes(String(machine.derp_mode).toLowerCase())) {
			childEnv.LATTICE_TAILCAT_DERP_MODE = String(machine.derp_mode).toLowerCase()
		}
		if (machine.derp_server && String(machine.derp_server).trim()) {
			childEnv.LATTICE_TAILCAT_DERP_SERVER = String(machine.derp_server).trim()
		}

		const child = spawnFn(bin, tailcatArgs, { stdio: ['ignore', 'pipe', 'pipe'], env: childEnv })
		rt.tunnelChild = child
		rt.starting = false

		let probedOnReady = false
		const handleStdoutEvent = (ev) => {
			if (!ev || typeof ev !== 'object' || stopped || rt.generation !== gen) return
			if (ev.event === 'ready' || ev.event === 'reconnected') {
				rt.tunnelReady = true
				resolveReadyWaiters(rt, true)
				if (!probedOnReady || rt.status !== 'connected') {
					probedOnReady = true
					void probeMachine(machine.id)
				}
			} else if (ev.event === 'direct' || ev.event === 'derp') {
				const nextDirect = Boolean(ev.direct)
				const nextEp = ev.endpoint || null
				const nextReg = ev.derp_region_code || (ev.derp_region_id ? String(ev.derp_region_id) : null)
				const changed = rt.direct !== nextDirect || rt.peerEndpoint !== nextEp || rt.derpRegion !== nextReg
				rt.direct = nextDirect
				rt.peerEndpoint = nextEp
				rt.derpRegion = nextReg
				if (changed) notifyChange()
			}
		}

		child.stdout?.on('data', (chunk) => {
			if (rt.generation !== gen) return
			rt.tunnelStdoutBuf += chunk.toString('utf8')
			const lines = rt.tunnelStdoutBuf.split('\n')
			rt.tunnelStdoutBuf = lines.pop() || ''
			for (const line of lines) {
				const t = line.trim()
				if (!t.startsWith('{')) continue
				try {
					handleStdoutEvent(JSON.parse(t))
				} catch {
					/* ignore non-JSON output */
				}
			}
		})

		child.stderr?.on('data', (chunk) => {
			if (rt.generation !== gen) return
			rt.tunnelStderr = (rt.tunnelStderr + chunk.toString('utf8')).slice(-2048)
		})

		child.on('error', (err) => {
			if (rt.generation !== gen) return
			if (rt.tunnelChild === child) rt.tunnelChild = null
			rt.tunnelReady = false
			resolveReadyWaiters(rt, false)
			recordFailure(rt, `tailcat spawn failed: ${err.message}`)
		})

		child.on('exit', (code, signal) => {
			if (rt.generation !== gen) return
			if (rt.tunnelChild === child) rt.tunnelChild = null
			rt.tunnelReady = false
			resolveReadyWaiters(rt, false)
			const detail =
				rt.tunnelStderr
					.split('\n')
					.map((l) => l.trim())
					.filter(Boolean)
					.slice(-1)[0] ||
				(signal ? `tailcat terminated (${signal})` : `tailcat exited with code ${code ?? 'unknown'}`)
			recordFailure(rt, detail)
		})

		// Fallback probe if stdout ready event hasn't arrived yet (e.g. older CLI binary)
		const probeTimer = setTimeout(() => {
			if (!stopped && rt.generation === gen && !probedOnReady) void probeMachine(machine.id)
		}, 3500)
		probeTimer.unref?.()
		return true
	}

	function stopMachine(id) {
		const rt = runtimes.get(id)
		if (!rt) return
		rt.generation += 1
		rt.tunnelReady = false
		resolveReadyWaiters(rt, false)
		clearRetryTimer(rt)
		if (rt.tunnelChild) {
			killChild(rt.tunnelChild)
			rt.tunnelChild = null
		}
		runtimes.delete(id)
		notifyChange()
	}

	async function probeMachine(id) {
		const cfg = getMachineConfig(id)
		if (!cfg) return null
		const rt = ensureRuntime(id, cfg.mode)
		if (rt.probing && rt.probePromise) return rt.probePromise
		const gen = rt.generation
		rt.probing = true
		let run = null
		run = (async () => {
			try {
				if ((cfg.mode === 'ssh' || cfg.mode === 'tailcat') && !rt.tunnelChild) {
					if (!rt.starting) void startTunnel(cfg)
					return serializeRuntime(rt)
				}
				const timeoutMs = cfg.mode === 'tailcat' ? 4000 : 3000
				const health = await probeHealth(cfg.baseUrl, timeoutMs)
				if (stopped || rt.generation !== gen) return serializeRuntime(rt)
				if (health?.reachable) {
					recordSuccess(rt, health)
				} else {
					const reason =
						health?.error ||
						(cfg.mode === 'tailcat'
							? await describeTailcatFailure(cfg)
							: cfg.mode === 'ssh'
								? `SSH tunnel bridge unreachable (${cfg.ssh})`
								: 'Local host bridge unreachable')
					if (stopped || rt.generation !== gen) return serializeRuntime(rt)
					recordFailure(rt, reason)
				}
				return serializeRuntime(rt)
			} catch (err) {
				if (!stopped && rt.generation === gen) {
					recordFailure(rt, err instanceof Error ? err.message : 'probe failed')
				}
				return serializeRuntime(rt)
			} finally {
				rt.probing = false
				if (rt.probePromise === run) rt.probePromise = null
			}
		})()
		rt.probePromise = run
		return run
	}

	async function probeAll() {
		const list = getMachines()
		const validIds = new Set(['local', ...list.map((m) => m.id)])
		for (const id of Array.from(runtimes.keys())) {
			if (!validIds.has(id)) stopMachine(id)
		}
		const jobs = [probeMachine('local'), ...list.map((m) => probeMachine(m.id))]
		await Promise.allSettled(jobs)
		return snapshot()
	}

	async function retryNow(id) {
		const cfg = getMachineConfig(id)
		if (!cfg) throw new Error(`unknown machine: ${id}`)
		const rt = ensureRuntime(id, cfg.mode)
		const t = now()
		if (t - rt.lastManualRetryAt < RETRY_RATE_FLOOR_MS && rt.probing && rt.probePromise) {
			return rt.probePromise
		}
		rt.lastManualRetryAt = t
		rt.attempts = 0
		clearRetryTimer(rt)
		const addrKey = String(cfg.tailcat || cfg.endpoint || '').trim()
		if (addrKey) tailcatPingCache.delete(addrKey)

		const childAlive = Boolean(
			rt.tunnelChild && rt.tunnelChild.exitCode === null && rt.tunnelChild.signalCode === null
		)

		// Fast non-destructive recovery first for an already-running Tailcat tunnel:
		// send SIGUSR1 to refresh DERP/direct paths in-process without tearing down live streams.
		if (cfg.mode === 'tailcat' && childAlive && rt.tunnelReady) {
			nudgeTailcatUsr1(rt, { force: true })
			await new Promise((r) => setTimeout(r, 250))
			const quick = await probeMachine(id)
			if (quick && quick.status === 'connected' && quick.daemon_ok && quick.ws_ok !== false) {
				return quick
			}
		}

		if (cfg.mode === 'ssh' || cfg.mode === 'tailcat') {
			const started = await startTunnel(cfg)
			if (started) {
				const gen = rt.generation
				const portToCheck = rt.runtimeLocalPort || cfg.local_port
				const waitMs = cfg.mode === 'tailcat' ? 4000 : 5000
				const portOpened = await waitForPortOpen(portToCheck, waitMs, () => !stopped && Boolean(rt.tunnelChild))
				// CRITICAL: `lattice tailcat forward` binds 127.0.0.1:<localPort> in ~2ms BEFORE
				// completing the DERP/WireGuard handshake. Wait for its `{"event":"ready"}` event
				// so we never fire a premature probe that gets immediate EOF and marks the peer offline!
				if (cfg.mode === 'tailcat' && portOpened && !rt.tunnelReady) {
					await waitForTailcatReady(rt, gen, 5000)
				}
			}
			let res = (await probeMachine(id)) || serializeRuntime(rt)
			// One short settle retry if the tunnel just came up and the very first probe raced accept()
			if (
				res.status !== 'connected' &&
				rt.tunnelChild &&
				rt.tunnelChild.exitCode === null &&
				rt.tunnelChild.signalCode === null &&
				(cfg.mode === 'ssh' || rt.tunnelReady)
			) {
				await new Promise((r) => setTimeout(r, 350))
				res = (await probeMachine(id)) || serializeRuntime(rt)
			}
			return res
		} else {
			rt.generation += 1
			rt.probing = false
			rt.probePromise = null
		}
		return (await probeMachine(id)) || serializeRuntime(rt)
	}

	function noteWsFailure(id, reason = 'Remote WebSocket terminal upgrade failed') {
		if (!id || id === 'local') return
		const cfg = getMachineConfig(id)
		if (!cfg) return
		const rt = ensureRuntime(id, cfg.mode)
		const prevKey = `${rt.status}|${rt.wsOk}|${rt.lastError}`
		rt.wsOk = false
		if (rt.status === 'connected') rt.status = 'degraded'
		if (reason) rt.lastError = String(reason).trim().slice(0, 220)
		const nextKey = `${rt.status}|${rt.wsOk}|${rt.lastError}`
		if (prevKey !== nextKey) notifyChange()
		if (!rt.probing && (cfg.mode === 'local' || rt.tunnelChild)) {
			void probeMachine(id)
		}
	}

	function noteProxyFailure(id, reason = 'remote bridge unreachable') {
		if (!id) return
		const cfg = getMachineConfig(id)
		if (!cfg) return
		const rt = ensureRuntime(id, cfg.mode)
		// If the machine was healthy and its tunnel is still alive, verify with a calm
		// non-destructive health probe FIRST (without sending SIGUSR1 or flapping the UI)
		// so a single canceled or slow proxied request never triggers a reconnect storm.
		if (rt.status === 'connected' && rt.consecutiveFailures === 0 && (cfg.mode === 'local' || rt.tunnelChild)) {
			void probeMachine(id)
			return
		}
		recordFailure(rt, reason)
	}

	function onHostWake() {
		tailcatPingCache.clear()
		for (const rt of runtimes.values()) {
			rt.attempts = 0
			clearRetryTimer(rt)
			const cfg = getMachineConfig(rt.id)
			if (!cfg) continue
			if (cfg.mode === 'tailcat' && rt.tunnelChild) {
				// Instant in-process re-handshake on host wake (no cold Go/DERP respawn!)
				rt.lastUsr1At = 0
				if (!nudgeTailcatUsr1(rt)) {
					void startTunnel(cfg)
					continue
				}
				const wakeProbe = setTimeout(() => {
					if (!stopped) void probeMachine(rt.id)
				}, 200)
				wakeProbe.unref?.()
			} else if (cfg.mode === 'ssh' || cfg.mode === 'tailcat') {
				void startTunnel(cfg)
			} else {
				void probeMachine(rt.id)
			}
		}
	}

	function startMonitor() {
		if (monitorTimer) return
		ensureRuntime('local', 'local')
		const list = getMachines()
		for (const item of list) {
			const mode = machineMode(item)
			ensureRuntime(item.id, mode)
			if (mode === 'tailcat') {
				void startTailcatTunnel(item)
			} else if (mode === 'ssh' && !isBlockedByTailcat(list, item)) {
				void startSshTunnel(item, list)
			}
		}
		void probeAll()

		const tick = () => {
			if (stopped) return
			const delay = hasViewers() ? 10_000 : 30_000
			monitorTimer = setTimeout(async () => {
				if (stopped) return
				await probeAll()
				tick()
			}, delay)
			monitorTimer.unref?.()
		}
		tick()
	}

	function stopAll() {
		stopped = true
		if (monitorTimer) {
			clearTimeout(monitorTimer)
			monitorTimer = null
		}
		for (const rt of runtimes.values()) {
			rt.generation += 1
			clearRetryTimer(rt)
			if (rt.tunnelChild) {
				killChild(rt.tunnelChild)
				rt.tunnelChild = null
			}
		}
		runtimes.clear()
	}

	return {
		startMonitor,
		startTunnel,
		startSshTunnel,
		startTailcatTunnel,
		stopMachine,
		probeMachine,
		probeAll,
		retryNow,
		noteWsFailure,
		noteProxyFailure,
		onHostWake,
		getState: (id) => (runtimes.has(id) ? serializeRuntime(runtimes.get(id)) : null),
		getActiveRemotePort: (id) => runtimes.get(id)?.activeRemotePort ?? null,
		hasActiveTunnel: (id) => {
			const rt = runtimes.get(id)
			return Boolean(rt?.tunnelChild && rt.tunnelChild.exitCode === null && rt.tunnelChild.signalCode === null)
		},
		getEffectiveLocalPort,
		getEffectiveWebLocalPort,
		snapshot,
		stopAll
	}
}
