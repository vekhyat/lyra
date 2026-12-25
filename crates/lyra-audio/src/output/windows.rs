//! Playback through WASAPI, Windows' audio interface.
//!
//! Normally Windows mixes Lyra with other apps and converts to the rate the device is set to.
//! An exclusive stream has the device to itself, at the song's own rate and unmixed.

use super::{
    FeedSync, Interrupted, PendingGains, RenderState, ResetOnDrop, ReturnedRt, RtState,
    ScheduledGain, TIMEOUT, prefill_frames, render_frames,
};
use crate::devices::{self, Com};
use crate::{
    Controls, EqFilter, Equalizer, Error, GainNormalizer, Output, Result, SingAlongSettings,
    VocalReducer, lock, volume_gain,
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_BUFFER_TOO_LARGE, AUDCLNT_E_DEVICE_IN_USE,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
    AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient, IMMDevice,
    IMMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::Media::KernelStreaming::{
    KSDATAFORMAT_SUBTYPE_PCM, SPEAKER_BACK_LEFT, SPEAKER_BACK_RIGHT, SPEAKER_FRONT_CENTER,
    SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, SPEAKER_LOW_FREQUENCY, SPEAKER_SIDE_LEFT,
    SPEAKER_SIDE_RIGHT, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoTaskMemFree};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForMultipleObjects,
};
use windows::core::{HRESULT, PCWSTR, w};

/// How much audio waits in the device's buffer, in Windows' unit of 100 ns. The thread that fills
/// it also announces song changes, so it gets time to spare. The position counts what was handed
/// over, so lyrics run this much ahead.
const SHARED_BUFFER: i64 = 50 * 10_000;
const EXCLUSIVE_BUFFER: i64 = 20 * 10_000;
/// How often to look whether another output became the default.
const DEFAULT_CHECK: Duration = Duration::from_secs(1);

/// Something to wait for: the device wants audio, or a control changed.
struct Event(HANDLE);

impl Event {
    /// One that resets itself when a wait ends on it.
    fn new() -> Result<Event> {
        // SAFETY: an unnamed event.
        Ok(Event(unsafe { CreateEventW(None, false, false, None) }?))
    }
}

// SAFETY: an event handle may be used from any thread.
unsafe impl Send for Event {}
// SAFETY: as above.
unsafe impl Sync for Event {}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: this value's handle, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Wakes the output loop for a control change.
pub(crate) struct Waker(Arc<Event>);

impl Waker {
    /// Named like the sender that does this for PipeWire.
    pub(crate) fn send(&self, (): ()) -> windows::core::Result<()> {
        // SAFETY: a live event.
        unsafe { SetEvent(self.0.0) }
    }
}

/// Raises this thread above ordinary ones while it plays.
struct Priority(Option<HANDLE>);

impl Priority {
    fn raise() -> Priority {
        let mut task = 0;
        // SAFETY: a static name and an out slot.
        Priority(unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) }.ok())
    }
}

impl Drop for Priority {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            // SAFETY: undoes `raise` on the same thread.
            let _ = unsafe { AvRevertMmThreadCharacteristics(h) };
        }
    }
}

/// How samples lie in the device's buffer. Lyra's are 32-bit integers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Samples {
    /// 32 bits, or 24 bits in the upper part of 32.
    Wide,
    /// 24 bits in 3 bytes.
    Packed,
    Short,
}

impl Samples {
    fn bytes(self) -> usize {
        match self {
            Samples::Wide => 4,
            Samples::Packed => 3,
            Samples::Short => 2,
        }
    }

    /// Writes `samples`, little-endian 32-bit integers, in this layout.
    fn write(self, samples: &[u8], out: &mut [u8]) {
        let n = self.bytes();
        for (s, o) in samples
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.chunks_exact_mut(n))
        {
            // The upper bytes come last.
            o.copy_from_slice(&s[4 - n..]);
        }
    }
}

fn format(rate: u32, channels: u8, samples: Samples, valid: u16) -> Result<WAVEFORMATEXTENSIBLE> {
    let front = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT;
    let middle = SPEAKER_FRONT_CENTER | SPEAKER_LOW_FREQUENCY;
    let side = SPEAKER_SIDE_LEFT | SPEAKER_SIDE_RIGHT;
    // Windows puts back before side, as Lyra's eight channels are ordered.
    let mask = match channels {
        1 => SPEAKER_FRONT_CENTER,
        2 => front,
        6 => front | middle | side,
        8 => front | middle | side | SPEAKER_BACK_LEFT | SPEAKER_BACK_RIGHT,
        _ => {
            return Err(Error::Output(format!(
                "unsupported channel count {channels}"
            )));
        }
    };
    let align = u16::from(channels) * samples.bytes() as u16;
    Ok(WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels.into(),
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * u32::from(align),
            nBlockAlign: align,
            wBitsPerSample: samples.bytes() as u16 * 8,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: valid,
        },
        dwChannelMask: mask,
        SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
    })
}

