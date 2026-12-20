/**
 * Trace Viewer types, trace tree/waterfall layout engine, and OTLP preset helpers.
 * Matches the `lattice-daemon` JSON-RPC contract (`trace.list`, `trace.status`,
 * `trace.prune`, `metrics.summary`, `settings.update`).
 */
import { calculateTokenCostUsd, type ModelPricingSpec } from './model-pricing.ts';

export { MODEL_PRICING_SPECS, calculateTokenCostUsd, matchModelPricing } from './model-pricing.ts';
export type { ModelPricingSpec } from './model-pricing.ts';

export type TraceSpanKind =
	| 'tool'
	| 'session'
	| 'turn'
	| 'llm'
	| 'agent'
	| 'hook'
	| 'bundle'
	| 'step'
	| string;

export type TraceSpanStatus = 'ok' | 'error' | 'running' | string;
export type OtlpExportPreset = 'none' | 'langfuse' | 'jaeger' | 'custom';

export interface TraceSpan {
	span_id: string;
	trace_id: string;
	parent_span_id: string | null;
	bundle_id?: string | null;
	bundle_version?: string | null;
	run_id?: string | null;
	seat_id?: string | null;
	agent?: string | null;
	harness?: string | null;
	kind: TraceSpanKind;
	name: string;
	status: TraceSpanStatus;
	latency_ms?: number | null;
	input_tokens?: number | null;
	output_tokens?: number | null;
	cache_read_tokens?: number | null;
	cost_usd?: number | null;
	model?: string | null;
	prompt?: string | null;
	output?: string | null;
	machine_id?: string | null;
	machine_label?: string | null;
	attributes?: Record<string, unknown> | null;
	started_at?: string | null;
	ended_at?: string | null;
}

export interface TraceOtlpIngestInfo {
	enabled: boolean;
	bind?: string;
	endpoint: string;
}

export interface TraceOtlpExportInfo {
	enabled: boolean;
	endpoint: string;
	preset: OtlpExportPreset;
	has_headers?: boolean;
	forwarded_count?: number;
	failed_count?: number;
	last_error?: string | null;
}

export interface TraceHarnessHookStatus {
	harness: string;
	installed: boolean;
	hook_installed: boolean;
}

export interface TraceListResult {
	traces: TraceSpan[];
	total: number;
	retention_days: number;
	max_retention_days: number;
	otlp_ingest?: TraceOtlpIngestInfo;
	otlp_export?: TraceOtlpExportInfo;
}

export interface TraceStatusResult {
	span_count: number;
	disk_bytes: number;
	retention_days: number;
	max_retention_days: number;
	max_spans: number;
	otlp_ingest: TraceOtlpIngestInfo;
	otlp_export: TraceOtlpExportInfo;
	harnesses: TraceHarnessHookStatus[];
}

export interface TracePruneResult {
	pruned: number;
	remaining: number;
	retention_days: number;
	compacted?: boolean;
}

export interface MetricsTotals {
	spans?: number;
	tool_calls?: number;
	agent_turns?: number;
	latency_ms?: number | null;
	avg_latency_ms?: number | null;
	input_tokens?: number | null;
	output_tokens?: number | null;
	cost_usd?: number | null;
}

export interface MetricsSummaryBucket extends MetricsTotals {
	key?: string;
	bundle_id?: string;
	harness?: string;
	name?: string;
}

export interface MetricsSummaryResult {
	totals: MetricsTotals;
	by_bundle?: MetricsSummaryBucket[];
	by_harness?: MetricsSummaryBucket[];
}

export interface TraceSettingsPatch {
	trace_retention_days?: number;
	trace_max_spans?: number;
	otlp_ingest_enabled?: boolean;
	otlp_ingest_port?: number;
	otlp_export_enabled?: boolean;
	otlp_export_preset?: OtlpExportPreset;
	otlp_export_endpoint?: string;
	otlp_export_headers?: string;
}

export interface WaterfallRow {
	span: TraceSpan;
	depth: number;
	hasChildren: boolean;
	childCount: number;
	startMs: number;
	endMs: number;
	durationMs: number;
	offsetPct: number;
	widthPct: number;
}

export interface TraceGroup {
	traceId: string;
	rootName: string;
	rootKind: TraceSpanKind;
	status: 'ok' | 'error' | 'running';
	harnesses: string[];
	seatIds: string[];
	machineIds: string[];
	machineLabels: string[];
	bundleId: string | null;
	runId: string | null;
	spanCount: number;
	errorCount: number;
	startMs: number;
	endMs: number;
	totalLatencyMs: number;
	inputTokens: number;
	outputTokens: number;
	costUsd: number;
	costEstimated?: boolean;
	rows: WaterfallRow[];
}

function readNumericAttr(attrs: Record<string, unknown> | null | undefined, keys: string[]): number {
	if (!attrs) return 0;
	for (const k of keys) {
		const v = attrs[k];
		const n = typeof v === 'number' ? v : typeof v === 'string' ? Number(v) : NaN;
		if (Number.isFinite(n) && n > 0) return n;
	}
	return 0;
}

export function resolveSpanTokens(span: TraceSpan): {
	inputTokens: number;
	outputTokens: number;
	cacheReadTokens: number;
	cacheWriteTokens: number;
} {
	const attrs = span.attributes ?? null;
	const inputTokens =
		(typeof span.input_tokens === 'number' && Number.isFinite(span.input_tokens) && span.input_tokens > 0
			? span.input_tokens
			: 0) ||
		readNumericAttr(attrs, ['gen_ai.usage.input_tokens', 'input_tokens', 'prompt_tokens']);
	const outputTokens =
		(typeof span.output_tokens === 'number' && Number.isFinite(span.output_tokens) && span.output_tokens > 0
			? span.output_tokens
			: 0) ||
		readNumericAttr(attrs, ['gen_ai.usage.output_tokens', 'output_tokens', 'completion_tokens']);
	const cacheReadTokens =
		(typeof span.cache_read_tokens === 'number' && Number.isFinite(span.cache_read_tokens) && span.cache_read_tokens > 0
			? span.cache_read_tokens
			: 0) ||
		readNumericAttr(attrs, [
			'cache_read_tokens',
			'cached_input_tokens',
			'gen_ai.usage.cache_read_input_tokens',
			'cached_tokens'
		]);
	const cacheWriteTokens = readNumericAttr(attrs, [
		'cache_write_tokens',
		'cache_creation_input_tokens',
		'gen_ai.usage.cache_creation_input_tokens'
	]);
	return { inputTokens, outputTokens, cacheReadTokens, cacheWriteTokens };
}

