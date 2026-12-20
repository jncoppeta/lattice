/**
 * Zero-latency native touch scrolling with UIScrollView/Android momentum fling physics
 * and rAF-paced SGR 1006 wheel delivery for both Terminal mode and Chat mode.
 *
 * Works across all three terminal scroll targets:
 *  1. Normal scrollback buffer (`sh`, `bash`, `zsh`, non-alt CLIs): direct sub-line
 *     accumulated `term.scrollLines()` with instant 0-frame response + inertial glide.
 *  2. Mouse-tracking TUIs (`opencode`, `codex`, `claude`, `grok`, `agy`, `vim`, `htop`):
 *     SGR 1006 mouse wheel sequences (`\x1b[<64;col;rowM` / `\x1b[<65;col;rowM`) targeted
 *     at the touched cell, with immediate first-step emission and rAF-paced fling bursts.
 *  3. Alternate-screen pagers without mouse tracking (`less`, `man`, `git log`):
 *     DEC Mode 1007 style Up/Down arrow steps.
 */

import type { Terminal } from '@xterm/xterm';

/** Only the finger's last N ms count toward release velocity (Android VelocityTracker horizon). */
export const FLING_HORIZON_MS = 100;
/** Finger stationary for >= 40ms before lift => no fling. */
export const FLING_STOPPED_MS = 40;
/** Minimum release speed (CSS px/ms) to trigger inertial glide. */
export const FLING_MIN_VELOCITY = 0.25;
/** Touch slop (CSS px) distinguishing a tap from a scroll drag. */
export const TOUCH_SCROLL_SLOP_PX = 6;
/** Maximum fling velocity (CSS px/ms). */
export const FLING_MAX_VELOCITY = 8;
/** Stop glide when velocity drops below this speed (CSS px/ms). */
export const FLING_STOP_VELOCITY = 0.025;
/** Velocity retention per millisecond (UIScrollView normal deceleration rate). */
export const FLING_DECELERATION = 0.998;
/** Cap per-frame dt so a backgrounded tab never jumps the whole glide. */
const FLING_MAX_FRAME_MS = 50;

export const TOUCH_WHEEL_REPORTS_PER_FRAME = 6;
export const TOUCH_WHEEL_QUEUE_LIMIT = 64;

export interface FrameClock {
	request(callback: () => void): number;
	cancel(handle: number): void;
}

const browserFrames: FrameClock = {
	request: (cb) => requestAnimationFrame(() => cb()),
	cancel: (id) => cancelAnimationFrame(id)
};

export interface VelocityTracker {
	reset(): void;
	add(time: number, position: number): void;
	release(time: number): number;
}

export function createVelocityTracker(): VelocityTracker {
	let samples: Array<{ time: number; position: number }> = [];
	let reach = 0;
	let heading = 0;
	let pivot: { time: number; position: number } | undefined;

	return {
		reset() {
			samples = [];
			reach = 0;
			heading = 0;
			pivot = undefined;
		},
		add(time, position) {
			if (!Number.isFinite(time) || !Number.isFinite(position)) return;
			reach = Math.max(reach, Math.abs(position));
			const last = samples.at(-1);
			const step = last ? Math.sign(position - last.position) : 0;
			if (last && step !== 0) {
				if (heading === 0) heading = step;
				else if (step === heading) pivot = undefined;
				else pivot ??= last;
			}
			samples.push({ time, position });
			if (pivot && Math.abs(position - pivot.position) >= TOUCH_SCROLL_SLOP_PX) {
				const idx = samples.indexOf(pivot);
				samples = idx >= 0 ? samples.slice(idx) : [pivot, ...samples];
				heading = step;
				pivot = undefined;
			}
			while (samples.length > 2 && time - samples[1].time > FLING_HORIZON_MS) {
				samples.shift();
			}
		},
		release(time) {
			const last = samples.at(-1);
			if (!last || !Number.isFinite(time) || time - last.time > FLING_STOPPED_MS || reach < TOUCH_SCROLL_SLOP_PX) {
				return 0;
			}
			const first =
				samples.find((s) => last.time - s.time <= FLING_HORIZON_MS && s !== last) ?? samples.at(-2);
			if (!first) return 0;
			const elapsed = Math.max(1, last.time - first.time);
			const velocity = (last.position - first.position) / elapsed;
			if (Math.abs(velocity) < FLING_MIN_VELOCITY) return 0;
			return Math.sign(velocity) * Math.min(FLING_MAX_VELOCITY, Math.abs(velocity));
		}
	};
}

