import { execFile, execFileSync, spawn } from 'node:child_process'
import { timingSafeEqual } from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import https from 'node:https'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import tls from 'node:tls'
import { fileURLToPath } from 'node:url'
import zlib from 'node:zlib'
import {
	conflictErrorMessage,
	evaluateOfflineMachineCleanup,
	findHostConflict,
	isBlockedByTailcat,
	machineMode,
	normalizeTailcatAddress
} from './machines-policy.mjs'
import { assertSafeWebhookUrl, createAlertWebhookDispatcher, normalizeWebhookConfig } from './alert-webhook.mjs'
import {
	AttachmentError,
	MAX_ATTACHMENT_BYTES,
	abortChunkedUpload,
	appendUploadChunkStream,
	finishChunkedUploadAsync,
	getRegisteredAttachment,
	isChunkedUploadExtractZip,
	saveAttachment,
	saveAttachmentStream,
	startChunkedUpload
} from './attachments.mjs'
import {
	defaultRuntimeDir,
	ensureSafeUnixRuntimeDir,
	handleRawPtyWs,
	handleScreenStateWs,
	isUnixSocketPathTooLong,
	readSeatScreenLines,
	resolvePaneTarget
} from './pty-raw.mjs'
import {
	detectHarnessFromScreen,
	detectLiveSeatProgramFast,
	detectLiveSeatPrograms,
	resolveLiveSeatCwd
} from './harness-detect.mjs'
import {
	FsError,
	abortFsChunkedUpload,
	appendFsUploadChunkStream,
	createDownloadTicket,
	createFsDirectory,
	deleteFsEntries,
	encodeCompactListing,
	finishFsChunkedUpload,
	isFsChunkedUploadMutating,
	listDirectory,
	renameFsEntry,
	saveFsUploadRaw,
	startFsChunkedUpload,
	streamFileDownload,
	streamZipArchive,
	verifyDownloadTicket
} from './fs-explorer.mjs'
import {
	disconnectHostTailcat,
	establishHostTailcat,
	getHostTailcatStatus,
	isValidTailcatTarget,
	onHostTailcatChange,
	onHostTailcatWake,
	resolveLatticeCliBinary,
	restoreHostTailcatIfEnabled,
	withMacOsPathEnv
} from './tailcat-host.mjs'
import { createMachineSupervisor } from './machine-supervisor.mjs'
import { createWakeDetector } from './wake-detector.mjs'
import { createLatticeDb } from './lattice-db.mjs'
import { createDeviceRegistry, isDirectLoopbackRequest, isLoopbackAddress } from './devices.mjs'
import { createControllerLock, createHostTokenManager } from './controller-lock.mjs'
import { createPresenceHub } from './presence.mjs'
import { createUsageService } from './usage-metrics.mjs'
import { createUpdatesService } from './updates-service.mjs'
import { AgentStatusTracker, extractOscSignalsFromRawChunk } from './agent-status.mjs'
import { createControlBus } from './control-bus.mjs'
import {
	LOCAL_MACHINE_ALIASES,
	MAX_MESH_HOPS,
	createMeshLinks,
	createRelayEndpoint,
	machineCodeFor,
	machineNameFor,
	machineSlug,
	matchMachine,
	meshTimeoutFor,
	newMachineId,
	stripCallerHints
} from './mesh.mjs'
import { syncHarnessIntegrations } from './harness-integration.mjs'
import {
	DEFAULT_LATTICE_PORT,
	DEFAULT_MTLS_PORT,
	defaultRemotePort,
	isValidMtlsPort,
	readNetworkSettings,
	resolveListenPort,
	writeNetworkSettings
} from './lattice-ports.mjs'
import { ensureLocalDaemon } from './ensure-daemon.mjs'
import {
	PQC_STRICT_GROUPS,
	PQC_TLS13_CIPHERS,
	buildMtlsServerOptions,
	buildMtlsTlsOptions,
	createMtlsHttpsAgent,
	decodeMtlsPairingBundle,
	inspectTlsSocketPqc,
	loadPeerTlsMaterial,
	loadTlsMaterial,
	normalizeSha256Fingerprint,
	readMtlsDiscovery,
	removePeerCertBundle,
	resolveMtlsPolicy,
	storePeerCertBundle,
	testMtlsHandshake,
	updateLocalEndpoints,
	validatePeerCertBundle
} from './tls-config.mjs'

// The SvelteKit UI is optional. The all-in-one `lattice` CLI runs this server
// headless (LATTICE_HEADLESS=1) as the host that remote Web UIs connect to over
// Tailcat/SSH, so it must start without `./build` (ADR-0022). The computed path
// keeps `bun build --compile` from bundling the UI into the host binary.
const headless = process.env.LATTICE_HEADLESS === '1'
const noListen = process.env.LATTICE_SERVER_NO_LISTEN === '1'
const earlyWebDir = path.dirname(fileURLToPath(import.meta.url))

export function readUiBuildId(webDir = earlyWebDir) {
	try {
		const stampPath = path.join(webDir, 'build', '.lattice-build-id')
		if (fs.existsSync(stampPath)) {
			const val = fs.readFileSync(stampPath, 'utf8').trim()
			if (val) return val
		}
		const handlerStat = fs.statSync(path.join(webDir, 'build', 'handler.js'))
		let manifestPart = ''
		try {
			const mStat = fs.statSync(path.join(webDir, 'build', 'server', 'manifest.js'))
			manifestPart = `:${Math.round(mStat.mtimeMs)}:${mStat.size}`
		} catch {
			/* optional */
		}
		return `${Math.round(handlerStat.mtimeMs)}:${handlerStat.size}${manifestPart}`
	} catch {
		return null
	}
}

let loadedUiBuildId = null
let handler = (_req, res) =>
	sendJson(res, 200, {
		lattice_host: true,
		headless: true,
		message: 'Lattice host is running. Connect to it from the Lattice Web UI on another computer.'
	})
if (!headless && !noListen) {
	const uiHandlerPath = ['.', 'build', 'handler.js'].join('/')
	try {
		;({ handler } = await import(uiHandlerPath))
		loadedUiBuildId = readUiBuildId(earlyWebDir)
	} catch (err) {
		console.warn(`lattice: Web UI assets unavailable (${err?.message || err}); serving API only`)
	}
}

const autoRestartOnBuildChange =
	!headless &&
	!noListen &&
	Boolean(process.env.INVOCATION_ID || process.env.LATTICE_AUTO_RESTART_ON_BUILD === '1')
let staleBuildRestartTimer = null
function maybeScheduleRestartForStaleBuild(reason = 'build changed on disk') {
	if (!autoRestartOnBuildChange || !loadedUiBuildId || staleBuildRestartTimer) return false
	const diskBuildId = readUiBuildId(earlyWebDir)
	if (!diskBuildId || diskBuildId === loadedUiBuildId) return false
	if (!fs.existsSync(path.join(earlyWebDir, 'build', 'handler.js'))) return false
	staleBuildRestartTimer = setTimeout(() => {
		const confirmedId = readUiBuildId(earlyWebDir)
		if (
			confirmedId &&
			confirmedId !== loadedUiBuildId &&
			fs.existsSync(path.join(earlyWebDir, 'build', 'handler.js'))
		) {
			console.log(
				`lattice: ${reason} (${loadedUiBuildId} -> ${confirmedId}); restarting to serve fresh Web UI bundle`
			)
			process.exit(1)
		}
		staleBuildRestartTimer = null
	}, 850)
	staleBuildRestartTimer.unref?.()
	return true
}
if (autoRestartOnBuildChange && loadedUiBuildId) {
	const buildWatchTimer = setInterval(() => {
		maybeScheduleRestartForStaleBuild('detected new Web UI build on disk')
	}, 2500)
	buildWatchTimer.unref?.()
}

if (!noListen && process.env.LATTICE_SKIP_HARNESS_SYNC !== '1') {
	try {
		syncHarnessIntegrations()
	} catch {
		/* non-fatal startup sync */
	}
}

const bindHost = String(process.env.LATTICE_HOST || process.env.HOST || '127.0.0.1').trim() || '127.0.0.1'
const port = resolveListenPort()
export function resolveSafeWebSocketPath(
	rawPath,
	{ platform = process.platform, uid = typeof process.getuid === 'function' ? process.getuid() : 'user' } = {}
) {
	if (!rawPath) return ''
	if (!isUnixSocketPathTooLong(rawPath, platform)) return rawPath
	const sockName = path.basename(rawPath) || 'web.sock'
	const safeDir = ensureSafeUnixRuntimeDir(path.dirname(rawPath), { sockName, platform, uid })
	return path.join(safeDir, sockName)
}

const rawWebSocketPath =
	process.env.LATTICE_WEB_SOCKET === '0' || process.env.LATTICE_WEB_SOCKET === 'off'
		? ''
		: process.env.LATTICE_WEB_SOCKET || path.join(defaultRuntimeDir(), 'web.sock')
const webSocketPath = resolveSafeWebSocketPath(rawWebSocketPath)

function classifyBindScope(host) {
	if (host === '127.0.0.1' || host === '::1' || host === 'localhost') return 'loopback'
	if (/^100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\./.test(host) || /^fd7a:115c:a1e0:/i.test(host)) return 'tailnet'
	if (host === '0.0.0.0' || host === '::') return 'all'
	return 'lan'
}
const bindScope = classifyBindScope(bindHost)

// Resolve Two-Layer mTLS policy at startup (fail-closed: throws loudly if mTLS is
// enabled/required and CA/cert/key are missing, symlinked, or invalid).
const mtlsPolicy = resolveMtlsPolicy({
	runtimeDir: defaultRuntimeDir(),
	networkSettings: readNetworkSettings()
})
const effectiveWebSocketPath = mtlsPolicy.required ? '' : webSocketPath
let activeTlsMaterial = mtlsPolicy.enabled ? mtlsPolicy.material : null
const mainServerIsMtls = Boolean(mtlsPolicy.enabled && (headless || mtlsPolicy.strictWeb))
let splitMtlsPort =
	mtlsPolicy.enabled && !mainServerIsMtls
		? mtlsPolicy.mtlsPort || (port + 1 <= 65535 ? port + 1 : DEFAULT_MTLS_PORT)
		: null
let mtlsListenerPort = mainServerIsMtls ? port : splitMtlsPort

function networkSettingsView(saved = readNetworkSettings()) {
	const envOverride = Boolean(process.env.PORT)
	const effectiveNext = envOverride ? port : saved.listen_port
	return {
		default_port: DEFAULT_LATTICE_PORT,
		active_port: port,
		listen_port: saved.listen_port,
		default_remote_port: saved.default_remote_port,
		auto_remove_offline_enabled: saved.auto_remove_offline_enabled,
		auto_remove_offline_hours: saved.auto_remove_offline_hours,
		mtls_enabled: Boolean(saved.mtls_enabled),
		mtls_required: Boolean(saved.mtls_required),
		mtls_port: saved.mtls_port ?? (saved.listen_port + 1 <= 65535 ? saved.listen_port + 1 : DEFAULT_MTLS_PORT),
		mtls_default_for_peers: Boolean(saved.mtls_default_for_peers),
		mtls_strict_web: Boolean(saved.mtls_strict_web),
		mtls_tls_dir: saved.mtls_tls_dir || null,
		mtls_active: Boolean(mtlsPolicy.enabled),
		mtls_listener_port: mtlsListenerPort,
		env_override: envOverride,
		restart_required: effectiveNext !== port,
		cli_flag: saved.listen_port === DEFAULT_LATTICE_PORT ? null : `--web-port ${saved.listen_port}`
	}
}
const stateDir =
	process.env.LATTICE_STATE_DIR ||
	path.join(process.env.XDG_STATE_HOME || path.join(process.env.HOME || '/tmp', '.local/state'), 'lattice')
const tunnelFile = process.env.LATTICE_TUNNELS || path.join(stateDir, 'web/tunnels.json')
const localMachineFile = path.join(path.dirname(tunnelFile), 'local-machine.json')

function readLocalMachineFile() {
	try {
		const raw = JSON.parse(fs.readFileSync(localMachineFile, 'utf8'))
		return raw && typeof raw === 'object' ? raw : {}
	} catch {
		return {}
	}
}

function writeLocalMachineFile(next) {
	fs.mkdirSync(path.dirname(localMachineFile), { recursive: true, mode: 0o700 })
	fs.writeFileSync(localMachineFile, JSON.stringify(next, null, 2), { mode: 0o600 })
}

function readLocalMachineLabel() {
	const label = String(readLocalMachineFile().label || '').trim().slice(0, 80)
	return label || 'This computer'
}

function writeLocalMachineLabel(label) {
	const clean = String(label || '').trim().slice(0, 80) || 'This computer'
	writeLocalMachineFile({ ...readLocalMachineFile(), label: clean })
	localIdentityCache = null
	broadcastMachinesCatalogNow()
	return clean
}

/**
 * Stable mesh identity of this host: `machine_id` (persisted UUID), `name` (address prefix in
 * `m:w:t:p`; custom label slug, else hostname; `LATTICE_MACHINE_NAME` overrides), and `label`.
 */
let localIdentityCache = null
function localIdentity() {
	if (localIdentityCache) return localIdentityCache
	const raw = readLocalMachineFile()
	let machineId = String(raw.machine_id || '').trim()
	if (!machineId) {
		machineId = newMachineId()
		try {
			writeLocalMachineFile({ ...raw, machine_id: machineId })
		} catch {
			/* read-only state dir: identity lasts for this process */
		}
	}
	const label = readLocalMachineLabel()
	const envName = machineSlug(process.env.LATTICE_MACHINE_NAME || '')
	localIdentityCache = {
		machine_id: machineId,
		code: machineCodeFor(machineId),
		name: envName || machineNameFor(label),
		label,
		hostname: os.hostname()
	}
	return localIdentityCache
}

// Reuse sockets where supported and always disable Nagle's algorithm to avoid 40ms Delayed ACK spikes
const httpAgent = new http.Agent({
	keepAlive: true,
	keepAliveMsecs: 10_000,
	maxSockets: 64,
	maxFreeSockets: 16,
	noDelay: true
})
function createDefaultHttpsAgent() {
	if (activeTlsMaterial) {
		return createMtlsHttpsAgent({
			tlsDir: mtlsPolicy.tlsDir,
			role: 'ui',
			material: activeTlsMaterial,
			policy: mtlsPolicy
		})
	}
	return new https.Agent({
		keepAlive: true,
		keepAliveMsecs: 10_000,
		maxSockets: 64,
		maxFreeSockets: 16,
		noDelay: true
	})
}
let httpsAgent = createDefaultHttpsAgent()
const peerHttpsAgents = new Map()
let serverRef = null
let mtlsServer = null

const SSH_PQC_KEX_CANDIDATES = ['mlkem768x25519-sha256', 'sntrup761x25519-sha512@openssh.com']
const SSH_KEX_LIST_RE = /^[a-z0-9@._-]+(?:,[a-z0-9@._-]+)*$/i
const cachedSshPqcKex = { preferred: undefined, strict: undefined }

/**
 * Probe `ssh -Q kex` once (cached for both strict and preferred modes) and return a
 * KexAlgorithms list preferring post-quantum hybrid KEX (`mlkem768x25519-sha256` /
 * `sntrup761x25519-sha512@openssh.com`). When `pqcRequired` is true, omits the
 * `curve25519-sha256` classical fallback (returning `null` if no PQC KEX is supported).
 */
export function resolveSshPqcKexAlgorithms({ probeFn = null, resetCache = false, pqcRequired = false } = {}) {
	const cacheKey = pqcRequired ? 'strict' : 'preferred'
	if (resetCache) {
		cachedSshPqcKex.preferred = undefined
		cachedSshPqcKex.strict = undefined
	}
	if (!probeFn && cachedSshPqcKex[cacheKey] !== undefined) return cachedSshPqcKex[cacheKey]
	let raw = ''
	try {
		raw = probeFn
			? String(probeFn() || '')
			: execFileSync('ssh', ['-Q', 'kex'], {
					timeout: 2000,
					encoding: 'utf8',
					stdio: ['ignore', 'pipe', 'ignore'],
					env: withMacOsPathEnv(process.env)
				})
	} catch {
		if (!probeFn) {
			cachedSshPqcKex.preferred = null
			cachedSshPqcKex.strict = null
		}
		return null
	}
	const supported = new Set(
		raw
			.split(/\r?\n/)
			.map((l) => l.trim())
			.filter(Boolean)
	)
	const pqcSupported = SSH_PQC_KEX_CANDIDATES.filter((alg) => supported.has(alg))
	const preferredResult = pqcSupported.length > 0 ? `${pqcSupported.join(',')},curve25519-sha256` : null
	const strictResult = pqcSupported.length > 0 ? pqcSupported.join(',') : null
	if (!probeFn) {
		cachedSshPqcKex.preferred = preferredResult
		cachedSshPqcKex.strict = strictResult
	}
	return pqcRequired ? strictResult : preferredResult
}

export function injectSshPqcKexArgs(
	args,
	kexAlgorithms = resolveSshPqcKexAlgorithms({ pqcRequired: Boolean(mtlsPolicy?.pqcRequired) })
) {
	if (!Array.isArray(args)) return args
	if (kexAlgorithms === null || kexAlgorithms === undefined) return args
	if (typeof kexAlgorithms !== 'string' || !SSH_KEX_LIST_RE.test(kexAlgorithms)) {
		throw new Error('invalid SSH KexAlgorithms specification')
	}
	let alreadyHasKex = false
	for (let i = 0; i < args.length; i++) {
		const a = args[i]
		if (typeof a !== 'string') continue
		if (a === '--') break
		if (/^-oKexAlgorithms(?:=|\s+)/i.test(a)) {
			alreadyHasKex = true
			break
		}
		if (a === '-o' && i + 1 < args.length) {
			const next = args[i + 1]
			if (typeof next === 'string' && /^KexAlgorithms(?:=|\s+)/i.test(next.trimStart())) {
				alreadyHasKex = true
				break
			}
			i += 1
		}
	}
	if (alreadyHasKex) return args
	return ['-o', `KexAlgorithms=${kexAlgorithms}`, ...args]
}

export function spawnWithSshPqc(
	command,
	args,
	options,
	{ pqcRequired = Boolean(mtlsPolicy?.pqcRequired), probeFn = null, spawnImpl = spawn } = {}
) {
	const enrichedOptions =
		options && typeof options === 'object'
			? { ...options, env: withMacOsPathEnv(options.env || process.env) }
			: { env: withMacOsPathEnv(process.env) }
	if (command === 'ssh' && Array.isArray(args)) {
		const kex = resolveSshPqcKexAlgorithms({ pqcRequired, probeFn })
		if (pqcRequired && !kex) {
			throw new Error(
				'PQC is required (pqcRequired=true), but local ssh does not support post-quantum KEX; refusing to spawn classical-only ssh'
			)
		}
		return spawnImpl(command, injectSshPqcKexArgs(args, kex), enrichedOptions)
	}
	return spawnImpl(command, args, enrichedOptions)
}

// ── Safe mTLS Primary-Transport Fallback Tracker ────────────────────────────
// When optional mTLS is enabled on a remote peer and the TLS 1.3 handshake fails,
// we safely fall back to the already-encrypted primary transport (Tailcat WireGuard
// or SSH tunnel) so communication is never blocked, and proactively re-probe mTLS
// every 30s to upgrade back once mTLS recovers. Strict mode (`mtlsPolicy.required`
// or `machine.mtls_required === true`) NEVER falls back (fail-closed invariant).
const mtlsFallbackState = new Map() // machineId -> { active: true, reason: string, since: number, lastProbeAt: number }
const MTLS_RECOVERY_INTERVAL_MS = 30_000

const MTLS_FAILURE_CODES = new Set([
	'UNABLE_TO_VERIFY_LEAF_SIGNATURE',
	'CERT_HAS_EXPIRED',
	'CERT_NOT_YET_VALID',
	'DEPTH_ZERO_SELF_SIGNED_CERT',
	'SELF_SIGNED_CERT_IN_CHAIN',
	'UNABLE_TO_GET_ISSUER_CERT',
	'UNABLE_TO_GET_ISSUER_CERT_LOCALLY',
	'ERR_TLS_CERT_ALTNAME_INVALID',
	'HOSTNAME_MISMATCH',
	'EPROTO'
])

export function isMtlsFailureError(err, machine = null) {
	if (!err) return false
	const code = String(err.code || '')
	const msg = String(err.message || err || '')
	if (code.startsWith('ERR_TLS_') || code.startsWith('ERR_SSL_') || MTLS_FAILURE_CODES.has(code)) {
		return true
	}
	if (machine) {
		const primaryPort = Number(machine.remote_port) || DEFAULT_LATTICE_PORT
		const mtlsPortNum = Number(machine.mtls_port)
		if (Number.isInteger(mtlsPortNum) && mtlsPortNum > 0 && mtlsPortNum !== primaryPort) {
			if (
				code === 'ECONNREFUSED' ||
				code === 'ECONNRESET' ||
				code === 'ETIMEDOUT' ||
				code === 'EPIPE' ||
				/timeout|timed out|econnrefused|econnreset|etimedout|socket hang up/i.test(msg)
			) {
				return true
			}
		}
	}
	if (
		/fingerprint mismatch|wrong version number|ssl|tls|certificate|handshake|alert|eproto|socket hang up/i.test(
			msg
		)
	) {
		return true
	}
	return false
}

function isMtlsRequiredForMachine(machine) {
	if (mtlsPolicy.envLockedRequired) return true
	if (!machine) return Boolean(mtlsPolicy.enabled && mtlsPolicy.required)
	if (machine.id === 'local') return Boolean(mtlsPolicy.enabled && mtlsPolicy.required)
	if (typeof machine.mtls_required === 'boolean') return machine.mtls_required
	// Fail-shut default: whenever mTLS is ON for a machine, require it (no silent fallback)
	// unless mtls_required: false was explicitly configured.
	if (typeof machine.mtls === 'boolean') return machine.mtls
	if (readNetworkSettings().mtls_default_for_peers) return true
	return Boolean(mtlsPolicy.enabled && mtlsPolicy.required)
}

function isMtlsFallbackActive(machine) {
	return Boolean(machine?.id && !isMtlsRequiredForMachine(machine) && mtlsFallbackState.get(machine.id)?.active)
}

function machineWantsMtls(machine) {
	if (isMtlsRequiredForMachine(machine)) return true
	if (machine && typeof machine.mtls === 'boolean') return machine.mtls
	if (readNetworkSettings().mtls_default_for_peers) return true
	return Boolean(mtlsPolicy.enabled)
}

function machineUsesMtls(machine) {
	if (isMtlsFallbackActive(machine)) return false
	return machineWantsMtls(machine)
}

function resolvePrimaryRemotePort(machine) {
	return Number(machine?.remote_port) || DEFAULT_LATTICE_PORT
}

function resolveMachineRemotePort(machine) {
	if (
		machineUsesMtls(machine) &&
		Number.isInteger(Number(machine?.mtls_port)) &&
		Number(machine.mtls_port) > 0
	) {
		return Number(machine.mtls_port)
	}
	return resolvePrimaryRemotePort(machine)
}

function activateMtlsFallback(machine, reason = 'mTLS handshake failed') {
	if (!machine?.id || machine.id === 'local') return { activated: false, restartedTunnel: false }
	if (isMtlsRequiredForMachine(machine)) return { activated: false, restartedTunnel: false }
	const now = Date.now()
	const prev = mtlsFallbackState.get(machine.id)
	const cleanReason = String(reason || 'mTLS handshake failed').trim().slice(0, 240)
	mtlsFallbackState.set(machine.id, {
		active: true,
		reason: cleanReason,
		since: prev?.since || now,
		lastProbeAt: now
	})
	invalidatePeerHttpsAgents(machine.id)

	let restartedTunnel = false
	const primaryPort = resolvePrimaryRemotePort(machine)
	const mtlsPortNum = Number(machine.mtls_port)
	const portDiffers = Number.isInteger(mtlsPortNum) && mtlsPortNum > 0 && mtlsPortNum !== primaryPort
	if (
		!prev?.active &&
		portDiffers &&
		machineSupervisor?.hasActiveTunnel?.(machine.id) &&
		machineSupervisor.getActiveRemotePort?.(machine.id) !== primaryPort
	) {
		restartedTunnel = true
		void machineSupervisor.startTunnel(machine)
	}
	if (!prev?.active || prev.reason !== cleanReason) {
		broadcastMachinesCatalogNow()
	}
	return { activated: true, restartedTunnel }
}

function clearMtlsFallback(machineId) {
	if (!machineId) return false
	const had = mtlsFallbackState.delete(machineId)
	invalidatePeerHttpsAgents(machineId)
	if (had) {
		broadcastMachinesCatalogNow()
	}
	return had
}

function machineOuterTransport(machine) {
	if (!machine || machine.id === 'local') return 'local-loopback'
	return machineMode(machine) === 'tailcat' ? 'tailcat-wireguard' : 'ssh-tunnel'
}

async function attemptMtlsRecovery(machine) {
	if (!machine?.id || machine.id === 'local') return false
	if (isMtlsRequiredForMachine(machine)) return false
	if (!machineWantsMtls(machine)) return false
	const entry = mtlsFallbackState.get(machine.id)
	if (!entry?.active) return false
	entry.lastProbeAt = Date.now()

	let material
	try {
		material = resolveMachineTlsMaterial(machine)
	} catch {
		return false
	}
	const primaryPort = resolvePrimaryRemotePort(machine)
	const mtlsPortNum = Number(machine.mtls_port)
	const portDiffers = Number.isInteger(mtlsPortNum) && mtlsPortNum > 0 && mtlsPortNum !== primaryPort
	// When mtls_port differs from remote_port and the active tunnel is pinned to primaryPort,
	// we cannot probe mtls_port through the primary-port tunnel without bouncing it; skip
	// background disruption unless same-port (explicit PATCH / reconnect / test-mtls re-tries it).
	if (portDiffers && machineSupervisor?.hasActiveTunnel?.(machine.id)) {
		return false
	}
	const effectivePort = machineSupervisor
		? machineSupervisor.getEffectiveLocalPort(machine.id, machine.local_port)
		: machine.local_port
	if (!effectivePort) return false

	try {
		const res = await testMtlsHandshake({
			host: '127.0.0.1',
			port: effectivePort,
			serverName: machine.mtls_server_name || 'localhost',
			fingerprint: machine.mtls_fingerprint || null,
			material,
			pqcRequired: Boolean(mtlsPolicy.pqcRequired),
			probeBridge: true,
			timeoutMs: 2500
		})
		if (res.ok) {
			clearMtlsFallback(machine.id)
			return true
		}
	} catch {
		/* stay safely on primary transport */
	}
	return false
}

function machineBaseUrl(machine, effectivePort) {
	const proto = machineUsesMtls(machine) ? 'https' : 'http'
	return `${proto}://127.0.0.1:${effectivePort}`
}

function resolveMachineTlsMaterial(machine) {
	if (machine?.id && machine.id !== 'local' && machine.mtls_has_custom_certs) {
		return loadPeerTlsMaterial({
			tlsDir: mtlsPolicy.tlsDir,
			machineId: machine.id,
			fallbackRole: 'ui'
		})
	}
	if (activeTlsMaterial) return activeTlsMaterial
	return loadPeerTlsMaterial({
		tlsDir: mtlsPolicy.tlsDir,
		machineId: machine?.id && machine.id !== 'local' ? machine.id : null,
		fallbackRole: 'ui'
	})
}

function getMachineTlsClientOptions(machine) {
	return buildMtlsTlsOptions({
		tlsDir: mtlsPolicy.tlsDir,
		role: 'ui',
		serverName: machine?.mtls_server_name || 'localhost',
		fingerprint: machine?.mtls_fingerprint || null,
		material: resolveMachineTlsMaterial(machine),
		policy: mtlsPolicy
	})
}

function invalidatePeerHttpsAgents(machineId = null) {
	for (const [key, agent] of Array.from(peerHttpsAgents.entries())) {
		if (!machineId || key.startsWith(`${machineId}|`)) {
			try {
				agent.destroy()
			} catch {
				/* ignore */
			}
			peerHttpsAgents.delete(key)
		}
	}
}

function machineHttpsAgent(machine) {
	if (!machineUsesMtls(machine)) return httpsAgent
	const serverName = machine?.mtls_server_name || 'localhost'
	const fingerprint = machine?.mtls_fingerprint || null
	const hasCustom = Boolean(machine?.mtls_has_custom_certs)
	if (!hasCustom && serverName === 'localhost' && !fingerprint && activeTlsMaterial) {
		return httpsAgent
	}
	const certTag = hasCustom
		? machine?.mtls_cert_fingerprint || 'custom'
		: activeTlsMaterial?.certFingerprintSha256 || 'default'
	const key = `${machine?.id || ''}|${certTag}|${serverName}|${fingerprint || ''}`
	let agent = peerHttpsAgents.get(key)
	if (!agent) {
		agent = createMtlsHttpsAgent({
			tlsDir: mtlsPolicy.tlsDir,
			role: 'ui',
			serverName,
			fingerprint,
			material: resolveMachineTlsMaterial(machine),
			policy: mtlsPolicy
		})
		peerHttpsAgents.set(key, agent)
	}
	return agent
}

function getLocalMtlsCertMeta() {
	const raw = readLocalMachineFile()
	let mat = activeTlsMaterial
	if (!mat) {
		try {
			mat = loadTlsMaterial({ tlsDir: mtlsPolicy.tlsDir, role: 'ui' })
		} catch {
			mat = null
		}
	}
	return {
		has_custom_certs: Boolean(raw.mtls_has_custom_certs),
		ca_fingerprint: mat?.caFingerprintSha256 ?? null,
		cert_fingerprint: mat?.certFingerprintSha256 ?? null,
		cert_subject: mat?.subjectCN ?? null,
		cert_not_after: mat?.certNotAfter ?? null
	}
}

function validateMtlsCertsInput(raw) {
	if (raw === undefined || raw === null) return null
	if (typeof raw !== 'object' || Array.isArray(raw)) {
		const err = new Error('mtls_certs must be an object with ca_pem, cert_pem, and key_pem')
		err.status = 400
		throw err
	}
	const ca = typeof raw.ca_pem === 'string' ? raw.ca_pem : raw.ca_pem ? String(raw.ca_pem) : ''
	const cert = typeof raw.cert_pem === 'string' ? raw.cert_pem : raw.cert_pem ? String(raw.cert_pem) : ''
	const key = typeof raw.key_pem === 'string' ? raw.key_pem : raw.key_pem ? String(raw.key_pem) : ''
	const providedCount = [ca, cert, key].filter((v) => v.trim().length > 0).length
	if (providedCount === 0) return null
	if (providedCount < 3) {
		const err = new Error(
			'All three PEM files (ca_pem, cert_pem, and key_pem) are required when uploading mTLS certificates'
		)
		err.status = 400
		throw err
	}
	return { ca_pem: ca, cert_pem: cert, key_pem: key }
}

function ensureLocalPkiInitialized() {
	try {
		return loadTlsMaterial({ tlsDir: mtlsPolicy.tlsDir, role: 'ui' })
	} catch (initialErr) {
		// Only auto-init when files are missing (ENOENT); never swallow symlink or invalid cert errors
		if (initialErr?.code !== 'ENOENT' && !/ENOENT/i.test(String(initialErr?.message || ''))) {
			throw initialErr
		}
		try {
			execFileSync(resolveLatticeCliBinary(), ['tls', 'init', '--dir', mtlsPolicy.tlsDir], {
				timeout: 15_000,
				encoding: 'utf8',
				stdio: ['ignore', 'pipe', 'pipe'],
				env: withMacOsPathEnv(process.env)
			})
		} catch (initErr) {
			const detail = String(initErr?.stderr || initErr?.message || '').trim()
			const err = new Error(
				`Local mTLS certificates not found in ${mtlsPolicy.tlsDir} and auto-init failed${detail ? ` (${detail})` : ''}. Upload certificates or run 'lattice tls init'.`
			)
			err.status = 400
			throw err
		}
		return loadTlsMaterial({ tlsDir: mtlsPolicy.tlsDir, role: 'ui' })
	}
}

async function stopLiveMtlsListener() {
	if (mtlsPolicy.envLockedRequired) {
		const err = new Error('mTLS is required by host policy and cannot be turned off')
		err.status = 403
		throw err
	}
	if (mainServerIsMtls) {
		const err = new Error('Cannot disable mTLS live while main web server is bound in strict mTLS mode')
		err.status = 400
		throw err
	}
	const prevSrv = mtlsServer
	mtlsServer = null
	if (prevSrv) {
		await new Promise((resolve) => {
			let done = false
			const finish = () => {
				if (done) return
				done = true
				resolve()
			}
			const t = setTimeout(finish, 1500)
			t.unref?.()
			try {
				prevSrv.close(() => {
					clearTimeout(t)
					finish()
				})
				prevSrv.closeAllConnections?.()
			} catch {
				clearTimeout(t)
				finish()
			}
		})
	}
	mtlsPolicy.enabled = false
	mtlsPolicy.required = false
	splitMtlsPort = null
	mtlsListenerPort = null
	activeTlsMaterial = null
	const prevAgent = httpsAgent
	httpsAgent = createDefaultHttpsAgent()
	try {
		prevAgent.destroy()
	} catch {
		/* ignore */
	}
	invalidatePeerHttpsAgents()
	try {
		updateMtlsDiscoveryWebPort(defaultRuntimeDir(), null)
	} catch {
		/* non-fatal discovery update */
	}
}

async function startLiveMtlsListener(requestedPort = null) {
	const nextMaterial = ensureLocalPkiInitialized()
	activeTlsMaterial = nextMaterial

	if (mainServerIsMtls) {
		mtlsPolicy.enabled = true
		mtlsListenerPort = port
		reloadTlsContext()
		return { port }
	}

	const fallbackPort = port + 1 <= 65535 ? port + 1 : DEFAULT_MTLS_PORT
	const targetPort =
		requestedPort !== null && requestedPort !== undefined
			? Number(requestedPort)
			: mtlsPolicy.mtlsPort || fallbackPort
	if (!isValidMtlsPort(targetPort, port)) {
		const err = new Error(
			`mtls_port must be an integer between 1024 and 65535, not 22, and must not equal listen port (${port})`
		)
		err.status = 400
		throw err
	}

	const currentAddr = mtlsServer?.listening ? mtlsServer.address() : null
	const currentPort = typeof currentAddr === 'object' && currentAddr ? currentAddr.port : null
	if (mtlsServer && currentPort === targetPort) {
		mtlsPolicy.enabled = true
		mtlsPolicy.mtlsPort = targetPort
		splitMtlsPort = targetPort
		mtlsListenerPort = targetPort
		reloadTlsContext()
		return { port: targetPort }
	}

	if (mtlsServer) {
		const oldSrv = mtlsServer
		mtlsServer = null
		await new Promise((resolve) => {
			try {
				oldSrv.close(() => resolve())
				oldSrv.closeAllConnections?.()
			} catch {
				resolve()
			}
		})
	}

	const nextSrv = https.createServer(
		buildMtlsServerOptions({ material: nextMaterial, policy: mtlsPolicy }),
		(req, res) => {
			req._latticeMtlsListener = true
			return requestHandler(req, res)
		}
	)
	nextSrv.on('connection', (socket) => {
		socket.setNoDelay(true)
	})
	nextSrv.on('tlsClientError', () => {})
	nextSrv.on('upgrade', (req, socket, head) => {
		req._latticeMtlsListener = true
		return upgradeHandler(req, socket, head)
	})
	nextSrv.keepAliveTimeout = 65_000
	nextSrv.headersTimeout = 70_000
	nextSrv.requestTimeout = 0

	const boundPort = await new Promise((resolve, reject) => {
		const onErr = (err) => {
			const e = new Error(
				err?.code === 'EADDRINUSE'
					? `mTLS port ${targetPort} is already in use on 127.0.0.1`
					: `Failed to start mTLS listener on port ${targetPort}: ${err?.message || err}`
			)
			e.status = err?.code === 'EADDRINUSE' ? 409 : 500
			reject(e)
		}
		nextSrv.once('error', onErr)
		nextSrv.listen(targetPort, '127.0.0.1', () => {
			nextSrv.removeListener('error', onErr)
			const addr = nextSrv.address()
			resolve(typeof addr === 'object' && addr ? addr.port : targetPort)
		})
	})

	mtlsServer = nextSrv
	mtlsPolicy.enabled = true
	mtlsPolicy.mtlsPort = boundPort
	splitMtlsPort = boundPort
	mtlsListenerPort = boundPort
	reloadTlsContext()
	try {
		updateMtlsDiscoveryWebPort(defaultRuntimeDir(), boundPort)
	} catch {
		/* non-fatal discovery update */
	}
	return { port: boundPort }
}

function isSafeTestMtlsHost(rawHost) {
	const h = String(rawHost || '').trim().toLowerCase()
	if (!h || h.length > 253) return false
	if (/[\s/@\\]/.test(h)) return false
	const bare = h.startsWith('[') && h.endsWith(']') ? h.slice(1, -1) : h
	if (bare === '127.0.0.1' || bare === 'localhost' || bare === '::1') return true
	// Block cloud metadata & link-local SSRF targets
	if (
		bare === '0.0.0.0' ||
		bare === '::' ||
		bare === '100.100.100.200' ||
		bare.startsWith('169.254.') ||
		bare.startsWith('fe80:') ||
		bare.startsWith('::ffff:169.254.') ||
		bare === 'metadata.google.internal' ||
		bare === 'metadata.azure.internal' ||
		bare.endsWith('.metadata.google.internal')
	) {
		return false
	}
	return /^[a-z0-9.:_-]+$/.test(bare)
}

function findMachineByLocalPort(portNum) {
	const p = Number(portNum)
	if (!Number.isInteger(p) || p <= 0) return null
	const list = readTunnels()
	for (const m of list) {
		const eff = machineSupervisor ? machineSupervisor.getEffectiveLocalPort(m.id, m.local_port) : m.local_port
		const effWeb = machineSupervisor ? machineSupervisor.getEffectiveWebLocalPort(m.id, m.local_port) : m.local_port
		if (Number(eff) === p || Number(effWeb) === p || Number(m.local_port) === p) {
			return m
		}
	}
	return null
}

function detectDaemonIpcMtls() {
	try {
		const disc = readMtlsDiscovery(defaultRuntimeDir())
		if (disc?.control_tls_port) return true
		if (disc?.required) return true
	} catch {
		/* ignore */
	}
	return Boolean(mtlsPolicy.required || process.env.LATTICE_MTLS === '1' || process.env.LATTICE_MTLS === 'true')
}

function buildEncryptionStatus({
	outerTransport,
	innerMtls,
	mtlsRequired,
	daemonIpcMtls,
	remoteEncryption = null,
	peerFingerprint = null,
	socketPqc = null,
	fallbackActive = false,
	fallbackReason = null
}) {
	const mat = activeTlsMaterial
	const remotePqc =
		remoteEncryption?.pqc && typeof remoteEncryption.pqc === 'object' ? remoteEncryption.pqc : null
	return {
		outer_transport: outerTransport,
		inner_mtls: Boolean(innerMtls),
		mtls_required: Boolean(mtlsRequired),
		fallback_active: Boolean(fallbackActive),
		fallback_reason: fallbackActive ? (fallbackReason || null) : null,
		tls_version: innerMtls ? 'TLSv1.3' : null,
		daemon_ipc_mtls: Boolean(daemonIpcMtls),
		ca_fingerprint_sha256: remoteEncryption?.ca_fingerprint_sha256 ?? mat?.caFingerprintSha256 ?? null,
		cert_fingerprint_sha256:
			remoteEncryption?.cert_fingerprint_sha256 ?? peerFingerprint ?? mat?.certFingerprintSha256 ?? null,
		cert_not_after: remoteEncryption?.cert_not_after ?? mat?.certNotAfter ?? null,
		pqc: {
			preferred_group: remotePqc?.preferred_group ?? 'X25519MLKEM768',
			strict_groups: remotePqc?.strict_groups ?? PQC_STRICT_GROUPS,
			ciphers: Array.isArray(remotePqc?.ciphers)
				? remotePqc.ciphers
				: PQC_TLS13_CIPHERS.split(':'),
			required: Boolean(remotePqc?.required ?? mtlsPolicy.pqcRequired),
			...(socketPqc?.cipher ? { negotiated_cipher: socketPqc.cipher } : {}),
			...(socketPqc?.keyExchange ? { negotiated_group: socketPqc.keyExchange } : {})
		}
	}
}

function reloadTlsContext() {
	const nextMaterial = loadTlsMaterial({ tlsDir: mtlsPolicy.tlsDir, role: 'ui' })
	activeTlsMaterial = nextMaterial
	const ctxOpts = buildMtlsServerOptions({ material: nextMaterial, policy: mtlsPolicy })
	if (mainServerIsMtls && serverRef && typeof serverRef.setSecureContext === 'function') {
		serverRef.setSecureContext(ctxOpts)
	}
	if (mtlsServer && typeof mtlsServer.setSecureContext === 'function') {
		mtlsServer.setSecureContext(ctxOpts)
	}
	const prevAgent = httpsAgent
	httpsAgent = createDefaultHttpsAgent()
	try {
		prevAgent.destroy()
	} catch {
		/* ignore */
	}
	for (const agent of peerHttpsAgents.values()) {
		try {
			agent.destroy()
		} catch {
			/* ignore */
		}
	}
	peerHttpsAgents.clear()
	return {
		ok: true,
		reloaded_at: new Date().toISOString(),
		ca_fingerprint_sha256: nextMaterial.caFingerprintSha256,
		cert_fingerprint_sha256: nextMaterial.certFingerprintSha256,
		cert_not_after: nextMaterial.certNotAfter,
		subject_cn: nextMaterial.subjectCN
	}
}

/**
 * Atomically update `web_mtls_port` in `<runtimeDir>/mtls.json` (mode `0o600`),
 * preserving all daemon-owned fields (`control_tls_port`, `pty_tls_port`,
 * `control_addr`, `pty_addr`, fingerprints, etc.) and rejecting symlinks via `lstatSync`.
 */
export function updateMtlsDiscoveryWebPort(runtimeDir, webMtlsPort) {
	if (!runtimeDir || typeof runtimeDir !== 'string') return null
	const normalizedPort =
		webMtlsPort === null || webMtlsPort === undefined ? null : Number(webMtlsPort)
	if (
		normalizedPort !== null &&
		(!Number.isInteger(normalizedPort) || normalizedPort < 1 || normalizedPort > 65535)
	) {
		throw new Error(`invalid web_mtls_port: ${webMtlsPort}`)
	}

	const filePath = path.join(runtimeDir, 'mtls.json')
	let existing = null
	try {
		const stat = fs.lstatSync(filePath)
		if (stat.isSymbolicLink()) {
			throw new Error(`refusing to update symlinked mtls discovery file: ${filePath}`)
		}
		if (!stat.isFile()) {
			throw new Error(`refusing to update non-regular mtls discovery file: ${filePath}`)
		}
		const parsed = JSON.parse(fs.readFileSync(filePath, 'utf8'))
		if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
			throw new Error(`invalid mtls discovery object in ${filePath}`)
		}
		existing = parsed
	} catch (err) {
		if (err?.code === 'ENOENT') {
			if (normalizedPort === null) return null
			existing = {
				version: 1,
				enabled: true,
				required: Boolean(mtlsPolicy?.required),
				min_tls_version: '1.3',
				bind: '127.0.0.1',
				control_tls_port: 0,
				pty_tls_port: 0,
				web_mtls_port: normalizedPort,
				unix_sockets_enabled: !Boolean(mtlsPolicy?.required),
				ca_fingerprint_sha256: activeTlsMaterial?.caFingerprintSha256 || '',
				daemon_cert_fingerprint_sha256: activeTlsMaterial?.certFingerprintSha256 || '',
				daemon_cert_not_after: activeTlsMaterial?.certNotAfter || '',
				pid: process.pid
			}
		} else {
			throw err
		}
	}

	fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
	const next = {
		...existing,
		web_mtls_port: normalizedPort,
		updated_at: new Date().toISOString()
	}

	const tmpPath = path.join(runtimeDir, `.mtls.json.tmp.${process.pid}`)
	try {
		const tmpStat = fs.lstatSync(tmpPath)
		if (tmpStat.isSymbolicLink() || tmpStat.isFile()) {
			fs.unlinkSync(tmpPath)
		}
	} catch (err) {
		if (err?.code !== 'ENOENT') throw err
	}

	const payload = `${JSON.stringify(next, null, 2)}\n`
	try {
		fs.writeFileSync(tmpPath, payload, { flag: 'wx', mode: 0o600 })
		fs.chmodSync(tmpPath, 0o600)
		try {
			const destStat = fs.lstatSync(filePath)
			if (destStat.isSymbolicLink()) {
				throw new Error(`refusing to update symlinked mtls discovery file: ${filePath}`)
			}
		} catch (err) {
			if (err?.code !== 'ENOENT') throw err
		}
		fs.renameSync(tmpPath, filePath)
		fs.chmodSync(filePath, 0o600)
	} catch (err) {
		try {
			fs.unlinkSync(tmpPath)
		} catch {
			/* ignore cleanup error */
		}
		throw err
	}
	return next
}

function validateMachineMtlsPatch(payload, existing = null) {
	const out = {}
	if (payload.mtls_required !== undefined) {
		out.mtls_required = Boolean(payload.mtls_required)
	}
	if (payload.mtls !== undefined) {
		out.mtls = Boolean(payload.mtls)
	}
	if (out.mtls === false) {
		if (mtlsPolicy.envLockedRequired || out.mtls_required === true) {
			const err = new Error('mTLS is required for this machine and cannot be disabled')
			err.status = 403
			throw err
		}
		// Turning mTLS OFF clears mtls_required cleanly so UI toggles work without deadlocking.
		out.mtls_required = false
	} else if (out.mtls_required === true) {
		out.mtls = true
	} else if (out.mtls === true && out.mtls_required === undefined) {
		// Fail-shut default whenever mTLS is turned ON (new machine or OFF -> ON transition)
		// unless mtls_required: false was explicitly persisted or requested.
		const wasAlreadyMtlsOn = Boolean(existing?.mtls === true)
		if (!wasAlreadyMtlsOn) {
			out.mtls_required = true
		} else if (existing?.mtls_required === undefined) {
			out.mtls_required = true
		}
	}
	if (payload.mtls_port !== undefined) {
		if (payload.mtls_port === null || payload.mtls_port === '') {
			out.mtls_port = undefined
		} else {
			const n = Number(payload.mtls_port)
			if (!Number.isInteger(n) || n < 1024 || n > 65535 || n === 22) {
				const err = new Error('mtls_port must be an integer between 1024 and 65535 (and not 22)')
				err.status = 400
				throw err
			}
			out.mtls_port = n
		}
	}
	if (payload.mtls_server_name !== undefined) {
		if (payload.mtls_server_name === null || String(payload.mtls_server_name).trim() === '') {
			out.mtls_server_name = undefined
		} else {
			const sn = String(payload.mtls_server_name).trim()
			if (!/^[A-Za-z0-9._-]{1,253}$/.test(sn)) {
				const err = new Error('mtls_server_name must be a valid DNS hostname')
				err.status = 400
				throw err
			}
			out.mtls_server_name = sn
		}
	}
	if (payload.mtls_fingerprint !== undefined) {
		if (payload.mtls_fingerprint === null || String(payload.mtls_fingerprint).trim() === '') {
			out.mtls_fingerprint = undefined
		} else {
			const fp = normalizeSha256Fingerprint(payload.mtls_fingerprint)
			if (!fp) {
				const err = new Error('mtls_fingerprint must be a valid 64-hex SHA-256 certificate fingerprint')
				err.status = 400
				throw err
			}
			out.mtls_fingerprint = fp
		}
	}
	return out
}

/**
 * Low-latency pooled HTTP/HTTPS JSON helper backed by `httpAgent`/`httpsAgent`
 * (`keepAlive: true, noDelay: true`). Eliminates per-request TCP handshake RTT (~40ms+
 * over Tailcat/SSH tunnels) on health probes, cross-machine RPCs, and mesh relay traffic.
 * Retries once automatically on stale keep-alive socket resets before any bytes arrive.
 */
function pooledHttpJson(targetUrl, opts = {}, retryCount = 0) {
	const rawUrl = targetUrl instanceof URL ? targetUrl : new URL(String(targetUrl))
	const method = String(opts.method || 'GET').toUpperCase()
	const timeoutMs = Math.max(250, Number(opts.timeoutMs) || 15_000)
	const signal = opts.signal || null
	const payload =
		opts.body == null
			? null
			: typeof opts.body === 'string' || Buffer.isBuffer(opts.body)
				? opts.body
				: JSON.stringify(opts.body)
	const reqHeaders = {
		accept: 'application/json',
		...(opts.headers || {})
	}
	if (payload != null) {
		if (!reqHeaders['content-type'] && !reqHeaders['Content-Type']) {
			reqHeaders['content-type'] = 'application/json'
		}
		reqHeaders['content-length'] = String(Buffer.byteLength(payload))
	}
	const resolvedMachine =
		opts.machine ||
		(rawUrl.protocol === 'https:' && (rawUrl.hostname === '127.0.0.1' || rawUrl.hostname === 'localhost')
			? findMachineByLocalPort(rawUrl.port)
			: null)

	// If safe mTLS fallback is already active for this optional-mTLS machine, route cleanly
	// over the primary transport (HTTP inside Tailcat/SSH tunnel) unless explicitly probing mTLS.
	let url = rawUrl
	if (
		url.protocol === 'https:' &&
		resolvedMachine &&
		!opts._mtlsProbe &&
		isMtlsFallbackActive(resolvedMachine)
	) {
		url = new URL(url.toString())
		url.protocol = 'http:'
	}

	const isHttps = url.protocol === 'https:'
	const canFallbackToPrimary = Boolean(
		isHttps &&
			resolvedMachine &&
			resolvedMachine.id !== 'local' &&
			!opts._mtlsProbe &&
			!opts._mtlsFallbackTried &&
			!isMtlsRequiredForMachine(resolvedMachine)
	)

	const retryOverPrimary = (err, resolve, reject) => {
		const { restartedTunnel } = activateMtlsFallback(
			resolvedMachine,
			err?.message || err?.code || 'mTLS handshake failed'
		)
		const fallbackUrl = new URL(url.toString())
		fallbackUrl.protocol = 'http:'
		const nextOpts = { ...opts, agent: httpAgent, _mtlsFallbackTried: true }
		const runRetry = () => {
			if (machineSupervisor && resolvedMachine.id) {
				const effPort = machineSupervisor.getEffectiveLocalPort(
					resolvedMachine.id,
					Number(fallbackUrl.port) || resolvedMachine.local_port
				)
				if (effPort) fallbackUrl.port = String(effPort)
			}
			pooledHttpJson(fallbackUrl, nextOpts, 1).then(resolve, reject)
		}
		if (restartedTunnel) {
			const nextPort = machineSupervisor
				? machineSupervisor.getEffectiveLocalPort(resolvedMachine.id, resolvedMachine.local_port)
				: resolvedMachine.local_port
			waitForPort(nextPort, 1500).then(runRetry, runRetry)
		} else {
			runRetry()
		}
	}

	const lib = isHttps ? https : http
	let agent
	try {
		agent = isHttps
			? opts.agent || (resolvedMachine ? machineHttpsAgent(resolvedMachine) : httpsAgent)
			: opts.agent || httpAgent
	} catch (agentErr) {
		if (canFallbackToPrimary) {
			return new Promise((resolve, reject) => retryOverPrimary(agentErr, resolve, reject))
		}
		return Promise.reject(agentErr)
	}

	return new Promise((resolve, reject) => {
		if (signal?.aborted) {
			reject(signal.reason || new Error('aborted'))
			return
		}
		const t0 = performance.now()
		let settled = false
		let responseStarted = false
		let abortedBySignal = false

		const cleanup = () => {
			if (signal && onAbort) {
				try {
					signal.removeEventListener('abort', onAbort)
				} catch {
					/* ignore */
				}
			}
		}
		const finishOk = (value) => {
			if (settled) return
			settled = true
			cleanup()
			resolve(value)
		}
		const finishErr = (err) => {
			if (settled) return
			settled = true
			cleanup()
			reject(err)
		}

		const req = lib.request(
			url,
			{
				method,
				agent,
				headers: reqHeaders,
				timeout: timeoutMs
			},
			(res) => {
				responseStarted = true
				const MAX_POOLED_HTTP_BYTES = 8 * 1024 * 1024
				const chunks = []
				let totalBytes = 0
				res.on('data', (chunk) => {
					totalBytes += chunk.length
					if (totalBytes > MAX_POOLED_HTTP_BYTES) {
						req.destroy(new Error('remote response exceeded 8 MiB limit'))
						return
					}
					chunks.push(chunk)
				})
				res.on('end', () => {
					const latencyMs = Math.round(performance.now() - t0)
					const raw = Buffer.concat(chunks).toString('utf8')
					let parsed = {}
					if (raw) {
						try {
							parsed = JSON.parse(raw)
						} catch {
							parsed = {}
						}
					}
					const status = res.statusCode || 502
					finishOk({
						ok: status >= 200 && status < 300,
						status,
						body: parsed,
						raw,
						latencyMs
					})
				})
				res.on('error', (err) => finishErr(err))
			}
		)
		req.setNoDelay(true)

		const onAbort = () => {
			abortedBySignal = true
			req.destroy(signal?.reason || new Error('request aborted'))
		}
		if (signal) {
			signal.addEventListener('abort', onAbort, { once: true })
		}

		req.on('timeout', () => {
			req.destroy(new Error(`pooled HTTP timeout after ${timeoutMs}ms`))
		})
		req.on('error', (err) => {
			const code = err?.code || ''
			if (
				!responseStarted &&
				!abortedBySignal &&
				canFallbackToPrimary &&
				isMtlsFailureError(err, resolvedMachine)
			) {
				if (settled) return
				settled = true
				cleanup()
				retryOverPrimary(err, resolve, reject)
				return
			}
			const staleReset =
				!responseStarted &&
				!abortedBySignal &&
				retryCount === 0 &&
				(code === 'ECONNRESET' || code === 'EPIPE' || /socket hang up/i.test(err?.message || ''))
			if (staleReset) {
				if (settled) return
				settled = true
				cleanup()
				pooledHttpJson(url, opts, 1).then(resolve, reject)
				return
			}
			finishErr(err)
		})

		if (payload != null) req.end(payload)
		else req.end()
	})
}

/** fetch()-compatible adapter backed by `pooledHttpJson` for `createMeshLinks`. */
async function pooledFetchJson(url, init = {}) {
	const headers = { ...(init.headers || {}) }
	if (!headers['x-lattice-mesh-peer'] && !headers['X-Lattice-Mesh-Peer']) {
		headers['x-lattice-mesh-peer'] = localIdentity().machine_id
	}
	const res = await pooledHttpJson(url, {
		method: init.method || 'GET',
		headers,
		body: init.body ?? null,
		timeoutMs: init.timeoutMs || 60_000,
		signal: init.signal || null
	})
	return {
		ok: res.ok,
		status: res.status,
		json: async () => res.body
	}
}

let tunnelsCache = null
let tunnelsMtimeMs = -1
let tunnelsCheckedAt = 0

const tunnelBackupFile = `${tunnelFile}.bak`
const SERVER_STARTED_AT = Date.now()
const UPGRADE_RECONNECT_GRACE_MS = 15 * 60_000

function readTunnels() {
	const now = Date.now()
	if (tunnelsCache !== null && now - tunnelsCheckedAt < 2_000) {
		return tunnelsCache
	}
	tunnelsCheckedAt = now
	try {
		const stat = fs.statSync(tunnelFile)
		if (tunnelsCache !== null && stat.mtimeMs === tunnelsMtimeMs) {
			return tunnelsCache
		}
		const parsed = JSON.parse(fs.readFileSync(tunnelFile, 'utf8'))
		if (Array.isArray(parsed)) {
			tunnelsCache = parsed
			tunnelsMtimeMs = stat.mtimeMs
			return tunnelsCache
		}
	} catch {
		// Fall through to backup recovery below
	}
	try {
		const bakParsed = JSON.parse(fs.readFileSync(tunnelBackupFile, 'utf8'))
		if (Array.isArray(bakParsed) && bakParsed.length > 0) {
			tunnelsCache = bakParsed
			tunnelsMtimeMs = -1
			return tunnelsCache
		}
	} catch {
		/* no valid backup */
	}
	tunnelsCache = []
	tunnelsMtimeMs = -1
	return tunnelsCache
}

function writeTunnels(list) {
	fs.mkdirSync(path.dirname(tunnelFile), { recursive: true, mode: 0o700 })
	const serialized = JSON.stringify(list, null, 2)
	try {
		if (fs.existsSync(tunnelFile)) {
			const prev = fs.readFileSync(tunnelFile, 'utf8')
			const parsedPrev = JSON.parse(prev)
			if (Array.isArray(parsedPrev) && parsedPrev.length > 0) {
				const bakTmp = `${tunnelBackupFile}.${process.pid}.tmp`
				fs.writeFileSync(bakTmp, prev, { mode: 0o600 })
				fs.renameSync(bakTmp, tunnelBackupFile)
			}
		}
	} catch {
		/* best-effort backup */
	}
	const tmp = `${tunnelFile}.${process.pid}.${Date.now()}.tmp`
	fs.writeFileSync(tmp, serialized, { mode: 0o600 })
	fs.renameSync(tmp, tunnelFile)
	tunnelsCache = list
	tunnelsCheckedAt = Date.now()
	try {
		tunnelsMtimeMs = fs.statSync(tunnelFile).mtimeMs
	} catch {
		tunnelsMtimeMs = -1
	}
	broadcastMachinesCatalogNow()
}

function nextTunnelId(list, prefix) {
	for (let n = 1; n < 1000; n += 1) {
		const id = `${prefix}${n}`
		if (!list.some((item) => item.id === id)) return id
	}
	return `${prefix}${Date.now()}`
}

function validSsh(target) {
	return (
		typeof target === 'string' &&
		target.length > 0 &&
		target.length <= 200 &&
		!target.startsWith('-') &&
		(target.match(/@/g) || []).length <= 1 &&
		/^[A-Za-z0-9._@:-]+$/.test(target) &&
		/[A-Za-z0-9]/.test(target)
	)
}

function allocPort(list) {
	let p = 17327
	while (list.some((item) => item.local_port === p)) p += 1
	return p
}

function startTunnel(machine, allMachines = readTunnels()) {
	return machineSupervisor.startTunnel(machine, allMachines)
}

function stopTunnel(id) {
	machineSupervisor.stopMachine(id)
}

function portOpen(p) {
	return new Promise((resolve) => {
		const socket = net.connect({ host: '127.0.0.1', port: p })
		const done = (open) => {
			socket.destroy()
			resolve(open)
		}
		socket.setTimeout(250, () => done(false))
		socket.on('connect', () => done(true))
		socket.on('error', () => done(false))
	})
}

async function waitForPort(p, timeoutMs = 1500) {
	const deadline = Date.now() + timeoutMs
	while (Date.now() < deadline) {
		if (await portOpen(p)) return true
		await new Promise((r) => setTimeout(r, 80))
	}
	return false
}

function cleanTailcatTarget(raw) {
	const cleaned = normalizeTailcatAddress(raw)
	if (!cleaned || !isValidTailcatTarget(cleaned)) return null
	return cleaned
}

async function probeDaemonFingerprint(baseUrl, timeoutMs = 1200, machine = null) {
	try {
		const res = await pooledHttpJson(new URL('/api/rpc', baseUrl), {
			method: 'POST',
			headers: { 'x-lattice-mesh-peer': localIdentity().machine_id },
			body: { method: 'system.info', params: {} },
			timeoutMs,
			machine
		})
		if (!res.ok) return null
		const info = res.body?.result
		if (!info || typeof info !== 'object') return null
		if (info.started_at && info.pid && info.runtime_dir) {
			return `${info.runtime_dir}|${info.pid}|${info.started_at}`
		}
		return null
	} catch {
		return null
	}
}

async function fetchUpstreamMachines() {
	// Lattice UI manages remote machines directly with lattice CLI (zero sidecar needed)
	return []
}

const BROTLI_FAST_OPTS = { params: { [zlib.constants.BROTLI_PARAM_QUALITY]: 2 } }
const GZIP_FAST_OPTS = { level: 4 }
const JSON_COMPRESS_MIN_BYTES = 512

function sendJson(res, status, body, req = null) {
	const raw = Buffer.from(JSON.stringify(body), 'utf8')
	const ae = req ? String(req.headers['accept-encoding'] || '') : ''
	if (raw.length >= JSON_COMPRESS_MIN_BYTES && ae.includes('br')) {
		zlib.brotliCompress(raw, BROTLI_FAST_OPTS, (err, compressed) => {
			if (res.writableEnded || res.destroyed) return
			if (err || !compressed) {
				res.writeHead(status, { 'content-type': 'application/json', 'content-length': raw.length })
				res.end(raw)
				return
			}
			res.writeHead(status, {
				'content-type': 'application/json',
				'content-encoding': 'br',
				vary: 'Accept-Encoding',
				'content-length': compressed.length
			})
			res.end(compressed)
		})
		return
	}
	if (raw.length >= JSON_COMPRESS_MIN_BYTES && ae.includes('gzip')) {
		zlib.gzip(raw, GZIP_FAST_OPTS, (err, compressed) => {
			if (res.writableEnded || res.destroyed) return
			if (err || !compressed) {
				res.writeHead(status, { 'content-type': 'application/json', 'content-length': raw.length })
				res.end(raw)
				return
			}
			res.writeHead(status, {
				'content-type': 'application/json',
				'content-encoding': 'gzip',
				vary: 'Accept-Encoding',
				'content-length': compressed.length
			})
			res.end(compressed)
		})
		return
	}
	res.writeHead(status, {
		'content-type': 'application/json',
		'content-length': raw.length
	})
	res.end(raw)
}

// ── Bounded Compressed Static Asset Cache (Slow-4G Optimization) ────────────
const STATIC_ASSET_MIME = {
	'.js': 'text/javascript; charset=utf-8',
	'.mjs': 'text/javascript; charset=utf-8',
	'.css': 'text/css; charset=utf-8',
	'.html': 'text/html; charset=utf-8',
	'.svg': 'image/svg+xml',
	'.json': 'application/json; charset=utf-8',
	'.webmanifest': 'application/manifest+json; charset=utf-8',
	'.xml': 'text/xml; charset=utf-8',
	'.txt': 'text/plain; charset=utf-8',
	'.woff2': 'font/woff2',
	'.woff': 'font/woff',
	'.png': 'image/png',
	'.jpg': 'image/jpeg',
	'.jpeg': 'image/jpeg',
	'.webp': 'image/webp',
	'.gif': 'image/gif',
	'.ico': 'image/x-icon',
	'.avif': 'image/avif',
	'.wasm': 'application/wasm'
}
// Never re-compress already-compressed binary formats (woff2, png, jpg, webp, avif, ico, gif)
const STATIC_COMPRESSIBLE_EXTS = new Set([
	'.js',
	'.mjs',
	'.css',
	'.html',
	'.svg',
	'.json',
	'.webmanifest',
	'.xml',
	'.txt'
])
const STATIC_BROTLI_OPTS = { params: { [zlib.constants.BROTLI_PARAM_QUALITY]: 6 } }
const STATIC_GZIP_OPTS = { level: 6 }
const STATIC_CACHE_MAX_FILE_BYTES = 8 * 1024 * 1024

function acceptEncodingSupports(header, token) {
	if (!header) return false
	const parts = String(header).toLowerCase().split(',')
	for (const part of parts) {
		const [enc, ...params] = part.split(';').map((s) => s.trim())
		if (enc !== token) continue
		let q = 1
		for (const p of params) {
			if (p.startsWith('q=')) {
				const parsed = Number.parseFloat(p.slice(2))
				q = Number.isFinite(parsed) ? parsed : 0
			}
		}
		if (q > 0) return true
	}
	return false
}

function etagMatchesHeader(ifNoneMatch, etag) {
	if (!ifNoneMatch) return false
	const trimmed = String(ifNoneMatch).trim()
	if (trimmed === '*') return true
	const cleanTarget = etag.replace(/^W\//, '')
	return trimmed.split(',').some((part) => part.trim().replace(/^W\//, '') === cleanTarget)
}

export function createStaticAssetHandler({ rootDir, maxEntries = 64 } = {}) {
	const resolvedRoot = path.resolve(rootDir)
	const rootPrefix = resolvedRoot.endsWith(path.sep) ? resolvedRoot : `${resolvedRoot}${path.sep}`
	/** @type {Map<string, any>} */
	const cache = new Map()

	function cacheControlFor(pathname) {
		if (pathname.startsWith('/_app/immutable/') || pathname.startsWith('/fonts/')) {
			return 'public, max-age=31536000, immutable'
		}
		if (
			pathname.startsWith('/brand/') ||
			/^\/(?:favicon|apple-touch-icon|android-chrome|maskable-icon|mstile|safari-pinned-tab|og-image|twitter-card|site\.webmanifest|browserconfig\.xml)/.test(
				pathname
			)
		) {
			return 'public, max-age=604800, stale-while-revalidate=86400'
		}
		if (pathname === '/_app/version.json' || pathname === '/index.html') {
			return 'no-cache'
		}
		return 'public, max-age=3600'
	}

	function readRegularPrecompressed(filePath, rawMtimeMs) {
		try {
			const st = fs.lstatSync(filePath)
			if (st.isSymbolicLink() || !st.isFile() || st.mtimeMs < rawMtimeMs - 1000) return null
			if (st.size > STATIC_CACHE_MAX_FILE_BYTES) return null
			return fs.readFileSync(filePath)
		} catch {
			return null
		}
	}

	function loadAsset(pathname) {
		let decoded
		try {
			decoded = decodeURIComponent(pathname)
		} catch {
			return null
		}
		if (!decoded || decoded === '/' || decoded.includes('\0') || decoded.includes('\\')) return null
		if (decoded.endsWith('.br') || decoded.endsWith('.gz')) return null
		const rel = decoded.replace(/^\/+/, '')
		if (!rel) return null
		const fullPath = path.resolve(resolvedRoot, rel)
		if (!fullPath.startsWith(rootPrefix)) return null

		const immutable = pathname.startsWith('/_app/immutable/') || pathname.startsWith('/fonts/')
		const existing = cache.get(pathname)
		if (existing && immutable) {
			cache.delete(pathname)
			cache.set(pathname, existing)
			return existing
		}

		let st
		try {
			st = fs.lstatSync(fullPath)
		} catch {
			return null
		}
		if (st.isSymbolicLink() || !st.isFile() || st.size > STATIC_CACHE_MAX_FILE_BYTES) return null

		if (existing && existing.mtimeMs === st.mtimeMs && existing.size === st.size) {
			cache.delete(pathname)
			cache.set(pathname, existing)
			return existing
		}

		const ext = path.extname(fullPath).toLowerCase()
		const contentType = STATIC_ASSET_MIME[ext]
		if (!contentType) return null

		const raw = fs.readFileSync(fullPath)
		const compressible = STATIC_COMPRESSIBLE_EXTS.has(ext)
		let br = null
		let gz = null
		if (compressible) {
			br =
				readRegularPrecompressed(`${fullPath}.br`, st.mtimeMs) ||
				zlib.brotliCompressSync(raw, STATIC_BROTLI_OPTS)
			gz =
				readRegularPrecompressed(`${fullPath}.gz`, st.mtimeMs) ||
				zlib.gzipSync(raw, STATIC_GZIP_OPTS)
		}

		const baseTag = `${st.size.toString(16)}-${Math.trunc(st.mtimeMs).toString(16)}`
		const entry = {
			raw,
			br,
			gz,
			baseTag,
			contentType,
			cacheControl: cacheControlFor(pathname),
			compressible,
			mtimeMs: st.mtimeMs,
			size: st.size
		}

		if (cache.has(pathname)) {
			cache.delete(pathname)
		} else if (cache.size >= maxEntries) {
			const oldestKey = cache.keys().next().value
			if (oldestKey !== undefined) cache.delete(oldestKey)
		}
		cache.set(pathname, entry)
		return entry
	}

	function serve(req, res, pathname) {
		if (req.method !== 'GET' && req.method !== 'HEAD') return false
		const entry = loadAsset(pathname)
		if (!entry) return false

		const ae = String(req.headers['accept-encoding'] || '')
		let encoding = null
		let body = entry.raw
		let etag = `"${entry.baseTag}"`
		if (entry.compressible) {
			if (entry.br && acceptEncodingSupports(ae, 'br')) {
				encoding = 'br'
				body = entry.br
				etag = `"${entry.baseTag}-br"`
			} else if (entry.gz && acceptEncodingSupports(ae, 'gzip')) {
				encoding = 'gzip'
				body = entry.gz
				etag = `"${entry.baseTag}-gz"`
			}
		}

		const headers = {
			etag,
			'cache-control': entry.cacheControl
		}
		if (entry.compressible) {
			headers.vary = 'Accept-Encoding'
		}

		if (etagMatchesHeader(req.headers['if-none-match'], etag)) {
			res.writeHead(304, headers)
			res.end()
			return true
		}

		headers['content-type'] = entry.contentType
		headers['content-length'] = body.length
		if (encoding) {
			headers['content-encoding'] = encoding
		}
		res.writeHead(200, headers)
		if (req.method === 'HEAD') {
			res.end()
		} else {
			res.end(body)
		}
		return true
	}

	return {
		serve,
		cacheSize: () => cache.size,
		clear: () => cache.clear()
	}
}

async function readBody(req, maxBytes = 4 * 1024 * 1024) {
	const chunks = []
	let total = 0
	for await (const chunk of req) {
		total += chunk.length
		if (total > maxBytes) {
			throw new AttachmentError('body_too_large', `request exceeds ${maxBytes} bytes`, 413)
		}
		chunks.push(chunk)
	}
	return Buffer.concat(chunks)
}

const REMOTE_STRIP_HEADERS = new Set([
	'cookie',
	'authorization',
	'proxy-authorization',
	'origin',
	'sec-fetch-site',
	'referer',
	'x-forwarded-for',
	'x-forwarded-host',
	'x-forwarded-proto',
	'x-real-ip',
	'forwarded',
	'via',
	'keep-alive',
	'proxy-connection',
	'x-lattice-forwarded',
	'x-lattice-mesh-peer',
	'x-lattice-mesh-remote'
])

const REMOTE_PROXY_ALLOWED_PREFIXES = [
	'/api/rpc',
	'/api/policy',
	'/api/panes',
	'/api/pane/',
	'/api/bootstrap',
	'/api/fs/',
	'/api/attachments',
	'/api/system/metrics',
	'/api/usage',
	'/api/dags',
	'/api/dag-templates',
	'/api/events',
	'/api/status',
	'/api/presence',
	'/api/bridge',
	'/api/health',
	'/api/batch',
	'/api/traces',
	'/api/evals'
]

export const MESH_RBAC_POLICY_DESCRIPTORS = Object.freeze([
	{
		key: 'policy_read',
		label: 'Read Machine Policies',
		category: 'Policy Access',
		group: 'Policy Access',
		defaultEnabled: true,
		description:
			"Allow the Web UI and remote mesh peers to inspect this machine's policy settings (local CLI reads are always allowed)"
	},
	{
		key: 'policy_remote_update',
		label: 'Allow Remote Policy Updates',
		category: 'Policy Access',
		group: 'Policy Access',
		defaultEnabled: false,
		description:
			'Allow updating policy toggles from the Web UI or remote peers. Can ONLY be turned ON locally via the Lattice CLI (`lattice policy set policy_remote_update on`).'
	},
	{
		key: 'system_remote_upgrade',
		label: 'Allow Remote CLI Upgrades',
		category: 'Policy Access',
		group: 'Policy Access',
		defaultEnabled: true,
		description:
			'Allow linked Hub and Web UI peers to check and trigger automatic Lattice CLI upgrades on this machine'
	},
	{
		key: 'panes_view',
		label: 'View Panes & Terminals',
		category: 'Terminals & Panes',
		group: 'Terminals & Panes',
		defaultEnabled: true,
		description: 'Allow remote mesh peers to view workspaces, tabs, panes, and attach terminal streams'
	},
	{
		key: 'panes_spawn',
		label: 'Spawn & Manage Panes',
		category: 'Terminals & Panes',
		group: 'Terminals & Panes',
		defaultEnabled: true,
		description: 'Allow remote mesh peers to create, split, rename, and close workspaces, tabs, and panes'
	},
	{
		key: 'panes_input',
		label: 'Send Pane Input & Prompts',
		category: 'Terminals & Panes',
		group: 'Terminals & Panes',
		defaultEnabled: true,
		description: 'Allow remote mesh peers to send keystrokes, pastes, agent launches, and pane prompts'
	},
	{
		key: 'files_read',
		label: 'Browse File Explorer',
		category: 'File Explorer',
		group: 'File Explorer',
		defaultEnabled: true,
		description:
			'Allow browsing directories and inspecting file metadata in File Explorer (does not permit downloading file contents)'
	},
	{
		key: 'files_write',
		label: 'Modify / Delete File Explorer',
		category: 'File Explorer',
		group: 'File Explorer',
		defaultEnabled: true,
		description:
			'Allow creating folders, renaming, and deleting files or directories in File Explorer (does not permit uploading new files)'
	},
	{
		key: 'files_upload',
		label: 'Upload / Send Files to Machine',
		category: 'File Transfer',
		group: 'File Transfer',
		defaultEnabled: true,
		description:
			'Allow uploading or sending files, folders, and terminal attachments to this machine (enforced on both machine-to-machine and UI-to-machine transfers)'
	},
	{
		key: 'files_download',
		label: 'Download / Pull Files from Machine',
		category: 'File Transfer',
		group: 'File Transfer',
		defaultEnabled: true,
		description:
			'Allow downloading or pulling files, previews, tickets, ZIP archives, and attachments from this machine (enforced on both machine-to-machine and UI-to-machine transfers)'
	},
	{
		key: 'dags_templates',
		label: 'DAGs & Templates',
		category: 'Workflows & Automation',
		group: 'Workflows & Automation',
		defaultEnabled: true,
		description: 'Expose DAG library, saved DAG templates, and pane DAGs to remote mesh peers'
	},
	{
		key: 'queues_expose',
		label: 'Work Queues',
		category: 'Workflows & Automation',
		group: 'Workflows & Automation',
		defaultEnabled: true,
		description: 'Expose work queues (push, pull, ack, nack, stats) to remote mesh peers'
	},
	{
		key: 'messaging_expose',
		label: 'Agent Messaging',
		category: 'Workflows & Automation',
		group: 'Workflows & Automation',
		defaultEnabled: true,
		description: 'Expose durable agent messaging (send, inbox, reply, ack) to remote mesh peers'
	},
	{
		key: 'loops_expose',
		label: 'Loops & Flows',
		category: 'Workflows & Automation',
		group: 'Workflows & Automation',
		defaultEnabled: true,
		description: 'Expose automation loops, watches, schedules, and declarative flows to remote mesh peers'
	},
	{
		key: 'adapters_expose',
		label: 'Adapters & Webhooks',
		category: 'Workflows & Automation',
		group: 'Workflows & Automation',
		defaultEnabled: true,
		description: 'Expose API adapters and inbound webhook status/metadata to remote mesh peers'
	},
	{
		key: 'traces_evals_expose',
		label: 'Traces, Metrics & Evals',
		category: 'Observability & Memory',
		group: 'Observability & Memory',
		defaultEnabled: true,
		description: 'Expose traces, metrics, usage, datasets, and eval execution to remote mesh peers'
	},
	{
		key: 'memory_expose',
		label: 'Memory & Transcripts',
		category: 'Observability & Memory',
		group: 'Observability & Memory',
		defaultEnabled: true,
		description: 'Expose semantic memory recall and transcripts to remote mesh peers'
	}
])

export const MESH_RBAC_POLICY_KEYS = Object.freeze(MESH_RBAC_POLICY_DESCRIPTORS.map((d) => d.key))
export const ALWAYS_ENFORCED_TRANSFER_POLICIES = new Set(['files_upload', 'files_download'])
const ALWAYS_ENFORCED_HTTP_POLICIES = new Set(['files_upload', 'files_download', 'policy_read'])

export const READ_ONLY_BATCH_RPC_METHODS = new Set([
	'session.get',
	'session.pane.list',
	'session.pane.get',
	'system.info',
	'system.ping',
	'policy.get',
	'queue.list',
	'queue.stats',
	'queue.get',
	'loop.list',
	'adapter.list',
	'webhook.list',
	'flow.list',
	'msg.list'
])

async function mapWithConcurrency(items, concurrency, workerFn) {
	const results = new Array(items.length)
	if (items.length === 0) return results
	let cursor = 0
	const limit = Math.max(1, Math.min(concurrency, items.length))
	await Promise.all(
		Array.from({ length: limit }, async () => {
			while (true) {
				const idx = cursor++
				if (idx >= items.length) break
				results[idx] = await workerFn(items[idx], idx)
			}
		})
	)
	return results
}

export const POLICY_MUTATION_FORBIDDEN_ERROR =
	'Remote policy updates are disabled on this host (policy_remote_update=off). Run `lattice policy set policy_remote_update on` locally at the Lattice CLI to enable Web UI policy updates, or run `lattice policy set <feature> on|off` locally.'

export const POLICY_REMOTE_UPDATE_CLI_ONLY_ERROR =
	'Allow Remote Policy Updates (policy_remote_update) can only be turned ON locally via the Lattice CLI (`lattice policy set policy_remote_update on`).'

export function policyReadDisabledPayload(hostLabel = null) {
	const target = hostLabel ? `for ${hostLabel}` : 'for this machine'
	return {
		ok: false,
		read_disabled: true,
		code: 'MESH_POLICY_DENIED',
		policy_key: 'policy_read',
		error: `Reading machine policies is disabled ${target} (policy_read=off). Run \`lattice policy set policy_read on\` locally on that machine to enable.`
	}
}

export function policyRemoteUpdateBlockedPayload(reason = 'disabled') {
	if (reason === 'cli_only_enable') {
		return {
			ok: false,
			code: 'POLICY_REMOTE_UPDATE_CLI_ONLY',
			policy_key: 'policy_remote_update',
			error: POLICY_REMOTE_UPDATE_CLI_ONLY_ERROR
		}
	}
	return {
		ok: false,
		code: 'POLICY_LOCAL_CLI_ONLY',
		policy_key: 'policy_remote_update',
		error: POLICY_MUTATION_FORBIDDEN_ERROR
	}
}

export function isAttemptingRemoteEnableOfPolicyUpdate(params) {
	if (!params || typeof params !== 'object') return false
	const feature = String(params.feature || params.key || '')
		.trim()
		.toLowerCase()
	if (feature === 'policy_remote_update' && params.enabled === true) return true
	if (params.updates && typeof params.updates === 'object') {
		for (const [k, v] of Object.entries(params.updates)) {
			if (String(k || '').trim().toLowerCase() === 'policy_remote_update' && v === true) {
				return true
			}
		}
	}
	return false
}

function isPolicyReadDisabledError(err) {
	if (!err) return false
	if (err.read_disabled === true || err.policy_key === 'policy_read') return true
	const msg = typeof err === 'string' ? err : err instanceof Error ? err.message : String(err?.error || err?.message || '')
	return (err.status === 403 || /forbidden|disabled/i.test(msg)) && /\bpolicy_read\b/i.test(msg)
}

export function defaultMeshRbacPolicy() {
	const out = {}
	for (const desc of MESH_RBAC_POLICY_DESCRIPTORS) {
		out[desc.key] = desc.defaultEnabled !== false
	}
	return out
}

export function normalizeMeshRbacPolicy(raw) {
	const policy = defaultMeshRbacPolicy()
	if (!raw || typeof raw !== 'object') return policy
	const source =
		raw.policy && typeof raw.policy === 'object'
			? raw.policy
			: raw.features && typeof raw.features === 'object'
				? raw.features
				: raw
	for (const key of MESH_RBAC_POLICY_KEYS) {
		if (typeof source[key] === 'boolean') {
			policy[key] = source[key]
		}
	}
	if (Array.isArray(raw.entries)) {
		for (const entry of raw.entries) {
			if (entry && typeof entry.key === 'string' && typeof entry.enabled === 'boolean') {
				if (Object.prototype.hasOwnProperty.call(policy, entry.key)) {
					policy[entry.key] = entry.enabled
				}
			}
		}
	}
	return policy
}

export function buildMeshPolicyEntries(policy = defaultMeshRbacPolicy(), rawEntries = null) {
	const normalized = normalizeMeshRbacPolicy(policy)
	const rawByKey = new Map()
	if (Array.isArray(rawEntries)) {
		for (const item of rawEntries) {
			if (item && typeof item.key === 'string') {
				rawByKey.set(item.key, item)
			}
		}
	}
	const knownKeys = new Set()
	const entries = MESH_RBAC_POLICY_DESCRIPTORS.map((desc) => {
		knownKeys.add(desc.key)
		const fromRaw = rawByKey.get(desc.key)
		const enabled = Boolean(normalized[desc.key])
		return {
			key: desc.key,
			label: fromRaw?.label || desc.label,
			category: desc.category,
			group: desc.group,
			description: fromRaw?.description || desc.description,
			enabled,
			cli_toggle: `lattice policy set ${desc.key} ${enabled ? 'off' : 'on'}`
		}
	})
	if (Array.isArray(rawEntries)) {
		for (const item of rawEntries) {
			if (!item || typeof item.key !== 'string' || knownKeys.has(item.key)) continue
			knownKeys.add(item.key)
			const enabled = Boolean(item.enabled)
			const category = String(item.category || item.group || 'Other')
			entries.push({
				key: item.key,
				label: String(item.label || item.key),
				category,
				group: category,
				description: String(item.description || ''),
				enabled,
				cli_toggle: `lattice policy set ${item.key} ${enabled ? 'off' : 'on'}`
			})
		}
	}
	return entries
}

export function isForbiddenPolicyMutationRpc(method, params = null) {
	if (typeof method === 'string') {
		const m = method.trim().toLowerCase()
		if (m === 'policy.set' || m === 'policy.reset') return true
		if (m === 'session.batch' || m === 'batch') {
			const ops = Array.isArray(params?.ops)
				? params.ops
				: Array.isArray(params?.commands)
					? params.commands
					: []
			return ops.some((op) => isForbiddenPolicyMutationRpc(op?.method, op?.params))
		}
	}
	return false
}

export function findForbiddenPolicyMutationRpc(body, { isBatchEndpoint = false } = {}) {
	if (!body) return false
	if (isBatchEndpoint) {
		const ops = Array.isArray(body)
			? body
			: Array.isArray(body?.ops)
				? body.ops
				: Array.isArray(body?.commands)
					? body.commands
					: []
		return ops.some((op) => isForbiddenPolicyMutationRpc(op?.method, op?.params))
	}
	const items = Array.isArray(body) ? body : [body]
	return items.some((item) => isForbiddenPolicyMutationRpc(item?.method, item?.params))
}

function collectRpcCallsFromPayload(body, { isBatchEndpoint = false } = {}) {
	const out = []
	const visit = (item, depth = 0) => {
		if (!item || typeof item !== 'object' || depth > 4) return
		const m = String(item.method || '').trim().toLowerCase()
		if (!m) return
		const p = item.params && typeof item.params === 'object' ? item.params : {}
		if (m === 'session.batch' || m === 'batch') {
			const ops = Array.isArray(p.ops) ? p.ops : Array.isArray(p.commands) ? p.commands : []
			for (const op of ops) visit(op, depth + 1)
			return
		}
		out.push({ method: m, params: p })
	}
	if (isBatchEndpoint) {
		const ops = Array.isArray(body)
			? body
			: Array.isArray(body?.ops)
				? body.ops
				: Array.isArray(body?.commands)
					? body.commands
					: []
		for (const op of ops) visit(op, 0)
		return out
	}
	const items = Array.isArray(body) ? body : [body]
	for (const item of items) visit(item, 0)
	return out
}

const RPC_EXEMPT_READ_ONLY_METHODS = new Set([
	'system.info',
	'system.ping',
	'health',
	'bridge.status',
	'auth.hello',
	'mesh.identity'
])

const RPC_PANES_SPAWN_EXACT = new Set([
	'session.apply',
	'pane.respawn',
	'session.pty.cleanup',
	'session.pane.resize',
	'session.tab.layout',
	'session.pane.zoom',
	'session.ui.set',
	'seat.spawn_shell',
	'seat.open_live_tui',
	'seat.swap_harness',
	'orchestrator.bootstrap',
	'orchestrator.restart_pty'
])

const RPC_PANES_INPUT_EXACT = new Set([
	'agent.tell',
	'agent.ask',
	'agent.reply',
	'agent.broadcast',
	'seat.delegate',
	'orchestrator.chat',
	'approval.resolve',
	'approval.create',
	'escalation.respond'
])

const RPC_PANES_VIEW_EXACT = new Set([
	'agent.list',
	'agent.roster',
	'agent.resolve',
	'agent.find',
	'agent.whoami',
	'agent.read',
	'agent.wait',
	'session.focus',
	'session.workspace.focus',
	'session.tab.focus',
	'session.pane.focus',
	'session.pane.wait',
	'session.pane.scroll',
	'session.bootstrap',
	'session.list',
	'seat.list',
	'seat.get',
	'seat.activity',
	'orchestrator.status',
	'orchestrator.suggest',
	'approval.list',
	'escalation.list',
	'harness.list',
	'harness.detect',
	'harness.models',
	'endpoint.list',
	'presence.list'
])

const RPC_WATCH_INPUT_METHODS = new Set([
	'watch.start',
	'watch.once',
	'watch.set',
	'watch.restart',
	'watch.on',
	'watch.enable',
	'watch.resume',
	'watch.toggle',
	'watch.stop',
	'watch.pause',
	'watch.off',
	'watch.remove',
	'watch.kill.cancel'
])

const RPC_SPAWN_AND_INPUT_COMPOUND_METHODS = new Set([
	'seat.open_live_tui',
	'seat.swap_harness',
	'seat.delegate',
	'orchestrator.bootstrap',
	'orchestrator.restart_pty',
	'escalation.respond',
	'session.pane.respawn',
	'pane.respawn'
])

const RPC_EVAL_EXEC_COMPOUND_METHODS = new Set([
	'eval.run',
	'eval.run.start',
	'eval.run.resume',
	'eval.judge.calibrate'
])

const RPC_WATCH_PANES_VIEW_METHODS = new Set([
	'watch.panes',
	'watch.list_all'
])

const RPC_FILES_DOWNLOAD_RE = /^(?:artifact|files?)\.(?:read|get|download)$/
const RPC_FILES_READ_RE = /^(?:artifact\.(?:list|stat)|files?\.(?:list|stat|tree|search|cwd))$/
const RPC_FILES_UPLOAD_RE = /^(?:artifact\.(?:write|upload)|files?\.upload)$/
const RPC_PANES_SPAWN_RE =
	/^(?:session\.(?:workspace|tab|pane)\.(?:new|create|open|split|close|delete|rename|kill|remove|move|swap|restart|respawn)|(?:workspace|tab)\.(?:new|create|open|split|close|delete|rename|kill|remove|move|swap|restart|respawn))$/
const RPC_PANES_INPUT_RE =
	/^session\.pane\.(?:input|paste|message|tell|launch|send_keys|send_text|ask|broadcast|reply|run|interrupt|clear)$/
const RPC_PANES_VIEW_RE =
	/^(?:session\.(?:get|state|export|find)|session\.(?:workspace|tab|pane)\.(?:get|list|read|find|status|capture|screen|snapshot))$/
const HTTP_PANES_SPAWN_RE =
	/^\/api\/session\/(?:workspace|tab|pane)\/(?:new|create|open|split|close|delete|rename|kill|remove|move|swap|restart|respawn)(?:\/|$)/
const HTTP_PANES_INPUT_RE = /^\/api\/pane\/(?:input|paste|message|tell|send|keys|launch)(?:\/|$)/
const HTTP_PANES_VIEW_RE = /^\/api\/pane\/(?:capture|screen|snapshot)(?:\/|$)/
const HTTP_FS_READ_RE = /^\/api\/fs\/(?:list|cwd|stat|tree|search)(?:\/|$)/
const HTTP_FS_WRITE_RE = /^\/api\/fs\/(?:mkdir|rename|delete|rm|write|move)(?:\/|$)/
const HTTP_FS_UPLOAD_RE = /^\/api\/fs\/(?:upload|attachments)(?:\/|$)/
const HTTP_FS_DOWNLOAD_RE = /^\/api\/fs\/(?:download|download-ticket|download-zip|read)(?:\/|$)/
const HTTP_UPLOAD_ABORT_RE = /^\/api\/(?:fs|attachments)\/upload\/[a-f0-9]{24}$/

function isUploadAbortDelete(httpMethod, lowerPath) {
	return httpMethod === 'DELETE' && HTTP_UPLOAD_ABORT_RE.test(lowerPath)
}

const RPC_SPAWN_WITH_EXEC_PARAMS = new Set([
	'session.workspace.open',
	'session.workspace.create',
	'session.workspace.new',
	'workspace.open',
	'workspace.create',
	'workspace.new',
	'session.tab.open',
	'session.tab.create',
	'session.tab.new',
	'tab.open',
	'tab.create',
	'tab.new',
	'session.pane.open',
	'session.pane.split',
	'session.pane.create',
	'session.pane.new',
	'session.pane.restart',
	'session.apply',
	'seat.spawn_shell'
])

function hasSpawnExecParams(params, depth = 0) {
	// Fail closed on overly deep nesting (matching Rust mesh_policy.rs depth >= 16 => true)
	if (depth >= 16) return true
	if (!params || typeof params !== 'object') return false
	if (Array.isArray(params)) {
		return params.some((item) => hasSpawnExecParams(item, depth + 1))
	}
	const hasNonEmptyStr = (v) => typeof v === 'string' && v.trim().length > 0
	const hasNonEmptyArgs = (v) =>
		(Array.isArray(v) && v.some((a) => String(a ?? '').trim().length > 0)) || hasNonEmptyStr(v)
	const isNonDefaultProgram = (v) => {
		if (typeof v !== 'string') return false
		const trimmed = v.trim().toLowerCase()
		return trimmed.length > 0 && trimmed !== 'sh' && trimmed !== '/bin/sh'
	}
	if (
		hasNonEmptyArgs(params.args) ||
		hasNonEmptyStr(params.command) ||
		hasNonEmptyStr(params.prompt) ||
		hasNonEmptyStr(params.message) ||
		isNonDefaultProgram(params.program) ||
		hasNonEmptyStr(params.harness)
	) {
		return true
	}
	for (const val of Object.values(params)) {
		if (val && typeof val === 'object' && hasSpawnExecParams(val, depth + 1)) {
			return true
		}
	}
	return false
}

export const REMOTE_EXEMPT_HTTP_PATHS = new Set([
	'GET /api/health',
	'HEAD /api/health',
	'GET /api/bridge',
	'HEAD /api/bridge',
	'GET /api/policy',
	'HEAD /api/policy',
	'GET /api/bootstrap',
	'GET /api/auth/me',
	'GET /api/presence',
	'GET /api/events',
	'POST /api/mesh/poll',
	'POST /api/mesh/result',
	'POST /api/rpc',
	'POST /api/batch'
])

/**
 * Return the full ordered list of Mesh RBAC policy keys required for a remote peer to
 * invoke `rpcMethod` (with optional `params`).
 *
 * - Returns `[]` ONLY for explicitly exempt read-only metadata/discovery RPCs.
 * - Returns `['unknown_rpc']` for unmapped RPC methods (fail-closed default!).
 */
export function requiredMeshPolicyKeysForRpc(rpcMethod, params = null) {
	const rpc = String(rpcMethod || '').trim().toLowerCase()
	if (!rpc) return ['unknown_rpc']
	if (RPC_EXEMPT_READ_ONLY_METHODS.has(rpc)) return []
	if (rpc === 'policy.get') return ['policy_read']
	if (rpc === 'policy.set' || rpc === 'policy.reset') return ['policy_remote_update']
	if (rpc === 'system.update.status' || rpc === 'system.update.check' || rpc === 'system.update.install') {
		return ['system_remote_upgrade']
	}
	// Fail closed immediately for any always-forbidden remote RPC (defense-in-depth parity with Rust)
	if (!isAllowedRemoteRpcMethod(rpc)) return ['unknown_rpc']

	// Memory & transcripts MUST be checked BEFORE `adapter.*` and `seat.*`!
	if (
		rpc.startsWith('memory.') ||
		rpc.startsWith('transcript.') ||
		rpc.startsWith('seat.transcript.') ||
		rpc.startsWith('adapter.transcript.')
	) {
		return ['memory_expose']
	}

	// Agent spawn/open: control-bus defaults to 'opencode' when program/harness is omitted,
	// so ALWAYS require `panes_input` unless explicitly spawning plain `sh`/`/bin/sh` with no exec params.
	if (rpc === 'agent.open' || rpc === 'agent.spawn') {
		const p = params && typeof params === 'object' ? params : null
		const keys = ['panes_spawn']
		const explicitPlainShell = Boolean(
			p &&
				typeof p.program === 'string' &&
				(p.program.trim().toLowerCase() === 'sh' || p.program.trim().toLowerCase() === '/bin/sh') &&
				!hasSpawnExecParams(p)
		)
		if (!explicitPlainShell) {
			keys.push('panes_input')
		}
		const hasDagTemplate = Boolean(
			p &&
				((typeof p.template === 'string' && p.template.trim().length > 0) ||
					(typeof p.dag_template === 'string' && p.dag_template.trim().length > 0))
		)
		if (hasDagTemplate) keys.push('dags_templates')
		return keys
	}
	if (RPC_SPAWN_AND_INPUT_COMPOUND_METHODS.has(rpc)) {
		return ['panes_spawn', 'panes_input']
	}
	if (RPC_SPAWN_WITH_EXEC_PARAMS.has(rpc)) {
		const p = params && typeof params === 'object' ? params : null
		const keys = hasSpawnExecParams(p) ? ['panes_spawn', 'panes_input'] : ['panes_spawn']
		const hasDagTemplate = Boolean(
			p &&
				((typeof p.template === 'string' && p.template.trim().length > 0) ||
					(typeof p.dag_template === 'string' && p.dag_template.trim().length > 0))
		)
		if (hasDagTemplate) keys.push('dags_templates')
		return keys
	}
	if (rpc === 'agent.inbox' || rpc === 'session.pane.inbox' || rpc === 'notifications.push') {
		return ['messaging_expose']
	}

	if (rpc === 'session.pane.attach') {
		const keys = ['panes_input']
		const hasFiles = Array.isArray(params?.files) && params.files.length > 0
		const hasFilePaths = Array.isArray(params?.file_paths) && params.file_paths.length > 0
		const hasSavedPaths = Array.isArray(params?.saved_paths) && params.saved_paths.length > 0
		if (hasFilePaths || hasSavedPaths) keys.push('files_read')
		if (hasFiles || hasFilePaths || hasSavedPaths) keys.push('files_upload')
		return keys
	}

	// Exact pane view/input/spawn sets (check focus/view before generic session.workspace.*/session.tab.*)
	if (RPC_PANES_VIEW_EXACT.has(rpc)) return ['panes_view']
	if (RPC_PANES_INPUT_EXACT.has(rpc)) return ['panes_input']
	if (RPC_PANES_SPAWN_EXACT.has(rpc)) return ['panes_spawn']
	if (RPC_PANES_SPAWN_RE.test(rpc)) return ['panes_spawn']
	if (RPC_PANES_INPUT_RE.test(rpc)) return ['panes_input']
	if (RPC_PANES_VIEW_RE.test(rpc)) return ['panes_view']

	// Watches & schedules (mutating/prompt-sending watches also require `panes_input`;
	// pane-listing watch helpers also require `panes_view`)
	if (RPC_WATCH_INPUT_METHODS.has(rpc)) return ['loops_expose', 'panes_input']
	if (RPC_WATCH_PANES_VIEW_METHODS.has(rpc)) return ['loops_expose', 'panes_view']
	if (rpc.startsWith('watch.') || rpc.startsWith('schedule.') || rpc.startsWith('loop.') || rpc.startsWith('flow.')) {
		return ['loops_expose']
	}

	// DAGs, templates, bundles & registry (compound spawn/input checks on mutating bundle ops)
	if (rpc === 'bundle.start' || rpc === 'bundle.finish_step') {
		return ['dags_templates', 'panes_spawn', 'panes_input']
	}
	if (rpc === 'bundle.cancel' || rpc === 'bundle.delete') {
		return ['dags_templates', 'panes_spawn']
	}
	if (
		rpc.startsWith('dag.') ||
		rpc.startsWith('dag_template.') ||
		rpc.startsWith('template.') ||
		rpc.startsWith('bundle.') ||
		rpc.startsWith('registry.')
	) {
		return ['dags_templates']
	}

	// Files & artifacts (4 separated buckets: files_download, files_read, files_upload, files_write)
	if (rpc.startsWith('artifact.') || rpc.startsWith('file.') || rpc.startsWith('files.')) {
		if (RPC_FILES_DOWNLOAD_RE.test(rpc)) return ['files_download']
		if (RPC_FILES_READ_RE.test(rpc)) return ['files_read']
		if (RPC_FILES_UPLOAD_RE.test(rpc)) return ['files_upload']
		return ['files_write']
	}

	// Work queues
	if (rpc.startsWith('queue.')) return ['queues_expose']

	// Durable messaging & mailbox
	if (rpc.startsWith('msg.') || rpc.startsWith('mailbox.')) return ['messaging_expose']

	// Outbound API adapters & inbound webhooks
	if (rpc.startsWith('adapter.') || rpc.startsWith('webhook.')) return ['adapters_expose']

	// Eval execution/calibration also spawns & sends prompts to panes
	if (RPC_EVAL_EXEC_COMPOUND_METHODS.has(rpc)) {
		return ['traces_evals_expose', 'panes_spawn', 'panes_input']
	}

	// Traces, evals, metrics, scores, usage & datasets
	if (
		rpc.startsWith('trace.') ||
		rpc.startsWith('eval.') ||
		rpc.startsWith('metrics.') ||
		rpc.startsWith('dataset.') ||
		rpc.startsWith('score.') ||
		rpc.startsWith('usage.')
	) {
		return ['traces_evals_expose']
	}

	// Fail-closed default for any unknown RPC method from a remote mesh peer!
	return ['unknown_rpc']
}

/**
 * Map an HTTP route, WebSocket upgrade path, or RPC method name to its controlling
 * Mesh RBAC policy key (one of the 14 boolean feature toggles, or `'unknown_rpc'` for
 * fail-closed unmapped RPCs), or `null` for explicitly exempt read-only status/identity probes.
 */
export function requiredMeshPolicyForRequest(method, pathname, rpcMethod = null) {
	const httpMethod = String(method || 'GET').trim().toUpperCase()
	const rawPath = String(pathname || '').trim().split('?')[0]
	const normPath = rawPath.replace(/\/{2,}/g, '/').replace(/\/+$/, '') || '/'
	const lowerPath = normPath.toLowerCase()
	const rpc = rpcMethod ? String(rpcMethod).trim().toLowerCase() : ''

	// RPC method mapping takes precedence when an RPC method is supplied
	if (rpc) {
		const keys = requiredMeshPolicyKeysForRpc(rpc, null)
		return keys.length > 0 ? keys[0] : null
	}

	// Policy read & update routes
	if (lowerPath === '/api/policy/set') {
		return 'policy_remote_update'
	}
	if (lowerPath === '/api/policy' || /^\/api\/machines\/[^/]+\/api\/policy$/.test(lowerPath)) {
		return httpMethod === 'GET' || httpMethod === 'HEAD' ? 'policy_read' : 'policy_remote_update'
	}

	// Always-readable status, health, and identity probes
	if (
		lowerPath === '/api/health' ||
		lowerPath === '/api/bridge' ||
		lowerPath === '/api/bootstrap' ||
		lowerPath === '/api/auth/me' ||
		lowerPath === '/api/presence' ||
		lowerPath === '/ws/presence' ||
		/^\/api\/machines\/[^/]+\/status$/.test(lowerPath)
	) {
		return null
	}

	// WebSocket terminal streams
	if (lowerPath === '/ws/raw' || lowerPath === '/ws') {
		return 'panes_view'
	}

	// Panes & sessions
	if (httpMethod === 'POST' && HTTP_PANES_SPAWN_RE.test(lowerPath)) return 'panes_spawn'
	if (httpMethod === 'POST' && HTTP_PANES_INPUT_RE.test(lowerPath)) return 'panes_input'
	if (httpMethod === 'POST' && lowerPath === '/api/pane/seen') return 'panes_view'
	if (httpMethod === 'GET' && lowerPath === '/api/pane/read') return 'panes_view'
	if (lowerPath === '/api/pane/inbox' || lowerPath.startsWith('/api/pane/inbox/')) return 'messaging_expose'
	if (
		(httpMethod === 'GET' || httpMethod === 'HEAD') &&
		(HTTP_PANES_VIEW_RE.test(lowerPath) ||
			lowerPath === '/api/session' ||
			lowerPath === '/api/panes' ||
			lowerPath === '/api/status')
	) {
		return 'panes_view'
	}

	// Keep chunked upload abort cleanup (`DELETE /api/fs/upload/:id` and `DELETE /api/attachments/upload/:id`) allowed
	if (isUploadAbortDelete(httpMethod, lowerPath)) {
		return null
	}

	// Filesystem & attachments (4 separated non-overlapping buckets: files_upload, files_download, files_write, files_read)
	if (
		(httpMethod === 'POST' || httpMethod === 'PUT') &&
		(HTTP_FS_UPLOAD_RE.test(lowerPath) || lowerPath === '/api/attachments' || lowerPath.startsWith('/api/attachments/'))
	) {
		return 'files_upload'
	}
	if (
		((httpMethod === 'GET' || httpMethod === 'HEAD' || httpMethod === 'POST') && HTTP_FS_DOWNLOAD_RE.test(lowerPath)) ||
		((httpMethod === 'GET' || httpMethod === 'HEAD') && lowerPath.startsWith('/api/attachments/'))
	) {
		return 'files_download'
	}
	if (
		(httpMethod === 'POST' || httpMethod === 'PUT' || httpMethod === 'DELETE') &&
		HTTP_FS_WRITE_RE.test(lowerPath)
	) {
		return 'files_write'
	}
	if (HTTP_FS_READ_RE.test(lowerPath)) {
		return 'files_read'
	}

	// DAGs & templates
	if (
		lowerPath === '/api/dag' ||
		lowerPath.startsWith('/api/dag/') ||
		lowerPath === '/api/dags' ||
		lowerPath.startsWith('/api/dags/') ||
		lowerPath === '/api/dag-library' ||
		lowerPath.startsWith('/api/dag-library/') ||
		lowerPath === '/api/dag-templates' ||
		lowerPath.startsWith('/api/dag-templates/') ||
		lowerPath === '/api/templates' ||
		lowerPath.startsWith('/api/templates/')
	) {
		return 'dags_templates'
	}

	// Queues
	if (lowerPath === '/api/queues' || lowerPath.startsWith('/api/queues/') || lowerPath.startsWith('/api/queue/')) {
		return 'queues_expose'
	}

	// Messaging
	if (lowerPath === '/api/messages' || lowerPath.startsWith('/api/messages/') || lowerPath.startsWith('/api/msg/')) {
		return 'messaging_expose'
	}

	// Loops & flows
	if (
		lowerPath === '/api/loops' ||
		lowerPath.startsWith('/api/loops/') ||
		lowerPath.startsWith('/api/loop/') ||
		lowerPath === '/api/flows' ||
		lowerPath.startsWith('/api/flows/') ||
		lowerPath.startsWith('/api/flow/')
	) {
		return 'loops_expose'
	}

	// Adapters & inbound webhooks
	if (
		lowerPath === '/api/adapters' ||
		lowerPath.startsWith('/api/adapters/') ||
		lowerPath === '/api/webhooks' ||
		lowerPath.startsWith('/api/webhooks/') ||
		(httpMethod === 'POST' && lowerPath.startsWith('/webhooks/'))
	) {
		return 'adapters_expose'
	}

	// Traces, evals, metrics & usage
	if (
		lowerPath === '/api/traces' ||
		lowerPath.startsWith('/api/traces/') ||
		lowerPath === '/api/evals' ||
		lowerPath.startsWith('/api/evals/') ||
		lowerPath === '/api/metrics' ||
		lowerPath.startsWith('/api/metrics/') ||
		lowerPath === '/api/datasets' ||
		lowerPath.startsWith('/api/datasets/') ||
		lowerPath === '/api/system/metrics' ||
		lowerPath === '/api/usage'
	) {
		return 'traces_evals_expose'
	}

	// Memory & transcripts
	if (
		lowerPath === '/api/memory' ||
		lowerPath.startsWith('/api/memory/') ||
		lowerPath === '/api/transcripts' ||
		lowerPath.startsWith('/api/transcripts/')
	) {
		return 'memory_expose'
	}

	return null
}

const LOCAL_CLI_MTLS_CN_RE = /^(?:lattice-)?(?:cli|tui)(?:\..+)?$/i

function isLoopbackAddr(addr) {
	const raw = String(addr || '').trim().toLowerCase()
	if (!raw) return false
	if (raw === '::1') return true
	const v4 = raw.startsWith('::ffff:') ? raw.slice(7) : raw
	return net.isIPv4(v4) && v4.startsWith('127.')
}

/**
 * Determine whether an inbound request arrived from a remote mesh peer rather than
 * the local user/browser/CLI on this host.
 */
export function isRemoteMeshRequest(req, opts = {}) {
	if (!req || typeof req !== 'object') return false
	const headers = req.headers || {}
	const hasMeshPeerHeader = String(headers['x-lattice-mesh-peer'] || '').trim().length > 0
	const hasMeshRemoteHeader = String(headers['x-lattice-mesh-remote'] || '').trim().length > 0
	if (hasMeshPeerHeader) {
		return true
	}
	if (String(headers['x-lattice-mesh-remote'] || '').trim() === '1') {
		return true
	}
	const sock = req.socket
	if (sock?.encrypted && sock.authorized === true) {
		try {
			const peerCert = typeof sock.getPeerCertificate === 'function' ? sock.getPeerCertificate() : null
			const cn = typeof peerCert?.subject?.CN === 'string' ? peerCert.subject.CN.trim() : ''
			const peerFp = peerCert?.fingerprint256 ? normalizeSha256Fingerprint(peerCert.fingerprint256) : null
			const localFp = activeTlsMaterial?.certFingerprintSha256 || null
			const matchesLocalHostCert = Boolean(
				peerFp &&
					localFp &&
					peerFp.length === localFp.length &&
					timingSafeEqual(Buffer.from(peerFp, 'hex'), Buffer.from(localFp, 'hex'))
			)
			if (
				!hasMeshPeerHeader &&
				!hasMeshRemoteHeader &&
				isLoopbackAddr(sock.remoteAddress) &&
				((cn && LOCAL_CLI_MTLS_CN_RE.test(cn)) || matchesLocalHostCert)
			) {
				return false
			}
			if (peerCert && typeof peerCert === 'object' && Object.keys(peerCert).length > 0) {
				return true
			}
		} catch {
			/* ignore */
		}
	}
	if (req._latticeMtlsListener === true) {
		return true
	}
	const isHeadlessNode = opts.headless !== undefined ? Boolean(opts.headless) : process.env.LATTICE_HEADLESS === '1'
	if (isHeadlessNode) {
		const isFromWebSock =
			req._latticeWebSock === true || (Boolean(sock) && !sock.remoteAddress && !sock.encrypted)
		if (!isFromWebSock) return true
	}
	return false
}

const MESH_POLICY_CACHE_TTL_MS = 2_000
let meshPolicyCache = null
let meshPolicyCachedAt = 0
let meshPolicyInFlight = null
let meshPolicyRawEntriesCache = null

export function resetMeshPolicyCache() {
	meshPolicyCache = null
	meshPolicyCachedAt = 0
	meshPolicyInFlight = null
	meshPolicyRawEntriesCache = null
}

/**
 * Synchronous O(1) read of the cached local Mesh RBAC policy (triggers a non-blocking
 * background refresh whenever the 2s TTL expires). Used by WebSocket frame handlers and
 * SSE/presence stream filters.
 */
function getCachedLocalMeshPolicySync() {
	const now = Date.now()
	if (!meshPolicyCache || now - meshPolicyCachedAt >= MESH_POLICY_CACHE_TTL_MS) {
		void getCachedLocalMeshPolicy().catch(() => {})
	}
	return meshPolicyCache || defaultMeshRbacPolicy()
}

/**
 * Fetch and cache the local node's Mesh RBAC policy (2s TTL) from the local daemon
 * (`policy.get`), falling back to all-ON defaults if the daemon does not yet respond.
 */
export async function getCachedLocalMeshPolicy({ fresh = false } = {}) {
	const now = Date.now()
	if (!fresh && meshPolicyCache && now - meshPolicyCachedAt < MESH_POLICY_CACHE_TTL_MS) {
		return meshPolicyCache
	}
	if (!fresh && meshPolicyInFlight) {
		return meshPolicyInFlight
	}
	const loadPromise = (async () => {
		try {
			if (!controlBusRef) {
				const fallback = defaultMeshRbacPolicy()
				meshPolicyCache = fallback
				meshPolicyCachedAt = Date.now()
				return fallback
			}
			const raw = await controlBusRef.dispatch('policy.get', {})
			const normalized = normalizeMeshRbacPolicy(raw)
			meshPolicyCache = normalized
			meshPolicyRawEntriesCache = Array.isArray(raw?.entries) ? raw.entries : null
			meshPolicyCachedAt = Date.now()
			return normalized
		} catch {
			const fallback = defaultMeshRbacPolicy()
			meshPolicyCache = fallback
			meshPolicyCachedAt = Date.now()
			return fallback
		} finally {
			meshPolicyInFlight = null
		}
	})()
	meshPolicyInFlight = loadPromise
	return loadPromise
}

function transferPolicyBlockedPayload(policyKey) {
	if (policyKey === 'policy_read') {
		return policyReadDisabledPayload(readLocalMachineLabel())
	}
	if (policyKey === 'policy_remote_update') {
		return policyRemoteUpdateBlockedPayload('disabled')
	}
	if (policyKey === 'system_remote_upgrade') {
		return {
			ok: false,
			error:
				'Remote CLI upgrades are disabled for this machine (system_remote_upgrade=off). Run `lattice policy set system_remote_upgrade on` locally to allow.',
			code: 'MESH_POLICY_DENIED',
			policy_key: 'system_remote_upgrade'
		}
	}
	if (policyKey === 'files_upload') {
		return {
			ok: false,
			error:
				'File uploads to this machine are blocked by policy (files_upload=off). Run `lattice policy set files_upload on` locally to enable.',
			code: 'MESH_POLICY_DENIED',
			policy_key: 'files_upload'
		}
	}
	if (policyKey === 'files_download') {
		return {
			ok: false,
			error:
				'File downloads from this machine are blocked by policy (files_download=off). Run `lattice policy set files_download on` locally to enable.',
			code: 'MESH_POLICY_DENIED',
			policy_key: 'files_download'
		}
	}
	return {
		ok: false,
		error: `Blocked by node Mesh RBAC policy (${policyKey}=off). Run \`lattice policy set ${policyKey} on\` locally to enable.`,
		code: 'MESH_POLICY_DENIED',
		policy_key: policyKey
	}
}

function meshPolicyBlockedPayload(requiredKey, detail = null) {
	if (requiredKey === 'policy_read' && !detail) {
		return policyReadDisabledPayload(readLocalMachineLabel())
	}
	if (requiredKey === 'policy_remote_update' && !detail) {
		return policyRemoteUpdateBlockedPayload('disabled')
	}
	if (requiredKey === 'system_remote_upgrade' && !detail) {
		return transferPolicyBlockedPayload('system_remote_upgrade')
	}
	if (ALWAYS_ENFORCED_TRANSFER_POLICIES.has(requiredKey) && !detail) {
		return transferPolicyBlockedPayload(requiredKey)
	}
	if (requiredKey === 'unknown_rpc' || requiredKey === 'unknown_route') {
		return {
			ok: false,
			error:
				detail ||
				`Blocked by remote node Mesh RBAC policy (${requiredKey}): unmapped endpoint is not allowed from remote mesh peers.`,
			code: 'MESH_POLICY_DENIED',
			policy_key: requiredKey
		}
	}
	return {
		ok: false,
		error: `Blocked by remote node Mesh RBAC policy (${requiredKey}=off). Run \`lattice policy set ${requiredKey} on\` locally on that node to enable.`,
		code: 'MESH_POLICY_DENIED',
		policy_key: requiredKey
	}
}

function sendMeshPolicyBlocked(res, requiredKey, detail = null) {
	sendJson(res, 403, meshPolicyBlockedPayload(requiredKey, detail))
}

function isLocalTargetedRpcCall(call, remoteMatch = null, isRemoteReq = false) {
	if (remoteMatch) return false
	if (isRemoteReq) return true
	const p = call?.params && typeof call.params === 'object' ? call.params : null
	const targetRef = String(p?.machine || p?.target_machine || p?._machine || '').trim()
	if (!targetRef || LOCAL_MACHINE_ALIASES.has(targetRef.toLowerCase())) return true
	try {
		const matched = matchMachine(targetRef, meshDirectory())
		return matched?.kind === 'self'
	} catch {
		return true
	}
}

function createLocalTransferBeforeOp() {
	return async (opMethod, interpolatedParams) => {
		if (isForbiddenPolicyMutationRpc(opMethod, interpolatedParams)) {
			const err = new Error(POLICY_MUTATION_FORBIDDEN_ERROR)
			err.status = 403
			err.code = 'POLICY_LOCAL_CLI_ONLY'
			throw err
		}
		if (!isLocalTargetedRpcCall({ method: opMethod, params: interpolatedParams }, null, false)) {
			return
		}
		const reqKeys = requiredMeshPolicyKeysForRpc(opMethod, interpolatedParams)
		const enforcedKeys = reqKeys.filter((k) => ALWAYS_ENFORCED_HTTP_POLICIES.has(k))
		if (enforcedKeys.length === 0) return
		const policy = await getCachedLocalMeshPolicy({ fresh: true })
		for (const reqKey of enforcedKeys) {
			if (policy[reqKey] === false) {
				const payload = transferPolicyBlockedPayload(reqKey)
				const err = new Error(payload.error)
				err.status = 403
				err.policy_key = reqKey
				err.code = payload.code
				if (reqKey === 'policy_read') err.read_disabled = true
				throw err
			}
		}
	}
}

function sanitizeRemoteRpcParams(method, params, depth = 0) {
	const clean = stripCallerHints(params && typeof params === 'object' ? params : {})
	if (depth > 4) return clean
	const m = String(method || '').trim().toLowerCase()
	if (m === 'session.batch' || m === 'batch') {
		if (Array.isArray(clean.ops)) {
			clean.ops = clean.ops.map((op) =>
				op && typeof op === 'object'
					? { ...op, params: sanitizeRemoteRpcParams(op.method, op.params, depth + 1) }
					: op
			)
		}
		if (Array.isArray(clean.commands)) {
			clean.commands = clean.commands.map((op) =>
				op && typeof op === 'object'
					? { ...op, params: sanitizeRemoteRpcParams(op.method, op.params, depth + 1) }
					: op
			)
		}
	}
	return clean
}

function createRemoteRpcBeforeOp() {
	return async (opMethod, interpolatedParams) => {
		if (isForbiddenPolicyMutationRpc(opMethod, interpolatedParams)) {
			const err = new Error(POLICY_MUTATION_FORBIDDEN_ERROR)
			err.status = 403
			err.code = 'POLICY_LOCAL_CLI_ONLY'
			throw err
		}
		assertAllowedRemoteRpcPayload(
			{ method: opMethod, params: interpolatedParams },
			{ isBatchEndpoint: false }
		)
		const reqKeys = requiredMeshPolicyKeysForRpc(opMethod, interpolatedParams)
		const needsFresh = reqKeys.some((k) => ALWAYS_ENFORCED_HTTP_POLICIES.has(k) || k === 'policy_remote_update')
		const policy = await getCachedLocalMeshPolicy({ fresh: needsFresh })
		for (const reqKey of reqKeys) {
			if (reqKey === 'unknown_rpc' || policy[reqKey] === false) {
				const payload = meshPolicyBlockedPayload(
					reqKey,
					reqKey === 'unknown_rpc'
						? `Blocked by remote node Mesh RBAC policy (unknown_rpc): method '${opMethod}' is not permitted for remote mesh peers.`
						: null
				)
				const err = new Error(payload.error)
				err.status = 403
				err.policy_key = reqKey
				err.code = payload.code || 'MESH_POLICY_DENIED'
				throw err
			}
		}
	}
}

export function isSseEventAllowedForRemote(ev, policy) {
	if (!ev || typeof ev !== 'object') return false
	const kind = String(ev.kind || ev.type || '').trim().toLowerCase()
	if (!kind) return false
	if (
		kind === 'secret_prompts_update' ||
		kind === 'machines_catalog' ||
		kind === 'machine_states' ||
		kind === 'devices_update' ||
		kind === 'preferences_updated' ||
		kind === 'policy_updated' ||
		kind === 'policy_update'
	) {
		return false
	}
	// Any event carrying a session UI document (`ev.doc`) requires `panes_view`!
	if (ev.doc !== undefined && policy && policy.panes_view === false) {
		return false
	}
	// Always-safe stream lifecycle & keepalive events
	if (
		kind === 'connected' ||
		kind === 'ping' ||
		kind === 'pong' ||
		kind === 'heartbeat' ||
		kind === 'keepalive'
	) {
		return true
	}
	// DAG events (check BEFORE generic `pane_*`!)
	if (kind === 'pane_dag_update' || kind.startsWith('pane_dag_') || kind.startsWith('dag_')) {
		return !policy || policy.dags_templates !== false
	}
	// Messaging & inbox events (check BEFORE generic `pane_*`!)
	if (kind === 'pane_inbox' || kind === 'agent_reply' || kind.startsWith('msg_') || kind.startsWith('mailbox_')) {
		return !policy || policy.messaging_expose !== false
	}
	if (kind === 'agent_notification') {
		const n = ev.notification
		const isWatchNotif = Boolean(
			n &&
				typeof n === 'object' &&
				(String(n.id || '').toLowerCase().startsWith('watch-') ||
					String(n.source || '').toLowerCase() === 'watch')
		)
		if (isWatchNotif) return !policy || policy.loops_expose !== false
		return !policy || policy.messaging_expose !== false
	}
	// Loops, watches & kill schedules
	if (
		kind === 'watches_update' ||
		kind.startsWith('watch_') ||
		kind.startsWith('watches_') ||
		kind.startsWith('kill_') ||
		kind.startsWith('loop_') ||
		kind.startsWith('flow_') ||
		kind.startsWith('schedule_')
	) {
		return !policy || policy.loops_expose !== false
	}
	// Usage, traces, evals & metrics
	if (
		kind === 'usage_update' ||
		kind.startsWith('usage_') ||
		kind.startsWith('trace_') ||
		kind.startsWith('eval_') ||
		kind.startsWith('metrics_')
	) {
		return !policy || policy.traces_evals_expose !== false
	}
	// Session, workspace, tab, pane & presence view events
	if (
		kind === 'session_snapshot' ||
		kind === 'session_event' ||
		kind === 'session_change' ||
		kind === 'agent_statuses' ||
		kind === 'presence' ||
		kind.startsWith('session_') ||
		kind.startsWith('workspace_') ||
		kind.startsWith('tab_') ||
		kind.startsWith('pane_')
	) {
		return !policy || policy.panes_view !== false
	}
	// Fail closed for any unknown SSE event kind!
	return false
}

export const REMOTE_FORBIDDEN_RPC_PREFIXES = [
	'policy.set',
	'policy.reset',
	'policy.overview',
	'mesh.peers',
	'devices.',
	'machines.',
	'secret.',
	'bindings.info',
	'watch.global',
	'watch.kill.schedule',
	'watch.remove_all',
	'watch.clear',
	'vault.',
	'adapter.create',
	'adapter.upsert',
	'adapter.delete',
	'adapter.cursor.reset',
	'adapter.overview',
	'harness.upsert',
	'harness.delete',
	'endpoint.upsert',
	'endpoint.delete',
	'schedule.upsert',
	'schedule.toggle',
	'schedule.delete',
	'schedule.run_now',
	'registry.register',
	'registry.delete',
	'registry.clear',
	'registry.set_default',
	'registry.rename',
	'flow.apply',
	'flow.delete',
	'flow.overview',
	'loop.create',
	'loop.upsert',
	'loop.delete',
	'loop.pause',
	'loop.resume',
	'loop.run_now',
	'loop.overview',
	'webhook.create',
	'webhook.upsert',
	'webhook.delete',
	'webhook.test',
	'webhook.overview',
	'settings.get',
	'settings.update',
	'settings.set',
	'memory.delete',
	'memory.prune',
	'memory.maintain',
	'memory.pin',
	'queue.create',
	'queue.delete',
	'queue.purge',
	'queue.pause',
	'queue.resume',
	'queue.dlq.replay',
	'queue.overview',
	'msg.overview',
	'trace.enable',
	'trace.disable',
	'trace.purge',
	'trace.prune',
	'eval.judge.set',
	'eval.job.create',
	'eval.job.update',
	'eval.job.delete',
	'eval.template.create',
	'eval.dataset.delete',
	'eval.dataset.item.delete',
	'eval.dataset.item.archive',
	'eval.dataset.item.update',
	'eval.run.cancel',
	'eval.score.delete',
	'eval.score_config.archive',
	'eval.flag.delete',
	'eval.queue.create',
	'eval.target.create',
	'eval.target.upsert',
	'eval.target.delete',
	'eval.target.toggle',
	'orchestrator.switch_harness',
	'tls.'
]

export function isAllowedRemoteRpcMethod(method) {
	const m = String(method || '').trim().toLowerCase()
	if (!m) return false
	if (m.endsWith('.overview')) return false
	return !REMOTE_FORBIDDEN_RPC_PREFIXES.some((pfx) => m === pfx || m.startsWith(pfx))
}

function normalizeRemoteProxyPath(rawPathname) {
	const raw = String(rawPathname || '')
	if (/(?:%2f|%5c|%00|\\)/i.test(raw)) return null
	let decoded
	try {
		decoded = decodeURIComponent(raw)
	} catch {
		return null
	}
	const collapsed = '/' + decoded.replace(/^\/+/, '').replace(/\/{2,}/g, '/')
	const segs = collapsed.split('/')
	if (segs.some((s) => s === '.' || s === '..')) return null
	return collapsed
}

export function assertAllowedRemoteRpcPayload(body, { isBatchEndpoint = false } = {}) {
	const checkMethod = (m) => {
		if (!isAllowedRemoteRpcMethod(m)) {
			const err = new Error(`RPC method '${m}' cannot be invoked via remote machine proxy`)
			err.status = 403
			err.code = 'FORBIDDEN_PROXY_RPC'
			throw err
		}
	}
	const checkBatchOps = (ops) => {
		if (!Array.isArray(ops)) return
		if (ops.length > 64) {
			const err = new Error('batch exceeds maximum of 64 operations')
			err.status = 400
			throw err
		}
		for (const op of ops) {
			const om = String(op?.method || '').trim().toLowerCase()
			if (om === 'session.batch' || om === 'batch') {
				const err = new Error('nested session.batch calls are not permitted')
				err.status = 400
				throw err
			}
			if (om) checkMethod(om)
		}
	}
	if (isBatchEndpoint) {
		const ops = Array.isArray(body) ? body : Array.isArray(body?.ops) ? body.ops : Array.isArray(body?.commands) ? body.commands : []
		checkBatchOps(ops)
		return
	}
	const items = Array.isArray(body) ? body : [body]
	if (items.length > 64) {
		const err = new Error('JSON-RPC batch exceeds maximum of 64 operations')
		err.status = 400
		throw err
	}
	for (const it of items) {
		const m = String(it?.method || '').trim().toLowerCase()
		if (!m) continue
		checkMethod(m)
		if (m === 'session.batch' || m === 'batch') {
			const p = it?.params && typeof it.params === 'object' ? it.params : {}
			checkBatchOps(Array.isArray(p.ops) ? p.ops : Array.isArray(p.commands) ? p.commands : [])
		}
	}
}

export function isBlockedRemoteProxyPath(rawPathname) {
	const normalized = normalizeRemoteProxyPath(rawPathname)
	if (!normalized) return true
	const lower = normalized.toLowerCase()
	if (
		lower === '/api/policy/overview' ||
		lower.startsWith('/api/policy/overview/') ||
		lower === '/api/policy/set' ||
		lower.startsWith('/api/policy/set/')
	) {
		return true
	}
	for (const pfx of REMOTE_PROXY_ALLOWED_PREFIXES) {
		if (lower === pfx || lower.startsWith(pfx.endsWith('/') ? pfx : `${pfx}/`)) {
			return false
		}
	}
	return true
}

const ALLOWED_EXPLICIT_HOSTS = new Set(
	String(process.env.LATTICE_ALLOWED_HOSTS || '')
		.split(',')
		.map((s) => s.trim().toLowerCase())
		.filter(Boolean)
)

function isAllowedRequestHost(req) {
	const raw = String(req.headers.host || '').trim().toLowerCase()
	// Requests arriving over Unix domain socket (`web.sock`) have no TCP remoteAddress
	if (!raw) return !req.socket?.remoteAddress
	if (/[\s/\\@]/.test(raw)) return false
	const hostOnly = raw.startsWith('[')
		? raw.slice(0, raw.indexOf(']') + 1)
		: raw.split(':')[0]
	if (hostOnly === '127.0.0.1' || hostOnly === 'localhost' || hostOnly === '[::1]') {
		return true
	}
	if (ALLOWED_EXPLICIT_HOSTS.has(hostOnly) || ALLOWED_EXPLICIT_HOSTS.has(raw)) {
		return true
	}
	if (bindScope === 'loopback') {
		return false
	}
	// When intentionally bound to LAN/Tailnet/all, validate well-formed hostname or IP literal
	return /^[a-z0-9.\-:\[\]]+$/.test(hostOnly)
}

function isSameOriginHeader(originHeader, hostHeader) {
	const rawOrigin = String(originHeader || '').trim()
	if (!rawOrigin) return true
	const rawHost = String(hostHeader || '').trim().toLowerCase()
	if (!rawHost) return false
	try {
		const parsed = new URL(rawOrigin)
		if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return false
		return parsed.host.toLowerCase() === rawHost
	} catch {
		return false
	}
}

const ACTIVE_ATTACHMENT_MIMES = new Set([
	'text/html',
	'image/svg+xml',
	'application/xhtml+xml',
	'application/xml',
	'text/xml',
	'text/javascript',
	'application/javascript',
	'application/ecmascript'
])

function applyGlobalSecurityHeaders(res) {
	res.setHeader('x-content-type-options', 'nosniff')
	res.setHeader('x-frame-options', 'DENY')
	res.setHeader('referrer-policy', 'no-referrer')
	res.setHeader('content-security-policy', "frame-ancestors 'none'")
}

function sanitizeRemoteProxyHeaders(rawHeaders, targetHost, { isUpgrade = false, hasBufferedBody = false } = {}) {
	const out = {}
	for (const [k, v] of Object.entries(rawHeaders || {})) {
		if (v == null) continue
		const lower = k.toLowerCase()
		if (REMOTE_STRIP_HEADERS.has(lower)) continue
		if (!isUpgrade && lower === 'connection') continue
		if (hasBufferedBody && lower === 'transfer-encoding') continue
		out[k] = v
	}
	out.host = targetHost
	return out
}

function isStreamingProxyPath(pathname) {
	return (
		pathname === '/api/events' ||
		pathname.startsWith('/api/fs/download') ||
		pathname.startsWith('/api/fs/upload') ||
		pathname.startsWith('/api/attachments/')
	)
}

function proxyRequest(req, res, target, body, machineId = null, retryAttempt = 0) {
	const machineObj = machineId ? readTunnels().find((item) => item.id === machineId) || null : null
	let effectiveTarget = target
	if (
		effectiveTarget.protocol === 'https:' &&
		machineObj &&
		isMtlsFallbackActive(machineObj)
	) {
		effectiveTarget = new URL(effectiveTarget.toString())
		effectiveTarget.protocol = 'http:'
	}
	const isHttps = effectiveTarget.protocol === 'https:'
	const canFallbackToPrimary = Boolean(
		isHttps &&
			machineObj &&
			machineObj.id !== 'local' &&
			retryAttempt === 0 &&
			!isMtlsRequiredForMachine(machineObj) &&
			(body !== null || req.method === 'GET' || req.method === 'HEAD' || req.method === 'OPTIONS')
	)
	const retryOverPrimary = (err) => {
		const { restartedTunnel } = activateMtlsFallback(
			machineObj,
			err?.message || err?.code || 'mTLS handshake failed'
		)
		const httpTarget = new URL(effectiveTarget.toString())
		httpTarget.protocol = 'http:'
		const runRetry = () => {
			if (res.writableEnded || res.destroyed || res.headersSent) return
			if (machineSupervisor && machineObj.id) {
				const effPort = machineSupervisor.getEffectiveLocalPort(
					machineObj.id,
					Number(httpTarget.port) || machineObj.local_port
				)
				if (effPort) httpTarget.port = String(effPort)
			}
			proxyRequest(req, res, httpTarget, body, machineId, 1)
		}
		if (restartedTunnel) {
			const nextPort = machineSupervisor
				? machineSupervisor.getEffectiveLocalPort(machineObj.id, machineObj.local_port)
				: machineObj.local_port
			waitForPort(nextPort, 1500).then(runRetry, runRetry)
		} else {
			runRetry()
		}
	}

	const lib = isHttps ? https : http
	let agent
	try {
		agent = isHttps
			? machineObj
				? machineHttpsAgent(machineObj)
				: httpsAgent
			: httpAgent
	} catch (agentErr) {
		if (canFallbackToPrimary && !res.headersSent) {
			retryOverPrimary(agentErr)
			return
		}
		if (!res.headersSent) sendJson(res, 502, { error: agentErr?.message || 'mTLS configuration error' })
		return
	}
	const headers = machineId
		? {
				...sanitizeRemoteProxyHeaders(req.headers, effectiveTarget.host, { hasBufferedBody: Boolean(body) }),
				'x-lattice-mesh-peer': localIdentity().machine_id
			}
		: { ...req.headers, host: effectiveTarget.host }
	if (body) headers['content-length'] = String(body.length)
	const streaming = isStreamingProxyPath(effectiveTarget.pathname)
	const timeoutMs = streaming ? 300_000 : 15_000
	let clientAborted = false
	const canRetryStaleSocket =
		retryAttempt === 0 && (body !== null || req.method === 'GET' || req.method === 'HEAD' || req.method === 'OPTIONS')
	const preq = lib.request(effectiveTarget, { method: req.method, headers, agent, timeout: timeoutMs }, (pres) => {
		const resHeaders = { ...pres.headers }
		// Never let a proxied remote machine plant cookies, override Hub CSP/security headers,
		// register a service worker, or serve active HTML/SVG/JS on the local Hub origin.
		if (machineId) {
			for (const k of Object.keys(resHeaders)) {
				const kl = k.toLowerCase()
				if (
					kl === 'set-cookie' ||
					kl === 'set-cookie2' ||
					kl === 'content-security-policy' ||
					kl === 'content-security-policy-report-only' ||
					kl === 'x-frame-options' ||
					kl === 'x-content-type-options' ||
					kl === 'referrer-policy' ||
					kl === 'strict-transport-security' ||
					kl === 'service-worker-allowed' ||
					kl === 'clear-site-data' ||
					kl === 'link' ||
					kl === 'refresh' ||
					kl === 'location' ||
					kl.startsWith('access-control-')
				) {
					delete resHeaders[k]
				}
			}
			resHeaders['x-content-type-options'] = 'nosniff'
			resHeaders['x-frame-options'] = 'DENY'
			resHeaders['referrer-policy'] = 'no-referrer'
			resHeaders['content-security-policy'] =
				"sandbox; default-src 'none'; img-src 'self' data:; media-src 'self'; frame-ancestors 'none'"
			const remoteCt = String(resHeaders['content-type'] || '')
				.split(';')[0]
				.trim()
				.toLowerCase()
			if (
				remoteCt &&
				(ACTIVE_ATTACHMENT_MIMES.has(remoteCt) || /(\+xml|html|script|text\/xsl)/i.test(remoteCt))
			) {
				resHeaders['content-disposition'] = 'attachment'
			}
		}
		if (streaming) resHeaders['x-accel-buffering'] = 'no'
		res.writeHead(pres.statusCode || 502, resHeaders)
		pres.pipe(res)
	})
	preq.setNoDelay(true)
	preq.on('timeout', () => {
		preq.destroy(new Error('remote bridge request timed out'))
	})
	res.on('close', () => {
		if (!res.writableEnded) {
			clientAborted = true
			preq.destroy()
		}
	})
	preq.on('error', (err) => {
		const code = err?.code || ''
		if (
			canFallbackToPrimary &&
			!clientAborted &&
			!res.headersSent &&
			isMtlsFailureError(err, machineObj)
		) {
			retryOverPrimary(err)
			return
		}
		if (
			canRetryStaleSocket &&
			!clientAborted &&
			!res.headersSent &&
			(code === 'ECONNRESET' || code === 'EPIPE' || /socket hang up/i.test(err?.message || ''))
		) {
			// Reused keep-alive socket closed by peer — retry once cleanly without flapping machine health
			proxyRequest(req, res, effectiveTarget, body, machineId, 1)
			return
		}
		if (!clientAborted && machineId) {
			machineSupervisor.noteProxyFailure(machineId, err?.message || 'remote bridge unreachable')
		}
		if (!res.headersSent) sendJson(res, 502, { error: err?.message || 'remote bridge unreachable' })
	})
	if (body) preq.end(body)
	else if (req.method === 'GET' || req.method === 'HEAD') preq.end()
	else req.pipe(preq)
}

function proxyUpgrade(req, socket, head, target, machineId = null, registerRevoke = null, retryAttempt = 0) {
	socket.setNoDelay(true)
	socket.setKeepAlive(true, 15_000)
	// Fail fast if a remote machine is offline OR its WebSocket upgrades are known-broken,
	// so Chromium's per-origin WebSocket handshake queue is NEVER stalled behind a dead remote!
	if (machineId) {
		const mState = machineSupervisor.getState(machineId)
		if (mState && (mState.status === 'offline' || mState.ws_ok === false)) {
			try {
				if (!socket.destroyed) {
					socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
				}
			} catch {
				/* ignore */
			}
			socket.destroy()
			return
		}
	}
	const isRemotePresence = Boolean(machineId && target.pathname === '/ws/presence')
	const machineObj = machineId ? readTunnels().find((item) => item.id === machineId) || null : null
	let effectiveTarget = target
	if (
		effectiveTarget.protocol === 'https:' &&
		machineObj &&
		isMtlsFallbackActive(machineObj)
	) {
		effectiveTarget = new URL(effectiveTarget.toString())
		effectiveTarget.protocol = 'http:'
	}
	const isHttps = effectiveTarget.protocol === 'https:'
	const canFallbackToPrimary = Boolean(
		isHttps &&
			machineObj &&
			machineObj.id !== 'local' &&
			retryAttempt === 0 &&
			!isMtlsRequiredForMachine(machineObj)
	)
	const retryUpgradeOverPrimary = (err) => {
		const { restartedTunnel } = activateMtlsFallback(
			machineObj,
			err?.message || err?.code || 'mTLS WebSocket handshake failed'
		)
		const httpTarget = new URL(effectiveTarget.toString())
		httpTarget.protocol = 'http:'
		const runRetry = () => {
			if (socket.destroyed) return
			if (machineSupervisor && machineObj.id) {
				const effPort = machineSupervisor.getEffectiveWebLocalPort(
					machineObj.id,
					Number(httpTarget.port) || machineObj.local_port
				)
				if (effPort) httpTarget.port = String(effPort)
			}
			proxyUpgrade(req, socket, head, httpTarget, machineId, registerRevoke, 1)
		}
		if (restartedTunnel) {
			const nextPort = machineSupervisor
				? machineSupervisor.getEffectiveWebLocalPort(machineObj.id, machineObj.local_port)
				: machineObj.local_port
			waitForPort(nextPort, 1500).then(runRetry, runRetry)
		} else {
			runRetry()
		}
	}
	const lib = isHttps ? https : http
	const headers = machineId
		? {
				...sanitizeRemoteProxyHeaders(req.headers, effectiveTarget.host, { isUpgrade: true }),
				'x-lattice-mesh-peer': localIdentity().machine_id
			}
		: { ...req.headers, host: effectiveTarget.host }
	let upgradeTlsOpts = {}
	if (isHttps) {
		try {
			upgradeTlsOpts = getMachineTlsClientOptions(machineObj)
		} catch (tlsErr) {
			if (canFallbackToPrimary) {
				retryUpgradeOverPrimary(tlsErr)
				return
			}
			try {
				if (!socket.destroyed) {
					socket.write('HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n')
				}
			} catch {
				/* ignore */
			}
			socket.destroy()
			return
		}
	}
	// Keep remote WS upgrade timeout generous enough for Tailcat DERP paths (5s for presence, 6s for PTY)
	// while still failing before stalling Chromium's same-origin WS handshake queue.
	const preq = lib.request(effectiveTarget, {
		method: 'GET',
		headers,
		agent: false,
		timeout: isRemotePresence ? 5_000 : 6_000,
		...upgradeTlsOpts
	})
	preq.setNoDelay(true)
	let upgraded = false
	const fail = (statusCode, statusText) => {
		if (upgraded) return
		// Never flap or kill a healthy Tailcat/SSH tunnel over a single WS upgrade failure or
		// an older remote lacking WS support; keep-alive `probeBridgeHealth` owns tunnel health.
		try {
			if (!socket.destroyed) {
				socket.write(`HTTP/1.1 ${statusCode} ${statusText}\r\nConnection: close\r\n\r\n`)
			}
		} catch {
			/* ignore */
		}
		socket.destroy()
	}
	preq.on('timeout', () => {
		if (machineId) {
			machineSupervisor.noteWsFailure(
				machineId,
				'Remote WebSocket upgrade timed out — update remote lattice binary and restart host'
			)
		}
		preq.destroy(new Error('remote websocket upgrade timed out'))
	})
	preq.on('upgrade', (pres, remote, remoteHead) => {
		upgraded = true
		remote.setNoDelay(true)
		remote.setKeepAlive(true, 15_000)
		remote.setTimeout(0)
		socket.setTimeout(0)
		const SAFE_WS_RESP_HEADERS = new Set([
			'upgrade',
			'connection',
			'sec-websocket-accept',
			'sec-websocket-protocol',
			'sec-websocket-extensions'
		])
		let headText = `HTTP/1.1 ${pres.statusCode} ${pres.statusMessage}\r\n`
		for (const [key, value] of Object.entries(pres.headers)) {
			if (value == null) continue
			const lk = key.toLowerCase()
			if (machineId && !SAFE_WS_RESP_HEADERS.has(lk)) continue
			for (const item of Array.isArray(value) ? value : [value]) {
				const cleanVal = String(item).replace(/[\r\n]/g, '')
				headText += `${key}: ${cleanVal}\r\n`
			}
		}
		socket.write(`${headText}\r\n`)
		if (remoteHead.length) socket.write(remoteHead)
		if (head.length) remote.write(head)
		remote.pipe(socket)
		socket.pipe(remote)
		let unsubRevoke = null
		const cleanup = () => {
			try {
				unsubRevoke?.()
			} catch {
				/* ignore */
			}
			unsubRevoke = null
			if (!remote.destroyed) remote.destroy()
			if (!socket.destroyed) socket.destroy()
		}
		if (typeof registerRevoke === 'function') {
			unsubRevoke = registerRevoke(() => {
				try {
					if (!socket.destroyed) {
						const body = Buffer.concat([Buffer.from([0x03, 0xf0]), Buffer.from('device_revoked', 'utf8')])
						const frame = Buffer.allocUnsafe(2 + body.length)
						frame[0] = 0x88
						frame[1] = body.length
						body.copy(frame, 2)
						socket.write(frame)
					}
				} catch {
					/* ignore */
				}
				cleanup()
			})
		}
		remote.on('error', cleanup)
		socket.on('error', cleanup)
		remote.on('close', cleanup)
		socket.on('close', cleanup)
	})
	preq.on('response', (pres) => {
		pres.resume()
		fail(pres.statusCode || 502, pres.statusMessage || 'Bad Gateway')
	})
	preq.on('error', (err) => {
		if (!upgraded && canFallbackToPrimary && isMtlsFailureError(err, machineObj)) {
			retryUpgradeOverPrimary(err)
			return
		}
		fail(502, 'Bad Gateway')
	})
	preq.end()
}

function tunnelTarget(id, suffix, query) {
	const tunnel = readTunnels().find((item) => item.id === id)
	if (!tunnel) return null
	const cleanSuffix = String(suffix || '').replace(/^\/+/, '')
	const pathName = cleanSuffix ? `/${cleanSuffix}` : '/'
	const queryText = query ? `?${query}` : ''
	const needsWebPort =
		cleanSuffix.startsWith('api/fs/') ||
		cleanSuffix === 'api/attachments' ||
		cleanSuffix.startsWith('api/attachments/') ||
		cleanSuffix === 'api/policy' ||
		cleanSuffix === 'api/panes' ||
		cleanSuffix === 'api/bootstrap' ||
		cleanSuffix === 'api/rpc' ||
		cleanSuffix === 'api/system/metrics' ||
		cleanSuffix === 'api/mesh/poll' ||
		cleanSuffix === 'api/mesh/result' ||
		cleanSuffix === 'api/usage' ||
		cleanSuffix === 'ws/raw' ||
		cleanSuffix === 'ws/presence'
	const effectivePort = needsWebPort
		? machineSupervisor.getEffectiveWebLocalPort(id, tunnel.local_port)
		: machineSupervisor.getEffectiveLocalPort(id, tunnel.local_port)
	return new URL(`${machineBaseUrl(tunnel, effectivePort)}${pathName}${queryText}`)
}

async function probeLocalDaemonHealth() {
	const t0 = performance.now()
	try {
		const info = await controlBus.dispatch('system.info', {})
		const latencyMs = Math.round(performance.now() - t0)
		return {
			reachable: true,
			daemon_ok: true,
			latency_ms: latencyMs,
			runtime_dir: info?.runtime_dir || defaultRuntimeDir(),
			pid: info?.pid ?? null,
			started_at: info?.started_at ?? null,
			cli_version: typeof info?.daemon_version === 'string' ? info.daemon_version : null,
			cli_revision: typeof info?.git_revision === 'string' ? info.git_revision : null
		}
	} catch (err) {
		return {
			reachable: true,
			daemon_ok: false,
			latency_ms: Math.round(performance.now() - t0),
			runtime_dir: defaultRuntimeDir(),
			error: err instanceof Error ? err.message : 'lattice daemon unreachable'
		}
	}
}

/** `lattice tailcat ping` a remote address: is the peer itself online? */
function pingTailcatPeer(address) {
	return new Promise((resolve) => {
		const clean = String(address || '').trim()
		if (!clean || clean.startsWith('-')) {
			resolve({ reachable: false, error: 'invalid tailcat address' })
			return
		}
		execFile(
			resolveLatticeCliBinary(),
			['tailcat', 'ping', '--timeout-ms', '5000', '--', clean],
			{ timeout: 8000, maxBuffer: 64 * 1024, env: withMacOsPathEnv(process.env) },
			(err, stdout) => {
				if (err) {
					resolve({ reachable: false, error: err.message })
					return
				}
				try {
					const raw = String(stdout).trim()
					let out
					try {
						out = JSON.parse(raw || '{}')
					} catch {
						out = JSON.parse(raw.split('\n').pop() || '{}')
					}
					resolve({ reachable: true, direct: Boolean(out.direct), latency_ms: out.latency_ms ?? null })
				} catch {
					resolve({ reachable: true })
				}
			}
		)
	})
}

function probeWebSocketUpgrade(baseUrl, timeoutMs = 2000, machine = null) {
	return new Promise((resolve) => {
		let parsed
		try {
			parsed = new URL(baseUrl)
		} catch {
			resolve({ ok: false, error: 'Invalid host URL' })
			return
		}
		const targetPort = Number(parsed.port) || (parsed.protocol === 'https:' ? 443 : 80)
		const host = parsed.hostname || '127.0.0.1'
		const isHttps = parsed.protocol === 'https:'
		let settled = false
		let buf = ''
		let sock
		try {
			if (isHttps) {
				const tlsOpts = getMachineTlsClientOptions(machine)
				sock = tls.connect({ host, port: targetPort, ...tlsOpts })
			} else {
				sock = net.connect({ host, port: targetPort })
			}
		} catch (err) {
			resolve({ ok: false, error: `WebSocket TLS setup failed: ${err instanceof Error ? err.message : err}` })
			return
		}
		const finish = (ok, error = null) => {
			if (settled) return
			settled = true
			clearTimeout(timer)
			try {
				sock.destroy()
			} catch {
				/* ignore */
			}
			resolve({ ok, error })
		}
		const timer = setTimeout(() => {
			finish(
				false,
				'Remote host HTTP responded, but WebSocket upgrade timed out — update remote lattice binary and restart host'
			)
		}, Math.max(500, Math.min(timeoutMs, 4500)))
		timer.unref?.()
		sock.setNoDelay(true)
		sock.once(isHttps ? 'secureConnect' : 'connect', () => {
			sock.write(
				`GET /ws/presence HTTP/1.1\r\n` +
					`Host: ${host}:${targetPort}\r\n` +
					`Upgrade: websocket\r\n` +
					`Connection: Upgrade\r\n` +
					`Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n` +
					`Sec-WebSocket-Version: 13\r\n\r\n`
			)
		})
		sock.on('data', (chunk) => {
			buf += chunk.toString('latin1')
			const lineEnd = buf.indexOf('\r\n')
			if (lineEnd === -1 && buf.length < 64) return
			const firstLine = (lineEnd === -1 ? buf : buf.slice(0, lineEnd)).trim()
			if (/^HTTP\/1\.[01]\s+101\b/i.test(firstLine)) {
				finish(true, null)
			} else {
				finish(false, `Remote host rejected WebSocket upgrade (${firstLine || 'empty response'})`)
			}
		})
		sock.once('end', () => {
			finish(
				false,
				'Remote host closed WebSocket upgrade with empty response — update remote lattice binary and restart host'
			)
		})
		sock.once('error', (err) => {
			finish(false, `WebSocket probe failed: ${err.message}`)
		})
	})
}

async function probeBridgeHealth(baseUrl, timeoutMs = 2000, machine = null) {
	if (!baseUrl || baseUrl === 'local://lattice') {
		return probeLocalDaemonHealth()
	}
	let effectiveUrl = baseUrl
	let resolvedMachine = machine
	let parsedPort = null
	try {
		const parsed = new URL(baseUrl)
		parsedPort = parsed.port ? Number(parsed.port) : null
		if (
			!resolvedMachine &&
			(parsed.hostname === '127.0.0.1' || parsed.hostname === 'localhost') &&
			parsed.port
		) {
			resolvedMachine = findMachineByLocalPort(parsed.port)
		}
		if (resolvedMachine && parsed.protocol === 'http:' && machineUsesMtls(resolvedMachine) && parsed.port) {
			effectiveUrl = machineBaseUrl(resolvedMachine, Number(parsed.port))
		}
	} catch {
		/* keep baseUrl */
	}
	try {
		const res = await pooledHttpJson(new URL('/api/bridge', effectiveUrl), {
			method: 'GET',
			headers: { 'x-lattice-mesh-peer': localIdentity().machine_id },
			timeoutMs,
			machine: resolvedMachine
		})
		const daemonOk = Boolean(res.body?.daemon_ok)
		let wsOk = true
		let wsError = null
		if (res.ok && daemonOk) {
			// Recompute wsBaseUrl after pooledHttpJson in case safe mTLS fallback switched to primary HTTP
			const wsPort =
				resolvedMachine && machineSupervisor
					? machineSupervisor.getEffectiveLocalPort(resolvedMachine.id, parsedPort || resolvedMachine.local_port)
					: parsedPort
			const wsBaseUrl = resolvedMachine && wsPort ? machineBaseUrl(resolvedMachine, wsPort) : effectiveUrl
			const wsProbeTimeout = Math.min(Math.max(timeoutMs, 3500), 4500)
			let wsRes = await probeWebSocketUpgrade(wsBaseUrl, wsProbeTimeout, resolvedMachine)
			if (
				!wsRes.ok &&
				wsBaseUrl.startsWith('https://') &&
				resolvedMachine &&
				!isMtlsRequiredForMachine(resolvedMachine) &&
				isMtlsFailureError({ message: wsRes.error }, resolvedMachine)
			) {
				activateMtlsFallback(resolvedMachine, wsRes.error || 'mTLS WebSocket probe failed')
				const httpWsUrl = wsBaseUrl.replace(/^https:\/\//i, 'http://')
				wsRes = await probeWebSocketUpgrade(httpWsUrl, wsProbeTimeout, resolvedMachine)
			} else if (!wsRes.ok) {
				// Retry once after a brief pause so a single WAN/DERP jitter never falsely degrades a healthy host
				await new Promise((r) => setTimeout(r, 250))
				wsRes = await probeWebSocketUpgrade(wsBaseUrl, wsProbeTimeout, resolvedMachine)
			}
			wsOk = wsRes.ok
			wsError = wsRes.error
		}
		return {
			reachable: res.ok,
			daemon_ok: daemonOk,
			ws_ok: wsOk,
			ws_error: wsError,
			latency_ms: res.latencyMs,
			runtime_dir: res.body?.runtime_dir || null,
			encryption: res.body?.encryption || null,
			cli_version: typeof res.body?.cli_version === 'string' ? res.body.cli_version : null,
			cli_revision: typeof res.body?.cli_revision === 'string' ? res.body.cli_revision : null
		}
	} catch {
		return {
			reachable: false,
			daemon_ok: false,
			ws_ok: false,
			ws_error: null,
			latency_ms: null,
			runtime_dir: null,
			encryption: null,
			cli_version: null,
			cli_revision: null
		}
	}
}

const paneInbox = new Map() // seat_id -> Array<{ id, from, to, message, metadata, ts }>

function pushInboxMessage(seatId, entry) {
	const list = paneInbox.get(seatId) || []
	list.push(entry)
	if (list.length > 100) list.splice(0, list.length - 100)
	paneInbox.set(seatId, list)
}

const serverBootId = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 7)}`
const latticeDb = createLatticeDb()
const hostTokenManager = createHostTokenManager({ runtimeDir: defaultRuntimeDir() })
const strictLocalhostAuth =
	process.env.LATTICE_STRICT_LOCALHOST_AUTH === '1' ||
	process.env.LATTICE_STRICT_LOCALHOST_AUTH === 'true' ||
	['work', 'lockdown', 'ci-runner'].includes(String(process.env.LATTICE_PROFILE || '').trim().toLowerCase())
const maxRemoteControllers = (() => {
	const raw = Number(process.env.LATTICE_MAX_REMOTE_CONTROLLERS)
	if (Number.isInteger(raw) && raw >= 0 && raw <= 32) return raw
	return 1
})()
const controllerLock = createControllerLock({
	maxControllers: maxRemoteControllers,
	allowTakeover: process.env.LATTICE_ALLOW_CONTROLLER_TAKEOVER === '1',
	onEvent: (event, detail) => {
		emitGlobalSseEvent({ kind: 'security_notice', event, detail, ts: Date.now() })
	}
})
const devices = createDeviceRegistry({
	db: latticeDb,
	// Fail closed for every remote/proxied browser until paired (Ovis AccessGate model).
	// When LATTICE_STRICT_LOCALHOST_AUTH=1 (or work/lockdown profile), loopback TCP also
	// requires host.token Bearer auth, web.sock UDS, or mTLS.
	allowOpenGate: process.env.LATTICE_ALLOW_OPEN_GATE === '1',
	strictLocalhostAuth,
	hostTokenManager
})
let presenceRef = null
const globalSseListeners = new Set()

function emitGlobalSseEvent(ev) {
	if (!ev || globalSseListeners.size === 0) return
	const scopedDeviceId = ev.kind === 'preferences_updated' && ev.device_id ? String(ev.device_id) : null
	const preSerialized = `data: ${JSON.stringify(ev)}\n\n`
	let nonAdminSerialized = null
	let remoteAllowed = null
	for (const entry of Array.from(globalSseListeners)) {
		if (scopedDeviceId && entry.deviceId !== scopedDeviceId) continue
		if (ev.kind === 'secret_prompts_update' && !entry.isHostAdmin) continue
		if (entry.isRemote) {
			if (remoteAllowed === null) {
				remoteAllowed = isSseEventAllowedForRemote(ev, getCachedLocalMeshPolicySync())
			}
			if (!remoteAllowed) continue
		}
		let payloadStr = preSerialized
		if (!entry.isHostAdmin && !entry.isRemote && (ev.kind === 'machines_catalog' || ev.kind === 'machine_states')) {
			if (nonAdminSerialized === null) {
				const sanitized = { ...ev }
				if (sanitized.catalog && typeof sanitized.catalog === 'object' && sanitized.catalog.local) {
					sanitized.catalog = { ...sanitized.catalog, local: stripLocalMtlsFields(sanitized.catalog.local) }
				}
				if (sanitized.machines && typeof sanitized.machines === 'object' && sanitized.machines.local) {
					sanitized.machines = { ...sanitized.machines, local: stripLocalMtlsFields(sanitized.machines.local) }
				}
				nonAdminSerialized = `data: ${JSON.stringify(sanitized)}\n\n`
			}
			payloadStr = nonAdminSerialized
		}
		try {
			entry.writeRaw ? entry.writeRaw(payloadStr) : entry.write(ev)
		} catch {
			globalSseListeners.delete(entry)
		}
	}
}

function isAuthenticatedWebUserRequest(reqAuth, req = null) {
	if (req && isRemoteMeshRequest(req)) return false
	return Boolean(reqAuth?.authenticated)
}

function requireAuthenticatedWebUser(reqAuth, res, req = null) {
	if (isAuthenticatedWebUserRequest(reqAuth, req)) return true
	sendJson(res, 403, { error: 'Authenticated Web UI session required' })
	return false
}

function isLocalHostAdminRequest(reqAuth, req = null) {
	if (req && isRemoteMeshRequest(req)) return false
	return reqAuth?.via === 'local' || reqAuth?.via === 'device'
}

function requireHostAdmin(reqAuth, res, req = null) {
	if (isLocalHostAdminRequest(reqAuth, req)) return true
	sendJson(res, 403, { error: 'Host administrative actions require local host or paired device authentication' })
	return false
}

export const HOST_ADMIN_RPC_RE =
	/^(?:policy\.(?:set|reset|overview)|mesh\.peers|devices\.(?:pair|cancel|rename|revoke)|machines\.(?:add|rename|remove|tailcat\.start|tailcat\.stop)|system\.update\.(?:check|install)|secret\..+|bindings\.info|vault\..+|adapter\.(?:create|upsert|delete|cursor\.reset|overview)|harness\.(?:upsert|delete)|endpoint\.(?:upsert|delete)|schedule\.(?:upsert|toggle|delete|run_now)|registry\.(?:register|register_examples|delete|clear|set_default|rename)|webhook\.(?:create|upsert|delete|test|overview)|loop\.(?:create|upsert|delete|pause|resume|run_now|overview)|flow\.(?:apply|delete|overview)|queue\.(?:create|delete|purge|pause|resume|dlq\.replay|overview)|msg\.overview|trace\.(?:enable|disable|purge|prune)|memory\.(?:delete|prune|maintain|pin)|watch\.(?:global|kill\.schedule|remove_all|clear)|eval\.(?:judge\.set|job\.(?:create|update|delete)|template\.create|dataset\.delete|dataset\.item\.(?:delete|archive|update)|score\.delete|score_config\.archive|flag\.delete|queue\.create|run(?:\.(?:start|resume|cancel))?|target\.(?:create|upsert|delete|toggle))|orchestrator\.switch_harness|settings\.(?:get|update|set)|tls\..+|.+\.overview)$/

const REMOTE_POLICY_GATED_UPDATE_RPCS = new Set([
	'system.update.status',
	'system.update.check',
	'system.update.install'
])

export function isHostAdminRpc(method, params, opts = null) {
	if (typeof method !== 'string') return false
	const trimmed = method.trim().toLowerCase()
	if (opts?.isInboundRemoteSelfRpc && REMOTE_POLICY_GATED_UPDATE_RPCS.has(trimmed)) {
		// Inbound authenticated mesh peers are authorized by the `system_remote_upgrade` RBAC policy gate
		return false
	}
	if (HOST_ADMIN_RPC_RE.test(trimmed)) return true
	if (!isAllowedRemoteRpcMethod(trimmed)) return true
	if (trimmed === 'session.batch' || trimmed === 'batch') {
		const nested = Array.isArray(params?.ops)
			? params.ops
			: Array.isArray(params?.commands)
				? params.commands
				: []
		return nested.some((op) => isHostAdminRpc(op?.method, op?.params, opts))
	}
	return false
}

function sanitizeRpcResultForAuth(method, params, result, canManageHost) {
	if (canManageHost || !result || typeof result !== 'object') return result
	const m = typeof method === 'string' ? method.trim().toLowerCase() : ''
	if (m === 'devices.list') {
		return { ...result, pairing: { active: Boolean(result.pairing?.active) } }
	}
	if ((m === 'session.batch' || m === 'batch') && Array.isArray(result.results)) {
		const ops = Array.isArray(params?.ops)
			? params.ops
			: Array.isArray(params?.commands)
				? params.commands
				: []
		return {
			...result,
			results: result.results.map((sub, idx) => {
				const op = ops[idx]
				if (!sub || typeof sub !== 'object') return sub
				if (sub.result !== undefined) {
					return {
						...sub,
						result: sanitizeRpcResultForAuth(op?.method, op?.params, sub.result, canManageHost)
					}
				}
				return sanitizeRpcResultForAuth(op?.method, op?.params, sub, canManageHost)
			})
		}
	}
	return result
}

function serializeMachineMtlsFields(item) {
	const fallbackActive = isMtlsFallbackActive(item)
	const fb = fallbackActive ? mtlsFallbackState.get(item.id) : null
	const innerMtls = machineUsesMtls(item)
	const outerTransport = machineOuterTransport(item)
	const mtlsRequired = isMtlsRequiredForMachine(item)
	return {
		mtls: machineWantsMtls(item),
		mtls_required: mtlsRequired,
		mtls_locked_by_host: Boolean(mtlsPolicy.envLockedRequired),
		mtls_fallback_active: fallbackActive,
		mtls_fallback_reason: fb?.reason ?? null,
		mtls_port: item.mtls_port ?? null,
		mtls_server_name: item.mtls_server_name ?? null,
		mtls_fingerprint: item.mtls_fingerprint ?? null,
		mtls_has_custom_certs: Boolean(item.mtls_has_custom_certs),
		mtls_ca_fingerprint: item.mtls_ca_fingerprint ?? null,
		mtls_cert_fingerprint: item.mtls_cert_fingerprint ?? null,
		mtls_cert_subject: item.mtls_cert_subject ?? null,
		mtls_cert_not_after: item.mtls_cert_not_after ?? null,
		encryption: buildEncryptionStatus({
			outerTransport,
			innerMtls,
			mtlsRequired,
			daemonIpcMtls: false,
			peerFingerprint: item.mtls_fingerprint || null,
			fallbackActive,
			fallbackReason: fb?.reason ?? null
		})
	}
}

function stripLocalMtlsFields(localObj) {
	if (!localObj || typeof localObj !== 'object') return localObj
	const out = {}
	for (const [k, v] of Object.entries(localObj)) {
		if (k === 'mtls' || k.startsWith('mtls_') || k === 'encryption') continue
		out[k] = v
	}
	return out
}

function serializeLocalMtlsFields() {
	const meta = getLocalMtlsCertMeta()
	const fallbackPort = port + 1 <= 65535 ? port + 1 : DEFAULT_MTLS_PORT
	return {
		mtls: Boolean(mtlsPolicy.enabled),
		mtls_required: Boolean(mtlsPolicy.enabled && mtlsPolicy.required),
		mtls_locked_by_host: Boolean(mtlsPolicy.envLockedRequired),
		mtls_fallback_active: false,
		mtls_fallback_reason: null,
		mtls_port: mtlsListenerPort || mtlsPolicy.mtlsPort || fallbackPort,
		mtls_has_custom_certs: Boolean(meta.has_custom_certs),
		mtls_ca_fingerprint: meta.ca_fingerprint,
		mtls_cert_fingerprint: meta.cert_fingerprint,
		mtls_cert_subject: meta.cert_subject,
		mtls_cert_not_after: meta.cert_not_after
	}
}

function buildMachinesCatalogPayload() {
	const saved = readTunnels()
	const states = machineSupervisor ? machineSupervisor.snapshot() : {}
	const extra = saved.map((item) => {
		const mode = machineMode(item)
		const rt = states[item.id]
		const ident = meshLinks?.getIdentity(item.id) || item.mesh_identity || null
		const code = ident?.code || machineCodeFor(ident?.machine_id || item.id)
		return {
			id: item.id,
			code,
			label: item.label,
			name: ident?.name || machineSlug(item.label) || item.id,
			machine_id: ident?.machine_id || null,
			mode,
			ssh: item.ssh,
			tailcat: item.tailcat || (mode === 'tailcat' ? item.endpoint : undefined),
			endpoint: item.tailcat || item.endpoint,
			remote_port: item.remote_port || DEFAULT_LATTICE_PORT,
			enabled: true,
			status: rt?.status || 'reconnecting',
			tunnel_open: rt ? rt.tunnel_open : false,
			daemon_ok: rt ? rt.daemon_ok : false,
			ws_ok: rt ? rt.ws_ok !== false : true,
			latency_ms: rt?.latency_ms ?? null,
			direct: rt?.direct ?? null,
			peer_endpoint: rt?.peer_endpoint ?? null,
			derp_region: rt?.derp_region ?? null,
			last_error: rt?.last_error ?? null,
			retry_in_ms: rt?.retry_in_ms ?? null,
			last_seen_at: rt?.last_seen_at ?? null,
			never_auto_remove: Boolean(item.never_auto_remove),
			disconnected_since: item.disconnected_since ?? null,
			...serializeMachineMtlsFields(item)
		}
	})
	const localRt = states.local
	const self = localIdentity()
	return {
		local: {
			id: 'local',
			code: self.code,
			label: readLocalMachineLabel(),
			name: self.name,
			machine_id: self.machine_id,
			status: localRt?.status || 'connected',
			daemon_ok: localRt ? localRt.daemon_ok : true,
			latency_ms: localRt?.latency_ms ?? null,
			last_error: localRt?.last_error ?? null,
			last_seen_at: localRt?.last_seen_at ?? null,
			...serializeLocalMtlsFields()
		},
		machines: extra
	}
}

function broadcastMachinesCatalogNow() {
	if (!presenceRef) return
	presenceRef.broadcastMachinesCatalog(buildMachinesCatalogPayload())
}

function broadcastDevicesUpdateNow(action = 'updated') {
	if (!presenceRef) return
	presenceRef.broadcastDevicesUpdate({ action })
}

const usageService = createUsageService({
	cacheFile: path.join(path.dirname(tunnelFile), 'usage-cache.json'),
	onUpdate: (report) => presenceRef?.broadcastUsage(report)
})
const serverWebDir = path.dirname(fileURLToPath(import.meta.url))
const clientStaticDir = path.join(serverWebDir, 'build', 'client')
const staticAssetHandler =
	!headless && fs.existsSync(clientStaticDir)
		? createStaticAssetHandler({ rootDir: clientStaticDir, maxEntries: 64 })
		: null
const updatesService = createUpdatesService({
	stateFile: path.join(path.dirname(tunnelFile), 'update-state.json'),
	webDir: serverWebDir,
	repoDir: path.resolve(serverWebDir, '..'),
	resolveCliBinary: resolveLatticeCliBinary,
	dispatchRpc: (method, params) => {
		if (!controlBusRef) return Promise.reject(new Error('Daemon control bus unavailable'))
		return controlBusRef.dispatch(method, params)
	},
	listLinkedMachines: () => {
		const self = localIdentity()
		const out = []
		const seen = new Set([self.machine_id])
		for (const t of readTunnels()) {
			const ident = meshLinks?.getIdentity(t.id) || t.mesh_identity || null
			const mid = ident?.machine_id || null
			if (mid) seen.add(mid)
			out.push({
				id: t.id,
				name: t.label || ident?.label || ident?.name || t.id,
				online: tunnelIsOpen(t.id)
			})
		}
		for (const p of meshListMachines()) {
			if (p.kind !== 'relay') continue
			if (p.machine_id && seen.has(p.machine_id)) continue
			if (p.machine_id) seen.add(p.machine_id)
			const relayId = p.machine_id || p.name
			out.push({
				id: relayId,
				name: p.label || p.name || relayId,
				online: p.online !== false
			})
		}
		return out
	},
	dispatchMachineRpc: (machineId, method, params = {}) => {
		if (!controlBusRef) return Promise.reject(new Error('Daemon control bus unavailable'))
		return controlBusRef.dispatch(method, { ...(params || {}), _machine: machineId })
	}
})
const alertWebhook = createAlertWebhookDispatcher({
	webhookFile: path.join(path.dirname(tunnelFile), 'alert-webhook.json')
})
const agentStatus = new AgentStatusTracker({
	onChange: (statuses) => {
		presence.broadcastStatuses(statuses)
		alertWebhook.onStatusesChanged(statuses)
	}
})
let machineSupervisor = null
let controlBusRef = null
/** Hub-side relay links to connected remotes (see web/mesh.mjs) */
let meshLinks = null
const presence = createPresenceHub({
	devices,
	getBootId: () => serverBootId,
	getAgentStatuses: () => agentStatus.snapshot(),
	getMachineStates: () => (machineSupervisor ? machineSupervisor.snapshot() : {}),
	getMachinesCatalog: () => buildMachinesCatalogPayload(),
	getDags: () => (controlBusRef ? controlBusRef.getDagMap() : {}),
	getWatches: () =>
		controlBusRef
			? {
					global_enabled: controlBusRef.isWatchesEnabled(),
					watches: controlBusRef.getWatches(),
					kills: controlBusRef.getWatchKills()
				}
			: { global_enabled: true, watches: [], kills: [] },
	getSecretPrompts: () => (controlBusRef ? controlBusRef.getSecretPrompts() : []),
	getUsage: () => usageService.cachedReport(),
	getRemotePolicy: () => getCachedLocalMeshPolicySync(),
	onBroadcast: (msg) => {
		// Mirror all live presence/machine/device/usage/status/dag/watch broadcasts onto SSE `/api/events`
		// (skip `session_snapshot` since `controlBus.publishSessionChange` already emits it on SSE with `doc`)
		if (!msg || msg.type === 'session_snapshot') return
		emitGlobalSseEvent({ kind: msg.type, ...msg, boot_id: serverBootId, ts: Date.now() })
	}
})
presenceRef = presence
machineSupervisor = createMachineSupervisor({
	getMachines: () => readTunnels(),
	localBridgeUrl: 'local://lattice',
	probeHealth: probeBridgeHealth,
	onChange: (machines) => {
		// Only push lightweight machine_states on health transitions (catalog is pushed on
		// add/rename/remove) so the UI never rebuilds its computers array or flickers on probes!
		presence.broadcastMachineStates(machines)
		meshLinks?.sync()
		sweepOfflineMachinesNow(machines)
	},
	hasViewers: () => presence.snapshotViewers().length > 0,
	spawnFn: spawnWithSshPqc,
	pingTailcat: pingTailcatPeer,
	resolveRemotePort: resolveMachineRemotePort
})
const wakeDetector = createWakeDetector({
	onWake: () => {
		machineSupervisor.onHostWake()
		onHostTailcatWake()
		usageService.refreshInBackground(false)
	}
})
onHostTailcatChange(() => {
	void machineSupervisor.probeMachine('local')
	broadcastMachinesCatalogNow()
})

function sweepOfflineMachinesNow(states = null, { force = false } = {}) {
	try {
		const list = readTunnels()
		if (!list || list.length === 0) return { removed: [] }
		const snap = states || (machineSupervisor ? machineSupervisor.snapshot() : {})
		const netCfg = readNetworkSettings()
		const graceActive = !force && Date.now() - SERVER_STARTED_AT < UPGRADE_RECONNECT_GRACE_MS
		const { kept, removed, mutated } = evaluateOfflineMachineCleanup(
			list,
			snap,
			{ ...netCfg, graceActive },
			Date.now()
		)
		if (removed.length > 0) {
			for (const item of removed) {
				stopTunnel(item.id)
				console.log(
					`[machines] auto-removed offline machine "${item.label || item.id}" (offline >= ${netCfg.auto_remove_offline_hours}h)`
				)
			}
		}
		if (mutated) {
			writeTunnels(kept)
			broadcastMachinesCatalogNow()
		}
		return { removed: removed.map((r) => ({ id: r.id, label: r.label })) }
	} catch {
		return { removed: [] }
	}
}

const offlineMachineSweepTimer = setInterval(() => {
	sweepOfflineMachinesNow()
}, 5 * 60_000)
offlineMachineSweepTimer.unref?.()

// Proactive mTLS auto-recovery: every 30s re-probe any optional-mTLS machine currently
// running in primary-transport fallback mode and upgrade back to mTLS the moment it recovers.
const mtlsRecoveryTimer = setInterval(() => {
	if (mtlsFallbackState.size === 0) return
	const now = Date.now()
	const list = readTunnels()
	for (const m of list) {
		const entry = mtlsFallbackState.get(m.id)
		if (!entry?.active) continue
		if (now - entry.lastProbeAt < MTLS_RECOVERY_INTERVAL_MS - 1_000) continue
		void attemptMtlsRecovery(m)
	}
}, MTLS_RECOVERY_INTERVAL_MS)
mtlsRecoveryTimer.unref?.()

export function classifyTailcatDerpNode(parsed, derpCfg = null) {
	const regions = Array.isArray(parsed?.regions) ? parsed.regions : []
	const firstRegion = regions[0] || null
	const firstNode = Array.isArray(firstRegion?.nodes) ? firstRegion.nodes[0] : null
	const host = String(firstNode?.host_name || '').trim()
	const port = Number(firstNode?.derp_port) > 0 ? Number(firstNode.derp_port) : 443
	const regionId = Number(firstRegion?.region_id || parsed?.region_id || 0) || null
	const lower = host.toLowerCase().replace(/\.$/, '')
	const isPublicTailscale =
		!lower ||
		lower.endsWith('.ipn.dev') ||
		lower.endsWith('.tailscale.com') ||
		lower.endsWith('.tailscale.io') ||
		lower === 'tailcat.dev' ||
		lower.endsWith('.tailcat.dev')
	const isSelfHosted = Boolean(lower && !isPublicTailscale)
	const servers = Array.isArray(derpCfg?.servers) ? derpCfg.servers : []
	const matched = isSelfHosted
		? servers.find((s) => {
				const sh = String(s?.hostname || '').trim().toLowerCase().replace(/\.$/, '')
				const ipv4 = String(s?.ipv4 || '').trim().toLowerCase()
				const ipv6 = String(s?.ipv6 || '').trim().toLowerCase()
				return (sh && sh === lower) || (ipv4 && ipv4 === lower) || (ipv6 && ipv6 === lower)
			}) || null
		: null
	const derpUrl = isSelfHosted ? `https://${host}${port !== 443 ? `:${port}` : ''}` : null
	return {
		is_self_hosted: isSelfHosted,
		derp_host: host || null,
		derp_port: host ? port : null,
		derp_url: derpUrl,
		region_id: regionId,
		matched_server_id: matched?.id || null,
		matched_server_name: matched?.name || null,
		has_preshared_key: Boolean(parsed?.has_preshared_key)
	}
}

export function sanitizeDerpServerForClient(s) {
	if (!s || typeof s !== 'object') return s
	const { auth_key, client_cert_path, client_key_path, ...rest } = s
	return {
		...rest,
		has_auth_key: Boolean(auth_key && String(auth_key).trim()),
		has_client_mtls: Boolean(client_cert_path && client_key_path)
	}
}

export function sanitizeDerpConfigForClient(cfg) {
	return {
		version: cfg?.version ?? 1,
		mode: cfg?.mode ?? 'public',
		active_server: cfg?.active_server ?? null,
		servers: Array.isArray(cfg?.servers) ? cfg.servers.map(sanitizeDerpServerForClient) : []
	}
}

const DERP_FORBIDDEN_AUTH_HEADERS = new Set([
	'host',
	'upgrade',
	'connection',
	'content-length',
	'transfer-encoding',
	'sec-websocket-key',
	'sec-websocket-version'
])

export function validateDerpAuthAndPath(body = {}) {
	let authKey = null
	if (body.auth_key !== undefined && body.auth_key !== null && String(body.auth_key).trim() !== '') {
		const raw = String(body.auth_key).trim()
		if (raw.length > 512) throw new Error('DERP access key exceeds 512 characters')
		if (/[\r\n\x00]/.test(raw)) throw new Error('DERP access key cannot contain control or newline characters')
		authKey = raw
	}
	let authHeader = null
	if (body.auth_header !== undefined && body.auth_header !== null && String(body.auth_header).trim() !== '') {
		const raw = String(body.auth_header).trim()
		if (raw.length > 64 || !/^[A-Za-z0-9-]+$/.test(raw)) {
			throw new Error('DERP auth header must be a valid HTTP header name (letters, digits, hyphens)')
		}
		if (DERP_FORBIDDEN_AUTH_HEADERS.has(raw.toLowerCase())) {
			throw new Error(`DERP auth header '${raw}' is reserved`)
		}
		authHeader = raw
	}
	let derpPath = null
	if (body.derp_path !== undefined && body.derp_path !== null && String(body.derp_path).trim() !== '') {
		const raw = String(body.derp_path).trim()
		if (raw.length > 256 || !raw.startsWith('/') || /[\s\r\n\x00?#]/.test(raw) || raw.includes('..')) {
			throw new Error('DERP path must start with "/" and contain no spaces, query strings, or ".."')
		}
		derpPath = raw
	}
	const clientCertPem = typeof body.client_cert_pem === 'string' ? body.client_cert_pem.trim() : ''
	const clientKeyPem = typeof body.client_key_pem === 'string' ? body.client_key_pem.trim() : ''
	if ((clientCertPem && !clientKeyPem) || (!clientCertPem && clientKeyPem)) {
		throw new Error('DERP client mTLS requires both a client certificate PEM and private key PEM')
	}
	if (clientCertPem) {
		if (clientCertPem.length > 65536 || !clientCertPem.includes('-----BEGIN CERTIFICATE-----')) {
			throw new Error('DERP client certificate must be a valid X.509 PEM certificate (<= 64 KiB)')
		}
		if (
			clientKeyPem.length > 65536 ||
			!clientKeyPem.includes('-----BEGIN ') ||
			!clientKeyPem.includes('PRIVATE KEY-----')
		) {
			throw new Error('DERP client private key must be a valid PEM private key (<= 64 KiB)')
		}
	}
	return {
		authKey,
		authHeader,
		derpPath,
		clientCertPem: clientCertPem || null,
		clientKeyPem: clientKeyPem || null
	}
}

export function formatDerpAuthHeaderValue(authKey, authHeader = null) {
	const key = String(authKey || '').trim()
	if (!key) return null
	const hdr = String(authHeader || 'Authorization').trim() || 'Authorization'
	// If custom header (e.g. X-DERP-Key) or key already has a scheme ("Bearer ...", "Basic ..."), send as-is.
	if (hdr.toLowerCase() !== 'authorization' || /\s/.test(key)) {
		return { name: hdr, value: key }
	}
	return { name: hdr, value: `Bearer ${key}` }
}

const DERP_SERVER_KEY_MAGIC = Buffer.from([0x44, 0x45, 0x52, 0x50, 0xf0, 0x9f, 0x94, 0x91]) // "DERP🔑"

export async function probeDerpServer(opts = {}) {
	const hostname = String(opts.hostname || '').trim()
	const port = Math.max(1, Math.min(65535, Number(opts.derp_port) || 443))
	const derpPath = String(opts.derp_path || '/derp').trim() || '/derp'
	const authKey = opts.auth_key ? String(opts.auth_key).trim() : null
	const authHeader = opts.auth_header ? String(opts.auth_header).trim() : null
	const normPin = opts.cert_sha256 ? normalizeSha256Fingerprint(String(opts.cert_sha256)) : null
	const timeoutMs = Math.max(1000, Math.min(15000, Number(opts.timeout_ms) || 6000))
	if (!hostname) {
		return { ok: false, error: 'DERP hostname is required' }
	}
	let ca = undefined
	if (opts.ca_pem) {
		ca = String(opts.ca_pem)
	} else if (opts.ca_pem_path) {
		try {
			const st = fs.lstatSync(opts.ca_pem_path)
			if (!st.isSymbolicLink()) ca = fs.readFileSync(opts.ca_pem_path, 'utf8')
		} catch (e) {
			return { ok: false, error: `Could not read DERP CA PEM: ${e?.message || e}` }
		}
	}
	let cert = undefined
	let key = undefined
	if (opts.client_cert_pem && opts.client_key_pem) {
		cert = String(opts.client_cert_pem)
		key = String(opts.client_key_pem)
	} else if (opts.client_cert_path && opts.client_key_path) {
		try {
			if (
				!fs.lstatSync(opts.client_cert_path).isSymbolicLink() &&
				!fs.lstatSync(opts.client_key_path).isSymbolicLink()
			) {
				cert = fs.readFileSync(opts.client_cert_path, 'utf8')
				key = fs.readFileSync(opts.client_key_path, 'utf8')
			}
		} catch (e) {
			return { ok: false, error: `Could not read DERP client mTLS credentials: ${e?.message || e}` }
		}
	}

	const tryUpgrade = (mode) =>
		new Promise((resolve) => {
			const started = Date.now()
			let settled = false
			let buf = Buffer.alloc(0)
			const finish = (res) => {
				if (settled) return
				settled = true
				try {
					sock.destroy()
				} catch {
					/* ignore */
				}
				resolve(res)
			}
			const isIp = net.isIP(hostname) !== 0
			const sock = tls.connect(
				{
					host: hostname,
					port,
					...(isIp ? {} : { servername: hostname }),
					rejectUnauthorized: true,
					...(ca ? { ca } : {}),
					...(cert && key ? { cert, key } : {})
				},
				() => {
					if (normPin) {
						const peer = sock.getPeerCertificate(true)
						const got = peer?.fingerprint256 ? normalizeSha256Fingerprint(peer.fingerprint256) : null
						if (!got || got !== normPin) {
							finish({
								ok: false,
								error: `TLS certificate SHA-256 pin mismatch (got ${got || 'none'})`
							})
							return
						}
					}
					const hostHeader = port === 443 ? hostname : `${hostname}:${port}`
					const auth = formatDerpAuthHeaderValue(authKey, authHeader)
					const lines = [`GET ${derpPath} HTTP/1.1`, `Host: ${hostHeader}`]
					if (mode === 'websocket') {
						lines.push(
							'Connection: Upgrade',
							'Upgrade: websocket',
							'Sec-WebSocket-Version: 13',
							'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==',
							'Sec-WebSocket-Protocol: derp'
						)
					} else {
						lines.push('Connection: Upgrade', 'Upgrade: DERP')
					}
					if (auth) {
						lines.push(`${auth.name}: ${auth.value}`)
					}
					lines.push('', '')
					sock.write(lines.join('\r\n'))
				}
			)
			sock.setTimeout(timeoutMs)
			sock.on('timeout', () => finish({ ok: false, error: `Timed out after ${timeoutMs}ms connecting to ${hostname}:${port}` }))
			sock.on('error', (err) => finish({ ok: false, error: err?.message || 'TLS connection failed' }))
			sock.on('data', (chunk) => {
				buf = Buffer.concat([buf, chunk])
				const hdrEnd = buf.indexOf('\r\n\r\n')
				if (hdrEnd < 0) {
					if (buf.length > 16384) finish({ ok: false, error: 'Malformed HTTP response from DERP server' })
					return
				}
				const headerText = buf.subarray(0, hdrEnd).toString('utf8')
				const statusLine = headerText.split('\r\n')[0] || ''
				const m = statusLine.match(/^HTTP\/\d\.\d\s+(\d{3})\s*(.*)$/i)
				const statusCode = m ? Number(m[1]) : 0
				if (statusCode === 401 || statusCode === 403) {
					finish({
						ok: false,
						status_code: statusCode,
						authenticated: false,
						error: authKey
							? `HTTP ${statusCode} — DERP server rejected the access key`
							: `HTTP ${statusCode} — DERP server requires an access key`
					})
					return
				}
				if (statusCode !== 101) {
					finish({
						ok: false,
						status_code: statusCode,
						retry_websocket: mode === 'derp' && (statusCode === 400 || statusCode === 426 || statusCode === 501),
						error: `Unexpected HTTP ${statusCode || 'response'} from ${hostname}:${port}${derpPath}`
					})
					return
				}
				const rest = buf.subarray(hdrEnd + 4)
				if (mode === 'websocket') {
					// WebSocket upgrade succeeded on DERP endpoint; if binary frame with DERP magic arrived or 101 accepted, pass.
					finish({
						ok: true,
						latency_ms: Math.max(1, Date.now() - started),
						transport: 'websocket',
						status_code: 101,
						authenticated: Boolean(authKey || (cert && key))
					})
					return
				}
				// Wait briefly for the 45-byte DERP ServerKey frame containing "DERP🔑" magic
				if (rest.includes(DERP_SERVER_KEY_MAGIC)) {
					finish({
						ok: true,
						latency_ms: Math.max(1, Date.now() - started),
						transport: 'derp',
						status_code: 101,
						authenticated: Boolean(authKey || (cert && key))
					})
				} else if (rest.length >= 64) {
					finish({
						ok: false,
						status_code: 101,
						error: 'Server upgraded HTTP 101 but did not send a valid DERP v2 ServerKey frame'
					})
				}
			})
			sock.on('end', () => {
				if (!settled) {
					finish({ ok: false, error: 'Connection closed before DERP ServerKey handshake completed' })
				}
			})
		})

	const first = await tryUpgrade('derp')
	if (first.ok || !first.retry_websocket) {
		delete first.retry_websocket
		return first
	}
	const ws = await tryUpgrade('websocket')
	delete ws.retry_websocket
	return ws
}

export function readDerpConfigSync() {
	const derpCfgPath =
		String(process.env.LATTICE_TAILCAT_DERP_CONFIG || '').trim() ||
		path.join(
			process.env.XDG_CONFIG_HOME || path.join(os.homedir(), '.config'),
			'lattice',
			'tailcat',
			'derp-config.json'
		)
	try {
		const st = fs.lstatSync(derpCfgPath)
		if (st.isSymbolicLink()) return { version: 1, mode: 'public', active_server: null, servers: [] }
		const parsed = JSON.parse(fs.readFileSync(derpCfgPath, 'utf8'))
		return {
			version: 1,
			mode: ['public', 'private', 'hybrid', 'off'].includes(parsed?.mode) ? parsed.mode : 'public',
			active_server: parsed?.active_server || null,
			servers: Array.isArray(parsed?.servers) ? parsed.servers : []
		}
	} catch {
		return { version: 1, mode: 'public', active_server: null, servers: [] }
	}
}

export function validateMachineDerpPatch(payload, existing = null) {
	const out = {}
	let nextMode = existing?.derp_mode ?? null
	let nextServer = existing?.derp_server ?? null

	if (payload.derp_mode !== undefined) {
		if (payload.derp_mode === null || payload.derp_mode === '') {
			out.derp_mode = null
			nextMode = null
		} else {
			const m = String(payload.derp_mode).trim().toLowerCase()
			if (!['public', 'private', 'hybrid', 'off'].includes(m)) {
				const err = new Error('derp_mode must be public, private, hybrid, or off')
				err.status = 400
				throw err
			}
			out.derp_mode = m
			nextMode = m
		}
	}
	if (payload.derp_server !== undefined) {
		if (payload.derp_server === null || payload.derp_server === '') {
			out.derp_server = null
			nextServer = null
		} else {
			const s = String(payload.derp_server).trim()
			if (!s || s.length > 64 || /[\x00-\x1f/\\]/.test(s)) {
				const err = new Error('derp_server must be a valid saved DERP server ID or name')
				err.status = 400
				throw err
			}
			out.derp_server = s
			nextServer = s
		}
	}
	// If switching back to public/off without explicitly passing derp_server, clear stale server pin
	if ((nextMode === 'public' || nextMode === 'off') && payload.derp_server === undefined && existing?.derp_server) {
		out.derp_server = null
		nextServer = null
	}
	// Validate referenced server exists in derp-config.json when private or explicitly named
	if (nextServer || nextMode === 'private') {
		const cfg = readDerpConfigSync()
		if (nextServer) {
			const matched = cfg.servers.find((srv) => srv.id === nextServer || srv.name === nextServer)
			if (!matched) {
				const err = new Error(`Unknown private DERP server '${nextServer}'. Add it first in Custom DERP settings.`)
				err.status = 400
				throw err
			}
			out.derp_server = matched.id
		} else if (nextMode === 'private') {
			const fallback = cfg.active_server
				? cfg.servers.find((srv) => srv.id === cfg.active_server)
				: cfg.servers[0]
			if (!fallback) {
				const err = new Error('Add a self-hosted DERP server before connecting in Private DERP mode.')
				err.status = 400
				throw err
			}
			out.derp_server = fallback.id
		}
	}
	return out
}

async function addRemoteMachine(payload) {
	const list = readTunnels()
	const upstreamMachines = await fetchUpstreamMachines()
	const allExisting = [...upstreamMachines, ...list]
	const label = String(payload.label || 'remote').trim().slice(0, 80)
	if (!label) {
		const err = new Error('label is required')
		err.status = 400
		throw err
	}

	const rawMode = String(payload.mode || '').trim().toLowerCase()
	if (rawMode === 'opentunnel') {
		const err = new Error('OpenTunnel has been removed; connect via ssh or tailcat instead')
		err.status = 400
		throw err
	}

	const mode = rawMode === 'tailcat' || (!rawMode && (payload.tailcat || payload.endpoint)) ? 'tailcat' : 'ssh'
	const mtlsFields = validateMachineMtlsPatch(payload)
	const uploadedCerts = validateMtlsCertsInput(payload.mtls_certs)
	if (uploadedCerts) {
		validatePeerCertBundle(uploadedCerts)
	}
	let remotePort = defaultRemotePort()
	if (payload.remote_port !== undefined && payload.remote_port !== null && payload.remote_port !== '') {
		const n = Number(payload.remote_port)
		if (!Number.isInteger(n) || n < 1 || n > 65535) {
			const err = new Error('remote_port must be an integer between 1 and 65535')
			err.status = 400
			throw err
		}
		remotePort = n
	}

	const cleanMtlsEntries = {}
	for (const [k, v] of Object.entries(mtlsFields)) {
		if (v !== undefined) cleanMtlsEntries[k] = v
	}

	const derpFields = validateMachineDerpPatch(payload, null)

	if (mode === 'tailcat') {
		const tailcatAddr = cleanTailcatTarget(payload.tailcat || payload.endpoint || payload.target || '')
		if (!tailcatAddr) {
			const err = new Error('Tailcat requires a valid tc... address or DNS name')
			err.status = 400
			throw err
		}
		// Synchronously validate real CBOR `tc...` addresses locally (zero network) before saving:
		// rejects corrupt CBOR, missing/zero PSK, and `InsecureForTests` MITM addresses immediately!
		if (/^tc[A-Za-z0-9_-]{40,}$/.test(tailcatAddr)) {
			const bin = resolveLatticeCliBinary()
			const parseEnv = withMacOsPathEnv({ ...process.env })
			if (derpFields.derp_mode) parseEnv.LATTICE_TAILCAT_DERP_MODE = derpFields.derp_mode
			if (derpFields.derp_server) parseEnv.LATTICE_TAILCAT_DERP_SERVER = derpFields.derp_server
			const parsed = await new Promise((resolve) => {
				execFile(
					bin,
					['tailcat', 'parse', tailcatAddr],
					{ timeout: 4000, maxBuffer: 256 * 1024, env: parseEnv },
					(err, stdout, stderr) => {
						if (err) {
							resolve({ ok: false, error: String(stderr || stdout || err.message || 'invalid tc... address').trim() })
							return
						}
						try {
							resolve({ ok: true, data: JSON.parse(String(stdout || '{}')) })
						} catch {
							resolve({ ok: false, error: 'invalid JSON from lattice tailcat parse' })
						}
					}
				)
			})
			if (!parsed.ok) {
				const err = new Error(`Invalid Tailcat address: ${parsed.error}`)
				err.status = 400
				throw err
			}
			if (parsed.data?.has_preshared_key !== true) {
				const err = new Error('Tailcat address rejected: missing mandatory 256-bit post-quantum PSK')
				err.status = 400
				throw err
			}
			const hasInsecureNode = Array.isArray(parsed.data?.regions) &&
				parsed.data.regions.some((r) => Array.isArray(r?.nodes) && r.nodes.some((n) => n?.insecure_for_tests))
			if (hasInsecureNode) {
				const err = new Error('Tailcat address rejected: embedded DERP node disables TLS verification')
				err.status = 400
				throw err
			}
		}
		const candidate = {
			id: nextTunnelId(list, 'tc'),
			label,
			mode: 'tailcat',
			tailcat: tailcatAddr,
			endpoint: tailcatAddr,
			remote_port: remotePort,
			local_port: allocPort(list),
			...(derpFields.derp_mode ? { derp_mode: derpFields.derp_mode } : {}),
			...(derpFields.derp_server ? { derp_server: derpFields.derp_server } : {}),
			...cleanMtlsEntries
		}
		const preConflict = findHostConflict(allExisting, candidate)
		if (preConflict) {
			const err = new Error(conflictErrorMessage(preConflict, 'tailcat'))
			err.status = 409
			throw err
		}
		if (uploadedCerts) {
			const meta = storePeerCertBundle(mtlsPolicy.tlsDir, candidate.id, uploadedCerts)
			candidate.mtls_has_custom_certs = true
			candidate.mtls_ca_fingerprint = meta.ca_fingerprint
			candidate.mtls_cert_fingerprint = meta.cert_fingerprint
			candidate.mtls_cert_subject = meta.cert_subject
			candidate.mtls_cert_not_after = meta.cert_not_after
		}
		const next = [...list, candidate]
		writeTunnels(next)
		broadcastMachinesCatalogNow()
		await startTunnel(candidate, allExisting)
		const effectivePort = machineSupervisor.getEffectiveLocalPort(candidate.id, candidate.local_port)
		if (await waitForPort(effectivePort, 3500)) {
			const fingerprint = await probeDaemonFingerprint(
				machineBaseUrl(candidate, effectivePort),
				1500,
				candidate
			)
			if (fingerprint) {
				candidate.daemon_fingerprint = fingerprint
				const fpConflict = findHostConflict(allExisting, candidate)
				if (fpConflict) {
					stopTunnel(candidate.id)
					if (uploadedCerts) {
						try {
							removePeerCertBundle(mtlsPolicy.tlsDir, candidate.id)
						} catch {
							/* ignore */
						}
					}
					writeTunnels(list)
					broadcastMachinesCatalogNow()
					const err = new Error(conflictErrorMessage(fpConflict, 'tailcat'))
					err.status = 409
					throw err
				}
				writeTunnels([...list, candidate])
			}
		}
		const live = await machineSupervisor.probeMachine(candidate.id)
		return { ...candidate, ...(live || {}) }
	}

	const sshTarget = String(payload.ssh || payload.target || '').trim()
	if (!validSsh(sshTarget)) {
		const err = new Error('ssh target must be a valid host (e.g. user@host)')
		err.status = 400
		throw err
	}
	const candidate = {
		id: nextTunnelId(list, 's'),
		label,
		mode: 'ssh',
		ssh: sshTarget,
		remote_port: remotePort,
		local_port: allocPort(list),
		...cleanMtlsEntries
	}
	const preConflict = findHostConflict(allExisting, candidate)
	if (preConflict) {
		const err = new Error(conflictErrorMessage(preConflict, 'ssh'))
		err.status = 409
		throw err
	}
	if (uploadedCerts) {
		const meta = storePeerCertBundle(mtlsPolicy.tlsDir, candidate.id, uploadedCerts)
		candidate.mtls_has_custom_certs = true
		candidate.mtls_ca_fingerprint = meta.ca_fingerprint
		candidate.mtls_cert_fingerprint = meta.cert_fingerprint
		candidate.mtls_cert_subject = meta.cert_subject
		candidate.mtls_cert_not_after = meta.cert_not_after
	}
	const next = [...list, candidate]
	writeTunnels(next)
	broadcastMachinesCatalogNow()
	await startTunnel(candidate, allExisting)
	const effectivePort = machineSupervisor.getEffectiveLocalPort(candidate.id, candidate.local_port)
	if (await waitForPort(effectivePort, 2000)) {
		const fingerprint = await probeDaemonFingerprint(
			machineBaseUrl(candidate, effectivePort),
			1000,
			candidate
		)
		if (fingerprint) {
			candidate.daemon_fingerprint = fingerprint
			const fpConflict = findHostConflict(allExisting, candidate)
			if (fpConflict) {
				stopTunnel(candidate.id)
				if (uploadedCerts) {
					try {
						removePeerCertBundle(mtlsPolicy.tlsDir, candidate.id)
					} catch {
						/* ignore */
					}
				}
				writeTunnels(list)
				broadcastMachinesCatalogNow()
				const err = new Error(conflictErrorMessage(fpConflict, 'ssh'))
				err.status = 409
				throw err
			}
			writeTunnels([...list, candidate])
		}
	}
	const live = await machineSupervisor.probeMachine(candidate.id)
	return { ...candidate, ...(live || {}) }
}

// ── Machine mesh: `m:w:t:p` routing across hosts ─────────────────────────────
// Downstream: an upstream hub long-polls `/api/mesh/poll` and executes what this host queues.
// Upstream: this host polls every connected remote so those remotes can route through it.
const MESH_ENABLED = process.env.LATTICE_MESH !== '0'
const relayEndpoint = createRelayEndpoint({ maxUpstreams: Math.max(1, maxRemoteControllers) })

function tunnelIsOpen(id) {
	const st = machineSupervisor ? machineSupervisor.snapshot()[id] : null
	return Boolean(st && (st.tunnel_open || st.status === 'connected' || st.status === 'degraded'))
}

function meshTunnelDirectory() {
	return readTunnels().map((t) => ({
		id: t.id,
		label: t.label,
		identity: meshLinks?.getIdentity(t.id) || t.mesh_identity || null
	}))
}

function meshDirectory() {
	return { self: localIdentity(), tunnels: meshTunnelDirectory(), peers: relayEndpoint.listPeers() }
}

async function forwardViaTunnelOnce(tunnelId, method, params, timeoutMs) {
	if (!tunnelIsOpen(tunnelId)) throw new Error(`machine ${tunnelId} is not connected`)
	const target = tunnelTarget(tunnelId, '/api/rpc', '')
	if (!target) throw new Error(`machine ${tunnelId} has no active tunnel endpoint`)
	const tunnelMachine = readTunnels().find((item) => item.id === tunnelId) || null
	const res = await pooledHttpJson(target, {
		method: 'POST',
		headers: { 'x-lattice-mesh-peer': localIdentity().machine_id },
		body: { method, params },
		timeoutMs: Math.max(1_000, timeoutMs || meshTimeoutFor(method, params)),
		machine: tunnelMachine
	})
	const body = res.body || {}
	if (!res.ok || body.error) {
		const err = new Error(body?.error?.message || body?.error || `remote HTTP ${res.status}`)
		if (res.status >= 400) err.status = res.status
		const code = body?.code || body?.error?.code
		if (code !== undefined) err.code = code
		const policyKey = body?.policy_key || body?.error?.data?.policy_key || body?.error?.policy_key
		if (policyKey) err.policy_key = policyKey
		throw err
	}
	return body.result ?? body
}

async function forwardViaTunnel(tunnelId, method, params, timeoutMs) {
	try {
		return await forwardViaTunnelOnce(tunnelId, method, params, timeoutMs)
	} catch (err) {
		const isClose =
			method === 'session.workspace.close' ||
			method === 'session.tab.close' ||
			method === 'session.pane.close'
		if (!isClose || !/cannot close the last/i.test(err?.message || '')) {
			throw err
		}
		// Compatibility fallback for older remote hosts: open a fresh workspace + shell first, then close.
		const opened = await forwardViaTunnelOnce(
			tunnelId,
			'session.workspace.open',
			{ name: 'shell' },
			timeoutMs
		)
		const retried = await forwardViaTunnelOnce(tunnelId, method, params, timeoutMs)
		return {
			...(retried && typeof retried === 'object' ? retried : { ok: true }),
			respawned: true,
			respawned_workspace_id: opened?.workspace_id || null
		}
	}
}

/** Deliver `method` to a resolved machine (self / tunnel / relay-through-hub). */
async function meshForward(
	match,
	method,
	params,
	{ timeoutMs, meshRemote = false, beforeOp = null, allowPolicyMutation = false } = {}
) {
	const deadline = timeoutMs || meshTimeoutFor(method, params)
	if (match.kind === 'self') {
		return controlBus.dispatch(method, params, { meshRemote, beforeOp, allowPolicyMutation })
	}
	if (!allowPolicyMutation) {
		assertAllowedRemoteRpcPayload({ method, params }, { isBatchEndpoint: false })
	}
	if (match.kind === 'tunnel') return forwardViaTunnel(match.id, method, params, deadline)
	if (match.kind === 'relay') {
		return relayEndpoint.request(match.via, { to: match.machine_id, method, params }, { timeoutMs: deadline })
	}
	throw new Error(`cannot route to machine kind ${match.kind}`)
}

/** Remote machines this host can reach right now (deduped; direct tunnels win over relays). */
function meshListMachines() {
	const dir = meshDirectory()
	const out = []
	const seen = new Set([dir.self.machine_id])
	for (const t of dir.tunnels) {
		if (!tunnelIsOpen(t.id)) continue
		const mid = t.identity?.machine_id || null
		if (mid && seen.has(mid)) continue
		if (mid) seen.add(mid)
		out.push({
			kind: 'tunnel',
			id: t.id,
			code: t.identity?.code || machineCodeFor(mid || t.id),
			name: t.identity?.name || machineSlug(t.label) || t.id,
			machine_id: mid,
			label: t.label
		})
	}
	const relays = dir.peers.slice().sort((a, b) => (a.hops || 1) - (b.hops || 1))
	for (const p of relays) {
		if (seen.has(p.machine_id)) continue
		seen.add(p.machine_id)
		out.push({
			kind: 'relay',
			via: p.via,
			code: p.code || machineCodeFor(p.machine_id || p.name),
			name: p.name,
			machine_id: p.machine_id,
			label: p.label || ''
		})
	}
	return out
}

function meshDescribe() {
	const self = localIdentity()
	const hubs = new Map(relayEndpoint.listHubs().map((h) => [h.machine_id, h]))
	const reachable = meshListMachines()
	const rows = [{ name: self.name, code: self.code, kind: 'self', machine_id: self.machine_id, label: self.label, connected: true }]
	for (const t of meshTunnelDirectory()) {
		rows.push({
			name: t.identity?.name || machineSlug(t.label) || t.id,
			code: t.identity?.code || machineCodeFor(t.identity?.machine_id || t.id),
			kind: 'tunnel',
			id: t.id,
			label: t.label,
			machine_id: t.identity?.machine_id || null,
			connected: tunnelIsOpen(t.id)
		})
	}
	for (const m of reachable) {
		if (m.kind !== 'relay') continue
		rows.push({ ...m, via_name: hubs.get(m.via)?.name || m.via, connected: true })
	}
	return rows
}

/** What this hub tells remote `remoteId` it can route to on its behalf. */
function meshAdvertisePeers(remoteId, remoteIdentity) {
	const self = localIdentity()
	const byId = new Map()
	const put = (p) => {
		if (!p.machine_id || p.machine_id === remoteIdentity?.machine_id) return
		const prev = byId.get(p.machine_id)
		if (!prev || (p.hops || 1) < (prev.hops || 1)) byId.set(p.machine_id, p)
	}
	put({ machine_id: self.machine_id, name: self.name, label: self.label, aliases: [], hops: 1 })
	for (const t of meshTunnelDirectory()) {
		if (t.id === remoteId || !t.identity?.machine_id || !tunnelIsOpen(t.id)) continue
		put({ machine_id: t.identity.machine_id, name: t.identity.name, label: t.label, aliases: [machineSlug(t.label)], hops: 2 })
	}
	for (const p of relayEndpoint.listPeers()) {
		put({ machine_id: p.machine_id, name: p.name, label: p.label, aliases: p.aliases || [], hops: (p.hops || 1) + 1 })
	}
	return Array.from(byId.values())
}

/** A remote asked this hub to route a request (`to` = destination machine_id or name). */
async function meshExecuteRelayed(req) {
	const method = String(req?.method || '')
	const params = req?.params && typeof req.params === 'object' ? req.params : {}
	const mLower = method.trim().toLowerCase()
	const isSinglePolicyMutation = mLower === 'policy.set' || mLower === 'policy.reset'
	if (isSinglePolicyMutation) {
		if (mLower === 'policy.set' && isAttemptingRemoteEnableOfPolicyUpdate(params)) {
			const payload = policyRemoteUpdateBlockedPayload('cli_only_enable')
			const err = new Error(payload.error)
			err.status = 403
			err.code = payload.code
			err.policy_key = payload.policy_key
			throw err
		}
	} else {
		if (isForbiddenPolicyMutationRpc(method, params)) {
			const err = new Error(POLICY_MUTATION_FORBIDDEN_ERROR)
			err.status = 403
			err.code = 'POLICY_LOCAL_CLI_ONLY'
			err.policy_key = 'policy_remote_update'
			throw err
		}
		assertAllowedRemoteRpcPayload({ method, params }, { isBatchEndpoint: false })
	}
	const hops = params._hops === undefined ? 0 : Number(params._hops)
	if (!Number.isInteger(hops) || hops < 0 || hops > MAX_MESH_HOPS) {
		throw new Error('mesh hop limit exceeded')
	}
	const match = matchMachine(req.to, meshDirectory())
	if (!match) throw new Error(`${localIdentity().name} cannot route to machine ${req.to}`)
	if (match.kind === 'self') {
		const calls = collectRpcCallsFromPayload({ method, params }, { isBatchEndpoint: false })
		const needsFresh = calls.some((call) =>
			requiredMeshPolicyKeysForRpc(call.method, call.params).some(
				(k) => ALWAYS_ENFORCED_HTTP_POLICIES.has(k) || k === 'policy_remote_update'
			)
		)
		const policy = await getCachedLocalMeshPolicy({ fresh: needsFresh })
		for (const call of calls) {
			for (const reqKey of requiredMeshPolicyKeysForRpc(call.method, call.params)) {
				if (reqKey === 'unknown_rpc' || policy[reqKey] === false) {
					const payload = meshPolicyBlockedPayload(
						reqKey,
						reqKey === 'unknown_rpc'
							? `Blocked by remote node Mesh RBAC policy (unknown_rpc): method '${call.method}' is not permitted for remote mesh peers.`
							: null
					)
					const err = new Error(payload.error)
					err.status = 403
					err.policy_key = reqKey
					err.code = payload.code || 'MESH_POLICY_DENIED'
					if (reqKey === 'policy_read') err.read_disabled = true
					throw err
				}
			}
		}
		const cleanSelfParams = sanitizeRemoteRpcParams(method, params)
		const res = await meshForward(
			match,
			method,
			{ ...cleanSelfParams, _hops: hops + 1 },
			{
				meshRemote: true,
				beforeOp: isSinglePolicyMutation ? null : createRemoteRpcBeforeOp(),
				allowPolicyMutation: isSinglePolicyMutation
			}
		)
		if (isSinglePolicyMutation) {
			meshPolicyCache = null
			meshPolicyCachedAt = 0
		}
		return res
	}
	return meshForward(
		match,
		method,
		{ ...params, _hops: hops + 1 },
		{ allowPolicyMutation: isSinglePolicyMutation }
	)
}

async function fetchTunnelPolicyRaw(tunnelMachine, timeoutMs = 6000) {
	try {
		return await forwardViaTunnelOnce(tunnelMachine.id, 'policy.get', {}, timeoutMs)
	} catch (rpcErr) {
		if (isPolicyReadDisabledError(rpcErr)) throw rpcErr
		// Fallback to GET /api/policy on the remote tunnel (resilient to older peers or transient RPC failure)
		const target = tunnelTarget(tunnelMachine.id, '/api/policy', '')
		if (!target) throw rpcErr
		const res = await pooledHttpJson(target, {
			method: 'GET',
			headers: { 'x-lattice-mesh-peer': localIdentity().machine_id },
			timeoutMs,
			machine: tunnelMachine
		})
		const body = res.body || {}
		if (!res.ok) {
			const err = new Error(body?.error?.message || body?.error || `remote HTTP ${res.status}`)
			err.status = res.status
			if (body?.code) err.code = body.code
			if (body?.policy_key) err.policy_key = body.policy_key
			if (body?.read_disabled) err.read_disabled = true
			throw err
		}
		return body
	}
}

async function buildMeshPolicyOverview({ nodeFilter = null } = {}) {
	const self = localIdentity()
	const localLabel = readLocalMachineLabel()
	const tasks = [
		{
			id: 'local',
			label: localLabel,
			name: self.name,
			machine_id: self.machine_id,
			kind: 'local',
			via: null,
			fetch: async () => {
				const raw = controlBusRef ? await controlBusRef.dispatch('policy.get', {}) : {}
				const policy = normalizeMeshRbacPolicy(raw)
				meshPolicyCache = policy
				meshPolicyRawEntriesCache = Array.isArray(raw?.entries) ? raw.entries : null
				meshPolicyCachedAt = Date.now()
				if (policy.policy_read === false) {
					return { read_disabled: true, policy: null, entries: [], can_remote_update: false }
				}
				const entries = buildMeshPolicyEntries(policy, raw?.entries)
				return {
					read_disabled: false,
					policy,
					entries,
					can_remote_update: Boolean(policy.policy_remote_update)
				}
			}
		}
	]

	const seenMachineIds = new Set([self.machine_id])
	for (const t of readTunnels()) {
		const ident = meshLinks?.getIdentity(t.id) || t.mesh_identity || null
		const mid = ident?.machine_id || null
		if (mid) seenMachineIds.add(mid)
		const isOpen = tunnelIsOpen(t.id)
		tasks.push({
			id: t.id,
			label: t.label || ident?.label || ident?.name || t.id,
			name: ident?.name || machineSlug(t.label) || t.id,
			machine_id: mid,
			kind: 'tunnel',
			via: null,
			offline: !isOpen,
			fetch: async () => {
				if (!isOpen) throw new Error('Node is offline or unreachable')
				const raw = await fetchTunnelPolicyRaw(t, 6000)
				if (raw?.read_disabled === true || raw?.policy_read === false) {
					return { read_disabled: true, policy: null, entries: [], can_remote_update: false }
				}
				const policy = normalizeMeshRbacPolicy(raw)
				if (policy.policy_read === false) {
					return { read_disabled: true, policy: null, entries: [], can_remote_update: false }
				}
				const entries = buildMeshPolicyEntries(policy, raw?.entries)
				return {
					read_disabled: false,
					policy,
					entries,
					can_remote_update: Boolean(policy.policy_remote_update)
				}
			}
		})
	}

	for (const p of meshListMachines()) {
		if (p.kind !== 'relay') continue
		if (p.machine_id && seenMachineIds.has(p.machine_id)) continue
		if (p.machine_id) seenMachineIds.add(p.machine_id)
		const relayId = p.machine_id || p.name
		tasks.push({
			id: relayId,
			label: p.label || p.name || relayId,
			name: p.name,
			machine_id: p.machine_id || null,
			kind: 'relay',
			via: p.via || null,
			fetch: async () => {
				const raw = await meshForward(p, 'policy.get', {}, { timeoutMs: 6000 })
				if (raw?.read_disabled === true || raw?.policy_read === false) {
					return { read_disabled: true, policy: null, entries: [], can_remote_update: false }
				}
				const policy = normalizeMeshRbacPolicy(raw)
				if (policy.policy_read === false) {
					return { read_disabled: true, policy: null, entries: [], can_remote_update: false }
				}
				const entries = buildMeshPolicyEntries(policy, raw?.entries)
				return {
					read_disabled: false,
					policy,
					entries,
					can_remote_update: Boolean(policy.policy_remote_update)
				}
			}
		})
	}

	const selectedTasks = nodeFilter
		? tasks.filter(
				(t) =>
					t.id === nodeFilter ||
					t.machine_id === nodeFilter ||
					(t.name && t.name.toLowerCase() === nodeFilter.toLowerCase())
			)
		: tasks

	const nodes = await mapWithConcurrency(selectedTasks, 6, async (task) => {
		if (task.offline) {
			return {
				id: task.id,
				label: task.label,
				name: task.name,
				machine_id: task.machine_id,
				kind: task.kind,
				via: task.via,
				online: false,
				read_disabled: false,
				can_remote_update: false,
				policy_key: null,
				enabled_count: null,
				feature_enabled_count: null,
				feature_total_count: MESH_RBAC_POLICY_KEYS.length - 1,
				total_count: MESH_RBAC_POLICY_KEYS.length,
				policy: null,
				entries: [],
				error: 'Node is offline or unreachable'
			}
		}
		try {
			const res = await task.fetch()
			if (res.read_disabled) {
				return {
					id: task.id,
					label: task.label,
					name: task.name,
					machine_id: task.machine_id,
					kind: task.kind,
					via: task.via,
					online: true,
					read_disabled: true,
					can_remote_update: false,
					policy_key: 'policy_read',
					enabled_count: null,
					feature_enabled_count: null,
					feature_total_count: MESH_RBAC_POLICY_KEYS.length - 1,
					total_count: MESH_RBAC_POLICY_KEYS.length,
					policy: null,
					entries: [],
					error: policyReadDisabledPayload(task.label).error
				}
			}
			const { policy, entries, can_remote_update } = res
			const enabledCount = entries.filter((e) => e.enabled).length
			const defaultOnEntries = entries.filter((e) => e.key !== 'policy_remote_update')
			const featureEnabledCount = defaultOnEntries.filter((e) => e.enabled).length
			return {
				id: task.id,
				label: task.label,
				name: task.name,
				machine_id: task.machine_id,
				kind: task.kind,
				via: task.via,
				online: true,
				read_disabled: false,
				can_remote_update: Boolean(can_remote_update),
				policy_key: null,
				enabled_count: enabledCount,
				feature_enabled_count: featureEnabledCount,
				feature_total_count: defaultOnEntries.length,
				total_count: entries.length,
				policy,
				entries,
				error: null
			}
		} catch (err) {
			if (isPolicyReadDisabledError(err)) {
				return {
					id: task.id,
					label: task.label,
					name: task.name,
					machine_id: task.machine_id,
					kind: task.kind,
					via: task.via,
					online: true,
					read_disabled: true,
					can_remote_update: false,
					policy_key: 'policy_read',
					enabled_count: null,
					feature_enabled_count: null,
					feature_total_count: MESH_RBAC_POLICY_KEYS.length - 1,
					total_count: MESH_RBAC_POLICY_KEYS.length,
					policy: null,
					entries: [],
					error: policyReadDisabledPayload(task.label).error
				}
			}
			return {
				id: task.id,
				label: task.label,
				name: task.name,
				machine_id: task.machine_id,
				kind: task.kind,
				via: task.via,
				online: false,
				read_disabled: false,
				can_remote_update: false,
				policy_key: null,
				enabled_count: null,
				feature_enabled_count: null,
				feature_total_count: MESH_RBAC_POLICY_KEYS.length - 1,
				total_count: MESH_RBAC_POLICY_KEYS.length,
				policy: null,
				entries: [],
				error: err instanceof Error ? err.message : 'Unable to reach node to inspect policies'
			}
		}
	})

	const localNode = nodes.find((n) => n.id === 'local')
	return {
		ok: true,
		local_only_mutation: localNode ? !localNode.can_remote_update : true,
		nodes
	}
}

meshLinks = createMeshLinks({
	listRemotes: () =>
		readTunnels()
			.filter((t) => tunnelIsOpen(t.id))
			.map((t) => {
				const u = tunnelTarget(t.id, 'api/mesh/poll', '')
				return u ? { id: t.id, baseUrl: u.origin } : null
			})
			.filter(Boolean),
	identity: () => localIdentity(),
	advertisePeers: meshAdvertisePeers,
	execute: meshExecuteRelayed,
	fetchImpl: pooledFetchJson,
	onIdentity: (remoteId, ident) => {
		// Persist so routing by the remote's own name works before the first poll after a restart
		const list = readTunnels()
		const t = list.find((x) => x.id === remoteId)
		if (!t) return
		if (t.mesh_identity?.machine_id === ident.machine_id && t.mesh_identity?.name === ident.name) return
		t.mesh_identity = { machine_id: ident.machine_id, name: ident.name, label: ident.label || '' }
		writeTunnels(list)
	},
	log: (line) => {
		if (process.env.LATTICE_MESH_DEBUG === '1') console.warn(line)
	}
})

const meshBridge = {
	identity: () => localIdentity(),
	resolveMachine: (ref) => matchMachine(ref, meshDirectory()),
	forward: meshForward,
	listMachines: meshListMachines,
	describe: meshDescribe,
	describeNames: () => meshDescribe().map((m) => m.name).join(', ')
}

const controlBus = createControlBus({
	devices,
	presence,
	agentStatus,
	beforeBusOp: createLocalTransferBeforeOp(),
	machines: {
		list: async () => {
			const list = readTunnels()
			const snap = machineSupervisor.snapshot()
			const hostTailcat = await getHostTailcatStatus()
			const self = localIdentity()
			return {
				local: {
					id: 'local',
					code: self.code,
					name: self.name,
					machine_id: self.machine_id,
					label: readLocalMachineLabel(),
					host_tailcat: hostTailcat,
					...(snap.local || { status: 'connected', daemon_ok: true })
				},
				machines: list.map((m) => {
					const ident = meshLinks?.getIdentity(m.id) || m.mesh_identity || null
					return {
						...m,
						code: ident?.code || machineCodeFor(ident?.machine_id || m.id),
						name: ident?.name || machineSlug(m.label) || m.id,
						machine_id: ident?.machine_id || null,
						...(snap[m.id] || {})
					}
				})
			}
		},
		add: (payload) => addRemoteMachine(payload || {}),
		status: async (id) => {
			if (id === 'local') {
				const [st, hostTailcat] = await Promise.all([
					machineSupervisor.probeMachine('local'),
					getHostTailcatStatus()
				])
				return { id: 'local', label: readLocalMachineLabel(), host_tailcat: hostTailcat, ...st }
			}
			const list = readTunnels()
			const m = list.find((item) => item.id === id || String(item.label || '').toLowerCase() === String(id).toLowerCase())
			if (!m) throw new Error(`unknown machine: ${id}`)
			const st = await machineSupervisor.probeMachine(m.id)
			return { ...m, ...st }
		},
		reconnect: async (id) => {
			if (!id) throw new Error('machine id required')
			const list = readTunnels()
			const found = id === 'local' ? null : list.find((item) => item.id === id || String(item.label || '').toLowerCase() === String(id).toLowerCase())
			const resolvedId = found ? found.id : id
			if (resolvedId === 'local') onHostTailcatWake()
			const st = await machineSupervisor.retryNow(resolvedId)
			return { id: resolvedId, ...st }
		},
		rename: (id, label) => {
			const clean = String(label || '').trim()
			if (!clean) throw new Error('label required')
			if (id === 'local') {
				return { id: 'local', label: writeLocalMachineLabel(clean) }
			}
			const list = readTunnels()
			const m = list.find((item) => item.id === id || String(item.label || '').toLowerCase() === String(id).toLowerCase())
			if (!m) throw new Error(`unknown machine: ${id}`)
			m.label = clean.slice(0, 80)
			writeTunnels(list)
			return m
		},
		remove: (id) => {
			if (!id || id === 'local') throw new Error('cannot remove local machine')
			const list = readTunnels()
			const idx = list.findIndex((item) => item.id === id || String(item.label || '').toLowerCase() === String(id).toLowerCase())
			if (idx === -1) throw new Error(`unknown machine: ${id}`)
			const [removed] = list.splice(idx, 1)
			writeTunnels(list)
			machineSupervisor.stopMachine(removed.id)
			return { removed }
		},
		tailcatStatus: () => getHostTailcatStatus(),
		tailcatStart: ({ regenerate = false, derp_mode = null, derp_server = null, ttl = null } = {}) =>
			establishHostTailcat({
				targetPort: mtlsListenerPort || port,
				mtlsPort: splitMtlsPort,
				regenerate: Boolean(regenerate),
				derpMode: derp_mode,
				derpServer: derp_server,
				ttl
			}),
		tailcatStop: ({ remove_identity = false } = {}) =>
			disconnectHostTailcat({ removeIdentity: Boolean(remove_identity) })
	},
	mesh: MESH_ENABLED ? meshBridge : null,
	forwardToMachine: async (machineRef, method, params, { timeoutMs } = {}) => {
		const match = matchMachine(machineRef, meshDirectory())
		if (!match) throw new Error(`unknown machine: ${machineRef} (known: ${meshBridge.describeNames()})`)
		return meshForward(match, method, params, { timeoutMs })
	},
	getBindingsInfo: () => ({
		web_http: `${mainServerIsMtls ? 'https' : 'http'}://${bindHost}:${port}`,
		web_mtls: splitMtlsPort ? `https://127.0.0.1:${splitMtlsPort}` : mainServerIsMtls ? `https://${bindHost}:${port}` : null,
		mtls_enabled: Boolean(mtlsPolicy.enabled),
		mtls_required: Boolean(mtlsPolicy.required),
		mtls_port: mtlsListenerPort,
		web_sock: effectiveWebSocketPath || null,
		bind_host: bindHost,
		bind_scope: bindScope
	}),
	onInboxMessage: (seatId, entry) => pushInboxMessage(seatId, entry),
	getInbox: (seatId) => {
		if (!seatId) {
			const out = {}
			for (const [k, v] of paneInbox.entries()) out[k] = v.slice()
			return out
		}
		return (paneInbox.get(seatId) || []).slice()
	},
	clearInbox: (seatId) => {
		if (seatId) paneInbox.delete(seatId)
		else paneInbox.clear()
	}
})
controlBusRef = controlBus
if (!noListen) {
	controlBus.startBusSocket()
	if (MESH_ENABLED) {
		meshLinks.start()
		const meshSyncTimer = setInterval(() => meshLinks.sync(), 5_000)
		meshSyncTimer.unref?.()
	}
}

// Adaptive Event-Driven Status Monitor:
// - 450ms cadence while any seat is working/blocked or had live PTY activity within 6s
// - Relaxes to 8000ms idle safety sweep when 0 seats are working and no PTY bytes moved
// - Sleeps completely (0 timer wakeups) when 0 viewers are connected; wakes in 160ms on PTY activity
let statusPollInFlight = false
let statusMonitorTimer = null
let statusMonitorDueAt = 0
let lastPtyActivityAt = 0
let lastPolledPtyActivityAt = -1
let lastStatusPollAt = 0

function noteLivePtyActivity() {
	const now = Date.now()
	lastPtyActivityAt = now
	if (presence.snapshotViewers().length === 0 || statusPollInFlight) return
	// Avoid clearing & re-arming setTimeout on every keystroke/chunk during active bursts:
	// only accelerate when no timer is armed or the next scheduled sweep is >260ms away!
	if (!statusMonitorTimer || statusMonitorDueAt > now + 260) {
		scheduleStatusMonitor(160)
	}
}

function nextStatusDelayMs() {
	const recentlyActive = Date.now() - lastPtyActivityAt < 6000
	if (agentStatus.hasWorkingSeats() || recentlyActive) return 450
	return 8000
}

function scheduleStatusMonitor(overrideMs = null) {
	if (presence.snapshotViewers().length === 0) {
		if (statusMonitorTimer) {
			clearTimeout(statusMonitorTimer)
			statusMonitorTimer = null
			statusMonitorDueAt = 0
		}
		return
	}
	const delay = overrideMs ?? nextStatusDelayMs()
	if (statusMonitorTimer) {
		if (overrideMs === null) return
		clearTimeout(statusMonitorTimer)
	}
	statusMonitorDueAt = Date.now() + delay
	statusMonitorTimer = setTimeout(async () => {
		statusMonitorTimer = null
		statusMonitorDueAt = 0
		await pollAgentStatuses()
		scheduleStatusMonitor()
	}, delay)
	statusMonitorTimer.unref?.()
}

async function pollAgentStatuses({ force = false } = {}) {
	if (statusPollInFlight) return agentStatus.snapshot()
	const now = Date.now()
	if (
		!force &&
		lastStatusPollAt > 0 &&
		lastPtyActivityAt === lastPolledPtyActivityAt &&
		!agentStatus.hasWorkingSeats() &&
		now - lastStatusPollAt < 7500
	) {
		return agentStatus.snapshot()
	}
	statusPollInFlight = true
	try {
		const doc = await controlBus.getEnrichedSession({ fresh: true })
		lastPolledPtyActivityAt = lastPtyActivityAt
		lastStatusPollAt = Date.now()
		if (!doc || !Array.isArray(doc.workspaces)) return agentStatus.snapshot()
		const validSeats = new Set()
		for (const ws of doc.workspaces) {
			for (const tab of ws.tabs || []) {
				for (const pane of tab.panes || []) {
					if (!pane.seat_id) continue
					validSeats.add(pane.seat_id)
				}
			}
		}
		agentStatus.pruneSeats(validSeats)
		return agentStatus.snapshot()
	} catch {
		return agentStatus.snapshot()
	} finally {
		statusPollInFlight = false
	}
}

function publicOriginForRequest(req) {
	const trustProxy = process.env.LATTICE_TRUST_PROXY === '1'
	const rawFwdProto = trustProxy ? String(req.headers['x-forwarded-proto'] || '').split(',')[0].trim().toLowerCase() : ''
	const proto =
		rawFwdProto === 'http' || rawFwdProto === 'https'
			? rawFwdProto
			: req.socket?.encrypted
				? 'https'
				: 'http'
	const rawFwdHost = trustProxy ? String(req.headers['x-forwarded-host'] || '').split(',')[0].trim() : ''
	const safeFwdHost = /^[A-Za-z0-9.\-:\[\]]+$/.test(rawFwdHost) ? rawFwdHost : ''
	const host = safeFwdHost || String(req.headers.host || `127.0.0.1:${port}`).trim()
	return `${proto}://${host}`
}

const WEBHOOK_SLUG_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/
const WEBHOOK_STRIP_HEADERS = new Set([
	'host',
	'cookie',
	'connection',
	'keep-alive',
	'transfer-encoding',
	'upgrade',
	'proxy-connection',
	'proxy-authorization',
	'x-lattice-webhook-proxied',
	'x-lattice-mesh-peer',
	'x-lattice-mesh-remote',
	'x-forwarded-host'
])

async function handleInboundWebhookProxy(req, res, url) {
	const rawSlug = url.pathname.slice('/webhooks/'.length)
	if (!WEBHOOK_SLUG_RE.test(rawSlug)) {
		sendJson(res, 404, { error: 'webhook not found' })
		return
	}
	let whRes
	try {
		whRes = await controlBus.dispatch('webhook.get', { slug: rawSlug })
	} catch {
		sendJson(res, 404, { error: 'webhook not found' })
		return
	}
	const wh = whRes?.webhook && typeof whRes.webhook === 'object' ? whRes.webhook : whRes
	if (!wh || wh.enabled !== true || wh.expose_via_hub !== true) {
		sendJson(res, 404, { error: 'webhook not found' })
		return
	}
	let whPort = Number(wh.port || whRes?.port || 0)
	if (!Number.isInteger(whPort) || whPort < 1 || whPort > 65535) {
		try {
			const st = await controlBus.dispatch('webhook.status', {})
			whPort = Number(st?.port || st?.listen_port || st?.webhook_port || 0)
		} catch {
			whPort = 0
		}
	}
	if (!Number.isInteger(whPort) || whPort < 1 || whPort > 65535) {
		const envPort = Number(process.env.LATTICE_WEBHOOK_PORT || 0)
		whPort = Number.isInteger(envPort) && envPort >= 1 && envPort <= 65535 ? envPort : 4319
	}
	const rawBody = await readBody(req, 2 * 1024 * 1024)
	const forwardHeaders = {}
	for (const [k, v] of Object.entries(req.headers || {})) {
		if (v == null) continue
		const lower = k.toLowerCase()
		if (WEBHOOK_STRIP_HEADERS.has(lower)) continue
		forwardHeaders[k] = v
	}
	forwardHeaders.host = `127.0.0.1:${whPort}`
	forwardHeaders['content-length'] = String(rawBody.length)
	forwardHeaders['x-lattice-webhook-proxied'] = '1'

	await new Promise((resolve) => {
		const targetUrl = new URL(`http://127.0.0.1:${whPort}/webhooks/${rawSlug}${url.search || ''}`)
		const preq = http.request(
			targetUrl,
			{
				method: 'POST',
				headers: forwardHeaders,
				agent: httpAgent,
				timeout: 15_000
			},
			(pres) => {
				const chunks = []
				let total = 0
				pres.on('data', (chunk) => {
					total += chunk.length
					if (total <= 1024 * 1024) chunks.push(chunk)
				})
				pres.on('end', () => {
					if (!res.headersSent && !res.writableEnded) {
						const outBody = Buffer.concat(chunks)
						const ct = pres.headers['content-type'] || 'application/json'
						res.writeHead(pres.statusCode || 502, {
							'content-type': ct,
							'content-length': outBody.length
						})
						res.end(outBody)
					}
					resolve()
				})
				pres.on('error', () => {
					if (!res.headersSent) sendJson(res, 502, { error: 'webhook receiver error' })
					resolve()
				})
			}
		)
		preq.setNoDelay(true)
		preq.on('timeout', () => preq.destroy(new Error('webhook receiver timed out')))
		preq.on('error', () => {
			if (!res.headersSent) sendJson(res, 502, { error: 'webhook receiver unavailable' })
			resolve()
		})
		preq.end(rawBody)
	})
}

async function requestHandler(req, res) {
	applyGlobalSecurityHeaders(res)
	// Block DNS rebinding attacks before parsing or authenticating any route
	if (!isAllowedRequestHost(req)) {
		sendJson(res, 403, { error: 'Invalid Host header', code: 'INVALID_HOST' })
		return
	}
	const url = new URL(req.url || '/', 'http://127.0.0.1')
	try {
		// Opt-in inbound webhook proxy (`POST /webhooks/<slug>`) BEFORE `/api/*` device-enrollment gate.
		// Strictly forwards ONLY when local daemon confirms `enabled === true && expose_via_hub === true`.
		if (req.method === 'POST' && url.pathname.startsWith('/webhooks/')) {
			if (isRemoteMeshRequest(req)) {
				const policy = await getCachedLocalMeshPolicy()
				if (policy.adapters_expose === false) {
					sendMeshPolicyBlocked(res, 'adapters_expose')
					return
				}
			}
			await handleInboundWebhookProxy(req, res, url)
			return
		}
		// Global CSRF guard for ALL mutating /api/* routes (blocks cross-site simple POSTs & Origin spoofing)
		const isMutatingApi =
			url.pathname.startsWith('/api/') &&
			(req.method === 'POST' || req.method === 'PUT' || req.method === 'PATCH' || req.method === 'DELETE')
		if (isMutatingApi) {
			const hasExplicitDeviceAuth = /^Device\s+\S+/i.test(String(req.headers.authorization || '').trim())
			if (!hasExplicitDeviceAuth) {
				const fetchSite = String(req.headers['sec-fetch-site'] || '').toLowerCase()
				if (fetchSite && fetchSite !== 'same-origin' && fetchSite !== 'none') {
					sendJson(res, 403, { error: 'Cross-site API mutation blocked', code: 'CSRF_BLOCKED' })
					return
				}
				if (req.headers.origin && !isSameOriginHeader(req.headers.origin, req.headers.host)) {
					sendJson(res, 403, { error: 'Cross-origin API mutation blocked', code: 'CSRF_BLOCKED' })
					return
				}
				// Require application/json on browser JSON API mutations (blocks text/plain, form-urlencoded, empty-CT Blob CSRF)
				const isBinaryUploadRoute =
					url.pathname.startsWith('/api/attachments') ||
					url.pathname.startsWith('/api/fs/upload') ||
					/^\/api\/machines\/[^/]+\/api\/(attachments|fs\/upload)/.test(url.pathname)
				const isSameOriginZipDownloadForm =
					(url.pathname === '/api/fs/download-zip' ||
						/^\/api\/machines\/[^/]+\/api\/fs\/download-zip$/.test(url.pathname)) &&
					String(req.headers['content-type'] || '')
						.toLowerCase()
						.startsWith('application/x-www-form-urlencoded')
				const ct = String(req.headers['content-type'] || '').toLowerCase()
				const contentLen = Number(req.headers['content-length'] || 0)
				if (
					!isBinaryUploadRoute &&
					!isSameOriginZipDownloadForm &&
					(req.headers.origin || fetchSite) &&
					contentLen > 0 &&
					!ct.startsWith('application/json')
				) {
					sendJson(res, 415, { error: 'Content-Type must be application/json', code: 'CSRF_BLOCKED' })
					return
				}
			}
		}
		// Fast local liveness check for browser offline verification (works even if lattice daemon is restarting)
		if (url.pathname === '/api/health' && req.method === 'GET') {
			const diskBuildId = !headless && !noListen ? readUiBuildId(serverWebDir) : null
			const buildStale = Boolean(loadedUiBuildId && diskBuildId && diskBuildId !== loadedUiBuildId)
			if (buildStale) {
				maybeScheduleRestartForStaleBuild('health probe detected stale Web UI build')
			}
			sendJson(res, 200, {
				ok: true,
				ts: Date.now(),
				boot_id: serverBootId,
				build_id: loadedUiBuildId,
				disk_build_id: diskBuildId,
				build_stale: buildStale
			})
			return
		}
		// Public auth status & pairing redemption endpoints
		if (url.pathname === '/api/auth/me' && req.method === 'GET') {
			const auth = devices.authenticateRequest(req)
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, auth)
			return
		}
		if (url.pathname === '/api/devices/pair') {
			if (req.method !== 'POST') {
				res.setHeader('allow', 'POST')
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 405, { error: 'Method not allowed; submit pairing codes via POST JSON body' })
				return
			}
			// Explicitly reject URL-path / query-string pairing attempts (Ovis hardened portal: form POST only)
			if (url.search && url.search.length > 0) {
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 400, { error: 'Pairing codes must be submitted in the registration form, not via URL parameters' })
				return
			}
			const isCliPair = String(req.headers['x-lattice-cli'] || '').trim() !== ''
			const isAppPair = String(req.headers['x-lattice-pair'] || '').trim() === '1'
			if (!isAppPair && !isCliPair) {
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 403, { error: 'Pair devices from the Lattice registration screen' })
				return
			}
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			try {
				// Never leak raw device tokens to browser JavaScript; only local CLI scripts may request a token
				const wantsToken = Boolean(
					isCliPair &&
						isDirectLoopbackRequest(req) &&
						(payload.return_token || /\bapplication\/json\b/i.test(String(req.headers['x-lattice-cli'] || '')))
				)
				const xffParts = String(req.headers['x-forwarded-for'] || '')
					.split(',')
					.map((s) => s.trim())
					.filter(Boolean)
				const cfIp = String(req.headers['cf-connecting-ip'] || '').trim()
				const clientIp =
					process.env.LATTICE_TRUST_PROXY === '1'
						? cfIp || xffParts[xffParts.length - 1] || req.socket?.remoteAddress || ''
						: cfIp || (isLoopbackAddress(req.socket?.remoteAddress) && xffParts[xffParts.length - 1]) || req.socket?.remoteAddress || ''
				const result = devices.redeemPairingCode({
					code: payload.code,
					label: payload.label,
					kind: payload.kind,
					userAgent: String(req.headers['user-agent'] || ''),
					confirmImmediately: wantsToken,
					clientIp
				})
				res.setHeader('set-cookie', devices.buildCookieHeader(result.token, req))
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 200, {
					ok: true,
					device: result.device,
					unconfirmed: result.unconfirmed,
					...(wantsToken ? { token: result.token } : {})
				})
			} catch (err) {
				res.setHeader('cache-control', 'no-store')
				if (err?.retryAfter) {
					res.setHeader('retry-after', String(err.retryAfter))
				}
				sendJson(res, err?.status || 401, {
					error: err instanceof Error ? err.message : 'pairing failed'
				})
			}
			return
		}

		// Gate all other /api/* requests (except /api/health and valid signed fs download tickets) when remote enrollment is active
		const isTicketedFsDownload =
			(req.method === 'GET' || req.method === 'HEAD') &&
			(url.pathname === '/api/fs/download' || url.pathname === '/api/fs/download-zip') &&
			Boolean(url.searchParams.get('ticket')) &&
			Boolean(
				verifyDownloadTicket(url.searchParams.get('ticket'), {
					kind: url.pathname === '/api/fs/download-zip' ? 'zip' : 'file',
					path: url.searchParams.get('path') || ''
				})
			)
		const reqAuth = url.pathname.startsWith('/api/') ? devices.authenticateRequest(req) : null
		if (
			url.pathname.startsWith('/api/') &&
			url.pathname !== '/api/health' &&
			!isTicketedFsDownload &&
			reqAuth &&
			!reqAuth.authenticated
		) {
			sendJson(res, 401, { error: 'Device enrollment required', auth: reqAuth })
			return
		}

		// Single Active Controller Lock endpoints (ADR-0024)
		if (url.pathname === '/api/controller/status' && req.method === 'GET') {
			sendJson(res, 200, { ok: true, ...controllerLock.status() })
			return
		}
		if (url.pathname === '/api/controller/kick' && req.method === 'POST') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			sendJson(res, 200, controllerLock.kick('local_operator_kick'))
			return
		}
		if (url.pathname === '/api/controller/claim' && req.method === 'POST') {
			let body = {}
			try {
				body = JSON.parse((await readBody(req)).toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const peerCert =
				req.socket?.encrypted && req.socket.authorized === true && typeof req.socket.getPeerCertificate === 'function'
					? req.socket.getPeerCertificate()
					: null
			const certFp = typeof peerCert?.fingerprint256 === 'string' ? peerCert.fingerprint256.trim() : null
			const cid =
				String(body.controller_id || req.headers['x-lattice-mesh-peer'] || (certFp ? `cert:${certFp}` : '')).trim()
			const claimRes = controllerLock.claim({
				controllerId: cid,
				label: body.label || null,
				certFp,
				forceTakeover: Boolean(body.force_takeover)
			})
			sendJson(res, claimRes.status || (claimRes.ok ? 200 : 409), claimRes)
			return
		}
		if (url.pathname === '/api/controller/release' && req.method === 'POST') {
			let body = {}
			try {
				body = JSON.parse((await readBody(req)).toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const cid = String(body.controller_id || req.headers['x-lattice-mesh-peer'] || '').trim()
			const leaseToken = String(body.lease_token || req.headers['x-lattice-controller-lease'] || '').trim() || null
			const relRes = controllerLock.release({ controllerId: cid, leaseToken })
			sendJson(res, relRes.status || 200, relRes)
			return
		}

		// Enforce Single Active Controller Lock on remote-accessible control & data endpoints.
		// Uses read-only `checkIfOccupied` before route auth so rejected/403 requests can NEVER
		// squat on the single-controller lock to DoS the legitimate UI!
		const isRemoteControllerScopedPath =
			url.pathname === '/api/rpc' ||
			url.pathname === '/api/batch' ||
			url.pathname === '/api/bridge' ||
			url.pathname === '/api/events' ||
			url.pathname === '/api/panes' ||
			url.pathname === '/api/dags' ||
			url.pathname === '/api/dag-templates' ||
			url.pathname === '/api/policy' ||
			url.pathname.startsWith('/api/pane/') ||
			url.pathname.startsWith('/api/fs/') ||
			url.pathname.startsWith('/api/attachments')
		if (isRemoteControllerScopedPath && isRemoteMeshRequest(req)) {
			const peerCert =
				req.socket?.encrypted && req.socket.authorized === true && typeof req.socket.getPeerCertificate === 'function'
					? req.socket.getPeerCertificate()
					: null
			const certFp = typeof peerCert?.fingerprint256 === 'string' ? peerCert.fingerprint256.trim() : null
			const remoteCid =
				String(req.headers['x-lattice-mesh-peer'] || (certFp ? `cert:${certFp}` : '')).trim()
			const leaseToken = String(req.headers['x-lattice-controller-lease'] || '').trim() || null
			const authz = controllerLock.checkIfOccupied({
				controllerId: remoteCid,
				certFp,
				leaseToken
			})
			if (!authz.ok) {
				sendJson(res, authz.status || 409, authz)
				return
			}
		}

		// Multi-Node Mesh RBAC policy overview endpoint (`GET /api/policy/overview`)
		if (url.pathname === '/api/policy/overview') {
			if (req.method !== 'GET' && req.method !== 'HEAD') {
				sendJson(res, 403, policyRemoteUpdateBlockedPayload('disabled'))
				return
			}
			if (!requireAuthenticatedWebUser(reqAuth, res, req)) return
			const nodeFilter = (url.searchParams.get('node') || '').trim() || null
			const overview = await buildMeshPolicyOverview({ nodeFilter })
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, overview, req)
			return
		}

		// CLI-gated Web UI policy update endpoint (`POST /api/policy/set`).
		// Strictly enforces:
		//  1) `policy_remote_update` can NEVER be turned ON from Web UI (CLI-only unlock).
		//  2) Target node's `policy_remote_update` must currently be ON (enabled locally via CLI).
		if (url.pathname === '/api/policy/set') {
			if (req.method !== 'POST') {
				sendJson(res, 405, { ok: false, error: 'Method not allowed; use POST /api/policy/set' })
				return
			}
			if (!requireAuthenticatedWebUser(reqAuth, res, req)) return
			const rawBody = await readBody(req)
			let body
			try {
				body = JSON.parse(rawBody.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { ok: false, error: 'expected json body' })
				return
			}
			const targetNode = String(body?.node || 'local').trim() || 'local'
			const isReset = String(body?.action || '').trim().toLowerCase() === 'reset'
			let rpcMethod = isReset ? 'policy.reset' : 'policy.set'
			let rpcParams = {}
			if (!isReset) {
				if (body?.updates && typeof body.updates === 'object' && !Array.isArray(body.updates)) {
					const cleanUpdates = {}
					const entries = Object.entries(body.updates)
					if (entries.length === 0) {
						sendJson(res, 400, { ok: false, error: 'updates must be a non-empty object' })
						return
					}
					for (const [k, v] of entries) {
						const key = String(k || '').trim().toLowerCase()
						if (!MESH_RBAC_POLICY_KEYS.includes(key)) {
							sendJson(res, 400, { ok: false, error: `unknown policy key: ${key}` })
							return
						}
						if (typeof v !== 'boolean') {
							sendJson(res, 400, { ok: false, error: `policy value for '${key}' must be boolean` })
							return
						}
						cleanUpdates[key] = v
					}
					rpcParams = { updates: cleanUpdates }
				} else {
					const feature = String(body?.feature || body?.key || '').trim().toLowerCase()
					const enabled = body?.enabled
					if (!feature || !MESH_RBAC_POLICY_KEYS.includes(feature)) {
						sendJson(res, 400, { ok: false, error: `unknown policy key: ${feature || '(empty)'}` })
						return
					}
					if (typeof enabled !== 'boolean') {
						sendJson(res, 400, { ok: false, error: 'enabled must be a boolean' })
						return
					}
					rpcParams = { feature, enabled }
				}
				if (isAttemptingRemoteEnableOfPolicyUpdate(rpcParams)) {
					sendJson(res, 403, policyRemoteUpdateBlockedPayload('cli_only_enable'))
					return
				}
			}

			const self = localIdentity()
			const isLocalTarget =
				targetNode === 'local' ||
				targetNode === self.machine_id ||
				targetNode.toLowerCase() === String(self.name || '').toLowerCase()
			let resolvedFilter = 'local'
			try {
				if (isLocalTarget) {
					const freshLocal = await getCachedLocalMeshPolicy({ fresh: true })
					if (freshLocal.policy_remote_update !== true) {
						sendJson(res, 403, policyRemoteUpdateBlockedPayload('disabled'))
						return
					}
					if (!controlBusRef) {
						sendJson(res, 503, { ok: false, error: 'Local daemon control bus unavailable' })
						return
					}
					await controlBusRef.dispatch(rpcMethod, rpcParams, {
						allowPolicyMutation: true,
						meshRemote: true
					})
					meshPolicyCache = null
					meshPolicyCachedAt = 0
				} else {
					const tunnels = readTunnels()
					const matchedTunnel = tunnels.find((t) => {
						const ident = meshLinks?.getIdentity(t.id) || t.mesh_identity || null
						return (
							t.id === targetNode ||
							(ident?.machine_id && ident.machine_id === targetNode) ||
							(ident?.name && ident.name.toLowerCase() === targetNode.toLowerCase())
						)
					})
					if (matchedTunnel) {
						resolvedFilter = matchedTunnel.id
						await forwardViaTunnelOnce(matchedTunnel.id, rpcMethod, rpcParams, 6000)
					} else {
						const relayPeer = meshListMachines().find(
							(p) =>
								p.kind === 'relay' &&
								(p.machine_id === targetNode ||
									(p.name && p.name.toLowerCase() === targetNode.toLowerCase()))
						)
						if (!relayPeer) {
							sendJson(res, 404, { ok: false, error: `unknown machine: ${targetNode}` })
							return
						}
						resolvedFilter = relayPeer.machine_id || relayPeer.name
						await meshForward(relayPeer, rpcMethod, rpcParams, {
							timeoutMs: 6000,
							allowPolicyMutation: true
						})
					}
				}
			} catch (err) {
				const status =
					err?.status === 403 ||
					err?.policy_key === 'policy_remote_update' ||
					err?.code === 'POLICY_LOCAL_CLI_ONLY' ||
					err?.code === 'POLICY_REMOTE_UPDATE_CLI_ONLY' ||
					err?.code === -32003
						? 403
						: err?.status && err.status >= 400 && err.status < 600
							? err.status
							: 500
				sendJson(res, status, {
					ok: false,
					code:
						err?.code && typeof err.code === 'string'
							? err.code
							: status === 403
								? 'POLICY_LOCAL_CLI_ONLY'
								: 'POLICY_UPDATE_FAILED',
					policy_key: err?.policy_key || (status === 403 ? 'policy_remote_update' : undefined),
					error: err instanceof Error ? err.message : 'Failed to update policy'
				})
				return
			}

			const refreshed = await buildMeshPolicyOverview({ nodeFilter: resolvedFilter })
			res.setHeader('cache-control', 'no-store')
			sendJson(
				res,
				200,
				{
					ok: true,
					node: refreshed.nodes[0] || null
				},
				req
			)
			return
		}

		// Mesh RBAC policy inspection endpoint (`GET /api/policy`); respects `policy_read`.
		if (url.pathname === '/api/policy') {
			if (req.method !== 'GET' && req.method !== 'HEAD') {
				sendJson(res, 403, policyRemoteUpdateBlockedPayload('disabled'))
				return
			}
			const policy = await getCachedLocalMeshPolicy({ fresh: true })
			if (policy.policy_read === false) {
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 403, policyReadDisabledPayload(readLocalMachineLabel()), req)
				return
			}
			const entries = buildMeshPolicyEntries(policy, meshPolicyRawEntriesCache)
			res.setHeader('cache-control', 'no-store')
			sendJson(
				res,
				200,
				{
					ok: true,
					local_only_mutation: !policy.policy_remote_update,
					can_remote_update: Boolean(policy.policy_remote_update),
					read_disabled: false,
					policy,
					entries,
					machine: localIdentity()
				},
				req
			)
			return
		}

		// Secret prompts are strictly local host-only — ALWAYS 403 for remote mesh peers!
		if (
			isRemoteMeshRequest(req) &&
			(url.pathname === '/api/secret-prompts' || url.pathname.startsWith('/api/secret-prompts/'))
		) {
			sendJson(res, 403, {
				ok: false,
				error: 'Secret prompts are local host-only and cannot be accessed by remote mesh peers.',
				code: 'FORBIDDEN_REMOTE_SECRET_PROMPTS'
			})
			return
		}

		// Unconditional fresh anti-exfiltration enforcement for `files_upload` and `files_download`:
		// Applies to BOTH local Web UI and remote mesh peers on every local-targeted HTTP route
		// (including pre-minted `isTicketedFsDownload` redemptions and all chunked upload stages).
		// Outbound proxied `/api/machines/:id/*` routes are NOT blocked here so the target peer enforces its own policy.
		const normPath = url.pathname.replace(/\/{2,}/g, '/').replace(/\/+$/, '').toLowerCase() || '/'
		const reqMethod = String(req.method || 'GET').trim().toUpperCase()
		if (!normPath.startsWith('/api/machines/')) {
			const directPolicyKey = requiredMeshPolicyForRequest(reqMethod, normPath, null)
			if (directPolicyKey && ALWAYS_ENFORCED_TRANSFER_POLICIES.has(directPolicyKey)) {
				const freshPolicy = await getCachedLocalMeshPolicy({ fresh: true })
				if (freshPolicy[directPolicyKey] === false) {
					sendJson(res, 403, transferPolicyBlockedPayload(directPolicyKey))
					return
				}
			}
		}

		// Asymmetric Inbound Remote Mesh RBAC enforcement for HTTP API routes (local user/CLI/browser is NEVER blocked for non-transfer toggles!)
		if (
			isRemoteMeshRequest(req) &&
			url.pathname !== '/api/rpc' &&
			url.pathname !== '/api/batch' &&
			!(req.method === 'POST' && url.pathname === '/api/pane/message')
		) {
			const routeKey = `${reqMethod} ${normPath}`
			const requiredKey = requiredMeshPolicyForRequest(reqMethod, normPath, null)
			if (requiredKey) {
				const needsFresh = ALWAYS_ENFORCED_TRANSFER_POLICIES.has(requiredKey)
				const policy = await getCachedLocalMeshPolicy({ fresh: needsFresh })
				if (policy[requiredKey] === false) {
					sendMeshPolicyBlocked(res, requiredKey)
					return
				}
			} else if (
				normPath.startsWith('/api/') &&
				!REMOTE_EXEMPT_HTTP_PATHS.has(routeKey) &&
				!isUploadAbortDelete(reqMethod, normPath)
			) {
				sendMeshPolicyBlocked(
					res,
					'unknown_route',
					`Blocked by remote node Mesh RBAC policy (unknown_route): '${reqMethod} ${normPath}' is not allowed for remote mesh peers.`
				)
				return
			}
		}

		// --- Remote Linux File Explorer API (`/api/fs/*`) ---
		if (url.pathname.startsWith('/api/fs/')) {
			const isMutatingFs = req.method === 'POST' || req.method === 'PUT' || req.method === 'DELETE'
			if (isMutatingFs) {
				const fetchSite = String(req.headers['sec-fetch-site'] || '').toLowerCase()
				if (fetchSite === 'cross-site') {
					sendJson(res, 403, { error: 'Cross-site filesystem mutation blocked', code: 'CSRF_BLOCKED' })
					return
				}
			}

			const resolvePaneLiveDir = async (seatIdParam, targetParam, fallbackCwd) => {
				let seatId = seatIdParam || ''
				let seatCwd = fallbackCwd || null
				if (seatId || targetParam) {
					const doc = await controlBus.getEnrichedSession()
					const resolved = resolvePaneTarget(doc, targetParam || seatId)
					if (resolved) {
						seatId = resolved.seat_id || seatId
						if (!seatCwd && resolved.pane?.cwd) seatCwd = resolved.pane.cwd
						if (!seatCwd && resolved.workspace?.path) seatCwd = resolved.workspace.path
					}
					return resolveLiveSeatCwd(seatId, { fallbackCwd: seatCwd, sessionDoc: doc })
				}
				return resolveLiveSeatCwd(null, { fallbackCwd: seatCwd })
			}

			if (url.pathname === '/api/fs/cwd' && req.method === 'GET') {
				const info = await resolvePaneLiveDir(
					url.searchParams.get('seat_id') || url.searchParams.get('pane_id') || '',
					url.searchParams.get('target') || '',
					url.searchParams.get('cwd') || ''
				)
				sendJson(res, 200, info, req)
				return
			}

			if (url.pathname === '/api/fs/list' && req.method === 'GET') {
				let rawPath = url.searchParams.get('path') || ''
				let cwdInfo = null
				if (!rawPath) {
					cwdInfo = await resolvePaneLiveDir(
						url.searchParams.get('seat_id') || url.searchParams.get('pane_id') || '',
						url.searchParams.get('target') || '',
						url.searchParams.get('cwd') || ''
					)
					rawPath = cwdInfo.cwd
				}
				const hidden = url.searchParams.get('hidden') !== '0'
				const limit = Number(url.searchParams.get('limit')) || 2000
				const compact = url.searchParams.get('compact') === '1'
				const listing = await listDirectory(rawPath, { hidden, limit })
				if (cwdInfo) {
					listing.cwdSource = cwdInfo.source
					listing.hostname = cwdInfo.hostname
				}
				if (listing.etag) {
					res.setHeader('etag', listing.etag)
					if (req.headers['if-none-match'] === listing.etag && !cwdInfo) {
						res.writeHead(304, { etag: listing.etag, 'cache-control': 'no-cache' })
						res.end()
						return
					}
				}
				res.setHeader('cache-control', 'no-cache')
				sendJson(res, 200, compact ? encodeCompactListing(listing) : listing, req)
				return
			}

			if (url.pathname === '/api/fs/download' && (req.method === 'GET' || req.method === 'HEAD')) {
				const rawPath = url.searchParams.get('path') || ''
				if (!rawPath) {
					sendJson(res, 400, { error: 'path query parameter is required', code: 'MISSING_PATH' })
					return
				}
				const inline = url.searchParams.get('inline') === '1'
				await streamFileDownload(req, res, rawPath, { inline, headOnly: req.method === 'HEAD' })
				return
			}

			if (url.pathname === '/api/fs/download-ticket' && req.method === 'POST') {
				const raw = await readBody(req)
				const payload = JSON.parse(raw.toString('utf8') || '{}')
				const kind = payload.kind === 'zip' || Array.isArray(payload.paths) ? 'zip' : 'file'
				const ticket = createDownloadTicket({
					kind,
					path: payload.path,
					paths: payload.paths,
					name: payload.name
				})
				sendJson(res, 200, ticket, req)
				return
			}

			if (url.pathname === '/api/fs/download-zip' && req.method === 'GET') {
				const ticketParam = url.searchParams.get('ticket') || ''
				let paths = []
				let name = url.searchParams.get('name') || ''
				if (ticketParam) {
					const verified = verifyDownloadTicket(ticketParam, { kind: 'zip' })
					if (!verified) {
						sendJson(res, 401, { error: 'Invalid or expired download ticket', code: 'INVALID_TICKET' })
						return
					}
					paths = verified.paths
					if (!name && verified.name) name = verified.name
				} else {
					const singlePaths = url.searchParams.getAll('path')
					const jsonPaths = url.searchParams.get('paths')
					if (jsonPaths) {
						try {
							const parsed = JSON.parse(jsonPaths)
							if (Array.isArray(parsed)) paths.push(...parsed)
						} catch {
							paths.push(jsonPaths)
						}
					}
					if (singlePaths.length) paths.push(...singlePaths)
				}
				await streamZipArchive(res, paths, name)
				return
			}

			if (url.pathname === '/api/fs/download-zip' && req.method === 'POST') {
				const raw = await readBody(req)
				let payload = {}
				const ct = String(req.headers['content-type'] || '')
				if (ct.includes('application/x-www-form-urlencoded')) {
					const params = new URLSearchParams(raw.toString('utf8'))
					payload.name = params.get('name') || ''
					const rawPaths = params.get('paths') || '[]'
					try {
						payload.paths = JSON.parse(rawPaths)
					} catch {
						payload.paths = params.getAll('path')
					}
				} else {
					payload = JSON.parse(raw.toString('utf8') || '{}')
				}
				if (payload.mode === 'ticket') {
					const ticket = createDownloadTicket({ kind: 'zip', paths: payload.paths, name: payload.name })
					sendJson(res, 200, ticket, req)
					return
				}
				await streamZipArchive(res, payload.paths, payload.name || '')
				return
			}

			if (url.pathname === '/api/fs/upload/raw' && req.method === 'POST') {
				const conflict = url.searchParams.get('conflict') || 'rename'
				const extractZip = url.searchParams.get('extract_zip') === '1'
				if (isRemoteMeshRequest(req) && (conflict === 'overwrite' || extractZip)) {
					const policy = await getCachedLocalMeshPolicy({ fresh: true })
					if (policy.files_write === false) {
						sendMeshPolicyBlocked(res, 'files_write')
						return
					}
				}
				const result = await saveFsUploadRaw(req, {
					dir: url.searchParams.get('dir') || '',
					name: url.searchParams.get('name') || url.searchParams.get('filename') || 'file',
					relPath: url.searchParams.get('rel_path') || '',
					conflict,
					extractZip
				})
				sendJson(res, 201, result, req)
				return
			}

			if (url.pathname === '/api/fs/upload/start' && req.method === 'POST') {
				const raw = await readBody(req)
				const payload = JSON.parse(raw.toString('utf8') || '{}')
				const conflict = payload.conflict || 'rename'
				const extractZip = Boolean(payload.extract_zip)
				if (isRemoteMeshRequest(req) && (conflict === 'overwrite' || extractZip)) {
					const policy = await getCachedLocalMeshPolicy({ fresh: true })
					if (policy.files_write === false) {
						sendMeshPolicyBlocked(res, 'files_write')
						return
					}
				}
				const directUploadChunk = reqAuth?.via === 'local' ? 2 * 1024 * 1024 : 768 * 1024
				const result = await startFsChunkedUpload({
					dir: payload.dir || '',
					name: payload.name || 'file',
					relPath: payload.rel_path || '',
					size: payload.size || 0,
					conflict,
					extractZip,
					chunkBytes: directUploadChunk
				})
				sendJson(res, 201, result, req)
				return
			}

			const fsUploadMatch = url.pathname.match(/^\/api\/fs\/upload\/([a-f0-9]{24})(?:\/(finish))?$/)
			if (fsUploadMatch) {
				const uploadId = fsUploadMatch[1]
				const action = fsUploadMatch[2] || ''
				if (!action && req.method === 'PUT') {
					const offsetParam = url.searchParams.get('offset')
					const expectedOffset = offsetParam !== null ? Number(offsetParam) : null
					const result = await appendFsUploadChunkStream(uploadId, req, expectedOffset)
					sendJson(res, 200, result, req)
					return
				}
				if (action === 'finish' && req.method === 'POST') {
					if (isRemoteMeshRequest(req) && isFsChunkedUploadMutating(uploadId)) {
						const policy = await getCachedLocalMeshPolicy({ fresh: true })
						if (policy.files_write === false) {
							sendMeshPolicyBlocked(res, 'files_write')
							return
						}
					}
					const result = await finishFsChunkedUpload(uploadId)
					sendJson(res, 201, result, req)
					return
				}
				if (!action && req.method === 'DELETE') {
					abortFsChunkedUpload(uploadId)
					sendJson(res, 200, { ok: true, aborted: true })
					return
				}
			}

			if (url.pathname === '/api/fs/mkdir' && req.method === 'POST') {
				const raw = await readBody(req)
				const payload = JSON.parse(raw.toString('utf8') || '{}')
				const result = await createFsDirectory(payload)
				sendJson(res, 201, result, req)
				return
			}

			if (url.pathname === '/api/fs/rename' && req.method === 'POST') {
				const raw = await readBody(req)
				const payload = JSON.parse(raw.toString('utf8') || '{}')
				const result = await renameFsEntry(payload)
				sendJson(res, 200, result, req)
				return
			}

			if (url.pathname === '/api/fs/delete' && req.method === 'POST') {
				const raw = await readBody(req)
				const payload = JSON.parse(raw.toString('utf8') || '{}')
				const result = await deleteFsEntries(payload)
				sendJson(res, 200, result, req)
				return
			}

			sendJson(res, 404, { error: 'unknown fs endpoint', code: 'NOT_FOUND' })
			return
		}

		// Single-RTT fast boot endpoint (auth + stripped session + cached machines + viewers in 1 compressed JSON!)
		if (url.pathname === '/api/bootstrap' && req.method === 'GET') {
			const isRemoteBootstrap = isRemoteMeshRequest(req)
			const remotePolicy = isRemoteBootstrap ? await getCachedLocalMeshPolicy() : null
			const [sessionDoc, saved] = await Promise.all([
				isRemoteBootstrap && remotePolicy?.panes_view === false
					? Promise.resolve({ workspaces: [] })
					: controlBus.getUiSession(),
				Promise.resolve(readTunnels())
			])
			const canViewHostSecrets = isLocalHostAdminRequest(reqAuth, req)
			const states = machineSupervisor.snapshot()
			const extra = saved.map((item) => {
				const mode = machineMode(item)
				const rt = states[item.id]
				return {
					id: item.id,
					label: item.label,
					mode,
					ssh: item.ssh,
					tailcat: item.tailcat || (mode === 'tailcat' ? item.endpoint : undefined),
					endpoint: item.tailcat || item.endpoint,
					remote_port: item.remote_port || DEFAULT_LATTICE_PORT,
					enabled: true,
					status: rt?.status || 'reconnecting',
					tunnel_open: rt ? rt.tunnel_open : false,
					daemon_ok: rt ? rt.daemon_ok : false,
					ws_ok: rt ? rt.ws_ok !== false : true,
					latency_ms: rt?.latency_ms ?? null,
					direct: rt?.direct ?? null,
					peer_endpoint: rt?.peer_endpoint ?? null,
					derp_region: rt?.derp_region ?? null,
					derp_mode: mode === 'tailcat' ? (item.derp_mode || null) : null,
					derp_server: mode === 'tailcat' ? (item.derp_server || null) : null,
					last_error: rt?.last_error ?? null,
					retry_in_ms: rt?.retry_in_ms ?? null,
					last_seen_at: rt?.last_seen_at ?? null,
					never_auto_remove: Boolean(item.never_auto_remove),
					disconnected_since: item.disconnected_since ?? null,
					...(canViewHostSecrets ? serializeMachineMtlsFields(item) : {})
				}
			})
			const localRt = states.local
			const hideLoops = isRemoteBootstrap && remotePolicy?.loops_expose === false
			const hideUsage = isRemoteBootstrap && remotePolicy?.traces_evals_expose === false
			const bootstrapAuth = isRemoteBootstrap
				? reqAuth && typeof reqAuth === 'object'
					? {
							authenticated: Boolean(reqAuth.authenticated),
							gate_closed: Boolean(reqAuth.gate_closed),
							via: reqAuth.via === 'device' ? 'mesh' : reqAuth.via || 'mesh',
							device: null
						}
					: null
				: reqAuth
			res.setHeader('cache-control', 'no-store')
			sendJson(
				res,
				200,
				{
					auth: bootstrapAuth,
					boot_id: serverBootId,
					rev: controlBus.getSessionRev(),
					device_settings: isRemoteBootstrap
						? null
						: latticeDb.getDeviceSettings(reqAuth?.device?.id || (reqAuth?.via === 'open' ? 'open-default' : null)),
					storage: isRemoteBootstrap ? null : latticeDb.getInfo(),
					session: sessionDoc,
					viewers:
						isRemoteBootstrap && remotePolicy?.panes_view === false
							? []
							: presence.snapshotViewers(),
					watches: hideLoops ? [] : controlBus.getWatches(),
					watchKills: hideLoops ? [] : controlBus.getWatchKills(),
					watchesEnabled: hideLoops ? false : controlBus.isWatchesEnabled(),
					secretPrompts: isLocalHostAdminRequest(reqAuth, req) ? controlBus.getSecretPrompts() : [],
					usage: hideUsage ? null : usageService.cachedReport(),
					machines: {
						local: {
							id: 'local',
							label: readLocalMachineLabel(),
							status: localRt?.status || 'connected',
							daemon_ok: localRt ? localRt.daemon_ok : true,
							latency_ms: localRt?.latency_ms ?? null,
							last_error: localRt?.last_error ?? null,
							last_seen_at: localRt?.last_seen_at ?? null,
							...(isLocalHostAdminRequest(reqAuth, req) ? serializeLocalMtlsFields() : {})
						},
						machines: isRemoteBootstrap ? [] : extra
					}
				},
				req
			)
			return
		}
		if (url.pathname === '/api/devices' && req.method === 'GET') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			const listed = devices.listDevices(reqAuth?.device?.id || null)
			const enriched = listed.devices.map((d) => ({
				...d,
				online_sessions: presence.countSessionsForDevice(d.id)
			}))
			const rawPairing = devices.getPairingStatus()
			const canViewPairingCode = isLocalHostAdminRequest(reqAuth, req)
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, {
				gate_closed: listed.gate_closed,
				gate_closed_at: listed.gate_closed_at,
				devices: enriched,
				pairing: canViewPairingCode
					? rawPairing
					: { active: Boolean(rawPairing?.active) }
			})
			return
		}
		if (url.pathname === '/api/devices/enroll-self' && req.method === 'POST') {
			if (isRemoteMeshRequest(req) || reqAuth?.via !== 'local') {
				sendJson(res, 403, { error: 'Self-enrollment is only permitted on local host; use a 6-digit pairing code' })
				return
			}
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				payload = {}
			}
			const result = devices.enrollLocalBrowser({
				label: payload.label,
				kind: payload.kind,
				userAgent: String(req.headers['user-agent'] || '')
			})
			// Seed newly registered browser's DB settings with any existing local-host preferences if requested
			if (payload.copy_local_settings !== false) {
				const localPrefs = latticeDb.getDeviceSettings('local-host')
				if (localPrefs?.settings && Object.keys(localPrefs.settings).length > 0) {
					latticeDb.saveDeviceSettings(result.device.id, localPrefs.settings)
				}
			}
			res.setHeader('set-cookie', devices.buildCookieHeader(result.token, req))
			res.setHeader('cache-control', 'no-store')
			broadcastDevicesUpdateNow('enrolled')
			sendJson(res, 200, { ok: true, device: result.device })
			return
		}
		if (url.pathname === '/api/devices/pair/start' && req.method === 'POST') {
			if (!isLocalHostAdminRequest(reqAuth, req)) {
				sendJson(res, 403, {
					error: 'Only the host computer or an already-paired device may issue pairing codes'
				})
				return
			}
			try {
				const started = devices.startPairing()
				broadcastDevicesUpdateNow('pair_started')
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 200, {
					...started
				})
			} catch (err) {
				sendJson(res, err?.status || 400, {
					error: err instanceof Error ? err.message : 'could not start pairing'
				})
			}
			return
		}
		if (url.pathname === '/api/devices/pair/cancel' && req.method === 'POST') {
			if (!isLocalHostAdminRequest(reqAuth, req)) {
				sendJson(res, 403, { error: 'Only the host computer or a paired device may cancel pairing' })
				return
			}
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				payload = {}
			}
			const cancelled = devices.cancelPairing(payload)
			broadcastDevicesUpdateNow('pair_cancelled')
			sendJson(res, 200, cancelled)
			return
		}
		const devMatch = url.pathname.match(/^\/api\/devices\/([a-f0-9]+)$/)
		if (devMatch && req.method === 'PATCH') {
			if (!isLocalHostAdminRequest(reqAuth, req)) {
				sendJson(res, 403, { error: 'Only the host computer or a paired device may modify devices' })
				return
			}
			const raw = await readBody(req)
			const payload = JSON.parse(raw.toString('utf8') || '{}')
			const updated = devices.updateDevice(devMatch[1], payload)
			if (!updated) {
				sendJson(res, 404, { error: 'device not found' })
				return
			}
			broadcastDevicesUpdateNow('updated')
			sendJson(res, 200, { device: updated })
			return
		}
		if (devMatch && req.method === 'DELETE') {
			if (!isLocalHostAdminRequest(reqAuth, req)) {
				sendJson(res, 403, { error: 'Only the host computer or a paired device may revoke devices' })
				return
			}
			const removed = devices.revokeDevice(devMatch[1])
			if (!removed) {
				sendJson(res, 404, { error: 'device not found' })
				return
			}
			broadcastDevicesUpdateNow('revoked')
			sendJson(res, 200, { revoked: true })
			return
		}
		if (url.pathname === '/api/secret-prompts' && req.method === 'GET') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, { prompts: controlBus.getSecretPrompts() }, req)
			return
		}
		if (url.pathname.startsWith('/api/secret-prompts/') && url.pathname.endsWith('/respond') && req.method === 'POST') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			res.setHeader('cache-control', 'no-store')
			const parts = url.pathname.split('/').filter(Boolean)
			const promptId = parts.length === 4 ? decodeURIComponent(parts[2]) : ''
			if (!promptId) {
				sendJson(res, 400, { error: 'missing secret prompt id' }, req)
				return
			}
			let payload = {}
			try {
				const raw = await readBody(req)
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' }, req)
				return
			}
			const outcome = controlBus.respondSecretPrompt(promptId, {
				action: payload?.action,
				secret: payload?.secret,
				actor: reqAuth?.device?.label || reqAuth?.via || 'local'
			})
			if (!outcome.ok) {
				sendJson(res, outcome.httpStatus || 400, { ok: false, error: outcome.error || 'failed to resolve secret prompt' }, req)
				return
			}
			sendJson(res, 200, { ok: true, status: outcome.status }, req)
			return
		}
		if (url.pathname === '/api/presence' && req.method === 'GET') {
			if (isRemoteMeshRequest(req)) {
				const policy = await getCachedLocalMeshPolicy()
				if (policy.panes_view === false) {
					sendJson(res, 200, { viewers: [] })
					return
				}
			}
			sendJson(res, 200, { viewers: presence.snapshotViewers() })
			return
		}
		if (url.pathname === '/api/status' && req.method === 'GET') {
			const statuses = await pollAgentStatuses({ force: true })
			sendJson(res, 200, { statuses })
			return
		}
		if (url.pathname === '/api/usage' && req.method === 'GET') {
			const forceRefresh = url.searchParams.get('refresh') === '1'
			const cachedOnly = url.searchParams.get('cached') === '1'
			const report = cachedOnly
				? usageService.cachedReport()
				: forceRefresh
					? await usageService.report(true)
					: await usageService.instantReport()
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, report, req)
			return
		}
		if (url.pathname === '/api/updates' && req.method === 'GET') {
			if (!requireAuthenticatedWebUser(reqAuth, res, req)) return
			const snapshot = await updatesService.getStatus()
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, snapshot, req)
			return
		}
		if (url.pathname === '/api/updates/check' && req.method === 'POST') {
			if (!requireAuthenticatedWebUser(reqAuth, res, req)) return
			const snapshot = await updatesService.check({ force: true })
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, snapshot, req)
			return
		}
		if (url.pathname === '/api/updates/ack' && req.method === 'POST') {
			if (!requireAuthenticatedWebUser(reqAuth, res, req)) return
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				payload = {}
			}
			const snapshot = updatesService.ack({ keys: payload?.keys || null }) || (await updatesService.getStatus())
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, snapshot, req)
			return
		}
		if (url.pathname === '/api/updates/install' && req.method === 'POST') {
			if (!requireAuthenticatedWebUser(reqAuth, res, req)) return
			if (String(req.headers['x-lattice-update'] || '') !== '1') {
				sendJson(res, 400, { ok: false, error: 'Missing x-lattice-update confirmation header.' }, req)
				return
			}
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				payload = {}
			}
			const target = String(payload?.target || 'web').trim()
			const strategy = String(payload?.strategy || 'auto').trim()
			const result = await updatesService.install({ target, strategy })
			res.setHeader('cache-control', 'no-store')
			sendJson(res, result.status || (result.ok ? 200 : 409), result, req)
			return
		}
		if (url.pathname === '/api/pane/seen' && req.method === 'POST') {
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				payload = {}
			}
			const seatId = String(payload.seat_id || '').trim()
			const changed = seatId ? agentStatus.markSeen(seatId) : false
			sendJson(res, 200, { ok: true, changed })
			return
		}
		if (url.pathname === '/api/pane/read' && req.method === 'GET') {
			const target = String(url.searchParams.get('target') || '').trim()
			const seatId = String(url.searchParams.get('seat_id') || '').trim()
			if (!target && !seatId) {
				sendJson(res, 400, { error: 'missing target or seat_id query parameter' })
				return
			}
			const params = {}
			if (target) params.target = target
			if (seatId) params.seat_id = seatId
			const src = url.searchParams.get('source')
			if (src) params.source = src
			const fmt = url.searchParams.get('format')
			if (fmt) params.format = fmt
			const linesParam = url.searchParams.get('lines')
			if (linesParam !== null && linesParam !== '') params.lines = Number(linesParam)
			const offsetParam = url.searchParams.get('offset')
			if (offsetParam !== null && offsetParam !== '') params.offset = Number(offsetParam)
			const allParam = url.searchParams.get('all')
			if (allParam === '1' || allParam === 'true') params.all = true
			const harvestParam = url.searchParams.get('harvest_alt_screen')
			if (harvestParam === '1' || harvestParam === 'true') params.harvest_alt_screen = true
			try {
				const result = await controlBus.dispatch('session.pane.read', params)
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 200, result, req)
			} catch (err) {
				const msg = err instanceof Error ? err.message : 'failed to read pane'
				const status = /unknown pane target/i.test(msg) ? 404 : err?.status || 500
				sendJson(res, status, { error: msg, code: err?.code })
			}
			return
		}
		if (url.pathname === '/api/panes' && req.method === 'GET') {
			const doc = await controlBus.getEnrichedSession()
			const viewers = presence.snapshotViewers()
			const panes = []
			const workspaces = doc?.workspaces || []
			for (let wi = 0; wi < workspaces.length; wi++) {
				const ws = workspaces[wi]
				const tabs = ws.tabs || []
				for (let ti = 0; ti < tabs.length; ti++) {
					const tab = tabs[ti]
					const list = tab.panes || []
					for (let pi = 0; pi < list.length; pi++) {
						const pane = list[pi]
						const st = pane.agent_status || agentStatus.get(pane.seat_id)
						panes.push({
							target: `${ws.id}:${tab.id}:${pane.id}`,
							position: `${wi + 1}:${ti + 1}:${pi + 1}`,
							workspace_id: ws.id,
							workspace: ws.name,
							tab_id: tab.id,
							tab: tab.name,
							pane_id: pane.id,
							seat_id: pane.seat_id,
							program: pane.program,
							live_program: pane.live_program || pane.program,
							state: st.state || 'idle',
							status_message: st.message || '',
							cwd: pane.cwd || ws.cwd,
							unread_inbox: (paneInbox.get(pane.seat_id) || []).length,
							viewers: viewers.filter((v) => v.paneId === pane.seat_id || v.tabId === tab.id).length
						})
					}
				}
			}
			sendJson(res, 200, { panes })
			return
		}
		if (url.pathname === '/api/pane/message' && req.method === 'POST') {
			const raw = await readBody(req)
			let payload
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const deliver = String(payload.deliver || 'both') // 'pty' | 'inbox' | 'both'
			const isRemoteMsg = isRemoteMeshRequest(req)
			if (isRemoteMsg) {
				const policy = await getCachedLocalMeshPolicy()
				if (deliver !== 'inbox' && policy.panes_input === false) {
					sendMeshPolicyBlocked(res, 'panes_input')
					return
				}
				if (deliver !== 'pty' && policy.messaging_expose === false) {
					sendMeshPolicyBlocked(res, 'messaging_expose')
					return
				}
			}
			const doc = await controlBus.getEnrichedSession()
			const resolved = resolvePaneTarget(doc, payload.target || payload.seat_id)
			if (!resolved) {
				sendJson(res, 404, { error: `pane target '${payload.target || payload.seat_id}' not found` })
				return
			}
			const message = String(payload.message ?? payload.text ?? '')
			if (!message) {
				sendJson(res, 400, { error: 'message is required' })
				return
			}
			const from = payload.from ? String(payload.from) : null
			const entry = {
				id: `msg-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`,
				from,
				to: resolved.target,
				seat_id: resolved.seat_id,
				message,
				metadata: payload.metadata ?? null,
				ts: new Date().toISOString()
			}
			if (deliver === 'inbox' || deliver === 'both') {
				pushInboxMessage(resolved.seat_id, entry)
			}
			let ptyResult = null
			if (deliver === 'pty' || deliver === 'both') {
				const wireMsg = from && payload.prefix_from !== false ? `[from ${from}] ${message}` : message
				const resTell = await controlBus.dispatch(
					'session.pane.tell',
					{
						target: resolved.seat_id,
						message: wireMsg,
						from: from || 'api',
						raw: Boolean(payload.raw),
						submit: payload.submit !== false,
						expect: payload.expect,
						if_state: payload.if_state
					},
					{ meshRemote: isRemoteMsg }
				)
				ptyResult = resTell.delivered
			}
			sendJson(res, 200, {
				ok: true,
				target: resolved.target,
				position: resolved.position,
				seat_id: resolved.seat_id,
				live_program: resolved.live_program,
				message_id: entry.id,
				pty: ptyResult
			})
			return
		}
		if (url.pathname === '/api/pane/inbox' && req.method === 'GET') {
			const targetParam = url.searchParams.get('target') || url.searchParams.get('seat_id') || ''
			const clear = url.searchParams.get('clear') === '1' || url.searchParams.get('clear') === 'true'
			if (clear) {
				sendJson(res, 405, { error: 'Use DELETE /api/pane/inbox or POST /api/pane/inbox/clear to clear inbox' })
				return
			}
			const doc = await controlBus.getEnrichedSession()
			const resolved = resolvePaneTarget(doc, targetParam)
			if (!resolved) {
				sendJson(res, 404, { error: `pane target '${targetParam}' not found` })
				return
			}
			const messages = (paneInbox.get(resolved.seat_id) || []).slice()
			sendJson(res, 200, {
				target: resolved.target,
				position: resolved.position,
				seat_id: resolved.seat_id,
				messages
			})
			return
		}
		if (
			(url.pathname === '/api/pane/inbox' && req.method === 'DELETE') ||
			(url.pathname === '/api/pane/inbox/clear' && req.method === 'POST')
		) {
			const targetParam = url.searchParams.get('target') || url.searchParams.get('seat_id') || ''
			const doc = await controlBus.getEnrichedSession()
			const resolved = resolvePaneTarget(doc, targetParam)
			if (!resolved) {
				sendJson(res, 404, { error: `pane target '${targetParam}' not found` })
				return
			}
			paneInbox.delete(resolved.seat_id)
			sendJson(res, 200, { ok: true, seat_id: resolved.seat_id, cleared: true })
			return
		}
		// Zero-copy single-shot raw binary streaming upload (`POST /api/attachments/raw`)
		if (url.pathname === '/api/attachments/raw' && req.method === 'POST') {
			let cwd = url.searchParams.get('cwd') || ''
			const targetRef = url.searchParams.get('target') || url.searchParams.get('seat_id') || ''
			if (!cwd && targetRef) {
				const doc = await controlBus.getEnrichedSession()
				const resolved = resolvePaneTarget(doc, targetRef)
				if (resolved) cwd = resolved.cwd
			}
			const rawName = url.searchParams.get('name') || String(req.headers['x-file-name'] || 'file')
			let name = rawName
			try {
				name = decodeURIComponent(rawName)
			} catch {
				/* keep rawName */
			}
			const contentType =
				url.searchParams.get('content_type') ||
				String(req.headers['x-file-type'] || req.headers['content-type'] || 'application/octet-stream')
			const wantExtractZip = url.searchParams.get('extract_zip') === '1'
			if (wantExtractZip) {
				const freshPolicy = await getCachedLocalMeshPolicy({ fresh: true })
				if (freshPolicy.files_write === false) {
					sendMeshPolicyBlocked(res, 'files_write')
					return
				}
			}
			const saved = await saveAttachmentStream(req, {
				cwd,
				name,
				contentType,
				extractZip: wantExtractZip
			})
			sendJson(res, 201, saved, req)
			return
		}
		// Chunked binary streaming upload (512 KiB chunks: lossless up to 512 MiB through ANY 1m proxy!)
		if (url.pathname === '/api/attachments/upload/start' && req.method === 'POST') {
			const raw = await readBody(req, 64 * 1024)
			let payload
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const wantExtractZip = Boolean(payload.extract_zip)
			if (wantExtractZip) {
				const freshPolicy = await getCachedLocalMeshPolicy({ fresh: true })
				if (freshPolicy.files_write === false) {
					sendMeshPolicyBlocked(res, 'files_write')
					return
				}
			}
			let cwd = payload.cwd || ''
			if (!cwd && (payload.target || payload.seat_id)) {
				const doc = await controlBus.getEnrichedSession()
				const resolved = resolvePaneTarget(doc, payload.target || payload.seat_id)
				if (resolved) cwd = resolved.cwd
			}
			const directUploadChunk = reqAuth?.via === 'local' ? 2 * 1024 * 1024 : 768 * 1024
			const started = startChunkedUpload({
				cwd,
				name: payload.name,
				contentType: payload.content_type || payload.contentType || '',
				totalSize: payload.size ?? payload.total_size ?? 0,
				extractZip: wantExtractZip,
				chunkBytes: directUploadChunk
			})
			sendJson(res, 201, started)
			return
		}
		const chunkUploadMatch = url.pathname.match(/^\/api\/attachments\/upload\/([a-f0-9]{24})(?:\/(finish))?$/)
		if (chunkUploadMatch) {
			const uploadId = chunkUploadMatch[1]
			const sub = chunkUploadMatch[2] || ''
			if (!sub && req.method === 'PUT') {
				const offsetParam = url.searchParams.get('offset')
				const expectedOffset = offsetParam !== null ? Number(offsetParam) : null
				const out = await appendUploadChunkStream(uploadId, req, expectedOffset)
				sendJson(res, 200, out)
				return
			}
			if (sub === 'finish' && req.method === 'POST') {
				const explicitExtract = url.searchParams.has('extract_zip')
					? url.searchParams.get('extract_zip') === '1'
					: undefined
				const willExtract =
					explicitExtract === true || (explicitExtract === undefined && isChunkedUploadExtractZip(uploadId))
				if (willExtract) {
					const freshPolicy = await getCachedLocalMeshPolicy({ fresh: true })
					if (freshPolicy.files_write === false) {
						sendMeshPolicyBlocked(res, 'files_write')
						return
					}
				}
				const saved = await finishChunkedUploadAsync(uploadId, {
					extractZip: explicitExtract
				})
				sendJson(res, 201, saved, req)
				return
			}
			if (!sub && req.method === 'DELETE') {
				abortChunkedUpload(uploadId)
				sendJson(res, 200, { ok: true })
				return
			}
		}
		if (url.pathname === '/api/attachments' && req.method === 'POST') {
			// Legacy JSON base64 endpoint capped at 16 MiB decoded (~22 MiB JSON) to prevent RAM OOM;
			// large uploads must stream via /api/attachments/raw or /api/attachments/upload/*.
			const MAX_LEGACY_JSON_ATTACHMENT_BYTES = 16 * 1024 * 1024
			const maxBody = Math.ceil(MAX_LEGACY_JSON_ATTACHMENT_BYTES / 3) * 4 + 256 * 1024
			let raw
			try {
				raw = await readBody(req, maxBody)
			} catch (err) {
				if (err?.status === 413) {
					sendJson(res, 413, {
						error: 'JSON base64 attachment exceeds 16 MiB limit; use /api/attachments/raw or chunked uploads for larger files'
					})
					return
				}
				throw err
			}
			let payload
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			let cwd = payload.cwd
			if (!cwd && (payload.target || payload.seat_id)) {
				const doc = await controlBus.getEnrichedSession()
				const resolved = resolvePaneTarget(doc, payload.target || payload.seat_id)
				if (resolved) cwd = resolved.cwd
			}
			const saved = saveAttachment({
				cwd,
				contentType: payload.content_type || payload.contentType || '',
				dataBase64: payload.data_base64 || payload.dataBase64 || '',
				name: payload.name
			})
			sendJson(res, 201, saved)
			return
		}
		const attachMatch = url.pathname.match(/^\/api\/attachments\/([a-f0-9]{12})$/)
		if (attachMatch && (req.method === 'GET' || req.method === 'HEAD')) {
			const item = getRegisteredAttachment(attachMatch[1])
			if (!item || !fs.existsSync(item.path)) {
				sendJson(res, 404, { error: 'attachment not found' })
				return
			}
			const stat = fs.statSync(item.path)
			const total = stat.size
			const lowerMime = String(item.mime || 'application/octet-stream').split(';')[0].trim().toLowerCase()
			const isActiveMime =
				ACTIVE_ATTACHMENT_MIMES.has(lowerMime) ||
				lowerMime.endsWith('+xml') ||
				lowerMime.includes('html') ||
				lowerMime.includes('script') ||
				lowerMime === 'text/xsl'
			const safeFilename = path.basename(item.name || item.path || 'attachment').replace(/["\\\r\n]/g, '_')
			const attachmentSecurityHeaders = {
				'content-security-policy': "sandbox; default-src 'none'; img-src 'self' data:; media-src 'self'",
				'x-content-type-options': 'nosniff',
				'cache-control': 'private, no-store',
				...(isActiveMime ? { 'content-disposition': `attachment; filename="${safeFilename}"` } : {})
			}
			if (req.method === 'HEAD') {
				res.writeHead(200, {
					'content-type': item.mime,
					'content-length': total,
					'accept-ranges': 'bytes',
					...attachmentSecurityHeaders
				})
				res.end()
				return
			}
			const rangeHeader = String(req.headers.range || '')
			if (rangeHeader.startsWith('bytes=')) {
				const [sStr, eStr] = rangeHeader.slice(6).split('-')
				const start = sStr ? Math.max(0, Number(sStr)) : 0
				const end = eStr ? Math.min(total - 1, Number(eStr)) : total - 1
				if (!Number.isFinite(start) || !Number.isFinite(end) || start > end || start >= total) {
					res.writeHead(416, { 'content-range': `bytes */${total}` })
					res.end()
					return
				}
				res.writeHead(206, {
					'content-type': item.mime,
					'content-length': end - start + 1,
					'content-range': `bytes ${start}-${end}/${total}`,
					'accept-ranges': 'bytes',
					...attachmentSecurityHeaders
				})
				const stream = fs.createReadStream(item.path, { start, end, highWaterMark: 256 * 1024 })
				res.on('close', () => stream.destroy())
				stream.on('error', () => {
					if (!res.headersSent) res.writeHead(500)
					res.end()
				})
				stream.pipe(res)
				return
			}
			res.writeHead(200, {
				'content-type': item.mime,
				'content-length': total,
				'accept-ranges': 'bytes',
				...attachmentSecurityHeaders
			})
			const stream = fs.createReadStream(item.path, { highWaterMark: 256 * 1024 })
			res.on('close', () => stream.destroy())
			stream.on('error', () => {
				if (!res.headersSent) res.writeHead(500)
				res.end()
			})
			stream.pipe(res)
			return
		}
		if (url.pathname === '/api/machines' && req.method === 'GET') {
			if (!requireAuthenticatedWebUser(reqAuth, res, req)) return
			const canViewHostSecrets = isLocalHostAdminRequest(reqAuth, req)
			const [upstreamMachines, saved] = await Promise.all([
				fetchUpstreamMachines(),
				Promise.resolve(readTunnels())
			])
			const states = machineSupervisor.snapshot()
			const extra = saved.map((item) => {
				const mode = machineMode(item)
				const rt = states[item.id]
				const ident = meshLinks?.getIdentity(item.id) || item.mesh_identity || null
				const code = ident?.code || machineCodeFor(ident?.machine_id || item.id)
				return {
					id: item.id,
					code,
					name: ident?.name || machineSlug(item.label) || item.id,
					machine_id: ident?.machine_id || null,
					label: item.label,
					mode,
					ssh: item.ssh,
					tailcat: item.tailcat || (mode === 'tailcat' ? item.endpoint : undefined),
					endpoint: item.tailcat || item.endpoint,
					remote_port: item.remote_port || DEFAULT_LATTICE_PORT,
					enabled: true,
					status: rt?.status || 'reconnecting',
					tunnel_open: rt ? rt.tunnel_open : false,
					daemon_ok: rt ? rt.daemon_ok : false,
					ws_ok: rt ? rt.ws_ok !== false : true,
					latency_ms: rt?.latency_ms ?? null,
					direct: rt?.direct ?? null,
					peer_endpoint: rt?.peer_endpoint ?? null,
					derp_region: rt?.derp_region ?? null,
					derp_mode: mode === 'tailcat' ? (item.derp_mode || null) : null,
					derp_server: mode === 'tailcat' ? (item.derp_server || null) : null,
					last_error: rt?.last_error ?? null,
					retry_in_ms: rt?.retry_in_ms ?? null,
					last_seen_at: rt?.last_seen_at ?? null,
					never_auto_remove: Boolean(item.never_auto_remove),
					disconnected_since: item.disconnected_since ?? null,
					...(canViewHostSecrets ? serializeMachineMtlsFields(item) : {})
				}
			})
			// Never expose an upstream SSH entry if the same host is connected via Tailcat
			const filteredUpstream = upstreamMachines.filter(
				(item) => !isBlockedByTailcat(extra, item)
			)
			const localRt = states.local
			const selfId = localIdentity()
			sendJson(
				res,
				200,
				{
					local: {
						id: 'local',
						code: selfId.code,
						name: selfId.name,
						machine_id: selfId.machine_id,
						label: readLocalMachineLabel(),
						status: localRt?.status || 'connected',
						daemon_ok: localRt ? localRt.daemon_ok : true,
						latency_ms: localRt?.latency_ms ?? null,
						last_error: localRt?.last_error ?? null,
						last_seen_at: localRt?.last_seen_at ?? null,
						...(canViewHostSecrets ? serializeLocalMtlsFields() : {})
					},
					machines: [...filteredUpstream, ...extra]
				},
				req
			)
			return
		}
		if (url.pathname === '/api/machines' && req.method === 'POST') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			const payload = JSON.parse((await readBody(req)).toString() || '{}')
			try {
				const created = await addRemoteMachine(payload)
				sendJson(res, 201, created)
			} catch (err) {
				sendJson(res, err?.status || 400, {
					error: err instanceof Error ? err.message : 'failed to add machine'
				})
			}
			return
		}
		if (url.pathname === '/api/settings/network' && (req.method === 'GET' || req.method === 'PUT')) {
			if (!requireHostAdmin(reqAuth, res, req)) return
			let saved = readNetworkSettings()
			if (req.method === 'PUT') {
				let payload = {}
				try {
					payload = JSON.parse((await readBody(req)).toString('utf8') || '{}')
				} catch {
					sendJson(res, 400, { error: 'expected json body' })
					return
				}
				try {
					saved = writeNetworkSettings(payload)
					sweepOfflineMachinesNow(null, { force: true })
				} catch (err) {
					sendJson(res, err?.status || 500, { error: err?.message || 'failed to save network settings' })
					return
				}
			}
			sendJson(res, 200, networkSettingsView(saved))
			return
		}
		if (url.pathname === '/api/bridge' && req.method === 'GET') {
			const health = await probeLocalDaemonHealth()
			const daemonIpcMtls = detectDaemonIpcMtls()
			const encryption = buildEncryptionStatus({
				outerTransport: req.socket?.encrypted ? 'tls-1.3' : bindScope === 'loopback' ? 'local-loopback' : bindScope,
				innerMtls: Boolean(mtlsPolicy.enabled || req.socket?.encrypted),
				mtlsRequired: Boolean(mtlsPolicy.required),
				daemonIpcMtls,
				socketPqc: req.socket?.encrypted
					? inspectTlsSocketPqc(req.socket, {
							pqcRequired: mtlsPolicy.pqcRequired,
							configuredGroups: mtlsPolicy.pqcGroups
						})
					: null
			})
			sendJson(res, 200, {
				ok: health.daemon_ok,
				protocol: 'lattice.ipc/v1',
				via: daemonIpcMtls ? 'mtls-1.3' : 'direct-uds',
				encryption,
				...health
			})
			return
		}
		if (url.pathname === '/api/tls/reload' && req.method === 'POST') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			try {
				const reloaded = reloadTlsContext()
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 200, reloaded)
			} catch (err) {
				sendJson(res, 400, {
					ok: false,
					error: err instanceof Error ? err.message : 'TLS reload failed'
				})
			}
			return
		}
		if (url.pathname === '/api/tls/decode-pairing-bundle' && req.method === 'POST') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			let payload = {}
			try {
				payload = JSON.parse((await readBody(req)).toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			try {
				const decoded = decodeMtlsPairingBundle(payload.bundle, payload.passphrase || '')
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 200, { ok: true, ...decoded })
			} catch (err) {
				sendJson(res, 400, {
					ok: false,
					error: err instanceof Error ? err.message : 'failed to decode pairing bundle'
				})
			}
			return
		}
		// Tailcat Peer Registry, Single-Peer Pair Window, Revocation & Client Identity (local admin only)
		if (
			url.pathname === '/api/tailcat/peers' ||
			url.pathname === '/api/tailcat/pair' ||
			url.pathname === '/api/tailcat/allow' ||
			url.pathname === '/api/tailcat/revoke' ||
			url.pathname === '/api/tailcat/whoami'
		) {
			if (!requireHostAdmin(reqAuth, res, req)) return
			const peersPath =
				String(process.env.LATTICE_TAILCAT_PEERS_FILE || '').trim() ||
				path.join(
					process.env.XDG_CONFIG_HOME || path.join(os.homedir(), '.config'),
					'lattice',
					'tailcat',
					'peers.json'
				)
			const readPeersReg = () => {
				try {
					const st = fs.lstatSync(peersPath)
					if (st.isSymbolicLink()) throw new Error('refusing to read symlinked peers.json')
					const parsed = JSON.parse(fs.readFileSync(peersPath, 'utf8'))
					return {
						version: 1,
						mode: ['pair_once', 'allowlist', 'open_bearer'].includes(parsed?.mode) ? parsed.mode : 'pair_once',
						max_active_controllers: Number(parsed?.max_active_controllers) || 1,
						pair_window_until_unix: Number(parsed?.pair_window_until_unix) || 0,
						peers: Array.isArray(parsed?.peers) ? parsed.peers : []
					}
				} catch (err) {
					if (err?.code === 'ENOENT') {
						return {
							version: 1,
							mode: 'pair_once',
							max_active_controllers: 1,
							pair_window_until_unix: 0,
							peers: []
						}
					}
					throw err
				}
			}
			const writePeersReg = (reg) => {
				fs.mkdirSync(path.dirname(peersPath), { recursive: true, mode: 0o700 })
				try {
					if (fs.lstatSync(peersPath).isSymbolicLink()) {
						throw new Error('refusing to overwrite symlinked peers.json')
					}
				} catch (e) {
					if (e?.code !== 'ENOENT') throw e
				}
				const tmp = `${peersPath}.${process.pid}.tmp`
				fs.writeFileSync(tmp, `${JSON.stringify(reg, null, 2)}\n`, { mode: 0o600 })
				fs.renameSync(tmp, peersPath)
			}
			const normNodeKey = (raw) => {
				const s = String(raw || '').trim()
				const hex = s.startsWith('nodekey:') ? s.slice('nodekey:'.length) : s
				if (!/^[0-9a-fA-F]{64}$/.test(hex) || /^0{64}$/.test(hex)) return null
				return `nodekey:${hex.toLowerCase()}`
			}
			try {
				if (url.pathname === '/api/tailcat/whoami' && req.method === 'GET') {
					const bin = resolveLatticeCliBinary()
					const out = await new Promise((resolve, reject) => {
						execFile(
							bin,
							['tailcat', 'whoami', '--json'],
							{ timeout: 5000, maxBuffer: 64 * 1024, env: withMacOsPathEnv(process.env) },
							(err, stdout, stderr) => {
								if (err) reject(new Error(String(stderr || stdout || err.message).trim()))
								else resolve(String(stdout || '{}'))
							}
						)
					})
					sendJson(res, 200, { ok: true, ...JSON.parse(out) })
					return
				}
				if (url.pathname === '/api/tailcat/peers' && req.method === 'GET') {
					const reg = readPeersReg()
					const nowSec = Math.floor(Date.now() / 1000)
					sendJson(res, 200, {
						ok: true,
						...reg,
						pair_window_remaining_secs: Math.max(0, reg.pair_window_until_unix - nowSec)
					})
					return
				}
				if (url.pathname === '/api/tailcat/pair' && req.method === 'POST') {
					const body = JSON.parse((await readBody(req)).toString('utf8') || '{}')
					const secs = Math.max(0, Math.min(86400, Number(body.window_secs ?? 300) || 0))
					const reg = readPeersReg()
					reg.mode = body.allow_multi ? 'allowlist' : 'pair_once'
					reg.pair_window_until_unix = secs > 0 ? Math.floor(Date.now() / 1000) + secs : 0
					writePeersReg(reg)
					sendJson(res, 200, { ok: true, ...reg, pair_window_remaining_secs: secs })
					return
				}
				if (url.pathname === '/api/tailcat/allow' && req.method === 'POST') {
					const body = JSON.parse((await readBody(req)).toString('utf8') || '{}')
					const pubkey = normNodeKey(body.pubkey || body.tailcat_pubkey)
					if (!pubkey) {
						sendJson(res, 400, { error: 'invalid Tailcat pubkey (expected nodekey:<64-hex>)' })
						return
					}
					const reg = readPeersReg()
					const nowSec = Math.floor(Date.now() / 1000)
					const label = String(body.label || 'paired-ui').trim().slice(0, 64) || 'paired-ui'
					let peer = reg.peers.find((p) => p.tailcat_pubkey === pubkey)
					if (peer) {
						peer.revoked = false
						peer.label = label
						peer.last_seen_unix = nowSec
					} else {
						const activeCount = reg.peers.filter((p) => !p.revoked).length
						if (reg.mode === 'pair_once' && activeCount >= 1) {
							sendJson(res, 409, { error: 'pair_once mode allows at most 1 authorized peer; revoke the existing peer first' })
							return
						}
						peer = {
							peer_id: `peer-${pubkey.slice('nodekey:'.length, 'nodekey:'.length + 12)}`,
							label,
							tailcat_pubkey: pubkey,
							paired_at_unix: nowSec,
							last_seen_unix: nowSec,
							revoked: false
						}
						reg.peers.push(peer)
					}
					if (reg.mode === 'pair_once') reg.pair_window_until_unix = 0
					writePeersReg(reg)
					sendJson(res, 200, { ok: true, peer, ...reg })
					return
				}
				if (url.pathname === '/api/tailcat/revoke' && req.method === 'POST') {
					const body = JSON.parse((await readBody(req)).toString('utf8') || '{}')
					const sel = String(body.target || '').trim()
					if (!sel) {
						sendJson(res, 400, { error: 'target is required (peer_id, label, nodekey:..., or "all")' })
						return
					}
					const reg = readPeersReg()
					const nk = normNodeKey(sel)
					let revoked = 0
					for (const p of reg.peers) {
						if (p.revoked) continue
						if (
							sel.toLowerCase() === 'all' ||
							p.peer_id === sel ||
							String(p.label || '').toLowerCase() === sel.toLowerCase() ||
							(nk && p.tailcat_pubkey === nk)
						) {
							p.revoked = true
							revoked += 1
						}
					}
					if (sel.toLowerCase() === 'all') reg.pair_window_until_unix = 0
					writePeersReg(reg)
					sendJson(res, 200, { ok: true, revoked, ...reg })
					return
				}
			} catch (err) {
				sendJson(res, 400, { error: err instanceof Error ? err.message : 'Tailcat peer operation failed' })
				return
			}
		}
		if (url.pathname === '/api/tailcat/inspect' && req.method === 'POST') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			let payload = {}
			try {
				payload = JSON.parse((await readBody(req)).toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { ok: false, error: 'expected json body' })
				return
			}
			const rawAddr = String(payload.address || payload.tailcat || '').trim()
			const tc = cleanTailcatTarget(rawAddr.match(/(tc[A-Za-z0-9_-]+)/)?.[1] || rawAddr)
			if (!tc || !/^tc[A-Za-z0-9_-]{40,}$/.test(tc)) {
				sendJson(res, 400, { ok: false, error: 'expected a valid tc... Tailcat address' })
				return
			}
			const bin = resolveLatticeCliBinary()
			const parsed = await new Promise((resolve) => {
				execFile(
					bin,
					['tailcat', 'parse', tc],
					{ timeout: 4000, maxBuffer: 256 * 1024, env: withMacOsPathEnv(process.env) },
					(err, stdout, stderr) => {
						if (err) {
							resolve({ ok: false, error: String(stderr || stdout || err.message || 'invalid tc... address').trim() })
							return
						}
						try {
							resolve({ ok: true, data: JSON.parse(String(stdout || '{}')) })
						} catch {
							resolve({ ok: false, error: 'invalid JSON from lattice tailcat parse' })
						}
					}
				)
			})
			if (!parsed.ok) {
				sendJson(res, 400, { ok: false, error: parsed.error })
				return
			}
			const info = classifyTailcatDerpNode(parsed.data, readDerpConfigSync())
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, { ok: true, ...info })
			return
		}
		// Tailcat DERP Relay Mode & Private DERP Server Management (synced with `lattice tailcat derp`)
		if (
			url.pathname === '/api/tailcat/derp' ||
			url.pathname === '/api/tailcat/derp/test' ||
			url.pathname.startsWith('/api/tailcat/derp/servers')
		) {
			if (!requireHostAdmin(reqAuth, res, req)) return
			const derpCfgPath =
				String(process.env.LATTICE_TAILCAT_DERP_CONFIG || '').trim() ||
				path.join(
					process.env.XDG_CONFIG_HOME || path.join(os.homedir(), '.config'),
					'lattice',
					'tailcat',
					'derp-config.json'
				)
			const readDerpCfg = () => {
				try {
					const st = fs.lstatSync(derpCfgPath)
					if (st.isSymbolicLink()) throw new Error('refusing to read symlinked DERP config')
					const parsed = JSON.parse(fs.readFileSync(derpCfgPath, 'utf8'))
					return {
						version: 1,
						mode: ['public', 'private', 'hybrid', 'off'].includes(parsed?.mode) ? parsed.mode : 'public',
						active_server: parsed?.active_server || null,
						servers: Array.isArray(parsed?.servers) ? parsed.servers : []
					}
				} catch (err) {
					if (err?.code === 'ENOENT') {
						return { version: 1, mode: 'public', active_server: null, servers: [] }
					}
					throw err
				}
			}
			const writeDerpCfg = (cfg) => {
				fs.mkdirSync(path.dirname(derpCfgPath), { recursive: true, mode: 0o700 })
				try {
					if (fs.lstatSync(derpCfgPath).isSymbolicLink()) {
						throw new Error('refusing to overwrite symlinked DERP config')
					}
				} catch (e) {
					if (e?.code !== 'ENOENT') throw e
				}
				const tmp = `${derpCfgPath}.${process.pid}.tmp`
				fs.writeFileSync(tmp, `${JSON.stringify(cfg, null, 2)}\n`, { mode: 0o600 })
				fs.renameSync(tmp, derpCfgPath)
			}
			const writeManagedDerpPem = (filename, content) => {
				const targetFile = path.join(path.dirname(derpCfgPath), filename)
				fs.mkdirSync(path.dirname(targetFile), { recursive: true, mode: 0o700 })
				try {
					if (fs.lstatSync(targetFile).isSymbolicLink()) {
						throw new Error(`refusing to overwrite symlinked ${filename}`)
					}
				} catch (e) {
					if (e?.code !== 'ENOENT') throw e
				}
				const tmpFile = `${targetFile}.${process.pid}.tmp`
				fs.writeFileSync(tmpFile, `${content}\n`, { mode: 0o600 })
				fs.renameSync(tmpFile, targetFile)
				return targetFile
			}
			const isBlockedImdsOrLoopback = (val) => {
				const s = String(val || '').trim().toLowerCase().replace(/^\[|\]$/g, '')
				if (!s || s === 'none') return false
				return (
					s === 'localhost' ||
					s.endsWith('.localhost') ||
					s === 'metadata.google.internal' ||
					s.startsWith('127.') ||
					s.startsWith('0.') ||
					s.startsWith('169.254.') ||
					s.startsWith('100.100.100.') ||
					s === '::1' ||
					s === '::' ||
					s.startsWith('fe80:') ||
					s.startsWith('fd00:ec2:') ||
					s.includes('%')
				)
			}
			try {
				if (url.pathname === '/api/tailcat/derp' && req.method === 'GET') {
					res.setHeader('cache-control', 'no-store')
					sendJson(res, 200, { ok: true, ...sanitizeDerpConfigForClient(readDerpCfg()) })
					return
				}
				if (url.pathname === '/api/tailcat/derp' && req.method === 'PUT') {
					const body = JSON.parse((await readBody(req)).toString('utf8') || '{}')
					const cfg = readDerpCfg()
					if (body.mode !== undefined) {
						const m = String(body.mode).trim().toLowerCase()
						if (!['public', 'private', 'hybrid', 'off'].includes(m)) {
							sendJson(res, 400, { error: 'mode must be public, private, hybrid, or off' })
							return
						}
						if (m === 'private' && cfg.servers.length === 0) {
							sendJson(res, 400, { error: 'Add at least one private DERP server before switching to Private DERP mode' })
							return
						}
						cfg.mode = m
					}
					if (body.active_server !== undefined) {
						const act = body.active_server ? String(body.active_server).trim() : null
						if (act && !cfg.servers.some((s) => s.id === act || s.name === act)) {
							sendJson(res, 400, { error: `unknown private DERP server '${act}'` })
							return
						}
						cfg.active_server = act
					}
					writeDerpCfg(cfg)
					sendJson(res, 200, { ok: true, ...sanitizeDerpConfigForClient(cfg) })
					return
				}
				if (url.pathname === '/api/tailcat/derp/test' && req.method === 'POST') {
					const body = JSON.parse((await readBody(req)).toString('utf8') || '{}')
					const cfg = readDerpCfg()
					const saved = body.id
						? cfg.servers.find((s) => s.id === body.id || s.name === body.id) || null
						: null
					if (body.id && !saved) {
						sendJson(res, 404, { ok: false, error: `Unknown private DERP server '${body.id}'` })
						return
					}
					const validated = validateDerpAuthAndPath(body)
					let hostname = String(body.hostname || saved?.hostname || '').trim()
					let derpPort = Number(body.derp_port) || Number(saved?.derp_port) || 443
					if (!hostname && (body.derp_map_url || saved?.derp_map_url)) {
						try {
							const u = new URL(String(body.derp_map_url || saved.derp_map_url))
							hostname = u.hostname.replace(/^\[|\]$/g, '')
							if (u.port) derpPort = Number(u.port)
						} catch {
							sendJson(res, 400, { ok: false, error: 'Invalid DERP map URL' })
							return
						}
					}
					if (!hostname) {
						sendJson(res, 400, { ok: false, error: 'DERP server hostname is required to test' })
						return
					}
					if (isBlockedImdsOrLoopback(hostname)) {
						sendJson(res, 400, { ok: false, error: 'DERP server cannot target loopback, link-local, or cloud metadata addresses' })
						return
					}
					const certPin = String(body.cert_sha256 || saved?.cert_sha256 || '').trim()
					const normPin = certPin ? normalizeSha256Fingerprint(certPin) : null
					if (certPin && !normPin) {
						sendJson(res, 400, { ok: false, error: 'Invalid SHA-256 certificate pin (expected 64 hex chars)' })
						return
					}
					const result = await probeDerpServer({
						hostname,
						derp_port: derpPort,
						derp_path: validated.derpPath || saved?.derp_path || '/derp',
						auth_key: body.clear_auth_key ? null : validated.authKey || saved?.auth_key || null,
						auth_header: validated.authHeader || saved?.auth_header || null,
						cert_sha256: normPin,
						ca_pem: typeof body.ca_pem === 'string' && body.ca_pem.trim() ? body.ca_pem.trim() : null,
						ca_pem_path: saved?.ca_pem_path || null,
						client_cert_pem: validated.clientCertPem,
						client_key_pem: validated.clientKeyPem,
						client_cert_path: saved?.client_cert_path || null,
						client_key_path: saved?.client_key_path || null
					})
					res.setHeader('cache-control', 'no-store')
					sendJson(res, result.ok ? 200 : 502, result)
					return
				}
				if (url.pathname === '/api/tailcat/derp/servers' && req.method === 'POST') {
					const body = JSON.parse((await readBody(req)).toString('utf8') || '{}')
					const name = String(body.name || '').trim().slice(0, 64)
					const id =
						String(body.id || name)
							.trim()
							.toLowerCase()
							.replace(/[^a-z0-9_-]+/g, '-')
							.replace(/^-+|-+$/g, '')
							.slice(0, 48) || ''
					const hostname = String(body.hostname || '').trim() || null
					const derpMapUrl = String(body.derp_map_url || '').trim() || null
					if (!id || (!hostname && !derpMapUrl)) {
						sendJson(res, 400, { error: 'Private DERP server requires a name and either a hostname or https:// DERP map URL' })
						return
					}
					if (derpMapUrl && !derpMapUrl.startsWith('https://')) {
						sendJson(res, 400, { error: 'Private DERP map URL must use https://' })
						return
					}
					if (isBlockedImdsOrLoopback(hostname) || isBlockedImdsOrLoopback(body.ipv4) || isBlockedImdsOrLoopback(body.ipv6)) {
						sendJson(res, 400, { error: 'DERP server cannot target loopback, link-local, or cloud metadata addresses' })
						return
					}
					const validated = validateDerpAuthAndPath(body)
					const certPin = String(body.cert_sha256 || '').trim()
					const normPin = certPin ? normalizeSha256Fingerprint(certPin) : null
					if (certPin && !normPin) {
						sendJson(res, 400, { error: 'Invalid SHA-256 certificate pin (expected 64 hex chars)' })
						return
					}
					const cfg = readDerpCfg()
					const idx = cfg.servers.findIndex((s) => s.id === id)
					const prev = idx >= 0 ? cfg.servers[idx] : null
					let caPemPath = body.ca_pem_path ? String(body.ca_pem_path).trim() : prev?.ca_pem_path || null
					const rawCaPem = typeof body.ca_pem === 'string' ? body.ca_pem.trim() : ''
					if (rawCaPem) {
						if (rawCaPem.length > 65536 || !rawCaPem.includes('-----BEGIN CERTIFICATE-----')) {
							sendJson(res, 400, { error: 'CA PEM must be a valid X.509 PEM certificate (<= 64 KiB)' })
							return
						}
						caPemPath = writeManagedDerpPem(`derp-ca-${id}.pem`, rawCaPem)
					}
					let clientCertPath = body.clear_client_mtls ? null : prev?.client_cert_path || null
					let clientKeyPath = body.clear_client_mtls ? null : prev?.client_key_path || null
					if (validated.clientCertPem && validated.clientKeyPem) {
						clientCertPath = writeManagedDerpPem(`derp-client-${id}.crt`, validated.clientCertPem)
						clientKeyPath = writeManagedDerpPem(`derp-client-${id}.key`, validated.clientKeyPem)
					}
					const authKey = body.clear_auth_key ? null : validated.authKey || prev?.auth_key || null
					const authHeader = body.clear_auth_key
						? null
						: validated.authHeader || (body.auth_header === '' ? null : prev?.auth_header || null)
					const derpPath = validated.derpPath || (body.derp_path === '' ? null : prev?.derp_path || null)
					const entry = {
						id,
						name: name || id,
						...(derpMapUrl ? { derp_map_url: derpMapUrl } : {}),
						...(hostname ? { hostname } : {}),
						region_id: Math.max(1, Math.min(65535, Number(body.region_id) || 901)),
						derp_port: Math.max(1, Math.min(65535, Number(body.derp_port) || 443)),
						stun_port: Math.max(0, Math.min(65535, body.stun_port === 0 ? 0 : Number(body.stun_port) || 3478)),
						...(body.ipv4 ? { ipv4: String(body.ipv4).trim() } : {}),
						...(body.ipv6 ? { ipv6: String(body.ipv6).trim() } : {}),
						...(normPin ? { cert_sha256: normPin } : {}),
						...(caPemPath ? { ca_pem_path: caPemPath } : {}),
						...(authKey ? { auth_key: authKey } : {}),
						...(authHeader ? { auth_header: authHeader } : {}),
						...(derpPath ? { derp_path: derpPath } : {}),
						...(clientCertPath && clientKeyPath ? { client_cert_path: clientCertPath, client_key_path: clientKeyPath } : {}),
						allow_private_ip: Boolean(body.allow_private_ip)
					}
					if (idx >= 0) cfg.servers[idx] = entry
					else cfg.servers.push(entry)
					if (!cfg.active_server) cfg.active_server = id
					writeDerpCfg(cfg)
					res.setHeader('cache-control', 'no-store')
					sendJson(res, 200, {
						ok: true,
						server: sanitizeDerpServerForClient(entry),
						...sanitizeDerpConfigForClient(cfg)
					})
					return
				}
				const delMatch = url.pathname.match(/^\/api\/tailcat\/derp\/servers\/([^/]+)$/)
				if (delMatch && req.method === 'DELETE') {
					const targetId = decodeURIComponent(delMatch[1])
					const cfg = readDerpCfg()
					const removed = cfg.servers.find((s) => s.id === targetId)
					cfg.servers = cfg.servers.filter((s) => s.id !== targetId)
					if (cfg.active_server === targetId) {
						cfg.active_server = cfg.servers[0]?.id || null
					}
					if (cfg.mode === 'private' && cfg.servers.length === 0) {
						cfg.mode = 'off'
					}
					writeDerpCfg(cfg)
					// Clean up managed inline PEM files if they belonged to this deleted server
					for (const [field, expectedName] of [
						['ca_pem_path', `derp-ca-${targetId}.pem`],
						['client_cert_path', `derp-client-${targetId}.crt`],
						['client_key_path', `derp-client-${targetId}.key`]
					]) {
						if (removed?.[field] && path.basename(removed[field]) === expectedName) {
							try {
								fs.unlinkSync(removed[field])
							} catch {
								/* ignore */
							}
						}
					}
					sendJson(res, 200, { ok: true, ...sanitizeDerpConfigForClient(cfg) })
					return
				}
			} catch (err) {
				sendJson(res, 400, { error: err instanceof Error ? err.message : 'DERP config operation failed' })
				return
			}
		}
		if (url.pathname === '/api/tailcat/host' && req.method === 'GET') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			const status = await getHostTailcatStatus()
			sendJson(res, 200, status)
			return
		}
		if (url.pathname === '/api/tailcat/host/connect' && req.method === 'POST') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			try {
				const status = await establishHostTailcat({
					targetPort: mtlsListenerPort || port,
					mtlsPort: splitMtlsPort,
					regenerate: Boolean(payload.regenerate)
				})
				sendJson(res, 200, status)
			} catch (err) {
				sendJson(res, 502, {
					error: err instanceof Error ? err.message : 'Tailcat startup failed'
				})
			}
			return
		}
		if (url.pathname === '/api/tailcat/host/disconnect' && req.method === 'POST') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			const raw = await readBody(req)
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				payload = {}
			}
			const status = await disconnectHostTailcat({
				removeIdentity: Boolean(payload.removeIdentity)
			})
			sendJson(res, 200, status)
			return
		}
		if (url.pathname === '/api/events' && req.method === 'GET') {
			if (globalSseListeners.size >= 128) {
				sendJson(res, 503, { error: 'Too many concurrent SSE event streams' })
				return
			}
			const isRemoteSse = isRemoteMeshRequest(req)
			if (isRemoteSse) {
				await getCachedLocalMeshPolicy()
			}
			res.writeHead(200, {
				'content-type': 'text/event-stream; charset=utf-8',
				'cache-control': 'no-cache, no-transform',
				connection: 'keep-alive',
				'x-accel-buffering': 'no'
			})
			const writeRaw = (frame) => {
				if (!res.writableEnded) res.write(frame)
			}
			const writeSse = (ev) => {
				if (!res.writableEnded) {
					res.write(`data: ${JSON.stringify(ev)}\n\n`)
				}
			}
			const sseCanViewMtls = isLocalHostAdminRequest(reqAuth, req)
			const sseEntry = {
				write: writeSse,
				writeRaw,
				deviceId: reqAuth?.device?.id || null,
				isRemote: isRemoteSse,
				isHostAdmin: sseCanViewMtls
			}
			const fullMachinesCatalog = buildMachinesCatalogPayload()
			writeSse({
				kind: 'connected',
				boot_id: serverBootId,
				rev: controlBus.getSessionRev(),
				machines: isRemoteSse
					? { local: stripLocalMtlsFields(fullMachinesCatalog.local), machines: [] }
					: sseCanViewMtls
						? fullMachinesCatalog
						: { ...fullMachinesCatalog, local: stripLocalMtlsFields(fullMachinesCatalog.local) },
				ts: Date.now()
			})
			const unsubBus = controlBus.subscribeSse((ev) => {
				if (isRemoteSse && !isSseEventAllowedForRemote(ev, getCachedLocalMeshPolicySync())) {
					return
				}
				writeSse({ boot_id: serverBootId, ...ev })
			})
			globalSseListeners.add(sseEntry)
			const keepalive = setInterval(() => {
				if (!res.writableEnded) res.write(': ping\n\n')
			}, 20000)
			let closed = false
			let unsubRevoke = null
			const closeSse = () => {
				if (closed) return
				closed = true
				clearInterval(keepalive)
				unsubBus()
				unsubRevoke?.()
				unsubRevoke = null
				globalSseListeners.delete(sseEntry)
				if (!res.writableEnded) {
					try {
						res.end()
					} catch {
						/* ignore */
					}
				}
			}
			if (reqAuth?.via === 'device' && reqAuth.device?.id) {
				unsubRevoke = devices.onRevoke(reqAuth.device.id, closeSse)
			}
			req.on('close', closeSse)
			return
		}
		if (url.pathname === '/api/batch' && req.method === 'POST') {
			const raw = await readBody(req)
			let parsed
			try {
				parsed = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			if (findForbiddenPolicyMutationRpc(parsed, { isBatchEndpoint: true })) {
				sendJson(res, 403, policyRemoteUpdateBlockedPayload('disabled'))
				return
			}
			const ops = Array.isArray(parsed)
				? parsed
				: Array.isArray(parsed.ops)
					? parsed.ops
					: Array.isArray(parsed.commands)
						? parsed.commands
						: []
			if (ops.length > 64) {
				sendJson(res, 400, { error: 'batch exceeds maximum of 64 operations' })
				return
			}
			const isRemoteBatch = isRemoteMeshRequest(req)
			const batchCalls = collectRpcCallsFromPayload(parsed, { isBatchEndpoint: true })
			if (isRemoteBatch) {
				try {
					assertAllowedRemoteRpcPayload(parsed, { isBatchEndpoint: true })
				} catch (err) {
					sendJson(res, err?.status || 403, {
						ok: false,
						error: err instanceof Error ? err.message : 'forbidden remote rpc',
						code: err?.code || 'FORBIDDEN_PROXY_RPC'
					})
					return
				}
				const needsFresh = batchCalls.some((call) =>
					requiredMeshPolicyKeysForRpc(call.method, call.params).some((k) =>
						ALWAYS_ENFORCED_HTTP_POLICIES.has(k)
					)
				)
				const policy = await getCachedLocalMeshPolicy({ fresh: needsFresh })
				for (const call of batchCalls) {
					for (const requiredKey of requiredMeshPolicyKeysForRpc(call.method, call.params)) {
						if (requiredKey === 'unknown_rpc' || policy[requiredKey] === false) {
							sendMeshPolicyBlocked(
								res,
								requiredKey,
								requiredKey === 'unknown_rpc'
									? `Blocked by remote node Mesh RBAC policy (unknown_rpc): method '${call.method}' is not permitted for remote mesh peers.`
									: null
							)
							return
						}
					}
				}
			} else {
				const localEnforcedKeys = []
				for (const call of batchCalls) {
					if (!isLocalTargetedRpcCall(call, null, false)) continue
					for (const k of requiredMeshPolicyKeysForRpc(call.method, call.params)) {
						if (ALWAYS_ENFORCED_HTTP_POLICIES.has(k)) localEnforcedKeys.push(k)
					}
				}
				if (localEnforcedKeys.length > 0) {
					const freshPolicy = await getCachedLocalMeshPolicy({ fresh: true })
					for (const reqKey of localEnforcedKeys) {
						if (freshPolicy[reqKey] === false) {
							sendJson(res, 403, transferPolicyBlockedPayload(reqKey))
							return
						}
					}
				}
			}
			const canManageHost = isLocalHostAdminRequest(reqAuth, req)
			if (!canManageHost) {
				const blocked = ops.find((op) => isHostAdminRpc(op?.method, op?.params))
				if (blocked) {
					sendJson(res, 403, { error: `Method '${blocked.method}' requires local host or paired device authentication` })
					return
				}
			}
			const dispatchOps = isRemoteBatch
				? ops.map((op) =>
						op && typeof op === 'object'
							? { ...op, params: sanitizeRemoteRpcParams(op.method, op.params) }
							: op
					)
				: ops
			try {
				const rawBatch = await controlBus.dispatch(
					'session.batch',
					{
						ops: dispatchOps,
						stop_on_error: parsed.stop_on_error !== false
					},
					isRemoteBatch
						? { meshRemote: true, beforeOp: createRemoteRpcBeforeOp() }
						: { beforeOp: createLocalTransferBeforeOp() }
				)
				const result = sanitizeRpcResultForAuth('session.batch', { ops: dispatchOps }, rawBatch, canManageHost)
				sendJson(res, 200, result, req)
			} catch (err) {
				if (err?.status === 403) {
					sendJson(res, 403, {
						ok: false,
						error: err instanceof Error ? err.message : 'forbidden',
						...(err.policy_key ? { policy_key: err.policy_key } : {}),
						...(err.code ? { code: err.code } : {})
					})
					return
				}
				sendJson(res, 400, { error: err instanceof Error ? err.message : 'batch failed' })
			}
			return
		}
		if (url.pathname === '/api/dags' && req.method === 'GET') {
			sendJson(res, 200, { paneDags: controlBus.getDagMap(), dags: controlBus.getDags() })
			return
		}
		if (url.pathname === '/api/dag-templates' && req.method === 'GET') {
			sendJson(res, 200, { templates: controlBus.getDagTemplates() })
			return
		}
		if (url.pathname === '/api/system/metrics' && req.method === 'GET') {
			sendJson(res, 200, sampleHostMetrics())
			return
		}
		if (
			(url.pathname === '/api/device/settings' || url.pathname === '/api/preferences') &&
			(req.method === 'GET' || req.method === 'PUT')
		) {
			if (!requireHostAdmin(reqAuth, res, req)) return
			const deviceId = reqAuth?.device?.id || (reqAuth?.via === 'open' ? 'open-default' : null)
			if (!deviceId) {
				sendJson(res, 401, { error: 'Device registration required to persist settings' })
				return
			}
			if (req.method === 'GET') {
				const cur = latticeDb.getDeviceSettings(deviceId)
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 200, {
					device_id: cur.device_id,
					revision: cur.revision,
					settings: cur.settings,
					preferences: cur.settings,
					updated_at: cur.updated_at
				})
				return
			}
			const raw = await readBody(req)
			if (raw.length > 128 * 1024) {
				sendJson(res, 413, { error: 'device settings payload exceeds 128 KiB' })
				return
			}
			let payload = {}
			try {
				payload = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const incoming =
				payload?.settings && typeof payload.settings === 'object'
					? payload.settings
					: payload?.preferences && typeof payload.preferences === 'object'
						? payload.preferences
						: {}
			try {
				const saved = latticeDb.saveDeviceSettings(deviceId, incoming, {
					replace: Boolean(payload?.replace)
				})
				// Scoped strictly to this device_id so other registered browsers/users are NEVER overwritten
				emitGlobalSseEvent({
					kind: 'preferences_updated',
					device_id: deviceId,
					revision: saved.revision,
					settings: saved.settings,
					preferences: saved.settings
				})
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 200, {
					device_id: saved.device_id,
					revision: saved.revision,
					settings: saved.settings,
					preferences: saved.settings,
					updated_at: saved.updated_at
				})
			} catch (err) {
				sendJson(res, 500, { error: err instanceof Error ? err.message : 'failed to save device settings' })
			}
			return
		}
		if (url.pathname === '/api/alerts/webhook' && (req.method === 'GET' || req.method === 'PUT')) {
			if (!requireHostAdmin(reqAuth, res, req)) return
			if (req.method === 'GET') {
				const cur = alertWebhook.readConfig()
				sendJson(res, 200, {
					kind: cur.kind || 'off',
					configured: Boolean(cur.url || cur.token),
					chat_id: cur.chat_id || '',
					events: cur.events,
					include_link: cur.include_link !== false,
					last_error: cur.last_error || null,
					last_sent_at: cur.last_sent_at || null
				})
				return
			}
			let payload = {}
			try {
				payload = JSON.parse((await readBody(req)).toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const prev = alertWebhook.readConfig()
			const next = normalizeWebhookConfig({
				kind: payload.kind,
				url:
					typeof payload.url === 'string' && payload.url.trim()
						? payload.url.trim()
						: payload.clear_url
							? ''
							: prev.url || '',
				token:
					typeof payload.token === 'string' && payload.token.trim()
						? payload.token.trim()
						: payload.clear_url
							? ''
							: prev.token || '',
				chat_id: typeof payload.chat_id === 'string' ? payload.chat_id.trim() : prev.chat_id || '',
				events: payload.events && typeof payload.events === 'object' ? payload.events : prev.events,
				include_link: payload.include_link !== false,
				last_error: null,
				last_sent_at: prev.last_sent_at || null
			})
			if (next.kind !== 'off' && next.kind !== 'telegram' && next.url) {
				try {
					await assertSafeWebhookUrl(next.url, { resolveDns: false })
				} catch (err) {
					sendJson(res, 400, { error: err instanceof Error ? err.message : 'Invalid webhook URL' })
					return
				}
			}
			alertWebhook.writeConfig(next)
			sendJson(res, 200, {
				ok: true,
				kind: next.kind,
				configured: Boolean(next.url || next.token),
				chat_id: next.chat_id,
				events: next.events,
				include_link: next.include_link
			})
			return
		}
		if (url.pathname === '/api/alerts/webhook/test' && req.method === 'POST') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			try {
				const out = await alertWebhook.sendNow(
					{
						kind: 'test',
						title: 'Lattice test alert',
						text: 'Lattice test alert: webhook connected.'
					},
					{ bypassFilter: true }
				)
				sendJson(res, 200, { ok: true, sent_at: out.sent_at })
			} catch (err) {
				const msg = err instanceof Error ? err.message : String(err)
				const status = /No webhook destination/i.test(msg) ? 400 : 502
				sendJson(res, status, { error: status === 400 ? msg : `Webhook delivery failed: ${msg}` })
			}
			return
		}
		if (url.pathname === '/api/mesh' && req.method === 'GET') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			sendJson(res, 200, {
				enabled: MESH_ENABLED,
				self: localIdentity(),
				machines: meshDescribe(),
				hubs: relayEndpoint.listHubs()
			})
			return
		}
		if ((url.pathname === '/api/mesh/poll' || url.pathname === '/api/mesh/result') && req.method === 'POST') {
			// Extract a verified transport identity for relay hub ownership:
			// 1. Authorized mTLS client cert -> `cert:<fingerprint256>`
			// 2. Loopback Tailcat/SSH hub link -> `peer:<x-lattice-mesh-peer>:<remoteAddr>` (+ bound session token)
			const extractRelayCaller = (bodyPayload = null) => {
				const sock = req.socket
				const sessionToken =
					String(req.headers['x-lattice-mesh-session'] || bodyPayload?.session_token || '')
						.trim()
						.slice(0, 128) || null
				if (sock?.encrypted && sock.authorized === true) {
					try {
						const peerCert = typeof sock.getPeerCertificate === 'function' ? sock.getPeerCertificate() : null
						const fp = typeof peerCert?.fingerprint256 === 'string' ? peerCert.fingerprint256.trim() : ''
						if (fp) {
							return { owner: `cert:${fp}`, isMtls: true, peerHeader: null, sessionToken }
						}
					} catch {
						/* ignore */
					}
				}
				if (reqAuth?.via !== 'local') return null
				const peerHeader = String(req.headers['x-lattice-mesh-peer'] || '').trim().slice(0, 128)
				const remoteAddr = String(sock?.remoteAddress || 'loopback').trim()
				if (peerHeader) {
					return { owner: `peer:${peerHeader}:${remoteAddr}`, isMtls: false, peerHeader, sessionToken }
				}
				if (sessionToken) {
					return { owner: `token:${remoteAddr}`, isMtls: false, peerHeader: null, sessionToken }
				}
				return null
			}
			const preCaller = extractRelayCaller()
			if (!MESH_ENABLED || (!preCaller?.isMtls && reqAuth?.via !== 'local')) {
				sendJson(res, 403, { error: 'mesh relay is only available to a loopback hub link' })
				return
			}
			let payload = {}
			try {
				payload = JSON.parse((await readBody(req)).toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const callerInfo = extractRelayCaller(payload)
			if (!callerInfo) {
				sendJson(res, 403, {
					ok: false,
					error: 'mesh relay requires an authenticated peer identity',
					code: 'FORBIDDEN_UNAUTHENTICATED_RELAY'
				})
				return
			}
			const requireSessionToken = !callerInfo.isMtls
			if (url.pathname === '/api/mesh/result') {
				try {
					const ok = relayEndpoint.result(payload, {
						owner: callerInfo.owner,
						sessionToken: callerInfo.sessionToken,
						requireSessionToken,
						throwOnUnauthorized: true
					})
					sendJson(res, 200, { ok })
				} catch (err) {
					if (err?.status === 403) {
						sendJson(res, 403, {
							ok: false,
							error: err instanceof Error ? err.message : 'forbidden mesh result',
							code: err?.code || 'FORBIDDEN_RESULT_OWNER'
						})
						return
					}
					sendJson(res, 400, { error: err instanceof Error ? err.message : 'bad result' })
				}
				return
			}
			const claimedHubId = String(payload?.hub?.machine_id || '').trim().slice(0, 128)
			if (!callerInfo.isMtls && callerInfo.peerHeader && claimedHubId && callerInfo.peerHeader !== claimedHubId) {
				sendJson(res, 403, {
					ok: false,
					error: 'mesh poll hub.machine_id does not match peer identity',
					code: 'FORBIDDEN_HUB_IDENTITY_MISMATCH'
				})
				return
			}
			const reservedMachineIds = new Set()
			const selfMid = localIdentity()?.machine_id
			if (selfMid) reservedMachineIds.add(selfMid)
			for (const t of meshTunnelDirectory()) {
				const mid = t.identity?.machine_id
				if (mid && tunnelIsOpen(t.id)) reservedMachineIds.add(mid)
			}
			let requests
			try {
				const waitMs = Math.min(30_000, Math.max(1_000, Number(payload.timeout_ms) || 25_000))
				requests = await relayEndpoint.poll(payload, {
					timeoutMs: waitMs,
					owner: callerInfo.owner,
					sessionToken: callerInfo.sessionToken,
					requireSessionToken,
					reservedMachineIds
				})
			} catch (err) {
				if (err?.status === 403) {
					sendJson(res, 403, {
						ok: false,
						error: err instanceof Error ? err.message : 'forbidden mesh poll',
						code: err?.code || 'FORBIDDEN_HUB_TAKEOVER'
					})
					return
				}
				sendJson(res, 400, { error: err instanceof Error ? err.message : 'bad poll' })
				return
			}
			if (res.destroyed || res.writableEnded || req.socket?.destroyed) {
				relayEndpoint.requeue(payload?.hub?.machine_id, requests)
				return
			}
			const boundSessionToken = relayEndpoint.getSessionToken(claimedHubId)
			sendJson(res, 200, {
				self: localIdentity(),
				requests,
				...(boundSessionToken ? { session_token: boundSessionToken } : {})
			})
			return
		}
		if (url.pathname === '/api/rpc' && req.method === 'POST') {
			const raw = await readBody(req)
			let parsed
			try {
				parsed = JSON.parse(raw.toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const singleMethod =
				!Array.isArray(parsed) && parsed && typeof parsed.method === 'string'
					? parsed.method.trim().toLowerCase()
					: ''
			const isSinglePolicyMutation =
				!Array.isArray(parsed) && (singleMethod === 'policy.set' || singleMethod === 'policy.reset')
			// Batch / nested policy.set or policy.reset is ALWAYS blocked; single-call policy.set/reset is
			// gated by `policy_remote_update === true` AND NEVER permitted to enable `policy_remote_update`!
			if (!isSinglePolicyMutation && findForbiddenPolicyMutationRpc(parsed, { isBatchEndpoint: false })) {
				sendJson(res, 403, policyRemoteUpdateBlockedPayload('disabled'))
				return
			}
			if (isSinglePolicyMutation) {
				if (singleMethod === 'policy.set' && isAttemptingRemoteEnableOfPolicyUpdate(parsed.params)) {
					sendJson(res, 403, policyRemoteUpdateBlockedPayload('cli_only_enable'))
					return
				}
				const isRemoteCaller = isRemoteMeshRequest(req)
				const canManageLocal = isLocalHostAdminRequest(reqAuth, req)
				if (!isRemoteCaller && !canManageLocal) {
					sendJson(res, 403, { error: 'Host administrative RPCs require local host or paired device authentication' })
					return
				}
				const targetMachine = (url.searchParams.get('machine') || '').trim()
				if (
					isRemoteCaller &&
					targetMachine &&
					!LOCAL_MACHINE_ALIASES.has(targetMachine.toLowerCase())
				) {
					sendJson(res, 403, {
						ok: false,
						error: 'Remote peers cannot pivot via ?machine=',
						code: 'FORBIDDEN_REMOTE_PIVOT'
					})
					return
				}
				if (targetMachine && !LOCAL_MACHINE_ALIASES.has(targetMachine.toLowerCase())) {
					if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(targetMachine)) {
						sendJson(res, 400, { error: 'invalid machine identifier' })
						return
					}
					const matched = matchMachine(targetMachine, meshDirectory())
					if (!matched) {
						sendJson(res, 404, { error: `unknown machine: ${targetMachine}` })
						return
					}
					if (matched.kind !== 'self') {
						try {
							const cleanParams = stripCallerHints(parsed.params || {})
							const result = await meshForward(matched, singleMethod, cleanParams, {
								timeoutMs: 6000,
								allowPolicyMutation: true
							})
							sendJson(res, 200, { jsonrpc: '2.0', id: parsed.id ?? 1, result }, req)
						} catch (err) {
							const st =
								err?.status === 403 || err?.policy_key === 'policy_remote_update' || err?.code === -32003
									? 403
									: 400
							sendJson(res, st, {
								ok: false,
								code: typeof err?.code === 'string' ? err.code : st === 403 ? 'POLICY_LOCAL_CLI_ONLY' : 'RPC_ERROR',
								policy_key: err?.policy_key || (st === 403 ? 'policy_remote_update' : undefined),
								error: err instanceof Error ? err.message : 'policy update failed'
							})
						}
						return
					}
				}
				const freshLocal = await getCachedLocalMeshPolicy({ fresh: true })
				if (freshLocal.policy_remote_update !== true) {
					sendJson(res, 403, policyRemoteUpdateBlockedPayload('disabled'))
					return
				}
				try {
					const cleanParams = sanitizeRemoteRpcParams(singleMethod, parsed.params)
					const result = await controlBus.dispatch(singleMethod, cleanParams, {
						allowPolicyMutation: true,
						meshRemote: true
					})
					meshPolicyCache = null
					meshPolicyCachedAt = 0
					sendJson(res, 200, { jsonrpc: '2.0', id: parsed.id ?? 1, result }, req)
				} catch (err) {
					const st =
						err?.status === 403 || err?.policy_key === 'policy_remote_update' || err?.code === -32003
							? 403
							: 400
					sendJson(res, st, {
						ok: false,
						code: typeof err?.code === 'string' ? err.code : st === 403 ? 'POLICY_LOCAL_CLI_ONLY' : 'RPC_ERROR',
						policy_key: err?.policy_key || (st === 403 ? 'policy_remote_update' : undefined),
						error: err instanceof Error ? err.message : 'policy update failed'
					})
				}
				return
			}
			const canManageDevices = isLocalHostAdminRequest(reqAuth, req)
			const targetMachine = (url.searchParams.get('machine') || '').trim()
			if (
				isRemoteMeshRequest(req) &&
				targetMachine &&
				!LOCAL_MACHINE_ALIASES.has(targetMachine.toLowerCase())
			) {
				sendJson(res, 403, {
					ok: false,
					error: 'Remote peers cannot pivot via ?machine=',
					code: 'FORBIDDEN_REMOTE_PIVOT'
				})
				return
			}
			let remoteMatch = null
			if (targetMachine && !LOCAL_MACHINE_ALIASES.has(targetMachine.toLowerCase())) {
				if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(targetMachine)) {
					sendJson(res, 400, { error: 'invalid machine identifier' })
					return
				}
				const matched = matchMachine(targetMachine, meshDirectory())
				if (!matched) {
					sendJson(res, 404, { error: `unknown machine: ${targetMachine}` })
					return
				}
				if (matched.kind !== 'self') {
					remoteMatch = matched
					try {
						assertAllowedRemoteRpcPayload(parsed, { isBatchEndpoint: false })
					} catch (err) {
						sendJson(res, err?.status || 403, {
							ok: false,
							error: err instanceof Error ? err.message : 'forbidden remote rpc',
							code: err?.code || 'FORBIDDEN_PROXY_RPC'
						})
						return
					}
				}
			}
			// Asymmetric Inbound Remote Mesh RBAC enforcement when targeting this node from a remote peer
			// plus unconditional fresh enforcement of `files_upload` / `files_download` on local-targeted RPCs!
			const isInboundRemoteSelfRpc = !remoteMatch && isRemoteMeshRequest(req)
			const rpcCalls = !remoteMatch ? collectRpcCallsFromPayload(parsed, { isBatchEndpoint: false }) : []
			if (isInboundRemoteSelfRpc) {
				try {
					assertAllowedRemoteRpcPayload(parsed, { isBatchEndpoint: false })
				} catch (err) {
					sendJson(res, err?.status || 403, {
						ok: false,
						error: err instanceof Error ? err.message : 'forbidden remote rpc',
						code: err?.code || 'FORBIDDEN_PROXY_RPC'
					})
					return
				}
				const needsFresh = rpcCalls.some((call) =>
					requiredMeshPolicyKeysForRpc(call.method, call.params).some((k) =>
						ALWAYS_ENFORCED_HTTP_POLICIES.has(k)
					)
				)
				const policy = await getCachedLocalMeshPolicy({ fresh: needsFresh })
				for (const call of rpcCalls) {
					for (const requiredKey of requiredMeshPolicyKeysForRpc(call.method, call.params)) {
						if (requiredKey === 'unknown_rpc' || policy[requiredKey] === false) {
							sendMeshPolicyBlocked(
								res,
								requiredKey,
								requiredKey === 'unknown_rpc'
									? `Blocked by remote node Mesh RBAC policy (unknown_rpc): method '${call.method}' is not permitted for remote mesh peers.`
									: null
							)
							return
						}
					}
				}
			} else if (!remoteMatch) {
				const localEnforcedKeys = []
				for (const call of rpcCalls) {
					if (!isLocalTargetedRpcCall(call, null, false)) continue
					for (const k of requiredMeshPolicyKeysForRpc(call.method, call.params)) {
						if (ALWAYS_ENFORCED_HTTP_POLICIES.has(k)) localEnforcedKeys.push(k)
					}
				}
				if (localEnforcedKeys.length > 0) {
					const freshPolicy = await getCachedLocalMeshPolicy({ fresh: true })
					for (const reqKey of localEnforcedKeys) {
						if (freshPolicy[reqKey] === false) {
							sendJson(res, 403, transferPolicyBlockedPayload(reqKey))
							return
						}
					}
				}
			}
			const remoteDispatchOpts = isInboundRemoteSelfRpc
				? { meshRemote: true, beforeOp: createRemoteRpcBeforeOp() }
				: !remoteMatch
					? { beforeOp: createLocalTransferBeforeOp() }
					: {}
			if (Array.isArray(parsed)) {
				if (parsed.length > 64) {
					sendJson(res, 400, { error: 'JSON-RPC batch exceeds maximum of 64 operations' })
					return
				}
				if (!canManageDevices) {
					if (parsed.some((item) => isHostAdminRpc(item?.method, item?.params, { isInboundRemoteSelfRpc }))) {
						sendJson(res, 403, { error: 'Host administrative RPCs require local host or paired device authentication' })
						return
					}
				}
				const executeBatchItem = async (item) => {
					const id = item?.id ?? 1
					try {
						const dispatchParams = remoteMatch
							? { ...stripCallerHints(item?.params || {}), _machine: targetMachine }
							: isInboundRemoteSelfRpc
								? sanitizeRemoteRpcParams(item?.method, item?.params)
								: item?.params || {}
						const dispatched = await controlBus.dispatch(item?.method, dispatchParams, remoteDispatchOpts)
						const result = sanitizeRpcResultForAuth(
							item?.method,
							item?.params,
							dispatched,
							canManageDevices
						)
						return { jsonrpc: '2.0', id, result }
					} catch (err) {
						if (err?.status === 403) throw err
						return {
							jsonrpc: '2.0',
							id,
							error: {
								code: err?.code === 'VIEWER_CONFLICT' ? -32009 : -32000,
								reason: err?.code === 'VIEWER_CONFLICT' ? 'viewer_conflict' : undefined,
								viewers: err?.viewers,
								message: err instanceof Error ? err.message : 'rpc error'
							}
						}
					}
				}
				const allReadOnly =
					parsed.length > 1 &&
					parsed.every((item) => READ_ONLY_BATCH_RPC_METHODS.has(String(item?.method || '').trim().toLowerCase()))
				let out
				try {
					if (allReadOnly) {
						out = await mapWithConcurrency(parsed, 8, (item) => executeBatchItem(item))
					} else {
						out = []
						for (const item of parsed) {
							out.push(await executeBatchItem(item))
						}
					}
				} catch (err) {
					if (err?.status === 403) {
						sendJson(res, 403, {
							ok: false,
							error: err instanceof Error ? err.message : 'forbidden',
							...(err.policy_key ? { policy_key: err.policy_key } : {}),
							...(err.code ? { code: err.code } : {})
						})
						return
					}
					throw err
				}
				sendJson(res, 200, out, req)
				return
			}
			if (!canManageDevices && isHostAdminRpc(parsed.method, parsed.params, { isInboundRemoteSelfRpc })) {
				sendJson(res, 403, { error: 'Host administrative RPCs require local host or paired device authentication' })
				return
			}
			try {
				const dispatchParams = remoteMatch
					? { ...stripCallerHints(parsed.params || {}), _machine: targetMachine }
					: isInboundRemoteSelfRpc
						? sanitizeRemoteRpcParams(parsed.method, parsed.params)
						: parsed.params || {}
				const rawResult = sanitizeRpcResultForAuth(
					parsed.method,
					parsed.params,
					await controlBus.dispatch(parsed.method, dispatchParams, remoteDispatchOpts),
					canManageDevices
				)
				const result =
					parsed.method === 'session.get' && parsed.params?.include_screens !== true
						? controlBus.stripScreensForUi(rawResult)
						: rawResult
				sendJson(res, 200, { jsonrpc: '2.0', id: parsed.id ?? 1, result }, req)
			} catch (err) {
				if (err?.status === 403) {
					sendJson(res, 403, {
						ok: false,
						error: err instanceof Error ? err.message : 'forbidden',
						...(err.policy_key ? { policy_key: err.policy_key } : {}),
						...(err.code ? { code: err.code } : {})
					})
					return
				}
				const isConflict = err?.code === 'VIEWER_CONFLICT' || err?.status === 409
				sendJson(res, isConflict ? 409 : 400, {
					jsonrpc: '2.0',
					id: parsed.id ?? 1,
					error: {
						code: isConflict ? -32009 : -32000,
						reason: isConflict ? 'viewer_conflict' : undefined,
						viewers: err?.viewers,
						message: err instanceof Error ? err.message : 'rpc failed'
					}
				})
			}
			return
		}
		if (url.pathname === '/api/machines/local/status' && req.method === 'GET') {
			if (isRemoteMeshRequest(req)) {
				sendJson(res, 403, {
					ok: false,
					error: 'Local machine status is restricted to local host / authenticated Web UI sessions',
					code: 'FORBIDDEN_REMOTE_HOST_STATUS'
				})
				return
			}
			if (!requireAuthenticatedWebUser(reqAuth, res, req)) return
			const [health, hostTailcat] = await Promise.all([
				probeLocalDaemonHealth(),
				getHostTailcatStatus()
			])
			const forwardedHost = String(req.headers['x-forwarded-host'] || req.headers.host || '').trim()
			const isLoopbackHost = /^(127\.0\.0\.1|localhost|\[::1\])(?::\d+)?$/i.test(forwardedHost)
			const browserVia = isLoopbackHost || !forwardedHost
				? 'direct host (loopback)'
				: `via ${forwardedHost}`
			const daemonIpcMtls = detectDaemonIpcMtls()
			const encryption = buildEncryptionStatus({
				outerTransport: hostTailcat.connected ? 'tailcat-wireguard' : 'local-loopback',
				innerMtls: Boolean(mtlsPolicy.enabled),
				mtlsRequired: Boolean(mtlsPolicy.required),
				daemonIpcMtls,
				socketPqc: req.socket?.encrypted
					? inspectTlsSocketPqc(req.socket, {
							pqcRequired: mtlsPolicy.pqcRequired,
							configuredGroups: mtlsPolicy.pqcGroups
						})
					: null
			})
			const canViewHostSecrets = isLocalHostAdminRequest(reqAuth, req)
			const safeHostTailcat = canViewHostSecrets
				? hostTailcat
				: { connected: Boolean(hostTailcat?.connected), running: Boolean(hostTailcat?.running) }
			sendJson(
				res,
				200,
				{
					id: 'local',
					label: readLocalMachineLabel(),
					mode: hostTailcat.connected ? 'tailcat' : 'local',
					connected_via:
						canViewHostSecrets && hostTailcat.connected && hostTailcat.address
							? `Direct Lattice daemon + Tailcat (${hostTailcat.address.slice(0, 18)}…)`
							: 'Direct Lattice daemon (control.sock / pty.sock)',
					browser_via: browserVia,
					endpoint: (canViewHostSecrets ? hostTailcat.address : null) || forwardedHost || `127.0.0.1:${port}`,
					tunnel_open: health.reachable,
					host_tailcat: safeHostTailcat,
					...(canViewHostSecrets ? serializeLocalMtlsFields() : {}),
					...(canViewHostSecrets ? { encryption } : {}),
					...health
				},
				req
			)
			return
		}
		if (url.pathname === '/api/machines/local' && req.method === 'PATCH') {
			if (!requireHostAdmin(reqAuth, res, req)) return
			let payload = {}
			try {
				payload = JSON.parse((await readBody(req)).toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const hasLabel = payload.label !== undefined
			const hasMtlsMutation =
				payload.mtls !== undefined ||
				payload.mtls_required !== undefined ||
				payload.mtls_port !== undefined ||
				payload.mtls_certs !== undefined ||
				payload.mtls_clear_certs === true
			if (!hasLabel && !hasMtlsMutation) {
				sendJson(res, 400, { error: 'label is required' })
				return
			}
			let savedLabel = readLocalMachineLabel()
			if (hasLabel) {
				const newLabel = String(payload.label || '').trim().slice(0, 80)
				if (!newLabel) {
					sendJson(res, 400, { error: 'label is required' })
					return
				}
				savedLabel = writeLocalMachineLabel(newLabel)
			}
			let deferStopMtlsListener = false
			try {
				if (hasMtlsMutation) {
					if (payload.mtls === false && (mtlsPolicy.envLockedRequired || payload.mtls_required === true)) {
						sendJson(res, 403, { error: 'mTLS is required by host policy and cannot be turned off' })
						return
					}
					let requestedPort = undefined
					if (payload.mtls_port !== undefined && payload.mtls_port !== null && payload.mtls_port !== '') {
						if (!isValidMtlsPort(payload.mtls_port, port)) {
							sendJson(res, 400, {
								error: `mtls_port must be an integer between 1024 and 65535, not 22, and must not equal listen port (${port})`
							})
							return
						}
						requestedPort = Number(payload.mtls_port)
					}
					const uploadedCerts = validateMtlsCertsInput(payload.mtls_certs)
					if (uploadedCerts) {
						storePeerCertBundle(mtlsPolicy.tlsDir, 'local', uploadedCerts)
						const curLocal = readLocalMachineFile()
						writeLocalMachineFile({ ...curLocal, mtls_has_custom_certs: true })
					} else if (payload.mtls_clear_certs === true) {
						const curLocal = readLocalMachineFile()
						if (curLocal.mtls_has_custom_certs) {
							delete curLocal.mtls_has_custom_certs
							writeLocalMachineFile(curLocal)
						}
					}

					const wasEnabled = Boolean(mtlsPolicy.enabled)
					const wantEnabled =
						payload.mtls !== undefined
							? Boolean(payload.mtls)
							: payload.mtls_required === true
								? true
								: wasEnabled
					const nextRequired = !wantEnabled
						? false
						: mtlsPolicy.envLockedRequired
							? true
							: payload.mtls_required !== undefined
								? Boolean(payload.mtls_required)
								: !wasEnabled
									? true
									: Boolean(mtlsPolicy.required)
					const netPatch = {}
					if (payload.mtls !== undefined || payload.mtls_required === true) {
						netPatch.mtls_enabled = wantEnabled
					}
					if (payload.mtls !== undefined || payload.mtls_required !== undefined) {
						netPatch.mtls_required = nextRequired
					}
					if (requestedPort !== undefined) netPatch.mtls_port = requestedPort
					else if (payload.mtls_port === null || payload.mtls_port === '') netPatch.mtls_port = null

					const prevMtlsListenerPort = mtlsListenerPort
					if (wantEnabled) {
						mtlsPolicy.required = nextRequired
						await startLiveMtlsListener(requestedPort)
					} else if (mtlsPolicy.enabled || mtlsServer) {
						if (req._latticeMtlsListener === true) {
							// Request arrived ON mtlsServer: update policy/settings/discovery immediately,
							// write the 200 JSON response FIRST, and shut down mtlsServer after the response
							// finishes flushing (so the TLS client never gets UnexpectedEof!).
							if (mtlsPolicy.envLockedRequired) {
								const err = new Error('mTLS is required by host policy and cannot be turned off')
								err.status = 403
								throw err
							}
							if (mainServerIsMtls) {
								const err = new Error(
									'Cannot disable mTLS live while main web server is bound in strict mTLS mode'
								)
								err.status = 400
								throw err
							}
							mtlsPolicy.enabled = false
							mtlsPolicy.required = false
							splitMtlsPort = null
							mtlsListenerPort = null
							try {
								updateMtlsDiscoveryWebPort(defaultRuntimeDir(), null)
							} catch {
								/* non-fatal discovery update */
							}
							deferStopMtlsListener = true
						} else {
							await stopLiveMtlsListener()
						}
					} else if (uploadedCerts && activeTlsMaterial) {
						reloadTlsContext()
					}
					if (Object.keys(netPatch).length > 0) {
						writeNetworkSettings(netPatch)
					}
					// If host Tailcat is already active and the mTLS port changed (enabled/disabled/re-ported),
					// rebind Tailcat with the SAME identity so the tunnel immediately forwards to the live port.
					if (!deferStopMtlsListener && prevMtlsListenerPort !== mtlsListenerPort) {
						try {
							const tc = await getHostTailcatStatus()
							if (tc && (tc.connected || tc.status === 'connecting')) {
								void establishHostTailcat({
									targetPort: mtlsListenerPort || port,
									mtlsPort: splitMtlsPort,
									regenerate: false
								}).catch(() => {})
							}
						} catch {
							/* non-fatal Tailcat rebind */
						}
					}
					broadcastMachinesCatalogNow()
				}
			} catch (err) {
				sendJson(res, err?.status || 400, {
					error: err instanceof Error ? err.message : 'failed to update local mTLS configuration'
				})
				return
			}
			res.setHeader('cache-control', 'no-store')
			if (deferStopMtlsListener) {
				res.setHeader('connection', 'close')
				let stopped = false
				const doStop = () => {
					if (stopped) return
					stopped = true
					clearTimeout(safetyTimer)
					void stopLiveMtlsListener().catch(() => {})
				}
				const safetyTimer = setTimeout(doStop, 250)
				safetyTimer.unref?.()
				res.once('finish', () => {
					const flushTimer = setTimeout(doStop, 20)
					flushTimer.unref?.()
				})
				res.once('close', doStop)
			}
			sendJson(res, 200, {
				id: 'local',
				label: savedLabel,
				...serializeLocalMtlsFields()
			})
			return
		}
		const handleTestMtlsRoute = async (routeMachineId = null) => {
			if (!requireHostAdmin(reqAuth, res, req)) return
			let payload = {}
			try {
				payload = JSON.parse((await readBody(req)).toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { ok: false, stage: 'certs', certs_valid: false, handshake_ok: false, bridge_ok: false, error: 'expected json body' })
				return
			}
			const targetMachineId =
				routeMachineId ||
				(typeof payload.machine_id === 'string' && payload.machine_id.trim() ? payload.machine_id.trim() : null)
			const savedMachineForTest =
				targetMachineId && targetMachineId !== 'local'
					? readTunnels().find((item) => item.id === targetMachineId) || null
					: null

			const decorateTestResult = async (baseResult, probedPortHint = null) => {
				const targetObj =
					targetMachineId === 'local'
						? { id: 'local', mtls: Boolean(mtlsPolicy.enabled), mtls_required: Boolean(mtlsPolicy.enabled && mtlsPolicy.required) }
						: savedMachineForTest
				let fallbackTransport = 'local-loopback'
				if (targetMachineId === 'local') {
					try {
						const htc = await getHostTailcatStatus()
						fallbackTransport = htc?.connected ? 'tailcat-wireguard' : 'local-loopback'
					} catch {
						fallbackTransport = 'local-loopback'
					}
				} else if (savedMachineForTest) {
					fallbackTransport = machineOuterTransport(savedMachineForTest)
				}
				const required = isMtlsRequiredForMachine(targetObj)
				if (baseResult.ok) {
					if (savedMachineForTest && mtlsFallbackState.get(savedMachineForTest.id)?.active) {
						clearMtlsFallback(savedMachineForTest.id)
						const wantPort = resolveMachineRemotePort(savedMachineForTest)
						if (
							machineSupervisor?.hasActiveTunnel?.(savedMachineForTest.id) &&
							machineSupervisor.getActiveRemotePort?.(savedMachineForTest.id) !== wantPort
						) {
							void machineSupervisor.startTunnel(savedMachineForTest)
						}
					}
					return {
						...baseResult,
						primary_transport_ok: true,
						fallback_available: !required,
						fallback_active: false,
						fallback_transport: fallbackTransport
					}
				}
				if (required) {
					return {
						...baseResult,
						primary_transport_ok: false,
						fallback_available: false,
						fallback_active: false,
						fallback_transport: fallbackTransport
					}
				}
				if (savedMachineForTest && machineWantsMtls(savedMachineForTest)) {
					const { restartedTunnel } = activateMtlsFallback(
						savedMachineForTest,
						baseResult.error || 'mTLS test failed'
					)
					if (restartedTunnel) {
						const nextPort = machineSupervisor.getEffectiveLocalPort(
							savedMachineForTest.id,
							savedMachineForTest.local_port
						)
						await waitForPort(nextPort, 2500).catch(() => {})
						await new Promise((r) => setTimeout(r, 400))
					}
				}
				let primaryOk = false
				let primaryPort = null
				if (targetMachineId === 'local') {
					if (!mainServerIsMtls) primaryPort = port
				} else if (savedMachineForTest) {
					primaryPort = machineSupervisor.getEffectiveLocalPort(
						savedMachineForTest.id,
						savedMachineForTest.local_port
					)
				} else if (probedPortHint) {
					primaryPort = probedPortHint
				}
				if (primaryPort) {
					try {
						const primaryRes = await pooledHttpJson(
							new URL('/api/bridge', `http://127.0.0.1:${primaryPort}`),
							{
								method: 'GET',
								headers: { 'x-lattice-mesh-peer': localIdentity().machine_id },
								agent: httpAgent,
								timeoutMs: 2500,
								_mtlsFallbackTried: true
							}
						)
						primaryOk = Boolean(primaryRes.ok)
					} catch {
						primaryOk = false
					}
				}
				return {
					...baseResult,
					primary_transport_ok: primaryOk,
					fallback_available: true,
					fallback_active: Boolean(targetObj && isMtlsFallbackActive(targetObj)),
					fallback_transport: fallbackTransport
				}
			}

			// 1. Resolve & validate certificate material (in-memory if uploaded, otherwise saved peer or host PKI)
			const rawCa = typeof payload.ca_pem === 'string' ? payload.ca_pem : ''
			const rawCert = typeof payload.cert_pem === 'string' ? payload.cert_pem : ''
			const rawKey = typeof payload.key_pem === 'string' ? payload.key_pem : ''
			const inlineCount = [rawCa, rawCert, rawKey].filter((v) => v.trim().length > 0).length

			let material = null
			if (inlineCount > 0 && inlineCount < 3) {
				sendJson(res, 400, {
					ok: false,
					stage: 'certs',
					certs_valid: false,
					handshake_ok: false,
					bridge_ok: false,
					error: 'All three PEM files (CA certificate, client certificate, and client private key) are required to test custom certificates.'
				})
				return
			}
			if (inlineCount === 3) {
				try {
					const meta = validatePeerCertBundle({ ca_pem: rawCa, cert_pem: rawCert, key_pem: rawKey })
					material = {
						ca: Buffer.from(rawCa, 'utf8'),
						cert: Buffer.from(rawCert, 'utf8'),
						key: Buffer.from(rawKey, 'utf8'),
						caFingerprintSha256: meta.ca_fingerprint,
						certFingerprintSha256: meta.cert_fingerprint,
						certNotAfter: meta.cert_not_after,
						subjectCN: meta.cert_subject,
						usingCustomCerts: true
					}
				} catch (err) {
					res.setHeader('cache-control', 'no-store')
					sendJson(
						res,
						200,
						await decorateTestResult({
							ok: false,
							stage: 'certs',
							certs_valid: false,
							handshake_ok: false,
							bridge_ok: false,
							target: null,
							protocol: null,
							cipher: null,
							key_exchange: null,
							pqc: false,
							latency_ms: 0,
							peer_subject: null,
							peer_fingerprint: null,
							peer_not_after: null,
							client_subject: null,
							client_fingerprint: null,
							ca_fingerprint: null,
							using_custom_certs: true,
							error: err instanceof Error ? err.message : 'invalid certificate bundle'
						})
					)
					return
				}
			} else {
				try {
					if (payload.use_host_certs === true || !targetMachineId || targetMachineId === 'local') {
						const hostMat = loadTlsMaterial({ tlsDir: mtlsPolicy.tlsDir, role: 'ui' })
						material = { ...hostMat, usingCustomCerts: false }
					} else {
						material = loadPeerTlsMaterial({
							tlsDir: mtlsPolicy.tlsDir,
							machineId: targetMachineId,
							fallbackRole: 'ui'
						})
					}
				} catch (err) {
					res.setHeader('cache-control', 'no-store')
					sendJson(
						res,
						200,
						await decorateTestResult({
							ok: false,
							stage: 'certs',
							certs_valid: false,
							handshake_ok: false,
							bridge_ok: false,
							target: null,
							protocol: null,
							cipher: null,
							key_exchange: null,
							pqc: false,
							latency_ms: 0,
							peer_subject: null,
							peer_fingerprint: null,
							peer_not_after: null,
							client_subject: null,
							client_fingerprint: null,
							ca_fingerprint: null,
							using_custom_certs: false,
							error: err instanceof Error ? err.message : 'mTLS certificates not found on host'
						})
					)
					return
				}
			}

			// 2. Resolve target host, port, SAN serverName, and optional SHA-256 fingerprint pin
			let targetHost = '127.0.0.1'
			if (payload.host !== undefined && payload.host !== null && String(payload.host).trim() !== '') {
				const candidateHost = String(payload.host).trim()
				if (!isSafeTestMtlsHost(candidateHost)) {
					sendJson(res, 400, {
						ok: false,
						stage: 'connect',
						certs_valid: true,
						handshake_ok: false,
						bridge_ok: false,
						error: 'Refused unsafe or link-local/metadata target host for mTLS test'
					})
					return
				}
				targetHost = candidateHost.startsWith('[') && candidateHost.endsWith(']')
					? candidateHost.slice(1, -1)
					: candidateHost
			}

			let explicitPort = null
			if (payload.port !== undefined && payload.port !== null && payload.port !== '') {
				const n = Number(payload.port)
				if (!Number.isInteger(n) || n < 1 || n > 65535) {
					sendJson(res, 400, {
						ok: false,
						stage: 'connect',
						certs_valid: true,
						handshake_ok: false,
						bridge_ok: false,
						error: 'port must be an integer between 1 and 65535'
					})
					return
				}
				explicitPort = n
			}

			let targetPort = explicitPort
			let serverName =
				typeof payload.server_name === 'string' && payload.server_name.trim()
					? payload.server_name.trim()
					: 'localhost'
			let fingerprint =
				typeof payload.fingerprint === 'string' && payload.fingerprint.trim()
					? payload.fingerprint.trim()
					: null
			let probeBridge = payload.probe_bridge !== false

			if (targetMachineId === 'local') {
				if (!targetPort) {
					if (mtlsListenerPort && (mtlsServer?.listening || mainServerIsMtls)) {
						targetPort = mtlsListenerPort
					} else {
						const disc = readMtlsDiscovery(defaultRuntimeDir())
						if (disc?.web_mtls_port) {
							targetPort = Number(disc.web_mtls_port)
						} else if (disc?.control_tls_port) {
							targetPort = Number(disc.control_tls_port)
							probeBridge = false
						}
					}
				}
				if (!targetPort) {
					res.setHeader('cache-control', 'no-store')
					sendJson(
						res,
						200,
						await decorateTestResult({
							ok: false,
							stage: 'connect',
							certs_valid: true,
							handshake_ok: false,
							bridge_ok: false,
							target: null,
							protocol: null,
							cipher: null,
							key_exchange: null,
							pqc: false,
							latency_ms: 0,
							peer_subject: null,
							peer_fingerprint: null,
							peer_not_after: null,
							client_subject: material.subjectCN ?? null,
							client_fingerprint: material.certFingerprintSha256 ?? null,
							ca_fingerprint: material.caFingerprintSha256 ?? null,
							using_custom_certs: Boolean(material.usingCustomCerts),
							error: 'Local mTLS listener is currently off — toggle mTLS ON first (or specify a port to test).'
						})
					)
					return
				}
			} else if (targetMachineId) {
				const saved = readTunnels().find((item) => item.id === targetMachineId)
				if (!saved) {
					sendJson(res, 404, { ok: false, error: 'machine not found' })
					return
				}
				if (!targetPort) {
					targetPort = machineSupervisor.getEffectiveLocalPort(saved.id, saved.local_port)
				}
				if (!payload.server_name && saved.mtls_server_name) {
					serverName = saved.mtls_server_name
				}
				if (payload.fingerprint === undefined && saved.mtls_fingerprint) {
					fingerprint = saved.mtls_fingerprint
				}
			} else if (!targetPort) {
				res.setHeader('cache-control', 'no-store')
				sendJson(res, 200, {
					ok: false,
					stage: 'connect',
					certs_valid: true,
					handshake_ok: false,
					bridge_ok: false,
					target: null,
					protocol: null,
					cipher: null,
					key_exchange: null,
					pqc: false,
					latency_ms: 0,
					peer_subject: null,
					peer_fingerprint: null,
					peer_not_after: null,
					client_subject: material.subjectCN ?? null,
					client_fingerprint: material.certFingerprintSha256 ?? null,
					ca_fingerprint: material.caFingerprintSha256 ?? null,
					using_custom_certs: Boolean(material.usingCustomCerts),
					error: 'Certificates validated locally, but no active tunnel or target port is connected yet. Connect the computer first (or specify a reachable local mTLS port) to test the live handshake.'
				})
				return
			}

			const result = await testMtlsHandshake({
				host: targetHost,
				port: targetPort,
				serverName,
				fingerprint,
				material,
				pqcRequired: Boolean(mtlsPolicy.pqcRequired),
				probeBridge,
				timeoutMs: 5000
			})
			res.setHeader('cache-control', 'no-store')
			sendJson(res, 200, await decorateTestResult(result, targetPort))
		}
		if (url.pathname === '/api/machines/test-mtls' && req.method === 'POST') {
			await handleTestMtlsRoute(null)
			return
		}
		const machine = url.pathname.match(/^\/api\/machines\/([^/]+)(\/.*)?$/)
		if (machine && req.method === 'POST' && machine[2] === '/test-mtls') {
			await handleTestMtlsRoute(machine[1])
			return
		}
		if (machine && req.method === 'POST' && machine[2] === '/reconnect') {
			if (!requireAuthenticatedWebUser(reqAuth, res, req)) return
			try {
				if (machine[1] === 'local') {
					onHostTailcatWake()
				} else if (mtlsFallbackState.get(machine[1])?.active) {
					// Clear fallback on manual reconnect so mTLS auto-recovery is retried cleanly
					clearMtlsFallback(machine[1])
				}
				const state = await machineSupervisor.retryNow(machine[1])
				sendJson(res, 200, state)
			} catch (err) {
				sendJson(res, 404, { error: err instanceof Error ? err.message : 'machine not found' })
			}
			return
		}
		if (machine && req.method === 'GET' && machine[2] === '/status') {
			if (!requireAuthenticatedWebUser(reqAuth, res, req)) return
			const canViewHostSecrets = isLocalHostAdminRequest(reqAuth, req)
			const id = machine[1]
			const saved = readTunnels().find((item) => item.id === id)
			if (saved) {
				const mode = machineMode(saved)
				const effectivePort = machineSupervisor.getEffectiveLocalPort(saved.id, saved.local_port)
				const targetUrl = machineBaseUrl(saved, effectivePort)
				const health = await probeBridgeHealth(targetUrl, mode === 'tailcat' ? 4000 : 1500, saved)
				const tailcatAddr = saved.tailcat || saved.endpoint || null
				const usesMtls = machineUsesMtls(saved)
				const fallbackActive = isMtlsFallbackActive(saved)
				const fb = fallbackActive ? mtlsFallbackState.get(saved.id) : null
				const encryption = buildEncryptionStatus({
					outerTransport: mode === 'tailcat' ? 'tailcat-wireguard' : 'ssh-tunnel',
					innerMtls: usesMtls,
					mtlsRequired: isMtlsRequiredForMachine(saved),
					daemonIpcMtls: Boolean(health.encryption?.daemon_ipc_mtls),
					remoteEncryption: health.encryption || null,
					peerFingerprint: saved.mtls_fingerprint || null,
					fallbackActive,
					fallbackReason: fb?.reason ?? null
				})
				sendJson(
					res,
					200,
					{
						id: saved.id,
						label: saved.label,
						mode,
						ssh: saved.ssh || null,
						tailcat: mode === 'tailcat' ? tailcatAddr : null,
						endpoint: tailcatAddr,
						derp_mode: mode === 'tailcat' ? (saved.derp_mode || null) : null,
						derp_server: mode === 'tailcat' ? (saved.derp_server || null) : null,
						local_port: effectivePort || saved.local_port || null,
						remote_port: resolveMachineRemotePort(saved),
						...(canViewHostSecrets ? serializeMachineMtlsFields(saved) : {}),
						connected_via:
							mode === 'tailcat'
								? `via tailcat (${tailcatAddr})`
								: `via ssh (${saved.ssh})`,
						never_auto_remove: Boolean(saved.never_auto_remove),
						disconnected_since: saved.disconnected_since ?? null,
						tunnel_open: await portOpen(effectivePort),
						...health,
						...(canViewHostSecrets ? { encryption } : {})
					},
					req
				)
				return
			}
			sendJson(res, 404, { error: 'machine not found' })
			return
		}
		if (machine && req.method === 'PATCH' && !machine[2]) {
			if (!requireHostAdmin(reqAuth, res, req)) return
			const id = machine[1]
			let payload = {}
			try {
				payload = JSON.parse((await readBody(req)).toString('utf8') || '{}')
			} catch {
				sendJson(res, 400, { error: 'expected json body' })
				return
			}
			const list = readTunnels()
			const idx = list.findIndex((item) => item.id === id)
			if (idx === -1) {
				sendJson(res, 404, { error: 'machine not found' })
				return
			}
			const existing = list[idx]
			const updated = { ...existing }
			const prevUsesMtls = machineUsesMtls(existing)
			const prevEffectiveRemotePort = resolveMachineRemotePort(existing)

			if (payload.label !== undefined) {
				const newLabel = String(payload.label || '').trim().slice(0, 80)
				if (!newLabel) {
					sendJson(res, 400, { error: 'label is required' })
					return
				}
				updated.label = newLabel
			}
			const mode = machineMode(existing)
			let restartTunnel = false
			if (mode === 'tailcat' && (payload.tailcat !== undefined || payload.endpoint !== undefined)) {
				const tc = cleanTailcatTarget(payload.tailcat ?? payload.endpoint)
				if (!tc) {
					sendJson(res, 400, {
						error: 'Tailcat requires a valid tc... address or DNS name'
					})
					return
				}
				if (tc !== (existing.tailcat || existing.endpoint)) {
					restartTunnel = true
				}
				updated.tailcat = tc
				updated.endpoint = tc
			}
			if (mode === 'tailcat' && (payload.derp_mode !== undefined || payload.derp_server !== undefined)) {
				let derpPatch
				try {
					derpPatch = validateMachineDerpPatch(payload, existing)
				} catch (err) {
					sendJson(res, err?.status || 400, { error: err instanceof Error ? err.message : 'invalid DERP configuration' })
					return
				}
				const prevMode = existing.derp_mode || null
				const prevSrv = existing.derp_server || null
				if (derpPatch.derp_mode !== undefined) {
					if (derpPatch.derp_mode) updated.derp_mode = derpPatch.derp_mode
					else delete updated.derp_mode
				}
				if (derpPatch.derp_server !== undefined) {
					if (derpPatch.derp_server) updated.derp_server = derpPatch.derp_server
					else delete updated.derp_server
				}
				if ((updated.derp_mode || null) !== prevMode || (updated.derp_server || null) !== prevSrv) {
					restartTunnel = true
				}
			}
			if (mode === 'ssh' && payload.ssh !== undefined) {
				if (!validSsh(payload.ssh)) {
					sendJson(res, 400, { error: 'ssh target must be a valid host' })
					return
				}
				if (String(payload.ssh).trim() !== existing.ssh) {
					updated.ssh = String(payload.ssh).trim()
					restartTunnel = true
				}
			}
			if (payload.never_auto_remove !== undefined) {
				updated.never_auto_remove = Boolean(payload.never_auto_remove)
			}
			if (payload.remote_port !== undefined) {
				const nextPort = Number(payload.remote_port)
				if (!Number.isInteger(nextPort) || nextPort < 1 || nextPort > 65535) {
					sendJson(res, 400, { error: 'remote_port must be a valid TCP port (1-65535)' })
					return
				}
				if (nextPort !== (Number(existing.remote_port) || DEFAULT_LATTICE_PORT)) {
					updated.remote_port = nextPort
					restartTunnel = true
				}
			}
			let mtlsChanged = false
			let uploadedCerts = null
			try {
				const mtlsPatch = validateMachineMtlsPatch(payload, existing)
				for (const [k, v] of Object.entries(mtlsPatch)) {
					if (v === undefined) {
						if (k in updated) mtlsChanged = true
						delete updated[k]
					} else {
						if (updated[k] !== v) mtlsChanged = true
						updated[k] = v
					}
				}
				uploadedCerts = validateMtlsCertsInput(payload.mtls_certs)
				if (uploadedCerts) {
					validatePeerCertBundle(uploadedCerts)
				}
			} catch (err) {
				sendJson(res, err?.status || 400, {
					error: err instanceof Error ? err.message : 'invalid mTLS machine settings'
				})
				return
			}
			const upstream = await fetchUpstreamMachines()
			const others = [...list.filter((item) => item.id !== id), ...upstream.filter((item) => item.id !== id)]
			const conflict = findHostConflict(others, updated)
			if (conflict) {
				sendJson(res, 409, { error: conflictErrorMessage(conflict, mode) })
				return
			}
			try {
				if (uploadedCerts) {
					const meta = storePeerCertBundle(mtlsPolicy.tlsDir, id, uploadedCerts)
					updated.mtls_has_custom_certs = true
					updated.mtls_ca_fingerprint = meta.ca_fingerprint
					updated.mtls_cert_fingerprint = meta.cert_fingerprint
					updated.mtls_cert_subject = meta.cert_subject
					updated.mtls_cert_not_after = meta.cert_not_after
					mtlsChanged = true
				} else if (payload.mtls_clear_certs === true) {
					removePeerCertBundle(mtlsPolicy.tlsDir, id)
					delete updated.mtls_has_custom_certs
					delete updated.mtls_ca_fingerprint
					delete updated.mtls_cert_fingerprint
					delete updated.mtls_cert_subject
					delete updated.mtls_cert_not_after
					mtlsChanged = true
				}
			} catch (err) {
				sendJson(res, err?.status || 400, {
					error: err instanceof Error ? err.message : 'failed to update mTLS certificates'
				})
				return
			}

			if (mtlsChanged || mtlsFallbackState.get(id)?.active) {
				clearMtlsFallback(id)
			}
			const nextUsesMtls = machineUsesMtls(updated)
			const nextEffectiveRemotePort = resolveMachineRemotePort(updated)
			if (prevUsesMtls !== nextUsesMtls || prevEffectiveRemotePort !== nextEffectiveRemotePort) {
				restartTunnel = true
				mtlsChanged = true
			}
			if (mtlsChanged) {
				invalidatePeerHttpsAgents(id)
			}

			list[idx] = updated
			writeTunnels(list)
			broadcastMachinesCatalogNow()
			if (restartTunnel) {
				stopTunnel(id)
				void startTunnel(updated, others)
			} else if (mtlsChanged) {
				void machineSupervisor.probeMachine(id)
			}
			sendJson(res, 200, { ...updated, ...serializeMachineMtlsFields(updated) })
			return
		}
		if (machine && req.method === 'DELETE' && !machine[2]) {
			if (!requireHostAdmin(reqAuth, res, req)) return
			const list = readTunnels()
			const next = list.filter((item) => item.id !== machine[1])
			if (next.length !== list.length) {
				stopTunnel(machine[1])
				clearMtlsFallback(machine[1])
				invalidatePeerHttpsAgents(machine[1])
				try {
					removePeerCertBundle(mtlsPolicy.tlsDir, machine[1])
				} catch {
					/* ignore cleanup error */
				}
				writeTunnels(next)
				broadcastMachinesCatalogNow()
				sendJson(res, 200, { removed: true })
				return
			}
			sendJson(res, 404, { error: 'machine not found' })
			return
		}
		if (machine) {
			if (isRemoteMeshRequest(req)) {
				sendJson(res, 403, {
					ok: false,
					error: 'Remote mesh peers cannot proxy or pivot via /api/machines/:id/*',
					code: 'FORBIDDEN_REMOTE_PIVOT'
				})
				return
			}
			const subPath = (machine[2] || '').replace(/^\//, '')
			const normSub = normalizeRemoteProxyPath(subPath)
			if (!normSub || isBlockedRemoteProxyPath(subPath)) {
				sendJson(res, 403, { error: 'Host-only administrative route cannot be proxied remotely', code: 'FORBIDDEN_PROXY_PATH' })
				return
			}
			const normLower = normSub.replace(/\/+$/, '').toLowerCase()
			if (normLower === '/api/policy' && req.method !== 'GET' && req.method !== 'HEAD') {
				sendJson(res, 403, policyRemoteUpdateBlockedPayload('disabled'))
				return
			}
			// Inspect proxied `/api/rpc` AND `/api/batch` payloads (including nested `session.batch` ops!)
			if (req.method === 'POST' && (normLower === '/api/rpc' || normLower === '/api/batch')) {
				const rawBody = await readBody(req)
				let rpcBody = null
				try {
					rpcBody = JSON.parse(rawBody.toString('utf8') || '{}')
				} catch {
					sendJson(res, 400, { error: 'expected json body' })
					return
				}
				if (findForbiddenPolicyMutationRpc(rpcBody, { isBatchEndpoint: normLower === '/api/batch' })) {
					sendJson(res, 403, policyRemoteUpdateBlockedPayload('disabled'))
					return
				}
				try {
					assertAllowedRemoteRpcPayload(rpcBody, { isBatchEndpoint: normLower === '/api/batch' })
				} catch (err) {
					sendJson(res, err?.status || 403, {
						error: err instanceof Error ? err.message : 'forbidden remote rpc',
						code: err?.code || 'FORBIDDEN_PROXY_RPC'
					})
					return
				}
				const target = tunnelTarget(machine[1], subPath, url.search.slice(1))
				if (target) {
					proxyRequest(req, res, target, rawBody, machine[1])
					return
				}
			}
			const target = tunnelTarget(
				machine[1],
				subPath,
				url.search.slice(1)
			)
			if (target) {
				// Zero-copy streaming proxy (`body = null` -> `req.pipe(preq)` in proxyRequest)
				proxyRequest(req, res, target, null, machine[1])
				return
			}
		}
		if (url.pathname.startsWith('/api/')) {
			sendJson(res, 404, { error: `unknown api route: ${url.pathname}` })
			return
		}
	} catch (err) {
		if (err instanceof FsError) {
			if (!res.headersSent) {
				sendJson(res, err.status, { error: err.message, code: err.code, ...(err.extra || {}) })
			}
			return
		}
		if (err instanceof AttachmentError) {
			if (!res.headersSent) sendJson(res, err.status, { error: err.message, code: err.code })
			return
		}
		if (!res.headersSent) sendJson(res, 500, { error: 'ui proxy failed' })
		return
	}
	if (staticAssetHandler && staticAssetHandler.serve(req, res, url.pathname)) {
		return
	}
	if (url.pathname.startsWith('/_app/immutable/')) {
		// If a hashed immutable chunk missed staticAssetHandler because build/ was swapped on disk,
		// trigger immediate supervised restart so the next load gets fresh HTML + matching chunks.
		maybeScheduleRestartForStaleBuild('missing immutable chunk after build swap')
	}
	if (
		req.method === 'GET' &&
		(url.pathname.startsWith('/brand/') ||
			/^\/(?:favicon|apple-touch-icon|android-chrome|maskable-icon|mstile|safari-pinned-tab|og-image|twitter-card|site\.webmanifest|browserconfig\.xml)/.test(
				url.pathname
			))
	) {
		res.setHeader('cache-control', 'public, max-age=604800, stale-while-revalidate=86400')
	}
	handler(req, res, () => sendJson(res, 404, { error: 'not found' }))
}

const server = mainServerIsMtls
	? https.createServer(
			buildMtlsServerOptions({ material: activeTlsMaterial, policy: mtlsPolicy }),
			requestHandler
		)
	: http.createServer(requestHandler)
serverRef = server

server.on('connection', (socket) => {
	socket.setNoDelay(true)
})
if (mainServerIsMtls) {
	server.on('tlsClientError', () => {})
}

async function upgradeHandler(req, socket, head) {
	// Block DNS rebinding & Cross-Site WebSocket Hijacking (CSWSH) BEFORE authenticating
	if (!isAllowedRequestHost(req)) {
		socket.write('HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}
	const fetchSite = String(req.headers['sec-fetch-site'] || '').toLowerCase()
	if (fetchSite === 'cross-site' || (req.headers.origin && !isSameOriginHeader(req.headers.origin, req.headers.host))) {
		socket.write('HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}
	const url = new URL(req.url || '/', 'http://127.0.0.1')
	const auth = devices.authenticateRequest(req)
	if (!auth.authenticated) {
		socket.write('HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n')
		socket.destroy()
		return
	}
	if (url.pathname === '/ws/presence') {
		const isRemotePresence = isRemoteMeshRequest(req)
		if (isRemotePresence) {
			const policy = await getCachedLocalMeshPolicy()
			const anyPresenceExposure =
				policy.panes_view !== false ||
				policy.dags_templates !== false ||
				policy.loops_expose !== false ||
				policy.traces_evals_expose !== false ||
				policy.messaging_expose !== false
			if (!anyPresenceExposure) {
				socket.write('HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n')
				socket.destroy()
				return
			}
		}
		presence.handleUpgrade(req, socket, head, auth, { isRemote: isRemotePresence })
		scheduleStatusMonitor(150)
		return
	}
	const machine = url.pathname.match(/^\/api\/machines\/([^/]+)\/(ws(?:\/(?:raw|presence))?)$/)
	if (machine) {
		if (!isAuthenticatedWebUserRequest(auth, req)) {
			socket.write('HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n')
			socket.destroy()
			return
		}
		const target = tunnelTarget(machine[1], machine[2], url.search.slice(1))
		if (target) {
			const registerRevoke =
				auth.via === 'device' && auth.device?.id
					? (fn) => devices.onRevoke(auth.device.id, fn)
					: null
			proxyUpgrade(req, socket, head, target, machine[1], registerRevoke)
			return
		}
	}
	if (url.pathname === '/ws') {
		const isRemoteWs = isRemoteMeshRequest(req)
		if (isRemoteWs) {
			const policy = await getCachedLocalMeshPolicy()
			if (policy.panes_view === false) {
				const body = JSON.stringify(meshPolicyBlockedPayload('panes_view'))
				socket.write(
					`HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: ${Buffer.byteLength(body)}\r\nConnection: close\r\n\r\n${body}`
				)
				socket.destroy()
				return
			}
		}
		let seatId = url.searchParams.get('seat_id') || ''
		const targetParam = url.searchParams.get('target') || ''
		if (!seatId && targetParam) {
			const doc = await controlBus.getEnrichedSession()
			const resolved = resolvePaneTarget(doc, targetParam)
			seatId = resolved?.seat_id || targetParam
		}
		handleScreenStateWs(req, socket, head, {
			seatId,
			isInputAllowed: isRemoteWs ? () => getCachedLocalMeshPolicySync().panes_input !== false : null,
			isViewAllowed: isRemoteWs ? () => getCachedLocalMeshPolicySync().panes_view !== false : null,
			registerRevoke:
				auth.via === 'device' && auth.device?.id
					? (fn) => devices.onRevoke(auth.device.id, fn)
					: null
		})
		return
	}
	if (url.pathname === '/ws/raw') {
		const isRemoteWs = isRemoteMeshRequest(req)
		if (isRemoteWs) {
			const policy = await getCachedLocalMeshPolicy()
			if (policy.panes_view === false) {
				const body = JSON.stringify(meshPolicyBlockedPayload('panes_view'))
				socket.write(
					`HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: ${Buffer.byteLength(body)}\r\nConnection: close\r\n\r\n${body}`
				)
				socket.destroy()
				return
			}
		}
		let seatId = url.searchParams.get('seat_id') || ''
		const targetParam = url.searchParams.get('target') || ''
		if (!seatId && targetParam) {
			const doc = await controlBus.getEnrichedSession()
			const resolved = resolvePaneTarget(doc, targetParam)
			seatId = resolved?.seat_id || targetParam
		}
		const cols = Number(url.searchParams.get('cols') || 120)
		const rows = Number(url.searchParams.get('rows') || 36)
		const observe = url.searchParams.get('observe') === '1'
		const binary = url.searchParams.get('binary') === '1'
		handleRawPtyWs(req, socket, head, {
			seatId,
			cols,
			rows,
			observe,
			binary,
			isInputAllowed: isRemoteWs ? () => getCachedLocalMeshPolicySync().panes_input !== false : null,
			isViewAllowed: isRemoteWs ? () => getCachedLocalMeshPolicySync().panes_view !== false : null,
			detectLiveProgram: async (sid, forceScreen = false) => {
				const fast = detectLiveSeatProgramFast(sid)
				if (fast && fast.live_program && fast.live_program !== 'sh') return fast.live_program
				// Zero-socket fast path: bound idle plain shell with no alt-screen/OSC escape stays `sh` in ~0.03ms!
				if (fast && !fast.shell_busy && !forceScreen) return fast.live_program
				// Screen-assisted check (0.04ms via seatScreenPool): handles legacy seats & remote/nested harnesses!
				const lines = await readSeatScreenLines(sid).catch(() => [])
				const screenProg = detectHarnessFromScreen(lines)
				if (screenProg) return screenProg
				if (fast) return fast.live_program
				const doc = await controlBus.getEnrichedSession()
				const map = detectLiveSeatPrograms(doc)
				return map.get(sid)?.live_program || null
			},
			onHarnessChange: (sid, prog) => {
				void controlBus.notifyProgramChanged(sid, prog)
			},
			onRawOutput: (sid, text, oscList, prog) => {
				noteLivePtyActivity()
				const signals = extractOscSignalsFromRawChunk(text)
				const latestOsc7501 = oscList && oscList.length > 0 ? oscList[oscList.length - 1] : null
				if (latestOsc7501 || signals.title !== null || signals.progress !== null) {
					agentStatus.ingestRawOsc(sid, {
						osc7501: latestOsc7501,
						title: signals.title,
						progress: signals.progress,
						program: prog
					})
				}
			},
			onClientInput: (sid, data) => {
				// Ignore non-keystroke terminal chatter (SGR mouse motion/hover/wheel, FocusIn/Out, DA/CPR replies)
				// so moving the mouse between a TUI pane and the sidebar never flips status or marks panes seen.
				const raw = typeof data === 'string' ? data : ''
				if (raw) {
					const stripped = raw.replace(
						/\x1b\[(?:<(?:3[2-9]|4[0-7]|6[4-7]);\d+;\d+[Mm]|[IO]|\?[\d;]*c|[\d;]*R|\?[\d;]*\$y)/g,
						''
					)
					if (stripped.length === 0) return
				}
				noteLivePtyActivity()
				agentStatus.markSeen(sid)
			},
			registerRevoke:
				auth.via === 'device' && auth.device?.id
					? (fn) => devices.onRevoke(auth.device.id, fn)
					: null
		})
		return
	}
	socket.write('HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n')
	socket.destroy()
}

server.on('upgrade', upgradeHandler)

if (splitMtlsPort) {
	mtlsServer = https.createServer(
		buildMtlsServerOptions({ material: activeTlsMaterial, policy: mtlsPolicy }),
		(req, res) => {
			req._latticeMtlsListener = true
			return requestHandler(req, res)
		}
	)
	mtlsServer.on('connection', (socket) => {
		socket.setNoDelay(true)
	})
	mtlsServer.on('tlsClientError', () => {})
	mtlsServer.on('upgrade', (req, socket, head) => {
		req._latticeMtlsListener = true
		return upgradeHandler(req, socket, head)
	})
	mtlsServer.keepAliveTimeout = 65_000
	mtlsServer.headersTimeout = 70_000
	mtlsServer.requestTimeout = 0
}

if (!noListen) {
	machineSupervisor.startMonitor()
	wakeDetector.start()
	void restoreHostTailcatIfEnabled({
		targetPort: mtlsListenerPort || port,
		mtlsPort: splitMtlsPort
	})
	if (process.env.LATTICE_SKIP_USAGE_POLLER !== '1') {
		usageService.startBackgroundPoller({ intervalMs: 30_000, initialDelayMs: 250 })
		updatesService.startBackgroundWarmup()
	}
}

let webUdsServer = null
if (!noListen) {
	if (mtlsPolicy.required) {
		// MEDIUM-4: Skip binding plaintext web.sock when mTLS is required and unlink any stale socket
		const staleWebSocks = new Set(
			[rawWebSocketPath, webSocketPath, path.join(defaultRuntimeDir(), 'web.sock')].filter(Boolean)
		)
		for (const stalePath of staleWebSocks) {
			try {
				fs.unlinkSync(stalePath)
			} catch {
				/* ignore */
			}
		}
	} else if (process.platform === 'win32') {
		try {
			updateLocalEndpoints(defaultRuntimeDir(), { web_port: Number(port) || 0 })
		} catch {
			/* ignore */
		}
	} else if (effectiveWebSocketPath && !isUnixSocketPathTooLong(effectiveWebSocketPath)) {
		try {
			fs.mkdirSync(path.dirname(effectiveWebSocketPath), { recursive: true, mode: 0o700 })
			fs.unlinkSync(effectiveWebSocketPath)
		} catch {
			/* ignore */
		}
		webUdsServer = http.createServer((req, res) => {
			req._latticeWebSock = true
			server.emit('request', req, res)
		})
		webUdsServer.on('upgrade', (req, socket, head) => {
			req._latticeWebSock = true
			server.emit('upgrade', req, socket, head)
		})
		webUdsServer.listen(effectiveWebSocketPath, () => {
			try {
				fs.chmodSync(effectiveWebSocketPath, 0o600)
			} catch {
				/* ignore */
			}
		})
		webUdsServer.on('error', () => {})
	}
}

const shutdownAll = () => {
	if (statusMonitorTimer) {
		clearTimeout(statusMonitorTimer)
		statusMonitorTimer = null
	}
	wakeDetector.stop()
	usageService.stopBackgroundPoller()
	machineSupervisor.stopAll()
	meshLinks?.stop()
	relayEndpoint.shutdown()
	void disconnectHostTailcat({ removeIdentity: false, preserveDesired: true })
	controlBus.shutdown()
	if (mainServerIsMtls || splitMtlsPort) {
		try {
			updateMtlsDiscoveryWebPort(defaultRuntimeDir(), null)
		} catch {
			/* ignore shutdown cleanup error */
		}
	}
	try {
		webUdsServer?.close()
	} catch {
		/* ignore */
	}
	try {
		mtlsServer?.close()
	} catch {
		/* ignore */
	}
}
if (!noListen) {
	process.on('SIGINT', () => {
		shutdownAll()
		process.exit(0)
	})
	process.on('SIGTERM', () => {
		shutdownAll()
		process.exit(0)
	})
	process.on('exit', () => {
		machineSupervisor.stopAll()
	})
}

const daemon = noListen ? { started: false, skipped: true, timedOut: false } : await ensureLocalDaemon()
if (daemon.timedOut) {
	console.warn('lattice: continuing without a live daemon; RPCs will retry')
}

let prevCpuSample = null
let cachedMetrics = null
let cachedMetricsAt = 0

function readCpuTotals({ platform = process.platform } = {}) {
	if (platform === 'linux') {
		try {
			const line = fs.readFileSync('/proc/stat', 'utf8').split('\n')[0] || ''
			const parts = line.trim().split(/\s+/).slice(1).map(Number)
			if (parts.length >= 4 && !parts.some((n) => !Number.isFinite(n))) {
				const idle = (parts[3] || 0) + (parts[4] || 0)
				const total = parts.reduce((a, b) => a + b, 0)
				return { idle, total }
			}
		} catch {
			/* fall through to os.cpus() */
		}
	}
	const cpus = os.cpus()
	if (!cpus || cpus.length === 0) return null
	let idle = 0
	let total = 0
	for (const c of cpus) {
		idle += c.times.idle
		total += c.times.user + c.times.nice + c.times.sys + c.times.idle + c.times.irq
	}
	return { idle, total }
}

/**
 * Parse macOS `vm_stat` output into accurate memory usage percentage.
 * macOS `os.freemem()` excludes inactive/speculative/purgeable file-cache pages
 * and typically reports 95-99% used; `(free + inactive + speculative + purgeable) * pageSize`
 * reflects reclaimable available RAM accurately.
 */
export function parseDarwinVmStat(text, totalMemBytes = os.totalmem()) {
	if (!text || typeof text !== 'string' || !Number.isFinite(totalMemBytes) || totalMemBytes <= 0) {
		return null
	}
	const pageSizeMatch = text.match(/page size of\s+(\d+)\s+bytes/i)
	const pageSize = pageSizeMatch ? Number(pageSizeMatch[1]) : 4096
	if (!Number.isFinite(pageSize) || pageSize <= 0) return null
	const readPages = (label) => {
		const m = text.match(new RegExp(`^${label}:\\s+(\\d+)`, 'mi'))
		return m ? Number(m[1]) : null
	}
	const free = readPages('Pages free')
	const inactive = readPages('Pages inactive')
	const speculative = readPages('Pages speculative') ?? 0
	const purgeable = readPages('Pages purgeable') ?? 0
	if (free === null && inactive === null) return null
	const availBytes = ((free ?? 0) + (inactive ?? 0) + speculative + purgeable) * pageSize
	const usedBytes = Math.max(0, totalMemBytes - availBytes)
	return Math.max(0, Math.min(100, Math.round((usedBytes / totalMemBytes) * 100)))
}

/**
 * Parse POSIX `df -k` output (compatible with both BSD/macOS and GNU/Linux) into disk usage %.
 */
export function parseDfKOutput(text) {
	if (!text || typeof text !== 'string') return null
	const lines = text
		.trim()
		.split(/\r?\n/)
		.map((l) => l.trim())
		.filter(Boolean)
	if (lines.length < 2) return null
	const parts = lines[lines.length - 1].split(/\s+/)
	const pctToken = parts.find((p) => /^\d+%$/.test(p))
	if (pctToken) {
		const pct = Number(pctToken.slice(0, -1))
		if (Number.isFinite(pct)) return Math.max(0, Math.min(100, pct))
	}
	if (parts.length >= 4) {
		const used = Number(parts[2])
		const avail = Number(parts[3])
		if (Number.isFinite(used) && Number.isFinite(avail) && used + avail > 0) {
			return Math.max(0, Math.min(100, Math.round((used / (used + avail)) * 100)))
		}
	}
	return null
}

function sampleHostMetrics() {
	const now = Date.now()
	if (cachedMetrics && now - cachedMetricsAt < 2_000) return cachedMetrics

	// CPU % via delta between samples (zero subprocesses, ~0.02ms)
	let cpuPct = null
	const curCpu = readCpuTotals()
	if (curCpu && prevCpuSample && curCpu.total > prevCpuSample.total) {
		const dt = curCpu.total - prevCpuSample.total
		const di = curCpu.idle - prevCpuSample.idle
		cpuPct = Math.max(0, Math.min(100, Math.round(((dt - di) / dt) * 100)))
	} else {
		const load1 = os.loadavg()[0] || 0
		const cores = Math.max(1, os.cpus()?.length || 1)
		cpuPct = Math.max(0, Math.min(100, Math.round((load1 / cores) * 100)))
	}
	if (curCpu) prevCpuSample = curCpu

	// Memory %: Linux `/proc/meminfo` MemAvailable; macOS `vm_stat` (free+inactive+speculative+purgeable); fallback `os.freemem()`
	let memPct = null
	if (process.platform === 'linux') {
		try {
			const meminfo = fs.readFileSync('/proc/meminfo', 'utf8')
			const totalM = meminfo.match(/^MemTotal:\s+(\d+)/m)
			const availM = meminfo.match(/^MemAvailable:\s+(\d+)/m)
			if (totalM && availM) {
				const tot = Number(totalM[1])
				const avail = Number(availM[1])
				if (tot > 0) memPct = Math.max(0, Math.min(100, Math.round(((tot - avail) / tot) * 100)))
			}
		} catch {
			/* fall through to os.freemem() */
		}
	} else if (process.platform === 'darwin') {
		try {
			const vmStatOut = execFileSync('vm_stat', [], {
				timeout: 1500,
				encoding: 'utf8',
				stdio: ['ignore', 'pipe', 'ignore']
			})
			memPct = parseDarwinVmStat(vmStatOut, os.totalmem())
		} catch {
			/* fall through to os.freemem() */
		}
	}
	if (memPct === null) {
		const tot = os.totalmem()
		if (tot > 0) memPct = Math.max(0, Math.min(100, Math.round(((tot - os.freemem()) / tot) * 100)))
	}

	// Disk % via native fs.statfsSync (zero `df` fork), with POSIX `df -k` fallback
	let diskPct = null
	try {
		if (typeof fs.statfsSync === 'function') {
			const st = fs.statfsSync(os.homedir() || '/')
			if (st && st.blocks > 0) {
				const used = st.blocks - st.bfree
				const avail = used + st.bavail
				if (avail > 0) diskPct = Math.max(0, Math.min(100, Math.round((used / avail) * 100)))
			}
		}
	} catch {
		/* fall through to df -k */
	}
	if (diskPct === null) {
		try {
			const dfOut = execFileSync('df', ['-k', os.homedir() || '/'], {
				timeout: 1500,
				encoding: 'utf8',
				stdio: ['ignore', 'pipe', 'ignore']
			})
			diskPct = parseDfKOutput(dfOut)
		} catch {
			/* ignore */
		}
	}

	const ident = localIdentity()
	cachedMetrics = {
		host: ident.name || os.hostname(),
		label: ident.label,
		cpu_percent: cpuPct,
		memory_percent: memPct,
		disk_percent: diskPct,
		ts: now
	}
	cachedMetricsAt = now
	return cachedMetrics
}

if (!noListen) {
	process.on('uncaughtException', (err) => {
		console.error('[lattice-ui] uncaughtException (kept alive):', err?.stack || err)
	})
	process.on('unhandledRejection', (err) => {
		console.error('[lattice-ui] unhandledRejection (kept alive):', err)
	})

	server.keepAliveTimeout = 65_000
	server.headersTimeout = 70_000
	server.requestTimeout = 0

	server.listen(port, bindHost, () => {
		const addr = server.address()
		const actualBoundPort = typeof addr === 'object' && addr ? addr.port : port
		if (mainServerIsMtls) {
			try {
				updateMtlsDiscoveryWebPort(defaultRuntimeDir(), actualBoundPort)
			} catch (err) {
				console.warn(
					`[lattice-ui] failed to advertise web_mtls_port in mtls.json: ${err?.message || err}`
				)
			}
		}
		const scheme = mainServerIsMtls ? 'https' : 'http'
		const mtlsTag = mainServerIsMtls
			? ', mtls=1.3'
			: splitMtlsPort
				? `, mtls=127.0.0.1:${splitMtlsPort}`
				: ''
		console.log(
			`lattice ui ${scheme}://${bindHost}:${actualBoundPort} (scope=${bindScope}${mtlsTag}${effectiveWebSocketPath ? `, uds=${effectiveWebSocketPath}` : ''}${daemon.started ? ', daemon=started' : daemon.skipped ? ', daemon=systemd' : ', daemon=up'})`
		)
	})
	if (mtlsServer && splitMtlsPort) {
		mtlsServer.listen(splitMtlsPort, '127.0.0.1', () => {
			const addr = mtlsServer.address()
			const actualBoundPort = typeof addr === 'object' && addr ? addr.port : splitMtlsPort
			try {
				updateMtlsDiscoveryWebPort(defaultRuntimeDir(), actualBoundPort)
			} catch (err) {
				console.warn(
					`[lattice-ui] failed to advertise web_mtls_port in mtls.json: ${err?.message || err}`
				)
			}
			console.log(`lattice mtls tunnel listener https://127.0.0.1:${actualBoundPort} (TLSv1.3 mTLS)`)
		})
	}
}
