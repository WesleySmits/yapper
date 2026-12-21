//! Queues shared between the session task and the audio render thread.
//!
//! Both sides hold the lock only for a memory copy, and the queues are
//! allocated up front, so the render thread never waits noticeably.

use super::{BLOCK_SAMPLES, Block, SAMPLE_RATE, rms};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

const fn samples(ms: usize) -> usize {
    SAMPLE_RATE as usize * ms / 1000
}

/// Initial audio collected before playback starts, to absorb uneven delivery
/// (OpenAI delivers ~98 ms chunks, so 160 ms absorbs single-packet jitter).
const PREBUFFER_INITIAL_MS: usize = 160;
/// Step added to the prebuffer target after each real speech underrun.
const PREBUFFER_STEP_MS: usize = 60;
/// Upper bound on the adaptive prebuffer target during a call.
const PREBUFFER_MAX_MS: usize = 340;
/// Longest wait before playing a short reply at the initial 160 ms prebuffer
/// (220 ms so short answers always play promptly). Once the adaptive prebuffer
/// scales above 220 ms, the wait floor matches `target_prebuffer` (the tightest
/// causal bound that still lets 1x real-time 98 ms chunks fill the 340 ms target).
const PREBUFFER_WAIT_MS: usize = 220;

const PREBUFFER: usize = samples(PREBUFFER_INITIAL_MS);
const PREBUFFER_STEP: usize = samples(PREBUFFER_STEP_MS);
const PREBUFFER_MAX: usize = samples(PREBUFFER_MAX_MS);
const PREBUFFER_WAIT: usize = samples(PREBUFFER_WAIT_MS);
/// Fade applied on `flush()`, underrun, and post-underrun resumption to avoid clicks.
const FADE: usize = samples(5);
/// One full 20 ms block of continuous below-speech audio clears active speech
/// (so running dry during inter-utterance tails is not an underrun).
const SPEECH_SILENCE_TAIL: usize = samples(20);
/// 10 ms of consecutive exact zeros (digital inter-utterance silence from the
/// service) also clears active speech immediately.
const EXACT_SILENCE_TAIL: usize = samples(10);
/// Loudest sample from which assistant audio counts as speech. The service
/// streams audio for the whole call: exact zeros between utterances, with
/// tails below 100.
pub const AUDIBLE_PEAK: u16 = 200;
/// Capture audio kept when the session task falls behind.
const CAPTURE_LIMIT: usize = samples(5_000);

/// Read-only diagnostics for [`Playback`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackStats {
    pub underruns: u64,
    pub prebuffer_ms: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct PlaybackState {
    queue: VecDeque<i16>,
    /// Samples from the front of the queue up to and including the last
    /// audible one; zero when only silence is left.
    speech: usize,
    /// False while (re)filling the prebuffer.
    playing: bool,
    /// Samples of silence rendered while waiting for the prebuffer.
    waited: usize,
    /// Adaptive prebuffer target in samples.
    target_prebuffer: usize,
    /// Number of real speech underruns observed during this call.
    underruns: u64,
    /// True while audible speech is actively sounding (cleared by `flush()` or
    /// after [`SPEECH_SILENCE_TAIL`] quiet samples).
    in_speech: bool,
    /// Consecutive rendered samples below [`AUDIBLE_PEAK`].
    quiet_samples: usize,
    /// Consecutive rendered exact-zero samples (digital silence).
    zero_samples: usize,
    /// Leading samples in `queue` that are a `flush()` fade-out tail.
    flush_tail: usize,
    /// Last rendered sample while playing, for a soft fade-out if an underrun
    /// lands on an exact block boundary.
    last_sample: i16,
    /// Fade-in progress after a speech underrun (`fade_in_pos < fade_in_total`).
    fade_in_pos: usize,
    fade_in_total: usize,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            queue: VecDeque::with_capacity(samples(30_000)),
            speech: 0,
            playing: false,
            waited: 0,
            target_prebuffer: PREBUFFER,
            underruns: 0,
            in_speech: false,
            quiet_samples: 0,
            zero_samples: 0,
            flush_tail: 0,
            last_sample: 0,
            fade_in_pos: 0,
            fade_in_total: 0,
        }
    }
}

/// Jitter buffer for assistant audio.
pub struct Playback {
    state: Mutex<PlaybackState>,
    level: AtomicU32,
}

impl Default for Playback {
    fn default() -> Self {
        Self {
            state: Mutex::new(PlaybackState::default()),
            level: AtomicU32::new(0),
        }
    }
}

