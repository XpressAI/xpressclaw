<script lang="ts">
	// The choice between dictating with the device microphone and through an API,
	// with one box to try the selected option. Shared by onboarding and Settings → Speech.
	import { onMount } from 'svelte';
	import { Mic, KeyRound } from '@lucide/svelte';
	import { settings, type DictationSource, type SpeechSettings } from '$lib/api';
	import { dictationSource, speechSettings } from '$lib/speech';
	import { deviceDictationAvailable } from '$lib/deviceDictation';
	import DictationButton from '$lib/components/DictationButton.svelte';

	// apiFields puts the API's URL, key and model under its option. Settings turns it
	// off because its service form below already has them.
	let { apiFields = true, onsaved }: { apiFields?: boolean; onsaved?: (config: SpeechSettings) => void } = $props();
	let config = $state<SpeechSettings | null>(null);
	let choice = $state<DictationSource>('device');
	let deviceAvailable = $state(true);
	let apiKey = $state('');
	let saving = $state(false);
	let serviceSaved = $state(false);
	let error = $state('');
	// The try-it box.
	let sample = $state('');
	let testError = $state('');
	// Recent voice levels, oldest first, drawn as the wave. Empty when not listening.
	let wave = $state<number[]>([]);
	const waveBars = 90;
	const canTry = $derived(choice === 'device' ? deviceAvailable : Boolean(config?.enabled));
	const tryHint = $derived(canTry ? '' : choice === 'device' ? 'Not available on this device.' : apiFields ? 'Save the API details to try it.' : 'Enable the service below to try it.');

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
		if (!config) return false;
		saving = true;
		error = '';
		try {
			const { has_api_key, ...fields } = config;
			config = await settings.putSpeech({ ...fields, ...changes });
			speechSettings.set(config);
			onsaved?.(config);
			return true;
		} catch (cause) {
			error = cause instanceof Error ? cause.message : 'Could not save the dictation choice.';
			return false;
		} finally { saving = false; }
	}

	function choose(source: DictationSource) {
		choice = source;
		void store({ dictation_source: source });
	}

	async function saveService() {
		if (!config || !config.base_url.trim() || !config.stt_model.trim()) return;
		serviceSaved = await store({ enabled: true, base_url: config.base_url, stt_model: config.stt_model, ...(apiKey.trim() ? { api_key: apiKey.trim() } : {}) });
		if (serviceSaved) apiKey = '';
	}

	function serviceKeydown(event: KeyboardEvent) {
		if (event.key !== 'Enter') return;
		// Onboarding wraps this in its own form; Enter here saves the API details only.
		event.preventDefault();
		void saveService();
	}

	const option = 'block rounded-xl border bg-card p-4 transition-colors';
	const selected = 'border-primary ring-1 ring-primary/30';
	const field = 'w-full rounded-lg border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring';
</script>

<fieldset disabled={!config} class="min-w-0 space-y-3">
	<legend class="mb-3 text-xs text-muted-foreground">Choose how your speech becomes text.</legend>

	<div data-dictation-option="device" class="{option} {choice === 'device' ? selected : 'border-border'}">
		<label class="flex cursor-pointer items-start gap-3">
			<input type="radio" name="dictation-source" value="device" checked={choice === 'device'} disabled={saving} onchange={() => choose('device')} class="mt-1 accent-primary" />
			<span class="min-w-0 flex-1">
				<span class="flex items-center gap-1.5 text-sm font-medium"><Mic size={15} class="text-muted-foreground" />Device Microphone</span>
				<span class="mt-0.5 block text-xs text-muted-foreground">Uses this device's built-in speech recognition. No setup needed. Audio may leave this device for recognition.</span>
			</span>
		</label>
	</div>

	<div data-dictation-option="service" class="{option} {choice === 'service' ? selected : 'border-border'}">
		<label class="flex cursor-pointer items-start gap-3">
			<input type="radio" name="dictation-source" value="service" checked={choice === 'service'} disabled={saving} onchange={() => choose('service')} class="mt-1 accent-primary" />
			<span class="min-w-0 flex-1">
				<span class="flex items-center gap-1.5 text-sm font-medium"><KeyRound size={15} class="text-muted-foreground" />API Access</span>
				<span class="mt-0.5 block text-xs text-muted-foreground">An OpenAI-compatible transcription API. Needs an API key.</span>
			</span>
		</label>
		{#if choice === 'service' && apiFields && config}
			<div role="group" aria-label="API Access" class="mt-3 grid gap-2 pl-7 sm:grid-cols-2">
				<input type="url" bind:value={config.base_url} onkeydown={serviceKeydown} oninput={() => serviceSaved = false} aria-label="Transcription API base URL" placeholder="https://api.openai.com/v1" class={field} />
				<input maxlength="256" bind:value={config.stt_model} onkeydown={serviceKeydown} oninput={() => serviceSaved = false} aria-label="Transcription model" class={field} />
				<input type="password" autocomplete="new-password" bind:value={apiKey} onkeydown={serviceKeydown} oninput={() => serviceSaved = false} aria-label="Transcription API key" placeholder={config.has_api_key ? 'Saved. Enter a new key to replace it' : 'API key'} class="{field} sm:col-span-2" />
				<div class="flex items-center gap-2 sm:col-span-2">
					<button type="button" onclick={() => void saveService()} disabled={saving} class="rounded-lg border border-border px-3 py-1.5 text-xs hover:bg-accent disabled:opacity-50">{saving ? 'Saving…' : 'Save API details'}</button>
					{#if serviceSaved}<span role="status" class="text-xs text-emerald-500">Saved</span>{/if}
				</div>
			</div>
		{/if}
	</div>

	<div data-dictation-test class="ai-card overflow-hidden focus-within:ring-1 focus-within:ring-primary/35">
		<textarea bind:value={sample} rows="2" aria-label="Dictation test" placeholder="Try it. Press the microphone and speak." class="block w-full resize-none bg-transparent px-3 pb-1 pt-2.5 text-sm text-foreground placeholder:text-muted-foreground focus:outline-none"></textarea>
		<div class="flex h-10 items-center gap-3 px-3 pb-1">
			<!-- The voice wave: the newest level enters on the right and scrolls left. -->
			<div data-dictation-wave class="flex h-6 min-w-0 flex-1 items-center justify-end gap-[3px] overflow-hidden" aria-hidden="true">
				{#each wave as level}<span class="w-[2px] shrink-0 rounded-full bg-muted-foreground/70" style="height: {2 + Math.round(20 * level)}px"></span>{/each}
			</div>
			{#if tryHint}<span class="shrink-0 text-xs text-muted-foreground">{tryHint}</span>{/if}
			{#key choice}
				<DictationButton source={choice} bind:error={testError} live={{ get: () => sample, set: (value) => { sample = value; } }}
					onlevel={(level) => { wave = level === null ? [] : [...wave, level].slice(-waveBars); }}
					ontranscript={(text) => { sample = sample.trimEnd() ? `${sample.trimEnd()} ${text}` : text; }} />
			{/key}
		</div>
	</div>
	{#if testError}<p role="alert" class="text-xs text-destructive">{testError}</p>{/if}
	{#if error}<p role="alert" class="text-xs text-destructive">{error}</p>{/if}
</fieldset>
