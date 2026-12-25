//! Read-only loader for Lyra's saved Apple Music credentials and playback preferences.
//!
//! Checks both the OS Secret Service (`org.freedesktop.secrets` over blocking `zbus` on Linux)
//! and the fallback config file (`~/.config/lyra/credentials.json`), selecting the newest
//! generation just like `lyra-app`. Never panics or fails when credentials or D-Bus are absent.
#![cfg_attr(not(feature = "real"), allow(dead_code))]

use std::path::{Path, PathBuf};

use lyra_core::{Credentials, PlaybackPref, QualityPref, SpatialMode};
use serde::Deserialize;

#[cfg(target_os = "linux")]
const SECRET_SERVICE_NAME: &str = "dev.lyra.apple-music";

#[derive(Clone, Debug, Deserialize)]
struct StoredSession {
    #[serde(flatten)]
    creds: Credentials,
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    forgotten: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PrefsEnvelope {
    #[serde(default)]
    lyra: Option<SavedAudioPrefs>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
struct SavedAudioPrefs {
    volume: f32,
    quality: QualityPref,
    dolby_atmos: bool,
    atmos_spatial_only: bool,
    spatial_audio: SpatialMode,
}

impl Default for SavedAudioPrefs {
    fn default() -> Self {
        Self {
            volume: 0.8,
            quality: QualityPref::Lossless,
            dolby_atmos: false,
            atmos_spatial_only: false,
            spatial_audio: SpatialMode::Auto,
        }
    }
}

/// Playback defaults read from `~/.config/lyra/prefs.json` (or sensible fallbacks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioDefaults {
    pub volume_pct: u8,
    pub pref: PlaybackPref,
}

impl Default for AudioDefaults {
    fn default() -> Self {
        Self {
            volume_pct: 80,
            pref: PlaybackPref::from(QualityPref::Lossless),
        }
    }
}

fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("lyra"))
}

fn decode_session(bytes: &[u8]) -> Option<StoredSession> {
    serde_json::from_slice(bytes).ok()
}

fn read_fallback_file(dir: &Path) -> Option<StoredSession> {
    let bytes = std::fs::read(dir.join("credentials.json")).ok()?;
    decode_session(&bytes)
}

fn pick_newest_session(
    from_vault: Option<StoredSession>,
    from_file: Option<StoredSession>,
) -> Option<Credentials> {
    let winner = match (from_vault, from_file) {
        (Some(v), Some(f)) => {
            if f.generation > v.generation {
                f
            } else {
                v
            }
        }
        (Some(s), None) | (None, Some(s)) => s,
        (None, None) => return None,
    };
    if winner.forgotten || !winner.creds.signed_in() {
        None
    } else {
        Some(winner.creds)
    }
}

/// Reads saved credentials from Secret Service (Linux) and/or `~/.config/lyra/credentials.json`.
/// Returns `None` cleanly if signed out, unavailable, or unreadable.
pub fn load_credentials() -> Option<Credentials> {
    let from_vault = read_secret_service().and_then(|bytes| decode_session(&bytes));
    let from_file = config_dir().as_deref().and_then(read_fallback_file);
    pick_newest_session(from_vault, from_file)
}

/// Reads saved playback quality & volume defaults from `~/.config/lyra/prefs.json`.
pub fn load_audio_defaults() -> AudioDefaults {
    let Some(dir) = config_dir() else {
        return AudioDefaults::default();
    };
    load_audio_defaults_from(&dir)
}

fn load_audio_defaults_from(dir: &Path) -> AudioDefaults {
    let Ok(bytes) = std::fs::read(dir.join("prefs.json")) else {
        return AudioDefaults::default();
    };
    let Ok(env) = serde_json::from_slice::<PrefsEnvelope>(&bytes) else {
        return AudioDefaults::default();
    };
    let Some(saved) = env.lyra else {
        return AudioDefaults::default();
    };
    let volume_pct = if saved.volume.is_finite() {
        (saved.volume.clamp(0.0, 1.0) * 100.0).round() as u8
    } else {
        80
    };
    AudioDefaults {
        volume_pct,
        pref: PlaybackPref {
            spatial_only: saved.atmos_spatial_only,
            ..PlaybackPref::with_spatial(saved.quality, saved.dolby_atmos, saved.spatial_audio)
        },
    }
}

