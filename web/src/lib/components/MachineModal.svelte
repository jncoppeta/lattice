<script lang="ts">
	import {
		Check,
		Copy,
		Laptop,
		Loader2,
		Pencil,
		PowerOff,
		RefreshCw,
		Server,
		ShieldCheck,
		Trash2,
		X
	} from 'lucide-svelte';
	import type { ComputerStatus, HostTailcatStatus } from '$lib/types';
	import { DEFAULT_LATTICE_PORT } from '$lib/ports';
	import { copyToClipboard } from '$lib/terminal/clipboard';
	import { lattice } from '$lib/state/lattice.svelte';
	import { updatesStore } from '$lib/state/updates.svelte';
	import InfoPopover from './InfoPopover.svelte';
	import MtlsConnectionSection from './MtlsConnectionSection.svelte';
	import DerpConnectionSection from './DerpConnectionSection.svelte';

	interface MachinePolicySummary {
		online: boolean;
		readDisabled: boolean;
		canRemoteUpdate: boolean;
		enabledCount: number | null;
		totalCount: number;
		disabledLabels: string[];
	}

	let status = $state<ComputerStatus | null>(null);
	let hostTailcat = $state<HostTailcatStatus | null>(null);
	let policySummary = $state<MachinePolicySummary | null>(null);
	let policySummaryLoading = $state(false);
	let policySummarySeq = 0;
	let policyOffCount = $derived(
		policySummary &&
			policySummary.online &&
			!policySummary.readDisabled &&
			policySummary.enabledCount != null
			? Math.max(0, policySummary.totalCount - policySummary.enabledCount)
			: 0
	);
	let cliVersionDisplay = $derived.by(() => {
		const comp = lattice.managingComputer;
		if (!comp) return null;
		const statusVer = status?.cli_version?.trim() || null;
		const statusRev = status?.cli_revision?.trim() || null;
		if (statusVer) {
			return { version: statusVer, revision: statusRev };
		}
		if (comp.isLocal) {
			const v = updatesStore.snapshot?.cli?.currentVersion?.trim() || null;
			const r = updatesStore.snapshot?.cli?.revision?.trim() || null;
			if (v) return { version: v, revision: r };
		} else {
			const linked = updatesStore.snapshot?.cli?.linkedMachines?.find((m) => m.id === comp.id);
			if (linked?.currentVersion) {
				return { version: linked.currentVersion, revision: linked.revision || null };
			}
		}
		return null;
	});
	let loading = $state(false);
	let error = $state('');
	let editing = $state(false);
	let editingName = $state(false);
	let editLabel = $state('');
	let editTarget = $state('');
	let busyAction = $state(false);
	let mtlsSaving = $state(false);
	let derpSaving = $state(false);
	let derpCustomEnabled = $state(false);
	let derpCustomServer = $state('');
	let derpTouched = $state(false);
	let handshakeBusy = $state(false);

	let savedDerpMode = $derived(
		status?.derp_mode ?? lattice.managingComputer?.derpMode ?? null
	);
	let savedDerpServer = $derived(
		status?.derp_server ?? lattice.managingComputer?.derpServer ?? ''
	);
	let savedDerpCustomEnabled = $derived(
		savedDerpMode === 'private' || savedDerpMode === 'hybrid'
	);
	let derpDirty = $derived.by(() => {
		const comp = lattice.managingComputer;
		if (!comp || comp.isLocal || comp.mode !== 'tailcat') return false;
		if (derpCustomEnabled !== savedDerpCustomEnabled) return true;
		if (!derpCustomEnabled) return false;
		if (derpCustomServer.trim() !== (savedDerpServer || '')) return true;
		return false;
	});

	$effect(() => {
		const comp = lattice.managingComputer;
		if (!comp || comp.isLocal || comp.mode !== 'tailcat' || derpTouched) return;
		derpCustomEnabled = savedDerpCustomEnabled;
		derpCustomServer = savedDerpServer || '';
	});

	async function handleSaveDerp() {
		const comp = lattice.managingComputer;
		if (!comp || comp.isLocal || comp.mode !== 'tailcat' || derpSaving) return;
		if (derpCustomEnabled && !derpCustomServer.trim()) {
			lattice.showToast('Select or save a custom DERP server first');
			return;
		}
		derpSaving = true;
		try {
			await lattice.updateComputerConnection(comp.id, {
				derp_mode: derpCustomEnabled ? 'private' : 'public',
				derp_server: derpCustomEnabled ? derpCustomServer.trim() : null
			});
			derpTouched = false;
			await loadStatus(comp.id);
		} catch (err) {
			lattice.showToast(err instanceof Error ? err.message : 'Could not update DERP settings');
		} finally {
			derpSaving = false;
		}
	}
	let handshakeError = $state('');

	let mtlsEnabled = $state(false);
	let mtlsRequired = $state(true);
	let mtlsPort = $state('');
	let mtlsServerName = $state('');
	let mtlsFingerprint = $state('');
	let mtlsCaPem = $state('');
	let mtlsCertPem = $state('');
	let mtlsKeyPem = $state('');
	let mtlsClearCerts = $state(false);
	let mtlsTouched = $state(false);

	let savedMtlsEnabled = $derived(
		Boolean(status?.mtls ?? lattice.managingComputer?.mtls ?? false)
	);
	let savedMtlsRequired = $derived(
		Boolean(
			status?.mtls_required ??
				lattice.managingComputer?.mtlsRequired ??
				savedMtlsEnabled
		)
	);
	let savedMtlsLockedByHost = $derived(
		Boolean(status?.mtls_locked_by_host ?? lattice.managingComputer?.mtlsLockedByHost ?? false)
	);
	let savedMtlsFallbackActive = $derived(
		Boolean(
			status?.mtls_fallback_active ??
				status?.encryption?.fallback_active ??
				lattice.managingComputer?.mtlsFallbackActive ??
				false
		)
	);
	let savedMtlsFallbackReason = $derived(
		status?.mtls_fallback_reason ??
			status?.encryption?.fallback_reason ??
			lattice.managingComputer?.mtlsFallbackReason ??
			null
	);
	let savedMtlsPort = $derived(
		status?.mtls_port ?? lattice.managingComputer?.mtlsPort ?? null
	);
	let savedMtlsServerName = $derived(
		status?.mtls_server_name ?? lattice.managingComputer?.mtlsServerName ?? ''
	);
	let savedMtlsFingerprint = $derived(
		status?.mtls_fingerprint ?? lattice.managingComputer?.mtlsFingerprint ?? ''
	);
	let savedHasCustomCerts = $derived(
		Boolean(status?.mtls_has_custom_certs ?? lattice.managingComputer?.mtlsHasCustomCerts ?? false)
	);
	let savedCaFingerprint = $derived(
		status?.mtls_ca_fingerprint ?? lattice.managingComputer?.mtlsCaFingerprint ?? null
	);
	let savedCertFingerprint = $derived(
		status?.mtls_cert_fingerprint ?? lattice.managingComputer?.mtlsCertFingerprint ?? null
	);
	let savedCertSubject = $derived(
		status?.mtls_cert_subject ?? lattice.managingComputer?.mtlsCertSubject ?? null
	);
	let savedCertNotAfter = $derived(
		status?.mtls_cert_not_after ?? lattice.managingComputer?.mtlsCertNotAfter ?? null
	);
	let mtlsUploadedCount = $derived(
		[mtlsCaPem, mtlsCertPem, mtlsKeyPem].filter((v) => v.trim().length > 0).length
	);
	let mtlsDirty = $derived.by(() => {
		const comp = lattice.managingComputer;
		if (!comp) return false;
		if (mtlsEnabled !== savedMtlsEnabled) return true;
		if (mtlsEnabled && mtlsRequired !== savedMtlsRequired) return true;
		if (mtlsUploadedCount > 0 || mtlsClearCerts) return true;
		const savedPortStr = savedMtlsPort != null ? String(savedMtlsPort) : '';
		if (mtlsPort.trim() !== savedPortStr) return true;
		if (!comp.isLocal) {
			if (mtlsServerName.trim() !== (savedMtlsServerName || '')) return true;
			if (mtlsFingerprint.trim() !== (savedMtlsFingerprint || '')) return true;
		}
		return false;
	});

	function syncMtlsDraftFromSource(src: {
		mtls?: boolean;
		mtls_required?: boolean;
		mtls_port?: number | null;
		mtls_server_name?: string | null;
		mtls_fingerprint?: string | null;
	}) {
		mtlsEnabled = Boolean(src.mtls);
		mtlsRequired = src.mtls ? src.mtls_required !== false : true;
		mtlsPort = src.mtls_port != null ? String(src.mtls_port) : '';
		mtlsServerName = src.mtls_server_name ?? '';
		mtlsFingerprint = src.mtls_fingerprint ?? '';
		mtlsCaPem = '';
		mtlsCertPem = '';
		mtlsKeyPem = '';
		mtlsClearCerts = false;
		mtlsTouched = false;
	}

	async function loadPolicySummary(computerId: string) {
		const seq = ++policySummarySeq;
		const nodeId = computerId === 'local' ? 'local' : computerId;
		policySummaryLoading = true;
		try {
			const res = await fetch(`/api/policy/overview?node=${encodeURIComponent(nodeId)}`, {
				cache: 'no-store'
			});
			const body = (await res.json().catch(() => ({}))) as {
				nodes?: Array<{
					id: string;
					online: boolean;
					read_disabled?: boolean;
					can_remote_update?: boolean;
					enabled_count: number | null;
					feature_enabled_count?: number | null;
					feature_total_count?: number;
					total_count: number;
					entries?: Array<{ key?: string; label?: string; enabled?: boolean }>;
				}>;
			};
			if (seq !== policySummarySeq) return;
			const node = Array.isArray(body.nodes)
				? body.nodes.find((n) => n.id === nodeId) ?? body.nodes[0] ?? null
				: null;
			if (!res.ok || !node) {
				policySummary = null;
				return;
			}
			const readDisabled = Boolean(node.read_disabled);
			const featureEntries = Array.isArray(node.entries)
				? node.entries.filter((e) => e && e.key !== 'policy_remote_update')
				: [];
			const disabledLabels = readDisabled
				? []
				: featureEntries
						.filter((e) => e && e.enabled === false)
						.map((e) => String(e.label || e.key || ''))
						.filter(Boolean);
			const featureEnabled =
				typeof node.feature_enabled_count === 'number'
					? node.feature_enabled_count
					: featureEntries.length > 0
						? featureEntries.filter((e) => e.enabled !== false).length
						: typeof node.enabled_count === 'number'
							? node.enabled_count
							: null;
			const featureTotal =
				typeof node.feature_total_count === 'number'
					? node.feature_total_count
					: featureEntries.length > 0
						? featureEntries.length
						: typeof node.total_count === 'number'
							? Math.max(1, node.total_count - 1)
							: 15;
			policySummary = {
				online: Boolean(node.online),
				readDisabled,
				canRemoteUpdate: Boolean(node.can_remote_update),
				enabledCount: readDisabled ? null : featureEnabled,
				totalCount: featureTotal,
				disabledLabels
			};
		} catch {
			if (seq === policySummarySeq) policySummary = null;
		} finally {
			if (seq === policySummarySeq) policySummaryLoading = false;
		}
	}

	function openPoliciesForComputer(computerId: string, isLocal: boolean) {
		const nodeId = isLocal ? 'local' : computerId;
		try {
			if (typeof sessionStorage !== 'undefined') {
				sessionStorage.setItem('lattice:mesh-policy-node', nodeId);
			}
		} catch {
			/* ignore storage errors */
		}
		lattice.closeMachineModal();
		lattice.openSettings('mesh-policies');
	}

	async function loadStatus(computerId: string) {
		loading = true;
		error = '';
		try {
			const res = await lattice.getComputerStatus(computerId);
			status = res;
			if (computerId === 'local' && res.host_tailcat) {
				hostTailcat = res.host_tailcat;
			}
			if (!mtlsTouched) {
				syncMtlsDraftFromSource(res);
			}
		} catch (err) {
			status = null;
			error = err instanceof Error ? err.message : 'Unable to probe machine status';
		} finally {
			loading = false;
		}
	}

	function attachModal(_el: HTMLDivElement) {
		const comp = lattice.managingComputer;
		if (!comp) return;
		editing = false;
		editingName = false;
		editLabel = comp.label;
		editTarget = comp.tunnelId;
		status = null;
		hostTailcat = null;
		policySummary = null;
		handshakeError = '';
		syncMtlsDraftFromSource({
			mtls: comp.mtls,
			mtls_required: comp.mtlsRequired,
			mtls_port: comp.mtlsPort ?? null,
			mtls_server_name: comp.mtlsServerName ?? null,
			mtls_fingerprint: comp.mtlsFingerprint ?? null
		});
		void loadStatus(comp.id);
		void loadPolicySummary(comp.isLocal ? 'local' : comp.id);
	}

	async function handleMtlsToggle(next: boolean) {
		const comp = lattice.managingComputer;
		if (!comp) return;
		mtlsTouched = true;
		if (next) {
			mtlsRequired = true;
		}
		// When turning OFF a machine that previously had mTLS enabled, persist immediately
		// so the toggle behaves cleanly as a direct on/off control.
		if (!next && savedMtlsEnabled) {
			mtlsSaving = true;
			try {
				await lattice.updateComputerConnection(comp.id, { mtls: false, mtls_required: false });
				mtlsTouched = false;
				await loadStatus(comp.id);
			} catch (err) {
				mtlsEnabled = true;
				lattice.showToast(err instanceof Error ? err.message : 'Could not disable mTLS');
			} finally {
				mtlsSaving = false;
			}
		}
	}

	async function handleSaveMtls() {
		const comp = lattice.managingComputer;
		if (!comp || mtlsSaving) return;
		if (mtlsUploadedCount > 0 && mtlsUploadedCount < 3) {
			lattice.showToast('Upload all 3 PEM files (CA, client cert, client key) or clear partial files');
			return;
		}
		const trimmedPort = mtlsPort.trim();
		const parsedPort = trimmedPort ? Number(trimmedPort) : null;
		if (
			trimmedPort &&
			(!Number.isInteger(parsedPort) || (parsedPort as number) < 1024 || (parsedPort as number) > 65535 || parsedPort === 22)
		) {
			lattice.showToast('mTLS port must be between 1024 and 65535 (not 22)');
			return;
		}
		mtlsSaving = true;
		try {
			const patch: Parameters<typeof lattice.updateComputerConnection>[1] = {
				mtls: mtlsEnabled,
				mtls_required: mtlsEnabled ? mtlsRequired : false,
				mtls_port: parsedPort
			};
			if (!comp.isLocal) {
				patch.mtls_server_name = mtlsServerName.trim() || null;
				patch.mtls_fingerprint = mtlsFingerprint.trim() || null;
			}
			if (mtlsUploadedCount === 3) {
				patch.mtls_certs = {
					ca_pem: mtlsCaPem,
					cert_pem: mtlsCertPem,
					key_pem: mtlsKeyPem
				};
			} else if (mtlsClearCerts) {
				patch.mtls_clear_certs = true;
			}
			await lattice.updateComputerConnection(comp.id, patch);
			mtlsTouched = false;
			mtlsCaPem = '';
			mtlsCertPem = '';
			mtlsKeyPem = '';
			mtlsClearCerts = false;
			await loadStatus(comp.id);
		} catch (err) {
			lattice.showToast(err instanceof Error ? err.message : 'Could not save mTLS settings');
		} finally {
			mtlsSaving = false;
		}
	}

	function focusNameInput(el: HTMLInputElement) {
		requestAnimationFrame(() => {
			el.focus();
			el.select();
		});
	}

	async function handleSaveName(e: Event) {
		e.preventDefault();
		const comp = lattice.managingComputer;
		const next = editLabel.trim();
		if (!comp || !next || busyAction) return;
		if (next === comp.label) {
			editingName = false;
			return;
		}
		busyAction = true;
		try {
			await lattice.renameComputer(comp.id, next);
			editingName = false;
			await loadStatus(comp.id);
		} catch (err) {
			lattice.showToast(err instanceof Error ? err.message : 'could not rename machine');
		} finally {
			busyAction = false;
		}
	}

	async function handleSaveConnection(e: Event) {
		e.preventDefault();
		const comp = lattice.managingComputer;
		if (!comp || comp.isLocal || !editLabel.trim() || !editTarget.trim() || busyAction) return;
		busyAction = true;
		try {
			const patch =
				comp.mode === 'ssh'
					? { label: editLabel.trim(), ssh: editTarget.trim() }
					: { label: editLabel.trim(), tailcat: editTarget.trim() };
			await lattice.updateComputerConnection(comp.id, patch);
			editing = false;
			await loadStatus(comp.id);
		} catch (err) {
			lattice.showToast(err instanceof Error ? err.message : 'could not update connection');
		} finally {
			busyAction = false;
		}
	}

	async function handleEstablishTailcat(regenerate = false) {
		if (handshakeBusy) return;
		handshakeBusy = true;
		handshakeError = '';
		const poll = setInterval(() => {
			void lattice
				.getHostTailcat()
				.then((st) => {
					hostTailcat = st;
				})
				.catch(() => {});
		}, 400);
		try {
			hostTailcat = await lattice.establishHostTailcat(regenerate);
			await loadStatus('local');
		} catch (err) {
			handshakeError = err instanceof Error ? err.message : 'Tailcat startup failed';
			lattice.showToast(handshakeError);
		} finally {
			clearInterval(poll);
			handshakeBusy = false;
		}
	}

	async function handleDisconnectTailcat() {
		if (handshakeBusy) return;
		handshakeBusy = true;
		handshakeError = '';
		try {
			hostTailcat = await lattice.disconnectHostTailcat(false);
			await loadStatus('local');
		} catch (err) {
			handshakeError = err instanceof Error ? err.message : 'Could not disconnect Tailcat';
		} finally {
			handshakeBusy = false;
		}
	}

	async function handleCopyTailcatAddr(addr: string) {
		const ok = await copyToClipboard(addr);
		if (ok) lattice.showToast('Copied Tailcat address');
	}

	async function handleRemove() {
		const comp = lattice.managingComputer;
		if (!comp || comp.isLocal || busyAction) return;
		busyAction = true;
		try {
			await lattice.removeComputer(comp.id);
		} finally {
			busyAction = false;
		}
	}

	function handleSwitch() {
		const comp = lattice.managingComputer;
		if (!comp) return;
		lattice.selectComputer(comp.id);
		lattice.closeMachineModal();
	}
