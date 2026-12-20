<script lang="ts">
	import { onDestroy } from 'svelte';
	import {
		ArrowDown,
		ArrowLeft,
		ArrowRight,
		ArrowUp,
		ClipboardPaste,
		Copy,
		CornerDownLeft,
		Keyboard,
		Lock,
		Paperclip
	} from 'lucide-svelte';
	import {
		latchState,
		type ModifierLatch,
		type ModifierName,
		type SpecialKeyName
	} from '$lib/terminal/keys';
	import { isVirtualKeyboardOpen } from '$lib/terminal/viewport';
	import { latticeSettings } from '$lib/state/settings.svelte';

	let {
		latch,
		keyboardOpen = false,
		onToggleModifier,
		onSpecialKey,
		onCopy,
		onPaste,
		onAttach = undefined,
		onToggleKeyboard
	}: {
		latch: ModifierLatch;
		keyboardOpen?: boolean;
		onToggleModifier: (mod: ModifierName) => void;
		onSpecialKey: (key: SpecialKeyName) => void;
		onCopy: () => void | Promise<void>;
		onPaste: () => void | Promise<void>;
		onAttach?: () => void;
		onToggleKeyboard: () => void;
	} = $props();

	let repeatDelay: ReturnType<typeof setTimeout> | null = null;
	let repeatInterval: ReturnType<typeof setInterval> | null = null;
	let startPoint: { x: number; y: number } | null = null;
	let didRepeat = false;
	let didDrag = false;
	let activeRepeatKey: SpecialKeyName | null = null;

	let canScrollLeft = $state(false);
	let canScrollRight = $state(false);

	// Track inputmode="none" suppression so tapping toolbar keys while keyboard is down
	// never unexpectedly pops Android Chrome's soft keyboard back up (Ovis KeyBar pattern).
	let heldInputEl: HTMLElement | null = null;
	let heldInputPrevMode: string | null = null;
	let heldInputTimer: ReturnType<typeof setTimeout> | null = null;

	function vibrate(ms: number) {
		if (!latticeSettings.data.keyBarHaptics) return;
		if (typeof navigator !== 'undefined' && typeof navigator.vibrate === 'function') {
			try {
				navigator.vibrate(ms);
			} catch {
				/* ignore unsupported platforms */
			}
		}
	}

	function releaseHeldKeyboard() {
		if (heldInputTimer) {
			clearTimeout(heldInputTimer);
			heldInputTimer = null;
		}
		if (!heldInputEl) return;
		const el = heldInputEl;
		const prev = heldInputPrevMode;
		heldInputEl = null;
		heldInputPrevMode = null;
		if (prev === null) {
			el.removeAttribute('inputmode');
		} else {
			el.setAttribute('inputmode', prev);
		}
	}

	function scheduleReleaseHeldKeyboard() {
		if (!heldInputEl) return;
		if (heldInputTimer) clearTimeout(heldInputTimer);
		heldInputTimer = setTimeout(() => {
			heldInputTimer = null;
			releaseHeldKeyboard();
		}, 0);
	}

	function holdKeyboardForTap(e: PointerEvent) {
		if (e.pointerType !== 'touch') return;
		if (isVirtualKeyboardOpen()) return;
		const active = document.activeElement;
		if (
			active instanceof HTMLTextAreaElement ||
			active instanceof HTMLInputElement
		) {
			if (heldInputEl !== active) {
				releaseHeldKeyboard();
				heldInputEl = active;
				heldInputPrevMode = active.getAttribute('inputmode');
				active.setAttribute('inputmode', 'none');
			}
		}
	}

	function stopRepeat() {
		if (repeatDelay) {
			clearTimeout(repeatDelay);
			repeatDelay = null;
		}
		if (repeatInterval) {
			clearInterval(repeatInterval);
			repeatInterval = null;
		}
		startPoint = null;
		activeRepeatKey = null;
	}

	/** Keep focus on xterm's textarea so tapping keys never drops an open soft keyboard. */
	function keepFocus(e: Event) {
		e.preventDefault();
		if (e instanceof PointerEvent) {
			holdKeyboardForTap(e);
		}
	}

	function handleKeyPointerDown(e: PointerEvent) {
		keepFocus(e);
	}

	function handleKeyPointerEnd() {
		scheduleReleaseHeldKeyboard();
	}

	function handleTapSpecial(key: SpecialKeyName) {
		scheduleReleaseHeldKeyboard();
		vibrate(8);
		onSpecialKey(key);
	}

	function handleTapModifier(mod: ModifierName) {
		scheduleReleaseHeldKeyboard();
		vibrate(8);
		onToggleModifier(mod);
	}

	/**
	 * Scroll-safe hold-to-repeat for arrow keys:
	 * - Never fires on pointerdown (so swiping horizontally across arrows never fires an arrow)
	 * - After 380ms stationary hold, begins repeating every 65ms
	 * - Moving >10px cancels repeat AND suppresses the subsequent click
	 * - Single tap fires cleanly on click
	 */
	function handleRepeatableDown(e: PointerEvent, key: SpecialKeyName) {
		keepFocus(e);
		stopRepeat();
		didRepeat = false;
		didDrag = false;
		activeRepeatKey = key;
		startPoint = { x: e.clientX, y: e.clientY };
		repeatDelay = setTimeout(() => {
			repeatDelay = null;
			if (didDrag || activeRepeatKey !== key) return;
			didRepeat = true;
			vibrate(6);
			onSpecialKey(key);
			repeatInterval = setInterval(() => {
				onSpecialKey(key);
			}, 65);
		}, 380);
	}

	function handleRepeatableMove(e: PointerEvent) {
		if (!startPoint) return;
		const dx = e.clientX - startPoint.x;
		const dy = e.clientY - startPoint.y;
		if (Math.hypot(dx, dy) > 10) {
			didDrag = true;
			stopRepeat();
		}
	}

	function handleRepeatableUp() {
		stopRepeat();
		scheduleReleaseHeldKeyboard();
	}

	function handleRepeatableClick(key: SpecialKeyName) {
		scheduleReleaseHeldKeyboard();
		const skip = didRepeat || didDrag;
		didRepeat = false;
		didDrag = false;
		if (skip) return;
		vibrate(8);
		onSpecialKey(key);
	}

	function handleKeyboardButtonDown(e: PointerEvent) {
		e.preventDefault();
		releaseHeldKeyboard();
	}

	function handleKeyboardButtonClick() {
		releaseHeldKeyboard();
		vibrate(8);
		onToggleKeyboard();
	}

	function attachScrollRow(node: HTMLDivElement) {
		const updateEdges = () => {
			canScrollLeft = node.scrollLeft > 4;
			canScrollRight = node.scrollLeft + node.clientWidth < node.scrollWidth - 4;
		};
		updateEdges();
		node.addEventListener('scroll', updateEdges, { passive: true });
		const ro = new ResizeObserver(updateEdges);
		ro.observe(node);
		return () => {
			node.removeEventListener('scroll', updateEdges);
			ro.disconnect();
		};
	}

	function modClasses(mod: ModifierName): string {
		const st = latchState(latch, mod);
		if (st === 'locked') {
			return 'border-ink bg-ink text-canvas font-semibold shadow-xs';
		}
		if (st === 'once') {
			return 'border-border-strong bg-hover text-ink ring-1 ring-ink/30';
		}
		return 'border-border-subtle bg-canvas text-ink-muted hover:text-ink';
	}

	onDestroy(() => {
		stopRepeat();
		releaseHeldKeyboard();
	});
