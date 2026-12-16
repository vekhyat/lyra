//! Decoder::alac over raw packets must match Decoder::open on the same file bit for bit.

use lyra_audio::{Decoder, Error, Format, Handoff, PacketSource};
use std::{fs::File, path::PathBuf};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};
use symphonia::core::{
    formats::{FormatReader, TrackType, probe::Hint},
    io::MediaSourceStream,
};

type SourceResult = Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>>;

fn fixture(rate: u32, bits: u32) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/{rate}-{bits}.m4a"))
}

/// The track's packets as a PacketSource, and its ALAC cookie (Symphonia's extra data).
struct Mp4Packets {
    reader: Box<dyn FormatReader>,
    track: u32,
}

impl Mp4Packets {
    fn open(rate: u32, bits: u32) -> (Mp4Packets, Vec<u8>) {
        let file = File::open(fixture(rate, bits)).unwrap();
        let reader = symphonia::default::get_probe()
            .probe(
                &Hint::new(),
                MediaSourceStream::new(Box::new(file), Default::default()),
                Default::default(),
                Default::default(),
            )
            .unwrap();
        let track = reader.default_track(TrackType::Audio).unwrap();
        let cookie = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .and_then(|p| p.extra_data.clone())
            .unwrap()
            .into_vec();
        let track = track.id;
        (Mp4Packets { reader, track }, cookie)
    }
}

impl PacketSource for Mp4Packets {
    fn next_packet(&mut self) -> SourceResult {
        while let Some(packet) = self.reader.next_packet()? {
            if packet.track_id == self.track {
                return Ok(Some(packet.data.into_vec()));
            }
        }
        Ok(None)
    }
}

fn pcm(decoder: &mut Decoder) -> Vec<i32> {
    let mut out = Vec::new();
    while let Some(block) = decoder.next_block().unwrap() {
        out.extend_from_slice(block);
    }
    out
}

/// The ramp tests/decode.rs checks.
fn ramp(bits: u32) -> Vec<i32> {
    let amp = 1_i32 << (bits - 1);
    (0..4129)
        .flat_map(|i| {
            let left = (i * 253) % (2 * amp) - amp;
            let right = amp - 1 - (i * 17) % (2 * amp);
            [left << (32 - bits), right << (32 - bits)]
        })
        .collect()
}

fn verify(rate: u32, bits: u32) {
    let (source, cookie) = Mp4Packets::open(rate, bits);
    assert_eq!(
        cookie.len(),
        24,
        "Symphonia passes the bare ALACSpecificConfig"
    );
    let mut streamed = Decoder::alac(&cookie, Box::new(source)).unwrap();
    assert_eq!(
        streamed.format(),
        Format {
            codec: "alac",
            rate
        }
    );
    let streamed = pcm(&mut streamed);
    let file = pcm(&mut Decoder::open(fixture(rate, bits)).unwrap());
    assert!(streamed == file, "PCM differs from Decoder::open");
    assert!(streamed == ramp(bits), "PCM differs from the expected ramp");
}

#[test]
fn cd_quality_packets_match_the_file() {
    verify(44100, 16);
}

#[test]
fn hi_res_packets_match_the_file() {
    verify(192000, 24);
}

#[test]
fn cookie_inside_its_alac_box_header() {
    let (source, cookie) = Mp4Packets::open(192000, 24);
    let mut boxed = vec![0, 0, 0, 36, b'a', b'l', b'a', b'c', 0, 0, 0, 0];
    boxed.extend_from_slice(&cookie);
    let mut decoder = Decoder::alac(&boxed, Box::new(source)).unwrap();
    assert_eq!(decoder.format().rate, 192000);
    assert!(pcm(&mut decoder) == ramp(24));
}

#[test]
fn bad_cookie_is_rejected() {
    let (source, _) = Mp4Packets::open(44100, 16);
    assert!(Decoder::alac(&[0; 10], Box::new(source)).is_err());
}

/// Yields the first packets of a real track, then fails like a dropped connection.
struct Failing {
    inner: Mp4Packets,
    left: usize,
}

impl PacketSource for Failing {
    fn next_packet(&mut self) -> SourceResult {
        if self.left == 0 {
            return Err("connection reset".into());
        }
        self.left -= 1;
        self.inner.next_packet()
    }
}

