// Windows uses the parts of this file that PipeWire has no say in.
#![cfg_attr(windows, allow(dead_code, unused_imports))]

use crate::{
    Controls, Decoder, EqFilter, Equalizer, Error, GainNormalizer, Join, LoudnessMeter, Output,
    Overlap, QueuedTrack, Result, SingAlongSettings, TrackBoundary, VocalReducer,
    automix::{self, plan::MixPlan},
    lock, mixer,
};
#[cfg(unix)]
use crate::{devices, rates, volume};
#[cfg(unix)]
use pipewire as pw;
#[cfg(unix)]
use pw::{
    loop_::Timeout,
    node::Node,
    properties::{PropertiesBox, properties},
    registry::GlobalObject,
    spa,
    stream::{StreamBox, StreamFlags, StreamState},
    types::ObjectType,
};
use rtrb::{Consumer, Producer, RingBuffer};
#[cfg(unix)]
use spa::{
    param::audio::{AudioFormat, AudioInfoRaw},
    pod::{Pod, Value, serialize::PodSerializer},
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    io::Cursor,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
#[path = "output/windows.rs"]
#[allow(unsafe_code)]
mod wasapi;
#[cfg(windows)]
pub(crate) use wasapi::Waker;
#[cfg(windows)]
use wasapi::render_stream;

const TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(unix)]
const NODE_NAME: &str = "lyra.audio";
#[cfg(unix)]
const HOLD_TIMEOUT: Duration = Duration::from_millis(250);
/// Ring buffer capacity in seconds: absorbs FairPlay key opens, fMP4 fragment
/// decryption bursts, and transient CDN jitter while keeping startup instant.
const BUFFER_SECONDS: usize = 4;
const MAX_CHANNELS: usize = 8;

const ERR_NONE: u8 = 0;
#[cfg(unix)]
const ERR_FORMAT: u8 = 1;
#[cfg(unix)]
const ERR_CLOCK: u8 = 2;
#[cfg(unix)]
const ERR_PLANE: u8 = 3;
#[cfg(unix)]
const ERR_UNMAPPED: u8 = 4;

struct ResetOnDrop<'a, T>(&'a std::sync::Mutex<Option<T>>);

impl<T> Drop for ResetOnDrop<'_, T> {
    fn drop(&mut self) {
        *lock(self.0) = None;
    }
}

#[cfg(unix)]
fn write_chunk(data: &mut spa::buffer::Data, stride: usize, chunk_size: u32) {
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = stride as i32;
    *chunk.size_mut() = chunk_size;
}

/// Shared progress flags between the decode producer and PipeWire output thread.
struct FeedSync {
    done: AtomicBool,
    has_audio: AtomicBool,
    prefill_ready: AtomicBool,
    pw_thread: thread::Thread,
}

impl FeedSync {
    fn new(has_carry: bool) -> Arc<Self> {
        Arc::new(Self {
            done: AtomicBool::new(false),
            has_audio: AtomicBool::new(has_carry),
            prefill_ready: AtomicBool::new(false),
            pw_thread: thread::current(),
        })
    }

    fn signal_ready(&self, controls: &Controls) {
        self.prefill_ready.store(true, Ordering::Release);
        controls.wake();
        self.pw_thread.unpark();
    }
}

/// Target ~21 ms per PipeWire quantum at every sample rate so 96/192 kHz streams
/// do not default to 2–5 ms quantums and stutter under UI or OS load.
fn latency_frames(rate: u32) -> u32 {
    match rate {
        96_001.. => 4096,
        48_001.. => 2048,
        _ => 1024,
    }
}

/// Frame-accurate RT Sound Check gain update scheduled by the decode thread at exact
/// crossfade overlap start/end frames or gapless track boundaries.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ScheduledGain {
    at_frame: u64,
    gain_db: f32,
    snap: bool,
}

/// Fixed-capacity stack queue for pending [`ScheduledGain`] events on the RT audio thread
/// (zero heap allocations on PipeWire's real-time data loop).
#[derive(Default)]
struct PendingGains {
    buf: [Option<ScheduledGain>; 16],
    len: usize,
}

impl PendingGains {
    fn drain_from(&mut self, rx: &mut Consumer<ScheduledGain>) {
        while self.len < self.buf.len() {
            let Ok(ev) = rx.pop() else {
                break;
            };
            self.push(ev);
        }
    }

    fn push(&mut self, ev: ScheduledGain) {
        if self.len >= self.buf.len() {
            return;
        }
        // Keep sorted by `at_frame` (usually already monotonic; insertion sort on <=16 items).
        let mut idx = self.len;
        while idx > 0 {
            if let Some(prev) = self.buf[idx - 1]
                && prev.at_frame > ev.at_frame
            {
                self.buf[idx] = Some(prev);
                idx -= 1;
            } else {
                break;
            }
        }
        self.buf[idx] = Some(ev);
        self.len += 1;
    }

    #[inline]
    fn peek(&self) -> Option<ScheduledGain> {
        if self.len == 0 { None } else { self.buf[0] }
    }

    fn pop(&mut self) -> Option<ScheduledGain> {
        if self.len == 0 {
            return None;
        }
        let first = self.buf[0].take();
        for i in 1..self.len {
            self.buf[i - 1] = self.buf[i].take();
        }
        self.len -= 1;
        first
    }
}

/// Rescales a decoded frame count across a mid-track sample-rate switch so `position`
/// (`start + track_frames / rate`) stays continuous when reopening the output.
fn rescale_frames(frames: u64, from_rate: u32, to_rate: u32) -> u64 {
    if from_rate == 0 || from_rate == to_rate {
        return frames;
    }
    let scaled = (u128::from(frames) * u128::from(to_rate) + u128::from(from_rate) / 2)
        / u128::from(from_rate);
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

pub(super) fn play(mut decoder: Decoder, output: Output, controls: &Controls) -> Result<()> {
    // Samples of a new rate or channel layout that arrived with the switch to it (see `Fed::Format`).
    let mut carry = Vec::new();
    let mut first = true;
    let mut track_frames_so_far = 0u64;
    let mut feed_track_id = controls.active_track_id();
    let mut decode_track_gen = 0u64;
    let mut current_start_offset = output.start_offset;
    let mut current_duration = controls.active_duration();
    let mut target = output.clone();
    loop {
        let format = decoder.format();
        let (fed, result) = play_at_format(
            decoder,
            carry,
            first,
            track_frames_so_far,
            feed_track_id.clone(),
            decode_track_gen,
            current_start_offset,
            current_duration,
            target,
            controls,
            format.rate,
            format.channels,
        );
        let fed = fed?;
        if matches!(fed, Fed::End) {
            return result;
        }
        target = still_connected(output.clone());
        match fed {
            Fed::End => return result,
            // A handoff or post-crossfade switch brought another rate or channel count:
            // drain this stream, then open one at the new format.
            Fed::Format {
                decoder: next,
                carry: samples,
                track_frames,
                track_id,
                track_gen,
                start_offset,
                duration,
            } => {
                result?;
                if controls.stopped.load(Ordering::Acquire) {
                    return Ok(());
                }
                let next_format = next.format();
                log::info!(
                    "lyra-audio: reopening the output at {} Hz {} ch (was {} Hz {} ch)",
                    next_format.rate,
                    next_format.channels,
                    format.rate,
                    format.channels
                );
                controls.next_segment(next_format.rate, next_format.channels);
                decoder = next;
                carry = samples;
                track_frames_so_far = rescale_frames(track_frames, format.rate, next_format.rate);
                feed_track_id = track_id;
                decode_track_gen = track_gen;
                current_start_offset = start_offset;
                current_duration = duration;
                first = false;
            }
            // Track A drained cleanly and Track B begins at a different sample rate or channel layout.
            Fed::NextTrackFormat {
                next,
                carry: samples,
                b_offset,
                track_gen,
            } => {
                result?;
                if controls.stopped.load(Ordering::Acquire) {
                    return Ok(());
                }
                let next_format = next.decoder.format();
                log::info!(
                    "lyra-audio: seamless track transition reopening output at {} Hz {} ch (was {} Hz {} ch)",
                    next_format.rate,
                    next_format.channels,
                    format.rate,
                    format.channels
                );
                let next_id = next.track_id.clone();
                let next_duration = next.duration;
                controls.flip_to_next_segment(
                    next.track_id,
                    next_format,
                    next_duration,
                    b_offset,
                    next.loudness_gain_db,
                );
                decoder = next.decoder;
                carry = samples;
                track_frames_so_far =
                    (b_offset.as_secs_f64() * f64::from(next_format.rate)).round() as u64;
                feed_track_id = (!next_id.is_empty()).then_some(next_id);
                decode_track_gen = track_gen;
                current_start_offset = Duration::ZERO;
                current_duration = next_duration;
                first = false;
            }
        }
    }
}

/// How a feed ended.
enum Fed {
    /// The track ended, or playback stopped.
    End,
    /// The active track moved to another rate or channel count (quality handoff or
    /// post-crossfade continuation into Track B's native rate).
    Format {
        decoder: Decoder,
        carry: Vec<i32>,
        track_frames: u64,
        track_id: Option<String>,
        track_gen: u64,
        start_offset: Duration,
        duration: Option<Duration>,
    },
    /// Track A ended without overlap and Track B requires a different sample rate or channel layout.
    NextTrackFormat {
        next: QueuedTrack,
        carry: Vec<i32>,
        b_offset: Duration,
        track_gen: u64,
    },
}

#[cfg(unix)]
fn error_message(code: u8) -> Option<&'static str> {
    match code {
        ERR_FORMAT => Some("unexpected negotiated PCM format"),
        ERR_CLOCK => Some("graph rate differs from the source rate"),
        ERR_PLANE => Some("missing output plane"),
        ERR_UNMAPPED => Some("unmapped output buffer"),
        _ => None,
    }
}

/// Plays `decoder` at `(rate, channels)` until the track ends or a handoff/transition changes format.
#[allow(clippy::too_many_arguments)]
fn play_at_format(
    decoder: Decoder,
    carry: Vec<i32>,
    first: bool,
    track_frames_so_far: u64,
    feed_track_id: Option<String>,
    decode_track_gen: u64,
    current_start_offset: Duration,
    current_duration: Option<Duration>,
    output: Output,
    controls: &Controls,
    rate: u32,
    channels: u8,
) -> (Result<Fed>, Result<()>) {
    let ch = usize::from(channels).max(1);
    // Four seconds of interleaved frames, independent of track duration. Capacity is an
    // exact multiple of `ch`, and both sides transfer whole frames, preserving alignment.
    let (writer, reader) = RingBuffer::<i32>::new(rate as usize * BUFFER_SECONDS * ch);
    let (gain_sched_tx, gain_sched_rx) = RingBuffer::<ScheduledGain>::new(32);
    let sync = FeedSync::new(!carry.is_empty());
    thread::scope(|scope| {
        let feed_sync = sync.clone();
        let worker = match thread::Builder::new()
            .name("lyra-decode".into())
            // Streamed packets decrypt on this thread inside FairPlay's native code.
            .stack_size(lyra_fairplay::FFI_STACK_SIZE)
            .spawn_scoped(scope, move || {
                *lock(&controls.decode_thread) = Some(thread::current());
                let _guard = ResetOnDrop(&controls.decode_thread);
                let result = feed(
                    decoder,
                    writer,
                    gain_sched_tx,
                    controls,
                    carry,
                    first,
                    track_frames_so_far,
                    feed_track_id,
                    decode_track_gen,
                    current_start_offset,
                    current_duration,
                    rate,
                    channels,
                    &feed_sync,
                );
                feed_sync.done.store(true, Ordering::Release);
                feed_sync.signal_ready(controls);
                result
            }) {
            Ok(worker) => worker,
            Err(e) => return (Err(e.into()), Ok(())),
        };
        let result = if controls.stopped.load(Ordering::Acquire) {
            drop(reader);
            drop(gain_sched_rx);
            Ok(())
        } else {
            render(
                rate,
                channels,
                output,
                reader,
                gain_sched_rx,
                sync,
                controls,
            )
        };
        // The consumer is gone. Wake a full-ring producer immediately on skip.
        worker.thread().unpark();
        let fed = worker.join().map_err(|_| Error::Worker).and_then(|r| r);
        (fed, result)
    })
}

