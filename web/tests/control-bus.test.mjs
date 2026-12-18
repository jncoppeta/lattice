import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createControlBus, encodeKeyName } from '../control-bus.mjs'

test('encodeKeyName maps named keys, arrows, Shift+Enter, Ctrl+C, and Alt chords', () => {
	assert.equal(encodeKeyName('Enter').toString('utf8'), '\r')
	assert.equal(encodeKeyName('Shift+Enter').toString('utf8'), '\x1b\r')
	assert.equal(encodeKeyName('Shift+Tab').toString('utf8'), '\x1b[Z')
	assert.equal(encodeKeyName('Esc').toString('utf8'), '\x1b')
	assert.equal(encodeKeyName('Up').toString('utf8'), '\x1b[A')
	assert.equal(encodeKeyName('Ctrl+C')[0], 0x03)
	assert.equal(encodeKeyName('Ctrl+D')[0], 0x04)
	assert.equal(encodeKeyName('Alt+x').toString('utf8'), '\x1bx')
})

test('multi-user close protection blocks close when another viewer is present, allows once alone, and supports force close', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-close-protect-'))
	const prevDataDir = process.env.LATTICE_DATA_DIR
	process.env.LATTICE_DATA_DIR = tmpDir
	try {
		const sessionFile = path.join(tmpDir, 'session.json')
		const initialDoc = {
			schema_version: 1,
			workspaces: [
				{
					id: 'w1',
					name: 'main',
					tabs: [
						{ id: 't1', name: 'tab-1', panes: [{ id: 'p1', seat_id: 'pane-1', program: 'sh' }] },
						{ id: 't2', name: 'tab-2', panes: [{ id: 'p2', seat_id: 'pane-2', program: 'sh' }] },
						{ id: 't3', name: 'tab-3', panes: [{ id: 'p3', seat_id: 'pane-3', program: 'sh' }] }
					]
				},
				{
					id: 'w2',
					name: 'other',
					tabs: [
						{ id: 't4', name: 'tab-4', panes: [{ id: 'p4', seat_id: 'pane-4', program: 'sh' }] }
					]
				}
			]
		}
		fs.writeFileSync(sessionFile, JSON.stringify(initialDoc, null, 2))

		// Fake live presence hub with two viewers: userA & userB (active) plus same-device tab & hidden tab
		let activeViewers = [
			{ sessionId: 'sess-A', deviceId: 'dev-1', active: true, name: 'Calm Fox', workspaceId: 'w1', tabId: 't2', paneId: 'pane-2' },
			{ sessionId: 'sess-B', deviceId: 'dev-2', active: true, name: 'Swift Otter', workspaceId: 'w1', tabId: 't2', paneId: 'pane-2' },
			{ sessionId: 'sess-A-bg', deviceId: 'dev-1', active: true, name: 'Calm Fox Tab 2', workspaceId: 'w1', tabId: 't2', paneId: 'pane-2' },
			{ sessionId: 'sess-C-hidden', deviceId: 'dev-3', active: false, name: 'Hidden Owl', workspaceId: 'w1', tabId: 't2', paneId: 'pane-2' }
		]
		const fakePresence = {
			getOtherViewersFor({ workspaceId, tabId, seatId, excludeSessionId } = {}) {
				const excl = excludeSessionId ? activeViewers.find((v) => v.sessionId === excludeSessionId) : null
				const exclDev = excl?.deviceId || null
				return activeViewers.filter((v) => {
					if (v.active === false) return false
					if (excludeSessionId && v.sessionId === excludeSessionId) return false
					if (exclDev && v.deviceId && v.deviceId === exclDev) return false
					if (seatId) return v.paneId === seatId || (v.workspaceId === workspaceId && v.tabId === tabId)
					if (tabId) return v.workspaceId === workspaceId && v.tabId === tabId
					if (workspaceId) return v.workspaceId === workspaceId
					return false
				})
			},
			broadcastSessionSnapshot() {},
			broadcastSessionEvent() {},
			broadcastNotification() {}
		}

		const bus = createControlBus({ runtimeDir: tmpDir, presence: fakePresence })

		// 1) User A tries to close tab t2 while User B is also viewing it -> BLOCKED (409 VIEWER_CONFLICT)
		await assert.rejects(
			() => bus.dispatch('session.tab.close', { workspace_id: 'w1', tab_id: 't2', session_id: 'sess-A' }),
			(err) => {
				assert.equal(err.code, 'VIEWER_CONFLICT')
				assert.equal(err.status, 409)
				assert.match(err.message, /Swift Otter/)
				return true
			}
		)

		// 2) User A tries to close workspace w1 while User B is in w1 -> BLOCKED
		await assert.rejects(
			() => bus.dispatch('session.workspace.close', { workspace_id: 'w1', session_id: 'sess-A' }),
			(err) => err.code === 'VIEWER_CONFLICT'
		)

		// 3) User B leaves tab t2 (moves to t1) -> now User A is the SOLE viewer on t2 -> CLOSE SUCCEEDS!
		activeViewers[1] = { sessionId: 'sess-B', name: 'Swift Otter', workspaceId: 'w1', tabId: 't1', paneId: 'pane-1' }
		const closedT2 = await bus.dispatch('session.tab.close', {
			workspace_id: 'w1',
			tab_id: 't2',
			session_id: 'sess-A'
		})
		assert.deepEqual(closedT2.closed_seats, ['pane-2'])

		// 4) User B moves onto w2 (stuck session), User A tries normal close on w2 -> BLOCKED, then force: true -> SUCCEEDS!
		activeViewers[1] = { sessionId: 'sess-B', name: 'Swift Otter', workspaceId: 'w2', tabId: 't4', paneId: 'pane-4' }
		await assert.rejects(
			() => bus.dispatch('session.workspace.close', { workspace_id: 'w2', session_id: 'sess-A' }),
			(err) => err.code === 'VIEWER_CONFLICT'
		)
		const forceClosedW2 = await bus.dispatch('session.workspace.close', {
			workspace_id: 'w2',
			session_id: 'sess-A',
			force: true
		})
		assert.deepEqual(forceClosedW2.closed_seats, ['pane-4'])
	} finally {
		if (prevDataDir === undefined) delete process.env.LATTICE_DATA_DIR
		else process.env.LATTICE_DATA_DIR = prevDataDir
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})

