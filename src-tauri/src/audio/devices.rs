//! Input audio device enumeration (Phase 2).
//!
//! Backs the `list_audio_devices` command (migration plan §5), replacing the old
//! Electron `navigator.mediaDevices.enumerateDevices()`. Uses cpal's default host
//! `input_devices()` iterator — the same 0.17 API exercised in
//! `app/spikes/cpal_spike/src/main.rs`.
//!
//! ## Device-index semantics (risk #5)
//! The returned `index` is the **host enumeration index** (position in
//! `host.input_devices()`), which is what `config.audio_device_index` stores. This is
//! distinct from the web `audio_device_id`; the recorder reconciles the two when it
//! opens a stream. The index is best-effort stable for a given device set but can
//! shift if devices are added/removed — callers should also match on `name`.

use serde::Serialize;

use cpal::traits::{DeviceTrait, HostTrait};

/// A selectable input (capture) device.
#[derive(Debug, Clone, Serialize)]
pub struct AudioDevice {
    /// Host enumeration index (position in `host.input_devices()`); maps to
    /// `config.audio_device_index`.
    pub index: i64,
    /// Stable cpal device identity. Survives reordering, unlike `index`.
    pub id: Option<String>,
    /// Human-readable device name.
    pub name: String,
    /// Whether this is the host's default input device.
    pub is_default: bool,
}

/// Best-effort human-readable device name via cpal 0.17's `description()` API
/// (matches the cpal spike). Falls back to a placeholder if the backend can't
/// report a name.
fn device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string())
}

fn device_id(device: &cpal::Device) -> Option<String> {
    device.id().ok().map(|id| id.to_string())
}

/// Enumerate the default host's input devices.
///
/// Returns an empty vec (never panics) if the host can't enumerate — a headless /
/// device-less box is a valid runtime state, mirroring the spike's graceful path.
pub fn list_input_devices() -> Vec<AudioDevice> {
    let host = cpal::default_host();

    // Identity of the default input device, used to flag the matching entry.
    let default_id = host.default_input_device().and_then(|d| device_id(&d));

    let devices = match host.input_devices() {
        Ok(devices) => devices,
        Err(e) => {
            tracing::warn!("could not enumerate input devices: {e}");
            return Vec::new();
        }
    };

    // On Windows, cpal reports generic short names ("Headset", "Microphone") that
    // are ambiguous when several mics are present. Resolve the full WASAPI endpoint
    // labels ("Headset (PLT Focus)") by index — the WASAPI capture-endpoint order
    // matches cpal's input_devices() order. Empty on non-Windows / failure.
    let full_names = full_endpoint_names();

    devices
        .enumerate()
        .map(|(i, dev)| {
            let cpal_name = device_name(&dev);
            let id = device_id(&dev);
            let is_default = id.is_some() && id == default_id;
            let name = full_names
                .get(i)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or(cpal_name);
            AudioDevice {
                index: i as i64,
                id,
                name,
                is_default,
            }
        })
        .collect()
}

/// The microphone the user picked, as stored in config.
#[derive(Debug, Clone, Default)]
pub struct DeviceChoice {
    pub id: Option<String>,
    pub index: Option<i64>,
    pub name: Option<String>,
}

/// Label saved when the user picks "System default".
pub const SYSTEM_DEFAULT: &str = "System default";

/// Which enumerated device a [`DeviceChoice`] refers to.
///
/// Returns `(Some(index), false)` for a match, `(None, false)` when the user
/// wants the system default, and `(None, true)` when the saved microphone is
/// gone and the default is only a stand-in the user should be told about.
///
/// The stable id wins. The name covers configs written before ids were saved
/// (and ids the OS has reissued); the index is used only when nothing else was
/// recorded, because it silently points at a different device after a replug.
pub(crate) fn choose_device(devices: &[AudioDevice], choice: &DeviceChoice) -> (Option<i64>, bool) {
    let name = choice
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty() && *name != SYSTEM_DEFAULT);
    let id = choice.id.as_deref().filter(|id| !id.is_empty());
    let index = choice.index.filter(|index| *index >= 0);

    if let Some(id) = id {
        if let Some(device) = devices.iter().find(|d| d.id.as_deref() == Some(id)) {
            return (Some(device.index), false);
        }
    }
    if let Some(name) = name {
        let found = devices
            .iter()
            .find(|d| Some(d.index) == index && d.name == name)
            .or_else(|| devices.iter().find(|d| d.name == name));
        return match found {
            Some(device) => (Some(device.index), false),
            None => (None, true),
        };
    }
    match index {
        Some(index) if devices.iter().any(|d| d.index == index) => (Some(index), false),
        Some(_) => (None, true),
        None => (None, id.is_some()),
    }
}