/// Two PipeWire quantums (~42 ms), capped at 125 ms: fast startup without underruns.
fn prefill_frames(rate: u32) -> usize {
    (latency_frames(rate) as usize * 2)
        .min(rate as usize / 8)
        .max(1)
}

fn push_counted(
    writer: &mut Producer<i32>,
    samples: &[i32],
    channels: usize,
    controls: &Controls,
    prefill: &mut Prefill<'_>,
    produced_frames: &mut u64,
) -> bool {
    let whole = samples.len() - samples.len() % channels;
    if whole == 0 {
        return true;
    }
    if !push(writer, &samples[..whole], channels, controls, prefill) {
        return false;
    }
    *produced_frames += (whole / channels) as u64;
    true
}

fn flush_deque(
    buf: &mut VecDeque<i32>,
    writer: &mut Producer<i32>,
    channels: usize,
    controls: &Controls,
    prefill: &mut Prefill<'_>,
    produced_frames: &mut u64,
) -> bool {
    if buf.is_empty() {
        return true;
    }
    let slice = buf.make_contiguous();
    let ok = push_counted(writer, slice, channels, controls, prefill, produced_frames);
    buf.clear();
    ok
}

fn flush_prefix(
    buf: &mut VecDeque<i32>,
    samples: usize,
    writer: &mut Producer<i32>,
    channels: usize,
    controls: &Controls,
    prefill: &mut Prefill<'_>,
    produced_frames: &mut u64,
) -> bool {
    let count = samples.min(buf.len());
    let count = count - count % channels;
    if count == 0 {
        return true;
    }
    let slice = buf.make_contiguous();
    if !push_counted(
        writer,
        &slice[..count],
        channels,
        controls,
        prefill,
        produced_frames,
    ) {
        return false;
    }
    buf.drain(..count);
    true
}

#[allow(clippy::too_many_arguments)]
fn feed(
    mut decoder: Decoder,
    mut writer: Producer<i32>,
    mut gain_sched_tx: Producer<ScheduledGain>,
    controls: &Controls,
    carry: Vec<i32>,
    first: bool,
    mut track_frames_so_far: u64,
    mut current_track_id: Option<String>,
    mut decode_track_gen: u64,
    mut current_start_offset: Duration,
    mut current_duration: Option<Duration>,
    rate: u32,
    channels: u8,
    sync: &FeedSync,
) -> Result<Fed> {
    let ch = usize::from(channels).max(1);
    let ring_cap_samples = rate as usize * BUFFER_SECONDS * ch;
    let min_ring_samples = rate as usize * ch;
    let mut any = !first;
    let mut segment_produced = 0u64;
    let mut meter = LoudnessMeter::new(rate, channels);
    let meter_publish_step = (u64::from(rate) * 4 / 10).max(1);
    let mut next_meter_publish = meter_publish_step;
    let eq_lookahead = match controls.equalizer() {
        Some(eq) if !eq.is_flat() => EqFilter::lookahead_frames(rate),
        _ => 0,
    };
    let mut prefill = Prefill {
        left: prefill_frames(rate)
            + eq_lookahead
            + VocalReducer::lookahead_frames(rate, ch, controls.sing_along()),
        sent_any: !carry.is_empty(),
        sync,
    };
    if !carry.is_empty() {
        meter.add_frames(&carry);
    }
    if !push_counted(
        &mut writer,
        &carry,
        ch,
        controls,
        &mut prefill,
        &mut segment_produced,
    ) {
        return Ok(Fed::End);
    }
    track_frames_so_far += (carry.len() / ch) as u64;

    let mut tail_a: VecDeque<i32> = VecDeque::new();

    loop {
        // Set where the song is left early for a planned blend.
        let mut planned: Option<(QueuedTrack, MixPlan)> = None;
        while let Some(block) = decoder.next_pcm()? {
            any = true;
            if block.rate != rate || block.channels != channels {
                if let Some(lufs) = meter.integrated_lufs() {
                    controls.update_measurement(
                        decode_track_gen,
                        lufs,
                        meter.peak(),
                        meter.measured_secs(),
                    );
                }
                if !flush_deque(
                    &mut tail_a,
                    &mut writer,
                    ch,
                    controls,
                    &mut prefill,
                    &mut segment_produced,
                ) {
                    return Ok(Fed::End);
                }
                let samples = block.samples.to_vec();
                return Ok(Fed::Format {
                    decoder,
                    carry: samples,
                    track_frames: track_frames_so_far,
                    track_id: current_track_id,
                    track_gen: decode_track_gen,
                    start_offset: current_start_offset,
                    duration: current_duration,
                });
            }

            meter.add_frames(block.samples);
            if meter.measured_frames() >= next_meter_publish {
                next_meter_publish = meter.measured_frames() + meter_publish_step;
                if let Some(lufs) = meter.integrated_lufs() {
                    controls.update_measurement(
                        decode_track_gen,
                        lufs,
                        meter.peak(),
                        meter.measured_secs(),
                    );
                }
            }

            let block_frames = (block.samples.len() / ch) as u64;
            track_frames_so_far += block_frames;

            let start = current_start_offset.as_secs_f64();
            let position = start + track_frames_so_far as f64 / f64::from(rate);
            let join = controls
                .peek_join(rate, channels, position)
                .unwrap_or(Join::Gapless);
            let lookahead_frames = match &join {
                Join::Gapless => 0,
                Join::Tail(frames) => *frames,
                Join::Planned(plan) | Join::Apart(plan) => mixer::planned_tail_frames(plan, rate),
            };
            if let Join::Planned(plan) | Join::Apart(plan) = &join {
                let stop = ((plan.last().from - start) * f64::from(rate)).round() as i64;
                let past = track_frames_so_far as i64 - stop;
                if past >= 0 {
                    let keep = block.samples.len() - (past as usize * ch).min(block.samples.len());
                    let whole =
                        past as u64 <= block_frames && tail_a.len() + keep >= lookahead_frames * ch;
                    if whole && let Some(next) = controls.take_planned(plan) {
                        tail_a.extend(&block.samples[..keep]);
                        track_frames_so_far -= past as u64;
                        planned = Some((next, plan.clone()));
                        break;
                    }
                    controls.drop_plan();
                }
            }
            if lookahead_frames == 0 {
                // Fast path (Gapless or no queued track): zero lookahead delay, push straight to ring.
                if !tail_a.is_empty()
                    && !flush_deque(
                        &mut tail_a,
                        &mut writer,
                        ch,
                        controls,
                        &mut prefill,
                        &mut segment_produced,
                    )
                {
                    return Ok(Fed::End);
                }
                if !push_counted(
                    &mut writer,
                    block.samples,
                    ch,
                    controls,
                    &mut prefill,
                    &mut segment_produced,
                ) {
                    return Ok(Fed::End);
                }
            } else {
                let max_tail_samples = lookahead_frames * ch;
                tail_a.extend(block.samples.iter().copied());
                if tail_a.len() > max_tail_samples {
                    let excess = tail_a.len() - max_tail_samples;
                    if !flush_prefix(
                        &mut tail_a,
                        excess,
                        &mut writer,
                        ch,
                        controls,
                        &mut prefill,
                        &mut segment_produced,
                    ) {
                        return Ok(Fed::End);
                    }
                }
                // Never starve PipeWire's ring buffer while accumulating a lookahead tail.
                let queued_in_ring = ring_cap_samples.saturating_sub(writer.slots());
                if queued_in_ring < min_ring_samples && tail_a.len() >= ch {
                    let need = (min_ring_samples - queued_in_ring).min(tail_a.len());
                    if !flush_prefix(
                        &mut tail_a,
                        need,
                        &mut writer,
                        ch,
                        controls,
                        &mut prefill,
                        &mut segment_produced,
                    ) {
                        return Ok(Fed::End);
                    }
                }
            }
        }

        // Track A reached EOF. Finalize its online EBU R128 measurement before checking Track B.
        if let Some(lufs) = meter.integrated_lufs() {
            controls.update_measurement(
                decode_track_gen,
                lufs,
                meter.peak(),
                meter.measured_secs(),
            );
        }
        controls.record_completed_measurement(
            current_track_id.as_deref(),
            &meter,
            current_start_offset,
            current_duration,
        );

        // Check for a prepared next track.
        let position =
            current_start_offset.as_secs_f64() + track_frames_so_far as f64 / f64::from(rate);
        let join = controls.peek_join(rate, channels, position);
        let (next, plan) = match planned {
            Some((next, plan)) => (Some(next), Some(plan)),
            None => (controls.take_next(), None),
        };
        let Some(mut next) = next else {
            if !flush_deque(
                &mut tail_a,
                &mut writer,
                ch,
                controls,
                &mut prefill,
                &mut segment_produced,
            ) {
                return Ok(Fed::End);
            }
            break;
        };

        if controls.stopped.load(Ordering::Acquire) {
            return Ok(Fed::End);
        }

        let next_fmt = next.decoder.format();
        let next_gen = decode_track_gen + 1;
        let need_overlap = plan.is_some() || join.is_some_and(|join| join != Join::Gapless);

        let same_format = next_fmt.rate == rate && next_fmt.channels == channels;
        if !need_overlap || !same_format {
            // Ended early for a song at another rate: it goes out fading, and the next one
            // comes in at its first sound.
            let mut carry = Vec::new();
            let mut b_offset = Duration::ZERO;
            if let Some(plan) = &plan {
                let tail = tail_a.make_contiguous();
                let from = tail.len() - mixer::planned_tail_frames(plan, rate) * ch;
                automix::render::fade_away(&mut tail[from..], ch);
                match mixer::skip_silence(&mut next.decoder) {
                    Ok((c, off)) => {
                        carry = c;
                        b_offset = off;
                    }
                    Err(e) => {
                        log::warn!(
                            "lyra-audio: next track intro decode failed, finishing current track: {e}"
                        );
                        let _ = flush_deque(
                            &mut tail_a,
                            &mut writer,
                            ch,
                            controls,
                            &mut prefill,
                            &mut segment_produced,
                        );
                        return Ok(Fed::End);
                    }
                }
            }
            if !flush_deque(
                &mut tail_a,
                &mut writer,
                ch,
                controls,
                &mut prefill,
                &mut segment_produced,
            ) {
                return Ok(Fed::End);
            }
            if same_format {
                let next_id = next.track_id.clone();
                let next_duration = next.duration;
                let b_gain_db = next.loudness_gain_db.unwrap_or(0.0);
                let rt_scheduled = gain_sched_tx
                    .push(ScheduledGain {
                        at_frame: segment_produced,
                        gain_db: b_gain_db,
                        snap: false,
                    })
                    .is_ok();
                controls.push_boundary(TrackBoundary {
                    at_frame: segment_produced,
                    b_offset: Duration::ZERO,
                    track_id: next.track_id,
                    format: next_fmt,
                    duration: next_duration,
                    loudness_gain_db: next.loudness_gain_db,
                    overlap_end_frame: 0,
                    rt_gain_scheduled: rt_scheduled,
                });
                decoder = next.decoder;
                track_frames_so_far = 0;
                current_track_id = (!next_id.is_empty()).then_some(next_id);
                decode_track_gen = next_gen;
                current_start_offset = Duration::ZERO;
                current_duration = next_duration;
                meter = LoudnessMeter::new(rate, channels);
                next_meter_publish = meter_publish_step;
                any = true;
                continue;
            }
            return Ok(Fed::NextTrackFormat {
                next,
                carry,
                b_offset,
                track_gen: next_gen,
            });
        }

        // Crossfade or AutoMix transition using buffered Track A tail + Track B head (same rate & channels).
        let (norm_enabled, gain_a_db) = controls.effective_loudness();
        let (ov_gain_a, ov_gain_b) = if norm_enabled {
            (gain_a_db, next.loudness_gain_db.unwrap_or(0.0))
        } else {
            (0.0, 0.0)
        };
        let mut meter_b = LoudnessMeter::new(next_fmt.rate, next_fmt.channels);
        let tail_slice = tail_a.make_contiguous();
        let prepared = match &plan {
            Some(plan) => mixer::prepare_planned(
                tail_slice,
                rate,
                channels,
                &mut next.decoder,
                plan,
                ov_gain_a,
                ov_gain_b,
                Some(&mut meter_b),
            ),
            None => mixer::prepare_transition(
                tail_slice,
                rate,
                channels,
                track_frames_so_far as usize,
                &mut next.decoder,
                next.duration,
                next.mode,
                next.same_album,
                ov_gain_a,
                ov_gain_b,
                Some(&mut meter_b),
            ),
        };
        let prepared = match prepared {
            Ok(p) => p,
            Err(e) => {
                log::warn!(
                    "lyra-audio: next track transition failed, finishing current track: {e}"
                );
                let _ = flush_deque(
                    &mut tail_a,
                    &mut writer,
                    ch,
                    controls,
                    &mut prefill,
                    &mut segment_produced,
                );
                return Ok(Fed::End);
            }
        };
        tail_a.clear();

        if !prepared.a_prefix.is_empty()
            && !push_counted(
                &mut writer,
                &prepared.a_prefix,
                ch,
                controls,
                &mut prefill,
                &mut segment_produced,
            )
        {
            return Ok(Fed::End);
        }

        let overlap_start = segment_produced;
        let overlap_frames = (prepared.overlap.len() / ch) as u64;
        let overlap_end = overlap_start + overlap_frames;
        let flip_frame = overlap_start + prepared.flip_offset_in_overlap as u64;

        // Schedule frame-accurate RT Sound Check gain transitions:
        // - at `overlap_start`, snap to `overlap_ref_db = max(gain_a, gain_b)` matching the <=0 dB PCM compensation
        // - at `overlap_end`, snap to `gain_b` as Track B resumes unattenuated PCM
        let mut rt_scheduled = true;
        if let Some(ref_db) = prepared.overlap_ref_db {
            if (ref_db - ov_gain_a).abs() > 0.01 {
                rt_scheduled &= gain_sched_tx
                    .push(ScheduledGain {
                        at_frame: overlap_start,
                        gain_db: ref_db,
                        snap: true,
                    })
                    .is_ok();
            }
            if (ov_gain_b - ref_db).abs() > 0.01 {
                rt_scheduled &= gain_sched_tx
                    .push(ScheduledGain {
                        at_frame: overlap_end,
                        gain_db: ov_gain_b,
                        snap: true,
                    })
                    .is_ok();
            }
        } else {
            rt_scheduled = gain_sched_tx
                .push(ScheduledGain {
                    at_frame: flip_frame,
                    gain_db: ov_gain_b,
                    snap: false,
                })
                .is_ok();
        }

        if overlap_frames > 0 {
            controls.push_overlap(Overlap {
                start: overlap_start,
                end: overlap_end,
                from_id: current_track_id.clone().unwrap_or_default(),
                to_id: next.track_id.clone(),
                mode: next.mode,
                transition: next_gen,
            });
        }
        controls.push_boundary(TrackBoundary {
            at_frame: flip_frame,
            b_offset: prepared.b_offset_at_flip,
            track_id: next.track_id.clone(),
            format: next_fmt,
            duration: next.duration,
            loudness_gain_db: next.loudness_gain_db,
            overlap_end_frame: overlap_end,
            rt_gain_scheduled: rt_scheduled,
        });

        if !prepared.overlap.is_empty()
            && !push_counted(
                &mut writer,
                &prepared.overlap,
                ch,
                controls,
                &mut prefill,
                &mut segment_produced,
            )
        {
            return Ok(Fed::End);
        }

        let next_id = (!next.track_id.is_empty()).then_some(next.track_id.clone());
        let next_duration = next.duration;
        // Stage Track B's initial predecoded loudness without leaking it into Track A.
        if let Some(lufs) = meter_b.integrated_lufs() {
            controls.update_measurement(next_gen, lufs, meter_b.peak(), meter_b.measured_secs());
        }
        if !prepared.b_remainder.is_empty()
            && !push_counted(
                &mut writer,
                &prepared.b_remainder,
                ch,
                controls,
                &mut prefill,
                &mut segment_produced,
            )
        {
            return Ok(Fed::End);
        }
        decoder = next.decoder;
        track_frames_so_far = prepared.b_frames;
        current_track_id = next_id;
        decode_track_gen = next_gen;
        current_start_offset = Duration::ZERO;
        current_duration = next_duration;
        meter = meter_b;
        next_meter_publish = meter.measured_frames() + meter_publish_step;
        any = true;
    }

    if !any {
        return Err(Error::Source("empty audio track"));
    }
    Ok(Fed::End)
}