export function flingStep(velocity: number, elapsed: number): { travel: number; velocity: number } {
	if (!Number.isFinite(velocity) || !(elapsed > 0)) {
		return { travel: 0, velocity: Number.isFinite(velocity) ? velocity : 0 };
	}
	const kept = FLING_DECELERATION ** elapsed;
	return {
		travel: (velocity * (kept - 1)) / Math.log(FLING_DECELERATION),
		velocity: velocity * kept
	};
}

export function consumeScrollSteps(
	accumulatedPx: number,
	stepPx: number
): { steps: number; remainder: number } {
	const unit = Math.max(4, stepPx);
	const raw = accumulatedPx / unit;
	const steps = raw >= 0 ? Math.floor(raw) : Math.ceil(raw);
	return { steps, remainder: accumulatedPx - steps * unit };
}

/**
 * Encode an SGR 1006 mouse wheel event at 0-based terminal `(col, row)`.
 * `direction < 0` scrolls UP (earlier history, button 64); `direction > 0` scrolls DOWN (newer history, button 65).
 */
export function encodeSgrWheel(col: number, row: number, direction: -1 | 1): string {
	const btn = direction < 0 ? 64 : 65;
	const c = Math.max(1, Math.floor(col) + 1);
	const r = Math.max(1, Math.floor(row) + 1);
	return `\x1b[<${btn};${c};${r}M`;
}

export interface TouchScrollTarget {
	emit(direction: -1 | 1): void;
	allowed(): boolean;
}

export interface TouchWheelPacer {
	push(steps: number, target: TouchScrollTarget, immediateFirst?: boolean): void;
	cancel(): void;
	dispose(): void;
	readonly pending: number;
}

export function createTouchWheelPacer(frames: FrameClock = browserFrames): TouchWheelPacer {
	const queue: Array<{ dir: -1 | 1; target: TouchScrollTarget }> = [];
	let frame: number | null = null;
	let disposed = false;

	const onFrame = () => {
		frame = null;
		let sent = 0;
		while (queue.length > 0 && sent < TOUCH_WHEEL_REPORTS_PER_FRAME) {
			const item = queue.shift()!;
			if (!item.target.allowed()) {
				queue.length = 0;
				break;
			}
			sent += 1;
			item.target.emit(item.dir);
		}
		if (!disposed && queue.length > 0 && frame === null) {
			frame = frames.request(onFrame);
		}
	};

	return {
		push(steps, target, immediateFirst = false) {
			if (disposed || steps === 0 || !Number.isFinite(steps)) return;
			const dir = (steps < 0 ? -1 : 1) as -1 | 1;
			let remaining = Math.abs(Math.trunc(steps));
			// Emit the very first step synchronously during active touch drag for zero-frame latency!
			if (immediateFirst && queue.length === 0 && remaining > 0 && target.allowed()) {
				target.emit(dir);
				remaining -= 1;
			}
			for (let i = 0; i < remaining; i++) {
				if (queue.length >= TOUCH_WHEEL_QUEUE_LIMIT) break;
				queue.push({ dir, target });
			}
			if (queue.length > 0 && frame === null) {
				frame = frames.request(onFrame);
			}
		},
		cancel() {
			queue.length = 0;
			if (frame !== null) {
				frames.cancel(frame);
				frame = null;
			}
		},
		dispose() {
			disposed = true;
			queue.length = 0;
			if (frame !== null) {
				frames.cancel(frame);
				frame = null;
			}
		},
		get pending() {
			return queue.length;
		}
	};
}

export interface TouchFling {
	start(velocity: number, onTravel: (pixels: number) => boolean, onDone: () => void): void;
	cancel(): void;
	dispose(): void;
	readonly active: boolean;
}

