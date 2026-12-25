//! Windows' audio outputs.

use crate::{Error, Result, lock};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_Device_EnumeratorName, PKEY_Device_FriendlyName,
};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATE_UNPLUGGED, DigitalAudioDisplayDevice,
    EndpointFormFactor, Headphones, Headset, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, PKEY_AudioEndpoint_FormFactor, eMultimedia, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};

// The same two types as in `devices.rs`.

/// What a sink plays through, for its icon.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DeviceKind {
    #[default]
    Speaker,
    Headphones,
    /// HDMI or DisplayPort: a monitor or TV.
    Display,
    Usb,
    Bluetooth,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputDevice {
    /// Pass this as [`crate::Output::target`].
    pub node_name: String,
    /// Short human-readable name: "Built-in Speaker", "HDMI / DisplayPort 1", a USB or
    /// Bluetooth product name.
    pub description: String,
    /// The session manager's current default sink.
    pub is_default: bool,
    pub kind: DeviceKind,
    /// False when the sound card reports nothing plugged into the sink's port, such as an
    /// HDMI output with no display. A stream sent there never plays.
    pub available: bool,
    /// Number of audio channels advertised by the sink (2 for stereo, 6 for 5.1, 8 for 7.1).
    pub channels: u8,
    /// True when a 5.1 sink labels its surround pair `RL`/`RR` instead of `SL`/`SR`.
    pub surround_rear_51: bool,
}

static CACHE: Mutex<Option<(Instant, Vec<OutputDevice>)>> = Mutex::new(None);

impl From<windows::core::Error> for Error {
    fn from(e: windows::core::Error) -> Error {
        Error::Output(e.message())
    }
}

/// COM on this thread, until dropped.
pub(crate) struct Com(bool);

impl Com {
    pub(crate) fn new() -> Com {
        // SAFETY: paired with CoUninitialize when it succeeds. It fails on a thread that set COM
        // up another way, which works too.
        Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: undoes this value's CoInitializeEx on the same thread.
            unsafe { CoUninitialize() };
        }
    }
}

pub(crate) fn enumerator() -> Result<IMMDeviceEnumerator> {
    // SAFETY: COM is set up on this thread.
    Ok(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?)
}

/// The device's id, which stays the same across restarts.
pub(crate) fn id(device: &IMMDevice) -> Result<String> {
    // SAFETY: a live device; the string is COM's, freed once.
    unsafe {
        let id = device.GetId()?;
        let text = id.to_string();
        CoTaskMemFree(Some(id.0.cast()));
        text.map_err(|_| Error::Output("a device's id is not text".into()))
    }
}

/// The output other apps play through now.
pub(crate) fn default_device(all: &IMMDeviceEnumerator) -> Result<IMMDevice> {
    // SAFETY: a live enumerator.
    Ok(unsafe { all.GetDefaultAudioEndpoint(eRender, eMultimedia) }?)
}

/// Lists the outputs, sorted by name.
pub fn output_devices() -> Result<Vec<OutputDevice>> {
    let _com = Com::new();
    let all = enumerator()?;
    let default = default_device(&all).and_then(|d| id(&d)).ok();
    let mut devices = Vec::new();
    // SAFETY: live COM objects throughout.
    unsafe {
        let states = DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_UNPLUGGED.0);
        let list = all.EnumAudioEndpoints(eRender, states)?;
        for i in 0..list.GetCount()? {
            // A device can go away between two calls.
            let Ok(device) = list.Item(i) else { continue };
            let Ok(node_name) = id(&device) else { continue };
            devices.push(OutputDevice {
                is_default: default.as_ref() == Some(&node_name),
                description: name(&device).unwrap_or_else(|| "Audio output".into()),
                kind: kind(&device),
                available: device.GetState().is_ok_and(|s| s == DEVICE_STATE_ACTIVE),
                channels: channels(&device).unwrap_or(2),
                surround_rear_51: false,
                node_name,
            });
        }
    }
    devices.sort_by_cached_key(|d| d.description.to_lowercase());
    *lock(&CACHE) = Some((Instant::now(), devices.clone()));
    Ok(devices)
}

/// The most recent [`output_devices`] list when younger than `max_age`, else a new one.
pub fn output_devices_cached(max_age: Duration) -> Result<Vec<OutputDevice>> {
    if let Some((at, devices)) = lock(&CACHE).as_ref()
        && at.elapsed() <= max_age
    {
        return Ok(devices.clone());
    }
    output_devices()
}

/// Drops the list after a device went away.
pub(crate) fn invalidate_cache() {
    *lock(&CACHE) = None;
}

fn property(device: &IMMDevice, key: &PROPERTYKEY) -> Option<String> {
    // SAFETY: a live device; the value frees itself.
    let text = unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        store.GetValue(key).ok()?.to_string()
    };
    (!text.is_empty()).then_some(text)
}

/// The name Windows shows, such as "Headphones (USB Audio Device)".
pub(crate) fn name(device: &IMMDevice) -> Option<String> {
    property(device, &PKEY_Device_FriendlyName)
}

fn kind(device: &IMMDevice) -> DeviceKind {
    let bus = property(device, &PKEY_Device_EnumeratorName).unwrap_or_default();
    if bus.starts_with("BTH") {
        return DeviceKind::Bluetooth;
    }
    let form = property(device, &PKEY_AudioEndpoint_FormFactor).and_then(|f| f.parse().ok());
    match form.map(EndpointFormFactor) {
        Some(f) if f == Headphones || f == Headset => DeviceKind::Headphones,
        Some(f) if f == DigitalAudioDisplayDevice => DeviceKind::Display,
        _ if bus == "USB" => DeviceKind::Usb,
        _ => DeviceKind::Speaker,
    }
}

fn channels(device: &IMMDevice) -> Option<u8> {
    // SAFETY: a live device; the format is COM's, freed once.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
        let format = client.GetMixFormat().ok()?;
        let n = (*format).nChannels;
        CoTaskMemFree(Some(format.cast()));
        u8::try_from(n).ok()
    }
}
