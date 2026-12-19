//! Global push-to-talk hotkey listener.
//!
//! This module owns the chord state machine that turns global keyboard events
//! into [`HotkeyEvent::Start`] / [`HotkeyEvent::Stop`] for the four (well, five)
//! PacketVoice [`Mode`]s. The actual OS event source sits behind the
//! [`HotkeyBackend`] trait so we can swap the X11/macOS [`RdevBackend`] for an
//! evdev-based `hotkey-listener` backend when we add native Wayland (plan §3/§9,
//! risk #1).
//!
//! ## Default chords (most-specific wins; the user can change them, see [`chord`])
//!
//! | Chord                | Mode         |
//! |----------------------|--------------|
//! | `ctrl+shift`         | Transcribe   |
//! | `alt+shift`          | Cleanup      |
//! | `meta+alt+shift`     | Greppy       |
//! | `meta+alt+KeyP`      | Plan         |
//! | `ctrl+alt`           | History      |
//!
//! A hotkey is also the start of many ordinary shortcuts (`Ctrl+Shift+T`). So
//! another key or a mouse click shortly after a recording starts discards it,
//! and History, which acts at once, waits until its chord is let go cleanly.
//!
//! ## Design notes (spike carry-forwards, plan §3)
//!
//! * **(a) Start on modifier-state change, not arbitrary keypress.** A stray
//!   printing key pressed while modifiers are held must not spuriously START a
//!   modifier-only chord. The state machine therefore re-evaluates START only
//!   when a *modifier* goes down, or when a *chord-relevant printing key*
//!   (`KeyP`) goes down — never on an unrelated character key. [`resolve_chord`]
//!   itself stays pure and total.
//! * **(b) Plan(`meta+alt+P`) and Greppy(`meta+alt+shift`) share `meta+alt`.**
//!   Because at most one recording is active at a time and any required-key
//!   release STOPs it, the state machine cannot double-fire when transitioning
//!   between the two: leaving one chord stops it before the other can start.
//! * **(c) 60s auto-cutoff** stops an in-flight recording even if keys stay
//!   held.
//! * **(d) Most-specific chord wins** (greppy beats cleanup/transcribe; plan
//!   out-ranks the 2-mod-only chords) — encoded in [`resolve_chord`]'s scoring.

pub mod chord;
pub mod permissions;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

pub use chord::{Bindings, ChordKey};

/// When set, the rdev backend ignores ALL key events. Auto-paste raises this
/// around its synthetic Ctrl/Cmd+V so the global listener doesn't see its own
/// injected keystrokes as a fresh chord (the self-trigger feedback loop that
/// produced spurious 0-sample recordings right after a paste).
pub static SUPPRESS_HOTKEYS: AtomicBool = AtomicBool::new(false);

/// RAII guard that suppresses hotkey processing for its lifetime. Wrap synthetic
/// input injection in one (see `paste::simulate_paste`). Suppression is released
/// when the guard drops.
pub struct SuppressGuard;

impl SuppressGuard {
    pub fn new() -> Self {
        SUPPRESS_HOTKEYS.store(true, Ordering::SeqCst);
        SuppressGuard
    }
}

impl Drop for SuppressGuard {
    fn drop(&mut self) {
        SUPPRESS_HOTKEYS.store(false, Ordering::SeqCst);
    }
}

/// Push-to-talk modes. `snake_case` over serde so the wire/event form matches
/// the rest of the IPC contract (plan §5) and the legacy mode strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Transcribe,
    Cleanup,
    Plan,
    Greppy,
    History,
}

/// Emitted by the listener as chords begin and end. The pipeline turns a
/// `Start` into "begin recording in this mode" and a `Stop` into "finish &
/// process" (plan §4).
///
/// Externally tagged (serde default) so the inner [`Mode`] — which serializes
/// to a bare string — round-trips cleanly: an internally-tagged representation
/// would reject a newtype variant wrapping a non-map value at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyEvent {
    Start(Mode),
    Stop(Mode),
    /// Esc: throw away the current recording or transcription.
    Cancel,
    /// The hotkey turned out to be part of a shortcut: drop the recording
    /// quietly.
    Discard,
}

/// The non-printing modifiers we track, with left/right variants normalized to a
/// single logical modifier (the OS reports "shift is down" regardless of which
/// physical shift key).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Modifier {
    Ctrl,
    Shift,
    Alt,
    Meta,
}

/// Another key within this long of a recording starting means the hotkey was
/// really the start of a shortcut. Later presses are left alone so a stray key
/// cannot throw away a long dictation.
pub const INTERRUPT_WINDOW: Duration = Duration::from_secs(2);

/// A held chord is force-stopped after this many seconds unless the user picks
/// a different limit.
pub const DEFAULT_MAX_HOLD_SECS: u64 = 60;

static MAX_HOLD_SECS: AtomicU64 = AtomicU64::new(DEFAULT_MAX_HOLD_SECS);

/// Apply the user's recording limit; takes effect immediately.
pub fn set_max_hold_secs(secs: u64) {
    MAX_HOLD_SECS.store(secs, Ordering::SeqCst);
}

