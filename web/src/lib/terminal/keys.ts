/**
 * Ovis-inspired mobile sticky modifier latch & terminal key encoding.
 *
 * Each modifier (`ctrl`, `alt`, `shift`) cycles cleanly across 3 states:
 *   off -> armed (once) -> locked -> off
 *
 * Armed modifiers automatically release after a single key or typed character,
 * while locked modifiers stay active until tapped again or cleared.
 */

export type ModifierName = 'ctrl' | 'alt' | 'shift';

export interface StickyModifiers {
	ctrl: boolean;
	alt: boolean;
	shift: boolean;
}

export interface ModifierLatch {
	held: StickyModifiers;
	locked: StickyModifiers;
}

export type LatchVisual = 'off' | 'once' | 'locked';

export function emptyModifiers(): StickyModifiers {
	return { ctrl: false, alt: false, shift: false };
}

export function emptyLatch(): ModifierLatch {
	return { held: emptyModifiers(), locked: emptyModifiers() };
}

export function latchState(latch: ModifierLatch, mod: ModifierName): LatchVisual {
	if (latch.locked[mod]) return 'locked';
	if (latch.held[mod]) return 'once';
	return 'off';
}

export function hasActiveModifier(latch: ModifierLatch): boolean {
	return latch.held.ctrl || latch.held.alt || latch.held.shift;
}

/** 3-state modifier cycle: off -> once (armed) -> locked -> off */
export function stepModifier(latch: ModifierLatch, mod: ModifierName): ModifierLatch {
	const wasHeld = latch.held[mod];
	const wasLocked = latch.locked[mod];
	const nextHeld = !wasLocked;
	const nextLocked = wasHeld && !wasLocked;
	return {
		held: { ...latch.held, [mod]: nextHeld },
		locked: { ...latch.locked, [mod]: nextLocked }
	};
}

/** Release non-locked armed modifiers after a key or character is sent. */
export function releaseLatched(latch: ModifierLatch): ModifierLatch {
	const nextHeld: StickyModifiers = {
		ctrl: latch.held.ctrl && latch.locked.ctrl,
		alt: latch.held.alt && latch.locked.alt,
		shift: latch.held.shift && latch.locked.shift
	};
	if (
		nextHeld.ctrl === latch.held.ctrl &&
		nextHeld.alt === latch.held.alt &&
		nextHeld.shift === latch.held.shift
	) {
		return latch;
	}
	return { held: nextHeld, locked: { ...latch.locked } };
}

export type SpecialKeyName =
	| 'Escape'
	| 'Tab'
	| 'Enter'
	| 'Backspace'
	| 'CtrlC'
	| 'ArrowUp'
	| 'ArrowDown'
	| 'ArrowLeft'
	| 'ArrowRight';

function xtermModParam(mods: StickyModifiers): number {
	return 1 + (mods.shift ? 1 : 0) + (mods.alt ? 2 : 0) + (mods.ctrl ? 4 : 0);
}

/** Encode a special toolbar key under the currently active sticky modifiers. */
export function encodeSpecialKey(key: SpecialKeyName, mods: StickyModifiers): string {
	switch (key) {
		case 'Escape':
			return '\x1b';
		case 'CtrlC':
			return '\x03';
		case 'Tab':
			if (mods.shift) return '\x1b[Z';
			return mods.alt ? '\x1b\t' : '\t';
		case 'Enter':
			// Shift+Enter or Alt+Enter inserts a newline in coding agent TUIs
			if (mods.shift || mods.alt) return '\x1b\r';
			return '\r';
		case 'Backspace':
			if (mods.ctrl) return mods.alt ? '\x1b\x08' : '\x08';
			return mods.alt ? '\x1b\x7f' : '\x7f';
		case 'ArrowUp':
		case 'ArrowDown':
		case 'ArrowLeft':
		case 'ArrowRight': {
			const code =
				key === 'ArrowUp' ? 'A' : key === 'ArrowDown' ? 'B' : key === 'ArrowRight' ? 'C' : 'D';
			const p = xtermModParam(mods);
			return p === 1 ? `\x1b[${code}` : `\x1b[1;${p}${code}`;
		}
	}
}

