//! Read-only discovery of PipeWire sinks, shared by listing and playback.

use crate::{Error, Result, lock};
use pipewire as pw;
use pw::{
    device::{Device, DeviceListener},
    loop_::Timeout,
    metadata::{Metadata, MetadataListener},
    node::{Node, NodeListener},
    registry::GlobalObject,
    spa::{
        param::ParamType,
        pod::{Pod, Value, ValueArray, deserialize::PodDeserializer},
        utils::Id,
    },
    types::ObjectType,
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::{
        Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(3);
const WATCHER_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

static DEVICE_CACHE: Mutex<Option<(Instant, Vec<OutputDevice>)>> = Mutex::new(None);
static CACHE_EPOCH: AtomicU64 = AtomicU64::new(0);

struct FetchState {
    in_flight: bool,
    generation: u64,
    last_error: Option<String>,
}

static FETCH_STATE: Mutex<FetchState> = Mutex::new(FetchState {
    in_flight: false,
    generation: 0,
    last_error: None,
});
static FETCH_CONDVAR: Condvar = Condvar::new();

pub(crate) fn invalidate_cache() {
    let mut guard = lock(&DEVICE_CACHE);
    *guard = None;
    CACHE_EPOCH.fetch_add(1, Ordering::AcqRel);
}

fn publish_cache(devices: Vec<OutputDevice>) -> u64 {
    let mut guard = lock(&DEVICE_CACHE);
    let epoch = CACHE_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
    *guard = Some((Instant::now(), devices));
    epoch
}

fn refresh_cache_if_epoch(expected_epoch: u64) -> bool {
    let mut guard = lock(&DEVICE_CACHE);
    if CACHE_EPOCH.load(Ordering::Acquire) != expected_epoch {
        return false;
    }
    if let Some((at, _)) = guard.as_mut() {
        *at = Instant::now();
        true
    } else {
        false
    }
}

fn cached_or_fetch(
    max_age: Duration,
    fetch: impl FnOnce() -> Result<Vec<OutputDevice>>,
) -> Result<Vec<OutputDevice>> {
    if !max_age.is_zero()
        && let Some((at, devices)) = lock(&DEVICE_CACHE).as_ref()
        && at.elapsed() <= max_age
    {
        return Ok(devices.clone());
    }

    let mut fetch = Some(fetch);
    loop {
        let mut state = lock(&FETCH_STATE);
        if !max_age.is_zero()
            && let Some((at, devices)) = lock(&DEVICE_CACHE).as_ref()
            && at.elapsed() <= max_age
        {
            return Ok(devices.clone());
        }
        if state.in_flight {
            let target_gen = state.generation;
            while state.in_flight && state.generation == target_gen {
                state = FETCH_CONDVAR.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if let Some(err) = state.last_error.clone() {
                return Err(Error::Output(err));
            }
            if let Some((at, devices)) = lock(&DEVICE_CACHE).as_ref()
                && (max_age.is_zero() || at.elapsed() <= max_age)
            {
                return Ok(devices.clone());
            }
            continue;
        }

        state.in_flight = true;
        state.last_error = None;
        drop(state);

        struct FetchGuard {
            finished: bool,
        }
        impl Drop for FetchGuard {
            fn drop(&mut self) {
                if !self.finished {
                    let mut state = lock(&FETCH_STATE);
                    state.in_flight = false;
                    state.generation = state.generation.wrapping_add(1);
                    state.last_error = Some("PipeWire device discovery panicked".into());
                    FETCH_CONDVAR.notify_all();
                }
            }
        }

        let mut guard = FetchGuard { finished: false };
        let result = fetch.take().expect("leader invokes fetch once")();
        {
            let mut state = lock(&FETCH_STATE);
            state.in_flight = false;
            state.generation = state.generation.wrapping_add(1);
            state.last_error = result.as_ref().err().map(ToString::to_string);
            guard.finished = true;
            FETCH_CONDVAR.notify_all();
        }
        return result;
    }
}

/// Returns the most recent [`output_devices`] snapshot when younger than `max_age`,
/// otherwise queries PipeWire freshly and refreshes the snapshot. Concurrent cold misses
/// coalesce onto a single PipeWire round trip instead of opening redundant connections.
pub fn output_devices_cached(max_age: Duration) -> Result<Vec<OutputDevice>> {
    cached_or_fetch(max_age, output_devices)
}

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

/// The node and card properties a sink's name, kind and availability come from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SinkProps {
    serial: Option<String>,
    node_name: String,
    description: String,
    nick: Option<String>,
    /// The port, e.g. "Speaker" or "HDMI / DisplayPort 3 Output".
    profile_description: Option<String>,
    /// The card's registry id, and the sink's index among the card's routes' devices.
    device_id: Option<u32>,
    profile_device: Option<i32>,
    bus: Option<String>,
    api: Option<String>,
    form_factor: Option<String>,
    channels: Option<u8>,
    position: Option<String>,
}

/// Card properties sinks inherit when their own node lacks them.
#[derive(Clone, Debug, Default)]
struct CardProps {
    description: Option<String>,
    bus: Option<String>,
    api: Option<String>,
    form_factor: Option<String>,
}

#[derive(Default)]
pub(super) struct Found {
    /// By registry id, in announcement order. Filled from the registry, then from each
    /// node's full info: the registry leaves out the port and bus.
    sinks: RefCell<Vec<(u32, SinkProps)>>,
    nodes: RefCell<HashMap<u32, (Node, NodeListener)>>,
    cards: RefCell<HashMap<u32, CardProps>>,
    ports: RefCell<Ports>,
    playing: Cell<Option<u32>>,
    on_loss: Option<Box<dyn Fn(String)>>,
    devices: RefCell<HashMap<u32, (Device, DeviceListener)>>,
    metadata: RefCell<HashMap<u32, (Metadata, MetadataListener)>>,
    default_sink: RefCell<Option<String>>,
    configured_sink: RefCell<Option<String>>,
    synced: Cell<Option<i32>>,
    dirty: Cell<bool>,
    publish_ready: Cell<bool>,
    published_epoch: Cell<u64>,
    last_published: Cell<Option<Instant>>,
}

/// Lists PipeWire `Audio/Sink` nodes, sorted by name. Connects to the PipeWire daemon of the
/// current session and only reads the registry, the "default" metadata and the cards' routes;
/// it never changes the graph. Blocks for one or two server round trips (normally a few
/// milliseconds, at most 3 s).
pub fn output_devices() -> Result<Vec<OutputDevice>> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let found = Rc::new(Found::default());

    let weak = registry.downgrade();
    let state = found.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| on_global(global, &state, &weak))
        .register();
    let state = found.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE {
                state.synced.set(Some(seq.seq()));
            }
        })
        .register();

    // The first round trip delivers every global (and binds the sinks, cards and metadata);
    // the second delivers the sinks' full properties, the cards' routes and the metadata.
    let deadline = Instant::now() + TIMEOUT;
    for _ in 0..2 {
        let pending = core.sync(0)?.seq();
        while found.synced.get() != Some(pending) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Output("PipeWire did not answer".into()));
            }
            if mainloop.loop_().iterate(Timeout::Finite(left)) < 0 {
                return Err(Error::Output("PipeWire loop failed".into()));
            }
        }
    }

    let devices = found.snapshot();
    // Drop proxies before the core they were created on.
    found.nodes.borrow_mut().clear();
    found.devices.borrow_mut().clear();
    found.metadata.borrow_mut().clear();
    publish_cache(devices.clone());
    Ok(devices)
}

