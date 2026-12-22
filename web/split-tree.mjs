/**
 * Pure infinite recursive binary split tree engine (Herdr / Ovis semantics).
 *
 * Node schema:
 *   Leaf:  { type: 'leaf', pane: string }
 *   Split: { type: 'split', id: string, axis: 'h' | 'v', ratio: number, first: SplitNode, second: SplitNode }
 *
 * Conventions:
 *   - axis 'h': side-by-side columns (`first` on left, `second` on right), `ratio` is left's share [0.1..0.9]
 *   - axis 'v': stacked rows (`first` on top, `second` on bottom), `ratio` is top's share [0.1..0.9]
 *   - Deterministic path-based split IDs: root = 's', first child = 's0', second child = 's1', etc.
 */

export const MIN_SPLIT_RATIO = 0.1
export const MAX_SPLIT_RATIO = 0.9

export function clampRatio(value, min = MIN_SPLIT_RATIO, max = MAX_SPLIT_RATIO) {
	const n = Number(value)
	if (!Number.isFinite(n)) return 0.5
	const normalized = n > 1 && n <= 100 ? n / 100 : n
	return Math.round(Math.max(min, Math.min(max, normalized)) * 1000) / 1000
}

export function normalizeSplitDirection(raw) {
	const s = String(raw || 'right').trim().toLowerCase()
	if (s === 'left' || s === 'l') {
		return { axis: 'h', placeFirst: true, canonical: 'left' }
	}
	if (s === 'up' || s === 'top' || s === 'u') {
		return { axis: 'v', placeFirst: true, canonical: 'up' }
	}
	if (s === 'down' || s === 'bottom' || s === 'v' || s === 'vertical' || s === 'split-v' || s === 'd') {
		return { axis: 'v', placeFirst: false, canonical: 'down' }
	}
	return { axis: 'h', placeFirst: false, canonical: 'right' }
}

export function stampSplitIds(node, path = '') {
	if (!node) return null
	if (node.type === 'leaf') {
		return { type: 'leaf', pane: String(node.pane) }
	}
	return {
		type: 'split',
		id: path ? `s${path}` : 's',
		axis: node.axis === 'v' ? 'v' : 'h',
		ratio: clampRatio(node.ratio),
		first: stampSplitIds(node.first, `${path}0`),
		second: stampSplitIds(node.second, `${path}1`)
	}
}

export function splitIdToPath(idOrPath) {
	if (Array.isArray(idOrPath)) {
		return idOrPath.map((b) => Boolean(b))
	}
	const s = String(idOrPath || '').trim()
	if (s === 's' || s === 'root' || s === '') return []
	const body = s.startsWith('s') ? s.slice(1) : s
	if (!/^[01]+$/.test(body)) return null
	return Array.from(body, (ch) => ch === '1')
}

export function listTreeLeaves(node, out = []) {
	if (!node) return out
	if (node.type === 'leaf') {
		out.push(node.pane)
		return out
	}
	listTreeLeaves(node.first, out)
	listTreeLeaves(node.second, out)
	return out
}

export function firstLeafOf(node) {
	if (!node) return null
	if (node.type === 'leaf') return node.pane
	return firstLeafOf(node.first) || firstLeafOf(node.second)
}

export function lastLeafOf(node) {
	if (!node) return null
	if (node.type === 'leaf') return node.pane
	return lastLeafOf(node.second) || lastLeafOf(node.first)
}

export function treeTopologyKey(node) {
	if (!node) return ''
	if (node.type === 'leaf') return `L(${node.pane})`
	return `${node.axis}(${treeTopologyKey(node.first)},${treeTopologyKey(node.second)})`
}

function buildLinearTree(seatIds, axis = 'h', ratios = null) {
	if (seatIds.length === 0) return null
	if (seatIds.length === 1) return { type: 'leaf', pane: seatIds[0] }
	const weights =
		Array.isArray(ratios) && ratios.length === seatIds.length
			? ratios.map((v) => (Number.isFinite(Number(v)) && Number(v) > 0 ? Number(v) : 1))
			: seatIds.map(() => 1)
	const buildRange = (start, end) => {
		if (end - start === 1) return { type: 'leaf', pane: seatIds[start] }
		const firstW = weights[start]
		let restW = 0
		for (let i = start + 1; i < end; i++) restW += weights[i]
		const ratio = clampRatio(firstW / Math.max(0.0001, firstW + restW))
		return {
			type: 'split',
			id: '',
			axis,
			ratio,
			first: { type: 'leaf', pane: seatIds[start] },
			second: buildRange(start + 1, end)
		}
	}
	return stampSplitIds(buildRange(0, seatIds.length))
}

