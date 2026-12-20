import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
	createUsageService,
	parseAntigravityWindows,
	parseCodexSignIn,
	sortUsageWindows,
	ALL_PROVIDERS
} from '../usage-metrics.mjs'
import { pickGlanceWindow, problemMessage, shownText } from '../src/lib/usage-format.ts'

function makeJwt(claims) {
	const header = Buffer.from(JSON.stringify({ alg: 'RS256', typ: 'JWT' })).toString('base64url')
	const payload = Buffer.from(JSON.stringify(claims)).toString('base64url')
	return `${header}.${payload}.sig`
}

function makeTempHome() {
	return fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-usage-test-'))
}

test('sortUsageWindows orders plan-wide session->day->week->month ahead of scoped models', () => {
	const sorted = sortUsageWindows([
		{ kind: 'week', scope: 'Other models', used_percent: 10 },
		{ kind: 'month', scope: null, used_percent: 94 },
		{ kind: 'session', scope: 'Other models', used_percent: 5 },
		{ kind: 'week', scope: null, used_percent: 25 },
		{ kind: 'session', scope: null, used_percent: 12 },
		{ kind: 'day', scope: null, used_percent: 40 }
	])
	assert.deepEqual(
		sorted.map((w) => `${w.scope || 'all'}:${w.kind}`),
		['all:session', 'all:day', 'all:week', 'all:month', 'Other models:session', 'Other models:week']
	)
})

test('parseCodexSignIn extracts JWT email, plan, workspace account, and expiry cleanly', () => {
	const exp = Math.floor(Date.now() / 1000) + 3600
	const token = makeJwt({
		exp,
		'https://api.openai.com/auth': {
			chatgpt_plan_type: 'plus',
			chatgpt_account_id: 'org_123',
			chatgpt_user_id: 'usr_456'
		},
		'https://api.openai.com/profile': { email: 'dev@example.com' }
	})
	const signIn = parseCodexSignIn(JSON.stringify({ tokens: { access_token: token } }))
	assert.equal(signIn?.plan, 'plus')
	assert.equal(signIn?.chatgptAccount, 'org_123')
	assert.equal(signIn?.account?.label, 'dev@example.com')
	assert.equal(signIn?.account?.id, 'usr_456__org_123')
	assert.equal(signIn?.expiresAt, exp * 1000)
})

test('parseAntigravityWindows converts remainingFraction to used_percent accurately', () => {
	const wins = parseAntigravityWindows([
		{
			buckets: [
				{ bucketId: 'gemini-weekly', remainingFraction: 0.026, resetTime: '2026-12-23T01:24:29Z' },
				{ bucketId: 'gemini-5h', remainingFraction: 0.929, resetTime: '2026-12-18T17:18:04Z' },
				{ bucketId: '3p-5h', remainingFraction: 1, resetTime: null }
			]
		}
	])
	assert.equal(wins.length, 3)
	assert.equal(wins[0].kind, 'week')
	assert.equal(wins[0].used_percent, 97.4)
	assert.equal(wins[1].kind, 'session')
	assert.equal(wins[1].used_percent, 7.1)
	assert.equal(wins[2].scope, 'Other models')
	assert.equal(wins[2].used_percent, 0)
})

