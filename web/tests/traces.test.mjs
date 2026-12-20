import assert from 'node:assert/strict';
import test from 'node:test';
import {
	MAX_TRACE_RETENTION_DAYS,
	buildLatencyScatter,
	buildOtlpPresetMeta,
	buildOutlierBuckets,
	buildWaterfallTicks,
	clampRetentionDays,
	computeFacetCounts,
	extractSpanDiagnostics,
	formatBytes,
	formatCostUsd,
	formatLatency,
	formatRelativeAge,
	formatTokens,
	groupTraces,
	isBottleneckSpan,
	matchModelPricing,
	parseTraceSearchQuery,
	resolveSpanCost,
	spanKindAccent,
	spanMatchesParsedQuery,
	TRACE_DEFAULT_POLL_MS,
	TRACE_LIVE_POLL_MS,
	resolvePaneSeatQuery,
	spanMatchesSeatAliases,
	stripHostScopePrefix
} from '../src/lib/traces.ts';

test('groupTraces groups spans by trace_id, builds parent/child waterfall hierarchy, handles orphans and cycles safely', () => {
	const spans = [
		{
			span_id: 'sp_root',
			trace_id: 'tr_alpha',
			parent_span_id: null,
			seat_id: 'mv48v:w1:t1:p1',
			harness: 'claude',
			kind: 'turn',
			name: 'agent.turn',
			status: 'ok',
			latency_ms: 1000,
			input_tokens: 1200,
			output_tokens: 300,
			cost_usd: 0.004,
			attributes: { model: 'claude-sonnet-4' },
			started_at: '2026-12-19T20:00:00.000Z',
			ended_at: '2026-12-19T20:00:01.000Z'
		},
		{
			span_id: 'sp_child_tool',
			trace_id: 'tr_alpha',
			parent_span_id: 'sp_root',
			seat_id: 'mv48v:w1:t1:p1',
			harness: 'claude',
			kind: 'tool',
			name: 'tool.bash',
			status: 'error',
			latency_ms: 250,
			input_tokens: 0,
			output_tokens: 0,
			cost_usd: 0,
			attributes: { cmd: 'npm test', exit_code: 1 },
			started_at: '2026-12-19T20:00:00.250Z',
			ended_at: '2026-12-19T20:00:00.500Z'
		},
		{
			span_id: 'sp_grandchild',
			trace_id: 'tr_alpha',
			parent_span_id: 'sp_child_tool',
			seat_id: 'mv48v:w1:t1:p1',
			harness: 'claude',
			kind: 'step',
			name: 'step.retry',
			status: 'ok',
			latency_ms: 100,
			started_at: '2026-12-19T20:00:00.400Z',
			ended_at: '2026-12-19T20:00:00.500Z'
		},
		// Newer trace with cycle protection
		{
			span_id: 'sp_cyc_a',
			trace_id: 'tr_beta',
			parent_span_id: 'sp_cyc_b',
			harness: 'codex',
			kind: 'llm',
			name: 'llm.complete',
			status: 'ok',
			latency_ms: 400,
			input_tokens: 500,
			output_tokens: 120,
			cost_usd: 0.002,
			started_at: '2026-12-19T20:05:00.000Z',
			ended_at: '2026-12-19T20:05:00.400Z'
		},
		{
			span_id: 'sp_cyc_b',
			trace_id: 'tr_beta',
			parent_span_id: 'sp_cyc_a',
			harness: 'codex',
			kind: 'tool',
			name: 'tool.read',
			status: 'ok',
			latency_ms: 50,
			started_at: '2026-12-19T20:05:00.100Z',
			ended_at: '2026-12-19T20:05:00.150Z'
		}
	];

	const groups = groupTraces(spans);
	assert.equal(groups.length, 2);
	// Newest trace first (`tr_beta` started 5 minutes after `tr_alpha`)
	assert.equal(groups[0].traceId, 'tr_beta');
	assert.equal(groups[0].rows.length, 2, 'cycle spans must both be included without infinite recursion');

	const alpha = groups[1];
	assert.equal(alpha.traceId, 'tr_alpha');
	assert.equal(alpha.status, 'error', 'any error child elevates trace status to error');
	assert.equal(alpha.errorCount, 1);
	assert.equal(alpha.spanCount, 3);
	assert.equal(alpha.inputTokens, 1200);
	assert.equal(alpha.outputTokens, 300);
	assert.equal(alpha.totalLatencyMs, 1000);
	assert.deepEqual(
		alpha.rows.map((r) => [r.span.span_id, r.depth]),
		[
			['sp_root', 0],
			['sp_child_tool', 1],
			['sp_grandchild', 2]
		]
	);
	assert.equal(Math.round(alpha.rows[0].offsetPct), 0);
	assert.equal(Math.round(alpha.rows[0].widthPct), 100);
	assert.equal(Math.round(alpha.rows[1].offsetPct), 25);
	assert.equal(Math.round(alpha.rows[1].widthPct), 25);
});

