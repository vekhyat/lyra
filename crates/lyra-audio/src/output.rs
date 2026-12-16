use crate::{Controls, Decoder, EqFilter, Equalizer, Error, Output, Result, volume};
use pipewire as pw;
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
use spa::{
    param::audio::{AudioFormat, AudioInfoRaw},
    pod::{Pod, Value, serialize::PodSerializer},
};
use std::{
    cell::{Cell, RefCell},
    io::Cursor,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const STRIDE: usize = 2 * size_of::<i32>();
const TIMEOUT: Duration = Duration::from_secs(5);
const NODE_NAME: &str = "lyra.audio";
const HOLD_TIMEOUT: Duration = Duration::from_millis(250);
/// Ring buffer capacity in seconds: absorbs FairPlay key opens, fMP4 fragment
/// decryption bursts, and transient CDN jitter while keeping startup instant.
const BUFFER_SECONDS: usize = 4;

const ERR_NONE: u8 = 0;
const ERR_FORMAT: u8 = 1;
const ERR_CLOCK: u8 = 2;
const ERR_PLANE: u8 = 3;
const ERR_UNMAPPED: u8 = 4;

fn error_message(code: u8) -> Option<&'static str> {
    match code {
        ERR_FORMAT => Some("unexpected negotiated PCM format"),
        ERR_CLOCK => Some("graph rate differs from the source rate"),
        ERR_PLANE => Some("missing output plane"),
        ERR_UNMAPPED => Some("unmapped output buffer"),
        _ => None,
    }
}

/// Target ~21 ms per PipeWire quantum at every sample rate so 96/192 kHz streams
/// do not default to 2–5 ms quantums and stutter under UI or OS load.
fn latency_frames(rate: u32) -> u32 {
    if rate > 96_000 {
        4096
    } else if rate > 48_000 {
        2048
    } else {
        1024
    }
}

pub(super) fn play(mut decoder: Decoder, output: Output, controls: &Controls) -> Result<()> {
    // Samples of a new rate that arrived with the switch to it (see `Fed::Rate`).
    let mut carry = Vec::new();
    let mut first = true;
    loop {
        let rate = decoder.format().rate;
        let (fed, result) = play_at_rate(decoder, carry, first, output.clone(), controls, rate);
        match fed? {
            Fed::End => return result,
            // A handoff brought another rate: drain this stream, then open one at the new rate.
            Fed::Rate(next, samples) => {
                result?;
                if controls.stopped.load(Ordering::Acquire) {
                    return Ok(());
                }
                let next_rate = next.format().rate;
                log::info!("lyra-audio: reopening the output at {next_rate} Hz (was {rate} Hz)");
                controls.next_segment(next_rate);
                decoder = next;
                carry = samples;
                first = false;
            }
        }
    }
}

/// How a feed ended.
enum Fed {
    /// The track ended, or playback stopped.
    End,
    /// The decoder moved to another rate. Its first block at that rate comes along.
    Rate(Decoder, Vec<[i32; 2]>),
}

/// Plays `decoder` at `rate` until the track ends or a handoff changes the rate.
fn play_at_rate(
    decoder: Decoder,
    carry: Vec<[i32; 2]>,
    first: bool,
    output: Output,
    controls: &Controls,
    rate: u32,
) -> (Result<Fed>, Result<()>) {
    // Four seconds of stereo frames, independent of track duration. Using stereo
    // frames as the element type guarantees frame alignment on every transfer.
    let (writer, reader) = RingBuffer::<[i32; 2]>::new(rate as usize * BUFFER_SECONDS);
    let done = Arc::new(AtomicBool::new(false));
    thread::scope(|scope| {
        let finished = done.clone();
        let (ready, start) = std::sync::mpsc::channel();
        let worker = match thread::Builder::new()
            .name("lyra-decode".into())
            // Streamed packets decrypt on this thread inside FairPlay's native code.
            .stack_size(lyra_fairplay::FFI_STACK_SIZE)
            .spawn_scoped(scope, move || {
                let result = feed(decoder, writer, controls, carry, first, rate, ready);
                finished.store(true, Ordering::Release);
                result
            }) {
            Ok(worker) => worker,
            Err(e) => return (Err(e.into()), Ok(())),
        };
        // A short track, error or panic drops the sender before reaching
        // prefill. In that case render whatever the decoder did produce.
        let _ = start.recv();
        let result = if controls.stopped.load(Ordering::Acquire) || reader.is_empty() {
            drop(reader);
            Ok(())
        } else {
            render(rate, output, reader, done, controls)
        };
        // The consumer is gone. Wake a full-ring producer immediately on skip.
        worker.thread().unpark();
        let fed = worker.join().map_err(|_| Error::Worker).and_then(|r| r);
        (fed, result)
    })
}