impl Found {
    pub(super) fn watching(on_loss: impl Fn(String) + 'static) -> Self {
        Self {
            on_loss: Some(Box::new(on_loss)),
            ..Self::default()
        }
    }

    pub(super) fn playing(&self, id: u32) {
        self.playing.set(Some(id));
    }

    #[inline]
    fn mark_dirty(&self) {
        self.dirty.set(true);
    }

    pub(super) fn snapshot(&self) -> Vec<OutputDevice> {
        let default = self
            .default_sink
            .borrow()
            .clone()
            .or_else(|| self.configured_sink.borrow().clone());
        let cards = self.cards.borrow();
        let sinks = self.sinks.borrow();
        let unplugged = self.ports.borrow().unplugged();
        describe(
            sinks.iter().map(|(_, s)| s),
            &cards,
            &unplugged,
            default.as_deref(),
        )
    }

    fn publish_now(&self) {
        let epoch = publish_cache(self.snapshot());
        self.published_epoch.set(epoch);
        self.last_published.set(Some(Instant::now()));
        self.dirty.set(false);
    }

    /// Marks initial PipeWire discovery complete and publishes the live watcher's first full
    /// snapshot into `DEVICE_CACHE`.
    pub(super) fn enable_cache_publishing(&self) {
        self.publish_ready.set(true);
        self.publish_now();
    }

    /// Publishes a fresh snapshot whenever globals, routes, or defaults changed, or refreshes the
    /// snapshot's timestamp while the live watcher remains synced with PipeWire.
    pub(super) fn sync_cache(&self) {
        if !self.publish_ready.get() {
            return;
        }
        if self.dirty.get() {
            self.publish_now();
            return;
        }
        if self
            .last_published
            .get()
            .is_none_or(|at| at.elapsed() >= WATCHER_REFRESH_INTERVAL)
        {
            if refresh_cache_if_epoch(self.published_epoch.get()) {
                self.last_published.set(Some(Instant::now()));
            } else {
                self.publish_now();
            }
        }
    }

    fn lost(&self, sink: &SinkProps, port: Option<&str>) {
        self.publish_ready.set(false);
        if let Some(report) = &self.on_loss {
            let cards = self.cards.borrow();
            let card = sink.device_id.and_then(|id| cards.get(&id));
            report(
                port.map(str::to_owned)
                    .unwrap_or_else(|| friendly_name(sink, card)),
            );
        }
    }

