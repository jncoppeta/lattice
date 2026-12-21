/**
 * Cache-busting, health-gated page reload & stale-chunk recovery helpers.
 *
 * Eliminates mobile/proxy stale-HTML reload loops ("Lattice updated — reloading settings...")
 * by:
 *   1. Waiting until `/api/health` responds 200 OK before navigating (never reloading into 502).
 *   2. Busting browser/proxy HTML caches via a `_r=<ts>` query parameter (cleaned on boot via
 *      `history.replaceState`) instead of plain `window.location.reload()`.
 *   3. Enforcing a bounded loop breaker (max 2 automatic reloads per 30s window) so an
 *      unreachable server or broken network can never cause an infinite reload storm.
 */

const RELOAD_PARAM = '_r';
const LOOP_STORAGE_KEY = 'lattice:auto-reload-guard:v1';
const LOOP_WINDOW_MS = 30_000;
const MAX_AUTO_RELOADS_PER_WINDOW = 2;

export function isStaleChunkError(err: unknown): boolean {
	const msg = err instanceof Error ? err.message : String(err ?? '');
	return /dynamically imported module|ChunkLoadError|Importing a module script failed|Failed to fetch|error loading dynamically imported module|Unable to preload CSS/i.test(
		msg
	);
}

export function buildCacheBustedUrl(rawHref: string, stamp = Date.now()): string {
	const url = new URL(rawHref, 'http://localhost');
	url.searchParams.set(RELOAD_PARAM, String(stamp));
	if (/^https?:\/\//i.test(rawHref)) {
		return url.toString();
	}
	return `${url.pathname}${url.search}${url.hash}`;
}

export function stripReloadParam(rawHref: string): string | null {
	const url = new URL(rawHref, 'http://localhost');
	if (!url.searchParams.has(RELOAD_PARAM)) return null;
	url.searchParams.delete(RELOAD_PARAM);
	if (/^https?:\/\//i.test(rawHref)) {
		return url.toString();
	}
	return `${url.pathname}${url.search}${url.hash}`;
}

export function cleanReloadParamFromUrl(): void {
	if (typeof window === 'undefined' || typeof window.history?.replaceState !== 'function') return;
	try {
		const cleaned = stripReloadParam(window.location.href);
		if (cleaned && cleaned !== window.location.href) {
			window.history.replaceState(window.history.state, '', cleaned);
		}
	} catch {
		/* ignore */
	}
}

export interface StorageLike {
	getItem(key: string): string | null;
	setItem(key: string, value: string): void;
}

export function tryAcquireAutoReloadSlot(
	storage: StorageLike | null | undefined,
	now = Date.now()
): { allowed: boolean; attempts: number } {
	if (!storage) return { allowed: true, attempts: 1 };
	try {
		const raw = storage.getItem(LOOP_STORAGE_KEY);
		let timestamps: number[] = [];
		if (raw) {
			const parsed = JSON.parse(raw);
			if (Array.isArray(parsed)) {
				timestamps = parsed.filter((t) => typeof t === 'number' && now - t < LOOP_WINDOW_MS);
			}
		}
		if (timestamps.length >= MAX_AUTO_RELOADS_PER_WINDOW) {
			return { allowed: false, attempts: timestamps.length };
		}
		timestamps.push(now);
		storage.setItem(LOOP_STORAGE_KEY, JSON.stringify(timestamps));
		return { allowed: true, attempts: timestamps.length };
	} catch {
		return { allowed: true, attempts: 1 };
	}
}

export function resetAutoReloadGuard(storage?: StorageLike | null): void {
	const target = storage ?? (typeof window !== 'undefined' ? window.sessionStorage : null);
	if (!target) return;
	try {
		target.setItem(LOOP_STORAGE_KEY, '[]');
	} catch {
		/* ignore */
	}
}

