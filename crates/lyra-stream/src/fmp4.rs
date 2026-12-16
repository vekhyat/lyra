//! Streaming fragmented-MP4 (ISO-BMFF) reader for Apple Music ALAC and AAC.
//!
//! Reads the init segment (`ftyp`/`moov`) and then `moof`+`mdat` pairs from any
//! [`std::io::Read`] without seeking. Every size read from the file is bounded:
//! malformed input yields [`crate::Error::Mp4`], never a panic or a huge allocation.

use std::io::Read;
use std::ops::Range;

use crate::{Error, Result};

/// Largest box loaded into memory (or skipped).
const MAX_BOX: u64 = 64 << 20;
/// Limit upfront allocation from an untrusted length. Larger boxes grow as read.
const MAX_BOX_PREALLOC: u64 = 2 << 20;
/// Most samples accepted in one fragment.
const MAX_SAMPLES: usize = 1 << 18;
/// Top-level boxes read while looking for `moov`.
const MAX_INIT_BOXES: usize = 64;
/// PIFF 1.1 SampleEncryptionBox user type.
const PIFF_SENC: [u8; 16] = [
    0xa2, 0x39, 0x4f, 0x52, 0x5a, 0x9b, 0x4f, 0x14, 0xa2, 0x44, 0x6c, 0x42, 0x7c, 0x64, 0x8d, 0xf4,
];

/// Track encryption defaults ('tenc').
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tenc {
    pub crypt_blocks: u8,
    pub skip_blocks: u8,
    pub per_sample_iv_size: u8,
    pub constant_iv: Vec<u8>,
    pub kid: [u8; 16],
}

