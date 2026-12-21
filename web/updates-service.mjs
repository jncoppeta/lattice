import { execFile } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { withMacOsPathEnv } from './tailcat-host.mjs'

const DEFAULT_CHECK_TTL_MS = 15 * 60 * 1000
const JUST_UPDATED_RETENTION_MS = 7 * 24 * 60 * 60 * 1000
const CMD_TIMEOUT_MS = 12_000
const BUILD_TIMEOUT_MS = 180_000
const DEFAULT_UPDATE_REPO = process.env.LATTICE_UPDATE_REPO || 'jncoppeta/lattice'

/** Verify a SHA-256 digest file (e.g. `sha256sum` output) against a local file buffer. */
export function verifySha256Content(fileBuffer, sha256Text, expectedName = '') {
	const actual = crypto.createHash('sha256').update(fileBuffer).digest('hex').toLowerCase()
	const lines = String(sha256Text || '')
		.split(/\r?\n/)
		.map((l) => l.trim())
		.filter(Boolean)
	let expected = null
	for (const line of lines) {
		const m = line.match(/^([0-9a-f]{64})(?:\s+\*?(.+))?$/i)
		if (!m) continue
		const hash = m[1].toLowerCase()
		const fname = (m[2] || '').trim()
		if (!expectedName || !fname || path.basename(fname) === path.basename(expectedName)) {
			expected = hash
			break
		}
	}
	if (!expected) {
		throw new Error('Release checksum file did not contain a valid SHA-256 digest.')
	}
	if (actual !== expected) {
		throw new Error(`SHA-256 mismatch (expected ${expected.slice(0, 12)}…, got ${actual.slice(0, 12)}…)`)
	}
	return { actual, expected }
}

/** Reject any tar entry with absolute paths or `..` traversal before extracting. */
export function validateTarEntries(tarListStdout) {
	const entries = String(tarListStdout || '')
		.split(/\r?\n/)
		.map((s) => s.trim())
		.filter(Boolean)
	if (entries.length === 0) {
		throw new Error('Release archive is empty.')
	}
	for (const entry of entries) {
		if (entry.startsWith('/') || entry.startsWith('\\') || /^[a-zA-Z]:/.test(entry)) {
			throw new Error(`Unsafe absolute path in release archive: ${entry}`)
		}
		const segs = entry.split(/[\\/]/)
		if (segs.some((s) => s === '..')) {
			throw new Error(`Unsafe path traversal in release archive: ${entry}`)
		}
	}
	return entries
}

/**
 * Parse a semver string like "0.1.0" or "v1.2.3-rc.1" into comparable parts.
 * Returns null if not semver-shaped.
 */
export function parseSemver(raw) {
	if (!raw) return null
	const m = String(raw)
		.trim()
		.match(/^v?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?/)
	if (!m) return null
	return {
		major: Number(m[1]),
		minor: Number(m[2]),
		patch: Number(m[3]),
		prerelease: m[4] || ''
	}
}

/** Compare two semver strings: >0 if a > b, <0 if a < b, 0 if equal or unparseable. */
export function compareSemver(a, b) {
	const pa = parseSemver(a)
	const pb = parseSemver(b)
	if (!pa || !pb) return 0
	if (pa.major !== pb.major) return pa.major - pb.major
	if (pa.minor !== pb.minor) return pa.minor - pb.minor
	if (pa.patch !== pb.patch) return pa.patch - pb.patch
	if (!pa.prerelease && pb.prerelease) return 1
	if (pa.prerelease && !pb.prerelease) return -1
	return pa.prerelease.localeCompare(pb.prerelease)
}

