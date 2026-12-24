<script lang="ts">
	import {
		Activity,
		BarChart3,
		ChevronDown,
		ChevronRight,
		Circle,
		CircleDot,
		Info,
		Laptop,
		Loader2,
		Lock,
		Moon,
		MoreHorizontal,
		Plus,
		RefreshCw,
		Repeat,
		Search,
		Server,
		Settings,
		Sun,
		Users,
		X
	} from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import InfoUpdatesPopover from '$lib/components/InfoUpdatesPopover.svelte';
	import UsageMetricsPopover from '$lib/components/UsageMetricsPopover.svelte';
	import {
		openAgentMenu,
		openComputerMenu,
		openPaneMenu,
		openTabMenu,
		openWorkspaceMenu
	} from '$lib/components/menus';
	import { HARNESS_PRESETS, lattice } from '$lib/state/lattice.svelte';
	import { latticeSettings } from '$lib/state/settings.svelte';
	import { updatesStore } from '$lib/state/updates.svelte';

	let newWorkspaceOpen = $state(false);
	let newWorkspaceName = $state('');
	let newWorkspaceComputerId = $state('local');
	let sidebarFilterQuery = $state('');

	let connectedHosts = $derived(lattice.connectedComputers);
	let hasMultipleHosts = $derived(lattice.computers.length > 1);
	let disconnectedComputers = $derived.by(() => {
		const now = lattice.disconnectClockMs;
		return lattice.computers.filter((c) => {
			const st = c.status ?? 'connected';
			if (st === 'offline') return true;
			if (st === 'reconnecting' || st === 'degraded') {
				const since = lattice.computerDisconnectedSince[c.id] ?? now;
				// 1.8s monochrome grace window: sub-second Tailcat reconnects stay 100% invisible
				return now - since >= 1800;
			}
			return false;
		});
	});
	let showHostPicker = $derived(connectedHosts.length > 1);

	function openNewWorkspaceForm() {
		const willOpen = !newWorkspaceOpen;
		newWorkspaceOpen = willOpen;
		if (willOpen) {
			const preferred = lattice.activeWorkspace?.computerId || lattice.activeComputerId || 'local';
			newWorkspaceComputerId = connectedHosts.some((c) => c.id === preferred)
				? preferred
				: (connectedHosts[0]?.id ?? 'local');
		}
	}

	$effect(() => {
		if (!newWorkspaceOpen) return;
		if (!connectedHosts.some((c) => c.id === newWorkspaceComputerId)) {
			newWorkspaceComputerId = connectedHosts[0]?.id ?? 'local';
		}
	});

	let newAgentOpen = $state(false);
	let agentNameInput = $state('');
	let agentProgram = $state('codex');

	function loadAgentsExpanded(): boolean {
		if (typeof window === 'undefined') return false;
		try {
			return window.localStorage.getItem('lattice:agentsCardExpanded') === '1';
		} catch {
			return false;
		}
	}

	let agentsExpanded = $state(loadAgentsExpanded());

	function setAgentsExpanded(next: boolean) {
		agentsExpanded = next;
		if (agentsExpanded) {
			lattice.refreshNonPushRemoteMachines();
			void lattice.refreshAllRuntimeAgents({ force: true });
		} else {
			newAgentOpen = false;
		}
		try {
			window.localStorage.setItem('lattice:agentsCardExpanded', agentsExpanded ? '1' : '0');
		} catch {
			/* ignore */
		}
	}

	function toggleAgentsExpanded() {
		setAgentsExpanded(!agentsExpanded);
	}

	let metricsOpen = $state(false);
	let infoOpen = $state(false);
	let dropWorkspaceId = $state<string | null>(null);

	$effect(() => {
		updatesStore.ensureLoaded();
	});

	function viewerInitial(viewer: { name?: string; deviceLabel?: string }): string {
		const raw = (viewer.name || viewer.deviceLabel || '?').trim();
		const m = raw.match(/[A-Za-z0-9]/);
		return (m ? m[0] : raw.charAt(0) || '?').toUpperCase();
	}

	function viewerAvatarStyle(color: string): string {
		return `--viewer-color: ${color};`;
	}

	let filteredWorkspaces = $derived.by(() => {
		const hiddenPcs = latticeSettings.data.hiddenMachines || [];
		const allUnexpired = lattice.workspaces.filter(
			(w) => w.id !== 'pending' && !lattice.isComputerWorkspacesHidden(w.computerId)
		);
		const afterPcFilter =
			hiddenPcs.length > 0
				? allUnexpired.filter((w) => !hiddenPcs.includes(w.computerId))
				: allUnexpired;
		// Never strand the user with 0 workspaces if all remaining PCs were toggled hidden
		const all = afterPcFilter.length > 0 ? afterPcFilter : allUnexpired;
		const q = sidebarFilterQuery.trim().toLowerCase();
		if (!q) return all;
		return all.filter((ws) => {
			if (ws.name.toLowerCase().includes(q) || ws.code.toLowerCase().includes(q)) return true;
			const host = lattice.computerById(ws.computerId);
			if (host && host.label.toLowerCase().includes(q)) return true;
			return ws.tabs.some(
				(tab) =>
					tab.title.toLowerCase().includes(q) ||
					tab.panes.some(
						(p) =>
							(p.name || '').toLowerCase().includes(q) ||
							p.model.toLowerCase().includes(q) ||
							p.agent.toLowerCase().includes(q)
					)
			);
		});
	});

	let orderedAgents = $derived.by(() => {
		const hiddenPcs = latticeSettings.data.hiddenMachines || [];
		const base = lattice.agents.filter(
			(a) => !lattice.isComputerWorkspacesHidden(a.computerId) && !hiddenPcs.includes(a.computerId)
		);
		const list = [...(base.length > 0 ? base : lattice.agents)];
		const mode = latticeSettings.data.agentOrder;
		if (mode === 'workspace') return list;
		const stateRank: Record<string, number> = {
			blocked: 0,
			error: 1,
			working: 2,
			active: 3,
			done: 4,
			idle: 5
		};
		if (mode === 'waiting') {
			return list.sort((a, b) => {
				const ra = a.state === 'blocked' || a.state === 'error' ? 0 : a.state === 'working' ? 1 : 2;
				const rb = b.state === 'blocked' || b.state === 'error' ? 0 : b.state === 'working' ? 1 : 2;
				return ra - rb;
			});
		}
		if (mode === 'state') {
			return list.sort((a, b) => (stateRank[a.state] ?? 9) - (stateRank[b.state] ?? 9));
		}
		if (mode === 'name') {
			return list.sort((a, b) => a.name.localeCompare(b.name));
		}
		if (mode === 'activity') {
			const seqs = lattice.agentActivitySeq;
			return list.sort((a, b) => (seqs[b.paneId] ?? 0) - (seqs[a.paneId] ?? 0));
		}
		return list;
	});

	function statusSymbolFor(st: string): string {
		if (st === 'working') return '◐';
		if (st === 'blocked') return '!';
		if (st === 'error') return '×';
		if (st === 'done') return '✓';
		return '○';
	}

	let workingOrderedAgentsCount = $derived(
		orderedAgents.filter((a) => a.state === 'working').length
	);
	let idleAgentsCount = $derived(
		orderedAgents.filter((a) => a.state === 'idle' || a.state === 'done' || a.state === 'active').length
	);
	let blockedAgentsCount = $derived(
		orderedAgents.filter((a) => a.state === 'blocked' || a.state === 'error').length
	);
	let agentsSummaryText = $derived.by(() => {
		if (orderedAgents.length === 0) return '0 running';
		const parts: string[] = [];
		if (workingOrderedAgentsCount > 0) parts.push(`${workingOrderedAgentsCount} working`);
		if (blockedAgentsCount > 0) parts.push(`${blockedAgentsCount} attention`);
		if (idleAgentsCount > 0 || parts.length === 0) parts.push(`${idleAgentsCount} idle`);
		return parts.join(' · ');
	});

	function loadCollapsedWorkspaces(): Record<string, boolean> {
		if (typeof window === 'undefined') return {};
		try {
			const raw = window.localStorage.getItem('lattice:collapsedWorkspaces');
			return raw ? JSON.parse(raw) : {};
		} catch {
			return {};
		}
	}

	let collapsedWorkspaces = $state<Record<string, boolean>>(loadCollapsedWorkspaces());
	let collapsedTabs = $state<Record<string, boolean>>({});

	function toggleWorkspaceExpand(id: string) {
		collapsedWorkspaces[id] = !(collapsedWorkspaces[id] ?? false);
		try {
			window.localStorage.setItem('lattice:collapsedWorkspaces', JSON.stringify(collapsedWorkspaces));
		} catch {
			/* ignore */
		}
	}

	function toggleTabExpand(tabId: string) {
		collapsedTabs[tabId] = !collapsedTabs[tabId];
	}

	function closeDrawerOnMobile() {
		if (lattice.isMobile) lattice.sidebarOpen = false;
	}

	function isRowActionTarget(target: EventTarget | null): boolean {
		return Boolean(target instanceof Element && target.closest('[data-sidebar-action]'));
	}

	function activateWorkspaceRow(wsId: string) {
		if (lattice.traceModalOpen) lattice.closeTraceModal();
		lattice.selectWorkspace(wsId);
		if (collapsedWorkspaces[wsId]) {
			collapsedWorkspaces[wsId] = false;
		}
	}

	function activateTabRow(wsId: string, tabId: string, closeOnMobile = false) {
		if (lattice.traceModalOpen) lattice.closeTraceModal();
		lattice.selectTab(wsId, tabId);
		if (closeOnMobile) closeDrawerOnMobile();
	}

	function activatePaneRow(wsId: string, tabId: string, paneId: string, closeOnMobile = false) {
		if (lattice.traceModalOpen) lattice.closeTraceModal();
		lattice.focusPane(wsId, tabId, paneId);
		if (closeOnMobile) closeDrawerOnMobile();
	}

	function parseDragPayload(e: DragEvent) {
		if (lattice.draggingItem) return lattice.draggingItem;
		const raw = e.dataTransfer?.getData('application/x-lattice-drag');
		if (!raw) return null;
		try {
			return JSON.parse(raw) as {
				kind: 'pane' | 'tab';
				computerId: string;
				workspaceId: string;
				tabId: string;
				paneId?: string;
				target: string;
			};
		} catch {
			return null;
		}
	}

	function handleWorkspaceDragOver(e: DragEvent, wsId: string, wsComputerId: string) {
		const drag = lattice.draggingItem;
		if (!drag || drag.workspaceId === wsId || drag.computerId !== wsComputerId) return;
		e.preventDefault();
		if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
		dropWorkspaceId = wsId;
	}

	function handleWorkspaceDragLeave(wsId: string) {
		if (dropWorkspaceId === wsId) dropWorkspaceId = null;
	}

	function handleWorkspaceDrop(e: DragEvent, wsId: string, wsComputerId: string) {
		dropWorkspaceId = null;
		const drag = parseDragPayload(e);
		lattice.draggingItem = null;
		if (!drag || drag.workspaceId === wsId || drag.computerId !== wsComputerId) return;
		e.preventDefault();
		e.stopPropagation();
		if (drag.kind === 'pane') {
			void lattice.movePane(drag.paneId || drag.target, { targetWorkspaceId: wsId });
		} else {
			void lattice.moveTab(drag.workspaceId, drag.tabId, { targetWorkspaceId: wsId });
		}
	}

	function handleSidebarPaneDragStart(
		e: DragEvent,
		computerId: string,
		wsId: string,
		tabId: string,
		paneId: string,
		target: string
	) {
		if (e.target instanceof Element && e.target.closest('[data-sidebar-action]')) {
			e.preventDefault();
			return;
		}
		const payload = { kind: 'pane' as const, computerId, workspaceId: wsId, tabId, paneId, target };
		lattice.draggingItem = payload;
		if (e.dataTransfer) {
			e.dataTransfer.effectAllowed = 'move';
			e.dataTransfer.setData('application/x-lattice-drag', JSON.stringify(payload));
			e.dataTransfer.setData('text/plain', target);
		}
	}

	function handleSidebarTabDragStart(
		e: DragEvent,
		computerId: string,
		wsId: string,
		tabId: string,
		target: string
	) {
		const payload = { kind: 'tab' as const, computerId, workspaceId: wsId, tabId, target };
		lattice.draggingItem = payload;
		if (e.dataTransfer) {
			e.dataTransfer.effectAllowed = 'move';
			e.dataTransfer.setData('application/x-lattice-drag', JSON.stringify(payload));
			e.dataTransfer.setData('text/plain', target);
		}
	}

	function submitWorkspace(e: Event) {
		e.preventDefault();
		if (!newWorkspaceName.trim()) return;
		const targetHost = showHostPicker ? newWorkspaceComputerId : undefined;
		void lattice.createWorkspace(newWorkspaceName, targetHost);
		newWorkspaceName = '';
		newWorkspaceOpen = false;
	}

	function submitAgent(e: Event) {
		e.preventDefault();
		const kind = agentProgram === 'sh' ? 'shell' : 'agent';
		lattice.spawnAgent(agentNameInput, kind, agentProgram);
		agentNameInput = '';
		newAgentOpen = false;
	}

	function paneStateOf(status: string): 'working' | 'blocked' | 'done' | 'error' | 'idle' {
		if (status === 'thinking') return 'working';
		if (status === 'blocked' || status === 'done' || status === 'error') return status;
		return 'idle';
	}