/**
 * Resolve a span's USD cost: uses backend-reported `cost_usd` when >0, otherwise estimates
 * accurately from `(input_tokens, output_tokens, cache_read_tokens, cache_write_tokens)`
 * using the up-to-date 2025-2026 published model pricing table.
 */
export function resolveSpanCost(span: TraceSpan): {
	costUsd: number;
	estimated: boolean;
	pricing?: ModelPricingSpec;
} {
	if (typeof span.cost_usd === 'number' && Number.isFinite(span.cost_usd) && span.cost_usd > 0) {
		return { costUsd: span.cost_usd, estimated: false };
	}
	const { inputTokens, outputTokens, cacheReadTokens, cacheWriteTokens } = resolveSpanTokens(span);
	if (inputTokens <= 0 && outputTokens <= 0 && cacheReadTokens <= 0 && cacheWriteTokens <= 0) {
		return { costUsd: 0, estimated: false };
	}
	const attrs = span.attributes ?? {};
	const hint = String(
		span.model ||
			attrs['gen_ai.request.model'] ||
			attrs['gen_ai.response.model'] ||
			attrs['model'] ||
			span.harness ||
			span.agent ||
			''
	);
	const { costUsd, pricing } = calculateTokenCostUsd({
		modelOrHarness: hint,
		inputTokens,
		outputTokens,
		cacheReadTokens,
		cacheWriteTokens
	});
	return { costUsd, estimated: costUsd > 0, pricing };
}

export const TRACE_DEFAULT_POLL_MS = 5_000;
export const TRACE_LIVE_POLL_MS = 1_000;

/**
 * Strip any multi-host UI prefix (e.g. `laptop-agent/pane-x3m` -> `pane-x3m`)
 * so daemon RPC `seat_id` filters and alias comparisons operate on the raw seat ID.
 */
export function stripHostScopePrefix(raw: string): string {
	const trimmed = String(raw || '').trim();
	const slash = trimmed.lastIndexOf('/');
	return slash >= 0 ? trimmed.slice(slash + 1).trim() : trimmed;
}

/**
 * Resolve the canonical daemon `seat_id` filter for a pane from its aliases
 * (preferring `pane-*` after stripping any host prefix).
 */
export function resolvePaneSeatQuery(
	aliases: readonly (string | null | undefined)[]
): string | undefined {
	const cleaned = aliases
		.map((a) => stripHostScopePrefix(String(a || '')))
		.filter(Boolean);
	if (cleaned.length === 0) return undefined;
	return cleaned.find((a) => /^pane-/i.test(a)) ?? cleaned[0];
}

/**
 * Match a span's `seat_id` against any alias of a Lattice pane
 * (e.g. daemon PTY `LATTICE_SEAT_ID="pane-x3m"`, pane code `"px3m"`, local target `"wvrg:tq8z:px3m"`,
 * remote-scoped `"laptop/pane-x3m"`, or full machine-qualified address `"mv48v:wvrg:tq8z:px3m"`).
 */
export function spanMatchesSeatAliases(
	span: TraceSpan,
	aliases: readonly (string | null | undefined)[]
): boolean {
	const raw = stripHostScopePrefix(String(span.seat_id || '')).toLowerCase();
	if (!raw) return false;
	const cleanAliases = aliases
		.map((a) => stripHostScopePrefix(String(a || '')).toLowerCase())
		.filter(Boolean);
	if (cleanAliases.length === 0) return false;

	// Mirror `lattice-storage::seat_id_matches`: take tail after last `:`, strip `pane-` or `p<alnum>`.
	const extractPaneSuffix = (v: string): string | null => {
		const tail = v.includes(':') ? v.slice(v.lastIndexOf(':') + 1) : v;
		if (!tail) return null;
		if (tail.startsWith('pane-') && tail.length > 5) return tail.slice(5);
		if (tail.length >= 2 && tail.startsWith('p') && /[a-z0-9]/i.test(tail[1])) {
			return tail.slice(1);
		}
		return null;
	};
	const spanSuffix = extractPaneSuffix(raw);

	for (const alias of cleanAliases) {
		if (raw === alias) return true;
		if (raw.endsWith(`:${alias}`) || alias.endsWith(`:${raw}`)) return true;
		if (spanSuffix) {
			const aliasSuffix = extractPaneSuffix(alias);
			if (aliasSuffix && aliasSuffix === spanSuffix) return true;
		}
	}
	return false;
}

export const MAX_TRACE_RETENTION_DAYS = 7;

export function clampRetentionDays(days: unknown, maxDays = MAX_TRACE_RETENTION_DAYS): number {
	const cap = Math.max(1, Math.min(MAX_TRACE_RETENTION_DAYS, Math.floor(Number(maxDays) || MAX_TRACE_RETENTION_DAYS)));
	const n = Math.round(Number(days));
	if (!Number.isFinite(n) || n < 1) return 1;
	return Math.min(cap, n);
}

function parseTimestampMs(raw: string | null | undefined): number | null {
	if (!raw) return null;
	const ms = Date.parse(raw);
	return Number.isFinite(ms) ? ms : null;
}

function spanTiming(span: TraceSpan): { startMs: number; endMs: number; durationMs: number } {
	const parsedStart = parseTimestampMs(span.started_at);
	const parsedEnd = parseTimestampMs(span.ended_at);
	const reportedLatency =
		typeof span.latency_ms === 'number' && Number.isFinite(span.latency_ms) && span.latency_ms >= 0
			? span.latency_ms
			: null;

	if (parsedStart !== null && parsedEnd !== null && parsedEnd >= parsedStart) {
		const dur = reportedLatency ?? parsedEnd - parsedStart;
		return { startMs: parsedStart, endMs: Math.max(parsedEnd, parsedStart + dur), durationMs: dur };
	}
	if (parsedStart !== null) {
		const dur = reportedLatency ?? 0;
		return { startMs: parsedStart, endMs: parsedStart + dur, durationMs: dur };
	}
	if (parsedEnd !== null) {
		const dur = reportedLatency ?? 0;
		return { startMs: Math.max(0, parsedEnd - dur), endMs: parsedEnd, durationMs: dur };
	}
	const dur = reportedLatency ?? 0;
	return { startMs: 0, endMs: dur, durationMs: dur };
}

