// Reports how loud a microphone stream is, for the dictation button's level bars.

export interface AudioLevelMeter { stop(): void }

/** Calls onlevel with a loudness between 0 and 1 about fifteen times a second. */
export function startAudioLevel(stream: MediaStream, onlevel: (level: number) => void): AudioLevelMeter {
	const context = new AudioContext();
	try {
		const analyser = context.createAnalyser();
		analyser.fftSize = 512;
		const source = context.createMediaStreamSource(stream);
		source.connect(analyser);
		const samples = new Uint8Array(analyser.fftSize);
		const timer = setInterval(() => {
			analyser.getByteTimeDomainData(samples);
			let sumOfSquares = 0;
			for (const sample of samples) sumOfSquares += ((sample - 128) / 128) ** 2;
			const rootMeanSquare = Math.sqrt(sumOfSquares / samples.length);
			// Speech at a normal distance sits around 0.05 to 0.25, so scale it to fill the bars.
			onlevel(Math.min(1, rootMeanSquare * 5));
		}, 66);
		return {
			stop() {
				clearInterval(timer);
				source.disconnect();
				void context.close();
			}
		};
	} catch (cause) {
		void context.close();
		throw cause;
	}
}
