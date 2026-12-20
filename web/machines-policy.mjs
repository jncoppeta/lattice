/**
 * Host identity & single-connection-method policy for Lattice remote computers.
 *
 * Invariant: A remote host may only be connected by ONE method at a time
 * (`ssh` OR `tailcat`, never both). If a host is connected via Tailcat,
 * connecting it via SSH is refused (and vice versa) until the existing
 * connection is removed.
 */

import { DEFAULT_LATTICE_PORT } from './lattice-ports.mjs'

export function normalizeLabel(label) {
	return String(label || '')
		.trim()
		.toLowerCase();
}

export function normalizeSshHost(ssh) {
	const raw = String(ssh || '').trim().toLowerCase();
	if (!raw) return '';
	const withoutUser = raw.includes('@') ? raw.slice(raw.lastIndexOf('@') + 1) : raw;
	// Strip optional :port (unless IPv6 bracketed)
	if (withoutUser.startsWith('[')) {
		const end = withoutUser.indexOf(']');
		return end > 0 ? withoutUser.slice(1, end) : withoutUser;
	}
	const colon = withoutUser.indexOf(':');
	return colon > 0 ? withoutUser.slice(0, colon) : withoutUser;
}

export function normalizeTailcatAddress(address) {
	const raw = String(address || '').trim();
	if (!raw) return '';
	// Strip accidental scheme if pasted with one; tailcat addresses are case-sensitive base58/base64url
	const cleaned = raw.replace(/^[a-z]+:\/\//i, '').split('/')[0].trim();
	// DNS names are case-insensitive; `tc...` addresses preserve case for exact comparison
	return cleaned.startsWith('tc') ? cleaned : cleaned.toLowerCase();
}

export function normalizeEndpointHost(endpoint) {
	return normalizeTailcatAddress(endpoint);
}

export function machineMode(machine) {
	if (!machine || typeof machine !== 'object') return 'ssh';
	if (machine.mode === 'tailcat' || machine.tailcat) return 'tailcat';
	if (machine.mode === 'ssh' || machine.mode === 'direct' || machine.ssh) return 'ssh';
	return 'tailcat';
}

export function machineRemotePort(machine) {
	const p = Number(machine?.remote_port)
	return Number.isInteger(p) && p > 0 && p <= 65535 ? p : DEFAULT_LATTICE_PORT
}

export function machineHost(machine) {
	if (!machine || typeof machine !== 'object') return ''
	const port = machineRemotePort(machine)
	if (machine.tailcat) return `${normalizeTailcatAddress(machine.tailcat)}:${port}`
	if (machine.endpoint) return `${normalizeTailcatAddress(machine.endpoint)}:${port}`
	if (machine.ssh) {
		const host = normalizeSshHost(machine.ssh)
		return host ? `${host}:${port}` : ''
	}
	return ''
}

/**
 * Find any existing machine representing the same host as `candidate`.
 * Matches by:
 *   1. Normalized label (case-insensitive)
 *   2. Normalized host / Tailcat address
 *   3. Optional daemon_fingerprint (when both sides have a verified daemon id)
 */
export function findHostConflict(existingList, candidate) {
	const candLabel = normalizeLabel(candidate.label);
	const candHost = machineHost(candidate);
	const candFingerprint = candidate.daemon_fingerprint ? String(candidate.daemon_fingerprint) : '';

	for (const existing of existingList || []) {
		if (!existing) continue;
		const existLabel = normalizeLabel(existing.label);
		const existHost = machineHost(existing);
		const existFingerprint = existing.daemon_fingerprint ? String(existing.daemon_fingerprint) : '';

		if (candLabel && existLabel && candLabel === existLabel) {
			return { existing, reason: 'label' };
		}
		if (candHost && existHost && candHost === existHost) {
			return { existing, reason: 'host' };
		}
		if (candFingerprint && existFingerprint && candFingerprint === existFingerprint) {
			return { existing, reason: 'daemon' };
		}
	}
	return null;
}

export function conflictErrorMessage(conflict, requestedMode) {
	const existingMode = machineMode(conflict.existing);
	const existingName = conflict.existing.label || conflict.existing.id || 'host';
	const existingLabel = existingMode === 'tailcat' ? 'Tailcat' : 'SSH';
	const requestedLabel = requestedMode === 'tailcat' ? 'Tailcat' : 'SSH';

	if (existingMode !== requestedMode) {
		return `Host "${existingName}" is already connected via ${existingLabel} and cannot also be connected via ${requestedLabel}. Remove the ${existingLabel} connection first — only one connection method per host is allowed.`;
	}
	return `Host "${existingName}" is already connected via ${existingLabel}.`;
}

/**
 * Returns true if an SSH entry should NOT be started because the same host
 * already has a Tailcat connection configured.
 */
export function isBlockedByTailcat(allMachines, sshMachine) {
	if (machineMode(sshMachine) !== 'ssh') return false;
	const tailcats = (allMachines || []).filter(
		(item) => item && item.id !== sshMachine.id && machineMode(item) === 'tailcat'
	);
	return findHostConflict(tailcats, sshMachine) !== null;
}

/**
 * Pure evaluator for automatic cleanup of long-disconnected remote machines.
 *
 * Rules:
 *  - Default policy: enabled = true, threshold = 96 hours (4 days).
 *  - Connected machines always clear `disconnected_since` back to null.
 *  - Machines with `never_auto_remove === true` are ALWAYS preserved (e.g. a laptop powered off for a week).
 *  - When `auto_remove_offline_enabled === false`, no machines are ever removed.
 *  - Otherwise, any machine disconnected for >= `auto_remove_offline_hours * 3_600_000` ms is returned in `removed`.
 */
export function evaluateOfflineMachineCleanup(
	machines,
	runtimeStates = {},
	{ auto_remove_offline_enabled = true, auto_remove_offline_hours = 96, graceActive = false } = {},
	nowMs = Date.now()
) {
	const enabled = Boolean(auto_remove_offline_enabled)
	const hours = Number(auto_remove_offline_hours)
	const cutoffMs = enabled && !graceActive && Number.isFinite(hours) && hours > 0 ? hours * 3_600_000 : null
	const kept = []
	const removed = []
	let mutated = false

	for (const item of machines || []) {
		if (!item || !item.id) continue
		const rt = runtimeStates[item.id]
		const status = rt?.status || 'reconnecting'
		const isConnected = status === 'connected'
		let nextItem = item

		if (isConnected) {
			if (item.disconnected_since) {
				nextItem = { ...item, disconnected_since: null }
				mutated = true
			}
			kept.push(nextItem)
			continue
		}

		// Disconnected (`offline`, `reconnecting`, or `degraded` with no live link)
		let disconnectedSince = Number(item.disconnected_since)
		if (!Number.isFinite(disconnectedSince) || disconnectedSince <= 0) {
			// Seed from last_seen_at if available, otherwise start the clock now so newly upgraded
			// or freshly added offline machines never vanish unexpectedly on first boot.
			const rtSeen = Number(rt?.last_seen_at)
			disconnectedSince = Number.isFinite(rtSeen) && rtSeen > 0 ? rtSeen : nowMs
			nextItem = { ...item, disconnected_since: disconnectedSince }
			mutated = true
		}

		const pinned = Boolean(nextItem.never_auto_remove)
		if (!pinned && cutoffMs !== null && nowMs - disconnectedSince >= cutoffMs) {
			removed.push(nextItem)
			mutated = true
			continue
		}
		kept.push(nextItem)
	}

	return { kept, removed, mutated }
}