/// The parsed init segment of the (single) audio track.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Init {
    pub track_id: u32,
    pub timescale: u32,
    /// Original format: `b"alac"` or `b"mp4a"` (from 'frma' when encrypted).
    pub codec: [u8; 4],
    /// What the decoder needs, exactly as Symphonia's isomp4 demuxer passes it
    /// as `extra_data`:
    /// - ALAC: the 'alac' box payload after its version/flags, the 24- or 48-byte
    ///   ALACSpecificConfig ("magic cookie").
    /// - AAC: the 'esds' DecoderSpecificInfo, an AudioSpecificConfig (Apple's
    ///   has 6 trailing bytes after the 2-byte AAC-LC config; decoders ignore them).
    pub codec_config: Vec<u8>,
    /// ALAC: from the cookie (the sample entry's 16.16 rate cannot hold > 65535).
    /// AAC: from the AudioSpecificConfig.
    pub sample_rate: u32,
    pub channels: u8,
    /// ALAC: from the cookie. AAC: 16 (the sample entry's nominal size).
    pub bits: u8,
    /// None = clear track.
    pub tenc: Option<Tenc>,
    /// 'trex' defaults.
    pub default_sample_description_index: u32,
    pub default_sample_duration: u32,
    pub default_sample_size: u32,
    /// 'mdhd' duration in timescale units (may be 0 in CMAF).
    pub duration: u64,
    /// Media time the edit list starts at ('elst' media_time of the first
    /// non-empty edit), in timescale units: AAC encoder delay ("priming"),
    /// 2112 samples on Apple Music. 0 without an edit list.
    pub priming: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    /// Byte range into [`Fragment::data`].
    pub range: Range<usize>,
    pub duration: u32,
    /// Per-sample IV, empty when the track uses a constant IV.
    pub iv: Vec<u8>,
    /// (clear, protected) byte counts; empty = whole sample protected.
    pub subsamples: Vec<(u16, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fragment {
    pub sequence: u32,
    /// Decode time of the first sample in timescale units ('tfdt', else the
    /// running total of the previous fragments read by this reader).
    pub decode_time: u64,
    /// 1-based 'stsd' entry these samples use ('tfhd', else 'trex'). Apple
    /// Music has one entry per FairPlay key: 1 = the prefetch key, 2 = the
    /// track key, in the order the playlist lists them.
    pub sample_description_index: u32,
    /// The 'mdat' payload.
    pub data: Vec<u8>,
    pub samples: Vec<Sample>,
}

pub struct Reader<R: Read> {
    input: R,
    pos: u64,
    init: Init,
    next_decode_time: u64,
    /// Unread contiguous samples of the current mdat, in reverse order for pop().
    remaining: Option<Fragment>,
}

fn bad(msg: impl Into<String>) -> Error {
    Error::Mp4(msg.into())
}

fn fourcc(t: [u8; 4]) -> String {
    t.iter()
        .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' })
        .collect()
}

struct TopHeader {
    typ: [u8; 4],
    /// Absolute offset of the box start.
    start: u64,
    /// Body length after the header; None = extends to end of stream.
    body: Option<u64>,
}

impl<R: Read> Reader<R> {
    /// Reads ftyp/moov (skipping unknown boxes) and returns the parsed init.
    pub fn new(input: R) -> Result<(Self, Init)> {
        let mut reader = Reader {
            input,
            pos: 0,
            init: Init::default(),
            next_decode_time: 0,
            remaining: None,
        };
        for _ in 0..MAX_INIT_BOXES {
            let Some(h) = reader.read_header()? else {
                return Err(bad("no moov box before end of stream"));
            };
            if &h.typ == b"moov" {
                let body = reader.read_body(&h)?;
                let init = parse_moov(&body)?;
                reader.init = init.clone();
                return Ok((reader, init));
            }
            reader.skip_body(&h)?;
        }
        Err(bad(format!(
            "no moov box in the first {MAX_INIT_BOXES} boxes"
        )))
    }

    /// Continue reading fragments from `input`, whose first byte is at absolute
    /// file offset `position` (e.g. a byte-range request for a later segment).
    /// Fragments without 'tfdt' get decode times counted from 0.
    pub fn resume(input: R, init: Init, position: u64) -> Self {
        Reader {
            input,
            pos: position,
            init,
            next_decode_time: 0,
            remaining: None,
        }
    }

    pub fn init(&self) -> &Init {
        &self.init
    }

    /// Bytes consumed so far (absolute file offset when created with [`Reader::resume`]).
    pub fn position(&self) -> u64 {
        self.pos
    }

    /// Next moof+mdat. Ok(None) at clean EOF. Skips styp/sidx/free/prft/emsg/uuid boxes between fragments.
    pub fn next_fragment(&mut self) -> Result<Option<Fragment>> {
        self.read_fragment(false)
    }

    /// Playback only. Yield roughly 1/16 second at a time so a decoder can start
    /// before a multi-megabyte mdat arrives. The bool marks a new HLS fragment:
    /// batches within it share a key and must not advance the segment counter.
    pub(crate) fn next_batch(&mut self) -> Result<Option<(Fragment, bool)>> {
        let first = self.remaining.is_none();
        let mut fragment = match self.remaining.take() {
            Some(rest) => rest,
            None => {
                let Some(mut fragment) = self.read_fragment(true)? else {
                    return Ok(None);
                };
                // Unknown lengths and non-contiguous layouts use the whole-box path.
                if !fragment.data.is_empty() || fragment.samples.is_empty() {
                    return Ok(Some((fragment, true)));
                }
                fragment.samples.reverse();
                fragment
            }
        };
        let mut batch = Fragment {
            sequence: fragment.sequence,
            decode_time: fragment.decode_time,
            sample_description_index: fragment.sample_description_index,
            samples: Vec::new(),
            data: Vec::new(),
        };
        let start = fragment.samples.last().unwrap().range.start;
        let mut ticks = 0u64;
        let mut len = 0;
        while let Some(mut sample) = fragment.samples.pop() {
            ticks += u64::from(sample.duration);
            sample.range = sample.range.start - start..sample.range.end - start;
            len = sample.range.end;
            batch.samples.push(sample);
            // Some files omit sample durations. Still deliver packets after
            // one 64 KiB download chunk instead of waiting for the whole box.
            if ticks * 16 >= u64::from(self.init.timescale) || len >= 64 << 10 {
                break;
            }
        }
        fragment.decode_time = fragment.decode_time.saturating_add(ticks);
        if !fragment.samples.is_empty() {
            self.remaining = Some(fragment);
        }
        batch.data = self.read_box_data(*b"mdat", Some(len as u64))?;
        Ok(Some((batch, first)))
    }

    fn read_fragment(&mut self, incremental: bool) -> Result<Option<Fragment>> {
        let mut moof: Option<(u64, Vec<u8>)> = None;
        loop {
            let Some(h) = self.read_header()? else {
                return match moof {
                    Some(_) => Err(bad("moof without mdat at end of stream")),
                    None => Ok(None),
                };
            };
            match &h.typ {
                b"moof" => {
                    if moof.is_some() {
                        return Err(bad("moof without mdat"));
                    }
                    let body = self.read_body(&h)?;
                    moof = Some((h.start, body));
                }
                b"mdat" => {
                    let Some((moof_start, moof_body)) = moof.take() else {
                        return Err(bad(format!("mdat without a preceding moof at {}", h.start)));
                    };
                    let payload_start = self.pos;
                    let Some(len) = h.body else {
                        let data = self.read_body(&h)?;
                        let mut frag = self.build_fragment(
                            moof_start,
                            &moof_body,
                            payload_start,
                            data.len() as u64,
                        )?;
                        frag.data = data;
                        return Ok(Some(frag));
                    };
                    let mut frag =
                        self.build_fragment(moof_start, &moof_body, payload_start, len)?;
                    // Only stream tightly packed samples in file order. Other layouts
                    // need random access, e.g. multiple truns with reordered offsets.
                    if !incremental || !packed(&frag.samples, len) {
                        frag.data = self.read_body(&h)?;
                    }
                    return Ok(Some(frag));
                }
                other => {
                    if !matches!(
                        other,
                        b"styp"
                            | b"sidx"
                            | b"free"
                            | b"skip"
                            | b"prft"
                            | b"emsg"
                            | b"uuid"
                            | b"ssix"
                    ) {
                        log::debug!("fmp4: skipping '{}' box", fourcc(*other));
                    }
                    self.skip_body(&h)?;
                }
            }
        }
    }

    /// Fill `buf` as far as possible; returns bytes read (short only at EOF).
    fn fill(&mut self, buf: &mut [u8]) -> Result<usize> {
        let mut n = 0;
        while n < buf.len() {
            match self.input.read(&mut buf[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.pos += n as u64;
        Ok(n)
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        if self.fill(buf)? != buf.len() {
            return Err(bad("truncated box header"));
        }
        Ok(())
    }

    fn read_header(&mut self) -> Result<Option<TopHeader>> {
        let start = self.pos;
        let mut h = [0u8; 8];
        match self.fill(&mut h)? {
            0 => return Ok(None),
            8 => {}
            _ => return Err(bad("truncated box header")),
        }
        let size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        let typ = [h[4], h[5], h[6], h[7]];
        let body = match size {
            0 => None,
            1 => {
                let mut l = [0u8; 8];
                self.read_exact(&mut l)?;
                let large = u64::from_be_bytes(l);
                Some(
                    large
                        .checked_sub(16)
                        .ok_or_else(|| bad("box largesize below header size"))?,
                )
            }
            2..=7 => {
                return Err(bad(format!(
                    "'{}' box size {size} below header size",
                    fourcc(typ)
                )));
            }
            s => Some(u64::from(s) - 8),
        };
        if body.is_some_and(|b| b > MAX_BOX) {
            return Err(bad(format!("'{}' box larger than 64 MiB", fourcc(typ))));
        }
        Ok(Some(TopHeader { typ, start, body }))
    }

    fn read_body(&mut self, h: &TopHeader) -> Result<Vec<u8>> {
        self.read_box_data(h.typ, h.body)
    }

    fn read_box_data(&mut self, typ: [u8; 4], body: Option<u64>) -> Result<Vec<u8>> {
        let limit = body.unwrap_or(MAX_BOX + 1);
        let mut v = Vec::with_capacity(body.unwrap_or(0).min(MAX_BOX_PREALLOC) as usize);
        let n = (&mut self.input).take(limit).read_to_end(&mut v)?;
        self.pos += n as u64;
        match body {
            Some(len) if (n as u64) < len => Err(bad(format!("truncated '{}' box", fourcc(typ)))),
            None if n as u64 > MAX_BOX => {
                Err(bad(format!("'{}' box larger than 64 MiB", fourcc(typ))))
            }
            _ => Ok(v),
        }
    }

    fn skip_body(&mut self, h: &TopHeader) -> Result<()> {
        let limit = h.body.unwrap_or(MAX_BOX + 1);
        let n = std::io::copy(&mut (&mut self.input).take(limit), &mut std::io::sink())?;
        self.pos += n;
        match h.body {
            Some(len) if n < len => Err(bad(format!("truncated '{}' box", fourcc(h.typ)))),
            None if n > MAX_BOX => Err(bad(format!("'{}' box larger than 64 MiB", fourcc(h.typ)))),
            _ => Ok(()),
        }
    }

    fn build_fragment(
        &mut self,
        moof_start: u64,
        moof: &[u8],
        payload_start: u64,
        payload_len: u64,
    ) -> Result<Fragment> {
        let mut sequence = 0;
        let mut traf = None;
        for child in children(moof)? {
            match &child.typ {
                b"mfhd" => {
                    let mut c = Cur::new(child.body);
                    c.full_header()?;
                    sequence = c.u32()?;
                }
                b"traf" => {
                    let t = parse_traf(child.body)?;
                    if t.tfhd.track_id == self.init.track_id && traf.is_none() {
                        traf = Some(t);
                    }
                }
                _ => {}
            }
        }
        let traf =
            traf.ok_or_else(|| bad(format!("moof has no traf for track {}", self.init.track_id)))?;
        let tfhd = &traf.tfhd;

        let base = tfhd.base_data_offset.unwrap_or(moof_start);
        let payload_end = payload_start
            .checked_add(payload_len)
            .ok_or_else(|| bad("mdat offset overflow"))?;
        let mut next = base;
        let sample_count = traf
            .truns
            .iter()
            .try_fold(0usize, |count, trun| {
                count.checked_add(trun.count).filter(|&n| n <= MAX_SAMPLES)
            })
            .ok_or_else(|| bad("too many samples in fragment"))?;
        let mut samples = Vec::with_capacity(sample_count.min(1024));
        for trun in &traf.truns {
            if let Some(off) = trun.data_offset {
                next = u64::try_from(i128::from(base) + i128::from(off))
                    .map_err(|_| bad("trun data offset before start of file"))?;
            }
            let default_size = tfhd
                .default_sample_size
                .unwrap_or(self.init.default_sample_size);
            let default_duration = tfhd
                .default_sample_duration
                .unwrap_or(self.init.default_sample_duration);
            let mut entries = Cur::new(trun.entries);
            for _ in 0..trun.count {
                let duration = if trun.flags & 0x100 != 0 {
                    entries.u32()?
                } else {
                    default_duration
                };
                let size = if trun.flags & 0x200 != 0 {
                    entries.u32()?
                } else {
                    default_size
                };
                entries.skip(trun.trailing_bytes)?;
                let end = next
                    .checked_add(u64::from(size))
                    .ok_or_else(|| bad("sample offset overflow"))?;
                if next < payload_start || end > payload_end {
                    return Err(bad(format!(
                        "sample {} (bytes {next}..{end}) outside mdat payload {payload_start}..{payload_end}",
                        samples.len()
                    )));
                }
                let rel = (next - payload_start) as usize;
                samples.push(Sample {
                    range: rel..rel + size as usize,
                    duration,
                    iv: Vec::new(),
                    subsamples: Vec::new(),
                });
                next = end;
            }
        }

        if let Some(tenc) = &self.init.tenc {
            attach_encryption(tenc, traf.senc, &mut samples)?;
        }

        let decode_time = traf.decode_time.unwrap_or(self.next_decode_time);
        let total: u64 = samples.iter().map(|s| u64::from(s.duration)).sum();
        self.next_decode_time = decode_time.saturating_add(total);
        let sample_description_index = tfhd
            .sample_description_index
            .unwrap_or(self.init.default_sample_description_index)
            .max(1);
        Ok(Fragment {
            sequence,
            decode_time,
            sample_description_index,
            data: Vec::new(),
            samples,
        })
    }
}

fn packed(samples: &[Sample], len: u64) -> bool {
    let mut next = 0;
    for sample in samples {
        if sample.range.start != next {
            return false;
        }
        next = sample.range.end;
    }
    next as u64 == len
}

/// Assign senc IVs/subsamples to samples with bounds and consistency checks.
fn attach_encryption(tenc: &Tenc, senc: Option<RawSenc<'_>>, samples: &mut [Sample]) -> Result<()> {
    let Some(raw) = senc else {
        // CMAF (ISO/IEC 23000-19 8.2.2.1) omits senc for constant-IV full-sample cbcs.
        if tenc.per_sample_iv_size != 0 || tenc.constant_iv.is_empty() {
            return Err(bad("no senc box in traf"));
        }
        return Ok(());
    };
    let senc = parse_senc(raw, tenc.per_sample_iv_size)?;
    let n = samples.len();
    if senc.has_subsamples && senc.count != 0 && (senc.count as usize) < n {
        return Err(bad(format!(
            "senc has {} subsample entries for {n} samples",
            senc.count
        )));
    }
    if senc.iv_size != 0 && (senc.count as usize) < n {
        return Err(bad(format!("senc has {} IVs for {n} samples", senc.count)));
    }
    for (sample, (iv, subs)) in samples.iter_mut().zip(senc.entries) {
        sample.iv = iv;
        sample.subsamples = subs;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// In-memory box parsing

struct Cur<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cur<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Cur { buf, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            return Err(bad("box body too short"));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.bytes(N)?);
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.array()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.array()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.array()?))
    }
    fn skip(&mut self, n: usize) -> Result<()> {
        self.bytes(n).map(|_| ())
    }
    /// (version, flags)
    fn full_header(&mut self) -> Result<(u8, u32)> {
        let v = self.u32()?;
        Ok(((v >> 24) as u8, v & 0x00ff_ffff))
    }
    fn rest(&mut self) -> &'a [u8] {
        let s = &self.buf[self.pos..];
        self.pos = self.buf.len();
        s
    }
}

struct Child<'a> {
    typ: [u8; 4],
    /// Body after the size/type (and largesize) header; for 'uuid' boxes the
    /// 16-byte user type is still at the front.
    body: &'a [u8],
}

