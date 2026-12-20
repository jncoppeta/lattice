import type { Agent, Computer, ContextMenuItem, Pane, Tab, TaskDagNode, WorkspaceItem } from '$lib/types';
import { isDirEntry, type FsEntry } from '$lib/explorer/fs-client';
import { lattice } from '$lib/state/lattice.svelte';
import { latticeSettings } from '$lib/state/settings.svelte';

export function openWorkspaceMenu(
	e: MouseEvent,
	ws: WorkspaceItem,
	idx: number,
	extras?: { sourceId?: string }
) {
	e.preventDefault();
	e.stopPropagation();
	const sameHostWorkspaces = lattice.workspaces.filter((w) => w.computerId === ws.computerId);
	const hostIdx = sameHostWorkspaces.findIndex((w) => w.id === ws.id);
	const canMoveUp = hostIdx > 0;
	const canMoveDown = hostIdx >= 0 && hostIdx < sameHostWorkspaces.length - 1;
	const otherViewers = lattice.otherViewersOnWorkspace(ws.id);
	const blockedByViewers = otherViewers.length > 0;

	const items: ContextMenuItem[] = [
		{
			id: 'ws-new-tab',
			label: 'New tab',
			onSelect: () => {
				lattice.selectWorkspace(ws.id);
				void lattice.createTab('shell');
			}
		},
		{
			id: 'ws-rename',
			label: 'Rename workspace',
			onSelect: () => {
				lattice.openPromptDialog({
					title: 'Rename workspace',
					label: 'Workspace name',
					value: ws.name,
					confirmLabel: 'Rename',
					onConfirm: (next) => lattice.renameWorkspace(ws.id, next)
				});
			}
		},
		{
			id: 'ws-move-up',
			label: 'Move up',
			disabled: !canMoveUp,
			dividerBefore: true,
			onSelect: () => lattice.moveWorkspace(ws.id, 'up')
		},
		{
			id: 'ws-move-down',
			label: 'Move down',
			disabled: !canMoveDown,
			onSelect: () => lattice.moveWorkspace(ws.id, 'down')
		},
		blockedByViewers
			? {
					id: 'ws-force-close',
					label: 'Force close workspace…',
					shortcut: `${otherViewers.length + 1} viewers`,
					danger: true,
					dividerBefore: true,
					onSelect: () =>
						lattice.promptForceClose({
							kind: 'workspace',
							label: ws.name,
							viewers: otherViewers,
							onForce: () => lattice.closeWorkspace(ws.id, { force: true })
						})
				}
			: {
					id: 'ws-close',
					label: 'Close workspace',
					danger: true,
					dividerBefore: true,
					onSelect: () => lattice.closeWorkspace(ws.id)
				}
	];

	lattice.openContextMenu({
		x: e.clientX,
		y: e.clientY,
		title: ws.name,
		subtitle: ws.code,
		sourceId: extras?.sourceId,
		items
	});
}

