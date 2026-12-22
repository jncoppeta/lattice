import { createPolicyAwareHttpError } from '$lib/mesh-policy';
import { packFilesToZip } from '$lib/terminal/zip-bundle';

export type FsEntryKind =
	| 'dir'
	| 'file'
	| 'symlink_dir'
	| 'symlink_file'
	| 'broken_symlink'
	| 'fifo'
	| 'socket'
	| 'char_device'
	| 'block_device'
	| 'other';

export interface FsEntry {
	name: string;
	path: string;
	kind: FsEntryKind;
	size: number;
	mtimeMs: number;
	mode: number;
	permissions: string;
	ext: string;
	isHidden: boolean;
	isSymlink: boolean;
	symlinkTarget: string | null;
	isExecutable: boolean;
	readable: boolean;
}

export interface FsListResponse {
	path: string;
	parent: string | null;
	home: string;
	totalCount: number;
	hiddenCount?: number;
	truncated: boolean;
	etag?: string;
	cwdSource?: string;
	hostname?: string;
	entries: FsEntry[];
}

export interface FsUploadProgress {
	phase: 'packing' | 'uploading' | 'extracting' | 'done';
	completedFiles: number;
	totalFiles: number;
	percent: number;
	currentName: string;
}

export const FS_CHUNK_SIZE = 768 * 1024; // 768 KiB (safely under Nginx 1m limit, 4x parallel pipelined!)
const PARALLEL_CHUNK_WORKERS = 4;
const PARALLEL_FILE_WORKERS = 6;
const BULK_ZIP_THRESHOLD = 7;

const CODE_TO_KIND: FsEntryKind[] = [
	'dir',
	'file',
	'symlink_dir',
	'symlink_file',
	'broken_symlink',
	'fifo',
	'socket',
	'char_device',
	'block_device',
	'other'
];

const PERM_NIBBLE = ['---', '--x', '-w-', '-wx', 'r--', 'r-x', 'rw-', 'rwx'];

function formatPermsClient(mode: number): string {
	const typeBits = mode & 0o170000;
	let lead = '-';
	if (typeBits === 0o040000) lead = 'd';
	else if (typeBits === 0o120000) lead = 'l';
	else if (typeBits === 0o010000) lead = 'p';
	else if (typeBits === 0o140000) lead = 's';
	else if (typeBits === 0o020000) lead = 'c';
	else if (typeBits === 0o060000) lead = 'b';
	return (
		lead +
		PERM_NIBBLE[(mode >> 6) & 7] +
		PERM_NIBBLE[(mode >> 3) & 7] +
		PERM_NIBBLE[mode & 7]
	);
}

function extOf(name: string): string {
	const dot = name.lastIndexOf('.');
	if (dot <= 0 || dot === name.length - 1) return '';
	return name.slice(dot + 1).toLowerCase();
}

function decodeListingBody(raw: Record<string, unknown>): FsListResponse {
	if (raw.v === 2 && Array.isArray(raw.rows)) {
		const dirPath = String(raw.path || '/');
		const basePrefix = dirPath === '/' ? '/' : `${dirPath}/`;
		const rows = raw.rows as Array<[string, number, number, number, number, number, string?]>;
		const entries: FsEntry[] = new Array(rows.length);
		for (let i = 0; i < rows.length; i++) {
			const r = rows[i];
			const name = r[0];
			const kind = CODE_TO_KIND[r[1]] ?? 'other';
			const isDir = kind === 'dir' || kind === 'symlink_dir';
			const mode = r[4];
			const flags = r[5];
			entries[i] = {
				name,
				path: `${basePrefix}${name}`,
				kind,
				size: r[2],
				mtimeMs: r[3],
				mode,
				permissions: formatPermsClient(mode),
				ext: isDir ? '' : extOf(name),
				isHidden: (flags & 1) !== 0,
				isSymlink: (flags & 2) !== 0,
				isExecutable: (flags & 4) !== 0,
				readable: (flags & 8) !== 0,
				symlinkTarget: r[6] ?? null
			};
		}
		return {
			path: dirPath,
			parent: (raw.parent as string | null) ?? null,
			home: String(raw.home || '/'),
			totalCount: Number(raw.totalCount || entries.length),
			hiddenCount: raw.hiddenCount !== undefined ? Number(raw.hiddenCount) : undefined,
			truncated: Boolean(raw.truncated),
			etag: typeof raw.etag === 'string' ? raw.etag : undefined,
			cwdSource: typeof raw.cwdSource === 'string' ? raw.cwdSource : undefined,
			hostname: typeof raw.hostname === 'string' ? raw.hostname : undefined,
			entries
		};
	}
	return raw as unknown as FsListResponse;
}

