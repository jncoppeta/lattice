/**
 * Shared 14-toggle Mesh RBAC Policy catalog, directional anti-exfiltration helpers,
 * and HTTP 403 `policy_key` error formatting for Lattice Web UI.
 */

export type MeshPolicyKey =
	| 'panes_view'
	| 'panes_spawn'
	| 'panes_input'
	| 'files_read'
	| 'files_write'
	| 'files_upload'
	| 'files_download'
	| 'dags_templates'
	| 'queues_expose'
	| 'messaging_expose'
	| 'loops_expose'
	| 'adapters_expose'
	| 'traces_evals_expose'
	| 'memory_expose';

export interface MeshPolicyCatalogItem {
	key: MeshPolicyKey;
	label: string;
	category: string;
	description: string;
}

export const MESH_POLICY_CATALOG: MeshPolicyCatalogItem[] = [
	{
		key: 'panes_view',
		label: 'View Panes & Terminals',
		category: 'Terminals & Panes',
		description: 'Allow remote mesh peers to view workspaces, tabs, panes, and attach terminal streams'
	},
	{
		key: 'panes_spawn',
		label: 'Spawn & Manage Panes',
		category: 'Terminals & Panes',
		description: 'Allow remote mesh peers to create, split, rename, and close workspaces, tabs, and panes'
	},
	{
		key: 'panes_input',
		label: 'Send Pane Input & Prompts',
		category: 'Terminals & Panes',
		description: 'Allow remote mesh peers to send keystrokes, pastes, agent launches, and pane prompts'
	},
	{
		key: 'files_read',
		label: 'Browse File Explorer',
		category: 'File Explorer',
		description: 'Allow browsing directories and inspecting file metadata in File Explorer (does not permit downloading file contents)'
	},
	{
		key: 'files_write',
		label: 'Modify / Delete File Explorer',
		category: 'File Explorer',
		description: 'Allow creating folders, renaming, and deleting files or directories in File Explorer (does not permit uploading new files)'
	},
	{
		key: 'files_upload',
		label: 'Upload / Send Files to Machine',
		category: 'File Transfer',
		description: 'Allow uploading or sending files, folders, and terminal attachments to this machine (enforced on both machine-to-machine and UI-to-machine transfers)'
	},
	{
		key: 'files_download',
		label: 'Download / Pull Files from Machine',
		category: 'File Transfer',
		description: 'Allow downloading or pulling files, previews, tickets, ZIP archives, and attachments from this machine (enforced on both machine-to-machine and UI-to-machine transfers)'
	},
	{
		key: 'dags_templates',
		label: 'DAGs & Templates',
		category: 'Workflows & Automation',
		description: 'Expose DAG library, saved DAG templates, and pane DAGs to remote mesh peers'
	},
	{
		key: 'queues_expose',
		label: 'Work Queues',
		category: 'Workflows & Automation',
		description: 'Expose work queues (push, pull, ack, nack, stats) to remote mesh peers'
	},
	{
		key: 'messaging_expose',
		label: 'Agent Messaging',
		category: 'Workflows & Automation',
		description: 'Expose durable agent messaging (send, inbox, reply, ack) to remote mesh peers'
	},
	{
		key: 'loops_expose',
		label: 'Loops & Flows',
		category: 'Workflows & Automation',
		description: 'Expose automation loops, watches, schedules, and declarative flows to remote mesh peers'
	},
	{
		key: 'adapters_expose',
		label: 'Adapters & Webhooks',
		category: 'Workflows & Automation',
		description: 'Expose API adapters and inbound webhook status/metadata to remote mesh peers'
	},
	{
		key: 'traces_evals_expose',
		label: 'Traces, Metrics & Evals',
		category: 'Observability & Memory',
		description: 'Expose traces, metrics, usage, datasets, and eval execution to remote mesh peers'
	},
	{
		key: 'memory_expose',
		label: 'Memory & Transcripts',
		category: 'Observability & Memory',
		description: 'Expose semantic memory recall and transcripts to remote mesh peers'
	}
];

export const MESH_POLICY_CATEGORIES = [
	'Terminals & Panes',
	'File Explorer',
	'File Transfer',
	'Workflows & Automation',
	'Observability & Memory'
] as const;

export const FILE_POLICY_KEYS = [
	'files_read',
	'files_write',
	'files_upload',
	'files_download'
] as const;

export type FilePolicyKey = (typeof FILE_POLICY_KEYS)[number];

export interface FilePolicySummary {
	canBrowse: boolean;
	canModify: boolean;
	canUpload: boolean;
	canDownload: boolean;
	lockedKeys: FilePolicyKey[];
}

export function resolveFilePolicySummary(
	nodePolicy: Record<string, boolean> | null | undefined
): FilePolicySummary {
	const canBrowse = nodePolicy?.files_read !== false;
	const canModify = nodePolicy?.files_write !== false;
	const canUpload = nodePolicy?.files_upload !== false;
	const canDownload = nodePolicy?.files_download !== false;
	const lockedKeys: FilePolicyKey[] = [];
	if (!canBrowse) lockedKeys.push('files_read');
	if (!canModify) lockedKeys.push('files_write');
	if (!canUpload) lockedKeys.push('files_upload');
	if (!canDownload) lockedKeys.push('files_download');
	return { canBrowse, canModify, canUpload, canDownload, lockedKeys };
}

