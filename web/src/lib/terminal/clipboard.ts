/**
 * Terminal clipboard, bracketed-paste safety, OSC 52 decoding, and attachment upload utilities.
 * Modeled after Ovis's terminalInput/clipboard.ts and terminalTyping.ts.
 */

const PASTE_START = '\x1b[200~';
const PASTE_END = '\x1b[201~';
// eslint-disable-next-line no-control-regex
const CONTROL_CHAR_RE = /[\x00-\x1f\x7f]/;

/**
 * Remove any embedded bracketed-paste start/end escape markers, including nested
 * sequences (e.g. `\x1b[20\x1b[201~0~`) that could re-form a marker after one pass.
 */
export function stripPasteMarkers(text: string): string {
	let current = text;
	for (;;) {
		const next = current.replaceAll(PASTE_START, '').replaceAll(PASTE_END, '');
		if (next === current) return current;
		current = next;
	}
}

/**
 * Prepare text for PTY delivery: normalize line breaks to CR, strip paste-escape
 * injection markers, and wrap in DEC mode 2004 bracketed paste when active.
 */
export function prepareTerminalPaste(text: string, bracketedPasteMode: boolean): string {
	const normalized = stripPasteMarkers(text).replace(/\r?\n/g, '\r');
	if (!bracketedPasteMode) return normalized;
	return `${PASTE_START}${normalized}${PASTE_END}`;
}

/**
 * POSIX single-quote file paths for pasting into a TUI or shell prompt.
 * Rejects paths containing control characters or newlines (which could execute as Enter).
 */
export function quotePosixPaths(paths: readonly string[]): string {
	const quoted: string[] = [];
	for (const p of paths) {
		if (!p || CONTROL_CHAR_RE.test(p)) {
			throw new Error('File path contains a control character or newline and cannot be safely pasted');
		}
		quoted.push(`'${p.replaceAll("'", "'\\''")}'`);
	}
	return quoted.length > 0 ? `${quoted.join(' ')} ` : '';
}

/**
 * Format `@<path>` mentions for Chat mode delivery (Ovis pattern):
 * appends a trailing space after `@path` so TUI `@`-file autocomplete popups close cleanly before Enter.
 */
export function formatChatAttachmentPrompt(text: string, paths: readonly string[]): string {
	const mentions = paths
		.filter((p) => p && !CONTROL_CHAR_RE.test(p))
		.map((p) => `@${p}`);
	const trimmed = text.trim();
	if (mentions.length === 0) return trimmed;
	if (!trimmed) return `${mentions.join(' ')} `;
	return `${trimmed} ${mentions.join(' ')} `;
}

/**
 * Decode an OSC 52 payload (`<selection>;<base64>`). Returns null for queries (`?`) or invalid data.
 */
export function decodeOsc52Payload(payload: string): string | null {
	const semi = payload.indexOf(';');
	if (semi === -1) return null;
	const b64 = payload.slice(semi + 1).trim();
	if (!b64 || b64 === '?') return null;
	try {
		const bin = atob(b64);
		const bytes = new Uint8Array(bin.length);
		for (let i = 0; i < bin.length; i++) {
			bytes[i] = bin.charCodeAt(i);
		}
		return normalizeCopiedNewlines(new TextDecoder('utf-8', { fatal: false }).decode(bytes));
	} catch {
		return null;
	}
}

/** Normalize CRLF and stray CR into clean LF newlines so pasted text always preserves line breaks. */
export function normalizeCopiedNewlines(text: string): string {
	return String(text || '').replace(/\r\n/g, '\n').replace(/\r/g, '\n');
}

/**
 * Restore blank paragraph separator lines (`\n\n`) that panel-selecting TUIs (notably OpenCode's
 * OSC 52 exporter) collapse down to a single `\n`.
 *
 * Uses the rendered visible terminal lines as ground truth: if two consecutive non-empty lines
 * in `copiedText` appear on screen separated by one or more empty rows (within the same column
 * region), inserts the missing blank line between them without disturbing single-spaced lists
 * or code blocks.
 */
