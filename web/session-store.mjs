/**
 * Durable workspace / tab / pane management operations on Lattice's `session.json`.
 * Matches `lattice-daemon/src/session.rs` schema and atomic write (`tmp` + `rename`, mode 0600).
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

export function defaultLayoutStateFile() {
	return path.join(path.dirname(defaultSessionFile()), 'layout-state.json')
}

export function loadLayoutState(filePath = defaultLayoutStateFile()) {
	try {
		const raw = JSON.parse(fs.readFileSync(filePath, 'utf8'))
		return {
			version: 1,
			ui: raw?.ui && typeof raw.ui === 'object' ? raw.ui : { sidebar_width: 240 },
			workspaces: raw?.workspaces && typeof raw.workspaces === 'object' ? raw.workspaces : {},
			tabs: raw?.tabs && typeof raw.tabs === 'object' ? raw.tabs : {},
			panes: raw?.panes && typeof raw.panes === 'object' ? raw.panes : {},
			seat_pids: raw?.seat_pids && typeof raw.seat_pids === 'object' ? raw.seat_pids : {}
		}
	} catch {
		return { version: 1, ui: { sidebar_width: 240 }, workspaces: {}, tabs: {}, panes: {}, seat_pids: {} }
	}
}

export function saveLayoutState(state, filePath = defaultLayoutStateFile()) {
	fs.mkdirSync(path.dirname(filePath), { recursive: true, mode: 0o700 })
	const tmp = `${filePath}.tmp`
	const payload = {
		version: 1,
		ui: state?.ui && typeof state.ui === 'object' ? state.ui : { sidebar_width: 240 },
		workspaces: state?.workspaces && typeof state.workspaces === 'object' ? state.workspaces : {},
		tabs: state?.tabs && typeof state.tabs === 'object' ? state.tabs : {},
		panes: state?.panes && typeof state.panes === 'object' ? state.panes : {},
		seat_pids: state?.seat_pids && typeof state.seat_pids === 'object' ? state.seat_pids : {}
	}
	fs.writeFileSync(tmp, JSON.stringify(payload, null, 2), { mode: 0o600 })
	fs.renameSync(tmp, filePath)
}

export function clampSplitRatio(v, min = 0.15, max = 0.85) {
	const n = Number(v)
	if (!Number.isFinite(n)) return 0.5
	const normalized = n > 1 && n <= 100 ? n / 100 : n
	return Math.round(Math.max(min, Math.min(max, normalized)) * 1000) / 1000
}

export function normalizeRatios(raw, count = 0) {
	let list = Array.isArray(raw)
		? raw.map(Number)
		: typeof raw === 'string'
			? raw
					.split(/[,\s:/]+/)
					.filter(Boolean)
					.map((s) => Number(s.replace(/%$/, '')))
			: []
	list = list.filter((n) => Number.isFinite(n) && n > 0)
	if (list.length === 0) {
		if (count > 0) return Array.from({ length: count }, () => Math.round((1 / count) * 1000) / 1000)
		return []
	}
	const sum = list.reduce((a, b) => a + b, 0)
	let norm = list.map((n) => Math.max(0.12, Math.min(0.88, n / sum)))
	const normSum = norm.reduce((a, b) => a + b, 0)
	norm = norm.map((n) => Math.round((n / normSum) * 1000) / 1000)
	if (count > 0 && norm.length !== count) {
		while (norm.length < count) norm.push(1 / count)
		if (norm.length > count) norm = norm.slice(0, count)
		const s2 = norm.reduce((a, b) => a + b, 0)
		norm = norm.map((n) => Math.round((n / s2) * 1000) / 1000)
	}
	return norm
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

function focusOfWorkspace(ws) {
	if (!ws) return null
	const tabs = ws.tabs || []
	const activeIdx = Math.max(0, Math.min(ws.active_tab || 0, Math.max(0, tabs.length - 1)))
	const tab = tabs[activeIdx] || tabs[0] || null
	const panes = tab?.panes || []
	const focusedIdx = Math.max(0, Math.min(tab?.focused || 0, Math.max(0, panes.length - 1)))
	const pane = panes[focusedIdx] || panes[0] || null
	return {
		workspace_id: ws.id,
		tab_id: tab?.id || null,
		seat_id: pane?.seat_id || null
	}
}

export function closeWorkspaceInDoc(doc, workspaceId, { allowLast = true } = {}) {
	const list = doc.workspaces || []
	const idx = list.findIndex((w) => w.id === workspaceId)
	if (idx === -1) throw new Error(`workspace '${workspaceId}' not found`)
	const wasLastWorkspace = list.length <= 1
	if (wasLastWorkspace && !allowLast) {
		throw new Error(`workspace '${workspaceId}' requires replacement before close`)
	}
	const [removed] = list.splice(idx, 1)
	const seats = (removed.tabs || []).flatMap((t) => (t.panes || []).map((p) => p.seat_id))
	const nextWs = list.length > 0 ? list[Math.min(idx, list.length - 1)] : null
	return {
		ok: true,
		workspace_id: workspaceId,
		closed_seats: seats,
		was_last_workspace: wasLastWorkspace,
		last_cwd: removed.cwd || '',
		next_focus: focusOfWorkspace(nextWs)
	}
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

export function closeTabInDoc(doc, workspaceId, tabId, { allowLast = true } = {}) {
	const ws = (doc.workspaces || []).find((w) => !workspaceId || w.id === workspaceId)
	if (!ws) throw new Error(`workspace '${workspaceId}' not found`)
	const idx = (ws.tabs || []).findIndex((t) => t.id === tabId)
	if (idx === -1) throw new Error(`tab '${tabId}' not found`)
	const wouldEmptyLastWorkspace = ws.tabs.length <= 1 && (doc.workspaces || []).length <= 1
	if (wouldEmptyLastWorkspace && !allowLast) {
		throw new Error(`tab '${tabId}' requires replacement before close`)
	}
	const [removed] = ws.tabs.splice(idx, 1)
	const seats = (removed.panes || []).map((p) => p.seat_id)
	let closedWorkspace = false
	let nextFocus = null
	if (ws.tabs.length === 0) {
		closedWorkspace = true
		const wsIdx = doc.workspaces.findIndex((w) => w.id === ws.id)
		if (wsIdx !== -1) doc.workspaces.splice(wsIdx, 1)
		const nextWs = doc.workspaces.length > 0 ? doc.workspaces[Math.min(wsIdx, doc.workspaces.length - 1)] : null
		nextFocus = focusOfWorkspace(nextWs)
	} else {
		const nextTabIdx = Math.min(idx, ws.tabs.length - 1)
		ws.active_tab = nextTabIdx
		const nextTab = ws.tabs[nextTabIdx]
		const nextPane = nextTab?.panes?.[Math.min(nextTab.focused || 0, Math.max(0, (nextTab.panes?.length || 1) - 1))] || nextTab?.panes?.[0]
		nextFocus = {
			workspace_id: ws.id,
			tab_id: nextTab?.id || null,
			seat_id: nextPane?.seat_id || null
		}
	}
	return {
		ok: true,
		workspace_id: ws.id,
		tab_id: tabId,
		closed_seats: seats,
		closed_workspace: closedWorkspace,
		was_last_workspace: wouldEmptyLastWorkspace,
		last_cwd: ws.cwd || '',
		next_focus: nextFocus
	}
}

export function renamePaneInDoc(doc, rawTarget, rawName, { clear = false } = {}) {
	const name = String(rawName ?? '').trim().slice(0, 80)
	if (!clear && !name) throw new Error('pane name is required (or pass clear: true to reset to auto)')
	const resolved = resolvePaneTarget(doc, rawTarget)
	if (!resolved) throw new Error(`pane target '${rawTarget}' not found`)
	const ws = doc.workspaces.find((w) => w.id === resolved.workspace_id)
	const tab = ws?.tabs.find((t) => t.id === resolved.tab_id)
	const pane = tab?.panes?.find((pn) => pn.id === resolved.pane_id || pn.seat_id === resolved.seat_id)
	if (!tab || !pane) throw new Error(`pane target '${rawTarget}' not found`)
	if (clear || !name) {
		delete pane.name
	} else {
		pane.name = name
	}
	return {
		ok: true,
		target: resolved.target,
		seat_id: resolved.seat_id,
		pane_id: pane.id,
		tab_id: tab.id,
		name: pane.name || ''
	}
}

export function closePaneInDoc(doc, rawTarget, { allowLast = true, preferredNextSeatId = null } = {}) {
	const resolved = resolvePaneTarget(doc, rawTarget)
	if (!resolved) throw new Error(`pane target '${rawTarget}' not found`)
	const ws = doc.workspaces.find((w) => w.id === resolved.workspace_id)
	const tabIdx = ws?.tabs.findIndex((t) => t.id === resolved.tab_id) ?? -1
	if (!ws || tabIdx === -1) throw new Error(`pane target '${rawTarget}' not found`)
	const tab = ws.tabs[tabIdx]
	const paneIdx = tab.panes.findIndex((p) => p.id === resolved.pane_id)
	if (paneIdx === -1) throw new Error(`pane target '${rawTarget}' not found`)

	if (tab.panes.length <= 1) {
		return closeTabInDoc(doc, ws.id, tab.id, { allowLast })
	}

	const [removed] = tab.panes.splice(paneIdx, 1)
	let nextIdx = Math.min(paneIdx, tab.panes.length - 1)
	if (preferredNextSeatId) {
		const prefIdx = tab.panes.findIndex((p) => p.seat_id === preferredNextSeatId)
		if (prefIdx !== -1) nextIdx = prefIdx
	}
	tab.focused = nextIdx
	const nextPane = tab.panes[nextIdx] || tab.panes[0]
	return {
		ok: true,
		workspace_id: ws.id,
		tab_id: tab.id,
		target: resolved.target,
		closed_seats: [removed.seat_id],
		was_last_workspace: false,
		next_focus: {
			workspace_id: ws.id,
			tab_id: tab.id,
			seat_id: nextPane?.seat_id || null
		}
	}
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