impl Playback {
    pub fn push_pcm16le(&self, bytes: &[u8]) {
        let mut state = lock(&self.state);
        for pair in bytes.as_chunks().0 {
            let sample = i16::from_le_bytes(*pair);
            state.queue.push_back(sample);
            if sample.unsigned_abs() >= AUDIBLE_PEAK {
                state.speech = state.queue.len();
            }
        }
    }

    /// Drops everything that is queued. What remains is a fade of a few
    /// milliseconds when audio was actually sounding.
    pub fn flush(&self) {
        let mut state = lock(&self.state);
        if state.playing && !state.queue.is_empty() {
            state.queue.truncate(FADE);
            let len = state.queue.len() as i32;
            for (i, sample) in state.queue.iter_mut().enumerate() {
                *sample = (i32::from(*sample) * (len - i as i32) / len) as i16;
            }
            state.flush_tail = state.queue.len();
        } else {
            state.queue.clear();
            state.playing = false;
            state.waited = 0;
            state.flush_tail = 0;
            state.last_sample = 0;
        }
        state.speech = 0;
        state.in_speech = false;
        state.quiet_samples = 0;
        state.zero_samples = 0;
        state.fade_in_pos = 0;
        state.fade_in_total = 0;
    }

    /// Render side: fills `out`, padding with silence.
    pub fn pull(&self, out: &mut [i16]) {
        let mut guard = lock(&self.state);
        let state = &mut *guard;
        let wait_limit = PREBUFFER_WAIT.max(state.target_prebuffer);
        if !state.playing && !state.queue.is_empty() {
            if state.queue.len() >= state.target_prebuffer || state.waited >= wait_limit {
                state.playing = true;
                state.waited = 0;
            } else {
                state.waited += out.len();
            }
        }
        let was_playing = state.playing;
        let count = if state.playing {
            state.queue.len().min(out.len())
        } else {
            0
        };
        let flush_tail = state.flush_tail;
        for (i, (slot, sample)) in out.iter_mut().zip(state.queue.drain(..count)).enumerate() {
            if i >= flush_tail {
                if sample == 0 {
                    state.zero_samples = state.zero_samples.saturating_add(1);
                } else {
                    state.zero_samples = 0;
                }
                if sample.unsigned_abs() >= AUDIBLE_PEAK {
                    state.in_speech = true;
                    state.quiet_samples = 0;
                } else {
                    state.quiet_samples = state.quiet_samples.saturating_add(1);
                    if state.quiet_samples >= SPEECH_SILENCE_TAIL
                        || state.zero_samples >= EXACT_SILENCE_TAIL
                    {
                        state.in_speech = false;
                    }
                }
            }
            let rendered = if state.fade_in_pos < state.fade_in_total {
                let scaled = (i32::from(sample) * state.fade_in_pos as i32
                    / state.fade_in_total as i32) as i16;
                state.fade_in_pos += 1;
                scaled
            } else {
                sample
            };
            *slot = rendered;
        }
        out[count..].fill(0);
        state.flush_tail = state.flush_tail.saturating_sub(count);
        state.speech = state.speech.saturating_sub(count);
        if was_playing && count < out.len() {
            state.playing = false;
            state.waited = 0;
            if state.in_speech {
                state.underruns += 1;
                state.target_prebuffer =
                    (state.target_prebuffer + PREBUFFER_STEP).min(PREBUFFER_MAX);
                state.in_speech = false;
                state.quiet_samples = 0;
                state.zero_samples = 0;
                state.fade_in_pos = 0;
                state.fade_in_total = FADE;
                if count >= FADE {
                    let start = count - FADE;
                    for i in 0..FADE {
                        let gain = (FADE - 1 - i) as i32;
                        out[start + i] = (i32::from(out[start + i]) * gain / FADE as i32) as i16;
                    }
                } else if count > 0 {
                    // Fewer than `FADE` samples left in this callback: extend
                    // the final sample across the available padding slots so
                    // even a 1-sample remainder fades out smoothly over ~5 ms.
                    let fade_len = out.len().min(FADE);
                    let hold = out[count - 1];
                    out[count..fade_len].fill(hold);
                    for (i, slot) in out[..fade_len].iter_mut().enumerate() {
                        let gain = (fade_len - 1 - i) as i32;
                        *slot = (i32::from(*slot) * gain / fade_len as i32) as i16;
                    }
                } else if state.last_sample != 0 {
                    let fade_len = out.len().min(FADE);
                    for (i, slot) in out[..fade_len].iter_mut().enumerate() {
                        let gain = (fade_len - 1 - i) as i32;
                        *slot = (i32::from(state.last_sample) * gain / fade_len as i32) as i16;
                    }
                }
            }
            state.last_sample = 0;
        } else if was_playing && count > 0 {
            state.last_sample = out[count - 1];
        } else if !was_playing {
            state.last_sample = 0;
        }
        drop(guard);
        self.level.store(rms(out).to_bits(), Ordering::Relaxed);
    }

