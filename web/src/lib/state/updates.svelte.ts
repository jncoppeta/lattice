import { hardReloadApp } from '$lib/reload';

export interface WebUpdateInfo {
	currentVersion: string;
	revision: string | null;
	branch: string | null;
	dirty: boolean;
	webDirty?: boolean;
	isGitRepo: boolean;
	repoSlug: string | null;
	latestVersion: string;
	latestTag: string | null;
	latestRevision: string | null;
	updateAvailable: boolean;
	canAutoUpdate: boolean;
	canRebuildLocal?: boolean;
	updateMethod?: 'git' | 'github_release' | 'rebuild' | 'manual';
	blockedReason: string | null;
	checkError: string | null;
	checkedAt: string | null;
}

export interface LinkedMachineUpdateInfo {
	id: string;
	name: string;
	online: boolean;
	currentVersion: string | null;
	revision: string | null;
	latestVersion: string | null;
	updateAvailable: boolean;
	blockedByPolicy: boolean;
	blockedReason: string | null;
	status: 'available' | 'up_to_date' | 'blocked_by_policy' | 'offline' | 'unreachable';
}

export interface CliUpdateInfo {
	currentVersion: string;
	revision: string | null;
	latestVersion: string;
	latestRevision: string | null;
	updateAvailable: boolean;
	fleetUpdateAvailable?: boolean;
	updatableMachineCount?: number;
	linkedMachines?: LinkedMachineUpdateInfo[];
	canAutoUpdate: boolean;
	rpcSupported: boolean;
	source?: string | null;
	phase?: string | null;
	releaseUrl?: string | null;
	rollbackAvailable?: boolean;
	blockedReason: string | null;
	checkError: string | null;
	checkedAt: string | null;
}

export interface UpdateInstallState {
	active: boolean;
	target: 'web' | 'cli' | null;
	phase: 'idle' | 'pulling' | 'installing' | 'building' | 'restarting' | 'failed' | 'up_to_date';
	message: string | null;
	error: string | null;
	startedAt: string | null;
	finishedAt: string | null;
	machineResults?: Array<{
		id: string;
		name: string;
		status: string;
		policy_key?: string;
		message?: string;
	}>;
}

export interface UpdateNotice {
	key: string;
	kind: 'update_available' | 'just_updated' | 'error' | 'info';
	component: 'web' | 'cli';
	title: string;
	detail: string;
	unread: boolean;
	actionable: boolean;
	createdAt: string | null;
}

export interface UpdatesSnapshot {
	web: WebUpdateInfo;
	cli: CliUpdateInfo;
	install: UpdateInstallState;
	notices: UpdateNotice[];
	unreadCount: number;
	hasUpdate: boolean;
	checkedAt: string | null;
}

class UpdatesStore {
	snapshot = $state<UpdatesSnapshot | null>(null);
	loading = $state(false);
	checking = $state(false);
	installingTarget = $state<'web' | 'cli' | null>(null);
	actionError = $state<string | null>(null);
	readyToReload = $state(false);
	reloading = $state(false);

	private loadedOnce = false;
	private deferredTimer: ReturnType<typeof setTimeout> | null = null;
	private pollTimer: ReturnType<typeof setInterval> | null = null;
	private toastHandler: ((msg: string, durationMs?: number) => void) | null = null;

	setToastHandler(fn: ((msg: string, durationMs?: number) => void) | null) {
		this.toastHandler = fn;
	}

	private notifyToast(msg: string, durationMs = 4200) {
		try {
			this.toastHandler?.(msg, durationMs);
		} catch {
			/* ignore */
		}
	}

	get unreadCount(): number {
		return this.snapshot?.unreadCount ?? 0;
	}

	get hasUpdate(): boolean {
		return Boolean(this.snapshot?.hasUpdate);
	}

	get hasAttention(): boolean {
		return this.readyToReload || this.reloading || this.unreadCount > 0 || this.hasUpdate;
	}

	private prevBootId: string | null = null;
	private prevBuildId: string | null = null;

	async reloadNow(): Promise<void> {
		this.reloading = true;
		await hardReloadApp({
			force: true,
			waitForHealth: true,
			prevBootId: this.prevBootId,
			prevBuildId: this.prevBuildId
		});
	}