/// Abstraction over the OS keyboard-event source. Implemented by
/// [`RdevBackend`] today; a Wayland/evdev backend can be dropped in later
/// without touching [`spawn`] or the pipeline (plan §3/§9, risk #1).
///
/// `run` consumes the backend (it blocks for the process lifetime) and pushes
/// resolved [`HotkeyEvent`]s into `sink`.
pub trait HotkeyBackend {
    fn run(self: Box<Self>, sink: Box<dyn Fn(HotkeyEvent) + Send>);
}

/// The chord currently held, and since when.
struct Active {
    mode: Mode,
    started: Instant,
}

/// The shared chord state machine. Both backends funnel their normalized
/// key-state transitions through here so the START/STOP/auto-cutoff semantics
/// (and the carry-forward fixes) live in exactly one place.
///
/// Backends call [`on_modifier_change`](Self::on_modifier_change) and
/// [`on_key`](Self::on_key) for keys that can be part of a chord,
/// [`on_other_input`](Self::on_other_input) for any other key or a mouse
/// button, and [`tick`](Self::tick) periodically for the auto-cutoff.
#[derive(Default)]
pub struct StateMachine {
    bindings: Bindings,
    held: HashSet<Modifier>,
    key: Option<ChordKey>,
    active: Option<Active>,
    /// Set after a chord was abandoned: nothing starts until all is released.
    blocked: bool,
}

impl StateMachine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Use the user's hotkeys from here on.
    pub fn set_bindings(&mut self, bindings: Bindings) {
        self.bindings = bindings;
    }

    /// A modifier transitioned. `down == true` for press, `false` for release.
    pub fn on_modifier_change(&mut self, m: Modifier, down: bool) -> Vec<HotkeyEvent> {
        if down {
            self.held.insert(m);
        } else {
            self.held.remove(&m);
        }
        self.reevaluate()
    }

    /// A letter, digit, function key or space transitioned. One that completes
    /// no chord counts as other input.
    pub fn on_key(&mut self, key: ChordKey, down: bool) -> Vec<HotkeyEvent> {
        if down {
            if self.bindings.uses_key(key) {
                self.key = Some(key);
            }
            let completes_a_chord = self
                .bindings
                .resolve(&self.held, Some(key))
                .and_then(|mode| self.bindings.get(mode))
                .is_some_and(|chord| chord.key == Some(key));
            if !completes_a_chord {
                return self.on_other_input();
            }
        } else if self.key == Some(key) {
            self.key = None;
        } else {
            return Vec::new();
        }
        self.reevaluate()
    }

    /// Something that is not part of any chord happened while keys may be held.
    pub fn on_other_input(&mut self) -> Vec<HotkeyEvent> {
        match &self.active {
            // History has not acted yet, so it can simply be forgotten.
            Some(a) if a.mode == Mode::History => {
                self.abandon();
                Vec::new()
            }
            Some(a) if a.started.elapsed() < INTERRUPT_WINDOW => {
                self.abandon();
                vec![HotkeyEvent::Discard]
            }
            _ => Vec::new(),
        }
    }

    /// Forget the held chord without emitting anything.
    pub fn abandon(&mut self) {
        self.active = None;
        self.blocked = !(self.held.is_empty() && self.key.is_none());
    }

    /// Reconcile the held keys with what is active.
    ///
    /// Completing a longer chord keeps the same recording under the new mode;
    /// letting go of part of a chord only stops it. Any other change stops the
    /// old mode before starting the new one. History is reported, as a Start,
    /// only once its chord is released.
    fn reevaluate(&mut self) -> Vec<HotkeyEvent> {
        if self.held.is_empty() && self.key.is_none() {
            self.blocked = false;
        }
        let mut next = if self.blocked {
            None
        } else {
            self.bindings.resolve(&self.held, self.key)
        };
        let current = self.active.as_ref().map(|a| a.mode);
        let mut out = Vec::new();
        if current == next {
            return out;
        }

        if let Some(old) = current {
            let old_chord = self.bindings.get(old);
            let new_chord = next.and_then(|mode| self.bindings.get(mode));
            let extends = |a: Option<chord::Chord>, b: Option<chord::Chord>| {
                a.zip(b).is_some_and(|(a, b)| a.extends(&b))
            };
            if old == Mode::History {
                if next.is_none() {
                    out.push(HotkeyEvent::Start(Mode::History));
                }
            } else if extends(new_chord, old_chord) && next != Some(Mode::History) {
                if let (Some(active), Some(mode)) = (self.active.as_mut(), next) {
                    active.mode = mode;
                }
                return out;
            } else {
                out.push(HotkeyEvent::Stop(old));
                if extends(old_chord, new_chord) {
                    next = None;
                    self.blocked = true;
                }
            }
        }

        self.active = next.map(|mode| Active {
            mode,
            started: Instant::now(),
        });
        if let Some(mode) = next.filter(|mode| *mode != Mode::History) {
            out.push(HotkeyEvent::Start(mode));
        }
        out
    }

    /// Enforce the auto-cutoff. Returns a STOP if the active chord has been
    /// held past the configured limit; a fresh START then needs the keys to be
    /// released first.
    pub fn tick(&mut self) -> Option<HotkeyEvent> {
        let limit = Duration::from_secs(MAX_HOLD_SECS.load(Ordering::SeqCst));
        let mode = self
            .active
            .as_ref()
            .filter(|a| a.started.elapsed() >= limit)?
            .mode;
        self.abandon();
        (mode != Mode::History).then_some(HotkeyEvent::Stop(mode))
    }

    /// Test/integration hook: which mode's chord is active.
    #[allow(dead_code)]
    pub fn active_mode(&self) -> Option<Mode> {
        self.active.as_ref().map(|a| a.mode)
    }
}

