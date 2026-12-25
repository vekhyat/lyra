//! Local Discord desktop IPC. Only the public application ID and public song metadata
//! cross the socket. Playback never waits for Discord to start or acknowledge a frame.
use lyra_core::Track;
use serde_json::{Value, json};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The connection to Discord: a Unix socket, or on Windows a named pipe, which opens as a file.
#[cfg(windows)]
use std::fs::File as Stream;
#[cfg(unix)]
use std::os::unix::net::UnixStream as Stream;

const APPLICATION_ID: &str = "1583437952560926782";
const RETRY: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct Presence {
    sender: Option<Sender<Option<Value>>>,
    last: Option<(u64, u64, u64)>,
}

impl Presence {
    pub fn sync(
        &mut self,
        song: Option<&Track>,
        play: u64,
        position: u64,
        duration: u64,
        storefront: &str,
    ) {
        let Some(song) = song.filter(|song| public_song(song)) else {
            if self.last.take().is_some()
                && let Some(tx) = &self.sender
            {
                let _ = tx.send(None);
            }
            return;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let start = now.saturating_sub(position);
        // The wall clock and the engine cross second boundaries on different frames.
        if self
            .last
            .is_some_and(|(seq, at, len)| seq == play && len == duration && at.abs_diff(start) <= 1)
        {
            return;
        }
        if self.sender.is_none() {
            let (tx, rx) = mpsc::channel();
            if std::thread::Builder::new()
                .name("discord-ipc".into())
                .spawn(move || run(rx, connect, RETRY))
                .is_err()
            {
                return;
            }
            self.sender = Some(tx);
        }
        if let Some(tx) = &self.sender {
            if tx
                .send(Some(activity(song, storefront, start, duration)))
                .is_err()
            {
                self.sender = None;
                self.last = None;
            } else {
                self.last = Some((play, start, duration));
            }
        }
    }
}

fn public_song(song: &Track) -> bool {
    !song.id.is_empty()
        && song.id.bytes().all(|b| b.is_ascii_digit())
        && !song.title.trim().is_empty()
}

fn label(s: &str) -> String {
    s.trim().chars().take(128).collect()
}

fn activity(song: &Track, storefront: &str, start: u64, duration: u64) -> Value {
    // Discord desktop RPC accepts Unix seconds, as opposed to gateway events.
    let mut a = json!({
        "type": 2,
        "details": label(&song.title),
        "timestamps": {"start": start},
    });
    if duration > 0 {
        a["timestamps"]["end"] = json!(start.saturating_add(duration));
    }
    if !song.artist.trim().is_empty() {
        a["state"] = json!(label(&song.artist));
    }
    if let Some(art) = &song.artwork {
        let url = art.url(512);
        if let Ok(uri) = url.parse::<ureq::http::Uri>()
            && uri.scheme_str() == Some("https")
            && uri.host().is_some_and(|h| h.ends_with(".mzstatic.com"))
            && !url.contains(['@', '?', '#'])
            && url.len() <= 256
        {
            a["assets"] = json!({"large_image":url});
            if !song.album.trim().is_empty() {
                a["assets"]["large_text"] = json!(label(&song.album));
            }
        }
    }
    let url = format!(
        "https://music.apple.com/{}/song/{}",
        crate::share::storefront(storefront),
        song.id
    );
    a["buttons"] = json!([{"label":"Open in Apple Music","url":url}]);
    a
}

#[cfg(unix)]
fn socket_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for key in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
        if let Some(dir) = std::env::var_os(key).map(PathBuf::from)
            && dir.is_absolute()
            && !dirs.contains(&dir)
        {
            if key == "XDG_RUNTIME_DIR" {
                dirs.push(dir.clone());
                for sub in [
                    "app/com.discordapp.Discord",
                    "app/dev.vencord.Vesktop",
                    "snap.discord",
                ] {
                    dirs.push(dir.join(sub));
                }
            } else {
                dirs.push(dir);
            }
        }
    }
    dirs.push(PathBuf::from("/tmp"));
    dirs
}