    pub fn is_empty(&self) -> bool {
        lock(&self.state).queue.is_empty()
    }

    /// Whether speech is still waiting to be played, as opposed to the
    /// silence the service sends between utterances.
    pub fn has_speech(&self) -> bool {
        lock(&self.state).speech > 0
    }

    /// Level of the block rendered last, 0..=1.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    /// Read-only diagnostics for session close logging.
    pub fn stats(&self) -> PlaybackStats {
        let state = lock(&self.state);
        PlaybackStats {
            underruns: state.underruns,
            prebuffer_ms: (state.target_prebuffer as u64) * 1000 / u64::from(SAMPLE_RATE),
        }
    }
}

/// Microphone audio on its way to the session task.
pub struct Capture {
    queue: Mutex<VecDeque<i16>>,
}

impl Default for Capture {
    fn default() -> Self {
        Self {
            queue: Mutex::new(VecDeque::with_capacity(CAPTURE_LIMIT * 2)),
        }
    }
}

impl Capture {
    /// Render side. When nobody reads, the oldest audio is dropped.
    pub fn push(&self, input: &[i16]) {
        let mut queue = lock(&self.queue);
        queue.extend(input);
        let excess = queue.len().saturating_sub(CAPTURE_LIMIT);
        queue.drain(..excess);
    }

    pub fn clear(&self) {
        lock(&self.queue).clear();
    }

