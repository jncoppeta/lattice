import assert from 'node:assert/strict';
import test from 'node:test';
import {
	conflictErrorMessage,
	findHostConflict,
	isBlockedByOpenTunnel
} from '../machines-policy.mjs';

test('OpenTunnel host blocks SSH connection with same label', () => {
	const existing = [
		{ id: 'ot1', label: 'Lab', mode: 'opentunnel', endpoint: 'abc123.opentunnel.xyz' }
	];
	const conflict = findHostConflict(existing, {
		label: 'lab',
		mode: 'ssh',
		ssh: 'user@10.0.0.5'
	});
	assert.ok(conflict, 'expected conflict when adding SSH for an OpenTunnel host');
	assert.equal(conflict.reason, 'label');
	assert.match(conflictErrorMessage(conflict, 'ssh'), /already connected via OpenTunnel/i);
	assert.match(conflictErrorMessage(conflict, 'ssh'), /cannot also be connected via SSH/i);
});

test('OpenTunnel host blocks SSH connection with same hostname even under different label', () => {
	const existing = [
		{ id: 'ot1', label: 'prod-tunnel', mode: 'opentunnel', endpoint: 'box1.example.com:443' }
	];
	const conflict = findHostConflict(existing, {
		label: 'prod-ssh',
		mode: 'ssh',
		ssh: 'admin@box1.example.com'
	});
	assert.ok(conflict, 'expected conflict on matching hostname');
	assert.equal(conflict.reason, 'host');
});

test('OpenTunnel host blocks SSH connection with same daemon fingerprint even under different label and IP', () => {
	const existing = [
		{
			id: 'ot1',
			label: 'gpu-box',
			mode: 'opentunnel',
			endpoint: 'xyz999.opentunnel.xyz',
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
	assert.match(conflictErrorMessage(conflict, 'ssh'), /OpenTunnel/);
});

test('SSH host blocks OpenTunnel connection for same host', () => {
	const existing = [{ id: 's1', label: 'staging', mode: 'ssh', ssh: 'dev@staging.internal' }];
	const conflict = findHostConflict(existing, {
		label: 'Staging',
		mode: 'opentunnel',
		endpoint: 'stg.opentunnel.xyz'
	});
	assert.ok(conflict);
	assert.match(conflictErrorMessage(conflict, 'opentunnel'), /already connected via SSH/i);
});

test('isBlockedByOpenTunnel prevents starting SSH when OpenTunnel exists for host', () => {
	const list = [
		{ id: 'ot1', label: 'lab', mode: 'opentunnel', endpoint: 'abc.opentunnel.xyz' },
		{ id: 's1', label: 'lab', mode: 'ssh', ssh: 'dev@10.0.0.2' },
		{ id: 's2', label: 'other-box', mode: 'ssh', ssh: 'dev@10.0.0.3' }
	];
	assert.equal(isBlockedByOpenTunnel(list, list[1]), true);
	assert.equal(isBlockedByOpenTunnel(list, list[2]), false);
});

test('Different hosts can use different connection methods independently', () => {
	const existing = [
		{ id: 'ot1', label: 'host-a', mode: 'opentunnel', endpoint: 'a123.opentunnel.xyz' }
	];
	const conflict = findHostConflict(existing, {
		label: 'host-b',
		mode: 'ssh',
		ssh: 'dev@10.0.0.9'
	});
	assert.equal(conflict, null);
});
