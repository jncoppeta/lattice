import { SvelteMap } from 'svelte/reactivity';
import type { FsEntry } from '$lib/explorer/fs-client';

export type ExplorerSortField = 'name' | 'size' | 'mtime' | 'type';
export type ExplorerSortDir = 'asc' | 'desc';
export type ExplorerViewMode = 'list' | 'grid';

export interface PaneExplorerState {
	open: boolean;
	/** Persisted path within the active tab. `null` resolves live pane CWD on open/tab-return. */
	path: string | null;
	/** Last resolved pane base CWD so user can jump back in 1 click. */
	paneBaseDir: string | null;
	homePath: string | null;
	backStack: string[];
	forwardStack: string[];
	/** Stale-while-revalidate cache for 0ms reopen inside the same tab. */
	cachedPath: string | null;
	cachedEntries: FsEntry[];
	cachedParent: string | null;
	cachedTotalCount: number;
	cachedTruncated: boolean;
	searchQuery: string;
	selectedPaths: string[];
	showHidden: boolean;
	viewMode: ExplorerViewMode;
	sortBy: ExplorerSortField;
	sortDir: ExplorerSortDir;
}

const PREFS_KEY = 'lattice:explorer-prefs:v1';

interface ExplorerPrefs {
	showHidden: boolean;
	viewMode: ExplorerViewMode;
	sortBy: ExplorerSortField;
	sortDir: ExplorerSortDir;
}

function readPrefs(): ExplorerPrefs {
	const fallback: ExplorerPrefs = {
		showHidden: false,
		viewMode: 'list',
		sortBy: 'name',
		sortDir: 'asc'
	};
	if (typeof window === 'undefined') return fallback;
	try {
		const raw = window.localStorage.getItem(PREFS_KEY);
		if (!raw) return fallback;
		const parsed = JSON.parse(raw);
		return {
			showHidden: Boolean(parsed.showHidden),
			viewMode: parsed.viewMode === 'grid' ? 'grid' : 'list',
			sortBy: ['name', 'size', 'mtime', 'type'].includes(parsed.sortBy) ? parsed.sortBy : 'name',
			sortDir: parsed.sortDir === 'desc' ? 'desc' : 'asc'
		};
	} catch {
		return fallback;
	}
}

function writePrefs(prefs: ExplorerPrefs): void {
	if (typeof window === 'undefined') return;
	try {
		window.localStorage.setItem(PREFS_KEY, JSON.stringify(prefs));
	} catch {
		/* ignore */
	}
}

class ExplorerStore {
	private panes = new SvelteMap<string, PaneExplorerState>();
	private prefs: ExplorerPrefs = readPrefs();

	private createDefault(): PaneExplorerState {
		return {
			open: false,
			path: null,
			paneBaseDir: null,
			homePath: null,
			backStack: [],
			forwardStack: [],
			cachedPath: null,
			cachedEntries: [],
			cachedParent: null,
			cachedTotalCount: 0,
			cachedTruncated: false,
			searchQuery: '',
			selectedPaths: [],
			showHidden: this.prefs.showHidden,
			viewMode: this.prefs.viewMode,
			sortBy: this.prefs.sortBy,
			sortDir: this.prefs.sortDir
		};
	}

	get(paneId: string): PaneExplorerState | undefined {
		return this.panes.get(paneId);
	}

	ensure(paneId: string): PaneExplorerState {
		let st = this.panes.get(paneId);
		if (!st) {
			st = this.createDefault();
			this.panes.set(paneId, st);
		}
		return st;
	}

	isOpen(paneId: string): boolean {
		return Boolean(this.panes.get(paneId)?.open);
	}

	open(paneId: string): void {
		const st = this.ensure(paneId);
		this.panes.set(paneId, { ...st, open: true });
	}

	/**
	 * Close explorer while STAYING on the same tab:
	 * intentionally PRESERVES `path`, `backStack`, `forwardStack`, and `cachedEntries`!
	 */
	close(paneId: string): void {
		const st = this.panes.get(paneId);
		if (!st || !st.open) return;
		this.panes.set(paneId, {
			...st,
			open: false,
			searchQuery: '',
			selectedPaths: []
		});
	}

