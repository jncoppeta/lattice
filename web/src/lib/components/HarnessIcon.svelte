<script lang="ts">
	import type { UsageHarnessKind } from '$lib/types';
	import { lattice } from '$lib/state/lattice.svelte';
	import { latticeSettings } from '$lib/state/settings.svelte';

	let {
		harness,
		class: className = 'h-3.5 w-3.5',
		branded = undefined
	}: {
		harness: UsageHarnessKind;
		class?: string;
		branded?: boolean;
	} = $props();

	let isBranded = $derived(
		branded !== undefined ? branded : latticeSettings.data.agentMarks === 'color'
	);

	const uid = `hi-${Math.random().toString(36).slice(2, 8)}`;
</script>

{#if harness === 'claude'}
	<!-- Authentic Anthropic / Claude starburst mark -->
	<svg
		viewBox="0 0 24 24"
		fill="none"
		class={className}
		aria-hidden="true"
		data-harness-logo="claude"
	>
		<path
			d="M12 2.4l1.25 6.05 4.55-4.1-2.8 5.45 6.0-.5-5.35 3.0 5.35 3.0-6.0-.5 2.8 5.45-4.55-4.1L12 21.6l-1.25-6.05-4.55 4.1 2.8-5.45-6.0.5 5.35-3.0-5.35-3.0 6.0.5-2.8-5.45 4.55 4.1L12 2.4z"
			fill={isBranded ? '#D97757' : 'currentColor'}
		/>
	</svg>
{:else if harness === 'codex'}
	<!-- Authentic OpenAI / Codex geometric hexagonal knot -->
	<svg
		viewBox="0 0 24 24"
		fill="none"
		class={className}
		aria-hidden="true"
		data-harness-logo="codex"
	>
		<path
			d="M20.22 9.86a5.17 5.17 0 0 0-.44-4.25 5.23 5.23 0 0 0-5.63-2.51A5.16 5.16 0 0 0 10.26 1.5a5.23 5.23 0 0 0-4.99 3.63 5.16 5.16 0 0 0-3.45 2.5 5.23 5.23 0 0 0 .64 6.13 5.16 5.16 0 0 0 .44 4.25 5.23 5.23 0 0 0 5.63 2.51 5.16 5.16 0 0 0 3.89 1.6 5.23 5.23 0 0 0 4.99-3.63 5.16 5.16 0 0 0 3.45-2.5 5.23 5.23 0 0 0-.64-6.13ZM12.42 20.8a3.88 3.88 0 0 1-2.5-.9l.12-.07 4.15-2.4a.68.68 0 0 0 .34-.59v-5.86l1.75 1.01a.06.06 0 0 1 .03.05v4.85a3.9 3.9 0 0 1-3.89 3.91ZM4.05 17.22a3.88 3.88 0 0 1-.46-2.61l.12.07 4.15 2.4a.68.68 0 0 0 .68 0l5.07-2.93v2.02a.06.06 0 0 1-.03.05l-4.2 2.43a3.9 3.9 0 0 1-5.33-1.43ZM2.96 8.19a3.88 3.88 0 0 1 2.03-1.71v4.94c0 .24.13.47.34.59l5.07 2.93-1.75 1.01a.06.06 0 0 1-.06 0L4.39 13.52a3.9 3.9 0 0 1-1.43-5.33Zm14.43 3.36-5.07-2.93 1.75-1.01a.06.06 0 0 1 .06 0l4.2 2.42a3.9 3.9 0 0 1-.6 7.04v-4.93a.68.68 0 0 0-.34-.59Zm1.74-2.62-.12-.07-4.15-2.4a.68.68 0 0 0-.68 0L9.11 9.39V7.37a.06.06 0 0 1 .03-.05l4.2-2.42a3.9 3.9 0 0 1 5.79 4.03ZM8.17 12.56l-1.75-1.01a.06.06 0 0 1-.03-.05V6.65a3.9 3.9 0 0 1 6.39-3l-.12.07-4.15 2.4a.68.68 0 0 0-.34.59v5.85Zm.95-2.06L11.4 9.18l2.28 1.32v2.63L11.4 14.45l-2.28-1.32V10.5Z"
			fill="currentColor"
		/>
	</svg>
{:else if harness === 'opencode'}
	<!-- Exact OpenCode geometric frame emblem -->
	<svg
		viewBox="0 0 24 24"
		fill="currentColor"
		fill-rule="evenodd"
		class={className}
		aria-hidden="true"
		data-harness-logo="opencode"
	>
		<path d="M16 6H8v12h8V6zm4 16H4V2h16v20z" />
	</svg>
{:else if harness === 'grok'}
	<!-- Authentic xAI Grok mark -->
	<svg
		viewBox="0 0 24 24"
		fill="currentColor"
		fill-rule="evenodd"
		class={className}
		aria-hidden="true"
		data-harness-logo="grok"
	>
		<path
			d="m9.3 15.3 8-6q.6-.2 1 .4a6.6 6.6 0 0 1-8.5 8.5l-2.7 1.3a9 9 0 0 0 14-9.4c-1-4.2.2-5.9 2.7-9.4l.2-.2-3.3 3.3zm-1.7 1.4c-2.8-2.6-2.3-6.8 0-9.2A7 7 0 0 1 15 6.1L17.6 5l-1.9-1A9 9 0 0 0 6 6a9 9 0 0 0-2 9.7c1 2.5-.6 4.2-2.3 6l-1.7 2z"
		/>
	</svg>
{:else if harness === 'agy'}
	<!-- Authentic Antigravity (AGY) swept arch mark -->
	<svg
		viewBox="0 0 24 24"
		fill="none"
		class={className}
		aria-hidden="true"
		data-harness-logo="agy"
	>
		<defs>
			<linearGradient id="{uid}-agy" x1="2" y1="22" x2="22" y2="2" gradientUnits="userSpaceOnUse">
				<stop offset="0%" stop-color="#3186FF" />
				<stop offset="35%" stop-color="#00B95C" />
				<stop offset="68%" stop-color="#FBBC04" />
				<stop offset="100%" stop-color="#FC413D" />
			</linearGradient>
		</defs>
		<path
			d="M21.8 22.6c1.3 1 3.3.3 1.5-1.5C17.7 15.7 18.9 1 12 1 5.2 1 6.3 15.7.8 21.1c-2 2 .2 2.5 1.5 1.5C7.5 19.1 7.2 13 12 13c4.9 0 4.6 6.2 9.8 9.7Z"
			fill={isBranded ? `url(#${uid}-agy)` : 'currentColor'}
		/>
	</svg>
{:else if harness === 'gemini'}
	<!-- Authentic Gemini 4-point star logo -->
	<svg
		viewBox="0 0 24 24"
		fill="none"
		class={className}
		aria-hidden="true"
		data-harness-logo="gemini"
	>
		<defs>
			<linearGradient id="{uid}-gem" x1="3" y1="3" x2="21" y2="21" gradientUnits="userSpaceOnUse">
				<stop offset="0%" stop-color="#60A5FA" />
				<stop offset="55%" stop-color="#A78BFA" />
				<stop offset="100%" stop-color="#F472B6" />
			</linearGradient>
		</defs>
		<path
			d="M12 2.5C12.7 8.1 15.9 11.3 21.5 12C15.9 12.7 12.7 15.9 12 21.5C11.3 15.9 8.1 12.7 2.5 12C8.1 11.3 11.3 8.1 12 2.5Z"
			fill={isBranded ? `url(#${uid}-gem)` : 'currentColor'}
		/>
	</svg>
{:else if harness === 'cursor'}
	<!-- Cursor isometric cube pointer mark -->
	<svg
		viewBox="0 0 24 24"
		fill="none"
		class={className}
		aria-hidden="true"
		data-harness-logo="cursor"
	>
		<path
			d="M12 2.2 20.5 7.1v9.8L12 21.8 3.5 16.9V7.1L12 2.2Z"
			stroke="currentColor"
			stroke-width="1.8"
			stroke-linejoin="round"
		/>
		<path
			d="M12 2.2v9.8m0 0 8.5-4.9M12 12l-8.5-4.9M12 12v9.8"
			stroke="currentColor"
			stroke-width="1.5"
			stroke-linecap="round"
		/>
	</svg>
{:else if harness === 'copilot'}
	<!-- GitHub Copilot visor mark -->
	<svg
		viewBox="0 0 24 24"
		fill="none"
		class={className}
		aria-hidden="true"
		data-harness-logo="copilot"
	>
		<path
			d="M4.5 11.5c0-3.3 3.1-5.5 7.5-5.5s7.5 2.2 7.5 5.5v3.2c0 1.8-1.4 3.3-3.2 3.3H7.7c-1.8 0-3.2-1.5-3.2-3.3v-3.2Z"
			stroke="currentColor"
			stroke-width="1.8"
		/>
		<circle cx="9.2" cy="12.8" r="1.4" fill="currentColor" />
		<circle cx="14.8" cy="12.8" r="1.4" fill="currentColor" />
	</svg>
{:else if harness === 'devin'}
	<!-- Devin geometric diamond node mark -->
	<svg
		viewBox="0 0 24 24"
		fill="none"
		class={className}
		aria-hidden="true"
		data-harness-logo="devin"
	>
		<path
			d="M12 3 21 12 12 21 3 12 12 3Z"
			stroke="currentColor"
			stroke-width="1.8"
			stroke-linejoin="round"
		/>
		<circle cx="12" cy="12" r="2.6" fill="currentColor" />
	</svg>
{:else if harness === 'kimi'}
	<!-- Kimi Code geometric K mark -->
	<svg
		viewBox="0 0 24 24"
		fill="none"
		class={className}
		aria-hidden="true"
		data-harness-logo="kimi"
	>
		<path
			d="M6.5 4.5v15M17.5 4.5 9.5 12l8 7.5"
			stroke="currentColor"
			stroke-width="2.1"
			stroke-linecap="round"
			stroke-linejoin="round"
		/>
	</svg>
{:else}
	<!-- Crisp framed Shell / Terminal icon (high-contrast across all 21 dark & light themes) -->
	<svg
		viewBox="0 0 24 24"
		fill="none"
		class={className}
		aria-hidden="true"
		data-harness-logo="terminal"
	>
		<rect
			x="2.25"
			y="3.75"
			width="19.5"
			height="16.5"
			rx="3.25"
			stroke="currentColor"
			stroke-width="1.8"
		/>
		<path
			d="M6.75 9.25L10.5 12.25L6.75 15.25"
			stroke="currentColor"
			stroke-width="2.2"
			stroke-linecap="round"
			stroke-linejoin="round"
		/>
		<path
			d="M12.75 15.25H17.25"
			stroke="currentColor"
			stroke-width="2.2"
			stroke-linecap="round"
		/>
	</svg>
{/if}
