//! Audio plumbing between the session task and the devices.
//!
//! Everything in here is mono signed 16-bit PCM at [`SAMPLE_RATE`], which is
//! also the format of the Live session, so no component outside the audio unit
//! resamples.

pub mod barge_in;
pub mod buffers;
#[cfg(target_os = "macos")]
pub mod permission;
#[cfg(target_os = "macos")]
pub mod vpio;

mod engine;

pub use engine::{Engine, EngineEvent};

pub const SAMPLE_RATE: u32 = 24_000;
/// One block is what a single `session.input_audio.append` carries.
pub const BLOCK_MS: u64 = 20;
pub const BLOCK_SAMPLES: usize = (SAMPLE_RATE as u64 * BLOCK_MS / 1000) as usize;

pub type Block = [i16; BLOCK_SAMPLES];

/// Root mean square, normalised to 0..=1.
pub fn rms(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples
        .iter()
        .map(|s| {
            let v = f64::from(*s) / 32768.0;
            v * v
        })
        .sum();
    (sum / samples.len() as f64).sqrt() as f32
}

#[cfg(not(target_os = "macos"))]
pub fn check() -> String {
    t3voice_core::t(t3voice_core::active_locale(), "audio.error.macos_only").into()
}

#[cfg(target_os = "macos")]
pub fn check() -> String {
    use std::sync::Arc;
    use std::time::Duration;

    let permission = permission::status();
    let devices = vpio::default_devices();
    let rate = |id: Option<u32>| id.and_then(vpio::nominal_sample_rate);
    let mut report = format!(
        "microphone permission: {permission:?}\ninput: {:?} at {:?} Hz\noutput: {:?} at {:?} Hz\n",
        devices.input,
        rate(devices.input),
        devices.output,
        rate(devices.output),
    );
    if permission == permission::Permission::Denied {
        return report + "microphone access denied; devices not opened";
    }
    let playback = Arc::new(buffers::Playback::default());
    let capture = Arc::new(buffers::Capture::default());
    // Half a second of a quiet 440 Hz tone, to see the output side drain.
    let tone: Vec<u8> = (0..SAMPLE_RATE / 2)
        .map(|i| (f64::from(i) * 440.0 * std::f64::consts::TAU / f64::from(SAMPLE_RATE)).sin())
        .flat_map(|v| ((v * 600.0) as i16).to_le_bytes())
        .collect();
    playback.push_pcm16le(&tone);
    // Opening can block on a permission prompt, so it gets its own thread.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let opened_at = std::time::Instant::now();
        let result = vpio::VoiceUnit::start(playback.clone(), capture.clone()).map(|unit| {
            let opened = opened_at.elapsed();
            std::thread::sleep(Duration::from_secs(2));
            let mut peak = 0f32;
            while let Some(block) = capture.pop_block() {
                peak = peak.max(rms(&block));
            }
            let captured = unit.captured_samples();
            format!(
                "VoiceProcessingIO opened in {opened:?}\ncaptured {captured} samples at \
                 {SAMPLE_RATE} Hz ({:.2} s), loudest block {peak:.4}\nplayback drained: {}\n\
                 default devices unchanged while open: {}",
                captured as f64 / f64::from(SAMPLE_RATE),
                playback.is_empty(),
                vpio::default_devices() == devices,
            )
        });
        let _ = tx.send(result);
    });
    report += &match rx.recv_timeout(Duration::from_secs(8)) {
        Ok(Ok(text)) => text,
        Ok(Err(error)) => format!("failed: {error}"),
        Err(_) => "timed out, probably waiting for a permission prompt".into(),
    };
    report
}