fn feed(
    mut decoder: Decoder,
    mut writer: Producer<[i32; 2]>,
    controls: &Controls,
    carry: Vec<[i32; 2]>,
    first: bool,
    rate: u32,
    ready: std::sync::mpsc::Sender<()>,
) -> Result<Fed> {
    let mut any = !first;
    let mut prefill = Prefill {
        left: (rate as usize / 8).max(1),
        ready,
    };
    if !push(&mut writer, &carry, controls, &mut prefill) {
        return Ok(Fed::End);
    }
    while let Some(block) = decoder.next_pcm()? {
        any = true;
        if block.rate != rate {
            let samples = block.samples.as_chunks::<2>().0.to_vec();
            return Ok(Fed::Rate(decoder, samples));
        }
        if !push(
            &mut writer,
            block.samples.as_chunks::<2>().0,
            controls,
            &mut prefill,
        ) {
            return Ok(Fed::End);
        }
    }
    if !any {
        return Err(Error::Source("empty audio track"));
    }
    Ok(Fed::End)
}

/// Wake the output worker once 125 ms of PCM is ready. Nothing in the
/// realtime callback touches this channel.
struct Prefill {
    left: usize,
    ready: std::sync::mpsc::Sender<()>,
}

/// Pushes every frame, waiting for room. False once playback stopped.
fn push(
    writer: &mut Producer<[i32; 2]>,
    frames: &[[i32; 2]],
    controls: &Controls,
    prefill: &mut Prefill,
) -> bool {
    let mut remaining = frames;
    while !remaining.is_empty() {
        if controls.stopped.load(Ordering::Acquire) || writer.is_abandoned() {
            return false;
        }
        let before = remaining.len();
        (_, remaining) = writer.push_partial_slice(remaining);
        if prefill.left > 0 {
            prefill.left = prefill.left.saturating_sub(before - remaining.len());
            if prefill.left == 0 {
                let _ = prefill.ready.send(());
            }
        }
        if !remaining.is_empty() {
            // With four seconds queued we can refill in batches. A paused
            // stream consumes nothing, and resume starts with the ring full.
            let ms = if controls.paused.load(Ordering::Acquire) {
                200
            } else {
                40
            };
            thread::park_timeout(Duration::from_millis(ms));
        }
    }
    true
}

/// Lock-free state shared between PipeWire's RT process thread and the control loop.
struct RenderState {
    frames: AtomicU64,
    ended: AtomicBool,
    drained: AtomicBool,
    error: AtomicU8,
    /// Output silence without consuming source frames (pausing).
    hold: AtomicBool,
    /// Silent buffers queued since `hold` was set.
    held: AtomicU32,
    underruns: AtomicU32,
    done: Arc<AtomicBool>,
}