fn children(buf: &[u8]) -> Result<Vec<Child<'_>>> {
    let mut out = Vec::new();
    let mut c = Cur::new(buf);
    while c.remaining() > 0 {
        if c.remaining() < 8 {
            return Err(bad("truncated child box header"));
        }
        let size = c.u32()?;
        let typ = c.array::<4>()?;
        let body_len = match size {
            0 => c.remaining(),
            1 => {
                let large = c.u64()?;
                let b = large
                    .checked_sub(16)
                    .ok_or_else(|| bad("child largesize below header size"))?;
                usize::try_from(b).map_err(|_| bad("child box too large"))?
            }
            2..=7 => {
                return Err(bad(format!(
                    "'{}' box size {size} below header size",
                    fourcc(typ)
                )));
            }
            s => s as usize - 8,
        };
        if body_len > c.remaining() {
            return Err(bad(format!("'{}' box overruns its parent", fourcc(typ))));
        }
        out.push(Child {
            typ,
            body: c.bytes(body_len)?,
        });
    }
    Ok(out)
}

fn child<'a>(kids: &[Child<'a>], typ: &[u8; 4]) -> Option<&'a [u8]> {
    kids.iter().find(|c| &c.typ == typ).map(|c| c.body)
}

fn require<'a>(kids: &[Child<'a>], typ: &[u8; 4], parent: &str) -> Result<&'a [u8]> {
    child(kids, typ).ok_or_else(|| bad(format!("{parent} has no '{}' box", fourcc(*typ))))
}

