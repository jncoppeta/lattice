/**
 * Singleton preloader for `@xterm/xterm` and addons so mounting a new terminal pane
 * never stalls on dynamic module resolution during workspace/tab switches.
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
