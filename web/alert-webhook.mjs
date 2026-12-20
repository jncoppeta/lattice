/**
 * Live webhook alert delivery for Lattice (Ovis `alert-webhook.ts` parity).
 *
 * Supports `ntfy`, `slack`, `discord`, `telegram`, and generic `json` webhooks.
 * Dispatches automatically on agent status transitions (`blocked` input/permission,
 * `done` long/always, and `error`) with per-event filtering and 10s request timeout.
 */

import dns from 'node:dns/promises'
import fs from 'node:fs'
import https from 'node:https'
import net from 'node:net'
import path from 'node:path'

export const WEBHOOK_KINDS = new Set(['off', 'ntfy', 'slack', 'discord', 'telegram', 'json'])
export const LONG_TURN_MS = 60_000

function isPrivateOrBlockedIpv4Octets(a, b, c) {
	if (a === 127 || a === 10 || a === 0) return true
	if (a === 169 && b === 254) return true
	if (a === 172 && b >= 16 && b <= 31) return true
	if (a === 192 && b === 168) return true
	if (a === 100 && b >= 64 && b <= 127) return true
	if (a === 192 && b === 0 && (c === 0 || c === 2)) return true
	if (a === 198 && (b === 18 || b === 19)) return true
	if (a >= 224) return true
	return false
}

function parseIpv6Hextets(raw) {
	let s = String(raw || '').trim().toLowerCase()
	const pct = s.indexOf('%')
	if (pct !== -1) s = s.slice(0, pct)
	// Handle embedded dotted-quad IPv4 suffix (e.g. ::ffff:127.0.0.1)
	const lastColon = s.lastIndexOf(':')
	if (lastColon !== -1 && s.slice(lastColon + 1).includes('.')) {
		const v4 = s.slice(lastColon + 1)
		if (!net.isIPv4(v4)) return null
		const octs = v4.split('.').map(Number)
		const hi = ((octs[0] << 8) | octs[1]).toString(16)
		const lo = ((octs[2] << 8) | octs[3]).toString(16)
		s = `${s.slice(0, lastColon + 1)}${hi}:${lo}`
	}
	const parts = s.split('::')
	if (parts.length > 2) return null
	const left = parts[0] ? parts[0].split(':') : []
	const right = parts.length === 2 && parts[1] ? parts[1].split(':') : []
	const missing = 8 - (left.length + right.length)
	if (parts.length === 1 ? missing !== 0 : missing < 0) return null
	const full = [...left, ...Array(missing).fill('0'), ...right]
	if (full.length !== 8) return null
	const hextets = []
	for (const h of full) {
		if (!/^[0-9a-f]{1,4}$/.test(h)) return null
		hextets.push(parseInt(h, 16))
	}
	return hextets
}

export function isPrivateOrBlockedIp(ip) {
	const clean = String(ip || '').trim().toLowerCase().replace(/^\[|\]$/g, '')
	if (net.isIPv4(clean)) {
		const [a, b, c] = clean.split('.').map(Number)
		return isPrivateOrBlockedIpv4Octets(a, b, c)
	}
	if (net.isIPv6(clean)) {
		const h = parseIpv6Hextets(clean)
		if (!h) return true
		const allZero6 = h[0] === 0 && h[1] === 0 && h[2] === 0 && h[3] === 0 && h[4] === 0 && h[5] === 0
		// ::/96 (unspecified ::, loopback ::1, and deprecated IPv4-compatible IPv6 ::a.b.c.d)
		if (allZero6) return true
		// ::ffff:0:0/96 (IPv4-mapped IPv6 — including WHATWG hex form ::ffff:7f00:1!)
		if (h[0] === 0 && h[1] === 0 && h[2] === 0 && h[3] === 0 && h[4] === 0 && h[5] === 0xffff) {
			const a = (h[6] >> 8) & 0xff
			const b = h[6] & 0xff
			const c = (h[7] >> 8) & 0xff
			return isPrivateOrBlockedIpv4Octets(a, b, c)
		}
		// ::ffff:0:0:0/96 (SIIT), 64:ff9b::/96 + 64:ff9b:1::/48 (NAT64), 2002::/16 (6to4), 2001:0000::/32 (Teredo)
		if (h[0] === 0 && h[1] === 0 && h[2] === 0 && h[3] === 0 && h[4] === 0xffff && h[5] === 0) return true
		if (h[0] === 0x0064 && h[1] === 0xff9b) return true
		if (h[0] === 0x2002) return true
		if (h[0] === 0x2001 && h[1] === 0x0000) return true
		// 100::/64 (discard), 2001:db8::/32 (doc)
		if (h[0] === 0x0100 && h[1] === 0 && h[2] === 0 && h[3] === 0) return true
		if (h[0] === 0x2001 && h[1] === 0x0db8) return true
		// fc00::/7 (ULA), fe80::/10 (link-local: fe80..febf), ff00::/8 (multicast)
		if ((h[0] & 0xfe00) === 0xfc00) return true
		if ((h[0] & 0xffc0) === 0xfe80) return true
		if ((h[0] & 0xff00) === 0xff00) return true
		return false
	}
	return false
}

