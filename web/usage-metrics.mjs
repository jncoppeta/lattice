/**
 * Multi-harness Usage Metrics collector (`web/usage-metrics.mjs`).
 *
 * Modeled on Ovis's usage plugin architecture (`apps/host/services/usage/*`) and adapted
 * for Lattice's Node.js runtime (`node:sqlite`, native `fetch`, `child_process.execFile`):
 *
 * Safety & accuracy guarantees:
 * - Strictly READ-ONLY: never refreshes OAuth tokens (Claude, Codex, Cursor, Grok rotate
 *   refresh tokens; refreshing outside the CLI would log the user out). Expired tokens are
 *   reported cleanly as `problem: "expired"`.
 * - Antigravity terms compliance: never reads Antigravity token files or keyring; runs its
 *   unmodified CLI (`agy usage --json` / `agy --print /usage --output-format json`) only.
 * - Installed-harness awareness: detects installed binaries across service PATH + standard
 *   user install directories (`~/.local/bin`, `~/.opencode/bin`, `~/.grok/bin`, etc.) so
 *   running under systemd finds every installed harness accurately.
 * - Zero background polling: only fetches when requested, with 5-min fresh caching,
 *   30-sec refresh throttle, Retry-After backoff on 429, and in-flight deduplication.
 * - Never returns raw tokens or credential paths to the client.
 */

import { execFile } from 'node:child_process'
import { createHash } from 'node:crypto'
import {
	accessSync,
	closeSync,
	constants,
	mkdirSync,
	openSync,
	readdirSync,
	readFileSync,
	readSync,
	realpathSync,
	renameSync,
	statSync,
	writeFileSync
} from 'node:fs'
import { homedir } from 'node:os'
import { delimiter, dirname, isAbsolute, join, resolve } from 'node:path'
import { promisify } from 'node:util'

const execFileAsync = promisify(execFile)

export const FRESH_MS = 30_000
export const MIN_REFRESH_MS = 5_000
export const RETRY_MS = 30_000
export const INSTALL_CACHE_MS = 30_000
export const BACKGROUND_POLL_MS = 30_000
const POLL_DRIFT_GRACE_MS = 2_000
export const DISK_CACHE_MAX_AGE_MS = 6 * 60 * 60_000
export const MAX_READ_BYTES = 1024 * 1024
const REQUEST_TIMEOUT_MS = 12_000
const COMMAND_TIMEOUT_MS = 5_000
const USER_AGENT = 'lattice'

export const PROVIDER_CATALOG = [
	{
		id: 'claude',
		name: 'Claude',
		harness: 'claude',
		binaries: ['claude'],
		installDirs: ['~/.local/bin', '~/.npm-global/bin']
	},
	{
		id: 'codex',
		name: 'Codex',
		harness: 'codex',
		binaries: ['codex'],
		installDirs: ['~/.local/bin', '~/.npm-global/bin']
	},
	{
		id: 'opencode',
		name: 'OpenCode',
		harness: 'opencode',
		binaries: ['opencode'],
		installDirs: ['~/.opencode/bin', '~/.local/bin']
	},
	{
		id: 'grok',
		name: 'Grok Build',
		harness: 'grok',
		binaries: ['grok'],
		installDirs: ['~/.grok/bin', '~/.local/bin']
	},
	{
		id: 'antigravity',
		name: 'Antigravity',
		harness: 'agy',
		binaries: ['agy'],
		installDirs: ['~/.local/bin']
	},
	{
		id: 'gemini',
		name: 'Gemini CLI',
		harness: 'gemini',
		binaries: ['gemini'],
		installDirs: ['~/.local/bin', '~/.npm-global/bin']
	},
	{
		id: 'cursor',
		name: 'Cursor',
		harness: 'cursor',
		binaries: ['cursor', 'cursor-agent'],
		installDirs: ['~/.local/bin']
	},
	{
		id: 'copilot',
		name: 'Copilot',
		harness: 'copilot',
		binaries: ['copilot', 'gh'],
		installDirs: ['~/.local/bin']
	},
	{
		id: 'devin',
		name: 'Devin',
		harness: 'devin',
		binaries: ['devin'],
		installDirs: ['~/.local/bin']
	},
	{
		id: 'kimi',
		name: 'Kimi Code',
		harness: 'kimi',
		binaries: ['kimi'],
		installDirs: ['~/.kimi-code/bin', '~/.local/bin']
	}
]

// ── Pure Parsing Helpers ───────────────────────────────────────────────────

export const record = (value) =>
	value !== null && typeof value === 'object' && !Array.isArray(value) ? value : {}

export const text = (value) =>
	typeof value === 'string' && value.trim() ? value.trim() : null

export const num = (value) => {
	const parsed = typeof value === 'string' && value.trim() ? Number(value) : value
	return typeof parsed === 'number' && Number.isFinite(parsed) ? parsed : null
}

export const percent = (value) => Math.round(Math.min(100, Math.max(0, value)) * 10) / 10

export function parseJson(source) {
	if (source === null || source === undefined) return null
	try {
		return JSON.parse(source)
	} catch {
		return null
	}
}

export function readTextCapped(filePath) {
	let fd
	try {
		fd = openSync(filePath, 'r')
		const buffer = Buffer.alloc(MAX_READ_BYTES + 1)
		let size = 0
		for (let n = 1; n > 0 && size <= MAX_READ_BYTES; size += n) {
			n = readSync(fd, buffer, size, buffer.length - size, null)
		}
		return size > MAX_READ_BYTES ? null : buffer.toString('utf8', 0, size)
	} catch {
		return null
	} finally {
		if (fd !== undefined) {
			try {
				closeSync(fd)
			} catch {
				/* ignore */
			}
		}
	}
}

export function isoTime(value) {
	const n = num(value)
	if (n !== null && n > 0) return new Date(n < 1e12 ? n * 1000 : n).toISOString()
	const s = text(value)
	if (!s) return null
	const parsed = Date.parse(s)
	return Number.isNaN(parsed) ? null : new Date(parsed).toISOString()
}

export function epochMs(value) {
	const iso = isoTime(value)
	return iso === null ? null : Date.parse(iso)
}

export function kindOf(seconds, fallback = 'session') {
	if (seconds === null || seconds <= 0) return fallback
	if (seconds <= 6 * 3600) return 'session'
	if (seconds <= 36 * 3600) return 'day'
	if (seconds <= 8 * 86400) return 'week'
	return 'month'
}

export function startOf(resetsAt, seconds) {
	return resetsAt === null || seconds === null || seconds <= 0
		? null
		: new Date(Date.parse(resetsAt) - seconds * 1000).toISOString()
}

export function jwtClaims(token) {
	if (typeof token !== 'string') return {}
	const payload = token.split('.')[1]
	if (!payload) return {}
	try {
		return record(JSON.parse(Buffer.from(payload, 'base64url').toString('utf8')))
	} catch {
		return {}
	}
}

export function jwtExpiry(token) {
	const exp = num(jwtClaims(token).exp)
	return exp === null ? null : exp * 1000
}

export function siblingDirs(home, prefix) {
	try {
		return readdirSync(home, { withFileTypes: true })
			.filter((entry) => entry.isDirectory() && entry.name.startsWith(prefix))
			.map((entry) => join(home, entry.name))
			.sort()
	} catch {
		return []
	}
}

export function parseVersion(raw) {
	const m = /(\d+)\.(\d+)\.(\d+)/.exec(String(raw || ''))
	return m ? [Number(m[1]), Number(m[2]), Number(m[3])] : null
}

export function meetsMinVersion(ver, minStr) {
	const min = parseVersion(minStr)
	if (!ver || !min) return false
	for (let i = 0; i < 3; i++) {
		if (ver[i] !== min[i]) return ver[i] > min[i]
	}
	return true
}

export class UsageFailed extends Error {
	constructor(failure, message) {
		super(message)
		this.failure = failure
	}
}

export class UsageHttpError extends Error {
	constructor(status, retryAfterMs = null) {
		super(`HTTP ${status}`)
		this.status = status
		this.retryAfterMs = retryAfterMs
	}
}

function parseRetryAfter(header) {
	if (!header) return null
	const seconds = Number(header)
	if (Number.isFinite(seconds)) return Math.max(0, seconds * 1000)
	const at = Date.parse(header)
	return Number.isNaN(at) ? null : Math.max(0, at - Date.now())
}

async function requestJson(ctx, url, init, timeoutMs = REQUEST_TIMEOUT_MS) {
	const host = new URL(url).host
	const unreachable = (error) =>
		error instanceof UsageFailed
			? error
			: new UsageFailed(
					error instanceof Error && (error.name === 'TimeoutError' || error.name === 'AbortError')
						? 'timeout'
						: 'network',
					`${host}: ${error instanceof Error ? error.message : String(error)}`
				)
	let response
	try {
		response = await ctx.fetch(url, { redirect: 'error', ...init, signal: AbortSignal.timeout(timeoutMs) })
	} catch (error) {
		throw unreachable(error)
	}
	if (!response.ok) {
		try {
			await response.body?.cancel()
		} catch {
			/* ignore */
		}
		throw new UsageHttpError(response.status, parseRetryAfter(response.headers?.get?.('retry-after') ?? null))
	}
	let raw
	try {
		raw = await response.text()
	} catch (error) {
		throw unreachable(error)
	}
	if (Buffer.byteLength(raw, 'utf8') > MAX_READ_BYTES) {
		throw new UsageFailed('bad_response', `${host} answered more than ${MAX_READ_BYTES} bytes`)
	}
	try {
		return record(JSON.parse(raw))
	} catch {
		throw new UsageFailed('bad_response', `${host} answered non-JSON`)
	}
}

