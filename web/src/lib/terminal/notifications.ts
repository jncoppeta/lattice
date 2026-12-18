/**
 * Agent completion & attention notification engine + Web Audio chime synthesizer.
 *
 * Improves on Ovis's Droplet with:
 * - Bounded visible stack (up to 3 simultaneous cards) with per-pane upsert/coalescing
 * - First-class semantic kinds (`done`, `blocked`, `error`, `ended`)
 * - Turn-duration tracking and hover/focus remaining-time pause accounting
 * - Zero-asset synthesized Web Audio chimes with BroadcastChannel cross-tab deduplication
 */

import type { HarnessKind } from '$lib/types';

export type AgentNotificationKind = 'done' | 'blocked' | 'error' | 'ended';

export interface AgentNotification {
	id: string;
	seatId: string;
	workspaceId: string;
	workspaceName: string;
	tabId: string;
	tabTitle: string;
	target: string;
	harness: HarnessKind;
	model: string;
	kind: AgentNotificationKind;
	headline: string;
	detail: string;
	durationMs: number | null;
	createdAt: number;
	holdMs: number;
	/** Monotonic counter bumped on in-place coalesce so the CSS countdown bar resets cleanly. */
	revision: number;
}

export interface AgentTransitionInput {
	seatId: string;
	workspaceId: string;
	workspaceName: string;
	tabId: string;
	tabTitle: string;
	target: string;
	harness: HarnessKind;
	model: string;
	nextState: 'idle' | 'working' | 'blocked' | 'done' | 'error';
	message?: string;
	kind?: string;
	isActivePane: boolean;
	isShell: boolean;
	now?: number;
}

export const MAX_VISIBLE_NOTIFICATIONS = 3;
export const REPEAT_DEDUPE_MS = 500;
export const SHELL_ACTIVE_MIN_TURN_MS = 1500;
export const DEFAULT_HOLD_MS: Record<AgentNotificationKind, number> = {
	done: 4800,
	blocked: 7200,
	error: 6800,
	ended: 3800
};

export function formatTurnDuration(ms: number | null | undefined): string {
	if (!ms || !Number.isFinite(ms) || ms < 800) return '';
	const secs = Math.round(ms / 1000);
	if (secs < 60) return `${secs}s`;
	const mins = Math.floor(secs / 60);
	const rem = secs % 60;
	return rem > 0 ? `${mins}m ${rem}s` : `${mins}m`;
}

export function createNotificationTracker() {
	const prevStates = new Map<string, string>();
	const turnStartedAt = new Map<string, number>();
	const lastNotifiedAt = new Map<string, number>();
	let seq = 0;

	function pruneDedupe(now: number) {
		if (lastNotifiedAt.size <= 64) return;
		for (const [k, ts] of lastNotifiedAt.entries()) {
			if (now - ts > 10_000) lastNotifiedAt.delete(k);
		}
	}

	return {
		seed(seatId: string, state: string, now = Date.now()) {
			prevStates.set(seatId, state);
			if (state === 'working' || state === 'blocked') {
				if (!turnStartedAt.has(seatId)) turnStartedAt.set(seatId, now);
			}
		},

		evaluate(
			input: AgentTransitionInput
		): { emit?: AgentNotification; dismissBlockedSeatId?: string } {
			const now = input.now ?? Date.now();
			const prev = prevStates.get(input.seatId);
			prevStates.set(input.seatId, input.nextState);

			// Track busy turn duration across working <-> blocked transitions
			if (input.nextState === 'working' || input.nextState === 'blocked') {
				if (!turnStartedAt.has(input.seatId)) {
					turnStartedAt.set(input.seatId, now);
				}
			}

			// First sighting only seeds baseline state — never fires stale alerts on page load
			if (prev === undefined || prev === input.nextState) {
				return {};
			}

			const dismissBlockedSeatId =
				prev === 'blocked' && input.nextState !== 'blocked' ? input.seatId : undefined;

			let emitKind: AgentNotificationKind | null = null;
			let durationMs: number | null = null;

			if (input.nextState === 'done') {
				emitKind = 'done';
				const started = turnStartedAt.get(input.seatId);
				durationMs = started !== undefined ? Math.max(0, now - started) : null;
				turnStartedAt.delete(input.seatId);
			} else if (input.nextState === 'idle' && prev === 'working') {
				const started = turnStartedAt.get(input.seatId);
				durationMs = started !== undefined ? Math.max(0, now - started) : null;
				turnStartedAt.delete(input.seatId);
				// Notify on coding-harness completion, background shell completion, or long active shell runs
				const longEnoughShell =
					!input.isActivePane || (durationMs !== null && durationMs >= SHELL_ACTIVE_MIN_TURN_MS);
				if (!input.isShell || longEnoughShell) {
					emitKind = 'done';
				}
			} else if (input.nextState === 'blocked') {
				emitKind = 'blocked';
			} else if (input.nextState === 'error') {
				emitKind = 'error';
				const started = turnStartedAt.get(input.seatId);
				durationMs = started !== undefined ? Math.max(0, now - started) : null;
				turnStartedAt.delete(input.seatId);
			} else if (input.nextState === 'idle') {
				turnStartedAt.delete(input.seatId);
			}

			if (!emitKind) {
				return { dismissBlockedSeatId };
			}

			const dedupeKey = `${input.seatId}:${emitKind}`;
			const lastAt = lastNotifiedAt.get(dedupeKey) ?? 0;
			if (now - lastAt < REPEAT_DEDUPE_MS) {
				return { dismissBlockedSeatId };
			}
			lastNotifiedAt.set(dedupeKey, now);
			pruneDedupe(now);

			const headline =
				emitKind === 'done'
					? 'Finished work'
					: emitKind === 'blocked'
						? input.kind === 'permission'
							? 'Permission needed'
							: 'Needs your input'
						: emitKind === 'error'
							? 'Attention needed'
							: 'Session ended';

			const cleanMsg = (input.message || '').trim().slice(0, 120);
			const detail =
				cleanMsg ||
				(emitKind === 'done'
					? `${input.model} is ready`
					: emitKind === 'blocked'
						? `${input.model} is waiting for a reply`
						: `${input.model} reported an error`);

			return {
				dismissBlockedSeatId,
				emit: {
					id: `notif-${now}-${++seq}`,
					seatId: input.seatId,
					workspaceId: input.workspaceId,
					workspaceName: input.workspaceName,
					tabId: input.tabId,
					tabTitle: input.tabTitle,
					target: input.target,
					harness: input.harness,
					model: input.model,
					kind: emitKind,
					headline,
					detail,
					durationMs,
					createdAt: now,
					holdMs: DEFAULT_HOLD_MS[emitKind],
					revision: 1
				}
			};
		},

		pruneSeats(validSeatIds: Set<string>) {
			for (const id of prevStates.keys()) {
				if (!validSeatIds.has(id)) {
					prevStates.delete(id);
					turnStartedAt.delete(id);
				}
			}
		}
	};
}

