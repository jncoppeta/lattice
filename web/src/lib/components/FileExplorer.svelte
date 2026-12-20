<script lang="ts">
	import {
		AlertCircle,
		Archive,
		ArrowDown,
		ArrowLeft,
		ArrowRight,
		ArrowUp,
		Check,
		ChevronRight,
		CornerDownLeft,
		Download,
		Ellipsis,
		Eye,
		EyeOff,
		Folder,
		FolderInput,
		FolderPlus,
		FolderUp,
		House,
		LayoutGrid,
		Link2,
		List,
		Loader2,
		Lock,
		RefreshCw,
		Search,
		Terminal,
		Trash2,
		Upload,
		X
	} from 'lucide-svelte';
	import { onDestroy } from 'svelte';
	import { openFsBackgroundMenu, openFsEntryMenu } from '$lib/components/menus';
	import { resolveFileIcon } from '$lib/explorer/file-icons';
	import {
		buildDownloadUrl,
		buildZipDownloadUrl,
		deleteFs,
		downloadFsFile,
		formatBytes,
		formatRelativeTime,
		getCachedFsDir,
		getCachedSeatDir,
		isDirEntry,
		listFsDir,
		mkdirFs,
		prefetchFsDir,
		renameFs,
		triggerZipDownload,
		uploadFilesToDir,
		type FsEntry,
		type FsUploadProgress
	} from '$lib/explorer/fs-client';
	import {
		formatPolicyBlockedMessage,
		isMeshPolicyError,
		resolveFilePolicySummary
	} from '$lib/mesh-policy';
	import { formatPlatformShortcut } from '$lib/platform';
	import {
		explorerStore,
		type ExplorerSortField,
		type PaneExplorerState
	} from '$lib/state/explorer.svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import {
		extractClipboardFiles,
		formatTerminalAttachmentPaths,
		shouldPreferClipboardFiles
	} from '$lib/terminal/clipboard';
	import { collectDroppedFiles } from '$lib/terminal/zip-bundle';
	import type { Pane, WorkspaceItem } from '$lib/types';

	let {
		pane,
		ws,
		open,
		layerActive,
		focused,
		onClose,
		onInsertPath,
		onCdInTerminal
	}: {
		pane: Pane;
		ws: WorkspaceItem;
		open: boolean;
		layerActive: boolean;
		focused: boolean;
		onClose: () => void;
		onInsertPath: (paths: string[]) => void;
		onCdInTerminal: (dirPath: string) => void;
	} = $props();

	let activeVisible = $derived(open && layerActive);
	let state: PaneExplorerState = $derived(explorerStore.ensure(pane.id));
	let prefix = $derived(lattice.apiPrefixFor(ws.computerId));
	let remoteSeatId = $derived(pane.seat || pane.id);
	let hostLabel = $derived(lattice.computerById(ws.computerId)?.label ?? lattice.activeComputer.label);
	let filePolicy = $derived(resolveFilePolicySummary(lattice.getNodePolicy(ws.computerId)));
	let canBrowse = $derived(filePolicy.canBrowse);
	let canModify = $derived(filePolicy.canModify);
	let canUpload = $derived(filePolicy.canUpload);
	let canDownload = $derived(filePolicy.canDownload);
	const shortcutEditPath = formatPlatformShortcut('Mod+L');
	const shortcutToggleHidden = formatPlatformShortcut('Mod+.');

	function handlePolicyOrError(err: unknown, fallback: string) {
		if (isMeshPolicyError(err)) {
			lattice.recordPolicyDenied(ws.computerId, err.policyKey);
			lattice.showToast(formatPolicyBlockedMessage(err.policyKey, { hostLabel, serverMessage: err.message }));
			return;
		}
		lattice.showToast(err instanceof Error ? err.message : fallback);
	}

	let loading = $state(false);
	let errorMsg = $state<string | null>(null);
	let errorParent = $state<string | null>(null);
	let pathEditing = $state(false);
	let pathInputValue = $state('');
	let pathInputEl = $state<HTMLInputElement | null>(null);
	let searchInputEl = $state<HTMLInputElement | null>(null);
	let breadcrumbEl = $state<HTMLDivElement | null>(null);
	let scrollEl = $state<HTMLDivElement | null>(null);
	let uploadFilesInput = $state<HTMLInputElement | null>(null);
	let uploadFolderInput = $state<HTMLInputElement | null>(null);
	let uploadDestOverride = $state<string | null>(null);

	// Viewport virtualization state (only ~25-35 DOM rows ever exist even in 5,000-file folders!)
	let scrollTop = $state(0);
	let viewportHeight = $state(520);
	let viewportWidth = $state(900);
	let hoveredPath = $state<string | null>(null);

	let surfaceDragDepth = $state(0);
	let folderDropTarget = $state<string | null>(null);
	let uploadProgress = $state<FsUploadProgress | null>(null);
	let uploadAbort: AbortController | null = null;
	let listAbort: AbortController | null = null;
	let hoverPrefetchTimer: ReturnType<typeof setTimeout> | null = null;
	let fetchSeq = 0;
	let lastLoadedKey = '';
	let reloadNonce = $state(0);
	let lastAnchorPath = $state<string | null>(null);

	const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });

	let currentPath = $derived(state.path ?? state.cachedPath ?? '');
	let parentPath = $derived(state.cachedParent);
	let homePath = $derived(state.homePath ?? '');
	let entries = $derived(state.cachedEntries);
	let selectedSet = $derived(new Set(state.selectedPaths));
	let selectionActive = $derived(state.selectedPaths.length > 0);

	let filteredAndSorted = $derived.by(() => {
		const q = state.searchQuery.trim().toLowerCase();
		const list = q ? entries.filter((e) => e.name.toLowerCase().includes(q)) : entries.slice();
		const dirMul = state.sortDir === 'desc' ? -1 : 1;
		list.sort((a, b) => {
			const ad = isDirEntry(a) ? 0 : 1;
			const bd = isDirEntry(b) ? 0 : 1;
			if (ad !== bd) return ad - bd;
			let cmp = 0;
			if (state.sortBy === 'size') {
				cmp = a.size - b.size;
			} else if (state.sortBy === 'mtime') {
				cmp = a.mtimeMs - b.mtimeMs;
			} else if (state.sortBy === 'type') {
				const ca = resolveFileIcon(a).category;
				const cb = resolveFileIcon(b).category;
				cmp = collator.compare(ca, cb);
			}
			if (cmp === 0) cmp = collator.compare(a.name, b.name);
			return cmp * dirMul;
		});
		return list;
	});

	// Virtualized List & Grid window metrics
	const LIST_OVERSCAN = 8;
	const GRID_ROW_H = 104;
	const GRID_GAP = 8;
	let listRowH = $derived(lattice.isMobile ? 44 : 32);

	let listWindow = $derived.by(() => {
		const total = filteredAndSorted.length;
		const h = listRowH;
		const start = Math.max(0, Math.floor(scrollTop / h) - LIST_OVERSCAN);
		const visibleCount = Math.ceil(viewportHeight / h) + LIST_OVERSCAN * 2;
		const end = Math.min(total, start + visibleCount);
		return {
			start,
			end,
			padTop: start * h,
			padBottom: Math.max(0, (total - end) * h),
			items: filteredAndSorted.slice(start, end)
		};
	});

	let gridCols = $derived.by(() => {
		const w = Math.max(240, viewportWidth - 20);
		if (w < 460) return 2;
		if (w < 680) return 3;
		if (w < 900) return 4;
		if (w < 1160) return 5;
		return 6;
	});

	let gridWindow = $derived.by(() => {
		const cols = gridCols;
		const total = filteredAndSorted.length;
		const totalRows = Math.ceil(total / cols);
		const stride = GRID_ROW_H + GRID_GAP;
		const startRow = Math.max(0, Math.floor(scrollTop / stride) - 2);
		const visibleRows = Math.ceil(viewportHeight / stride) + 4;
		const endRow = Math.min(totalRows, startRow + visibleRows);
		const startIdx = startRow * cols;
		const endIdx = Math.min(total, endRow * cols);
		return {
			padTop: startRow * stride,
			padBottom: Math.max(0, (totalRows - endRow) * stride),
			items: filteredAndSorted.slice(startIdx, endIdx)
		};
	});

	let summaryCounts = $derived.by(() => {
		let dirs = 0;
		let files = 0;
		let bytes = 0;
		for (const e of filteredAndSorted) {
			if (isDirEntry(e)) dirs++;
			else {
				files++;
				bytes += e.size || 0;
			}
		}
		return { dirs, files, bytes };
	});

	let selectedBytes = $derived.by(() => {
		if (!selectionActive) return 0;
		let sum = 0;
		for (const e of entries) {
			if (selectedSet.has(e.path) && !isDirEntry(e)) sum += e.size || 0;
		}
		return sum;
	});

	let breadcrumbs = $derived.by(() => {
		if (!currentPath) return [];
		const segs: Array<{ label: string; path: string }> = [];
		if (homePath && (currentPath === homePath || currentPath.startsWith(`${homePath}/`))) {
			segs.push({ label: '~', path: homePath });
			const rel = currentPath.slice(homePath.length).replace(/^\/+/, '');
			if (rel) {
				let acc = homePath;
				for (const part of rel.split('/')) {
					acc = `${acc}/${part}`;
					segs.push({ label: part, path: acc });
				}
			}
			return segs;
		}
		segs.push({ label: '/', path: '/' });
		if (currentPath !== '/') {
			let acc = '';
			for (const part of currentPath.replace(/^\/+/, '').split('/')) {
				acc = `${acc}/${part}`;
				segs.push({ label: part, path: acc });
			}
		}
		return segs;
	});

	// ResizeObserver on scrollEl to keep virtualizer viewport dimensions accurate
	$effect(() => {
		const el = scrollEl;
		if (!el) return;
		const measure = () => {
			if (el.clientHeight > 0) viewportHeight = el.clientHeight;
			if (el.clientWidth > 0) viewportWidth = el.clientWidth;
		};
		measure();
		const ro = new ResizeObserver(measure);
		ro.observe(el);
		return () => ro.disconnect();
	});

	async function loadDirectory(
		targetPath: string | null,
		opts: { silent?: boolean; hidden?: boolean; skipEtag?: boolean } = {}
	) {
		const seq = ++fetchSeq;
		listAbort?.abort();
		const ctrl = new AbortController();
		listAbort = ctrl;
		const hidden = opts.hidden ?? state.showHidden;
		const fallbackCwd = pane.cwd || ws.path || undefined;

		// 0ms INSTANT LRU CACHE PAINT before network revalidation!
		const instantHit = targetPath
			? getCachedFsDir(prefix, targetPath, hidden)
			: getCachedSeatDir(prefix, remoteSeatId, hidden);
		if (instantHit) {
			errorMsg = null;
			errorParent = null;
			explorerStore.setLoaded(pane.id, {
				path: instantHit.path,
				parent: instantHit.parent,
				home: instantHit.home,
				entries: instantHit.entries,
				totalCount: instantHit.totalCount,
				truncated: instantHit.truncated,
				isInitialPaneDir: targetPath === null
			});
			opts = { ...opts, silent: true };
		}

		if (!opts.silent) loading = true;
		if (!instantHit) {
			errorMsg = null;
			errorParent = null;
		}

		try {
			const res = await listFsDir(prefix, {
				path: targetPath,
				seatId: remoteSeatId,
				fallbackCwd,
				hidden,
				skipEtag: opts.skipEtag,
				signal: ctrl.signal
			});
			if (!activeVisible || seq !== fetchSeq) return;
			lastLoadedKey = `${res.path}|${hidden ? 1 : 0}|${reloadNonce}`;
			explorerStore.setLoaded(pane.id, {
				path: res.path,
				parent: res.parent,
				home: res.home,
				entries: res.entries,
				totalCount: res.totalCount,
				truncated: res.truncated,
				isInitialPaneDir: targetPath === null
			});
			// Predictively prefetch parent (`..`) in background so clicking Up paints in 0ms!
			if (res.parent) {
				prefetchFsDir(prefix, { path: res.parent, hidden });
			}
			requestAnimationFrame(() => {
				if (breadcrumbEl) breadcrumbEl.scrollLeft = breadcrumbEl.scrollWidth;
			});
		} catch (err) {
			if (ctrl.signal.aborted || seq !== fetchSeq || !activeVisible) return;
			const e = err as Error & { parent?: string | null };
			if (isMeshPolicyError(err)) {
				lattice.recordPolicyDenied(ws.computerId, err.policyKey);
				errorMsg = formatPolicyBlockedMessage(err.policyKey, { hostLabel, serverMessage: err.message });
				errorParent = null;
				return;
			}
			errorMsg = e?.message || 'Failed to read directory';
			errorParent = e?.parent ?? (targetPath ? targetPath.split('/').slice(0, -1).join('/') || '/' : null);
		} finally {
			if (seq === fetchSeq) loading = false;
		}
	}

	// Refresh per-node Mesh RBAC file transfer policies whenever explorer opens
	$effect(() => {
		if (!activeVisible) return;
		void lattice.refreshNodePolicies();
	});

	// Reactively load ONLY when visible & path/hidden/reload changes (0 infinite loops, 0 stale clobber!)
	$effect(() => {
		if (!activeVisible) {
			fetchSeq += 1;
			listAbort?.abort();
			if (!layerActive) lastLoadedKey = '';
			return;
		}
		const targetPath = state.path;
		const showHidden = state.showHidden;
		const nonce = reloadNonce;
		const key = `${targetPath ?? '__CWD__'}|${showHidden ? 1 : 0}|${nonce}`;
		if (key === lastLoadedKey) return;
		lastLoadedKey = key;
		const hasWarmCache = Boolean(
			targetPath && state.cachedPath === targetPath && state.cachedEntries.length > 0
		);
		void loadDirectory(targetPath, { silent: hasWarmCache, hidden: showHidden });
	});

	onDestroy(() => {
		listAbort?.abort();
		uploadAbort?.abort();
		if (hoverPrefetchTimer) clearTimeout(hoverPrefetchTimer);
	});

	function navigateTo(nextPath: string) {
		if (!nextPath) return;
		const normalized =
			nextPath === '~' && homePath
				? homePath
				: nextPath.startsWith('~/') && homePath
					? `${homePath}/${nextPath.slice(2)}`
					: nextPath;
		if (scrollEl) scrollEl.scrollTop = 0;
		scrollTop = 0;
		explorerStore.navigateTo(pane.id, normalized);
	}

	function scheduleDirPrefetch(dirPath: string) {
		if (hoverPrefetchTimer) clearTimeout(hoverPrefetchTimer);
		hoverPrefetchTimer = setTimeout(() => {
			prefetchFsDir(prefix, { path: dirPath, hidden: state.showHidden });
		}, 35);
	}

	function goUp() {
		if (parentPath) navigateTo(parentPath);
	}

	function goHome() {
		if (homePath) navigateTo(homePath);
	}

	function resetToPaneCwd() {
		lastLoadedKey = '';
		if (scrollEl) scrollEl.scrollTop = 0;
		scrollTop = 0;
		explorerStore.resetPane(pane.id);
	}

	function startPathEdit() {
		pathInputValue = currentPath || homePath || '/';
		pathEditing = true;
		requestAnimationFrame(() => {
			pathInputEl?.focus();
			pathInputEl?.select();
		});
	}

	function submitPathEdit(e?: Event) {
		e?.preventDefault();
		const next = pathInputValue.trim();
		pathEditing = false;
		if (next) navigateTo(next);
	}

	function toggleHidden() {
		explorerStore.update(pane.id, { showHidden: !state.showHidden });
	}

	function setSort(field: ExplorerSortField) {
		if (state.sortBy === field) {
			explorerStore.update(pane.id, { sortDir: state.sortDir === 'asc' ? 'desc' : 'asc' });
		} else {
			explorerStore.update(pane.id, {
				sortBy: field,
				sortDir: field === 'mtime' || field === 'size' ? 'desc' : 'asc'
			});
		}
	}

	function toggleViewMode() {
		if (scrollEl) scrollEl.scrollTop = 0;
		scrollTop = 0;
		explorerStore.update(pane.id, { viewMode: state.viewMode === 'list' ? 'grid' : 'list' });
	}

	function toggleSelect(entry: FsEntry, e: MouseEvent) {
		const current = [...state.selectedPaths];
		if (e.shiftKey && lastAnchorPath) {
			const idxA = filteredAndSorted.findIndex((item) => item.path === lastAnchorPath);
			const idxB = filteredAndSorted.findIndex((item) => item.path === entry.path);
			if (idxA !== -1 && idxB !== -1) {
				const [lo, hi] = idxA < idxB ? [idxA, idxB] : [idxB, idxA];
				const set = new Set(current);
				for (let i = lo; i <= hi; i++) set.add(filteredAndSorted[i].path);
				explorerStore.update(pane.id, { selectedPaths: Array.from(set) });
				return;
			}
		}
		const idx = current.indexOf(entry.path);
		if (idx >= 0) current.splice(idx, 1);
		else current.push(entry.path);
		lastAnchorPath = entry.path;
		explorerStore.update(pane.id, { selectedPaths: current });
	}

	function toggleSelectAll() {
		if (state.selectedPaths.length === filteredAndSorted.length && filteredAndSorted.length > 0) {
			explorerStore.update(pane.id, { selectedPaths: [] });
		} else {
			explorerStore.update(pane.id, { selectedPaths: filteredAndSorted.map((e) => e.path) });
		}
	}

	function handleEntryClick(entry: FsEntry, e: MouseEvent) {
		if (e.metaKey || e.ctrlKey || e.shiftKey || selectionActive) {
			e.preventDefault();
			toggleSelect(entry, e);
			return;
		}
		if (isDirEntry(entry)) navigateTo(entry.path);
		else handleDownloadFile(entry);
	}

	function handleEntryDragStart(entry: FsEntry, e: DragEvent) {
		if (!e.dataTransfer) return;
		if (canDownload) {
			const safeName = entry.name.replace(/:/g, '_');
			if (isDirEntry(entry)) {
				const zipUrl = buildZipDownloadUrl(prefix, [entry.path], `${safeName}.zip`);
				e.dataTransfer.setData('DownloadURL', `application/zip:${safeName}.zip:${zipUrl}`);
			} else {
				const dlUrl = buildDownloadUrl(prefix, entry.path);
				e.dataTransfer.setData('DownloadURL', `application/octet-stream:${safeName}:${dlUrl}`);
			}
		}
		e.dataTransfer.setData('application/x-lattice-fs-path', entry.path);
		e.dataTransfer.setData('text/plain', formatTerminalAttachmentPaths([entry.path]).trim());
		e.dataTransfer.effectAllowed = 'copy';
	}

	async function handleDownloadFile(entry: FsEntry) {
		if (!canDownload) {
			lattice.showToast(formatPolicyBlockedMessage('files_download', { hostLabel }));
			return;
		}
		try {
			await downloadFsFile(prefix, entry.path, entry.name);
			lattice.showToast(`Downloading ${entry.name}`);
		} catch (err) {
			handlePolicyOrError(err, 'Download failed');
		}
	}

	async function handleDownloadZip(paths: string[], archiveName?: string) {
		if (paths.length === 0) return;
		if (!canDownload) {
			lattice.showToast(formatPolicyBlockedMessage('files_download', { hostLabel }));
			return;
		}
		try {
			lattice.showToast(`Preparing ZIP (${paths.length} item${paths.length === 1 ? '' : 's'})…`);
			await triggerZipDownload(prefix, paths, archiveName);
		} catch (err) {
			handlePolicyOrError(err, 'ZIP download failed');
		}
	}

	async function runUpload(files: File[], targetDir?: string) {
		const dest = targetDir || currentPath;
		if (!dest || files.length === 0) return;
		if (!canUpload) {
			lattice.showToast(formatPolicyBlockedMessage('files_upload', { hostLabel }));
			return;
		}
		uploadAbort?.abort();
		const ctrl = new AbortController();
		uploadAbort = ctrl;
		try {
			const res = await uploadFilesToDir(prefix, dest, files, {
				signal: ctrl.signal,
				onProgress: (p) => {
					uploadProgress = p;
				}
			});
			const folderName = dest.split('/').filter(Boolean).pop() || '/';
			lattice.showToast(
				`Uploaded ${res.uploadedCount} file${res.uploadedCount === 1 ? '' : 's'} to ${folderName}`
			);
			await loadDirectory(currentPath, { silent: true, skipEtag: true });
		} catch (err) {
			if (!ctrl.signal.aborted) {
				handlePolicyOrError(err, 'Upload failed');
			}
		} finally {
			if (uploadAbort === ctrl) {
				uploadAbort = null;
				setTimeout(() => {
					if (!uploadAbort) uploadProgress = null;
				}, 400);
			}
		}
	}

	function promptNewFolder() {
		if (!currentPath) return;
		if (!canModify) {
			lattice.showToast(formatPolicyBlockedMessage('files_write', { hostLabel }));
			return;
		}
		lattice.openPromptDialog({
			title: 'New folder',
			label: 'Folder name',
			placeholder: 'folder-name',
			value: '',
			confirmLabel: 'Create',
			onConfirm: async (name) => {
				try {
					await mkdirFs(prefix, currentPath, name);
					lattice.showToast(`Created folder ${name}`);
					await loadDirectory(currentPath, { silent: true, skipEtag: true });
				} catch (err) {
					handlePolicyOrError(err, 'Failed to create folder');
				}
			}
		});
	}

	function promptRenameEntry(entry: FsEntry) {
		if (!canModify) {
			lattice.showToast(formatPolicyBlockedMessage('files_write', { hostLabel }));
			return;
		}
		lattice.openPromptDialog({
			title: isDirEntry(entry) ? 'Rename folder' : 'Rename file',
			label: 'New name',
			value: entry.name,
			confirmLabel: 'Rename',
			onConfirm: async (next) => {
				try {
					await renameFs(prefix, entry.path, next);
					lattice.showToast(`Renamed to ${next}`);
					await loadDirectory(currentPath, { silent: true, skipEtag: true });
				} catch (err) {
					handlePolicyOrError(err, 'Rename failed');
				}
			}
		});
	}

	function promptDeletePaths(paths: string[], label: string) {
		if (paths.length === 0) return;
		if (!canModify) {
			lattice.showToast(formatPolicyBlockedMessage('files_write', { hostLabel }));
			return;
		}
		lattice.openPromptDialog({
			mode: 'confirm',
			danger: true,
			title: paths.length === 1 ? `Delete ${label}?` : `Delete ${paths.length} items?`,
			label: `Delete ${label}`,
			value: 'confirm',
			description: `This permanently deletes ${paths.length === 1 ? label : `${paths.length} selected items`} on ${hostLabel}.`,
			confirmLabel: 'Delete',
			onConfirm: async () => {
				try {
					const res = await deleteFs(prefix, paths, true);
					explorerStore.update(pane.id, { selectedPaths: [] });
					if (res.errors.length > 0) lattice.showToast(res.errors[0].message);
					else lattice.showToast(`Deleted ${res.deleted.length} item${res.deleted.length === 1 ? '' : 's'}`);
					await loadDirectory(currentPath, { silent: true, skipEtag: true });
				} catch (err) {
					handlePolicyOrError(err, 'Delete failed');
				}
			}
		});
	}

	function copyPathText(text: string) {
		if (typeof navigator !== 'undefined' && navigator.clipboard) {
			void navigator.clipboard.writeText(text).then(
				() => lattice.showToast('Copied path'),
				() => lattice.showToast('Copy failed')
			);
		}
	}

	function handleEntryMenu(entry: FsEntry, e: MouseEvent) {
		openFsEntryMenu(e, entry, {
			canUpload,
			canDownload,
			canModify,
			onOpen: () => navigateTo(entry.path),
			onDownload: () => void handleDownloadFile(entry),
			onDownloadZip: () => void handleDownloadZip([entry.path], `${entry.name}.zip`),
			onInsertPath: () => onInsertPath([entry.path]),
			onCopyPath: () => copyPathText(entry.path),
			onUploadInto: () => {
				uploadDestOverride = entry.path;
				uploadFilesInput?.click();
			},
			onRename: () => promptRenameEntry(entry),
			onDelete: () => promptDeletePaths([entry.path], entry.name),
			onNewFolder: promptNewFolder
		});
	}

	function handleBackgroundMenu(e: MouseEvent) {
		openFsBackgroundMenu(e, currentPath || '/', {
			showHidden: state.showHidden,
			canUpload,
			canModify,
			onNewFolder: promptNewFolder,
			onUploadFiles: () => {
				uploadDestOverride = null;
				uploadFilesInput?.click();
			},
			onUploadFolder: () => {
				uploadDestOverride = null;
				uploadFolderInput?.click();
			},
			onRefresh: () => {
				reloadNonce += 1;
			},
			onToggleHidden: toggleHidden,
			onCopyPath: () => copyPathText(currentPath || '/'),
			onCdHere: () => {
				if (currentPath) {
					onCdInTerminal(currentPath);
					onClose();
				}
			}
		});
	}

	function openMobileMoreMenu(e: MouseEvent) {
		e.stopPropagation();
		const rect = (e.currentTarget as HTMLElement).getBoundingClientRect();
		const toggleId = `explorer-more:${pane.id}`;
		if (lattice.contextMenu?.sourceId === toggleId) {
			lattice.closeContextMenu();
			return;
		}
		lattice.openContextMenu({
			x: rect.right,
			y: rect.bottom + 4,
			title: 'File Explorer',
			subtitle: currentPath || '/',
			sourceId: toggleId,
			items: [
				{
					id: 'mob-fwd',
					label: 'Forward',
					disabled: state.forwardStack.length === 0,
					onSelect: () => explorerStore.goForward(pane.id)
				},
				{ id: 'mob-home', label: 'Home (~)', disabled: !homePath, onSelect: goHome },
				{ id: 'mob-pane-cwd', label: 'Reset to pane directory', onSelect: resetToPaneCwd },
				{ id: 'mob-refresh', label: 'Refresh', onSelect: () => (reloadNonce += 1) },
				{
					id: 'mob-hidden',
					label: state.showHidden ? 'Hide dotfiles' : 'Show hidden files',
					dividerBefore: true,
					onSelect: toggleHidden
				},
				{
					id: 'mob-sort-name',
					label: `Sort by Name ${state.sortBy === 'name' ? (state.sortDir === 'asc' ? '↑' : '↓') : ''}`,
					onSelect: () => setSort('name')
				},
				{
					id: 'mob-sort-mtime',
					label: `Sort by Modified ${state.sortBy === 'mtime' ? (state.sortDir === 'asc' ? '↑' : '↓') : ''}`,
					onSelect: () => setSort('mtime')
				},
				{
					id: 'mob-sort-size',
					label: `Sort by Size ${state.sortBy === 'size' ? (state.sortDir === 'asc' ? '↑' : '↓') : ''}`,
					onSelect: () => setSort('size')
				},
				{
					id: 'mob-upload-folder',
					label: canUpload ? 'Upload folder…' : 'Upload folder (locked)',
					disabled: !canUpload,
					dividerBefore: true,
					onSelect: () => {
						uploadDestOverride = null;
						uploadFolderInput?.click();
					}
				},
				{
					id: 'mob-cd',
					label: 'cd here in terminal',
					onSelect: () => {
						if (currentPath) {
							onCdInTerminal(currentPath);
							onClose();
						}
					}
				}
			]
		});
	}

	function isExternalFileDrag(dt: DataTransfer | null): boolean {
		if (!dt) return false;
		const types = Array.from(dt.types || []);
		if (types.includes('application/x-lattice-fs-path')) return false;
		return types.includes('Files');
	}

	function handleSurfaceDragEnter(e: DragEvent) {
		if (!isExternalFileDrag(e.dataTransfer)) return;
		e.preventDefault();
		surfaceDragDepth++;
	}

	function handleSurfaceDragOver(e: DragEvent) {
		if (!isExternalFileDrag(e.dataTransfer)) return;
		e.preventDefault();
		if (e.dataTransfer) e.dataTransfer.dropEffect = 'copy';
	}

	function handleSurfaceDragLeave(e: DragEvent) {
		if (!isExternalFileDrag(e.dataTransfer)) return;
		surfaceDragDepth = Math.max(0, surfaceDragDepth - 1);
	}

	async function handleSurfaceDrop(e: DragEvent) {
		if (!e.dataTransfer || !isExternalFileDrag(e.dataTransfer)) return;
		e.preventDefault();
		e.stopPropagation();
		surfaceDragDepth = 0;
		folderDropTarget = null;
		const files = await collectDroppedFiles(e.dataTransfer);
		if (files.length > 0) void runUpload(files, currentPath);
	}

	async function handleDropOnDir(dirPath: string, dt: DataTransfer) {
		surfaceDragDepth = 0;
		folderDropTarget = null;
		const files = await collectDroppedFiles(dt);
		if (files.length > 0) void runUpload(files, dirPath);
	}

	function handleKeyDown(e: KeyboardEvent) {
		if (!activeVisible || !focused) return;
		if (lattice.contextMenu || lattice.promptDialog || lattice.paletteOpen) return;
		const target = e.target as HTMLElement | null;
		const inInput = target?.tagName === 'INPUT' || target?.tagName === 'TEXTAREA';

		if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'l') {
			e.preventDefault();
			startPathEdit();
			return;
		}
		if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'f') {
			e.preventDefault();
			searchInputEl?.focus();
			return;
		}
		if (e.key === 'Escape') {
			e.preventDefault();
			e.stopPropagation();
			if (pathEditing) pathEditing = false;
			else if (state.searchQuery) explorerStore.update(pane.id, { searchQuery: '' });
			else if (selectionActive) explorerStore.update(pane.id, { selectedPaths: [] });
			else onClose();
			return;
		}
		if (inInput) return;
		if (e.key === 'Backspace') {
			e.preventDefault();
			goUp();
		} else if (e.key === '.' && (e.ctrlKey || e.metaKey)) {
			e.preventDefault();
			toggleHidden();
		}
	}

	function handlePaste(e: ClipboardEvent) {
		if (e.defaultPrevented || !activeVisible || !focused || !e.clipboardData) return;
		const target = e.target as HTMLElement | null;
		if (target?.tagName === 'INPUT' || target?.tagName === 'TEXTAREA') return;
		const files = extractClipboardFiles(e.clipboardData);
		if (shouldPreferClipboardFiles(e.clipboardData, files) && files.length > 0) {
			e.preventDefault();
			void runUpload(files, currentPath);
		}
	}
