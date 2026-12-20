/**
 * Unified keyboard shortcut parser & matcher for Lattice Web UI (Ovis-parity).
 *
 * Chord format: e.g. `Mod+K`, `Mod+Shift+,`, `Mod+Shift+ArrowUp`, `Alt+1`.
 * - `Mod` matches Cmd (`metaKey`) on macOS and Ctrl (`ctrlKey`) on Linux/Windows
 *   (and also matches Ctrl on macOS when Meta isn't held if desired? Strictly:
 *   `event.ctrlKey || event.metaKey` so both Ctrl and Cmd work seamlessly on Linux/macOS!).
 * - An override value of `null` or `""` disables that shortcut.
 */

export interface ShortcutDef {
	id: string;
	label: string;
	defaultKey: string;
	category: string;
}

export const DEFAULT_SHORTCUTS: ShortcutDef[] = [
	{ id: 'palette', label: 'Command palette', defaultKey: 'Mod+K', category: 'General' },
	{ id: 'settings', label: 'Open settings', defaultKey: 'Mod+Shift+,', category: 'General' },
	{ id: 'toggle-sidebar', label: 'Toggle sidebar', defaultKey: 'Mod+B', category: 'General' },
	{ id: 'find', label: 'Find in sidebar', defaultKey: 'Mod+Shift+F', category: 'Navigation' },
	{ id: 'toggle-view', label: 'Switch pane lens (Terminal / DAG / Files)', defaultKey: 'Mod+Shift+J', category: 'Navigation' },
	{ id: 'focus-input', label: 'Focus active terminal', defaultKey: 'Mod+Shift+E', category: 'Navigation' },
	{ id: 'new-tab', label: 'New tab', defaultKey: 'Mod+Shift+T', category: 'Tabs & Panes' },
	{ id: 'split-right', label: 'Split pane right', defaultKey: 'Mod+Shift+D', category: 'Tabs & Panes' },
	{ id: 'split-down', label: 'Split pane down', defaultKey: 'Mod+Shift+S', category: 'Tabs & Panes' },
	{ id: 'zoom-pane', label: 'Zoom / unzoom pane', defaultKey: 'Mod+Shift+Z', category: 'Tabs & Panes' },
	{ id: 'close-pane', label: 'Close active pane', defaultKey: 'Mod+Shift+W', category: 'Tabs & Panes' },
	{ id: 'previous-pane', label: 'Previous pane', defaultKey: 'Mod+Shift+ArrowUp', category: 'Navigation' },
	{ id: 'next-pane', label: 'Next pane', defaultKey: 'Mod+Shift+ArrowDown', category: 'Navigation' },
	{ id: 'previous-tab', label: 'Previous tab', defaultKey: 'Mod+Shift+[', category: 'Navigation' },
	{ id: 'next-tab', label: 'Next tab', defaultKey: 'Mod+Shift+]', category: 'Navigation' },
	{ id: 'scroll-up', label: 'Scroll up page', defaultKey: 'Mod+Shift+PageUp', category: 'Terminal' },
	{ id: 'scroll-down', label: 'Scroll down page', defaultKey: 'Mod+Shift+PageDown', category: 'Terminal' },
	{ id: 'new-session', label: 'New agent session', defaultKey: 'Mod+Shift+O', category: 'Agents' }
];

export interface ParsedChord {
	mod: boolean;
	shift: boolean;
	alt: boolean;
	key: string; // normalized lowercase key name (e.g. 'k', ',', '[', 'arrowup', 'pageup')
}

const CODE_TO_KEY: Record<string, string> = {
	Comma: ',',
	Period: '.',
	BracketLeft: '[',
	BracketRight: ']',
	Slash: '/',
	Backslash: '\\',
	Minus: '-',
	Equal: '=',
	Backquote: '`'
};

export function normalizeKeyToken(raw: string): string {
	const s = String(raw || '').trim();
	if (!s) return '';
	const lower = s.toLowerCase();
	if (lower === 'esc') return 'escape';
	if (lower === 'space' || lower === ' ') return ' ';
	if (lower === '<') return ',';
	if (lower === '>') return '.';
	if (lower === '{') return '[';
	if (lower === '}') return ']';
	return lower;
}

