//! Desktop notifications on track change (`org.freedesktop.Notifications` over D-Bus on Linux,
//! toasts on Windows)
//! and window-title formatting.
//!
//! Notifications are off by default, suppressed whenever Lyra's window is focused or running
//! headless, and reuse the previous notification id so skipping tracks updates in place rather
//! than stacking popups.

use std::sync::Arc;
use std::sync::atomic::AtomicU32;
#[cfg(any(target_os = "linux", windows))]
use std::sync::atomic::Ordering;

use lyra_core::Track;

use crate::backend::Backend;

/// Square artwork size sent in the `image-data` notification hint.
#[cfg(target_os = "linux")]
const ART_SIDE: u32 = 128;

/// Payload prepared on the UI thread and delivered off-thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackNotice {
    pub title: String,
    pub body: String,
    pub art_url: Option<String>,
}

/// Formats the window title for the currently loaded track (`"Song — Artist"` or `"Lyra"`).
pub fn format_window_title(track: Option<&Track>) -> String {
    let Some(tr) = track else {
        return "Lyra".into();
    };
    let title = tr.title.trim();
    if title.is_empty() {
        return "Lyra".into();
    }
    let artist = tr.artist.trim();
    if artist.is_empty() {
        title.to_string()
    } else {
        format!("{title} — {artist}")
    }
}

/// Zero-allocation check whether `current` already equals `format_window_title(track)`.
pub fn window_title_matches(current: &str, track: Option<&Track>) -> bool {
    let Some(tr) = track else {
        return current == "Lyra";
    };
    let title = tr.title.trim();
    if title.is_empty() {
        return current == "Lyra";
    }
    let artist = tr.artist.trim();
    if artist.is_empty() {
        current == title
    } else {
        current
            .strip_prefix(title)
            .and_then(|rest| rest.strip_prefix(" — "))
            == Some(artist)
    }
}

/// Builds the notification summary, body, and artwork URL for `track`.
pub fn notice_for(track: &Track) -> TrackNotice {
    let title = track.title.trim().to_string();
    let artist = track.artist.trim();
    let album = track.album.trim();
    let body = match (artist.is_empty(), album.is_empty()) {
        (false, false) => format!("{artist} — {album}"),
        (false, true) => artist.to_string(),
        (true, false) => album.to_string(),
        (true, true) => String::new(),
    };
    let art_url = track.artwork.as_ref().map(|a| a.url(crate::art::SMALL));
    TrackNotice {
        title,
        body,
        art_url,
    }
}

/// Pure gate deciding whether a track transition should dispatch a desktop notification.
pub fn should_notify(
    enabled: bool,
    window_focused: bool,
    headless_sync: bool,
    last_track_id: Option<&str>,
    track: &Track,
) -> bool {
    enabled
        && !window_focused
        && !headless_sync
        && !track.title.trim().is_empty()
        && (track.id.is_empty() || last_track_id != Some(track.id.as_str()))
}

/// Manages track-change desktop notifications, replacing the previous popup on subsequent tracks.
#[derive(Default)]
pub struct Notifier {
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    last_id: Arc<AtomicU32>,
}