export function openTabMenu(
	e: MouseEvent,
	ws: WorkspaceItem,
	tab: Tab,
	idx: number,
	extras?: { sourceId?: string }
) {
	e.preventDefault();
	e.stopPropagation();
	const sameHostWorkspaces = lattice.workspaces.filter((w) => w.computerId === ws.computerId);
	const canMoveLeft = idx > 0;
	const canMoveRight = idx < ws.tabs.length - 1;
	const otherViewers = lattice.otherViewersOnTab(ws.id, tab.id);
	const blockedByViewers = otherViewers.length > 0;
	const otherWorkspaces = sameHostWorkspaces.filter((w) => w.id !== ws.id);
	const tabAnchorPaneId =
		tab?.panes?.find((p) => p.id === tab.activePaneId)?.id ?? tab?.panes?.[tab.panes.length - 1]?.id;

	const items: ContextMenuItem[] = [
		{
			id: 'tab-rename',
			label: 'Rename tab',
			onSelect: () => {
				lattice.openPromptDialog({
					title: 'Rename tab',
					label: 'Tab name',
					value: tab.title,
					confirmLabel: 'Rename',
					onConfirm: (next) => lattice.renameTab(ws.id, tab.id, next)
				});
			}
		}
	];

	items.push(
		{
			id: 'tab-split-right',
			label: 'Split right',
			dividerBefore: true,
			onSelect: () => {
				lattice.selectTab(ws.id, tab.id);
				void lattice.addPane('right', 'shell', 'sh', tabAnchorPaneId);
			}
		},
		{
			id: 'tab-split-down',
			label: 'Split down',
			onSelect: () => {
				lattice.selectTab(ws.id, tab.id);
				void lattice.addPane('down', 'shell', 'sh', tabAnchorPaneId);
			}
		},
		{
			id: 'tab-move-left',
			label: 'Move left',
			disabled: !canMoveLeft,
			dividerBefore: true,
			onSelect: () => lattice.moveTab(ws.id, tab.id, { direction: 'left' })
		},
		{
			id: 'tab-move-right',
			label: 'Move right',
			disabled: !canMoveRight,
			onSelect: () => lattice.moveTab(ws.id, tab.id, { direction: 'right' })
		}
	);

	if (otherWorkspaces.length > 0) {
		items.push({
			id: 'tab-move-ws-header',
			label: '',
			dividerBefore: true,
			sectionLabel: 'Move to workspace'
		});
		for (const dst of otherWorkspaces) {
			items.push({
				id: `tab-move-ws-${dst.id}`,
				label: dst.name,
				shortcut: dst.code,
				onSelect: () => lattice.moveTab(ws.id, tab.id, { targetWorkspaceId: dst.id })
			});
		}
	}

	items.push(
		blockedByViewers
			? {
					id: 'tab-force-close',
					label: 'Force close tab…',
					shortcut: `${otherViewers.length + 1} viewers`,
					danger: true,
					dividerBefore: true,
					onSelect: () =>
						lattice.promptForceClose({
							kind: 'tab',
							label: tab.title,
							viewers: otherViewers,
							onForce: () => lattice.closeTab(ws.id, tab.id, { force: true })
						})
				}
			: {
					id: 'tab-close',
					label: 'Close tab',
					danger: true,
					dividerBefore: true,
					onSelect: () => lattice.closeTab(ws.id, tab.id)
				}
	);

	lattice.openContextMenu({
		x: e.clientX,
		y: e.clientY,
		title: tab.title,
		subtitle: `${ws.code}:${tab.code}`,
		sourceId: extras?.sourceId,
		items
	});
}