/// Wake the output worker once two quantums of PCM are ready. Nothing in the
/// realtime callback touches this state.
struct Prefill<'a> {
    left: usize,
    sent_any: bool,
    sync: &'a FeedSync,
}

/// Pushes every frame, waiting for room. False once playback stopped.
fn push(
    writer: &mut Producer<i32>,
    samples: &[i32],
    channels: usize,
    controls: &Controls,
    prefill: &mut Prefill<'_>,
) -> bool {
    let mut remaining = &samples[..samples.len() - samples.len() % channels];
    while !remaining.is_empty() {
        if controls.stopped.load(Ordering::Acquire) || writer.is_abandoned() {
            return false;
        }
        let fit = (writer.slots() / channels) * channels;
        let take = fit.min(remaining.len());
        if take > 0 {
            let (pushed, _) = writer.push_partial_slice(&remaining[..take]);
            let n = pushed.len();
            remaining = &remaining[n..];
            let written_frames = n / channels;
            if written_frames > 0 {
                if !prefill.sent_any {
                    prefill.sent_any = true;
                    prefill.sync.has_audio.store(true, Ordering::Release);
                }
                if prefill.left > 0 {
                    prefill.left = prefill.left.saturating_sub(written_frames);
                    if prefill.left == 0 {
                        prefill.sync.signal_ready(controls);
                    }
                }
            }
        }
        if !remaining.is_empty() {
            // With four seconds queued we can refill in batches. While paused,
            // resume()/stop() unpark this thread immediately.
            let ms = if controls.paused.load(Ordering::Acquire) {
                1000
            } else {
                100
            };
            thread::park_timeout(Duration::from_millis(ms));
        }
    }
    true
}

/// Lock-free state shared between PipeWire's RT process thread and the control loop.
struct RenderState {
    /// Frames played, shared with `Controls::submitted` so the position is always current.
    frames: Arc<AtomicU64>,
    last_reported: AtomicU64,
    ended: AtomicBool,
    drained: AtomicBool,
    error: AtomicU8,
    /// Output silence without consuming source frames (pausing).
    hold: AtomicBool,
    /// Silent buffers queued since `hold` was set.
    held: AtomicU32,
    underruns: AtomicU32,
    sync: Arc<FeedSync>,
}

impl RenderState {
    fn new(sync: Arc<FeedSync>, frames: Arc<AtomicU64>) -> Self {
        Self {
            last_reported: AtomicU64::new(frames.load(Ordering::Acquire)),
            frames,
            ended: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            error: AtomicU8::new(ERR_NONE),
            hold: AtomicBool::new(false),
            held: AtomicU32::new(0),
            underruns: AtomicU32::new(0),
            sync,
        }
    }

    fn set_error(&self, code: u8) {
        let _ = self
            .error
            .compare_exchange(ERR_NONE, code, Ordering::Release, Ordering::Relaxed);
    }

    fn report_progress(&self, controls: &Controls, underruns_seen: &mut u32, rate: u32) -> bool {
        let underruns = self.underruns.load(Ordering::Relaxed);
        // Silence still proves the device is processing buffers. The packet
        // source owns its timeout and may recover after the device deadline.
        let filled_silence = underruns != *underruns_seen;
        if filled_silence {
            log::warn!(
                "lyra-audio: buffer underrun ({} silent quantums at {rate} Hz)",
                underruns.wrapping_sub(*underruns_seen)
            );
            *underruns_seen = underruns;
        }
        let frames = self.frames.load(Ordering::Acquire);
        let submitted = self.last_reported.swap(frames, Ordering::Relaxed) != frames;
        if controls.advance_boundaries(frames) && !controls.stopped.load(Ordering::Acquire) {
            (controls.notify)();
        }
        controls.finish_overlap_if_reached(frames);
        controls.announce_overlap(frames);
        submitted || filled_silence
    }
}

type ReturnedRt = (
    Consumer<i32>,
    Consumer<ScheduledGain>,
    PendingGains,
    VocalReducer,
    EqFilter,
);

/// Owned exclusively by the RT `process` callback listener.
struct RtState {
    reader: Option<Consumer<i32>>,
    gain_sched_rx: Option<Consumer<ScheduledGain>>,
    pending_gains: PendingGains,
    returned: Rc<Cell<Option<ReturnedRt>>>,
    channels: usize,
    norm_rx: Consumer<(bool, f32)>,
    normalizer: GainNormalizer,
    sing_rx: Consumer<SingAlongSettings>,
    vocal_reducer: Option<VocalReducer>,
    sing_along_bypassed: Arc<AtomicBool>,
    eq_rx: Consumer<Option<Equalizer>>,
    eq: Option<EqFilter>,
    shared: Arc<RenderState>,
}

// Dropping the listener on the control thread after disconnect hands unconsumed PCM, pending gain
// transitions and both processors with their buffered frames, back for a new stream.
// No locks or messages on the RT path.
impl Drop for RtState {
    fn drop(&mut self) {
        if let (Some(reader), Some(gain_rx), Some(vocal), Some(eq)) = (
            self.reader.take(),
            self.gain_sched_rx.take(),
            self.vocal_reducer.take(),
            self.eq.take(),
        ) {
            let pending = std::mem::take(&mut self.pending_gains);
            self.returned
                .set(Some((reader, gain_rx, pending, vocal, eq)));
        }
    }
}

#[cfg(unix)]
/// Ensures the stream disconnects (stopping RT callbacks) before its listeners drop.
struct DisconnectGuard<'a, 'b>(&'a StreamBox<'b>);

#[cfg(unix)]
impl Drop for DisconnectGuard<'_, '_> {
    fn drop(&mut self) {
        let _ = self.0.disconnect();
    }
}

#[cfg(unix)]
/// Direct playback destinations only. Recording clients and monitor taps
/// are not sinks, and both stereo links normally share a single sink.
#[derive(Default)]
struct Routes {
    target: Option<String>,
    devices: Rc<devices::Found>,
    unlinking: HashSet<u32>,
    links: HashMap<u32, (u32, u32)>,
}

#[cfg(unix)]
impl Routes {
    fn add(&mut self, global: &GlobalObject<&spa::utils::dict::DictRef>) {
        let Some(props) = global.props else { return };
        if global.type_ == ObjectType::Link {
            let node = |key| props.get(key).and_then(|v| v.parse::<u32>().ok());
            if let (Some(from), Some(to)) = (node("link.output.node"), node("link.input.node")) {
                self.links.insert(global.id, (from, to));
            }
        }
    }

    fn remove(&mut self, id: u32) {
        self.devices.remove(id);
        self.links.remove(&id);
        self.unlinking.remove(&id);
    }

    // Only touch links sourced by this stream. Wait for the chosen sink
    // before pruning duplicates so a filter or unknown default is left alone.
    fn reconcile(&mut self, stream: u32, registry: &pw::registry::Registry) -> Result<bool> {
        if let Some(selected) = self.devices.selected(self.target.as_deref())
            && self
                .links
                .values()
                .any(|&(from, to)| from == stream && to == selected)
        {
            self.devices.playing(selected);
            for (&link, &(from, to)) in &self.links {
                if from == stream
                    && to != selected
                    && self.devices.is_sink(to)
                    && self.unlinking.insert(link)
                {
                    log::warn!(
                        "removing extra PipeWire link {link} from Lyra {stream} to sink {to}"
                    );
                    registry
                        .destroy_global(link)
                        .into_result()
                        .map_err(|e| Error::Output(format!("cannot unlink extra output: {e}")))?;
                }
            }
        } else if let Some(&(_, sink)) = self
            .links
            .values()
            .find(|&&(from, to)| from == stream && self.devices.is_sink(to))
        {
            // Metadata may be absent. Track the actual output even then.
            self.devices.playing(sink);
        }
        // Keep the last destination across link removals: PipeWire can
        // remove both links before announcing that their sink is gone.
        Ok(self.unlinking.is_empty())
    }
}

