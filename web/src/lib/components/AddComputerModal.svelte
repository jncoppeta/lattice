<script lang="ts">
	import { Link2, X } from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import { DEFAULT_LATTICE_PORT } from '$lib/ports';
	import InfoPopover from './InfoPopover.svelte';
	import MtlsConnectionSection from './MtlsConnectionSection.svelte';
	import DerpConnectionSection from './DerpConnectionSection.svelte';

	let mode = $state<'ssh' | 'tailcat'>('ssh');
	let label = $state('');
	let target = $state('');
	let defaultRemotePort = $derived(lattice.networkSettings?.default_remote_port ?? DEFAULT_LATTICE_PORT);
	let remotePortInput = $state('');
	let customDerp = $state(false);
	let derpServer = $state('');
	let derpPrefill = $state('');
	let derpDraftEndpoint = $state('');
	let derpDraftName = $state('');
	let derpDraftAuthKey = $state('');
	let derpDraftAuthHeader = $state('');
	let derpDraftDerpPath = $state('');
	let derpDraftCaPem = $state('');
	let derpDraftCertPin = $state('');
	let derpDraftClientCertPem = $state('');
	let derpDraftClientKeyPem = $state('');
	let derpDraftRegionId = $state('901');
	let derpDraftAllowPrivate = $state(false);
	let lastInspectedAddr = '';
	let lastDecodedSuperBundle = '';

	// Round 4 & 5: Super-Paste magic — pasting `lattice up secure` output (`tc...` + `ltmtls1:...`)
	// auto-extracts BOTH, decodes fail-shut PQC mTLS certs, fills Name, and auto-detects self-hosted DERP!
	$effect(() => {
		if (mode !== 'tailcat') return;
		const raw = target.trim();
		const tcMatch = raw.match(/(tc[A-Za-z0-9_-]{40,})/);
		const bundleMatch = raw.match(/(ltmtls1:[A-Za-z0-9_-]{20,})/);

		if (bundleMatch?.[1] && bundleMatch[1] !== lastDecodedSuperBundle) {
			const token = bundleMatch[1];
			lastDecodedSuperBundle = token;
			void lattice
				.decodeMtlsPairingBundle(token)
				.then((decoded) => {
					mtlsEnabled = true;
					mtlsRequired = true;
					mtlsCaPem = decoded.ca_pem;
					mtlsCertPem = decoded.client_cert_pem;
					mtlsKeyPem = decoded.client_key_pem;
					if (decoded.mtls_port) mtlsPort = String(decoded.mtls_port);
					if (decoded.server_name) mtlsServerName = decoded.server_name;
					if (decoded.server_fingerprint_sha256) mtlsFingerprint = decoded.server_fingerprint_sha256;
					if (!label.trim() && decoded.host_label) label = decoded.host_label;
					if (tcMatch?.[1]) target = tcMatch[1];
					lattice.showToast(`Auto-configured fail-shut mTLS for ${decoded.host_label || 'host'}`);
				})
				.catch(() => {
					/* encrypted bundle — paste into mTLS section with passphrase */
				});
		}

		const addr = tcMatch?.[1] ?? '';
		if (!addr || addr === lastInspectedAddr) return;
		lastInspectedAddr = addr;
		void lattice.inspectTailcatAddress(addr).then((info) => {
			if (!info) return;
			if (info.is_self_hosted) {
				customDerp = true;
				if (info.matched_server_id) {
					derpServer = info.matched_server_id;
					derpPrefill = '';
					lattice.showToast(`Detected self-hosted DERP: ${info.matched_server_name || info.matched_server_id}`);
				} else if (info.derp_url) {
					derpServer = '';
					derpPrefill = info.derp_url;
				}
			}
		});
	});
	let mtlsEnabled = $state(false);
	let mtlsRequired = $state(true);
	let mtlsPort = $state('');
	let mtlsServerName = $state('');
	let mtlsFingerprint = $state('');
	let mtlsCaPem = $state('');
	let mtlsCertPem = $state('');
	let mtlsKeyPem = $state('');
	let busy = $state(false);

	let parsedPort = $derived.by(() => {
		const n = Number(remotePortInput.trim());
		return Number.isInteger(n) && n >= 1 && n <= 65535 ? n : defaultRemotePort;
	});
	let portValid = $derived.by(() => {
		const raw = remotePortInput.trim();
		if (!raw) return true;
		const n = Number(raw);
		return Number.isInteger(n) && n >= 1 && n <= 65535;
	});

	let conflict = $derived(lattice.findComputerConflict(mode, label, target, parsedPort));
	let conflictMessage = $derived.by(() => {
		if (!conflict) return '';
		const existingMethod = conflict.mode === 'tailcat' ? 'Tailcat' : 'SSH';
		const requestedMethod = mode === 'tailcat' ? 'Tailcat' : 'SSH';
		if (conflict.mode !== mode) {
			return `Host "${conflict.label}" is already connected via ${existingMethod} and cannot also be connected via ${requestedMethod}. Disconnect ${existingMethod} first.`;
		}
		return `Host "${conflict.label}" is already connected via ${existingMethod}.`;
	});

	function focusOnMount(el: HTMLInputElement) {
		el.focus();
	}

	function close() {
		lattice.addComputerOpen = false;
	}

	// Mounted only while the modal is open (see +page.svelte), so this runs per open.
	void lattice.loadNetworkSettings();
	void lattice.loadDerpConfig();

	async function handleSubmit(e: Event) {
		e.preventDefault();
		if (!label.trim() || !target.trim() || !portValid || busy || conflict) return;
		const uploadedCount = [mtlsCaPem, mtlsCertPem, mtlsKeyPem].filter((v) => v.trim().length > 0).length;
		if (mtlsEnabled && uploadedCount > 0 && uploadedCount < 3) {
			lattice.showToast('Upload all 3 PEM files (CA, client cert, client key) or clear partial uploads');
			return;
		}
		const parsedMtlsPort = mtlsPort.trim() ? Number(mtlsPort.trim()) : null;
		if (
			mtlsEnabled &&
			mtlsPort.trim() &&
			(!Number.isInteger(parsedMtlsPort) || (parsedMtlsPort as number) < 1024 || (parsedMtlsPort as number) > 65535 || parsedMtlsPort === 22)
		) {
			lattice.showToast('mTLS port must be between 1024 and 65535 (not 22)');
			return;
		}
		const cleanTarget =
			mode === 'tailcat'
				? (target.trim().match(/(tc[A-Za-z0-9_-]+)/)?.[1] ?? target.trim())
				: target.trim();
		const effectiveLabel =
			label.trim() ||
			(mode === 'ssh' ? cleanTarget.split('@').pop()?.split(':')[0] || '' : `host-${cleanTarget.slice(-6)}`);
		if (!effectiveLabel || !cleanTarget) return;
		let resolvedDerpServer = derpServer.trim();
		if (mode === 'tailcat' && customDerp && !resolvedDerpServer && !derpDraftEndpoint.trim()) {
			lattice.showToast('Enter a custom DERP URL or turn Custom DERP off');
			return;
		}
		busy = true;
		try {
			if (mode === 'tailcat' && customDerp && !resolvedDerpServer && derpDraftEndpoint.trim()) {
				const rawUrl = derpDraftEndpoint.trim();
				const u = new URL(/^https?:\/\//i.test(rawUrl) ? rawUrl : `https://${rawUrl}`);
				const host = u.hostname.replace(/^\[|\]$/g, '');
				const port = u.port ? Number(u.port) : 443;
				const isMap = u.pathname && u.pathname !== '/' && u.pathname.endsWith('.json');
				const parsedPath = !isMap && u.pathname && u.pathname !== '/' ? u.pathname : undefined;
				const srvName = derpDraftName.trim() || host;
				const updatedDerp = await lattice.upsertPrivateDerpServer({
					name: srvName,
					hostname: isMap ? undefined : host,
					derp_map_url: isMap ? u.toString() : undefined,
					derp_port: port,
					derp_path: derpDraftDerpPath.trim() || parsedPath || undefined,
					auth_key: derpDraftAuthKey.trim() || undefined,
					auth_header: derpDraftAuthHeader.trim() || undefined,
					region_id: Number(derpDraftRegionId) || 901,
					cert_sha256: derpDraftCertPin.trim() || undefined,
					ca_pem: derpDraftCaPem.trim() || undefined,
					client_cert_pem: derpDraftClientCertPem.trim() || undefined,
					client_key_pem: derpDraftClientKeyPem.trim() || undefined,
					allow_private_ip: derpDraftAllowPrivate
				});
				const savedSrv =
					updatedDerp.servers.find((s) => s.name === srvName) ??
					updatedDerp.servers[updatedDerp.servers.length - 1];
				if (savedSrv) resolvedDerpServer = savedSrv.id;
			}
			await lattice.addComputer(mode, effectiveLabel, cleanTarget, parsedPort, {
				...(mode === 'tailcat'
					? {
							derp_mode: customDerp ? 'private' : 'public',
							derp_server: customDerp ? resolvedDerpServer : null
						}
					: {}),
				mtls: mtlsEnabled,
				mtls_required: mtlsEnabled ? mtlsRequired : false,
				mtls_port: mtlsEnabled ? parsedMtlsPort : null,
				mtls_server_name: mtlsEnabled && mtlsServerName.trim() ? mtlsServerName.trim() : null,
				mtls_fingerprint: mtlsEnabled && mtlsFingerprint.trim() ? mtlsFingerprint.trim() : null,
				mtls_certs:
					mtlsEnabled && uploadedCount === 3
						? { ca_pem: mtlsCaPem, cert_pem: mtlsCertPem, key_pem: mtlsKeyPem }
						: null
			});
			label = '';
			target = '';
			remotePortInput = '';
			customDerp = false;
			derpServer = '';
			derpPrefill = '';
			derpDraftEndpoint = '';
			derpDraftName = '';
			derpDraftAuthKey = '';
			derpDraftAuthHeader = '';
			derpDraftDerpPath = '';
			derpDraftCaPem = '';
			derpDraftCertPin = '';
			derpDraftClientCertPem = '';
			derpDraftClientKeyPem = '';
			derpDraftRegionId = '901';
			derpDraftAllowPrivate = false;
			lastInspectedAddr = '';
			lastDecodedSuperBundle = '';
			mtlsEnabled = false;
			mtlsRequired = true;
			mtlsPort = '';
			mtlsServerName = '';
			mtlsFingerprint = '';
			mtlsCaPem = '';
			mtlsCertPem = '';
			mtlsKeyPem = '';
		} catch (err) {
			lattice.showToast(err instanceof Error ? err.message : 'could not add computer');
		} finally {
			busy = false;
		}
	}
</script>

{#if lattice.addComputerOpen}
	<div
		class="fixed inset-0 z-50 flex items-center justify-center px-4"
		role="dialog"
		aria-modal="true"
		aria-label="Add computer"
		data-add-computer-modal
	>
		<button
			type="button"
			tabindex="-1"
			onclick={close}
			aria-label="Close modal"
			data-modal-backdrop
			class="fixed inset-0 bg-black/70"
		></button>
		<div class="relative z-10 max-h-[90vh] w-full max-w-md overflow-y-auto rounded-lg border border-border-strong bg-panel shadow-2xl">
			<div class="flex items-center justify-between border-b border-border-subtle px-4 py-3">
				<div class="flex items-center gap-2">
					<Link2 class="h-4 w-4 text-ink-muted" />
					<h2 class="text-sm font-medium text-ink">Add computer</h2>
				</div>
				<button
					type="button"
					onclick={close}
					class="rounded p-1 text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Close modal"
				>
					<X class="h-4 w-4" />
				</button>
			</div>

			<form onsubmit={handleSubmit} class="flex flex-col gap-4 p-4">
				<div class="flex gap-2">
					<button
						type="button"
						onclick={() => (mode = 'ssh')}
						data-mode-btn="ssh"
						class="h-8 flex-1 rounded border px-3 text-xs {mode === 'ssh'
							? 'border-border-strong bg-elevated font-medium text-ink'
							: 'border-border-subtle text-ink-muted'}"
					>
						SSH
					</button>
					<button
						type="button"
						onclick={() => (mode = 'tailcat')}
						data-mode-btn="tailcat"
						class="h-8 flex-1 rounded border px-3 text-xs {mode === 'tailcat'
							? 'border-border-strong bg-elevated font-medium text-ink'
							: 'border-border-subtle text-ink-muted'}"
					>
						Tailcat
					</button>
					<InfoPopover
						title="Connection method"
						items={[
							'One connection method per host (Tailcat or SSH, not both).',
							mode === 'tailcat'
								? 'Run lattice up --mtls (or lattice up) on the remote host and paste its tc… key.'
								: 'Run lattice host start on the remote host, then enter user@host.'
						]}
						command={mode === 'tailcat'
							? `lattice up${mtlsEnabled ? ' --mtls' : ''}${parsedPort !== DEFAULT_LATTICE_PORT ? ` --port ${parsedPort}` : ''}`
							: `lattice host start${parsedPort !== DEFAULT_LATTICE_PORT ? ` --port ${parsedPort}` : ''}`}
						commandLabel="Run on remote host"
					/>
				</div>

				<div class="flex flex-col gap-1.5">
					<label for="computer-label" class="text-xs font-medium text-ink-muted">Name</label>
					<input
						id="computer-label"
						{@attach focusOnMount}
						type="text"
						bind:value={label}
						placeholder="ai-server"
						class="h-8 rounded border border-border-strong bg-canvas px-2.5 text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
					/>
				</div>

				<div class="flex flex-col gap-1.5">
					<label for="computer-target" class="text-xs font-medium text-ink-muted">
						{mode === 'ssh' ? 'SSH host' : 'Tailcat address'}
					</label>
					<input
						id="computer-target"
						type="text"
						bind:value={target}
						placeholder={mode === 'ssh' ? 'user@host' : 'tc...'}
						class="h-8 rounded border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
					/>
				</div>

				<div class="flex flex-col gap-1.5">
					<div class="flex items-center gap-1.5">
						<label for="computer-remote-port" class="text-xs font-medium text-ink-muted">
							Remote port
						</label>
						<InfoPopover
							title="Remote Lattice port"
							items={[
								`Leave empty for the default port (${defaultRemotePort}).`,
								'Pass --port if the remote host listens on a custom port.'
							]}
						/>
					</div>
					<input
						id="computer-remote-port"
						type="number"
						min="1"
						max="65535"
						bind:value={remotePortInput}
						placeholder={String(defaultRemotePort)}
						data-computer-remote-port
						class="h-8 rounded border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
					/>
				</div>

				{#if mode === 'tailcat'}
					<DerpConnectionSection
						bind:enabled={customDerp}
						bind:derpServer
						bind:draftEndpoint={derpDraftEndpoint}
						bind:draftName={derpDraftName}
						bind:draftAuthKey={derpDraftAuthKey}
						bind:draftAuthHeader={derpDraftAuthHeader}
						bind:draftDerpPath={derpDraftDerpPath}
						bind:draftCaPem={derpDraftCaPem}
						bind:draftCertPin={derpDraftCertPin}
						bind:draftClientCertPem={derpDraftClientCertPem}
						bind:draftClientKeyPem={derpDraftClientKeyPem}
						bind:draftRegionId={derpDraftRegionId}
						bind:draftAllowPrivateIp={derpDraftAllowPrivate}
						prefillEndpoint={derpPrefill}
						disabled={busy}
					/>
				{/if}

				<MtlsConnectionSection
					bind:enabled={mtlsEnabled}
					bind:requireMtls={mtlsRequired}
					bind:mtlsPort
					bind:serverName={mtlsServerName}
					bind:fingerprint={mtlsFingerprint}
					bind:caPem={mtlsCaPem}
					bind:certPem={mtlsCertPem}
					bind:keyPem={mtlsKeyPem}
					machineId={null}
					isLocal={false}
					disabled={busy}
				/>

				{#if conflictMessage}
					<p
						class="rounded border border-status-warn/35 bg-status-warn/10 px-2.5 py-2 text-[11px] leading-relaxed text-status-warn"
						role="alert"
					>
						{conflictMessage}
					</p>
				{/if}

				<div class="flex items-center justify-end gap-2 pt-1">
					<button
						type="button"
						onclick={close}
						class="h-8 rounded border border-border-subtle px-3 text-xs text-ink-muted hover:bg-hover hover:text-ink"
					>
						Cancel
					</button>
					<button
						type="submit"
						disabled={!target.trim() || !portValid || busy || Boolean(conflict)}
						class="h-8 rounded border border-border-strong bg-elevated px-3.5 text-xs font-medium text-ink hover:bg-hover disabled:cursor-not-allowed disabled:opacity-40"
					>
						{mode === 'ssh' ? 'Connect with SSH' : 'Connect with Tailcat'}
					</button>
				</div>
			</form>
		</div>
	</div>
{/if}