// Client-side 64-entry LRU directory cache + in-flight deduplication + predictive prefetching
interface CachedDirEntry {
	data: FsListResponse;
	etag?: string;
	fetchedAt: number;
}

const DIR_LRU_MAX = 64;
const dirLru = new Map<string, CachedDirEntry>();
const seatCwdLru = new Map<string, { path: string; fetchedAt: number }>();
const inflightList = new Map<string, Promise<FsListResponse>>();

function lruKey(prefix: string, dirPath: string, hidden: boolean): string {
	return `${prefix}|${dirPath}|${hidden ? 1 : 0}`;
}

export function getCachedFsDir(
	prefix: string,
	dirPath: string | null | undefined,
	hidden: boolean
): FsListResponse | null {
	if (!dirPath) return null;
	const k = lruKey(prefix, dirPath, hidden);
	const hit = dirLru.get(k);
	if (!hit) return null;
	// Refresh LRU recency
	dirLru.delete(k);
	dirLru.set(k, hit);
	return hit.data;
}

export function getCachedSeatDir(
	prefix: string,
	seatId: string,
	hidden: boolean,
	maxAgeMs = 15_000
): FsListResponse | null {
	const rec = seatCwdLru.get(`${prefix}|${seatId}`);
	if (!rec || Date.now() - rec.fetchedAt > maxAgeMs) return null;
	return getCachedFsDir(prefix, rec.path, hidden);
}

function storeCachedDir(prefix: string, hidden: boolean, data: FsListResponse, seatId?: string): void {
	const k = lruKey(prefix, data.path, hidden);
	if (dirLru.size >= DIR_LRU_MAX && !dirLru.has(k)) {
		const oldest = dirLru.keys().next().value;
		if (oldest) dirLru.delete(oldest);
	}
	dirLru.delete(k);
	dirLru.set(k, { data, etag: data.etag, fetchedAt: Date.now() });
	if (seatId) {
		seatCwdLru.set(`${prefix}|${seatId}`, { path: data.path, fetchedAt: Date.now() });
	}
}

export function invalidateFsDirCache(prefix: string, dirPath?: string | null): void {
	if (!dirPath) {
		dirLru.clear();
		seatCwdLru.clear();
		return;
	}
	dirLru.delete(lruKey(prefix, dirPath, true));
	dirLru.delete(lruKey(prefix, dirPath, false));
}

export function isDirEntry(entry: Pick<FsEntry, 'kind'>): boolean {
	return entry.kind === 'dir' || entry.kind === 'symlink_dir';
}

export function formatBytes(bytes: number): string {
	if (!Number.isFinite(bytes) || bytes < 0) return '—';
	if (bytes === 0) return '0 B';
	const units = ['B', 'KB', 'MB', 'GB', 'TB'];
	const exp = Math.min(units.length - 1, Math.floor(Math.log(bytes) / Math.log(1024)));
	const val = bytes / Math.pow(1024, exp);
	return exp === 0 ? `${Math.round(val)} B` : `${val >= 100 ? val.toFixed(0) : val.toFixed(1)} ${units[exp]}`;
}

export function formatRelativeTime(ms: number): string {
	if (!Number.isFinite(ms) || ms <= 0) return '—';
	const diffSec = Math.max(0, Math.floor((Date.now() - ms) / 1000));
	if (diffSec < 60) return 'just now';
	if (diffSec < 3600) return `${Math.floor(diffSec / 60)}m ago`;
	if (diffSec < 86400) return `${Math.floor(diffSec / 3600)}h ago`;
	if (diffSec < 86400 * 30) return `${Math.floor(diffSec / 86400)}d ago`;
	const d = new Date(ms);
	return d.toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: '2-digit' });
}

