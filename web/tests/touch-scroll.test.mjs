import assert from 'node:assert/strict';
import test from 'node:test';
import {
	consumeScrollSteps,
	createTouchFling,
	createTouchWheelPacer,
	createVelocityTracker,
	encodeSgrWheel,
	flingStep,
	resolveJumpToBottomPlan,
	resolveTouchScrollRoute
} from '../src/lib/terminal/touch-scroll.ts';

test('encodeSgrWheel encodes 1-based SGR 1006 wheel up (64) and wheel down (65)', () => {
	assert.equal(encodeSgrWheel(0, 0, -1), '\x1b[<64;1;1M');
	assert.equal(encodeSgrWheel(14, 7, 1), '\x1b[<65;15;8M');
});

test('consumeScrollSteps accumulates sub-line pixels cleanly in both directions', () => {
	let acc = 0;
	let total = 0;
	for (let i = 0; i < 4; i++) {
		const res = consumeScrollSteps(acc + 10, 16);
		total += res.steps;
		acc = res.remainder;
	}
	assert.equal(total, 2);
	assert.equal(acc, 8);

	const up = consumeScrollSteps(-35, 16);
	assert.equal(up.steps, -2);
	assert.equal(up.remainder, -3);
});

test('createVelocityTracker computes fling velocity and ignores stationary lifts', () => {
	const vt = createVelocityTracker();
	vt.add(100, 0);
	vt.add(120, 40);
	vt.add(140, 100);
	const v = vt.release(145);
	assert.ok(v > 1.5, `expected strong positive velocity, got ${v}`);

	// Stationary hold > 40ms cancels fling
	assert.equal(vt.release(200), 0);
});

test('createTouchWheelPacer emits first step immediately and paces bursts across frames', () => {
	const callbacks = [];
	const clock = {
		request: (cb) => {
			callbacks.push(cb);
			return callbacks.length;
		},
		cancel: () => {}
	};
	const emitted = [];
	const pacer = createTouchWheelPacer(clock);
	pacer.push(
		8,
		{
			allowed: () => true,
			emit: (dir) => emitted.push(dir)
		},
		true
	);
	// First step fires synchronously for 0ms drag latency
	assert.equal(emitted.length, 1);
	assert.equal(pacer.pending, 7);

	// Next frame emits 6 more
	callbacks.shift()();
	assert.equal(emitted.length, 7);
	assert.equal(pacer.pending, 1);

	// Final frame drains the last step
	callbacks.shift()();
	assert.equal(emitted.length, 8);
	assert.equal(pacer.pending, 0);
});

test('createTouchFling decays smoothly with UIScrollView physics and stops cleanly', () => {
	const step = flingStep(2.0, 16);
	assert.ok(step.travel > 30 && step.travel < 33);
	assert.ok(step.velocity < 2.0 && step.velocity > 1.9);

	let nowMs = 0;
	const callbacks = [];
	const clock = {
		request: (cb) => {
			callbacks.push(cb);
			return callbacks.length;
		},
		cancel: () => {}
	};
	const fling = createTouchFling(clock, () => nowMs);
	let totalTravel = 0;
	let done = false;
	fling.start(
		1.5,
		(px) => {
			totalTravel += px;
			return true;
		},
		() => {
			done = true;
		}
	);
	let frames = 0;
	while (!done && callbacks.length > 0 && frames < 200) {
		nowMs += 16;
		frames++;
		callbacks.shift()();
	}
	assert.equal(done, true);
	assert.ok(totalTravel > 500, `expected smooth momentum travel > 500px, got ${totalTravel}`);
});

test('resolveTouchScrollRoute and resolveJumpToBottomPlan never leak SGR mouse bytes into shells or non-mouse buffers', () => {
	// Active mouse-tracked TUI on alternate screen -> mouse-wheel
	const activeTui = {
		modes: { mouseTrackingMode: 'any' },
		buffer: { active: { type: 'alternate', baseY: 0, viewportY: 0 } }
	};
	assert.equal(resolveTouchScrollRoute(activeTui, 'opencode'), 'mouse-wheel');
	assert.deepEqual(resolveJumpToBottomPlan(activeTui, 'opencode', 12), {
		scrollLocalBuffer: false,
		sendMode: 'mouse-wheel',
		steps: 16
	});

	// Normal buffer with scrollback on shell -> buffer only
	const shellScrolled = {
		modes: { mouseTrackingMode: 'none' },
		buffer: { active: { type: 'normal', baseY: 120, viewportY: 40 } }
	};
	assert.equal(resolveTouchScrollRoute(shellScrolled, 'sh'), 'buffer');
	assert.deepEqual(resolveJumpToBottomPlan(shellScrolled, 'sh', 25), {
		scrollLocalBuffer: true,
		sendMode: 'none',
		steps: 0
	});

	// Alternate screen without mouse tracking (e.g. less) -> alt-keys
	const altNoMouse = {
		modes: { mouseTrackingMode: 'none' },
		buffer: { active: { type: 'alternate', baseY: 0, viewportY: 0 } }
	};
	assert.equal(resolveTouchScrollRoute(altNoMouse, 'less'), 'alt-keys');
	assert.deepEqual(resolveJumpToBottomPlan(altNoMouse, 'less', 10), {
		scrollLocalBuffer: false,
		sendMode: 'alt-keys',
		steps: 14
	});

	// Regression: Codex exiting to bash (normal buffer, mouseTrackingMode === 'none', baseY === 0)
	// MUST NEVER synthesize SGR mouse wheel (`65;col;rowM`), even if pane.agent still says 'codex'!
	const codexNormalNoMouse = {
		modes: { mouseTrackingMode: 'none' },
		buffer: { active: { type: 'normal', baseY: 0, viewportY: 0 } }
	};
	assert.equal(resolveTouchScrollRoute(codexNormalNoMouse, 'codex'), 'buffer');
	assert.deepEqual(resolveJumpToBottomPlan(codexNormalNoMouse, 'codex', 30), {
		scrollLocalBuffer: false,
		sendMode: 'none',
		steps: 0
	});

	// Regression: stale mouseTrackingMode on a plain shell prompt MUST still refuse SGR injection!
	const staleShellMouse = {
		modes: { mouseTrackingMode: 'drag' },
		buffer: { active: { type: 'normal', baseY: 0, viewportY: 0 } }
	};
	assert.equal(resolveTouchScrollRoute(staleShellMouse, 'bash'), 'buffer');
	assert.deepEqual(resolveJumpToBottomPlan(staleShellMouse, 'bash', 20), {
		scrollLocalBuffer: false,
		sendMode: 'none',
		steps: 0
	});

	// Regression: paced Jump-to-Bottom aborts immediately if TUI exits mid-burst
	const callbacks = [];
	const clock = {
		request: (cb) => {
			callbacks.push(cb);
			return callbacks.length;
		},
		cancel: () => {}
	};
	let tuiStillAlive = true;
	const sent = [];
	const pacer = createTouchWheelPacer(clock);
	pacer.push(
		24,
		{
			allowed: () => tuiStillAlive,
			emit: (dir) => sent.push(dir)
		},
		true
	);
	assert.equal(sent.length, 1);
	// TUI exits to bash before next animation frame -> remaining 23 SGR events MUST be dropped!
	tuiStillAlive = false;
	callbacks.shift()();
	assert.equal(sent.length, 1);
	assert.equal(pacer.pending, 0);
});