export function restoreParagraphBreaks(copiedText: string, screenLines: readonly string[]): string {
	const normalized = normalizeCopiedNewlines(copiedText);
	if (!normalized.includes('\n') || screenLines.length === 0) return normalized;

	const lines = normalized.split('\n');
	if (lines.length < 2) return normalized;

	// Locate a short anchor snippet on screen at or after `fromRow` (handling soft-wrapped last words like "saved.")
	const findAnchorRow = (snippet: string, fromRow: number, preferTail: boolean): number => {
		const clean = snippet.trim();
		if (!clean) return -1;
		const candidates: string[] = [];
		if (preferTail) {
			if (clean.length >= 24) candidates.push(clean.slice(-28));
			if (clean.length >= 10) candidates.push(clean.slice(-12));
			const lastWord = clean.split(/\s+/).pop() || '';
			if (lastWord.length >= 2) candidates.push(lastWord);
		} else {
			if (clean.length >= 24) candidates.push(clean.slice(0, 28));
			if (clean.length >= 10) candidates.push(clean.slice(0, 12));
			const firstWord = clean.split(/\s+/)[0] || '';
			if (firstWord.length >= 2) candidates.push(firstWord);
		}
		if (candidates.length === 0) candidates.push(clean);

		for (const needle of candidates) {
			for (let r = Math.max(0, fromRow); r < screenLines.length; r++) {
				if (screenLines[r].includes(needle)) return r;
			}
		}
		return -1;
	};

	const out: string[] = [lines[0]];
	let searchFrom = 0;
	let prevEndRow = findAnchorRow(lines[0], 0, true);
	if (prevEndRow >= 0) searchFrom = prevEndRow;

	for (let i = 1; i < lines.length; i++) {
		const prev = lines[i - 1];
		const cur = lines[i];

		if (prev.trim() !== '' && cur.trim() !== '') {
			const curStartRow = findAnchorRow(cur, searchFrom, false);
			if (prevEndRow >= 0 && curStartRow > prevEndRow + 1) {
				// Check whether there is at least one blank row in the left/content area between them
				let sawBlankBetween = false;
				for (let r = prevEndRow + 1; r < curStartRow; r++) {
					const row = screenLines[r];
					// OpenCode's right sidebar starts around col 65-75%; check the content column portion
					const contentSlice = row.slice(0, Math.max(20, Math.floor(row.length * 0.65))).trim();
					if (contentSlice === '' || contentSlice === '│' || contentSlice === '|') {
						sawBlankBetween = true;
						break;
					}
				}
				if (sawBlankBetween) {
					out.push('');
				}
			}
			const curEndRow = findAnchorRow(cur, curStartRow >= 0 ? curStartRow : searchFrom, true);
			if (curEndRow >= 0) {
				prevEndRow = curEndRow;
				searchFrom = curEndRow;
			} else if (curStartRow >= 0) {
				prevEndRow = curStartRow;
				searchFrom = curStartRow;
			}
		} else {
			prevEndRow = -1;
		}
		out.push(cur);
	}

	return out.join('\n');
}

/**
 * Copy text to the system clipboard.
 * Calls `navigator.clipboard.writeText` immediately while inside the user gesture,
 * with a synchronous `execCommand('copy')` fallback for non-secure origins or denied permissions,
 * preserving active focus cleanly.
 */
export async function copyToClipboard(text: string): Promise<boolean> {
	if (!text) return false;
	const secure = typeof window === 'undefined' ? true : window.isSecureContext;
	if (secure && typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
		try {
			await navigator.clipboard.writeText(text);
			return true;
		} catch {
			// Fall through to execCommand fallback
		}
	}
	return copyExecCommand(text);
}

export function copyExecCommand(text: string): boolean {
	if (!text || typeof document === 'undefined') return false;
	const prevActive = document.activeElement as HTMLElement | null;
	const ta = document.createElement('textarea');
	ta.value = text;
	ta.setAttribute('readonly', '');
	ta.style.position = 'fixed';
	ta.style.top = '-9999px';
	ta.style.left = '-9999px';
	ta.style.opacity = '0';
	document.body.appendChild(ta);
	ta.focus({ preventScroll: true });
	ta.select();
	try {
		ta.setSelectionRange(0, text.length);
	} catch {
		/* ignore on unsupported elements */
	}
	let ok = false;
	try {
		ok = document.execCommand('copy');
	} catch {
		ok = false;
	} finally {
		document.body.removeChild(ta);
		prevActive?.focus?.({ preventScroll: true });
	}
	return ok;
}

export interface UploadedAttachment {
	id: string;
	path: string;
	url: string;
	name: string;
	mime: string;
	size: number;
}

function fileToBase64(file: Blob): Promise<string> {
	return new Promise((resolve, reject) => {
		const reader = new FileReader();
		reader.onload = () => {
			const res = String(reader.result || '');
			const comma = res.indexOf(',');
			resolve(comma >= 0 ? res.slice(comma + 1) : res);
		};
		reader.onerror = () => reject(reader.error || new Error('Failed to read file'));
		reader.readAsDataURL(file);
	});
}

export async function uploadAttachmentFile(
	file: File,
	opts: { prefix: string; cwd?: string; seatId?: string; target?: string }
): Promise<UploadedAttachment> {
	const dataBase64 = await fileToBase64(file);
	const res = await fetch(`${opts.prefix}api/attachments`, {
		method: 'POST',
		headers: { 'content-type': 'application/json' },
		body: JSON.stringify({
			cwd: opts.cwd || '',
			seat_id: opts.seatId || '',
			target: opts.target || '',
			name: file.name || 'image.png',
			content_type: file.type || 'application/octet-stream',
			data_base64: dataBase64
		})
	});
	const body = await res.json().catch(() => ({}));
	if (!res.ok) {
		throw new Error(body.error || res.statusText || 'Attachment upload failed');
	}
	return body as UploadedAttachment;
}