test('createUsageService collects Claude, Codex, OpenCode, Grok, and Antigravity with installed checks, caching, and 429 backoff', async () => {
	const home = makeTempHome()
	let nowMs = Date.parse('2026-12-18T14:00:00.000Z')
	const fetchCalls = []

	try {
		// Claude credentials + account
		fs.mkdirSync(path.join(home, '.claude'), { recursive: true })
		fs.writeFileSync(
			path.join(home, '.claude.json'),
			JSON.stringify({ oauthAccount: { accountUuid: 'cl-uuid-1', emailAddress: 'claude@example.com' } })
		)
		fs.writeFileSync(
			path.join(home, '.claude', '.credentials.json'),
			JSON.stringify({
				claudeAiOauth: {
					accessToken: 'claude-tok',
					expiresAt: nowMs + 3600_000,
					subscriptionType: 'max'
				}
			})
		)

		// OpenCode auth.json (no sqlite db in temp home)
		fs.mkdirSync(path.join(home, '.local', 'share', 'opencode'), { recursive: true })
		fs.writeFileSync(
			path.join(home, '.local', 'share', 'opencode', 'auth.json'),
			JSON.stringify({ 'opencode-go': { type: 'api', key: 'oc-key-1' } })
		)

		// Grok auth.json: includes an active Grok Build Unified session (`cursor::session`) AND an expired legacy xAI slot
		fs.mkdirSync(path.join(home, '.grok'), { recursive: true })
		fs.writeFileSync(
			path.join(home, '.grok', 'auth.json'),
			JSON.stringify({
				'cursor::session': {
					key: makeJwt({ sub: 'grok|user_active', exp: Math.floor((nowMs + 86400_000) / 1000) }),
					user_id: 'grok|user_active',
					api_origin: 'https://api2.cursor.sh',
					oidc_issuer: 'https://cursor.com',
					expires_at: '2027-02-01T00:00:00Z'
				},
				'https://auth.x.ai::u1': {
					key: 'grok-tok-expired',
					user_id: 'grok-u1',
					email: 'old@example.com',
					expires_at: '2026-12-18T10:00:00Z'
				}
			})
		)

		// Antigravity app data dir
		fs.mkdirSync(path.join(home, '.gemini', 'antigravity-cli'), { recursive: true })

		let claudeStatus = 200
		const ctx = {
			home,
			env: {},
			platform: 'linux',
			now: () => nowMs,
			findBinary: (bin) => (['claude', 'opencode', 'grok', 'agy', 'codex'].includes(bin) ? `/usr/bin/${bin}` : null),
			async run(argv) {
				if (argv[1] === '--version') return '1.6.0'
				if (argv[1] === 'usage') {
					return JSON.stringify({
						status: 'SUCCESS',
						command: {
							data: {
								groups: [
									{
										buckets: [
											{ bucketId: 'gemini-weekly', remainingFraction: 0.2, resetTime: '2026-12-24T00:00:00Z' },
											{ bucketId: 'gemini-5h', remainingFraction: 0.75, resetTime: '2026-12-18T19:00:00Z' }
										]
									}
								]
							}
						}
					})
				}
				return null
			},
			async fetch(url) {
				fetchCalls.push(url)
				if (url.includes('api.anthropic.com')) {
					if (claudeStatus === 429) {
						return { ok: false, status: 429, headers: new Map([['retry-after', '120']]), body: null }
					}
					return {
						ok: true,
						status: 200,
						async text() {
							return JSON.stringify({
								five_hour: { utilization: 42, resets_at: '2026-12-18T18:00:00Z' },
								seven_day: { utilization: 65, resets_at: '2026-12-22T00:00:00Z' },
								extra_usage: { is_enabled: true, currency: 'USD', used_credits: 1250, monthly_limit: 5000 }
							})
						}
					}
				}
				if (url.includes('opencode.ai/zen/go/v1/usage')) {
					return {
						ok: true,
						status: 200,
						async text() {
							return JSON.stringify({
								plan: 'Go',
								usage: {
									rolling: { percent: 15, resetsAt: '2026-12-18T19:00:00Z' },
									weekly: { percent: 30, resetsAt: '2026-12-21T00:00:00Z' },
									monthly: { percent: 88, resetsAt: '2026-12-28T00:00:00Z' }
								}
							})
						}
					}
				}
				if (url.includes('api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage')) {
					return {
						ok: true,
						status: 200,
						async text() {
							return JSON.stringify({
								billingCycleStart: String(nowMs - 2 * 86400_000),
								billingCycleEnd: String(nowMs + 5 * 86400_000),
								planUsage: { totalPercentUsed: 17.9, autoPercentUsed: 17.9 }
							})
						}
					}
				}
				if (url.includes('api2.cursor.sh/aiserver.v1.DashboardService/GetMe')) {
					return {
						ok: true,
						status: 200,
						async text() {
							return JSON.stringify({ authId: 'grok|user_active', email: 'active-grok@outlook.com' })
						}
					}
				}
				if (url.includes('api2.cursor.sh/auth/full_stripe_profile')) {
					return {
						ok: true,
						status: 200,
						async text() {
							return JSON.stringify({ membershipType: 'ultra', subscriptionStatus: 'active' })
						}
					}
				}
				throw new Error(`unexpected fetch: ${url}`)
			}
		}

		const svc = createUsageService({ ctx, providers: ALL_PROVIDERS })
		const report = await svc.report(false)

		// Installed harnesses check: 5 binaries detected, codex has no creds so has_usage === false
		const installedIds = report.installed_harnesses.map((h) => h.id)
		assert.deepEqual(installedIds, ['claude', 'codex', 'opencode', 'grok', 'antigravity'])
		assert.equal(report.installed_harnesses.find((h) => h.id === 'codex')?.has_usage, false)

		// Claude: session + week + spend credits
		const cl = report.providers.find((p) => p.id === 'claude')
		assert.ok(cl)
		assert.equal(cl.plan, 'max')
		assert.equal(cl.account, 'claude@example.com')
		assert.deepEqual(
			cl.windows.map((w) => [w.kind, w.used_percent]),
			[
				['session', 42],
				['week', 65]
			]
		)
		assert.equal(cl.credits?.used, 12.5)
		assert.equal(cl.credits?.limit, 50)

		// OpenCode: session + week + month
		const oc = report.providers.find((p) => p.id === 'opencode')
		assert.ok(oc)
		assert.deepEqual(
			oc.windows.map((w) => [w.kind, w.used_percent]),
			[
				['session', 15],
				['week', 30],
				['month', 88]
			]
		)

		// Grok: active Unified session wins over stale expired xAI slot and resolves email, plan, and weekly bar
		const groks = report.providers.filter((p) => p.id === 'grok')
		assert.equal(groks.length, 1)
		assert.equal(groks[0].account, 'active-grok@outlook.com')
		assert.equal(groks[0].plan, 'ultra')
		assert.equal(groks[0].problem, null)
		assert.deepEqual(
			groks[0].windows.map((w) => [w.kind, w.used_percent]),
			[['week', 17.9]]
		)

		// Antigravity: sorted session before week
		const agy = report.providers.find((p) => p.id === 'antigravity')
		assert.ok(agy)
		assert.deepEqual(
			agy.windows.map((w) => [w.kind, w.used_percent]),
			[
				['session', 25],
				['week', 80]
			]
		)

		// Caching: immediate second call makes ZERO additional network requests
		const callsBefore = fetchCalls.length
		await svc.report(false)
		await svc.report(true) // still inside 30s MIN_REFRESH_MS throttle
		assert.equal(fetchCalls.length, callsBefore)

		// After 31s, explicit refresh hits upstream; a 429 keeps last known windows & marks rate_limited
		nowMs += 31_000
		claudeStatus = 429
		const rep2 = await svc.report(true)
		const cl2 = rep2.providers.find((p) => p.id === 'claude')
		assert.equal(cl2?.problem, 'rate_limited')
		assert.equal(cl2?.windows.length, 2)
		assert.equal(cl2?.windows[0].used_percent, 42)
	} finally {
		fs.rmSync(home, { recursive: true, force: true })
	}
})

