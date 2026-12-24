<script lang="ts">
	import {
		Activity,
		ClipboardPaste,
		Folder,
		FolderOpen,
		GitFork,
		GripVertical,
		Laptop,
		Lock,
		Menu,
		Minimize2,
		MoreHorizontal,
		Paperclip,
		Plus,
		Repeat,
		Server,
		X,
		ZoomIn,
		ZoomOut
	} from 'lucide-svelte';
	import { untrack } from 'svelte';
	import type { Component } from 'svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import { openPaneMenu } from '$lib/components/menus';
	import PaneDagView from '$lib/components/PaneDagView.svelte';
	import TerminalPane, { type TerminalPaneApi } from '$lib/components/TerminalPane.svelte';
	import { prefetchFsDir } from '$lib/explorer/fs-client';
	import { formatPolicyBlockedMessage } from '$lib/mesh-policy';
	import { formatPlatformShortcut } from '$lib/platform';
	import { hardReloadApp, isStaleChunkError } from '$lib/reload';
	import { explorerStore } from '$lib/state/explorer.svelte';
	import { latticeSettings } from '$lib/state/settings.svelte';
	import { formatTerminalAttachmentPaths } from '$lib/terminal/clipboard';
	import type { Pane, Tab, WorkspaceItem } from '$lib/types';
	import { lattice } from '$lib/state/lattice.svelte';

	// Code-split File Explorer & TraceViewer; PaneDagView is statically imported so clicking the DAG icon
	// opens in 0ms and NEVER renders blank after a rebuild.
	type LazyPanelComponent = Component<any>;
	let FileExplorerCmp = $state<LazyPanelComponent | null>(null);
	let explorerLoader: Promise<void> | null = null;
	let TraceViewerCmp = $state<LazyPanelComponent | null>(null);
	let traceLoader: Promise<void> | null = null;

	function ensureFileExplorerLoaded() {
		if (FileExplorerCmp || explorerLoader) return;
		explorerLoader = import('$lib/components/FileExplorer.svelte')
			.then((mod) => {
				FileExplorerCmp = mod.default;
			})
			.catch((err) => {
				explorerLoader = null;
				if (isStaleChunkError(err)) {
					void hardReloadApp({ waitForHealth: true, delayMs: 250 });
				}
			});
	}

	function ensureTraceViewerLoaded() {
		if (TraceViewerCmp || traceLoader) return;
		traceLoader = import('$lib/components/TraceViewer.svelte')
			.then((mod) => {
				TraceViewerCmp = mod.default;
			})
			.catch((err) => {
				traceLoader = null;
				if (isStaleChunkError(err)) {
					void hardReloadApp({ waitForHealth: true, delayMs: 250 });
				}
			});
	}

	let {
		pane,
		ws = undefined,
		tab = undefined,
		layerActive = true,
		focused,
		canClose = true,
		isTopLeft = undefined,
		hasMobilePaneStrip = false
	}: {
		pane: Pane;
		ws?: WorkspaceItem;
		tab?: Tab;
		layerActive?: boolean;
		focused: boolean;
		canClose?: boolean;
		isTopLeft?: boolean;
		hasMobilePaneStrip?: boolean;
	} = $props();

	let ownerWs = $derived(ws ?? lattice.activeWorkspace);
	let ownerTab = $derived(tab ?? lattice.activeTab);
	let ownerHost = $derived(lattice.computerById(ownerWs.computerId));
	let canUploadToHost = $derived(lattice.isFeatureAllowed(ownerWs.computerId, 'files_upload'));
	const pasteShortcutLabel = formatPlatformShortcut('Mod+Shift+V');
	let otherPaneViewers = $derived(lattice.otherViewersOnPane(ownerWs.id, ownerTab.id, pane.id));
	let isZoomedHere = $derived(ownerTab.zoomedPane === pane.id && ownerTab.panes.length > 1);
	let paneWatches = $derived(lattice.watchesForSeat(pane.id));
	let hasRunningWatch = $derived(paneWatches.some((w) => w.status === 'running'));
	let totalWatchTicks = $derived(paneWatches.reduce((acc, w) => acc + (w.tick_count || 0), 0));

	let terminalApi: TerminalPaneApi | null = null;
	let fileInputEl: HTMLInputElement | null = null;
	let dropHover = $state(false);
	let explorerOpen = $derived(explorerStore.isOpen(pane.id));
	let explorerEverOpened = $state(false);
	let dagOpen = $state(false);
	let traceOpen = $state(false);
	let paneWidth = $state(800);
	let prevDagPaneId = '';
	let prevDagNodeCount: number | null = null;

	// Automatically flip to the live DAG viewer when a DAG is newly loaded or created by an agent (0 -> >0 nodes)
	$effect(() => {
		const pid = pane.id;
		const count = lattice.paneDags[pid]?.nodes?.length ?? 0;
		if (pid !== prevDagPaneId) {
			prevDagPaneId = pid;
			prevDagNodeCount = count;
			return;
		}
		if (prevDagNodeCount === 0 && count > 0) {
			if (explorerOpen) explorerStore.close(pid);
			if (traceOpen) traceOpen = false;
			dagOpen = true;
		}
		prevDagNodeCount = count;
	});

	function trackPaneHeaderWidth(el: HTMLElement) {
		let rafId = 0;
		const update = () => {
			const w = el.clientWidth;
			if (w > 0 && Math.abs(w - paneWidth) >= 2) {
				paneWidth = w;
			}
		};
		const schedule = () => {
			if (rafId) return;
			rafId = requestAnimationFrame(() => {
				rafId = 0;
				update();
			});
		};
		update();
		if (typeof ResizeObserver === 'undefined') return;
		const ro = new ResizeObserver(schedule);
		ro.observe(el);
		return () => {
			if (rafId) cancelAnimationFrame(rafId);
			ro.disconnect();
		};
	}

	/** Compact header tier: collapse secondary inline tools into burger menu so title & actions NEVER collide on narrow mobile or heavy desktop splits */
	let compactHeader = $derived(
		(lattice.isMobile && paneWidth > 0 && paneWidth < 430) || (!lattice.isMobile && paneWidth < 360)
	);
	let ultraCompactHeader = $derived(!lattice.isMobile && paneWidth < 210);

	function toggleDagOverlay() {
		const willOpen = !dagOpen;
		if (willOpen) {
			if (explorerOpen) explorerStore.close(pane.id);
			if (traceOpen) traceOpen = false;
		}
		dagOpen = willOpen;
		if (dagOpen) {
			void lattice.refreshPaneDag(pane.id);
		}
	}

	function toggleTraceOverlay() {
		const willOpen = !traceOpen;
		if (willOpen) {
			ensureTraceViewerLoaded();
			if (dagOpen) dagOpen = false;
			if (explorerOpen) explorerStore.close(pane.id);
		}
		traceOpen = willOpen;
	}

	function toggleExplorerOverlay() {
		const willOpen = !explorerStore.isOpen(pane.id);
		if (willOpen) {
			if (dagOpen) dagOpen = false;
			if (traceOpen) traceOpen = false;
		}
		explorerStore.toggle(pane.id);
	}

	$effect(() => {
		if (explorerOpen) {
			ensureFileExplorerLoaded();
			if (!explorerEverOpened) explorerEverOpened = true;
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
		prefetchFsDir(lattice.apiPrefixFor(ownerWs.computerId), {
			path: st?.path ?? null,
			seatId: pane.seat || pane.id,
			fallbackCwd: pane.cwd || ownerWs.path || undefined,
			hidden: st?.showHidden ?? false
		});
	}

	let paneIdx = $derived(ownerTab.panes.findIndex((p) => p.id === pane.id));

	let paneTarget = $derived(`${ownerWs.code}:${ownerTab.code}:${pane.code}`);
	let paneSeatAddr = $derived.by(() => {
		const prefix =
			ownerHost?.code || ownerHost?.name || lattice.hostMetrics[ownerWs.computerId]?.host;
		return prefix ? `${prefix}:${paneTarget}` : pane.seat || paneTarget;
	});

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

	function viewerInitial(viewer: { name?: string; deviceLabel?: string }): string {
		const raw = (viewer.name || viewer.deviceLabel || '?').trim();
		const m = raw.match(/[A-Za-z0-9]/);
		return (m ? m[0] : raw.charAt(0) || '?').toUpperCase();
	}

	function cycleSplitPane() {
		const panes = ownerTab.panes;
		if (panes.length <= 1) return;
		const nextIdx = (paneIdx + 1) % panes.length;
		lattice.focusPane(ownerWs.id, ownerTab.id, panes[nextIdx].id);
	}

	function handlePaneHeaderMenu(e: MouseEvent) {
		openPaneMenu(e, ownerWs, ownerTab, pane, paneIdx >= 0 ? paneIdx : 0, {
			onAttachImage: () => fileInputEl?.click(),
			canUpload: canUploadToHost,
			onPaste: () => void terminalApi?.pasteFromClipboard(),
			onToggleExplorer: toggleExplorerOverlay,
			explorerOpen,
			onToggleDag: toggleDagOverlay,
			dagOpen,
			onToggleTrace: toggleTraceOverlay,
			traceOpen
		});
	}

	function handlePaneDragStart(e: DragEvent) {
		// In WebKit/Safari, a draggable ancestor can swallow clicks on child buttons.
		// Never initiate a pane drag from an interactive control.
		if (
			e.target instanceof Element &&
			e.target.closest('button, a, input, select, textarea, [data-pane-header-actions]')
		) {
			e.preventDefault();
			return;
		}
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
		: ownerTab.panes.length > 1 && focused
			? 'ring-1 ring-inset ring-border-strong'
			: ''}"
>
	<!-- Quiet borderless pane header (h-11 matches Sidebar brand header for exact Δy = 0 toggle pathing) -->
	<!-- Only the left title/grip handle is draggable so Safari/WebKit never swallows clicks on header buttons. -->
	<div
		{@attach trackPaneHeaderWidth}
		role="presentation"
		oncontextmenu={handlePaneHeaderMenu}
		data-pane-compact={compactHeader ? 'true' : undefined}
		class="lattice-pane-header group relative z-10 flex {hasMobilePaneStrip
			? 'h-9'
			: 'h-11'} shrink-0 items-center justify-between gap-1.5 overflow-hidden bg-canvas {ultraCompactHeader
			? 'pr-1.5'
			: compactHeader
				? 'pr-2'
				: 'pr-2.5 sm:pr-4'} {lattice.isMobile
			? hasMobilePaneStrip
				? 'pl-3'
				: 'pl-[44px]'
			: !lattice.sidebarOpen && (isTopLeft ?? paneIdx <= 0)
				? 'pl-[48px]'
				: ultraCompactHeader
					? 'pl-2'
					: compactHeader
						? 'pl-2.5'
						: 'pl-2.5 sm:pl-4'}"
		data-pane-header
	>
		<div
			role="presentation"
			draggable={!lattice.isMobile}
			ondragstart={handlePaneDragStart}
			ondragend={handlePaneDragEnd}
			data-pane-drag-handle
			class="flex min-w-0 flex-1 cursor-grab items-center gap-1.5 overflow-hidden active:cursor-grabbing {ultraCompactHeader ? 'text-[11px]' : 'text-xs sm:gap-2'}"
			title="{ownerWs.name} / {pane.name || ownerTab.title} ({paneTarget}) · drag to move, right-click to split or manage"
		>
			{#if !compactHeader}
				<GripVertical class="hidden h-3 w-3 shrink-0 text-ink-dim group-hover:text-ink-muted sm:inline" />
			{/if}
			{#if lattice.hasMultipleConnectedMachines && ownerHost && !ultraCompactHeader}
				<span
					data-pane-host-badge={ownerWs.computerId}
					class="group/phost relative inline-flex h-5 w-5 shrink-0 items-center justify-center rounded text-ink-dim transition-colors hover:bg-hover hover:text-ink"
					title="Host: {ownerHost.label} ({ownerHost.mode})"
					aria-label="Host: {ownerHost.label}"
				>
					{#if ownerHost.isLocal}
						<Laptop class="h-3.5 w-3.5 shrink-0" />
					{:else}
						<Server class="h-3.5 w-3.5 shrink-0" />
					{/if}
					<span
						role="tooltip"
						class="pointer-events-none absolute top-full left-0 z-40 mt-1.5 whitespace-nowrap rounded border border-border-strong bg-elevated px-1.5 py-0.5 font-mono text-[10px] text-ink opacity-0 shadow-lg transition-opacity duration-100 group-hover/phost:opacity-100"
					>
						{ownerHost.label}
					</span>
				</span>
			{/if}
			{#if !compactHeader}
				<span class="hidden max-w-[45%] shrink-0 truncate font-medium text-ink sm:inline">
					{ownerWs.name}
				</span>
				<span class="hidden shrink-0 text-ink-dim sm:inline">/</span>
			{/if}
			<span class="min-w-0 truncate font-medium text-ink {compactHeader ? '' : 'sm:font-normal sm:text-ink-muted'}">
				{pane.name
					? pane.name
					: pane.harness !== 'terminal' && /^(shell|sh|terminal)$/i.test(ownerTab.title.trim())
						? pane.model
						: compactHeader
							? `${ownerTab.title}${ownerTab.panes.length > 1 && paneIdx >= 0 ? ` · ${paneIdx + 1}` : ''}`
							: ownerTab.title}
			</span>
			{#if !isNarrowSplit && !compactHeader}
				<span
					class="pointer-events-none hidden shrink-0 font-mono text-[10px] text-ink-dim opacity-0 transition-opacity group-hover:opacity-100 md:inline"
				>
					{paneTarget}
				</span>
			{/if}
		</div>

		<div
			class="flex shrink-0 items-center gap-1 sm:gap-1.5"
			data-pane-header-actions
			draggable={false}
			onpointerdown={(e) => e.stopPropagation()}
		>
			{#if !lattice.sidebarOpen && lattice.viewers.length > 0 && ((isTopLeft ?? paneIdx <= 0) || lattice.isMobile)}
				<button
					type="button"
					data-viewers-btn
					onclick={(e) => {
						e.stopPropagation();
						void lattice.openDevicesModal();
					}}
					class="hidden h-7 shrink-0 items-center gap-1.5 rounded-full border border-border-subtle bg-panel/80 px-1.5 text-[10px] text-ink-muted transition-colors hover:border-border-strong hover:text-ink sm:flex"
					title="Active viewers & devices ({lattice.viewers.length} online)"
					aria-label="Active viewers and devices"
				>
					<span class="flex shrink-0 items-center -space-x-1.5">
						{#each lattice.viewers.slice(0, 3) as v (v.sessionId)}
							{@const isSelf = v.sessionId === lattice.selfPresence?.sessionId}
							<span
								data-viewer-avatar={v.sessionId}
								class="flex h-[18px] w-[18px] shrink-0 items-center justify-center rounded-full font-sans text-[10px] font-semibold leading-none ring-2 ring-canvas {isSelf
									? 'bg-ink text-canvas'
									: ''}"
								style={!isSelf ? `--viewer-color: ${v.color};` : ''}
							>
								{viewerInitial(v)}
							</span>
						{/each}
					</span>
					<span class="pr-0.5 font-mono text-[10.5px] font-medium {lattice.theme === 'light' ? 'text-ink' : 'text-ink-muted'}">
						{lattice.viewers.length}
					</span>
				</button>
			{/if}

			{#if lattice.isMobile}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						void lattice.createTab('shell', 'shell', 'sh', ownerWs.id);
					}}
					data-new-tab-btn
					class="flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
					aria-label="New shell tab"
					title="New shell tab"
				>
					<Plus class="h-4 w-4 shrink-0" />
				</button>
			{/if}
			{#if lattice.isMobile && isNarrowSplit && !hasMobilePaneStrip && !isZoomedHere}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						cycleSplitPane();
					}}
					data-mobile-pane-switcher
					data-mobile-pane-switch
					class="flex h-7 shrink-0 items-center rounded border border-border-subtle bg-elevated px-1.5 font-mono text-[10px] text-ink-muted hover:text-ink"
					title="Switch split pane"
					aria-label="Switch split pane"
				>
					{(paneIdx >= 0 ? paneIdx : 0) + 1}/{ownerTab.panes.length}
				</button>
			{/if}

			{#if latticeSettings.isPaneLocked(pane.id)}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						latticeSettings.togglePaneLock(pane.id);
						lattice.showToast('Unlocked pane');
					}}
					data-pane-locked-badge
					class="flex h-6 shrink-0 items-center gap-1 rounded border border-border-strong bg-elevated px-1.5 text-[10px] text-ink-muted hover:text-ink"
					title="Pane is locked against accidental close — click to unlock"
				>
					<Lock class="h-3 w-3 shrink-0" />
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
						? 'border-status-ok/40 bg-status-ok/12 text-status-ok hover:bg-status-ok/18'
						: 'border-border-subtle bg-elevated text-ink-muted hover:text-ink'}"
					title="{paneWatches.length} timed watch(es) on this pane — click to manage or toggle ON/OFF"
				>
					<Repeat class="h-3 w-3 shrink-0" />
					<span>{totalWatchTicks}t</span>
				</button>
			{/if}

			<input
				{@attach bindFileInput}
				type="file"
				multiple
				onchange={handleTerminalFilePicked}
				data-terminal-file-input
				class="hidden"
				aria-label="Attach image or file to terminal"
			/>

			{#if !compactHeader}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						toggleDagOverlay();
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
					onclick={(e) => {
						e.stopPropagation();
						toggleTraceOverlay();
					}}
					data-pane-trace-toggle={pane.id}
					aria-pressed={traceOpen}
					class="flex h-7 w-7 shrink-0 items-center justify-center rounded transition-colors {traceOpen
						? 'bg-elevated text-ink ring-1 ring-inset ring-border-strong'
						: 'text-ink-dim hover:bg-hover hover:text-ink'}"
					title={traceOpen ? 'Close session traces' : 'Session traces'}
					aria-label={traceOpen ? 'Close session traces' : 'Open session traces'}
				>
					<Activity class="h-4 w-4 shrink-0" />
				</button>

				<button
					type="button"
					onpointerenter={prewarmExplorer}
					onfocus={prewarmExplorer}
					onclick={(e) => {
						e.stopPropagation();
						toggleExplorerOverlay();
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

				<button
					type="button"
					disabled={!canUploadToHost}
					onclick={(e) => {
						e.stopPropagation();
						if (!canUploadToHost) {
							lattice.showToast(
								formatPolicyBlockedMessage('files_upload', {
									hostLabel: ownerHost?.label ?? ownerWs.computerId
								})
							);
							return;
						}
						fileInputEl?.click();
					}}
					data-terminal-attach-btn
					data-policy-locked={!canUploadToHost ? 'files_upload' : undefined}
					class="flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink disabled:cursor-not-allowed disabled:opacity-35"
					title={canUploadToHost
						? 'Attach image or file (or paste / drag-drop into terminal)'
						: `Uploads locked on ${ownerHost?.label ?? ownerWs.computerId} (files_upload=off)`}
					aria-label={canUploadToHost
						? 'Attach image or file to terminal'
						: 'Attach file locked by Mesh Policy'}
				>
					{#if canUploadToHost}
						<Paperclip class="h-4 w-4 shrink-0" />
					{:else}
						<Lock class="h-3.5 w-3.5 shrink-0" />
					{/if}
				</button>
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						void terminalApi?.pasteFromClipboard();
					}}
					class="hidden h-7 w-7 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink sm:flex"
					title="Paste clipboard text or image ({pasteShortcutLabel})"
					aria-label="Paste into terminal"
				>
					<ClipboardPaste class="h-4 w-4 shrink-0" />
				</button>
			{/if}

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

			{#if pane.harness !== 'terminal' && !compactHeader}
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
							canUpload: canUploadToHost,
							onPaste: () => void terminalApi?.pasteFromClipboard(),
							onToggleExplorer: toggleExplorerOverlay,
							explorerOpen,
							onToggleDag: toggleDagOverlay,
							dagOpen,
							onToggleTrace: toggleTraceOverlay,
							traceOpen,
							sourceId: toggleId
						}
					);
				}}
				class="flex shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink {ultraCompactHeader
					? 'h-6 w-6'
					: 'h-7 w-7'}"
				aria-label="Pane actions"
				aria-expanded={lattice.contextMenu?.sourceId === `pane-menu:${pane.id}`}
				title="Pane actions"
				data-pane-menu-btn
				data-menu-toggle-id="pane-menu:{pane.id}"
			>
				{#if lattice.isMobile || compactHeader}
					<Menu class="{ultraCompactHeader ? 'h-3.5 w-3.5' : 'h-4 w-4'} shrink-0" />
				{:else}
					<MoreHorizontal class="h-4 w-4 shrink-0" />
				{/if}
			</button>

			{#if isZoomedHere}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						lattice.setZoomedPane(ownerWs.id, ownerTab.id, null);
					}}
					data-pane-unzoom-btn
					class="flex h-6 shrink-0 items-center gap-1 rounded border border-border-strong bg-elevated px-1.5 font-mono text-[10px] text-ink hover:bg-hover"
					title="Unzoom pane"
					aria-label="Unzoom pane"
				>
					<Minimize2 class="h-3 w-3 shrink-0" />
					<span>Unzoom</span>
				</button>
			{/if}

			{#if canClose && !lattice.isMobile}
				<button
					type="button"
					draggable={false}
					onpointerdown={(e) => e.stopPropagation()}
					onmousedown={(e) => e.stopPropagation()}
					ondragstart={(e) => e.preventDefault()}
					onclick={(e) => {
						e.stopPropagation();
						void lattice.closePane(pane.id);
					}}
					data-pane-close-btn
					class="flex shrink-0 items-center justify-center rounded transition-colors {ultraCompactHeader
						? 'h-6 w-6'
						: 'h-7 w-7'} {otherPaneViewers.length > 0
						? 'text-status-err hover:bg-status-err/15'
						: 'text-ink-dim hover:bg-hover hover:text-ink'}"
					title={otherPaneViewers.length > 0
						? `Force close (${otherPaneViewers.length + 1} viewers)`
						: ownerTab.panes.length > 1
							? 'Close pane'
							: 'Close tab'}
					aria-label={otherPaneViewers.length > 0
						? 'Force close pane'
						: ownerTab.panes.length > 1
							? 'Close pane'
							: 'Close tab'}
				>
					<X class="h-4 w-4 shrink-0" />
				</button>
			{/if}
		</div>
	</div>

	<!-- Live full-bleed PTY terminal viewport; DAG & File Explorer consume the full pane on desktop & mobile (zero PTY resize churn) -->
	<div class="relative flex min-h-0 flex-1 flex-col overflow-hidden">
		{#if pane.id !== 'pending'}
			<div class="relative flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
				<TerminalPane
					{pane}
					computerId={ownerWs.computerId}
					visible={layerActive && !explorerOpen && !dagOpen && !traceOpen}
					focused={focused && layerActive && !explorerOpen && !dagOpen && !traceOpen}
					onAttachClick={() => fileInputEl?.click()}
					onReadyApi={(api) => {
						terminalApi = api;
						lattice.registerTerminalApi(
							pane.id,
							api
								? {
										...api,
										cycleLens: () => {
											if (!dagOpen && !traceOpen && !explorerOpen) {
												toggleDagOverlay();
											} else if (dagOpen) {
												toggleTraceOverlay();
											} else if (traceOpen) {
												toggleExplorerOverlay();
											} else {
												explorerStore.close(pane.id);
											}
										}
									}
								: null
						);
					}}
				/>
			</div>

			{#if dagOpen}
				<div
					class="absolute inset-0 z-20 flex min-h-0 flex-col overflow-hidden bg-canvas"
					data-pane-dag-full
					data-pane-dag-mobile-full={lattice.isMobile ? '' : undefined}
				>
					<svelte:boundary>
						<PaneDagView
							seatId={pane.id}
							paneLabel={pane.name || ownerTab.title}
							onClose={() => {
								dagOpen = false;
								if (!lattice.isMobile) {
									requestAnimationFrame(() => terminalApi?.focus());
								}
							}}
						/>
						{#snippet failed(err, reset)}
							<div class="grid flex-1 place-items-center p-6 text-xs">
								<div class="flex max-w-sm flex-col gap-3 rounded-lg border border-border-strong bg-panel p-4">
									<p class="font-medium text-status-err">DAG viewer interrupted</p>
									<p class="font-mono text-[11px] text-ink-dim break-words">
										{err instanceof Error ? err.message : String(err)}
									</p>
									<div class="flex items-center justify-end gap-2">
										<button
											type="button"
											onclick={() => {
												dagOpen = false;
											}}
											class="rounded border border-border-subtle px-2.5 py-1 text-[11px] text-ink-muted hover:text-ink"
										>
											Close
										</button>
										<button
											type="button"
											onclick={reset}
											class="rounded border border-border-strong bg-elevated px-2.5 py-1 text-[11px] font-medium text-ink hover:bg-hover"
										>
											Retry
										</button>
									</div>
								</div>
							</div>
						{/snippet}
					</svelte:boundary>
				</div>
			{/if}

			{#if traceOpen}
				<div
					class="absolute inset-0 z-20 flex min-h-0 flex-col overflow-hidden bg-canvas"
					data-pane-trace-full
				>
					{#if TraceViewerCmp}
						<TraceViewerCmp
							mode="pane"
							computerId={ownerWs.computerId}
							seatId={pane.seat || pane.id}
							seatAliases={[pane.seat, pane.id, pane.code, paneTarget, paneSeatAddr].filter(Boolean) as string[]}
							paneLabel={pane.name || ownerTab.title}
							onClose={() => {
								traceOpen = false;
								if (!lattice.isMobile) {
									requestAnimationFrame(() => terminalApi?.focus());
								}
							}}
							onOpenGlobal={() => {
								traceOpen = false;
								lattice.openTraceModal();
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