/**
 * Pair raw adjacent `*.PreInvocation` + `*.PostInvocation` hook spans on the same `(seat_id, harness)`
 * that arrived as separate single-span traces without latency, turning them into a unified Turn trace
 * with real elapsed latency (`Post.startMs - Pre.startMs`).
 */
function synthesizePairedInvocations(spans: readonly TraceSpan[]): TraceSpan[] {
	const byTraceCount = new Map<string, number>();
	for (const sp of spans) {
		const tid = sp.trace_id || sp.span_id;
		byTraceCount.set(tid, (byTraceCount.get(tid) ?? 0) + 1);
	}

	const isBarePre = (sp: TraceSpan) =>
		byTraceCount.get(sp.trace_id || sp.span_id) === 1 &&
		!sp.parent_span_id &&
		sp.latency_ms == null &&
		/\.PreInvocation$/i.test(sp.name);
	const isBarePost = (sp: TraceSpan) =>
		byTraceCount.get(sp.trace_id || sp.span_id) === 1 &&
		!sp.parent_span_id &&
		sp.latency_ms == null &&
		/\.PostInvocation$/i.test(sp.name);

	const sorted = spans
		.map((sp, idx) => ({ sp, idx, t: spanTiming(sp).startMs }))
		.sort((a, b) => a.t - b.t || a.idx - b.idx);

	const pendingPreByKey = new Map<string, { sp: TraceSpan; t: number }>();
	const consumedIds = new Set<string>();
	const synthesized: TraceSpan[] = [];

	for (const item of sorted) {
		const sp = item.sp;
		const harness = String(sp.harness || sp.agent || '').toLowerCase();
		const cwd = String((sp.attributes && (sp.attributes as Record<string, unknown>).cwd) || '');
		const key = `${harness}|${sp.seat_id || ''}|${cwd}`;

		if (isBarePre(sp)) {
			pendingPreByKey.set(key, { sp, t: item.t });
			continue;
		}
		if (isBarePost(sp)) {
			const pre = pendingPreByKey.get(key);
			if (pre && item.t >= pre.t && item.t - pre.t <= 5 * 60_000) {
				pendingPreByKey.delete(key);
				consumedIds.add(pre.sp.span_id);
				consumedIds.add(sp.span_id);
				const elapsedMs = Math.max(0, item.t - pre.t);
				const turnTraceId = pre.sp.trace_id || pre.sp.span_id;
				const turnSpanId = `${pre.sp.span_id}:turn`;
				const mergedAttrs = {
					...(pre.sp.attributes || {}),
					...(sp.attributes || {}),
					event: 'InvocationTurn',
					paired_from: 'PreInvocation+PostInvocation'
				};
				const rootTurn: TraceSpan = {
					...sp,
					span_id: turnSpanId,
					trace_id: turnTraceId,
					parent_span_id: null,
					kind: 'turn',
					name: `${sp.harness || sp.agent || 'agent'}.turn`,
					latency_ms: elapsedMs,
					started_at: pre.sp.started_at,
					ended_at: sp.ended_at || sp.started_at,
					attributes: mergedAttrs
				};
				synthesized.push(
					rootTurn,
					{
						...pre.sp,
						trace_id: turnTraceId,
						parent_span_id: turnSpanId,
						kind: 'hook',
						latency_ms: 0
					},
					{
						...sp,
						trace_id: turnTraceId,
						parent_span_id: turnSpanId,
						kind: 'hook',
						latency_ms: 0
					}
				);
			}
		}
	}

	if (consumedIds.size === 0) return spans as TraceSpan[];
	const out: TraceSpan[] = [];
	for (const sp of spans) {
		if (!consumedIds.has(sp.span_id)) out.push(sp);
	}
	for (const sp of synthesized) out.push(sp);
	return out;
}

/**
 * Group flat spans by `trace_id`, construct a cycle-safe parent/child hierarchy,
 * and compute relative waterfall offsets & widths for each span.
 */