/// The `rdev`-backed listener (X11 on Linux, low-level hook on Windows, AX on
/// macOS). `rdev` is X11-only on Linux and silently no-ops on macOS without
/// Accessibility permission — see [`permissions`] and plan §3/§9.
///
/// The `rdev` event-source wiring is compiled only when the `rdev` dependency is
/// present (added to `Cargo.toml` by the wiring builder). The trait, state
/// machine, and pure resolver above compile and test without it.
pub struct RdevBackend {
    _private: (),
}

impl Default for RdevBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl RdevBackend {
    pub fn new() -> Self {
        Self { _private: () }
    }
}

#[cfg(feature = "rdev-backend")]
mod rdev_impl {
    use super::*;
    use rdev::{listen, Event, EventType, Key};
    use std::sync::mpsc;

    /// Map a raw rdev `Key` to a logical [`Modifier`], normalizing L/R variants.
    fn modifier_of(key: Key) -> Option<Modifier> {
        match key {
            Key::ControlLeft | Key::ControlRight => Some(Modifier::Ctrl),
            Key::ShiftLeft | Key::ShiftRight => Some(Modifier::Shift),
            // `Alt` == left-alt, `AltGr` == right-alt; both normalize to Alt so
            // the chord fires from either side of the keyboard.
            Key::Alt | Key::AltGr => Some(Modifier::Alt),
            Key::MetaLeft | Key::MetaRight => Some(Modifier::Meta),
            _ => None,
        }
    }

    /// Map a raw rdev `Key` to a key a chord may use, if it is one.
    fn chord_key_of(key: Key) -> Option<ChordKey> {
        use ChordKey::{Digit, Function, Letter};
        Some(match key {
            Key::KeyA => Letter('A'),
            Key::KeyB => Letter('B'),
            Key::KeyC => Letter('C'),
            Key::KeyD => Letter('D'),
            Key::KeyE => Letter('E'),
            Key::KeyF => Letter('F'),
            Key::KeyG => Letter('G'),
            Key::KeyH => Letter('H'),
            Key::KeyI => Letter('I'),
            Key::KeyJ => Letter('J'),
            Key::KeyK => Letter('K'),
            Key::KeyL => Letter('L'),
            Key::KeyM => Letter('M'),
            Key::KeyN => Letter('N'),
            Key::KeyO => Letter('O'),
            Key::KeyP => Letter('P'),
            Key::KeyQ => Letter('Q'),
            Key::KeyR => Letter('R'),
            Key::KeyS => Letter('S'),
            Key::KeyT => Letter('T'),
            Key::KeyU => Letter('U'),
            Key::KeyV => Letter('V'),
            Key::KeyW => Letter('W'),
            Key::KeyX => Letter('X'),
            Key::KeyY => Letter('Y'),
            Key::KeyZ => Letter('Z'),
            Key::Num0 => Digit('0'),
            Key::Num1 => Digit('1'),
            Key::Num2 => Digit('2'),
            Key::Num3 => Digit('3'),
            Key::Num4 => Digit('4'),
            Key::Num5 => Digit('5'),
            Key::Num6 => Digit('6'),
            Key::Num7 => Digit('7'),
            Key::Num8 => Digit('8'),
            Key::Num9 => Digit('9'),
            Key::F1 => Function(1),
            Key::F2 => Function(2),
            Key::F3 => Function(3),
            Key::F4 => Function(4),
            Key::F5 => Function(5),
            Key::F6 => Function(6),
            Key::F7 => Function(7),
            Key::F8 => Function(8),
            Key::F9 => Function(9),
            Key::F10 => Function(10),
            Key::F11 => Function(11),
            Key::F12 => Function(12),
            Key::Space => ChordKey::Space,
            _ => return None,
        })
    }

