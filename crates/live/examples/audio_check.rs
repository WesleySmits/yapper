//! Opens the devices for two seconds. No network, nothing is stored.
//! `cargo run -p t3voice-live --example audio_check`

fn main() {
    println!("{}", t3voice_live::audio_check());
}
