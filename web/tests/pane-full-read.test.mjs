import test from 'node:test'
import assert from 'node:assert/strict'

import {
	createPassivePaneHistory,
	mergeVisibleOntoHistory,
	readSeatPassiveHistory,
	recordSeatPassiveOutput,
	closeSeatHub
} from '../pty-raw.mjs'

// Ensure server.mjs can be imported cleanly without binding ports
process.env.LATTICE_SERVER_NO_LISTEN = '1'
const { requiredMeshPolicyForRequest, isBlockedRemoteProxyPath } = await import('../server.mjs')

test('createPassivePaneHistory captures >250 normal scrollback lines with ANSI stripping and pagination', () => {
	const hist = createPassivePaneHistory({ maxLines: 1000 })
	let chunk = ''
	for (let i = 1; i <= 260; i++) {
		chunk += `\x1b[32mline-${String(i).padStart(3, '0')}\x1b[0m\r\n`
	}
	hist.pushChunk(chunk)

	const full = hist.snapshot({ all: true })
	assert.equal(full.total_lines, 260)
	assert.equal(full.alt_screen, false)
	assert.equal(full.truncated, false)
	assert.equal(full.lines[0], 'line-001')
	assert.equal(full.lines[259], 'line-260')

	const tail = hist.snapshot({ lines: 20 })
	assert.equal(tail.lines.length, 20)
	assert.equal(tail.truncated, true)
	assert.equal(tail.lines[0], 'line-241')
	assert.equal(tail.lines[19], 'line-260')

	const page = hist.snapshot({ offset: 50, lines: 10 })
	assert.equal(page.lines.length, 10)
	assert.equal(page.truncated, true)
	assert.equal(page.lines[0], 'line-051')
	assert.equal(page.lines[9], 'line-060')
})

test('createPassivePaneHistory tracks alt-screen TUI transitions and deduplicates overlapping repaints without scrolling', () => {
	const hist = createPassivePaneHistory({ maxLines: 500 })
	hist.pushChunk('\x1b[?1049h')
	hist.pushChunk('turn 1: user asks question\nturn 2: assistant replies\nturn 3: tool bash runs\n')
	// Simulated alt-screen full viewport repaint with overlap + 1 new line
	hist.pushChunk('turn 2: assistant replies\nturn 3: tool bash runs\nturn 4: final answer\n')
	// Identical repaint must not duplicate
	hist.pushChunk('turn 2: assistant replies\nturn 3: tool bash runs\nturn 4: final answer\n')

	const snap = hist.snapshot({ all: true })
	assert.equal(snap.alt_screen, true)
	assert.deepEqual(snap.lines, [
		'turn 1: user asks question',
		'turn 2: assistant replies',
		'turn 3: tool bash runs',
		'turn 4: final answer'
	])

	// Leaving alt-screen flips alt_screen back to false
	hist.pushChunk('\x1b[?1049lback to shell\n')
	assert.equal(hist.isAltScreen(), false)
})

test('mergeVisibleOntoHistory stitches overlapping scroll frames cleanly', () => {
	const base = ['a', 'b', 'c', 'd']
	const merged = mergeVisibleOntoHistory(base, ['c', 'd', 'e', 'f'])
	assert.deepEqual(merged, ['a', 'b', 'c', 'd', 'e', 'f'])

	// Repeated viewport already present near tail does not duplicate
	const deduped = mergeVisibleOntoHistory(merged, ['d', 'e', 'f'])
	assert.deepEqual(deduped, ['a', 'b', 'c', 'd', 'e', 'f'])
})

test('per-seat passive history registry stores and cleans up seat buffers', () => {
	const seatId = 'test-seat-passive-full-read'
	recordSeatPassiveOutput(seatId, 'alpha\nbeta\ngamma\n')
	const snap = readSeatPassiveHistory(seatId, { all: true })
	assert.equal(snap.total_lines, 3)
	assert.deepEqual(snap.lines, ['alpha', 'beta', 'gamma'])

	closeSeatHub(seatId)
	const afterClose = readSeatPassiveHistory(seatId, { all: true })
	assert.equal(afterClose.total_lines, 0)
})

test('GET /api/pane/read is gated by panes_view RBAC policy and allowed through remote proxy', () => {
	assert.equal(requiredMeshPolicyForRequest('GET', '/api/pane/read'), 'panes_view')
	assert.equal(isBlockedRemoteProxyPath('/api/pane/read'), false)
})
