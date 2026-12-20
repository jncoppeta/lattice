/**
 * Panel-aware mouse selection, direct PTY click forwarding, scroll-while-highlighting
 * (normal scrollback AND alternate-screen TUIs), and OSC 52 clipboard reservation
 * for live TUIs running inside xterm.js.
 *
 * - Clicking anywhere inside the PTY window focuses the terminal and delivers mouse
 *   clicks cleanly to the backend when mouse reporting is active:
 *   - Native OSC 52 TUIs (`opencode`, `codex`): plain left-click & drag pass straight
 *     through xterm's SGR mouse encoder so clicking tabs/buttons/links AND panel-bounded
 *     drag selection both work natively. On drag release, we reserve a deferred
 *     `ClipboardItem` write (Ovis `reserveCopy` pattern) for the async OSC 52 reply.
 *     Holding Shift+drag (or Option+drag on macOS) overrides to raw xterm selection.
 *   - Other TUIs (`claude`, `grok`, `agy`, `vim`, `htop`, etc.) and shells (`sh`, `bash`, `zsh`):
 *     plain left-drag selects text in xterm and auto-copies on `mouseup`, while single-cell
 *     clicks send exact SGR 1006 press+release coordinates directly to the PTY backend.
 *   - Scrolling the mouse wheel OR dragging past the top/bottom edge while holding the left
 *     mouse button smoothly extends the selection across scrolled lines (never shifting or
 *     dropping the highlight) and copies the COMPLETE multi-page selection on release.
 */

import type { Terminal } from '@xterm/xterm';
import { copyToClipboard, normalizeCopiedNewlines } from '$lib/terminal/clipboard';
import { encodeSgrMouseClick } from '$lib/terminal/keys';
import { encodeSgrWheel, resolveTouchScrollRoute } from '$lib/terminal/touch-scroll';
import {
	accumulateWheelLines,
	AltScreenScrollStitcher,
	bufferSelectionParams,
	type GridPoint,
	type SelectionRangeParams
} from '$lib/terminal/drag-scroll';

const NATIVE_DRAG_OSC52_PROGRAMS = new Set(['opencode', 'codex']);

export function usesNativeTuiSelection(program: string, codexNative = true): boolean {
	const norm = String(program || '').trim().toLowerCase();
	if (norm === 'codex') return codexNative;
	return NATIVE_DRAG_OSC52_PROGRAMS.has(norm);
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
	codexNativeDrag?: () => boolean;
	sendInput?: (data: string) => void;
	autoCopy?: boolean;
	onCopyFeedback?: (copied: boolean, text: string) => void;
	onSelectionState?: (text: string) => void;
}

export interface TuiMouseSelectionController {
	copySelection: () => Promise<boolean>;
	fulfillOsc52: (text: string) => Promise<boolean>;
	isDraggingSelection: () => boolean;
	dispose: () => void;
}

function readVisibleScreenRows(term: Terminal): string[] {
	const buf = term.buffer.active;
	const start = buf.viewportY;
	const rows: string[] = new Array(term.rows);
	for (let i = 0; i < term.rows; i++) {
		const line = buf.getLine(start + i);
		rows[i] = line ? line.translateToString(true) : '';
	}
	return rows;
}