/// An open device.
struct Stream {
    /// The device's id and name.
    id: String,
    name: String,
    client: IAudioClient,
    render: IAudioRenderClient,
    samples: Samples,
    /// Frames the device's buffer holds.
    buffer: u32,
    /// Frames to ask the decoder for at once: what it has ready when playback starts.
    most: u32,
    /// How long the last frame handed over takes to come out: through the buffer, then through
    /// Windows' mixer and the device.
    drain: Duration,
    exclusive: bool,
    /// Signalled by the device. Each stream has its own, so none hears of another's device.
    wants_audio: Event,
}

/// Whether the device is gone, rather than busy or unable to play the song.
fn is_loss(e: &windows::core::Error) -> bool {
    [
        AUDCLNT_E_DEVICE_INVALIDATED,
        AUDCLNT_E_RESOURCES_INVALIDATED,
        AUDCLNT_E_SERVICE_NOT_RUNNING,
    ]
    .contains(&e.code())
}

impl Stream {
    fn open(all: &IMMDeviceEnumerator, output: &Output, rate: u32, channels: u8) -> Result<Stream> {
        let wants_audio = Event::new()?;
        let device = match &output.target {
            Some(id) => {
                let id: Vec<u16> = id.encode_utf16().chain([0]).collect();
                // SAFETY: a NUL-terminated id.
                unsafe { all.GetDevice(PCWSTR(id.as_ptr())) }?
            }
            None => devices::default_device(all)?,
        };
        let (client, samples) = if output.exclusive {
            exclusive(&device, rate, channels)?
        } else {
            (shared(&device, output, rate, channels)?, Samples::Wide)
        };
        // SAFETY: an initialised client and a live event.
        let (render, buffer, delay) = unsafe {
            client.SetEventHandle(wants_audio.0)?;
            let mut period = 0;
            client.GetDevicePeriod(Some(&mut period), None)?;
            let delay = client.GetStreamLatency()? + period;
            (client.GetService()?, client.GetBufferSize()?, delay)
        };
        Ok(Stream {
            id: devices::id(&device)?,
            name: devices::name(&device).unwrap_or_else(|| "Audio output".into()),
            client,
            render,
            samples,
            buffer,
            most: prefill_frames(rate) as u32,
            // An exclusive stream has two buffers: one plays while the other is filled.
            drain: crate::frames_time(u64::from(buffer) * (1 + u64::from(output.exclusive)), rate)
                + Duration::from_nanos(delay.max(0) as u64 * 100),
            exclusive: output.exclusive,
            wants_audio,
        })
    }

    /// Fails once the device is gone. A device that is gone no longer asks for audio.
    fn check(&self) -> windows::core::Result<()> {
        // SAFETY: a live client.
        unsafe { self.client.GetCurrentPadding() }.map(drop)
    }

    /// Fills the free part of the device's buffer from `rt`, at `gain`. After the song's end that
    /// is silence.
    fn fill(
        &self,
        rt: &mut RtState,
        scratch: &mut Vec<u8>,
        gain: &mut Ramp<'_>,
    ) -> windows::core::Result<()> {
        // SAFETY: a live stream; the buffer is written within its size and released once.
        unsafe {
            let frames = if self.exclusive {
                // These streams swap whole buffers.
                self.buffer
            } else {
                (self.buffer - self.client.GetCurrentPadding()?).min(self.most)
            };
            if frames == 0 {
                return Ok(());
            }
            let out = match self.render.GetBuffer(frames) {
                // A signal left over from before a pause: the buffer is full already.
                Err(e) if self.exclusive && e.code() == AUDCLNT_E_BUFFER_TOO_LARGE => {
                    return Ok(());
                }
                out => out?,
            };
            let count = frames as usize * rt.channels;
            scratch.resize(count * 4, 0);
            rt.fill(scratch);
            gain.apply(scratch, rt.channels);
            let out = std::slice::from_raw_parts_mut(out, count * self.samples.bytes());
            self.samples.write(scratch, out);
            self.render.ReleaseBuffer(frames, 0)
        }
    }
}

