<script lang="ts">
	import {
		Pause,
		Play,
		Plus,
		Power,
		Repeat,
		ScrollText,
		Square,
		Trash2,
		X,
		Zap
	} from 'lucide-svelte';
	import { lattice } from '$lib/state/lattice.svelte';
	import type { WatchEventRecord, WatchRecord } from '$lib/types';
	import InfoPopover from './InfoPopover.svelte';

	let tab = $state<'list' | 'new'>('list');
	let targetSeatId = $state(
		lattice.watchModalTargetSeatId || lattice.activePane?.id || ''
	);
	let watchId = $state('');
	let goal = $state('');
	let message = $state('');
	let stepsText = $state('');
	let useSteps = $state(false);
	let stepLoop = $state<'once' | 'hold' | 'cycle'>('once');
	let interval = $state('3m');
	let ttl = $state('');
	let maxTicks = $state('');
	let onIdle = $state(false);
	let untilDagDone = $state(true);
	let noInitialTick = $state(false);
	let allowShell = $state(false);
	let stopOnRegex = $state('');
	let busy = $state(false);
	let errText = $state('');

	let logsForId = $state<string | null>(null);
	let logsLoading = $state(false);
	let logs = $state<WatchEventRecord[]>([]);

	const allPanes = $derived.by(() => {
		const out: Array<{ seatId: string; label: string; target: string; isAgent: boolean }> = [];
		for (const ws of lattice.workspaces) {
			const mName = lattice.computerById(ws.computerId)?.name;
			for (const t of ws.tabs) {
				for (const p of t.panes) {
					const disp = p.name || (p.model === 'Terminal' ? 'shell' : p.model);
					const isAgent = p.model !== 'Terminal';
					const localCoord = `${ws.code}:${t.code}:${p.code}`;
					const fullTarget = mName ? `${mName}:${localCoord}` : localCoord;
					out.push({
						seatId: p.id,
						label: `${ws.name} / ${disp} (${fullTarget})`,
						target: fullTarget,
						isAgent
					});
				}
			}
		}
		return out;
	});

	const runningCount = $derived(lattice.watches.filter((w) => w.status === 'running').length);
	const pausedCount = $derived(lattice.watches.filter((w) => w.status === 'paused').length);

	function fmtInterval(secs: number): string {
		if (secs < 60) return `${secs}s`;
		if (secs < 3600) {
			const m = Math.floor(secs / 60);
			const s = secs % 60;
			return s ? `${m}m${s}s` : `${m}m`;
		}
		const h = Math.floor(secs / 3600);
		const m = Math.floor((secs % 3600) / 60);
		return m ? `${h}h${m}m` : `${h}h`;
	}

	async function handleCreate(e: SubmitEvent) {
		e.preventDefault();
		errText = '';
		if (!targetSeatId) {
			errText = 'Select a target pane first.';
			return;
		}
		const steps = useSteps
			? stepsText
					.split(/\n+/)
					.map((s) => s.trim())
					.filter(Boolean)
			: [];
		if (!useSteps && !message.trim()) {
			errText = 'Repeating message is required.';
			return;
		}
		if (useSteps && steps.length === 0) {
			errText = 'Enter at least one step prompt (one per line).';
			return;
		}
		busy = true;
		try {
			await lattice.startWatch({
				id: watchId.trim() || undefined,
				target: targetSeatId,
				goal: goal.trim() || null,
				message: useSteps ? steps[0] : message.trim(),
				steps,
				step_loop: stepLoop,
				interval: interval.trim() || '3m',
				on_idle: onIdle,
				ttl: ttl.trim() || null,
				max_ticks: maxTicks.trim() ? Number(maxTicks.trim()) : null,
				no_initial_tick: noInitialTick,
				until_dag_done: untilDagDone,
				stop_on: stopOnRegex.trim() || null,
				allow_shell: allowShell
			});
			watchId = '';
			goal = '';
			message = '';
			stepsText = '';
			tab = 'list';
		} catch (err) {
			errText = err instanceof Error ? err.message : String(err);
		} finally {
			busy = false;
		}
	}

	async function openLogs(id: string) {
		if (logsForId === id) {
			logsForId = null;
			return;
		}
		logsForId = id;
		logsLoading = true;
		try {
			logs = await lattice.fetchWatchLogs(id, 40);
		} finally {
			logsLoading = false;
		}
	}

	function statusDotClass(w: WatchRecord): string {
		if (w.status === 'running') {
			return lattice.watchesGlobalEnabled ? 'bg-status-ok' : 'bg-ink-dim';
		}
		if (w.status === 'paused') return 'bg-ink-muted';
		if (w.status === 'expired') return 'bg-status-err';
		return 'bg-border-strong';
	}
