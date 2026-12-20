/**
 * Verified CLI launch argument builder for coding harnesses (Ovis `agentLaunchMode.ts` parity).
 *
 * Maps Lattice Settings (`agentPermissions`, `agentModels`, `agentEfforts`) to exact CLI flags
 * for each supported harness without mutating any harness config files on disk.
 */

export interface AgentLaunchPrefs {
	agentPermissions?: Record<string, string>;
	agentModels?: Record<string, string>;
	agentEfforts?: Record<string, string>;
}

const VALID_TOKEN_RE = /^[A-Za-z0-9._:@/-]{1,120}$/;

function cleanToken(v: unknown): string {
	const s = String(v || '').trim();
	if (!s || !VALID_TOKEN_RE.test(s)) return '';
	return s;
}

export function buildAgentLaunchArgs(program: string, prefs: AgentLaunchPrefs = {}): string[] {
	const harness = String(program || '').trim().toLowerCase();
	if (!harness || harness === 'sh' || harness === 'bash' || harness === 'zsh') return [];

	const perm = String(prefs.agentPermissions?.[harness] || 'default').trim();
	const model = cleanToken(prefs.agentModels?.[harness]);
	const effort = cleanToken(prefs.agentEfforts?.[harness]);
	const args: string[] = [];

	switch (harness) {
		case 'claude': {
			if (perm && perm !== 'default') {
				args.push('--permission-mode', perm);
			}
			if (model) args.push('--model', model);
			if (effort) args.push('--effort', effort);
			break;
		}
		case 'codex': {
			if (perm === 'readOnly') {
				args.push('--sandbox', 'read-only', '--ask-for-approval', 'on-request');
			} else if (perm === 'auto') {
				args.push('--sandbox', 'workspace-write', '--ask-for-approval', 'on-request');
			} else if (perm === 'fullAccess') {
				args.push('--sandbox', 'danger-full-access', '--ask-for-approval', 'never');
			}
			if (model) args.push('--model', model);
			if (effort) args.push('-c', `model_reasoning_effort=${effort}`);
			break;
		}
		case 'opencode': {
			if (perm === 'auto') args.push('--auto');
			if (model) args.push('--model', model);
			break;
		}
		case 'grok': {
			if (perm === 'bypass') {
				args.push('--permission-mode', 'bypassPermissions');
			} else if (perm && perm !== 'default') {
				args.push('--permission-mode', perm);
			}
			if (model) args.push('--model', model);
			break;
		}
		case 'agy': {
			if (perm === 'auto') args.push('--dangerously-skip-permissions');
			if (model) args.push('--model', model);
			if (effort) args.push('--effort', effort);
			break;
		}
		case 'gemini': {
			if (perm === 'auto') args.push('--approval-mode', 'yolo');
			else if (perm && perm !== 'default') args.push('--approval-mode', perm);
			if (model) args.push('--model', model);
			break;
		}
		default:
			break;
	}

	return args;
}

const DISALLOWED_MCP_FLAGS = new Set(['--mcp-config', '--additional-mcp-config', 'mcp']);

/**
 * Validate agent CLI arguments before handing them to a shell/daemon (Ovis `launchArgsFault` parity).
 * Rejects control characters and MCP override flags.
 */
export function validateLaunchArgs(rawArgs: unknown): string[] {
	if (!Array.isArray(rawArgs)) return [];
	const out: string[] = [];
	for (const item of rawArgs.slice(0, 24)) {
		const s = String(item ?? '').trim();
		if (!s) continue;
		if (/[\x00-\x1f\x7f]/.test(s)) {
			throw new Error('Launch argument contains control characters');
		}
		const lower = s.toLowerCase();
		if (DISALLOWED_MCP_FLAGS.has(lower) || lower.startsWith('mcp_servers.')) {
			throw new Error(`Disallowed launch argument: ${s}`);
		}
		out.push(s);
	}
	return out;
}

export function shellQuoteArg(arg: string): string {
	if (/^[A-Za-z0-9._:=@/-]+$/.test(arg)) return arg;
	return `'${arg.replace(/'/g, "'\\''")}'`;
}