/**
 * Upsert a notification into a bounded stack (max 3), coalescing in-place if the same
 * seatId already has a live card so rapid state changes never create duplicate pills.
 */
export function upsertNotification(
	list: readonly AgentNotification[],
	incoming: AgentNotification,
	maxVisible = MAX_VISIBLE_NOTIFICATIONS
): AgentNotification[] {
	const existingIdx = list.findIndex((n) => n.seatId && n.seatId === incoming.seatId);
	if (existingIdx !== -1) {
		const prev = list[existingIdx];
		const updated: AgentNotification = {
			...incoming,
			id: prev.id,
			revision: prev.revision + 1
		};
		const without = list.filter((_, i) => i !== existingIdx);
		return [updated, ...without].slice(0, maxVisible);
	}
	return [incoming, ...list].slice(0, maxVisible);
}

// ── Optional subtle Web Audio 2-note chime with cross-tab BroadcastChannel dedupe ──

let audioCtx: AudioContext | null = null;
let audioUnlocked = false;
let chimeChannel: BroadcastChannel | null = null;
const recentChimes = new Map<string, number>();

export function initAgentChimeAudio() {
	if (typeof window === 'undefined') return;
	if (!chimeChannel && typeof BroadcastChannel !== 'undefined') {
		try {
			chimeChannel = new BroadcastChannel('lattice:agent-chimes');
			chimeChannel.onmessage = (ev) => {
				const key = String(ev.data?.key || '');
				if (key) recentChimes.set(key, Date.now());
			};
		} catch {
			chimeChannel = null;
		}
	}
	const unlock = () => {
		audioUnlocked = true;
		if (audioCtx && audioCtx.state === 'suspended') {
			void audioCtx.resume().catch(() => {});
		}
	};
	window.addEventListener('pointerdown', unlock, { capture: true, once: true, passive: true });
	window.addEventListener('keydown', unlock, { capture: true, once: true, passive: true });
}

export function playAgentChime(kind: AgentNotificationKind, dedupeKey: string) {
	if (typeof window === 'undefined' || !audioUnlocked) return;
	const now = Date.now();
	const last = recentChimes.get(dedupeKey) ?? 0;
	if (now - last < 900) return;
	recentChimes.set(dedupeKey, now);
	try {
		chimeChannel?.postMessage({ key: dedupeKey });
	} catch {
		/* ignore */
	}
	const AudioCtor =
		window.AudioContext ||
		(window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
	if (!AudioCtor) return;
	try {
		if (!audioCtx) audioCtx = new AudioCtor();
		if (audioCtx.state === 'suspended') return;
		const notes =
			kind === 'blocked'
				? [587.33, 880] // D5 -> A5 gentle rising prompt
				: kind === 'error'
					? [440, 349.23] // A4 -> F4 calm alert
					: [783.99, 659.25]; // G5 -> E5 soft completion chime
		const t0 = audioCtx.currentTime;
		notes.forEach((freq, idx) => {
			if (!audioCtx) return;
			const osc = audioCtx.createOscillator();
			const gain = audioCtx.createGain();
			osc.type = 'sine';
			osc.frequency.setValueAtTime(freq, t0 + idx * 0.13);
			gain.gain.setValueAtTime(0.0001, t0 + idx * 0.13);
			gain.gain.exponentialRampToValueAtTime(0.065, t0 + idx * 0.13 + 0.02);
			gain.gain.exponentialRampToValueAtTime(0.0001, t0 + idx * 0.13 + 0.24);
			osc.connect(gain);
			gain.connect(audioCtx.destination);
			osc.start(t0 + idx * 0.13);
			osc.stop(t0 + idx * 0.13 + 0.26);
		});
	} catch {
		/* ignore audio errors */
	}
}
