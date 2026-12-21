//! Decides from the echo-cancelled microphone signal whether the user is
//! talking over the assistant.
//!
//! The assistant's own voice is removed by VoiceProcessingIO before this code
//! sees the signal. What may remain is a short, weak residue, so speech only
//! counts when it is sustained, well above the adaptive noise floor, and not
//! explainable as a fraction of what the speaker is playing at that moment.

/// Absolute minimum, about -42 dBFS. Speech after gain control sits near -25.
const MIN_LEVEL: f32 = 0.008;
/// Speech must exceed the noise floor by about 12 dB.
const FLOOR_FACTOR: f32 = 4.0;
/// Worst-case echo residue relative to the playback level, about -18 dB.
const ECHO_FACTOR: f32 = 0.125;
/// Blocks (20 ms) considered, and how many of them must be speech.
const WINDOW: u32 = 12;
const REQUIRED: u32 = 8;

pub struct SpeechDetector {
    floor: f32,
    /// One bit per recent block, newest in bit 0.
    history: u32,
}

impl Default for SpeechDetector {
    fn default() -> Self {
        Self {
            floor: 0.002,
            history: 0,
        }
    }
}

impl SpeechDetector {
    /// Feeds one block; returns whether the user is speaking.
    pub fn update(&mut self, mic_level: f32, playback_level: f32) -> bool {
        let threshold = MIN_LEVEL
            .max(self.floor * FLOOR_FACTOR)
            .max(playback_level * ECHO_FACTOR);
        let speech = mic_level > threshold;
        self.history = (self.history << 1 | u32::from(speech)) & ((1 << WINDOW) - 1);
        // Follow silence quickly, and louder surroundings slowly enough that a
        // sentence does not become the new floor.
        let rate = if mic_level < self.floor { 0.2 } else { 0.002 };
        self.floor += (mic_level - self.floor) * rate;
        self.speaking()
    }

    pub fn speaking(&self) -> bool {
        self.history.count_ones() >= REQUIRED
    }

    /// Forgets recent speech but keeps the noise floor.
    pub fn reset(&mut self) {
        self.history = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks_until_speech(detector: &mut SpeechDetector, mic: f32, playback: f32) -> Option<u32> {
        (1..=100).find(|_| detector.update(mic, playback))
    }

    #[test]
    fn detects_the_user_over_playback_within_a_quarter_second() {
        let mut detector = SpeechDetector::default();
        for _ in 0..50 {
            assert!(!detector.update(0.001, 0.1));
        }
        let blocks = blocks_until_speech(&mut detector, 0.05, 0.1).unwrap();
        assert!(blocks <= WINDOW, "{blocks}");
    }

    #[test]
    fn echo_residue_and_background_noise_do_not_trigger() {
        let mut detector = SpeechDetector::default();
        assert_eq!(blocks_until_speech(&mut detector, 0.015, 0.2), None);
        let mut detector = SpeechDetector::default();
        assert_eq!(blocks_until_speech(&mut detector, 0.006, 0.0), None);
    }

    #[test]
    fn short_clicks_do_not_trigger() {
        let mut detector = SpeechDetector::default();
        for i in 0..200 {
            let mic = if i % 20 < 4 { 0.2 } else { 0.001 };
            assert!(!detector.update(mic, 0.1));
        }
    }
}
