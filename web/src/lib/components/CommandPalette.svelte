<script lang="ts">
	import {
		Bot,
		Columns2,
		Copy,
		Folder,
		Link2,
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
		icon: 'workspace' | 'agent' | 'shell' | 'split' | 'copy' | 'tunnel';
		run: () => void;
	}

	let items = $derived.by(() => {
		const list: CommandItem[] = [
			...HARNESS_PRESETS.map((preset) => ({
				id: `act-new-${preset.program}`,
				label: `New ${preset.label} tab`,
				hint: preset.program,
				group: 'Harnesses',
				icon: (preset.harness === 'terminal' ? 'shell' : 'agent') as CommandItem['icon'],
				run: () =>
					void lattice.createTab(
						preset.harness === 'terminal' ? 'shell' : 'agent',
						preset.label,
						preset.program
					)
			})),
			{
				id: 'act-split-right',
				label: 'Split pane right',
				hint: lattice.activeTargetCode,
				group: 'Actions',
				icon: 'split',
				run: () => void lattice.addPane('right', 'shell', 'sh', lattice.activePane.id)
			},
			{
				id: 'act-split-down',
				label: 'Split pane down',
				hint: lattice.activeTargetCode,
				group: 'Actions',
				icon: 'split',
				run: () => void lattice.addPane('down', 'shell', 'sh', lattice.activePane.id)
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
				id: 'act-theme',
				label: lattice.theme === 'dark' ? 'Switch to light mode' : 'Switch to dark mode',
				hint: 'theme',
				group: 'Actions',
				icon: 'workspace',
				run: () => lattice.toggleTheme()
			},
			{
				id: 'act-traces',
				label: 'Open Trace Viewer',
				hint: 'traces / otlp / langfuse / jaeger',
				group: 'Actions',
				icon: 'workspace',
				run: () => lattice.openTraceModal()
			},
			{
				id: 'act-settings',
				label: 'Settings',
				hint: 'Ctrl+Shift+,',
				group: 'Settings',
				icon: 'workspace',
				run: () => lattice.openSettings('appearance')
			},
			{
				id: 'act-settings-appearance',
				label: 'Settings: Appearance, themes & fonts',
				hint: 'dark / light / palette',
				group: 'Settings',
				icon: 'workspace',
				run: () => lattice.openSettings('appearance')
			},
			{
				id: 'act-settings-terminal',
				label: 'Settings: Terminal & GPU renderer',
				hint: 'webgl2 / scrollback',
				group: 'Settings',
				icon: 'shell',
				run: () => lattice.openSettings('terminal')
			},
			{
				id: 'act-settings-usage',
				label: 'Settings: Usage & plan limits',
				hint: 'quotas / providers',
				group: 'Settings',
				icon: 'workspace',
				run: () => lattice.openSettings('usage')
			},
			{
				id: 'act-settings-runtime',
				label: 'Settings: Runtime & network ports',
				hint: 'port 3478 / tailcat host',
				group: 'Settings',
				icon: 'tunnel',
				run: () => lattice.openSettings('runtime')
			},
			{
				id: 'act-tunnel',
				label: 'Settings: PCs & devices (Add computer)',
				hint: 'ssh / tailcat / devices',
				group: 'Settings',
				icon: 'tunnel',
				run: () => lattice.openSettings('environments')
			},
			{
				id: 'act-settings-mesh-policies',
				label: 'Settings: Mesh Policies (read-only)',
				hint: 'rbac / security / peers',
				group: 'Settings',
				icon: 'tunnel',
				run: () => lattice.openSettings('mesh-policies')
			}
		];

		for (const agent of lattice.agents) {
			const ws = lattice.workspaces.find((w) => w.id === agent.workspaceId);
			const comp = lattice.computerById(agent.computerId);
			const host = lattice.hasMultipleConnectedMachines ? comp?.label : undefined;
			const rawTarget = lattice.getAgentTargetCode(agent);
			const fullAddr = comp?.code && rawTarget ? `${comp.code}:${rawTarget}` : rawTarget;
			const subtitle = [host, agent.model, ws?.name, fullAddr]
				.filter(Boolean)
				.join(' · ');
			list.push({
				id: `agent-${agent.id}`,
				label: agent.customName ? `${agent.customName} (${agent.model})` : `Jump to agent: ${agent.name}`,
				hint: subtitle,
				group: 'Agents',
				icon: 'agent',
				run: () => lattice.focusAgent(agent)
			});
		}

		for (const ws of lattice.workspaces) {
			const host = lattice.hasMultipleConnectedMachines ? lattice.computerById(ws.computerId)?.label : undefined;
			list.push({
				id: `ws-${ws.id}`,
				label: `Switch workspace: ${ws.name}`,
				hint: [host, ws.code].filter(Boolean).join(' · '),
				group: 'Workspaces',
				icon: 'workspace',
				run: () => lattice.selectWorkspace(ws.id)
			});
		}

		const q = query.trim().toLowerCase();
		if (!q) return list;
		const scoreText = (hay: string): number => {
			const h = hay.toLowerCase();
			if (!h) return 0;
			if (h === q) return 100;
			if (h.startsWith(q)) return 85;
			if (h.includes(q)) return 70;
			const tokens = q.split(/\s+/).filter(Boolean);
			if (tokens.length > 1 && tokens.every((t) => h.includes(t))) return 60;
			let qi = 0;
			const compact = q.replace(/\s+/g, '');
			for (let i = 0; i < h.length && qi < compact.length; i++) {
				if (h[i] === compact[qi]) qi++;
			}
			return qi === compact.length ? 45 : 0;
		};
		return list
			.map((item) => ({
				item,
				score: Math.max(scoreText(item.label), scoreText(item.hint) * 0.9, scoreText(item.group) * 0.5)
			}))
			.filter((x) => x.score > 0)
			.sort((a, b) => b.score - a.score)
			.map((x) => x.item);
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
					placeholder="Jump to m7k2:w4a9:t8x1:p5q2, agent, workspace, or action…"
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
								{:else}
									<Link2 class="h-3.5 w-3.5 text-ink-muted" />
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
