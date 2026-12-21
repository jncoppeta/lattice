/**
 * Shared TLS 1.3 mTLS configuration & transport helpers (`web/tls-config.mjs`).
 *
 * Implements Lattice's Two-Layer mTLS architecture:
 *   - Layer A (UI <-> Daemon IPC): TLS 1.3 mTLS over loopback (`mtls.json`) with
 *     strict fail-closed semantics when required (`LATTICE_MTLS_REQUIRED=1`,
 *     `mtls.json.required === true`, or `mtls.json.unix_sockets_enabled === false`).
 *   - Layer B (Hub <-> Remote Peers/Host): TLS 1.3 mTLS HTTPS agents, WebSocket
 *     upgrade TLS options, and optional per-peer SHA-256 certificate fingerprint
 *     + SAN pinning.
 *
 * Security invariants:
 *   - TLS 1.3 ONLY (`minVersion: 'TLSv1.3'`, `maxVersion: 'TLSv1.3'`).
 *   - Post-Quantum Hybrid KEM preference (`X25519MLKEM768:SecP384r1MLKEM1024:X25519`,
 *     strict `X25519MLKEM768:SecP384r1MLKEM1024` when `pqcRequired` is true) and
 *     256-bit Grover-resistant AEAD cipher suites only (`TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256`).
 *   - Symlink rejection via `lstatSync` on `mtls.json`, CA, cert, and key files.
 *   - Fail-closed: if mTLS is explicitly enabled/required and certs are missing,
 *     symlinked, or invalid, throws loudly instead of downgrading.
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import https from 'node:https'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import tls from 'node:tls'
import { DEFAULT_LATTICE_PORT, DEFAULT_MTLS_PORT, isValidMtlsPort } from './lattice-ports.mjs'

const HEX64_RE = /^[0-9a-f]{64}$/
const PQC_KEY_EXCHANGE_RE = /mlkem|kyber|sntrup|kem/i

/** 256-bit Grover-resistant TLS 1.3 AEAD suites only (excludes 128-bit TLS_AES_128_GCM_SHA256). */
export const PQC_TLS13_CIPHERS = 'TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256'
/** NIST FIPS 203 hybrid PQC key exchange preferred with classical X25519 interop fallback. */
export const PQC_PREFERRED_GROUPS = 'X25519MLKEM768:SecP384r1MLKEM1024:X25519'
/** Strict NIST FIPS 203 hybrid PQC key exchange only (rejects classical-only peers). */
export const PQC_STRICT_GROUPS = 'X25519MLKEM768:SecP384r1MLKEM1024'

export function defaultTlsDir(overrideDir = null) {
	const explicit = String(overrideDir || process.env.LATTICE_TLS_DIR || '').trim()
	if (explicit) return explicit
	const xdgConfig = String(process.env.XDG_CONFIG_HOME || '').trim()
	if (xdgConfig) return path.join(xdgConfig, 'lattice', 'tls')
	return path.join(process.env.HOME || os.homedir(), '.config', 'lattice', 'tls')
}

export function normalizeSha256Fingerprint(raw) {
	const s = String(raw || '')
		.trim()
		.replace(/^sha-?256:/i, '')
		.replace(/[:\s-]/g, '')
		.toLowerCase()
	if (!HEX64_RE.test(s)) return null
	return s
}

export function socketReadyEvent(sock) {
	return sock && sock.encrypted ? 'secureConnect' : 'connect'
}

function assertNoSymlinkFile(filePath, label = 'TLS file') {
	const stat = fs.lstatSync(filePath)
	if (stat.isSymbolicLink()) {
		throw new Error(`refusing to read symlinked ${label}: ${filePath}`)
	}
	if (!stat.isFile()) {
		throw new Error(`refusing to read non-regular ${label}: ${filePath}`)
	}
	return stat
}

function readFileNoSymlink(filePath, { encoding = null, label = 'TLS file' } = {}) {
	assertNoSymlinkFile(filePath, label)
	return encoding ? fs.readFileSync(filePath, encoding) : fs.readFileSync(filePath)
}

function extractSubjectCN(subjectStr) {
	const m = /^CN=(.+)$/m.exec(String(subjectStr || ''))
	return m ? m[1].trim() : null
}

function toIsoDate(dateStr) {
	const d = new Date(dateStr)
	return Number.isNaN(d.getTime()) ? String(dateStr || '') : d.toISOString()
}

function isValidPortNumber(v) {
	const n = Number(v)
	return Number.isInteger(n) && n >= 1 && n <= 65535
}

function envFlagTrue(name) {
	const v = String(process.env[name] || '').trim().toLowerCase()
	return v === '1' || v === 'true' || v === 'yes' || v === 'on'
}

function envFlagFalse(name) {
	const v = String(process.env[name] || '').trim().toLowerCase()
	return v === '0' || v === 'false' || v === 'no' || v === 'off'
}

function resolvePqcRequiredFlag({ policy = null, pqcRequired = undefined } = {}) {
	if (typeof pqcRequired === 'boolean') return pqcRequired
	if (typeof policy?.pqcRequired === 'boolean') return policy.pqcRequired
	return envFlagTrue('LATTICE_PQC_REQUIRED')
}

function parseConfiguredGroups(configuredGroups) {
	if (Array.isArray(configuredGroups)) {
		return configuredGroups.map((g) => String(g || '').trim()).filter(Boolean)
	}
	if (typeof configuredGroups === 'string' && configuredGroups.trim()) {
		return configuredGroups
			.split(':')
			.map((g) => g.trim())
			.filter(Boolean)
	}
	return []
}

/**
 * Inspect an active TLS socket for negotiated TLS version, AEAD cipher suite,
 * key exchange group, and whether post-quantum key exchange is active.
 */