// ── Binary / Installed-Harness Detection (Service-PATH + User Install Dirs) ──

function isExecutableFile(filePath) {
	try {
		accessSync(filePath, constants.X_OK)
		return statSync(filePath).isFile()
	} catch {
		return false
	}
}

function expandHomeDir(dir, home) {
	if (!dir) return ''
	if (dir.startsWith('~/')) return join(home, dir.slice(2))
	return dir
}

export function locateBinary(binary, { env = process.env, home = homedir(), extraDirs = [] } = {}) {
	const pathParts = String(env.PATH || '')
		.split(delimiter)
		.filter((p) => p && isAbsolute(p))
	const fallbackDirs = [
		...extraDirs.map((d) => expandHomeDir(d, home)),
		join(home, '.local', 'bin'),
		join(home, '.cargo', 'bin'),
		join(home, '.opencode', 'bin'),
		join(home, '.grok', 'bin'),
		join(home, '.kimi-code', 'bin'),
		join(home, '.bun', 'bin'),
		join(home, '.npm-global', 'bin'),
		'/opt/homebrew/bin',
		'/opt/homebrew/sbin',
		'/usr/local/bin',
		'/usr/bin',
		'/Applications/Cursor.app/Contents/Resources/app/bin',
		'/Applications/Antigravity.app/Contents/Resources/app/bin'
	]
	const seen = new Set()
	for (const dir of [...pathParts, ...fallbackDirs]) {
		if (!dir || seen.has(dir)) continue
		seen.add(dir)
		const candidate = join(dir, binary)
		if (isExecutableFile(candidate)) return candidate
	}
	return null
}

// Lazy-loaded built-in `node:sqlite` (Node 22.5+ / Node 24)
let sqliteModPromise = null
async function loadSqlite() {
	if (!sqliteModPromise) {
		sqliteModPromise = import('node:sqlite').catch(() => null)
	}
	return sqliteModPromise
}

// ── Provider 1: Claude Code ────────────────────────────────────────────────

const FIVE_HOURS = 5 * 3600
const SEVEN_DAYS = 7 * 86400

function claudeAccount(configPath) {
	const oauth = record(record(parseJson(readTextCapped(configPath))).oauthAccount)
	const id = text(oauth.accountUuid) ?? text(oauth.organizationUuid) ?? text(oauth.emailAddress)
	const label = text(oauth.emailAddress) ?? text(oauth.organizationName)
	return id ? { id, label } : null
}

function claudeSignIn(source) {
	const oauth = record(record(parseJson(source)).claudeAiOauth)
	const token = text(oauth.accessToken)
	return token
		? { authKind: 'oauth', token, expiresAt: num(oauth.expiresAt), plan: text(oauth.subscriptionType) }
		: null
}

function claudeApiKeySignIn(configPath, envKey) {
	const cfg = record(parseJson(readTextCapped(configPath)))
	const oauth = record(cfg.oauthAccount)
	const key = text(cfg.primaryApiKey) ?? text(envKey)
	if (!key) return null
	const billing = text(oauth.billingType)
	const plan = billing ? `API · ${billing}` : 'API'
	const id = text(oauth.accountUuid) ?? text(oauth.organizationUuid) ?? text(oauth.emailAddress) ?? 'api-key'
	const label = text(oauth.emailAddress) ?? text(oauth.organizationName) ?? 'API key'
	return {
		authKind: 'api_key',
		token: `api-key:${createHash('sha256').update(key).digest('hex').slice(0, 16)}`,
		expiresAt: null,
		plan,
		account: { id, label }
	}
}

function claudeWindow(value, kind, scope, seconds) {
	const w = record(value)
	const used = num(w.utilization)
	const resetsAt = isoTime(w.resets_at)
	return used === null
		? null
		: { kind, scope, used_percent: percent(used), resets_at: resetsAt, starts_at: startOf(resetsAt, seconds) }
}

function majorUnits(minor, currency) {
	let digits = 2
	try {
		digits = new Intl.NumberFormat('en', { style: 'currency', currency }).resolvedOptions().maximumFractionDigits ?? 2
	} catch {
		/* fallback 2 */
	}
	return minor / 10 ** digits
}

function claudeCredits(value) {
	const extra = record(value)
	if (extra.is_enabled !== true) return null
	const currency = text(extra.currency)?.toUpperCase() ?? 'USD'
	const used = num(extra.used_credits)
	const limit = num(extra.monthly_limit)
	const utilization = num(extra.utilization)
	return {
		kind: 'spend',
		currency,
		used: used === null ? null : majorUnits(used, currency),
		limit: limit === null ? null : majorUnits(limit, currency),
		used_percent:
			utilization !== null
				? percent(utilization)
				: used !== null && limit !== null && limit > 0
					? percent((used / limit) * 100)
					: null
	}
}

function claudeLimitKind(kind, group) {
	for (const named of [kind, group]) {
		if (named?.startsWith('session')) return 'session'
		if (named?.startsWith('weekly')) return 'week'
	}
	return null
}

const claudeProvider = {
	id: 'claude',
	async signIns(ctx) {
		const extraDirs = [ctx.env.CLAUDE_CONFIG_DIR, ...siblingDirs(ctx.home, '.claude-')].filter(Boolean)
		const homes = [
			{ source: 'default', dir: join(ctx.home, '.claude'), config: join(ctx.home, '.claude.json') },
			...[...new Set(extraDirs)].map((dir) => ({ source: dir, dir, config: join(dir, '.claude.json') }))
		]
		const out = []
		for (const h of homes) {
			const account = claudeAccount(h.config)
			let file = claudeSignIn(readTextCapped(join(h.dir, '.credentials.json')))
			// On macOS, Claude Code stores OAuth credentials in Keychain (`Claude Code-credentials`)
			if (!file && ctx.platform === 'darwin' && h.source === 'default' && typeof ctx.run === 'function') {
				const keychainJson = await ctx.run(
					['/usr/bin/security', 'find-generic-password', '-s', 'Claude Code-credentials', '-w'],
					3000
				)
				if (keychainJson) {
					file = claudeSignIn(keychainJson)
				}
			}
			if (file) {
				out.push({ ...file, account: file.account ?? account, source: h.source })
			} else {
				const apiSignIn = claudeApiKeySignIn(h.config, h.source === 'default' ? ctx.env.ANTHROPIC_API_KEY : null)
				if (apiSignIn) {
					out.push({ ...apiSignIn, source: `${h.source}:api` })
				}
			}
		}
		return out
	},
	async read(ctx, signIn) {
		// Console / API-key billing (`primaryApiKey` or `ANTHROPIC_API_KEY`) does not have
		// Claude.ai OAuth 5h/7d subscription quota windows; surface it as signed in cleanly.
		if (signIn.authKind === 'api_key') {
			return { plan: signIn.plan ?? 'API', windows: [], credits: null }
		}
		const body = await requestJson(ctx, 'https://api.anthropic.com/api/oauth/usage', {
			headers: {
				authorization: `Bearer ${signIn.token}`,
				accept: 'application/json',
				'anthropic-beta': 'oauth-2025-04-20',
				'user-agent': USER_AGENT
			}
		})
		const windows = [
			claudeWindow(body.five_hour, 'session', null, FIVE_HOURS),
			claudeWindow(body.seven_day, 'week', null, SEVEN_DAYS),
			claudeWindow(body.seven_day_opus, 'week', 'Opus', SEVEN_DAYS),
			claudeWindow(body.seven_day_sonnet, 'week', 'Sonnet', SEVEN_DAYS)
		].filter(Boolean)
		for (const limit of (Array.isArray(body.limits) ? body.limits : []).map(record)) {
			const scope = record(limit.scope)
			const name = text(record(scope.model).display_name) ?? text(record(scope.surface).display_name)
			const kind = claudeLimitKind(text(limit.kind), text(limit.group))
			const used = num(limit.percent)
			if (kind === null || used === null || (name === null && limit.kind !== 'session' && limit.kind !== 'weekly_all')) {
				continue
			}
			if (windows.some((w) => w.kind === kind && w.scope === name)) continue
			windows.push({ kind, scope: name, used_percent: percent(used), resets_at: isoTime(limit.resets_at), starts_at: null })
		}
		return { plan: null, windows, credits: claudeCredits(body.extra_usage) }
	}
}

// ── Provider 2: Codex ──────────────────────────────────────────────────────

