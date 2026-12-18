/**
 * Pure math & state machine for mouse highlight-dragging while scrolling in both:
 *  1. Normal scrollback buffers (`sh`, `bash`, `zsh`, inline CLIs): exact buffer-row
 *     anchoring + sub-line wheel accumulation + visible/off-screen `term.select()` params.
 *  2. Alternate-screen / SGR-wheel TUIs (`grok`, `claude`, `agy`, `vim`, `htop`, etc.):
 *     deterministic overlap-based scroll-region & shift detection (`detectAltScreenShift`)
 *     plus `AltScreenScrollStitcher`, which preserves lines scrolled off the top or bottom
 *     during a drag so the highlight stays glued to its anchor and copies the COMPLETE
 *     multi-screen range on release.
 */

export interface GridPoint {
	row: number;
	col: number;
}

export interface SelectionRangeParams {
	col: number;
	row: number;
	length: number;
}

export interface AltScreenShift {
	/** Positive = content shifted DOWN (viewport scrolled UP into earlier history).
	 *  Negative = content shifted UP (viewport scrolled DOWN into newer history). */
	shift: number;
	regionTop: number;
	regionBottom: number;
	matches: number;
}

export const DOM_DELTA_PIXEL = 0;
export const DOM_DELTA_LINE = 1;
export const DOM_DELTA_PAGE = 2;

/**
 * Convert a `WheelEvent` delta into whole terminal scroll lines, preserving
 * sub-line pixel remainder for smooth trackpads and precision wheels.
 * Negative return => scroll UP (earlier history); positive => scroll DOWN (newer history).
 */
export function accumulateWheelLines(
	deltaY: number,
	deltaMode: number,
	rowHeightPx: number,
	screenRows: number,
	remainderPx = 0
): { lines: number; remainder: number } {
	if (!Number.isFinite(deltaY) || deltaY === 0) {
		return { lines: 0, remainder: remainderPx };
	}
	if (deltaMode === DOM_DELTA_LINE) {
		const lines = deltaY > 0 ? Math.max(1, Math.round(deltaY)) : Math.min(-1, Math.round(deltaY));
		return { lines, remainder: 0 };
	}
	if (deltaMode === DOM_DELTA_PAGE) {
		const page = Math.max(1, screenRows - 1);
		const lines = Math.round(deltaY * page);
		return { lines: lines === 0 ? Math.sign(deltaY) : lines, remainder: 0 };
	}
	// Pixel mode: ~3 lines per standard 120px mouse wheel tick (stepPx ~ 36-40px)
	const stepPx = Math.max(24, Math.min(44, Math.max(12, rowHeightPx) * 2));
	const total = remainderPx + deltaY;
	const raw = total / stepPx;
	const lines = (raw >= 0 ? Math.floor(raw) : Math.ceil(raw)) || 0;
	const remainder = total - lines * stepPx;
	return { lines, remainder: remainder || 0 };
}

export function orderedCells(a: GridPoint, b: GridPoint): [GridPoint, GridPoint] {
	if (a.row < b.row || (a.row === b.row && a.col <= b.col)) {
		return [a, b];
	}
	return [b, a];
}

/**
 * Compute `(col, row, length)` arguments for `term.select(col, row, length)`
 * covering the inclusive cell span `[a .. b]` across a `cols`-wide grid.
 */
export function bufferSelectionParams(
	a: GridPoint,
	b: GridPoint,
	cols: number
): SelectionRangeParams | null {
	if (cols <= 0) return null;
	const [start, end] = orderedCells(a, b);
	const startCol = Math.max(0, Math.min(cols - 1, start.col));
	const endCol = Math.max(0, Math.min(cols - 1, end.col));
	const length = (end.row - start.row) * cols + (endCol - startCol) + 1;
	if (length <= 0) return null;
	return { col: startCol, row: start.row, length };
}

function isMeaningfulLine(line: string): boolean {
	return line.trim().length > 0;
}