export function inspectTlsSocketPqc(tlsSocket, { pqcRequired = false, configuredGroups = null } = {}) {
	if (!tlsSocket || typeof tlsSocket !== 'object') {
		return { protocol: null, cipher: null, keyExchange: null, pqc: false }
	}
	const protocol = typeof tlsSocket.getProtocol === 'function' ? tlsSocket.getProtocol() || null : null
	const cipherInfo = typeof tlsSocket.getCipher === 'function' ? tlsSocket.getCipher() || null : null
	const cipher = cipherInfo?.standardName || cipherInfo?.name || null
	const configuredList = parseConfiguredGroups(configuredGroups)
	const serverPolicyGroups =
		configuredList.length > 0
			? configuredList.join(':')
			: pqcRequired
				? PQC_STRICT_GROUPS
				: PQC_PREFERRED_GROUPS

	let eph = null
	try {
		eph = typeof tlsSocket.getEphemeralKeyInfo === 'function' ? tlsSocket.getEphemeralKeyInfo() : null
	} catch {
		eph = null
	}

	// On server sockets, Node.js cannot inspect the negotiated ephemeral key name
	// (`getEphemeralKeyInfo()` returns `null`); report policy honestly without fabricating a group.
	if (tlsSocket.isServer === true || eph === null) {
		return {
			protocol,
			cipher,
			keyExchange: null,
			pqc: pqcRequired ? true : null,
			serverPolicyGroups
		}
	}

	let keyExchange = null
	let pqc = false
	if (eph && typeof eph === 'object') {
		if (typeof eph.name === 'string' && eph.name.trim()) {
			keyExchange = eph.name.trim()
			pqc = PQC_KEY_EXCHANGE_RE.test(keyExchange)
		} else if (typeof eph.type === 'string' && eph.type.trim()) {
			keyExchange = eph.size ? `${eph.type}-${eph.size}` : eph.type.trim()
			pqc = PQC_KEY_EXCHANGE_RE.test(keyExchange)
		} else if (
			protocol === 'TLSv1.3' &&
			tlsSocket.authorized !== undefined &&
			Object.keys(eph).length === 0 &&
			!(typeof tlsSocket.isSessionReused === 'function' && tlsSocket.isSessionReused())
		) {
			// Node.js 22 + OpenSSL 3.5 returns `{}` from getEphemeralKeyInfo() on client TLS 1.3
			// sockets when a provider-backed PQC KEM (e.g. X25519MLKEM768 / SecP384r1MLKEM1024)
			// is negotiated, while all classical ECDH/DH curves populate `type`/`name`.
			// Report the sole configured PQC group if only one group was configured, otherwise 'pqc-kem-hybrid'.
			const soleConfiguredPqcGroup =
				configuredList.length === 1 && PQC_KEY_EXCHANGE_RE.test(configuredList[0])
					? configuredList[0]
					: null
			keyExchange = soleConfiguredPqcGroup || 'pqc-kem-hybrid'
			pqc = true
		}
	}

	return {
		protocol,
		cipher,
		keyExchange,
		pqc
	}
}

/**
 * Safely read `<runtimeDir>/mtls.json` with `lstatSync` symlink rejection.
 * Returns `null` when `mtls.json` does not exist.
 */
export function readMtlsDiscovery(runtimeDir) {
	if (!runtimeDir) return null
	const filePath = path.join(runtimeDir, 'mtls.json')
	let stat
	try {
		stat = fs.lstatSync(filePath)
	} catch (err) {
		if (err?.code === 'ENOENT') return null
		throw err
	}
	if (stat.isSymbolicLink()) {
		throw new Error(`refusing to read symlinked mtls discovery file: ${filePath}`)
	}
	if (!stat.isFile()) {
		throw new Error(`refusing to read non-regular mtls discovery file: ${filePath}`)
	}
	const raw = fs.readFileSync(filePath, 'utf8')
	let parsed
	try {
		parsed = JSON.parse(raw)
	} catch (err) {
		if (envFlagTrue('LATTICE_MTLS_REQUIRED') || envFlagTrue('LATTICE_MTLS')) {
			throw new Error(`invalid JSON in mtls discovery file ${filePath}: ${err.message}`)
		}
		return null
	}
	if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
		if (envFlagTrue('LATTICE_MTLS_REQUIRED') || envFlagTrue('LATTICE_MTLS')) {
			throw new Error(`invalid mtls discovery object in ${filePath}`)
		}
		return null
	}
	const controlPortRaw = parsed.control_tls_port ?? parsed.control_port
	const ptyPortRaw = parsed.pty_tls_port ?? parsed.pty_port
	return {
		...parsed,
		control_tls_port: isValidPortNumber(controlPortRaw) ? Number(controlPortRaw) : null,
		pty_tls_port: isValidPortNumber(ptyPortRaw) ? Number(ptyPortRaw) : null,
		required: Boolean(parsed.required),
		unix_sockets_enabled:
			parsed.unix_sockets_enabled === undefined ? true : Boolean(parsed.unix_sockets_enabled),
		ca_fingerprint_sha256: parsed.ca_fingerprint_sha256
			? normalizeSha256Fingerprint(parsed.ca_fingerprint_sha256) || String(parsed.ca_fingerprint_sha256).trim()
			: null,
		tls_dir: typeof parsed.tls_dir === 'string' && parsed.tls_dir.trim() ? parsed.tls_dir.trim() : null
	}
}

/**
 * Load CA, certificate, and private key with symlink rejection and X509 metadata extraction.
 * Env overrides: `LATTICE_TLS_CA`, `LATTICE_TLS_CERT`, `LATTICE_TLS_KEY`.
 * Default paths: `<tlsDir>/ca.crt`, `<tlsDir>/<role>.crt`, `<tlsDir>/<role>.key` (with `ui` -> `cli` fallback).
 */
export function loadTlsMaterial({ tlsDir = null, role = 'ui' } = {}) {
	const dir = defaultTlsDir(tlsDir)
	const envCa = String(process.env.LATTICE_TLS_CA || '').trim()
	const envCert = String(process.env.LATTICE_TLS_CERT || '').trim()
	const envKey = String(process.env.LATTICE_TLS_KEY || '').trim()

	const caPath = envCa || path.join(dir, 'ca.crt')
	let certPath = envCert || path.join(dir, `${role}.crt`)
	let keyPath = envKey || path.join(dir, `${role}.key`)
	let resolvedRole = role

	// Check primary cert/key for symlinks BEFORE fallback so symlinked files are always rejected
	if (!envCert && !envKey && role === 'ui') {
		let primaryMissing = false
		for (const [p, lbl] of [
			[certPath, 'TLS certificate'],
			[keyPath, 'TLS private key']
		]) {
			try {
				assertNoSymlinkFile(p, lbl)
			} catch (err) {
				if (err?.code === 'ENOENT') {
					primaryMissing = true
				} else {
					throw err
				}
			}
		}
		if (primaryMissing) {
			const fallbackCert = path.join(dir, 'cli.crt')
			const fallbackKey = path.join(dir, 'cli.key')
			if (fs.existsSync(fallbackCert) && fs.existsSync(fallbackKey)) {
				certPath = fallbackCert
				keyPath = fallbackKey
				resolvedRole = 'cli'
			}
		}
	}

	const ca = readFileNoSymlink(caPath, { label: 'TLS CA certificate' })
	const cert = readFileNoSymlink(certPath, { label: 'TLS certificate' })
	const key = readFileNoSymlink(keyPath, { label: 'TLS private key' })

	let caX509
	let certX509
	try {
		caX509 = new crypto.X509Certificate(ca)
	} catch (err) {
		throw new Error(`invalid TLS CA certificate at ${caPath}: ${err.message}`)
	}
	try {
		certX509 = new crypto.X509Certificate(cert)
	} catch (err) {
		throw new Error(`invalid TLS certificate at ${certPath}: ${err.message}`)
	}
	try {
		crypto.createPrivateKey(key)
	} catch (err) {
		throw new Error(`invalid TLS private key at ${keyPath}: ${err.message}`)
	}

	const caFingerprintSha256 = normalizeSha256Fingerprint(caX509.fingerprint256)
	const certFingerprintSha256 = normalizeSha256Fingerprint(certX509.fingerprint256)
	const certNotAfter = toIsoDate(certX509.validTo)
	const subjectCN = extractSubjectCN(certX509.subject)

	return {
		ca,
		cert,
		key,
		caPath,
		certPath,
		keyPath,
		tlsDir: dir,
		role: resolvedRole,
		caFingerprintSha256,
		certFingerprintSha256,
		certNotAfter,
		subjectCN
	}
}