    pub fn pop_block(&self) -> Option<Block> {
        let mut queue = lock(&self.queue);
        if queue.len() < BLOCK_SAMPLES {
            return None;
        }
        let mut block = [0; BLOCK_SAMPLES];
        for (slot, sample) in block.iter_mut().zip(queue.drain(..BLOCK_SAMPLES)) {
            *slot = sample;
        }
        Some(block)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(value: i16, count: usize) -> Vec<u8> {
        value.to_le_bytes().repeat(count)
    }

    #[test]
    fn speech_counts_until_it_is_played_or_dropped() {
        let playback = Playback::default();
        let mut out = [0; 480];
        playback.push_pcm16le(&pcm(0, 4800));
        assert!(!playback.has_speech(), "silence is not speech");
        playback.push_pcm16le(&pcm(1000, 480));
        playback.push_pcm16le(&pcm(0, 4800));
        assert!(playback.has_speech());
        for _ in 0..10 {
            playback.pull(&mut out);
        }
        assert!(playback.has_speech(), "the speech is next");
        playback.pull(&mut out);
        assert!(!playback.has_speech(), "only silence is left");
        assert!(!playback.is_empty());
        playback.push_pcm16le(&pcm(-1000, 480));
        assert!(playback.has_speech());
        playback.flush();
        assert!(!playback.has_speech());
    }

    #[test]
    fn plays_in_order_after_the_prebuffer_fills() {
        let playback = Playback::default();
        assert_eq!(
            playback.stats(),
            PlaybackStats {
                underruns: 0,
                prebuffer_ms: 160,
            }
        );
        let mut out = [1; 480];
        playback.push_pcm16le(&pcm(100, PREBUFFER - 1));
        playback.pull(&mut out);
        assert_eq!(out, [0; 480], "still buffering below 160 ms");
        playback.push_pcm16le(&pcm(200, 481));
        for _ in 0..PREBUFFER / 480 {
            playback.pull(&mut out);
        }
        assert_eq!((out[478], out[479]), (100, 200));
        playback.pull(&mut out);
        assert_eq!(out, [200; 480]);
        assert!(playback.is_empty());
        assert_eq!(playback.stats().underruns, 0);
    }

    #[test]
    fn a_reply_shorter_than_the_prebuffer_still_plays() {
        let playback = Playback::default();
        playback.push_pcm16le(&pcm(7, 100));
        let wait_blocks = PREBUFFER_WAIT / 480;
        let mut heard = 0;
        for block in 0..wait_blocks {
            let mut out = [0; 480];
            playback.pull(&mut out);
            assert_eq!(out, [0; 480], "still waiting on block {block}");
        }
        let mut out = [0; 480];
        playback.pull(&mut out);
        heard += out.iter().filter(|s| **s == 7).count();
        assert_eq!(heard, 100);
        assert_eq!(playback.stats().underruns, 0);

        // After scaling to the 340 ms cap, continuous 98 ms chunks arriving every
        // 100 ms must actually wait to accumulate >= 340 ms (4th chunk at 300 ms)
        // instead of bypassing the adaptive target at 220 ms, while a shorter
        // 3-chunk reply (294 ms) still plays at 340 ms (the tightest causal bound).
        for _ in 0..3 {
            let target = samples(playback.stats().prebuffer_ms as usize);
            playback.push_pcm16le(&pcm(1000, target));
            for _ in 0..(target / 480) + 1 {
                playback.pull(&mut out);
            }
        }
        assert_eq!(playback.stats().prebuffer_ms, 340);

        let chunk_98ms = pcm(1000, samples(98));
        let mut played_at_block = None;
        for block in 0..20 {
            if matches!(block, 0 | 5 | 10 | 15) {
                playback.push_pcm16le(&chunk_98ms);
            }
            playback.pull(&mut out);
            if out.iter().any(|&s| s != 0) {
                played_at_block = Some(block);
                break;
            }
        }
        assert_eq!(
            played_at_block,
            Some(15),
            "continuous 98 ms stream at 340 ms target must resume when 4th chunk reaches >= 340 ms"
        );

        // Flush cleanly, then verify a 3-chunk short reply (294 ms) still plays at 340 ms.
        playback.flush();
        playback.pull(&mut out);
        let mut short_played_at = None;
        for block in 0..20 {
            if matches!(block, 0 | 5 | 10) {
                playback.push_pcm16le(&chunk_98ms);
            }
            playback.pull(&mut out);
            if out.iter().any(|&s| s != 0) {
                short_played_at = Some(block);
                break;
            }
        }
        assert_eq!(
            short_played_at,
            Some(samples(340) / 480),
            "short reply below 340 ms target plays at wait floor (340 ms)"
        );
    }

    #[test]
    fn adaptive_prebuffer_scales_on_speech_underrun_up_to_cap() {
        let playback = Playback::default();
        let mut out = [0; 480];

        let expected_targets = [220u64, 280, 340, 340];
        for (idx, expected_ms) in expected_targets.iter().enumerate() {
            let current_target = samples(playback.stats().prebuffer_ms as usize);
            // Push just enough audible speech to fill the current prebuffer,
            // plus a partial block so the underrun lands mid-block.
            playback.push_pcm16le(&pcm(1000, current_target + 200));
            for _ in 0..(current_target / 480) {
                playback.pull(&mut out);
            }
            // Partial block triggers a real speech underrun.
            playback.pull(&mut out);
            assert_eq!(
                playback.stats(),
                PlaybackStats {
                    underruns: (idx + 1) as u64,
                    prebuffer_ms: *expected_ms,
                }
            );
            // Verify the newly scaled target is actually enforced before resuming.
            let next_target = samples(*expected_ms as usize);
            playback.push_pcm16le(&pcm(1000, next_target - 1));
            playback.pull(&mut out);
            assert_eq!(
                out, [0; 480],
                "must wait for scaled {expected_ms} ms target"
            );
            // Reset queue cleanly before next iteration.
            playback.flush();
        }
    }

    #[test]
    fn no_false_underruns_on_flush_or_silence() {
        // 1. Flushing active speech drains a 5 ms fade tail without counting an underrun.
        let playback = Playback::default();
        let mut out = [0; 480];
        playback.push_pcm16le(&pcm(1000, samples(500)));
        playback.pull(&mut out);
        assert_eq!(out[0], 1000);
        playback.flush();
        playback.pull(&mut out);
        assert!(playback.is_empty());
        playback.pull(&mut out);
        assert_eq!(
            playback.stats(),
            PlaybackStats {
                underruns: 0,
                prebuffer_ms: 160,
            }
        );

        // 2. Speech followed by 10 ms (or 20 ms) of exact digital silence draining empty is not an underrun.
        for silence_ms in [10, 20] {
            playback.push_pcm16le(&pcm(1000, samples(200)));
            playback.push_pcm16le(&pcm(0, samples(silence_ms)));
            for _ in 0..15 {
                playback.pull(&mut out);
            }
            assert!(playback.is_empty());
            assert_eq!(
                playback.stats(),
                PlaybackStats {
                    underruns: 0,
                    prebuffer_ms: 160,
                },
                "silence tail of {silence_ms} ms must not count as a speech underrun"
            );
        }
    }

    #[test]
    fn soft_fade_out_on_underrun_and_fade_in_on_resumption() {
        // Mid-block underrun fades out the tail of the partial block and fades in on resume.
        let playback = Playback::default();
        let mut out = [0; 480];
        playback.push_pcm16le(&pcm(1000, PREBUFFER + 200));
        for _ in 0..(PREBUFFER / 480) {
            playback.pull(&mut out);
        }
        playback.pull(&mut out);
        assert_eq!(playback.stats().underruns, 1);
        let fade_start = 200 - FADE;
        assert_eq!(out[fade_start - 1], 1000);
        assert!(out[fade_start] < 1000 && out[fade_start] > 900);
        assert!(out[fade_start] > out[199]);
        assert_eq!(out[199], 0, "fades smoothly to zero before padding");
        assert!(out[200..].iter().all(|s| *s == 0));

        // Refill up to the new adaptive prebuffer (220 ms) and check the 5 ms fade-in.
        playback.push_pcm16le(&pcm(1000, samples(220)));
        playback.pull(&mut out);
        assert_eq!(out[0], 0, "resumes smoothly from zero");
        assert!(out[FADE / 2] > out[0] && out[FADE / 2] < 1000);
        assert!(out[FADE - 1] > 900 && out[FADE - 1] < 1000);
        assert_eq!(out[FADE], 1000, "full amplitude right after 5 ms fade-in");

        // 1-sample remainder underrun still fades out smoothly over 5 ms instead of cutting hard to 0.
        let one_sample = Playback::default();
        one_sample.push_pcm16le(&pcm(10_000, PREBUFFER + 1));
        for _ in 0..(PREBUFFER / 480) {
            one_sample.pull(&mut out);
            assert_eq!(out, [10_000; 480]);
        }
        one_sample.pull(&mut out);
        assert_eq!(one_sample.stats().underruns, 1);
        assert!(out[0] > 9_800 && out[0] < 10_000, "got {}", out[0]);
        assert!(out[FADE / 2] > 4_000 && out[FADE / 2] < 6_000);
        assert_eq!(out[FADE - 1], 0);
        assert!(out[FADE..].iter().all(|s| *s == 0));

        // Block-boundary underrun (exact multiple of 480 samples) also fades out cleanly.
        let boundary = Playback::default();
        boundary.push_pcm16le(&pcm(1000, PREBUFFER));
        for _ in 0..(PREBUFFER / 480) {
            boundary.pull(&mut out);
            assert_eq!(out, [1000; 480]);
        }
        assert_eq!(boundary.stats().underruns, 0);
        // Next pull hits empty queue right after loud speech: counts underrun and fades from last sample.
        boundary.pull(&mut out);
        assert_eq!(boundary.stats().underruns, 1);
        assert_eq!(boundary.stats().prebuffer_ms, 220);
        assert!(out[0] > 900 && out[0] < 1000);
        assert!(out[0] > out[FADE - 1]);
        assert_eq!(out[FADE - 1], 0);
        assert!(out[FADE..].iter().all(|s| *s == 0));
    }

    #[test]
    fn interrupt_empties_the_queue() {
        let playback = Playback::default();
        playback.push_pcm16le(&pcm(1000, samples(10_000)));
        playback.flush();
        assert!(playback.is_empty(), "nothing sounded yet, so nothing fades");

        playback.push_pcm16le(&pcm(1000, samples(10_000)));
        let mut out = [0; 480];
        playback.pull(&mut out);
        assert_eq!(out[0], 1000);
        playback.flush();
        playback.pull(&mut out);
        assert!(playback.is_empty());
        assert!(out[0] > out[FADE - 1] && out[FADE..].iter().all(|s| *s == 0));
    }

    #[test]
    fn capture_hands_out_whole_blocks_and_drops_the_oldest_overflow() {
        let capture = Capture::default();
        capture.push(&[1; BLOCK_SAMPLES - 1]);
        assert!(capture.pop_block().is_none());
        capture.push(&[2; 1]);
        assert_eq!(capture.pop_block().unwrap()[BLOCK_SAMPLES - 1], 2);
        capture.push(&vec![3; CAPTURE_LIMIT]);
        capture.push(&[4; BLOCK_SAMPLES]);
        let mut blocks = 0;
        while capture.pop_block().is_some() {
            blocks += 1;
        }
        assert_eq!(blocks, CAPTURE_LIMIT / BLOCK_SAMPLES);
    }
}