fn shared(device: &IMMDevice, output: &Output, rate: u32, channels: u8) -> Result<IAudioClient> {
    let format = format(rate, channels, Samples::Wide, 32)?;
    // SAFETY: a live device; the formats live through the calls.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        if output.strict_rate {
            let mix = client.GetMixFormat()?;
            let device_rate = (*mix).nSamplesPerSec;
            CoTaskMemFree(Some(mix.cast()));
            if device_rate != rate {
                return Err(Error::Output(format!(
                    "the device runs at {device_rate} Hz and the song is {rate} Hz"
                )));
            }
        }
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            SHARED_BUFFER,
            0,
            &format.Format,
            None,
        )?;
        Ok(client)
    }
}

/// The device to itself, in the best format it takes at the song's rate.
fn exclusive(device: &IMMDevice, rate: u32, channels: u8) -> Result<(IAudioClient, Samples)> {
    let formats = [
        (Samples::Wide, 32),
        (Samples::Wide, 24),
        (Samples::Packed, 24),
        (Samples::Short, 16),
    ];
    for (samples, valid) in formats {
        let format = format(rate, channels, samples, valid)?;
        let open = |period: i64| -> windows::core::Result<(IAudioClient, HRESULT)> {
            // SAFETY: a live device; the format lives through the calls.
            unsafe {
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let r = client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    period,
                    period,
                    &format.Format,
                    None,
                );
                Ok((client, r.err().map_or(HRESULT(0), |e| e.code())))
            }
        };
        let mut shortest = 0;
        // SAFETY: a live device and an out slot.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            client.GetDevicePeriod(None, Some(&mut shortest))?;
        }
        let (mut client, mut code) = open(EXCLUSIVE_BUFFER.max(shortest))?;
        if code == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
            // The failed client knows the nearest size the device takes.
            // SAFETY: allowed after this error alone.
            let frames = unsafe { client.GetBufferSize() }?;
            let period = (f64::from(frames) * 1e7 / f64::from(rate)).round() as i64;
            // It has to go before another one opens the device.
            drop(client);
            (client, code) = open(period)?;
        }
        match code {
            AUDCLNT_E_UNSUPPORTED_FORMAT => {}
            AUDCLNT_E_DEVICE_IN_USE => {
                return Err(Error::Output(
                    "another app has the audio device to itself".into(),
                ));
            }
            _ => {
                code.ok()?;
                return Ok((client, samples));
            }
        }
    }
    Err(Error::Output(format!(
        "the device does not take {rate} Hz with {channels} channels in exclusive mode"
    )))
}

/// The volume, applied to samples: Windows has no per-stream volume for exclusive streams.
struct Gain(f32);

impl Gain {
    /// Moves to `volume`'s gain over this buffer, so that a change doesn't click. A gain of
    /// exactly 1 leaves samples untouched.
    fn to(&mut self, volume: f32) -> Ramp<'_> {
        Ramp {
            from: self.0,
            to: volume_gain(volume),
            gain: self,
        }
    }
}

struct Ramp<'a> {
    from: f32,
    to: f32,
    gain: &'a mut Gain,
}

impl Ramp<'_> {
    fn apply(&mut self, samples: &mut [u8], channels: usize) {
        let (from, to) = (f64::from(self.from), f64::from(self.to));
        self.gain.0 = self.to;
        self.from = self.to;
        if from == 1.0 && to == 1.0 {
            return;
        }
        let frames = samples.len() / (channels * 4);
        for (i, frame) in samples.chunks_exact_mut(channels * 4).enumerate() {
            let gain = from + (to - from) * (i + 1) as f64 / frames as f64;
            for s in frame.as_chunks_mut::<4>().0 {
                *s = ((f64::from(i32::from_le_bytes(*s)) * gain) as i32).to_le_bytes();
            }
        }
    }
}

/// The control loop's side of the settings that change while a song plays.
struct Settings {
    norm: (Producer<(bool, f32)>, u64),
    sing: (Producer<SingAlongSettings>, u64),
    eq: (Producer<Option<Equalizer>>, u64),
}

