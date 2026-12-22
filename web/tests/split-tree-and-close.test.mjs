import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
	findDirectionalNeighbor,
	layoutFromSplitTree,
	listTreeLeaves,
	normalizeSplitTree,
	removeLeafFromTree,
	resizePaneInTree,
	setSplitRatioInTree,
	splitLeafInTree,
	swapLeavesInTree
} from '../split-tree.mjs'
import { createControlBus } from '../control-bus.mjs'

function rectByPane(tree) {
	const { leaves, splits } = layoutFromSplitTree(tree)
	const map = new Map()
	for (const l of leaves) map.set(l.pane, l)
	return { leaves, splits, map }
}

function assertExactTiling(tree) {
	const { leaves } = layoutFromSplitTree(tree)
	assert.ok(leaves.length >= 1, 'at least one leaf')
	let totalArea = 0
	for (const l of leaves) {
		assert.ok(l.width > 0 && l.height > 0, `positive dims for ${l.pane}`)
		assert.ok(l.x >= -1e-6 && l.y >= -1e-6 && l.x + l.width <= 1 + 1e-6 && l.y + l.height <= 1 + 1e-6)
		totalArea += l.width * l.height
	}
	assert.ok(Math.abs(totalArea - 1) < 1e-6, `total leaf area ${totalArea} must equal 1.0`)
	// Pairwise non-overlapping check
	for (let i = 0; i < leaves.length; i++) {
		for (let j = i + 1; j < leaves.length; j++) {
			const a = leaves[i]
			const b = leaves[j]
			const ox = Math.min(a.x + a.width, b.x + b.width) - Math.max(a.x, b.x)
			const oy = Math.min(a.y + a.height, b.y + b.height) - Math.max(a.y, b.y)
			assert.ok(ox <= 1e-6 || oy <= 1e-6, `leaves ${a.pane} and ${b.pane} overlap`)
		}
	}
}

test('splitLeafInTree reproduces exact targeted binary splits (user diagram + infinite depth)', () => {
	// Start: pane 1 | pane 2
	let tree = splitLeafInTree(null, ['p1'], 'p1', 'p2', 'right')
	assertExactTiling(tree)
	assert.deepEqual(listTreeLeaves(tree), ['p1', 'p2'])

	// Split DOWN on pane 1 -> ONLY pane 1 splits vertically!
	tree = splitLeafInTree(tree, ['p1', 'p2'], 'p1', 'p3', 'down')
	assertExactTiling(tree)
	let g = rectByPane(tree)
	assert.deepEqual(g.map.get('p1'), { pane: 'p1', x: 0, y: 0, width: 0.5, height: 0.5 })
	assert.deepEqual(g.map.get('p3'), { pane: 'p3', x: 0, y: 0.5, width: 0.5, height: 0.5 })
	assert.deepEqual(g.map.get('p2'), { pane: 'p2', x: 0.5, y: 0, width: 0.5, height: 1 })

	// Split RIGHT on pane 2 -> ONLY pane 2 splits horizontally!
	tree = splitLeafInTree(tree, ['p1', 'p2', 'p3'], 'p2', 'p4', 'right')
	assertExactTiling(tree)
	g = rectByPane(tree)
	assert.deepEqual(g.map.get('p1'), { pane: 'p1', x: 0, y: 0, width: 0.5, height: 0.5 })
	assert.deepEqual(g.map.get('p3'), { pane: 'p3', x: 0, y: 0.5, width: 0.5, height: 0.5 })
	assert.deepEqual(g.map.get('p2'), { pane: 'p2', x: 0.5, y: 0, width: 0.25, height: 1 })
	assert.deepEqual(g.map.get('p4'), { pane: 'p4', x: 0.75, y: 0, width: 0.25, height: 1 })

	// Infinite splits beyond 4 panes: split p4 down, p5 left, p6 up, p3 right (7 panes total!)
	tree = splitLeafInTree(tree, ['p1', 'p2', 'p3', 'p4'], 'p4', 'p5', 'down')
	tree = splitLeafInTree(tree, ['p1', 'p2', 'p3', 'p4', 'p5'], 'p5', 'p6', 'left')
	tree = splitLeafInTree(tree, ['p1', 'p2', 'p3', 'p4', 'p5', 'p6'], 'p6', 'p7', 'up')
	assert.equal(listTreeLeaves(tree).length, 7)
	assertExactTiling(tree)

	// Directional neighbors
	assert.equal(findDirectionalNeighbor(tree, 'p1', 'down'), 'p3')
	assert.equal(findDirectionalNeighbor(tree, 'p1', 'right'), 'p2')
	assert.equal(findDirectionalNeighbor(tree, 'p2', 'right'), 'p4')
	assert.equal(findDirectionalNeighbor(tree, 'p4', 'down'), 'p7')

	// Resize specific split divider and verify propagation
	const resized = setSplitRatioInTree(tree, 's', 0.6)
	assert.equal(resized.changed, true)
	assertExactTiling(resized.tree)
	const gResized = rectByPane(resized.tree)
	assert.ok(Math.abs(gResized.map.get('p1').width - 0.6) < 1e-6)
	assert.ok(Math.abs(gResized.map.get('p2').x - 0.6) < 1e-6)

	// Herdr-style directional resize on p1 moving its bottom border down by 0.1
	const dirResized = resizePaneInTree(resized.tree, 'p1', { direction: 'down', amount: 0.1 })
	assert.equal(dirResized.changed, true)
	assertExactTiling(dirResized.tree)
	const gDir = rectByPane(dirResized.tree)
	assert.ok(Math.abs(gDir.map.get('p1').height - 0.6) < 1e-6)
	assert.ok(Math.abs(gDir.map.get('p3').height - 0.4) < 1e-6)

	// Swap leaves preserves geometry
	const swapped = swapLeavesInTree(dirResized.tree, 'p1', 'p2')
	assertExactTiling(swapped)
	const gSwapped = rectByPane(swapped)
	assert.ok(Math.abs(gSwapped.map.get('p2').width - 0.6) < 1e-6)
	assert.ok(Math.abs(gSwapped.map.get('p2').height - 0.6) < 1e-6)

	// Remove leaf promotes sibling cleanly and picks nearest sibling neighbor
	const removed = removeLeafFromTree(dirResized.tree, 'p3')
	assert.equal(removed.neighborSeatId, 'p1')
	assertExactTiling(removed.tree)
	assert.ok(Math.abs(rectByPane(removed.tree).map.get('p1').height - 1) < 1e-6)
})