</script>

<!-- svelte-ignore a11y_click_events_have_key_events a11y_no_noninteractive_element_interactions -->
<div
	role="presentation"
	class="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-3 backdrop-blur-[1px]"
	onclick={() => lattice.closeWatchModal()}
	data-watch-modal
>
	<div
		role="dialog"
		aria-modal="true"
		aria-label="Timed Watches and Goal Loops"
		tabindex="-1"
		class="flex max-h-[86vh] w-full max-w-2xl flex-col overflow-hidden rounded-lg border border-border-strong bg-panel text-ink shadow-2xl"
		onclick={(e) => e.stopPropagation()}
	>
		<!-- Header -->
		<div class="flex items-center justify-between gap-2 border-b border-border-subtle px-4 py-3">
			<div class="flex min-w-0 items-center gap-2">
				<Repeat class="h-4 w-4 shrink-0 text-ink-muted" />
				<span class="truncate text-sm font-medium text-ink">Timed Watches &amp; Goal Loops</span>
				<span class="rounded border border-border-subtle bg-elevated px-1.5 py-0.5 font-mono text-[10px] text-ink-muted">
					{runningCount} on · {pausedCount} paused
				</span>
			</div>

			<div class="flex items-center gap-2">
				<button
					type="button"
					onclick={() => void lattice.setWatchesGlobal(!lattice.watchesGlobalEnabled)}
					data-watch-global-toggle
					class="inline-flex h-7 items-center gap-1.5 rounded border px-2 text-[11px] font-medium transition-colors {lattice.watchesGlobalEnabled
						? 'border-status-ok/40 bg-status-ok/12 text-status-ok hover:bg-status-ok/18'
						: 'border-border-strong bg-elevated text-ink-muted hover:text-ink'}"
					title="Master switch for all timed loops"
				>
					<Power class="h-3 w-3" />
					<span>{lattice.watchesGlobalEnabled ? 'Loops ON' : 'Loops OFF'}</span>
				</button>

				<button
					type="button"
					onclick={() => lattice.closeWatchModal()}
					class="flex h-7 w-7 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
					aria-label="Close watches modal"
				>
					<X class="h-4 w-4" />
				</button>
			</div>
		</div>

		<!-- Tabs -->
		<div class="flex items-center justify-between gap-2 border-b border-border-subtle bg-canvas/50 px-4 py-1.5">
			<div class="flex items-center gap-1">
				<button
					type="button"
					onclick={() => (tab = 'list')}
					class="rounded px-2.5 py-1 text-xs font-medium transition-colors {tab === 'list'
						? 'bg-elevated text-ink'
						: 'text-ink-muted hover:text-ink'}"
				>
					Watches ({lattice.watches.length})
				</button>
				<button
					type="button"
					onclick={() => (tab = 'new')}
					data-watch-new-tab
					class="inline-flex items-center gap-1 rounded px-2.5 py-1 text-xs font-medium transition-colors {tab === 'new'
						? 'bg-elevated text-ink'
						: 'text-ink-muted hover:text-ink'}"
				>
					<Plus class="h-3 w-3" />
					<span>New loop</span>
				</button>
			</div>

			{#if lattice.watches.length > 0}
				<button
					type="button"
					onclick={() => {
						logsForId = null;
						void lattice.removeAllWatches();
					}}
					data-watch-delete-all
					class="inline-flex h-6 items-center gap-1 rounded border border-border-strong bg-elevated px-2 text-[11px] font-medium text-ink-muted transition-colors hover:border-status-err/45 hover:bg-status-err/12 hover:text-status-err"
					title="Delete all timed watches and loops"
				>
					<Trash2 class="h-3 w-3" />
					<span>Delete all</span>
				</button>
			{/if}
		</div>

		<!-- Body -->
		<div class="flex-1 overflow-y-auto p-4">
			{#if tab === 'list'}
				{#if !lattice.watchesGlobalEnabled}
					<div class="mb-3 rounded border border-border-strong bg-elevated px-3 py-2 text-xs text-ink-muted">
						All timed loops are currently turned <strong class="text-ink">OFF</strong>. Toggle <strong class="text-ink">Loops ON</strong> above to resume firing.
					</div>
				{/if}

				{#if lattice.watches.length === 0}
					<div class="flex flex-col items-center justify-center gap-2 py-10 text-center">
						<Repeat class="h-6 w-6 text-ink-dim" />
						<div class="flex items-center gap-1.5">
							<p class="text-xs text-ink-muted">No timed loops yet.</p>
							<InfoPopover
								title="Timed loops & watches"
								items={[
									'Sends idle-gated goal prompts to keep agents moving.',
									'Supports multi-step sequences and auto-stops at 100% DAG completion.'
								]}
							/>
						</div>
						<button
							type="button"
							onclick={() => (tab = 'new')}
							class="mt-1 inline-flex items-center gap-1.5 rounded border border-border-strong bg-elevated px-3 py-1.5 text-xs font-medium text-ink hover:bg-hover"
						>
							<Plus class="h-3.5 w-3.5" />
							<span>Create timed loop</span>
						</button>
					</div>
				{:else}
					<div class="space-y-2.5">
						{#each lattice.watches as w (w.id)}
							<div
								class="rounded-md border border-border-subtle bg-canvas/70 p-3 transition-colors"
								data-watch-item={w.id}
							>
								<div class="flex flex-wrap items-center justify-between gap-2">
									<div class="flex min-w-0 items-center gap-2">
										<span class="h-2 w-2 shrink-0 rounded-full {statusDotClass(w)}"></span>
										<span class="truncate font-mono text-xs font-semibold text-ink">{w.id}</span>
										<span class="rounded border border-border-subtle bg-elevated px-1.5 py-0.5 font-mono text-[10px] text-ink-muted">
											{w.target_label} · {w.target}
										</span>
										<span class="font-mono text-[10px] text-ink-dim">
											every {fmtInterval(w.interval_secs)}{w.mode === 'on-idle' ? ' · on-idle' : ''}{w.until_dag_done ? ' · dag-auto' : ''}
										</span>
									</div>

									<div class="flex items-center gap-1">
										<button
											type="button"
											onclick={() => void lattice.toggleWatch(w.id)}
											data-watch-toggle={w.id}
											class="inline-flex h-6 items-center gap-1 rounded border px-2 text-[10.5px] font-medium transition-colors {w.status === 'running'
												? 'border-status-ok/40 bg-status-ok/12 text-status-ok hover:bg-status-ok/18'
												: 'border-border-strong bg-elevated text-ink-muted hover:text-ink'}"
											title={w.status === 'running' ? 'Turn loop OFF (pause)' : 'Turn loop ON'}
										>
											{#if w.status === 'running'}
												<Pause class="h-2.5 w-2.5" />
												<span>ON</span>
											{:else}
												<Play class="h-2.5 w-2.5" />
												<span>OFF</span>
											{/if}
										</button>

										{#if w.status === 'running'}
											<button
												type="button"
												onclick={() => void lattice.triggerWatchOnce(w.id, false)}
												class="flex h-6 w-6 items-center justify-center rounded border border-border-subtle text-ink-dim hover:bg-hover hover:text-ink"
												title="Trigger one idle-gated tick now"
											>
												<Zap class="h-3 w-3" />
											</button>
										{/if}

										<button
											type="button"
											onclick={() => void openLogs(w.id)}
											class="flex h-6 w-6 items-center justify-center rounded border border-border-subtle text-ink-dim hover:bg-hover hover:text-ink"
											title="Event logs"
										>
											<ScrollText class="h-3 w-3" />
										</button>

										{#if w.status === 'running' || w.status === 'paused'}
											<button
												type="button"
												onclick={() => void lattice.stopWatch(w.id)}
												class="flex h-6 w-6 items-center justify-center rounded border border-border-subtle text-ink-dim hover:bg-hover hover:text-status-err"
												title="Stop watch"
											>
												<Square class="h-3 w-3" />
											</button>
										{:else}
											<button
												type="button"
												onclick={() => void lattice.removeWatch(w.id)}
												class="flex h-6 w-6 items-center justify-center rounded border border-border-subtle text-ink-dim hover:bg-hover hover:text-status-err"
												title="Remove entry"
											>
												<Trash2 class="h-3 w-3" />
											</button>
										{/if}
									</div>
								</div>

								{#if w.goal}
									<div class="mt-1.5 text-[11px] text-ink">
										<span class="font-mono text-[10px] uppercase text-ink-dim">Goal:</span>
										{w.goal}
									</div>
								{/if}
								<div class="mt-1 truncate text-[11px] text-ink-muted">
									{w.steps && w.steps.length > 0
										? `Step ${(w.step_index || 0) + 1}/${w.steps.length}: ${w.steps[Math.min(w.step_index || 0, w.steps.length - 1)]}`
										: w.message}
								</div>

								<div class="mt-2 flex flex-wrap items-center gap-3 font-mono text-[10px] text-ink-dim">
									<span>status: {w.status}</span>
									<span>ticks: {w.tick_count}{w.max_ticks ? `/${w.max_ticks}` : ''}</span>
									{#if w.live_agent_state}
										<span>agent: {w.live_agent_state}</span>
									{/if}
									{#if w.stopped_reason}
										<span class="text-ink-muted">reason: {w.stopped_reason}</span>
									{:else if w.last_result}
										<span>last: {w.last_result}</span>
									{/if}
								</div>

								{#if logsForId === w.id}
									<div class="mt-2.5 max-h-40 overflow-y-auto rounded border border-border-subtle bg-elevated p-2 font-mono text-[10px]">
										{#if logsLoading}
											<div class="text-ink-dim">Loading events…</div>
										{:else if logs.length === 0}
											<div class="text-ink-dim">No events yet.</div>
										{:else}
											{#each logs as ev, idx (idx)}
												<div class="flex gap-2 py-0.5 text-ink-muted">
													<span class="shrink-0 text-ink-dim">{ev.ts.slice(11, 19)}</span>
													<span class="shrink-0 text-ink">{ev.event}</span>
													<span class="truncate text-ink-dim">{ev.reason || ev.agent_status || (ev.tick ? `tick #${ev.tick}` : '')}</span>
												</div>
											{/each}
										{/if}
									</div>
								{/if}
							</div>
						{/each}
					</div>
				{/if}
			{:else}
				<form class="space-y-3" onsubmit={handleCreate}>
					<div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
						<label class="block">
							<span class="mb-1 block text-[11px] font-medium text-ink-muted">Target pane</span>
							<select
								bind:value={targetSeatId}
								class="w-full rounded border border-border-strong bg-canvas px-2.5 py-1.5 text-xs text-ink outline-none focus:border-ink-muted"
							>
								{#each allPanes as p (p.seatId)}
									<option value={p.seatId}>{p.label}{p.isAgent ? '' : ' [shell]'}</option>
								{/each}
							</select>
						</label>

						<label class="block">
							<span class="mb-1 block text-[11px] font-medium text-ink-muted">Watch ID (optional)</span>
							<input
								type="text"
								bind:value={watchId}
								placeholder="auto-slug from goal/message"
								class="w-full rounded border border-border-strong bg-canvas px-2.5 py-1.5 font-mono text-xs text-ink outline-none focus:border-ink-muted"
							/>
						</label>
					</div>

					<label class="block">
						<span class="mb-1 block text-[11px] font-medium text-ink-muted">Goal (optional — shown on every tick)</span>
						<input
							type="text"
							bind:value={goal}
							placeholder="e.g. Fix every failing test and reach 100% DAG completion"
							class="w-full rounded border border-border-strong bg-canvas px-2.5 py-1.5 text-xs text-ink outline-none focus:border-ink-muted"
						/>
					</label>

					<div>
						<div class="mb-1 flex items-center justify-between">
							<span class="text-[11px] font-medium text-ink-muted">
								{useSteps ? 'Staged prompt sequence (one prompt per line)' : 'Repeating prompt message'}
							</span>
							<button
								type="button"
								onclick={() => (useSteps = !useSteps)}
								class="font-mono text-[10px] text-ink-muted underline hover:text-ink"
							>
								{useSteps ? 'Switch to single repeating message' : 'Use multi-step timed sequence'}
							</button>
						</div>

						{#if useSteps}
							<textarea
								bind:value={stepsText}
								rows={4}
								placeholder={'Step 1: Create your DAG and confirm ready\nStep 2: Implement core module and update DAG\nStep 3: Run tests, review, and mark DAG 100% done'}
								class="w-full rounded border border-border-strong bg-canvas px-2.5 py-1.5 text-xs text-ink outline-none focus:border-ink-muted"
							></textarea>
							<div class="mt-1.5 flex items-center gap-2 text-[11px] text-ink-muted">
								<span>After final step:</span>
								<select
									bind:value={stepLoop}
									class="rounded border border-border-subtle bg-canvas px-1.5 py-0.5 text-[11px] text-ink"
								>
									<option value="once">Stop cleanly</option>
									<option value="hold">Repeat final step</option>
									<option value="cycle">Cycle from step 1</option>
								</select>
							</div>
						{:else}
							<textarea
								bind:value={message}
								rows={3}
								placeholder="Check your DAG, work on the next ready step, run tests, and stop this watch once verified."
								class="w-full rounded border border-border-strong bg-canvas px-2.5 py-1.5 text-xs text-ink outline-none focus:border-ink-muted"
							></textarea>
						{/if}
					</div>

					<div class="grid grid-cols-3 gap-2.5">
						<label class="block">
							<span class="mb-1 block text-[11px] font-medium text-ink-muted">Interval</span>
							<input
								type="text"
								bind:value={interval}
								placeholder="3m"
								class="w-full rounded border border-border-strong bg-canvas px-2.5 py-1.5 font-mono text-xs text-ink outline-none focus:border-ink-muted"
							/>
						</label>
						<label class="block">
							<span class="mb-1 block text-[11px] font-medium text-ink-muted">TTL (optional)</span>
							<input
								type="text"
								bind:value={ttl}
								placeholder="e.g. 24h"
								class="w-full rounded border border-border-strong bg-canvas px-2.5 py-1.5 font-mono text-xs text-ink outline-none focus:border-ink-muted"
							/>
						</label>
						<label class="block">
							<span class="mb-1 block text-[11px] font-medium text-ink-muted">Max ticks</span>
							<input
								type="number"
								min="1"
								bind:value={maxTicks}
								placeholder="unlimited"
								class="w-full rounded border border-border-strong bg-canvas px-2.5 py-1.5 font-mono text-xs text-ink outline-none focus:border-ink-muted"
							/>
						</label>
					</div>

					<label class="block">
						<span class="mb-1 block text-[11px] font-medium text-ink-muted">Auto-stop on screen regex (optional)</span>
						<input
							type="text"
							bind:value={stopOnRegex}
							placeholder="e.g. ALL_TESTS_PASS"
							class="w-full rounded border border-border-strong bg-canvas px-2.5 py-1.5 font-mono text-xs text-ink outline-none focus:border-ink-muted"
						/>
					</label>

					<div class="grid grid-cols-1 gap-1.5 pt-1 text-xs text-ink-muted sm:grid-cols-2">
						<label class="flex items-center gap-2">
							<input type="checkbox" bind:checked={untilDagDone} class="accent-ink" />
							<span>Auto-stop when pane DAG is 100% done</span>
						</label>
						<label class="flex items-center gap-2">
							<input type="checkbox" bind:checked={onIdle} class="accent-ink" />
							<span>Reactive: fire immediately on idle</span>
						</label>
						<label class="flex items-center gap-2">
							<input type="checkbox" bind:checked={noInitialTick} class="accent-ink" />
							<span>Wait 1 interval before first tick</span>
						</label>
						<label class="flex items-center gap-2">
							<input type="checkbox" bind:checked={allowShell} class="accent-ink" />
							<span>Allow plain shell pane</span>
						</label>
					</div>

					{#if errText}
						<div class="rounded border border-status-err/40 bg-status-err/12 px-2.5 py-1.5 text-xs text-status-err">
							{errText}
						</div>
					{/if}

					<div class="flex items-center justify-end gap-2 pt-2">
						<button
							type="button"
							onclick={() => (tab = 'list')}
							class="rounded border border-border-subtle px-3 py-1.5 text-xs text-ink-muted hover:text-ink"
						>
							Cancel
						</button>
						<button
							type="submit"
							disabled={busy}
							data-watch-submit
							class="rounded border border-border-strong bg-elevated px-3.5 py-1.5 text-xs font-medium text-ink hover:bg-hover disabled:opacity-50"
						>
							{busy ? 'Starting…' : 'Start timed loop'}
						</button>
					</div>
				</form>
			{/if}
		</div>
	</div>
</div>