impl Settings {
    /// Hands changed settings to the realtime thread, which takes them up at its next buffer.
    fn sync(&mut self, controls: &Controls) {
        let version = controls.loudness_version.load(Ordering::Acquire);
        if version != self.norm.1 && self.norm.0.push(controls.effective_loudness()).is_ok() {
            self.norm.1 = version;
        }
        let version = controls.sing_along_version.load(Ordering::Acquire);
        if version != self.sing.1 && self.sing.0.push(controls.sing_along()).is_ok() {
            self.sing.1 = version;
        }
        let version = controls.equalizer_version.load(Ordering::Acquire);
        if version != self.eq.1 && self.eq.0.push(controls.equalizer()).is_ok() {
            self.eq.1 = version;
        }
    }
}

impl RtState {
    /// The realtime side of a stream, the way to change its settings, and where its unplayed
    /// audio goes when it is dropped.
    #[allow(clippy::too_many_arguments)]
    fn new(
        rate: u32,
        channels: usize,
        reader: Consumer<i32>,
        gain_sched_rx: Consumer<ScheduledGain>,
        pending_gains: PendingGains,
        mut vocal_reducer: VocalReducer,
        mut eq: EqFilter,
        sync: Arc<FeedSync>,
        controls: &Controls,
    ) -> (RtState, Settings, Rc<Cell<Option<ReturnedRt>>>) {
        let norm_seen = controls.loudness_version.load(Ordering::Acquire);
        let (norm_enabled, norm_gain_db) = controls.effective_loudness();
        let normalizer = GainNormalizer::new(rate, norm_enabled, norm_gain_db);
        let (norm_tx, norm_rx) = RingBuffer::<(bool, f32)>::new(16);

        let sing_seen = controls.sing_along_version.load(Ordering::Acquire);
        vocal_reducer.set(controls.sing_along());
        controls.sing_along_bypassed.store(
            vocal_reducer.is_source_bypassed(channels),
            Ordering::Release,
        );
        let (sing_tx, sing_rx) = RingBuffer::<SingAlongSettings>::new(16);

        let eq_seen = controls.equalizer_version.load(Ordering::Acquire);
        eq.set(controls.equalizer().as_ref());
        let (eq_tx, eq_rx) = RingBuffer::<Option<Equalizer>>::new(16);

        let returned = Rc::new(Cell::new(None));
        let state = RtState {
            reader: Some(reader),
            gain_sched_rx: Some(gain_sched_rx),
            pending_gains,
            returned: returned.clone(),
            channels,
            norm_rx,
            normalizer,
            sing_rx,
            vocal_reducer: Some(vocal_reducer),
            sing_along_bypassed: controls.sing_along_bypassed.clone(),
            eq_rx,
            eq: Some(eq),
            shared: Arc::new(RenderState::new(sync, controls.submitted.clone())),
        };
        let settings = Settings {
            norm: (norm_tx, norm_seen),
            sing: (sing_tx, sing_seen),
            eq: (eq_tx, eq_seen),
        };
        (state, settings, returned)
    }

