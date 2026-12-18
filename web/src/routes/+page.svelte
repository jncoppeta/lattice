<script lang="ts">
	import { ZoomIn, ZoomOut } from 'lucide-svelte';
	import Sidebar from '$lib/components/Sidebar.svelte';
	import PaneView from '$lib/components/PaneView.svelte';
	import Composer from '$lib/components/Composer.svelte';
	import CommandPalette from '$lib/components/CommandPalette.svelte';
	import ConnectionBanner from '$lib/components/ConnectionBanner.svelte';
	import ContextMenu from '$lib/components/ContextMenu.svelte';
	import DevicesModal from '$lib/components/DevicesModal.svelte';
	import MachineModal from '$lib/components/MachineModal.svelte';
	import OpenTunnelModal from '$lib/components/OpenTunnelModal.svelte';
	import PromptDialog from '$lib/components/PromptDialog.svelte';
	import Toast from '$lib/components/Toast.svelte';
	import type { Tab, WorkspaceItem } from '$lib/types';
	import { attachViewportTracker } from '$lib/terminal/viewport';
	import { lattice } from '$lib/state/lattice.svelte';

	let splitRootEl: HTMLDivElement | null = null;
	let activeDragHandle = $state<string | null>(null);

	// Split ratios: horizontal top/bottom splits, vertical row split, and custom stacked vertical ratios
	let colRatio = $state(0.5);
	let colRatioBottom = $state(0.5);
	let rowRatio = $state(0.5);
	let customStackRatios = $state<Record<string, number[]>>({});

	function bindSplitRoot(el: HTMLDivElement) {
		splitRootEl = el;
		return () => {
			if (splitRootEl === el) splitRootEl = null;
		};
	}

	function attachShell(_el: HTMLDivElement) {
		const stopViewport = attachViewportTracker();
		const syncWidth = () => lattice.syncViewportWidth(window.innerWidth);
		syncWidth();
		window.addEventListener('resize', syncWidth);
		return () => {
			stopViewport();
			window.removeEventListener('resize', syncWidth);
		};
	}

	function clampRatio(v: number): number {
		return Math.max(0.15, Math.min(0.85, v));
	}

	function getStackRatios(tabKey: string, count: number): number[] {
		const saved = customStackRatios[tabKey];
		if (saved && saved.length === count) return saved;
		return Array.from({ length: count }, () => 1 / Math.max(1, count));
	}

	function startSidebarResize(e: PointerEvent) {
		if (e.button !== 0) return;
		e.preventDefault();
		const el = e.currentTarget as HTMLElement;
		el.setPointerCapture(e.pointerId);
		activeDragHandle = 'sidebar';
		const startX = e.clientX;
		const startW = lattice.sidebarWidth;

		const onMove = (ev: PointerEvent) => {
			lattice.setSidebarWidth(startW + (ev.clientX - startX));
		};
		const onUp = () => {
			activeDragHandle = null;
			window.removeEventListener('pointermove', onMove);
			window.removeEventListener('pointerup', onUp);
			window.removeEventListener('pointercancel', onUp);
		};
		window.addEventListener('pointermove', onMove);
		window.addEventListener('pointerup', onUp);
		window.addEventListener('pointercancel', onUp);
	}

	function startSplitResize(
		e: PointerEvent,
		axis: 'col-top' | 'col-bottom' | 'row' | 'stack',
		stackIndex = 0,
		tabKey = '',
		paneCount = 2
	) {
		if (e.button !== 0 || !splitRootEl) return;
		e.preventDefault();
		const el = e.currentTarget as HTMLElement;
		el.setPointerCapture(e.pointerId);
		activeDragHandle = `${axis}-${stackIndex}`;
		const containerRect = splitRootEl.getBoundingClientRect();
		const startX = e.clientX;
		const startY = e.clientY;
		const baseStack = axis === 'stack' ? getStackRatios(tabKey, paneCount) : [];
		const startVal =
			axis === 'col-top'
				? colRatio
				: axis === 'col-bottom'
					? colRatioBottom
					: axis === 'row'
						? rowRatio
						: (baseStack[stackIndex] ?? 0.5);
		const startNext = axis === 'stack' ? (baseStack[stackIndex + 1] ?? 0.5) : 0;

		const onMove = (ev: PointerEvent) => {
			if (axis === 'col-top') {
				const delta = (ev.clientX - startX) / Math.max(1, containerRect.width);
				colRatio = clampRatio(startVal + delta);
			} else if (axis === 'col-bottom') {
				const delta = (ev.clientX - startX) / Math.max(1, containerRect.width);
				colRatioBottom = clampRatio(startVal + delta);
			} else if (axis === 'row') {
				const delta = (ev.clientY - startY) / Math.max(1, containerRect.height);
				rowRatio = clampRatio(startVal + delta);
			} else if (axis === 'stack' && tabKey) {
				const delta = (ev.clientY - startY) / Math.max(1, containerRect.height);
				const pairTotal = startVal + startNext;
				const nextA = Math.max(0.12, Math.min(pairTotal - 0.12, startVal + delta));
				const nextB = pairTotal - nextA;
				const copy = baseStack.slice();
				copy[stackIndex] = nextA;
				copy[stackIndex + 1] = nextB;
				customStackRatios = { ...customStackRatios, [tabKey]: copy };
			}
		};

		const onUp = () => {
			activeDragHandle = null;
			window.removeEventListener('pointermove', onMove);
			window.removeEventListener('pointerup', onUp);
			window.removeEventListener('pointercancel', onUp);
		};
		window.addEventListener('pointermove', onMove);
		window.addEventListener('pointerup', onUp);
		window.addEventListener('pointercancel', onUp);
	}

	function handleGlobalKeydown(e: KeyboardEvent) {
		if ((e.ctrlKey || e.metaKey) && e.shiftKey && !e.altKey && e.key.toLowerCase() === 'j') {
			e.preventDefault();
			lattice.toggleActivePaneLens();
		} else if ((e.ctrlKey || e.metaKey) && (e.key === '.' || e.key.toLowerCase() === 'k')) {
			e.preventDefault();
			lattice.paletteOpen = !lattice.paletteOpen;
		} else if (e.key === 'Escape') {
			const hadOverlay = Boolean(
				lattice.contextMenu ||
					lattice.promptDialog ||
					lattice.managingComputerId ||
					lattice.devicesModalOpen ||
					lattice.paletteOpen ||
					lattice.addComputerOpen ||
					(lattice.isMobile && lattice.sidebarOpen)
			);
			if (hadOverlay) {
				e.preventDefault();
				e.stopPropagation();
			}
			if (lattice.contextMenu) lattice.closeContextMenu();
			if (lattice.promptDialog) lattice.closePromptDialog();
			if (lattice.managingComputerId) lattice.closeMachineModal();
			if (lattice.devicesModalOpen) lattice.closeDevicesModal();
			if (lattice.paletteOpen) lattice.paletteOpen = false;
			if (lattice.addComputerOpen) lattice.addComputerOpen = false;
			if (lattice.isMobile && lattice.sidebarOpen) lattice.sidebarOpen = false;
		}
	}

	/**
	 * Persistent tab layer pool: keeps visited & pre-warmed tabs mounted in isolated hidden layers
	 * with a stable entry list so warm workspace/tab switches touch ONLY the two affected layers
	 * with zero array rebuild, zero xterm teardown, and zero WebSocket reconnect.
	 */
	let activeTabKey = $derived(`${lattice.activeWorkspace.id}:${lattice.activeTab.id}`);
	let mountedTabEntries = $derived.by(() => {
		const keySet = new Set<string>(lattice.mountedTabKeys);
		if (lattice.activeWorkspace.id !== 'pending' && lattice.activeTab.id !== 'pending') {
			keySet.add(`${lattice.activeWorkspace.id}:${lattice.activeTab.id}`);
		}
		const list: { key: string; ws: WorkspaceItem; tab: Tab }[] = [];
		for (const ws of lattice.workspaces) {
			for (const tab of ws.tabs) {
				const key = `${ws.id}:${tab.id}`;
				if (keySet.has(key)) {
					list.push({ key, ws, tab });
				}
			}
		}
		return list;
	});
