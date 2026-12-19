<script lang="ts">
	import type { Pane } from '$lib/types';
	import { lattice } from '$lib/state/lattice.svelte';
	import { latticeSettings } from '$lib/state/settings.svelte';
	import MobileKeyBar from '$lib/components/MobileKeyBar.svelte';
	import MobileSelectOverlay from '$lib/components/MobileSelectOverlay.svelte';
	import {
		copyToClipboard,
		createPasteDeduper,
		decodeOsc52Payload,
		extractClipboardFiles,
		prepareTerminalPaste,
		restoreParagraphBreaks,
		shouldPreferClipboardFiles,
		uploadAttachmentBatch
	} from '$lib/terminal/clipboard';
	import { collectDroppedFiles } from '$lib/terminal/zip-bundle';
	import {
		applyModifiersToData,
		emptyLatch,
		encodeKeyEventUnderModifiers,
		encodeSpecialKey,
		hasActiveModifier,
		releaseLatched,
		stepModifier,
		type ModifierLatch,
		type ModifierName,
		type SpecialKeyName
	} from '$lib/terminal/keys';
	import { isVirtualKeyboardOpen, onKeyboardVisibilityChange } from '$lib/terminal/viewport';
	import {
		attachTuiMouseSelection,
		usesNativeTuiSelection,
		type TuiMouseSelectionController
	} from '$lib/terminal/selection';
	import {
		attachTerminalTouchScroll,
		encodeSgrWheel,
		resolveTouchScrollRoute,
		type TouchScrollController
	} from '$lib/terminal/touch-scroll';
	import {
		loadXtermBundle,
		registerWebglContext,
		releaseWebglContext,
		touchWebglContext
	} from '$lib/terminal/xterm-loader';
	import { parseOsc7501Payload } from '$lib/terminal/osc7501';
	import { SyncOutputCoalescer, isTerminalAutoResponse } from '$lib/terminal/sync-output';
	import { remapAnsiForLightMode } from '$lib/terminal/light-mode';
	import {
		applyHeldDraftInput,
		attachMobileImeGuard,
		isAndroidOrTouchIme,
		type MobileImeGuardController
	} from '$lib/terminal/android-ime';
	import { ResilientWebSocket, type WsConnState } from '$lib/net/ws-resilience';

	export interface TerminalPaneApi {
		copySelection: () => Promise<boolean>;
		pasteFromClipboard: () => Promise<void>;
		attachFiles: (files: File[]) => Promise<void>;
		focus: () => void;
		getVisibleText: () => string;
		sendRawInput: (data: string) => void;
		retryNow: () => void;
	}

	let {
		pane,
		computerId = 'local',
		visible,
		focused,
		onAttachClick,
		onReadyApi
	}: {
		pane: Pane;
		computerId?: string;
		visible: boolean;
		focused: boolean;
		onAttachClick?: () => void;
		onReadyApi?: (api: TerminalPaneApi | null) => void;
	} = $props();

	let draggingFiles = $state(false);
	let connected = $state(false);
	let wsState = $state<WsConnState>('idle');
	let paneEnded = $state(false);
	let heldDraft = $state('');
	let lastAutoCopied = $state('');
	let modifierLatch = $state<ModifierLatch>(emptyLatch());
	let softKeyboardOpen = $state(false);
	let selectOverlayText = $state<string | null>(null);
	let pasteSheetOpen = $state(false);
	let pasteSheetText = $state('');
	let allowHorizontalScroll = $state(false);
	let allowVerticalScroll = $state(false);

	let setObservingFn: ((observing: boolean) => void) | null = null;
	const XTERM_DARK_THEME = {
		background: '#0c0c0c',
		foreground: '#e5e5e5',
		cursor: '#e5e5e5',
		cursorAccent: '#0c0c0c',
		selectionBackground: 'rgba(148, 163, 184, 0.34)',
		scrollbarSliderBackground: 'rgba(255, 255, 255, 0.16)',
		scrollbarSliderHoverBackground: 'rgba(255, 255, 255, 0.3)',
		scrollbarSliderActiveBackground: 'rgba(255, 255, 255, 0.4)',
		black: '#1a1a1a',
		red: '#f87171',
		green: '#4ade80',
		yellow: '#facc15',
		blue: '#60a5fa',
		magenta: '#c084fc',
		cyan: '#22d3ee',
		white: '#e5e5e5',
		brightBlack: '#525252',
		brightRed: '#fca5a5',
		brightGreen: '#86efac',
		brightYellow: '#fde047',
		brightBlue: '#93c5fd',
		brightMagenta: '#d8b4fe',
		brightCyan: '#67e8f9',
		brightWhite: '#ffffff'
	};

	const XTERM_LIGHT_THEME = {
		background: '#ffffff',
		foreground: '#141414',
		cursor: '#141414',
		cursorAccent: '#ffffff',
		selectionBackground: 'rgba(15, 23, 42, 0.22)',
		scrollbarSliderBackground: 'rgba(0, 0, 0, 0.18)',
		scrollbarSliderHoverBackground: 'rgba(0, 0, 0, 0.32)',
		scrollbarSliderActiveBackground: 'rgba(0, 0, 0, 0.44)',
		black: '#1a1c1f',
		red: '#b3261e',
		green: '#1e7136',
		yellow: '#8a5300',
		blue: '#1d4ed8',
		magenta: '#7e22ce',
		cyan: '#0e7490',
		white: '#525252',
		brightBlack: '#525252',
		brightRed: '#dc2626',
		brightGreen: '#15803d',
		brightYellow: '#a16207',
		brightBlue: '#2563eb',
		brightMagenta: '#9333ea',
		brightCyan: '#0891b2',
		brightWhite: '#0a0a0a'
	};

	let setFontSizeFn: ((size: number) => void) | null = null;
	let setThemeFn: ((mode: 'dark' | 'light') => void) | null = null;
	let syncMouseModesFn: ((program: string) => void) | null = null;
	let focusFn: (() => void) | null = null;
	let blurFn: (() => void) | null = null;
	let sendRawInputFn: ((data: string) => void) | null = null;
	let pasteTextFn: ((text: string) => void) | null = null;
	let attachFilesFn: ((files: File[]) => Promise<void>) | null = null;
	let copyFromBarFn: (() => void) | null = null;
	let pasteFromBarFn: (() => Promise<void>) | null = null;
	let visibleRef = $derived(visible);
	let focusedRef = $derived(focused);
	let syncRendererFn: (() => void) | null = null;
	let setFontFamilyFn: ((family: string) => void) | null = null;

	$effect(() => {
		const isVis = visible;
		const isFoc = focused;
		const shouldFocus = isVis && isFoc && !lattice.isMobile;
		// Keep WebGL2 renderer warm synchronously on show (never wait a frame and never flash!)
		if (isVis) {
			syncRendererFn?.();
		}
		if (setObservingFn || shouldFocus) {
			// Run post-paint so switching tabs commits on the VERY FIRST animation frame with
			// zero synchronous layout/focus/WS blocking!
			requestAnimationFrame(() => {
				setObservingFn?.(!isVis);
				if (shouldFocus && visibleRef && focused && !lattice.isMobile) {
					focusFn?.();
				}
			});
		}
	});

	$effect(() => {
		const _mode = latticeSettings.data.terminalRenderer;
		syncRendererFn?.();
	});

	$effect(() => {
		const fam = latticeSettings.data.terminalFontFamily;
		if (fam) setFontFamilyFn?.(fam);
	});

	$effect(() => {
		const prog = pane.agent;
		syncMouseModesFn?.(prog);
	});

	let useDarkTerminal = $derived(lattice.theme === 'dark');
	let useDarkTerminalRef = lattice.theme === 'dark';
	$effect(() => {
		const isDark = useDarkTerminal;
		const _paletteId = latticeSettings.activePalette.id;
		useDarkTerminalRef = isDark;
		setThemeFn?.(isDark ? 'dark' : 'light');
	});

	$effect(() => {
		const size = lattice.terminalFontSize;
		if (setFontSizeFn) {
			setFontSizeFn(size);
		}
	});

	$effect(() => {
		if (!visible || !focused) {
			modifierLatch = emptyLatch();
			selectOverlayText = null;
			pasteSheetOpen = false;
		}
	});

	function handleToggleModifier(mod: ModifierName) {
		modifierLatch = stepModifier(modifierLatch, mod);
	}

	function handleSpecialKey(key: SpecialKeyName) {
		const seq = encodeSpecialKey(key, modifierLatch.held);
		sendRawInputFn?.(seq);
		if (hasActiveModifier(modifierLatch)) {
			modifierLatch = releaseLatched(modifierLatch);
		}
	}

	function handleToggleKeyboard() {
		const isUp = isVirtualKeyboardOpen();
		if (isUp || softKeyboardOpen) {
			blurFn?.();
			softKeyboardOpen = false;
		} else {
			focusFn?.();
			softKeyboardOpen = true;
		}
	}

	function handlePasteSheetSubmit() {
		const payload = pasteSheetText;
		pasteSheetOpen = false;
		pasteSheetText = '';
		if (payload) {
			pasteTextFn?.(payload);
		}
	}

	function handlePasteSheetPaste(event: ClipboardEvent) {
		if (!event.clipboardData) return;
		const files = extractClipboardFiles(event.clipboardData);
		if (shouldPreferClipboardFiles(event.clipboardData, files)) {
			event.preventDefault();
			pasteSheetOpen = false;
			pasteSheetText = '';
			void attachFilesFn?.(files);
			return;
		}
		const plainText = event.clipboardData.getData('text/plain');
		if (plainText) {
			event.preventDefault();
			pasteSheetOpen = false;
			pasteSheetText = '';
			pasteTextFn?.(plainText);
		}
	}

	function handleWindowPaste(event: ClipboardEvent) {
		if (!visible || !focused) return;
		if (event.defaultPrevented || !event.clipboardData) return;
		const target = event.target as HTMLElement | null;
		if (
			target &&
			(target.tagName === 'INPUT' ||
				target.tagName === 'TEXTAREA' ||
				target.isContentEditable)
		) {
			return;
		}
		const files = extractClipboardFiles(event.clipboardData);
		if (shouldPreferClipboardFiles(event.clipboardData, files)) {
			event.preventDefault();
			void attachFilesFn?.(files);
			return;
		}
		const plainText = event.clipboardData.getData('text/plain');
		if (plainText) {
			event.preventDefault();
			pasteTextFn?.(plainText);
		}
	}

	function mountTerminal(host: HTMLDivElement) {
		let disposed = false;
		let wsClient: ResilientWebSocket | null = null;
		let resizeObserver: ResizeObserver | null = null;
		let mouseSelection: TuiMouseSelectionController | null = null;
		let touchScroll: TouchScrollController | null = null;
		let imeGuard: MobileImeGuardController | null = null;
		let term: import('@xterm/xterm').Terminal | null = null;
		let fitAddon: import('@xterm/addon-fit').FitAddon | null = null;
		let webglAddon: import('@xterm/addon-webgl').WebglAddon | null = null;
		let WebglAddonCtor: typeof import('@xterm/addon-webgl').WebglAddon | null = null;
		let webglFailed = false;
		let outputCoalescer: SyncOutputCoalescer | null = null;
		const isDuplicatePaste = createPasteDeduper(650);
		let binaryDecoder = new TextDecoder('utf-8', { fatal: false });
		let resizeDebounceTimer: ReturnType<typeof setTimeout> | null = null;
		let lastSentSize = { cols: 0, rows: 0 };
		let authoritativeSize = { cols: 0, rows: 0 };
		let pendingGeometry: { cols: number; rows: number } | null = null;
		let lastFittedHost = { w: 0, h: 0 };
		let lastReassertKey = '';
		let lastObservingSent: boolean | null = null;
		let hasReceivedInit = false;
		let initWatchdogTimer: ReturnType<typeof setTimeout> | null = null;
		let initWatchdogRetries = 0;
		let dirtyWhileHidden = false;
		let renderedVisibleOnce = false;
		let isReplaying = false;
		let extraCleanup: (() => void) | null = null;

		const writeTerm = (data: string, cb?: () => void) => {
			if (!term || disposed) return;
			const payload = useDarkTerminalRef ? data : remapAnsiForLightMode(data);
			if (cb) term.write(payload, cb);
			else term.write(payload);
		};

		const clearInitWatchdog = () => {
			if (initWatchdogTimer) {
				clearTimeout(initWatchdogTimer);
				initWatchdogTimer = null;
			}
		};

		const armInitWatchdog = (delayMs = 650) => {
			clearInitWatchdog();
			if (disposed || hasReceivedInit || initWatchdogRetries >= 3) return;
			initWatchdogTimer = setTimeout(() => {
				initWatchdogTimer = null;
				if (disposed || hasReceivedInit || !wsClient?.isOpen) return;
				initWatchdogRetries += 1;
				sendJson({ type: 'resync' });
				armInitWatchdog(900);
			}, delayMs);
		};

		/**
		 * Re-sync client-side xterm DEC private mouse/paste modes when reattaching to an
		 * already-running TUI whose ScreenSnapshot only contained grid cells (not active modes).
		 * Restores SGR button-event mouse tracking (1000+1002+1006) + bracketed paste (2004)
		 * for panel-aware TUIs (`opencode`, `codex`) and disables mouse tracking on return to shell.
		 */
		const syncClientMouseModes = (program: string) => {
			if (!term || disposed) return;
			if (usesNativeTuiSelection(program)) {
				if (term.modes.mouseTrackingMode === 'none') {
					term.write('\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?2004h');
				}
			} else if (program === 'sh' || program === 'bash' || program === 'zsh') {
				if (term.modes.mouseTrackingMode !== 'none') {
					term.write('\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l');
				}
			}
		};

		const sendJson = (payload: Record<string, unknown>) => {
			return wsClient?.sendJson(payload) ?? false;
		};

		const sendInput = (data: string) => {
			if (!data) return;
			// Never silently drop user typing while genuinely disconnected;
			// handle Backspace cleanly and strip control chars so heldDraft never shows ▯ boxes.
			if (!wsClient?.isOpen) {
				heldDraft = applyHeldDraftInput(heldDraft, data);
				return;
			}
			sendJson({ type: 'input', data });
		};

		const measureProposedGrid = (hostW: number, hostH: number): { cols: number; rows: number } | null => {
			if (!term || !fitAddon || hostW < 40 || hostH < 40) return null;
			try {
				const proposed = fitAddon.proposeDimensions();
				if (!proposed || proposed.cols < 10 || proposed.rows < 4) return null;
				let targetCols = proposed.cols;
				let targetRows = proposed.rows;
				// Read xterm's exact internal CSS cell width & height (immune to fractional DOM
				// rounding drift and custom thin scrollbar widths so neither right-edge nor
				// bottom-edge characters can ever clip during typing or resize!).
				const cellDims = (
					term as unknown as {
						_core?: {
							_renderService?: {
								dimensions?: { css?: { cell?: { width?: number; height?: number } } };
							};
						};
					}
				)._core?._renderService?.dimensions?.css?.cell;
				const coreCellW = Number(cellDims?.width || 0);
				const coreCellH = Number(cellDims?.height || 0);
				if (coreCellW > 1) {
					// Reserve 6px for the custom 5px vertical scrollbar so the rightmost column never clips
					const maxFitCols = Math.floor((hostW - 6) / coreCellW);
					if (maxFitCols >= 10 && targetCols > maxFitCols) {
						targetCols = maxFitCols;
					}
				}
				if (coreCellH > 1) {
					const maxFitRows = Math.floor(hostH / coreCellH);
					if (maxFitRows >= 4 && targetRows > maxFitRows) {
						targetRows = maxFitRows;
					}
				} else {
					const screenEl = term.element?.querySelector('.xterm-screen') as HTMLElement | null;
					if (screenEl && term.rows > 0) {
						const rect = screenEl.getBoundingClientRect();
						if (rect.height > 0) {
							const rowH = rect.height / term.rows;
							if (rowH > 1) {
								const maxFitRows = Math.floor(hostH / rowH);
								if (maxFitRows >= 4 && targetRows > maxFitRows) {
									targetRows = maxFitRows;
								}
							}
						}
						if (rect.width > 0 && term.cols > 0) {
							const colW = rect.width / term.cols;
							if (colW > 1) {
								const maxFitCols = Math.floor((hostW - 6) / colW);
								if (maxFitCols >= 10 && targetCols > maxFitCols) {
									targetCols = maxFitCols;
								}
							}
						}
					}
				}
				return { cols: targetCols, rows: targetRows };
			} catch {
				return null;
			}
		};

		const syncOverflowAndReassert = (
			serverCols: number,
			serverRows: number,
			owner: boolean,
			viewers: number
		) => {
			if (!term || !isEffectivelyVisible()) return;
			const hostW = host.clientWidth;
			const hostH = host.clientHeight;
			const localGrid = measureProposedGrid(hostW, hostH);
			if (!localGrid) {
				allowHorizontalScroll = false;
				allowVerticalScroll = false;
				return;
			}
			// If passively co-viewing a wider or taller peer's PTY, never clip edges invisibly!
			allowHorizontalScroll = serverCols > localGrid.cols;
			allowVerticalScroll = serverRows > localGrid.rows;
			// If we are the sole viewer or active owner and server geometry still disagrees with
			// our exact viewport (e.g. after returning from a background tab or stale init snapshot),
			// re-assert our exact grid once per (hostW, hostH, serverCols, serverRows) so half-panel
			// clipping can never persist.
			if ((owner || viewers <= 1) && (localGrid.cols !== serverCols || localGrid.rows !== serverRows)) {
				const key = `${hostW}x${hostH}:${serverCols}x${serverRows}->${localGrid.cols}x${localGrid.rows}`;
				if (lastReassertKey !== key && wsClient?.isOpen) {
					lastReassertKey = key;
					lastFittedHost = { w: hostW, h: hostH };
					lastSentSize = { cols: localGrid.cols, rows: localGrid.rows };
					lastObservingSent = false;
					sendJson({ type: 'resize', cols: localGrid.cols, rows: localGrid.rows });
				}
			} else if (localGrid.cols === serverCols && localGrid.rows === serverRows) {
				lastReassertKey = '';
			}
		};

		const scheduleFitDebounced = (delayMs = 55) => {
			if (resizeDebounceTimer) clearTimeout(resizeDebounceTimer);
			resizeDebounceTimer = setTimeout(() => {
				resizeDebounceTimer = null;
				if (!disposed) fitNow(false);
			}, delayMs);
		};

		const isEffectivelyVisible = (): boolean =>
			visibleRef && (typeof document === 'undefined' || document.visibilityState === 'visible');

		const fitNow = (force = false) => {
			if (!term || !fitAddon || !isEffectivelyVisible()) return;
			const hostW = host.clientWidth;
			const hostH = host.clientHeight;
			if (hostW < 40 || hostH < 40) return;
			// Fast path: host pixel dimensions AND live terminal grid already match -> zero reflow!
			if (
				!force &&
				lastFittedHost.w === hostW &&
				lastFittedHost.h === hostH &&
				lastSentSize.cols > 0 &&
				term.cols === lastSentSize.cols &&
				term.rows === lastSentSize.rows
			) {
				return;
			}
			const grid = measureProposedGrid(hostW, hostH);
			if (!grid) return;
			lastFittedHost = { w: hostW, h: hostH };
			const { cols: targetCols, rows: targetRows } = grid;
			// Before WS connects, size xterm locally; once connected, let authoritative server
			// `init` / `geometry` drive `term.resize()` so co-viewers stay 100% pixel-aligned!
			if (!connected && (term.cols !== targetCols || term.rows !== targetRows)) {
				term.resize(targetCols, targetRows);
			}
			if (
				force ||
				targetCols !== lastSentSize.cols ||
				targetRows !== lastSentSize.rows ||
				term.cols !== targetCols ||
				term.rows !== targetRows
			) {
				lastSentSize = { cols: targetCols, rows: targetRows };
				if (wsClient?.isOpen) {
					lastObservingSent = false;
					sendJson({ type: 'resize', cols: targetCols, rows: targetRows, active: force });
				}
			}
		};

		const attachFiles = async (files: File[]) => {
			if (!files.length || !term) return;
			if (isDuplicatePaste(files)) return;
			try {
				const res = await uploadAttachmentBatch(files, {
					prefix: lattice.apiPrefixFor(computerId),
					cwd: pane.cwd,
					seatId: pane.seat || pane.id,
					onStatus: (msg) => lattice.showToast(msg)
				});
				if (disposed || !res.promptText) return;
				const payload = prepareTerminalPaste(res.promptText, term.modes.bracketedPasteMode);
				sendInput(payload);
				term.focus();
				lattice.showToast(res.toastSummary || `Attached ${res.fileCount} files`);
			} catch (err) {
				lattice.showToast(err instanceof Error ? err.message : 'Attachment upload failed');
			}
		};

		const pasteTextIntoTerminal = (text: string) => {
			if (!term || !text) return;
			sendInput(prepareTerminalPaste(text, term.modes.bracketedPasteMode));
			term.focus();
			lattice.showToast('Pasted');
		};

		const pasteFromClipboard = async () => {
			if (!term) return;
			// Try image clipboard read first, isolated so permission denial/unsupported API
			// always falls through to readText() (critical for iOS Safari & mobile Chrome).
			if (navigator.clipboard?.read) {
				try {
					const items = await navigator.clipboard.read();
					const imageFiles: File[] = [];
					for (const item of items) {
						const imgType = item.types.find((t) => t.startsWith('image/'));
						if (imgType) {
							const blob = await item.getType(imgType);
							const ext = imgType.split('/')[1]?.replace('jpeg', 'jpg') || 'png';
							imageFiles.push(new File([blob], `clipboard.${ext}`, { type: imgType }));
						}
					}
					if (imageFiles.length > 0) {
						await attachFiles(imageFiles);
						return;
					}
				} catch {
					/* fall through to plain-text clipboard read */
				}
			}

			if (navigator.clipboard?.readText) {
				try {
					const text = await navigator.clipboard.readText();
					if (text) {
						pasteTextIntoTerminal(text);
						return;
					}
					lattice.showToast('Clipboard is empty');
					return;
				} catch {
					/* fall through to native paste sheet fallback */
				}
			}

			// Fallback for browsers blocking programmatic clipboard reads (e.g. iOS Safari)
			pasteSheetText = '';
			pasteSheetOpen = true;
		};

		const getVisibleLines = (): string[] => {
			if (!term) return [];
			const buf = term.buffer.active;
			const lines: string[] = [];
			const start = buf.viewportY;
			for (let i = 0; i < term.rows; i++) {
				const line = buf.getLine(start + i);
				lines.push(line ? line.translateToString(true) : '');
			}
			return lines;
		};

		const getVisibleText = (): string => {
			const lines = getVisibleLines();
			while (lines.length > 0 && lines[lines.length - 1] === '') lines.pop();
			return lines.join('\n');
		};

		const onPaste = (event: ClipboardEvent) => {
			if (!term || !visibleRef || !focusedRef || !event.clipboardData) return;
			if (event.defaultPrevented) return;
			const files = extractClipboardFiles(event.clipboardData);
			if (shouldPreferClipboardFiles(event.clipboardData, files)) {
				event.preventDefault();
				event.stopPropagation();
				void attachFiles(files);
				return;
			}
			const plainText = event.clipboardData.getData('text/plain');
			if (plainText) {
				event.preventDefault();
				event.stopPropagation();
				sendInput(prepareTerminalPaste(plainText, term.modes.bracketedPasteMode));
			}
		};

		const onDragOver = (event: DragEvent) => {
			if (!event.dataTransfer) return;
			if (
				!event.dataTransfer.types.some(
					(t) => t === 'Files' || t === 'text/plain' || t === 'application/x-lattice-fs-path'
				)
			) {
				return;
			}
			event.preventDefault();
			event.dataTransfer.dropEffect = 'copy';
			draggingFiles = true;
		};

		const onDragLeave = (event: DragEvent) => {
			if (!host.contains(event.relatedTarget as Node | null)) {
				draggingFiles = false;
			}
		};

		const onDrop = (event: DragEvent) => {
			event.preventDefault();
			draggingFiles = false;
			if (!event.dataTransfer || !term) return;
			const dt = event.dataTransfer;
			// Dragging a remote file from Lattice File Explorer inserts its shell-quoted path (never re-uploads!)
			const remoteFsPath = dt.getData('application/x-lattice-fs-path');
			if (remoteFsPath) {
				const formatted = formatTerminalAttachmentPaths([remoteFsPath]);
				sendInput(prepareTerminalPaste(formatted, term.modes.bracketedPasteMode));
				term.focus();
				return;
			}
			const plainText = dt.getData('text/plain');
			void collectDroppedFiles(dt).then((files) => {
				if (disposed || !term) return;
				if (files.length > 0) {
					void attachFiles(files);
					return;
				}
				if (plainText) {
					sendInput(prepareTerminalPaste(plainText, term.modes.bracketedPasteMode));
					term.focus();
				}
			});
		};

		const connectSocket = () => {
			if (disposed || !term) return;
			wsClient?.dispose();
			paneEnded = false;

			wsClient = new ResilientWebSocket({
				getUrl: () => {
					const cols = Math.max(20, lastSentSize.cols || term?.cols || 120);
					const rows = Math.max(4, lastSentSize.rows || term?.rows || 36);
					lastSentSize = { cols, rows };
					const startObserving = !isEffectivelyVisible();
					lastObservingSent = startObserving;
					const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
					const prefix = lattice.apiPrefixFor(computerId);
					const remoteSeatId = pane.seat || pane.id;
					const observeParam = startObserving ? '&observe=1' : '';
					return `${proto}//${location.host}/${`${prefix}ws/raw`.replace(/^\//, '')}?seat_id=${encodeURIComponent(remoteSeatId)}&cols=${cols}&rows=${rows}${observeParam}&binary=1`;
				},
				isVisible: () => isEffectivelyVisible(),
				supportsPing: true,
				permanentCloseCodes: [1008, 4004],
				onBinaryMessage: (buf) => {
					if (disposed || !term) return;
					const text = binaryDecoder.decode(buf, { stream: true });
					if (!text) return;
					if (outputCoalescer) outputCoalescer.push(text);
					else writeTerm(text);
					if (!isEffectivelyVisible()) dirtyWhileHidden = true;
				},
				onStateChange: (snap) => {
					if (disposed) return;
					wsState = snap.state;
					connected = snap.state === 'open' || snap.state === 'probing';
				},
				onOpen: ({ reconnected }) => {
					if (disposed || !term) return;
					connected = true;
					paneEnded = false;
					if (reconnected) {
						hasReceivedInit = false;
						initWatchdogRetries = 0;
						binaryDecoder = new TextDecoder('utf-8', { fatal: false });
					}
					armInitWatchdog(650);
					const currentlyVisible = isEffectivelyVisible();
					if (currentlyVisible) {
						if (reconnected) {
							lastFittedHost = { w: 0, h: 0 };
							scheduleFitDebounced(40);
						} else {
							fitNow(false);
						}
						// If the tab connected while hidden (`&observe=1`) and became visible before `onOpen`,
						// explicitly clear observing mode on the server so input & geometry are never stuck!
						if (lastObservingSent !== false) {
							const c = lastSentSize.cols || term.cols;
							const r = lastSentSize.rows || term.rows;
							if (sendJson({ type: 'observe', observing: false, cols: c, rows: r })) {
								lastObservingSent = false;
							}
						}
					} else if (lastObservingSent !== true) {
						// Tab became hidden while WS was still connecting: tell server immediately
						if (sendJson({ type: 'observe', observing: true })) {
							lastObservingSent = true;
						}
					}
				},
				onMessage: (raw) => {
					if (disposed || !term) return;
					try {
						const msg = JSON.parse(raw);
						if (msg.type === 'init' && typeof msg.data === 'string') {
							hasReceivedInit = true;
							initWatchdogRetries = 0;
							clearInitWatchdog();
							pendingGeometry = null;
							binaryDecoder = new TextDecoder('utf-8', { fatal: false });
							outputCoalescer?.reset();
							const initOwner = Boolean(msg.owner);
							const initViewers = typeof msg.viewers === 'number' ? msg.viewers : 1;
							if (typeof msg.cols === 'number' && typeof msg.rows === 'number' && msg.cols >= 10 && msg.rows >= 4) {
								authoritativeSize = { cols: msg.cols, rows: msg.rows };
								if (term.cols !== msg.cols || term.rows !== msg.rows) {
									term.resize(msg.cols, msg.rows);
								}
								syncOverflowAndReassert(msg.cols, msg.rows, initOwner, initViewers);
							}
							isReplaying = true;
							writeTerm(msg.data, () => {
								isReplaying = false;
								if (disposed || !term) return;
								if (pendingGeometry) {
									const g = pendingGeometry;
									pendingGeometry = null;
									authoritativeSize = g;
									if (term.cols !== g.cols || term.rows !== g.rows) {
										term.resize(g.cols, g.rows);
									}
								}
								syncClientMouseModes(pane.agent);
								if (term.rows > 0) {
									if (isEffectivelyVisible()) {
										dirtyWhileHidden = false;
										term.refresh(0, term.rows - 1);
									} else {
										dirtyWhileHidden = true;
									}
								}
							});
						} else if (msg.type === 'geometry' && typeof msg.cols === 'number' && typeof msg.rows === 'number') {
							const c = Math.max(10, Math.min(500, Math.floor(msg.cols)));
							const r = Math.max(4, Math.min(200, Math.floor(msg.rows)));
							const geoOwner = Boolean(msg.owner);
							const geoViewers = typeof msg.viewers === 'number' ? msg.viewers : 1;
							authoritativeSize = { cols: c, rows: r };
							if (isReplaying) {
								// Defer resize until `init` write finishes so rows are never wiped mid-replay
								pendingGeometry = { cols: c, rows: r };
							} else if (term.cols !== c || term.rows !== r) {
								outputCoalescer?.flushNow();
								term.resize(c, r);
								if (isEffectivelyVisible()) {
									if (term.rows > 0) term.refresh(0, term.rows - 1);
								} else {
									dirtyWhileHidden = true;
								}
							}
							syncOverflowAndReassert(c, r, geoOwner, geoViewers);
						} else if (msg.type === 'data' && typeof msg.data === 'string') {
							if (!isEffectivelyVisible()) dirtyWhileHidden = true;
							if (outputCoalescer) {
								outputCoalescer.push(msg.data);
							} else {
								writeTerm(msg.data);
							}
						} else if (msg.type === 'harness' && typeof msg.program === 'string') {
							lattice.updatePaneLiveProgram(pane.id, msg.program);
							syncClientMouseModes(msg.program);
						} else if (msg.type === 'status' && msg.status) {
							lattice.updatePaneOscStatus(pane.id, msg.status);
						} else if (msg.type === 'eof') {
							paneEnded = true;
							wsClient?.dispose();
							wsClient = null;
						} else if (msg.type === 'error' && msg.message) {
							lattice.showToast(String(msg.message));
						}
					} catch {
						/* ignore malformed frame */
					}
				},
				onClose: ({ permanent }) => {
					if (disposed) return;
					connected = false;
					if (permanent) paneEnded = true;
				}
			});
			wsClient.connect();
		};

		void (async () => {
			const { Terminal, FitAddon, WebLinksAddon, WebglAddon } = await loadXtermBundle();
			if (disposed) return;
			WebglAddonCtor = WebglAddon;

			term = new Terminal({
				fontFamily:
					latticeSettings.data.terminalFontFamily ||
					"'Geist Mono', ui-monospace, SFMono-Regular, Menlo, monospace",
				fontSize: lattice.terminalFontSize,
				lineHeight: 1.2,
				cursorBlink: true,
				cursorStyle: 'block',
				scrollback: 10000,
				allowProposedApi: true,
				macOptionClickForcesSelection: true,
				rightClickSelectsWord: false,
				minimumContrastRatio: useDarkTerminalRef ? 1 : 4.5,
				theme: useDarkTerminalRef ? { ...XTERM_DARK_THEME } : { ...XTERM_LIGHT_THEME }
			});

			fitAddon = new FitAddon();
			term.loadAddon(fitAddon);
			term.loadAddon(new WebLinksAddon());
			term.open(host);

			// GPU WebGL2 renderer backed by a shared LRU warm pool (max 8 contexts):
			// keeps recently visited panes' WebGL2 canvases warm across tab switches so
			// navigating never destroys/recreates `<canvas>` or flashes blank!
			const poolId = `${computerId}:${pane.id}:${Math.random().toString(36).slice(2, 7)}`;
			const disposeWebgl = () => {
				releaseWebglContext(poolId);
				if (webglAddon) {
					try {
						webglAddon.dispose();
					} catch {
						/* ignore */
					}
					webglAddon = null;
				}
			};
			const syncWebglRenderer = () => {
				if (disposed || !term) return;
				const pref = latticeSettings.data.terminalRenderer;
				if (pref === 'dom' || webglFailed) {
					disposeWebgl();
					return;
				}
				if (webglAddon) {
					if (visibleRef) {
						touchWebglContext(poolId);
						// Guard against Chromium/WebGL2 texture atlas desync after returning from a
						// `visibility: hidden` tab layer: rebuild atlas cleanly without recreating canvas.
						try {
							webglAddon.clearTextureAtlas();
							if (term.rows > 0) term.refresh(0, term.rows - 1);
						} catch {
							/* ignore */
						}
					}
					return;
				}
				if (visibleRef && WebglAddonCtor) {
					try {
						registerWebglContext(poolId, () => visibleRef, disposeWebgl);
						const addon = new WebglAddonCtor();
						addon.onContextLoss(() => {
							releaseWebglContext(poolId);
							try {
								addon.dispose();
							} catch {
								/* ignore */
							}
							if (webglAddon === addon) webglAddon = null;
							webglFailed = true;
						});
						term.loadAddon(addon);
						webglAddon = addon;
					} catch {
						releaseWebglContext(poolId);
						webglFailed = true;
						webglAddon = null;
					}
				}
			};
			syncRendererFn = syncWebglRenderer;
			setFontFamilyFn = (family: string) => {
				if (!term || disposed) return;
				term.options.fontFamily = family;
				term.clearTextureAtlas?.();
				scheduleFitDebounced(30);
			};
			syncWebglRenderer();

			outputCoalescer = new SyncOutputCoalescer({
				onFlush: (data) => {
					writeTerm(data);
				},
				// 140ms safety ceiling prevents DEC 2026 frames from tearing mid-redraw over Tailcat/WAN RTTs
				maxSyncHoldMs: 140
			});

			// OSC 52 handler so panel-aware TUIs (OpenCode, Codex) write clean panel-bounded selections directly to clipboard
			// Restores screen-verified blank paragraph breaks when TUIs like OpenCode collapse `\n\n` to `\n`.
			term.parser.registerOscHandler(52, (payload) => {
				if (isReplaying || !latticeSettings.data.paneClipboard) return true;
				const decoded = decodeOsc52Payload(payload);
				if (decoded) {
					const restored = restoreParagraphBreaks(decoded, getVisibleLines());
					lastAutoCopied = restored;
					if (mouseSelection) {
						void mouseSelection.fulfillOsc52(restored);
					} else {
						void copyToClipboard(restored).then((ok) => {
							if (ok) lattice.showToast('Copied');
						});
					}
				}
				return true;
			});

			// OSC 7501 Program Status Protocol (Rex / Superlogical) for live working/blocked/done/idle badges
			term.parser.registerOscHandler(7501, (payload) => {
				const parsed = parseOsc7501Payload(payload);
				if (parsed) {
					lattice.updatePaneOscStatus(pane.id, parsed);
				}
				return true;
			});

			// Highlight-to-copy + direct PTY click forwarding
			mouseSelection = attachTuiMouseSelection(host, term, {
				getProgram: () => pane.agent,
				sendInput,
				autoCopy: true,
				onCopyFeedback: (ok, text) => {
					if (ok) {
						lastAutoCopied = text;
						lattice.showToast('Copied');
					}
				}
			});

			// Native zero-latency mobile touch scrolling (normal scrollback + SGR 1006 TUI wheel + inertial momentum fling)
			// Active in BOTH Terminal mode and Chat mode so scrolling feels 100% native everywhere.
			touchScroll = attachTerminalTouchScroll(host, term, {
				sendInput,
				isActive: () => !disposed && isEffectivelyVisible(),
				getProgram: () => pane.agent
			});

			// Desktop wheel parity: if reattached to a running coding TUI whose mouse mode wasn't re-emitted yet
			// (mouseTrackingMode === 'none' && baseY === 0), forward SGR 1006 wheel events directly to the PTY.
			term.attachCustomWheelEventHandler((ev: WheelEvent) => {
				if (!term || !isEffectivelyVisible()) return true;
				if (mouseSelection?.isDraggingSelection()) return false;
				if (
					term.modes.mouseTrackingMode === 'none' &&
					term.buffer.active.baseY === 0 &&
					resolveTouchScrollRoute(term, pane.agent) === 'mouse-wheel'
				) {
					const dir = ev.deltaY < 0 ? -1 : ev.deltaY > 0 ? 1 : 0;
					if (dir !== 0) {
						const screen = term.element?.querySelector('.xterm-screen') ?? host;
						const rect = screen.getBoundingClientRect();
						const col = Math.max(
							0,
							Math.min(term.cols - 1, Math.floor(((ev.clientX - rect.left) / Math.max(1, rect.width)) * term.cols))
						);
						const row = Math.max(
							0,
							Math.min(term.rows - 1, Math.floor(((ev.clientY - rect.top) / Math.max(1, rect.height)) * term.rows))
						);
						sendInput(encodeSgrWheel(col, row, dir as -1 | 1));
						ev.preventDefault();
						return false;
					}
				}
				return true;
			});

			term.attachCustomKeyEventHandler((event) => {
				const key = event.key.toLowerCase();
				const mod = event.ctrlKey || event.metaKey;

				// Keep global Command Palette shortcut working
				if (mod && !event.altKey && (key === 'k' || event.key === '.')) {
					return false;
				}

				// Shift+Enter inserts newline in coding agent TUIs
				if (event.key === 'Enter' && event.shiftKey && !event.ctrlKey && !event.altKey && !event.metaKey) {
					if (event.type === 'keydown') {
						event.preventDefault();
						sendInput('\x1b\r');
					}
					return false;
				}

				// Copy: Ctrl+Shift+C, Cmd+C (with selection), or Ctrl+C when selection is active
				if (
					((event.ctrlKey && event.shiftKey && !event.altKey && !event.metaKey && key === 'c') ||
						(event.metaKey && !event.ctrlKey && !event.altKey && key === 'c') ||
						(event.ctrlKey && !event.shiftKey && !event.altKey && !event.metaKey && key === 'c')) &&
					term?.hasSelection()
				) {
					if (event.type === 'keydown') {
						event.preventDefault();
						void mouseSelection?.copySelection().then(() => term?.clearSelection());
					}
					return false;
				}

				// Paste: let browser fire native `paste` event (handles text + images)
				if (
					(event.ctrlKey && !event.altKey && !event.metaKey && key === 'v') ||
					(event.metaKey && !event.ctrlKey && !event.altKey && key === 'v')
				) {
					return false;
				}

				// Apply latched mobile sticky modifiers (Shift / Ctrl / Alt) on keydown
				// Handles Ctrl+C -> \x03, Shift+a -> A, Shift+Tab, Shift+Enter, Ctrl+Arrow, etc.
				if (event.type === 'keydown' && hasActiveModifier(modifierLatch)) {
					const encoded = encodeKeyEventUnderModifiers(
						event,
						modifierLatch.held,
						modifierLatch.locked
					);
					if (encoded) {
						event.preventDefault();
						sendInput(encoded.out);
						if (encoded.consumed) {
							modifierLatch = releaseLatched(modifierLatch);
						}
						return false;
					}
				}

				return true;
			});

			term.onData((data) => {
				// Never forward xterm parser auto-replies (CPR \x1b[r;cR, DA1/DA2, OSC 10/11, DECRPM)
				// because lattice daemon's server-side libghostty-vt already answers every query authoritatively,
				// and never send terminal input from a hidden/inactive tab layer!
				if (!visibleRef || isTerminalAutoResponse(data)) return;
				if (hasActiveModifier(modifierLatch)) {
					const transformed = applyModifiersToData(
						data,
						modifierLatch.held,
						modifierLatch.locked
					);
					sendInput(transformed.out);
					if (transformed.consumed) {
						modifierLatch = releaseLatched(modifierLatch);
					}
					return;
				}
				sendInput(data);
			});

			const onHostPointerDown = (ev: PointerEvent) => {
				if (!term || !isEffectivelyVisible()) return;
				// Touch scrolling and right-clicks must never steal PTY geometry from another active user;
				// mobile users claim geometry automatically on real keyboard `input`.
				if (ev.pointerType === 'touch') return;
				if (ev.pointerType === 'mouse' && ev.button !== 0) return;
				const grid = measureProposedGrid(host.clientWidth, host.clientHeight);
				const c = grid?.cols || lastSentSize.cols || term.cols;
				const r = grid?.rows || lastSentSize.rows || term.rows;
				if (grid) {
					lastFittedHost = { w: host.clientWidth, h: host.clientHeight };
					lastSentSize = { cols: c, rows: r };
				}
				if (wsClient?.isOpen) {
					lastObservingSent = false;
					sendJson({ type: 'focus', cols: c, rows: r });
				}
			};
			host.addEventListener('pointerdown', onHostPointerDown, { passive: true });
			host.addEventListener('paste', onPaste, { capture: true });
			host.addEventListener('dragover', onDragOver);
			host.addEventListener('dragleave', onDragLeave);
			host.addEventListener('drop', onDrop);

			const onWindowResize = () => scheduleFitDebounced(55);
			window.addEventListener('resize', onWindowResize);
			window.visualViewport?.addEventListener('resize', onWindowResize);

			const textarea = term.textarea;
			if (textarea) {
				textarea.setAttribute('autocomplete', 'off');
				textarea.setAttribute('autocorrect', 'off');
				textarea.setAttribute('autocapitalize', 'off');
				textarea.setAttribute('spellcheck', 'false');
				textarea.setAttribute('enterkeyhint', 'send');
				// Capture-phase Android/mobile IME guard prevents Samsung Keyboard & Gboard from
				// re-composing or re-pasting already-typed text into xterm's textarea on every keystroke!
				imeGuard = attachMobileImeGuard(host, textarea, {
					isEnabled: () => (lattice.isMobile || isAndroidOrTouchIme()) && visibleRef,
					hasCtrlOrAltModifier: () => modifierLatch.held.ctrl || modifierLatch.held.alt,
					handleModifierLetter: (letter) => {
						const transformed = applyModifiersToData(
							letter,
							modifierLatch.held,
							modifierLatch.locked
						);
						if (!transformed.consumed) return false;
						sendInput(transformed.out);
						modifierLatch = releaseLatched(modifierLatch);
						return true;
					},
					onCommit: (data) => {
						if (!visibleRef || isTerminalAutoResponse(data)) return;
						if (hasActiveModifier(modifierLatch)) {
							const transformed = applyModifiersToData(
								data,
								modifierLatch.held,
								modifierLatch.locked
							);
							sendInput(transformed.out);
							if (transformed.consumed) {
								modifierLatch = releaseLatched(modifierLatch);
							}
							return;
						}
						sendInput(data);
					}
				});
			}

			const onTextareaFocus = () => {
				queueMicrotask(() => {
					if (!disposed && !isVirtualKeyboardOpen()) {
						softKeyboardOpen = true;
					}
				});
			};
			const onTextareaBlur = () => {
				queueMicrotask(() => {
					if (!disposed && !isVirtualKeyboardOpen()) {
						softKeyboardOpen = false;
					}
				});
			};
			textarea?.addEventListener('focus', onTextareaFocus);
			textarea?.addEventListener('blur', onTextareaBlur);

			// Sync with real visualViewport transitions so Android Back-button dismiss updates button state
			const unsubKeyboardVis = onKeyboardVisibilityChange((open) => {
				if (visibleRef && focused) {
					softKeyboardOpen = open;
				}
			});

			const updateObservingState = (observing: boolean) => {
				const effectiveObs =
					observing || (typeof document !== 'undefined' && document.visibilityState !== 'visible');
				if (term) {
					// Pause cursor blink timer on hidden terminals so background tabs do 0 DOM mutations!
					const wantBlink = !effectiveObs;
					if (term.options.cursorBlink !== wantBlink) {
						term.options.cursorBlink = wantBlink;
					}
					if (!effectiveObs) {
						const needsRefresh = dirtyWhileHidden || !renderedVisibleOnce;
						dirtyWhileHidden = false;
						// Defer post-paint refresh + observe:false dimension check into rAF so tab switches
						// perform ZERO forced synchronous layout (`host.clientWidth`) inside Svelte's $effect!
						requestAnimationFrame(() => {
							if (!term || disposed || !isEffectivelyVisible()) return;
							outputCoalescer?.flushNow();
							let resized = false;
							if (
								!isReplaying &&
								authoritativeSize.cols > 0 &&
								(term.cols !== authoritativeSize.cols || term.rows !== authoritativeSize.rows)
							) {
								term.resize(authoritativeSize.cols, authoritativeSize.rows);
								resized = true;
							}
							if (term.rows > 0 && (needsRefresh || resized)) {
								term.refresh(0, term.rows - 1);
								renderedVisibleOnce = true;
							}
							if (wsClient?.isOpen && lastObservingSent !== false) {
								const hostW = host.clientWidth;
								const hostH = host.clientHeight;
								let c = lastSentSize.cols || term.cols;
								let r = lastSentSize.rows || term.rows;
								if (
									hostW >= 40 &&
									hostH >= 40 &&
									(hostW !== lastFittedHost.w || hostH !== lastFittedHost.h || lastSentSize.cols === 0)
								) {
									const grid = measureProposedGrid(hostW, hostH);
									if (grid) {
										c = grid.cols;
										r = grid.rows;
										lastFittedHost = { w: hostW, h: hostH };
									}
								}
								lastSentSize = { cols: c, rows: r };
								if (sendJson({ type: 'observe', observing: false, cols: c, rows: r })) {
									lastObservingSent = false;
								}
							}
						});
						if (wsClient?.isOpen && !hasReceivedInit) {
							sendJson({ type: 'resync' });
							armInitWatchdog(750);
						}
					}
				}
				if (effectiveObs) {
					touchScroll?.cancel();
				}
				wsClient?.notifyVisibility(!effectiveObs);
				if (lastObservingSent === effectiveObs) return;
				if (!wsClient?.isOpen) return;
				if (effectiveObs) {
					if (sendJson({ type: 'observe', observing: true })) {
						lastObservingSent = true;
					}
					return;
				}
				// Visible path sends `observe: false` inside the post-paint rAF above (0 forced reflow).
			};
			setObservingFn = updateObservingState;
			let docHiddenAt = 0;
			const shouldAutoFocusDesktop = (): boolean => {
				if (!visibleRef || !focused || lattice.isMobile) return false;
				const active = document.activeElement as HTMLElement | null;
				if (
					active &&
					active !== document.body &&
					active !== term?.textarea &&
					(active.tagName === 'INPUT' ||
						active.tagName === 'TEXTAREA' ||
						active.tagName === 'SELECT' ||
						active.isContentEditable ||
						Boolean(active.closest('[role="dialog"], [role="menu"]')))
				) {
					return false;
				}
				return true;
			};
			const recoverVisibleSurface = (forceResync: boolean) => {
				if (!term || disposed || !visibleRef) return;
				setThemeFn?.(useDarkTerminalRef ? 'dark' : 'light');
				lastFittedHost = { w: 0, h: 0 };
				lastReassertKey = '';
				const grid = measureProposedGrid(host.clientWidth, host.clientHeight);
				const c = grid?.cols || lastSentSize.cols || term.cols;
				const r = grid?.rows || lastSentSize.rows || term.rows;
				if (grid) {
					lastFittedHost = { w: host.clientWidth, h: host.clientHeight };
					lastSentSize = { cols: c, rows: r };
				}
				if (wsClient?.isOpen) {
					lastObservingSent = false;
					if (forceResync) {
						sendJson({ type: 'resync', cols: c, rows: r });
					} else {
						sendJson({ type: 'observe', observing: false, cols: c, rows: r });
						sendJson({ type: 'resize', cols: c, rows: r, active: true });
					}
				} else {
					fitNow(true);
				}
				term.clearTextureAtlas?.();
				if (term.rows > 0) term.refresh(0, term.rows - 1);
				if (shouldAutoFocusDesktop()) {
					focusFn?.();
				}
			};
			const onDocVisibilityChange = () => {
				const isHidden = document.visibilityState !== 'visible';
				if (isHidden) {
					docHiddenAt = Date.now();
					updateObservingState(true);
					return;
				}
				const awayMs = docHiddenAt > 0 ? Date.now() - docHiddenAt : 0;
				docHiddenAt = 0;
				updateObservingState(!visibleRef);
				if (visibleRef) {
					// Immediately clear observing mode synchronously so the very first keystroke on return is never dropped
					if (wsClient?.isOpen && lastObservingSent !== false) {
						const c = lastSentSize.cols || term?.cols || 120;
						const r = lastSentSize.rows || term?.rows || 36;
						if (sendJson({ type: 'observe', observing: false, cols: c, rows: r })) {
							lastObservingSent = false;
						}
					}
					// Avoid full-screen resync wipes (`\x1b[?1049l\x1b[2J`) on brief tab switches while WS stayed open!
					requestAnimationFrame(() => recoverVisibleSurface(!wsClient?.isOpen && awayMs >= 120));
				}
			};
			const onPageShow = () => {
				if (document.visibilityState === 'visible' && visibleRef) {
					requestAnimationFrame(() => recoverVisibleSurface(true));
				}
			};
			const onWindowFocus = () => {
				if (disposed || !term || !isEffectivelyVisible()) return;
				if (wsClient?.isOpen && lastObservingSent !== false) {
					const grid = measureProposedGrid(host.clientWidth, host.clientHeight);
					const c = grid?.cols || lastSentSize.cols || term.cols;
					const r = grid?.rows || lastSentSize.rows || term.rows;
					if (sendJson({ type: 'observe', observing: false, cols: c, rows: r })) {
						lastObservingSent = false;
					}
				}
				if (shouldAutoFocusDesktop()) {
					focusFn?.();
				}
			};
			document.addEventListener('visibilitychange', onDocVisibilityChange);
			window.addEventListener('pageshow', onPageShow);
			window.addEventListener('focus', onWindowFocus);
			syncMouseModesFn = syncClientMouseModes;
			setFontSizeFn = (size: number) => {
				if (!term || disposed) return;
				if (term.options.fontSize !== size) {
					term.options.fontSize = size;
					lastFittedHost = { w: 0, h: 0 };
					fitNow(true);
				}
			};
			let appliedThemeMode: 'dark' | 'light' | null = null;
			setThemeFn = (mode: 'dark' | 'light') => {
				if (!term || disposed) return;
				const changed = appliedThemeMode !== null && appliedThemeMode !== mode;
				appliedThemeMode = mode;
				const pal = latticeSettings.activePalette;
				const base = mode === 'light' ? XTERM_LIGHT_THEME : XTERM_DARK_THEME;
				const next = {
					...base,
					background: pal.termBg || base.background,
					foreground: pal.termFg || base.foreground,
					cursor: pal.termFg || base.cursor,
					cursorAccent: pal.termBg || base.cursorAccent
				};
				term.options.minimumContrastRatio = mode === 'light' ? 4.5 : 1;
				term.options.theme = next;
				term.clearTextureAtlas?.();
				const xtermRoot = host.querySelector('.xterm') as HTMLElement | null;
				const viewport = host.querySelector('.xterm-viewport') as HTMLElement | null;
				const screen = host.querySelector('.xterm-screen') as HTMLElement | null;
				if (xtermRoot) xtermRoot.style.backgroundColor = next.background;
				if (viewport) viewport.style.backgroundColor = next.background;
				if (screen) screen.style.backgroundColor = next.background;
				if (changed && wsClient?.isOpen && hasReceivedInit) {
					// Replay the clean ScreenSnapshot immediately so explicit dark/light TrueColor
					// TUI cells (Grok Build, OpenCode, etc.) re-render in the new theme with 0 restart!
					sendJson({ type: 'resync', cols: lastSentSize.cols || term.cols, rows: lastSentSize.rows || term.rows });
				}
				if (term.rows > 0) {
					term.refresh(0, term.rows - 1);
					requestAnimationFrame(() => {
						if (term && !disposed && term.rows > 0) {
							term.refresh(0, term.rows - 1);
						}
					});
				}
			};
			// Sync initial theme immediately after xterm mounts (covers toggles that happened while bundle was loading)
			setThemeFn(useDarkTerminalRef ? 'dark' : 'light');
			focusFn = () => {
				if (!term) return;
				const ta = term.textarea;
				if (ta) {
					ta.removeAttribute('inputmode');
					// Only blur+refocus on mobile/touch to re-open Android IME after Back-button dismiss;
					// on desktop, blurring an already-focused textarea causes flicker & dropped keys.
					if (document.activeElement === ta) {
						if (lattice.isMobile || isAndroidOrTouchIme()) {
							ta.blur();
						} else {
							return;
						}
					}
					ta.focus({ preventScroll: true });
				} else {
					term.focus();
				}
			};
			blurFn = () => {
				const ta = term?.textarea;
				if (ta) {
					ta.removeAttribute('inputmode');
					ta.blur();
				}
			};
			sendRawInputFn = (data: string) => {
				imeGuard?.clearBuffer();
				sendInput(data);
			};
			pasteTextFn = pasteTextIntoTerminal;
			attachFilesFn = attachFiles;
			copyFromBarFn = () => {
				// If user already has an xterm selection, copy synchronously inside the click gesture
				if (term?.hasSelection()) {
					const sel = term.getSelection();
					if (sel) {
						void copyToClipboard(sel).then((ok) => {
							if (ok) {
								lastAutoCopied = sel;
								lattice.showToast('Copied');
							}
						});
						term.clearSelection();
						return;
					}
				}
				// Otherwise open touch-friendly selection overlay so mobile users can drag OS handles or tap Copy all
				selectOverlayText = getVisibleText();
			};
			pasteFromBarFn = pasteFromClipboard;

			resizeObserver = new ResizeObserver(() => {
				scheduleFitDebounced(55);
			});
			resizeObserver.observe(host);

			onReadyApi?.({
				copySelection: async () => (await mouseSelection?.copySelection()) ?? false,
				pasteFromClipboard,
				attachFiles,
				focus: () => term?.focus(),
				getVisibleText,
				sendRawInput: sendInput,
				retryNow: () => {
					if (paneEnded) {
						connectSocket();
					} else {
						wsClient?.retryNow();
					}
				}
			});

			fitNow(true);
			void document.fonts?.ready?.then(() => {
				if (!disposed) {
					lastFittedHost = { w: 0, h: 0 };
					scheduleFitDebounced(60);
				}
			});
			connectSocket();
			if (visibleRef && focused && !lattice.isMobile) term.focus();

			extraCleanup = () => {
				clearInitWatchdog();
				if (resizeDebounceTimer) {
					clearTimeout(resizeDebounceTimer);
					resizeDebounceTimer = null;
				}
				outputCoalescer?.dispose();
				outputCoalescer = null;
				disposeWebgl();
				syncRendererFn = null;
				setFontFamilyFn = null;
				host.removeEventListener('pointerdown', onHostPointerDown);
				document.removeEventListener('visibilitychange', onDocVisibilityChange);
				window.removeEventListener('pageshow', onPageShow);
				window.removeEventListener('focus', onWindowFocus);
				unsubKeyboardVis();
				window.removeEventListener('resize', onWindowResize);
				window.visualViewport?.removeEventListener('resize', onWindowResize);
				imeGuard?.dispose();
				imeGuard = null;
				textarea?.removeEventListener('focus', onTextareaFocus);
				textarea?.removeEventListener('blur', onTextareaBlur);
			};
		})();

		return () => {
			disposed = true;
			extraCleanup?.();
			extraCleanup = null;
			setObservingFn = null;
			setFontSizeFn = null;
			syncMouseModesFn = null;
			focusFn = null;
			blurFn = null;
			sendRawInputFn = null;
			pasteTextFn = null;
			attachFilesFn = null;
			copyFromBarFn = null;
			pasteFromBarFn = null;
			onReadyApi?.(null);
			wsClient?.dispose();
			wsClient = null;
			resizeObserver?.disconnect();
			mouseSelection?.dispose();
			touchScroll?.dispose();
			touchScroll = null;
			host.removeEventListener('paste', onPaste, { capture: true });
			host.removeEventListener('dragover', onDragOver);
			host.removeEventListener('dragleave', onDragLeave);
			host.removeEventListener('drop', onDrop);
			term?.dispose();
		};
	}
	let respawning = $state(false);
	let paneComputer = $derived(lattice.computerById(lattice.parsePaneKey(pane.id).computerId));
	let remoteWsBlocked = $derived(
		Boolean(
			paneComputer &&
				!paneComputer.isLocal &&
				(paneComputer.wsOk === false || paneComputer.status === 'degraded' || paneComputer.status === 'offline')
		)
	);

	async function handleRespawnShell() {
		if (respawning) return;
		respawning = true;
		try {
			await lattice.respawnPane(pane.id);
			paneEnded = false;
		} catch (err) {
			lattice.showToast(err instanceof Error ? err.message : 'Failed to restart shell');
		} finally {
			respawning = false;
		}
	}
