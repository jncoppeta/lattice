<script lang="ts">
	import { Check, Eye, EyeOff, Globe, KeyRound, Plus, Trash2, Upload, X } from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import InfoPopover from '$lib/components/InfoPopover.svelte';

	const MAX_PEM_BYTES = 64 * 1024;

	interface Props {
		/** Whether a self-hosted DERP server is toggled ON (strict fail-shut, no public fallback). */
		enabled?: boolean;
		/** Selected saved self-hosted DERP server ID. */
		derpServer?: string;
		/** Optional auto-detected DERP URL pre-filled from a pasted tc... address. */
		prefillEndpoint?: string;
		/** Optional bindable draft fields so clicking Connect can auto-save unsaved DERP entries in 1 click. */
		draftEndpoint?: string;
		draftName?: string;
		draftAuthKey?: string;
		draftAuthHeader?: string;
		draftDerpPath?: string;
		draftCaPem?: string;
		draftCertPin?: string;
		draftClientCertPem?: string;
		draftClientKeyPem?: string;
		draftRegionId?: string;
		draftAllowPrivateIp?: boolean;
		disabled?: boolean;
		onToggle?: (next: boolean) => void | Promise<void>;
	}

	let {
		enabled = $bindable(false),
		derpServer = $bindable(''),
		prefillEndpoint = '',
		draftEndpoint = $bindable(''),
		draftName = $bindable(''),
		draftAuthKey = $bindable(''),
		draftAuthHeader = $bindable(''),
		draftDerpPath = $bindable(''),
		draftCaPem = $bindable(''),
		draftCertPin = $bindable(''),
		draftClientCertPem = $bindable(''),
		draftClientKeyPem = $bindable(''),
		draftRegionId = $bindable('901'),
		draftAllowPrivateIp = $bindable(false),
		disabled = false,
		onToggle
	}: Props = $props();

	let showAddServer = $state(false);
	let savingServer = $state(false);
	let testingServer = $state(false);
	let testResult = $state<{ ok: boolean; message: string } | null>(null);
	let serverError = $state('');
	let showAuthKey = $state(false);

	let newCaFileName = $state('');
	let newClientCertFileName = $state('');
	let newClientKeyFileName = $state('');
	let showAdvanced = $state(false);

	let servers = $derived(lattice.derpConfig?.servers ?? []);
	let selectedServerObj = $derived(
		servers.find((s) => s.id === derpServer || s.name === derpServer) ?? null
	);

	$effect(() => {
		if (enabled && !lattice.derpConfig) {
			void lattice.loadDerpConfig();
		}
	});

	// Clear test badge when switching selected server
	$effect(() => {
		void derpServer;
		testResult = null;
	});

	// Auto-select first saved server when toggled ON and none selected yet,
	// or auto-open the inline form pre-filled when a self-hosted DERP URL was detected from a pasted tc... address.
	$effect(() => {
		if (!enabled) return;
		if (prefillEndpoint && !derpServer) {
			draftEndpoint = prefillEndpoint;
			showAddServer = true;
			return;
		}
		if (servers.length > 0 && !selectedServerObj) {
			derpServer = lattice.derpConfig?.active_server || servers[0].id;
		}
		if (servers.length === 0 && !showAddServer) {
			showAddServer = true;
		}
	});

	/**
	 * Parse a single user-friendly DERP endpoint string:
	 * - `https://derp.omni-project.com/derpmap.json` -> derp_map_url
	 * - `https://derp.omni-project.com/r/secret/derp` -> hostname + derp_path
	 * - `https://derp.omni-project.com:8443` or `derp.omni-project.com` -> hostname + port
	 */
	function parseDerpEndpointInput(raw: string): {
		hostname?: string;
		derp_map_url?: string;
		derp_path?: string;
		derp_port: number;
		defaultName: string;
	} | null {
		const trimmed = raw.trim();
		if (!trimmed) return null;
		const withScheme = /^https?:\/\//i.test(trimmed) ? trimmed : `https://${trimmed}`;
		try {
			const u = new URL(withScheme);
			const host = u.hostname.replace(/^\[|\]$/g, '');
			if (!host) return null;
			const port = u.port ? Number(u.port) : 443;
			if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
			const hasMapPath = u.pathname && u.pathname !== '/' && u.pathname.endsWith('.json');
			if (hasMapPath) {
				if (u.protocol !== 'https:') return null;
				return {
					derp_map_url: u.toString(),
					derp_port: port,
					defaultName: host
				};
			}
			const customPath = u.pathname && u.pathname !== '/' ? u.pathname : undefined;
			return {
				hostname: host,
				derp_path: customPath,
				derp_port: port,
				defaultName: host
			};
		} catch {
			return null;
		}
	}

	async function handleToggle() {
		if (disabled) return;
		const next = !enabled;
		enabled = next;
		serverError = '';
		testResult = null;
		if (next) {
			if (!lattice.derpConfig) {
				await lattice.loadDerpConfig();
			}
			const list = lattice.derpConfig?.servers ?? [];
			if (list.length > 0 && !derpServer) {
				derpServer = lattice.derpConfig?.active_server || list[0].id;
			} else if (list.length === 0) {
				showAddServer = true;
			}
		} else {
			showAddServer = false;
		}
		if (onToggle) await onToggle(next);
	}

	async function handlePemFile(event: Event, kind: 'ca' | 'client_cert' | 'client_key') {
		const input = event.currentTarget as HTMLInputElement;
		const file = input.files?.[0];
		if (!file) return;
		serverError = '';
		if (file.size > MAX_PEM_BYTES) {
			serverError = `${file.name} exceeds 64 KiB PEM limit`;
			input.value = '';
			return;
		}
		try {
			const text = (await file.text()).trim();
			if (kind === 'client_key') {
				if (!text.includes('-----BEGIN ') || !text.includes('PRIVATE KEY-----')) {
					serverError = `${file.name} must be a PEM private key`;
					input.value = '';
					return;
				}
				draftClientKeyPem = text;
				newClientKeyFileName = file.name;
			} else {
				if (!text.includes('-----BEGIN CERTIFICATE-----')) {
					serverError = `${file.name} must be an X.509 PEM certificate`;
					input.value = '';
					return;
				}
				if (kind === 'ca') {
					draftCaPem = text;
					newCaFileName = file.name;
				} else {
					draftClientCertPem = text;
					newClientCertFileName = file.name;
				}
			}
		} catch {
			serverError = `Could not read ${file.name}`;
		} finally {
			input.value = '';
		}
	}

	async function handleTestSelectedServer() {
		if (!selectedServerObj || testingServer || disabled) return;
		serverError = '';
		testResult = null;
		testingServer = true;
		try {
			const res = await lattice.testPrivateDerpServer({ id: selectedServerObj.id });
			if (res.ok) {
				const authSuffix = res.authenticated ? ' · key verified' : '';
				const via = res.transport === 'websocket' ? ' (WS)' : '';
				testResult = {
					ok: true,
					message: `Connected · ${res.latency_ms ?? 1}ms${via}${authSuffix}`
				};
			} else {
				testResult = {
					ok: false,
					message: res.error || 'DERP connection test failed'
				};
			}
		} catch (err) {
			testResult = {
				ok: false,
				message: err instanceof Error ? err.message : 'DERP connection test failed'
			};
		} finally {
			testingServer = false;
		}
	}

	async function handleTestDraftServer() {
		if (testingServer || disabled) return;
		serverError = '';
		testResult = null;
		const parsed = parseDerpEndpointInput(draftEndpoint);
		if (!parsed) {
			serverError = 'Enter a valid DERP URL or host[:port] (e.g. https://derp.omni-project.com).';
			return;
		}
		testingServer = true;
		try {
			const res = await lattice.testPrivateDerpServer({
				hostname: parsed.hostname,
				derp_map_url: parsed.derp_map_url,
				derp_port: parsed.derp_port,
				derp_path: draftDerpPath.trim() || parsed.derp_path || undefined,
				auth_key: draftAuthKey.trim() || undefined,
				auth_header: draftAuthHeader.trim() || undefined,
				cert_sha256: draftCertPin.trim() || undefined,
				ca_pem: draftCaPem.trim() || undefined,
				client_cert_pem: draftClientCertPem.trim() || undefined,
				client_key_pem: draftClientKeyPem.trim() || undefined
			});
			if (res.ok) {
				const authSuffix = res.authenticated ? ' · key verified' : '';
				const via = res.transport === 'websocket' ? ' (WS)' : '';
				testResult = {
					ok: true,
					message: `Connected · ${res.latency_ms ?? 1}ms${via}${authSuffix}`
				};
			} else {
				testResult = {
					ok: false,
					message: res.error || 'DERP connection test failed'
				};
			}
		} catch (err) {
			testResult = {
				ok: false,
				message: err instanceof Error ? err.message : 'DERP connection test failed'
			};
		} finally {
			testingServer = false;
		}
	}

	async function handleSaveServer() {
		if (savingServer || disabled) return;
		serverError = '';
		testResult = null;
		const parsed = parseDerpEndpointInput(draftEndpoint);
		if (!parsed) {
			serverError = 'Enter a valid DERP URL or host[:port] (e.g. https://derp.omni-project.com).';
			return;
		}
		const name = draftName.trim() || parsed.defaultName;
		savingServer = true;
		try {
			const updated = await lattice.upsertPrivateDerpServer({
				name,
				hostname: parsed.hostname,
				derp_map_url: parsed.derp_map_url,
				derp_port: parsed.derp_port,
				derp_path: draftDerpPath.trim() || parsed.derp_path || undefined,
				auth_key: draftAuthKey.trim() || undefined,
				auth_header: draftAuthHeader.trim() || undefined,
				region_id: Number(draftRegionId) || 901,
				cert_sha256: draftCertPin.trim() || undefined,
				ca_pem: draftCaPem.trim() || undefined,
				client_cert_pem: draftClientCertPem.trim() || undefined,
				client_key_pem: draftClientKeyPem.trim() || undefined,
				allow_private_ip: draftAllowPrivateIp
			});
			const saved =
				updated.servers.find((s) => s.name === name) ??
				updated.servers[updated.servers.length - 1];
			if (saved) {
				derpServer = saved.id;
			}
			draftName = '';
			draftEndpoint = '';
			draftAuthKey = '';
			draftAuthHeader = '';
			draftDerpPath = '';
			draftRegionId = '901';
			draftCertPin = '';
			draftCaPem = '';
			draftClientCertPem = '';
			draftClientKeyPem = '';
			newCaFileName = '';
			newClientCertFileName = '';
			newClientKeyFileName = '';
			draftAllowPrivateIp = false;
			showAuthKey = false;
			showAdvanced = false;
			showAddServer = false;
			lattice.showToast(`Saved DERP server "${name}"`);
		} catch (err) {
			serverError = err instanceof Error ? err.message : 'Could not save DERP server';
		} finally {
			savingServer = false;
		}
	}

	async function handleRemoveSelectedServer() {
		if (!selectedServerObj || savingServer || disabled) return;
		serverError = '';
		testResult = null;
		savingServer = true;
		try {
			const removedName = selectedServerObj.name;
			const updated = await lattice.deletePrivateDerpServer(selectedServerObj.id);
			derpServer = updated.servers[0]?.id ?? '';
			if (updated.servers.length === 0) showAddServer = true;
			lattice.showToast(`Removed DERP server "${removedName}"`);
		} catch (err) {
			serverError = err instanceof Error ? err.message : 'Could not remove DERP server';
		} finally {
			savingServer = false;
		}
	}
