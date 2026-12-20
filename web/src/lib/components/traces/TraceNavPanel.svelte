<script lang="ts">
	import {
		ChevronsDownUp,
		ChevronsUpDown,
		ChevronDown,
		ChevronRight,
		Clock,
		GitBranch,
		PanelLeftClose,
		PanelLeftOpen,
		Search,
		Sparkles,
		Wrench,
		X
	} from 'lucide-svelte';
	import {
		buildWaterfallTicks,
		formatLatency,
		formatTokens,
		isBottleneckSpan,
		resolveSpanTokens,
		spanKindAccent,
		type TraceGroup,
		type WaterfallRow
	} from '$lib/traces';

	let {
		group,
		selectedSpanId,
		onSelectSpan,
		collapsed,
		onToggleCollapse,
		fullWidth = false
	}: {
		group: TraceGroup;
		selectedSpanId: string | null;
		onSelectSpan: (spanId: string) => void;
		collapsed: boolean;
		onToggleCollapse: () => void;
		fullWidth?: boolean;
	} = $props();

	let navMode = $state<'tree' | 'timeline'>('tree');
	let treeSearch = $state('');
	let collapsedNodes = $state<Record<string, boolean>>({});

	let ticks = $derived(buildWaterfallTicks(group.totalLatencyMs));

	let normalizedQuery = $derived(treeSearch.trim().toLowerCase());

	let visibleRows = $derived.by<WaterfallRow[]>(() => {
		const out: WaterfallRow[] = [];
		const stack: number[] = [];
		for (const row of group.rows) {
			while (stack.length > 0 && row.depth <= stack[stack.length - 1]) {
				stack.pop();
			}
			if (stack.length > 0) continue;
			out.push(row);
			if (row.hasChildren && collapsedNodes[row.span.span_id]) {
				stack.push(row.depth);
			}
		}
		return out;
	});

	function rowMatchesQuery(row: WaterfallRow): boolean {
		if (!normalizedQuery) return true;
		const sp = row.span;
		return (
			sp.name.toLowerCase().includes(normalizedQuery) ||
			String(sp.kind || '').toLowerCase().includes(normalizedQuery) ||
			String(sp.status || '').toLowerCase().includes(normalizedQuery) ||
			String(sp.harness || sp.agent || '').toLowerCase().includes(normalizedQuery)
		);
	}

	let displayRows = $derived.by<WaterfallRow[]>(() => {
		if (!normalizedQuery || navMode === 'timeline') return visibleRows;
		// In Tree mode, search filters down to matching nodes (keeping context clean);
		// in Timeline mode (per Langfuse), matching bars keep color and non-matching dim in-place!
		return group.rows.filter(rowMatchesQuery);
	});

	let hasAnyCollapsed = $derived(Object.values(collapsedNodes).some(Boolean));

	function toggleAllCollapse() {
		if (hasAnyCollapsed) {
			collapsedNodes = {};
		} else {
			const next: Record<string, boolean> = {};
			for (const r of group.rows) {
				if (r.hasChildren && r.depth >= 1) next[r.span.span_id] = true;
			}
			collapsedNodes = next;
		}
	}

	function toggleNode(spanId: string) {
		collapsedNodes = { ...collapsedNodes, [spanId]: !collapsedNodes[spanId] };
	}
</script>

