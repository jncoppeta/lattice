<script lang="ts">
	import {
		ChevronDown,
		ChevronRight,
		PanelLeftClose,
		PanelLeftOpen,
		RotateCcw,
		Search,
		Server
	} from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import type { UsageHarnessKind } from '$lib/types';
	import type { TraceFacetCounts } from '$lib/traces';

	let {
		collapsed,
		onToggleCollapse,
		facets,
		selectedMachines,
		selectedStatuses,
		selectedHarnesses,
		selectedKinds,
		selectedNames,
		selectedSeats,
		onToggleValue,
		onClearAll
	}: {
		collapsed: boolean;
		onToggleCollapse: () => void;
		facets: TraceFacetCounts;
		selectedMachines: string[];
		selectedStatuses: string[];
		selectedHarnesses: string[];
		selectedKinds: string[];
		selectedNames: string[];
		selectedSeats: string[];
		onToggleValue: (facet: 'machine' | 'status' | 'harness' | 'kind' | 'name' | 'seat', value: string) => void;
		onClearAll: () => void;
	} = $props();

	let openSections = $state<Record<string, boolean>>({
		machine: true,
		status: true,
		harness: true,
		kind: true,
		name: true,
		seat: false
	});
	let nameSearch = $state('');

	let activeCount = $derived(
		selectedMachines.length +
			selectedStatuses.length +
			selectedHarnesses.length +
			selectedKinds.length +
			selectedNames.length +
			selectedSeats.length
	);

	let filteredNames = $derived.by(() => {
		const q = nameSearch.trim().toLowerCase();
		if (!q) return facets.name;
		return facets.name.filter((o) => o.value.toLowerCase().includes(q));
	});

	function toggleSection(key: string) {
		openSections = { ...openSections, [key]: !openSections[key] };
	}

	function asHarnessKind(raw: string): UsageHarnessKind | null {
		const s = raw.toLowerCase();
		if (
			s === 'claude' ||
			s === 'codex' ||
			s === 'opencode' ||
			s === 'agy' ||
			s === 'grok' ||
			s === 'gemini' ||
			s === 'cursor-agent'
		) {
			return s;
		}
		return null;
	}
</script>