export async function listFsDir(
	prefix: string,
	opts: {
		path?: string | null;
		seatId?: string;
		fallbackCwd?: string;
		hidden?: boolean;
		signal?: AbortSignal;
		skipEtag?: boolean;
	}
): Promise<FsListResponse> {
	const hidden = opts.hidden !== false;
	const dedupKey = `${prefix}|${opts.path || `seat:${opts.seatId || ''}:${opts.fallbackCwd || ''}`}|${hidden ? 1 : 0}`;
	const existing = !opts.signal && !opts.skipEtag ? inflightList.get(dedupKey) : undefined;
	if (existing) return existing;

	const params = new URLSearchParams();
	params.set('compact', '1');
	if (opts.path) {
		params.set('path', opts.path);
	} else {
		if (opts.seatId) params.set('seat_id', opts.seatId);
		if (opts.fallbackCwd) params.set('cwd', opts.fallbackCwd);
	}
	params.set('hidden', hidden ? '1' : '0');

	const headers: Record<string, string> = {};
	const cached = opts.path && !opts.skipEtag ? dirLru.get(lruKey(prefix, opts.path, hidden)) : undefined;
	if (cached?.etag) {
		headers['if-none-match'] = cached.etag;
	}

	const run = (async () => {
		const res = await fetch(`${prefix}api/fs/list?${params.toString()}`, {
			signal: opts.signal,
			headers,
			cache: 'no-store'
		});
		if (res.status === 304 && cached) {
			cached.fetchedAt = Date.now();
			return cached.data;
		}
		const body = await res.json().catch(() => ({}));
		if (!res.ok) {
			throw createPolicyAwareHttpError(
				res.status,
				body,
				`Failed to list directory (HTTP ${res.status})`,
				{
					parent: body?.parent ?? null,
					path: body?.path
				}
			);
		}
		const decoded = decodeListingBody(body);
		storeCachedDir(prefix, hidden, decoded, !opts.path ? opts.seatId : undefined);
		return decoded;
	})();

	if (!opts.signal) {
		inflightList.set(dedupKey, run);
		const clearInflight = () => {
			if (inflightList.get(dedupKey) === run) inflightList.delete(dedupKey);
		};
		// Use .then(cb, cb) instead of dangling .finally() so rejected directory listings
		// (e.g. HTTP 403 Permission denied) never emit an unhandled promise rejection.
		void run.then(clearInflight, clearInflight);
	}
	return run;
}

/** Fire-and-forget predictive prefetch (Folder hover, parent `..`, subfolder hover) */
export function prefetchFsDir(
	prefix: string,
	opts: { path?: string | null; seatId?: string; fallbackCwd?: string; hidden?: boolean }
): void {
	const hidden = opts.hidden !== false;
	if (opts.path) {
		const hit = dirLru.get(lruKey(prefix, opts.path, hidden));
		if (hit && Date.now() - hit.fetchedAt < 3000) return;
	} else if (opts.seatId) {
		const seatHit = seatCwdLru.get(`${prefix}|${opts.seatId}`);
		if (seatHit && Date.now() - seatHit.fetchedAt < 2500) return;
	}
	void listFsDir(prefix, opts).catch(() => {});
}

export function buildDownloadUrl(prefix: string, filePath: string, ticket?: string): string {
	const params = new URLSearchParams({ path: filePath });
	if (ticket) params.set('ticket', ticket);
	const rel = `${prefix}api/fs/download?${params.toString()}`;
	if (typeof window === 'undefined') return rel;
	return new URL(rel, window.location.origin).toString();
}

export function buildZipDownloadUrl(
	prefix: string,
	paths: string[],
	archiveName?: string,
	ticket?: string
): string {
	const params = new URLSearchParams();
	if (ticket) {
		params.set('ticket', ticket);
	} else {
		for (const p of paths) params.append('path', p);
	}
	if (archiveName) params.set('name', archiveName);
	const rel = `${prefix}api/fs/download-zip?${params.toString()}`;
	if (typeof window === 'undefined') return rel;
	return new URL(rel, window.location.origin).toString();
}