export function openPaneMenu(
	e: MouseEvent,
	ws: WorkspaceItem,
	tab: Tab,
	pane: Pane,
	paneIdx: number,
	extras?: {
		onAttachImage?: () => void;
		canUpload?: boolean;
		onPaste?: () => void;
		onToggleExplorer?: () => void;
		explorerOpen?: boolean;
		onToggleDag?: () => void;
		dagOpen?: boolean;
		onToggleTrace?: () => void;
		traceOpen?: boolean;
		sourceId?: string;
	}
) {
	e.preventDefault();
	e.stopPropagation();
	const localTarget = `${ws.code}:${tab.code}:${pane.code}`;
	// Machine-qualified `m:w:t:p` address: routable from any host connected to this Web UI
	const machineName = lattice.computerById(ws.computerId)?.name;
	const target = machineName ? `${machineName}:${localTarget}` : localTarget;
	const sameHostWorkspaces = lattice.workspaces.filter((w) => w.computerId === ws.computerId);
	const canMoveLeft = tab.panes.length > 1 && paneIdx > 0;
	const canMoveRight = tab.panes.length > 1 && paneIdx < tab.panes.length - 1;
	const otherViewers = lattice.otherViewersOnPane(ws.id, tab.id, pane.id);
	const blockedByViewers = otherViewers.length > 0;
	const otherWorkspaces = sameHostWorkspaces.filter((w) => w.id !== ws.id);

	const items: ContextMenuItem[] = [
		{
			id: 'pane-focus',
			label: 'Focus pane',
			onSelect: () => lattice.focusPane(ws.id, tab.id, pane.id)
		},
		{
			id: 'pane-rename',
			label: pane.name ? 'Rename pane' : 'Rename pane',
			onSelect: () => {
				const autoLabel = pane.model === 'Terminal' ? 'shell' : pane.model;
				lattice.openPromptDialog({
					title: 'Rename pane',
					label: 'Pane name',
					value: pane.name || '',
					placeholder: `Auto (${autoLabel})`,
					confirmLabel: 'Rename',
					allowEmpty: true,
					onConfirm: (next) => lattice.renamePane(pane.id, next)
				});
			}
		},
		{
			id: 'pane-watch-loop',
			label: 'Timed watch / loop…',
			onSelect: () => void lattice.openWatchModal(pane.id)
		},
		{
			id: 'pane-copy-address',
			label: 'Copy target address',
			shortcut: target,
			onSelect: () => {
				void navigator.clipboard
					?.writeText(target)
					.then(() => lattice.showToast(`Copied ${target}`))
					.catch(() => lattice.showToast(target));
			}
		}
	];

	if (
		extras?.onToggleDag ||
		extras?.onToggleTrace ||
		extras?.onToggleExplorer ||
		extras?.onAttachImage ||
		extras?.onPaste
	) {
		let needsDivider = true;
		if (extras.onToggleDag) {
			items.push({
				id: 'pane-toggle-dag',
				label: extras.dagOpen ? 'Close DAG graph' : 'Open DAG graph',
				dividerBefore: needsDivider,
				onSelect: extras.onToggleDag
			});
			needsDivider = false;
		}
		if (extras.onToggleTrace) {
			items.push({
				id: 'pane-toggle-trace',
				label: extras.traceOpen ? 'Close session traces' : 'Session traces',
				dividerBefore: needsDivider,
				onSelect: extras.onToggleTrace
			});
			needsDivider = false;
		}
		if (extras.onToggleExplorer) {
			items.push({
				id: 'pane-browse-files',
				label: extras.explorerOpen ? 'Close file explorer' : 'Browse files…',
				dividerBefore: needsDivider,
				onSelect: extras.onToggleExplorer
			});
			needsDivider = false;
		}
		if (extras.onAttachImage) {
			items.push({
				id: 'pane-attach-image',
				label: extras.canUpload === false ? 'Attach file or image (locked)' : 'Attach file or image…',
				shortcut: extras.canUpload === false ? 'files_upload=off' : undefined,
				disabled: extras.canUpload === false,
				dividerBefore: needsDivider,
				onSelect: extras.onAttachImage
			});
			needsDivider = false;
		}
		if (extras.onPaste) {
			items.push({
				id: 'pane-paste',
				label: 'Paste clipboard',
				dividerBefore: needsDivider,
				onSelect: extras.onPaste
			});
		}
	}

	if (tab.panes.length > 1) {
		items.push({
			id: 'pane-switch-header',
			label: '',
			dividerBefore: true,
			sectionLabel: 'Switch split pane'
		});
		for (const [i, sibling] of tab.panes.entries()) {
			items.push({
				id: `pane-switch-${sibling.id}`,
				label: `${sibling.model} (${i + 1}/${tab.panes.length})`,
				disabled: sibling.id === pane.id,
				onSelect: () => lattice.focusPane(ws.id, tab.id, sibling.id)
			});
		}
	}

	items.push(
		{
			id: 'pane-split-right',
			label: 'Split right',
			dividerBefore: true,
			onSelect: () => {
				lattice.focusPane(ws.id, tab.id, pane.id);
				void lattice.addPane('right', 'shell', 'sh', pane.id);
			}
		},
		{
			id: 'pane-split-down',
			label: 'Split down',
			onSelect: () => {
				lattice.focusPane(ws.id, tab.id, pane.id);
				void lattice.addPane('down', 'shell', 'sh', pane.id);
			}
		}
	);

	if (tab.panes.length > 1) {
		const isZoomedHere = tab.zoomedPane === pane.id;
		items.push({
			id: 'pane-zoom-toggle',
			label: isZoomedHere ? 'Unzoom pane' : 'Zoom pane',
			onSelect: () => {
				lattice.setZoomedPane(ws.id, tab.id, isZoomedHere ? null : pane.id);
			}
		});
	}

	if (tab.panes.length > 1) {
		items.push(
			{
				id: 'pane-move-left',
				label: 'Move pane left',
				disabled: !canMoveLeft,
				dividerBefore: true,
				onSelect: () => lattice.movePane(pane.id, { direction: 'left' })
			},
			{
				id: 'pane-move-right',
				label: 'Move pane right',
				disabled: !canMoveRight,
				onSelect: () => lattice.movePane(pane.id, { direction: 'right' })
			}
		);
	}

	if (otherWorkspaces.length > 0) {
		items.push({
			id: 'pane-move-ws-header',
			label: '',
			dividerBefore: true,
			sectionLabel: 'Move to workspace'
		});
		for (const dst of otherWorkspaces) {
			items.push({
				id: `pane-move-ws-${dst.id}`,
				label: dst.name,
				shortcut: dst.code,
				onSelect: () => lattice.movePane(pane.id, { targetWorkspaceId: dst.id })
			});
		}
	}

	const isLocked = latticeSettings.isPaneLocked(pane.id);
	if (latticeSettings.data.agentLocks) {
		items.push({
			id: 'pane-toggle-lock',
			label: isLocked ? 'Unlock pane' : 'Lock pane',
			dividerBefore: true,
			onSelect: () => {
				const nowLocked = latticeSettings.togglePaneLock(pane.id);
				lattice.showToast(nowLocked ? 'Locked pane against close' : 'Unlocked pane');
			}
		});
	}

	items.push(
		{
			id: 'pane-clear',
			label: 'Clear transcript',
			dividerBefore: !latticeSettings.data.agentLocks,
			onSelect: () => lattice.clearPane(pane.id)
		},
		isLocked
			? {
					id: 'pane-locked-notice',
					label: 'Pane is locked (unlock to close)',
					disabled: true,
					onSelect: () => {}
				}
			: blockedByViewers
			? {
					id: 'pane-force-close',
					label: tab.panes.length > 1 ? 'Force close pane…' : 'Force close tab…',
					shortcut: `${otherViewers.length + 1} viewers`,
					danger: true,
					onSelect: () =>
						lattice.promptForceClose({
							kind: tab.panes.length > 1 ? 'pane' : 'tab',
							label: tab.panes.length > 1 ? pane.name || pane.model : tab.title,
							viewers: otherViewers,
							onForce: () => lattice.closePane(pane.id, { force: true })
						})
				}
			: {
					id: 'pane-close',
					label: tab.panes.length > 1 ? 'Close pane' : 'Close tab',
					danger: true,
					onSelect: () => lattice.closePane(pane.id)
				}
	);

	lattice.openContextMenu({
		x: e.clientX,
		y: e.clientY,
		title:
			pane.name ||
			(tab.panes.length > 1
				? `${pane.model === 'Terminal' ? 'shell' : pane.model} ${paneIdx + 1}`
				: /^(shell|sh|terminal)$/i.test(tab.title.trim()) && pane.harness !== 'terminal'
					? pane.model
					: tab.title),
		subtitle: target,
		sourceId: extras?.sourceId,
		items
	});
}