    impl HotkeyBackend for RdevBackend {
        fn run(self: Box<Self>, sink: Box<dyn Fn(HotkeyEvent) + Send>) {
            // rdev's listen() blocks forever on its own thread, so we funnel its
            // events into a channel and run the state machine here, polling with
            // a timeout to enforce the auto-cutoff while keys stay held.
            let (tx, rx) = mpsc::channel::<Event>();
            thread::spawn(move || {
                tracing::info!("installing global hotkey hook (rdev listen)");
                if let Err(err) = listen(move |event| {
                    let _ = tx.send(event);
                }) {
                    tracing::error!(
                        ?err,
                        "rdev listen() failed (native Wayland needs X11, or macOS \
                         Accessibility not granted)"
                    );
                }
            });

            let mut sm = StateMachine::new();
            loop {
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(event) => {
                        // Ignore events while suppressed (our own auto-paste
                        // injecting synthetic keys); tick() below still runs.
                        sm.set_bindings(chord::current());
                        let events = if SUPPRESS_HOTKEYS.load(Ordering::SeqCst) {
                            Vec::new()
                        } else {
                            match event.event_type {
                                EventType::KeyPress(Key::Escape) => {
                                    sm.abandon();
                                    vec![HotkeyEvent::Cancel]
                                }
                                EventType::KeyPress(key) => {
                                    if let Some(m) = modifier_of(key) {
                                        sm.on_modifier_change(m, true)
                                    } else if let Some(k) = chord_key_of(key) {
                                        sm.on_key(k, true)
                                    } else {
                                        sm.on_other_input()
                                    }
                                }
                                EventType::KeyRelease(key) => {
                                    if let Some(m) = modifier_of(key) {
                                        sm.on_modifier_change(m, false)
                                    } else if let Some(k) = chord_key_of(key) {
                                        sm.on_key(k, false)
                                    } else {
                                        Vec::new()
                                    }
                                }
                                // Ctrl+Shift+click is a shortcut too.
                                EventType::ButtonPress(_) => sm.on_other_input(),
                                _ => Vec::new(),
                            }
                        };
                        for e in events {
                            sink(e);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }

                if let Some(e) = sm.tick() {
                    sink(e);
                }
            }
        }
    }
}

// Fallback `HotkeyBackend` impl for when the rdev event source is not compiled
// in (e.g. the `rdev` dep / `rdev-backend` feature is absent). It still
// satisfies the trait so `spawn` type-checks; it just parks the thread. The
// wiring builder enables `rdev-backend` once `rdev` is in `Cargo.toml`.
#[cfg(not(feature = "rdev-backend"))]
impl HotkeyBackend for RdevBackend {
    fn run(self: Box<Self>, _sink: Box<dyn Fn(HotkeyEvent) + Send>) {
        tracing::warn!(
            "RdevBackend compiled without the `rdev-backend` feature; global \
             hotkeys are disabled. Enable the feature (and the rdev dependency) \
             to activate push-to-talk."
        );
    }
}

// ---------------------------------------------------------------------------
// keytap backend (preferred; cross-platform, native Wayland, clean Drop)
// ---------------------------------------------------------------------------

/// The `keytap`-backed listener. Cross-platform (mac / Windows / Linux X11 +
/// Wayland), preserves left/right modifier identity, drops the OS handle via
/// `Drop` on the `keytap::Tap`. Supersedes rdev on every axis that matters for
/// this project; see `docs/advanced-improvements-2026-08-19.md` § I.
///
/// The struct is defined unconditionally so the no-feature fallback impl below
/// can name it. The real event-source wiring is gated by `keytap-backend`.
#[allow(dead_code)] // not constructed when `keytap-backend` is disabled
pub struct KeytapBackend {
    _private: (),
}

impl KeytapBackend {
    #[cfg(feature = "keytap-backend")]
    pub fn new() -> Self {
        Self { _private: () }
    }
}

#[cfg(feature = "keytap-backend")]
mod keytap_impl {
    use super::*;
    use keytap::{EventKind, Key, Tap};

    /// Map a keytap [`Key`] to a logical [`Modifier`], normalising L/R.
    fn modifier_of(key: Key) -> Option<Modifier> {
        match key {
            Key::ControlLeft | Key::ControlRight => Some(Modifier::Ctrl),
            Key::ShiftLeft | Key::ShiftRight => Some(Modifier::Shift),
            Key::AltLeft | Key::AltRight => Some(Modifier::Alt),
            Key::MetaLeft | Key::MetaRight => Some(Modifier::Meta),
            _ => None,
        }
    }