test('retention clamp enforces hard <=7d limit and formatting/preset helpers work cleanly', () => {
	assert.equal(MAX_TRACE_RETENTION_DAYS, 7);
	assert.equal(clampRetentionDays(30), 7);
	assert.equal(clampRetentionDays(0), 1);
	assert.equal(clampRetentionDays(3), 3);

	assert.equal(formatLatency(142), '142ms');
	assert.equal(formatLatency(1850), '1.85s');
	assert.equal(formatBytes(2048), '2.0 KB');
	assert.equal(formatTokens(1250), '1.3k');
	assert.equal(formatCostUsd(0.0042), '$0.0042');

	const lf = buildOtlpPresetMeta('langfuse');
	assert.match(lf.defaultEndpoint, /langfuse\.com/);
	const jg = buildOtlpPresetMeta('jaeger');
	assert.match(jg.defaultEndpoint, /4318\/v1\/traces/);
});

test('waterfall ticks, latency scatter, span diagnostics, and kind accents work cleanly', () => {
	const ticks = buildWaterfallTicks(1000);
	assert.equal(ticks.length, 5);
	assert.equal(ticks[0].label, '0ms');
	assert.equal(ticks[2].label, '500ms');
	assert.equal(ticks[4].label, '1.00s');

	const diag = extractSpanDiagnostics({
		span_id: 'sp_err',
		trace_id: 'tr_1',
		parent_span_id: null,
		kind: 'tool',
		name: 'tool.bash',
		status: 'error',
		attributes: {
			command: 'npm test',
			stdout: '1 failed',
			stderr: 'AssertionError: expected 200',
			exit_code: 1,
			cached: false
		}
	});
	assert.equal(diag.errorMessage, 'AssertionError: expected 200');
	assert.equal(diag.inputs.length, 1);
	assert.equal(diag.inputs[0].label, 'command');
	assert.equal(diag.outputs.length, 1);
	assert.equal(diag.outputs[0].label, 'stdout');
	assert.equal(diag.flatAttributes.find((a) => a.key === 'exit_code')?.typeTag, 'num');
	assert.equal(diag.flatAttributes.find((a) => a.key === 'cached')?.typeTag, 'bool');
	assert.equal(diag.flatAttributes.find((a) => a.key === 'command')?.typeTag, 'str');

	const groups = groupTraces([
		{
			span_id: 's1',
			trace_id: 't1',
			parent_span_id: null,
			kind: 'turn',
			name: 'turn.1',
			status: 'ok',
			latency_ms: 120,
			started_at: '2026-12-19T20:00:00Z'
		},
		{
			span_id: 's2',
			trace_id: 't2',
			parent_span_id: null,
			kind: 'tool',
			name: 'tool.fail',
			status: 'error',
			latency_ms: 2400,
			started_at: '2026-12-19T20:01:00Z'
		}
	]);
	const scatter = buildLatencyScatter(groups);
	assert.equal(scatter.points.length, 2);
	assert.equal(scatter.maxLatencyMs, 2400);
	assert.equal(formatRelativeAge(Date.now() - 90_000, Date.now()), '1m ago');
	assert.match(spanKindAccent('tool', 'error').barClass, /status-err/);
	assert.match(spanKindAccent('turn', 'running').badgeClass, /status-warn/);
	assert.match(spanKindAccent('llm', 'ok').barClass, /ink/);

	// Completed PreInvocation parent with ok PostInvocation child should not remain stuck in "running"
	const completedPrePost = groupTraces([
		{
			span_id: 'pre-1',
			trace_id: 'tr-prepost',
			parent_span_id: null,
			kind: 'turn',
			name: 'agy.PreInvocation',
			status: 'running',
			latency_ms: null,
			started_at: '2026-12-19T21:15:42Z'
		},
		{
			span_id: 'post-1',
			trace_id: 'tr-prepost',
			parent_span_id: 'pre-1',
			kind: 'turn',
			name: 'agy.PostInvocation',
			status: 'ok',
			latency_ms: 16408,
			prompt: 'hello world',
			output: 'done!',
			started_at: '2026-12-19T21:15:59Z'
		}
	]);
	assert.equal(completedPrePost[0].status, 'ok');
	assert.equal(completedPrePost[0].rows[0].span.status, 'ok');
	const postDiag = extractSpanDiagnostics(completedPrePost[0].rows[1].span);
	assert.equal(postDiag.inputs[0]?.value, 'hello world');
	assert.equal(postDiag.outputs[0]?.value, 'done!');

	// Duplicate orphan grok.Stop in same trace does not double-count cost or tokens
	const dedupedGrok = groupTraces([
		{
			span_id: 'g-turn',
			trace_id: 'tr-grok-dup',
			parent_span_id: null,
			kind: 'turn',
			name: 'grok.UserPromptSubmit',
			status: 'ok',
			latency_ms: 11156,
			started_at: '2026-12-19T21:58:47Z'
		},
		{
			span_id: 'g-stop-1',
			trace_id: 'tr-grok-dup',
			parent_span_id: 'g-turn',
			kind: 'session',
			name: 'grok.Stop',
			status: 'ok',
			latency_ms: 11156,
			input_tokens: 75218,
			output_tokens: 72,
			cost_usd: 0.092884,
			started_at: '2026-12-19T21:58:58Z'
		},
		{
			span_id: 'g-stop-dup',
			trace_id: 'tr-grok-dup',
			parent_span_id: null,
			kind: 'session',
			name: 'grok.Stop',
			status: 'ok',
			latency_ms: null,
			input_tokens: 75218,
			output_tokens: 72,
			cost_usd: 0.092884,
			started_at: '2026-12-19T21:58:58Z'
		}
	]);
	assert.equal(dedupedGrok[0].spanCount, 2);
	assert.equal(Number(dedupedGrok[0].costUsd.toFixed(6)), 0.092884);

	// Multi-machine grouping, machine facet counts, and machine: search filter
	const multiSpans = [
		{
			span_id: 's-loc',
			trace_id: 'tr-same',
			parent_span_id: null,
			kind: 'turn',
			name: 'codex.turn',
			status: 'ok',
			latency_ms: 400,
			machine_id: 'local',
			machine_label: 'This computer',
			started_at: '2026-12-19T22:00:00Z'
		},
		{
			span_id: 's-rem',
			trace_id: 'tr-same',
			parent_span_id: null,
			kind: 'turn',
			name: 'agy.PostInvocation',
			status: 'ok',
			latency_ms: 600,
			machine_id: 'tc2',
			machine_label: 'laptop-agent',
			started_at: '2026-12-19T22:01:00Z'
		}
	];
	const multiGroups = groupTraces(multiSpans);
	assert.equal(multiGroups.length, 2, 'same trace_id on different machines stays distinct');
	const multiFacets = computeFacetCounts(multiSpans, ['This computer', 'laptop-agent', 'idle-box']);
	assert.equal(multiFacets.machine.length, 3);
	assert.equal(multiFacets.machine.find((m) => m.value === 'idle-box')?.count, 0);
	const mq = parseTraceSearchQuery('machine:laptop');
	assert.equal(spanMatchesParsedQuery(multiSpans[0], mq), false);
	assert.equal(spanMatchesParsedQuery(multiSpans[1], mq), true);
});

