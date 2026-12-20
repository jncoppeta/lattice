/**
 * 10-minute offline workspace grace period & automatic rediscovery policy.
 *
 * When a remote machine loses connection, its workspaces remain visible in the UI
 * for `OFFLINE_WORKSPACE_GRACE_MS` (10 minutes) so transient drops or brief sleeps
 * do not yank tabs away. After 10 minutes of continuous disconnection, its
 * workspaces are evicted from the UI so the sidebar stays clean, while the machine
 * stays tracked for automatic rediscovery the moment it reconnects.
 */

export const OFFLINE_WORKSPACE_GRACE_MS = 10 * 60 * 1000;

export interface OfflineComputerLike {
	id: string;
	label: string;
	isLocal?: boolean;
	status?: 'connected' | 'reconnecting' | 'degraded' | 'offline';
	wsOk?: boolean;
	disconnectedSince?: number | null;
}

export interface OfflineWorkspaceEvaluation {
	disconnected: boolean;
	hidden: boolean;
	disconnectedSince: number | null;
	offlineMs: number;
	remainingMs: number;
}

export interface OfflineWorkspaceNotice {
	id: string;
	computerId: string;
	label: string;
	kind: 'hidden' | 'restored';
	hiddenCount: number;
	disconnectedSince: number | null;
	createdAt: number;
}

export function isComputerDisconnected(comp: OfflineComputerLike | null | undefined): boolean {
	if (!comp || comp.isLocal) return false;
	const st = comp.status ?? 'connected';
	if (st === 'offline' || st === 'reconnecting' || st === 'degraded') return true;
	if (comp.wsOk === false) return true;
	return false;
}

export function resolveDisconnectedSince(
	comp: OfflineComputerLike,
	trackedSinceMs: number | undefined,
	nowMs: number
): number | null {
	if (!isComputerDisconnected(comp)) return null;
	const serverSince = Number(comp.disconnectedSince);
	const localSince = Number(trackedSinceMs);
	const validServer = Number.isFinite(serverSince) && serverSince > 0 && serverSince <= nowMs + 60_000;
	const validLocal = Number.isFinite(localSince) && localSince > 0 && localSince <= nowMs + 60_000;
	if (validServer && validLocal) return Math.min(serverSince, localSince);
	if (validServer) return serverSince;
	if (validLocal) return localSince;
	return nowMs;
}

export function evaluateOfflineWorkspaceVisibility(
	comp: OfflineComputerLike,
	trackedSinceMs: number | undefined,
	nowMs = Date.now(),
	graceMs = OFFLINE_WORKSPACE_GRACE_MS
): OfflineWorkspaceEvaluation {
	if (!isComputerDisconnected(comp)) {
		return {
			disconnected: false,
			hidden: false,
			disconnectedSince: null,
			offlineMs: 0,
			remainingMs: graceMs
		};
	}
	const since = resolveDisconnectedSince(comp, trackedSinceMs, nowMs) ?? nowMs;
	const offlineMs = Math.max(0, nowMs - since);
	const hidden = offlineMs >= graceMs;
	return {
		disconnected: true,
		hidden,
		disconnectedSince: since,
		offlineMs,
		remainingMs: hidden ? 0 : Math.max(0, graceMs - offlineMs)
	};
}

export function formatOfflineDuration(ms: number): string {
	const totalSec = Math.max(0, Math.floor(ms / 1000));
	if (totalSec < 60) return `${totalSec}s`;
	const totalMin = Math.floor(totalSec / 60);
	if (totalMin < 60) return `${totalMin}m`;
	const totalHours = Math.floor(totalMin / 60);
	if (totalHours < 24) return `${totalHours}h`;
	const days = Math.floor(totalHours / 24);
	return `${days}d`;
}

export function formatHiddenNoticeMessage(notice: OfflineWorkspaceNotice, nowMs = Date.now()): string {
	if (notice.kind === 'restored') {
		return `${notice.label} reconnected — workspaces restored`;
	}
	const elapsed =
		notice.disconnectedSince && notice.disconnectedSince > 0
			? formatOfflineDuration(Math.max(OFFLINE_WORKSPACE_GRACE_MS, nowMs - notice.disconnectedSince))
			: '10m';
	const countPart =
		notice.hiddenCount > 0
			? `${notice.hiddenCount} workspace${notice.hiddenCount === 1 ? '' : 's'} hidden`
			: 'workspaces hidden';
	return `${notice.label} disconnected (${elapsed}) — ${countPart} until it reconnects`;
}