function buildLegacyTree(seatIds, { fallbackAxis = 'h', legacyRatios = null, legacyGridRatios = null } = {}) {
	if (seatIds.length === 0) return null
	if (seatIds.length === 1) return { type: 'leaf', pane: seatIds[0] }
	if (fallbackAxis === 'v') {
		return buildLinearTree(seatIds, 'v', legacyRatios)
	}
	const col = clampRatio(legacyGridRatios?.col ?? (Array.isArray(legacyRatios) ? legacyRatios[0] : 0.5))
	const colBottom = clampRatio(legacyGridRatios?.col_bottom ?? 0.5)
	const row = clampRatio(legacyGridRatios?.row ?? 0.5)
	if (seatIds.length === 2) {
		return stampSplitIds({
			type: 'split',
			id: '',
			axis: 'h',
			ratio: col,
			first: { type: 'leaf', pane: seatIds[0] },
			second: { type: 'leaf', pane: seatIds[1] }
		})
	}
	if (seatIds.length === 3 && legacyGridRatios) {
		return stampSplitIds({
			type: 'split',
			id: '',
			axis: 'v',
			ratio: row,
			first: {
				type: 'split',
				id: '',
				axis: 'h',
				ratio: col,
				first: { type: 'leaf', pane: seatIds[0] },
				second: { type: 'leaf', pane: seatIds[1] }
			},
			second: { type: 'leaf', pane: seatIds[2] }
		})
	}
	if (seatIds.length === 4 && legacyGridRatios) {
		return stampSplitIds({
			type: 'split',
			id: '',
			axis: 'v',
			ratio: row,
			first: {
				type: 'split',
				id: '',
				axis: 'h',
				ratio: col,
				first: { type: 'leaf', pane: seatIds[0] },
				second: { type: 'leaf', pane: seatIds[1] }
			},
			second: {
				type: 'split',
				id: '',
				axis: 'h',
				ratio: colBottom,
				first: { type: 'leaf', pane: seatIds[2] },
				second: { type: 'leaf', pane: seatIds[3] }
			}
		})
	}
	return buildLinearTree(seatIds, fallbackAxis, legacyRatios)
}

function isValidRawNode(node) {
	if (!node || typeof node !== 'object') return false
	if (node.type === 'leaf' && typeof node.pane === 'string' && node.pane.length > 0) return true
	if (
		node.type === 'split' &&
		(node.axis === 'h' || node.axis === 'v') &&
		isValidRawNode(node.first) &&
		isValidRawNode(node.second)
	) {
		return true
	}
	// Also tolerate Ovis-style `{ leaf }` / `{ split: 'right'|'down', ratio, first, second }`
	if (typeof node.leaf === 'string' && node.leaf.length > 0) return true
	if (
		(node.split === 'right' || node.split === 'down' || node.split === 'h' || node.split === 'v') &&
		isValidRawNode(node.first) &&
		isValidRawNode(node.second)
	) {
		return true
	}
	return false
}

function canonicalizeRawNode(node) {
	if (node.type === 'leaf' || typeof node.leaf === 'string') {
		return { type: 'leaf', pane: String(node.pane || node.leaf) }
	}
	const rawAxis = node.axis || node.split
	const axis = rawAxis === 'v' || rawAxis === 'down' ? 'v' : 'h'
	return {
		type: 'split',
		id: '',
		axis,
		ratio: clampRatio(node.ratio),
		first: canonicalizeRawNode(node.first),
		second: canonicalizeRawNode(node.second)
	}
}

/**
 * Guarantee the split tree contains every `seatId` in `seatIds` exactly once and nothing else.
 * Missing seats are pruned (promoting surviving siblings); extra seats are appended by splitting
 * the rightmost leaf along `fallbackAxis`.
 */
