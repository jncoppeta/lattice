<script lang="ts">
	import { RefreshCw } from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import type { ProviderUsage, UsageCredits, UsageReport, UsageWindow } from '$lib/types';

	let {
		open,
		onClose
	}: {
		open: boolean;
		onClose: () => void;
	} = $props();

	const HIGH_PERCENT = 80;
	const CLIENT_STALE_MS = 60_000;

	type CountMode = 'used' | 'left';

	function loadCountMode(): CountMode {
		if (typeof window === 'undefined') return 'used';
		try {
			return window.localStorage.getItem('lattice:usageCount') === 'left' ? 'left' : 'used';
		} catch {
			return 'used';
		}
	}

	let countMode = $state<CountMode>(loadCountMode());
	let activeCompId = $derived(lattice.activeWorkspace?.computerId || lattice.activeComputerId || 'local');
	let activeHost = $derived(lattice.computerById(activeCompId));
	let report = $derived<UsageReport | null>(lattice.usageByComputer[activeCompId] ?? null);
	let loading = $derived(Boolean(lattice.usageRefreshing[activeCompId]));
	let loadError = $derived<string | null>(lattice.usageErrorByComputer[activeCompId] ?? null);
	let now = $state(Date.now());
	let rootEl: HTMLDivElement | null = null;

	function setCountMode(next: CountMode) {
		countMode = next;
		if (typeof window !== 'undefined') {
			try {
				window.localStorage.setItem('lattice:usageCount', next);
			} catch {
				/* ignore */
			}
		}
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
		}, 15_000);
		return () => clearInterval(tick);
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

	const WINDOW_LABELS: Record<UsageWindow['kind'], string> = {
		session: 'Session',
		day: 'Daily',
		week: 'Weekly',
		month: 'Monthly'
	};

	function windowLabel(w: UsageWindow): string {
		const base = WINDOW_LABELS[w.kind] ?? w.kind;
		return w.scope ? `${base} · ${w.scope}` : base;
	}

	function startedOver(w: UsageWindow, nowMs: number): boolean {
		if (!w.resets_at) return false;
		const t = Date.parse(w.resets_at);
		return Number.isFinite(t) && t <= nowMs;
	}

	function formatPct(value: number): string {
		return value > 0 && value < 1 ? `${value.toFixed(1)}%` : `${Math.round(value)}%`;
	}

	function shownPercent(w: UsageWindow, mode: CountMode, nowMs: number): number {
		if (startedOver(w, nowMs)) return 0;
		return mode === 'left'
			? Math.round((100 - w.used_percent) * 10) / 10
			: w.used_percent;
	}

	function shownText(w: UsageWindow, mode: CountMode, nowMs: number): string {
		if (startedOver(w, nowMs)) return '—';
		const val = formatPct(shownPercent(w, mode, nowMs));
		return mode === 'left' ? `${val} left` : val;
	}

	function formatResetIn(resetsAt: string | null, nowMs: number): string | null {
		if (!resetsAt) return null;
		const mins = Math.ceil((Date.parse(resetsAt) - nowMs) / 60_000);
		if (!Number.isFinite(mins) || mins <= 0) return null;
		if (mins < 60) return `${mins}m`;
		const hrs = Math.floor(mins / 60);
		if (hrs < 24) return `${hrs}h ${mins % 60}m`;
		return `${Math.floor(hrs / 24)}d ${hrs % 24}h`;
	}

	function formatResetAt(resetsAt: string | null): string | undefined {
		if (!resetsAt) return undefined;
		const t = Date.parse(resetsAt);
		if (!Number.isFinite(t)) return undefined;
		try {
			return new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' }).format(t);
		} catch {
			return resetsAt;
		}
	}

	function formatCredits(credits: UsageCredits): string {
		const fmtMoney = (amt: number, currency: string) => {
			try {
				return new Intl.NumberFormat(undefined, { style: 'currency', currency }).format(amt);
			} catch {
				return `${amt} ${currency}`;
			}
		};
		if (credits.kind === 'balance') {
			if (credits.unlimited) return 'Unlimited';
			if (credits.balance == null) return 'Available';
			return credits.currency
				? fmtMoney(credits.balance, credits.currency)
				: `${Math.round(credits.balance)} credits`;
		}
		const cur = credits.currency || 'USD';
		if (credits.limit != null) {
			return `${credits.used == null ? '—' : fmtMoney(credits.used, cur)} / ${fmtMoney(credits.limit, cur)}`;
		}
		return credits.used == null ? 'Unlimited' : `${fmtMoney(credits.used, cur)} spent`;
	}

	function problemMessage(p: ProviderUsage): string | null {
		if (!p.problem) return null;
		if (p.problem === 'expired') return `Sign-in expired. Open ${p.name} to renew.`;
		if (p.problem === 'rate_limited') return `${p.name} rate-limited. Showing last numbers.`;
		if (p.problem === 'locked') return 'Keychain holding this sign-in is locked.';
		if (p.failure === 'timeout') return `${p.name} took too long to answer.`;
		if (p.failure === 'network') return `Could not connect to ${p.name}.`;
		if (p.failure === 'upstream') return `${p.name} is temporarily unavailable.`;
		return `Could not read ${p.name} usage.`;
	}

	let installedWithoutUsage = $derived(
		(report?.installed_harnesses ?? []).filter((h) => h.installed && !h.has_usage)
	);

	let hasReportData = $derived(
		Boolean(report && (report.providers.length > 0 || report.installed_harnesses.length > 0))
	);

	let updatedAgoText = $derived.by(() => {
		const ts = report?.server_time ? Date.parse(report.server_time) : 0;
		if (!Number.isFinite(ts) || ts <= 0) return '';
		const secs = Math.max(0, Math.floor((now - ts) / 1000));
		if (secs < 10) return 'Live';
		if (secs < 60) return `${secs}s ago`;
		const mins = Math.floor(secs / 60);
		return `${mins}m ago`;
	});
