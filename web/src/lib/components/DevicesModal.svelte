<script lang="ts">
	import {
		ArrowUpRight,
		Check,
		Copy,
		KeyRound,
		Laptop,
		Loader2,
		Pencil,
		Plus,
		Smartphone,
		Trash2,
		User,
		Users,
		X
	} from 'lucide-svelte';
	import { copyToClipboard } from '$lib/terminal/clipboard';
	import { lattice } from '$lib/state/lattice.svelte';
	import InfoPopover from '$lib/components/InfoPopover.svelte';

	let pairInput = $state('');
	let deviceLabelInput = $state('');
	let pairBusy = $state(false);
	let pairError = $state('');
	let mintBusy = $state(false);
	let selfEnrollBusy = $state(false);
	let selfEnrollLabel = $state('');
	let editingSelfName = $state(false);
	let selfNameDraft = $state('');
	let renamingDeviceId = $state<string | null>(null);
	let renameDeviceDraft = $state('');

	function describeViewerLocation(workspaceId: string, tabId: string, target: string): string {
		const ws = lattice.workspaces.find((w) => w.id === workspaceId);
		const tab = ws?.tabs.find((t) => t.id === tabId);
		if (ws && tab) return `${ws.name} / ${tab.title}`;
		return target || 'Connected';
	}

	async function handleRedeemCode(e: Event) {
		e.preventDefault();
		const digits = pairInput.replace(/\D/g, '');
		if (digits.length !== 6 || pairBusy) return;
		pairBusy = true;
		pairError = '';
		try {
			await lattice.redeemPairingCode(digits, deviceLabelInput.trim() || undefined);
			pairInput = '';
			deviceLabelInput = '';
		} catch (err) {
			pairError = err instanceof Error ? err.message : 'Invalid pairing code';
		} finally {
			pairBusy = false;
		}
	}

	async function handleStartPairing() {
		if (mintBusy) return;
		mintBusy = true;
		pairError = '';
		try {
			await lattice.startDevicePairing();
		} catch (err) {
			pairError = err instanceof Error ? err.message : 'Could not generate pairing code';
		} finally {
			mintBusy = false;
		}
	}

	async function handleEnrollLocalBrowser(e: Event) {
		e.preventDefault();
		if (selfEnrollBusy) return;
		selfEnrollBusy = true;
		pairError = '';
		try {
			await lattice.enrollLocalBrowser(selfEnrollLabel.trim() || undefined);
			selfEnrollLabel = '';
		} catch (err) {
			pairError = err instanceof Error ? err.message : 'Could not register this browser';
		} finally {
			selfEnrollBusy = false;
		}
	}

	async function handleCopyPairUrl(url: string) {
		const ok = await copyToClipboard(url);
		if (ok) lattice.showToast('Copied enrollment link');
	}

	async function handleCopyCode(code: string) {
		const ok = await copyToClipboard(code);
		if (ok) lattice.showToast('Copied pairing code');
	}

	function handleSaveSelfName(e: Event) {
		e.preventDefault();
		if (selfNameDraft.trim()) {
			lattice.renameSelfSession(selfNameDraft.trim());
		}
		editingSelfName = false;
	}

	async function handleSaveDeviceName(e: Event, id: string) {
		e.preventDefault();
		if (!renameDeviceDraft.trim()) return;
		await lattice.renameEnrolledDevice(id, renameDeviceDraft.trim());
		renamingDeviceId = null;
	}
</script>