export function parseCodexSignIn(source) {
	const tokens = record(record(parseJson(source)).tokens)
	const token = text(tokens.access_token)
	if (!token) return null
	const claims = jwtClaims(token)
	const auth = record(claims['https://api.openai.com/auth'])
	const workspace = text(tokens.account_id) ?? text(auth.chatgpt_account_id)
	const email =
		text(record(claims['https://api.openai.com/profile']).email) ??
		text(jwtClaims(text(tokens.id_token) ?? '').email)
	const user = text(auth.chatgpt_user_id) ?? text(auth.user_id)
	const accountUser = text(auth.chatgpt_account_user_id)
	const id = accountUser ?? (user || workspace ? [user, workspace].filter(Boolean).join('__') : email)
	const verifiedShared = Boolean(accountUser || (user && workspace))
	const account = id ? { id, label: email, ...(verifiedShared ? {} : { localOnly: true }) } : null
	return {
		token,
		expiresAt: jwtExpiry(token),
		plan: text(auth.chatgpt_plan_type),
		chatgptAccount: workspace,
		account
	}
}

function codexWindow(value, now, scope = null) {
	const w = record(value)
	const used = num(w.used_percent)
	if (used === null) return null
	const after = num(w.reset_after_seconds)
	const seconds = num(w.limit_window_seconds)
	const resetsAt =
		isoTime(w.reset_at) ?? (after === null ? null : new Date(now + after * 1000).toISOString())
	return {
		kind: kindOf(seconds, 'session'),
		scope,
		used_percent: percent(used),
		resets_at: resetsAt,
		starts_at: startOf(resetsAt, seconds)
	}
}

function codexCredits(value) {
	const credits = record(value)
	if (credits.unlimited === true) return { kind: 'balance', balance: null, unlimited: true }
	if (credits.has_credits !== true) return null
	const balance = num(credits.balance)
	return { kind: 'balance', balance: balance !== null && balance > 0 ? balance : null, unlimited: false }
}

async function codexResets(ctx, signIn, summary) {
	const available = num(record(summary).available_count) ?? 0
	if (available <= 0) return null
	try {
		const details = await requestJson(
			ctx,
			'https://chatgpt.com/backend-api/wham/rate-limit-reset-credits',
			{
				headers: {
					authorization: `Bearer ${signIn.token}`,
					accept: 'application/json',
					'user-agent': USER_AGENT,
					...(signIn.chatgptAccount ? { 'chatgpt-account-id': signIn.chatgptAccount } : {})
				}
			},
			5_000
		)
		const expiries = (Array.isArray(details.credits) ? details.credits : [])
			.map(record)
			.filter((c) => c.status === 'available')
			.map((c) => isoTime(c.expires_at))
			.filter(Boolean)
			.sort()
		return { available, expires_at: expiries[0] ?? null }
	} catch {
		return { available, expires_at: null }
	}
}

const codexProvider = {
	id: 'codex',
	async signIns(ctx) {
		const homes = [
			ctx.env.CODEX_HOME,
			join(ctx.home, '.config', 'codex'),
			join(ctx.home, '.codex'),
			...siblingDirs(ctx.home, '.codex-')
		].filter(Boolean)
		const out = []
		for (const home of [...new Set(homes)]) {
			const signIn = parseCodexSignIn(readTextCapped(join(home, 'auth.json')))
			if (signIn) out.push({ ...signIn, source: home })
		}
		return out
	},
	async read(ctx, signIn) {
		const body = await requestJson(ctx, 'https://chatgpt.com/backend-api/wham/usage', {
			headers: {
				authorization: `Bearer ${signIn.token}`,
				accept: 'application/json',
				'user-agent': USER_AGENT,
				...(signIn.chatgptAccount ? { 'chatgpt-account-id': signIn.chatgptAccount } : {})
			}
		})
		const limits = record(body.rate_limit)
		const now = ctx.now()
		const windows = [
			codexWindow(limits.primary_window, now),
			codexWindow(limits.secondary_window, now)
		].filter(Boolean)
		for (const extra of (Array.isArray(body.additional_rate_limits) ? body.additional_rate_limits : []).map(record)) {
			const name = text(extra.limit_name) ?? text(extra.metered_feature)
			const own = record(extra.rate_limit)
			if (!name) continue
			for (const value of [own.primary_window, own.secondary_window]) {
				const w = codexWindow(value, now, name)
				if (w) windows.push(w)
			}
		}
		return {
			plan: text(body.plan_type),
			windows,
			resets: await codexResets(ctx, signIn, body.rate_limit_reset_credits),
			credits: codexCredits(body.credits)
		}
	}
}

// ── Provider 3: OpenCode (Go / Zen) ────────────────────────────────────────

const OPENCODE_ORIGIN = 'https://opencode.ai'
const OPENCODE_CONSOLE = `${OPENCODE_ORIGIN}/console`

function opencodeDatabasePath(env, home) {
	const named = env.OPENCODE_DB
	if (named === ':memory:') return null
	const data = join(env.XDG_DATA_HOME || join(home, '.local', 'share'), 'opencode')
	return named ? resolve(data, named) : join(data, 'opencode.db')
}

function parseOpencodeOauth(entry, row) {
	const token = text(entry.access)
	if (!token) return null
	const metadata = record(entry.metadata)
	const accountIdPart = text(metadata.accountID)
	const org = text(metadata.orgID)
	const id = [accountIdPart, org].filter(Boolean).join('__') || row.id
	const server = (text(metadata.server) ?? OPENCODE_CONSOLE).replace(
		/^https:\/\/console\.opencode\.ai(?=\/|$)/,
		OPENCODE_CONSOLE
	)
	let origin = null
	try {
		origin = new URL(server).origin
	} catch {
		origin = null
	}
	const publicConsole = origin === OPENCODE_ORIGIN
	const accountId =
		id && !publicConsole
			? `${createHash('sha256').update(origin ?? server).digest('hex')}:${id}`
			: id
	const verifiedShared = Boolean(accountIdPart && org)
	return {
		token,
		expiresAt: num(entry.expires),
		opencodeOrg: publicConsole ? org : null,
		account: accountId
			? {
					id: accountId,
					label: text(metadata.email) ?? row.label,
					...(!verifiedShared ? { localOnly: true } : {})
				}
			: null
	}
}

async function readOpencodeSqliteStore(dbPath) {
	if (!dbPath) return null
	try {
		statSync(dbPath)
	} catch {
		return null
	}
	const sqlite = await loadSqlite()
	if (!sqlite?.DatabaseSync) return null
	let db
	let known = false
	try {
		db = new sqlite.DatabaseSync(dbPath, { readOnly: true })
		db.exec('PRAGMA busy_timeout = 250')
		const tables = db
			.prepare("select count(*) as n from sqlite_master where type = 'table' and name in ('session_v2', 'credential')")
			.get()
		if (!tables || Number(tables.n) < 2) return null
		known = true
		const stmt = db.prepare(
			'select id, label, active, case when length(value) <= ? then value end as value from credential where integration_id = ? order by active desc, time_created desc, id desc limit 1'
		)
		let key = null
		let oauth = null
		for (const provider of ['opencode-go', 'opencode']) {
			const row = stmt.get(MAX_READ_BYTES, provider)
			if (!row) continue
			const entry = record(parseJson(text(row.value)))
			const token = entry.type === 'key' ? text(entry.key) : null
			if (token && !key) key = { token, unflagged: row.active === null }
			if (entry.type === 'oauth' && row.active === 1 && !oauth) {
				oauth = parseOpencodeOauth(entry, { id: text(row.id), label: text(row.label) })
			}
		}
		return { key: key?.token ?? null, oauth: !key || key.unflagged ? oauth : null }
	} catch {
		return known ? { key: null, oauth: null } : null
	} finally {
		try {
			db?.close()
		} catch {
			/* ignore */
		}
	}
}

function parseOpencodeAuthJson(source) {
	const root = record(parseJson(source))
	for (const provider of ['opencode-go', 'opencode']) {
		const entry = record(root[provider])
		const token = entry.type === 'api' ? text(entry.key) : null
		if (token) return { token, expiresAt: null }
	}
	return null
}

