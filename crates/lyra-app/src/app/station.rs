//! Radio stations, personal/seed station creation, and track-station refill.

use lyra_core::{PlayerStatus, Station, StationTracks};

use super::{Load, Lyra, Page};
use crate::progress::Progress;
use crate::queue::Queue;
use crate::station::{LIVE_NOTICE, StationSession};

impl Lyra {
    pub(super) fn leave_station(&mut self) {
        self.station = None;
        self.station_notice = None;
    }

    fn note_station_notice(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        if self.page != Page::Radio {
            self.show_toast(msg.clone());
        }
        self.station_notice = Some(msg);
    }

    /// Plays a catalog station. Live and `format: "stream"` stations are held in the
    /// playbar without a fake song list. Track stations queue a page and refill it.
    pub fn play_station(&mut self, id: &str) {
        if let Some(station) = self.lookup_station(id) {
            self.open_station(station);
            return;
        }
        let id = id.to_string();
        self.spawn(
            "station",
            move |be| be.catalog.station(&id),
            |s, result| match result {
                Ok(station) => {
                    s.open_station(station);
                    true
                }
                Err(err) => {
                    s.note_station_notice(err.to_string());
                    true
                }
            },
        );
    }

    /// `GET /v1/catalog/{storefront}/songs/{id}/station`, then play it.
    pub fn create_station_from_song(&mut self, id: &str) {
        let id = id.trim().to_string();
        if id.is_empty() {
            return;
        }
        self.spawn(
            "station-song",
            move |be| be.catalog.station_for_song(&id),
            |s, result| s.opened_created_station(result),
        );
    }

    /// `GET /v1/catalog/{storefront}/artists/{id}/station`, then play it.
    pub fn create_station_from_artist(&mut self, id: &str) {
        let id = id.trim().to_string();
        if id.is_empty() {
            return;
        }
        self.spawn(
            "station-artist",
            move |be| be.catalog.station_for_artist(&id),
            |s, result| s.opened_created_station(result),
        );
    }

    /// Albums have no documented station relationship. Uses the album's artist station,
    /// or a song station when the album has no artist id.
    pub fn create_station_from_album(&mut self, id: &str) {
        let Some(album) = self.albums.get(id).and_then(Load::ready) else {
            return;
        };
        if let Some(artist) = album.artist_id.clone() {
            self.create_station_from_artist(&artist);
            return;
        }
        if let Some(song) = album.tracks.first().map(|track| track.id.clone()) {
            self.create_station_from_song(&song);
        }
    }

    fn opened_created_station(&mut self, result: lyra_core::Result<Station>) -> bool {
        match result {
            Ok(station) => {
                self.open_station(station);
                true
            }
            Err(err) => {
                self.note_station_notice(err.to_string());
                true
            }
        }
    }

    fn lookup_station(&self, id: &str) -> Option<Station> {
        let home = self.radio.ready()?;
        home.live
            .iter()
            .chain(home.personal.iter())
            .chain(home.recent.iter())
            .chain(home.genres.iter().flat_map(|genre| genre.stations.iter()))
            .find(|station| station.id == id)
            .cloned()
    }

    pub(crate) fn open_station(&mut self, station: Station) {
        self.pending_play = None;
        self.note_search_in_use();
        self.reset_recommendations();
        self.station_notice = None;
        self.want_art(station.artwork.as_ref(), crate::art::LARGE);
        if station.is_stream() {
            self.hold_live(station);
            return;
        }
        let id = station.id.clone();
        self.station = Some(StationSession {
            station,
            next_offset: 0,
            has_more: true,
            loading: true,
        });
        self.spawn(
            "station-tracks",
            move |be| (id.clone(), be.catalog.station_tracks(&id, 0)),
            |s, (id, result)| s.apply_station_page(&id, result, true),
        );
    }