    /// Map a keytap [`Key`] to a key a chord may use, if it is one.
    fn chord_key_of(key: Key) -> Option<ChordKey> {
        use ChordKey::{Digit, Function, Letter};
        Some(match key {
            Key::A => Letter('A'),
            Key::B => Letter('B'),
            Key::C => Letter('C'),
            Key::D => Letter('D'),
            Key::E => Letter('E'),
            Key::F => Letter('F'),
            Key::G => Letter('G'),
            Key::H => Letter('H'),
            Key::I => Letter('I'),
            Key::J => Letter('J'),
            Key::K => Letter('K'),
            Key::L => Letter('L'),
            Key::M => Letter('M'),
            Key::N => Letter('N'),
            Key::O => Letter('O'),
            Key::P => Letter('P'),
            Key::Q => Letter('Q'),
            Key::R => Letter('R'),
            Key::S => Letter('S'),
            Key::T => Letter('T'),
            Key::U => Letter('U'),
            Key::V => Letter('V'),
            Key::W => Letter('W'),
            Key::X => Letter('X'),
            Key::Y => Letter('Y'),
            Key::Z => Letter('Z'),
            Key::Digit0 => Digit('0'),
            Key::Digit1 => Digit('1'),
            Key::Digit2 => Digit('2'),
            Key::Digit3 => Digit('3'),
            Key::Digit4 => Digit('4'),
            Key::Digit5 => Digit('5'),
            Key::Digit6 => Digit('6'),
            Key::Digit7 => Digit('7'),
            Key::Digit8 => Digit('8'),
            Key::Digit9 => Digit('9'),
            Key::F1 => Function(1),
            Key::F2 => Function(2),
            Key::F3 => Function(3),
            Key::F4 => Function(4),
            Key::F5 => Function(5),
            Key::F6 => Function(6),
            Key::F7 => Function(7),
            Key::F8 => Function(8),
            Key::F9 => Function(9),
            Key::F10 => Function(10),
            Key::F11 => Function(11),
            Key::F12 => Function(12),
            Key::Space => ChordKey::Space,
            _ => return None,
        })
    }

    impl HotkeyBackend for KeytapBackend {
        fn run(self: Box<Self>, sink: Box<dyn Fn(HotkeyEvent) + Send>) {
            // keytap's `Tap::iter()` blocks the current thread on each `next()`.
            // We install the tap on a dedicated thread, then drive the state
            // machine here on a separate thread (or inline) and poll the tap
            // via `try_recv`-style logic by wrapping the iterator in a channel.
            // The `Tap` itself is `Send`-able across threads (Drop cleans up).
            let tap = match Tap::new() {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), "keytap: failed to install global tap");
                    return;
                }
            };
            tracing::info!("installed global hotkey tap (keytap)");

            // keytap's `Tap` exposes `iter()` returning a `TapIter` that blocks
            // on `next()`. We don't need the iterator pattern here — we
            // instead install the tap on its own thread and let it run
            // unattended, since `Tap` is itself an RAII listener. We can't
            // observe its events from another thread though, so we fall back
            // to a polling pattern: in keytap 0.4, the public surface is
            // `tap.iter()` which yields `Event { kind, raw }` from the calling
            // thread. Drive the iterator inline; the listener will exit
            // cleanly when this function returns and `tap` is dropped.
            let mut sm = StateMachine::new();
            for event in tap.iter() {
                if SUPPRESS_HOTKEYS.load(Ordering::SeqCst) {
                    // Skip our own auto-paste keystrokes; still tick the
                    // auto-cutoff below.
                    if let Some(e) = sm.tick() {
                        sink(e);
                    }
                    continue;
                }
                let key = match event.kind {
                    EventKind::KeyDown(k) | EventKind::KeyUp(k) => k,
                    _ => continue,
                };
                let down = matches!(event.kind, EventKind::KeyDown(_));
                sm.set_bindings(chord::current());
                let events = if key == Key::Escape && down {
                    sm.abandon();
                    vec![HotkeyEvent::Cancel]
                } else if let Some(m) = modifier_of(key) {
                    sm.on_modifier_change(m, down)
                } else if let Some(k) = chord_key_of(key) {
                    sm.on_key(k, down)
                } else if down {
                    sm.on_other_input()
                } else {
                    Vec::new()
                };
                for e in events {
                    sink(e);
                }
                if let Some(e) = sm.tick() {
                    sink(e);
                }
            }
            // `tap` drops here, joining its OS listener thread.
        }
    }
}

// Fallback: `KeytapBackend` is a no-op when the `keytap-backend` feature
// (and the `keytap` dep) isn't enabled, so the crate still compiles when
// neither backend is selected.
#[cfg(not(feature = "keytap-backend"))]
impl HotkeyBackend for KeytapBackend {
    fn run(self: Box<Self>, _sink: Box<dyn Fn(HotkeyEvent) + Send>) {
        tracing::warn!(
            "KeytapBackend compiled without the `keytap-backend` feature; \
             the keytap global-hotkey path is a no-op."
        );
    }
}

/// Start the global hotkey listener on a dedicated thread, invoking `on_event`
/// for every [`HotkeyEvent`]. Returns immediately; the listener runs for the
/// process lifetime.
///
/// Backend preference: `keytap` > `rdev` > no-op. With the default
/// `rdev-backend` feature, `keytap` is opt-in via the `keytap-backend`
/// feature flag.
///
/// On macOS this first checks [`permissions::ensure_accessibility`]; if not
/// trusted it logs and still spawns the backend (so the OS prompt is shown and
/// the listener begins delivering events once permission is granted).
pub fn spawn(on_event: impl Fn(HotkeyEvent) + Send + 'static) -> bool {
    let permission_ready = permissions::ensure_accessibility();
    if !permission_ready {
        tracing::warn!(
            "Accessibility permission not yet granted; global hotkeys will be \
             inert until the user grants it (macOS)."
        );
    }

    #[cfg(feature = "keytap-backend")]
    let backend: Box<dyn HotkeyBackend + Send> = {
        tracing::info!("using keytap hotkey backend (preferred)");
        Box::new(KeytapBackend::new())
    };
    #[cfg(all(not(feature = "keytap-backend"), feature = "rdev-backend"))]
    let backend: Box<dyn HotkeyBackend + Send> = {
        tracing::info!("using rdev hotkey backend (keytap-backend not enabled)");
        Box::new(RdevBackend::new())
    };
    #[cfg(all(not(feature = "keytap-backend"), not(feature = "rdev-backend")))]
    let backend: Box<dyn HotkeyBackend + Send> = {
        tracing::warn!("no hotkey backend enabled; push-to-talk disabled");
        Box::new(RdevBackend::new()) // parks the thread (RdevBackend no-op impl)
    };

    thread::spawn(move || {
        backend.run(Box::new(on_event));
    });
    permission_ready
}

