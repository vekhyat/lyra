//! Playback through PipeWire.

use super::{
    FeedSync, Interrupted, PendingGains, RenderState, ResetOnDrop, RtState, ScheduledGain, TIMEOUT,
    latency_frames,
};
use crate::{Controls, EqFilter, Error, Output, Result, VocalReducer, devices, lock, rates};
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
use rtrb::Consumer;
use spa::{
    param::audio::{AudioFormat, AudioInfoRaw},
    pod::{Object, Pod, Property, PropertyFlags, Value, ValueArray, serialize::PodSerializer},
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    io::Cursor,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const NODE_NAME: &str = "lyra.audio";
const HOLD_TIMEOUT: Duration = Duration::from_millis(250);

const ERR_NONE: u8 = 0;
const ERR_FORMAT: u8 = 1;
const ERR_CLOCK: u8 = 2;
const ERR_PLANE: u8 = 3;
const ERR_UNMAPPED: u8 = 4;

/// Wakes the output loop for a control change.
pub(crate) struct Waker(pw::channel::Sender<()>);

impl Waker {
    pub(crate) fn wake(&self) {
        let _ = self.0.send(());
    }
}

/// What PipeWire's callbacks tell the control loop.
#[derive(Default)]
struct Status {
    drained: AtomicBool,
    /// The first `ERR_*` that came up.
    error: AtomicU8,
}

impl Status {
    fn set_error(&self, code: u8) {
        let _ = self
            .error
            .compare_exchange(ERR_NONE, code, Ordering::Release, Ordering::Relaxed);
    }
}

fn error_message(code: u8) -> Option<&'static str> {
    match code {
        ERR_FORMAT => Some("unexpected negotiated PCM format"),
        ERR_CLOCK => Some("graph rate differs from the source rate"),
        ERR_PLANE => Some("missing output plane"),
        ERR_UNMAPPED => Some("unmapped output buffer"),
        _ => None,
    }
}

fn write_chunk(data: &mut spa::buffer::Data, stride: usize, chunk_size: u32) {
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = stride as i32;
    *chunk.size_mut() = chunk_size;
}

/// Ensures the stream disconnects (stopping RT callbacks) before its listeners drop.
struct DisconnectGuard<'a, 'b>(&'a StreamBox<'b>);

impl Drop for DisconnectGuard<'_, '_> {
    fn drop(&mut self) {
        let _ = self.0.disconnect();
    }
}

/// Direct playback destinations only. Recording clients and monitor taps
/// are not sinks, and both stereo links normally share a single sink.
#[derive(Default)]
struct Routes {
    target: Option<String>,
    devices: Rc<devices::Found>,
    unlinking: HashSet<u32>,
    links: HashMap<u32, (u32, u32)>,
}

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
    *lock(&controls.waker) = Some(Waker(wake_tx));
    let _wake_guard = ResetOnDrop(&controls.waker);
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
    let (rt_state, mut settings, returned) = RtState::new(
        rate,
        ch,
        reader,
        gain_sched_rx,
        pending_gains,
        vocal_reducer,
        eq,
        sync,
        controls,
    );
    let shared = rt_state.shared.clone();
    let status = Arc::new(Status::default());

    // Main-loop listener only: param_changed and drained run on this thread.
    let _ctrl_listener = stream
        .add_local_listener_with_user_data(status.clone())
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
    let problem = status.clone();
    let _rt_listener = stream
        .add_local_listener_with_user_data(rt_state)
        .process(move |stream, rt| {
            let s = &problem;
            if rt.shared.ended.load(Ordering::Acquire)
                || s.error.load(Ordering::Acquire) != ERR_NONE
            {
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
            rt.fill(&mut dst[..n * stride]);
            write_chunk(data, stride, chunk_size);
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
                let bytes = props_pod(crate::volume_gain(want), ch)?;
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
        settings.sync(controls);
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
        if let Some(err) = error_message(status.error.load(Ordering::Acquire)) {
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
        if status.drained.load(Ordering::Acquire) {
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