</script>

{#if open}
	<div
		{@attach bindRoot}
		role="dialog"
		aria-label="Usage Metrics"
		data-usage-metrics-popover
		class="absolute inset-x-2 bottom-11 z-50 flex max-h-[min(72dvh,540px)] flex-col overflow-y-auto overscroll-contain rounded-lg border border-border-strong bg-elevated text-xs shadow-2xl"
	>
		<!-- Popover header -->
		<header class="sticky top-0 z-10 flex flex-col gap-1 bg-elevated px-3 py-2.5">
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
			{#if (lattice.hasMultipleConnectedMachines && activeHost) || (updatedAgoText && hasReportData)}
				<div class="flex items-center justify-between gap-2 font-mono text-[10px] text-ink-dim">
					{#if lattice.hasMultipleConnectedMachines && activeHost}
						<span class="truncate">{activeHost.label}</span>
					{:else}
						<span></span>
					{/if}
					{#if updatedAgoText && hasReportData}
						<span
							data-usage-freshness
							class="shrink-0 text-ink-dim/85"
							title="Background-synced automatically every minute"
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
			<div class="border-t border-border-subtle px-3 py-3 text-[11px] {lattice.theme === 'light' ? 'text-amber-700' : 'text-amber-400'}">
				{loadError}
			</div>
		{:else if report && report.providers.length === 0 && installedWithoutUsage.length === 0}
			<div class="border-t border-border-subtle px-3 py-3 text-[11px] text-ink-dim">
				No signed-in coding harnesses detected on this host.
			</div>
		{/if}

		<!-- Per-harness usage providers, cleanly separated by horizontal dividers -->
		{#if report && report.providers.length > 0}
			{#each report.providers as provider (provider.key)}
				{@const prob = problemMessage(provider)}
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
								? lattice.theme === 'light'
									? 'text-amber-700'
									: 'text-amber-400'
								: 'text-ink-dim'}"
						>
							{prob}
						</p>
					{/if}

					<!-- Quota window rows (Session / Daily / Weekly / Monthly / model scopes) -->
					{#if provider.windows.length > 0 || provider.credits || provider.resets}
						<div class="flex flex-col gap-2.5" data-usage-rows={provider.id}>
							{#each provider.windows as win, idx (idx)}
								{@const over = startedOver(win, now)}
								{@const high = !over && win.used_percent >= HIGH_PERCENT}
								{@const fill = shownPercent(win, countMode, now)}
								{@const label = windowLabel(win)}
								{@const valueText = shownText(win, countMode, now)}
								{@const resetIn = formatResetIn(win.resets_at, now)}
								<div class="flex flex-col gap-1" data-usage-window={win.kind}>
									<div class="flex items-baseline justify-between gap-2 text-[11px]">
										<span class="min-w-0 break-words text-ink-muted">{label}</span>
										<span
											class="shrink-0 font-mono text-[11px] font-medium tabular-nums {over
												? 'text-ink-dim'
												: high
													? lattice.theme === 'light'
														? 'text-amber-700'
														: 'text-amber-400'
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
													? lattice.theme === 'light'
														? 'bg-amber-600'
														: 'bg-amber-400'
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
								{@const cHigh = cUsed !== null && cUsed >= HIGH_PERCENT}
								{@const cText = formatCredits(provider.credits)}
								<div class="flex flex-col gap-1">
									<div class="flex items-baseline justify-between gap-2 text-[11px]">
										<span class="text-ink-muted">
											{provider.credits.kind === 'spend' ? 'Usage credits' : 'Credits'}
										</span>
										<span class="font-mono text-[11px] font-medium tabular-nums {cHigh ? (lattice.theme === 'light' ? 'text-amber-700' : 'text-amber-400') : 'text-ink'}">
											{cText}
										</span>
									</div>
									{#if cVal !== null}
										<div class="h-1 w-full overflow-hidden rounded-full bg-border-strong">
											<div
												class="h-full rounded-full {cHigh ? (lattice.theme === 'light' ? 'bg-amber-600' : 'bg-amber-400') : 'bg-ink-muted'}"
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