fn render(
    rate: u32,
    channels: u8,
    output: Output,
    mut reader: Consumer<i32>,
    mut gain_sched_rx: Consumer<ScheduledGain>,
    sync: Arc<FeedSync>,
    controls: &Controls,
) -> Result<()> {
    let mut current = output.clone();
    let mut pending_gains = PendingGains::default();
    let mut vocal_reducer = VocalReducer::new(rate, controls.sing_along());
    let mut eq = EqFilter::with_settings(rate, controls.equalizer().as_ref());
    loop {
        let Some((description, remaining)) = render_stream(
            rate,
            channels,
            current,
            reader,
            gain_sched_rx,
            pending_gains,
            vocal_reducer,
            eq,
            sync.clone(),
            controls,
        )?
        else {
            return Ok(());
        };
        (reader, gain_sched_rx, pending_gains, vocal_reducer, eq) = remaining;
        *lock(&controls.disconnected) = Some(description);
        controls.paused.store(true, Ordering::Release);
        (controls.notify)();
        while controls.paused.load(Ordering::Acquire) && !controls.stopped.load(Ordering::Acquire) {
            if controls.waiting.load(Ordering::Acquire) {
                controls.stopped.store(true, Ordering::Release);
                return Ok(());
            }
            thread::park();
        }
        if controls.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        current = still_connected(output.clone());
    }
}

/// `output` as it can be opened now: on the system default while its chosen device is gone.
/// Opening a device that is not there waits for it, then fails.
fn still_connected(output: Output) -> Output {
    match (&output.target, crate::output_devices()) {
        (Some(_), Ok(devices)) => without_missing(output, &devices),
        _ => output,
    }
}

fn without_missing(mut output: Output, devices: &[crate::OutputDevice]) -> Output {
    let gone = output.target.take_if(|target| {
        !devices
            .iter()
            .any(|d| d.node_name == *target && d.available)
    });
    if let Some(target) = gone {
        log::warn!("audio output {target} is not connected; playing on the system default");
    }
    output
}

type Interrupted = (String, ReturnedRt);

#[cfg(unix)]
fn connect_pipewire() -> Result<(
    pw::main_loop::MainLoopRc,
    pw::context::ContextRc,
    pw::core::CoreRc,
    pw::core::CoreRc,
)> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    // Separate PipeWire client for setting Props on our own node: calling
    // node.set_param on our own client-node over the same core marks that client
    // busy until the client-node replies over the same socket, deadlocking after
    // the first live update.
    let ctrl_core = context.connect_rc(None)?;
    Ok((mainloop, context, core, ctrl_core))
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn render_stream(
    rate: u32,
    channels: u8,
    output: Output,
    reader: Consumer<i32>,
    gain_sched_rx: Consumer<ScheduledGain>,
    pending_gains: PendingGains,
    mut vocal_reducer: VocalReducer,
    mut eq: EqFilter,
    sync: Arc<FeedSync>,
    controls: &Controls,
) -> Result<Option<Interrupted>> {
    let ch = usize::from(channels).max(1);
    let stride = ch * size_of::<i32>();
    let (mainloop, _context, core, ctrl_core) = match connect_pipewire() {
        Ok(pw) => pw,
        Err(err) => {
            // Let decoder errors win if playback fails before any audio is produced.
            while !sync.prefill_ready.load(Ordering::Acquire)
                && !sync.done.load(Ordering::Acquire)
                && !controls.stopped.load(Ordering::Acquire)
            {
                thread::park_timeout(Duration::from_millis(10));
            }
            if controls.stopped.load(Ordering::Acquire) || !sync.has_audio.load(Ordering::Acquire) {
                return Ok(None);
            }
            return Err(err);
        }
    };
    let (wake_tx, wake_rx) = pw::channel::channel::<()>();
    let _wake = wake_rx.attach(mainloop.loop_(), |_| {});
    *lock(&controls.wake_tx) = Some(wake_tx);
    let _wake_guard = ResetOnDrop(&controls.wake_tx);
    let strict_rate = output.strict_rate || output.exclusive;
    // Otherwise an app that already plays keeps the device at its rate, and the song is resampled.
    let native = rates::allowed(&mainloop, &ctrl_core, rate)?;
    let mut props = properties! {
        "application.name" => "Lyra",
        "node.name" => NODE_NAME,
        "media.type" => "Audio",
        "media.category" => "Playback",
        "media.role" => "Music",
        "node.rate" => format!("1/{rate}"),
        "node.latency" => format!("{}/{rate}", latency_frames(rate)),
        // The player owns the stream volume; a session manager must not
        // restore an older one over it.
        "state.restore-props" => "false",
    };
    // Preserve bit-exact stereo routing; allow PipeWire to downmix surround streams
    // gracefully if the user switches to a stereo sink mid-track.
    if channels == 2 {
        props.insert("stream.dont-remix", "true");
    }
    if native {
        props.insert("node.force-rate", rate.to_string());
    }
    if strict_rate {
        props.insert("resample.disable", "true");
    }
    if let Some(target) = output.target.as_deref() {
        if target.is_empty() || target.contains('\0') {
            return Err(Error::Output("invalid target".into()));
        }
        props.insert("target.object", target);
        props.insert("node.dont-fallback", "true");
        props.insert("node.dont-move", "true");
    }
    // Inactive until the initial volume is in place, so nothing plays at the
    // wrong level. RT_PROCESS runs the audio callback directly on PipeWire's
    // real-time data thread instead of hopping through this normal-priority loop.
    let mut flags = StreamFlags::AUTOCONNECT
        | StreamFlags::MAP_BUFFERS
        | StreamFlags::INACTIVE
        | StreamFlags::RT_PROCESS;
    if output.target.is_some() {
        flags |= StreamFlags::DONT_RECONNECT;
    }
    if output.exclusive {
        flags |= StreamFlags::EXCLUSIVE;
        props.insert("node.exclusive", "true");
    }
    let stream = StreamBox::new(&core, "Lyra", props)?;
    let mut norm_seen = controls.loudness_version.load(Ordering::Acquire);
    let (norm_enabled, norm_gain_db) = controls.effective_loudness();
    let normalizer = GainNormalizer::new(rate, norm_enabled, norm_gain_db);
    let (mut norm_tx, norm_rx) = RingBuffer::<(bool, f32)>::new(16);

    let mut sing_seen = controls.sing_along_version.load(Ordering::Acquire);
    vocal_reducer.set(controls.sing_along());
    controls
        .sing_along_bypassed
        .store(vocal_reducer.is_source_bypassed(ch), Ordering::Release);
    let (mut sing_tx, sing_rx) = RingBuffer::<SingAlongSettings>::new(16);

    let mut eq_seen = controls.equalizer_version.load(Ordering::Acquire);
    eq.set(controls.equalizer().as_ref());
    let (mut eq_tx, eq_rx) = RingBuffer::<Option<Equalizer>>::new(16);

    let shared = Arc::new(RenderState::new(sync, controls.submitted.clone()));

    // Main-loop listener only: param_changed and drained run on this thread.
    let _ctrl_listener = stream
        .add_local_listener_with_user_data(shared.clone())
        .param_changed(move |_, s, id, param| {
            if id == spa::param::ParamType::Format.as_raw()
                && let Some(pod) = param
            {
                let mut fmt = AudioInfoRaw::new();
                if fmt.parse(pod).is_err()
                    || fmt.rate() != rate
                    || fmt.channels() != u32::from(channels)
                    || fmt.format() != AudioFormat::S32LE
                {
                    s.set_error(ERR_FORMAT);
                }
            }
        })
        .drained(|_, s| s.drained.store(true, Ordering::Release))
        .register()?;

    // Separate listener for the RT `process` callback so its `&mut RtState` is
    // accessed exclusively from PipeWire's data-loop thread.
    let returned = Rc::new(Cell::new(None));
    let rt_state = RtState {
        reader: Some(reader),
        gain_sched_rx: Some(gain_sched_rx),
        pending_gains,
        returned: returned.clone(),
        channels: ch,
        norm_rx,
        normalizer,
        sing_rx,
        vocal_reducer: Some(vocal_reducer),
        sing_along_bypassed: controls.sing_along_bypassed.clone(),
        eq_rx,
        eq: Some(eq),
        shared: shared.clone(),
    };
    let _rt_listener = stream
        .add_local_listener_with_user_data(rt_state)
        .process(move |stream, rt| {
            let s = &rt.shared;
            if s.ended.load(Ordering::Acquire) || s.error.load(Ordering::Acquire) != ERR_NONE {
                return;
            }
            // The negotiated stream format alone does not tell us the graph clock.
            if strict_rate && let Ok(time) = stream.time() {
                let clock = time.rate();
                if clock.num > 0
                    && clock.denom > 0
                    && u64::from(clock.num) * u64::from(rate) != u64::from(clock.denom)
                {
                    s.set_error(ERR_CLOCK);
                    return;
                }
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested = buffer.requested() as usize;
            let Some(data) = buffer.datas_mut().first_mut() else {
                s.set_error(ERR_PLANE);
                return;
            };
            let Some(dst) = data.data() else {
                s.set_error(ERR_UNMAPPED);
                return;
            };
            let capacity = dst.len() / stride;
            let n = if requested == 0 {
                capacity
            } else {
                requested.min(capacity)
            };
            let chunk_size = (n * stride) as u32;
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
                // Pausing: PipeWire drops the buffers still queued when the
                // stream goes inactive, so let those be silence.
                dst[..n * stride].fill(0);
                write_chunk(data, stride, chunk_size);
                s.held.fetch_add(1, Ordering::Release);
                return;
            }
            let reader = rt.reader.as_mut().expect("reader lives until disconnect");
            let available = reader.slots() / rt.channels;
            let finished = s.sync.done.load(Ordering::Acquire);
            if available < vocal.frames_needed(eq.frames_needed(n), rt.channels) && !finished {
                // Transient decoder/network stall: output silence without consuming
                // a partial quantum so we do not glitch mid-buffer or abort the track.
                dst[..n * stride].fill(0);
                write_chunk(data, stride, chunk_size);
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
                &mut dst[..n * stride],
            );
            rt.sing_along_bypassed
                .store(vocal.is_source_bypassed(rt.channels), Ordering::Relaxed);
            // PipeWire can defer a short final chunk by a whole graph cycle.
            // Complete the last quantum with silence, outside the source frames.
            dst[written_frames * stride..n * stride].fill(0);
            write_chunk(data, stride, chunk_size);
            s.frames.fetch_add(written_frames as u64, Ordering::Release);
            if s.sync.done.load(Ordering::Acquire)
                && reader.slots() < rt.channels
                && vocal.held_frames() == 0
                && eq.held_frames() == 0
            {
                s.ended.store(true, Ordering::Release);
            }
        })
        .register()?;

    // Our own node, found via ctrl_core's registry, takes the volume as a Props
    // param: pipewire-rs 0.10.1's Stream::set_control omits the variadic terminator.
    let registry = ctrl_core.get_registry_rc()?;
    let nodes: Rc<RefCell<Vec<GlobalObject<PropertiesBox>>>> = Rc::default();
    let found = nodes.clone();
    let lost = Rc::new(std::cell::OnceCell::new());
    let loss = lost.clone();
    let audio = shared.clone();
    let devices = devices::Found::watching(move |description| {
        audio.hold.store(true, Ordering::Release);
        devices::invalidate_cache();
        let _ = loss.set(description);
    });
    let routes = Rc::new(RefCell::new(Routes {
        devices: Rc::new(devices),
        target: output.target,
        ..Routes::default()
    }));
    let weak = registry.downgrade();
    let added = routes.clone();
    let removed = routes.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global_remove(move |id| removed.borrow_mut().remove(id))
        .global(move |global| {
            devices::on_global(global, &added.borrow().devices, &weak);
            added.borrow_mut().add(global);
            if global.type_ == ObjectType::Node
                && global.props.and_then(|p| p.get("node.name")) == Some(NODE_NAME)
            {
                found.borrow_mut().push(global.to_owned());
            }
        })
        .register();
    let synced = Rc::new(Cell::new(None));
    let sync_done = synced.clone();
    let _core_listener = ctrl_core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE {
                sync_done.set(Some(seq.seq()));
            }
        })
        .register();

    let bytes = format_pod(rate, channels, output.surround_rear_51)?;
    let pod =
        Pod::from_bytes(&bytes).ok_or_else(|| Error::Output("invalid audio format".into()))?;
    stream.connect(spa::utils::Direction::Output, None, flags, &mut [pod])?;
    // Declared after the listeners so it drops first, disconnecting the stream
    // before `_rt_listener` is removed.
    let _disconnect = DisconnectGuard(&stream);

    let mut node: Option<Node> = None;
    let mut volume_applied = None;
    // Set once the first volume has reached the node (a core round trip).
    let mut ready_seq = None;
    let mut ready = false;
    // One more round trip after `ready` delivers every output's details, for the device list.
    let mut devices_seq = None;
    let mut devices_known = false;
    let mut last_progress = Instant::now();
    let mut active = false;
    let mut hold_since = Instant::now();
    let mut draining = false;
    let mut underruns_seen = 0u32;
    loop {
        if controls.stopped.load(Ordering::Acquire) {
            return Ok(None);
        }
        if !active
            && shared.sync.done.load(Ordering::Acquire)
            && !shared.sync.has_audio.load(Ordering::Acquire)
        {
            return Ok(None);
        }
        let id = stream.node_id();
        let routed = routes.borrow_mut().reconcile(id, &registry)?;
        if node.is_none()
            && let Some(global) = nodes.borrow().iter().find(|g| g.id == id)
        {
            node = Some(registry.bind::<Node, _>(global)?);
        }
        if let Some(node) = &node {
            let want = controls.volume();
            if volume_applied != Some(want) {
                let bytes = volume::props_pod(crate::volume_gain(want), ch)?;
                let pod = Pod::from_bytes(&bytes)
                    .ok_or_else(|| Error::Output("invalid volume".into()))?;
                node.set_param(spa::param::ParamType::Props, 0, pod);
                volume_applied = Some(want);
                if ready_seq.is_none() {
                    ready_seq = Some(ctrl_core.sync(0)?.seq());
                }
            }
        }
        if !ready && ready_seq.is_some() && synced.get() == ready_seq {
            ready = true;
            last_progress = Instant::now();
            devices_seq = Some(ctrl_core.sync(0)?.seq());
        }
        if !devices_known && devices_seq.is_some() && synced.get() == devices_seq {
            devices_known = true;
            routes.borrow().devices.enable_cache_publishing();
        }
        let norm_ver = controls.loudness_version.load(Ordering::Acquire);
        if norm_ver != norm_seen && norm_tx.push(controls.effective_loudness()).is_ok() {
            norm_seen = norm_ver;
        }
        let sing_ver = controls.sing_along_version.load(Ordering::Acquire);
        if sing_ver != sing_seen && sing_tx.push(controls.sing_along()).is_ok() {
            sing_seen = sing_ver;
        }
        let version = controls.equalizer_version.load(Ordering::Acquire);
        if version != eq_seen && eq_tx.push(controls.equalizer()).is_ok() {
            eq_seen = version;
        }
        let prefilled = shared.sync.prefill_ready.load(Ordering::Acquire)
            || shared.sync.done.load(Ordering::Acquire);
        let play = ready && prefilled && !controls.paused.load(Ordering::Acquire);
        if !draining {
            if play {
                // Keep the decoder and stream alive, withholding samples only
                // until PipeWire acknowledges the duplicate link removal.
                shared.hold.store(!routed, Ordering::Release);
                if !active {
                    stream.set_active(true)?;
                    active = true;
                    last_progress = Instant::now();
                }
            } else if active {
                // Two silent buffers cover what deactivation discards.
                if !shared.hold.load(Ordering::Acquire) {
                    shared.held.store(0, Ordering::Release);
                    shared.hold.store(true, Ordering::Release);
                    hold_since = Instant::now();
                }
                if shared.held.load(Ordering::Acquire) >= 2 || hold_since.elapsed() > HOLD_TIMEOUT {
                    stream.set_active(false)?;
                    active = false;
                }
            }
        }
        // Control changes (stop/pause/resume/volume/EQ/prefill) wake the loop immediately via
        // `wake_tx`, so an inactive paused loop needs only a slow fallback tick. The position comes
        // straight from the callback, so a playing one only has to be quick around song changes.
        let changing = shared.sync.done.load(Ordering::Acquire)
            || controls.has_pending_boundary()
            || controls.overlap_end_frame.load(Ordering::Relaxed) > 0;
        let poll = if !ready || (active && changing) {
            Duration::from_millis(20)
        } else if active {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(250)
        };
        if mainloop.loop_().iterate(Timeout::Finite(poll)) < 0 {
            return Err(Error::Output("PipeWire loop failed".into()));
        }
        if let Some(description) = lost.get() {
            drop(_disconnect);
            drop(_rt_listener);
            shared.report_progress(controls, &mut underruns_seen, rate);
            let reader = returned.take().expect("listener returned the reader");
            return Ok(Some((description.clone(), reader)));
        }
        if devices_known {
            routes.borrow().devices.sync_cache();
        }
        if let Some(err) = error_message(shared.error.load(Ordering::Acquire)) {
            return Err(Error::Output(err.into()));
        }
        match stream.state() {
            StreamState::Error(err) => return Err(Error::Output(err)),
            StreamState::Unconnected => return Err(Error::Output("device disconnected".into())),
            _ => {}
        }
        if shared.report_progress(controls, &mut underruns_seen, rate) {
            last_progress = Instant::now();
        }
        if shared.drained.load(Ordering::Acquire) {
            return Ok(None);
        }
        if shared.ended.load(Ordering::Acquire) && !draining && active {
            stream.flush(true)?;
            draining = true;
        }
        if (active || !ready) && last_progress.elapsed() > TIMEOUT {
            return Err(Error::Output(if ready {
                format!("no progress at {rate} Hz; check device availability and other streams")
            } else {
                "PipeWire did not set up the stream".into()
            }));
        }
    }
}