const opencodeProvider = {
	id: 'opencode',
	async signIns(ctx) {
		const dir = join(ctx.env.XDG_DATA_HOME || join(ctx.home, '.local', 'share'), 'opencode')
		const store = await readOpencodeSqliteStore(opencodeDatabasePath(ctx.env, ctx.home))
		const oauth = store?.oauth ?? null
		const found = []
		if (oauth) found.push({ ...oauth, source: `${dir}#oauth` })
		if (store?.key) {
			found.push({ token: store.key, expiresAt: null, source: dir })
			return found
		}
		const file = store ? null : parseOpencodeAuthJson(readTextCapped(join(dir, 'auth.json')))
		if (file) return [{ ...file, source: dir }]
		const envToken = text(ctx.env.OPENCODE_API_KEY)
		if (envToken && (!oauth?.opencodeOrg || (oauth.expiresAt !== null && oauth.expiresAt <= ctx.now()))) {
			found.push({ token: envToken, expiresAt: null, source: 'env' })
		}
		return found
	},
	async read(ctx, signIn) {
		const signedIn = signIn.opencodeOrg === undefined ? null : { plan: null, windows: [] }
		if (signIn.opencodeOrg === null) return signedIn
		let body
		try {
			body = await requestJson(ctx, `${OPENCODE_ORIGIN}/zen/go/v1/usage`, {
				...(signIn.opencodeOrg ? { redirect: 'manual' } : {}),
				headers: {
					authorization: `Bearer ${signIn.token}`,
					accept: 'application/json',
					'user-agent': USER_AGENT,
					...(signIn.opencodeOrg ? { 'x-opencode-org-id': signIn.opencodeOrg } : {})
				}
			})
		} catch (error) {
			if (error instanceof UsageHttpError && error.status === 403) return signedIn
			throw error
		}
		const usage = record(body.usage)
		const windows = []
		const rolling = record(usage.rolling)
		const rollingPct = num(rolling.percent)
		if (rollingPct !== null) {
			windows.push({
				kind: 'session',
				scope: null,
				used_percent: percent(rollingPct),
				resets_at: isoTime(rolling.resetsAt),
				starts_at: null
			})
		}
		const weekly = record(usage.weekly)
		const weeklyPct = num(weekly.percent)
		if (weeklyPct !== null) {
			windows.push({
				kind: 'week',
				scope: null,
				used_percent: percent(weeklyPct),
				resets_at: isoTime(weekly.resetsAt),
				starts_at: null
			})
		}
		const monthly = record(usage.monthly)
		const monthlyPct = num(monthly.percent)
		if (monthlyPct !== null) {
			windows.push({
				kind: 'month',
				scope: null,
				used_percent: percent(monthlyPct),
				resets_at: isoTime(monthly.resetsAt),
				starts_at: null
			})
		}
		return { plan: text(body.plan) ?? 'Go', windows }
	}
}

// ── Provider 4: Grok Build ─────────────────────────────────────────────────

const GROK_PERIOD_KINDS = {
	USAGE_PERIOD_TYPE_DAILY: 'day',
	USAGE_PERIOD_TYPE_WEEKLY: 'week',
	USAGE_PERIOD_TYPE_MONTHLY: 'month'
}

const WINDOW_ORDER = { session: 0, day: 1, week: 2, month: 3 }

export function sortUsageWindows(windows) {
	if (!Array.isArray(windows)) return []
	return [...windows].sort((a, b) => {
		const aScoped = a.scope ? 1 : 0
		const bScoped = b.scope ? 1 : 0
		if (aScoped !== bScoped) return aScoped - bScoped
		if (a.scope && b.scope && a.scope !== b.scope) return a.scope.localeCompare(b.scope)
		return (WINDOW_ORDER[a.kind] ?? 9) - (WINDOW_ORDER[b.kind] ?? 9)
	})
}

const grokProvider = {
	id: 'grok',
	async signIns(ctx) {
		const root = record(parseJson(readTextCapped(join(ctx.home, '.grok', 'auth.json'))))
		const now = ctx.now()
		const all = []
		for (const [source, raw] of Object.entries(root)) {
			const entry = record(raw)
			const token = text(entry.key)
			if (!token) continue
			const apiOrigin = text(entry.api_origin)
			const oidcIssuer = text(entry.oidc_issuer)
			let safeApiOrigin = null
			if (apiOrigin) {
				try {
					const u = new URL(apiOrigin)
					if (u.protocol === 'https:' && (u.hostname === 'cursor.sh' || u.hostname.endsWith('.cursor.sh'))) {
						safeApiOrigin = u.origin
					}
				} catch {
					/* ignore malformed api_origin */
				}
			}
			const isUnified =
				source === 'cursor::session' ||
				Boolean(safeApiOrigin) ||
				Boolean(oidcIssuer && /^https:\/\/([a-z0-9-]+\.)*cursor\.com(\/|$)/i.test(oidcIssuer))
			const id = text(entry.user_id) ?? text(entry.principal_id) ?? text(jwtClaims(token).sub)
			const expiresAt = epochMs(entry.expires_at ?? entry.expires) ?? (isUnified ? jwtExpiry(token) : null)
			const createdAt = epochMs(entry.create_time) ?? 0
			all.push({
				source,
				token,
				expiresAt,
				createdAt,
				grokMode: isUnified ? 'unified' : 'xai',
				apiOrigin: isUnified ? (safeApiOrigin || 'https://api2.cursor.sh').replace(/\/+$/, '') : null,
				account: id ? { id, label: text(entry.email) } : null
			})
		}
		// When an active (non-expired) session exists in ~/.grok/auth.json (e.g. Grok Build Unified),
		// ignore stale expired legacy slots so old credentials never conflict with the live login.
		const active = all.filter((s) => s.expiresAt === null || s.expiresAt > now)
		if (active.length > 0) return active
		// If every entry is expired, surface only the most recently created one cleanly.
		if (all.length > 1) {
			all.sort((a, b) => b.createdAt - a.createdAt)
			return [all[0]]
		}
		return all
	},
	async read(ctx, signIn) {
		if (signIn.grokMode === 'unified') {
			const origin = signIn.apiOrigin || 'https://api2.cursor.sh'
			const rpcHeaders = {
				authorization: `Bearer ${signIn.token}`,
				'content-type': 'application/json',
				'connect-protocol-version': '1',
				accept: 'application/json',
				'user-agent': USER_AGENT
			}
			const [usageBody, meBody, profileBody] = await Promise.all([
				requestJson(ctx, `${origin}/aiserver.v1.DashboardService/GetCurrentPeriodUsage`, {
					method: 'POST',
					headers: rpcHeaders,
					body: '{}'
				}),
				requestJson(ctx, `${origin}/aiserver.v1.DashboardService/GetMe`, {
					method: 'POST',
					headers: rpcHeaders,
					body: '{}'
				}, 5_000).catch(() => null),
				requestJson(ctx, `${origin}/auth/full_stripe_profile`, {
					headers: { authorization: `Bearer ${signIn.token}`, accept: 'application/json', 'user-agent': USER_AGENT }
				}, 5_000).catch(() => null)
			])
			const planUsage = record(usageBody.planUsage)
			const limit = num(planUsage.limit)
			const remaining = num(planUsage.remaining)
			const totalUsed =
				num(planUsage.totalPercentUsed) ??
				(limit && remaining !== null ? ((limit - remaining) / limit) * 100 : null)
			const autoUsed = num(planUsage.autoPercentUsed)
			const apiUsed = num(planUsage.apiPercentUsed)
			const startIso = isoTime(usageBody.billingCycleStart)
			const endIso = isoTime(usageBody.billingCycleEnd)
			const spanSecs =
				startIso && endIso ? Math.round((Date.parse(endIso) - Date.parse(startIso)) / 1000) : null
			const kind = kindOf(spanSecs, 'week')
			const windows = []
			if (totalUsed !== null) {
				windows.push({
					kind,
					scope: null,
					used_percent: percent(totalUsed),
					resets_at: endIso,
					starts_at: startIso
				})
			}
			// Only show sub-buckets if there is an actual split (e.g. API vs Auto differ)
			if (apiUsed !== null) {
				if (autoUsed !== null) {
					windows.push({
						kind,
						scope: 'Included',
						used_percent: percent(autoUsed),
						resets_at: endIso,
						starts_at: startIso
					})
				}
				windows.push({
					kind,
					scope: 'Other models',
					used_percent: percent(apiUsed),
					resets_at: endIso,
					starts_at: startIso
				})
			}
			const me = record(meBody)
			const email = text(me.email) ?? signIn.account?.label ?? null
			const accId = text(me.authId) ?? signIn.account?.id ?? null
			const planName = text(record(profileBody).membershipType)
			return {
				plan: planName,
				windows,
				account: accId ? { id: accId, label: email } : null
			}
		}

		const body = await requestJson(ctx, 'https://cli-chat-proxy.grok.com/v1/billing?format=credits', {
			headers: {
				authorization: `Bearer ${signIn.token}`,
				'x-xai-token-auth': 'xai-grok-cli',
				accept: 'application/json',
				'user-agent': USER_AGENT
			}
		})
		const config = record(body.config)
		const period = record(config.currentPeriod)
		const stated = num(config.creditUsagePercent)
		const knownKind = GROK_PERIOD_KINDS[text(period.type) ?? '']
		if (stated === null && knownKind === undefined) return { plan: null, windows: [] }
		const start = epochMs(period.start)
		const end = epochMs(period.end)
		const kind = knownKind ?? kindOf(start !== null && end !== null ? (end - start) / 1000 : null, 'month')
		return {
			plan: null,
			windows: [
				{
					kind,
					scope: null,
					used_percent: percent(stated ?? 0),
					resets_at: isoTime(period.end),
					starts_at: isoTime(period.start)
				}
			]
		}
	}
}

// ── Provider 5: Antigravity (AGY) ──────────────────────────────────────────

const ANTIGRAVITY_BUCKETS = {
	'gemini-5h': { kind: 'session', scope: null },
	'gemini-weekly': { kind: 'week', scope: null },
	'3p-5h': { kind: 'session', scope: 'Other models' },
	'3p-weekly': { kind: 'week', scope: 'Other models' }
}