export function attachTuiMouseSelection(
	host: HTMLElement,
	term: Terminal,
	opts: TuiMouseSelectionOptions
): TuiMouseSelectionController {
	const isMac =
		typeof navigator !== 'undefined' &&
		/Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent);

	interface ActiveDrag {
		anchor: Cell;
		anchorBuffer: GridPoint;
		cursorScreen: Cell;
		edge: -1 | 0 | 1;
		moved: boolean;
		scrolled: boolean;
		wheelRemainder: number;
		pendingDir: -1 | 0 | 1;
		click: ClickKeys | null;
		stitcher: AltScreenScrollStitcher | null;
	}

	let drag: ActiveDrag | null = null;
	let nativeProgramPress: { anchor: Cell; moved: boolean } | null = null;
	let edgeTimer: ReturnType<typeof setInterval> | null = null;
	let stitchRaf: number | null = null;
	let isInternalRepaint = false;
	let stitchedSelectionText: string | null = null;
	// Alt-screen highlights are pinned to screen rows (no scrollback). Snapshot the visible text
	// under a finished highlight so we can drop it the moment the TUI scrolls/repaints underneath.
	let committedAltSelection: string | null = null;
	let altCheckRaf: number | null = null;

	// Deferred ClipboardItem reservation for async OSC 52 replies arriving right after mouseup
	let pendingOsc52: {
		resolve: (text: string) => void;
		reject: (err: Error) => void;
		timer: ReturnType<typeof setTimeout>;
		writePromise: Promise<boolean>;
	} | null = null;

	const stopEdgeScroll = () => {
		if (edgeTimer !== null) {
			clearInterval(edgeTimer);
			edgeTimer = null;
		}
	};

	const cancelStitchRaf = () => {
		if (stitchRaf !== null) {
			cancelAnimationFrame(stitchRaf);
			stitchRaf = null;
		}
	};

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
		// Only write OSC 52 clipboard payloads in response to an active user selection/copy gesture
		// (prevents unsolicited paste-jacking from untrusted terminal output).
		if (!pendingOsc52) return false;
		const reserved = pendingOsc52;
		pendingOsc52 = null;
		clearTimeout(reserved.timer);
		reserved.resolve(text);
		const ok = await reserved.writePromise;
		if (ok) {
			opts.onCopyFeedback?.(true, text);
			return true;
		}
		const fallbackOk = await copyToClipboard(text);
		opts.onCopyFeedback?.(fallbackOk, text);
		return fallbackOk;
	};

	const screenRect = () => {
		const screen = term.element?.querySelector('.xterm-screen') ?? host;
		return screen.getBoundingClientRect();
	};

	const rowHeightPx = (): number => {
		const rect = screenRect();
		return rect.height > 0 && term.rows > 0 ? rect.height / term.rows : 18;
	};

	const hitTest = (event: { clientX: number; clientY: number }): { cell: Cell; edge: -1 | 0 | 1 } => {
		const rect = screenRect();
		const colWidth = rect.width / Math.max(1, term.cols);
		const rowHeight = rect.height / Math.max(1, term.rows);
		const rawCol = Math.floor((event.clientX - rect.left) / Math.max(1, colWidth));
		const rawRow = Math.floor((event.clientY - rect.top) / Math.max(1, rowHeight));
		return {
			cell: {
				row: Math.max(0, Math.min(term.rows - 1, rawRow)),
				col: Math.max(0, Math.min(term.cols - 1, rawCol))
			},
			edge: rawRow < 0 ? -1 : rawRow >= term.rows ? 1 : 0
		};
	};

	const cellAt = (event: { clientX: number; clientY: number }): Cell => hitTest(event).cell;

	const applySelection = (params: SelectionRangeParams | null) => {
		isInternalRepaint = true;
		try {
			if (!params) {
				if (term.hasSelection()) term.clearSelection();
			} else {
				term.select(params.col, params.row, params.length);
			}
		} finally {
			isInternalRepaint = false;
		}
	};

	const hasLocalScrollback = (): boolean =>
		term.buffer.active.type === 'normal' && term.buffer.active.baseY > 0;

	const canSgrWheelScroll = (): boolean =>
		Boolean(opts.sendInput) &&
		(term.modes.mouseTrackingMode !== 'none' ||
			term.buffer.active.type === 'alternate' ||
			resolveTouchScrollRoute(term, opts.getProgram()) === 'mouse-wheel');

	const repaintNormalBuffer = (d: ActiveDrag) => {
		const cursorBuffer: GridPoint = {
			row: term.buffer.active.viewportY + d.cursorScreen.row,
			col: d.cursorScreen.col
		};
		const params = bufferSelectionParams(d.anchorBuffer, cursorBuffer, term.cols);
		applySelection(params);
	};

	const repaintStitcher = (d: ActiveDrag) => {
		if (!d.stitcher) return;
		d.stitcher.setCursorScreen(d.cursorScreen.row, d.cursorScreen.col);
		applySelection(d.stitcher.visibleSelection(term.cols));
	};

	const syncStitcherNow = (d: ActiveDrag) => {
		if (!d.stitcher || !d.scrolled) return;
		const nextRows = readVisibleScreenRows(term);
		d.stitcher.onScreenUpdate(nextRows, d.pendingDir, d.cursorScreen);
		applySelection(d.stitcher.visibleSelection(term.cols));
	};

	const scrollDuringDrag = (d: ActiveDrag, lines: number) => {
		if (lines === 0) return;
		const dir: -1 | 1 = lines < 0 ? -1 : 1;

		if (hasLocalScrollback()) {
			const prevY = term.buffer.active.viewportY;
			term.scrollLines(lines);
			const nextY = term.buffer.active.viewportY;
			if (nextY !== prevY || d.scrolled) {
				d.scrolled = true;
				d.moved = true;
				d.click = null;
				repaintNormalBuffer(d);
			}
			return;
		}

		if (canSgrWheelScroll() && opts.sendInput) {
			if (!d.stitcher) {
				d.stitcher = new AltScreenScrollStitcher(readVisibleScreenRows(term), d.anchor);
			}
			d.scrolled = true;
			d.moved = true;
			d.click = null;
			d.pendingDir = dir;
			d.stitcher.setCursorScreen(d.cursorScreen.row, d.cursorScreen.col);
			// Most TUIs scroll ~3 rows per SGR 1006 wheel report; send 1..3 reports proportionally
			const reports = Math.max(1, Math.min(3, Math.round(Math.abs(lines) / 3) || 1));
			for (let i = 0; i < reports; i++) {
				opts.sendInput(encodeSgrWheel(d.cursorScreen.col, d.cursorScreen.row, dir));
			}
		}
	};

	const startEdgeScroll = (d: ActiveDrag) => {
		stopEdgeScroll();
		if (d.edge === 0) return;
		const intervalMs = hasLocalScrollback() ? 55 : 85;
		edgeTimer = setInterval(() => {
			if (drag !== d || d.edge === 0) {
				stopEdgeScroll();
				return;
			}
			const stepLines = hasLocalScrollback() ? d.edge * 2 : d.edge * 3;
			scrollDuringDrag(d, stepLines);
		}, intervalMs);
	};

	const getEffectiveSelectionText = (): string => {
		if (stitchedSelectionText !== null && term.hasSelection()) {
			return normalizeCopiedNewlines(stitchedSelectionText);
		}
		return normalizeCopiedNewlines(term.getSelection());
	};

	const copySelection = async (): Promise<boolean> => {
		const text = getEffectiveSelectionText();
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
		stopEdgeScroll();
		cancelStitchRaf();
		drag = null;
		nativeProgramPress = null;
		stitchedSelectionText = null;
		committedAltSelection = null;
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
		const anchor = cellAt(event);

		// OpenCode and Codex implement native panel-aware drag selection + clickable UI + OSC 52 copy.
		// Pass plain left-click & drag straight through to xterm's SGR mouse reporter; Shift+drag
		// (Option+drag on macOS) remains an override for raw xterm selection.
		const codexNative = opts.codexNativeDrag ? opts.codexNativeDrag() : true;
		if (reporting && usesNativeTuiSelection(program, codexNative) && !event.shiftKey && !event.altKey) {
			if (term.hasSelection()) term.clearSelection();
			nativeProgramPress = { anchor, moved: false };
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

		const stitcher =
			!hasLocalScrollback() && canSgrWheelScroll()
				? new AltScreenScrollStitcher(readVisibleScreenRows(term), anchor)
				: null;

		drag = {
			anchor,
			anchorBuffer: {
				row: term.buffer.active.viewportY + anchor.row,
				col: anchor.col
			},
			cursorScreen: { ...anchor },
			edge: 0,
			moved: false,
			scrolled: false,
			wheelRemainder: 0,
			pendingDir: 0,
			click,
			stitcher
		};
	};

	// Capture-phase wheel handler on host: intercepts mouse wheel during an active selection drag
	// BEFORE xterm's own wheel handler (which would either shift the highlight without extending it
	// or send SGR wheel through CoreService and wipe the selection completely!).
	const onWheel = (event: WheelEvent) => {
		if (nativeProgramPress) {
			if (event.deltaY !== 0) {
				nativeProgramPress.moved = true;
			}
			return;
		}
		const d = drag;
		if (!d) {
			// In alt-screen / TUI mouse-scrolling mode, xterm has no scrollback buffer so a
			// completed highlight stays pinned to fixed screen rows while the TUI scrolls content
			// underneath ("traveling highlight"). Clear selection on non-drag wheel scroll.
			if (
				event.deltaY !== 0 &&
				term.hasSelection() &&
				!hasLocalScrollback() &&
				event.target instanceof Node &&
				host.contains(event.target)
			) {
				stitchedSelectionText = null;
				committedAltSelection = null;
				term.clearSelection();
			}
			return;
		}
		if (!hasLocalScrollback() && !canSgrWheelScroll()) return;

		event.preventDefault();
		event.stopPropagation();

		const { lines, remainder } = accumulateWheelLines(
			event.deltaY,
			event.deltaMode,
			rowHeightPx(),
			term.rows,
			d.wheelRemainder
		);
		d.wheelRemainder = remainder;
		if (lines !== 0) {
			scrollDuringDrag(d, lines);
		}
	};

	const onMouseMove = (event: MouseEvent) => {
		if (nativeProgramPress) {
			const { cell, edge } = hitTest(event);
			if (
				edge !== 0 ||
				cell.row !== nativeProgramPress.anchor.row ||
				cell.col !== nativeProgramPress.anchor.col
			) {
				nativeProgramPress.moved = true;
			}
			return;
		}
		const d = drag;
		if (!d) return;

		const { cell, edge } = hitTest(event);
		const effectiveCursor: Cell =
			edge < 0
				? { row: 0, col: 0 }
				: edge > 0
					? { row: term.rows - 1, col: term.cols - 1 }
					: cell;

		d.cursorScreen = effectiveCursor;
		if (edge !== 0 || cell.row !== d.anchor.row || cell.col !== d.anchor.col) {
			d.moved = true;
			d.click = null;
		}

		if (edge !== d.edge) {
			d.edge = edge;
			if (edge !== 0 && (hasLocalScrollback() || canSgrWheelScroll())) {
				startEdgeScroll(d);
			} else {
				stopEdgeScroll();
			}
		}

		// Once we have scrolled (via wheel or edge auto-scroll), stop propagation so xterm's
		// own document mousemove handler does not overwrite our buffer/stitched selection!
		if (d.scrolled || edge !== 0) {
			event.stopPropagation();
			if (hasLocalScrollback()) {
				repaintNormalBuffer(d);
			} else if (d.stitcher) {
				repaintStitcher(d);
			}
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

		const currentDrag = drag;
		if (!currentDrag) return;
		drag = null;
		stopEdgeScroll();
		cancelStitchRaf();

		const { cell: released, edge } = hitTest(event);
		if (edge === 0) {
			currentDrag.cursorScreen = released;
		}

		// Window bubble runs right after xterm's document mouseup listener (so xterm has cleaned
		// up its internal drag listeners), still synchronously inside the trusted release gesture.
		if (currentDrag.scrolled) {
			if (hasLocalScrollback()) {
				repaintNormalBuffer(currentDrag);
			} else if (currentDrag.stitcher) {
				syncStitcherNow(currentDrag);
				const fullText = normalizeCopiedNewlines(currentDrag.stitcher.extractFullText());
				if (fullText) {
					stitchedSelectionText = fullText;
				}
			}
		}

		if (
			currentDrag.click &&
			!currentDrag.moved &&
			!currentDrag.scrolled &&
			!term.hasSelection() &&
			released.row === currentDrag.anchor.row &&
			released.col === currentDrag.anchor.col
		) {
			forwardClick(event, released, currentDrag.click);
			return;
		}

		committedAltSelection =
			!hasLocalScrollback() && term.hasSelection() ? term.getSelection() : null;

		// Auto-copy highlighted text immediately inside the mouseup user gesture (copy-on-select)
		if (opts.autoCopy !== false && (term.hasSelection() || stitchedSelectionText)) {
			void copySelection();
		}
	};

	const onBlur = () => {
		stopEdgeScroll();
		cancelStitchRaf();
		drag = null;
		nativeProgramPress = null;
	};

	const onCopy = (event: ClipboardEvent) => {
		const text = getEffectiveSelectionText();
		if (!text || !event.clipboardData) return;
		event.clipboardData.setData('text/plain', text);
		event.preventDefault();
		opts.onCopyFeedback?.(true, text);
	};

	const writeParsedDisposable = term.onWriteParsed(() => {
		const d = drag;
		if (!d && committedAltSelection !== null && altCheckRaf === null) {
			altCheckRaf = requestAnimationFrame(() => {
				altCheckRaf = null;
				if (drag || committedAltSelection === null) return;
				if (!term.hasSelection() || hasLocalScrollback()) {
					committedAltSelection = null;
					return;
				}
				if (term.getSelection() !== committedAltSelection) {
					// Content moved under the pinned highlight (TUI scroll/repaint): drop it so it never "travels"
					committedAltSelection = null;
					stitchedSelectionText = null;
					term.clearSelection();
				}
			});
		}
		if (!d || !d.stitcher || !d.scrolled) return;
		if (stitchRaf !== null) return;
		stitchRaf = requestAnimationFrame(() => {
			stitchRaf = null;
			if (drag === d && d.stitcher && d.scrolled) {
				syncStitcherNow(d);
			}
		});
	});

	const selDisposable = term.onSelectionChange(() => {
		if (isInternalRepaint) return;
		if (!term.hasSelection()) {
			stitchedSelectionText = null;
			committedAltSelection = null;
		}
		opts.onSelectionState?.(getEffectiveSelectionText());
	});

	host.addEventListener('mousedown', onMouseDown, { capture: true });
	window.addEventListener('wheel', onWheel, { capture: true, passive: false });
	window.addEventListener('mousemove', onMouseMove, { capture: true });
	window.addEventListener('mouseup', onMouseUp);
	window.addEventListener('blur', onBlur);
	host.addEventListener('copy', onCopy);

	return {
		copySelection,
		fulfillOsc52,
		isDraggingSelection: () => drag !== null,
		dispose: () => {
			stopEdgeScroll();
			cancelStitchRaf();
			if (altCheckRaf !== null) cancelAnimationFrame(altCheckRaf);
			cancelPendingOsc52();
			writeParsedDisposable.dispose();
			selDisposable.dispose();
			host.removeEventListener('mousedown', onMouseDown, { capture: true });
			window.removeEventListener('wheel', onWheel, { capture: true });
			window.removeEventListener('mousemove', onMouseMove, { capture: true });
			window.removeEventListener('mouseup', onMouseUp);
			window.removeEventListener('blur', onBlur);
			host.removeEventListener('copy', onCopy);
		}
	};
}
