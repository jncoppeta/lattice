import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import {
	accumulateWheelLines,
	AltScreenScrollStitcher,
	bufferSelectionParams,
	detectAltScreenShift,
	DOM_DELTA_LINE,
	DOM_DELTA_PAGE,
	DOM_DELTA_PIXEL
} from '../src/lib/terminal/drag-scroll.ts';

function makeMockTuiFrame(allLines, offset, rows = 20, headerExtra = '') {
	const out = [`=== MOCK TUI offset=${offset} ${headerExtra} ===`];
	const bodyRows = rows - 2;
	for (let r = 0; r < bodyRows; r++) {
		out.push(allLines[offset + r] ?? '');
	}
	out.push(`> prompt timer=${offset}s`);
	return out;
}

describe('drag-scroll wheel accumulator & buffer selection math', () => {
	it('converts pixel, line, and page wheel events cleanly with remainder accumulation', () => {
		// Standard 120px notch at 18px row height -> ~3 lines
		const notch = accumulateWheelLines(-120, DOM_DELTA_PIXEL, 18, 36, 0);
		assert.equal(notch.lines, -3);
		assert.equal(Math.abs(notch.remainder) < 40, true);

		// Small trackpad deltas accumulate across events before stepping
		const t1 = accumulateWheelLines(-15, DOM_DELTA_PIXEL, 18, 36, 0);
		assert.equal(t1.lines, 0);
		const t2 = accumulateWheelLines(-15, DOM_DELTA_PIXEL, 18, 36, t1.remainder);
		assert.equal(t2.lines, 0);
		const t3 = accumulateWheelLines(-15, DOM_DELTA_PIXEL, 18, 36, t2.remainder);
		assert.equal(t3.lines, -1);

		// Line & page modes
		assert.equal(accumulateWheelLines(3, DOM_DELTA_LINE, 18, 36, 0).lines, 3);
		assert.equal(accumulateWheelLines(-1, DOM_DELTA_PAGE, 18, 30, 0).lines, -29);
	});

	it('computes exact multi-line xterm.select params in both forward and backward drag directions', () => {
		// Dragging UPWARD from row 118 col 30 to row 85 col 4 on 80-col grid
		const p = bufferSelectionParams({ row: 118, col: 30 }, { row: 85, col: 4 }, 80);
		assert.deepEqual(p, {
			col: 4,
			row: 85,
			length: (118 - 85) * 80 + (30 - 4) + 1
		});

		// Dragging DOWNWARD from row 10 col 2 to row 12 col 10 on 80-col grid
		const p2 = bufferSelectionParams({ row: 10, col: 2 }, { row: 12, col: 10 }, 80);
		assert.deepEqual(p2, {
			col: 2,
			row: 10,
			length: 2 * 80 + (10 - 2) + 1
		});
	});
});