{#if collapsed}
	<!-- Langfuse TraceLayoutDesktop 36px collapsed navigation rail -->
	<div
		data-trace-nav-rail="collapsed"
		class="flex w-9 shrink-0 flex-col items-center border-r border-border-subtle bg-panel/45 py-2 select-none"
	>
		<button
			type="button"
			onclick={onToggleCollapse}
			data-trace-nav-toggle
			class="flex h-7 w-7 items-center justify-center rounded-md text-ink-muted transition-colors hover:bg-hover hover:text-ink"
			title="Expand trace tree"
			aria-label="Expand trace tree"
		>
			<PanelLeftOpen class="h-3.5 w-3.5" />
		</button>
		<button
			type="button"
			onclick={onToggleCollapse}
			class="mt-3 flex items-center gap-1.5 text-[10px] font-medium tracking-wider text-ink-dim uppercase hover:text-ink"
			style="writing-mode: vertical-rl; transform: rotate(180deg);"
		>
			<span>Trace Tree</span>
			<span class="font-mono text-ink">({group.spanCount})</span>
		</button>
	</div>
{:else}
	<div
		data-trace-nav-rail="open"
		class="flex flex-col overflow-hidden border-r border-border-subtle bg-panel/35 {fullWidth
			? 'min-w-0 flex-1'
			: 'w-[250px] shrink-0 xl:w-[280px]'}"
	>
		<!-- Langfuse TracePanelNavigationHeader: Collapse | Search | CollapseAll | [Tree | Timeline] -->
		<div class="flex h-9 shrink-0 items-center gap-1 border-b border-border-subtle px-2">
			<button
				type="button"
				onclick={onToggleCollapse}
				data-trace-nav-toggle
				class="flex h-6 w-6 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
				title="Collapse trace tree"
				aria-label="Collapse trace tree"
			>
				<PanelLeftClose class="h-3.5 w-3.5" />
			</button>

			<div class="relative min-w-0 flex-1">
				<Search class="pointer-events-none absolute top-1/2 left-1.5 h-3 w-3 -translate-y-1/2 text-ink-dim" />
				<input
					type="text"
					bind:value={treeSearch}
					placeholder="Search"
					aria-label="Search spans in trace"
					class="h-6 w-full rounded border border-border-subtle bg-canvas pr-5 pl-5.5 text-[11px] text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
				/>
				{#if treeSearch}
					<button
						type="button"
						onclick={() => (treeSearch = '')}
						class="absolute top-1/2 right-1 -translate-y-1/2 text-ink-dim hover:text-ink"
						aria-label="Clear tree search"
					>
						<X class="h-2.5 w-2.5" />
					</button>
				{/if}
			</div>

			{#if group.rows.some((r) => r.hasChildren)}
				<button
					type="button"
					onclick={toggleAllCollapse}
					class="flex h-6 w-6 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
					title={hasAnyCollapsed ? 'Expand all spans' : 'Collapse subtrees'}
					aria-label={hasAnyCollapsed ? 'Expand all spans' : 'Collapse subtrees'}
				>
					{#if hasAnyCollapsed}
						<ChevronsUpDown class="h-3.5 w-3.5" />
					{:else}
						<ChevronsDownUp class="h-3.5 w-3.5" />
					{/if}
				</button>
			{/if}

			<div class="inline-flex shrink-0 items-center rounded border border-border-subtle bg-canvas p-0.5">
				<button
					type="button"
					onclick={() => (navMode = 'tree')}
					data-trace-nav-mode="tree"
					class="flex h-5 w-5 items-center justify-center rounded transition-colors {navMode === 'tree'
						? 'bg-elevated text-ink'
						: 'text-ink-dim hover:text-ink'}"
					title="Observation Tree"
					aria-label="Tree view"
				>
					<GitBranch class="h-3 w-3" />
				</button>
				<button
					type="button"
					onclick={() => (navMode = 'timeline')}
					data-trace-nav-mode="timeline"
					class="flex h-5 w-5 items-center justify-center rounded transition-colors {navMode === 'timeline'
						? 'bg-elevated text-ink'
						: 'text-ink-dim hover:text-ink'}"
					title="Timeline Waterfall"
					aria-label="Timeline waterfall view"
				>
					<Clock class="h-3 w-3" />
				</button>
			</div>
		</div>

		<!-- Timeline ruler when in timeline mode -->
		{#if navMode === 'timeline'}
			<div class="flex shrink-0 items-center justify-between border-b border-border-subtle bg-panel/60 px-2.5 py-1 font-mono text-[9px] text-ink-dim tabular-nums">
				<span>{ticks[0]?.label ?? '0ms'}</span>
				<span>{ticks[2]?.label ?? ''}</span>
				<span>{ticks[4]?.label ?? ''}</span>
			</div>
		{/if}

		<!-- Tree / Timeline Rows -->
		<div class="min-h-0 flex-1 overflow-y-auto overscroll-contain p-1.5">
			{#if displayRows.length === 0}
				<div class="py-8 text-center text-[11px] text-ink-dim">No matching spans in trace.</div>
			{:else}
				<div class="flex flex-col gap-0.5">
					{#each displayRows as row (row.span.span_id)}
						{@const sp = row.span}
						{@const isSelected = selectedSpanId === sp.span_id}
						{@const accent = spanKindAccent(sp.kind, sp.status)}
						{@const matched = rowMatchesQuery(row)}
						{@const bottleneck = isBottleneckSpan(row.durationMs, group.totalLatencyMs) && row.depth > 0}
						{@const isCollapsed = Boolean(collapsedNodes[sp.span_id])}
						{@const rowToks = resolveSpanTokens(sp)}
						<div
							role="button"
							tabindex="0"
							onclick={() => onSelectSpan(sp.span_id)}
							onkeydown={(e) => {
								if (e.key === 'Enter' || e.key === ' ') {
									e.preventDefault();
									onSelectSpan(sp.span_id);
								}
							}}
							data-trace-tree-node={sp.span_id}
							aria-current={isSelected ? 'true' : undefined}
							class="group relative flex w-full cursor-pointer flex-col rounded-md px-1.5 py-1.5 text-left transition-colors {isSelected
								? 'bg-elevated ring-1 ring-inset ring-border-strong'
								: sp.status === 'error'
									? 'bg-status-err/[0.06] hover:bg-status-err/[0.11]'
									: 'hover:bg-hover/55'} {!matched ? 'opacity-35' : ''}"
							style="padding-left: {6 + Math.min(row.depth, 6) * 14}px;"
						>
							<!-- Vertical guide lines for nested depth (Langfuse VirtualizedTreeNodeWrapper style) -->
							{#if row.depth > 0}
								{#each Array.from({ length: Math.min(row.depth, 6) }) as _, lvl (lvl)}
									<span
										class="pointer-events-none absolute top-0 bottom-0 w-px bg-border-subtle/80"
										style="left: {12 + lvl * 14}px;"
									></span>
								{/each}
							{/if}

							<div class="flex items-center justify-between gap-1">
								<div class="flex min-w-0 items-center gap-1.5">
									{#if sp.kind === 'llm'}
										<Sparkles class="h-3 w-3 shrink-0 {sp.status === 'error' ? 'text-status-err' : 'text-ink-muted'}" />
									{:else if sp.kind === 'tool'}
										<Wrench class="h-3 w-3 shrink-0 {sp.status === 'error' ? 'text-status-err' : 'text-ink-muted'}" />
									{:else}
										<span class="h-1.5 w-1.5 shrink-0 rounded-full {accent.dotClass}"></span>
									{/if}

									<span
										class="truncate font-mono text-[11px] {isSelected
											? 'font-semibold text-ink'
											: sp.status === 'error'
												? 'font-medium text-status-err'
												: 'text-ink'}"
										title={sp.name}
									>
										{sp.name}
									</span>
								</div>

								{#if row.hasChildren}
									<button
										type="button"
										onclick={(e) => {
											e.stopPropagation();
											toggleNode(sp.span_id);
										}}
										class="flex h-4 w-4 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
										aria-label={isCollapsed ? 'Expand children' : 'Collapse children'}
									>
										{#if isCollapsed}
											<ChevronRight class="h-3 w-3" />
										{:else}
											<ChevronDown class="h-3 w-3" />
										{/if}
									</button>
								{/if}
							</div>

							<!-- Second line: Langfuse own-duration metric + optional bottleneck emphasis + tokens -->
							<div class="mt-0.5 flex items-center gap-1.5 pl-4 font-mono text-[10px] tabular-nums">
								<span
									class="{sp.status === 'error'
										? 'font-medium text-status-err'
										: bottleneck
											? 'font-semibold text-ink'
											: 'text-ink-dim'}"
								>
									{formatLatency(row.durationMs)}
								</span>
								{#if rowToks.inputTokens + rowToks.outputTokens > 0}
									<span class="text-ink-dim">
										{formatTokens(rowToks.inputTokens + rowToks.outputTokens)} tok
									</span>
								{/if}
								{#if sp.status === 'error'}
									<span class="rounded border border-status-err/30 bg-status-err/12 px-1 text-[9px] font-medium text-status-err uppercase">
										err
									</span>
								{/if}
							</div>

							<!-- Inline Jaeger bar when in Timeline mode -->
							{#if navMode === 'timeline'}
								<div class="relative mt-1 h-1.5 w-full overflow-hidden rounded-full bg-canvas/90">
									<div
										class="absolute top-0 bottom-0 rounded-full {accent.barClass}"
										style="left: {row.offsetPct}%; width: {Math.max(row.widthPct, 3)}%;"
									></div>
								</div>
							{/if}
						</div>
					{/each}
				</div>
			{/if}
		</div>
	</div>
{/if}