/**
 * Resolve effective mTLS policy from env, persisted network settings, and daemon discovery.
 * Fail-closed: throws loudly when mTLS is enabled/required and TLS material is missing or invalid.
 */
export function resolveMtlsPolicy({ runtimeDir = null, networkSettings = null } = {}) {
	const daemonDiscovery = runtimeDir ? readMtlsDiscovery(runtimeDir) : null
	const netCfg = networkSettings && typeof networkSettings === 'object' ? networkSettings : {}
	const tlsDir = defaultTlsDir(netCfg.mtls_tls_dir || daemonDiscovery?.tls_dir || null)

	const envEnabled = envFlagTrue('LATTICE_MTLS')
	const envDisabled = envFlagFalse('LATTICE_MTLS')
	const envRequired = envFlagTrue('LATTICE_MTLS_REQUIRED')
	const envRequiredFalse = envFlagFalse('LATTICE_MTLS_REQUIRED')
	const envStrictWeb = envFlagTrue('LATTICE_MTLS_STRICT_WEB')
	const envPqcRequired = envFlagTrue('LATTICE_PQC_REQUIRED')

	const envLockedRequired = Boolean(envRequired || daemonDiscovery?.required === true)
	const enabled =
		envDisabled && !envLockedRequired
			? false
			: Boolean(
					envEnabled ||
						envLockedRequired ||
						netCfg.mtls_required === true ||
						netCfg.mtls_enabled === true
				)
	// Fail-shut by default whenever mTLS is ON (no silent plaintext fallback) unless
	// explicitly opted out via LATTICE_MTLS_REQUIRED=0/false/off or persisted mtls_required=false.
	let required = false
	if (enabled) {
		if (envLockedRequired) {
			required = true
		} else if (envRequiredFalse) {
			required = false
		} else if (typeof netCfg.mtls_required === 'boolean') {
			required = netCfg.mtls_required
		} else if (typeof daemonDiscovery?.required === 'boolean') {
			required = daemonDiscovery.required
		} else {
			required = true
		}
	}
	const strictWeb = Boolean(envStrictWeb || netCfg.mtls_strict_web)
	const pqcRequired = Boolean(
		envPqcRequired || netCfg.pqc_required === true || daemonDiscovery?.pqc_required === true
	)
	const pqcGroups = pqcRequired ? PQC_STRICT_GROUPS : PQC_PREFERRED_GROUPS
	const pqcCiphers = PQC_TLS13_CIPHERS

	const listenPort = Number(process.env.PORT) || Number(netCfg.listen_port) || DEFAULT_LATTICE_PORT
	let mtlsPort = listenPort + 1 <= 65535 ? listenPort + 1 : DEFAULT_MTLS_PORT
	if (isValidMtlsPort(netCfg.mtls_port, listenPort)) {
		mtlsPort = Number(netCfg.mtls_port)
	}
	if (process.env.LATTICE_MTLS_PORT && isValidMtlsPort(process.env.LATTICE_MTLS_PORT, listenPort)) {
		mtlsPort = Number(process.env.LATTICE_MTLS_PORT)
	}

	let material = null
	if (enabled) {
		// Fail closed: immediately validate CA + cert + key on disk
		material = loadTlsMaterial({ tlsDir, role: 'ui' })
	}

	return {
		enabled,
		required,
		envLockedRequired,
		strictWeb,
		pqcRequired,
		pqcGroups,
		pqcCiphers,
		mtlsPort,
		tlsDir,
		daemonDiscovery,
		material
	}
}

function makeCheckServerIdentity({ serverName = 'localhost', fingerprint = null } = {}) {
	const expectedFp = fingerprint ? normalizeSha256Fingerprint(fingerprint) : null
	if (fingerprint && !expectedFp) {
		throw new Error(`invalid TLS SHA-256 fingerprint pin: ${fingerprint}`)
	}
	return (hostname, cert) => {
		const targetHost = serverName || hostname || 'localhost'
		const sanErr = tls.checkServerIdentity(targetHost, cert)
		if (sanErr) return sanErr
		if (expectedFp) {
			let peerFp = null
			if (cert?.fingerprint256) {
				peerFp = normalizeSha256Fingerprint(cert.fingerprint256)
			} else if (cert?.raw) {
				peerFp = crypto.createHash('sha256').update(cert.raw).digest('hex')
			}
			if (!peerFp) {
				return new Error('TLS peer certificate missing fingerprint')
			}
			const a = Buffer.from(peerFp, 'hex')
			const b = Buffer.from(expectedFp, 'hex')
			if (a.length !== b.length || !crypto.timingSafeEqual(a, b)) {
				return new Error(
					`TLS peer certificate fingerprint mismatch: expected ${expectedFp}, got ${peerFp}`
				)
			}
		}
		return undefined
	}
}

/**
 * Build TLS 1.3 mTLS client options for raw `https.request({ agent: false, ...opts })`
 * (`proxyUpgrade`) and `tls.connect(...)` (`probeWebSocketUpgrade`).
 */
export function buildMtlsTlsOptions({
	tlsDir = null,
	role = 'ui',
	serverName = 'localhost',
	fingerprint = null,
	material = null,
	policy = null,
	pqcRequired = undefined
} = {}) {
	const mat = material || loadTlsMaterial({ tlsDir, role })
	const strictPqc = resolvePqcRequiredFlag({ policy, pqcRequired })
	return {
		ca: mat.ca,
		cert: mat.cert,
		key: mat.key,
		minVersion: 'TLSv1.3',
		maxVersion: 'TLSv1.3',
		ciphers: PQC_TLS13_CIPHERS,
		ecdhCurve: strictPqc ? PQC_STRICT_GROUPS : PQC_PREFERRED_GROUPS,
		rejectUnauthorized: true,
		servername: serverName || 'localhost',
		checkServerIdentity: makeCheckServerIdentity({
			serverName: serverName || 'localhost',
			fingerprint
		})
	}
}

/**
 * Build TLS 1.3 mTLS server options for `https.createServer` and `tls.createServer`.
 */
