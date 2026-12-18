<script lang="ts">
	import { ArrowUp, FileCode, FileText, Loader2, Paperclip, Slash, Square, X } from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import type { AttachmentRef, HarnessKind } from '$lib/types';
	import {
		extractClipboardFiles,
		formatFileSize,
		shouldPreferClipboardFiles,
		uploadAttachmentFile
	} from '$lib/terminal/clipboard';

	interface PendingAttachment {
		localId: string;
		name: string;
		mime: string;
		size: number;
		previewUrl: string | null;
		state: 'uploading' | 'ready' | 'error';
		uploaded: AttachmentRef | null;
	}

	interface QuickCommand {
		cmd: string;
		desc: string;
	}

	const COMMANDS_BY_HARNESS: Record<HarnessKind, QuickCommand[]> = {
		opencode: [
			{ cmd: '/help', desc: 'Show OpenCode commands' },
			{ cmd: '/new', desc: 'Start a new session' },
			{ cmd: '/compact', desc: 'Compact conversation context' },
			{ cmd: '/models', desc: 'Switch model' },
			{ cmd: '/sessions', desc: 'Browse sessions' },
			{ cmd: '/undo', desc: 'Undo last turn' }
		],
		codex: [
			{ cmd: '/status', desc: 'Show Codex session status' },
			{ cmd: '/compact', desc: 'Compact conversation context' },
			{ cmd: '/model', desc: 'Switch model' },
			{ cmd: '/new', desc: 'Start a new thread' },
			{ cmd: '/diff', desc: 'Show git diff' },
			{ cmd: '/review', desc: 'Run code review' }
		],
		claude: [
			{ cmd: '/help', desc: 'Show Claude commands' },
			{ cmd: '/compact', desc: 'Compact context' },
			{ cmd: '/clear', desc: 'Clear conversation' },
			{ cmd: '/model', desc: 'Switch model' },
			{ cmd: '/status', desc: 'Show session status' }
		],
		grok: [
			{ cmd: '/help', desc: 'Show Grok Build commands' },
			{ cmd: '/clear', desc: 'Clear conversation' },
			{ cmd: '/compact', desc: 'Compact context' },
			{ cmd: '/model', desc: 'Switch model' },
			{ cmd: '/status', desc: 'Show status' }
		],
		agy: [
			{ cmd: '/help', desc: 'Show AGY commands' },
			{ cmd: '/clear', desc: 'Clear conversation' },
			{ cmd: '/compact', desc: 'Compact context' },
			{ cmd: '/status', desc: 'Show status' }
		],
		gemini: [
			{ cmd: '/help', desc: 'Show Gemini commands' },
			{ cmd: '/clear', desc: 'Clear conversation' },
			{ cmd: '/model', desc: 'Switch model' }
		],
		terminal: [
			{ cmd: 'ls -la', desc: 'List directory contents' },
			{ cmd: 'git status', desc: 'Check repository status' },
			{ cmd: 'pwd', desc: 'Print working directory' },
			{ cmd: 'clear', desc: 'Clear terminal screen' }
		]
	};

	let input = $state('');
	let composerRootEl: HTMLDivElement | null = null;
	let textareaEl: HTMLTextAreaElement | null = null;
	let fileInputEl: HTMLInputElement | null = null;
	let dragging = $state(false);
	let attachments = $state<PendingAttachment[]>([]);
	let slashOpen = $state(false);
	let slashIdx = $state(0);

	// Per-session prompt history (Up/Down recall when input is empty or browsing history)
	let promptHistory = $state<string[]>([]);
	let historyCursor = $state(-1);
	let historyDraft = $state('');

	let activePane = $derived(lattice.activePane);
	let isShell = $derived(activePane.kind === 'shell');
	let isThinking = $derived(activePane.status === 'thinking');
	let hasUploading = $derived(attachments.some((a) => a.state === 'uploading'));
	let readyAttachments = $derived(
		attachments
			.filter(
				(a): a is PendingAttachment & { uploaded: AttachmentRef } =>
					a.state === 'ready' && a.uploaded !== null
			)
			.map((a) => a.uploaded)
	);
	let canSend = $derived(
		!hasUploading && (input.trim().length > 0 || readyAttachments.length > 0)
	);

	let allCommands = $derived(COMMANDS_BY_HARNESS[activePane.harness] ?? COMMANDS_BY_HARNESS.opencode);
	let filteredCommands = $derived.by(() => {
		const q = input.trim().toLowerCase();
		if (!q || q === '/') return allCommands;
		if (!q.startsWith('/') && !slashOpen) return [];
		return allCommands.filter(
			(item) => item.cmd.toLowerCase().includes(q) || item.desc.toLowerCase().includes(q)
		);
	});
	let showSlashMenu = $derived(
		(slashOpen || (input.startsWith('/') && !input.includes(' ') && !input.includes('\n'))) &&
			filteredCommands.length > 0
	);

	function bindComposerRoot(el: HTMLDivElement) {
		composerRootEl = el;
		return () => {
			if (composerRootEl === el) composerRootEl = null;
		};
	}

	function handleWindowPointerDown(e: PointerEvent) {
		if (!slashOpen) return;
		if (composerRootEl && !composerRootEl.contains(e.target as Node | null)) {
			slashOpen = false;
		}
	}

	function bindTextarea(el: HTMLTextAreaElement) {
		textareaEl = el;
		if (!lattice.isMobile) {
			requestAnimationFrame(() => el.focus({ preventScroll: true }));
		}
		return () => {
			if (textareaEl === el) textareaEl = null;
		};
	}

	function bindFileInput(el: HTMLInputElement) {
		fileInputEl = el;
		return () => {
			if (fileInputEl === el) fileInputEl = null;
		};
	}

	function isCodeOrDataFile(name: string, mime: string): boolean {
		return (
			/json|yaml|yml|csv|tsv|xml|javascript|typescript|python|rust|sql|toml|shell/i.test(mime) ||
			/\.(json|jsonl|csv|tsv|ya?ml|toml|ts|tsx|js|jsx|mjs|py|rs|go|sh|sql|html|css|xml)$/i.test(name)
		);
	}

	function extensionBadge(name: string, mime: string): string {
		const dot = name.lastIndexOf('.');
		if (dot > 0 && dot < name.length - 1) {
			return name.slice(dot + 1).toUpperCase().slice(0, 5);
		}
		const sub = mime.split('/')[1] || 'FILE';
		return sub.replace(/[^a-z0-9]/gi, '').toUpperCase().slice(0, 5) || 'FILE';
	}

	async function addFiles(files: File[]) {
		if (!files.length) return;
		const pane = lattice.activePane;
		for (const file of files) {
			const localId = `att-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`;
			const isImage =
				file.type.startsWith('image/') ||
				/\.(png|jpe?g|gif|webp|svg|bmp|avif)$/i.test(file.name || '');
			const previewUrl = isImage ? URL.createObjectURL(file) : null;
			const item: PendingAttachment = {
				localId,
				name: file.name || (isImage ? 'clipboard.png' : 'file'),
				mime: file.type || 'application/octet-stream',
				size: file.size || 0,
				previewUrl,
				state: 'uploading',
				uploaded: null
			};
			attachments.push(item);

			void uploadAttachmentFile(file, {
				prefix: lattice.apiPrefix(),
				cwd: pane.cwd,
				seatId: pane.id
			})
				.then((saved) => {
					const found = attachments.find((a) => a.localId === localId);
					if (!found) return;
					found.state = 'ready';
					found.mime = saved.mime || found.mime;
					found.size = saved.size || found.size;
					found.uploaded = {
						id: saved.id,
						name: saved.name,
						url: saved.url,
						path: saved.path,
						mime: saved.mime
					};
				})
				.catch((err) => {
					const found = attachments.find((a) => a.localId === localId);
					if (found) found.state = 'error';
					lattice.showToast(err instanceof Error ? err.message : 'Attachment upload failed');
				});
		}
	}

	function removeAttachment(localId: string) {
		const idx = attachments.findIndex((a) => a.localId === localId);
		if (idx === -1) return;
		const [removed] = attachments.splice(idx, 1);
		if (removed?.previewUrl) URL.revokeObjectURL(removed.previewUrl);
	}

	function handleFileChange(e: Event) {
		const el = e.currentTarget as HTMLInputElement;
		const files = Array.from(el.files ?? []);
		el.value = '';
		void addFiles(files);
	}

	function handlePaste(e: ClipboardEvent) {
		const files = extractClipboardFiles(e.clipboardData);
		if (shouldPreferClipboardFiles(e.clipboardData, files)) {
			e.preventDefault();
			e.stopPropagation();
			void addFiles(files);
		}
	}

	function handleWindowPaste(e: ClipboardEvent) {
		if (e.defaultPrevented || !e.clipboardData) return;
		const target = e.target as HTMLElement | null;
		if (
			target &&
			(target.tagName === 'INPUT' ||
				target.tagName === 'TEXTAREA' ||
				target.isContentEditable)
		) {
			return;
		}
		const files = extractClipboardFiles(e.clipboardData);
		if (shouldPreferClipboardFiles(e.clipboardData, files)) {
			e.preventDefault();
			void addFiles(files);
		}
	}

	function handleDragOver(e: DragEvent) {
		if (e.dataTransfer?.types.includes('Files')) {
			e.preventDefault();
			dragging = true;
		}
	}

	function handleDrop(e: DragEvent) {
		dragging = false;
		const files = Array.from(e.dataTransfer?.files ?? []);
		if (files.length > 0) {
			e.preventDefault();
			void addFiles(files);
		}
	}

	let lastComposerHeightPx = 30;
	function resizeTextarea() {
		if (!textareaEl) return;
		// Measure without collapsing height on single-line typing so the sibling TerminalPane's
		// ResizeObserver never fires mid-typing!
		if (!input.includes('\n') && textareaEl.scrollHeight <= 38) {
			if (lastComposerHeightPx !== 30) {
				lastComposerHeightPx = 30;
				textareaEl.style.height = '30px';
			}
			return;
		}
		const prev = textareaEl.style.height;
		textareaEl.style.height = '30px';
		const nextPx = Math.max(30, Math.min(textareaEl.scrollHeight, 144));
		if (nextPx !== lastComposerHeightPx) {
			lastComposerHeightPx = nextPx;
			textareaEl.style.height = `${nextPx}px`;
		} else {
			textareaEl.style.height = prev;
		}
	}

	function sendTextNow(text: string) {
		const trimmed = text.trim();
		if (!trimmed && readyAttachments.length === 0) return;
		const toSend = readyAttachments;
		for (const item of attachments) {
			if (item.previewUrl) URL.revokeObjectURL(item.previewUrl);
		}
		attachments = [];
		if (trimmed && promptHistory[0] !== trimmed) {
			promptHistory = [trimmed, ...promptHistory].slice(0, 50);
		}
		historyCursor = -1;
		historyDraft = '';
		slashOpen = false;
		slashIdx = 0;
		lattice.sendMessage(text, toSend);
		input = '';
		if (textareaEl) {
			lastComposerHeightPx = 30;
			textareaEl.style.height = '30px';
			if (!lattice.isMobile) {
				textareaEl.focus({ preventScroll: true });
			}
		}
	}

	function handleSend() {
		if (!canSend) return;
		sendTextNow(input);
	}

	function pickQuickCommand(cmd: string, runImmediately = false) {
		slashOpen = false;
		slashIdx = 0;
		if (runImmediately) {
			sendTextNow(cmd);
			return;
		}
		input = cmd;
		requestAnimationFrame(() => {
			resizeTextarea();
			textareaEl?.focus({ preventScroll: true });
		});
	}

	function sendControlKey(seq: string, toastLabel?: string) {
		lattice.sendPaneRawInput(activePane.id, seq);
		if (toastLabel) lattice.showToast(toastLabel);
	}

	function handleKeydown(e: KeyboardEvent) {
		if (showSlashMenu) {
			if (e.key === 'ArrowDown') {
				e.preventDefault();
				slashIdx = (slashIdx + 1) % filteredCommands.length;
				return;
			}
			if (e.key === 'ArrowUp') {
				e.preventDefault();
				slashIdx = (slashIdx - 1 + filteredCommands.length) % filteredCommands.length;
				return;
			}
			if (e.key === 'Tab') {
				e.preventDefault();
				const item = filteredCommands[slashIdx] ?? filteredCommands[0];
				if (item) pickQuickCommand(`${item.cmd} `, false);
				return;
			}
			if (e.key === 'Escape') {
				e.preventDefault();
				slashOpen = false;
				return;
			}
			if (e.key === 'Enter' && !e.shiftKey) {
				if (e.isComposing || e.keyCode === 229) return;
				const exact = filteredCommands.find(
					(c) => c.cmd.toLowerCase() === input.trim().toLowerCase()
				);
				const chosen = exact ?? filteredCommands[slashIdx];
				if (chosen && (slashOpen || input.trim() === '/')) {
					e.preventDefault();
					pickQuickCommand(chosen.cmd, true);
					return;
				}
			}
		}

		// Prompt history navigation on Up/Down when input is empty or currently browsing history
		if (
			e.key === 'ArrowUp' &&
			!e.shiftKey &&
			promptHistory.length > 0 &&
			(input === '' || historyCursor >= 0) &&
			textareaEl &&
			textareaEl.selectionStart === 0
		) {
			e.preventDefault();
			if (historyCursor === -1) historyDraft = input;
			const next = Math.min(promptHistory.length - 1, historyCursor + 1);
			historyCursor = next;
			input = promptHistory[next];
			requestAnimationFrame(resizeTextarea);
			return;
		}
		if (e.key === 'ArrowDown' && !e.shiftKey && historyCursor >= 0) {
			e.preventDefault();
			const next = historyCursor - 1;
			historyCursor = next;
			input = next < 0 ? historyDraft : promptHistory[next];
			requestAnimationFrame(resizeTextarea);
			return;
		}

		if (e.key === 'Enter' && !e.shiftKey) {
			if (e.isComposing || e.keyCode === 229) return;
			e.preventDefault();
			handleSend();
		}
	}

	function handleInput() {
		historyCursor = -1;
		slashIdx = 0;
		resizeTextarea();
	}