export function openAgentMenu(e: MouseEvent, agent: Agent, extras?: { sourceId?: string }) {
	const ws = lattice.workspaces.find((w) => w.id === agent.workspaceId);
	const tab = ws?.tabs.find((t) => t.id === agent.tabId);
	const paneIdx = tab?.panes.findIndex((p) => p.id === agent.paneId) ?? -1;
	const pane = paneIdx >= 0 && tab ? tab.panes[paneIdx] : undefined;
	if (!ws || !tab || !pane) return;
	openPaneMenu(e, ws, tab, pane, paneIdx, extras);
}

export function openComputerMenu(e: MouseEvent, comp: Computer) {
	e.preventDefault();
	e.stopPropagation();
	const isActive = comp.id === lattice.activeComputer.id;
	const via = lattice.computerHoverLabel(comp);

	const items: ContextMenuItem[] = [
		{
			id: 'comp-manage',
			label: 'Manage connection…',
			onSelect: () => lattice.openMachineModal(comp.id)
		},
		{
			id: 'comp-mesh-policies',
			label: 'View Mesh Policies…',
			onSelect: () => {
				const nodeId = comp.isLocal ? 'local' : comp.id;
				try {
					if (typeof sessionStorage !== 'undefined') {
						sessionStorage.setItem('lattice:mesh-policy-node', nodeId);
					}
				} catch {
					/* ignore storage errors */
				}
				lattice.openSettings('mesh-policies');
				if (typeof window !== 'undefined') {
					window.dispatchEvent(new CustomEvent('lattice:mesh-policy-select', { detail: { nodeId } }));
				}
			}
		},
		{
			id: 'comp-switch',
			label: isActive ? 'Currently active' : 'Switch to computer',
			disabled: isActive,
			onSelect: () => lattice.selectComputer(comp.id)
		}
	];

	items.push({
		id: 'comp-rename',
		label: 'Rename machine',
		dividerBefore: true,
		onSelect: () => {
			lattice.openPromptDialog({
				title: 'Rename machine',
				label: 'Machine name',
				value: comp.label,
				confirmLabel: 'Rename',
				onConfirm: (next) => lattice.renameComputer(comp.id, next)
			});
		}
	});

	if (!comp.isLocal) {
		items.push({
			id: 'comp-remove',
			label: 'Remove machine',
			danger: true,
			dividerBefore: true,
			onSelect: () => lattice.removeComputer(comp.id)
		});
	}

	lattice.openContextMenu({
		x: e.clientX,
		y: e.clientY,
		title: comp.label,
		subtitle: via,
		items
	});
}

