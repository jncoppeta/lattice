<script lang="ts">
	import { RefreshCw } from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import { latticeSettings } from '$lib/state/settings.svelte';
	import {
		HIGH_USAGE_PERCENT,
		formatCredits,
		formatResetAt,
		formatResetIn,
		formatUpdatedAgo,
		pickGlanceWindow,
		problemMessage,
		shownPercent,
		shownText,
		startedOver,
		windowLabel,
		type UsageDisplayMode
	} from '$lib/usage-format';
	import type { UsageReport } from '$lib/types';

	let {
		open,
		onClose
	}: {
		open: boolean;
		onClose: () => void;
	} = $props();

	const CLIENT_STALE_MS = 20_000;
	const LIVE_POLL_MS = 25_000;

	let hostOverride = $state<string | null>(null);
	let connectedHosts = $derived(
		lattice.computers.filter((c) => c.isLocal || c.status === 'connected')
	);
	let activeCompId = $derived.by(() => {
		if (hostOverride && connectedHosts.some((h) => h.id === hostOverride)) {
			return hostOverride;
		}
		return lattice.activeWorkspace?.computerId || lattice.activeComputerId || 'local';
	});
	let activeHost = $derived(lattice.computerById(activeCompId));
	let countMode = $derived<UsageDisplayMode>(
		latticeSettings.data.showUsage === 'left' ? 'left' : 'used'
	);
	let report = $derived<UsageReport | null>(lattice.usageByComputer[activeCompId] ?? null);
	let loading = $derived(Boolean(lattice.usageRefreshing[activeCompId]));
	let loadError = $derived<string | null>(lattice.usageErrorByComputer[activeCompId] ?? null);
	let now = $state(Date.now());
	let rootEl: HTMLDivElement | null = null;

	function setCountMode(next: UsageDisplayMode) {
		latticeSettings.update('showUsage', next);
	}

	async function fetchUsage(forceRefresh = false) {
		await lattice.refreshUsage(activeCompId, forceRefresh);
		now = Date.now();
	}

	$effect(() => {
		if (!open) return;
		const compId = activeCompId;
		now = Date.now();
		const existing = lattice.usageByComputer[compId];
		const serverTs = existing?.server_time ? Date.parse(existing.server_time) : 0;
		const isEmpty = !existing || (existing.providers.length === 0 && existing.installed_harnesses.length === 0);
		if (isEmpty || !Number.isFinite(serverTs) || now - serverTs >= CLIENT_STALE_MS) {
			void lattice.refreshUsage(compId, false);
		}
		const tick = setInterval(() => {
			now = Date.now();
		}, 5_000);
		const poll = setInterval(() => {
			if (typeof document !== 'undefined' && document.visibilityState !== 'visible') return;
			void lattice.refreshUsage(compId, false);
		}, LIVE_POLL_MS);
		return () => {
			clearInterval(tick);
			clearInterval(poll);
		};
	});

	$effect(() => {
		if (!open || typeof document === 'undefined') return;
		const onPointerDown = (ev: PointerEvent) => {
			const target = ev.target as HTMLElement | null;
			if (!target) return;
			if (rootEl?.contains(target)) return;
			if (target.closest('[data-usage-metrics-btn]')) return;
			onClose();
		};
		const onKeyDown = (ev: KeyboardEvent) => {
			if (ev.key === 'Escape') {
				ev.stopPropagation();
				onClose();
			}
		};
		document.addEventListener('pointerdown', onPointerDown, true);
		document.addEventListener('keydown', onKeyDown, true);
		return () => {
			document.removeEventListener('pointerdown', onPointerDown, true);
			document.removeEventListener('keydown', onKeyDown, true);
		};
	});

	function bindRoot(el: HTMLDivElement) {
		rootEl = el;
		return () => {
			if (rootEl === el) rootEl = null;
		};
	}

	let visibleProviders = $derived.by(() => {
		const hidden = latticeSettings.data.hiddenUsageProviders || [];
		return (report?.providers ?? []).filter((p) => !hidden.includes(p.id) && !hidden.includes(p.key));
	});

	let installedWithoutUsage = $derived(
		(report?.installed_harnesses ?? []).filter((h) => h.installed && !h.has_usage)
	);

	let hasReportData = $derived(
		Boolean(report && (visibleProviders.length > 0 || report.installed_harnesses.length > 0))
	);

	let updatedAgoText = $derived(formatUpdatedAgo(report?.server_time, now));