export async function assertSafeWebhookUrl(rawUrl, { resolveDns = true } = {}) {
	let parsed
	try {
		parsed = new URL(String(rawUrl || '').trim())
	} catch {
		throw new Error('Invalid webhook URL')
	}
	if (parsed.protocol !== 'https:') {
		throw new Error('Webhook URL must use https://')
	}
	if (parsed.username || parsed.password) {
		throw new Error('Webhook URL must not contain embedded credentials')
	}
	const host = parsed.hostname.toLowerCase().replace(/^\[|\]$/g, '').replace(/\.$/, '')
	if (!host || host === 'localhost' || host.endsWith('.local') || host === 'metadata.google.internal' || isPrivateOrBlockedIp(host)) {
		throw new Error(`Webhook host '${host}' is blocked (SSRF protection)`)
	}
	let pinnedIp = null
	let pinnedFamily = 4
	if (resolveDns) {
		let records
		try {
			records = await dns.lookup(host, { all: true })
		} catch (err) {
			throw new Error(`Webhook DNS lookup failed for '${host}': ${err?.message || err}`)
		}
		if (!records || records.length === 0) {
			throw new Error(`Webhook DNS lookup returned no records for '${host}'`)
		}
		for (const rec of records) {
			if (isPrivateOrBlockedIp(rec.address)) {
				throw new Error(`Webhook host '${host}' resolved to private/internal IP '${rec.address}' (SSRF protection)`)
			}
		}
		pinnedIp = records[0].address
		pinnedFamily = records[0].family || (net.isIPv6(pinnedIp) ? 6 : 4)
	}
	return { url: parsed.toString(), parsed, pinnedIp, pinnedFamily }
}

function postHttpsPinned({ parsed, pinnedIp, pinnedFamily, headers, body, timeoutMs = 10_000 }) {
	return new Promise((resolve, reject) => {
		const host = parsed.hostname.replace(/^\[|\]$/g, '')
		const bodyBuf = Buffer.from(body || '', 'utf8')
		const req = https.request(
			{
				protocol: 'https:',
				hostname: host,
				port: parsed.port ? Number(parsed.port) : 443,
				path: `${parsed.pathname}${parsed.search}`,
				method: 'POST',
				servername: net.isIP(host) ? undefined : host,
				lookup: pinnedIp
					? (_h, opts, cb) =>
							opts && opts.all
								? cb(null, [{ address: pinnedIp, family: pinnedFamily }])
								: cb(null, pinnedIp, pinnedFamily)
					: undefined,
				autoSelectFamily: false,
				headers: {
					...headers,
					'content-length': String(bodyBuf.length)
				},
				timeout: timeoutMs
			},
			(res) => {
				res.resume()
				const status = res.statusCode || 0
				if (status >= 300 && status < 400) {
					reject(new Error(`Redirect blocked (HTTP ${status})`))
					return
				}
				resolve({ ok: status >= 200 && status < 300, status })
			}
		)
		req.on('timeout', () => req.destroy(new Error('Webhook request timed out')))
		req.on('error', reject)
		req.write(bodyBuf)
		req.end()
	})
}

