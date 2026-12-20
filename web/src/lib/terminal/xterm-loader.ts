/**
 * Singleton preloader for `@xterm/xterm` and addons plus a shared LRU WebGL2
 * context pool so switching between warm tabs NEVER destroys and recreates
 * `<canvas>` (eliminating tab-switch flash while staying safely below browser
 * WebGL context limits).
 */

export interface XtermBundle {
	Terminal: typeof import('@xterm/xterm').Terminal;
	FitAddon: typeof import('@xterm/addon-fit').FitAddon;
	WebLinksAddon: typeof import('@xterm/addon-web-links').WebLinksAddon;
	WebglAddon: typeof import('@xterm/addon-webgl').WebglAddon | null;
}

let bundlePromise: Promise<XtermBundle> | null = null;

export function loadXtermBundle(): Promise<XtermBundle> {
	if (!bundlePromise) {
		bundlePromise = Promise.all([
			import('@xterm/xterm'),
			import('@xterm/addon-fit'),
			import('@xterm/addon-web-links'),
			import('@xterm/addon-webgl').catch(() => null)
		]).then(([xterm, fit, links, webgl]) => ({
			Terminal: xterm.Terminal,
			FitAddon: fit.FitAddon,
			WebLinksAddon: links.WebLinksAddon,
			WebglAddon: webgl?.WebglAddon ?? null
		}));
	}
	return bundlePromise;
}

if (typeof window !== 'undefined') {
	void loadXtermBundle();
}

import { isSafariBrowser } from '$lib/platform';

const MAX_WARM_WEBGL_CONTEXTS = isSafariBrowser() ? 4 : 8;

interface WebglPoolEntry {
	id: string;
	isVisible: () => boolean;
	evict: () => void;
}

const webglPool = new Map<string, WebglPoolEntry>();

export function registerWebglContext(
	id: string,
	isVisible: () => boolean,
	evict: () => void
): void {
	if (webglPool.has(id)) {
		webglPool.delete(id);
	}
	// Evict oldest HIDDEN contexts first if we exceed the warm pool budget
	while (webglPool.size >= MAX_WARM_WEBGL_CONTEXTS) {
		let victim: WebglPoolEntry | null = null;
		for (const entry of webglPool.values()) {
			if (!entry.isVisible()) {
				victim = entry;
				break;
			}
		}
		if (!victim) break;
		webglPool.delete(victim.id);
		try {
			victim.evict();
		} catch {
			/* ignore */
		}
	}
	webglPool.set(id, { id, isVisible, evict });
}

export function touchWebglContext(id: string): void {
	const existing = webglPool.get(id);
	if (!existing) return;
	webglPool.delete(id);
	webglPool.set(id, existing);
}

export function releaseWebglContext(id: string): void {
	webglPool.delete(id);
}
