import assert from 'node:assert/strict';
import test from 'node:test';
import {
	closePaneInDoc,
	closeTabInDoc,
	closeWorkspaceInDoc,
	movePaneInDoc,
	moveTabInDoc,
	moveWorkspaceInDoc,
	renamePaneInDoc,
	renameTabInDoc,
	renameWorkspaceInDoc
} from '../session-store.mjs';

function sampleDoc() {
	return {
		version: 1,
		workspaces: [
			{
				id: 'w1',
				name: 'alpha',
				cwd: '/a',
				active_tab: 0,
				tabs: [
					{
						id: 't1',
						name: 'shell',
						focused: 0,
						panes: [
							{ id: 'p1', seat_id: 'pane-1', cwd: '/a', program: 'sh', args: [], screen: [] },
							{ id: 'p2', seat_id: 'pane-2', cwd: '/a', program: 'codex', args: [], screen: [] }
						]
					},
					{
						id: 't2',
						name: 'opencode',
						focused: 0,
						panes: [{ id: 'p3', seat_id: 'pane-3', cwd: '/a', program: 'opencode', args: [], screen: [] }]
					}
				]
			},
			{
				id: 'w2',
				name: 'beta',
				cwd: '/b',
				active_tab: 0,
				tabs: [
					{
						id: 't3',
						name: 'agy',
						focused: 0,
						panes: [{ id: 'p4', seat_id: 'pane-4', cwd: '/b', program: 'agy', args: [], screen: [] }]
					}
				]
			}
		]
	};
}

test('workspace rename, move, and close', () => {
	const doc = sampleDoc();
	renameWorkspaceInDoc(doc, 'w1', 'main-repo');
	assert.equal(doc.workspaces[0].name, 'main-repo');

	moveWorkspaceInDoc(doc, 'w1', 'down');
	assert.deepEqual(
		doc.workspaces.map((w) => w.id),
		['w2', 'w1']
	);

	const closed = closeWorkspaceInDoc(doc, 'w2');
	assert.deepEqual(closed.closed_seats, ['pane-4']);
	assert.equal(doc.workspaces.length, 1);

	const closedLast = closeWorkspaceInDoc(doc, 'w1');
	assert.equal(closedLast.ok, true);
	assert.equal(closedLast.was_last_workspace, true);
	assert.equal(doc.workspaces.length, 0);
});

test('tab rename, reorder, cross-workspace move, and close', () => {
	const doc = sampleDoc();
	renameTabInDoc(doc, 'w1', 't2', 'OC Dev');
	assert.equal(doc.workspaces[0].tabs[1].name, 'OC Dev');

	moveTabInDoc(doc, 'w1', 't2', { direction: 'left' });
	assert.deepEqual(
		doc.workspaces[0].tabs.map((t) => t.id),
		['t2', 't1']
	);

	moveTabInDoc(doc, 'w1', 't2', { targetWorkspaceId: 'w2' });
	assert.equal(doc.workspaces[0].tabs.length, 1);
	assert.equal(doc.workspaces[1].tabs.length, 2);

	const closed = closeTabInDoc(doc, 'w2', 't2');
	assert.deepEqual(closed.closed_seats, ['pane-3']);
	assert.equal(doc.workspaces[1].tabs.length, 1);
});

test('pane rename, reorder within split, move across workspace, and close via w:t:p', () => {
	const doc = sampleDoc();
	renamePaneInDoc(doc, 'w1:t2:p3', 'OpenCode Main');
	assert.equal(doc.workspaces[0].tabs[1].panes[0].name, 'OpenCode Main');
	renamePaneInDoc(doc, 'w1:t2:p3', '', { clear: true });
	assert.equal(doc.workspaces[0].tabs[1].panes[0].name, undefined);
	renamePaneInDoc(doc, 'w1:t2:p3', 'OpenCode Main');
	assert.equal(doc.workspaces[0].tabs[1].panes[0].name, 'OpenCode Main');

	movePaneInDoc(doc, 'w1:t1:p2', { direction: 'left' });
	assert.deepEqual(
		doc.workspaces[0].tabs[0].panes.map((p) => p.id),
		['p2', 'p1']
	);

	// Move split pane p2 to workspace w2 (creates a dedicated tab in w2)
	const moved = movePaneInDoc(doc, 'w1:t1:p2', { targetWorkspaceId: 'w2' });
	assert.equal(moved.seat_id, 'pane-2');
	assert.equal(doc.workspaces[0].tabs[0].panes.length, 1);
	assert.equal(doc.workspaces[1].tabs.length, 2);

	const closed = closePaneInDoc(doc, 'w1:t2:p3');
	assert.deepEqual(closed.closed_seats, ['pane-3']);
	assert.equal(doc.workspaces[0].tabs.length, 1);
});