const SHIFT_SYMBOL_MAP: Record<string, string> = {
	'1': '!',
	'2': '@',
	'3': '#',
	'4': '$',
	'5': '%',
	'6': '^',
	'7': '&',
	'8': '*',
	'9': '(',
	'0': ')',
	'-': '_',
	'=': '+',
	'[': '{',
	']': '}',
	'\\': '|',
	';': ':',
	"'": '"',
	',': '<',
	'.': '>',
	'/': '?',
	'`': '~'
};

function shiftChar(ch: string): string {
	if (ch >= 'a' && ch <= 'z') return ch.toUpperCase();
	return SHIFT_SYMBOL_MAP[ch] ?? ch;
}

const CTRL_DIGIT_MAP: Record<string, string> = {
	'2': '\x00',
	'3': '\x1b',
	'4': '\x1c',
	'5': '\x1d',
	'6': '\x1e',
	'7': '\x1f',
	'8': '\x7f'
};

/** Encode a single printable character with Ctrl (and optional Alt). */
export function encodeCtrlChar(ch: string, alt = false): string | null {
	if (!ch || ch.length !== 1) return null;
	let ctrlCh: string | null = null;
	const upper = ch.toUpperCase();
	const code = upper.charCodeAt(0);
	if (code >= 64 && code <= 95) {
		// @, A-Z, [, \, ], ^, _
		ctrlCh = String.fromCharCode(code - 64);
	} else if (ch === ' ') {
		ctrlCh = '\x00';
	} else if (ch === '/') {
		ctrlCh = '\x1f';
	} else if (ch === '?') {
		ctrlCh = '\x7f';
	} else if (CTRL_DIGIT_MAP[ch]) {
		ctrlCh = CTRL_DIGIT_MAP[ch];
	}
	if (ctrlCh === null) return null;
	return alt ? `\x1b${ctrlCh}` : ctrlCh;
}

const ESC_ARROW_MAP: Record<string, SpecialKeyName> = {
	'\x1b[A': 'ArrowUp',
	'\x1b[B': 'ArrowDown',
	'\x1b[C': 'ArrowRight',
	'\x1b[D': 'ArrowLeft',
	'\x1bOA': 'ArrowUp',
	'\x1bOB': 'ArrowDown',
	'\x1bOC': 'ArrowRight',
	'\x1bOD': 'ArrowLeft'
};

/**
 * Transform typed soft-keyboard / IME data under held/locked mobile modifiers.
 * Returns transformed terminal bytes and whether a modifier was consumed.
 *
 * Handles:
 * - Single letters/symbols under Shift, Ctrl, Alt, Ctrl+Alt, Alt+Shift
 * - Enter, Tab, Backspace, and ANSI arrow sequences from xterm `onData`
 * - Multi-character IME/swipe commits when Shift is locked (shifts every char)
 *   or Shift is armed once (shifts the first char and releases)
 */