// `RdevBackend` is `Send`+`Sync` automatically — it only contains a unit field.

#[cfg(test)]
mod tests {
    use super::*;

    const P: ChordKey = ChordKey::Letter('P');
    const T: ChordKey = ChordKey::Letter('T');

    fn mods(list: &[Modifier]) -> HashSet<Modifier> {
        list.iter().copied().collect()
    }

    fn resolve_chord(held: &HashSet<Modifier>, key: Option<ChordKey>) -> Option<Mode> {
        Bindings::default().resolve(held, key)
    }

    fn holding(list: &[Modifier]) -> (StateMachine, Vec<HotkeyEvent>) {
        let mut sm = StateMachine::new();
        let events = list
            .iter()
            .flat_map(|m| sm.on_modifier_change(*m, true))
            .collect();
        (sm, events)
    }

    fn bound(transcribe: &str, cleanup: &str) -> StateMachine {
        let chosen = [("transcribe", transcribe), ("cleanup", cleanup)]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut sm = StateMachine::new();
        sm.set_bindings(Bindings::parse(&chosen).unwrap());
        sm
    }

    // --- resolve_chord: each chord resolves to its mode --------------------

    #[test]
    fn transcribe_ctrl_shift() {
        assert_eq!(
            resolve_chord(&mods(&[Modifier::Ctrl, Modifier::Shift]), None),
            Some(Mode::Transcribe)
        );
    }

    #[test]
    fn cleanup_alt_shift() {
        assert_eq!(
            resolve_chord(&mods(&[Modifier::Alt, Modifier::Shift]), None),
            Some(Mode::Cleanup)
        );
    }

    #[test]
    fn greppy_meta_alt_shift() {
        assert_eq!(
            resolve_chord(
                &mods(&[Modifier::Meta, Modifier::Alt, Modifier::Shift]),
                None
            ),
            Some(Mode::Greppy)
        );
    }

    #[test]
    fn plan_meta_alt_p() {
        assert_eq!(
            resolve_chord(&mods(&[Modifier::Meta, Modifier::Alt]), Some(P)),
            Some(Mode::Plan)
        );
    }

    #[test]
    fn history_ctrl_alt() {
        assert_eq!(
            resolve_chord(&mods(&[Modifier::Ctrl, Modifier::Alt]), None),
            Some(Mode::History)
        );
    }

    // --- most-specific wins ------------------------------------------------

    #[test]
    fn greppy_beats_cleanup_and_transcribe() {
        // meta+alt+shift holds; alt+shift (cleanup) is also satisfied, but the
        // 3-key greppy chord must win.
        let m = mods(&[Modifier::Meta, Modifier::Alt, Modifier::Shift]);
        assert_eq!(resolve_chord(&m, None), Some(Mode::Greppy));
    }

    #[test]
    fn greppy_beats_transcribe_when_ctrl_also_held() {
        // Everything held: ctrl+shift (transcribe), alt+shift (cleanup),
        // ctrl+alt (history) and meta+alt+shift (greppy) all match — greppy (3)
        // is most specific.
        let m = mods(&[
            Modifier::Ctrl,
            Modifier::Meta,
            Modifier::Alt,
            Modifier::Shift,
        ]);
        assert_eq!(resolve_chord(&m, None), Some(Mode::Greppy));
    }

    #[test]
    fn plan_beats_two_mod_chords() {
        // meta+alt+P with shift also down: greppy (3) and plan (3) both match.
        // Tie at score 3 — verify it resolves deterministically to one mode and
        // never panics. (Plan is evaluated first, so it wins the tie.)
        let m = mods(&[Modifier::Meta, Modifier::Alt, Modifier::Shift]);
        let r = resolve_chord(&m, Some(P));
        assert!(matches!(r, Some(Mode::Plan) | Some(Mode::Greppy)));
    }

    #[test]
    fn plan_without_shift_is_plan_not_greppy() {
        let m = mods(&[Modifier::Meta, Modifier::Alt]);
        assert_eq!(resolve_chord(&m, Some(P)), Some(Mode::Plan));
    }

    // --- meta+alt alone resolves nothing (shared prefix) -------------------

