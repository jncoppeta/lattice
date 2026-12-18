import type { StreamEntry } from '$lib/types';

export interface ActiveShellTurn {
	responseEntryId: string;
	command: string;
	baselineLines: string[];
	lastLines: string[];
	overflowLines: string[];
	startedAt: number;
	sawCommandEcho: boolean;
}

const BARE_PROMPT_RE =
	/^(?:(?:[\w.-]+@[\w.-]+:[^\n$#%]*|[~/][^\n$#%]*|bash-[\d.]+|sh-[\d.]+)\s*)?[$#%]$/;

const DOLLAR_CMD_PROMPT_RE =
	/^(?:(?:[\w.-]+@[\w.-]+:[^\n$]*|[~/][^\n$]*|bash-[\d.]+|sh-[\d.]+)\s*)?\$\s+(.+)$/;

const HASH_CMD_PROMPT_RE =
	/^(?:(?:[\w.-]+@[\w.-]+:[^\n#]*|[~/][^\n#]*|bash-[\d.]+|sh-[\d.]+)\s*)?#\s+(.+)$/;

const PERCENT_CMD_PROMPT_RE =
	/^(?:(?:[\w.-]+@[\w.-]+:[^\n%]*|[~/][^\n%]*)\s*)?%\s+(.+)$/;

export function isShellProgram(program: string | undefined): boolean {
	const name = (program || 'sh').trim().toLowerCase();
	return name === 'sh' || name === 'bash' || name === 'zsh' || name === 'dash' || name === 'ash' || name === 'fish';
}

export function trimScreenLines(lines: string[]): string[] {
	const out = lines.map((line) => line.replace(/\s+$/, ''));
	while (out.length > 0 && out[out.length - 1] === '') {
		out.pop();
	}
	return out;
}

export function isBarePrompt(line: string): boolean {
	return BARE_PROMPT_RE.test(line.trim());
}

export function matchPromptCommand(line: string, allowHash = false): string | null {
	const trimmed = line.trimEnd();
	const mDollar = trimmed.match(DOLLAR_CMD_PROMPT_RE);
	if (mDollar) return mDollar[1].trim();
	const mPct = trimmed.match(PERCENT_CMD_PROMPT_RE);
	if (mPct) return mPct[1].trim();
	if (allowHash) {
		const mHash = trimmed.match(HASH_CMD_PROMPT_RE);
		if (mHash) return mHash[1].trim();
	}
	return null;
}

/**
 * Parse an initial shell screen snapshot into clean alternating user / response entries.
 * Bare empty prompt lines (`$`) are omitted so the chat pane has minimal visual noise.
 */
export function hydrateShellEntries(seatId: string, rawLines: string[]): StreamEntry[] {
	const lines = trimScreenLines(rawLines);
	if (lines.length === 0) return [];

	const allowHash = lines.some((l) => l.trim() === '#' || /#\s*$/.test(l.trim()) && !l.trim().startsWith('# '));
	const entries: StreamEntry[] = [];
	let pendingOutput: string[] = [];
	let currentCommand: string | null = null;
	let idx = 0;

	const flushOutput = () => {
		while (pendingOutput.length > 0 && pendingOutput[0] === '') pendingOutput.shift();
		while (pendingOutput.length > 0 && pendingOutput[pendingOutput.length - 1] === '') {
			pendingOutput.pop();
		}
		if (pendingOutput.length > 0) {
			entries.push({
				id: `${seatId}-hist-resp-${idx++}`,
				type: 'terminal',
				timestamp: '',
				command: currentCommand ?? undefined,
				content: pendingOutput.join('\n')
			});
		}
		pendingOutput = [];
	};

	for (const line of lines) {
		if (isBarePrompt(line)) {
			continue;
		}
		const cmd = matchPromptCommand(line, allowHash);
		if (cmd !== null) {
			flushOutput();
			currentCommand = cmd;
			entries.push({
				id: `${seatId}-hist-user-${idx++}`,
				type: 'user',
				timestamp: '',
				content: cmd
			});
		} else {
			pendingOutput.push(line);
		}
	}
	flushOutput();

	return entries;
}

/**
 * Find the length of the longest suffix of `prev` that equals a prefix of `next`.
 */
export function longestSuffixPrefixOverlap(prev: string[], next: string[]): number {
	const maxLen = Math.min(prev.length, next.length);
	for (let len = maxLen; len >= 1; len--) {
		let ok = true;
		const startPrev = prev.length - len;
		for (let i = 0; i < len; i++) {
			if (prev[startPrev + i] !== next[i]) {
				ok = false;
				break;
			}
		}
		if (ok) return len;
	}
	return 0;
}

/**
 * Strip the shell's echoed command (including wrapped continuation lines) from the front
 * of a turn's raw delta lines, and strip any trailing bare shell prompt.
 */
export function cleanTurnDelta(
	deltaLines: string[],
	command: string
): { content: string; sawCommandEcho: boolean; promptReturned: boolean } {
	const lines = deltaLines.slice();
	while (lines.length > 0 && lines[lines.length - 1] === '') {
		lines.pop();
	}

	let sawCommandEcho = false;
	const trimmedCmd = command.trim();

	if (lines.length > 0 && trimmedCmd) {
		const first = lines[0].trim();
		const matched = matchPromptCommand(lines[0], true);
		if (matched !== null && (trimmedCmd === matched || trimmedCmd.startsWith(matched))) {
			sawCommandEcho = true;
			let consumed = matched;
			lines.shift();
			// Handle commands long enough to wrap across multiple terminal columns
			while (lines.length > 0 && consumed.length < trimmedCmd.length) {
				const nextPiece = lines[0].trim();
				if (nextPiece && trimmedCmd.slice(consumed.length).trimStart().startsWith(nextPiece)) {
					consumed += nextPiece;
					lines.shift();
				} else {
					break;
				}
			}
		} else if (first === trimmedCmd || (first.endsWith(trimmedCmd) && /[$#%]\s+/.test(first))) {
			sawCommandEcho = true;
			lines.shift();
		}
	}

	let promptReturned = false;
	while (lines.length > 0 && isBarePrompt(lines[lines.length - 1])) {
		lines.pop();
		promptReturned = true;
	}

	while (lines.length > 0 && lines[0] === '') lines.shift();
	while (lines.length > 0 && lines[lines.length - 1] === '') lines.pop();

	return {
		content: lines.join('\n'),
		sawCommandEcho,
		promptReturned
	};
}

/**
 * Compute updated turn output from the current screen lines.
 * Supports:
 *   1. Growth below baseline without scrolling
 *   2. Viewport scrolling while part of baseline is still visible
 *   3. Large outputs (>30 lines) that scroll the entire baseline off-screen
 */
export function updateShellTurn(
	turn: ActiveShellTurn,
	rawNextLines: string[]
): { content: string; done: boolean; changed: boolean } {
	const nextLines = trimScreenLines(rawNextLines);
	const sameAsBaseline =
		nextLines.length === turn.baselineLines.length &&
		nextLines.every((line, i) => line === turn.baselineLines[i]);

	if (sameAsBaseline && turn.overflowLines.length === 0) {
		return { content: '', done: false, changed: false };
	}

	let rawDelta: string[];

	if (turn.overflowLines.length === 0) {
		// Anchor on all lines strictly before the old prompt line (which gets mutated to `$ <cmd>`)
		const anchor =
			turn.baselineLines.length > 0 && isBarePrompt(turn.baselineLines[turn.baselineLines.length - 1])
				? turn.baselineLines.slice(0, -1)
				: turn.baselineLines;

		if (anchor.length === 0) {
			rawDelta = nextLines;
		} else {
			const overlap = longestSuffixPrefixOverlap(anchor, nextLines);
			if (overlap > 0) {
				rawDelta = nextLines.slice(overlap);
			} else {
				// Baseline completely scrolled off screen — transition to incremental tail tracking
				const prevAnchor = turn.lastLines.length > 1 ? turn.lastLines.slice(0, -1) : turn.lastLines;
				const incOverlap = longestSuffixPrefixOverlap(prevAnchor, nextLines);
				if (incOverlap > 0) {
					const prevDelta = computeAnchorDelta(anchor, turn.lastLines);
					const startInLast = prevAnchor.length - incOverlap;
					const startInDelta = startInLast - (turn.lastLines.length - prevDelta.length);
					turn.overflowLines = prevDelta.slice(0, Math.max(0, startInDelta));
					rawDelta = [...turn.overflowLines, ...nextLines];
				} else {
					rawDelta = nextLines;
				}
			}
		}
	} else {
		const prevAnchor = turn.lastLines.length > 1 ? turn.lastLines.slice(0, -1) : turn.lastLines;
		const incOverlap = longestSuffixPrefixOverlap(prevAnchor, nextLines);
		if (incOverlap > 0) {
			const startInLast = prevAnchor.length - incOverlap;
			if (startInLast > 0) {
				turn.overflowLines = [...turn.overflowLines, ...turn.lastLines.slice(0, startInLast)];
			}
			rawDelta = [...turn.overflowLines, ...nextLines];
		} else {
			rawDelta = [...turn.overflowLines, ...nextLines];
		}
	}

	turn.lastLines = nextLines;

	const cleaned = cleanTurnDelta(rawDelta, turn.command);
	if (cleaned.sawCommandEcho) {
		turn.sawCommandEcho = true;
	}

	const done = cleaned.promptReturned && (turn.sawCommandEcho || cleaned.content.length > 0);
	return {
		content: cleaned.content,
		done,
		changed: true
	};
}

function computeAnchorDelta(anchor: string[], lines: string[]): string[] {
	if (anchor.length === 0) return lines;
	const overlap = longestSuffixPrefixOverlap(anchor, lines);
	return overlap > 0 ? lines.slice(overlap) : lines;
}
