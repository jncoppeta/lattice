<script lang="ts">
	import { X } from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';

	let draft = $state('');
	let busy = $state(false);

	function bindInput(el: HTMLInputElement) {
		const dialog = lattice.promptDialog;
		draft = dialog?.value ?? '';
		el.focus();
		el.select();
	}

	async function handleSubmit(e: Event) {
		e.preventDefault();
		const dialog = lattice.promptDialog;
		const trimmed = draft.trim();
		if (!dialog || !trimmed || busy) return;
		busy = true;
		try {
			await dialog.onConfirm(trimmed);
			lattice.closePromptDialog();
		} catch (err) {
			lattice.showToast(err instanceof Error ? err.message : 'action failed');
		} finally {
			busy = false;
		}
	}
</script>

{#if lattice.promptDialog}
	{@const dialog = lattice.promptDialog}
	<div
		class="fixed inset-0 z-50 flex items-center justify-center px-4"
		role="dialog"
		aria-modal="true"
		aria-label={dialog.title}
		data-prompt-dialog
	>
		<button
			type="button"
			tabindex="-1"
			onclick={() => lattice.closePromptDialog()}
			aria-label="Close dialog"
			data-modal-backdrop
			class="fixed inset-0 bg-black/70"
		></button>
		<div class="relative z-10 w-full max-w-sm rounded-lg border border-border-strong bg-panel shadow-2xl">
			<div class="flex items-center justify-between border-b border-border-subtle px-4 py-3">
				<h2 class="text-sm font-medium text-ink">{dialog.title}</h2>
				<button
					type="button"
					onclick={() => lattice.closePromptDialog()}
					class="rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Close dialog"
				>
					<X class="h-4 w-4" />
				</button>
			</div>

			<form onsubmit={handleSubmit} class="flex flex-col gap-4 p-4">
				<div class="flex flex-col gap-1.5">
					<label for="prompt-dialog-input" class="text-xs font-medium text-ink-muted">
						{dialog.label}
					</label>
					<input
						id="prompt-dialog-input"
						{@attach bindInput}
						type="text"
						bind:value={draft}
						placeholder={dialog.placeholder || ''}
						class="h-8 rounded border border-border-strong bg-canvas px-2.5 text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
					/>
				</div>

				<div class="flex items-center justify-end gap-2">
					<button
						type="button"
						onclick={() => lattice.closePromptDialog()}
						class="h-8 rounded border border-border-subtle px-3 text-xs text-ink-muted hover:bg-hover hover:text-ink"
					>
						Cancel
					</button>
					<button
						type="submit"
						disabled={!draft.trim() || busy}
						class="h-8 rounded border border-border-strong bg-elevated px-3.5 text-xs font-medium text-ink hover:bg-hover disabled:cursor-not-allowed disabled:opacity-40"
					>
						{dialog.confirmLabel || 'Save'}
					</button>
				</div>
			</form>
		</div>
	</div>
{/if}
