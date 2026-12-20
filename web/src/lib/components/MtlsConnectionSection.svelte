<script lang="ts">
	import {
		AlertCircle,
		CheckCircle2,
		FileKey2,
		Loader2,
		Lock,
		ShieldCheck,
		Upload,
		X
	} from 'lucide-svelte';
	import type { MtlsTestResult } from '$lib/types';
	import { lattice } from '$lib/state/lattice.svelte';
	import InfoPopover from '$lib/components/InfoPopover.svelte';

	const MAX_PEM_BYTES = 128 * 1024;

	interface Props {
		enabled?: boolean;
		mtlsPort?: string;
		serverName?: string;
		fingerprint?: string;
		caPem?: string;
		certPem?: string;
		keyPem?: string;
		clearCerts?: boolean;
		hasSavedCustomCerts?: boolean;
		savedCaFingerprint?: string | null;
		savedCertFingerprint?: string | null;
		savedCertSubject?: string | null;
		savedCertNotAfter?: string | null;
		machineId?: string | null;
		isLocal?: boolean;
		required?: boolean;
		disabled?: boolean;
		onToggle?: (next: boolean) => void | Promise<void>;
		onTest?: () => Promise<MtlsTestResult>;
	}

	let {
		enabled = $bindable(false),
		mtlsPort = $bindable(''),
		serverName = $bindable(''),
		fingerprint = $bindable(''),
		caPem = $bindable(''),
		certPem = $bindable(''),
		keyPem = $bindable(''),
		clearCerts = $bindable(false),
		hasSavedCustomCerts = false,
		savedCaFingerprint = null,
		savedCertFingerprint = null,
		savedCertSubject = null,
		savedCertNotAfter = null,
		machineId = null,
		isLocal = false,
		required = false,
		disabled = false,
		onToggle,
		onTest
	}: Props = $props();

	let caFileName = $state('');
	let certFileName = $state('');
	let keyFileName = $state('');
	let fileError = $state('');
	let testing = $state(false);
	let testResult = $state<MtlsTestResult | null>(null);

	let uploadedCount = $derived(
		[caPem, certPem, keyPem].filter((v) => v.trim().length > 0).length
	);
	let partialUpload = $derived(uploadedCount > 0 && uploadedCount < 3);

	function shortFp(fp: string | null | undefined): string {
		if (!fp) return '';
		const clean = fp.replace(/[^0-9a-f]/gi, '');
		if (clean.length <= 16) return clean;
		return `${clean.slice(0, 8)}…${clean.slice(-8)}`;
	}

	async function handleToggleClick() {
		if (disabled) return;
		if (enabled && required) return;
		const next = !enabled;
		enabled = next;
		if (!next) {
			testResult = null;
			fileError = '';
		}
		if (onToggle) {
			await onToggle(next);
		}
	}

	async function handleFileSelect(kind: 'ca' | 'cert' | 'key', event: Event) {
		const input = event.currentTarget as HTMLInputElement;
		const file = input.files?.[0];
		if (!file) return;
		fileError = '';
		if (file.size > MAX_PEM_BYTES) {
			fileError = `${file.name} exceeds 128 KiB PEM limit`;
			input.value = '';
			return;
		}
		try {
			const text = await file.text();
			if (!text.trim() || text.includes('\0')) {
				fileError = `${file.name} is not a valid PEM text file`;
				input.value = '';
				return;
			}
			clearCerts = false;
			testResult = null;
			if (kind === 'ca') {
				caPem = text;
				caFileName = file.name;
			} else if (kind === 'cert') {
				certPem = text;
				certFileName = file.name;
			} else {
				keyPem = text;
				keyFileName = file.name;
			}
		} catch {
			fileError = `Could not read ${file.name}`;
		} finally {
			input.value = '';
		}
	}

	function clearUploadSlot(kind: 'ca' | 'cert' | 'key') {
		fileError = '';
		testResult = null;
		if (kind === 'ca') {
			caPem = '';
			caFileName = '';
		} else if (kind === 'cert') {
			certPem = '';
			certFileName = '';
		} else {
			keyPem = '';
			keyFileName = '';
		}
	}

	async function handleTestMtls() {
		if (testing || disabled) return;
		fileError = '';
		if (partialUpload) {
			testResult = {
				ok: false,
				stage: 'certs',
				certs_valid: false,
				handshake_ok: false,
				bridge_ok: false,
				target: null,
				protocol: null,
				cipher: null,
				key_exchange: null,
				pqc: false,
				latency_ms: null,
				peer_subject: null,
				peer_fingerprint: null,
				peer_not_after: null,
				client_subject: null,
				client_fingerprint: null,
				ca_fingerprint: null,
				using_custom_certs: true,
				error: 'Upload all 3 PEM files (CA certificate, client certificate, and client private key) or clear partial files to test.'
			};
			return;
		}
		testing = true;
		try {
			if (onTest) {
				testResult = await onTest();
			} else {
				const parsedPort = mtlsPort.trim() ? Number(mtlsPort.trim()) : null;
				const validPort =
					parsedPort !== null && Number.isInteger(parsedPort) && parsedPort >= 1 && parsedPort <= 65535
						? parsedPort
						: null;
				testResult = await lattice.testMachineMtls(machineId, {
					port: isLocal ? validPort : machineId ? null : validPort,
					server_name: serverName.trim() || null,
					fingerprint: fingerprint.trim() || null,
					ca_pem: uploadedCount === 3 ? caPem : undefined,
					cert_pem: uploadedCount === 3 ? certPem : undefined,
					key_pem: uploadedCount === 3 ? keyPem : undefined,
					use_host_certs: clearCerts ? true : undefined
				});
			}
		} catch (err) {
			testResult = {
				ok: false,
				stage: 'connect',
				certs_valid: false,
				handshake_ok: false,
				bridge_ok: false,
				target: null,
				protocol: null,
				cipher: null,
				key_exchange: null,
				pqc: false,
				latency_ms: null,
				peer_subject: null,
				peer_fingerprint: null,
				peer_not_after: null,
				client_subject: null,
				client_fingerprint: null,
				ca_fingerprint: null,
				using_custom_certs: false,
				error: err instanceof Error ? err.message : 'mTLS test failed'
			};
		} finally {
			testing = false;
		}
	}