export function openFsEntryMenu(
	e: MouseEvent,
	entry: FsEntry,
	actions: {
		onOpen: () => void;
		onDownload: () => void;
		onDownloadZip: () => void;
		onInsertPath: () => void;
		onCopyPath: () => void;
		onUploadInto: () => void;
		onRename: () => void;
		onDelete: () => void;
		onNewFolder: () => void;
		canUpload?: boolean;
		canDownload?: boolean;
		canModify?: boolean;
	}
) {
	e.preventDefault();
	e.stopPropagation();
	const dirLike = isDirEntry(entry);
	const canUpload = actions.canUpload !== false;
	const canDownload = actions.canDownload !== false;
	const canModify = actions.canModify !== false;
	const items: ContextMenuItem[] = dirLike
		? [
				{ id: 'fs-open', label: 'Open folder', onSelect: actions.onOpen },
				{
					id: 'fs-dl-zip',
					label: canDownload ? 'Download as ZIP' : 'Download as ZIP (locked)',
					shortcut: canDownload ? undefined : 'files_download=off',
					disabled: !canDownload,
					onSelect: actions.onDownloadZip
				},
				{
					id: 'fs-upload-into',
					label: canUpload ? 'Upload files into folder…' : 'Upload into folder (locked)',
					shortcut: canUpload ? undefined : 'files_upload=off',
					disabled: !canUpload,
					dividerBefore: true,
					onSelect: actions.onUploadInto
				},
				{ id: 'fs-insert', label: 'Insert path into terminal', onSelect: actions.onInsertPath },
				{ id: 'fs-copy', label: 'Copy path', onSelect: actions.onCopyPath },
				{
					id: 'fs-rename',
					label: canModify ? 'Rename…' : 'Rename (locked)',
					shortcut: canModify ? undefined : 'files_write=off',
					disabled: !canModify,
					dividerBefore: true,
					onSelect: actions.onRename
				},
				{
					id: 'fs-delete',
					label: canModify ? 'Delete folder…' : 'Delete folder (locked)',
					shortcut: canModify ? undefined : 'files_write=off',
					disabled: !canModify,
					danger: true,
					onSelect: actions.onDelete
				},
				{
					id: 'fs-mkdir',
					label: canModify ? 'New folder here…' : 'New folder (locked)',
					shortcut: canModify ? undefined : 'files_write=off',
					disabled: !canModify,
					dividerBefore: true,
					onSelect: actions.onNewFolder
				}
			]
		: [
				{
					id: 'fs-dl',
					label: canDownload ? 'Download' : 'Download (locked)',
					shortcut: canDownload ? undefined : 'files_download=off',
					disabled: !canDownload,
					onSelect: actions.onDownload
				},
				{ id: 'fs-insert', label: 'Insert path into terminal', onSelect: actions.onInsertPath },
				{ id: 'fs-copy', label: 'Copy path', onSelect: actions.onCopyPath },
				{
					id: 'fs-rename',
					label: canModify ? 'Rename…' : 'Rename (locked)',
					shortcut: canModify ? undefined : 'files_write=off',
					disabled: !canModify,
					dividerBefore: true,
					onSelect: actions.onRename
				},
				{
					id: 'fs-delete',
					label: canModify ? 'Delete…' : 'Delete (locked)',
					shortcut: canModify ? undefined : 'files_write=off',
					disabled: !canModify,
					danger: true,
					onSelect: actions.onDelete
				},
				{
					id: 'fs-mkdir',
					label: canModify ? 'New folder here…' : 'New folder (locked)',
					shortcut: canModify ? undefined : 'files_write=off',
					disabled: !canModify,
					dividerBefore: true,
					onSelect: actions.onNewFolder
				}
			];

	lattice.openContextMenu({
		x: e.clientX,
		y: e.clientY,
		title: entry.name,
		subtitle: entry.permissions,
		items
	});
}