struct Track {
    track_id: u32,
    timescale: u32,
    duration: u64,
    priming: u64,
    entry: SampleEntry,
}

struct SampleEntry {
    codec: [u8; 4],
    config: Vec<u8>,
    /// The sample entry's own channel count.
    channels: u16,
    tenc: Option<Tenc>,
}

fn parse_moov(body: &[u8]) -> Result<Init> {
    let kids = children(body)?;
    let mut track = None;
    for trak in kids.iter().filter(|c| &c.typ == b"trak") {
        if let Some(t) = parse_trak(trak.body)? {
            track = Some(t);
            break;
        }
    }
    let track = track.ok_or_else(|| bad("moov has no audio track"))?;

    let (
        mut default_sample_description_index,
        mut default_sample_duration,
        mut default_sample_size,
    ) = (1, 0, 0);
    if let Some(mvex) = child(&kids, b"mvex") {
        for trex in children(mvex)?.iter().filter(|c| &c.typ == b"trex") {
            let mut c = Cur::new(trex.body);
            c.full_header()?;
            if c.u32()? == track.track_id {
                default_sample_description_index = c.u32()?;
                default_sample_duration = c.u32()?;
                default_sample_size = c.u32()?;
                break;
            }
        }
    }

    let entry = track.entry;
    let (sample_rate, channels, bits) = if &entry.codec == b"alac" {
        alac_format(&entry.config)?
    } else {
        aac_format(&entry.config, entry.channels)?
    };
    Ok(Init {
        track_id: track.track_id,
        timescale: track.timescale,
        codec: entry.codec,
        codec_config: entry.config,
        sample_rate,
        channels,
        bits,
        tenc: entry.tenc,
        default_sample_description_index,
        default_sample_duration,
        default_sample_size,
        duration: track.duration,
        priming: track.priming,
    })
}