impl Notifier {
    pub fn send(&self, be: &Backend, notice: TrackNotice) {
        #[cfg(target_os = "linux")]
        {
            let be = be.clone();
            let last_id = Arc::clone(&self.last_id);
            if let Err(e) = rune::task::spawn("notify", move || {
                if let Err(err) = send_freedesktop(&be, &last_id, &notice) {
                    *SESSION_BUS.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    log::debug!("desktop notification unavailable: {err}");
                }
            }) {
                log::warn!("could not spawn notification worker: {e}");
            }
        }
        #[cfg(windows)]
        {
            let be = be.clone();
            let last_id = Arc::clone(&self.last_id);
            let id = last_id.fetch_add(1, Ordering::Relaxed) + 1;
            if let Err(e) = rune::task::spawn("notify", move || {
                post_toast(&be, notice, || last_id.load(Ordering::Relaxed) == id)
            }) {
                log::warn!("could not spawn notification worker: {e}");
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = (be, notice);
        }
    }
}

/// Tells Windows who Lyra is: the name and icon on its notifications and media controls, and
/// what groups its windows on the taskbar. Call before a window opens.
#[cfg(windows)]
pub fn register() {
    let mut identity = rune_notify::Identity::new("dev.lyra.apple-music", "Lyra");
    let icon = std::env::current_exe().map(|exe| exe.with_file_name("lyra.ico"));
    if let Some(icon) = icon.ok().filter(|i| i.is_file()) {
        identity = identity.icon(icon);
    }
    if let Err(e) = rune_notify::register(&identity) {
        log::warn!("notifications are unavailable: {e}");
    }
}

#[cfg(windows)]
fn post_toast(be: &Backend, notice: TrackNotice, is_latest: impl Fn() -> bool) {
    // One id for all songs: a new one takes the place of the last.
    let mut toast = rune_notify::Notification::new("track", notice.title).body(notice.body);
    if let Some(url) = &notice.art_url
        && let Ok(cover) = be.catalog.image(url)
    {
        toast = toast.avatar(rune_notify::NotificationImage::jpeg(cover));
    }
    // Another song may have started while the cover loaded.
    if is_latest() && !rune_notify::post(&toast) {
        log::debug!("Windows took no notification");
    }
}

#[cfg(target_os = "linux")]
static SESSION_BUS: std::sync::Mutex<Option<zbus::blocking::Connection>> =
    std::sync::Mutex::new(None);

#[cfg(target_os = "linux")]
fn session_bus() -> Result<zbus::blocking::Connection, String> {
    let mut guard = SESSION_BUS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(conn) = guard.as_ref() {
        return Ok(conn.clone());
    }
    let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
    *guard = Some(conn.clone());
    Ok(conn)
}

#[cfg(target_os = "linux")]
fn send_freedesktop(be: &Backend, last_id: &AtomicU32, notice: &TrackNotice) -> Result<(), String> {
    use std::collections::HashMap;
    use zbus::blocking::Proxy;
    use zbus::zvariant::{OwnedValue, StructureBuilder, Value};

    let conn = session_bus()?;
    let proxy = Proxy::new(
        &conn,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .map_err(|e| e.to_string())?;

    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("desktop-entry", Value::from(lyra_core::DESKTOP_ID));
    hints.insert("category", Value::from("x-gnome.music"));
    hints.insert("transient", Value::from(true));

    if let Some(url) = &notice.art_url
        && let Ok(bytes) = be.catalog.image(url)
        && let Ok(rgba) =
            rune::image::raster_rgba_cover(&bytes, ART_SIDE, rune::image::ImageLimits::default())
    {
        let side = ART_SIDE as i32;
        let rowstride = side * 4;
        // Freedesktop `image-data` signature `(iiibiiay)`:
        // width, height, rowstride, has_alpha, bits_per_sample, channels, data.
        let image_struct = StructureBuilder::new()
            .add_field(side)
            .add_field(side)
            .add_field(rowstride)
            .add_field(true)
            .add_field(8i32)
            .add_field(4i32)
            .add_field(rgba)
            .build()
            .map_err(|e| e.to_string())?;
        hints.insert("image-data", Value::from(image_struct));
    }

    let replaces_id = last_id.load(Ordering::Relaxed);
    let actions: Vec<&str> = Vec::new();
    let returned: OwnedValue = proxy
        .call(
            "Notify",
            &(
                "Lyra",
                replaces_id,
                lyra_core::DESKTOP_ID,
                notice.title.as_str(),
                notice.body.as_str(),
                actions,
                hints,
                4000i32,
            ),
        )
        .map_err(|e| e.to_string())?;
    if let Ok(id) = u32::try_from(returned)
        && id != 0
    {
        last_id.store(id, Ordering::Relaxed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use lyra_core::{Artwork, Track};

    use super::{format_window_title, notice_for, should_notify};

    fn sample_track() -> Track {
        Track {
            id: "track-42".into(),
            title: "Midnight City".into(),
            artist: "M83".into(),
            album: "Hurry Up, We're Dreaming".into(),
            artwork: Some(Artwork {
                url_template: "https://example.test/{w}x{h}.jpg".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn window_title_formats_song_and_artist() {
        assert_eq!(format_window_title(None), "Lyra");
        let mut tr = sample_track();
        assert_eq!(format_window_title(Some(&tr)), "Midnight City — M83");
        tr.artist.clear();
        assert_eq!(format_window_title(Some(&tr)), "Midnight City");
        tr.title.clear();
        assert_eq!(format_window_title(Some(&tr)), "Lyra");
    }

    #[test]
    fn notice_formats_body_and_artwork_url() {
        let mut tr = sample_track();
        let n = notice_for(&tr);
        assert_eq!(n.title, "Midnight City");
        assert_eq!(n.body, "M83 — Hurry Up, We're Dreaming");
        assert_eq!(
            n.art_url.as_deref(),
            Some("https://example.test/360x360.jpg")
        );

        tr.album.clear();
        let n2 = notice_for(&tr);
        assert_eq!(n2.body, "M83");
    }

    #[test]
    fn notification_gate_respects_toggle_focus_sync_and_dedup() {
        let tr = sample_track();
        assert!(!should_notify(false, false, false, None, &tr));
        assert!(!should_notify(true, true, false, None, &tr));
        assert!(!should_notify(true, false, true, None, &tr));
        assert!(!should_notify(true, false, false, Some("track-42"), &tr));
        assert!(should_notify(true, false, false, Some("track-41"), &tr));
        assert!(should_notify(true, false, false, None, &tr));
    }
}
