//! Volume slider mapping.

/// Clamps a slider position to 0.0..=1.0. Non-finite input is None.
pub(crate) fn slider(volume: f32) -> Option<f32> {
    volume.is_finite().then(|| volume.clamp(0.0, 1.0))
}

/// Linear amplitude for a volume slider position in 0.0..=1.0.
///
/// Cubic, like PulseAudio's and pavucontrol's software volume: 0.5 is
/// 0.125 (-18 dB). 1.0 maps to exactly 1.0, which leaves samples untouched.
pub fn volume_gain(volume: f32) -> f32 {
    let v = slider(volume).unwrap_or(1.0);
    v * v * v
}
