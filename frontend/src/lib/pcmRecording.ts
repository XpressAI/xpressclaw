const MAX_BYTES = 25 * 1024 * 1024;

function wavHeader(bytes: number, sampleRate: number): ArrayBuffer {
	const header = new ArrayBuffer(44);
	const view = new DataView(header);
	const tag = (offset: number, name: string) => new Uint8Array(header, offset, 4).set(new TextEncoder().encode(name));
	tag(0, 'RIFF');
	view.setUint32(4, bytes + 36, true);
	tag(8, 'WAVE');
	tag(12, 'fmt ');
	view.setUint32(16, 16, true);
	view.setUint16(20, 1, true); // linear PCM
	view.setUint16(22, 1, true); // mono
	view.setUint32(24, sampleRate, true);
	view.setUint32(28, sampleRate * 2, true);
	view.setUint16(32, 2, true);
	view.setUint16(34, 16, true);
	tag(36, 'data');
	view.setUint32(40, bytes, true);
	return header;
}

/** Start the audio context during the microphone click, before the native permission prompt. */
export function preparePcmRecording(complete: (audio: Blob) => void, fail: (error: Error) => void) {
	const context = new AudioContext({ sampleRate: 16000 });
	const ready = Promise.all([context.resume(), context.audioWorklet.addModule('/dictation-processor.js')]);
	let node: AudioWorkletNode | undefined;
	let source: MediaStreamAudioSourceNode | undefined;
	let closed = false;
	const chunks: ArrayBuffer[] = [];
	let bytes = 0;

	function cancel() {
		if (closed) return;
		closed = true;
		source?.disconnect();
		node?.disconnect();
		node?.port.close();
		chunks.length = 0;
		void context.close().catch(() => {});
	}
	void ready.catch(error => { if (!closed) fail(error); });
	return {
		async start(stream: MediaStream) {
			await ready;
			if (closed) return;
			source = context.createMediaStreamSource(stream);
			node = new AudioWorkletNode(context, 'xpressclaw-dictation', { channelCount: 1, channelCountMode: 'explicit' });
			node.onprocessorerror = () => fail(new Error('Could not record microphone audio.'));
			node.port.onmessage = ({ data }: MessageEvent<Int16Array<ArrayBuffer> | null>) => {
				if (closed) return;
				if (data === null) {
					const audio = bytes ? new Blob([wavHeader(bytes, context.sampleRate), ...chunks], { type: 'audio/wav' }) : new Blob();
					cancel();
					complete(audio);
				} else {
					bytes += data.byteLength;
					if (bytes + 44 > MAX_BYTES) fail(new Error('Recording exceeded 25 MiB. Please try a shorter message.'));
					else chunks.push(data.buffer);
				}
			};
			source.connect(node).connect(context.destination);
		},
		stop() { node?.port.postMessage('finish'); },
		cancel,
	};
}
