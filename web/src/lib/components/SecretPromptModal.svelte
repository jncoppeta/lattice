<script lang="ts">
	import { onDestroy } from 'svelte';
	import { ShieldAlert, ShieldCheck, Lock, Eye, EyeOff, Folder, Terminal, X } from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import type { HarnessKind, SecretPromptItem } from '$lib/types';

	let draft = $state('');
	let showSecret = $state(false);
	let busy = $state(false);
	let errorMsg = $state<string | null>(null);
	let nowMs = $state(Date.now());
	let activePromptId = $state<string | null>(null);

	const prompts = $derived(lattice.secretPrompts);
	const current = $derived<SecretPromptItem | null>(prompts[0] ?? null);

	// Reset input state whenever the active prompt changes so secrets never bleed across prompts.
	$effect(() => {
		const nextId = current?.id ?? null;
		if (nextId !== activePromptId) {
			activePromptId = nextId;
			draft = '';
			showSecret = false;
			busy = false;
			errorMsg = null;
			nowMs = Date.now();
		}
	});

	// Live 1s countdown ticker while a secret prompt is visible.
	$effect(() => {
		if (!current) return;
		nowMs = Date.now();
		const timer = setInterval(() => {
			nowMs = Date.now();
		}, 1000);
		return () => clearInterval(timer);
	});

	onDestroy(() => {
		draft = '';
		showSecret = false;
	});

	const remainingSecs = $derived.by(() => {
		if (!current) return 0;
		return Math.max(0, Math.ceil((current.expires_at - nowMs) / 1000));
	});

	const countdownText = $derived.by(() => {
		const s = remainingSecs;
		const mins = Math.floor(s / 60);
		const secs = s % 60;
		return mins > 0 ? `${mins}:${String(secs).padStart(2, '0')}` : `${secs}s`;
	});

	const programMismatch = $derived.by(() => {
		if (!current?.caller_comm || !current.program) return false;
		const a = current.caller_comm.trim().toLowerCase();
		const b = current.program.trim().toLowerCase();
		if (!a || !b || b === 'unknown') return false;
		return a !== b && !a.startsWith(b) && !b.startsWith(a);
	});

	const computerLabel = $derived.by(() => {
		const cid = current?.computerId || 'local';
		if (cid === 'local') return '';
		const found = lattice.computers.find((c) => c.id === cid);
		return found?.label || cid;
	});

	const harnessKind = $derived.by<HarnessKind | null>(() => {
		const h = String(current?.harness || '').trim().toLowerCase();
		if (h === 'claude' || h === 'codex' || h === 'opencode' || h === 'grok' || h === 'agy' || h === 'gemini' || h === 'terminal') {
			return h;
		}
		return null;
	});

	const kindBadge = $derived.by(() => {
		switch (current?.kind) {
			case 'new':
				return 'New passphrase';
			case 'confirm':
				return 'Confirm passphrase';
			case 'open':
				return 'Unlock secret';
			default:
				return 'Secret request';
		}
	});

	const submitLabel = $derived.by(() => {
		if (busy) return 'Sending…';
		switch (current?.kind) {
			case 'new':
				return 'Set passphrase';
			case 'confirm':
				return 'Confirm passphrase';
			case 'open':
				return 'Unlock';
			default:
				return 'Authenticate';
		}
	});

	function bindSecretInput(el: HTMLInputElement) {
		queueMicrotask(() => el.focus());
	}

	async function handleSubmit(e: Event) {
		e.preventDefault();
		const prompt = current;
		if (!prompt || busy) return;
		const secret = draft;
		if (!secret) {
			errorMsg = 'Please enter a value, or press Cancel.';
			return;
		}
		busy = true;
		errorMsg = null;
		// Clear input state immediately so the secret does not linger in the DOM or component state.
		draft = '';
		showSecret = false;
		try {
			const res = await lattice.respondSecretPrompt(prompt, 'submit', secret);
			if (!res.ok) {
				errorMsg = res.error || 'Could not deliver secret.';
			}
		} catch (err) {
			errorMsg = err instanceof Error ? err.message : 'Could not deliver secret.';
		} finally {
			busy = false;
		}
	}

	async function handleCancel() {
		const prompt = current;
		if (!prompt || busy) return;
		busy = true;
		errorMsg = null;
		draft = '';
		showSecret = false;
		try {
			await lattice.respondSecretPrompt(prompt, 'cancel');
		} finally {
			busy = false;
		}
	}

	function handleKeydown(e: KeyboardEvent) {
		if (!current) return;
		if (e.key === 'Escape') {
			e.preventDefault();
			e.stopPropagation();
			void handleCancel();
		}
	}