#[cfg(unix)]
fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[cfg(unix)]
/// Verifies `path` is a real Unix socket (without following symlinks) owned by `expected_uid`,
/// connects to it, and verifies the connected peer's UID via `SO_PEERCRED` before returning.
fn connect_verified(path: &Path, expected_uid: u32) -> io::Result<Stream> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Discord IPC path is not a Unix socket",
        ));
    }
    if meta.uid() != expected_uid {
        log::warn!(
            "refusing Discord IPC socket {} owned by uid {} (expected {expected_uid})",
            path.display(),
            meta.uid()
        );
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Discord IPC socket is owned by another user",
        ));
    }
    let stream = Stream::connect(path)?;
    verify_peer_uid(&stream, expected_uid)?;
    Ok(stream)
}

#[cfg(unix)]
fn verify_peer_uid(stream: &Stream, expected_uid: u32) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let cred = rustix::net::sockopt::socket_peercred(stream).map_err(|err| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("could not read Discord IPC peer credentials: {err}"),
            )
        })?;
        if cred.uid.as_raw() != expected_uid {
            log::warn!(
                "refusing Discord IPC peer with uid {} (expected {expected_uid})",
                cred.uid.as_raw()
            );
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Discord IPC peer UID mismatch",
            ));
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (stream, expected_uid);
        Ok(())
    }
}

#[cfg(unix)]
fn connect() -> io::Result<Stream> {
    let uid = current_uid();
    for dir in socket_dirs() {
        if !dir.is_dir() {
            continue;
        }
        for n in 0..10 {
            let path = dir.join(format!("discord-ipc-{n}"));
            let Ok(socket) = connect_verified(&path, uid) else {
                continue;
            };
            if let Ok(stream) = handshake(socket, APPLICATION_ID) {
                return Ok(stream);
            }
        }
    }
    Err(io::ErrorKind::NotConnected.into())
}

#[cfg(windows)]
fn connect() -> io::Result<Stream> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
    for n in 0..10 {
        let path = format!(r"\\.\pipe\discord-ipc-{n}");
        if let Ok(pipe) = Stream::options()
            .read(true)
            .write(true)
            // Whoever answers learns who asks, and can't act in their name.
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(path)
            && is_in_this_session(&pipe)
            && let Ok(stream) = handshake(pipe, APPLICATION_ID)
        {
            return Ok(stream);
        }
    }
    Err(io::ErrorKind::NotConnected.into())
}

/// Whether the program behind `pipe` belongs to this sign-in. Any user of the computer can
/// make a pipe of Discord's name.
#[cfg(windows)]
fn is_in_this_session(pipe: &Stream) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerSessionId;
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let (mut theirs, mut ours) = (0, 0);
    // SAFETY: a live pipe and out slots.
    unsafe {
        GetNamedPipeServerSessionId(pipe.as_raw_handle(), &mut theirs) != 0
            && ProcessIdToSessionId(std::process::id(), &mut ours) != 0
            && theirs == ours
    }
}

fn send(stream: &mut Stream, op: u32, data: &[u8]) -> io::Result<()> {
    stream.write_all(&op.to_le_bytes())?;
    stream.write_all(&(data.len() as u32).to_le_bytes())?;
    stream.write_all(data)
}

fn receive(stream: &mut Stream) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0; 8];
    stream.read_exact(&mut header)?;
    let op = u32::from_le_bytes(header[..4].try_into().unwrap());
    let len = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
    if len > 65536 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; len];
    stream.read_exact(&mut data)?;
    Ok((op, data))
}

