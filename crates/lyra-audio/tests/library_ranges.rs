//! Exercise Symphonia's demuxer over the same range reader as library playback.

use lyra_audio::Decoder;
use lyra_stream::{
    Agent,
    catalog::Song,
    library::LibraryReader,
    stream::{Selected, Track},
};
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

struct Server {
    url: String,
    requests: Arc<Mutex<Vec<Range<usize>>>>,
    done: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Server {
    fn start(bytes: Vec<u8>) -> Self {
        Self::serve(bytes, true)
    }

    fn serve(bytes: Vec<u8>, ranges: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let url = format!("http://{}/track-{stamp}", listener.local_addr().unwrap());
        let requests = Arc::<Mutex<Vec<_>>>::default();
        let done = Arc::<AtomicBool>::default();
        let log = requests.clone();
        let stop = done.clone();
        let worker = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let (mut socket, _) = match listener.accept() {
                    Ok(peer) => peer,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                // On Windows it takes after the listener.
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let reader = BufReader::new(&socket);
                let mut range = None;
                for line in reader.lines() {
                    let line = line.unwrap();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        range = Some(value.to_owned());
                    }
                }
                let range = range.expect("expected a bounded byte range");
                let (start, last) = range.split_once('-').unwrap();
                let start = start.parse::<usize>().unwrap();
                let end = (last.parse::<usize>().unwrap() + 1).min(bytes.len());
                log.lock().unwrap().push(start..end);
                if !ranges {
                    write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    )
                    .unwrap();
                    socket.write_all(&bytes).unwrap();
                    continue;
                }
                let response = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    end - 1,
                    bytes.len(),
                    end - start
                );
                // A demuxer seek can close the connection before consuming the body.
                let _ = socket
                    .write_all(response.as_bytes())
                    .and_then(|()| socket.write_all(&bytes[start..end]));
            }
        });
        Self {
            url,
            requests,
            done,
            worker: Some(worker),
        }
    }

    fn decoder(&self, start: Duration) -> Decoder {
        let track = Track {
            song: Song {
                id: "i.Test".into(),
                name: String::new(),
                artist: String::new(),
                album: String::new(),
                duration_ms: 0,
                enhanced_hls: None,
                audio_traits: vec![],
            },
            variant: Selected::File {
                url: self.url.clone(),
            },
            media: None,
            aac: None,
        };
        let reader = LibraryReader::open(Agent::new_with_defaults(), &track, || false).unwrap();
        Decoder::library(reader, start).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        self.worker.take().unwrap().join().unwrap();
    }
}

fn wav(frames: u32) -> Vec<u8> {
    let data = frames * 2;
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + data).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(48_000_u32.to_le_bytes());
    wav.extend(96_000_u32.to_le_bytes());
    wav.extend(2_u16.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data.to_le_bytes());
    for frame in 0..frames {
        wav.extend((frame as i16).to_le_bytes());
    }
    wav
}

#[test]
fn starts_at_the_head_and_seeks_to_a_distant_range() {
    let server = Server::start(wav(960_000));
    {
        let mut decoder = server.decoder(Duration::ZERO);
        assert!(!decoder.next_block().unwrap().unwrap().is_empty());
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].start, 0);
        assert!(requests[0].end < 300_000);
    }

    let mut decoder = server.decoder(Duration::from_secs(17));
    let block = decoder.next_block().unwrap().unwrap();
    let expected = (816_000_u32 as i16 as i32) << 16;
    assert_eq!(&block[..2], &[expected, expected]);
    let requests = server.requests.lock().unwrap();
    assert!(requests.iter().skip(1).any(|r| r.start >= 1_600_000));
    assert!(
        requests
            .iter()
            .all(|r| r.start == 0 || r.start >= 1_600_000)
    );
}

fn mp4_with_tail_index() -> (Vec<u8>, usize) {
    let fixture = include_bytes!("fixtures/aac-loud.m4a");
    let mdat = fixture
        .windows(4)
        .position(|window| window == b"mdat")
        .unwrap()
        - 4;
    let moov = fixture
        .windows(4)
        .position(|window| window == b"moov")
        .unwrap()
        - 4;
    let padding = 2 << 20;
    let mut file = fixture[..moov].to_vec();
    file[mdat..mdat + 4].copy_from_slice(&((moov - mdat + padding) as u32).to_be_bytes());
    file.resize(moov + padding, 0);
    file.extend(&fixture[moov..]);
    (file, moov + padding)
}

#[test]
fn mp4_tail_index_plays_from_one_full_response_when_ranges_are_ignored() {
    let (file, _) = mp4_with_tail_index();
    let server = Server::serve(file, false);
    let mut decoder = server.decoder(Duration::ZERO);
    assert_eq!(decoder.format().codec, "aac");
    assert!(!decoder.next_block().unwrap().unwrap().is_empty());
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[test]
fn mp4_reads_its_tail_index_before_playing_without_fetching_the_middle() {
    let (file, index) = mp4_with_tail_index();
    let server = Server::start(file);

    let mut decoder = server.decoder(Duration::ZERO);
    assert_eq!(decoder.format().codec, "aac");
    assert!(!decoder.next_block().unwrap().unwrap().is_empty());
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0].start, 0);
    // Symphonia can start the tail request before the atom to fill its seekback buffer.
    let tail = index - (128 << 10);
    assert!(
        requests
            .iter()
            .any(|r| r.start >= tail && r.contains(&index)),
        "no range covered the tail index: {requests:?}"
    );
    assert!(
        requests.iter().all(|r| r.end <= 300_000 || r.start >= tail),
        "fetched the skipped media data: {requests:?}"
    );
}

#[test]
fn alac_upload_reports_the_cookie_bit_depth() {
    let file = include_bytes!("fixtures/192000-24.m4a");
    let server = Server::start(file.to_vec());
    let decoder = server.decoder(Duration::ZERO);
    assert_eq!(decoder.format().codec, "alac");
    assert_eq!(decoder.format().rate, 192_000);
    assert_eq!(decoder.alac_bit_depth(), Some(24));
}