test('Langfuse structured query parser, facet counts, outlier buckets, and bottleneck emphasis', () => {
	const parsed = parseTraceSearchQuery('status:error -harness:agy latency:>500 verify_port');
	assert.deepEqual(parsed.status, ['error']);
	assert.deepEqual(parsed.excludeHarness, ['agy']);
	assert.equal(parsed.minLatencyMs, 500);
	assert.deepEqual(parsed.terms, ['verify_port']);

	const matchSpan = {
		span_id: 's1',
		trace_id: 't1',
		parent_span_id: null,
		harness: 'claude',
		kind: 'tool',
		name: 'tool.verify_port',
		status: 'error',
		latency_ms: 820,
		started_at: '2026-12-19T20:00:00Z'
	};
	const excludedSpan = {
		...matchSpan,
		span_id: 's2',
		harness: 'agy'
	};
	assert.equal(spanMatchesParsedQuery(matchSpan, parsed), true);
	assert.equal(spanMatchesParsedQuery(excludedSpan, parsed), false);

	const facets = computeFacetCounts([matchSpan, excludedSpan]);
	assert.equal(facets.status[0].value, 'error');
	assert.equal(facets.status[0].count, 2);
	assert.equal(facets.harness.length, 2);

	const groups = groupTraces([matchSpan, excludedSpan]);
	const outlier = buildOutlierBuckets(groups, 'errors', 16);
	assert.equal(outlier.buckets.length, 16);
	assert.equal(outlier.maxValue >= 2, true);

	assert.equal(isBottleneckSpan(800, 1000), true);
	assert.equal(isBottleneckSpan(200, 1000), false);
});

