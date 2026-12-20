<script lang="ts">
	import {
		Activity,
		AlertTriangle,
		ArrowDown,
		ArrowUp,
		ArrowUpRight,
		Check,
		ChevronDown,
		ChevronRight,
		Copy,
		Maximize2,
		Minimize2,
		PanelRightClose,
		PanelRightOpen,
		Terminal
	} from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import type { UsageHarnessKind } from '$lib/types';
	import {
		extractSpanDiagnostics,
		formatCostUsd,
		formatLatency,
		formatTokens,
		formatTraceTimestamp,
		resolveSpanCost,
		resolveSpanTokens,
		spanKindAccent,
		type TraceGroup,
		type TraceSpan,
		type WaterfallRow
	} from '$lib/traces';

	let {
		group,
		row,
		collapsed,
		expandedFull,
		onToggleCollapse,
		onToggleExpandFull,
		onStep,
		onSelectSpan,
		onJumpToSeat
	}: {
		group: TraceGroup | null;
		row: WaterfallRow | null;
		collapsed: boolean;
		expandedFull: boolean;
		onToggleCollapse: () => void;
		onToggleExpandFull: () => void;
		onStep: (delta: number) => void;
		onSelectSpan: (spanId: string) => void;
		onJumpToSeat: (seatId: string) => void;
	} = $props();

	let activeTab = $state<'preview' | 'log' | 'attributes' | 'json'>('preview');
	let ioFormat = $state<'formatted' | 'json'>('formatted');
	let attrQuery = $state('');
	let copiedKey = $state<string | null>(null);
	let collapsedCards = $state<Record<string, boolean>>({});
	let expandedLogSpans = $state<Record<string, boolean>>({});

	let span = $derived<TraceSpan | null>(row?.span ?? null);
	let diagnostics = $derived(extractSpanDiagnostics(span));

	let filteredAttributes = $derived.by(() => {
		const q = attrQuery.trim().toLowerCase();
		if (!q) return diagnostics.flatAttributes;
		return diagnostics.flatAttributes.filter(
			(a) => a.key.toLowerCase().includes(q) || a.value.toLowerCase().includes(q)
		);
	});

	function copyText(key: string, val: string) {
		if (!val) return;
		void navigator.clipboard
			?.writeText(val)
			.then(() => {
				copiedKey = key;
				setTimeout(() => {
					if (copiedKey === key) copiedKey = null;
				}, 1500);
			})
			.catch(() => {});
	}

	function toggleCard(id: string) {
		collapsedCards = { ...collapsedCards, [id]: !collapsedCards[id] };
	}

	function toggleLogSpan(id: string) {
		expandedLogSpans = { ...expandedLogSpans, [id]: !expandedLogSpans[id] };
	}

	function asHarnessKind(raw: string | null | undefined): UsageHarnessKind | null {
		const s = String(raw || '').toLowerCase();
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
		if (s.includes('claude')) return 'claude';
		if (s.includes('codex')) return 'codex';
		if (s.includes('opencode')) return 'opencode';
		if (s.includes('agy') || s.includes('antigravity')) return 'agy';
		if (s.includes('grok')) return 'grok';
		if (s.includes('cursor')) return 'cursor-agent';
		return null;
	}
</script>