/// Renders up to `dst.len() / (channels * 4)` frames through the equalizer, or straight into
/// `dst` while it is bypassed. `output_frame` is the source position of the first frame of `dst`;
/// Sing-Along and the equalizer read ahead of it. `finished` means that the reader gets no more frames.
#[allow(clippy::too_many_arguments)]
fn render_frames(
    reader: &mut Consumer<i32>,
    channels: usize,
    output_frame: u64,
    finished: bool,
    pending_gains: &mut PendingGains,
    normalizer: &mut GainNormalizer,
    vocal_reducer: &mut VocalReducer,
    eq: &mut EqFilter,
    dst: &mut [u8],
) -> usize {
    let stride = channels * size_of::<i32>();
    let total_frames = dst.len() / stride;
    let mut block = [0u8; EqFilter::BLOCK * MAX_CHANNELS * size_of::<i32>()];
    let mut rendered = 0usize;
    while rendered < total_frames {
        let source_frame =
            output_frame + (rendered + eq.held_frames() + vocal_reducer.held_frames()) as u64;
        let remaining = total_frames - rendered;
        let bypassed = eq.is_bypassed();
        let out = if bypassed {
            &mut dst[rendered * stride..total_frames * stride]
        } else {
            &mut block[..eq.frames_wanted(remaining) * stride]
        };
        let read = render_vocals(
            reader,
            channels,
            source_frame,
            finished,
            pending_gains,
            normalizer,
            vocal_reducer,
            out,
        );
        if bypassed {
            return rendered + read;
        }
        let samples = block[..read * stride].as_chunks::<4>().0;
        eq.push(samples.iter().map(|&s| i32::from_le_bytes(s)), channels);
        let ended = finished && reader.slots() < channels && vocal_reducer.held_frames() == 0;
        let slots = dst[rendered * stride..].chunks_exact_mut(stride);
        let mut popped = 0;
        for slot in slots {
            let Some(frame) = eq.pop(ended, channels) else {
                break;
            };
            for (bytes, sample) in slot.as_chunks_mut::<4>().0.iter_mut().zip(frame) {
                *bytes = sample.to_le_bytes();
            }
            popped += 1;
        }
        rendered += popped;
        if read == 0 && popped == 0 {
            break;
        }
    }
    rendered
}

/// Feed normalized source frames through the stereo look-ahead before EQ.
#[allow(clippy::too_many_arguments)]
fn render_vocals(
    reader: &mut Consumer<i32>,
    channels: usize,
    mut source_frame: u64,
    finished: bool,
    pending: &mut PendingGains,
    normalizer: &mut GainNormalizer,
    vocal: &mut VocalReducer,
    dst: &mut [u8],
) -> usize {
    let mut written = 0;
    if channels == 2 {
        let mut input = [0u8; EqFilter::BLOCK * 8];
        let slots = dst.as_chunks_mut::<8>().0;
        while written < slots.len() && vocal.buffering() {
            let wanted = vocal.frames_wanted().min(EqFilter::BLOCK);
            let read = render_pcm_scheduled(
                reader,
                channels,
                source_frame,
                pending,
                normalizer,
                vocal,
                &mut input[..wanted * 8],
            );
            for pair in input[..read * 8].as_chunks::<8>().0 {
                let (left, right) = pair.split_at(4);
                vocal.push([
                    i32::from_le_bytes(left.try_into().unwrap()),
                    i32::from_le_bytes(right.try_into().unwrap()),
                ]);
            }
            source_frame += read as u64;
            let ended = finished && reader.slots() < channels;
            let before = written;
            for slot in &mut slots[written..] {
                let Some([l, r]) = vocal.pop(ended) else {
                    break;
                };
                slot[..4].copy_from_slice(&l.to_le_bytes());
                slot[4..].copy_from_slice(&r.to_le_bytes());
                written += 1;
            }
            if written == before && read == 0 {
                return written;
            }
        }
        if written == slots.len() {
            return written;
        }
    }
    written
        + render_pcm_scheduled(
            reader,
            channels,
            source_frame,
            pending,
            normalizer,
            vocal,
            &mut dst[written * channels * 4..],
        )
}

/// Renders up to `dst.len() / (channels * 4)` source frames while executing any frame-accurate
/// [`ScheduledGain`] events at their exact sample boundary inside the quantum.
fn render_pcm_scheduled(
    reader: &mut Consumer<i32>,
    channels: usize,
    mut frame_cursor: u64,
    pending_gains: &mut PendingGains,
    normalizer: &mut GainNormalizer,
    vocal_reducer: &mut VocalReducer,
    dst: &mut [u8],
) -> usize {
    let stride = channels * size_of::<i32>();
    let total_frames = (reader.slots() / channels).min(dst.len() / stride);
    let mut rendered = 0usize;

    while rendered < total_frames {
        // Apply all scheduled gain transitions due at or before the current frame.
        while pending_gains
            .peek()
            .is_some_and(|ev| ev.at_frame <= frame_cursor)
        {
            if let Some(ev) = pending_gains.pop() {
                normalizer.set_track_gain(ev.gain_db, ev.snap);
            }
        }
        let remaining = total_frames - rendered;
        let run_frames = match pending_gains.peek() {
            Some(ev) if ev.at_frame < frame_cursor + remaining as u64 => {
                (ev.at_frame - frame_cursor) as usize
            }
            _ => remaining,
        };
        if run_frames == 0 {
            continue;
        }
        let out_slice = &mut dst[rendered * stride..(rendered + run_frames) * stride];
        let done = render_pcm(reader, channels, normalizer, vocal_reducer, out_slice);
        rendered += done;
        frame_cursor += done as u64;
        if done < run_frames {
            break;
        }
    }
    rendered
}

