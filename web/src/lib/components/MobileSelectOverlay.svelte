<script lang="ts">
	import { Check, Copy, X } from 'lucide-svelte';
	import { copyToClipboard } from '$lib/terminal/clipboard';

	let {
		text,
		onClose,
		onCopied
	}: {
		text: string;
		onClose: () => void;
		onCopied?: (copiedText: string) => void;
	} = $props();

	let preEl = $state<HTMLPreElement | null>(null);
	let selectedSnippet = $state('');
	let justCopied = $state(false);

	function readPreSelection(): string {
		if (!preEl || typeof window === 'undefined') return '';
		const sel = window.getSelection();
		if (!sel || sel.isCollapsed || sel.rangeCount === 0) return '';
		const range = sel.getRangeAt(0);
		if (!preEl.contains(range.commonAncestorContainer)) return '';
		return sel.toString();
	}

	function syncSelection() {
		selectedSnippet = readPreSelection();
	}

	function attachPre(node: HTMLPreElement) {
		preEl = node;
		// Scroll to bottom so the latest terminal output is immediately visible
		requestAnimationFrame(() => {
			node.scrollTop = node.scrollHeight;
		});
		const onSelChange = () => syncSelection();
		document.addEventListener('selectionchange', onSelChange);
		return () => {
			document.removeEventListener('selectionchange', onSelChange);
			preEl = null;
		};
	}

	function performCopy(payload: string) {
		if (!payload) return;
		// Call copyToClipboard synchronously inside the click gesture before any await
		void copyToClipboard(payload).then((ok) => {
			if (ok) {
				justCopied = true;
				onCopied?.(payload);
				onClose();
			} else if (preEl && typeof window !== 'undefined') {
				// If clipboard API is blocked, highlight the <pre> text so OS native Copy is one tap away
				const range = document.createRange();
				range.selectNodeContents(preEl);
				const sel = window.getSelection();
				sel?.removeAllRanges();
				sel?.addRange(range);
			}
		});
	}

	function handleCopyPrimary() {
		const chosen = readPreSelection() || text;
		performCopy(chosen);
	}

	function handleCopyAll() {
		performCopy(text);
	}

	function handleWindowKeydown(e: KeyboardEvent) {
		if (e.key === 'Escape') {
			e.preventDefault();
			onClose();
		}
	}
</script>

<svelte:window onkeydown={handleWindowKeydown} />

<div
	role="dialog"
	aria-modal="true"
	aria-label="Select and copy terminal text"
	class="absolute inset-0 z-30 flex flex-col bg-canvas/98 backdrop-blur-xs"
	data-mobile-select-overlay
>
	<div
		class="flex h-11 shrink-0 items-center justify-between gap-2 border-b border-border-subtle bg-panel px-2.5"
	>
		<span class="truncate text-xs font-medium text-ink">
			{selectedSnippet ? 'Selection ready' : 'Long-press to select or tap Copy all'}
		</span>
		<div class="flex shrink-0 items-center gap-1.5">
			{#if selectedSnippet}
				<button
					type="button"
					onclick={handleCopyAll}
					data-select-copy-all
					class="flex h-7 items-center gap-1 rounded-md border border-border-subtle bg-canvas px-2 text-[11px] font-medium text-ink-muted hover:text-ink"
				>
					Copy all
				</button>
			{/if}
			<button
				type="button"
				onclick={handleCopyPrimary}
				data-select-copy-primary
				class="flex h-7 items-center gap-1 rounded-md border border-border-strong bg-ink px-2.5 text-[11px] font-medium text-canvas hover:opacity-90 active:opacity-80"
			>
				{#if justCopied}
					<Check class="h-3 w-3" />
					<span>Copied</span>
				{:else}
					<Copy class="h-3 w-3" />
					<span>{selectedSnippet ? 'Copy selection' : 'Copy all'}</span>
				{/if}
			</button>
			<button
				type="button"
				onclick={onClose}
				data-select-close
				aria-label="Close text selection"
				class="flex h-7 w-7 items-center justify-center rounded-md border border-border-subtle bg-canvas text-ink-muted hover:text-ink"
			>
				<X class="h-3.5 w-3.5" />
			</button>
		</div>
	</div>

	<pre
		{@attach attachPre}
		class="min-h-0 flex-1 overflow-auto p-3 font-mono text-xs leading-relaxed whitespace-pre text-ink select-text"
		style="-webkit-user-select: text; user-select: text; -webkit-touch-callout: default;"
	>{text || '(empty terminal)'}</pre>
</div>
