/**
 * Host identity & single-connection-method policy for Lattice remote computers.
 *
 * Invariant: A remote host may only be connected by ONE method at a time
 * (`opentunnel` OR `ssh`, never both). If a host is connected via OpenTunnel,
 * connecting it via SSH is refused (and vice versa) until the existing
 * connection is removed.
 */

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

export function normalizeEndpointHost(endpoint) {
	const raw = String(endpoint || '').trim().toLowerCase();
	if (!raw) return '';
	try {
		const url = new URL(/^https?:\/\//.test(raw) ? raw : `https://${raw}`);
		return url.hostname.toLowerCase();
	} catch {
		return raw.split('/')[0].split(':')[0];
	}
}

export function machineMode(machine) {
	if (!machine || typeof machine !== 'object') return 'opentunnel';
	return machine.mode === 'ssh' || machine.mode === 'direct' ? 'ssh' : 'opentunnel';
}

export function machineHost(machine) {
	if (!machine || typeof machine !== 'object') return '';
	if (machine.endpoint) return normalizeEndpointHost(machine.endpoint);
	if (machine.ssh) return normalizeSshHost(machine.ssh);
	return '';
}

/**
 * Find any existing machine representing the same host as `candidate`.
 * Matches by:
 *   1. Normalized label (case-insensitive)
 *   2. Normalized host / endpoint hostname (ignoring user@ and :port)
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
	const existingLabel = existingMode === 'opentunnel' ? 'OpenTunnel' : 'SSH';
	const requestedLabel = requestedMode === 'opentunnel' ? 'OpenTunnel' : 'SSH';

	if (existingMode !== requestedMode) {
		return `Host "${existingName}" is already connected via ${existingLabel} and cannot also be connected via ${requestedLabel}. Remove the ${existingLabel} connection first — only one connection method per host is allowed.`;
	}
	return `Host "${existingName}" is already connected via ${existingLabel}.`;
}

/**
 * Returns true if an SSH entry should NOT be started because the same host
 * already has an OpenTunnel connection configured.
 */
export function isBlockedByOpenTunnel(allMachines, sshMachine) {
	if (machineMode(sshMachine) !== 'ssh') return false;
	const opentunnels = (allMachines || []).filter(
		(item) => item && item.id !== sshMachine.id && machineMode(item) === 'opentunnel'
	);
	return findHostConflict(opentunnels, sshMachine) !== null;
}
