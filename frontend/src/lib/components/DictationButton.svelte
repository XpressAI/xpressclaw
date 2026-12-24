<script lang="ts">
	import { onMount, onDestroy } from 'svelte';
	import { preparePcmRecording } from '$lib/pcmRecording';
	import { isTauri } from '@tauri-apps/api/core';
	import { Mic, Square, X, LoaderCircle } from '@lucide/svelte';
	import { dictationSource, loadSpeechSettings, speechSettings, transcribeAudio } from '$lib/speech';
	import { startAudioLevel, type AudioLevelMeter } from '$lib/audioLevel';
	import { deviceDictationAvailable, startDeviceDictation, type DeviceDictation } from '$lib/deviceDictation';

	// source 'auto' follows the instance's saved dictation choice and falls back to
	// whichever of the two is usable; 'device' always uses the browser.
	// live gives device dictation the draft it is dictating into, so the words appear
	// in the text box as they are heard. Without it they show beside the microphone.
	let { disabled = false, error = $bindable(''), source = 'auto', live, ontranscript }: { disabled?: boolean; error?: string; source?: 'auto' | 'device'; live?: { get: () => string; set: (value: string) => void }; ontranscript: (text: string) => void } = $props();
	let phase = $state<'idle' | 'permission' | 'recording' | 'transcribing'>('idle');
	let supported = $state(false);
	let deviceAvailable = $state(false);
	let device: DeviceDictation | undefined;
	// Words heard so far during device dictation, shown beside the microphone.
	let heard = $state('');
	// True while device dictation is writing into the caller's draft.
	let writingDraft = $state(false);
	// The draft as it was when dictation started.
	let draftBefore = '';
	// Microphone loudness from 0 to 1 while listening, or null when it cannot be measured.
	let level = $state<number | null>(null);
	let meter: AudioLevelMeter | undefined;
	// Device dictation records inside the browser, so the bars need their own microphone stream.
	let meterStream: MediaStream | undefined;
	// Relative heights of the four level bars.
	const barWeights = [0.55, 1, 0.75, 0.45];

	// The bars are decoration: any failure here leaves dictation working with the plain stop icon.
	async function startMeter(current: number, recordingStream?: MediaStream) {
		try {
			const measured = recordingStream ?? await navigator.mediaDevices.getUserMedia({ audio: true });
			if (current !== generation || (phase !== 'recording' && phase !== 'permission')) {
				if (!recordingStream) measured.getTracks().forEach((track) => track.stop());
				return;
			}
			if (!recordingStream) meterStream = measured;
			meter = startAudioLevel(measured, (value) => { level = value; });
		} catch {
			level = null;
		}
	}

	function stopMeter() {
		meter?.stop();
		meter = undefined;
		meterStream?.getTracks().forEach((track) => track.stop());
		meterStream = undefined;
		level = null;
	}
	const appended = (text: string) => !text ? draftBefore : draftBefore.trimEnd() ? `${draftBefore.trimEnd()} ${text}` : text;
	const useService = $derived(source === 'auto' && Boolean($speechSettings?.enabled) && (dictationSource($speechSettings) === 'service' || !deviceAvailable));
	const available = $derived(useService || deviceAvailable);
	let recorder: MediaRecorder | undefined;
	let pcm: ReturnType<typeof preparePcmRecording> | undefined;
	let stream: MediaStream | undefined;
	let request: AbortController | undefined;
	let timer: ReturnType<typeof setTimeout> | undefined;
	let generation = 0;

	onMount(() => {
		supported = !!navigator.mediaDevices?.getUserMedia && (typeof MediaRecorder !== 'undefined' || typeof AudioWorkletNode !== 'undefined');
		deviceAvailable = deviceDictationAvailable();
		void loadSpeechSettings();
	});
	onDestroy(() => { cancel(); error = ''; });
	$effect(() => { if (disabled || !available) cancel(); });

	function releaseMicrophone() {
		clearTimeout(timer);
		stopMeter();
		stream?.getTracks().forEach((track) => track.stop());
		stream = undefined;
	}

	function cancel() {
		generation += 1;
		request?.abort();
		request = undefined;
		if (recorder && recorder.state !== 'inactive') recorder.stop();
		recorder = undefined;
		pcm?.cancel();
		pcm = undefined;
		if (device && writingDraft) live?.set(draftBefore);
		device?.cancel();
		device = undefined;
		heard = '';
		writingDraft = false;
		releaseMicrophone();
		phase = 'idle';
	}

	function finish() {
		if (device) {
			clearTimeout(timer);
			stopMeter();
			phase = 'transcribing';
			device.finish();
			return;
		}
		if (pcm) pcm.stop();
		else if (recorder?.state === 'recording') recorder.stop();
		releaseMicrophone();
	}

	async function transcribe(current: number, audio: Blob) {
		if (current !== generation) return;
		recorder = undefined;
		pcm = undefined;
		releaseMicrophone();
		phase = 'transcribing';
		request = new AbortController();
		try {
			if (!audio.size) throw new Error('No audio was recorded. Please try again.');
			const transcript = await transcribeAudio(audio, request.signal);
			if (current !== generation) return;
			if (!transcript) throw new Error('No speech was detected. Please try again.');
			ontranscript(transcript);
		} catch (cause) {
			if (current === generation) error = cause instanceof Error ? cause.message : 'Transcription failed.';
		} finally {
			if (current === generation) { phase = 'idle'; request = undefined; }
		}
	}

	function startDevice() {
		const current = ++generation;
		phase = 'permission';
		draftBefore = live?.get() ?? '';
		writingDraft = Boolean(live);
		const settle = (apply: () => void) => {
			if (current !== generation) return;
			clearTimeout(timer);
			stopMeter();
			device = undefined;
			heard = '';
			writingDraft = false;
			phase = 'idle';
			apply();
		};
		try {
			device = startDeviceDictation({
				onlistening: () => {
					if (current !== generation) return;
					phase = 'recording';
					timer = setTimeout(finish, 5 * 60 * 1000);
					void startMeter(current);
				},
				onprogress: (text) => {
					if (current !== generation) return;
					if (live) live.set(appended(text));
					else heard = text;
				},
				ontranscript: (text) => settle(() => { if (live) live.set(appended(text)); else ontranscript(text); }),
				onerror: (message) => settle(() => { live?.set(draftBefore); error = message; }),
			});
		} catch (cause) {
			settle(() => { error = cause instanceof Error ? cause.message : 'Speech recognition is unavailable in this browser.'; });
		}
	}

	async function start() {
		error = '';
		if (!useService) { startDevice(); return; }
		if (!supported) {
			error = !window.isSecureContext ? 'Connect to the instance with HTTPS or localhost to use the microphone.' : 'Audio recording is unavailable in this browser or webview.';
			return;
		}
		const current = ++generation;
		phase = 'permission';
		try {
			// Older WebKitGTK/GStreamer combinations advertise MP4 but cannot finalize audio.
			const linuxDesktop = isTauri() && navigator.platform.startsWith('Linux');
			const formats = linuxDesktop ? ['audio/webm;codecs=opus'] : ['audio/webm;codecs=opus', 'audio/mp4', 'audio/ogg;codecs=opus'];
			const mimeType = typeof MediaRecorder !== 'undefined' && formats.find(type => MediaRecorder.isTypeSupported(type));
			if (!mimeType) {
				if (typeof AudioWorkletNode === 'undefined') throw new Error('This webview cannot record a supported audio format.');
				pcm = preparePcmRecording(audio => { void transcribe(current, audio); }, cause => {
					if (current !== generation) return;
					cancel();
					error = cause.message;
				});
			}
			const acquired = await navigator.mediaDevices.getUserMedia({ audio: true });
			if (current !== generation) {
				acquired.getTracks().forEach((track) => track.stop());
				return;
			}
			stream = acquired;
			if (pcm) {
				await pcm.start(acquired);
				if (current !== generation) return;
			} else if (mimeType) {
				const recording = new MediaRecorder(acquired, { mimeType });
				recorder = recording;
				const chunks: Blob[] = [];
				let size = 0;
				recording.ondataavailable = (event) => {
					if (current !== generation) return;
					size += event.data.size;
					if (size > 25 * 1024 * 1024) {
						cancel();
						error = 'Recording exceeded 25 MiB. Please try a shorter message.';
						return;
					}
					chunks.push(event.data);
				};
				recording.onerror = () => {
					if (current !== generation) return;
					cancel();
					error = 'Microphone recording failed. Please try again.';
				};
				recording.onstop = () => { void transcribe(current, new Blob(chunks, { type: recording.mimeType })); };
				recording.start(1000);
			}
			phase = 'recording';
			timer = setTimeout(finish, 5 * 60 * 1000);
			void startMeter(current, acquired);
		} catch (cause) {
			if (current !== generation) return;
			cancel();
			if (cause instanceof DOMException && cause.name === 'NotAllowedError') {
				error = isTauri()
					? 'Microphone access was denied. Allow XpressClaw to use the microphone in the permission prompt or your system privacy settings.'
					: 'Microphone access was denied. Allow access in your browser settings to dictate.';
			} else if (cause instanceof DOMException && cause.name === 'NotFoundError') {
				error = 'No microphone was found. Select an input device in your system sound settings.';
			} else {
				error = cause instanceof Error ? cause.message : 'Could not access the microphone.';
			}
		}
	}
