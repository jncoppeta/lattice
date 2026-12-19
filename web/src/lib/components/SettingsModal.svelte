<script lang="ts">
	import {
		Bell,
		Bot,
		Check,
		ChevronDown,
		ChevronRight,
		Copy,
		Cpu,
		FlaskConical,
		Gauge,
		Info,
		Keyboard,
		Laptop,
		Layers,
		MessageSquare,
		Minus,
		Palette,
		Plus,
		RefreshCw,
		Search,
		Server,
		ShieldCheck,
		Terminal,
		Trash2,
		Upload,
		Volume2,
		X
	} from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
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

	let {
		open = false,
		initialPage = 'appearance' as SettingsPageId,
		onClose
	}: {
		open: boolean;
		initialPage?: SettingsPageId;
		onClose: () => void;
	} = $props();

	let activePage = $state<SettingsPageId>('appearance');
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

	// Keep Usage tab continuously fresh while open (immediately on open/host switch + every 25s)
	$effect(() => {
		if (!open || activePage !== 'usage') return;
		const compId = usageTargetCompId;
		usageNow = Date.now();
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
			void lattice.refreshUsage(compId, false);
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
	let netSaving = $state(false);
	let netNotice = $state<string | null>(null);

	// Inline Add Computer form inside PCs & devices (moved out of left sidebar!)
	let addMode = $state<'tailcat' | 'ssh'>('tailcat');
	let addLabel = $state('');
	let addTarget = $state('');
	let addRemotePort = $state(3478);
	let addBusy = $state(false);
	let addError = $state<string | null>(null);
	let showAddForm = $state(false);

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
						'theme dark light system palette base16 markdown editorial tinted colorful plain font size interface terminal chat density comfortable compact language sidebar rows agents order mono logos working indicator'
				},
				{
					id: 'chat',
					label: 'Chat',
					keywords:
						'conversation default view thinking width collapse work enter sends composer paste artifacts quick replies files panel web links wrap code edit text voice microphone dictation'
				},
				{
					id: 'terminal',
					label: 'Terminal',
					keywords:
						'input mode password wheel scroll speed scrollback predictive echo renderer webgl gpu dom key bar haptics double tap osc 52 clipboard images'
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
					keywords: 'keyboard keybindings hotkey record command palette sidebar split zoom'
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

	$effect(() => {
		if (!open) return;
		activePage = initialPage;
		searchQuery = '';
		showLightThemes = latticeSettings.effectiveTheme === 'light';
		void loadLiveSettingsData();
		if (typeof performance !== 'undefined') {
			const nav = performance.getEntriesByType('navigation')[0] as PerformanceNavigationTiming | undefined;
			if (nav && nav.domContentLoadedEventEnd > 0) {
				firstPaintMs = Math.round(nav.domContentLoadedEventEnd);
			}
		}
	});

	$effect(() => {
		if (!open) return;
		const ns = lattice.networkSettings;
		if (ns) {
			netListenPort = ns.listen_port || 3478;
			netRemotePort = ns.default_remote_port || 3478;
			addRemotePort = ns.default_remote_port || 3478;
		}
	});

	async function loadLiveSettingsData() {
		lattice.ensureUsageWarm();
		void lattice.loadNetworkSettings();
		void lattice.loadComputers();
		try {
			const [whRes, tcRes, meshRes] = await Promise.all([
				fetch('/api/alerts/webhook').catch(() => null),
				fetch('/api/tailcat/host').catch(() => null),
				fetch('/api/mesh').catch(() => null)
			]);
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
		if (d.autoTabNames !== DEFAULT_SETTINGS.autoTabNames) n++;
		if (d.sidebarFilter) n++;
		if (d.sidebarPeek) n++;
		if (d.sidebarContext) n++;
		if (d.sidebarAgentTree) n++;
		if (d.sidebarListSwitch) n++;
		if (d.foldHelpers) n++;
		if (d.agentMarks !== 'color') n++;
		if (d.statusIndicators !== 'classic') n++;
		if (d.fileFontSize !== DEFAULT_SETTINGS.fileFontSize) n++;
		if (d.workingStyle !== 'wool') n++;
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
		if (['Control', 'Meta', 'Shift', 'Alt'].includes(e.key)) return;
		const parts: string[] = [];
		if (e.ctrlKey || e.metaKey) parts.push('Mod');
		if (e.shiftKey) parts.push('Shift');
		if (e.altKey) parts.push('Alt');
		const keyName = e.key.length === 1 ? e.key.toUpperCase() : e.key;
		parts.push(keyName);
		const chord = parts.join('+');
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
		const res = await lattice.saveNetworkSettings(netListenPort, netRemotePort);
		netSaving = false;
		netNotice = res.ok
			? res.restartRequired
				? 'Saved. Restart Lattice Web UI to listen on the new port.'
				: 'Network ports saved.'
			: res.error || 'Failed to save ports';
	}

	async function handleAddComputer(e: Event) {
		e.preventDefault();
		addError = null;
		const label = addLabel.trim();
		const target = addTarget.trim();
		if (!label || !target) {
			addError = 'Label and address are required';
			return;
		}
		addBusy = true;
		try {
			await lattice.addComputer(addMode, label, target, Number(addRemotePort) || 3478);
			addLabel = '';
			addTarget = '';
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
		const next = hidden ? cur.filter((x) => x !== id) : [...cur, id];
		latticeSettings.update('hiddenMachines', next);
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
		role="presentation"
		class="fixed inset-0 z-50 flex items-center justify-center bg-black/65 p-3 backdrop-blur-[2px]"
		onclick={(e) => {
			if (e.target === e.currentTarget) onClose();
		}}
		data-settings-modal-backdrop
	>
		<!-- Ovis-parity Settings Dialog -->
		<div
			role="dialog"
			aria-modal="true"
			aria-label="Settings"
			data-settings-modal
			class="flex h-[min(86vh,720px)] w-[min(95vw,920px)] overflow-hidden rounded-xl border border-border-strong bg-canvas text-ink shadow-[0_24px_80px_rgba(0,0,0,0.55)]"
		>
			<!-- Left Nav Rail -->
			<nav
				aria-label="Settings sections"
				class="flex w-[224px] shrink-0 flex-col border-r border-border-subtle bg-panel"
			>
				<div class="px-4 pt-4 pb-2.5">
					<h2 class="text-[15px] font-semibold tracking-tight text-ink">Settings</h2>
					<div class="relative mt-2.5">
						<Search
							class="pointer-events-none absolute top-1/2 left-2.5 h-3.5 w-3.5 -translate-y-1/2 text-ink-dim"
						/>
						<input
							type="text"
							bind:value={searchQuery}
							placeholder="Search settings"
							data-settings-search
							class="h-8 w-full rounded-lg border border-border-strong bg-canvas/80 pr-7 pl-8 text-[12px] text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
						/>
						{#if searchQuery}
							<button
								type="button"
								onclick={() => (searchQuery = '')}
								class="absolute top-1/2 right-2 -translate-y-1/2 text-ink-dim hover:text-ink"
								aria-label="Clear search"
							>
								<X class="h-3 w-3" />
							</button>
						{/if}
					</div>
				</div>

				<div class="flex-1 overflow-y-auto px-2.5 pb-4">
					{#each NAV_GROUPS as group, gi (group.id)}
						{@const visibleItems = matchingPages
							? group.items.filter((it) => matchingPages.some((m) => m.id === it.id))
							: group.items}
						{#if visibleItems.length > 0}
							{#if group.heading}
								<div
									class="mt-3.5 mb-1 px-2.5 text-[11px] font-medium text-ink-dim"
								>
									{group.heading}
								</div>
							{:else if gi > 0}
								<div class="my-2.5 border-t border-border-subtle"></div>
							{/if}
							<div class="flex flex-col gap-0.5">
								{#each visibleItems as item (item.id)}
									{@const selected = activePage === item.id}
									<button
										type="button"
										onclick={() => {
											activePage = item.id;
											searchQuery = '';
										}}
										data-settings-nav={item.id}
										class="flex h-8 w-full items-center gap-2.5 rounded-lg px-2.5 text-left text-[12.5px] transition-colors {selected
											? 'bg-hover font-medium text-ink'
											: 'text-ink-muted hover:bg-hover/60 hover:text-ink'}"
									>
										{#if item.id === 'appearance'}
											<Palette class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else if item.id === 'chat'}
											<MessageSquare class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else if item.id === 'terminal'}
											<Terminal class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else if item.id === 'alerts'}
											<Bell class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else if item.id === 'shortcuts'}
											<Keyboard class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else if item.id === 'agents'}
											<Bot class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else if item.id === 'permissions'}
											<ShieldCheck class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else if item.id === 'models'}
											<Cpu class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else if item.id === 'usage'}
											<Gauge class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else if item.id === 'runtime'}
											<Layers class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else if item.id === 'environments'}
											<Server class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else if item.id === 'experimental'}
											<FlaskConical class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{:else}
											<Info class="h-4 w-4 shrink-0 {selected ? 'text-ink' : 'text-ink-dim'}" />
										{/if}
										<span class="truncate">{item.label}</span>
									</button>
								{/each}
							</div>
						{/if}
					{/each}
				</div>
			</nav>

			<!-- Right Content Pane -->
			<div class="flex min-w-0 flex-1 flex-col bg-canvas">
				<!-- Content Header -->
				<header class="flex h-13 shrink-0 items-center justify-between border-b border-border-subtle px-6">
					<h3 class="text-[15px] font-semibold text-ink" data-settings-page-title>
						{NAV_GROUPS.flatMap((g) => g.items).find((i) => i.id === activePage)?.label ?? 'Settings'}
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

				{#if latticeSettings.saveError}
					<div class="flex items-center justify-between border-b border-border-subtle bg-elevated px-6 py-2 text-xs text-ink-muted">
						<span>Could not sync preferences: {latticeSettings.saveError}</span>
						<button
							type="button"
							onclick={() => void latticeSettings.pushSharedPreferences()}
							class="rounded border border-border-strong px-2 py-0.5 text-[11px] text-ink hover:bg-hover"
						>
							Retry
						</button>
					</div>
				{/if}

				<!-- Scrollable Page Body -->
				<div class="flex-1 overflow-y-auto px-6 py-5" data-settings-body>
					{#if activePage === 'appearance'}
						<div class="flex flex-col gap-4">
							<!-- Theme & Palette Group -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between gap-4 border-b border-border-subtle px-4 py-3">
									<span class="text-[13px] font-medium text-ink">Theme</span>
									<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
										{#each (['dark', 'light', 'system'] as const) as m (m)}
											<button
												type="button"
												onclick={() => setThemeMode(m)}
												data-theme-mode={m}
												class="rounded-md px-3 py-1 capitalize transition-colors {latticeSettings.data.themeMode === m
													? 'bg-elevated font-medium text-ink shadow-xs'
													: 'text-ink-muted hover:text-ink'}"
											>
												{m}
											</button>
										{/each}
									</div>
								</div>

								<!-- Palette Cards -->
								<div class="border-b border-border-subtle px-4 py-3">
									<div class="mb-2.5 flex items-center justify-between">
										<span class="text-[12.5px] text-ink-muted">
											{showLightThemes ? 'Light themes' : 'Dark themes'}
										</span>
										<button
											type="button"
											onclick={() => (showLightThemes = !showLightThemes)}
											class="text-[11.5px] text-ink-muted underline-offset-2 hover:text-ink hover:underline"
										>
											{showLightThemes ? 'Show dark themes' : 'Show light themes'}
										</button>
									</div>
									<div class="grid grid-cols-3 gap-2 sm:grid-cols-4" role="radiogroup" aria-label="Color palette">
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
												class="flex flex-col gap-1.5 rounded-lg border p-2 text-left transition-all {isPicked
													? 'border-ink bg-elevated'
													: 'border-border-subtle bg-canvas/50 hover:border-border-strong'}"
											>
												<div
													class="flex h-9 w-full overflow-hidden rounded border"
													style="background:{pal.canvas}; border-color:{pal.border};"
												>
													<div class="w-4 shrink-0 border-r" style="background:{pal.panel}; border-color:{pal.borderSubtle};"></div>
													<div class="flex flex-1 flex-col justify-center gap-1 px-1.5">
														<div class="h-1.5 w-3/4 rounded-full" style="background:{pal.ink}; opacity:0.85;"></div>
														<div class="h-1 w-1/2 rounded-full" style="background:{pal.accent};"></div>
													</div>
												</div>
												<div class="flex items-center justify-between gap-1">
													<span class="truncate text-[11px] font-medium text-ink">{pal.name}</span>
													{#if isPicked}
														<Check class="h-3 w-3 shrink-0 text-ink" />
													{/if}
												</div>
											</button>
										{/each}
									</div>
									<!-- Custom Base16 / JSON theme import -->
									<div class="mt-2.5 flex items-center justify-between gap-2 pt-1">
										<input
											bind:this={themeFileInput}
											type="file"
											accept=".json"
											class="hidden"
											onchange={handleThemeFileSelect}
										/>
										<span class="text-[11.5px] text-ink-dim">Import custom JSON / Base16 palette</span>
										<button
											type="button"
											onclick={() => themeFileInput?.click()}
											class="inline-flex items-center gap-1.5 rounded-md border border-border-strong bg-canvas px-2.5 py-1 text-[11.5px] text-ink hover:bg-hover"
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

								<!-- Chat Markdown + Live Preview (matches screenshot!) -->
								<div class="px-4 py-3">
									<div class="flex items-center justify-between gap-3">
										<span class="text-[13px] font-medium text-ink">Chat Markdown</span>
										<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
											{#each (['editorial', 'tinted', 'colorful', 'plain'] as const) as ms (ms)}
												<button
													type="button"
													onclick={() => latticeSettings.update('markdownStyle', ms)}
													data-markdown-style-btn={ms}
													class="rounded-md px-2.5 py-1 capitalize transition-colors {latticeSettings.data.markdownStyle === ms
														? 'bg-elevated font-medium text-ink'
														: 'text-ink-muted hover:text-ink'}"
												>
													{ms}
												</button>
											{/each}
										</div>
									</div>
									<!-- Live Markdown Sample Box -->
									<div
										data-testid="markdown-style-sample"
										class="mt-3 rounded-lg border border-border-subtle bg-canvas px-4 py-3 text-[13px] leading-relaxed"
									>
										<div class="text-[15px] font-semibold text-ink">Sample reply</div>
										<p class="mt-1 text-ink-muted">
											A reply with <strong class="font-semibold text-ink">bold</strong>,
											<em class="italic">italic</em> and
											<code
												class="rounded px-1.5 py-0.5 font-mono text-[12px] {latticeSettings.data.markdownStyle === 'plain'
													? 'bg-transparent text-ink'
													: latticeSettings.data.markdownStyle === 'colorful'
														? 'bg-elevated text-sky-400'
														: 'bg-elevated text-ink'}"
											>
												inline code
											</code>.
										</p>
										<ul class="mt-2 list-disc space-y-0.5 pl-5 text-ink-muted">
											<li>A list item</li>
											<li>Another item</li>
										</ul>
										<blockquote
											class="mt-2.5 rounded-r border-l-2 py-1.5 pl-3 text-ink-dim {latticeSettings.data.markdownStyle === 'tinted'
												? 'border-ink-muted bg-elevated/60'
												: latticeSettings.data.markdownStyle === 'colorful'
													? 'border-sky-400/70 bg-elevated/50'
													: 'border-border-strong bg-panel/60'}"
										>
											A quoted note
										</blockquote>
									</div>
								</div>
							</div>

							<!-- Typography Group (exact screenshot rows!) -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between gap-4 border-b border-border-subtle px-4 py-2.5">
									<span class="text-[13px] font-medium text-ink">Interface font size</span>
									<div class="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-canvas px-1 py-0.5">
										<button
											type="button"
											onclick={() => latticeSettings.update('uiFontSize', Math.max(9, latticeSettings.data.uiFontSize - 1))}
											class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
											aria-label="Decrease interface font size"
										>
											<Minus class="h-3.5 w-3.5" />
										</button>
										<span class="min-w-11 text-center font-mono text-[12px] text-ink">{latticeSettings.data.uiFontSize}px</span>
										<button
											type="button"
											onclick={() => latticeSettings.update('uiFontSize', Math.min(20, latticeSettings.data.uiFontSize + 1))}
											class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
											aria-label="Increase interface font size"
										>
											<Plus class="h-3.5 w-3.5" />
										</button>
									</div>
								</div>

								<div class="flex items-center justify-between gap-4 border-b border-border-subtle px-4 py-2.5">
									<span class="text-[13px] font-medium text-ink">Interface font</span>
									<div class="flex items-center gap-2">
										<select
											value={latticeSettings.data.uiFontFamily}
											onchange={(e) => latticeSettings.update('uiFontFamily', e.currentTarget.value)}
											class="h-8 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12.5px] text-ink focus:outline-none"
										>
											<option value="">Default</option>
											<option value="system-ui">System</option>
											<option value='"Noto Sans", sans-serif'>Noto Sans</option>
											<option value="Inter, sans-serif">Inter</option>
										</select>
										<button
											type="button"
											onclick={() => void openFontBrowser('ui')}
											class="inline-flex h-8 items-center gap-1 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12px] text-ink-muted hover:bg-hover hover:text-ink"
										>
											<Search class="h-3 w-3" />
											Browse
										</button>
									</div>
								</div>

								<div class="flex flex-wrap items-center justify-between gap-3 border-b border-border-subtle px-4 py-2.5">
									<span class="text-[13px] font-medium text-ink">Terminal font</span>
									<div class="flex items-center gap-1.5">
										<input
											type="text"
											value={latticeSettings.data.terminalFontFamily}
											onchange={(e) => latticeSettings.update('terminalFontFamily', e.currentTarget.value)}
											class="h-8 w-44 rounded-lg border border-border-strong bg-canvas px-2.5 font-mono text-[11.5px] text-ink focus:outline-none"
										/>
										<button
											type="button"
											onclick={() => void openFontBrowser('terminal')}
											class="inline-flex h-8 items-center gap-1 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12px] text-ink-muted hover:bg-hover hover:text-ink"
										>
											<Search class="h-3 w-3" />
											Browse
										</button>
										<div class="inline-flex items-center gap-0.5 rounded-lg border border-border-subtle bg-canvas px-1 py-0.5">
											<button
												type="button"
												onclick={() => setTerminalSize(latticeSettings.data.terminalFontSize - 1)}
												class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
												aria-label="Decrease terminal font size"
											>
												<Minus class="h-3.5 w-3.5" />
											</button>
											<span class="min-w-10 text-center font-mono text-[12px] text-ink">{latticeSettings.data.terminalFontSize}px</span>
											<button
												type="button"
												onclick={() => setTerminalSize(latticeSettings.data.terminalFontSize + 1)}
												class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
												aria-label="Increase terminal font size"
											>
												<Plus class="h-3.5 w-3.5" />
											</button>
										</div>
									</div>
								</div>

								<div class="flex flex-wrap items-center justify-between gap-3 px-4 py-2.5">
									<span class="text-[13px] font-medium text-ink">Chat font</span>
									<div class="flex items-center gap-1.5">
										<input
											type="text"
											value={latticeSettings.data.chatFontFamily}
											onchange={(e) => latticeSettings.update('chatFontFamily', e.currentTarget.value)}
											class="h-8 w-44 rounded-lg border border-border-strong bg-canvas px-2.5 font-mono text-[11.5px] text-ink focus:outline-none"
										/>
										<button
											type="button"
											onclick={() => void openFontBrowser('chat')}
											class="inline-flex h-8 items-center gap-1 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12px] text-ink-muted hover:bg-hover hover:text-ink"
										>
											<Search class="h-3 w-3" />
											Browse
										</button>
										<div class="inline-flex items-center gap-0.5 rounded-lg border border-border-subtle bg-canvas px-1 py-0.5">
											<button
												type="button"
												onclick={() => latticeSettings.update('chatFontSize', Math.max(9, latticeSettings.data.chatFontSize - 1))}
												class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
												aria-label="Decrease chat font size"
											>
												<Minus class="h-3.5 w-3.5" />
											</button>
											<span class="min-w-10 text-center font-mono text-[12px] text-ink">{latticeSettings.data.chatFontSize}px</span>
											<button
												type="button"
												onclick={() => latticeSettings.update('chatFontSize', Math.min(24, latticeSettings.data.chatFontSize + 1))}
												class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
												aria-label="Increase chat font size"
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

							<!-- Density & Language -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between gap-4 border-b border-border-subtle px-4 py-2.5">
									<span class="text-[13px] font-medium text-ink">Density</span>
									<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
										{#each (['comfortable', 'compact'] as const) as d (d)}
											<button
												type="button"
												onclick={() => latticeSettings.update('density', d)}
												data-density-btn={d}
												class="rounded-md px-3 py-1 capitalize transition-colors {latticeSettings.data.density === d
													? 'bg-elevated font-medium text-ink'
													: 'text-ink-muted hover:text-ink'}"
											>
												{d}
											</button>
										{/each}
									</div>
								</div>
								<div class="flex items-center justify-between gap-4 px-4 py-2.5">
									<span class="text-[13px] font-medium text-ink">Language</span>
									<select
										value={latticeSettings.data.language}
										onchange={(e) => latticeSettings.update('language', e.currentTarget.value as typeof latticeSettings.data.language)}
										class="h-8 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12.5px] text-ink focus:outline-none"
									>
										<option value="system">System</option>
										<option value="en">English</option>
										<option value="zh">中文</option>
										<option value="ja">日本語</option>
										<option value="ko">한국어</option>
									</select>
								</div>
							</div>

							<!-- Sidebar Rows & Agents Order -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between gap-4 border-b border-border-subtle px-4 py-2.5">
									<span class="text-[13px] font-medium text-ink">Sidebar rows</span>
									<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
										<button
											type="button"
											onclick={() => latticeSettings.update('sidebarRows', 'one')}
											class="rounded-md px-3 py-1 transition-colors {latticeSettings.data.sidebarRows === 'one'
												? 'bg-elevated font-medium text-ink'
												: 'text-ink-muted hover:text-ink'}"
										>
											One line
										</button>
										<button
											type="button"
											onclick={() => latticeSettings.update('sidebarRows', 'two')}
											class="rounded-md px-3 py-1 transition-colors {latticeSettings.data.sidebarRows === 'two'
												? 'bg-elevated font-medium text-ink'
												: 'text-ink-muted hover:text-ink'}"
										>
											Two lines
										</button>
									</div>
								</div>

								<div class="flex flex-wrap items-center justify-between gap-3 px-4 py-2.5">
									<span class="text-[13px] font-medium text-ink">Agents order</span>
									<div class="inline-flex flex-wrap rounded-lg border border-border-subtle bg-canvas p-0.5 text-[11.5px]">
										{#each ([['waiting', 'Waiting first'], ['workspace', 'Workspaces'], ['activity', 'Activity'], ['name', 'Name'], ['state', 'By state']] as const) as [val, lbl] (val)}
											<button
												type="button"
												onclick={() => latticeSettings.update('agentOrder', val)}
												class="rounded-md px-2.5 py-1 transition-colors {latticeSettings.data.agentOrder === val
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
											['autoTabNames', 'Name tabs from the first message'],
											['sidebarFilter', 'Show sidebar filter box'],
											['sidebarPeek', 'Show sidebar on hover'],
											['sidebarContext', 'Show context left on agent rows'],
											['sidebarAgentTree', 'Show agents nested under workspaces'],
											['sidebarListSwitch', 'Show All / Workspaces / Agents switcher'],
											['foldHelpers', 'Fold helper panes under their agent']
										] as const) as [key, label] (key)}
											<label class="flex cursor-pointer items-center justify-between px-4 py-2.5 text-[12.5px]">
												<span class="text-ink">{label}</span>
												<input
													type="checkbox"
													checked={Boolean(latticeSettings.data[key])}
													onchange={(e) => latticeSettings.update(key, e.currentTarget.checked)}
													class="h-4 w-4 accent-ink"
												/>
											</label>
										{/each}
										<div class="flex items-center justify-between px-4 py-2.5 text-[12.5px]">
											<span class="text-ink">Agent logos</span>
											<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[11.5px]">
												{#each ([['color', 'Color'], ['mono', 'Monochrome']] as const) as [v, l] (v)}
													<button
														type="button"
														onclick={() => latticeSettings.update('agentMarks', v)}
														class="rounded-md px-2.5 py-0.5 {latticeSettings.data.agentMarks === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
													>
														{l}
													</button>
												{/each}
											</div>
										</div>
										<div class="flex items-center justify-between px-4 py-2.5 text-[12.5px]">
											<span class="text-ink">Status indicators</span>
											<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[11.5px]">
												{#each (['classic', 'dots', 'symbols'] as const) as v (v)}
													<button
														type="button"
														onclick={() => latticeSettings.update('statusIndicators', v)}
														class="rounded-md px-2.5 py-0.5 capitalize {latticeSettings.data.statusIndicators === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
													>
														{v}
													</button>
												{/each}
											</div>
										</div>
										<div class="flex items-center justify-between px-4 py-2.5 text-[12.5px]">
											<span class="text-ink">Working indicator</span>
											<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[11.5px]">
												{#each (['wool', 'spark', 'minimal', 'dot'] as const) as v (v)}
													<button
														type="button"
														onclick={() => latticeSettings.update('workingStyle', v)}
														class="rounded-md px-2.5 py-0.5 capitalize {latticeSettings.data.workingStyle === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
													>
														{v}
													</button>
												{/each}
											</div>
										</div>
										<div class="flex items-center justify-between px-4 py-2.5 text-[12.5px]">
											<span class="text-ink">File viewer text size</span>
											<div class="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-canvas px-1 py-0.5">
												<button
													type="button"
													onclick={() => latticeSettings.update('fileFontSize', Math.max(9, latticeSettings.data.fileFontSize - 1))}
													class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:text-ink"
												>
													<Minus class="h-3 w-3" />
												</button>
												<span class="min-w-10 text-center font-mono text-[11.5px]">{latticeSettings.data.fileFontSize}px</span>
												<button
													type="button"
													onclick={() => latticeSettings.update('fileFontSize', Math.min(24, latticeSettings.data.fileFontSize + 1))}
													class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:text-ink"
												>
													<Plus class="h-3 w-3" />
												</button>
											</div>
										</div>
									</div>
								{/if}
							</div>
						</div>
					{:else if activePage === 'chat'}
						<div class="flex flex-col gap-4">
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Panes open in</span>
									<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
										{#each (['auto', 'chat', 'terminal'] as const) as v (v)}
											<button
												type="button"
												onclick={() => latticeSettings.update('defaultView', v)}
												class="rounded-md px-2.5 py-1 capitalize {latticeSettings.data.defaultView === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
											>
												{v}
											</button>
										{/each}
									</div>
								</div>
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Show thinking</span>
									<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
										{#each (['hidden', 'folded', 'expanded'] as const) as v (v)}
											<button
												type="button"
												onclick={() => latticeSettings.update('showThinking', v)}
												class="rounded-md px-2.5 py-1 capitalize {latticeSettings.data.showThinking === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
											>
												{v}
											</button>
										{/each}
									</div>
								</div>
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Chat width</span>
									<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
										{#each (['narrow', 'default', 'wide', 'full'] as const) as v (v)}
											<button
												type="button"
												onclick={() => latticeSettings.update('chatWidth', v)}
												class="rounded-md px-2.5 py-1 capitalize {latticeSettings.data.chatWidth === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
											>
												{v}
											</button>
										{/each}
									</div>
								</div>
								<label class="flex cursor-pointer items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Collapse work blocks</span>
									<input type="checkbox" checked={latticeSettings.data.foldWork} onchange={(e) => latticeSettings.update('foldWork', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
								</label>
							</div>

							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<label class="flex cursor-pointer items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Enter sends message</span>
									<input type="checkbox" checked={latticeSettings.data.enterSends} onchange={(e) => latticeSettings.update('enterSends', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
								</label>
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Composer buttons</span>
									<div class="flex gap-1.5">
										<button
											type="button"
											onclick={() => latticeSettings.update('composerPasteSend', !latticeSettings.data.composerPasteSend)}
											class="rounded-full border px-2.5 py-1 text-[11.5px] {latticeSettings.data.composerPasteSend ? 'border-ink bg-elevated text-ink' : 'border-border-subtle text-ink-muted'}"
										>
											Paste and send
										</button>
										<button
											type="button"
											onclick={() => latticeSettings.update('composerArtifacts', !latticeSettings.data.composerArtifacts)}
											class="rounded-full border px-2.5 py-1 text-[11.5px] {latticeSettings.data.composerArtifacts ? 'border-ink bg-elevated text-ink' : 'border-border-subtle text-ink-muted'}"
										>
											Artifacts
										</button>
									</div>
								</div>
								<label class="flex cursor-pointer items-center justify-between px-4 py-3 text-[13px]">
									<div>
										<div class="font-medium text-ink">Attach long pastes</div>
										<div class="text-[11.5px] text-ink-dim">Convert pastes over 1,500 chars or 25 lines to file attachments</div>
									</div>
									<input type="checkbox" checked={latticeSettings.data.composerAttachLongPaste} onchange={(e) => latticeSettings.update('composerAttachLongPaste', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
								</label>
							</div>

							<!-- Quick Replies -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<label class="flex cursor-pointer items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Show quick replies above composer</span>
									<input type="checkbox" checked={latticeSettings.data.showQuickReplies} onchange={(e) => latticeSettings.update('showQuickReplies', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
								</label>
								{#if latticeSettings.data.showQuickReplies}
									<div class="border-t border-border-subtle px-4 py-3">
										<div class="flex flex-wrap gap-1.5">
											{#each latticeSettings.data.quickReplies as qr, idx (idx)}
												<span class="inline-flex items-center gap-1 rounded-full border border-border-strong bg-canvas px-2.5 py-0.5 text-[12px] text-ink">
													{qr}
													<button type="button" onclick={() => removeQuickReply(idx)} class="text-ink-dim hover:text-ink" aria-label="Remove">
														<X class="h-3 w-3" />
													</button>
												</span>
											{/each}
										</div>
										<div class="mt-2.5 flex items-center gap-2">
											<input
												type="text"
												bind:value={newQuickReply}
												placeholder="Add quick reply…"
												onkeydown={(e) => {
													if (e.key === 'Enter') {
														e.preventDefault();
														addQuickReply();
													}
												}}
												class="h-8 flex-1 rounded-lg border border-border-strong bg-canvas px-2.5 text-xs text-ink focus:outline-none"
											/>
											<button type="button" onclick={addQuickReply} class="h-8 rounded-lg border border-border-strong bg-elevated px-3 text-xs text-ink hover:bg-hover">
												Add
											</button>
											<button
												type="button"
												onclick={() => latticeSettings.update('quickReplies', [...DEFAULT_SETTINGS.quickReplies])}
												class="h-8 rounded-lg border border-border-subtle px-2.5 text-xs text-ink-muted hover:text-ink"
											>
												Restore defaults
											</button>
										</div>
									</div>
								{/if}
							</div>

							<!-- Files & Links & Voice -->
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Open files</span>
									<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
										{#each ([['popup', 'In a popup'], ['panel', 'Beside the pane']] as const) as [v, l] (v)}
											<button type="button" onclick={() => latticeSettings.update('fileOpen', v)} class="rounded-md px-2.5 py-1 {latticeSettings.data.fileOpen === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}">{l}</button>
										{/each}
									</div>
								</div>
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Web links</span>
									<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
										{#each ([['tab', 'New tab'], ['panel', 'In the app']] as const) as [v, l] (v)}
											<button type="button" onclick={() => latticeSettings.update('webLinks', v)} class="rounded-md px-2.5 py-1 {latticeSettings.data.webLinks === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}">{l}</button>
										{/each}
									</div>
								</div>
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Voice input microphone</span>
									<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
										{#each (['off', 'auto', 'on'] as const) as v (v)}
											<button type="button" onclick={() => latticeSettings.update('voiceInput', v)} class="rounded-md px-2.5 py-1 capitalize {latticeSettings.data.voiceInput === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}">{v}</button>
										{/each}
									</div>
								</div>
							</div>

							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/50">
								<button type="button" onclick={() => (chatMoreOpen = !chatMoreOpen)} class="flex w-full items-center gap-1.5 px-4 py-2.5 text-[12.5px] font-medium text-ink-muted hover:text-ink">
									{#if chatMoreOpen}<ChevronDown class="h-3.5 w-3.5" />{:else}<ChevronRight class="h-3.5 w-3.5" />{/if}
									More settings
								</button>
								{#if chatMoreOpen}
									<div class="divide-y divide-border-subtle border-t border-border-subtle">
										{#each ([
											['autoSendQueued', 'Send queued messages automatically'],
											['wrapCode', 'Wrap long lines in code viewer'],
											['editTextFiles', 'Allow editing text files in explorer'],
											['reopenFileOnReturn', 'Reopen open files on return'],
											['filesPanel', 'Show files panel beside pane'],
											['reuseExternalLinkTab', 'Reuse browser tab for external links']
										] as const) as [k, lbl] (k)}
											<label class="flex cursor-pointer items-center justify-between px-4 py-2.5 text-[12.5px]">
												<span class="text-ink">{lbl}</span>
												<input type="checkbox" checked={Boolean(latticeSettings.data[k])} onchange={(e) => latticeSettings.update(k, e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
											</label>
										{/each}
									</div>
								{/if}
							</div>
						</div>
					{:else if activePage === 'terminal'}
						<div class="flex flex-col gap-4">
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Terminal drawing</span>
									<select
										value={latticeSettings.data.terminalRenderer}
										onchange={(e) => latticeSettings.update('terminalRenderer', e.currentTarget.value as typeof latticeSettings.data.terminalRenderer)}
										data-terminal-renderer-select
										class="h-8 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12.5px] text-ink focus:outline-none"
									>
										<option value="auto">Auto (GPU WebGL2 with fallback)</option>
										<option value="webgl2">GPU (WebGL2)</option>
										<option value="dom">Page text (DOM)</option>
									</select>
								</div>
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Terminal input mode</span>
									<select
										value={latticeSettings.data.terminalInputMode}
										onchange={(e) => latticeSettings.update('terminalInputMode', e.currentTarget.value as 'direct' | 'line')}
										class="h-8 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12.5px] text-ink focus:outline-none"
									>
										<option value="direct">Direct typing</option>
										<option value="line">Input line</option>
									</select>
								</div>
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Wheel scroll speed</span>
									<div class="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-canvas px-1 py-0.5">
										<button type="button" onclick={() => latticeSettings.update('terminalWheelSpeed', Math.max(1, latticeSettings.data.terminalWheelSpeed - 1))} class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:text-ink"><Minus class="h-3.5 w-3.5" /></button>
										<span class="min-w-9 text-center font-mono text-[12px]">{latticeSettings.data.terminalWheelSpeed}×</span>
										<button type="button" onclick={() => latticeSettings.update('terminalWheelSpeed', Math.min(10, latticeSettings.data.terminalWheelSpeed + 1))} class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:text-ink"><Plus class="h-3.5 w-3.5" /></button>
									</div>
								</div>
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Scrollback buffer</span>
									<select
										value={latticeSettings.data.terminalScrollbackMb}
										onchange={(e) => latticeSettings.update('terminalScrollbackMb', Number(e.currentTarget.value) as typeof latticeSettings.data.terminalScrollbackMb)}
										class="h-8 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12.5px] text-ink focus:outline-none"
									>
										{#each ([2, 5, 10, 20, 50] as const) as mb (mb)}
											<option value={mb}>{mb} MB</option>
										{/each}
									</select>
								</div>
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<div>
										<div class="font-medium text-ink">Predictive echo</div>
										<div class="text-[11.5px] text-ink-dim">Echo typed characters locally on high-RTT links</div>
									</div>
									<select
										value={latticeSettings.data.predictiveEcho}
										onchange={(e) => latticeSettings.update('predictiveEcho', e.currentTarget.value as typeof latticeSettings.data.predictiveEcho)}
										class="h-8 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12.5px] text-ink focus:outline-none"
									>
										<option value="off">Off</option>
										<option value="auto">Auto (slow link)</option>
										<option value="always">Always</option>
									</select>
								</div>
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Mobile key bar layout</span>
									<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
										{#each ([['lean', 'Lean'], ['full', 'Basic'], ['custom', 'Custom']] as const) as [v, l] (v)}
											<button type="button" onclick={() => latticeSettings.update('keyBarLayout', v)} class="rounded-md px-2.5 py-1 {latticeSettings.data.keyBarLayout === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}">{l}</button>
										{/each}
									</div>
								</div>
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
											['terminalImages', 'Show inline terminal images'],
											['terminalSecretField', 'Mask password fields on touch keyboards'],
											['terminalKeyboardOnRequest', "Don't open keyboard when tapping terminal"],
											['terminalFoldKeyBar', 'Hide key bar in input line'],
											['terminalAttachButton', 'Show attach button on key bar'],
											['chatKeyRow', 'Show keys over keyboard in Chat'],
											['terminalDoubleTapPaste', 'Double-tap terminal to paste'],
											['keyBarHaptics', 'Vibrate on key bar press']
										] as const) as [k, lbl] (k)}
											<label class="flex cursor-pointer items-center justify-between px-4 py-2.5 text-[12.5px]">
												<span class="text-ink">{lbl}</span>
												<input type="checkbox" checked={Boolean(latticeSettings.data[k])} onchange={(e) => latticeSettings.update(k, e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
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
									<select
										bind:value={webhookKind}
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
						<div class="flex flex-col gap-3">
							<div class="flex items-center justify-between">
								<span class="text-[12.5px] text-ink-muted">Click Record and press any key chord (Escape cancels).</span>
								<button
									type="button"
									onclick={() => latticeSettings.update('shortcutOverrides', {})}
									class="rounded-lg border border-border-strong bg-panel px-2.5 py-1 text-[12px] text-ink-muted hover:bg-hover hover:text-ink"
								>
									Reset shortcuts
								</button>
							</div>
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								{#each DEFAULT_SHORTCUTS as sc (sc.id)}
									{@const bound = latticeSettings.data.shortcutOverrides[sc.id] ?? sc.defaultKey}
									{@const isRec = recordingShortcutId === sc.id}
									<div class="flex items-center justify-between gap-3 px-4 py-2 text-[12.5px]">
										<div>
											<span class="text-ink">{sc.label}</span>
											<span class="ml-2 text-[10.5px] text-ink-dim">{sc.category}</span>
										</div>
										<div class="flex items-center gap-1.5">
											<kbd class="rounded border border-border-strong bg-canvas px-2 py-0.5 font-mono text-[11px] text-ink">
												{isRec ? 'Press keys…' : bound}
											</kbd>
											<button
												type="button"
												onclick={() => (recordingShortcutId = isRec ? null : sc.id)}
												class="rounded border border-border-subtle px-2 py-0.5 text-[11px] text-ink-muted hover:bg-hover hover:text-ink"
											>
												{isRec ? 'Cancel' : 'Record'}
											</button>
											{#if sc.id in latticeSettings.data.shortcutOverrides}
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
							<div class="flex items-center justify-between">
								<span class="text-[12.5px] text-ink-muted">Coding harnesses available on this host.</span>
								<button
									type="button"
									onclick={() => void lattice.refresh({ silent: true })}
									class="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-panel px-2.5 py-1 text-[12px] text-ink-muted hover:bg-hover hover:text-ink"
								>
									<RefreshCw class="h-3 w-3" />
									Check again
								</button>
							</div>
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								{#each AGENT_HARNESS_CATALOG as h (h.id)}
									{@const liveCount = lattice.agents.filter((a) => a.harness === h.id).length}
									<div class="flex items-center justify-between gap-3 px-4 py-3">
										<div>
											<div class="flex items-center gap-2 text-[13px] font-medium text-ink">
												<span>{h.name}</span>
												{#if liveCount > 0}
													<span class="rounded-full border border-border-strong bg-canvas px-2 py-0.5 font-mono text-[10px] text-ink-muted">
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
											class="rounded-lg border border-border-strong bg-canvas px-3 py-1 text-[12px] text-ink hover:bg-hover"
										>
											Open tab
										</button>
									</div>
								{/each}
							</div>
						</div>
					{:else if activePage === 'permissions'}
						<div class="flex flex-col gap-3">
							<div class="flex items-center justify-between gap-2">
								<span class="text-[12.5px] text-ink-muted">Default approval policy when launching new agent panes.</span>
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
										class="rounded-lg border border-border-strong bg-panel px-2.5 py-1 text-[12px] text-ink-muted hover:bg-hover hover:text-ink"
									>
										Skip confirmations for every agent…
									</button>
								{/if}
							</div>
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								{#each AGENT_HARNESS_CATALOG as h (h.id)}
									<div class="flex items-center justify-between gap-4 px-4 py-3 text-[13px]">
										<span class="font-medium text-ink">{h.name}</span>
										<select
											value={latticeSettings.data.agentPermissions[h.id] || 'default'}
											onchange={(e) =>
												latticeSettings.update('agentPermissions', {
													...latticeSettings.data.agentPermissions,
													[h.id]: e.currentTarget.value
												})}
											class="h-8 w-44 shrink-0 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12.5px] text-ink focus:outline-none"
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
						<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
							{#each AGENT_HARNESS_CATALOG as h (h.id)}
								<div class="flex flex-wrap items-center justify-between gap-3 px-4 py-3 text-[13px]">
									<span class="min-w-28 font-medium text-ink">{h.name}</span>
									<div class="flex items-center gap-2">
										<select
											value={latticeSettings.data.agentModels[h.id] || ''}
											onchange={(e) =>
												latticeSettings.update('agentModels', {
													...latticeSettings.data.agentModels,
													[h.id]: e.currentTarget.value
												})}
											class="h-8 w-40 shrink-0 rounded-lg border border-border-strong bg-canvas px-2.5 text-[12px] text-ink focus:outline-none"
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
											class="h-8 w-36 shrink-0 rounded-lg border border-border-strong bg-canvas px-2 text-[12px] text-ink focus:outline-none"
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
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Plan limits in sidebar</span>
									<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
										{#each ([['off', 'Off'], ['used', 'Used'], ['left', 'Remaining']] as const) as [v, l] (v)}
											<button
												type="button"
												onclick={() => latticeSettings.update('showUsage', v)}
												class="rounded-md px-2.5 py-1 {latticeSettings.data.showUsage === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
											>
												{l}
											</button>
										{/each}
									</div>
								</div>
								{#if latticeSettings.data.showUsage !== 'off'}
									<div class="flex items-center justify-between px-4 py-3 text-[13px]">
										<span class="font-medium text-ink">Limit shown at a glance</span>
										<div class="inline-flex rounded-lg border border-border-subtle bg-canvas p-0.5 text-[12px]">
											{#each ([['session', 'Session'], ['week', 'Weekly']] as const) as [v, l] (v)}
												<button
													type="button"
													onclick={() => latticeSettings.update('usageGlance', v)}
													class="rounded-md px-2.5 py-1 {latticeSettings.data.usageGlance === v ? 'bg-elevated font-medium text-ink' : 'text-ink-muted'}"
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
													{#if prov.account}
														<span class="min-w-0 truncate font-mono text-[11px] text-ink-dim" title={prov.account}>
															{prov.account}
														</span>
													{/if}
												</div>

												{#if prob}
													<p class="m-0 text-[11.5px] leading-snug {prov.problem === 'expired' || prov.problem === 'failed'
														? lattice.theme === 'light'
															? 'text-amber-700'
															: 'text-amber-400'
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
																					? lattice.theme === 'light'
																						? 'text-amber-700'
																						: 'text-amber-400'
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
																				? lattice.theme === 'light'
																					? 'bg-amber-600'
																					: 'bg-amber-400'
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
									<p class="px-4 py-4 text-[12px] {lattice.theme === 'light' ? 'text-amber-700' : 'text-amber-400'}">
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
							<!-- This machine runtime facts -->
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between px-4 py-3 text-[13px]">
									<div>
										<div class="font-medium text-ink">Lattice daemon &amp; host</div>
										<div class="font-mono text-[11px] text-ink-dim">
											mesh name: {meshInfo?.self?.name || lattice.computers.find((c) => c.isLocal)?.name || 'local'} · m:w:t:p targeting active
										</div>
									</div>
									<span class="rounded-full border border-border-strong bg-canvas px-2.5 py-0.5 text-[11px] text-ink">
										In use
									</span>
								</div>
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
								<div class="flex items-center justify-between border-t border-border-subtle px-4 py-2.5">
									<span class="text-[11.5px] text-ink-dim">{netNotice || 'Default port is 3478 on both sides.'}</span>
									<button
										type="submit"
										disabled={netSaving}
										class="rounded-lg border border-border-strong bg-elevated px-3 py-1 text-[12px] font-medium text-ink hover:bg-hover disabled:opacity-50"
									>
										{netSaving ? 'Saving…' : 'Save ports'}
									</button>
								</div>
							</form>

							<!-- Tailcat Host Sharing -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between px-4 py-3">
									<div>
										<div class="text-[13px] font-medium text-ink">Share this computer via Tailcat</div>
										<div class="text-[11.5px] text-ink-dim">
											{hostTailcat?.connected ? 'Connected and reachable from remote Web UIs' : 'Expose this computer with an end-to-end encrypted tc… address'}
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
								<div class="flex items-center justify-between gap-3 border-b border-border-subtle px-4 py-3">
									<div class="min-w-0">
										<div class="text-[13px] font-medium text-ink">Computers</div>
										<div class="text-[11.5px] text-ink-dim">
											Connected computers share a mesh (<code class="font-mono text-ink-muted">m:w:t:p</code>) and relay agent messages automatically.
										</div>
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
												placeholder={addMode === 'tailcat' ? 'tc… address' : 'user@host'}
												class="h-8 rounded-lg border border-border-strong bg-panel px-2.5 font-mono text-xs text-ink focus:outline-none sm:col-span-2"
											/>
										</div>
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
										<div class="flex items-center justify-between gap-3 px-4 py-3">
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
												<div class="min-w-0">
													<div class="flex items-center gap-1.5 text-[13px] font-medium text-ink {st === 'offline' ? 'opacity-60' : ''}">
														<span class="truncate">{comp.label}</span>
														{#if comp.name}
															<span class="rounded border border-border-subtle bg-canvas px-1.5 py-0.2 font-mono text-[10px] text-ink-dim">
																{comp.name}
															</span>
														{/if}
														<span class="rounded border border-border-subtle px-1.5 py-0.2 text-[10px] text-ink-dim uppercase">
															{comp.mode}
														</span>
													</div>
													<div class="truncate font-mono text-[11px] text-ink-dim">
														{#if st === 'connected'}
															{comp.latencyMs != null ? `${comp.latencyMs}ms` : 'connected'}{comp.direct === true ? ' · direct UDP' : comp.direct === false ? ` · DERP ${comp.derpRegion || ''}` : ''}
														{:else}
															{st}{comp.lastError ? ` · ${comp.lastError}` : ''}
														{/if}
													</div>
												</div>
											</div>
											<div class="flex shrink-0 items-center gap-1.5">
												{#if !comp.isLocal}
													<button
														type="button"
														onclick={() => void lattice.reconnectMachine(comp.id)}
														class="rounded-md border border-border-subtle px-2 py-1 text-[11.5px] text-ink-muted hover:bg-hover hover:text-ink"
													>
														Reconnect
													</button>
												{/if}
												<button
													type="button"
													onclick={() => {
														onClose();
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
									{/each}
								</div>
							</div>

							<!-- Paired Devices & Viewers -->
							<div class="overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<div class="flex items-center justify-between px-4 py-3">
									<div>
										<div class="text-[13px] font-medium text-ink">Paired devices &amp; active viewers</div>
										<div class="text-[11.5px] text-ink-dim">
											{lattice.viewers.length} active viewer{lattice.viewers.length === 1 ? '' : 's'} · pair phones or remote browsers with a one-time code
										</div>
									</div>
									<button
										type="button"
										onclick={() => {
											onClose();
											void lattice.openDevicesModal();
										}}
										class="rounded-lg border border-border-strong bg-canvas px-3 py-1 text-[12px] text-ink hover:bg-hover"
									>
										Manage devices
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
										<label class="flex cursor-pointer items-center justify-between px-4 py-2.5 text-[12.5px]">
											<div>
												<div class="text-ink">Show Computers list in left sidebar</div>
												<div class="text-[11px] text-ink-dim">Off by default to keep the left sidebar clean and show more agents</div>
											</div>
											<input
												type="checkbox"
												checked={latticeSettings.data.showComputersInSidebar}
												onchange={(e) => latticeSettings.update('showComputersInSidebar', e.currentTarget.checked)}
												class="h-4 w-4 accent-ink"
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
					{:else if activePage === 'experimental'}
						<div class="flex flex-col gap-4">
							<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
								<label class="flex cursor-pointer items-center justify-between px-4 py-3 text-[13px]">
									<div>
										<div class="font-medium text-ink">Named agent groups</div>
										<div class="text-[11.5px] text-ink-dim">Organize sidebar agents into custom named buckets</div>
									</div>
									<input type="checkbox" checked={latticeSettings.data.agentNamedGroups} onchange={(e) => latticeSettings.update('agentNamedGroups', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
								</label>
								{#if latticeSettings.data.agentNamedGroups}
									<div class="px-4 py-2.5">
										<div class="flex flex-wrap gap-1.5">
											{#each latticeSettings.data.agentGroupNames as gn, idx (idx)}
												<span class="inline-flex items-center gap-1 rounded-full border border-border-strong bg-canvas px-2.5 py-0.5 text-[11.5px]">
													{gn}
													<button
														type="button"
														onclick={() => latticeSettings.update('agentGroupNames', latticeSettings.data.agentGroupNames.filter((_, i) => i !== idx))}
														class="text-ink-dim hover:text-ink"
													>
														<X class="h-3 w-3" />
													</button>
												</span>
											{/each}
										</div>
										<div class="mt-2 flex gap-2">
											<input
												type="text"
												bind:value={newGroupName}
												placeholder="New group name…"
												class="h-7 flex-1 rounded border border-border-strong bg-canvas px-2 text-xs text-ink"
											/>
											<button
												type="button"
												onclick={() => {
													const v = newGroupName.trim();
													if (!v) return;
													latticeSettings.update('agentGroupNames', [...latticeSettings.data.agentGroupNames, v]);
													newGroupName = '';
												}}
												class="rounded border border-border-strong bg-elevated px-2.5 text-xs text-ink"
											>
												Add
											</button>
										</div>
									</div>
								{/if}
								<label class="flex cursor-pointer items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Lock pinned agents</span>
									<input type="checkbox" checked={latticeSettings.data.agentLocks} onchange={(e) => latticeSettings.update('agentLocks', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
								</label>
								<label class="flex cursor-pointer items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Codex panes: let Codex select and scroll</span>
									<input type="checkbox" checked={latticeSettings.data.codexDrag} onchange={(e) => latticeSettings.update('codexDrag', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
								</label>
								<label class="flex cursor-pointer items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">Side conversations chip (/btw)</span>
									<input type="checkbox" checked={latticeSettings.data.composerBtw} onchange={(e) => latticeSettings.update('composerBtw', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
								</label>
								<label class="flex cursor-pointer items-center justify-between px-4 py-3 text-[13px]">
									<span class="font-medium text-ink">OpenCode: subagent ends from parent session</span>
									<input type="checkbox" checked={latticeSettings.data.opencodeParentEnds} onchange={(e) => latticeSettings.update('opencodeParentEnds', e.currentTarget.checked)} class="h-4 w-4 accent-ink" />
								</label>
							</div>
						</div>
					{:else if activePage === 'about'}
						<div class="divide-y divide-border-subtle overflow-hidden rounded-xl border border-border-subtle bg-panel/70">
							<div class="flex items-center justify-between px-4 py-3 text-[13px]">
								<span class="font-medium text-ink">Lattice</span>
								<span class="font-mono text-[12px] text-ink-muted">v0.1.0 · Mesh m:w:t:p</span>
							</div>
							<div class="flex items-center justify-between px-4 py-3 text-[13px]">
								<span class="font-medium text-ink">Tailcat transport</span>
								<span class="font-mono text-[12px] text-ink-muted">tailcat-native/0.8.0 (pooled 256 KiB + fast-reconnect)</span>
							</div>
							<div class="flex items-center justify-between px-4 py-3 text-[13px]">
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
							<div class="flex items-center justify-between px-4 py-3 text-[13px]">
								<span class="font-medium text-ink">Terminal renderer</span>
								<span class="font-mono text-[12px] text-ink-muted">
									{latticeSettings.data.terminalRenderer === 'dom' ? 'DOM' : 'GPU WebGL2 (auto fallback)'}
								</span>
							</div>
						</div>
					{/if}
				</div>
			</div>
		</div>
	</div>
{/if}