test('seat alias matching, model cost estimation, and Pre/Post invocation pairing', () => {
	// pane-x3m matches mv48v:wvrg:tq8z:px3m AND pane-x3m AND px3m
	assert.equal(
		spanMatchesSeatAliases(
			{ span_id: 's1', trace_id: 't1', parent_span_id: null, seat_id: 'pane-x3m', kind: 'turn', name: 'agy.turn', status: 'ok' },
			['mv48v:wvrg:tq8z:px3m']
		),
		true
	);
	assert.equal(
		spanMatchesSeatAliases(
			{ span_id: 's1', trace_id: 't1', parent_span_id: null, seat_id: 'pane-9vv', kind: 'turn', name: 'agy.turn', status: 'ok' },
			['mv48v:wvrg:tq8z:px3m']
		),
		false
	);
	// Remote host-prefixed and hyphenated pane seats
	assert.equal(
		spanMatchesSeatAliases(
			{ span_id: 's1', trace_id: 't1', parent_span_id: null, seat_id: 'pane-fix-par', kind: 'turn', name: 'agy.turn', status: 'ok' },
			['laptop-agent/pane-fix-par']
		),
		true
	);
	assert.equal(
		spanMatchesSeatAliases(
			{ span_id: 's1', trace_id: 't1', parent_span_id: null, seat_id: 'pane-x3m', kind: 'turn', name: 'agy.turn', status: 'ok' },
			['laptop-agent/pane-x3m']
		),
		true
	);
	assert.equal(stripHostScopePrefix('laptop-agent/pane-x3m'), 'pane-x3m');
	assert.equal(resolvePaneSeatQuery(['laptop-agent/pane-x3m', 'mv48v:wvrg:tq8z:px3m']), 'pane-x3m');
	assert.equal(TRACE_DEFAULT_POLL_MS, 5_000);
	assert.equal(TRACE_LIVE_POLL_MS, 1_000);

	// Cost estimation when backend reports cost_usd: null but tokens + model exist
	const est = resolveSpanCost({
		span_id: 's2',
		trace_id: 't2',
		parent_span_id: null,
		harness: 'agy',
		kind: 'llm',
		name: 'agy.turn',
		status: 'ok',
		input_tokens: 2284,
		output_tokens: 562,
		cost_usd: null,
		attributes: { model: 'gemini-4-neon-high', cache_read_tokens: 24658 }
	});
	assert.equal(est.estimated, true);
	assert.ok(est.costUsd > 0.01 && est.costUsd < 0.03, `expected realistic USD estimate, got ${est.costUsd}`);

	// Pairing raw PreInvocation + PostInvocation spans on same seat into unified Turn with elapsed latency
	const paired = groupTraces([
		{
			span_id: 'pre1',
			trace_id: 'tr_pre',
			parent_span_id: null,
			seat_id: 'pane-x3m',
			harness: 'agy',
			kind: 'turn',
			name: 'agy.PreInvocation',
			status: 'ok',
			latency_ms: null,
			started_at: '2026-12-19T21:00:37Z',
			ended_at: '2026-12-19T21:00:37Z',
			attributes: { cwd: '/home/jacksonjray', event: 'PreInvocation' }
		},
		{
			span_id: 'post1',
			trace_id: 'tr_post',
			parent_span_id: null,
			seat_id: 'pane-x3m',
			harness: 'agy',
			kind: 'turn',
			name: 'agy.PostInvocation',
			status: 'ok',
			latency_ms: null,
			started_at: '2026-12-19T21:00:45Z',
			ended_at: '2026-12-19T21:00:45Z',
			attributes: { cwd: '/home/jacksonjray', event: 'PostInvocation' }
		}
	]);
	assert.equal(paired.length, 1);
	assert.equal(paired[0].rootName, 'agy.turn');
	assert.equal(paired[0].totalLatencyMs, 8000);
	assert.equal(paired[0].spanCount, 3);

	// Up-to-date 2025-2026 model pricing table checks
	assert.equal(matchModelPricing('gemini-4-neon-high').input, 3.0);
	assert.equal(matchModelPricing('gemini-4-carbon').output, 20.0);
	assert.equal(matchModelPricing('claude-opus-5.5').input, 4.0);
	assert.equal(matchModelPricing('claude-sonnet-4.6').output, 15.0);
	assert.equal(matchModelPricing('gpt-6.3-astra').input, 8.0);
	assert.equal(matchModelPricing('gpt-5.3-codex').output, 14.0);
	assert.equal(matchModelPricing('grok-4.7').output, 6.0);
	assert.equal(matchModelPricing('muse-ember-1.1-free').input, 0);
	assert.equal(matchModelPricing('muse-ember-1.1-free').output, 0);
});
