<script lang="ts">
	import { EyeOff, Laptop, Loader2, RefreshCw, WifiOff, X } from 'lucide-svelte';
	import { formatHiddenNoticeMessage } from '$lib/offline-workspaces';
	import { lattice } from '$lib/state/lattice.svelte';

	// Calm 1.5s grace window so instant Tailcat reconnects (~230ms) stay invisible to the user.
	const RECONNECT_GRACE_MS = 1_500;
	const RECOVERED_FLASH_MS = 1_800;

	let nowTs = $state(Date.now());
	let bannerWasVisible = $state(false);
	let showRecovered = $state(false);
	let retrying = $state(false);
	let retryingNoticeId = $state<string | null>(null);
	let recoveredTimer: ReturnType<typeof setTimeout> | null = null;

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
	let hasHiddenNotices = $derived(
		lattice.offlineWorkspaceNotices.some((n) => n.kind === 'hidden')
	);

	$effect(() => {
		if (!anyIssue && !hasHiddenNotices) return;
		nowTs = Date.now();
		const stepMs = anyIssue ? 1_000 : 30_000;
		const id = setInterval(() => {
			nowTs = Date.now();
		}, stepMs);
		return () => clearInterval(id);
	});

	let effectiveKind = $derived.by<'offline' | 'degraded' | 'reconnecting' | null>(() => {
		if (lattice.presenceState === 'offline') return 'offline';
		if (!comp.isLocal && comp.status === 'offline') return 'offline';
		if (comp.status === 'degraded') return 'degraded';
		if (lattice.activeComputerError && !comp.isLocal) return 'offline';
		if (presenceDown || comp.status === 'reconnecting') {
			const lostAt = presenceDown
				? (lattice.presenceLostAt ?? nowTs)
				: (lattice.computerDisconnectedSince[comp.id] ?? nowTs);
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
		const deadline =
			!comp.isLocal && comp.retryDeadlineAt ? comp.retryDeadlineAt : lattice.presenceRetryAt;
		if (!deadline) return null;
		const sec = Math.ceil((deadline - nowTs) / 1000);
		return sec > 0 ? sec : null;
	});

	let detailText = $derived.by(() => {
		if (lattice.presenceState === 'offline') {
			return lattice.presenceError || 'Network offline';
		}
		if (!comp.isLocal && comp.lastError) return comp.lastError;
		if (lattice.activeComputerError) return lattice.activeComputerError;
		if (lattice.presenceError) return lattice.presenceError;
		return null;
	});

	let hasAnythingToShow = $derived(
		Boolean(effectiveKind) || showRecovered || lattice.offlineWorkspaceNotices.length > 0
	);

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

	async function handleNoticeReconnect(noticeId: string, computerId: string) {
		if (retryingNoticeId) return;
		retryingNoticeId = noticeId;
		try {
			await lattice.reconnectMachine(computerId);
		} finally {
			setTimeout(() => {
				if (retryingNoticeId === noticeId) retryingNoticeId = null;
			}, 400);
		}
	}
</script>

{#if hasAnythingToShow}
	{@const desktopSidebarOffset = !lattice.isMobile && lattice.sidebarOpen ? lattice.sidebarWidth / 2 : 0}
	<div
		style={desktopSidebarOffset > 0
			? `left: calc(50% + ${desktopSidebarOffset}px); max-width: calc(100vw - ${lattice.sidebarWidth + 24}px);`
			: undefined}
		class="pointer-events-none fixed left-1/2 z-50 flex max-w-[calc(100vw-24px)] -translate-x-1/2 flex-col items-center gap-1.5 {lattice.traceModalOpen
			? 'bottom-16'
			: 'top-2.5'}"
		data-top-notification-stack
	>
		{#if effectiveKind}
			<!-- Calm monochrome Ovis-style connection notification pill -->
			<div
				role="status"
				aria-live="polite"
				data-connection-banner={effectiveKind}
				class="pointer-events-auto flex max-w-full items-center gap-2.5 rounded-full border border-border-strong bg-elevated/95 px-3.5 py-1.5 text-[11px] text-ink shadow-[0_10px_28px_rgba(0,0,0,0.32)] backdrop-blur-md transition-all duration-200"
			>
				<div class="flex min-w-0 items-center gap-2">
					{#if effectiveKind === 'offline'}
						<WifiOff class="h-3.5 w-3.5 shrink-0 text-ink-muted" />
					{:else if effectiveKind === 'degraded'}
						<span
							class="inline-block h-2.5 w-2.5 shrink-0 rounded-full border border-ink-muted"
							aria-hidden="true"
						></span>
					{:else}
						<Loader2 class="h-3.5 w-3.5 shrink-0 animate-spin text-ink-muted" />
					{/if}

					<span class="truncate font-medium text-ink">
						{#if effectiveKind === 'offline'}
							{comp.label} disconnected
						{:else if effectiveKind === 'degraded'}
							{comp.label}: daemon unavailable
						{:else}
							Reconnecting to {comp.label}…
						{/if}
					</span>

					{#if detailText}
						<span class="hidden max-w-[220px] truncate font-mono text-[10px] text-ink-dim md:inline">
							· {detailText}
						</span>
					{/if}

					{#if retrySeconds !== null}
						<span class="shrink-0 font-mono text-[10px] text-ink-dim">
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
						class="flex h-6 items-center gap-1 rounded-full border border-border-strong bg-hover/70 px-2.5 text-[10px] font-medium text-ink transition-colors hover:bg-hover disabled:opacity-50"
					>
						<RefreshCw class="h-3 w-3 {retrying ? 'animate-spin' : ''}" />
						Retry
					</button>

					{#if !comp.isLocal}
						<button
							type="button"
							onclick={() => lattice.useLocalComputer()}
							data-connection-back-local
							class="flex h-6 items-center gap-1 rounded-full border border-border-subtle bg-canvas/70 px-2.5 text-[10px] font-medium text-ink-muted transition-colors hover:bg-hover hover:text-ink"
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
				class="pointer-events-none flex max-w-full items-center gap-2 rounded-full border border-border-strong bg-elevated/95 px-3.5 py-1.5 text-[11px] font-medium text-ink shadow-[0_10px_28px_rgba(0,0,0,0.28)] backdrop-blur-md"
			>
				<span class="h-1.5 w-1.5 shrink-0 rounded-full bg-ink"></span>
				<span class="truncate">Connected to {comp.label}</span>
			</div>
		{/if}

		<!-- Top popout notifications when offline machine workspaces are hidden (>10m) or rediscovered -->
		{#each lattice.offlineWorkspaceNotices as notice (notice.id)}
			{@const isBusy = retryingNoticeId === notice.id}
			{@const message = formatHiddenNoticeMessage(notice, nowTs)}
			<div
				role="status"
				aria-live="polite"
				data-offline-workspaces-notice={notice.computerId}
				data-notice-kind={notice.kind}
				class="pointer-events-auto flex max-w-full items-center gap-2.5 rounded-full border border-border-strong bg-elevated/95 px-3.5 py-1.5 text-[11px] text-ink shadow-[0_10px_28px_rgba(0,0,0,0.28)] backdrop-blur-md transition-all duration-200"
			>
				<div class="flex min-w-0 items-center gap-2">
					{#if notice.kind === 'hidden'}
						<EyeOff class="h-3.5 w-3.5 shrink-0 text-ink-muted" />
					{:else}
						<span class="h-1.5 w-1.5 shrink-0 rounded-full bg-ink" aria-hidden="true"></span>
					{/if}
					<span class="truncate font-medium text-ink">{message}</span>
				</div>

				{#if notice.kind === 'hidden'}
					<div class="flex shrink-0 items-center gap-1">
						<button
							type="button"
							onclick={() => void handleNoticeReconnect(notice.id, notice.computerId)}
							disabled={Boolean(retryingNoticeId)}
							data-offline-notice-reconnect={notice.computerId}
							class="flex h-6 items-center gap-1 rounded-full border border-border-strong bg-hover/70 px-2.5 text-[10px] font-medium text-ink transition-colors hover:bg-hover disabled:opacity-50"
						>
							<RefreshCw class="h-3 w-3 {isBusy ? 'animate-spin' : ''}" />
							Reconnect
						</button>
						<button
							type="button"
							onclick={() => lattice.dismissOfflineWorkspaceNotice(notice.id)}
							data-offline-notice-dismiss={notice.computerId}
							class="flex h-6 w-6 items-center justify-center rounded-full text-ink-muted transition-colors hover:bg-hover hover:text-ink"
							aria-label="Dismiss notification"
							title="Dismiss"
						>
							<X class="h-3 w-3" />
						</button>
					</div>
				{/if}
			</div>
		{/each}
	</div>
{/if}