<!-- Full-screen Enrollment Gate when remote access requires a paired device -->
{#if lattice.pairingRequired}
	<div
		class="fixed inset-0 z-50 flex items-center justify-center bg-canvas/95 px-4 backdrop-blur-sm"
		role="dialog"
		aria-modal="true"
		aria-label="Enroll this device"
		data-enrollment-gate
	>
		<form
			onsubmit={handleRedeemCode}
			class="flex w-full max-w-sm flex-col gap-4 rounded-xl border border-border-strong bg-panel p-5 shadow-2xl"
		>
			<div class="flex items-center gap-2.5">
				<div class="flex h-9 w-9 items-center justify-center rounded-lg border border-border-strong bg-elevated text-ink">
					<KeyRound class="h-4 w-4" />
				</div>
				<div>
					<h1 class="text-sm font-semibold text-ink">Enroll this device</h1>
					<p class="text-[11px] text-ink-dim">
						{#if lattice.authState?.revoked}
							This browser was removed from registered devices. Enter a new 6-digit code to re-register.
						{:else}
							Enter the 6-digit code from Lattice or `lattice devices pair`
						{/if}
					</p>
				</div>
			</div>

			<div class="flex flex-col gap-1.5">
				<label for="gate-pair-code" class="text-[11px] text-ink-muted">Pairing code</label>
				<input
					id="gate-pair-code"
					type="text"
					inputmode="numeric"
					autocomplete="one-time-code"
					maxlength="7"
					bind:value={pairInput}
					placeholder="000 000"
					data-enroll-code-input
					class="h-11 rounded-lg border border-border-strong bg-canvas px-3 text-center font-mono text-lg tracking-[0.25em] text-ink focus:border-ink-muted focus:outline-none"
				/>
			</div>

			<div class="flex flex-col gap-1.5">
				<label for="gate-device-label" class="text-[11px] text-ink-muted">Device name (optional)</label>
				<input
					id="gate-device-label"
					type="text"
					maxlength="48"
					bind:value={deviceLabelInput}
					placeholder="e.g. MacBook Pro, iPhone"
					class="h-8 rounded-md border border-border-subtle bg-canvas px-2.5 text-xs text-ink focus:border-border-strong focus:outline-none"
				/>
			</div>

			{#if pairError}
				<p class="rounded border border-status-err/35 bg-status-err/12 px-2.5 py-1.5 text-[11px] text-status-err" role="alert">
					{pairError}
				</p>
			{/if}

			<button
				type="submit"
				disabled={pairInput.replace(/\D/g, '').length !== 6 || pairBusy}
				data-enroll-submit
				class="flex h-9 items-center justify-center gap-2 rounded-lg border border-border-strong bg-ink text-xs font-medium text-canvas hover:opacity-90 disabled:opacity-40"
			>
				{#if pairBusy}
					<Loader2 class="h-3.5 w-3.5 animate-spin" />
					<span>Enrolling…</span>
				{:else}
					<span>Enroll device</span>
				{/if}
			</button>
		</form>
	</div>
{/if}

<!-- Active Viewers & Enrolled Devices Modal -->
{#if lattice.devicesModalOpen && !lattice.pairingRequired}
	<div
		class="fixed inset-0 z-50 flex items-center justify-center px-4"
		role="dialog"
		aria-modal="true"
		aria-label="Active viewers and enrolled devices"
		data-devices-modal
	>
		<button
			type="button"
			tabindex="-1"
			onclick={() => lattice.closeDevicesModal()}
			aria-label="Close viewers and devices modal"
			data-modal-backdrop
			class="fixed inset-0 bg-black/70"
		></button>

		<div class="relative z-10 flex max-h-[84vh] w-full max-w-md flex-col overflow-hidden rounded-xl border border-border-strong bg-panel shadow-2xl">
			<div class="flex items-center justify-between border-b border-border-subtle px-4 py-3">
				<div class="flex items-center gap-2">
					<Users class="h-4 w-4 text-ink-muted" />
					<h2 class="text-sm font-medium text-ink">Viewers & Devices</h2>
					<span data-pill-badge class="rounded border border-border-subtle bg-elevated px-1.5 py-0.5 font-mono text-[10px] text-ink-muted">
						{lattice.viewers.length} online
					</span>
				</div>
				<button
					type="button"
					onclick={() => lattice.closeDevicesModal()}
					class="rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Close"
				>
					<X class="h-4 w-4" />
				</button>
			</div>

			<div class="flex flex-col gap-4 overflow-y-auto p-4">
				<!-- ACTIVE VIEWERS RIGHT NOW -->
				<section class="flex flex-col gap-2">
					<div class="flex items-center justify-between">
						<h3 class="text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
							Viewing right now
						</h3>
						<span class="text-[10px] text-ink-dim">Ephemeral per browser session</span>
					</div>

					<div class="flex flex-col gap-1.5">
						{#each lattice.viewers as viewer (viewer.sessionId)}
							{@const isSelf = viewer.sessionId === lattice.selfPresence?.sessionId}
							{@const locationLabel = describeViewerLocation(
								viewer.workspaceId,
								viewer.tabId,
								viewer.target
							)}
							<div
								data-viewer-row={viewer.sessionId}
								class="flex items-center justify-between gap-2 rounded-lg border border-border-subtle bg-canvas px-2.5 py-2 text-xs"
							>
								<div class="flex min-w-0 flex-1 items-center gap-2.5">
									<span
										data-viewer-avatar
										class="flex h-6 w-6 shrink-0 items-center justify-center rounded-full font-sans text-[11px] font-semibold leading-none {isSelf
											? 'bg-ink text-canvas'
											: ''}"
										style={!isSelf ? `--viewer-color: ${viewer.color};` : ''}
									>
										{((viewer.name || viewer.deviceLabel || '?').trim().match(/[A-Za-z0-9]/)?.[0] || '?').toUpperCase()}
									</span>
									<div class="min-w-0 flex-1">
										{#if isSelf && editingSelfName}
											<form onsubmit={handleSaveSelfName} class="flex items-center gap-1">
												<input
													type="text"
													maxlength="40"
													bind:value={selfNameDraft}
													class="h-6 min-w-0 flex-1 rounded border border-border-strong bg-panel px-1.5 text-xs text-ink focus:outline-none"
												/>
												<button
													type="submit"
													class="rounded p-1 text-ink hover:bg-hover"
													aria-label="Save name"
												>
													<Check class="h-3 w-3" />
												</button>
											</form>
										{:else}
											<div class="flex items-center gap-1.5">
												<span class="truncate font-medium text-ink">{viewer.name}</span>
												{#if isSelf}
													<span data-pill-badge class="rounded border border-border-subtle bg-elevated px-1 py-0.2 font-mono text-[9px] text-ink-dim">
														you
													</span>
													<button
														type="button"
														onclick={() => {
															selfNameDraft = viewer.name;
															editingSelfName = true;
														}}
														class="rounded p-0.5 text-ink-dim hover:text-ink"
														title="Rename this browser session"
														aria-label="Rename this browser session"
													>
														<Pencil class="h-2.5 w-2.5" />
													</button>
												{/if}
											</div>
										{/if}
										<div class="flex items-center gap-1.5 truncate font-mono text-[10px] text-ink-dim">
											<span class="truncate">{locationLabel}</span>
											{#if viewer.deviceLabel}
												<span>·</span>
												<span class="truncate">{viewer.deviceLabel}</span>
											{/if}
										</div>
									</div>
								</div>

								{#if !isSelf && viewer.workspaceId}
									<button
										type="button"
										onclick={() => lattice.jumpToViewer(viewer)}
										data-jump-viewer={viewer.sessionId}
										class="flex h-7 shrink-0 items-center gap-1 rounded-md border border-border-subtle bg-panel px-2 text-[11px] text-ink-muted hover:border-border-strong hover:text-ink"
										title="Jump to what {viewer.name} is viewing"
									>
										<span>View</span>
										<ArrowUpRight class="h-3 w-3" />
									</button>
								{/if}
							</div>
						{/each}
					</div>
				</section>

				<!-- PAIR / ENROLL NEW DEVICE -->
				<section class="flex flex-col gap-2 rounded-lg border border-border-subtle bg-canvas p-3">
					<div class="flex flex-wrap items-center justify-between gap-2">
						<div class="flex items-center gap-1.5">
							<h3 class="text-xs font-medium text-ink">Pair a new device</h3>
							<InfoPopover
								title="Device pairing"
								items={[
									'Generates a single-use 6-digit code valid for 10 minutes.',
									'Each paired browser gets its own color, session, and DB-backed settings.'
								]}
							/>
						</div>
						{#if !lattice.pairingCode?.active}
							<button
								type="button"
								disabled={mintBusy}
								onclick={handleStartPairing}
								data-start-pairing
								class="flex h-7 shrink-0 items-center gap-1 rounded-md border border-border-strong bg-elevated px-2.5 text-[11px] font-medium text-ink hover:bg-hover disabled:opacity-40"
							>
								{#if mintBusy}
									<Loader2 class="h-3 w-3 animate-spin" />
								{:else}
									<Plus class="h-3 w-3" />
								{/if}
								<span>Generate code</span>
							</button>
						{/if}
					</div>

					{#if lattice.pairingCode?.active && lattice.pairingCode.code}
						<div
							class="mt-1 flex flex-col gap-2 rounded-md border border-border-strong bg-panel p-3"
							data-active-pair-code
						>
							<div class="flex items-center justify-between gap-2">
								<span
									class="font-mono text-xl font-semibold tracking-[0.2em] text-ink"
									data-pair-code-value
								>
									{lattice.pairingCode.formatted_code || lattice.pairingCode.code}
								</span>
								<div class="flex items-center gap-1">
									<button
										type="button"
										onclick={() =>
											lattice.pairingCode?.code && void handleCopyCode(lattice.pairingCode.code)}
										class="flex h-7 items-center gap-1 rounded border border-border-subtle px-2 text-[11px] text-ink-muted hover:bg-hover hover:text-ink"
									>
										<Copy class="h-3 w-3" />
										<span>Code</span>
									</button>
									{#if lattice.pairingCode.pair_url}
										<button
											type="button"
											onclick={() =>
												lattice.pairingCode?.pair_url &&
												void handleCopyPairUrl(lattice.pairingCode.pair_url)}
											class="flex h-7 items-center gap-1 rounded border border-border-subtle px-2 text-[11px] text-ink-muted hover:bg-hover hover:text-ink"
										>
											<Copy class="h-3 w-3" />
											<span>Link</span>
										</button>
									{/if}
									<button
										type="button"
										onclick={() => void lattice.cancelDevicePairing()}
										class="flex h-7 items-center rounded border border-border-subtle px-2 text-[11px] text-ink-dim hover:bg-hover hover:text-ink"
									>
										Cancel
									</button>
								</div>
							</div>
							<p class="font-mono text-[10px] text-ink-dim">
								Single-use · expires in 10 min · open the link or enter code on the other device
							</p>
						</div>
					{/if}

					{#if pairError}
						<p class="text-[11px] text-status-err">{pairError}</p>
					{/if}

					{#if lattice.authState?.via === 'local'}
						<form
							onsubmit={handleEnrollLocalBrowser}
							data-enroll-local-form
							class="mt-1 flex items-center gap-1.5 border-t border-border-subtle pt-2.5"
						>
							<input
								type="text"
								maxlength="48"
								bind:value={selfEnrollLabel}
								placeholder="Register this browser (e.g. Chrome Desktop)"
								data-enroll-local-input
								class="h-7 min-w-0 flex-1 rounded-md border border-border-subtle bg-panel px-2 text-[11px] text-ink placeholder:text-ink-dim focus:border-border-strong focus:outline-none"
							/>
							<button
								type="submit"
								disabled={selfEnrollBusy}
								data-enroll-local-submit
								class="flex h-7 shrink-0 items-center gap-1 rounded-md border border-border-strong bg-elevated px-2.5 text-[11px] font-medium text-ink hover:bg-hover disabled:opacity-40"
							>
								{#if selfEnrollBusy}
									<Loader2 class="h-3 w-3 animate-spin" />
								{/if}
								<span>Register browser</span>
							</button>
						</form>
					{/if}
				</section>

				<!-- ENROLLED DEVICES LIST -->
				<section class="flex flex-col gap-2">
					<h3 class="text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
						Enrolled devices ({lattice.enrolledDevices.length})
					</h3>

					{#if lattice.enrolledDevices.length === 0}
						<p class="rounded-lg border border-border-subtle bg-canvas px-3 py-2.5 text-xs text-ink-dim">
							No remote devices enrolled yet.
						</p>
					{:else}
						<div class="flex flex-col gap-1.5">
							{#each lattice.enrolledDevices as dev (dev.id)}
								<div
									data-enrolled-device={dev.id}
									class="flex items-center justify-between gap-2 rounded-lg border border-border-subtle bg-canvas px-2.5 py-2 text-xs"
								>
									<div class="flex min-w-0 flex-1 items-center gap-2">
										<span
											class="h-2.5 w-2.5 shrink-0 rounded-full"
											style="background-color: {dev.color};"
											title="Assigned device color"
										></span>
										{#if dev.kind === 'phone'}
											<Smartphone class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
										{:else}
											<Laptop class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
										{/if}
										{#if renamingDeviceId === dev.id}
											<form
												onsubmit={(e) => void handleSaveDeviceName(e, dev.id)}
												class="flex min-w-0 flex-1 items-center gap-1"
											>
												<input
													type="text"
													maxlength="48"
													bind:value={renameDeviceDraft}
													class="h-6 min-w-0 flex-1 rounded border border-border-strong bg-panel px-1.5 text-xs text-ink focus:outline-none"
												/>
												<button
													type="submit"
													class="rounded p-1 text-ink hover:bg-hover"
													aria-label="Save device name"
												>
													<Check class="h-3 w-3" />
												</button>
											</form>
										{:else}
											<div class="min-w-0 flex-1">
												<div class="flex items-center gap-1.5">
													<span class="truncate font-medium text-ink">{dev.label}</span>
													{#if dev.current}
														<span class="rounded bg-elevated px-1 font-mono text-[9px] text-ink-dim">
															this device
														</span>
													{/if}
													{#if (dev.online_sessions || 0) > 0}
														<span class="font-mono text-[10px] text-status-ok">
															· {dev.online_sessions} online
														</span>
													{/if}
												</div>
											</div>
										{/if}
									</div>

									<div class="flex shrink-0 items-center gap-1">
										<button
											type="button"
											onclick={() => {
												renamingDeviceId = dev.id;
												renameDeviceDraft = dev.label;
											}}
											class="rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
											title="Rename device"
											aria-label="Rename {dev.label}"
										>
											<Pencil class="h-3 w-3" />
										</button>
										<button
											type="button"
											onclick={() => void lattice.revokeEnrolledDevice(dev.id)}
											data-revoke-device={dev.id}
											class="rounded p-1 text-ink-dim hover:bg-status-err/15 hover:text-status-err"
											title="Revoke device"
											aria-label="Revoke {dev.label}"
										>
											<Trash2 class="h-3 w-3" />
										</button>
									</div>
								</div>
							{/each}
						</div>
					{/if}
				</section>
			</div>
		</div>
	</div>
{/if}
