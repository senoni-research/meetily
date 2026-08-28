# Senoni memory-only Meetily

A **Senoni Research** desktop build of [Meetily](https://github.com/Zackriya-Solutions/meetily) that keeps **audio transient** and **text retained**.

Live microphone and system audio stay in RAM, stream to a local [WhisperLiveKit](https://github.com/QuentinFuxa/WhisperLiveKit) server, and persist only transcript text plus structured notes. This is **not** Zackriya’s Meetily product, **not** Meetily PRO, and it does not sell or link to their commercial upgrade.

Architecture, privacy model, ASR protocol, and the Python CLI live in **[senoni-research/note-taker](https://github.com/senoni-research/note-taker)**.

**Branch:** `memory-only` · **bundle id:** `com.senoni.meetily` · **version:** `0.1.0` (Senoni memory-only line; based on upstream Meetily 0.4.0)


## What this build does

| | This repo | Upstream Meetily |
|---|---|---|
| Live audio | Discarded after ASR; save-recording is forced off | Checkpoints + `audio.mp4` by default |
| Transcription | WhisperLiveKit over loopback | Embedded Whisper / Parakeet |
| Notes | Local Ollama, evidence ids, deterministic date/decision checks | llama-helper / various providers |
| Product page | Senoni memory-only | Zackriya branding and Meetily PRO |

## Run it

1. Start WhisperLiveKit from the note-taker repo:

```bash
cd ../note-taker   # or clone senoni-research/note-taker
source .venv/bin/activate
WLK_MODEL=medium ./scripts/start_asr.sh
```

2. Start this app:

```bash
cd frontend
pnpm install
pnpm run tauri:dev
```

Optional: `MEETILY_ASR_URL=ws://127.0.0.1:8000 pnpm run tauri:dev`

In Settings choose **WhisperLiveKit (Streaming)** and an Ollama notes model. Grant microphone and system-audio permission.

## Memory-only guarantees (this build)

- `auto_save` is forced **false** on load and save; the UI cannot re-enable audio files
- Live start/stop never opts into checkpoints, even if stored prefs say otherwise
- Tray stop does not write `recording-*.wav`
- Import / retranscribe of audio files is disabled (use [note-taker file transcription](https://github.com/senoni-research/note-taker) for an existing file)
- The mixed-audio → WhisperLiveKit relay and PCM send queues are **bounded**; overflow drops unsent audio and logs a gap

Still honest: the OS can swap RAM or capture a crash dump. Import/encode **source** remains in the tree behind those disabled commands. See [note-taker/docs/PRIVACY_MODEL.md](https://github.com/senoni-research/note-taker/blob/main/docs/PRIVACY_MODEL.md) and [AUDIO_STORAGE_AUDIT.md](https://github.com/senoni-research/note-taker/blob/main/docs/AUDIO_STORAGE_AUDIT.md).

## Provenance

This is a **derived work** of [Zackriya-Solutions/meetily](https://github.com/Zackriya-Solutions/meetily) under the MIT License. Their copyright remains in [LICENSE.md](LICENSE.md).

This GitHub repo is a fork; the default branch is `memory-only`. The `upstream` remote is the original project. We are not affiliated with Zackriya Solutions and do not redistribute Meetily PRO.

## License

MIT. Upstream copyright: Zackriya Solutions (2024). Senoni changes: Senoni Research (2026).
