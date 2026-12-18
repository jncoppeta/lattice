<script lang="ts">
	import { X } from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';
</script>

{#if lattice.toast}
	<div
		class="pointer-events-auto fixed left-1/2 top-12 z-50 -translate-x-1/2"
		role="status"
		aria-live="polite"
	>
		<div
			class="flex items-center gap-2 rounded-full border border-border-strong bg-elevated px-3.5 py-1.5 text-xs text-ink shadow-xl"
		>
			<span class="font-medium">{lattice.toast.title}</span>
			<button
				type="button"
				onclick={() => lattice.dismissToast()}
				class="rounded-full p-0.5 text-ink-dim hover:bg-hover hover:text-ink"
				aria-label="Dismiss notification"
			>
				<X class="h-3 w-3" />
			</button>
		</div>
	</div>
{/if}
