<script lang="ts">
	import { ChevronDown, ChevronUp, X } from 'lucide-svelte';
	import {
		buildOutlierBuckets,
		formatLatency,
		type OutlierMetricKey,
		type TraceGroup
	} from '$lib/traces';

	let {
		groups,
		collapsed,
		onToggleCollapse,
		selectedRange,
		onSelectRange
	}: {
		groups: TraceGroup[];
		collapsed: boolean;
		onToggleCollapse: () => void;
		selectedRange: { startMs: number; endMs: number } | null;
		onSelectRange: (range: { startMs: number; endMs: number } | null) => void;
	} = $props();

	let metric = $state<OutlierMetricKey>('count');
	let hoveredIndex = $state<number | null>(null);

	let series = $derived(buildOutlierBuckets(groups, metric, 34));
	let hoveredBucket = $derived(
		hoveredIndex !== null ? series.buckets[hoveredIndex] ?? null : null
	);

	function formatMetricVal(val: number): string {
		if (metric === 'latency') return formatLatency(val);
		return String(val);
	}
</script>

<div
	data-trace-outlier-strip
	class="shrink-0 border-b border-border-subtle bg-panel/30 select-none"
>
	<div class="flex h-7 items-center justify-between px-3 text-[10.5px]">
		<div class="flex items-center gap-2">
			<select
				bind:value={metric}
				aria-label="Histogram metric"
				class="rounded bg-transparent font-medium text-ink focus:outline-none"
			>
				<option value="count">Count</option>
				<option value="latency">Max Latency</option>
				<option value="errors">Errors</option>
			</select>

			{#if hoveredBucket}
				<span class="font-mono text-[10px] text-ink-muted tabular-nums">
					{hoveredBucket.label} · {formatMetricVal(hoveredBucket.value)}
					{#if metric === 'count' && hoveredBucket.errorCount > 0}
						<span class="text-status-err">({hoveredBucket.errorCount} err)</span>
					{/if}
				</span>
			{:else if selectedRange}
				<span class="inline-flex items-center gap-1 rounded-full border border-border-strong bg-elevated px-2 py-0.5 font-mono text-[9.5px] text-ink">
					<span>Time bucket active</span>
					<button
						type="button"
						onclick={() => onSelectRange(null)}
						class="text-ink-dim hover:text-ink"
						aria-label="Clear time bucket filter"
					>
						<X class="h-2.5 w-2.5" />
					</button>
				</span>
			{:else if series.maxValue > 0}
				<span class="font-mono text-[10px] text-ink-dim tabular-nums">
					peak {formatMetricVal(series.maxValue)}
				</span>
			{/if}
		</div>

		<button
			type="button"
			onclick={onToggleCollapse}
			data-trace-histogram-toggle
			class="inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-[10px] text-ink-dim hover:bg-hover hover:text-ink"
			title={collapsed ? 'Expand activity chart' : 'Collapse activity chart'}
		>
			<span>{collapsed ? 'Chart' : 'Hide'}</span>
			{#if collapsed}
				<ChevronDown class="h-3 w-3" />
			{:else}
				<ChevronUp class="h-3 w-3" />
			{/if}
		</button>
	</div>

	{#if !collapsed && series.buckets.length > 0}
		<div class="px-3 pb-2">
			<div class="relative flex h-12 items-end gap-[2px] border-b border-border-subtle/80 pt-1">
				<!-- Faint horizontal guide -->
				<div class="pointer-events-none absolute inset-x-0 top-1/2 border-t border-dashed border-border-subtle/60"></div>
				{#each series.buckets as b (b.index)}
					{@const isSelected =
						selectedRange &&
						selectedRange.startMs === b.startMs &&
						selectedRange.endMs === b.endMs}
					<button
						type="button"
						onmouseenter={() => (hoveredIndex = b.index)}
						onmouseleave={() => {
							if (hoveredIndex === b.index) hoveredIndex = null;
						}}
						onclick={() => {
							if (b.value <= 0) return;
							if (isSelected) onSelectRange(null);
							else onSelectRange({ startMs: b.startMs, endMs: b.endMs });
						}}
						aria-label="{b.label}: {formatMetricVal(b.value)}"
						class="group relative flex h-full min-w-0 flex-1 items-end {b.value > 0
							? 'cursor-pointer'
							: 'cursor-default'}"
					>
						{#if b.heightPct > 0}
							<span
								class="block w-full rounded-t-[2px] transition-opacity {isSelected
									? 'bg-ink'
									: metric === 'errors' || b.errorCount > 0
										? 'bg-status-err/75 group-hover:bg-status-err'
										: 'bg-ink/35 group-hover:bg-ink/65'}"
								style="height: {b.heightPct}%;"
							></span>
						{/if}
					</button>
				{/each}
			</div>
			<div class="mt-1 flex items-center justify-between font-mono text-[9.5px] text-ink-dim tabular-nums">
				<span>{series.buckets[0]?.label ?? ''}</span>
				<span>{series.buckets[Math.floor(series.buckets.length / 2)]?.label ?? ''}</span>
				<span>{series.buckets[series.buckets.length - 1]?.label ?? ''}</span>
			</div>
		</div>
	{/if}
</div>
