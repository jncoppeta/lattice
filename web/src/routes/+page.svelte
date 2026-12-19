<script lang="ts">
	import { Monitor, PanelLeft, ZoomIn, ZoomOut } from 'lucide-svelte';
	import Sidebar from '$lib/components/Sidebar.svelte';
	import PaneView from '$lib/components/PaneView.svelte';
	import ConnectionBanner from '$lib/components/ConnectionBanner.svelte';
	import ContextMenu from '$lib/components/ContextMenu.svelte';
	import PromptDialog from '$lib/components/PromptDialog.svelte';
	import Toast from '$lib/components/Toast.svelte';
	import AgentNotifications from '$lib/components/AgentNotifications.svelte';
	import type { Tab, WorkspaceItem } from '$lib/types';
	import { attachViewportTracker } from '$lib/terminal/viewport';
	import { lattice } from '$lib/state/lattice.svelte';
	import { latticeSettings } from '$lib/state/settings.svelte';

	let splitRootEl: HTMLDivElement | null = null;
	let activeDragHandle = $state<string | null>(null);
	let sidebarAnimating = $state(false);
	let sidebarAnimTimer: ReturnType<typeof setTimeout> | null = null;

	function toggleSidebarAnimated() {
		sidebarAnimating = true;
		if (sidebarAnimTimer) clearTimeout(sidebarAnimTimer);
		sidebarAnimTimer = setTimeout(() => {
			sidebarAnimating = false;
			sidebarAnimTimer = null;
		}, 250);
		lattice.sidebarOpen = !lattice.sidebarOpen;
	}
	let mobileDrawerDragX = $state<number | null>(null);
	let mobileDrawerWidthPx = $state(268);
	let mobileTouchStart: { x: number; y: number; at: number; locked: 'h' | 'v' | null } | null =
		null;

	function onMobileDrawerTouchStart(e: TouchEvent) {
		if (!lattice.isMobile || !lattice.sidebarOpen || e.touches.length !== 1) return;
		const t = e.touches[0];
		const el = e.currentTarget as HTMLElement;
		mobileDrawerWidthPx = Math.max(180, el.getBoundingClientRect().width || 268);
		mobileTouchStart = { x: t.clientX, y: t.clientY, at: e.timeStamp, locked: null };
	}

	function onMobileDrawerTouchMove(e: TouchEvent) {
		if (!mobileTouchStart || e.touches.length !== 1) return;
		const t = e.touches[0];
		const dx = t.clientX - mobileTouchStart.x;
		const dy = t.clientY - mobileTouchStart.y;
		if (!mobileTouchStart.locked) {
			if (Math.abs(dx) < 8 && Math.abs(dy) < 8) return;
			mobileTouchStart.locked = Math.abs(dx) > Math.abs(dy) * 1.25 && dx < 0 ? 'h' : 'v';
		}
		if (mobileTouchStart.locked === 'h') {
			e.preventDefault();
			mobileDrawerDragX = Math.max(-mobileDrawerWidthPx, Math.min(0, dx));
		}
	}

	function onMobileDrawerTouchEnd(e: TouchEvent) {
		if (!mobileTouchStart) return;
		const drag = mobileDrawerDragX;
		const elapsed = Math.max(1, e.timeStamp - mobileTouchStart.at);
		mobileTouchStart = null;
		mobileDrawerDragX = null;
		if (drag !== null) {
			const velocity = -drag / elapsed;
			if (-drag > mobileDrawerWidthPx * 0.35 || velocity > 0.35) {
				lattice.sidebarOpen = false;
			}
		}
	}

	let toggleTransform = $derived.by(() => {
		if (lattice.isMobile) {
			if (!lattice.sidebarOpen) return 'translate3d(10px, 0, 0)';
			if (mobileDrawerDragX !== null) {
				return `translate3d(calc(var(--lattice-drawer-w) - 38px + ${mobileDrawerDragX}px), 0, 0)`;
			}
			return 'translate3d(calc(var(--lattice-drawer-w) - 38px), 0, 0)';
		}
		const x = lattice.sidebarOpen ? Math.max(12, lattice.sidebarWidth - 38) : 12;
		return `translate3d(${x}px, 0, 0)`;
	});

	let mobileScrimStyle = $derived(
		mobileDrawerDragX !== null
			? `opacity: ${Math.max(0, Math.min(1, 1 + mobileDrawerDragX / mobileDrawerWidthPx))};`
			: ''
	);

	// Live drag overrides (cleared on pointer-up once persisted to session layout-state)
	let dragGridOverrides = $state<Record<string, { col: number; col_bottom: number; row: number }>>({});
	let customStackRatios = $state<Record<string, number[]>>({});

	function getGridRatios(tabKey: string, tab: Tab): { col: number; col_bottom: number; row: number } {
		const live = dragGridOverrides[tabKey];
		if (live) return live;
		return {
			col: tab.gridRatios?.col ?? (tab.ratios && tab.ratios.length >= 2 ? clampRatio(tab.ratios[0]) : 0.5),
			col_bottom: tab.gridRatios?.col_bottom ?? 0.5,
			row: tab.gridRatios?.row ?? 0.5
		};
	}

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

	function getStackRatios(tabKey: string, tab: Tab, count: number): number[] {
		const live = customStackRatios[tabKey];
		if (live && live.length === count) return live;
		if (tab.ratios && tab.ratios.length === count) return tab.ratios;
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
			lattice.setSidebarWidth(startW + (ev.clientX - startX), false);
		};
		const onUp = () => {
			activeDragHandle = null;
			lattice.setSidebarWidth(lattice.sidebarWidth, true);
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
		wsId: string,
		tab: Tab,
		stackIndex = 0,
		paneCount = 2
	) {
		if (e.button !== 0 || !splitRootEl) return;
		e.preventDefault();
		const tabKey = `${wsId}:${tab.id}`;
		const el = e.currentTarget as HTMLElement;
		el.setPointerCapture(e.pointerId);
		activeDragHandle = `${axis}-${stackIndex}`;
		const containerRect = splitRootEl.getBoundingClientRect();
		const startX = e.clientX;
		const startY = e.clientY;
		const baseGrid = getGridRatios(tabKey, tab);
		const baseStack = axis === 'stack' ? getStackRatios(tabKey, tab, paneCount) : [];
		const startVal =
			axis === 'col-top'
				? baseGrid.col
				: axis === 'col-bottom'
					? baseGrid.col_bottom
					: axis === 'row'
						? baseGrid.row
						: (baseStack[stackIndex] ?? 0.5);
		const startNext = axis === 'stack' ? (baseStack[stackIndex + 1] ?? 0.5) : 0;

		const onMove = (ev: PointerEvent) => {
			if (axis === 'col-top' || axis === 'col-bottom' || axis === 'row') {
				const cur = dragGridOverrides[tabKey] ?? baseGrid;
				const next = { ...cur };
				if (axis === 'col-top') {
					next.col = clampRatio(startVal + (ev.clientX - startX) / Math.max(1, containerRect.width));
				} else if (axis === 'col-bottom') {
					next.col_bottom = clampRatio(startVal + (ev.clientX - startX) / Math.max(1, containerRect.width));
				} else {
					next.row = clampRatio(startVal + (ev.clientY - startY) / Math.max(1, containerRect.height));
				}
				dragGridOverrides = { ...dragGridOverrides, [tabKey]: next };
			} else if (axis === 'stack') {
				const delta = (ev.clientY - startY) / Math.max(1, containerRect.height);
				const pairTotal = startVal + startNext;
				const nextA = Math.max(0.12, Math.min(pairTotal - 0.12, startVal + delta));
				const nextB = pairTotal - nextA;
				const copy = baseStack.slice();
				copy[stackIndex] = Math.round(nextA * 1000) / 1000;
				copy[stackIndex + 1] = Math.round(nextB * 1000) / 1000;
				customStackRatios = { ...customStackRatios, [tabKey]: copy };
			}
		};

		const onUp = () => {
			activeDragHandle = null;
			window.removeEventListener('pointermove', onMove);
			window.removeEventListener('pointerup', onUp);
			window.removeEventListener('pointercancel', onUp);
			if (axis === 'stack') {
				const finalStack = customStackRatios[tabKey];
				if (finalStack) {
					lattice.saveTabSplitRatios(wsId, tab.id, { ratios: finalStack });
					const next = { ...customStackRatios };
					delete next[tabKey];
					customStackRatios = next;
				}
			} else {
				const finalGrid = dragGridOverrides[tabKey];
				if (finalGrid) {
					lattice.saveTabSplitRatios(wsId, tab.id, {
						gridRatios: finalGrid,
						...(paneCount === 2 ? { ratios: [finalGrid.col, Math.round((1 - finalGrid.col) * 1000) / 1000] } : {})
					});
					const next = { ...dragGridOverrides };
					delete next[tabKey];
					dragGridOverrides = next;
				}
			}
		};
		window.addEventListener('pointermove', onMove);
		window.addEventListener('pointerup', onUp);
		window.addEventListener('pointercancel', onUp);
	}

	function handleGlobalKeydown(e: KeyboardEvent) {
		if ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key === ',') {
			e.preventDefault();
			if (lattice.settingsModalOpen) lattice.closeSettings();
			else lattice.openSettings('appearance');
		} else if ((e.ctrlKey || e.metaKey) && (e.key === '.' || e.key.toLowerCase() === 'k')) {
			e.preventDefault();
			lattice.paletteOpen = !lattice.paletteOpen;
		} else if (e.key === 'Escape') {
			const hadOverlay = Boolean(
				lattice.contextMenu ||
					lattice.promptDialog ||
					lattice.settingsModalOpen ||
					lattice.networkSettingsOpen ||
					lattice.managingComputerId ||
					lattice.devicesModalOpen ||
					lattice.watchModalOpen ||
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
			if (lattice.settingsModalOpen) lattice.closeSettings();
			if (lattice.networkSettingsOpen) lattice.networkSettingsOpen = false;
			if (lattice.managingComputerId) lattice.closeMachineModal();
			if (lattice.devicesModalOpen) lattice.closeDevicesModal();
			if (lattice.watchModalOpen) lattice.closeWatchModal();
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
	/**
	 * Resilient lazy modal loader: if the server was rebuilt while this tab was open and a
	 * hashed JS chunk no longer exists, catch the rejection cleanly and reload once instead
	 * of crashing Svelte into a 500 Internal Error screen!
	 */
	async function safeLazyImport<T>(loader: () => Promise<T>): Promise<T> {
		try {
			return await loader();
		} catch (err) {
			const msg = err instanceof Error ? err.message : String(err);
			if (
				typeof window !== 'undefined' &&
				/dynamically imported module|ChunkLoadError|Importing a module script failed|Failed to fetch/i.test(
					msg
				)
			) {
				try {
					const last = Number(window.sessionStorage.getItem('lattice:chunk-reload-at') || '0');
					if (Date.now() - last > 15_000) {
						window.sessionStorage.setItem('lattice:chunk-reload-at', String(Date.now()));
						window.location.reload();
					}
				} catch {
					window.location.reload();
				}
			}
			throw err;
		}
	}

	let activeTabKey = $derived(`${lattice.activeWorkspace.id}:${lattice.activeTab.id}`);
	let mountedTabEntries = $derived.by(() => {
		if (!lattice.bootstrapped) return [];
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
		<!-- Single persistent collapse/expand button: constant top: 8px (Δy = 0) & locked 28x28 / 16x16 icon -->
		<button
			type="button"
			onclick={toggleSidebarAnimated}
			style="transform: {toggleTransform};"
			class="lattice-sidebar-toggle absolute top-2 left-0 z-[45] flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink {sidebarAnimating
				? 'is-animating'
				: ''} {activeDragHandle === 'sidebar' || mobileDrawerDragX !== null
				? 'is-instant'
				: ''}"
			aria-label={lattice.sidebarOpen ? 'Collapse sidebar' : 'Open sidebar'}
			aria-expanded={lattice.sidebarOpen}
			title={lattice.sidebarOpen ? 'Collapse sidebar' : 'Open sidebar'}
			data-sidebar-toggle
		>
			<PanelLeft class="h-4 w-4 shrink-0" />
		</button>

		{#if !lattice.isMobile}
			<!-- Desktop smooth sliding sidebar tray: rigid inner container prevents any icon/text squishing -->
			<div
				class={[
					'lattice-sidebar-tray relative flex h-full shrink-0 justify-end overflow-hidden',
					{
						'is-open': lattice.sidebarOpen,
						'is-animating': sidebarAnimating,
						'is-resizing': activeDragHandle === 'sidebar'
					}
				]}
				style="width: {lattice.sidebarOpen ? lattice.sidebarWidth + 1 : 0}px;"
				aria-hidden={!lattice.sidebarOpen}
				inert={!lattice.sidebarOpen}
				data-sidebar-tray
			>
				<div class="flex h-full shrink-0" style="width: {lattice.sidebarWidth + 1}px;">
					<Sidebar />
					<!-- Resizable sidebar divider line -->
					<div
						role="separator"
						aria-orientation="vertical"
						aria-label="Resize sidebar"
						tabindex="-1"
						data-resize-handle="sidebar"
						onpointerdown={startSidebarResize}
						ondblclick={() => lattice.setSidebarWidth(240, true)}
						title="Drag to resize sidebar (double-click to reset)"
						class="group relative z-10 w-px shrink-0 cursor-col-resize bg-border-subtle transition-colors hover:bg-sky-400/60 {activeDragHandle ===
						'sidebar'
							? 'bg-sky-400/80'
							: ''}"
					>
						<div class="absolute inset-y-0 -left-1.5 -right-1.5"></div>
					</div>
				</div>
			</div>
		{:else}
			<!-- Mobile GPU-composited scrim + slide-over drawer (Ovis-grade smooth transition & swipe-to-close) -->
			<button
				type="button"
				onclick={() => (lattice.sidebarOpen = false)}
				style={mobileScrimStyle}
				class={[
					'lattice-mobile-scrim fixed inset-0 z-30 bg-black/55 backdrop-blur-[1px]',
					{
						'is-open': lattice.sidebarOpen,
						'is-dragging': mobileDrawerDragX !== null
					}
				]}
				aria-label="Close sidebar drawer"
				aria-hidden={!lattice.sidebarOpen}
				tabindex={lattice.sidebarOpen ? 0 : -1}
				data-mobile-scrim
			></button>

			<div
				role="dialog"
				aria-modal={lattice.sidebarOpen ? 'true' : undefined}
				aria-label="Navigation drawer"
				aria-hidden={!lattice.sidebarOpen}
				inert={!lattice.sidebarOpen}
				data-mobile-drawer
				ontouchstart={onMobileDrawerTouchStart}
				ontouchmove={onMobileDrawerTouchMove}
				ontouchend={onMobileDrawerTouchEnd}
				ontouchcancel={onMobileDrawerTouchEnd}
				style={mobileDrawerDragX !== null
					? `transform: translate3d(${mobileDrawerDragX}px, 0, 0);`
					: ''}
				class={[
					'lattice-mobile-drawer fixed inset-y-0 left-0 z-40 flex h-full',
					{
						'is-open': lattice.sidebarOpen,
						'is-dragging': mobileDrawerDragX !== null
					}
				]}
			>
				<Sidebar />
			</div>
		{/if}

		<main class="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
			<ConnectionBanner />
			<div {@attach bindSplitRoot} class="relative flex min-h-0 min-w-0 flex-1 overflow-hidden">
				{#each mountedTabEntries as entry (entry.key)}
					{@const isEntryActive = entry.key === activeTabKey}
					{@const zoomedTarget = entry.tab.zoomedPane
						? entry.tab.panes.find((p) => p.id === entry.tab.zoomedPane)
						: undefined}
					{@const tabPanes = zoomedTarget
						? [zoomedTarget]
						: lattice.isMobile && entry.tab.panes.length > 1
							? [
									entry.tab.panes.find((p) => p.id === entry.tab.activePaneId) ??
										entry.tab.panes[0]
								]
							: entry.tab.panes}
					{@const grid = getGridRatios(entry.key, entry.tab)}
					{@const ratios = getStackRatios(entry.key, entry.tab, tabPanes.length)}
					<div
						data-tab-layer={entry.key}
						data-tab-layer-active={isEntryActive ? 'true' : 'false'}
						style={isEntryActive
							? 'contain: strict;'
							: 'visibility: hidden; pointer-events: none; contain: strict;'}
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
									focused={isEntryActive}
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
												startSplitResize(e, 'stack', entry.ws.id, entry.tab, idx - 1, tabPanes.length)}
											ondblclick={() => {
												const copy = { ...customStackRatios };
												delete copy[entry.key];
												customStackRatios = copy;
												lattice.saveTabSplitRatios(entry.ws.id, entry.tab.id, {
													ratios: Array.from({ length: tabPanes.length }, () => 1 / tabPanes.length)
												});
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
									style="flex: {grid.col} 1 0%;"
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
									onpointerdown={(e) => startSplitResize(e, 'col-top', entry.ws.id, entry.tab, 0, 2)}
									ondblclick={() =>
										lattice.saveTabSplitRatios(entry.ws.id, entry.tab.id, {
											gridRatios: { ...grid, col: 0.5 },
											ratios: [0.5, 0.5]
										})}
									title="Drag to resize horizontally (double-click to reset)"
									class="relative z-10 w-1 shrink-0 cursor-col-resize bg-border-subtle transition-colors hover:bg-sky-400/60 {activeDragHandle ===
									'col-top-0'
										? 'bg-sky-400/80'
										: ''}"
								>
									<div class="absolute inset-y-0 -left-1 -right-1"></div>
								</div>
								<div
									style="flex: {1 - grid.col} 1 0%;"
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
									style="flex: {grid.row} 1 0%;"
									class="flex min-h-0 min-w-0 flex-row overflow-hidden"
								>
									<div
										style="flex: {grid.col} 1 0%;"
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
										onpointerdown={(e) => startSplitResize(e, 'col-top', entry.ws.id, entry.tab, 0, tabPanes.length)}
										ondblclick={() =>
											lattice.saveTabSplitRatios(entry.ws.id, entry.tab.id, {
												gridRatios: { ...grid, col: 0.5 }
											})}
										class="relative z-10 w-1 shrink-0 cursor-col-resize bg-border-subtle transition-colors hover:bg-sky-400/60 {activeDragHandle ===
										'col-top-0'
											? 'bg-sky-400/80'
											: ''}"
									>
										<div class="absolute inset-y-0 -left-1 -right-1"></div>
									</div>
									<div
										style="flex: {1 - grid.col} 1 0%;"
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
									onpointerdown={(e) => startSplitResize(e, 'row', entry.ws.id, entry.tab, 0, tabPanes.length)}
									ondblclick={() =>
										lattice.saveTabSplitRatios(entry.ws.id, entry.tab.id, {
											gridRatios: { ...grid, row: 0.5 }
										})}
									class="relative z-10 h-1 shrink-0 cursor-row-resize bg-border-subtle transition-colors hover:bg-sky-400/60 {activeDragHandle ===
									'row-0'
										? 'bg-sky-400/80'
										: ''}"
								>
									<div class="absolute inset-x-0 -top-1 -bottom-1"></div>
								</div>

								<div
									style="flex: {1 - grid.row} 1 0%;"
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
											style="flex: {grid.col_bottom} 1 0%;"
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
											onpointerdown={(e) => startSplitResize(e, 'col-bottom', entry.ws.id, entry.tab, 0, tabPanes.length)}
											ondblclick={() =>
												lattice.saveTabSplitRatios(entry.ws.id, entry.tab.id, {
													gridRatios: { ...grid, col_bottom: 0.5 }
												})}
											class="relative z-10 w-1 shrink-0 cursor-col-resize bg-border-subtle transition-colors hover:bg-sky-400/60 {activeDragHandle ===
											'col-bottom-0'
												? 'bg-sky-400/80'
												: ''}"
										>
											<div class="absolute inset-y-0 -left-1 -right-1"></div>
										</div>
										<div
											style="flex: {1 - grid.col_bottom} 1 0%;"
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

			<!-- Clean Ovis-style bottom frame bar: Host › Workspace + CPU/Memory/Disk on left; m:w:t:p target & zoom on right (zero horizontal shift!) -->
			<footer
				data-bottom-bar
				class="hidden h-9 shrink-0 items-center justify-between gap-4 border-t border-border-subtle bg-panel px-4 font-mono text-[11px] text-ink-dim select-none tabular-nums md:flex"
			>
				<div class="flex min-w-0 items-center gap-2.5 truncate">
					<span class="flex shrink-0 items-center gap-1.5 text-ink-muted" data-footer-host>
						<Monitor class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
						<span class="font-sans font-medium text-ink">{lattice.activeHostDisplayName}</span>
						{#if lattice.activeWorkspace.id !== 'pending'}
							<span class="text-ink-dim">›</span>
							<span class="font-sans text-ink-muted">{lattice.activeWorkspace.name}</span>
						{/if}
					</span>
					{#if latticeSettings.data.pcLoadInFooter && lattice.activeHostMetrics}
						{@const hm = lattice.activeHostMetrics}
						<span class="hidden shrink-0 items-center gap-1.5 text-ink-dim lg:inline-flex" data-footer-host-metrics>
							{#if hm.cpu_percent !== null}
								<span>CPU {hm.cpu_percent}%</span>
							{/if}
							{#if hm.memory_percent !== null}
								<span>·</span>
								<span>Memory {hm.memory_percent}%</span>
							{/if}
							{#if hm.disk_percent !== null}
								<span>·</span>
								<span>Disk {hm.disk_percent}%</span>
							{/if}
						</span>
					{/if}
				</div>

				<div class="flex shrink-0 items-center gap-2.5">
					{#if lattice.activeWorkspace.id !== 'pending'}
						<div class="flex shrink-0 items-center gap-1.5">
							<span class="shrink-0 text-ink-muted" data-footer-target>{lattice.activeFullAddress}</span>
							<span>·</span>
							<span class="max-w-36 truncate">{lattice.activePane.model}</span>
						</div>
						<span class="text-border-strong">|</span>
					{/if}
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
				</div>
			</footer>
		</main>
	</div>

	{#if lattice.settingsModalOpen}
		{#await safeLazyImport(() => import('$lib/components/SettingsModal.svelte')) then { default: SettingsModal }}
			<SettingsModal
				open={lattice.settingsModalOpen}
				initialPage={lattice.settingsInitialPage}
				onClose={() => lattice.closeSettings()}
			/>
		{:catch}
			<div class="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4">
				<div class="rounded-xl border border-border-strong bg-panel p-5 text-sm text-ink shadow-xl">
					<p class="font-medium">Lattice updated — reloading settings…</p>
					<div class="mt-3 flex justify-end gap-2">
						<button type="button" onclick={() => lattice.closeSettings()} class="rounded-lg border border-border-subtle px-3 py-1.5 text-xs text-ink-muted hover:text-ink">Close</button>
						<button type="button" onclick={() => window.location.reload()} class="rounded-lg border border-border-strong bg-elevated px-3 py-1.5 text-xs font-medium text-ink">Reload</button>
					</div>
				</div>
			</div>
		{/await}
	{/if}
	{#if lattice.paletteOpen}
		{#await safeLazyImport(() => import('$lib/components/CommandPalette.svelte')) then { default: CommandPalette }}
			<CommandPalette />
		{:catch}
			{void 0}
		{/await}
	{/if}
	{#if lattice.addComputerOpen}
		{#await safeLazyImport(() => import('$lib/components/AddComputerModal.svelte')) then { default: AddComputerModal }}
			<AddComputerModal />
		{:catch}
			{void 0}
		{/await}
	{/if}
	{#if lattice.networkSettingsOpen}
		{#await safeLazyImport(() => import('$lib/components/NetworkSettingsModal.svelte')) then { default: NetworkSettingsModal }}
			<NetworkSettingsModal />
		{:catch}
			{void 0}
		{/await}
	{/if}
	{#if lattice.managingComputerId}
		{#await safeLazyImport(() => import('$lib/components/MachineModal.svelte')) then { default: MachineModal }}
			<MachineModal />
		{:catch}
			{void 0}
		{/await}
	{/if}
	{#if lattice.devicesModalOpen || lattice.pairingRequired}
		{#await safeLazyImport(() => import('$lib/components/DevicesModal.svelte')) then { default: DevicesModal }}
			<DevicesModal />
		{:catch}
			{void 0}
		{/await}
	{/if}
	{#if lattice.watchModalOpen}
		{#await safeLazyImport(() => import('$lib/components/WatchModal.svelte')) then { default: WatchModal }}
			<WatchModal />
		{:catch}
			{void 0}
		{/await}
	{/if}
	<PromptDialog />
	<ContextMenu />
	<AgentNotifications />
	<Toast />
</div>
