import type { SplitAxis, SplitNode } from '$lib/types';

export const MIN_SPLIT_RATIO = 0.1;
export const MAX_SPLIT_RATIO = 0.9;

export interface LayoutLeafRect {
	pane: string;
	x: number;
	y: number;
	width: number;
	height: number;
}

export interface LayoutSplitRect {
	id: string;
	path: boolean[];
	axis: SplitAxis;
	ratio: number;
	x: number;
	y: number;
	width: number;
	height: number;
}

export function clampSplitRatio(value: number, min = MIN_SPLIT_RATIO, max = MAX_SPLIT_RATIO): number {
	const n = Number(value);
	if (!Number.isFinite(n)) return 0.5;
	const normalized = n > 1 && n <= 100 ? n / 100 : n;
	return Math.round(Math.max(min, Math.min(max, normalized)) * 1000) / 1000;
}

export function stampSplitIds(node: SplitNode, path = ''): SplitNode {
	if (node.type === 'leaf') {
		return { type: 'leaf', pane: String(node.pane) };
	}
	return {
		type: 'split',
		id: path ? `s${path}` : 's',
		axis: node.axis === 'v' ? 'v' : 'h',
		ratio: clampSplitRatio(node.ratio),
		first: stampSplitIds(node.first, `${path}0`),
		second: stampSplitIds(node.second, `${path}1`)
	};
}

export function splitTreeEquals(a: SplitNode | null | undefined, b: SplitNode | null | undefined): boolean {
	if (a === b) return true;
	if (!a || !b) return false;
	if (a.type !== b.type) return false;
	if (a.type === 'leaf' && b.type === 'leaf') return a.pane === b.pane;
	if (a.type === 'split' && b.type === 'split') {
		return (
			a.id === b.id &&
			a.axis === b.axis &&
			a.ratio === b.ratio &&
			splitTreeEquals(a.first, b.first) &&
			splitTreeEquals(a.second, b.second)
		);
	}
	return false;
}

export function treeTopologyKey(node: SplitNode | null | undefined): string {
	if (!node) return '';
	if (node.type === 'leaf') return `L(${node.pane})`;
	return `${node.axis}(${treeTopologyKey(node.first)},${treeTopologyKey(node.second)})`;
}

export function mapSplitTreePanes(
	tree: SplitNode | null | undefined,
	mapper: (paneId: string) => string
): SplitNode | null {
	if (!tree) return null;
	if (tree.type === 'leaf') {
		return { type: 'leaf', pane: mapper(tree.pane) };
	}
	return {
		type: 'split',
		id: tree.id,
		axis: tree.axis === 'v' ? 'v' : 'h',
		ratio: clampSplitRatio(tree.ratio),
		first: mapSplitTreePanes(tree.first, mapper)!,
		second: mapSplitTreePanes(tree.second, mapper)!
	};
}

function lastLeafOf(node: SplitNode): string {
	if (node.type === 'leaf') return node.pane;
	return lastLeafOf(node.second);
}

function replaceLeaf(node: SplitNode, target: string, replacement: SplitNode): SplitNode {
	if (node.type === 'leaf') return node.pane === target ? replacement : node;
	const first = replaceLeaf(node.first, target, replacement);
	const second = replaceLeaf(node.second, target, replacement);
	if (first === node.first && second === node.second) return node;
	return { ...node, first, second };
}

function buildLinearTree(paneIds: string[], axis: SplitAxis): SplitNode | null {
	if (paneIds.length === 0) return null;
	if (paneIds.length === 1) return { type: 'leaf', pane: paneIds[0] };
	const buildRange = (start: number, end: number): SplitNode => {
		if (end - start === 1) return { type: 'leaf', pane: paneIds[start] };
		const ratio = clampSplitRatio(1 / (end - start));
		return {
			type: 'split',
			id: '',
			axis,
			ratio,
			first: { type: 'leaf', pane: paneIds[start] },
			second: buildRange(start + 1, end)
		};
	};
	return stampSplitIds(buildRange(0, paneIds.length));
}