{#if collapsed}
	<!-- Langfuse ResizableFilterLayout 36px collapsed rail -->
	<aside
		data-trace-filters-rail="collapsed"
		class="flex w-9 shrink-0 flex-col items-center border-r border-border-subtle bg-panel/50 py-2 select-none"
	>
		<button
			type="button"
			onclick={onToggleCollapse}
			data-trace-filters-toggle
			class="relative flex h-7 w-7 items-center justify-center rounded-md text-ink-muted transition-colors hover:bg-hover hover:text-ink"
			title="Expand filters sidebar"
			aria-label="Expand filters sidebar"
		>
			<PanelLeftOpen class="h-3.5 w-3.5" />
			{#if activeCount > 0}
				<span class="absolute top-1 right-1 h-1.5 w-1.5 rounded-full bg-ink"></span>
			{/if}
		</button>
		<button
			type="button"
			onclick={onToggleCollapse}
			class="mt-3 flex items-center gap-1.5 text-[10px] font-medium tracking-wider text-ink-dim uppercase hover:text-ink"
			style="writing-mode: vertical-rl; transform: rotate(180deg);"
		>
			<span>Filters</span>
			{#if activeCount > 0}
				<span class="font-mono text-ink">({activeCount})</span>
			{/if}
		</button>
	</aside>
{:else}
	<aside
		data-trace-filters-rail="open"
		class="flex w-[212px] shrink-0 flex-col overflow-hidden border-r border-border-subtle bg-panel/45 select-none"
	>
		<!-- Rail header with collapse button & clear all -->
		<div class="flex h-9 shrink-0 items-center justify-between border-b border-border-subtle px-2.5">
			<div class="flex items-center gap-1.5">
				<span class="text-[11px] font-semibold text-ink">Filters</span>
				{#if activeCount > 0}
					<span class="rounded-full bg-elevated px-1.5 py-0.5 font-mono text-[9.5px] font-medium text-ink">
						{activeCount}
					</span>
				{/if}
			</div>
			<div class="flex items-center gap-0.5">
				{#if activeCount > 0}
					<button
						type="button"
						onclick={onClearAll}
						data-trace-filters-clear
						class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
						title="Reset all facet filters"
						aria-label="Reset all facet filters"
					>
						<RotateCcw class="h-3 w-3" />
					</button>
				{/if}
				<button
					type="button"
					onclick={onToggleCollapse}
					data-trace-filters-toggle
					class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
					title="Collapse filters sidebar"
					aria-label="Collapse filters sidebar"
				>
					<PanelLeftClose class="h-3.5 w-3.5" />
				</button>
			</div>
		</div>

		<!-- Scrollable Facet Accordions -->
		<div class="min-h-0 flex-1 overflow-y-auto overscroll-contain divide-y divide-border-subtle/70">
			<!-- MACHINE FACET (filter by host without top-bar clutter) -->
			{#if facets.machine.length > 0}
				<section class="py-1.5" data-trace-facet-machine>
					<button
						type="button"
						onclick={() => toggleSection('machine')}
						class="flex w-full items-center justify-between px-2.5 py-1 text-[11px] font-medium text-ink-muted hover:text-ink"
					>
						<span class="flex items-center gap-1">
							{#if openSections.machine}
								<ChevronDown class="h-3 w-3 text-ink-dim" />
							{:else}
								<ChevronRight class="h-3 w-3 text-ink-dim" />
							{/if}
							<span>Machine</span>
						</span>
						{#if selectedMachines.length > 0}
							<span class="font-mono text-[9.5px] text-ink">{selectedMachines.length}</span>
						{/if}
					</button>
					{#if openSections.machine}
						<div class="mt-0.5 flex flex-col px-1.5">
							{#each facets.machine as opt (opt.value)}
								{@const checked = selectedMachines.includes(opt.value)}
								<button
									type="button"
									onclick={() => onToggleValue('machine', opt.value)}
									data-trace-machine-filter={opt.value}
									aria-pressed={checked}
									class="flex items-center justify-between gap-2 rounded px-1.5 py-1 text-[11px] transition-colors {checked
										? 'bg-elevated font-medium text-ink'
										: 'text-ink-muted hover:bg-hover/60 hover:text-ink'}"
								>
									<span class="flex min-w-0 items-center gap-1.5">
										<span
											class="flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded-[3px] border {checked
												? 'border-ink bg-ink text-canvas'
												: 'border-border-strong bg-canvas'}"
										>
											{#if checked}
												<span class="text-[9px] leading-none font-bold">✓</span>
											{/if}
										</span>
										<Server class="h-3 w-3 shrink-0 text-ink-dim" />
										<span class="truncate" title={opt.value}>{opt.value}</span>
									</span>
									<span class="shrink-0 font-mono text-[10px] text-ink-dim tabular-nums">
										{opt.count}
									</span>
								</button>
							{/each}
						</div>
					{/if}
				</section>
			{/if}

			<!-- STATUS FACET -->
			<section class="py-1.5">
				<button
					type="button"
					onclick={() => toggleSection('status')}
					class="flex w-full items-center justify-between px-2.5 py-1 text-[11px] font-medium text-ink-muted hover:text-ink"
				>
					<span class="flex items-center gap-1">
						{#if openSections.status}
							<ChevronDown class="h-3 w-3 text-ink-dim" />
						{:else}
							<ChevronRight class="h-3 w-3 text-ink-dim" />
						{/if}
						<span>Status</span>
					</span>
					{#if selectedStatuses.length > 0}
						<span class="font-mono text-[9.5px] text-ink">{selectedStatuses.length}</span>
					{/if}
				</button>
				{#if openSections.status}
					<div class="mt-0.5 flex flex-col px-1.5">
						{#each facets.status as opt (opt.value)}
							{@const checked = selectedStatuses.includes(opt.value)}
							<button
								type="button"
								onclick={() => onToggleValue('status', opt.value)}
								data-facet-status={opt.value}
								class="flex items-center justify-between gap-2 rounded px-1.5 py-1 text-[11px] transition-colors {checked
									? 'bg-elevated font-medium text-ink'
									: 'text-ink-muted hover:bg-hover/60 hover:text-ink'}"
							>
								<span class="flex min-w-0 items-center gap-1.5">
									<span
										class="flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded-[3px] border {checked
											? 'border-ink bg-ink text-canvas'
											: 'border-border-strong bg-canvas'}"
									>
										{#if checked}
											<span class="text-[9px] leading-none font-bold">✓</span>
										{/if}
									</span>
									<span
										class="h-1.5 w-1.5 shrink-0 rounded-full {opt.value === 'error'
											? 'bg-status-err'
											: opt.value === 'running'
												? 'bg-status-warn'
												: 'bg-ink/55'}"
									></span>
									<span class="truncate capitalize">{opt.value}</span>
								</span>
								<span class="shrink-0 font-mono text-[10px] text-ink-dim tabular-nums">
									{opt.count}
								</span>
							</button>
						{/each}
					</div>
				{/if}
			</section>

			<!-- HARNESS FACET -->
			{#if facets.harness.length > 0}
				<section class="py-1.5">
					<button
						type="button"
						onclick={() => toggleSection('harness')}
						class="flex w-full items-center justify-between px-2.5 py-1 text-[11px] font-medium text-ink-muted hover:text-ink"
					>
						<span class="flex items-center gap-1">
							{#if openSections.harness}
								<ChevronDown class="h-3 w-3 text-ink-dim" />
							{:else}
								<ChevronRight class="h-3 w-3 text-ink-dim" />
							{/if}
							<span>Harness</span>
						</span>
						{#if selectedHarnesses.length > 0}
							<span class="font-mono text-[9.5px] text-ink">{selectedHarnesses.length}</span>
						{/if}
					</button>
					{#if openSections.harness}
						<div class="mt-0.5 flex flex-col px-1.5">
							{#each facets.harness as opt (opt.value)}
								{@const checked = selectedHarnesses.includes(opt.value)}
								{@const hKind = asHarnessKind(opt.value)}
								<button
									type="button"
									onclick={() => onToggleValue('harness', opt.value)}
									data-facet-harness={opt.value}
									class="flex items-center justify-between gap-2 rounded px-1.5 py-1 text-[11px] transition-colors {checked
										? 'bg-elevated font-medium text-ink'
										: 'text-ink-muted hover:bg-hover/60 hover:text-ink'}"
								>
									<span class="flex min-w-0 items-center gap-1.5">
										<span
											class="flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded-[3px] border {checked
												? 'border-ink bg-ink text-canvas'
												: 'border-border-strong bg-canvas'}"
										>
											{#if checked}
												<span class="text-[9px] leading-none font-bold">✓</span>
											{/if}
										</span>
										{#if hKind}
											<HarnessIcon harness={hKind} class="h-3 w-3 shrink-0 text-ink-muted" />
										{/if}
										<span class="truncate font-mono text-[10.5px]">{opt.value}</span>
									</span>
									<span class="shrink-0 font-mono text-[10px] text-ink-dim tabular-nums">
										{opt.count}
									</span>
								</button>
							{/each}
						</div>
					{/if}
				</section>
			{/if}

			<!-- KIND / TYPE FACET -->
			{#if facets.kind.length > 0}
				<section class="py-1.5">
					<button
						type="button"
						onclick={() => toggleSection('kind')}
						class="flex w-full items-center justify-between px-2.5 py-1 text-[11px] font-medium text-ink-muted hover:text-ink"
					>
						<span class="flex items-center gap-1">
							{#if openSections.kind}
								<ChevronDown class="h-3 w-3 text-ink-dim" />
							{:else}
								<ChevronRight class="h-3 w-3 text-ink-dim" />
							{/if}
							<span>Type</span>
						</span>
						{#if selectedKinds.length > 0}
							<span class="font-mono text-[9.5px] text-ink">{selectedKinds.length}</span>
						{/if}
					</button>
					{#if openSections.kind}
						<div class="mt-0.5 flex flex-col px-1.5">
							{#each facets.kind as opt (opt.value)}
								{@const checked = selectedKinds.includes(opt.value)}
								<button
									type="button"
									onclick={() => onToggleValue('kind', opt.value)}
									data-facet-kind={opt.value}
									class="flex items-center justify-between gap-2 rounded px-1.5 py-1 text-[11px] transition-colors {checked
										? 'bg-elevated font-medium text-ink'
										: 'text-ink-muted hover:bg-hover/60 hover:text-ink'}"
								>
									<span class="flex min-w-0 items-center gap-1.5">
										<span
											class="flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded-[3px] border {checked
												? 'border-ink bg-ink text-canvas'
												: 'border-border-strong bg-canvas'}"
										>
											{#if checked}
												<span class="text-[9px] leading-none font-bold">✓</span>
											{/if}
										</span>
										<span class="truncate font-mono text-[10px] uppercase">{opt.value}</span>
									</span>
									<span class="shrink-0 font-mono text-[10px] text-ink-dim tabular-nums">
										{opt.count}
									</span>
								</button>
							{/each}
						</div>
					{/if}
				</section>
			{/if}

			<!-- SPAN NAME FACET (with inline filter input just like Langfuse!) -->
			{#if facets.name.length > 0}
				<section class="py-1.5">
					<button
						type="button"
						onclick={() => toggleSection('name')}
						class="flex w-full items-center justify-between px-2.5 py-1 text-[11px] font-medium text-ink-muted hover:text-ink"
					>
						<span class="flex items-center gap-1">
							{#if openSections.name}
								<ChevronDown class="h-3 w-3 text-ink-dim" />
							{:else}
								<ChevronRight class="h-3 w-3 text-ink-dim" />
							{/if}
							<span>Name</span>
						</span>
						{#if selectedNames.length > 0}
							<span class="font-mono text-[9.5px] text-ink">{selectedNames.length}</span>
						{/if}
					</button>
					{#if openSections.name}
						<div class="mt-1 flex flex-col gap-1 px-2">
							<div class="relative">
								<Search class="pointer-events-none absolute top-1/2 left-2 h-3 w-3 -translate-y-1/2 text-ink-dim" />
								<input
									type="text"
									bind:value={nameSearch}
									placeholder="Filter values"
									class="h-6 w-full rounded border border-border-subtle bg-canvas pr-2 pl-6 text-[10.5px] text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
								/>
							</div>
							<div class="flex max-h-44 flex-col overflow-y-auto overscroll-contain">
								{#each filteredNames as opt (opt.value)}
									{@const checked = selectedNames.includes(opt.value)}
									<button
										type="button"
										onclick={() => onToggleValue('name', opt.value)}
										class="flex items-center justify-between gap-2 rounded px-1 py-1 text-[10.5px] transition-colors {checked
											? 'bg-elevated font-medium text-ink'
											: 'text-ink-muted hover:bg-hover/60 hover:text-ink'}"
									>
										<span class="flex min-w-0 items-center gap-1.5">
											<span
												class="flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded-[3px] border {checked
													? 'border-ink bg-ink text-canvas'
													: 'border-border-strong bg-canvas'}"
											>
												{#if checked}
													<span class="text-[9px] leading-none font-bold">✓</span>
												{/if}
											</span>
											<span class="truncate font-mono" title={opt.value}>{opt.value}</span>
										</span>
										<span class="shrink-0 font-mono text-[9.5px] text-ink-dim tabular-nums">
											{opt.count}
										</span>
									</button>
								{/each}
							</div>
						</div>
					{/if}
				</section>
			{/if}

			<!-- SEAT / PANE FACET -->
			{#if facets.seat.length > 0}
				<section class="py-1.5">
					<button
						type="button"
						onclick={() => toggleSection('seat')}
						class="flex w-full items-center justify-between px-2.5 py-1 text-[11px] font-medium text-ink-muted hover:text-ink"
					>
						<span class="flex items-center gap-1">
							{#if openSections.seat}
								<ChevronDown class="h-3 w-3 text-ink-dim" />
							{:else}
								<ChevronRight class="h-3 w-3 text-ink-dim" />
							{/if}
							<span>Pane / Seat</span>
						</span>
						{#if selectedSeats.length > 0}
							<span class="font-mono text-[9.5px] text-ink">{selectedSeats.length}</span>
						{/if}
					</button>
					{#if openSections.seat}
						<div class="mt-0.5 flex flex-col px-1.5">
							{#each facets.seat as opt (opt.value)}
								{@const checked = selectedSeats.includes(opt.value)}
								<button
									type="button"
									onclick={() => onToggleValue('seat', opt.value)}
									class="flex items-center justify-between gap-2 rounded px-1.5 py-1 text-[10.5px] transition-colors {checked
										? 'bg-elevated font-medium text-ink'
										: 'text-ink-muted hover:bg-hover/60 hover:text-ink'}"
								>
									<span class="flex min-w-0 items-center gap-1.5">
										<span
											class="flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded-[3px] border {checked
												? 'border-ink bg-ink text-canvas'
												: 'border-border-strong bg-canvas'}"
										>
											{#if checked}
												<span class="text-[9px] leading-none font-bold">✓</span>
											{/if}
										</span>
										<span class="truncate font-mono" title={opt.value}>{opt.value}</span>
									</span>
									<span class="shrink-0 font-mono text-[9.5px] text-ink-dim tabular-nums">
										{opt.count}
									</span>
								</button>
							{/each}
						</div>
					{/if}
				</section>
			{/if}
		</div>
	</aside>
{/if}