describe('AltScreenScrollStitcher & detectAltScreenShift', () => {
	const corpus = Array.from(
		{ length: 140 },
		(_, i) => `TUI_ROW_${String(i + 1).padStart(3, '0')} | alpha beta gamma line #${i + 1}`
	);

	it('detects upward and downward scroll shifts even with dynamic header/footer chrome', () => {
		const f1 = makeMockTuiFrame(corpus, 100, 22, 't=1');
		const f2 = makeMockTuiFrame(corpus, 97, 22, 't=2');
		const up = detectAltScreenShift(f1, f2, -1);
		assert.ok(up, 'expected upward scroll shift detection');
		assert.equal(up.shift, 3);
		assert.equal(up.regionTop, 1);
		assert.equal(up.regionBottom, 20);

		const f3 = makeMockTuiFrame(corpus, 103, 22, 't=3');
		const down = detectAltScreenShift(f2, f3, 1);
		assert.ok(down, 'expected downward scroll shift detection');
		assert.equal(down.shift, -6);
		assert.equal(down.regionTop, 1);
		assert.equal(down.regionBottom, 20);

		// Stationary screen with only timer/header change must NOT false-trigger
		const fSame = makeMockTuiFrame(corpus, 103, 22, 't=99');
		assert.equal(detectAltScreenShift(f3, fSame, 0), null);
	});

	it('keeps anchor glued and stitches scrolled-off lines across multi-page upward drag-scroll', () => {
		const rows = 22; // regionTop=1..regionBottom=20 (20 body rows)
		const initial = makeMockTuiFrame(corpus, 100, rows, '0');
		// Anchor at screen row 18 (corpus[100 + 17] = TUI_ROW_118), col 20
		const stitcher = new AltScreenScrollStitcher(initial, { row: 18, col: 20 });
		stitcher.setCursorScreen(6, 0); // corpus[100 + 5] = TUI_ROW_106

		// Scroll UP 8 times by 3 lines each (offset 100 -> 76): anchor TUI_ROW_118 scrolls OFF bottom!
		let offset = 100;
		for (let step = 1; step <= 8; step++) {
			offset -= 3;
			const frame = makeMockTuiFrame(corpus, offset, rows, String(step));
			const shifted = stitcher.onScreenUpdate(frame, -1, { row: 6, col: 0 });
			assert.equal(shifted, true);
		}

		// Visible selection should span from cursor screen row 6 all the way to regionBottom (row 20)
		const vis = stitcher.visibleSelection(80);
		assert.ok(vis);
		assert.equal(vis.row, 6);
		assert.equal(vis.col, 0);
		assert.equal(vis.length, (20 - 6) * 80 + 80);

		// Extracted text must contain EVERY SINGLE LINE from TUI_ROW_082 (offset 76 + row 5) through TUI_ROW_118 (col 0..20)!
		const full = stitcher.extractFullText();
		const lines = full.split('\n');
		assert.equal(lines.length, 37);
		assert.ok(lines[0].startsWith('TUI_ROW_082 |'), `unexpected first line: ${lines[0]}`);
		assert.ok(lines.at(-1).startsWith('TUI_ROW_118 |'), `unexpected last line: ${lines.at(-1)}`);
		assert.equal(lines.at(-1).length, 21); // col 0..20 inclusive

		// Scrolling BACK DOWN 3 lines shrinks the selection cleanly without duplicating lines
		offset += 3;
		const backFrame = makeMockTuiFrame(corpus, offset, rows, 'back');
		assert.equal(stitcher.onScreenUpdate(backFrame, 1, { row: 6, col: 0 }), true);
		const shrunk = stitcher.extractFullText().split('\n');
		assert.equal(shrunk.length, 34);
		assert.ok(shrunk[0].startsWith('TUI_ROW_085 |'));
		assert.ok(shrunk.at(-1).startsWith('TUI_ROW_118 |'));
	});

	it('stitches multi-page downward drag-scroll cleanly', () => {
		const rows = 22;
		const initial = makeMockTuiFrame(corpus, 20, rows, '0');
		// Anchor at screen row 3 (corpus[20 + 2] = TUI_ROW_023), col 0
		const stitcher = new AltScreenScrollStitcher(initial, { row: 3, col: 0 });
		stitcher.setCursorScreen(15, 25);

		let offset = 20;
		for (let step = 1; step <= 6; step++) {
			offset += 3;
			const frame = makeMockTuiFrame(corpus, offset, rows, String(step));
			assert.equal(stitcher.onScreenUpdate(frame, 1, { row: 15, col: 25 }), true);
		}

		// Anchor TUI_ROW_023 scrolled off the top, cursor is at corpus[38 + 14] = TUI_ROW_053
		const vis = stitcher.visibleSelection(80);
		assert.ok(vis);
		assert.equal(vis.row, 1); // clamped to regionTop
		assert.equal(vis.col, 0);

		const lines = stitcher.extractFullText().split('\n');
		assert.equal(lines.length, 31);
		assert.ok(lines[0].startsWith('TUI_ROW_023 |'), `unexpected first line: ${lines[0]}`);
		assert.ok(lines.at(-1).startsWith('TUI_ROW_053 |'), `unexpected last line: ${lines.at(-1)}`);
	});
});

import {
	remapAnsiForLightMode,
	remapBgRgbForLight,
	remapFgRgbForLight
} from '../src/lib/terminal/light-mode.ts';

describe('Light Mode terminal surface parity', () => {
	it('TerminalPane switches terminal surface to light for all harnesses and enables minimumContrastRatio', () => {
		const src = fs.readFileSync(
			path.resolve(import.meta.dirname, '../src/lib/components/TerminalPane.svelte'),
			'utf8'
		);
		assert.match(src, /let useDarkTerminal = \$derived\(lattice\.theme === 'dark'\);/);
		assert.doesNotMatch(src, /pane\.harness !== 'terminal'/);
		assert.match(src, /minimumContrastRatio:\s*useDarkTerminalRef \? 1 : 4\.5/);
		assert.match(src, /term\.options\.minimumContrastRatio = mode === 'light' \? 4\.5 : 1;/);
		assert.match(src, /remapAnsiForLightMode/);
	});

	it('remaps dark TrueColor TUI backgrounds and light foregrounds for crisp Light Mode readability', () => {
		// Grok Build dark canvas rgb(20,20,20) -> pure white #ffffff
		assert.deepEqual(remapBgRgbForLight(20, 20, 20), [255, 255, 255]);
		// Grok Build card rgb(36,36,36) -> subtle light gray card (~241)
		const card = remapBgRgbForLight(36, 36, 36);
		assert.ok(card[0] >= 235 && card[0] <= 246 && card[0] === card[1] && card[1] === card[2]);
		// Bright white foreground rgb(225,225,225) -> crisp dark ink (~30)
		const ink = remapFgRgbForLight(225, 225, 225);
		assert.ok(ink[0] <= 40 && ink[0] === ink[1]);
		// ANSI chunk remapping preserves text and transforms SGR 48;2 / 38;2 / 40
		const remapped = remapAnsiForLightMode('\x1b[0;38;2;225;225;225;48;2;20;20;20mHello\x1b[40m World\x1b[0m');
		assert.ok(remapped.includes('48;2;255;255;255'));
		assert.ok(remapped.includes('\x1b[49m'));
		assert.ok(remapped.includes('Hello') && remapped.includes('World'));
	});
});
