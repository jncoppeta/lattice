<script lang="ts">
	import {
		Activity,
		AlertCircle,
		AlertTriangle,
		ArrowLeft,
		ArrowUpRight,
		Check,
		ChevronDown,
		Clock,
		Copy,
		DollarSign,
		Loader2,
		PanelLeftClose,
		PanelLeftOpen,
		PanelRightClose,
		PanelRightOpen,
		Radio,
		RefreshCw,
		Search,
		Send,
		Server,
		SlidersHorizontal,
		Sparkles,
		Trash2,
		Wrench,
		X
	} from 'lucide-svelte';
	import { untrack } from 'svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import TraceDetailInspector from '$lib/components/traces/TraceDetailInspector.svelte';
	import TraceFilterSidebar from '$lib/components/traces/TraceFilterSidebar.svelte';
	import TraceNavPanel from '$lib/components/traces/TraceNavPanel.svelte';
	import TraceOutlierStrip from '$lib/components/traces/TraceOutlierStrip.svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import type { UsageHarnessKind } from '$lib/types';
	import {
		MAX_TRACE_RETENTION_DAYS,
		TRACE_DEFAULT_POLL_MS,
		TRACE_LIVE_POLL_MS,
		buildOtlpPresetMeta,
		clampRetentionDays,
		computeFacetCounts,
		formatBytes,
		formatCostUsd,
		formatLatency,
		formatTokens,
		formatTraceTimestamp,
		groupTraces,
		parseTraceSearchQuery,
		resolvePaneSeatQuery,
		resolveSpanCost,
		resolveSpanTokens,
		spanKindAccent,
		spanMatchesParsedQuery,
		spanMatchesSeatAliases,
		stripHostScopePrefix,
		type MetricsSummaryResult,
		type OtlpExportPreset,
		type TraceGroup,
		type TraceListResult,
		type TraceSettingsPatch,
		type TraceSpan,
		type TraceStatusResult,
		type WaterfallRow
	} from '$lib/traces';

	let {
		mode = 'global',
		computerId = undefined,
		seatId = undefined,
		seatAliases = undefined,
		paneLabel = undefined,
		onClose,
		onOpenGlobal = undefined
	}: {
		mode?: 'global' | 'pane';
		computerId?: string;
		seatId?: string;
		seatAliases?: string[];
		paneLabel?: string;
		onClose: () => void;
		onOpenGlobal?: () => void;
	} = $props();

	let isPaneMode = $derived(mode === 'pane');

	// Target hosts: Global mode merges ALL connected machines by default; Pane mode targets its own host.
	let settingsHostOverride = $state<string | null>(null);
	let connectedHosts = $derived(
		lattice.computers.filter((c) => c.isLocal || c.status === 'connected')
	);
	let connectedHostsKey = $derived(connectedHosts.map((h) => `${h.id}:${h.label}`).join('|'));
	let targetCompId = $derived.by(() => {
		if (isPaneMode && computerId) return computerId;
		if (settingsHostOverride && connectedHosts.some((h) => h.id === settingsHostOverride)) {
			return settingsHostOverride;
		}
		return connectedHosts.find((h) => h.isLocal)?.id || connectedHosts[0]?.id || 'local';
	});
	let activeHost = $derived(lattice.computerById(targetCompId));

	// Data state (supports merged multi-machine spans in Global mode)
	let traceList = $state<TraceListResult | null>(null);
	let traceStatus = $state<TraceStatusResult | null>(null);
	let statusByHost = $state<Record<string, TraceStatusResult>>({});
	let metricsSummary = $state<MetricsSummaryResult | null>(null);
	let loading = $state(false);
	let errorText = $state<string | null>(null);
	let purging = $state(false);
	let purgeMenuOpen = $state(false);
	let purgeMenuEl = $state<HTMLDivElement | null>(null);
	let savingSettings = $state(false);
	let settingsNotice = $state<string | null>(null);
	let liveStream = $state(false);

	// Collapsible layout state (persisted so users keep their quiet workspace!)
	function loadBool(key: string, fallback: boolean): boolean {
		if (typeof window === 'undefined') return fallback;
		try {
			const raw = window.localStorage.getItem(key);
			if (raw === '1') return true;
			if (raw === '0') return false;
		} catch {
			/* ignore */
		}
		return fallback;
	}
	function saveBool(key: string, value: boolean) {
		try {
			window.localStorage.setItem(key, value ? '1' : '0');
		} catch {
			/* ignore */
		}
	}

	const initialMobile = typeof window !== 'undefined' ? window.innerWidth < 768 : false;

	let filtersCollapsed = $state(
		initialMobile
			? true
			: loadBool('lattice:trace:filtersCollapsed', typeof window !== 'undefined' ? window.innerWidth < 1260 : false)
	);
	let histogramCollapsed = $state(loadBool('lattice:trace:histogramCollapsed', false));
	let navCollapsed = $state(initialMobile ? true : loadBool('lattice:trace:navCollapsed', false));
	let detailCollapsed = $state(initialMobile ? true : loadBool('lattice:trace:detailCollapsed', false));
	let paneDetailCollapsed = $state(false);
	let tableCollapsed = $state(false);

	let isMobileLayout = $derived(lattice.isMobile);

	function toggleFiltersCollapsed() {
		const nextCollapsed = !filtersCollapsed;
		filtersCollapsed = nextCollapsed;
		if (!nextCollapsed && isMobileLayout) {
			// Expanding left on mobile collapses right panels so the middle pane is never smushed
			detailCollapsed = true;
			navCollapsed = true;
			tableCollapsed = false;
		}
		if (!isMobileLayout) saveBool('lattice:trace:filtersCollapsed', filtersCollapsed);
	}
	function toggleHistogramCollapsed() {
		histogramCollapsed = !histogramCollapsed;
		saveBool('lattice:trace:histogramCollapsed', histogramCollapsed);
	}
	function toggleNavCollapsed() {
		const nextCollapsed = !navCollapsed;
		navCollapsed = nextCollapsed;
		if (isPaneMode) {
			if (!nextCollapsed && isMobileLayout) {
				// Expanding left Trace Tree on mobile collapses right Inspector
				paneDetailCollapsed = true;
			} else if (nextCollapsed && paneDetailCollapsed) {
				// Never leave both Trace Tree and Inspector collapsed at once
				paneDetailCollapsed = false;
			}
		} else {
			if (!nextCollapsed && isMobileLayout) {
				// Expanding Trace Tree inside mobile peek drawer collapses left Filters & table
				filtersCollapsed = true;
				tableCollapsed = true;
			}
		}
		if (!isMobileLayout) saveBool('lattice:trace:navCollapsed', navCollapsed);
	}
	function togglePaneDetailCollapsed() {
		const nextCollapsed = !paneDetailCollapsed;
		paneDetailCollapsed = nextCollapsed;
		if (nextCollapsed) {
			// Collapsing right Inspector opens Trace Tree so user can pick spans cleanly
			navCollapsed = false;
		} else if (isMobileLayout) {
			// Expanding right Inspector on mobile collapses left Trace Tree
			navCollapsed = true;
		}
	}
	function toggleDetailCollapsed() {
		const nextCollapsed = !detailCollapsed;
		detailCollapsed = nextCollapsed;
		if (nextCollapsed) {
			tableCollapsed = false;
		} else if (isMobileLayout) {
			// Expanding right Inspector on mobile collapses left Filters + Trace Tree and gives full width
			filtersCollapsed = true;
			navCollapsed = true;
			tableCollapsed = true;
		}
		if (!isMobileLayout) saveBool('lattice:trace:detailCollapsed', detailCollapsed);
	}
	function toggleTableCollapsed() {
		tableCollapsed = !tableCollapsed;
		if (tableCollapsed && detailCollapsed) {
			detailCollapsed = false;
			if (isMobileLayout) {
				filtersCollapsed = true;
				navCollapsed = true;
			} else {
				saveBool('lattice:trace:detailCollapsed', false);
			}
		}
	}

	// Langfuse Search, Presets & Facets
	let searchQuery = $state('');
	let presetErrors = $state(false);
	let presetSlow = $state(false);
	let presetCost = $state(false);
	let activePaneOnly = $state(false);
	let tableMode = $state<'observations' | 'traces'>('observations');

	let selectedMachines = $state<string[]>([]);
	let selectedStatuses = $state<string[]>([]);
	let selectedHarnesses = $state<string[]>([]);
	let selectedKinds = $state<string[]>([]);
	let selectedNames = $state<string[]>([]);
	let selectedSeats = $state<string[]>([]);
	let selectedTimeRange = $state<{ startMs: number; endMs: number } | null>(null);

	// Selection & popovers
	let selectedTraceId = $state<string | null>(null);
	let selectedSpanId = $state<string | null>(null);
	let hooksDropdownOpen = $state(false);
	let forwardingOpen = $state(false);
	let copiedKey = $state<string | null>(null);

	// Forwarding & retention form state
	let formRetentionDays = $state(MAX_TRACE_RETENTION_DAYS);
	let formMaxSpans = $state(50_000);
	let formIngestEnabled = $state(true);
	let formIngestPort = $state(4318);
	let formExportPreset = $state<OtlpExportPreset>('none');
	let formExportEndpoint = $state('');
	let formExportHeaders = $state('');
	let formSyncedFromHost = $state<string | null>(null);

	let searchInputEl = $state<HTMLInputElement | null>(null);
	let hooksMenuEl = $state<HTMLDivElement | null>(null);

	function syncSettingsForm(st: TraceStatusResult | null, hostKey: string) {
		if (!st) return;
		formRetentionDays = clampRetentionDays(st.retention_days, st.max_retention_days);
		formMaxSpans = Math.max(100, Number(st.max_spans || 50_000));
		formIngestEnabled = Boolean(st.otlp_ingest?.enabled ?? true);
		const portMatch = String(st.otlp_ingest?.bind || st.otlp_ingest?.endpoint || '').match(/:(\d+)/);
		formIngestPort = portMatch ? Number(portMatch[1]) : 4318;
		const preset = (st.otlp_export?.preset || (st.otlp_export?.enabled ? 'custom' : 'none')) as OtlpExportPreset;
		formExportPreset = preset;
		formExportEndpoint = st.otlp_export?.endpoint || '';
		formExportHeaders = '';
		formSyncedFromHost = hostKey;
	}

	function selectPreset(preset: OtlpExportPreset) {
		formExportPreset = preset;
		const meta = buildOtlpPresetMeta(preset);
		if (preset === 'none') {
			formExportEndpoint = '';
		} else if (!formExportEndpoint || preset === 'langfuse' || preset === 'jaeger') {
			formExportEndpoint = meta.defaultEndpoint;
		}
	}

	let displaySeatId = $derived(seatId ? stripHostScopePrefix(seatId) : '');

	let effectivePaneAliases = $derived.by<string[]>(() => {
		if (isPaneMode) {
			const list = [...(seatAliases ?? []), seatId ?? ''].filter(Boolean);
			return Array.from(new Set(list));
		}
		if (activePaneOnly) {
			const p = lattice.activePane;
			const list = [
				p?.seat,
				p?.id,
				p?.code,
				lattice.activeTargetCode,
				lattice.activeFullAddress
			].filter(Boolean) as string[];
			return Array.from(new Set(list));
		}
		return [];
	});

	let parsedQuery = $derived(parseTraceSearchQuery(searchQuery));

	let serverFilterParams = $derived.by<{
		seat_id?: string;
		harness?: string;
		trace_id?: string;
		limit: number;
	}>(() => {
		const params: { seat_id?: string; harness?: string; trace_id?: string; limit: number } = {
			limit: 1000
		};
		if (isPaneMode) {
			const paneSeat = resolvePaneSeatQuery(effectivePaneAliases);
			if (paneSeat) params.seat_id = paneSeat;
		} else {
			if (parsedQuery.seat.length === 1) params.seat_id = parsedQuery.seat[0];
			else if (selectedSeats.length === 1) params.seat_id = selectedSeats[0];

			if (parsedQuery.harness.length === 1) params.harness = parsedQuery.harness[0];
			else if (selectedHarnesses.length === 1) params.harness = selectedHarnesses[0];

			if (parsedQuery.trace.length === 1) params.trace_id = parsedQuery.trace[0];
		}
		return params;
	});

	let serverFilterKey = $derived(JSON.stringify(serverFilterParams));

	let loadSeq = 0;
	let inFlightLoad = false;

	async function loadAll(opts: { silent?: boolean } = {}) {
		if (opts.silent && inFlightLoad) return;
		const seq = ++loadSeq;
		inFlightLoad = true;
		if (!opts.silent) loading = true;
		errorText = null;
		const listParams = { ...serverFilterParams };

		if (isPaneMode) {
			const cid = targetCompId;
			const host = lattice.computerById(cid);
			try {
				const [listRes, statusRes, metricsRes] = await Promise.all([
					lattice.fetchTraceList(listParams, cid),
					lattice.fetchTraceStatus(cid),
					lattice.fetchMetricsSummary({}, cid).catch(() => null)
				]);
				if (seq !== loadSeq) return;
				const taggedTraces = (listRes?.traces ?? []).map((sp) => ({
					...sp,
					machine_id: cid,
					machine_label: host?.label || 'This computer'
				}));
				traceList = { ...listRes, traces: taggedTraces };
				traceStatus = statusRes;
				statusByHost = statusRes ? { [cid]: statusRes } : {};
				metricsSummary = metricsRes;
				if (formSyncedFromHost !== cid) {
					syncSettingsForm(statusRes, cid);
				}
			} catch (err) {
				if (seq !== loadSeq) return;
				const msg = err instanceof Error ? err.message : 'Unable to fetch traces from daemon';
				errorText = /method not found/i.test(msg)
					? 'This host daemon does not support native tracing yet — update lattice CLI to enable trace.list / trace.status.'
					: msg;
			} finally {
				if (seq === loadSeq) {
					inFlightLoad = false;
					if (!opts.silent) loading = false;
				}
			}
			return;
		}

		// Global mode: fetch & merge traces from ALL connected machines in parallel!
		const hosts = connectedHosts.length > 0 ? connectedHosts : [{ id: 'local', label: 'This computer', isLocal: true }];
		try {
			const perHost = await Promise.all(
				hosts.map(async (h) => {
					try {
						const [listRes, statusRes, metricsRes] = await Promise.all([
							lattice.fetchTraceList(listParams, h.id),
							lattice.fetchTraceStatus(h.id).catch(() => null),
							lattice.fetchMetricsSummary({}, h.id).catch(() => null)
						]);
						return { host: h, ok: true as const, listRes, statusRes, metricsRes };
					} catch (err) {
						return { host: h, ok: false as const, err };
					}
				})
			);
			if (seq !== loadSeq) return;

			const mergedSpans: TraceSpan[] = [];
			const nextStatuses: Record<string, TraceStatusResult> = {};
			let totalReported = 0;
			let totalIn = 0;
			let totalOut = 0;
			let totalCost = 0;
			let primaryList: TraceListResult | null = null;
			let primaryStatus: TraceStatusResult | null = null;
			let firstErr: unknown = null;

			for (const r of perHost) {
				if (!r.ok) {
					if (!firstErr) firstErr = r.err;
					continue;
				}
				if (r.statusRes) {
					nextStatuses[r.host.id] = r.statusRes;
					if (r.host.id === targetCompId || !primaryStatus) primaryStatus = r.statusRes;
				}
				if (r.listRes) {
					if (r.host.id === targetCompId || !primaryList) primaryList = r.listRes;
					totalReported += Number(r.listRes.total || r.listRes.traces?.length || 0);
					for (const sp of r.listRes.traces ?? []) {
						mergedSpans.push({
							...sp,
							machine_id: r.host.id,
							machine_label: r.host.label
						});
					}
				}
				if (r.metricsRes?.totals) {
					totalIn += Number(r.metricsRes.totals.input_tokens || 0);
					totalOut += Number(r.metricsRes.totals.output_tokens || 0);
					totalCost += Number(r.metricsRes.totals.cost_usd || 0);
				}
			}

			if (!primaryList && firstErr) {
				const msg = firstErr instanceof Error ? firstErr.message : 'Unable to fetch traces from daemon';
				errorText = /method not found/i.test(msg)
					? 'This host daemon does not support native tracing yet — update lattice CLI to enable trace.list / trace.status.'
					: msg;
				return;
			}

			mergedSpans.sort((a, b) => {
				const ta = a.started_at ? Date.parse(a.started_at) : 0;
				const tb = b.started_at ? Date.parse(b.started_at) : 0;
				return tb - ta;
			});

			traceList = {
				...(primaryList ?? { traces: [], total: 0, retention_days: MAX_TRACE_RETENTION_DAYS, max_retention_days: MAX_TRACE_RETENTION_DAYS }),
				traces: mergedSpans,
				total: totalReported
			};
			statusByHost = nextStatuses;
			traceStatus = nextStatuses[targetCompId] ?? primaryStatus;
			metricsSummary = {
				totals: {
					spans: mergedSpans.length,
					input_tokens: totalIn,
					output_tokens: totalOut,
					cost_usd: totalCost
				}
			};
			if (formSyncedFromHost !== targetCompId && traceStatus) {
				syncSettingsForm(traceStatus, targetCompId);
			}
		} finally {
			if (seq === loadSeq) {
				inFlightLoad = false;
				if (!opts.silent) loading = false;
			}
		}
	}

	let activePollIntervalMs = $derived(liveStream ? TRACE_LIVE_POLL_MS : TRACE_DEFAULT_POLL_MS);

	$effect(() => {
		void targetCompId;
		void connectedHostsKey;
		void activePaneOnly;
		void seatId;
		void serverFilterKey;
		const timer = setTimeout(() => {
			void untrack(() => loadAll());
		}, 120);
		return () => clearTimeout(timer);
	});

	// Default 5s auto-refresh; toggles to active 1s streaming when Live is enabled.
	$effect(() => {
		const intervalMs = activePollIntervalMs;
		const isLive = liveStream;
		if (isLive) {
			void untrack(() => loadAll({ silent: true }));
		}
		const poll = setInterval(() => {
			if (typeof document !== 'undefined' && document.visibilityState !== 'visible') return;
			void untrack(() => loadAll({ silent: true }));
		}, intervalMs);
		return () => clearInterval(poll);
	});

	// When Live is active, immediately pull incoming traces whenever an agent pane reports activity.
	let liveActivityVersion = $derived.by(() => {
		if (!liveStream) return 0;
		const seqMap = lattice.agentActivitySeq;
		let total = 0;
		for (const key in seqMap) {
			total += seqMap[key] || 0;
		}
		return total;
	});

	let lastSeenActivityVersion = 0;
	$effect(() => {
		const ver = liveActivityVersion;
		if (!liveStream || ver === 0 || ver === lastSeenActivityVersion) {
			lastSeenActivityVersion = ver;
			return;
		}
		lastSeenActivityVersion = ver;
		const timer = setTimeout(() => {
			if (typeof document !== 'undefined' && document.visibilityState !== 'visible') return;
			void untrack(() => loadAll({ silent: true }));
		}, 200);
		return () => clearTimeout(timer);
	});

	$effect(() => {
		if (!hooksDropdownOpen && !purgeMenuOpen) return;
		if (typeof document === 'undefined') return;
		const onDown = (ev: PointerEvent) => {
			const t = ev.target as Node | null;
			if (hooksDropdownOpen && (!hooksMenuEl || !t || !hooksMenuEl.contains(t))) {
				hooksDropdownOpen = false;
			}
			if (purgeMenuOpen && (!purgeMenuEl || !t || !purgeMenuEl.contains(t))) {
				purgeMenuOpen = false;
			}
		};
		document.addEventListener('pointerdown', onDown, true);
		return () => document.removeEventListener('pointerdown', onDown, true);
	});

	async function handlePurgeHost(hostId: string | 'all') {
		if (purging) return;
		purgeMenuOpen = false;
		purging = true;
		try {
			const targets =
				hostId === 'all'
					? connectedHosts.length > 0
						? connectedHosts
						: [{ id: 'local', label: 'This computer' }]
					: [
							connectedHosts.find((h) => h.id === hostId) ?? {
								id: hostId,
								label: lattice.computerById(hostId)?.label || hostId
							}
						];
			let totalPruned = 0;
			let totalRemaining = 0;
			let failedHosts = 0;
			for (const h of targets) {
				try {
					const res = await lattice.pruneTraces({ all: true }, h.id);
					totalPruned += Number(res.pruned || 0);
					totalRemaining += Number(res.remaining || 0);
				} catch {
					failedHosts += 1;
				}
			}
			const scopeLabel = hostId === 'all' ? 'all machines' : targets[0]?.label || hostId;
			if (failedHosts === targets.length) {
				lattice.showToast(`Failed to purge traces on ${scopeLabel}`);
			} else if (totalRemaining > 0 && totalPruned === 0) {
				lattice.showToast(
					`Purged 0 spans on ${scopeLabel} (${totalRemaining.toLocaleString()} remaining — update lattice CLI for full purge)`
				);
			} else {
				lattice.showToast(
					`Purged ${totalPruned.toLocaleString()} spans on ${scopeLabel}${totalRemaining > 0 ? ` (${totalRemaining.toLocaleString()} remaining)` : ''}`
				);
			}
			selectedTraceId = null;
			selectedSpanId = null;
			await loadAll();
		} catch (err) {
			lattice.showToast(err instanceof Error ? err.message : 'Trace purge failed');
		} finally {
			purging = false;
		}
	}

	async function handleSaveSettings(e: SubmitEvent) {
		e.preventDefault();
		if (savingSettings) return;
		savingSettings = true;
		settingsNotice = null;
		const patch: TraceSettingsPatch = {
			trace_retention_days: clampRetentionDays(formRetentionDays, traceStatus?.max_retention_days),
			trace_max_spans: Math.max(100, Math.round(Number(formMaxSpans) || 50_000)),
			otlp_ingest_enabled: formIngestEnabled,
			otlp_ingest_port: Math.max(1024, Math.min(65535, Math.round(Number(formIngestPort) || 4318))),
			otlp_export_enabled: formExportPreset !== 'none',
			otlp_export_preset: formExportPreset,
			otlp_export_endpoint: formExportPreset === 'none' ? '' : formExportEndpoint.trim()
		};
		if (formExportHeaders.trim()) {
			patch.otlp_export_headers = formExportHeaders.trim();
		}
		try {
			await lattice.updateTraceSettings(patch, targetCompId);
			formExportHeaders = '';
			settingsNotice = 'Saved trace retention & OTLP forwarding settings.';
			lattice.showToast('Updated trace settings');
			formSyncedFromHost = null;
			await loadAll();
		} catch (err) {
			settingsNotice = err instanceof Error ? err.message : 'Failed to save trace settings';
		} finally {
			savingSettings = false;
		}
	}

	function copyText(key: string, value: string) {
		if (!value) return;
		void navigator.clipboard
			?.writeText(value)
			.then(() => {
				copiedKey = key;
				setTimeout(() => {
					if (copiedKey === key) copiedKey = null;
				}, 1500);
			})
			.catch(() => {});
	}

	// Facets, structured search & instant local filtering (zero round-trip lag!)
	let rawSpans = $derived<TraceSpan[]>(traceList?.traces ?? []);
	let allGroups = $derived<TraceGroup[]>(groupTraces(rawSpans));
	// Flatten paired/normalized spans from groups so synthetic paired Turn spans appear seamlessly in table & facets
	let allSpans = $derived<TraceSpan[]>(allGroups.flatMap((g) => g.rows.map((r) => r.span)));
	let facets = $derived(
		computeFacetCounts(
			allSpans,
			isPaneMode ? [] : connectedHosts.map((h) => h.label)
		)
	);

	let totalErrorsCount = $derived(allSpans.filter((s) => s.status === 'error').length);
	let totalSlowCount = $derived(allSpans.filter((s) => (s.latency_ms ?? 0) >= 500).length);
	let totalComputedCostUsd = $derived(
		allGroups.reduce((acc, g) => acc + (g.costUsd || 0), 0)
	);
	let totalComputedTokens = $derived(
		allGroups.reduce(
			(acc, g) => ({ in: acc.in + g.inputTokens, out: acc.out + g.outputTokens }),
			{ in: 0, out: 0 }
		)
	);

	let filteredSpans = $derived.by<TraceSpan[]>(() => {
		const aliases = effectivePaneAliases;
		return allSpans.filter((sp) => {
			if (aliases.length > 0 && !spanMatchesSeatAliases(sp, aliases)) return false;
			if (!spanMatchesParsedQuery(sp, parsedQuery)) return false;
			if (presetErrors && sp.status !== 'error') return false;
			if (presetSlow && (sp.latency_ms ?? 0) < 500) return false;
			if (presetCost && resolveSpanCost(sp).costUsd <= 0) return false;
			if (selectedStatuses.length > 0 && !selectedStatuses.includes(String(sp.status || 'ok').toLowerCase())) {
				return false;
			}
			const mLabel = String(sp.machine_label || sp.machine_id || '').trim();
			if (selectedMachines.length > 0 && (!mLabel || !selectedMachines.includes(mLabel))) return false;
			const h = String(sp.harness || sp.agent || '').trim();
			if (selectedHarnesses.length > 0 && !selectedHarnesses.includes(h)) return false;
			const k = String(sp.kind || 'span').toLowerCase();
			if (selectedKinds.length > 0 && !selectedKinds.includes(k)) return false;
			if (selectedNames.length > 0 && !selectedNames.includes(sp.name)) return false;
			if (selectedSeats.length > 0 && (!sp.seat_id || !selectedSeats.includes(sp.seat_id))) return false;
			if (selectedTimeRange) {
				const t = sp.started_at ? Date.parse(sp.started_at) : 0;
				if (t < selectedTimeRange.startMs || t > selectedTimeRange.endMs) return false;
			}
			return true;
		});
	});

	let filteredTraceIdSet = $derived(
		new Set(filteredSpans.map((s) => `${s.machine_id || ''}::${s.trace_id || s.span_id}`))
	);
	let filteredGroups = $derived<TraceGroup[]>(
		allGroups.filter((g) => filteredTraceIdSet.has(`${g.machineIds[0] || ''}::${g.traceId}`))
	);

	// Observations table rows (sorted newest first, paired with their full TraceGroup so clicking opens full trace!)
	interface ObservationTableItem {
		span: TraceSpan;
		group: TraceGroup;
		row: WaterfallRow;
	}

	let tableItems = $derived.by<ObservationTableItem[]>(() => {
		const groupMap = new Map<string, TraceGroup>();
		const rowMap = new Map<string, WaterfallRow>();
		for (const g of allGroups) {
			const gKey = `${g.machineIds[0] || ''}::${g.traceId}`;
			groupMap.set(gKey, g);
			for (const r of g.rows) rowMap.set(`${r.span.machine_id || ''}::${r.span.span_id}`, r);
		}
		if (tableMode === 'traces') {
			return filteredGroups
				.filter((g) => g.rows[0])
				.map((g) => ({
					span: g.rows[0].span,
					group: g,
					row: g.rows[0]
				}));
		}
		const items: ObservationTableItem[] = [];
		for (const sp of filteredSpans) {
			const tid = `${sp.machine_id || ''}::${sp.trace_id || sp.span_id}`;
			const g = groupMap.get(tid);
			const r = rowMap.get(`${sp.machine_id || ''}::${sp.span_id}`);
			if (g && r) items.push({ span: sp, group: g, row: r });
		}
		items.sort((a, b) => b.row.startMs - a.row.startMs);
		return items;
	});

	let selectedGroup = $derived.by<TraceGroup | null>(() => {
		if (filteredGroups.length === 0) return null;
		if (selectedTraceId) {
			const match = filteredGroups.find((g) => g.traceId === selectedTraceId);
			if (match) return match;
		}
		return filteredGroups[0];
	});

	let selectedRow = $derived.by<WaterfallRow | null>(() => {
		const g = selectedGroup;
		if (!g || g.rows.length === 0) return null;
		if (selectedSpanId) {
			const match = g.rows.find((r) => r.span.span_id === selectedSpanId);
			if (match) return match;
		}
		// Prefer first failing span when triage error preset is active, else root
		if (presetErrors) {
			const errRow = g.rows.find((r) => r.span.status === 'error');
			if (errRow) return errRow;
		}
		return g.rows[0];
	});

	function selectTableItem(item: ObservationTableItem) {
		selectedTraceId = item.group.traceId;
		selectedSpanId = item.span.span_id;
		if (detailCollapsed) {
			detailCollapsed = false;
			if (isMobileLayout) {
				filtersCollapsed = true;
				navCollapsed = true;
				tableCollapsed = true;
			} else {
				saveBool('lattice:trace:detailCollapsed', false);
			}
		}
	}

	function toggleFacet(facet: 'machine' | 'status' | 'harness' | 'kind' | 'name' | 'seat', value: string) {
		const toggleIn = (arr: string[]) =>
			arr.includes(value) ? arr.filter((v) => v !== value) : [...arr, value];
		if (facet === 'machine') selectedMachines = toggleIn(selectedMachines);
		else if (facet === 'status') selectedStatuses = toggleIn(selectedStatuses);
		else if (facet === 'harness') selectedHarnesses = toggleIn(selectedHarnesses);
		else if (facet === 'kind') selectedKinds = toggleIn(selectedKinds);
		else if (facet === 'name') selectedNames = toggleIn(selectedNames);
		else if (facet === 'seat') selectedSeats = toggleIn(selectedSeats);
	}

	function clearAllFilters() {
		searchQuery = '';
		presetErrors = false;
		presetSlow = false;
		presetCost = false;
		activePaneOnly = false;
		selectedMachines = [];
		selectedStatuses = [];
		selectedHarnesses = [];
		selectedKinds = [];
		selectedNames = [];
		selectedSeats = [];
		selectedTimeRange = null;
	}

	function stepObservation(delta: number) {
		// Step within the selected trace's rows first (just like Langfuse K/J); if at boundary, step table items
		const g = selectedGroup;
		if (g && g.rows.length > 1 && selectedRow) {
			const idx = g.rows.findIndex((r) => r.span.span_id === selectedRow.span.span_id);
			const next = idx + delta;
			if (next >= 0 && next < g.rows.length) {
				selectedSpanId = g.rows[next].span.span_id;
				return;
			}
		}
		if (tableItems.length === 0) return;
		const curIdx = tableItems.findIndex((i) => i.span.span_id === selectedRow?.span.span_id);
		const nextIdx =
			curIdx < 0 ? 0 : Math.max(0, Math.min(tableItems.length - 1, curIdx + delta));
		const nextItem = tableItems[nextIdx];
		selectedTraceId = nextItem.group.traceId;
		selectedSpanId = nextItem.span.span_id;
	}

	function jumpToSeat(seatAddr: string) {
		if (!seatAddr) return;
		for (const ws of lattice.workspaces) {
			for (const tab of ws.tabs) {
				for (const pane of tab.panes) {
					const suffix = `${ws.code}:${tab.code}:${pane.code}`;
					if (
						pane.id === seatAddr ||
						pane.seat === seatAddr ||
						seatAddr === suffix ||
						seatAddr.endsWith(`:${suffix}`)
					) {
						onClose();
						lattice.focusPane(ws.id, tab.id, pane.id);
						return;
					}
				}
			}
		}
		copyText('seat-jump', seatAddr);
		lattice.showToast(`Copied pane address ${seatAddr}`);
	}

	function handleKeydown(e: KeyboardEvent) {
		const tag = (e.target as HTMLElement | null)?.tagName?.toLowerCase();
		if (tag === 'input' || tag === 'textarea' || tag === 'select') return;
		if (e.key === '/') {
			e.preventDefault();
			searchInputEl?.focus();
			return;
		}
		if (e.key === 'j' || e.key === 'ArrowDown') {
			e.preventDefault();
			stepObservation(1);
			return;
		}
		if (e.key === 'k' || e.key === 'ArrowUp') {
			e.preventDefault();
			stepObservation(-1);
			return;
		}
		if (e.key === '[' && !isPaneMode) {
			e.preventDefault();
			toggleFiltersCollapsed();
			return;
		}
		if (e.key === ']' && !isPaneMode) {
			e.preventDefault();
			toggleDetailCollapsed();
		}
	}

	function asHarnessKind(raw: string | null | undefined): UsageHarnessKind | null {
		const s = String(raw || '').toLowerCase();
		if (
			s === 'claude' ||
			s === 'codex' ||
			s === 'opencode' ||
			s === 'agy' ||
			s === 'grok' ||
			s === 'gemini' ||
			s === 'cursor-agent'
		) {
			return s;
		}
		if (s.includes('claude')) return 'claude';
		if (s.includes('codex')) return 'codex';
		if (s.includes('opencode')) return 'opencode';
		if (s.includes('agy') || s.includes('antigravity')) return 'agy';
		if (s.includes('grok')) return 'grok';
		if (s.includes('cursor')) return 'cursor-agent';
		return null;
	}

	let installedHarnessesCount = $derived(
		(traceStatus?.harnesses ?? []).filter((h) => h.hook_installed).length
	);
	let totalHarnessesCount = $derived((traceStatus?.harnesses ?? []).length);
	let otlpIngestEndpoint = $derived(
		traceStatus?.otlp_ingest?.endpoint ||
			traceList?.otlp_ingest?.endpoint ||
			'http://127.0.0.1:4318/v1/traces'
	);
	let otlpIngestShort = $derived(
		otlpIngestEndpoint.replace(/^https?:\/\//, '').replace(/\/v1\/traces$/, '')
	);
	let otlpExportActive = $derived(
		Boolean(traceStatus?.otlp_export?.enabled ?? traceList?.otlp_export?.enabled)
	);
	let otlpExportPresetLabel = $derived(
		buildOtlpPresetMeta(
			(traceStatus?.otlp_export?.preset || traceList?.otlp_export?.preset || 'none') as OtlpExportPreset
		).label
	);
	let retentionDaysDisplay = $derived(
		clampRetentionDays(
			traceStatus?.retention_days ?? traceList?.retention_days ?? MAX_TRACE_RETENTION_DAYS,
			traceStatus?.max_retention_days ?? traceList?.max_retention_days ?? MAX_TRACE_RETENTION_DAYS
		)
	);
	let presetMeta = $derived(buildOtlpPresetMeta(formExportPreset));
	let hasAnyActiveFilter = $derived(
		Boolean(
			searchQuery.trim() ||
				presetErrors ||
				presetSlow ||
				presetCost ||
				activePaneOnly ||
				selectedMachines.length > 0 ||
				selectedStatuses.length > 0 ||
				selectedHarnesses.length > 0 ||
				selectedKinds.length > 0 ||
				selectedNames.length > 0 ||
				selectedSeats.length > 0 ||
				selectedTimeRange
		)
	);
</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<div
	role="region"
	aria-label={isPaneMode ? 'Pane session traces' : 'Tracing'}
	data-trace-viewer={mode}
	data-trace-poll-ms={activePollIntervalMs}
	onkeydown={handleKeydown}
	class="flex h-full min-h-0 w-full min-w-0 flex-col overflow-hidden bg-canvas text-ink"
>
	<!-- TOP BAR: Calm single-line header strictly matching Lattice Light & Dark chrome -->
	<header
		class="flex h-11 shrink-0 items-center justify-between gap-1.5 border-b border-border-subtle bg-panel/90 pr-2.5 sm:gap-2 sm:pr-4 {isPaneMode
			? 'pl-3'
			: lattice.isMobile
				? 'pl-[44px]'
				: !lattice.sidebarOpen
					? 'pl-[48px]'
					: 'pl-4'}"
	>
		<div class="flex min-w-0 items-center gap-1.5 overflow-x-auto sm:gap-2">
			{#if !isPaneMode}
				<button
					type="button"
					onclick={onClose}
					data-trace-back-btn
					class="inline-flex h-7 shrink-0 items-center gap-1 rounded-md border border-border-subtle bg-canvas px-1.5 text-xs font-medium text-ink-muted transition-colors hover:border-border-strong hover:text-ink sm:px-2"
					title="Return to terminals (Esc or click Trace icon)"
				>
					<ArrowLeft class="h-3.5 w-3.5" />
					<span>Terminals</span>
				</button>
			{/if}

			<div class="flex shrink-0 items-center gap-1.5">
				<Activity class="hidden h-4 w-4 text-ink sm:block" />
				<h2 class="text-sm font-semibold tracking-tight text-ink">
					{isPaneMode ? `Session Traces${paneLabel ? ` · ${paneLabel}` : ''}` : 'Tracing'}
				</h2>
				{#if isPaneMode && displaySeatId}
					<span
						data-trace-pane-seat-badge
						class="hidden rounded-full border border-border-subtle bg-canvas px-2 py-0.5 font-mono text-[10px] text-ink-muted sm:inline"
					>
						{displaySeatId}
					</span>
				{/if}
			</div>

			{#if !isPaneMode}
				<span
					data-trace-retention-badge
					class="hidden shrink-0 items-center gap-1 rounded-full border border-border-subtle bg-canvas px-2 py-0.5 font-mono text-[10px] text-ink-muted xl:inline-flex"
					title="Automatic ≤{retentionDaysDisplay}d roll-off · {formatBytes(traceStatus?.disk_bytes ?? 0)}"
				>
					<Clock class="h-3 w-3 text-ink-dim" />
					<span>≤{retentionDaysDisplay}d</span>
				</span>

				{#if totalHarnessesCount > 0}
					<div class="relative hidden shrink-0 lg:block" bind:this={hooksMenuEl}>
						<button
							type="button"
							onclick={() => (hooksDropdownOpen = !hooksDropdownOpen)}
							data-trace-hooks-btn
							aria-expanded={hooksDropdownOpen}
							class="inline-flex h-7 items-center gap-1 rounded-md border border-border-subtle bg-canvas px-2 font-mono text-[10.5px] text-ink-muted hover:border-border-strong hover:text-ink"
							title="Connected harness trace hooks & OTLP ingest"
						>
							<span>Hooks</span>
							<span class="font-semibold {installedHarnessesCount > 0 ? 'text-ink' : 'text-ink-dim'}">
								{installedHarnessesCount}/{totalHarnessesCount}
							</span>
							<ChevronDown class="h-3 w-3 text-ink-dim" />
						</button>

						{#if hooksDropdownOpen}
							<div
								data-trace-hooks-popover
								class="fixed z-50 mt-1.5 w-72 rounded-lg border border-border-strong bg-elevated p-2.5 shadow-xl"
							>
								<div class="mb-2 flex items-center justify-between border-b border-border-subtle pb-2 font-mono text-[10px]">
									<span class="flex items-center gap-1.5 text-ink-muted">
										<span class="h-1.5 w-1.5 rounded-full bg-ink/70"></span>
										<span>OTLP {otlpIngestShort}</span>
									</span>
									<button
										type="button"
										onclick={() => copyText('otlp-pop', otlpIngestEndpoint)}
										class="inline-flex items-center gap-1 rounded border border-border-subtle bg-canvas px-1.5 py-0.5 text-ink-dim hover:text-ink"
									>
										{#if copiedKey === 'otlp-pop'}
											<Check class="h-2.5 w-2.5 text-status-ok" />
										{:else}
											<Copy class="h-2.5 w-2.5" />
										{/if}
										<span>Copy</span>
									</button>
								</div>
								<div class="mb-1 px-1 font-mono text-[9.5px] text-ink-dim uppercase">
									Harness Trace Hooks ({installedHarnessesCount}/{totalHarnessesCount})
								</div>
								<div class="flex flex-col gap-0.5">
									{#each traceStatus?.harnesses ?? [] as h (h.harness)}
										{@const hKind = asHarnessKind(h.harness)}
										<div
											data-trace-hook={h.harness}
											class="flex items-center justify-between gap-2 rounded px-1.5 py-1 text-xs hover:bg-hover/60"
										>
											<span class="flex items-center gap-2 font-mono text-[11px] text-ink">
												{#if hKind}
													<HarnessIcon harness={hKind} class="h-3.5 w-3.5 text-ink-muted" />
												{/if}
												<span>{h.harness}</span>
											</span>
											<span class="inline-flex items-center gap-1 font-mono text-[10px] {h.hook_installed ? 'text-ink' : 'text-ink-dim'}">
												<span class="h-1.5 w-1.5 rounded-full {h.hook_installed ? 'bg-ink' : 'border border-ink-dim/60'}"></span>
												<span>{h.hook_installed ? 'active' : 'off'}</span>
											</span>
										</div>
									{/each}
								</div>
							</div>
						{/if}
					</div>
				{/if}
			{/if}
		</div>

		<div class="flex shrink-0 items-center gap-1.5">
			{#if isPaneMode && onOpenGlobal}
				<button
					type="button"
					onclick={onOpenGlobal}
					data-trace-open-global-btn
					class="inline-flex h-7 items-center gap-1 rounded-md border border-border-subtle bg-canvas px-2 text-[11px] font-medium text-ink-muted hover:border-border-strong hover:text-ink"
					title="Open full Tracing view across all machines and panes"
				>
					<span>All traces</span>
					<ArrowUpRight class="h-3 w-3" />
				</button>
			{/if}

			<button
				type="button"
				onclick={() => (liveStream = !liveStream)}
				data-trace-live-btn
				aria-pressed={liveStream}
				class="inline-flex h-7 items-center gap-1 rounded-md border px-2 text-[11px] font-medium transition-colors {liveStream
					? 'border-border-strong bg-elevated text-ink'
					: 'border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink'}"
				title={liveStream
					? 'Live streaming active (1s + instant on agent activity) · Click to return to 5s auto-refresh'
					: 'Auto-refreshing every 5s · Click to enable Live active streaming'}
			>
				<Radio class="h-3 w-3 {liveStream ? 'animate-pulse text-status-ok' : ''}" />
				<span>Live</span>
			</button>

			{#if !isPaneMode}
				<button
					type="button"
					onclick={() => (forwardingOpen = !forwardingOpen)}
					data-trace-forwarding-btn
					aria-expanded={forwardingOpen}
					class="inline-flex h-7 items-center gap-1.5 rounded-md border px-2 text-[11px] font-medium transition-colors {forwardingOpen
						? 'border-border-strong bg-elevated text-ink'
						: 'border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink'}"
					title="Configure Langfuse, Jaeger, or Custom OTLP forwarding & retention"
				>
					<SlidersHorizontal class="h-3.5 w-3.5" />
					<span class="hidden sm:inline">Forwarding</span>
					<span class="hidden rounded border border-border-subtle bg-panel px-1 py-0.5 font-mono text-[9px] uppercase leading-none sm:inline-block {otlpExportActive ? 'text-ink font-medium' : 'text-ink-dim'}">
						{otlpExportActive ? otlpExportPresetLabel : 'Local'}
					</span>
				</button>

				<div class="relative shrink-0" bind:this={purgeMenuEl}>
					<button
						type="button"
						onclick={() => (purgeMenuOpen = !purgeMenuOpen)}
						disabled={purging}
						data-trace-purge-btn
						aria-expanded={purgeMenuOpen}
						aria-haspopup="menu"
						class="inline-flex h-7 items-center gap-1 rounded-md border px-2 text-[11px] font-medium transition-colors {purgeMenuOpen
							? 'border-border-strong bg-elevated text-ink'
							: 'border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink'} disabled:opacity-50"
						aria-label="Purge traces"
						title="Purge traces for a machine or all machines"
					>
						{#if purging}
							<Loader2 class="h-3.5 w-3.5 animate-spin" />
						{:else}
							<Trash2 class="h-3.5 w-3.5" />
						{/if}
						<span class="hidden sm:inline">Purge</span>
						<ChevronDown class="h-3 w-3 text-ink-dim" />
					</button>

					{#if purgeMenuOpen}
						<div
							role="menu"
							data-trace-purge-menu
							class="absolute right-0 top-full z-50 mt-1.5 w-60 rounded-lg border border-border-strong bg-elevated p-1.5 shadow-xl"
						>
							<div class="px-2 py-1 font-mono text-[9.5px] font-semibold tracking-wider text-ink-dim uppercase">
								Purge Machine Traces
							</div>
							<div class="flex flex-col gap-0.5">
								{#each connectedHosts as host (host.id)}
									{@const hSpans = statusByHost[host.id]?.span_count ?? allSpans.filter((s) => s.machine_id === host.id).length}
									<button
										type="button"
										role="menuitem"
										onclick={() => void handlePurgeHost(host.id)}
										data-trace-purge-host={host.id}
										class="flex w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-xs text-ink transition-colors hover:bg-status-err/12 hover:text-status-err"
									>
										<span class="flex min-w-0 items-center gap-1.5">
											<Server class="h-3 w-3 shrink-0 opacity-75" />
											<span class="truncate">{host.label}</span>
										</span>
										<span class="shrink-0 font-mono text-[10px] text-ink-dim tabular-nums">
											{hSpans.toLocaleString()}
										</span>
									</button>
								{/each}
							</div>
							<div class="my-1 h-px bg-border-subtle"></div>
							<button
								type="button"
								role="menuitem"
								onclick={() => void handlePurgeHost('all')}
								data-trace-purge-all
								class="flex w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-xs font-medium text-status-err transition-colors hover:bg-status-err/15"
							>
								<span class="flex items-center gap-1.5">
									<Trash2 class="h-3 w-3 shrink-0" />
									<span>Purge all machines</span>
								</span>
								<span class="font-mono text-[10px] opacity-80 tabular-nums">
									{connectedHosts.length}
								</span>
							</button>
						</div>
					{/if}
				</div>
			{/if}

			<button
				type="button"
				onclick={() => void loadAll()}
				disabled={loading}
				data-trace-refresh-btn
				class="flex h-7 w-7 items-center justify-center rounded-md border border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink disabled:opacity-50"
				aria-label="Refresh traces"
				title={liveStream ? 'Refresh now (Live streaming active)' : 'Refresh now (auto-refreshes every 5s)'}
			>
				<RefreshCw class="h-3.5 w-3.5 {loading ? 'animate-spin' : ''}" />
			</button>

			<!-- Quick Left / Right Rail Collapse Buttons in Header -->
			{#if !isPaneMode}
				<div class="hidden items-center gap-0.5 border-l border-border-subtle pl-1.5 sm:flex">
					<button
						type="button"
						onclick={toggleFiltersCollapsed}
						class="flex h-7 w-7 items-center justify-center rounded-md transition-colors {!filtersCollapsed
							? 'bg-elevated text-ink'
							: 'text-ink-dim hover:bg-hover hover:text-ink'}"
						title="{filtersCollapsed ? 'Show' : 'Hide'} left filters panel ([)"
						aria-label="Toggle left filters panel"
					>
						{#if filtersCollapsed}
							<PanelLeftOpen class="h-3.5 w-3.5" />
						{:else}
							<PanelLeftClose class="h-3.5 w-3.5" />
						{/if}
					</button>
					<button
						type="button"
						onclick={toggleDetailCollapsed}
						class="flex h-7 w-7 items-center justify-center rounded-md transition-colors {!detailCollapsed
							? 'bg-elevated text-ink'
							: 'text-ink-dim hover:bg-hover hover:text-ink'}"
						title="{detailCollapsed ? 'Show' : 'Hide'} right trace detail drawer (])"
						aria-label="Toggle right detail drawer"
					>
						{#if detailCollapsed}
							<PanelRightOpen class="h-3.5 w-3.5" />
						{:else}
							<PanelRightClose class="h-3.5 w-3.5" />
						{/if}
					</button>
				</div>
			{/if}

			{#if isPaneMode}
				<button
					type="button"
					onclick={onClose}
					class="flex h-7 w-7 items-center justify-center rounded-md text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Close session traces"
					title="Close session traces"
				>
					<X class="h-4 w-4" />
				</button>
			{/if}
		</div>
	</header>

	<!-- FORWARDING & RETENTION DRAWER -->
	{#if !isPaneMode && forwardingOpen}
		<form
			onsubmit={handleSaveSettings}
			data-trace-forwarding-drawer
			class="shrink-0 border-b border-border-strong bg-elevated/95 px-4 py-3 text-xs"
		>
			<div class="flex flex-wrap items-center justify-between gap-2">
				<div>
					<div class="font-semibold text-ink">
						OTLP Forwarding &amp; Retention · {activeHost?.label || 'This computer'}
					</div>
					<p class="mt-0.5 text-[11px] text-ink-dim">{presetMeta.hint}</p>
				</div>
				<div class="flex items-center gap-1 rounded-md border border-border-subtle bg-panel p-0.5">
					{#each ['none', 'langfuse', 'jaeger', 'custom'] as preset (preset)}
						<button
							type="button"
							onclick={() => selectPreset(preset as OtlpExportPreset)}
							data-trace-preset={preset}
							class="rounded px-2 py-1 text-[11px] font-medium transition-colors {formExportPreset === preset
								? 'bg-elevated text-ink shadow-xs'
								: 'text-ink-dim hover:text-ink'}"
						>
							{buildOtlpPresetMeta(preset as OtlpExportPreset).label}
						</button>
					{/each}
				</div>
			</div>

			<div class="mt-3 grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
				<label class="flex flex-col gap-1">
					<span class="text-[10px] font-medium text-ink-dim uppercase">Retention (max 7d)</span>
					<input
						type="number"
						min="1"
						max={MAX_TRACE_RETENTION_DAYS}
						bind:value={formRetentionDays}
						data-trace-retention-input
						class="h-8 rounded-md border border-border-strong bg-canvas px-2 font-mono text-xs text-ink focus:border-ink-muted focus:outline-none"
					/>
				</label>
				<label class="flex flex-col gap-1">
					<span class="text-[10px] font-medium text-ink-dim uppercase">Max spans</span>
					<input
						type="number"
						min="100"
						max="500000"
						step="1"
						bind:value={formMaxSpans}
						class="h-8 rounded-md border border-border-strong bg-canvas px-2 font-mono text-xs text-ink focus:border-ink-muted focus:outline-none"
					/>
				</label>
				<label class="flex flex-col gap-1">
					<span class="text-[10px] font-medium text-ink-dim uppercase">Local OTLP Ingest Port</span>
					<div class="flex items-center gap-2">
						<input
							type="checkbox"
							bind:checked={formIngestEnabled}
							class="h-4 w-4 rounded border-border-strong accent-ink"
						/>
						<input
							type="number"
							min="1024"
							max="65535"
							bind:value={formIngestPort}
							disabled={!formIngestEnabled}
							class="h-8 min-w-0 flex-1 rounded-md border border-border-strong bg-canvas px-2 font-mono text-xs text-ink disabled:opacity-50"
						/>
					</div>
				</label>
				<div class="flex flex-col justify-end">
					{#if traceStatus?.otlp_export}
						{@const ex = traceStatus.otlp_export}
						<div class="rounded-md border border-border-subtle bg-panel px-2.5 py-1.5 font-mono text-[10px] text-ink-muted">
							Forwarded: <strong class="text-ink">{ex.forwarded_count ?? 0}</strong> · Failed:
							<strong class="{(ex.failed_count ?? 0) > 0 ? 'text-status-err' : 'text-ink'}">{ex.failed_count ?? 0}</strong>
						</div>
					{/if}
				</div>
			</div>

			{#if formExportPreset !== 'none'}
				<div class="mt-3 grid grid-cols-1 gap-3 sm:grid-cols-2">
					<label class="flex flex-col gap-1">
						<span class="text-[10px] font-medium text-ink-dim uppercase">OTLP Export Endpoint</span>
						<input
							type="url"
							bind:value={formExportEndpoint}
							placeholder={presetMeta.endpointPlaceholder}
							data-trace-export-endpoint
							class="h-8 rounded-md border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
						/>
					</label>
					<label class="flex flex-col gap-1">
						<span class="text-[10px] font-medium text-ink-dim uppercase">
							OTLP Headers (write-only{traceStatus?.otlp_export?.has_headers ? ' · configured' : ''})
						</span>
						<input
							type="password"
							bind:value={formExportHeaders}
							placeholder={traceStatus?.otlp_export?.has_headers
								? 'Leave blank to keep existing headers'
								: presetMeta.headersPlaceholder}
							data-trace-export-headers
							class="h-8 rounded-md border border-border-strong bg-canvas px-2.5 font-mono text-xs text-ink placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
						/>
					</label>
				</div>
			{/if}

			<div class="mt-3 flex flex-wrap items-center justify-between gap-2">
				<span class="text-[11px] text-ink-muted">
					{settingsNotice ?? 'Changes apply immediately to this host daemon.'}
				</span>
				<div class="flex items-center gap-2">
					<button
						type="button"
						onclick={() => (forwardingOpen = false)}
						class="h-7 rounded-md border border-border-subtle px-2.5 text-[11px] text-ink-muted hover:text-ink"
					>
						Close
					</button>
					<button
						type="submit"
						disabled={savingSettings}
						data-trace-save-settings-btn
						class="inline-flex h-7 items-center gap-1.5 rounded-md border border-border-strong bg-panel px-3 text-[11px] font-medium text-ink hover:bg-hover disabled:opacity-50"
					>
						{#if savingSettings}
							<Loader2 class="h-3.5 w-3.5 animate-spin" />
						{:else}
							<Send class="h-3 w-3" />
						{/if}
						<span>Save settings</span>
					</button>
				</div>
			</div>
		</form>
	{/if}

	<!-- LANGFUSE SEARCH + CATEGORY PRESET CHIPS BAR (Global mode) -->
	{#if !isPaneMode}
		<div class="flex shrink-0 flex-col gap-1.5 border-b border-border-subtle bg-panel/45 px-3 py-2 sm:px-4">
			<div class="flex flex-wrap items-center gap-2">
				<!-- Structured Langfuse-style search bar -->
				<div class="relative min-w-[220px] flex-1">
					<Search class="pointer-events-none absolute top-1/2 left-2.5 h-3.5 w-3.5 -translate-y-1/2 text-ink-dim" />
					<input
						bind:this={searchInputEl}
						type="text"
						bind:value={searchQuery}
						placeholder="Search"
						title="Search text or structured filters (e.g. status:error, harness:claude, latency:>500)"
						data-trace-search-input
						class="h-8 w-full rounded-md border border-border-strong bg-canvas pr-12 pl-8 font-mono text-[11.5px] text-ink placeholder:font-sans placeholder:text-ink-dim focus:border-ink-muted focus:outline-none"
					/>
					<div class="absolute top-1/2 right-2 flex -translate-y-1/2 items-center gap-1">
						{#if searchQuery}
							<button
								type="button"
								onclick={() => (searchQuery = '')}
								class="flex h-4 w-4 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
								aria-label="Clear search"
							>
								<X class="h-3 w-3" />
							</button>
						{:else}
							<kbd class="rounded border border-border-subtle bg-panel px-1 py-0.5 font-mono text-[9.5px] leading-none text-ink-dim">
								/
							</kbd>
						{/if}
					</div>
				</div>

				<!-- Langfuse Category Preset Chips -->
				<div class="flex flex-wrap items-center gap-1.5">
					<button
						type="button"
						onclick={() => (presetErrors = !presetErrors)}
						data-trace-preset-errors
						aria-pressed={presetErrors}
						class="inline-flex h-7 items-center gap-1 rounded-md border px-2 text-[11px] font-medium transition-colors {presetErrors
							? 'border-status-err/40 bg-status-err/12 text-status-err'
							: 'border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink'}"
					>
						<AlertTriangle class="h-3 w-3 {totalErrorsCount > 0 ? 'text-status-err' : ''}" />
						<span>Errors</span>
						{#if totalErrorsCount > 0}
							<span class="rounded-full bg-status-err/15 px-1 font-mono text-[9.5px] text-status-err tabular-nums">
								{totalErrorsCount}
							</span>
						{/if}
					</button>

					<button
						type="button"
						onclick={() => (presetSlow = !presetSlow)}
						data-trace-preset-slow
						aria-pressed={presetSlow}
						class="inline-flex h-7 items-center gap-1 rounded-md border px-2 text-[11px] font-medium transition-colors {presetSlow
							? 'border-border-strong bg-elevated text-ink'
							: 'border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink'}"
					>
						<Clock class="h-3 w-3" />
						<span>Slow</span>
						{#if totalSlowCount > 0}
							<span class="font-mono text-[9.5px] opacity-80 tabular-nums">{totalSlowCount}</span>
						{/if}
					</button>

					<button
						type="button"
						onclick={() => (presetCost = !presetCost)}
						data-trace-preset-cost
						aria-pressed={presetCost}
						class="inline-flex h-7 items-center gap-1 rounded-md border px-2 text-[11px] font-medium transition-colors {presetCost
							? 'border-border-strong bg-elevated text-ink'
							: 'border-border-subtle bg-canvas text-ink-muted hover:border-border-strong hover:text-ink'}"
					>
						<DollarSign class="h-3 w-3" />
						<span>Cost</span>
					</button>

					<!-- Active pane filter: disabled/greyed out when opened standalone from global Trace icon -->
					<button
						type="button"
						disabled={true}
						data-trace-active-pane-toggle
						aria-disabled="true"
						class="inline-flex h-7 cursor-not-allowed items-center rounded-md border border-border-subtle bg-canvas/60 px-2 text-[11px] font-medium text-ink-dim opacity-45"
						title="Open traces from an agent pane header to scope to that pane"
					>
						Active pane
					</button>

					<!-- Observations vs Traces table granularity -->
					<div class="inline-flex items-center rounded-md border border-border-subtle bg-canvas p-0.5 text-[11px]">
						<button
							type="button"
							onclick={() => (tableMode = 'observations')}
							data-trace-table-mode="observations"
							class="rounded px-2 py-0.5 transition-colors {tableMode === 'observations'
								? 'bg-elevated font-medium text-ink'
								: 'text-ink-dim hover:text-ink'}"
						>
							Spans
						</button>
						<button
							type="button"
							onclick={() => (tableMode = 'traces')}
							data-trace-table-mode="traces"
							class="rounded px-2 py-0.5 transition-colors {tableMode === 'traces'
								? 'bg-elevated font-medium text-ink'
								: 'text-ink-dim hover:text-ink'}"
						>
							Traces
						</button>
					</div>
				</div>
			</div>
		</div>
	{/if}

	<!-- MAIN BODY -->
	{#if errorText}
		<div class="flex flex-1 flex-col items-center justify-center gap-3 p-8 text-center">
			<AlertCircle class="h-8 w-8 text-ink-dim" />
			<p class="max-w-md text-xs text-ink-muted">{errorText}</p>
			<button
				type="button"
				onclick={() => void loadAll()}
				class="rounded-md border border-border-strong bg-elevated px-3 py-1.5 text-xs font-medium text-ink hover:bg-hover"
			>
				Retry
			</button>
		</div>
	{:else if loading && !traceList}
		<div class="flex flex-1 items-center justify-center gap-2 text-xs text-ink-muted">
			<Loader2 class="h-4 w-4 animate-spin" />
			<span>Loading traces…</span>
		</div>
	{:else if isPaneMode}
		<!-- PANE MODE: Clean focused TraceNavPanel + TraceDetailInspector strictly scoped to this pane -->
		{#if filteredGroups.length === 0}
			<div class="flex flex-1 flex-col items-center justify-center gap-2 p-8 text-center">
				<Activity class="h-7 w-7 text-ink-dim/60" />
				<p class="text-sm font-medium text-ink">No traces recorded for this pane yet</p>
				<p class="max-w-sm text-xs text-ink-dim">
					Run an agent turn or tool call in this pane, or open All traces to inspect every machine and pane.
				</p>
				{#if onOpenGlobal}
					<button
						type="button"
						onclick={onOpenGlobal}
						data-trace-empty-open-global
						class="mt-2 inline-flex items-center gap-1 rounded-md border border-border-strong bg-elevated px-3 py-1.5 text-xs font-medium text-ink hover:bg-hover"
					>
						<span>All traces</span>
						<ArrowUpRight class="h-3.5 w-3.5" />
					</button>
				{/if}
			</div>
		{:else if selectedGroup}
			{#if filteredGroups.length > 1}
				<div class="flex shrink-0 items-center justify-between gap-2 border-b border-border-subtle bg-panel/45 px-3 py-1.5 text-xs">
					<select
						value={selectedGroup.traceId}
						onchange={(e) => {
							selectedTraceId = (e.currentTarget as HTMLSelectElement).value;
							selectedSpanId = null;
						}}
						class="h-7 max-w-[320px] rounded border border-border-strong bg-canvas px-2 font-mono text-[11px] text-ink"
					>
						{#each filteredGroups as g (g.traceId)}
							<option value={g.traceId}>
								{g.rootName} ({g.spanCount}sp · {formatLatency(g.totalLatencyMs)})
							</option>
						{/each}
					</select>
					<span class="font-mono text-[10.5px] text-ink-dim">
						{filteredGroups.length} traces
					</span>
				</div>
			{/if}
			<div class="flex min-h-0 flex-1 overflow-hidden">
				<TraceNavPanel
					group={selectedGroup}
					selectedSpanId={selectedRow?.span.span_id ?? null}
					onSelectSpan={(id) => {
						selectedSpanId = id;
						if (paneDetailCollapsed || isMobileLayout) {
							paneDetailCollapsed = false;
							if (isMobileLayout) navCollapsed = true;
						}
					}}
					collapsed={navCollapsed}
					fullWidth={paneDetailCollapsed || isMobileLayout}
					onToggleCollapse={toggleNavCollapsed}
				/>
				<TraceDetailInspector
					group={selectedGroup}
					row={selectedRow}
					collapsed={paneDetailCollapsed}
					expandedFull={true}
					onToggleCollapse={togglePaneDetailCollapsed}
					onToggleExpandFull={() => onOpenGlobal?.()}
					onStep={stepObservation}
					onSelectSpan={(id) => (selectedSpanId = id)}
					onJumpToSeat={jumpToSeat}
				/>
			</div>
		{/if}
	{:else}
		<!-- GLOBAL MODE: Exact Langfuse 4-Zone Collapsible Workspace -->
		<div class="flex min-h-0 flex-1 overflow-hidden">
			<!-- ZONE 1 (LEFT): Collapsible Faceted Filters Sidebar -->
			<TraceFilterSidebar
				collapsed={filtersCollapsed}
				onToggleCollapse={toggleFiltersCollapsed}
				{facets}
				{selectedMachines}
				{selectedStatuses}
				{selectedHarnesses}
				{selectedKinds}
				{selectedNames}
				{selectedSeats}
				onToggleValue={toggleFacet}
				onClearAll={clearAllFilters}
			/>

			<!-- ZONE 2 (CENTER): Collapsible Outlier Histogram + Observations/Traces Table -->
			{#if !tableCollapsed}
				<div
					data-trace-table-pane
					class="flex min-h-0 min-w-0 flex-col overflow-hidden bg-canvas {detailCollapsed
						? 'flex-1'
						: 'w-[34%] min-w-0 sm:min-w-[290px] max-w-[460px] shrink-0 border-r border-border-subtle'}"
				>
					<TraceOutlierStrip
						groups={allGroups}
						collapsed={histogramCollapsed}
						onToggleCollapse={toggleHistogramCollapsed}
						selectedRange={selectedTimeRange}
						onSelectRange={(range) => (selectedTimeRange = range)}
					/>

					{#if tableItems.length === 0}
						<div class="flex flex-1 flex-col items-center justify-center gap-2 p-6 text-center">
							<Activity class="h-7 w-7 text-ink-dim/55" />
							<p class="text-xs font-medium text-ink">No matching observations</p>
							{#if hasAnyActiveFilter}
								<button
									type="button"
									onclick={clearAllFilters}
									class="mt-1 rounded-md border border-border-strong bg-elevated px-2.5 py-1 text-[11px] font-medium text-ink hover:bg-hover"
								>
									Reset filters
								</button>
							{/if}
						</div>
					{:else}
						<!-- Table Header -->
						<div
							class="grid shrink-0 items-center gap-2 border-b border-border-subtle bg-panel/50 px-3 py-1.5 font-mono text-[10px] font-medium text-ink-dim uppercase {detailCollapsed
								? 'grid-cols-[88px_72px_minmax(180px,1.5fr)_110px_70px_90px]'
								: 'grid-cols-[68px_48px_1fr_54px]'}"
						>
							<span>Time</span>
							<span>Type</span>
							<span>Name</span>
							{#if detailCollapsed}
								<span>Harness</span>
							{/if}
							<span class="text-right">Dur</span>
							{#if detailCollapsed}
								<span class="text-right">Tokens</span>
							{/if}
						</div>

						<!-- Table Rows -->
						<div class="min-h-0 flex-1 overflow-y-auto overscroll-contain">
							{#each tableItems as item (`${item.group.traceId}:${item.span.span_id}`)}
								{@const sp = item.span}
								{@const g = item.group}
								{@const isSel = selectedRow?.span.span_id === sp.span_id}
								{@const isSameTrace = selectedGroup?.traceId === g.traceId}
								{@const accent = spanKindAccent(sp.kind, sp.status)}
								{@const hKind = asHarnessKind(sp.harness || sp.agent)}
								<div
									role="button"
									tabindex="0"
									onclick={() => selectTableItem(item)}
									onkeydown={(e) => {
										if (e.key === 'Enter' || e.key === ' ') {
											e.preventDefault();
											selectTableItem(item);
										}
									}}
									data-trace-group={g.traceId}
									data-trace-span={sp.span_id}
									aria-current={isSel ? 'true' : undefined}
									class="group relative grid w-full cursor-pointer items-center gap-2 border-b border-border-subtle/50 px-3 py-1.5 text-left transition-colors {detailCollapsed
										? 'grid-cols-[88px_72px_minmax(180px,1.5fr)_110px_70px_90px]'
										: 'grid-cols-[68px_48px_1fr_54px]'} {isSel
										? 'bg-elevated'
										: isSameTrace
											? 'bg-panel/45 hover:bg-hover/55'
											: sp.status === 'error'
												? 'bg-status-err/[0.06] hover:bg-status-err/[0.11]'
												: 'hover:bg-hover/45'}"
								>
									{#if isSel}
										<span class="absolute inset-y-0 left-0 w-[2.5px] bg-ink"></span>
									{/if}

									<span class="truncate font-mono text-[10px] text-ink-dim tabular-nums">
										{formatTraceTimestamp(item.row.startMs).replace(/\s*(AM|PM)$/i, '')}
									</span>

									<span class="flex items-center">
										{#if sp.kind === 'llm'}
											<span class="inline-flex items-center gap-0.5 rounded border px-1 py-0.5 font-mono text-[9px] uppercase leading-none {accent.badgeClass}">
												<Sparkles class="h-2.5 w-2.5" />
												{#if detailCollapsed}<span>LLM</span>{/if}
											</span>
										{:else if sp.kind === 'tool'}
											<span class="inline-flex items-center gap-0.5 rounded border px-1 py-0.5 font-mono text-[9px] uppercase leading-none {accent.badgeClass}">
												<Wrench class="h-2.5 w-2.5" />
												{#if detailCollapsed}<span>TOOL</span>{/if}
											</span>
										{:else}
											<span class="rounded border px-1 py-0.5 font-mono text-[9px] uppercase leading-none {accent.badgeClass}">
												{String(sp.kind || 'span').slice(0, 4)}
											</span>
										{/if}
									</span>

									<div class="flex min-w-0 items-center gap-1.5">
										<span
											class="h-1.5 w-1.5 shrink-0 rounded-full {sp.status === 'error'
												? 'bg-status-err'
												: sp.status === 'running'
													? 'animate-pulse bg-status-warn'
													: 'bg-ink/45'}"
										></span>
										<span
											class="truncate font-mono text-[11.5px] {isSel
												? 'font-semibold text-ink'
												: sp.status === 'error'
													? 'font-medium text-status-err'
													: 'text-ink'}"
											title={sp.name}
										>
											{sp.name}
										</span>
										{#if tableMode === 'traces' && g.spanCount > 1}
											<span class="shrink-0 rounded-full bg-panel px-1.5 py-0.5 font-mono text-[9px] text-ink-dim">
												{g.spanCount}
											</span>
										{/if}
									</div>

									{#if detailCollapsed}
										<span class="flex items-center gap-1.5 truncate font-mono text-[10.5px] text-ink-muted">
											{#if hKind}
												<HarnessIcon harness={hKind} class="h-3 w-3 shrink-0" />
											{/if}
											<span class="truncate">{sp.harness || sp.agent || '—'}</span>
										</span>
									{/if}

									<span class="text-right font-mono text-[10.5px] text-ink-muted tabular-nums">
										{formatLatency(tableMode === 'traces' ? g.totalLatencyMs : item.row.durationMs)}
									</span>

									{#if detailCollapsed}
										{@const spToks = resolveSpanTokens(sp)}
										<span class="text-right font-mono text-[10.5px] text-ink-dim tabular-nums">
											{spToks.inputTokens + spToks.outputTokens > 0
												? formatTokens(spToks.inputTokens + spToks.outputTokens)
												: '—'}
										</span>
									{/if}
								</div>
							{/each}
						</div>
					{/if}
				</div>
			{/if}

			<!-- ZONE 3 + 4 (RIGHT PEEK DRAWER): Collapsible Trace Tree/Timeline Nav + Collapsible Detail Inspector -->
			{#if detailCollapsed}
				<TraceDetailInspector
					group={selectedGroup}
					row={selectedRow}
					collapsed={true}
					expandedFull={false}
					onToggleCollapse={toggleDetailCollapsed}
					onToggleExpandFull={toggleTableCollapsed}
					onStep={stepObservation}
					onSelectSpan={(id) => (selectedSpanId = id)}
					onJumpToSeat={jumpToSeat}
				/>
			{:else if selectedGroup}
				<div
					data-trace-peek-drawer
					class="flex min-h-0 min-w-0 flex-1 overflow-hidden bg-canvas"
				>
					<TraceNavPanel
						group={selectedGroup}
						selectedSpanId={selectedRow?.span.span_id ?? null}
						onSelectSpan={(id) => {
							selectedSpanId = id;
							if (isMobileLayout) navCollapsed = true;
						}}
						collapsed={navCollapsed}
						fullWidth={isMobileLayout && !navCollapsed}
						onToggleCollapse={toggleNavCollapsed}
					/>
					{#if !(isMobileLayout && !navCollapsed)}
						<TraceDetailInspector
							group={selectedGroup}
							row={selectedRow}
							collapsed={false}
							expandedFull={tableCollapsed}
							onToggleCollapse={toggleDetailCollapsed}
							onToggleExpandFull={toggleTableCollapsed}
							onStep={stepObservation}
							onSelectSpan={(id) => (selectedSpanId = id)}
							onJumpToSeat={jumpToSeat}
						/>
					{/if}
				</div>
			{/if}
		</div>
	{/if}

	<!-- CALM BOTTOM STATUS & SHORTCUTS STRIP -->
	{#if !isPaneMode}
		<div
			class="hidden h-7 shrink-0 items-center justify-between border-t border-border-subtle bg-panel/70 px-4 font-mono text-[10px] text-ink-dim sm:flex"
		>
			<div class="flex items-center gap-2.5 tabular-nums">
				<span>{filteredSpans.length} of {allSpans.length} spans</span>
				<span>·</span>
				<span>{filteredGroups.length} traces</span>
				{#if totalComputedTokens.in + totalComputedTokens.out > 0 || (metricsSummary?.totals?.input_tokens ?? 0) > 0}
					<span>·</span>
					<span>
						Tokens {formatTokens(Math.max(totalComputedTokens.in, metricsSummary?.totals?.input_tokens ?? 0))}/{formatTokens(Math.max(totalComputedTokens.out, metricsSummary?.totals?.output_tokens ?? 0))}
					</span>
				{/if}
				{#if totalComputedCostUsd > 0 || (metricsSummary?.totals?.cost_usd ?? 0) > 0}
					<span>·</span>
					<span>
						Cost {formatCostUsd(Math.max(totalComputedCostUsd, metricsSummary?.totals?.cost_usd ?? 0))}
					</span>
				{/if}
				<span>·</span>
				<span>
					{selectedMachines.length === 1
						? selectedMachines[0]
						: selectedMachines.length > 1
							? `${selectedMachines.length} machines`
							: connectedHosts.length > 1
								? `All machines (${connectedHosts.length})`
								: activeHost?.label || 'This computer'}
				</span>
			</div>

			<div class="flex items-center gap-3">
				<span class="flex items-center gap-1">
					<kbd class="rounded border border-border-subtle bg-canvas px-1 py-0.5 text-[9px] text-ink-muted">j</kbd>/<kbd class="rounded border border-border-subtle bg-canvas px-1 py-0.5 text-[9px] text-ink-muted">k</kbd>
					<span>step</span>
				</span>
				<span class="flex items-center gap-1">
					<kbd class="rounded border border-border-subtle bg-canvas px-1 py-0.5 text-[9px] text-ink-muted">[</kbd>/<kbd class="rounded border border-border-subtle bg-canvas px-1 py-0.5 text-[9px] text-ink-muted">]</kbd>
					<span>panels</span>
				</span>
				<span class="flex items-center gap-1">
					<kbd class="rounded border border-border-subtle bg-canvas px-1 py-0.5 text-[9px] text-ink-muted">/</kbd>
					<span>search</span>
				</span>
			</div>
		</div>
	{/if}
</div>