export function groupTraces(spans: readonly TraceSpan[]): TraceGroup[] {
	if (!Array.isArray(spans) || spans.length === 0) return [];
	const normalizedSpans = synthesizePairedInvocations(spans);

	const byTrace = new Map<string, TraceSpan[]>();
	for (const sp of normalizedSpans) {
		if (!sp || !sp.span_id) continue;
		const tid = sp.trace_id || sp.span_id;
		const bucketKey = sp.machine_id ? `${sp.machine_id}::${tid}` : tid;
		const bucket = byTrace.get(bucketKey);
		if (bucket) bucket.push(sp);
		else byTrace.set(bucketKey, [sp]);
	}

	const groups: TraceGroup[] = [];

	for (const [, rawListInitial] of byTrace.entries()) {
		const traceId = rawListInitial[0]?.trace_id || rawListInitial[0]?.span_id || '';
		// Deduplicate duplicate orphan `.Stop` spans emitted by dual hook configs in the same trace
		// (e.g. Grok firing a paired Stop with parent_span_id+latency alongside an orphan null-latency Stop with identical cost).
		const pairedStops = rawListInitial.filter(
			(s) => /\.Stop$/i.test(s.name) && (s.parent_span_id || (s.latency_ms != null && s.latency_ms > 0))
		);
		const rawList =
			pairedStops.length > 0
				? rawListInitial.filter((s) => {
						if (!/\.Stop$/i.test(s.name) || s.parent_span_id || (s.latency_ms != null && s.latency_ms > 0)) {
							return true;
						}
						const dup = pairedStops.some(
							(p) =>
								p.name === s.name &&
								p.cost_usd === s.cost_usd &&
								p.input_tokens === s.input_tokens &&
								p.output_tokens === s.output_tokens
						);
						return !dup;
					})
				: rawListInitial;

		// Normalize parent Pre* spans that are still marked "running" even though a child span
		// (e.g. PostInvocation / PostToolUse) already completed under them.
		const childStatusByParent = new Map<string, { hasOk: boolean; hasError: boolean; maxDur: number }>();
		for (const sp of rawList) {
			if (!sp.parent_span_id) continue;
			const cur = childStatusByParent.get(sp.parent_span_id) ?? { hasOk: false, hasError: false, maxDur: 0 };
			if (sp.status === 'error') cur.hasError = true;
			else if (sp.status === 'ok') cur.hasOk = true;
			if (typeof sp.latency_ms === 'number' && Number.isFinite(sp.latency_ms) && sp.latency_ms > cur.maxDur) {
				cur.maxDur = sp.latency_ms;
			}
			childStatusByParent.set(sp.parent_span_id, cur);
		}
		const list = rawList.map((sp) => {
			if (sp.status !== 'running') return sp;
			const cs = childStatusByParent.get(sp.span_id);
			if (!cs || (!cs.hasOk && !cs.hasError)) return sp;
			return {
				...sp,
				status: cs.hasError ? 'error' : 'ok',
				latency_ms: sp.latency_ms ?? (cs.maxDur > 0 ? cs.maxDur : null)
			};
		});

		const byId = new Map<string, TraceSpan>();
		const timings = new Map<string, { startMs: number; endMs: number; durationMs: number }>();
		for (const sp of list) {
			byId.set(sp.span_id, sp);
			timings.set(sp.span_id, spanTiming(sp));
		}

		const childrenMap = new Map<string, TraceSpan[]>();
		const roots: TraceSpan[] = [];
		const orphanChildren: TraceSpan[] = [];
		for (const sp of list) {
			const pid = sp.parent_span_id;
			if (pid && pid !== sp.span_id && byId.has(pid)) {
				const arr = childrenMap.get(pid);
				if (arr) arr.push(sp);
				else childrenMap.set(pid, [sp]);
			} else if (pid && pid !== sp.span_id) {
				orphanChildren.push(sp);
			} else {
				roots.push(sp);
			}
		}

		// If the daemon rewrote OTLP span_ids while preserving original parent_span_ids,
		// attach orphan children under the trace's primary root so tree depth & guide lines render cleanly.
		if (roots.length > 0 && orphanChildren.length > 0) {
			roots.sort((a, b) => timings.get(a.span_id)!.startMs - timings.get(b.span_id)!.startMs);
			const primaryRootId = roots[0].span_id;
			const arr = childrenMap.get(primaryRootId) ?? [];
			for (const oc of orphanChildren) arr.push(oc);
			childrenMap.set(primaryRootId, arr);
		} else {
			for (const oc of orphanChildren) roots.push(oc);
		}

		const sortByStart = (a: TraceSpan, b: TraceSpan) => {
			const ta = timings.get(a.span_id)!;
			const tb = timings.get(b.span_id)!;
			if (ta.startMs !== tb.startMs) return ta.startMs - tb.startMs;
			return a.span_id.localeCompare(b.span_id);
		};
		roots.sort(sortByStart);
		for (const kids of childrenMap.values()) kids.sort(sortByStart);

		// Compute trace time bounds
		let traceStart = Infinity;
		let traceEnd = -Infinity;
		for (const t of timings.values()) {
			if (t.startMs < traceStart) traceStart = t.startMs;
			if (t.endMs > traceEnd) traceEnd = t.endMs;
		}
		if (!Number.isFinite(traceStart)) traceStart = 0;
		if (!Number.isFinite(traceEnd) || traceEnd < traceStart) traceEnd = traceStart;
		const totalSpanWindow = Math.max(1, traceEnd - traceStart);

		// DFS flatten with cycle protection
		const rows: WaterfallRow[] = [];
		const visited = new Set<string>();

		const visit = (sp: TraceSpan, depth: number) => {
			if (visited.has(sp.span_id)) return;
			visited.add(sp.span_id);
			const kids = childrenMap.get(sp.span_id) ?? [];
			const t = timings.get(sp.span_id)!;
			const rawOffset = ((t.startMs - traceStart) / totalSpanWindow) * 100;
			const offsetPct = Math.max(0, Math.min(98.5, Number.isFinite(rawOffset) ? rawOffset : 0));
			const rawWidth = (Math.max(0, t.endMs - t.startMs) / totalSpanWindow) * 100;
			const widthPct = Math.max(
				1.5,
				Math.min(100 - offsetPct, Number.isFinite(rawWidth) ? rawWidth : 1.5)
			);
			rows.push({
				span: sp,
				depth,
				hasChildren: kids.length > 0,
				childCount: kids.length,
				startMs: t.startMs,
				endMs: t.endMs,
				durationMs: t.durationMs,
				offsetPct,
				widthPct
			});
			for (const child of kids) {
				visit(child, depth + 1);
			}
		};

		for (const root of roots) visit(root, 0);
		// Include any spans that formed a cycle without a true root
		for (const sp of list) {
			if (!visited.has(sp.span_id)) visit(sp, 0);
		}

		// If the backend emitted second-truncated timestamps so all child/sibling spans collapsed to offset 0,
		// stagger non-root spans sequentially within the parent duration so the Jaeger waterfall stays readable.
		if (rows.length > 1) {
			const children = rows.slice(1);
			const allSameStart = children.every((r) => r.startMs === rows[0].startMs);
			const sumDur = children.reduce((acc, r) => acc + Math.max(0, r.durationMs), 0);
			if (allSameStart && sumDur > 0) {
				const denom = Math.max(totalSpanWindow, sumDur, 1);
				let cursorMs = 0;
				for (const r of children) {
					r.offsetPct = Math.max(0, Math.min(96, (cursorMs / denom) * 100));
					r.widthPct = Math.max(
						1.5,
						Math.min(100 - r.offsetPct, (Math.max(0, r.durationMs) / denom) * 100)
					);
					r.startMs = rows[0].startMs + cursorMs;
					r.endMs = r.startMs + r.durationMs;
					cursorMs += Math.max(0, r.durationMs);
				}
			}
		}

		let errorCount = 0;
		let runningCount = 0;
		let inputTokens = 0;
		let outputTokens = 0;
		let costUsd = 0;
		let costEstimated = false;
		const harnessSet = new Set<string>();
		const seatSet = new Set<string>();
		const machineIdSet = new Set<string>();
		const machineLabelSet = new Set<string>();
		let bundleId: string | null = null;
		let runId: string | null = null;

		for (const sp of list) {
			if (sp.status === 'error') errorCount += 1;
			else if (sp.status === 'running') runningCount += 1;
			const toks = resolveSpanTokens(sp);
			inputTokens += toks.inputTokens;
			outputTokens += toks.outputTokens;
			const c = resolveSpanCost(sp);
			costUsd += c.costUsd;
			if (c.estimated) costEstimated = true;
			const h = (sp.harness || sp.agent || '').trim();
			if (h) harnessSet.add(h);
			if (sp.seat_id) seatSet.add(sp.seat_id);
			if (sp.machine_id) machineIdSet.add(sp.machine_id);
			if (sp.machine_label) machineLabelSet.add(sp.machine_label);
			if (!bundleId && sp.bundle_id) bundleId = sp.bundle_id;
			if (!runId && sp.run_id) runId = sp.run_id;
		}

		const primary = rows[0]?.span ?? list[0];
		const totalLatencyMs =
			traceEnd > traceStart
				? Math.round(traceEnd - traceStart)
				: Math.round(
						rows.reduce((max, r) => Math.max(max, r.durationMs), 0)
					);

		groups.push({
			traceId,
			rootName: primary?.name || traceId,
			rootKind: primary?.kind || 'span',
			status: errorCount > 0 ? 'error' : runningCount > 0 ? 'running' : 'ok',
			harnesses: Array.from(harnessSet),
			seatIds: Array.from(seatSet),
			machineIds: Array.from(machineIdSet),
			machineLabels: Array.from(machineLabelSet),
			bundleId,
			runId,
			spanCount: rows.length,
			errorCount,
			startMs: traceStart,
			endMs: traceEnd,
			totalLatencyMs,
			inputTokens,
			outputTokens,
			costUsd,
			costEstimated,
			rows
		});
	}

	// Newest traces first
	groups.sort((a, b) => b.startMs - a.startMs || b.endMs - a.endMs);
	return groups;
}