export function createTouchFling(
	frames: FrameClock = browserFrames,
	now: () => number = () => performance.now()
): TouchFling {
	let frame: number | null = null;
	let disposed = false;
	let glide: {
		velocity: number;
		at: number;
		onTravel: (pixels: number) => boolean;
		onDone: () => void;
	} | null = null;

	const stop = () => {
		glide = null;
		if (frame !== null) {
			frames.cancel(frame);
			frame = null;
		}
	};

	const onFrame = () => {
		frame = null;
		const cur = glide;
		if (!cur) return;
		const at = now();
		const dt = Math.min(FLING_MAX_FRAME_MS, Math.max(0, at - cur.at));
		const step = flingStep(cur.velocity, dt);
		cur.velocity = step.velocity;
		cur.at = at;
		if (!cur.onTravel(step.travel)) {
			if (glide === cur) stop();
			return;
		}
		if (glide !== cur) return;
		if (Math.abs(cur.velocity) < FLING_STOP_VELOCITY) {
			glide = null;
			cur.onDone();
			return;
		}
		if (!disposed) {
			frame = frames.request(onFrame);
		}
	};

	return {
		start(velocity, onTravel, onDone) {
			stop();
			if (disposed || !Number.isFinite(velocity) || Math.abs(velocity) < FLING_STOP_VELOCITY) {
				if (!disposed) onDone();
				return;
			}
			glide = { velocity, at: now(), onTravel, onDone };
			frame = frames.request(onFrame);
		},
		cancel: stop,
		dispose() {
			disposed = true;
			stop();
		},
		get active() {
			return glide !== null;
		}
	};
}

export type TouchScrollRoute = 'buffer' | 'mouse-wheel' | 'alt-keys';

export interface TouchScrollOptions {
	sendInput: (data: string) => void;
	isActive: () => boolean;
	getProgram?: () => string;
	onScrollSteps?: (route: TouchScrollRoute, steps: number) => void;
}

export interface TouchScrollController {
	cancel(): void;
	scrollToBottom(remoteScrollUpSteps: number): boolean;
	dispose(): void;
}

const PLAIN_SHELL_PROGRAMS = new Set(['', 'sh', 'bash', 'zsh', 'fish', 'dash', 'ash', 'ksh', 'csh', 'tcsh', 'shell']);

export function isPlainShellProgram(program = ''): boolean {
	return PLAIN_SHELL_PROGRAMS.has(String(program || '').trim().toLowerCase());
}

export function resolveTouchScrollRoute(term: Terminal, program = ''): TouchScrollRoute {
	const bufType = term.buffer?.active?.type ?? 'normal';
	// Never inject SGR mouse wheel sequences into a plain shell on the normal screen,
	// even if a recently exited TUI left stale mouse tracking enabled for a frame.
	if (bufType === 'normal' && isPlainShellProgram(program)) {
		return 'buffer';
	}
	if (term.modes.mouseTrackingMode !== 'none') {
		return 'mouse-wheel';
	}
	if (bufType === 'alternate') {
		return 'alt-keys';
	}
	return 'buffer';
}

export interface JumpToBottomPlan {
	scrollLocalBuffer: boolean;
	sendMode: 'none' | 'mouse-wheel' | 'alt-keys';
	steps: number;
}

/**
 * Decide safely what "Jump to bottom" should do given the terminal's LIVE state at click time.
 * Re-validates `resolveTouchScrollRoute` so exiting a TUI back to a shell can NEVER blast
 * raw SGR wheel bytes (`\x1b[<65;col;rowM`) into a shell prompt.
 */
export function resolveJumpToBottomPlan(
	term: Terminal,
	program = '',
	remoteScrollUpSteps = 0
): JumpToBottomPlan {
	const buf = term.buffer?.active;
	const scrollLocalBuffer = Boolean(buf && buf.viewportY < buf.baseY);
	const route = resolveTouchScrollRoute(term, program);
	if (route === 'buffer' || remoteScrollUpSteps <= 0) {
		return { scrollLocalBuffer, sendMode: 'none', steps: 0 };
	}
	const steps =
		route === 'mouse-wheel'
			? Math.min(48, Math.max(6, Math.trunc(remoteScrollUpSteps) + 4))
			: Math.min(32, Math.max(6, Math.trunc(remoteScrollUpSteps) + 4));
	return { scrollLocalBuffer, sendMode: route, steps };
}

