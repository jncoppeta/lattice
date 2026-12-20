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

const SAFE_UNQUOTED_PATH_RE = /^[A-Za-z0-9._/@:+-]+$/;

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
 * Format uploaded file paths for Terminal/TUI pasting:
 * Leaves shell-safe paths unquoted (so TUIs like Grok Build, Codex, OpenCode, and Claude Code
 * natively recognize pasted image/file paths without quote interference), and POSIX single-quotes
 * any path containing spaces or shell metacharacters. Rejects control characters / newlines.
 */
export function formatTerminalAttachmentPaths(paths: readonly string[]): string {
	const formatted: string[] = [];
	for (const p of paths) {
		if (!p || CONTROL_CHAR_RE.test(p)) {
			throw new Error('File path contains a control character or newline and cannot be safely pasted');
		}
		formatted.push(SAFE_UNQUOTED_PATH_RE.test(p) ? p : `'${p.replaceAll("'", "'\\''")}'`);
	}
	return formatted.length > 0 ? `${formatted.join(' ')} ` : '';
}

const MIME_TO_EXT: Record<string, string> = {
	'image/png': 'png',
	'image/jpeg': 'jpg',
	'image/gif': 'gif',
	'image/webp': 'webp',
	'image/svg+xml': 'svg',
	'image/bmp': 'bmp',
	'image/avif': 'avif',
	'application/pdf': 'pdf',
	'text/plain': 'txt',
	'text/markdown': 'md',
	'application/json': 'json',
	'text/csv': 'csv'
};

const GENERIC_CLIPBOARD_IMAGE_NAME_RE = /^(?:|image|clipboard|paste|pasted[-_ ]?image|screenshot|bitmap|picture)(?:\.[a-z0-9]+)?$/i;
const IMAGE_MIME_PRIORITY: Record<string, number> = {
	'image/png': 5,
	'image/webp': 4,
	'image/jpeg': 3,
	'image/jpg': 3,
	'image/gif': 2,
	'image/bmp': 1,
	'image/tiff': 0
};

/**
 * Extract every attached/pasted File from a ClipboardEvent's DataTransfer, inspecting both
 * `clipboardData.items` (where browsers & screenshot tools expose pasted images) and
 * `clipboardData.files`, deduplicated (without fragile `lastModified` timestamps) and
 * collapsing multi-MIME representations of a single copied image (e.g. PNG + TIFF/JPEG)
 * so one copied image NEVER uploads or pastes twice.
 */
export function extractClipboardFiles(
	clipboardData: Pick<DataTransfer, 'items' | 'files'> | null | undefined
): File[] {
	if (!clipboardData) return [];
	const collected: File[] = [];
	const seen = new Set<string>();

	const pushFile = (file: File | null | undefined) => {
		if (!file) return;
		const normName = (file.name || '').trim().toLowerCase();
		const normType = (file.type || '').toLowerCase();
		// Never include `file.lastModified`: browsers mint a fresh timestamp per `getAsFile()` call.
		const key = `${normName}|${file.size}|${normType}`;
		if (seen.has(key)) return;
		seen.add(key);
		if (file.name && file.name.trim()) {
			collected.push(file);
			return;
		}
		const ext = MIME_TO_EXT[normType] || 'bin';
		const fallbackName = normType.startsWith('image/') ? `clipboard.${ext}` : `pasted-file.${ext}`;
		if (typeof File !== 'undefined') {
			collected.push(new File([file], fallbackName, { type: file.type || 'application/octet-stream' }));
		} else {
			collected.push(file);
		}
	};

	const items = clipboardData.items;
	if (items && items.length > 0) {
		for (let i = 0; i < items.length; i++) {
			const item = items[i];
			if (item && item.kind === 'file' && typeof item.getAsFile === 'function') {
				pushFile(item.getAsFile());
			}
		}
	}

	const fileList = clipboardData.files;
	if (collected.length === 0 && fileList && fileList.length > 0) {
		for (let i = 0; i < fileList.length; i++) {
			pushFile(fileList[i]);
		}
	}

	// Single copied image exposed under multiple MIME types (macOS/Electron/Wayland/Chrome "Copy image"):
	// when every item is a generic clipboard image (e.g. `image.png` + `image.tiff` or `clipboard.png` + `clipboard.jpg`),
	// keep ONLY the single highest-priority lossless raster so it never double-pastes.
	if (
		collected.length > 1 &&
		collected.every(
			(f) =>
				(f.type || '').toLowerCase().startsWith('image/') &&
				GENERIC_CLIPBOARD_IMAGE_NAME_RE.test((f.name || '').trim())
		)
	) {
		const distinctMimes = new Set(collected.map((f) => (f.type || '').toLowerCase()));
		const sameStem =
			distinctMimes.size > 1 ||
			collected.every((f) => (f.name || '').toLowerCase() === (collected[0].name || '').toLowerCase());
		if (sameStem) {
			collected.sort(
				(a, b) =>
					(IMAGE_MIME_PRIORITY[(b.type || '').toLowerCase()] ?? -1) -
					(IMAGE_MIME_PRIORITY[(a.type || '').toLowerCase()] ?? -1)
			);
			return [collected[0]];
		}
	}

	return collected;
}