#[cfg(target_os = "linux")]
fn read_secret_service() -> Option<Vec<u8>> {
    use std::collections::HashMap;
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

    let conn = Connection::session().ok()?;
    let service = Proxy::new(
        &conn,
        "org.freedesktop.secrets",
        "/org/freedesktop/secrets",
        "org.freedesktop.Secret.Service",
    )
    .ok()?;

    let (_output, session_path): (OwnedValue, OwnedObjectPath) = service
        .call("OpenSession", &("plain", Value::from("")))
        .ok()?;

    let mut attrs: HashMap<&str, &str> = HashMap::with_capacity(1);
    attrs.insert("service", SECRET_SERVICE_NAME);

    let result = (|| -> Option<Vec<u8>> {
        let (unlocked, _locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) =
            service.call("SearchItems", &(&attrs,)).ok()?;
        if unlocked.is_empty() {
            return None;
        }
        type RawSecret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);
        let secrets: HashMap<OwnedObjectPath, RawSecret> = service
            .call("GetSecrets", &(&unlocked, &session_path))
            .ok()?;
        // Pick the newest valid StoredSession among matching unlocked items.
        secrets
            .into_values()
            .filter_map(|(_sess, _params, value, _content_type)| {
                let generation = decode_session(&value)?.generation;
                Some((generation, value))
            })
            .max_by_key(|(generation, _)| *generation)
            .map(|(_, value)| value)
    })();

    if let Ok(sess_proxy) = Proxy::new(
        &conn,
        "org.freedesktop.secrets",
        session_path.as_str(),
        "org.freedesktop.Secret.Session",
    ) {
        let _ = sess_proxy.call_noreply("Close", &());
    }
    result
}

#[cfg(not(target_os = "linux"))]
fn read_secret_service() -> Option<Vec<u8>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session(token: &str, generation: u64, forgotten: bool) -> StoredSession {
        StoredSession {
            creds: Credentials {
                developer_token: "dev-jwt".into(),
                media_user_token: token.into(),
                storefront: "us".into(),
            },
            generation,
            forgotten,
        }
    }

    #[test]
    fn newer_generation_wins_and_tombstone_suppresses_login() {
        let old = sample_session("old-tok", 10, false);
        let newer = sample_session("new-tok", 20, false);
        let picked = pick_newest_session(Some(old.clone()), Some(newer)).unwrap();
        assert_eq!(picked.media_user_token, "new-tok");

        let tombstone = sample_session("", 30, true);
        assert!(pick_newest_session(Some(old), Some(tombstone)).is_none());
    }

    #[test]
    fn decodes_both_versioned_and_legacy_credentials_json() {
        let legacy = br#"{"developer_token":"dev","media_user_token":"mut","storefront":"gb"}"#;
        let parsed = decode_session(legacy).expect("legacy credentials json");
        assert_eq!(parsed.creds.storefront, "gb");
        assert_eq!(parsed.generation, 0);
        assert!(!parsed.forgotten);

        let versioned = br#"{"developer_token":"dev","media_user_token":"mut","storefront":"us","generation":42,"forgotten":false}"#;
        let parsed2 = decode_session(versioned).expect("versioned credentials json");
        assert_eq!(parsed2.generation, 42);
    }

    #[test]
    fn audio_defaults_fall_back_cleanly_when_missing() {
        let missing = Path::new("/nonexistent/lyra-cli-prefs-test-dir");
        assert_eq!(load_audio_defaults_from(missing), AudioDefaults::default());
    }
}
