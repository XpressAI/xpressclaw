<script lang="ts">
	// A try-it box for dictation through the browser's own speech recognition.
	// Used in onboarding and in Settings → Speech.
	import { onMount } from 'svelte';
	import { deviceDictationAvailable } from '$lib/deviceDictation';
	import DictationButton from '$lib/components/DictationButton.svelte';

	let available = $state<boolean | null>(null);
	let sample = $state('');
	let error = $state('');
	onMount(() => { available = deviceDictationAvailable(); });
</script>

{#if available}
	<div class="flex items-start gap-2">
		<textarea bind:value={sample} rows="2" aria-label="Device dictation test" placeholder="Press the microphone and speak." class="w-full rounded-lg border border-border bg-background px-3 py-2 text-sm"></textarea>
		<DictationButton source="device" bind:error live={{ get: () => sample, set: (value) => { sample = value; } }} ontranscript={(text) => { sample = sample.trimEnd() ? `${sample.trimEnd()} ${text}` : text; }} />
	</div>
	{#if error}<p role="alert" class="mt-2 text-xs text-destructive">{error}</p>{/if}
	{#if sample.trim() && !error}<p role="status" class="mt-2 text-xs text-emerald-500">Dictation works.</p>{/if}
	<p class="mt-2 text-[11px] text-muted-foreground">Your browser may send the audio to its vendor.</p>
{/if}
