import assert from 'node:assert/strict';
import test from 'node:test';
import {
	conflictErrorMessage,
	evaluateOfflineMachineCleanup,
	findHostConflict,
	isBlockedByTailcat,
	normalizeTailcatAddress
} from '../machines-policy.mjs';
import { DEFAULT_AUTO_REMOVE_OFFLINE_HOURS } from '../lattice-ports.mjs';
import { isInvalidPtyError } from '../pty-raw.mjs';
import {
	evaluateOfflineWorkspaceVisibility,
	formatHiddenNoticeMessage,
	formatOfflineDuration,
	OFFLINE_WORKSPACE_GRACE_MS
} from '../src/lib/offline-workspaces.ts';

test('Tailcat host blocks SSH connection with same label', () => {
	const existing = [
		{ id: 'tc1', label: 'Lab', mode: 'tailcat', tailcat: 'tcAbCdEf12345678901234567890' }
	];
	const conflict = findHostConflict(existing, {
		label: 'lab',
		mode: 'ssh',
		ssh: 'user@10.0.0.5'
	});
	assert.ok(conflict, 'expected conflict when adding SSH for a Tailcat host');
	assert.equal(conflict.reason, 'label');
	assert.match(conflictErrorMessage(conflict, 'ssh'), /already connected via Tailcat/i);
	assert.match(conflictErrorMessage(conflict, 'ssh'), /cannot also be connected via SSH/i);
});

test('Tailcat host blocks SSH connection with same DNS hostname even under different label', () => {
	const existing = [
		{ id: 'tc1', label: 'prod-tailcat', mode: 'tailcat', tailcat: 'box1.example.com' }
	];
	const conflict = findHostConflict(existing, {
		label: 'prod-ssh',
		mode: 'ssh',
		ssh: 'admin@box1.example.com'
	});
	assert.ok(conflict, 'expected conflict on matching hostname');
	assert.equal(conflict.reason, 'host');
});

test('Tailcat host blocks SSH connection with same daemon fingerprint even under different label and IP', () => {
	const existing = [
		{
			id: 'tc1',
			label: 'gpu-box',
			mode: 'tailcat',
			tailcat: 'tcXyz999888777666555444333222111',
			daemon_fingerprint: '/run/lattice|1234|2026-12-17T19:00:00Z'
		}
	];
	const conflict = findHostConflict(existing, {
		label: 'gpu-direct-ssh',
		mode: 'ssh',
		ssh: 'jackson@192.168.1.44',
		daemon_fingerprint: '/run/lattice|1234|2026-12-17T19:00:00Z'
	});
	assert.ok(conflict, 'expected conflict on matching daemon fingerprint');
	assert.equal(conflict.reason, 'daemon');
	assert.match(conflictErrorMessage(conflict, 'ssh'), /Tailcat/);
});

test('SSH host blocks Tailcat connection for same host', () => {
	const existing = [{ id: 's1', label: 'staging', mode: 'ssh', ssh: 'dev@staging.internal' }];
	const conflict = findHostConflict(existing, {
		label: 'Staging',
		mode: 'tailcat',
		tailcat: 'tcStagingAddr12345678901234567890'
	});
	assert.ok(conflict);
	assert.match(conflictErrorMessage(conflict, 'tailcat'), /already connected via SSH/i);
});

test('isBlockedByTailcat prevents starting SSH when Tailcat exists for host', () => {
	const list = [
		{ id: 'tc1', label: 'lab', mode: 'tailcat', tailcat: 'tcLabAddr12345678901234567890' },
		{ id: 's1', label: 'lab', mode: 'ssh', ssh: 'dev@10.0.0.2' },
		{ id: 's2', label: 'other-box', mode: 'ssh', ssh: 'dev@10.0.0.3' }
	];
	assert.equal(isBlockedByTailcat(list, list[1]), true);
	assert.equal(isBlockedByTailcat(list, list[2]), false);
});

test('Different hosts can use SSH and Tailcat independently and tc... case is preserved', () => {
	assert.equal(normalizeTailcatAddress('tcAbC123'), 'tcAbC123');
	assert.equal(normalizeTailcatAddress('Box.Example.COM'), 'box.example.com');
	const existing = [
		{ id: 'tc1', label: 'host-a', mode: 'tailcat', tailcat: 'tcHostA12345678901234567890' }
	];
	const conflict = findHostConflict(existing, {
		label: 'host-b',
		mode: 'ssh',
		ssh: 'dev@10.0.0.9'
	});
	assert.equal(conflict, null);
});