</script>

<aside
	style={!lattice.isMobile ? `width: ${lattice.sidebarWidth}px;` : ''}
	class="flex h-full shrink-0 flex-col bg-panel select-none {lattice.isMobile ? 'w-full' : ''}"
	aria-label="Workspaces, agents, and computers"
	data-sidebar
>
	<!-- Sidebar top brand header (h-11 matches PaneView header height for exact Δy = 0 toggle alignment) -->
	<div
		class="flex h-11 shrink-0 items-center justify-between gap-2 pl-3 pr-[44px]"
		data-sidebar-brand-header
	>
		<div class="flex min-w-0 items-center">
			<img
				src={lattice.theme === 'light'
					? '/brand/lockup-horizontal-light.svg'
					: '/brand/lockup-horizontal-dark.svg'}
				alt="Lattice"
				width="86"
				height="30"
				decoding="async"
				class="h-[22px] w-auto shrink-0 select-none"
				data-brand-lockup
			/>
		</div>

		<div class="flex shrink-0 items-center gap-1">
			<button
				type="button"
				onclick={() => void lattice.openDevicesModal()}
				data-viewers-btn
				class="flex h-7 shrink-0 items-center gap-1.5 rounded-full border border-border-subtle bg-canvas/80 px-1.5 text-[11px] text-ink-muted transition-colors hover:border-border-strong hover:text-ink"
				title="Active viewers & enrolled devices ({lattice.viewers.length} online)"
				aria-label="Active viewers and enrolled devices"
			>
				{#if lattice.viewers.length > 0}
					<span class="flex shrink-0 items-center -space-x-1.5">
						{#each lattice.viewers.slice(0, 3) as v (v.sessionId)}
							{@const isSelf = v.sessionId === lattice.selfPresence?.sessionId}
							<span
								data-viewer-avatar={v.sessionId}
								class="flex h-[18px] w-[18px] shrink-0 items-center justify-center rounded-full font-sans text-[10px] font-semibold leading-none ring-2 ring-panel {isSelf
									? 'bg-ink text-canvas'
									: ''}"
								style={!isSelf ? viewerAvatarStyle(v.color) : ''}
							>
								{viewerInitial(v)}
							</span>
						{/each}
					</span>
					<span class="pr-0.5 shrink-0 font-mono text-[11px] font-medium {lattice.theme === 'light' ? 'text-ink' : 'text-ink-muted'}">
						{lattice.viewers.length}
					</span>
				{:else}
					<Users class="h-3.5 w-3.5 shrink-0" />
				{/if}
			</button>
		</div>
	</div>

	<!-- Workspace / pane search filter -->
	{#if latticeSettings.data.sidebarFilter}
		<div class="shrink-0 px-2.5 pt-1 pb-2" data-sidebar-filter-box>
			<div class="relative flex items-center">
				<Search class="pointer-events-none absolute left-2.5 h-3.5 w-3.5 text-ink-dim" />
				<input
					type="text"
					bind:value={sidebarFilterQuery}
					placeholder="Filter workspaces..."
					aria-label="Filter workspaces"
					data-sidebar-filter-input
					class="h-8 w-full rounded-lg border border-border-subtle bg-canvas/75 pl-8 pr-7 text-[12px] text-ink placeholder:text-ink-dim transition-colors focus:border-border-strong focus:bg-canvas focus:outline-none"
				/>
				{#if sidebarFilterQuery}
					<button
						type="button"
						onclick={() => (sidebarFilterQuery = '')}
						aria-label="Clear filter"
						class="absolute right-1.5 flex h-5 w-5 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
					>
						<X class="h-3 w-3" />
					</button>
				{/if}
			</div>
		</div>
	{/if}

	<div class="flex flex-1 flex-col gap-4 overflow-y-auto px-2.5 pt-1 pb-3">
		<!-- WORKSPACES -> TABS (with monogram user avatars & count badges) -> AGENTS/PANES -->
		<section class="flex flex-col gap-1.5">
			<div class="flex items-center justify-between px-1.5">
				<h2 class="text-[10.5px] font-medium tracking-[0.08em] text-ink-dim uppercase">
					Workspaces
				</h2>
				<button
					type="button"
					onclick={openNewWorkspaceForm}
					data-new-workspace-toggle
					class="flex h-5 w-5 items-center justify-center rounded-md text-ink-muted transition-colors hover:bg-hover hover:text-ink"
					title="New workspace"
					aria-label="New workspace"
				>
					<Plus class="h-3.5 w-3.5" />
				</button>
			</div>

			{#if newWorkspaceOpen}
				<form
					onsubmit={submitWorkspace}
					data-new-workspace-form
					class="flex flex-col gap-1.5 rounded-lg border border-border-subtle bg-canvas/85 p-2"
				>
					{#if showHostPicker}
						<div class="flex flex-col gap-1" data-workspace-host-picker>
							<span class="px-0.5 text-[10px] font-medium tracking-wide text-ink-dim uppercase">
								Target host
							</span>
							<div class="flex flex-wrap gap-1" role="radiogroup" aria-label="Target host">
								{#each connectedHosts as host (host.id)}
									{@const selected = host.id === newWorkspaceComputerId}
									<button
										type="button"
										role="radio"
										aria-checked={selected}
										data-workspace-host-option={host.id}
										onclick={() => (newWorkspaceComputerId = host.id)}
										class="flex min-w-0 max-w-full items-center gap-1 rounded-md border px-1.5 py-0.5 text-[11px] transition-colors {selected
											? 'border-border-strong bg-elevated font-medium text-ink'
											: 'border-border-subtle text-ink-muted hover:bg-hover hover:text-ink'}"
										title="{host.label} ({host.mode})"
									>
										{#if host.isLocal}
											<Laptop class="h-2.5 w-2.5 shrink-0 text-ink-dim" />
										{:else}
											<Server class="h-2.5 w-2.5 shrink-0 text-ink-dim" />
										{/if}
										<span class="truncate">{host.label}</span>
									</button>
								{/each}
							</div>
						</div>
					{/if}
					<div class="flex items-center gap-1">
						<input
							type="text"
							bind:value={newWorkspaceName}
							placeholder="workspace name"
							aria-label="New workspace name"
							data-new-workspace-input
							class="h-7 min-w-0 flex-1 rounded-md border border-border-strong bg-canvas px-2 text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
						/>
						<button
							type="submit"
							data-new-workspace-submit
							class="h-7 rounded-md border border-border-strong bg-elevated px-2.5 text-[11px] font-medium text-ink hover:bg-hover"
						>
							Add
						</button>
					</div>
				</form>
			{/if}

			<div class="flex flex-col gap-2">
				{#each filteredWorkspaces as ws, wsIdx (ws.id)}
					{@const isWsActive = !lattice.traceModalOpen && ws.id === lattice.activeWorkspace.id}
					{@const isExpanded = sidebarFilterQuery.trim().length > 0 ? true : !(collapsedWorkspaces[ws.id] ?? false)}
					{@const wsHost = lattice.computerById(ws.computerId)}
					<div
						class="flex flex-col rounded-lg transition-colors {dropWorkspaceId === ws.id
							? 'bg-sky-500/15 ring-1 ring-sky-400/70'
							: ''}"
						role="presentation"
						data-workspace-drop={ws.id}
						data-workspace-host={ws.computerId}
						ondragover={(e) => handleWorkspaceDragOver(e, ws.id, ws.computerId)}
						ondragleave={() => handleWorkspaceDragLeave(ws.id)}
						ondrop={(e) => handleWorkspaceDrop(e, ws.id, ws.computerId)}
					>
						<div
							role="presentation"
							title="{wsHost && hasMultipleHosts ? `${wsHost.label} · ` : ''}{ws.code} · right-click to manage, drop pane here to move"
							oncontextmenu={(e) => openWorkspaceMenu(e, ws, wsIdx)}
							onpointerdown={(e) => {
								if (e.button !== 0 || e.pointerType === 'touch' || isRowActionTarget(e.target)) return;
								activateWorkspaceRow(ws.id);
							}}
							onclick={(e) => {
								if (isRowActionTarget(e.target)) return;
								activateWorkspaceRow(ws.id);
							}}
							class="group flex cursor-pointer items-center gap-1 rounded-lg px-1.5 py-1.5 transition-colors {isWsActive
								? 'text-ink'
								: 'text-ink-muted hover:bg-hover/70 hover:text-ink'}"
						>
							<button
								type="button"
								data-sidebar-action
								onclick={(e) => {
									e.stopPropagation();
									toggleWorkspaceExpand(ws.id);
								}}
								class="flex h-4 w-4 shrink-0 items-center justify-center text-ink-dim hover:text-ink"
								aria-label="Toggle {ws.name}"
							>
								{#if isExpanded}
									<ChevronDown class="h-3 w-3" />
								{:else}
									<ChevronRight class="h-3 w-3" />
								{/if}
							</button>

							<button
								type="button"
								onclick={(e) => {
									e.stopPropagation();
									activateWorkspaceRow(ws.id);
								}}
								class="flex min-w-0 flex-1 items-center gap-1.5 text-left"
							>
								<span class="truncate text-[13px] font-semibold tracking-[-0.015em] {isWsActive ? 'text-ink' : ''}"
									>{ws.name}</span
								>
								{#if hasMultipleHosts && wsHost}
									<span
										data-workspace-host-badge={ws.computerId}
										class="group/host relative ml-auto inline-flex h-5 w-5 shrink-0 items-center justify-center rounded-md text-ink-dim transition-colors hover:bg-hover hover:text-ink"
										title="Host: {wsHost.label}"
										aria-label="Host: {wsHost.label}"
									>
										{#if wsHost.isLocal}
											<Laptop class="h-3 w-3 shrink-0" />
										{:else}
											<Server class="h-3 w-3 shrink-0" />
										{/if}
										<span
											role="tooltip"
											data-workspace-host-tooltip={ws.computerId}
											class="pointer-events-none absolute right-0 bottom-full z-40 mb-1.5 whitespace-nowrap rounded-md border border-border-strong bg-elevated px-2 py-0.5 font-mono text-[10px] text-ink opacity-0 shadow-lg transition-opacity duration-100 group-hover/host:opacity-100"
										>
											{wsHost.label}
										</span>
									</span>
								{/if}
							</button>

							<button
								type="button"
								data-sidebar-action
								data-sidebar-ws-menu={ws.id}
								data-menu-toggle-id="sidebar-ws:{ws.id}"
								onclick={(e) => {
									e.stopPropagation();
									const toggleId = `sidebar-ws:${ws.id}`;
									if (lattice.contextMenu?.sourceId === toggleId) {
										lattice.closeContextMenu();
										return;
									}
									const rect = e.currentTarget.getBoundingClientRect();
									openWorkspaceMenu(
										new MouseEvent('contextmenu', {
											clientX: rect.right + 4,
											clientY: rect.top
										}),
										ws,
										wsIdx,
										{ sourceId: toggleId }
									);
								}}
								class="flex h-5 w-5 shrink-0 items-center justify-center rounded-md text-ink-dim transition-opacity hover:bg-hover hover:text-ink sm:h-4 sm:w-4 sm:opacity-0 sm:group-hover:opacity-100"
								title="Rename or manage workspace"
								aria-label="Manage workspace {ws.name}"
							>
								<MoreHorizontal class="h-3 w-3" />
							</button>

							<button
								type="button"
								data-sidebar-action
								onclick={(e) => {
									e.stopPropagation();
									if (collapsedWorkspaces[ws.id]) collapsedWorkspaces[ws.id] = false;
									void lattice.createTab('shell', 'shell', 'sh', ws.id);
								}}
								data-ws-new-tab={ws.id}
								class="flex h-5 w-5 shrink-0 items-center justify-center rounded-md text-ink-dim transition-opacity hover:bg-hover hover:text-ink sm:h-4 sm:w-4 sm:opacity-0 sm:group-hover:opacity-100 {isWsActive
									? 'sm:opacity-100'
									: ''}"
								title="New shell tab in {ws.name}"
								aria-label="New shell tab in {ws.name}"
							>
								<Plus class="h-3 w-3" />
							</button>
						</div>

						{#if isExpanded}
							<div class="ml-[11px] mt-0.5 flex flex-col gap-0.5 border-l border-border-subtle/70 pl-2">
								{#each ws.tabs as tab, tabIdx (tab.id)}
									{@const isTabActive = isWsActive && tab.id === ws.activeTabId}
									{@const tabTarget = `${ws.code}:${tab.code}`}
									{@const tabViewers = lattice.viewersForTab(ws.id, tab.id, true)}
									{@const isTabExpanded = !(collapsedTabs[tab.id] ?? false)}
									<div class="flex flex-col" data-sidebar-tab-group={tab.id}>
										<!-- Tab row with monogram viewer avatars, circular count pill & split-pane '+' button -->
										<div
											role="presentation"
											draggable={!lattice.isMobile}
											ondragstart={(e) => handleSidebarTabDragStart(e, ws.computerId, ws.id, tab.id, tabTarget)}
											ondragend={() => {
												lattice.draggingItem = null;
											}}
											oncontextmenu={(e) => openTabMenu(e, ws, tab, tabIdx)}
											onpointerdown={(e) => {
												if (e.button !== 0 || e.pointerType === 'touch' || isRowActionTarget(e.target)) return;
												activateTabRow(ws.id, tab.id, false);
											}}
											onclick={(e) => {
												if (isRowActionTarget(e.target)) return;
												activateTabRow(ws.id, tab.id, true);
											}}
											data-sidebar-tab={tab.id}
											class="group/tab flex cursor-pointer items-center justify-between gap-1 rounded-lg px-1.5 py-1 transition-colors {isTabActive
												? 'text-ink'
												: 'text-ink-muted hover:bg-hover/70 hover:text-ink'}"
										>
											<div class="flex min-w-0 flex-1 items-center gap-1.5">
												<button
													type="button"
													data-sidebar-action
													onclick={(e) => {
														e.stopPropagation();
														toggleTabExpand(tab.id);
													}}
													class="flex h-3.5 w-3.5 shrink-0 items-center justify-center text-ink-dim hover:text-ink"
													aria-label="Toggle agents in {tab.title}"
												>
													{#if isTabExpanded}
														<ChevronDown class="h-2.5 w-2.5" />
													{:else}
														<ChevronRight class="h-2.5 w-2.5" />
													{/if}
												</button>

												<button
													type="button"
													title="{tabTarget} · click to open tab, right-click to manage"
													onclick={(e) => {
														e.stopPropagation();
														activateTabRow(ws.id, tab.id, true);
													}}
													class="flex min-w-0 flex-1 items-center gap-1.5 text-left"
												>
													<span class="truncate text-[12.5px] font-medium tracking-[-0.01em] {isTabActive ? 'text-ink' : ''}">
														{tab.panes.length === 1 &&
														/^(shell|sh|terminal)$/i.test(tab.title.trim()) &&
														(tab.panes[0]?.name || tab.panes[0]?.harness !== 'terminal')
															? tab.panes[0].name || tab.panes[0].model
															: tab.title}
													</span>
												</button>
											</div>

											<div class="flex shrink-0 items-center gap-1">
												<!-- Monogram circular avatars for every user currently viewing this tab -->
												{#if tabViewers.length > 0}
													<span class="flex items-center -space-x-1" data-tab-viewers={tab.id}>
														{#each tabViewers as viewer (viewer.sessionId)}
															{@const isSelf = viewer.sessionId === lattice.selfPresence?.sessionId}
															<button
																type="button"
																data-sidebar-action
																onclick={(e) => {
																	e.stopPropagation();
																	lattice.jumpToViewer(viewer);
																	closeDrawerOnMobile();
																}}
																data-tab-viewer={viewer.sessionId}
																data-viewer-color={viewer.color}
																title="{viewer.name}{isSelf ? ' (you)' : ''} · {viewer.deviceLabel} · click to view"
																aria-label="{viewer.name} viewing {tab.title}"
																class="flex h-[17px] w-[17px] items-center justify-center rounded-full font-sans text-[9.5px] font-semibold leading-none ring-1 ring-panel transition-transform hover:z-10 hover:scale-110 {isSelf
																	? 'bg-ink text-canvas'
																	: ''}"
																style={!isSelf ? viewerAvatarStyle(viewer.color) : ''}
															>
																{viewerInitial(viewer)}
															</button>
														{/each}
													</span>
												{/if}

												<button
													type="button"
													data-sidebar-action
													data-sidebar-tab-menu={tab.id}
													data-menu-toggle-id="sidebar-tab:{tab.id}"
													onclick={(e) => {
														e.stopPropagation();
														const toggleId = `sidebar-tab:${tab.id}`;
														if (lattice.contextMenu?.sourceId === toggleId) {
															lattice.closeContextMenu();
															return;
														}
														const rect = e.currentTarget.getBoundingClientRect();
														openTabMenu(
															new MouseEvent('contextmenu', {
																clientX: rect.right + 4,
																clientY: rect.top
															}),
															ws,
															tab,
															tabIdx,
															{ sourceId: toggleId }
														);
													}}
													class="flex h-5 w-5 shrink-0 items-center justify-center rounded-md text-ink-dim transition-opacity hover:bg-hover hover:text-ink sm:h-4 sm:w-4 sm:opacity-0 sm:group-hover/tab:opacity-100"
													title="Rename or manage tab"
													aria-label="Manage tab {tab.title}"
												>
													<MoreHorizontal class="h-3 w-3" />
												</button>

												<button
													type="button"
													data-sidebar-action
													onclick={(e) => {
														e.stopPropagation();
														lattice.selectTab(ws.id, tab.id);
														const anchorId =
															tab.panes.find((p) => p.id === tab.activePaneId)?.id ??
															tab.panes[tab.panes.length - 1]?.id;
														void lattice.addPane('right', 'shell', 'sh', anchorId);
														closeDrawerOnMobile();
													}}
													data-tab-add-shell={tab.id}
													class="flex h-5 w-5 shrink-0 items-center justify-center rounded-md text-ink-dim transition-opacity hover:bg-hover hover:text-ink active:bg-hover active:text-ink sm:h-4 sm:w-4 sm:opacity-0 sm:group-hover/tab:opacity-100"
													title="Split new shell pane inside {tab.title}"
													aria-label="Split new shell pane inside {tab.title}"
												>
													<Plus class="h-3 w-3 sm:h-2.5 sm:w-2.5" />
												</button>

												<span
													data-tab-pane-count
													data-tab-active={isTabActive ? 'true' : undefined}
													class="inline-grid h-[18px] min-w-[18px] shrink-0 place-items-center rounded-full border font-sans text-[10px] font-semibold leading-none tabular-nums transition-colors {tab.panes.length >= 10
														? 'px-[5px]'
														: 'px-0'} {isTabActive
														? 'border-white/35 bg-elevated text-ink'
														: 'border-white/20 bg-elevated/85 text-ink-muted'}"
													title="{tab.panes.length} {tab.panes.length === 1 ? 'pane' : 'panes'}"
												>
													{tab.panes.length}
												</span>
											</div>
										</div>

										<!-- Nested agents/panes inside this tab -->
										{#if isTabExpanded}
											<div
												class="ml-[10px] mt-0.5 flex flex-col gap-0.5 border-l border-border-subtle/55 pl-2"
												data-tab-agents={tab.id}
											>
												{#each tab.panes as pane, idx (pane.id)}
													{@const isPaneActive = isTabActive && pane.id === tab.activePaneId}
													{@const paneTarget = `${ws.code}:${tab.code}:${pane.code}`}
													{@const rawSt = paneStateOf(pane.status)}
													{@const st = isPaneActive && rawSt === 'done' ? 'idle' : rawSt}
													{@const agentLabel = pane.name
														? pane.name
														: tab.panes.length > 1
															? `${pane.model === 'Terminal' ? 'shell' : pane.model} ${idx + 1}`
															: pane.model === 'Terminal'
																? 'shell'
																: pane.model}
													<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
													<div
														role="group"
														draggable={!lattice.isMobile}
														ondragstart={(e) =>
															handleSidebarPaneDragStart(e, ws.computerId, ws.id, tab.id, pane.id, paneTarget)}
														ondragend={() => {
															lattice.draggingItem = null;
														}}
														oncontextmenu={(e) => openPaneMenu(e, ws, tab, pane, idx)}
														onclick={(e) => {
															if (isRowActionTarget(e.target)) return;
															activatePaneRow(ws.id, tab.id, pane.id, true);
														}}
														data-sidebar-pane={pane.id}
														data-pane-active={isPaneActive ? 'true' : undefined}
														data-pane-state={st}
														class="group/pane flex cursor-pointer items-center justify-between gap-1 rounded-lg px-2 py-1.5 transition-colors {isPaneActive
															? 'border border-border-strong/70 bg-elevated text-ink shadow-xs'
															: 'border border-transparent text-ink-muted hover:bg-hover/70 hover:text-ink'}"
													>
														<button
															type="button"
															title="{paneTarget} · {st} · drag to move, right-click to manage"
															onclick={(e) => {
																e.stopPropagation();
																activatePaneRow(ws.id, tab.id, pane.id, true);
															}}
															class="flex min-w-0 flex-1 items-center justify-between gap-2 text-left"
														>
															<span class="flex min-w-0 items-center gap-2">
																{#if latticeSettings.data.statusIndicators === 'symbols'}
																	<span
																		data-status-symbol={st}
																		class="w-3 shrink-0 text-center font-mono text-[11px] leading-none {st === 'working'
																			? latticeSettings.data.workingStyle === 'dot'
																				? 'text-ink'
																				: 'animate-pulse text-ink'
																			: st === 'blocked'
																				? 'text-status-warn'
																				: st === 'error'
																					? 'text-status-err'
																					: st === 'done'
																						? 'text-status-ok'
																						: isPaneActive
																							? 'text-ink'
																							: 'text-ink-dim'}"
																	>
																		{statusSymbolFor(st)}
																	</span>
																{:else if st === 'working'}
																	{#if latticeSettings.data.workingStyle === 'dot'}
																		<span class="h-[7px] w-[7px] shrink-0 rounded-full bg-ink" aria-hidden="true"></span>
																	{:else if latticeSettings.data.workingStyle === 'spark'}
																		<span class="h-[7px] w-[7px] shrink-0 animate-ping rounded-full bg-ink" aria-hidden="true"></span>
																	{:else if latticeSettings.data.workingStyle === 'minimal'}
																		<span class="h-[7px] w-[7px] shrink-0 animate-pulse rounded-full bg-ink" aria-hidden="true"></span>
																	{:else}
																		<Loader2 class="h-3 w-3 shrink-0 animate-spin text-ink" />
																	{/if}
																{:else if st === 'blocked'}
																	<CircleDot class="h-2.5 w-2.5 shrink-0 text-status-warn" />
																{:else if st === 'error'}
																	<CircleDot class="h-2.5 w-2.5 shrink-0 text-status-err" />
																{:else if st === 'done'}
																	<CircleDot class="h-2.5 w-2.5 shrink-0 text-status-ok" />
																{:else if isPaneActive}
																	<span
																		class="h-[7px] w-[7px] shrink-0 rounded-full bg-ink {lattice.theme === 'dark'
																			? 'shadow-[0_0_8px_rgba(255,255,255,0.65)]'
																			: ''}"
																		aria-hidden="true"
																	></span>
																{:else}
																	<span
																		data-activity-dot
																		class="h-[7px] w-[7px] shrink-0 rounded-full border border-ink-dim/75"
																		aria-hidden="true"
																	></span>
																{/if}
																<span class="flex min-w-0 flex-col">
																	<span class="flex min-w-0 items-center gap-1">
																		<span
																			class="truncate text-[12.5px] tracking-[-0.01em] {isPaneActive
																				? 'font-medium text-ink'
																				: 'font-normal'}"
																		>
																			{agentLabel}
																		</span>
																		{#if latticeSettings.isPaneLocked(pane.id)}
																			<Lock class="h-2.5 w-2.5 shrink-0 text-ink-dim" aria-label="Locked" />
																		{/if}
																	</span>
																	{#if latticeSettings.data.sidebarRows === 'two'}
																		<span
																			data-sidebar-second-line
																			class="truncate font-mono text-[10px] text-ink-dim"
																		>
																			{pane.statusMessage || paneTarget}
																		</span>
																	{/if}
																</span>
															</span>

															<span class="flex shrink-0 items-center gap-1.5 group-hover/pane:hidden">
																{#if st !== 'idle'}
																	<span
																		class="font-mono text-[10px] {st === 'working'
																			? 'text-ink-muted'
																			: st === 'blocked'
																				? 'text-status-warn'
																				: st === 'error'
																					? 'text-status-err'
																					: 'text-status-ok'}"
																	>
																		{st}
																	</span>
																{/if}
																<HarnessIcon
																	harness={pane.harness}
																	class="h-3.5 w-3.5 shrink-0 {isPaneActive ? 'text-ink' : 'text-ink-muted'}"
																/>
															</span>
															<span
																class="hidden shrink-0 font-mono text-[10px] text-ink-muted group-hover/pane:inline"
															>
																{paneTarget}
															</span>
														</button>

														<button
															type="button"
															draggable={false}
															onpointerdown={(e) => e.stopPropagation()}
															onmousedown={(e) => e.stopPropagation()}
															ondragstart={(e) => e.preventDefault()}
															data-sidebar-action
															data-sidebar-pane-menu={pane.id}
															data-menu-toggle-id="sidebar-pane:{pane.id}"
															onclick={(e) => {
																e.stopPropagation();
																const toggleId = `sidebar-pane:${pane.id}`;
																if (lattice.contextMenu?.sourceId === toggleId) {
																	lattice.closeContextMenu();
																	return;
																}
																const rect = e.currentTarget.getBoundingClientRect();
																openPaneMenu(
																	new MouseEvent('contextmenu', {
																		clientX: rect.right + 4,
																		clientY: rect.top
																	}),
																	ws,
																	tab,
																	pane,
																	idx,
																	{ sourceId: toggleId }
																);
															}}
															class="flex h-5 w-5 shrink-0 items-center justify-center rounded-md text-ink-dim transition-opacity hover:bg-hover hover:text-ink sm:h-4 sm:w-4 sm:opacity-0 sm:group-hover/pane:opacity-100"
															aria-label="Manage {agentLabel}"
															title="Rename or manage pane"
														>
															<MoreHorizontal class="h-3 w-3" />
														</button>
													</div>
												{/each}
											</div>
										{/if}
									</div>
								{/each}
							</div>
						{/if}
					</div>
				{/each}
				{#if filteredWorkspaces.length === 0 && sidebarFilterQuery.trim()}
					<div class="px-2 py-3 text-center text-[11.5px] text-ink-dim">
						No workspaces match "{sidebarFilterQuery.trim()}"
					</div>
				{/if}
			</div>
		</section>

		<!-- AGENTS SUMMARY CARD (collapsible pill card matching Geist sidebar redesign) -->
		<section
			class="mt-auto flex flex-col rounded-xl border border-border-subtle bg-canvas/55"
			data-sidebar-agents-card
		>
			<div class="flex items-center justify-between gap-1.5 px-2.5 py-2">
				<button
					type="button"
					onclick={toggleAgentsExpanded}
					data-agents-card-toggle
					aria-expanded={agentsExpanded || newAgentOpen}
					class="flex min-w-0 flex-1 items-center gap-1.5 text-left"
					title={agentsExpanded ? 'Collapse agents tray' : 'Expand agents tray'}
				>
					{#if agentsExpanded}
						<ChevronDown class="h-3.5 w-3.5 shrink-0 text-ink-muted" data-agents-tray-chevron="open" />
					{:else}
						<ChevronRight class="h-3.5 w-3.5 shrink-0 text-ink-muted" data-agents-tray-chevron="closed" />
					{/if}
					<span class="text-[12.5px] font-medium text-ink">Agents</span>
					{#if workingOrderedAgentsCount > 0}
						<Loader2 class="h-3 w-3 shrink-0 animate-spin text-ink-muted" aria-hidden="true" />
					{/if}
					<span class="truncate font-mono text-[11px] text-ink-dim">{agentsSummaryText}</span>
				</button>
				<button
					type="button"
					onclick={() => {
						newAgentOpen = !newAgentOpen;
						if (newAgentOpen && !agentsExpanded) setAgentsExpanded(true);
					}}
					class="flex h-6 w-6 shrink-0 items-center justify-center rounded-md text-ink-muted transition-colors hover:bg-hover hover:text-ink"
					title="Spawn agent"
					aria-label="Spawn agent"
				>
					<Plus class="h-3.5 w-3.5" />
				</button>
			</div>

			{#if newAgentOpen}
				<form
					onsubmit={submitAgent}
					class="mx-2 mb-2 flex flex-col gap-1.5 rounded-lg border border-border-subtle bg-panel p-2"
				>
					<input
						type="text"
						bind:value={agentNameInput}
						placeholder={agentProgram === 'sh' ? 'shell' : agentProgram}
						aria-label="Agent tab name"
						class="h-7 rounded-md border border-border-subtle bg-canvas px-2 font-mono text-[11px] text-ink placeholder:text-ink-dim focus:border-border-strong focus:outline-none"
					/>
					<div class="grid grid-cols-3 gap-1">
						{#each HARNESS_PRESETS as preset (preset.program)}
							<button
								type="button"
								onclick={() => (agentProgram = preset.program)}
								class="rounded-md border py-1 text-[10.5px] font-medium transition-colors {agentProgram ===
								preset.program
									? 'border-border-strong bg-elevated text-ink'
									: 'border-border-subtle text-ink-muted hover:text-ink'}"
							>
								{preset.label}
							</button>
						{/each}
					</div>
					<button
						type="submit"
						class="rounded-md border border-border-strong bg-elevated px-2.5 py-1 text-[11px] font-medium text-ink hover:bg-hover"
					>
						Start {agentProgram}
					</button>
				</form>
			{/if}

			{#if agentsExpanded}
				<div
					class="flex max-h-56 flex-col gap-0.5 overflow-y-auto border-t border-border-subtle/70 p-1.5"
					data-agents-order={latticeSettings.data.agentOrder}
				>
					{#if orderedAgents.length === 0}
						<p class="px-2 py-2 text-[11px] text-ink-dim" data-agents-empty>
							No agents running
						</p>
					{:else}
						{#each orderedAgents as agent (agent.id)}
							{@const targetCode = lattice.getAgentTargetCode(agent)}
							{@const agentHost = hasMultipleHosts ? lattice.computerById(agent.computerId) : null}
							{@const isSeatOrOrch = agent.source === 'orchestrator' || agent.source === 'seat'}
							{@const isFocused = isSeatOrOrch
								? lattice.attachedSeatAgent?.id === agent.id
								: !lattice.traceModalOpen &&
									!lattice.attachedSeatAgent &&
									agent.workspaceId === lattice.activeWorkspace.id &&
									agent.tabId === lattice.activeTab.id &&
									agent.paneId === lattice.activePane.id}
							<button
								type="button"
								data-agent-row={agent.paneId}
								data-agent-source={agent.source}
								data-agent-state={agent.state}
								title={isSeatOrOrch
									? `${agent.name} (${agent.source}) · ${agent.model} · click to attach live TUI`
									: `${agent.state} · ${targetCode} · right-click to manage`}
								onclick={() => {
									if (lattice.traceModalOpen) lattice.closeTraceModal();
									lattice.focusAgent(agent);
									closeDrawerOnMobile();
								}}
								oncontextmenu={(e) => {
									openAgentMenu(e, agent);
								}}
								class="group flex items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-xs transition-colors {isFocused
									? 'bg-elevated text-ink'
									: 'text-ink-muted hover:bg-hover hover:text-ink'}"
							>
								<div class="flex min-w-0 items-center gap-1.5">
									{#if agent.state === 'working'}
										<Loader2 class="h-3 w-3 shrink-0 animate-spin text-ink" />
									{:else if agent.state === 'blocked'}
										<CircleDot class="h-3 w-3 shrink-0 text-status-warn" />
									{:else if agent.state === 'error'}
										<CircleDot class="h-3 w-3 shrink-0 text-status-err" />
									{:else if agent.state === 'done'}
										<CircleDot class="h-3 w-3 shrink-0 text-status-ok" />
									{:else if agent.state === 'active'}
										<CircleDot class="h-3 w-3 shrink-0 text-ink-muted" />
									{:else}
										<Circle class="h-2.5 w-2.5 shrink-0 text-ink-dim" />
									{/if}
									<span class="truncate text-[12px]">{agent.name}</span>
									{#if isSeatOrOrch}
										<span class="shrink-0 rounded border border-border-subtle bg-panel px-1 py-0 font-mono text-[9px] leading-tight text-ink-dim">
											{agent.source === 'orchestrator' ? 'orch' : 'seat'}
										</span>
									{/if}
									{#if agentHost && !agentHost.isLocal}
										<span class="hidden max-w-[60px] shrink-0 truncate font-mono text-[9px] text-ink-dim sm:inline">
											{agentHost.name || agentHost.label}
										</span>
									{/if}
								</div>

								<div class="flex shrink-0 items-center gap-1.5 group-hover:hidden">
									<span
										class="font-mono text-[10px] {agent.state === 'working'
											? 'text-ink-muted'
											: agent.state === 'blocked'
												? 'text-status-warn'
												: agent.state === 'error'
													? 'text-status-err'
													: agent.state === 'done'
														? 'text-status-ok'
														: 'text-ink-dim'}"
									>
										{agent.state}
									</span>
									<HarnessIcon harness={agent.harness} class="h-3 w-3 text-ink-dim" />
								</div>
								<span class="hidden shrink-0 font-mono text-[10px] text-ink group-hover:inline">
									{isSeatOrOrch ? 'attach' : targetCode}
								</span>
							</button>
						{/each}
					{/if}
				</div>
			{/if}
		</section>

		<!-- COMPUTERS (moved into Settings → PCs & devices by default to free sidebar space for Agents; optional toggle) -->
		{#if latticeSettings.data.showComputersInSidebar}
			<section class="flex flex-col gap-1.5" data-sidebar-computers>
				<div class="flex items-center justify-between px-1.5">
					<h2 class="text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
						Computers
					</h2>
					<button
						type="button"
						onclick={() => lattice.openSettings('environments')}
						class="flex h-5 w-5 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
						title="Manage computers in Settings"
						aria-label="Manage computers in Settings"
					>
						<Plus class="h-3.5 w-3.5" />
					</button>
				</div>

				<div class="flex flex-col gap-0.5">
					{#each lattice.computers as comp (comp.id)}
						{@const isCurrent = comp.id === lattice.activeComputer.id}
						{@const hoverLabel = lattice.computerHoverLabel(comp)}
						{@const tooltip = comp.lastError
							? `${lattice.computerTooltip(comp)} · ${comp.lastError}`
							: comp.latencyMs != null
								? `${lattice.computerTooltip(comp)} · ${comp.latencyMs}ms`
								: lattice.computerTooltip(comp)}
						{@const st = comp.status ?? 'connected'}
						<div
							role="presentation"
							oncontextmenu={(e) => openComputerMenu(e, comp)}
							data-computer-status={st}
							class="group flex items-center justify-between gap-1 rounded px-2 py-1.5 text-xs transition-colors {isCurrent
								? 'bg-elevated text-ink'
								: 'text-ink-muted hover:bg-hover hover:text-ink'} {st === 'offline' ? 'text-ink-dim' : ''}"
						>
							<button
								type="button"
								title={tooltip}
								data-computer-row={comp.id}
								onclick={() => lattice.openMachineModal(comp.id)}
								class="flex min-w-0 flex-1 items-center justify-between gap-2 text-left"
							>
								<div class="flex min-w-0 items-center gap-2">
									{#if st === 'offline'}
										<span
											data-activity-dot
											class="h-2 w-2 shrink-0 rounded-full border border-ink-dim"
											aria-label="Status: offline"
										></span>
									{:else if st === 'reconnecting' || st === 'degraded'}
										<span
											data-activity-dot
											class="h-2 w-2 shrink-0 animate-pulse rounded-full border border-ink-muted"
											aria-label="Status: {st}"
										></span>
									{/if}
									{#if comp.isLocal}
										<Laptop class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
									{:else}
										<Server class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
									{/if}
									<span class="truncate font-medium">{comp.label}</span>
								</div>
								<span
									data-computer-hover-label
									class="shrink-0 font-mono text-[10px] text-ink-dim transition-opacity {st !== 'connected'
										? 'opacity-90'
										: comp.isLocal
											? 'opacity-0 group-hover:opacity-100'
											: 'opacity-80 group-hover:opacity-100'}"
								>
									{st === 'offline' ? 'offline' : st === 'reconnecting' ? 'reconnecting' : hoverLabel}
								</span>
							</button>
							{#if !comp.isLocal && st !== 'connected'}
								<button
									type="button"
									onclick={(e) => {
										e.stopPropagation();
										void lattice.reconnectMachine(comp.id);
									}}
									data-computer-retry={comp.id}
									class="flex h-4 w-4 shrink-0 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
									title="Reconnect {comp.label} now"
									aria-label="Reconnect {comp.label} now"
								>
									<RefreshCw class="h-3 w-3" />
								</button>
							{/if}
						</div>
					{/each}
				</div>
			</section>
		{/if}
	</div>

	<!-- Calm Monochrome Left-Nav Disconnection Indicator (only visible when a computer is disconnected / reconnecting) -->
	{#if disconnectedComputers.length > 0}
		<div
			class="flex flex-col gap-1 border-t border-border-subtle bg-panel/90 px-2.5 py-1.5"
			data-sidebar-disconnect-strip
		>
			{#each disconnectedComputers as comp (comp.id)}
				{@const st = comp.status ?? 'offline'}
				{@const hiddenWs = lattice.isComputerWorkspacesHidden(comp.id)}
				<div
					class="flex items-center justify-between gap-1.5 rounded px-1.5 py-1 text-[11px] text-ink-muted hover:bg-hover/60"
					data-sidebar-disconnect-item={comp.id}
					data-workspaces-hidden={hiddenWs ? 'true' : undefined}
				>
					<button
						type="button"
						onclick={() => lattice.openSettings('environments')}
						class="flex min-w-0 flex-1 items-center gap-2 text-left"
						title="{comp.label} is {st}{hiddenWs ? ' · workspaces hidden after 10m (will restore on reconnect)' : ''}{comp.lastError ? ` · ${comp.lastError}` : ''} — click to manage"
					>
						{#if st === 'reconnecting'}
							<Loader2 class="h-3 w-3 shrink-0 animate-spin text-ink-dim" />
						{:else}
							<span
								data-activity-dot
								class="h-2 w-2 shrink-0 rounded-full border border-ink-muted"
								aria-hidden="true"
							></span>
						{/if}
						<span class="truncate font-medium text-ink-muted">{comp.label}</span>
						<span class="shrink-0 font-mono text-[10px] text-ink-dim">
							{hiddenWs ? 'hidden' : st === 'reconnecting' ? 'reconnecting' : 'offline'}
						</span>
					</button>
					{#if !comp.isLocal}
						<button
							type="button"
							onclick={() => void lattice.reconnectMachine(comp.id)}
							class="flex h-5 w-5 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
							title="Reconnect {comp.label}"
							aria-label="Reconnect {comp.label}"
						>
							<RefreshCw class="h-3 w-3" />
						</button>
					{/if}
				</div>
			{/each}
		</div>
	{/if}

	<!-- Clean Geist Bottom-Left Utility Bar (Settings, Usage metrics, Global Trace toggle, Loop watches, Theme toggle; Info/Updates "i" + ⌘K Palette on right) -->
	<div class="relative flex h-10 shrink-0 items-center justify-between border-t border-border-subtle/80 px-2.5">
		<div class="flex items-center gap-0.5">
			<button
				type="button"
				onclick={() => {
					metricsOpen = false;
					infoOpen = false;
					lattice.openSettings();
				}}
				data-settings-btn
				class="flex h-7 w-7 items-center justify-center rounded-md transition-colors {lattice.settingsModalOpen
					? 'bg-elevated text-ink'
					: 'text-ink-dim hover:bg-hover hover:text-ink'}"
				aria-label="Settings"
				title="Settings (Ctrl+Shift+,)"
			>
				<Settings class="h-3.5 w-3.5" />
			</button>

			{#if latticeSettings.data.showUsage !== 'off'}
				<button
					type="button"
					onpointerenter={() => lattice.ensureUsageWarm()}
					onfocus={() => lattice.ensureUsageWarm()}
					onclick={() => {
						infoOpen = false;
						metricsOpen = !metricsOpen;
					}}
					data-usage-metrics-btn
					aria-expanded={metricsOpen}
					class="flex h-7 w-7 items-center justify-center rounded-md transition-colors {metricsOpen
						? 'bg-elevated text-ink'
						: 'text-ink-dim hover:bg-hover hover:text-ink'}"
					aria-label="Usage Metrics"
					title="Usage Metrics"
				>
					<BarChart3 class="h-3.5 w-3.5" />
				</button>
			{/if}

			<button
				type="button"
				onclick={() => {
					metricsOpen = false;
					infoOpen = false;
					lattice.toggleTraceView();
				}}
				data-trace-viewer-btn
				aria-pressed={lattice.traceModalOpen}
				class="flex h-7 w-7 items-center justify-center rounded-md transition-colors {lattice.traceModalOpen
					? 'bg-elevated text-ink ring-1 ring-inset ring-border-strong'
					: 'text-ink-dim hover:bg-hover hover:text-ink'}"
				aria-label={lattice.traceModalOpen ? 'Back to terminals' : 'Trace Search & Viewer'}
				title={lattice.traceModalOpen ? 'Back to terminals (click to return)' : 'Trace Search & Viewer'}
			>
				<Activity class="h-3.5 w-3.5" />
			</button>

			<button
				type="button"
				onclick={() => {
					metricsOpen = false;
					infoOpen = false;
					void lattice.openWatchModal(lattice.activePane?.id || null);
				}}
				data-watch-modal-btn
				class="relative flex h-7 w-7 items-center justify-center rounded-md text-ink-dim transition-colors hover:bg-hover hover:text-ink"
				aria-label="Timed watches and loops"
				title="Timed watches & loops ({lattice.watches.filter((w) => w.status === 'running').length} active)"
			>
				<Repeat class="h-3.5 w-3.5" />
				{#if lattice.watches.some((w) => w.status === 'running')}
					<span
						class="absolute right-1 top-1 h-1.5 w-1.5 rounded-full {lattice.watchesGlobalEnabled ? 'bg-ink' : 'border border-ink-dim'}"
					></span>
				{/if}
			</button>

			<button
				type="button"
				onclick={() => lattice.toggleTheme()}
				data-theme-toggle
				class="flex h-7 w-7 items-center justify-center rounded-md text-ink-dim transition-colors hover:bg-hover hover:text-ink"
				aria-label={lattice.theme === 'dark' ? 'Switch to light mode' : 'Switch to dark mode'}
				title={lattice.theme === 'dark' ? 'Switch to light mode' : 'Switch to dark mode'}
			>
				{#if lattice.theme === 'dark'}
					<Sun class="h-3.5 w-3.5" />
				{:else}
					<Moon class="h-3.5 w-3.5" />
				{/if}
			</button>
		</div>

		<div class="flex items-center gap-1">
			<button
				type="button"
				onclick={() => {
					metricsOpen = false;
					infoOpen = !infoOpen;
				}}
				data-info-updates-btn
				aria-expanded={infoOpen}
				class="relative flex h-7 w-7 items-center justify-center rounded-md transition-colors {infoOpen
					? 'bg-elevated text-ink ring-1 ring-inset ring-border-strong'
					: 'text-ink-dim hover:bg-hover hover:text-ink'}"
				aria-label="Updates and info"
				title={updatesStore.hasUpdate
					? 'Lattice update available — click to view & update'
					: 'Updates & version info'}
			>
				<Info class="h-3.5 w-3.5" />
				{#if updatesStore.hasAttention}
					<span
						data-info-unread-dot
						class="absolute right-1 top-1 h-1.5 w-1.5 rounded-full bg-ink"
						aria-hidden="true"
					></span>
				{/if}
			</button>

			<button
				type="button"
				onclick={() => {
					metricsOpen = false;
					infoOpen = false;
					lattice.paletteOpen = true;
				}}
				data-command-palette-btn
				class="flex h-6 items-center justify-center rounded-md border border-border-subtle bg-canvas/80 px-1.5 font-mono text-[11px] font-medium text-ink-muted transition-colors hover:border-border-strong hover:text-ink"
				aria-label="Command palette"
				title="Command palette (Ctrl+K)"
			>
				⌘K
			</button>
		</div>

		<UsageMetricsPopover open={metricsOpen} onClose={() => (metricsOpen = false)} />
		<InfoUpdatesPopover open={infoOpen} onClose={() => (infoOpen = false)} />
	</div>
</aside>