test('normalizeSplitTree self-heals missing or newly added seats without losing ratios', () => {
	let tree = splitLeafInTree(null, ['s1'], 's1', 's2', 'right', 0.7)
	tree = splitLeafInTree(tree, ['s1', 's2'], 's1', 's3', 'down', 0.3)

	// Drop s3 -> s1 promoted with root ratio 0.7 intact
	const pruned = normalizeSplitTree(tree, ['s1', 's2'])
	assert.equal(pruned.type, 'split')
	assert.equal(pruned.ratio, 0.7)
	assert.deepEqual(listTreeLeaves(pruned), ['s1', 's2'])

	// Add unmapped s4 -> appended cleanly
	const extended = normalizeSplitTree(pruned, ['s1', 's2', 's4'])
	assert.deepEqual(listTreeLeaves(extended), ['s1', 's2', 's4'])
	assertExactTiling(extended)
	// Custom ratio 0.7 must still be preserved when tree was manually resized
	assert.equal(extended.ratio, 0.7)

	// Uniform default linear chain (0.5) rebalances evenly when 3rd & 4th panes arrive via daemon RPC
	const evenBase = splitLeafInTree(null, ['a1'], 'a1', 'a2', 'right', 0.5)
	const even3 = normalizeSplitTree(evenBase, ['a1', 'a2', 'a3'])
	const g3 = rectByPane(even3).map
	assert.ok(Math.abs(g3.get('a1').width - 1 / 3) < 0.01)
	assert.ok(Math.abs(g3.get('a2').width - 1 / 3) < 0.01)
	assert.ok(Math.abs(g3.get('a3').width - 1 / 3) < 0.01)
	const even4 = normalizeSplitTree(even3, ['a1', 'a2', 'a3', 'a4'])
	const g4 = rectByPane(even4).map
	for (const k of ['a1', 'a2', 'a3', 'a4']) {
		assert.ok(Math.abs(g4.get(k).width - 0.25) < 0.01, `${k} width ${g4.get(k).width} should be ~0.25`)
	}
})

