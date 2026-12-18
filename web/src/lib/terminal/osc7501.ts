/**
 * OSC 7501 Program Status Protocol parser (Rex / Superlogical open standard).
 *
 * Format: `ESC ] 7501 ; key=value:key=value ... (BEL | ST)`
 * Example: `state=blocked:kind=permission:app=codex:progress=45:msg=<base64>`
 */

export type Osc7501State = 'idle' | 'working' | 'blocked' | 'done' | 'error' | 'clear';

export interface Osc7501Status {
	state: Osc7501State;
	kind?: string;
	app?: string;
	progress?: number;
	message?: string;
}

const VALID_STATES = new Set<Osc7501State>(['idle', 'working', 'blocked', 'done', 'error', 'clear']);

const APP_TO_PROGRAM: Record<string, string> = {
	'claude-code': 'claude',
	claude: 'claude',
	codex: 'codex',
	'openai-codex': 'codex',
	opencode: 'opencode',
	'grok-build': 'grok',
	grok: 'grok',
	antigravity: 'agy',
	agy: 'agy',
	'gemini-cli': 'gemini',
	gemini: 'gemini'
};

function decodeBase64Utf8(b64: string): string {
	try {
		if (typeof Buffer !== 'undefined') {
			return Buffer.from(b64, 'base64').toString('utf8');
		}
		const binary = atob(b64);
		const bytes = Uint8Array.from(binary, (c) => c.charCodeAt(0));
		return new TextDecoder().decode(bytes);
	} catch {
		return '';
	}
}

export function normalizeReportedApp(app?: string): string | null {
	if (!app) return null;
	const key = app.trim().toLowerCase();
	return APP_TO_PROGRAM[key] ?? null;
}

export function parseOsc7501Payload(payload: string): Osc7501Status | null {
	const raw = String(payload || '').trim();
	if (!raw) return null;

	const fields = new Map<string, string>();
	for (const part of raw.split(':')) {
		const eq = part.indexOf('=');
		if (eq <= 0) continue;
		const key = part.slice(0, eq).trim().toLowerCase();
		const val = part.slice(eq + 1).trim();
		if (key) fields.set(key, val);
	}

	const rawState = (fields.get('state') || '').toLowerCase() as Osc7501State;
	if (!VALID_STATES.has(rawState)) return null;

	const out: Osc7501Status = { state: rawState };
	if (fields.has('kind')) out.kind = fields.get('kind');
	if (fields.has('app')) out.app = fields.get('app');
	if (fields.has('progress')) {
		const num = Number(fields.get('progress'));
		if (Number.isFinite(num)) out.progress = Math.max(0, Math.min(100, Math.round(num)));
	}
	if (fields.has('msg')) {
		const decoded = decodeBase64Utf8(fields.get('msg') || '');
		if (decoded) out.message = decoded;
	}
	return out;
}

/** Extract all OSC 7501 payloads from a raw PTY UTF-8 output chunk. */
export function extractOsc7501FromChunk(chunk: string): Osc7501Status[] {
	if (!chunk || !chunk.includes('\x1b]7501;')) return [];
	const results: Osc7501Status[] = [];
	const re = /\x1b\]7501;([^\x07\x1b]*)(?:\x07|\x1b\\)/g;
	let match: RegExpExecArray | null;
	while ((match = re.exec(chunk)) !== null) {
		const parsed = parseOsc7501Payload(match[1]);
		if (parsed) results.push(parsed);
	}
	return results;
}
