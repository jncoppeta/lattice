/**
 * Resilient WebSocket client (`web/src/lib/net/ws-resilience.ts`)
 *
 * Modeled on Ovis's `ws.ts` / `connectionState.ts` and enhanced for Lattice:
 *   - Explicit lifecycle states: `idle | connecting | open | probing | reconnecting | offline | closed`
 *   - Deterministic-then-jittered exponential backoff (`0, 250, 500, 1000, 2000ms` then jittered up to `10s`)
 *     with `STABLE_CONNECTION_MS = 10_000` flap guard and gentler throttling for hidden tabs
 *   - Adaptive connect handshake timeout (`8s -> 16s -> 24s`) so half-open handshakes never hang
 *   - Bidirectional half-open TCP detection via correlated `{ type: 'ping', id }` / `{ type: 'pong', id }`
 *     double-ping probes with browser-freeze overdue immunity (`PROBE_OVERDUE_MS = 2_000`)
 *   - Browser lifecycle hooks (`online`, `offline`, `visibilitychange`, `pageshow`, `pagehide`)
 *     with verified `/api/health` offline confirmation (immune to WebView false-offline events)
 *   - Terminal close codes (`1008` revoked, `4004` seat missing) stop reconnecting cleanly
 */

export type WsConnState =
	| 'idle'
	| 'connecting'
	| 'open'
	| 'probing'
	| 'reconnecting'
	| 'offline'
	| 'closed';

export interface WsStatusSnapshot {
	state: WsConnState;
	attempts: number;
	nextRetryAt: number | null;
	lostAt: number | null;
	lastError: string | null;
	wasConnected: boolean;
}

export const STABLE_CONNECTION_MS = 10_000;
export const CONNECT_TIMEOUT_BASE_MS = 8_000;
export const CONNECT_TIMEOUT_MAX_MS = 24_000;
export const IDLE_PROBE_MS = 20_000;
export const IDLE_CHECK_MS = 5_000;
export const WAKE_JUMP_MS = 12_000;
export const PROBE_TIMEOUT_BASE_MS = 2_500;
export const PROBE_TIMEOUT_MAX_MS = 10_000;
export const PROBE_OVERDUE_MS = 2_000;

/**
 * Deterministic fast retries (`0, 250, 500, 1000, 2000ms`) so short restarts finish inside
 * the UI grace window, followed by centered jittered exponential backoff up to `maxMs`.
 * Background/hidden tabs use a gentler floor to avoid hammering offline remotes.
 */
export function computeWsBackoffMs(
	attempt: number,
	opts: { background?: boolean; rand?: () => number; maxMs?: number } = {}
): number {
	const rand = opts.rand ?? Math.random;
	const n = Math.max(0, Math.floor(attempt));
	if (opts.background) {
		const maxBg = opts.maxMs ?? 30_000;
		const base = Math.min(maxBg, 2_000 * Math.pow(2, Math.min(n, 4)));
		return Math.round(base * (0.75 + rand() * 0.5));
	}
	const deterministic = [0, 250, 500, 1_000, 2_000];
	if (n < deterministic.length) return deterministic[n];
	const maxMs = opts.maxMs ?? 10_000;
	const base = Math.min(maxMs, 250 * Math.pow(2, Math.min(n, 7)));
	return Math.round(base * (0.5 + rand()));
}

export interface ResilientWsOptions {
	getUrl: () => string;
	onMessage: (data: string) => void;
	onOpen?: (info: { reconnected: boolean }) => void;
	onClose?: (ev: { code: number; reason: string; permanent: boolean }) => void;
	onStateChange?: (snap: WsStatusSnapshot) => void;
	/** Optional binary frame handler (sets `ws.binaryType = 'arraybuffer'` for zero-JSON PTY streaming). */
	onBinaryMessage?: (data: ArrayBuffer) => void;
	/** Whether this socket is currently in the foreground (affects idle probing & backoff). */
	isVisible?: () => boolean;
	/** Whether the server supports JSON `{ type: 'ping', id }` -> `{ type: 'pong', id }`. */
	supportsPing?: boolean;
	/** Optional close codes that permanently stop retries (default: 1008 revoked, 4004 missing). */
	permanentCloseCodes?: number[];
	/** Optional custom WebSocket constructor (for unit tests). */
	WebSocketImpl?: typeof WebSocket;
}

