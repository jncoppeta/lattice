/**
 * Lightweight OS & browser platform detection helpers for macOS / Safari UX parity.
 */

export interface PlatformNavigatorLike {
	platform?: string;
	userAgent?: string;
	userAgentData?: { platform?: string };
}

export function isMacPlatform(nav?: PlatformNavigatorLike | null): boolean {
	const target = nav ?? (typeof navigator !== 'undefined' ? (navigator as PlatformNavigatorLike) : null);
	if (!target) return false;
	const uad = String(target.userAgentData?.platform || '');
	if (uad) return /mac/i.test(uad);
	const plat = String(target.platform || '');
	if (plat) return /mac|iphone|ipad|ipod/i.test(plat);
	const ua = String(target.userAgent || '');
	return /macintosh|mac os x|iphone|ipad|ipod/i.test(ua);
}

export function isSafariBrowser(nav?: PlatformNavigatorLike | null): boolean {
	const target = nav ?? (typeof navigator !== 'undefined' ? (navigator as PlatformNavigatorLike) : null);
	if (!target) return false;
	const ua = String(target.userAgent || '');
	if (!ua) return false;
	return /safari/i.test(ua) && !/chrome|chromium|crios|edg|edgios|fxios|firefox|opr|opera/i.test(ua);
}

export function formatPlatformShortcut(chord: string, nav?: PlatformNavigatorLike | null): string {
	const mac = isMacPlatform(nav);
	const parts = String(chord || '')
		.split('+')
		.map((p) => p.trim())
		.filter(Boolean);
	if (parts.length === 0) return '';
	if (mac) {
		return parts
			.map((part) => {
				const lower = part.toLowerCase();
				if (lower === 'mod' || lower === 'cmd' || lower === 'meta') return '⌘';
				if (lower === 'ctrl' || lower === 'control') return '⌃';
				if (lower === 'shift') return '⇧';
				if (lower === 'alt' || lower === 'option') return '⌥';
				return part.length === 1 ? part.toUpperCase() : part;
			})
			.join('');
	}
	return parts
		.map((part) => {
			const lower = part.toLowerCase();
			if (lower === 'mod') return 'Ctrl';
			return part.length === 1 ? part.toUpperCase() : part;
		})
		.join('+');
}

/**
 * Determine whether a key event should copy the active terminal selection instead of
 * forwarding the keystroke (e.g. SIGINT `\x03`) to the PTY.
 *
 * - On macOS: `Cmd+C` (`metaKey`) and `Ctrl+Shift+C` copy; bare `Ctrl+C` ALWAYS sends SIGINT.
 * - On Linux/Windows: `Ctrl+Shift+C`, `Cmd+C`, and bare `Ctrl+C` (when text is selected) copy.
 */
export function shouldCopyTerminalSelection(
	event: Pick<KeyboardEvent, 'key' | 'ctrlKey' | 'shiftKey' | 'altKey' | 'metaKey'>,
	hasSelection: boolean,
	mac = isMacPlatform()
): boolean {
	if (!hasSelection) return false;
	const key = String(event.key || '').toLowerCase();
	if (key !== 'c' || event.altKey) return false;
	// Cmd+C (macOS)
	if (event.metaKey && !event.ctrlKey) return true;
	// Ctrl+Shift+C (universal terminal copy)
	if (event.ctrlKey && event.shiftKey && !event.metaKey) return true;
	// Bare Ctrl+C copies ONLY on non-macOS when a selection exists; on macOS Ctrl+C is strictly SIGINT
	if (!mac && event.ctrlKey && !event.shiftKey && !event.metaKey) return true;
	return false;
}

const CLIPBOARD_IMAGE_PRIORITY: Record<string, number> = {
	'image/png': 5,
	'image/webp': 4,
	'image/jpeg': 3,
	'image/jpg': 3,
	'image/gif': 2,
	'image/bmp': 1,
	'image/tiff': 0
};

/**
 * Pick the highest-fidelity image MIME type from a `ClipboardItem.types` list so macOS Safari
 * (which often exposes both `image/tiff` and `image/png`) prefers lossless PNG over TIFF.
 */
export function pickPreferredClipboardImageType(types: readonly string[]): string | null {
	const images = types.filter((t) => String(t).toLowerCase().startsWith('image/'));
	if (images.length === 0) return null;
	return (
		images
			.slice()
			.sort(
				(a, b) =>
					(CLIPBOARD_IMAGE_PRIORITY[b.toLowerCase()] ?? -1) -
					(CLIPBOARD_IMAGE_PRIORITY[a.toLowerCase()] ?? -1)
			)[0] ?? null
	);
}
