import assert from 'node:assert/strict';
import test from 'node:test';
import {
	createNotificationTracker,
	formatTurnDuration,
	upsertNotification
} from '../src/lib/terminal/notifications.ts';

test('createNotificationTracker seeds silently, fires on working->done/idle/blocked/error, and auto-dismisses resolved blocked', () => {
	const tracker = createNotificationTracker();
	const base = {
		seatId: 'pane-8',
		workspaceId: 'w1',
		workspaceName: 'machine',
		tabId: 't7',
		tabTitle: 'OpenCode',
		target: 'w1:t7:p8',
		harness: 'opencode',
		model: 'OpenCode',
		isActivePane: false,
		isShell: false
	};

	// First sighting seeds silently
	const first = tracker.evaluate({ ...base, nextState: 'idle', now: 1000 });
	assert.equal(first.emit, undefined);

	// Enter working
	const work = tracker.evaluate({ ...base, nextState: 'working', now: 2000 });
	assert.equal(work.emit, undefined);

	// Finish -> done with accurate duration
	const done = tracker.evaluate({ ...base, nextState: 'done', now: 16_000 });
	assert.ok(done.emit);
	assert.equal(done.emit.kind, 'done');
	assert.equal(done.emit.durationMs, 14_000);
	assert.equal(done.emit.harness, 'opencode');

	// Duplicate repeat within 500ms suppressed
	tracker.seed('pane-8', 'working', 16_050);
	const dup = tracker.evaluate({ ...base, nextState: 'done', now: 16_200 });
	assert.equal(dup.emit, undefined);

	// Transition to blocked emits blocked; resuming working dismisses blocked
	const blk = tracker.evaluate({
		...base,
		nextState: 'blocked',
		kind: 'permission',
		message: 'Approve bash command?',
		now: 20_000
	});
	assert.equal(blk.emit?.kind, 'blocked');
	assert.equal(blk.emit?.headline, 'Permission needed');
	assert.equal(blk.emit?.detail, 'Approve bash command?');

	const resumed = tracker.evaluate({ ...base, nextState: 'working', now: 22_000 });
	assert.equal(resumed.dismissBlockedSeatId, 'pane-8');
});

test('createNotificationTracker suppresses short active shell commands but notifies background shells and coding harnesses', () => {
	const tracker = createNotificationTracker();
	const shellBase = {
		seatId: 'pane-1',
		workspaceId: 'w1',
		workspaceName: 'machine',
		tabId: 't1',
		tabTitle: 'Shell',
		target: 'w1:t1:p1',
		harness: 'terminal',
		model: 'Terminal',
		isShell: true
	};
	tracker.seed('pane-1', 'working', 1000);
	// 400ms active shell command -> quiet
	const shortActive = tracker.evaluate({ ...shellBase, isActivePane: true, nextState: 'idle', now: 1400 });
	assert.equal(shortActive.emit, undefined);

	// Background shell finishing -> notifies!
	tracker.seed('pane-1', 'working', 2000);
	const bgDone = tracker.evaluate({ ...shellBase, isActivePane: false, nextState: 'idle', now: 2800 });
	assert.equal(bgDone.emit?.kind, 'done');
});

test('upsertNotification coalesces per-seat updates in place and bounds stack size', () => {
	const make = (seatId, kind = 'done') => ({
		id: `id-${seatId}-${kind}`,
		seatId,
		workspaceId: 'w1',
		workspaceName: 'machine',
		tabId: 't1',
		tabTitle: seatId,
		target: 'w1:t1:p1',
		harness: 'codex',
		model: 'Codex',
		kind,
		headline: 'Finished work',
		detail: 'ready',
		durationMs: 5000,
		createdAt: 1000,
		holdMs: 4800,
		revision: 1
	});

	let stack = [];
	stack = upsertNotification(stack, make('p1', 'blocked'), 3);
	stack = upsertNotification(stack, make('p2', 'done'), 3);
	stack = upsertNotification(stack, make('p1', 'done'), 3); // coalesces p1 in place & bumps revision
	assert.equal(stack.length, 2);
	assert.equal(stack[0].seatId, 'p1');
	assert.equal(stack[0].kind, 'done');
	assert.equal(stack[0].revision, 2);

	stack = upsertNotification(stack, make('p3', 'done'), 3);
	stack = upsertNotification(stack, make('p4', 'done'), 3);
	assert.equal(stack.length, 3);
	assert.equal(formatTurnDuration(500), '');
	assert.equal(formatTurnDuration(14_200), '14s');
	assert.equal(formatTurnDuration(134_000), '2m 14s');
});
