/**
 * DEC Mode 2026 Synchronized Output & Frame-Coalesced Terminal Output Buffer.
 *
 * Coding TUIs (OpenCode, Codex, Claude Code, Grok Build) wrap each full-screen redraw
 * in DEC private mode 2026:
 *   BSU = `\x1b[?2026h` (Begin Synchronized Update)
 *   ESU = `\x1b[?2026l` (End Synchronized Update)
 *
 * Over WebSockets / PTY pipes, a single redraw is frequently split across 2–10 chunks
 * (e.g. chunk 1 hides cursor & clears rows, chunk 2 draws text, chunk 3 ends sync).
 * Writing split chunks directly to xterm.js causes visible mid-frame tearing and flicker.
 *
 * This buffer holds bytes between BSU and ESU (with a safety max-hold timeout & byte cap
 * so a crashed app can never stall output) and coalesces adjacent chunks within the same
 * animation frame into a single atomic `flush(data)` call.
 */

export const DEC_2026_BSU = '\x1b[?2026h';
export const DEC_2026_ESU = '\x1b[?2026l';

/**
 * Detect terminal-emulator-generated query replies emitted by xterm.js's parser
 * (`term.onData`) in response to DSR (`\x1b[6n`), DA1/DA2/DA3 (`\x1b[c`), DECRQM,
 * XTVERSION, Kitty keyboard query, or OSC 10/11/12 color queries.
 *
 * `lattice daemon`'s server-side VT emulator (`libghostty-vt`) ALREADY answers every query
 * authoritatively on the host PTY. Forwarding browser xterm.js auto-replies back to
 * the PTY causes duplicate escape floods (up to 300/sec in Codex), hidden tabs
 * accidentally un-observing themselves, and violent screen flicker/jumping.
 */
