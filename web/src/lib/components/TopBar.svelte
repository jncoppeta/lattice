<script lang="ts">
	import { ChevronDown, MessageSquare, PanelLeft, Plus, Terminal, X } from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import { openTabMenu } from '$lib/components/menus';
	import { HARNESS_PRESETS, lattice, type HarnessPreset } from '$lib/state/lattice.svelte';

	let newTabMenuOpen = $state(false);
	let pickerWrapEl: HTMLDivElement | null = null;

	function bindPickerWrap(el: HTMLDivElement) {
		pickerWrapEl = el;
		return () => {
			if (pickerWrapEl === el) pickerWrapEl = null;
		};
	}

	function handleWindowPointerDown(e: PointerEvent) {
		if (!newTabMenuOpen) return;
		if (pickerWrapEl && e.target instanceof Node && pickerWrapEl.contains(e.target)) return;
		newTabMenuOpen = false;
	}

	function handleQuickNewShell() {
		newTabMenuOpen = false;
		void lattice.createTab('shell', 'shell', 'sh', 'terminal');
	}

	function handleCreatePreset(preset: HarnessPreset) {
		const kind = preset.harness === 'terminal' ? 'shell' : 'chat';
		void lattice.createTab(kind, preset.label, preset.program, 'terminal');
		newTabMenuOpen = false;
	}
</script>

<svelte:window onpointerdown={handleWindowPointerDown} />

<header
	class="flex h-10 shrink-0 items-center gap-1 border-b border-border-subtle bg-panel px-2 select-none"
>
	<div class="flex shrink-0 items-center gap-1.5 pr-1 sm:gap-2 sm:pr-2">
		<button
			type="button"
			onclick={() => (lattice.sidebarOpen = !lattice.sidebarOpen)}
			class="flex h-7 w-7 items-center justify-center rounded text-ink-muted transition-colors hover:bg-hover hover:text-ink"
			aria-label="Toggle sidebar"
			title="Toggle sidebar"
			data-sidebar-toggle
		>
			<PanelLeft class="h-4 w-4" />
		</button>

		<span class="hidden text-[13px] font-semibold tracking-tight text-ink sm:inline">Lattice</span>
	</div>

	<nav
		aria-label="Workspace tabs"
		class="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto px-0.5 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
	>
		{#each lattice.activeWorkspace.tabs as tab, tabIdx (tab.id)}
			{@const isActive = tab.id === lattice.activeTab.id}
			{@const tabTarget = `${lattice.activeWorkspace.code}:${tab.code}`}
			<div
				role="presentation"
				draggable="true"
				ondragstart={(e) => {
					const payload = {
						kind: 'tab' as const,
						workspaceId: lattice.activeWorkspace.id,
						tabId: tab.id,
						target: tabTarget
					};
					lattice.draggingItem = payload;
					if (e.dataTransfer) {
						e.dataTransfer.effectAllowed = 'move';
						e.dataTransfer.setData('application/x-lattice-drag', JSON.stringify(payload));
						e.dataTransfer.setData('text/plain', tabTarget);
					}
				}}
				ondragend={() => {
					lattice.draggingItem = null;
				}}
				title="{tabTarget} · drag to a workspace or right-click to manage"
				oncontextmenu={(e) => openTabMenu(e, lattice.activeWorkspace, tab, tabIdx)}
				class="group flex h-7 shrink-0 items-center gap-1 rounded border px-2 text-xs transition-colors sm:gap-1.5 sm:px-2.5 {isActive
					? 'border-border-strong bg-elevated text-ink'
					: 'border-transparent bg-transparent text-ink-muted hover:bg-hover hover:text-ink'}"
			>
				<button
					type="button"
					onclick={() => lattice.selectTab(lattice.activeWorkspace.id, tab.id)}
					class="flex items-center gap-1.5 focus:outline-none"
				>
					{#if tab.panes[0]}
						<HarnessIcon harness={tab.panes[0].harness} class="h-3.5 w-3.5 text-ink-dim" />
					{:else if tab.kind === 'shell'}
						<Terminal class="h-3.5 w-3.5 text-ink-dim" />
					{:else}
						<MessageSquare class="h-3.5 w-3.5 text-ink-dim" />
					{/if}
					<span class="max-w-28 truncate font-medium sm:max-w-none">{tab.title}</span>
					{#if tab.panes.length > 1}
						<span class="font-mono text-[10px] text-ink-dim">{tab.panes.length}</span>
					{/if}
				</button>

				{#if lattice.activeWorkspace.tabs.length > 1}
					<button
						type="button"
						onclick={() => lattice.closeTab(lattice.activeWorkspace.id, tab.id)}
						class="ml-0.5 rounded p-0.5 text-ink-dim opacity-0 transition-opacity hover:text-ink group-hover:opacity-100 {isActive
							? 'opacity-70'
							: ''}"
						aria-label="Close {tab.title} tab"
					>
						<X class="h-3 w-3" />
					</button>
				{/if}
			</div>
		{/each}
	</nav>

	<!-- Pinned outside scroll nav so '+' is always reachable on mobile & desktop and dropdown is never clipped -->
	<div {@attach bindPickerWrap} class="relative flex shrink-0 items-center">
		<button
			type="button"
			onclick={handleQuickNewShell}
			data-new-tab-btn
			class="flex h-7 w-7 items-center justify-center rounded-l text-ink-muted transition-colors hover:bg-hover hover:text-ink"
			aria-label="New shell tab"
			title="New shell tab"
		>
			<Plus class="h-3.5 w-3.5" />
		</button>
		<button
			type="button"
			onclick={() => (newTabMenuOpen = !newTabMenuOpen)}
			data-new-tab-picker
			class="flex h-7 w-5 items-center justify-center rounded-r text-ink-dim transition-colors hover:bg-hover hover:text-ink"
			aria-label="Choose harness for new tab"
			title="Launch coding harness tab"
		>
			<ChevronDown class="h-3 w-3" />
		</button>

		{#if newTabMenuOpen}
			<div
				class="absolute right-0 top-8 z-50 w-44 rounded-md border border-border-strong bg-elevated p-1 shadow-xl"
			>
				{#each HARNESS_PRESETS as preset (preset.program)}
					<button
						type="button"
						onclick={() => handleCreatePreset(preset)}
						class="flex w-full items-center justify-between gap-2 rounded px-2 py-1.5 text-left text-xs text-ink hover:bg-hover"
					>
						<span class="flex items-center gap-2">
							<HarnessIcon harness={preset.harness} class="h-3.5 w-3.5 text-ink-muted" />
							<span>{preset.label}</span>
						</span>
						<span class="font-mono text-[10px] text-ink-dim">{preset.program}</span>
					</button>
				{/each}
			</div>
		{/if}
	</div>
</header>
