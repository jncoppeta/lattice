import assert from 'node:assert/strict';
import test from 'node:test';
import {
	conflictErrorMessage,
	findHostConflict,
	isBlockedByTailcat,
	normalizeTailcatAddress
} from '../machines-policy.mjs';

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