fn reply(stream: &mut Stream, expected: &str) -> io::Result<()> {
    for _ in 0..8 {
        let (op, data) = receive(stream)?;
        match op {
            3 => send(stream, 4, &data)?,
            4 if expected == "PONG" => return Ok(()),
            1 => {
                let v: Value = serde_json::from_slice(&data)?;
                if v["evt"] == "ERROR" {
                    break;
                }
                if v["evt"] == expected || v["nonce"] == expected {
                    return Ok(());
                }
            }
            _ => break,
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

fn handshake(mut stream: Stream, id: &str) -> io::Result<Stream> {
    // A pipe has no timeouts. Only this thread waits for Discord either way.
    #[cfg(unix)]
    {
        let timeout = Some(Duration::from_secs(2));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
    }
    send(
        &mut stream,
        0,
        &serde_json::to_vec(&json!({"v":1, "client_id":id}))?,
    )?;
    reply(&mut stream, "READY")?;
    Ok(stream)
}

fn publish(stream: &mut Stream, activity: Option<&Value>, nonce: u64) -> io::Result<()> {
    let nonce = nonce.to_string();
    let payload = json!({
        "cmd": "SET_ACTIVITY",
        "args": {"pid": std::process::id(), "activity": activity},
        "nonce": nonce,
    });
    send(stream, 1, &serde_json::to_vec(&payload)?)?;
    reply(stream, &nonce)
}

fn run(
    rx: mpsc::Receiver<Option<Value>>,
    connect: impl Fn() -> io::Result<Stream>,
    retry: Duration,
) {
    let mut socket = None;
    let mut current = None;
    let mut nonce = 0;
    let max_retry = retry.saturating_mul(6);
    let mut backoff = retry;
    loop {
        let event = if current.is_some() {
            let wait = if socket.is_some() { retry } else { backoff };
            rx.recv_timeout(wait)
        } else {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match event {
            Ok(next) => {
                current = next;
                backoff = retry;
            }
            Err(RecvTimeoutError::Disconnected) => {
                if let Some(mut stream) = socket {
                    let _ = publish(&mut stream, None, nonce + 1);
                }
                return;
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(stream) = &mut socket {
                    if send(stream, 3, b"{}")
                        .and_then(|_| reply(stream, "PONG"))
                        .is_ok()
                    {
                        continue;
                    }
                    socket = None;
                }
            }
        }
        if socket.is_none() && current.is_some() {
            socket = connect().ok();
            backoff = if socket.is_some() {
                retry
            } else {
                backoff.saturating_mul(2).min(max_retry)
            };
        }
        // A pause, skip or opt-out may have arrived during the handshake.
        loop {
            match rx.try_recv() {
                Ok(next) => current = next,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        if let Some(stream) = &mut socket {
            nonce += 1;
            if publish(stream, current.as_ref(), nonce).is_err() || current.is_none() {
                socket = None;
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use lyra_core::Artwork;
    use std::os::unix::net::UnixStream;

    fn song() -> Track {
        Track {
            id: "697195462".into(),
            title: "One More Time".into(),
            artist: "Daft Punk".into(),
            album: "Discovery".into(),
            artwork: Some(Artwork {
                url_template: "https://is1-ssl.mzstatic.com/image/thumb/Music221/v4/fd/4a/77/fd4a77db-0ebc-d043-41a2-f32fa1bb0fb4/dj.qrikkdwj.jpg/{w}x{h}bb.jpg".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn catalog_only_and_no_private_urls() {
        let mut track = song();
        track.cloud_id = Some("i.private".into());
        let a = activity(&track, "IN", 100, 320);
        assert_eq!(a["type"], 2);
        assert_eq!(a["timestamps"], json!({"start":100,"end":420}));
        assert_eq!(a["assets"]["large_text"], "Discovery");
        assert!(
            a["assets"]["large_image"]
                .as_str()
                .unwrap()
                .ends_with("/512x512bb.jpg")
        );
        assert_eq!(
            a["buttons"][0]["url"],
            "https://music.apple.com/in/song/697195462"
        );
        assert!(!a.to_string().contains("private"));
        for url in [
            "file:///private",
            "https://example.org/private",
            "https://a.mzstatic.com/art?token=private",
        ] {
            track.artwork.as_mut().unwrap().url_template = url.into();
            assert!(activity(&track, "us", 0, 0).get("assets").is_none());
        }
        track.id = "i.private".into();
        assert!(!public_song(&track));
    }

    #[test]
    fn playback_updates_only_on_change_and_clears_when_paused() {
        let (tx, rx) = mpsc::channel();
        let mut p = Presence {
            sender: Some(tx),
            ..Default::default()
        };
        let track = song();
        p.sync(Some(&track), 1, 10, 320, "us");
        let first = rx.try_recv().unwrap().unwrap();
        p.sync(Some(&track), 1, 10, 320, "us");
        assert!(rx.try_recv().is_err());
        p.sync(Some(&track), 1, 80, 320, "us");
        let seek = rx.try_recv().unwrap().unwrap();
        assert!(seek["timestamps"]["start"].as_u64() < first["timestamps"]["start"].as_u64());
        p.sync(None, 1, 80, 320, "us");
        assert_eq!(rx.try_recv().unwrap(), None);
        p.sync(Some(&track), 2, 0, 320, "us");
        assert!(rx.try_recv().unwrap().is_some());
        p.sync(Some(&Track::default()), 3, 0, 0, "us");
        assert_eq!(rx.try_recv().unwrap(), None);
    }

    #[test]
    fn ipc_recovers_after_discord_restart_and_clears_on_shutdown() {
        let (tx, rx) = mpsc::channel();
        let (peers, server) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            run(
                rx,
                || {
                    let (client, other) = UnixStream::pair()?;
                    peers.send(other).unwrap();
                    handshake(client, APPLICATION_ID)
                },
                Duration::from_millis(40),
            )
        });
        tx.send(Some(json!({"details":"Test"}))).unwrap();
        for attempt in 0..2 {
            let mut s = server.recv_timeout(Duration::from_secs(3)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let (op, hello) = receive(&mut s).unwrap();
            assert_eq!(op, 0);
            assert_eq!(
                serde_json::from_slice::<Value>(&hello).unwrap()["client_id"],
                APPLICATION_ID
            );
            send(&mut s, 3, b"{}").unwrap();
            assert_eq!(receive(&mut s).unwrap().0, 4);
            send(&mut s, 1, br#"{"evt":"READY"}"#).unwrap();
            let read_activity = |s: &mut UnixStream| loop {
                let (op, data) = receive(s).unwrap();
                if op == 3 {
                    send(s, 4, &data).unwrap();
                    continue;
                }
                let v: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(v["cmd"], "SET_ACTIVITY");
                send(s, 1, &data).unwrap();
                break v["args"]["activity"].clone();
            };
            assert_eq!(read_activity(&mut s)["details"], "Test");
            if attempt == 1 {
                drop(tx);
                assert!(read_activity(&mut s).is_null());
                break;
            }
        }
        worker.join().unwrap();
    }

    #[test]
    #[ignore = "LYRA_DISCORD_LIVE=1 publishes a song on the local Discord profile for five seconds"]
    fn live_discord() {
        if std::env::var("LYRA_DISCORD_LIVE").as_deref() != Ok("1") {
            return;
        }
        let mut socket = connect().unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let result = publish(&mut socket, Some(&activity(&song(), "us", now, 320)), 1);
        if result.is_ok() {
            std::thread::sleep(Duration::from_secs(5));
        }
        publish(&mut socket, None, 2).expect("Discord failed to acknowledge clear");
        result.expect("Discord failed to acknowledge song");
    }

    #[test]
    fn connect_verified_rejects_non_socket_symlink_and_uid_mismatch() {
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let uid = current_uid();

        // 1. Regular file is rejected as non-socket.
        let regular = dir.path().join("discord-ipc-0");
        std::fs::write(&regular, b"not a socket").unwrap();
        assert_eq!(
            connect_verified(&regular, uid).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        // 2. Real Unix socket owned by current user succeeds for matching UID.
        let real_sock = dir.path().join("discord-ipc-1");
        let listener = UnixListener::bind(&real_sock).unwrap();
        let server = std::thread::spawn(move || listener.accept().ok());
        let stream = connect_verified(&real_sock, uid).unwrap();
        verify_peer_uid(&stream, uid).unwrap();

        // 3. Peer UID mismatch is rejected via SO_PEERCRED.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert_eq!(
            verify_peer_uid(&stream, uid.wrapping_add(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        drop(stream);
        let _ = server.join();

        // 4. Pre-connect socket owner UID mismatch is rejected without connecting.
        assert_eq!(
            connect_verified(&real_sock, uid.wrapping_add(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );

        // 5. Symlink pointing to a real socket is rejected by symlink_metadata.
        let link = dir.path().join("discord-ipc-2");
        std::os::unix::fs::symlink(&real_sock, &link).unwrap();
        assert_eq!(
            connect_verified(&link, uid).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn socket_dirs_prefers_xdg_runtime_dir_before_tmp() {
        let dirs = socket_dirs();
        let tmp_pos = dirs
            .iter()
            .position(|d| d == Path::new("/tmp"))
            .expect("/tmp fallback");
        if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            let xdg_pos = dirs
                .iter()
                .position(|d| d == &xdg)
                .expect("XDG_RUNTIME_DIR");
            assert!(xdg_pos < tmp_pos);
        }
    }
}