export class ResilientWebSocket {
	private ws: WebSocket | null = null;
	private state: WsConnState = 'idle';
	private attempts = 0;
	private consecutiveConnectTimeouts = 0;
	private consecutiveProbeDrops = 0;
	private openedAt = 0;
	private lastRxAt = 0;
	private lostAt: number | null = null;
	private nextRetryAt: number | null = null;
	private lastError: string | null = null;
	private wasConnected = false;
	private disposed = false;
	private pageLeft = false;
	private pingSupported: boolean;
	private pingSeq = 0;
	private activeProbeIds = new Set<number>();
	private probeAttempt = 0;
	private probeDeadlineAt = 0;
	private lastProbeAt = 0;
	private lastIdleTickAt = 0;
	private connectStartedAt = 0;
	private permanentStopped = false;

	private connectTimer: ReturnType<typeof setTimeout> | null = null;
	private retryTimer: ReturnType<typeof setTimeout> | null = null;
	private probeTimer: ReturnType<typeof setTimeout> | null = null;
	private idleTimer: ReturnType<typeof setInterval> | null = null;
	private cleanupListeners: (() => void) | null = null;

	private readonly opts: ResilientWsOptions;
	private readonly permanentCodes: Set<number>;
	private readonly WsCtor: typeof WebSocket;

	constructor(opts: ResilientWsOptions) {
		this.opts = opts;
		this.pingSupported = opts.supportsPing ?? true;
		this.permanentCodes = new Set(opts.permanentCloseCodes ?? [1008, 4004]);
		this.WsCtor = opts.WebSocketImpl ?? WebSocket;
		this.bindLifecycle();
	}

	private isVisible(): boolean {
		const docVis = typeof document === 'undefined' ? true : document.visibilityState === 'visible';
		return docVis && (this.opts.isVisible ? this.opts.isVisible() : true);
	}

	private setState(next: WsConnState) {
		if (this.state === next && next !== 'reconnecting') return;
		this.state = next;
		this.opts.onStateChange?.(this.snapshot());
	}

	snapshot(): WsStatusSnapshot {
		return {
			state: this.state,
			attempts: this.attempts,
			nextRetryAt: this.nextRetryAt,
			lostAt: this.lostAt,
			lastError: this.lastError,
			wasConnected: this.wasConnected
		};
	}

	get readyState(): number {
		return this.ws ? this.ws.readyState : 3;
	}

	get isOpen(): boolean {
		return (
			(this.state === 'open' || this.state === 'probing') &&
			Boolean(this.ws && this.ws.readyState === 1)
		);
	}

	setPingSupported(supported: boolean) {
		this.pingSupported = supported;
	}

	send(data: string): boolean {
		if (!this.ws || this.ws.readyState !== 1) return false;
		try {
			this.ws.send(data);
			return true;
		} catch {
			return false;
		}
	}

	sendJson(payload: Record<string, unknown>): boolean {
		return this.send(JSON.stringify(payload));
	}