export function buildMtlsServerOptions({
	tlsDir = null,
	role = 'ui',
	material = null,
	policy = null,
	pqcRequired = undefined
} = {}) {
	const mat = material || loadTlsMaterial({ tlsDir, role })
	const strictPqc = resolvePqcRequiredFlag({ policy, pqcRequired })
	return {
		ca: mat.ca,
		cert: mat.cert,
		key: mat.key,
		requestCert: true,
		rejectUnauthorized: true,
		minVersion: 'TLSv1.3',
		maxVersion: 'TLSv1.3',
		ciphers: PQC_TLS13_CIPHERS,
		ecdhCurve: strictPqc ? PQC_STRICT_GROUPS : PQC_PREFERRED_GROUPS
	}
}

/**
 * Create a keep-alive TLS 1.3 mTLS `https.Agent` with optional per-peer SHA-256
 * certificate fingerprint pinning and SAN verification.
 */
export function createMtlsHttpsAgent({
	tlsDir = null,
	role = 'ui',
	serverName = 'localhost',
	fingerprint = null,
	material = null,
	policy = null,
	pqcRequired = undefined,
	keepAlive = true,
	keepAliveMsecs = 10_000,
	maxSockets = 64,
	maxFreeSockets = 16,
	noDelay = true
} = {}) {
	const tlsOpts = buildMtlsTlsOptions({
		tlsDir,
		role,
		serverName,
		fingerprint,
		material,
		policy,
		pqcRequired
	})
	return new https.Agent({
		keepAlive,
		keepAliveMsecs,
		maxSockets,
		maxFreeSockets,
		noDelay,
		...tlsOpts
	})
}

export function readLocalEndpoints(runtimeDir) {
	if (!runtimeDir) return null
	try {
		const raw = fs.readFileSync(path.join(runtimeDir, 'endpoints.json'), 'utf8')
		const parsed = JSON.parse(raw)
		return parsed && typeof parsed === 'object' ? parsed : null
	} catch {
		return null
	}
}

export function updateLocalEndpoints(runtimeDir, patch = {}) {
	if (!runtimeDir) return null
	const epPath = path.join(runtimeDir, 'endpoints.json')
	let cur = readLocalEndpoints(runtimeDir) || { control_port: 0, pty_port: 0, bus_port: 0, web_port: 0, pid: 0 }
	const next = { ...cur, ...patch }
	const tmpPath = path.join(runtimeDir, `.endpoints.json.tmp.${process.pid}.${Date.now()}`)
	try {
		fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 })
		fs.writeFileSync(tmpPath, `${JSON.stringify(next, null, 2)}\n`, { mode: 0o600 })
		fs.renameSync(tmpPath, epPath)
	} catch {
		try {
			fs.unlinkSync(tmpPath)
		} catch {
			/* ignore */
		}
	}
	return next
}

function connectDaemonChannel(kind, runtimeDir, opts = {}) {
	const disc = readMtlsDiscovery(runtimeDir)
	const envMtls = envFlagTrue('LATTICE_MTLS')
	const envDisabled = envFlagFalse('LATTICE_MTLS')
	const envRequired = envFlagTrue('LATTICE_MTLS_REQUIRED')

	const required = Boolean(
		opts.required ||
			envRequired ||
			disc?.required ||
			(disc && disc.unix_sockets_enabled === false)
	)
	const port = kind === 'control' ? disc?.control_tls_port : disc?.pty_tls_port
	const useMtls =
		envDisabled && !required
			? false
			: Boolean(opts.mtls || envMtls || required || (port && Number.isInteger(port) && port > 0))

	if (!useMtls) {
		if (process.platform === 'win32') {
			const ep = readLocalEndpoints(runtimeDir)
			const localPort = kind === 'control' ? ep?.control_port : ep?.pty_port
			if (!localPort || !Number.isInteger(localPort) || localPort <= 0) {
				throw new Error(
					`Windows daemon ${kind}_port missing in ${path.join(runtimeDir, 'endpoints.json')}`
				)
			}
			const sock = net.connect({ host: '127.0.0.1', port: localPort, noDelay: true })
			sock.setNoDelay?.(true)
			return sock
		}
		const sockName = kind === 'control' ? 'control.sock' : 'pty.sock'
		return net.connect(path.join(runtimeDir, sockName))
	}

	if (!port || !Number.isInteger(port) || port <= 0) {
		throw new Error(
			`mTLS is active/required for daemon ${kind} channel, but no ${kind}_tls_port is available in ${path.join(runtimeDir, 'mtls.json')} (refusing Unix socket fallback)`
		)
	}

	const tlsDir = opts.tlsDir || disc?.tls_dir || null
	const material = opts.material || loadTlsMaterial({ tlsDir, role: opts.role || 'ui' })

	// If mtls.json pins the CA fingerprint, verify our loaded CA matches before connecting (fail closed if malformed!)
	if (disc?.ca_fingerprint_sha256) {
		const expectedCa = normalizeSha256Fingerprint(disc.ca_fingerprint_sha256)
		if (!expectedCa) {
			throw new Error(`daemon mtls.json contains malformed ca_fingerprint_sha256: ${String(disc.ca_fingerprint_sha256).slice(0, 64)}`)
		}
		if (material.caFingerprintSha256 !== expectedCa) {
			throw new Error(
				`daemon mtls.json CA fingerprint mismatch: expected ${expectedCa}, loaded ${material.caFingerprintSha256}`
			)
		}
	}

	const serverName = opts.serverName || 'localhost'
	const strictPqc = resolvePqcRequiredFlag({
		policy: opts.policy || null,
		pqcRequired:
			typeof opts.pqcRequired === 'boolean'
				? opts.pqcRequired
				: disc?.pqc_required === true
					? true
					: undefined
	})
	const sock = tls.connect({
		host: '127.0.0.1',
		port,
		noDelay: true,
		ca: material.ca,
		cert: material.cert,
		key: material.key,
		servername: serverName,
		minVersion: 'TLSv1.3',
		maxVersion: 'TLSv1.3',
		ciphers: PQC_TLS13_CIPHERS,
		ecdhCurve: strictPqc ? PQC_STRICT_GROUPS : PQC_PREFERRED_GROUPS,
		rejectUnauthorized: true,
		checkServerIdentity: makeCheckServerIdentity({
			serverName,
			fingerprint: opts.fingerprint || null
		})
	})
	sock.setNoDelay?.(true)
	return sock
}

/**
 * Connect to local `lattice daemon` control channel (`mtls.json.control_tls_port`
 * over TLS 1.3 mTLS when enabled/required, otherwise `<runtimeDir>/control.sock`).
 * Callers must wait for `socketReadyEvent(sock)` (`'secureConnect'` for TLS, `'connect'` for UDS).
 */
export function connectDaemonControl(runtimeDir, opts = {}) {
	return connectDaemonChannel('control', runtimeDir, opts)
}

