//! What the app knows about an audio output.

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
