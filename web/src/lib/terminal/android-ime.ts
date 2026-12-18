/**
 * Mobile / Android (Samsung Keyboard & Gboard) IME sanitizer and held-draft helper.
 *
 * Solves two root-cause bugs in stock `@xterm/xterm` on Android keyboards:
 * 1. Stock xterm's `CompositionHelper` both:
 *    - uses `newValue.replace(oldValue, '')` on `keydown(229)` (whenever Samsung Keyboard or
 *      Gboard autocorrects a word, turns double-space into `. `, or edits a composing region,
 *      `.replace()` fails and re-sends the ENTIRE accumulated `textarea.value` back into the PTY!),
 *    - and lacks `committedValue` tracking when Samsung Keyboard calls `setComposingRegion` on
 *      already-sent words, causing `"hello"` -> `"hello hello"` -> `"hihihi"` -> `"hello hello..."`
 *      duplication on every keystroke.
 * 2. Pressing Backspace (`\x7f`) while disconnected used to append literal `0x7f` DEL bytes
 *    into `heldDraft`, rendering as missing-glyph boxes (`▯▯▯`).
 */

/**
 * Update a disconnected held-input draft buffer with raw terminal input.
 * Handles Backspace (`\x7f` / `\x08`) cleanly and strips all non-printable control
 * characters so held drafts never display missing-glyph boxes.
 */
const ANSI_SEQ_RE = /\x1b(?:\][^\x07\x1b]*(?:\x07|\x1b\\)|\[[0-?]*[ -/]*[@-~]|[@-Z\\-_])/g;

export function applyHeldDraftInput(current: string, data: string, maxLen = 4096): string {
	if (!data) return current;
	const stripped = data.replace(ANSI_SEQ_RE, '');
	if (!stripped) return current;
	const chars = Array.from(current);
	for (const ch of Array.from(stripped)) {
		const code = ch.codePointAt(0) ?? 0;
		if (code === 0x7f || code === 0x08) {
			chars.pop();
			continue;
		}
		if (code === 0x0d || code === 0x0a) {
			if (chars.length > 0 && chars[chars.length - 1] !== ' ') {
				chars.push(' ');
			}
			continue;
		}
		if (code < 0x20 || (code >= 0x80 && code <= 0x9f)) {
			continue;
		}
		chars.push(ch);
	}
	const next = chars.join('');
	return next.length > maxLen ? next.slice(-maxLen) : next;
}

/**
 * Compute minimal terminal byte diff (DELs + inserted suffix) between two textarea
 * snapshots using Unicode code points so surrogate pairs (emoji) are never split,
 * and edits/autocorrects NEVER re-send the shared prefix.
 */
export function computeImeDiff(before: string, after: string): string {
	if (before === after) return '';
	const a = Array.from(before);
	const b = Array.from(after);
	let prefix = 0;
	while (prefix < a.length && prefix < b.length && a[prefix] === b[prefix]) {
		prefix++;
	}
	const delCount = a.length - prefix;
	const inserted = b.slice(prefix).join('');
	return '\x7f'.repeat(delCount) + inserted;
}

/**
 * Pure stateful diff engine for mobile/Android `<textarea>` IME tracking.
 *
 * Core invariant: `committed` ALWAYS equals the exact string inside `textarea.value`
 * that has already been sent to the PTY. We NEVER wipe `textarea.value` mid-sentence
 * (which fights Android's Java-side `InputConnection` and triggers full-line replays);
 * instead every `input` / `compositionend` emits ONLY `computeImeDiff(committed, nextValue)`.
 */
export class MobileImeDiffEngine {
	committed = '';
	isComposing = false;

	reset(): void {
		this.committed = '';
		this.isComposing = false;
	}

	onCompositionStart(currentValue: string): void {
		this.isComposing = true;
		// If the browser externally cleared the textarea while idle, sync committed cleanly
		// rather than emitting spurious Backspaces on the next letter.
		if (currentValue === '' && this.committed !== '') {
			this.committed = '';
		}
	}

	/**
	 * Process a textarea value update (`input` or `compositionend`) and return the exact
	 * minimal byte sequence to send to the PTY (or `''` if nothing changed).
	 */
	syncValue(nextValue: string, inputType = ''): string {
		if (inputType === 'insertLineBreak' || inputType === 'insertParagraph') {
			const withoutNl = nextValue.replace(/\r?\n$/, '');
			const diff = withoutNl ? computeImeDiff(this.committed, withoutNl) : '';
			this.committed = '';
			this.isComposing = false;
			return diff + '\r';
		}

		// Backspace when textarea is already empty -> send 1 DEL directly to PTY
		if (inputType === 'deleteContentBackward' && this.committed === '' && nextValue === '') {
			return '\x7f';
		}

		// Trailing newline injected by mobile keyboard Enter key
		if (nextValue.endsWith('\n') && !this.committed.endsWith('\n')) {
			const withoutNl = nextValue.replace(/\r?\n$/, '');
			const diff = computeImeDiff(this.committed, withoutNl);
			this.committed = '';
			this.isComposing = false;
			return diff + '\r';
		}

		// If the textarea was unexpectedly emptied outside a delete event, re-baseline silently
		if (nextValue === '' && this.committed.length > 1 && !inputType.startsWith('delete')) {
			this.committed = '';
			return '';
		}

		const diff = computeImeDiff(this.committed, nextValue);
		this.committed = nextValue;
		return diff;
	}