/**
 * Detect how many lines an alternate-screen TUI scrolled between `prev` and `next`,
 * and automatically infer the scrolling region `[regionTop .. regionBottom]` even when
 * static header/footer bars contain dynamic counters or timers.
 *
 * Returns `null` when no confident scroll shift occurred (e.g. cursor blink or typing).
 */
export function detectAltScreenShift(
	prev: readonly string[],
	next: readonly string[],
	expectedDir: -1 | 0 | 1 = 0
): AltScreenShift | null {
	const n = prev.length;
	if (n < 3 || next.length !== n) return null;

	// Fast identical check
	let unchangedAll = true;
	for (let i = 0; i < n; i++) {
		if (prev[i] !== next[i]) {
			unchangedAll = false;
			break;
		}
	}
	if (unchangedAll) return null;

	const maxShift = Math.min(n - 2, 24);
	// Candidate directions: if expectedDir is -1 (scroll up -> content moves DOWN -> positive shift),
	// prioritize positive shifts; if +1 (scroll down -> content moves UP -> negative shift), prioritize negative.
	const dirs: Array<1 | -1> =
		expectedDir < 0 ? [1, -1] : expectedDir > 0 ? [-1, 1] : [1, -1];

	let best: {
		shift: number;
		regionTop: number;
		regionBottom: number;
		matches: number;
		score: number;
		spanLen: number;
	} | null = null;

	for (const sign of dirs) {
		for (let k = 1; k <= maxShift; k++) {
			let matches = 0;
			let blankMatches = 0;
			let firstSrc = -1;
			let lastSrc = -1;

			if (sign === 1) {
				// Content moved DOWN by k: prev[r] === next[r + k]
				for (let r = 0; r < n - k; r++) {
					if (prev[r] === next[r + k]) {
						if (isMeaningfulLine(prev[r])) {
							matches += 1;
							if (firstSrc === -1) firstSrc = r;
							lastSrc = r;
						} else {
							blankMatches += 1;
						}
					}
				}
			} else {
				// Content moved UP by k: prev[r] === next[r - k]
				for (let r = k; r < n; r++) {
					if (prev[r] === next[r - k]) {
						if (isMeaningfulLine(prev[r])) {
							matches += 1;
							if (firstSrc === -1) firstSrc = r;
							lastSrc = r;
						} else {
							blankMatches += 1;
						}
					}
				}
			}

			if (matches < 2 || firstSrc < 0 || lastSrc < firstSrc) continue;

			const regionTop = sign === 1 ? firstSrc : firstSrc - k;
			const regionBottom = sign === 1 ? lastSrc + k : lastSrc;
			if (regionTop < 0 || regionBottom >= n || regionBottom - regionTop < k) continue;

			// Count how many meaningful rows inside [regionTop .. regionBottom] did NOT move (k=0)
			// plus total meaningful rows in the band so cursor/status edits never false-trigger!
			let sameAtZero = 0;
			let bandNonEmpty = 0;
			for (let r = regionTop; r <= regionBottom; r++) {
				if (isMeaningfulLine(prev[r])) {
					bandNonEmpty += 1;
					if (prev[r] === next[r]) sameAtZero += 1;
				}
			}

			// Must beat stationary k=0 matches and cover a real share of the overlap band
			const overlapRows = regionBottom - regionTop + 1 - k;
			const minRequired = Math.max(2, Math.min(4, Math.ceil(Math.min(bandNonEmpty, overlapRows) * 0.45)));
			if (matches < minRequired) continue;
			if (matches <= sameAtZero) continue;

			// Slight preference for expected scroll direction and smaller k on exact ties
			const dirBonus = (expectedDir < 0 && sign === 1) || (expectedDir > 0 && sign === -1) ? 0.5 : 0;
			const score = matches + blankMatches * 0.05 + dirBonus - k * 0.01;
			const spanLen = regionBottom - regionTop + 1;

			if (!best || score > best.score || (score === best.score && matches > best.matches)) {
				best = {
					shift: sign * k,
					regionTop,
					regionBottom,
					matches,
					score,
					spanLen
				};
			}
		}
	}

	if (!best) return null;
	return {
		shift: best.shift,
		regionTop: best.regionTop,
		regionBottom: best.regionBottom,
		matches: best.matches
	};
}