/// (rate, channels, bits) from an ALACSpecificConfig: frameLength u32,
/// compatibleVersion, bitDepth, pb, mb, kb, numChannels, maxRun u16,
/// maxFrameBytes u32, avgBitRate u32, sampleRate u32.
fn alac_format(cookie: &[u8]) -> Result<(u32, u8, u8)> {
    let bits = cookie[5];
    let channels = cookie[9];
    let sample_rate = u32::from_be_bytes([cookie[20], cookie[21], cookie[22], cookie[23]]);
    if bits == 0 || bits > 32 || channels == 0 || channels > 8 || sample_rate == 0 {
        return Err(bad(format!(
            "invalid ALAC config ({bits} bits, {channels} channels, {sample_rate} Hz)"
        )));
    }
    Ok((sample_rate, channels, bits))
}

/// ISO/IEC 14496-3 Table 1.18 sampling frequencies.
const AAC_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// (rate, channels, 16) from an AAC-LC AudioSpecificConfig. Channel
/// configuration 0 (a program config element) or a reserved one falls back to
/// the sample entry. Only AAC-LC (object type 2) is accepted: it is the only
/// profile Symphonia decodes, and HE-AAC must not be played as LC.
fn aac_format(asc: &[u8], entry_channels: u16) -> Result<(u32, u8, u8)> {
    let mut bits = Bits::new(asc);
    let mut object_type = bits.take(5)?;
    if object_type == 31 {
        object_type = 32 + bits.take(6)?;
    }
    if object_type != 2 {
        return Err(Error::Unavailable(format!(
            "AAC object type {object_type} (only AAC-LC is supported)"
        )));
    }
    let rate = match bits.take(4)? {
        15 => bits.take(24)?,
        i => AAC_RATES.get(i as usize).copied().unwrap_or(0),
    };
    let channels = match bits.take(4)? {
        c @ 1..=6 => c as u16,
        7 => 8,
        _ => entry_channels,
    };
    if !(8000..=96000).contains(&rate) || channels == 0 || channels > 8 {
        return Err(bad(format!(
            "invalid AAC config ({channels} channels, {rate} Hz)"
        )));
    }
    Ok((rate, channels as u8, 16))
}

/// MSB-first bit reader over a short config.
struct Bits<'a> {
    buf: &'a [u8],
    bit: usize,
}

impl<'a> Bits<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Bits { buf, bit: 0 }
    }
    fn take(&mut self, n: usize) -> Result<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = self
                .buf
                .get(self.bit / 8)
                .ok_or_else(|| bad("AudioSpecificConfig too short"))?;
            v = v << 1 | u32::from(byte >> (7 - self.bit % 8) & 1);
            self.bit += 1;
        }
        Ok(v)
    }
}