	onCompositionEnd(finalValue: string): string {
		this.isComposing = false;
		const diff = computeImeDiff(this.committed, finalValue);
		this.committed = finalValue;
		return diff;
	}
}

export interface MobileImeGuardOptions {
	/** Return true when this guard should intercept IME events (mobile / coarse touch / Android). */
	isEnabled: () => boolean;
	/** Return true if a Ctrl or Alt sticky modifier is active (for instant single-letter chords). */
	hasCtrlOrAltModifier: () => boolean;
	/** Transform a single letter under Ctrl/Alt and consume the modifier; return true if handled. */
	handleModifierLetter: (letter: string) => boolean;
	/** Send final sanitized text (or DELs) to the PTY, respecting Shift/Ctrl/Alt latches. */
	onCommit: (data: string) => void;
}

export interface MobileImeGuardController {
	/** Clear internal buffer tracking (call on Enter, Esc, Tab, toolbar arrows, blur, or pane switch). */
	clearBuffer: () => void;
	dispose: () => void;
}

/**
 * Detect whether the current browser is Android / mobile touch where Samsung Keyboard
 * or Gboard IME composition bugs occur on hidden `<textarea>` elements.
 */
export function isAndroidOrTouchIme(): boolean {
	if (typeof navigator === 'undefined') return false;
	const ua = navigator.userAgent || '';
	if (/Android/i.test(ua)) return true;
	if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
		return window.matchMedia('(pointer: coarse)').matches;
	}
	return false;
}

/**
 * Attach capture-phase IME sanitization onto xterm's `<textarea>` so Android Samsung
 * Keyboard and Gboard NEVER duplicate/re-paste previously typed text into the PTY.
 */