test('control-bus: infinite targeted splits, resize, swap, and last-workspace auto-respawn + multi-user guard', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-split-close-'))
	const prevDataDir = process.env.LATTICE_DATA_DIR
	process.env.LATTICE_DATA_DIR = tmpDir
	try {
		const sessionFile = path.join(tmpDir, 'session.json')
		let nextWs = 2
		let nextTab = 2
		let nextPane = 2
		const initialDoc = {
			version: 1,
			workspaces: [
				{
					id: 'w1',
					name: 'main',
					cwd: '/tmp',
					active_tab: 0,
					tabs: [
						{
							id: 't1',
							name: 'shell',
							focused: 0,
							panes: [{ id: 'p1', seat_id: 'pane-1', cwd: '/tmp', program: 'sh', args: [], screen: [] }]
						}
					]
				}
			]
		}
		fs.writeFileSync(sessionFile, JSON.stringify(initialDoc, null, 2))

		const fakeRpc = {
			async call(method, params = {}) {
				const doc = JSON.parse(fs.readFileSync(sessionFile, 'utf8'))
				if (method === 'session.get') return doc
				if (method === 'session.workspace.open') {
					const wsId = `w${nextWs++}`
					const tId = `t${nextTab++}`
					const pNum = nextPane++
					const pId = `p${pNum}`
					const seatId = `pane-${pNum}`
					doc.workspaces.push({
						id: wsId,
						name: params.name || wsId,
						cwd: params.cwd || '/tmp',
						active_tab: 0,
						tabs: [
							{
								id: tId,
								name: 'shell',
								focused: 0,
								panes: [{ id: pId, seat_id: seatId, cwd: params.cwd || '/tmp', program: 'sh', args: [], screen: [] }]
							}
						]
					})
					fs.writeFileSync(sessionFile, JSON.stringify(doc, null, 2))
					return { workspace_id: wsId }
				}
				if (method === 'session.pane.open') {
					const ws = doc.workspaces.find((w) => w.id === params.workspace_id)
					const tab = ws?.tabs.find((t) => t.id === params.tab_id)
					if (!tab) throw new Error('tab not found')
					const pNum = nextPane++
					const pId = `p${pNum}`
					const seatId = `pane-${pNum}`
					tab.panes.push({
						id: pId,
						seat_id: seatId,
						cwd: params.cwd || ws.cwd || '/tmp',
						program: params.program || 'sh',
						args: [],
						screen: []
					})
					tab.focused = tab.panes.length - 1
					fs.writeFileSync(sessionFile, JSON.stringify(doc, null, 2))
					return { pane_id: pId, seat_id: seatId }
				}
				throw new Error(`unexpected rpc ${method}`)
			}
		}

		let viewers = [
			{ sessionId: 'sess-A', deviceId: 'dev-A', active: true, name: 'User A', workspaceId: 'w1', tabId: 't1', paneId: 'pane-1' }
		]
		const fakePresence = {
			getOtherViewersFor({ workspaceId, tabId, seatId, excludeSessionId } = {}) {
				const excl = excludeSessionId ? viewers.find((v) => v.sessionId === excludeSessionId) : null
				return viewers.filter((v) => {
					if (v.active === false) return false
					if (excludeSessionId && v.sessionId === excludeSessionId) return false
					if (excl?.deviceId && v.deviceId === excl.deviceId) return false
					if (seatId) return v.paneId === seatId || (v.workspaceId === workspaceId && v.tabId === tabId)
					if (tabId) return v.workspaceId === workspaceId && v.tabId === tabId
					if (workspaceId) return v.workspaceId === workspaceId
					return false
				})
			},
			broadcastSessionSnapshot() {},
			broadcastSessionEvent() {},
			broadcastNotification() {},
			snapshotViewers() {
				return viewers
			}
		}

		const bus = createControlBus({ runtimeDir: tmpDir, presence: fakePresence, rpcClient: fakeRpc })

		// 1) Split pane-1 right -> pane-2; split pane-1 down -> pane-3; split pane-2 right -> pane-4; split pane-4 down -> pane-5 (5 panes!)
		const s2 = await bus.dispatch('session.pane.split', { target: 'w1:t1:p1', direction: 'right' })
		const s3 = await bus.dispatch('session.pane.split', { target: 'w1:t1:p1', direction: 'down' })
		const s4 = await bus.dispatch('session.pane.split', { target: s2.target, direction: 'right' })
		const s5 = await bus.dispatch('session.pane.split', { target: s4.target, direction: 'down' })

		assert.equal(listTreeLeaves(s5.split_tree).length, 5)
		assertExactTiling(s5.split_tree)
		const rects = rectByPane(s5.split_tree).map
		assert.deepEqual(rects.get('pane-1'), { pane: 'pane-1', x: 0, y: 0, width: 0.5, height: 0.5 })
		assert.deepEqual(rects.get(s3.seat_id), { pane: s3.seat_id, x: 0, y: 0.5, width: 0.5, height: 0.5 })
		assert.deepEqual(rects.get(s2.seat_id), { pane: s2.seat_id, x: 0.5, y: 0, width: 0.25, height: 1 })
		assert.deepEqual(rects.get(s4.seat_id), { pane: s4.seat_id, x: 0.75, y: 0, width: 0.25, height: 0.5 })
		assert.deepEqual(rects.get(s5.seat_id), { pane: s5.seat_id, x: 0.75, y: 0.5, width: 0.25, height: 0.5 })

		// 2) Resize pane-1 border down via Herdr-style directional resize
		const resized = await bus.dispatch('session.pane.resize', {
			target: 'w1:t1:p1',
			direction: 'down',
			amount: 0.15
		})
		assert.equal(resized.changed, true)
		assert.ok(Math.abs(rectByPane(resized.split_tree).map.get('pane-1').height - 0.65) < 1e-6)

		// 3) Close pane-3 -> next_focus shifts to its sibling pane-1!
		const closedP3 = await bus.dispatch('session.pane.close', { target: s3.target, session_id: 'sess-A' })
		assert.equal(closedP3.next_focus.seat_id, 'pane-1')

		// 4) Add second user on w1 -> closing last workspace WITHOUT force must throw 409 VIEWER_CONFLICT!
		viewers.push({ sessionId: 'sess-B', deviceId: 'dev-B', active: true, name: 'User B', workspaceId: 'w1', tabId: 't1', paneId: 'pane-1' })
		await assert.rejects(
			() => bus.dispatch('session.workspace.close', { workspace_id: 'w1', session_id: 'sess-A' }),
			(err) => err.code === 'VIEWER_CONFLICT' && err.status === 409
		)

		// 5) User B leaves -> User A is ALONE on the LAST workspace -> normal close SUCCEEDS and auto-respawns a fresh workspace + shell!
		viewers = [viewers[0]]
		const closedLast = await bus.dispatch('session.workspace.close', { workspace_id: 'w1', session_id: 'sess-A' })
		assert.equal(closedLast.respawned, true)
		assert.ok(closedLast.respawned_workspace_id && closedLast.respawned_workspace_id !== 'w1')
		assert.ok(closedLast.respawned_tab_id)
		assert.ok(closedLast.respawned_seat_id)
		assert.equal(closedLast.next_focus.workspace_id, closedLast.respawned_workspace_id)
		assert.equal(closedLast.next_focus.seat_id, closedLast.respawned_seat_id)

		const docAfter = JSON.parse(fs.readFileSync(sessionFile, 'utf8'))
		assert.equal(docAfter.workspaces.length, 1)
		assert.equal(docAfter.workspaces[0].id, closedLast.respawned_workspace_id)

		// 6) Closing the ONLY pane of the ONLY tab of the ONLY workspace keeps the workspace & tab and spawns a fresh blank pane!
		const onlySeat = closedLast.respawned_seat_id
		const closedLastPane = await bus.dispatch('session.pane.close', { target: onlySeat, session_id: 'sess-A' })
		assert.equal(closedLastPane.respawned, true)
		assert.equal(closedLastPane.respawned_workspace_id, closedLast.respawned_workspace_id)
		assert.equal(closedLastPane.respawned_tab_id, closedLast.respawned_tab_id)
		assert.ok(closedLastPane.respawned_seat_id && closedLastPane.respawned_seat_id !== onlySeat)
		const docAfter2 = JSON.parse(fs.readFileSync(sessionFile, 'utf8'))
		assert.equal(docAfter2.workspaces.length, 1)
		assert.equal(docAfter2.workspaces[0].id, closedLast.respawned_workspace_id)
		assert.equal(docAfter2.workspaces[0].tabs[0].panes[0].seat_id, closedLastPane.respawned_seat_id)
	} finally {
		if (prevDataDir === undefined) delete process.env.LATTICE_DATA_DIR
		else process.env.LATTICE_DATA_DIR = prevDataDir
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})