/// None for non-audio tracks.
fn parse_trak(body: &[u8]) -> Result<Option<Track>> {
    let kids = children(body)?;
    let mdia = children(require(&kids, b"mdia", "trak")?)?;
    if let Some(hdlr) = child(&mdia, b"hdlr") {
        let mut c = Cur::new(hdlr);
        c.full_header()?;
        c.skip(4)?;
        if &c.array::<4>()? != b"soun" {
            return Ok(None);
        }
    }

    let mut c = Cur::new(require(&kids, b"tkhd", "trak")?);
    let (v, _) = c.full_header()?;
    c.skip(if v == 1 { 16 } else { 8 })?;
    let track_id = c.u32()?;

    let mut c = Cur::new(require(&mdia, b"mdhd", "mdia")?);
    let (v, _) = c.full_header()?;
    let (timescale, duration) = if v == 1 {
        c.skip(16)?;
        (c.u32()?, c.u64()?)
    } else {
        c.skip(8)?;
        let ts = c.u32()?;
        let d = c.u32()?;
        // All ones = unknown duration.
        (ts, if d == u32::MAX { 0 } else { u64::from(d) })
    };
    if timescale == 0 {
        return Err(bad("mdhd timescale is 0"));
    }
    let priming = match child(&kids, b"edts") {
        Some(edts) => match child(&children(edts)?, b"elst") {
            Some(elst) => parse_elst(elst)?,
            None => 0,
        },
        None => 0,
    };

    let minf = children(require(&mdia, b"minf", "mdia")?)?;
    let stbl = children(require(&minf, b"stbl", "minf")?)?;
    let entry = parse_stsd(require(&stbl, b"stsd", "stbl")?)?;
    Ok(Some(Track {
        track_id,
        timescale,
        duration,
        priming,
        entry,
    }))
}

/// media_time of the first non-empty edit (empty edits, media_time -1, only
/// delay presentation). 0 when every edit is empty.
fn parse_elst(body: &[u8]) -> Result<u64> {
    let mut c = Cur::new(body);
    let (version, _) = c.full_header()?;
    let count = c.u32()?;
    for _ in 0..count {
        let media_time = if version == 1 {
            c.skip(8)?;
            c.u64()? as i64
        } else {
            c.skip(4)?;
            i64::from(c.u32()? as i32)
        };
        c.skip(4)?; // media_rate
        if media_time >= 0 {
            return Ok(media_time as u64);
        }
    }
    Ok(0)
}

fn parse_stsd(body: &[u8]) -> Result<SampleEntry> {
    let mut c = Cur::new(body);
    c.full_header()?;
    let _count = c.u32()?;
    let mut first: Option<SampleEntry> = None;
    let mut tenc = None;
    for entry in children(c.rest())? {
        let e = parse_audio_entry(entry.typ, entry.body)?;
        // Apple ships two entries (one per key); the last encrypted entry's
        // tenc wins and the codec config comes from the first.
        if e.tenc.is_some() {
            tenc.clone_from(&e.tenc);
        }
        match &first {
            Some(f) if f.codec != e.codec => {
                return Err(bad("stsd entries have different codecs"));
            }
            Some(_) => {}
            None => first = Some(e),
        }
    }
    let mut entry = first.ok_or_else(|| bad("stsd has no sample entry"))?;
    entry.tenc = tenc;
    Ok(entry)
}

fn unsupported_codec(codec: [u8; 4]) -> Error {
    Error::Unavailable(format!(
        "codec '{}' (only ALAC and AAC are supported)",
        fourcc(codec)
    ))
}

fn parse_audio_entry(typ: [u8; 4], body: &[u8]) -> Result<SampleEntry> {
    if !matches!(&typ, b"enca" | b"alac" | b"mp4a") {
        return Err(unsupported_codec(typ));
    }
    let mut c = Cur::new(body);
    c.skip(8)?; // reserved, data_reference_index
    let version = c.u16()?;
    c.skip(6)?; // revision, vendor
    let channels = c.u16()?;
    c.skip(10)?; // sample size, pre_defined, reserved, rate
    match version {
        0 => {}
        1 => c.skip(16)?,
        2 => c.skip(36)?,
        v => return Err(bad(format!("unknown audio sample entry version {v}"))),
    }
    let kids = children(c.rest())?;

    let mut codec = typ;
    let mut tenc = None;
    if &typ == b"enca" {
        let sinf = children(require(&kids, b"sinf", "enca")?)?;
        let mut f = Cur::new(require(&sinf, b"frma", "sinf")?);
        codec = f.array()?;
        let mut s = Cur::new(require(&sinf, b"schm", "sinf")?);
        s.full_header()?;
        let scheme = s.array::<4>()?;
        if &scheme != b"cbcs" {
            return Err(Error::Unavailable(format!(
                "encryption scheme '{}'",
                fourcc(scheme)
            )));
        }
        let schi = children(require(&sinf, b"schi", "sinf")?)?;
        tenc = parse_tenc(require(&schi, b"tenc", "schi")?)?;
    }
    let config = match &codec {
        b"alac" => {
            let mut a = Cur::new(require(&kids, b"alac", "ALAC sample entry")?);
            a.full_header()?;
            let cookie = a.rest();
            if cookie.len() != 24 && cookie.len() != 48 {
                return Err(bad(format!(
                    "ALAC magic cookie is {} bytes (want 24 or 48)",
                    cookie.len()
                )));
            }
            cookie.to_vec()
        }
        b"mp4a" => parse_esds(require(&kids, b"esds", "AAC sample entry")?)?,
        _ => return Err(unsupported_codec(codec)),
    };
    Ok(SampleEntry {
        codec,
        config,
        channels,
        tenc,
    })
}

/// ISO/IEC 14496-1 descriptor tags inside 'esds'.
const ES_DESCRIPTOR: u8 = 0x03;
const DECODER_CONFIG: u8 = 0x04;
const DECODER_SPECIFIC_INFO: u8 = 0x05;
/// objectTypeIndication for ISO/IEC 14496-3 (MPEG-4) audio.
const MPEG4_AUDIO: u8 = 0x40;