export function attachMobileImeGuard(
	host: HTMLElement,
	textarea: HTMLTextAreaElement,
	opts: MobileImeGuardOptions
): MobileImeGuardController {
	const engine = new MobileImeDiffEngine();
	let suppressNextCompEnd = false;
	let suppressLineBreakUntil = 0;

	const clearAll = () => {
		engine.reset();
		if (textarea.value !== '') {
			textarea.value = '';
		}
	};

	const nowMs = () => (typeof performance !== 'undefined' ? performance.now() : Date.now());

	const onCompositionStart = (ev: CompositionEvent) => {
		if (ev.target !== textarea || !opts.isEnabled()) return;
		suppressNextCompEnd = false;
		engine.onCompositionStart(textarea.value || '');
		ev.stopPropagation();
		ev.stopImmediatePropagation();
	};

	const onCompositionUpdate = (ev: CompositionEvent) => {
		if (ev.target !== textarea || !opts.isEnabled()) return;
		ev.stopPropagation();
		ev.stopImmediatePropagation();
	};

	const onCompositionEnd = (ev: CompositionEvent) => {
		if (ev.target !== textarea || !opts.isEnabled()) return;
		ev.stopPropagation();
		ev.stopImmediatePropagation();
		if (suppressNextCompEnd) {
			suppressNextCompEnd = false;
			clearAll();
			return;
		}
		const finalVal = textarea.value ?? '';
		if (finalVal.endsWith('\n')) {
			const diff = engine.syncValue(finalVal, 'insertLineBreak');
			clearAll();
			suppressLineBreakUntil = nowMs() + 120;
			if (diff) opts.onCommit(diff);
			return;
		}
		const diff = engine.onCompositionEnd(finalVal);
		if (diff) {
			opts.onCommit(diff);
		}
	};

	const onInput = (ev: Event) => {
		if (ev.target !== textarea || !opts.isEnabled()) return;
		const inputEv = ev as InputEvent;
		const type = inputEv.inputType || '';

		// Never interfere with native clipboard paste or drag-drop (handled by TerminalPane onPaste)
		if (type === 'insertFromPaste' || type === 'insertFromDrop') {
			clearAll();
			return;
		}

		// Stop stock xterm's broken `CompositionHelper` / `textarea.value` handlers completely
		ev.stopPropagation();
		ev.stopImmediatePropagation();

		const isLineBreak =
			type === 'insertLineBreak' ||
			type === 'insertParagraph' ||
			(textarea.value || '').endsWith('\n');

		// Avoid double-submitting Enter when a keyboard fires BOTH `keydown(Enter)` and `input(insertLineBreak)`
		if (isLineBreak && nowMs() < suppressLineBreakUntil) {
			if (textarea.value !== '') textarea.value = '';
			return;
		}

		// Instant Ctrl/Alt chord on a single composing letter (e.g. Ctrl+C while Gboard composes 'c')
		if (type === 'insertCompositionText' && opts.hasCtrlOrAltModifier()) {
			const added = computeImeDiff(engine.committed, textarea.value || '');
			const letter = added.length === 1 && !added.startsWith('\x1b') && added !== '\x7f' ? added : inputEv.data || '';
			if (letter.length === 1 && !letter.startsWith('\x1b')) {
				if (opts.handleModifierLetter(letter)) {
					ev.preventDefault();
					suppressNextCompEnd = true;
					clearAll();
					if (document.activeElement === textarea) {
						textarea.blur();
						textarea.focus({ preventScroll: true });
					}
					return;
				}
			}
		}

		const nextVal = textarea.value || '';
		const wasComposing = engine.isComposing;
		const diff = engine.syncValue(nextVal, type);
		if (isLineBreak) {
			if (wasComposing) suppressNextCompEnd = true;
			suppressLineBreakUntil = nowMs() + 120;
			if (textarea.value !== '') textarea.value = '';
		}
		if (diff) {
			opts.onCommit(diff);
		}
	};

	const onKeyDown = (ev: KeyboardEvent) => {
		if (ev.target !== textarea || !opts.isEnabled()) return;

		// Handle explicit Enter BEFORE composition guards so pressing Enter while a word is still
		// underlined/composing on Android Gboard or Samsung Keyboard NEVER gets swallowed!
		if (
			(ev.key === 'Enter' || ev.keyCode === 13) &&
			!ev.ctrlKey &&
			!ev.metaKey &&
			!ev.altKey
		) {
			ev.preventDefault();
			ev.stopPropagation();
			ev.stopImmediatePropagation();
			const wasComposing = ev.isComposing || engine.isComposing;
			const rawVal = (textarea.value || '').replace(/\r?\n$/, '');
			const pendingDiff = rawVal ? computeImeDiff(engine.committed, rawVal) : '';
			if (wasComposing) suppressNextCompEnd = true;
			suppressLineBreakUntil = nowMs() + 120;
			clearAll();
			opts.onCommit(pendingDiff + (ev.shiftKey ? '\x1b\r' : '\r'));
			return;
		}

		// Any explicit Esc, Tab, or Arrow clears the textarea baseline cleanly even if composition was stuck
		if (ev.key === 'Escape' || ev.key === 'Tab' || ev.key.startsWith('Arrow')) {
			if (ev.isComposing || engine.isComposing) suppressNextCompEnd = true;
			clearAll();
			return;
		}

		// Block stock xterm's `keydown(229)` `_handleAnyTextareaChanges` fallback (the exact
		// `newValue.replace(oldValue, '')` bug that pastes back the entire accumulated line!)
		if (ev.keyCode === 229 || ev.key === 'Unidentified' || ev.isComposing || engine.isComposing) {
			ev.stopPropagation();
			ev.stopImmediatePropagation();
			return;
		}
		// Explicit non-229 Backspace (keyCode 8) when textarea has text: let browser edit textarea
		// cleanly so xterm doesn't double-delete alongside `deleteContentBackward`
		if (ev.key === 'Backspace' && textarea.value.length > 0) {
			ev.stopPropagation();
			ev.stopImmediatePropagation();
		}
	};

	const onBlur = (ev: FocusEvent) => {
		if (ev.target !== textarea) return;
		suppressNextCompEnd = false;
		clearAll();
	};

	// Attach on `host` (ancestor of `textarea`) in true CAPTURING_PHASE so we ALWAYS
	// intercept before xterm's own AT_TARGET listeners on `textarea`!
	host.addEventListener('compositionstart', onCompositionStart, { capture: true });
	host.addEventListener('compositionupdate', onCompositionUpdate, { capture: true });
	host.addEventListener('compositionend', onCompositionEnd, { capture: true });
	host.addEventListener('input', onInput, { capture: true });
	host.addEventListener('keydown', onKeyDown, { capture: true });
	host.addEventListener('blur', onBlur, { capture: true });

	return {
		clearBuffer: () => {
			clearAll();
		},
		dispose: () => {
			host.removeEventListener('compositionstart', onCompositionStart, { capture: true });
			host.removeEventListener('compositionupdate', onCompositionUpdate, { capture: true });
			host.removeEventListener('compositionend', onCompositionEnd, { capture: true });
			host.removeEventListener('input', onInput, { capture: true });
			host.removeEventListener('keydown', onKeyDown, { capture: true });
			host.removeEventListener('blur', onBlur, { capture: true });
		}
	};
}
