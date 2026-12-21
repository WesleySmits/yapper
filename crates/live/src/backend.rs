//! Bookkeeping for Responses delegation: which function calls belong to which
//! backend response, and when that response may be continued.
//!
//! `response.create` carries no response id and must be sent once per response
//! with function calls, after its terminal event and after all its outputs.

use std::collections::HashSet;

/// Local handle for a backend response.
pub type Key = u64;

struct Tracked {
    key: Key,
    /// Absent when a function call arrived without a preceding
    /// `response.created`.
    response_id: Option<String>,
    delegation_id: Option<String>,
    had_calls: bool,
    /// Function calls whose output has not been sent yet.
    open_calls: usize,
    ended: bool,
}

#[derive(Default)]
pub struct Tracker {
    responses: Vec<Tracked>,
    /// The server rejects a second result for the same call.
    seen_calls: HashSet<String>,
    next_key: Key,
}

impl Tracker {
    pub fn created(&mut self, response_id: String, delegation_id: Option<String>) {
        let known = |r: &Tracked| r.response_id.as_ref() == Some(&response_id);
        if !self.responses.iter().any(known) {
            self.track(Some(response_id), delegation_id);
        }
    }

    fn track(&mut self, response_id: Option<String>, delegation_id: Option<String>) -> usize {
        self.next_key += 1;
        self.responses.push(Tracked {
            key: self.next_key,
            response_id,
            delegation_id,
            had_calls: false,
            open_calls: 0,
            ended: false,
        });
        self.responses.len() - 1
    }

    /// Registers a function call. `None` when it was already registered.
    ///
    /// Output-item events carry no response id, so the call belongs to the
    /// newest running response of the same delegation, else to one whose
    /// delegation is unknown. Without a delegation id it belongs to the newest
    /// running response.
    pub fn call(&mut self, call_id: &str, delegation_id: Option<&str>) -> Option<Key> {
        if !self.seen_calls.insert(call_id.to_owned()) {
            return None;
        }
        let running = |wanted: Option<&str>| {
            self.responses
                .iter()
                .rposition(|r| !r.ended && r.delegation_id.as_deref() == wanted)
        };
        let index = match delegation_id {
            Some(id) => running(Some(id)).or_else(|| running(None)),
            None => self.responses.iter().rposition(|r| !r.ended),
        };
        let index = index.unwrap_or_else(|| self.track(None, delegation_id.map(str::to_owned)));
        let response = &mut self.responses[index];
        response.had_calls = true;
        response.open_calls += 1;
        Some(response.key)
    }

    /// The terminal event of a response. True when it must be continued now.
    pub fn ended(&mut self, response_id: &str, delegation_id: Option<&str>) -> bool {
        let index = self
            .responses
            .iter()
            .position(|r| r.response_id.as_deref() == Some(response_id))
            .or_else(|| {
                self.responses.iter().rposition(|r| {
                    !r.ended
                        && r.response_id.is_none()
                        && r.delegation_id.as_deref() == delegation_id
                })
            });
        let Some(index) = index else {
            return false;
        };
        self.responses[index].ended = true;
        self.settle(index)
    }

    /// The output of one call was sent. True when its response must be
    /// continued now.
    pub fn answered(&mut self, key: Key) -> bool {
        let Some(index) = self.responses.iter().position(|r| r.key == key) else {
            return false;
        };
        let response = &mut self.responses[index];
        response.open_calls = response.open_calls.saturating_sub(1);
        self.settle(index)
    }

    /// Forgets a finished response, so that it is continued at most once.
    fn settle(&mut self, index: usize) -> bool {
        let response = &self.responses[index];
        if !response.ended || response.open_calls > 0 {
            return false;
        }
        self.responses.remove(index).had_calls
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_delegations_are_continued_separately() {
        let mut tracker = Tracker::default();
        tracker.created("r1".into(), Some("d1".into()));
        tracker.created("r2".into(), Some("d2".into()));
        let one = tracker.call("c1", Some("d1")).unwrap();
        let two = tracker.call("c2", Some("d2")).unwrap();
        assert_ne!(one, two);
        assert!(!tracker.ended("r1", Some("d1")));
        assert!(!tracker.answered(two), "r2 is still running");
        assert!(tracker.answered(one));
        assert!(tracker.ended("r2", Some("d2")));
        assert!(tracker.responses.is_empty());
    }

    #[test]
    fn a_repeated_call_or_terminal_event_changes_nothing() {
        let mut tracker = Tracker::default();
        tracker.created("r1".into(), None);
        let key = tracker.call("c1", None).unwrap();
        assert_eq!(tracker.call("c1", None), None);
        assert!(!tracker.answered(key));
        assert!(tracker.ended("r1", None));
        assert!(!tracker.ended("r1", None));
        assert!(!tracker.answered(key));
    }

    #[test]
    fn a_call_without_a_known_response_is_still_continued() {
        let mut tracker = Tracker::default();
        let key = tracker.call("c1", Some("d1")).unwrap();
        assert!(!tracker.answered(key));
        assert!(tracker.ended("r1", Some("d1")));
    }
}