</script>

{#if available}
	<div class="relative flex items-center gap-1">
		<!-- The status sits before the button so the microphone stays beside Send while recording. -->
		{#if phase !== 'idle' && !writingDraft}
			<span class="text-xs text-muted-foreground" role="status">{phase === 'recording' && heard ? `…${heard.slice(-48)}` : phase === 'recording' ? 'Recording…' : phase === 'permission' ? 'Microphone…' : 'Transcribing…'}</span>
			<button type="button" onclick={cancel} aria-label="Cancel dictation" title="Cancel dictation" class="rounded p-1 text-muted-foreground hover:text-foreground"><X size={14} /></button>
		{/if}
		<button
			type="button"
			onclick={() => phase === 'recording' ? finish() : start()}
			disabled={disabled || phase === 'permission' || phase === 'transcribing'}
			aria-label={phase === 'recording' ? 'Finish dictation' : 'Dictate message'}
			title={phase === 'recording' ? 'Finish and transcribe (5 minute limit)' : useService ? 'Dictate a message' : 'Dictate a message with this browser\'s speech recognition'}
			class="flex h-8 w-8 items-center justify-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-40"
		>
			{#if phase === 'recording' && level !== null}
				<!-- Level bars follow the voice; pressing them finishes, like the stop icon. -->
				<span data-dictation-level class="flex h-4 items-center gap-[2px]" aria-hidden="true">
					{#each barWeights as weight}<span class="w-[2.5px] rounded-full bg-red-400 transition-[height] duration-75" style="height: {3 + Math.round(13 * weight * level)}px"></span>{/each}
				</span>
			{:else if phase === 'recording'}<Square size={15} class="text-red-400 {writingDraft ? 'animate-pulse' : ''}" />
			{:else if phase === 'permission' || phase === 'transcribing'}<LoaderCircle size={15} class="animate-spin" />
			{:else}<Mic size={16} />{/if}
		</button>
	</div>
{/if}