</script>

<!-- Full-bleed live PTY terminal; inner host stays p-0 so FitAddon never clips the bottom row -->
<svelte:window onpaste={handleWindowPaste} />

<div
	class="relative flex min-h-0 flex-1 flex-col bg-canvas"
	style={visible ? '' : 'visibility: hidden; pointer-events: none;'}
	data-terminal-pane={pane.id}
	data-terminal-surface={useDarkTerminal ? 'dark' : 'light'}
	data-terminal-connected={connected ? 'true' : 'false'}
	data-terminal-ws-state={wsState}
	data-last-copied={lastAutoCopied}
>
	{#if paneEnded}
		<div
			data-pane-ended-bar
			class="mb-1 flex items-center justify-between gap-2 rounded-md border px-2.5 py-1.5 text-[11px] {lattice.theme === 'light'
				? 'border-border-strong bg-elevated text-ink'
				: 'border-border-strong bg-elevated text-ink'}"
		>
			<span class="truncate text-ink-muted">Shell process exited — session is no longer running.</span>
			<button
				type="button"
				disabled={respawning}
				onclick={() => void handleRespawnShell()}
				data-pane-respawn-btn
				class="shrink-0 rounded border border-border-strong bg-panel px-2 py-0.5 text-[11px] font-medium text-ink hover:bg-hover disabled:opacity-50"
			>
				{respawning ? 'Restarting…' : 'Restart shell'}
			</button>
		</div>
	{:else if remoteWsBlocked && !connected}
		<div
			data-remote-ws-blocked-bar
			class="mb-1 flex items-center justify-between gap-2 rounded-md border px-2.5 py-1.5 text-[11px] {lattice.theme === 'light'
				? 'border-amber-600/35 bg-amber-50 text-amber-950'
				: 'border-amber-500/35 bg-amber-950/40 text-amber-200'}"
		>
			<span class="min-w-0 truncate">
				{paneComputer?.lastError || 'Remote terminal WebSocket stream unavailable'}
			</span>
			<button
				type="button"
				onclick={() => paneComputer && void lattice.reconnectMachine(paneComputer.id)}
				data-remote-ws-retry-btn
				class="shrink-0 rounded border px-2 py-0.5 text-[10.5px] font-medium {lattice.theme === 'light'
					? 'border-amber-700/35 bg-amber-600/15 text-amber-950 hover:bg-amber-600/25'
					: 'border-amber-400/35 bg-amber-500/20 text-amber-100 hover:bg-amber-500/30'}"
			>
				Retry
			</button>
		</div>
	{/if}
	{#if heldDraft}
		<div
			data-held-draft-bar
			class="mb-1 flex items-center justify-between gap-2 rounded-md border px-2.5 py-1 text-[11px] {lattice.theme === 'light'
				? 'border-amber-600/30 bg-amber-50 text-amber-900'
				: 'border-amber-500/30 bg-amber-950/40 text-amber-200'}"
		>
			<div class="flex min-w-0 items-center gap-1.5">
				<span class="shrink-0 font-medium">Input held while disconnected:</span>
				<code
					class="truncate rounded px-1.5 py-0.5 font-mono text-[10px] {lattice.theme === 'light'
						? 'bg-amber-900/10 text-amber-950'
						: 'bg-black/30 text-amber-100'}"
				>
					{heldDraft}
				</code>
			</div>
			<div class="flex shrink-0 items-center gap-1">
				<button
					type="button"
					disabled={!connected}
					onclick={() => {
						const payload = heldDraft;
						heldDraft = '';
						if (payload) pasteTextFn?.(payload);
					}}
					class="rounded border px-2 py-0.5 text-[10px] font-medium disabled:opacity-40 {lattice.theme === 'light'
						? 'border-amber-700/30 bg-amber-600/15 text-amber-950 hover:bg-amber-600/25'
						: 'border-amber-400/30 bg-amber-500/20 text-amber-100 hover:bg-amber-500/30'}"
				>
					Send
				</button>
				<button
					type="button"
					onclick={() => {
						heldDraft = '';
					}}
					class="rounded px-1.5 py-0.5 text-[10px] {lattice.theme === 'light'
						? 'text-amber-800/80 hover:text-amber-950'
						: 'text-amber-300/80 hover:text-amber-100'}"
				>
					Discard
				</button>
			</div>
		</div>
	{/if}
	<div class="relative flex min-h-0 flex-1 flex-col px-2 pt-1 pb-2 md:px-3 md:pt-1.5 md:pb-2.5">
		<div
			{@attach mountTerminal}
			class="lattice-xterm min-h-0 w-full flex-1 p-0 {allowHorizontalScroll && allowVerticalScroll
				? 'overflow-auto'
				: allowHorizontalScroll
					? 'overflow-x-auto overflow-y-hidden'
					: allowVerticalScroll
						? 'overflow-y-auto overflow-x-hidden'
						: 'overflow-hidden'}"
			aria-label="Interactive terminal"
		></div>

		{#if draggingFiles}
			<div
				class="pointer-events-none absolute inset-3 z-20 flex items-center justify-center rounded-xl border border-dashed border-ink-muted/60 bg-canvas/85 backdrop-blur-xs"
			>
				<span class="font-mono text-xs text-ink">Drop image or file to paste path into terminal</span>
			</div>
		{/if}

		{#if selectOverlayText !== null}
			<MobileSelectOverlay
				text={selectOverlayText}
				onClose={() => {
					selectOverlayText = null;
				}}
				onCopied={(copied) => {
					lastAutoCopied = copied;
					lattice.showToast('Copied');
				}}
			/>
		{/if}

		{#if pasteSheetOpen}
			<div
				role="dialog"
				aria-modal="true"
				aria-label="Paste into terminal"
				data-mobile-paste-sheet
				class="absolute inset-x-3 bottom-3 z-30 rounded-lg border border-border-strong bg-panel p-2.5 shadow-xl"
			>
				<div class="mb-1.5 flex items-center justify-between gap-2">
					<span class="text-xs font-medium text-ink">Paste text, image, or file into terminal</span>
					<div class="flex items-center gap-2">
						{#if onAttachClick}
							<button
								type="button"
								onclick={() => {
									pasteSheetOpen = false;
									pasteSheetText = '';
									onAttachClick();
								}}
								class="text-[11px] font-medium text-ink underline underline-offset-2 hover:text-ink-muted"
							>
								Upload file…
							</button>
						{/if}
						<button
							type="button"
							onclick={() => {
								pasteSheetOpen = false;
								pasteSheetText = '';
							}}
							class="text-[11px] text-ink-muted hover:text-ink"
						>
							Cancel
						</button>
					</div>
				</div>
				<div class="flex items-center gap-1.5">
					<textarea
						{@attach (el) => {
							requestAnimationFrame(() => el.focus());
						}}
						bind:value={pasteSheetText}
						onpaste={handlePasteSheetPaste}
						rows="1"
						placeholder="Long-press here and tap Paste..."
						class="min-w-0 flex-1 resize-none rounded-md border border-border-subtle bg-canvas px-2 py-1.5 font-mono text-xs text-ink outline-none focus:border-border-strong"
					></textarea>
					<button
						type="button"
						onclick={handlePasteSheetSubmit}
						disabled={!pasteSheetText}
						class="h-8 shrink-0 rounded-md border border-border-strong bg-elevated px-2.5 text-xs font-medium text-ink disabled:opacity-40"
					>
						Send
					</button>
				</div>
			</div>
		{/if}
	</div>

	{#if lattice.isMobile && visible && focused}
		<MobileKeyBar
			latch={modifierLatch}
			keyboardOpen={softKeyboardOpen}
			onToggleModifier={handleToggleModifier}
			onSpecialKey={handleSpecialKey}
			onCopy={() => copyFromBarFn?.()}
			onPaste={() => pasteFromBarFn?.()}
			onAttach={onAttachClick}
			onToggleKeyboard={handleToggleKeyboard}
		/>
	{/if}
</div>

<style>
	.lattice-xterm {
		touch-action: none;
		overscroll-behavior: contain;
	}
	.lattice-xterm :global(.xterm) {
		height: 100%;
		padding: 0;
		touch-action: none;
	}
	.lattice-xterm :global(.xterm-screen) {
		text-spacing-trim: space-all;
		text-autospace: no-autospace;
	}
</style>