</script>

<svelte:window onkeydowncapture={handleGlobalKeydown} />

<div
	{@attach attachShell}
	style="height: var(--app-height, 100dvh);"
	class="flex w-screen flex-col overflow-hidden bg-canvas text-ink {activeDragHandle
		? 'select-none'
		: ''}"
>
	<div class="relative flex min-h-0 flex-1 overflow-hidden">
		{#if lattice.sidebarOpen && !lattice.isMobile}
			<Sidebar />
			<!-- Resizable sidebar divider line -->
			<div
				role="separator"
				aria-orientation="vertical"
				aria-label="Resize sidebar"
				tabindex="-1"
				data-resize-handle="sidebar"
				onpointerdown={startSidebarResize}
				ondblclick={() => lattice.setSidebarWidth(240)}
				title="Drag to resize sidebar (double-click to reset)"
				class="group relative z-10 w-1 shrink-0 cursor-col-resize bg-border-subtle transition-colors hover:bg-sky-400/60 {activeDragHandle ===
				'sidebar'
					? 'bg-sky-400/80'
					: ''}"
			>
				<div class="absolute inset-y-0 -left-1 -right-1"></div>
			</div>
		{/if}

		{#if lattice.sidebarOpen && lattice.isMobile}
			<div
				class="fixed inset-0 z-40 flex"
				role="dialog"
				aria-modal="true"
				aria-label="Navigation drawer"
				data-mobile-drawer
			>
				<Sidebar />
				<button
					type="button"
					onclick={() => (lattice.sidebarOpen = false)}
					class="flex-1 bg-black/60 backdrop-blur-[1px]"
					aria-label="Close sidebar drawer"
				></button>
			</div>
		{/if}

		<main class="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
			<ConnectionBanner />
			<div {@attach bindSplitRoot} class="relative flex min-h-0 min-w-0 flex-1 overflow-hidden">
				{#each mountedTabEntries as entry (entry.key)}
					{@const isEntryActive = entry.key === activeTabKey}
					{@const tabPanes =
						lattice.isMobile && entry.tab.panes.length > 1
							? [
									entry.tab.panes.find((p) => p.id === entry.tab.activePaneId) ??
										entry.tab.panes[0]
								]
							: entry.tab.panes}
					{@const ratios = getStackRatios(entry.key, tabPanes.length)}
					<div
						data-tab-layer={entry.key}
						data-tab-layer-active={isEntryActive ? 'true' : 'false'}
						style={isEntryActive
							? ''
							: 'visibility: hidden; pointer-events: none;'}
						class="absolute inset-0 flex min-h-0 min-w-0 overflow-hidden {isEntryActive
							? 'z-10'
							: 'z-0'}"
					>
						{#if tabPanes.length <= 1}
							{#each tabPanes as pane (pane.id)}
								<PaneView
									{pane}
									ws={entry.ws}
									tab={entry.tab}
									layerActive={isEntryActive}
									focused={isEntryActive && pane.id === entry.tab.activePaneId}
									canClose={entry.tab.panes.length > 1}
								/>
							{/each}
						{:else if entry.tab.layout === 'split-v'}
							<!-- Vertical stack with draggable horizontal split lines between every pane -->
							<div class="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
								{#each tabPanes as pane, idx (pane.id)}
									{#if idx > 0}
										<div
											role="separator"
											aria-orientation="horizontal"
											aria-label="Resize panes vertically"
											tabindex="-1"
											data-resize-handle="split-row"
											onpointerdown={(e) =>
												startSplitResize(e, 'stack', idx - 1, entry.key, tabPanes.length)}
											ondblclick={() => {
												const copy = { ...customStackRatios };
												delete copy[entry.key];
												customStackRatios = copy;
											}}
											title="Drag to resize vertically (double-click to reset)"
											class="relative z-10 h-1 shrink-0 cursor-row-resize bg-border-subtle transition-colors hover:bg-sky-400/60 {activeDragHandle ===
											`stack-${idx - 1}`
												? 'bg-sky-400/80'
												: ''}"
										>
											<div class="absolute inset-x-0 -top-1 -bottom-1"></div>
										</div>
									{/if}
									<div
										style="flex: {ratios[idx] ?? 1 / tabPanes.length} 1 0%;"
										class="flex min-h-0 min-w-0 overflow-hidden"
									>
										<PaneView
											{pane}
											ws={entry.ws}
											tab={entry.tab}
											layerActive={isEntryActive}
											focused={isEntryActive && pane.id === entry.tab.activePaneId}
											canClose={entry.tab.panes.length > 1}
										/>
									</div>
								{/each}
							</div>
						{:else if tabPanes.length === 2}
							<!-- 2-pane side-by-side split with draggable vertical divider line -->
							<div class="flex min-h-0 min-w-0 flex-1 flex-row overflow-hidden">
								<div
									style="flex: {colRatio} 1 0%;"
									class="flex min-h-0 min-w-0 overflow-hidden"
								>
									<PaneView
										pane={tabPanes[0]}
										ws={entry.ws}
										tab={entry.tab}
										layerActive={isEntryActive}
										focused={isEntryActive && tabPanes[0].id === entry.tab.activePaneId}
										canClose={true}
									/>
								</div>
								<div
									role="separator"
									aria-orientation="vertical"
									aria-label="Resize panes horizontally"
									tabindex="-1"
									data-resize-handle="split-col"
									onpointerdown={(e) => startSplitResize(e, 'col-top')}
									ondblclick={() => (colRatio = 0.5)}
									title="Drag to resize horizontally (double-click to reset)"
									class="relative z-10 w-1 shrink-0 cursor-col-resize bg-border-subtle transition-colors hover:bg-sky-400/60 {activeDragHandle ===
									'col-top-0'
										? 'bg-sky-400/80'
										: ''}"
								>
									<div class="absolute inset-y-0 -left-1 -right-1"></div>
								</div>
								<div
									style="flex: {1 - colRatio} 1 0%;"
									class="flex min-h-0 min-w-0 overflow-hidden"
								>
									<PaneView
										pane={tabPanes[1]}
										ws={entry.ws}
										tab={entry.tab}
										layerActive={isEntryActive}
										focused={isEntryActive && tabPanes[1].id === entry.tab.activePaneId}
										canClose={true}
									/>
								</div>
							</div>
						{:else}
							<!-- 3-4 pane 2x2 layout with draggable horizontal AND vertical split lines -->
							<div class="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
								<div
									style="flex: {rowRatio} 1 0%;"
									class="flex min-h-0 min-w-0 flex-row overflow-hidden"
								>
									<div
										style="flex: {colRatio} 1 0%;"
										class="flex min-h-0 min-w-0 overflow-hidden"
									>
										<PaneView
											pane={tabPanes[0]}
											ws={entry.ws}
											tab={entry.tab}
											layerActive={isEntryActive}
											focused={isEntryActive && tabPanes[0].id === entry.tab.activePaneId}
											canClose={true}
										/>
									</div>
									<div
										role="separator"
										aria-orientation="vertical"
										aria-label="Resize top panes horizontally"
										tabindex="-1"
										data-resize-handle="split-col"
										onpointerdown={(e) => startSplitResize(e, 'col-top')}
										ondblclick={() => (colRatio = 0.5)}
										class="relative z-10 w-1 shrink-0 cursor-col-resize bg-border-subtle transition-colors hover:bg-sky-400/60 {activeDragHandle ===
										'col-top-0'
											? 'bg-sky-400/80'
											: ''}"
									>
										<div class="absolute inset-y-0 -left-1 -right-1"></div>
									</div>
									<div
										style="flex: {1 - colRatio} 1 0%;"
										class="flex min-h-0 min-w-0 overflow-hidden"
									>
										<PaneView
											pane={tabPanes[1]}
											ws={entry.ws}
											tab={entry.tab}
											layerActive={isEntryActive}
											focused={isEntryActive && tabPanes[1].id === entry.tab.activePaneId}
											canClose={true}
										/>
									</div>
								</div>

								<div
									role="separator"
									aria-orientation="horizontal"
									aria-label="Resize pane rows vertically"
									tabindex="-1"
									data-resize-handle="split-row"
									onpointerdown={(e) => startSplitResize(e, 'row')}
									ondblclick={() => (rowRatio = 0.5)}
									class="relative z-10 h-1 shrink-0 cursor-row-resize bg-border-subtle transition-colors hover:bg-sky-400/60 {activeDragHandle ===
									'row-0'
										? 'bg-sky-400/80'
										: ''}"
								>
									<div class="absolute inset-x-0 -top-1 -bottom-1"></div>
								</div>

								<div
									style="flex: {1 - rowRatio} 1 0%;"
									class="flex min-h-0 min-w-0 flex-row overflow-hidden"
								>
									{#if tabPanes.length === 3}
										<PaneView
											pane={tabPanes[2]}
											ws={entry.ws}
											tab={entry.tab}
											layerActive={isEntryActive}
											focused={isEntryActive && tabPanes[2].id === entry.tab.activePaneId}
											canClose={true}
										/>
									{:else}
										<div
											style="flex: {colRatioBottom} 1 0%;"
											class="flex min-h-0 min-w-0 overflow-hidden"
										>
											<PaneView
												pane={tabPanes[2]}
												ws={entry.ws}
												tab={entry.tab}
												layerActive={isEntryActive}
												focused={isEntryActive && tabPanes[2].id === entry.tab.activePaneId}
												canClose={true}
											/>
										</div>
										<div
											role="separator"
											aria-orientation="vertical"
											aria-label="Resize bottom panes horizontally"
											tabindex="-1"
											data-resize-handle="split-col"
											onpointerdown={(e) => startSplitResize(e, 'col-bottom')}
											ondblclick={() => (colRatioBottom = 0.5)}
											class="relative z-10 w-1 shrink-0 cursor-col-resize bg-border-subtle transition-colors hover:bg-sky-400/60 {activeDragHandle ===
											'col-bottom-0'
												? 'bg-sky-400/80'
												: ''}"
										>
											<div class="absolute inset-y-0 -left-1 -right-1"></div>
										</div>
										<div
											style="flex: {1 - colRatioBottom} 1 0%;"
											class="flex min-h-0 min-w-0 overflow-hidden"
										>
											<PaneView
												pane={tabPanes[3]}
												ws={entry.ws}
												tab={entry.tab}
												layerActive={isEntryActive}
												focused={isEntryActive && tabPanes[3].id === entry.tab.activePaneId}
												canClose={true}
											/>
										</div>
									{/if}
								</div>
							</div>
						{/if}
					</div>
				{/each}
			</div>

			{#if lattice.activePane.lens === 'chat'}
				<Composer />
			{/if}

			<!-- Clean theme-matched bottom frame bar aligned with sidebar utility bar -->
			<footer
				data-bottom-bar
				class="hidden h-9 shrink-0 items-center justify-between border-t border-border-subtle bg-panel px-4 font-mono text-[11px] text-ink-dim select-none md:flex"
			>
				<div class="flex min-w-0 items-center gap-2.5 truncate">
					<span class="text-ink-muted">{lattice.activeTargetCode}</span>
					<span>·</span>
					<span class="truncate">{lattice.activePane.model}</span>
				</div>

				<div class="flex shrink-0 items-center gap-1">
					<button
						type="button"
						onclick={() => lattice.zoomOut()}
						disabled={lattice.terminalFontSize <= 8}
						class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink disabled:opacity-35"
						aria-label="Zoom out"
						title="Zoom out"
					>
						<ZoomOut class="h-3.5 w-3.5" />
					</button>
					<button
						type="button"
						onclick={() => lattice.resetZoom()}
						class="min-w-10 rounded px-1.5 py-0.5 text-center text-[10px] text-ink-muted hover:bg-hover hover:text-ink"
						title="Reset zoom"
					>
						{lattice.zoomPercent}%
					</button>
					<button
						type="button"
						onclick={() => lattice.zoomIn()}
						disabled={lattice.terminalFontSize >= 22}
						class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink disabled:opacity-35"
						aria-label="Zoom in"
						title="Zoom in"
					>
						<ZoomIn class="h-3.5 w-3.5" />
					</button>
				</div>
			</footer>
		</main>
	</div>

	<CommandPalette />
	<OpenTunnelModal />
	<MachineModal />
	<DevicesModal />
	<PromptDialog />
	<ContextMenu />
	<Toast />
</div>