export function normalizeSplitTree(
	rawTree: SplitNode | null | undefined,
	paneIds: string[],
	fallbackAxis: SplitAxis = 'h'
): SplitNode | null {
	const unique: string[] = [];
	const allowed = new Set<string>();
	for (const id of paneIds) {
		if (id && !allowed.has(id)) {
			allowed.add(id);
			unique.push(id);
		}
	}
	if (unique.length === 0) return null;
	if (unique.length === 1) return { type: 'leaf', pane: unique[0] };
	if (!rawTree) return buildLinearTree(unique, fallbackAxis);

	const seen = new Set<string>();
	function prune(node: SplitNode | null | undefined): SplitNode | null {
		if (!node) return null;
		if (node.type === 'leaf') {
			if (!allowed.has(node.pane) || seen.has(node.pane)) return null;
			seen.add(node.pane);
			return { type: 'leaf', pane: node.pane };
		}
		const first = prune(node.first);
		const second = prune(node.second);
		if (!first && !second) return null;
		if (!first) return second;
		if (!second) return first;
		return {
			type: 'split',
			id: '',
			axis: node.axis === 'v' ? 'v' : 'h',
			ratio: clampSplitRatio(node.ratio),
			first,
			second
		};
	}

function countTreeLeaves(node: SplitNode): number {
	if (node.type === 'leaf') return 1;
	return countTreeLeaves(node.first) + countTreeLeaves(node.second);
}

function isUniformLinearChain(node: SplitNode, axis: SplitAxis): boolean {
	if (node.type === 'leaf') return true;
	if (node.axis !== axis || node.first.type !== 'leaf') return false;
	const expected = clampSplitRatio(1 / countTreeLeaves(node));
	if (Math.abs(node.ratio - expected) > 0.015) return false;
	return isUniformLinearChain(node.second, axis);
}

	let tree = prune(rawTree);
	if (!tree) return buildLinearTree(unique, fallbackAxis);

	const missing = unique.filter((id) => !seen.has(id));
	if (missing.length > 0 && isUniformLinearChain(tree, fallbackAxis)) {
		return buildLinearTree(unique, fallbackAxis);
	}
	for (const id of missing) {
		seen.add(id);
		const anchor = lastLeafOf(tree);
		tree = replaceLeaf(tree, anchor, {
			type: 'split',
			id: '',
			axis: fallbackAxis,
			ratio: 0.5,
			first: { type: 'leaf', pane: anchor },
			second: { type: 'leaf', pane: id }
		});
	}
	return stampSplitIds(tree);
}

export function applySplitRatioOverrides(
	tree: SplitNode | null,
	overrides: Record<string, number>
): SplitNode | null {
	if (!tree) return null;
	const keys = Object.keys(overrides);
	if (keys.length === 0) return tree;
	function walk(node: SplitNode): SplitNode {
		if (node.type === 'leaf') return node;
		const override = overrides[node.id];
		const ratio = override !== undefined ? clampSplitRatio(override) : node.ratio;
		const first = walk(node.first);
		const second = walk(node.second);
		if (ratio === node.ratio && first === node.first && second === node.second) return node;
		return { ...node, ratio, first, second };
	}
	return walk(tree);
}

export function setSplitRatioInTree(tree: SplitNode | null, splitId: string, ratio: number): SplitNode | null {
	if (!tree) return null;
	const clamped = clampSplitRatio(ratio);
	function walk(node: SplitNode): SplitNode {
		if (node.type === 'leaf') return node;
		if (node.id === splitId) {
			return { ...node, ratio: clamped };
		}
		const first = walk(node.first);
		const second = walk(node.second);
		if (first === node.first && second === node.second) return node;
		return { ...node, first, second };
	}
	return walk(tree);
}

export function layoutFromSplitTree(tree: SplitNode | null): {
	leaves: LayoutLeafRect[];
	splits: LayoutSplitRect[];
} {
	const leaves: LayoutLeafRect[] = [];
	const splits: LayoutSplitRect[] = [];
	if (!tree) return { leaves, splits };

	function walk(
		node: SplitNode,
		rect: { x: number; y: number; width: number; height: number },
		path: boolean[]
	) {
		if (node.type === 'leaf') {
			leaves.push({
				pane: node.pane,
				x: rect.x,
				y: rect.y,
				width: rect.width,
				height: rect.height
			});
			return;
		}
		const axis: SplitAxis = node.axis === 'v' ? 'v' : 'h';
		const ratio = clampSplitRatio(node.ratio);
		const id = node.id || (path.length ? `s${path.map((b) => (b ? '1' : '0')).join('')}` : 's');
		splits.push({
			id,
			path,
			axis,
			ratio,
			x: rect.x,
			y: rect.y,
			width: rect.width,
			height: rect.height
		});
		if (axis === 'h') {
			const w1 = rect.width * ratio;
			const w2 = rect.width - w1;
			walk(node.first, { x: rect.x, y: rect.y, width: w1, height: rect.height }, [...path, false]);
			walk(node.second, { x: rect.x + w1, y: rect.y, width: w2, height: rect.height }, [...path, true]);
		} else {
			const h1 = rect.height * ratio;
			const h2 = rect.height - h1;
			walk(node.first, { x: rect.x, y: rect.y, width: rect.width, height: h1 }, [...path, false]);
			walk(node.second, { x: rect.x, y: rect.y + h1, width: rect.width, height: h2 }, [...path, true]);
		}
	}

	walk(tree, { x: 0, y: 0, width: 1, height: 1 }, []);
	return { leaves, splits };
}