export interface WaterfallTick {
	pct: number;
	label: string;
}

export function buildWaterfallTicks(totalLatencyMs: number): WaterfallTick[] {
	const total = Math.max(0, Number.isFinite(totalLatencyMs) ? totalLatencyMs : 0);
	const stops = [0, 25, 50, 75, 100];
	return stops.map((pct) => ({
		pct,
		label: pct === 0 ? '0ms' : formatLatency((total * pct) / 100)
	}));
}

export interface LatencyScatterPoint {
	traceId: string;
	rootName: string;
	status: 'ok' | 'error' | 'running';
	latencyMs: number;
	spanCount: number;
	xPct: number;
	yPct: number;
	startMs: number;
}

export function buildLatencyScatter(
	groups: readonly TraceGroup[],
	maxPoints = 90
): { points: LatencyScatterPoint[]; maxLatencyMs: number } {
	if (!Array.isArray(groups) || groups.length === 0) {
		return { points: [], maxLatencyMs: 0 };
	}
	// Take most recent `maxPoints`, ordered oldest -> newest along X axis
	const slice = groups.slice(0, maxPoints).slice().reverse();
	let minT = Infinity;
	let maxT = -Infinity;
	let maxLat = 0;
	for (const g of slice) {
		if (g.startMs < minT) minT = g.startMs;
		if (g.startMs > maxT) maxT = g.startMs;
		if (g.totalLatencyMs > maxLat) maxLat = g.totalLatencyMs;
	}
	const spanT = maxT - minT;
	const latScale = Math.max(1, maxLat);
	const points = slice.map((g, idx) => {
		const xPct =
			slice.length === 1
				? 50
				: spanT > 0
					? 3 + ((g.startMs - minT) / spanT) * 94
					: 3 + (idx / (slice.length - 1)) * 94;
		// Log-compressed Y so both <5ms and 12s traces remain distinguishable
		const normY =
			maxLat <= 1
				? 0.25
				: Math.log10(1 + Math.max(0, g.totalLatencyMs)) / Math.log10(1 + latScale);
		const yPct = Math.max(12, Math.min(88, 88 - normY * 74));
		return {
			traceId: g.traceId,
			rootName: g.rootName,
			status: g.status,
			latencyMs: g.totalLatencyMs,
			spanCount: g.spanCount,
			xPct,
			yPct,
			startMs: g.startMs
		};
	});
	return { points, maxLatencyMs: maxLat };
}

export interface SpanDiagnosticField {
	label: string;
	value: string;
	isJson: boolean;
}

export interface SpanDiagnostics {
	errorMessage: string | null;
	inputs: SpanDiagnosticField[];
	outputs: SpanDiagnosticField[];
	flatAttributes: { key: string; value: string; typeTag: 'str' | 'num' | 'bool' | 'json' }[];
}

const INPUT_KEYS = new Set([
	'input',
	'inputs',
	'prompt',
	'messages',
	'command',
	'cmd',
	'args',
	'arguments',
	'tool_input',
	'tool.input',
	'params',
	'query',
	'request'
]);
const OUTPUT_KEYS = new Set([
	'output',
	'outputs',
	'response',
	'result',
	'stdout',
	'tool_output',
	'tool.output',
	'completion',
	'content',
	'reply'
]);
const ERROR_KEYS = new Set([
	'error',
	'error_message',
	'error.message',
	'exception',
	'exception.message',
	'stderr',
	'failure',
	'failure_reason'
]);

function stringifyField(val: unknown): { value: string; isJson: boolean } {
	if (typeof val === 'string') {
		const trimmed = val.trim();
		if ((trimmed.startsWith('{') && trimmed.endsWith('}')) || (trimmed.startsWith('[') && trimmed.endsWith(']'))) {
			try {
				return { value: JSON.stringify(JSON.parse(trimmed), null, 2), isJson: true };
			} catch {
				return { value: val, isJson: false };
			}
		}
		return { value: val, isJson: false };
	}
	if (val === null || val === undefined) return { value: '', isJson: false };
	if (typeof val === 'number' || typeof val === 'boolean') return { value: String(val), isJson: false };
	try {
		return { value: JSON.stringify(val, null, 2), isJson: true };
	} catch {
		return { value: String(val), isJson: false };
	}
}

