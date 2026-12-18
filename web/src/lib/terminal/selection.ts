/**
 * Panel-aware mouse selection, direct PTY click forwarding, and OSC 52 clipboard
 * reservation for live TUIs running inside xterm.js.
 *
 * - Clicking anywhere inside the PTY window focuses the terminal and delivers mouse
 *   clicks cleanly to the backend when mouse reporting is active:
 *   - Native OSC 52 TUIs (`opencode`, `codex`): plain left-click & drag pass straight
 *     through xterm's SGR mouse encoder so clicking tabs/buttons/links AND panel-bounded
 *     drag selection both work natively. On drag release, we reserve a deferred
 *     `ClipboardItem` write (Ovis `reserveCopy` pattern) for the async OSC 52 reply.
 *     Holding Shift+drag (or Option+drag on macOS) overrides to raw xterm selection.
 *   - Other TUIs (`claude`, `grok`, `agy`, `vim`, `htop`, etc.): plain left-drag selects
 *     text in xterm and auto-copies on `mouseup`, while single-cell clicks send exact
 *     SGR 1006 press+release coordinates directly to the PTY backend via `sendInput`.
 */

import type { Terminal } from '@xterm/xterm';
import { copyToClipboard, normalizeCopiedNewlines } from '$lib/terminal/clipboard';
import { encodeSgrMouseClick } from '$lib/terminal/keys';

const NATIVE_DRAG_OSC52_PROGRAMS = new Set(['opencode', 'codex']);

export function usesNativeTuiSelection(program: string): boolean {
	return NATIVE_DRAG_OSC52_PROGRAMS.has(String(program || '').trim().toLowerCase());
}

export { encodeSgrMouseClick };

interface Cell {
	row: number;
	col: number;
}

interface ClickKeys {
	ctrlKey: boolean;
	metaKey: boolean;
	altKey: boolean;
	shiftKey: boolean;
}

export interface TuiMouseSelectionOptions {
	getProgram: () => string;
	sendInput?: (data: string) => void;
	autoCopy?: boolean;
	onCopyFeedback?: (copied: boolean, text: string) => void;
	onSelectionState?: (text: string) => void;
}

export interface TuiMouseSelectionController {
	copySelection: () => Promise<boolean>;
	fulfillOsc52: (text: string) => Promise<boolean>;
	dispose: () => void;
}