    fn update_port(&self, card: u32, kind: ParamType, port: Port) {
        let mut ports = self.ports.borrow_mut();
        let playing = self.playing.get();
        let sinks = self.sinks.borrow();
        let sink = sinks
            .iter()
            .find(|(id, s)| Some(*id) == playing && s.device_id == Some(card));
        let device = sink.and_then(|(_, s)| s.profile_device);
        let lost = ports.update(card, kind, port, device);
        self.mark_dirty();
        if let Some(lost) = lost
            && let Some((_, sink)) = sink
        {
            self.lost(sink, lost.label.as_deref().filter(|_| lost.headphones));
        }
    }

    pub(super) fn selected(&self, target: Option<&str>) -> Option<u32> {
        let default = self.default_sink.borrow();
        let name = target.or(default.as_deref())?;
        self.sinks.borrow().iter().find_map(|(id, sink)| {
            (sink.node_name == name || sink.serial.as_deref() == target && target.is_some())
                .then_some(*id)
        })
    }

    pub(super) fn is_sink(&self, id: u32) -> bool {
        self.sinks.borrow().iter().any(|(i, _)| *i == id)
    }

    pub(super) fn remove(&self, id: u32) {
        let mut changed = false;
        if self.playing.get() == Some(id)
            && let Some((_, sink)) = self.sinks.borrow().iter().find(|(i, _)| *i == id)
        {
            self.lost(sink, None);
        }
        {
            let mut sinks = self.sinks.borrow_mut();
            let before = sinks.len();
            sinks.retain(|(i, _)| *i != id);
            changed |= sinks.len() != before;
        }
        changed |= self.nodes.borrow_mut().remove(&id).is_some();
        changed |= self.cards.borrow_mut().remove(&id).is_some();
        if self.devices.borrow_mut().remove(&id).is_some() {
            let mut ports = self.ports.borrow_mut();
            ports.all.retain(|(card, _), _| *card != id);
            ports.active.retain(|(card, _), _| *card != id);
            changed = true;
        }
        if self.metadata.borrow_mut().remove(&id).is_some() {
            self.default_sink.take();
            self.configured_sink.take();
            changed = true;
        }
        if changed {
            self.mark_dirty();
        }
    }
}

