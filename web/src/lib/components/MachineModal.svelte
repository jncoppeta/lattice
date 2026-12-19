<script lang="ts">
	import {
		Check,
		Copy,
		Laptop,
		Loader2,
		Pencil,
		PowerOff,
		RefreshCw,
		Server,
		Trash2,
		X
	} from 'lucide-svelte';
	import type { ComputerStatus, HostTailcatStatus } from '$lib/types';
	import { DEFAULT_LATTICE_PORT } from '$lib/ports';
	import { copyToClipboard } from '$lib/terminal/clipboard';
	import { lattice } from '$lib/state/lattice.svelte';

	let status = $state<ComputerStatus | null>(null);
	let hostTailcat = $state<HostTailcatStatus | null>(null);
	let loading = $state(false);
	let error = $state('');
	let editing = $state(false);
	let editingName = $state(false);
	let editLabel = $state('');
	let editTarget = $state('');
	let busyAction = $state(false);
	let handshakeBusy = $state(false);
	let handshakeError = $state('');

	async function loadStatus(computerId: string) {
		loading = true;
		error = '';
		try {
			const res = await lattice.getComputerStatus(computerId);
			status = res;
			if (computerId === 'local' && res.host_tailcat) {
				hostTailcat = res.host_tailcat;
			}
		} catch (err) {
			status = null;
			error = err instanceof Error ? err.message : 'Unable to probe machine status';
		} finally {
			loading = false;
		}
	}

	function attachModal(_el: HTMLDivElement) {
		const comp = lattice.managingComputer;
		if (!comp) return;
		editing = false;
		editingName = false;
		editLabel = comp.label;
		editTarget = comp.tunnelId;
		status = null;
		hostTailcat = null;
		handshakeError = '';
		void loadStatus(comp.id);
	}

	function focusNameInput(el: HTMLInputElement) {
		requestAnimationFrame(() => {
			el.focus();
			el.select();
		});
	}

	async function handleSaveName(e: Event) {
		e.preventDefault();
		const comp = lattice.managingComputer;
		const next = editLabel.trim();
		if (!comp || !next || busyAction) return;
		if (next === comp.label) {
			editingName = false;
			return;
		}
		busyAction = true;
		try {
			await lattice.renameComputer(comp.id, next);
			editingName = false;
			await loadStatus(comp.id);
		} catch (err) {
			lattice.showToast(err instanceof Error ? err.message : 'could not rename machine');
		} finally {
			busyAction = false;
		}
	}

	async function handleSaveConnection(e: Event) {
		e.preventDefault();
		const comp = lattice.managingComputer;
		if (!comp || comp.isLocal || !editLabel.trim() || !editTarget.trim() || busyAction) return;
		busyAction = true;
		try {
			const patch =
				comp.mode === 'ssh'
					? { label: editLabel.trim(), ssh: editTarget.trim() }
					: { label: editLabel.trim(), tailcat: editTarget.trim() };
			await lattice.updateComputerConnection(comp.id, patch);
			editing = false;
			await loadStatus(comp.id);
		} catch (err) {
			lattice.showToast(err instanceof Error ? err.message : 'could not update connection');
		} finally {
			busyAction = false;
		}
	}

	async function handleEstablishTailcat(regenerate = false) {
		if (handshakeBusy) return;
		handshakeBusy = true;
		handshakeError = '';
		const poll = setInterval(() => {
			void lattice
				.getHostTailcat()
				.then((st) => {
					hostTailcat = st;
				})
				.catch(() => {});
		}, 400);
		try {
			hostTailcat = await lattice.establishHostTailcat(regenerate);
			await loadStatus('local');
		} catch (err) {
			handshakeError = err instanceof Error ? err.message : 'Tailcat startup failed';
			lattice.showToast(handshakeError);
		} finally {
			clearInterval(poll);
			handshakeBusy = false;
		}
	}

	async function handleDisconnectTailcat() {
		if (handshakeBusy) return;
		handshakeBusy = true;
		handshakeError = '';
		try {
			hostTailcat = await lattice.disconnectHostTailcat(false);
			await loadStatus('local');
		} catch (err) {
			handshakeError = err instanceof Error ? err.message : 'Could not disconnect Tailcat';
		} finally {
			handshakeBusy = false;
		}
	}

	async function handleCopyTailcatAddr(addr: string) {
		const ok = await copyToClipboard(addr);
		if (ok) lattice.showToast('Copied Tailcat address');
	}

	async function handleRemove() {
		const comp = lattice.managingComputer;
		if (!comp || comp.isLocal || busyAction) return;
		busyAction = true;
		try {
			await lattice.removeComputer(comp.id);
		} finally {
			busyAction = false;
		}
	}

	function handleSwitch() {
		const comp = lattice.managingComputer;
		if (!comp) return;
		lattice.selectComputer(comp.id);
		lattice.closeMachineModal();
	}