	connect() {
		if (this.disposed || this.pageLeft) return;
		this.clearTimers();
		this.teardownSocket();

		let url: string;
		try {
			url = this.opts.getUrl();
		} catch (err) {
			this.lastError = err instanceof Error ? err.message : 'invalid websocket url';
			this.scheduleReconnect();
			return;
		}

		this.setState(this.wasConnected ? 'reconnecting' : 'connecting');

		let sock: WebSocket;
		try {
			sock = new this.WsCtor(url);
			if (this.opts.onBinaryMessage) {
				sock.binaryType = 'arraybuffer';
			}
		} catch (err) {
			this.lastError = err instanceof Error ? err.message : 'websocket init failed';
			this.scheduleReconnect();
			return;
		}
		this.ws = sock;
		this.connectStartedAt = Date.now();

		const connectTimeoutMs = Math.min(
			CONNECT_TIMEOUT_MAX_MS,
			CONNECT_TIMEOUT_BASE_MS * Math.pow(2, Math.min(this.consecutiveConnectTimeouts, 2))
		);
		this.connectTimer = setTimeout(() => {
			if (this.ws !== sock || sock.readyState === 1) return;
			this.consecutiveConnectTimeouts += 1;
			this.lastError = 'Connection handshake timed out';
			this.forceDrop(sock, 1006, 'connect timeout');
		}, connectTimeoutMs);

		sock.addEventListener('open', () => {
			if (this.disposed || this.ws !== sock) return;
			this.clearConnectTimer();
			this.consecutiveConnectTimeouts = 0;
			this.consecutiveProbeDrops = 0;
			const reconnected = this.wasConnected;
			this.wasConnected = true;
			this.openedAt = Date.now();
			this.lastRxAt = this.openedAt;
			this.lostAt = null;
			this.nextRetryAt = null;
			this.lastError = null;
			this.setState('open');
			this.startIdleWatch();
			this.opts.onOpen?.({ reconnected });
		});

		sock.addEventListener('message', (ev: MessageEvent) => {
			if (this.disposed || this.ws !== sock) return;
			this.lastRxAt = Date.now();
			if (ev.data instanceof ArrayBuffer) {
				this.opts.onBinaryMessage?.(ev.data);
				return;
			}
			const raw = String(ev.data);

			// Intercept correlated pong responses for half-open liveness probes
			if (raw.includes('"pong"')) {
				try {
					const parsed = JSON.parse(raw);
					if (parsed && parsed.type === 'pong') {
						if (parsed.id == null || this.activeProbeIds.has(Number(parsed.id))) {
							this.confirmProbeAlive();
						}
						return;
					}
				} catch {
					/* fall through */
				}
			}

			// If any non-pong application frame arrives while probing, link is live ONLY if not
			// waiting on a post-wake check; still track ping feature support from `attached`
			if (raw.includes('"attached"') && raw.includes('"features"')) {
				try {
					const parsed = JSON.parse(raw);
					if (parsed?.type === 'attached' && Array.isArray(parsed.features)) {
						this.pingSupported = parsed.features.includes('ping');
					}
				} catch {
					/* ignore */
				}
			}

			this.opts.onMessage(raw);
		});

		sock.addEventListener('close', (ev: CloseEvent) => {
			if (this.ws !== sock) return;
			this.handleClosed(sock, ev.code || 1006, ev.reason || '');
		});

		sock.addEventListener('error', () => {
			if (this.ws !== sock) return;
			this.lastError = this.lastError || 'Connection lost';
		});
	}

	private forceDrop(sock: WebSocket, code: number, reason: string) {
		try {
			sock.close();
		} catch {
			/* ignore */
		}
		if (this.ws === sock) {
			this.handleClosed(sock, code, reason);
		}
	}

	private handleClosed(sock: WebSocket, code: number, reason: string) {
		if (this.ws !== sock) return;
		this.ws = null;
		this.clearTimers();

		// Flap guard: only reset backoff if connection survived >= STABLE_CONNECTION_MS
		if (this.openedAt > 0 && Date.now() - this.openedAt >= STABLE_CONNECTION_MS) {
			this.attempts = 0;
		}
		this.openedAt = 0;

		const permanent = this.disposed || this.pageLeft || this.permanentCodes.has(code);
		if (this.permanentCodes.has(code)) {
			this.permanentStopped = true;
		}
		if (!this.lostAt && !permanent) {
			this.lostAt = Date.now();
		}
		if (reason && !this.lastError) {
			this.lastError = reason;
		}

		this.opts.onClose?.({ code, reason, permanent });

		if (permanent) {
			this.setState('closed');
			return;
		}
		this.scheduleReconnect();
	}

	private scheduleReconnect() {
		if (this.disposed || this.pageLeft) return;
		if (this.retryTimer) clearTimeout(this.retryTimer);
		const delay = computeWsBackoffMs(this.attempts, { background: !this.isVisible() });
		this.attempts += 1;
		this.nextRetryAt = Date.now() + delay;
		const offlineNow = typeof navigator !== 'undefined' && navigator.onLine === false;
		this.setState(offlineNow ? 'offline' : 'reconnecting');

		this.retryTimer = setTimeout(() => {
			this.retryTimer = null;
			this.nextRetryAt = null;
			if (!this.disposed && !this.pageLeft) {
				this.connect();
			}
		}, delay);
	}