fn prop(props: &pw::spa::utils::dict::DictRef, key: &str) -> Option<String> {
    props
        .get(key)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn bind_global<T: pw::proxy::ProxyT>(
    global: &GlobalObject<&pw::spa::utils::dict::DictRef>,
    registry: &pw::registry::RegistryWeak,
) -> Option<T> {
    registry.upgrade()?.bind::<T, _>(global).ok()
}

pub(super) fn on_global(
    global: &GlobalObject<&pw::spa::utils::dict::DictRef>,
    found: &Rc<Found>,
    registry: &pw::registry::RegistryWeak,
) {
    let Some(props) = global.props else { return };
    let state = Rc::downgrade(found);
    match global.type_ {
        ObjectType::Node if props.get("media.class") == Some("Audio/Sink") => {
            let Some(node_name) = prop(props, "node.name") else {
                return;
            };
            let mut sink = SinkProps {
                serial: prop(props, "object.serial"),
                description: node_name.clone(),
                node_name,
                ..SinkProps::default()
            };
            fill_sink(&mut sink, props);
            found.sinks.borrow_mut().push((global.id, sink));
            found.mark_dirty();
            let Some(node) = bind_global::<Node>(global, registry) else {
                return;
            };
            let id = global.id;
            let listener = node
                .add_listener_local()
                .info(move |info| {
                    let (Some(state), Some(props)) = (state.upgrade(), info.props()) else {
                        return;
                    };
                    if let Some((_, sink)) =
                        state.sinks.borrow_mut().iter_mut().find(|(i, _)| *i == id)
                    {
                        fill_sink(sink, props);
                        state.mark_dirty();
                    }
                })
                .register();
            found.nodes.borrow_mut().insert(global.id, (node, listener));
        }
        ObjectType::Device if props.get("media.class") == Some("Audio/Device") => {
            found.cards.borrow_mut().insert(
                global.id,
                CardProps {
                    description: prop(props, "device.description"),
                    bus: prop(props, "device.bus"),
                    api: prop(props, "device.api"),
                    form_factor: prop(props, "device.form-factor"),
                },
            );
            found.mark_dirty();
            let Some(device) = bind_global::<Device>(global, registry) else {
                return;
            };
            let card = global.id;
            let listener = device
                .add_listener_local()
                .param(move |_, kind, _, _, param| {
                    if let Some(state) = state.upgrade()
                        && let Some(port) = param.and_then(pod_value).and_then(|v| Port::parse(&v))
                    {
                        state.update_port(card, kind, port);
                    }
                })
                .register();
            if found.on_loss.is_some() {
                device.subscribe_params(&[ParamType::EnumRoute, ParamType::Route]);
            } else {
                device.enum_params(0, Some(ParamType::EnumRoute), 0, u32::MAX);
            }
            found
                .devices
                .borrow_mut()
                .insert(global.id, (device, listener));
        }
        ObjectType::Metadata if props.get("metadata.name") == Some("default") => {
            let Some(metadata) = bind_global::<Metadata>(global, registry) else {
                return;
            };
            let listener = metadata
                .add_listener_local()
                .property(move |subject, key, _type, value| {
                    if let Some(state) = state.upgrade()
                        && subject == pw::core::PW_ID_CORE
                    {
                        match key {
                            None => {
                                state.default_sink.take();
                                state.configured_sink.take();
                                state.mark_dirty();
                            }
                            Some("default.audio.sink") => {
                                *state.default_sink.borrow_mut() = value.and_then(metadata_name);
                                state.mark_dirty();
                            }
                            Some("default.configured.audio.sink") => {
                                *state.configured_sink.borrow_mut() = value.and_then(metadata_name);
                                state.mark_dirty();
                            }
                            _ => {}
                        }
                    }
                    0
                })
                .register();
            found
                .metadata
                .borrow_mut()
                .insert(global.id, (metadata, listener));
        }
        _ => {}
    }
}

/// Overwrites `sink`'s fields with those `props` has (registry props first, full node info
/// later).
fn fill_sink(sink: &mut SinkProps, props: &pw::spa::utils::dict::DictRef) {
    if let Some(description) = prop(props, "node.description").or_else(|| prop(props, "node.nick"))
    {
        sink.description = description;
    }
    for (slot, key) in [
        (&mut sink.nick, "node.nick"),
        (&mut sink.profile_description, "device.profile.description"),
        (&mut sink.bus, "device.bus"),
        (&mut sink.api, "device.api"),
        (&mut sink.form_factor, "device.form-factor"),
        (&mut sink.position, "audio.position"),
    ] {
        if let Some(v) = prop(props, key) {
            *slot = Some(v);
        }
    }
    if let Some(id) = prop(props, "device.id").and_then(|v| v.parse().ok()) {
        sink.device_id = Some(id);
    }
    if let Some(d) = prop(props, "card.profile.device").and_then(|v| v.parse().ok()) {
        sink.profile_device = Some(d);
    }
    if let Some(ch) = prop(props, "audio.channels").and_then(|v| v.parse::<u8>().ok())
        && ch > 0
    {
        sink.channels = Some(ch);
    }
}

fn pod_value(pod: &Pod) -> Option<Value> {
    PodDeserializer::deserialize_any_from(pod.as_bytes())
        .ok()
        .map(|(_, value)| value)
}

// spa/param/route.h and spa/param/param.h.
const ROUTE_INDEX: u32 = 1;
const ROUTE_NAME: u32 = 4;
const ROUTE_DESCRIPTION: u32 = 5;
const ROUTE_DIRECTION: u32 = 2;
const ROUTE_DEVICE: u32 = 3;
const ROUTE_AVAILABLE: u32 = 7;
const ROUTE_DEVICES: u32 = 11;
const DIRECTION_OUTPUT: u32 = 1;
const AVAILABILITY_NO: u32 = 1;

/// EnumRoute describes a port and the profile devices it serves. Route
/// identifies which port is active for a specific profile device.
#[derive(Clone, Debug, Default)]
struct Port {
    index: i32,
    devices: Vec<i32>,
    unplugged: bool,
    headphones: bool,
    label: Option<String>,
}

impl Port {
    fn parse(route: &Value) -> Option<Self> {
        let Value::Object(route) = route else {
            return None;
        };
        let prop = |key| {
            route
                .properties
                .iter()
                .find(|p| p.key == key)
                .map(|p| &p.value)
        };
        if !matches!(prop(ROUTE_DIRECTION), Some(Value::Id(Id(DIRECTION_OUTPUT)))) {
            return None;
        }
        let Value::Int(index) = prop(ROUTE_INDEX)? else {
            return None;
        };
        let devices = match (prop(ROUTE_DEVICE), prop(ROUTE_DEVICES)) {
            (Some(Value::Int(device)), _) => vec![*device],
            (_, Some(Value::ValueArray(ValueArray::Int(devices)))) => devices.clone(),
            _ => return None,
        };
        let text = |key| match prop(key) {
            Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        };
        let name = text(ROUTE_NAME);
        let label = text(ROUTE_DESCRIPTION);
        Some(Self {
            index: *index,
            devices,
            unplugged: matches!(prop(ROUTE_AVAILABLE), Some(Value::Id(Id(AVAILABILITY_NO)))),
            headphones: [name, label].into_iter().flatten().any(is_headphone_port),
            label: label.map(str::to_owned),
        })
    }
}

#[derive(Default)]
struct Ports {
    // (card, route index) and (card, profile device), respectively.
    all: HashMap<(u32, i32), Port>,
    active: HashMap<(u32, i32), Port>,
}

impl Ports {
    /// A speaker and jack may share one profile device. An empty jack
    /// doesn't make that whole device unavailable.
    fn unplugged(&self) -> HashSet<(u32, i32)> {
        let mut missing = HashSet::new();
        for (&(card, _), port) in &self.all {
            if port.unplugged {
                missing.extend(port.devices.iter().map(|&d| (card, d)));
            }
        }
        for (&(card, _), port) in &self.all {
            if !port.unplugged {
                for &device in &port.devices {
                    missing.remove(&(card, device));
                }
            }
        }
        missing
    }

    /// Return a loss only on a transition affecting the playing output.
    /// The initial subscription and changes to inactive jacks are harmless.
    fn update(
        &mut self,
        card: u32,
        kind: ParamType,
        port: Port,
        playing: Option<i32>,
    ) -> Option<Port> {
        if kind == ParamType::EnumRoute {
            let key = (card, port.index);
            let old = self.all.insert(key, port);
            let port = &self.all[&key];
            let device = playing?;
            if port.unplugged && port.devices.contains(&device) && old.is_some_and(|p| !p.unplugged)
            {
                let active = self.active.get(&(card, device));
                if active.is_some_and(|p| p.index == port.index)
                    || self.unplugged().contains(&(card, device))
                {
                    return Some(port.clone());
                }
            }
        } else if kind == ParamType::Route {
            let device = *port.devices.first()?;
            let key = (card, device);
            let old = self.active.insert(key, port)?;
            let current = &self.active[&key];
            if playing == Some(device)
                && ((old.headphones && !current.headphones)
                    || (!old.unplugged && current.unplugged))
            {
                return Some(old);
            }
        }
        None
    }
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    n.is_empty() || (h.len() >= n.len() && h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n)))
}

