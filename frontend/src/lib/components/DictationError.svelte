<script lang="ts">
	import { X } from '@lucide/svelte';
	let { message = $bindable('') }: { message?: string } = $props();
</script>

{#if message}
	<div role="alert" class="mx-3 mb-2 flex items-start gap-2 rounded-md border border-destructive/30 p-2 text-xs text-destructive">
		<span class="min-w-0 flex-1 break-words">{message}</span>
		<button type="button" onclick={() => message = ''} aria-label="Dismiss dictation error"><X size={14} /></button>
	</div>
{/if}