export function openFsBackgroundMenu(
	e: MouseEvent,
	dirPath: string,
	actions: {
		showHidden: boolean;
		onNewFolder: () => void;
		onUploadFiles: () => void;
		onUploadFolder: () => void;
		onRefresh: () => void;
		onToggleHidden: () => void;
		onCopyPath: () => void;
		onCdHere: () => void;
		canUpload?: boolean;
		canModify?: boolean;
	}
) {
	e.preventDefault();
	e.stopPropagation();
	const canUpload = actions.canUpload !== false;
	const canModify = actions.canModify !== false;
	const items: ContextMenuItem[] = [
		{
			id: 'fs-bg-mkdir',
			label: canModify ? 'New folder…' : 'New folder (locked)',
			shortcut: canModify ? undefined : 'files_write=off',
			disabled: !canModify,
			onSelect: actions.onNewFolder
		},
		{
			id: 'fs-bg-up-files',
			label: canUpload ? 'Upload files…' : 'Upload files (locked)',
			shortcut: canUpload ? undefined : 'files_upload=off',
			disabled: !canUpload,
			onSelect: actions.onUploadFiles
		},
		{
			id: 'fs-bg-up-folder',
			label: canUpload ? 'Upload folder…' : 'Upload folder (locked)',
			shortcut: canUpload ? undefined : 'files_upload=off',
			disabled: !canUpload,
			onSelect: actions.onUploadFolder
		},
		{ id: 'fs-bg-refresh', label: 'Refresh', dividerBefore: true, onSelect: actions.onRefresh },
		{
			id: 'fs-bg-hidden',
			label: actions.showHidden ? 'Hide dotfiles' : 'Show hidden files',
			onSelect: actions.onToggleHidden
		},
		{ id: 'fs-bg-copy', label: 'Copy current path', dividerBefore: true, onSelect: actions.onCopyPath },
		{ id: 'fs-bg-cd', label: 'cd here in terminal', onSelect: actions.onCdHere }
	];
	lattice.openContextMenu({
		x: e.clientX,
		y: e.clientY,
		title: dirPath.split('/').filter(Boolean).pop() || '/',
		subtitle: dirPath,
		items
	});
}