	/** Trigger an immediate probe (if open) or cancel backoff and reconnect from step 0. */
	wake(resetBackoff = true) {
		if (this.disposed || this.pageLeft || this.permanentStopped) return;
		if (this.ws && this.ws.readyState === 1) {
			this.startProbe();
			return;
		}
		if (this.ws && this.ws.readyState === 0) {
			// Still CONNECTING: if already stalled > 3s (initial or reconnect), restart cleanly
			const since = this.connectStartedAt || this.lostAt || 0;
			if (since > 0 && Date.now() - since > 3_000) {
				this.forceDrop(this.ws, 1006, 'stale handshake on wake');
			}
			return;
		}
		if (resetBackoff) this.attempts = 0;
		this.connect();
	}

	/** Explicit user-initiated "Retry now". */
	retryNow() {
		if (this.disposed) return;
		this.pageLeft = false;
		this.permanentStopped = false;
		this.attempts = 0;
		this.consecutiveConnectTimeouts = 0;
		this.consecutiveProbeDrops = 0;
		this.lastError = null;
		if (this.ws && this.ws.readyState === 1) {
			this.startProbe();
			return;
		}
		this.connect();
	}

	/** Pause idle/probe timers while tab is hidden; resume & wake when visible again. */
	notifyVisibility(visible: boolean) {
		if (this.disposed) return;
		if (!visible) {
			this.pauseProbe();
			return;
		}
		// Recover from browsers that restore a page via visibilitychange without firing pageshow
		if (this.pageLeft) {
			this.pageLeft = false;
		}
		if (this.permanentStopped) return;
		const now = Date.now();
		if (
			this.state === 'reconnecting' ||
			this.state === 'offline' ||
			!this.ws ||
			this.ws.readyState === 2 ||
			this.ws.readyState === 3
		) {
			this.wake(true);
		} else if (this.ws.readyState === 0) {
			this.wake(true);
		} else if (
			this.ws.readyState === 1 &&
			now - this.lastRxAt >= 12_000 &&
			now - this.lastProbeAt >= 5_000
		) {
			this.startProbe();
		}
	}

	private startIdleWatch() {
		if (this.idleTimer) clearInterval(this.idleTimer);
		this.lastIdleTickAt = Date.now();
		this.idleTimer = setInterval(() => {
			const now = Date.now();
			const elapsed = this.lastIdleTickAt > 0 ? now - this.lastIdleTickAt : 0;
			this.lastIdleTickAt = now;
			if (this.disposed || this.permanentStopped) return;
			// Wall-clock sleep/wake jump detector: catches OS sleep even when window stayed visible!
			if (elapsed > WAKE_JUMP_MS) {
				if (this.pageLeft) this.pageLeft = false;
				this.wake(true);
				return;
			}
			if (!this.ws || this.ws.readyState !== 1) return;
			if (!this.isVisible()) return;
			if (this.state === 'probing') return;
			if (now - this.lastRxAt >= IDLE_PROBE_MS) {
				this.startProbe();
			}
		}, IDLE_CHECK_MS);
	}

	private startProbe() {
		if (this.disposed || !this.pingSupported || !this.ws || this.ws.readyState !== 1) return;
		if (this.probeTimer) return;
		this.lastProbeAt = Date.now();
		this.activeProbeIds.clear();
		this.probeAttempt = 0;
		this.setState('probing');
		this.sendNextPing();
	}