</script>

{#if lattice.managingComputer}
	{@const comp = lattice.managingComputer}
	{@const isActive = comp.id === lattice.activeComputer.id}
	{@const hoverVia = lattice.computerHoverLabel(comp)}
	{@const hasExistingTailcat = Boolean(hostTailcat?.connected || hostTailcat?.has_identity)}
	<div
		{@attach attachModal}
		class="fixed inset-0 z-[60] flex items-center justify-center px-4"
		role="dialog"
		aria-modal="true"
		aria-label="Manage machine {comp.label}"
		data-machine-modal
	>
		<button
			type="button"
			tabindex="-1"
			onclick={() => lattice.closeMachineModal()}
			aria-label="Close machine modal"
			data-modal-backdrop
			class="fixed inset-0 bg-black/70"
		></button>
		<div class="relative z-10 max-h-[90vh] w-full max-w-md overflow-y-auto rounded-lg border border-border-strong bg-panel shadow-2xl">
			<div class="flex items-center justify-between gap-2 border-b border-border-subtle px-4 py-3">
				<div class="flex min-w-0 flex-1 items-center gap-2">
					{#if comp.isLocal}
						<Laptop class="h-4 w-4 shrink-0 text-ink-muted" />
					{:else}
						<Server class="h-4 w-4 shrink-0 text-ink-muted" />
					{/if}
					{#if editingName}
						<form onsubmit={handleSaveName} class="flex min-w-0 flex-1 items-center gap-1.5">
							<input
								{@attach focusNameInput}
								type="text"
								bind:value={editLabel}
								maxlength="80"
								aria-label="Machine name"
								data-machine-name-input
								onkeydown={(e) => {
									if (e.key === 'Escape') {
										e.stopPropagation();
										editingName = false;
										editLabel = comp.label;
									}
								}}
								class="h-7 min-w-0 flex-1 rounded border border-border-strong bg-canvas px-2 text-xs font-medium text-ink focus:border-ink-muted focus:outline-none"
							/>
							<button
								type="submit"
								disabled={!editLabel.trim() || busyAction}
								data-machine-name-save
								aria-label="Save machine name"
								title="Save name"
								class="flex h-7 w-7 shrink-0 items-center justify-center rounded border border-border-strong bg-elevated text-ink hover:bg-hover disabled:opacity-40"
							>
								<Check class="h-3.5 w-3.5" />
							</button>
							<button
								type="button"
								onclick={() => {
									editingName = false;
									editLabel = comp.label;
								}}
								aria-label="Cancel rename"
								title="Cancel"
								class="flex h-7 w-7 shrink-0 items-center justify-center rounded border border-border-subtle text-ink-dim hover:bg-hover hover:text-ink"
							>
								<X class="h-3.5 w-3.5" />
							</button>
						</form>
					{:else}
						<h2
							ondblclick={() => {
								editLabel = comp.label;
								editingName = true;
							}}
							class="truncate text-sm font-medium text-ink"
							title="Double-click to rename"
						>
							{comp.label}
						</h2>
						<button
							type="button"
							onclick={() => {
								editLabel = comp.label;
								editingName = true;
							}}
							data-machine-rename-btn
							aria-label="Rename machine"
							title="Rename machine"
							class="shrink-0 rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
						>
							<Pencil class="h-3 w-3" />
						</button>
					{/if}
				</div>
				<button
					type="button"
					onclick={() => lattice.closeMachineModal()}
					class="shrink-0 rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Close machine modal"
				>
					<X class="h-4 w-4" />
				</button>
			</div>

			<div class="flex flex-col gap-3.5 p-4">
				<!-- Connection method & live state -->
				<div class="flex flex-col gap-2.5 rounded-md border border-border-subtle bg-canvas p-3 text-xs">
					<div class="flex items-center justify-between gap-2">
						<span class="text-ink-dim">Connected via</span>
						<span class="truncate font-mono text-ink" data-machine-connected-via>
							{status?.connected_via || lattice.computerTooltip(comp)}
						</span>
					</div>

					{#if status?.browser_via}
						<div class="flex items-center justify-between gap-2">
							<span class="text-ink-dim">UI access</span>
							<span class="truncate font-mono text-ink-muted">{status.browser_via}</span>
						</div>
					{/if}

					<div class="flex items-center justify-between gap-2">
						<span class="text-ink-dim">Method</span>
						<div class="flex items-center gap-1.5">
							<span class="font-mono text-ink-muted">{hoverVia}</span>
							{#if savedMtlsFallbackActive}
								<span
									data-machine-mtls-fallback-badge
									title={savedMtlsFallbackReason
										? `mTLS handshake failed (${savedMtlsFallbackReason}); running safely over primary ${comp.mode === 'ssh' ? 'SSH' : 'Tailcat'} transport`
										: `mTLS handshake failed; running safely over primary ${comp.mode === 'ssh' ? 'SSH' : 'Tailcat'} transport`}
									class="inline-flex items-center gap-1 rounded border border-status-warn/50 bg-status-warn/15 px-1.5 py-0.2 font-mono text-[10px] font-medium text-status-warn"
								>
									mTLS fallback · primary only
								</span>
							{/if}
						</div>
					</div>

					{#if savedMtlsFallbackActive}
						<div
							data-machine-mtls-fallback-banner
							class="rounded border border-status-warn/40 bg-status-warn/10 px-2.5 py-2 text-[11px] leading-relaxed text-ink"
							role="status"
						>
							<div class="font-medium text-status-warn">mTLS fallback · primary only</div>
							<p class="mt-0.5 text-[10.5px] text-ink-muted">
								Primary {comp.mode === 'ssh' ? 'SSH tunnel' : 'Tailcat WireGuard'} transport is active so communication is uninterrupted.
								{#if savedMtlsFallbackReason}
									<span class="mt-0.5 block font-mono text-[10px] text-ink-dim">
										TLS reason: {savedMtlsFallbackReason}
									</span>
								{/if}
							</p>
						</div>
					{/if}

					{#if status?.local_port}
						<div class="flex items-center justify-between gap-2">
							<span class="text-ink-dim">Forwarded port</span>
							<span class="font-mono text-ink-muted">
								127.0.0.1:{status.local_port} → :{status.remote_port ?? DEFAULT_LATTICE_PORT}
							</span>
						</div>
					{/if}

					<div class="flex items-center justify-between gap-2">
						<span class="text-ink-dim">Lattice CLI</span>
						<span class="font-mono text-ink" data-machine-cli-version>
							{#if cliVersionDisplay}
								v{cliVersionDisplay.version}{#if cliVersionDisplay.revision && cliVersionDisplay.revision !== 'unknown'}
									<span class="text-ink-dim"> ({cliVersionDisplay.revision})</span>
								{/if}
							{:else if loading}
								<span class="text-ink-dim">checking…</span>
							{:else}
								<span class="text-ink-dim">unavailable</span>
							{/if}
						</span>
					</div>

					{#if comp.isLocal && hostTailcat?.address}
						<div class="flex items-center justify-between gap-2">
							<span class="text-ink-dim">Tailcat address</span>
							<div class="flex min-w-0 items-center gap-1">
								<span class="truncate font-mono text-ink" data-host-tailcat-addr>{hostTailcat.address}</span>
								<button
									type="button"
									onclick={() => hostTailcat?.address && void handleCopyTailcatAddr(hostTailcat.address)}
									class="shrink-0 rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
									title="Copy Tailcat address"
									aria-label="Copy Tailcat address"
								>
									<Copy class="h-3 w-3" />
								</button>
							</div>
						</div>
					{/if}

					{#if !comp.isLocal}
						<div class="h-px bg-border-subtle"></div>
						<div class="flex items-center justify-between gap-3">
							<div class="min-w-0">
								<div class="flex items-center gap-1.5 text-xs font-medium text-ink">
									<span>Keep permanently</span>
									<InfoPopover
										title="Auto-remove protection"
										items={[
											'Pinned hosts stay tracked even if powered off for weeks.',
											`Unpinned hosts auto-remove after ${lattice.networkSettings?.auto_remove_offline_hours ?? 96}h offline.`
										]}
									/>
								</div>
								<div class="text-[10.5px] text-ink-dim">
									{#if comp.neverAutoRemove}
										Pinned
									{:else if lattice.networkSettings?.auto_remove_offline_enabled === false}
										Auto-cleanup off
									{:else}
										Auto-removes after {lattice.networkSettings?.auto_remove_offline_hours ?? 96}h
									{/if}
								</div>
							</div>
							<button
								type="button"
								role="switch"
								aria-checked={Boolean(comp.neverAutoRemove)}
								aria-label="Keep permanently (never auto-remove)"
								disabled={busyAction}
								data-machine-never-remove-toggle
								onclick={async () => {
									if (busyAction) return;
									busyAction = true;
									try {
										const next = !comp.neverAutoRemove;
										await lattice.updateComputerConnection(comp.id, { never_auto_remove: next });
										lattice.showToast(
											next
												? `${comp.label} pinned (never auto-removed)`
												: `${comp.label} uses global offline auto-remove`
										);
										await loadStatus(comp.id);
									} catch (err) {
										lattice.showToast(err instanceof Error ? err.message : 'could not update machine');
									} finally {
										busyAction = false;
									}
								}}
								class="relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors disabled:opacity-50 {comp.neverAutoRemove
									? 'border-ink bg-ink'
									: 'border-border-strong bg-panel'}"
							>
								<span
									class="inline-block h-3.5 w-3.5 rounded-full transition-transform {comp.neverAutoRemove
										? 'translate-x-4 bg-canvas'
										: 'translate-x-0.5 bg-ink-dim'}"
								></span>
							</button>
						</div>
					{/if}

					<div class="h-px bg-border-subtle"></div>

					<div class="flex items-center justify-between gap-2">
						<span class="text-ink-dim">Current status</span>
						<div class="flex items-center gap-2">
							{#if handshakeBusy}
								<span class="flex items-center gap-1.5 font-mono text-[11px] text-ink-muted">
									<Loader2 class="h-3 w-3 animate-spin" />
									{hostTailcat?.stage || 'connecting…'}
								</span>
							{:else if loading}
								<span class="flex items-center gap-1.5 font-mono text-[11px] text-ink-muted">
									<Loader2 class="h-3 w-3 animate-spin" />
									Checking…
								</span>
							{:else if error}
								<span class="font-mono text-[11px] text-status-err">{error}</span>
							{:else if status?.reachable && status?.daemon_ok}
								<span
									class="flex items-center gap-1.5 font-mono text-[11px] text-status-ok"
									data-machine-live-status="connected"
								>
									<span class="h-1.5 w-1.5 rounded-full bg-status-ok"></span>
									Connected{status.latency_ms != null ? ` · ${status.latency_ms}ms` : ''}
								</span>
							{:else if status?.reachable}
								<span
									class="flex items-center gap-1.5 font-mono text-[11px] text-status-warn"
									data-machine-live-status="daemon-offline"
								>
									<span class="h-1.5 w-1.5 rounded-full bg-status-warn"></span>
									Bridge up · daemon offline
								</span>
							{:else}
								<span
									class="flex items-center gap-1.5 font-mono text-[11px] text-status-err"
									data-machine-live-status="offline"
								>
									<span class="h-1.5 w-1.5 rounded-full bg-status-err"></span>
									Unreachable
								</span>
							{/if}

							<button
								type="button"
								onclick={async () => {
									await lattice.reconnectMachine(comp.id);
									await loadStatus(comp.id);
									await loadPolicySummary(comp.isLocal ? 'local' : comp.id);
								}}
								disabled={loading || handshakeBusy}
								data-machine-reconnect
								class="flex h-6 items-center gap-1 rounded border border-border-subtle bg-panel px-2 text-[10px] text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-40"
								title="Reconnect & re-check connection"
								aria-label="Reconnect now"
							>
								<RefreshCw class="h-3 w-3 {loading ? 'animate-spin' : ''}" />
								<span>Reconnect</span>
							</button>
						</div>
					</div>

					<div class="h-px bg-border-subtle"></div>

					<!-- Read-only Mesh RBAC policy summary & jump to inspector -->
					<div class="flex items-center justify-between gap-2">
						<div class="flex min-w-0 items-center gap-1.5">
							<ShieldCheck class="h-3.5 w-3.5 shrink-0 text-ink-dim" />
							<span class="text-ink-dim">Mesh policies</span>
							{#if policySummaryLoading && !policySummary}
								<span class="font-mono text-[10.5px] text-ink-dim">Checking…</span>
							{:else if policySummary && policySummary.online && policySummary.readDisabled}
								<span
									data-machine-policy-badge
									title="Reading machine policies is disabled on {comp.label} (policy_read=off)"
									class="rounded border border-status-warn/50 bg-status-warn/15 px-1.5 py-0.2 font-mono text-[10px] font-medium text-status-warn"
								>
									Read disabled
								</span>
							{:else if policySummary && policySummary.online && policySummary.enabledCount != null}
								<span
									data-machine-policy-badge
									title={policyOffCount > 0 && policySummary.disabledLabels.length > 0
										? `Disabled on ${comp.label}: ${policySummary.disabledLabels.join(', ')}`
										: `All ${policySummary.totalCount} default-on mesh features enabled`}
									class="rounded border px-1.5 py-0.2 font-mono text-[10px] font-medium {policyOffCount > 0
										? 'border-status-warn/50 bg-status-warn/15 text-status-warn'
										: 'border-border-subtle bg-panel text-ink-muted'}"
								>
									{policyOffCount > 0
										? `${policyOffCount} OFF`
										: `${policySummary.enabledCount}/${policySummary.totalCount} ON`}
								</span>
							{:else}
								<span data-machine-policy-badge class="font-mono text-[10.5px] text-ink-dim">
									Unavailable
								</span>
							{/if}
						</div>
						<button
							type="button"
							onclick={() => openPoliciesForComputer(comp.id, comp.isLocal)}
							data-machine-view-policies
							class="flex h-6 shrink-0 items-center gap-1 rounded border border-border-subtle bg-panel px-2 text-[10.5px] text-ink-muted hover:bg-hover hover:text-ink"
						>
							<span>View Mesh Policies</span>
						</button>
					</div>
				</div>

				<!-- Per-machine custom DERP relay selector (Tailcat remote computers) -->
				{#if !comp.isLocal && comp.mode === 'tailcat'}
					<div class="flex flex-col gap-2">
						<DerpConnectionSection
							bind:enabled={derpCustomEnabled}
							bind:derpServer={derpCustomServer}
							disabled={derpSaving || busyAction}
							onToggle={() => {
								derpTouched = true;
							}}
						/>
						{#if derpDirty}
							<div class="flex items-center justify-end gap-2">
								<button
									type="button"
									disabled={derpSaving}
									onclick={() => {
										derpCustomEnabled = savedDerpCustomEnabled;
										derpCustomServer = savedDerpServer || '';
										derpTouched = false;
									}}
									class="h-7 rounded border border-border-subtle px-2.5 text-xs text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-40"
								>
									Reset
								</button>
								<button
									type="button"
									disabled={derpSaving || (derpCustomEnabled && !derpCustomServer.trim())}
									data-derp-save-btn
									onclick={() => void handleSaveDerp()}
									class="inline-flex h-7 items-center gap-1 rounded border border-border-strong bg-elevated px-3 text-xs font-medium text-ink hover:bg-hover disabled:opacity-40"
								>
									{#if derpSaving}
										<Loader2 class="h-3 w-3 animate-spin" />
										<span>Saving…</span>
									{:else}
										<Check class="h-3.5 w-3.5" />
										<span>Save DERP</span>
									{/if}
								</button>
							</div>
						{/if}
					</div>
				{/if}

				<!-- Per-machine / local host mTLS toggle, cert uploads & live handshake test -->
				<div class="flex flex-col gap-2">
					<MtlsConnectionSection
						bind:enabled={mtlsEnabled}
						bind:requireMtls={mtlsRequired}
						bind:mtlsPort
						bind:serverName={mtlsServerName}
						bind:fingerprint={mtlsFingerprint}
						bind:caPem={mtlsCaPem}
						bind:certPem={mtlsCertPem}
						bind:keyPem={mtlsKeyPem}
						bind:clearCerts={mtlsClearCerts}
						hasSavedCustomCerts={savedHasCustomCerts}
						savedCaFingerprint={savedCaFingerprint}
						savedCertFingerprint={savedCertFingerprint}
						savedCertSubject={savedCertSubject}
						savedCertNotAfter={savedCertNotAfter}
						machineId={comp.isLocal ? 'local' : comp.id}
						isLocal={comp.isLocal}
						required={savedMtlsRequired}
						lockedByHost={savedMtlsLockedByHost}
						disabled={busyAction || mtlsSaving}
						onToggle={handleMtlsToggle}
						onRequireToggle={() => {
							mtlsTouched = true;
						}}
					/>
					{#if mtlsEnabled && mtlsDirty}
						<div class="flex items-center justify-end gap-2">
							<button
								type="button"
								disabled={mtlsSaving}
								onclick={() =>
									syncMtlsDraftFromSource({
										mtls: savedMtlsEnabled,
										mtls_required: savedMtlsRequired,
										mtls_port: savedMtlsPort,
										mtls_server_name: savedMtlsServerName,
										mtls_fingerprint: savedMtlsFingerprint
									})}
								class="h-7 rounded border border-border-subtle px-2.5 text-xs text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-40"
							>
								Reset
							</button>
							<button
								type="button"
								disabled={mtlsSaving || (mtlsUploadedCount > 0 && mtlsUploadedCount < 3)}
								data-mtls-save-btn
								onclick={() => void handleSaveMtls()}
								class="inline-flex h-7 items-center gap-1 rounded border border-border-strong bg-elevated px-3 text-xs font-medium text-ink hover:bg-hover disabled:opacity-40"
							>
								{#if mtlsSaving}
									<Loader2 class="h-3 w-3 animate-spin" />
									<span>Saving…</span>
								{:else}
									<Check class="h-3.5 w-3.5" />
									<span>Save mTLS</span>
								{/if}
							</button>
						</div>
					{/if}
				</div>

				{#if handshakeError}
					<p class="rounded border border-status-err/35 bg-status-err/12 px-2.5 py-2 text-[11px] text-status-err" role="alert">
						{handshakeError}
					</p>
				{/if}

				<!-- Remote machine edit connection form -->
				{#if !comp.isLocal && editing}
					<form
						onsubmit={handleSaveConnection}
						class="flex flex-col gap-2.5 rounded-md border border-border-subtle bg-canvas p-3"
					>
						<div class="flex flex-col gap-1">
							<label for="edit-machine-label" class="text-[11px] text-ink-muted">Name</label>
							<input
								id="edit-machine-label"
								type="text"
								bind:value={editLabel}
								placeholder="Machine name"
								class="h-8 rounded border border-border-strong bg-panel px-2.5 text-xs text-ink focus:border-ink-muted focus:outline-none"
							/>
						</div>
						<div class="flex flex-col gap-1">
							<label for="edit-machine-target" class="text-[11px] text-ink-muted">
								{comp.mode === 'ssh' ? 'SSH host' : 'Tailcat address'}
							</label>
							<input
								id="edit-machine-target"
								type="text"
								bind:value={editTarget}
								placeholder={comp.mode === 'ssh' ? 'user@host' : 'tc...'}
								class="h-8 rounded border border-border-strong bg-panel px-2.5 font-mono text-xs text-ink focus:border-ink-muted focus:outline-none"
							/>
						</div>
						<div class="flex items-center justify-end gap-2 pt-1">
							<button
								type="button"
								onclick={() => {
									editing = false;
									editLabel = comp.label;
									editTarget = comp.tunnelId;
								}}
								class="h-7 rounded border border-border-subtle px-2.5 text-xs text-ink-muted hover:bg-hover hover:text-ink"
							>
								Cancel
							</button>
							<button
								type="submit"
								disabled={!editLabel.trim() || !editTarget.trim() || busyAction}
								class="flex h-7 items-center gap-1 rounded border border-border-strong bg-elevated px-3 text-xs font-medium text-ink hover:bg-hover disabled:opacity-40"
							>
								<Check class="h-3.5 w-3.5" />
								Save connection
							</button>
						</div>
					</form>
				{/if}

				<div class="flex flex-wrap items-center justify-between gap-2 pt-1">
					<div class="flex flex-wrap items-center gap-2">
						{#if !comp.isLocal}
							<button
								type="button"
								onclick={() => {
									editLabel = comp.label;
									editTarget = comp.tunnelId;
									editing = !editing;
								}}
								data-machine-edit-connection
								class="flex h-8 items-center gap-1.5 rounded border border-border-subtle px-2.5 text-xs text-ink-muted hover:bg-hover hover:text-ink"
							>
								<Pencil class="h-3 w-3" />
								Edit connection
							</button>
							<button
								type="button"
								onclick={handleRemove}
								disabled={busyAction}
								class="flex h-8 items-center gap-1.5 rounded border border-status-err/40 bg-status-err/12 px-2.5 text-xs text-status-err hover:bg-status-err/20 disabled:opacity-40"
								data-machine-remove
							>
								<Trash2 class="h-3 w-3" />
								Remove
							</button>
						{:else}
							<button
								type="button"
								disabled={handshakeBusy}
								onclick={() => void handleEstablishTailcat(Boolean(hostTailcat?.connected))}
								data-tailcat-start
								class="flex h-8 items-center gap-1.5 rounded border border-border-strong bg-elevated px-3 text-xs font-medium text-ink hover:bg-hover disabled:opacity-40"
							>
								<RefreshCw class="h-3 w-3 {handshakeBusy ? 'animate-spin' : ''}" />
								{hostTailcat?.connected
									? 'Rotate Tailcat address'
									: hasExistingTailcat
										? 'Start Tailcat'
										: 'Enable Tailcat'}
							</button>
							{#if hostTailcat?.connected}
								<button
									type="button"
									disabled={handshakeBusy}
									onclick={() => void handleDisconnectTailcat()}
									data-tailcat-stop
									class="flex h-8 items-center gap-1.5 rounded border border-status-err/40 bg-status-err/12 px-2.5 text-xs text-status-err hover:bg-status-err/20 disabled:opacity-40"
								>
									<PowerOff class="h-3 w-3" />
									Disconnect
								</button>
							{/if}
						{/if}
					</div>

					<div class="flex items-center gap-2">
						{#if !isActive}
							<button
								type="button"
								onclick={handleSwitch}
								class="h-8 rounded border border-border-strong bg-elevated px-3.5 text-xs font-medium text-ink hover:bg-hover"
							>
								Use this computer
							</button>
						{:else}
							<button
								type="button"
								onclick={() => lattice.closeMachineModal()}
								class="h-8 rounded border border-border-subtle px-3 text-xs text-ink-muted hover:bg-hover hover:text-ink"
							>
								Done
							</button>
						{/if}
					</div>
				</div>
			</div>
		</div>
	</div>
{/if}