/**
 * Connect to local `lattice daemon` PTY channel (`mtls.json.pty_tls_port`
 * over TLS 1.3 mTLS when enabled/required, otherwise `<runtimeDir>/pty.sock`).
 * Callers must wait for `socketReadyEvent(sock)` (`'secureConnect'` for TLS, `'connect'` for UDS).
 */
export function connectDaemonPty(runtimeDir, opts = {}) {
	return connectDaemonChannel('pty', runtimeDir, opts)
}

const MAX_PEM_BYTES = 128 * 1024
const MACHINE_ID_RE = /^[A-Za-z0-9_-]{1,64}$/

function badCertError(message) {
	const err = new Error(message)
	err.status = 400
	return err
}

function normalizePemInput(raw, label) {
	if (raw === null || raw === undefined) {
		throw badCertError(`missing ${label} PEM`)
	}
	const str = Buffer.isBuffer(raw) ? raw.toString('utf8') : String(raw)
	if (!str.trim()) {
		throw badCertError(`missing ${label} PEM`)
	}
	if (str.includes('\0')) {
		throw badCertError(`${label} PEM contains null bytes`)
	}
	if (Buffer.byteLength(str, 'utf8') > MAX_PEM_BYTES) {
		throw badCertError(`${label} PEM exceeds maximum size of 128 KiB`)
	}
	return str
}

function assertValidMachineId(machineId) {
	const id = String(machineId || '').trim()
	if (!MACHINE_ID_RE.test(id)) {
		throw badCertError('invalid machineId (must match /^[A-Za-z0-9_-]{1,64}$/)')
	}
	return id
}

function assertNoSymlinkDir(dirPath, label = 'TLS directory') {
	let stat
	try {
		stat = fs.lstatSync(dirPath)
	} catch (err) {
		if (err?.code === 'ENOENT') return null
		throw err
	}
	if (stat.isSymbolicLink()) {
		throw new Error(`refusing to use symlinked ${label}: ${dirPath}`)
	}
	if (!stat.isDirectory()) {
		throw new Error(`refusing to use non-directory ${label}: ${dirPath}`)
	}
	return stat
}

function ensureSecureDir(dirPath, label = 'TLS directory') {
	assertNoSymlinkDir(dirPath, label)
	fs.mkdirSync(dirPath, { recursive: true, mode: 0o700 })
	assertNoSymlinkDir(dirPath, label)
	try {
		fs.chmodSync(dirPath, 0o700)
	} catch {
		/* ignore chmod failure on unsupported fs */
	}
}

function writeFileAtomicNoSymlink(destPath, content, mode, label = 'TLS file') {
	try {
		const existing = fs.lstatSync(destPath)
		if (existing.isSymbolicLink()) {
			throw new Error(`refusing to overwrite symlinked ${label}: ${destPath}`)
		}
		if (!existing.isFile()) {
			throw new Error(`refusing to overwrite non-regular ${label}: ${destPath}`)
		}
	} catch (err) {
		if (err?.code !== 'ENOENT') throw err
	}

	const dir = path.dirname(destPath)
	const base = path.basename(destPath)
	const tmpPath = path.join(dir, `.${base}.tmp.${process.pid}.${crypto.randomBytes(6).toString('hex')}`)
	try {
		fs.writeFileSync(tmpPath, content, { flag: 'wx', mode })
		fs.chmodSync(tmpPath, mode)
		try {
			const destStat = fs.lstatSync(destPath)
			if (destStat.isSymbolicLink()) {
				throw new Error(`refusing to overwrite symlinked ${label}: ${destPath}`)
			}
			if (!destStat.isFile()) {
				throw new Error(`refusing to overwrite non-regular ${label}: ${destPath}`)
			}
		} catch (err) {
			if (err?.code !== 'ENOENT') throw err
		}
		fs.renameSync(tmpPath, destPath)
		fs.chmodSync(destPath, mode)
	} catch (err) {
		try {
			fs.unlinkSync(tmpPath)
		} catch {
			/* ignore cleanup error */
		}
		throw err
	}
}

/**
 * Validate a custom mTLS PEM bundle (`ca_pem`, `cert_pem`, `key_pem`):
 *   - Rejects missing PEMs, null bytes, and PEMs > 128 KiB
 *   - Parses CA cert, leaf cert, and private key
 *   - Verifies leaf cert public key matches private key (constant-time SPKI DER compare)
 *   - Verifies leaf cert is signed by the provided CA
 *   - Verifies leaf cert is not expired
 * Returns safe certificate metadata (NEVER returns private key material).
 */
export function validatePeerCertBundle({ ca_pem, cert_pem, key_pem } = {}) {
	const caPem = normalizePemInput(ca_pem, 'CA certificate')
	const certPem = normalizePemInput(cert_pem, 'client certificate')
	const keyPem = normalizePemInput(key_pem, 'client private key')

	let caX509
	let certX509
	let privKey
	try {
		caX509 = new crypto.X509Certificate(caPem)
	} catch (err) {
		throw badCertError(`invalid CA certificate PEM: ${err.message}`)
	}
	try {
		certX509 = new crypto.X509Certificate(certPem)
	} catch (err) {
		throw badCertError(`invalid client certificate PEM: ${err.message}`)
	}
	try {
		privKey = crypto.createPrivateKey(keyPem)
	} catch (err) {
		throw badCertError(`invalid client private key PEM: ${err.message}`)
	}

	let certPubDer
	let keyPubDer
	try {
		certPubDer = certX509.publicKey.export({ type: 'spki', format: 'der' })
		keyPubDer = crypto.createPublicKey(privKey).export({ type: 'spki', format: 'der' })
	} catch (err) {
		throw badCertError(`failed to compare certificate and private key: ${err.message}`)
	}
	if (certPubDer.length !== keyPubDer.length || !crypto.timingSafeEqual(certPubDer, keyPubDer)) {
		throw badCertError('client certificate public key does not match client private key')
	}

	let signedByCa = false
	try {
		signedByCa = Boolean(certX509.verify(caX509.publicKey))
	} catch {
		signedByCa = false
	}
	if (!signedByCa) {
		throw badCertError('client certificate is not signed by the provided CA certificate')
	}

	const validToMs = Date.parse(certX509.validTo)
	if (!Number.isFinite(validToMs) || Date.now() > validToMs) {
		throw badCertError(`client certificate has expired (validTo: ${toIsoDate(certX509.validTo)})`)
	}

	return {
		ca_fingerprint: normalizeSha256Fingerprint(caX509.fingerprint256),
		cert_fingerprint: normalizeSha256Fingerprint(certX509.fingerprint256),
		cert_subject: extractSubjectCN(certX509.subject) || String(certX509.subject || '').trim() || null,
		cert_not_after: toIsoDate(certX509.validTo),
		ca_subject: extractSubjectCN(caX509.subject) || String(caX509.subject || '').trim() || null
	}
}

