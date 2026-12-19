<script lang="ts">
	import { page } from '$app/state';
	import { onMount } from 'svelte';

	let status = $derived(page.status || 500);
	let message = $derived(page.error?.message || 'Unexpected error');

	onMount(() => {
		// Auto-recover once if this error was caused by a stale dynamic chunk after a live update
		if (/dynamically imported module|ChunkLoadError|Importing a module script failed/i.test(message)) {
			try {
				const last = Number(window.sessionStorage.getItem('lattice:chunk-reload-at') || '0');
				if (Date.now() - last > 15_000) {
					window.sessionStorage.setItem('lattice:chunk-reload-at', String(Date.now()));
					window.location.reload();
				}
			} catch {
				/* ignore */
			}
		}
	});
</script>

<div class="flex h-screen w-screen items-center justify-center bg-canvas p-6 text-ink">
	<div class="w-full max-w-md rounded-xl border border-border-strong bg-panel p-6 shadow-xl">
		<div class="font-mono text-xs text-ink-dim">LATTICE · HTTP {status}</div>
		<h1 class="mt-1.5 text-base font-semibold text-ink">Something interrupted this view</h1>
		<p class="mt-2 font-mono text-xs text-ink-muted break-words">{message}</p>
		<div class="mt-4 flex items-center justify-end gap-2">
			<button
				type="button"
				onclick={() => (window.location.href = '/')}
				class="rounded-lg border border-border-subtle px-3 py-1.5 text-xs text-ink-muted hover:bg-hover hover:text-ink"
			>
				Home
			</button>
			<button
				type="button"
				onclick={() => window.location.reload()}
				class="rounded-lg border border-border-strong bg-elevated px-3 py-1.5 text-xs font-medium text-ink hover:bg-hover"
			>
				Reload Lattice
			</button>
		</div>
	</div>
</div>