test('usage-metrics invalidates immediately on auth file change, handles timer jitter, and hides cursor-agent alias of grok', async () => {
	const home = makeTempHome()
	const binDir = path.join(home, 'bin')
	fs.mkdirSync(binDir, { recursive: true })
	const agentHost = path.join(binDir, 'agent-host')
	fs.writeFileSync(agentHost, '#!/bin/sh\n', { mode: 0o755 })
	const grokBin = path.join(binDir, 'grok')
	const cursorAgentBin = path.join(binDir, 'cursor-agent')
	fs.symlinkSync(agentHost, grokBin)
	fs.symlinkSync(agentHost, cursorAgentBin)

	let nowMs = Date.parse('2026-12-19T15:00:00.000Z')
	let opencodePct = 20
	let opencodeFetches = 0

	try {
		fs.mkdirSync(path.join(home, '.local', 'share', 'opencode'), { recursive: true })
		const ocAuthPath = path.join(home, '.local', 'share', 'opencode', 'auth.json')
		fs.writeFileSync(ocAuthPath, JSON.stringify({ 'opencode-go': { type: 'api', key: 'oc-key-a' } }))

		const ctx = {
			home,
			env: {},
			platform: 'linux',
			now: () => nowMs,
			findBinary: (bin) => {
				if (bin === 'opencode') return '/usr/bin/opencode'
				if (bin === 'grok') return grokBin
				if (bin === 'cursor-agent') return cursorAgentBin
				return null
			},
			async run() {
				return null
			},
			async fetch(url) {
				if (String(url).includes('opencode.ai/zen/go/v1/usage')) {
					opencodeFetches += 1
					return new Response(
						JSON.stringify({
							plan: 'Go',
							usage: {
								rolling: { percent: opencodePct, resetsAt: '2026-12-19T19:00:00Z' },
								weekly: { percent: 5, resetsAt: '2026-12-24T00:00:00Z' }
							}
						}),
						{ status: 200 }
					)
				}
				return new Response('{}', { status: 404 })
			}
		}

		const svc = createUsageService({ ctx })
		const r1 = await svc.report(false)
		assert.equal(opencodeFetches, 1)
		assert.equal(r1.providers.find((p) => p.id === 'opencode')?.windows[0].used_percent, 20)
		// cursor-agent symlinked to grok's agent-host must NOT produce a false "Cursor · Not signed in"
		assert.equal(
			r1.installed_harnesses.some((h) => h.id === 'cursor'),
			false
		)

		// Credential file change invalidates cache immediately even 1s later (inside FRESH_MS)
		nowMs += 1_000
		opencodePct = 55
		fs.writeFileSync(
			ocAuthPath,
			JSON.stringify({ 'opencode-go': { type: 'api', key: 'oc-key-b-updated' } })
		)
		const bumped = new Date(nowMs + 5_000)
		fs.utimesSync(ocAuthPath, bumped, bumped)

		const r2 = await svc.report(false)
		assert.equal(opencodeFetches, 2)
		assert.equal(r2.providers.find((p) => p.id === 'opencode')?.windows[0].used_percent, 55)

		// Timer jitter (firing 1s before FRESH_MS=30s) still refreshes instead of skipping a full cycle
		nowMs += 29_000
		opencodePct = 61
		const r3 = await svc.report(false)
		assert.equal(opencodeFetches, 3)
		assert.equal(r3.providers.find((p) => p.id === 'opencode')?.windows[0].used_percent, 61)
	} finally {
		fs.rmSync(home, { recursive: true, force: true })
	}
})