	private triggerAutoReload(): void {
		this.readyToReload = true;
		this.reloading = true;
		this.installingTarget = null;
		this.stopInstallPoll();
		this.notifyToast('Upgrade finished — reloading Lattice Web UI…', 5000);
		void hardReloadApp({
			delayMs: 1200,
			waitForHealth: true,
			prevBootId: this.prevBootId,
			prevBuildId: this.prevBuildId
		}).then((started) => {
			if (!started) {
				this.reloading = false;
			}
		});
	}

	private async captureCurrentHealthIds(): Promise<void> {
		try {
			const res = await fetch('/api/health', { cache: 'no-store' });
			if (!res.ok) return;
			const data = (await res.json()) as { boot_id?: string; build_id?: string };
			this.prevBootId = data?.boot_id || null;
			this.prevBuildId = data?.build_id || null;
		} catch {
			/* ignore */
		}
	}

	ensureLoaded(delayMs = 2500) {
		if (this.loadedOnce || typeof window === 'undefined') return;
		this.loadedOnce = true;
		const run = () => {
			this.deferredTimer = null;
			void this.fetchStatus();
		};
		if (delayMs <= 0) {
			run();
			return;
		}
		this.deferredTimer = setTimeout(() => {
			this.deferredTimer = null;
			if (typeof requestIdleCallback === 'function') {
				requestIdleCallback(() => void this.fetchStatus(), { timeout: 1000 });
			} else {
				void this.fetchStatus();
			}
		}, delayMs);
	}

	async fetchStatus(): Promise<UpdatesSnapshot | null> {
		if (typeof window === 'undefined') return null;
		if (this.deferredTimer) {
			clearTimeout(this.deferredTimer);
			this.deferredTimer = null;
		}
		this.loadedOnce = true;
		this.loading = true;
		try {
			const res = await fetch('/api/updates', { cache: 'no-store' });
			if (!res.ok) {
				const errBody = await res.json().catch(() => null);
				this.actionError = errBody?.error || `Update check failed (${res.status})`;
				return this.snapshot;
			}
			const data = (await res.json()) as UpdatesSnapshot;
			this.snapshot = data;
			this.actionError = null;
			if (data.install?.active) {
				this.installingTarget = data.install.target;
				this.startInstallPoll(
					data.web?.revision || null,
					data.web?.currentVersion || null,
					data.install.target || 'web'
				);
			} else if (this.installingTarget && !data.install?.active) {
				this.installingTarget = null;
				this.stopInstallPoll();
			}
			return data;
		} catch {
			return this.snapshot;
		} finally {
			this.loading = false;
		}
	}

	async checkNow(): Promise<UpdatesSnapshot | null> {
		if (typeof window === 'undefined') return null;
		this.checking = true;
		this.actionError = null;
		try {
			const res = await fetch('/api/updates/check', { method: 'POST', cache: 'no-store' });
			if (!res.ok) {
				const errBody = await res.json().catch(() => null);
				this.actionError = errBody?.error || `Update check failed (${res.status})`;
				return this.snapshot;
			}
			const data = (await res.json()) as UpdatesSnapshot;
			this.snapshot = data;
			return data;
		} catch (err) {
			this.actionError = err instanceof Error ? err.message : 'Unable to check for updates';
			return this.snapshot;
		} finally {
			this.checking = false;
		}
	}

	async ackAll(): Promise<void> {
		if (typeof window === 'undefined') return;
		if (!this.snapshot || (this.snapshot.unreadCount === 0 && this.snapshot.notices.length === 0)) return;
		try {
			const res = await fetch('/api/updates/ack', {
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({})
			});
			if (res.ok) {
				this.snapshot = (await res.json()) as UpdatesSnapshot;
			}
		} catch {
			/* ignore */
		}
	}

