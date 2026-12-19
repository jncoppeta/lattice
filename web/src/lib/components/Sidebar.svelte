<script lang="ts">
	import {
		BarChart3,
		ChevronDown,
		ChevronRight,
		Circle,
		CircleDot,
		Columns2,
		Command,
		Copy,
		Eraser,
		Folder,
		Laptop,
		Link2,
		Loader2,
		Moon,
		MoreHorizontal,
		Network,
		Plus,
		RefreshCw,
		Repeat,
		Rows2,
		Server,
		Settings,
		Sun,
		User,
		Users,
		X
	} from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import UsageMetricsPopover from '$lib/components/UsageMetricsPopover.svelte';
	import {
		openAgentMenu,
		openComputerMenu,
		openPaneMenu,
		openTabMenu,
		openWorkspaceMenu
	} from '$lib/components/menus';
	import { HARNESS_PRESETS, lattice } from '$lib/state/lattice.svelte';

	let newWorkspaceOpen = $state(false);
	let newWorkspaceName = $state('');
	let newWorkspaceComputerId = $state('local');

	let connectedHosts = $derived(lattice.connectedComputers);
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

	let settingsOpen = $state(false);
	let metricsOpen = $state(false);
	let dropWorkspaceId = $state<string | null>(null);

	let expandedWorkspaces = $state<Record<string, boolean>>({});
	let collapsedTabs = $state<Record<string, boolean>>({});

	function toggleWorkspaceExpand(id: string) {
		const current = expandedWorkspaces[id] ?? id === lattice.activeWorkspace.id;
		expandedWorkspaces[id] = !current;
	}

	function toggleTabExpand(tabId: string) {
		collapsedTabs[tabId] = !collapsedTabs[tabId];
	}

	function closeDrawerOnMobile() {
		if (lattice.isMobile) lattice.sidebarOpen = false;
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

	function runSetting(fn: () => void) {
		settingsOpen = false;
		fn();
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
				class="h-[24px] w-auto shrink-0 select-none"
				data-brand-lockup
			/>
		</div>

		<div class="flex shrink-0 items-center gap-1">
			<button
				type="button"
				onclick={() => void lattice.openDevicesModal()}
				data-viewers-btn
				class="flex h-7 shrink-0 items-center gap-1 rounded px-1.5 text-[11px] text-ink-muted transition-colors hover:bg-hover hover:text-ink"
				title="Active viewers & enrolled devices ({lattice.viewers.length} online)"
				aria-label="Active viewers and enrolled devices"
			>
				{#if lattice.viewers.length > 0}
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
					{#if lattice.viewers.length > 1}
						<span class="shrink-0 font-mono text-[10px] text-ink-muted"
							>{lattice.viewers.length}</span
						>
					{/if}
				{:else}
					<Users class="h-3.5 w-3.5 shrink-0" />
				{/if}
			</button>
		</div>
	</div>

	<div class="flex flex-1 flex-col gap-5 overflow-y-auto px-2.5 pt-2.5 pb-3">
		<!-- WORKSPACES -> TABS (with viewer person icons) -> AGENTS/PANES -->
		<section class="flex flex-col gap-1.5">
			<div class="flex items-center justify-between px-1.5">
				<h2 class="text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
					Workspaces
				</h2>
				<button
					type="button"
					onclick={openNewWorkspaceForm}
					data-new-workspace-toggle
					class="flex h-5 w-5 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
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
					class="flex flex-col gap-1.5 rounded border border-border-subtle bg-canvas/80 p-1.5"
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
										class="flex min-w-0 max-w-full items-center gap-1 rounded border px-1.5 py-0.5 text-[10.5px] transition-colors {selected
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
							class="h-7 min-w-0 flex-1 rounded border border-border-strong bg-canvas px-2 text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
						/>
						<button
							type="submit"
							data-new-workspace-submit
							class="h-7 rounded border border-border-strong bg-elevated px-2 text-[11px] font-medium text-ink hover:bg-hover"
						>
							Add
						</button>
					</div>
				</form>
			{/if}

			<div class="flex flex-col gap-1">
				{#each lattice.workspaces as ws, wsIdx (ws.id)}
					{@const isWsActive = ws.id === lattice.activeWorkspace.id}
					{@const isExpanded = expandedWorkspaces[ws.id] ?? isWsActive}
					{@const wsHost = lattice.computerById(ws.computerId)}
					<div
						class="flex flex-col rounded transition-colors {dropWorkspaceId === ws.id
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
							title="{wsHost && showHostPicker ? `${wsHost.label} · ` : ''}{ws.code} · right-click to manage, drop pane here to move"
							oncontextmenu={(e) => openWorkspaceMenu(e, ws, wsIdx)}
							class="group flex items-center gap-1 rounded px-1.5 py-1 text-xs transition-colors {isWsActive
								? 'bg-elevated text-ink'
								: 'text-ink-muted hover:bg-hover hover:text-ink'}"
						>
							<button
								type="button"
								onclick={() => toggleWorkspaceExpand(ws.id)}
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
								onclick={() => {
									lattice.selectWorkspace(ws.id);
									expandedWorkspaces[ws.id] = true;
								}}
								class="flex min-w-0 flex-1 items-center gap-1.5 text-left"
							>
								<Folder class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
								<span class="truncate font-medium">{ws.name}</span>
								{#if showHostPicker && wsHost}
									<span
										data-workspace-host-badge={ws.computerId}
										class="group/host relative ml-auto inline-flex h-4 w-4 shrink-0 items-center justify-center rounded text-ink-dim transition-colors hover:text-ink"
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
											class="pointer-events-none absolute right-0 bottom-full z-40 mb-1.5 whitespace-nowrap rounded border border-border-strong bg-elevated px-1.5 py-0.5 font-mono text-[10px] text-ink opacity-0 shadow-lg transition-opacity duration-100 group-hover/host:opacity-100"
										>
											{wsHost.label}
										</span>
									</span>
								{/if}
							</button>

							<button
								type="button"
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
								class="flex h-5 w-5 shrink-0 items-center justify-center rounded text-ink-dim transition-opacity hover:bg-hover hover:text-ink sm:h-4 sm:w-4 sm:opacity-0 sm:group-hover:opacity-100"
								title="Rename or manage workspace"
								aria-label="Manage workspace {ws.name}"
							>
								<MoreHorizontal class="h-3 w-3" />
							</button>

							<button
								type="button"
								onclick={(e) => {
									e.stopPropagation();
									expandedWorkspaces[ws.id] = true;
									void lattice.createTab('shell', 'shell', 'sh', ws.id);
								}}
								data-ws-new-tab={ws.id}
								class="flex h-5 w-5 shrink-0 items-center justify-center rounded text-ink-dim transition-opacity hover:bg-hover hover:text-ink sm:h-4 sm:w-4 sm:opacity-0 sm:group-hover:opacity-100 {isWsActive
									? 'sm:opacity-70'
									: ''}"
								title="New shell tab in {ws.name}"
								aria-label="New shell tab in {ws.name}"
							>
								<Plus class="h-3 w-3" />
							</button>
						</div>

						{#if isExpanded}
							<div class="ml-3 mt-0.5 flex flex-col gap-0.5 border-l border-border-subtle/70 pl-1.5">
								{#each ws.tabs as tab, tabIdx (tab.id)}
									{@const isTabActive = isWsActive && tab.id === ws.activeTabId}
									{@const tabTarget = `${ws.code}:${tab.code}`}
									{@const tabViewers = lattice.viewersForTab(ws.id, tab.id, true)}
									{@const isTabExpanded = !(collapsedTabs[tab.id] ?? false)}
									<div class="flex flex-col" data-sidebar-tab-group={tab.id}>
										<!-- Tab row with colored user presence icons & split-pane '+' button -->
										<div
											role="presentation"
											draggable="true"
											ondragstart={(e) => handleSidebarTabDragStart(e, ws.computerId, ws.id, tab.id, tabTarget)}
											ondragend={() => {
												lattice.draggingItem = null;
											}}
											oncontextmenu={(e) => openTabMenu(e, ws, tab, tabIdx)}
											data-sidebar-tab={tab.id}
											class="group/tab flex items-center justify-between gap-1 rounded px-1.5 py-1 text-xs transition-colors {isTabActive
												? 'bg-elevated/90 text-ink'
												: 'text-ink-muted hover:bg-hover hover:text-ink'}"
										>
											<div class="flex min-w-0 flex-1 items-center gap-1">
												<button
													type="button"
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
													onclick={() => {
														lattice.selectTab(ws.id, tab.id);
														closeDrawerOnMobile();
													}}
													class="flex min-w-0 flex-1 items-center gap-1.5 text-left"
												>
													{#if tab.panes[0]}
														<HarnessIcon
															harness={tab.panes[0].harness}
															class="h-3 w-3 shrink-0 text-ink-dim"
														/>
													{/if}
													<span class="truncate text-[11px] font-medium">
														{tab.panes.length === 1 &&
														/^(shell|sh|terminal)$/i.test(tab.title.trim()) &&
														(tab.panes[0]?.name || tab.panes[0]?.harness !== 'terminal')
															? tab.panes[0].name || tab.panes[0].model
															: tab.title}
													</span>
												</button>
											</div>

											<div class="flex shrink-0 items-center gap-1">
												<!-- Colored person icons for every user currently viewing this tab -->
												{#if tabViewers.length > 0}
													<span class="flex items-center gap-0.5" data-tab-viewers={tab.id}>
														{#each tabViewers as viewer (viewer.sessionId)}
															{@const isSelf = viewer.sessionId === lattice.selfPresence?.sessionId}
															<button
																type="button"
																onclick={(e) => {
																	e.stopPropagation();
																	lattice.jumpToViewer(viewer);
																	closeDrawerOnMobile();
																}}
																data-tab-viewer={viewer.sessionId}
																data-viewer-color={viewer.color}
																title="{viewer.name}{isSelf ? ' (you)' : ''} · {viewer.deviceLabel} · click to view"
																aria-label="{viewer.name} viewing {tab.title}"
																class="flex h-4 w-4 items-center justify-center rounded-full border transition-transform hover:scale-110"
																style="color: {viewer.color}; border-color: {viewer.color}70; background-color: {viewer.color}1a;"
															>
																<User class="h-2.5 w-2.5" />
															</button>
														{/each}
													</span>
												{/if}

												{#if tab.panes.length > 1}
													<span class="font-mono text-[10px] text-ink-dim">{tab.panes.length}</span>
												{/if}

												<button
													type="button"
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
													class="flex h-5 w-5 shrink-0 items-center justify-center rounded text-ink-dim transition-opacity hover:bg-hover hover:text-ink sm:h-4 sm:w-4 sm:opacity-0 sm:group-hover/tab:opacity-100"
													title="Rename or manage tab"
													aria-label="Manage tab {tab.title}"
												>
													<MoreHorizontal class="h-3 w-3" />
												</button>

												<button
													type="button"
													onclick={(e) => {
														e.stopPropagation();
														lattice.selectTab(ws.id, tab.id);
														void lattice.addPane('split-h', 'shell', 'sh');
														closeDrawerOnMobile();
													}}
													data-tab-add-shell={tab.id}
													class="flex h-5 w-5 shrink-0 items-center justify-center rounded text-ink-dim transition-colors hover:bg-hover hover:text-ink active:bg-hover active:text-ink sm:h-4 sm:w-4"
													title="Split new shell pane inside {tab.title}"
													aria-label="Split new shell pane inside {tab.title}"
												>
													<Plus class="h-3 w-3 sm:h-2.5 sm:w-2.5" />
												</button>
											</div>
										</div>

										<!-- Nested agents/panes inside this tab -->
										{#if isTabExpanded}
											<div
												class="ml-3 mt-0.5 flex flex-col gap-0.5 border-l border-border-subtle/50 pl-1.5"
												data-tab-agents={tab.id}
											>
												{#each tab.panes as pane, idx (pane.id)}
													{@const isPaneActive = isTabActive && pane.id === tab.activePaneId}
													{@const paneTarget = `${ws.code}:${tab.code}:${pane.code}`}
													{@const st = paneStateOf(pane.status)}
													{@const agentLabel = pane.name
														? pane.name
														: tab.panes.length > 1
															? `${pane.model === 'Terminal' ? 'shell' : pane.model} ${idx + 1}`
															: pane.model === 'Terminal'
																? 'shell'
																: pane.model}
													<div
														role="group"
														draggable="true"
														ondragstart={(e) =>
															handleSidebarPaneDragStart(e, ws.computerId, ws.id, tab.id, pane.id, paneTarget)}
														ondragend={() => {
															lattice.draggingItem = null;
														}}
														oncontextmenu={(e) => openPaneMenu(e, ws, tab, pane, idx)}
														data-sidebar-pane={pane.id}
														data-pane-state={st}
														class="group/pane flex items-center justify-between gap-1 rounded px-1.5 py-0.5 text-[11px] transition-colors {isPaneActive
															? 'bg-elevated/80 text-ink'
															: 'text-ink-dim hover:bg-hover hover:text-ink'}"
													>
														<button
															type="button"
															title="{paneTarget} · {st} · drag to move, right-click to manage"
															onclick={() => {
																lattice.focusPane(ws.id, tab.id, pane.id);
																closeDrawerOnMobile();
															}}
															class="flex min-w-0 flex-1 items-center justify-between gap-1.5 text-left"
														>
															<span class="flex min-w-0 items-center gap-1.5">
																{#if st === 'working'}
																	<Loader2 class="h-2.5 w-2.5 shrink-0 animate-spin text-ink" />
																{:else if st === 'blocked'}
																	<CircleDot class="h-2.5 w-2.5 shrink-0 text-amber-400" />
																{:else if st === 'error'}
																	<CircleDot class="h-2.5 w-2.5 shrink-0 text-red-400" />
																{:else if st === 'done'}
																	<CircleDot class="h-2.5 w-2.5 shrink-0 text-emerald-400" />
																{:else}
																	<Circle class="h-2 w-2 shrink-0 text-ink-dim/70" />
																{/if}
																<span class="truncate font-mono text-[10.5px]">{agentLabel}</span>
															</span>

															<span class="flex shrink-0 items-center gap-1 group-hover/pane:hidden">
																{#if st !== 'idle'}
																	<span
																		class="font-mono text-[9.5px] {st === 'working'
																			? 'text-ink-muted'
																			: st === 'blocked'
																				? 'text-amber-300'
																				: st === 'error'
																					? 'text-red-400'
																					: 'text-emerald-400'}"
																	>
																		{st}
																	</span>
																{/if}
																<HarnessIcon harness={pane.harness} class="h-2.5 w-2.5 text-ink-dim" />
															</span>
															<span
																class="hidden shrink-0 font-mono text-[9.5px] text-ink-muted group-hover/pane:inline"
															>
																{paneTarget}
															</span>
														</button>

														<button
															type="button"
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
															class="flex h-5 w-5 shrink-0 items-center justify-center rounded text-ink-dim transition-opacity hover:bg-hover hover:text-ink sm:h-4 sm:w-4 sm:opacity-0 sm:group-hover/pane:opacity-100"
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
			</div>
		</section>

		<!-- AGENTS -->
		<section class="flex flex-col gap-1.5">
			<div class="flex items-center justify-between px-1.5">
				<div class="flex items-center gap-1.5">
					<h2 class="text-[10px] font-semibold tracking-wider text-ink-dim uppercase">Agents</h2>
					{#if lattice.workingAgentsCount > 0}
						<span class="font-mono text-[10px] text-ink-muted">
							{lattice.workingAgentsCount}
						</span>
					{/if}
				</div>
				<button
					type="button"
					onclick={() => (newAgentOpen = !newAgentOpen)}
					class="flex h-5 w-5 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
					title="Spawn agent"
					aria-label="Spawn agent"
				>
					<Plus class="h-3.5 w-3.5" />
				</button>
			</div>

			{#if newAgentOpen}
				<form
					onsubmit={submitAgent}
					class="flex flex-col gap-1.5 rounded border border-border-subtle bg-canvas p-2"
				>
					<input
						type="text"
						bind:value={agentNameInput}
						placeholder={agentProgram === 'sh' ? 'shell' : agentProgram}
						aria-label="Agent tab name"
						class="h-7 rounded border border-border-subtle bg-panel px-2 font-mono text-[11px] text-ink placeholder:text-ink-dim focus:border-border-strong focus:outline-none"
					/>
					<div class="grid grid-cols-3 gap-1">
						{#each HARNESS_PRESETS as preset (preset.program)}
							<button
								type="button"
								onclick={() => (agentProgram = preset.program)}
								class="rounded border py-1 text-[10px] font-medium transition-colors {agentProgram ===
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
						class="rounded border border-border-strong bg-elevated px-2.5 py-1 text-[10px] font-medium text-ink hover:bg-hover"
					>
						Start {agentProgram}
					</button>
				</form>
			{/if}

			<div class="flex flex-col gap-0.5">
				{#each lattice.agents as agent (agent.id)}
					{@const targetCode = lattice.getAgentTargetCode(agent)}
					{@const isFocused =
						agent.workspaceId === lattice.activeWorkspace.id &&
						agent.tabId === lattice.activeTab.id &&
						agent.paneId === lattice.activePane.id}
					<button
						type="button"
						data-agent-row={agent.paneId}
						data-agent-state={agent.state}
						title="{agent.state} · {targetCode} · right-click to manage"
						onclick={() => {
							lattice.focusAgent(agent);
							closeDrawerOnMobile();
						}}
						oncontextmenu={(e) => openAgentMenu(e, agent)}
						class="group flex items-center justify-between gap-2 rounded px-2 py-1.5 text-left text-xs transition-colors {isFocused
							? 'bg-elevated text-ink'
							: 'text-ink-muted hover:bg-hover hover:text-ink'}"
					>
						<div class="flex min-w-0 items-center gap-2">
							{#if agent.state === 'working'}
								<Loader2 class="h-3 w-3 shrink-0 animate-spin text-ink" />
							{:else if agent.state === 'blocked'}
								<CircleDot class="h-3 w-3 shrink-0 text-amber-400" />
							{:else if agent.state === 'error'}
								<CircleDot class="h-3 w-3 shrink-0 text-red-400" />
							{:else if agent.state === 'done'}
								<CircleDot class="h-3 w-3 shrink-0 text-emerald-400" />
							{:else if agent.state === 'active'}
								<CircleDot class="h-3 w-3 shrink-0 text-ink-muted" />
							{:else}
								<Circle class="h-3 w-3 shrink-0 text-ink-dim" />
							{/if}
							<span class="truncate font-mono text-[11px]">{agent.name}</span>
						</div>

						<div class="flex shrink-0 items-center gap-1.5 group-hover:hidden">
							<span
								class="font-mono text-[10px] {agent.state === 'working'
									? 'text-ink-muted'
									: agent.state === 'blocked'
										? 'text-amber-300'
										: agent.state === 'error'
											? 'text-red-400'
											: agent.state === 'done'
												? 'text-emerald-400'
												: 'text-ink-dim'}"
							>
								{agent.state}
							</span>
							<HarnessIcon harness={agent.harness} class="h-3 w-3 text-ink-dim" />
						</div>
						<span class="hidden shrink-0 font-mono text-[10px] text-ink group-hover:inline">
							{targetCode}
						</span>
					</button>
				{/each}
			</div>
		</section>

		<!-- COMPUTERS -->
		<section class="flex flex-col gap-1.5">
			<div class="flex items-center justify-between px-1.5">
				<h2 class="text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
					Computers
				</h2>
				<button
					type="button"
					onclick={() => (lattice.addComputerOpen = true)}
					class="flex h-5 w-5 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
					title="Add computer"
					aria-label="Add computer"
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
							: 'text-ink-muted hover:bg-hover hover:text-ink'}"
					>
						<button
							type="button"
							title={tooltip}
							data-computer-row={comp.id}
							onclick={() => lattice.openMachineModal(comp.id)}
							class="flex min-w-0 flex-1 items-center justify-between gap-2 text-left"
						>
							<div class="flex min-w-0 items-center gap-2">
								<span
									class="h-1.5 w-1.5 shrink-0 rounded-full {st === 'connected'
										? 'bg-emerald-400'
										: st === 'reconnecting'
											? 'animate-pulse bg-amber-400'
											: st === 'degraded'
												? 'bg-yellow-400'
												: 'bg-red-400'}"
									aria-label="Status: {st}"
								></span>
								{#if comp.isLocal}
									<Laptop class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
								{:else}
									<Server class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
								{/if}
								<span class="truncate font-medium">{comp.label}</span>
							</div>
							<span
								data-computer-hover-label
								class="shrink-0 font-mono text-[10px] transition-opacity {st === 'offline'
									? lattice.theme === 'light'
										? 'text-red-600 opacity-90'
										: 'text-red-400 opacity-90'
									: st === 'reconnecting'
										? lattice.theme === 'light'
											? 'text-amber-600 opacity-90'
											: 'text-amber-300 opacity-90'
										: comp.isLocal
											? 'text-ink-dim opacity-0 group-hover:opacity-100'
											: 'text-ink-dim opacity-80 group-hover:opacity-100'}"
							>
								{st === 'offline' ? 'offline' : st === 'reconnecting' ? 'reconnecting' : hoverLabel}
							</span>
						</button>
						{#if !comp.isLocal && (st === 'offline' || st === 'reconnecting' || st === 'degraded')}
							<button
								type="button"
								onclick={(e) => {
									e.stopPropagation();
									void lattice.reconnectMachine(comp.id);
								}}
								data-computer-retry={comp.id}
								class="flex h-4 w-4 shrink-0 items-center justify-center rounded hover:bg-hover {lattice.theme === 'light'
									? 'text-amber-600 hover:text-amber-700'
									: 'text-amber-300 hover:text-amber-200'}"
								title="Reconnect {comp.label} now"
								aria-label="Reconnect {comp.label} now"
							>
								<RefreshCw class="h-3 w-3" />
							</button>
						{/if}
						{#if !comp.isLocal}
							<button
								type="button"
								onclick={(e) => {
									e.stopPropagation();
									void lattice.removeComputer(comp.id);
								}}
								class="flex h-4 w-4 shrink-0 items-center justify-center rounded text-ink-dim opacity-0 transition-opacity hover:text-ink group-hover:opacity-100"
								title="Remove {comp.label}"
								aria-label="Remove {comp.label}"
							>
								<X class="h-3 w-3" />
							</button>
						{/if}
					</div>
				{/each}
			</div>
		</section>
	</div>

	<!-- Bottom-left utility bar (Settings, Metrics, Computers, Devices, Command Palette) -->
	<div class="relative flex h-9 shrink-0 items-center justify-between border-t border-border-subtle px-2">
		<div class="flex items-center gap-1">
			<button
				type="button"
				onclick={() => {
					settingsOpen = !settingsOpen;
					metricsOpen = false;
				}}
				class="flex h-7 w-7 items-center justify-center rounded transition-colors {settingsOpen
					? 'bg-elevated text-ink'
					: 'text-ink-dim hover:bg-hover hover:text-ink'}"
				aria-label="Settings"
				title="Settings"
			>
				<Settings class="h-3.5 w-3.5" />
			</button>

			<button
				type="button"
				onpointerenter={() => lattice.ensureUsageWarm()}
				onfocus={() => lattice.ensureUsageWarm()}
				onclick={() => {
					metricsOpen = !metricsOpen;
					settingsOpen = false;
				}}
				data-usage-metrics-btn
				aria-expanded={metricsOpen}
				class="flex h-7 w-7 items-center justify-center rounded transition-colors {metricsOpen
					? 'bg-elevated text-ink'
					: 'text-ink-dim hover:bg-hover hover:text-ink'}"
				aria-label="Usage Metrics"
				title="Usage Metrics"
			>
				<BarChart3 class="h-3.5 w-3.5" />
			</button>

			<button
				type="button"
				onclick={() => {
					settingsOpen = false;
					metricsOpen = false;
					lattice.addComputerOpen = true;
				}}
				class="flex h-7 w-7 items-center justify-center rounded text-ink-dim transition-colors hover:bg-hover hover:text-ink"
				aria-label="Add computer"
				title="Add computer"
			>
				<Link2 class="h-3.5 w-3.5" />
			</button>

			<button
				type="button"
				onclick={() => {
					settingsOpen = false;
					metricsOpen = false;
					void lattice.openWatchModal(lattice.activePane?.id || null);
				}}
				data-watch-modal-btn
				class="relative flex h-7 w-7 items-center justify-center rounded text-ink-dim transition-colors hover:bg-hover hover:text-ink"
				aria-label="Timed watches and loops"
				title="Timed watches & loops ({lattice.watches.filter((w) => w.status === 'running').length} active)"
			>
				<Repeat class="h-3.5 w-3.5" />
				{#if lattice.watches.some((w) => w.status === 'running')}
					<span
						class="absolute right-1 top-1 h-1.5 w-1.5 rounded-full {lattice.watchesGlobalEnabled ? 'bg-emerald-500' : 'bg-ink-dim'}"
					></span>
				{/if}
			</button>

			<button
				type="button"
				onclick={() => {
					settingsOpen = false;
					metricsOpen = false;
					void lattice.openDevicesModal();
				}}
				class="flex h-7 w-7 items-center justify-center rounded text-ink-dim transition-colors hover:bg-hover hover:text-ink"
				aria-label="Viewers and enrolled devices"
				title="Viewers & enrolled devices"
			>
				<Users class="h-3.5 w-3.5" />
			</button>

			<button
				type="button"
				onclick={() => lattice.toggleTheme()}
				data-theme-toggle
				class="flex h-7 w-7 items-center justify-center rounded text-ink-dim transition-colors hover:bg-hover hover:text-ink"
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

		<button
			type="button"
			onclick={() => (lattice.paletteOpen = true)}
			class="flex h-7 w-7 items-center justify-center rounded text-ink-dim transition-colors hover:bg-hover hover:text-ink"
			aria-label="Command palette"
			title="Command palette (Ctrl+K)"
		>
			<Command class="h-3.5 w-3.5" />
		</button>

		{#if settingsOpen}
			<div
				class="absolute bottom-11 left-2 z-40 w-52 rounded-md border border-border-strong bg-elevated p-1 text-xs shadow-xl"
			>
				<button
					type="button"
					onclick={() => runSetting(() => void lattice.openWatchModal(lattice.activePane?.id || null))}
					class="flex w-full items-center gap-2 rounded px-2.5 py-1.5 text-left text-ink hover:bg-hover"
				>
					<Repeat class="h-3.5 w-3.5 text-ink-muted" />
					<span>Timed watches &amp; loops</span>
				</button>
				<button
					type="button"
					onclick={() => runSetting(() => void lattice.openDevicesModal())}
					class="flex w-full items-center gap-2 rounded px-2.5 py-1.5 text-left text-ink hover:bg-hover"
				>
					<Users class="h-3.5 w-3.5 text-ink-muted" />
					<span>Viewers &amp; paired devices</span>
				</button>
				<button
					type="button"
					onclick={() => runSetting(() => lattice.openNetworkSettings())}
					class="flex w-full items-center gap-2 rounded px-2.5 py-1.5 text-left text-ink hover:bg-hover"
					data-open-network-settings
				>
					<Network class="h-3.5 w-3.5 text-ink-muted" />
					<span>Network &amp; ports</span>
				</button>
				<button
					type="button"
					onclick={() => runSetting(() => lattice.addPane('split-h'))}
					class="flex w-full items-center gap-2 rounded px-2.5 py-1.5 text-left text-ink hover:bg-hover"
				>
					<Columns2 class="h-3.5 w-3.5 text-ink-muted" />
					<span>Split pane right</span>
				</button>
				<button
					type="button"
					onclick={() => runSetting(() => lattice.addPane('split-v'))}
					class="flex w-full items-center gap-2 rounded px-2.5 py-1.5 text-left text-ink hover:bg-hover"
				>
					<Rows2 class="h-3.5 w-3.5 text-ink-muted" />
					<span>Split pane down</span>
				</button>
				<button
					type="button"
					onclick={() => runSetting(() => lattice.copyScreen())}
					class="flex w-full items-center gap-2 rounded px-2.5 py-1.5 text-left text-ink hover:bg-hover"
				>
					<Copy class="h-3.5 w-3.5 text-ink-muted" />
					<span>Copy active screen</span>
				</button>
				<button
					type="button"
					onclick={() => runSetting(() => lattice.clearPane())}
					class="flex w-full items-center gap-2 rounded px-2.5 py-1.5 text-left text-ink hover:bg-hover"
				>
					<Eraser class="h-3.5 w-3.5 text-ink-muted" />
					<span>Clear active pane</span>
				</button>
			</div>
		{/if}

		<UsageMetricsPopover open={metricsOpen} onClose={() => (metricsOpen = false)} />
	</div>
</aside>