export function extractSpanDiagnostics(span: TraceSpan | null | undefined): SpanDiagnostics {
	if (!span) {
		return { errorMessage: null, inputs: [], outputs: [], flatAttributes: [] };
	}
	const attrs = span.attributes && typeof span.attributes === 'object' ? span.attributes : {};
	let errorMessage: string | null = null;
	const inputs: SpanDiagnosticField[] = [];
	const outputs: SpanDiagnosticField[] = [];
	const flatAttributes: { key: string; value: string; typeTag: 'str' | 'num' | 'bool' | 'json' }[] = [];

	const seenInput = new Set<string>();
	const seenOutput = new Set<string>();

	const entries = Object.entries(attrs).sort(([a], [b]) => a.localeCompare(b));
	for (const [k, v] of entries) {
		if (v === null || v === undefined || v === '') continue;
		const lower = k.toLowerCase();
		const formatted = stringifyField(v);
		if (ERROR_KEYS.has(lower) || lower.endsWith('.error') || lower.endsWith('_error')) {
			if (!errorMessage && formatted.value.trim()) {
				errorMessage = formatted.value.trim();
			}
		}
		if (INPUT_KEYS.has(lower)) {
			inputs.push({ label: k, value: formatted.value, isJson: formatted.isJson });
			seenInput.add(lower);
		} else if (OUTPUT_KEYS.has(lower)) {
			outputs.push({ label: k, value: formatted.value, isJson: formatted.isJson });
			seenOutput.add(lower);
		}
		const typeTag: 'str' | 'num' | 'bool' | 'json' =
			typeof v === 'string'
				? 'str'
				: typeof v === 'number'
					? 'num'
					: typeof v === 'boolean'
						? 'bool'
						: 'json';
		flatAttributes.push({
			key: k,
			typeTag,
			value:
				typeof v === 'string'
					? v
					: typeof v === 'number' || typeof v === 'boolean'
						? String(v)
						: JSON.stringify(v)
		});
	}

	// Include top-level `span.prompt` / `span.output` promoted by the daemon when not already in attributes
	if (typeof span.prompt === 'string' && span.prompt.trim() && !seenInput.has('prompt')) {
		const formatted = stringifyField(span.prompt);
		inputs.unshift({ label: 'prompt', value: formatted.value, isJson: formatted.isJson });
	}
	if (typeof span.output === 'string' && span.output.trim() && !seenOutput.has('output')) {
		const formatted = stringifyField(span.output);
		outputs.unshift({ label: 'output', value: formatted.value, isJson: formatted.isJson });
	}

	if (!errorMessage && span.status === 'error') {
		errorMessage = `Span "${span.name}" exited with error status.`;
	}

	return { errorMessage, inputs, outputs, flatAttributes };
}

export function formatRelativeAge(ms: number, nowMs = Date.now()): string {
	if (!ms || !Number.isFinite(ms)) return '';
	const diffSec = Math.max(0, Math.round((nowMs - ms) / 1000));
	if (diffSec < 5) return 'now';
	if (diffSec < 60) return `${diffSec}s ago`;
	const mins = Math.floor(diffSec / 60);
	if (mins < 60) return `${mins}m ago`;
	const hrs = Math.floor(mins / 60);
	if (hrs < 24) return `${hrs}h ago`;
	const days = Math.floor(hrs / 24);
	return `${days}d ago`;
}

export function spanKindAccent(kind: TraceSpanKind, status: TraceSpanStatus): {
	barClass: string;
	badgeClass: string;
	dotClass: string;
} {
	if (status === 'error') {
		return {
			barClass: 'bg-status-err/80',
			badgeClass: 'border-status-err/35 bg-status-err/10 text-status-err',
			dotClass: 'bg-status-err'
		};
	}
	if (status === 'running') {
		return {
			barClass: 'bg-status-warn/80',
			badgeClass: 'border-status-warn/35 bg-status-warn/10 text-status-warn',
			dotClass: 'bg-status-warn'
		};
	}
	// Calm Lattice monochrome hierarchy: distinguish span kinds via subtle tonal weight + icon,
	// reserving color strictly for errors and active in-flight spans.
	switch (String(kind || '').toLowerCase()) {
		case 'llm':
			return {
				barClass: 'bg-ink/70',
				badgeClass: 'border-border-strong bg-elevated text-ink',
				dotClass: 'bg-ink/75'
			};
		case 'tool':
			return {
				barClass: 'bg-ink/55',
				badgeClass: 'border-border-subtle bg-elevated/80 text-ink-muted',
				dotClass: 'bg-ink/60'
			};
		case 'turn':
		case 'agent':
			return {
				barClass: 'bg-ink/45',
				badgeClass: 'border-border-subtle bg-panel text-ink-muted',
				dotClass: 'bg-ink/50'
			};
		default:
			return {
				barClass: 'bg-ink/35',
				badgeClass: 'border-border-subtle bg-panel/70 text-ink-dim',
				dotClass: 'bg-ink-dim'
			};
	}
}

/**
 * Langfuse-inspired structured search query parser.
 * Supports tokens like:
 *   status:error  -harness:agy  kind:tool  latency:>500  latency:>=1s  seat:mv48v  trace:tr_123
 * plus plain full-text terms matched against span name, trace_id, span_id, and attributes.
 */
export interface ParsedTraceQuery {
	terms: string[];
	negatedTerms: string[];
	status: string[];
	excludeStatus: string[];
	harness: string[];
	excludeHarness: string[];
	kind: string[];
	excludeKind: string[];
	machine: string[];
	excludeMachine: string[];
	seat: string[];
	trace: string[];
	minLatencyMs: number | null;
	maxLatencyMs: number | null;
	minCostUsd: number | null;
}

function parseLatencyToken(raw: string): number | null {
	const m = raw.trim().match(/^(\d+(?:\.\d+)?)(ms|s)?$/i);
	if (!m) return null;
	const n = Number(m[1]);
	if (!Number.isFinite(n)) return null;
	return m[2]?.toLowerCase() === 's' ? n * 1000 : n;
}

export function parseTraceSearchQuery(raw: string): ParsedTraceQuery {
	const parsed: ParsedTraceQuery = {
		terms: [],
		negatedTerms: [],
		status: [],
		excludeStatus: [],
		harness: [],
		excludeHarness: [],
		kind: [],
		excludeKind: [],
		machine: [],
		excludeMachine: [],
		seat: [],
		trace: [],
		minLatencyMs: null,
		maxLatencyMs: null,
		minCostUsd: null
	};
	const tokens = String(raw || '')
		.trim()
		.split(/\s+/)
		.filter(Boolean);

	for (const tok of tokens) {
		const negated = tok.startsWith('-') && tok.length > 1;
		const clean = negated ? tok.slice(1) : tok;
		const colonIdx = clean.indexOf(':');
		if (colonIdx > 0 && colonIdx < clean.length - 1) {
			const field = clean.slice(0, colonIdx).toLowerCase();
			const val = clean.slice(colonIdx + 1).trim();
			const valLower = val.toLowerCase();
			if (field === 'status' || field === 'level') {
				const mapped = valLower === 'err' ? 'error' : valLower;
				(negated ? parsed.excludeStatus : parsed.status).push(mapped);
				continue;
			}
			if (field === 'harness' || field === 'agent') {
				(negated ? parsed.excludeHarness : parsed.harness).push(valLower);
				continue;
			}
			if (field === 'kind' || field === 'type') {
				(negated ? parsed.excludeKind : parsed.kind).push(valLower);
				continue;
			}
			if (field === 'machine' || field === 'host') {
				(negated ? parsed.excludeMachine : parsed.machine).push(valLower);
				continue;
			}
			if (field === 'seat' || field === 'pane') {
				parsed.seat.push(valLower);
				continue;
			}
			if (field === 'trace' || field === 'trace_id') {
				parsed.trace.push(valLower);
				continue;
			}
			if (field === 'latency' || field === 'dur' || field === 'duration') {
				const cmp = val.match(/^(>=|>|<=|<)?(.+)$/);
				if (cmp) {
					const ms = parseLatencyToken(cmp[2]);
					if (ms !== null) {
						if (cmp[1] === '<' || cmp[1] === '<=') parsed.maxLatencyMs = ms;
						else parsed.minLatencyMs = ms;
						continue;
					}
				}
			}
			if (field === 'cost') {
				const cmp = val.match(/^(>=|>)?\$?(\d+(?:\.\d+)?)$/);
				if (cmp) {
					const usd = Number(cmp[2]);
					if (Number.isFinite(usd)) {
						parsed.minCostUsd = usd;
						continue;
					}
				}
			}
		}
		if (negated) parsed.negatedTerms.push(clean.toLowerCase());
		else parsed.terms.push(clean.toLowerCase());
	}
	return parsed;
}

