<script lang="ts">
	import {
		Bot,
		Columns2,
		Copy,
		Folder,
		Link2,
		MessageSquare,
		Search,
		Terminal,
		X
	} from 'lucide-svelte';
	import { HARNESS_PRESETS, lattice } from '$lib/state/lattice.svelte';

	let query = $state('');
	let searchInput: HTMLInputElement | null = $state(null);

	$effect(() => {
		if (lattice.paletteOpen && searchInput) {
			searchInput.focus();
		}
	});

	interface CommandItem {
		id: string;
		label: string;
		hint: string;
		group: string;
		icon: 'workspace' | 'agent' | 'chat' | 'shell' | 'split' | 'copy' | 'tunnel';
		run: () => void;
	}

	let items = $derived.by(() => {
		const list: CommandItem[] = [
			{
				id: 'act-toggle-lens',
				label:
					lattice.activePane.lens === 'terminal'
						? 'Switch active pane to Chat mode'
						: 'Switch active pane to Terminal TUI mode',
				hint: 'Ctrl+Shift+J',
				group: 'Actions',
				icon: lattice.activePane.lens === 'terminal' ? 'chat' : 'shell',
				run: () => lattice.toggleActivePaneLens()
			},
			...HARNESS_PRESETS.map((preset) => ({
				id: `act-new-${preset.program}`,
				label: `New ${preset.label} tab`,
				hint: preset.program,
				group: 'Harnesses',
				icon: (preset.harness === 'terminal' ? 'shell' : 'agent') as CommandItem['icon'],
				run: () =>
					void lattice.createTab(
						preset.harness === 'terminal' ? 'shell' : 'chat',
						preset.label,
						preset.program,
						'terminal'
					)
			})),
			{
				id: 'act-split-h',
				label: 'Split pane right',
				hint: lattice.activeTargetCode,
				group: 'Actions',
				icon: 'split',
				run: () => lattice.addPane('split-h')
			},
			{
				id: 'act-copy',
				label: 'Copy active pane screen',
				hint: lattice.activeTargetCode,
				group: 'Actions',
				icon: 'copy',
				run: () => lattice.copyScreen()
			},
			{
				id: 'act-tunnel',
				label: 'Add computer (SSH or OpenTunnel)',
				hint: 'opentunnel',
				group: 'Actions',
				icon: 'tunnel',
				run: () => {
					lattice.addComputerOpen = true;
				}
			}
		];

		for (const agent of lattice.agents) {
			list.push({
				id: `agent-${agent.id}`,
				label: `Jump to agent: ${agent.name}`,
				hint: lattice.getAgentTargetCode(agent),
				group: 'Agents',
				icon: 'agent',
				run: () => lattice.focusAgent(agent)
			});
		}

		for (const ws of lattice.workspaces) {
			list.push({
				id: `ws-${ws.id}`,
				label: `Switch workspace: ${ws.name}`,
				hint: ws.code,
				group: 'Workspaces',
				icon: 'workspace',
				run: () => lattice.selectWorkspace(ws.id)
			});
		}

		const q = query.trim().toLowerCase();
		if (!q) return list;
		return list.filter(
			(item) =>
				item.label.toLowerCase().includes(q) ||
				item.hint.toLowerCase().includes(q) ||
				item.group.toLowerCase().includes(q)
		);
	});

	function execute(item: CommandItem) {
		item.run();
		query = '';
		lattice.paletteOpen = false;
	}

	function close() {
		query = '';
		lattice.paletteOpen = false;
	}
</script>

{#if lattice.paletteOpen}
	<div
		class="fixed inset-0 z-50 flex items-start justify-center px-4 pt-20"
		role="dialog"
		aria-modal="true"
		aria-label="Command palette"
	>
		<button
			type="button"
			tabindex="-1"
			onclick={close}
			aria-label="Close command palette"
			data-modal-backdrop
			class="fixed inset-0 bg-black/65"
		></button>
		<div
			class="relative z-10 w-full max-w-lg overflow-hidden rounded-lg border border-border-strong bg-panel shadow-2xl"
		>
			<div class="flex items-center gap-2 border-b border-border-subtle px-3 py-2.5">
				<Search class="h-4 w-4 text-ink-dim" />
				<input
					type="text"
					bind:this={searchInput}
					bind:value={query}
					placeholder="Jump to w1:t2:p4, agent, workspace, or action…"
					aria-label="Search commands"
					class="flex-1 bg-transparent text-sm text-ink placeholder:text-ink-dim focus:outline-none"
				/>
				<button
					type="button"
					onclick={close}
					class="rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Close command palette"
				>
					<X class="h-4 w-4" />
				</button>
			</div>

			<div class="max-h-72 overflow-y-auto p-1.5">
				{#if items.length === 0}
					<p class="px-3 py-6 text-center text-xs text-ink-dim">No matching commands.</p>
				{:else}
					{#each items as item (item.id)}
						<button
							type="button"
							onclick={() => execute(item)}
							class="flex w-full items-center justify-between rounded px-2.5 py-2 text-left text-xs text-ink transition-colors hover:bg-hover"
						>
							<div class="flex items-center gap-2.5">
								{#if item.icon === 'workspace'}
									<Folder class="h-3.5 w-3.5 text-ink-muted" />
								{:else if item.icon === 'agent'}
									<Bot class="h-3.5 w-3.5 text-ink-muted" />
								{:else if item.icon === 'shell'}
									<Terminal class="h-3.5 w-3.5 text-ink-muted" />
								{:else if item.icon === 'split'}
									<Columns2 class="h-3.5 w-3.5 text-ink-muted" />
								{:else if item.icon === 'copy'}
									<Copy class="h-3.5 w-3.5 text-ink-muted" />
								{:else if item.icon === 'tunnel'}
									<Link2 class="h-3.5 w-3.5 text-ink-muted" />
								{:else}
									<MessageSquare class="h-3.5 w-3.5 text-ink-muted" />
								{/if}
								<span>{item.label}</span>
							</div>
							<span class="font-mono text-[10px] text-ink-dim">{item.hint}</span>
						</button>
					{/each}
				{/if}
			</div>
		</div>
	</div>
{/if}