export function normalizeSplitTree(
	rawTree,
	seatIds,
	{ fallbackAxis = 'h', legacyRatios = null, legacyGridRatios = null } = {}
) {
	const uniqueSeats = []
	const allowed = new Set()
	for (const raw of seatIds || []) {
		const s = String(raw || '').trim()
		if (s && !allowed.has(s)) {
			allowed.add(s)
			uniqueSeats.push(s)
		}
	}
	if (uniqueSeats.length === 0) return null
	if (uniqueSeats.length === 1) return { type: 'leaf', pane: uniqueSeats[0] }

	if (!isValidRawNode(rawTree)) {
		return buildLegacyTree(uniqueSeats, { fallbackAxis, legacyRatios, legacyGridRatios })
	}

	const seen = new Set()
	function prune(node) {
		if (!node) return null
		if (node.type === 'leaf') {
			if (!allowed.has(node.pane) || seen.has(node.pane)) return null
			seen.add(node.pane)
			return { type: 'leaf', pane: node.pane }
		}
		const left = prune(node.first)
		const right = prune(node.second)
		if (!left && !right) return null
		if (!left) return right
		if (!right) return left
		return {
			type: 'split',
			id: '',
			axis: node.axis === 'v' ? 'v' : 'h',
			ratio: clampRatio(node.ratio),
			first: left,
			second: right
		}
	}

	let tree = prune(canonicalizeRawNode(rawTree))
	if (!tree) {
		return buildLegacyTree(uniqueSeats, { fallbackAxis, legacyRatios, legacyGridRatios })
	}

	const countLeaves = (n) => (n.type === 'leaf' ? 1 : countLeaves(n.first) + countLeaves(n.second))
	const isUniformLinearChain = (n, ax) => {
		if (n.type === 'leaf') return true
		if (n.axis !== ax || n.first.type !== 'leaf') return false
		const expected = clampRatio(1 / countLeaves(n))
		if (Math.abs(n.ratio - expected) > 0.015) return false
		return isUniformLinearChain(n.second, ax)
	}

	const axis = fallbackAxis === 'v' ? 'v' : 'h'
	const missing = uniqueSeats.filter((sid) => !seen.has(sid))
	if (missing.length > 0 && isUniformLinearChain(tree, axis)) {
		return buildLegacyTree(uniqueSeats, { fallbackAxis: axis })
	}
	for (const sid of missing) {
		seen.add(sid)
		const anchor = lastLeafOf(tree)
		tree = replaceLeaf(tree, anchor, {
			type: 'split',
			id: '',
			axis,
			ratio: 0.5,
			first: { type: 'leaf', pane: anchor },
			second: { type: 'leaf', pane: sid }
		})
	}
	return stampSplitIds(tree)
}

function replaceLeaf(node, targetPane, replacement) {
	if (!node) return node
	if (node.type === 'leaf') {
		return node.pane === targetPane ? replacement : node
	}
	const nextFirst = replaceLeaf(node.first, targetPane, replacement)
	const nextSecond = replaceLeaf(node.second, targetPane, replacement)
	if (nextFirst === node.first && nextSecond === node.second) return node
	return { ...node, first: nextFirst, second: nextSecond }
}

/**
 * Split ONLY the targeted leaf pane in the binary tree along `direction` ('right'|'down'|'left'|'up').
 * Supports infinite nesting at arbitrary depth.
 */
export function splitLeafInTree(
	rawTree,
	existingSeatIds,
	targetSeatId,
	newSeatId,
	direction = 'right',
	ratio = 0.5,
	opts = {}
) {
	const dir = normalizeSplitDirection(direction)
	const cleanExisting = (existingSeatIds || []).filter((id) => id && id !== newSeatId)
	if (cleanExisting.length === 0) {
		return { type: 'leaf', pane: String(newSeatId) }
	}
	const base = normalizeSplitTree(rawTree, cleanExisting, opts)
	const leaves = listTreeLeaves(base)
	const anchor =
		targetSeatId && leaves.includes(String(targetSeatId))
			? String(targetSeatId)
			: leaves[leaves.length - 1]
	const clamped = clampRatio(ratio)
	const splitNode = {
		type: 'split',
		id: '',
		axis: dir.axis,
		ratio: clamped,
		first: dir.placeFirst ? { type: 'leaf', pane: String(newSeatId) } : { type: 'leaf', pane: anchor },
		second: dir.placeFirst ? { type: 'leaf', pane: anchor } : { type: 'leaf', pane: String(newSeatId) }
	}
	return stampSplitIds(replaceLeaf(base, anchor, splitNode))
}

