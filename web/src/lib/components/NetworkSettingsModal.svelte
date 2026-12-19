<script lang="ts">
	import { Network, X } from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import { DEFAULT_LATTICE_PORT, isValidPort } from '$lib/ports';

	let busy = $state(false);
	let error = $state('');

	let settings = $derived(lattice.networkSettings);
	// Writable deriveds: reset to the saved values whenever settings (re)load.
	let listenInput = $derived(settings ? String(settings.listen_port) : '');
	let remoteInput = $derived(settings ? String(settings.default_remote_port) : '');

	let listenValid = $derived(isValidPort(listenInput.trim()));
	let remoteValid = $derived(isValidPort(remoteInput.trim()));
	let listenPort = $derived(listenValid ? Number(listenInput.trim()) : null);
	let remotePort = $derived(remoteValid ? Number(remoteInput.trim()) : null);

	function close() {
		lattice.networkSettingsOpen = false;
		error = '';
	}

	async function handleSubmit(e: Event) {
		e.preventDefault();
		if (!listenValid || !remoteValid || busy) return;
		busy = true;
		error = '';
		try {
			await lattice.saveNetworkSettings({
				listen_port: listenPort ?? undefined,
				default_remote_port: remotePort ?? undefined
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
						<label for="net-listen-port" class="text-xs font-medium text-ink-muted">
							Web UI listening port (this computer)
						</label>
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
						<p class="text-[11px] leading-relaxed text-ink-dim">
							Currently listening on <code class="font-mono">{settings.active_port}</code>. Default
							{DEFAULT_LATTICE_PORT}.
							{#if settings.env_override}
								Set by the <code class="font-mono">PORT</code> environment variable, so it can't be changed
								here.
							{:else if listenPort !== null && listenPort !== DEFAULT_LATTICE_PORT}
								The Lattice CLI on this computer then needs
								<code class="font-mono">--web-port {listenPort}</code>
								(or <code class="font-mono">LATTICE_WEB_PORT={listenPort}</code>).
							{/if}
						</p>
					</div>

					<div class="flex flex-col gap-1.5">
						<label for="net-remote-port" class="text-xs font-medium text-ink-muted">
							Default port for remote computers
						</label>
						<input
							id="net-remote-port"
							type="number"
							min="1"
							max="65535"
							bind:value={remoteInput}
							data-net-remote-port
							class="h-8 rounded border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink focus:border-ink-muted focus:outline-none"
						/>
						<p class="text-[11px] leading-relaxed text-ink-dim">
							Port new connections reach on the other computer. Default {DEFAULT_LATTICE_PORT}.
							{#if remotePort !== null && remotePort !== DEFAULT_LATTICE_PORT}
								Remote computers must then run
								<code class="font-mono">lattice tailcat serve --port {remotePort}</code>.
							{/if}
							Each connection can override it when you add it.
						</p>
					</div>

					{#if settings.restart_required}
						<p
							class="rounded px-2.5 py-2 text-[11px] leading-relaxed {lattice.theme === 'light'
								? 'bg-amber-50 text-amber-800'
								: 'bg-white/[0.04] text-amber-300/90'}"
							role="status"
						>
							Saved. Restart the Lattice Web UI server to start listening on port
							<code class="font-mono">{settings.listen_port}</code>, then open it on that port.
						</p>
					{/if}
					{#if error}
						<p class="text-[11px] text-red-400" role="alert">{error}</p>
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
							disabled={!listenValid || !remoteValid || busy}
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