export function spanMatchesParsedQuery(span: TraceSpan, q: ParsedTraceQuery): boolean {
	const st = String(span.status || 'ok').toLowerCase();
	const harness = String(span.harness || span.agent || '').toLowerCase();
	const kind = String(span.kind || '').toLowerCase();
	const seat = String(span.seat_id || '').toLowerCase();
	const machine = `${span.machine_label || ''} ${span.machine_id || ''}`.trim().toLowerCase();
	const lat = typeof span.latency_ms === 'number' && Number.isFinite(span.latency_ms) ? span.latency_ms : 0;
	const cost = typeof span.cost_usd === 'number' && Number.isFinite(span.cost_usd) ? span.cost_usd : 0;

	if (q.status.length > 0 && !q.status.includes(st)) return false;
	if (q.excludeStatus.length > 0 && q.excludeStatus.includes(st)) return false;
	if (q.harness.length > 0 && !q.harness.some((h) => harness.includes(h))) return false;
	if (q.excludeHarness.length > 0 && q.excludeHarness.some((h) => harness.includes(h))) return false;
	if (q.kind.length > 0 && !q.kind.includes(kind)) return false;
	if (q.excludeKind.length > 0 && q.excludeKind.includes(kind)) return false;
	if (q.machine.length > 0 && !q.machine.some((m) => machine.includes(m))) return false;
	if (q.excludeMachine.length > 0 && q.excludeMachine.some((m) => machine.includes(m))) return false;
	if (q.seat.length > 0 && !q.seat.some((s) => seat.includes(s))) return false;
	if (q.trace.length > 0 && !q.trace.some((t) => span.trace_id.toLowerCase().includes(t))) return false;
	if (q.minLatencyMs !== null && lat < q.minLatencyMs) return false;
	if (q.maxLatencyMs !== null && lat > q.maxLatencyMs) return false;
	if (q.minCostUsd !== null && cost < q.minCostUsd) return false;

	if (q.terms.length > 0 || q.negatedTerms.length > 0) {
		const haystack = [
			span.name,
			span.trace_id,
			span.span_id,
			span.harness,
			span.agent,
			span.seat_id,
			span.machine_label,
			span.machine_id,
			span.kind,
			span.status,
			span.attributes ? JSON.stringify(span.attributes) : ''
		]
			.filter(Boolean)
			.join(' ')
			.toLowerCase();
		for (const term of q.terms) {
			if (!haystack.includes(term)) return false;
		}
		for (const neg of q.negatedTerms) {
			if (haystack.includes(neg)) return false;
		}
	}
	return true;
}

export interface FacetOption {
	value: string;
	count: number;
}

export interface TraceFacetCounts {
	machine: FacetOption[];
	status: FacetOption[];
	harness: FacetOption[];
	kind: FacetOption[];
	name: FacetOption[];
	seat: FacetOption[];
}

function sortedFacet(map: Map<string, number>, limit = 40): FacetOption[] {
	return Array.from(map.entries())
		.map(([value, count]) => ({ value, count }))
		.sort((a, b) => b.count - a.count || a.value.localeCompare(b.value))
		.slice(0, limit);
}

export function computeFacetCounts(
	spans: readonly TraceSpan[],
	knownMachines: readonly string[] = []
): TraceFacetCounts {
	const machine = new Map<string, number>();
	for (const m of knownMachines) {
		const clean = String(m || '').trim();
		if (clean && !machine.has(clean)) machine.set(clean, 0);
	}
	const status = new Map<string, number>();
	const harness = new Map<string, number>();
	const kind = new Map<string, number>();
	const name = new Map<string, number>();
	const seat = new Map<string, number>();

	for (const sp of spans) {
		const mLabel = String(sp.machine_label || sp.machine_id || '').trim();
		if (mLabel) machine.set(mLabel, (machine.get(mLabel) ?? 0) + 1);

		const st = String(sp.status || 'ok').toLowerCase();
		status.set(st, (status.get(st) ?? 0) + 1);

		const h = String(sp.harness || sp.agent || '').trim();
		if (h) harness.set(h, (harness.get(h) ?? 0) + 1);

		const k = String(sp.kind || 'span').toLowerCase();
		kind.set(k, (kind.get(k) ?? 0) + 1);

		if (sp.name) name.set(sp.name, (name.get(sp.name) ?? 0) + 1);
		if (sp.seat_id) seat.set(sp.seat_id, (seat.get(sp.seat_id) ?? 0) + 1);
	}

	return {
		machine: sortedFacet(machine, 20),
		status: sortedFacet(status, 10),
		harness: sortedFacet(harness, 20),
		kind: sortedFacet(kind, 20),
		name: sortedFacet(name, 30),
		seat: sortedFacet(seat, 20)
	};
}

export type OutlierMetricKey = 'count' | 'latency' | 'errors';

export interface OutlierBucket {
	index: number;
	startMs: number;
	endMs: number;
	count: number;
	errorCount: number;
	maxLatencyMs: number;
	value: number;
	heightPct: number;
	label: string;
}

/**
 * Langfuse OutlierBarStrip dense time-bucketing with sqrt scaling so
 * small counts remain visible alongside spikes, and clicking a bucket filters that time window.
 */