	toggle(paneId: string): void {
		if (this.isOpen(paneId)) this.close(paneId);
		else this.open(paneId);
	}

	/**
	 * Reset a pane's browsed directory & history when switching AWAY to another tab,
	 * so returning to the original tab ALWAYS resets to the panel's current live CWD!
	 */
	resetPane(paneId: string): void {
		const st = this.panes.get(paneId);
		if (!st) return;
		this.panes.set(paneId, {
			...st,
			path: null,
			paneBaseDir: null,
			backStack: [],
			forwardStack: [],
			cachedPath: null,
			cachedEntries: [],
			cachedParent: null,
			cachedTotalCount: 0,
			cachedTruncated: false,
			searchQuery: '',
			selectedPaths: []
		});
	}

	resetPanes(paneIds: string[]): void {
		for (const id of paneIds) this.resetPane(id);
	}

	clearAll(): void {
		this.panes.clear();
	}

	setLoaded(
		paneId: string,
		data: {
			path: string;
			parent: string | null;
			home: string;
			entries: FsEntry[];
			totalCount: number;
			truncated: boolean;
			isInitialPaneDir?: boolean;
		}
	): void {
		const st = this.ensure(paneId);
		this.panes.set(paneId, {
			...st,
			path: data.path,
			paneBaseDir: data.isInitialPaneDir || !st.paneBaseDir ? data.path : st.paneBaseDir,
			homePath: data.home || st.homePath,
			cachedPath: data.path,
			cachedEntries: data.entries,
			cachedParent: data.parent,
			cachedTotalCount: data.totalCount,
			cachedTruncated: data.truncated
		});
	}

	navigateTo(paneId: string, nextPath: string): void {
		const st = this.ensure(paneId);
		const prev = st.path;
		if (prev === nextPath) return;
		const nextBack = prev ? [...st.backStack.slice(-49), prev] : st.backStack;
		this.panes.set(paneId, {
			...st,
			path: nextPath,
			backStack: nextBack,
			forwardStack: [],
			searchQuery: '',
			selectedPaths: []
		});
	}

	goBack(paneId: string): string | null {
		const st = this.panes.get(paneId);
		if (!st || st.backStack.length === 0) return null;
		const prev = st.backStack[st.backStack.length - 1];
		const nextBack = st.backStack.slice(0, -1);
		const nextForward = st.path ? [st.path, ...st.forwardStack.slice(0, 49)] : st.forwardStack;
		this.panes.set(paneId, {
			...st,
			path: prev,
			backStack: nextBack,
			forwardStack: nextForward,
			searchQuery: '',
			selectedPaths: []
		});
		return prev;
	}

	goForward(paneId: string): string | null {
		const st = this.panes.get(paneId);
		if (!st || st.forwardStack.length === 0) return null;
		const next = st.forwardStack[0];
		const nextForward = st.forwardStack.slice(1);
		const nextBack = st.path ? [...st.backStack.slice(-49), st.path] : st.backStack;
		this.panes.set(paneId, {
			...st,
			path: next,
			backStack: nextBack,
			forwardStack: nextForward,
			searchQuery: '',
			selectedPaths: []
		});
		return next;
	}

	update(paneId: string, patch: Partial<PaneExplorerState>): void {
		const st = this.ensure(paneId);
		const merged = { ...st, ...patch };
		this.panes.set(paneId, merged);
		if (
			patch.showHidden !== undefined ||
			patch.viewMode !== undefined ||
			patch.sortBy !== undefined ||
			patch.sortDir !== undefined
		) {
			this.prefs = {
				showHidden: merged.showHidden,
				viewMode: merged.viewMode,
				sortBy: merged.sortBy,
				sortDir: merged.sortDir
			};
			writePrefs(this.prefs);
		}
	}
}

export const explorerStore = new ExplorerStore();