/** Parse `lattice --version` output like "lattice 0.1.0" or "lattice 0.2.0 (abc1234)". */
export function parseCliVersion(stdout) {
	const text = String(stdout || '').trim()
	if (!text) return { version: null, revision: null, raw: '' }
	const verMatch = text.match(/\bv?(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)\b/)
	const revMatch = text.match(/\(([0-9a-f]{7,40})\b/i)
	return {
		version: verMatch ? verMatch[1] : text.split(/\s+/).pop() || null,
		revision: revMatch ? revMatch[1].slice(0, 7) : null,
		raw: text
	}
}

/** Extract GitHub `owner/repo` slug from an origin remote URL, or null. */
export function normalizeGitHubRepo(remoteUrl) {
	const raw = String(remoteUrl || '').trim()
	if (!raw) return null
	const httpsMatch = raw.match(/github\.com[/:]([^/\s]+)\/([^/\s]+?)(?:\.git)?$/i)
	if (!httpsMatch) return null
	return `${httpsMatch[1]}/${httpsMatch[2]}`
}

/** Parse `git ls-remote --tags` stdout and return the highest semver `v*` tag (without leading `v`), or null. */
export function pickLatestSemverTag(lsRemoteStdout) {
	const lines = String(lsRemoteStdout || '').split(/\r?\n/)
	let best = null
	for (const line of lines) {
		const parts = line.trim().split(/\s+/)
		if (parts.length < 2) continue
		const ref = parts[1]
		if (!ref.startsWith('refs/tags/') || ref.endsWith('^{}')) continue
		const tag = ref.slice('refs/tags/'.length)
		const parsed = parseSemver(tag)
		if (!parsed) continue
		const normalized = `${parsed.major}.${parsed.minor}.${parsed.patch}${parsed.prerelease ? `-${parsed.prerelease}` : ''}`
		if (!best || compareSemver(normalized, best) > 0) {
			best = normalized
		}
	}
	return best
}

/**
 * Ovis-style update safety invariant:
 * - Packaged (non-git) installs can auto-update when a verified GitHub Release Web UI bundle is available.
 * - Git checkouts must be on `main` and have no tracked uncommitted changes in `web/` (or repo when `webDirty` is unspecified).
 */
export function evaluateWebUpdateSafety({
	isGitRepo,
	branch,
	dirty,
	webDirty = undefined,
	hasReleaseAsset = false
}) {
	if (!isGitRepo) {
		if (hasReleaseAsset) {
			return { canAutoUpdate: true, blockedReason: null }
		}
		return {
			canAutoUpdate: false,
			blockedReason: 'Web UI is not running from a git checkout; update manually or via package release.'
		}
	}
	if (!branch || branch !== 'main') {
		return {
			canAutoUpdate: false,
			blockedReason: `Automatic update requires the main branch (currently on "${branch || 'detached HEAD'}").`
		}
	}
	const effectiveDirty = webDirty !== undefined ? Boolean(webDirty) : Boolean(dirty)
	if (effectiveDirty) {
		return {
			canAutoUpdate: false,
			blockedReason: 'Local uncommitted changes detected — commit or stash changes before pulling, or rebuild local UI.'
		}
	}
	return { canAutoUpdate: true, blockedReason: null }
}

/**
 * Detect whether Web UI or CLI version/revision changed since last recorded state.
 * Returns any newly created `just_updated` notices.
 */
export function detectJustUpdated(prevState, currentWeb, currentCli, nowIso) {
	const notices = []
	const prev = prevState && typeof prevState === 'object' ? prevState : {}

	if (
		currentWeb?.version &&
		prev.lastWebVersion &&
		(currentWeb.version !== prev.lastWebVersion ||
			(currentWeb.revision && prev.lastWebRevision && currentWeb.revision !== prev.lastWebRevision))
	) {
		const fromLabel = prev.lastWebRevision
			? `v${prev.lastWebVersion} (${prev.lastWebRevision})`
			: `v${prev.lastWebVersion}`
		const toLabel = currentWeb.revision
			? `v${currentWeb.version} (${currentWeb.revision})`
			: `v${currentWeb.version}`
		notices.push({
			key: `just_updated:web:${currentWeb.version}:${currentWeb.revision || ''}`,
			kind: 'just_updated',
			component: 'web',
			title: `Lattice Web UI was updated to ${toLabel}`,
			detail: `Updated from ${fromLabel}.`,
			createdAt: nowIso
		})
	}

	const cliVersionChanged = Boolean(currentCli?.version && prev.lastCliVersion && currentCli.version !== prev.lastCliVersion)
	const cliRevChanged = Boolean(
		currentCli?.revision && prev.lastCliRevision && currentCli.revision !== prev.lastCliRevision
	)
	const cliMtimeChanged = Boolean(
		currentCli?.binaryMtimeMs &&
			prev.lastCliBinaryMtimeMs &&
			Math.abs(currentCli.binaryMtimeMs - prev.lastCliBinaryMtimeMs) > 2000
	)
	if (currentCli?.version && prev.lastCliVersion && (cliVersionChanged || cliRevChanged || cliMtimeChanged)) {
		const fromLabel = prev.lastCliRevision
			? `v${prev.lastCliVersion} (${prev.lastCliRevision})`
			: `v${prev.lastCliVersion}`
		const toLabel = currentCli.revision
			? `v${currentCli.version} (${currentCli.revision})`
			: `v${currentCli.version}`
		notices.push({
			key: `just_updated:cli:${currentCli.version}:${currentCli.revision || ''}`,
			kind: 'just_updated',
			component: 'cli',
			title: `Lattice CLI was updated to ${toLabel}`,
			detail:
				cliVersionChanged || cliRevChanged
					? `Updated from ${fromLabel}.`
					: 'New Lattice CLI binary detected on this host.',
			createdAt: nowIso
		})
	}

	return notices
}

/**
 * Build unified user-facing update & info notices with unread state.
 * Acknowledged messages are removed from the visible queue (newest on top).
 */
export function buildUpdateNotices({ web, cli, recentNotices = [], ackedKeys = [] }) {
	const ackSet = new Set(Array.isArray(ackedKeys) ? ackedKeys : [])
	const out = []
	const seen = new Set()

	if (web?.updateAvailable) {
		const target = web.latestVersion && web.latestVersion !== web.currentVersion
			? `v${web.latestVersion}`
			: web.latestRevision
				? `${web.latestRevision}`
				: 'latest'
		const key = `available:web:${web.latestVersion || ''}:${web.latestRevision || ''}`
		if (!ackSet.has(key)) {
			seen.add(key)
			out.push({
				key,
				kind: 'update_available',
				component: 'web',
				title: `Lattice Web UI ${target} is available`,
				detail: web.canAutoUpdate
					? 'Click Update automatically to pull, rebuild, and restart Lattice Web UI.'
					: web.blockedReason || 'Manual update required.',
				unread: true,
				actionable: Boolean(web.canAutoUpdate),
				createdAt: web.checkedAt || null
			})
		}
	}

	if (cli?.fleetUpdateAvailable || cli?.updateAvailable) {
		const target = cli.latestVersion ? `v${cli.latestVersion}` : 'a newer version'
		const key = `available:cli:${cli.latestVersion || ''}:${cli.latestRevision || ''}`
		if (!ackSet.has(key)) {
			seen.add(key)
			out.push({
				key,
				kind: 'update_available',
				component: 'cli',
				title: `Lattice CLI ${target} is available`,
				detail: cli.canAutoUpdate
					? 'Click Update CLI to update this host and all allowed linked machines.'
					: cli.blockedReason || 'Run `lattice upgrade` on this host to update.',
				unread: true,
				actionable: Boolean(cli.canAutoUpdate),
				createdAt: cli.checkedAt || null
			})
		}
	}

	const sortedRecent = [...(Array.isArray(recentNotices) ? recentNotices : [])].sort((a, b) => {
		const ta = a?.createdAt ? Date.parse(a.createdAt) : 0
		const tb = b?.createdAt ? Date.parse(b.createdAt) : 0
		return (Number.isFinite(tb) ? tb : 0) - (Number.isFinite(ta) ? ta : 0)
	})

	const seenSignature = new Set()
	for (const notice of sortedRecent) {
		if (!notice || !notice.key || seen.has(notice.key) || ackSet.has(notice.key)) continue
		const sig = `${notice.kind || ''}:${notice.component || ''}:${notice.title || ''}`
		if (seenSignature.has(sig)) continue
		seen.add(notice.key)
		seenSignature.add(sig)
		out.push({
			...notice,
			unread: true,
			actionable: false
		})
	}

	return out
}

const SAFE_GIT_ARGS = [
	'-c',
	'core.fsmonitor=false',
	'-c',
	'core.hooksPath=/dev/null',
	'-c',
	'protocol.ext.allow=never'
]

function defaultExec(cmd, args, opts = {}) {
	const finalArgs = cmd === 'git' ? [...SAFE_GIT_ARGS, ...args] : args
	return new Promise((resolve, reject) => {
		execFile(
			cmd,
			finalArgs,
			{
				cwd: opts.cwd,
				timeout: opts.timeoutMs ?? CMD_TIMEOUT_MS,
				maxBuffer: 4 * 1024 * 1024,
				env: withMacOsPathEnv({ ...process.env, GIT_TERMINAL_PROMPT: '0', ...(opts.env || {}) })
			},
			(err, stdout, stderr) => {
				if (err) {
					const e = new Error(
						String(stderr || stdout || err.message || `${cmd} failed`).trim().slice(0, 400)
					)
					e.code = err.code
					e.stdout = String(stdout || '')
					e.stderr = String(stderr || '')
					reject(e)
					return
				}
				resolve({ stdout: String(stdout || ''), stderr: String(stderr || '') })
			}
		)
	})
}

function isRpcMethodMissing(err) {
	const msg = err instanceof Error ? err.message : String(err || '')
	return /method not found|unknown method|-32601/i.test(msg)
}

export function createUpdatesService({
	stateFile,
	repoDir,
	webDir,
	resolveCliBinary = () => 'lattice',
	dispatchRpc = null,
	listLinkedMachines = () => [],
	dispatchMachineRpc = null,
	execCmd = defaultExec,
	onRestart = () => {
		// Exit non-zero so systemd `Restart=on-failure` relaunches onto the freshly built UI.
		setTimeout(() => process.exit(1), 450)
	},
	nowFn = () => Date.now(),
	checkTtlMs = DEFAULT_CHECK_TTL_MS
}) {
	let inFlightCheck = null
	let installState = {
		active: false,
		target: null,
		phase: 'idle', // idle | pulling | installing | building | restarting | failed | up_to_date
		message: null,
		error: null,
		startedAt: null,
		finishedAt: null
	}
	let cachedSnapshot = null
	let lastCheckedMs = 0

	function readPersistedState() {
		try {
			const raw = JSON.parse(fs.readFileSync(stateFile, 'utf8'))
			return raw && typeof raw === 'object' ? raw : {}
		} catch {
			return {}
		}
	}

	function writePersistedState(next) {
		try {
			fs.mkdirSync(path.dirname(stateFile), { recursive: true, mode: 0o700 })
			fs.writeFileSync(stateFile, JSON.stringify(next, null, 2), { mode: 0o600 })
		} catch {
			/* ignore persistence failures */
		}
	}

	function readWebPackageVersion() {
		try {
			const pkg = JSON.parse(fs.readFileSync(path.join(webDir, 'package.json'), 'utf8'))
			return String(pkg.version || '0.0.0').trim()
		} catch {
			return '0.0.0'
		}
	}

	async function inspectLocalWeb() {
		const currentVersion = readWebPackageVersion()
		let isGitRepo = false
		let headFull = null
		let headShort = null
		let branch = null
		let dirty = false
		let webDirty = false
		let remoteUrl = null

		try {
			const [fullRes, branchRes, statusRes, webStatusRes] = await Promise.all([
				execCmd('git', ['rev-parse', 'HEAD'], { cwd: repoDir }),
				execCmd('git', ['branch', '--show-current'], { cwd: repoDir }),
				execCmd('git', ['status', '--porcelain', '--untracked-files=no'], { cwd: repoDir }),
				execCmd('git', ['status', '--porcelain', '--untracked-files=no', '--', 'web'], {
					cwd: repoDir
				}).catch(() => null)
			])
			isGitRepo = true
			headFull = fullRes.stdout.trim() || null
			headShort = headFull ? headFull.slice(0, 7) : null
			branch = branchRes.stdout.trim() || null
			dirty = statusRes.stdout.trim().length > 0
			webDirty = webStatusRes ? webStatusRes.stdout.trim().length > 0 : dirty
			try {
				const rem = await execCmd('git', ['remote', 'get-url', 'origin'], { cwd: repoDir })
				remoteUrl = rem.stdout.trim() || null
			} catch {
				remoteUrl = null
			}
		} catch {
			isGitRepo = false
		}

		return {
			currentVersion,
			revision: headShort,
			headFull,
			branch,
			dirty,
			webDirty,
			isGitRepo,
			remoteUrl,
			repoSlug: normalizeGitHubRepo(remoteUrl) || DEFAULT_UPDATE_REPO
		}
	}

	async function checkGitHubWebRelease(repoSlug) {
		const slug = repoSlug || DEFAULT_UPDATE_REPO
		if (!slug) return { latestTag: null, hasReleaseAsset: false, assetName: null, checksumName: null }
		try {
			const res = await execCmd(
				'gh',
				['release', 'view', '--repo', slug, '--json', 'tagName,assets'],
				{ cwd: webDir, timeoutMs: 8000 }
			)
			const parsed = JSON.parse(res.stdout || '{}')
			const tagName = String(parsed?.tagName || '').trim()
			const ver = parseSemver(tagName)
			if (!ver) return { latestTag: null, hasReleaseAsset: false, assetName: null, checksumName: null }
			const normalized = `${ver.major}.${ver.minor}.${ver.patch}${ver.prerelease ? `-${ver.prerelease}` : ''}`
			const assets = Array.isArray(parsed?.assets) ? parsed.assets.map((a) => String(a?.name || '')) : []
			const expectedAsset = `lattice-web-v${normalized}.tar.gz`
			const expectedSha = `${expectedAsset}.sha256`
			const hasReleaseAsset = assets.includes(expectedAsset) && assets.includes(expectedSha)
			return {
				latestTag: normalized,
				hasReleaseAsset,
				assetName: hasReleaseAsset ? expectedAsset : null,
				checksumName: hasReleaseAsset ? expectedSha : null
			}
		} catch {
			return { latestTag: null, hasReleaseAsset: false, assetName: null, checksumName: null }
		}
	}

	async function inspectLocalCli() {
		const cliBin = resolveCliBinary()
		let version = null
		let revision = null
		let binaryMtimeMs = null
		try {
			const st = fs.statSync(cliBin)
			binaryMtimeMs = st.mtimeMs
		} catch {
			/* may be resolved via PATH */
		}
		try {
			const res = await execCmd(cliBin, ['--version'], { cwd: repoDir, timeoutMs: 4000 })
			const parsed = parseCliVersion(res.stdout)
			version = parsed.version
			revision = parsed.revision
		} catch {
			version = null
		}
		return { cliBin, version, revision, binaryMtimeMs }
	}

	async function checkUpstreamGit(localWeb) {
		if (!localWeb.isGitRepo || !localWeb.remoteUrl) {
			return { remoteMainFull: null, remoteMainShort: null, latestTag: null, checkError: null }
		}
		let remoteMainFull = null
		let latestTag = null
		let checkError = null
		try {
			const [headRes, tagRes] = await Promise.all([
				execCmd('git', ['ls-remote', 'origin', 'refs/heads/main'], {
					cwd: repoDir,
					timeoutMs: 8000
				}),
				execCmd('git', ['ls-remote', '--tags', 'origin', 'refs/tags/v*'], {
					cwd: repoDir,
					timeoutMs: 8000
				}).catch(() => ({ stdout: '' }))
			])
			const firstLine = headRes.stdout.trim().split(/\r?\n/)[0] || ''
			const sha = firstLine.split(/\s+/)[0] || ''
			if (/^[0-9a-f]{40}$/i.test(sha)) {
				remoteMainFull = sha
			}
			latestTag = pickLatestSemverTag(tagRes.stdout)
		} catch (err) {
			checkError = err instanceof Error ? err.message : 'Unable to reach update remote'
		}
		return {
			remoteMainFull,
			remoteMainShort: remoteMainFull ? remoteMainFull.slice(0, 7) : null,
			latestTag,
			checkError
		}
	}

	async function isCommitAlreadyInHead(sha) {
		if (!sha) return false
		try {
			await execCmd('git', ['merge-base', '--is-ancestor', sha, 'HEAD'], {
				cwd: repoDir,
				timeoutMs: 4000
			})
			return true
		} catch {
			return false
		}
	}

	async function queryDaemonCliUpdate(force) {
		if (typeof dispatchRpc !== 'function') return null
		try {
			const method = force ? 'system.update.check' : 'system.update.status'
			const res = await dispatchRpc(method, {})
			if (res && typeof res === 'object') {
				if (!force && res.phase === 'idle' && !res.checked_at) {
					try {
						const checked = await dispatchRpc('system.update.check', {})
						if (checked && typeof checked === 'object') return checked
					} catch {
						/* fall back to status result */
					}
				}
				return res
			}
		} catch (err) {
			if (!isRpcMethodMissing(err)) {
				return { error: err instanceof Error ? err.message : 'Daemon update check failed' }
			}
		}
		return null
	}

	function isRemoteUpgradePolicyDenied(err) {
		if (!err) return false
		if (err.policy_key === 'system_remote_upgrade') return true
		const msg = String(err instanceof Error ? err.message : err || '')
		return (
			msg.includes('system_remote_upgrade') ||
			/remote cli upgrades are disabled/i.test(msg) ||
			/mesh_policy_denied/i.test(msg) ||
			/forbidden.*system\.update/i.test(msg)
		)
	}

	async function inspectLinkedMachines(force, upstream) {
		const linked = typeof listLinkedMachines === 'function' ? listLinkedMachines() || [] : []
		if (linked.length === 0 || typeof dispatchMachineRpc !== 'function') return []
		const method = force ? 'system.update.check' : 'system.update.status'
		const results = await Promise.all(
			linked.map(async (m) => {
				if (m.online === false) {
					return {
						id: m.id,
						name: m.name || m.id,
						online: false,
						currentVersion: null,
						revision: null,
						latestVersion: upstream?.latestTag || null,
						updateAvailable: false,
						blockedByPolicy: false,
						blockedReason: 'Machine offline',
						status: 'offline'
					}
				}
				try {
					let res = await dispatchMachineRpc(m.id, method, {})
					if (
						!force &&
						res &&
						res.available === false &&
						upstream?.latestTag &&
						res.current_version &&
						compareSemver(upstream.latestTag, res.current_version) > 0
					) {
						try {
							res = await dispatchMachineRpc(m.id, 'system.update.check', {})
						} catch {
							/* keep status response */
						}
					}
					const curVer = res?.current_version || null
					let latestVer = res?.latest_version || null
					if (upstream?.latestTag && (!latestVer || compareSemver(upstream.latestTag, latestVer) > 0)) {
						latestVer = upstream.latestTag
					}
					const avail =
						Boolean(res?.available) ||
						Boolean(curVer && latestVer && compareSemver(latestVer, curVer) > 0)
					return {
						id: m.id,
						name: m.name || m.id,
						online: true,
						currentVersion: curVer,
						revision: res?.current_revision || null,
						latestVersion: latestVer || curVer,
						updateAvailable: avail,
						blockedByPolicy: false,
						blockedReason: null,
						status: avail ? 'available' : 'up_to_date'
					}
				} catch (err) {
					const blocked = isRemoteUpgradePolicyDenied(err)
					return {
						id: m.id,
						name: m.name || m.id,
						online: true,
						currentVersion: null,
						revision: null,
						latestVersion: upstream?.latestTag || null,
						updateAvailable: false,
						blockedByPolicy: blocked,
						blockedReason: blocked
							? 'Blocked by local policy (system_remote_upgrade=off)'
							: err instanceof Error
								? err.message
								: 'Unable to check linked machine',
						status: blocked ? 'blocked_by_policy' : 'unreachable'
					}
				}
			})
		)
		return results
	}

	async function buildSnapshot({ force = false, skipRemote = false } = {}) {
		const nowMs = nowFn()
		const nowIso = new Date(nowMs).toISOString()
		const [localWeb, localCli] = await Promise.all([inspectLocalWeb(), inspectLocalCli()])

		let upstream = { remoteMainFull: null, remoteMainShort: null, latestTag: null, checkError: null }
		let ghRelease = { latestTag: null, hasReleaseAsset: false, assetName: null, checksumName: null }
		let daemonCli = null
		let linkedMachines = Array.isArray(cachedSnapshot?.cli?.linkedMachines)
			? cachedSnapshot.cli.linkedMachines
			: []

		if (!skipRemote) {
			;[upstream, daemonCli, ghRelease] = await Promise.all([
				checkUpstreamGit(localWeb),
				queryDaemonCliUpdate(force),
				!localWeb.isGitRepo ? checkGitHubWebRelease(localWeb.repoSlug) : Promise.resolve(ghRelease)
			])
			if (!upstream.latestTag && ghRelease.latestTag) {
				upstream.latestTag = ghRelease.latestTag
			}
			// If `system.update.status` returned a stale cached check where `available` is false,
			// but upstream git already has a newer tag or commit than the running CLI, force-refresh
			// `system.update.check` on the daemon so the UI immediately shows the real CLI update!
			if (
				!force &&
				daemonCli &&
				!daemonCli.error &&
				daemonCli.available === false &&
				((upstream.latestTag &&
					daemonCli.current_version &&
					compareSemver(upstream.latestTag, daemonCli.current_version) > 0) ||
					(upstream.remoteMainShort &&
						daemonCli.current_revision &&
						daemonCli.current_revision !== 'unknown' &&
						upstream.remoteMainShort !== daemonCli.current_revision))
			) {
				const refreshed = await queryDaemonCliUpdate(true)
				if (refreshed && !refreshed.error) {
					daemonCli = refreshed
				}
			}
			linkedMachines = await inspectLinkedMachines(force, upstream)
		} else if (cachedSnapshot) {
			upstream = {
				remoteMainFull: cachedSnapshot.web?.latestHeadFull || null,
				remoteMainShort: cachedSnapshot.web?.latestRevision || null,
				latestTag: cachedSnapshot.web?.latestTag || null,
				checkError: cachedSnapshot.web?.checkError || null
			}
		}

		// Determine if origin/main has commits not present in local HEAD
		let webCommitBehind = false
		if (
			upstream.remoteMainFull &&
			localWeb.headFull &&
			upstream.remoteMainFull !== localWeb.headFull
		) {
			const alreadyMerged = await isCommitAlreadyInHead(upstream.remoteMainFull)
			webCommitBehind = !alreadyMerged
		}
		const webTagNewer = Boolean(
			upstream.latestTag && compareSemver(upstream.latestTag, localWeb.currentVersion) > 0
		)
		const webUpdateAvailable = webCommitBehind || webTagNewer
		const webSafety = evaluateWebUpdateSafety({
			isGitRepo: localWeb.isGitRepo,
			branch: localWeb.branch,
			dirty: localWeb.dirty,
			webDirty: localWeb.webDirty,
			hasReleaseAsset: ghRelease.hasReleaseAsset
		})
		const canRebuildLocal = Boolean(
			localWeb.isGitRepo && fs.existsSync(path.join(webDir, 'package.json'))
		)
		const updateMethod = !localWeb.isGitRepo
			? ghRelease.hasReleaseAsset
				? 'github_release'
				: 'manual'
			: webSafety.canAutoUpdate
				? 'git'
				: canRebuildLocal
					? 'rebuild'
					: 'manual'

		const webInfo = {
			currentVersion: localWeb.currentVersion,
			revision: localWeb.revision,
			headFull: localWeb.headFull,
			branch: localWeb.branch,
			dirty: localWeb.dirty,
			webDirty: localWeb.webDirty,
			isGitRepo: localWeb.isGitRepo,
			repoSlug: localWeb.repoSlug,
			latestVersion: webTagNewer ? upstream.latestTag : localWeb.currentVersion,
			latestTag: upstream.latestTag,
			latestRevision: upstream.remoteMainShort,
			latestHeadFull: upstream.remoteMainFull,
			updateAvailable: webUpdateAvailable,
			canAutoUpdate: webSafety.canAutoUpdate,
			canRebuildLocal,
			updateMethod,
			blockedReason: webSafety.blockedReason,
			checkError: upstream.checkError,
			checkedAt: skipRemote ? cachedSnapshot?.web?.checkedAt || null : nowIso
		}

		// Merge daemon CLI update info (if CLI agent's `system.update.*` RPCs are live) with local probe
		const cliCurrentVersion = daemonCli?.current_version || localCli.version || 'unknown'
		const cliRevision = daemonCli?.current_revision || localCli.revision || null
		let cliLatestTag = daemonCli?.latest_version || null
		if (
			upstream.latestTag &&
			(!cliLatestTag || compareSemver(upstream.latestTag, cliLatestTag) > 0) &&
			compareSemver(upstream.latestTag, cliCurrentVersion) > 0
		) {
			cliLatestTag = upstream.latestTag
		}
		const daemonAvailFlag =
			typeof daemonCli?.available === 'boolean'
				? daemonCli.available
				: typeof daemonCli?.update_available === 'boolean'
					? daemonCli.update_available
					: null
		const cliTagNewer = Boolean(cliLatestTag && compareSemver(cliLatestTag, cliCurrentVersion) > 0)
		const cliUpdateAvailable = Boolean(daemonAvailFlag) || cliTagNewer
		const daemonSupportsCliAutoUpdate = Boolean(
			daemonCli &&
				!daemonCli.error &&
				(daemonCli.can_auto_update !== false || daemonCli.supported !== false)
		)

		const linkedUpdatable = linkedMachines.filter((m) => m.online && !m.blockedByPolicy && m.updateAvailable)
		const fleetUpdateAvailable = cliUpdateAvailable || linkedUpdatable.length > 0
		const updatableMachineCount = (cliUpdateAvailable ? 1 : 0) + linkedUpdatable.length

		const cliInfo = {
			currentVersion: cliCurrentVersion,
			revision: cliRevision,
			latestVersion: cliLatestTag || cliCurrentVersion,
			latestRevision: daemonCli?.latest_revision || upstream.remoteMainShort || null,
			updateAvailable: cliUpdateAvailable,
			fleetUpdateAvailable,
			updatableMachineCount,
			linkedMachines,
			canAutoUpdate: daemonSupportsCliAutoUpdate || linkedUpdatable.length > 0,
			rpcSupported: Boolean(daemonCli && !daemonCli.error),
			source: daemonCli?.source || null,
			phase: daemonCli?.phase || null,
			releaseUrl: daemonCli?.release_url || null,
			rollbackAvailable: Boolean(daemonCli?.rollback_available),
			blockedReason:
				daemonCli?.blocked_reason ||
				(!daemonSupportsCliAutoUpdate
					? 'Upgrade from terminal with `lattice upgrade` once installed on this host.'
					: null),
			checkError: daemonCli?.error || null,
			checkedAt: daemonCli?.checked_at || (skipRemote ? cachedSnapshot?.cli?.checkedAt || null : nowIso),
			binaryMtimeMs: localCli.binaryMtimeMs
		}

		// Persist & detect "just updated" notices
		const persisted = readPersistedState()
		const newJustUpdated = detectJustUpdated(
			persisted,
			{ version: webInfo.currentVersion, revision: webInfo.revision },
			{
				version: cliInfo.currentVersion !== 'unknown' ? cliInfo.currentVersion : null,
				revision: cliInfo.revision,
				binaryMtimeMs: cliInfo.binaryMtimeMs
			},
			nowIso
		)

		const cutoffMs = nowMs - JUST_UPDATED_RETENTION_MS
		const mergedRecent = [...newJustUpdated, ...(Array.isArray(persisted.recentNotices) ? persisted.recentNotices : [])]
			.filter((n) => {
				if (!n || !n.key) return false
				const t = n.createdAt ? Date.parse(n.createdAt) : nowMs
				return !Number.isFinite(t) || t >= cutoffMs
			})
			.reduce((acc, item) => {
				if (!acc.some((x) => x.key === item.key)) acc.push(item)
				return acc
			}, [])
			.slice(0, 12)

		const nextPersisted = {
			...persisted,
			lastWebVersion: webInfo.currentVersion,
			lastWebRevision: webInfo.revision,
			lastCliVersion: cliInfo.currentVersion !== 'unknown' ? cliInfo.currentVersion : persisted.lastCliVersion || null,
			lastCliRevision: cliInfo.revision || persisted.lastCliRevision || null,
			lastCliBinaryMtimeMs: cliInfo.binaryMtimeMs || persisted.lastCliBinaryMtimeMs || null,
			recentNotices: mergedRecent,
			ackedNoticeKeys: Array.isArray(persisted.ackedNoticeKeys) ? persisted.ackedNoticeKeys.slice(-64) : [],
			lastCheckedAt: skipRemote ? persisted.lastCheckedAt || null : nowIso
		}
		writePersistedState(nextPersisted)

		const notices = buildUpdateNotices({
			web: webInfo,
			cli: cliInfo,
			recentNotices: mergedRecent,
			ackedKeys: nextPersisted.ackedNoticeKeys
		})

		const snapshot = {
			web: webInfo,
			cli: cliInfo,
			install: { ...installState },
			notices,
			unreadCount: notices.filter((n) => n.unread).length,
			hasUpdate: Boolean(webInfo.updateAvailable || cliInfo.fleetUpdateAvailable || cliInfo.updateAvailable),
			checkedAt: nextPersisted.lastCheckedAt
		}
		cachedSnapshot = snapshot
		if (!skipRemote) lastCheckedMs = nowMs
		return snapshot
	}

	async function check({ force = false } = {}) {
		const nowMs = nowFn()
		if (!force && cachedSnapshot && nowMs - lastCheckedMs < checkTtlMs) {
			return {
				...cachedSnapshot,
				install: { ...installState }
			}
		}
		if (inFlightCheck) return inFlightCheck
		inFlightCheck = buildSnapshot({ force, skipRemote: false }).finally(() => {
			inFlightCheck = null
		})
		return inFlightCheck
	}

	async function getStatus() {
		if (cachedSnapshot && nowFn() - lastCheckedMs < checkTtlMs) {
			return {
				...cachedSnapshot,
				install: { ...installState }
			}
		}
		// Trigger fresh check if never checked or stale
		return check({ force: false })
	}

	function ack({ keys = null } = {}) {
		const persisted = readPersistedState()
		const currentNotices = cachedSnapshot?.notices || []
		const toAck = Array.isArray(keys) && keys.length > 0 ? keys : currentNotices.map((n) => n.key)
		const ackSet = new Set(Array.isArray(persisted.ackedNoticeKeys) ? persisted.ackedNoticeKeys : [])
		for (const k of toAck) {
			if (k) ackSet.add(String(k))
		}
		const ackedNoticeKeys = Array.from(ackSet).slice(-128)
		// Marking read removes all acknowledged messages from the queue cleanly!
		const remainingRecent = (Array.isArray(persisted.recentNotices) ? persisted.recentNotices : []).filter(
			(n) => n && n.key && !ackSet.has(String(n.key))
		)
		writePersistedState({ ...persisted, recentNotices: remainingRecent, ackedNoticeKeys })
		if (cachedSnapshot) {
			const notices = buildUpdateNotices({
				web: cachedSnapshot.web,
				cli: cachedSnapshot.cli,
				recentNotices: remainingRecent,
				ackedKeys: ackedNoticeKeys
			})
			cachedSnapshot = {
				...cachedSnapshot,
				notices,
				unreadCount: notices.filter((n) => n.unread).length
			}
		}
		return cachedSnapshot
	}

	async function runBuildStep() {
		const atomicScript = path.join(webDir, 'scripts', 'build-atomic.mjs')
		if (fs.existsSync(atomicScript)) {
			await execCmd(process.execPath || 'node', ['scripts/build-atomic.mjs'], {
				cwd: webDir,
				timeoutMs: BUILD_TIMEOUT_MS
			})
			return
		}
		await execCmd('npm', ['run', 'build'], {
			cwd: webDir,
			timeoutMs: BUILD_TIMEOUT_MS
		})
	}

	async function runWebLocalRebuild() {
		if (!fs.existsSync(path.join(webDir, 'package.json'))) {
			return {
				ok: false,
				status: 409,
				error: 'Web UI source directory is not available for local rebuild.'
			}
		}
		installState = {
			active: true,
			target: 'web',
			phase: 'building',
			message: 'Rebuilding Lattice Web UI atomically…',
			error: null,
			startedAt: new Date(nowFn()).toISOString(),
			finishedAt: null
		}
		;(async () => {
			try {
				await runBuildStep()
				installState = {
					...installState,
					active: true,
					phase: 'restarting',
					message: 'Restarting Lattice Web UI service…',
					finishedAt: new Date(nowFn()).toISOString()
				}
				onRestart()
			} catch (err) {
				installState = {
					...installState,
					active: false,
					phase: 'failed',
					message: null,
					error: err instanceof Error ? err.message : 'Web UI rebuild failed',
					finishedAt: new Date(nowFn()).toISOString()
				}
			}
		})()
		return {
			ok: true,
			status: 202,
			install: { ...installState }
		}
	}

	async function runWebReleaseUpdate(localWeb) {
		const rel = await checkGitHubWebRelease(localWeb.repoSlug)
		if (!rel.hasReleaseAsset || !rel.latestTag || !rel.assetName || !rel.checksumName) {
			return {
				ok: false,
				status: 409,
				error: 'No verified GitHub Release Web UI bundle available for this install.',
				blocked_reason: 'Web UI is not running from a git checkout and no release archive was found.'
			}
		}
		installState = {
			active: true,
			target: 'web',
			phase: 'pulling',
			message: `Downloading Lattice Web UI v${rel.latestTag} release bundle…`,
			error: null,
			startedAt: new Date(nowFn()).toISOString(),
			finishedAt: null
		}
		;(async () => {
			const stageTmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-web-release-'))
			try {
				fs.chmodSync(stageTmp, 0o700)
				const tag = `v${rel.latestTag}`
				await execCmd(
					'gh',
					[
						'release',
						'download',
						tag,
						'--repo',
						localWeb.repoSlug || DEFAULT_UPDATE_REPO,
						'--pattern',
						rel.assetName,
						'--pattern',
						rel.checksumName,
						'--dir',
						stageTmp,
						'--clobber'
					],
					{ cwd: stageTmp, timeoutMs: 90_000 }
				)
				const tarPath = path.join(stageTmp, rel.assetName)
				const shaPath = path.join(stageTmp, rel.checksumName)
				verifySha256Content(
					fs.readFileSync(tarPath),
					fs.readFileSync(shaPath, 'utf8'),
					rel.assetName
				)
				const listRes = await execCmd('tar', ['-tzf', tarPath], {
					cwd: stageTmp,
					timeoutMs: 15_000
				})
				validateTarEntries(listRes.stdout)
				const extractDir = path.join(stageTmp, 'extracted')
				fs.mkdirSync(extractDir, { recursive: true, mode: 0o700 })
				await execCmd('tar', ['-xzf', tarPath, '-C', extractDir], {
					cwd: stageTmp,
					timeoutMs: 30_000
				})
				const stagedBuild = path.join(extractDir, 'build')
				if (!fs.existsSync(path.join(stagedBuild, 'handler.js'))) {
					throw new Error('Release bundle is missing build/handler.js')
				}
				const buildIdFile = path.join(stagedBuild, '.lattice-build-id')
				if (!fs.existsSync(buildIdFile)) {
					fs.writeFileSync(
						buildIdFile,
						`rel-${rel.latestTag}-${Date.now().toString(36)}\n`,
						'utf8'
					)
				}
				const prevLock = fs.existsSync(path.join(webDir, 'package-lock.json'))
					? fs.readFileSync(path.join(webDir, 'package-lock.json'), 'utf8')
					: ''
				const nextLock = fs.existsSync(path.join(extractDir, 'package-lock.json'))
					? fs.readFileSync(path.join(extractDir, 'package-lock.json'), 'utf8')
					: ''

				installState = {
					...installState,
					phase: 'installing',
					message: `Applying Lattice Web UI v${rel.latestTag}…`
				}
				const liveBuild = path.join(webDir, 'build')
				const backupBuild = path.join(webDir, 'build.prev')
				fs.rmSync(backupBuild, { recursive: true, force: true })
				const hadPrev = fs.existsSync(liveBuild)
				try {
					if (hadPrev) fs.renameSync(liveBuild, backupBuild)
					fs.cpSync(stagedBuild, liveBuild, { recursive: true })
					for (const name of fs.readdirSync(extractDir)) {
						if (name === 'build' || name === 'node_modules') continue
						if (name.endsWith('.mjs') || name === 'package.json' || name === 'package-lock.json') {
							fs.copyFileSync(path.join(extractDir, name), path.join(webDir, name))
						}
					}
				} catch (swapErr) {
					if (hadPrev && fs.existsSync(backupBuild)) {
						fs.rmSync(liveBuild, { recursive: true, force: true })
						fs.renameSync(backupBuild, liveBuild)
					}
					throw swapErr
				}
				fs.rmSync(backupBuild, { recursive: true, force: true })

				if (nextLock && nextLock !== prevLock) {
					await execCmd('npm', ['ci', '--no-audit', '--no-fund', '--omit=dev'], {
						cwd: webDir,
						timeoutMs: BUILD_TIMEOUT_MS
					})
				}

				installState = {
					...installState,
					active: true,
					phase: 'restarting',
					message: 'Restarting Lattice Web UI service…',
					finishedAt: new Date(nowFn()).toISOString()
				}
				onRestart()
			} catch (err) {
				installState = {
					...installState,
					active: false,
					phase: 'failed',
					message: null,
					error: err instanceof Error ? err.message : 'Web UI release update failed',
					finishedAt: new Date(nowFn()).toISOString()
				}
			} finally {
				fs.rmSync(stageTmp, { recursive: true, force: true })
			}
		})()

		return {
			ok: true,
			status: 202,
			install: { ...installState }
		}
	}

	async function runWebAutoUpdate({ strategy = 'auto' } = {}) {
		if (strategy === 'rebuild') {
			return runWebLocalRebuild()
		}
		const localWeb = await inspectLocalWeb()
		if (!localWeb.isGitRepo || strategy === 'release') {
			if (!localWeb.isGitRepo) {
				return runWebReleaseUpdate(localWeb)
			}
		}
		const safety = evaluateWebUpdateSafety({
			isGitRepo: localWeb.isGitRepo,
			branch: localWeb.branch,
			dirty: localWeb.dirty,
			webDirty: localWeb.webDirty
		})
		if (!safety.canAutoUpdate) {
			return {
				ok: false,
				status: 409,
				error: safety.blockedReason,
				blocked_reason: safety.blockedReason
			}
		}

		installState = {
			active: true,
			target: 'web',
			phase: 'pulling',
			message: 'Pulling latest Lattice Web UI from origin/main…',
			error: null,
			startedAt: new Date(nowFn()).toISOString(),
			finishedAt: null
		}

		// Run asynchronously so the HTTP 202 returns immediately and UI can poll progress cleanly
		;(async () => {
			try {
				const prevHead = localWeb.headFull
				await execCmd('git', ['pull', '--ff-only', 'origin', 'main'], {
					cwd: repoDir,
					timeoutMs: 60_000
				})
				const nextHeadRes = await execCmd('git', ['rev-parse', 'HEAD'], { cwd: repoDir })
				const nextHead = nextHeadRes.stdout.trim()

				let lockChanged = false
				const shaRe = /^[0-9a-f]{40}$/i
				if (prevHead && nextHead && prevHead !== nextHead && shaRe.test(prevHead) && shaRe.test(nextHead)) {
					try {
						const diffRes = await execCmd(
							'git',
							['diff', '--name-only', `${prevHead}..${nextHead}`, '--', 'web/package-lock.json'],
							{ cwd: repoDir }
						)
						lockChanged = diffRes.stdout.trim().length > 0
					} catch {
						lockChanged = false
					}
				}

				if (lockChanged) {
					installState = {
						...installState,
						phase: 'installing',
						message: 'Installing updated Web UI dependencies…'
					}
					await execCmd('npm', ['ci', '--no-audit', '--no-fund'], {
						cwd: webDir,
						timeoutMs: BUILD_TIMEOUT_MS
					})
				}

				installState = {
					...installState,
					phase: 'building',
					message: 'Building updated Lattice Web UI…'
				}
				await runBuildStep()

				installState = {
					...installState,
					active: true,
					phase: 'restarting',
					message: 'Restarting Lattice Web UI service…',
					finishedAt: new Date(nowFn()).toISOString()
				}
				onRestart()
			} catch (err) {
				installState = {
					...installState,
					active: false,
					phase: 'failed',
					message: null,
					error: err instanceof Error ? err.message : 'Web UI update failed',
					finishedAt: new Date(nowFn()).toISOString()
				}
			}
		})()

		return {
			ok: true,
			status: 202,
			install: { ...installState }
		}
	}

	async function upgradeLinkedMachines(linkedStates = null) {
		const states = Array.isArray(linkedStates) ? linkedStates : []
		if (states.length === 0 || typeof dispatchMachineRpc !== 'function') return []
		// Only target connected linked machines that actually need a CLI update!
		const targets = states.filter((m) => m.online && (m.updateAvailable || m.blockedByPolicy))
		if (targets.length === 0) return []
		return Promise.all(
			targets.map(async (m) => {
				if (m.blockedByPolicy) {
					return {
						id: m.id,
						name: m.name || m.id,
						status: 'blocked_by_policy',
						policy_key: 'system_remote_upgrade',
						message: m.blockedReason || 'Blocked by local policy (system_remote_upgrade=off)'
					}
				}
				try {
					const res = await dispatchMachineRpc(m.id, 'system.update.install', {})
					if (res?.phase === 'failed' || res?.phase === 'rolled_back') {
						return {
							id: m.id,
							name: m.name || m.id,
							status: 'failed',
							message: res?.error || `Update ${res.phase}`
						}
					}
					return {
						id: m.id,
						name: m.name || m.id,
						status: res?.phase === 'restarting' ? 'restarting' : res?.available === false ? 'up_to_date' : 'updated',
						message:
							res?.phase === 'restarting'
								? 'Restarting upgraded CLI…'
								: res?.available === false
									? 'Up to date'
									: 'CLI upgraded'
					}
				} catch (err) {
					if (isRemoteUpgradePolicyDenied(err)) {
						return {
							id: m.id,
							name: m.name || m.id,
							status: 'blocked_by_policy',
							policy_key: 'system_remote_upgrade',
							message: 'Blocked by local policy (system_remote_upgrade=off)'
						}
					}
					return {
						id: m.id,
						name: m.name || m.id,
						status: 'failed',
						message: err instanceof Error ? err.message : 'Remote upgrade failed'
					}
				}
			})
		)
	}

	async function runCliAutoUpdate() {
		if (typeof dispatchRpc === 'function') {
			const snap = cachedSnapshot || (await check({ force: false }))
			const localNeedsUpdate = Boolean(snap?.cli?.updateAvailable)
			const linkedStates = Array.isArray(snap?.cli?.linkedMachines) ? snap.cli.linkedMachines : []
			const linkedUpdatableCount = linkedStates.filter(
				(m) => m.online && !m.blockedByPolicy && m.updateAvailable
			).length
			if (!localNeedsUpdate && linkedUpdatableCount === 0) {
				return {
					ok: true,
					status: 200,
					install: {
						active: false,
						target: 'cli',
						phase: 'up_to_date',
						message: 'All allowed connected machines are already up to date.',
						error: null,
						startedAt: new Date(nowFn()).toISOString(),
						finishedAt: new Date(nowFn()).toISOString(),
						machineResults: linkedStates
							.filter((m) => m.blockedByPolicy)
							.map((m) => ({
								id: m.id,
								name: m.name,
								status: 'blocked_by_policy',
								policy_key: 'system_remote_upgrade',
								message: m.blockedReason || 'Blocked by local policy (system_remote_upgrade=off)'
							}))
					},
					machineResults: []
				}
			}
			const totalTargets = (localNeedsUpdate ? 1 : 0) + linkedUpdatableCount
			installState = {
				active: true,
				target: 'cli',
				phase: 'installing',
				message:
					totalTargets > 1
						? `Updating Lattice CLI on ${totalTargets} outdated machines…`
						: linkedUpdatableCount === 1 && !localNeedsUpdate
							? 'Updating Lattice CLI on 1 linked machine…'
							: 'Updating Lattice CLI & daemon…',
				error: null,
				startedAt: new Date(nowFn()).toISOString(),
				finishedAt: null,
				machineResults: []
			}
			try {
				const [localRes, linkedResults] = await Promise.all([
					localNeedsUpdate
						? dispatchRpc('system.update.install', {}).catch((err) => ({ __rpcError: err }))
						: Promise.resolve({ skipped_up_to_date: true }),
					upgradeLinkedMachines(linkedStates)
				])
				lastCheckedMs = 0
				if (localRes?.__rpcError) {
					const err = localRes.__rpcError
					if (isRpcMethodMissing(err) && linkedResults.length === 0) {
						installState = { ...installState, active: false, phase: 'idle', message: null }
					} else {
						installState = {
							...installState,
							active: false,
							phase: 'failed',
							message: null,
							error: err instanceof Error ? err.message : 'CLI update failed',
							finishedAt: new Date(nowFn()).toISOString(),
							machineResults: linkedResults
						}
						return {
							ok: false,
							status: 409,
							error: installState.error,
							install: { ...installState },
							machineResults: linkedResults
						}
					}
				}
				if (!localRes?.__rpcError) {
					if (localRes?.phase === 'failed' || localRes?.phase === 'rolled_back') {
						installState = {
							...installState,
							active: false,
							phase: 'failed',
							message: null,
							error: localRes?.error || `CLI update ${localRes.phase}`,
							finishedAt: new Date(nowFn()).toISOString(),
							machineResults: linkedResults
						}
						return {
							ok: false,
							status: 409,
							error: installState.error,
							install: { ...installState },
							result: localRes,
							machineResults: linkedResults
						}
					}
					const restarting =
						localRes?.phase === 'restarting' ||
						linkedResults.some((r) => r.status === 'restarting')
					const blockedCount = linkedResults.filter((r) => r.status === 'blocked_by_policy').length
					const updatedLinkedCount = linkedResults.filter(
						(r) => r.status === 'updated' || r.status === 'restarting'
					).length
					const parts = []
					if (restarting) parts.push('Restarting upgraded CLI…')
					else parts.push('Lattice CLI upgraded.')
					if (updatedLinkedCount > 0) {
						parts.push(`${updatedLinkedCount} linked updated`)
					}
					if (blockedCount > 0) {
						parts.push(`${blockedCount} skipped by policy`)
					}
					installState = {
						...installState,
						active: restarting,
						phase: restarting ? 'restarting' : 'up_to_date',
						message: parts.join(' · '),
						finishedAt: restarting ? null : new Date(nowFn()).toISOString(),
						machineResults: linkedResults
					}
					if (restarting) {
						setTimeout(() => {
							if (installState.target === 'cli' && installState.phase === 'restarting') {
								installState = {
									...installState,
									active: false,
									phase: 'up_to_date',
									message: parts.join(' · ').replace('Restarting upgraded CLI…', 'Lattice CLI upgraded.'),
									finishedAt: new Date(nowFn()).toISOString()
								}
							}
							void check({ force: true }).catch(() => {})
						}, 4500)
					} else {
						void check({ force: true }).catch(() => {})
					}
					return {
						ok: true,
						status: restarting ? 202 : 200,
						install: { ...installState },
						result: localRes,
						machineResults: linkedResults
					}
				}
			} catch (err) {
				if (!isRpcMethodMissing(err)) {
					installState = {
						...installState,
						active: false,
						phase: 'failed',
						message: null,
						error: err instanceof Error ? err.message : 'CLI update failed',
						finishedAt: new Date(nowFn()).toISOString()
					}
					return {
						ok: false,
						status: 409,
						error: installState.error,
						install: { ...installState }
					}
				}
				installState = { ...installState, active: false, phase: 'idle', message: null }
			}
		}

		// Fallback: probe whether `lattice upgrade` CLI command exists
		const cliBin = resolveCliBinary()
		try {
			await execCmd(cliBin, ['upgrade', '--help'], { cwd: repoDir, timeoutMs: 4000 })
		} catch {
			return {
				ok: false,
				status: 409,
				error:
					'Lattice CLI auto-upgrade (`lattice upgrade`) is not available on this host binary yet.'
			}
		}

		installState = {
			active: true,
			target: 'cli',
			phase: 'installing',
			message: 'Running `lattice upgrade`…',
			error: null,
			startedAt: new Date(nowFn()).toISOString(),
			finishedAt: null
		}

		;(async () => {
			try {
				await execCmd(cliBin, ['upgrade', '--yes'], {
					cwd: repoDir,
					timeoutMs: BUILD_TIMEOUT_MS
				})
				lastCheckedMs = 0
				installState = {
					...installState,
					active: false,
					phase: 'up_to_date',
					message: 'Lattice CLI upgraded successfully.',
					finishedAt: new Date(nowFn()).toISOString()
				}
				await check({ force: true })
			} catch (err) {
				installState = {
					...installState,
					active: false,
					phase: 'failed',
					message: null,
					error: err instanceof Error ? err.message : 'CLI upgrade failed',
					finishedAt: new Date(nowFn()).toISOString()
				}
			}
		})()

		return { ok: true, status: 202, install: { ...installState } }
	}

	let installPreparing = false

	async function install({ target = 'web', strategy = 'auto' } = {}) {
		if (installPreparing || installState.active) {
			return {
				ok: false,
				status: 409,
				error: `Update already in progress (${installState.phase || 'starting'}).`,
				install: { ...installState }
			}
		}
		if (target !== 'cli' && target !== 'web') {
			return { ok: false, status: 400, error: `Unknown update target: ${target}` }
		}
		installPreparing = true
		try {
			if (target === 'cli') return await runCliAutoUpdate()
			return await runWebAutoUpdate({ strategy })
		} finally {
			installPreparing = false
		}
	}

	// Prime once in background on startup (non-blocking) so initial badge & "just updated" notice are ready immediately
	function startBackgroundWarmup() {
		void buildSnapshot({ force: false, skipRemote: true }).catch(() => {})
		setTimeout(() => {
			void check({ force: false }).catch(() => {})
		}, 2500)
	}

	return {
		getStatus,
		check,
		ack,
		install,
		startBackgroundWarmup
	}
}