export function normalizeWebhookConfig(raw = {}) {
	const kind = WEBHOOK_KINDS.has(raw?.kind) ? raw.kind : 'off'
	const ev = raw?.events && typeof raw.events === 'object' ? raw.events : {}
	const doneMode = ev.done === 'off' || ev.done === 'always' || ev.done === 'long' ? ev.done : 'long'
	return {
		kind,
		url: typeof raw?.url === 'string' ? raw.url.trim() : '',
		token: typeof raw?.token === 'string' ? raw.token.trim() : '',
		chat_id: typeof raw?.chat_id === 'string' ? raw.chat_id.trim() : '',
		events: {
			input: ev.input !== false,
			permission: ev.permission !== false,
			done: doneMode,
			error: Boolean(ev.error)
		},
		include_link: raw?.include_link !== false,
		last_error: raw?.last_error || null,
		last_sent_at: raw?.last_sent_at || null
	}
}

export function shouldDispatchWebhookEvent(config, event) {
	if (!config || config.kind === 'off') return false
	if (config.kind === 'telegram') {
		if (!config.token || !config.chat_id) return false
	} else if (!config.url) {
		return false
	}
	const ev = config.events || {}
	if (event.kind === 'blocked') {
		if (event.subtype === 'permission') return ev.permission !== false
		return ev.input !== false
	}
	if (event.kind === 'error') {
		return Boolean(ev.error)
	}
	if (event.kind === 'done') {
		if (ev.done === 'off') return false
		if (ev.done === 'always') return true
		const dur = Number(event.duration_ms)
		return Number.isFinite(dur) && dur >= LONG_TURN_MS
	}
	return false
}

export function buildWebhookRequest(config, event) {
	const title = event.title || 'Lattice alert'
	const text = event.text || title
	const kind = config.kind

	if (kind === 'telegram') {
		return {
			url: `https://api.telegram.org/bot${encodeURIComponent(config.token)}/sendMessage`,
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({
				chat_id: config.chat_id,
				text,
				disable_web_page_preview: true
			})
		}
	}
	if (kind === 'slack') {
		return {
			url: config.url,
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ text })
		}
	}
	if (kind === 'discord') {
		return {
			url: config.url,
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ content: text, allowed_mentions: { parse: [] } })
		}
	}
	if (kind === 'ntfy') {
		const safeTitle = String(title).replace(/[\r\n\x00-\x1f\x7f]+/g, ' ').trim().slice(0, 256) || 'Lattice alert'
		const headers = { Title: safeTitle }
		if (event.kind === 'blocked' || event.kind === 'error') {
			headers.Priority = 'high'
		}
		return {
			url: config.url,
			headers,
			body: text
		}
	}
	// Generic JSON
	return {
		url: config.url,
		headers: { 'content-type': 'application/json' },
		body: JSON.stringify({
			type: 'alert',
			source: 'lattice',
			kind: event.kind || 'test',
			subtype: event.subtype || null,
			title,
			text,
			seat_id: event.seat_id || null,
			duration_ms: event.duration_ms ?? null,
			ts: new Date().toISOString()
		})
	}
}

