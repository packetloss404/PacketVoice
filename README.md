# PacketVoice

Voice-to-text for developers: hold a hotkey, speak, and the cleaned-up text is
pasted at your cursor — with local Whisper transcription, AI cleanup/planning,
semantic code search, and a detailed analytics dashboard.

> **Lineage:** originally created as **VibeToText** by Dylan ([dyoburon](https://github.com/dyoburon));
> rewritten (single Tauri v2 app, Rust VADER port, native Windows/macOS builds) and continued
> by Ian Walmsley ([packetloss404](https://github.com/packetloss404)) since 2026. Now named
> **PacketVoice** (formerly VibeToText).
> MIT licensed; full commit history and authorship preserved.

A single cross-platform **Tauri v2** app (Rust backend + webview UI) for
**Windows, macOS, and Linux**. It replaces the four previous implementations
(Python CLI, Windows/WPF, macOS/Swift, Electron viewer); see
[`docs/tauri-migration-plan.md`](docs/tauri-migration-plan.md) for the why and how.

## Modes (push-to-talk)

Hold a modifier chord, speak, release. Each mode post-processes the transcription
differently:

| Hotkey | Mode | What it does |
|---|---|---|
| `Ctrl+Shift` | **Transcribe** | Raw speech → text (optionally with code context) |
| `Alt+Shift` | **Cleanup** | Gemini refines rambling into a clear prompt |
| `Cmd/Meta+Alt+P` | **Plan** | Gemini generates a structured implementation plan |
| `Cmd/Meta+Alt+Shift` | **Greppy** | Semantic code search injected as context |
| `Ctrl+Alt` | **History** | Open the History & Analytics window |

Change or switch off any of these under **Settings → Hotkeys**: two or more
modifiers, a modifier with a letter, digit or Space, or a function key. Keys
still reach the app you are in, so pick a combination it does not use.

Pressing another key or clicking within two seconds of a recording starting
means you wanted a shortcut such as `Ctrl+Shift+T`, so the recording is dropped.
History opens when you let go of its keys, and only if nothing else was pressed.

Press **Esc** while a recording is transcribing to throw it away; nothing is
pasted or saved. Let go of the chord first, because Windows claims combinations
such as `Ctrl+Shift+Esc` for itself.

## Upgrading from VibeToText

- History, models and settings carry over: they stay in `~/.vibetotext`.
- Windows: the `.msi` installer is set up to replace VibeToText. The `.exe`
  installer is not, so uninstall VibeToText first. The old and new apps cannot
  run at the same time.
- If you use the local API, rename its token variable to
  `PACKETVOICE_LOCAL_API_TOKEN`.
- The repository moved to
  [packetloss404/PacketVoice](https://github.com/packetloss404/PacketVoice).

## Features

- **Local transcription** via `whisper-rs` (bundled whisper.cpp), with a
  technical-vocabulary prompt and a hot-reloadable custom dictionary.
- **AI cleanup & planning** via Google Gemini (`gemini-3.6-flash`). Optional —
  falls back to raw text when no API key is set.
- **Semantic code search** via the external [`greppy`](https://crates.io) CLI
  (optional; degrades gracefully when absent).
- **Auto-paste** at the cursor with a clipboard fallback, and a notice on the
  overlay if the paste could not be sent.
- **Floating waveform overlay** while recording, which warns if the microphone
  drops out.
- **Microphone picker** that follows a device when the list reorders, with a
  quick level test.
- **Language choice** (or auto-detect) and an adjustable recording limit.
- **Model manager** to download or delete models, and a searchable history with
  per-entry delete.
- **Analytics dashboard** (D3): streaks, WPM, activity heatmap, vocabulary,
  sentiment (VADER), filler words, and more.
- One shared SQLite history at `~/.vibetotext/history.db`.

## Architecture

```
src-tauri/   Rust backend (audio, whisper, hotkeys, paste, overlay, db, llm, greppy, pipeline)
src/         Webview frontend (D3 analytics dashboard + waveform overlay)
docs/        Migration plan + release guide
```

The Rust core owns all native work; the webview is the UI. State flows over Tauri
`invoke` commands and `emit` events (e.g. `history-updated` refreshes the
dashboard instantly). See the migration plan for the full module map and IPC
contract.

## Build & run

Prerequisites: Rust stable (≥ 1.94), [`cargo-tauri`](https://tauri.app) v2, a
C/C++ toolchain + CMake (for whisper.cpp), and the per-OS native deps listed in
[`docs/release.md`](docs/release.md).

```bash
cd src-tauri
cargo tauri dev      # run in development
cargo tauri build    # produce installers (msi/nsis, dmg, deb/appimage)
```

CPU-only by default. GPU backends are opt-in: `cargo tauri build --features metal|cuda|vulkan`.

## Configuration

- `~/.vibetotext/config.json` — audio device, whisper model, spoken language
  (English by default, or auto-detect), recording limit (60 s by default, 10 s to
  30 min), custom dictionary, codebase path (for greppy), overlay position,
  hotkeys.
- Gemini key resolution: `GEMINI_API_KEY` / `GOOGLE_API_KEY` env →
  `~/.vibetotext/.env` → legacy `config.json`. The Settings UI writes the
  private `.env` file without returning the key to the webview.
- **Models** download on first use, or ahead of time from Settings, to
  `~/.vibetotext/models/ggml-<model>.bin` (nothing is bundled); downloads are
  size- and checksum-verified before use.

The `~/.vibetotext` data directory is kept stable across renames so existing
history and models are not split when the product name changes.

The optional `local-api` feature requires `PACKETVOICE_LOCAL_API_TOKEN` and an
`Authorization: Bearer <token>` header. It remains disabled in normal builds.

## Platform notes

- The recording features added for PacketVoice (microphone handling, cancel,
  language, model manager, paste notice) have so far only been run on Windows.
- **Linux:** X11 / XWayland is the supported path (global hotkeys via `rdev` are
  X11-only); native Wayland is a planned follow-up (swap the hotkey backend to
  `hotkey-listener`).
- **macOS:** grant **Accessibility** (global hotkeys + paste) and **Microphone**
  permissions on first run.

## Releasing

See [`docs/release.md`](docs/release.md) for bundling, code signing/notarization,
and the CI matrix (`.github/workflows/tauri-release.yml`).