/**
 * Validate and atomically store an mTLS certificate bundle for `local` or a remote peer.
 *   - `local` -> `<tlsDir>/{ca.crt (0o644), ui.crt (0o644), ui.key (0o600)}`
 *   - peer    -> `<tlsDir>/peers/<machineId>/{ca.crt (0o644), client.crt (0o644), client.key (0o600)}`
 * Rejects symlinks on directories and files. Returns safe metadata only (never `key_pem`).
 */
export function storePeerCertBundle(tlsDir, machineId, { ca_pem, cert_pem, key_pem } = {}) {
	const id = assertValidMachineId(machineId)
	const meta = validatePeerCertBundle({ ca_pem, cert_pem, key_pem })
	const caPem = normalizePemInput(ca_pem, 'CA certificate')
	const certPem = normalizePemInput(cert_pem, 'client certificate')
	const keyPem = normalizePemInput(key_pem, 'client private key')

	const rootDir = defaultTlsDir(tlsDir)
	ensureSecureDir(rootDir, 'TLS directory')

	if (id === 'local') {
		writeFileAtomicNoSymlink(path.join(rootDir, 'ca.crt'), caPem, 0o644, 'TLS CA certificate')
		writeFileAtomicNoSymlink(path.join(rootDir, 'ui.crt'), certPem, 0o644, 'TLS certificate')
		writeFileAtomicNoSymlink(path.join(rootDir, 'ui.key'), keyPem, 0o600, 'TLS private key')
		// If a pre-existing cli.crt was signed by a different CA, remove stale cli.crt/cli.key
		// so the local CLI seamlessly falls back to the newly uploaded ui.crt/ui.key.
		try {
			const cliCertPath = path.join(rootDir, 'cli.crt')
			const cliKeyPath = path.join(rootDir, 'cli.key')
			if (fs.existsSync(cliCertPath)) {
				const newCa = new crypto.X509Certificate(caPem)
				const oldCli = new crypto.X509Certificate(readFileNoSymlink(cliCertPath, { label: 'TLS CLI certificate' }))
				if (!oldCli.verify(newCa.publicKey)) {
					try { fs.unlinkSync(cliCertPath) } catch {}
					try { fs.unlinkSync(cliKeyPath) } catch {}
				}
			}
		} catch {
			/* ignore stale cli.crt cleanup errors */
		}
		return meta
	}

	const peersDir = path.join(rootDir, 'peers')
	ensureSecureDir(peersDir, 'peer TLS directory')
	const peerDir = path.join(peersDir, id)
	ensureSecureDir(peerDir, 'peer TLS directory')

	writeFileAtomicNoSymlink(path.join(peerDir, 'ca.crt'), caPem, 0o644, 'peer TLS CA certificate')
	writeFileAtomicNoSymlink(path.join(peerDir, 'client.crt'), certPem, 0o644, 'peer TLS client certificate')
	writeFileAtomicNoSymlink(path.join(peerDir, 'client.key'), keyPem, 0o600, 'peer TLS client private key')
	return meta
}

/**
 * Safely remove `<tlsDir>/peers/<machineId>/` (never deletes `local`).
 */
export function removePeerCertBundle(tlsDir, machineId) {
	const id = assertValidMachineId(machineId)
	if (id === 'local') return { removed: false }
	const rootDir = defaultTlsDir(tlsDir)
	const peersDir = path.join(rootDir, 'peers')
	const peersStat = assertNoSymlinkDir(peersDir, 'peer TLS directory')
	if (!peersStat) return { removed: false }
	const peerDir = path.join(peersDir, id)
	const peerStat = assertNoSymlinkDir(peerDir, 'peer TLS directory')
	if (!peerStat) return { removed: false }
	fs.rmSync(peerDir, { recursive: true, force: true })
	return { removed: true }
}

/**
 * Load per-peer custom TLS material from `<tlsDir>/peers/<machineId>/` when present,
 * otherwise fall back to the host default PKI via `loadTlsMaterial`.
 */
export function loadPeerTlsMaterial({ tlsDir = null, machineId = null, fallbackRole = 'ui' } = {}) {
	const rootDir = defaultTlsDir(tlsDir)
	if (machineId && machineId !== 'local') {
		const id = assertValidMachineId(machineId)
		const peersDir = path.join(rootDir, 'peers')
		const peersStat = assertNoSymlinkDir(peersDir, 'peer TLS directory')
		if (peersStat) {
			const peerDir = path.join(peersDir, id)
			const peerStat = assertNoSymlinkDir(peerDir, 'peer TLS directory')
			if (peerStat) {
				const keyPath = path.join(peerDir, 'client.key')
				let keyExists = false
				try {
					assertNoSymlinkFile(keyPath, 'peer TLS client private key')
					keyExists = true
				} catch (err) {
					if (err?.code !== 'ENOENT') throw err
				}
				if (keyExists) {
					const caPath = path.join(peerDir, 'ca.crt')
					const certPath = path.join(peerDir, 'client.crt')
					const ca = readFileNoSymlink(caPath, { label: 'peer TLS CA certificate' })
					const cert = readFileNoSymlink(certPath, { label: 'peer TLS client certificate' })
					const key = readFileNoSymlink(keyPath, { label: 'peer TLS client private key' })

					let caX509
					let certX509
					try {
						caX509 = new crypto.X509Certificate(ca)
					} catch (err) {
						throw new Error(`invalid peer TLS CA certificate at ${caPath}: ${err.message}`)
					}
					try {
						certX509 = new crypto.X509Certificate(cert)
					} catch (err) {
						throw new Error(`invalid peer TLS client certificate at ${certPath}: ${err.message}`)
					}
					try {
						crypto.createPrivateKey(key)
					} catch (err) {
						throw new Error(`invalid peer TLS client private key at ${keyPath}: ${err.message}`)
					}

					return {
						ca,
						cert,
						key,
						caPath,
						certPath,
						keyPath,
						tlsDir: peerDir,
						role: 'client',
						caFingerprintSha256: normalizeSha256Fingerprint(caX509.fingerprint256),
						certFingerprintSha256: normalizeSha256Fingerprint(certX509.fingerprint256),
						certNotAfter: toIsoDate(certX509.validTo),
						subjectCN: extractSubjectCN(certX509.subject),
						usingCustomCerts: true
					}
				}
			}
		}
	}

	const fallback = loadTlsMaterial({ tlsDir: rootDir, role: fallbackRole })
	return {
		...fallback,
		usingCustomCerts: false
	}
}

function formatPeerSubject(subject) {
	if (!subject) return null
	if (typeof subject === 'string') return subject.trim() || null
	if (typeof subject === 'object') {
		if (typeof subject.CN === 'string' && subject.CN.trim()) return subject.CN.trim()
		const entries = Object.entries(subject)
			.map(([k, v]) => `${k}=${Array.isArray(v) ? v.join(',') : v}`)
			.filter(Boolean)
		return entries.length > 0 ? entries.join(', ') : null
	}
	return null
}

