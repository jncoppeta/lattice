<script lang="ts">
	import {
		ClipboardPaste,
		Folder,
		FolderOpen,
		GitFork,
		GripVertical,
		Menu,
		MoreHorizontal,
		Paperclip,
		Plus,
		Repeat,
		User,
		X,
		ZoomIn,
		ZoomOut
	} from 'lucide-svelte';
	import { untrack } from 'svelte';
	import type { Component } from 'svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import { openPaneMenu } from '$lib/components/menus';
	import TerminalPane, { type TerminalPaneApi } from '$lib/components/TerminalPane.svelte';
	import { prefetchFsDir } from '$lib/explorer/fs-client';
	import { explorerStore } from '$lib/state/explorer.svelte';
	import { formatTerminalAttachmentPaths } from '$lib/terminal/clipboard';
	import type { Pane, Tab, WorkspaceItem } from '$lib/types';
	import { lattice } from '$lib/state/lattice.svelte';

	// Code-split heavy optional overlays so initial page load & parse stay razor-thin
	// while hover-prewarming keeps first-click open latency at 0ms!
	type FileExplorerComponent = Component<any>;
	type PaneDagViewComponent = Component<any>;
	let FileExplorerCmp = $state<FileExplorerComponent | null>(null);
	let PaneDagViewCmp = $state<PaneDagViewComponent | null>(null);
	let explorerLoader: Promise<void> | null = null;
	let dagLoader: Promise<void> | null = null;

	function ensureFileExplorerLoaded() {
		if (FileExplorerCmp || explorerLoader) return;
		explorerLoader = import('$lib/components/FileExplorer.svelte').then((mod) => {
			FileExplorerCmp = mod.default;
		});
	}

	function ensurePaneDagLoaded() {
		if (PaneDagViewCmp || dagLoader) return;
		dagLoader = import('$lib/components/PaneDagView.svelte').then((mod) => {
			PaneDagViewCmp = mod.default;
		});
	}

	let {
		pane,
		ws = undefined,
		tab = undefined,
		layerActive = true,
		focused,
		canClose
	}: {
		pane: Pane;
		ws?: WorkspaceItem;
		tab?: Tab;
		layerActive?: boolean;
		focused: boolean;
		canClose: boolean;
	} = $props();

	let ownerWs = $derived(ws ?? lattice.activeWorkspace);
	let ownerTab = $derived(tab ?? lattice.activeTab);
	let paneWatches = $derived(lattice.watchesForSeat(pane.id));
	let hasRunningWatch = $derived(paneWatches.some((w) => w.status === 'running'));
	let totalWatchTicks = $derived(paneWatches.reduce((acc, w) => acc + (w.tick_count || 0), 0));

	let terminalApi: TerminalPaneApi | null = null;
	let fileInputEl: HTMLInputElement | null = null;
	let dropHover = $state(false);
	let explorerOpen = $derived(explorerStore.isOpen(pane.id));
	let explorerEverOpened = $state(false);
	let dagOpen = $state(false);
	let dagSplitPct = $state(54);
	let resizingDagSplit = $state(false);
	let paneBodyEl: HTMLDivElement | null = null;

	function bindPaneBody(el: HTMLDivElement) {
		paneBodyEl = el;
		return () => {
			if (paneBodyEl === el) paneBodyEl = null;
		};
	}

	function startDagSplitResize(e: PointerEvent) {
		if (!paneBodyEl) return;
		e.preventDefault();
		e.stopPropagation();
		resizingDagSplit = true;
		const rect = paneBodyEl.getBoundingClientRect();
		const onMove = (ev: PointerEvent) => {
			const relX = ev.clientX - rect.left;
			const pct = (relX / Math.max(1, rect.width)) * 100;
			dagSplitPct = Math.round(Math.max(28, Math.min(74, pct)));
		};
		const onUp = () => {
			resizingDagSplit = false;
			window.removeEventListener('pointermove', onMove);
			window.removeEventListener('pointerup', onUp);
			window.removeEventListener('pointercancel', onUp);
		};
		window.addEventListener('pointermove', onMove);
		window.addEventListener('pointerup', onUp);
		window.addEventListener('pointercancel', onUp);
	}

	$effect(() => {
		if (explorerOpen) {
			ensureFileExplorerLoaded();
			if (!explorerEverOpened) explorerEverOpened = true;
		}
	});

	$effect(() => {
		if (dagOpen) {
			ensurePaneDagLoaded();
		}
	});

	let prevLayerActive = untrack(() => layerActive);
	$effect(() => {
		if (prevLayerActive && !layerActive) {
			explorerStore.resetPane(pane.id);
		}
		prevLayerActive = layerActive;
	});

	function prewarmExplorer() {
		ensureFileExplorerLoaded();
		const st = explorerStore.get(pane.id);
		prefetchFsDir(lattice.apiPrefix(), {
			path: st?.path ?? null,
			seatId: pane.id,
			fallbackCwd: pane.cwd || ownerWs.path || undefined,
			hidden: st?.showHidden ?? false
		});
	}

	let paneIdx = $derived(ownerTab.panes.findIndex((p) => p.id === pane.id));

	let paneTarget = $derived(`${ownerWs.code}:${ownerTab.code}:${pane.code}`);

	function bindFileInput(el: HTMLInputElement) {
		fileInputEl = el;
		return () => {
			if (fileInputEl === el) fileInputEl = null;
		};
	}

	function handleTerminalFilePicked(e: Event) {
		const input = e.currentTarget as HTMLInputElement;
		const files = Array.from(input.files ?? []);
		input.value = '';
		if (files.length > 0) {
			void terminalApi?.attachFiles(files);
		}
	}

	let isNarrowSplit = $derived(ownerTab.panes.length > 1);

	function cycleSplitPane() {
		const panes = ownerTab.panes;
		if (panes.length <= 1) return;
		const nextIdx = (paneIdx + 1) % panes.length;
		lattice.focusPane(ownerWs.id, ownerTab.id, panes[nextIdx].id);
	}

	function handlePaneHeaderMenu(e: MouseEvent) {
		openPaneMenu(e, ownerWs, ownerTab, pane, paneIdx >= 0 ? paneIdx : 0, {
			onAttachImage: () => fileInputEl?.click(),
			onPaste: () => void terminalApi?.pasteFromClipboard(),
			onToggleExplorer: () => {
				const willOpen = !explorerStore.isOpen(pane.id);
				if (willOpen) dagOpen = false;
				explorerStore.toggle(pane.id);
			},
			explorerOpen
		});
	}

	function handlePaneDragStart(e: DragEvent) {
		const payload = {
			kind: 'pane' as const,
			workspaceId: ownerWs.id,
			tabId: ownerTab.id,
			paneId: pane.id,
			target: paneTarget
		};
		lattice.draggingItem = payload;
		if (e.dataTransfer) {
			e.dataTransfer.effectAllowed = 'move';
			e.dataTransfer.setData('application/x-lattice-drag', JSON.stringify(payload));
			e.dataTransfer.setData('text/plain', paneTarget);
		}
	}

	function handlePaneDragEnd() {
		lattice.draggingItem = null;
		dropHover = false;
	}

	function handlePaneDragOver(e: DragEvent) {
		const drag = lattice.draggingItem;
		if (
			!drag ||
			drag.kind !== 'pane' ||
			drag.paneId === pane.id ||
			drag.tabId !== ownerTab.id
		) {
			return;
		}
		e.preventDefault();
		if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
		dropHover = true;
	}

	function handlePaneDragLeave(e: DragEvent) {
		const current = e.currentTarget as HTMLElement | null;
		if (!current || !current.contains(e.relatedTarget as Node | null)) {
			dropHover = false;
		}
	}

	function handlePaneDrop(e: DragEvent) {
		dropHover = false;
		const drag = lattice.draggingItem;
		lattice.draggingItem = null;
		if (
			!drag ||
			drag.kind !== 'pane' ||
			drag.paneId === pane.id ||
			drag.tabId !== ownerTab.id
		) {
			return;
		}
		e.preventDefault();
		e.stopPropagation();
		if (paneIdx >= 0) {
			void lattice.movePane(drag.target, { index: paneIdx });
		}
	}
