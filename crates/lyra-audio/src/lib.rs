//! Native stereo playback. Decoding and PipeWire each have their own worker.
//! No Apple account, playback service, or desktop event loop is required.
#![forbid(unsafe_code)]

mod decode;
mod devices;
mod eq;
mod output;
mod volume;

pub use decode::{Block, Decoder, Format, Handoff, PacketSource};
pub use devices::{DeviceKind, OutputDevice, output_devices};
pub use eq::{EQ_BANDS_HZ, EqFilter, Equalizer};
pub use volume::volume_gain;

impl<D: lyra_stream::SampleDecryptor + Send> PacketSource for lyra_stream::stream::AudioStream<D> {
    fn next_packet(
        &mut self,
    ) -> std::result::Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(lyra_stream::stream::AudioStream::next_packet(self)?)
    }

    fn discard_frames(&self) -> u64 {
        lyra_stream::stream::AudioStream::discard_frames(self)
    }
}

impl Decoder {
    /// Decode a decrypted Apple Music stream (ALAC or AAC, by its codec).
    pub fn apple<D: lyra_stream::SampleDecryptor + Send + 'static>(
        stream: lyra_stream::stream::AudioStream<D>,
    ) -> Result<Self> {
        let config = stream.init().codec_config.clone();
        match stream.codec() {
            lyra_stream::stream::Codec::Alac => Decoder::alac(&config, Box::new(stream)),
            lyra_stream::stream::Codec::Aac => Decoder::aac(&config, Box::new(stream)),
        }
    }
}

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("file: {0}")]
    Io(#[from] std::io::Error),
    #[error("decode: {0}")]
    Decode(#[from] symphonia::core::errors::Error),
    #[error("unsupported source: {0}")]
    Source(&'static str),
    #[error("PipeWire: {0}")]
    PipeWire(#[from] pipewire::Error),
    #[error("output: {0}")]
    Output(String),
    #[error("audio worker panicked")]
    Worker,
    /// The [`PacketSource`] failed (network, decryption, container).
    #[error("stream: {0}")]
    Stream(Box<dyn std::error::Error + Send + Sync>),
}

pub type Result<T> = std::result::Result<T, Error>;

fn frames_time(frames: u64, rate: u32) -> std::time::Duration {
    let nanos = u128::from(frames) * 1_000_000_000 / u128::from(rate.max(1));
    std::time::Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

#[derive(Debug, Clone)]
pub struct Output {
    /// PipeWire node name ([`OutputDevice::node_name`]) or object serial.
    /// None follows the default at open.
    pub target: Option<String>,
    /// Request an exclusive link. Implies `strict_rate`. Neither this nor matching
    /// rates proves bit identity.
    pub exclusive: bool,
    /// Disable PipeWire stream resampling and fail if the graph clock rate differs
    /// from the source rate. When false (the default), the stream still requests
    /// the native `node.rate` so capable sinks switch cleanly without resampling,
    /// while fixed-rate devices (e.g. 48 kHz laptop speakers) or shared sinks fall
    /// back to resampling instead of refusing playback.
    pub strict_rate: bool,
    /// Initial volume slider position, 0.0..=1.0 (see [`volume_gain`]).
    /// 1.0, the default, leaves samples untouched.
    pub volume: f32,
    /// Initial equalizer. None, the default, is an exact bypass.
    pub equalizer: Option<Equalizer>,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            target: None,
            exclusive: false,
            strict_rate: false,
            volume: 1.0,
            equalizer: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayerState {
    /// Buffering and connecting; nothing has reached PipeWire yet.
    Starting,
    Playing,
    /// Paused by [`Player::pause`] (also while still starting).
    Paused,
    /// The workers ended without error: the track drained to the device, or
    /// [`Player::stop`] was called.
    Finished,
    Failed(String),
}

const RUNNING: u8 = 0;
const FINISHED: u8 = 1;
const FAILED: u8 = 2;

/// Shared between the handle, the PipeWire thread and the decode thread.
/// Every setter is lock-free except the equalizer, whose short-lived lock is
/// only taken off the audio path when its version changes.
struct Controls {
    paused: AtomicBool,
    stopped: AtomicBool,
    submitted: AtomicU64,
    /// f32 bits of the volume slider.
    volume: AtomicU32,
    equalizer: Mutex<Option<Equalizer>>,
    equalizer_version: AtomicU64,
    outcome: AtomicU8,
    failure: Mutex<Option<String>>,
    /// Audio played at earlier rates (a handoff to another rate restarts `submitted`).
    played_before: Mutex<std::time::Duration>,
    /// The rate `submitted` counts at.
    rate: AtomicU32,
}

impl Controls {
    fn new(output: &Output) -> Self {
        Self {
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            submitted: AtomicU64::new(0),
            volume: AtomicU32::new(volume::slider(output.volume).unwrap_or(1.0).to_bits()),
            equalizer: Mutex::new(output.equalizer),
            equalizer_version: AtomicU64::new(0),
            outcome: AtomicU8::new(RUNNING),
            failure: Mutex::new(None),
            played_before: Mutex::new(std::time::Duration::ZERO),
            rate: AtomicU32::new(0),
        }
    }

    /// Folds the frames played so far into the earlier audio before the output reopens
    /// at `rate`.
    fn next_segment(&self, rate: u32) {
        let mut before = self.played_before.lock().unwrap_or_else(|e| e.into_inner());
        let frames = self.submitted.swap(0, Ordering::AcqRel);
        let old = self.rate.swap(rate, Ordering::AcqRel);
        *before += frames_time(frames, old);
    }

    /// Audio handed to PipeWire so far, across rates.
    fn played(&self) -> std::time::Duration {
        let before = self.played_before.lock().unwrap_or_else(|e| e.into_inner());
        *before
            + frames_time(
                self.submitted.load(Ordering::Acquire),
                self.rate.load(Ordering::Acquire),
            )
    }

    fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    fn equalizer(&self) -> Option<Equalizer> {
        *self.equalizer.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn finish(&self, result: &Result<()>) {
        match result {
            Ok(()) => self.outcome.store(FINISHED, Ordering::Release),
            Err(e) => {
                *self.failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.to_string());
                self.outcome.store(FAILED, Ordering::Release);
            }
        }
    }
}

/// Owns a single track. Dropping the handle cancels playback and joins both workers.
/// Every method may be called from any thread while the track plays.
pub struct Player {
    pub format: Format,
    controls: Arc<Controls>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl Player {
    pub fn open(path: impl AsRef<Path>, output: Output) -> Result<Self> {
        Self::open_decoder(Decoder::open(path)?, output)
    }

    /// Plays an already opened decoder, such as [`Decoder::alac`] over a stream.
    pub fn open_decoder(decoder: Decoder, output: Output) -> Result<Self> {
        Self::open_decoder_with_pause(decoder, output, false)
    }

    /// Applies the initial pause before the audio worker can submit samples.
    pub fn open_decoder_with_pause(decoder: Decoder, output: Output, paused: bool) -> Result<Self> {
        Self::open_notifying(decoder, output, paused, || {})
    }

    /// Like [`Self::open_decoder_with_pause`], notifying the caller when the
    /// output worker finishes naturally or fails. The callback runs off the
    /// realtime thread, after publishing the outcome. It must not join the player.
    pub fn open_notifying(
        decoder: Decoder,
        output: Output,
        paused: bool,
        notify: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        let format = decoder.format();
        let controls = Arc::new(Controls::new(&output));
        controls.paused.store(paused, Ordering::Relaxed);
        controls.rate.store(format.rate, Ordering::Relaxed);
        let state = controls.clone();
        let worker = thread::Builder::new()
            .name("lyra-pipewire".into())
            .spawn(move || {
                let result = output::play(decoder, output, &state);
                state.finish(&result);
                if !state.stopped.load(Ordering::Acquire) {
                    notify();
                }
                result
            })?;
        Ok(Self {
            format,
            controls,
            worker: Some(worker),
        })
    }

    pub fn pause(&self) {
        self.controls.paused.store(true, Ordering::Release);
    }

    pub fn resume(&self) {
        self.controls.paused.store(false, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.controls.paused.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.controls.stopped.store(true, Ordering::Release);
    }

    /// Whether a stop was requested, even if the workers are still exiting.
    pub fn is_stopped(&self) -> bool {
        self.controls.stopped.load(Ordering::Acquire)
    }

    /// Volume slider position, 0.0..=1.0, applied as the PipeWire stream's
    /// channel volumes through [`volume_gain`] within one loop cycle (≤ 20 ms).
    /// Out-of-range values are clamped; NaN and infinities are ignored.
    pub fn set_volume(&self, volume: f32) {
        if let Some(volume) = volume::slider(volume) {
            self.controls
                .volume
                .store(volume.to_bits(), Ordering::Relaxed);
        }
    }

    pub fn volume(&self) -> f32 {
        self.controls.volume()
    }

    /// Takes effect from the next PipeWire buffer. None (or a flat equalizer)
    /// is an exact bypass.
    pub fn set_equalizer(&self, eq: Option<Equalizer>) {
        *self
            .controls
            .equalizer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = eq;
        self.controls
            .equalizer_version
            .fetch_add(1, Ordering::Release);
    }

    /// Source frames handed to PipeWire since open. Updated once per graph
    /// cycle; it leads what is audible by the device latency (a quantum or two).
    /// Frozen while paused. Equals the track's frames once finished.
    pub fn position_frames(&self) -> u64 {
        self.controls.submitted.load(Ordering::Relaxed)
    }

    /// Same as [`Player::position_frames`].
    pub fn submitted_frames(&self) -> u64 {
        self.position_frames()
    }

    /// Audio handed to PipeWire since open, across the rates a [`Handoff`] may switch
    /// between ([`Player::position_frames`] counts at the current rate only). Leads what is
    /// audible by the device latency.
    pub fn position(&self) -> std::time::Duration {
        self.controls.played()
    }

    pub fn state(&self) -> PlayerState {
        // Checked before the outcome: a worker records it before exiting.
        let exited = self.worker.as_ref().is_none_or(|w| w.is_finished());
        match self.controls.outcome.load(Ordering::Acquire) {
            FINISHED => PlayerState::Finished,
            FAILED => PlayerState::Failed(
                self.controls
                    .failure
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .unwrap_or_default(),
            ),
            // A panicking worker never records an outcome.
            _ if exited => PlayerState::Failed(Error::Worker.to_string()),
            _ if self.is_paused() => PlayerState::Paused,
            _ if self.position_frames() > 0 => PlayerState::Playing,
            _ => PlayerState::Starting,
        }
    }

    pub fn wait(mut self) -> Result<u64> {
        self.join()?;
        Ok(self.submitted_frames())
    }

    fn join(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| Error::Worker)??;
        }
        Ok(())
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
        let _ = self.join();
    }
}
