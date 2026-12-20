/**
 * Up-to-date 2025-2026 published API model pricing table (USD per 1,000,000 tokens).
 * Used for accurate trace cost estimation whenever a harness reports token usage without cost_usd.
 * Order matters: most specific model patterns come first; generic family fallbacks come last.
 */

export interface ModelPricingSpec {
	label: string;
	match: RegExp;
	/** USD per 1M uncached input tokens */
	input: number;
	/** USD per 1M output tokens (includes reasoning/thinking tokens where billed as output) */
	output: number;
	/** USD per 1M cached input read tokens */
	cacheRead: number;
	/** USD per 1M cache creation/write tokens */
	cacheWrite: number;
}

export const MODEL_PRICING_SPECS: readonly ModelPricingSpec[] = [
	// Explicitly free / local / mock models
	{
		label: 'Free / Local model',
		match: /\bfree\b|big[-_ ]?pickle|muse[-_ ]?ember|subq[-_ ]?savant|ollama|local[-_ ]?llm|\bmock\b/i,
		input: 0,
		output: 0,
		cacheRead: 0,
		cacheWrite: 0
	},

	// --- Anthropic Claude (2026 5.x + 2025 4.x / 3.x families) ---
	{
		label: 'Claude Fable 5.2 / Mythos 5.2',
		match: /claude[-_ ]?(fable|mythos)[-_ ]?5\.2/i,
		input: 8.0,
		output: 40.0,
		cacheRead: 0.2,
		cacheWrite: 10.0
	},
	{
		label: 'Claude Fable 5.1',
		match: /claude[-_ ]?fable[-_ ]?5\.1/i,
		input: 10.0,
		output: 50.0,
		cacheRead: 0.25,
		cacheWrite: 12.5
	},
	{
		label: 'Claude Opus 5.5',
		match: /claude[-_ ]?opus[-_ ]?5/i,
		input: 4.0,
		output: 20.0,
		cacheRead: 0.2,
		cacheWrite: 5.0
	},
	{
		label: 'Claude Sonnet 5.5',
		match: /claude[-_ ]?sonnet[-_ ]?5/i,
		input: 2.0,
		output: 10.0,
		cacheRead: 0.1,
		cacheWrite: 2.5
	},
	{
		label: 'Claude Haiku 5.5',
		match: /claude[-_ ]?haiku[-_ ]?5/i,
		input: 0.1,
		output: 0.5,
		cacheRead: 0.01,
		cacheWrite: 0.125
	},
	{
		label: 'Claude Opus 4.5 / 4.6',
		match: /claude[-_ ]?opus[-_ ]?4\.[56]|claude[-_ ]?4\.[56][-_ ]?opus/i,
		input: 5.0,
		output: 25.0,
		cacheRead: 0.5,
		cacheWrite: 6.25
	},
	{
		label: 'Claude Opus 4 / 4.1',
		match: /claude[-_ ]?opus[-_ ]?4|opus[-_ ]?4/i,
		input: 15.0,
		output: 75.0,
		cacheRead: 1.5,
		cacheWrite: 18.75
	},
	{
		label: 'Claude Sonnet 4 / 4.5 / 4.6',
		match: /claude[-_ ]?sonnet[-_ ]?4|sonnet[-_ ]?4|claude[-_ ]?3\.[57][-_ ]?sonnet/i,
		input: 3.0,
		output: 15.0,
		cacheRead: 0.3,
		cacheWrite: 3.75
	},
	{
		label: 'Claude Haiku 4.5',
		match: /claude[-_ ]?haiku[-_ ]?4|haiku[-_ ]?4/i,
		input: 1.0,
		output: 5.0,
		cacheRead: 0.1,
		cacheWrite: 1.25
	},
	{
		label: 'Claude Haiku 3.5',
		match: /claude[-_ ]?3\.5[-_ ]?haiku|haiku/i,
		input: 0.8,
		output: 4.0,
		cacheRead: 0.08,
		cacheWrite: 1.0
	},

	// --- OpenAI GPT-6 / GPT-5 / Codex / o-series / GPT-4 families ---
	{
		label: 'GPT-6.2 / 6.3 Astra',
		match: /gpt[-_ ]?6\.[23][-_ ]?astra|astra[-_ ]?6\.[23]/i,
		input: 8.0,
		output: 40.0,
		cacheRead: 0.4,
		cacheWrite: 8.0
	},
	{
		label: 'GPT-6 Astra',
		match: /gpt[-_ ]?6[-_ ]?astra|\bastra\b/i,
		input: 10.0,
		output: 50.0,
		cacheRead: 1.0,
		cacheWrite: 10.0
	},
	{
		label: 'GPT-6.1 / 6.2 Sol',
		match: /gpt[-_ ]?6(?:\.[12])?[-_ ]?sol|\bsol\b/i,
		input: 2.0,
		output: 10.0,
		cacheRead: 0.1,
		cacheWrite: 2.0
	},
	{
		label: 'GPT-6.1 Terra',
		match: /gpt[-_ ]?6(?:\.1)?[-_ ]?terra|\bterra\b/i,
		input: 1.0,
		output: 5.0,
		cacheRead: 0.05,
		cacheWrite: 1.0
	},
	{
		label: 'GPT-6 Luna',
		match: /gpt[-_ ]?6[-_ ]?luna|\bluna\b/i,
		input: 0.1,
		output: 0.5,
		cacheRead: 0.01,
		cacheWrite: 0.1
	},
	{
		label: 'GPT-5.4 / 5.3 / 5.2 / 5 Codex',
		match: /gpt[-_ ]?5(?:\.[1-9])?(?:[-_ ]?codex)?|codex[-_ ]?mini/i,
		input: 1.75,
		output: 14.0,
		cacheRead: 0.175,
		cacheWrite: 1.75
	},
	{
		label: 'GPT-5 Mini / Nano',
		match: /gpt[-_ ]?5[-_ ]?(mini|nano)/i,
		input: 0.25,
		output: 2.0,
		cacheRead: 0.025,
		cacheWrite: 0.25
	},
	{
		label: 'OpenAI o3 / o3-pro',
		match: /\bo3([-_ ]?pro)?\b/i,
		input: 2.0,
		output: 8.0,
		cacheRead: 0.5,
		cacheWrite: 2.0
	},
	{
		label: 'OpenAI o4-mini / o3-mini',
		match: /\bo[34][-_ ]?mini\b/i,
		input: 1.1,
		output: 4.4,
		cacheRead: 0.275,
		cacheWrite: 1.1
	},
	{
		label: 'GPT-4.1',
		match: /gpt[-_ ]?4\.1(?![-_ ]?(mini|nano))/i,
		input: 2.0,
		output: 8.0,
		cacheRead: 0.5,
		cacheWrite: 2.0
	},
	{
		label: 'GPT-4.1 Mini',
		match: /gpt[-_ ]?4\.1[-_ ]?mini/i,
		input: 0.4,
		output: 1.6,
		cacheRead: 0.1,
		cacheWrite: 0.4
	},
	{
		label: 'GPT-4o',
		match: /gpt[-_ ]?4o(?![-_ ]?mini)/i,
		input: 2.5,
		output: 10.0,
		cacheRead: 1.25,
		cacheWrite: 2.5
	},
	{
		label: 'GPT-4o Mini',
		match: /gpt[-_ ]?4o[-_ ]?mini/i,
		input: 0.15,
		output: 0.6,
		cacheRead: 0.075,
		cacheWrite: 0.15
	},

	// --- Google Gemini (2026 4.x Neon/Carbon/Hydrogen + 3.x + 2.5 families) ---
	{
		label: 'Gemini 4 Carbon',
		match: /gemini[-_ ]?4[-_ ]?carbon|\bcarbon\b/i,
		input: 4.0,
		output: 20.0,
		cacheRead: 0.4,
		cacheWrite: 4.0
	},
	{
		label: 'Gemini 4 Neon',
		match: /gemini[-_ ]?4[-_ ]?neon|\bneon\b/i,
		input: 3.0,
		output: 15.0,
		cacheRead: 0.3,
		cacheWrite: 3.0
	},
	{
		label: 'Gemini 4 Hydrogen / Helium',
		match: /gemini[-_ ]?4[-_ ]?(hydrogen|helium)|\bhydrogen\b|\bhelium\b/i,
		input: 1.5,
		output: 7.5,
		cacheRead: 0.15,
		cacheWrite: 1.5
	},
	{
		label: 'Gemini 3.8 Flash',
		match: /gemini[-_ ]?3\.[58][-_ ]?flash(?![-_ ]?lite)/i,
		input: 0.75,
		output: 3.75,
		cacheRead: 0.075,
		cacheWrite: 0.75
	},
	{
		label: 'Gemini 3.5 Flash-Lite',
		match: /gemini[-_ ]?3\.5[-_ ]?flash[-_ ]?lite|flash[-_ ]?lite/i,
		input: 0.3,
		output: 2.5,
		cacheRead: 0.03,
		cacheWrite: 0.3
	},
	{
		label: 'Gemini 2.5 Pro',
		match: /gemini[-_ ]?2\.5[-_ ]?pro|gemini[-_ ]?3[-_ ]?pro/i,
		input: 1.25,
		output: 10.0,
		cacheRead: 0.3125,
		cacheWrite: 1.25
	},
	{
		label: 'Gemini 2.5 Flash',
		match: /gemini[-_ ]?2\.5[-_ ]?flash|gemini[-_ ]?2\.0[-_ ]?flash|flash/i,
		input: 0.3,
		output: 2.5,
		cacheRead: 0.075,
		cacheWrite: 0.3
	},

	// --- xAI Grok (2026 4.x + 3.x families) ---
	{
		label: 'Grok 4.6 / 4.7',
		match: /grok[-_ ]?4\.[67]/i,
		input: 2.0,
		output: 6.0,
		cacheRead: 0.5,
		cacheWrite: 2.0
	},
	{
		label: 'Grok 4.5',
		match: /grok[-_ ]?4\.5/i,
		input: 2.0,
		output: 6.0,
		cacheRead: 0.3,
		cacheWrite: 2.0
	},
	{
		label: 'Grok 4.3 / 4.20 / Code Fast',
		match: /grok[-_ ]?(4\.[23]|code)/i,
		input: 1.25,
		output: 2.5,
		cacheRead: 0.2,
		cacheWrite: 1.25
	},
	{
		label: 'Grok 3 / 4',
		match: /grok[-_ ]?[34]/i,
		input: 3.0,
		output: 15.0,
		cacheRead: 0.75,
		cacheWrite: 3.0
	},

	// --- Open-weight / Other coding models (DeepSeek, Qwen, Kimi, MiniMax) ---
	{
		label: 'DeepSeek R1',
		match: /deepseek[-_ ]?r1/i,
		input: 0.55,
		output: 2.19,
		cacheRead: 0.14,
		cacheWrite: 0.55
	},
	{
		label: 'DeepSeek V3',
		match: /deepseek[-_ ]?v3|deepseek/i,
		input: 0.27,
		output: 1.1,
		cacheRead: 0.07,
		cacheWrite: 0.27
	},
	{
		label: 'Qwen3 Coder',
		match: /qwen3?[-_ ]?coder|qwen/i,
		input: 0.3,
		output: 1.2,
		cacheRead: 0.06,
		cacheWrite: 0.3
	},
	{
		label: 'Kimi K2',
		match: /kimi[-_ ]?k2|moonshot/i,
		input: 0.6,
		output: 2.5,
		cacheRead: 0.15,
		cacheWrite: 0.6
	},

	// --- Harness-level fallbacks when only harness name is known ---
	{
		label: 'Claude (default)',
		match: /claude|anthropic/i,
		input: 3.0,
		output: 15.0,
		cacheRead: 0.3,
		cacheWrite: 3.75
	},
	{
		label: 'Codex / OpenAI (default)',
		match: /codex|openai|gpt/i,
		input: 1.75,
		output: 14.0,
		cacheRead: 0.175,
		cacheWrite: 1.75
	},
	{
		label: 'AGY / Gemini (default)',
		match: /agy|antigravity|gemini/i,
		input: 3.0,
		output: 15.0,
		cacheRead: 0.3,
		cacheWrite: 3.0
	},
	{
		label: 'Grok (default)',
		match: /grok|xai/i,
		input: 2.0,
		output: 6.0,
		cacheRead: 0.3,
		cacheWrite: 2.0
	}
];