test('evaluateOfflineMachineCleanup defaults to 96h, preserves pinned laptops, respects global toggle, and clears timer on reconnect', () => {
	assert.equal(DEFAULT_AUTO_REMOVE_OFFLINE_HOURS, 96);
	const HOUR = 3_600_000;
	const now = 2_000_000_000_000;

	const machines = [
		{ id: 'm-stale', label: 'old-ec2', disconnected_since: now - 97 * HOUR, never_auto_remove: false },
		{ id: 'm-fresh', label: 'recent-ec2', disconnected_since: now - 12 * HOUR, never_auto_remove: false },
		{ id: 'm-laptop', label: 'laptop', disconnected_since: now - 240 * HOUR, never_auto_remove: true },
		{ id: 'm-live', label: 'prod', disconnected_since: now - 200 * HOUR, never_auto_remove: false }
	];
	const states = {
		'm-stale': { status: 'offline' },
		'm-fresh': { status: 'offline' },
		'm-laptop': { status: 'offline' },
		'm-live': { status: 'connected' }
	};

	const res = evaluateOfflineMachineCleanup(
		machines,
		states,
		{ auto_remove_offline_enabled: true, auto_remove_offline_hours: 96 },
		now
	);
	assert.deepEqual(
		res.removed.map((m) => m.id),
		['m-stale'],
		'only unpinned machine offline >= 96h is removed'
	);
	assert.deepEqual(
		res.kept.map((m) => m.id),
		['m-fresh', 'm-laptop', 'm-live'],
		'pinned laptop offline 10 days is preserved alongside recent and connected machines'
	);
	assert.equal(
		res.kept.find((m) => m.id === 'm-live').disconnected_since,
		null,
		'reconnected machine clears disconnected_since'
	);

	// Custom shorter threshold (8h) removes m-fresh too, still keeping pinned laptop
	const custom = evaluateOfflineMachineCleanup(
		machines,
		states,
		{ auto_remove_offline_enabled: true, auto_remove_offline_hours: 8 },
		now
	);
	assert.deepEqual(
		custom.removed.map((m) => m.id),
		['m-stale', 'm-fresh']
	);

	// Post-upgrade / startup grace window NEVER auto-removes any machine while reconnecting,
	// while still clearing disconnected_since once a machine reconnects
	const grace = evaluateOfflineMachineCleanup(
		machines,
		states,
		{ auto_remove_offline_enabled: true, auto_remove_offline_hours: 1, graceActive: true },
		now
	);
	assert.equal(grace.removed.length, 0);
	assert.equal(grace.kept.length, 4);
	assert.equal(grace.kept.find((m) => m.id === 'm-live')?.disconnected_since, null);

	// Global toggle OFF removes nothing
	const disabled = evaluateOfflineMachineCleanup(
		machines,
		states,
		{ auto_remove_offline_enabled: false, auto_remove_offline_hours: 1 },
		now
	);
	assert.equal(disabled.removed.length, 0);
	assert.equal(disabled.kept.length, 4);

	// Invalid PTY error detector recognizes daemon missing-PTY errors
	assert.equal(isInvalidPtyError(new Error("seat 'pane-kjx' has no active PTY")), true);
	assert.equal(isInvalidPtyError(new Error('network timeout')), false);
});

test('10-minute offline workspace grace period keeps workspaces visible <10m, hides >=10m, never hides local, and restores on reconnect', () => {
	assert.equal(OFFLINE_WORKSPACE_GRACE_MS, 10 * 60 * 1000);
	const MIN = 60_000;
	const now = 2_000_000_000_000;

	// Local machine is never hidden even if marked offline
	const localEv = evaluateOfflineWorkspaceVisibility(
		{ id: 'local', label: 'This computer', isLocal: true, status: 'offline', disconnectedSince: now - 60 * MIN },
		now - 60 * MIN,
		now
	);
	assert.equal(localEv.disconnected, false);
	assert.equal(localEv.hidden, false);

	// Remote machine offline for 9m59s remains visible
	const withinGrace = evaluateOfflineWorkspaceVisibility(
		{ id: 'tc1', label: 'laptop', isLocal: false, status: 'offline', disconnectedSince: now - (10 * MIN - 1_000) },
		undefined,
		now
	);
	assert.equal(withinGrace.disconnected, true);
	assert.equal(withinGrace.hidden, false);
	assert.equal(withinGrace.remainingMs, 1_000);

	// Remote machine degraded with wsOk=false for 26m is hidden immediately (even after reload with no local tracker)
	const pastGrace = evaluateOfflineWorkspaceVisibility(
		{
			id: 'tc1',
			label: 'laptop',
			isLocal: false,
			status: 'degraded',
			wsOk: false,
			disconnectedSince: now - 26 * MIN
		},
		now - 5_000, // browser opened 5s ago; server persisted timestamp wins!
		now
	);
	assert.equal(pastGrace.disconnected, true);
	assert.equal(pastGrace.hidden, true);
	assert.equal(pastGrace.disconnectedSince, now - 26 * MIN);
	assert.equal(pastGrace.remainingMs, 0);

	// Reconnected machine immediately exits hidden state for automatic rediscovery
	const reconnected = evaluateOfflineWorkspaceVisibility(
		{ id: 'tc1', label: 'laptop', isLocal: false, status: 'connected', wsOk: true, disconnectedSince: null },
		now - 26 * MIN,
		now
	);
	assert.equal(reconnected.disconnected, false);
	assert.equal(reconnected.hidden, false);

	// Popout notification formatting
	assert.equal(formatOfflineDuration(26 * MIN), '26m');
	assert.equal(formatOfflineDuration(125 * MIN), '2h');
	assert.equal(
		formatHiddenNoticeMessage(
			{
				id: 'n1',
				computerId: 'tc1',
				label: 'laptop',
				kind: 'hidden',
				hiddenCount: 2,
				disconnectedSince: now - 26 * MIN,
				createdAt: now
			},
			now
		),
		'laptop disconnected (26m) — 2 workspaces hidden until it reconnects'
	);
	assert.equal(
		formatHiddenNoticeMessage(
			{
				id: 'n2',
				computerId: 'tc1',
				label: 'laptop',
				kind: 'hidden',
				hiddenCount: 0,
				disconnectedSince: now - 10 * MIN,
				createdAt: now
			},
			now
		),
		'laptop disconnected (10m) — workspaces hidden until it reconnects'
	);
	assert.equal(
		formatHiddenNoticeMessage(
			{
				id: 'n3',
				computerId: 'tc1',
				label: 'laptop',
				kind: 'restored',
				hiddenCount: 0,
				disconnectedSince: null,
				createdAt: now
			},
			now
		),
		'laptop reconnected — workspaces restored'
	);
});