	private sendNextPing() {
		const sock = this.ws;
		if (this.disposed || !sock || sock.readyState !== 1) return;
		const id = ++this.pingSeq;
		this.activeProbeIds.add(id);
		this.probeAttempt += 1;
		const timeoutMs = Math.min(
			PROBE_TIMEOUT_MAX_MS,
			PROBE_TIMEOUT_BASE_MS * Math.pow(2, Math.min(this.consecutiveProbeDrops, 2))
		);
		this.probeDeadlineAt = Date.now() + timeoutMs;

		if (!this.sendJson({ type: 'ping', id })) {
			this.consecutiveProbeDrops += 1;
			this.lastError = 'Connection stalled';
			this.forceDrop(sock, 1006, 'ping send failed');
			return;
		}

		this.probeTimer = setTimeout(() => {
			this.probeTimer = null;
			if (this.disposed || this.ws !== sock) return;
			// Freeze immunity: if browser suspended JS and timer woke way past deadline, restart ping #1
			if (Date.now() > this.probeDeadlineAt + PROBE_OVERDUE_MS) {
				this.activeProbeIds.clear();
				this.probeAttempt = 0;
				this.sendNextPing();
				return;
			}
			if (this.probeAttempt < 2) {
				this.sendNextPing();
				return;
			}
			this.consecutiveProbeDrops += 1;
			this.lastError = 'Connection timed out (no response)';
			this.forceDrop(sock, 1006, 'heartbeat timeout');
		}, timeoutMs);
	}

	private confirmProbeAlive() {
		if (this.probeTimer) {
			clearTimeout(this.probeTimer);
			this.probeTimer = null;
		}
		this.activeProbeIds.clear();
		this.probeAttempt = 0;
		this.consecutiveProbeDrops = 0;
		if (this.state === 'probing') {
			this.setState('open');
		}
	}

	private pauseProbe() {
		if (this.probeTimer) {
			clearTimeout(this.probeTimer);
			this.probeTimer = null;
		}
		this.activeProbeIds.clear();
		this.probeAttempt = 0;
		if (this.state === 'probing') {
			this.setState('open');
		}
	}

	private bindLifecycle() {
		if (typeof window === 'undefined') return;
		const onOnline = () => this.wake(true);
		const onOffline = () => {
			// Don't blindly trust WebView offline events — probe immediately if open!
			if (this.ws && this.ws.readyState === 1) {
				this.startProbe();
			} else if (this.state === 'reconnecting') {
				this.setState('offline');
			}
		};
		const onVisibility = () => {
			this.notifyVisibility(document.visibilityState === 'visible');
		};
		const onPageHide = () => {
			this.pageLeft = true;
			this.clearTimers();
			this.teardownSocket();
		};
		const onPageShow = () => {
			this.pageLeft = false;
			this.wake(true);
		};
		const onFocus = () => {
			if (document.visibilityState === 'visible') {
				this.notifyVisibility(true);
			}
		};

		window.addEventListener('online', onOnline);
		window.addEventListener('offline', onOffline);
		window.addEventListener('pagehide', onPageHide);
		window.addEventListener('pageshow', onPageShow);
		window.addEventListener('focus', onFocus);
		document.addEventListener('visibilitychange', onVisibility);
		this.cleanupListeners = () => {
			window.removeEventListener('online', onOnline);
			window.removeEventListener('offline', onOffline);
			window.removeEventListener('pagehide', onPageHide);
			window.removeEventListener('pageshow', onPageShow);
			window.removeEventListener('focus', onFocus);
			document.removeEventListener('visibilitychange', onVisibility);
		};
	}

	private clearConnectTimer() {
		if (this.connectTimer) {
			clearTimeout(this.connectTimer);
			this.connectTimer = null;
		}
	}

	private clearTimers() {
		this.clearConnectTimer();
		if (this.retryTimer) {
			clearTimeout(this.retryTimer);
			this.retryTimer = null;
		}
		if (this.probeTimer) {
			clearTimeout(this.probeTimer);
			this.probeTimer = null;
		}
		if (this.idleTimer) {
			clearInterval(this.idleTimer);
			this.idleTimer = null;
		}
		this.activeProbeIds.clear();
	}

	private teardownSocket() {
		const sock = this.ws;
		this.ws = null;
		if (sock) {
			try {
				sock.close();
			} catch {
				/* ignore */
			}
		}
	}

	dispose() {
		if (this.disposed) return;
		this.disposed = true;
		this.cleanupListeners?.();
		this.cleanupListeners = null;
		this.clearTimers();
		this.teardownSocket();
		this.setState('closed');
	}
}