/// Full friendly names of active WASAPI capture endpoints, in
/// `IMMDeviceCollection` order — which matches cpal's `input_devices()` order on
/// the WASAPI host, so the returned vec is index-aligned with the cpal list.
/// Returns an empty vec on any failure (callers fall back to cpal's short name).
#[cfg(windows)]
fn full_endpoint_names() -> Vec<String> {
    use windows::core::PWSTR;
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::{
        eCapture, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
    };

    let mut out = Vec::new();
    // SAFETY: standard WASAPI device-enumeration COM sequence. Every fallible call
    // is checked and degrades to the cpal name; no raw pointer escapes the block.
    unsafe {
        // Ignore the result: a prior STA init on this thread returns RPC_E_CHANGED_MODE
        // but COM is still usable for CoCreateInstance below.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                Ok(e) => e,
                Err(e) => {
                    tracing::debug!("WASAPI enumerator unavailable: {e}");
                    return out;
                }
            };
        let collection = match enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!("EnumAudioEndpoints failed: {e}");
                return out;
            }
        };
        let count = collection.GetCount().unwrap_or(0);
        for i in 0..count {
            let name = (|| -> Option<String> {
                let dev = collection.Item(i).ok()?;
                let store = dev.OpenPropertyStore(STGM_READ).ok()?;
                let pv = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
                let p: PWSTR = pv.Anonymous.Anonymous.Anonymous.pwszVal;
                if p.is_null() {
                    None
                } else {
                    p.to_string().ok()
                }
            })()
            .unwrap_or_default();
            out.push(name);
        }
    }
    out
}

#[cfg(not(windows))]
fn full_endpoint_names() -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(index: i64, id: &str, name: &str) -> AudioDevice {
        AudioDevice {
            index,
            id: Some(id.to_string()),
            name: name.to_string(),
            is_default: false,
        }
    }

    fn choice(id: Option<&str>, index: Option<i64>, name: Option<&str>) -> DeviceChoice {
        DeviceChoice {
            id: id.map(str::to_string),
            index,
            name: name.map(str::to_string),
        }
    }

    #[test]
    fn id_follows_a_reordered_microphone() {
        let devices = [device(0, "b", "Webcam"), device(1, "a", "Headset")];
        let saved = choice(Some("a"), Some(0), Some("Headset"));
        assert_eq!(choose_device(&devices, &saved), (Some(1), false));
    }

    #[test]
    fn identical_names_are_told_apart_by_id() {
        let devices = [device(0, "a", "USB Mic"), device(1, "b", "USB Mic")];
        let saved = choice(Some("b"), Some(0), Some("USB Mic"));
        assert_eq!(choose_device(&devices, &saved), (Some(1), false));
    }

    #[test]
    fn legacy_config_without_a_matching_id_falls_back_to_the_name() {
        let devices = [device(0, "a", "Webcam"), device(1, "b", "Headset")];
        let saved = choice(Some("old-web-id"), Some(0), Some("Headset"));
        assert_eq!(choose_device(&devices, &saved), (Some(1), false));
    }

    #[test]
    fn unplugged_microphone_uses_the_default_and_says_so() {
        let devices = [device(0, "a", "Webcam")];
        let saved = choice(Some("gone"), Some(0), Some("Headset"));
        assert_eq!(choose_device(&devices, &saved), (None, true));
    }

    #[test]
    fn system_default_and_no_choice_are_not_fallbacks() {
        let devices = [device(0, "a", "Webcam")];
        assert_eq!(
            choose_device(&devices, &DeviceChoice::default()),
            (None, false)
        );
        let saved = choice(None, None, Some(SYSTEM_DEFAULT));
        assert_eq!(choose_device(&devices, &saved), (None, false));
    }
}
