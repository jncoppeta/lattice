/**
 * Durable workspace / tab / pane management operations on Lattice's `session.json`.
 * Matches `latticed/src/session.rs` schema and atomic write (`tmp` + `rename`, mode 0600).
 */

import fs from 'node:fs'
import path from 'node:path'
import { resolvePaneTarget } from './pty-raw.mjs'

export function defaultSessionFile() {
	const dataDir =
		process.env.LATTICE_DATA_DIR ||
		path.join(process.env.HOME || '/tmp', '.local/share/lattice')
	return path.join(dataDir, 'session.json')
}

export function loadSessionDoc(filePath = defaultSessionFile()) {
	try {
		return JSON.parse(fs.readFileSync(filePath, 'utf8'))
	} catch {
		return { version: 1, workspaces: [] }
	}
}

export function saveSessionDoc(doc, filePath = defaultSessionFile()) {
	fs.mkdirSync(path.dirname(filePath), { recursive: true, mode: 0o700 })
	const tmp = `${filePath}.tmp`
	fs.writeFileSync(tmp, JSON.stringify(doc, null, 2), { mode: 0o600 })
	fs.renameSync(tmp, filePath)
}

export function renameWorkspaceInDoc(doc, workspaceId, rawName) {
	const name = String(rawName || '').trim().slice(0, 80)
	if (!name) throw new Error('workspace name is required')
	const ws = (doc.workspaces || []).find((w) => w.id === workspaceId)
	if (!ws) throw new Error(`workspace '${workspaceId}' not found`)
	ws.name = name
	return { ok: true, workspace_id: ws.id, name: ws.name }
}

export function moveWorkspaceInDoc(doc, workspaceId, direction) {
	const list = doc.workspaces || []
	const idx = list.findIndex((w) => w.id === workspaceId)
	if (idx === -1) throw new Error(`workspace '${workspaceId}' not found`)
	let nextIdx = idx
	if (direction === 'up' || direction === 'left') nextIdx = Math.max(0, idx - 1)
	else if (direction === 'down' || direction === 'right') nextIdx = Math.min(list.length - 1, idx + 1)
	else if (Number.isInteger(direction)) nextIdx = Math.max(0, Math.min(list.length - 1, direction))
	if (nextIdx !== idx) {
		const [item] = list.splice(idx, 1)
		list.splice(nextIdx, 0, item)
	}
	return { ok: true, workspace_id: workspaceId, index: nextIdx }
}

export function closeWorkspaceInDoc(doc, workspaceId) {
	const list = doc.workspaces || []
	if (list.length <= 1) {
		throw new Error('cannot close the last workspace')
	}
	const idx = list.findIndex((w) => w.id === workspaceId)
	if (idx === -1) throw new Error(`workspace '${workspaceId}' not found`)
	const [removed] = list.splice(idx, 1)
	const seats = (removed.tabs || []).flatMap((t) => (t.panes || []).map((p) => p.seat_id))
	return { ok: true, workspace_id: workspaceId, closed_seats: seats }
}

export function renameTabInDoc(doc, workspaceId, tabId, rawName) {
	const name = String(rawName || '').trim().slice(0, 80)
	if (!name) throw new Error('tab name is required')
	const ws = (doc.workspaces || []).find((w) => !workspaceId || w.id === workspaceId)
	if (!ws) throw new Error(`workspace '${workspaceId}' not found`)
	const tab = (ws.tabs || []).find((t) => t.id === tabId)
	if (!tab) throw new Error(`tab '${tabId}' not found`)
	tab.name = name
	return { ok: true, workspace_id: ws.id, tab_id: tab.id, name: tab.name }
}

export function moveTabInDoc(doc, workspaceId, tabId, opts = {}) {
	const srcWs = (doc.workspaces || []).find((w) => !workspaceId || w.id === workspaceId)
	if (!srcWs) throw new Error(`workspace '${workspaceId}' not found`)
	const idx = (srcWs.tabs || []).findIndex((t) => t.id === tabId)
	if (idx === -1) throw new Error(`tab '${tabId}' not found`)

	if (opts.targetWorkspaceId && opts.targetWorkspaceId !== srcWs.id) {
		const dstWs = (doc.workspaces || []).find((w) => w.id === opts.targetWorkspaceId)
		if (!dstWs) throw new Error(`target workspace '${opts.targetWorkspaceId}' not found`)
		if (srcWs.tabs.length <= 1 && (doc.workspaces || []).length === 1) {
			throw new Error('cannot move the only tab out of the only workspace')
		}
		const [tab] = srcWs.tabs.splice(idx, 1)
		dstWs.tabs = dstWs.tabs || []
		dstWs.tabs.push(tab)
		dstWs.active_tab = dstWs.tabs.length - 1
		if (srcWs.tabs.length === 0) {
			const wsIdx = doc.workspaces.findIndex((w) => w.id === srcWs.id)
			if (wsIdx !== -1) doc.workspaces.splice(wsIdx, 1)
		} else {
			srcWs.active_tab = Math.min(srcWs.active_tab || 0, srcWs.tabs.length - 1)
		}
		return { ok: true, tab_id: tab.id, workspace_id: dstWs.id }
	}

	const dir = opts.direction
	let nextIdx = idx
	if (dir === 'left' || dir === 'up') nextIdx = Math.max(0, idx - 1)
	else if (dir === 'right' || dir === 'down') nextIdx = Math.min(srcWs.tabs.length - 1, idx + 1)
	else if (Number.isInteger(opts.index)) {
		nextIdx = Math.max(0, Math.min(srcWs.tabs.length - 1, opts.index))
	}
	if (nextIdx !== idx) {
		const [tab] = srcWs.tabs.splice(idx, 1)
		srcWs.tabs.splice(nextIdx, 0, tab)
		srcWs.active_tab = nextIdx
	}
	return { ok: true, workspace_id: srcWs.id, tab_id: tabId, index: nextIdx }
}