</script>

<svelte:window onkeydown={handleKeydown} />

{#if current}
	<div
		class="fixed inset-0 z-[70] flex items-center justify-center px-4"
		role="dialog"
		aria-modal="true"
		aria-labelledby="secret-prompt-title"
		data-secret-prompt-modal
	>
		<div
			class="fixed inset-0 bg-black/75 backdrop-blur-xs"
			aria-hidden="true"
		></div>

		<div class="relative z-10 w-full max-w-md overflow-hidden rounded-xl border border-status-warn/45 bg-panel shadow-2xl">
			<!-- Header -->
			<div class="flex items-center justify-between gap-3 border-b border-border-subtle bg-elevated/60 px-4 py-3">
				<div class="flex min-w-0 items-center gap-2.5">
					<div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg border border-status-warn/40 bg-status-warn/12 text-status-warn">
						{#if programMismatch}
							<ShieldAlert class="h-4 w-4" />
						{:else}
							<Lock class="h-4 w-4" />
						{/if}
					</div>
					<div class="min-w-0">
						<h2 id="secret-prompt-title" class="truncate text-sm font-semibold text-ink">
							{current.title}
						</h2>
						<div class="flex items-center gap-1.5 text-[11px] text-ink-dim">
							<span>{kindBadge}</span>
							{#if prompts.length > 1}
								<span>·</span>
								<span class="rounded border border-status-warn/35 bg-status-warn/12 px-1.5 py-0.5 text-[10px] font-medium text-status-warn">
									1 of {prompts.length}
								</span>
							{/if}
						</div>
					</div>
				</div>

				<div class="flex shrink-0 items-center gap-2">
					<span
						class="rounded border border-border-subtle bg-canvas px-1.5 py-0.5 font-mono text-[11px] text-ink-muted"
						title="Time remaining before request expires"
						data-secret-countdown
					>
						{countdownText}
					</span>
					<button
						type="button"
						onclick={handleCancel}
						disabled={busy}
						class="rounded p-1 text-ink-dim hover:bg-hover hover:text-ink disabled:opacity-40"
						aria-label="Cancel secret request"
					>
						<X class="h-4 w-4" />
					</button>
				</div>
			</div>

			<!-- Provenance card (pkexec-style caller verification) -->
			<div class="border-b border-border-subtle bg-canvas/60 px-4 py-3 text-xs">
				<div class="flex flex-wrap items-center gap-2 text-ink-muted">
					<span class="inline-flex items-center gap-1.5 rounded border border-border-strong bg-elevated px-2 py-0.5 font-mono text-[11px] font-medium text-ink">
						<Terminal class="h-3 w-3 text-status-warn" />
						{current.program}
					</span>
					{#if current.caller_pid}
						<span class="font-mono text-[11px] text-ink-dim">pid {current.caller_pid}</span>
					{/if}
					{#if computerLabel}
						<span class="rounded border border-border-subtle bg-panel px-1.5 py-0.5 text-[11px] text-ink-muted">
							{computerLabel}
						</span>
					{/if}
					{#if current.workspace_name || current.tab_title || current.pane_title}
						<span class="inline-flex items-center gap-1.5 rounded border border-border-subtle bg-panel px-2 py-0.5 text-[11px] text-ink-muted">
							{#if harnessKind}
								<HarnessIcon harness={harnessKind} class="h-3 w-3" />
							{/if}
							<span>
								{[current.workspace_name, current.tab_title, current.pane_title]
									.filter(Boolean)
									.join(' · ')}
							</span>
						</span>
					{/if}
				</div>

				{#if programMismatch}
					<p class="mt-2 rounded border border-status-warn/40 bg-status-warn/12 px-2.5 py-1.5 text-[11px] text-status-warn">
						Process verification: caller reported <span class="font-mono">{current.program}</span>, OS process is <span class="font-mono">{current.caller_comm}</span>.
					</p>
				{/if}

				{#if current.file || current.cwd}
					<div class="mt-2 flex flex-col gap-1 text-[11px] text-ink-dim">
						{#if current.file}
							<div class="flex items-center gap-1.5 truncate">
								<span class="shrink-0 text-ink-muted">Target:</span>
								<span class="truncate font-mono text-ink">{current.file}</span>
							</div>
						{/if}
						{#if current.cwd}
							<div class="flex items-center gap-1.5 truncate">
								<Folder class="h-3 w-3 shrink-0 text-ink-dim" />
								<span class="truncate font-mono">{current.cwd}</span>
							</div>
						{/if}
					</div>
				{/if}
			</div>

			<!-- Prompt & masked input -->
			<form onsubmit={handleSubmit} class="flex flex-col gap-3.5 p-4" autocomplete="off">
				<div class="flex flex-col gap-1.5">
					<label for="lattice-secret-input" class="text-xs font-medium text-ink">
						{current.prompt}
					</label>
					{#if current.hint}
						<p class="text-[11px] leading-snug text-ink-muted">{current.hint}</p>
					{/if}

					<div class="relative mt-1 flex items-center">
						<input
							id="lattice-secret-input"
							{@attach bindSecretInput}
							type={showSecret ? 'text' : 'password'}
							bind:value={draft}
							disabled={busy}
							autocomplete="off"
							autocapitalize="off"
							autocorrect="off"
							spellcheck="false"
							data-lpignore="true"
							data-1p-ignore="true"
							placeholder="Enter secret…"
							data-secret-input
							class="h-9 w-full rounded-md border border-border-strong bg-canvas pl-3 pr-9 font-mono text-xs text-ink placeholder:text-ink-dim focus:border-status-warn focus:outline-none"
						/>
						<button
							type="button"
							onclick={() => (showSecret = !showSecret)}
							class="absolute right-1.5 rounded p-1.5 text-ink-dim hover:bg-hover hover:text-ink"
							aria-label={showSecret ? 'Hide secret' : 'Show secret'}
							tabindex="-1"
						>
							{#if showSecret}
								<EyeOff class="h-3.5 w-3.5" />
							{:else}
								<Eye class="h-3.5 w-3.5" />
							{/if}
						</button>
					</div>

					{#if errorMsg}
						<p class="text-[11px] text-status-err" role="alert">{errorMsg}</p>
					{/if}
				</div>

				<!-- Security guarantee banner -->
				<div class="flex items-start gap-2 rounded-md border border-status-ok/35 bg-status-ok/10 px-2.5 py-2 text-[11px] leading-snug text-status-ok">
					<ShieldCheck class="mt-0.5 h-3.5 w-3.5 shrink-0 text-status-ok" />
					<span>
						Delivered directly to <span class="font-mono font-semibold text-status-ok">{current.caller_comm || current.program}</span> over a private local socket — never sent to the terminal or AI agent.
					</span>
				</div>

				<div class="flex items-center justify-end gap-2 pt-0.5">
					<button
						type="button"
						onclick={handleCancel}
						disabled={busy}
						data-secret-cancel
						class="h-8 rounded-md border border-border-subtle px-3 text-xs text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-40"
					>
						Cancel
					</button>
					<button
						type="submit"
						disabled={busy || !draft}
						data-secret-submit
						class="h-8 rounded-md border border-status-warn/55 bg-status-warn/15 px-3.5 text-xs font-medium text-status-warn hover:bg-status-warn/25 disabled:cursor-not-allowed disabled:opacity-40"
					>
						{submitLabel}
					</button>
				</div>
			</form>
		</div>
	</div>
{/if}
