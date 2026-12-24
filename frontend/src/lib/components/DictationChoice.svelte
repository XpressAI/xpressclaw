<script lang="ts">
	// The choice between dictating through the browser and through the instance's
	// transcription service. Shared by onboarding and Settings → Speech.
	import { onMount } from 'svelte';
	import { settings, type DictationSource, type SpeechSettings } from '$lib/api';
	import { dictationSource, speechSettings } from '$lib/speech';
	import { deviceDictationAvailable } from '$lib/deviceDictation';
	import DeviceDictationTest from '$lib/components/DeviceDictationTest.svelte';

	// serviceFields shows the service's URL, key and model here (onboarding). Settings
	// leaves them to its full service form and passes onsaved to refresh that form.
	let { serviceFields = false, onsaved }: { serviceFields?: boolean; onsaved?: (config: SpeechSettings) => void } = $props();
	let config = $state<SpeechSettings | null>(null);
	let choice = $state<DictationSource>('device');
	let deviceAvailable = $state(true);
	let apiKey = $state('');
	let saving = $state(false);
	let saved = $state(false);
	let error = $state('');

	onMount(async () => {
		deviceAvailable = deviceDictationAvailable();
		try {
			config = await settings.getSpeech();
			speechSettings.set(config);
			choice = dictationSource(config);
		} catch (cause) {
			error = cause instanceof Error ? cause.message : 'Could not load speech settings.';
		}
	});

	async function store(changes: Partial<SpeechSettings> & { api_key?: string }) {
		if (!config) return;
		saving = true;
		saved = false;
		error = '';
		try {
			const { has_api_key, ...fields } = config;
			config = await settings.putSpeech({ ...fields, ...changes });
			speechSettings.set(config);
			onsaved?.(config);
			saved = true;
		} catch (cause) {
			error = cause instanceof Error ? cause.message : 'Could not save the dictation choice.';
		} finally { saving = false; }
	}

	function choose(source: DictationSource) {
		choice = source;
		void store({ dictation_source: source });
	}

	function serviceKeydown(event: KeyboardEvent) {
		if (event.key !== 'Enter') return;
		event.preventDefault();
		void saveService();
	}

	async function saveService() {
		if (!config || !config.base_url.trim() || !config.stt_model.trim()) return;
		await store({ dictation_source: 'service', enabled: true, base_url: config.base_url, stt_model: config.stt_model, ...(apiKey.trim() ? { api_key: apiKey.trim() } : {}) });
		apiKey = '';
	}
</script>

<fieldset disabled={!config || saving} class="space-y-2">
	<legend class="text-xs text-muted-foreground">Choose how your speech becomes text.</legend>
	<label class="flex cursor-pointer items-start gap-3 rounded-lg border border-border p-3 has-[:checked]:border-primary">
		<input type="radio" name="dictation-source" value="device" checked={choice === 'device'} onchange={() => choose('device')} class="mt-0.5 accent-primary" />
		<span class="min-w-0 flex-1">
			<span class="block text-sm font-medium">This device</span>
			<span class="block text-xs text-muted-foreground">{deviceAvailable ? "Uses your browser's speech recognition. No setup needed." : 'Not available in this browser.'}</span>
		</span>
	</label>
	{#if choice === 'device' && deviceAvailable}<div class="pl-7"><DeviceDictationTest /></div>{/if}
	<label class="flex cursor-pointer items-start gap-3 rounded-lg border border-border p-3 has-[:checked]:border-primary">
		<input type="radio" name="dictation-source" value="service" checked={choice === 'service'} onchange={() => choose('service')} class="mt-0.5 accent-primary" />
		<span class="min-w-0 flex-1">
			<span class="block text-sm font-medium">Transcription service</span>
			<span class="block text-xs text-muted-foreground">Uses an OpenAI-compatible API. Needs an API key.</span>
		</span>
	</label>
	{#if choice === 'service' && config}
		{#if serviceFields}
			<!-- A div, because onboarding already wraps this in its own form. Enter saves the service only. -->
			<div role="group" aria-label="Transcription service" class="space-y-2 pl-7">
				<input type="url" required onkeydown={serviceKeydown} oninput={() => saved = false} bind:value={config.base_url} aria-label="API base URL" placeholder="https://api.openai.com/v1" class="w-full rounded-lg border border-border bg-background px-3 py-2 text-sm" />
				<input type="password" autocomplete="new-password" onkeydown={serviceKeydown} oninput={() => saved = false} bind:value={apiKey} aria-label="API key" placeholder={config.has_api_key ? 'Leave blank to keep the saved key' : 'API key'} class="w-full rounded-lg border border-border bg-background px-3 py-2 text-sm" />
				<input required maxlength="256" onkeydown={serviceKeydown} oninput={() => saved = false} bind:value={config.stt_model} aria-label="Transcription model" class="w-full rounded-lg border border-border bg-background px-3 py-2 text-sm" />
				<button type="button" onclick={() => void saveService()} class="rounded-lg border border-border px-3 py-1.5 text-xs hover:bg-accent">Save service</button>
			</div>
		{:else if !config.enabled}
			<p class="pl-7 text-xs text-muted-foreground">Enable the service below to finish.</p>
		{/if}
	{/if}
	{#if error}<p role="alert" class="text-xs text-destructive">{error}</p>{/if}
	{#if saved}<p role="status" class="text-xs text-emerald-500">Saved</p>{/if}
</fieldset>