export function closeTabInDoc(doc, workspaceId, tabId) {
	const ws = (doc.workspaces || []).find((w) => !workspaceId || w.id === workspaceId)
	if (!ws) throw new Error(`workspace '${workspaceId}' not found`)
	const idx = (ws.tabs || []).findIndex((t) => t.id === tabId)
	if (idx === -1) throw new Error(`tab '${tabId}' not found`)
	if (ws.tabs.length <= 1 && (doc.workspaces || []).length <= 1) {
		throw new Error('cannot close the last tab in the last workspace')
	}
	const [removed] = ws.tabs.splice(idx, 1)
	const seats = (removed.panes || []).map((p) => p.seat_id)
	if (ws.tabs.length === 0) {
		const wsIdx = doc.workspaces.findIndex((w) => w.id === ws.id)
		if (wsIdx !== -1) doc.workspaces.splice(wsIdx, 1)
	} else {
		ws.active_tab = Math.min(ws.active_tab || 0, ws.tabs.length - 1)
	}
	return { ok: true, workspace_id: ws.id, tab_id: tabId, closed_seats: seats }
}

export function renamePaneInDoc(doc, rawTarget, rawName) {
	const name = String(rawName || '').trim().slice(0, 80)
	if (!name) throw new Error('pane name is required')
	const resolved = resolvePaneTarget(doc, rawTarget)
	if (!resolved) throw new Error(`pane target '${rawTarget}' not found`)
	const ws = doc.workspaces.find((w) => w.id === resolved.workspace_id)
	const tab = ws?.tabs.find((t) => t.id === resolved.tab_id)
	if (!tab) throw new Error(`pane target '${rawTarget}' not found`)
	tab.name = name
	return { ok: true, target: resolved.target, tab_id: tab.id, name }
}

export function closePaneInDoc(doc, rawTarget) {
	const resolved = resolvePaneTarget(doc, rawTarget)
	if (!resolved) throw new Error(`pane target '${rawTarget}' not found`)
	const ws = doc.workspaces.find((w) => w.id === resolved.workspace_id)
	const tabIdx = ws?.tabs.findIndex((t) => t.id === resolved.tab_id) ?? -1
	if (!ws || tabIdx === -1) throw new Error(`pane target '${rawTarget}' not found`)
	const tab = ws.tabs[tabIdx]
	const paneIdx = tab.panes.findIndex((p) => p.id === resolved.pane_id)
	if (paneIdx === -1) throw new Error(`pane target '${rawTarget}' not found`)

	if (tab.panes.length <= 1) {
		return closeTabInDoc(doc, ws.id, tab.id)
	}

	const [removed] = tab.panes.splice(paneIdx, 1)
	tab.focused = Math.min(tab.focused || 0, tab.panes.length - 1)
	return { ok: true, target: resolved.target, closed_seats: [removed.seat_id] }
}

export function movePaneInDoc(doc, rawTarget, opts = {}) {
	const resolved = resolvePaneTarget(doc, rawTarget)
	if (!resolved) throw new Error(`pane target '${rawTarget}' not found`)
	const ws = doc.workspaces.find((w) => w.id === resolved.workspace_id)
	const tab = ws?.tabs.find((t) => t.id === resolved.tab_id)
	if (!ws || !tab) throw new Error(`pane target '${rawTarget}' not found`)
	const paneIdx = tab.panes.findIndex((p) => p.id === resolved.pane_id)
	if (paneIdx === -1) throw new Error(`pane target '${rawTarget}' not found`)

	// Move across workspaces when targetWorkspaceId is given
	if (opts.targetWorkspaceId && opts.targetWorkspaceId !== ws.id) {
		if (tab.panes.length === 1) {
			return moveTabInDoc(doc, ws.id, tab.id, { targetWorkspaceId: opts.targetWorkspaceId })
		}
		const dstWs = doc.workspaces.find((w) => w.id === opts.targetWorkspaceId)
		if (!dstWs) throw new Error(`target workspace '${opts.targetWorkspaceId}' not found`)
		const [pane] = tab.panes.splice(paneIdx, 1)
		tab.focused = Math.min(tab.focused || 0, tab.panes.length - 1)
		const allTabIds = doc.workspaces.flatMap((w) => (w.tabs || []).map((t) => t.id))
		let n = 1
		while (allTabIds.includes(`t${n}`)) n += 1
		const newTab = {
			id: `t${n}`,
			name: pane.program || 'shell',
			focused: 0,
			panes: [pane]
		}
		dstWs.tabs.push(newTab)
		dstWs.active_tab = dstWs.tabs.length - 1
		return { ok: true, target: `${dstWs.id}:${newTab.id}:${pane.id}`, seat_id: pane.seat_id }
	}

	// Reorder pane within a split tab (by direction or explicit target index)
	const dir = opts.direction
	const explicitIndex = opts.index !== undefined && opts.index !== null ? Number(opts.index) : NaN
	let nextIdx = paneIdx
	if (dir === 'left' || dir === 'up') nextIdx = Math.max(0, paneIdx - 1)
	else if (dir === 'right' || dir === 'down') nextIdx = Math.min(tab.panes.length - 1, paneIdx + 1)
	else if (Number.isInteger(explicitIndex)) {
		nextIdx = Math.max(0, Math.min(tab.panes.length - 1, explicitIndex))
	}
	if (nextIdx !== paneIdx) {
		const [pane] = tab.panes.splice(paneIdx, 1)
		tab.panes.splice(nextIdx, 0, pane)
		tab.focused = nextIdx
	}
	return { ok: true, target: resolved.target, index: nextIdx }
}