/**
 * Stitches an alternate-screen TUI's visible frames during a mouse drag-scroll gesture
 * into a unified virtual transcript so:
 *  - The selection anchor stays glued to the exact line where `mousedown` began (never shifts upward!).
 *  - Lines scrolled off the top or bottom remain preserved in memory for full-range copy.
 *  - Visible selection coordinates repaint cleanly inside `[regionTop .. regionBottom]`.
 */
export class AltScreenScrollStitcher {
	private screenRows: number;
	private regionTop: number;
	private regionBottom: number;
	private regionLocked = false;
	private body: string[];
	private bodyTop = 0;
	private lastScreen: string[];
	private anchor: GridPoint;
	private cursor: GridPoint;
	public scrolled = false;

	constructor(initialScreen: readonly string[], anchorScreen: GridPoint) {
		this.screenRows = initialScreen.length;
		this.regionTop = 0;
		this.regionBottom = Math.max(0, initialScreen.length - 1);
		this.lastScreen = initialScreen.slice();
		this.body = initialScreen.slice();
		const clampedRow = Math.max(0, Math.min(this.regionBottom, anchorScreen.row));
		this.anchor = { row: clampedRow, col: Math.max(0, anchorScreen.col) };
		this.cursor = { row: clampedRow, col: Math.max(0, anchorScreen.col) };
	}

	private clampToRegion(screenRow: number): number {
		return Math.max(this.regionTop, Math.min(this.regionBottom, screenRow));
	}

	private screenRowToBodyRow(screenRow: number): number {
		const clamped = this.clampToRegion(screenRow);
		return this.bodyTop + (clamped - this.regionTop);
	}

	public setCursorScreen(screenRow: number, screenCol: number): void {
		this.cursor = {
			row: this.screenRowToBodyRow(screenRow),
			col: Math.max(0, screenCol)
		};
	}

	/**
	 * Process a freshly rendered screen frame from the TUI.
	 * Returns `true` if a scroll shift was detected and stitched.
	 */
	public onScreenUpdate(
		nextScreen: readonly string[],
		expectedDir: -1 | 0 | 1,
		cursorScreen?: GridPoint
	): boolean {
		if (nextScreen.length !== this.screenRows) {
			return false;
		}
		const detected = detectAltScreenShift(this.lastScreen, nextScreen, expectedDir);
		if (!detected) {
			// Refresh visible rows in place in case non-scrolling styling/text updated
			const regionHeight = this.regionBottom - this.regionTop + 1;
			for (let i = 0; i < regionHeight; i++) {
				if (this.bodyTop + i < this.body.length) {
					this.body[this.bodyTop + i] = nextScreen[this.regionTop + i];
				}
			}
			this.lastScreen = nextScreen.slice();
			if (cursorScreen) {
				this.setCursorScreen(cursorScreen.row, cursorScreen.col);
			}
			return false;
		}

		// On the very first detected scroll, lock the scroll region to exclude static TUI header/footer chrome
		if (!this.regionLocked) {
			this.regionTop = detected.regionTop;
			this.regionBottom = detected.regionBottom;
			this.regionLocked = true;
			this.body = this.lastScreen.slice(this.regionTop, this.regionBottom + 1);
			this.bodyTop = 0;
			const clampedAnchorScreen = this.clampToRegion(this.anchor.row);
			this.anchor = {
				row: clampedAnchorScreen - this.regionTop,
				col: this.anchor.col
			};
		} else {
			// If subsequent shifts discover a slightly wider scroll region (e.g. a blank row at top/bottom),
			// keep our locked region so body indexing stays 100% monotonic.
		}

		const regionHeight = this.regionBottom - this.regionTop + 1;
		const k = Math.abs(detected.shift);

		if (detected.shift > 0) {
			// Content moved DOWN by k => user scrolled UP into earlier history!
			if (this.bodyTop >= k) {
				this.bodyTop -= k;
			} else {
				const need = k - this.bodyTop;
				const prepended = nextScreen.slice(this.regionTop, this.regionTop + need);
				this.body.unshift(...prepended);
				this.anchor = { row: this.anchor.row + need, col: this.anchor.col };
				this.bodyTop = 0;
			}
			for (let i = 0; i < regionHeight; i++) {
				this.body[this.bodyTop + i] = nextScreen[this.regionTop + i];
			}
		} else {
			// Content moved UP by k => user scrolled DOWN into newer history!
			this.bodyTop += k;
			while (this.body.length < this.bodyTop + regionHeight) {
				this.body.push('');
			}
			for (let i = 0; i < regionHeight; i++) {
				this.body[this.bodyTop + i] = nextScreen[this.regionTop + i];
			}
		}

		this.lastScreen = nextScreen.slice();
		this.scrolled = true;

		if (cursorScreen) {
			this.setCursorScreen(cursorScreen.row, cursorScreen.col);
		}
		return true;
	}

