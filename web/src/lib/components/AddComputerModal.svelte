<script lang="ts">
	import { Link2, X } from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import { DEFAULT_LATTICE_PORT } from '$lib/ports';

	let mode = $state<'ssh' | 'tailcat'>('ssh');
	let label = $state('');
	let target = $state('');
	let defaultRemotePort = $derived(lattice.networkSettings?.default_remote_port ?? DEFAULT_LATTICE_PORT);
	let remotePortInput = $state('');
	let busy = $state(false);

	let parsedPort = $derived.by(() => {
		const n = Number(remotePortInput.trim());
		return Number.isInteger(n) && n >= 1 && n <= 65535 ? n : defaultRemotePort;
	});
	let portValid = $derived.by(() => {
		const raw = remotePortInput.trim();
		if (!raw) return true;
		const n = Number(raw);
		return Number.isInteger(n) && n >= 1 && n <= 65535;
	});

	let conflict = $derived(lattice.findComputerConflict(mode, label, target, parsedPort));
	let conflictMessage = $derived.by(() => {
		if (!conflict) return '';
		const existingMethod = conflict.mode === 'tailcat' ? 'Tailcat' : 'SSH';
		const requestedMethod = mode === 'tailcat' ? 'Tailcat' : 'SSH';
		if (conflict.mode !== mode) {
			return `Host "${conflict.label}" is already connected via ${existingMethod} and cannot also be connected via ${requestedMethod}. Disconnect ${existingMethod} first.`;
		}
		return `Host "${conflict.label}" is already connected via ${existingMethod}.`;
	});

	function focusOnMount(el: HTMLInputElement) {
		el.focus();
	}

	function close() {
		lattice.addComputerOpen = false;
	}

	// Mounted only while the modal is open (see +page.svelte), so this runs per open.
	void lattice.loadNetworkSettings();

	async function handleSubmit(e: Event) {
		e.preventDefault();
		if (!label.trim() || !target.trim() || !portValid || busy || conflict) return;
		busy = true;
		try {
			await lattice.addComputer(mode, label, target, parsedPort);
			label = '';
			target = '';
			remotePortInput = '';
		} catch (err) {
			lattice.showToast(err instanceof Error ? err.message : 'could not add computer');
		} finally {
			busy = false;
		}
	}
</script>

{#if lattice.addComputerOpen}
	<div
		class="fixed inset-0 z-50 flex items-center justify-center px-4"
		role="dialog"
		aria-modal="true"
		aria-label="Add computer"
		data-add-computer-modal
	>
		<button
			type="button"
			tabindex="-1"
			onclick={close}
			aria-label="Close modal"
			data-modal-backdrop
			class="fixed inset-0 bg-black/70"
		></button>
		<div class="relative z-10 w-full max-w-md rounded-lg border border-border-strong bg-panel shadow-2xl">
			<div class="flex items-center justify-between border-b border-border-subtle px-4 py-3">
				<div class="flex items-center gap-2">
					<Link2 class="h-4 w-4 text-ink-muted" />
					<h2 class="text-sm font-medium text-ink">Add computer</h2>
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

			<form onsubmit={handleSubmit} class="flex flex-col gap-4 p-4">
				<div class="flex gap-2">
					<button
						type="button"
						onclick={() => (mode = 'ssh')}
						data-mode-btn="ssh"
						class="h-8 flex-1 rounded border px-3 text-xs {mode === 'ssh'
							? 'border-border-strong bg-elevated font-medium text-ink'
							: 'border-border-subtle text-ink-muted'}"
					>
						SSH
					</button>
					<button
						type="button"
						onclick={() => (mode = 'tailcat')}
						data-mode-btn="tailcat"
						class="h-8 flex-1 rounded border px-3 text-xs {mode === 'tailcat'
							? 'border-border-strong bg-elevated font-medium text-ink'
							: 'border-border-subtle text-ink-muted'}"
					>
						Tailcat
					</button>
				</div>

				<p class="text-[11px] leading-relaxed text-ink-dim">
					One connection method per host. A host connected via Tailcat cannot also be connected via SSH.
				</p>

				<div class="flex flex-col gap-1.5">
					<label for="computer-label" class="text-xs font-medium text-ink-muted">Name</label>
					<input
						id="computer-label"
						{@attach focusOnMount}
						type="text"
						bind:value={label}
						placeholder="ai-server"
						class="h-8 rounded border border-border-strong bg-canvas px-2.5 text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
					/>
				</div>

				<div class="flex flex-col gap-1.5">
					<label for="computer-target" class="text-xs font-medium text-ink-muted">
						{mode === 'ssh' ? 'SSH host' : 'Tailcat address'}
					</label>
					<input
						id="computer-target"
						type="text"
						bind:value={target}
						placeholder={mode === 'ssh' ? 'user@host' : 'tc...'}
						class="h-8 rounded border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
					/>
				</div>

				<div class="flex flex-col gap-1.5">
					<label for="computer-remote-port" class="text-xs font-medium text-ink-muted">
						Remote Lattice port
					</label>
					<input
						id="computer-remote-port"
						type="number"
						min="1"
						max="65535"
						bind:value={remotePortInput}
						placeholder={String(defaultRemotePort)}
						data-computer-remote-port
						class="h-8 rounded border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
					/>
					<p class="text-[11px] leading-relaxed text-ink-dim">
						{#if mode === 'tailcat'}
							On the other computer, only the Lattice CLI is needed: run
							<code class="font-mono">lattice tailcat serve{parsedPort !== DEFAULT_LATTICE_PORT
									? ` --port ${parsedPort}`
									: ''}</code>
							and paste the <code class="font-mono">tc…</code> address it prints.
						{:else}
							On the other computer, run
							<code class="font-mono">lattice host start{parsedPort !== DEFAULT_LATTICE_PORT
									? ` --port ${parsedPort}`
									: ''}</code>.
						{/if}
						Leave empty for port {defaultRemotePort}.
					</p>
				</div>

				{#if conflictMessage}
					<p
						class="rounded px-2.5 py-2 text-[11px] leading-relaxed {lattice.theme === 'light'
							? 'bg-amber-50 text-amber-800'
							: 'bg-white/[0.04] text-amber-300/90'}"
						role="alert"
					>
						{conflictMessage}
					</p>
				{/if}

				<div class="flex items-center justify-end gap-2 pt-1">
					<button
						type="button"
						onclick={close}
						class="h-8 rounded border border-border-subtle px-3 text-xs text-ink-muted hover:bg-hover hover:text-ink"
					>
						Cancel
					</button>
					<button
						type="submit"
						disabled={!label.trim() || !target.trim() || !portValid || busy || Boolean(conflict)}
						class="h-8 rounded border border-border-strong bg-elevated px-3.5 text-xs font-medium text-ink hover:bg-hover disabled:cursor-not-allowed disabled:opacity-40"
					>
						{mode === 'ssh' ? 'Connect with SSH' : 'Connect with Tailcat'}
					</button>
				</div>
			</form>
		</div>
	</div>
{/if}