    #[test]
    fn meta_alt_alone_is_nothing() {
        assert_eq!(
            resolve_chord(&mods(&[Modifier::Meta, Modifier::Alt]), None),
            None
        );
    }

    #[test]
    fn no_modifiers_is_nothing() {
        assert_eq!(resolve_chord(&mods(&[]), None), None);
        assert_eq!(resolve_chord(&mods(&[]), Some(P)), None);
    }

    #[test]
    fn single_modifier_is_nothing() {
        assert_eq!(resolve_chord(&mods(&[Modifier::Shift]), None), None);
        assert_eq!(resolve_chord(&mods(&[Modifier::Ctrl]), None), None);
        assert_eq!(resolve_chord(&mods(&[Modifier::Meta]), None), None);
    }

    #[test]
    fn p_without_meta_alt_is_nothing() {
        // A stray P with only one of the prefix modifiers must not fire Plan.
        assert_eq!(resolve_chord(&mods(&[Modifier::Meta]), Some(P)), None);
        assert_eq!(resolve_chord(&mods(&[Modifier::Alt]), Some(P)), None);
    }

    // --- state machine: start on modifier change, not stray key (cf a) -----

    #[test]
    fn modifier_only_chord_starts_on_modifier_press() {
        let mut sm = StateMachine::new();
        assert!(sm.on_modifier_change(Modifier::Ctrl, true).is_empty());
        let ev = sm.on_modifier_change(Modifier::Shift, true);
        assert_eq!(ev, vec![HotkeyEvent::Start(Mode::Transcribe)]);
        assert_eq!(sm.active_mode(), Some(Mode::Transcribe));
    }

    #[test]
    fn a_shortcut_discards_the_recording_it_started() {
        let (mut sm, events) = holding(&[Modifier::Ctrl, Modifier::Shift]);
        assert_eq!(events, vec![HotkeyEvent::Start(Mode::Transcribe)]);

        // Ctrl+Shift+T.
        assert_eq!(sm.on_key(T, true), vec![HotkeyEvent::Discard]);
        assert!(sm.on_key(T, false).is_empty());
        // Still holding: nothing restarts, even when a modifier is re-pressed.
        assert!(sm.on_modifier_change(Modifier::Shift, false).is_empty());
        assert!(sm.on_modifier_change(Modifier::Shift, true).is_empty());

        // Once everything is up, the hotkey works again.
        sm.on_modifier_change(Modifier::Shift, false);
        sm.on_modifier_change(Modifier::Ctrl, false);
        sm.on_modifier_change(Modifier::Ctrl, true);
        assert_eq!(
            sm.on_modifier_change(Modifier::Shift, true),
            vec![HotkeyEvent::Start(Mode::Transcribe)]
        );
    }

    #[test]
    fn keys_after_the_window_leave_a_long_dictation_alone() {
        let (mut sm, _) = holding(&[Modifier::Ctrl, Modifier::Shift]);
        let active = sm.active.as_mut().unwrap();
        active.started = Instant::now()
            .checked_sub(INTERRUPT_WINDOW + Duration::from_secs(1))
            .unwrap();
        assert!(sm.on_key(T, true).is_empty());
        assert!(sm.on_other_input().is_empty());
        assert_eq!(sm.active_mode(), Some(Mode::Transcribe));
    }

    #[test]
    fn history_waits_for_a_clean_release() {
        let (mut sm, events) = holding(&[Modifier::Ctrl, Modifier::Alt]);
        assert!(events.is_empty(), "not on press: {events:?}");
        assert_eq!(
            sm.on_modifier_change(Modifier::Alt, false),
            vec![HotkeyEvent::Start(Mode::History)]
        );
        assert!(sm.on_modifier_change(Modifier::Ctrl, false).is_empty());

        // Ctrl+Alt+Space belongs to another program.
        let (mut sm, _) = holding(&[Modifier::Ctrl, Modifier::Alt]);
        assert!(sm.on_key(ChordKey::Space, true).is_empty());
        assert!(sm.on_key(ChordKey::Space, false).is_empty());
        assert!(sm.on_modifier_change(Modifier::Alt, false).is_empty());
        assert!(sm.on_modifier_change(Modifier::Ctrl, false).is_empty());
    }

    #[test]
    fn completing_a_longer_chord_keeps_the_recording() {
        let (mut sm, events) = holding(&[Modifier::Alt, Modifier::Shift]);
        assert_eq!(events, vec![HotkeyEvent::Start(Mode::Cleanup)]);
        assert!(sm.on_modifier_change(Modifier::Meta, true).is_empty());
        assert_eq!(sm.active_mode(), Some(Mode::Greppy));
        // Letting go of it stops once, without starting the shorter chord.
        assert_eq!(
            sm.on_modifier_change(Modifier::Meta, false),
            vec![HotkeyEvent::Stop(Mode::Greppy)]
        );
        assert!(sm.on_modifier_change(Modifier::Alt, false).is_empty());
    }

