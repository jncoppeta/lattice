/**
 * Ovis-inspired visualViewport tracker.
 *
 * Publishes `--app-height` and `data-keyboard="true"` on `<html>` so the app flex column
 * shrinks cleanly above the mobile virtual keyboard and keeps the pinned MobileKeyBar
 * right above the soft keyboard with zero fixed-position drift.
 *
 * Also broadcasts real keyboard visibility transitions so TerminalPane / MobileKeyBar
 * recover immediately when Android's Back button dismisses the keyboard without blurring
 * xterm's helper textarea.
 */

const keyboardListeners = new Set<(open: boolean) => void>();
let lastKeyboardVisible = false;

export function isVirtualKeyboardOpen(): boolean {
	if (typeof document === 'undefined') return false;
	return document.documentElement.dataset.keyboard === 'true';
}

export function onKeyboardVisibilityChange(listener: (open: boolean) => void): () => void {
	keyboardListeners.add(listener);
	return () => {
		keyboardListeners.delete(listener);
	};
}

function notifyKeyboardVisibility(open: boolean) {
	if (open === lastKeyboardVisible) return;
	lastKeyboardVisible = open;
	for (const listener of keyboardListeners) {
		try {
			listener(open);
		} catch {
			/* isolate listener failures */
		}
	}
}

export function attachViewportTracker(): () => void {
	if (typeof window === 'undefined') return () => {};

	const root = document.documentElement;
	const vv = window.visualViewport;
	const baselineByWidth = new Map<number, number>();
	let settleTimer: ReturnType<typeof setTimeout> | null = null;

	const sync = () => {
		const width = Math.round(vv ? vv.width : window.innerWidth);
		const height = Math.round(vv ? vv.height : window.innerHeight);
		const clientW = document.documentElement.clientWidth || window.innerWidth;
		const prevBase = baselineByWidth.get(width) ?? 0;
		const reference = Math.max(prevBase, window.innerHeight, height);
		baselineByWidth.set(width, reference);

		const notPinchZoomed = Math.abs(width - clientW) < 4;
		const keyboardVisible = notPinchZoomed && reference - height > Math.max(110, reference * 0.18);

		if (keyboardVisible) {
			root.dataset.keyboard = 'true';
			root.style.setProperty('--app-height', `${height}px`);
			if (window.scrollY !== 0) window.scrollTo(0, 0);
		} else {
			delete root.dataset.keyboard;
			if (vv && height > 0 && Math.abs(height - window.innerHeight) > 2) {
				root.style.setProperty('--app-height', `${height}px`);
			} else {
				root.style.removeProperty('--app-height');
			}
		}
		notifyKeyboardVisibility(keyboardVisible);
	};

	const onViewportChange = () => {
		if (settleTimer) clearTimeout(settleTimer);
		// Immediate sync plus a 40ms settle pass for iOS/iPadOS transient dips
		sync();
		settleTimer = setTimeout(() => {
			settleTimer = null;
			sync();
		}, 40);
	};

	sync();
	vv?.addEventListener('resize', onViewportChange);
	vv?.addEventListener('scroll', onViewportChange);
	window.addEventListener('resize', onViewportChange);
	window.addEventListener('orientationchange', onViewportChange);

	return () => {
		if (settleTimer) clearTimeout(settleTimer);
		vv?.removeEventListener('resize', onViewportChange);
		vv?.removeEventListener('scroll', onViewportChange);
		window.removeEventListener('resize', onViewportChange);
		window.removeEventListener('orientationchange', onViewportChange);
		delete root.dataset.keyboard;
		root.style.removeProperty('--app-height');
		notifyKeyboardVisibility(false);
	};
}