fn render_pcm(
    reader: &mut Consumer<i32>,
    channels: usize,
    normalizer: &mut GainNormalizer,
    vocal_reducer: &mut VocalReducer,
    dst: &mut [u8],
) -> usize {
    let stride = channels * size_of::<i32>();
    let count = (reader.slots() / channels).min(dst.len() / stride);
    let Ok(chunk) = reader.read_chunk(count * channels) else {
        return 0;
    };
    let (first, second) = chunk.as_slices();
    let norm_active = !normalizer.is_bypassed();
    let vocal_active =
        vocal_reducer.needs_processing(channels) && (channels != 2 || !vocal_reducer.buffering());
    if channels == 2 && first.len().is_multiple_of(2) {
        let (head, tail) = dst[..count * stride].split_at_mut((first.len() / 2) * stride);
        for (samples, output) in [(first, head), (second, tail)] {
            let frames = samples.as_chunks::<2>().0;
            let slots = output.as_chunks_mut::<8>().0;
            if !norm_active && !vocal_active {
                for (&[l, r], slot) in frames.iter().zip(slots) {
                    *slot = (u64::from(l as u32) | (u64::from(r as u32) << 32)).to_le_bytes();
                }
            } else {
                for (&frame, slot) in frames.iter().zip(slots) {
                    let mut f = frame;
                    if norm_active {
                        f = normalizer.process_stereo_frame(f);
                    }
                    if vocal_active {
                        vocal_reducer.observe(f);
                    }
                    *slot = (u64::from(f[0] as u32) | (u64::from(f[1] as u32) << 32)).to_le_bytes();
                }
            }
        }
    } else {
        debug_assert!(channels <= MAX_CHANNELS);
        let mut out_offset = 0;
        let mut scratch = [0i32; MAX_CHANNELS];
        let mut write_frame = |frame: &[i32]| {
            scratch[..channels].copy_from_slice(frame);
            if norm_active {
                normalizer.process_channels(&mut scratch[..channels], channels);
            }
            if vocal_active {
                if channels == 2 {
                    vocal_reducer.observe([scratch[0], scratch[1]]);
                } else {
                    vocal_reducer.process_channels(&mut scratch[..channels], channels);
                }
            }
            for &sample in &scratch[..channels] {
                dst[out_offset..out_offset + 4].copy_from_slice(&sample.to_le_bytes());
                out_offset += 4;
            }
        };
        let first_whole = first.len() - first.len() % channels;
        for frame in first[..first_whole].chunks_exact(channels) {
            write_frame(frame);
        }
        let rem = first.len() - first_whole;
        let second_start = if rem > 0 {
            let need = channels - rem;
            let mut joined = [0i32; MAX_CHANNELS];
            joined[..rem].copy_from_slice(&first[first_whole..]);
            joined[rem..channels].copy_from_slice(&second[..need]);
            write_frame(&joined[..channels]);
            need
        } else {
            0
        };
        for frame in second[second_start..].chunks_exact(channels) {
            write_frame(frame);
        }
    }
    chunk.commit_all();
    count
}