fn is_headphone_port(name: &str) -> bool {
    contains_ascii_ci(name, "headphone") || contains_ascii_ci(name, "headset")
}

/// Names, kinds and availability for every sink, sorted by name.
fn describe<'a>(
    sinks: impl Iterator<Item = &'a SinkProps> + Clone,
    cards: &HashMap<u32, CardProps>,
    unplugged: &HashSet<(u32, i32)>,
    default: Option<&str>,
) -> Vec<OutputDevice> {
    let mut devices: Vec<OutputDevice> = sinks
        .clone()
        .map(|sink| {
            let card = sink.device_id.and_then(|id| cards.get(&id));
            OutputDevice {
                node_name: sink.node_name.clone(),
                description: friendly_name(sink, card),
                is_default: default == Some(sink.node_name.as_str()),
                kind: kind(sink, card),
                available: match (sink.device_id, sink.profile_device) {
                    (Some(card), Some(device)) => !unplugged.contains(&(card, device)),
                    _ => true,
                },
                channels: sink.channels.unwrap_or(2),
                surround_rear_51: sink_uses_rear_51(sink.position.as_deref()),
            }
        })
        .collect();
    // Two sinks that shorten to one name keep their full descriptions.
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for d in &devices {
        *seen.entry(d.description.as_str()).or_default() += 1;
    }
    let dups: Vec<bool> = devices
        .iter()
        .map(|d| seen[d.description.as_str()] > 1)
        .collect();
    for ((d, is_dup), sink) in devices.iter_mut().zip(dups).zip(sinks) {
        if is_dup {
            d.description.clone_from(&sink.description);
        }
    }
    devices.sort_by_cached_key(|d| (d.description.to_lowercase(), d.node_name.clone()));
    devices
}

fn effective<'a>(own: &'a Option<String>, inherited: Option<&'a str>) -> &'a str {
    own.as_deref().or(inherited).unwrap_or_default()
}

/// Whether a 5.1 sink's `audio.position` advertises `RL`/`RR` rather than `SL`/`SR`.
/// Standard ALSA `surround51` uses `FL, FR, FC, LFE, RL, RR`, so `true` is the safe default.
fn sink_uses_rear_51(position: Option<&str>) -> bool {
    let Some(pos) = position else {
        return true;
    };
    let has_side = pos.contains("SL") || pos.contains("SR");
    let has_rear = pos.contains("RL") || pos.contains("RR");
    has_rear || !has_side
}

