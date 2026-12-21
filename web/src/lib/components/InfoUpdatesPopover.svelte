<script lang="ts">
	import {
		AlertCircle,
		Check,
		CheckCircle2,
		Copy,
		Download,
		Loader2,
		RefreshCw,
		RotateCw,
		Sparkles,
		Terminal
	} from 'lucide-svelte';
	import { updatesStore } from '$lib/state/updates.svelte';

	let {
		open,
		onClose
	}: {
		open: boolean;
		onClose: () => void;
	} = $props();

	let rootEl: HTMLDivElement | null = null;
	let copiedCmd = $state(false);

	function bindRoot(el: HTMLDivElement) {
		rootEl = el;
		return () => {
			if (rootEl === el) rootEl = null;
		};
	}

	$effect(() => {
		if (!open) return;
		void updatesStore.fetchStatus();
	});

	$effect(() => {
		if (!open || typeof document === 'undefined') return;
		const onPointerDown = (ev: PointerEvent) => {
			const target = ev.target as HTMLElement | null;
			if (!target) return;
			if (rootEl?.contains(target)) return;
			if (target.closest('[data-info-updates-btn]')) return;
			onClose();
		};
		const onKeyDown = (ev: KeyboardEvent) => {
			if (ev.key === 'Escape') {
				ev.preventDefault();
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

	let snap = $derived(updatesStore.snapshot);
	let install = $derived(snap?.install ?? null);
	let installActive = $derived(Boolean(install?.active || updatesStore.installingTarget));

	function formatCheckedAgo(iso: string | null | undefined): string {
		if (!iso) return 'Not checked yet';
		const ms = Date.parse(iso);
		if (!Number.isFinite(ms)) return '';
		const diffSec = Math.max(0, Math.round((Date.now() - ms) / 1000));
		if (diffSec < 15) return 'Just checked';
		if (diffSec < 60) return `Checked ${diffSec}s ago`;
		const mins = Math.round(diffSec / 60);
		if (mins < 60) return `Checked ${mins}m ago`;
		const hrs = Math.round(mins / 60);
		return `Checked ${hrs}h ago`;
	}

	async function copyUpgradeCmd() {
		try {
			await navigator.clipboard.writeText('lattice upgrade');
			copiedCmd = true;
			setTimeout(() => (copiedCmd = false), 1500);
		} catch {
			/* ignore */
		}
	}
</script>

{#if open}
	<div
		{@attach bindRoot}
		role="dialog"
		aria-label="Lattice Updates and Info"
		data-info-updates-popover
		class="absolute inset-x-2 bottom-11 z-50 flex max-h-[min(82dvh,580px)] flex-col overflow-hidden rounded-lg border border-border-strong bg-elevated text-xs shadow-2xl"
	>
		<!-- Static Header -->
		<header class="flex shrink-0 items-center justify-between gap-2 bg-elevated px-3 py-2.5">
			<div class="min-w-0">
				<div class="text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
					Updates &amp; Info
				</div>
				{#if snap?.checkedAt}
					<div class="font-mono text-[10px] text-ink-dim/85">
						{formatCheckedAgo(snap.checkedAt)}
					</div>
				{/if}
			</div>
			<div class="flex shrink-0 items-center gap-1">
				{#if (snap?.notices?.length ?? 0) > 0}
					<button
						type="button"
						onclick={() => void updatesStore.ackAll()}
						data-updates-ack-btn
						class="rounded border border-border-subtle bg-panel px-1.5 py-0.5 text-[10px] text-ink-muted transition-colors hover:border-border-strong hover:text-ink"
						title="Mark all messages as read and clear queue"
					>
						Mark read
					</button>
				{/if}
				<button
					type="button"
					onclick={() => void updatesStore.checkNow()}
					disabled={updatesStore.checking}
					aria-label="Check for updates"
					title="Check for updates"
					data-updates-check-btn
					class="flex h-6 w-6 items-center justify-center rounded text-ink-dim transition-colors hover:bg-hover hover:text-ink disabled:opacity-50"
				>
					<RefreshCw class="h-3.5 w-3.5 {updatesStore.checking ? 'animate-spin' : ''}" />
				</button>
			</div>
		</header>

		<!-- Reload ready banner after automatic Web UI restart -->
		{#if updatesStore.readyToReload || updatesStore.reloading}
			<section class="shrink-0 border-t border-border-subtle bg-panel/80 px-3 py-2.5" data-updates-reload-banner>
				<div class="flex items-center justify-between gap-2">
					<div class="flex min-w-0 items-center gap-1.5 text-ink">
						{#if updatesStore.reloading}
							<Loader2 class="h-3.5 w-3.5 shrink-0 animate-spin text-status-ok" />
							<span class="truncate font-medium">Update ready — reloading…</span>
						{:else}
							<CheckCircle2 class="h-3.5 w-3.5 shrink-0 text-status-ok" />
							<span class="truncate font-medium">Update ready</span>
						{/if}
					</div>
					{#if !updatesStore.reloading}
						<button
							type="button"
							onclick={() => void updatesStore.reloadNow()}
							class="inline-flex shrink-0 items-center gap-1 rounded border border-border-strong bg-elevated px-2 py-1 text-[10px] font-medium text-ink hover:bg-hover"
						>
							<RotateCw class="h-3 w-3" />
							<span>Reload</span>
						</button>
					{/if}
				</div>
			</section>
		{/if}

		<!-- Active install progress banner -->
		{#if installActive && !updatesStore.reloading}
			<section class="shrink-0 border-t border-border-subtle bg-panel/60 px-3 py-2.5" data-updates-progress>
				<div class="flex items-center gap-2 text-ink">
					<Loader2 class="h-3.5 w-3.5 shrink-0 animate-spin text-ink-muted" />
					<div class="min-w-0">
						<div class="font-medium">
							{install?.phase === 'restarting'
								? 'Restarting — will reload automatically…'
								: 'Updating…'}
						</div>
						{#if install?.message}
							<div class="text-[11px] text-ink-dim">{install.message}</div>
						{/if}
					</div>
				</div>
			</section>
		{/if}

		<!-- Action error -->
		{#if updatesStore.actionError}
			<section class="shrink-0 border-t border-border-subtle bg-status-err/10 px-3 py-2 text-[11px] text-status-err" data-updates-error>
				<div class="flex items-start gap-1.5">
					<AlertCircle class="mt-0.5 h-3.5 w-3.5 shrink-0" />
					<span class="min-w-0 break-words">{updatesStore.actionError}</span>
				</div>
			</section>
		{/if}

		<!-- Messages feed: THE ONLY SCROLL AREA (shows ~4 newest messages at a time, scroll down for rest) -->
		<section
			class="min-h-0 max-h-[248px] overflow-y-auto overscroll-contain border-t border-border-subtle px-3 py-2.5"
			data-updates-notices
		>
			{#if !snap && updatesStore.loading}
				<div class="flex items-center gap-2 py-1 text-ink-dim">
					<Loader2 class="h-3.5 w-3.5 animate-spin" />
					<span>Checking Lattice versions…</span>
				</div>
			{:else if snap && snap.notices.length > 0}
				<div class="flex flex-col gap-1.5">
					{#each snap.notices as notice (notice.key)}
						<div
							data-update-notice={notice.kind}
							class="rounded-md border px-2.5 py-1.5 {notice.unread
								? 'border-border-strong bg-panel'
								: 'border-border-subtle bg-panel/50'}"
						>
							<div class="flex items-start gap-1.5">
								{#if notice.kind === 'just_updated'}
									<Sparkles class="mt-0.5 h-3.5 w-3.5 shrink-0 text-ink" />
								{:else if notice.kind === 'update_available'}
									<Download class="mt-0.5 h-3.5 w-3.5 shrink-0 text-ink" />
								{:else}
									<CheckCircle2 class="mt-0.5 h-3.5 w-3.5 shrink-0 text-ink-muted" />
								{/if}
								<div class="min-w-0 flex-1">
									<div class="flex items-center justify-between gap-1.5">
										<span class="truncate font-medium text-ink">{notice.title}</span>
										{#if notice.unread}
											<span class="h-1.5 w-1.5 shrink-0 rounded-full bg-ink" aria-label="Unread"></span>
										{/if}
									</div>
									{#if notice.detail}
										<p class="mt-0.5 truncate text-[11px] leading-snug text-ink-dim">{notice.detail}</p>
									{/if}
								</div>
							</div>
						</div>
					{/each}
				</div>
			{:else if snap}
				<div class="flex items-center gap-2 text-ink-muted">
					<CheckCircle2 class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
					<span>No unread messages.</span>
				</div>
			{:else if !updatesStore.actionError}
				<div class="flex items-center gap-2 text-ink-muted">
					<AlertCircle class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
					<span>Unable to load update status.</span>
				</div>
			{/if}
		</section>

		<!-- Static Info Footer (always pinned, never scrolls) -->
		<div class="shrink-0 bg-elevated" data-updates-static-footer>
		<!-- Lattice Web UI version & auto-update section -->
		{#if snap?.web}
			{@const web = snap.web}
			<section class="border-t border-border-subtle px-3 py-2" data-updates-web-section>
				<div class="flex items-center justify-between gap-2">
					<span class="font-medium text-ink">Lattice Web UI</span>
					<span
						class="rounded-full border px-1.5 py-0.5 font-mono text-[10px] {web.updateAvailable
							? 'border-border-strong bg-panel font-medium text-ink'
							: 'border-border-subtle text-ink-dim'}"
					>
						{web.updateAvailable ? 'Update available' : 'Up to date'}
					</span>
				</div>
				<div class="mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-[10.5px] text-ink-dim">
					<span>v{web.currentVersion}{web.revision ? ` (${web.revision})` : ''}</span>
					{#if web.branch}
						<span>· {web.branch}</span>
					{/if}
					{#if web.updateAvailable && web.latestRevision && web.latestRevision !== web.revision}
						<span class="text-ink">→ {web.latestRevision}</span>
					{/if}
				</div>
				{#if web.checkError}
					<p class="mt-1 text-[10.5px] text-ink-dim">{web.checkError}</p>
				{/if}
				{#if web.updateAvailable || web.canRebuildLocal}
					{#if web.updateAvailable && !web.canAutoUpdate && web.blockedReason}
						<p class="mt-1.5 rounded border border-border-subtle bg-panel/60 px-2 py-1 text-[10.5px] leading-snug text-ink-dim">
							{web.blockedReason}
						</p>
					{/if}
					<div class="mt-2 flex items-center gap-1.5">
						{#if web.updateAvailable && web.canAutoUpdate}
							<button
								type="button"
								onclick={() => {
									onClose();
									void updatesStore.install('web', 'auto');
								}}
								disabled={installActive || updatesStore.reloading}
								data-updates-install-web
								class="inline-flex h-7 flex-1 items-center justify-center gap-1.5 rounded-md border border-border-strong bg-ink px-2.5 text-[11px] font-medium text-canvas transition-colors hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45"
							>
								{#if updatesStore.reloading}
									<Loader2 class="h-3 w-3 animate-spin" />
									<span>Reloading…</span>
								{:else if updatesStore.installingTarget === 'web'}
									<Loader2 class="h-3 w-3 animate-spin" />
									<span>Updating…</span>
								{:else}
									<Download class="h-3 w-3" />
									<span>Update Web UI</span>
								{/if}
							</button>
						{:else if web.canRebuildLocal}
							<button
								type="button"
								onclick={() => {
									onClose();
									void updatesStore.install('web', 'rebuild');
								}}
								disabled={installActive || updatesStore.reloading}
								data-updates-rebuild-web
								class="inline-flex h-7 flex-1 items-center justify-center gap-1.5 rounded-md border border-border-strong bg-panel px-2.5 text-[11px] font-medium text-ink transition-colors hover:bg-hover disabled:cursor-not-allowed disabled:opacity-45"
							>
								{#if updatesStore.reloading}
									<Loader2 class="h-3 w-3 animate-spin" />
									<span>Reloading…</span>
								{:else if updatesStore.installingTarget === 'web'}
									<Loader2 class="h-3 w-3 animate-spin" />
									<span>Rebuilding…</span>
								{:else}
									<RotateCw class="h-3 w-3" />
									<span>Rebuild &amp; Restart UI</span>
								{/if}
							</button>
						{/if}
					</div>
				{/if}
			</section>
		{/if}

		<!-- Lattice CLI / Daemon version & fleet auto-update section -->
		{#if snap?.cli}
			{@const cli = snap.cli}
			{@const linked = cli.linkedMachines ?? []}
			{@const blockedLinked = linked.filter((m) => m.blockedByPolicy)}
			{@const updatableLinked = linked.filter((m) => m.online && !m.blockedByPolicy && m.updateAvailable)}
			{@const showCliUpdateBtn = Boolean(cli.fleetUpdateAvailable || cli.updateAvailable)}
			<section class="border-t border-border-subtle px-3 py-2" data-updates-cli-section>
				<div class="flex items-center justify-between gap-2">
					<span class="flex items-center gap-1.5 font-medium text-ink">
						<Terminal class="h-3 w-3 text-ink-dim" />
						<span>Lattice CLI</span>
					</span>
					<span
						class="rounded-full border px-1.5 py-0.5 font-mono text-[10px] {showCliUpdateBtn
							? 'border-border-strong bg-panel font-medium text-ink'
							: 'border-border-subtle text-ink-dim'}"
					>
						{showCliUpdateBtn ? `v${cli.latestVersion} available` : 'Up to date'}
					</span>
				</div>
				<div class="mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-[10.5px] text-ink-dim">
					<span>v{cli.currentVersion}{cli.revision ? ` (${cli.revision})` : ''}</span>
					{#if cli.source}
						<span>· {cli.source === 'github_release' ? 'GitHub Release' : cli.source}</span>
					{/if}
					{#if showCliUpdateBtn && cli.latestVersion !== cli.currentVersion}
						<span class="text-ink">→ v{cli.latestVersion}</span>
					{/if}
				</div>
				{#if linked.length > 0}
					<div class="mt-1 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[10px] text-ink-dim">
						<span>{linked.length} linked machine{linked.length === 1 ? '' : 's'}</span>
						{#if updatableLinked.length > 0}
							<span class="text-ink">· {updatableLinked.length} updatable</span>
						{/if}
						{#if blockedLinked.length > 0}
							<span class="text-ink-muted">· {blockedLinked.length} blocked by policy</span>
						{/if}
					</div>
				{/if}
				{#if install?.machineResults && install.machineResults.length > 0 && !installActive}
					<div class="mt-1 flex flex-col gap-0.5 text-[10px] text-ink-dim">
						{#each install.machineResults as mr (mr.id)}
							<div class="flex items-center justify-between gap-2">
								<span class="truncate font-mono">{mr.name}</span>
								<span class="shrink-0 {mr.status === 'blocked_by_policy' ? 'text-status-warn' : mr.status === 'failed' ? 'text-status-err' : 'text-ink-muted'}">
									{mr.status === 'blocked_by_policy' ? 'Policy blocked' : mr.message || mr.status}
								</span>
							</div>
						{/each}
					</div>
				{/if}
				{#if showCliUpdateBtn}
					{#if cli.blockedReason && !cli.canAutoUpdate}
						<p class="mt-1.5 text-[10.5px] leading-snug text-ink-dim">{cli.blockedReason}</p>
					{/if}
					<div class="mt-2 flex items-center gap-1.5">
						<button
							type="button"
							onclick={() => {
								onClose();
								void updatesStore.install('cli');
							}}
							disabled={installActive}
							data-updates-install-cli
							class="inline-flex h-7 flex-1 items-center justify-center gap-1.5 rounded-md border px-2.5 text-[11px] font-medium transition-colors {cli.canAutoUpdate
								? 'border-border-strong bg-ink text-canvas hover:opacity-90'
								: 'border-border-subtle bg-panel text-ink hover:border-border-strong hover:bg-hover'} disabled:cursor-not-allowed disabled:opacity-45"
						>
							{#if updatesStore.installingTarget === 'cli'}
								<Loader2 class="h-3 w-3 animate-spin" />
								<span>Updating CLI…</span>
							{:else}
								<Download class="h-3 w-3" />
								<span>
									{(cli.updatableMachineCount ?? 1) > 1
										? `Update CLI (${cli.updatableMachineCount} machines)`
										: 'Update CLI'}
								</span>
							{/if}
						</button>
						<button
							type="button"
							onclick={() => void copyUpgradeCmd()}
							title="Copy `lattice upgrade` command"
							aria-label="Copy lattice upgrade command"
							class="inline-flex h-7 items-center gap-1 rounded-md border border-border-subtle bg-panel px-2 font-mono text-[10px] text-ink-muted hover:border-border-strong hover:text-ink"
						>
							{#if copiedCmd}
								<Check class="h-3 w-3 text-status-ok" />
							{:else}
								<Copy class="h-3 w-3" />
							{/if}
							<span>CLI</span>
						</button>
					</div>
				{/if}
			</section>
		{/if}
		</div>
	</div>
{/if}
