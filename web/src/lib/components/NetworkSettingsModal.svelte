<script lang="ts">
	import { Network, X } from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import InfoPopover from '$lib/components/InfoPopover.svelte';
	import {
		DEFAULT_AUTO_REMOVE_OFFLINE_HOURS,
		DEFAULT_LATTICE_PORT,
		isValidOfflineHours,
		isValidPort
	} from '$lib/ports';

	let busy = $state(false);
	let error = $state('');
	let derpBusy = $state(false);
	let derpTesting = $state(false);
	let derpTestResult = $state<{ ok: boolean; message: string } | null>(null);
	let derpError = $state('');
	let showAddDerp = $state(false);
	let newDerpName = $state('');
	let newDerpHost = $state('');
	let newDerpUrl = $state('');
	let newDerpAuthKey = $state('');
	let newDerpPath = $state('');
	let newDerpPort = $state('443');
	let newDerpStunPort = $state('3478');
	let newDerpRegionId = $state('901');
	let newDerpCertPin = $state('');
	let newDerpAllowPrivateIp = $state(false);

	$effect(() => {
		if (lattice.networkSettingsOpen && !lattice.derpConfig) {
			void lattice.loadDerpConfig();
		}
	});

	async function handleDerpModeSelect(mode: 'public' | 'private' | 'hybrid' | 'off') {
		if (derpBusy) return;
		derpError = '';
		derpBusy = true;
		try {
			await lattice.saveDerpSettings({ mode });
			lattice.showToast(`Tailcat DERP relay mode set to ${mode}`);
		} catch (err) {
			derpError = err instanceof Error ? err.message : 'Could not update DERP mode';
		} finally {
			derpBusy = false;
		}
	}

	async function handleSelectPrivateDerp(serverId: string) {
		if (derpBusy) return;
		derpError = '';
		derpBusy = true;
		try {
			await lattice.saveDerpSettings({ active_server: serverId || null });
		} catch (err) {
			derpError = err instanceof Error ? err.message : 'Could not select DERP server';
		} finally {
			derpBusy = false;
		}
	}

	async function handleAddPrivateDerp() {
		if (derpBusy) return;
		derpError = '';
		if (!newDerpName.trim() || (!newDerpHost.trim() && !newDerpUrl.trim())) {
			derpError = 'Enter a name and either a private DERP hostname or https:// map URL.';
			return;
		}
		derpBusy = true;
		try {
			await lattice.upsertPrivateDerpServer({
				name: newDerpName.trim(),
				hostname: newDerpHost.trim() || undefined,
				derp_map_url: newDerpUrl.trim() || undefined,
				auth_key: newDerpAuthKey.trim() || undefined,
				derp_path: newDerpPath.trim() || undefined,
				derp_port: Number(newDerpPort) || 443,
				stun_port: Number(newDerpStunPort) || 3478,
				region_id: Number(newDerpRegionId) || 901,
				cert_sha256: newDerpCertPin.trim() || undefined,
				allow_private_ip: newDerpAllowPrivateIp
			});
			newDerpName = '';
			newDerpHost = '';
			newDerpUrl = '';
			newDerpAuthKey = '';
			newDerpPath = '';
			newDerpCertPin = '';
			newDerpAllowPrivateIp = false;
			derpTestResult = null;
			showAddDerp = false;
			lattice.showToast('Private DERP server saved');
		} catch (err) {
			derpError = err instanceof Error ? err.message : 'Could not save private DERP server';
		} finally {
			derpBusy = false;
		}
	}

	async function handleTestPrivateDerp(id: string) {
		if (derpTesting || derpBusy) return;
		derpError = '';
		derpTestResult = null;
		derpTesting = true;
		try {
			const res = await lattice.testPrivateDerpServer({ id });
			derpTestResult = res.ok
				? { ok: true, message: `Connected · ${res.latency_ms ?? 1}ms${res.authenticated ? ' · key verified' : ''}` }
				: { ok: false, message: res.error || 'DERP test failed' };
		} catch (err) {
			derpTestResult = { ok: false, message: err instanceof Error ? err.message : 'DERP test failed' };
		} finally {
			derpTesting = false;
		}
	}

	async function handleDeletePrivateDerp(id: string) {
		if (derpBusy) return;
		derpError = '';
		derpBusy = true;
		try {
			await lattice.deletePrivateDerpServer(id);
			lattice.showToast('Private DERP server removed');
		} catch (err) {
			derpError = err instanceof Error ? err.message : 'Could not remove private DERP server';
		} finally {
			derpBusy = false;
		}
	}

	let settings = $derived(lattice.networkSettings);
	// Writable deriveds: reset to the saved values whenever settings (re)load.
	let listenInput = $derived(settings ? String(settings.listen_port) : '');
	let remoteInput = $derived(settings ? String(settings.default_remote_port) : '');
	let autoRemoveEnabled = $derived(settings ? settings.auto_remove_offline_enabled !== false : true);
	let autoRemoveHoursInput = $derived(
		settings ? String(settings.auto_remove_offline_hours ?? DEFAULT_AUTO_REMOVE_OFFLINE_HOURS) : '96'
	);

	let listenValid = $derived(isValidPort(listenInput.trim()));
	let remoteValid = $derived(isValidPort(remoteInput.trim()));
	let hoursValid = $derived(!autoRemoveEnabled || isValidOfflineHours(autoRemoveHoursInput.trim()));
	let listenPort = $derived(listenValid ? Number(listenInput.trim()) : null);
	let remotePort = $derived(remoteValid ? Number(remoteInput.trim()) : null);
	let autoRemoveHours = $derived(isValidOfflineHours(autoRemoveHoursInput.trim()) ? Math.round(Number(autoRemoveHoursInput.trim())) : null);

	function close() {
		lattice.networkSettingsOpen = false;
		error = '';
	}

	async function handleSubmit(e: Event) {
		e.preventDefault();
		if (!listenValid || !remoteValid || !hoursValid || busy) return;
		busy = true;
		error = '';
		try {
			await lattice.saveNetworkSettings({
				listen_port: listenPort ?? undefined,
				default_remote_port: remotePort ?? undefined,
				auto_remove_offline_enabled: autoRemoveEnabled,
				auto_remove_offline_hours: autoRemoveHours ?? undefined
			});
			lattice.showToast('Network settings saved');
		} catch (err) {
			error = err instanceof Error ? err.message : 'could not save network settings';
		} finally {
			busy = false;
		}
	}