export function buildOutlierBuckets(
	groups: readonly TraceGroup[],
	metric: OutlierMetricKey = 'count',
	bucketCount = 36
): { buckets: OutlierBucket[]; maxValue: number; minMs: number; maxMs: number } {
	if (!Array.isArray(groups) || groups.length === 0) {
		return { buckets: [], maxValue: 0, minMs: 0, maxMs: 0 };
	}
	let minMs = Infinity;
	let maxMs = -Infinity;
	for (const g of groups) {
		if (g.startMs > 0) {
			if (g.startMs < minMs) minMs = g.startMs;
			if (g.startMs > maxMs) maxMs = g.startMs;
		}
	}
	if (!Number.isFinite(minMs) || !Number.isFinite(maxMs)) {
		return { buckets: [], maxValue: 0, minMs: 0, maxMs: 0 };
	}
	const spanMs = Math.max(60_000, maxMs - minMs);
	const effectiveMin = maxMs - spanMs;
	const n = Math.max(8, Math.min(60, bucketCount));
	const stepMs = spanMs / n;

	const raw = Array.from({ length: n }, (_, index) => ({
		index,
		startMs: Math.floor(effectiveMin + index * stepMs),
		endMs: Math.ceil(effectiveMin + (index + 1) * stepMs),
		count: 0,
		errorCount: 0,
		maxLatencyMs: 0,
		value: 0,
		heightPct: 0,
		label: formatTraceTimestamp(effectiveMin + index * stepMs)
	}));

	for (const g of groups) {
		const idx = Math.max(0, Math.min(n - 1, Math.floor((g.startMs - effectiveMin) / stepMs)));
		const b = raw[idx];
		b.count += g.spanCount;
		b.errorCount += g.errorCount;
		if (g.totalLatencyMs > b.maxLatencyMs) b.maxLatencyMs = g.totalLatencyMs;
	}

	let maxValue = 0;
	for (const b of raw) {
		b.value = metric === 'count' ? b.count : metric === 'errors' ? b.errorCount : b.maxLatencyMs;
		if (b.value > maxValue) maxValue = b.value;
	}

	const denom = maxValue > 0 ? Math.sqrt(maxValue) : 1;
	for (const b of raw) {
		b.heightPct = b.value > 0 ? Math.max(10, Math.round((Math.sqrt(b.value) / denom) * 100)) : 0;
	}

	return { buckets: raw, maxValue, minMs: effectiveMin, maxMs };
}

/** Langfuse metric emphasis: returns true when a span accounts for >=75% of the trace total. */
export function isBottleneckSpan(durationMs: number, traceTotalMs: number): boolean {
	if (traceTotalMs <= 0 || durationMs <= 0) return false;
	return durationMs / traceTotalMs >= 0.75;
}

export function formatLatency(ms: number | null | undefined): string {
	if (ms === null || ms === undefined || !Number.isFinite(ms) || ms < 0) return '—';
	if (ms < 1) return '<1ms';
	if (ms < 1000) return `${Math.round(ms)}ms`;
	const secs = ms / 1000;
	if (secs < 60) return `${secs.toFixed(secs >= 10 ? 1 : 2)}s`;
	const mins = Math.floor(secs / 60);
	const remSec = Math.round(secs % 60);
	return remSec > 0 ? `${mins}m ${remSec}s` : `${mins}m`;
}

export function formatBytes(bytes: number | null | undefined): string {
	if (bytes === null || bytes === undefined || !Number.isFinite(bytes) || bytes < 0) return '0 B';
	if (bytes < 1024) return `${Math.round(bytes)} B`;
	if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
	if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
	return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export function formatTokens(n: number | null | undefined): string {
	if (!n || !Number.isFinite(n) || n <= 0) return '0';
	if (n < 1000) return String(Math.round(n));
	if (n < 1_000_000) return `${(n / 1000).toFixed(n >= 10_000 ? 0 : 1)}k`;
	return `${(n / 1_000_000).toFixed(2)}M`;
}

export function formatCostUsd(usd: number | null | undefined): string {
	if (usd === null || usd === undefined || !Number.isFinite(usd) || usd <= 0) return '$0.00';
	if (usd < 0.01) return `$${usd.toFixed(4)}`;
	if (usd < 1) return `$${usd.toFixed(3)}`;
	return `$${usd.toFixed(2)}`;
}

export function formatTraceTimestamp(ms: number): string {
	if (!ms || !Number.isFinite(ms)) return '';
	try {
		return new Date(ms).toLocaleTimeString([], {
			hour: '2-digit',
			minute: '2-digit',
			second: '2-digit'
		});
	} catch {
		return '';
	}
}

export function buildOtlpPresetMeta(preset: OtlpExportPreset): {
	label: string;
	defaultEndpoint: string;
	endpointPlaceholder: string;
	headersPlaceholder: string;
	hint: string;
} {
	switch (preset) {
		case 'langfuse':
			return {
				label: 'Langfuse',
				defaultEndpoint: 'https://cloud.langfuse.com/api/public/otel/v1/traces',
				endpointPlaceholder: 'https://cloud.langfuse.com/api/public/otel/v1/traces',
				headersPlaceholder: 'Authorization=Basic <base64(pk-lf-...:sk-lf-...)>',
				hint: 'OTLP/HTTP to Langfuse Cloud or self-hosted Langfuse (/api/public/otel/v1/traces).'
			};
		case 'jaeger':
			return {
				label: 'Jaeger',
				defaultEndpoint: 'http://127.0.0.1:4318/v1/traces',
				endpointPlaceholder: 'http://127.0.0.1:4318/v1/traces',
				headersPlaceholder: 'Optional headers (key=value, ...)',
				hint: 'Native OTLP/HTTP receiver built into Jaeger v1.35+ (port 4318).'
			};
		case 'custom':
			return {
				label: 'Custom OTLP',
				defaultEndpoint: '',
				endpointPlaceholder: 'https://otel-collector.example.com/v1/traces',
				headersPlaceholder: 'Authorization=Bearer <token>',
				hint: 'Forward OTLP/HTTP trace batches to any OpenTelemetry-compatible endpoint.'
			};
		default:
			return {
				label: 'Off',
				defaultEndpoint: '',
				endpointPlaceholder: 'https://…/v1/traces',
				headersPlaceholder: 'Authorization=…',
				hint: 'Traces stay local in Fjall with automatic <=7d roll-off.'
			};
	}
}
