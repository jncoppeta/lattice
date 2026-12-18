<script lang="ts">
	import { onDestroy } from 'svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import {
		formatTurnDuration,
		type AgentNotification,
		type AgentNotificationKind
	} from '$lib/terminal/notifications';

	interface CardTimer {
		remainingMs: number;
		startedAt: number;
		timer: ReturnType<typeof setTimeout> | null;
		paused: boolean;
		revision: number;
	}

	const timers = new Map<string, CardTimer>();
	let exitingIds = $state<Record<string, boolean>>({});
	let pausedIds = $state<Record<string, boolean>>({});
	function displayHarnessLabel(notif: AgentNotification): string {
		const rawModel = (notif.model || '').trim();
		const lowerModel = rawModel.toLowerCase();
		const byHarness: Record<string, string> = {
			opencode: 'OpenCode',
			codex: 'Codex',
			claude: 'Claude',
			grok: 'Grok Build',
			agy: 'AGY',
			gemini: 'Gemini',
			terminal: 'Terminal',
			shell: 'Terminal'
		};
		const harnessName = byHarness[String(notif.harness || '').toLowerCase()];
		if (!rawModel || lowerModel === 'agent' || lowerModel === String(notif.harness || '').toLowerCase() || byHarness[lowerModel]) {
			return harnessName || byHarness[lowerModel] || rawModel || 'Agent';
		}
		return rawModel;
	}

	let lastAnnounced = $derived.by(() => {
		const top = lattice.agentNotifications[0];
		return top ? `${displayTitle(top)}: ${displayHarnessLabel(top)} ${statusWord(top.kind)}` : '';
	});

	function displayTitle(notif: AgentNotification): string {
		const tab = (notif.tabTitle || '').trim();
		const ws = (notif.workspaceName || '').trim();
		const genericTab = /^(shell|sh|chat|terminal|opencode|codex|claude|grok|grok build|agy)$/i.test(tab);
		if (ws && (!tab || genericTab) && ws.toLowerCase() !== tab.toLowerCase()) {
			return tab && !/^(shell|sh)$/i.test(tab) ? `${ws} · ${tab}` : ws;
		}
		return tab || ws || notif.model;
	}

	function statusWord(kind: AgentNotificationKind): string {
		if (kind === 'blocked') return 'Needs input';
		if (kind === 'error') return 'Error';
		if (kind === 'ended') return 'Ended';
		return 'Done';
	}

	function statusColor(kind: AgentNotificationKind): string {
		if (kind === 'blocked') return '#FBBF24';
		if (kind === 'error') return '#F87171';
		if (kind === 'ended') return '#A1A1AA';
		return '#4ADE80';
	}

	function clearCardTimer(id: string) {
		const entry = timers.get(id);
		if (entry?.timer) clearTimeout(entry.timer);
		timers.delete(id);
	}

	function scheduleDismiss(notif: AgentNotification) {
		const existing = timers.get(notif.id);
		if (existing && existing.revision === notif.revision) return;
		if (existing?.timer) clearTimeout(existing.timer);
		const holdMs = notif.holdMs;
		const entry: CardTimer = {
			remainingMs: holdMs,
			startedAt: Date.now(),
			paused: false,
			revision: notif.revision,
			timer: setTimeout(() => triggerExit(notif.id), holdMs)
		};
		timers.set(notif.id, entry);
	}

	function pauseCard(id: string) {
		const entry = timers.get(id);
		if (!entry || entry.paused) return;
		entry.paused = true;
		if (entry.timer) {
			clearTimeout(entry.timer);
			entry.timer = null;
		}
		entry.remainingMs = Math.max(1200, entry.remainingMs - (Date.now() - entry.startedAt));
		pausedIds = { ...pausedIds, [id]: true };
	}

	function resumeCard(id: string) {
		const entry = timers.get(id);
		if (!entry || !entry.paused) return;
		entry.paused = false;
		entry.startedAt = Date.now();
		entry.timer = setTimeout(() => triggerExit(id), entry.remainingMs);
		const { [id]: _removed, ...rest } = pausedIds;
		pausedIds = rest;
	}

	function triggerExit(id: string) {
		clearCardTimer(id);
		if (exitingIds[id]) return;
		exitingIds = { ...exitingIds, [id]: true };
		const reduced =
			typeof window !== 'undefined' &&
			window.matchMedia?.('(prefers-reduced-motion: reduce)').matches;
		setTimeout(
			() => {
				lattice.dismissAgentNotification(id);
				const { [id]: _e, ...restExit } = exitingIds;
				exitingIds = restExit;
				const { [id]: _p, ...restPaused } = pausedIds;
				pausedIds = restPaused;
			},
			reduced ? 130 : 330
		);
	}

	function jumpTo(notif: AgentNotification) {
		if (notif.workspaceId && notif.tabId && notif.seatId) {
			lattice.focusPane(notif.workspaceId, notif.tabId, notif.seatId);
			lattice.markPaneSeen(notif.seatId);
			if (lattice.isMobile) lattice.sidebarOpen = false;
		}
		triggerExit(notif.id);
	}

	// Zero-re-render swipe-up-to-dismiss directly via CSS custom property `--drag-y`
	function attachSwipeDismiss(node: HTMLElement, id: string) {
		let active = false;
		let pointerId = -1;
		let startY = 0;
		let lastY = 0;
		let lastT = 0;
		let velocity = 0;
		let dragged = false;

		const onPointerDown = (e: PointerEvent) => {
			if (e.button !== 0 && e.pointerType === 'mouse') return;
			if ((e.target as HTMLElement | null)?.closest('[data-notif-close]')) return;
			active = true;
			pointerId = e.pointerId;
			startY = e.clientY;
			lastY = e.clientY;
			lastT = e.timeStamp;
			velocity = 0;
			dragged = false;
			pauseCard(id);
			try {
				node.setPointerCapture(pointerId);
			} catch {
				/* ignore */
			}
		};

		const onPointerMove = (e: PointerEvent) => {
			if (!active || e.pointerId !== pointerId) return;
			const dy = e.clientY - startY;
			if (!dragged && Math.abs(dy) >= 6) {
				dragged = true;
				node.dataset.dragging = 'true';
			}
			if (!dragged) return;
			const dt = Math.max(1, e.timeStamp - lastT);
			velocity = (e.clientY - lastY) / dt;
			lastY = e.clientY;
			lastT = e.timeStamp;
			const clamped = dy > 0 ? Math.min(18, dy * 0.28) : Math.max(-96, dy);
			node.style.setProperty('--drag-y', `${clamped.toFixed(1)}px`);
		};

		const finish = (e: PointerEvent) => {
			if (!active || e.pointerId !== pointerId) return;
			active = false;
			const dy = e.clientY - startY;
			delete node.dataset.dragging;
			try {
				node.releasePointerCapture(pointerId);
			} catch {
				/* ignore */
			}
			if (dragged && (dy <= -18 || velocity <= -0.35)) {
				node.style.setProperty('--drag-y', '-38px');
				triggerExit(id);
				return;
			}
			node.style.setProperty('--drag-y', '0px');
			resumeCard(id);
			if (dragged) {
				const swallowClick = (ev: MouseEvent) => {
					ev.preventDefault();
					ev.stopImmediatePropagation();
				};
				node.addEventListener('click', swallowClick, { capture: true, once: true });
				setTimeout(() => node.removeEventListener('click', swallowClick, { capture: true }), 80);
			}
		};

		node.addEventListener('pointerdown', onPointerDown);
		node.addEventListener('pointermove', onPointerMove);
		node.addEventListener('pointerup', finish);
		node.addEventListener('pointercancel', finish);

		return () => {
			node.removeEventListener('pointerdown', onPointerDown);
			node.removeEventListener('pointermove', onPointerMove);
			node.removeEventListener('pointerup', finish);
			node.removeEventListener('pointercancel', finish);
		};
	}

	$effect(() => {
		const list = lattice.agentNotifications;
		const liveIds = new Set(list.map((n) => n.id));
		for (const id of timers.keys()) {
			if (!liveIds.has(id)) clearCardTimer(id);
		}
		for (const notif of list) {
			scheduleDismiss(notif);
		}
	});

	onDestroy(() => {
		for (const id of timers.keys()) clearCardTimer(id);
	});
