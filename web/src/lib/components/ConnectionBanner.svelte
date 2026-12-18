<script lang="ts">
	import { AlertTriangle, Laptop, Loader2, RefreshCw, WifiOff } from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';

	const RECONNECT_GRACE_MS = 2_500;
	const RECOVERED_FLASH_MS = 2_000;

	let nowTs = $state(Date.now());
	let bannerWasVisible = $state(false);
	let showRecovered = $state(false);
	let retrying = $state(false);
	let recoveredTimer: ReturnType<typeof setTimeout> | null = null;

	// Live 1s ticker only while disconnected / reconnecting so countdown stays accurate
	let comp = $derived(lattice.activeComputer);
	let presenceDown = $derived(
		lattice.presenceState === 'reconnecting' || lattice.presenceState === 'offline'
	);
	let computerDown = $derived(
		comp.status === 'offline' ||
			comp.status === 'reconnecting' ||
			comp.status === 'degraded' ||
			Boolean(lattice.activeComputerError)
	);
	let anyIssue = $derived(presenceDown || computerDown);

	$effect(() => {
		if (!anyIssue) return;
		nowTs = Date.now();
		const id = setInterval(() => {
			nowTs = Date.now();
		}, 1000);
		return () => clearInterval(id);
	});

	let effectiveKind = $derived.by<'offline' | 'degraded' | 'reconnecting' | null>(() => {
		if (lattice.presenceState === 'offline') return 'offline';
		if (!comp.isLocal && comp.status === 'offline') return 'offline';
		if (comp.status === 'degraded') return 'degraded';
		if (lattice.activeComputerError && !comp.isLocal) return 'offline';
		if (presenceDown || comp.status === 'reconnecting') {
			// Skip grace window when switching to a remote machine that's already failing
			if (!comp.isLocal && comp.status === 'reconnecting') return 'reconnecting';
			const lostAt = lattice.presenceLostAt ?? nowTs;
			if (nowTs - lostAt >= RECONNECT_GRACE_MS) return 'reconnecting';
			return null;
		}
		if (lattice.activeComputerError) return 'degraded';
		return null;
	});

	$effect(() => {
		if (effectiveKind) {
			bannerWasVisible = true;
			showRecovered = false;
			if (recoveredTimer) {
				clearTimeout(recoveredTimer);
				recoveredTimer = null;
			}
		} else if (bannerWasVisible && !anyIssue) {
			bannerWasVisible = false;
			showRecovered = true;
			if (recoveredTimer) clearTimeout(recoveredTimer);
			recoveredTimer = setTimeout(() => {
				showRecovered = false;
				recoveredTimer = null;
			}, RECOVERED_FLASH_MS);
		}
	});

	let retrySeconds = $derived.by(() => {
		const deadline = !comp.isLocal && comp.retryDeadlineAt ? comp.retryDeadlineAt : lattice.presenceRetryAt;
		if (!deadline) return null;
		const sec = Math.ceil((deadline - nowTs) / 1000);
		return sec > 0 ? sec : null;
	});

	let detailText = $derived.by(() => {
		if (lattice.presenceState === 'offline') {
			return lattice.presenceError || 'Network offline — waiting for connection';
		}
		if (!comp.isLocal && comp.lastError) return comp.lastError;
		if (lattice.activeComputerError) return lattice.activeComputerError;
		if (lattice.presenceError) return lattice.presenceError;
		return null;
	});

	async function handleRetry() {
		if (retrying) return;
		retrying = true;
		try {
			await lattice.retryActiveConnection();
		} finally {
			setTimeout(() => {
				retrying = false;
			}, 400);
		}
	}
</script>