export async function waitForServerHealthy(
	opts: {
		fetchImpl?: typeof fetch;
		timeoutMs?: number;
		intervalMs?: number;
		healthUrl?: string;
		prevBootId?: string | null;
		prevBuildId?: string | null;
	} = {}
): Promise<boolean> {
	const fetchFn = opts.fetchImpl ?? (typeof fetch === 'function' ? fetch : null);
	if (!fetchFn) return true;
	const timeoutMs = opts.timeoutMs ?? 20_000;
	const intervalMs = opts.intervalMs ?? 400;
	const healthUrl = opts.healthUrl ?? '/api/health';
	const deadline = Date.now() + timeoutMs;

	while (Date.now() < deadline) {
		try {
			const res = await fetchFn(healthUrl, { cache: 'no-store' });
			if (res.ok) {
				let data: { boot_id?: string; build_id?: string; build_stale?: boolean } | null = null;
				if (typeof (res as Response).json === 'function') {
					try {
						data = (await (res as Response).json()) as {
							boot_id?: string;
							build_id?: string;
							build_stale?: boolean;
						};
					} catch {
						data = null;
					}
				}
				// Never reload while the server itself reports its in-memory SvelteKit handler is stale
				if (data?.build_stale === true) {
					/* wait for server auto-restart onto fresh build/ */
				} else if (
					(opts.prevBootId || opts.prevBuildId) &&
					data &&
					(!opts.prevBootId || data.boot_id === opts.prevBootId) &&
					(!opts.prevBuildId || data.build_id === opts.prevBuildId)
				) {
					/* server hasn't restarted onto the new build yet */
				} else {
					return true;
				}
			}
		} catch {
			/* server still restarting */
		}
		const remaining = deadline - Date.now();
		if (remaining <= 0) break;
		await new Promise((r) => setTimeout(r, Math.min(intervalMs, remaining)));
	}
	return false;
}

let reloadInFlight: Promise<boolean> | null = null;

/**
 * Wait for the updated Lattice Web UI server to answer `/api/health`, prime `/`
 * bypassing browser cache, and perform a cache-busted navigation so the browser
 * always loads the newly built HTML + chunk manifest.
 */
export async function hardReloadApp(
	opts: {
		force?: boolean;
		waitForHealth?: boolean;
		delayMs?: number;
		fetchImpl?: typeof fetch;
		storage?: StorageLike | null;
		getHref?: () => string;
		navigate?: (url: string) => void;
		now?: () => number;
		prevBootId?: string | null;
		prevBuildId?: string | null;
	} = {}
): Promise<boolean> {
	if (reloadInFlight && !opts.force) return reloadInFlight;
	const run = (async () => {
		const nowFn = opts.now ?? (() => Date.now());
		const storage =
			opts.storage !== undefined
				? opts.storage
				: typeof window !== 'undefined'
					? window.sessionStorage
					: null;

		if (opts.force) {
			resetAutoReloadGuard(storage);
		} else {
			const slot = tryAcquireAutoReloadSlot(storage, nowFn());
			if (!slot.allowed) {
				return false;
			}
		}

		if (opts.delayMs && opts.delayMs > 0) {
			await new Promise((r) => setTimeout(r, opts.delayMs));
		}

		if (opts.waitForHealth !== false) {
			await waitForServerHealthy({
				fetchImpl: opts.fetchImpl,
				prevBootId: opts.prevBootId,
				prevBuildId: opts.prevBuildId
			});
		}

		const href = opts.getHref
			? opts.getHref()
			: typeof window !== 'undefined'
				? window.location.href
				: '/';
		const targetUrl = buildCacheBustedUrl(href, nowFn());

		const fetchFn = opts.fetchImpl ?? (typeof fetch === 'function' ? fetch : null);
		if (fetchFn) {
			try {
				await fetchFn('/', { cache: 'reload' });
			} catch {
				/* proceed with cache-busted replace even if pre-fetch fails */
			}
		}

		if (opts.navigate) {
			opts.navigate(targetUrl);
		} else if (typeof window !== 'undefined') {
			window.location.replace(targetUrl);
		}
		return true;
	})();

	if (!opts.force) {
		reloadInFlight = run.finally(() => {
			reloadInFlight = null;
		});
		return reloadInFlight;
	}
	return run;
}
