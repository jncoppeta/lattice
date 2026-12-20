<script lang="ts">
	import { Network, X } from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import InfoPopover from '$lib/components/InfoPopover.svelte';
	import {
		DEFAULT_AUTO_REMOVE_OFFLINE_HOURS,
		DEFAULT_LATTICE_PORT,
		isValidOfflineHours,
		isValidPort
	} from '$lib/ports';

	let busy = $state(false);
	let error = $state('');

	let settings = $derived(lattice.networkSettings);
	// Writable deriveds: reset to the saved values whenever settings (re)load.
	let listenInput = $derived(settings ? String(settings.listen_port) : '');
	let remoteInput = $derived(settings ? String(settings.default_remote_port) : '');
	let autoRemoveEnabled = $derived(settings ? settings.auto_remove_offline_enabled !== false : true);
	let autoRemoveHoursInput = $derived(
		settings ? String(settings.auto_remove_offline_hours ?? DEFAULT_AUTO_REMOVE_OFFLINE_HOURS) : '96'
	);

	let listenValid = $derived(isValidPort(listenInput.trim()));
	let remoteValid = $derived(isValidPort(remoteInput.trim()));
	let hoursValid = $derived(!autoRemoveEnabled || isValidOfflineHours(autoRemoveHoursInput.trim()));
	let listenPort = $derived(listenValid ? Number(listenInput.trim()) : null);
	let remotePort = $derived(remoteValid ? Number(remoteInput.trim()) : null);
	let autoRemoveHours = $derived(isValidOfflineHours(autoRemoveHoursInput.trim()) ? Math.round(Number(autoRemoveHoursInput.trim())) : null);

	function close() {
		lattice.networkSettingsOpen = false;
		error = '';
	}

	async function handleSubmit(e: Event) {
		e.preventDefault();
		if (!listenValid || !remoteValid || !hoursValid || busy) return;
		busy = true;
		error = '';
		try {
			await lattice.saveNetworkSettings({
				listen_port: listenPort ?? undefined,
				default_remote_port: remotePort ?? undefined,
				auto_remove_offline_enabled: autoRemoveEnabled,
				auto_remove_offline_hours: autoRemoveHours ?? undefined
			});
			lattice.showToast('Network settings saved');
		} catch (err) {
			error = err instanceof Error ? err.message : 'could not save network settings';
		} finally {
			busy = false;
		}
	}
</script>