impl RenderState {
    fn new(done: Arc<AtomicBool>) -> Self {
        Self {
            frames: AtomicU64::new(0),
            ended: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            error: AtomicU8::new(ERR_NONE),
            hold: AtomicBool::new(false),
            held: AtomicU32::new(0),
            underruns: AtomicU32::new(0),
            done,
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
        let submitted = controls.submitted.swap(frames, Ordering::Relaxed) != frames;
        submitted || filled_silence
    }
}

/// Owned exclusively by the RT `process` callback listener.
struct RtState {
    reader: Consumer<[i32; 2]>,
    eq_rx: Consumer<Option<Equalizer>>,
    eq: EqFilter,
    shared: Arc<RenderState>,
}

/// Ensures the stream disconnects (stopping RT callbacks) before its listeners drop.
struct DisconnectGuard<'a, 'b>(&'a StreamBox<'b>);

impl Drop for DisconnectGuard<'_, '_> {
    fn drop(&mut self) {
        let _ = self.0.disconnect();
    }
}

fn render(
    rate: u32,
    output: Output,
    reader: Consumer<[i32; 2]>,
    done: Arc<AtomicBool>,
    controls: &Controls,
) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    // Separate PipeWire client for setting Props on our own node: calling
    // node.set_param on our own client-node over the same core marks that client
    // busy until the client-node replies over the same socket, deadlocking after
    // the first live update.
    let ctrl_core = context.connect_rc(None)?;
    let strict_rate = output.strict_rate || output.exclusive;
    let mut props = properties! {
        "application.name" => "Lyra",
        "node.name" => NODE_NAME,
        "media.type" => "Audio",
        "media.category" => "Playback",
        "media.role" => "Music",
        "node.rate" => format!("1/{rate}"),
        "node.latency" => format!("{}/{rate}", latency_frames(rate)),
        "stream.dont-remix" => "true",
        // The player owns the stream volume; a session manager must not
        // restore an older one over it.
        "state.restore-props" => "false",
    };
    if strict_rate {
        props.insert("resample.disable", "true");
    }
    if let Some(target) = output.target {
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
        | StreamFlags::DONT_RECONNECT
        | StreamFlags::INACTIVE
        | StreamFlags::RT_PROCESS;
    if output.exclusive {
        flags |= StreamFlags::EXCLUSIVE;
        props.insert("node.exclusive", "true");
        props.insert("node.dont-move", "true");
    }
    let stream = StreamBox::new(&core, "Lyra", props)?;
    let mut eq_seen = controls.equalizer_version.load(Ordering::Acquire);
    let mut eq = EqFilter::new(rate);
    eq.set(controls.equalizer().as_ref());
    let (mut eq_tx, eq_rx) = RingBuffer::<Option<Equalizer>>::new(16);

    let shared = Arc::new(RenderState::new(done));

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
                    || fmt.channels() != 2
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
    let rt_state = RtState {
        reader,
        eq_rx,
        eq,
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
            let capacity = dst.len() / STRIDE;
            let n = if requested == 0 {
                capacity
            } else {
                requested.min(capacity)
            };
            let chunk_size = (n * STRIDE) as u32;
            // Apply any queued live EQ updates before writing samples.
            let mut latest_eq = None;
            while let Ok(next_eq) = rt.eq_rx.pop() {
                latest_eq = Some(next_eq);
            }
            if let Some(next_eq) = latest_eq {
                rt.eq.set(next_eq.as_ref());
            }
            if s.hold.load(Ordering::Acquire) {
                // Pausing: PipeWire drops the buffers still queued when the
                // stream goes inactive, so let those be silence.
                dst[..n * STRIDE].fill(0);
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = STRIDE as i32;
                *chunk.size_mut() = chunk_size;
                s.held.fetch_add(1, Ordering::Release);
                return;
            }
            let available = rt.reader.slots();
            let finished = s.done.load(Ordering::Acquire);
            if available < n && !finished {
                // Transient decoder/network stall: output silence without consuming
                // a partial quantum so we do not glitch mid-buffer or abort the track.
                dst[..n * STRIDE].fill(0);
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = STRIDE as i32;
                *chunk.size_mut() = chunk_size;
                s.underruns.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let written_frames = render_pcm(&mut rt.reader, &mut rt.eq, &mut dst[..n * STRIDE]);
            // PipeWire can defer a short final chunk by a whole graph cycle.
            // Complete the last quantum with silence, outside the source frames.
            dst[written_frames * STRIDE..n * STRIDE].fill(0);
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = STRIDE as i32;
            *chunk.size_mut() = chunk_size;
            s.frames.fetch_add(written_frames as u64, Ordering::Release);
            if s.done.load(Ordering::Acquire) && rt.reader.is_empty() {
                s.ended.store(true, Ordering::Release);
            }
        })
        .register()?;

    // Our own node, found via ctrl_core's registry, takes the volume as a Props
    // param: pipewire-rs 0.10.1's Stream::set_control omits the variadic terminator.
    let registry = ctrl_core.get_registry_rc()?;
    let nodes: Rc<RefCell<Vec<GlobalObject<PropertiesBox>>>> = Rc::default();
    let found = nodes.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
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

    let bytes = format_pod(rate)?;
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
    let mut last_progress = Instant::now();
    let mut active = false;
    let mut hold_since = Instant::now();
    let mut draining = false;
    let mut underruns_seen = 0u32;
    loop {
        if controls.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        if node.is_none() {
            let id = stream.node_id();
            if let Some(global) = nodes.borrow().iter().find(|g| g.id == id) {
                node = Some(registry.bind::<Node, _>(global)?);
            }
        }
        if let Some(node) = &node {
            let want = controls.volume();
            if volume_applied != Some(want) {
                let bytes = volume::props_pod(crate::volume_gain(want))?;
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
        }
        let version = controls.equalizer_version.load(Ordering::Acquire);
        if version != eq_seen && eq_tx.push(controls.equalizer()).is_ok() {
            eq_seen = version;
        }
        let play = ready && !controls.paused.load(Ordering::Acquire);
        if !draining {
            if play {
                shared.hold.store(false, Ordering::Release);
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
        if mainloop
            .loop_()
            .iterate(Timeout::Finite(Duration::from_millis(20)))
            < 0
        {
            return Err(Error::Output("PipeWire loop failed".into()));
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
            return Ok(());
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

fn render_pcm(reader: &mut Consumer<[i32; 2]>, eq: &mut EqFilter, dst: &mut [u8]) -> usize {
    let count = reader.slots().min(dst.len() / STRIDE);
    let Ok(chunk) = reader.read_chunk(count) else {
        return 0;
    };
    let (first, second) = chunk.as_slices();
    let eq_active = !eq.is_bypassed();
    let (head, tail) = dst[..count * STRIDE].split_at_mut(first.len() * STRIDE);
    for (frames, output) in [(first, head), (second, tail)] {
        for (&frame, slot) in frames.iter().zip(output.as_chunks_mut::<STRIDE>().0) {
            let mut frame = frame;
            if eq_active {
                eq.process(&mut frame);
            }
            let word = u64::from(frame[0] as u32) | (u64::from(frame[1] as u32) << 32);
            *slot = word.to_le_bytes();
        }
    }
    chunk.commit_all();
    count
}

fn format_pod(rate: u32) -> Result<Vec<u8>> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::S32LE);
    info.set_rate(rate);
    info.set_channels(2);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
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
    fn prefill_signals_once_even_when_a_block_is_larger_than_the_ring() {
        let (mut writer, mut reader) = RingBuffer::new(4);
        let (ready, start) = std::sync::mpsc::channel();
        let controls = Controls::new(&Output::default());
        let mut prefill = Prefill { left: 3, ready };
        assert!(push(&mut writer, &[[1; 2]; 2], &controls, &mut prefill));
        assert!(start.try_recv().is_err());
        thread::scope(|scope| {
            let worker = scope.spawn(|| push(&mut writer, &[[2; 2]; 5], &controls, &mut prefill));
            let signalled = start.recv_timeout(Duration::from_secs(2)).is_ok();
            reader.read_chunk(4).unwrap().commit_all();
            worker.thread().unpark();
            assert!(worker.join().unwrap());
            assert!(signalled);
        });
        assert_eq!(reader.slots(), 3);
        assert!(start.try_recv().is_err());
    }

    #[test]
    fn render_pcm_preserves_channel_order_through_ring_wrap() {
        let input = [[i32::MIN, 11], [27, i32::MAX], [0, -57], [-81, 1]];
        let settings = Equalizer {
            preamp_db: -3.0,
            bands_db: [6.0; 10],
        };
        for active in [false, true] {
            let (mut writer, mut reader) = RingBuffer::new(5);
            writer.push_entire_slice(&[[0; 2]; 2]).unwrap();
            reader.read_chunk(2).unwrap().commit_all();
            writer.push_entire_slice(&input).unwrap();

            let mut eq = EqFilter::new(192_000);
            eq.set(active.then_some(&settings));
            let mut reference = EqFilter::new(192_000);
            reference.set(active.then_some(&settings));
            let mut expected = input;
            reference.process(expected.as_flattened_mut());
            let mut output = [0xaa; 5 * STRIDE];

            assert_eq!(render_pcm(&mut reader, &mut eq, &mut output), 4);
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
    #[ignore = "release microbenchmark"]
    fn render_throughput() {
        const FRAMES: usize = 4096;
        const ITERATIONS: usize = 2_000;
        let input = [[123_456, -654_321]; FRAMES];
        let mut dst = [0; FRAMES * STRIDE];
        let (mut writer, mut reader) = RingBuffer::new(FRAMES + 31);
        let mut eq = EqFilter::new(192_000);
        for active in [false, true] {
            let settings = Equalizer {
                preamp_db: -6.0,
                bands_db: [3.0; 10],
            };
            eq.set(active.then_some(&settings));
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
                        .push_entire_slice(std::hint::black_box(&input))
                        .unwrap();
                    let n = render_pcm(&mut reader, &mut eq, &mut dst);
                    assert_eq!(n, FRAMES);
                    std::hint::black_box(&dst);
                }
                *elapsed = (cpu_ns() - start) as f64 / (1000 * ITERATIONS) as f64;
            }
            result.sort_by(f64::total_cmp);
            println!("render 4096 frames (EQ {active}): {:.2} us CPU", result[2]);
        }
    }

    #[test]
    fn outputting_silence_during_starvation_keeps_the_device_alive() {
        let controls = Controls::new(&Output::default());
        let render = RenderState::new(Arc::new(AtomicBool::new(false)));
        let mut underruns = 0;
        assert!(!render.report_progress(&controls, &mut underruns, 48_000));
        for n in 1..=3 {
            render.underruns.store(n, Ordering::Relaxed);
            assert!(render.report_progress(&controls, &mut underruns, 48_000));
            assert_eq!(controls.submitted.load(Ordering::Relaxed), 0);
        }
        assert!(!render.report_progress(&controls, &mut underruns, 48_000));
    }
}