/**
 * Remove a leaf from the split tree, promoting its sibling subtree cleanly,
 * and returning the nearest surviving neighbor leaf for natural post-close focus.
 */
export function removeLeafFromTree(rawTree, seatId) {
	if (!rawTree || !seatId) return { tree: rawTree || null, neighborSeatId: null }
	const target = String(seatId)
	let neighborSeatId = null

	function walk(node) {
		if (!node) return null
		if (node.type === 'leaf') {
			return node.pane === target ? null : node
		}
		const left = walk(node.first)
		const right = walk(node.second)
		if (!left && !right) return null
		if (!left) {
			if (!neighborSeatId) neighborSeatId = firstLeafOf(right)
			return right
		}
		if (!right) {
			if (!neighborSeatId) neighborSeatId = lastLeafOf(left)
			return left
		}
		if (left === node.first && right === node.second) return node
		return { ...node, first: left, second: right }
	}

	const pruned = walk(rawTree)
	return {
		tree: pruned ? stampSplitIds(pruned) : null,
		neighborSeatId
	}
}

/**
 * Update the split ratio at a specific split node (identified by deterministic `id` like 's0' or boolean path).
 */
export function setSplitRatioInTree(tree, splitIdOrPath, ratio) {
	if (!tree || tree.type !== 'split') {
		return { tree, changed: false, splitId: null, ratio: null }
	}
	const path = splitIdToPath(splitIdOrPath)
	if (path === null) {
		return { tree, changed: false, splitId: null, ratio: null }
	}
	const clamped = clampRatio(ratio)
	let changed = false
	let updatedId = null

	function updateAt(node, depth) {
		if (!node || node.type !== 'split') return node
		if (depth === path.length) {
			changed = node.ratio !== clamped
			updatedId = node.id || 's'
			return { ...node, ratio: clamped }
		}
		if (path[depth]) {
			const nextSecond = updateAt(node.second, depth + 1)
			return nextSecond === node.second ? node : { ...node, second: nextSecond }
		}
		const nextFirst = updateAt(node.first, depth + 1)
		return nextFirst === node.first ? node : { ...node, first: nextFirst }
	}

	const nextTree = stampSplitIds(updateAt(tree, 0))
	return { tree: nextTree, changed, splitId: updatedId, ratio: clamped }
}

/**
 * Find ancestor chain from root down to the leaf matching `seatId`.
 * Each entry: { split: SplitNode, side: 'first' | 'second', path: boolean[] }.
 */
export function findLeafAncestors(tree, seatId) {
	const target = String(seatId)
	const chain = []
	function walk(node, path) {
		if (!node) return false
		if (node.type === 'leaf') return node.pane === target
		chain.push({ split: node, side: 'first', path })
		if (walk(node.first, [...path, false])) return true
		chain.pop()
		chain.push({ split: node, side: 'second', path })
		if (walk(node.second, [...path, true])) return true
		chain.pop()
		return false
	}
	return walk(tree, []) ? chain : null
}

/**
 * Resize a pane in the split tree using either:
 *   1. Herdr-style directional border move: `{ direction: 'left'|'right'|'up'|'down', amount }`
 *      Moves the border the pane shares with a neighbor on `direction` side, or if none on that
 *      side, moves its opposite border along that axis (matching Herdr 0.9.3).
 *   2. Explicit absolute/relative sizing: `{ ratio, width, height, delta, axis }`
 */