export class MeshPolicyError extends Error {
	status: number;
	code: string;
	policyKey: string;
	parent?: string | null;
	path?: string;

	constructor(
		policyKey: string,
		message: string,
		opts: { status?: number; code?: string; parent?: string | null; path?: string } = {}
	) {
		super(message);
		this.name = 'MeshPolicyError';
		this.policyKey = policyKey;
		this.status = opts.status ?? 403;
		this.code = opts.code ?? 'MESH_POLICY_DENIED';
		this.parent = opts.parent;
		this.path = opts.path;
	}
}

export function isMeshPolicyError(err: unknown): err is MeshPolicyError {
	if (err instanceof MeshPolicyError) return true;
	return Boolean(
		err &&
			typeof err === 'object' &&
			typeof (err as { policyKey?: unknown }).policyKey === 'string' &&
			(err as { policyKey: string }).policyKey.length > 0
	);
}

const KNOWN_POLICY_RE =
	/\b(panes_view|panes_spawn|panes_input|files_read|files_write|files_upload|files_download|dags_templates|queues_expose|messaging_expose|loops_expose|adapters_expose|traces_evals_expose|memory_expose)\s*=\s*off\b/i;

export function extractPolicyKey(body: unknown): string | null {
	if (!body || typeof body !== 'object') return null;
	const rec = body as Record<string, unknown>;
	if (typeof rec.policy_key === 'string' && rec.policy_key.trim()) {
		return rec.policy_key.trim();
	}
	if (rec.error && typeof rec.error === 'object') {
		const errObj = rec.error as Record<string, unknown>;
		if (typeof errObj.policy_key === 'string' && errObj.policy_key.trim()) {
			return errObj.policy_key.trim();
		}
		if (errObj.data && typeof errObj.data === 'object') {
			const dataObj = errObj.data as Record<string, unknown>;
			if (typeof dataObj.policy_key === 'string' && dataObj.policy_key.trim()) {
				return dataObj.policy_key.trim();
			}
		}
	}
	const errStr = typeof rec.error === 'string' ? rec.error : '';
	const match = KNOWN_POLICY_RE.exec(errStr);
	if (match) return match[1].toLowerCase();
	return null;
}

export function formatPolicyBlockedMessage(
	policyKey: string,
	opts: { hostLabel?: string | null; serverMessage?: string | null } = {}
): string {
	const key = String(policyKey || '').trim();
	const target = opts.hostLabel ? ` on ${opts.hostLabel}` : '';
	const enableCmd = `lattice policy set ${key} on`;
	switch (key) {
		case 'files_upload':
			return `Uploads locked${target} (${key}=off). Run \`${enableCmd}\` on that machine to allow sending files.`;
		case 'files_download':
			return `Downloads locked${target} (${key}=off). Run \`${enableCmd}\` on that machine to allow pulling files.`;
		case 'files_read':
			return `File Explorer browsing locked${target} (${key}=off). Run \`${enableCmd}\` on that machine.`;
		case 'files_write':
			return `File modifications locked${target} (${key}=off). Run \`${enableCmd}\` on that machine.`;
		default: {
			if (opts.serverMessage && opts.serverMessage.trim()) return opts.serverMessage.trim();
			return `Action blocked${target} by Mesh Policy (${key}=off). Run \`${enableCmd}\` on that machine.`;
		}
	}
}

export function createPolicyAwareHttpError(
	status: number,
	body: unknown,
	fallbackMessage: string,
	opts: { hostLabel?: string | null; parent?: string | null; path?: string } = {}
): Error & { code?: string; status?: number; policyKey?: string; parent?: string | null; path?: string } {
	const rec = body && typeof body === 'object' ? (body as Record<string, unknown>) : {};
	const serverMessage = typeof rec.error === 'string' && rec.error.trim() ? rec.error.trim() : null;
	const policyKey = extractPolicyKey(rec);
	if (status === 403 && policyKey) {
		return new MeshPolicyError(
			policyKey,
			formatPolicyBlockedMessage(policyKey, { hostLabel: opts.hostLabel, serverMessage }),
			{
				status: 403,
				code: typeof rec.code === 'string' ? rec.code : 'MESH_POLICY_DENIED',
				parent: opts.parent ?? (typeof rec.parent === 'string' ? rec.parent : null),
				path: opts.path ?? (typeof rec.path === 'string' ? rec.path : undefined)
			}
		);
	}
	const err = new Error(serverMessage || fallbackMessage) as Error & {
		code?: string;
		status?: number;
		parent?: string | null;
		path?: string;
	};
	if (typeof rec.code === 'string') err.code = rec.code;
	err.status = status;
	err.parent = opts.parent ?? (typeof rec.parent === 'string' ? rec.parent : null);
	err.path = opts.path ?? (typeof rec.path === 'string' ? rec.path : undefined);
	return err;
}
