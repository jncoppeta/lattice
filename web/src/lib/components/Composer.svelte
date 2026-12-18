<script lang="ts">
	import { ArrowUp, FileText, Loader2, Paperclip, Square, X } from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import { HARNESS_PRESETS, lattice } from '$lib/state/lattice.svelte';
	import type { AttachmentRef } from '$lib/types';
	import { uploadAttachmentFile } from '$lib/terminal/clipboard';

	interface PendingAttachment {
		localId: string;
		name: string;
		mime: string;
		previewUrl: string | null;
		state: 'uploading' | 'ready' | 'error';
		uploaded: AttachmentRef | null;
	}

	let input = $state('');
	let textareaEl: HTMLTextAreaElement | null = null;
	let fileInputEl: HTMLInputElement | null = null;
	let harnessMenuOpen = $state(false);
	let dragging = $state(false);
	let attachments = $state<PendingAttachment[]>([]);

	let isThinking = $derived(lattice.activePane.status === 'thinking');
	let hasUploading = $derived(attachments.some((a) => a.state === 'uploading'));
	let readyAttachments = $derived(
		attachments
			.filter((a): a is PendingAttachment & { uploaded: AttachmentRef } => a.state === 'ready' && a.uploaded !== null)
			.map((a) => a.uploaded)
	);
	let canSend = $derived(
		!hasUploading && (input.trim().length > 0 || readyAttachments.length > 0)
	);

	function bindTextarea(el: HTMLTextAreaElement) {
		textareaEl = el;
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

	async function addFiles(files: File[]) {
		if (!files.length) return;
		const pane = lattice.activePane;
		for (const file of files) {
			const localId = `att-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`;
			const isImage = file.type.startsWith('image/');
			const previewUrl = isImage ? URL.createObjectURL(file) : null;
			const item: PendingAttachment = {
				localId,
				name: file.name || 'image.png',
				mime: file.type || 'application/octet-stream',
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
		const files = Array.from(e.clipboardData?.files ?? []);
		const imageFiles = files.filter((f) => f.type.startsWith('image/'));
		if (imageFiles.length > 0) {
			e.preventDefault();
			void addFiles(imageFiles);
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

	function handleSend() {
		if (!canSend) return;
		const toSend = readyAttachments;
		for (const item of attachments) {
			if (item.previewUrl) URL.revokeObjectURL(item.previewUrl);
		}
		attachments = [];
		lattice.sendMessage(input, toSend);
		input = '';
		if (textareaEl) {
			textareaEl.style.height = 'auto';
		}
	}

	function handleKeydown(e: KeyboardEvent) {
		if (e.key === 'Enter' && !e.shiftKey) {
			if (e.isComposing || e.keyCode === 229) return;
			e.preventDefault();
			handleSend();
		}
	}

	function handleInput() {
		if (!textareaEl) return;
		textareaEl.style.height = 'auto';
		textareaEl.style.height = `${Math.min(textareaEl.scrollHeight, 160)}px`;
	}
</script>

<div class="shrink-0 bg-canvas px-4 pb-4 pt-2 md:px-6">
	<div class="mx-auto w-full max-w-3xl">
		<div
			role="region"
			aria-label="Message composer"
			ondragover={handleDragOver}
			ondragleave={() => (dragging = false)}
			ondrop={handleDrop}
			class="flex flex-col rounded-2xl bg-panel px-4 pb-2.5 pt-3 ring-1 transition-all {dragging
				? 'ring-ink-muted'
				: 'ring-white/[0.06] focus-within:ring-white/[0.14]'}"
		>
			{#if attachments.length > 0}
				<div class="mb-2 flex flex-wrap gap-2" aria-label="Attached files">
					{#each attachments as att (att.localId)}
						<div
							class="group relative flex items-center gap-2 rounded-lg bg-elevated px-2 py-1.5 text-xs text-ink-muted"
						>
							{#if att.previewUrl}
								<img
									src={att.previewUrl}
									alt={att.name}
									class="h-10 w-10 rounded object-cover"
								/>
							{:else}
								<FileText class="h-4 w-4 text-ink-dim" />
							{/if}
							<span class="max-w-[140px] truncate font-mono text-[11px]">{att.name}</span>
							{#if att.state === 'uploading'}
								<Loader2 class="h-3 w-3 animate-spin text-ink-dim" />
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
				accept="image/*"
				multiple
				onchange={handleFileChange}
				class="hidden"
				aria-label="Attach image"
			/>

			<textarea
				{@attach bindTextarea}
				bind:value={input}
				onkeydown={handleKeydown}
				oninput={handleInput}
				onpaste={handlePaste}
				rows={2}
				placeholder={lattice.activePane.kind === 'shell'
					? 'Run a command or paste an image…'
					: 'Ask anything, paste an image, or press Ctrl+Shift+J for Terminal…'}
				aria-label="Prompt or command input"
				class="max-h-40 min-h-[44px] w-full resize-none bg-transparent text-[13px] leading-relaxed text-ink placeholder:text-ink-dim focus:outline-none {lattice
					.activePane.kind === 'shell'
					? 'font-mono'
					: 'font-sans'}"
			></textarea>

			<div class="mt-1 flex items-center justify-between gap-2">
				<div class="flex items-center gap-2">
					<button
						type="button"
						onclick={() => fileInputEl?.click()}
						class="flex h-7 w-7 items-center justify-center rounded-md text-ink-dim transition-colors hover:bg-hover hover:text-ink"
						aria-label="Attach image"
						title="Attach image (or paste / drop)"
					>
						<Paperclip class="h-3.5 w-3.5" />
					</button>

					{#if isThinking}
						<span class="font-mono text-[11px] text-ink-muted">
							Working {lattice.activePane.thinkingElapsed.toFixed(1)}s
						</span>
					{/if}
				</div>

				<div class="flex items-center gap-2">
					<div class="relative">
						<button
							type="button"
							onclick={() => (harnessMenuOpen = !harnessMenuOpen)}
							class="flex h-7 items-center gap-1.5 rounded-md px-2 text-xs text-ink-muted transition-colors hover:bg-hover hover:text-ink"
							title="Switch harness or model"
						>
							<HarnessIcon harness={lattice.activePane.harness} class="h-3.5 w-3.5 text-ink-muted" />
							<span>{lattice.activePane.model}</span>
						</button>

						{#if harnessMenuOpen}
							<div
								class="absolute bottom-9 right-0 z-40 w-40 rounded-lg border border-border-strong bg-elevated p-1 shadow-xl"
							>
								{#each HARNESS_PRESETS as preset (preset.label)}
									{@const selected = lattice.activePane.model === preset.model}
									<button
										type="button"
										onclick={() => {
											lattice.setActivePaneHarness(preset.harness, preset.model);
											harnessMenuOpen = false;
										}}
										class="flex w-full items-center gap-2 rounded px-2 py-1.5 text-left text-xs transition-colors {selected
											? 'bg-hover text-ink'
											: 'text-ink-muted hover:bg-hover hover:text-ink'}"
									>
										<HarnessIcon harness={preset.harness} class="h-3.5 w-3.5" />
										<span>{preset.label}</span>
									</button>
								{/each}
							</div>
						{/if}
					</div>

					{#if isThinking}
						<button
							type="button"
							onclick={() => lattice.stopStreaming()}
							class="flex h-7 w-7 items-center justify-center rounded-full border border-border-strong bg-elevated text-ink transition-colors hover:bg-hover"
							aria-label="Stop"
							title="Stop"
						>
							<Square class="h-3 w-3 fill-current" />
						</button>
					{:else}
						<button
							type="button"
							onclick={handleSend}
							disabled={!canSend}
							class="flex h-7 w-7 items-center justify-center rounded-full border border-border-strong bg-elevated text-ink transition-colors hover:bg-hover disabled:cursor-not-allowed disabled:opacity-35"
							aria-label="Send"
							title="Send"
						>
							<ArrowUp class="h-3.5 w-3.5" />
						</button>
					{/if}
				</div>
			</div>
		</div>
	</div>
</div>