test('persistent layout-state.json saves panel ratios, grid splits, sidebar width, and lenses across bus restarts', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-layout-persist-'))
	const prevDataDir = process.env.LATTICE_DATA_DIR
	process.env.LATTICE_DATA_DIR = tmpDir
	try {
		const { loadLayoutState, saveLayoutState, normalizeRatios } = await import('../session-store.mjs')
		assert.deepEqual(normalizeRatios('70,30', 2), [0.7, 0.3])
		assert.deepEqual(normalizeRatios([3, 1], 2), [0.75, 0.25])

		const statePath = path.join(tmpDir, 'layout-state.json')
		saveLayoutState(
			{
				version: 1,
				ui: { sidebar_width: 310 },
				tabs: { 'w1:t1': { layout: 'split-h', ratios: [0.68, 0.32], grid_ratios: { col: 0.68, col_bottom: 0.5, row: 0.5 } } },
				panes: { 'pane-1': { lens: 'chat', cols: 140, rows: 40 } }
			},
			statePath
		)
		const reloaded = loadLayoutState(statePath)
		assert.equal(reloaded.ui.sidebar_width, 310)
		assert.deepEqual(reloaded.tabs['w1:t1'].ratios, [0.68, 0.32])
		assert.equal(reloaded.tabs['w1:t1'].grid_ratios.col, 0.68)
		assert.equal(reloaded.panes['pane-1'].lens, 'chat')
		assert.equal(reloaded.panes['pane-1'].cols, 140)
	} finally {
		if (prevDataDir === undefined) delete process.env.LATTICE_DATA_DIR
		else process.env.LATTICE_DATA_DIR = prevDataDir
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})
