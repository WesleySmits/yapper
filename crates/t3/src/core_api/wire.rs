//! The only place that knows the shape of T3 Core's v1 JSON.
//!
//! Parses just the fields the shadow comparison needs from
//! `GET /v1/overview` and from the error body. Unknown fields are ignored
//! (Core's contract is additive), but every field that is read must meet
//! Core's v1 constraints (`contracts/v1/overview.response.schema.json`): ids,
//! codes and integers out of shape make the body malformed. Text meant for people (`reason.summary`,
//! `error.message`) is never read, so it cannot leak into a result or a log.
//! Every structure read must be a JSON object, as in Core's schema: serde's
//! derived decoding would also take a positional array.

use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, Error as _};

/// The parts of `GET /v1/overview` the comparison uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overview {
    /// Core's overview revision. Compare for equality only: it restarts lower
    /// after a Core restart.
    pub revision: u64,
    pub sources: Vec<Source>,
    pub selection: Selection,
    /// Priorities in Core's rank order (ascending `rank`).
    pub priorities: Vec<Priority>,
}

impl Overview {
    /// Thread ids of Core's first `n` priorities, in rank order.
    pub fn top(&self, n: usize) -> Vec<&str> {
        self.priorities
            .iter()
            .take(n)
            .map(|p| p.thread_id.as_str())
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub environment_id: String,
    pub state: SourceState,
    pub coverage: Coverage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceState {
    Online,
    Stale,
    Offline,
    /// A value a later Core may add.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    Complete,
    Partial,
    None,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionScope {
    All,
    Focus,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub scope: SelectionScope,
    pub project_keys: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Priority {
    pub rank: u64,
    pub environment_id: String,
    pub thread_id: String,
    pub project_key: Option<String>,
    /// `reason.code`, Core's band such as `waiting-for-answer`.
    pub category: String,
}

/// Why a body could not be used. Carries no part of the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// Not JSON, or JSON without the required fields or types.
    Malformed,
    /// Parsed, but breaks an invariant the comparison relies on (ranks not
    /// strictly ascending, a thread listed twice).
    Inconsistent,
}

/// `T` decoded from a JSON object only. Serde's derived struct decoding also
/// accepts an array of the fields in order, which Core's v1 never sends.
struct Obj<T>(T);

impl<'de, T: DeserializeOwned> Deserialize<'de> for Obj<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // A map refuses anything but an object.
        let map = serde_json::Map::deserialize(deserializer)?;
        T::deserialize(serde_json::Value::Object(map))
            .map(Obj)
            .map_err(D::Error::custom)
    }
}

/// A property Core's v1 requires but allows to be `null`: unlike a plain
/// `Option` field, a missing property is an error.
fn required_nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OverviewWire {
    revision: u64,
    sources: Vec<Obj<SourceWire>>,
    project_selection: Obj<SelectionWire>,
    priorities: Vec<Obj<PriorityWire>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceWire {
    environment_id: String,
    state: String,
    coverage: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SelectionWire {
    scope: String,
    project_keys: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PriorityWire {
    rank: u64,
    thread: Obj<ThreadWire>,
    #[serde(deserialize_with = "required_nullable")]
    project_key: Option<String>,
    reason: Obj<ReasonWire>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadWire {
    environment_id: String,
    thread_id: String,
}

#[derive(Deserialize)]
struct ReasonWire {
    code: String,
}

#[derive(Deserialize)]
struct ErrorWire {
    error: Obj<ErrorBodyWire>,
}

#[derive(Deserialize)]
struct ErrorBodyWire {
    code: String,
}

/// The largest integer JSON numbers in Core's contract may carry
/// (`Number.MAX_SAFE_INTEGER`).
pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Core's opaque id shape (environment, thread, project key):
/// `^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$`.
pub fn is_core_id(id: &str) -> bool {
    id.len() <= 128
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// Core's code shape (`reason.code`, `error.code`): `^[a-z][a-z0-9-]{0,63}$`.
fn is_code(code: &str) -> bool {
    code.len() <= 64
        && code.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl OverviewWire {
    /// Every consumed field within Core's v1 constraints.
    fn is_valid(&self) -> bool {
        self.revision <= MAX_SAFE_INTEGER
            && self
                .sources
                .iter()
                .all(|Obj(s)| is_core_id(&s.environment_id))
            && self
                .project_selection
                .0
                .project_keys
                .iter()
                .all(|key| is_core_id(key))
            && self.priorities.iter().all(|Obj(p)| {
                (1..=MAX_SAFE_INTEGER).contains(&p.rank)
                    && is_core_id(&p.thread.0.environment_id)
                    && is_core_id(&p.thread.0.thread_id)
                    && p.project_key.as_deref().is_none_or(is_core_id)
                    && is_code(&p.reason.0.code)
            })
    }
}

pub fn parse_overview(body: &[u8]) -> Result<Overview, ParseError> {
    let Obj(wire): Obj<OverviewWire> =
        serde_json::from_slice(body).map_err(|_| ParseError::Malformed)?;
    if !wire.is_valid() {
        return Err(ParseError::Malformed);
    }
    let mut priorities: Vec<Priority> = wire
        .priorities
        .into_iter()
        .map(|Obj(p)| Priority {
            rank: p.rank,
            environment_id: p.thread.0.environment_id,
            thread_id: p.thread.0.thread_id,
            project_key: p.project_key,
            category: p.reason.0.code,
        })
        .collect();
    priorities.sort_by_key(|p| p.rank);
    let ranks_strict = priorities.windows(2).all(|w| w[0].rank < w[1].rank);
    let mut seen = std::collections::HashSet::new();
    let unique = priorities
        .iter()
        .all(|p| seen.insert((p.environment_id.as_str(), p.thread_id.as_str())));
    if !ranks_strict || !unique {
        return Err(ParseError::Inconsistent);
    }
    Ok(Overview {
        revision: wire.revision,
        sources: wire
            .sources
            .into_iter()
            .map(|Obj(s)| Source {
                environment_id: s.environment_id,
                state: match s.state.as_str() {
                    "online" => SourceState::Online,
                    "stale" => SourceState::Stale,
                    "offline" => SourceState::Offline,
                    _ => SourceState::Unknown,
                },
                coverage: coverage(&s.coverage),
            })
            .collect(),
        selection: Selection {
            scope: match wire.project_selection.0.scope.as_str() {
                "all" => SelectionScope::All,
                "focus" => SelectionScope::Focus,
                _ => SelectionScope::Unknown,
            },
            project_keys: wire.project_selection.0.project_keys,
        },
        priorities,
    })
}

fn coverage(raw: &str) -> Coverage {
    match raw {
        "complete" => Coverage::Complete,
        "partial" => Coverage::Partial,
        "none" => Coverage::None,
        _ => Coverage::Unknown,
    }
}

/// `error.code` from Core's error shape, when the body has one that matches
/// the contract's pattern (`^[a-z][a-z0-9-]{0,63}$`). Never the message.
pub fn parse_error_code(body: &[u8]) -> Option<String> {
    let Obj(wire): Obj<ErrorWire> = serde_json::from_slice(body).ok()?;
    let code = wire.error.0.code;
    is_code(&code).then_some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Core's own example with fields a later Core adds (contracts/v1/examples).
    const WITH_UNKNOWN_FIELDS: &str = r#"{
      "revision": 50,
      "generatedAt": "2026-12-18T11:00:00Z",
      "laterTopLevelField": { "anything": true },
      "sources": [
        { "environmentId": "machine-a", "state": "online", "lastReadAt": "2026-12-18T10:59:59Z",
          "coverage": "complete", "laterSourceField": 1 }
      ],
      "projectSelection": { "scope": "all", "projectKeys": [], "laterSelectionField": "x" },
      "priorities": [
        { "rank": 1,
          "thread": { "environmentId": "machine-a", "threadId": "thread-0002", "laterThreadField": null },
          "projectKey": null,
          "reason": { "code": "a-reason-code-added-later", "summary": "Clients show unknown codes by summary." } }
      ],
      "quota": { "accounts": [], "laterQuotaField": [] }
    }"#;

    #[test]
    fn parses_core_example_and_ignores_unknown_fields() {
        let overview = parse_overview(WITH_UNKNOWN_FIELDS.as_bytes()).unwrap();
        assert_eq!(overview.revision, 50);
        assert_eq!(overview.selection.scope, SelectionScope::All);
        assert_eq!(overview.sources[0].state, SourceState::Online);
        assert_eq!(overview.sources[0].coverage, Coverage::Complete);
        assert_eq!(
            overview.priorities,
            vec![Priority {
                rank: 1,
                environment_id: "machine-a".into(),
                thread_id: "thread-0002".into(),
                project_key: None,
                category: "a-reason-code-added-later".into(),
            }]
        );
    }

    #[test]
    fn unknown_enum_values_are_kept_as_unknown() {
        let body = WITH_UNKNOWN_FIELDS
            .replace(r#""state": "online""#, r#""state": "sleeping""#)
            .replace(r#""scope": "all""#, r#""scope": "later""#);
        let overview = parse_overview(body.as_bytes()).unwrap();
        assert_eq!(overview.sources[0].state, SourceState::Unknown);
        assert_eq!(overview.selection.scope, SelectionScope::Unknown);
    }

    #[test]
    fn rejects_malformed_and_inconsistent_bodies() {
        assert_eq!(parse_overview(b"{not json"), Err(ParseError::Malformed));
        assert_eq!(parse_overview(b"[]"), Err(ParseError::Malformed));
        let missing = WITH_UNKNOWN_FIELDS.replace(r#""revision": 50,"#, "");
        assert_eq!(
            parse_overview(missing.as_bytes()),
            Err(ParseError::Malformed)
        );
        let duplicate = r#"{"revision":1,"sources":[],"projectSelection":{"scope":"all","projectKeys":[]},
          "priorities":[
            {"rank":1,"thread":{"environmentId":"m","threadId":"t"},"projectKey":null,"reason":{"code":"open","summary":"x"}},
            {"rank":2,"thread":{"environmentId":"m","threadId":"t"},"projectKey":null,"reason":{"code":"open","summary":"x"}}]}"#;
        assert_eq!(
            parse_overview(duplicate.as_bytes()),
            Err(ParseError::Inconsistent)
        );
        let same_rank = duplicate.replace(
            r#""rank":2,"thread":{"environmentId":"m","threadId":"t"}"#,
            r#""rank":1,"thread":{"environmentId":"m","threadId":"u"}"#,
        );
        assert_eq!(
            parse_overview(same_rank.as_bytes()),
            Err(ParseError::Inconsistent)
        );
    }

    #[test]
    fn fields_outside_cores_v1_constraints_are_malformed() {
        let body = WITH_UNKNOWN_FIELDS;
        let bad = [
            // Integers past Number.MAX_SAFE_INTEGER, and rank 0.
            body.replace(r#""revision": 50,"#, r#""revision": 9007199254740992,"#),
            body.replace(r#""rank": 1,"#, r#""rank": 9007199254740992,"#),
            body.replace(r#""rank": 1,"#, r#""rank": 0,"#),
            body.replace(r#""rank": 1,"#, r#""rank": -1,"#),
            body.replace(r#""rank": 1,"#, r#""rank": 1.5,"#),
            // Ids out of shape.
            body.replace(
                r#""environmentId": "machine-a", "state""#,
                r#""environmentId": "machine a", "state""#,
            ),
            body.replace(
                r#""environmentId": "machine-a", "threadId""#,
                r#""environmentId": "-machine-a", "threadId""#,
            ),
            body.replace(r#""threadId": "thread-0002""#, r#""threadId": """#),
            body.replace(
                r#""threadId": "thread-0002""#,
                &format!(r#""threadId": "{}""#, "t".repeat(129)),
            ),
            body.replace(r#""projectKey": null"#, r#""projectKey": "p/1""#),
            body.replace(r#""projectKeys": []"#, r#""projectKeys": ["p 1"]"#),
            // Reason codes out of shape.
            body.replace(
                r#""code": "a-reason-code-added-later""#,
                r#""code": "Blocked""#,
            ),
            body.replace(
                r#""code": "a-reason-code-added-later""#,
                r#""code": "1open""#,
            ),
            body.replace(
                r#""code": "a-reason-code-added-later""#,
                &format!(r#""code": "{}""#, "a".repeat(65)),
            ),
        ];
        for body in bad {
            assert_ne!(body, WITH_UNKNOWN_FIELDS, "the replacement applied");
            assert_eq!(
                parse_overview(body.as_bytes()),
                Err(ParseError::Malformed),
                "{body}"
            );
        }
        let edges = body
            .replace(r#""revision": 50,"#, r#""revision": 9007199254740991,"#)
            .replace(r#""rank": 1,"#, r#""rank": 9007199254740991,"#)
            .replace(
                r#""threadId": "thread-0002""#,
                &format!(r#""threadId": "T{}""#, "a.b_c:d-".repeat(15)),
            )
            .replace(r#""projectKey": null"#, r#""projectKey": "p-1""#);
        let overview = parse_overview(edges.as_bytes()).unwrap();
        assert_eq!(overview.revision, MAX_SAFE_INTEGER);
        assert_eq!(overview.priorities[0].rank, MAX_SAFE_INTEGER);
    }

    #[test]
    fn project_key_must_be_present_but_may_be_null() {
        let explicit_null = WITH_UNKNOWN_FIELDS;
        assert!(explicit_null.contains(r#""projectKey": null,"#));
        assert_eq!(
            parse_overview(explicit_null.as_bytes()).unwrap().priorities[0].project_key,
            None
        );
        let omitted = WITH_UNKNOWN_FIELDS.replace(r#""projectKey": null,"#, "");
        assert_ne!(omitted, WITH_UNKNOWN_FIELDS, "the replacement applied");
        assert_eq!(
            parse_overview(omitted.as_bytes()),
            Err(ParseError::Malformed)
        );
    }

    #[test]
    fn positional_arrays_instead_of_objects_are_malformed() {
        let source = r#"{"environmentId":"m","state":"online","coverage":"complete"}"#;
        let selection = r#"{"scope":"all","projectKeys":[]}"#;
        let thread = r#"{"environmentId":"m","threadId":"t"}"#;
        let reason = r#"{"code":"open","summary":"x"}"#;
        let overview = |source: &str, selection: &str, priority: &str| {
            format!(
                r#"{{"revision":1,"sources":[{source}],"projectSelection":{selection},"priorities":[{priority}]}}"#
            )
        };
        let priority = |thread: &str, reason: &str| {
            format!(r#"{{"rank":1,"thread":{thread},"projectKey":null,"reason":{reason}}}"#)
        };
        let good = overview(source, selection, &priority(thread, reason));
        assert!(parse_overview(good.as_bytes()).is_ok(), "the base parses");

        let bad = [
            // The whole overview, in field order.
            format!(
                r#"[1,[{source}],{selection},[{}]]"#,
                priority(thread, reason)
            ),
            overview(
                r#"["m","online","complete"]"#,
                selection,
                &priority(thread, reason),
            ),
            overview(source, r#"["all",[]]"#, &priority(thread, reason)),
            overview(source, selection, &format!(r#"[1,{thread},null,{reason}]"#)),
            overview(source, selection, &priority(r#"["m","t"]"#, reason)),
            overview(source, selection, &priority(thread, r#"["open"]"#)),
        ];
        for body in bad {
            assert_eq!(
                parse_overview(body.as_bytes()),
                Err(ParseError::Malformed),
                "{body}"
            );
        }

        assert_eq!(parse_error_code(br#"[{"code":"unauthenticated"}]"#), None);
        assert_eq!(parse_error_code(br#"{"error":["unauthenticated"]}"#), None);
    }

    #[test]
    fn sorts_priorities_by_rank() {
        let body = r#"{"revision":1,"sources":[],"projectSelection":{"scope":"all","projectKeys":[]},
          "priorities":[
            {"rank":2,"thread":{"environmentId":"m","threadId":"b"},"projectKey":null,"reason":{"code":"open","summary":"x"}},
            {"rank":1,"thread":{"environmentId":"m","threadId":"a"},"projectKey":"p","reason":{"code":"blocked","summary":"x"}}]}"#;
        let overview = parse_overview(body.as_bytes()).unwrap();
        assert_eq!(overview.top(5), vec!["a", "b"]);
    }

    #[test]
    fn error_code_only_when_it_matches_the_contract() {
        assert_eq!(
            parse_error_code(br#"{"error":{"code":"unauthenticated","message":"No credential."}}"#)
                .as_deref(),
            Some("unauthenticated")
        );
        assert_eq!(
            parse_error_code(br#"{"error":{"code":"Bad Code","message":"x"}}"#),
            None
        );
        assert_eq!(parse_error_code(b"<html>"), None);
    }
}
