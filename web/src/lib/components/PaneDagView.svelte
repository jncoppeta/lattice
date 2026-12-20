<script lang="ts">
	import {
		ArrowDown,
		ArrowRight,
		BadgeCheck,
		Bug,
		Check,
		ClipboardPaste,
		Code2,
		FileSearch,
		GitFork,
		Layers,
		Maximize2,
		Minus,
		Plus,
		Rocket,
		RotateCcw,
		Search,
		Shield,
		Terminal,
		Trash2,
		Upload,
		X
	} from 'lucide-svelte';
	import { openDagCanvasMenu, openDagNodeMenu } from '$lib/components/menus';
	import { copyToClipboard } from '$lib/terminal/clipboard';
	import { lattice } from '$lib/state/lattice.svelte';
	import type { DagTemplateSummary, TaskDag, TaskDagNode } from '$lib/types';

	let {
		seatId,
		paneLabel = '',
		onClose
	}: {
		seatId: string;
		paneLabel?: string;
		onClose: () => void;
	} = $props();

	let selectedNodeId = $state<string | null>(null);
	let orientation = $state<'TB' | 'LR'>('TB');
	let templateMenuOpen = $state(false);
	let inspectorPct = $state(38);
	let resizingInspector = $state(false);
	let loadingTpl = $state<string | null>(null);

	// Scalable machine-scoped DAG library search + Upload/Paste state (loads 10 initially, searches all)
	const DAG_PAGE_SIZE = 10;
	let libQuery = $state('');
	let libTemplates = $state<DagTemplateSummary[]>([]);
	let libTotal = $state(0);
	let libLibraryTotal = $state(0);
	let libHasMore = $state(false);
	let libLoading = $state(false);
	let libInitializedFor = $state('');
	let libSearchTimer: ReturnType<typeof setTimeout> | null = null;
	let libRequestSeq = 0;

	let pasteOpen = $state(false);
	let pasteText = $state('');
	let pasteTitle = $state('');
	let pasteSaveToLib = $state(false);
	let pasteSaveName = $state('');
	let importBusy = $state(false);
	let importError = $state('');
	let dragOverUpload = $state(false);
	let uploadInputEl = $state<HTMLInputElement | null>(null);

	const machineLabel = $derived(lattice.computerLabelForPane(seatId));

	const pastePreview = $derived.by(() => {
		const txt = pasteText.trim();
		if (!txt) return { ok: false, count: 0, title: '', error: '' };
		try {
			if (txt.startsWith('{') || txt.startsWith('[')) {
				const parsed = JSON.parse(txt);
				const arr = Array.isArray(parsed) ? parsed : parsed?.nodes;
				if (!Array.isArray(arr) || arr.length === 0) {
					return { ok: false, count: 0, title: '', error: 'JSON needs a non-empty "nodes" array.' };
				}
				return {
					ok: true,
					count: arr.length,
					title: (!Array.isArray(parsed) && typeof parsed?.title === 'string' ? parsed.title : '') || '',
					error: ''
				};
			}
			const tokens = txt
				.split(/[,;\n]+/)
				.map((s) => s.trim())
				.filter(Boolean);
			if (tokens.length === 0) return { ok: false, count: 0, title: '', error: 'Add at least one step.' };
			return { ok: true, count: tokens.length, title: '', error: '' };
		} catch (err) {
			return {
				ok: false,
				count: 0,
				title: '',
				error: err instanceof Error ? err.message : 'Invalid JSON'
			};
		}
	});

	async function queryDagLibrary(query: string, offset = 0, append = false, refresh = false) {
		const sid = seatId;
		if (!sid || sid === 'pending') return;
		const reqId = ++libRequestSeq;
		libLoading = true;
		try {
			const res = await lattice.searchDagTemplates(sid, {
				query,
				limit: DAG_PAGE_SIZE,
				offset,
				refresh
			});
			if (reqId !== libRequestSeq) return;
			libTemplates = append ? [...libTemplates, ...res.templates] : res.templates;
			libTotal = res.total;
			libLibraryTotal = res.library_total;
			libHasMore = res.has_more;
		} finally {
			if (reqId === libRequestSeq) libLoading = false;
		}
	}

	function loadMoreTemplatesIfNeeded() {
		if (!libHasMore || libLoading) return;
		void queryDagLibrary(libQuery, libTemplates.length, true);
	}

	function handleLibraryScroll(e: Event) {
		const el = e.currentTarget as HTMLElement | null;
		if (!el || !libHasMore || libLoading) return;
		if (el.scrollHeight - el.scrollTop - el.clientHeight < 64) {
			loadMoreTemplatesIfNeeded();
		}
	}

	function bindInfiniteSentinel(el: HTMLElement) {
		if (typeof IntersectionObserver === 'undefined') return;
		const root = el.closest('[data-dag-library-list], [data-dag-popover-list]') as HTMLElement | null;
		const observer = new IntersectionObserver(
			(entries) => {
				if (entries.some((entry) => entry.isIntersecting)) {
					loadMoreTemplatesIfNeeded();
				}
			},
			{ root, rootMargin: '60px' }
		);
		observer.observe(el);
		return () => observer.disconnect();
	}
	function onLibQueryInput(val: string) {
		libQuery = val;
		if (libSearchTimer) clearTimeout(libSearchTimer);
		libSearchTimer = setTimeout(() => {
			libSearchTimer = null;
			void queryDagLibrary(libQuery, 0, false);
		}, 75);
	}

	function triggerUploadPicker() {
		importError = '';
		uploadInputEl?.click();
	}

	async function processUploadedFile(file: File) {
		importError = '';
		importBusy = true;
		try {
			if (file.size > 2 * 1024 * 1024) {
				throw new Error('DAG file is larger than 2 MiB.');
			}
			const text = await file.text();
			const slug = file.name
				.replace(/\.dag\.json$|\.json$/i, '')
				.toLowerCase()
				.replace(/[^a-z0-9._-]+/g, '-')
				.replace(/^-+|-+$/g, '');
			await lattice.importPaneDag(seatId, {
				raw: text,
				filename: file.name,
				save_as: pasteSaveToLib ? (pasteSaveName.trim() || slug) : '',
				load: true
			});
			await lattice.refreshPaneDag(seatId);
			selectedNodeId = null;
			hasManualCamera = false;
			pasteOpen = false;
			templateMenuOpen = false;
			lattice.showToast(`Loaded ${file.name} on ${machineLabel}`);
			if (pasteSaveToLib) {
				void queryDagLibrary(libQuery, 0, false, true);
			}
		} catch (err) {
			importError = err instanceof Error ? err.message : String(err);
		} finally {
			importBusy = false;
		}
	}

	function handleUploadInputChange(e: Event) {
		const input = e.currentTarget as HTMLInputElement;
		const file = input.files?.[0];
		input.value = '';
		if (file) void processUploadedFile(file);
	}

	function handleDropDagFile(e: DragEvent) {
		e.preventDefault();
		dragOverUpload = false;
		const file = e.dataTransfer?.files?.[0];
		if (file) void processUploadedFile(file);
	}

	async function handlePasteSubmit() {
		const raw = pasteText.trim();
		if (!raw) {
			importError = 'Paste a DAG JSON object, nodes array, or inline shorthand first.';
			return;
		}
		importError = '';
		importBusy = true;
		try {
			const fallbackSlug = (pasteTitle.trim() || pastePreview.title || 'custom-dag')
				.toLowerCase()
				.replace(/[^a-z0-9._-]+/g, '-')
				.replace(/^-+|-+$/g, '');
			const saveAs = pasteSaveToLib ? (pasteSaveName.trim() || fallbackSlug) : '';
			await lattice.importPaneDag(seatId, {
				raw,
				title: pasteTitle.trim(),
				save_as: saveAs,
				load: true
			});
			await lattice.refreshPaneDag(seatId);
			selectedNodeId = null;
			hasManualCamera = false;
			pasteOpen = false;
			pasteText = '';
			pasteTitle = '';
			pasteSaveName = '';
			templateMenuOpen = false;
			lattice.showToast(
				saveAs
					? `Saved & loaded "${saveAs}" on ${machineLabel}`
					: `Loaded pasted DAG on ${machineLabel}`
			);
			if (saveAs) {
				void queryDagLibrary(libQuery, 0, false, true);
			}
		} catch (err) {
			importError = err instanceof Error ? err.message : String(err);
		} finally {
			importBusy = false;
		}
	}

	// n8n-style infinite pannable & zoomable canvas state (GPU translate3d + scale)
	let panX = $state(0);
	let panY = $state(0);
	let zoom = $state(1);
	let hasManualCamera = $state(false);
	let draggingCanvas = $state(false);
	let animateCamera = $state(false);
	let canvasW = $state(480);
	let canvasH = $state(520);
	let splitContainerEl: HTMLDivElement | null = null;
	let canvasEl: HTMLDivElement | null = null;
	let animateTimer: ReturnType<typeof setTimeout> | null = null;
	let suppressNodeClickUntil = 0;

	// Unified multi-touch & mouse gesture tracking (grab-and-pull pan, pinch-to-zoom, double-tap zoom)
	const activePointers = new Map<number, { x: number; y: number; type: string; onNode: boolean }>();
	let panGesture: {
		pointerId: number;
		startX: number;
		startY: number;
		origPanX: number;
		origPanY: number;
		moved: boolean;
		startedAt: number;
	} | null = null;
	let pinchGesture: {
		startDist: number;
		startZoom: number;
		startPanX: number;
		startPanY: number;
		startMidX: number;
		startMidY: number;
	} | null = null;
	let lastCanvasTap: { at: number; x: number; y: number } | null = null;

	function triggerCameraAnimation(durationMs = 180) {
		animateCamera = true;
		if (animateTimer) clearTimeout(animateTimer);
		animateTimer = setTimeout(() => {
			animateCamera = false;
			animateTimer = null;
		}, durationMs);
	}

	const dag = $derived<TaskDag | null>(lattice.paneDags[seatId] ?? null);
	const nodes = $derived<TaskDagNode[]>(dag?.nodes ?? []);
	const selectedNode = $derived<TaskDagNode | null>(
		selectedNodeId ? (nodes.find((n) => n.id === selectedNodeId) ?? null) : null
	);

	$effect(() => {
		const sid = seatId;
		if (sid && sid !== 'pending') {
			if (!lattice.paneDags[sid]) void lattice.refreshPaneDag(sid);
			const machineKey = lattice.parsePaneKey(sid).computerId;
			if (libInitializedFor !== machineKey) {
				libInitializedFor = machineKey;
				libQuery = '';
				void queryDagLibrary('', 0, false, true);
			}
		}
	});

	$effect(() => {
		if (selectedNodeId && !nodes.some((n) => n.id === selectedNodeId)) {
			selectedNodeId = null;
		}
	});

	function bindSplitContainer(el: HTMLDivElement) {
		splitContainerEl = el;
		return () => {
			if (splitContainerEl === el) splitContainerEl = null;
		};
	}

	function bindCanvasViewport(el: HTMLDivElement) {
		canvasEl = el;
		const update = () => {
			const w = el.clientWidth;
			const h = el.clientHeight;
			if (w > 40) canvasW = w;
			if (h > 40) canvasH = h;
		};
		update();
		const ro = new ResizeObserver(update);
		ro.observe(el);
		// Prevent Safari/iOS native page pinch-zoom when 2+ fingers pinch inside the DAG canvas
		const preventMultiTouchZoom = (ev: TouchEvent) => {
			if (ev.touches.length >= 2 && ev.cancelable) {
				ev.preventDefault();
			}
		};
		el.addEventListener('touchstart', preventMultiTouchZoom, { passive: false });
		el.addEventListener('touchmove', preventMultiTouchZoom, { passive: false });
		return () => {
			ro.disconnect();
			el.removeEventListener('touchstart', preventMultiTouchZoom);
			el.removeEventListener('touchmove', preventMultiTouchZoom);
			if (animateTimer) {
				clearTimeout(animateTimer);
				animateTimer = null;
			}
			activePointers.clear();
			if (canvasEl === el) canvasEl = null;
		};
	}

	function toggleNode(id: string) {
		if (Date.now() < suppressNodeClickUntil) return;
		selectedNodeId = selectedNodeId === id ? null : id;
	}

	function focusNode(id: string) {
		const item = graphLayout?.items?.find((it) => it.node.id === id);
		if (!item) return;
		hasManualCamera = true;
		triggerCameraAnimation(200);
		const targetZoom = Math.max(0.85, Math.min(1.25, zoom < 0.75 ? 1 : zoom));
		const cx = item.x + item.w / 2;
		const cy = item.y + item.h / 2;
		zoom = targetZoom;
		panX = Math.round(canvasW / 2 - cx * targetZoom);
		panY = Math.round(canvasH / 2 - cy * targetZoom);
	}

	function resetZoom100() {
		if (nodes.length === 0) return;
		hasManualCamera = true;
		triggerCameraAnimation(180);
		zoom = 1;
		panX = Math.round((canvasW - graphLayout.width) / 2);
		panY = Math.max(16, Math.round((canvasH - graphLayout.height) / 2));
	}

	function promptAddStep() {
		lattice.openPromptDialog({
			title: 'Add DAG step',
			label: 'Step ID (optional: id: title | dep1,dep2)',
			value: '',
			placeholder: 'verify: Verify edge cases | tests',
			confirmLabel: 'Add step',
			onConfirm: async (raw) => {
				const text = raw.trim();
				if (!text) return;
				const [left, depStr = ''] = text.split('|').map((s) => s.trim());
				const colon = left.indexOf(':');
				const id = (colon > 0 ? left.slice(0, colon) : left)
					.trim()
					.toLowerCase()
					.replace(/[^a-z0-9_.-]+/g, '-')
					.replace(/^-+|-+$/g, '');
				const title = colon > 0 ? left.slice(colon + 1).trim() : left.trim();
				const deps = depStr
					.split(',')
					.map((d) => d.trim())
					.filter(Boolean);
				if (!id) return;
				await lattice.dagAddNode(seatId, id, title || id, deps);
				lattice.showToast(`Added step ${id}`);
			}
		});
	}

	function handleNodeContextMenu(e: MouseEvent, node: TaskDagNode) {
		templateMenuOpen = false;
		const agentLabel = paneLabel || seatId;
		openDagNodeMenu(e, node, {
			isSelected: selectedNodeId === node.id,
			onToggleInspect: () => {
				selectedNodeId = selectedNodeId === node.id ? null : node.id;
			},
			onFocusNode: () => focusNode(node.id),
			onMarkRunning: () => void lattice.dagNodeAction(seatId, 'start', node.id),
			onMarkPassed: () => void lattice.dagNodeAction(seatId, 'done', node.id, 'passed'),
			onMarkFailed: () => {
				lattice.openPromptDialog({
					title: `Mark ${node.id} failed`,
					label: 'Failure reason',
					value: '',
					placeholder: 'Describe what failed…',
					confirmLabel: 'Mark failed',
					danger: true,
					onConfirm: (reason) => lattice.dagNodeAction(seatId, 'fail', node.id, reason)
				});
			},
			onRework: () => {
				lattice.openPromptDialog({
					title: `Rework ${node.id}`,
					label: 'Rework reason (creates retry + reruns downstream)',
					value: '',
					placeholder: 'What needs to be redone…',
					confirmLabel: 'Create rework',
					onConfirm: (reason) => lattice.dagReworkNode(seatId, node.id, reason, true)
				});
			},
			onSkip: () => void lattice.dagNodeAction(seatId, 'skip', node.id, 'skipped'),
			onAddNote: () => {
				lattice.openPromptDialog({
					title: `Output / note for ${node.id}`,
					label: 'Note or output',
					value: node.result || node.note || '',
					placeholder: 'Summary of work or findings…',
					confirmLabel: 'Save note',
					onConfirm: (note) => lattice.dagNodeAction(seatId, 'note', node.id, note)
				});
			},
			onCopyId: () => {
				void copyToClipboard(node.id).then((ok) => {
					if (ok) lattice.showToast(`Copied ${node.id}`);
				});
			},
			onCopyInstructions: node.prompt
				? () => {
						void copyToClipboard(node.prompt || '').then((ok) => {
							if (ok) lattice.showToast('Copied instructions');
						});
					}
				: undefined,
			onCopyCli: () => {
				const cmd =
					node.state === 'failed'
						? `lattice dag rework ${node.id} "fix issue" -t ${agentLabel}`
						: `lattice dag pass ${node.id} "done" -t ${agentLabel}`;
				void copyToClipboard(cmd).then((ok) => {
					if (ok) lattice.showToast('Copied CLI command');
				});
			}
		});
	}

	function handleCanvasContextMenu(e: MouseEvent) {
		e.preventDefault();
		e.stopPropagation();
		// Suppress browser touch long-press menu while panning/pinching on mobile
		if (draggingCanvas || activePointers.size > 0) return;
		templateMenuOpen = false;
		openDagCanvasMenu(e, {
			title: dag?.title || (paneLabel ? `${paneLabel} DAG` : 'Agent DAG'),
			orientation,
			hasNodes: nodes.length > 0,
			onFitView: () => fitView(true),
			onResetZoom: () => resetZoom100(),
			onToggleOrientation: () => {
				orientation = orientation === 'TB' ? 'LR' : 'TB';
				hasManualCamera = false;
			},
			onAddStep: () => promptAddStep(),
			onOpenTemplates: () => {
				templateMenuOpen = true;
				void queryDagLibrary(libQuery, 0, false, true);
			},
			onResetProgress: () => {
				selectedNodeId = null;
				hasManualCamera = false;
				void lattice.resetPaneDag(seatId, false);
			},
			onClearDag: () => void handleClearDag()
		});
	}

	async function handleLoadTemplate(templateId: string) {
		loadingTpl = templateId;
		templateMenuOpen = false;
		try {
			await lattice.loadDagTemplate(seatId, templateId);
			await lattice.refreshPaneDag(seatId);
			selectedNodeId = null;
			hasManualCamera = false;
		} finally {
			loadingTpl = null;
		}
	}

	async function handleClearDag() {
		templateMenuOpen = false;
		selectedNodeId = null;
		hasManualCamera = false;
		await lattice.clearPaneDag(seatId);
		void queryDagLibrary(libQuery, 0, false, true);
	}

	function formatDuration(ms: number | null | undefined): string {
		if (ms === null || ms === undefined || !Number.isFinite(ms)) return '';
		if (ms < 1000) return `${Math.round(ms)}ms`;
		if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
		const m = Math.floor(ms / 60_000);
		const s = Math.round((ms % 60_000) / 1000);
		return `${m}m ${s}s`;
	}

	function formatDurationExact(ms: number | null | undefined): string {
		if (ms === null || ms === undefined || !Number.isFinite(ms)) return '—';
		return `${Math.round(ms).toLocaleString()} ms`;
	}

	// ── Deterministic Layered Sugiyama Layout (n8n Ports + Outer-Channel Loop-Backs) ──
	interface LayoutNode {
		node: TaskDagNode;
		x: number;
		y: number;
		w: number;
		h: number;
		hasIn: boolean;
		hasOut: boolean;
	}
	interface LayoutEdge {
		id: string;
		from: string;
		to: string;
		d: string;
		kind: 'dep' | 'rework';
		active: boolean;
		passed: boolean;
		failed: boolean;
		dashed: boolean;
		label?: string;
		labelX?: number;
		labelY?: number;
	}

	const NODE_W = 204;
	const NODE_H = 82;
	const GAP_X = 34;
	const GAP_Y = 48;
	const PAD = 44;

	const graphLayout = $derived.by(() => {
		const list = nodes;
		if (list.length === 0) {
			return { width: 300, height: 200, items: [] as LayoutNode[], edges: [] as LayoutEdge[] };
		}

		const maxLayer = list.reduce((m, n) => Math.max(m, n.layer || 0), 0);
		const layers: TaskDagNode[][] = Array.from({ length: maxLayer + 1 }, () => []);
		for (const n of list) {
			layers[n.layer || 0].push(n);
		}

		// Minimize edge crossings via parent barycenter sort
		const orderIndex = new Map<string, number>();
		layers[0].forEach((n, idx) => orderIndex.set(n.id, idx));
		for (let l = 1; l < layers.length; l++) {
			layers[l].sort((a, b) => {
				const avg = (n: TaskDagNode) => {
					const deps = n.deps || [];
					if (deps.length === 0) return 0;
					return deps.reduce((acc, d) => acc + (orderIndex.get(d) ?? 0), 0) / deps.length;
				};
				return avg(a) - avg(b);
			});
			layers[l].forEach((n, idx) => orderIndex.set(n.id, idx));
		}

		const outgoingCounts = new Map<string, number>();
		for (const n of list) {
			for (const d of n.deps || []) {
				outgoingCounts.set(d, (outgoingCounts.get(d) || 0) + 1);
			}
		}

		const posMap = new Map<string, LayoutNode>();
		const items: LayoutNode[] = [];
		let width = 0;
		let height = 0;

		if (orientation === 'TB') {
			const maxBreadth = Math.max(...layers.map((g) => g.length), 1);
			const totalInnerW = maxBreadth * NODE_W + (maxBreadth - 1) * GAP_X;
			width = Math.max(totalInnerW + PAD * 2, 290);
			height = layers.length * NODE_H + (layers.length - 1) * GAP_Y + PAD * 2;
			for (let l = 0; l < layers.length; l++) {
				const group = layers[l];
				const rowW = group.length * NODE_W + (group.length - 1) * GAP_X;
				const startX = (width - rowW) / 2;
				const y = PAD + l * (NODE_H + GAP_Y);
				for (let i = 0; i < group.length; i++) {
					const n = group[i];
					const item: LayoutNode = {
						node: n,
						x: startX + i * (NODE_W + GAP_X),
						y,
						w: NODE_W,
						h: NODE_H,
						hasIn: (n.deps?.length || 0) > 0,
						hasOut: (outgoingCounts.get(n.id) || 0) > 0
					};
					posMap.set(n.id, item);
					items.push(item);
				}
			}
		} else {
			const maxBreadth = Math.max(...layers.map((g) => g.length), 1);
			const totalInnerH = maxBreadth * NODE_H + (maxBreadth - 1) * GAP_X;
			height = Math.max(totalInnerH + PAD * 2, 220);
			width = layers.length * NODE_W + (layers.length - 1) * GAP_Y + PAD * 2;
			for (let l = 0; l < layers.length; l++) {
				const group = layers[l];
				const colH = group.length * NODE_H + (group.length - 1) * GAP_X;
				const startY = (height - colH) / 2;
				const x = PAD + l * (NODE_W + GAP_Y);
				for (let i = 0; i < group.length; i++) {
					const n = group[i];
					const item: LayoutNode = {
						node: n,
						x,
						y: startY + i * (NODE_H + GAP_X),
						w: NODE_W,
						h: NODE_H,
						hasIn: (n.deps?.length || 0) > 0,
						hasOut: (outgoingCounts.get(n.id) || 0) > 0
					};
					posMap.set(n.id, item);
					items.push(item);
				}
			}
		}

		// n8n-style smooth edges between circular ports + outer-channel loop-back rework arcs
		const edges: LayoutEdge[] = [];
		let leftLoopCount = 0;
		let rightLoopCount = 0;

		for (const item of items) {
			const n = item.node;
			for (const depId of n.deps || []) {
				const parent = posMap.get(depId);
				if (!parent) continue;
				const isDirectRework = n.rework_of === depId;
				let d: string;
				if (orientation === 'TB') {
					const x1 = parent.x + parent.w / 2;
					const y1 = parent.y + parent.h;
					const x2 = item.x + item.w / 2;
					const y2 = item.y;
					if (Math.abs(x1 - x2) < 1) {
						d = `M ${x1} ${y1} L ${x2} ${y2}`;
					} else {
						const midY = (y1 + y2) / 2;
						d = `M ${x1} ${y1} C ${x1} ${midY}, ${x2} ${midY}, ${x2} ${y2}`;
					}
				} else {
					const x1 = parent.x + parent.w;
					const y1 = parent.y + parent.h / 2;
					const x2 = item.x;
					const y2 = item.y + item.h / 2;
					if (Math.abs(y1 - y2) < 1) {
						d = `M ${x1} ${y1} L ${x2} ${y2}`;
					} else {
						const midX = (x1 + x2) / 2;
						d = `M ${x1} ${y1} C ${midX} ${y1}, ${midX} ${y2}, ${x2} ${y2}`;
					}
				}
				const passed = parent.node.state === 'done' && n.state === 'done';
				const failed = parent.node.state === 'failed' && !isDirectRework;
				const dashed = isDirectRework || n.state === 'running' || n.state === 'pending';
				edges.push({
					id: `${depId}->${n.id}`,
					from: depId,
					to: n.id,
					d,
					kind: isDirectRework ? 'rework' : 'dep',
					active: n.state === 'running',
					passed,
					failed,
					dashed
				});
			}

			// n8n Loop-Back outer-channel return path when `rework_of` links back to an earlier failed attempt
			if (n.rework_of && !(n.deps || []).includes(n.rework_of)) {
				const orig = posMap.get(n.rework_of);
				if (orig) {
					if (orientation === 'TB') {
						const onLeft = orig.x + orig.w / 2 <= width / 2;
						const lane = onLeft ? leftLoopCount++ : rightLoopCount++;
						const offset = 18 + lane * 16;
						const x1 = onLeft ? orig.x : orig.x + orig.w;
						const y1 = orig.y + orig.h / 2;
						const x2 = onLeft ? item.x : item.x + item.w;
						const y2 = item.y + item.h / 2;
						const channelX = onLeft ? Math.max(8, PAD - offset) : Math.min(width - 8, width - PAD + offset);
						const r = 12;
						const dir = onLeft ? -1 : 1;
						const vDir = y2 >= y1 ? 1 : -1;
						dPathLoop: {
							const d = `M ${x1} ${y1} L ${channelX - dir * r} ${y1} Q ${channelX} ${y1} ${channelX} ${y1 + vDir * r} L ${channelX} ${y2 - vDir * r} Q ${channelX} ${y2} ${channelX - dir * r} ${y2} L ${x2} ${y2}`;
							edges.push({
								id: `rework:${orig.node.id}->${n.id}`,
								from: orig.node.id,
								to: n.id,
								d,
								kind: 'rework',
								active: n.state === 'running',
								passed: false,
								failed: false,
								dashed: true,
								label: `↻ #${n.attempt}`,
								labelX: channelX,
								labelY: (y1 + y2) / 2
							});
							break dPathLoop;
						}
					} else {
						const lane = rightLoopCount++;
						const y1 = orig.y + orig.h;
						const y2 = item.y + item.h;
						const x1 = orig.x + orig.w / 2;
						const x2 = item.x + item.w / 2;
						const channelY = Math.max(y1, y2) + 22 + lane * 16;
						const d = `M ${x1} ${y1} C ${x1} ${channelY}, ${x2} ${channelY}, ${x2} ${y2}`;
						edges.push({
							id: `rework:${orig.node.id}->${n.id}`,
							from: orig.node.id,
							to: n.id,
							d,
							kind: 'rework',
							active: n.state === 'running',
							passed: false,
							failed: false,
							dashed: true,
							label: `↻ #${n.attempt}`,
							labelX: (x1 + x2) / 2,
							labelY: channelY - 4
						});
					}
				}
			}
		}

		return { width, height, items, edges };
	});

	function fitView(animate = false) {
		const w = Math.max(160, canvasW);
		const h = Math.max(160, canvasH);
		const gw = Math.max(1, graphLayout.width);
		const gh = Math.max(1, graphLayout.height);
		const scaleX = (w - 20) / gw;
		const scaleY = (h - 28) / gh;
		const nextZoom = Math.max(0.26, Math.min(1, +Math.min(scaleX, scaleY).toFixed(3)));
		if (animate) triggerCameraAnimation(180);
		zoom = nextZoom;
		panX = Math.round((w - gw * nextZoom) / 2);
		panY = Math.max(12, Math.round((h - gh * nextZoom) / 2));
		hasManualCamera = false;
	}

	// Auto-fit cleanly whenever graph size, orientation, or viewport dimensions change (unless user manually panned/zoomed)
	$effect(() => {
		void graphLayout.width;
		void graphLayout.height;
		void canvasW;
		void canvasH;
		void orientation;
		if (!hasManualCamera && nodes.length > 0) {
			fitView(false);
		}
	});

	function startPinchFromActivePointers() {
		if (!canvasEl || activePointers.size < 2) return;
		const pts = Array.from(activePointers.values());
		const p1 = pts[0];
		const p2 = pts[1];
		const rect = canvasEl.getBoundingClientRect();
		const midX = (p1.x + p2.x) / 2 - rect.left;
		const midY = (p1.y + p2.y) / 2 - rect.top;
		pinchGesture = {
			startDist: Math.max(10, Math.hypot(p2.x - p1.x, p2.y - p1.y)),
			startZoom: zoom,
			startPanX: panX,
			startPanY: panY,
			startMidX: midX,
			startMidY: midY
		};
		panGesture = null;
		draggingCanvas = true;
		hasManualCamera = true;
		animateCamera = false;
		lastCanvasTap = null;
		suppressNodeClickUntil = Date.now() + 350;
	}

	function applyDoubleTapZoom(clientX: number, clientY: number) {
		if (!canvasEl || nodes.length === 0) return;
		const rect = canvasEl.getBoundingClientRect();
		const mx = clientX - rect.left;
		const my = clientY - rect.top;
		if (zoom >= 1.35) {
			fitView(true);
			return;
		}
		hasManualCamera = true;
		triggerCameraAnimation(200);
		const nextZoom = Math.min(2.0, +(Math.max(zoom * 1.6, 1.15)).toFixed(3));
		const ratio = nextZoom / zoom;
		panX = Math.round(mx - (mx - panX) * ratio);
		panY = Math.round(my - (my - panY) * ratio);
		zoom = nextZoom;
	}

	// Unified grab-and-pull pan, 2-finger pinch-to-zoom, and double-tap zoom
	function onCanvasPointerDown(e: PointerEvent) {
		if (nodes.length === 0) return;
		if (e.pointerType === 'mouse' && e.button !== 0) return;
		const target = e.target as HTMLElement | null;
		if (
			target?.closest(
				'[data-dag-controls], [data-dag-templates-menu], [data-dag-empty], input, textarea, select, button, label'
			)
		) {
			return;
		}
		templateMenuOpen = false;
		const onNode = Boolean(target?.closest('[data-dag-node]'));

		activePointers.set(e.pointerId, {
			x: e.clientX,
			y: e.clientY,
			type: e.pointerType,
			onNode
		});

		// Second finger down -> immediately enter 2-finger pinch-to-zoom + centroid pan
		if (activePointers.size >= 2) {
			startPinchFromActivePointers();
			return;
		}

		// Single finger/mouse on empty canvas background -> grab-and-pull pan (not on a node)
		if (onNode) return;
		try {
			canvasEl?.setPointerCapture(e.pointerId);
		} catch {
			/* ignore synthetic pointers */
		}
		animateCamera = false;
		draggingCanvas = true;
		panGesture = {
			pointerId: e.pointerId,
			startX: e.clientX,
			startY: e.clientY,
			origPanX: panX,
			origPanY: panY,
			moved: false,
			startedAt: Date.now()
		};
	}

	function onCanvasPointerMove(e: PointerEvent) {
		const tracked = activePointers.get(e.pointerId);
		if (!tracked) return;
		tracked.x = e.clientX;
		tracked.y = e.clientY;

		if (pinchGesture && activePointers.size >= 2 && canvasEl) {
			const pts = Array.from(activePointers.values());
			const p1 = pts[0];
			const p2 = pts[1];
			const rect = canvasEl.getBoundingClientRect();
			const dist = Math.max(10, Math.hypot(p2.x - p1.x, p2.y - p1.y));
			const midX = (p1.x + p2.x) / 2 - rect.left;
			const midY = (p1.y + p2.y) / 2 - rect.top;
			const scale = dist / pinchGesture.startDist;
			const nextZoom = Math.max(0.24, Math.min(2.5, +(pinchGesture.startZoom * scale).toFixed(3)));
			const worldX = (pinchGesture.startMidX - pinchGesture.startPanX) / pinchGesture.startZoom;
			const worldY = (pinchGesture.startMidY - pinchGesture.startPanY) / pinchGesture.startZoom;
			zoom = nextZoom;
			panX = Math.round(midX - worldX * nextZoom);
			panY = Math.round(midY - worldY * nextZoom);
			suppressNodeClickUntil = Date.now() + 350;
			return;
		}

		if (panGesture && panGesture.pointerId === e.pointerId) {
			const dx = e.clientX - panGesture.startX;
			const dy = e.clientY - panGesture.startY;
			if (!panGesture.moved && Math.hypot(dx, dy) >= 4) {
				panGesture.moved = true;
				hasManualCamera = true;
			}
			if (panGesture.moved) {
				panX = Math.round(panGesture.origPanX + dx);
				panY = Math.round(panGesture.origPanY + dy);
			}
		}
	}

	function onCanvasPointerUp(e: PointerEvent) {
		const tracked = activePointers.get(e.pointerId);
		activePointers.delete(e.pointerId);
		try {
			if (canvasEl?.hasPointerCapture(e.pointerId)) {
				canvasEl.releasePointerCapture(e.pointerId);
			}
		} catch {
			/* ignore */
		}

		if (pinchGesture) {
			if (activePointers.size < 2) {
				pinchGesture = null;
				// Smoothly transition remaining finger into grab-pan without jumping!
				if (activePointers.size === 1) {
					const [[remId, remPt]] = Array.from(activePointers.entries());
					panGesture = {
						pointerId: remId,
						startX: remPt.x,
						startY: remPt.y,
						origPanX: panX,
						origPanY: panY,
						moved: true,
						startedAt: Date.now()
					};
					draggingCanvas = true;
					return;
				}
				draggingCanvas = false;
			}
			return;
		}

		if (panGesture && panGesture.pointerId === e.pointerId) {
			const wasMoved = panGesture.moved;
			const elapsed = Date.now() - panGesture.startedAt;
			panGesture = null;
			draggingCanvas = false;

			// Double-tap on canvas background zooms in (or fits back to view when already zoomed in)
			if (!wasMoved && elapsed < 320 && !tracked?.onNode && nodes.length > 0) {
				const now = Date.now();
				if (
					lastCanvasTap &&
					now - lastCanvasTap.at <= 320 &&
					Math.hypot(e.clientX - lastCanvasTap.x, e.clientY - lastCanvasTap.y) <= 42
				) {
					lastCanvasTap = null;
					applyDoubleTapZoom(e.clientX, e.clientY);
				} else {
					lastCanvasTap = { at: now, x: e.clientX, y: e.clientY };
				}
			}
		}
	}

	// n8n-style cursor-anchored wheel zoom (also handles trackpad pinch ctrlKey wheel)
	function onCanvasWheel(e: WheelEvent) {
		if (nodes.length === 0 || !canvasEl) return;
		const target = e.target as HTMLElement | null;
		const activeEl = typeof document !== 'undefined' ? (document.activeElement as HTMLElement | null) : null;
		const inMenu = Boolean(target?.closest('[data-dag-templates-menu]'));
		const menuFocused = Boolean(templateMenuOpen && activeEl?.closest('[data-dag-templates-menu]'));

		if (inMenu || menuFocused) {
			// If scrolling directly inside the scrollable list, let native scrolling handle it
			if (target?.closest('[data-dag-popover-list]')) {
				return;
			}
			// If scrolling over the menu chrome or while the menu is focused, scroll the menu list instead of the DAG
			const listEl = canvasEl.querySelector('[data-dag-popover-list]') as HTMLElement | null;
			if (listEl) {
				e.preventDefault();
				const step =
					e.deltaMode === 1 ? e.deltaY * 18 : e.deltaMode === 2 ? e.deltaY * listEl.clientHeight : e.deltaY;
				listEl.scrollTop += step;
			}
			return;
		}

		if (target?.closest('[data-dag-controls], [data-dag-empty]')) {
			return;
		}

		e.preventDefault();
		hasManualCamera = true;
		animateCamera = false;
		const rect = canvasEl.getBoundingClientRect();
		const mx = e.clientX - rect.left;
		const my = e.clientY - rect.top;
		const factor = e.deltaY < 0 ? 1.1 : 0.91;
		const nextZoom = Math.max(0.24, Math.min(2.5, +(zoom * factor).toFixed(3)));
		const ratio = nextZoom / zoom;
		panX = Math.round(mx - (mx - panX) * ratio);
		panY = Math.round(my - (my - panY) * ratio);
		zoom = nextZoom;
	}

	function zoomBy(delta: number) {
		hasManualCamera = true;
		triggerCameraAnimation(150);
		const cx = canvasW / 2;
		const cy = canvasH / 2;
		const nextZoom = Math.max(0.24, Math.min(2.5, +(zoom + delta).toFixed(2)));
		const ratio = nextZoom / zoom;
		panX = Math.round(cx - (cx - panX) * ratio);
		panY = Math.round(cy - (cy - panY) * ratio);
		zoom = nextZoom;
	}

	function startInspectorResize(e: PointerEvent) {
		if (!splitContainerEl) return;
		e.preventDefault();
		e.stopPropagation();
		resizingInspector = true;
		const rect = splitContainerEl.getBoundingClientRect();
		const onMove = (ev: PointerEvent) => {
			const relY = ev.clientY - rect.top;
			const bottomPct = ((rect.height - relY) / Math.max(1, rect.height)) * 100;
			inspectorPct = Math.round(Math.max(22, Math.min(68, bottomPct)));
		};
		const onUp = () => {
			resizingInspector = false;
			window.removeEventListener('pointermove', onMove);
			window.removeEventListener('pointerup', onUp);
			window.removeEventListener('pointercancel', onUp);
		};
		window.addEventListener('pointermove', onMove);
		window.addEventListener('pointerup', onUp);
		window.addEventListener('pointercancel', onUp);
	}

	function nodeGlyphKind(n: TaskDagNode): 'rework' | 'security' | 'qa' | 'ship' | 'bug' | 'scope' | 'code' {
		if (n.rework_of) return 'rework';
		const key = `${n.id} ${n.title}`.toLowerCase();
		if (/sec|auth|inject|audit/.test(key)) return 'security';
		if (/test|qa|verify|check|verdict|unit|e2e|health/.test(key)) return 'qa';
		if (/ship|deploy|release|build/.test(key)) return 'ship';
		if (/bug|repro|fix|triage|root/.test(key)) return 'bug';
		if (/scope|spec|diff|surface|design/.test(key)) return 'scope';
		return 'code';
	}

	function statusWord(n: TaskDagNode): string {
		if (n.state === 'done') return 'Passed';
		if (n.state === 'failed') return 'Failed';
		if (n.state === 'running') return 'Running';
		if (n.state === 'skipped') return 'Skipped';
		if (n.ready) return 'Ready';
		return 'Pending';
	}

	const dependentsOfSelected = $derived.by(() => {
		if (!selectedNode) return [] as TaskDagNode[];
		return nodes.filter((n) => (n.deps || []).includes(selectedNode.id));
	});

	const reworkChildrenOfSelected = $derived.by(() => {
		if (!selectedNode) return [] as TaskDagNode[];
		return nodes.filter((n) => n.rework_of === selectedNode.id);
	});