test('claudeProvider detects Console/API-key sign-in from ~/.claude.json when .credentials.json is empty', async () => {
	const home = makeTempHome()
	const binDir = path.join(home, 'bin')
	fs.mkdirSync(binDir, { recursive: true })
	fs.writeFileSync(path.join(binDir, 'claude'), '#!/bin/sh\n', { mode: 0o755 })
	fs.mkdirSync(path.join(home, '.claude'), { recursive: true })
	fs.writeFileSync(path.join(home, '.claude', '.credentials.json'), '{}')
	fs.writeFileSync(
		path.join(home, '.claude.json'),
		JSON.stringify({
			primaryApiKey: 'sk-ant-api03-test-placeholder-key',
			oauthAccount: {
				accountUuid: '59343fe7-8b94-4d4e-a99e-7c7a1b98f681',
				emailAddress: 'console-user@example.com',
				billingType: 'prepaid'
			}
		})
	)

	try {
		const svc = createUsageService({
			ctx: {
				home,
				platform: 'linux',
				env: { HOME: home, PATH: binDir },
				now: () => Date.now(),
				findBinary(name) {
					const p = path.join(binDir, name)
					return fs.existsSync(p) ? p : null
				},
				async run() {
					return null
				},
				async fetch() {
					throw new Error('should not hit oauth/usage for api_key auth')
				}
			}
		})
		const rep = await svc.report(true)
		const cl = rep.providers.find((p) => p.id === 'claude')
		assert.ok(cl, 'Claude Console API-key sign-in should appear in signed-in providers')
		assert.equal(cl.account, 'console-user@example.com')
		assert.equal(cl.plan, 'API · prepaid')
		assert.equal(cl.problem, null)
		assert.equal(rep.installed_harnesses.find((h) => h.id === 'claude')?.has_usage, true)
	} finally {
		fs.rmSync(home, { recursive: true, force: true })
	}
})

test('usage-format pickGlanceWindow selects session vs week accurately and formats problems', () => {
	const wins = [
		{ kind: 'session', scope: null, used_percent: 0, resets_at: null, starts_at: null },
		{ kind: 'week', scope: null, used_percent: 43.1, resets_at: null, starts_at: null },
		{ kind: 'month', scope: null, used_percent: 94, resets_at: null, starts_at: null }
	]
	assert.equal(pickGlanceWindow(wins, 'session')?.kind, 'session')
	assert.equal(pickGlanceWindow(wins, 'week')?.kind, 'week')
	assert.equal(pickGlanceWindow(wins, 'week')?.used_percent, 43.1)
	assert.equal(shownText(wins[1], 'left', Date.now()), '57% left')
	assert.equal(shownText(wins[1], 'used', Date.now()), '43%')
	assert.match(problemMessage({ name: 'Claude', problem: 'expired' }) || '', /Sign-in expired/)
})
