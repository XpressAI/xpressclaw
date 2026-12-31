// Dictation through the browser's own speech recognition (the Web Speech API).
// It needs no transcription service or API key on the instance. The browser
// decides where recognition runs; some browsers send audio to their vendor.

interface RecognitionAlternative { transcript: string }
interface RecognitionResult { isFinal: boolean; 0: RecognitionAlternative }
interface RecognitionResultEvent { resultIndex: number; results: ArrayLike<RecognitionResult> }
interface Recognition {
	lang: string;
	continuous: boolean;
	interimResults: boolean;
	onstart: (() => void) | null;
	onresult: ((event: RecognitionResultEvent) => void) | null;
	onerror: ((event: { error: string }) => void) | null;
	onend: (() => void) | null;
	start(): void;
	stop(): void;
	abort(): void;
}
type RecognitionConstructor = new () => Recognition;

function recognitionConstructor(): RecognitionConstructor | undefined {
	if (typeof window === 'undefined') return undefined;
	const scope = window as unknown as { SpeechRecognition?: RecognitionConstructor; webkitSpeechRecognition?: RecognitionConstructor };
	return scope.SpeechRecognition ?? scope.webkitSpeechRecognition;
}

export function deviceDictationAvailable(): boolean {
	return typeof window !== 'undefined' && window.isSecureContext && recognitionConstructor() !== undefined;
}

const errorMessages: Record<string, string> = {
	'not-allowed': 'Microphone access was denied. Allow microphone access to dictate.',
	'audio-capture': 'No microphone was found. Select an input device in your system sound settings.',
	'no-speech': 'No speech was detected. Please try again.',
	'network': 'Speech recognition could not be reached. Try again, or use API Access in Settings → Speech.',
	'service-not-allowed': 'Speech recognition is turned off on this device. Use API Access in Settings → Speech.',
	'language-not-supported': 'Speech recognition does not support your language on this device.',
};

export interface DeviceDictation {
	/** Stop listening and deliver what was heard. */
	finish(): void;
	/** Stop listening and discard what was heard. */
	cancel(): void;
}

export function startDeviceDictation(handlers: {
	onlistening: () => void;
	/** Everything heard so far, including words the browser may still revise. */
	onprogress?: (text: string) => void;
	ontranscript: (text: string) => void;
	onerror: (message: string) => void;
}): DeviceDictation {
	const Constructor = recognitionConstructor();
	if (!Constructor) throw new Error('Speech recognition is unavailable on this device.');
	const recognition = new Constructor();
	recognition.lang = navigator.language;
	recognition.continuous = true;
	recognition.interimResults = true;
	let finalTranscript = '';
	let latestTranscript = '';
	let cancelled = false;
	let failed = false;
	recognition.onstart = () => { if (!cancelled) handlers.onlistening(); };
	recognition.onresult = (event) => {
		// Rebuild from the full session result list rather than appending from
		// event.resultIndex, which browsers like Chrome Android / WebKit can
		// repeat with resultIndex = 0 and would otherwise duplicate sentences.
		const finals: string[] = [];
		const interims: string[] = [];
		for (let index = 0; index < event.results.length; index += 1) {
			const result = event.results[index];
			const segment = result[0]?.transcript?.trim() ?? '';
			if (!segment) continue;
			if (result.isFinal) finals.push(segment);
			else interims.push(segment);
		}
		finalTranscript = finals.join(' ');
		latestTranscript = [...finals, ...interims].join(' ');
		if (!cancelled) handlers.onprogress?.(latestTranscript);
	};
	recognition.onerror = (event) => {
		// "aborted" follows our own cancel; "no-speech" is reported by onend below.
		if (cancelled || event.error === 'aborted' || event.error === 'no-speech') return;
		failed = true;
		handlers.onerror(errorMessages[event.error] ?? `Speech recognition failed (${event.error}).`);
	};
	// The browser also ends recognition by itself after a long silence.
	recognition.onend = () => {
		if (cancelled || failed) return;
		// Fall back to the latest interim text if stop() ended before the browser
		// promoted the final spoken phrase to isFinal.
		const transcript = finalTranscript || latestTranscript;
		if (transcript) handlers.ontranscript(transcript);
		else handlers.onerror(errorMessages['no-speech']);
	};
	recognition.start();
	return {
		finish: () => recognition.stop(),
		cancel: () => { cancelled = true; recognition.abort(); },
	};
}