export function resizePaneInTree(tree, seatId, opts = {}) {
	if (!tree || tree.type !== 'split') {
		return { tree, changed: false, splitId: null, ratio: null }
	}
	if (opts.splitId != null && opts.splitId !== '' && opts.ratio != null) {
		return setSplitRatioInTree(tree, opts.splitId, opts.ratio)
	}
	if (Array.isArray(opts.path) && opts.ratio != null) {
		return setSplitRatioInTree(tree, opts.path, opts.ratio)
	}
	const chain = findLeafAncestors(tree, seatId)
	if (!chain || chain.length === 0) {
		return { tree, changed: false, splitId: null, ratio: null }
	}

	// 1. Directional resize (Herdr style)
	if (opts.direction) {
		const d = String(opts.direction).trim().toLowerCase()
		const wantAxis = d === 'up' || d === 'down' ? 'v' : 'h'
		const sign = d === 'right' || d === 'down' ? 1 : -1
		const amountRaw = Number(opts.amount ?? opts.delta ?? 0.05)
		const amount = Number.isFinite(amountRaw) ? Math.min(0.5, Math.max(-0.5, Math.abs(amountRaw))) : 0.05
		const preferredSide = d === 'right' || d === 'down' ? 'first' : 'second'

		// Walk innermost -> root: prefer ancestor where pane has a neighbor on `direction` side
		let chosen = null
		for (let i = chain.length - 1; i >= 0; i--) {
			if (chain[i].split.axis === wantAxis && chain[i].side === preferredSide) {
				chosen = chain[i]
				break
			}
		}
		if (!chosen) {
			for (let i = chain.length - 1; i >= 0; i--) {
				if (chain[i].split.axis === wantAxis) {
					chosen = chain[i]
					break
				}
			}
		}
		if (!chosen) {
			return { tree, changed: false, splitId: null, ratio: null }
		}
		const nextRatio = clampRatio(chosen.split.ratio + sign * amount)
		return setSplitRatioInTree(tree, chosen.path, nextRatio)
	}

	// 2. Absolute / relative ratio, width, height, delta
	let curTree = tree
	let lastResult = { tree, changed: false, splitId: null, ratio: null }

	const applyOnAxis = (wantAxis, absVal, deltaVal) => {
		const c = findLeafAncestors(curTree, seatId)
		if (!c) return
		let chosen = null
		for (let i = c.length - 1; i >= 0; i--) {
			if (c[i].split.axis === wantAxis) {
				chosen = c[i]
				break
			}
		}
		if (!chosen) {
			// Fallback to innermost split of any axis when only one axis exists
			chosen = c[c.length - 1]
		}
		if (!chosen) return
		const currentShare = chosen.side === 'first' ? chosen.split.ratio : 1 - chosen.split.ratio
		const desiredShare = absVal !== null ? absVal : currentShare + (deltaVal ?? 0)
		const nextFirstRatio = chosen.side === 'first' ? clampRatio(desiredShare) : clampRatio(1 - desiredShare)
		const res = setSplitRatioInTree(curTree, chosen.path, nextFirstRatio)
		curTree = res.tree
		lastResult = res
	}

	const axisHint = String(opts.axis || '').trim().toLowerCase()
	const isVertAxis = axisHint === 'row' || axisHint === 'v' || axisHint === 'vertical'

	if (opts.width !== null && opts.width !== undefined) {
		applyOnAxis('h', Number(opts.width), null)
	}
	if (opts.height !== null && opts.height !== undefined) {
		applyOnAxis('v', Number(opts.height), null)
	}
	if (opts.ratio !== null && opts.ratio !== undefined && opts.width == null && opts.height == null) {
		applyOnAxis(isVertAxis ? 'v' : 'h', Number(opts.ratio), null)
	}
	if (opts.delta !== null && opts.delta !== undefined && opts.ratio == null && opts.width == null && opts.height == null) {
		applyOnAxis(isVertAxis ? 'v' : 'h', null, Number(opts.delta))
	}

	return lastResult
}

/**
 * Swap two leaves in-place inside a split tree, keeping all split structure and ratios intact.
 */
export function swapLeavesInTree(tree, seatA, seatB) {
	if (!tree || !seatA || !seatB || seatA === seatB) return tree
	const a = String(seatA)
	const b = String(seatB)
	function walk(node) {
		if (!node) return node
		if (node.type === 'leaf') {
			if (node.pane === a) return { type: 'leaf', pane: b }
			if (node.pane === b) return { type: 'leaf', pane: a }
			return node
		}
		const nextFirst = walk(node.first)
		const nextSecond = walk(node.second)
		if (nextFirst === node.first && nextSecond === node.second) return node
		return { ...node, first: nextFirst, second: nextSecond }
	}
	return stampSplitIds(walk(tree))
}

