<script lang="ts">
	import { Check, ChevronDown, ChevronRight, Circle, GitBranch, Loader2, X, AlertCircle, Play } from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import type { TaskDag, TaskDagNode } from '$lib/types';

	let expanded = $state(false);
	let selectedDagId = $state<string | null>(null);

	const visibleDags = $derived.by(() => {
		const wsId = lattice.activeWorkspace?.id || '';
		const all = lattice.dags || [];
		if (all.length === 0) return [];
		const inWs = wsId ? all.filter((d) => !d.workspace_id || d.workspace_id === wsId) : all;
		return inWs.length > 0 ? inWs : all;
	});

	const activeDag = $derived.by<TaskDag | null>(() => {
		if (visibleDags.length === 0) return null;
		if (selectedDagId) {
			const match = visibleDags.find((d) => d.id === selectedDagId);
			if (match) return match;
		}
		return visibleDags.find((d) => d.state !== 'done') ?? visibleDags[0];
	});

	const layers = $derived.by<TaskDagNode[][]>(() => {
		if (!activeDag) return [];
		const byLayer = new Map<number, TaskDagNode[]>();
		for (const n of activeDag.nodes || []) {
			const l = n.layer || 0;
			const list = byLayer.get(l) ?? [];
			list.push(n);
			byLayer.set(l, list);
		}
		return Array.from(byLayer.entries())
			.sort((a, b) => a[0] - b[0])
			.map(([, list]) => list);
	});

	function focusOwnerPane(owner: string) {
		const q = owner.trim().toLowerCase();
		if (!q) return;
		for (const ws of lattice.workspaces) {
			for (const tab of ws.tabs) {
				for (const pn of tab.panes) {
					const name = (pn.name || '').toLowerCase();
					const tabName = (tab.name || '').toLowerCase();
					const target = (pn.target || '').toLowerCase();
					if (
						name === q ||
						target === q ||
						tabName === q ||
						(name && name.includes(q)) ||
						(tabName && tabName.includes(q))
					) {
						lattice.selectTab(ws.id, tab.id, pn.id);
						expanded = false;
						return;
					}
				}
			}
		}
	}

	async function dismissDag(dagId: string) {
		try {
			await lattice.removeDag(dagId);
			if (selectedDagId === dagId) selectedDagId = null;
			if (visibleDags.length <= 1) expanded = false;
		} catch {
			/* ignore */
		}
	}

	function nodePillClass(n: TaskDagNode): string {
		if (n.state === 'done') return 'border-emerald-500/35 bg-emerald-500/10 text-emerald-400';
		if (n.state === 'failed') return 'border-red-500/40 bg-red-500/10 text-red-400';
		if (n.state === 'running') return 'border-sky-400/45 bg-sky-500/12 text-sky-300';
		if (n.ready) return 'border-border-strong bg-elevated text-ink';
		return 'border-border-subtle bg-canvas/70 text-ink-dim';
	}
</script>

