//! Windows' media controls: media keys, the volume flyout and the lock screen.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ::windows::Foundation::{TimeSpan, TypedEventHandler, Uri};
use ::windows::Media::Playback::MediaPlayer;
use ::windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType,
    PlaybackPositionChangeRequestedEventArgs as PositionRequested, SystemMediaTransportControls,
    SystemMediaTransportControlsButton as Button,
    SystemMediaTransportControlsButtonPressedEventArgs as ButtonPressed,
    SystemMediaTransportControlsTimelineProperties,
};
use ::windows::Storage::Streams::RandomAccessStreamReference;
use ::windows::core::{HSTRING, Ref};
use lyra_core::{PlayerStatus, Track};

use crate::state::{MetadataSnapshot, PlaybackStatus, PlayerSnapshot};
use crate::{Command, MprisError, RepeatMode};

/// How often a playing song's position is told to Windows, which counts on by itself in between.
const TIMELINE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub(crate) struct PlatformMpris(Arc<Session>);

#[derive(Debug)]
struct Session {
    controls: SystemMediaTransportControls,
    state: Mutex<State>,
    /// Owns `controls`. It plays nothing: it is the way to the controls that needs no window.
    _player: MediaPlayer,
}

#[derive(Debug, Default)]
struct State {
    snapshot: PlayerSnapshot,
    /// When the position was last told.
    told: Option<Instant>,
}

impl From<::windows::core::Error> for MprisError {
    fn from(e: ::windows::core::Error) -> Self {
        MprisError::Bus(e.message())
    }
}

fn span(d: Duration) -> TimeSpan {
    TimeSpan {
        Duration: i64::try_from(d.as_nanos() / 100).unwrap_or(i64::MAX),
    }
}

impl Session {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn show(&self, song: &MetadataSnapshot) -> ::windows::core::Result<()> {
        let display = self.controls.DisplayUpdater()?;
        display.ClearAll()?;
        if song.track_id.is_some() {
            let text = |s: &Option<String>| HSTRING::from(s.as_deref().unwrap_or_default());
            display.SetType(MediaPlaybackType::Music)?;
            let music = display.MusicProperties()?;
            music.SetTitle(&text(&song.title))?;
            music.SetArtist(&text(&song.artist))?;
            music.SetAlbumTitle(&text(&song.album))?;
            if let Some(url) = &song.art_url {
                let uri = Uri::CreateUri(&HSTRING::from(url.as_str()))?;
                display.SetThumbnail(&RandomAccessStreamReference::CreateFromUri(&uri)?)?;
            }
        }
        display.Update()
    }

    fn tell_position(&self, length: Duration, position: Duration) -> ::windows::core::Result<()> {
        let timeline = SystemMediaTransportControlsTimelineProperties::new()?;
        timeline.SetEndTime(span(length))?;
        timeline.SetMaxSeekTime(span(length))?;
        timeline.SetPosition(span(position.min(length)))?;
        self.controls.UpdateTimelineProperties(&timeline)
    }
}

impl PlatformMpris {
    pub(crate) fn start(
        on_command: impl Fn(Command) + Send + Sync + 'static,
    ) -> Result<Self, MprisError> {
        let player = MediaPlayer::new()?;
        // Lyra answers the buttons, not the player.
        player.CommandManager()?.SetIsEnabled(false)?;
        let controls = player.SystemMediaTransportControls()?;
        // With the player's own answers off, the controls stay hidden until they are switched on.
        controls.SetIsEnabled(true)?;
        controls.SetIsPlayEnabled(true)?;
        controls.SetIsPauseEnabled(true)?;
        controls.SetIsStopEnabled(true)?;

        let on_command = Arc::new(on_command);
        let send = on_command.clone();
        controls.ButtonPressed(&TypedEventHandler::new(
            move |_: Ref<'_, SystemMediaTransportControls>, args: Ref<'_, ButtonPressed>| {
                match args.ok()?.Button()? {
                    Button::Play => send(Command::Play),
                    Button::Pause => send(Command::Pause),
                    Button::Stop => send(Command::Stop),
                    Button::Next => send(Command::Next),
                    Button::Previous => send(Command::Previous),
                    _ => {}
                }
                Ok(())
            },
        ))?;
        controls.PlaybackPositionChangeRequested(&TypedEventHandler::new(
            move |_: Ref<'_, SystemMediaTransportControls>, args: Ref<'_, PositionRequested>| {
                let to = args.ok()?.RequestedPlaybackPosition()?.Duration.max(0) as u64;
                on_command(Command::SetPosition(Duration::from_nanos(to * 100)));
                Ok(())
            },
        ))?;
        Ok(Self(Arc::new(Session {
            controls,
            state: Mutex::default(),
            _player: player,
        })))
    }

    pub(crate) fn update(
        &self,
        track: Option<&Track>,
        status: &PlayerStatus,
        volume: f64,
        can_next: bool,
        can_prev: bool,
    ) {
        let now = Instant::now();
        let mut state = self.0.lock();
        let diff = state
            .snapshot
            .apply_update(track, status, volume, can_next, can_prev, now);
        let session = &self.0;
        let result = (|| {
            if let Some(status) = diff.playback_status {
                session.controls.SetPlaybackStatus(match status {
                    PlaybackStatus::Playing => MediaPlaybackStatus::Playing,
                    PlaybackStatus::Paused => MediaPlaybackStatus::Paused,
                    PlaybackStatus::Stopped => MediaPlaybackStatus::Stopped,
                })?;
            }
            if let Some(on) = diff.can_go_next {
                session.controls.SetIsNextEnabled(on)?;
            }
            if let Some(on) = diff.can_go_previous {
                session.controls.SetIsPreviousEnabled(on)?;
            }
            if let Some(song) = &diff.metadata {
                session.show(song)?;
            }
            let playing = state.snapshot.playback_status == PlaybackStatus::Playing;
            let due = playing && state.told.is_none_or(|t| now - t >= TIMELINE);
            let jumped = diff.playback_status.is_some() || diff.seeked_us.is_some();
            if due || jumped || diff.metadata.is_some() {
                let length = state.snapshot.metadata.length_us.unwrap_or(0).max(0) as u64;
                session.tell_position(Duration::from_micros(length), status.position)?;
                state.told = Some(now);
            }
            ::windows::core::Result::Ok(())
        })();
        if let Err(e) = result {
            log::debug!("Windows' media controls: {}", e.message());
        }
    }

    /// Only Lyra's command line asks for these, over D-Bus.
    pub(crate) fn update_control(
        &self,
        _shuffle: bool,
        _repeat: RepeatMode,
        _current: Option<&Track>,
        _upcoming: &[&Track],
    ) {
    }
}