/**
 * Perform a live TLS 1.3 + PQC mTLS handshake against `host:port`, inspect the
 * negotiated cipher, PQC KEM group, and peer certificate, and optionally probe
 * `GET /api/bridge` over the authenticated TLS socket.
 */
export async function testMtlsHandshake({
	host = '127.0.0.1',
	port,
	serverName = 'localhost',
	fingerprint = null,
	material,
	pqcRequired = false,
	probeBridge = true,
	timeoutMs = 5000
} = {}) {
	const startedAt = Date.now()
	const targetPort = Number(port)
	const targetHost = String(host || '127.0.0.1').trim() || '127.0.0.1'
	const target = isValidPortNumber(targetPort) ? `${targetHost}:${targetPort}` : null

	let clientSubject = material?.subjectCN ?? null
	let clientFingerprint = material?.certFingerprintSha256 ?? null
	let caFingerprint = material?.caFingerprintSha256 ?? null
	const usingCustomCerts = Boolean(material?.usingCustomCerts)

	if (!material || !material.ca || !material.cert || !material.key) {
		return {
			ok: false,
			stage: 'certs',
			certs_valid: false,
			handshake_ok: false,
			bridge_ok: false,
			target,
			protocol: null,
			cipher: null,
			key_exchange: null,
			pqc: false,
			latency_ms: Math.max(0, Date.now() - startedAt),
			peer_subject: null,
			peer_fingerprint: null,
			peer_not_after: null,
			client_subject: clientSubject,
			client_fingerprint: clientFingerprint,
			ca_fingerprint: caFingerprint,
			using_custom_certs: usingCustomCerts,
			error: 'mTLS certificate material (CA, certificate, and private key) is required'
		}
	}

	try {
		if (!caFingerprint) {
			const caX509 = new crypto.X509Certificate(material.ca)
			caFingerprint = normalizeSha256Fingerprint(caX509.fingerprint256)
		}
		if (!clientFingerprint || !clientSubject) {
			const certX509 = new crypto.X509Certificate(material.cert)
			if (!clientFingerprint) clientFingerprint = normalizeSha256Fingerprint(certX509.fingerprint256)
			if (!clientSubject) {
				clientSubject = extractSubjectCN(certX509.subject) || String(certX509.subject || '').trim() || null
			}
		}
	} catch (err) {
		return {
			ok: false,
			stage: 'certs',
			certs_valid: false,
			handshake_ok: false,
			bridge_ok: false,
			target,
			protocol: null,
			cipher: null,
			key_exchange: null,
			pqc: false,
			latency_ms: Math.max(0, Date.now() - startedAt),
			peer_subject: null,
			peer_fingerprint: null,
			peer_not_after: null,
			client_subject: clientSubject,
			client_fingerprint: clientFingerprint,
			ca_fingerprint: caFingerprint,
			using_custom_certs: usingCustomCerts,
			error: `invalid client certificate material: ${err.message}`
		}
	}

	if (!isValidPortNumber(targetPort)) {
		return {
			ok: false,
			stage: 'connect',
			certs_valid: true,
			handshake_ok: false,
			bridge_ok: false,
			target,
			protocol: null,
			cipher: null,
			key_exchange: null,
			pqc: false,
			latency_ms: Math.max(0, Date.now() - startedAt),
			peer_subject: null,
			peer_fingerprint: null,
			peer_not_after: null,
			client_subject: clientSubject,
			client_fingerprint: clientFingerprint,
			ca_fingerprint: caFingerprint,
			using_custom_certs: usingCustomCerts,
			error: 'target mTLS port must be an integer between 1 and 65535'
		}
	}

	const configuredGroups = pqcRequired ? PQC_STRICT_GROUPS : PQC_PREFERRED_GROUPS
	const resolvedServerName = String(serverName || 'localhost').trim() || 'localhost'
	let checkServerIdentity
	try {
		checkServerIdentity = makeCheckServerIdentity({
			serverName: resolvedServerName,
			fingerprint
		})
	} catch (err) {
		return {
			ok: false,
			stage: 'certs',
			certs_valid: false,
			handshake_ok: false,
			bridge_ok: false,
			target,
			protocol: null,
			cipher: null,
			key_exchange: null,
			pqc: false,
			latency_ms: Math.max(0, Date.now() - startedAt),
			peer_subject: null,
			peer_fingerprint: null,
			peer_not_after: null,
			client_subject: clientSubject,
			client_fingerprint: clientFingerprint,
			ca_fingerprint: caFingerprint,
			using_custom_certs: usingCustomCerts,
			error: err.message
		}
	}

	const hardTimeout = Math.max(500, Math.min(Number(timeoutMs) || 5000, 30_000))
	let sock = null
	try {
		const handshake = await new Promise((resolve, reject) => {
			let settled = false
			const finish = (err, val) => {
				if (settled) return
				settled = true
				clearTimeout(timer)
				if (err) reject(err)
				else resolve(val)
			}
			const timer = setTimeout(() => {
				const err = new Error(`mTLS handshake timed out after ${hardTimeout}ms`)
				err.code = 'ETIMEDOUT'
				try {
					sock?.destroy()
				} catch {
					/* ignore */
				}
				finish(err)
			}, hardTimeout)
			timer.unref?.()

			sock = tls.connect({
				host: targetHost,
				port: targetPort,
				noDelay: true,
				ca: material.ca,
				cert: material.cert,
				key: material.key,
				minVersion: 'TLSv1.3',
				maxVersion: 'TLSv1.3',
				ciphers: PQC_TLS13_CIPHERS,
				ecdhCurve: configuredGroups,
				rejectUnauthorized: true,
				servername: resolvedServerName,
				checkServerIdentity
			})

			sock.once('secureConnect', () => {
				if (!sock.authorized) {
					finish(sock.authorizationError || new Error('TLS peer certificate not authorized'))
					return
				}
				const latencyMs = Math.max(0, Date.now() - startedAt)
				const pqcInfo = inspectTlsSocketPqc(sock, { pqcRequired, configuredGroups })
				const peerCert = typeof sock.getPeerCertificate === 'function' ? sock.getPeerCertificate(false) : null
				const peerSubject = formatPeerSubject(peerCert?.subject)
				const peerFingerprint = peerCert?.fingerprint256
					? normalizeSha256Fingerprint(peerCert.fingerprint256)
					: peerCert?.raw
						? crypto.createHash('sha256').update(peerCert.raw).digest('hex')
						: null
				const peerNotAfter = peerCert?.valid_to ? toIsoDate(peerCert.valid_to) : null
				finish(null, {
					latencyMs,
					pqcInfo,
					peerSubject,
					peerFingerprint,
					peerNotAfter
				})
			})
			sock.once('error', (err) => finish(err))
			sock.once('close', () => {
				if (!settled) {
					finish(new Error('mTLS connection closed before handshake completed'))
				}
			})
		})

		let bridgeOk = false
		if (probeBridge && sock && !sock.destroyed) {
			const remainingMs = Math.max(400, Math.min(1800, hardTimeout - (Date.now() - startedAt)))
			bridgeOk = await new Promise((resolve) => {
				let done = false
				let buf = ''
				const finishBridge = (ok) => {
					if (done) return
					done = true
					clearTimeout(bTimer)
					sock.removeListener('data', onData)
					sock.removeListener('error', onEnd)
					sock.removeListener('end', onEnd)
					sock.removeListener('close', onEnd)
					resolve(ok)
				}
				const onData = (chunk) => {
					buf += chunk.toString('latin1')
					const nl = buf.indexOf('\r\n')
					if (nl !== -1) {
						const statusLine = buf.slice(0, nl)
						finishBridge(/^HTTP\/1\.[01]\s+200\b/.test(statusLine))
					} else if (buf.length > 4096) {
						finishBridge(false)
					}
				}
				const onEnd = () => {
					const nl = buf.indexOf('\r\n')
					if (nl !== -1) {
						finishBridge(/^HTTP\/1\.[01]\s+200\b/.test(buf.slice(0, nl)))
					} else {
						finishBridge(false)
					}
				}
				const bTimer = setTimeout(() => finishBridge(false), remainingMs)
				bTimer.unref?.()
				sock.on('data', onData)
				sock.once('error', onEnd)
				sock.once('end', onEnd)
				sock.once('close', onEnd)
				try {
					const hostHeader = resolvedServerName.replace(/[\r\n]/g, '')
					sock.write(`GET /api/bridge HTTP/1.1\r\nHost: ${hostHeader}\r\nConnection: close\r\n\r\n`)
				} catch {
					finishBridge(false)
				}
			})
		}

		return {
			ok: true,
			stage: 'done',
			certs_valid: true,
			handshake_ok: true,
			bridge_ok: bridgeOk,
			target,
			protocol: handshake.pqcInfo.protocol,
			cipher: handshake.pqcInfo.cipher,
			key_exchange: handshake.pqcInfo.keyExchange,
			pqc: Boolean(handshake.pqcInfo.pqc),
			latency_ms: handshake.latencyMs,
			peer_subject: handshake.peerSubject,
			peer_fingerprint: handshake.peerFingerprint,
			peer_not_after: handshake.peerNotAfter,
			client_subject: clientSubject,
			client_fingerprint: clientFingerprint,
			ca_fingerprint: caFingerprint,
			using_custom_certs: usingCustomCerts,
			error: null
		}
	} catch (err) {
		const code = String(err?.code || '')
		const isConnectErr =
			code === 'ECONNREFUSED' ||
			code === 'EHOSTUNREACH' ||
			code === 'ENETUNREACH' ||
			code === 'ENOTFOUND' ||
			code === 'ETIMEDOUT'
		return {
			ok: false,
			stage: isConnectErr ? 'connect' : 'handshake',
			certs_valid: true,
			handshake_ok: false,
			bridge_ok: false,
			target,
			protocol: null,
			cipher: null,
			key_exchange: null,
			pqc: false,
			latency_ms: Math.max(0, Date.now() - startedAt),
			peer_subject: null,
			peer_fingerprint: null,
			peer_not_after: null,
			client_subject: clientSubject,
			client_fingerprint: clientFingerprint,
			ca_fingerprint: caFingerprint,
			using_custom_certs: usingCustomCerts,
			error: err instanceof Error ? err.message : String(err || 'mTLS handshake failed')
		}
	} finally {
		try {
			sock?.destroy()
		} catch {
			/* ignore */
		}
	}
}

