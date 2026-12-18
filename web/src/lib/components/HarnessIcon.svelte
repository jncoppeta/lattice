<script lang="ts">
	import { Bot, Code2, Cpu, Diamond, Flame, Sparkles, Terminal } from 'lucide-svelte';
	import type { HarnessKind } from '$lib/types';

	let {
		harness,
		class: className = 'h-3.5 w-3.5'
	}: {
		harness: HarnessKind;
		class?: string;
	} = $props();
</script>

{#if harness === 'terminal'}
	<Terminal class={className} />
{:else if harness === 'codex'}
	<Cpu class={className} />
{:else if harness === 'opencode'}
	<Code2 class={className} />
{:else if harness === 'grok'}
	<Flame class={className} />
{:else if harness === 'agy'}
	<Bot class={className} />
{:else if harness === 'gemini'}
	<Diamond class={className} />
{:else}
	<Sparkles class={className} />
{/if}
