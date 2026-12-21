<script lang="ts">
	import { KeyRound, Loader2, ShieldAlert } from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';

	let codeInput = $state('');
	let deviceLabel = $state('');
	let submitting = $state(false);
	let errorMsg = $state('');
	let codeShort = $state(false);
	let codeEl: HTMLInputElement | null = null;

	function bindCodeInput(el: HTMLInputElement) {
		codeEl = el;
		queueMicrotask(() => el.focus());
		return () => {
			if (codeEl === el) codeEl = null;
		};
	}

	let normalizedDigits = $derived(codeInput.replace(/\D/g, '').slice(0, 6));
	let formattedCode = $derived(
		normalizedDigits.length > 3
			? `${normalizedDigits.slice(0, 3)} ${normalizedDigits.slice(3)}`
			: normalizedDigits
	);

	function onCodeInput(e: Event) {
		const target = e.currentTarget as HTMLInputElement;
		const digits = target.value.replace(/\D/g, '').slice(0, 6);
		codeInput = digits;
		codeShort = false;
		if (errorMsg) errorMsg = '';
	}

	async function handleSubmit(e: SubmitEvent) {
		e.preventDefault();
		if (submitting) return;
		if (normalizedDigits.length !== 6) {
			codeShort = true;
			codeEl?.focus();
			return;
		}
		submitting = true;
		errorMsg = '';
		codeShort = false;
		try {
			await lattice.redeemPairingCode(normalizedDigits, deviceLabel.trim() || undefined);
			codeInput = '';
			deviceLabel = '';
		} catch (err) {
			const msg = err instanceof Error ? err.message : 'Unable to pair this device';
			errorMsg = msg;
			codeEl?.focus();
			codeEl?.select();
		} finally {
			submitting = false;
		}
	}
</script>

<main
	class="grid min-h-[var(--app-height,100dvh)] w-screen place-items-center bg-canvas px-4 py-6 text-ink"
	style="padding-top: max(1.5rem, env(safe-area-inset-top)); padding-bottom: max(1.5rem, env(safe-area-inset-bottom));"
	data-enrollment-gate
>
	<div
		role="dialog"
		aria-modal="true"
		aria-labelledby="access-gate-title"
		class="flex w-full max-w-[368px] flex-col rounded-xl border border-border-strong bg-panel p-6 shadow-2xl"
		data-testid="access-gate"
	>
		<div class="mb-4 flex items-center gap-3">
			<div class="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg border border-border-strong bg-elevated text-ink">
				<KeyRound class="h-5 w-5" />
			</div>
			<div class="min-w-0">
				<h1 id="access-gate-title" class="text-base font-semibold tracking-tight text-ink">
					Pair this device
				</h1>
				<p class="text-[11.5px] text-ink-dim">Lattice Device Registration</p>
			</div>
		</div>

		{#if lattice.authState?.revoked}
			<div
				role="status"
				data-enrollment-revoked
				class="mb-4 flex items-start gap-2 rounded-lg border border-border-strong bg-elevated px-3 py-2.5 text-xs leading-relaxed text-ink"
			>
				<ShieldAlert class="mt-0.5 h-4 w-4 shrink-0 text-status-warn" />
				<span>
					This browser was removed from registered devices. Enter a new 6-digit pairing code to register it again.
				</span>
			</div>
		{/if}

		<p class="mb-5 text-xs leading-relaxed text-ink-muted">
			Enter the 6-digit code from Lattice on the host:
			<span class="font-medium text-ink">Settings → PCs &amp; devices</span>
			or run <code class="rounded bg-elevated px-1 py-0.5 font-mono text-[11px] text-ink">lattice devices pair</code>.
		</p>

		<form aria-labelledby="access-gate-title" onsubmit={handleSubmit} class="flex flex-col gap-3.5" novalidate>
			<div class="flex flex-col gap-1.5">
				<label for="access-gate-code" class="text-xs font-medium text-ink">
					Pairing code
				</label>
				<input
					{@attach bindCodeInput}
					id="access-gate-code"
					type="text"
					inputmode="numeric"
					autocomplete="one-time-code"
					pattern="[0-9 ]*"
					maxlength="7"
					placeholder="000 000"
					value={formattedCode}
					oninput={onCodeInput}
					disabled={submitting}
					aria-invalid={codeShort || Boolean(errorMsg)}
					aria-describedby={codeShort ? 'access-gate-code-error' : errorMsg ? 'access-gate-error' : undefined}
					data-enroll-code-input
					class="h-12 w-full rounded-lg border bg-canvas px-3 text-center font-mono text-xl font-semibold tracking-[0.28em] text-ink placeholder:text-ink-dim/55 focus:outline-none {codeShort || errorMsg
						? 'border-status-err focus:border-status-err'
						: 'border-border-strong focus:border-ink'}"
				/>
				{#if codeShort}
					<p id="access-gate-code-error" role="alert" class="text-[11.5px] text-status-err">
						Enter all 6 digits of the pairing code.
					</p>
				{/if}
			</div>

			<div class="flex flex-col gap-1.5">
				<label for="access-gate-label" class="text-xs font-medium text-ink-muted">
					Device name <span class="font-normal text-ink-dim">(optional)</span>
				</label>
				<input
					id="access-gate-label"
					type="text"
					maxlength="48"
					bind:value={deviceLabel}
					disabled={submitting}
					placeholder="e.g. MacBook Pro, Chrome"
					data-enroll-label-input
					class="h-9 w-full rounded-lg border border-border-subtle bg-canvas px-3 text-xs text-ink placeholder:text-ink-dim/70 focus:border-border-strong focus:outline-none"
				/>
			</div>

			{#if lattice.pairingUnconfirmed && !errorMsg}
				<p
					role="alert"
					data-enroll-unconfirmed
					class="rounded-lg border border-status-err/40 bg-status-err/12 px-3 py-2 text-xs leading-relaxed text-status-err"
				>
					Could not confirm this browser is paired. Check that cookies are enabled for this site, then try again.
				</p>
			{/if}

			{#if errorMsg}
				<p
					id="access-gate-error"
					role="alert"
					data-enroll-error
					class="rounded-lg border border-status-err/40 bg-status-err/12 px-3 py-2 text-xs leading-relaxed text-status-err"
				>
					{errorMsg}
				</p>
			{/if}

			<button
				type="submit"
				disabled={submitting || normalizedDigits.length !== 6}
				data-enroll-submit
				class="mt-1 flex h-10 w-full items-center justify-center gap-2 rounded-lg border border-border-strong bg-ink px-4 text-xs font-semibold text-canvas transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45"
			>
				{#if submitting}
					<Loader2 class="h-3.5 w-3.5 animate-spin" />
					<span>Pairing…</span>
				{:else}
					<span>Pair this device</span>
				{/if}
			</button>
		</form>
	</div>
</main>