	async install(target: 'web' | 'cli', strategy: 'auto' | 'rebuild' | 'release' = 'auto'): Promise<boolean> {
		if (typeof window === 'undefined') return false;
		this.actionError = null;
		this.readyToReload = false;
		this.reloading = false;
		this.installingTarget = target;
		if (target === 'web') {
			await this.captureCurrentHealthIds();
		}
		this.notifyToast(
			target === 'web'
				? strategy === 'rebuild'
					? 'Rebuilding and restarting Lattice Web UI in background…'
					: 'Upgrade starting — updating Lattice Web UI in background…'
				: 'Upgrade starting — updating Lattice CLI in background…'
		);
		const prevWebRev = this.snapshot?.web?.revision || null;
		const prevWebVersion = this.snapshot?.web?.currentVersion || null;
		if (this.snapshot) {
			this.snapshot = {
				...this.snapshot,
				install: {
					active: true,
					target,
					phase: target === 'web' ? (strategy === 'rebuild' ? 'building' : 'pulling') : 'installing',
					message:
						target === 'web'
							? strategy === 'rebuild'
								? 'Rebuilding Lattice Web UI…'
								: 'Updating Lattice Web UI…'
							: 'Updating Lattice CLI…',
					error: null,
					startedAt: new Date().toISOString(),
					finishedAt: null
				}
			};
		}
		try {
			const res = await fetch('/api/updates/install', {
				method: 'POST',
				headers: {
					'content-type': 'application/json',
					'x-lattice-update': '1'
				},
				body: JSON.stringify({ target, strategy })
			});
			const body = await res.json().catch(() => ({}));
			if (!res.ok || body?.ok === false) {
				this.installingTarget = null;
				if (this.snapshot) {
					this.snapshot = {
						...this.snapshot,
						install: { ...this.snapshot.install, active: false, phase: 'failed' }
					};
				}
				this.actionError = body?.error || body?.blocked_reason || `Update failed (${res.status})`;
				this.notifyToast(`Upgrade failed: ${this.actionError}`);
				return false;
			}
			if (body?.install && this.snapshot) {
				this.snapshot = { ...this.snapshot, install: body.install };
			}
			if (res.status === 202 || body?.install?.active) {
				this.startInstallPoll(prevWebRev, prevWebVersion, target);
			} else {
				this.installingTarget = null;
				const doneMsg = body?.install?.message || 'Lattice CLI updated';
				this.notifyToast(
					target === 'web'
						? 'Upgrade finished — reloading Lattice Web UI…'
						: `Upgrade finished — ${doneMsg}`
				);
				await this.checkNow();
			}
			return true;
		} catch (err) {
			this.installingTarget = null;
			this.actionError = err instanceof Error ? err.message : 'Update request failed';
			this.notifyToast(`Upgrade failed: ${this.actionError}`);
			return false;
		}
	}

	private startInstallPoll(
		prevWebRev: string | null,
		prevWebVersion: string | null = null,
		target: 'web' | 'cli' = 'web'
	) {
		this.stopInstallPoll();
		let sawDisconnect = false;
		let sawRestarting = false;
		let attempts = 0;
		this.pollTimer = setInterval(async () => {
			attempts += 1;
			if (attempts > 180) {
				this.stopInstallPoll();
				this.installingTarget = null;
				return;
			}
			try {
				const res = await fetch('/api/updates', { cache: 'no-store' });
				if (!res.ok) {
					sawDisconnect = true;
					return;
				}
				const data = (await res.json()) as UpdatesSnapshot;
				this.snapshot = data;
				const phase = data.install?.phase;
				if (phase === 'restarting') {
					sawRestarting = true;
				}
				const webUpdated = Boolean(
					!data.install?.active &&
						((prevWebRev && data.web?.revision && data.web.revision !== prevWebRev) ||
							(prevWebVersion &&
								data.web?.currentVersion &&
								data.web.currentVersion !== prevWebVersion))
				);
				if ((sawDisconnect || sawRestarting) && !data.install?.active) {
					if (target === 'web' || webUpdated) {
						this.triggerAutoReload();
						return;
					}
					this.stopInstallPoll();
					this.installingTarget = null;
					this.notifyToast(
						`Upgrade finished — ${data.install?.message || 'Lattice CLI updated'}`
					);
					void this.checkNow();
					return;
				}
				if (webUpdated) {
					this.triggerAutoReload();
					return;
				}
				if (!data.install?.active && (phase === 'failed' || phase === 'up_to_date' || phase === 'idle')) {
					this.stopInstallPoll();
					this.installingTarget = null;
					if (phase === 'failed' && data.install?.error) {
						this.actionError = data.install.error;
						this.notifyToast(`Upgrade failed: ${data.install.error}`);
					} else if (target === 'web' && phase === 'up_to_date') {
						this.triggerAutoReload();
					} else if (target === 'cli') {
						this.notifyToast(
							`Upgrade finished — ${data.install?.message || 'Lattice CLI updated'}`
						);
					}
				}
			} catch {
				// Server is mid-restart — keep polling until it comes back up
				sawDisconnect = true;
			}
		}, 1200);
	}

	private stopInstallPoll() {
		if (this.pollTimer) {
			clearInterval(this.pollTimer);
			this.pollTimer = null;
		}
	}
}

export const updatesStore = new UpdatesStore();