export function openDagNodeMenu(
	e: MouseEvent,
	node: TaskDagNode,
	actions: {
		isSelected: boolean;
		onToggleInspect: () => void;
		onFocusNode: () => void;
		onMarkRunning: () => void;
		onMarkPassed: () => void;
		onMarkFailed: () => void;
		onRework: () => void;
		onSkip: () => void;
		onAddNote: () => void;
		onCopyId: () => void;
		onCopyInstructions?: () => void;
		onCopyCli: () => void;
	}
) {
	e.preventDefault();
	e.stopPropagation();

	const items: ContextMenuItem[] = [
		{
			id: 'dag-node-inspect',
			label: actions.isSelected ? 'Close details' : 'Inspect details',
			onSelect: actions.onToggleInspect
		},
		{
			id: 'dag-node-focus',
			label: 'Center on node',
			onSelect: actions.onFocusNode
		},
		{
			id: 'dag-node-state-hdr',
			label: '',
			dividerBefore: true,
			sectionLabel: 'Step status'
		},
		{
			id: 'dag-node-start',
			label: 'Mark running',
			disabled: node.state === 'running',
			onSelect: actions.onMarkRunning
		},
		{
			id: 'dag-node-pass',
			label: 'Mark passed',
			disabled: node.state === 'done',
			onSelect: actions.onMarkPassed
		},
		{
			id: 'dag-node-fail',
			label: 'Mark failed…',
			danger: true,
			onSelect: actions.onMarkFailed
		},
		{
			id: 'dag-node-rework',
			label: 'Rework step (create retry)…',
			shortcut: '↻',
			onSelect: actions.onRework
		},
		{
			id: 'dag-node-skip',
			label: 'Skip step',
			disabled: node.state === 'skipped',
			onSelect: actions.onSkip
		},
		{
			id: 'dag-node-note',
			label: 'Add output / note…',
			dividerBefore: true,
			onSelect: actions.onAddNote
		},
		{
			id: 'dag-node-copy-id',
			label: 'Copy step ID',
			dividerBefore: true,
			onSelect: actions.onCopyId
		}
	];

	if (actions.onCopyInstructions) {
		items.push({
			id: 'dag-node-copy-prompt',
			label: 'Copy instructions',
			onSelect: actions.onCopyInstructions
		});
	}

	items.push({
		id: 'dag-node-copy-cli',
		label: 'Copy CLI command',
		onSelect: actions.onCopyCli
	});

	const statusTag =
		node.state === 'done'
			? 'passed'
			: node.state === 'failed'
				? 'failed'
				: node.state === 'running'
					? 'running'
					: node.state === 'skipped'
						? 'skipped'
						: node.ready
							? 'ready'
							: 'pending';

	lattice.openContextMenu({
		x: e.clientX,
		y: e.clientY,
		title: node.id,
		subtitle: statusTag,
		items
	});
}

export function openDagCanvasMenu(
	e: MouseEvent,
	actions: {
		title: string;
		orientation: 'TB' | 'LR';
		hasNodes: boolean;
		onFitView: () => void;
		onResetZoom: () => void;
		onToggleOrientation: () => void;
		onAddStep: () => void;
		onOpenTemplates: () => void;
		onResetProgress: () => void;
		onClearDag: () => void;
	}
) {
	e.preventDefault();
	e.stopPropagation();

	const items: ContextMenuItem[] = [
		{
			id: 'dag-bg-add',
			label: 'Add step…',
			onSelect: actions.onAddStep
		},
		{
			id: 'dag-bg-templates',
			label: 'Load template…',
			onSelect: actions.onOpenTemplates
		},
		{
			id: 'dag-bg-fit',
			label: 'Fit graph to view',
			dividerBefore: true,
			disabled: !actions.hasNodes,
			onSelect: actions.onFitView
		},
		{
			id: 'dag-bg-reset-zoom',
			label: 'Reset zoom (100%)',
			disabled: !actions.hasNodes,
			onSelect: actions.onResetZoom
		},
		{
			id: 'dag-bg-orient',
			label: actions.orientation === 'TB' ? 'Switch to horizontal layout' : 'Switch to vertical layout',
			disabled: !actions.hasNodes,
			onSelect: actions.onToggleOrientation
		},
		{
			id: 'dag-bg-reset-progress',
			label: 'Reset DAG progress (all pending)',
			dividerBefore: true,
			disabled: !actions.hasNodes,
			onSelect: actions.onResetProgress
		},
		{
			id: 'dag-bg-clear',
			label: 'Clear DAG to empty',
			danger: true,
			disabled: !actions.hasNodes,
			onSelect: actions.onClearDag
		}
	];

	lattice.openContextMenu({
		x: e.clientX,
		y: e.clientY,
		title: actions.title || 'Agent DAG',
		subtitle: 'canvas',
		items
	});
}
