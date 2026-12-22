<script lang="ts">
	import { onMount, onDestroy } from 'svelte';
	import { preparePcmRecording } from '$lib/pcmRecording';
	import { isTauri } from '@tauri-apps/api/core';
	import { Mic, Square, X, LoaderCircle } from '@lucide/svelte';
	import { loadSpeechSettings, speechSettings, transcribeAudio } from '$lib/speech';

	let { disabled = false, error = $bindable(''), ontranscript }: { disabled?: boolean; error?: string; ontranscript: (text: string) => void } = $props();
	let phase = $state<'idle' | 'permission' | 'recording' | 'transcribing'>('idle');
	let supported = $state(false);
	let recorder: MediaRecorder | undefined;
	let pcm: ReturnType<typeof preparePcmRecording> | undefined;
	let stream: MediaStream | undefined;
	let request: AbortController | undefined;
	let timer: ReturnType<typeof setTimeout> | undefined;
	let generation = 0;

	onMount(() => {
		supported = !!navigator.mediaDevices?.getUserMedia && (typeof MediaRecorder !== 'undefined' || typeof AudioWorkletNode !== 'undefined');
		void loadSpeechSettings();
	});
	onDestroy(() => { cancel(); error = ''; });
	$effect(() => { if (disabled || !$speechSettings?.enabled) cancel(); });

	function releaseMicrophone() {
		clearTimeout(timer);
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
		releaseMicrophone();
		phase = 'idle';
	}

	function finish() {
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

	async function start() {
		error = '';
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

{#if $speechSettings?.enabled}
	<div class="relative flex items-center gap-1">
		<!-- The status sits before the button so the microphone stays beside Send while recording. -->
		{#if phase !== 'idle'}
			<span class="text-xs text-muted-foreground" role="status">{phase === 'recording' ? 'Recording…' : phase === 'permission' ? 'Microphone…' : 'Transcribing…'}</span>
			<button type="button" onclick={cancel} aria-label="Cancel dictation" title="Cancel dictation" class="rounded p-1 text-muted-foreground hover:text-foreground"><X size={14} /></button>
		{/if}
		<button
			type="button"
			onclick={() => phase === 'recording' ? finish() : start()}
			disabled={disabled || phase === 'permission' || phase === 'transcribing'}
			aria-label={phase === 'recording' ? 'Finish dictation' : 'Dictate message'}
			title={phase === 'recording' ? 'Finish and transcribe (5 minute limit)' : 'Dictate a message'}
			class="flex h-8 w-8 items-center justify-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-40"
		>
			{#if phase === 'recording'}<Square size={15} class="text-red-400" />
			{:else if phase === 'permission' || phase === 'transcribing'}<LoaderCircle size={15} class="animate-spin" />
			{:else}<Mic size={16} />{/if}
		</button>
	</div>
{/if}
