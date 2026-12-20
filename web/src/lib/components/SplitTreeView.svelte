<script lang="ts">
	import { untrack } from 'svelte';
	import PaneView from '$lib/components/PaneView.svelte';
	import {
		applySplitRatioOverrides,
		clampSplitRatio,
		layoutFromSplitTree,
		normalizeSplitTree,
		treeTopologyKey,
		type LayoutLeafRect,
		type LayoutSplitRect
	} from '$lib/split-tree';
	import { lattice } from '$lib/state/lattice.svelte';
	import type { Tab, WorkspaceItem } from '$lib/types';

	let {
		ws,
		tab,
		isEntryActive,
		onDragActiveChange = undefined
	}: {
		ws: WorkspaceItem;
		tab: Tab;
		isEntryActive: boolean;
		onDragActiveChange?: (active: boolean) => void;
	} = $props();

	let canvasEl: HTMLDivElement | null = null;
	let liveRatios = $state<Record<string, number>>({});
	let activeSplitId = $state<string | null>(null);
	let cleanupActiveDrag: (() => void) | null = null;

	function bindCanvas(el: HTMLDivElement) {
		canvasEl = el;
		return () => {
			if (canvasEl === el) canvasEl = null;
			cleanupActiveDrag?.();
			cleanupActiveDrag = null;
		};
	}

	let normalizedTree = $derived.by(() => {
		const paneIds = tab.panes.map((p) => p.id);
		const fallbackAxis = tab.layout === 'split-v' ? 'v' : 'h';
		return normalizeSplitTree(tab.splitTree, paneIds, fallbackAxis);
	});

	let topology = $derived(treeTopologyKey(normalizedTree));

	// Cancel any in-progress divider drag if the split topology changes underneath (e.g. remote/CLI split or close)
	$effect(() => {
		void topology;
		untrack(() => {
			if (cleanupActiveDrag) {
				cleanupActiveDrag();
				cleanupActiveDrag = null;
			}
			if (Object.keys(liveRatios).length > 0) {
				liveRatios = {};
			}
		});
	});

	let effectiveTree = $derived(applySplitRatioOverrides(normalizedTree, liveRatios));
	let geometry = $derived(layoutFromSplitTree(effectiveTree));

	let rectByPane = $derived.by(() => {
		const map = new Map<string, LayoutLeafRect>();
		for (const leaf of geometry.leaves) {
			map.set(leaf.pane, leaf);
		}
		return map;
	});

	let zoomedTarget = $derived(
		tab?.zoomedPane ? tab.panes?.find((p) => p.id === tab.zoomedPane) ?? null : null
	);

	let mobileActivePaneId = $derived(
		tab?.panes?.find((p) => p.id === tab.activePaneId)?.id ?? tab?.panes?.[0]?.id ?? ''
	);

	let showDividers = $derived(
		!lattice.isMobile && !zoomedTarget && (tab?.panes?.length ?? 0) > 1 && geometry.splits.length > 0
	);

	function startDividerDrag(e: PointerEvent, split: LayoutSplitRect) {
		if (e.button !== 0 || !canvasEl) return;
		e.preventDefault();
		e.stopPropagation();
		cleanupActiveDrag?.();

		const el = e.currentTarget as HTMLElement;
		try {
			el.setPointerCapture(e.pointerId);
		} catch {
			/* ignore */
		}

		const containerRect = canvasEl.getBoundingClientRect();
		const splitWidthPx = Math.max(1, containerRect.width * split.width);
		const splitHeightPx = Math.max(1, containerRect.height * split.height);
		const startX = e.clientX;
		const startY = e.clientY;
		const startRatio = liveRatios[split.id] ?? split.ratio;
		let latestRatio = startRatio;

		activeSplitId = split.id;
		onDragActiveChange?.(true);

		const onMove = (ev: PointerEvent) => {
			const delta =
				split.axis === 'h'
					? (ev.clientX - startX) / splitWidthPx
					: (ev.clientY - startY) / splitHeightPx;
			latestRatio = clampSplitRatio(startRatio + delta);
			liveRatios = { ...liveRatios, [split.id]: latestRatio };
		};

		const finish = (commit: boolean) => {
			window.removeEventListener('pointermove', onMove);
			window.removeEventListener('pointerup', onUp);
			window.removeEventListener('pointercancel', onCancel);
			try {
				if (el.hasPointerCapture(e.pointerId)) el.releasePointerCapture(e.pointerId);
			} catch {
				/* ignore */
			}
			activeSplitId = null;
			onDragActiveChange?.(false);
			cleanupActiveDrag = null;
			if (commit) {
				lattice.saveSplitNodeRatio(ws.id, tab.id, split.id, latestRatio);
			}
			const next = { ...liveRatios };
			delete next[split.id];
			liveRatios = next;
		};

		const onUp = () => finish(true);
		const onCancel = () => finish(false);

		cleanupActiveDrag = () => finish(false);
		window.addEventListener('pointermove', onMove);
		window.addEventListener('pointerup', onUp);
		window.addEventListener('pointercancel', onCancel);
	}

	function handleDividerKeydown(e: KeyboardEvent, split: LayoutSplitRect) {
		const isH = split.axis === 'h';
		const step =
			e.key === (isH ? 'ArrowLeft' : 'ArrowUp')
				? -0.05
				: e.key === (isH ? 'ArrowRight' : 'ArrowDown')
					? 0.05
					: 0;
		if (!step) return;
		e.preventDefault();
		e.stopPropagation();
		const nextRatio = clampSplitRatio((liveRatios[split.id] ?? split.ratio) + step);
		lattice.saveSplitNodeRatio(ws.id, tab.id, split.id, nextRatio);
	}