export function parseShortcutChord(chord: string | null | undefined): ParsedChord | null {
	if (!chord || typeof chord !== 'string') return null;
	const parts = chord
		.split('+')
		.map((p) => p.trim())
		.filter(Boolean);
	if (parts.length === 0) return null;

	let mod = false;
	let shift = false;
	let alt = false;
	let key = '';

	for (const part of parts) {
		const lower = part.toLowerCase();
		if (lower === 'mod' || lower === 'ctrl' || lower === 'control' || lower === 'cmd' || lower === 'meta') {
			mod = true;
		} else if (lower === 'shift') {
			shift = true;
		} else if (lower === 'alt' || lower === 'option') {
			alt = true;
		} else {
			key = normalizeKeyToken(part);
		}
	}
	if (!key) return null;
	return { mod, shift, alt, key };
}

export function eventKeyNormalized(ev: Pick<KeyboardEvent, 'key' | 'code'>): string {
	if (ev.code && ev.code in CODE_TO_KEY) {
		return CODE_TO_KEY[ev.code];
	}
	if (ev.code && /^Key([A-Z])$/.test(ev.code)) {
		return ev.code.slice(3).toLowerCase();
	}
	if (ev.code && /^Digit([0-9])$/.test(ev.code)) {
		return ev.code.slice(5);
	}
	return normalizeKeyToken(ev.key);
}

export function matchesChord(
	ev: Pick<KeyboardEvent, 'key' | 'code' | 'ctrlKey' | 'metaKey' | 'shiftKey' | 'altKey'>,
	chord: ParsedChord
): boolean {
	const evMod = Boolean(ev.ctrlKey || ev.metaKey);
	if (evMod !== chord.mod) return false;
	if (Boolean(ev.shiftKey) !== chord.shift) return false;
	if (Boolean(ev.altKey) !== chord.alt) return false;
	const evKey = eventKeyNormalized(ev);
	return evKey === chord.key;
}

export function matchAppShortcut(
	ev: Pick<KeyboardEvent, 'key' | 'code' | 'ctrlKey' | 'metaKey' | 'shiftKey' | 'altKey' | 'isComposing'>,
	overrides: Record<string, string | null | undefined> = {}
): string | null {
	if (ev.isComposing) return null;
	if (['Control', 'Meta', 'Shift', 'Alt'].includes(ev.key)) return null;

	// Check every defined shortcut against effective binding (override or default)
	for (const sc of DEFAULT_SHORTCUTS) {
		const hasOverride = Object.prototype.hasOwnProperty.call(overrides, sc.id);
		const binding = hasOverride ? overrides[sc.id] : sc.defaultKey;
		if (!binding) continue; // disabled via null / ''
		const parsed = parseShortcutChord(binding);
		if (parsed && matchesChord(ev, parsed)) {
			return sc.id;
		}
	}

	// Preserve secondary Ctrl/Cmd+. alias for Command Palette unless palette was explicitly overridden
	if (!Object.prototype.hasOwnProperty.call(overrides, 'palette')) {
		const dotChord = parseShortcutChord('Mod+.');
		if (dotChord && matchesChord(ev, dotChord)) return 'palette';
	}

	return null;
}

export function formatRecordedChord(
	ev: Pick<KeyboardEvent, 'key' | 'code' | 'ctrlKey' | 'metaKey' | 'shiftKey' | 'altKey'>
): string | null {
	if (['Control', 'Meta', 'Shift', 'Alt', 'Escape'].includes(ev.key)) return null;
	const parts: string[] = [];
	if (ev.ctrlKey || ev.metaKey) parts.push('Mod');
	if (ev.shiftKey) parts.push('Shift');
	if (ev.altKey) parts.push('Alt');
	const norm = eventKeyNormalized(ev);
	if (!norm) return null;
	const displayKey =
		norm.length === 1
			? norm.toUpperCase()
			: ev.key.length > 1
				? ev.key
				: norm.toUpperCase();
	parts.push(displayKey);
	return parts.join('+');
}