/**
 * Short-window identical-file signature guard so OS key-repeat, Wayland/RDP double
 * dispatch, or accidental double-click never uploads the same pasted image twice.
 */
export function createPasteDeduper(windowMs = 600) {
	let lastSig = '';
	let lastAt = 0;
	return (files: File[], now = Date.now()): boolean => {
		if (!files || files.length === 0) return false;
		const sig = files
			.map((f) => `${(f.name || '').toLowerCase()}|${f.size}|${(f.type || '').toLowerCase()}`)
			.sort()
			.join(';');
		if (sig && sig === lastSig && now - lastAt < windowMs) {
			return true; // duplicate within guard window
		}
		lastSig = sig;
		lastAt = now;
		return false;
	};
}

/**
 * Decide whether a paste event carrying both files and `text/plain` should attach the files
 * instead of pasting plain text:
 * - Always prefers files when `text/plain` is empty or there are non-image files (OS file copy).
 * - Prefers pasted images when `text/plain` is just a single-line filename/path/URL (browser "Copy image" or file manager).
 * - Preserves text paste when copying multi-line or rich tabular text (e.g. Excel/Sheets/Docs) that
 *   attaches an auxiliary PNG snapshot alongside real text content.
 */
export function shouldPreferClipboardFiles(
	clipboardData: Pick<DataTransfer, 'getData'> | null | undefined,
	files: readonly File[]
): boolean {
	if (files.length === 0) return false;
	const plainText = (clipboardData?.getData?.('text/plain') || '').trim();
	if (!plainText) return true;
	const hasNonImageFile = files.some((f) => !f.type.startsWith('image/'));
	if (hasNonImageFile) return true;
	// Single-line filename, path, or URL accompanying a copied image -> prefer the image!
	if (!plainText.includes('\n') && !plainText.includes('\t')) {
		if (/^https?:\/\/\S+$/i.test(plainText)) return true;
		if (/^(?:file:\/\/|\/|[A-Za-z]:\\|[^/\s]+\.[A-Za-z0-9]{1,8}$)/.test(plainText)) return true;
	}
	const html = clipboardData?.getData?.('text/html') || '';
	// Browser "Copy image" produces minimal HTML with an <img> tag and no spreadsheet table
	if (html && /<img\b/i.test(html) && !/<table\b/i.test(html) && plainText.length <= 260) {
		return true;
	}
	return false;
}