export function triggerBrowserDownload(url: string, filename?: string): void {
	if (typeof document === 'undefined') return;
	const a = document.createElement('a');
	a.href = url;
	a.download = filename || '';
	a.rel = 'noopener';
	a.style.display = 'none';
	document.body.appendChild(a);
	a.click();
	setTimeout(() => a.remove(), 250);
}

/**
 * Policy-aware single-file download: requests a short-lived download ticket first so any
 * HTTP 403 (`files_download=off`) is caught cleanly in JS and surfaced as a crisp toast
 * instead of navigating the browser to a raw JSON error response.
 */
export async function downloadFsFile(
	prefix: string,
	filePath: string,
	filename?: string
): Promise<void> {
	const res = await fetch(`${prefix}api/fs/download-ticket`, {
		method: 'POST',
		headers: { 'content-type': 'application/json' },
		body: JSON.stringify({ kind: 'file', path: filePath })
	});
	if (res.status === 404 || res.status === 405) {
		// Legacy peer without `/api/fs/download-ticket`: fall back to direct URL
		triggerBrowserDownload(buildDownloadUrl(prefix, filePath), filename);
		return;
	}
	const body = await res.json().catch(() => ({}));
	if (!res.ok) {
		throw createPolicyAwareHttpError(res.status, body, `Download failed (HTTP ${res.status})`);
	}
	const url = buildDownloadUrl(prefix, filePath, typeof body?.ticket === 'string' ? body.ticket : undefined);
	triggerBrowserDownload(url, filename);
}

export async function triggerZipDownload(
	prefix: string,
	paths: string[],
	archiveName?: string
): Promise<void> {
	if (paths.length === 0) return;
	const res = await fetch(`${prefix}api/fs/download-zip`, {
		method: 'POST',
		headers: { 'content-type': 'application/json' },
		body: JSON.stringify({ paths, name: archiveName, mode: 'ticket' })
	});
	const body = await res.json().catch(() => ({}));
	if (!res.ok || !body?.ticket) {
		if (res.status === 404 || res.status === 405) {
			const url = buildZipDownloadUrl(prefix, paths, archiveName);
			triggerBrowserDownload(url, archiveName);
			return;
		}
		throw createPolicyAwareHttpError(res.status, body, `ZIP download failed (HTTP ${res.status})`);
	}
	const url = buildZipDownloadUrl(prefix, [], archiveName, body.ticket);
	triggerBrowserDownload(url, archiveName);
}

