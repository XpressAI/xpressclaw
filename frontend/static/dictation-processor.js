// AudioWorklet globals are provided by the WebView's audio rendering thread.
class DictationProcessor extends AudioWorkletProcessor {
	constructor() {
		super();
		this.samples = new Int16Array(2048);
		this.used = 0;
		this.finished = false;
		this.port.onmessage = () => {
			this.finished = true;
			if (this.used) this.port.postMessage(this.samples.slice(0, this.used));
			this.port.postMessage(null);
		};
	}

	process(inputs) {
		if (this.finished) return false;
		const mono = inputs[0]?.[0];
		if (mono) {
			for (const value of mono) {
				const sample = Math.max(-1, Math.min(1, value));
				this.samples[this.used++] = Math.round(sample * (sample < 0 ? 32768 : 32767));
				if (this.used === this.samples.length) {
					this.port.postMessage(this.samples, [this.samples.buffer]);
					this.samples = new Int16Array(2048);
					this.used = 0;
				}
			}
		}
		// Leave the output silent while keeping this capture node in the graph.
		return true;
	}
}

registerProcessor('xpressclaw-dictation', DictationProcessor);
