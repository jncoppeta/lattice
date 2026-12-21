<script lang="ts">
	import { Loader2, Monitor, PanelLeft, ZoomIn, ZoomOut } from 'lucide-svelte';
	import AccessGate from '$lib/components/AccessGate.svelte';
	import Sidebar from '$lib/components/Sidebar.svelte';
	import SplitTreeView from '$lib/components/SplitTreeView.svelte';
	import ConnectionBanner from '$lib/components/ConnectionBanner.svelte';
	import ContextMenu from '$lib/components/ContextMenu.svelte';
	import PromptDialog from '$lib/components/PromptDialog.svelte';
	import SecretPromptModal from '$lib/components/SecretPromptModal.svelte';
	import Toast from '$lib/components/Toast.svelte';
	import AgentNotifications from '$lib/components/AgentNotifications.svelte';
	import type { Tab, WorkspaceItem } from '$lib/types';
	import { attachViewportTracker } from '$lib/terminal/viewport';
	import { lattice } from '$lib/state/lattice.svelte';
	import { latticeSettings } from '$lib/state/settings.svelte';
	import { updatesStore } from '$lib/state/updates.svelte';
	import { cleanReloadParamFromUrl, hardReloadApp, isStaleChunkError } from '$lib/reload';
	import { matchAppShortcut } from '$lib/shortcuts';

	let activeDragHandle = $state<string | null>(null);
	let splitDragging = $state(false);
	let sidebarAnimating = $state(false);
	let sidebarPeeking = $state(false);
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

	function attachShell(_el: HTMLDivElement) {
		cleanReloadParamFromUrl();
		const stopViewport = attachViewportTracker();
		const syncWidth = () => lattice.syncViewportWidth(window.innerWidth);
		syncWidth();
		window.addEventListener('resize', syncWidth);
		return () => {
			stopViewport();
			window.removeEventListener('resize', syncWidth);
		};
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

	$effect(() => {
		updatesStore.setToastHandler((msg, durationMs) => lattice.showToast(msg, durationMs));
	});

	function handleGlobalKeydown(e: KeyboardEvent) {
		if (e.key === 'Escape') {
			const hadOverlay = Boolean(
				lattice.contextMenu ||
					lattice.promptDialog ||
					lattice.settingsModalOpen ||
					lattice.networkSettingsOpen ||
					lattice.managingComputerId ||
					lattice.devicesModalOpen ||
					lattice.watchModalOpen ||
					lattice.traceModalOpen ||
					lattice.paletteOpen ||
					lattice.addComputerOpen ||
					(lattice.isMobile && lattice.sidebarOpen)
			);
			if (hadOverlay) {
				e.preventDefault();
				e.stopPropagation();
			}
			// Close topmost layered overlay first so closing MachineModal returns to SettingsModal underneath
			if (lattice.contextMenu) {
				lattice.closeContextMenu();
				return;
			}
			if (lattice.promptDialog) {
				lattice.closePromptDialog();
				return;
			}
			if (lattice.managingComputerId) {
				lattice.closeMachineModal();
				return;
			}
			if (lattice.addComputerOpen) {
				lattice.addComputerOpen = false;
				return;
			}
			if (lattice.paletteOpen) {
				lattice.paletteOpen = false;
				return;
			}
			if (lattice.settingsModalOpen) lattice.closeSettings();
			if (lattice.networkSettingsOpen) lattice.networkSettingsOpen = false;
			if (lattice.devicesModalOpen) lattice.closeDevicesModal();
			if (lattice.watchModalOpen) lattice.closeWatchModal();
			if (lattice.traceModalOpen) lattice.closeTraceModal();
			if (lattice.isMobile && lattice.sidebarOpen) lattice.sidebarOpen = false;
			return;
		}

		// Don't hijack shortcuts while recording a keybinding in Settings
		if (
			lattice.settingsModalOpen &&
			document.querySelector('[data-recording-shortcut="true"]')
		) {
			return;
		}

		const action = matchAppShortcut(e, latticeSettings.data.shortcutOverrides);
		if (!action) return;

		// Skip destructive/navigation shortcuts when a modal dialog is open (except palette/settings)
		const modalOpen = Boolean(
			lattice.settingsModalOpen ||
				lattice.promptDialog ||
				lattice.networkSettingsOpen ||
				lattice.managingComputerId ||
				lattice.devicesModalOpen ||
				lattice.watchModalOpen ||
				lattice.traceModalOpen ||
				lattice.addComputerOpen
		);
		if (modalOpen && action !== 'settings' && action !== 'palette') return;

		e.preventDefault();
		e.stopPropagation();

		switch (action) {
			case 'palette':
				lattice.paletteOpen = !lattice.paletteOpen;
				break;
			case 'settings':
				if (lattice.settingsModalOpen) lattice.closeSettings();
				else lattice.openSettings();
				break;
			case 'toggle-sidebar':
				toggleSidebarAnimated();
				break;
			case 'find': {
				if (!lattice.sidebarOpen) lattice.sidebarOpen = true;
				if (!latticeSettings.data.sidebarFilter) {
					latticeSettings.update('sidebarFilter', true);
				}
				requestAnimationFrame(() => {
					const input = document.querySelector('[data-sidebar-filter-input]') as HTMLInputElement | null;
					input?.focus();
					input?.select();
				});
				break;
			}
			case 'toggle-view':
				lattice.cycleActivePaneLens();
				break;
			case 'focus-input':
				lattice.focusActiveTerminal();
				break;
			case 'new-tab':
				void lattice.createTab('shell');
				break;
			case 'split-right':
				void lattice.addPane('right', 'shell');
				break;
			case 'split-down':
				void lattice.addPane('down', 'shell');
				break;
			case 'zoom-pane':
				lattice.toggleZoomActivePane();
				break;
			case 'close-pane':
				if (!e.repeat) void lattice.closePane();
				break;
			case 'previous-pane':
				lattice.focusRelativePane(-1);
				break;
			case 'next-pane':
				lattice.focusRelativePane(1);
				break;
			case 'previous-tab':
				lattice.selectRelativeTab(-1);
				break;
			case 'next-tab':
				lattice.selectRelativeTab(1);
				break;
			case 'scroll-up':
				lattice.scrollActiveTerminalPages(-1);
				break;
			case 'scroll-down':
				lattice.scrollActiveTerminalPages(1);
				break;
			case 'new-session':
				if (!e.repeat) void lattice.createTab('agent');
				break;
		}
	}

	/**
	 * Persistent tab layer pool: keeps visited & pre-warmed tabs mounted in isolated hidden layers
	 * with a stable entry list so warm workspace/tab switches touch ONLY the two affected layers
	 * with zero array rebuild, zero xterm teardown, and zero WebSocket reconnect.
	 */
	let chunkReloadState = $state<'idle' | 'reloading' | 'manual'>('idle');

	$effect(() => {
		if (!lattice.settingsModalOpen && !lattice.traceModalOpen && chunkReloadState !== 'reloading') {
			chunkReloadState = 'idle';
		}
	});

	/**
	 * Resilient lazy modal loader: if the server was rebuilt while this tab was open and a
	 * hashed JS chunk no longer exists, wait for `/api/health` (with `build_stale !== true`)
	 * and perform a cache-busted reload once instead of looping on cached HTML or crashing Svelte!
	 */
	async function safeLazyImport<T>(loader: () => Promise<T>): Promise<T> {
		try {
			return await loader();
		} catch (err) {
			if (typeof window !== 'undefined' && isStaleChunkError(err)) {
				chunkReloadState = 'reloading';
				void hardReloadApp({ waitForHealth: true, delayMs: 250 }).then((started) => {
					if (!started) {
						chunkReloadState = 'manual';
					}
				});
			} else {
				chunkReloadState = 'idle';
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

{#if !lattice.authChecked}
	<div
		{@attach attachShell}
		style="height: var(--app-height, 100dvh);"
		class="grid w-screen place-items-center bg-canvas text-ink"
		data-auth-starting
	>
		<div class="flex items-center gap-2.5 text-xs text-ink-dim">
			<Loader2 class="h-4 w-4 animate-spin" />
			<span>Connecting to Lattice…</span>
		</div>
	</div>
{:else if lattice.pairingRequired}
	<div {@attach attachShell} style="height: var(--app-height, 100dvh);" class="w-screen overflow-y-auto bg-canvas">
		<AccessGate />
	</div>
{:else}
<div
	{@attach attachShell}
	style="height: var(--app-height, 100dvh);"
	class="flex w-screen flex-col overflow-hidden bg-canvas text-ink {activeDragHandle || splitDragging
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
			<!-- Left-edge hover sensor for sidebarPeek when collapsed -->
			{#if !lattice.sidebarOpen && latticeSettings.data.sidebarPeek && !sidebarPeeking}
				<div
					role="presentation"
					data-sidebar-peek-edge
					onpointerenter={() => {
						sidebarPeeking = true;
					}}
					class="fixed inset-y-0 left-0 z-40 w-2.5"
				></div>
			{/if}

			<!-- Desktop smooth sliding sidebar tray: rigid inner container prevents any icon/text squishing -->
			<div
				class={[
					'lattice-sidebar-tray relative flex h-full shrink-0 justify-end overflow-hidden',
					{
						'is-open': lattice.sidebarOpen || sidebarPeeking,
						'is-animating': sidebarAnimating,
						'is-resizing': activeDragHandle === 'sidebar'
					}
				]}
				style={sidebarPeeking && !lattice.sidebarOpen
					? `position: fixed; inset: 0 auto 0 0; z-index: 42; width: ${lattice.sidebarWidth + 1}px; box-shadow: 0 12px 40px rgba(0,0,0,0.45);`
					: `width: ${lattice.sidebarOpen ? lattice.sidebarWidth + 1 : 0}px;`}
				onpointerleave={() => {
					if (sidebarPeeking && !lattice.sidebarOpen) sidebarPeeking = false;
				}}
				aria-hidden={!lattice.sidebarOpen && !sidebarPeeking}
				inert={!lattice.sidebarOpen && !sidebarPeeking}
				data-sidebar-tray
				data-sidebar-peeking={sidebarPeeking && !lattice.sidebarOpen ? 'true' : undefined}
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
			<div class="relative flex min-h-0 min-w-0 flex-1 overflow-hidden">
				{#each mountedTabEntries as entry (entry.key)}
					{@const isEntryActive = entry.key === activeTabKey && !lattice.traceModalOpen}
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
						<SplitTreeView
							ws={entry.ws}
							tab={entry.tab}
							{isEntryActive}
							onDragActiveChange={(dragging) => {
								splitDragging = dragging;
							}}
						/>
					</div>
				{/each}

				{#if lattice.traceModalOpen}
					<div
						class="absolute inset-0 z-20 flex min-h-0 min-w-0 overflow-hidden bg-canvas"
						data-global-trace-view
					>
						{#await safeLazyImport(() => import('$lib/components/TraceViewer.svelte')) then { default: TraceViewer }}
							<TraceViewer
								mode="global"
								onClose={() => lattice.closeTraceModal()}
							/>
						{:catch err}
							<div class="grid flex-1 place-items-center p-4">
								<div class="w-full max-w-xs rounded-xl border border-border-strong bg-panel p-5 text-sm text-ink shadow-xl">
									<div class="flex items-center gap-2.5">
										{#if chunkReloadState === 'reloading'}
											<Loader2 class="h-4 w-4 shrink-0 animate-spin text-ink-muted" />
											<p class="font-medium">Updating Lattice — reloading…</p>
										{:else if isStaleChunkError(err)}
											<p class="font-medium">Lattice updated — reload to continue</p>
										{:else}
											<p class="font-medium">Couldn’t load Traces view</p>
										{/if}
									</div>
									<div class="mt-3 flex justify-end gap-2">
										<button
											type="button"
											onclick={() => {
												chunkReloadState = 'idle';
												lattice.closeTraceModal();
											}}
											class="rounded-lg border border-border-subtle px-3 py-1.5 text-xs text-ink-muted hover:text-ink"
										>
											Close
										</button>
										<button
											type="button"
											disabled={chunkReloadState === 'reloading'}
											onclick={() => {
												chunkReloadState = 'reloading';
												void hardReloadApp({ force: true, waitForHealth: true });
											}}
											class="rounded-lg border border-border-strong bg-elevated px-3 py-1.5 text-xs font-medium text-ink disabled:opacity-50"
										>
											{chunkReloadState === 'reloading' ? 'Reloading…' : 'Reload'}
										</button>
									</div>
								</div>
							</div>
						{/await}
					</div>
				{/if}
			</div>

			<!-- Clean Ovis-style bottom frame bar: hidden while standalone Global Tracing window is open -->
			{#if !lattice.traceModalOpen}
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
			{/if}
		</main>
	</div>

	{#if lattice.settingsModalOpen}
		{#await safeLazyImport(() => import('$lib/components/SettingsModal.svelte')) then { default: SettingsModal }}
			<SettingsModal
				open={lattice.settingsModalOpen}
				initialPage={lattice.settingsInitialPage}
				startAtList={lattice.settingsStartAtList}
				onClose={() => lattice.closeSettings()}
			/>
		{:catch err}
			{@const isChunkErr = isStaleChunkError(err)}
			<div class="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4">
				<div class="w-full max-w-xs rounded-xl border border-border-strong bg-panel p-5 text-sm text-ink shadow-xl">
					<div class="flex items-center gap-2.5">
						{#if chunkReloadState === 'reloading'}
							<Loader2 class="h-4 w-4 shrink-0 animate-spin text-ink-muted" />
							<p class="font-medium">Updating Lattice — reloading…</p>
						{:else if isChunkErr}
							<p class="font-medium">Lattice updated — reload to continue</p>
						{:else}
							<p class="font-medium">Couldn’t open Settings</p>
						{/if}
					</div>
					{#if !isChunkErr && err instanceof Error && err.message}
						<p class="mt-1.5 text-xs text-ink-dim break-words">{err.message}</p>
					{/if}
					<div class="mt-3 flex justify-end gap-2">
						<button
							type="button"
							onclick={() => {
								chunkReloadState = 'idle';
								lattice.closeSettings();
							}}
							class="rounded-lg border border-border-subtle px-3 py-1.5 text-xs text-ink-muted hover:text-ink"
						>
							Close
						</button>
						<button
							type="button"
							disabled={chunkReloadState === 'reloading'}
							onclick={() => {
								chunkReloadState = 'reloading';
								void hardReloadApp({ force: true, waitForHealth: true });
							}}
							class="rounded-lg border border-border-strong bg-elevated px-3 py-1.5 text-xs font-medium text-ink disabled:opacity-50"
						>
							{chunkReloadState === 'reloading' ? 'Reloading…' : 'Reload'}
						</button>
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
	{#if lattice.devicesModalOpen}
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
	<SecretPromptModal />
	<ContextMenu />
	<AgentNotifications />
	<Toast />
</div>
{/if}