</script>

{#if lattice.networkSettingsOpen}
	<div
		class="fixed inset-0 z-50 flex items-center justify-center px-4"
		role="dialog"
		aria-modal="true"
		aria-label="Network and ports"
		data-network-settings-modal
	>
		<button
			type="button"
			tabindex="-1"
			onclick={close}
			aria-label="Close modal"
			class="fixed inset-0 bg-black/70"
		></button>
		<div class="relative z-10 w-full max-w-md rounded-lg border border-border-strong bg-panel shadow-2xl">
			<div class="flex items-center justify-between border-b border-border-subtle px-4 py-3">
				<div class="flex items-center gap-2">
					<Network class="h-4 w-4 text-ink-muted" />
					<h2 class="text-sm font-medium text-ink">Network &amp; ports</h2>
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

			{#if !settings}
				<p class="p-4 text-xs text-ink-muted">Loading…</p>
			{:else}
				<form onsubmit={handleSubmit} class="flex flex-col gap-4 p-4">
					<div class="flex flex-col gap-1.5">
						<div class="flex items-center gap-1.5">
							<label for="net-listen-port" class="text-xs font-medium text-ink-muted">
								Web UI listening port
							</label>
							<InfoPopover
								title="Listening port"
								items={[
									`Active port: ${settings.active_port} (default ${DEFAULT_LATTICE_PORT}).`,
									settings.env_override
										? 'Locked by the PORT environment variable.'
										: 'Requires a Web UI server restart to take effect.'
								]}
								command={!settings.env_override && listenPort !== null && listenPort !== DEFAULT_LATTICE_PORT
									? `LATTICE_WEB_PORT=${listenPort}`
									: ''}
								commandLabel="CLI override"
							/>
						</div>
						<input
							id="net-listen-port"
							type="number"
							min="1"
							max="65535"
							bind:value={listenInput}
							disabled={settings.env_override}
							data-net-listen-port
							class="h-8 rounded border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink focus:border-ink-muted focus:outline-none disabled:opacity-60"
						/>
						{#if settings.env_override}
							<span class="text-[11px] text-ink-dim">Set via <code class="font-mono">PORT</code> env var.</span>
						{/if}
					</div>

					<div class="flex flex-col gap-1.5">
						<div class="flex items-center gap-1.5">
							<label for="net-remote-port" class="text-xs font-medium text-ink-muted">
								Default remote port
							</label>
							<InfoPopover
								title="Default remote port"
								items={[
									`Used when adding new remote machines (default ${DEFAULT_LATTICE_PORT}).`,
									'Can be overridden per machine when adding a connection.'
								]}
								command={remotePort !== null && remotePort !== DEFAULT_LATTICE_PORT ? `lattice tailcat serve --port ${remotePort}` : ''}
								commandLabel="Remote host command"
							/>
						</div>
						<input
							id="net-remote-port"
							type="number"
							min="1"
							max="65535"
							bind:value={remoteInput}
							data-net-remote-port
							class="h-8 rounded border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink focus:border-ink-muted focus:outline-none"
						/>
					</div>

					<div class="flex flex-col gap-2 border-t border-border-subtle pt-3">
						<div class="flex items-center justify-between gap-3">
							<div class="flex min-w-0 items-center gap-1.5">
								<span class="text-xs font-medium text-ink-muted">Auto-remove offline computers</span>
								<InfoPopover
									title="Auto-remove offline computers"
									items={[
										'Untracks disconnected machines after the timeout (default 96h).',
										'Pin laptops in Details to keep them permanently.'
									]}
								/>
							</div>
							<button
								type="button"
								role="switch"
								aria-label="Auto-remove offline computers"
								aria-checked={autoRemoveEnabled}
								data-net-auto-remove-toggle
								onclick={() => (autoRemoveEnabled = !autoRemoveEnabled)}
								class="relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors {autoRemoveEnabled
									? 'border-ink bg-ink'
									: 'border-border-strong bg-canvas'}"
							>
								<span
									class="inline-block h-3.5 w-3.5 rounded-full transition-transform {autoRemoveEnabled
										? 'translate-x-4 bg-canvas'
										: 'translate-x-0.5 bg-ink-dim'}"
								></span>
							</button>
						</div>
						{#if autoRemoveEnabled}
							<div class="flex flex-wrap items-center justify-between gap-2">
								<div class="flex items-center gap-2">
									<label for="net-offline-hours" class="text-[11px] text-ink-dim">After</label>
									<input
										id="net-offline-hours"
										type="number"
										min="1"
										max="8760"
										bind:value={autoRemoveHoursInput}
										data-net-auto-remove-hours
										class="h-7 w-20 rounded border border-border-strong bg-canvas px-2 font-mono text-xs text-ink focus:border-ink-muted focus:outline-none"
									/>
									<span class="text-[11px] text-ink-dim">hours</span>
								</div>
								<div class="flex items-center gap-1">
									{#each [{ label: '24h', h: '24' }, { label: '96h', h: '96' }, { label: '7d', h: '168' }, { label: '30d', h: '720' }] as preset (preset.h)}
										<button
											type="button"
											onclick={() => (autoRemoveHoursInput = preset.h)}
											class="rounded border px-1.5 py-0.5 font-mono text-[10px] transition-colors {autoRemoveHoursInput === preset.h
												? 'border-ink bg-ink text-canvas'
												: 'border-border-subtle bg-canvas text-ink-muted hover:text-ink'}"
										>
											{preset.label}
										</button>
									{/each}
								</div>
							</div>
						{/if}
					</div>

					<!-- Tailcat DERP Relay Mode (Public / Private / Hybrid / Direct-Only) -->
					<div class="flex flex-col gap-2.5 border-t border-border-subtle pt-3" data-tailcat-derp-section>
						<div class="flex items-center justify-between gap-2">
							<div class="flex items-center gap-1.5">
								<span class="text-xs font-medium text-ink-muted">Tailcat DERP relay</span>
								<InfoPopover
									title="Tailcat DERP relay policy"
									items={[
										'Public: uses Tailscale public DERP relays (tailcat.dev).',
										'Private: forbids public relays and uses only your configured private DERP server.',
										'Hybrid: prefers your private DERP with public fallback.',
										'Direct Only: disables DERP relays completely.'
									]}
									command="lattice tailcat derp mode private"
									commandLabel="CLI equivalent"
								/>
							</div>
							<button
								type="button"
								onclick={() => (showAddDerp = !showAddDerp)}
								data-derp-add-toggle
								class="rounded border border-border-subtle bg-canvas px-2 py-0.5 text-[10.5px] text-ink-muted hover:bg-hover hover:text-ink"
							>
								{showAddDerp ? 'Cancel' : '+ Private DERP'}
							</button>
						</div>

						<div class="grid grid-cols-4 gap-1">
							{#each [{ id: 'public', label: 'Public' }, { id: 'private', label: 'Private' }, { id: 'hybrid', label: 'Hybrid' }, { id: 'off', label: 'Direct only' }] as opt (opt.id)}
								<button
									type="button"
									disabled={derpBusy}
									data-derp-mode-btn={opt.id}
									onclick={() => void handleDerpModeSelect(opt.id as 'public' | 'private' | 'hybrid' | 'off')}
									class="h-7 rounded border px-1.5 text-[11px] transition-colors {(lattice.derpConfig?.mode ?? 'public') === opt.id
										? 'border-border-strong bg-elevated font-medium text-ink'
										: 'border-border-subtle bg-canvas text-ink-muted hover:text-ink'}"
								>
									{opt.label}
								</button>
							{/each}
						</div>

						{#if lattice.derpConfig && (lattice.derpConfig.servers.length > 0 || lattice.derpConfig.mode === 'private' || lattice.derpConfig.mode === 'hybrid')}
							<div class="flex flex-col gap-1.5">
								{#if lattice.derpConfig.servers.length > 0}
									<div class="flex items-center gap-1.5">
										<select
											aria-label="Private DERP server"
											data-derp-server-select
											value={lattice.derpConfig.active_server ?? ''}
											onchange={(e) => void handleSelectPrivateDerp((e.currentTarget as HTMLSelectElement).value)}
											class="h-7 flex-1 rounded border border-border-strong bg-canvas px-2 text-xs text-ink focus:border-ink-muted focus:outline-none"
										>
											{#each lattice.derpConfig.servers as srv (srv.id)}
												<option value={srv.id}>
													{srv.name} ({srv.hostname || srv.derp_map_url}){srv.has_auth_key ? ' [key]' : ''}
												</option>
											{/each}
										</select>
										{#if lattice.derpConfig.active_server}
											<button
												type="button"
												disabled={derpBusy || derpTesting}
												onclick={() => void handleTestPrivateDerp(lattice.derpConfig!.active_server!)}
												class="h-7 rounded border border-border-strong bg-elevated px-2 text-[10.5px] text-ink hover:bg-hover disabled:opacity-50"
											>
												{derpTesting ? 'Testing…' : 'Test'}
											</button>
											<button
												type="button"
												disabled={derpBusy}
												onclick={() => void handleDeletePrivateDerp(lattice.derpConfig!.active_server!)}
												class="h-7 rounded border border-border-subtle px-2 text-[10.5px] text-status-err hover:bg-hover"
											>
												Remove
											</button>
										{/if}
									</div>
								{:else}
									<p class="text-[11px] text-status-warn">
										No private DERP servers configured yet. Click "+ Private DERP" to add one.
									</p>
								{/if}
							</div>
						{/if}

						{#if showAddDerp}
							<div class="flex flex-col gap-2 rounded border border-border-subtle bg-canvas p-2.5 text-[11px]">
								<input
									type="text"
									bind:value={newDerpName}
									placeholder="Name (e.g. corp-derp-us)"
									data-derp-new-name
									class="h-7 rounded border border-border-strong bg-panel px-2 text-xs text-ink placeholder:text-ink-dim"
								/>
								<input
									type="text"
									bind:value={newDerpHost}
									placeholder="DERP Hostname (e.g. derp.omni-project.com)"
									data-derp-new-host
									class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-xs text-ink placeholder:text-ink-dim"
								/>
								<input
									type="password"
									autocomplete="off"
									bind:value={newDerpAuthKey}
									placeholder="Access key (optional, sent as Bearer token)"
									data-derp-new-auth-key
									class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-xs text-ink placeholder:text-ink-dim"
								/>
								<input
									type="text"
									bind:value={newDerpPath}
									placeholder="Optional DERP path (default /derp)"
									class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-xs text-ink placeholder:text-ink-dim"
								/>
								<input
									type="url"
									bind:value={newDerpUrl}
									placeholder="Or custom https:// DERP map JSON URL (optional)"
									data-derp-new-url
									class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-xs text-ink placeholder:text-ink-dim"
								/>
								<div class="grid grid-cols-3 gap-1.5">
									<input
										type="number"
										bind:value={newDerpPort}
										placeholder="DERP 443"
										class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-xs text-ink"
									/>
									<input
										type="number"
										bind:value={newDerpStunPort}
										placeholder="STUN 3478"
										class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-xs text-ink"
									/>
									<input
										type="number"
										bind:value={newDerpRegionId}
										placeholder="Region 901"
										class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-xs text-ink"
									/>
								</div>
								<input
									type="text"
									bind:value={newDerpCertPin}
									placeholder="Optional TLS cert SHA-256 pin (64 hex)"
									class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-[11px] text-ink placeholder:text-ink-dim"
								/>
								<label class="flex items-center gap-2 text-[11px] text-ink-muted">
									<input type="checkbox" bind:checked={newDerpAllowPrivateIp} />
									<span>Allow corporate RFC1918 IP (loopback &amp; cloud IMDS stay blocked)</span>
								</label>
								<button
									type="button"
									disabled={derpBusy}
									data-derp-save-server-btn
									onclick={() => void handleAddPrivateDerp()}
									class="h-7 rounded border border-border-strong bg-elevated px-2.5 text-xs font-medium text-ink hover:bg-hover disabled:opacity-40"
								>
									Save private DERP server
								</button>
							</div>
						{/if}

						{#if derpTestResult}
							<p
								class="text-[11px] {derpTestResult.ok ? 'text-status-ok' : 'text-status-err'}"
								role="status"
							>
								{derpTestResult.message}
							</p>
						{/if}
						{#if derpError}
							<p class="text-[11px] text-status-err" role="alert">{derpError}</p>
						{/if}
					</div>

					{#if settings.restart_required}
						<p
							class="rounded border border-status-warn/35 bg-status-warn/10 px-2.5 py-2 text-[11px] leading-relaxed text-status-warn"
							role="status"
						>
							Saved. Restart the Lattice Web UI server to start listening on port
							<code class="font-mono">{settings.listen_port}</code>, then open it on that port.
						</p>
					{/if}
					{#if error}
						<p class="text-[11px] text-status-err" role="alert">{error}</p>
					{/if}

					<div class="flex items-center justify-end gap-2 pt-1">
						<button
							type="button"
							onclick={close}
							class="h-8 rounded border border-border-subtle px-3 text-xs text-ink-muted hover:bg-hover hover:text-ink"
						>
							Close
						</button>
						<button
							type="submit"
							disabled={!listenValid || !remoteValid || !hoursValid || busy}
							class="h-8 rounded border border-border-strong bg-elevated px-3 text-xs font-medium text-ink hover:bg-hover disabled:opacity-50"
						>
							{busy ? 'Saving…' : 'Save'}
						</button>
					</div>
				</form>
			{/if}
		</div>
	</div>
{/if}