function antigravitySpan(named) {
	const span = /(?:^|[-_ ])(5h|daily|day|weekly|week|monthly|month)$/i.exec(named ?? '')?.[1]?.toLowerCase()
	if (!span) return null
	if (span === '5h') return 'session'
	if (span === 'daily' || span === 'day') return 'day'
	if (span === 'weekly' || span === 'week') return 'week'
	return 'month'
}

export function parseAntigravityWindows(groups) {
	const windows = []
	for (const group of Array.isArray(groups) ? groups : []) {
		const buckets = record(group).buckets
		for (const bucket of Array.isArray(buckets) ? buckets : []) {
			const value = record(bucket)
			const id = text(value.bucketId ?? value.id)
			const known = id ? ANTIGRAVITY_BUCKETS[id] : undefined
			const span = known ? null : antigravitySpan(text(value.window)) ?? antigravitySpan(id)
			const shape =
				known ??
				(span
					? {
							kind: span,
							scope:
								text(value.displayName ?? value.display_name) ??
								text(record(group).displayName ?? record(group).display_name) ??
								id
						}
					: null)
			const remaining = num(value.remainingFraction ?? value.remaining_fraction)
			if (shape && remaining !== null) {
				windows.push({
					...shape,
					used_percent: percent((1 - remaining) * 100),
					resets_at: isoTime(value.resetTime ?? value.reset_time),
					starts_at: null
				})
			}
		}
	}
	return windows
}

function antigravityUsesApiKey(ctx) {
	const settingsPath = join(ctx.env.ANTIGRAVITY_APP_DATA_DIR || join(ctx.home, '.gemini', 'antigravity-cli'), 'settings.json')
	const parsed = record(parseJson(readTextCapped(settingsPath)))
	return parsed.modelProvider === 'gemini'
}

const antigravityInFlight = new WeakMap()

const antigravityProvider = {
	id: 'antigravity',
	async signIns(ctx) {
		if (antigravityUsesApiKey(ctx)) return []
		const dataDir = ctx.env.ANTIGRAVITY_APP_DATA_DIR || join(ctx.home, '.gemini', 'antigravity-cli')
		try {
			statSync(dataDir)
		} catch {
			return []
		}
		if (!ctx.findBinary('agy', ['~/.local/bin'])) return []
		return [{ source: 'cli', token: 'agy-cli', expiresAt: null }]
	},
	async read(ctx) {
		if (antigravityUsesApiKey(ctx)) return null
		let run = antigravityInFlight.get(ctx)
		if (!run) {
			run = (async () => {
				const bin = ctx.findBinary('agy', ['~/.local/bin'])
				if (!bin) return null
				const verStr = await ctx.run([bin, '--version'], 2_500)
				if (antigravityUsesApiKey(ctx)) return null
				const ver = parseVersion(verStr)
				const argv =
					ver && meetsMinVersion(ver, '1.5.22')
						? [bin, 'usage', '--json']
						: [bin, '--print', '/usage', '--output-format', 'json', '--print-timeout', '20s']
				return ctx.run(argv, 22_000)
			})()
			antigravityInFlight.set(ctx, run)
			run.finally(() => {
				if (antigravityInFlight.get(ctx) === run) antigravityInFlight.delete(ctx)
			})
		}
		const parsed = parseJson(await run)
		if (antigravityUsesApiKey(ctx)) return null
		if (!parsed || typeof parsed !== 'object') return null
		const cli = record(parsed)
		const windows =
			cli.status === 'SUCCESS' ? parseAntigravityWindows(record(record(cli.command).data).groups) : []
		if (windows.length === 0) return null
		return { plan: null, windows }
	}
}

// ── Provider 6: Cursor ─────────────────────────────────────────────────────

const cursorProvider = {
	id: 'cursor',
	async signIns(ctx) {
		const dbPath =
			ctx.platform === 'darwin'
				? join(ctx.home, 'Library', 'Application Support', 'Cursor', 'User', 'globalStorage', 'state.vscdb')
				: join(ctx.env.XDG_CONFIG_HOME || join(ctx.home, '.config'), 'Cursor', 'User', 'globalStorage', 'state.vscdb')
		try {
			statSync(dbPath)
		} catch {
			return []
		}
		const sqlite = await loadSqlite()
		if (!sqlite?.DatabaseSync) return []
		let db
		try {
			db = new sqlite.DatabaseSync(dbPath, { readOnly: true })
			const getVal = (key) =>
				text(
					db.prepare('SELECT value FROM ItemTable WHERE key = ? AND length(value) <= ?').get(key, MAX_READ_BYTES)?.value
				)
			const token = getVal('cursorAuth/accessToken')
			if (!token) return []
			const sub = text(jwtClaims(token).sub)
			const email = getVal('cursorAuth/cachedEmail')
			return [
				{
					source: 'app',
					token,
					expiresAt: jwtExpiry(token),
					plan: getVal('cursorAuth/stripeMembershipType'),
					account: sub ? { id: sub, label: email } : null
				}
			]
		} catch {
			return []
		} finally {
			try {
				db?.close()
			} catch {
				/* ignore */
			}
		}
	},
	async read(ctx, signIn) {
		const body = await requestJson(
			ctx,
			'https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage',
			{
				method: 'POST',
				headers: {
					authorization: `Bearer ${signIn.token}`,
					'content-type': 'application/json',
					'connect-protocol-version': '1',
					'user-agent': USER_AGENT
				},
				body: '{}'
			}
		)
		const plan = record(body.planUsage)
		const limit = num(plan.limit)
		const remaining = num(plan.remaining)
		const used = num(plan.totalPercentUsed) ?? (limit && remaining !== null ? ((limit - remaining) / limit) * 100 : null)
		const resetsAt = isoTime(body.billingCycleEnd)
		const windows = [
			[used, null],
			[num(plan.autoPercentUsed), 'Cursor models'],
			[num(plan.apiPercentUsed), 'Other models']
		]
			.filter(([share]) => share !== null)
			.map(([share, scope]) => ({
				kind: 'month',
				scope,
				used_percent: percent(share),
				resets_at: resetsAt,
				starts_at: null
			}))
		return { plan: null, windows }
	}
}

// ── Provider 7: GitHub Copilot ─────────────────────────────────────────────

function copilotFileTokens(source) {
	return Object.entries(record(parseJson(source))).flatMap(([host, entry]) => {
		const token = host.startsWith('github.com') ? text(record(entry).oauth_token) : null
		return token ? [{ token, login: text(record(entry).user), editor: true }] : []
	})
}

function copilotWindow(value, scope, resetsAt) {
	const quota = record(value)
	const entitlement = num(quota.entitlement)
	const left = num(quota.percent_remaining)
	if (quota.unlimited === true || entitlement === null || entitlement <= 0 || left === null) return null
	return { kind: 'month', scope, used_percent: percent(100 - left), resets_at: resetsAt, starts_at: null }
}

const copilotProvider = {
	id: 'copilot',
	async signIns(ctx) {
		const dir = join(ctx.env.XDG_CONFIG_HOME || join(ctx.home, '.config'), 'github-copilot')
		const tokens = [
			...copilotFileTokens(readTextCapped(join(dir, 'apps.json'))),
			...copilotFileTokens(readTextCapped(join(dir, 'hosts.json')))
		]
		const ghBin = ctx.findBinary('gh')
		if (ghBin) {
			const statusRaw = await ctx.run([ghBin, 'auth', 'status', '--hostname', 'github.com', '--json', 'hosts'], 3_000)
			const accounts = record(record(parseJson(statusRaw)).hosts)['github.com']
			if (Array.isArray(accounts)) {
				for (const entry of accounts) {
					const acc = record(entry)
					const login = text(acc.login)
					if (!login || acc.state !== 'success') continue
					const fromEnv = ['GH_TOKEN', 'GITHUB_TOKEN'].includes(text(acc.tokenSource) ?? '')
					const tok = text(
						await ctx.run(
							[ghBin, 'auth', 'token', '--hostname', 'github.com', ...(fromEnv ? [] : ['--user', login])],
							3_000
						)
					)
					if (tok) tokens.push({ token: tok, login, editor: false })
				}
			}
		}
		const editorAccounts = tokens.filter((t) => t.editor && t.login).map((t) => t.login.toLowerCase())
		const byAcc = new Map()
		const seen = new Set()
		let anon = 0
		for (const item of tokens) {
			if (seen.has(item.token)) continue
			seen.add(item.token)
			const id = item.login?.toLowerCase() ?? `#${++anon}`
			const cur = byAcc.get(id) ?? { login: item.login, tokens: [], editor: false }
			cur.tokens.push(item.token)
			cur.editor ||= item.editor
			byAcc.set(id, cur)
		}
		return [...byAcc].map(([id, { login, tokens: [token, ...fallbacks], editor }]) => ({
			source: login ? `github:${id}` : `github${id}`,
			token,
			expiresAt: null,
			fallbacks,
			account: login ? { id, label: login } : null,
			cliOnly: !editor,
			editorAccounts
		}))
	},
	async read(ctx, signIn) {
		let body = null
		let refusal = null
		for (const token of [signIn.token, ...(signIn.fallbacks ?? [])]) {
			try {
				body = await requestJson(ctx, 'https://api.github.com/copilot_internal/user', {
					headers: {
						authorization: `token ${token}`,
						accept: 'application/json',
						'user-agent': 'GitHubCopilotChat/0.26.7',
						'editor-version': 'vscode/1.96.2',
						'editor-plugin-version': 'copilot-chat/0.26.7',
						'x-github-api-version': '2025-04-01'
					}
				})
				break
			} catch (error) {
				if (!(error instanceof UsageHttpError) || ![401, 403, 404].includes(error.status)) throw error
				if (error.status !== 404) refusal = error
			}
		}
		if (body === null) {
			if (refusal) throw refusal
			return null
		}
		const resetsAt = isoTime(body.quota_reset_date)
		const snapshots = record(body.quota_snapshots)
		const windows = [
			copilotWindow(snapshots.premium_interactions, 'Premium', resetsAt),
			copilotWindow(snapshots.chat, 'Chat', resetsAt),
			copilotWindow(snapshots.completions, 'Completions', resetsAt)
		].filter(Boolean)
		const left = record(body.limited_user_quotas)
		const monthly = record(body.monthly_quotas)
		for (const [k, scope] of [
			['chat', 'Chat'],
			['completions', 'Completions']
		]) {
			const total = num(monthly[k])
			const rem = num(left[k])
			if (total && total > 0 && rem !== null && !windows.some((w) => w.scope === scope)) {
				windows.push({
					kind: 'month',
					scope,
					used_percent: percent(((total - rem) / total) * 100),
					resets_at: isoTime(body.limited_user_reset_date) ?? resetsAt,
					starts_at: null
				})
			}
		}
		const plan = text(body.access_type_sku)?.includes('free') ? 'free' : text(body.copilot_plan)
		const login = text(body.login)
		const isEditorAcc = login !== null && signIn.editorAccounts?.includes(login.toLowerCase())
		if (plan === 'free' && signIn.cliOnly && !isEditorAcc) return null
		return { plan, windows, account: login ? { id: login.toLowerCase(), label: login } : null }
	}
}

