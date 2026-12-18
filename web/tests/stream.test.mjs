import assert from 'node:assert/strict';
import test from 'node:test';
import {
	hydrateShellEntries,
	updateShellTurn
} from '../src/lib/state/stream.ts';

test('hydrateShellEntries turns saved shell screen into clean alternating user/response turns', () => {
	const screen = [
		'$',
		'$',
		'$ echo lattice-chat-ok',
		'lattice-chat-ok',
		'$ whoami',
		'jacksonjray',
		'$ npm i fuzzy-search@2.1.0',
		'npm error Tracker "idealTree" already exists',
		'npm error A complete log of this run can be found in: /tmp/debug.log',
		'$'
	];

	const entries = hydrateShellEntries('pane-1', screen);
	assert.equal(entries.length, 6);
	assert.deepEqual(
		entries.map((e) => [e.type, e.content]),
		[
			['user', 'echo lattice-chat-ok'],
			['terminal', 'lattice-chat-ok'],
			['user', 'whoami'],
			['terminal', 'jacksonjray'],
			['user', 'npm i fuzzy-search@2.1.0'],
			[
				'terminal',
				'npm error Tracker "idealTree" already exists\nnpm error A complete log of this run can be found in: /tmp/debug.log'
			]
		]
	);
});

test('updateShellTurn streams command echo then output+prompt cleanly across diffs', () => {
	const baseline = ['$', '$ echo hi', 'hi', '$'];
	const turn = {
		responseEntryId: 'resp-1',
		command: 'whoami',
		baselineLines: baseline.slice(),
		lastLines: baseline.slice(),
		overflowLines: [],
		startedAt: 0,
		sawCommandEcho: false
	};

	// Diff 1: command echoed only
	const r1 = updateShellTurn(turn, ['$', '$ echo hi', 'hi', '$ whoami']);
	assert.equal(r1.changed, true);
	assert.equal(r1.content, '');
	assert.equal(r1.done, false);

	// Diff 2: output and prompt returned
	const r2 = updateShellTurn(turn, ['$', '$ echo hi', 'hi', '$ whoami', 'jacksonjray', '$']);
	assert.equal(r2.changed, true);
	assert.equal(r2.content, 'jacksonjray');
	assert.equal(r2.done, true);
});

test('updateShellTurn handles repeated identical commands on a scrolled 30-row viewport', () => {
	const baseline = [];
	for (let i = 0; i < 27; i++) baseline.push(`line-${i}`);
	baseline.push('$ whoami', 'jacksonjray', '$');

	const turn = {
		responseEntryId: 'resp-2',
		command: 'whoami',
		baselineLines: baseline.slice(),
		lastLines: baseline.slice(),
		overflowLines: [],
		startedAt: 0,
		sawCommandEcho: false
	};

	// Screen scrolls up by 2 rows for the new command
	const after = baseline.slice(2, 29).concat(['$ whoami', 'jacksonjray', '$']);
	const res = updateShellTurn(turn, after);
	assert.equal(res.changed, true);
	assert.equal(res.content, 'jacksonjray');
	assert.equal(res.done, true);
});

test('updateShellTurn preserves full output when command overflows 30-row viewport across diffs', () => {
	const baseline = Array.from({ length: 29 }, (_, i) => `old-${i}`).concat(['$']);
	const turn = {
		responseEntryId: 'resp-3',
		command: 'seq 1 40',
		baselineLines: baseline.slice(),
		lastLines: baseline.slice(),
		overflowLines: [],
		startedAt: 0,
		sawCommandEcho: false
	};

	// First chunk: command + lines 1..20 (still overlaps baseline)
	const chunk1 = [
		...baseline.slice(21, 29),
		'$ seq 1 40',
		...Array.from({ length: 20 }, (_, i) => String(i + 1)),
		''
	];
	const r1 = updateShellTurn(turn, chunk1);
	assert.equal(r1.done, false);
	assert.equal(r1.content.split('\n').length, 20);

	// Second chunk: lines 12..40 + prompt (baseline completely scrolled off)
	const chunk2 = [...Array.from({ length: 29 }, (_, i) => String(i + 12)), '$'];
	const r2 = updateShellTurn(turn, chunk2);
	assert.equal(r2.done, true);
	const lines = r2.content.split('\n');
	assert.equal(lines.length, 40);
	assert.equal(lines[0], '1');
	assert.equal(lines[39], '40');
});

test('updateShellTurn completes cleanly when command produces no output', () => {
	const baseline = ['$', '$ whoami', 'jacksonjray', '$'];
	const turn = {
		responseEntryId: 'resp-4',
		command: 'true',
		baselineLines: baseline.slice(),
		lastLines: baseline.slice(),
		overflowLines: [],
		startedAt: 0,
		sawCommandEcho: false
	};

	const res = updateShellTurn(turn, ['$', '$ whoami', 'jacksonjray', '$ true', '$']);
	assert.equal(res.changed, true);
	assert.equal(res.content, '');
	assert.equal(res.done, true);
});