fn kind(sink: &SinkProps, card: Option<&CardProps>) -> DeviceKind {
    let bus = effective(&sink.bus, card.and_then(|c| c.bus.as_deref()));
    let api = effective(&sink.api, card.and_then(|c| c.api.as_deref()));
    let form = effective(
        &sink.form_factor,
        card.and_then(|c| c.form_factor.as_deref()),
    );
    let port_fields = [
        sink.profile_description.as_deref().unwrap_or_default(),
        sink.nick.as_deref().unwrap_or_default(),
        sink.node_name.as_str(),
    ];
    if api.eq_ignore_ascii_case("bluez5")
        || bus.eq_ignore_ascii_case("bluetooth")
        || sink.node_name.starts_with("bluez_")
    {
        DeviceKind::Bluetooth
    } else if port_fields
        .iter()
        .any(|s| contains_ascii_ci(s, "hdmi") || contains_ascii_ci(s, "displayport"))
    {
        DeviceKind::Display
    } else if form.eq_ignore_ascii_case("headphone")
        || form.eq_ignore_ascii_case("headset")
        || port_fields.iter().any(|s| is_headphone_port(s))
    {
        DeviceKind::Headphones
    } else if bus.eq_ignore_ascii_case("usb") {
        DeviceKind::Usb
    } else {
        DeviceKind::Speaker
    }
}

/// A built-in card names its ports ("Speaker", "HDMI / DisplayPort 3"); anything else is
/// named after the product, without the profile ("CrinEar Protocol Micro", not
/// "… Analog Stereo").
fn friendly_name(sink: &SinkProps, card: Option<&CardProps>) -> String {
    let bus = effective(&sink.bus, card.and_then(|c| c.bus.as_deref()));
    let is_pci = bus.eq_ignore_ascii_case("pci");
    let profile = sink
        .profile_description
        .as_deref()
        .map(|p| p.strip_suffix(" Output").unwrap_or(p).trim())
        .filter(|p| !p.is_empty());
    if is_pci && let Some(port) = profile {
        return if port.eq_ignore_ascii_case("speaker") || port.eq_ignore_ascii_case("speakers") {
            "Built-in Speaker".into()
        } else if port
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("analog"))
        {
            "Built-in Output".into()
        } else {
            port.to_owned()
        };
    }
    if let Some(name) = card.and_then(|c| c.description.as_deref())
        && !name.trim().is_empty()
        && !is_pci
    {
        return name.trim().to_owned();
    }
    sink.profile_description
        .as_deref()
        .and_then(|p| sink.description.strip_suffix(p))
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or(&sink.description)
        .to_owned()
}

