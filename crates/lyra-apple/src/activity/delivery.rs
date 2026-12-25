use super::{AppleMusic, Credentials, Record, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

pub(super) const PLAY: &str = "https://universal-activity-service.itunes.apple.com/play";
const LIMIT: usize = 1000;
const MAX_AGE: u64 = 14 * 24 * 60 * 60 * 1000;
const BATCH: usize = 20;

// A rotated token may discard a backlog, but never attribute it to another account.
fn account(creds: &Credentials) -> [u8; 32] {
    Sha256::digest(creds.media_user_token.as_bytes()).into()
}

#[derive(Default, Serialize, Deserialize)]
struct Queue {
    owner: Option<[u8; 32]>,
    items: VecDeque<Record>,
    delay_ms: u64,
    retry_at: u64,
    #[serde(default)]
    isolate: bool,
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let meta = fs::metadata(dir)?;
        if (meta.permissions().mode() & 0o777) != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

#[cfg(unix)]
fn tighten_private_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.is_file()
        && (meta.permissions().mode() & 0o777) != 0o600
    {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

#[cfg(not(unix))]
fn tighten_private_file(_path: &Path) {}

impl Queue {
    fn load(path: &Path) -> Self {
        tighten_private_file(path);
        fs::File::open(path)
            .ok()
            .and_then(|f| serde_json::from_reader(io::BufReader::new(f)).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        if self.items.is_empty() {
            return match fs::remove_file(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        ensure_private_dir(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        serde_json::to_writer(&mut tmp, self)?;
        tmp.as_file().sync_all()?;
        // Not `persist`: on Windows that fails while anything has the old file open.
        fs::rename(tmp.into_temp_path(), path)?;
        Ok(())
    }

    fn configure(&mut self, owner: Option<[u8; 32]>) -> bool {
        if owner.is_none() || self.owner != owner {
            let changed = self.owner != owner
                || !self.items.is_empty()
                || self.delay_ms != 0
                || self.retry_at != 0;
            *self = Self {
                owner,
                ..Self::default()
            };
            changed
        } else {
            false
        }
    }

    fn prune(&mut self, now: u64) -> bool {
        let before = self.items.len();
        self.items.retain(|r| now.saturating_sub(r.at) <= MAX_AGE);
        self.items.drain(..self.items.len().saturating_sub(LIMIT));
        if self.items.is_empty() {
            self.isolate = false;
            self.delay_ms = 0;
            self.retry_at = 0;
        }
        self.items.len() != before
    }

    fn complete(&mut self, sent: &[String], status: Option<u16>, now: u64) -> bool {
        let success = matches!(status, Some(200..=299));
        if success || matches!(status, Some(400 | 413 | 422)) {
            // Retry a rejected batch individually so one bad event cannot discard
            // its neighbours. An append can evict old records during a request.
            if success || sent.len() == 1 {
                if sent.len() > 4 {
                    let drop_ids: std::collections::HashSet<&str> =
                        sent.iter().map(String::as_str).collect();
                    self.items
                        .retain(|item| !drop_ids.contains(item.persistent_id.as_str()));
                } else {
                    self.items
                        .retain(|item| !sent.contains(&item.persistent_id));
                }
            }
            self.isolate = !success;
            self.delay_ms = 0;
            self.retry_at = 0;
        } else {
            self.delay_ms = self.delay_ms.saturating_mul(2).clamp(15_000, 3_600_000);
            self.retry_at = now.saturating_add(self.delay_ms);
        }
        success
    }

    fn batch(&self) -> Vec<Record> {
        self.items
            .iter()
            .take(if self.isolate { 1 } else { BATCH })
            .cloned()
            .collect()
    }
}

fn post(
    apple: &AppleMusic,
    url: &str,
    owner: [u8; 32],
    batch: &[Record],
    state: &State,
    generation: u64,
) -> Option<u16> {
    let creds = apple.credentials();
    if !creds.signed_in() || owner != account(&creds) {
        return None;
    }
    let now = now_ms();
    let utc_offset = jiff::ZonedDateTime::now().offset().seconds();
    let data: Vec<_> = batch
        .iter()
        .map(|r| r.payload_with_offset(&creds, now, utc_offset))
        .collect();
    let body = json!({"client_id":"JSCLIENT","event_type":"JSPLAY","data":data});
    // The production agent is HTTPS-only, disables redirects and returns HTTP statuses.
    // Do not log the request, response body or ureq error.
    if generation != state.generation.load(Ordering::Acquire) {
        return None;
    }
    apple
        .inner
        .agent
        .post(url)
        .header("Origin", "https://music.apple.com")
        .header("User-Agent", crate::USER_AGENT)
        .header("Authorization", format!("Bearer {}", creds.developer_token))
        .header("media-user-token", &creds.media_user_token)
        .send_json(&body)
        .ok()
        .map(|r| r.status().as_u16())
}

enum Command {
    Configure(u64, Option<[u8; 32]>),
    Append(Vec<Record>),
    Sent(u64, Vec<String>, Option<u16>),
    Shutdown,
}

#[derive(Default)]
struct State {
    generation: AtomicU64,
    refresh: AtomicBool,
}

pub(super) struct Worker {
    tx: mpsc::Sender<Command>,
    state: Arc<State>,
    done: Option<mpsc::Receiver<()>>,
}

impl Worker {
    pub(super) fn start(apple: AppleMusic, path: PathBuf, url: String) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(State::default());
        let shared = state.clone();
        let replies = tx.clone();
        let (finished, done) = mpsc::channel();
        thread::Builder::new()
            .name("lyra-play-activity".into())
            .spawn(move || {
                run(apple, path, url, rx, replies, shared);
                let _ = finished.send(());
            })
            .ok()?;
        Some(Self {
            tx,
            state,
            done: Some(done),
        })
    }

    pub(super) fn configure(&self, creds: Option<&Credentials>) {
        // Invalidate even if a previous request is still in flight.
        let generation = self.state.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self
            .tx
            .send(Command::Configure(generation, creds.map(account)));
    }

    pub(super) fn enqueue(&self, events: Vec<Record>) {
        if !events.is_empty() {
            let _ = self.tx.send(Command::Append(events));
        }
    }

    pub(super) fn take_refresh(&self) -> bool {
        self.state.refresh.swap(false, Ordering::AcqRel)
    }

    pub(super) fn close(&mut self) {
        let Some(done) = self.done.take() else {
            return;
        };
        // FIFO: each earlier command saves the queue before Shutdown is read.
        // HTTP runs separately and never has to finish for this acknowledgement.
        if self.tx.send(Command::Shutdown).is_err()
            || done.recv_timeout(Duration::from_millis(500)).is_err()
        {
            log::warn!("Could not confirm Apple Music play activity was saved before exit");
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.close();
    }
}

fn run(
    apple: AppleMusic,
    path: PathBuf,
    url: String,
    rx: mpsc::Receiver<Command>,
    replies: mpsc::Sender<Command>,
    state: Arc<State>,
) {
    let mut queue = Queue::load(&path);
    let mut generation = 0;
    let mut sending = false;
    loop {
        let active = generation != 0 && generation == state.generation.load(Ordering::Acquire);
        let wait = if sending || !active || queue.items.is_empty() {
            Duration::from_secs(3600)
        } else {
            Duration::from_millis(queue.retry_at.saturating_sub(now_ms()).min(3_600_000))
        };
        let mut dirty = false;
        match rx.recv_timeout(wait) {
            Ok(Command::Configure(current, owner)) => {
                generation = current;
                dirty = queue.configure(owner);
            }
            Ok(Command::Append(events)) => {
                if queue.owner.is_some() && !events.is_empty() {
                    queue.items.extend(events);
                    dirty = true;
                }
            }
            Ok(Command::Sent(current, ids, status)) => {
                sending = false;
                if current != generation || current != state.generation.load(Ordering::Acquire) {
                    continue;
                }
                if queue.complete(&ids, status, now_ms()) {
                    crate::lock(&apple.inner.cache).invalidate_recommendations();
                    state.refresh.store(true, Ordering::Release);
                } else {
                    log::warn!("Apple Music play activity submission failed (HTTP {status:?})");
                }
                dirty = true;
            }
            Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !active || sending || queue.items.is_empty() {
                    continue;
                }
                dirty = queue.prune(now_ms());
                if let Some(owner) = queue.owner
                    && !queue.items.is_empty()
                    && now_ms() >= queue.retry_at
                {
                    let batch = queue.batch();
                    let (apple, url, state, replies) =
                        (apple.clone(), url.clone(), state.clone(), replies.clone());
                    // One outstanding batch. Keep accepting privacy changes and
                    // persisting new events even while the network is stalled.
                    sending = thread::Builder::new()
                        .name("lyra-activity-post".into())
                        .spawn(move || {
                            let status = post(&apple, &url, owner, &batch, &state, generation);
                            let ids = batch.into_iter().map(|r| r.persistent_id).collect();
                            let _ = replies.send(Command::Sent(generation, ids, status));
                        })
                        .is_ok();
                    if sending {
                        if dirty && queue.save(&path).is_err() {
                            log::warn!("Could not save Apple Music play activity queue");
                        }
                        continue;
                    }
                    queue.complete(&[], None, now_ms());
                    dirty = true;
                }
            }
        }
        dirty |= queue.prune(now_ms());
        if dirty && queue.save(&path).is_err() {
            log::warn!("Could not save Apple Music play activity queue");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::{History, Segment, Session};
    use lyra_core::Track;
    use std::{
        io::{BufRead, Read, Write},
        net::{TcpListener, TcpStream},
        time::Instant,
    };

    fn credentials() -> Credentials {
        Credentials {
            developer_token: "fake-developer".into(),
            media_user_token: "fake-listener".into(),
            storefront: "us".into(),
        }
    }

    fn record(at: u64) -> Record {
        Segment::new(
            &Track {
                id: "123".into(),
                duration_ms: 90_000,
                ..Default::default()
            },
            0,
        )
        .event(at, None)
    }

    fn queue() -> Queue {
        Queue {
            owner: Some(account(&credentials())),
            items: VecDeque::from([record(now_ms())]),
            ..Default::default()
        }
    }

    #[test]
    fn bounded_queue_persists_backoff_and_ids_without_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.json");
        let mut q = queue();
        let now = now_ms();
        q.items.push_back(record(now - MAX_AGE - 1));
        q.prune(now);
        assert_eq!(q.items.len(), 1);
        q.items.extend((0..LIMIT).map(|n| record(now - n as u64)));
        q.prune(now);
        assert_eq!(q.items.len(), LIMIT);
        assert_eq!(q.batch().len(), BATCH);
        assert!(!q.complete(&[], Some(429), now));
        assert_eq!(q.retry_at, now + 15_000);
        q.save(&path).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("fake-listener") && !raw.contains("fake-developer"));
        let mut loaded = Queue::load(&path);
        assert_eq!(loaded.items[0].persistent_id, q.items[0].persistent_id);
        assert_eq!(loaded.retry_at, q.retry_at);
        assert!(!loaded.complete(&[], None, q.retry_at));
        assert_eq!(loaded.retry_at, q.retry_at + 30_000);
        let ids: Vec<_> = loaded
            .batch()
            .into_iter()
            .map(|r| r.persistent_id)
            .collect();
        assert!(!loaded.complete(&ids, Some(400), now));
        assert_eq!(loaded.batch().len(), 1);
        assert_eq!(loaded.items.len(), LIMIT);
        assert!(loaded.complete(&ids[..1], Some(204), now));
        assert_eq!(loaded.items.len(), LIMIT - 1);
        assert_eq!(loaded.delay_ms, 0);
        assert_eq!(loaded.retry_at, 0);
    }

    #[track_caller]
    fn wait_for(mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !predicate() {
            assert!(Instant::now() < deadline, "activity worker timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn fixture(path: PathBuf) -> (History, TcpListener, AppleMusic) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/play", listener.local_addr().unwrap());
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();
        let apple = AppleMusic::with_test_base(credentials(), url.clone(), agent);
        let history = History {
            enabled: false,
            session: Session::default(),
            delivery: Worker::start(apple.clone(), path, url).unwrap(),
        };
        (history, listener, apple)
    }

    fn request(listener: &TcpListener, token: &str) -> (TcpStream, serde_json::Value) {
        let mut connection = None;
        wait_for(|| {
            connection = listener.accept().ok();
            connection.is_some()
        });
        let (stream, _) = connection.unwrap();
        // On Windows it takes after the listener.
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = io::BufReader::new(&stream);
        let headers = reader
            .by_ref()
            .lines()
            .map(Result::unwrap)
            .take_while(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
            .to_ascii_lowercase();
        assert!(headers.starts_with("post /play "));
        assert!(headers.contains(&format!("media-user-token: {token}")));
        for expected in [
            "authorization: bearer fake-developer",
            "origin: https://music.apple.com",
            "content-type: application/json",
        ] {
            assert!(headers.contains(expected), "missing {expected}");
        }
        let len = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut bytes = vec![0; len];
        reader.read_exact(&mut bytes).unwrap();
        (stream, serde_json::from_slice(&bytes).unwrap())
    }

    #[test]
    fn reload_retries_a_failed_batch_and_refreshes_home_only_on_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.json");
        let mut q = queue();
        q.items.push_back(record(now_ms()));
        q.save(&path).unwrap();
        let (mut history, listener, apple) = fixture(path.clone());
        history.configure(true, &credentials());
        let (mut stream, body) = request(&listener, "fake-listener");
        assert_eq!(body["client_id"], "JSCLIENT");
        assert_eq!(body["event_type"], "JSPLAY");
        assert_eq!(body["data"].as_array().unwrap().len(), 2);
        assert_eq!(body["data"][0]["developer-token"], "fake-developer");
        assert_eq!(body["data"][0]["user-token"], "fake-listener");
        assert_eq!(body["data"][0]["store-front"], "us");
        stream
            .write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        wait_for(|| Queue::load(&path).retry_at > now_ms());
        assert!(!history.take_home_refresh());
        drop(history);
        let mut saved = Queue::load(&path);
        assert_eq!(saved.items.len(), 2);
        saved.retry_at = now_ms();
        saved.save(&path).unwrap();

        let (mut history, listener, client) = fixture(path.clone());
        client.cache_recommendations(0, "us", "en", crate::MappedRecommendations::default());
        history.configure(true, &apple.credentials());
        let (mut stream, retry) = request(&listener, "fake-listener");
        assert_eq!(
            retry["data"][0]["persistent-id"],
            body["data"][0]["persistent-id"]
        );
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .unwrap();
        wait_for(|| history.take_home_refresh());
        assert!(client.cached_recommendations("us", "en").is_none());
        client.cache_recommendations(0, "us", "en", crate::MappedRecommendations::default());
        assert!(client.cached_recommendations("us", "en").is_none());
        assert!(!history.take_home_refresh());
        drop(history);
        assert!(!path.exists());
    }

    #[test]
    fn sign_out_opt_out_and_new_account_discard_a_saved_backlog() {
        for (enabled, creds) in [
            (true, Credentials::default()),
            (false, credentials()),
            (
                true,
                Credentials {
                    media_user_token: "another-listener".into(),
                    ..credentials()
                },
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("activity.json");
            queue().save(&path).unwrap();
            let (mut history, listener, apple) = fixture(path.clone());
            apple.set_credentials(creds.clone());
            history.configure(enabled, &creds);
            wait_for(|| !path.exists());
            history.configure(true, &credentials());
            drop(history);
            assert!(!path.exists());
            assert!(listener.accept().is_err());
        }
    }

    fn qualified_play(history: &mut History) -> lyra_core::play::PlayTracker {
        history.configure(true, &credentials());
        let mut tracker = lyra_core::play::PlayTracker::default();
        let song = Track {
            id: "123".into(),
            duration_ms: 90_000,
            ..Default::default()
        };
        let mut status = lyra_core::PlayerStatus {
            state: lyra_core::PlayerState::Playing,
            ..Default::default()
        };
        // Feed deterministic samples through the same sink as real transport polls.
        let start = Instant::now() - Duration::from_secs(31);
        let at = now_ms() - 31_000;
        let events = tracker.observe(&song, &status, start, at);
        use lyra_core::play::PlaySink;
        history.on_play_events(&song, &status, at, &events);
        status.position = Duration::from_secs(31);
        tracker.tick(&song, &status, &mut [history]);
        tracker
    }

    #[test]
    fn close_persists_exit_while_start_request_is_stalled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.json");
        let (mut history, listener, _) = fixture(path.clone());
        let mut tracker = qualified_play(&mut history);
        let (_stream, _) = request(&listener, "fake-listener");
        history.finish(tracker.finish(lyra_core::play::EndReason::Exit));
        let start = Instant::now();
        history.close();
        assert!(start.elapsed() < Duration::from_secs(2));
        let saved = Queue::load(&path);
        assert_eq!(saved.items.len(), 2);
        let end = saved.items[1].payload(&credentials(), now_ms());
        assert_eq!(end["ids"]["subscription-adam-id"], "123");
        assert_eq!(end["event-type"], 0);
        assert_eq!(end["start-position-in-milliseconds"], 0);
        assert_eq!(end["end-position-in-milliseconds"], 31_000);
        assert_eq!(end["end-reason-type"], 17);
        assert!(end.get("event-reason-hint-type").is_none());
    }

    #[test]
    fn stalled_post_does_not_block_sign_out_or_send_later_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.json");
        let (mut history, listener, apple) = fixture(path.clone());
        let mut tracker = qualified_play(&mut history);
        let (mut stream, body) = request(&listener, "fake-listener");
        assert_eq!(body["data"][0]["ids"]["subscription-adam-id"], "123");
        history.finish(tracker.finish(lyra_core::play::EndReason::SkipForward));
        wait_for(|| Queue::load(&path).items.len() == 2);
        history.configure(true, &Credentials::default());
        wait_for(|| !path.exists());
        apple.set_credentials(Credentials {
            media_user_token: "another-listener".into(),
            ..credentials()
        });
        history.configure(true, &apple.credentials());
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .unwrap();
        history.delivery.enqueue(vec![record(now_ms())]);
        let (_new, body) = request(&listener, "another-listener");
        assert_eq!(body["data"].as_array().unwrap().len(), 1);
        assert!(!history.take_home_refresh());
    }

    #[cfg(unix)]
    #[test]
    fn spool_dir_and_file_enforce_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let spool_dir = root.path().join("lyra-state");
        let path = spool_dir.join("apple-activity.json");

        queue().save(&path).unwrap();
        assert_eq!(
            fs::metadata(&spool_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Loosen permissions and verify load tightens the file and save tightens both.
        fs::set_permissions(&spool_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let loaded = Queue::load(&path);
        assert_eq!(loaded.items.len(), 1);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        loaded.save(&path).unwrap();
        assert_eq!(
            fs::metadata(&spool_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