const GENERIC_FALLBACK_PRICING: ModelPricingSpec = {
	label: 'Standard LLM rate',
	match: /.*/,
	input: 2.0,
	output: 10.0,
	cacheRead: 0.2,
	cacheWrite: 2.0
};

export function matchModelPricing(modelOrHarness: string): ModelPricingSpec {
	const raw = String(modelOrHarness || '').trim();
	if (!raw) return GENERIC_FALLBACK_PRICING;
	return MODEL_PRICING_SPECS.find((s) => s.match.test(raw)) ?? GENERIC_FALLBACK_PRICING;
}

export function calculateTokenCostUsd(params: {
	modelOrHarness: string;
	inputTokens: number;
	outputTokens: number;
	cacheReadTokens?: number;
	cacheWriteTokens?: number;
}): { costUsd: number; pricing: ModelPricingSpec } {
	const pricing = matchModelPricing(params.modelOrHarness);
	const rawInp = Math.max(0, Number(params.inputTokens) || 0);
	const out = Math.max(0, Number(params.outputTokens) || 0);
	const cr = Math.max(0, Number(params.cacheReadTokens) || 0);
	const cw = Math.max(0, Number(params.cacheWriteTokens) || 0);
	// OpenAI/Codex & Grok report total input tokens inclusive of cached read tokens;
	// Anthropic/Claude, OpenCode SDK, and AGY transcripts report uncached input tokens separately.
	const inclusiveCache = /\b(gpt|o[134]|codex|astra|sol|terra|luna|grok|xai)\b/i.test(
		String(params.modelOrHarness || '')
	);
	const uncachedInp = inclusiveCache ? Math.max(0, rawInp - cr) : rawInp;
	const costUsd =
		(uncachedInp / 1_000_000) * pricing.input +
		(out / 1_000_000) * pricing.output +
		(cr / 1_000_000) * pricing.cacheRead +
		(cw / 1_000_000) * pricing.cacheWrite;
	return { costUsd, pricing };
}
