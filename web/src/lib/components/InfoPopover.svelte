<script lang="ts">
	import { Check, Copy, Info, X } from 'lucide-svelte';

	let {
		title,
		items = [],
		command = '',
		commandLabel = '',
		ariaLabel = ''
	}: {
		title: string;
		items?: string[];
		command?: string;
		commandLabel?: string;
		ariaLabel?: string;
	} = $props();

	let open = $state(false);
	let copied = $state(false);
	let triggerEl = $state<HTMLButtonElement | null>(null);
	let popoverEl = $state<HTMLDivElement | null>(null);
	let coords = $state<{ top: number; left: number; width: number }>({
		top: 0,
		left: 12,
		width: 280
	});

	function updatePosition() {
		if (!triggerEl || typeof window === 'undefined') return;
		const rect = triggerEl.getBoundingClientRect();
		const margin = 12;
		const maxW = Math.min(300, Math.max(220, window.innerWidth - margin * 2));
		let left = rect.left + rect.width / 2 - maxW / 2;
		left = Math.max(margin, Math.min(left, window.innerWidth - maxW - margin));

		const estHeight = popoverEl?.offsetHeight || 160;
		const spaceBelow = window.innerHeight - rect.bottom - margin;
		let top = rect.bottom + 8;
		if (spaceBelow < estHeight && rect.top - margin > spaceBelow) {
			top = Math.max(margin, rect.top - estHeight - 8);
		}
		coords = { top, left, width: maxW };
	}

	function toggle(e: MouseEvent) {
		e.stopPropagation();
		e.preventDefault();
		if (open) {
			open = false;
			return;
		}
		open = true;
		updatePosition();
		requestAnimationFrame(() => updatePosition());
	}

	function copyCommand(e: MouseEvent) {
		e.stopPropagation();
		if (!command) return;
		void navigator.clipboard?.writeText(command).then(() => {
			copied = true;
			setTimeout(() => {
				copied = false;
			}, 1500);
		});
	}

	$effect(() => {
		if (!open || typeof window === 'undefined') return;
		const onDocClick = (ev: MouseEvent) => {
			const target = ev.target as Node | null;
			if (!target) return;
			if (triggerEl?.contains(target) || popoverEl?.contains(target)) return;
			open = false;
		};
		const onKey = (ev: KeyboardEvent) => {
			if (ev.key === 'Escape') {
				ev.stopPropagation();
				open = false;
			}
		};
		const onViewportChange = () => updatePosition();
		window.addEventListener('pointerdown', onDocClick, true);
		window.addEventListener('keydown', onKey, true);
		window.addEventListener('resize', onViewportChange);
		window.addEventListener('scroll', onViewportChange, true);
		return () => {
			window.removeEventListener('pointerdown', onDocClick, true);
			window.removeEventListener('keydown', onKey, true);
			window.removeEventListener('resize', onViewportChange);
			window.removeEventListener('scroll', onViewportChange, true);
		};
	});
</script>

<span class="inline-flex shrink-0 items-center">
	<button
		bind:this={triggerEl}
		type="button"
		onclick={toggle}
		aria-label={ariaLabel || `More info about ${title}`}
		aria-expanded={open}
		aria-haspopup="dialog"
		data-info-popover-trigger
		class="inline-flex h-5 w-5 shrink-0 items-center justify-center rounded-full border border-border-subtle bg-canvas/80 text-ink-muted transition-colors hover:border-border-strong hover:bg-hover hover:text-ink focus:outline-none focus:ring-2 focus:ring-ink/30"
	>
		<Info class="h-3 w-3" />
	</button>
</span>

{#if open}
	<div
		bind:this={popoverEl}
		role="dialog"
		tabindex="-1"
		aria-label={title}
		data-info-popover-panel
		onclick={(e) => e.stopPropagation()}
		onkeydown={(e) => e.stopPropagation()}
		style="top: {coords.top}px; left: {coords.left}px; width: {coords.width}px;"
		class="fixed z-[120] rounded-xl border border-border-strong bg-elevated p-3 text-left shadow-xl"
	>
		<div class="flex items-start justify-between gap-2">
			<div class="text-[12px] font-semibold text-ink leading-snug">{title}</div>
			<button
				type="button"
				onclick={() => (open = false)}
				aria-label="Close info"
				class="-mr-1 -mt-0.5 flex h-5 w-5 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
			>
				<X class="h-3 w-3" />
			</button>
		</div>

		{#if items.length > 0}
			<ul class="mt-2 flex flex-col gap-1.5 text-[11.5px] leading-snug text-ink-muted">
				{#each items as item, idx (idx)}
					<li class="flex items-start gap-2">
						<span class="mt-1.5 h-1 w-1 shrink-0 rounded-full bg-ink-dim"></span>
						<span class="min-w-0 flex-1">{item}</span>
					</li>
				{/each}
			</ul>
		{/if}

		{#if command}
			<div class="mt-2.5 border-t border-border-subtle pt-2">
				{#if commandLabel}
					<div class="mb-1 text-[10px] font-medium tracking-wide text-ink-dim uppercase">
						{commandLabel}
					</div>
				{/if}
				<div class="flex items-start gap-1.5 rounded-lg border border-border-subtle bg-canvas px-2 py-1.5">
					<code class="min-w-0 flex-1 break-words font-mono text-[10.5px] leading-snug text-ink">
						{command}
					</code>
					<button
						type="button"
						onclick={copyCommand}
						aria-label="Copy command"
						class="inline-flex h-6 shrink-0 items-center gap-1 rounded border border-border-subtle bg-panel px-1.5 text-[10.5px] text-ink-muted hover:border-border-strong hover:text-ink"
					>
						{#if copied}
							<Check class="h-3 w-3 text-status-ok" />
							<span>Copied</span>
						{:else}
							<Copy class="h-3 w-3" />
							<span>Copy</span>
						{/if}
					</button>
				</div>
			</div>
		{/if}
	</div>
{/if}