    #[test]
    fn a_chosen_key_chord_starts_and_stops() {
        let mut sm = bound("Ctrl+Space", "F9");
        assert!(sm.on_modifier_change(Modifier::Ctrl, true).is_empty());
        assert_eq!(
            sm.on_key(ChordKey::Space, true),
            vec![HotkeyEvent::Start(Mode::Transcribe)]
        );
        // Auto-repeat changes nothing.
        assert!(sm.on_key(ChordKey::Space, true).is_empty());
        assert_eq!(
            sm.on_key(ChordKey::Space, false),
            vec![HotkeyEvent::Stop(Mode::Transcribe)]
        );
        sm.on_modifier_change(Modifier::Ctrl, false);

        // A function key works on its own.
        assert_eq!(
            sm.on_key(ChordKey::Function(9), true),
            vec![HotkeyEvent::Start(Mode::Cleanup)]
        );
        assert_eq!(
            sm.on_key(ChordKey::Function(9), false),
            vec![HotkeyEvent::Stop(Mode::Cleanup)]
        );
    }

    #[test]
    fn releasing_a_required_modifier_stops() {
        let mut sm = StateMachine::new();
        sm.on_modifier_change(Modifier::Ctrl, true);
        sm.on_modifier_change(Modifier::Shift, true);
        let ev = sm.on_modifier_change(Modifier::Shift, false);
        assert_eq!(ev, vec![HotkeyEvent::Stop(Mode::Transcribe)]);
        assert_eq!(sm.active_mode(), None);
    }

    // --- transition cases: plan <-> greppy over shared meta+alt (cf b) -----

    #[test]
    fn plan_to_greppy_transition_no_double_fire() {
        let mut sm = StateMachine::new();
        // meta+alt+P -> Plan
        sm.on_modifier_change(Modifier::Meta, true);
        sm.on_modifier_change(Modifier::Alt, true);
        let ev = sm.on_key(P, true);
        assert_eq!(ev, vec![HotkeyEvent::Start(Mode::Plan)]);

        // Release P (Plan ends), press Shift (Greppy begins). Each transition is
        // a clean single event; no double START while meta+alt stays held.
        let ev = sm.on_key(P, false);
        assert_eq!(ev, vec![HotkeyEvent::Stop(Mode::Plan)]);
        assert_eq!(sm.active_mode(), None);

        let ev = sm.on_modifier_change(Modifier::Shift, true);
        assert_eq!(ev, vec![HotkeyEvent::Start(Mode::Greppy)]);
        assert_eq!(sm.active_mode(), Some(Mode::Greppy));
    }

    #[test]
    fn greppy_to_plan_simultaneous_transition_stops_then_starts() {
        // Edge case: from greppy (meta+alt+shift) the user presses P *before*
        // releasing shift. Now meta+alt+shift+P all held -> resolve tie favors
        // Plan. The machine must STOP greppy then START plan in one step (single
        // active invariant), never leave both "running".
        let mut sm = StateMachine::new();
        sm.on_modifier_change(Modifier::Meta, true);
        sm.on_modifier_change(Modifier::Alt, true);
        sm.on_modifier_change(Modifier::Shift, true);
        assert_eq!(sm.active_mode(), Some(Mode::Greppy));

        let ev = sm.on_key(P, true);
        assert_eq!(
            ev,
            vec![
                HotkeyEvent::Stop(Mode::Greppy),
                HotkeyEvent::Start(Mode::Plan)
            ]
        );
        assert_eq!(sm.active_mode(), Some(Mode::Plan));
    }

    #[test]
    fn holding_same_chord_does_not_refire() {
        // Adding an irrelevant extra modifier that does not change the resolved
        // mode must not re-fire START. ctrl+shift = transcribe; adding meta
        // keeps transcribe as the most-specific *fully-satisfied* chord? No:
        // meta+ctrl+shift still resolves to transcribe (no chord needs exactly
        // those three), so no new event.
        let mut sm = StateMachine::new();
        sm.on_modifier_change(Modifier::Ctrl, true);
        sm.on_modifier_change(Modifier::Shift, true);
        assert_eq!(sm.active_mode(), Some(Mode::Transcribe));
        let ev = sm.on_modifier_change(Modifier::Meta, true);
        assert!(ev.is_empty(), "no refire when resolved mode is unchanged");
        assert_eq!(sm.active_mode(), Some(Mode::Transcribe));
    }

    // --- serde wire form ---------------------------------------------------

    #[test]
    fn mode_serializes_snake_case() {
        assert_eq!(serde_json::to_string(&Mode::Greppy).unwrap(), "\"greppy\"");
        assert_eq!(
            serde_json::to_string(&Mode::Transcribe).unwrap(),
            "\"transcribe\""
        );
    }

    #[test]
    fn hotkey_event_serializes_externally_tagged() {
        let s = serde_json::to_string(&HotkeyEvent::Start(Mode::Plan)).unwrap();
        assert_eq!(s, r#"{"start":"plan"}"#);
        let s = serde_json::to_string(&HotkeyEvent::Stop(Mode::Greppy)).unwrap();
        assert_eq!(s, r#"{"stop":"greppy"}"#);
    }
}