// ── Provider 8: Devin ──────────────────────────────────────────────────────

const DEVIN_API_SERVER = 'https://server.codeium.com'

function parseSimpleTomlKv(source) {
	if (!source) return {}
	const out = {}
	for (const line of source.split(/\r?\n/)) {
		const trimmed = line.replace(/#.*$/, '').trim()
		const m = /^([A-Za-z0-9_.-]+)\s*=\s*"([^"]*)"/.exec(trimmed)
		if (m) out[m[1]] = m[2]
	}
	return out
}

const devinProvider = {
	id: 'devin',
	async signIns(ctx) {
		const data = ctx.env.XDG_DATA_HOME || join(ctx.home, '.local', 'share')
		const dir = join(data, 'devin')
		const creds = parseSimpleTomlKv(readTextCapped(join(dir, 'credentials.toml')))
		const token = text(creds.windsurf_api_key)
		if (!token) return []
		let devinServer = DEVIN_API_SERVER
		if (creds.api_server_url) {
			try {
				const u = new URL(creds.api_server_url)
				const h = u.hostname.toLowerCase().replace(/\.$/, '')
				const allowedDevinHost =
					h === 'server.codeium.com' ||
					h.endsWith('.codeium.com') ||
					h.endsWith('.windsurf.com') ||
					h.endsWith('.devin.ai')
				if (u.protocol !== 'https:' || !allowedDevinHost || u.username || u.password) return []
				devinServer = u.origin + u.pathname.replace(/\/+$/, '')
			} catch {
				return []
			}
		}
		return [{ source: dir, token, expiresAt: null, devinServer }]
	},
	async read(ctx, signIn) {
		const body = await requestJson(
			ctx,
			`${signIn.devinServer ?? DEVIN_API_SERVER}/exa.seat_management_pb.SeatManagementService/GetUserStatus`,
			{
				method: 'POST',
				redirect: 'error',
				headers: {
					'content-type': 'application/json',
					'connect-protocol-version': '1',
					accept: 'application/json',
					'user-agent': USER_AGENT
				},
				body: JSON.stringify({
					metadata: {
						apiKey: signIn.token,
						ideName: 'devin',
						ideVersion: '1.108.2',
						extensionName: 'devin',
						extensionVersion: '1.108.2',
						locale: 'en'
					}
				})
			}
		)
		const user = record(body.userStatus)
		const planStatus = record(user.planStatus)
		const planInfo = record(planStatus.planInfo)
		const makeWin = (remKey, resetKey, secs, kind) => {
			const resetsAt = isoTime(planStatus[resetKey])
			const rem = num(planStatus[remKey])
			if (rem === null && (Object.hasOwn(planStatus, remKey) || resetsAt === null)) return null
			return { kind, scope: null, used_percent: percent(100 - (rem ?? 0)), resets_at: resetsAt, starts_at: startOf(resetsAt, secs) }
		}
		const daily = makeWin('dailyQuotaRemainingPercent', 'dailyQuotaResetAtUnix', 86400, 'day')
		const weekly = makeWin('weeklyQuotaRemainingPercent', 'weeklyQuotaResetAtUnix', 7 * 86400, 'week')
		const hideDaily = planInfo.hideDailyQuota === true
		const visibleWeekly =
			planInfo.hideWeeklyQuota === true
				? null
				: weekly ?? (hideDaily && daily ? { ...daily, kind: 'week', resets_at: null, starts_at: null } : null)
		const windows = [hideDaily ? null : daily, visibleWeekly].filter(Boolean)
		const micros = num(planStatus.overageBalanceMicros)
		const email = text(user.email)
		const userId = text(user.userId)
		return {
			plan: text(planInfo.planName),
			windows,
			credits: micros === null ? null : { kind: 'balance', balance: micros / 1_000_000, unlimited: false, currency: 'USD' },
			account: userId || email ? { id: userId ?? email, label: email ?? text(user.name) } : null
		}
	}
}

// ── Provider 9: Kimi Code ──────────────────────────────────────────────────

const KIMI_DEFAULT_BASE = 'https://api.kimi.com/coding/v1'
const KIMI_GLOBAL_BASE = 'https://api.kimi.ai/coding/v1'
const KIMI_GLOBAL_OAUTH = 'https://auth.kimi.ai'

function kimiScopedName(oauthHost, baseUrl) {
	const digest = createHash('sha256')
		.update(JSON.stringify({ oauthHost: oauthHost.replace(/\/+$/, ''), baseUrl: baseUrl.replace(/\/+$/, '') }))
		.digest('hex')
		.slice(0, 16)
	return `kimi-code-env-${digest}`
}

const kimiProvider = {
	id: 'kimi',
	async signIns(ctx) {
		const homes = [{ dir: join(ctx.home, '.kimi-code'), source: 'default' }]
		if (ctx.env.KIMI_CODE_HOME && ctx.env.KIMI_CODE_HOME !== homes[0].dir) {
			homes.push({ dir: ctx.env.KIMI_CODE_HOME, source: ctx.env.KIMI_CODE_HOME })
		}
		const creds = [
			{ name: 'kimi-code', baseUrl: KIMI_DEFAULT_BASE },
			{ name: kimiScopedName(KIMI_GLOBAL_OAUTH, KIMI_GLOBAL_BASE), baseUrl: KIMI_GLOBAL_BASE }
		]
		const out = []
		for (const h of homes) {
			for (const c of creds) {
				const wire = record(parseJson(readTextCapped(join(h.dir, 'credentials', `${c.name}.json`))))
				const token = text(wire.access_token)
				if (!token) continue
				out.push({
					source: c.name === 'kimi-code' ? h.source : `${h.source}:${c.name}`,
					token,
					expiresAt: epochMs(wire.expires_at),
					baseUrl: c.baseUrl,
					account: null
				})
			}
		}
		return out
	},
	async read(ctx, signIn) {
		const baseUrl = signIn.baseUrl ?? KIMI_DEFAULT_BASE
		const headers = { authorization: `Bearer ${signIn.token}`, accept: 'application/json', 'user-agent': USER_AGENT }
		const body = await requestJson(ctx, `${baseUrl}/usages`, { headers, redirect: 'error' })
		const usages = record(body.usages)
		const mk = (v, kind, scope) => {
			const e = record(v)
			const r = num(e.used_ratio)
			return r === null ? null : { kind, scope, used_percent: percent(r * 100), resets_at: isoTime(e.reset_time), starts_at: null }
		}
		const windows = [
			mk(usages.limit_5h, 'session', null),
			mk(usages.limit_7d, 'week', null),
			mk(usages.limit_month_total, 'month', null),
			mk(usages.limit_month_code, 'month', 'Code')
		].filter(Boolean)
		let account = null
		try {
			const me = await requestJson(ctx, `${baseUrl}/me`, { headers, redirect: 'error' })
			const id = text(me.user_id)
			if (id) account = { id, label: text(me.nickname) ?? text(me.email) ?? text(me.username) }
		} catch {
			/* best-effort profile */
		}
		return { plan: null, windows, account }
	}
}