export function attachTuiMouseSelection(
	host: HTMLElement,
	term: Terminal,
	opts: TuiMouseSelectionOptions
): TuiMouseSelectionController {
	const isMac =
		typeof navigator !== 'undefined' &&
		/Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent);

	let drag: {
		anchor: Cell;
		moved: boolean;
		click: ClickKeys | null;
	} | null = null;

	let nativeProgramPress: { anchor: Cell; moved: boolean } | null = null;

	// Deferred ClipboardItem reservation for async OSC 52 replies arriving right after mouseup
	let pendingOsc52: {
		resolve: (text: string) => void;
		reject: (err: Error) => void;
		timer: ReturnType<typeof setTimeout>;
		writePromise: Promise<boolean>;
	} | null = null;

	const cancelPendingOsc52 = () => {
		if (!pendingOsc52) return;
		clearTimeout(pendingOsc52.timer);
		pendingOsc52.reject(new Error('cancelled'));
		pendingOsc52 = null;
	};

	const reserveOsc52Clipboard = () => {
		cancelPendingOsc52();
		if (
			typeof navigator === 'undefined' ||
			!navigator.clipboard?.write ||
			typeof ClipboardItem === 'undefined'
		) {
			return;
		}
		let resolveText!: (text: string) => void;
		let rejectText!: (err: Error) => void;
		const textPromise = new Promise<string>((res, rej) => {
			resolveText = res;
			rejectText = rej;
		});
		const blobPromise = textPromise.then((txt) => new Blob([txt], { type: 'text/plain' }));
		// Prevent unhandled rejection noise if the user dragged empty space and no OSC 52 arrived
		void blobPromise.catch(() => {});
		const writePromise = navigator.clipboard
			.write([new ClipboardItem({ 'text/plain': blobPromise })])
			.then(
				() => true,
				() => false
			);
		const timer = setTimeout(() => {
			if (pendingOsc52 && pendingOsc52.resolve === resolveText) {
				pendingOsc52 = null;
				rejectText(new Error('osc52 timeout'));
			}
		}, 1500);
		pendingOsc52 = { resolve: resolveText, reject: rejectText, timer, writePromise };
	};

	const fulfillOsc52 = async (text: string): Promise<boolean> => {
		if (!text) return false;
		if (pendingOsc52) {
			const reserved = pendingOsc52;
			pendingOsc52 = null;
			clearTimeout(reserved.timer);
			reserved.resolve(text);
			const ok = await reserved.writePromise;
			if (ok) {
				opts.onCopyFeedback?.(true, text);
				return true;
			}
		}
		const ok = await copyToClipboard(text);
		opts.onCopyFeedback?.(ok, text);
		return ok;
	};

	const cellAt = (event: MouseEvent): Cell => {
		const screen = term.element?.querySelector('.xterm-screen') ?? host;
		const rect = screen.getBoundingClientRect();
		const colWidth = rect.width / Math.max(1, term.cols);
		const rowHeight = rect.height / Math.max(1, term.rows);
		const col = Math.floor((event.clientX - rect.left) / colWidth);
		const row = Math.floor((event.clientY - rect.top) / rowHeight);
		return {
			row: Math.max(0, Math.min(term.rows - 1, row)),
			col: Math.max(0, Math.min(term.cols - 1, col))
		};
	};

	const copySelection = async (): Promise<boolean> => {
		const text = normalizeCopiedNewlines(term.getSelection());
		if (!text) return false;
		const ok = await copyToClipboard(text);
		opts.onCopyFeedback?.(ok, text);
		return ok;
	};

	const forwardClick = (event: MouseEvent, cell: Cell, keys: ClickKeys) => {
		if (opts.sendInput) {
			opts.sendInput(encodeSgrMouseClick(cell.col, cell.row, 0, keys));
			return;
		}
		const target = term.element?.querySelector('.xterm-screen') ?? (event.target as Element | null);
		if (!(target instanceof Element)) return;
		const init: MouseEventInit = {
			...keys,
			bubbles: true,
			cancelable: true,
			view: window,
			button: 0,
			detail: 1,
			clientX: event.clientX,
			clientY: event.clientY,
			screenX: event.screenX,
			screenY: event.screenY
		};
		target.dispatchEvent(new MouseEvent('mousedown', { ...init, buttons: 1 }));
		target.dispatchEvent(new MouseEvent('mouseup', { ...init, buttons: 0 }));
	};

	const onMouseDown = (event: MouseEvent) => {
		drag = null;
		nativeProgramPress = null;
		if (!event.isTrusted) return;
		if (!term.element?.contains(event.target as Node)) return;

		// Ignore clicks on xterm's scrollbar so dragging the scrollbar never sends PTY clicks
		if ((event.target as Element | null)?.closest?.('.scrollbar')) return;

		const reporting = term.modes.mouseTrackingMode !== 'none';

		// Middle-click directly forwards to PTY when mouse tracking is active
		if (event.button === 1 && reporting && opts.sendInput) {
			const cell = cellAt(event);
			opts.sendInput(
				encodeSgrMouseClick(cell.col, cell.row, 1, {
					ctrlKey: event.ctrlKey,
					metaKey: event.metaKey,
					altKey: event.altKey,
					shiftKey: event.shiftKey
				})
			);
			return;
		}

		if (event.button !== 0) return;

		cancelPendingOsc52();

		// Ensure clicking inside the PTY focuses xterm so subsequent keystrokes reach the backend
		const ta = term.textarea;
		if (ta && document.activeElement !== ta) {
			ta.focus({ preventScroll: true });
		}

		const forceSelectKey = isMac ? event.altKey : event.shiftKey;
		const program = opts.getProgram().trim().toLowerCase();

		// OpenCode and Codex implement native panel-aware drag selection + clickable UI + OSC 52 copy.
		// Pass plain left-click & drag straight through to xterm's SGR mouse reporter; Shift+drag
		// (Option+drag on macOS) remains an override for raw xterm selection.
		if (reporting && usesNativeTuiSelection(program) && !event.shiftKey && !event.altKey) {
			if (term.hasSelection()) term.clearSelection();
			nativeProgramPress = { anchor: cellAt(event), moved: false };
			return;
		}

		// Record click intent even if a previous selection existed (clear stale selection first)
		const click: ClickKeys | null =
			reporting && !forceSelectKey
				? {
						ctrlKey: event.ctrlKey,
						metaKey: event.metaKey,
						altKey: event.altKey,
						shiftKey: event.shiftKey
					}
				: null;

		if (reporting && !forceSelectKey) {
			if (term.hasSelection()) term.clearSelection();
			// Synthetically enable selection modifier so xterm selects on plain drag;
			// single-cell clicks are forwarded directly via encodeSgrMouseClick on mouseup.
			Object.defineProperty(event, isMac ? 'altKey' : 'shiftKey', { value: true });
		}

		drag = {
			anchor: cellAt(event),
			moved: false,
			click
		};
	};

	const onMouseMove = (event: MouseEvent) => {
		if (nativeProgramPress) {
			const current = cellAt(event);
			if (
				current.row !== nativeProgramPress.anchor.row ||
				current.col !== nativeProgramPress.anchor.col
			) {
				nativeProgramPress.moved = true;
			}
			return;
		}
		if (!drag) return;
		const current = cellAt(event);
		if (current.row !== drag.anchor.row || current.col !== drag.anchor.col) {
			drag.moved = true;
			drag.click = null;
		}
	};

	const onMouseUp = (event: MouseEvent) => {
		if (event.button !== 0) return;

		if (nativeProgramPress) {
			const press = nativeProgramPress;
			nativeProgramPress = null;
			// Reserve clipboard write inside this trusted mouseup gesture so the TUI's async
			// OSC 52 payload writes cleanly to the OS clipboard when it arrives milliseconds later.
			if (press.moved) {
				reserveOsc52Clipboard();
			}
			return;
		}

		if (!drag) return;
		const currentDrag = drag;
		drag = null;

		const released = cellAt(event);
		if (
			currentDrag.click &&
			!currentDrag.moved &&
			!term.hasSelection() &&
			released.row === currentDrag.anchor.row &&
			released.col === currentDrag.anchor.col
		) {
			forwardClick(event, released, currentDrag.click);
			return;
		}

		// Auto-copy highlighted text immediately inside the mouseup user gesture (copy-on-select)
		if (opts.autoCopy !== false && term.hasSelection()) {
			void copySelection();
		}
	};

	const onCopy = (event: ClipboardEvent) => {
		if (!term.hasSelection() || !event.clipboardData) return;
		const text = normalizeCopiedNewlines(term.getSelection());
		if (!text) return;
		event.clipboardData.setData('text/plain', text);
		event.preventDefault();
		opts.onCopyFeedback?.(true, text);
	};

	const selDisposable = term.onSelectionChange(() => {
		opts.onSelectionState?.(term.getSelection());
	});

	host.addEventListener('mousedown', onMouseDown, { capture: true });
	window.addEventListener('mousemove', onMouseMove, { capture: true });
	window.addEventListener('mouseup', onMouseUp);
	host.addEventListener('copy', onCopy);

	return {
		copySelection,
		fulfillOsc52,
		dispose: () => {
			cancelPendingOsc52();
			selDisposable.dispose();
			host.removeEventListener('mousedown', onMouseDown, { capture: true });
			window.removeEventListener('mousemove', onMouseMove, { capture: true });
			window.removeEventListener('mouseup', onMouseUp);
			host.removeEventListener('copy', onCopy);
		}
	};
}
