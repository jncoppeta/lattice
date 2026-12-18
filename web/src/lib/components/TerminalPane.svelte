<script lang="ts">
	import type { Pane } from '$lib/types';
	import { lattice } from '$lib/state/lattice.svelte';
	import MobileKeyBar from '$lib/components/MobileKeyBar.svelte';
	import MobileSelectOverlay from '$lib/components/MobileSelectOverlay.svelte';
	import {
		copyToClipboard,
		decodeOsc52Payload,
		prepareTerminalPaste,
		quotePosixPaths,
		restoreParagraphBreaks,
		uploadAttachmentFile
	} from '$lib/terminal/clipboard';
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
	import { loadXtermBundle } from '$lib/terminal/xterm-loader';
	import { parseOsc7501Payload } from '$lib/terminal/osc7501';

	export interface TerminalPaneApi {
		copySelection: () => Promise<boolean>;
		pasteFromClipboard: () => Promise<void>;
		attachFiles: (files: File[]) => Promise<void>;
		focus: () => void;
		getVisibleText: () => string;
	}

	let {
		pane,
		visible,
		focused,
		onToggleLens,
		onReadyApi
	}: {
		pane: Pane;
		visible: boolean;
		focused: boolean;
		onToggleLens?: () => void;
		onReadyApi?: (api: TerminalPaneApi | null) => void;
	} = $props();

	let draggingFiles = $state(false);
	let connected = $state(false);
	let lastAutoCopied = $state('');
	let modifierLatch = $state<ModifierLatch>(emptyLatch());
	let softKeyboardOpen = $state(false);
	let selectOverlayText = $state<string | null>(null);
	let pasteSheetOpen = $state(false);
	let pasteSheetText = $state('');

	let fitAndFocusFn: ((force?: boolean) => void) | null = null;
	let setFontSizeFn: ((size: number) => void) | null = null;
	let focusFn: (() => void) | null = null;
	let blurFn: (() => void) | null = null;
	let sendRawInputFn: ((data: string) => void) | null = null;
	let pasteTextFn: ((text: string) => void) | null = null;
	let attachFilesFn: ((files: File[]) => Promise<void>) | null = null;
	let copyFromBarFn: (() => void) | null = null;
	let pasteFromBarFn: (() => Promise<void>) | null = null;
	let visibleRef = $derived(visible);

	$effect(() => {
		const _sidebar = lattice.sidebarOpen;
		if (visible && fitAndFocusFn) {
			requestAnimationFrame(() => {
				fitAndFocusFn?.();
				if (focused && !lattice.isMobile) focusFn?.();
			});
		}
		void _sidebar;
	});

	$effect(() => {
		if (visible && focused && focusFn && !lattice.isMobile) {
			focusFn();
		}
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
		const plainText = event.clipboardData.getData('text/plain');
		const files = Array.from(event.clipboardData.files ?? []);
		const imageFiles = files.filter((f) => f.type.startsWith('image/'));
		if (!plainText && files.length > 0) {
			event.preventDefault();
			pasteSheetOpen = false;
			pasteSheetText = '';
			void attachFilesFn?.(imageFiles.length > 0 ? imageFiles : files);
			return;
		}
		if (plainText) {
			event.preventDefault();
			pasteSheetOpen = false;
			pasteSheetText = '';
			pasteTextFn?.(plainText);
		}
	}

	function mountTerminal(host: HTMLDivElement) {
		let disposed = false;
		let ws: WebSocket | null = null;
		let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
		let resizeObserver: ResizeObserver | null = null;
		let mouseSelection: TuiMouseSelectionController | null = null;
		let term: import('@xterm/xterm').Terminal | null = null;
		let fitAddon: import('@xterm/addon-fit').FitAddon | null = null;
		let lastSentSize = { cols: 0, rows: 0 };
		let lastFittedHost = { w: 0, h: 0 };
		let isReplaying = false;
		let extraCleanup: (() => void) | null = null;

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
			if (ws && ws.readyState === WebSocket.OPEN) {
				ws.send(JSON.stringify(payload));
			}
		};

		const sendInput = (data: string) => {
			if (!data) return;
			sendJson({ type: 'input', data });
		};

		const sendResizeIfNeeded = () => {
			if (!term || !visibleRef) return;
			const cols = Math.max(20, term.cols);
			const rows = Math.max(4, term.rows);
			if (cols !== lastSentSize.cols || rows !== lastSentSize.rows) {
				lastSentSize = { cols, rows };
				sendJson({ type: 'resize', cols, rows });
			}
		};

		const fitNow = (force = false) => {
			if (!term || !fitAddon || !visibleRef) return;
			const hostW = host.clientWidth;
			const hostH = host.clientHeight;
			if (hostW < 40 || hostH < 40) return;
			// Fast path: if returning to a cached workspace/tab with identical pixel dimensions, skip refit
			if (!force && lastFittedHost.w === hostW && lastFittedHost.h === hostH && lastSentSize.cols > 0) {
				return;
			}
			try {
				fitAddon.fit();
				// Guard against fractional line-height / DPI overflow clipping the bottom TUI row
				const screenEl = term.element?.querySelector('.xterm-screen') as HTMLElement | null;
				if (screenEl) {
					const screenH = screenEl.getBoundingClientRect().height;
					if (screenH > hostH && term.rows > 4) {
						const rowH = screenH / term.rows;
						const excessRows = Math.ceil((screenH - hostH) / Math.max(1, rowH));
						term.resize(term.cols, Math.max(4, term.rows - excessRows));
					}
				}
				lastFittedHost = { w: hostW, h: hostH };
				sendResizeIfNeeded();
			} catch {
				/* ignore transient hidden layout measurements */
			}
		};

		const attachFiles = async (files: File[]) => {
			if (!files.length || !term) return;
			const paths: string[] = [];
			try {
				for (const file of files) {
					const uploaded = await uploadAttachmentFile(file, {
						prefix: lattice.apiPrefix(),
						cwd: pane.cwd,
						seatId: pane.id
					});
					paths.push(uploaded.path);
				}
				if (disposed || paths.length === 0) return;
				const quoted = quotePosixPaths(paths);
				const payload = prepareTerminalPaste(quoted, term.modes.bracketedPasteMode);
				sendInput(payload);
				term.focus();
				lattice.showToast(
					paths.length === 1 ? `Attached ${files[0].name || 'image'}` : `Attached ${paths.length} files`
				);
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
			if (!term || !event.clipboardData) return;
			const plainText = event.clipboardData.getData('text/plain');
			const files = Array.from(event.clipboardData.files ?? []);
			const imageFiles = files.filter((f) => f.type.startsWith('image/'));

			if (!plainText && files.length > 0) {
				event.preventDefault();
				event.stopPropagation();
				void attachFiles(imageFiles.length > 0 ? imageFiles : files);
				return;
			}
			if (plainText) {
				event.preventDefault();
				event.stopPropagation();
				sendInput(prepareTerminalPaste(plainText, term.modes.bracketedPasteMode));
			}
		};

		const onDragOver = (event: DragEvent) => {
			if (!event.dataTransfer) return;
			if (!event.dataTransfer.types.some((t) => t === 'Files' || t === 'text/plain')) return;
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
			const files = Array.from(event.dataTransfer.files);
			if (files.length > 0) {
				void attachFiles(files);
				return;
			}
			const text = event.dataTransfer.getData('text/plain');
			if (text) {
				sendInput(prepareTerminalPaste(text, term.modes.bracketedPasteMode));
				term.focus();
			}
		};

		const connectSocket = () => {
			if (disposed || !term) return;
			const cols = Math.max(20, term.cols);
			const rows = Math.max(4, term.rows);
			lastSentSize = { cols, rows };

			const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
			const prefix = lattice.apiPrefix();
			const url = `${proto}//${location.host}/${`${prefix}ws/raw`.replace(/^\//, '')}?seat_id=${encodeURIComponent(pane.id)}&cols=${cols}&rows=${rows}`;
			const sock = new WebSocket(url);
			ws = sock;

			sock.addEventListener('open', () => {
				if (disposed || ws !== sock) return;
				connected = true;
				fitNow();
			});

			sock.addEventListener('message', (ev) => {
				if (disposed || !term) return;
				try {
					const msg = JSON.parse(String(ev.data));
					if (msg.type === 'init' && typeof msg.data === 'string') {
						isReplaying = true;
						term.write(msg.data, () => {
							isReplaying = false;
							syncClientMouseModes(pane.agent);
						});
					} else if (msg.type === 'data' && typeof msg.data === 'string') {
						term.write(msg.data);
					} else if (msg.type === 'harness' && typeof msg.program === 'string') {
						lattice.updatePaneLiveProgram(pane.id, msg.program);
						syncClientMouseModes(msg.program);
					} else if (msg.type === 'status' && msg.status) {
						lattice.updatePaneOscStatus(pane.id, msg.status);
					} else if (msg.type === 'error' && msg.message) {
						lattice.showToast(String(msg.message));
					}
				} catch {
					/* ignore malformed frame */
				}
			});

			sock.addEventListener('close', () => {
				if (ws === sock) {
					ws = null;
					connected = false;
					if (!disposed) {
						reconnectTimer = setTimeout(() => {
							reconnectTimer = null;
							connectSocket();
						}, 600);
					}
				}
			});
		};

		void (async () => {
			const { Terminal, FitAddon, WebLinksAddon } = await loadXtermBundle();
			if (disposed) return;

			term = new Terminal({
				fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace',
				fontSize: lattice.terminalFontSize,
				lineHeight: 1.2,
				cursorBlink: true,
				cursorStyle: 'block',
				scrollback: 10000,
				allowProposedApi: true,
				macOptionClickForcesSelection: true,
				rightClickSelectsWord: false,
				theme: {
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
				}
			});

			fitAddon = new FitAddon();
			term.loadAddon(fitAddon);
			term.loadAddon(new WebLinksAddon());
			term.open(host);

			// OSC 52 handler so panel-aware TUIs (OpenCode, Codex) write clean panel-bounded selections directly to clipboard
			// Restores screen-verified blank paragraph breaks when TUIs like OpenCode collapse `\n\n` to `\n`.
			term.parser.registerOscHandler(52, (payload) => {
				if (isReplaying) return true;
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

			// Highlight-to-copy enabled by default (no Copy button needed)
			mouseSelection = attachTuiMouseSelection(host, term, {
				getProgram: () => pane.agent,
				autoCopy: true,
				onCopyFeedback: (ok, text) => {
					if (ok) {
						lastAutoCopied = text;
						lattice.showToast('Copied');
					}
				}
			});

			term.attachCustomKeyEventHandler((event) => {
				const key = event.key.toLowerCase();
				const mod = event.ctrlKey || event.metaKey;

				// Mod+Shift+J flips Chat <-> Terminal
				if (mod && event.shiftKey && !event.altKey && key === 'j') {
					if (event.type === 'keydown') {
						event.preventDefault();
						onToggleLens?.();
					}
					return false;
				}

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

			host.addEventListener('paste', onPaste, { capture: true });
			host.addEventListener('dragover', onDragOver);
			host.addEventListener('dragleave', onDragLeave);
			host.addEventListener('drop', onDrop);

			const onWindowResize = () => fitNow();
			window.addEventListener('resize', onWindowResize);
			window.visualViewport?.addEventListener('resize', onWindowResize);

			const textarea = term.textarea;
			if (textarea) {
				textarea.setAttribute('autocomplete', 'off');
				textarea.setAttribute('autocorrect', 'off');
				textarea.setAttribute('autocapitalize', 'off');
				textarea.setAttribute('spellcheck', 'false');
				textarea.setAttribute('enterkeyhint', 'send');
			}

			// Ovis terminalTyping pattern: intercept single-letter mobile IME compositions
			// immediately when Ctrl or Alt is latched (e.g. Gboard predictive text `c` -> \x03)
			// so users don't have to press Space to trigger Ctrl+C / Ctrl+D / Ctrl+L.
			let suppressNextCompositionEnd = false;
			const onTextareaInputCapture = (event: Event) => {
				if (!textarea) return;
				const inputEv = event as InputEvent;
				if (inputEv.inputType !== 'insertCompositionText') return;
				if (!modifierLatch.held.ctrl && !modifierLatch.held.alt) return;
				const text = inputEv.data ?? textarea.value ?? '';
				if (text.length !== 1 || text.startsWith('\x1b')) return;
				const transformed = applyModifiersToData(
					text,
					modifierLatch.held,
					modifierLatch.locked
				);
				if (!transformed.consumed) return;
				event.stopImmediatePropagation();
				event.preventDefault();
				sendInput(transformed.out);
				modifierLatch = releaseLatched(modifierLatch);
				textarea.value = '';
				suppressNextCompositionEnd = true;
				if (document.activeElement === textarea) {
					textarea.blur();
					textarea.focus({ preventScroll: true });
				}
			};
			const onTextareaCompositionEndCapture = (event: CompositionEvent) => {
				if (!suppressNextCompositionEnd) return;
				suppressNextCompositionEnd = false;
				if (textarea) textarea.value = '';
				event.stopImmediatePropagation();
			};
			textarea?.addEventListener('input', onTextareaInputCapture, { capture: true });
			textarea?.addEventListener('compositionend', onTextareaCompositionEndCapture, {
				capture: true
			});

			const onTextareaFocus = () => {
				if (!isVirtualKeyboardOpen()) {
					softKeyboardOpen = true;
				}
			};
			const onTextareaBlur = () => {
				if (!isVirtualKeyboardOpen()) {
					softKeyboardOpen = false;
				}
			};
			textarea?.addEventListener('focus', onTextareaFocus);
			textarea?.addEventListener('blur', onTextareaBlur);

			// Sync with real visualViewport transitions so Android Back-button dismiss updates button state
			const unsubKeyboardVis = onKeyboardVisibilityChange((open) => {
				if (visibleRef && focused) {
					softKeyboardOpen = open;
				}
			});

			fitAndFocusFn = fitNow;
			setFontSizeFn = (size: number) => {
				if (!term || disposed) return;
				if (term.options.fontSize !== size) {
					term.options.fontSize = size;
					fitNow(true);
				}
			};
			focusFn = () => {
				if (!term) return;
				const ta = term.textarea;
				if (ta) {
					ta.removeAttribute('inputmode');
					// Re-focus cleanly so Android opens a fresh IME session after Back-button dismiss
					if (document.activeElement === ta) {
						ta.blur();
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
			sendRawInputFn = sendInput;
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
				fitNow();
			});
			resizeObserver.observe(host);

			onReadyApi?.({
				copySelection: async () => (await mouseSelection?.copySelection()) ?? false,
				pasteFromClipboard,
				attachFiles,
				focus: () => term?.focus(),
				getVisibleText
			});

			fitNow(true);
			void document.fonts?.ready?.then(() => {
				if (!disposed) fitNow(true);
			});
			connectSocket();
			if (visibleRef && focused && !lattice.isMobile) term.focus();

			extraCleanup = () => {
				unsubKeyboardVis();
				window.removeEventListener('resize', onWindowResize);
				window.visualViewport?.removeEventListener('resize', onWindowResize);
				textarea?.removeEventListener('input', onTextareaInputCapture, { capture: true });
				textarea?.removeEventListener('compositionend', onTextareaCompositionEndCapture, {
					capture: true
				});
				textarea?.removeEventListener('focus', onTextareaFocus);
				textarea?.removeEventListener('blur', onTextareaBlur);
			};
		})();

		return () => {
			disposed = true;
			extraCleanup?.();
			extraCleanup = null;
			fitAndFocusFn = null;
			setFontSizeFn = null;
			focusFn = null;
			blurFn = null;
			sendRawInputFn = null;
			pasteTextFn = null;
			attachFilesFn = null;
			copyFromBarFn = null;
			pasteFromBarFn = null;
			onReadyApi?.(null);
			if (reconnectTimer) clearTimeout(reconnectTimer);
			if (ws) ws.close();
			resizeObserver?.disconnect();
			mouseSelection?.dispose();
			host.removeEventListener('paste', onPaste, { capture: true });
			host.removeEventListener('dragover', onDragOver);
			host.removeEventListener('dragleave', onDragLeave);
			host.removeEventListener('drop', onDrop);
			term?.dispose();
		};
	}
</script>

<!-- Outer wrapper owns padding; inner host has ZERO padding so FitAddon never clips the bottom row -->
<div
	class="relative flex min-h-0 flex-1 flex-col bg-canvas"
	style={visible ? '' : 'content-visibility: hidden; pointer-events: none;'}
	data-terminal-pane={pane.id}
	data-terminal-connected={connected ? 'true' : 'false'}
	data-last-copied={lastAutoCopied}
>
	<div class="relative flex min-h-0 flex-1 flex-col px-2 pt-1 pb-2 md:px-3 md:pt-1.5 md:pb-2.5">
		<div
			{@attach mountTerminal}
			class="lattice-xterm min-h-0 w-full flex-1 overflow-hidden p-0"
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
					<span class="text-xs font-medium text-ink">Paste text or image into terminal</span>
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
				<div class="flex items-center gap-1.5">
					<textarea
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

	{#if visible && focused}
		<MobileKeyBar
			latch={modifierLatch}
			keyboardOpen={softKeyboardOpen}
			onToggleModifier={handleToggleModifier}
			onSpecialKey={handleSpecialKey}
			onCopy={() => copyFromBarFn?.()}
			onPaste={() => pasteFromBarFn?.()}
			onToggleKeyboard={handleToggleKeyboard}
		/>
	{/if}
</div>

<style>
	.lattice-xterm :global(.xterm) {
		height: 100%;
		padding: 0;
	}
	.lattice-xterm :global(.xterm-viewport) {
		background-color: #0c0c0c !important;
	}
	.lattice-xterm :global(.xterm-screen) {
		text-spacing-trim: space-all;
		text-autospace: no-autospace;
	}
</style>