    /// Holds a live station without starting playback.
    ///
    /// Live broadcasts use linear FairPlay HLS (`GET /v1/play/assets` → m3u8,
    /// keys at `skd://linear/` on linear.tv.apple.com) rather than an adam-id
    /// track queue, which the current playback pipeline does not support yet.
    fn hold_live(&mut self, station: Station) {
        self.queue = Queue::default();
        self.now = None;
        self.quality = None;
        self.status = PlayerStatus::default();
        self.progress = Progress::default();
        self.ended_handled = true;
        self.station = Some(StationSession {
            station,
            next_offset: 0,
            has_more: false,
            loading: false,
        });
        self.note_station_notice(LIVE_NOTICE);
        self.sync_mpris();
        self.spawn("stop", |be| be.playback.stop(), |_, _| false);
    }

    fn apply_station_page(
        &mut self,
        id: &str,
        result: lyra_core::Result<StationTracks>,
        first: bool,
    ) -> bool {
        if self
            .station
            .as_ref()
            .is_none_or(|session| session.station.id != id)
        {
            return false;
        }
        let page = match result {
            Ok(page) => page,
            Err(err) => {
                if let Some(session) = &mut self.station {
                    session.loading = false;
                    session.has_more = false;
                }
                if first {
                    self.station = None;
                    self.note_station_notice(err.to_string());
                }
                return true;
            }
        };
        let raw_len = page.tracks.len();
        let tracks = crate::station::unseen(&self.queue.track_ids(), page.tracks);
        if let Some(session) = &mut self.station {
            session.loading = false;
            session.next_offset = session.next_offset.saturating_add(raw_len);
            session.has_more = page.has_more && raw_len > 0 && !tracks.is_empty();
        }
        if tracks.is_empty() {
            if first {
                self.station = None;
                self.note_station_notice("This station has no songs to play.");
            }
            return true;
        }
        for track in &tracks {
            self.want_art(track.artwork.as_ref(), crate::art::SMALL);
        }
        if first {
            self.replace_queue(tracks, 0, false);
        } else {
            self.queue.play_last(tracks);
            self.prefetch();
        }
        true
    }

    pub(super) fn maybe_refill_station(&mut self) {
        let Some(session) = &self.station else {
            return;
        };
        if session.station.is_stream() {
            return;
        }
        let upcoming = self.queue.upcoming(64).len();
        if !crate::station::should_refill(upcoming, session.has_more, session.loading) {
            return;
        }
        let id = session.station.id.clone();
        // The mock slices by this index. Apple's next-tracks POST has no offset:
        // each call returns the next server page, and the index is ignored.
        let offset = session.next_offset;
        if let Some(session) = &mut self.station {
            session.loading = true;
        }
        self.spawn(
            "station-refill",
            move |be| (id.clone(), be.catalog.station_tracks(&id, offset)),
            |s, (id, result)| s.apply_station_page(&id, result, false),
        );
    }

    pub(super) fn stream_hold(&self) -> bool {
        self.station
            .as_ref()
            .is_some_and(|session| session.station.is_stream())
    }
}

#[cfg(all(test, feature = "real"))]
#[test]
#[ignore = "uses the locally saved Apple Music account and continuous AutoPlay"]
fn live_song_recommendations() {
    use lyra_core::Catalog;
    let mut creds = crate::account::load().expect("saved Apple Music session");
    creds.developer_token = lyra_apple::AppleMusic::fetch_developer_token().unwrap();
    let catalog = lyra_apple::AppleMusic::new(creds);
    let results = catalog
        .search("Wish You Were Here Pink Floyd")
        .expect("search");
    let selected = results.songs.into_iter().next().expect("song result");
    let mut queue = Queue::default();
    queue.set(vec![selected], 0, false);
    let station = catalog
        .autoplay_station(&queue.autoplay_seeds())
        .expect("continuous station");
    let page = catalog
        .autoplay_tracks(&station, 0, 10)
        .expect("recommendations");
    let offset = page.tracks.len();
    let first = queue.suggest(page.tracks);
    assert!(first > 1);
    let picks = queue.upcoming(first);
    queue.jump_upcoming(0).unwrap();
    assert_eq!(queue.upcoming(first), picks[1..]);
    let next = catalog
        .autoplay_tracks(&station, offset, 1)
        .expect("refill");
    let added = queue.suggest(next.tracks);
    assert_eq!(added, 1, "replace just the consumed pick");
    assert_eq!(queue.upcoming(first - 1), picks[1..]);
    eprintln!("{first} recommendations and {added} more on refill");
}