</script>

{#if lattice.managingComputer}
	{@const comp = lattice.managingComputer}
	{@const isActive = comp.id === lattice.activeComputer.id}
	{@const hoverVia = lattice.computerHoverLabel(comp)}
	{@const hasExistingTailcat = Boolean(hostTailcat?.connected || hostTailcat?.has_identity)}
	<div
		{@attach attachModal}
		class="fixed inset-0 z-50 flex items-center justify-center px-4"
		role="dialog"
		aria-modal="true"
		aria-label="Manage machine {comp.label}"
		data-machine-modal
	>
		<button
			type="button"
			tabindex="-1"
			onclick={() => lattice.closeMachineModal()}
			aria-label="Close machine modal"
			data-modal-backdrop
			class="fixed inset-0 bg-black/70"
		></button>
		<div class="relative z-10 w-full max-w-md rounded-lg border border-border-strong bg-panel shadow-2xl">
			<div class="flex items-center justify-between gap-2 border-b border-border-subtle px-4 py-3">
				<div class="flex min-w-0 flex-1 items-center gap-2">
					{#if comp.isLocal}
						<Laptop class="h-4 w-4 shrink-0 text-ink-muted" />
					{:else}
						<Server class="h-4 w-4 shrink-0 text-ink-muted" />
					{/if}
					{#if editingName}
						<form onsubmit={handleSaveName} class="flex min-w-0 flex-1 items-center gap-1.5">
							<input
								{@attach focusNameInput}
								type="text"
								bind:value={editLabel}
								maxlength="80"
								aria-label="Machine name"
								data-machine-name-input
								onkeydown={(e) => {
									if (e.key === 'Escape') {
										e.stopPropagation();
										editingName = false;
										editLabel = comp.label;
									}
								}}
								class="h-7 min-w-0 flex-1 rounded border border-border-strong bg-canvas px-2 text-xs font-medium text-ink focus:border-ink-muted focus:outline-none"
							/>
							<button
								type="submit"
								disabled={!editLabel.trim() || busyAction}
								data-machine-name-save
								aria-label="Save machine name"
								title="Save name"
								class="flex h-7 w-7 shrink-0 items-center justify-center rounded border border-border-strong bg-elevated text-ink hover:bg-hover disabled:opacity-40"
							>
								<Check class="h-3.5 w-3.5" />
							</button>
							<button
								type="button"
								onclick={() => {
									editingName = false;
									editLabel = comp.label;
								}}
								aria-label="Cancel rename"
								title="Cancel"
								class="flex h-7 w-7 shrink-0 items-center justify-center rounded border border-border-subtle text-ink-dim hover:bg-hover hover:text-ink"
							>
								<X class="h-3.5 w-3.5" />
							</button>
						</form>
					{:else}
						<h2
							ondblclick={() => {
								editLabel = comp.label;
								editingName = true;
							}}
							class="truncate text-sm font-medium text-ink"
							title="Double-click to rename"
						>
							{comp.label}
						</h2>
						<button
							type="button"
							onclick={() => {
								editLabel = comp.label;
								editingName = true;
							}}
							data-machine-rename-btn
							aria-label="Rename machine"
							title="Rename machine"
							class="shrink-0 rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
						>
							<Pencil class="h-3 w-3" />
						</button>
					{/if}
				</div>
				<button
					type="button"
					onclick={() => lattice.closeMachineModal()}
					class="shrink-0 rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Close machine modal"
				>
					<X class="h-4 w-4" />
				</button>
			</div>

			<div class="flex flex-col gap-3.5 p-4">
				<!-- Connection method & live state -->
				<div class="flex flex-col gap-2.5 rounded-md border border-border-subtle bg-canvas p-3 text-xs">
					<div class="flex items-center justify-between gap-2">
						<span class="text-ink-dim">Connected via</span>
						<span class="truncate font-mono text-ink" data-machine-connected-via>
							{status?.connected_via || lattice.computerTooltip(comp)}
						</span>
					</div>

					{#if status?.browser_via}
						<div class="flex items-center justify-between gap-2">
							<span class="text-ink-dim">UI access</span>
							<span class="truncate font-mono text-ink-muted">{status.browser_via}</span>
						</div>
					{/if}

					<div class="flex items-center justify-between gap-2">
						<span class="text-ink-dim">Method</span>
						<span class="font-mono text-ink-muted">{hoverVia}</span>
					</div>

					{#if status?.local_port}
						<div class="flex items-center justify-between gap-2">
							<span class="text-ink-dim">Forwarded port</span>
							<span class="font-mono text-ink-muted">
								127.0.0.1:{status.local_port} → :{status.remote_port ?? DEFAULT_LATTICE_PORT}
							</span>
						</div>
					{/if}

					{#if comp.isLocal && hostTailcat?.address}
						<div class="flex items-center justify-between gap-2">
							<span class="text-ink-dim">Tailcat address</span>
							<div class="flex min-w-0 items-center gap-1">
								<span class="truncate font-mono text-ink" data-host-tailcat-addr>{hostTailcat.address}</span>
								<button
									type="button"
									onclick={() => hostTailcat?.address && void handleCopyTailcatAddr(hostTailcat.address)}
									class="shrink-0 rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
									title="Copy Tailcat address"
									aria-label="Copy Tailcat address"
								>
									<Copy class="h-3 w-3" />
								</button>
							</div>
						</div>
					{/if}

					<div class="h-px bg-border-subtle"></div>

					<div class="flex items-center justify-between gap-2">
						<span class="text-ink-dim">Current status</span>
						<div class="flex items-center gap-2">
							{#if handshakeBusy}
								<span class="flex items-center gap-1.5 font-mono text-[11px] text-ink-muted">
									<Loader2 class="h-3 w-3 animate-spin" />
									{hostTailcat?.stage || 'connecting…'}
								</span>
							{:else if loading}
								<span class="flex items-center gap-1.5 font-mono text-[11px] text-ink-muted">
									<Loader2 class="h-3 w-3 animate-spin" />
									Checking…
								</span>
							{:else if error}
								<span class="font-mono text-[11px] text-red-400">{error}</span>
							{:else if status?.reachable && status?.daemon_ok}
								<span
									class="flex items-center gap-1.5 font-mono text-[11px] text-emerald-400"
									data-machine-live-status="connected"
								>
									<span class="h-1.5 w-1.5 rounded-full bg-emerald-400"></span>
									Connected{status.latency_ms != null ? ` · ${status.latency_ms}ms` : ''}
								</span>
							{:else if status?.reachable}
								<span
									class="flex items-center gap-1.5 font-mono text-[11px] text-amber-300"
									data-machine-live-status="daemon-offline"
								>
									<span class="h-1.5 w-1.5 rounded-full bg-amber-300"></span>
									Bridge up · daemon offline
								</span>
							{:else}
								<span
									class="flex items-center gap-1.5 font-mono text-[11px] text-red-400"
									data-machine-live-status="offline"
								>
									<span class="h-1.5 w-1.5 rounded-full bg-red-400"></span>
									Unreachable
								</span>
							{/if}

							<button
								type="button"
								onclick={async () => {
									await lattice.reconnectMachine(comp.id);
									await loadStatus(comp.id);
								}}
								disabled={loading || handshakeBusy}
								data-machine-reconnect
								class="flex h-6 items-center gap-1 rounded border border-border-subtle bg-panel px-2 text-[10px] text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-40"
								title="Reconnect & re-check connection"
								aria-label="Reconnect now"
							>
								<RefreshCw class="h-3 w-3 {loading ? 'animate-spin' : ''}" />
								<span>Reconnect</span>
							</button>
						</div>
					</div>
				</div>

				{#if handshakeError}
					<p class="rounded bg-red-500/10 px-2.5 py-2 text-[11px] text-red-300" role="alert">
						{handshakeError}
					</p>
				{/if}

				<!-- Remote machine edit connection form -->
				{#if !comp.isLocal && editing}
					<form
						onsubmit={handleSaveConnection}
						class="flex flex-col gap-2.5 rounded-md border border-border-subtle bg-canvas p-3"
					>
						<div class="flex flex-col gap-1">
							<label for="edit-machine-label" class="text-[11px] text-ink-muted">Name</label>
							<input
								id="edit-machine-label"
								type="text"
								bind:value={editLabel}
								placeholder="Machine name"
								class="h-8 rounded border border-border-strong bg-panel px-2.5 text-xs text-ink focus:border-ink-muted focus:outline-none"
							/>
						</div>
						<div class="flex flex-col gap-1">
							<label for="edit-machine-target" class="text-[11px] text-ink-muted">
								{comp.mode === 'ssh' ? 'SSH host' : 'Tailcat address'}
							</label>
							<input
								id="edit-machine-target"
								type="text"
								bind:value={editTarget}
								placeholder={comp.mode === 'ssh' ? 'user@host' : 'tc...'}
								class="h-8 rounded border border-border-strong bg-panel px-2.5 font-mono text-xs text-ink focus:border-ink-muted focus:outline-none"
							/>
						</div>
						<div class="flex items-center justify-end gap-2 pt-1">
							<button
								type="button"
								onclick={() => {
									editing = false;
									editLabel = comp.label;
									editTarget = comp.tunnelId;
								}}
								class="h-7 rounded border border-border-subtle px-2.5 text-xs text-ink-muted hover:bg-hover hover:text-ink"
							>
								Cancel
							</button>
							<button
								type="submit"
								disabled={!editLabel.trim() || !editTarget.trim() || busyAction}
								class="flex h-7 items-center gap-1 rounded border border-border-strong bg-elevated px-3 text-xs font-medium text-ink hover:bg-hover disabled:opacity-40"
							>
								<Check class="h-3.5 w-3.5" />
								Save connection
							</button>
						</div>
					</form>
				{/if}

				<div class="flex flex-wrap items-center justify-between gap-2 pt-1">
					<div class="flex flex-wrap items-center gap-2">
						{#if !comp.isLocal}
							<button
								type="button"
								onclick={() => {
									editLabel = comp.label;
									editTarget = comp.tunnelId;
									editing = !editing;
								}}
								data-machine-edit-connection
								class="flex h-8 items-center gap-1.5 rounded border border-border-subtle px-2.5 text-xs text-ink-muted hover:bg-hover hover:text-ink"
							>
								<Pencil class="h-3 w-3" />
								Edit connection
							</button>
							<button
								type="button"
								onclick={handleRemove}
								disabled={busyAction}
								class="flex h-8 items-center gap-1.5 rounded border border-red-500/30 bg-red-500/10 px-2.5 text-xs text-red-300 hover:bg-red-500/20 disabled:opacity-40"
								data-machine-remove
							>
								<Trash2 class="h-3 w-3" />
								Remove
							</button>
						{:else}
							<button
								type="button"
								disabled={handshakeBusy}
								onclick={() => void handleEstablishTailcat(Boolean(hostTailcat?.connected))}
								data-tailcat-start
								class="flex h-8 items-center gap-1.5 rounded border border-border-strong bg-elevated px-3 text-xs font-medium text-ink hover:bg-hover disabled:opacity-40"
							>
								<RefreshCw class="h-3 w-3 {handshakeBusy ? 'animate-spin' : ''}" />
								{hostTailcat?.connected
									? 'Rotate Tailcat address'
									: hasExistingTailcat
										? 'Start Tailcat'
										: 'Enable Tailcat'}
							</button>
							{#if hostTailcat?.connected}
								<button
									type="button"
									disabled={handshakeBusy}
									onclick={() => void handleDisconnectTailcat()}
									data-tailcat-stop
									class="flex h-8 items-center gap-1.5 rounded border border-red-500/30 bg-red-500/10 px-2.5 text-xs text-red-400 hover:bg-red-500/20 disabled:opacity-40"
								>
									<PowerOff class="h-3 w-3" />
									Disconnect
								</button>
							{/if}
						{/if}
					</div>

					<div class="flex items-center gap-2">
						{#if !isActive}
							<button
								type="button"
								onclick={handleSwitch}
								class="h-8 rounded border border-border-strong bg-elevated px-3.5 text-xs font-medium text-ink hover:bg-hover"
							>
								Use this computer
							</button>
						{:else}
							<button
								type="button"
								onclick={() => lattice.closeMachineModal()}
								class="h-8 rounded border border-border-subtle px-3 text-xs text-ink-muted hover:bg-hover hover:text-ink"
							>
								Done
							</button>
						{/if}
					</div>
				</div>
			</div>
		</div>
	</div>
{/if}