{#if effectiveKind}
	<div
		role="status"
		aria-live="polite"
		data-connection-banner={effectiveKind}
		class="fixed top-3 left-1/2 z-50 flex max-w-[calc(100vw-24px)] -translate-x-1/2 items-center gap-2.5 rounded-full border px-3.5 py-1.5 text-[11px] backdrop-blur-md transition-all duration-200 {lattice.theme === 'light'
			? effectiveKind === 'offline'
				? 'border-red-500/35 bg-white/95 text-red-700 shadow-[0_10px_28px_rgba(0,0,0,0.14)]'
				: effectiveKind === 'degraded'
					? 'border-amber-600/35 bg-white/95 text-amber-800 shadow-[0_10px_28px_rgba(0,0,0,0.14)]'
					: 'border-amber-600/35 bg-white/95 text-amber-800 shadow-[0_10px_28px_rgba(0,0,0,0.14)]'
			: effectiveKind === 'offline'
				? 'border-red-500/35 bg-[#19090b]/95 text-red-200 shadow-[0_12px_32px_rgba(0,0,0,0.45)]'
				: effectiveKind === 'degraded'
					? 'border-yellow-500/35 bg-[#1a1507]/95 text-yellow-200 shadow-[0_12px_32px_rgba(0,0,0,0.45)]'
					: 'border-amber-500/35 bg-[#1a1207]/95 text-amber-200 shadow-[0_12px_32px_rgba(0,0,0,0.45)]'}"
	>
		<div class="flex min-w-0 items-center gap-2">
			{#if effectiveKind === 'offline'}
				<WifiOff class="h-3.5 w-3.5 shrink-0 text-red-400" />
			{:else if effectiveKind === 'degraded'}
				<AlertTriangle class="h-3.5 w-3.5 shrink-0 text-yellow-400" />
			{:else}
				<Loader2 class="h-3.5 w-3.5 shrink-0 animate-spin text-amber-400" />
			{/if}

			<span class="truncate font-medium">
				{#if effectiveKind === 'offline'}
					Connection lost to {comp.label}
				{:else if effectiveKind === 'degraded'}
					{comp.label}: bridge reachable, daemon offline
				{:else}
					Reconnecting to {comp.label}…
				{/if}
			</span>

			{#if detailText}
				<span class="hidden max-w-[220px] truncate font-mono text-[10px] opacity-80 md:inline">
					· {detailText}
				</span>
			{/if}

			{#if retrySeconds !== null}
				<span class="shrink-0 font-mono text-[10px] opacity-75">
					({retrySeconds}s)
				</span>
			{/if}
		</div>

		<div class="flex shrink-0 items-center gap-1.5">
			<button
				type="button"
				onclick={() => void handleRetry()}
				disabled={retrying}
				data-connection-retry
				class="flex h-6 items-center gap-1 rounded-full border px-2.5 text-[10px] font-medium transition-colors disabled:opacity-50 {lattice.theme === 'light'
					? 'border-black/15 bg-black/5 text-ink hover:bg-black/10'
					: 'border-white/15 bg-white/10 text-white hover:bg-white/20'}"
			>
				<RefreshCw class="h-3 w-3 {retrying ? 'animate-spin' : ''}" />
				Retry
			</button>

			{#if !comp.isLocal}
				<button
					type="button"
					onclick={() => lattice.useLocalComputer()}
					data-connection-back-local
					class="flex h-6 items-center gap-1 rounded-full border px-2.5 text-[10px] font-medium transition-colors {lattice.theme === 'light'
						? 'border-black/15 bg-black/5 text-ink-muted hover:bg-black/10 hover:text-ink'
						: 'border-white/15 bg-black/35 text-neutral-200 hover:bg-black/55 hover:text-white'}"
				>
					<Laptop class="h-3 w-3" />
					Local
				</button>
			{/if}
		</div>
	</div>
{:else if showRecovered}
	<div
		role="status"
		aria-live="polite"
		data-connection-banner="recovered"
		class="pointer-events-none fixed top-3 left-1/2 z-50 flex max-w-[calc(100vw-24px)] -translate-x-1/2 items-center gap-2 rounded-full border px-3.5 py-1.5 text-[11px] font-medium backdrop-blur-md {lattice.theme === 'light'
			? 'border-emerald-600/30 bg-white/95 text-emerald-700 shadow-[0_10px_28px_rgba(0,0,0,0.14)]'
			: 'border-emerald-500/35 bg-[#061810]/95 text-emerald-300 shadow-[0_12px_32px_rgba(0,0,0,0.45)]'}"
	>
		<span class="h-1.5 w-1.5 shrink-0 rounded-full {lattice.theme === 'light' ? 'bg-emerald-600' : 'bg-emerald-400'}"></span>
		<span class="truncate">Reconnected to {comp.label}</span>
	</div>
{/if}
