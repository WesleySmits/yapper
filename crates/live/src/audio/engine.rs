//! Owns the devices on a thread of their own: opening and closing CoreAudio can
//! block for hundreds of milliseconds.

use super::buffers::{Capture, Playback};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use t3voice_core::{active_locale, t, tf};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

#[derive(Debug, PartialEq, Eq)]
pub enum EngineEvent {
    /// The microphone may be used; the devices are being opened.
    Permitted,
    /// The devices are unusable. The engine thread has ended.
    Failed(String),
}

/// Dropping the handle stops the devices in the background.
pub struct Engine {
    stop: Option<mpsc::Sender<()>>,
    done: Option<oneshot::Receiver<()>>,
}

impl Engine {
    pub fn start(
        playback: Arc<Playback>,
        capture: Arc<Capture>,
        events: UnboundedSender<EngineEvent>,
    ) -> Self {
        let (stop, stop_rx) = mpsc::channel();
        let (done_tx, done) = oneshot::channel();
        let failed = events.clone();
        let spawned = std::thread::Builder::new()
            .name("t3voice-audio".into())
            .spawn(move || {
                if let Err(message) = run(&playback, &capture, &events, &stop_rx) {
                    let _ = events.send(EngineEvent::Failed(message));
                }
                let _ = done_tx.send(());
            });
        if spawned.is_err() {
            let _ = failed.send(EngineEvent::Failed(
                t(active_locale(), "audio.error.thread_failed").into(),
            ));
        }
        Self {
            stop: Some(stop),
            done: Some(done),
        }
    }

    /// Asks the thread to release the devices. Does not wait.
    pub fn request_stop(&mut self) {
        self.stop = None;
    }

    /// Waits, bounded, until the devices are released.
    pub async fn stopped(mut self) {
        self.request_stop();
        if let Some(done) = self.done.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), done).await;
        }
    }
}

/// True when the owner asked to stop (or went away).
fn wait_for_stop(stop: &mpsc::Receiver<()>, timeout: Duration) -> bool {
    !matches!(stop.recv_timeout(timeout), Err(RecvTimeoutError::Timeout))
}

#[cfg(not(target_os = "macos"))]
fn run(
    _: &Arc<Playback>,
    _: &Arc<Capture>,
    _: &UnboundedSender<EngineEvent>,
    stop: &mpsc::Receiver<()>,
) -> Result<(), String> {
    let _ = wait_for_stop(stop, Duration::ZERO);
    Err(t(active_locale(), "audio.error.macos_only").into())
}

#[cfg(target_os = "macos")]
fn run(
    playback: &Arc<Playback>,
    capture: &Arc<Capture>,
    events: &UnboundedSender<EngineEvent>,
    stop: &mpsc::Receiver<()>,
) -> Result<(), String> {
    use super::permission::{self, Permission};
    use super::vpio::{VoiceUnit, default_devices};

    const PROMPT_TIMEOUT: Duration = Duration::from_secs(60);
    const POLL: Duration = Duration::from_millis(250);
    /// The unit is rebuilt when the microphone delivers nothing for this long.
    const STALL: Duration = Duration::from_secs(3);
    const MAX_RESTARTS: u32 = 4;

    let locale = active_locale();
    let denied = || t(locale, "audio.error.mic_denied").to_owned();

    match permission::status() {
        Permission::Granted => {}
        Permission::Denied => return Err(denied()),
        Permission::Undetermined => {
            let answer = permission::request();
            let deadline = Instant::now() + PROMPT_TIMEOUT;
            loop {
                match answer.try_recv() {
                    Ok(true) => break,
                    Ok(false) | Err(mpsc::TryRecvError::Disconnected) => return Err(denied()),
                    Err(mpsc::TryRecvError::Empty) if Instant::now() > deadline => {
                        return Err(t(locale, "audio.error.prompt_timeout").into());
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        if wait_for_stop(stop, Duration::from_millis(100)) {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
    let _ = events.send(EngineEvent::Permitted);

    // Consecutive attempts without any microphone audio in between.
    let mut restarts = 0;
    loop {
        let devices = default_devices();
        let reason = match VoiceUnit::start(playback.clone(), capture.clone()) {
            Err(reason) => reason,
            Ok(unit) => {
                let mut seen = 0;
                let mut seen_at = Instant::now();
                loop {
                    if wait_for_stop(stop, POLL) {
                        return Ok(());
                    }
                    let captured = unit.captured_samples();
                    if captured != seen {
                        seen = captured;
                        seen_at = Instant::now();
                        restarts = 0;
                    }
                    if default_devices() != devices {
                        break t(locale, "audio.error.device_changed").to_owned();
                    }
                    if seen_at.elapsed() > STALL {
                        break t(locale, "audio.error.mic_stalled").to_owned();
                    }
                }
            }
        };
        restarts += 1;
        if restarts > MAX_RESTARTS {
            return Err(tf(
                locale,
                "audio.error.unavailable",
                &[("reason", &reason)],
            ));
        }
        // Give CoreAudio a moment to settle on the new device.
        if wait_for_stop(stop, Duration::from_millis(300)) {
            return Ok(());
        }
    }
}