</script>

<div
	class="flex flex-col gap-2.5 rounded-lg border border-border-subtle bg-panel px-3 py-2.5 text-xs"
	data-derp-connection-section
>
	<!-- Header row matching MtlsConnectionSection -->
	<div class="flex items-center justify-between gap-3">
		<div class="flex min-w-0 items-center gap-2">
			<Globe class="h-3.5 w-3.5 shrink-0 text-ink-muted" />
			<div class="min-w-0">
				<div class="flex items-center gap-1.5">
					<span class="font-medium text-ink">Custom DERP server</span>
					<InfoPopover
						title="Self-hosted DERP relay"
						items={[
							'Off: uses Tailscale public DERP relays by default.',
							'On: routes this computer strictly through your self-hosted DERP server (fail-shut, no public fallback).',
							'Access keys are write-only, stored locally, and never sent to public relays or embedded in tc… addresses.'
						]}
						command="lattice up secure --self-hosted https://derp.omni-project.com --derp-key <key>"
						commandLabel="Single-command CLI host"
					/>
				</div>
				<div class="truncate text-[11px] text-ink-dim">
					{#if !enabled}
						Public Tailscale relays
					{:else if selectedServerObj}
						Strict private · {selectedServerObj.name} ({selectedServerObj.hostname || selectedServerObj.derp_map_url}{selectedServerObj.derp_port && selectedServerObj.derp_port !== 443 ? `:${selectedServerObj.derp_port}` : ''}){selectedServerObj.has_auth_key ? ' · Key auth' : ''}{selectedServerObj.has_client_mtls ? ' · mTLS' : ''}
					{:else}
						Select or add a self-hosted DERP server
					{/if}
				</div>
			</div>
		</div>

		<button
			type="button"
			role="switch"
			aria-label="Use custom DERP server"
			aria-checked={enabled}
			data-derp-toggle
			onclick={handleToggle}
			{disabled}
			class="relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors {enabled
				? 'border-ink bg-ink'
				: 'border-border-strong bg-canvas'} disabled:cursor-not-allowed disabled:opacity-50"
		>
			<span
				class="inline-block h-3.5 w-3.5 rounded-full transition-transform {enabled
					? 'translate-x-4 bg-canvas'
					: 'translate-x-0.5 bg-ink-dim'}"
			></span>
		</button>
	</div>

	{#if enabled}
		<div class="flex flex-col gap-2 border-t border-border-subtle pt-2.5" data-derp-config-panel>
			<!-- Saved server selector -->
			{#if servers.length > 0}
				<div class="flex flex-wrap items-center gap-1.5">
					<select
						aria-label="Self-hosted DERP server"
						bind:value={derpServer}
						{disabled}
						data-derp-server-select
						class="h-7 min-w-0 flex-1 rounded-md border border-border-strong bg-canvas px-2 font-mono text-[11px] text-ink focus:outline-none"
					>
						{#each servers as srv (srv.id)}
							<option value={srv.id}>
								{srv.name} — {srv.hostname || srv.derp_map_url}{srv.derp_port && srv.derp_port !== 443 ? `:${srv.derp_port}` : ''}{srv.has_auth_key ? ' [key]' : ''}
							</option>
						{/each}
					</select>

					{#if selectedServerObj}
						<button
							type="button"
							onclick={handleTestSelectedServer}
							disabled={disabled || testingServer || savingServer}
							data-derp-test-btn
							class="inline-flex h-7 shrink-0 items-center gap-1 rounded-md border border-border-strong bg-elevated px-2 text-[11px] font-medium text-ink hover:bg-hover disabled:opacity-50"
						>
							{testingServer ? 'Testing…' : 'Test'}
						</button>
					{/if}

					<button
						type="button"
						onclick={() => {
							showAddServer = !showAddServer;
							serverError = '';
							testResult = null;
						}}
						{disabled}
						data-derp-add-server-toggle
						class="inline-flex h-7 shrink-0 items-center gap-1 rounded-md border border-border-strong bg-elevated px-2 text-[11px] font-medium text-ink hover:bg-hover disabled:opacity-50"
					>
						<Plus class="h-3 w-3" />
						<span>{showAddServer ? 'Close' : 'New'}</span>
					</button>

					{#if selectedServerObj}
						<button
							type="button"
							onclick={handleRemoveSelectedServer}
							disabled={disabled || savingServer}
							aria-label="Remove selected DERP server"
							title="Remove saved DERP server"
							data-derp-remove-server
							class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md border border-border-subtle text-ink-dim hover:border-border-strong hover:bg-hover hover:text-status-err disabled:opacity-40"
						>
							<Trash2 class="h-3.5 w-3.5" />
						</button>
					{/if}
				</div>
			{/if}

			<!-- Inline Add Self-Hosted DERP Server form (single URL + optional write-only access key) -->
			{#if showAddServer}
				<div
					class="flex flex-col gap-2 rounded-md border border-border-subtle bg-canvas/90 p-2.5"
					data-derp-add-form
				>
					<div class="flex items-center justify-between">
						<span class="text-[11px] font-medium text-ink">Add self-hosted DERP server</span>
						{#if servers.length > 0}
							<button
								type="button"
								onclick={() => (showAddServer = false)}
								aria-label="Cancel adding DERP server"
								class="rounded p-0.5 text-ink-dim hover:text-ink"
							>
								<X class="h-3.5 w-3.5" />
							</button>
						{/if}
					</div>

					<div class="grid grid-cols-1 gap-1.5 sm:grid-cols-5">
						<input
							type="text"
							bind:value={draftName}
							placeholder="Name (optional)"
							data-derp-new-name
							class="h-7 rounded border border-border-strong bg-panel px-2 text-[11px] text-ink placeholder:text-ink-dim focus:outline-none sm:col-span-2"
						/>
						<input
							type="text"
							bind:value={draftEndpoint}
							placeholder="https://derp.omni-project.com"
							data-derp-new-host
							class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-[11px] text-ink placeholder:text-ink-dim focus:outline-none sm:col-span-3"
						/>
					</div>

					<div class="relative flex items-center">
						<KeyRound class="pointer-events-none absolute left-2 h-3 w-3 text-ink-dim" />
						<input
							type={showAuthKey ? 'text' : 'password'}
							autocomplete="off"
							bind:value={draftAuthKey}
							placeholder="Access key (optional — sent as Bearer token)"
							data-derp-new-auth-key
							class="h-7 w-full rounded border border-border-strong bg-panel pl-7 pr-8 font-mono text-[11px] text-ink placeholder:text-ink-dim focus:outline-none"
						/>
						<button
							type="button"
							onclick={() => (showAuthKey = !showAuthKey)}
							aria-label={showAuthKey ? 'Hide access key' : 'Show access key'}
							class="absolute right-1.5 rounded p-0.5 text-ink-dim hover:text-ink"
						>
							{#if showAuthKey}
								<EyeOff class="h-3.5 w-3.5" />
							{:else}
								<Eye class="h-3.5 w-3.5" />
							{/if}
						</button>
					</div>

					<div class="flex items-center justify-between gap-2">
						<button
							type="button"
							onclick={() => (showAdvanced = !showAdvanced)}
							data-derp-advanced-toggle
							class="text-[10.5px] text-ink-dim underline hover:text-ink"
						>
							{showAdvanced ? 'Hide TLS / path options' : 'TLS CA, path, or client mTLS (optional)'}
						</button>

						<div class="flex items-center gap-1.5">
							<button
								type="button"
								onclick={handleTestDraftServer}
								disabled={testingServer || savingServer || !draftEndpoint.trim()}
								data-derp-test-draft-btn
								class="inline-flex h-7 items-center gap-1 rounded-md border border-border-strong bg-elevated px-2 text-[11px] font-medium text-ink hover:bg-hover disabled:cursor-not-allowed disabled:opacity-40"
							>
								{testingServer ? 'Testing…' : 'Test'}
							</button>
							<button
								type="button"
								onclick={handleSaveServer}
								disabled={savingServer || !draftEndpoint.trim()}
								data-derp-save-server-btn
								class="inline-flex h-7 items-center gap-1 rounded-md border border-border-strong bg-ink px-2.5 text-[11px] font-medium text-canvas hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-40"
							>
								{savingServer ? 'Saving…' : 'Save server'}
							</button>
						</div>
					</div>

					{#if showAdvanced}
						<div class="flex flex-col gap-1.5 border-t border-border-subtle pt-2">
							<div class="grid grid-cols-1 gap-1.5 sm:grid-cols-6">
								<input
									type="text"
									bind:value={draftDerpPath}
									placeholder="Path (/derp)"
									data-derp-new-path
									class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-[11px] text-ink placeholder:text-ink-dim focus:outline-none sm:col-span-2"
								/>
								<input
									type="text"
									bind:value={draftAuthHeader}
									placeholder="Header (Authorization)"
									data-derp-new-auth-header
									class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-[11px] text-ink placeholder:text-ink-dim focus:outline-none sm:col-span-3"
								/>
								<input
									type="number"
									min="1"
									max="65535"
									bind:value={draftRegionId}
									placeholder="901"
									title="DERP Region ID (default 901)"
									class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-[11px] text-ink placeholder:text-ink-dim focus:outline-none"
								/>
							</div>

							<input
								type="text"
								bind:value={draftCertPin}
								placeholder="SHA-256 cert pin (optional)"
								data-derp-new-cert-pin
								class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-[11px] text-ink placeholder:text-ink-dim focus:outline-none"
							/>

							<div class="flex flex-wrap items-center justify-between gap-2">
								<label class="inline-flex cursor-pointer items-center gap-1.5 rounded border border-border-strong bg-panel px-2 py-1 text-[10.5px] text-ink-muted hover:bg-hover hover:text-ink">
									<Upload class="h-3 w-3" />
									<span>{newCaFileName ? `CA: ${newCaFileName}` : 'Upload CA PEM'}</span>
									<input
										type="file"
										accept=".pem,.crt,.cer"
										onchange={(e) => void handlePemFile(e, 'ca')}
										class="sr-only"
									/>
								</label>
								<div class="flex items-center gap-1.5">
									<label class="inline-flex cursor-pointer items-center gap-1 rounded border border-border-strong bg-panel px-2 py-1 text-[10.5px] text-ink-muted hover:bg-hover hover:text-ink">
										<Upload class="h-3 w-3" />
										<span>{newClientCertFileName ? `Cert: ${newClientCertFileName}` : 'Client cert'}</span>
										<input
											type="file"
											accept=".pem,.crt,.cer"
											onchange={(e) => void handlePemFile(e, 'client_cert')}
											class="sr-only"
										/>
									</label>
									<label class="inline-flex cursor-pointer items-center gap-1 rounded border border-border-strong bg-panel px-2 py-1 text-[10.5px] text-ink-muted hover:bg-hover hover:text-ink">
										<Upload class="h-3 w-3" />
										<span>{newClientKeyFileName ? `Key: ${newClientKeyFileName}` : 'Client key'}</span>
										<input
											type="file"
											accept=".pem,.key"
											onchange={(e) => void handlePemFile(e, 'client_key')}
											class="sr-only"
										/>
									</label>
								</div>
								{#if draftCaPem || draftClientCertPem || draftClientKeyPem}
									<button
										type="button"
										onclick={() => {
											draftCaPem = '';
											draftClientCertPem = '';
											draftClientKeyPem = '';
											newCaFileName = '';
											newClientCertFileName = '';
											newClientKeyFileName = '';
										}}
										class="text-[10.5px] text-ink-dim hover:text-ink"
									>
										Clear PEMs
									</button>
								{/if}
							</div>

							<textarea
								rows="2"
								bind:value={draftCaPem}
								placeholder="Or paste custom CA / self-signed DERP cert PEM (-----BEGIN CERTIFICATE-----)"
								data-derp-new-ca-pem
								class="w-full rounded border border-border-strong bg-panel px-2 py-1 font-mono text-[10px] text-ink placeholder:text-ink-dim focus:outline-none"
							></textarea>

							<label class="flex items-center gap-1.5 text-[11px] text-ink-muted">
								<input type="checkbox" bind:checked={draftAllowPrivateIp} class="rounded" />
								<span>Allow private RFC1918 IP (loopback &amp; cloud metadata stay blocked)</span>
							</label>
						</div>
					{/if}
				</div>
			{/if}

			{#if testResult}
				<p
					class="flex items-center gap-1.5 text-[11px] {testResult.ok
						? 'text-status-ok'
						: 'text-status-err'}"
					role="status"
					data-derp-test-result
				>
					{#if testResult.ok}
						<Check class="h-3.5 w-3.5 shrink-0" />
					{/if}
					<span>{testResult.message}</span>
				</p>
			{/if}

			{#if serverError}
				<p class="text-[11px] text-status-err" role="alert">{serverError}</p>
			{/if}
		</div>
	{/if}
</div>
