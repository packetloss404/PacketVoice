//! The key combinations that start each mode, and which the user can change.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::RwLock;

use super::{Mode, Modifier};

/// Non-modifier keys that may be part of a hotkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChordKey {
    /// `'A'..='Z'`
    Letter(char),
    /// `'0'..='9'`
    Digit(char),
    /// F1 to F12.
    Function(u8),
    Space,
}

impl ChordKey {
    fn parse(text: &str) -> Option<ChordKey> {
        let upper = text.to_ascii_uppercase();
        if upper == "SPACE" {
            return Some(ChordKey::Space);
        }
        let mut chars = upper.chars();
        let first = chars.next()?;
        let rest = chars.as_str();
        match first {
            'F' if !rest.is_empty() => rest
                .parse()
                .ok()
                .filter(|n| (1..=12).contains(n))
                .map(ChordKey::Function),
            c if rest.is_empty() && c.is_ascii_uppercase() => Some(ChordKey::Letter(c)),
            c if rest.is_empty() && c.is_ascii_digit() => Some(ChordKey::Digit(c)),
            _ => None,
        }
    }
}

impl fmt::Display for ChordKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChordKey::Letter(c) | ChordKey::Digit(c) => write!(f, "{c}"),
            ChordKey::Function(n) => write!(f, "F{n}"),
            ChordKey::Space => f.write_str("Space"),
        }
    }
}

/// Modifiers, plus optionally one key, that are held to use a mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Chord {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
    pub key: Option<ChordKey>,
}

impl Chord {
    /// Parse text such as `"Ctrl+Shift"` or `"Meta+Alt+P"`.
    pub fn parse(text: &str) -> Result<Chord, String> {
        let mut chord = Chord::default();
        for part in text.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => chord.ctrl = true,
                "shift" => chord.shift = true,
                "alt" | "option" => chord.alt = true,
                "meta" | "cmd" | "win" | "super" => chord.meta = true,
                _ => {
                    let key = ChordKey::parse(part)
                        .ok_or_else(|| format!("'{part}' is not a key that can be used"))?;
                    if chord.key.replace(key).is_some() {
                        return Err("use at most one key besides the modifiers".to_string());
                    }
                }
            }
        }
        Ok(chord)
    }

    fn modifiers(&self) -> [(bool, Modifier); 4] {
        [
            (self.ctrl, Modifier::Ctrl),
            (self.meta, Modifier::Meta),
            (self.alt, Modifier::Alt),
            (self.shift, Modifier::Shift),
        ]
    }

    fn modifier_count(&self) -> u32 {
        self.modifiers().iter().filter(|(on, _)| *on).count() as u32
    }

    /// Reject combinations that ordinary typing or clicking would set off.
    pub fn validate(&self) -> Result<(), String> {
        match self.key {
            None if self.modifier_count() < 2 => {
                Err("choose two or more modifiers, or a modifier and a key".to_string())
            }
            Some(ChordKey::Function(_)) | None => Ok(()),
            Some(_) if self.ctrl || self.alt || self.meta => Ok(()),
            Some(_) => Err("add Ctrl, Alt or Win so typing does not trigger it".to_string()),
        }
    }

    fn is_held(&self, held: &HashSet<Modifier>, key: Option<ChordKey>) -> bool {
        self.modifiers()
            .iter()
            .all(|(on, modifier)| !on || held.contains(modifier))
            && (self.key.is_none() || self.key == key)
    }

    /// Does this chord contain all of `other`, and more?
    pub fn extends(&self, other: &Chord) -> bool {
        self != other
            && self
                .modifiers()
                .iter()
                .zip(other.modifiers())
                .all(|((mine, _), (theirs, _))| *mine || !theirs)
            && (other.key.is_none() || self.key == other.key)
    }

    /// How many keys it takes, a printing key breaking ties.
    fn specificity(&self) -> u32 {
        self.modifier_count() * 2 + u32::from(self.key.is_some()) * 3
    }
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<String> = self
            .modifiers()
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, modifier)| format!("{modifier:?}"))
            .collect();
        parts.extend(self.key.map(|key| key.to_string()));
        f.write_str(&parts.join("+"))
    }
}

/// Every mode, in the order that wins when two chords are equally specific.
const MODES: [(Mode, &str, &str); 5] = [
    (Mode::Plan, "plan", "Meta+Alt+P"),
    (Mode::Greppy, "greppy", "Meta+Alt+Shift"),
    (Mode::Cleanup, "cleanup", "Alt+Shift"),
    (Mode::Transcribe, "transcribe", "Ctrl+Shift"),
    (Mode::History, "history", "Ctrl+Alt"),
];

/// The chord for each mode; `None` switches a mode's hotkey off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bindings {
    chords: [Option<Chord>; 5],
}

impl Default for Bindings {
    fn default() -> Self {
        Self {
            chords: MODES.map(|(_, _, text)| Chord::parse(text).ok()),
        }
    }
}

impl Bindings {
    pub fn get(&self, mode: Mode) -> Option<Chord> {
        MODES
            .iter()
            .position(|(m, _, _)| *m == mode)
            .and_then(|i| self.chords[i])
    }

