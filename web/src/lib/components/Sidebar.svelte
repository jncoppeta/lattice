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
		Plus,
		Rows2,
		Server,
		Settings,
		X
	} from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import {
		openAgentMenu,
		openComputerMenu,
		openPaneMenu,
		openWorkspaceMenu
	} from '$lib/components/menus';
	import { HARNESS_PRESETS, lattice } from '$lib/state/lattice.svelte';

	let newWorkspaceOpen = $state(false);
	let newWorkspaceName = $state('');

	let newAgentOpen = $state(false);
	let agentNameInput = $state('');
	let agentProgram = $state('codex');

	let settingsOpen = $state(false);
	let metricsOpen = $state(false);
	let dropWorkspaceId = $state<string | null>(null);

	let expandedWorkspaces = $state<Record<string, boolean>>({
		'ws-machine': true,
		'ws-restore': true,
		'ws-controller': false
	});

	function toggleWorkspaceExpand(id: string) {
		expandedWorkspaces[id] = !expandedWorkspaces[id];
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
				workspaceId: string;
				tabId: string;
				paneId?: string;
				target: string;
			};
		} catch {
			return null;
		}
	}

	function handleWorkspaceDragOver(e: DragEvent, wsId: string) {
		const drag = lattice.draggingItem;
		if (!drag || drag.workspaceId === wsId) return;
		e.preventDefault();
		if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
		dropWorkspaceId = wsId;
	}

	function handleWorkspaceDragLeave(wsId: string) {
		if (dropWorkspaceId === wsId) dropWorkspaceId = null;
	}

	function handleWorkspaceDrop(e: DragEvent, wsId: string) {
		dropWorkspaceId = null;
		const drag = parseDragPayload(e);
		lattice.draggingItem = null;
		if (!drag || drag.workspaceId === wsId) return;
		e.preventDefault();
		e.stopPropagation();
		if (drag.kind === 'pane') {
			void lattice.movePane(drag.target, { targetWorkspaceId: wsId });
		} else {
			void lattice.moveTab(drag.workspaceId, drag.tabId, { targetWorkspaceId: wsId });
		}
	}

	function handleSidebarPaneDragStart(
		e: DragEvent,
		wsId: string,
		tabId: string,
		paneId: string,
		target: string
	) {
		const payload = { kind: 'pane' as const, workspaceId: wsId, tabId, paneId, target };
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
		lattice.createWorkspace(newWorkspaceName);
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

	function formatTokens(n: number): string {
		return n >= 1000 ? `${(n / 1000).toFixed(1)}k` : String(n);
	}

	function runSetting(fn: () => void) {
		settingsOpen = false;
		fn();
	}
</script>

<aside
	style={!lattice.isMobile ? `width: ${lattice.sidebarWidth}px;` : ''}
	class="flex h-full w-64 max-w-[82vw] shrink-0 flex-col bg-panel select-none md:max-w-none"
	aria-label="Workspaces, agents, and computers"
	data-sidebar
>
	<div class="flex flex-1 flex-col gap-5 overflow-y-auto px-2.5 py-3">
		<!-- WORKSPACES -->
		<section class="flex flex-col gap-1.5">
			<div class="flex items-center justify-between px-1.5">
				<h2 class="text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
					Workspaces
				</h2>
				<button
					type="button"
					onclick={() => (newWorkspaceOpen = !newWorkspaceOpen)}
					class="flex h-5 w-5 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
					title="New workspace"
					aria-label="New workspace"
				>
					<Plus class="h-3.5 w-3.5" />
				</button>
			</div>

			{#if newWorkspaceOpen}
				<form onsubmit={submitWorkspace} class="flex items-center gap-1 px-1">
					<input
						type="text"
						bind:value={newWorkspaceName}
						placeholder="workspace name"
						aria-label="New workspace name"
						class="h-7 min-w-0 flex-1 rounded border border-border-strong bg-canvas px-2 text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
					/>
					<button
						type="submit"
						class="h-7 rounded border border-border-strong bg-elevated px-2 text-[11px] font-medium text-ink hover:bg-hover"
					>
						Add
					</button>
				</form>
			{/if}

			<div class="flex flex-col gap-0.5">
				{#each lattice.workspaces as ws, wsIdx (ws.id)}
					{@const isWsActive = ws.id === lattice.activeWorkspace.id}
					{@const isExpanded = expandedWorkspaces[ws.id] ?? isWsActive}
					<div
						class="flex flex-col rounded transition-colors {dropWorkspaceId === ws.id
							? 'bg-sky-500/15 ring-1 ring-sky-400/70'
							: ''}"
						role="presentation"
						data-workspace-drop={ws.id}
						ondragover={(e) => handleWorkspaceDragOver(e, ws.id)}
						ondragleave={() => handleWorkspaceDragLeave(ws.id)}
						ondrop={(e) => handleWorkspaceDrop(e, ws.id)}
					>
						<div
							role="presentation"
							title="{ws.code} · right-click to manage, drop pane here to move"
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
							</button>

							<span
								class="shrink-0 font-mono text-[10px] text-ink-dim opacity-0 transition-opacity group-hover:opacity-100"
							>
								{ws.code}
							</span>
						</div>

						{#if isExpanded}
							<div class="ml-3.5 mt-0.5 flex flex-col gap-0.5 border-l border-border-subtle pl-2">
								{#each ws.tabs as tab (tab.id)}
									{#each tab.panes as pane, idx (pane.id)}
										{@const isPaneActive =
											isWsActive &&
											tab.id === lattice.activeTab.id &&
											pane.id === lattice.activePane.id}
										{@const paneTarget = `${ws.code}:${tab.code}:${pane.code}`}
										<button
											type="button"
											draggable="true"
											ondragstart={(e) =>
												handleSidebarPaneDragStart(e, ws.id, tab.id, pane.id, paneTarget)}
											ondragend={() => {
												lattice.draggingItem = null;
												dropWorkspaceId = null;
											}}
											title="{paneTarget} · drag to another workspace, right-click to manage"
											onclick={() => {
												lattice.focusPane(ws.id, tab.id, pane.id);
												closeDrawerOnMobile();
											}}
											oncontextmenu={(e) => openPaneMenu(e, ws, tab, pane, idx)}
											class="group/row flex items-center justify-between gap-2 rounded px-1.5 py-1 text-left text-xs transition-colors {isPaneActive
												? 'bg-elevated/80 text-ink'
												: 'text-ink-muted hover:bg-hover hover:text-ink'}"
										>
											<span class="truncate text-[11px]">
												{tab.panes.length > 1 ? `${tab.title} ${idx + 1}` : tab.title}
											</span>

											<span
												class="shrink-0 text-ink-dim group-hover/row:hidden"
												aria-hidden="true"
											>
												<HarnessIcon harness={pane.harness} class="h-3 w-3" />
											</span>
											<span
												class="hidden shrink-0 font-mono text-[10px] text-ink-muted group-hover/row:inline"
											>
												{paneTarget}
											</span>
										</button>
									{/each}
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
								class="font-mono text-[10px] {agent.state === 'blocked'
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
					{@const tooltip = lattice.computerTooltip(comp)}
					<div
						role="presentation"
						oncontextmenu={(e) => openComputerMenu(e, comp)}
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
								{#if comp.isLocal}
									<Laptop class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
								{:else}
									<Server class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
								{/if}
								<span class="truncate font-medium">{comp.label}</span>
							</div>
							<span
								data-computer-hover-label
								class="shrink-0 font-mono text-[10px] text-ink-dim transition-opacity {comp.isLocal
									? 'opacity-0 group-hover:opacity-100'
									: 'opacity-80 group-hover:opacity-100'}"
							>
								{hoverLabel}
							</span>
						</button>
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

	<!-- Bottom-left utility bar (Settings, Metrics, OpenTunnel, Command Palette) -->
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
				onclick={() => {
					metricsOpen = !metricsOpen;
					settingsOpen = false;
				}}
				class="flex h-7 w-7 items-center justify-center rounded transition-colors {metricsOpen
					? 'bg-elevated text-ink'
					: 'text-ink-dim hover:bg-hover hover:text-ink'}"
				aria-label="Metrics"
				title="Metrics"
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
		</div>

		<button
			type="button"
			onclick={() => {
				settingsOpen = false;
				metricsOpen = false;
				lattice.paletteOpen = true;
			}}
			class="flex h-7 w-7 items-center justify-center rounded text-ink-dim transition-colors hover:bg-hover hover:text-ink"
			aria-label="Command palette"
			title="Commands (Ctrl+.)"
		>
			<Command class="h-3.5 w-3.5" />
		</button>

		{#if settingsOpen}
			<div
				class="absolute bottom-10 left-2 z-40 w-48 rounded-lg border border-border-strong bg-elevated p-1 shadow-xl"
			>
				<button
					type="button"
					onclick={() => runSetting(() => lattice.copyScreen())}
					class="flex w-full items-center gap-2 rounded px-2 py-1.5 text-left text-xs text-ink hover:bg-hover"
				>
					<Copy class="h-3.5 w-3.5 text-ink-muted" />
					Copy screen
				</button>
				<button
					type="button"
					onclick={() => runSetting(() => lattice.addPane('split-h'))}
					class="flex w-full items-center gap-2 rounded px-2 py-1.5 text-left text-xs text-ink hover:bg-hover"
				>
					<Columns2 class="h-3.5 w-3.5 text-ink-muted" />
					Split right
				</button>
				<button
					type="button"
					onclick={() => runSetting(() => lattice.addPane('split-v'))}
					class="flex w-full items-center gap-2 rounded px-2 py-1.5 text-left text-xs text-ink hover:bg-hover"
				>
					<Rows2 class="h-3.5 w-3.5 text-ink-muted" />
					Split down
				</button>
				<button
					type="button"
					onclick={() => runSetting(() => lattice.clearPane())}
					class="flex w-full items-center gap-2 rounded px-2 py-1.5 text-left text-xs text-ink hover:bg-hover"
				>
					<Eraser class="h-3.5 w-3.5 text-ink-muted" />
					Clear active pane
				</button>
			</div>
		{/if}

		{#if metricsOpen}
			<div
				class="absolute bottom-10 left-2 z-40 w-52 rounded-lg border border-border-strong bg-elevated p-3 shadow-xl"
			>
				<div class="mb-2 text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
					Metrics
				</div>
				<div class="flex flex-col gap-1.5 font-mono text-[11px]">
					<div class="flex items-center justify-between">
						<span class="text-ink-muted">Context</span>
						<span class="text-ink">
							{formatTokens(lattice.activePane.tokensUsed)} / {formatTokens(
								lattice.activePane.tokensLimit
							)}
						</span>
					</div>
					<div class="flex items-center justify-between">
						<span class="text-ink-muted">Session total</span>
						<span class="text-ink">{formatTokens(lattice.totalTokensUsed)}</span>
					</div>
					<div class="flex items-center justify-between">
						<span class="text-ink-muted">Working agents</span>
						<span class="text-ink">
							{lattice.workingAgentsCount} / {lattice.agents.length}
						</span>
					</div>
					<div class="flex items-center justify-between">
						<span class="text-ink-muted">Tunnels</span>
						<span class="text-ink">{lattice.computers.length}</span>
					</div>
				</div>
			</div>
		{/if}
	</div>
</aside>