</script>

{#if open}
	<div
		{@attach bindRoot}
		role="dialog"
		aria-label="Usage Metrics"
		data-usage-metrics-popover
		class="absolute inset-x-2 bottom-11 z-50 flex max-h-[min(78dvh,640px)] flex-col overflow-y-auto overscroll-contain rounded-lg border border-border-strong bg-elevated text-xs shadow-2xl"
	>
		<!-- Popover header -->
		<header class="sticky top-0 z-10 flex flex-col gap-1.5 bg-elevated px-3 py-2.5">
			<div class="flex items-center justify-between gap-2">
				<span class="whitespace-nowrap text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
					Usage Metrics
				</span>
				<div class="flex shrink-0 items-center gap-1.5">
					<div
						class="inline-flex items-center rounded border border-border-subtle bg-panel p-0.5 text-[10px]"
						role="group"
						aria-label="Quota display mode"
					>
						<button
							type="button"
							onclick={() => setCountMode('used')}
							data-usage-mode="used"
							class="rounded px-1.5 py-0.5 leading-none transition-colors {countMode === 'used'
								? 'bg-elevated font-medium text-ink'
								: 'text-ink-dim hover:text-ink'}"
						>
							Used
						</button>
						<button
							type="button"
							onclick={() => setCountMode('left')}
							data-usage-mode="left"
							class="rounded px-1.5 py-0.5 leading-none transition-colors {countMode === 'left'
								? 'bg-elevated font-medium text-ink'
								: 'text-ink-dim hover:text-ink'}"
						>
							Left
						</button>
					</div>
					<button
						type="button"
						onclick={() => void fetchUsage(true)}
						aria-label="Refresh usage metrics"
						aria-busy={loading}
						title="Refresh usage metrics"
						data-usage-refresh-btn
						class="flex h-6 w-6 items-center justify-center rounded text-ink-dim transition-colors hover:bg-hover hover:text-ink"
					>
						<RefreshCw class="h-3.5 w-3.5 {loading ? 'animate-spin' : ''}" />
					</button>
				</div>
			</div>
			{#if connectedHosts.length > 1 || (updatedAgoText && hasReportData)}
				<div class="flex items-center justify-between gap-2 font-mono text-[10px] text-ink-dim">
					{#if connectedHosts.length > 1}
						<div class="flex min-w-0 flex-wrap items-center gap-1" role="group" aria-label="Usage host">
							{#each connectedHosts as host (host.id)}
								<button
									type="button"
									onclick={() => {
										hostOverride = host.id;
										void lattice.refreshUsage(host.id, false);
									}}
									data-usage-host={host.id}
									class="truncate rounded border px-1.5 py-0.5 leading-none transition-colors {activeCompId === host.id
										? 'border-border-strong bg-panel font-medium text-ink'
										: 'border-transparent text-ink-dim hover:border-border-subtle hover:text-ink'}"
								>
									{host.label}
								</button>
							{/each}
						</div>
					{:else if activeHost}
						<span class="truncate">{activeHost.label}</span>
					{:else}
						<span></span>
					{/if}
					{#if updatedAgoText && hasReportData}
						<span
							data-usage-freshness
							class="shrink-0 text-ink-dim/85"
							title="Background-synced automatically every 30 seconds"
						>
							{updatedAgoText}
						</span>
					{/if}
				</div>
			{/if}
		</header>

		<!-- Session summary strip (clean horizontal separator) -->
		<section
			aria-label="Session overview"
			data-usage-session-section
			class="border-t border-border-subtle px-3 py-2.5"
		>
			<div class="grid grid-cols-2 gap-x-4 gap-y-1.5 font-mono text-[11px]">
				<div class="flex items-center justify-between gap-2">
					<span class="text-ink-dim">Target</span>
					<span class="truncate text-ink">{lattice.activeTargetCode}</span>
				</div>
				<div class="flex items-center justify-between gap-2">
					<span class="text-ink-dim">Viewers</span>
					<span class="tabular-nums text-ink">{lattice.viewers.length}</span>
				</div>
				<div class="flex items-center justify-between gap-2">
					<span class="text-ink-dim">Agents</span>
					<span class="tabular-nums text-ink">{lattice.agents.length}</span>
				</div>
				<div class="flex items-center justify-between gap-2">
					<span class="text-ink-dim">Working</span>
					<span class="tabular-nums text-ink">{lattice.workingAgentsCount}</span>
				</div>
			</div>
		</section>

		<!-- Loading / Error states -->
		{#if !hasReportData && loading}
			<div class="border-t border-border-subtle px-3 py-4 text-center text-[11px] text-ink-dim">
				Checking installed harnesses &amp; usage…
			</div>
		{:else if loadError && !hasReportData}
			<div class="border-t border-border-subtle px-3 py-3 text-[11px] text-status-warn">
				{loadError}
			</div>
		{:else if report && report.providers.length === 0 && installedWithoutUsage.length === 0}
			<div class="border-t border-border-subtle px-3 py-3 text-[11px] text-ink-dim">
				No signed-in coding harnesses detected on this host.
			</div>
		{/if}

		<!-- Per-harness usage providers, cleanly separated by horizontal dividers -->
		{#if report && visibleProviders.length > 0}
			{#each visibleProviders as provider (provider.key)}
				{@const prob = problemMessage(provider)}
				{@const glanceWin = pickGlanceWindow(provider.windows, latticeSettings.data.usageGlance)}
				{@const orderedWindows = glanceWin
					? [glanceWin, ...provider.windows.filter((w) => w !== glanceWin)]
					: provider.windows}
				<section
					aria-label={provider.account ? `${provider.name} · ${provider.account}` : provider.name}
					data-usage-provider={provider.id}
					class="flex flex-col gap-2 border-t border-border-subtle px-3 py-2.5"
				>
					<!-- Provider header -->
					<header class="flex min-w-0 items-center gap-1.5">
						<HarnessIcon harness={provider.harness} class="h-3.5 w-3.5 shrink-0 text-ink" />
						<span class="shrink-0 text-[12px] font-semibold text-ink">{provider.name}</span>
						{#if provider.plan}
							<span
								class="inline-flex h-4 shrink-0 items-center rounded-full border border-border-strong bg-panel px-1.5 font-mono text-[9.5px] leading-none text-ink-muted capitalize"
							>
								{provider.plan}
							</span>
						{/if}
						{#if provider.account}
							<span
								class="min-w-0 flex-1 truncate text-right text-[10px] text-ink-dim"
								title={provider.account}
							>
								{provider.account}
							</span>
						{/if}
					</header>

					{#if prob}
						<p
							class="m-0 text-[11px] leading-snug {provider.problem === 'expired' || provider.problem === 'failed'
								? 'text-status-warn'
								: 'text-ink-dim'}"
						>
							{prob}
						</p>
					{/if}

					<!-- Quota window rows (Session / Daily / Weekly / Monthly / model scopes) -->
					{#if orderedWindows.length > 0 || provider.credits || provider.resets}
						<div class="flex flex-col gap-2.5" data-usage-rows={provider.id}>
							{#each orderedWindows as win, idx (idx)}
								{@const over = startedOver(win, now)}
								{@const high = !over && win.used_percent >= HIGH_USAGE_PERCENT}
								{@const fill = shownPercent(win, countMode, now)}
								{@const label = windowLabel(win)}
								{@const valueText = shownText(win, countMode, now)}
								{@const resetIn = formatResetIn(win.resets_at, now)}
								{@const isGlance = glanceWin === win}
								<div class="flex flex-col gap-1" data-usage-window={win.kind} data-usage-glance={isGlance ? 'true' : undefined}>
									<div class="flex items-baseline justify-between gap-2 text-[11px]">
										<span class="min-w-0 break-words {isGlance ? 'font-medium text-ink' : 'text-ink-muted'}">{label}</span>
										<span
											class="shrink-0 font-mono text-[11px] font-medium tabular-nums {over
												? 'text-ink-dim'
												: high
													? 'text-status-warn'
													: 'text-ink'}"
										>
											{valueText}
										</span>
									</div>
									<div
										class="h-1 w-full overflow-hidden rounded-full bg-border-strong"
										role="meter"
										aria-label={label}
										aria-valuemin={0}
										aria-valuemax={100}
										aria-valuenow={fill}
										aria-valuetext={valueText}
									>
										<div
											class="h-full rounded-full transition-[width] duration-200 {over
												? 'bg-ink-dim/40'
												: high
													? 'bg-status-warn'
													: 'bg-ink-muted'}"
											style="width: {fill > 0 ? `max(4px, ${fill}%)` : '0%'};"
										></div>
									</div>
									{#if over}
										<span class="text-[10px] leading-tight text-ink-dim">Reset since last read</span>
									{:else if resetIn}
										<span
											class="text-[10px] leading-tight text-ink-dim"
											title={formatResetAt(win.resets_at)}
										>
											Resets in {resetIn}
										</span>
									{/if}
								</div>
							{/each}

							{#if provider.credits}
								{@const cUsed = provider.credits.kind === 'spend' ? (provider.credits.used_percent ?? null) : null}
								{@const cVal = cUsed === null ? null : countMode === 'left' ? Math.round((100 - cUsed) * 10) / 10 : cUsed}
								{@const cHigh = cUsed !== null && cUsed >= HIGH_USAGE_PERCENT}
								{@const cText = formatCredits(provider.credits)}
								<div class="flex flex-col gap-1">
									<div class="flex items-baseline justify-between gap-2 text-[11px]">
										<span class="text-ink-muted">
											{provider.credits.kind === 'spend' ? 'Usage credits' : 'Credits'}
										</span>
										<span class="font-mono text-[11px] font-medium tabular-nums {cHigh ? 'text-status-warn' : 'text-ink'}">
											{cText}
										</span>
									</div>
									{#if cVal !== null}
										<div class="h-1 w-full overflow-hidden rounded-full bg-border-strong">
											<div
												class="h-full rounded-full {cHigh ? 'bg-status-warn' : 'bg-ink-muted'}"
												style="width: {cVal > 0 ? `max(4px, ${cVal}%)` : '0%'};"
											></div>
										</div>
									{/if}
								</div>
							{/if}

							{#if provider.resets}
								{@const expIn = formatResetIn(provider.resets.expires_at, now)}
								<div class="flex flex-col gap-0.5 text-[11px]">
									<div class="flex items-baseline justify-between gap-2">
										<span class="text-ink-muted">Limit resets</span>
										<span class="font-mono text-[11px] font-medium tabular-nums text-ink">
											{provider.resets.available} left
										</span>
									</div>
									{#if expIn}
										<span
											class="text-[10px] leading-tight text-ink-dim"
											title={formatResetAt(provider.resets.expires_at)}
										>
											Expires in {expIn}
										</span>
									{/if}
								</div>
							{/if}
						</div>
					{:else if !prob}
						<p class="m-0 text-[11px] text-ink-dim">No limits reported</p>
					{/if}
				</section>
			{/each}
		{/if}

		<!-- Installed harnesses without active quota/sign-in (clean horizontal separator) -->
		{#if installedWithoutUsage.length > 0}
			<section
				aria-label="Installed harnesses"
				data-usage-installed-section
				class="flex flex-col gap-1.5 border-t border-border-subtle px-3 py-2.5"
			>
				<span class="text-[9.5px] font-semibold tracking-wider text-ink-dim uppercase">
					Installed · No Active Quota
				</span>
				<div class="flex flex-col gap-1">
					{#each installedWithoutUsage as h (h.id)}
						<div class="flex items-center justify-between gap-2 text-[11px]">
							<span class="flex min-w-0 items-center gap-1.5 text-ink-muted">
								<HarnessIcon harness={h.harness} class="h-3 w-3 shrink-0 text-ink-dim" />
								<span class="truncate">{h.name}</span>
							</span>
							<span class="shrink-0 font-mono text-[10px] text-ink-dim">Not signed in</span>
						</div>
					{/each}
				</div>
			</section>
		{/if}
	</div>
{/if}
