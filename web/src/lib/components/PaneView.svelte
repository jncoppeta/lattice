<script lang="ts">
	import {
		ChevronDown,
		ChevronRight,
		ClipboardPaste,
		GripVertical,
		ImagePlus,
		Menu,
		MessageSquare,
		MoreHorizontal,
		SquareTerminal,
		X,
		ZoomIn,
		ZoomOut
	} from 'lucide-svelte';
	import HarnessIcon from '$lib/components/HarnessIcon.svelte';
	import { openPaneMenu } from '$lib/components/menus';
	import TerminalPane, { type TerminalPaneApi } from '$lib/components/TerminalPane.svelte';
	import type { Pane, Tab, WorkspaceItem } from '$lib/types';
	import { lattice } from '$lib/state/lattice.svelte';

	let {
		pane,
		ws = undefined,
		tab = undefined,
		layerActive = true,
		focused,
		canClose
	}: {
		pane: Pane;
		ws?: WorkspaceItem;
		tab?: Tab;
		layerActive?: boolean;
		focused: boolean;
		canClose: boolean;
	} = $props();

	let ownerWs = $derived(ws ?? lattice.activeWorkspace);
	let ownerTab = $derived(tab ?? lattice.activeTab);

	let expandedTraces = $state<Record<string, boolean>>({});
	let terminalApi: TerminalPaneApi | null = null;
	let fileInputEl: HTMLInputElement | null = null;
	let dropHover = $state(false);

	let isTerminalMode = $derived(pane.lens === 'terminal');

	let paneIdx = $derived(ownerTab.panes.findIndex((p) => p.id === pane.id));

	let paneTarget = $derived(`${ownerWs.code}:${ownerTab.code}:${pane.code}`);

	let lastEntryLength = $derived(
		pane.entries.length > 0 ? (pane.entries[pane.entries.length - 1]?.content?.length ?? 0) : 0
	);

	function toggleTrace(entryId: string) {
		expandedTraces[entryId] = !expandedTraces[entryId];
	}

	function toggleLens() {
		lattice.setPaneLens(pane.id, isTerminalMode ? 'chat' : 'terminal');
	}

	function autoScroll(el: HTMLDivElement) {
		const count = pane.entries.length;
		const tailLen = lastEntryLength;
		const status = pane.status;
		if (count || tailLen || status) {
			el.scrollTop = el.scrollHeight;
		}
	}

	function bindFileInput(el: HTMLInputElement) {
		fileInputEl = el;
		return () => {
			if (fileInputEl === el) fileInputEl = null;
		};
	}

	function handleTerminalFilePicked(e: Event) {
		const input = e.currentTarget as HTMLInputElement;
		const files = Array.from(input.files ?? []);
		input.value = '';
		if (files.length > 0) {
			void terminalApi?.attachFiles(files);
		}
	}

	let isNarrowSplit = $derived(ownerTab.panes.length > 1);

	function cycleSplitPane() {
		const panes = ownerTab.panes;
		if (panes.length <= 1) return;
		const nextIdx = (paneIdx + 1) % panes.length;
		lattice.focusPane(ownerWs.id, ownerTab.id, panes[nextIdx].id);
	}

	function handlePaneHeaderMenu(e: MouseEvent) {
		openPaneMenu(
			e,
			ownerWs,
			ownerTab,
			pane,
			paneIdx >= 0 ? paneIdx : 0,
			isTerminalMode
				? {
						onAttachImage: () => fileInputEl?.click(),
						onPaste: () => void terminalApi?.pasteFromClipboard()
					}
				: undefined
		);
	}

	function handlePaneDragStart(e: DragEvent) {
		const payload = {
			kind: 'pane' as const,
			workspaceId: ownerWs.id,
			tabId: ownerTab.id,
			paneId: pane.id,
			target: paneTarget
		};
		lattice.draggingItem = payload;
		if (e.dataTransfer) {
			e.dataTransfer.effectAllowed = 'move';
			e.dataTransfer.setData('application/x-lattice-drag', JSON.stringify(payload));
			e.dataTransfer.setData('text/plain', paneTarget);
		}
	}

	function handlePaneDragEnd() {
		lattice.draggingItem = null;
		dropHover = false;
	}

	function handlePaneDragOver(e: DragEvent) {
		const drag = lattice.draggingItem;
		if (
			!drag ||
			drag.kind !== 'pane' ||
			drag.paneId === pane.id ||
			drag.tabId !== ownerTab.id
		) {
			return;
		}
		e.preventDefault();
		if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
		dropHover = true;
	}

	function handlePaneDragLeave(e: DragEvent) {
		const current = e.currentTarget as HTMLElement | null;
		if (!current || !current.contains(e.relatedTarget as Node | null)) {
			dropHover = false;
		}
	}

	function handlePaneDrop(e: DragEvent) {
		dropHover = false;
		const drag = lattice.draggingItem;
		lattice.draggingItem = null;
		if (
			!drag ||
			drag.kind !== 'pane' ||
			drag.paneId === pane.id ||
			drag.tabId !== ownerTab.id
		) {
			return;
		}
		e.preventDefault();
		e.stopPropagation();
		if (paneIdx >= 0) {
			void lattice.movePane(drag.target, { index: paneIdx });
		}
	}