async function uploadSingleFileToDir(
	prefix: string,
	dir: string,
	file: File,
	relPath: string,
	opts: {
		extractZip?: boolean;
		signal?: AbortSignal;
		onBytes?: (loaded: number, total: number) => void;
	} = {}
): Promise<unknown> {
	const total = file.size;
	const name = file.name || 'file';
	const extractZip = Boolean(opts.extractZip);

	if (total <= FS_CHUNK_SIZE) {
		const params = new URLSearchParams({ dir, name, conflict: 'rename' });
		if (relPath) params.set('rel_path', relPath);
		if (extractZip) params.set('extract_zip', '1');
		const res = await fetch(`${prefix}api/fs/upload/raw?${params.toString()}`, {
			method: 'POST',
			headers: { 'content-type': 'application/octet-stream' },
			body: file,
			signal: opts.signal
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) {
			throw createPolicyAwareHttpError(res.status, body, `Upload failed (HTTP ${res.status})`);
		}
		opts.onBytes?.(total, total);
		return body;
	}

	const startRes = await fetch(`${prefix}api/fs/upload/start`, {
		method: 'POST',
		headers: { 'content-type': 'application/json' },
		body: JSON.stringify({
			dir,
			name,
			rel_path: relPath,
			size: total,
			conflict: 'rename',
			extract_zip: extractZip
		}),
		signal: opts.signal
	});
	const startBody = await startRes.json().catch(() => ({}));
	if (!startRes.ok || !startBody?.upload_id) {
		throw createPolicyAwareHttpError(
			startRes.status,
			startBody,
			`Failed to start upload (HTTP ${startRes.status})`
		);
	}
	const uploadId: string = startBody.upload_id;
	const serverChunk = Number(startBody.chunk_bytes) || FS_CHUNK_SIZE;
	const chunkSize: number = Math.max(256 * 1024, Math.min(4 * 1024 * 1024, serverChunk));
	const canParallel = Boolean(startBody.parallel);

	// Build chunk schedule and pump with 4x parallel pipelined workers + 2-attempt retry
	const chunks: Array<{ start: number; end: number }> = [];
	for (let off = 0; off < total; off += chunkSize) {
		chunks.push({ start: off, end: Math.min(total, off + chunkSize) });
	}
	let uploadedBytes = 0;
	let nextIdx = 0;
	const workerCount = canParallel ? Math.min(PARALLEL_CHUNK_WORKERS, chunks.length) : 1;

	try {
		const workers = Array.from({ length: workerCount }, async () => {
			while (nextIdx < chunks.length) {
				const idx = nextIdx++;
				const ch = chunks[idx];
				const slice = file.slice(ch.start, ch.end);
				let lastErr: Error | null = null;
				for (let attempt = 0; attempt < 3; attempt++) {
					try {
						const putRes = await fetch(`${prefix}api/fs/upload/${uploadId}?offset=${ch.start}`, {
							method: 'PUT',
							headers: { 'content-type': 'application/octet-stream' },
							body: slice,
							signal: opts.signal
						});
						const putBody = await putRes.json().catch(() => ({}));
						if (!putRes.ok) {
							const chunkErr = createPolicyAwareHttpError(
								putRes.status,
								putBody,
								`Chunk upload failed (HTTP ${putRes.status})`
							);
							if (putRes.status === 403) throw chunkErr;
							throw chunkErr;
						}
						lastErr = null;
						break;
					} catch (e) {
						if (opts.signal?.aborted) throw e;
						lastErr = e instanceof Error ? e : new Error(String(e));
						if ((e as { status?: number })?.status === 403) throw lastErr;
						if (attempt < 2) await new Promise((r) => setTimeout(r, 200 * (attempt + 1)));
					}
				}
				if (lastErr) throw lastErr;
				uploadedBytes += ch.end - ch.start;
				opts.onBytes?.(Math.min(total, uploadedBytes), total);
			}
		});
		await Promise.all(workers);

		const finRes = await fetch(`${prefix}api/fs/upload/${uploadId}/finish`, {
			method: 'POST',
			signal: opts.signal
		});
		const finBody = await finRes.json().catch(() => ({}));
		if (!finRes.ok) {
			throw createPolicyAwareHttpError(
				finRes.status,
				finBody,
				`Finalize upload failed (HTTP ${finRes.status})`
			);
		}
		return finBody;
	} catch (err) {
		void fetch(`${prefix}api/fs/upload/${uploadId}`, { method: 'DELETE' }).catch(() => {});
		throw err;
	}
}

export async function uploadFilesToDir(
	prefix: string,
	dir: string,
	files: File[],
	opts: {
		signal?: AbortSignal;
		onProgress?: (p: FsUploadProgress) => void;
	} = {}
): Promise<{ uploadedCount: number }> {
	if (files.length === 0) return { uploadedCount: 0 };

	const hasNested = files.some((f) => {
		const rel = (f as File & { webkitRelativePath?: string }).webkitRelativePath || '';
		return rel.includes('/');
	});

	if (files.length >= BULK_ZIP_THRESHOLD || (hasNested && files.length >= 2)) {
		opts.onProgress?.({
			phase: 'packing',
			completedFiles: 0,
			totalFiles: files.length,
			percent: 5,
			currentName: `Packing ${files.length} files…`
		});
		const zipFile = await packFilesToZip(files, `upload-${files.length}-files.zip`);
		opts.onProgress?.({
			phase: 'uploading',
			completedFiles: 0,
			totalFiles: files.length,
			percent: 10,
			currentName: `${files.length} files (${formatBytes(zipFile.size)})`
		});
		await uploadSingleFileToDir(prefix, dir, zipFile, '', {
			extractZip: true,
			signal: opts.signal,
			onBytes: (loaded, total) => {
				const pct = total > 0 ? Math.min(95, 10 + Math.round((loaded / total) * 85)) : 95;
				opts.onProgress?.({
					phase: pct >= 95 ? 'extracting' : 'uploading',
					completedFiles: 0,
					totalFiles: files.length,
					percent: pct,
					currentName: pct >= 95 ? `Extracting ${files.length} files…` : `${files.length} files`
				});
			}
		});
		invalidateFsDirCache(prefix, dir);
		opts.onProgress?.({
			phase: 'done',
			completedFiles: files.length,
			totalFiles: files.length,
			percent: 100,
			currentName: `${files.length} files`
		});
		return { uploadedCount: files.length };
	}

	const totalBytes = files.reduce((acc, f) => acc + Math.max(1, f.size), 0);
	const perFileBytes = new Array(files.length).fill(0);
	let completed = 0;
	let cursor = 0;

	const report = (currentName: string) => {
		const loaded = perFileBytes.reduce((a, b) => a + b, 0);
		opts.onProgress?.({
			phase: completed >= files.length ? 'done' : 'uploading',
			completedFiles: completed,
			totalFiles: files.length,
			percent: Math.min(100, Math.round((loaded / Math.max(1, totalBytes)) * 100)),
			currentName
		});
	};

	const workers = Array.from({ length: Math.min(PARALLEL_FILE_WORKERS, files.length) }, async () => {
		while (cursor < files.length) {
			const idx = cursor++;
			const f = files[idx];
			const rel = (f as File & { webkitRelativePath?: string }).webkitRelativePath || '';
			report(f.name);
			await uploadSingleFileToDir(prefix, dir, f, rel, {
				signal: opts.signal,
				onBytes: (loaded, total) => {
					perFileBytes[idx] = Math.max(1, total) === 1 ? 1 : loaded;
					report(f.name);
				}
			});
			perFileBytes[idx] = Math.max(1, f.size);
			completed++;
			report(f.name);
		}
	});
	await Promise.all(workers);
	invalidateFsDirCache(prefix, dir);
	return { uploadedCount: files.length };
}

export async function mkdirFs(prefix: string, dir: string, name: string): Promise<FsEntry> {
	const res = await fetch(`${prefix}api/fs/mkdir`, {
		method: 'POST',
		headers: { 'content-type': 'application/json' },
		body: JSON.stringify({ dir, name })
	});
	const body = await res.json().catch(() => ({}));
	if (!res.ok) throw createPolicyAwareHttpError(res.status, body, `Create folder failed (HTTP ${res.status})`);
	invalidateFsDirCache(prefix, dir);
	return body.entry as FsEntry;
}

export async function renameFs(prefix: string, srcPath: string, newName: string): Promise<FsEntry> {
	const res = await fetch(`${prefix}api/fs/rename`, {
		method: 'POST',
		headers: { 'content-type': 'application/json' },
		body: JSON.stringify({ path: srcPath, new_name: newName })
	});
	const body = await res.json().catch(() => ({}));
	if (!res.ok) throw createPolicyAwareHttpError(res.status, body, `Rename failed (HTTP ${res.status})`);
	const parentDir = srcPath.slice(0, srcPath.lastIndexOf('/')) || '/';
	invalidateFsDirCache(prefix, parentDir);
	return body.entry as FsEntry;
}

export async function deleteFs(
	prefix: string,
	paths: string[],
	recursive = true
): Promise<{ deleted: string[]; errors: Array<{ path: string; message: string }> }> {
	const res = await fetch(`${prefix}api/fs/delete`, {
		method: 'POST',
		headers: { 'content-type': 'application/json' },
		body: JSON.stringify({ paths, recursive })
	});
	const body = await res.json().catch(() => ({}));
	if (!res.ok) throw createPolicyAwareHttpError(res.status, body, `Delete failed (HTTP ${res.status})`);
	for (const p of paths) {
		const parentDir = p.slice(0, p.lastIndexOf('/')) || '/';
		invalidateFsDirCache(prefix, parentDir);
		invalidateFsDirCache(prefix, p);
	}
	return {
		deleted: Array.isArray(body.deleted) ? body.deleted : [],
		errors: Array.isArray(body.errors) ? body.errors : []
	};
}