export function applyModifiersToData(
	data: string,
	mods: StickyModifiers,
	locked?: StickyModifiers
): { out: string; consumed: boolean } {
	if (!data || (!mods.ctrl && !mods.alt && !mods.shift)) {
		return { out: data, consumed: false };
	}

	// Single Enter, Tab, or Backspace coming from soft keyboard while a modifier is latched
	if (data === '\r' || data === '\n') {
		return { out: encodeSpecialKey('Enter', mods), consumed: true };
	}
	if (data === '\t') {
		return { out: encodeSpecialKey('Tab', mods), consumed: true };
	}
	if (data === '\x7f' || data === '\b') {
		return { out: encodeSpecialKey('Backspace', mods), consumed: true };
	}

	// Unmodified ANSI arrow sequence arriving while a mobile modifier is latched
	const arrowKey = ESC_ARROW_MAP[data];
	if (arrowKey) {
		return { out: encodeSpecialKey(arrowKey, mods), consumed: true };
	}

	// Never mangle other escape sequences (mouse reports, bracketed paste, CSI/OSC)
	if (data.startsWith('\x1b')) {
		return { out: data, consumed: false };
	}

	// Single printable character
	if (data.length === 1) {
		let ch = data;
		if (mods.ctrl) {
			const encoded = encodeCtrlChar(ch, mods.alt);
			if (encoded !== null) {
				return { out: encoded, consumed: true };
			}
			// Fallback for characters without an ASCII control mapping (still consume modifier)
			return { out: mods.alt ? `\x1b${ch}` : ch, consumed: true };
		}
		if (mods.shift) {
			ch = shiftChar(ch);
		}
		if (mods.alt) {
			return { out: `\x1b${ch}`, consumed: true };
		}
		return { out: ch, consumed: true };
	}

	// Multi-character mobile IME / swipe commit while Shift is active (without Ctrl/Alt)
	if (mods.shift && !mods.ctrl && !mods.alt) {
		if (locked?.shift) {
			let shifted = '';
			for (const ch of data) {
				shifted += shiftChar(ch);
			}
			return { out: shifted, consumed: true };
		}
		// Shift armed once: capitalize/shift first character and release
		return { out: shiftChar(data[0]) + data.slice(1), consumed: true };
	}

	return { out: data, consumed: false };
}

const MODIFIER_ONLY_KEYS = new Set([
	'Shift',
	'Control',
	'Alt',
	'Meta',
	'CapsLock',
	'AltGraph',
	'NumLock',
	'ScrollLock',
	'Unidentified',
	'Process',
	'Dead'
]);

const SPECIAL_EVENT_KEY_MAP: Record<string, SpecialKeyName> = {
	Escape: 'Escape',
	Tab: 'Tab',
	Enter: 'Enter',
	Backspace: 'Backspace',
	ArrowUp: 'ArrowUp',
	ArrowDown: 'ArrowDown',
	ArrowLeft: 'ArrowLeft',
	ArrowRight: 'ArrowRight'
};

export interface KeyEventLike {
	key: string;
	ctrlKey?: boolean;
	altKey?: boolean;
	shiftKey?: boolean;
	metaKey?: boolean;
	isComposing?: boolean;
}

/**
 * Encode a `keydown` event when one or more mobile sticky modifiers are latched.
 * Returns `null` when the event should pass through untouched (e.g., Android IME
 * `Unidentified` keydown, modifier-only keys, or Meta shortcuts).
 */
export function encodeKeyEventUnderModifiers(
	event: KeyEventLike,
	held: StickyModifiers,
	locked?: StickyModifiers
): { out: string; consumed: boolean } | null {
	if (!held.ctrl && !held.alt && !held.shift) return null;
	if (event.isComposing || event.metaKey) return null;
	if (!event.key || MODIFIER_ONLY_KEYS.has(event.key)) return null;

	const effective: StickyModifiers = {
		ctrl: Boolean(event.ctrlKey || held.ctrl),
		alt: Boolean(event.altKey || held.alt),
		shift: Boolean(event.shiftKey || held.shift)
	};

	const special = SPECIAL_EVENT_KEY_MAP[event.key];
	if (special) {
		return { out: encodeSpecialKey(special, effective), consumed: true };
	}

	if (event.key.length === 1) {
		return applyModifiersToData(event.key, effective, locked);
	}

	return null;
}

export interface MouseClickMods {
	ctrlKey?: boolean;
	metaKey?: boolean;
	altKey?: boolean;
	shiftKey?: boolean;
}

/**
 * Encode a 0-based terminal cell click as an xterm SGR 1006 mouse press + release sequence.
 * Button: 0 = left, 1 = middle, 2 = right.
 */
export function encodeSgrMouseClick(
	col: number,
	row: number,
	button = 0,
	mods: MouseClickMods = {}
): string {
	const x = Math.max(1, Math.floor(col) + 1);
	const y = Math.max(1, Math.floor(row) + 1);
	const cb =
		(button & 3) |
		(mods.shiftKey ? 4 : 0) |
		(mods.altKey ? 8 : 0) |
		(mods.ctrlKey ? 16 : 0);
	return `\x1b[<${cb};${x};${y}M\x1b[<${cb};${x};${y}m`;
}