</script>

<!--
	Flat keyed absolute-positioned binary split canvas (Ovis architecture):
	Every pane keeps its exact DOM slot across splits, resizes, and zooms so xterm/WebGL2
	terminals NEVER unmount, flicker, or reconnect when splitting a sibling pane.
-->
<div
	{@attach bindCanvas}
	data-split-canvas="{ws.id}:{tab.id}"
	data-split-pane-count={tab.panes.length}
	class="relative min-h-0 min-w-0 flex-1 overflow-hidden bg-canvas"
>
	{#each tab.panes as pane, idx (pane.id)}
		{@const rect = rectByPane.get(pane.id)}
		{@const isMobileSolo = !zoomedTarget && lattice.isMobile && tab.panes.length > 1}
		{@const isSoloShown = zoomedTarget
			? pane.id === zoomedTarget.id
			: isMobileSolo
				? pane.id === mobileActivePaneId
				: tab.panes.length <= 1}
		{@const isHidden = Boolean(
			(zoomedTarget && pane.id !== zoomedTarget.id) ||
				(isMobileSolo && pane.id !== mobileActivePaneId)
		)}
		{@const isTopLeft = isSoloShown || (rect ? rect.x < 0.001 && rect.y < 0.001 : idx === 0)}
		{@const styleStr = isSoloShown
			? 'left: 0%; top: 0%; width: 100%; height: 100%;'
			: rect
				? `left: ${rect.x * 100}%; top: ${rect.y * 100}%; width: ${rect.width * 100}%; height: ${rect.height * 100}%;`
				: 'left: 0%; top: 0%; width: 100%; height: 100%;'}
		<div
			data-split-leaf={pane.id}
			data-split-leaf-rect={rect
				? `${rect.x.toFixed(3)},${rect.y.toFixed(3)},${rect.width.toFixed(3)},${rect.height.toFixed(3)}`
				: '0,0,1,1'}
			style="{styleStr}{isHidden ? ' visibility: hidden; pointer-events: none;' : ''}"
			aria-hidden={isHidden || undefined}
			inert={isHidden || undefined}
			class="absolute flex min-h-0 min-w-0 flex-col overflow-hidden"
		>
			<PaneView
				{pane}
				{ws}
				{tab}
				layerActive={isEntryActive && !isHidden}
				focused={isEntryActive && (isSoloShown || tab.activePaneId === pane.id)}
				canClose={true}
				{isTopLeft}
			/>
		</div>
	{/each}

	{#if showDividers}
		{#each geometry.splits as split (split.id)}
			{@const isH = split.axis === 'h'}
			{@const isDragging = activeSplitId === split.id}
			{@const posStyle = isH
				? `left: ${(split.x + split.width * split.ratio) * 100}%; top: ${split.y * 100}%; height: ${split.height * 100}%;`
				: `left: ${split.x * 100}%; top: ${(split.y + split.height * split.ratio) * 100}%; width: ${split.width * 100}%;`}
			<!-- svelte-ignore a11y_no_noninteractive_tabindex a11y_no_noninteractive_element_interactions -->
			<div
				role="separator"
				tabindex="0"
				aria-orientation={isH ? 'vertical' : 'horizontal'}
				aria-label={isH ? 'Resize split horizontally' : 'Resize split vertically'}
				aria-valuemin={10}
				aria-valuemax={90}
				aria-valuenow={Math.round(split.ratio * 100)}
				data-resize-handle={isH ? 'split-col' : 'split-row'}
				data-split-divider-id={split.id}
				data-split-axis={split.axis}
				style={posStyle}
				onpointerdown={(e) => startDividerDrag(e, split)}
				ondblclick={(e) => {
					e.stopPropagation();
					lattice.saveSplitNodeRatio(ws.id, tab.id, split.id, 0.5);
				}}
				onkeydown={(e) => handleDividerKeydown(e, split)}
				title="Drag to resize split (double-click to reset 50/50)"
				class="group absolute z-20 flex items-center justify-center focus:outline-none {isH
					? '-ml-1 w-2 cursor-col-resize'
					: '-mt-1 h-2 cursor-row-resize'}"
			>
				<div
					class="{isH ? 'h-full w-px' : 'h-px w-full'} transition-colors {isDragging
						? 'bg-ink/70'
						: 'bg-border-subtle group-hover:bg-ink/45 group-focus-visible:bg-ink/60'}"
				></div>
			</div>
		{/each}
	{/if}
</div>