    /// The mode whose chord is held, preferring the most specific.
    pub fn resolve(&self, held: &HashSet<Modifier>, key: Option<ChordKey>) -> Option<Mode> {
        let mut best: Option<(Mode, u32)> = None;
        for ((mode, _, _), chord) in MODES.iter().zip(&self.chords) {
            let Some(chord) = chord.filter(|chord| chord.is_held(held, key)) else {
                continue;
            };
            if best.is_none_or(|(_, score)| chord.specificity() > score) {
                best = Some((*mode, chord.specificity()));
            }
        }
        best.map(|(mode, _)| mode)
    }

    pub fn uses_key(&self, key: ChordKey) -> bool {
        self.chords
            .iter()
            .flatten()
            .any(|chord| chord.key == Some(key))
    }

    /// Read the saved strings. A missing mode keeps its default, `""` is off,
    /// and anything unusable (from a hand edit) falls back to the default.
    pub fn from_config(saved: Option<&BTreeMap<String, String>>) -> Bindings {
        let mut bindings = Bindings::default();
        for (i, (_, name, _)) in MODES.iter().enumerate() {
            let Some(text) = saved.and_then(|map| map.get(*name)) else {
                continue;
            };
            if text.is_empty() {
                bindings.chords[i] = None;
                continue;
            }
            match Chord::parse(text).and_then(|chord| chord.validate().map(|()| chord)) {
                Ok(chord) => bindings.chords[i] = Some(chord),
                Err(e) => tracing::warn!(mode = name, error = %e, "ignoring saved hotkey"),
            }
        }
        bindings
    }

    /// Like [`from_config`](Self::from_config), but for new choices: anything
    /// unusable is an error, as are two modes sharing a chord.
    pub fn parse(chosen: &BTreeMap<String, String>) -> Result<Bindings, String> {
        if let Some(unknown) = chosen
            .keys()
            .find(|key| !MODES.iter().any(|(_, name, _)| name == key))
        {
            return Err(format!("unknown mode '{unknown}'"));
        }
        let mut bindings = Bindings::default();
        for (i, (_, name, _)) in MODES.iter().enumerate() {
            let Some(text) = chosen.get(*name) else {
                continue;
            };
            bindings.chords[i] = if text.is_empty() {
                None
            } else {
                let chord = Chord::parse(text).map_err(|e| format!("{name}: {e}"))?;
                chord.validate().map_err(|e| format!("{name}: {e}"))?;
                Some(chord)
            };
        }
        for (i, chord) in bindings.chords.iter().enumerate() {
            if chord.is_some() {
                if let Some(j) = bindings.chords[..i].iter().position(|c| c == chord) {
                    return Err(format!(
                        "{} and {} use the same keys",
                        MODES[j].1, MODES[i].1
                    ));
                }
            }
        }
        Ok(bindings)
    }

    /// The form saved to config and shown in Settings.
    pub fn to_map(self) -> BTreeMap<String, String> {
        MODES
            .iter()
            .zip(self.chords)
            .map(|((_, name, _), chord)| {
                let text = chord.map(|c| c.to_string()).unwrap_or_default();
                (name.to_string(), text)
            })
            .collect()
    }
}

/// What the listener is matching against right now.
static CURRENT: RwLock<Option<Bindings>> = RwLock::new(None);

/// Apply new hotkeys; the listener picks them up on the next key event.
pub fn set_current(bindings: Bindings) {
    *CURRENT
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(bindings);
}

pub fn current() -> Bindings {
    CURRENT
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn defaults_round_trip_through_text() {
        let text = Bindings::default().to_map();
        assert_eq!(text["transcribe"], "Ctrl+Shift");
        assert_eq!(text["cleanup"], "Alt+Shift");
        assert_eq!(text["plan"], "Meta+Alt+P");
        assert_eq!(text["greppy"], "Meta+Alt+Shift");
        assert_eq!(text["history"], "Ctrl+Alt");
        assert_eq!(Bindings::parse(&text).unwrap(), Bindings::default());
    }

    #[test]
    fn chords_that_typing_would_trigger_are_refused() {
        for bad in ["Ctrl", "Shift+A", "A", "Space", "Ctrl+Escape", "Ctrl+A+B"] {
            let result = Bindings::parse(&map(&[("transcribe", bad)]));
            assert!(result.is_err(), "{bad} should be refused");
        }
        for good in ["F9", "Ctrl+Space", "Win+Shift+7", "ctrl+f12"] {
            let result = Bindings::parse(&map(&[("transcribe", good)]));
            assert!(result.is_ok(), "{good} should be accepted: {result:?}");
        }
    }

    #[test]
    fn two_modes_cannot_share_a_chord() {
        let error = Bindings::parse(&map(&[("transcribe", "Alt+Shift")])).unwrap_err();
        assert!(error.contains("same keys"), "{error}");
        // Switching one off frees its chord.
        let swapped = map(&[("transcribe", "Alt+Shift"), ("cleanup", "")]);
        assert!(Bindings::parse(&swapped).is_ok());
    }

    #[test]
    fn a_bad_saved_hotkey_keeps_the_default() {
        let saved = map(&[("transcribe", "Shift+A"), ("history", ""), ("plan", "F8")]);
        let bindings = Bindings::from_config(Some(&saved));
        assert_eq!(
            bindings.get(Mode::Transcribe),
            Bindings::default().get(Mode::Transcribe)
        );
        assert_eq!(bindings.get(Mode::History), None);
        assert_eq!(bindings.get(Mode::Plan).unwrap().to_string(), "F8");
    }
}