export function attachTerminalTouchScroll(
	host: HTMLElement,
	term: Terminal,
	opts: TouchScrollOptions
): TouchScrollController {
	const velocity = createVelocityTracker();
	const fling = createTouchFling();
	const pacer = createTouchWheelPacer();

	let tracking = false;
	let dragging = false;
	let startX = 0;
	let startY = 0;
	let lastY = 0;
	let travelY = 0;
	let remainderPx = 0;
	let touchCol = 0;
	let touchRow = 0;
	let activeRoute: TouchScrollRoute = 'buffer';

	const getCellHeight = (): number => {
		const coreCellH = Number(
			(
				term as unknown as {
					_core?: { _renderService?: { dimensions?: { css?: { cell?: { height?: number } } } } };
				}
			)._core?._renderService?.dimensions?.css?.cell?.height || 0
		);
		if (coreCellH > 4) return coreCellH;
		const screen = term.element?.querySelector('.xterm-screen');
		if (screen && term.rows > 0) {
			const h = screen.getBoundingClientRect().height / term.rows;
			if (h > 4) return h;
		}
		return Math.max(12, Math.round((term.options.fontSize || 13) * 1.25));
	};

	const cellAtPoint = (clientX: number, clientY: number): { col: number; row: number } => {
		const screen = term.element?.querySelector('.xterm-screen') ?? host;
		const rect = screen.getBoundingClientRect();
		const colW = rect.width / Math.max(1, term.cols);
		const rowH = rect.height / Math.max(1, term.rows);
		return {
			col: Math.max(0, Math.min(term.cols - 1, Math.floor((clientX - rect.left) / colW))),
			row: Math.max(0, Math.min(term.rows - 1, Math.floor((clientY - rect.top) / rowH)))
		};
	};

	const stepPxForRoute = (route: TouchScrollRoute): number => {
		const cellH = getCellHeight();
		// Normal buffer scrolls 1:1 with finger pixels per row; SGR wheel events typically scroll ~2-3 rows in TUIs
		return route === 'buffer' ? cellH : Math.max(16, cellH * 1.8);
	};

	const dispatchSteps = (route: TouchScrollRoute, steps: number, immediateFirst: boolean) => {
		if (steps === 0) return;
		if (route === 'buffer') {
			term.scrollLines(steps);
			opts.onScrollSteps?.(route, steps);
			return;
		}
		const col = touchCol;
		const row = touchRow;
		pacer.push(
			steps,
			{
				allowed: () => opts.isActive() && resolveTouchScrollRoute(term, opts.getProgram?.() || '') === route,
				emit: (dir) => {
					if (route === 'mouse-wheel') {
						opts.sendInput(encodeSgrWheel(col, row, dir));
					} else {
						const appCursor = term.modes.applicationCursorKeysMode;
						const seq = dir < 0 ? (appCursor ? '\x1bOA' : '\x1b[A') : appCursor ? '\x1bOB' : '\x1b[B';
						opts.sendInput(seq);
					}
					opts.onScrollSteps?.(route, dir);
				}
			},
			immediateFirst
		);
	};

	const cancel = () => {
		tracking = false;
		dragging = false;
		remainderPx = 0;
		travelY = 0;
		velocity.reset();
		fling.cancel();
		pacer.cancel();
		delete host.dataset.touchScrolling;
	};

	const onTouchStart = (event: TouchEvent) => {
		if (!opts.isActive()) return;
		// Tapping while a momentum glide is running stops the glide cleanly without raising the soft keyboard
		if (fling.active) {
			event.preventDefault();
			fling.cancel();
			pacer.cancel();
			delete host.dataset.touchScrolling;
		}
		if (event.touches.length !== 1) {
			cancel();
			return;
		}
		const touch = event.touches[0];
		tracking = true;
		dragging = false;
		startX = touch.clientX;
		startY = touch.clientY;
		lastY = touch.clientY;
		travelY = 0;
		remainderPx = 0;
		velocity.reset();
		velocity.add(event.timeStamp, 0);
		const cell = cellAtPoint(touch.clientX, touch.clientY);
		touchCol = cell.col;
		touchRow = cell.row;
		activeRoute = resolveTouchScrollRoute(term, opts.getProgram?.() || '');
	};

	const onTouchMove = (event: TouchEvent) => {
		if (!tracking || event.touches.length !== 1) return;
		const touch = event.touches[0];
		const dx = touch.clientX - startX;
		const dyTotal = touch.clientY - startY;

		if (!dragging) {
			if (Math.hypot(dx, dyTotal) < TOUCH_SCROLL_SLOP_PX) return;
			// If mostly horizontal swipe, yield to horizontal gestures
			if (Math.abs(dx) > Math.abs(dyTotal) * 1.5) {
				tracking = false;
				return;
			}
			dragging = true;
			host.dataset.touchScrolling = activeRoute;
			lastY = touch.clientY;
		}

		// Prevent browser page bounce / pull-to-refresh while scrolling inside the terminal
		if (event.cancelable) event.preventDefault();

		// Positive delta => finger moved UP => scroll DOWN (towards newer content)
		// Negative delta => finger moved DOWN => scroll UP (towards older content)
		const delta = lastY - touch.clientY;
		lastY = touch.clientY;
		const cell = cellAtPoint(touch.clientX, touch.clientY);
		touchCol = cell.col;
		touchRow = cell.row;

		const nextRoute = resolveTouchScrollRoute(term, opts.getProgram?.() || '');
		if (nextRoute !== activeRoute) {
			activeRoute = nextRoute;
			host.dataset.touchScrolling = activeRoute;
			remainderPx = 0;
			travelY = 0;
			velocity.reset();
			velocity.add(event.timeStamp, 0);
		}

		travelY += delta;
		velocity.add(event.timeStamp, travelY);

		const { steps, remainder } = consumeScrollSteps(remainderPx + delta, stepPxForRoute(activeRoute));
		remainderPx = remainder;
		if (steps !== 0) {
			dispatchSteps(activeRoute, steps, true);
		}
	};

	const onTouchEnd = (event: TouchEvent) => {
		if (!tracking) return;
		const wasDragging = dragging;
		const route = activeRoute;
		let leftPx = remainderPx;
		tracking = false;
		dragging = false;
		remainderPx = 0;

		if (!wasDragging || event.type !== 'touchend') {
			delete host.dataset.touchScrolling;
			return;
		}

		const releaseVelocity = velocity.release(event.timeStamp);
		if (releaseVelocity === 0) {
			delete host.dataset.touchScrolling;
			return;
		}

		fling.start(
			releaseVelocity,
			(pixels) => {
				if (!opts.isActive() || resolveTouchScrollRoute(term, opts.getProgram?.() || '') !== route) {
					delete host.dataset.touchScrolling;
					return false;
				}
				const { steps, remainder } = consumeScrollSteps(leftPx + pixels, stepPxForRoute(route));
				leftPx = remainder;
				if (steps !== 0) {
					dispatchSteps(route, steps, false);
				}
				return true;
			},
			() => {
				delete host.dataset.touchScrolling;
			}
		);
	};

	host.addEventListener('touchstart', onTouchStart, { passive: false });
	host.addEventListener('touchmove', onTouchMove, { passive: false });
	host.addEventListener('touchend', onTouchEnd, { passive: true });
	host.addEventListener('touchcancel', onTouchEnd, { passive: true });

	const scrollToBottom = (remoteScrollUpSteps: number): boolean => {
		cancel();
		const plan = resolveJumpToBottomPlan(term, opts.getProgram?.() || '', remoteScrollUpSteps);
		if (plan.scrollLocalBuffer) {
			term.scrollToBottom();
		}
		if (plan.sendMode === 'none' || plan.steps <= 0) {
			return false;
		}
		touchCol = Math.max(0, Math.floor(term.cols / 2));
		touchRow = Math.max(0, Math.floor(term.rows / 2));
		dispatchSteps(plan.sendMode, plan.steps, true);
		return true;
	};

	return {
		cancel,
		scrollToBottom,
		dispose: () => {
			cancel();
			fling.dispose();
			pacer.dispose();
			host.removeEventListener('touchstart', onTouchStart);
			host.removeEventListener('touchmove', onTouchMove);
			host.removeEventListener('touchend', onTouchEnd);
			host.removeEventListener('touchcancel', onTouchEnd);
		}
	};
}
