# Backlog

## PacketVoice — 2026-12-18
_Open after the rename from VibeToText and the port of PacketBench's recording features._

### Next
- **Verify on real hardware** — microphone test, Esc in the running app, a failed paste, a model download from Settings, and two recordings in a row both pasting.
- **Verify on macOS and Linux** — the new recording features have only been run on Windows.
- **Verify the installers** — in particular that the new `.msi` replaces an installed VibeToText.
- **Configurable hotkeys** — the chords are fixed and modifier-only, so any `Ctrl+Shift+…` or `Alt+Shift+…` shortcut starts a recording and any `Ctrl+Alt+…` opens History.
- **Missing codebase folder** — if the configured folder is gone, Cleanup and Plan return raw text although neither needs it (`pipeline.rs`, `apply_mode`).

### Later
- **Speed** — builds use only the CPU by default. Measure that first, then try the GPU features.
- **Linux Wayland** — paste and clipboard through `wtype` / `wl-copy` (noted in `paste.rs`; the original VibeToText falls back this way).
- **Intel Mac installer** — see `docs/intel-mac-todo.md`.
- **macOS entitlement** — run `scripts/check-macos-bundle.sh` on a Mac to see whether `disable-library-validation` can be dropped.
- **Retire dictation in PacketBench** — only after PacketVoice has proved itself in daily use, including pasting into PacketBench's terminals.

## Portfolio audit backlog — 2026-07-17
_Findings from a 2026-07-17 code audit, preserved for later._

### Later / deferred
- **[low/S]** docs/tauri-migration-plan.md references app/ path that was relocated to root
  - Fix: Migration is complete (app/ relocated to root per plan step 6; app/ dir absent). Add a 'COMPLETED' banner at top of docs/tauri-migration-plan.md, or leave as historical artifact. Lines 46,62,66,88,152 reference the intentional temp app/ path.
