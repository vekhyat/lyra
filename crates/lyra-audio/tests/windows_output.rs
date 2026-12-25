//! Plays a tone through Windows' default output and listens to what comes out:
//! `cargo test -p lyra-audio --test windows_output -- --ignored`.
#![cfg(windows)]

use lyra_audio::{Output, Player, output_devices};
use std::f64::consts::TAU;
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, eMultimedia, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};

const TONE: f64 = 441.0;

const SECS: f64 = 2.0;
/// The tone's level at its start and its end. It grows evenly, so a level tells the time.
const FROM: f64 = 0.2;
const TO: f64 = 0.8;

/// The tone as a 16-bit stereo WAV file.
fn tone(rate: u32) -> Vec<u8> {
    let data: Vec<u8> = (0..rate * 2)
        .flat_map(|i| {
            let t = f64::from(i) / f64::from(rate);
            let level = FROM + (TO - FROM) * t / SECS;
            let s = (TAU * TONE * t).sin() * level * 32_767.0;
            let s = (s as i16).to_le_bytes();
            [s[0], s[1], s[0], s[1]]
        })
        .collect();
    let len = data.len() as u32;
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + len).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * 4).to_le_bytes());
    wav.extend(b"\x04\0\x10\0data");
    wav.extend(len.to_le_bytes());
    wav.extend(data);
    wav
}

/// What the default output plays for `time`: its rate and the left channel.
fn listen(time: Duration) -> (u32, Vec<f32>) {
    let mut heard = Vec::new();
    // SAFETY: COM calls in the order their documentation gives; buffers are read within the size
    // Windows reports, which for a shared stream is 32-bit float.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let all: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
        let device = all.GetDefaultAudioEndpoint(eRender, eMultimedia).unwrap();
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).unwrap();
        let format = client.GetMixFormat().unwrap();
        // A stream that plays nothing keeps the device running before and after the tone. There
        // is nothing to hear from a device at rest, nor from one that is just starting.
        let idle: IAudioClient = device.Activate(CLSCTX_ALL, None).unwrap();
        idle.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 10_000_000, 0, format, None)
            .unwrap();
        idle.Start().unwrap();
        let (rate, channels) = ((*format).nSamplesPerSec, (*format).nChannels as usize);
        assert_eq!({ (*format).wBitsPerSample }, 32);
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                10_000_000,
                0,
                format,
                None,
            )
            .unwrap();
        let capture: IAudioCaptureClient = client.GetService().unwrap();
        client.Start().unwrap();
        let begun = Instant::now();
        while begun.elapsed() < time {
            std::thread::sleep(Duration::from_millis(10));
            while capture.GetNextPacketSize().unwrap() > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .unwrap();
                let samples =
                    std::slice::from_raw_parts(data.cast::<f32>(), frames as usize * channels);
                heard.extend(samples.iter().step_by(channels));
                capture.ReleaseBuffer(frames).unwrap();
            }
        }
        (rate, heard)
    }
}

/// Where each cycle of the tone starts in `heard`, and its highest sample. Quieter ones than
/// `least` are the ringing of a rate conversion.
fn cycles(heard: &[f32], least: f64) -> Vec<(usize, f64)> {
    let starts: Vec<usize> = heard
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[0] <= 0.0 && w[1] > 0.0)
        .map(|(i, _)| i + 1)
        .collect();
    let peak = |a: usize, b: usize| heard[a..b].iter().fold(0f32, |m, &s| m.max(s));
    starts
        .windows(2)
        .map(|w| (w[0], f64::from(peak(w[0], w[1]))))
        .filter(|&(_, peak)| peak > least)
        .collect()
}

#[test]
#[ignore = "plays through the default audio output"]
fn a_tone_comes_out_whole_and_at_its_level() {
    let _ = env_logger::try_init();
    for d in output_devices().unwrap() {
        println!("{d:?}");
    }
    let dir = std::env::temp_dir().join(format!("lyra-tone-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // One rate Windows has to convert and one it most likely runs at.
    for (rate, volume) in [(44_100, 1.0), (48_000, 0.5)] {
        let file = dir.join(format!("{rate}.wav"));
        std::fs::write(&file, tone(rate)).unwrap();
        let ear = std::thread::spawn(|| listen(Duration::from_secs(4)));
        std::thread::sleep(Duration::from_millis(500));
        let output = Output {
            volume,
            ..Output::default()
        };
        let begun = Instant::now();
        let frames = Player::open(&file, output).unwrap().wait().unwrap();
        let took = begun.elapsed().as_secs_f64();
        let (heard_rate, heard) = ear.join().unwrap();
        let gain = f64::from(lyra_audio::volume_gain(volume));
        // The moment of the song a cycle belongs to, by its level.
        let time = |peak: f64| (peak / gain - FROM) / (TO - FROM) * SECS;
        let cycles = cycles(&heard, FROM * gain / 2.0);
        let (first, last) = (cycles[0], cycles[cycles.len() - 1]);
        let took_heard = (last.0 - first.0) as f64 / f64::from(heard_rate);
        println!(
            "{rate} Hz at volume {volume}: {frames} frames in {took:.3} s; heard {} cycles over \
             {took_heard:.3} s, from {:.3} s to {:.3} s of the song",
            cycles.len(),
            time(first.1),
            time(last.1)
        );
        let length = f64::from(heard_rate) / TONE;
        for w in cycles.windows(2) {
            let step = (w[1].0 - w[0].0) as f64;
            let jump = time(w[1].1) - time(w[0].1);
            if (step - length).abs() > 2.0 || jump.abs() > 0.02 {
                println!(
                    "  at {:.3} s of the song: a cycle of {step} samples, then {jump:+.3} s",
                    time(w[0].1)
                );
            }
        }
        assert_eq!(frames, u64::from(rate) * 2);
        assert!((1.9..3.0).contains(&took), "took {took} s");
        // Every cycle, at the right level from the first to the last, and no gap in between.
        let whole = (TONE * SECS) as usize;
        assert!(
            (whole - 2..=whole).contains(&cycles.len()),
            "{}",
            cycles.len()
        );
        assert!(time(first.1).abs() < 0.02 && (time(last.1) - SECS).abs() < 0.02);
        assert!((took_heard - SECS).abs() < 0.01, "heard {took_heard} s");
    }
    let _ = std::fs::remove_dir_all(dir);
}
