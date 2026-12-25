//! Volume slider mapping and the PipeWire Props param that applies it.

#[cfg(unix)]
use crate::{Error, Result};
#[cfg(unix)]
use pipewire::spa;
#[cfg(unix)]
use spa::pod::{Object, Property, PropertyFlags, Value, ValueArray, serialize::PodSerializer};
#[cfg(unix)]
use std::io::Cursor;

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

#[cfg(unix)]
/// A Props param setting every channel volume to `gain`.
pub(crate) fn props_pod(gain: f32, channels: usize) -> Result<Vec<u8>> {
    let value = Value::Object(Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Props,
        id: spa::sys::SPA_PARAM_Props,
        properties: vec![Property {
            key: spa::sys::SPA_PROP_channelVolumes,
            flags: PropertyFlags::empty(),
            value: Value::ValueArray(ValueArray::Float(vec![gain; channels.max(1)])),
        }],
    });
    let (cursor, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &value)
        .map_err(|_| Error::Output("cannot serialize volume".into()))?;
    Ok(cursor.into_inner())
}
