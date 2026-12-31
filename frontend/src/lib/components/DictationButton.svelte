<script lang="ts">
	import { onMount, onDestroy, tick } from 'svelte';
	import { preparePcmRecording } from '$lib/pcmRecording';
	import { isTauri } from '@tauri-apps/api/core';
	import { Mic, Square, X, LoaderCircle } from '@lucide/svelte';
	import { dictationSource, loadSpeechSettings, speechSettings, transcribeAudio } from '$lib/speech';
	import { startAudioLevel, type AudioLevelMeter } from '$lib/audioLevel';
	import { deviceDictationAvailable, startDeviceDictation, type DeviceDictation } from '$lib/deviceDictation';

	// source 'auto' follows the instance's saved dictation choice and falls back to
	// whichever of the two is usable; 'device' and 'service' force one, for trying it.
	// live is the draft being dictated into. Device dictation writes the words into it
	// as they are heard; service dictation delivers them through ontranscript at the end.
	let { disabled = false, error = $bindable(''), source = 'auto', live, ontranscript }: { disabled?: boolean; error?: string; source?: 'auto' | 'device' | 'service'; live: { get: () => string; set: (value: string) => void }; ontranscript: (text: string) => void } = $props();
	let phase = $state<'idle' | 'permission' | 'recording' | 'transcribing'>('idle');
	let supported = $state(false);
	let deviceAvailable = $state(false);
	let device: DeviceDictation | undefined;
	// True while device dictation is writing into the caller's draft.
	let writingDraft = $state(false);
	// The draft as it was when dictation started (or after a manual edit).
	let draftBefore = '';
	let absorbedTranscript = '';
	let lastTranscript = '';
	let lastTail = '';
	let lastWrittenDraft = '';
	let meter: AudioLevelMeter | undefined;
	// Recent voice levels (0 to 1), oldest first, drawn as the scrolling wave. Empty when not listening.
	let wave = $state<number[]>([]);
	// The wave covers the composer's toolbar row to the left of the button. The row is
	// the nearest ancestor marked data-dictation-row; without one no wave is drawn.
	let container = $state<HTMLElement>();
	let actionButton = $state<HTMLButtonElement>();
	let waveWidth = $state(0);
	const waveBarPitch = 5;
	// Device dictation records inside the browser, so the wave needs its own microphone stream.
	let meterStream: MediaStream | undefined;

	// The wave is decoration: any failure here leaves dictation working with the plain stop icon.
	async function startMeter(current: number, recordingStream?: MediaStream) {
		const row = container?.closest<HTMLElement>('[data-dictation-row]');
		if (!row || !container) return;
		waveWidth = Math.max(0, container.getBoundingClientRect().left - row.getBoundingClientRect().left - 24);
		const maxBars = Math.floor(waveWidth / waveBarPitch);
		if (maxBars <= 0) return;
		let acquired: MediaStream | undefined;
		try {
			const measured = recordingStream ?? (acquired = await navigator.mediaDevices.getUserMedia({ audio: true }));
			if (current !== generation || (phase !== 'recording' && phase !== 'permission')) {
				acquired?.getTracks().forEach((track) => track.stop());
				return;
			}
			meter = startAudioLevel(measured, (level) => { wave = [...wave, level].slice(-maxBars); });
			if (acquired) meterStream = acquired;
		} catch {
			acquired?.getTracks().forEach((track) => track.stop());
			// No wave; dictation itself is unaffected.
		}
	}

	function stopMeter() {
		meter?.stop();
		meter = undefined;
		meterStream?.getTracks().forEach((track) => track.stop());
		meterStream = undefined;
		wave = [];
	}
	const joinDraft = (base: string, text: string) => !text ? base : base.trimEnd() ? `${base.trimEnd()} ${text}` : text;

	function extractEditedPrefix(current: string, tail: string): string | null {
		if (!tail || !current.endsWith(tail)) return null;
		const prefix = current.slice(0, current.length - tail.length);
		if (prefix && !/\s$/.test(prefix)) return null;
		return prefix.trimEnd();
	}

	const isWordContinuation = (left: string, right: string) =>
		/[\p{Script=Latin}\p{Script=Cyrillic}\p{Script=Greek}\p{N}]$/u.test(left) &&
		/^[\p{Script=Latin}\p{Script=Cyrillic}\p{Script=Greek}\p{N}]/u.test(right);

	const stripLeadingSeparators = (value: string) => value.replace(/^[\s,.;:!?。、！？]+/, '').trim();

	function tokenizeWords(text: string): { norm: string; end: number }[] {
		const tokens: { norm: string; end: number }[] = [];
		for (const match of text.matchAll(/[\p{L}\p{N}]+(?:['’][\p{L}\p{N}]+)*/gu)) {
			const start = match.index ?? 0;
			tokens.push({ norm: match[0].toLowerCase().replaceAll('’', "'"), end: start + match[0].length });
		}
		return tokens;
	}

	function unabsorbedSuffix(text: string, absorbed: string, draft: string): string {
		if (!absorbed) return text;
		if (!text) return '';
		const lowerText = text.toLowerCase();
		const lowerAbsorbed = absorbed.toLowerCase();
		if (lowerText === lowerAbsorbed) return '';
		const textTokens = tokenizeWords(text);
		const draftTokens = tokenizeWords(draft);
		let overlap = 0;
		const maxOverlap = Math.min(draftTokens.length, textTokens.length);
		for (let size = maxOverlap; size >= 1; size -= 1) {
			let matches = true;
			for (let index = 0; index < size; index += 1) {
				if (draftTokens[draftTokens.length - size + index].norm !== textTokens[index].norm) {
					matches = false;
					break;
				}
			}
			if (matches) {
				overlap = size;
				break;
			}
		}
		const overlapEnd = overlap > 0 ? textTokens[overlap - 1].end : 0;
		if (lowerText.startsWith(lowerAbsorbed)) {
			const rest = text.slice(absorbed.length);
			if (!isWordContinuation(absorbed, rest)) {
				const cut = Math.max(absorbed.length, overlapEnd);
				return stripLeadingSeparators(text.slice(cut));
			}
		}
		if (!textTokens.length) return '';
		const absorbedTokens = tokenizeWords(absorbed);
		let absorbedCommon = 0;
		while (
			absorbedCommon < absorbedTokens.length &&
			absorbedCommon < textTokens.length &&
			absorbedTokens[absorbedCommon].norm === textTokens[absorbedCommon].norm
		) {
			absorbedCommon += 1;
		}
		const skip = overlap > absorbedCommon ? overlap : absorbedTokens.length;
		if (skip <= 0) return text;
		if (skip >= textTokens.length) return '';
		return stripLeadingSeparators(text.slice(textTokens[skip - 1].end));
	}

	function applyLiveTranscript(text: string) {
		const current = live.get();
		if (current !== lastWrittenDraft) {
			const editedPrefix = extractEditedPrefix(current, lastTail);
			if (editedPrefix !== null) {
				draftBefore = editedPrefix;
			} else {
				// User edited inside or after the dictated tail; keep their draft as the base
				// and absorb what was already recognized so it is not overwritten or duplicated.
				draftBefore = current;
				absorbedTranscript = lastTranscript;
				lastTail = '';
			}
		}
		const tail = unabsorbedSuffix(text, absorbedTranscript, draftBefore);
		const next = joinDraft(draftBefore, tail);
		lastTranscript = text;
		lastTail = tail;
		lastWrittenDraft = next;
		if (next !== current) live.set(next);
	}

	function restoreActionFocus(current: number) {
		void tick().then(() => {
			if (current !== generation || phase !== 'recording') return;
			if (!document.activeElement || document.activeElement === document.body) {
				actionButton?.focus({ preventScroll: true });
			}
		});
	}
	const useService = $derived(Boolean($speechSettings?.enabled) && (source === 'service' || (source === 'auto' && (dictationSource($speechSettings) === 'service' || !deviceAvailable))));
	const available = $derived(useService || (source !== 'service' && deviceAvailable));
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
	onDestroy(() => { cancel(false); error = ''; });
	$effect(() => { if (disabled || !available) cancel(false); });

	function releaseMicrophone() {
		clearTimeout(timer);
		stopMeter();
		stream?.getTracks().forEach((track) => track.stop());
		stream = undefined;
	}

	function cancel(restoreDraft = true) {
		generation += 1;
		request?.abort();
		request = undefined;
		if (recorder && recorder.state !== 'inactive') recorder.stop();
		recorder = undefined;
		pcm?.cancel();
		pcm = undefined;
		if (device && restoreDraft && live.get() === lastWrittenDraft) live.set(draftBefore);
		device?.cancel();
		device = undefined;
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
		draftBefore = live.get();
		absorbedTranscript = '';
		lastTranscript = '';
		lastTail = '';
		lastWrittenDraft = draftBefore;
		writingDraft = true;
		const settle = (apply: () => void) => {
			if (current !== generation) return;
			clearTimeout(timer);
			stopMeter();
			device = undefined;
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
					restoreActionFocus(current);
					void startMeter(current);
				},
				onprogress: (text) => { if (current === generation) applyLiveTranscript(text); },
				ontranscript: (text) => settle(() => applyLiveTranscript(text)),
				onerror: (message) => settle(() => {
					if (live.get() === lastWrittenDraft) live.set(draftBefore);
					error = message;
				}),
			});
		} catch (cause) {
			settle(() => { error = cause instanceof Error ? cause.message : 'Speech recognition is unavailable in this browser.'; });
		}
	}

	function isOwnEnterTarget(target: EventTarget | null): boolean {
		if (!(target instanceof HTMLElement)) return false;
		if (target === actionButton) return true;
		const composer = container?.closest<HTMLElement>('[data-dictation-composer]')
			?? container?.closest<HTMLElement>('[data-dictation-row]')?.parentElement;
		if (!composer?.contains(target)) return false;
		const markedInput = composer.querySelector<HTMLElement>('[data-dictation-input]');
		if (markedInput) return target === markedInput;
		return target instanceof HTMLTextAreaElement;
	}

	// Enter finishes dictation. It is caught before the composer sees it, so it does not also send.
	function finishOnEnter(event: KeyboardEvent) {
		if (
			phase !== 'recording' ||
			event.key !== 'Enter' ||
			event.repeat ||
			event.shiftKey ||
			event.ctrlKey ||
			event.metaKey ||
			event.altKey ||
			event.isComposing ||
			event.keyCode === 229 ||
			!isOwnEnterTarget(event.target)
		) return;
		event.preventDefault();
		event.stopPropagation();
		finish();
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
			restoreActionFocus(current);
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

<svelte:window onkeydowncapture={finishOnEnter} />

{#if available}
	<div bind:this={container} class="relative flex items-center gap-1">
		{#if wave.length}
			<!-- The newest level enters on the right and scrolls left, over the row's other controls. -->
			<div data-dictation-wave aria-hidden="true" class="absolute right-full top-1/2 z-10 mr-2 flex h-8 -translate-y-1/2 items-center justify-end gap-[3px] overflow-hidden bg-card" style="width: {waveWidth}px">
				{#each wave as level}<span class="w-[2px] shrink-0 rounded-full bg-muted-foreground" style="height: {2 + Math.round(24 * level)}px"></span>{/each}
			</div>
		{/if}
		<!-- The status sits before the button so the microphone stays beside Send while recording. -->
		{#if phase !== 'idle' && !writingDraft}
			<!-- While recording, the wave and the stop icon say it; no label. -->
			{#if phase !== 'recording'}<span class="text-xs text-muted-foreground" role="status">{phase === 'permission' ? 'Microphone…' : 'Transcribing…'}</span>{/if}
			<button type="button" onclick={() => cancel(true)} aria-label="Cancel dictation" title="Cancel dictation" class="rounded p-1 text-muted-foreground hover:text-foreground"><X size={14} /></button>
		{/if}
		<button
			bind:this={actionButton}
			type="button"
			onclick={() => phase === 'recording' ? finish() : start()}
			disabled={disabled || phase === 'permission' || phase === 'transcribing'}
			aria-label={phase === 'recording' ? 'Finish dictation' : 'Dictate message'}
			title={phase === 'recording' ? 'Finish and transcribe (5 minute limit)' : useService ? 'Dictate a message' : 'Dictate a message with this browser\'s speech recognition'}
			class="flex h-8 w-8 items-center justify-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-40"
		>
			{#if phase === 'recording'}<Square size={14} class="fill-red-500 text-red-500" />
			{:else if phase === 'permission' || phase === 'transcribing'}<LoaderCircle size={15} class="animate-spin" />
			{:else}<Mic size={16} />{/if}
		</button>
	</div>
{/if}