</script>

<!-- Accessible screen-reader announcement region -->
<p class="sr-only" aria-live="polite" aria-atomic="true">{lastAnnounced}</p>

{#if lattice.agentNotifications.length > 0}
	<div
		class="lattice-island-stage pointer-events-none fixed inset-x-0 top-0 z-50 flex flex-col items-center gap-2 px-3.5"
		data-agent-notifications
	>
		{#each lattice.agentNotifications as notif, idx (notif.id)}
			{@const isExiting = Boolean(exitingIds[notif.id])}
			{@const isPaused = Boolean(pausedIds[notif.id])}
			{@const durLabel = formatTurnDuration(notif.durationMs)}
			{@const statusText = statusWord(notif.kind)}
			{@const accent = statusColor(notif.kind)}
			{@const titleText = displayTitle(notif)}
			{@const harnessLabel = displayHarnessLabel(notif)}
			<div
				role="group"
				aria-label="{titleText} notification"
				{@attach (node) => attachSwipeDismiss(node, notif.id)}
				onpointerenter={() => pauseCard(notif.id)}
				onpointerleave={() => resumeCard(notif.id)}
				onfocusin={() => pauseCard(notif.id)}
				onfocusout={() => resumeCard(notif.id)}
				data-agent-notification={notif.id}
				data-notif-seat={notif.seatId}
				data-notif-kind={notif.kind}
				data-notif-harness={notif.harness}
				data-notif-state={isExiting ? 'exiting' : 'visible'}
				style="--notif-accent: {accent}; --notif-hold: {notif.holdMs}ms; --stack-scale: {idx === 0 ? 1 : idx === 1 ? 0.96 : 0.92};"
				class="lattice-island pointer-events-auto relative flex h-[50px] w-full max-w-[380px] items-center justify-between overflow-hidden rounded-full select-none {isExiting
					? 'is-exiting'
					: 'is-entering'}"
			>
				<!-- Click-to-jump area -->
				<button
					type="button"
					onclick={() => jumpTo(notif)}
					data-notif-jump
					aria-label="{titleText}, {harnessLabel} {statusText}. Jump to pane"
					class="island-content flex h-full min-w-0 flex-1 items-center gap-[11px] rounded-full bg-transparent pr-2 pl-[9px] text-left focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-sky-400"
				>
					<span class="icon-well flex h-8 w-8 shrink-0 items-center justify-center rounded-full">
						<HarnessIcon harness={notif.harness} branded={true} class="h-4 w-4" />
					</span>

					<span class="flex min-w-0 flex-1 flex-col gap-[1px]">
						<span class="island-title truncate">{titleText}</span>
						<span class="island-sub truncate">
							{harnessLabel} · <span class="island-status" style="color: {accent};">{statusText}</span
							>{#if durLabel}<span class="island-dur">&nbsp;·&nbsp;{durLabel}</span>{/if}
						</span>
					</span>
				</button>

				<!-- Circular dismiss button -->
				<button
					type="button"
					onclick={() => triggerExit(notif.id)}
					data-notif-close
					aria-label="Dismiss"
					title="Dismiss"
					class="island-content close-btn mr-[9px] flex h-[30px] w-[30px] shrink-0 items-center justify-center rounded-full p-0"
				>
					<svg width="12" height="12" viewBox="0 0 16 16" fill="none" aria-hidden="true">
						<path
							d="M4.5 4.5L11.5 11.5M11.5 4.5L4.5 11.5"
							stroke="currentColor"
							stroke-width="1.5"
							stroke-linecap="round"
						/>
					</svg>
				</button>

				<!-- Subtle bottom countdown shimmer hairline (pauses smoothly on hover/focus) -->
				{#key notif.revision}
					<div
						class={[
							'lattice-island-progress pointer-events-none absolute right-5 bottom-0 left-5 h-[1.5px] origin-left rounded-full opacity-65',
							{ 'is-paused': isPaused }
						]}
						style="background: linear-gradient(90deg, var(--notif-accent), rgba(255,255,255,0.28));"
						aria-hidden="true"
					></div>
				{/key}
			</div>
		{/each}
	</div>
{/if}

<style>
	.lattice-island-stage {
		padding-top: calc(env(safe-area-inset-top, 0px) + 14px);
	}

	.lattice-island {
		--drag-y: 0px;
		background: #040405;
		border: 1px solid rgba(255, 255, 255, 0.1);
		box-shadow:
			inset 0 1px 0 rgba(255, 255, 255, 0.07),
			0 14px 34px rgba(0, 0, 0, 0.8);
		transform: translate3d(0, var(--drag-y), 0) scale(var(--stack-scale, 1));
		transform-origin: center top;
		transition: transform 200ms cubic-bezier(0.22, 1, 0.36, 1);
		touch-action: pan-x;
		will-change: transform, opacity;
	}

	.lattice-island:global([data-dragging='true']) {
		transition: none;
	}

	.icon-well {
		background: #111114;
		border: 1px solid rgba(255, 255, 255, 0.08);
	}

	.island-title {
		font-size: 12.5px;
		font-weight: 600;
		color: #f4f4f5;
		letter-spacing: -0.015em;
		line-height: 1.25;
	}

	.island-sub {
		font-family: 'JetBrains Mono', ui-monospace, SFMono-Regular, Menlo, monospace;
		font-size: 10.5px;
		color: #71717a;
		line-height: 1.2;
	}

	.island-status {
		font-weight: 500;
	}

	.island-dur {
		color: #52525b;
	}

	.close-btn {
		border: 1px solid rgba(255, 255, 255, 0.06);
		background: #0e0e11;
		color: #71717a;
		cursor: pointer;
		transition:
			background-color 140ms ease,
			color 140ms ease,
			border-color 140ms ease;
	}

	.close-btn:hover {
		background: #19191e;
		border-color: rgba(255, 255, 255, 0.12);
		color: #f4f4f5;
	}

	/* Ovis-inspired GPU Dynamic Island droplet pop-in & fold-out spring physics (0 layout thrash) */
	.lattice-island.is-entering {
		animation: lattice-droplet-in 420ms cubic-bezier(0.24, 1.18, 0.38, 1) both;
	}

	.lattice-island.is-entering .island-content {
		animation: lattice-content-reveal 220ms 120ms ease-out both;
	}

	.lattice-island.is-exiting {
		animation: lattice-droplet-out 310ms 60ms cubic-bezier(0.5, 0, 0.72, 1) both;
		pointer-events: none;
	}

	.lattice-island.is-exiting .island-content {
		animation: lattice-content-hide 110ms ease-out both;
	}

	.lattice-island-progress {
		animation: lattice-progress-drain var(--notif-hold, 4800ms) linear forwards;
	}

	.lattice-island-progress.is-paused {
		animation-play-state: paused;
	}

	@keyframes lattice-droplet-in {
		0% {
			opacity: 0;
			transform: translate3d(0, -26px, 0) scaleX(0.3) scaleY(0.76);
		}
		24% {
			opacity: 1;
		}
		100% {
			opacity: 1;
			transform: translate3d(0, var(--drag-y), 0) scaleX(var(--stack-scale, 1))
				scaleY(var(--stack-scale, 1));
		}
	}

	@keyframes lattice-droplet-out {
		0% {
			opacity: 1;
			transform: translate3d(0, var(--drag-y), 0) scaleX(var(--stack-scale, 1))
				scaleY(var(--stack-scale, 1));
		}
		75% {
			opacity: 0.75;
		}
		100% {
			opacity: 0;
			transform: translate3d(0, -22px, 0) scaleX(0.3) scaleY(0.76);
		}
	}

	@keyframes lattice-content-reveal {
		from {
			opacity: 0;
			transform: scale(0.96);
		}
		to {
			opacity: 1;
			transform: scale(1);
		}
	}

	@keyframes lattice-content-hide {
		from {
			opacity: 1;
		}
		to {
			opacity: 0;
		}
	}

	@keyframes lattice-progress-drain {
		from {
			transform: scaleX(1);
		}
		to {
			transform: scaleX(0);
		}
	}

	@media (prefers-reduced-motion: reduce) {
		.lattice-island.is-entering {
			animation: lattice-fade-in 120ms ease-out both;
		}
		.lattice-island.is-entering .island-content {
			animation: none;
		}
		.lattice-island.is-exiting {
			animation: lattice-fade-out 110ms ease-in both;
		}
		.lattice-island.is-exiting .island-content {
			animation: none;
		}
	}

	@keyframes lattice-fade-in {
		from {
			opacity: 0;
		}
		to {
			opacity: 1;
		}
	}

	@keyframes lattice-fade-out {
		from {
			opacity: 1;
		}
		to {
			opacity: 0;
		}
	}
</style>
