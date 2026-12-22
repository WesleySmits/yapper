//! Private, opt-in history. Keep completed calls separate from diagnostic logs.
use crate::engine::ThreadContext;
use serde::Serialize;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use t3voice_core::{Speaker, redact::redact_text};
use t3voice_live::CallEvent;

const KEEP: usize = 30;

#[derive(Serialize)]
struct Turn {
    speaker: &'static str,
    text: String,
}

#[derive(Serialize)]
struct Tool {
    name: String,
    thread_id: Option<String>,
    environment_id: Option<String>,
}

#[derive(Serialize)]
pub struct History {
    started_ms: u64,
    locale: String,
    thread_id: Option<String>,
    environment_id: Option<String>,
    transcript: Vec<Turn>,
    tools: Vec<Tool>,
}

impl History {
    pub fn start(context: Option<&ThreadContext>, locale: &str) -> Option<Self> {
        if std::env::var("T3VOICE_HISTORY").as_deref() != Ok("1") {
            return None;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        Some(Self::new(context, locale, now.as_millis().try_into().ok()?))
    }

    fn new(context: Option<&ThreadContext>, locale: &str, started_ms: u64) -> Self {
        Self {
            started_ms,
            locale: locale.to_owned(),
            thread_id: context.map(|c| c.thread_id().to_owned()),
            environment_id: context.map(|c| c.environment_id().to_owned()),
            transcript: Vec::new(),
            tools: Vec::new(),
        }
    }

    pub fn observe(&mut self, event: &CallEvent) {
        match event {
            CallEvent::Transcript(fragment) => {
                let speaker = match fragment.speaker {
                    Speaker::User => "user",
                    Speaker::Assistant => "yapper",
                };
                if let Some(last) = self.transcript.last_mut().filter(|t| t.speaker == speaker) {
                    last.text.push_str(&fragment.text);
                } else {
                    self.transcript.push(Turn {
                        speaker,
                        text: fragment.text.clone(),
                    });
                }
            }
            CallEvent::ToolStarted {
                name,
                thread_id,
                environment_id,
            } => self.tools.push(Tool {
                name: name.clone(),
                thread_id: thread_id.clone(),
                environment_id: environment_id.clone(),
            }),
            _ => {}
        }
    }

    pub fn finish(self, seconds: Option<u64>, ended_by: &str, confirmed: bool, underruns: u64) {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let dir = Path::new(&home).join("Library/Application Support/Yapper/History");
        if self
            .write(&dir, seconds, ended_by, confirmed, underruns)
            .is_err()
        {
            t3voice_core::logln!("history: write failed");
        }
    }

    fn write(
        mut self,
        dir: &Path,
        seconds: Option<u64>,
        ended_by: &str,
        confirmed: bool,
        underruns: u64,
    ) -> io::Result<()> {
        for turn in &mut self.transcript {
            turn.text = redact_text(&turn.text);
        }
        let data = serde_json::json!({"call":self, "seconds":seconds, "ended_by":ended_by, "confirmed":confirmed, "audio_underruns":underruns});
        save(dir, self.started_ms, &data)
    }
}

fn save(dir: &Path, started_ms: u64, data: &serde_json::Value) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_dir() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let lock = fs::File::open(dir)?;
    lock.lock()?;
    let path = dir.join(format!("call-{started_ms:020}.json"));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    if let Err(error) = serde_json::to_writer_pretty(file, data) {
        let _ = fs::remove_file(path);
        return Err(error.into());
    }
    let mut calls = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(digits) = name
            .to_str()
            .and_then(|n| n.strip_prefix("call-"))
            .and_then(|n| n.strip_suffix(".json"))
            && digits.len() == 20
            && digits.bytes().all(|b| b.is_ascii_digit())
            && entry.file_type()?.is_file()
        {
            calls.push(entry.path());
        }
    }
    calls.sort();
    for old in calls.into_iter().rev().skip(KEEP) {
        fs::remove_file(old)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_history_keeps_recent_calls_and_redacts_across_fragments() {
        let dir =
            std::env::temp_dir().join(format!("yapper-history-{}", getrandom::u64().unwrap()));
        for i in 0..KEEP {
            save(&dir, i as u64, &serde_json::Value::Null).unwrap();
        }
        let context = ThreadContext::new("local".into(), "t1".into()).unwrap();
        let mut history = History::new(Some(&context), "nl", 42);
        for (speaker, text) in [
            (Speaker::User, "pass"),
            (Speaker::User, "word: opaquePassword123"),
            (Speaker::Assistant, "Antwoord"),
        ] {
            history.observe(&CallEvent::Transcript(t3voice_core::Fragment {
                speaker,
                text: text.into(),
                start_ms: 0,
                end_ms: 1,
            }));
        }
        history.observe(&CallEvent::ToolStarted {
            name: "t3_thread_read".into(),
            thread_id: Some("t2".into()),
            environment_id: None,
        });
        history.write(&dir, Some(12), "user", true, 0).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), KEEP);
        assert!(!dir.join(format!("call-{:020}.json", 0)).exists());
        let file = dir.join(format!("call-{:020}.json", 42));
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        let text = fs::read_to_string(file).unwrap();
        assert!(!text.contains("opaquePassword123"));
        let data: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(data["call"]["thread_id"], "t1");
        assert_eq!(data["call"]["tools"][0]["thread_id"], "t2");
        assert_eq!(data["call"]["transcript"][1]["text"], "Antwoord");
        fs::remove_dir_all(dir).unwrap();
    }
}
