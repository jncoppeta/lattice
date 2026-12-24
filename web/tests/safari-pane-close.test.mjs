import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

const WEB_DIR = path.resolve(import.meta.dirname, '..');

test('PaneView isolates draggable handle from close & action buttons for Safari/WebKit', () => {
	const src = fs.readFileSync(path.join(WEB_DIR, 'src/lib/components/PaneView.svelte'), 'utf8');
	const headerStart = src.indexOf('data-pane-header');
	assert.ok(headerStart > 0);
	assert.ok(src.includes('data-pane-drag-handle'), 'drag handle should be scoped to title/grip area');
	assert.ok(src.includes('data-pane-header-actions'), 'header actions wrapper must exist');
	assert.ok(
		src.includes("e.target.closest('button, a, input, select, textarea, [data-pane-header-actions]')"),
		'handlePaneDragStart must abort drags starting from interactive buttons'
	);
	assert.match(
		src,
		/draggable=\{false\}[\s\S]{0,200}ondragstart=\{\(e\) => e\.preventDefault\(\)\}[\s\S]{0,200}data-pane-close-btn/,
		'close button must explicitly disable dragging so WebKit never swallows click'
	);
});

test('Sidebar protects pane action button from draggable row and ContextMenu guards Safari blur-before-click', () => {
	const sidebarSrc = fs.readFileSync(path.join(WEB_DIR, 'src/lib/components/Sidebar.svelte'), 'utf8');
	assert.ok(
		sidebarSrc.includes("e.target.closest('[data-sidebar-action]')"),
		'handleSidebarPaneDragStart must ignore clicks on [data-sidebar-action]'
	);
	const menuSrc = fs.readFileSync(path.join(WEB_DIR, 'src/lib/components/ContextMenu.svelte'), 'utf8');
	assert.ok(menuSrc.includes('pressingMenuItem'), 'ContextMenu must guard against Safari blur closing menu before click');
	assert.ok(menuSrc.includes('onblur={handleWindowBlur}'), 'window blur must route through guarded handler');
});