export function formatFileSize(bytes: number): string {
	if (!Number.isFinite(bytes) || bytes < 0) return '';
	if (bytes < 1024) return `${bytes} B`;
	if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(bytes < 10 * 1024 ? 1 : 0)} KB`;
	return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

const MAX_OSC52_B64_CHARS = 350_000; // ~256 KiB decoded ceiling

/**
 * Decode an OSC 52 payload (`<selection>;<base64>`). Returns null for queries (`?`), oversized, or invalid data.
 */
export function decodeOsc52Payload(payload: string): string | null {
	const semi = payload.indexOf(';');
	if (semi === -1) return null;
	const b64 = payload.slice(semi + 1).trim();
	if (!b64 || b64 === '?' || b64.length > MAX_OSC52_B64_CHARS) return null;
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

import { createPolicyAwareHttpError } from '../mesh-policy.ts';
import { packFilesToZip } from './zip-bundle.ts';

export interface UploadedAttachment {
	id: string;
	path: string;
	url: string;
	name: string;
	mime: string;
	size: number;
	extracted_dir?: string;
	manifest_path?: string;
	file_count?: number;
	total_extracted_bytes?: number;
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

const DIRECT_RAW_LIMIT_BYTES = 768 * 1024; // 768 KiB (safely under Nginx 1m proxy default, 1 RTT)
const ATTACHMENT_CHUNK_WORKERS = 4;

export async function uploadAttachmentFile(
	file: File,
	opts: {
		prefix: string;
		cwd?: string;
		seatId?: string;
		target?: string;
		extractZip?: boolean;
		onProgress?: (percent: number) => void;
	}
): Promise<UploadedAttachment> {
	const name = file.name || 'image.png';
	const contentType = file.type || 'application/octet-stream';
	const wantExtract = Boolean(opts.extractZip);

	// Fast path (<= 512 KiB): single-shot zero-copy raw binary stream (no base64 bloat)
	if (file.size <= DIRECT_RAW_LIMIT_BYTES) {
		const qs = new URLSearchParams();
		if (opts.cwd) qs.set('cwd', opts.cwd);
		if (opts.seatId) qs.set('seat_id', opts.seatId);
		if (opts.target) qs.set('target', opts.target);
		if (wantExtract) qs.set('extract_zip', '1');
		qs.set('name', name);
		qs.set('content_type', contentType);
		const res = await fetch(`${opts.prefix}api/attachments/raw?${qs.toString()}`, {
			method: 'POST',
			headers: {
				'content-type': 'application/octet-stream',
				'x-file-name': encodeURIComponent(name),
				'x-file-type': contentType
			},
			body: file
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) {
			throw createPolicyAwareHttpError(
				res.status,
				body,
				res.statusText || 'Attachment upload failed'
			);
		}
		opts.onProgress?.(100);
		return body as UploadedAttachment;
	}

	// Large-file path (> 512 KiB up to 512 MiB: HD screenshots, videos, PDFs, archives):
	// Streams lossless 512 KiB binary chunks straight to disk — sails through any 1m Nginx/proxy!
	const startRes = await fetch(`${opts.prefix}api/attachments/upload/start`, {
		method: 'POST',
		headers: { 'content-type': 'application/json' },
		body: JSON.stringify({
			cwd: opts.cwd || '',
			seat_id: opts.seatId || '',
			target: opts.target || '',
			name,
			content_type: contentType,
			size: file.size,
			extract_zip: wantExtract
		})
	});
	const startBody = (await startRes.json().catch(() => ({}))) as {
		upload_id?: string;
		chunk_bytes?: number;
		error?: string;
		policy_key?: string;
	};
	if (!startRes.ok || !startBody.upload_id) {
		throw createPolicyAwareHttpError(
			startRes.status,
			startBody,
			startRes.statusText || 'Failed to start upload'
		);
	}
	const uploadId = startBody.upload_id;
	const chunkBytes = Math.min(DIRECT_RAW_LIMIT_BYTES, Math.max(64 * 1024, startBody.chunk_bytes || DIRECT_RAW_LIMIT_BYTES));

	try {
		const offsets: number[] = [];
		for (let off = 0; off < file.size; off += chunkBytes) {
			offsets.push(off);
		}
		let nextIdx = 0;
		let uploadedBytes = 0;
		const workerCount = Math.min(ATTACHMENT_CHUNK_WORKERS, offsets.length);

		const sendChunk = async (offset: number) => {
			const end = Math.min(file.size, offset + chunkBytes);
			const slice = file.slice(offset, end);
			let lastErr: Error | null = null;
			for (let attempt = 0; attempt < 2; attempt++) {
				try {
					const putRes = await fetch(
						`${opts.prefix}api/attachments/upload/${uploadId}?offset=${offset}`,
						{
							method: 'PUT',
							headers: { 'content-type': 'application/octet-stream' },
							body: slice
						}
					);
					const putBody = (await putRes.json().catch(() => ({}))) as { error?: string; policy_key?: string };
					if (putRes.ok) {
						uploadedBytes += end - offset;
						opts.onProgress?.(Math.min(99, Math.round((uploadedBytes / file.size) * 100)));
						return;
					}
					lastErr = createPolicyAwareHttpError(
						putRes.status,
						putBody,
						putRes.statusText || 'Chunk upload failed'
					);
					if (putRes.status >= 400 && putRes.status < 500 && putRes.status !== 408 && putRes.status !== 429) {
						throw lastErr;
					}
				} catch (err) {
					lastErr = err instanceof Error ? err : new Error('Chunk upload failed');
					if ((err as { status?: number })?.status === 403 || attempt === 1) throw lastErr;
				}
			}
			if (lastErr) throw lastErr;
		};

		await Promise.all(
			Array.from({ length: workerCount }, async () => {
				while (nextIdx < offsets.length) {
					const off = offsets[nextIdx++];
					await sendChunk(off);
				}
			})
		);

		const finishRes = await fetch(
			`${opts.prefix}api/attachments/upload/${uploadId}/finish${wantExtract ? '?extract_zip=1' : ''}`,
			{ method: 'POST' }
		);
		const finishBody = await finishRes.json().catch(() => ({}));
		if (!finishRes.ok) {
			throw createPolicyAwareHttpError(
				finishRes.status,
				finishBody,
				finishRes.statusText || 'Failed to finalize upload'
			);
		}
		opts.onProgress?.(100);
		return finishBody as UploadedAttachment;
	} catch (err) {
		void fetch(`${opts.prefix}api/attachments/upload/${uploadId}`, { method: 'DELETE' }).catch(() => {});
		throw err;
	}
}

export interface BatchUploadResult {
	/** Prompt-ready string to insert into the active TUI/harness. */
	promptText: string;
	/** Short toast summary for the user. */
	toastSummary: string;
	/** Total files uploaded (or extracted from ZIP). */
	fileCount: number;
	attachments: UploadedAttachment[];
}

const BULK_ZIP_THRESHOLD = 7;

/**
 * High-speed multi-file & bulk document uploader (supports 1 to 1,000+ files, folders, and .zip archives):
 * - 1..6 non-ZIP files: parallel bounded raw/chunked binary uploads inserting clean file paths.
 * - Single `.zip` file: uploaded via chunked binary stream + safely extracted on host with `MANIFEST.txt`.
 * - 7+ files (hundreds of documents or dropped folders): packed client-side into a single zero-compression
 *   STORE `.zip` and streamed in 1 chunked binary upload (20-50x faster over Tailcat/SSH), safely extracted
 *   into `<cwd>/.lattice/attachments/bundle-<id>/` with `MANIFEST.txt` so harnesses read every file cleanly!
 */
export async function uploadAttachmentBatch(
	files: File[],
	opts: {
		prefix: string;
		cwd?: string;
		seatId?: string;
		target?: string;
		onStatus?: (message: string) => void;
	}
): Promise<BatchUploadResult> {
	if (!files.length) {
		return { promptText: '', toastSummary: '', fileCount: 0, attachments: [] };
	}

	// Single ZIP archive uploaded directly -> preserve archive AND auto-extract for harnesses!
	if (files.length === 1 && (files[0].name.toLowerCase().endsWith('.zip') || files[0].type === 'application/zip')) {
		const zipFile = files[0];
		let lastPct = -1;
		const uploaded = await uploadAttachmentFile(zipFile, {
			prefix: opts.prefix,
			cwd: opts.cwd,
			seatId: opts.seatId,
			target: opts.target,
			extractZip: true,
			onProgress: (pct) => {
				if (pct < 100 && (pct - lastPct >= 15 || lastPct < 0)) {
					lastPct = pct;
					opts.onStatus?.(`Uploading ${zipFile.name} (${pct}%)`);
				}
			}
		});
		if (uploaded.extracted_dir && uploaded.manifest_path) {
			const count = uploaded.file_count ?? 0;
			const dirRef = formatTerminalAttachmentPaths([uploaded.extracted_dir]);
			const manifestRef = formatTerminalAttachmentPaths([uploaded.manifest_path]);
			return {
				promptText: `${dirRef} (${count} files extracted from ${zipFile.name}; manifest: ${manifestRef})`,
				toastSummary: `Extracted ${count} files from ${zipFile.name}`,
				fileCount: count || 1,
				attachments: [uploaded]
			};
		}
		return {
			promptText: formatTerminalAttachmentPaths([uploaded.path]),
			toastSummary: `Attached ${zipFile.name}`,
			fileCount: 1,
			attachments: [uploaded]
		};
	}

	// Bulk mode (7+ files — scales seamlessly to hundreds of documents & nested folders!)
	if (files.length >= BULK_ZIP_THRESHOLD) {
		opts.onStatus?.(`Bundling ${files.length} files…`);
		const bundleZip = await packFilesToZip(files, `batch-${files.length}-files.zip`);
		let lastPct = -1;
		const uploaded = await uploadAttachmentFile(bundleZip, {
			prefix: opts.prefix,
			cwd: opts.cwd,
			seatId: opts.seatId,
			target: opts.target,
			extractZip: true,
			onProgress: (pct) => {
				if (pct < 100 && (pct - lastPct >= 10 || lastPct < 0)) {
					lastPct = pct;
					opts.onStatus?.(`Uploading ${files.length} files (${pct}%)`);
				}
			}
		});
		const count = uploaded.file_count ?? files.length;
		if (uploaded.extracted_dir && uploaded.manifest_path) {
			const dirRef = formatTerminalAttachmentPaths([uploaded.extracted_dir]);
			const manifestRef = formatTerminalAttachmentPaths([uploaded.manifest_path]);
			return {
				promptText: `${dirRef} (${count} attached files; manifest: ${manifestRef})`,
				toastSummary: `Uploaded & extracted ${count} files`,
				fileCount: count,
				attachments: [uploaded]
			};
		}
		return {
			promptText: formatTerminalAttachmentPaths([uploaded.path]),
			toastSummary: `Uploaded ${files.length} files`,
			fileCount: files.length,
			attachments: [uploaded]
		};
	}

	// Small batch (1..6 files): parallel bounded upload (up to 6 concurrent)
	const results: UploadedAttachment[] = new Array(files.length);
	let nextIdx = 0;
	let completed = 0;
	const concurrency = Math.min(6, files.length);

	const worker = async () => {
		while (true) {
			const idx = nextIdx++;
			if (idx >= files.length) return;
			const file = files[idx];
			const showProgress = (file.size || 0) >= 1024 * 1024;
			let lastPct = -1;
			results[idx] = await uploadAttachmentFile(file, {
				prefix: opts.prefix,
				cwd: opts.cwd,
				seatId: opts.seatId,
				target: opts.target,
				extractZip: file.name.toLowerCase().endsWith('.zip'),
				onProgress: (pct) => {
					if (!showProgress || pct >= 100) return;
					if (pct - lastPct >= 15 || lastPct < 0) {
						lastPct = pct;
						opts.onStatus?.(`Uploading ${file.name || 'file'} (${pct}%)`);
					}
				}
			});
			completed += 1;
			if (files.length > 2 && completed < files.length) {
				opts.onStatus?.(`Uploaded ${completed}/${files.length} files…`);
			}
		}
	};
	await Promise.all(Array.from({ length: concurrency }, () => worker()));

	const paths = results.map((r) => r.extracted_dir || r.path);
	return {
		promptText: formatTerminalAttachmentPaths(paths),
		toastSummary: files.length === 1 ? `Attached ${files[0].name || 'file'}` : `Attached ${files.length} files`,
		fileCount: files.length,
		attachments: results
	};
}