</script>

<div
	role="region"
	aria-label="Workspace pane"
	data-pane-lens={pane.lens}
	data-pane-target={paneTarget}
	oncontextmenu={handlePaneHeaderMenu}
	ondragover={handlePaneDragOver}
	ondragleave={handlePaneDragLeave}
	ondrop={handlePaneDrop}
	onpointerdown={() => {
		if (layerActive) lattice.focusPane(ownerWs.id, ownerTab.id, pane.id);
	}}
	onfocusin={() => {
		if (layerActive) lattice.focusPane(ownerWs.id, ownerTab.id, pane.id);
	}}
	class="flex min-h-0 min-w-0 flex-1 flex-col bg-canvas transition-shadow {dropHover
		? 'ring-2 ring-inset ring-sky-400/80'
		: canClose && focused
			? 'ring-1 ring-inset ring-border-strong'
			: ''}"
>
	<!-- Quiet borderless pane header (draggable to reorder or drop onto another workspace; right-click to split/manage) -->
	<div
		role="presentation"
		draggable="true"
		ondragstart={handlePaneDragStart}
		ondragend={handlePaneDragEnd}
		oncontextmenu={handlePaneHeaderMenu}
		class="group flex h-9 shrink-0 cursor-grab items-center justify-between gap-2 overflow-hidden bg-canvas px-2.5 active:cursor-grabbing sm:px-4"
		data-pane-header
	>
		<div
			class="flex min-w-0 flex-1 items-center gap-1.5 overflow-hidden text-xs sm:gap-2"
			title="{paneTarget} · drag to move, right-click to split or manage"
		>
			<GripVertical class="hidden h-3 w-3 shrink-0 text-ink-dim/60 group-hover:text-ink-muted sm:inline" />
			<span class="hidden shrink-0 font-medium text-ink sm:inline">
				{ownerWs.name}
			</span>
			<span class="hidden text-ink-dim sm:inline">/</span>
			<span class="min-w-0 truncate font-medium text-ink sm:font-normal sm:text-ink-muted">
				{ownerTab.title}
			</span>
			<span
				class="hidden shrink-0 font-mono text-[10px] text-ink-dim opacity-0 transition-opacity group-hover:opacity-100 md:inline"
			>
				{paneTarget}
			</span>
		</div>

		<div class="flex shrink-0 items-center gap-1 sm:gap-1.5">
			{#if lattice.isMobile && isNarrowSplit}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						cycleSplitPane();
					}}
					data-mobile-pane-switcher
					class="flex h-6 items-center rounded border border-border-subtle bg-elevated px-1.5 font-mono text-[10px] text-ink-muted hover:text-ink"
					title="Switch split pane"
					aria-label="Switch split pane"
				>
					{(paneIdx >= 0 ? paneIdx : 0) + 1}/{ownerTab.panes.length}
				</button>
			{/if}

			{#if !lattice.activeComputer.isLocal}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						lattice.useLocalComputer();
					}}
					class="hidden rounded bg-elevated px-2 py-0.5 text-[11px] text-ink-muted hover:text-ink sm:inline-flex"
				>
					Use local
				</button>
			{/if}

			{#if isTerminalMode}
				<input
					{@attach bindFileInput}
					type="file"
					accept="image/*"
					multiple
					onchange={handleTerminalFilePicked}
					class="hidden"
					aria-label="Attach image to terminal"
				/>
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						fileInputEl?.click();
					}}
					class="hidden h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink sm:flex"
					title="Attach image (or paste / drag-drop into terminal)"
					aria-label="Attach image to terminal"
				>
					<ImagePlus class="h-3.5 w-3.5" />
				</button>
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						void terminalApi?.pasteFromClipboard();
					}}
					class="hidden h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink sm:flex"
					title="Paste clipboard text or image (Ctrl+Shift+V)"
					aria-label="Paste into terminal"
				>
					<ClipboardPaste class="h-3.5 w-3.5" />
				</button>
			{/if}

			{#if lattice.isMobile && isTerminalMode}
				<div
					class="flex items-center rounded border border-border-subtle bg-panel"
					role="group"
					aria-label="Terminal zoom"
					data-mobile-zoom
				>
					<button
						type="button"
						onclick={(e) => {
							e.stopPropagation();
							lattice.zoomOut();
						}}
						disabled={lattice.terminalFontSize <= 8}
						data-mobile-zoom-out
						class="flex h-6 w-6 items-center justify-center text-ink-muted hover:text-ink disabled:opacity-35"
						aria-label="Zoom out terminal"
						title="Zoom out"
					>
						<ZoomOut class="h-3.5 w-3.5" />
					</button>
					<button
						type="button"
						onclick={(e) => {
							e.stopPropagation();
							lattice.zoomIn();
						}}
						disabled={lattice.terminalFontSize >= 22}
						data-mobile-zoom-in
						class="flex h-6 w-6 items-center justify-center border-l border-border-subtle text-ink-muted hover:text-ink disabled:opacity-35"
						aria-label="Zoom in terminal"
						title="Zoom in"
					>
						<ZoomIn class="h-3.5 w-3.5" />
					</button>
				</div>
			{/if}

			<button
				type="button"
				onclick={(e) => {
					e.stopPropagation();
					toggleLens();
				}}
				class="flex h-6 items-center gap-1.5 rounded px-1.5 text-[11px] text-ink-muted transition-colors hover:bg-hover hover:text-ink sm:px-2"
				title={isTerminalMode ? 'Switch to Chat mode (Ctrl+Shift+J)' : 'Switch to Terminal mode (Ctrl+Shift+J)'}
				aria-label={isTerminalMode ? 'Switch to Chat mode' : 'Switch to Terminal mode'}
			>
				{#if isTerminalMode}
					<MessageSquare class="h-3.5 w-3.5 sm:h-3 sm:w-3" />
					<span class="hidden md:inline">Chat</span>
				{:else}
					<SquareTerminal class="h-3.5 w-3.5 sm:h-3 sm:w-3" />
					<span class="hidden md:inline">Terminal</span>
				{/if}
			</button>

			<span
				class="hidden items-center gap-1.5 pl-0.5 text-[11px] text-ink-dim sm:flex"
				data-pane-harness={pane.harness}
			>
				<HarnessIcon harness={pane.harness} class="h-3.5 w-3.5" />
				<span class="hidden lg:inline">{pane.model}</span>
			</span>

			<button
				type="button"
				onclick={(e) => {
					e.stopPropagation();
					const rect = e.currentTarget.getBoundingClientRect();
					openPaneMenu(
						new MouseEvent('contextmenu', { clientX: rect.left, clientY: rect.bottom + 4 }),
						ownerWs,
						ownerTab,
						pane,
						paneIdx >= 0 ? paneIdx : 0,
						isTerminalMode
							? {
									onAttachImage: () => fileInputEl?.click(),
									onPaste: () => void terminalApi?.pasteFromClipboard()
								}
							: undefined
					);
				}}
				class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
				aria-label="Pane actions"
				title="Pane actions"
				data-pane-menu-btn
			>
				{#if lattice.isMobile}
					<Menu class="h-3.5 w-3.5" />
				{:else}
					<MoreHorizontal class="h-3.5 w-3.5" />
				{/if}
			</button>

			{#if canClose && !lattice.isMobile}
				<button
					type="button"
					onclick={(e) => {
						e.stopPropagation();
						void lattice.closePane(paneTarget);
					}}
					class="flex h-6 w-6 items-center justify-center rounded text-ink-dim hover:bg-hover hover:text-ink"
					title="Close pane"
					aria-label="Close pane"
				>
					<X class="h-3.5 w-3.5" />
				</button>
			{/if}
		</div>
	</div>

	<!-- Live Terminal + Overlaid Borderless Chat Lens (Ovis architecture: terminal stays mounted underneath) -->
	<div class="relative flex min-h-0 flex-1 flex-col overflow-hidden">
		{#if pane.id !== 'pending'}
			<TerminalPane
				{pane}
				visible={isTerminalMode && layerActive}
				focused={focused && layerActive}
				onToggleLens={toggleLens}
				onReadyApi={(api) => {
					terminalApi = api;
				}}
			/>
		{/if}

		{#if !isTerminalMode}
			<div
				{@attach autoScroll}
				class="absolute inset-0 z-10 overflow-y-auto bg-canvas px-4 py-6 md:px-6"
			>
				<div class="mx-auto flex w-full max-w-3xl flex-col gap-5" data-chat-stream>
					{#if pane.entries.length === 0 && pane.status !== 'thinking'}
						<div class="py-12 text-center font-mono text-xs text-ink-dim">
							Ready · {pane.model}
						</div>
					{/if}

					{#each pane.entries as entry (entry.id)}
						{#if entry.type === 'system'}
							<div class="font-mono text-[11px] text-ink-dim" data-entry="system">
								{entry.content}
							</div>
						{:else if entry.type === 'user'}
							<div class="flex flex-col items-end gap-2" data-entry="user">
								{#if entry.attachments && entry.attachments.length > 0}
									<div class="flex flex-wrap justify-end gap-2">
										{#each entry.attachments as att (att.id)}
											{#if att.mime.startsWith('image/')}
												<img
													src={att.url}
													alt={att.name}
													title={att.path}
													class="h-24 max-w-[200px] rounded-xl object-cover"
												/>
											{:else}
												<span
													class="rounded-lg bg-white/[0.05] px-2.5 py-1 font-mono text-[11px] text-ink-muted"
													title={att.path}
												>
													{att.name}
												</span>
											{/if}
										{/each}
									</div>
								{/if}
								{#if entry.content}
									<div class="max-w-xl rounded-2xl bg-white/[0.05] px-4 py-2">
										<p class="whitespace-pre-wrap break-words text-sm leading-relaxed text-ink">
											{entry.content}
										</p>
									</div>
								{/if}
							</div>
						{:else if entry.type === 'trace' && entry.steps}
							<div class="flex flex-col gap-1 font-mono text-xs" data-entry="trace">
								{#each entry.steps as step (step.id)}
									{@const isStepExpanded = expandedTraces[step.id]}
									<div class="flex flex-col">
										<button
											type="button"
											onclick={() => step.detail && toggleTrace(step.id)}
											class="flex items-center gap-2 py-0.5 text-left transition-colors {step.detail
												? 'cursor-pointer hover:text-ink'
												: 'cursor-default'} text-ink-muted"
										>
											<span class="text-ink-dim">·</span>
											<span class={step.kind === 'thought' ? 'text-ink-dim' : 'text-ink-muted'}>
												{step.label}
											</span>
											{#if step.diffStat}
												<span class="text-[11px] text-ink-dim">{step.diffStat}</span>
											{/if}
											{#if step.detail}
												<span class="ml-auto text-ink-dim">
													{#if isStepExpanded}
														<ChevronDown class="h-3 w-3" />
													{:else}
														<ChevronRight class="h-3 w-3" />
													{/if}
												</span>
											{/if}
										</button>
										{#if isStepExpanded && step.detail}
											<div
												class="ml-3.5 mt-1 rounded bg-white/[0.03] px-2.5 py-1.5 text-[11px] leading-relaxed text-ink-muted"
											>
												{step.detail}
											</div>
										{/if}
									</div>
								{/each}
							</div>
						{:else if entry.type === 'assistant'}
							<div class="flex flex-col gap-2.5" data-entry="assistant">
								<p class="whitespace-pre-line text-sm leading-relaxed text-ink/90">
									{entry.content}
								</p>
								{#if entry.codeBlock}
									<div class="overflow-hidden rounded-lg bg-white/[0.03]">
										<div
											class="flex items-center justify-between px-3 py-1.5 font-mono text-[11px] text-ink-dim"
										>
											<span>{entry.codeBlock.filename}</span>
											<button
												type="button"
												onclick={() => {
													if (
														typeof navigator !== 'undefined' &&
														navigator.clipboard &&
														entry.codeBlock
													) {
														navigator.clipboard.writeText(entry.codeBlock.code);
														lattice.showToast('Copied block');
													}
												}}
												class="hover:text-ink"
											>
												Copy
											</button>
										</div>
										<pre
											class="overflow-x-auto p-3 font-mono text-xs leading-relaxed text-ink-muted">{entry.codeBlock.code}</pre>
									</div>
								{/if}
							</div>
						{:else if entry.type === 'terminal'}
							{#if entry.content}
								<div class="min-w-0" data-entry="response">
									<pre
										class="m-0 overflow-x-auto whitespace-pre-wrap break-words bg-transparent p-0 font-mono text-[13px] leading-relaxed text-ink/90 select-text">{entry.content}</pre>
								</div>
							{/if}
						{/if}
					{/each}

					{#if pane.status === 'thinking'}
						<div class="font-mono text-xs text-ink-dim">
							Working… {pane.thinkingElapsed.toFixed(1)}s
						</div>
					{/if}
				</div>
			</div>
		{/if}
	</div>
</div>