const TERMINAL_AUTO_RESPONSE_RE =
	/^(?:\x1b\[\??\d+;\d+R|\x1b\[[?>=][\d;]*c|\x1b\[\??\d+n|\x1b\[\??\d+;\d+\$y|\x1b\]1[012];[^\x07\x1b]*(?:\x07|\x1b\\)|\x1bP>\|[^\x1b]*\x1b\\|\x1b\[\?\d+u|\x1b\[4;\d+;\d+t|\x1b\[8;\d+;\d+t)+$/;

export function isTerminalAutoResponse(data: string): boolean {
	if (!data || data.charCodeAt(0) !== 0x1b) return false;
	return TERMINAL_AUTO_RESPONSE_RE.test(data);
}

export interface SyncOutputCoalescerOptions {
	onFlush: (data: string) => void;
	/** Safety ceiling in ms to hold an unclosed DEC 2026 frame (default 28ms). */
	maxSyncHoldMs?: number;
	/** Safety ceiling in chars before forcing a flush (default 256 KiB). */
	maxBufferChars?: number;
	/** Optional custom frame scheduler (defaults to requestAnimationFrame / setTimeout). */
	scheduleFrame?: (cb: () => void) => () => void;
}

export class SyncOutputCoalescer {
	private chunks: string[] = [];
	private bufferedChars = 0;
	private inSyncUpdate = false;
	private syncTail = '';
	private cancelFrame: (() => void) | null = null;
	private holdTimer: ReturnType<typeof setTimeout> | null = null;
	private lastFlushAt = 0;
	private disposed = false;

	private readonly onFlush: (data: string) => void;
	private readonly maxSyncHoldMs: number;
	private readonly maxBufferChars: number;
	private readonly scheduleFrame: (cb: () => void) => () => void;

	constructor(opts: SyncOutputCoalescerOptions) {
		this.onFlush = opts.onFlush;
		this.maxSyncHoldMs = opts.maxSyncHoldMs ?? 28;
		this.maxBufferChars = opts.maxBufferChars ?? 256 * 1024;
		this.scheduleFrame =
			opts.scheduleFrame ??
			((cb) => {
				if (typeof requestAnimationFrame === 'function') {
					const id = requestAnimationFrame(cb);
					return () => cancelAnimationFrame(id);
				}
				const id = setTimeout(cb, 8);
				return () => clearTimeout(id);
			});
	}

	/** Track whether the stream is currently inside a DEC 2026 synchronized block. */
	private updateSyncState(chunk: string): boolean {
		const combined = this.syncTail + chunk;
		// Keep last 7 bytes so a `\x1b[?2026h` / `\x1b[?2026l` split across chunk boundaries is detected!
		this.syncTail = combined.length > 7 ? combined.slice(-7) : combined;

		const lastBsu = combined.lastIndexOf(DEC_2026_BSU);
		const lastEsu = combined.lastIndexOf(DEC_2026_ESU);
		if (lastBsu === -1 && lastEsu === -1) {
			return false;
		}
		if (lastBsu > lastEsu) {
			this.inSyncUpdate = true;
			return false;
		}
		// lastEsu > lastBsu: a synchronized frame just completed!
		this.inSyncUpdate = false;
		return true;
	}

	push(chunk: string) {
		if (this.disposed || !chunk) return;
		this.chunks.push(chunk);
		this.bufferedChars += chunk.length;

		const completedSyncFrame = this.updateSyncState(chunk);

		if (this.bufferedChars >= this.maxBufferChars) {
			this.flushNow();
			return;
		}

		if (this.inSyncUpdate) {
			// Hold until ESU arrives (or maxSyncHoldMs safety timer fires)
			if (!this.holdTimer) {
				this.holdTimer = setTimeout(() => {
					this.holdTimer = null;
					this.inSyncUpdate = false;
					this.flushNow();
				}, this.maxSyncHoldMs);
			}
			return;
		}

		// Clear any hold timer now that sync frame closed
		if (this.holdTimer) {
			clearTimeout(this.holdTimer);
			this.holdTimer = null;
		}

		// Zero-delay interactive echo fast-path: if the stream has been quiet (>20ms) and a small
		// plain-text chunk (no ESC sequences, like typed keystroke echo) arrives, flush immediately
		// instead of waiting up to 16ms for the next animation frame; escape/DEC-2026 frames and
		// subsequent burst chunks coalesce cleanly via rAF!
		const now = typeof performance !== 'undefined' ? performance.now() : Date.now();
		if (
			!completedSyncFrame &&
			!this.cancelFrame &&
			this.chunks.length === 1 &&
			chunk.length <= 256 &&
			!chunk.includes('\x1b') &&
			now - this.lastFlushAt > 20
		) {
			this.flushNow();
			return;
		}

		// Coalesce burst chunks into a single write per animation frame (eliminating mid-frame DOM thrash)
		if (completedSyncFrame || !this.cancelFrame) {
			if (!this.cancelFrame) {
				this.cancelFrame = this.scheduleFrame(() => {
					this.cancelFrame = null;
					if (!this.inSyncUpdate) {
						this.flushNow();
					}
				});
			}
		}
	}

	flushNow() {
		if (this.disposed) return;
		if (this.cancelFrame) {
			this.cancelFrame();
			this.cancelFrame = null;
		}
		if (this.holdTimer) {
			clearTimeout(this.holdTimer);
			this.holdTimer = null;
		}
		if (this.chunks.length === 0) return;
		const payload = this.chunks.length === 1 ? this.chunks[0] : this.chunks.join('');
		this.chunks = [];
		this.bufferedChars = 0;
		this.lastFlushAt = typeof performance !== 'undefined' ? performance.now() : Date.now();
		this.onFlush(payload);
	}

	reset() {
		if (this.cancelFrame) {
			this.cancelFrame();
			this.cancelFrame = null;
		}
		if (this.holdTimer) {
			clearTimeout(this.holdTimer);
			this.holdTimer = null;
		}
		this.chunks = [];
		this.bufferedChars = 0;
		this.inSyncUpdate = false;
		this.syncTail = '';
	}

	dispose() {
		this.disposed = true;
		this.reset();
	}
}
