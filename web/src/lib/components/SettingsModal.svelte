<script lang="ts">
	import {
		AlertCircle,
		ArrowLeft,
		Bell,
		Bot,
		Check,
		CheckCircle2,
		ChevronDown,
		ChevronLeft,
		ChevronRight,
		Copy,
		Cpu,
		EyeOff,
		FlaskConical,
		Gauge,
		Info,
		Keyboard,
		Laptop,
		Layers,
		Loader2,
		Lock,
		MessageSquare,
		Minus,
		Palette,
		Plus,
		RefreshCw,
		RotateCcw,
		Search,
		Server,
		ShieldCheck,
		Terminal,
		Trash2,
		Unlock,
		Upload,
		Volume2,
		X
	} from 'lucide-svelte';
	import { untrack } from 'svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import InfoPopover from '$lib/components/InfoPopover.svelte';
	import MtlsConnectionSection from '$lib/components/MtlsConnectionSection.svelte';
	import DerpConnectionSection from '$lib/components/DerpConnectionSection.svelte';
	import type { MtlsTestResult } from '$lib/types';
	import { lattice } from '$lib/state/lattice.svelte';
	import {
		HIGH_USAGE_PERCENT,
		formatCredits,
		formatResetAt,
		formatResetIn,
		formatUpdatedAgo,
		pickGlanceWindow,
		problemMessage,
		shownPercent,
		shownText,
		startedOver,
		windowLabel,
		type UsageDisplayMode
	} from '$lib/usage-format';
	import {
		AGENT_HARNESS_CATALOG,
		BUILTIN_THEMES,
		DEFAULT_SETTINGS,
		DEFAULT_SHORTCUTS,
		latticeSettings,
		type SettingsPageId
	} from '$lib/state/settings.svelte';
	import { MESH_POLICY_CATALOG, MESH_POLICY_CATEGORIES } from '$lib/mesh-policy';
	import { formatRecordedChord } from '$lib/shortcuts';
	import { attachSheetSwipe } from '$lib/sheet-swipe';
	import { updatesStore } from '$lib/state/updates.svelte';

	interface MeshPolicyEntry {
		key: string;
		label: string;
		category: string;
		group?: string;
		description: string;
		enabled: boolean;
		cli_toggle?: string;
	}

	interface MeshPolicyNodeOverview {
		id: string;
		label: string;
		name?: string;
		machine_id?: string | null;
		kind: 'local' | 'tunnel' | 'relay';
		via?: string | null;
		online: boolean;
		read_disabled?: boolean;
		can_remote_update?: boolean;
		policy_key?: string | null;
		enabled_count: number | null;
		feature_enabled_count?: number | null;
		feature_total_count?: number;
		total_count: number;
		policy: Record<string, boolean> | null;
		entries: Array<Partial<MeshPolicyEntry> & { key: string; enabled?: boolean }>;
		error: string | null;
	}

	interface MeshPolicyOverviewResponse {
		ok?: boolean;
		local_only_mutation?: boolean;
		nodes?: MeshPolicyNodeOverview[];
		error?: string;
	}

	let {
		open = false,
		initialPage = 'appearance' as SettingsPageId,
		startAtList = false,
		onClose
	}: {
		open: boolean;
		initialPage?: SettingsPageId;
		startAtList?: boolean;
		onClose: () => void;
	} = $props();

	let activePage = $state<SettingsPageId>('appearance');
	let isNarrow = $state(false);
	let mobileDetailOpen = $state(false);
	let backdropEl = $state<HTMLDivElement | null>(null);
	let dialogEl = $state<HTMLDivElement | null>(null);
	let bodyScrollEl = $state<HTMLDivElement | null>(null);
	let paletteStripEl = $state<HTMLDivElement | null>(null);
	let paletteCanScrollLeft = $state(false);
	let paletteCanScrollRight = $state(false);
	let pushedMobileHistory = false;

	let showingMobileList = $derived(isNarrow && !mobileDetailOpen);
	let showingDetailPane = $derived(!isNarrow || mobileDetailOpen);
	let currentPageLabel = $derived(
		NAV_GROUPS.flatMap((g) => g.items).find((i) => i.id === activePage)?.label ?? 'Settings'
	);

	function measurePaletteStrip() {
		const el = paletteStripEl;
		if (!el) return;
		paletteCanScrollLeft = el.scrollLeft > 4;
		paletteCanScrollRight = el.scrollLeft + el.clientWidth < el.scrollWidth - 4;
	}

	function scrollPaletteStrip(dir: -1 | 1) {
		const el = paletteStripEl;
		if (!el) return;
		el.scrollBy({ left: dir * Math.max(160, Math.round(el.clientWidth * 0.72)), behavior: 'smooth' });
	}

	function openSettingsPage(id: SettingsPageId) {
		activePage = id;
		searchQuery = '';
		if (isNarrow) {
			if (!mobileDetailOpen && typeof window !== 'undefined') {
				try {
					window.history.pushState({ ...(window.history.state || {}), latticeSettingsMobile: id }, '');
					pushedMobileHistory = true;
				} catch {
					/* ignore */
				}
			}
			mobileDetailOpen = true;
		}
		requestAnimationFrame(() => {
			if (bodyScrollEl) bodyScrollEl.scrollTop = 0;
		});
	}

	function goBackToMobileList() {
		mobileDetailOpen = false;
		if (pushedMobileHistory && typeof window !== 'undefined') {
			pushedMobileHistory = false;
			try {
				if ((window.history.state as { latticeSettingsMobile?: unknown } | null)?.latticeSettingsMobile) {
					window.history.back();
				}
			} catch {
				/* ignore */
			}
		}
	}

	// Track Ovis's exact <=640px narrow mobile sheet breakpoint reactively
	$effect(() => {
		if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
		const mq = window.matchMedia('(max-width: 640px)');
		const sync = () => {
			isNarrow = mq.matches;
		};
		sync();
		mq.addEventListener?.('change', sync);
		return () => mq.removeEventListener?.('change', sync);
	});

	// Attach Ovis-style touch swipe-down-to-dismiss on mobile bottom sheet
	$effect(() => {
		if (!open || !dialogEl) return;
		return attachSheetSwipe(dialogEl, {
			backdrop: backdropEl,
			isEnabled: () => isNarrow,
			onDismiss: onClose
		});
	});

	// Hardware Android Back / iOS edge swipe steps cleanly from Detail -> Root List on mobile
	$effect(() => {
		if (!open || !isNarrow || typeof window === 'undefined') return;
		const onPopState = () => {
			if (mobileDetailOpen) {
				pushedMobileHistory = false;
				mobileDetailOpen = false;
			}
		};
		window.addEventListener('popstate', onPopState);
		return () => window.removeEventListener('popstate', onPopState);
	});

	// Keep horizontal palette strip scroll-arrow visibility in sync on mobile
	$effect(() => {
		if (!open || !showingDetailPane || activePage !== 'appearance') return;
		const el = paletteStripEl;
		if (!el) return;
		const run = () => measurePaletteStrip();
		requestAnimationFrame(run);
		if (typeof ResizeObserver === 'undefined') return;
		const ro = new ResizeObserver(run);
		ro.observe(el);
		return () => ro.disconnect();
	});
	let searchQuery = $state('');
	let showLightThemes = $state(false);
	let appearanceMoreOpen = $state(false);
	let chatMoreOpen = $state(false);
	let terminalMoreOpen = $state(false);
	let devicesMoreOpen = $state(false);

	// Font browser modal / inline dropdown
	let fontBrowseTarget = $state<'ui' | 'terminal' | 'chat' | null>(null);
	let installedFonts = $state<string[]>([]);
	let fontBrowseFilter = $state('');
	let fontBrowseLoading = $state(false);

	// Quick reply draft
	let newQuickReply = $state('');

	// Shortcut recorder
	let recordingShortcutId = $state<string | null>(null);

	// Permissions bulk confirm
	let confirmSkipAll = $state(false);

	// Theme import status
	let themeImportError = $state<string | null>(null);
	let themeFileInput = $state<HTMLInputElement | null>(null);

	let usageHostOverride = $state<string | null>(null);
	let usageNow = $state(Date.now());
	let usageHosts = $derived(
		lattice.computers.filter((c) => c.isLocal || c.status === 'connected')
	);
	let registeredComputersCount = $derived(Math.max(1, lattice.computers.length));
	let anyUsageRefreshing = $derived(
		usageHosts.some((h) => Boolean(lattice.usageRefreshing[h.id]))
	);
	let scannedUsageHostsCount = $derived(
		usageHosts.filter((h) => Boolean(lattice.usageByComputer[h.id])).length
	);

	function hostsWithHarnessInstalled(harnessId: string) {
		const target = harnessId.toLowerCase();
		const matches: Array<{ id: string; label: string; isLocal: boolean; status: string }> = [];
		for (const comp of lattice.computers) {
			const rep = lattice.usageByComputer[comp.id];
			if (!rep) continue;
			const inInstalled = (rep.installed_harnesses ?? []).some(
				(h) =>
					h.installed &&
					(String(h.harness || '').toLowerCase() === target ||
						String(h.id || '').toLowerCase() === target)
			);
			const inProviders = (rep.providers ?? []).some(
				(p) =>
					String(p.harness || '').toLowerCase() === target ||
					String(p.id || '').toLowerCase() === target
			);
			if (inInstalled || inProviders) {
				matches.push({
					id: comp.id,
					label: comp.name || comp.label,
					isLocal: Boolean(comp.isLocal),
					status: comp.status || 'connected'
				});
			}
		}
		return matches;
	}

	function singleHostDisplayName(): string {
		const only = lattice.computers[0];
		return only?.name || only?.label || 'This computer';
	}
	let usageTargetCompId = $derived.by(() => {
		if (usageHostOverride && usageHosts.some((h) => h.id === usageHostOverride)) {
			return usageHostOverride;
		}
		return lattice.activeWorkspace?.computerId || lattice.activeComputerId || 'local';
	});
	let activeUsageReport = $derived(lattice.usageByComputer[usageTargetCompId] ?? null);
	let activeUsageLoading = $derived(Boolean(lattice.usageRefreshing[usageTargetCompId]));
	let activeUsageError = $derived(lattice.usageErrorByComputer[usageTargetCompId] ?? null);
	let usageDisplayMode = $derived<UsageDisplayMode>(
		latticeSettings.data.showUsage === 'used' ? 'used' : 'left'
	);
	let usageInstalledWithoutQuota = $derived(
		(activeUsageReport?.installed_harnesses ?? []).filter((h) => h.installed && !h.has_usage)
	);
	let usageUpdatedAgo = $derived(formatUpdatedAgo(activeUsageReport?.server_time, usageNow));

	// Actively check installed harnesses & usage across ALL connected machines when viewing agent/usage pages
	$effect(() => {
		if (!open) return;
		if (activePage === 'agents' || activePage === 'permissions' || activePage === 'models') {
			void untrack(() => lattice.refreshAllConnectedUsage(false));
		}
	});

	// Keep Usage tab continuously fresh while open across connected hosts (immediately on open/host switch + every 25s)
	$effect(() => {
		if (!open || activePage !== 'usage') return;
		const compId = usageTargetCompId;
		usageNow = Date.now();
		void untrack(() => lattice.refreshAllConnectedUsage(false));
		const existing = lattice.usageByComputer[compId];
		const serverTs = existing?.server_time ? Date.parse(existing.server_time) : 0;
		const isEmpty =
			!existing || (existing.providers.length === 0 && existing.installed_harnesses.length === 0);
		if (isEmpty || !Number.isFinite(serverTs) || usageNow - serverTs >= 20_000) {
			void lattice.refreshUsage(compId, false);
		}
		const tick = setInterval(() => {
			usageNow = Date.now();
		}, 5_000);
		const poll = setInterval(() => {
			if (typeof document !== 'undefined' && document.visibilityState !== 'visible') return;
			void lattice.refreshAllConnectedUsage(false);
		}, 25_000);
		return () => {
			clearInterval(tick);
			clearInterval(poll);
		};
	});

	// Webhook state (backed by /api/alerts/webhook)
	let webhookKind = $state<'off' | 'ntfy' | 'slack' | 'discord' | 'telegram' | 'json'>('off');
	let webhookUrl = $state('');
	let webhookChatId = $state('');
	let webhookConfigured = $state(false);
	let webhookEvents = $state({ input: true, permission: true, done: 'long', error: false });
	let webhookIncludeLink = $state(true);
	let webhookSaving = $state(false);
	let webhookTesting = $state(false);
	let webhookStatus = $state<string | null>(null);

	// Network & ports (backed by lattice.networkSettings)
	let netListenPort = $state(3478);
	let netRemotePort = $state(3478);
	let netAutoRemoveEnabled = $state(true);
	let netAutoRemoveHours = $state(96);
	let netSaving = $state(false);
	let netNotice = $state<string | null>(null);

	// Inline Add Computer form inside PCs & devices (moved out of left sidebar!)
	let addMode = $state<'tailcat' | 'ssh'>('tailcat');
	let addLabel = $state('');
	let addTarget = $state('');
	let addRemotePort = $state(3478);
	let addMtlsEnabled = $state(false);
	let addMtlsRequired = $state(true);
	let addMtlsPort = $state('');
	let addMtlsServerName = $state('');
	let addMtlsFingerprint = $state('');
	let addMtlsCaPem = $state('');
	let addMtlsCertPem = $state('');
	let addMtlsKeyPem = $state('');
	let addCustomDerp = $state(false);
	let addDerpServer = $state('');
	let addDerpPrefill = $state('');
	let addDerpDraftEndpoint = $state('');
	let addDerpDraftName = $state('');
	let addDerpDraftAuthKey = $state('');
	let addDerpDraftAuthHeader = $state('');
	let addDerpDraftDerpPath = $state('');
	let addDerpDraftCaPem = $state('');
	let addDerpDraftCertPin = $state('');
	let addDerpDraftClientCertPem = $state('');
	let addDerpDraftClientKeyPem = $state('');
	let addDerpDraftRegionId = $state('901');
	let addDerpDraftAllowPrivate = $state(false);
	let lastInspectedAddAddr = '';
	let lastDecodedSuperBundle = '';

	// Round 4 & 5: Super-Paste magic — pasting `lattice up secure` output (containing `tc...` + `ltmtls1:...`)
	// auto-extracts BOTH, auto-decodes fail-shut PQC mTLS certs, auto-fills Name, and auto-detects self-hosted DERP!
	$effect(() => {
		if (addMode !== 'tailcat') return;
		const raw = addTarget.trim();
		const tcMatch = raw.match(/(tc[A-Za-z0-9_-]{40,})/);
		const bundleMatch = raw.match(/(ltmtls1:[A-Za-z0-9_-]{20,})/);

		if (bundleMatch?.[1] && bundleMatch[1] !== lastDecodedSuperBundle) {
			const token = bundleMatch[1];
			lastDecodedSuperBundle = token;
			void lattice
				.decodeMtlsPairingBundle(token)
				.then((decoded) => {
					addMtlsEnabled = true;
					addMtlsRequired = true;
					addMtlsCaPem = decoded.ca_pem;
					addMtlsCertPem = decoded.client_cert_pem;
					addMtlsKeyPem = decoded.client_key_pem;
					if (decoded.mtls_port) addMtlsPort = String(decoded.mtls_port);
					if (decoded.server_name) addMtlsServerName = decoded.server_name;
					if (decoded.server_fingerprint_sha256) addMtlsFingerprint = decoded.server_fingerprint_sha256;
					if (!addLabel.trim() && decoded.host_label) addLabel = decoded.host_label;
					if (tcMatch?.[1]) addTarget = tcMatch[1];
					lattice.showToast(`Auto-configured fail-shut mTLS for ${decoded.host_label || 'host'}`);
				})
				.catch(() => {
					/* encrypted bundle — user can paste into mTLS section with passphrase */
				});
		}

		const addr = tcMatch?.[1] ?? '';
		if (!addr || addr === lastInspectedAddAddr) return;
		lastInspectedAddAddr = addr;
		void lattice.inspectTailcatAddress(addr).then((info) => {
			if (!info) return;
			if (info.is_self_hosted) {
				addCustomDerp = true;
				if (info.matched_server_id) {
					addDerpServer = info.matched_server_id;
					addDerpPrefill = '';
					lattice.showToast(`Detected self-hosted DERP: ${info.matched_server_name || info.matched_server_id}`);
				} else if (info.derp_url) {
					addDerpServer = '';
					addDerpPrefill = info.derp_url;
				}
			}
		});
	});
	let addBusy = $state(false);
	let addError = $state<string | null>(null);
	let showAddForm = $state(false);

	// Per-computer inline mTLS connection test & reconnect state directly in Settings -> PCs & devices
	let mtlsTestingByComp = $state<Record<string, boolean>>({});
	let mtlsTestResultByComp = $state<Record<string, MtlsTestResult | null>>({});
	let reconnectingByComp = $state<Record<string, boolean>>({});

	async function handleSettingsReconnect(compId: string) {
		if (reconnectingByComp[compId]) return;
		reconnectingByComp = { ...reconnectingByComp, [compId]: true };
		try {
			await lattice.reconnectMachine(compId);
		} finally {
			reconnectingByComp = { ...reconnectingByComp, [compId]: false };
		}
	}

	async function handleSettingsTestMtls(compId: string, isLocal: boolean) {
		if (mtlsTestingByComp[compId]) return;
		mtlsTestingByComp = { ...mtlsTestingByComp, [compId]: true };
		try {
			const res = await lattice.testMachineMtls(isLocal ? 'local' : compId, {});
			mtlsTestResultByComp = { ...mtlsTestResultByComp, [compId]: res };
		} catch (err) {
			mtlsTestResultByComp = {
				...mtlsTestResultByComp,
				[compId]: {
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
				}
			};
		} finally {
			mtlsTestingByComp = { ...mtlsTestingByComp, [compId]: false };
		}
	}

	// Tailcat host status
	let hostTailcatLoading = $state(false);
	let hostTailcat = $state<{
		connected?: boolean;
		status?: string;
		address?: string | null;
		error?: string | null;
	} | null>(null);

	// Mesh directory
	let meshInfo = $state<{ self?: { name?: string; machine_id?: string }; machines?: Array<Record<string, unknown>> } | null>(null);

	// Multi-Node Mesh RBAC Policies inspector & CLI-gated remote editor (local + direct tunnels + relay peers)
	let policySelectedNodeId = $state<string>('local');
	let policyLoading = $state(false);
	let policyOverviewError = $state<string | null>(null);
	let policyMutationError = $state<string | null>(null);
	let policyMutatingKeys = $state<Record<string, boolean>>({});
	let policyLastRefreshedAt = $state<number | null>(null);
	let policyOverviewNodes = $state.raw<MeshPolicyNodeOverview[]>([]);
	let policyCacheByNode = $state.raw<Record<string, MeshPolicyNodeOverview>>({});
	let policyRequestSeq = 0;

	const DEFAULT_ON_POLICY_TOTAL = MESH_POLICY_CATALOG.filter((i) => i.defaultEnabled).length;

	function getDisabledFeatureLabels(nodeData: MeshPolicyNodeOverview | null | undefined): string[] {
		if (!nodeData || !nodeData.online || nodeData.read_disabled || nodeData.error) return [];
		const labels: string[] = [];
		const seen = new Set<string>();
		const rawPolicy = nodeData.policy;
		const entriesByKey: Record<string, Partial<MeshPolicyEntry> & { key: string; enabled?: boolean }> =
			Object.create(null);
		if (Array.isArray(nodeData.entries)) {
			for (const entry of nodeData.entries) {
				if (entry && typeof entry.key === 'string') entriesByKey[entry.key] = entry;
			}
		}
		for (const item of MESH_POLICY_CATALOG) {
			seen.add(item.key);
			// `policy_remote_update` defaults to OFF by design — don't flag it as a restricted feature warning!
			if (!item.defaultEnabled) continue;
			const fromEntry = entriesByKey[item.key];
			const enabled =
				rawPolicy && typeof rawPolicy[item.key] === 'boolean'
					? rawPolicy[item.key]
					: typeof fromEntry?.enabled === 'boolean'
						? fromEntry.enabled
						: item.defaultEnabled;
			if (!enabled) labels.push(fromEntry?.label || item.label);
		}
		if (Array.isArray(nodeData.entries)) {
			for (const extra of nodeData.entries) {
				if (!extra || typeof extra.key !== 'string' || seen.has(extra.key)) continue;
				const enabled =
					rawPolicy && typeof rawPolicy[extra.key] === 'boolean'
						? rawPolicy[extra.key]
						: Boolean(extra.enabled);
				if (!enabled) labels.push(String(extra.label || extra.key));
			}
		}
		return labels;
	}

	function computeFeatureCounts(nodeData: MeshPolicyNodeOverview | null | undefined): {
		enabled: number | null;
		total: number;
	} {
		if (!nodeData || !nodeData.online || nodeData.read_disabled || nodeData.error) {
			return { enabled: null, total: DEFAULT_ON_POLICY_TOTAL };
		}
		if (typeof nodeData.feature_enabled_count === 'number') {
			return {
				enabled: nodeData.feature_enabled_count,
				total:
					typeof nodeData.feature_total_count === 'number'
						? nodeData.feature_total_count
						: DEFAULT_ON_POLICY_TOTAL
			};
		}
		const disabled = getDisabledFeatureLabels(nodeData);
		return {
			enabled: Math.max(0, DEFAULT_ON_POLICY_TOTAL - disabled.length),
			total: DEFAULT_ON_POLICY_TOTAL
		};
	}

	let policyLastRefreshedLabel = $derived(
		policyLastRefreshedAt
			? new Date(policyLastRefreshedAt).toLocaleTimeString([], {
					hour: '2-digit',
					minute: '2-digit',
					second: '2-digit'
				})
			: null
	);

	// Reconcile policyNodes live whenever `lattice.computers` OR `policyOverviewNodes` updates!
	let policyNodes = $derived.by(() => {
		const overviewById = new Map<string, MeshPolicyNodeOverview>();
		const overviewByMachineId = new Map<string, MeshPolicyNodeOverview>();
		for (const n of policyOverviewNodes) {
			if (!n || typeof n.id !== 'string') continue;
			overviewById.set(n.id, n);
			if (n.machine_id) overviewByMachineId.set(n.machine_id, n);
		}

		const list: Array<{
			id: string;
			machineId?: string;
			label: string;
			rawLabel: string;
			isLocal: boolean;
			kind: 'local' | 'tunnel' | 'relay';
			online: boolean;
			readDisabled: boolean;
			canRemoteUpdate: boolean;
			enabledCount: number | null;
			totalCount: number;
			offCount: number;
			disabledLabels: string[];
			status: string;
			name?: string;
		}> = [];
		const usedOverviewIds = new Set<string>();

		const localComp = lattice.computers.find((c) => c.isLocal || c.id === 'local');
		const localOverview = overviewById.get('local') ?? null;
		if (localOverview) usedOverviewIds.add(localOverview.id);
		const localRawLabel =
			localComp?.label && localComp.label !== 'This computer'
				? localComp.label
				: localOverview?.label || 'This Machine';
		const localReadDisabled = Boolean(localOverview?.read_disabled);
		const localCounts = computeFeatureCounts(localOverview);
		const localDisabled = getDisabledFeatureLabels(localOverview);
		list.push({
			id: 'local',
			machineId: localComp?.machineId || localOverview?.machine_id || undefined,
			label: `${localRawLabel} (local)`,
			rawLabel: localRawLabel,
			isLocal: true,
			kind: 'local',
			online: localOverview ? localOverview.online : true,
			readDisabled: localReadDisabled,
			canRemoteUpdate: Boolean(localOverview?.can_remote_update && !localReadDisabled),
			enabledCount: localCounts.enabled,
			totalCount: localCounts.total,
			offCount:
				localOverview && localOverview.online && !localReadDisabled && localCounts.enabled != null
					? Math.max(0, localCounts.total - localCounts.enabled)
					: localDisabled.length,
			disabledLabels: localDisabled,
			status: localComp?.status || (localOverview?.online === false ? 'offline' : 'connected'),
			name: localComp?.name || localOverview?.name
		});

		for (const comp of lattice.computers) {
			if (comp.isLocal || comp.id === 'local') continue;
			const overview =
				overviewById.get(comp.id) ??
				(comp.machineId ? overviewByMachineId.get(comp.machineId) : undefined) ??
				null;
			if (overview) usedOverviewIds.add(overview.id);
			const compLabel = comp.label || overview?.label || comp.name || comp.id;
			const compOnline = overview ? overview.online && comp.status !== 'offline' : comp.status === 'connected';
			const readDisabled = Boolean(compOnline && overview?.read_disabled);
			const counts = compOnline ? computeFeatureCounts(overview) : { enabled: null, total: DEFAULT_ON_POLICY_TOTAL };
			const disabledLabels = compOnline && !readDisabled ? getDisabledFeatureLabels(overview) : [];
			list.push({
				id: comp.id,
				machineId: comp.machineId || overview?.machine_id || undefined,
				label: compLabel,
				rawLabel: compLabel,
				isLocal: false,
				kind: overview?.kind || 'tunnel',
				online: compOnline,
				readDisabled,
				canRemoteUpdate: Boolean(compOnline && !readDisabled && overview?.can_remote_update),
				enabledCount: counts.enabled,
				totalCount: counts.total,
				offCount:
					compOnline && !readDisabled && counts.enabled != null
						? Math.max(0, counts.total - counts.enabled)
						: disabledLabels.length,
				disabledLabels,
				status: comp.status || (compOnline ? 'connected' : 'offline'),
				name: comp.name || overview?.name
			});
		}

		// Append any multi-hop relay peers returned by `/api/policy/overview`
		for (const n of policyOverviewNodes) {
			if (!n || usedOverviewIds.has(n.id) || n.kind !== 'relay') continue;
			const readDisabled = Boolean(n.online && n.read_disabled);
			const disabledLabels = getDisabledFeatureLabels(n);
			const counts = computeFeatureCounts(n);
			list.push({
				id: n.id,
				machineId: n.machine_id || undefined,
				label: n.label || n.name || n.id,
				rawLabel: n.label || n.name || n.id,
				isLocal: false,
				kind: 'relay',
				online: n.online,
				readDisabled,
				canRemoteUpdate: Boolean(n.online && !readDisabled && n.can_remote_update),
				enabledCount: counts.enabled,
				totalCount: counts.total,
				offCount:
					n.online && !readDisabled && counts.enabled != null
						? Math.max(0, counts.total - counts.enabled)
						: disabledLabels.length,
				disabledLabels,
				status: n.online ? 'connected' : 'offline',
				name: n.name
			});
		}

		return list;
	});

	let restrictedMachineCount = $derived(
		policyNodes.filter((n) => n.online && !n.readDisabled && n.offCount > 0).length
	);

	let selectedPolicyNode = $derived(
		policyNodes.find((n) => n.id === policySelectedNodeId) ?? policyNodes[0]
	);

	// Strictly scoped to the currently selected nodeId so Node A's badges NEVER flash while Node B loads!
	let selectedPolicyData = $derived(
		policyCacheByNode[selectedPolicyNode.id] ??
			(selectedPolicyNode.machineId ? policyCacheByNode[selectedPolicyNode.machineId] : null) ??
			null
	);

	let selectedPolicyReadDisabled = $derived(
		Boolean(selectedPolicyNode?.online && selectedPolicyData?.online && selectedPolicyData?.read_disabled)
	);

	let selectedCanRemoteUpdate = $derived(
		Boolean(
			selectedPolicyNode?.online &&
				selectedPolicyData?.online &&
				!selectedPolicyData?.read_disabled &&
				!selectedPolicyData?.error &&
				(selectedPolicyData?.can_remote_update === true ||
					selectedPolicyData?.policy?.policy_remote_update === true)
		)
	);

	let selectedPolicyError = $derived.by(() => {
		if (selectedPolicyReadDisabled) return null;
		if (selectedPolicyNode && !selectedPolicyNode.online) {
			return selectedPolicyData?.error || 'Node is offline or unreachable';
		}
		if (selectedPolicyData) {
			if (!selectedPolicyData.online || selectedPolicyData.error) {
				return selectedPolicyData.error || 'Node is offline or unreachable';
			}
			return null;
		}
		return policyOverviewError;
	});

	let resolvedPolicyEntries = $derived.by<MeshPolicyEntry[]>(() => {
		if (
			!selectedPolicyNode?.online ||
			!selectedPolicyData ||
			!selectedPolicyData.online ||
			selectedPolicyData.read_disabled ||
			selectedPolicyData.error
		) {
			return [];
		}
		const rawPolicy = selectedPolicyData.policy;
		const serverEntries = Array.isArray(selectedPolicyData.entries) ? selectedPolicyData.entries : [];
		const byKey: Record<string, Partial<MeshPolicyEntry> & { key: string; enabled?: boolean }> =
			Object.create(null);
		for (const e of serverEntries) {
			if (e && typeof e.key === 'string') byKey[e.key] = e;
		}
		const seen = new Set<string>();
		const out: MeshPolicyEntry[] = MESH_POLICY_CATALOG.map((item) => {
			seen.add(item.key);
			const fromEntry = byKey[item.key];
			const enabled =
				rawPolicy && typeof rawPolicy[item.key] === 'boolean'
					? rawPolicy[item.key]
					: typeof fromEntry?.enabled === 'boolean'
						? fromEntry.enabled
						: item.defaultEnabled;
			return {
				key: item.key,
				label: fromEntry?.label || item.label,
				category: item.category,
				group: item.category,
				description: item.description || fromEntry?.description || '',
				enabled,
				cli_toggle: `lattice policy set ${item.key} ${enabled ? 'off' : 'on'}`
			};
		});
		// Append any extra server-returned entries not present in the fallback catalog
		for (const extra of serverEntries) {
			if (!extra || typeof extra.key !== 'string' || seen.has(extra.key)) continue;
			seen.add(extra.key);
			const enabled =
				rawPolicy && typeof rawPolicy[extra.key] === 'boolean'
					? rawPolicy[extra.key]
					: Boolean(extra.enabled);
			const category = String(extra.category || extra.group || 'Other');
			out.push({
				key: extra.key,
				label: String(extra.label || extra.key),
				category,
				group: category,
				description: String(extra.description || ''),
				enabled,
				cli_toggle: extra.cli_toggle || `lattice policy set ${extra.key} ${enabled ? 'off' : 'on'}`
			});
		}
		return out;
	});

	let groupedPolicyEntries = $derived.by(() => {
		const categories: string[] = [...MESH_POLICY_CATEGORIES];
		for (const entry of resolvedPolicyEntries) {
			if (!categories.includes(entry.category)) {
				categories.push(entry.category);
			}
		}
		return categories
			.map((category) => ({
				category,
				entries: resolvedPolicyEntries.filter((e) => e.category === category)
			}))
			.filter((section) => section.entries.length > 0);
	});

	let enabledFeaturePolicyCount = $derived(
		resolvedPolicyEntries.filter((e) => e.key !== 'policy_remote_update' && e.enabled).length
	);
	let totalFeaturePolicyCount = $derived(
		resolvedPolicyEntries.filter((e) => e.key !== 'policy_remote_update').length
	);

	function applySinglePolicyNodeUpdate(updatedNode: MeshPolicyNodeOverview) {
		if (!updatedNode || typeof updatedNode.id !== 'string') return;
		const nextCache = { ...policyCacheByNode, [updatedNode.id]: updatedNode };
		if (updatedNode.machine_id) nextCache[updatedNode.machine_id] = updatedNode;
		policyCacheByNode = nextCache;

		const idx = policyOverviewNodes.findIndex(
			(n) => n.id === updatedNode.id || (updatedNode.machine_id && n.machine_id === updatedNode.machine_id)
		);
		if (idx >= 0) {
			const nextNodes = [...policyOverviewNodes];
			nextNodes[idx] = updatedNode;
			policyOverviewNodes = nextNodes;
		} else {
			policyOverviewNodes = [...policyOverviewNodes, updatedNode];
		}
		policyLastRefreshedAt = Date.now();
		lattice.applyPolicyOverview([updatedNode]);
	}

	async function togglePolicyFeature(nodeId: string, featureKey: string, nextEnabled: boolean) {
		if (featureKey === 'policy_remote_update' && nextEnabled === true) {
			lattice.showToast(
				'Turning on remote policy updates is CLI-only: run `lattice policy set policy_remote_update on` on that machine.'
			);
			return;
		}
		const mutKey = `${nodeId}:${featureKey}`;
		if (policyMutatingKeys[mutKey]) return;
		policyMutatingKeys = { ...policyMutatingKeys, [mutKey]: true };
		policyMutationError = null;
		try {
			const res = await fetch('/api/policy/set', {
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({ node: nodeId, feature: featureKey, enabled: nextEnabled })
			});
			const body = (await res.json().catch(() => ({}))) as {
				ok?: boolean;
				node?: MeshPolicyNodeOverview | null;
				error?: string;
				policy_key?: string;
			};
			if (!res.ok || !body.ok) {
				const errMsg = body.error || `Failed to update ${featureKey} (HTTP ${res.status})`;
				policyMutationError = errMsg;
				lattice.showToast(errMsg);
				if (res.status === 403) {
					void fetchMeshPolicyOverview({ preserveCache: true, force: true });
				}
				return;
			}
			if (body.node) {
				applySinglePolicyNodeUpdate(body.node);
			} else {
				void fetchMeshPolicyOverview({ preserveCache: true, force: true });
			}
			const label = selectedPolicyNode?.rawLabel || nodeId;
			if (featureKey === 'policy_remote_update' && !nextEnabled) {
				lattice.showToast(`Locked Web UI policy updates on ${label}. Re-enable via CLI when needed.`);
			} else if (featureKey === 'policy_read' && !nextEnabled) {
				lattice.showToast(`Policy reading disabled on ${label} (policy_read=off).`);
			} else {
				lattice.showToast(`${featureKey} set to ${nextEnabled ? 'ON' : 'OFF'} on ${label}`);
			}
		} catch (err) {
			const msg = err instanceof Error ? err.message : 'Failed to update policy';
			policyMutationError = msg;
			lattice.showToast(msg);
		} finally {
			const next = { ...policyMutatingKeys };
			delete next[mutKey];
			policyMutatingKeys = next;
		}
	}

	async function resetNodePolicies(nodeId: string) {
		const mutKey = `${nodeId}:__reset__`;
		if (policyMutatingKeys[mutKey]) return;
		policyMutatingKeys = { ...policyMutatingKeys, [mutKey]: true };
		policyMutationError = null;
		try {
			const res = await fetch('/api/policy/set', {
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({ node: nodeId, action: 'reset' })
			});
			const body = (await res.json().catch(() => ({}))) as {
				ok?: boolean;
				node?: MeshPolicyNodeOverview | null;
				error?: string;
			};
			if (!res.ok || !body.ok) {
				const errMsg = body.error || `Failed to reset policies (HTTP ${res.status})`;
				policyMutationError = errMsg;
				lattice.showToast(errMsg);
				if (res.status === 403) {
					void fetchMeshPolicyOverview({ preserveCache: true, force: true });
				}
				return;
			}
			if (body.node) {
				applySinglePolicyNodeUpdate(body.node);
			} else {
				void fetchMeshPolicyOverview({ preserveCache: true, force: true });
			}
			lattice.showToast(
				`Policies reset to defaults on ${selectedPolicyNode?.rawLabel || nodeId} (15 ON · remote updates OFF).`
			);
		} catch (err) {
			const msg = err instanceof Error ? err.message : 'Failed to reset policies';
			policyMutationError = msg;
			lattice.showToast(msg);
		} finally {
			const next = { ...policyMutatingKeys };
			delete next[mutKey];
			policyMutatingKeys = next;
		}
	}

	async function fetchMeshPolicyOverview({ preserveCache = false, force = false } = {}) {
		if (
			!force &&
			policyLastRefreshedAt &&
			Date.now() - policyLastRefreshedAt < 10_000 &&
			policyOverviewNodes.length > 0
		) {
			return;
		}
		const seq = ++policyRequestSeq;
		policyLoading = true;
		policyOverviewError = null;
		if (!preserveCache) {
			policyCacheByNode = {};
		}
		try {
			const res = await fetch('/api/policy/overview', { cache: 'no-store' });
			const body = (await res.json().catch(() => ({}))) as MeshPolicyOverviewResponse;
			if (seq !== policyRequestSeq) return;
			if (!res.ok || !Array.isArray(body.nodes)) {
				policyOverviewError = body.error || `Failed to load policies (HTTP ${res.status})`;
				return;
			}
			const nextCache: Record<string, MeshPolicyNodeOverview> = {};
			for (const node of body.nodes) {
				if (node && typeof node.id === 'string') {
					nextCache[node.id] = node;
					if (node.machine_id && !nextCache[node.machine_id]) {
						nextCache[node.machine_id] = node;
					}
				}
			}
			policyOverviewNodes = body.nodes;
			policyCacheByNode = nextCache;
			policyLastRefreshedAt = Date.now();
			lattice.applyPolicyOverview(body.nodes);
		} catch (err) {
			if (seq !== policyRequestSeq) return;
			policyOverviewError =
				err instanceof Error ? err.message : 'Unable to reach hub to inspect mesh policies';
		} finally {
			if (seq === policyRequestSeq) policyLoading = false;
		}
	}

	function selectPolicyNode(nodeId: string) {
		policySelectedNodeId = nodeId;
		policyMutationError = null;
		const matched = policyNodes.find((n) => n.id === nodeId);
		const cached =
			policyCacheByNode[nodeId] ??
			(matched?.machineId ? policyCacheByNode[matched.machineId] : undefined);
		if (!cached || !cached.online || (cached.error && !cached.read_disabled)) {
			void fetchMeshPolicyOverview({ preserveCache: true, force: true });
		}
	}

	$effect(() => {
		if (!open || (activePage !== 'mesh-policies' && activePage !== 'environments')) return;
		untrack(() => {
			void fetchMeshPolicyOverview({ preserveCache: true });
		});
	});

	// Experimental new group name
	let newGroupName = $state('');

	// First-screen paint timing
	let firstPaintMs = $state<number | null>(null);

	const NAV_GROUPS: Array<{
		id: string;
		heading?: string;
		items: Array<{ id: SettingsPageId; label: string; keywords: string }>;
	}> = [
		{
			id: 'general',
			items: [
				{
					id: 'appearance',
					label: 'Appearance',
					keywords:
						'theme dark light system palette base16 font size interface terminal density comfortable compact sidebar rows filter peek agents order mono logos status indicators working file size'
				},
				{
					id: 'terminal',
					label: 'Terminal',
					keywords:
						'input mode direct line wheel scroll speed scrollback quick replies paste attach long links renderer webgl gpu dom key bar haptics double tap osc 52 clipboard'
				},
				{
					id: 'alerts',
					label: 'Alerts',
					keywords:
						'notifications sound chime test input permission done error webhook ntfy slack discord telegram json push'
				},
				{
					id: 'shortcuts',
					label: 'Shortcuts',
					keywords: 'keyboard keybindings hotkey record disable command palette sidebar split zoom'
				}
			]
		},
		{
			id: 'agents',
			heading: 'Agents',
			items: [
				{ id: 'agents', label: 'Agents', keywords: 'codex claude opencode grok agy gemini harness launch catalog' },
				{ id: 'permissions', label: 'Permissions', keywords: 'approvals bypass full access auto skip confirmations mode' },
				{ id: 'models', label: 'Models', keywords: 'model effort reasoning sonnet opus gpt grok gemini default' },
				{ id: 'usage', label: 'Usage', keywords: 'plan limits remaining used session weekly tokens quotas metrics bars' }
			]
		},
		{
			id: 'connections',
			heading: 'Connections',
			items: [
				{ id: 'runtime', label: 'Runtime', keywords: 'daemon host port 3478 network tailcat serve mesh sockets restore screen watches' },
				{
					id: 'environments',
					label: 'PCs & devices',
					keywords: 'add computer machine remote ssh tailcat peer phone browser pair devices viewers reconnect offline sidebar'
				},
				{
					id: 'mesh-policies',
					label: 'Mesh Policies',
					keywords:
						'mesh policy policies rbac security access control readonly lock panes view spawn input files read write dags templates queues messaging loops adapters webhooks traces evals memory remote peer'
				}
			]
		},
		{
			id: 'more',
			items: [
				{ id: 'experimental', label: 'Experimental', keywords: 'named groups lock pinned codex drag labs beta' },
				{ id: 'about', label: 'About', keywords: 'version speed timing diagnostics github docs lattice tailcat' }
			]
		}
	];

	const FALLBACK_FONTS = [
		'D2Coding',
		'Cascadia Mono',
		'JetBrains Mono',
		'Fira Code',
		'Iosevka',
		'IBM Plex Mono',
		'Geist Mono',
		'SF Mono',
		'Menlo',
		'Consolas',
		'Inter',
		'Noto Sans',
		'system-ui'
	];

	function consumePendingMeshPolicyNode() {
		try {
			if (typeof sessionStorage !== 'undefined') {
				const pendingNode = sessionStorage.getItem('lattice:mesh-policy-node');
				if (pendingNode) {
					sessionStorage.removeItem('lattice:mesh-policy-node');
					policySelectedNodeId = pendingNode;
				}
			}
		} catch {
			/* ignore storage errors */
		}
	}

	let wasOpen = false;
	let lastInitialPage: SettingsPageId | null = null;
	$effect(() => {
		const requestedPage: SettingsPageId = initialPage === 'chat' ? 'terminal' : initialPage;
		if (!open) {
			wasOpen = false;
			lastInitialPage = null;
			return;
		}
		if (!wasOpen) {
			wasOpen = true;
			lastInitialPage = requestedPage;
			activePage = requestedPage;
			mobileDetailOpen = !startAtList;
			pushedMobileHistory = false;
			searchQuery = '';
			consumePendingMeshPolicyNode();
			untrack(() => {
				showLightThemes = latticeSettings.effectiveTheme === 'light';
			});
			if (typeof performance !== 'undefined') {
				const nav = performance.getEntriesByType('navigation')[0] as PerformanceNavigationTiming | undefined;
				if (nav && nav.domContentLoadedEventEnd > 0) {
					firstPaintMs = Math.round(nav.domContentLoadedEventEnd);
				}
			}
			return;
		}
		if (requestedPage !== lastInitialPage) {
			lastInitialPage = requestedPage;
			activePage = requestedPage;
			mobileDetailOpen = !startAtList;
			searchQuery = '';
			consumePendingMeshPolicyNode();
		}
	});

	$effect(() => {
		if (!open) return;
		const onJumpPolicyNode = (ev: Event) => {
			const detail = (ev as CustomEvent<{ nodeId?: string }>).detail;
			activePage = 'mesh-policies';
			mobileDetailOpen = true;
			searchQuery = '';
			if (detail?.nodeId) {
				policySelectedNodeId = detail.nodeId;
			}
			consumePendingMeshPolicyNode();
		};
		window.addEventListener('lattice:mesh-policy-select', onJumpPolicyNode);
		return () => window.removeEventListener('lattice:mesh-policy-select', onJumpPolicyNode);
	});

	$effect(() => {
		if (!open) return;
		const ns = lattice.networkSettings;
		if (ns) {
			netListenPort = ns.listen_port || 3478;
			netRemotePort = ns.default_remote_port || 3478;
			netAutoRemoveEnabled = ns.auto_remove_offline_enabled !== false;
			netAutoRemoveHours = ns.auto_remove_offline_hours || 96;
			addRemotePort = ns.default_remote_port || 3478;
		}
	});

	let alertsLoadedAt = 0;
	let connectionsLoadedAt = 0;

	async function loadAlertsSettingsData(force = false) {
		if (!force && alertsLoadedAt > 0 && Date.now() - alertsLoadedAt < 15_000) return;
		alertsLoadedAt = Date.now();
		try {
			const whRes = await fetch('/api/alerts/webhook').catch(() => null);
			if (whRes?.ok) {
				const wh = await whRes.json();
				webhookKind = wh.kind || 'off';
				webhookConfigured = Boolean(wh.configured);
				webhookChatId = wh.chat_id || '';
				if (wh.events) webhookEvents = { ...webhookEvents, ...wh.events };
				webhookIncludeLink = wh.include_link !== false;
				webhookStatus = wh.last_error
					? `Last error: ${wh.last_error}`
					: wh.last_sent_at
						? `Last delivered ${new Date(wh.last_sent_at).toLocaleTimeString()}`
						: null;
			}
		} catch {
			/* ignore */
		}
	}

	async function loadConnectionsSettingsData(force = false) {
		if (!force && connectionsLoadedAt > 0 && Date.now() - connectionsLoadedAt < 15_000) return;
		connectionsLoadedAt = Date.now();
		void lattice.loadNetworkSettings();
		void lattice.loadComputers();
		try {
			const [tcRes, meshRes] = await Promise.all([
				fetch('/api/tailcat/host').catch(() => null),
				fetch('/api/mesh').catch(() => null)
			]);
			if (tcRes?.ok) {
				hostTailcat = await tcRes.json();
			}
			if (meshRes?.ok) {
				meshInfo = await meshRes.json();
			}
		} catch {
			/* ignore */
		}
	}

	// Lazy per-section data loaders so opening Settings on Slow 4G NEVER fires 8 unrelated API calls!
	$effect(() => {
		if (!open) return;
		if (activePage === 'alerts') {
			untrack(() => void loadAlertsSettingsData(false));
		} else if (activePage === 'runtime' || activePage === 'environments') {
			untrack(() => void loadConnectionsSettingsData(false));
		}
	});

	let searchTerms = $derived(
		searchQuery
			.trim()
			.toLowerCase()
			.split(/\s+/)
			.filter(Boolean)
	);

	let matchingPages = $derived.by(() => {
		if (searchTerms.length === 0) return null;
		const hits: Array<{ id: SettingsPageId; label: string }> = [];
		for (const g of NAV_GROUPS) {
			for (const item of g.items) {
				const hay = `${item.label} ${item.keywords}`.toLowerCase();
				if (searchTerms.every((t) => hay.includes(t))) {
					hits.push({ id: item.id, label: item.label });
				}
			}
		}
		return hits;
	});

	let visiblePalettes = $derived(
		latticeSettings.allThemes.filter((t) => t.mode === (showLightThemes ? 'light' : 'dark'))
	);

	let appearanceChangedCount = $derived.by(() => {
		const d = latticeSettings.data;
		let n = 0;
		if (d.sidebarFilter !== DEFAULT_SETTINGS.sidebarFilter) n++;
		if (d.sidebarPeek) n++;
		if (d.agentMarks !== DEFAULT_SETTINGS.agentMarks) n++;
		if (d.statusIndicators !== DEFAULT_SETTINGS.statusIndicators) n++;
		if (d.fileFontSize !== DEFAULT_SETTINGS.fileFontSize) n++;
		if (d.workingStyle !== DEFAULT_SETTINGS.workingStyle) n++;
		return n;
	});

	function setThemeMode(mode: 'dark' | 'light' | 'system') {
		latticeSettings.update('themeMode', mode);
		const eff = latticeSettings.effectiveTheme;
		showLightThemes = eff === 'light';
		lattice.setTheme(eff);
	}

	function setTerminalSize(next: number) {
		const clamped = Math.max(9, Math.min(22, next));
		latticeSettings.update('terminalFontSize', clamped);
		lattice.setTerminalFontSize(clamped);
	}

	async function openFontBrowser(target: 'ui' | 'terminal' | 'chat') {
		fontBrowseTarget = target;
		fontBrowseFilter = '';
		if (installedFonts.length > 0) return;
		fontBrowseLoading = true;
		try {
			const q = (window as unknown as { queryLocalFonts?: () => Promise<Array<{ family: string }>> })
				.queryLocalFonts;
			if (typeof q === 'function') {
				const list = await q();
				const uniq = Array.from(new Set(list.map((f) => f.family).filter(Boolean))).sort();
				installedFonts = uniq.length > 0 ? uniq : FALLBACK_FONTS;
			} else {
				installedFonts = FALLBACK_FONTS;
			}
		} catch {
			installedFonts = FALLBACK_FONTS;
		} finally {
			fontBrowseLoading = false;
		}
	}

	function pickBrowsedFont(family: string) {
		const quoted = /\s/.test(family) ? `"${family}"` : family;
		if (fontBrowseTarget === 'ui') {
			latticeSettings.update('uiFontFamily', quoted);
		} else if (fontBrowseTarget === 'terminal') {
			latticeSettings.update('terminalFontFamily', `${quoted}, ui-monospace, monospace`);
		} else if (fontBrowseTarget === 'chat') {
			latticeSettings.update('chatFontFamily', `${quoted}, ui-monospace, monospace`);
		}
		fontBrowseTarget = null;
	}

	async function handleThemeFileSelect(e: Event) {
		const input = e.currentTarget as HTMLInputElement;
		const file = input.files?.[0];
		input.value = '';
		if (!file) return;
		if (file.size > 64 * 1024) {
			themeImportError = 'Theme file exceeds 64 KiB limit';
			return;
		}
		const text = await file.text();
		const res = latticeSettings.importCustomTheme(text);
		if (!res.ok) {
			themeImportError = res.error;
		} else {
			themeImportError = null;
			showLightThemes = res.theme.mode === 'light';
			lattice.showToast(`Imported theme "${res.theme.name}"`);
		}
	}

	function addQuickReply() {
		const v = newQuickReply.trim().slice(0, 200);
		if (!v) return;
		const next = [...latticeSettings.data.quickReplies, v].slice(0, 12);
		latticeSettings.update('quickReplies', next);
		newQuickReply = '';
	}

	function removeQuickReply(idx: number) {
		const next = latticeSettings.data.quickReplies.filter((_, i) => i !== idx);
		latticeSettings.update('quickReplies', next);
	}

	async function sendTestNotification() {
		if (typeof Notification !== 'undefined' && Notification.permission === 'default') {
			try {
				await Notification.requestPermission();
			} catch {
				/* ignore */
			}
		}
		if (latticeSettings.data.alertSound) {
			latticeSettings.playAlertPreviewChime();
		}
		if (typeof Notification !== 'undefined' && Notification.permission === 'granted') {
			new Notification('Lattice test alert', { body: 'Desktop notifications are working.' });
		}
		lattice.showToast('Sent test notification');
	}

	async function saveWebhook() {
		webhookSaving = true;
		webhookStatus = null;
		try {
			const res = await fetch('/api/alerts/webhook', {
				method: 'PUT',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({
					kind: webhookKind,
					url: webhookKind === 'telegram' ? '' : webhookUrl,
					token: webhookKind === 'telegram' ? webhookUrl : '',
					chat_id: webhookChatId,
					events: webhookEvents,
					include_link: webhookIncludeLink
				})
			});
			const body = await res.json().catch(() => ({}));
			if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
			webhookConfigured = Boolean(body.configured);
			webhookUrl = '';
			webhookStatus = 'Saved webhook settings';
		} catch (err) {
			webhookStatus = err instanceof Error ? err.message : 'Failed to save webhook';
		} finally {
			webhookSaving = false;
		}
	}

	async function testWebhook() {
		webhookTesting = true;
		webhookStatus = null;
		try {
			const res = await fetch('/api/alerts/webhook/test', { method: 'POST' });
			const body = await res.json().catch(() => ({}));
			if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
			webhookStatus = 'Test alert delivered';
		} catch (err) {
			webhookStatus = err instanceof Error ? err.message : 'Test failed';
		} finally {
			webhookTesting = false;
		}
	}

	function handleShortcutRecordKey(e: KeyboardEvent) {
		if (!recordingShortcutId) return;
		e.preventDefault();
		e.stopPropagation();
		if (e.key === 'Escape') {
			recordingShortcutId = null;
			return;
		}
		const chord = formatRecordedChord(e);
		if (!chord) return;
		latticeSettings.update('shortcutOverrides', {
			...latticeSettings.data.shortcutOverrides,
			[recordingShortcutId]: chord
		});
		recordingShortcutId = null;
	}

	async function saveNetworkPorts(e: Event) {
		e.preventDefault();
		netSaving = true;
		netNotice = null;
		try {
			const res = await lattice.saveNetworkSettings({
				listen_port: Number(netListenPort) || 3478,
				default_remote_port: Number(netRemotePort) || 3478,
				auto_remove_offline_enabled: netAutoRemoveEnabled,
				auto_remove_offline_hours: Number(netAutoRemoveHours) || 96
			});
			netNotice = res.restart_required
				? 'Saved. Restart Lattice Web UI to listen on the new port.'
				: 'Network & auto-cleanup settings saved.';
		} catch (err) {
			netNotice = err instanceof Error ? err.message : 'Failed to save network settings';
		} finally {
			netSaving = false;
		}
	}

	async function handleAddComputer(e: Event) {
		e.preventDefault();
		addError = null;
		const rawTarget = addTarget.trim();
		const target =
			addMode === 'tailcat'
				? (rawTarget.match(/(tc[A-Za-z0-9_-]+)/)?.[1] ?? rawTarget)
				: rawTarget;
		const label =
			addLabel.trim() ||
			(addMode === 'ssh' ? target.split('@').pop()?.split(':')[0] || '' : `host-${target.slice(-6)}`);
		if (!label || !target) {
			addError = 'Address is required';
			return;
		}
		const uploadedCount = [addMtlsCaPem, addMtlsCertPem, addMtlsKeyPem].filter((v) => v.trim().length > 0).length;
		if (addMtlsEnabled && uploadedCount > 0 && uploadedCount < 3) {
			addError = 'Upload all 3 PEM files (CA, client cert, client key) or clear partial files';
			return;
		}
		const parsedMtlsPort = addMtlsPort.trim() ? Number(addMtlsPort.trim()) : null;
		if (
			addMtlsEnabled &&
			addMtlsPort.trim() &&
			(!Number.isInteger(parsedMtlsPort) || (parsedMtlsPort as number) < 1024 || (parsedMtlsPort as number) > 65535 || parsedMtlsPort === 22)
		) {
			addError = 'mTLS port must be between 1024 and 65535 (not 22)';
			return;
		}
		let resolvedDerpServer = addDerpServer.trim();
		if (addMode === 'tailcat' && addCustomDerp && !resolvedDerpServer && !addDerpDraftEndpoint.trim()) {
			addError = 'Enter a custom DERP URL or turn Custom DERP off for public relays';
			return;
		}
		addBusy = true;
		try {
			// Round 3: Auto-save unsaved DERP URL on Connect so users never need an extra "Save server" click!
			if (addMode === 'tailcat' && addCustomDerp && !resolvedDerpServer && addDerpDraftEndpoint.trim()) {
				const rawUrl = addDerpDraftEndpoint.trim();
				const u = new URL(/^https?:\/\//i.test(rawUrl) ? rawUrl : `https://${rawUrl}`);
				const host = u.hostname.replace(/^\[|\]$/g, '');
				const port = u.port ? Number(u.port) : 443;
				const isMap = u.pathname && u.pathname !== '/' && u.pathname.endsWith('.json');
				const parsedPath = !isMap && u.pathname && u.pathname !== '/' ? u.pathname : undefined;
				const srvName = addDerpDraftName.trim() || host;
				const updatedDerp = await lattice.upsertPrivateDerpServer({
					name: srvName,
					hostname: isMap ? undefined : host,
					derp_map_url: isMap ? u.toString() : undefined,
					derp_port: port,
					derp_path: addDerpDraftDerpPath.trim() || parsedPath || undefined,
					auth_key: addDerpDraftAuthKey.trim() || undefined,
					auth_header: addDerpDraftAuthHeader.trim() || undefined,
					region_id: Number(addDerpDraftRegionId) || 901,
					cert_sha256: addDerpDraftCertPin.trim() || undefined,
					ca_pem: addDerpDraftCaPem.trim() || undefined,
					client_cert_pem: addDerpDraftClientCertPem.trim() || undefined,
					client_key_pem: addDerpDraftClientKeyPem.trim() || undefined,
					allow_private_ip: addDerpDraftAllowPrivate
				});
				const savedSrv =
					updatedDerp.servers.find((s) => s.name === srvName) ??
					updatedDerp.servers[updatedDerp.servers.length - 1];
				if (savedSrv) resolvedDerpServer = savedSrv.id;
			}
			await lattice.addComputer(addMode, label, target, Number(addRemotePort) || 3478, {
				...(addMode === 'tailcat'
					? {
							derp_mode: addCustomDerp ? 'private' : 'public',
							derp_server: addCustomDerp ? resolvedDerpServer : null
						}
					: {}),
				mtls: addMtlsEnabled,
				mtls_required: addMtlsEnabled ? addMtlsRequired : false,
				mtls_port: addMtlsEnabled ? parsedMtlsPort : null,
				mtls_server_name: addMtlsEnabled && addMtlsServerName.trim() ? addMtlsServerName.trim() : null,
				mtls_fingerprint: addMtlsEnabled && addMtlsFingerprint.trim() ? addMtlsFingerprint.trim() : null,
				mtls_certs:
					addMtlsEnabled && uploadedCount === 3
						? { ca_pem: addMtlsCaPem, cert_pem: addMtlsCertPem, key_pem: addMtlsKeyPem }
						: null
			});
			addLabel = '';
			addTarget = '';
			addCustomDerp = false;
			addDerpServer = '';
			addDerpPrefill = '';
			addDerpDraftEndpoint = '';
			addDerpDraftName = '';
			addDerpDraftAuthKey = '';
			addDerpDraftAuthHeader = '';
			addDerpDraftDerpPath = '';
			addDerpDraftCaPem = '';
			addDerpDraftCertPin = '';
			addDerpDraftClientCertPem = '';
			addDerpDraftClientKeyPem = '';
			addDerpDraftRegionId = '901';
			addDerpDraftAllowPrivate = false;
			lastInspectedAddAddr = '';
			lastDecodedSuperBundle = '';
			addMtlsEnabled = false;
			addMtlsRequired = true;
			addMtlsPort = '';
			addMtlsServerName = '';
			addMtlsFingerprint = '';
			addMtlsCaPem = '';
			addMtlsCertPem = '';
			addMtlsKeyPem = '';
			showAddForm = false;
			void loadLiveSettingsData();
		} catch (err) {
			addError = err instanceof Error ? err.message : 'Failed to add computer';
		} finally {
			addBusy = false;
		}
	}

	async function toggleHostTailcat(connect: boolean, regenerate = false) {
		hostTailcatLoading = true;
		try {
			const res = await fetch(
				connect ? '/api/tailcat/host/connect' : '/api/tailcat/host/disconnect',
				{
					method: 'POST',
					headers: { 'content-type': 'application/json' },
					body: JSON.stringify(connect ? { regenerate } : {})
				}
			);
			if (res.ok) hostTailcat = await res.json();
		} finally {
			hostTailcatLoading = false;
		}
	}

	function toggleMachineInSidebar(id: string) {
		const cur = latticeSettings.data.hiddenMachines;
		const hidden = cur.includes(id);
		if (!hidden) {
			const remainingVisible = lattice.computers.filter(
				(c) => c.id !== id && !cur.includes(c.id)
			);
			if (remainingVisible.length === 0) {
				lattice.showToast('At least one computer must remain visible');
				return;
			}
		}
		const next = hidden ? cur.filter((x) => x !== id) : [...cur, id];
		latticeSettings.update('hiddenMachines', next);
	}

	function toggleUsageProviderVisibility(providerId: string) {
		const cur = latticeSettings.data.hiddenUsageProviders || [];
		const hidden = cur.includes(providerId);
		const next = hidden ? cur.filter((x) => x !== providerId) : [...cur, providerId];
		latticeSettings.update('hiddenUsageProviders', next);
	}

	function toggleAlertPc(id: string) {
		const cur = latticeSettings.data.alertPcsOff;
		const off = cur.includes(id);
		const next = off ? cur.filter((x) => x !== id) : [...cur, id];
		latticeSettings.update('alertPcsOff', next);
	}

	function copyText(text: string, label = 'Copied') {
		void navigator.clipboard?.writeText(text).then(() => lattice.showToast(label));
	}
</script>

<svelte:window onkeydown={recordingShortcutId ? handleShortcutRecordKey : undefined} />

{#if open}
	<!-- Backdrop -->
	<div
		bind:this={backdropEl}
		role="presentation"
		class="fixed inset-0 z-50 flex items-end justify-center bg-black/65 p-0 backdrop-blur-[2px] sm:items-center sm:p-3"
		onclick={(e) => {
			if (e.target === e.currentTarget) onClose();
		}}
		data-settings-modal-backdrop
	>
		<!-- Ovis-parity Responsive Settings Dialog (Bottom Sheet + 2-level stack on mobile, 2-col modal on desktop) -->
		<div
			bind:this={dialogEl}
			role="dialog"
			aria-modal="true"
			aria-label={showingDetailPane && isNarrow ? currentPageLabel : 'Settings'}
			data-settings-modal
			data-settings-mobile-view={isNarrow ? (mobileDetailOpen ? 'detail' : 'list') : 'desktop'}
			class="flex h-[92dvh] w-full flex-col overflow-hidden rounded-t-2xl border-t border-border-strong bg-canvas text-ink shadow-[0_24px_80px_rgba(0,0,0,0.55)] sm:h-[min(86vh,720px)] sm:w-[min(95vw,920px)] sm:flex-row sm:rounded-xl sm:border"
		>
			<!-- Mobile Sheet Grab Handle -->
			{#if isNarrow}
				<div class="flex shrink-0 justify-center bg-canvas pt-2 pb-0.5" aria-hidden="true">
					<span class="h-1 w-9 rounded-full bg-border-strong/80"></span>
				</div>
			{/if}

			<!-- Mobile Header (shared across Root List and Detail View, matching Ovis) -->
			{#if isNarrow}
				<header
					data-settings-mobile-header
					class="flex h-13 shrink-0 items-center justify-between gap-2 border-b border-border-subtle bg-canvas px-3"
				>
					<div class="flex min-w-0 flex-1 items-center gap-1.5">
						{#if mobileDetailOpen}
							<button
								type="button"
								onclick={goBackToMobileList}
								data-settings-back
								aria-label="Back to settings"
								title="Back to settings"
								class="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg text-ink-muted transition-colors hover:bg-hover hover:text-ink active:bg-hover"
							>
								<ArrowLeft class="h-5 w-5" />
							</button>
							<h2
								class="truncate text-[16.5px] font-semibold tracking-tight text-ink"
								data-settings-page-title
							>
								{currentPageLabel}
							</h2>
						{:else}
							<h2
								class="pl-1.5 text-[17px] font-semibold tracking-tight text-ink"
								data-settings-page-title
							>
								Settings
							</h2>
						{/if}
					</div>
					<button
						type="button"
						onclick={onClose}
						data-settings-close
						class="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg text-ink-muted transition-colors hover:bg-hover hover:text-ink active:bg-hover"
						aria-label="Close settings"
					>
						<X class="h-5 w-5" />
					</button>
				</header>
			{/if}

			<!-- Navigation Rail (Desktop Left Rail OR Mobile Root Grouped Card List) -->
			{#if !isNarrow || showingMobileList}
				<nav
					aria-label="Settings sections"
					data-settings-nav-container
					class={isNarrow
						? 'flex min-h-0 flex-1 flex-col overflow-y-auto overscroll-contain bg-canvas px-4 pt-3.5 pb-[max(1.5rem,env(safe-area-inset-bottom))]'
						: 'flex w-[224px] shrink-0 flex-col border-r border-border-subtle bg-panel'}
					style={isNarrow ? '-webkit-overflow-scrolling: touch;' : undefined}
				>
					<div class={isNarrow ? 'mb-3.5' : 'px-4 pt-4 pb-2.5'}>
						{#if !isNarrow}
							<h2 class="text-[15px] font-semibold tracking-tight text-ink">Settings</h2>
						{/if}
						<div class="relative {isNarrow ? '' : 'mt-2.5'}">
							<Search
								class="pointer-events-none absolute top-1/2 -translate-y-1/2 text-ink-dim {isNarrow
									? 'left-3.5 h-4 w-4'
									: 'left-2.5 h-3.5 w-3.5'}"
							/>
							<input
								type="text"
								bind:value={searchQuery}
								placeholder="Search settings"
								data-settings-search
								class={isNarrow
									? 'h-11 w-full rounded-xl border border-border-strong bg-panel/75 pr-9 pl-10 text-[15px] text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none'
									: 'h-8 w-full rounded-lg border border-border-strong bg-canvas/80 pr-7 pl-8 text-[12px] text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none'}
							/>
							{#if searchQuery}
								<button
									type="button"
									onclick={() => (searchQuery = '')}
									class="absolute top-1/2 -translate-y-1/2 text-ink-dim hover:text-ink {isNarrow
										? 'right-2.5 flex h-7 w-7 items-center justify-center rounded-md'
										: 'right-2'}"
									aria-label="Clear search"
								>
									<X class={isNarrow ? 'h-4 w-4' : 'h-3 w-3'} />
								</button>
							{/if}
						</div>
					</div>

					<div class={isNarrow ? 'flex flex-col gap-4' : 'flex-1 overflow-y-auto px-2.5 pb-4'}>
						{#if matchingPages && matchingPages.length === 0}
							<div class="rounded-xl border border-border-subtle bg-panel/60 px-4 py-6 text-center text-[13px] text-ink-dim">
								No settings match "{searchQuery.trim()}".
							</div>
						{/if}
						{#each NAV_GROUPS as group, gi (group.id)}
							{@const visibleItems = matchingPages
								? group.items.filter((it) => matchingPages.some((m) => m.id === it.id))
								: group.items}
							{#if visibleItems.length > 0}
								<div class={isNarrow ? 'flex flex-col gap-1.5' : ''}>
									{#if group.heading}
										<div
											class={isNarrow
												? 'px-1 text-[12px] font-medium text-ink-dim'
												: 'mt-3.5 mb-1 px-2.5 text-[11px] font-medium text-ink-dim'}
										>
											{group.heading}
										</div>
									{:else if gi > 0 && !isNarrow}
										<div class="my-2.5 border-t border-border-subtle"></div>
									{/if}
									<div
										class={isNarrow
											? 'divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/75'
											: 'flex flex-col gap-0.5'}
									>
										{#each visibleItems as item (item.id)}
											{@const selected = !isNarrow && activePage === item.id}
											<button
												type="button"
												onclick={() => openSettingsPage(item.id)}
												data-settings-nav={item.id}
												class={isNarrow
													? 'flex min-h-[48px] w-full items-center gap-3 px-4 py-2.5 text-left text-[15px] font-normal text-ink transition-colors active:bg-hover'
													: `flex h-8 w-full items-center gap-2.5 rounded-lg px-2.5 text-left text-[12.5px] transition-colors ${
															selected
																? 'bg-hover font-medium text-ink'
																: 'text-ink-muted hover:bg-hover/60 hover:text-ink'
														}`}
											>
												{#if item.id === 'appearance'}
													<Palette class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'chat'}
													<MessageSquare class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'terminal'}
													<Terminal class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'alerts'}
													<Bell class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'shortcuts'}
													<Keyboard class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'agents'}
													<Bot class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'permissions'}
													<ShieldCheck class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'models'}
													<Cpu class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'usage'}
													<Gauge class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'runtime'}
													<Layers class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'environments'}
													<Server class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'mesh-policies'}
													<Lock class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else if item.id === 'experimental'}
													<FlaskConical class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{:else}
													<Info class="{isNarrow ? 'h-[18px] w-[18px]' : 'h-4 w-4'} shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
												{/if}
												<span class="min-w-0 flex-1 truncate">{item.label}</span>
												{#if item.id === 'mesh-policies' && restrictedMachineCount > 0}
													<span class="shrink-0 rounded-full border border-status-warn/45 bg-status-warn/15 px-1.5 py-0.2 font-mono text-[10px] font-medium text-status-warn">
														{restrictedMachineCount}
													</span>
												{/if}
												{#if isNarrow}
													<ChevronRight class="h-4 w-4 shrink-0 text-ink-dim" aria-hidden="true" />
												{/if}
											</button>
										{/each}
									</div>
								</div>
							{/if}
						{/each}
					</div>
				</nav>
			{/if}

			<!-- Right Content Pane (Always visible on desktop; full-width Detail View on mobile) -->
			{#if showingDetailPane}
			<div class="flex min-h-0 min-w-0 flex-1 flex-col bg-canvas">
				<!-- Desktop Content Header -->
				{#if !isNarrow}
					<header class="flex h-13 shrink-0 items-center justify-between border-b border-border-subtle px-6">
						<h3 class="text-[15px] font-semibold text-ink" data-settings-page-title>
							{currentPageLabel}
						</h3>
						<button
							type="button"
							onclick={onClose}
							data-settings-close
							class="flex h-7 w-7 items-center justify-center rounded-md text-ink-muted transition-colors hover:bg-hover hover:text-ink"
							aria-label="Close settings"
						>
							<X class="h-4 w-4" />
						</button>
					</header>
				{/if}

				{#if latticeSettings.saveError}
					<div class="flex items-center justify-between gap-2 border-b border-border-subtle bg-elevated px-4 py-2 text-xs text-ink-muted sm:px-6">
						<span class="min-w-0 truncate">Could not sync preferences: {latticeSettings.saveError}</span>
						<button
							type="button"
							onclick={() => void latticeSettings.pushSharedPreferences()}
							class="shrink-0 rounded border border-border-strong px-2 py-0.5 text-[11px] text-ink hover:bg-hover"
						>
							Retry
						</button>
					</div>
				{/if}

				<!-- Scrollable Page Body -->
				<div
					bind:this={bodyScrollEl}
					class="min-h-0 flex-1 overflow-y-auto overscroll-contain px-4 py-4 pb-[max(1.5rem,env(safe-area-inset-bottom))] sm:px-6 sm:py-5"
					style="-webkit-overflow-scrolling: touch;"
					data-settings-body
				>
					{#if activePage === 'appearance'}
						<div class="flex flex-col gap-4">
							<!-- Theme & Palette Group (Ovis-parity stacked mobile cards + horizontal palette strip) -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex flex-col gap-2.5 border-b border-border-subtle px-4 py-3 sm:flex-row sm:items-center sm:justify-between sm:gap-4">
									<div class="flex items-center gap-2">
										<Palette class="h-4 w-4 shrink-0 text-ink-dim sm:hidden" />
										<span class="text-[13.5px] font-medium text-ink sm:text-[13px]">Theme</span>
										{#if latticeSettings.data.themeMode !== DEFAULT_SETTINGS.themeMode}
											<button
												type="button"
												onclick={() => setThemeMode(DEFAULT_SETTINGS.themeMode)}
												title="Reset theme mode"
												aria-label="Reset theme mode"
												class="flex h-6 w-6 items-center justify-center rounded-md text-ink-dim hover:bg-hover hover:text-ink"
											>
												<RotateCcw class="h-3.5 w-3.5" />
											</button>
										{/if}
									</div>
									<div class="grid w-full grid-cols-3 rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12.5px] sm:inline-flex sm:w-auto sm:text-[12px]">
										{#each (['dark', 'light', 'system'] as const) as m (m)}
											<button
												type="button"
												onclick={() => setThemeMode(m)}
												data-theme-mode={m}
												class="min-h-[36px] rounded-md px-3 py-1.5 capitalize transition-colors sm:min-h-0 sm:py-1 {latticeSettings.data.themeMode === m
													? 'bg-elevated font-medium text-ink shadow-xs'
													: 'text-ink-muted hover:text-ink'}"
											>
												{m}
											</button>
										{/each}
									</div>
								</div>

								<!-- Palette Cards (Horizontal snap-scroll strip on mobile with arrow, 4-col grid on desktop) -->
								<div class="border-b border-border-subtle px-4 py-3">
									<div class="mb-2.5 flex items-center justify-between gap-2">
										<div class="flex items-center gap-2">
											<span class="text-[13px] font-medium text-ink sm:text-[12.5px] sm:font-normal sm:text-ink-muted">
												{showLightThemes ? 'Light theme' : 'Dark theme'}
											</span>
											{#if (showLightThemes ? latticeSettings.data.lightTheme !== DEFAULT_SETTINGS.lightTheme : latticeSettings.data.darkTheme !== DEFAULT_SETTINGS.darkTheme)}
												<button
													type="button"
													onclick={() =>
														latticeSettings.pickPalette(
															showLightThemes
																? DEFAULT_SETTINGS.lightTheme
																: DEFAULT_SETTINGS.darkTheme
														)}
													title="Reset palette"
													aria-label="Reset palette"
													class="flex h-6 w-6 items-center justify-center rounded-md text-ink-dim hover:bg-hover hover:text-ink"
												>
													<RotateCcw class="h-3.5 w-3.5" />
												</button>
											{/if}
										</div>
										<button
											type="button"
											onclick={() => (showLightThemes = !showLightThemes)}
											class="text-[12px] text-ink-muted underline-offset-2 hover:text-ink hover:underline sm:text-[11.5px]"
										>
											{showLightThemes ? 'Show dark themes' : 'Show light themes'}
										</button>
									</div>
									<div class="relative min-w-0">
										<div
											bind:this={paletteStripEl}
											onscroll={measurePaletteStrip}
											data-sheet-no-drag
											class="flex snap-x snap-proximity gap-2.5 overflow-x-auto pb-1 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden sm:grid sm:grid-cols-4 sm:gap-2 sm:overflow-visible sm:pb-0"
											role="radiogroup"
											aria-label="Color palette"
										>
											{#each visiblePalettes as pal (pal.id)}
												{@const isPicked =
													(showLightThemes
														? latticeSettings.data.lightTheme
														: latticeSettings.data.darkTheme) === pal.id}
												<button
													type="button"
													role="radio"
													aria-checked={isPicked}
													onclick={() => {
														latticeSettings.pickPalette(pal.id);
														if (showLightThemes && latticeSettings.effectiveTheme !== 'light') {
															setThemeMode('light');
														} else if (!showLightThemes && latticeSettings.effectiveTheme !== 'dark') {
															setThemeMode('dark');
														}
													}}
													data-palette-card={pal.id}
													class="flex w-[114px] shrink-0 snap-start flex-col gap-1.5 rounded-xl border p-2 text-left transition-all sm:w-auto sm:rounded-lg {isPicked
														? 'border-ink bg-elevated'
														: 'border-border-subtle bg-canvas/50 hover:border-border-strong'}"
												>
													<div
														class="relative flex h-12 w-full overflow-hidden rounded-md border sm:h-9 sm:rounded"
														style="background:{pal.canvas}; border-color:{pal.border};"
													>
														<div class="w-4 shrink-0 border-r" style="background:{pal.panel}; border-color:{pal.borderSubtle};"></div>
														<div class="flex flex-1 flex-col justify-center gap-1 px-1.5">
															<div class="h-1.5 w-3/4 rounded-full" style="background:{pal.ink}; opacity:0.85;"></div>
															<div class="h-1 w-1/2 rounded-full" style="background:{pal.accent};"></div>
														</div>
														<span
															class="absolute right-1.5 bottom-1.5 h-2 w-2 rounded-full"
															style="background:{pal.accent};"
														></span>
													</div>
													<div class="flex items-center justify-between gap-1">
														<span class="truncate text-[11.5px] font-medium text-ink sm:text-[11px]">{pal.name}</span>
														{#if isPicked}
															<Check class="h-3 w-3 shrink-0 text-ink" />
														{/if}
													</div>
												</button>
											{/each}
										</div>
										{#if isNarrow && paletteCanScrollLeft}
											<button
												type="button"
												onclick={() => scrollPaletteStrip(-1)}
												aria-label="Scroll earlier themes"
												class="absolute top-[30px] -left-2 z-10 flex h-7 w-7 -translate-y-1/2 items-center justify-center rounded-full border border-border-strong bg-elevated text-ink shadow-md"
											>
												<ChevronLeft class="h-4 w-4" />
											</button>
										{/if}
										{#if isNarrow && paletteCanScrollRight}
											<button
												type="button"
												onclick={() => scrollPaletteStrip(1)}
												aria-label="Scroll more themes"
												class="absolute top-[30px] -right-2 z-10 flex h-7 w-7 -translate-y-1/2 items-center justify-center rounded-full border border-border-strong bg-elevated text-ink shadow-md"
											>
												<ChevronRight class="h-4 w-4" />
											</button>
										{/if}
									</div>
									<!-- Custom Base16 / JSON theme import -->
									<div class="mt-3 flex items-center justify-between gap-2 border-t border-border-subtle/70 pt-2.5">
										<input
											bind:this={themeFileInput}
											type="file"
											accept=".json"
											class="hidden"
											onchange={handleThemeFileSelect}
										/>
										<span class="text-[12px] text-ink-dim sm:text-[11.5px]">Theme file (JSON / Base16)</span>
										<button
											type="button"
											onclick={() => themeFileInput?.click()}
											class="inline-flex min-h-[34px] shrink-0 items-center gap-1.5 rounded-lg border border-border-strong bg-canvas px-3 py-1 text-[12px] text-ink hover:bg-hover sm:min-h-0 sm:rounded-md sm:px-2.5 sm:text-[11.5px]"
										>
											<Upload class="h-3 w-3" />
											Import
										</button>
									</div>
									{#if themeImportError}
										<p class="mt-1 text-[11px] text-ink-muted">{themeImportError}</p>
									{/if}
									{#if latticeSettings.data.customThemes.length > 0}
										<div class="mt-2 flex flex-wrap gap-1.5">
											{#each latticeSettings.data.customThemes as ct (ct.id)}
												<span class="inline-flex items-center gap-1 rounded border border-border-subtle bg-canvas px-2 py-0.5 text-[11px] text-ink-muted">
													{ct.name}
													<button
														type="button"
														onclick={() => latticeSettings.removeCustomTheme(ct.id)}
														class="hover:text-ink"
														aria-label="Remove {ct.name}"
													>
														<Trash2 class="h-2.5 w-2.5" />
													</button>
												</span>
											{/each}
										</div>
									{/if}
								</div>
							</div>

							<!-- Typography Group -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between gap-4 border-b border-border-subtle px-4 py-3 sm:py-2.5">
									<span class="text-[13.5px] font-medium text-ink sm:text-[13px]">Interface font size</span>
									<div class="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-canvas px-1 py-0.5">
										<button
											type="button"
											onclick={() => latticeSettings.update('uiFontSize', Math.max(9, latticeSettings.data.uiFontSize - 1))}
											class="flex h-8 w-8 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink sm:h-6 sm:w-6"
											aria-label="Decrease interface font size"
										>
											<Minus class="h-3.5 w-3.5" />
										</button>
										<span class="min-w-11 text-center font-mono text-[12px] text-ink">{latticeSettings.data.uiFontSize}px</span>
										<button
											type="button"
											onclick={() => latticeSettings.update('uiFontSize', Math.min(20, latticeSettings.data.uiFontSize + 1))}
											class="flex h-8 w-8 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink sm:h-6 sm:w-6"
											aria-label="Increase interface font size"
										>
											<Plus class="h-3.5 w-3.5" />
										</button>
									</div>
								</div>

								<div class="flex flex-col gap-2 border-b border-border-subtle px-4 py-3 sm:flex-row sm:items-center sm:justify-between sm:gap-4 sm:py-2.5">
									<span class="text-[13.5px] font-medium text-ink sm:text-[13px]">Interface font</span>
									<div class="flex w-full items-center gap-2 sm:w-auto">
										<select
											value={latticeSettings.data.uiFontFamily}
											onchange={(e) => latticeSettings.update('uiFontFamily', e.currentTarget.value)}
											class="h-10 min-w-0 flex-1 rounded-lg border border-border-strong bg-canvas px-2.5 text-[13px] text-ink focus:outline-none sm:h-8 sm:flex-none sm:text-[12.5px]"
										>
											<option value="">Default (Geist)</option>
											<option value="system-ui">System</option>
											<option value='"Noto Sans", sans-serif'>Noto Sans</option>
											<option value="Inter, sans-serif">Inter</option>
										</select>
										<button
											type="button"
											onclick={() => void openFontBrowser('ui')}
											class="inline-flex h-10 shrink-0 items-center gap-1 rounded-lg border border-border-strong bg-canvas px-3 text-[12.5px] text-ink-muted hover:bg-hover hover:text-ink sm:h-8 sm:px-2.5 sm:text-[12px]"
										>
											<Search class="h-3.5 w-3.5 sm:h-3 sm:w-3" />
											Browse
										</button>
									</div>
								</div>

								<div class="flex flex-col gap-2 px-4 py-3 sm:flex-row sm:flex-wrap sm:items-center sm:justify-between sm:gap-3 sm:py-2.5">
									<span class="text-[13.5px] font-medium text-ink sm:text-[13px]">Terminal font</span>
									<div class="flex w-full flex-wrap items-center gap-2 sm:w-auto sm:gap-1.5">
										<input
											type="text"
											value={latticeSettings.data.terminalFontFamily}
											onchange={(e) => latticeSettings.update('terminalFontFamily', e.currentTarget.value)}
											class="h-10 min-w-0 flex-1 rounded-lg border border-border-strong bg-canvas px-2.5 font-mono text-[12px] text-ink focus:outline-none sm:h-8 sm:w-44 sm:flex-none sm:text-[11.5px]"
										/>
										<button
											type="button"
											onclick={() => void openFontBrowser('terminal')}
											class="inline-flex h-10 shrink-0 items-center gap-1 rounded-lg border border-border-strong bg-canvas px-3 text-[12.5px] text-ink-muted hover:bg-hover hover:text-ink sm:h-8 sm:px-2.5 sm:text-[12px]"
										>
											<Search class="h-3.5 w-3.5 sm:h-3 sm:w-3" />
											Browse
										</button>
										<div class="inline-flex shrink-0 items-center gap-0.5 rounded-lg border border-border-subtle bg-canvas px-1 py-0.5">
											<button
												type="button"
												onclick={() => setTerminalSize(latticeSettings.data.terminalFontSize - 1)}
												class="flex h-8 w-8 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink sm:h-6 sm:w-6"
												aria-label="Decrease terminal font size"
											>
												<Minus class="h-3.5 w-3.5" />
											</button>
											<span class="min-w-10 text-center font-mono text-[12px] text-ink">{latticeSettings.data.terminalFontSize}px</span>
											<button
												type="button"
												onclick={() => setTerminalSize(latticeSettings.data.terminalFontSize + 1)}
												class="flex h-8 w-8 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink sm:h-6 sm:w-6"
												aria-label="Increase terminal font size"
											>
												<Plus class="h-3.5 w-3.5" />
											</button>
										</div>
									</div>
								</div>

								{#if fontBrowseTarget}
									<div class="border-t border-border-subtle bg-canvas/90 px-4 py-3">
										<div class="mb-2 flex items-center justify-between gap-2">
											<input
												type="text"
												bind:value={fontBrowseFilter}
												placeholder="Filter installed fonts…"
												class="h-7 flex-1 rounded border border-border-strong bg-panel px-2 text-xs text-ink focus:outline-none"
											/>
											<button
												type="button"
												onclick={() => (fontBrowseTarget = null)}
												class="text-xs text-ink-dim hover:text-ink"
											>
												Close
											</button>
										</div>
										{#if fontBrowseLoading}
											<p class="text-xs text-ink-dim">Reading fonts…</p>
										{:else}
											<div class="flex max-h-32 flex-wrap gap-1.5 overflow-y-auto">
												{#each installedFonts.filter((f) => !fontBrowseFilter || f.toLowerCase().includes(fontBrowseFilter.toLowerCase())).slice(0, 48) as f (f)}
													<button
														type="button"
														onclick={() => pickBrowsedFont(f)}
														class="rounded border border-border-subtle bg-panel px-2 py-0.5 text-[11.5px] text-ink-muted hover:border-border-strong hover:text-ink"
														style="font-family: '{f}', monospace;"
													>
														{f}
													</button>
												{/each}
											</div>
										{/if}
									</div>
								{/if}
							</div>

							<!-- Density -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex flex-col gap-2 px-4 py-3 sm:flex-row sm:items-center sm:justify-between sm:gap-4 sm:py-2.5">
									<span class="text-[13.5px] font-medium text-ink sm:text-[13px]">Density</span>
									<div class="grid w-full grid-cols-2 rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12.5px] sm:inline-flex sm:w-auto sm:text-[12px]">
										{#each (['comfortable', 'compact'] as const) as d (d)}
											<button
												type="button"
												onclick={() => latticeSettings.update('density', d)}
												data-density-btn={d}
												class="min-h-[36px] rounded-md px-3 py-1.5 capitalize transition-colors sm:min-h-0 sm:py-1 {latticeSettings.data.density === d
													? 'bg-elevated font-medium text-ink'
													: 'text-ink-muted hover:text-ink'}"
											>
												{d}
											</button>
										{/each}
									</div>
								</div>
							</div>

							<!-- Sidebar Rows & Agents Order -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex flex-col gap-2 border-b border-border-subtle px-4 py-3 sm:flex-row sm:items-center sm:justify-between sm:gap-4 sm:py-2.5">
									<span class="text-[13.5px] font-medium text-ink sm:text-[13px]">Sidebar rows</span>
									<div class="grid w-full grid-cols-2 rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12.5px] sm:inline-flex sm:w-auto sm:text-[12px]">
										<button
											type="button"
											onclick={() => latticeSettings.update('sidebarRows', 'one')}
											class="min-h-[36px] rounded-md px-3 py-1.5 transition-colors sm:min-h-0 sm:py-1 {latticeSettings.data.sidebarRows === 'one'
												? 'bg-elevated font-medium text-ink'
												: 'text-ink-muted hover:text-ink'}"
										>
											One line
										</button>
										<button
											type="button"
											onclick={() => latticeSettings.update('sidebarRows', 'two')}
											class="min-h-[36px] rounded-md px-3 py-1.5 transition-colors sm:min-h-0 sm:py-1 {latticeSettings.data.sidebarRows === 'two'
												? 'bg-elevated font-medium text-ink'
												: 'text-ink-muted hover:text-ink'}"
										>
											Two lines
										</button>
									</div>
								</div>

								<div class="flex flex-col gap-2 px-4 py-3 sm:flex-row sm:flex-wrap sm:items-center sm:justify-between sm:gap-3 sm:py-2.5">
									<span class="text-[13.5px] font-medium text-ink sm:text-[13px]">Agents order</span>
									<div class="grid w-full grid-cols-2 gap-0.5 rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px] sm:inline-flex sm:w-auto sm:flex-wrap sm:text-[11.5px]">
										{#each ([['waiting', 'Waiting first'], ['workspace', 'Workspaces'], ['activity', 'Activity'], ['name', 'Name'], ['state', 'By state']] as const) as [val, lbl] (val)}
											<button
												type="button"
												onclick={() => latticeSettings.update('agentOrder', val)}
												class="min-h-[34px] rounded-md px-2.5 py-1 transition-colors sm:min-h-0 {latticeSettings.data.agentOrder === val
													? 'bg-elevated font-medium text-ink'
													: 'text-ink-muted hover:text-ink'}"
											>
												{lbl}
											</button>
										{/each}
									</div>
								</div>
							</div>

							<!-- More settings fold -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/50">
								<button
									type="button"
									onclick={() => (appearanceMoreOpen = !appearanceMoreOpen)}
									class="flex w-full items-center justify-between px-4 py-2.5 text-left text-[12.5px] font-medium text-ink-muted hover:text-ink"
								>
									<span class="flex items-center gap-1.5">
										{#if appearanceMoreOpen}
											<ChevronDown class="h-3.5 w-3.5" />
										{:else}
											<ChevronRight class="h-3.5 w-3.5" />
										{/if}
										More settings
									</span>
									{#if appearanceChangedCount > 0}
										<span class="rounded-full border border-border-subtle bg-canvas px-2 py-0.5 text-[10.5px] text-ink-dim">
											{appearanceChangedCount} changed
										</span>
									{/if}
								</button>
								{#if appearanceMoreOpen}
									<div class="divide-y divide-border-subtle border-t border-border-subtle">
										{#each ([
											['sidebarFilter', 'Show sidebar filter box'],
											['sidebarPeek', 'Show sidebar on hover when collapsed']
										] as const) as [key, label] (key)}
											<label class="flex cursor-pointer items-center justify-between px-4 py-2.5 text-[12.5px]">
												<span class="text-ink">{label}</span>
												<input
													type="checkbox"
													checked={Boolean(latticeSettings.data[key])}
													onchange={(e) => latticeSettings.update(key, e.currentTarget.checked)}
													data-setting-toggle={key}
													class="h-4 w-4 accent-ink"
												/>
											</label>
										{/each}
										<div class="flex flex-col gap-2 px-4 py-3 text-[12.5px] sm:flex-row sm:items-center sm:justify-between sm:py-2.5">
											<span class="text-ink">Agent logos</span>
											<div class="grid w-full grid-cols-2 rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px] sm:inline-flex sm:w-auto sm:text-[11.5px]">
												{#each ([['color', 'Color'], ['mono', 'Monochrome']] as const) as [v, l] (v)}
													<button
														type="button"
														onclick={() => latticeSettings.update('agentMarks', v)}
														data-agent-marks-btn={v}
														class="min-h-[34px] rounded-md px-2.5 py-1 sm:min-h-0 sm:py-0.5 {latticeSettings.data.agentMarks === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
													>
														{l}
													</button>
												{/each}
											</div>
										</div>
										<div class="flex flex-col gap-2 px-4 py-3 text-[12.5px] sm:flex-row sm:items-center sm:justify-between sm:py-2.5">
											<span class="text-ink">Status indicators</span>
											<div class="grid w-full grid-cols-3 rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px] sm:inline-flex sm:w-auto sm:text-[11.5px]">
												{#each (['classic', 'dots', 'symbols'] as const) as v (v)}
													<button
														type="button"
														onclick={() => latticeSettings.update('statusIndicators', v)}
														data-status-indicators-btn={v}
														class="min-h-[34px] rounded-md px-2.5 py-1 capitalize sm:min-h-0 sm:py-0.5 {latticeSettings.data.statusIndicators === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
													>
														{v}
													</button>
												{/each}
											</div>
										</div>
										<div class="flex flex-col gap-2 px-4 py-3 text-[12.5px] sm:flex-row sm:items-center sm:justify-between sm:py-2.5">
											<span class="text-ink">Working indicator</span>
											<div class="grid w-full grid-cols-4 rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px] sm:inline-flex sm:w-auto sm:text-[11.5px]">
												{#each (['wool', 'spark', 'minimal', 'dot'] as const) as v (v)}
													<button
														type="button"
														onclick={() => latticeSettings.update('workingStyle', v)}
														data-working-style-btn={v}
														class="min-h-[34px] rounded-md px-2 py-1 capitalize sm:min-h-0 sm:px-2.5 sm:py-0.5 {latticeSettings.data.workingStyle === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
													>
														{v}
													</button>
												{/each}
											</div>
										</div>
										<div class="flex items-center justify-between px-4 py-2.5 text-[12.5px]">
											<span class="text-ink">File explorer text size</span>
											<div class="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-canvas px-1 py-0.5">
												<button
													type="button"
													onclick={() => latticeSettings.update('fileFontSize', Math.max(9, latticeSettings.data.fileFontSize - 1))}
													class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:text-ink"
													aria-label="Decrease file explorer text size"
												>
													<Minus class="h-3 w-3" />
												</button>
												<span class="min-w-10 text-center font-mono text-[11.5px]">{latticeSettings.data.fileFontSize}px</span>
												<button
													type="button"
													onclick={() => latticeSettings.update('fileFontSize', Math.min(24, latticeSettings.data.fileFontSize + 1))}
													class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:text-ink"
													aria-label="Increase file explorer text size"
												>
													<Plus class="h-3 w-3" />
												</button>
											</div>
										</div>
									</div>
								{/if}
							</div>
						</div>
					{:else if activePage === 'terminal' || activePage === 'chat'}
						<div class="flex flex-col gap-4">
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex flex-col gap-2 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between">
									<span class="font-medium text-ink">Terminal drawing</span>
									<select
										value={latticeSettings.data.terminalRenderer}
										onchange={(e) => latticeSettings.update('terminalRenderer', e.currentTarget.value as typeof latticeSettings.data.terminalRenderer)}
										data-terminal-renderer-select
										class="h-10 w-full rounded-lg border border-border-strong bg-canvas px-2.5 text-[13px] text-ink focus:outline-none sm:h-8 sm:w-auto sm:text-[12.5px]"
									>
										<option value="auto">Auto (GPU WebGL2 with fallback)</option>
										<option value="webgl2">GPU (WebGL2)</option>
										<option value="dom">Page text (DOM)</option>
									</select>
								</div>
								<div class="flex flex-col gap-2 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between">
									<div class="flex items-center gap-1.5">
										<span class="font-medium text-ink">Terminal input mode</span>
										<InfoPopover
											title="Terminal input mode"
											items={[
												'Direct typing sends keystrokes straight to the PTY.',
												'Input line gives you a multi-line composer with history.'
											]}
										/>
									</div>
									<select
										value={latticeSettings.data.terminalInputMode}
										onchange={(e) => latticeSettings.update('terminalInputMode', e.currentTarget.value as 'direct' | 'line')}
										data-terminal-input-mode-select
										class="h-10 w-full rounded-lg border border-border-strong bg-canvas px-2.5 text-[13px] text-ink focus:outline-none sm:h-8 sm:w-auto sm:text-[12.5px]"
									>
										<option value="direct">Direct typing</option>
										<option value="line">Input line</option>
									</select>
								</div>
								<div class="flex items-center justify-between gap-3 px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Wheel scroll speed</span>
									<div class="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-canvas px-1 py-0.5">
										<button type="button" onclick={() => latticeSettings.update('terminalWheelSpeed', Math.max(1, latticeSettings.data.terminalWheelSpeed - 1))} aria-label="Decrease wheel scroll speed" class="flex h-8 w-8 items-center justify-center rounded text-ink-muted hover:text-ink sm:h-6 sm:w-6"><Minus class="h-3.5 w-3.5" /></button>
										<span class="min-w-9 text-center font-mono text-[12px]" data-wheel-speed-val>{latticeSettings.data.terminalWheelSpeed}×</span>
										<button type="button" onclick={() => latticeSettings.update('terminalWheelSpeed', Math.min(10, latticeSettings.data.terminalWheelSpeed + 1))} aria-label="Increase wheel scroll speed" class="flex h-8 w-8 items-center justify-center rounded text-ink-muted hover:text-ink sm:h-6 sm:w-6"><Plus class="h-3.5 w-3.5" /></button>
									</div>
								</div>
								<div class="flex flex-col gap-2 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between">
									<span class="font-medium text-ink">Scrollback buffer</span>
									<select
										value={latticeSettings.data.terminalScrollbackMb}
										onchange={(e) => latticeSettings.update('terminalScrollbackMb', Number(e.currentTarget.value) as typeof latticeSettings.data.terminalScrollbackMb)}
										data-terminal-scrollback-select
										class="h-10 w-full rounded-lg border border-border-strong bg-canvas px-2.5 text-[13px] text-ink focus:outline-none sm:h-8 sm:w-auto sm:text-[12.5px]"
									>
										{#each ([2, 5, 10, 20, 50] as const) as mb (mb)}
											<option value={mb}>{mb} MB ({mb * 1000} lines)</option>
										{/each}
									</select>
								</div>
								<label class="flex cursor-pointer items-center justify-between gap-3 px-4 py-3 text-[13px]">
									<div class="flex min-w-0 flex-1 items-center gap-1.5">
										<span class="font-medium text-ink">Attach long pastes</span>
										<InfoPopover
											title="Attach long pastes"
											items={[
												'Pastes over 1,500 chars or 25 lines become file attachments.',
												'Prevents terminal flooding and keeps prompts readable.'
											]}
										/>
									</div>
									<input type="checkbox" checked={latticeSettings.data.composerAttachLongPaste} onchange={(e) => latticeSettings.update('composerAttachLongPaste', e.currentTarget.checked)} data-setting-toggle="composerAttachLongPaste" class="h-4 w-4 shrink-0 accent-ink" />
								</label>
								<div class="flex flex-col gap-2 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between">
									<span class="font-medium text-ink">Mobile key bar layout</span>
									<div class="grid w-full grid-cols-2 rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12.5px] sm:inline-flex sm:w-auto sm:text-[12px]">
										{#each ([['lean', 'Lean'], ['full', 'Full']] as const) as [v, l] (v)}
											<button type="button" onclick={() => latticeSettings.update('keyBarLayout', v)} data-key-bar-layout-btn={v} class="min-h-[36px] rounded-md px-2.5 py-1.5 sm:min-h-0 sm:py-1 {latticeSettings.data.keyBarLayout === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}">{l}</button>
										{/each}
									</div>
								</div>
							</div>

							<!-- Quick Replies Bar -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<label class="flex cursor-pointer items-center justify-between gap-3 px-4 py-3 text-[13px]">
									<div class="flex min-w-0 flex-1 items-center gap-1.5">
										<span class="font-medium text-ink">Quick replies bar</span>
										<InfoPopover
											title="Quick replies bar"
											items={[
												'Shows one-click command chips below the active terminal.',
												'Useful on mobile or for repeated agent prompts.'
											]}
										/>
									</div>
									<input type="checkbox" checked={latticeSettings.data.showQuickReplies} onchange={(e) => latticeSettings.update('showQuickReplies', e.currentTarget.checked)} data-setting-toggle="showQuickReplies" class="h-4 w-4 shrink-0 accent-ink" />
								</label>
								{#if latticeSettings.data.showQuickReplies}
									<div class="border-t border-border-subtle px-4 py-3">
										<div class="flex flex-wrap gap-1.5">
											{#each latticeSettings.data.quickReplies as qr, idx (idx)}
												<span class="inline-flex items-center gap-1 rounded-full border border-border-strong bg-canvas px-2.5 py-0.5 text-[12px] text-ink">
													{qr}
													<button type="button" onclick={() => removeQuickReply(idx)} class="text-ink-dim hover:text-ink" aria-label="Remove {qr}">
														<X class="h-3 w-3" />
													</button>
												</span>
											{/each}
										</div>
										<div class="mt-2.5 flex flex-wrap items-center gap-2">
											<input
												type="text"
												bind:value={newQuickReply}
												placeholder="Add quick reply…"
												data-quick-reply-input
												onkeydown={(e) => {
													if (e.key === 'Enter') {
														e.preventDefault();
														addQuickReply();
													}
												}}
												class="h-10 min-w-[160px] flex-1 rounded-lg border border-border-strong bg-canvas px-2.5 text-xs text-ink focus:outline-none sm:h-8"
											/>
											<button type="button" onclick={addQuickReply} class="h-10 rounded-lg border border-border-strong bg-elevated px-3 text-xs text-ink hover:bg-hover sm:h-8">
												Add
											</button>
											<button
												type="button"
												onclick={() => latticeSettings.update('quickReplies', [...DEFAULT_SETTINGS.quickReplies])}
												class="h-10 rounded-lg border border-border-subtle px-2.5 text-xs text-ink-muted hover:text-ink sm:h-8"
											>
												Restore defaults
											</button>
										</div>
									</div>
								{/if}
							</div>

							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/50">
								<button type="button" onclick={() => (terminalMoreOpen = !terminalMoreOpen)} class="flex w-full items-center gap-1.5 px-4 py-2.5 text-[12.5px] font-medium text-ink-muted hover:text-ink">
									{#if terminalMoreOpen}<ChevronDown class="h-3.5 w-3.5" />{:else}<ChevronRight class="h-3.5 w-3.5" />{/if}
									More terminal &amp; touch settings
								</button>
								{#if terminalMoreOpen}
									<div class="divide-y divide-border-subtle border-t border-border-subtle">
										{#each ([
											['paneClipboard', 'Allow clipboard writes from panes (OSC 52)'],
											['reuseExternalLinkTab', 'Reuse browser tab for terminal web links'],
											['terminalDoubleTapPaste', 'Double-tap terminal to paste (touch)'],
											['terminalKeyboardOnRequest', "Don't open keyboard when tapping terminal (touch)"],
											['terminalFoldKeyBar', 'Hide mobile key bar'],
											['terminalAttachButton', 'Show attach button on mobile key bar'],
											['keyBarHaptics', 'Vibrate on key bar press']
										] as const) as [k, lbl] (k)}
											<label class="flex cursor-pointer items-center justify-between px-4 py-2.5 text-[12.5px]">
												<span class="text-ink">{lbl}</span>
												<input type="checkbox" checked={Boolean(latticeSettings.data[k])} onchange={(e) => latticeSettings.update(k, e.currentTarget.checked)} data-setting-toggle={k} class="h-4 w-4 accent-ink" />
											</label>
										{/each}
									</div>
								{/if}
							</div>
						</div>
					{:else if activePage === 'alerts'}
						<div class="flex flex-col gap-4">
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<div>
										<div class="font-medium text-ink">Desktop notifications</div>
										<div class="text-[11.5px] text-ink-dim">Alert when agents need input or finish turns</div>
									</div>
									<div class="flex items-center gap-2">
										<button
											type="button"
											onclick={() => void sendTestNotification()}
											class="rounded-lg border border-border-strong bg-canvas px-2.5 py-1 text-[12px] text-ink hover:bg-hover"
										>
											Send test
										</button>
										<input type="checkbox" checked={latticeSettings.data.alertsOn} onchange={(e) => latticeSettings.update('alertsOn', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
									</div>
								</div>
								<div class="px-4 py-3">
									<div class="mb-2 text-[13px] font-medium text-ink">Alert me when</div>
									<div class="flex flex-wrap gap-1.5">
										<button
											type="button"
											onclick={() => latticeSettings.update('alertInput', !latticeSettings.data.alertInput)}
											class="rounded-full border px-3 py-1 text-[12px] {latticeSettings.data.alertInput ? 'border-ink bg-elevated text-ink' : 'border-border-subtle text-ink-muted'}"
										>
											Needs input
										</button>
										<button
											type="button"
											onclick={() => latticeSettings.update('alertPermission', !latticeSettings.data.alertPermission)}
											class="rounded-full border px-3 py-1 text-[12px] {latticeSettings.data.alertPermission ? 'border-ink bg-elevated text-ink' : 'border-border-subtle text-ink-muted'}"
										>
											Needs permission
										</button>
										<button
											type="button"
											onclick={() => latticeSettings.update('alertDone', latticeSettings.data.alertDone === 'off' ? 'long' : 'off')}
											class="rounded-full border px-3 py-1 text-[12px] {latticeSettings.data.alertDone !== 'off' ? 'border-ink bg-elevated text-ink' : 'border-border-subtle text-ink-muted'}"
										>
											Long turn finished
										</button>
										<button
											type="button"
											onclick={() => latticeSettings.update('alertDone', latticeSettings.data.alertDone === 'always' ? 'long' : 'always')}
											class="rounded-full border px-3 py-1 text-[12px] {latticeSettings.data.alertDone === 'always' ? 'border-ink bg-elevated text-ink' : 'border-border-subtle text-ink-muted'}"
										>
											Any turn finished
										</button>
										<button
											type="button"
											onclick={() => latticeSettings.update('alertError', !latticeSettings.data.alertError)}
											class="rounded-full border px-3 py-1 text-[12px] {latticeSettings.data.alertError ? 'border-ink bg-elevated text-ink' : 'border-border-subtle text-ink-muted'}"
										>
											Stopped on error
										</button>
									</div>
								</div>
								<label class="flex cursor-pointer items-center justify-between px-4 py-3 text-[13px]">
									<span class="flex items-center gap-2 font-medium text-ink">
										<Volume2 class="h-3.5 w-3.5 text-ink-muted" />
										Play sounds
									</span>
									<input
										type="checkbox"
										checked={latticeSettings.data.alertSound}
										onchange={(e) => {
											const v = e.currentTarget.checked;
											latticeSettings.update('alertSound', v);
											if (v) latticeSettings.playAlertPreviewChime();
										}}
										class="h-4 w-4 accent-ink"
									/>
								</label>
							</div>

							{#if lattice.computers.length >= 2}
								<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
									<div class="px-4 py-2 text-[11px] font-medium text-ink-dim uppercase">Alerts from</div>
									{#each lattice.computers as c (c.id)}
										<label class="flex cursor-pointer items-center justify-between px-4 py-2.5 text-[12.5px]">
											<span class="text-ink">{c.label}</span>
											<input
												type="checkbox"
												checked={!latticeSettings.data.alertPcsOff.includes(c.id)}
												onchange={() => toggleAlertPc(c.id)}
												class="h-4 w-4 accent-ink"
											/>
										</label>
									{/each}
								</div>
							{/if}

							<!-- Also send to (Webhook) -->
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Also send to</span>
									<div class="flex items-center gap-2">
										<select
											bind:value={webhookKind}
											onchange={() => {
												if (webhookKind === 'off' && webhookConfigured) {
													void saveWebhook();
												}
											}}
											data-webhook-kind-select
											class="h-8 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12.5px] text-ink focus:outline-none"
										>
											<option value="off">Off</option>
											<option value="ntfy">ntfy</option>
											<option value="slack">Slack</option>
											<option value="discord">Discord</option>
											<option value="telegram">Telegram</option>
											<option value="json">JSON to any URL</option>
										</select>
									</div>
								</div>
								{#if webhookKind !== 'off'}
									<div class="flex flex-col gap-2.5 px-4 py-3">
										<input
											type="password"
											bind:value={webhookUrl}
											placeholder={webhookKind === 'telegram' ? 'Bot token' : webhookConfigured ? 'Saved (enter new URL to replace)' : 'https://…'}
											class="h-8 w-full rounded-lg border border-border-strong bg-canvas px-2.5 text-xs text-ink focus:outline-none"
										/>
										{#if webhookKind === 'telegram'}
											<input
												type="text"
												bind:value={webhookChatId}
												placeholder="Telegram chat id"
												class="h-8 w-full rounded-lg border border-border-strong bg-canvas px-2.5 text-xs text-ink focus:outline-none"
											/>
										{/if}
										<div class="flex items-center gap-2">
											<button
												type="button"
												onclick={() => void saveWebhook()}
												disabled={webhookSaving}
												class="h-8 rounded-lg border border-border-strong bg-elevated px-3 text-xs font-medium text-ink hover:bg-hover disabled:opacity-50"
											>
												{webhookSaving ? 'Saving…' : 'Save'}
											</button>
											<button
												type="button"
												onclick={() => void testWebhook()}
												disabled={webhookTesting || !webhookConfigured}
												class="h-8 rounded-lg border border-border-subtle px-3 text-xs text-ink-muted hover:text-ink disabled:opacity-40"
											>
												{webhookTesting ? 'Sending…' : 'Send a test'}
											</button>
											{#if webhookStatus}
												<span class="text-[11.5px] text-ink-dim">{webhookStatus}</span>
											{/if}
										</div>
									</div>
								{/if}
							</div>
						</div>
					{:else if activePage === 'shortcuts'}
						<div class="flex flex-col gap-3" data-recording-shortcut={recordingShortcutId ? 'true' : undefined}>
							<div class="flex flex-wrap items-center justify-between gap-2">
								<span class="text-[12.5px] text-ink-muted">Press Record, then a key chord.</span>
								<button
									type="button"
									onclick={() => latticeSettings.update('shortcutOverrides', {})}
									class="shrink-0 rounded-lg border border-border-strong bg-panel px-2.5 py-1 text-[12px] text-ink-muted hover:bg-hover hover:text-ink"
								>
									Reset
								</button>
							</div>
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								{#each DEFAULT_SHORTCUTS as sc (sc.id)}
									{@const hasOverride = sc.id in latticeSettings.data.shortcutOverrides}
									{@const bound = hasOverride ? latticeSettings.data.shortcutOverrides[sc.id] : sc.defaultKey}
									{@const isRec = recordingShortcutId === sc.id}
									<div class="flex flex-col items-start gap-2 px-4 py-2.5 text-[12.5px] sm:flex-row sm:items-center sm:justify-between sm:gap-3 sm:py-2" data-shortcut-row={sc.id}>
										<div>
											<span class="text-ink">{sc.label}</span>
											<span class="ml-2 text-[10.5px] text-ink-dim">{sc.category}</span>
										</div>
										<div class="flex flex-wrap items-center gap-1.5">
											<kbd class="rounded border border-border-strong bg-canvas px-2 py-0.5 font-mono text-[11px] {bound ? 'text-ink' : 'text-ink-dim italic'}">
												{isRec ? 'Press keys…' : bound || 'Disabled'}
											</kbd>
											<button
												type="button"
												onclick={() => (recordingShortcutId = isRec ? null : sc.id)}
												class="rounded border border-border-subtle px-2 py-0.5 text-[11px] text-ink-muted hover:bg-hover hover:text-ink"
											>
												{isRec ? 'Cancel' : 'Record'}
											</button>
											{#if bound !== null}
												<button
													type="button"
													onclick={() => {
														latticeSettings.update('shortcutOverrides', {
															...latticeSettings.data.shortcutOverrides,
															[sc.id]: null
														});
													}}
													class="text-[11px] text-ink-dim hover:text-ink"
												>
													Disable
												</button>
											{/if}
											{#if hasOverride}
												<button
													type="button"
													onclick={() => {
														const next = { ...latticeSettings.data.shortcutOverrides };
														delete next[sc.id];
														latticeSettings.update('shortcutOverrides', next);
													}}
													class="text-[11px] text-ink-dim hover:text-ink"
												>
													Reset
												</button>
											{/if}
										</div>
									</div>
								{/each}
							</div>
						</div>
					{:else if activePage === 'agents'}
						<div class="flex flex-col gap-3">
							<div class="flex items-center justify-between gap-2">
								<span class="text-[12.5px] text-ink-muted" data-agents-scope-subtitle>
									{#if registeredComputersCount <= 1}
										Coding harnesses detected on {singleHostDisplayName()}.
									{:else}
										Coding harnesses detected across {registeredComputersCount} registered machines.
									{/if}
								</span>
								<button
									type="button"
									disabled={anyUsageRefreshing}
									onclick={() => {
										void lattice.refreshAllConnectedUsage(true);
										void lattice.refresh({ silent: true });
									}}
									data-agents-check-again
									class="inline-flex shrink-0 items-center gap-1.5 rounded-lg border border-border-strong bg-panel px-2.5 py-1 text-[12px] text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-60"
								>
									<RefreshCw class="h-3 w-3 {anyUsageRefreshing ? 'animate-spin' : ''}" />
									{anyUsageRefreshing ? 'Checking…' : 'Check again'}
								</button>
							</div>
							<div class="divide-y divide-border-subtle overflow-visible rounded-xl border border-border-subtle bg-panel/70">
								{#each AGENT_HARNESS_CATALOG as h (h.id)}
									{@const liveCount = lattice.agents.filter((a) => a.harness === h.id).length}
									{@const installedHosts = hostsWithHarnessInstalled(h.id)}
									{@const hasScan = scannedUsageHostsCount > 0}
									<div class="flex items-center justify-between gap-3 px-4 py-3" data-agent-catalog-row={h.id}>
										<div class="min-w-0">
											<div class="flex flex-wrap items-center gap-2 text-[13px] font-medium text-ink">
												<HarnessIcon harness={h.id as import('$lib/types').UsageHarnessKind} class="h-3.5 w-3.5 shrink-0" />
												<span>{h.name}</span>
												{#if installedHosts.length > 0}
													{#if registeredComputersCount <= 1}
														<span
															data-harness-installed-single={h.id}
															class="inline-flex items-center gap-1 rounded-full border border-border-strong bg-canvas px-2 py-0.5 font-mono text-[10px] text-ink-muted"
														>
															<span>installed</span>
															<span class="text-ink-dim">·</span>
															<span class="text-ink">{installedHosts[0].label}</span>
														</span>
													{:else}
														<span
															tabindex="0"
															role="status"
															data-harness-installed-multi={h.id}
															aria-label="Installed on {installedHosts.map((x) => x.label).join(', ')}"
															title="Installed on: {installedHosts.map((x) => x.label).join(', ')}"
															class="group relative inline-flex cursor-default items-center gap-1 rounded-full border border-border-strong bg-canvas px-2 py-0.5 font-mono text-[10px] text-ink-muted hover:text-ink focus:outline-none"
														>
															{#if installedHosts.length === 1 && installedHosts[0].isLocal}
																<Laptop class="h-3 w-3 shrink-0" />
															{:else}
																<Server class="h-3 w-3 shrink-0" />
															{/if}
															{#if installedHosts.length > 1}
																<span class="tabular-nums">{installedHosts.length}</span>
															{/if}
															<span
																role="tooltip"
																class="pointer-events-none invisible absolute bottom-full left-1/2 z-40 mb-1.5 w-max max-w-[240px] -translate-x-1/2 rounded-lg border border-border-strong bg-elevated px-2.5 py-1.5 text-left font-sans text-[11px] font-normal text-ink opacity-0 shadow-lg transition-opacity group-hover:visible group-hover:opacity-100 group-focus:visible group-focus:opacity-100"
															>
																<span class="mb-1 block font-mono text-[9.5px] font-semibold tracking-wider text-ink-dim uppercase">
																	Installed on
																</span>
																{#each installedHosts as host (host.id)}
																	<span class="flex items-center gap-1.5 py-0.5 text-[11px] text-ink">
																		<span class="h-1.5 w-1.5 shrink-0 rounded-full bg-ink"></span>
																		<span class="truncate">{host.label}</span>
																	</span>
																{/each}
															</span>
														</span>
													{/if}
												{:else if hasScan && !anyUsageRefreshing}
													<span
														data-harness-not-found={h.id}
														class="rounded-full border border-border-subtle bg-canvas/60 px-2 py-0.5 font-mono text-[10px] text-ink-dim"
													>
														not found
													</span>
												{:else if anyUsageRefreshing}
													<span class="rounded-full border border-border-subtle bg-canvas/60 px-2 py-0.5 font-mono text-[10px] text-ink-dim">
														checking…
													</span>
												{/if}
												{#if liveCount > 0}
													<span class="rounded-full border border-border-strong bg-canvas px-2 py-0.5 font-mono text-[10px] text-ink">
														{liveCount} active
													</span>
												{/if}
											</div>
											<div class="text-[11.5px] text-ink-dim">
												Default model: {latticeSettings.data.agentModels[h.id] || 'Harness default'} · Permission: {latticeSettings.data.agentPermissions[h.id] || 'default'}
											</div>
										</div>
										<button
											type="button"
											onclick={() => {
												lattice.spawnAgent(h.name, 'agent', h.id as Parameters<typeof lattice.spawnAgent>[2]);
												onClose();
											}}
											class="shrink-0 rounded-lg border border-border-strong bg-canvas px-3 py-1 text-[12px] text-ink hover:bg-hover"
										>
											Open tab
										</button>
									</div>
								{/each}
							</div>
						</div>
					{:else if activePage === 'permissions'}
						<div class="flex flex-col gap-3">
							<div class="flex flex-wrap items-center justify-between gap-2">
								<div class="flex items-center gap-1.5">
									<span class="text-[12.5px] text-ink-muted">Default approval policy</span>
									<InfoPopover
										title="Agent permissions"
										items={[
											'Applied when launching new agent panes on any connected host.',
											'Does not alter already-running agent sessions.'
										]}
									/>
								</div>
								{#if confirmSkipAll}
									<div class="flex items-center gap-1.5">
										<button
											type="button"
											onclick={() => {
												latticeSettings.skipAllAgentConfirmations();
												confirmSkipAll = false;
												lattice.showToast('Updated permissions for all agents');
											}}
											class="rounded-lg border border-ink bg-elevated px-2.5 py-1 text-[11.5px] font-medium text-ink"
										>
											Confirm skip all
										</button>
										<button
											type="button"
											onclick={() => (confirmSkipAll = false)}
											class="text-[11.5px] text-ink-dim hover:text-ink"
										>
											Cancel
										</button>
									</div>
								{:else}
									<button
										type="button"
										onclick={() => (confirmSkipAll = true)}
										class="shrink-0 rounded-lg border border-border-strong bg-panel px-2.5 py-1 text-[12px] text-ink-muted hover:bg-hover hover:text-ink"
									>
										Skip all…
									</button>
								{/if}
							</div>
							<div class="divide-y divide-border-subtle overflow-visible rounded-xl border border-border-subtle bg-panel/70">
								{#each AGENT_HARNESS_CATALOG as h (h.id)}
									{@const installedHosts = hostsWithHarnessInstalled(h.id)}
									<div class="flex flex-col gap-2 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between sm:gap-4">
										<div class="flex min-w-0 items-center gap-2">
											<HarnessIcon harness={h.id as import('$lib/types').UsageHarnessKind} class="h-3.5 w-3.5 shrink-0" />
											<span class="font-medium text-ink">{h.name}</span>
											{#if installedHosts.length > 0}
												{#if registeredComputersCount <= 1}
													<span class="rounded-full border border-border-subtle bg-canvas px-1.5 py-0.5 font-mono text-[9.5px] text-ink-dim">
														{installedHosts[0].label}
													</span>
												{:else}
													<span
														title="Installed on: {installedHosts.map((x) => x.label).join(', ')}"
														class="inline-flex items-center gap-1 rounded-full border border-border-subtle bg-canvas px-1.5 py-0.5 font-mono text-[9.5px] text-ink-muted"
													>
														<Server class="h-2.5 w-2.5" />
														{#if installedHosts.length > 1}
															<span>{installedHosts.length}</span>
														{/if}
													</span>
												{/if}
											{/if}
										</div>
										<select
											value={latticeSettings.data.agentPermissions[h.id] || 'default'}
											onchange={(e) =>
												latticeSettings.update('agentPermissions', {
													...latticeSettings.data.agentPermissions,
													[h.id]: e.currentTarget.value
												})}
											class="h-10 w-full shrink-0 rounded-lg border border-border-strong bg-canvas px-2.5 text-[13px] text-ink focus:outline-none sm:h-8 sm:w-44 sm:text-[12.5px]"
										>
											{#each h.permissionModes as pm (pm.value)}
												<option value={pm.value}>{pm.label}</option>
											{/each}
										</select>
									</div>
								{/each}
							</div>
						</div>
					{:else if activePage === 'models'}
						<div class="divide-y divide-border-subtle overflow-visible rounded-xl border border-border-subtle bg-panel/70">
							{#each AGENT_HARNESS_CATALOG as h (h.id)}
								{@const installedHosts = hostsWithHarnessInstalled(h.id)}
								<div class="flex flex-wrap items-center justify-between gap-3 px-4 py-3 text-[13px]">
									<div class="flex min-w-28 items-center gap-2">
										<HarnessIcon harness={h.id as import('$lib/types').UsageHarnessKind} class="h-3.5 w-3.5 shrink-0" />
										<span class="font-medium text-ink">{h.name}</span>
										{#if installedHosts.length > 0}
											{#if registeredComputersCount <= 1}
												<span class="rounded-full border border-border-subtle bg-canvas px-1.5 py-0.5 font-mono text-[9.5px] text-ink-dim">
													{installedHosts[0].label}
												</span>
											{:else}
												<span
													title="Installed on: {installedHosts.map((x) => x.label).join(', ')}"
													class="inline-flex items-center gap-1 rounded-full border border-border-subtle bg-canvas px-1.5 py-0.5 font-mono text-[9.5px] text-ink-muted"
												>
													<Server class="h-2.5 w-2.5" />
													{#if installedHosts.length > 1}
														<span>{installedHosts.length}</span>
													{/if}
												</span>
											{/if}
										{/if}
									</div>
									<div class="grid w-full grid-cols-2 gap-2 sm:flex sm:w-auto sm:items-center">
										<select
											value={latticeSettings.data.agentModels[h.id] || ''}
											onchange={(e) =>
												latticeSettings.update('agentModels', {
													...latticeSettings.data.agentModels,
													[h.id]: e.currentTarget.value
												})}
											class="h-10 w-full min-w-0 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12.5px] text-ink focus:outline-none sm:h-8 sm:w-40 sm:shrink-0 sm:text-[12px]"
										>
											<option value="">Agent default</option>
											{#each h.defaultModels as m (m)}
												<option value={m}>{m}</option>
											{/each}
										</select>
										<select
											value={latticeSettings.data.agentEfforts[h.id] || ''}
											onchange={(e) =>
												latticeSettings.update('agentEfforts', {
													...latticeSettings.data.agentEfforts,
													[h.id]: e.currentTarget.value
												})}
											class="h-10 w-full min-w-0 rounded-lg border border-border-strong bg-canvas px-2 text-[12.5px] text-ink focus:outline-none sm:h-8 sm:w-36 sm:shrink-0 sm:text-[12px]"
										>
											<option value="">Default effort</option>
											{#each h.efforts as ef (ef)}
												<option value={ef}>{ef}</option>
											{/each}
										</select>
									</div>
								</div>
							{/each}
						</div>
					{:else if activePage === 'usage'}
						<div class="flex flex-col gap-4">
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex flex-col gap-2 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between">
									<span class="font-medium text-ink">Plan limits in sidebar</span>
									<div class="grid w-full grid-cols-3 rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12.5px] sm:inline-flex sm:w-auto sm:text-[12px]">
										{#each ([['off', 'Off'], ['used', 'Used'], ['left', 'Remaining']] as const) as [v, l] (v)}
											<button
												type="button"
												onclick={() => latticeSettings.update('showUsage', v)}
												class="min-h-[36px] rounded-md px-2.5 py-1 sm:min-h-0 {latticeSettings.data.showUsage === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
											>
												{l}
											</button>
										{/each}
									</div>
								</div>
								{#if latticeSettings.data.showUsage !== 'off'}
									<div class="flex flex-col gap-2 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between">
										<span class="font-medium text-ink">Limit shown at a glance</span>
										<div class="grid w-full grid-cols-2 rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12.5px] sm:inline-flex sm:w-auto sm:text-[12px]">
											{#each ([['session', 'Session'], ['week', 'Weekly']] as const) as [v, l] (v)}
												<button
													type="button"
													onclick={() => latticeSettings.update('usageGlance', v)}
													class="min-h-[36px] rounded-md px-2.5 py-1 sm:min-h-0 {latticeSettings.data.usageGlance === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
												>
													{l}
												</button>
											{/each}
										</div>
									</div>
								{/if}
							</div>

							<!-- Live Usage Accounts / Providers -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70" data-settings-usage-panel>
								<div class="flex flex-wrap items-center justify-between gap-2 border-b border-border-subtle px-4 py-2.5">
									<div class="flex items-center gap-2">
										<span class="text-[12.5px] font-medium text-ink">Provider limits &amp; telemetry</span>
										{#if usageUpdatedAgo}
											<span class="font-mono text-[10.5px] text-ink-dim" data-settings-usage-freshness>
												· {usageUpdatedAgo}
											</span>
										{/if}
									</div>
									<div class="flex items-center gap-2">
										{#if usageHosts.length > 1}
											<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[11px]" role="group" aria-label="Usage host">
												{#each usageHosts as host (host.id)}
													<button
														type="button"
														onclick={() => {
															usageHostOverride = host.id;
															void lattice.refreshUsage(host.id, false);
														}}
														class="rounded-md px-2 py-0.5 transition-colors {usageTargetCompId === host.id
															? 'bg-elevated font-medium text-ink'
															: 'text-ink-muted hover:text-ink'}"
													>
														{host.label}
													</button>
												{/each}
											</div>
										{/if}
										<button
											type="button"
											onclick={() => void lattice.refreshUsage(usageTargetCompId, true)}
											disabled={activeUsageLoading}
											data-settings-usage-refresh
											class="inline-flex items-center gap-1 rounded-md border border-border-strong bg-canvas px-2 py-1 text-[11.5px] text-ink-muted hover:text-ink"
										>
											<RefreshCw class="h-3 w-3 {activeUsageLoading ? 'animate-spin' : ''}" />
											Refresh
										</button>
									</div>
								</div>

								{#if activeUsageReport?.providers?.length}
									<div class="divide-y divide-border-subtle">
										{#each activeUsageReport.providers as prov (prov.key)}
											{@const prob = problemMessage(prov)}
											{@const glanceWin = pickGlanceWindow(prov.windows, latticeSettings.data.usageGlance)}
											<div class="flex flex-col gap-2.5 px-4 py-3" data-settings-usage-provider={prov.id}>
												<div class="flex min-w-0 items-center justify-between gap-2 text-[12.5px]">
													<div class="flex min-w-0 items-center gap-2">
														<HarnessIcon harness={prov.harness} class="h-3.5 w-3.5 shrink-0 text-ink" />
														<span class="shrink-0 font-semibold text-ink">{prov.name || prov.id}</span>
														{#if prov.plan}
															<span class="rounded-full border border-border-strong bg-canvas px-1.5 py-0.5 font-mono text-[10px] leading-none text-ink-muted capitalize">
																{prov.plan}
															</span>
														{/if}
													</div>
													<div class="flex shrink-0 items-center gap-2">
														{#if prov.account}
															<span class="max-w-[180px] truncate font-mono text-[11px] text-ink-dim" title={prov.account}>
																{prov.account}
															</span>
														{/if}
														<button
															type="button"
															onclick={() => toggleUsageProviderVisibility(prov.id)}
															data-usage-provider-toggle={prov.id}
															class="rounded border px-2 py-0.5 text-[10.5px] transition-colors {latticeSettings.data.hiddenUsageProviders.includes(prov.id)
																? 'border-border-subtle bg-canvas text-ink-dim hover:text-ink'
																: 'border-border-strong bg-elevated text-ink'}"
															title={latticeSettings.data.hiddenUsageProviders.includes(prov.id)
																? 'Hidden in sidebar popover — click to show'
																: 'Shown in sidebar popover — click to hide'}
														>
															{latticeSettings.data.hiddenUsageProviders.includes(prov.id) ? 'Hidden' : 'Shown'}
														</button>
													</div>
												</div>

												{#if prob}
													<p class="m-0 text-[11.5px] leading-snug {prov.problem === 'expired' || prov.problem === 'failed'
														? 'text-status-warn'
														: 'text-ink-dim'}">
														{prob}
													</p>
												{/if}

												{#if prov.windows.length > 0 || prov.credits || prov.resets}
													<div class="flex flex-col gap-2">
														{#each prov.windows as win, idx (idx)}
															{@const over = startedOver(win, usageNow)}
															{@const high = !over && win.used_percent >= HIGH_USAGE_PERCENT}
															{@const fill = shownPercent(win, usageDisplayMode, usageNow)}
															{@const label = windowLabel(win)}
															{@const valText = shownText(win, usageDisplayMode, usageNow)}
															{@const resetIn = formatResetIn(win.resets_at, usageNow)}
															{@const isGlance = glanceWin === win}
															<div class="flex flex-col gap-1" data-settings-usage-window={win.kind}>
																<div class="flex items-baseline justify-between gap-2 text-[11.5px]">
																	<span class="min-w-0 {isGlance ? 'font-medium text-ink' : 'text-ink-muted'}">
																		{label}
																	</span>
																	<div class="flex shrink-0 items-baseline gap-2">
																		{#if over}
																			<span class="font-mono text-[10px] text-ink-dim">Reset since last read</span>
																		{:else if resetIn}
																			<span
																				class="font-mono text-[10px] text-ink-dim"
																				title={formatResetAt(win.resets_at)}
																			>
																				Resets in {resetIn}
																			</span>
																		{/if}
																		<span
																			class="font-mono text-[11.5px] font-medium tabular-nums {over
																				? 'text-ink-dim'
																				: high
																					? 'text-status-warn'
																					: 'text-ink'}"
																		>
																			{valText}
																		</span>
																	</div>
																</div>
																<div
																	class="h-1.5 w-full overflow-hidden rounded-full bg-canvas"
																	role="meter"
																	aria-label={label}
																	aria-valuemin={0}
																	aria-valuemax={100}
																	aria-valuenow={fill}
																	aria-valuetext={valText}
																>
																	<div
																		class="h-full rounded-full transition-[width] duration-200 {over
																			? 'bg-ink-dim/40'
																			: high
																				? 'bg-status-warn'
																				: 'bg-ink'}"
																		style="width: {fill > 0 ? `max(4px, ${fill}%)` : '0%'};"
																	></div>
																</div>
															</div>
														{/each}

														{#if prov.credits}
															<div class="flex items-baseline justify-between gap-2 pt-0.5 text-[11.5px]">
																<span class="text-ink-muted">
																	{prov.credits.kind === 'spend' ? 'Usage credits' : 'Credits'}
																</span>
																<span class="font-mono text-[11.5px] font-medium text-ink tabular-nums">
																	{formatCredits(prov.credits)}
																</span>
															</div>
														{/if}

														{#if prov.resets}
															{@const expIn = formatResetIn(prov.resets.expires_at, usageNow)}
															<div class="flex items-baseline justify-between gap-2 pt-0.5 text-[11.5px]">
																<span class="text-ink-muted">Limit resets</span>
																<span class="font-mono text-[11.5px] text-ink tabular-nums">
																	{prov.resets.available} left{expIn ? ` · expires in ${expIn}` : ''}
																</span>
															</div>
														{/if}
													</div>
												{:else if !prob}
													<p class="m-0 text-[11.5px] text-ink-dim">No active quota limits reported</p>
												{/if}
											</div>
										{/each}
									</div>
								{:else if activeUsageLoading}
									<p class="px-4 py-4 text-[12px] text-ink-dim">
										Checking installed coding harnesses &amp; usage…
									</p>
								{:else if activeUsageError}
									<p class="px-4 py-4 text-[12px] text-status-warn">
										{activeUsageError}
									</p>
								{:else}
									<p class="px-4 py-4 text-[12px] text-ink-dim">
										No signed-in coding harnesses detected on this host. Click Refresh to re-scan.
									</p>
								{/if}

								{#if usageInstalledWithoutQuota.length > 0}
									<div class="border-t border-border-subtle px-4 py-2.5">
										<div class="mb-1.5 text-[10px] font-semibold tracking-wider text-ink-dim uppercase">
											Installed · Not Signed In
										</div>
										<div class="flex flex-wrap gap-2">
											{#each usageInstalledWithoutQuota as h (h.id)}
												<span class="inline-flex items-center gap-1.5 rounded-md border border-border-subtle bg-canvas px-2 py-1 text-[11px] text-ink-muted">
													<HarnessIcon harness={h.harness} class="h-3 w-3 text-ink-dim" />
													{h.name}
												</span>
											{/each}
										</div>
									</div>
								{/if}
							</div>
						</div>
					{:else if activePage === 'runtime'}
						<div class="flex flex-col gap-4">
							<!-- Multi-machine daemon runtimes -->
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70" data-runtime-machines-list>
								<div class="flex items-center justify-between px-4 py-2.5 text-[12px] font-medium text-ink-muted">
									<span>
										{registeredComputersCount <= 1
											? 'Lattice daemon runtime'
											: `Lattice daemon runtimes (${usageHosts.length}/${registeredComputersCount} online)`}
									</span>
									<span class="font-mono text-[10.5px] text-ink-dim">m:w:t:p mesh</span>
								</div>
								{#each lattice.computers as comp (comp.id)}
									{@const st = comp.status ?? 'connected'}
									<div class="flex items-center justify-between gap-3 px-4 py-2.5 text-[13px]">
										<div class="flex min-w-0 items-center gap-2.5">
											{#if comp.isLocal}
												<Laptop class="h-3.5 w-3.5 shrink-0 text-ink-muted" />
											{:else}
												<Server class="h-3.5 w-3.5 shrink-0 text-ink-muted" />
											{/if}
											<div class="min-w-0">
												<div class="flex items-center gap-1.5 font-medium text-ink">
													<span class="truncate">{comp.label}</span>
													{#if comp.name}
														<span class="rounded border border-border-subtle bg-canvas px-1.5 py-0.2 font-mono text-[10px] text-ink-dim">
															{comp.name}
														</span>
													{/if}
												</div>
												<div class="font-mono text-[11px] text-ink-dim">
													{comp.mode}{comp.latencyMs != null ? ` · ${comp.latencyMs}ms` : ''}{comp.direct === true ? ' · direct' : comp.direct === false ? ' · DERP' : ''}
												</div>
											</div>
										</div>
										<span class="shrink-0 rounded-full border border-border-strong bg-canvas px-2.5 py-0.5 font-mono text-[10.5px] {st === 'connected' ? 'text-ink' : 'text-ink-dim'}">
											{st === 'connected' ? 'Online' : st}
										</span>
									</div>
								{/each}
								<label class="flex cursor-pointer items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Keep the last screen across reconnects</span>
									<input type="checkbox" checked={latticeSettings.data.restoreLostScreen} onchange={(e) => latticeSettings.update('restoreLostScreen', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
								</label>
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<div>
										<div class="font-medium text-ink">Timed watches &amp; goal loops</div>
										<div class="text-[11.5px] text-ink-dim">
											{lattice.watches.filter((w) => w.status === 'running').length} active watch loops
										</div>
									</div>
									<button
										type="button"
										onclick={() => {
											onClose();
											void lattice.openWatchModal(lattice.activePane?.id || null);
										}}
										class="rounded-lg border border-border-strong bg-canvas px-3 py-1 text-[12px] text-ink hover:bg-hover"
									>
										Manage watches
									</button>
								</div>
							</div>

							<!-- Network & Ports (unified from NetworkSettingsModal!) -->
							<form
								onsubmit={saveNetworkPorts}
								class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70"
							>
								<div class="border-b border-border-subtle px-4 py-2.5 text-[12.5px] font-medium text-ink">
									Network &amp; ports
								</div>
								<div class="grid grid-cols-1 gap-3 px-4 py-3 sm:grid-cols-2">
									<label class="flex flex-col gap-1 text-[12px] text-ink-muted">
										<span>Web UI / host listen port</span>
										<input
											type="number"
											min="1"
											max="65535"
											bind:value={netListenPort}
											class="h-8 rounded-lg border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink"
										/>
									</label>
									<label class="flex flex-col gap-1 text-[12px] text-ink-muted">
										<span>Default remote host port</span>
										<input
											type="number"
											min="1"
											max="65535"
											bind:value={netRemotePort}
											class="h-8 rounded-lg border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink"
										/>
									</label>
								</div>
								<div class="border-t border-border-subtle px-4 py-3">
									<div class="flex items-center justify-between gap-3">
										<div class="flex min-w-0 items-center gap-1.5">
											<span class="text-[12.5px] font-medium text-ink">Auto-remove offline computers</span>
											<InfoPopover
												title="Auto-remove offline computers"
												items={[
													'Untracks disconnected machines after the timeout (default 96h).',
													'Pin laptops or intermittent hosts in Details to keep them permanently.'
												]}
											/>
										</div>
										<button
											type="button"
											role="switch"
											aria-label="Auto-remove offline computers"
											aria-checked={netAutoRemoveEnabled}
											data-settings-auto-remove-toggle
											onclick={() => (netAutoRemoveEnabled = !netAutoRemoveEnabled)}
											class="relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors {netAutoRemoveEnabled
												? 'border-ink bg-ink'
												: 'border-border-strong bg-canvas'}"
										>
											<span
												class="inline-block h-3.5 w-3.5 rounded-full transition-transform {netAutoRemoveEnabled
													? 'translate-x-4 bg-canvas'
													: 'translate-x-0.5 bg-ink-dim'}"
											></span>
										</button>
									</div>
									{#if netAutoRemoveEnabled}
										<div class="mt-2.5 flex flex-wrap items-center justify-between gap-2">
											<div class="flex items-center gap-2">
												<span class="text-[11.5px] text-ink-muted">After</span>
												<input
													type="number"
													min="1"
													max="8760"
													bind:value={netAutoRemoveHours}
													data-settings-auto-remove-hours
													class="h-8 w-20 rounded-md border border-border-strong bg-canvas px-2 font-mono text-xs text-ink sm:h-7"
												/>
												<span class="text-[11.5px] text-ink-dim">hours</span>
											</div>
											<div class="flex items-center gap-1">
												{#each [{ label: '24h', h: 24 }, { label: '96h', h: 96 }, { label: '7d', h: 168 }, { label: '30d', h: 720 }] as preset (preset.h)}
													<button
														type="button"
														onclick={() => (netAutoRemoveHours = preset.h)}
														class="rounded border px-2 py-1 font-mono text-[10.5px] transition-colors sm:px-1.5 sm:py-0.5 {Number(netAutoRemoveHours) === preset.h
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
								<div class="flex flex-wrap items-center justify-between gap-2 border-t border-border-subtle px-4 py-2.5">
									<span class="text-[11.5px] text-ink-dim">{netNotice || 'Port 3478 · 96h default'}</span>
									<button
										type="submit"
										disabled={netSaving}
										class="shrink-0 rounded-lg border border-border-strong bg-elevated px-3 py-1 text-[12px] font-medium text-ink hover:bg-hover disabled:opacity-50"
									>
										{netSaving ? 'Saving…' : 'Save'}
									</button>
								</div>
							</form>

							<!-- Tailcat Host Sharing -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex flex-wrap items-center justify-between gap-2.5 px-4 py-3">
									<div class="min-w-0 flex-1">
										<div class="flex items-center gap-1.5 text-[13px] font-medium text-ink">
											<span>Tailcat sharing</span>
											<InfoPopover
												title="Tailcat sharing"
												items={[
													'Publishes an encrypted tc… peer address for this host.',
													'Lets remote Lattice Web UIs connect without opening firewall ports.'
												]}
											/>
										</div>
										<div class="text-[11.5px] text-ink-dim">
											{hostTailcat?.connected ? 'Connected' : 'Off'}
										</div>
									</div>
									<div class="flex items-center gap-1.5">
										{#if hostTailcat?.connected}
											<button
												type="button"
												onclick={() => void toggleHostTailcat(false)}
												disabled={hostTailcatLoading}
												class="rounded-lg border border-border-strong bg-canvas px-2.5 py-1 text-[12px] text-ink hover:bg-hover"
											>
												Stop
											</button>
										{:else}
											<button
												type="button"
												onclick={() => void toggleHostTailcat(true)}
												disabled={hostTailcatLoading}
												class="rounded-lg border border-border-strong bg-elevated px-2.5 py-1 text-[12px] font-medium text-ink hover:bg-hover"
											>
												{hostTailcatLoading ? 'Starting…' : 'Start Tailcat'}
											</button>
										{/if}
									</div>
								</div>
								{#if hostTailcat?.address}
									<div class="flex items-center justify-between gap-2 border-t border-border-subtle bg-canvas/70 px-4 py-2">
										<code class="truncate font-mono text-[11px] text-ink-muted">{hostTailcat.address}</code>
										<button
											type="button"
											onclick={() => copyText(hostTailcat?.address || '', 'Copied Tailcat address')}
											class="inline-flex shrink-0 items-center gap-1 rounded border border-border-strong px-2 py-0.5 text-[11px] text-ink hover:bg-hover"
										>
											<Copy class="h-3 w-3" />
											Copy
										</button>
									</div>
								{/if}
							</div>
						</div>
					{:else if activePage === 'environments'}
						<div class="flex flex-col gap-4">
							<!-- Computers & Mesh Management (with Add Computer moved right here!) -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex flex-wrap items-center justify-between gap-2.5 border-b border-border-subtle px-4 py-3">
									<div class="flex min-w-0 items-center gap-1.5">
										<span class="text-[13px] font-medium text-ink">Computers</span>
										<InfoPopover
											title="Connected computers"
											items={[
												'Connected hosts form a mesh (m:w:t:p) automatically.',
												'Agents can message and transfer files across peers.'
											]}
										/>
									</div>
									<button
										type="button"
										onclick={() => (showAddForm = !showAddForm)}
										data-settings-add-computer-btn
										class="inline-flex shrink-0 items-center gap-1.5 whitespace-nowrap rounded-lg border border-border-strong bg-elevated px-3 py-1.5 text-[12px] font-medium text-ink hover:bg-hover"
									>
										<Plus class="h-3.5 w-3.5 shrink-0" />
										Add computer
									</button>
								</div>

								{#if showAddForm}
									<form
										onsubmit={handleAddComputer}
										data-settings-add-computer-form
										class="flex flex-col gap-2.5 border-b border-border-subtle bg-canvas/80 px-4 py-3"
									>
										<div class="inline-flex w-fit rounded-lg border border-border-subtle bg-panel p-0.5 text-[12px]">
											<button
												type="button"
												onclick={() => (addMode = 'tailcat')}
												class="rounded-md px-3 py-1 {addMode === 'tailcat' ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
											>
												Tailcat
											</button>
											<button
												type="button"
												onclick={() => (addMode = 'ssh')}
												class="rounded-md px-3 py-1 {addMode === 'ssh' ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
											>
												SSH
											</button>
										</div>
										<div class="grid grid-cols-1 gap-2 sm:grid-cols-3">
											<input
												type="text"
												bind:value={addLabel}
												placeholder="Name (e.g. Laptop)"
												class="h-8 rounded-lg border border-border-strong bg-panel px-2.5 text-xs text-ink focus:outline-none"
											/>
											<input
												type="text"
												bind:value={addTarget}
												placeholder={addMode === 'tailcat' ? 'Paste tc… address or pairing output' : 'user@host'}
												class="h-8 rounded-lg border border-border-strong bg-panel px-2.5 font-mono text-xs text-ink focus:outline-none sm:col-span-2"
											/>
										</div>
										{#if addMode === 'tailcat'}
											<DerpConnectionSection
												bind:enabled={addCustomDerp}
												bind:derpServer={addDerpServer}
												bind:draftEndpoint={addDerpDraftEndpoint}
												bind:draftName={addDerpDraftName}
												bind:draftAuthKey={addDerpDraftAuthKey}
												bind:draftAuthHeader={addDerpDraftAuthHeader}
												bind:draftDerpPath={addDerpDraftDerpPath}
												bind:draftCaPem={addDerpDraftCaPem}
												bind:draftCertPin={addDerpDraftCertPin}
												bind:draftClientCertPem={addDerpDraftClientCertPem}
												bind:draftClientKeyPem={addDerpDraftClientKeyPem}
												bind:draftRegionId={addDerpDraftRegionId}
												bind:draftAllowPrivateIp={addDerpDraftAllowPrivate}
												prefillEndpoint={addDerpPrefill}
												disabled={addBusy}
											/>
										{/if}
										<MtlsConnectionSection
											bind:enabled={addMtlsEnabled}
											bind:requireMtls={addMtlsRequired}
											bind:mtlsPort={addMtlsPort}
											bind:serverName={addMtlsServerName}
											bind:fingerprint={addMtlsFingerprint}
											bind:caPem={addMtlsCaPem}
											bind:certPem={addMtlsCertPem}
											bind:keyPem={addMtlsKeyPem}
											machineId={null}
											isLocal={false}
											disabled={addBusy}
										/>
										<div class="flex items-center justify-between gap-2">
											<label class="flex items-center gap-2 text-[11.5px] text-ink-muted">
												<span>Remote port</span>
												<input
													type="number"
													min="1"
													max="65535"
													bind:value={addRemotePort}
													class="h-7 w-20 rounded border border-border-strong bg-panel px-2 font-mono text-xs text-ink"
												/>
											</label>
											<div class="flex items-center gap-2">
												<button type="button" onclick={() => (showAddForm = false)} class="text-xs text-ink-dim hover:text-ink">
													Cancel
												</button>
												<button
													type="submit"
													disabled={addBusy}
													class="rounded-lg border border-border-strong bg-elevated px-3 py-1 text-xs font-medium text-ink hover:bg-hover disabled:opacity-50"
												>
													{addBusy ? 'Connecting…' : 'Connect'}
												</button>
											</div>
										</div>
										{#if addError}
											<p class="text-[11.5px] text-ink-muted">{addError}</p>
										{/if}
									</form>
								{/if}

								<div class="divide-y divide-border-subtle">
									{#each lattice.computers as comp (comp.id)}
										{@const st = comp.status ?? 'connected'}
										{@const policyNodeId = comp.isLocal ? 'local' : comp.id}
										{@const cachedPolicy =
											policyCacheByNode[policyNodeId] ??
											(comp.machineId ? policyCacheByNode[comp.machineId] : undefined)}
										{@const compCounts = computeFeatureCounts(cachedPolicy)}
										{@const compReadDisabled = Boolean(cachedPolicy?.online && cachedPolicy?.read_disabled)}
										{@const compOffCount =
											cachedPolicy && cachedPolicy.online && !compReadDisabled && compCounts.enabled != null
												? Math.max(0, compCounts.total - compCounts.enabled)
												: 0}
										<div class="flex flex-col gap-2.5 px-4 py-3 sm:flex-row sm:items-center sm:justify-between">
											<div class="flex min-w-0 items-center gap-2.5">
												<!-- Monochrome Ovis-style status indicator -->
												{#if st === 'connected'}
													<span class="h-2 w-2 shrink-0 rounded-full bg-ink" title="Connected"></span>
												{:else if st === 'reconnecting'}
													<span data-activity-dot class="h-2 w-2 shrink-0 animate-pulse rounded-full border border-ink-muted" title="Reconnecting"></span>
												{:else}
													<span data-activity-dot class="h-2 w-2 shrink-0 rounded-full border border-ink-dim" title={st}></span>
												{/if}
												{#if comp.isLocal}
													<Laptop class="h-4 w-4 shrink-0 text-ink-muted" />
												{:else}
													<Server class="h-4 w-4 shrink-0 text-ink-muted" />
												{/if}
												<div class="min-w-0 flex-1">
													<div class="flex flex-wrap items-center gap-1.5 text-[13px] font-medium {st === 'offline' ? 'text-ink-muted' : 'text-ink'}">
														<span class="truncate">{comp.label}</span>
														{#if comp.name}
															<span class="rounded border border-border-subtle bg-canvas px-1.5 py-0.2 font-mono text-[10px] text-ink-dim">
																{comp.name}
															</span>
														{/if}
														<span class="rounded border border-border-subtle px-1.5 py-0.2 text-[10px] text-ink-dim uppercase">
															{comp.mode}
														</span>
														{#if comp.mode === 'tailcat' && comp.derpServer && (comp.derpMode === 'private' || comp.derpMode === 'hybrid')}
															<span
																data-computer-derp-badge={comp.id}
																title={`Custom DERP (${comp.derpMode}): ${comp.derpServer}`}
																class="rounded border border-border-strong bg-canvas px-1.5 py-0.2 font-mono text-[9.5px] text-ink-muted"
															>
																DERP · {comp.derpServer}
															</span>
														{/if}
														{#if comp.mtlsFallbackActive}
															<span
																data-computer-mtls-fallback-badge={comp.id}
																title={comp.mtlsFallbackReason
																	? `mTLS fallback (${comp.mtlsFallbackReason})`
																	: 'mTLS fallback — using primary transport'}
																class="inline-flex items-center gap-0.5 rounded border border-status-warn/50 bg-status-warn/15 px-1.5 py-0.2 font-mono text-[9.5px] font-medium text-status-warn"
															>
																<Lock class="h-2.5 w-2.5" />
																mTLS fallback · primary only
															</span>
														{:else if comp.mtls}
															<span
																data-computer-mtls-badge={comp.id}
																title={comp.mtlsRequired !== false
																	? 'mTLS enabled · fail-shut (no plaintext fallback)'
																	: 'mTLS enabled · explicit fallback allowed'}
																class="inline-flex items-center gap-0.5 rounded border border-status-ok/40 bg-status-ok/10 px-1.5 py-0.2 font-mono text-[9.5px] font-medium text-status-ok"
															>
																<Lock class="h-2.5 w-2.5" />
																{comp.mtlsRequired !== false ? 'mTLS · fail-shut' : 'mTLS'}
															</span>
														{/if}
													</div>
													<div class="truncate font-mono text-[11px] text-ink-dim">
														{#if st === 'connected'}
															{comp.latencyMs != null ? `${comp.latencyMs}ms` : 'connected'}{comp.direct === true ? ' · direct' : comp.direct === false ? ` · DERP ${comp.derpRegion || ''}` : ''}
														{:else}
															{st}{comp.lastError ? ` · ${comp.lastError}` : ''}
														{/if}
													</div>
												</div>
											</div>
											<div class="flex flex-wrap items-center gap-1.5 sm:shrink-0">
												{#if !comp.isLocal}
													<button
														type="button"
														data-settings-computer-pin={comp.id}
														onclick={async () => {
															const next = !comp.neverAutoRemove;
															try {
																await lattice.updateComputerConnection(comp.id, { never_auto_remove: next });
																lattice.showToast(
																	next
																		? `${comp.label}: pinned (never auto-removed)`
																		: `${comp.label}: auto-remove enabled`
																);
															} catch (err) {
																lattice.showToast(err instanceof Error ? err.message : 'could not update pin');
															}
														}}
														title={comp.neverAutoRemove
															? 'Pinned: never auto-removed when offline'
															: `Auto-removes after ${netAutoRemoveHours}h offline`}
														class="rounded-md border px-2 py-1 text-[11px] transition-colors {comp.neverAutoRemove
															? 'border-ink bg-ink text-canvas font-medium'
															: 'border-border-subtle text-ink-muted hover:bg-hover hover:text-ink'}"
													>
														{comp.neverAutoRemove ? 'Pinned' : 'Keep'}
													</button>
													<button
														type="button"
														disabled={Boolean(reconnectingByComp[comp.id])}
														data-settings-computer-reconnect={comp.id}
														onclick={() => void handleSettingsReconnect(comp.id)}
														class="inline-flex items-center gap-1 rounded-md border border-border-subtle px-2 py-1 text-[11.5px] text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-40"
													>
														<RefreshCw class="h-3 w-3 {reconnectingByComp[comp.id] ? 'animate-spin' : ''}" />
														<span>{reconnectingByComp[comp.id] ? 'Reconnecting…' : 'Reconnect'}</span>
													</button>
												{/if}
												<button
													type="button"
													data-settings-computer-policies={comp.id}
													onclick={() => {
														policySelectedNodeId = policyNodeId;
														activePage = 'mesh-policies';
													}}
													class="inline-flex items-center gap-1.5 rounded-md border border-border-subtle px-2 py-1 text-[11.5px] text-ink-muted hover:bg-hover hover:text-ink"
												>
													<span>Policies</span>
													{#if st !== 'offline' && compReadDisabled}
														<span
															data-settings-computer-policy-badge={comp.id}
															class="rounded border border-status-warn/50 bg-status-warn/15 px-1 py-0.2 font-mono text-[10px] font-medium text-status-warn"
														>
															Hidden
														</span>
													{:else if st !== 'offline' && cachedPolicy && cachedPolicy.online && compCounts.enabled != null}
														<span
															data-settings-computer-policy-badge={comp.id}
															class="rounded border px-1 py-0.2 font-mono text-[10px] font-medium {compOffCount > 0
																? 'border-status-warn/50 bg-status-warn/15 text-status-warn'
																: 'border-border-subtle bg-canvas text-ink-muted'}"
														>
															{compOffCount > 0
																? `${compOffCount} OFF`
																: `${compCounts.enabled}/${compCounts.total} ON`}
														</span>
													{/if}
												</button>
												<button
													type="button"
													disabled={Boolean(mtlsTestingByComp[comp.id])}
													data-settings-computer-test-mtls={comp.id}
													onclick={() => void handleSettingsTestMtls(comp.id, comp.isLocal)}
													aria-label="Test mTLS connection for {comp.label}"
													title="Test TLS 1.3 + PQC mTLS handshake"
													class="inline-flex items-center gap-1 rounded-md border border-border-subtle px-2 py-1 text-[11.5px] text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-40"
												>
													{#if mtlsTestingByComp[comp.id]}
														<Loader2 class="h-3 w-3 animate-spin" />
														<span>Testing…</span>
													{:else}
														<ShieldCheck class="h-3 w-3" />
														<span>Test mTLS</span>
													{/if}
												</button>
												<button
													type="button"
													onclick={() => {
														lattice.openMachineModal(comp.id);
													}}
													class="rounded-md border border-border-subtle px-2 py-1 text-[11.5px] text-ink-muted hover:bg-hover hover:text-ink"
												>
													Details
												</button>
												{#if !comp.isLocal}
													<button
														type="button"
														onclick={() => void lattice.removeComputer(comp.id)}
														class="flex h-7 w-7 items-center justify-center rounded-md text-ink-dim hover:bg-hover hover:text-ink"
														aria-label="Remove {comp.label}"
													>
														<Trash2 class="h-3.5 w-3.5" />
													</button>
												{/if}
											</div>
										</div>
										{@const compMtlsRes = mtlsTestResultByComp[comp.id]}
										{#if compMtlsRes}
											<div
												data-settings-mtls-test-result={comp.id}
												data-mtls-test-ok={compMtlsRes.ok ? 'true' : 'false'}
												role="status"
												class="mx-4 mb-3 flex items-start justify-between gap-2 rounded-lg border px-2.5 py-2 text-[11px] {compMtlsRes.ok
													? 'border-status-ok/40 bg-status-ok/10 text-ink'
													: 'border-status-err/40 bg-status-err/10 text-ink'}"
											>
												<div class="min-w-0 flex-1 space-y-1">
													<div class="flex flex-wrap items-center gap-1.5 font-medium {compMtlsRes.ok ? 'text-status-ok' : 'text-status-err'}">
														{#if compMtlsRes.ok}
															<CheckCircle2 class="h-3.5 w-3.5 shrink-0" />
															<span>mTLS verified</span>
															{#if compMtlsRes.protocol}
																<span class="rounded border border-border-subtle bg-panel px-1 py-0.2 font-mono text-[10px] text-ink">{compMtlsRes.protocol}</span>
															{/if}
															{#if compMtlsRes.key_exchange}
																<span class="rounded border border-border-subtle bg-panel px-1 py-0.2 font-mono text-[10px] {compMtlsRes.pqc ? 'text-status-ok' : 'text-ink-muted'}">
																	{compMtlsRes.key_exchange}{compMtlsRes.pqc ? ' (PQC)' : ''}
																</span>
															{/if}
															{#if compMtlsRes.latency_ms != null}
																<span class="font-mono text-[10px] text-ink-muted">{compMtlsRes.latency_ms}ms</span>
															{/if}
														{:else}
															<AlertCircle class="h-3.5 w-3.5 shrink-0" />
															<span>mTLS check failed ({compMtlsRes.stage})</span>
															{#if compMtlsRes.fallback_available === false}
																<span class="rounded border border-status-err/40 bg-panel px-1.5 py-0.2 font-mono text-[9.5px] text-status-err">
																	Fail-shut · no fallback
																</span>
															{:else if compMtlsRes.fallback_active === true}
																<span class="rounded border border-status-warn/40 bg-panel px-1.5 py-0.2 font-mono text-[9.5px] text-status-warn">
																	Fallback active
																</span>
															{/if}
														{/if}
													</div>
													{#if !compMtlsRes.ok && compMtlsRes.error}
														<p class="text-[10.5px] leading-relaxed text-status-err">{compMtlsRes.error}</p>
													{/if}
												</div>
												<button
													type="button"
													aria-label="Dismiss mTLS test result"
													onclick={() => {
														mtlsTestResultByComp = { ...mtlsTestResultByComp, [comp.id]: null };
													}}
													class="shrink-0 rounded p-0.5 text-ink-dim hover:bg-hover hover:text-ink"
												>
													<X class="h-3 w-3" />
												</button>
											</div>
										{/if}
									{/each}
								</div>
							</div>

							<!-- Paired Devices & Viewers -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex flex-wrap items-center justify-between gap-2.5 px-4 py-3">
									<div class="min-w-0 flex-1">
										<div class="flex items-center gap-1.5 text-[13px] font-medium text-ink">
											<span>Paired devices</span>
											<InfoPopover
												title="Per-browser settings"
												items={[
													'Each paired browser gets its own theme, layout, and shortcuts.',
													'Settings are stored in the host database, not browser storage.'
												]}
											/>
										</div>
										<div class="text-[11.5px] text-ink-dim">
											{lattice.viewers.length} active{lattice.authState?.via === 'device' && lattice.authState?.device ? ` · ${lattice.authState.device.label}` : ''}
										</div>
									</div>
									<button
										type="button"
										onclick={() => {
											onClose();
											void lattice.openDevicesModal();
										}}
										class="shrink-0 rounded-lg border border-border-strong bg-canvas px-3 py-1 text-[12px] text-ink hover:bg-hover"
									>
										Manage
									</button>
								</div>
							</div>

							<!-- More PCs & Devices settings -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/50">
								<button type="button" onclick={() => (devicesMoreOpen = !devicesMoreOpen)} class="flex w-full items-center gap-1.5 px-4 py-2.5 text-[12.5px] font-medium text-ink-muted hover:text-ink">
									{#if devicesMoreOpen}<ChevronDown class="h-3.5 w-3.5" />{:else}<ChevronRight class="h-3.5 w-3.5" />{/if}
									More connection settings
								</button>
								{#if devicesMoreOpen}
									<div class="divide-y divide-border-subtle border-t border-border-subtle">
										<label class="flex cursor-pointer items-center justify-between gap-3 px-4 py-2.5 text-[12.5px]">
											<div class="flex items-center gap-1.5">
												<span class="text-ink">Show Computers in sidebar</span>
												<InfoPopover
													title="Sidebar computers list"
													items={[
														'Off by default to keep the sidebar compact.',
														'Turn on for quick computer switching in the sidebar.'
													]}
												/>
											</div>
											<input
												type="checkbox"
												checked={latticeSettings.data.showComputersInSidebar}
												onchange={(e) => latticeSettings.update('showComputersInSidebar', e.currentTarget.checked)}
												class="h-4 w-4 shrink-0 accent-ink"
											/>
										</label>
										<label class="flex cursor-pointer items-center justify-between px-4 py-2.5 text-[12.5px]">
											<span class="text-ink">Show host CPU, memory &amp; disk in bottom bar</span>
											<input
												type="checkbox"
												checked={latticeSettings.data.pcLoadInFooter}
												onchange={(e) => latticeSettings.update('pcLoadInFooter', e.currentTarget.checked)}
												class="h-4 w-4 accent-ink"
											/>
										</label>
										<label class="flex cursor-pointer items-center justify-between px-4 py-2.5 text-[12.5px]">
											<span class="text-ink">Keep screen awake (Wake Lock)</span>
											<input type="checkbox" checked={latticeSettings.data.keepScreenOn} onchange={(e) => latticeSettings.update('keepScreenOn', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
										</label>
										{#if lattice.computers.length >= 2}
											<div class="px-4 py-2.5">
												<div class="mb-1.5 text-[11px] font-medium text-ink-dim uppercase">Show workspaces from PCs</div>
												<div class="flex flex-wrap gap-2">
													{#each lattice.computers as c (c.id)}
														<label class="inline-flex cursor-pointer items-center gap-1.5 rounded border border-border-subtle bg-canvas px-2 py-1 text-[11.5px]">
															<input
																type="checkbox"
																checked={!latticeSettings.data.hiddenMachines.includes(c.id)}
																onchange={() => toggleMachineInSidebar(c.id)}
																class="h-3.5 w-3.5 accent-ink"
															/>
															<span>{c.label}</span>
														</label>
													{/each}
												</div>
											</div>
										{/if}
									</div>
								{/if}
							</div>
						</div>
					{:else if activePage === 'mesh-policies'}
						<div class="flex flex-col gap-3.5" data-mesh-policies-panel>
							<!-- Compact Status Bar (details live inside InfoPopover!) -->
							{#if selectedPolicyReadDisabled}
								<div
									class="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-status-warn/45 bg-status-warn/10 px-3.5 py-2.5"
									data-mesh-policies-read-disabled-banner
								>
									<div class="flex min-w-0 items-center gap-2 text-[12.5px]">
										<EyeOff class="h-4 w-4 shrink-0 text-status-warn" />
										<span class="font-medium text-ink">Reading disabled</span>
										<InfoPopover
											title="Policy reading disabled"
											items={[
												`policy_read is OFF on ${selectedPolicyNode?.rawLabel ?? 'this machine'}.`,
												'Run the command below on that host to re-enable reading.'
											]}
											command="lattice policy set policy_read on"
											commandLabel="Run on {selectedPolicyNode?.rawLabel ?? 'host'}"
										/>
									</div>
									<button
										type="button"
										onclick={() =>
											copyText(
												'lattice policy set policy_read on',
												selectedPolicyNode?.isLocal
													? 'Copied: lattice policy set policy_read on'
													: `Copied (run on ${selectedPolicyNode?.rawLabel}): lattice policy set policy_read on`
											)}
										class="inline-flex shrink-0 items-center gap-1.5 rounded-lg border border-border-strong bg-canvas px-2.5 py-1 text-[11.5px] text-ink hover:bg-hover"
									>
										<Copy class="h-3 w-3" />
										<span>Copy CLI</span>
									</button>
								</div>
							{:else if selectedCanRemoteUpdate}
								<div
									class="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border-strong bg-panel/90 px-3.5 py-2.5"
									data-mesh-policies-unlocked-banner
								>
									<div class="flex min-w-0 items-center gap-2 text-[12.5px]">
										<Unlock class="h-4 w-4 shrink-0 text-status-ok" />
										<span class="font-medium text-ink">Editing enabled</span>
										<InfoPopover
											title="Web UI policy editing"
											items={[
												'Toggles apply immediately on this host.',
												'Lock returns to read-only (re-enabling requires the host CLI).'
											]}
										/>
									</div>
									<div class="flex shrink-0 items-center gap-1.5">
										<button
											type="button"
											onclick={() => void togglePolicyFeature(selectedPolicyNode.id, 'policy_remote_update', false)}
											disabled={Boolean(policyMutatingKeys[`${selectedPolicyNode.id}:policy_remote_update`])}
											data-mesh-policy-lock-btn
											class="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-canvas px-2.5 py-1 text-[11.5px] font-medium text-ink hover:bg-hover disabled:opacity-50"
										>
											<Lock class="h-3 w-3" />
											<span>Lock</span>
										</button>
										<button
											type="button"
											onclick={() => void resetNodePolicies(selectedPolicyNode.id)}
											disabled={Boolean(policyMutatingKeys[`${selectedPolicyNode.id}:__reset__`])}
											data-mesh-policy-reset-btn
											class="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-canvas px-2.5 py-1 text-[11.5px] text-ink-muted hover:border-border-strong hover:bg-hover hover:text-ink disabled:opacity-50"
										>
											<RotateCcw class="h-3 w-3" />
											<span>Reset</span>
										</button>
									</div>
								</div>
							{:else}
								<div
									class="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border-strong bg-panel/80 px-3.5 py-2.5"
									data-mesh-policies-readonly-banner
								>
									<div class="flex min-w-0 items-center gap-2 text-[12.5px]">
										<Lock class="h-4 w-4 shrink-0 text-ink-muted" />
										<span class="font-medium text-ink">Read-only</span>
										<span class="text-[12px] text-ink-dim">· Unlock via CLI</span>
										<InfoPopover
											title="How to edit policies"
											items={[
												'Policies are readable by default.',
												'Web UI editing stays off until enabled on the host CLI.',
												'Only the host CLI can turn remote updates ON.'
											]}
											command="lattice policy set policy_remote_update on"
											commandLabel="Run on {selectedPolicyNode?.rawLabel ?? 'host'}"
										/>
									</div>
									<button
										type="button"
										onclick={() =>
											copyText(
												'lattice policy set policy_remote_update on',
												selectedPolicyNode?.isLocal
													? 'Copied: lattice policy set policy_remote_update on'
													: `Copied (run on ${selectedPolicyNode?.rawLabel}): lattice policy set policy_remote_update on`
											)}
										class="inline-flex shrink-0 items-center gap-1.5 rounded-lg border border-border-subtle bg-canvas px-2.5 py-1 text-[11.5px] text-ink-muted hover:border-border-strong hover:bg-hover hover:text-ink"
									>
										<Copy class="h-3 w-3" />
										<span>Copy CLI</span>
									</button>
								</div>
							{/if}

							{#if policyMutationError}
								<div
									class="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-status-warn/45 bg-status-warn/12 px-4 py-2.5 text-[12px] text-status-warn"
									role="alert"
									data-mesh-policies-mutation-error
								>
									<div class="min-w-0 flex-1">{policyMutationError}</div>
									<button
										type="button"
										onclick={() => (policyMutationError = null)}
										class="shrink-0 rounded-md border border-status-warn/45 bg-canvas px-2 py-0.5 text-[11px] text-ink hover:bg-hover"
									>
										Dismiss
									</button>
								</div>
							{/if}

							<!-- Inline refresh warning banner (visible even when displaying cached node data!) -->
							{#if policyOverviewError && selectedPolicyData}
								<div
									class="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-status-warn/45 bg-status-warn/12 px-4 py-2.5 text-[12px] text-status-warn"
									role="alert"
									data-mesh-policies-stale-warning
								>
									<div class="min-w-0 flex-1">
										<span class="font-medium">Showing cached policies</span> — Refresh failed: {policyOverviewError}
									</div>
									<button
										type="button"
										onclick={() => void fetchMeshPolicyOverview({ preserveCache: true, force: true })}
										disabled={policyLoading}
										class="shrink-0 rounded-md border border-status-warn/45 bg-canvas px-2.5 py-1 text-[11px] font-medium text-ink hover:bg-hover disabled:opacity-50"
									>
										Retry
									</button>
								</div>
							{/if}

							<!-- At-a-glance All Machines Summary Matrix + Node Switcher -->
							<div
								class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70"
								data-mesh-policies-summary
							>
								<div class="flex flex-wrap items-center justify-between gap-2 border-b border-border-subtle px-4 py-2.5">
									<div class="flex flex-wrap items-center gap-2">
										<span class="text-[12.5px] font-medium text-ink">All Machines</span>
										{#if restrictedMachineCount > 0}
											<span class="rounded border border-status-warn/50 bg-status-warn/15 px-1.5 py-0.5 font-mono text-[10.5px] font-medium text-status-warn">
												{restrictedMachineCount} restricted
											</span>
										{:else if policyLastRefreshedAt}
											<span class="rounded border border-border-subtle bg-canvas px-1.5 py-0.5 font-mono text-[10.5px] text-ink-muted">
												All open
											</span>
										{/if}
										{#if policyLastRefreshedLabel}
											<span
												class="font-mono text-[10.5px] text-ink-dim"
												data-mesh-policies-last-refreshed
											>
												Last refreshed {policyLastRefreshedLabel}
											</span>
										{/if}
									</div>
									<button
										type="button"
										onclick={() => void fetchMeshPolicyOverview({ preserveCache: true, force: true })}
										disabled={policyLoading}
										data-mesh-policies-refresh
										class="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-canvas px-2.5 py-1 text-[11.5px] text-ink hover:bg-hover disabled:opacity-50"
									>
										<RefreshCw class="h-3 w-3 {policyLoading ? 'animate-spin' : ''}" />
										{policyLoading ? 'Refreshing…' : 'Refresh'}
									</button>
								</div>
								<div
									class="grid grid-cols-1 gap-2 p-3 sm:grid-cols-2"
									data-mesh-policies-node-switcher
								>
									{#each policyNodes as node (node.id)}
										{@const active = selectedPolicyNode.id === node.id}
										{@const cached =
											policyCacheByNode[node.id] ??
											(node.machineId ? policyCacheByNode[node.machineId] : undefined)}
										<button
											type="button"
											onclick={() => selectPolicyNode(node.id)}
											data-mesh-policy-node={node.id}
											class="flex flex-col gap-1.5 rounded-lg border px-3 py-2 text-left transition-colors {active
												? 'border-ink bg-ink text-canvas'
												: node.readDisabled || node.offCount > 0
													? 'border-status-warn/40 bg-canvas text-ink hover:border-status-warn/70'
													: 'border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink'}"
										>
											<div class="flex w-full items-center justify-between gap-2">
												<div class="flex min-w-0 items-center gap-1.5 text-[12px]">
													{#if node.online}
														<span
															class="h-1.5 w-1.5 shrink-0 rounded-full {active ? 'bg-canvas' : 'bg-status-ok'}"
														></span>
													{:else}
														<span
															class="h-1.5 w-1.5 shrink-0 rounded-full border {active
																? 'border-canvas/70'
																: 'border-ink-dim'}"
														></span>
													{/if}
													{#if node.isLocal}
														<Laptop class="h-3.5 w-3.5 shrink-0" />
													{:else}
														<Server class="h-3.5 w-3.5 shrink-0" />
													{/if}
													<span class="truncate font-medium">{node.label}</span>
													{#if node.kind === 'relay'}
														<span
															class="rounded border px-1 py-0.2 font-mono text-[9.5px] uppercase {active
																? 'border-canvas/40 text-canvas/90'
																: 'border-border-subtle text-ink-dim'}"
														>
															relay
														</span>
													{/if}
												</div>
												<div class="flex shrink-0 items-center gap-1">
													{#if node.online && node.readDisabled}
														<span
															data-mesh-policy-read-disabled-badge={node.id}
															class="rounded border px-1.5 py-0.2 font-mono text-[10px] font-medium {active
																? 'border-canvas/50 bg-canvas/20 text-canvas'
																: 'border-status-warn/50 bg-status-warn/15 text-status-warn'}"
														>
															Read disabled
														</span>
													{:else if node.online && node.enabledCount != null}
														{#if node.canRemoteUpdate}
															<span
																data-mesh-policy-editable-badge={node.id}
																class="rounded border px-1.5 py-0.2 font-mono text-[9.5px] font-medium {active
																	? 'border-canvas/50 bg-canvas/20 text-canvas'
																	: 'border-status-ok/50 bg-status-ok/15 text-status-ok'}"
															>
																UI edit
															</span>
														{/if}
														{#if node.offCount > 0}
															<span
																data-mesh-policy-off-badge={node.id}
																data-mesh-policy-node-count={node.id}
																class="rounded border px-1.5 py-0.2 font-mono text-[10px] font-semibold {active
																	? 'border-canvas/50 bg-canvas/20 text-canvas'
																	: 'border-status-warn/50 bg-status-warn/15 text-status-warn'}"
															>
																{node.offCount} OFF
															</span>
														{:else}
															<span
																data-mesh-policy-node-count={node.id}
																class="rounded border px-1.5 py-0.2 font-mono text-[10px] {active
																	? 'border-canvas/40 bg-canvas/15 text-canvas'
																	: 'border-border-subtle bg-panel text-ink-muted'}"
															>
																{node.enabledCount}/{node.totalCount} ON
															</span>
														{/if}
													{:else if (cached && !cached.online) || !node.online}
														<span class="font-mono text-[10px] {active ? 'text-canvas/90' : 'text-ink-dim'}">offline</span>
													{:else}
														<span class="font-mono text-[10px] {active ? 'text-canvas/90' : 'text-ink-dim'}">…</span>
													{/if}
												</div>
											</div>
											{#if node.online && node.readDisabled}
												<div class="truncate text-[10.5px] {active ? 'text-canvas/90' : 'text-status-warn'}">
													Reading disabled
												</div>
											{:else if node.online && node.disabledLabels.length > 0}
												<div
													class="truncate text-[10.5px] {active ? 'text-canvas/90' : 'text-status-warn'}"
													title="Disabled on {node.rawLabel}: {node.disabledLabels.join(', ')}"
												>
													OFF: {node.disabledLabels.join(', ')}
												</div>
											{:else if node.online && node.enabledCount != null}
												<div class="text-[10.5px] {active ? 'text-canvas/90' : 'text-ink-dim'}">
													{node.canRemoteUpdate ? 'Web UI editing ON' : 'Read-only'}
												</div>
											{:else if !node.online}
												<div class="text-[10.5px] {active ? 'text-canvas/90' : 'text-ink-dim'}">
													Offline
												</div>
											{/if}
										</button>
									{/each}
								</div>
							</div>

							<!-- Selected Node Header -->
							{#if selectedPolicyData && selectedPolicyData.online && !selectedPolicyReadDisabled && !selectedPolicyError}
								<div class="flex flex-wrap items-center justify-between gap-2 px-1">
									<div class="flex items-center gap-2 text-[12px] text-ink-muted">
										<span>{selectedCanRemoteUpdate ? 'Managing' : 'Inspecting'}</span>
										<span class="font-medium text-ink">{selectedPolicyNode.label}</span>
									</div>
									<div class="flex items-center gap-1.5">
										<span class="rounded border border-border-subtle bg-canvas px-1.5 py-0.5 font-mono text-[10.5px] text-ink-muted">
											{enabledFeaturePolicyCount}/{totalFeaturePolicyCount} ON
										</span>
										<span
											class="rounded border px-1.5 py-0.5 font-mono text-[10.5px] {selectedCanRemoteUpdate
												? 'border-status-ok/50 bg-status-ok/15 text-status-ok'
												: 'border-border-subtle bg-canvas text-ink-dim'}"
										>
											{selectedCanRemoteUpdate ? 'UI updates ON' : 'CLI-locked'}
										</span>
									</div>
								</div>
							{/if}

							<!-- Policy State: Loading / Read Disabled / Offline Error / Grouped Policy Cards -->
							{#if !selectedPolicyData && policyLoading}
								<div class="flex items-center justify-center gap-2 rounded-xl border border-border-subtle bg-panel/50 px-4 py-10 text-[12.5px] text-ink-muted">
									<RefreshCw class="h-4 w-4 animate-spin text-ink-dim" />
									<span>Loading Mesh RBAC policies for {selectedPolicyNode.label}…</span>
								</div>
							{:else if selectedPolicyReadDisabled}
								<div
									class="flex flex-col gap-3 rounded-xl border border-status-warn/45 bg-panel/70 px-4 py-4"
									data-mesh-policies-read-disabled
								>
									<div class="flex items-center gap-2 text-[13px] font-medium text-ink">
										<EyeOff class="h-4 w-4 shrink-0 text-status-warn" />
										<span>Reading machine policies is disabled for {selectedPolicyNode.rawLabel}</span>
									</div>
									<div class="flex flex-wrap items-center gap-2">
										<code class="rounded border border-border-subtle bg-canvas px-2.5 py-1 font-mono text-[11px] text-ink">
											lattice policy set policy_read on
										</code>
										<button
											type="button"
											onclick={() =>
												copyText(
													'lattice policy set policy_read on',
													selectedPolicyNode.isLocal
														? 'Copied: lattice policy set policy_read on'
														: `Copied (run on ${selectedPolicyNode.rawLabel}): lattice policy set policy_read on`
												)}
											class="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-canvas px-2.5 py-1 text-[11.5px] text-ink-muted hover:border-border-strong hover:bg-hover hover:text-ink"
										>
											<Copy class="h-3 w-3" />
											<span>Copy</span>
										</button>
										<button
											type="button"
											onclick={() => void fetchMeshPolicyOverview({ preserveCache: true, force: true })}
											disabled={policyLoading}
											class="rounded-lg border border-border-strong bg-canvas px-3 py-1 text-[11.5px] text-ink hover:bg-hover disabled:opacity-50"
										>
											Re-check
										</button>
									</div>
								</div>
							{:else if selectedPolicyError}
								<div
									class="flex flex-col gap-2 rounded-xl border border-border-strong bg-panel/70 px-4 py-4"
									data-mesh-policies-error
								>
									<div class="text-[13px] font-medium text-ink">
										Unable to inspect {selectedPolicyNode.label}
									</div>
									<div class="font-mono text-[11.5px] text-ink-dim">{selectedPolicyError}</div>
									<div class="pt-1">
										<button
											type="button"
											onclick={() => void fetchMeshPolicyOverview({ preserveCache: true, force: true })}
											class="rounded-lg border border-border-strong bg-canvas px-3 py-1 text-[12px] text-ink hover:bg-hover"
										>
											Retry
										</button>
									</div>
								</div>
							{:else if selectedPolicyData}
								{#each groupedPolicyEntries as section (section.category)}
									<div
										class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70"
										data-mesh-policy-category={section.category}
									>
										<div class="flex items-center gap-1.5 border-b border-border-subtle px-4 py-2">
											<span class="text-[11.5px] font-medium tracking-wide text-ink-dim uppercase">
												{section.category}
											</span>
											{#if section.category === 'Policy Access'}
												<InfoPopover
													title="Policy Access"
													items={[
														'Read Machine Policies is ON by default.',
														'Allow Remote Policy Updates is OFF by default and can only be enabled on the host CLI.'
													]}
												/>
											{:else if section.category === 'File Transfer'}
												<InfoPopover
													title="File Transfer (Anti-exfiltration)"
													items={[
														'Controls upload and download independently of File Explorer.',
														'Enforced on both Web UI transfers and peer-to-peer mesh transfers.'
													]}
												/>
											{:else if section.category === 'File Explorer'}
												<InfoPopover
													title="File Explorer"
													items={[
														'Controls folder browsing, renaming, and deletion.',
														'Does not allow uploading or downloading file contents.'
													]}
												/>
											{/if}
										</div>
										<div class="divide-y divide-border-subtle">
											{#each section.entries as entry (entry.key)}
												{@const cliHint = entry.cli_toggle || `lattice policy set ${entry.key} ${entry.enabled ? 'off' : 'on'}`}
												{@const isRemoteUpdateKey = entry.key === 'policy_remote_update'}
												{@const canToggleInUi = selectedCanRemoteUpdate && (!isRemoteUpdateKey || entry.enabled)}
												{@const isMutating = Boolean(policyMutatingKeys[`${selectedPolicyNode.id}:${entry.key}`])}
												<div
													class="flex items-center justify-between gap-3 px-4 py-2.5"
													data-mesh-policy-row={entry.key}
												>
													<div class="min-w-0 flex-1">
														<div class="flex flex-wrap items-center gap-1.5">
															<span class="text-[12.5px] font-medium text-ink">
																{entry.label}
															</span>
															<span
																data-mesh-policy-badge={entry.key}
																class="inline-flex shrink-0 items-center rounded border px-1.5 py-0.2 font-mono text-[10px] font-semibold tracking-wider uppercase {entry.enabled
																	? 'border-ink bg-ink text-canvas'
																	: 'border-border-strong bg-canvas text-ink-dim'}"
															>
																{entry.enabled ? 'ON' : 'OFF'}
															</span>
															{#if isRemoteUpdateKey && !entry.enabled}
																<span class="rounded border border-border-subtle bg-canvas px-1.5 py-0.2 font-mono text-[9.5px] text-ink-dim">
																	CLI-only
																</span>
															{/if}
														</div>
														<div class="mt-0.5 text-[11px] text-ink-dim">
															{entry.description}
														</div>
													</div>
													<div class="flex shrink-0 items-center gap-1.5">
														{#if canToggleInUi}
															<button
																type="button"
																role="switch"
																aria-checked={entry.enabled}
																aria-label="Toggle {entry.label} on {selectedPolicyNode.rawLabel}"
																disabled={isMutating}
																onclick={() => void togglePolicyFeature(selectedPolicyNode.id, entry.key, !entry.enabled)}
																data-mesh-policy-toggle={entry.key}
																class="relative inline-flex h-6 w-11 shrink-0 cursor-pointer items-center rounded-full border transition-colors focus:outline-none focus:ring-2 focus:ring-ink/40 disabled:cursor-wait disabled:opacity-50 {entry.enabled
																	? 'border-ink bg-ink'
																	: 'border-border-strong bg-canvas'}"
															>
																<span
																	class="inline-block h-4 w-4 transform rounded-full transition-transform {entry.enabled
																		? 'translate-x-5.5 bg-canvas'
																		: 'translate-x-1 bg-ink-dim'}"
																></span>
															</button>
														{/if}
														<button
															type="button"
															onclick={() =>
																copyText(
																	cliHint,
																	selectedPolicyNode.isLocal
																		? `Copied: ${cliHint}`
																		: `Copied (run on ${selectedPolicyNode.rawLabel}): ${cliHint}`
																)}
															title={selectedPolicyNode.isLocal
																? `Copy: ${cliHint}`
																: `Copy for ${selectedPolicyNode.rawLabel}: ${cliHint}`}
															aria-label="Copy CLI command for {entry.key}"
															class="inline-flex h-7 shrink-0 items-center gap-1 rounded-md border border-border-subtle bg-canvas px-2 font-mono text-[10.5px] text-ink-muted hover:border-border-strong hover:bg-hover hover:text-ink"
														>
															<Copy class="h-3 w-3" />
															{#if !canToggleInUi}
																<span>CLI</span>
															{/if}
														</button>
													</div>
												</div>
											{/each}
										</div>
									</div>
								{/each}
							{/if}
						</div>
					{:else if activePage === 'experimental'}
						<div class="flex flex-col gap-4">
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<label class="flex cursor-pointer items-center justify-between gap-3 px-4 py-3 text-[13px]">
									<div class="flex min-w-0 flex-1 items-center gap-1.5">
										<span class="font-medium text-ink">Pane close locks</span>
										<InfoPopover
											title="Pane close locks"
											items={[
												'Adds Lock / Unlock to pane menus.',
												'Prevents closing locked panes accidentally.'
											]}
										/>
									</div>
									<input type="checkbox" checked={latticeSettings.data.agentLocks} onchange={(e) => latticeSettings.update('agentLocks', e.currentTarget.checked)} data-setting-toggle="agentLocks" class="h-4 w-4 shrink-0 accent-ink" />
								</label>
								<label class="flex cursor-pointer items-center justify-between gap-3 px-4 py-3 text-[13px]">
									<div class="flex min-w-0 flex-1 items-center gap-1.5">
										<span class="font-medium text-ink">Codex native drag</span>
										<InfoPopover
											title="Codex native drag"
											items={[
												'Passes left-drag directly to Codex for selection & scroll.',
												'Hold Shift+drag to use Lattice selection instead.'
											]}
										/>
									</div>
									<input type="checkbox" checked={latticeSettings.data.codexDrag} onchange={(e) => latticeSettings.update('codexDrag', e.currentTarget.checked)} data-setting-toggle="codexDrag" class="h-4 w-4 shrink-0 accent-ink" />
								</label>
							</div>
						</div>
					{:else if activePage === 'about'}
						<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
							<div class="flex flex-col gap-1 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between">
								<span class="font-medium text-ink">Lattice</span>
								<span class="font-mono text-[12px] text-ink-muted">
									v{updatesStore.snapshot?.web?.currentVersion || '0.2.2'} · Mesh m:w:t:p
								</span>
							</div>
							<div class="flex flex-col gap-1 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between">
								<span class="font-medium text-ink">Tailcat transport</span>
								<span class="font-mono text-[12px] break-words text-ink-muted">tailcat-rust/1.0.0 (100% pure-Rust Noise_IKpsk2 + smoltcp + DERP v2)</span>
							</div>
							<div class="flex flex-col gap-1 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between">
								<span class="font-medium text-ink">This device's load speed</span>
								<div class="flex items-center gap-2">
									<span class="font-mono text-[12px] text-ink-muted">
										{firstPaintMs != null ? `${firstPaintMs} ms` : 'measured on reload'}
									</span>
									{#if firstPaintMs != null}
										<button
											type="button"
											onclick={() => copyText(`Lattice first load: ${firstPaintMs}ms`, 'Copied timing')}
											class="rounded border border-border-strong px-2 py-0.5 text-[11px] text-ink hover:bg-hover"
										>
											Copy
										</button>
									{/if}
								</div>
							</div>
							<div class="flex flex-col gap-1 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between">
								<span class="font-medium text-ink">Web storage engine</span>
								<span class="font-mono text-[12px] break-words text-ink-muted" data-about-storage-engine>
									{#if lattice.storageInfo}
										Turso {lattice.storageInfo.engine_version || '0.8.4'} (pure Rust · SQLite {lattice.storageInfo.sqlite_version} compat)
									{:else}
										Turso (pure Rust embedded SQL)
									{/if}
								</span>
							</div>
							<div class="flex flex-col gap-1 px-4 py-3 text-[13px] sm:flex-row sm:items-center sm:justify-between">
								<span class="font-medium text-ink">Terminal renderer</span>
								<span class="font-mono text-[12px] text-ink-muted">
									{latticeSettings.data.terminalRenderer === 'dom' ? 'DOM' : 'GPU WebGL2 (auto fallback)'}
								</span>
							</div>
						</div>
					{/if}
				</div>
			</div>
			{/if}
		</div>
	</div>
{/if}