{#if collapsed}
	<!-- Collapsible right rail (36px) so user can view table/tree distraction-free -->
	<aside
		data-trace-detail-rail="collapsed"
		class="flex w-9 shrink-0 flex-col items-center border-l border-border-subtle bg-panel/50 py-2 select-none"
	>
		<button
			type="button"
			onclick={onToggleCollapse}
			data-trace-detail-toggle
			class="flex h-7 w-7 items-center justify-center rounded-md text-ink-muted transition-colors hover:bg-hover hover:text-ink"
			title="Expand detail inspector"
			aria-label="Expand detail inspector"
		>
			<PanelRightOpen class="h-3.5 w-3.5" />
		</button>
		<button
			type="button"
			onclick={onToggleCollapse}
			class="mt-3 flex items-center gap-1.5 text-[10px] font-medium tracking-wider text-ink-dim uppercase hover:text-ink"
			style="writing-mode: vertical-rl;"
		>
			<span>Inspector</span>
		</button>
	</aside>
{:else}
	<section
		data-trace-detail-rail="open"
		data-trace-inspector
		class="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden bg-canvas"
	>
		{#if span && row && group}
			{@const sp = span}
			{@const accent = spanKindAccent(sp.kind, sp.status)}
			{@const hKind = asHarnessKind(sp.harness || sp.agent)}
			{@const offsetMs = Math.max(0, row.startMs - group.startMs)}
			{@const spToks = resolveSpanTokens(sp)}
			{@const spCost = resolveSpanCost(sp)}

			<!-- Langfuse Observation Header: Name, Stepper ↑/↓, Expand, Collapse Right Rail -->
			<div class="shrink-0 border-b border-border-subtle bg-panel/60 px-4 pt-2.5 pb-0">
				<div class="flex items-start justify-between gap-2">
					<div class="min-w-0 flex-1 overflow-hidden">
						<div class="flex min-w-0 flex-wrap items-center gap-1.5">
							<span class="shrink-0 rounded border px-1.5 py-0.5 font-mono text-[9.5px] font-semibold uppercase leading-none {accent.badgeClass}">
								{sp.kind}
							</span>
							<span
								class="shrink-0 rounded border px-1.5 py-0.5 font-mono text-[9.5px] font-semibold uppercase leading-none {sp.status === 'error'
									? 'border-status-err/35 bg-status-err/10 text-status-err'
									: sp.status === 'running'
										? 'border-status-warn/35 bg-status-warn/10 text-status-warn'
										: 'border-border-subtle bg-canvas text-ink-muted'}"
							>
								{sp.status}
							</span>
							<span
								class="min-w-0 truncate font-mono text-[10.5px] text-ink-dim tabular-nums"
								title={sp.started_at || undefined}
							>
								{formatTraceTimestamp(row.startMs)}
							</span>
						</div>
						<h3 class="mt-1 break-all font-mono text-sm font-semibold text-ink">
							{sp.name}
						</h3>
					</div>

					<div class="flex shrink-0 items-center gap-1">
						<button
							type="button"
							onclick={() => onStep(-1)}
							class="flex h-6 w-6 items-center justify-center rounded border border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink"
							title="Previous observation (k)"
							aria-label="Previous observation"
						>
							<ArrowUp class="h-3 w-3" />
						</button>
						<button
							type="button"
							onclick={() => onStep(1)}
							class="flex h-6 w-6 items-center justify-center rounded border border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink"
							title="Next observation (j)"
							aria-label="Next observation"
						>
							<ArrowDown class="h-3 w-3" />
						</button>
						<button
							type="button"
							onclick={() => copyText('hdr-span-id', sp.span_id)}
							class="inline-flex h-6 items-center gap-1 rounded border border-border-subtle bg-canvas px-1.5 font-mono text-[10px] text-ink-muted hover:border-border-strong hover:text-ink"
							title="Copy span ID ({sp.span_id})"
						>
							{#if copiedKey === 'hdr-span-id'}
								<Check class="h-3 w-3 text-status-ok" />
							{:else}
								<Copy class="h-3 w-3" />
							{/if}
							<span>ID</span>
						</button>
						<button
							type="button"
							onclick={onToggleExpandFull}
							data-trace-detail-expand
							class="flex h-6 w-6 items-center justify-center rounded border border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink"
							title={expandedFull ? 'Restore split table view' : 'Expand trace detail to full width'}
							aria-label={expandedFull ? 'Restore split table view' : 'Expand trace detail'}
						>
							{#if expandedFull}
								<Minimize2 class="h-3 w-3" />
							{:else}
								<Maximize2 class="h-3 w-3" />
							{/if}
						</button>
						<button
							type="button"
							onclick={onToggleCollapse}
							data-trace-detail-toggle
							class="flex h-6 w-6 items-center justify-center rounded border border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink"
							title="Collapse inspector panel"
							aria-label="Collapse inspector panel"
						>
							<PanelRightClose class="h-3.5 w-3.5" />
						</button>
					</div>
				</div>

				<!-- Langfuse Metadata Badge Strip (Latency, Harness, Tokens, Cost, Seat jump, Trace ID) -->
				<div class="mt-2 flex flex-wrap items-center gap-1.5 font-mono text-[10.5px]">
					<span class="rounded border border-border-subtle bg-canvas px-2 py-0.5 text-ink tabular-nums">
						Latency: <strong>{formatLatency(row.durationMs)}</strong>
					</span>
					{#if sp.machine_label}
						<span class="rounded border border-border-subtle bg-canvas px-2 py-0.5 text-ink-muted">
							{sp.machine_label}
						</span>
					{/if}
					{#if hKind || sp.harness || sp.agent}
						<span class="inline-flex items-center gap-1 rounded border border-border-subtle bg-canvas px-2 py-0.5 text-ink">
							{#if hKind}
								<HarnessIcon harness={hKind} class="h-3 w-3 text-ink-muted" />
							{/if}
							<span>{sp.harness || sp.agent}</span>
						</span>
					{/if}
					{#if spToks.inputTokens + spToks.outputTokens > 0}
						<span class="rounded border border-border-subtle bg-canvas px-2 py-0.5 text-ink tabular-nums">
							{formatTokens(spToks.inputTokens)} in → {formatTokens(spToks.outputTokens)} out
							{#if spToks.cacheReadTokens > 0}
								<span class="text-ink-dim">({formatTokens(spToks.cacheReadTokens)} cached)</span>
							{/if}
						</span>
					{/if}
					{#if spCost.costUsd > 0}
						<span
							class="rounded border border-border-subtle bg-canvas px-2 py-0.5 text-ink tabular-nums"
							title={spCost.estimated && spCost.pricing
								? `Estimated via ${spCost.pricing.label} ($${spCost.pricing.input} in / $${spCost.pricing.cacheRead} cached / $${spCost.pricing.output} out per 1M)`
								: 'Reported by harness / daemon'}
						>
							{formatCostUsd(spCost.costUsd)}{spCost.estimated ? ' est.' : ''}
						</span>
					{/if}
					{#if sp.seat_id}
						<button
							type="button"
							onclick={() => onJumpToSeat(sp.seat_id!)}
							data-trace-seat-jump
							class="inline-flex items-center gap-1 rounded border border-border-strong bg-elevated px-2 py-0.5 text-ink transition-colors hover:bg-hover"
							title="Jump to pane {sp.seat_id}"
						>
							<Terminal class="h-3 w-3 text-ink-muted" />
							<span>Seat: {sp.seat_id}</span>
							<ArrowUpRight class="h-2.5 w-2.5 text-ink-dim" />
						</button>
					{/if}
					<button
						type="button"
						onclick={() => copyText('meta-tid', sp.trace_id)}
						class="inline-flex items-center gap-1 rounded border border-border-subtle bg-canvas px-2 py-0.5 text-ink-muted hover:border-border-strong hover:text-ink"
						title="Copy Trace ID ({sp.trace_id})"
					>
						<span>Trace: {sp.trace_id.slice(0, 12)}</span>
						{#if copiedKey === 'meta-tid'}
							<Check class="h-2.5 w-2.5 text-status-ok" />
						{:else}
							<Copy class="h-2.5 w-2.5 text-ink-dim" />
						{/if}
					</button>
				</div>

				<!-- Prominent Error Callout -->
				{#if diagnostics.errorMessage}
					<div
						data-trace-error-callout
						class="mt-2.5 rounded-md border border-status-err/35 bg-status-err/10 p-2.5 text-[11px] text-status-err"
					>
						<div class="flex items-center justify-between gap-2 font-medium">
							<span class="inline-flex items-center gap-1.5">
								<AlertTriangle class="h-3.5 w-3.5 shrink-0" />
								<span>Error Output</span>
							</span>
							<button
								type="button"
								onclick={() => copyText('err-msg', diagnostics.errorMessage || '')}
								class="rounded px-1.5 py-0.5 text-[10px] hover:bg-status-err/15"
							>
								{copiedKey === 'err-msg' ? 'Copied' : 'Copy'}
							</button>
						</div>
						<pre class="mt-1 max-h-28 overflow-auto whitespace-pre-wrap break-words font-mono text-[10.5px] leading-relaxed">{diagnostics.errorMessage}</pre>
					</div>
				{/if}

				<!-- Langfuse Tabs Bar: Preview | Logs | Attributes | JSON -->
				<div class="mt-2.5 flex items-center gap-3 overflow-x-auto text-xs">
					{#each [
						{ id: 'preview', label: 'Preview' },
						{ id: 'log', label: 'Logs', count: group.spanCount },
						{ id: 'attributes', label: 'Attributes', count: diagnostics.flatAttributes.length },
						{ id: 'json', label: 'JSON' }
					] as t (t.id)}
						<button
							type="button"
							onclick={() => (activeTab = t.id as typeof activeTab)}
							data-trace-inspector-tab={t.id}
							class="relative inline-flex shrink-0 items-center gap-1 whitespace-nowrap pb-2 font-medium transition-colors {activeTab === t.id
								? 'text-ink'
								: 'text-ink-dim hover:text-ink'}"
						>
							<span>{t.label}</span>
							{#if t.count !== undefined && t.count > 0}
								<span class="rounded-full bg-elevated px-1.5 py-0.5 font-mono text-[9.5px] leading-none text-ink-muted">
									{t.count}
								</span>
							{/if}
							{#if activeTab === t.id}
								<span class="absolute inset-x-0 bottom-0 h-[2px] rounded-full bg-ink"></span>
							{/if}
						</button>
					{/each}
				</div>
			</div>

			<!-- Tab Body -->
			<div class="min-h-0 flex-1 overflow-y-auto overscroll-contain p-3.5 text-xs">
				{#if activeTab === 'preview'}
					<div class="flex flex-col gap-3">
						{#if diagnostics.inputs.length > 0 || diagnostics.outputs.length > 0}
							<div class="flex items-center justify-between">
								<span class="text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
									Input / Output
								</span>
								<div class="inline-flex items-center rounded border border-border-subtle bg-panel/60 p-0.5 text-[10px]">
									<button
										type="button"
										onclick={() => (ioFormat = 'formatted')}
										class="rounded px-1.5 py-0.5 transition-colors {ioFormat === 'formatted'
											? 'bg-elevated font-medium text-ink'
											: 'text-ink-dim hover:text-ink'}"
									>
										Formatted
									</button>
									<button
										type="button"
										onclick={() => (ioFormat = 'json')}
										class="rounded px-1.5 py-0.5 transition-colors {ioFormat === 'json'
											? 'bg-elevated font-medium text-ink'
											: 'text-ink-dim hover:text-ink'}"
									>
										JSON
									</button>
								</div>
							</div>
						{/if}
						<!-- Langfuse Input Cards (collapsible!) -->
						{#each diagnostics.inputs as item (item.label)}
							{@const cardKey = `in:${item.label}`}
							{@const isFolded = Boolean(collapsedCards[cardKey])}
							<div class="overflow-hidden rounded-lg border border-border-subtle bg-panel/40">
								<div class="flex items-center justify-between border-b border-border-subtle/80 bg-panel/70 px-3 py-1.5">
									<button
										type="button"
										onclick={() => toggleCard(cardKey)}
										class="flex items-center gap-1.5 text-[11px] font-semibold text-ink"
									>
										{#if isFolded}
											<ChevronRight class="h-3.5 w-3.5 text-ink-dim" />
										{:else}
											<ChevronDown class="h-3.5 w-3.5 text-ink-dim" />
										{/if}
										<span>Input</span>
										<span class="font-mono text-[10px] font-normal text-ink-dim">· {item.label}</span>
									</button>
									<button
										type="button"
										onclick={() => copyText(cardKey, item.value)}
										class="inline-flex items-center gap-1 rounded px-1.5 py-0.5 font-mono text-[10px] text-ink-dim hover:bg-hover hover:text-ink"
									>
										{#if copiedKey === cardKey}
											<Check class="h-3 w-3 text-status-ok" />
										{:else}
											<Copy class="h-3 w-3" />
										{/if}
									</button>
								</div>
								{#if !isFolded}
									<pre class="max-h-72 overflow-auto bg-canvas/70 p-3 font-mono text-[11.5px] leading-relaxed whitespace-pre-wrap break-words text-ink">{ioFormat === 'json' && !item.isJson ? JSON.stringify(item.value, null, 2) : item.value}</pre>
								{/if}
							</div>
						{/each}

						<!-- Output Cards (calm Lattice tonal elevation; muted rose only on error) -->
						{#each diagnostics.outputs as item (item.label)}
							{@const cardKey = `out:${item.label}`}
							{@const isFolded = Boolean(collapsedCards[cardKey])}
							<div
								class="overflow-hidden rounded-lg border {sp.status === 'error'
									? 'border-status-err/35 bg-status-err/[0.05]'
									: 'border-border-strong/80 bg-elevated/45'}"
							>
								<div
									class="flex items-center justify-between border-b px-3 py-1.5 {sp.status === 'error'
										? 'border-status-err/25 bg-status-err/[0.08]'
										: 'border-border-subtle bg-elevated/80'}"
								>
									<button
										type="button"
										onclick={() => toggleCard(cardKey)}
										class="flex items-center gap-1.5 text-[11px] font-semibold text-ink"
									>
										{#if isFolded}
											<ChevronRight class="h-3.5 w-3.5 text-ink-dim" />
										{:else}
											<ChevronDown class="h-3.5 w-3.5 text-ink-dim" />
										{/if}
										<span>Output</span>
										<span class="font-mono text-[10px] font-normal text-ink-dim">· {item.label}</span>
									</button>
									<button
										type="button"
										onclick={() => copyText(cardKey, item.value)}
										class="inline-flex items-center gap-1 rounded px-1.5 py-0.5 font-mono text-[10px] text-ink-dim hover:bg-hover hover:text-ink"
									>
										{#if copiedKey === cardKey}
											<Check class="h-3 w-3 text-status-ok" />
										{:else}
											<Copy class="h-3 w-3" />
										{/if}
									</button>
								</div>
								{#if !isFolded}
									<pre class="max-h-80 overflow-auto p-3 font-mono text-[11.5px] leading-relaxed whitespace-pre-wrap break-words text-ink">{ioFormat === 'json' && !item.isJson ? JSON.stringify(item.value, null, 2) : item.value}</pre>
								{/if}
							</div>
						{/each}

						<!-- Timing Position Card -->
						<div class="rounded-lg border border-border-subtle bg-panel/35 p-3">
							<div class="flex items-center justify-between font-mono text-[10px]">
								<span class="font-sans text-[10.5px] font-semibold text-ink-muted">Timing in Trace</span>
								<span class="text-ink-dim tabular-nums">
									+{formatLatency(offsetMs)} offset · {formatLatency(row.durationMs)} / {formatLatency(group.totalLatencyMs)}
								</span>
							</div>
							<div class="relative mt-2 h-2 w-full overflow-hidden rounded-full bg-canvas">
								<div
									class="absolute top-0 bottom-0 rounded-full {accent.barClass}"
									style="left: {row.offsetPct}%; width: {Math.max(row.widthPct, 4)}%;"
								></div>
							</div>
						</div>

						<!-- Collapsible Metadata / Attributes Card -->
						<div class="overflow-hidden rounded-lg border border-border-subtle bg-panel/35">
							<div class="flex items-center justify-between border-b border-border-subtle/80 bg-panel/60 px-3 py-1.5">
								<button
									type="button"
									onclick={() => toggleCard('meta')}
									class="flex items-center gap-1.5 text-[11px] font-semibold text-ink"
								>
									{#if collapsedCards.meta}
										<ChevronRight class="h-3.5 w-3.5 text-ink-dim" />
									{:else}
										<ChevronDown class="h-3.5 w-3.5 text-ink-dim" />
									{/if}
									<span>Metadata</span>
									<span class="font-mono text-[10px] font-normal text-ink-dim">
										({diagnostics.flatAttributes.length})
									</span>
								</button>
								<button
									type="button"
									onclick={() => copyText('meta-json', JSON.stringify(sp.attributes ?? {}, null, 2))}
									class="rounded border border-border-subtle bg-canvas px-1.5 py-0.5 font-mono text-[10px] text-ink-dim hover:text-ink"
								>
									{copiedKey === 'meta-json' ? 'Copied' : 'Copy JSON'}
								</button>
							</div>
							{#if !collapsedCards.meta}
								{#if diagnostics.flatAttributes.length === 0}
									<div class="p-3 text-[11px] text-ink-dim">No metadata attributes attached.</div>
								{:else}
									<div class="divide-y divide-border-subtle/60 bg-canvas/60 font-mono text-[11px]">
										{#each diagnostics.flatAttributes as attr (attr.key)}
											<div class="flex items-start justify-between gap-3 px-3 py-1.5">
												<span class="shrink-0 text-ink-muted">{attr.key}</span>
												<div class="flex min-w-0 items-start gap-1.5">
													<span class="break-all text-right text-ink">
														{attr.typeTag === 'str' ? `"${attr.value}"` : attr.value}
													</span>
													<span class="shrink-0 rounded border border-border-subtle bg-panel px-1 py-0.5 text-[9px] leading-none text-ink-dim">
														{attr.typeTag}
													</span>
												</div>
											</div>
										{/each}
									</div>
								{/if}
							{/if}
						</div>
					</div>
				{:else if activeTab === 'log'}
					<!-- Langfuse TraceLogView: Chronological execution log of all spans in the trace -->
					<div class="flex flex-col gap-1.5" data-trace-log-view>
						<div class="flex items-center justify-between font-mono text-[10px] text-ink-dim">
							<span>CHRONOLOGICAL EXECUTION LOG ({group.spanCount} SPANS)</span>
							<span>Total {formatLatency(group.totalLatencyMs)}</span>
						</div>
						<div class="divide-y divide-border-subtle rounded-lg border border-border-subtle bg-panel/30">
							{#each group.rows as r (r.span.span_id)}
								{@const d = extractSpanDiagnostics(r.span)}
								{@const isOpen = Boolean(expandedLogSpans[r.span.span_id]) || r.span.status === 'error'}
								{@const isCur = r.span.span_id === sp.span_id}
								{@const rAcc = spanKindAccent(r.span.kind, r.span.status)}
								<div class="p-2.5 {isCur ? 'bg-elevated/65' : ''}">
									<div class="flex items-center justify-between gap-2">
										<button
											type="button"
											onclick={() => {
												onSelectSpan(r.span.span_id);
												toggleLogSpan(r.span.span_id);
											}}
											class="flex min-w-0 flex-1 items-center gap-1.5 text-left"
											style="padding-left: {Math.min(r.depth, 5) * 14}px;"
										>
											{#if isOpen}
												<ChevronDown class="h-3 w-3 shrink-0 text-ink-dim" />
											{:else}
												<ChevronRight class="h-3 w-3 shrink-0 text-ink-dim" />
											{/if}
											<span class="rounded border px-1 py-0.5 font-mono text-[9px] uppercase leading-none {rAcc.badgeClass}">
												{r.span.kind}
											</span>
											<span class="truncate font-mono text-[11.5px] font-medium {r.span.status === 'error' ? 'text-status-err' : 'text-ink'}">
												{r.span.name}
											</span>
										</button>
										<span class="shrink-0 font-mono text-[10.5px] text-ink-muted tabular-nums">
											{formatLatency(r.durationMs)}
										</span>
									</div>
									{#if isOpen}
										<div class="mt-2 flex flex-col gap-1.5 pl-5">
											{#if d.errorMessage}
												<pre class="rounded border border-status-err/35 bg-status-err/10 p-2 font-mono text-[10.5px] whitespace-pre-wrap text-status-err">{d.errorMessage}</pre>
											{/if}
											{#each d.inputs as inp (inp.label)}
												<div class="rounded border border-border-subtle bg-canvas p-2">
													<div class="font-mono text-[9.5px] text-ink-dim uppercase">Input · {inp.label}</div>
													<pre class="mt-0.5 max-h-32 overflow-auto font-mono text-[10.5px] whitespace-pre-wrap text-ink">{inp.value}</pre>
												</div>
											{/each}
											{#each d.outputs as outp (outp.label)}
												<div class="rounded border border-border-strong/70 bg-elevated/45 p-2">
													<div class="font-mono text-[9.5px] text-ink-dim uppercase">Output · {outp.label}</div>
													<pre class="mt-0.5 max-h-32 overflow-auto font-mono text-[10.5px] whitespace-pre-wrap text-ink">{outp.value}</pre>
												</div>
											{/each}
										</div>
									{/if}
								</div>
							{/each}
						</div>
					</div>
				{:else if activeTab === 'attributes'}
					<div class="flex flex-col gap-2">
						<input
							type="text"
							bind:value={attrQuery}
							placeholder="Filter attributes…"
							class="h-7 w-full rounded-md border border-border-subtle bg-panel/60 px-2.5 text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
						/>
						{#if filteredAttributes.length === 0}
							<div class="py-8 text-center text-ink-dim">No matching attributes.</div>
						{:else}
							<div class="divide-y divide-border-subtle rounded-lg border border-border-subtle bg-panel/30 font-mono text-[11px]">
								{#each filteredAttributes as attr (attr.key)}
									<div class="group flex items-start justify-between gap-2 px-3 py-1.5">
										<span class="shrink-0 text-ink-muted">{attr.key}</span>
										<div class="flex min-w-0 items-start gap-1.5">
											<span class="break-all text-right text-ink">
												{attr.typeTag === 'str' ? `"${attr.value}"` : attr.value}
											</span>
											<span class="shrink-0 rounded border border-border-subtle bg-canvas px-1 py-0.5 text-[9px] leading-none text-ink-dim">
												{attr.typeTag}
											</span>
											<button
												type="button"
												onclick={() => copyText(`at-${attr.key}`, attr.value)}
												class="mt-0.5 shrink-0 text-ink-dim opacity-0 transition-opacity group-hover:opacity-100 hover:text-ink"
												title="Copy value"
											>
												{#if copiedKey === `at-${attr.key}`}
													<Check class="h-3 w-3 text-status-ok" />
												{:else}
													<Copy class="h-3 w-3" />
												{/if}
											</button>
										</div>
									</div>
								{/each}
							</div>
						{/if}
					</div>
				{:else}
					<div class="flex flex-col gap-2">
						<div class="flex items-center justify-between">
							<span class="text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
								Raw Observation JSON
							</span>
							<button
								type="button"
								onclick={() => copyText('raw-json', JSON.stringify(sp, null, 2))}
								class="inline-flex items-center gap-1 rounded border border-border-subtle bg-panel px-2 py-0.5 font-mono text-[10px] text-ink-muted hover:text-ink"
							>
								{#if copiedKey === 'raw-json'}
									<Check class="h-3 w-3 text-status-ok" />
								{:else}
									<Copy class="h-3 w-3" />
								{/if}
								<span>Copy JSON</span>
							</button>
						</div>
						<pre
							data-trace-attributes-json
							class="overflow-auto rounded-lg border border-border-subtle bg-panel/40 p-3 font-mono text-[11px] leading-relaxed text-ink">{JSON.stringify(sp, null, 2)}</pre>
					</div>
				{/if}
			</div>
		{:else}
			<div class="flex flex-1 flex-col items-center justify-center gap-2 p-6 text-center text-xs text-ink-dim">
				<Activity class="h-5 w-5 opacity-50" />
				<span>Select a trace or observation to inspect details.</span>
			</div>
		{/if}
	</section>
{/if}