</script>

<div class="flex flex-col gap-2.5 rounded-md border border-border-subtle bg-canvas/80 p-3 text-xs">
	<div class="flex items-center justify-between gap-3">
		<div class="flex min-w-0 items-center gap-2">
			<Lock class="h-3.5 w-3.5 shrink-0 text-ink-muted" />
			<div class="min-w-0">
				<div class="flex items-center gap-1.5 text-xs font-medium text-ink">
					<span>mTLS (TLS 1.3 + PQC)</span>
					<InfoPopover
						title="Mutual TLS (TLS 1.3 + PQC)"
						items={[
							'Requires mutual TLS 1.3 client & server certificates.',
							'Uses post-quantum hybrid key exchange when supported.',
							'Falls back safely to host PKI unless custom PEMs are uploaded.'
						]}
					/>
				</div>
				<div class="text-[10.5px] text-ink-dim">
					{#if required}
						Required by host policy
					{:else if enabled}
						Enabled
					{:else}
						Off
					{/if}
				</div>
			</div>
		</div>
		<button
			type="button"
			role="switch"
			aria-checked={enabled}
			aria-label="Enable mTLS"
			disabled={disabled || (enabled && required)}
			data-mtls-toggle
			onclick={() => void handleToggleClick()}
			class="relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors disabled:cursor-not-allowed disabled:opacity-50 {enabled
				? 'border-ink bg-ink'
				: 'border-border-strong bg-panel'}"
		>
			<span
				class="inline-block h-3.5 w-3.5 rounded-full transition-transform {enabled
					? 'translate-x-4 bg-canvas'
					: 'translate-x-0.5 bg-ink-dim'}"
			></span>
		</button>
	</div>

	{#if enabled}
		<div data-mtls-panel class="flex flex-col gap-2.5 border-t border-border-subtle pt-2.5">
			<!-- Saved certificate status / host PKI fallback notice -->
			{#if hasSavedCustomCerts && !clearCerts}
				<div class="flex items-center justify-between gap-2 rounded border border-border-subtle bg-panel px-2.5 py-1.5 text-[11px]">
					<div class="min-w-0">
						<div class="flex items-center gap-1.5 font-medium text-ink">
							<ShieldCheck class="h-3.5 w-3.5 shrink-0 text-status-ok" />
							<span class="truncate">
								Custom certificates saved{savedCertSubject ? ` (${savedCertSubject})` : ''}
							</span>
						</div>
						<div class="truncate font-mono text-[10px] text-ink-dim">
							{#if savedCertFingerprint}
								cert {shortFp(savedCertFingerprint)}
							{/if}
							{#if savedCaFingerprint}
								· ca {shortFp(savedCaFingerprint)}
							{/if}
							{#if savedCertNotAfter}
								· exp {savedCertNotAfter.slice(0, 10)}
							{/if}
						</div>
					</div>
					<button
						type="button"
						disabled={disabled}
						onclick={() => {
							clearCerts = true;
							testResult = null;
						}}
						class="shrink-0 rounded border border-border-subtle px-2 py-0.5 text-[10.5px] text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-40"
					>
						Clear
					</button>
				</div>
			{:else}
				<div class="flex items-center gap-1.5 text-[10.5px] text-ink-dim">
					<span>
						{#if clearCerts}
							Custom certs will be cleared on save.
						{:else}
							Using host PKI (optional custom PEMs below).
						{/if}
					</span>
					<InfoPopover
						title="Custom PEM certificates"
						items={[
							'Leave empty to use host PKI (~/.config/lattice/tls).',
							'To override, upload all 3 files: CA, client cert, and private key.'
						]}
					/>
				</div>
			{/if}

			<!-- 3 PEM File Uploads -->
			<div class="grid grid-cols-1 gap-1.5">
				<div class="flex items-center justify-between gap-2 rounded border border-border-subtle bg-panel px-2.5 py-1.5">
					<div class="flex min-w-0 items-center gap-1.5">
						<Upload class="h-3 w-3 shrink-0 text-ink-dim" />
						<span class="text-[11px] font-medium text-ink-muted">CA Certificate</span>
						{#if caPem}
							<span class="truncate font-mono text-[10px] text-status-ok">
								{caFileName || 'Loaded'}
							</span>
						{/if}
					</div>
					<div class="flex shrink-0 items-center gap-1">
						{#if caPem}
							<button
								type="button"
								aria-label="Clear CA certificate"
								onclick={() => clearUploadSlot('ca')}
								class="rounded p-0.5 text-ink-dim hover:bg-hover hover:text-ink"
							>
								<X class="h-3 w-3" />
							</button>
						{/if}
						<label class="cursor-pointer rounded border border-border-subtle bg-canvas px-2 py-0.5 text-[10.5px] text-ink-muted hover:bg-hover hover:text-ink">
							<span>{caPem ? 'Replace' : 'Upload .crt/.pem'}</span>
							<input
								type="file"
								accept=".crt,.pem,.cer,.key"
								disabled={disabled}
								data-mtls-upload-ca
								onchange={(e) => void handleFileSelect('ca', e)}
								class="sr-only"
							/>
						</label>
					</div>
				</div>

				<div class="flex items-center justify-between gap-2 rounded border border-border-subtle bg-panel px-2.5 py-1.5">
					<div class="flex min-w-0 items-center gap-1.5">
						<Upload class="h-3 w-3 shrink-0 text-ink-dim" />
						<span class="text-[11px] font-medium text-ink-muted">Client Certificate</span>
						{#if certPem}
							<span class="truncate font-mono text-[10px] text-status-ok">
								{certFileName || 'Loaded'}
							</span>
						{/if}
					</div>
					<div class="flex shrink-0 items-center gap-1">
						{#if certPem}
							<button
								type="button"
								aria-label="Clear client certificate"
								onclick={() => clearUploadSlot('cert')}
								class="rounded p-0.5 text-ink-dim hover:bg-hover hover:text-ink"
							>
								<X class="h-3 w-3" />
							</button>
						{/if}
						<label class="cursor-pointer rounded border border-border-subtle bg-canvas px-2 py-0.5 text-[10.5px] text-ink-muted hover:bg-hover hover:text-ink">
							<span>{certPem ? 'Replace' : 'Upload .crt/.pem'}</span>
							<input
								type="file"
								accept=".crt,.pem,.cer,.key"
								disabled={disabled}
								data-mtls-upload-cert
								onchange={(e) => void handleFileSelect('cert', e)}
								class="sr-only"
							/>
						</label>
					</div>
				</div>

				<div class="flex items-center justify-between gap-2 rounded border border-border-subtle bg-panel px-2.5 py-1.5">
					<div class="flex min-w-0 items-center gap-1.5">
						<FileKey2 class="h-3 w-3 shrink-0 text-ink-dim" />
						<span class="text-[11px] font-medium text-ink-muted">Client Private Key</span>
						<span class="rounded border border-border-subtle bg-canvas px-1 py-0.2 text-[9.5px] text-ink-dim">
							write-only
						</span>
						{#if keyPem}
							<span class="truncate font-mono text-[10px] text-status-ok">
								{keyFileName || 'Loaded'}
							</span>
						{/if}
					</div>
					<div class="flex shrink-0 items-center gap-1">
						{#if keyPem}
							<button
								type="button"
								aria-label="Clear client private key"
								onclick={() => clearUploadSlot('key')}
								class="rounded p-0.5 text-ink-dim hover:bg-hover hover:text-ink"
							>
								<X class="h-3 w-3" />
							</button>
						{/if}
						<label class="cursor-pointer rounded border border-border-subtle bg-canvas px-2 py-0.5 text-[10.5px] text-ink-muted hover:bg-hover hover:text-ink">
							<span>{keyPem ? 'Replace' : 'Upload .key/.pem'}</span>
							<input
								type="file"
								accept=".crt,.pem,.cer,.key"
								disabled={disabled}
								data-mtls-upload-key
								onchange={(e) => void handleFileSelect('key', e)}
								class="sr-only"
							/>
						</label>
					</div>
				</div>
			</div>

			{#if fileError}
				<p class="text-[10.5px] text-status-err" role="alert">{fileError}</p>
			{:else if partialUpload}
				<p class="text-[10.5px] text-status-warn">
					Select all 3 PEM files (CA, client cert, and private key) to use custom certificates.
				</p>
			{/if}

			<!-- Optional mTLS port / SAN / Fingerprint inputs -->
			{#if isLocal}
				<div class="flex items-center justify-between gap-2">
					<label for="mtls-local-port" class="text-[11px] text-ink-muted">mTLS port</label>
					<input
						id="mtls-local-port"
						type="number"
						min="1024"
						max="65535"
						bind:value={mtlsPort}
						disabled={disabled}
						placeholder="3479"
						data-mtls-port-input
						class="h-7 w-28 rounded border border-border-strong bg-panel px-2 font-mono text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
					/>
				</div>
			{:else}
				<div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
					<div class="flex flex-col gap-1">
						<span class="text-[10.5px] text-ink-muted">mTLS port (optional)</span>
						<input
							type="number"
							min="1024"
							max="65535"
							bind:value={mtlsPort}
							disabled={disabled}
							placeholder="3479"
							data-mtls-port-input
							class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
						/>
					</div>
					<div class="flex flex-col gap-1">
						<span class="text-[10.5px] text-ink-muted">Server Name (SAN)</span>
						<input
							type="text"
							bind:value={serverName}
							disabled={disabled}
							placeholder="localhost"
							data-mtls-server-name-input
							class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
						/>
					</div>
				</div>
				<div class="flex flex-col gap-1">
					<span class="text-[10.5px] text-ink-muted">Pinned SHA-256 fingerprint (optional)</span>
					<input
						type="text"
						bind:value={fingerprint}
						disabled={disabled}
						placeholder="64-hex SHA-256 fingerprint"
						data-mtls-fingerprint-input
						class="h-7 rounded border border-border-strong bg-panel px-2 font-mono text-[11px] text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
					/>
				</div>
			{/if}

			<!-- Test mTLS connection button & live diagnostic result -->
			<div class="flex items-center justify-between gap-2 pt-0.5">
				<button
					type="button"
					disabled={testing || disabled}
					data-mtls-test-btn
					onclick={() => void handleTestMtls()}
					class="inline-flex h-7 items-center gap-1.5 rounded border border-border-strong bg-elevated px-2.5 text-[11px] font-medium text-ink hover:bg-hover disabled:cursor-not-allowed disabled:opacity-40"
				>
					{#if testing}
						<Loader2 class="h-3 w-3 animate-spin" />
						<span>Testing mTLS…</span>
					{:else}
						<ShieldCheck class="h-3 w-3" />
						<span>Test mTLS connection</span>
					{/if}
				</button>
				{#if uploadedCount === 3}
					<span class="text-[10px] text-ink-dim">Tests uploaded PEMs in-memory</span>
				{/if}
			</div>

			{#if testResult}
				<div
					data-mtls-test-result
					data-mtls-test-ok={testResult.ok ? 'true' : 'false'}
					class="flex flex-col gap-1.5 rounded border px-2.5 py-2 text-[11px] {testResult.ok
						? 'border-status-ok/40 bg-status-ok/10 text-ink'
						: 'border-status-err/40 bg-status-err/10 text-ink'}"
					role="status"
				>
					<div class="flex items-center justify-between gap-2">
						<div class="flex items-center gap-1.5 font-medium {testResult.ok ? 'text-status-ok' : 'text-status-err'}">
							{#if testResult.ok}
								<CheckCircle2 class="h-3.5 w-3.5 shrink-0" />
								<span>mTLS verified</span>
							{:else}
								<AlertCircle class="h-3.5 w-3.5 shrink-0" />
								<span>mTLS check failed ({testResult.stage})</span>
							{/if}
						</div>
						{#if testResult.latency_ms != null && testResult.ok}
							<span class="font-mono text-[10px] text-ink-muted">{testResult.latency_ms}ms</span>
						{/if}
					</div>

					{#if testResult.ok}
						<div class="flex flex-wrap items-center gap-1.5 font-mono text-[10px] text-ink-muted">
							{#if testResult.protocol}
								<span class="rounded border border-border-subtle bg-panel px-1.5 py-0.2 text-ink">
									{testResult.protocol}
								</span>
							{/if}
							{#if testResult.key_exchange}
								<span class="rounded border border-border-subtle bg-panel px-1.5 py-0.2 {testResult.pqc ? 'text-status-ok' : 'text-ink-muted'}">
									{testResult.key_exchange}{testResult.pqc ? ' (PQC)' : ''}
								</span>
							{/if}
							{#if testResult.cipher}
								<span class="rounded border border-border-subtle bg-panel px-1.5 py-0.2">
									{testResult.cipher}
								</span>
							{/if}
							{#if testResult.bridge_ok}
								<span class="rounded border border-status-ok/35 bg-panel px-1.5 py-0.2 text-status-ok">
									bridge 200
								</span>
							{/if}
						</div>
						{#if testResult.peer_subject || testResult.peer_fingerprint}
							<div class="truncate font-mono text-[10px] text-ink-dim">
								Peer: {testResult.peer_subject || 'verified'}{testResult.peer_fingerprint ? ` · ${shortFp(testResult.peer_fingerprint)}` : ''}
							</div>
						{/if}
					{:else if testResult.error}
						<p class="text-[10.5px] leading-relaxed text-status-err">{testResult.error}</p>
					{/if}
					{#if !testResult.ok && testResult.primary_transport_ok === true}
						<div
							data-mtls-fallback-note
							class="flex items-start gap-1.5 rounded border border-status-warn/40 bg-status-warn/10 px-2 py-1.5 text-[10.5px] leading-relaxed text-status-warn"
						>
							<ShieldCheck class="mt-0.5 h-3.5 w-3.5 shrink-0 text-status-ok" />
							<span>
								Primary transport ({testResult.fallback_transport || 'primary'}) is healthy — safe fallback active so communication is uninterrupted.
							</span>
						</div>
					{/if}
				</div>
			{/if}
		</div>
	{/if}
</div>