</script>

<div
	{@attach bindSplitContainer}
	role="region"
	aria-label="Agent DAG viewer"
	oncontextmenu={(e) => {
		e.preventDefault();
		e.stopPropagation();
	}}
	class="flex h-full min-h-0 min-w-0 flex-1 flex-col overflow-hidden bg-canvas text-ink select-none"
	data-pane-dag-view={seatId}
>
	<!-- Ultra-clean minimal DAG subheader (matching Stitch aesthetic: Title left, progress badge right) -->
	<div class="flex h-9 shrink-0 items-center justify-between gap-2 border-b border-border-subtle bg-canvas px-3">
		<div class="flex min-w-0 items-center gap-2">
			<span class="truncate text-xs font-medium text-ink">
				{dag?.title || (paneLabel ? `${paneLabel} DAG` : 'Agent DAG')}
			</span>
			{#if dag?.template}
				<span
					class="hidden shrink-0 rounded border border-border-subtle px-1.5 py-0.5 font-mono text-[9.5px] text-ink-dim sm:inline"
					data-dag-template-badge
				>
					{dag.template}
				</span>
			{/if}
		</div>
		<div class="flex shrink-0 items-center gap-1.5">
			{#if dag && dag.total > 0}
				<span
					class="rounded border border-border-subtle bg-panel px-1.5 py-0.5 font-mono text-[10px] text-ink-muted"
					data-dag-progress
				>
					{dag.done_count}/{dag.total}
				</span>
			{/if}
			<button
				type="button"
				onclick={onClose}
				class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
				aria-label="Close DAG view"
				title="Close DAG view"
			>
				<X class="h-3.5 w-3.5" />
			</button>
		</div>
	</div>

	<!-- Hidden machine-scoped file upload input (always mounted so both empty & active views can upload) -->
	<input
		bind:this={uploadInputEl}
		type="file"
		accept=".json,.dag.json,application/json"
		onchange={handleUploadInputChange}
		class="hidden"
		data-dag-upload-input
	/>

	<!-- n8n-Style Infinite Pannable / Pinch-Zoomable / Double-Tap Dot-Grid Canvas -->
	<div
		{@attach bindCanvasViewport}
		onpointerdown={onCanvasPointerDown}
		onpointermove={onCanvasPointerMove}
		onpointerup={onCanvasPointerUp}
		onpointercancel={onCanvasPointerUp}
		onwheel={onCanvasWheel}
		oncontextmenu={handleCanvasContextMenu}
		role="application"
		aria-label="Interactive DAG graph canvas"
		data-dag-canvas
		data-dag-zoom={zoom.toFixed(2)}
		data-dag-pan="{panX},{panY}"
		class="dag-dot-grid relative min-h-0 flex-1 overflow-hidden {nodes.length > 0
			? draggingCanvas
				? 'touch-none cursor-grabbing'
				: 'touch-none cursor-grab'
			: ''}"
		style="background-position: {panX}px {panY}px; background-size: {Math.max(10, Math.round(18 * zoom))}px {Math.max(10, Math.round(18 * zoom))}px;"
	>
		{#if nodes.length === 0}
			<!-- Scalable Machine-Scoped Empty DAG View: Upload / Paste + Searchable Paginated Library (10 initial) -->
			<div
				class="flex h-full flex-col items-center overflow-y-auto px-4 py-6 select-text"
				data-dag-empty
				ondragover={(e) => {
					e.preventDefault();
					dragOverUpload = true;
				}}
				ondragleave={() => (dragOverUpload = false)}
				ondrop={handleDropDagFile}
			>
				<div
					class="my-auto flex w-full max-w-lg flex-col gap-3.5 rounded-xl border bg-panel/95 p-4 shadow-sm backdrop-blur-sm transition-colors {dragOverUpload
						? 'border-ink ring-1 ring-ink/40'
						: 'border-border-subtle'}"
				>
					<!-- Compact Header + Machine Scope -->
					<div class="flex items-start justify-between gap-3">
						<div class="flex min-w-0 items-center gap-2.5">
							<div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg border border-border-subtle bg-canvas text-ink-muted">
								<GitFork class="h-4 w-4" />
							</div>
							<div class="min-w-0">
								<div class="flex items-center gap-2">
									<span class="text-xs font-semibold text-ink">Agent DAG</span>
									<span
										class="rounded border border-border-subtle bg-canvas px-1.5 py-0.5 font-mono text-[9.5px] text-ink-muted"
										data-dag-machine-scope
									>
										{machineLabel}
									</span>
								</div>
								<p class="mt-0.5 text-[11px] text-ink-dim">
									Scoped to this pane. Build via <code class="font-mono text-ink-muted">lattice dag</code>, upload, paste, or search saved DAGs.
								</p>
							</div>
						</div>
					</div>

					<!-- Primary Import Options: Upload File OR Paste JSON/Shorthand -->
					<div class="grid grid-cols-2 gap-2" data-dag-import-actions>
						<button
							type="button"
							onclick={triggerUploadPicker}
							disabled={importBusy}
							data-dag-upload-btn
							class="inline-flex h-8 items-center justify-center gap-1.5 rounded-lg border border-border-subtle bg-canvas px-3 text-[11.5px] font-medium text-ink transition-colors hover:border-border-strong hover:bg-hover disabled:opacity-50"
						>
							<Upload class="h-3.5 w-3.5 shrink-0 text-ink-muted" />
							<span>Upload DAG</span>
						</button>
						<button
							type="button"
							onclick={() => {
								pasteOpen = !pasteOpen;
								importError = '';
							}}
							disabled={importBusy}
							data-dag-paste-btn
							class="inline-flex h-8 items-center justify-center gap-1.5 rounded-lg border px-3 text-[11.5px] font-medium transition-colors disabled:opacity-50 {pasteOpen
								? 'border-ink bg-ink text-canvas'
								: 'border-border-subtle bg-canvas text-ink hover:border-border-strong hover:bg-hover'}"
						>
							<ClipboardPaste class="h-3.5 w-3.5 shrink-0" />
							<span>Paste DAG</span>
						</button>
					</div>

					{#if importError}
						<div
							class="rounded-md border border-status-err/40 bg-status-err/12 px-2.5 py-1.5 text-[11px] text-status-err"
							data-dag-import-error
						>
							{importError}
						</div>
					{/if}

					<!-- Inline Paste DAG Drawer -->
					{#if pasteOpen}
						<div
							class="space-y-2.5 rounded-lg border border-border-strong bg-canvas p-3"
							data-dag-paste-panel
						>
							<div class="flex items-center justify-between gap-2">
								<span class="text-[11px] font-medium text-ink">Paste DAG JSON or shorthand</span>
								{#if pastePreview.ok}
									<span class="font-mono text-[10px] text-status-ok" data-dag-paste-valid>
										{pastePreview.count} {pastePreview.count === 1 ? 'step' : 'steps'} valid
									</span>
								{:else if pasteText.trim()}
									<span class="truncate font-mono text-[10px] text-status-err">
										{pastePreview.error}
									</span>
								{/if}
							</div>
							<textarea
								bind:value={pasteText}
								rows={5}
								spellcheck={false}
								data-dag-paste-textarea
								placeholder={'{"title":"My Workflow","nodes":[{"id":"spec","title":"Spec","deps":[]},{"id":"build","title":"Build","deps":["spec"]}]}\n\nor shorthand: spec:Clarify, build:Implement>spec, test:Verify>build'}
								class="w-full resize-y rounded-md border border-border-subtle bg-panel px-2.5 py-2 font-mono text-[11px] leading-relaxed text-ink placeholder:text-ink-dim/70 focus:border-ink focus:outline-none"
							></textarea>
							<div class="flex flex-wrap items-center gap-2">
								<input
									type="text"
									bind:value={pasteTitle}
									placeholder="Optional title override"
									data-dag-paste-title
									class="h-7 min-w-[140px] flex-1 rounded-md border border-border-subtle bg-panel px-2 text-[11px] text-ink placeholder:text-ink-dim/70 focus:border-ink focus:outline-none"
								/>
								<label class="inline-flex cursor-pointer items-center gap-1.5 text-[11px] text-ink-muted">
									<input
										type="checkbox"
										bind:checked={pasteSaveToLib}
										data-dag-save-library-toggle
										class="h-3.5 w-3.5 rounded border-border-strong accent-ink"
									/>
									<span>Save to {machineLabel}</span>
								</label>
							</div>
							{#if pasteSaveToLib}
								<input
									type="text"
									bind:value={pasteSaveName}
									placeholder="Template ID (e.g. api-migration)"
									data-dag-paste-save-name
									class="h-7 w-full rounded-md border border-border-subtle bg-panel px-2 font-mono text-[11px] text-ink placeholder:text-ink-dim/70 focus:border-ink focus:outline-none"
								/>
							{/if}
							<div class="flex items-center justify-end gap-1.5 pt-0.5">
								<button
									type="button"
									onclick={() => {
										pasteOpen = false;
										importError = '';
									}}
									class="h-7 rounded-md border border-border-subtle px-2.5 text-[11px] text-ink-muted hover:bg-hover hover:text-ink"
								>
									Cancel
								</button>
								<button
									type="button"
									onclick={() => void handlePasteSubmit()}
									disabled={importBusy || !pastePreview.ok}
									data-dag-paste-submit
									class="h-7 rounded-md bg-ink px-3 text-[11px] font-medium text-canvas transition-opacity hover:opacity-90 disabled:opacity-40"
								>
									{importBusy ? 'Loading…' : 'Load into pane'}
								</button>
							</div>
						</div>
					{/if}

					<!-- Scalable Searchable DAG Library (loads 10 rows; searches ALL DAGs on this machine) -->
					<div class="space-y-2 border-t border-border-subtle pt-3" data-dag-library>
						<div class="relative flex items-center">
							<Search class="pointer-events-none absolute left-2.5 h-3.5 w-3.5 text-ink-dim" />
							<input
								type="text"
								value={libQuery}
								oninput={(e) => onLibQueryInput((e.currentTarget as HTMLInputElement).value)}
								placeholder={libLibraryTotal > 0
									? `Search ${libLibraryTotal.toLocaleString()} DAGs on ${machineLabel}…`
									: `Search saved DAGs on ${machineLabel}…`}
								data-dag-search-input
								class="h-8 w-full rounded-lg border border-border-subtle bg-canvas pr-7 pl-8 text-xs text-ink placeholder:text-ink-dim focus:border-ink focus:outline-none"
							/>
							{#if libQuery}
								<button
									type="button"
									onclick={() => onLibQueryInput('')}
									aria-label="Clear DAG search"
									class="absolute right-2 flex h-4 w-4 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
								>
									<X class="h-3 w-3" />
								</button>
							{/if}
						</div>

						<div class="flex items-center justify-between px-0.5 font-mono text-[10px] text-ink-dim" data-dag-library-meta>
							<span>
								{#if libQuery.trim()}
									{libTotal.toLocaleString()} match{libTotal === 1 ? '' : 'es'} of {libLibraryTotal.toLocaleString()}
								{:else if libLibraryTotal > 0}
									Showing {libTemplates.length} of {libLibraryTotal.toLocaleString()} saved DAGs
								{:else}
									0 saved DAGs on {machineLabel}
								{/if}
							</span>
							{#if libLoading}
								<span>Searching…</span>
							{/if}
						</div>

						{#if libTemplates.length > 0}
							<div
								onscroll={handleLibraryScroll}
								class="max-h-64 divide-y divide-border-subtle overflow-y-auto rounded-lg border border-border-subtle bg-canvas"
								data-dag-library-list
							>
								{#each libTemplates as tpl (tpl.id)}
									<button
										type="button"
										onclick={() => void handleLoadTemplate(tpl.id)}
										disabled={loadingTpl === tpl.id}
										data-dag-quick-template={tpl.id}
										class="group flex w-full items-center justify-between gap-2.5 px-3 py-2 text-left transition-colors hover:bg-hover disabled:opacity-50"
									>
										<div class="min-w-0 flex-1">
											<div class="flex items-center gap-1.5">
												<span class="truncate text-xs font-medium text-ink">{tpl.title}</span>
												<span class="shrink-0 font-mono text-[10px] text-ink-dim">{tpl.id}</span>
											</div>
											{#if tpl.description}
												<div class="mt-0.5 truncate text-[10.5px] text-ink-dim">
													{tpl.description}
												</div>
											{/if}
										</div>
										<div class="flex shrink-0 items-center gap-2">
											<span class="rounded border border-border-subtle bg-panel px-1.5 py-0.5 font-mono text-[10px] text-ink-muted">
												{tpl.node_count}
											</span>
											<span class="text-[10.5px] font-medium text-ink-dim transition-colors group-hover:text-ink">
												{loadingTpl === tpl.id ? '…' : 'Load'}
											</span>
										</div>
									</button>
								{/each}
								{#if libHasMore}
									<div
										{@attach bindInfiniteSentinel}
										data-dag-infinite-sentinel
										class="py-2 text-center font-mono text-[10px] text-ink-dim"
									>
										{libLoading
											? 'Loading more…'
											: `Scroll for more (${(libTotal - libTemplates.length).toLocaleString()} left)`}
									</div>
								{/if}
							</div>
						{:else if !libLoading}
							<div
								class="rounded-lg border border-dashed border-border-subtle bg-canvas/60 px-3 py-4 text-center text-[11px] text-ink-dim"
								data-dag-library-empty
							>
								{#if libQuery.trim()}
									No DAGs match "{libQuery.trim()}".
								{:else}
									No saved DAGs on {machineLabel} yet. Upload a <code class="font-mono">.dag.json</code>, paste one above, or build one via <code class="font-mono">lattice dag set</code>.
								{/if}
							</div>
						{/if}
					</div>

					{#if dag?.file}
						<div
							class="truncate border-t border-border-subtle pt-2 font-mono text-[9.5px] text-ink-dim"
							title={dag.file}
						>
							{dag.file}
						</div>
					{/if}
				</div>
			</div>
		{:else}
			<!-- GPU-transformed Infinite Canvas Stage -->
			<div
				class="pointer-events-none absolute top-0 left-0 origin-top-left will-change-transform {animateCamera
					? 'transition-transform duration-150 ease-out'
					: ''}"
				style="width: {graphLayout.width}px; height: {graphLayout.height}px; transform: translate3d({panX}px, {panY}px, 0) scale({zoom});"
			>
				<!-- SVG Connector Lines & n8n Loop-Back Rework Paths -->
				<svg
					class="pointer-events-none absolute inset-0 h-full w-full overflow-visible"
					width={graphLayout.width}
					height={graphLayout.height}
				>
					{#each graphLayout.edges as edge (edge.id)}
						<path
							d={edge.d}
							fill="none"
							stroke-width={edge.kind === 'rework' ? 1.5 : edge.active ? 1.75 : 1.35}
							stroke-dasharray={edge.dashed ? '4 4' : undefined}
							class="{edge.active ? 'dag-edge-flow' : ''} {edge.passed
								? 'stroke-emerald-500/55'
								: edge.failed
									? 'stroke-red-500/55'
									: edge.kind === 'rework'
										? 'stroke-ink-muted'
										: edge.active
											? 'stroke-ink'
											: 'stroke-border-strong'}"
						/>
						{#if edge.label && edge.labelX !== undefined && edge.labelY !== undefined}
							<rect
								x={edge.labelX - 18}
								y={edge.labelY - 8}
								width="36"
								height="16"
								rx="4"
								class="fill-panel stroke-border-strong"
								stroke-width="1"
							/>
							<text
								x={edge.labelX}
								y={edge.labelY + 3}
								text-anchor="middle"
								class="fill-ink font-mono text-[9px]"
							>
								{edge.label}
							</text>
						{/if}
					{/each}
				</svg>

				<!-- n8n-Style Monochrome Node Cards with Border Port Handles -->
				{#each graphLayout.items as item (item.node.id)}
					{@const n = item.node}
					{@const isSelected = selectedNodeId === n.id}
					{@const glyph = nodeGlyphKind(n)}
					<button
						type="button"
						onclick={(e) => {
							e.stopPropagation();
							toggleNode(n.id);
						}}
						oncontextmenu={(e) => handleNodeContextMenu(e, n)}
						data-dag-node={n.id}
						data-dag-node-state={n.state}
						data-dag-node-selected={isSelected ? 'true' : 'false'}
						style="left: {item.x}px; top: {item.y}px; width: {item.w}px; height: {item.h}px;"
						class="pointer-events-auto group absolute flex flex-col justify-between rounded-xl border bg-panel px-3 py-2.5 text-left transition-all {isSelected
							? 'border-ink bg-elevated shadow-xl ring-1 ring-ink/50'
							: n.state === 'running'
								? 'border-border-strong shadow-md'
								: 'border-border-subtle hover:border-border-strong'} {n.state === 'skipped'
							? 'opacity-55'
							: ''}"
					>
						<!-- n8n Input Port Handle (top in TB, left in LR) -->
						{#if item.hasIn}
							<span
								class="pointer-events-none absolute h-2.5 w-2.5 rounded-full border transition-colors {orientation === 'TB'
									? '-top-[5px] left-1/2 -translate-x-1/2'
									: 'top-1/2 -left-[5px] -translate-y-1/2'} {isSelected
									? 'border-ink bg-ink'
									: n.state === 'done'
										? 'border-status-ok bg-canvas'
										: n.state === 'failed'
											? 'border-status-err bg-canvas'
											: 'border-border-strong bg-canvas'}"
							></span>
						{/if}

						<!-- n8n Output Port Handle (bottom in TB, right in LR) -->
						{#if item.hasOut}
							<span
								class="pointer-events-none absolute h-2.5 w-2.5 rounded-full border transition-colors {orientation === 'TB'
									? '-bottom-[5px] left-1/2 -translate-x-1/2'
									: 'top-1/2 -right-[5px] -translate-y-1/2'} {isSelected
									? 'border-ink bg-ink'
									: n.state === 'done'
										? 'border-status-ok bg-canvas'
										: n.state === 'failed'
											? 'border-status-err bg-canvas'
											: 'border-border-strong bg-canvas'}"
							></span>
						{/if}

						<!-- Row 1: Monochrome Icon Square + Node ID + Pass/Fail Status Pill -->
						<div class="flex items-center justify-between gap-2">
							<div class="flex min-w-0 items-center gap-2">
								<span
									class="flex h-6 w-6 shrink-0 items-center justify-center rounded-md border transition-colors {isSelected
										? 'border-ink bg-ink text-canvas'
										: 'border-border-subtle bg-canvas text-ink-muted'}"
								>
									{#if glyph === 'rework'}
										<RotateCcw class="h-3.5 w-3.5" />
									{:else if glyph === 'security'}
										<Shield class="h-3.5 w-3.5" />
									{:else if glyph === 'qa'}
										<BadgeCheck class="h-3.5 w-3.5" />
									{:else if glyph === 'ship'}
										<Rocket class="h-3.5 w-3.5" />
									{:else if glyph === 'bug'}
										<Bug class="h-3.5 w-3.5" />
									{:else if glyph === 'scope'}
										<FileSearch class="h-3.5 w-3.5" />
									{:else if glyph === 'code'}
										<Code2 class="h-3.5 w-3.5" />
									{:else}
										<Terminal class="h-3.5 w-3.5" />
									{/if}
								</span>
								<span class="truncate font-mono text-[12px] font-semibold text-ink">
									{n.id}
								</span>
							</div>

							<!-- Status badge (ONLY emerald pass / red fail use color!) -->
							{#if n.state === 'done'}
								<span
									class="flex h-5 w-6 shrink-0 items-center justify-center rounded border border-status-ok/40 bg-status-ok/12 text-status-ok"
									title="Passed"
								>
									<Check class="h-3 w-3" strokeWidth={2.5} />
								</span>
							{:else if n.state === 'failed'}
								<span
									class="flex h-5 w-6 shrink-0 items-center justify-center rounded border border-status-err/45 bg-status-err/12 text-status-err"
									title="Failed"
								>
									<X class="h-3 w-3" strokeWidth={2.5} />
								</span>
							{:else if n.state === 'running'}
								<span
									class="flex h-5 w-6 shrink-0 items-center justify-center rounded border border-border-strong bg-canvas"
									title="Running"
								>
									<span class="h-2 w-2 animate-pulse rounded-full bg-ink"></span>
								</span>
							{:else}
								<span
									class="flex h-5 w-6 shrink-0 items-center justify-center rounded border border-border-subtle bg-canvas/60 text-ink-dim"
									title={statusWord(n)}
								>
									<span class="h-1.5 w-1.5 rounded-full {n.ready ? 'bg-ink-muted' : 'bg-border-strong'}"></span>
								</span>
							{/if}
						</div>

						<!-- Row 2: Title · @Owner -->
						<div class="truncate text-[11px] text-ink-muted">
							{n.title}{#if n.owner} · @{n.owner}{/if}
						</div>

						<!-- Row 3: Duration · Status -->
						<div class="flex items-center gap-1.5 font-mono text-[10px]">
							{#if n.duration_ms !== null && n.duration_ms !== undefined && n.duration_ms > 0}
								<span class="text-ink-dim">{formatDuration(n.duration_ms)}</span>
								<span class="text-ink-dim">·</span>
							{/if}
							<span
								class={n.state === 'done'
									? 'text-status-ok'
									: n.state === 'failed'
										? 'text-status-err'
										: n.state === 'running'
											? 'text-ink'
											: 'text-ink-dim'}
							>
								{statusWord(n)}
							</span>
							{#if n.rework_of}
								<span class="ml-auto font-mono text-[9.5px] text-ink-dim">↻ #{n.attempt}</span>
							{/if}
						</div>
					</button>
				{/each}
			</div>

			<!-- n8n-Style Floating Bottom-Left Canvas Controls Pill -->
			<div
				data-dag-controls
				class="absolute bottom-2.5 left-2.5 z-20 flex items-center gap-0.5 rounded-lg border border-border-subtle bg-panel/95 p-0.5 shadow-lg backdrop-blur-sm"
			>
				<button
					type="button"
					onclick={() => zoomBy(-0.15)}
					class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Zoom out"
					title="Zoom out"
				>
					<Minus class="h-3 w-3" />
				</button>
				<button
					type="button"
					onclick={() => fitView(true)}
					class="flex h-6 items-center justify-center gap-1 rounded px-1.5 font-mono text-[10px] text-ink-dim hover:bg-hover hover:text-ink"
					title="Fit DAG to view"
				>
					<Maximize2 class="h-2.5 w-2.5" />
					<span>{Math.round(zoom * 100)}%</span>
				</button>
				<button
					type="button"
					onclick={() => zoomBy(0.15)}
					class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Zoom in"
					title="Zoom in"
				>
					<Plus class="h-3 w-3" />
				</button>
				<div class="mx-0.5 h-3.5 w-px bg-border-subtle"></div>
				<button
					type="button"
					onclick={() => {
						orientation = orientation === 'TB' ? 'LR' : 'TB';
						hasManualCamera = false;
					}}
					class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
					title={orientation === 'TB' ? 'Switch to Left-to-Right (n8n horizontal)' : 'Switch to Top-to-Bottom'}
					aria-label="Toggle orientation"
				>
					{#if orientation === 'TB'}
						<ArrowDown class="h-3 w-3" />
					{:else}
						<ArrowRight class="h-3 w-3" />
					{/if}
				</button>
				<div class="relative">
					<button
						type="button"
						onclick={(e) => {
							e.stopPropagation();
							templateMenuOpen = !templateMenuOpen;
							if (templateMenuOpen) {
								void queryDagLibrary(libQuery, 0, false, true);
							}
						}}
						data-dag-templates-btn
						class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
						title="DAG library & upload"
						aria-label="DAG library"
					>
						<Layers class="h-3 w-3" />
					</button>
					{#if templateMenuOpen}
						<div
							class="absolute bottom-full left-0 z-40 mb-1.5 w-72 cursor-default touch-auto rounded-lg border border-border-strong bg-panel p-2 shadow-2xl select-text"
							data-dag-templates-menu
						>
							<div class="mb-1.5 flex items-center justify-between px-1">
								<span class="text-[10px] font-medium uppercase tracking-wider text-ink-dim">
									DAG Library · {machineLabel}
								</span>
								<span class="font-mono text-[9.5px] text-ink-dim">
									{libTemplates.length}/{libTotal}
								</span>
							</div>
							<div class="relative mb-1.5 flex items-center">
								<Search class="pointer-events-none absolute left-2 h-3 w-3 text-ink-dim" />
								<input
									type="text"
									value={libQuery}
									oninput={(e) => onLibQueryInput((e.currentTarget as HTMLInputElement).value)}
									placeholder="Search saved DAGs…"
									data-dag-popover-search
									class="h-7 w-full rounded-md border border-border-subtle bg-canvas pr-6 pl-6.5 text-[11px] text-ink placeholder:text-ink-dim focus:border-ink focus:outline-none"
								/>
								{#if libQuery}
									<button
										type="button"
										onclick={() => onLibQueryInput('')}
										class="absolute right-1.5 text-ink-dim hover:text-ink"
										aria-label="Clear search"
									>
										<X class="h-2.5 w-2.5" />
									</button>
								{/if}
							</div>
							<div
								onscroll={handleLibraryScroll}
								data-dag-popover-list
								class="max-h-48 touch-pan-y overflow-y-auto overscroll-contain"
							>
								{#each libTemplates as tpl (tpl.id)}
									<button
										type="button"
										onclick={() => void handleLoadTemplate(tpl.id)}
										data-dag-template-option={tpl.id}
										class="flex w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-xs text-ink transition-colors hover:bg-hover"
									>
										<span class="min-w-0 truncate font-medium">{tpl.title}</span>
										<span class="shrink-0 font-mono text-[10px] text-ink-dim">{tpl.node_count}</span>
									</button>
								{:else}
									<div class="px-2 py-2 text-[11px] text-ink-dim">
										{libQuery.trim() ? 'No matching DAGs.' : 'No saved DAGs yet.'}
									</div>
								{/each}
								{#if libHasMore}
									<div
										{@attach bindInfiniteSentinel}
										class="py-1.5 text-center font-mono text-[9.5px] text-ink-dim"
									>
										{libLoading ? 'Loading…' : `Scroll for more (${libTotal - libTemplates.length})`}
									</div>
								{/if}
							</div>
							<div class="my-1.5 border-t border-border-subtle"></div>
							<div class="grid grid-cols-2 gap-1">
								<button
									type="button"
									onclick={() => {
										templateMenuOpen = false;
										triggerUploadPicker();
									}}
									class="flex items-center justify-center gap-1 rounded-md border border-border-subtle bg-canvas px-2 py-1 text-[11px] text-ink-muted hover:bg-hover hover:text-ink"
								>
									<Upload class="h-3 w-3" />
									<span>Upload</span>
								</button>
								<button
									type="button"
									onclick={() => {
										templateMenuOpen = false;
										pasteOpen = true;
										void handleClearDag();
									}}
									class="flex items-center justify-center gap-1 rounded-md border border-border-subtle bg-canvas px-2 py-1 text-[11px] text-ink-muted hover:bg-hover hover:text-ink"
								>
									<ClipboardPaste class="h-3 w-3" />
									<span>Paste</span>
								</button>
							</div>
							<button
								type="button"
								onclick={() => void handleClearDag()}
								class="mt-1 flex w-full items-center gap-1.5 rounded-md px-2 py-1.5 text-left text-xs text-ink-dim transition-colors hover:bg-hover hover:text-ink"
							>
								<Trash2 class="h-3 w-3" />
								<span>Reset to empty DAG</span>
							</button>
						</div>
					{/if}
				</div>
			</div>
		{/if}
	</div>

	<!-- Horizontal Split Node Inspector Drawer AT THE BOTTOM (opens on node click, closes when same node clicked again) -->
	{#if selectedNode}
		<div
			role="separator"
			aria-orientation="horizontal"
			aria-label="Resize node details"
			tabindex="-1"
			onpointerdown={startInspectorResize}
			ondblclick={() => (inspectorPct = 38)}
			class="relative h-px shrink-0 cursor-row-resize bg-border-strong transition-colors hover:bg-ink/60 {resizingInspector
				? 'bg-ink'
				: ''}"
		>
			<div class="absolute inset-x-0 -top-1.5 -bottom-1.5"></div>
		</div>

		<div
			class="flex min-h-[150px] shrink-0 flex-col overflow-hidden bg-panel/95"
			style="height: {inspectorPct}%;"
			data-dag-node-inspector={selectedNode.id}
		>
			<!-- Compact Inspector Header -->
			<div class="flex h-8 shrink-0 items-center justify-between gap-2 border-b border-border-subtle px-3">
				<div class="flex min-w-0 items-center gap-2">
					<span class="truncate font-mono text-xs font-semibold text-ink">{selectedNode.id}</span>
					<span
						class="shrink-0 font-mono text-[10px] font-medium {selectedNode.state === 'done'
							? 'text-status-ok'
							: selectedNode.state === 'failed'
								? 'text-status-err'
								: 'text-ink-muted'}"
						data-dag-inspector-status
					>
						{statusWord(selectedNode)}
					</span>
					{#if selectedNode.rework_of}
						<button
							type="button"
							onclick={() => (selectedNodeId = selectedNode.rework_of)}
							class="inline-flex shrink-0 items-center gap-1 rounded border border-border-subtle bg-canvas px-1.5 py-0.5 font-mono text-[9.5px] text-ink-muted hover:border-border-strong hover:text-ink"
						>
							<RotateCcw class="h-2.5 w-2.5" />
							<span>rework of {selectedNode.rework_of}</span>
						</button>
					{/if}
				</div>
				<button
					type="button"
					onclick={() => (selectedNodeId = null)}
					class="flex h-5 w-5 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Close node details"
					title="Close (or click node again)"
				>
					<X class="h-3 w-3" />
				</button>
			</div>

			<!-- Clean Stitch-Style Key-Value Metadata + Output/Work + Template Criteria -->
			<div class="min-h-0 flex-1 space-y-2.5 overflow-y-auto px-3 py-2.5 text-xs select-text">
				<div class="space-y-1 font-mono text-[11px]">
					<div class="flex items-baseline justify-between gap-3">
						<span class="text-ink-dim">Step</span>
						<span class="truncate text-right font-sans font-medium text-ink">{selectedNode.title}</span>
					</div>
					{#if selectedNode.owner || dag?.agent}
						<div class="flex items-baseline justify-between gap-3">
							<span class="text-ink-dim">Agent</span>
							<span class="truncate text-right text-ink">@{selectedNode.owner || dag?.agent}</span>
						</div>
					{/if}
					<div class="flex items-baseline justify-between gap-3">
						<span class="text-ink-dim">Duration</span>
						<span class="text-right text-ink">{formatDurationExact(selectedNode.duration_ms)}</span>
					</div>
				</div>

				<div class="border-t border-border-subtle pt-2">
					<div class="mb-1 text-[10px] font-medium uppercase tracking-wider text-ink-dim">Output</div>
					{#if selectedNode.result || selectedNode.note}
						<div
							class="whitespace-pre-wrap rounded-md border border-border-subtle bg-canvas px-2.5 py-2 font-mono text-[11px] leading-relaxed text-ink"
							data-dag-inspector-result
						>
							{selectedNode.result || selectedNode.note}
						</div>
					{:else}
						<div class="text-[11px] text-ink-dim">
							{selectedNode.state === 'running' ? 'Working…' : 'No output recorded yet.'}
						</div>
					{/if}
				</div>

				{#if selectedNode.prompt || selectedNode.criteria}
					<div class="space-y-1.5 border-t border-border-subtle pt-2">
						{#if selectedNode.prompt}
							<div>
								<div class="mb-0.5 text-[10px] font-medium uppercase tracking-wider text-ink-dim">Instructions</div>
								<div class="text-[11px] leading-relaxed text-ink-muted">{selectedNode.prompt}</div>
							</div>
						{/if}
						{#if selectedNode.criteria}
							<div>
								<div class="mb-0.5 text-[10px] font-medium uppercase tracking-wider text-ink-dim">Pass / Fail Criteria</div>
								<div class="text-[11px] leading-relaxed text-ink-muted">{selectedNode.criteria}</div>
							</div>
						{/if}
					</div>
				{/if}

				{#if selectedNode.deps.length > 0 || dependentsOfSelected.length > 0 || reworkChildrenOfSelected.length > 0}
					<div class="flex flex-wrap gap-1.5 border-t border-border-subtle pt-2 font-mono text-[10px]">
						{#each selectedNode.deps as depId (depId)}
							<button
								type="button"
								onclick={() => (selectedNodeId = depId)}
								class="rounded border border-border-subtle bg-canvas px-1.5 py-0.5 text-ink-muted hover:border-border-strong hover:text-ink"
							>
								← {depId}
							</button>
						{/each}
						{#each dependentsOfSelected as child (child.id)}
							<button
								type="button"
								onclick={() => (selectedNodeId = child.id)}
								class="rounded border border-border-subtle bg-canvas px-1.5 py-0.5 text-ink-muted hover:border-border-strong hover:text-ink"
							>
								→ {child.id}
							</button>
						{/each}
						{#each reworkChildrenOfSelected as rw (rw.id)}
							<button
								type="button"
								onclick={() => (selectedNodeId = rw.id)}
								class="inline-flex items-center gap-1 rounded border border-border-strong bg-canvas px-1.5 py-0.5 text-ink hover:bg-hover"
							>
								<RotateCcw class="h-2.5 w-2.5" />
								{rw.id}
							</button>
						{/each}
					</div>
				{/if}
			</div>
		</div>
	{/if}
</div>

<style>
	.dag-dot-grid {
		background-image: radial-gradient(
			color-mix(in srgb, var(--color-ink-dim, #71717a) 26%, transparent) 1px,
			transparent 1px
		);
	}

	@keyframes dagEdgeFlow {
		to {
			stroke-dashoffset: -16;
		}
	}

	.dag-edge-flow {
		animation: dagEdgeFlow 0.75s linear infinite;
	}
</style>