#[cfg(unix)]
fn format_pod(rate: u32, channels: u8, surround_rear_51: bool) -> Result<Vec<u8>> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::S32LE);
    info.set_rate(rate);
    info.set_channels(u32::from(channels));
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    match channels {
        2 => {
            position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
        }
        6 => {
            position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
            position[2] = spa::sys::SPA_AUDIO_CHANNEL_FC;
            position[3] = spa::sys::SPA_AUDIO_CHANNEL_LFE;
            if surround_rear_51 {
                position[4] = spa::sys::SPA_AUDIO_CHANNEL_RL;
                position[5] = spa::sys::SPA_AUDIO_CHANNEL_RR;
            } else {
                position[4] = spa::sys::SPA_AUDIO_CHANNEL_SL;
                position[5] = spa::sys::SPA_AUDIO_CHANNEL_SR;
            }
        }
        8 => {
            position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
            position[2] = spa::sys::SPA_AUDIO_CHANNEL_FC;
            position[3] = spa::sys::SPA_AUDIO_CHANNEL_LFE;
            position[4] = spa::sys::SPA_AUDIO_CHANNEL_RL;
            position[5] = spa::sys::SPA_AUDIO_CHANNEL_RR;
            position[6] = spa::sys::SPA_AUDIO_CHANNEL_SL;
            position[7] = spa::sys::SPA_AUDIO_CHANNEL_SR;
        }
        _ => {
            return Err(Error::Output(format!(
                "unsupported channel count {channels}"
            )));
        }
    }
    info.set_position(position);
    let value = Value::Object(spa::pod::Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Format,
        id: spa::sys::SPA_PARAM_EnumFormat,
        properties: info.into(),
    });
    let (cursor, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &value)
        .map_err(|_| Error::Output("cannot serialize audio format".into()))?;
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chosen_device_that_is_gone_is_left_for_the_default() {
        let device = |name: &str, available| crate::OutputDevice {
            node_name: name.into(),
            description: String::new(),
            is_default: false,
            kind: crate::DeviceKind::Usb,
            available,
            channels: 2,
            surround_rear_51: false,
        };
        let output = Output {
            target: Some("dac".into()),
            ..Output::default()
        };
        let target = |devices: &[_]| without_missing(output.clone(), devices).target;
        assert_eq!(target(&[device("dac", true)]).as_deref(), Some("dac"));
        assert_eq!(target(&[device("dac", false)]), None);
        assert_eq!(target(&[device("speaker", true)]), None);
    }

    #[test]
    fn prefill_signals_once_even_when_a_block_is_larger_than_the_ring() {
        let (mut writer, mut reader) = RingBuffer::new(4 * 2);
        let fmt = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let controls = Controls::new(&Output::default(), fmt, None, None);
        let sync = FeedSync::new(false);
        let mut prefill = Prefill {
            left: 3,
            sent_any: false,
            sync: &sync,
        };
        assert!(push(&mut writer, &[1, 1, 1, 1], 2, &controls, &mut prefill));
        assert!(sync.has_audio.load(Ordering::Acquire));
        assert!(!sync.prefill_ready.load(Ordering::Acquire));
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                push(
                    &mut writer,
                    &[2, 2, 2, 2, 2, 2, 2, 2, 2, 2],
                    2,
                    &controls,
                    &mut prefill,
                )
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !sync.prefill_ready.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline, "prefill did not signal");
                thread::park_timeout(Duration::from_millis(5));
            }
            reader.read_chunk(4 * 2).unwrap().commit_all();
            worker.thread().unpark();
            assert!(worker.join().unwrap());
        });
        assert_eq!(reader.slots(), 3 * 2);
        assert!(sync.prefill_ready.load(Ordering::Acquire));
    }

    #[test]
    fn render_pcm_preserves_channel_order_through_ring_wrap() {
        const STRIDE: usize = 2 * size_of::<i32>();
        let input = [[i32::MIN, 11], [27, i32::MAX], [0, -57], [-81, 1]];
        let settings = Equalizer {
            preamp_db: -3.0,
            bands_db: [6.0; 10],
        };
        for active in [false, true] {
            let (mut writer, mut reader) = RingBuffer::new(5 * 2);
            writer.push_entire_slice(&[0; 4]).unwrap();
            reader.read_chunk(4).unwrap().commit_all();
            writer.push_entire_slice(input.as_flattened()).unwrap();

            let mut norm = GainNormalizer::new(192_000, false, 0.0);
            let mut vr = VocalReducer::new(192_000, SingAlongSettings::default());
            let mut eq = EqFilter::new(192_000);
            eq.set(active.then_some(&settings));
            let mut reference = EqFilter::new(192_000);
            reference.set(active.then_some(&settings));
            let mut expected = input;
            reference.process(expected.as_flattened_mut());
            let mut output = [0xaa; 5 * STRIDE];

            let written = render_frames(
                &mut reader,
                2,
                0,
                true,
                &mut PendingGains::default(),
                &mut norm,
                &mut vr,
                &mut eq,
                &mut output,
            );
            assert_eq!(written, 4);
            let expected: Vec<_> = expected
                .as_flattened()
                .iter()
                .flat_map(|s| s.to_le_bytes())
                .collect();
            assert_eq!(output[..4 * STRIDE], expected);
            assert_eq!(output[4 * STRIDE..], [0xaa; STRIDE]);
            assert!(reader.is_empty());
        }
    }

    #[test]
    fn render_pcm_preserves_six_channel_order_through_ring_wrap() {
        const CH: usize = 6;
        const STRIDE: usize = CH * size_of::<i32>();
        let input: [[i32; CH]; 3] = [
            [10, -20, 30, -40, 50, -60],
            [i32::MAX, i32::MIN, 1, -1, 2, -2],
            [100, 200, 300, 400, 500, 600],
        ];
        let settings = Equalizer {
            preamp_db: -2.0,
            bands_db: [4.0; 10],
        };
        for active in [false, true] {
            let (mut writer, mut reader) = RingBuffer::new(4 * CH);
            writer.push_entire_slice(&[0; 2 * CH]).unwrap();
            reader.read_chunk(2 * CH).unwrap().commit_all();
            writer.push_entire_slice(input.as_flattened()).unwrap();

            let mut norm = GainNormalizer::new(48_000, false, 0.0);
            let mut vr = VocalReducer::new(48_000, SingAlongSettings::default());
            let mut eq = EqFilter::new(48_000);
            eq.set(active.then_some(&settings));
            let mut reference = EqFilter::new(48_000);
            reference.set(active.then_some(&settings));
            let mut expected = input;
            reference.process_channels(expected.as_flattened_mut(), CH);
            let mut output = [0xaa; 4 * STRIDE];

            let written = render_frames(
                &mut reader,
                CH,
                0,
                true,
                &mut PendingGains::default(),
                &mut norm,
                &mut vr,
                &mut eq,
                &mut output,
            );
            assert_eq!(written, 3);
            let expected: Vec<_> = expected
                .as_flattened()
                .iter()
                .flat_map(|s| s.to_le_bytes())
                .collect();
            assert_eq!(output[..3 * STRIDE], expected);
            assert_eq!(output[3 * STRIDE..], [0xaa; STRIDE]);
            assert!(reader.is_empty());
        }
    }

    #[test]
    #[ignore = "release microbenchmark"]
    fn render_throughput() {
        const STRIDE: usize = 2 * size_of::<i32>();
        const FRAMES: usize = 4096;
        const ITERATIONS: usize = 2_000;
        let input = [[123_456, -654_321]; FRAMES];
        let mut dst = [0; FRAMES * STRIDE];
        let (mut writer, mut reader) = RingBuffer::new((FRAMES + 31) * 2);
        let mut norm = GainNormalizer::new(192_000, false, 0.0);
        let mut vr = VocalReducer::new(192_000, SingAlongSettings::default());
        let mut pending = PendingGains::default();
        for active in [false, true] {
            let settings = Equalizer {
                preamp_db: -6.0,
                bands_db: [3.0; 10],
            };
            let mut eq = EqFilter::with_settings(192_000, active.then_some(&settings));
            let cpu_ns = || {
                thread::sleep(Duration::from_millis(1));
                std::fs::read_to_string("/proc/thread-self/schedstat")
                    .unwrap()
                    .split_whitespace()
                    .next()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
            };
            let mut result = [0.0; 5];
            for elapsed in &mut result {
                let start = cpu_ns();
                for _ in 0..ITERATIONS {
                    writer
                        .push_entire_slice(std::hint::black_box(input.as_flattened()))
                        .unwrap();
                    let n = render_frames(
                        &mut reader,
                        2,
                        0,
                        false,
                        &mut pending,
                        &mut norm,
                        &mut vr,
                        &mut eq,
                        &mut dst,
                    );
                    assert!(n + EqFilter::lookahead_frames(192_000) >= FRAMES);
                    std::hint::black_box(&dst);
                }
                *elapsed = (cpu_ns() - start) as f64 / (1000 * ITERATIONS) as f64;
            }
            result.sort_by(f64::total_cmp);
            println!("render 4096 frames (EQ {active}): {:.2} us CPU", result[2]);
        }
    }

    #[test]
    fn a_planned_blend_leaves_every_other_sample_as_it_was() {
        const RATE: u32 = 44_100;
        const SECS: usize = 40;
        const BEAT: f64 = 0.5;
        let song = |hz: f64| -> Vec<i32> {
            (0..SECS * RATE as usize)
                .flat_map(|i| {
                    let t = i as f64 / f64::from(RATE);
                    let kick = (-(t % BEAT) * 20.0).exp() * (t % BEAT * 380.0).sin();
                    let x = (t * hz * std::f64::consts::TAU).sin() * 0.2 + kick * 0.5;
                    [(x * 2e9) as i32, (x * 1.9e9) as i32]
                })
                .collect()
        };
        let analysis = || {
            let beats: Vec<f64> = (0..SECS * 2).map(|k| k as f64 * BEAT).collect();
            Arc::new(lyra_core::SongAnalysis {
                mixable: true,
                duration: SECS as f64,
                bars: beats.iter().copied().step_by(4).collect(),
                phrases: beats.iter().copied().step_by(16).collect(),
                beats,
                loudness: vec![-10.0; SECS * 2],
                ..Default::default()
            })
        };
        let wav = |pcm: &[i32]| {
            let bytes = crate::mixer::tests::wav_32bit_stereo(RATE, pcm);
            Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false).unwrap()
        };
        let (a, b) = (song(330.0), song(440.0));
        let decoder = wav(&a);
        let controls = Controls::new(
            &Output::default(),
            decoder.format(),
            Some("a".into()),
            Some(Duration::from_secs(SECS as u64)),
        );
        controls.queue_next(QueuedTrack {
            track_id: "b".into(),
            decoder: wav(&b),
            mode: lyra_core::TransitionMode::AutoMix,
            same_album: false,
            duration: Some(Duration::from_secs(SECS as u64)),
            loudness_gain_db: None,
            analyses: Some((analysis(), analysis())),
        });
        let (writer, mut reader) = RingBuffer::new(BUFFER_SECONDS * RATE as usize * 2);
        let (gains, _gains) = RingBuffer::new(32);
        let sync = FeedSync::new(false);
        let mut played: Vec<i32> = Vec::new();
        thread::scope(|scope| {
            let feeder = scope.spawn(|| {
                feed(
                    decoder,
                    writer,
                    gains,
                    &controls,
                    Vec::new(),
                    true,
                    0,
                    Some("a".into()),
                    0,
                    Duration::ZERO,
                    Some(Duration::from_secs(SECS as u64)),
                    RATE,
                    2,
                    &sync,
                )
            });
            // Plays from a full buffer, as the output does.
            while !feeder.is_finished() || reader.slots() > 0 {
                if feeder.is_finished() || reader.slots() > 3 * RATE as usize * 2 {
                    let chunk = reader.read_chunk(reader.slots()).unwrap();
                    let keep = chunk.len() / 2;
                    let keep = if feeder.is_finished() {
                        chunk.len()
                    } else {
                        keep - keep % 2
                    };
                    let (x, y) = chunk.as_slices();
                    played.extend(x.iter().chain(y).take(keep));
                    chunk.commit(keep);
                    feeder.thread().unpark();
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(matches!(feeder.join().unwrap(), Ok(Fed::End)));
        });

        // Eight bars at one tempo, ending with the first song.
        let start = 24 * RATE as usize * 2;
        let end = 40 * RATE as usize * 2;
        assert!(played[..start] == a[..start], "before the blend");
        assert!(played[end..] == b[end - start..], "after the blend");
        assert!(played[start..end] != a[start..end]);

        // Halfway, the second song takes over, eight seconds into it.
        controls
            .submitted
            .store(32 * u64::from(RATE), Ordering::Release);
        assert_eq!(controls.active_track_id().as_deref(), Some("b"));
        assert_eq!(controls.played(), Duration::from_secs(8));
    }

    #[test]
    fn mid_track_rate_switch_preserves_planned_blend_timing() {
        // After 10 s at 96 kHz, switching to 48 kHz must still report 10.0 s (480_000 frames),
        // not 20.0 s (960_000 frames), and vice versa.
        assert_eq!(rescale_frames(960_000, 96_000, 48_000), 480_000);
        assert_eq!(rescale_frames(480_000, 48_000, 96_000), 960_000);
        assert_eq!(rescale_frames(441_000, 44_100, 44_100), 441_000);

        for (from_rate, to_rate) in [(96_000u32, 48_000u32), (48_000u32, 96_000u32)] {
            const SECS: usize = 40;
            const SWITCH_SECS: usize = 10;
            const BEAT: f64 = 0.5;
            let song = |rate: u32, secs: usize, hz: f64| -> Vec<i32> {
                (0..secs * rate as usize)
                    .flat_map(|i| {
                        let t = i as f64 / f64::from(rate);
                        let kick = (-(t % BEAT) * 20.0).exp() * (t % BEAT * 380.0).sin();
                        let x = (t * hz * std::f64::consts::TAU).sin() * 0.2 + kick * 0.5;
                        [(x * 2e9) as i32, (x * 1.9e9) as i32]
                    })
                    .collect()
            };
            let analysis = || {
                let beats: Vec<f64> = (0..SECS * 2).map(|k| k as f64 * BEAT).collect();
                Arc::new(lyra_core::SongAnalysis {
                    mixable: true,
                    duration: SECS as f64,
                    bars: beats.iter().copied().step_by(4).collect(),
                    phrases: beats.iter().copied().step_by(16).collect(),
                    beats,
                    loudness: vec![-10.0; SECS * 2],
                    ..Default::default()
                })
            };
            let wav = |rate: u32, pcm: &[i32]| {
                let bytes = crate::mixer::tests::wav_32bit_stereo(rate, pcm);
                Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false)
                    .unwrap()
            };
            // Simulate resuming Track A at SWITCH_SECS after a Fed::Format switch from `from_rate`
            // to `to_rate`: Track A's remaining 30 s decode at `to_rate`, while `track_frames`
            // came from `from_rate` and is rescaled into `to_rate`.
            let rem_a = song(to_rate, SECS - SWITCH_SECS, 330.0);
            let b = song(to_rate, SECS, 440.0);
            let decoder = wav(to_rate, &rem_a);
            let controls = Controls::new(
                &Output::default(),
                decoder.format(),
                Some("a".into()),
                Some(Duration::from_secs(SECS as u64)),
            );
            controls.queue_next(QueuedTrack {
                track_id: "b".into(),
                decoder: wav(to_rate, &b),
                mode: lyra_core::TransitionMode::AutoMix,
                same_album: false,
                duration: Some(Duration::from_secs(SECS as u64)),
                loudness_gain_db: None,
                analyses: Some((analysis(), analysis())),
            });
            let initial_frames = rescale_frames(
                SWITCH_SECS as u64 * u64::from(from_rate),
                from_rate,
                to_rate,
            );
            let (writer, mut reader) = RingBuffer::new(BUFFER_SECONDS * to_rate as usize * 2);
            let (gains, _gains) = RingBuffer::new(32);
            let sync = FeedSync::new(false);
            let mut played: Vec<i32> = Vec::new();
            thread::scope(|scope| {
                let feeder = scope.spawn(|| {
                    feed(
                        decoder,
                        writer,
                        gains,
                        &controls,
                        Vec::new(),
                        false,
                        initial_frames,
                        Some("a".into()),
                        0,
                        Duration::ZERO,
                        Some(Duration::from_secs(SECS as u64)),
                        to_rate,
                        2,
                        &sync,
                    )
                });
                while !feeder.is_finished() || reader.slots() > 0 {
                    if feeder.is_finished() || reader.slots() > 3 * to_rate as usize * 2 {
                        let chunk = reader.read_chunk(reader.slots()).unwrap();
                        let keep = if feeder.is_finished() {
                            chunk.len()
                        } else {
                            let half = chunk.len() / 2;
                            half - half % 2
                        };
                        let (x, y) = chunk.as_slices();
                        played.extend(x.iter().chain(y).take(keep));
                        chunk.commit(keep);
                        feeder.thread().unpark();
                    } else {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                assert!(matches!(feeder.join().unwrap(), Ok(Fed::End)));
            });

            // Blend is planned for 24.0 s..40.0 s of Track A, which is 14.0 s into the post-switch
            // segment (since SWITCH_SECS = 10 s already played before the rate change).
            let blend_at = (24 - SWITCH_SECS) * to_rate as usize * 2;
            assert!(
                played[..blend_at] == rem_a[..blend_at],
                "blend fired early after {from_rate} -> {to_rate} Hz switch"
            );
            assert!(
                played[blend_at..blend_at + to_rate as usize * 2]
                    != rem_a[blend_at..blend_at + to_rate as usize * 2],
                "blend did not start at planned 24.0 s after {from_rate} -> {to_rate} Hz switch"
            );
        }
    }

    #[test]
    fn outputting_silence_during_starvation_keeps_the_device_alive() {
        let fmt = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let controls = Controls::new(&Output::default(), fmt, Some("track-a".into()), None);
        let render = RenderState::new(FeedSync::new(false), controls.submitted.clone());
        let mut underruns = 0;
        assert!(!render.report_progress(&controls, &mut underruns, 48_000));
        for n in 1..=3 {
            render.underruns.store(n, Ordering::Relaxed);
            assert!(render.report_progress(&controls, &mut underruns, 48_000));
            assert_eq!(controls.submitted.load(Ordering::Relaxed), 0);
        }
        assert!(!render.report_progress(&controls, &mut underruns, 48_000));
    }

    #[test]
    fn crossing_track_boundary_flips_active_track_and_resets_position_atomically() {
        let fmt_a = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let fmt_b = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let notified = Arc::new(AtomicU64::new(0));
        let notified_clone = notified.clone();
        let controls = Controls {
            notify: Box::new(move || {
                notified_clone.fetch_add(1, Ordering::AcqRel);
            }),
            ..Controls::new(
                &Output::default(),
                fmt_a,
                Some("track-a".into()),
                Some(Duration::from_secs(10)),
            )
        };
        controls.push_boundary(TrackBoundary {
            at_frame: 48_000,
            b_offset: Duration::ZERO,
            track_id: "track-b".into(),
            format: fmt_b,
            duration: Some(Duration::from_secs(20)),
            loudness_gain_db: Some(-4.5),
            overlap_end_frame: 0,
            rt_gain_scheduled: false,
        });

        let render = RenderState::new(FeedSync::new(false), controls.submitted.clone());
        let mut underruns = 0;

        // Half a second into Track A: still Track A.
        render.frames.store(24_000, Ordering::Release);
        render.report_progress(&controls, &mut underruns, 48_000);
        assert_eq!(controls.active_track_id().as_deref(), Some("track-a"));
        assert_eq!(controls.played(), Duration::from_millis(500));
        assert_eq!(controls.transition_seq(), 0);
        assert_eq!(notified.load(Ordering::Acquire), 0);

        // Cross exact boundary at frame 48_000 + 24_000 frames into Track B:
        // active track flips to B, position resets relative to B's start, loudness gain updates, notify fires once!
        controls.set_loudness_norm(true, -16.0);
        render.frames.store(72_000, Ordering::Release);
        render.report_progress(&controls, &mut underruns, 48_000);
        assert_eq!(controls.active_track_id().as_deref(), Some("track-b"));
        assert_eq!(controls.active_duration(), Some(Duration::from_secs(20)));
        assert_eq!(controls.played(), Duration::from_millis(500));
        assert_eq!(controls.transition_seq(), 1);
        assert_eq!(notified.load(Ordering::Acquire), 1);
        assert_eq!(controls.effective_loudness(), (true, -4.5));
    }

    #[test]
    fn next_track_loudness_does_not_leak_into_current_track_before_boundary() {
        let fmt = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let out = Output {
            loudness_norm: crate::LoudnessSettings {
                enabled: true,
                target_lufs: -16.0,
            },
            ..Output::default()
        };
        let controls = Controls::new(
            &out,
            fmt,
            Some("track-a".into()),
            Some(Duration::from_secs(60)),
        );
        // Track A (gen 0) is measured at -10 LUFS (peak 0.9) -> adaptive gain -6 dB.
        controls.update_measurement(0, -10.0, 0.9, 10.0);
        let (_, gain_a) = controls.effective_loudness();
        assert!((gain_a - (-6.0)).abs() < 0.05, "gain_a={gain_a}");

        // Decode thread queues Track B (gen 1) at frame 48_000 while PipeWire is still at frame 12_000.
        controls.push_boundary(TrackBoundary {
            at_frame: 48_000,
            b_offset: Duration::ZERO,
            track_id: "track-b".into(),
            format: fmt,
            duration: Some(Duration::from_secs(60)),
            loudness_gain_db: None,
            overlap_end_frame: 0,
            rt_gain_scheduled: false,
        });
        let ver_before = controls.loudness_version.load(Ordering::Acquire);

        // Track B (gen 1) decodes ahead and measures -20 LUFS (very quiet, wants +4 dB):
        // this MUST stay staged and MUST NOT affect Track A's audible gain or active measurement!
        controls.update_measurement(1, -20.0, 0.2, 5.0);
        assert_eq!(
            controls.loudness_version.load(Ordering::Acquire),
            ver_before
        );
        let (_, still_gain_a) = controls.effective_loudness();
        assert!(
            (still_gain_a - (-6.0)).abs() < 0.05,
            "Track B leaked into Track A gain: {still_gain_a}"
        );
        assert!((lock(&controls.measured).unwrap().integrated_lufs - (-10.0)).abs() < 0.01);

        // Once PipeWire crosses frame 48_000, Track B's staged measurement takes effect!
        controls.submitted.store(48_000, Ordering::Release);
        assert_eq!(controls.transition_seq(), 1);
        assert_eq!(controls.active_track_id().as_deref(), Some("track-b"));
        let (_, gain_b) = controls.effective_loudness();
        assert!(
            (gain_b - 4.0).abs() < 0.05,
            "Track B staged gain should activate at boundary: gain_b={gain_b}"
        );
        assert!((lock(&controls.measured).unwrap().integrated_lufs - (-20.0)).abs() < 0.01);
    }

    #[test]
    fn render_pcm_scheduled_applies_gain_at_exact_boundary_frame() {
        const CH: usize = 2;
        const STRIDE: usize = CH * size_of::<i32>();
        let (mut writer, mut reader) = RingBuffer::new(16 * CH);
        // 8 constant stereo frames at amplitude 100_000.
        let input = [100_000i32; 8 * CH];
        writer.push_entire_slice(&input).unwrap();

        // Start at 0 dB; schedule an exact -6.0206 dB (0.5x) snap at frame 4!
        let mut norm = GainNormalizer::new(48_000, true, 0.0);
        let mut vr = VocalReducer::new(48_000, SingAlongSettings::default());
        let mut pending = PendingGains::default();
        pending.push(ScheduledGain {
            at_frame: 4,
            gain_db: -6.020_6,
            snap: true,
        });
        let mut dst = [0u8; 8 * STRIDE];
        let written = render_pcm_scheduled(
            &mut reader,
            CH,
            0,
            &mut pending,
            &mut norm,
            &mut vr,
            &mut dst,
        );
        assert_eq!(written, 8);
        let samples: Vec<i32> = dst
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| i32::from_le_bytes(b))
            .collect();
        // Frames 0..4 stay at 100_000 (0 dB); frames 4..8 snap immediately to ~50_000 (-6.02 dB).
        for f in 0..4 {
            assert_eq!(samples[f * 2], 100_000, "pre-boundary frame {f}");
        }
        for f in 4..8 {
            assert!(
                (samples[f * 2] - 50_000).abs() <= 2,
                "post-boundary frame {f} = {}",
                samples[f * 2]
            );
        }
    }

    const QUANTUM: usize = 1024;

    /// Plays `source` in callbacks of [`QUANTUM`] frames, as the RT callback does. `before` runs
    /// ahead of each one.
    fn play_through(
        source: &[i32],
        channels: usize,
        pending: &mut PendingGains,
        normalizer: &mut GainNormalizer,
        vocal: &mut VocalReducer,
        eq: &mut EqFilter,
        mut before: impl FnMut(usize, &mut EqFilter, &mut VocalReducer),
    ) -> Vec<i32> {
        let (mut writer, mut reader) = RingBuffer::new(source.len());
        writer.push_entire_slice(source).unwrap();
        let stride = channels * size_of::<i32>();
        let mut played: Vec<i32> = Vec::new();
        let mut frames = 0;
        for callback in 0.. {
            before(callback, eq, vocal);
            let finished = reader.slots() / channels
                < vocal.frames_needed(eq.frames_needed(QUANTUM), channels);
            let mut dst = vec![0; QUANTUM * stride];
            let n = render_frames(
                &mut reader,
                channels,
                frames,
                finished,
                pending,
                normalizer,
                vocal,
                eq,
                &mut dst,
            );
            assert!(
                finished || n == QUANTUM,
                "callback {callback} came up short"
            );
            frames += n as u64;
            let samples = dst[..n * stride].as_chunks::<4>().0;
            played.extend(samples.iter().map(|&b| i32::from_le_bytes(b)));
            if reader.is_empty() && vocal.held_frames() == 0 && eq.held_frames() == 0 {
                break;
            }
        }
        played
    }

    #[test]
    fn with_every_effect_off_the_output_is_the_source_bit_for_bit() {
        // Vocals turned down, but Sing-Along itself is off.
        let off = SingAlongSettings {
            enabled: false,
            vocal_level: 0.0,
        };
        for rate in [44_100, 48_000, 88_200, 96_000, 176_400, 192_000] {
            for channels in [2usize, 6, 8] {
                let mut x = 0x9E37_79B9_7F4A_7C15_u64;
                let mut source: Vec<i32> = (0..rate as usize / 4 * channels)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x as i32
                    })
                    .collect();
                source[..4].copy_from_slice(&[i32::MIN, i32::MAX, -1, 1]);
                let played = play_through(
                    &source,
                    channels,
                    &mut PendingGains::default(),
                    &mut GainNormalizer::new(rate, false, -6.0),
                    &mut VocalReducer::new(rate, off),
                    &mut EqFilter::new(rate),
                    |_, _, vocal| vocal.set(off),
                );
                assert!(played == source, "{channels} channels at {rate} Hz");
            }
        }
    }

    #[test]
    fn switching_the_equalizer_live_neither_skips_nor_repeats_frames() {
        let loud = Equalizer {
            preamp_db: 0.0,
            bands_db: [7.0; 10],
        };
        for channels in [2usize, 6, 8] {
            let source: Vec<i32> = (0..48_000 * channels as i64)
                .map(|i| ((i * 7_919_993) % (1 << 32) - (1 << 31)) as i32)
                .collect();
            let mut eq = EqFilter::new(48_000);
            let played = play_through(
                &source,
                channels,
                &mut PendingGains::default(),
                &mut GainNormalizer::new(48_000, false, 0.0),
                &mut VocalReducer::new(48_000, SingAlongSettings::default()),
                &mut eq,
                |callback, eq, _| match callback {
                    4 => eq.set(Some(&loud)),
                    10 => eq.set(None),
                    _ => {}
                },
            );
            assert_eq!(played.len(), source.len());
            let differ = |&i: &usize| played[i] != source[i];
            let first = (0..source.len()).find(differ).unwrap() / channels;
            let last = (0..source.len()).rfind(differ).unwrap() / channels;
            assert!(first >= 4 * QUANTUM, "changed before it was on: {first}");
            assert!(
                (10 * QUANTUM..30 * QUANTUM).contains(&last),
                "exact again from frame {last}"
            );
            assert!(eq.is_bypassed());
        }
    }

    #[test]
    fn scheduled_gain_lands_on_its_frame_while_the_equalizer_reads_ahead() {
        let source = [100_000i32; 4096 * 2];
        let mut pending = PendingGains::default();
        pending.push(ScheduledGain {
            at_frame: 1500,
            gain_db: -6.020_6,
            snap: true,
        });
        let quieter = Equalizer {
            preamp_db: -6.020_6,
            ..Equalizer::default()
        };
        let played = play_through(
            &source,
            2,
            &mut pending,
            &mut GainNormalizer::new(48_000, true, 0.0),
            &mut VocalReducer::new(48_000, SingAlongSettings::default()),
            &mut EqFilter::with_settings(48_000, Some(&quieter)),
            |_, _, _| {},
        );
        assert_eq!(played.len(), source.len());
        for (frame, samples) in played.as_chunks::<2>().0.iter().enumerate() {
            let want = if frame < 1500 { 50_000 } else { 25_000 };
            assert!(
                samples.iter().all(|s| (s - want).abs() <= 2),
                "frame {frame}: {samples:?}"
            );
        }
    }

    #[test]
    fn sound_check_and_sing_along_feed_the_equalizer_without_clipping() {
        let dance = Equalizer {
            preamp_db: 0.0,
            bands_db: lyra_core::EqualizerPreset::Dance.bands(),
        };
        // A hot 60 Hz tone, wider than mono so Sing-Along stays on.
        let source: Vec<i32> = (0..48_000)
            .flat_map(|i| {
                let phase = 2.0 * std::f64::consts::PI * 60.0 * f64::from(i) / 48_000.0;
                [phase.sin(), phase.cos()].map(|x| (x * f64::from(i32::MAX)) as i32)
            })
            .collect();
        for gain_db in [-9.0, 0.0, 12.0] {
            let sing_along = SingAlongSettings {
                enabled: true,
                vocal_level: 0.2,
            };
            let played = play_through(
                &source,
                2,
                &mut PendingGains::default(),
                &mut GainNormalizer::new(48_000, true, gain_db),
                &mut VocalReducer::new(48_000, sing_along),
                &mut EqFilter::with_settings(48_000, Some(&dance)),
                |_, _, _| {},
            );
            assert_eq!(played.len(), source.len());
            let peak = played.iter().map(|s| s.unsigned_abs()).max().unwrap();
            let peak = f64::from(peak) / 2_147_483_648.0;
            assert!(peak <= crate::loudness::CEILING_LINEAR + 1e-8, "{peak}");
            assert!(peak > 0.7, "{gain_db} dB: only {peak}");
        }
    }
    #[test]
    fn live_sing_along_preserves_every_frame_and_drains_back_to_dry() {
        let settings = SingAlongSettings {
            enabled: true,
            vocal_level: 0.,
        };
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let mut vr = VocalReducer::new(rate, SingAlongSettings::default());
            let source: Vec<_> = (0..rate as i32 / 2 + 37)
                .flat_map(|i| {
                    let m = (200_000_000.
                        * (f64::from(i) * std::f64::consts::TAU * 500. / f64::from(rate)).cos())
                        as i32;
                    let s = 40_000_000 + i;
                    [m + s, m - s]
                })
                .collect();
            let played = play_through(
                &source,
                2,
                &mut PendingGains::default(),
                &mut GainNormalizer::new(rate, false, 0.),
                &mut vr,
                &mut EqFilter::new(rate),
                |callback, _, v| match callback {
                    1 | 7 => v.set(settings),
                    5 | 9 => v.set(SingAlongSettings::default()),
                    3 => v.set(SingAlongSettings {
                        vocal_level: 0.45,
                        ..settings
                    }),
                    _ => {}
                },
            );
            assert_eq!(played.len(), source.len());
            assert_eq!(played[..2 * QUANTUM], source[..2 * QUANTUM]);
            assert_ne!(
                played[6 * QUANTUM..8 * QUANTUM],
                source[6 * QUANTUM..8 * QUANTUM]
            );
            assert_eq!(played[played.len() - 200..], source[source.len() - 200..]);
            assert!(!vr.buffering());
            for (i, &[l, r]) in played.as_chunks::<2>().0.iter().enumerate() {
                assert_eq!(l - r, 2 * (40_000_000 + i as i32), "{rate} Hz frame {i}");
                if i > 0 {
                    assert!(
                        (l - played[2 * i - 2]).abs() < 20_000_000,
                        "jump at {rate} Hz frame {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn scheduled_gain_and_partial_final_hop_with_both_processors() {
        let settings = SingAlongSettings {
            enabled: true,
            vocal_level: 0.,
        };
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let boundary = rate as usize / 12 + 11;
            for len in [1, 57, boundary + 2031] {
                let source = [100_000, -100_000].repeat(len);
                let mut pending = PendingGains::default();
                pending.push(ScheduledGain {
                    at_frame: boundary as u64,
                    gain_db: -6.020_6,
                    snap: true,
                });
                let quieter = Equalizer {
                    preamp_db: -6.020_6,
                    ..Equalizer::default()
                };
                let played = play_through(
                    &source,
                    2,
                    &mut pending,
                    &mut GainNormalizer::new(rate, true, 0.),
                    &mut VocalReducer::new(rate, settings),
                    &mut EqFilter::with_settings(rate, Some(&quieter)),
                    |_, _, _| {},
                );
                assert_eq!(played.len(), source.len());
                for (i, &[l, r]) in played.as_chunks::<2>().0.iter().enumerate() {
                    let want = if i < boundary { 50_000 } else { 25_000 };
                    assert!(
                        (l - want).abs() <= 2 && (r + want).abs() <= 2,
                        "{rate} Hz frame {i}: {l}, {r}"
                    );
                }
            }
        }
    }
}