</script>

<svelte:window onpointerdown={handleWindowPointerDown} onpaste={handleWindowPaste} />

<div
	{@attach bindComposerRoot}
	class="chat-composer-wrap relative shrink-0 bg-canvas px-2.5 pt-0.5 sm:px-4 md:px-5"
	data-chat-composer
>
	<div class="relative w-full">
		{#if showSlashMenu}
			<div
				role="listbox"
				aria-label="Quick commands"
				data-slash-menu
				class="absolute right-0 bottom-full left-0 z-30 mb-1.5 max-h-52 overflow-y-auto rounded-xl border border-white/[0.11] bg-[#18181b]/98 p-1 shadow-[0_14px_36px_rgba(0,0,0,0.6)] backdrop-blur-md sm:max-w-sm"
			>
				<div class="px-2.5 py-1 font-mono text-[10px] tracking-wider text-ink-dim uppercase">
					{activePane.model} commands
				</div>
				{#each filteredCommands as item, idx (item.cmd)}
					<button
						type="button"
						role="option"
						aria-selected={idx === slashIdx}
						onclick={() => pickQuickCommand(item.cmd, true)}
						onmouseenter={() => (slashIdx = idx)}
						class="flex w-full items-center justify-between gap-3 rounded-lg px-2.5 py-1.5 text-left text-xs transition-colors {idx ===
						slashIdx
							? 'bg-white/[0.08] text-ink'
							: 'text-ink-muted hover:bg-white/[0.06] hover:text-ink'}"
					>
						<span class="font-mono font-medium text-ink">{item.cmd}</span>
						<span class="truncate text-[11px] text-ink-dim">{item.desc}</span>
					</button>
				{/each}
			</div>
		{/if}

		<div
			role="region"
			aria-label="Message composer"
			ondragover={handleDragOver}
			ondragleave={() => (dragging = false)}
			ondrop={handleDrop}
			class="flex flex-col rounded-xl border bg-[#131315] px-3 pt-2 pb-1.5 shadow-[0_6px_24px_rgba(0,0,0,0.34)] transition-colors {dragging
				? 'border-sky-400/70 bg-[#15171c]'
				: 'border-white/[0.09] focus-within:border-white/[0.20]'}"
		>
			{#if attachments.length > 0}
				<div class="mb-1.5 flex flex-wrap gap-1.5" aria-label="Attached files" data-composer-attachments>
					{#each attachments as att (att.localId)}
						<div
							data-attachment-chip={att.name}
							data-attachment-state={att.state}
							data-attachment-mime={att.mime}
							class="group relative flex items-center gap-1.5 rounded-lg border border-white/[0.08] bg-elevated px-2 py-1 text-xs text-ink-muted"
						>
							{#if att.previewUrl}
								<img
									src={att.previewUrl}
									alt={att.name}
									class="h-8 w-8 shrink-0 rounded object-cover"
								/>
							{:else}
								<span
									class="flex h-7 w-7 shrink-0 items-center justify-center rounded border border-white/[0.08] bg-canvas text-ink-dim"
								>
									{#if isCodeOrDataFile(att.name, att.mime)}
										<FileCode class="h-3.5 w-3.5" />
									{:else}
										<FileText class="h-3.5 w-3.5" />
									{/if}
								</span>
							{/if}
							<div class="flex min-w-0 flex-col leading-tight">
								<span class="max-w-[150px] truncate font-mono text-[11px] text-ink">{att.name}</span>
								<span class="font-mono text-[9px] text-ink-dim">
									{extensionBadge(att.name, att.mime)}{att.size > 0 ? ` · ${formatFileSize(att.size)}` : ''}
								</span>
							</div>
							{#if att.state === 'uploading'}
								<Loader2 class="h-3 w-3 shrink-0 animate-spin text-ink-dim" />
							{:else if att.state === 'error'}
								<span class="text-[10px] text-amber-400">failed</span>
							{/if}
							<button
								type="button"
								onclick={() => removeAttachment(att.localId)}
								class="rounded p-0.5 text-ink-dim hover:bg-hover hover:text-ink"
								aria-label="Remove {att.name}"
							>
								<X class="h-3 w-3" />
							</button>
						</div>
					{/each}
				</div>
			{/if}

			<input
				{@attach bindFileInput}
				type="file"
				multiple
				onchange={handleFileChange}
				data-composer-file-input
				class="hidden"
				aria-label="Attach files"
			/>

			<textarea
				{@attach bindTextarea}
				bind:value={input}
				onkeydown={handleKeydown}
				oninput={handleInput}
				onpaste={handlePaste}
				rows={1}
				placeholder={isShell
					? 'Run a command…'
					: `Message ${activePane.model}… (/ for commands)`}
				aria-label="Prompt or command input"
				data-composer-input
				class="max-h-36 min-h-[30px] w-full resize-none bg-transparent py-0.5 text-[13px] leading-snug text-ink placeholder:text-ink-dim/90 focus:outline-none {isShell
					? 'font-mono'
					: 'font-sans'}"
			></textarea>

			<div class="mt-1 flex items-center justify-between gap-2 pt-0.5">
				<div class="flex min-w-0 items-center gap-1">
					<button
						type="button"
						onclick={() => fileInputEl?.click()}
						data-composer-attach-btn
						class="flex h-6 w-6 items-center justify-center rounded-md text-ink-muted transition-colors hover:bg-hover hover:text-ink"
						aria-label="Attach image or file"
						title="Attach image or file (or paste / drop)"
					>
						<Paperclip class="h-3.5 w-3.5" />
					</button>

					<button
						type="button"
						onclick={() => {
							slashOpen = !slashOpen;
							slashIdx = 0;
						}}
						data-slash-toggle
						class="flex h-6 w-6 items-center justify-center rounded-md transition-colors {slashOpen
							? 'bg-elevated text-ink'
							: 'text-ink-muted hover:bg-hover hover:text-ink'}"
						aria-label="Quick commands"
						title="Quick commands (/)"
					>
						<Slash class="h-3 w-3" />
					</button>

					<span class="mx-0.5 h-3.5 w-px bg-white/[0.07]" aria-hidden="true"></span>

					<!-- Quick TUI keys so Esc / Tab / ^C are always 1 click away in Chat mode -->
					<button
						type="button"
						onclick={() => sendControlKey('\x1b')}
						data-chat-key="Esc"
						title="Send Escape to TUI"
						class="flex h-6 items-center rounded border border-white/[0.07] bg-canvas/85 px-1.5 font-mono text-[10px] text-ink-muted transition-colors hover:border-white/[0.16] hover:text-ink"
					>
						Esc
					</button>
					<button
						type="button"
						onclick={(e) => sendControlKey(e.shiftKey ? '\x1b[Z' : '\t')}
						data-chat-key="Tab"
						title="Send Tab to TUI (Shift+click for Shift+Tab)"
						class="flex h-6 items-center rounded border border-white/[0.07] bg-canvas/85 px-1.5 font-mono text-[10px] text-ink-muted transition-colors hover:border-white/[0.16] hover:text-ink"
					>
						Tab
					</button>
					<button
						type="button"
						onclick={() => lattice.stopStreaming()}
						data-chat-key="^C"
						title="Interrupt (Ctrl+C)"
						class="flex h-6 items-center rounded border border-white/[0.07] bg-canvas/85 px-1.5 font-mono text-[10px] text-ink-muted transition-colors hover:border-red-400/45 hover:text-red-300"
					>
						^C
					</button>
				</div>

				<div class="flex shrink-0 items-center gap-2">
					{#if isThinking}
						<span class="hidden items-center gap-1.5 font-mono text-[10px] text-ink-muted sm:flex">
							<span class="h-1.5 w-1.5 animate-pulse rounded-full bg-sky-400"></span>
							<span>{activePane.thinkingElapsed.toFixed(1)}s</span>
						</span>
					{/if}

					<span
						class="hidden items-center gap-1.5 rounded-md px-1.5 py-0.5 text-[11px] text-ink-dim sm:flex"
						title="Sending directly to {activePane.model}"
					>
						<HarnessIcon harness={activePane.harness} class="h-3 w-3 text-ink-dim" />
						<span>{activePane.model}</span>
					</span>

					{#if isThinking && !canSend}
						<button
							type="button"
							onclick={() => lattice.stopStreaming()}
							data-composer-stop
							class="flex h-7 w-7 items-center justify-center rounded-lg border border-red-400/40 bg-red-500/15 text-red-200 transition-colors hover:bg-red-500/25"
							aria-label="Stop"
							title="Interrupt (^C)"
						>
							<Square class="h-3 w-3 fill-current" />
						</button>
					{:else}
						<button
							type="button"
							onclick={handleSend}
							disabled={!canSend}
							data-composer-send
							class="flex h-7 w-7 items-center justify-center rounded-lg border transition-colors {canSend
								? 'border-white/25 bg-ink text-canvas hover:bg-white'
								: 'border-white/[0.08] bg-elevated text-ink-dim opacity-50'} disabled:cursor-not-allowed"
							aria-label="Send message"
							title="Send (Enter)"
						>
							<ArrowUp class="h-3.5 w-3.5" />
						</button>
					{/if}
				</div>
			</div>
		</div>
	</div>
</div>

<style>
	.chat-composer-wrap {
		padding-bottom: max(0.5rem, env(safe-area-inset-bottom, 0px));
	}

	@media (min-width: 768px) {
		.chat-composer-wrap {
			padding-bottom: 0.625rem;
		}
	}

	:global(html[data-keyboard='true']) .chat-composer-wrap {
		padding-bottom: 0.5rem;
	}
</style>