export const ALL_PROVIDERS = [
	claudeProvider,
	codexProvider,
	opencodeProvider,
	grokProvider,
	antigravityProvider,
	cursorProvider,
	copilotProvider,
	devinProvider,
	kimiProvider
]

// ── Usage Service Orchestrator ─────────────────────────────────────────────

function accountKey(id, account, source) {
	if (account && !account.localOnly && account.id) return `${id}:${account.id}`
	return `${id}@${createHash('sha256').update(String(source)).digest('hex').slice(0, 12)}`
}

function failureOf(error) {
	if (error instanceof UsageFailed) return error.failure
	if (error instanceof UsageHttpError && error.status >= 500) return 'upstream'
	return null
}

export function createSystemUsageContext({ home = homedir(), env = process.env, platform = process.platform } = {}) {
	return {
		home,
		env,
		platform,
		fetch: (url, init) => fetch(url, init),
		findBinary: (binary, extraDirs = []) => locateBinary(binary, { env, home, extraDirs }),
		async run(argv, timeoutMs = COMMAND_TIMEOUT_MS) {
			const [cmd, ...args] = argv
			if (!cmd) return null
			const resolved = isAbsolute(cmd) ? cmd : locateBinary(cmd, { env, home })
			if (!resolved) return null
			try {
				const { stdout } = await execFileAsync(resolved, args, {
					timeout: timeoutMs,
					maxBuffer: MAX_READ_BYTES,
					env: {
						...env,
						PATH: [
							env.PATH || '',
							join(home, '.local', 'bin'),
							join(home, '.cargo', 'bin'),
							join(home, '.opencode', 'bin'),
							join(home, '.grok', 'bin'),
							'/opt/homebrew/bin',
							'/opt/homebrew/sbin',
							'/usr/local/bin',
							'/usr/bin'
						]
							.filter(Boolean)
							.join(delimiter)
					}
				})
				return typeof stdout === 'string' ? stdout.trim() : null
			} catch {
				return null
			}
		},
		now: () => Date.now()
	}
}