</script>

<svelte:window onkeydown={handleKeyDown} onpaste={handlePaste} />

<div
	role="region"
	aria-label="Remote file explorer"
	aria-hidden={!open}
	data-file-explorer={pane.id}
	data-explorer-open={open ? 'true' : 'false'}
	data-explorer-path={currentPath}
	style={open ? 'contain: strict;' : 'visibility: hidden; pointer-events: none; contain: strict;'}
	ondragenter={handleSurfaceDragEnter}
	ondragover={handleSurfaceDragOver}
	ondragleave={handleSurfaceDragLeave}
	ondrop={handleSurfaceDrop}
	class="absolute inset-0 z-20 flex flex-col overflow-hidden bg-canvas text-ink"
>
	<!-- Hidden file/folder upload pickers -->
	<input
		bind:this={uploadFilesInput}
		type="file"
		multiple
		class="hidden"
		data-explorer-upload-input
		onchange={(e) => {
			const input = e.currentTarget as HTMLInputElement;
			const picked = Array.from(input.files || []);
			const dest = uploadDestOverride || currentPath;
			uploadDestOverride = null;
			input.value = '';
			if (picked.length > 0) void runUpload(picked, dest);
		}}
	/>
	<input
		bind:this={uploadFolderInput}
		type="file"
		multiple
		webkitdirectory
		class="hidden"
		data-explorer-upload-folder-input
		onchange={(e) => {
			const input = e.currentTarget as HTMLInputElement;
			const picked = Array.from(input.files || []);
			const dest = uploadDestOverride || currentPath;
			uploadDestOverride = null;
			input.value = '';
			if (picked.length > 0) void runUpload(picked, dest);
		}}
	/>

	<!-- Row 1: Navigation + Editable Breadcrumb Bar + Close -->
	<div
		class="flex h-10 shrink-0 items-center gap-1 border-b border-border-subtle bg-panel px-2 sm:h-9 sm:px-2.5"
	>
		<button
			type="button"
			disabled={state.backStack.length === 0}
			onclick={() => explorerStore.goBack(pane.id)}
			data-explorer-back
			title="Back"
			aria-label="Go back"
			class="flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-30 sm:h-6 sm:w-6"
		>
			<ArrowLeft class="h-3.5 w-3.5" />
		</button>
		<button
			type="button"
			disabled={state.forwardStack.length === 0}
			onclick={() => explorerStore.goForward(pane.id)}
			data-explorer-forward
			title="Forward"
			aria-label="Go forward"
			class="hidden h-6 w-6 shrink-0 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-30 sm:flex"
		>
			<ArrowRight class="h-3.5 w-3.5" />
		</button>
		<button
			type="button"
			disabled={!parentPath}
			onclick={goUp}
			data-explorer-up
			title="Parent folder (Backspace)"
			aria-label="Go up one folder"
			class="flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-30 sm:h-6 sm:w-6"
		>
			<ArrowUp class="h-3.5 w-3.5" />
		</button>
		<button
			type="button"
			disabled={!homePath}
			onclick={goHome}
			data-explorer-home
			title="Home (~)"
			aria-label="Go to home directory"
			class="hidden h-6 w-6 shrink-0 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink disabled:opacity-30 sm:flex"
		>
			<House class="h-3.5 w-3.5" />
		</button>
		<button
			type="button"
			onclick={() => {
				reloadNonce += 1;
			}}
			data-explorer-refresh
			title="Refresh"
			aria-label="Refresh directory"
			class="hidden h-6 w-6 shrink-0 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink sm:flex"
		>
			<RefreshCw class="h-3.5 w-3.5 {loading ? 'animate-spin' : ''}" />
		</button>

		{#if pathEditing}
			<form onsubmit={submitPathEdit} class="flex min-w-0 flex-1 items-center">
				<input
					bind:this={pathInputEl}
					type="text"
					bind:value={pathInputValue}
					onblur={() => (pathEditing = false)}
					aria-label="Directory path"
					data-explorer-path-input
					class="h-7 w-full rounded border border-border-strong bg-canvas px-2 font-mono text-[11px] text-ink focus:border-ink-muted focus:outline-none sm:h-6"
				/>
			</form>
		{:else}
			<div
				bind:this={breadcrumbEl}
				role="presentation"
				ondblclick={startPathEdit}
				onclick={(e) => {
					if (e.target === e.currentTarget) startPathEdit();
				}}
				data-explorer-breadcrumbs
				title="Click empty space or press {shortcutEditPath} to edit path"
				class="flex h-7 min-w-0 flex-1 cursor-text items-center gap-0.5 overflow-x-auto rounded border border-border-subtle bg-canvas/70 px-1.5 font-mono text-[11px] whitespace-nowrap sm:h-6"
			>
				{#each breadcrumbs as seg, i (seg.path)}
					{#if i > 0}
						<ChevronRight class="h-3 w-3 shrink-0 text-ink-dim" />
					{/if}
					<button
						type="button"
						onpointerenter={() => {
							if (seg.path !== currentPath) scheduleDirPrefetch(seg.path);
						}}
						onclick={(e) => {
							e.stopPropagation();
							navigateTo(seg.path);
						}}
						data-breadcrumb-path={seg.path}
						class="shrink-0 rounded px-1 py-0.5 transition-colors hover:bg-hover hover:text-ink {i ===
						breadcrumbs.length - 1
							? 'font-medium text-ink'
							: 'text-ink-muted'}"
					>
						{seg.label}
					</button>
				{/each}
			</div>
		{/if}

		{#if state.paneBaseDir && currentPath && state.paneBaseDir !== currentPath}
			<button
				type="button"
				onclick={resetToPaneCwd}
				data-explorer-reset-cwd
				title="Jump back to pane directory ({state.paneBaseDir})"
				aria-label="Reset to pane directory"
				class="hidden h-6 shrink-0 items-center gap-1 rounded border border-border-subtle bg-elevated px-1.5 font-mono text-[10px] text-ink-muted hover:bg-hover hover:text-ink md:flex"
			>
				<Terminal class="h-3 w-3" />
				<span>CWD</span>
			</button>
		{/if}

		<button
			type="button"
			onclick={openMobileMoreMenu}
			data-menu-toggle-id="explorer-more:{pane.id}"
			aria-label="More explorer options"
			class="flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink sm:hidden"
		>
			<Ellipsis class="h-4 w-4" />
		</button>

		<button
			type="button"
			onclick={onClose}
			data-explorer-close-btn
			title="Close file explorer (Esc)"
			aria-label="Close file explorer"
			class="flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink sm:h-6 sm:w-6"
		>
			<X class="h-4 w-4 sm:h-3.5 sm:w-3.5" />
		</button>
	</div>

	<!-- Row 2: Filter + View/Sort + Upload/Mkdir -->
	<div
		class="flex h-9 shrink-0 items-center justify-between gap-1.5 border-b border-border-subtle bg-panel/60 px-2 sm:h-8 sm:px-2.5"
	>
		<div class="relative flex min-w-0 flex-1 items-center sm:max-w-[260px]">
			<Search class="pointer-events-none absolute left-2 h-3 w-3 text-ink-dim" />
			<input
				bind:this={searchInputEl}
				type="text"
				value={state.searchQuery}
				oninput={(e) => {
					if (scrollEl) scrollEl.scrollTop = 0;
					scrollTop = 0;
					explorerStore.update(pane.id, { searchQuery: (e.currentTarget as HTMLInputElement).value });
				}}
				placeholder="Filter files…"
				aria-label="Filter files in current folder"
				data-explorer-search
				class="h-7 w-full rounded border border-border-subtle bg-canvas/80 pr-6 pl-6 text-[11px] text-ink placeholder:text-ink-dim focus:border-border-strong focus:outline-none sm:h-6"
			/>
			{#if state.searchQuery}
				<button
					type="button"
					onclick={() => explorerStore.update(pane.id, { searchQuery: '' })}
					aria-label="Clear filter"
					class="absolute right-1.5 text-ink-dim hover:text-ink"
				>
					<X class="h-3 w-3" />
				</button>
			{/if}
		</div>

		<div class="flex shrink-0 items-center gap-1">
			<button
				type="button"
				onclick={toggleHidden}
				data-explorer-hidden-toggle
				title={state.showHidden ? `Hide dotfiles (${shortcutToggleHidden})` : `Show hidden files (${shortcutToggleHidden})`}
				aria-label="Toggle hidden files"
				aria-pressed={state.showHidden}
				class="hidden h-6 items-center gap-1 rounded px-1.5 text-[11px] transition-colors sm:flex {state.showHidden
					? 'bg-elevated text-ink ring-1 ring-inset ring-border-strong'
					: 'text-ink-muted hover:bg-hover hover:text-ink'}"
			>
				{#if state.showHidden}
					<Eye class="h-3 w-3" />
				{:else}
					<EyeOff class="h-3 w-3" />
				{/if}
				<span class="font-mono text-[10px]">.*</span>
			</button>

			<button
				type="button"
				onclick={toggleViewMode}
				data-explorer-view-toggle
				title={state.viewMode === 'list' ? 'Switch to grid view' : 'Switch to list view'}
				aria-label="Toggle list or grid view"
				class="flex h-7 w-7 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink sm:h-6 sm:w-6"
			>
				{#if state.viewMode === 'list'}
					<LayoutGrid class="h-3.5 w-3.5" />
				{:else}
					<List class="h-3.5 w-3.5" />
				{/if}
			</button>

			<span class="hidden h-3.5 w-px bg-border-subtle sm:block"></span>

			<button
				type="button"
				disabled={!canUpload}
				onclick={() => {
					if (!canUpload) {
						lattice.showToast(formatPolicyBlockedMessage('files_upload', { hostLabel }));
						return;
					}
					uploadDestOverride = null;
					uploadFilesInput?.click();
				}}
				data-explorer-upload-btn
				data-policy-locked={!canUpload ? 'files_upload' : undefined}
				title={canUpload
					? 'Upload files to current folder'
					: `Uploads locked on ${hostLabel} (files_upload=off)`}
				class="flex h-7 items-center gap-1 rounded border border-border-strong bg-elevated px-2 text-[11px] font-medium text-ink transition-colors hover:bg-hover disabled:cursor-not-allowed disabled:opacity-45 sm:h-6"
			>
				{#if canUpload}
					<Upload class="h-3 w-3" />
				{:else}
					<Lock class="h-3 w-3" />
				{/if}
				<span>Upload</span>
			</button>

			<button
				type="button"
				disabled={!canUpload}
				onclick={() => {
					if (!canUpload) {
						lattice.showToast(formatPolicyBlockedMessage('files_upload', { hostLabel }));
						return;
					}
					uploadDestOverride = null;
					uploadFolderInput?.click();
				}}
				data-explorer-upload-folder-btn
				data-policy-locked={!canUpload ? 'files_upload' : undefined}
				title={canUpload
					? 'Upload entire folder'
					: `Folder uploads locked on ${hostLabel} (files_upload=off)`}
				aria-label="Upload folder"
				class="hidden h-6 w-6 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink disabled:cursor-not-allowed disabled:opacity-35 sm:flex"
			>
				<FolderUp class="h-3.5 w-3.5" />
			</button>

			<button
				type="button"
				disabled={!canModify}
				onclick={promptNewFolder}
				data-explorer-mkdir-btn
				data-policy-locked={!canModify ? 'files_write' : undefined}
				title={canModify
					? 'New folder'
					: `File modifications locked on ${hostLabel} (files_write=off)`}
				aria-label="New folder"
				class="flex h-7 w-7 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink disabled:cursor-not-allowed disabled:opacity-35 sm:h-6 sm:w-6"
			>
				<FolderPlus class="h-3.5 w-3.5" />
			</button>
		</div>
	</div>

	<!-- Directional File Transfer / Explorer Policy Lock Strip -->
	{#if filePolicy.lockedKeys.length > 0}
		<div
			data-explorer-policy-banner
			class="flex shrink-0 flex-wrap items-center gap-1.5 border-b border-status-warn/35 bg-status-warn/10 px-2.5 py-1 text-[10.5px] text-status-warn"
		>
			<Lock class="h-3 w-3 shrink-0" />
			<span class="font-medium">Policy lock on {hostLabel}:</span>
			{#if !canUpload}
				<span
					data-policy-lock-pill="files_upload"
					class="rounded border border-status-warn/45 bg-canvas/80 px-1.5 py-0.2 font-mono text-[10px]"
				>
					Uploads OFF (files_upload)
				</span>
			{/if}
			{#if !canDownload}
				<span
					data-policy-lock-pill="files_download"
					class="rounded border border-status-warn/45 bg-canvas/80 px-1.5 py-0.2 font-mono text-[10px]"
				>
					Downloads OFF (files_download)
				</span>
			{/if}
			{#if !canModify}
				<span
					data-policy-lock-pill="files_write"
					class="rounded border border-status-warn/45 bg-canvas/80 px-1.5 py-0.2 font-mono text-[10px]"
				>
					Read-only (files_write)
				</span>
			{/if}
			{#if !canBrowse}
				<span
					data-policy-lock-pill="files_read"
					class="rounded border border-status-warn/45 bg-canvas/80 px-1.5 py-0.2 font-mono text-[10px]"
				>
					Browse OFF (files_read)
				</span>
			{/if}
		</div>
	{/if}

	<!-- Selection Action Bar -->
	{#if selectionActive}
		<div
			data-explorer-selection-bar
			class="flex h-8 shrink-0 items-center justify-between gap-2 border-b border-border-subtle bg-elevated px-2.5 text-[11px]"
		>
			<div class="flex min-w-0 items-center gap-2">
				<span class="font-medium text-ink">{state.selectedPaths.length} selected</span>
				{#if selectedBytes > 0}
					<span class="font-mono text-[10px] text-ink-muted">{formatBytes(selectedBytes)}</span>
				{/if}
			</div>
			<div class="flex shrink-0 items-center gap-1">
				<button
					type="button"
					disabled={!canDownload}
					onclick={() => void handleDownloadZip(state.selectedPaths, 'lattice-selection.zip')}
					data-explorer-download-selected
					title={canDownload ? 'Download selected as ZIP' : `Downloads locked on ${hostLabel} (files_download=off)`}
					class="flex h-6 items-center gap-1 rounded border border-border-strong bg-panel px-2 text-[11px] font-medium text-ink hover:bg-hover disabled:cursor-not-allowed disabled:opacity-40"
				>
					{#if canDownload}
						<Archive class="h-3 w-3" />
					{:else}
						<Lock class="h-3 w-3" />
					{/if}
					<span>ZIP</span>
				</button>
				<button
					type="button"
					onclick={() => {
						onInsertPath(state.selectedPaths);
						explorerStore.update(pane.id, { selectedPaths: [] });
					}}
					class="hidden h-6 items-center gap-1 rounded border border-border-subtle bg-panel px-2 text-[11px] text-ink-muted hover:bg-hover hover:text-ink sm:flex"
				>
					<CornerDownLeft class="h-3 w-3" />
					<span>Terminal</span>
				</button>
				<button
					type="button"
					disabled={!canModify}
					onclick={() => promptDeletePaths(state.selectedPaths, `${state.selectedPaths.length} items`)}
					title={canModify ? 'Delete selected items' : `Modifications locked on ${hostLabel} (files_write=off)`}
					class="flex h-6 items-center gap-1 rounded border border-border-subtle bg-panel px-2 text-[11px] text-ink-muted hover:bg-hover hover:text-ink disabled:cursor-not-allowed disabled:opacity-40"
				>
					<Trash2 class="h-3 w-3" />
					<span class="hidden sm:inline">Delete</span>
				</button>
				<button
					type="button"
					onclick={() => explorerStore.update(pane.id, { selectedPaths: [] })}
					aria-label="Clear selection"
					class="flex h-6 w-6 items-center justify-center rounded text-ink-muted hover:bg-hover hover:text-ink"
				>
					<X class="h-3.5 w-3.5" />
				</button>
			</div>
		</div>
	{/if}

	<!-- Upload Progress Strip -->
	{#if uploadProgress}
		<div
			data-explorer-upload-progress
			class="flex shrink-0 items-center gap-2 border-b border-border-subtle bg-elevated/90 px-3 py-1.5 text-[11px]"
		>
			<Loader2 class="h-3.5 w-3.5 shrink-0 animate-spin text-ink-muted" />
			<div class="flex min-w-0 flex-1 flex-col gap-1">
				<div class="flex items-center justify-between gap-2">
					<span class="truncate text-ink">{uploadProgress.currentName}</span>
					<span class="shrink-0 font-mono text-[10px] text-ink-muted">{uploadProgress.percent}%</span>
				</div>
				<div class="h-1 w-full overflow-hidden rounded-full bg-border-subtle">
					<div
						class="h-full rounded-full bg-ink transition-[width] duration-150"
						style="width: {uploadProgress.percent}%"
					></div>
				</div>
			</div>
			<button
				type="button"
				onclick={() => uploadAbort?.abort()}
				title="Cancel upload"
				aria-label="Cancel upload"
				class="flex h-6 w-6 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
			>
				<X class="h-3.5 w-3.5" />
			</button>
		</div>
	{/if}

	<!-- Virtualized Scrollable Body -->
	<div
		bind:this={scrollEl}
		role="presentation"
		onscroll={(e) => {
			scrollTop = (e.currentTarget as HTMLDivElement).scrollTop;
		}}
		oncontextmenu={(e) => {
			if (e.target === e.currentTarget) handleBackgroundMenu(e);
		}}
		class="relative min-h-0 flex-1 overflow-y-auto overscroll-contain"
		style="-webkit-overflow-scrolling: touch;"
	>
		{#if errorMsg}
			<div class="flex h-full flex-col items-center justify-center gap-3 p-6 text-center">
				<AlertCircle class="h-7 w-7 text-ink-muted" />
				<div class="flex flex-col gap-1">
					<p class="text-xs font-medium text-ink">{errorMsg}</p>
					<p class="font-mono text-[11px] text-ink-dim">{currentPath}</p>
				</div>
				<div class="flex flex-wrap items-center justify-center gap-2">
					{#if errorParent}
						<button
							type="button"
							onclick={() => errorParent && navigateTo(errorParent)}
							class="rounded border border-border-strong bg-elevated px-3 py-1.5 text-xs text-ink hover:bg-hover"
						>
							Go up
						</button>
					{/if}
					<button
						type="button"
						onclick={resetToPaneCwd}
						class="rounded border border-border-subtle bg-panel px-3 py-1.5 text-xs text-ink-muted hover:bg-hover hover:text-ink"
					>
						Reset to pane directory
					</button>
				</div>
			</div>
		{:else if loading && entries.length === 0}
			<div class="flex h-full items-center justify-center gap-2 text-xs text-ink-muted">
				<Loader2 class="h-4 w-4 animate-spin" />
				<span>Loading directory…</span>
			</div>
		{:else if state.viewMode === 'list'}
			<!-- Sticky Sort Header -->
			<div
				class="sticky top-0 z-10 hidden h-7 items-center gap-2 border-b border-border-subtle bg-panel/95 px-3 text-[10px] font-semibold tracking-wider text-ink-dim uppercase sm:flex"
			>
				<button
					type="button"
					onclick={toggleSelectAll}
					aria-label="Select all"
					class="flex h-4 w-4 shrink-0 items-center justify-center rounded border {selectionActive &&
					state.selectedPaths.length === filteredAndSorted.length &&
					filteredAndSorted.length > 0
						? 'border-ink bg-ink text-canvas'
						: 'border-border-strong bg-transparent hover:border-ink-muted'}"
				>
					{#if selectionActive && state.selectedPaths.length === filteredAndSorted.length && filteredAndSorted.length > 0}
						<span class="h-1.5 w-1.5 rounded-xs bg-canvas"></span>
					{/if}
				</button>
				<span class="w-4 shrink-0"></span>
				<button
					type="button"
					onclick={() => setSort('name')}
					class="flex min-w-0 flex-1 items-center gap-1 text-left hover:text-ink"
				>
					<span>Name</span>
					{#if state.sortBy === 'name'}
						{#if state.sortDir === 'asc'}
							<ArrowUp class="h-2.5 w-2.5" />
						{:else}
							<ArrowDown class="h-2.5 w-2.5" />
						{/if}
					{/if}
				</button>
				<button
					type="button"
					onclick={() => setSort('size')}
					class="flex w-20 shrink-0 items-center justify-end gap-1 hover:text-ink"
				>
					<span>Size</span>
					{#if state.sortBy === 'size'}
						{#if state.sortDir === 'asc'}
							<ArrowUp class="h-2.5 w-2.5" />
						{:else}
							<ArrowDown class="h-2.5 w-2.5" />
						{/if}
					{/if}
				</button>
				<button
					type="button"
					onclick={() => setSort('mtime')}
					class="hidden w-24 shrink-0 items-center justify-end gap-1 hover:text-ink md:flex"
				>
					<span>Modified</span>
					{#if state.sortBy === 'mtime'}
						{#if state.sortDir === 'asc'}
							<ArrowUp class="h-2.5 w-2.5" />
						{:else}
							<ArrowDown class="h-2.5 w-2.5" />
						{/if}
					{/if}
				</button>
				<span class="hidden w-24 shrink-0 text-right lg:block">Perms</span>
				<span class="w-6 shrink-0"></span>
			</div>

			<!-- Parent directory `..` shortcut -->
			{#if parentPath && !state.searchQuery}
				<div
					role="button"
					tabindex="0"
					data-explorer-parent-row
					onclick={goUp}
					onkeydown={(e) => {
						if (e.key === 'Enter') goUp();
					}}
					ondragover={(e) => {
						if (!isExternalFileDrag(e.dataTransfer)) return;
						e.preventDefault();
						e.stopPropagation();
						folderDropTarget = parentPath;
					}}
					ondragleave={() => {
						if (folderDropTarget === parentPath) folderDropTarget = null;
					}}
					ondrop={(e) => {
						if (!parentPath || !e.dataTransfer || !isExternalFileDrag(e.dataTransfer)) return;
						e.preventDefault();
						e.stopPropagation();
						void handleDropOnDir(parentPath, e.dataTransfer);
					}}
					class="flex h-9 cursor-pointer items-center gap-2 border-b border-border-subtle/50 px-2.5 text-xs text-ink-muted hover:bg-hover/75 hover:text-ink sm:h-8 sm:px-3 {folderDropTarget ===
					parentPath
						? 'bg-elevated ring-2 ring-inset ring-ink-muted'
						: ''}"
				>
					<span class="w-4 shrink-0"></span>
					<Folder class="h-4 w-4 shrink-0 text-ink-muted" />
					<span class="font-mono text-xs">..</span>
					{#if folderDropTarget === parentPath}
						<span class="ml-auto rounded bg-panel px-1.5 py-0.5 font-mono text-[10px] text-ink">
							Upload to parent
						</span>
					{/if}
				</div>
			{/if}

			{#if filteredAndSorted.length === 0}
				<div class="flex flex-col items-center justify-center gap-2 py-12 text-center text-xs text-ink-dim">
					<FolderInput class="h-6 w-6 opacity-50" />
					<span>{state.searchQuery ? 'No matching files' : 'This folder is empty'}</span>
				</div>
			{:else}
				<!-- Virtualized Windowed List Rows (~25-35 DOM rows max!) -->
				<div style="padding-top: {listWindow.padTop}px; padding-bottom: {listWindow.padBottom}px;">
					{#each listWindow.items as entry (entry.path)}
						{@const dirLike = isDirEntry(entry)}
						{@const iconDesc = resolveFileIcon(entry)}
						{@const IconComp = iconDesc.icon}
						{@const isSelected = selectedSet.has(entry.path)}
						{@const isHovered = hoveredPath === entry.path}
						{@const isDrop = folderDropTarget === entry.path}
						<div
							role="row"
							tabindex="0"
							draggable="true"
							data-explorer-entry={entry.name}
							data-entry-kind={entry.kind}
							data-entry-selected={isSelected ? 'true' : 'false'}
							style="height: {listRowH}px;"
							onpointerenter={() => {
								hoveredPath = entry.path;
								if (dirLike) scheduleDirPrefetch(entry.path);
							}}
							onpointerleave={() => {
								if (hoveredPath === entry.path) hoveredPath = null;
							}}
							onclick={(e) => handleEntryClick(entry, e)}
							onkeydown={(e) => {
								if (e.key === 'Enter') {
									e.preventDefault();
									if (dirLike) navigateTo(entry.path);
									else handleDownloadFile(entry);
								}
							}}
							oncontextmenu={(e) => handleEntryMenu(entry, e)}
							ondragstart={(e) => handleEntryDragStart(entry, e)}
							ondragover={(e) => {
								if (!dirLike || !isExternalFileDrag(e.dataTransfer)) return;
								e.preventDefault();
								e.stopPropagation();
								if (e.dataTransfer) e.dataTransfer.dropEffect = 'copy';
								folderDropTarget = entry.path;
							}}
							ondragleave={(e) => {
								if (!dirLike) return;
								const rel = e.relatedTarget as Node | null;
								if (rel && (e.currentTarget as HTMLElement).contains(rel)) return;
								if (folderDropTarget === entry.path) folderDropTarget = null;
							}}
							ondrop={(e) => {
								if (!dirLike || !e.dataTransfer || !isExternalFileDrag(e.dataTransfer)) return;
								e.preventDefault();
								e.stopPropagation();
								void handleDropOnDir(entry.path, e.dataTransfer);
							}}
							title={entry.symlinkTarget
								? `${entry.name} -> ${entry.symlinkTarget} (${iconDesc.category})`
								: `${entry.name} · ${iconDesc.category}`}
							class="relative flex cursor-pointer items-center gap-2 border-b border-border-subtle/40 px-2.5 text-xs select-none sm:px-3 {isDrop
								? 'bg-elevated ring-2 ring-inset ring-ink-muted'
								: isSelected
									? 'bg-elevated/90 text-ink'
									: isHovered
										? 'bg-hover/75 text-ink'
										: 'text-ink'}"
						>
							<!-- Selection checkbox (rendered only when selected/active/hovered to minimize DOM) -->
							<button
								type="button"
								data-entry-checkbox={entry.name}
								onclick={(e) => {
									e.stopPropagation();
									toggleSelect(entry, e);
								}}
								aria-label={isSelected ? `Deselect ${entry.name}` : `Select ${entry.name}`}
								aria-pressed={isSelected}
								class="flex h-4 w-4 shrink-0 items-center justify-center rounded border {isSelected
									? 'border-ink bg-ink text-canvas opacity-100'
									: selectionActive || isHovered
										? 'border-border-strong bg-transparent opacity-100 hover:border-ink-muted'
										: 'border-transparent bg-transparent opacity-0'}"
							>
								{#if isSelected}
									<Check class="h-3 w-3 stroke-[2.5]" />
								{/if}
							</button>

							<!-- Monochrome File-Type Icon -->
							<IconComp
								class="h-4 w-4 shrink-0 {iconDesc.colorClass} {entry.isHidden ? 'opacity-60' : ''}"
							/>

							<!-- Name (+ compact meta on mobile) -->
							<div class="flex min-w-0 flex-1 flex-col sm:flex-row sm:items-center sm:gap-1.5">
								<div class="flex min-w-0 items-center gap-1">
									<span
										class="truncate font-medium {entry.isHidden ? 'text-ink-muted' : 'text-ink'} {entry.kind ===
										'broken_symlink'
											? 'line-through opacity-55'
											: ''}"
									>
										{entry.name}
									</span>
									{#if entry.isSymlink}
										<Link2 class="h-2.5 w-2.5 shrink-0 text-ink-dim" />
									{/if}
								</div>
								{#if lattice.isMobile}
									<span class="truncate font-mono text-[10px] text-ink-dim">
										{dirLike ? iconDesc.category : formatBytes(entry.size)} · {formatRelativeTime(
											entry.mtimeMs
										)}
									</span>
								{/if}
							</div>

							{#if isDrop}
								<span
									class="shrink-0 rounded border border-border-strong bg-panel px-1.5 py-0.5 font-mono text-[10px] text-ink"
								>
									Upload into {entry.name}/
								</span>
							{:else}
								<!-- Hover quick actions (mounted ONLY on the single hovered row = zero idle DOM overhead!) -->
								{#if isHovered && !lattice.isMobile}
									<div class="flex shrink-0 items-center gap-0.5">
										{#if dirLike}
											<button
												type="button"
												disabled={!canDownload}
												onclick={(e) => {
													e.stopPropagation();
													void handleDownloadZip([entry.path], `${entry.name}.zip`);
												}}
												title={canDownload ? 'Download folder as ZIP' : `Downloads locked on ${hostLabel} (files_download=off)`}
												aria-label="Download {entry.name} as ZIP"
												class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-elevated hover:text-ink disabled:cursor-not-allowed disabled:opacity-35"
											>
												<Archive class="h-3.5 w-3.5" />
											</button>
										{:else}
											<button
												type="button"
												disabled={!canDownload}
												onclick={(e) => {
													e.stopPropagation();
													void handleDownloadFile(entry);
												}}
												title={canDownload ? 'Download file' : `Downloads locked on ${hostLabel} (files_download=off)`}
												aria-label="Download {entry.name}"
												class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-elevated hover:text-ink disabled:cursor-not-allowed disabled:opacity-35"
											>
												{#if canDownload}
													<Download class="h-3.5 w-3.5" />
												{:else}
													<Lock class="h-3 w-3" />
												{/if}
											</button>
										{/if}
										<button
											type="button"
											onclick={(e) => {
												e.stopPropagation();
												onInsertPath([entry.path]);
											}}
											title="Insert path into terminal"
											aria-label="Insert {entry.name} path into terminal"
											class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-elevated hover:text-ink"
										>
											<CornerDownLeft class="h-3.5 w-3.5" />
										</button>
									</div>
								{/if}

								<span class="hidden w-20 shrink-0 text-right font-mono text-[11px] text-ink-muted sm:block">
									{dirLike ? '—' : formatBytes(entry.size)}
								</span>
								<span class="hidden w-24 shrink-0 text-right font-mono text-[11px] text-ink-dim md:block">
									{formatRelativeTime(entry.mtimeMs)}
								</span>
								<span class="hidden w-24 shrink-0 text-right font-mono text-[10px] text-ink-dim lg:block">
									{entry.permissions}
								</span>

								{#if lattice.isMobile || isHovered}
									<button
										type="button"
										data-entry-menu={entry.name}
										onclick={(e) => {
											e.stopPropagation();
											handleEntryMenu(entry, e);
										}}
										aria-label="Actions for {entry.name}"
										title="Actions"
										class="flex h-7 w-7 shrink-0 items-center justify-center rounded text-ink-dim hover:bg-elevated hover:text-ink sm:h-6 sm:w-6"
									>
										<Ellipsis class="h-3.5 w-3.5" />
									</button>
								{:else}
									<span class="hidden w-6 shrink-0 sm:block"></span>
								{/if}
							{/if}
						</div>
					{/each}
				</div>
			{/if}
		{:else}
			<!-- Virtualized Grid View -->
			{#if filteredAndSorted.length === 0}
				<div class="flex flex-col items-center justify-center gap-2 py-12 text-center text-xs text-ink-dim">
					<FolderInput class="h-6 w-6 opacity-50" />
					<span>{state.searchQuery ? 'No matching files' : 'This folder is empty'}</span>
				</div>
			{:else}
				<div
					class="grid gap-2 p-2.5"
					style="grid-template-columns: repeat({gridCols}, minmax(0, 1fr)); padding-top: {gridWindow.padTop +
						10}px; padding-bottom: {gridWindow.padBottom + 10}px;"
				>
					{#each gridWindow.items as entry (entry.path)}
						{@const dirLike = isDirEntry(entry)}
						{@const iconDesc = resolveFileIcon(entry)}
						{@const IconComp = iconDesc.icon}
						{@const isSelected = selectedSet.has(entry.path)}
						{@const isHovered = hoveredPath === entry.path}
						{@const isDrop = folderDropTarget === entry.path}
						<div
							role="button"
							tabindex="0"
							draggable="true"
							data-explorer-entry={entry.name}
							data-entry-kind={entry.kind}
							data-entry-selected={isSelected ? 'true' : 'false'}
							style="height: {GRID_ROW_H}px;"
							onpointerenter={() => {
								hoveredPath = entry.path;
								if (dirLike) scheduleDirPrefetch(entry.path);
							}}
							onpointerleave={() => {
								if (hoveredPath === entry.path) hoveredPath = null;
							}}
							onclick={(e) => handleEntryClick(entry, e)}
							onkeydown={(e) => {
								if (e.key === 'Enter') {
									e.preventDefault();
									if (dirLike) navigateTo(entry.path);
									else handleDownloadFile(entry);
								}
							}}
							oncontextmenu={(e) => handleEntryMenu(entry, e)}
							ondragstart={(e) => handleEntryDragStart(entry, e)}
							ondragover={(e) => {
								if (!dirLike || !isExternalFileDrag(e.dataTransfer)) return;
								e.preventDefault();
								e.stopPropagation();
								folderDropTarget = entry.path;
							}}
							ondragleave={(e) => {
								if (!dirLike) return;
								const rel = e.relatedTarget as Node | null;
								if (rel && (e.currentTarget as HTMLElement).contains(rel)) return;
								if (folderDropTarget === entry.path) folderDropTarget = null;
							}}
							ondrop={(e) => {
								if (!dirLike || !e.dataTransfer || !isExternalFileDrag(e.dataTransfer)) return;
								e.preventDefault();
								e.stopPropagation();
								void handleDropOnDir(entry.path, e.dataTransfer);
							}}
							title={`${entry.name} · ${iconDesc.category}`}
							class="relative flex cursor-pointer flex-col items-center justify-center gap-1 rounded-lg border px-2 py-2 text-center select-none {isDrop
								? 'border-ink-muted bg-elevated ring-2 ring-ink-muted'
								: isSelected
									? 'border-border-strong bg-elevated text-ink'
									: isHovered
										? 'border-border-strong bg-hover/70 text-ink'
										: 'border-border-subtle/70 bg-panel/40 text-ink'}"
						>
							{#if isSelected || selectionActive || isHovered}
								<button
									type="button"
									data-entry-checkbox={entry.name}
									onclick={(e) => {
										e.stopPropagation();
										toggleSelect(entry, e);
									}}
									aria-label={isSelected ? `Deselect ${entry.name}` : `Select ${entry.name}`}
									class="absolute top-1.5 left-1.5 flex h-4 w-4 items-center justify-center rounded border {isSelected
										? 'border-ink bg-ink text-canvas'
										: 'border-border-strong bg-canvas/80'}"
								>
									{#if isSelected}
										<Check class="h-3 w-3 stroke-[2.5]" />
									{/if}
								</button>
							{/if}

							{#if lattice.isMobile || isHovered}
								<button
									type="button"
									data-entry-menu={entry.name}
									onclick={(e) => {
										e.stopPropagation();
										handleEntryMenu(entry, e);
									}}
									aria-label="Actions for {entry.name}"
									class="absolute top-1.5 right-1.5 flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-elevated hover:text-ink"
								>
									<Ellipsis class="h-3.5 w-3.5" />
								</button>
							{/if}

							<div class="flex h-8 w-8 items-center justify-center rounded-md bg-canvas/70">
								<IconComp class="h-5 w-5 {iconDesc.colorClass} {entry.isHidden ? 'opacity-60' : ''}" />
							</div>
							<span class="line-clamp-2 w-full break-all text-[11px] font-medium leading-tight text-ink">
								{entry.name}
							</span>
							<span class="font-mono text-[10px] text-ink-dim">
								{dirLike ? iconDesc.category : formatBytes(entry.size)}
							</span>
						</div>
					{/each}
				</div>
			{/if}
		{/if}

		<!-- Drag-and-drop upload overlay -->
		{#if surfaceDragDepth > 0 && !folderDropTarget}
			<div
				data-explorer-drop-overlay
				class="pointer-events-none absolute inset-2 z-30 flex flex-col items-center justify-center gap-2 rounded-lg border-2 border-dashed bg-canvas/90 backdrop-blur-xs {canUpload
					? 'border-border-strong'
					: 'border-status-warn/60'}"
			>
				{#if canUpload}
					<Upload class="h-7 w-7 text-ink" />
					<p class="text-xs font-medium text-ink">
						Drop files or folders to upload into
						<span class="font-mono">{currentPath.split('/').filter(Boolean).pop() || '/'}/</span>
					</p>
				{:else}
					<Lock class="h-7 w-7 text-status-warn" />
					<p class="text-xs font-medium text-status-warn">
						Uploads locked on {hostLabel} (<span class="font-mono">files_upload=off</span>)
					</p>
				{/if}
			</div>
		{/if}
	</div>

	<!-- Compact Monochrome Footer -->
	<div
		class="flex h-7 shrink-0 items-center justify-between gap-2 border-t border-border-subtle bg-panel px-2.5 font-mono text-[10px] text-ink-dim"
	>
		<span class="truncate">
			{summaryCounts.dirs} folder{summaryCounts.dirs === 1 ? '' : 's'}, {summaryCounts.files} file{summaryCounts.files === 1
				? ''
				: 's'}
			{#if summaryCounts.bytes > 0}
				· {formatBytes(summaryCounts.bytes)}
			{/if}
			{#if state.cachedTruncated}
				· showing first {entries.length} of {state.cachedTotalCount}
			{/if}
		</span>
		<span class="hidden shrink-0 sm:inline">
			{#if !canDownload && !canUpload}
				Transfers locked (files_upload / files_download)
			{:else if !canDownload}
				Downloads locked · Drop to upload
			{:else if !canUpload}
				Click file to download · Uploads locked
			{:else}
				Click file to download · Drag out to save · Drop to upload
			{/if}
		</span>
	</div>
</div>
