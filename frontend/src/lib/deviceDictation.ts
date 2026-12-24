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
	return window.isSecureContext && recognitionConstructor() !== undefined;
}

const errorMessages: Record<string, string> = {
	'not-allowed': 'Microphone access was denied. Allow access in your browser settings to dictate.',
	'audio-capture': 'No microphone was found. Select an input device in your system sound settings.',
	'no-speech': 'No speech was detected. Please try again.',
	'network': 'This browser could not reach its speech recognition service. Try again, or configure a transcription service in Settings → Speech.',
	'service-not-allowed': 'Speech recognition is turned off in this browser. Configure a transcription service in Settings → Speech.',
	'language-not-supported': 'This browser cannot recognize speech in your browser language.',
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
	if (!Constructor) throw new Error('Speech recognition is unavailable in this browser.');
	const recognition = new Constructor();
	recognition.lang = navigator.language;
	recognition.continuous = true;
	recognition.interimResults = true;
	const finalSegments: string[] = [];
	let cancelled = false;
	let failed = false;
	recognition.onstart = () => { if (!cancelled) handlers.onlistening(); };
	recognition.onresult = (event) => {
		let interim = '';
		for (let index = event.resultIndex; index < event.results.length; index += 1) {
			const result = event.results[index];
			if (result.isFinal) finalSegments.push(result[0].transcript.trim());
			else interim += result[0].transcript;
		}
		if (!cancelled) handlers.onprogress?.([...finalSegments, interim.trim()].filter(Boolean).join(' '));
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
		const transcript = finalSegments.filter(Boolean).join(' ');
		if (transcript) handlers.ontranscript(transcript);
		else handlers.onerror(errorMessages['no-speech']);
	};
	recognition.start();
	return {
		finish: () => recognition.stop(),
		cancel: () => { cancelled = true; recognition.abort(); },
	};
}