#[test]
fn source_errors_propagate_as_stream() {
    let (inner, cookie) = Mp4Packets::open(44100, 16);
    let mut decoder = Decoder::alac(&cookie, Box::new(Failing { inner, left: 1 })).unwrap();
    assert!(!decoder.next_block().unwrap().unwrap().is_empty());
    match decoder.next_block() {
        Err(Error::Stream(e)) => assert_eq!(e.to_string(), "connection reset"),
        Err(e) => panic!("expected Error::Stream, got {e}"),
        Ok(_) => panic!("expected Error::Stream, got a block"),
    }
}

#[test]
fn output_failure_wakes_the_transport_after_publishing_status() {
    let (inner, cookie) = Mp4Packets::open(44100, 16);
    let decoder = Decoder::alac(&cookie, Box::new(Failing { inner, left: 0 })).unwrap();
    let (notify, wake) = std::sync::mpsc::channel();
    let player =
        lyra_audio::Player::open_notifying(decoder, Default::default(), false, move || {
            notify.send(()).unwrap();
        })
        .unwrap();
    wake.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(player.state(), lyra_audio::PlayerState::Failed(_)));
}

fn alac(rate: u32, bits: u32) -> Decoder {
    let (source, cookie) = Mp4Packets::open(rate, bits);
    Decoder::alac(&cookie, Box::new(source)).unwrap()
}

#[test]
fn a_handoff_continues_the_same_audio_without_a_seam() {
    let mut decoder = alac(44100, 16);
    let handoff = decoder.handoff();
    let mut out = decoder.next_block().unwrap().unwrap().to_vec();
    let first = out.len() as u64 / 2;
    assert_eq!(
        handoff.decoded(),
        Duration::from_nanos(first * 1_000_000_000 / 44100)
    );
    // The new source starts at the top, so what was already output is dropped from it.
    handoff.offer(alac(44100, 16), Duration::ZERO);
    out.extend(pcm(&mut decoder));
    assert_eq!(handoff.switches(), 1);
    assert!(out == ramp(16), "the handoff left a seam");
}

#[test]
fn a_handoff_waits_for_its_start() {
    let mut decoder = alac(44100, 16);
    let handoff = decoder.handoff();
    handoff.offer(alac(192000, 24), Duration::from_secs(60));
    assert!(pcm(&mut decoder) == ramp(16));
    assert_eq!(handoff.switches(), 0);
    assert!(handoff.withdraw());
}

#[test]
fn a_handoff_to_another_rate_reports_it() {
    let mut decoder = alac(44100, 16);
    decoder.handoff().offer(alac(192000, 24), Duration::ZERO);
    let mut out = Vec::new();
    while let Some(block) = decoder.next_pcm().unwrap() {
        assert_eq!(block.rate, 192000);
        out.extend_from_slice(block.samples);
    }
    assert_eq!(decoder.format().rate, 192000);
    assert!(out == ramp(24));
}

/// Offers its replacement the moment it fails, like a stalled download cancelled for one.
struct FailsIntoHandoff {
    inner: Failing,
    handoff: Arc<OnceLock<Handoff>>,
    next: Option<Decoder>,
}

impl PacketSource for FailsIntoHandoff {
    fn next_packet(&mut self) -> SourceResult {
        let packet = self.inner.next_packet();
        if packet.is_err()
            && let (Some(handoff), Some(next)) = (self.handoff.get(), self.next.take())
        {
            handoff.offer(next, Duration::ZERO);
        }
        packet
    }
}

#[test]
fn a_failing_source_hands_over_to_the_offer() {
    let (inner, cookie) = Mp4Packets::open(44100, 16);
    let slot = Arc::new(OnceLock::new());
    let source = FailsIntoHandoff {
        inner: Failing { inner, left: 1 },
        handoff: slot.clone(),
        next: Some(alac(44100, 16)),
    };
    let mut decoder = Decoder::alac(&cookie, Box::new(source)).unwrap();
    let _ = slot.set(decoder.handoff());
    assert!(
        pcm(&mut decoder) == ramp(16),
        "the handover lost or repeated audio"
    );
    assert_eq!(slot.get().unwrap().switches(), 1);
}