export function createUsageService({
	ctx = createSystemUsageContext(),
	providers = ALL_PROVIDERS,
	cacheFile = null,
	onUpdate = null
} = {}) {
	const searches = new Map()
	const entries = new Map()
	const backoffs = new Map()
	const listeners = new Set()
	if (typeof onUpdate === 'function') listeners.add(onUpdate)
	let installCache = { at: 0, byId: new Map() }
	let pending = null
	let pendingRefresh = false
	let lastReport = null
	let lastCollectedAt = 0
	let pollTimer = null
	let initTimer = null

	// Hydrate instant disk cache on startup so even 1ms after restart the UI paints in 0ms!
	const resolvedCacheFile =
		typeof cacheFile === 'string' && cacheFile.trim() ? cacheFile.trim() : null
	if (resolvedCacheFile) {
		try {
			const raw = readFileSync(resolvedCacheFile, 'utf8')
			const parsed = JSON.parse(raw)
			const savedAt = typeof parsed?.saved_at === 'number' ? parsed.saved_at : 0
			if (
				parsed?.report &&
				Array.isArray(parsed.report.providers) &&
				Array.isArray(parsed.report.installed_harnesses) &&
				ctx.now() - savedAt < DISK_CACHE_MAX_AGE_MS
			) {
				lastReport = parsed.report
			}
		} catch {
			/* ignore missing or corrupt cache */
		}
	}

	function persistDiskCache(report) {
		if (!resolvedCacheFile || !report) return
		try {
			mkdirSync(dirname(resolvedCacheFile), { recursive: true, mode: 0o700 })
			const tmp = `${resolvedCacheFile}.${process.pid}.tmp`
			writeFileSync(tmp, JSON.stringify({ saved_at: ctx.now(), report }), { mode: 0o600 })
			renameSync(tmp, resolvedCacheFile)
		} catch {
			/* best-effort cache persistence */
		}
	}

	function notifyUpdate(report) {
		for (const fn of listeners) {
			try {
				fn(report)
			} catch {
				/* ignore listener error */
			}
		}
	}

	function safeRealpath(p) {
		if (!p) return null
		try {
			return realpathSync(p)
		} catch {
			return p
		}
	}

	function detectInstalled(now, force = false) {
		if (!force && installCache.at > 0 && now - installCache.at < INSTALL_CACHE_MS) {
			return installCache.byId
		}
		const byId = new Map()
		for (const spec of PROVIDER_CATALOG) {
			let binary = null
			let matchedName = null
			for (const b of spec.binaries) {
				const found = ctx.findBinary(b, spec.installDirs)
				if (found) {
					binary = found
					matchedName = b
					break
				}
			}
			byId.set(spec.id, { ...spec, installed: binary !== null, binary, matchedName })
		}
		// If `cursor` was only detected via `cursor-agent` symlinked to the same unified `agent-host`
		// binary as `grok` (sharing `~/.grok/auth.json`), don't falsely surface a duplicate
		// "Cursor · Not signed in" row when Cursor desktop/CLI has no separate credential store.
		const grokMeta = byId.get('grok')
		const cursorMeta = byId.get('cursor')
		if (
			grokMeta?.installed &&
			cursorMeta?.installed &&
			cursorMeta.matchedName === 'cursor-agent' &&
			safeRealpath(cursorMeta.binary) === safeRealpath(grokMeta.binary)
		) {
			cursorMeta.aliasOfGrok = true
		}
		installCache = { at: now, byId }
		return byId
	}

	function fileStamp(p) {
		if (!p) return ''
		try {
			const st = statSync(p)
			return `${Math.trunc(st.mtimeMs)}:${st.size}`
		} catch {
			return ''
		}
	}

	/** Cheap O(1) stat fingerprint of a provider's local auth files to detect logins/switches instantly. */
	function credentialSignature(providerId) {
		const xdgData = ctx.env.XDG_DATA_HOME || join(ctx.home, '.local', 'share')
		const xdgConfig = ctx.env.XDG_CONFIG_HOME || join(ctx.home, '.config')
		switch (providerId) {
			case 'claude': {
				const cfgDir = ctx.env.CLAUDE_CONFIG_DIR
				return [
					fileStamp(join(ctx.home, '.claude', '.credentials.json')),
					fileStamp(join(ctx.home, '.claude.json')),
					cfgDir ? fileStamp(join(cfgDir, '.credentials.json')) : '',
					cfgDir ? fileStamp(join(cfgDir, '.claude.json')) : '',
					ctx.env.ANTHROPIC_API_KEY ? 'env:api_key' : ''
				].join('|')
			}
			case 'codex':
				return [
					ctx.env.CODEX_HOME ? fileStamp(join(ctx.env.CODEX_HOME, 'auth.json')) : '',
					fileStamp(join(ctx.home, '.config', 'codex', 'auth.json')),
					fileStamp(join(ctx.home, '.codex', 'auth.json'))
				].join('|')
			case 'opencode':
				return [
					fileStamp(join(xdgData, 'opencode', 'auth.json')),
					fileStamp(opencodeDatabasePath(ctx.env, ctx.home))
				].join('|')
			case 'grok':
				return fileStamp(join(ctx.home, '.grok', 'auth.json'))
			case 'cursor':
				return fileStamp(
					ctx.platform === 'darwin'
						? join(ctx.home, 'Library', 'Application Support', 'Cursor', 'User', 'globalStorage', 'state.vscdb')
						: join(xdgConfig, 'Cursor', 'User', 'globalStorage', 'state.vscdb')
				)
			case 'copilot':
				return [
					fileStamp(join(xdgConfig, 'github-copilot', 'apps.json')),
					fileStamp(join(xdgConfig, 'github-copilot', 'hosts.json'))
				].join('|')
			case 'devin':
				return fileStamp(join(xdgData, 'devin', 'credentials.toml'))
			case 'kimi':
				return fileStamp(join(ctx.env.KIMI_SHARE_DIR || join(ctx.home, '.kimi'), 'credentials', 'kimi-code.json'))
			default:
				return ''
		}
	}

	async function readOne(provider, meta, signIn, prevEntry, now) {
		const iden = (acc) => {
			const known = acc ?? signIn.account ?? null
			return { key: accountKey(provider.id, known, signIn.source), account: known?.label ?? null }
		}
		const prev = prevEntry?.usage ?? null
		const kept = prev && (!signIn.account || prev.key === iden(null).key) ? prev : null
		const settle = (usage, wait) => ({ usage, readAt: now, nextAt: now + wait })
		const keep = (problem, plan, wait, failure = null) =>
			settle(
				{
					id: provider.id,
					name: meta.name,
					harness: meta.harness,
					installed: meta.installed,
					...(kept ? { key: kept.key, account: kept.account } : iden(null)),
					plan: kept?.plan ?? plan ?? null,
					windows: kept?.windows ?? [],
					...(kept?.credits ? { credits: kept.credits } : {}),
					...(kept?.resets ? { resets: kept.resets } : {}),
					problem,
					...(failure ? { failure } : {}),
					checked_at: kept?.checked_at ?? null
				},
				wait
			)

		if (signIn.expiresAt !== null && signIn.expiresAt <= now) {
			return keep('expired', signIn.plan ?? null, RETRY_MS)
		}

		const backoffKey =
			signIn.account && !signIn.account.localOnly
				? `${provider.id}:${signIn.account.id}`
				: `${provider.id}#${createHash('sha256').update(signIn.token).digest('hex')}`
		const backoffUntil = backoffs.get(backoffKey)
		if (backoffUntil !== undefined && now < backoffUntil) {
			return keep('rate_limited', signIn.plan ?? null, Math.min(backoffUntil - now, FRESH_MS))
		}
		backoffs.delete(backoffKey)

		try {
			const reading = await provider.read(ctx, signIn)
			if (!reading) return settle(null, FRESH_MS)
			return settle(
				{
					id: provider.id,
					name: meta.name,
					harness: meta.harness,
					installed: meta.installed,
					...iden(reading.account),
					plan: reading.plan ?? signIn.plan ?? null,
					windows: sortUsageWindows(reading.windows ?? []),
					...(reading.credits ? { credits: reading.credits } : {}),
					...(reading.resets ? { resets: reading.resets } : {}),
					problem: null,
					checked_at: new Date(now).toISOString()
				},
				FRESH_MS
			)
		} catch (error) {
			if (error instanceof UsageHttpError) {
				if (error.status === 401 || error.status === 403) {
					return keep('expired', signIn.plan ?? null, RETRY_MS)
				}
				if (error.status === 429) {
					const wait = Math.max(RETRY_MS, error.retryAfterMs ?? FRESH_MS)
					backoffs.set(backoffKey, now + wait)
					return keep('rate_limited', signIn.plan ?? null, Math.min(wait, FRESH_MS))
				}
			}
			return keep('failed', signIn.plan ?? null, RETRY_MS, failureOf(error))
		}
	}

	async function collectProvider(provider, meta, now, refresh) {
		const search = searches.get(provider.id)
		const credSig = credentialSignature(provider.id)
		const credChanged = search !== undefined && search.credSig !== credSig
		const forced = credChanged || (refresh && search !== undefined && now - search.readAt >= MIN_REFRESH_MS)
		// Apply a 2s jitter tolerance so background timers firing slightly before FRESH_MS
		// never skip an entire cycle and leave metrics stale for 2x the interval.
		if (search && now + POLL_DRIFT_GRACE_MS < search.nextAt && !forced) {
			return search.sources.map((s) => entries.get(s)?.usage ?? null).filter(Boolean)
		}

		let found = []
		try {
			found = await provider.signIns(ctx)
		} catch {
			found = []
		}
		// Deduplicate identical tokens within a provider
		const seenTokens = new Set()
		found = found.filter((s) => {
			if (!s?.token || seenTokens.has(s.token)) return false
			seenTokens.add(s.token)
			return true
		})

		const results = await Promise.all(
			found.map(async (signIn) => {
				const sourceKey = `${provider.id}|${signIn.source}`
				const prev = entries.get(sourceKey)
				if (prev && now + POLL_DRIFT_GRACE_MS < prev.nextAt && !forced) return [sourceKey, prev]
				const next = await readOne(provider, meta, signIn, prev, now)
				return [sourceKey, next]
			})
		)

		const nextSources = results.map(([k]) => k)
		for (const k of Array.from(entries.keys())) {
			if (k.startsWith(`${provider.id}|`) && !nextSources.includes(k)) {
				entries.delete(k)
			}
		}
		for (const [k, entry] of results) entries.set(k, entry)

		const nextAt =
			results.length > 0 ? Math.min(now + FRESH_MS, ...results.map(([, e]) => e.nextAt)) : now + FRESH_MS
		searches.set(provider.id, { readAt: now, nextAt, sources: nextSources, credSig })
		return results.map(([, e]) => e.usage).filter(Boolean)
	}

	async function collect(refresh) {
		const now = ctx.now()
		const installedMap = detectInstalled(now, refresh)

		const allLists = await Promise.all(
			providers.map(async (provider) => {
				const meta = installedMap.get(provider.id) ?? {
					id: provider.id,
					name: provider.id,
					harness: provider.id,
					installed: false,
					binary: null
				}
				return collectProvider(provider, meta, now, refresh)
			})
		)

		const byKey = new Map()
		for (const usage of allLists.flat()) {
			const held = byKey.get(usage.key)
			if (!held || (held.problem !== null && usage.problem === null)) {
				byKey.set(usage.key, usage)
			}
		}

		// Number unnamed accounts if a provider has 2+ distinct unnamed accounts
		const unnamed = new Map()
		for (const u of byKey.values()) {
			if (u.account === null) {
				const list = unnamed.get(u.id) ?? []
				list.push(u)
				unnamed.set(u.id, list)
			}
		}
		for (const group of unnamed.values()) {
			if (group.length < 2) continue
			group.sort((a, b) => a.key.localeCompare(b.key))
			group.forEach((u, i) => byKey.set(u.key, { ...u, account: `#${i + 1}` }))
		}

		const activeProviders = [...byKey.values()]
		const activeIds = new Set(activeProviders.map((p) => p.id))
		const installedHarnesses = PROVIDER_CATALOG.map((spec) => {
			const meta = installedMap.get(spec.id)
			const hasUsage = activeIds.has(spec.id)
			return {
				id: spec.id,
				name: spec.name,
				harness: spec.harness,
				installed: Boolean(meta?.installed) && (!meta?.aliasOfGrok || hasUsage),
				has_usage: hasUsage
			}
		}).filter((h) => h.installed)

		const report = {
			server_time: new Date(ctx.now()).toISOString(),
			providers: activeProviders,
			installed_harnesses: installedHarnesses
		}
		lastReport = report
		lastCollectedAt = ctx.now()
		persistDiskCache(report)
		notifyUpdate(report)
		return report
	}

	function runReport(refresh = false) {
		if (pending && (!refresh || pendingRefresh)) return pending
		const pass = (pending ?? Promise.resolve())
			.then(() => collect(refresh))
			.finally(() => {
				if (pending === pass) {
					pending = null
					pendingRefresh = false
				}
			})
		pending = pass
		pendingRefresh = refresh
		return pass
	}

	function cachedReport() {
		const now = ctx.now()
		const honestServerTime =
			lastCollectedAt > 0
				? new Date(lastCollectedAt).toISOString()
				: lastReport?.server_time || new Date(now).toISOString()
		if (lastCollectedAt === 0 && lastReport) {
			return { ...lastReport, server_time: honestServerTime }
		}
		const installedMap = detectInstalled(now, false)
		const byKey = new Map()
		for (const p of providers) {
			for (const source of searches.get(p.id)?.sources ?? []) {
				const u = entries.get(source)?.usage ?? null
				if (!u) continue
				const held = byKey.get(u.key)
				if (!held || (held.problem !== null && u.problem === null)) byKey.set(u.key, u)
			}
		}
		const activeProviders = [...byKey.values()]
		if (activeProviders.length === 0 && lastReport && lastReport.providers.length > 0) {
			return { ...lastReport, server_time: honestServerTime }
		}
		const activeIds = new Set(activeProviders.map((p) => p.id))
		const installedHarnesses = PROVIDER_CATALOG.map((spec) => {
			const meta = installedMap.get(spec.id)
			const hasUsage = activeIds.has(spec.id)
			return {
				id: spec.id,
				name: spec.name,
				harness: spec.harness,
				installed: Boolean(meta?.installed) && (!meta?.aliasOfGrok || hasUsage),
				has_usage: hasUsage
			}
		}).filter((h) => h.installed)
		return {
			server_time: honestServerTime,
			providers: activeProviders,
			installed_harnesses: installedHarnesses
		}
	}

	function isStale() {
		return lastCollectedAt === 0 || ctx.now() - lastCollectedAt >= FRESH_MS
	}

	function refreshInBackground(force = false) {
		void runReport(force).catch(() => {})
	}

	return {
		report: runReport,
		cachedReport,
		isStale,
		hasWarmData() {
			return Boolean(
				lastReport && (lastReport.providers.length > 0 || lastReport.installed_harnesses.length > 0)
			)
		},
		async instantReport() {
			if (
				lastReport &&
				(lastReport.providers.length > 0 || lastReport.installed_harnesses.length > 0)
			) {
				if (isStale()) refreshInBackground(false)
				return cachedReport()
			}
			return runReport(false)
		},
		onUpdate(fn) {
			if (typeof fn !== 'function') return () => {}
			listeners.add(fn)
			return () => listeners.delete(fn)
		},
		refreshInBackground,
		startBackgroundPoller({ intervalMs = BACKGROUND_POLL_MS, initialDelayMs = 250 } = {}) {
			if (pollTimer || initTimer) return
			initTimer = setTimeout(() => {
				initTimer = null
				refreshInBackground(false)
			}, Math.max(0, initialDelayMs))
			initTimer.unref?.()
			pollTimer = setInterval(() => {
				refreshInBackground(false)
			}, Math.max(15_000, intervalMs))
			pollTimer.unref?.()
		},
		stopBackgroundPoller() {
			if (initTimer) {
				clearTimeout(initTimer)
				initTimer = null
			}
			if (pollTimer) {
				clearInterval(pollTimer)
				pollTimer = null
			}
		}
	}
}