export function createAlertWebhookDispatcher({ webhookFile, fetchImpl = fetch } = {}) {
	const prevStates = new Map()
	const turnStartedAt = new Map()
	let inFlight = false
	let pendingEvent = null

	function readConfig() {
		try {
			const raw = JSON.parse(fs.readFileSync(webhookFile, 'utf8'))
			return normalizeWebhookConfig(raw)
		} catch {
			return normalizeWebhookConfig({})
		}
	}

	function writeConfig(cfg) {
		fs.mkdirSync(path.dirname(webhookFile), { recursive: true, mode: 0o700 })
		fs.writeFileSync(webhookFile, JSON.stringify(cfg, null, 2), { mode: 0o600 })
	}

	async function sendNow(event, { bypassFilter = false } = {}) {
		const cfg = readConfig()
		if (!bypassFilter && !shouldDispatchWebhookEvent(cfg, event)) {
			return { skipped: true }
		}
		if (cfg.kind === 'off' || (cfg.kind === 'telegram' ? !cfg.token || !cfg.chat_id : !cfg.url)) {
			throw new Error('No webhook destination configured')
		}
		const req = buildWebhookRequest(cfg, event)
		const safeTarget = await assertSafeWebhookUrl(req.url, { resolveDns: fetchImpl === fetch })
		try {
			const res =
				fetchImpl === fetch && safeTarget.pinnedIp
					? await postHttpsPinned({
							parsed: safeTarget.parsed,
							pinnedIp: safeTarget.pinnedIp,
							pinnedFamily: safeTarget.pinnedFamily,
							headers: req.headers,
							body: req.body,
							timeoutMs: 10_000
						})
					: await fetchImpl(req.url, {
							method: 'POST',
							headers: req.headers,
							body: req.body,
							redirect: 'error',
							signal: AbortSignal.timeout(10_000)
						})
			if (!res.ok) throw new Error(`HTTP ${res.status}`)
			cfg.last_sent_at = new Date().toISOString()
			cfg.last_error = null
			try {
				writeConfig(cfg)
			} catch {
				/* ignore */
			}
			return { ok: true, sent_at: cfg.last_sent_at }
		} catch (err) {
			const msg = err instanceof Error ? err.message : String(err)
			cfg.last_error = msg
			try {
				writeConfig(cfg)
			} catch {
				/* ignore */
			}
			throw err
		}
	}

	function enqueue(event) {
		if (inFlight) {
			pendingEvent = event
			return
		}
		inFlight = true
		void sendNow(event)
			.catch(() => {})
			.finally(() => {
				inFlight = false
				if (pendingEvent) {
					const next = pendingEvent
					pendingEvent = null
					enqueue(next)
				}
			})
	}

	function onStatusesChanged(statuses, now = Date.now()) {
		if (!statuses || typeof statuses !== 'object') return
		for (const [seatId, st] of Object.entries(statuses)) {
			if (!st || typeof st !== 'object') continue
			const nextState = String(st.state || 'idle')
			const prev = prevStates.get(seatId)
			prevStates.set(seatId, nextState)

			if (nextState === 'working' || nextState === 'blocked') {
				if (!turnStartedAt.has(seatId)) turnStartedAt.set(seatId, now)
			}
			if (prev === undefined || prev === nextState) continue

			let event = null
			if (nextState === 'blocked') {
				const subtype = st.kind === 'permission' ? 'permission' : 'input'
				const msg = String(st.message || '').trim()
				event = {
					kind: 'blocked',
					subtype,
					seat_id: seatId,
					title: subtype === 'permission' ? 'Lattice · Permission needed' : 'Lattice · Needs input',
					text: msg ? `[${seatId}] ${msg}` : `[${seatId}] Agent is waiting for input`
				}
			} else if (nextState === 'error') {
				const started = turnStartedAt.get(seatId)
				const duration_ms = started ? Math.max(0, now - started) : null
				turnStartedAt.delete(seatId)
				const msg = String(st.message || '').trim()
				event = {
					kind: 'error',
					seat_id: seatId,
					duration_ms,
					title: 'Lattice · Agent error',
					text: msg ? `[${seatId}] ${msg}` : `[${seatId}] Agent stopped with an error`
				}
			} else if (nextState === 'done' || (nextState === 'idle' && prev === 'working')) {
				const started = turnStartedAt.get(seatId)
				const duration_ms = started ? Math.max(0, now - started) : null
				turnStartedAt.delete(seatId)
				event = {
					kind: 'done',
					seat_id: seatId,
					duration_ms,
					title: 'Lattice · Agent finished',
					text: `[${seatId}] Agent finished work${duration_ms && duration_ms >= 1000 ? ` (${Math.round(duration_ms / 1000)}s)` : ''}`
				}
			} else if (nextState === 'idle') {
				turnStartedAt.delete(seatId)
			}

			if (event) enqueue(event)
		}
	}

	return { readConfig, writeConfig, sendNow, onStatusesChanged }
}
