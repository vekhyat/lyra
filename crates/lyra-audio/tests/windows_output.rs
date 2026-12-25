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

/// Two seconds of a half-scale tone as a 16-bit stereo WAV file.
fn tone(rate: u32) -> Vec<u8> {
    let data: Vec<u8> = (0..rate * 2)
        .flat_map(|i| {
            let s = (TAU * TONE * f64::from(i) / f64::from(rate)).sin() * 16_384.0;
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

/// The loud part of `heard`: its level, pitch and length.
fn measure(rate: u32, heard: &[f32]) -> (f64, f64, f64) {
    let loud = |s: &&f32| s.abs() > 0.01;
    let start = heard.iter().position(|s| loud(&s)).unwrap_or(0);
    let end = heard.iter().rposition(|s| loud(&s)).unwrap_or(0);
    let part = &heard[start..end.max(start)];
    let level = part.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / part.len().max(1) as f64;
    let rises = part
        .windows(2)
        .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
        .count();
    let secs = part.len() as f64 / f64::from(rate);
    (level.sqrt(), rises as f64 / secs, secs)
}

#[test]
#[ignore = "plays through the default audio output"]
fn a_tone_comes_out_at_its_pitch_level_and_length() {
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
        let (level, pitch, secs) = measure(heard_rate, &heard);
        println!(
            "{rate} Hz at volume {volume}: {frames} frames in {took:.2} s; heard {secs:.2} s of \
             {pitch:.1} Hz at {level:.4}"
        );
        assert_eq!(frames, u64::from(rate) * 2);
        assert!((1.9..3.0).contains(&took), "took {took} s");
        assert!((1.95..2.05).contains(&secs), "heard {secs} s");
        assert!((pitch - TONE).abs() < 2.0, "heard {pitch} Hz");
        // A half-scale sine, times the slider's cubic gain.
        let expected = 0.5 / 2_f64.sqrt() * f64::from(lyra_audio::volume_gain(volume));
        assert!(
            (level / expected - 1.0).abs() < 0.05,
            "{level} vs {expected}"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}