const PAIRING_BUNDLE_PREFIX = 'ltmtls1:'
const PAIRING_AAD = Buffer.from('lattice-mtls-pairing-bundle-v1', 'utf8')

/**
 * Decodes (and decrypts, if passphrase-protected) a `ltmtls1:<base64url>` pairing bundle
 * generated by `lattice tls pair`. Zero external dependencies (Node built-in `node:crypto`).
 */
export function decodeMtlsPairingBundle(rawBundle, passphrase = '') {
	const trimmed = String(rawBundle || '').trim()
	if (!trimmed.startsWith(PAIRING_BUNDLE_PREFIX)) {
		throw new Error(`Invalid mTLS pairing bundle (must start with '${PAIRING_BUNDLE_PREFIX}')`)
	}
	if (trimmed.length > 256 * 1024) {
		throw new Error('mTLS pairing bundle exceeds maximum 256 KiB size limit')
	}
	const encoded = trimmed.slice(PAIRING_BUNDLE_PREFIX.length)
	let env
	try {
		env = JSON.parse(Buffer.from(encoded, 'base64url').toString('utf8'))
	} catch {
		throw new Error('Malformed mTLS pairing bundle encoding')
	}
	if (!env || env.v !== 1) {
		throw new Error(`Unsupported mTLS pairing bundle version: ${env?.v}`)
	}
	let payload = null
	if (!env.enc) {
		payload = env.payload
	} else {
		const pass = String(passphrase || '')
		if (!pass) {
			throw new Error('This mTLS pairing bundle is encrypted — enter the passphrase to unlock')
		}
		const iters = Math.max(10_000, Math.min(2_000_000, Number(env.iters) || 200_000))
		const salt = Buffer.from(String(env.salt_b64 || ''), 'base64url')
		const nonce = Buffer.from(String(env.nonce_b64 || ''), 'base64url')
		const ctWithTag = Buffer.from(String(env.ct_b64 || ''), 'base64url')
		if (nonce.length !== 12 || ctWithTag.length < 16) {
			throw new Error('Corrupted encrypted mTLS pairing bundle')
		}
		const key = crypto.pbkdf2Sync(Buffer.from(pass, 'utf8'), salt, iters, 32, 'sha256')
		try {
			const ct = ctWithTag.subarray(0, ctWithTag.length - 16)
			const tag = ctWithTag.subarray(ctWithTag.length - 16)
			const decipher = crypto.createDecipheriv('chacha20-poly1305', key, nonce, { authTagLength: 16 })
			decipher.setAAD(PAIRING_AAD)
			decipher.setAuthTag(tag)
			const pt = Buffer.concat([decipher.update(ct), decipher.final()])
			payload = JSON.parse(pt.toString('utf8'))
		} catch {
			throw new Error('Wrong passphrase or tampered mTLS pairing bundle')
		} finally {
			key.fill(0)
		}
	}
	if (!payload || !payload.ca_pem || !payload.client_cert_pem || !payload.client_key_pem) {
		throw new Error('Decoded mTLS pairing bundle is missing CA, client cert, or private key')
	}
	return payload
}
