<script lang="ts">
	import type { ContextMenuItem } from '$lib/types';
	import { lattice } from '$lib/state/lattice.svelte';

	let menuEl: HTMLDivElement | null = null;
	let pos = $state({ x: 0, y: 0 });
	let pressingMenuItem = false;

	function clampMenu(el: HTMLDivElement) {
		menuEl = el;
		const menu = lattice.contextMenu;
		if (!menu) return;
		const pad = 8;
		const rect = el.getBoundingClientRect();
		const maxX = Math.max(pad, window.innerWidth - rect.width - pad);
		const maxY = Math.max(pad, window.innerHeight - rect.height - pad);
		pos = {
			x: Math.min(Math.max(pad, menu.x), maxX),
			y: Math.min(Math.max(pad, menu.y), maxY)
		};
		return () => {
			if (menuEl === el) menuEl = null;
		};
	}

	function handleWindowPointerDown(e: PointerEvent) {
		const menu = lattice.contextMenu;
		if (!menu) return;
		if (menuEl && e.target instanceof Node && menuEl.contains(e.target)) {
			// Guard against Safari/WebKit firing window blur before button click completes.
			pressingMenuItem = true;
			setTimeout(() => {
				pressingMenuItem = false;
			}, 400);
			return;
		}
		// Let the toggle button that opened this menu cleanly close it on click (prevents close-then-reopen flicker)
		if (menu.sourceId && e.target instanceof Element) {
			const toggleBtn = e.target.closest('[data-menu-toggle-id]');
			if (toggleBtn?.getAttribute('data-menu-toggle-id') === menu.sourceId) return;
		}
		lattice.closeContextMenu();
	}

	function handleWindowBlur() {
		if (pressingMenuItem) return;
		lattice.closeContextMenu();
	}

	function handleItemClick(item: ContextMenuItem) {
		pressingMenuItem = false;
		if (item.disabled || !item.onSelect) return;
		const fn = item.onSelect;
		lattice.closeContextMenu();
		void fn();
	}
</script>

<svelte:window
	onpointerdown={handleWindowPointerDown}
	onblur={handleWindowBlur}
	onresize={() => lattice.closeContextMenu()}
/>

{#if lattice.contextMenu}
	{@const menu = lattice.contextMenu}
	<div
		{@attach clampMenu}
		role="menu"
		tabindex="-1"
		aria-label={menu.title || 'Context menu'}
		data-context-menu
		style="left: {pos.x || menu.x}px; top: {pos.y || menu.y}px;"
		oncontextmenu={(e) => e.preventDefault()}
		class="fixed z-50 min-w-52 max-w-64 rounded-lg border border-border-strong bg-elevated/95 p-1 shadow-2xl backdrop-blur-sm select-none"
	>
		{#if menu.title}
			<div class="flex items-center justify-between gap-2 px-2.5 py-1.5">
				<span class="truncate text-[11px] font-medium text-ink">{menu.title}</span>
				{#if menu.subtitle}
					<span class="shrink-0 font-mono text-[10px] text-ink-dim">{menu.subtitle}</span>
				{/if}
			</div>
			<div class="my-1 h-px bg-border-subtle"></div>
		{/if}

		{#each menu.items as item (item.id)}
			{#if item.dividerBefore}
				<div class="my-1 h-px bg-border-subtle"></div>
			{/if}
			{#if item.sectionLabel}
				<div class="px-2.5 pb-0.5 pt-1 text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
					{item.sectionLabel}
				</div>
			{:else}
				<button
					type="button"
					role="menuitem"
					disabled={item.disabled}
					onclick={() => handleItemClick(item)}
					class="flex w-full items-center justify-between gap-3 rounded px-2.5 py-1.5 text-left text-xs transition-colors disabled:cursor-not-allowed disabled:text-ink-dim {item.danger
						? 'text-status-err enabled:hover:bg-status-err/15'
						: 'text-ink enabled:hover:bg-hover'}"
				>
					<span class="truncate">{item.label}</span>
					{#if item.shortcut}
						<span class="shrink-0 font-mono text-[10px] text-ink-dim">{item.shortcut}</span>
					{/if}
				</button>
			{/if}
		{/each}
	</div>
{/if}
