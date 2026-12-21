import assert from 'node:assert/strict'
import test from 'node:test'

import {
	buildCacheBustedUrl,
	hardReloadApp,
	isStaleChunkError,
	resetAutoReloadGuard,
	stripReloadParam,
	tryAcquireAutoReloadSlot,
	waitForServerHealthy
} from '../src/lib/reload.ts'

function createMemStorage() {
	const map = new Map()
	return {
		getItem: (k) => (map.has(k) ? map.get(k) : null),
		setItem: (k, v) => {
			map.set(k, String(v))
		}
	}
}

test('isStaleChunkError identifies Chrome, Safari, Firefox, and Vite dynamic chunk load failures', () => {
	assert.equal(
		isStaleChunkError(new Error('Failed to fetch dynamically imported module: https://lui.omni-project.com/_app/immutable/chunks/foo.js')),
		true
	)
	assert.equal(isStaleChunkError(new Error('Importing a module script failed.')), true)
	assert.equal(isStaleChunkError(new Error('ChunkLoadError: Loading chunk 12 failed')), true)
	assert.equal(isStaleChunkError(new Error('error loading dynamically imported module')), true)
	assert.equal(isStaleChunkError(new Error('Unable to preload CSS for /_app/immutable/assets/x.css')), true)
	assert.equal(isStaleChunkError(new Error('TypeError: cannot read property foo of null')), false)
})

test('buildCacheBustedUrl and stripReloadParam preserve path, existing query params, and hash cleanly', () => {
	const busted = buildCacheBustedUrl('https://lui.omni-project.com/?tab=1#pane-2', 1700000000000)
	assert.equal(busted, 'https://lui.omni-project.com/?tab=1&_r=1700000000000#pane-2')

	// Replaces existing _r instead of duplicating it
	const busted2 = buildCacheBustedUrl(busted, 1700000005000)
	assert.equal(busted2, 'https://lui.omni-project.com/?tab=1&_r=1700000005000#pane-2')

	// Strips _r cleanly on boot
	assert.equal(stripReloadParam(busted2), 'https://lui.omni-project.com/?tab=1#pane-2')
	assert.equal(stripReloadParam('https://lui.omni-project.com/?tab=1#pane-2'), null)
})

test('auto-reload loop guard allows 2 reloads per 30s window, then blocks infinite loops', () => {
	const storage = createMemStorage()
	const t0 = 1_000_000
	assert.deepEqual(tryAcquireAutoReloadSlot(storage, t0), { allowed: true, attempts: 1 })
	assert.deepEqual(tryAcquireAutoReloadSlot(storage, t0 + 2_000), { allowed: true, attempts: 2 })
	// 3rd attempt within 30s is blocked to prevent infinite reload loops
	assert.deepEqual(tryAcquireAutoReloadSlot(storage, t0 + 4_000), { allowed: false, attempts: 2 })
	// After 30s window elapses, auto-reload is permitted again
	assert.deepEqual(tryAcquireAutoReloadSlot(storage, t0 + 35_000), { allowed: true, attempts: 1 })

	resetAutoReloadGuard(storage)
	assert.deepEqual(tryAcquireAutoReloadSlot(storage, t0 + 36_000), { allowed: true, attempts: 1 })
})

test('hardReloadApp waits for /api/health 200 OK, busts HTML cache, and navigates cleanly', async () => {
	const storage = createMemStorage()
	const calls = []
	let healthCalls = 0
	const fakeFetch = async (url, init) => {
		calls.push({ url, cache: init?.cache })
		if (url === '/api/health') {
			healthCalls += 1
			if (healthCalls < 2) return { ok: false, status: 502 }
			return { ok: true, status: 200 }
		}
		return { ok: true, status: 200 }
	}
	let navigatedTo = null
	const started = await hardReloadApp({
		storage,
		fetchImpl: fakeFetch,
		getHref: () => 'https://lui.omni-project.com/',
		navigate: (u) => {
			navigatedTo = u
		},
		now: () => 1797799000000
	})

	assert.equal(started, true)
	assert.equal(healthCalls, 2)
	assert.equal(calls.some((c) => c.url === '/' && c.cache === 'reload'), true)
	assert.equal(navigatedTo, 'https://lui.omni-project.com/?_r=1797799000000')
})

test('waitForServerHealthy returns false cleanly on timeout', async () => {
	const ok = await waitForServerHealthy({
		fetchImpl: async () => {
			throw new Error('ECONNREFUSED')
		},
		timeoutMs: 60,
		intervalMs: 20
	})
	assert.equal(ok, false)
})

test('waitForServerHealthy waits while build_stale is true or boot_id/build_id have not advanced', async () => {
	let calls = 0
	const fakeFetch = async () => {
		calls += 1
		if (calls === 1) {
			return {
				ok: true,
				status: 200,
				json: async () => ({ ok: true, boot_id: 'boot-old', build_id: 'build-1', build_stale: true })
			}
		}
		if (calls === 2) {
			return {
				ok: true,
				status: 200,
				json: async () => ({ ok: true, boot_id: 'boot-old', build_id: 'build-1', build_stale: false })
			}
		}
		return {
			ok: true,
			status: 200,
			json: async () => ({ ok: true, boot_id: 'boot-new', build_id: 'build-2', build_stale: false })
		}
	}
	const ok = await waitForServerHealthy({
		fetchImpl: fakeFetch,
		prevBootId: 'boot-old',
		prevBuildId: 'build-1',
		timeoutMs: 1000,
		intervalMs: 10
	})
	assert.equal(ok, true)
	assert.equal(calls, 3)
})

test('hardReloadApp({ force: true }) resets exhausted auto-reload loop guard and reloads cleanly', async () => {
	const storage = createMemStorage()
	const t0 = 2_000_000
	assert.equal(tryAcquireAutoReloadSlot(storage, t0).allowed, true)
	assert.equal(tryAcquireAutoReloadSlot(storage, t0 + 1000).allowed, true)
	assert.equal(tryAcquireAutoReloadSlot(storage, t0 + 2000).allowed, false)

	let navigated = null
	const started = await hardReloadApp({
		force: true,
		waitForHealth: false,
		storage,
		getHref: () => 'https://lui.omni-project.com/',
		navigate: (u) => {
			navigated = u
		},
		now: () => t0 + 3000
	})
	assert.equal(started, true)
	assert.equal(navigated, `https://lui.omni-project.com/?_r=${t0 + 3000}`)
	// Loop guard was reset, so a subsequent auto-reload slot is allowed again
	assert.equal(tryAcquireAutoReloadSlot(storage, t0 + 4000).allowed, true)
})