/**
 * Compute normalized [0..1] geometry rectangles for every leaf and every internal split divider.
 * Guarantees exact tiling with zero overlap and total leaf area === 1.0.
 */
export function layoutFromSplitTree(tree, area = { x: 0, y: 0, width: 1, height: 1 }) {
	const leaves = []
	const splits = []
	if (!tree) return { leaves, splits }

	function walk(node, rect, path) {
		if (!node) return
		if (node.type === 'leaf') {
			leaves.push({
				pane: node.pane,
				x: rect.x,
				y: rect.y,
				width: rect.width,
				height: rect.height
			})
			return
		}
		const axis = node.axis === 'v' ? 'v' : 'h'
		const ratio = clampRatio(node.ratio)
		const id = node.id || (path.length ? `s${path.map((b) => (b ? '1' : '0')).join('')}` : 's')
		splits.push({
			id,
			path,
			axis,
			ratio,
			x: rect.x,
			y: rect.y,
			width: rect.width,
			height: rect.height
		})
		if (axis === 'h') {
			const w1 = rect.width * ratio
			const w2 = rect.width - w1
			walk(node.first, { x: rect.x, y: rect.y, width: w1, height: rect.height }, [...path, false])
			walk(node.second, { x: rect.x + w1, y: rect.y, width: w2, height: rect.height }, [...path, true])
		} else {
			const h1 = rect.height * ratio
			const h2 = rect.height - h1
			walk(node.first, { x: rect.x, y: rect.y, width: rect.width, height: h1 }, [...path, false])
			walk(node.second, { x: rect.x, y: rect.y + h1, width: rect.width, height: h2 }, [...path, true])
		}
	}

	walk(tree, area, [])
	return { leaves, splits }
}

/**
 * Find the touching neighboring leaf pane in `direction` ('left'|'right'|'up'|'down').
 * Matches Herdr/Ovis edge-touching geometry semantics.
 */
export function findDirectionalNeighbor(tree, seatId, direction) {
	if (!tree || !seatId) return null
	const { leaves } = layoutFromSplitTree(tree)
	const me = leaves.find((l) => l.pane === String(seatId))
	if (!me) return null
	const d = String(direction || '').trim().toLowerCase()
	const EPS = 1e-4

	const overlapLen = (a0, aLen, b0, bLen) => {
		const start = Math.max(a0, b0)
		const end = Math.min(a0 + aLen, b0 + bLen)
		return Math.max(0, end - start)
	}

	let best = null
	let bestScore = -1
	for (const other of leaves) {
		if (other.pane === me.pane) continue
		let touches = false
		let overlap = 0
		if (d === 'right') {
			touches = Math.abs(other.x - (me.x + me.width)) <= EPS
			overlap = overlapLen(me.y, me.height, other.y, other.height)
		} else if (d === 'left') {
			touches = Math.abs(other.x + other.width - me.x) <= EPS
			overlap = overlapLen(me.y, me.height, other.y, other.height)
		} else if (d === 'down') {
			touches = Math.abs(other.y - (me.y + me.height)) <= EPS
			overlap = overlapLen(me.x, me.width, other.x, other.width)
		} else if (d === 'up') {
			touches = Math.abs(other.y + other.height - me.y) <= EPS
			overlap = overlapLen(me.x, me.width, other.x, other.width)
		}
		if (touches && overlap > EPS && overlap > bestScore) {
			bestScore = overlap
			best = other.pane
		}
	}
	return best
}

/**
 * Map every leaf pane ID inside a split tree through `mapper(paneId)`.
 * Useful on the client to scope server seat IDs (`pane-1` -> `machineId/pane-1`).
 */
export function mapSplitTreePanes(tree, mapper) {
	if (!tree) return null
	if (tree.type === 'leaf') {
		return { type: 'leaf', pane: mapper(tree.pane) }
	}
	return {
		type: 'split',
		id: tree.id,
		axis: tree.axis === 'v' ? 'v' : 'h',
		ratio: clampRatio(tree.ratio),
		first: mapSplitTreePanes(tree.first, mapper),
		second: mapSplitTreePanes(tree.second, mapper)
	}
}