    /// What the PipeWire callback in `render_stream` does for one buffer; keep them alike. Fills
    /// `dst`, whole frames of interleaved little-endian 32-bit samples, with the next
    /// audio, or with silence while there is none.
    fn fill(&mut self, dst: &mut [u8]) {
        let rt = self;
        let s = &rt.shared;
        let stride = rt.channels * size_of::<i32>();
        let n = dst.len() / stride;
        // Apply any queued live Sound Check, Sing-Along, and EQ updates before writing samples.
        let mut latest_norm = None;
        while let Ok(next_norm) = rt.norm_rx.pop() {
            latest_norm = Some(next_norm);
        }
        if let Some((enabled, gain_db)) = latest_norm {
            rt.normalizer.set(enabled, gain_db);
        }
        if let Some(gain_rx) = rt.gain_sched_rx.as_mut() {
            rt.pending_gains.drain_from(gain_rx);
        }
        let vocal = rt
            .vocal_reducer
            .as_mut()
            .expect("vocal reducer lives until disconnect");
        let mut latest_sing = None;
        while let Ok(next_sing) = rt.sing_rx.pop() {
            latest_sing = Some(next_sing);
        }
        if let Some(next_sing) = latest_sing {
            vocal.set(next_sing);
            rt.sing_along_bypassed
                .store(vocal.is_source_bypassed(rt.channels), Ordering::Relaxed);
        }
        let mut latest_eq = None;
        while let Ok(next_eq) = rt.eq_rx.pop() {
            latest_eq = Some(next_eq);
        }
        let eq = rt.eq.as_mut().expect("equalizer lives until disconnect");
        if let Some(next_eq) = latest_eq {
            eq.set(next_eq.as_ref());
        }
        if s.hold.load(Ordering::Acquire) {
            // Pausing: buffers still queued are dropped when the stream goes inactive, so let
            // those be silence.
            dst.fill(0);
            s.held.fetch_add(1, Ordering::Release);
            return;
        }
        let reader = rt.reader.as_mut().expect("reader lives until disconnect");
        let available = reader.slots() / rt.channels;
        let finished = s.sync.done.load(Ordering::Acquire);
        if available < vocal.frames_needed(eq.frames_needed(n), rt.channels) && !finished {
            // Transient decoder/network stall: output silence without consuming
            // a partial quantum so we do not glitch mid-buffer or abort the track.
            dst.fill(0);
            s.underruns.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let frame_cursor = s.frames.load(Ordering::Relaxed);
        let written_frames = render_frames(
            reader,
            rt.channels,
            frame_cursor,
            finished,
            &mut rt.pending_gains,
            &mut rt.normalizer,
            vocal,
            eq,
            dst,
        );
        rt.sing_along_bypassed
            .store(vocal.is_source_bypassed(rt.channels), Ordering::Relaxed);
        // Complete the last buffer with silence, outside the source frames.
        dst[written_frames * stride..].fill(0);
        s.frames.fetch_add(written_frames as u64, Ordering::Release);
        if s.sync.done.load(Ordering::Acquire)
            && reader.slots() < rt.channels
            && vocal.held_frames() == 0
            && eq.held_frames() == 0
        {
            s.ended.store(true, Ordering::Release);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_stream(
    rate: u32,
    channels: u8,
    output: Output,
    reader: Consumer<i32>,
    gain_sched_rx: Consumer<ScheduledGain>,
    pending_gains: PendingGains,
    vocal_reducer: VocalReducer,
    eq: EqFilter,
    sync: Arc<FeedSync>,
    controls: &Controls,
) -> Result<Option<Interrupted>> {
    let _com = Com::new();
    let changed = Arc::new(Event::new()?);
    *lock(&controls.wake_tx) = Some(Waker(changed.clone()));
    let _wake_guard = ResetOnDrop(&controls.wake_tx);
    let (rt, settings, returned) = RtState::new(
        rate,
        usize::from(channels).max(1),
        reader,
        gain_sched_rx,
        pending_gains,
        vocal_reducer,
        eq,
        sync.clone(),
        controls,
    );
    // Let decoder errors win if playback fails before any audio is produced.
    while !sync.prefill_ready.load(Ordering::Acquire) && !sync.done.load(Ordering::Acquire) {
        if controls.stopped.load(Ordering::Acquire) {
            return Ok(None);
        }
        thread::park_timeout(Duration::from_millis(10));
    }
    if !sync.has_audio.load(Ordering::Acquire) {
        return Ok(None);
    }
    play(
        rate, channels, &output, rt, settings, returned, &changed, controls,
    )
}

#[allow(clippy::too_many_arguments)]
fn play(
    rate: u32,
    channels: u8,
    output: &Output,
    mut rt: RtState,
    mut settings: Settings,
    returned: Rc<Cell<Option<ReturnedRt>>>,
    changed: &Event,
    controls: &Controls,
) -> Result<Option<Interrupted>> {
    let shared = rt.shared.clone();
    let all = devices::enumerator()?;
    let mut stream = Stream::open(&all, output, rate, channels)?;
    let _priority = Priority::raise();
    let mut gain = Gain(volume_gain(controls.volume()));
    let mut scratch = Vec::new();
    let mut playing = false;
    let mut hold_since = Instant::now();
    // Whether the device asked for audio, rather than a control ending the wait.
    let mut asked = false;
    let mut ended = None;
    let mut underruns_seen = 0;
    let mut last_progress = Instant::now();
    let mut last_check = Instant::now();
    while !controls.stopped.load(Ordering::Acquire) {
        settings.sync(controls);
        let paused = controls.paused.load(Ordering::Acquire);
        // Follow the system's choice of output, as other apps do: at once when starting, but not
        // while the last sound before a pause or the song's end is still coming out.
        let starting = !playing && !paused;
        if output.target.is_none()
            && (starting || last_check.elapsed() >= DEFAULT_CHECK)
            && !(playing && paused)
            && ended.is_none()
        {
            last_check = Instant::now();
            if let Ok(id) = devices::default_device(&all).and_then(|d| devices::id(&d))
                && id != stream.id
                // A device that was unplugged pauses the song, below, instead of moving it.
                && stream.check().is_ok()
            {
                // The next song asks the list what this output can play.
                devices::invalidate_cache();
                if let Ok(next) = Stream::open(&all, output, rate, channels) {
                    log::info!("playing on {} now", next.name);
                    // SAFETY: a live client.
                    let _ = unsafe { stream.client.Stop() };
                    stream = next;
                    playing = false;
                    // The song may have been paused or stopped while the device opened.
                    continue;
                }
            }
        }
        let mut step = || -> windows::core::Result<()> {
            if !playing {
                if paused {
                    return stream.check();
                }
                shared.hold.store(false, Ordering::Release);
                // The volume may have changed during the pause; there is no sound to ramp from.
                gain = Gain(volume_gain(controls.volume()));
                stream.fill(&mut rt, &mut scratch, &mut gain.to(controls.volume()))?;
                // SAFETY: a live client.
                unsafe { stream.client.Start() }?;
                playing = true;
                last_progress = Instant::now();
                return Ok(());
            }
            // To pause, follow the queued audio with silence and stop once it is out. Audio left
            // in the buffer would come out at the old volume later, or be lost with the device.
            if shared.hold.swap(paused, Ordering::AcqRel) != paused {
                hold_since = Instant::now();
                last_progress = Instant::now();
                if !paused {
                    gain = Gain(volume_gain(controls.volume()));
                }
            }
            if paused && hold_since.elapsed() >= stream.drain {
                // SAFETY: a live client; stopped, it may drop the silence it still holds.
                unsafe {
                    stream.client.Stop()?;
                    stream.client.Reset()?;
                }
                playing = false;
                return Ok(());
            }
            if asked || !stream.exclusive {
                stream.fill(&mut rt, &mut scratch, &mut gain.to(controls.volume()))
            } else {
                stream.check()
            }
        };
        let lost = match step() {
            Ok(()) => false,
            Err(e) if is_loss(&e) => true,
            Err(e) => return Err(e.into()),
        };
        if shared.report_progress(controls, &mut underruns_seen, rate) {
            last_progress = Instant::now();
        }
        if lost {
            log::warn!("the audio output {} went away", stream.name);
            devices::invalidate_cache();
            drop(rt);
            let rest = returned
                .take()
                .expect("dropping the state returns the audio");
            return Ok(Some((stream.name, rest)));
        }
        if shared.ended.load(Ordering::Acquire) {
            let ended = ended.get_or_insert_with(Instant::now);
            if !paused && ended.elapsed() >= stream.drain {
                break;
            }
        } else if playing && last_progress.elapsed() > TIMEOUT {
            return Err(Error::Output(format!(
                "no progress at {rate} Hz; check device availability and other streams"
            )));
        }
        // The device wakes a playing stream each time it wants audio.
        let events = [stream.wants_audio.0, changed.0];
        // SAFETY: live events.
        let woken =
            unsafe { WaitForMultipleObjects(&events, false, if playing { 100 } else { 250 }) };
        asked = woken == WAIT_OBJECT_0;
    }
    // SAFETY: a live client.
    let _ = unsafe { stream.client.Stop() };
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_keep_their_upper_bits() {
        let sample = 0x1234_5678_i32.to_le_bytes();
        let written = |s: Samples| {
            let mut out = vec![0; s.bytes()];
            s.write(&sample, &mut out);
            out
        };
        assert_eq!(written(Samples::Wide), [0x78, 0x56, 0x34, 0x12]);
        assert_eq!(written(Samples::Packed), [0x56, 0x34, 0x12]);
        assert_eq!(written(Samples::Short), [0x34, 0x12]);
    }

    #[test]
    fn full_volume_leaves_samples_untouched_and_a_change_ramps() {
        let samples: Vec<u8> = [i32::MAX, i32::MIN, 1000, -1000]
            .into_iter()
            .flat_map(i32::to_le_bytes)
            .collect();
        let mut gain = Gain(1.0);
        let mut same = samples.clone();
        gain.to(1.0).apply(&mut same, 2);
        assert_eq!(same, samples);

        let mut quieter = samples.clone();
        gain.to(0.0).apply(&mut quieter, 2);
        let first = i32::from_le_bytes(quieter[..4].try_into().unwrap());
        assert_eq!(first, i32::MAX / 2, "half way after one of two frames");
        assert_eq!(quieter[8..], [0; 8], "silent at the end");
        assert_eq!(gain.0, 0.0);
    }
}
