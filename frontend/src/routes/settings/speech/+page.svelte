<script lang="ts">
	import { settings } from '$lib/api';
	import { speechSettings } from '$lib/speech';
	import DictationChoice from '$lib/components/DictationChoice.svelte';

	// DictationChoice loads the settings into the shared store; read aloud edits its two fields.
	let ttsModel = $state('');
	let voice = $state('');
	let loaded = false;
	let saving = $state(false);
	let saved = $state(false);
	let error = $state('');
	$effect(() => {
		if (!$speechSettings || loaded) return;
		ttsModel = $speechSettings.tts_model;
		voice = $speechSettings.voice;
		loaded = true;
	});

	async function saveReadAloud(event: SubmitEvent) {
		event.preventDefault();
		if (!$speechSettings || saving) return;
		saving = true;
		saved = false;
		error = '';
		try {
			const { has_api_key, ...fields } = $speechSettings;
			speechSettings.set(await settings.putSpeech({ ...fields, tts_model: ttsModel, voice }));
			saved = true;
		} catch (cause) {
			error = cause instanceof Error ? cause.message : 'Could not save read aloud settings.';
		} finally { saving = false; }
	}

	const field = 'w-full rounded-lg border border-border bg-background px-3 py-2 text-sm';
</script>

<div class="max-w-3xl space-y-6 p-6">
	<div>
		<h1 class="text-2xl font-bold">Speech</h1>
		<p class="mt-1 text-sm text-muted-foreground">Dictate messages and have Agent replies read aloud.</p>
	</div>
	<section class="rounded-lg border border-border bg-card p-5">
		<h2 class="mb-2 text-sm font-semibold">Dictation</h2>
		<DictationChoice />
	</section>
	{#if $speechSettings}
		<form onsubmit={saveReadAloud} oninput={() => saved = false} class="space-y-4 rounded-lg border border-border bg-card p-5">
			<div>
				<h2 class="text-sm font-semibold">Read aloud</h2>
				<p class="mt-0.5 text-xs text-muted-foreground">{$speechSettings.enabled ? 'Reads replies in an AI-generated voice through the API Access details above. It starts only when you press play.' : 'Needs API Access. Select it above and save its details to turn read aloud on.'}</p>
			</div>
			<fieldset disabled={saving} class="grid gap-4 disabled:opacity-60 sm:grid-cols-2">
				<div class="space-y-1.5"><label for="speech-tts-model" class="block text-sm font-medium">Speech model</label><input id="speech-tts-model" required maxlength="256" bind:value={ttsModel} class={field} /></div>
				<div class="space-y-1.5"><label for="speech-voice" class="block text-sm font-medium">Voice</label><input id="speech-voice" required maxlength="256" bind:value={voice} class={field} /></div>
			</fieldset>
			{#if error}<p role="alert" class="text-xs text-destructive">{error}</p>{/if}
			<div class="flex items-center gap-3"><button type="submit" disabled={saving} class="rounded-lg bg-primary px-4 py-2 text-sm font-medium text-primary-foreground disabled:opacity-50">{saving ? 'Saving…' : 'Save read aloud'}</button>{#if saved}<span role="status" class="text-sm text-emerald-500">Saved</span>{/if}</div>
		</form>
	{/if}
</div>