	/**
	 * Compute the visible portion of `[anchor .. cursor]` in screen coordinates
	 * so xterm.js renders the exact live highlight over the scroll region.
	 */
	public visibleSelection(cols: number): SelectionRangeParams | null {
		if (cols <= 0) return null;
		const regionHeight = this.regionBottom - this.regionTop + 1;
		const visStartBody = this.bodyTop;
		const visEndBody = this.bodyTop + regionHeight - 1;
		const [start, end] = orderedCells(this.anchor, this.cursor);

		if (end.row < visStartBody || start.row > visEndBody) {
			return null;
		}

		const from: GridPoint =
			start.row < visStartBody
				? { row: this.regionTop, col: 0 }
				: { row: this.regionTop + (start.row - visStartBody), col: Math.min(cols - 1, start.col) };

		const to: GridPoint =
			end.row > visEndBody
				? { row: this.regionBottom, col: cols - 1 }
				: { row: this.regionTop + (end.row - visStartBody), col: Math.min(cols - 1, end.col) };

		return bufferSelectionParams(from, to, cols);
	}

	/**
	 * Extract the FULL stitched selection text across all virtual rows from
	 * `min(anchor, cursor)` to `max(anchor, cursor)`, including scrolled-off lines!
	 */
	public extractFullText(): string {
		if (this.body.length === 0) return '';
		const [start, end] = orderedCells(this.anchor, this.cursor);
		const firstRow = Math.max(0, Math.min(this.body.length - 1, start.row));
		const lastRow = Math.max(firstRow, Math.min(this.body.length - 1, end.row));

		if (firstRow === lastRow) {
			const line = this.body[firstRow] ?? '';
			return line.slice(start.col, end.col + 1).trimEnd();
		}

		const out: string[] = [];
		for (let r = firstRow; r <= lastRow; r++) {
			const line = this.body[r] ?? '';
			if (r === firstRow) {
				out.push(line.slice(start.col).trimEnd());
			} else if (r === lastRow) {
				out.push(line.slice(0, end.col + 1).trimEnd());
			} else {
				out.push(line.trimEnd());
			}
		}
		return out.join('\n');
	}

	public getStateSnapshot() {
		return {
			regionTop: this.regionTop,
			regionBottom: this.regionBottom,
			bodyLength: this.body.length,
			bodyTop: this.bodyTop,
			anchor: { ...this.anchor },
			cursor: { ...this.cursor },
			scrolled: this.scrolled
		};
	}
}