{#if lattice.networkSettingsOpen}
	<div
		class="fixed inset-0 z-50 flex items-center justify-center px-4"
		role="dialog"
		aria-modal="true"
		aria-label="Network and ports"
		data-network-settings-modal
	>
		<button
			type="button"
			tabindex="-1"
			onclick={close}
			aria-label="Close modal"
			class="fixed inset-0 bg-black/70"
		></button>
		<div class="relative z-10 w-full max-w-md rounded-lg border border-border-strong bg-panel shadow-2xl">
			<div class="flex items-center justify-between border-b border-border-subtle px-4 py-3">
				<div class="flex items-center gap-2">
					<Network class="h-4 w-4 text-ink-muted" />
					<h2 class="text-sm font-medium text-ink">Network &amp; ports</h2>
				</div>
				<button
					type="button"
					onclick={close}
					class="rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Close modal"
				>
					<X class="h-4 w-4" />
				</button>
			</div>

			{#if !settings}
				<p class="p-4 text-xs text-ink-muted">Loading…</p>
			{:else}
				<form onsubmit={handleSubmit} class="flex flex-col gap-4 p-4">
					<div class="flex flex-col gap-1.5">
						<div class="flex items-center gap-1.5">
							<label for="net-listen-port" class="text-xs font-medium text-ink-muted">
								Web UI listening port
							</label>
							<InfoPopover
								title="Listening port"
								items={[
									`Active port: ${settings.active_port} (default ${DEFAULT_LATTICE_PORT}).`,
									settings.env_override
										? 'Locked by the PORT environment variable.'
										: 'Requires a Web UI server restart to take effect.'
								]}
								command={!settings.env_override && listenPort !== null && listenPort !== DEFAULT_LATTICE_PORT
									? `LATTICE_WEB_PORT=${listenPort}`
									: ''}
								commandLabel="CLI override"
							/>
						</div>
						<input
							id="net-listen-port"
							type="number"
							min="1"
							max="65535"
							bind:value={listenInput}
							disabled={settings.env_override}
							data-net-listen-port
							class="h-8 rounded border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink focus:border-ink-muted focus:outline-none disabled:opacity-60"
						/>
						{#if settings.env_override}
							<span class="text-[11px] text-ink-dim">Set via <code class="font-mono">PORT</code> env var.</span>
						{/if}
					</div>

					<div class="flex flex-col gap-1.5">
						<div class="flex items-center gap-1.5">
							<label for="net-remote-port" class="text-xs font-medium text-ink-muted">
								Default remote port
							</label>
							<InfoPopover
								title="Default remote port"
								items={[
									`Used when adding new remote machines (default ${DEFAULT_LATTICE_PORT}).`,
									'Can be overridden per machine when adding a connection.'
								]}
								command={remotePort !== null && remotePort !== DEFAULT_LATTICE_PORT ? `lattice tailcat serve --port ${remotePort}` : ''}
								commandLabel="Remote host command"
							/>
						</div>
						<input
							id="net-remote-port"
							type="number"
							min="1"
							max="65535"
							bind:value={remoteInput}
							data-net-remote-port
							class="h-8 rounded border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink focus:border-ink-muted focus:outline-none"
						/>
					</div>

					<div class="flex flex-col gap-2 border-t border-border-subtle pt-3">
						<div class="flex items-center justify-between gap-3">
							<div class="flex min-w-0 items-center gap-1.5">
								<span class="text-xs font-medium text-ink-muted">Auto-remove offline computers</span>
								<InfoPopover
									title="Auto-remove offline computers"
									items={[
										'Untracks disconnected machines after the timeout (default 96h).',
										'Pin laptops in Details to keep them permanently.'
									]}
								/>
							</div>
							<button
								type="button"
								role="switch"
								aria-label="Auto-remove offline computers"
								aria-checked={autoRemoveEnabled}
								data-net-auto-remove-toggle
								onclick={() => (autoRemoveEnabled = !autoRemoveEnabled)}
								class="relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors {autoRemoveEnabled
									? 'border-ink bg-ink'
									: 'border-border-strong bg-canvas'}"
							>
								<span
									class="inline-block h-3.5 w-3.5 rounded-full transition-transform {autoRemoveEnabled
										? 'translate-x-4 bg-canvas'
										: 'translate-x-0.5 bg-ink-dim'}"
								></span>
							</button>
						</div>
						{#if autoRemoveEnabled}
							<div class="flex flex-wrap items-center justify-between gap-2">
								<div class="flex items-center gap-2">
									<label for="net-offline-hours" class="text-[11px] text-ink-dim">After</label>
									<input
										id="net-offline-hours"
										type="number"
										min="1"
										max="8760"
										bind:value={autoRemoveHoursInput}
										data-net-auto-remove-hours
										class="h-7 w-20 rounded border border-border-strong bg-canvas px-2 font-mono text-xs text-ink focus:border-ink-muted focus:outline-none"
									/>
									<span class="text-[11px] text-ink-dim">hours</span>
								</div>
								<div class="flex items-center gap-1">
									{#each [{ label: '24h', h: '24' }, { label: '96h', h: '96' }, { label: '7d', h: '168' }, { label: '30d', h: '720' }] as preset (preset.h)}
										<button
											type="button"
											onclick={() => (autoRemoveHoursInput = preset.h)}
											class="rounded border px-1.5 py-0.5 font-mono text-[10px] transition-colors {autoRemoveHoursInput === preset.h
												? 'border-ink bg-ink text-canvas'
												: 'border-border-subtle bg-canvas text-ink-muted hover:text-ink'}"
										>
											{preset.label}
										</button>
									{/each}
								</div>
							</div>
						{/if}
					</div>

					{#if settings.restart_required}
						<p
							class="rounded border border-status-warn/35 bg-status-warn/10 px-2.5 py-2 text-[11px] leading-relaxed text-status-warn"
							role="status"
						>
							Saved. Restart the Lattice Web UI server to start listening on port
							<code class="font-mono">{settings.listen_port}</code>, then open it on that port.
						</p>
					{/if}
					{#if error}
						<p class="text-[11px] text-status-err" role="alert">{error}</p>
					{/if}

					<div class="flex items-center justify-end gap-2 pt-1">
						<button
							type="button"
							onclick={close}
							class="h-8 rounded border border-border-subtle px-3 text-xs text-ink-muted hover:bg-hover hover:text-ink"
						>
							Close
						</button>
						<button
							type="submit"
							disabled={!listenValid || !remoteValid || !hoursValid || busy}
							class="h-8 rounded border border-border-strong bg-elevated px-3 text-xs font-medium text-ink hover:bg-hover disabled:opacity-50"
						>
							{busy ? 'Saving…' : 'Save'}
						</button>
					</div>
				</form>
			{/if}
		</div>
	</div>
{/if}
