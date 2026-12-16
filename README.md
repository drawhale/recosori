<p align="center">
  <img src="assets/icon.svg" width="112" alt="Recosori icon">
</p>

<h1 align="center">Recosori</h1>

<p align="center">
  A native macOS voice recorder that transcribes in real time, separates speakers, and summarizes with Claude.
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a>
  <a href="https://slint.dev"><img src="https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png" height="20" alt="Made with Slint"></a>
</p>

<p align="center">
  <b>English</b> · <a href="README.ko.md">한국어</a>
</p>

---

Recosori (레코소리, "record" + 소리, "sound") is a small, fast desktop app for meetings, interviews and lectures. It shows the transcript as people speak, tells speakers apart, keeps the original audio, and turns the transcript into a structured summary on request. It is written in Rust with a [Slint](https://slint.dev) UI.

The app does not bundle any AI model. Speech-to-text runs on [Soniox](https://soniox.com), and summaries use the [Claude Code](https://claude.com/claude-code) CLI already signed in on your Mac, so they run on your Claude subscription.

## Features

- **Live transcription**: words appear while you speak. Korean and English, including mixed speech, are recognized together.
- **Speaker separation**: paragraphs are labeled Speaker 1, Speaker 2, … A timeline shows each speaker's share of the conversation and when they spoke. Renaming a speaker updates the whole transcript.
- **Original audio, with playback**: every recording is saved as `audio.wav` next to its transcript. Click a paragraph's timestamp to play from that point, or click and drag on the speaker timeline to seek.
- **AI summary**: a one-line summary, key points, decisions, action items, and **questions that never got an answer**, each with who asked it and when.
- **Import audio files**: m4a, mp3, wav, mp4, aac, flac, ogg, webm, aiff and amr files are transcribed with speaker separation.
- **Built for long sessions**: the transcript is written to disk as it is confirmed, dropped connections reconnect on their own, and a crash keeps everything recorded so far, including the audio.
- **Pause and resume**: paused time is left out of both the transcript and the audio.
- **Microphone selection**: choose any input device in Settings. If it is unplugged, Recosori falls back to the system default and tells you.
- **Keyboard friendly**: menus, shortcuts and full Tab navigation, including inside dialogs.

## Requirements

- macOS 11 or later
- A [Soniox](https://console.soniox.com) API key for transcription
- For summaries (optional): [Claude Code](https://claude.com/claude-code), installed and signed in with `claude auth login`
- To build: Rust 1.85 or later (edition 2024)

## Getting started

```sh
git clone https://github.com/drawhale/recosori.git
cd recosori
./scripts/bundle.sh        # release build → dist/Recosori.app
open dist/Recosori.app
```

On first launch:

1. Open **Settings** (⌘,) and paste your Soniox API key. Choose a microphone if you don't want the system default.
2. Check the Claude section of Settings. If it says Claude is not connected, press **Claude 로그인** to sign in from Terminal.
3. Press the record button, or ⌘N. macOS asks for microphone access the first time.

> The bundle is signed ad hoc, so macOS asks for microphone permission again after each rebuild.

To run without bundling, use `cargo run --release`. In that case the microphone permission belongs to your terminal app.

## Keyboard shortcuts

| Action | Shortcut |
|---|---|
| New recording | ⌘N |
| Finish recording | ⌘S |
| Pause / resume | ⇧⌘P |
| Import audio file | ⌘O |
| Settings | ⌘, |
| Copy transcript | ⇧⌘C |
| AI summary | ⌘R |
| Text size larger / smaller / default | ⌘+ / ⌘- / ⌘0 |
| Seek on the timeline (when focused) | ← / → (5 s) |

## Where your data goes

| What | Where |
|---|---|
| Recordings | `~/Library/Application Support/Recosori/records/<id>/`, which holds `meta.json`, `transcript.txt`, `summary.txt` and `audio.wav` |
| Settings, including the Soniox API key in plain text | `~/Library/Application Support/Recosori/config.json` |
| Problem logs | `~/Library/Logs/Recosori/` |

- Microphone audio and imported files are sent to **Soniox** for transcription.
- When you ask for a summary, the transcript is sent to **Claude** through your local `claude` CLI.
- Nothing else leaves your Mac.
- Logs record problems only, together with the few events that led up to each one. Normal activity is not logged.

## Development

```sh
cargo test                  # unit and UI tests (headless)
cargo test -- --ignored     # also uses real devices and services: your Claude account, your speakers (plays silence)
```

A mock Soniox server lets you simulate long recordings without a microphone or an API key:

```sh
cargo run --example mock_soniox -- 2000 50     # paragraphs, paragraphs per second
RECOSORI_STT_URL=ws://127.0.0.1:9123 RECOSORI_FAKE_MIC=1 SONIOX_API_KEY=x cargo run --release
```

Development environment variables:

| Variable | Effect |
|---|---|
| `RECOSORI_STT_URL` | Real-time STT endpoint (for the mock server) |
| `RECOSORI_FAKE_MIC` | Stream a 16 kHz mono 16-bit wav file instead of the microphone. Any value that is not a file path streams silence. |
| `SONIOX_API_KEY` | Used when no key is saved in Settings |
| `RECOSORI_SELFTEST=<secs>` | Start recording on launch and finish after `<secs>` seconds |
| `RECOSORI_SELFTEST_PAUSE=a,b` | During the self-test, pause at `a` seconds and resume at `b` |
| `RECOSORI_SELFTEST_SPEAKER=<name>` | Rename Speaker 1 after the self-test recording |
| `RECOSORI_SELFTEST_SUMMARY=1` | Run an AI summary after the self-test recording |
| `RECOSORI_SELFTEST_IMPORT=<path>` | Import a file on launch |
| `RECOSORI_TRACE_STARTUP=1` | Print the time until the first frame |

### Project layout

```
src/
  main.rs      app state, UI wiring, UI tests
  audio.rs     microphone capture (cpal) → STT stream + audio.wav
  stt.rs       Soniox real-time WebSocket client with reconnects
  import.rs    Soniox file transcription for imported audio
  player.rs    audio.wav playback with resampling to the output device
  doc.rs       speaker statistics and timeline
  summary.rs   summaries through the local Claude Code CLI
  store.rs     records and settings on disk
  log.rs       problem-only local logging
ui/app.slint   the whole UI
scripts/       bundle.sh (builds the .app), icon.sh
docs/decisions.md   every product decision, with reasons and the alternatives considered
```

## Contributing

Issues and pull requests are welcome. Please run `cargo test` before opening a PR. If a change reverses an earlier product decision, add a line to [`docs/decisions.md`](docs/decisions.md).

## License

Recosori is released under the [MIT License](LICENSE).

The UI is built with [Slint](https://slint.dev), which is used under the [Slint Royalty-free Desktop, Mobile, and Web Applications License 2.0](https://github.com/slint-ui/slint/blob/master/LICENSES/LicenseRef-Slint-Royalty-free-2.0.md). The "Made with Slint" badge above is the attribution that license requires. If you distribute your own build, keep that attribution, or follow one of Slint's other licenses.