/// Extracts `name` from the metadata's JSON value, e.g. `{ "name": "alsa_output.x" }`.
pub(crate) fn metadata_name(json: &str) -> Option<String> {
    let rest = &json[json.find("\"name\"")? + 6..];
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let mut chars = rest.strip_prefix('"')?.chars();
    let mut name = String::new();
    loop {
        match chars.next()? {
            '"' => break,
            '\\' => match chars.next()? {
                'n' => name.push('\n'),
                't' => name.push('\t'),
                c => name.push(c),
            },
            c => name.push(c),
        }
    }
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw::spa::pod::{Object, Property, PropertyFlags};

    #[test]
    fn parses_default_metadata() {
        assert_eq!(
            metadata_name(r#"{ "name": "alsa_output.pci-0000_00_1f.3.analog-stereo" }"#).as_deref(),
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo")
        );
        assert_eq!(metadata_name(r#"{"name":"a\"b"}"#).as_deref(), Some("a\"b"));
        assert_eq!(metadata_name(r#"{ "name": "" }"#), None);
        assert_eq!(metadata_name("{}"), None);
        assert_eq!(metadata_name(r#"{ "name": 3 }"#), None);
    }

    fn prop(key: u32, value: Value) -> Property {
        Property {
            key,
            flags: PropertyFlags::empty(),
            value,
        }
    }

    fn route(direction: u32, available: u32, devices: Vec<i32>) -> Value {
        Value::Object(Object {
            type_: 0,
            id: 0,
            properties: vec![
                prop(ROUTE_INDEX, Value::Int(0)),
                prop(ROUTE_DIRECTION, Value::Id(Id(direction))),
                prop(ROUTE_AVAILABLE, Value::Id(Id(available))),
                prop(ROUTE_DEVICES, Value::ValueArray(ValueArray::Int(devices))),
            ],
        })
    }

    fn unplugged_outputs(route: &Value) -> Vec<i32> {
        Port::parse(route)
            .filter(|p| p.unplugged)
            .map(|p| p.devices)
            .unwrap_or_default()
    }

    #[test]
    fn only_unplugged_output_routes_count() {
        assert_eq!(unplugged_outputs(&route(1, 1, vec![0, 2])), [0, 2]);
        // Plugged in, unknown (built-in speakers), unplugged microphone, or non-object.
        for v in [
            route(1, 2, vec![3]),
            route(1, 0, vec![3]),
            route(0, 1, vec![4]),
            Value::Int(3),
        ] {
            assert!(unplugged_outputs(&v).is_empty());
        }
    }

    fn active(index: i32, device: i32, name: &str, description: &str) -> Port {
        let value = Value::Object(Object {
            type_: 0,
            id: 0,
            properties: vec![
                prop(ROUTE_INDEX, Value::Int(index)),
                prop(ROUTE_DIRECTION, Value::Id(Id(DIRECTION_OUTPUT))),
                prop(ROUTE_AVAILABLE, Value::Id(Id(0))),
                prop(ROUTE_DEVICE, Value::Int(device)),
                prop(ROUTE_NAME, Value::String(name.into())),
                prop(ROUTE_DESCRIPTION, Value::String(description.into())),
            ],
        });
        Port::parse(&value).unwrap()
    }

    #[test]
    fn headphone_to_speaker_on_the_playing_device_is_a_loss() {
        let mut ports = Ports::default();
        let jack = active(1, 6, "analog-output-headphones", "Headphones");
        let speaker = active(2, 6, "analog-output-speaker", "Speaker");
        let mut set = |port| ports.update(58, ParamType::Route, port, Some(6));
        for port in [
            speaker.clone(),
            jack.clone(),
            jack,
            active(3, 7, "headset", "Jack"),
            active(4, 7, "other", "Speaker"),
        ] {
            assert!(set(port).is_none());
        }
        assert_eq!(set(speaker).unwrap().label.as_deref(), Some("Headphones"));
        assert!(active(5, 6, "analog-output-headset", "Jack").headphones);
        assert!(active(6, 6, "port", "Headphones").headphones);
    }

    #[test]
    fn only_newly_unavailable_playing_ports_pause() {
        let mut ports = Ports::default();
        let mut jack = active(1, 6, "analog-output-headphones", "Headphones");
        let speaker = active(2, 6, "analog-output-speaker", "Speaker");
        let enum_route = |p: &mut Ports, port| p.update(58, ParamType::EnumRoute, port, Some(6));
        jack.unplugged = true;
        assert!(enum_route(&mut ports, jack.clone()).is_none());
        jack.unplugged = false;
        assert!(enum_route(&mut ports, jack.clone()).is_none());
        jack.unplugged = true;
        assert!(enum_route(&mut ports, jack.clone()).is_some());
        assert!(enum_route(&mut ports, jack.clone()).is_none());
        assert!(enum_route(&mut ports, speaker.clone()).is_none());
        jack.unplugged = false;
        assert!(enum_route(&mut ports, jack.clone()).is_none());
        assert!(
            ports
                .update(58, ParamType::Route, speaker, Some(6))
                .is_none()
        );
        jack.unplugged = true;
        assert!(enum_route(&mut ports, jack.clone()).is_none());
        assert!(!ports.unplugged().contains(&(58, 6)));
        jack.unplugged = false;
        ports.update(58, ParamType::Route, jack.clone(), Some(6));
        enum_route(&mut ports, jack.clone());
        jack.unplugged = true;
        assert!(enum_route(&mut ports, jack).is_some());
    }

    #[test]
    fn only_removing_the_playing_sink_reports_a_disconnect() {
        let reason = Rc::new(RefCell::new(None));
        let lost = reason.clone();
        let found = Found::watching(move |name| *lost.borrow_mut() = Some(name));
        let a = laptop("Headphones", "Headphones", 6);
        let b = laptop("Speaker", "Speaker", 3);
        let name = a.node_name.clone();
        found.sinks.borrow_mut().extend([(42, a), (43, b)]);
        assert_eq!(found.selected(None), None);
        found.default_sink.replace(Some(name.clone()));
        assert_eq!(found.selected(None), Some(42));
        found.playing(42);
        found.default_sink.take();
        assert_eq!(found.selected(None), None);
        assert_eq!(found.selected(Some(&name)), Some(42));
        found.remove(43);
        assert!(reason.borrow().is_none());
        found.remove(42);
        assert_eq!(reason.borrow().as_deref(), Some("Headphones"));
    }

    fn laptop(port: &str, nick: &str, profile_device: i32) -> SinkProps {
        SinkProps {
            node_name: format!("alsa_output.pci-0000_00_1f.3.HiFi__{nick}__sink"),
            description: format!("Meteor Lake-P HD Audio Controller {port}"),
            nick: Some(nick.into()),
            profile_description: Some(port.into()),
            device_id: Some(58),
            profile_device: Some(profile_device),
            bus: Some("pci".into()),
            api: Some("alsa".into()),
            form_factor: None,
            serial: None,
            channels: Some(2),
            position: None,
        }
    }

    #[test]
    fn names_kinds_and_availability() {
        let usb = SinkProps {
            node_name: "alsa_output.usb-CrinEar_Protocol_Micro-00.analog-stereo".into(),
            description: "CrinEar Protocol Micro Analog Stereo".into(),
            profile_description: Some("Analog Stereo".into()),
            device_id: Some(70),
            profile_device: Some(0),
            bus: Some("usb".into()),
            ..SinkProps::default()
        };
        let buds = SinkProps {
            node_name: "bluez_output.AA_BB.1".into(),
            description: "Pixel Buds".into(),
            api: Some("bluez5".into()),
            form_factor: Some("headset".into()),
            ..SinkProps::default()
        };
        let sinks = [
            laptop("HDMI / DisplayPort 1 Output", "HDMI 1", 2),
            laptop("Speaker", "Speaker", 3),
            laptop("Headphones", "Headphones", 6),
            usb.clone(),
            buds,
        ];
        let cards = HashMap::from([(
            70,
            CardProps {
                description: Some("CrinEar Protocol Micro".into()),
                ..CardProps::default()
            },
        )]);
        let unplugged = HashSet::from([(58, 2), (58, 6)]);
        let devices = describe(sinks.iter(), &cards, &unplugged, Some(&*sinks[1].node_name));
        let summary: Vec<_> = devices
            .iter()
            .map(|d| (d.description.as_str(), d.kind, d.available, d.is_default))
            .collect();
        assert_eq!(
            summary,
            [
                ("Built-in Speaker", DeviceKind::Speaker, true, true),
                ("CrinEar Protocol Micro", DeviceKind::Usb, true, false),
                ("HDMI / DisplayPort 1", DeviceKind::Display, false, false),
                ("Headphones", DeviceKind::Headphones, false, false),
                ("Pixel Buds", DeviceKind::Bluetooth, true, false),
            ]
        );

        // Without the card's description, the profile is cut from the node's.
        let devices = describe(
            std::iter::once(&usb),
            &HashMap::new(),
            &HashSet::new(),
            None,
        );
        assert_eq!(devices[0].description, "CrinEar Protocol Micro");
    }

    #[test]
    fn colliding_short_names_keep_their_full_descriptions() {
        let a = SinkProps {
            node_name: "a".into(),
            description: "Card A Speaker".into(),
            profile_description: Some("Speaker".into()),
            bus: Some("pci".into()),
            ..SinkProps::default()
        };
        let b = SinkProps {
            node_name: "b".into(),
            description: "Card B Speaker".into(),
            ..a.clone()
        };
        let names: Vec<_> = describe([&a, &b].into_iter(), &HashMap::new(), &HashSet::new(), None)
            .into_iter()
            .map(|d| d.description)
            .collect();
        assert_eq!(names, ["Card A Speaker", "Card B Speaker"]);
    }

    static CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn device_cache_serves_fresh_snapshots_until_invalidated() {
        let _guard = lock(&CACHE_TEST_LOCK);
        let sample = vec![OutputDevice {
            node_name: "sink.test".into(),
            description: "Test Sink".into(),
            is_default: true,
            kind: DeviceKind::Speaker,
            available: true,
            channels: 2,
            surround_rear_51: true,
        }];
        publish_cache(sample.clone());
        assert_eq!(
            output_devices_cached(Duration::from_secs(60)).unwrap(),
            sample
        );
        invalidate_cache();
        assert!(lock(&DEVICE_CACHE).is_none());
    }

    #[test]
    fn watcher_publishes_live_snapshots_on_changes() {
        let _guard = lock(&CACHE_TEST_LOCK);
        invalidate_cache();

        let found = Found::watching(|_| {});
        let a = laptop("Speaker", "Speaker", 3);
        let b = laptop("Headphones", "Headphones", 6);
        let a_name = a.node_name.clone();
        found.sinks.borrow_mut().extend([(10, a), (11, b)]);
        found.default_sink.replace(Some(a_name));

        // Before initial sync finishes, sync_cache does not publish partial state.
        found.mark_dirty();
        found.sync_cache();
        assert!(lock(&DEVICE_CACHE).is_none());

        // Enabling publishing immediately populates DEVICE_CACHE with all sinks.
        found.enable_cache_publishing();
        let snap1 = output_devices_cached(Duration::from_secs(60)).unwrap();
        assert_eq!(snap1.len(), 2);

        // Removing a sink marks dirty and updates DEVICE_CACHE on sync_cache.
        found.remove(11);
        found.sync_cache();
        let snap2 = output_devices_cached(Duration::from_secs(60)).unwrap();
        assert_eq!(snap2.len(), 1);
        assert_eq!(snap2[0].description, "Built-in Speaker");

        invalidate_cache();
    }

    #[test]
    fn concurrent_cold_cache_misses_coalesce_to_one_fetch() {
        use std::sync::{Arc, Barrier, atomic::AtomicUsize};

        let _guard = lock(&CACHE_TEST_LOCK);
        invalidate_cache();

        let sample = vec![OutputDevice {
            node_name: "sink.coalesced".into(),
            description: "Coalesced Sink".into(),
            is_default: true,
            kind: DeviceKind::Usb,
            available: true,
            channels: 2,
            surround_rear_51: true,
        }];
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(4));

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..4 {
                let calls = calls.clone();
                let barrier = barrier.clone();
                let sample = sample.clone();
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    cached_or_fetch(Duration::from_secs(30), || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(30));
                        publish_cache(sample.clone());
                        Ok(sample)
                    })
                    .unwrap()
                }));
            }
            for h in handles {
                assert_eq!(h.join().unwrap(), sample);
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        invalidate_cache();
    }
}
