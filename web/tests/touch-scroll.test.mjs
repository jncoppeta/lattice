import assert from 'node:assert/strict';
import test from 'node:test';
import {
	consumeScrollSteps,
	createTouchFling,
	createTouchWheelPacer,
	createVelocityTracker,
	encodeSgrWheel,
	flingStep,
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

test('resolveTouchScrollRoute chooses buffer, mouse-wheel, or alt-keys accurately', () => {
	assert.equal(
		resolveTouchScrollRoute({ modes: { mouseTrackingMode: 'any' }, buffer: { active: { type: 'alternate', baseY: 0 } } }, 'opencode'),
		'mouse-wheel'
	);
	assert.equal(
		resolveTouchScrollRoute({ modes: { mouseTrackingMode: 'none' }, buffer: { active: { type: 'normal', baseY: 120 } } }, 'sh'),
		'buffer'
	);
	assert.equal(
		resolveTouchScrollRoute({ modes: { mouseTrackingMode: 'none' }, buffer: { active: { type: 'alternate', baseY: 0 } } }, 'less'),
		'alt-keys'
	);
	assert.equal(
		resolveTouchScrollRoute({ modes: { mouseTrackingMode: 'none' }, buffer: { active: { type: 'normal', baseY: 0 } } }, 'codex'),
		'mouse-wheel'
	);
});