</script>

<div
	role="region"
	aria-label="Workspace pane"
	data-pane-target={paneTarget}
	oncontextmenu={handlePaneHeaderMenu}
	ondragover={handlePaneDragOver}
	ondragleave={handlePaneDragLeave}
	ondrop={handlePaneDrop}
	onpointerdown={() => {
		if (layerActive) lattice.focusPane(ownerWs.id, ownerTab.id, pane.id);
	}}
	onfocusin={() => {
		if (layerActive) lattice.focusPane(ownerWs.id, ownerTab.id, pane.id);
	}}
	class="flex min-h-0 min-w-0 flex-1 flex-col bg-canvas transition-shadow {dropHover
		? 'ring-2 ring-inset ring-sky-400/80'
		: canClose && focused
			? 'ring-1 ring-inset ring-border-strong'
			: ''}"
>
	<!-- Quiet borderless pane header (h-11 matches Sidebar brand header for exact Δy = 0 toggle pathing) -->
	<div
		role="presentation"
		draggable="true"
		ondragstart={handlePaneDragStart}
		ondragend={handlePaneDragEnd}
		oncontextmenu={handlePaneHeaderMenu}
		class="lattice-pane-header group flex h-11 shrink-0 cursor-grab items-center justify-between gap-2 overflow-hidden bg-canvas pr-2.5 active:cursor-grabbing sm:pr-4 {lattice.isMobile
			? 'pl-[44px]'
			: !lattice.sidebarOpen && paneIdx <= 0
				? 'pl-[48px]'
				: 'pl-2.5 sm:pl-4'}"
		data-pane-header
	>
		<div
			class="flex min-w-0 flex-1 items-center gap-1.5 overflow-hidden text-xs sm:gap-2"
			title="{paneTarget} · drag to move, right-click to split or manage"
		>
			<GripVertical class="hidden h-3 w-3 shrink-0 text-ink-dim/60 group-hover:text-ink-muted sm:inline" />
			<span class="hidden shrink-0 font-medium text-ink sm:inline">
				{ownerWs.name}
			</span>
			<span class="hidden text-ink-dim sm:inline">/</span>
			<span class="min-w-0 truncate font-medium text-ink sm:font-normal sm:text-ink-muted">
				{pane.name
					? pane.name
					: pane.harness !== 'terminal' && /^(shell|sh|terminal)$/i.test(ownerTab.title.trim())
						? pane.model
						: ownerTab.title}
			</span>
			<span
				class="hidden shrink-0 font-mono text-[10px] text-ink-dim opacity-0 transition-opacity group-hover:opacity-100 md:inline"
			>
				{paneTarget}
			</span>
		</div>

		<div class="flex shrink-0 items-center gap-1 sm:gap-1.5">
			{#if !lattice.sidebarOpen && lattice.viewers.length > 0 && (paneIdx <= 0 || lattice.isMobile)}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						void lattice.openDevicesModal();
					}}
					class="hidden h-7 shrink-0 items-center gap-1 rounded px-1.5 text-[10px] text-ink-muted hover:bg-hover hover:text-ink sm:flex"
					title="Active viewers & devices ({lattice.viewers.length} online)"
					aria-label="Active viewers and devices"
				>
					<span class="flex shrink-0 items-center -space-x-1">
						{#each lattice.viewers.slice(0, 3) as v (v.sessionId)}
							<span
								class="flex h-4 w-4 shrink-0 items-center justify-center rounded-full border bg-canvas"
								style="color: {v.color}; border-color: {v.color}88;"
							>
								<User class="h-2.5 w-2.5 shrink-0" />
							</span>
						{/each}
					</span>
				</button>
			{/if}

			{#if lattice.isMobile}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						void lattice.createTab('shell', 'shell', 'sh', 'terminal');
					}}
					data-new-tab-btn
					class="flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
					aria-label="New shell tab"
					title="New shell tab"
				>
					<Plus class="h-4 w-4 shrink-0" />
				</button>
			{/if}
			{#if lattice.isMobile && isNarrowSplit}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						cycleSplitPane();
					}}
					data-mobile-pane-switcher
					class="flex h-7 shrink-0 items-center rounded border border-border-subtle bg-elevated px-1.5 font-mono text-[10px] text-ink-muted hover:text-ink"
					title="Switch split pane"
					aria-label="Switch split pane"
				>
					{(paneIdx >= 0 ? paneIdx : 0) + 1}/{ownerTab.panes.length}
				</button>
			{/if}

			{#if !lattice.activeComputer.isLocal}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						lattice.useLocalComputer();
					}}
					class="hidden shrink-0 rounded bg-elevated px-2 py-0.5 text-[11px] text-ink-muted hover:text-ink sm:inline-flex"
				>
					Use local
				</button>
			{/if}

			{#if paneWatches.length > 0}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						void lattice.openWatchModal(pane.id);
					}}
					data-pane-watch-pill
					class="flex h-6 shrink-0 items-center gap-1 rounded border px-1.5 font-mono text-[10px] transition-colors {hasRunningWatch && lattice.watchesGlobalEnabled
						? 'border-emerald-500/35 bg-emerald-500/10 text-emerald-500 hover:bg-emerald-500/15'
						: 'border-border-subtle bg-elevated text-ink-muted hover:text-ink'}"
					title="{paneWatches.length} timed watch(es) on this pane — click to manage or toggle ON/OFF"
				>
					<Repeat class="h-3 w-3 shrink-0" />
					<span>{totalWatchTicks}t</span>
				</button>
			{/if}

			<button
				type="button"
				onpointerenter={ensurePaneDagLoaded}
				onfocus={ensurePaneDagLoaded}
				onclick={(e) => {
					e.stopPropagation();
					ensurePaneDagLoaded();
					const willOpen = !dagOpen;
					if (willOpen && explorerOpen) {
						explorerStore.close(pane.id);
					}
					dagOpen = willOpen;
					if (dagOpen) {
						if (!lattice.paneDags[pane.id]) void lattice.refreshPaneDag(pane.id);
						if (lattice.dagTemplates.length === 0) void lattice.fetchDagTemplates();
					}
				}}
				data-pane-dag-toggle
				aria-pressed={dagOpen}
				class="flex h-7 w-7 shrink-0 items-center justify-center rounded transition-colors {dagOpen
					? 'bg-elevated text-ink ring-1 ring-inset ring-border-strong'
					: 'text-ink-dim hover:bg-hover hover:text-ink'}"
				title={dagOpen ? 'Close DAG graph' : 'Open DAG graph'}
				aria-label={dagOpen ? 'Close DAG graph' : 'Open DAG graph'}
			>
				<GitFork class="h-4 w-4 shrink-0" />
			</button>

			<button
				type="button"
				onpointerenter={prewarmExplorer}
				onfocus={prewarmExplorer}
				onclick={(e) => {
					e.stopPropagation();
					const willOpen = !explorerOpen;
					if (willOpen && dagOpen) {
						dagOpen = false;
					}
					explorerStore.toggle(pane.id);
				}}
				data-pane-explorer-toggle
				aria-pressed={explorerOpen}
				class="flex h-7 w-7 shrink-0 items-center justify-center rounded transition-colors {explorerOpen
					? 'bg-elevated text-ink ring-1 ring-inset ring-border-strong'
					: 'text-ink-dim hover:bg-hover hover:text-ink'}"
				title={explorerOpen ? 'Close file explorer (Esc)' : 'Browse files in pane directory'}
				aria-label={explorerOpen ? 'Close file explorer' : 'Open file explorer'}
			>
				{#if explorerOpen}
					<FolderOpen class="h-4 w-4 shrink-0" />
				{:else}
					<Folder class="h-4 w-4 shrink-0" />
				{/if}
			</button>

			<input
				{@attach bindFileInput}
				type="file"
				multiple
				onchange={handleTerminalFilePicked}
				data-terminal-file-input
				class="hidden"
				aria-label="Attach image or file to terminal"
			/>
			<button
				type="button"
				onclick={(e) => {
					e.stopPropagation();
					fileInputEl?.click();
				}}
				data-terminal-attach-btn
				class="flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
				title="Attach image or file (or paste / drag-drop into terminal)"
				aria-label="Attach image or file to terminal"
			>
				<Paperclip class="h-4 w-4 shrink-0" />
			</button>
			<button
				type="button"
				onclick={(e) => {
					e.stopPropagation();
					void terminalApi?.pasteFromClipboard();
				}}
				class="hidden h-7 w-7 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink sm:flex"
				title="Paste clipboard text or image (Ctrl+Shift+V)"
				aria-label="Paste into terminal"
			>
				<ClipboardPaste class="h-4 w-4 shrink-0" />
			</button>

			{#if lattice.isMobile}
				<div
					class="flex shrink-0 items-center rounded border border-border-subtle bg-panel"
					role="group"
					aria-label="Terminal zoom"
					data-mobile-zoom
				>
					<button
						type="button"
						onclick={(e) => {
							e.stopPropagation();
							lattice.zoomOut();
						}}
						disabled={lattice.terminalFontSize <= 8}
						data-mobile-zoom-out
						class="flex h-7 w-7 shrink-0 items-center justify-center text-ink-muted hover:text-ink disabled:opacity-35"
						aria-label="Zoom out terminal"
						title="Zoom out"
					>
						<ZoomOut class="h-3.5 w-3.5 shrink-0" />
					</button>
					<button
						type="button"
						onclick={(e) => {
							e.stopPropagation();
							lattice.zoomIn();
						}}
						disabled={lattice.terminalFontSize >= 22}
						data-mobile-zoom-in
						class="flex h-7 w-7 shrink-0 items-center justify-center border-l border-border-subtle text-ink-muted hover:text-ink disabled:opacity-35"
						aria-label="Zoom in terminal"
						title="Zoom in"
					>
						<ZoomIn class="h-3.5 w-3.5 shrink-0" />
					</button>
				</div>
			{/if}

			{#if pane.harness !== 'terminal'}
				<span
					class="hidden shrink-0 items-center gap-1.5 pl-0.5 text-[11px] text-ink-dim sm:flex"
					data-pane-harness={pane.harness}
				>
					<HarnessIcon harness={pane.harness} class="h-3.5 w-3.5 shrink-0" />
					<span class="hidden lg:inline">{pane.model}</span>
				</span>
			{/if}

			<button
				type="button"
				onclick={(e) => {
					e.stopPropagation();
					const toggleId = `pane-menu:${pane.id}`;
					if (lattice.contextMenu?.sourceId === toggleId) {
						lattice.closeContextMenu();
						return;
					}
					const rect = e.currentTarget.getBoundingClientRect();
					openPaneMenu(
						new MouseEvent('contextmenu', { clientX: rect.left, clientY: rect.bottom + 4 }),
						ownerWs,
						ownerTab,
						pane,
						paneIdx >= 0 ? paneIdx : 0,
						{
							onAttachImage: () => fileInputEl?.click(),
							onPaste: () => void terminalApi?.pasteFromClipboard(),
							onToggleExplorer: () => {
								const willOpen = !explorerStore.isOpen(pane.id);
								if (willOpen) dagOpen = false;
								explorerStore.toggle(pane.id);
							},
							explorerOpen,
							sourceId: toggleId
						}
					);
				}}
				class="flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
				aria-label="Pane actions"
				aria-expanded={lattice.contextMenu?.sourceId === `pane-menu:${pane.id}`}
				title="Pane actions"
				data-pane-menu-btn
				data-menu-toggle-id="pane-menu:{pane.id}"
			>
				{#if lattice.isMobile}
					<Menu class="h-4 w-4 shrink-0" />
				{:else}
					<MoreHorizontal class="h-4 w-4 shrink-0" />
				{/if}
			</button>

			{#if canClose && !lattice.isMobile}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						void lattice.closePane(paneTarget);
					}}
					class="flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
					title="Close pane"
					aria-label="Close pane"
				>
					<X class="h-4 w-4 shrink-0" />
				</button>
			{/if}
		</div>
	</div>

	<!-- Live full-bleed PTY terminal viewport: desktop splits vertically with DAG; mobile treats DAG like File Explorer (full-pane) -->
	<div
		{@attach bindPaneBody}
		class="relative flex min-h-0 flex-1 overflow-hidden {dagOpen && !lattice.isMobile ? 'flex-row' : 'flex-col'}"
	>
		{#if pane.id !== 'pending'}
			<div
				class="relative flex min-h-0 min-w-0 flex-col overflow-hidden {dagOpen && !lattice.isMobile
					? 'shrink-0'
					: 'flex-1'}"
				style={dagOpen && !lattice.isMobile ? `width: ${dagSplitPct}%;` : ''}
			>
				<TerminalPane
					{pane}
					visible={layerActive && !explorerOpen && !(lattice.isMobile && dagOpen)}
					focused={focused && layerActive && !explorerOpen && !(lattice.isMobile && dagOpen)}
					onAttachClick={() => fileInputEl?.click()}
					onReadyApi={(api) => {
						terminalApi = api;
						lattice.registerTerminalApi(pane.id, api);
					}}
				/>
			</div>

			{#if dagOpen && !lattice.isMobile}
				<div
					role="separator"
					aria-orientation="vertical"
					aria-label="Resize DAG split"
					tabindex="-1"
					onpointerdown={startDagSplitResize}
					ondblclick={() => (dagSplitPct = 54)}
					class="relative z-10 w-px shrink-0 cursor-col-resize bg-border-subtle transition-colors hover:bg-ink/60 {resizingDagSplit
						? 'bg-ink'
						: ''}"
				>
					<div class="absolute inset-y-0 -left-1.5 -right-1.5"></div>
				</div>
				<div class="flex min-h-0 min-w-[160px] flex-1 overflow-hidden">
					{#if PaneDagViewCmp}
						<PaneDagViewCmp
							seatId={pane.id}
							paneLabel={pane.name || ownerTab.title}
							onClose={() => {
								dagOpen = false;
								requestAnimationFrame(() => terminalApi?.focus());
							}}
						/>
					{/if}
				</div>
			{:else if dagOpen && lattice.isMobile}
				<div
					class="absolute inset-0 z-20 flex min-h-0 flex-col overflow-hidden bg-canvas"
					data-pane-dag-mobile-full
				>
					{#if PaneDagViewCmp}
						<PaneDagViewCmp
							seatId={pane.id}
							paneLabel={pane.name || ownerTab.title}
							onClose={() => {
								dagOpen = false;
							}}
						/>
					{/if}
				</div>
			{/if}

			{#if (explorerEverOpened || explorerOpen) && FileExplorerCmp}
				<FileExplorerCmp
					{pane}
					ws={ownerWs}
					open={explorerOpen}
					{layerActive}
					focused={focused && layerActive}
					onClose={() => {
						explorerStore.close(pane.id);
						if (!lattice.isMobile) {
							requestAnimationFrame(() => terminalApi?.focus());
						}
					}}
					onInsertPath={(paths: string[]) => {
						const formatted = formatTerminalAttachmentPaths(paths);
						if (formatted) terminalApi?.sendRawInput(formatted);
						explorerStore.close(pane.id);
						if (!lattice.isMobile) {
							requestAnimationFrame(() => terminalApi?.focus());
						}
					}}
					onCdInTerminal={(dirPath: string) => {
						const quoted = formatTerminalAttachmentPaths([dirPath]).trim();
						if (quoted) terminalApi?.sendRawInput(`cd ${quoted}\r`);
						if (!lattice.isMobile) {
							requestAnimationFrame(() => terminalApi?.focus());
						}
					}}
				/>
			{/if}
		{/if}
	</div>
</div>