{#if activeDag}
	<div
		class="relative z-20 shrink-0 border-b border-border-subtle bg-panel/95 font-mono text-[11px] select-none"
		data-dag-panel
		data-dag-id={activeDag.id}
	>
		<!-- Compact 0ms-updated single-row progress strip -->
		<div
			class="flex h-8 items-center gap-2 pr-3 {lattice.sidebarOpen && !lattice.isMobile
				? 'pl-3'
				: 'pl-11'}"
		>
			<button
				type="button"
				onclick={() => (expanded = !expanded)}
				class="flex min-w-0 items-center gap-1.5 rounded px-1 py-0.5 text-ink hover:bg-hover"
				title={expanded ? 'Collapse DAG graph' : 'Expand DAG graph'}
				data-dag-toggle
			>
				{#if expanded}
					<ChevronDown class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
				{:else}
					<ChevronRight class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
				{/if}
				<GitBranch class="h-3.5 w-3.5 shrink-0 text-ink-muted" />
				<span class="truncate font-sans text-[12px] font-medium text-ink">{activeDag.name}</span>
				<span
					class="rounded bg-elevated px-1.5 py-0.5 text-[10px] text-ink-muted"
					data-dag-progress
				>
					{activeDag.done_count}/{activeDag.total}
				</span>
			</button>

			<!-- Inline ultra-scannable node status pills -->
			<div class="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto py-0.5">
				{#each activeDag.nodes as node (node.id)}
					<button
						type="button"
						onclick={() => (node.owner ? focusOwnerPane(node.owner) : (expanded = !expanded))}
						title={node.title + (node.owner ? ` (@${node.owner})` : '') + (node.note ? ` — ${node.note}` : '')}
						data-dag-node={node.id}
						data-dag-node-state={node.state}
						class="inline-flex shrink-0 items-center gap-1 rounded border px-1.5 py-0.5 text-[10px] leading-none transition-colors {nodePillClass(node)}"
					>
						{#if node.state === 'done'}
							<Check class="h-2.5 w-2.5 shrink-0" />
						{:else if node.state === 'running'}
							<Loader2 class="h-2.5 w-2.5 shrink-0 animate-spin" />
						{:else if node.state === 'failed'}
							<AlertCircle class="h-2.5 w-2.5 shrink-0" />
						{:else if node.ready}
							<Play class="h-2.5 w-2.5 shrink-0" />
						{:else}
							<Circle class="h-2 w-2 shrink-0 opacity-60" />
						{/if}
						<span>{node.id}</span>
						{#if node.owner}
							<span class="opacity-65">@{node.owner}</span>
						{/if}
					</button>
				{/each}
			</div>

			{#if visibleDags.length > 1}
				<div class="flex shrink-0 items-center gap-1">
					{#each visibleDags as d (d.id)}
						<button
							type="button"
							onclick={() => (selectedDagId = d.id)}
							class="rounded px-1.5 py-0.5 text-[10px] {d.id === activeDag.id
								? 'bg-elevated text-ink'
								: 'text-ink-dim hover:text-ink'}"
						>
							{d.id}
						</button>
					{/each}
				</div>
			{/if}

			<button
				type="button"
				onclick={() => void dismissDag(activeDag.id)}
				aria-label="Dismiss DAG"
				title="Remove DAG"
				class="flex h-5 w-5 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
			>
				<X class="h-3 w-3" />
			</button>
		</div>

		<!-- Thin 2px zero-jitter progress track -->
		<div class="h-0.5 w-full bg-border-subtle/50">
			<div
				class="h-full transition-[width] duration-150 ease-out {activeDag.state === 'failed'
					? 'bg-red-500'
					: activeDag.state === 'done'
						? 'bg-emerald-500'
						: 'bg-ink-muted'}"
				style="width: {activeDag.pct}%;"
			></div>
		</div>

		<!-- Floating layered DAG graph popover (zero shift on terminal panes!) -->
		{#if expanded}
			<div
				class="absolute right-0 left-0 top-full z-30 max-h-[52vh] overflow-auto border-b border-border-strong bg-panel/98 p-3 shadow-2xl backdrop-blur-md"
				data-dag-expanded
			>
				<div class="flex items-start gap-4 overflow-x-auto pb-1">
					{#each layers as layerNodes, layerIdx (layerIdx)}
						<div class="flex min-w-[175px] shrink-0 flex-col gap-2">
							<div class="text-[10px] uppercase tracking-wider text-ink-dim">
								Stage {layerIdx + 1}
							</div>
							{#each layerNodes as node (node.id)}
								<button
									type="button"
									onclick={() => node.owner && focusOwnerPane(node.owner)}
									class="flex flex-col gap-1 rounded-md border p-2 text-left transition-colors hover:border-border-strong {nodePillClass(node)}"
								>
									<div class="flex items-center justify-between gap-2">
										<span class="flex items-center gap-1.5 font-medium">
											{#if node.state === 'done'}
												<Check class="h-3 w-3 shrink-0" />
											{:else if node.state === 'running'}
												<Loader2 class="h-3 w-3 shrink-0 animate-spin" />
											{:else if node.state === 'failed'}
												<AlertCircle class="h-3 w-3 shrink-0" />
											{:else}
												<Circle class="h-2.5 w-2.5 shrink-0 opacity-60" />
											{/if}
											<span>{node.id}</span>
										</span>
										{#if node.duration_ms !== null && node.duration_ms !== undefined}
											<span class="text-[10px] opacity-70">{node.duration_ms}ms</span>
										{/if}
									</div>
									{#if node.title && node.title !== node.id}
										<div class="font-sans text-[11px] text-ink/90">{node.title}</div>
									{/if}
									<div class="flex flex-wrap items-center gap-1.5 text-[10px] opacity-75">
										{#if node.owner}
											<span>@{node.owner}</span>
										{/if}
										{#if node.deps.length > 0}
											<span>← {node.deps.join(', ')}</span>
										{/if}
									</div>
									{#if node.note}
										<div class="truncate text-[10px] opacity-80">{node.note}</div>
									{/if}
								</button>
							{/each}
						</div>
					{/each}
				</div>
			</div>
		{/if}
	</div>
{/if}