/// 'esds' → the DecoderSpecificInfo bytes (the AudioSpecificConfig).
fn parse_esds(body: &[u8]) -> Result<Vec<u8>> {
    let mut c = Cur::new(body);
    c.full_header()?;
    let mut es = Cur::new(descriptor(&mut c, ES_DESCRIPTOR)?);
    es.skip(2)?; // ES_ID
    let flags = es.u8()?;
    if flags & 0x80 != 0 {
        es.skip(2)?; // dependsOn_ES_ID
    }
    if flags & 0x40 != 0 {
        let len = es.u8()?;
        es.skip(usize::from(len))?; // URL
    }
    if flags & 0x20 != 0 {
        es.skip(2)?; // OCR_ES_Id
    }
    let mut dc = Cur::new(descriptor(&mut es, DECODER_CONFIG)?);
    let object_type = dc.u8()?;
    if object_type != MPEG4_AUDIO {
        return Err(Error::Unavailable(format!(
            "esds object type 0x{object_type:02x} (only MPEG-4 audio is supported)"
        )));
    }
    dc.skip(12)?; // streamType, bufferSizeDB, maxBitrate, avgBitrate
    let asc = descriptor(&mut dc, DECODER_SPECIFIC_INFO)?;
    if asc.len() < 2 {
        return Err(bad("AudioSpecificConfig shorter than 2 bytes"));
    }
    Ok(asc.to_vec())
}

/// Reads one descriptor (tag, 1–4 byte expandable size, body) at the cursor,
/// skipping descriptors with other tags. Errors if none with `want` remains.
fn descriptor<'a>(c: &mut Cur<'a>, want: u8) -> Result<&'a [u8]> {
    while c.remaining() > 0 {
        let tag = c.u8()?;
        let mut len = 0usize;
        for i in 0..4 {
            let b = c.u8()?;
            len = len << 7 | usize::from(b & 0x7f);
            if b & 0x80 == 0 {
                break;
            }
            if i == 3 {
                return Err(bad("esds descriptor size longer than 4 bytes"));
            }
        }
        let body = c.bytes(len)?;
        if tag == want {
            return Ok(body);
        }
    }
    Err(bad(format!("esds has no descriptor with tag {want}")))
}

/// None when the track is marked unprotected.
fn parse_tenc(body: &[u8]) -> Result<Option<Tenc>> {
    let mut c = Cur::new(body);
    let (version, _) = c.full_header()?;
    c.skip(1)?;
    let pattern = c.u8()?;
    let (crypt_blocks, skip_blocks) = if version == 0 {
        (0, 0)
    } else {
        (pattern >> 4, pattern & 0x0f)
    };
    let is_protected = c.u8()?;
    let per_sample_iv_size = c.u8()?;
    let kid = c.array::<16>()?;
    if !matches!(per_sample_iv_size, 0 | 8 | 16) {
        return Err(bad(format!("tenc per-sample IV size {per_sample_iv_size}")));
    }
    if is_protected == 0 {
        return Ok(None);
    }
    let mut constant_iv = Vec::new();
    if per_sample_iv_size == 0 {
        let n = c.u8()? as usize;
        constant_iv = c.bytes(n)?.to_vec();
    }
    Ok(Some(Tenc {
        crypt_blocks,
        skip_blocks,
        per_sample_iv_size,
        constant_iv,
        kid,
    }))
}

#[derive(Default)]
struct Tfhd {
    track_id: u32,
    base_data_offset: Option<u64>,
    sample_description_index: Option<u32>,
    default_sample_duration: Option<u32>,
    default_sample_size: Option<u32>,
}

struct Trun<'a> {
    data_offset: Option<i32>,
    count: usize,
    flags: u32,
    /// Sample flags and composition time offset, neither needed by this reader.
    trailing_bytes: usize,
    entries: &'a [u8],
}

#[derive(Clone, Copy)]
struct RawSenc<'a> {
    flags: u32,
    /// Overridden IV size (PIFF flag 0x1).
    iv_size: Option<u8>,
    /// From sample_count on.
    body: &'a [u8],
}

struct Traf<'a> {
    tfhd: Tfhd,
    decode_time: Option<u64>,
    truns: Vec<Trun<'a>>,
    senc: Option<RawSenc<'a>>,
}