</script>

<svelte:window onblur={() => { stopRepeat(); releaseHeldKeyboard(); }} />

<!-- Pinned mobile keyboard shortcut toolbar (scrollable keys + pinned right Enter & Keyboard toggle) -->
<div
	role="toolbar"
	aria-label="Mobile terminal keyboard shortcuts"
	tabindex="-1"
	class="mobile-key-bar shrink-0 items-center gap-1 border-t border-border-subtle bg-panel/95 px-1.5 py-1.5 backdrop-blur-sm select-none"
	data-mobile-key-bar
	data-key-bar-layout={latticeSettings.data.keyBarLayout}
	oncontextmenu={(e) => e.preventDefault()}
>
	<!-- Scrollable keycap row with subtle overflow edge fades -->
	<div class="relative flex min-w-0 flex-1 items-center">
		<div
			{@attach attachScrollRow}
			data-mobile-key-bar-scroll
			class="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
			style="touch-action: pan-x; overscroll-behavior-x: contain;"
		>
			<button
				type="button"
				tabindex="-1"
				onpointerdown={handleKeyPointerDown}
				onpointerup={handleKeyPointerEnd}
				onpointercancel={handleKeyPointerEnd}
				onmousedown={keepFocus}
				onclick={() => handleTapSpecial('Escape')}
				data-key="Esc"
				class="flex h-9 min-w-10 shrink-0 items-center justify-center rounded-md border border-border-subtle bg-canvas px-2 font-mono text-[11px] font-medium text-ink-muted active:bg-hover active:text-ink"
			>
				Esc
			</button>

			<button
				type="button"
				tabindex="-1"
				onpointerdown={handleKeyPointerDown}
				onpointerup={handleKeyPointerEnd}
				onpointercancel={handleKeyPointerEnd}
				onmousedown={keepFocus}
				onclick={() => handleTapSpecial('Tab')}
				data-key="Tab"
				aria-label={latch.held.shift ? 'Shift Tab' : 'Tab'}
				class="flex h-9 min-w-10 shrink-0 items-center justify-center rounded-md border px-2 font-mono text-[11px] font-medium active:bg-hover active:text-ink {latch.held.shift
					? 'border-status-info/55 bg-status-info/12 text-status-info'
					: 'border-border-subtle bg-canvas text-ink-muted'}"
			>
				{latch.held.shift ? '⇧Tab' : 'Tab'}
			</button>

			{#if latticeSettings.data.keyBarLayout !== 'lean'}
				<!-- Shift: tap once = armed, tap twice = locked, tap again = off -->
				<button
					type="button"
					tabindex="-1"
					onpointerdown={handleKeyPointerDown}
					onpointerup={handleKeyPointerEnd}
					onpointercancel={handleKeyPointerEnd}
					onmousedown={keepFocus}
					onclick={() => handleTapModifier('shift')}
					data-key="Shift"
					data-latch={latchState(latch, 'shift')}
					aria-pressed={latch.held.shift}
					aria-label={latch.locked.shift
						? 'Shift, locked'
						: latch.held.shift
							? 'Shift, armed'
							: 'Shift'}
					title="Shift (tap once for next key, tap twice to lock)"
					class="relative flex h-9 min-w-12 shrink-0 items-center justify-center gap-1 rounded-md border px-2 font-mono text-[11px] font-medium transition-colors {modClasses(
						'shift'
					)}"
				>
					<span>Shift</span>
					{#if latch.locked.shift}
						<Lock class="h-2.5 w-2.5 text-canvas" />
					{:else if latch.held.shift}
						<span class="h-1.5 w-1.5 rounded-full bg-status-info" aria-hidden="true"></span>
					{/if}
				</button>
			{/if}

			<!-- Ctrl: tap once = armed, tap twice = locked, tap again = off -->
			<button
				type="button"
				tabindex="-1"
				onpointerdown={handleKeyPointerDown}
				onpointerup={handleKeyPointerEnd}
				onpointercancel={handleKeyPointerEnd}
				onmousedown={keepFocus}
				onclick={() => handleTapModifier('ctrl')}
				data-key="Ctrl"
				data-latch={latchState(latch, 'ctrl')}
				aria-pressed={latch.held.ctrl}
				aria-label={latch.locked.ctrl
					? 'Ctrl, locked'
					: latch.held.ctrl
						? 'Ctrl, armed'
						: 'Ctrl'}
				title="Ctrl (tap once for next key, tap twice to lock)"
				class="relative flex h-9 min-w-11 shrink-0 items-center justify-center gap-1 rounded-md border px-2 font-mono text-[11px] font-medium transition-colors {modClasses(
					'ctrl'
				)}"
			>
				<span>Ctrl</span>
				{#if latch.locked.ctrl}
					<Lock class="h-2.5 w-2.5 text-canvas" />
				{:else if latch.held.ctrl}
					<span class="h-1.5 w-1.5 rounded-full bg-status-info" aria-hidden="true"></span>
				{/if}
			</button>

			{#if latticeSettings.data.keyBarLayout !== 'lean'}
				<!-- Alt: tap once = armed, tap twice = locked, tap again = off -->
				<button
					type="button"
					tabindex="-1"
					onpointerdown={handleKeyPointerDown}
					onpointerup={handleKeyPointerEnd}
					onpointercancel={handleKeyPointerEnd}
					onmousedown={keepFocus}
					onclick={() => handleTapModifier('alt')}
					data-key="Alt"
					data-latch={latchState(latch, 'alt')}
					aria-pressed={latch.held.alt}
					aria-label={latch.locked.alt ? 'Alt, locked' : latch.held.alt ? 'Alt, armed' : 'Alt'}
					title="Alt (tap once for next key, tap twice to lock)"
					class="relative flex h-9 min-w-10 shrink-0 items-center justify-center gap-1 rounded-md border px-2 font-mono text-[11px] font-medium transition-colors {modClasses(
						'alt'
					)}"
				>
					<span>Alt</span>
					{#if latch.locked.alt}
						<Lock class="h-2.5 w-2.5 text-canvas" />
					{:else if latch.held.alt}
						<span class="h-1.5 w-1.5 rounded-full bg-status-info" aria-hidden="true"></span>
					{/if}
				</button>
			{/if}

			<button
				type="button"
				tabindex="-1"
				onpointerdown={handleKeyPointerDown}
				onpointerup={handleKeyPointerEnd}
				onpointercancel={handleKeyPointerEnd}
				onmousedown={keepFocus}
				onclick={() => handleTapSpecial('CtrlC')}
				data-key="^C"
				aria-label="Interrupt (Ctrl+C)"
				title="Interrupt (Ctrl+C)"
				class="flex h-9 min-w-9 shrink-0 items-center justify-center rounded-md border border-border-subtle bg-canvas px-2 font-mono text-[11px] font-medium text-ink-muted active:bg-hover active:text-ink"
			>
				^C
			</button>

			<button
				type="button"
				tabindex="-1"
				onpointerdown={(e) => handleRepeatableDown(e, 'ArrowUp')}
				onpointermove={handleRepeatableMove}
				onpointerup={handleRepeatableUp}
				onpointercancel={handleRepeatableUp}
				onmousedown={keepFocus}
				onclick={() => handleRepeatableClick('ArrowUp')}
				data-key="ArrowUp"
				aria-label="Up arrow"
				class="flex h-9 w-9 shrink-0 items-center justify-center rounded-md border border-border-subtle bg-canvas text-ink-muted active:bg-hover active:text-ink"
			>
				<ArrowUp class="h-3.5 w-3.5" />
			</button>

			<button
				type="button"
				tabindex="-1"
				onpointerdown={(e) => handleRepeatableDown(e, 'ArrowDown')}
				onpointermove={handleRepeatableMove}
				onpointerup={handleRepeatableUp}
				onpointercancel={handleRepeatableUp}
				onmousedown={keepFocus}
				onclick={() => handleRepeatableClick('ArrowDown')}
				data-key="ArrowDown"
				aria-label="Down arrow"
				class="flex h-9 w-9 shrink-0 items-center justify-center rounded-md border border-border-subtle bg-canvas text-ink-muted active:bg-hover active:text-ink"
			>
				<ArrowDown class="h-3.5 w-3.5" />
			</button>

			<button
				type="button"
				tabindex="-1"
				onpointerdown={(e) => handleRepeatableDown(e, 'ArrowLeft')}
				onpointermove={handleRepeatableMove}
				onpointerup={handleRepeatableUp}
				onpointercancel={handleRepeatableUp}
				onmousedown={keepFocus}
				onclick={() => handleRepeatableClick('ArrowLeft')}
				data-key="ArrowLeft"
				aria-label="Left arrow"
				class="flex h-9 w-9 shrink-0 items-center justify-center rounded-md border border-border-subtle bg-canvas text-ink-muted active:bg-hover active:text-ink"
			>
				<ArrowLeft class="h-3.5 w-3.5" />
			</button>

			<button
				type="button"
				tabindex="-1"
				onpointerdown={(e) => handleRepeatableDown(e, 'ArrowRight')}
				onpointermove={handleRepeatableMove}
				onpointerup={handleRepeatableUp}
				onpointercancel={handleRepeatableUp}
				onmousedown={keepFocus}
				onclick={() => handleRepeatableClick('ArrowRight')}
				data-key="ArrowRight"
				aria-label="Right arrow"
				class="flex h-9 w-9 shrink-0 items-center justify-center rounded-md border border-border-subtle bg-canvas text-ink-muted active:bg-hover active:text-ink"
			>
				<ArrowRight class="h-3.5 w-3.5" />
			</button>

			<button
				type="button"
				tabindex="-1"
				onpointerdown={handleKeyPointerDown}
				onpointerup={handleKeyPointerEnd}
				onpointercancel={handleKeyPointerEnd}
				onmousedown={keepFocus}
				onclick={() => {
					scheduleReleaseHeldKeyboard();
					vibrate(8);
					void onCopy();
				}}
				data-key="Copy"
				aria-label="Copy or select terminal text"
				title="Copy"
				class="flex h-9 shrink-0 items-center justify-center gap-1 rounded-md border border-border-subtle bg-canvas px-2 font-mono text-[11px] font-medium text-ink-muted active:bg-hover active:text-ink"
			>
				<Copy class="h-3 w-3" />
				<span>Copy</span>
			</button>

			<button
				type="button"
				tabindex="-1"
				onpointerdown={handleKeyPointerDown}
				onpointerup={handleKeyPointerEnd}
				onpointercancel={handleKeyPointerEnd}
				onmousedown={keepFocus}
				onclick={() => {
					scheduleReleaseHeldKeyboard();
					vibrate(8);
					void onPaste();
				}}
				data-key="Paste"
				aria-label="Paste clipboard into terminal"
				title="Paste"
				class="flex h-9 shrink-0 items-center justify-center gap-1 rounded-md border border-border-subtle bg-canvas px-2 font-mono text-[11px] font-medium text-ink-muted active:bg-hover active:text-ink"
			>
				<ClipboardPaste class="h-3 w-3" />
				<span>Paste</span>
			</button>

			{#if onAttach && latticeSettings.data.terminalAttachButton}
				<button
					type="button"
					tabindex="-1"
					onpointerdown={handleKeyPointerDown}
					onpointerup={handleKeyPointerEnd}
					onpointercancel={handleKeyPointerEnd}
					onmousedown={keepFocus}
					onclick={() => {
						scheduleReleaseHeldKeyboard();
						vibrate(8);
						onAttach();
					}}
					data-key="Attach"
					aria-label="Attach image or file to terminal"
					title="Attach image or file"
					class="flex h-9 shrink-0 items-center justify-center gap-1 rounded-md border border-border-subtle bg-canvas px-2 font-mono text-[11px] font-medium text-ink-muted active:bg-hover active:text-ink"
				>
					<Paperclip class="h-3 w-3" />
					<span>Attach</span>
				</button>
			{/if}
		</div>

		{#if canScrollLeft}
			<div
				class="pointer-events-none absolute top-0 bottom-0 left-0 w-4 bg-gradient-to-r from-panel to-transparent"
				aria-hidden="true"
			></div>
		{/if}
		{#if canScrollRight}
			<div
				class="pointer-events-none absolute top-0 right-0 bottom-0 w-4 bg-gradient-to-l from-panel to-transparent"
				aria-hidden="true"
			></div>
		{/if}
	</div>

	<!-- Pinned right group (always one thumb away, never scrolls off-screen) -->
	<div class="flex shrink-0 items-center gap-1 border-l border-border-subtle pl-1">
		<button
			type="button"
			tabindex="-1"
			onpointerdown={handleKeyPointerDown}
			onpointerup={handleKeyPointerEnd}
			onpointercancel={handleKeyPointerEnd}
			onmousedown={keepFocus}
			onclick={() => handleTapSpecial('Enter')}
			data-key="Enter"
			aria-label={latch.held.shift || latch.held.alt ? 'Shift Enter (newline)' : 'Enter'}
			title={latch.held.shift || latch.held.alt ? 'Shift+Enter (newline)' : 'Enter'}
			class="flex h-9 min-w-11 shrink-0 items-center justify-center gap-0.5 rounded-md border px-2 font-mono text-[11px] font-medium active:bg-hover {latch.held.shift ||
			latch.held.alt
				? 'border-status-info/60 bg-status-info/15 text-status-info'
				: 'border-border-strong bg-elevated text-ink'}"
		>
			{#if latch.held.shift || latch.held.alt}
				<span class="text-[10px]">⇧</span>
			{/if}
			<CornerDownLeft class="h-3.5 w-3.5" />
		</button>

		<button
			type="button"
			tabindex="-1"
			onpointerdown={handleKeyboardButtonDown}
			onmousedown={keepFocus}
			onclick={handleKeyboardButtonClick}
			data-key="Keyboard"
			aria-pressed={keyboardOpen}
			aria-label={keyboardOpen ? 'Hide keyboard' : 'Show keyboard'}
			title={keyboardOpen ? 'Hide keyboard' : 'Show keyboard'}
			class="flex h-9 w-9 shrink-0 items-center justify-center rounded-md border transition-colors {keyboardOpen
				? 'border-border-strong bg-elevated text-ink'
				: 'border-border-subtle bg-canvas text-ink-muted hover:text-ink'}"
		>
			<Keyboard class="h-4 w-4" />
		</button>
	</div>
</div>

<style>
	.mobile-key-bar {
		display: none;
		padding-bottom: max(0.375rem, env(safe-area-inset-bottom, 0px));
	}

	@media (max-width: 768px) {
		.mobile-key-bar {
			display: flex;
		}
	}

	:global(html[data-keyboard='true']) .mobile-key-bar {
		padding-bottom: 0.375rem;
	}
</style>
