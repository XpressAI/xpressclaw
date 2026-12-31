# Speech

XpressClaw provides dictation and read-aloud independently of the Agent's harness. No speech model needs to be embedded in a runner. Dictation works without setup on devices that have built-in speech recognition. Read-aloud needs an audio provider.

## Choose how dictation works

First-run setup and **Settings → Speech** offer two options.

- **Device Microphone** uses the speech recognition built into the device. It needs no provider and no API key. The device decides where recognition runs, and some send the audio to their vendor.
- **API Access** sends the recording to an OpenAI-compatible transcription API. It needs the provider details described below.

A box under the two options lets you try the selected one. The choice is saved for the instance. An instance that already uses an audio provider keeps **API Access** until you change it, and every other instance starts on **Device Microphone**. If the selected option cannot be used, for example on a device without speech recognition, dictation uses the other one when it is available.

## Set up an audio provider

Open **Settings → Speech**, select **API Access**, and enter:

- **API base URL**: the provider's API prefix, such as
  `https://api.openai.com/v1` or `http://localhost:8000/v1`.
- **API key**: the provider's key, or leave it empty for a local service without authentication. An empty field preserves an existing key, and **Remove saved key** clears it.
- **Transcription model**: a name accepted by your provider. The initial value is `whisper-1`.

Press **Save API details**. This also turns on read aloud, whose **Speech model** and **Voice** are in the **Read aloud** section below and start as `tts-1` and `alloy`. No runner update or restart is needed. The endpoint must
support both OpenAI audio routes. A service compatible only with chat
completions will not work for speech. XpressClaw sends:

| Operation | Request |
| --- | --- |
| Transcription | `POST <base>/audio/transcriptions`, multipart `file`, `model`, `response_format=json`; expects `{ "text": "..." }` |
| Read aloud | `POST <base>/audio/speech`, JSON `model`, `voice`, `input`, `response_format=mp3`; expects audio bytes |

Requests originate from the XpressClaw server, so a local provider must be
reachable from that server. `localhost` refers to the server's host/container,
not to a remote browser or an Agent container. An API key, when set, is sent as
a Bearer token. Redirects are not followed.

## Use speech

Press the microphone button beside **Send** in a conversation, task, Agent, or new-work composer. Grant microphone permission and speak. A wave beside the stop button follows your voice while it listens. Press the stop button or **Enter** to finish. Enter does not send the message while dictation is listening.

With **Device Microphone**, the words appear in the draft as you speak. With **API Access**, the transcript is appended when you finish, and **Cancel dictation** discards the recording or pending transcript. Review or edit the draft before sending. Dictation stops after five minutes, and an **API Access** recording must fit within 25 MiB.

Press **Read aloud** beside an Agent reply to hear an AI-generated voice.
Press it again to stop. Long replies are read in successive chunks; reasoning
traces, tool calls, fenced code, and embedded visualizations are skipped.
Starting another reply stops the previous playback. Speech never starts automatically.

With **API Access**, recordings are sent to the configured provider, and read-aloud text always is. With **Device Microphone**, XpressClaw never receives the audio. The device's own speech recognition handles it and may send it to its vendor, whose retention policy then applies. Raw recordings and
generated audio are not saved by XpressClaw; the transcript is saved when sent,
like any other message. Browser draft persistence also applies to dictated
text. The provider's own retention and billing policies apply.

## Storage and troubleshooting

Instance settings, the dictation choice, and the API key are stored in
`<system.data_dir>/speech-settings.json`, outside Project synchronization. The
file is atomically replaced with owner-only permissions on Unix. The key is
stored as plaintext in that restricted file, never returned by the settings API,
and never passed to an Agent harness.

Use HTTPS or localhost for dictation. On Linux Desktop, click **Dictate message** and choose **Allow microphone** in the XpressClaw prompt for your instance. **Finish dictation** becomes available once recording starts. On macOS, microphone access is under **System Settings → Privacy & Security → Microphone**. On Windows, enable microphone access for desktop apps under **Settings → Privacy & security → Microphone**.

Choose an input device in your system sound settings if none is available. The Linux DEB and RPM install the GStreamer capture and recording plugins. Source installations also need the base, good and bad plugin sets. Linux Desktop records WebM/Opus when the WebView supports it and otherwise records mono PCM in a WAV file. Chromium normally records WebM/Opus and Safari records MP4. Configure a transcription service that accepts the recording format.

Provider errors appear beside the microphone or read-aloud control. A 401
usually indicates an invalid key; a 404 may indicate an incorrect base URL or
unsupported audio route. Check the configured model and voice names for other
provider errors. Requests time out after two minutes, and failed dictation
preserves the text already in your draft.