fn parse_traf(body: &[u8]) -> Result<Traf<'_>> {
    let kids = children(body)?;
    let tfhd = parse_tfhd(require(&kids, b"tfhd", "traf")?)?;
    let mut traf = Traf {
        tfhd,
        decode_time: None,
        truns: Vec::new(),
        senc: None,
    };
    for k in &kids {
        match &k.typ {
            b"tfdt" => {
                let mut c = Cur::new(k.body);
                let (v, _) = c.full_header()?;
                traf.decode_time = Some(if v == 1 {
                    c.u64()?
                } else {
                    u64::from(c.u32()?)
                });
            }
            b"trun" => traf.truns.push(parse_trun(k.body)?),
            b"senc" if traf.senc.is_none() => {
                let mut c = Cur::new(k.body);
                let (_, flags) = c.full_header()?;
                traf.senc = Some(RawSenc {
                    flags,
                    iv_size: None,
                    body: c.rest(),
                });
            }
            b"uuid" if traf.senc.is_none() && k.body.starts_with(&PIFF_SENC) => {
                let mut c = Cur::new(&k.body[16..]);
                let (_, flags) = c.full_header()?;
                let mut iv_size = None;
                if flags & 1 != 0 {
                    c.skip(3)?; // AlgorithmID
                    iv_size = Some(c.u8()?);
                    c.skip(16)?; // KID
                }
                traf.senc = Some(RawSenc {
                    flags,
                    iv_size,
                    body: c.rest(),
                });
            }
            _ => {} // saiz, saio, sbgp, sgpd, ...
        }
    }
    Ok(traf)
}

fn parse_tfhd(body: &[u8]) -> Result<Tfhd> {
    let mut c = Cur::new(body);
    let (_, flags) = c.full_header()?;
    let mut t = Tfhd {
        track_id: c.u32()?,
        ..Tfhd::default()
    };
    if flags & 0x01 != 0 {
        t.base_data_offset = Some(c.u64()?);
    }
    if flags & 0x02 != 0 {
        t.sample_description_index = Some(c.u32()?);
    }
    if flags & 0x08 != 0 {
        t.default_sample_duration = Some(c.u32()?);
    }
    if flags & 0x10 != 0 {
        t.default_sample_size = Some(c.u32()?);
    }
    if flags & 0x20 != 0 {
        c.skip(4)?; // default_sample_flags
    }
    // 0x20000 default-base-is-moof and the no-base case both resolve to the moof
    // start for the (single) traf we read.
    Ok(t)
}

fn parse_trun(body: &[u8]) -> Result<Trun<'_>> {
    let mut c = Cur::new(body);
    let (_, flags) = c.full_header()?;
    let count = c.u32()? as usize;
    let data_offset = if flags & 0x001 != 0 {
        Some(c.u32()? as i32)
    } else {
        None
    };
    if flags & 0x004 != 0 {
        c.skip(4)?; // first_sample_flags
    }
    let per_sample = 4 * (flags & 0xf00).count_ones() as usize;
    let fits = if per_sample == 0 {
        count <= MAX_SAMPLES
    } else {
        count
            .checked_mul(per_sample)
            .is_some_and(|n| n <= c.remaining())
    };
    if !fits {
        return Err(bad(format!(
            "trun sample count {count} does not fit the box"
        )));
    }
    Ok(Trun {
        data_offset,
        count,
        flags,
        trailing_bytes: 4 * (flags & 0xc00).count_ones() as usize,
        entries: c.rest(),
    })
}

type SencEntry = (Vec<u8>, Vec<(u16, u32)>);

struct Senc {
    count: u32,
    iv_size: u8,
    has_subsamples: bool,
    /// Empty when entries carry no data (no IVs, no subsamples).
    entries: Vec<SencEntry>,
}

fn parse_senc(raw: RawSenc<'_>, tenc_iv_size: u8) -> Result<Senc> {
    let has_subsamples = raw.flags & 0x2 != 0;
    let mut c = Cur::new(raw.body);
    let count = c.u32()?;
    let data = c.rest();
    let known = raw.iv_size.unwrap_or(tenc_iv_size);
    if known != 0 {
        return parse_senc_entries(data, count, known, has_subsamples, false).ok_or_else(|| {
            bad(format!(
                "malformed senc ({count} entries, {known}-byte IVs)"
            ))
        });
    }
    // IV size unknown (constant-IV tenc): infer it like mp4ff does.
    for iv in [0u8, 8, 16] {
        if let Some(s) = parse_senc_entries(data, count, iv, has_subsamples, true) {
            return Ok(s);
        }
    }
    Err(bad(format!("malformed senc ({count} entries)")))
}

fn parse_senc_entries(
    data: &[u8],
    count: u32,
    iv_size: u8,
    has_subsamples: bool,
    exact: bool,
) -> Option<Senc> {
    let min_entry = usize::from(iv_size) + if has_subsamples { 2 } else { 0 };
    let mut senc = Senc {
        count,
        iv_size,
        has_subsamples,
        entries: Vec::new(),
    };
    if min_entry == 0 {
        return (!exact || data.is_empty()).then_some(senc);
    }
    if (count as usize).checked_mul(min_entry)? > data.len() {
        return None;
    }
    let mut c = Cur::new(data);
    senc.entries.reserve(count as usize);
    for _ in 0..count {
        let iv = c.bytes(usize::from(iv_size)).ok()?.to_vec();
        let mut subs = Vec::new();
        if has_subsamples {
            let n = c.u16().ok()? as usize;
            if n * 6 > c.remaining() {
                return None;
            }
            subs.reserve(n);
            for _ in 0..n {
                subs.push((c.u16().ok()?, c.u32().ok()?));
            }
        }
        senc.entries.push((iv, subs));
    }
    (!exact || c.remaining() == 0).then_some(senc)
}
