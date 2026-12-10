//! Task runner stdout contract v1 (decent 0.1.0): the NDJSON events a task
//! runner package (for example the depth runner) writes on stdout. The full
//! contract (stdin, environment, events) is documented in
//! `packages/protocol/src/task-runner.ts`; both sides are pinned by
//! `packages/protocol/fixtures/task-runner-stdout-v1.json`.

use serde::{Deserialize, Deserializer, Serialize};

/// The contract version this node speaks.
pub const TASK_RUNNER_CONTRACT_VERSION: u32 = 1;

/// One line of task runner stdout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TaskRunnerEvent {
    #[serde(rename_all = "camelCase")]
    Progress {
        items_done: u64,
        #[serde(deserialize_with = "positive_u64")]
        items_total: u64,
    },
    #[serde(rename_all = "camelCase")]
    Item {
        #[serde(deserialize_with = "item_id")]
        id: String,
        ok: bool,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "short_text"
        )]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ms: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Done { wall_ms: u64 },
    #[serde(rename_all = "camelCase")]
    Error {
        kind: TaskErrorKind,
        #[serde(deserialize_with = "message_text")]
        message: String,
    },
}

/// `error.kind`. Closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskErrorKind {
    BadInput,
    OutOfMemory,
    Model,
    Upload,
    Internal,
}

fn positive_u64<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let v = u64::deserialize(d)?;
    if v == 0 {
        return Err(serde::de::Error::custom("itemsTotal is at least 1"));
    }
    Ok(v)
}

fn item_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = String::deserialize(d)?;
    let n = v.chars().count();
    if !(1..=64).contains(&n) {
        return Err(serde::de::Error::custom("item id is 1 to 64 characters"));
    }
    Ok(v)
}

fn checked_text<E: serde::de::Error>(v: String) -> Result<String, E> {
    if v.chars().count() > 500 {
        return Err(E::custom("at most 500 characters"));
    }
    Ok(v)
}

fn short_text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    checked_text(String::deserialize(d)?).map(Some)
}

fn message_text<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    checked_text(String::deserialize(d)?)
}

/// Parse one stdout line; `None` for a line that is not a contract event
/// (the caller counts those and moves on).
pub fn parse_line(line: &str) -> Option<TaskRunnerEvent> {
    serde_json::from_str(line.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> serde_json::Value {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../packages/protocol/fixtures/task-runner-stdout-v1.json"
        );
        serde_json::from_str(&std::fs::read_to_string(path).expect("fixture file")).unwrap()
    }

    #[test]
    fn task_runner_fixtures_accept_and_round_trip() {
        let f = fixtures();
        assert_eq!(f["contractVersion"], TASK_RUNNER_CONTRACT_VERSION);
        for case in f["accept"].as_array().unwrap() {
            let line = &case["line"];
            let parsed: TaskRunnerEvent = serde_json::from_value(line.clone())
                .unwrap_or_else(|e| panic!("accept {}: {e}", case["name"]));
            assert_eq!(
                &serde_json::to_value(&parsed).unwrap(),
                line,
                "{}",
                case["name"]
            );
        }
    }

    #[test]
    fn task_runner_fixtures_reject() {
        let f = fixtures();
        for case in f["reject"].as_array().unwrap() {
            assert!(
                serde_json::from_value::<TaskRunnerEvent>(case["line"].clone()).is_err(),
                "reject {} parsed",
                case["name"]
            );
        }
    }

    #[test]
    fn a_non_event_line_is_none() {
        assert_eq!(parse_line("loading model..."), None);
        assert_eq!(
            parse_line(r#"{"type":"done","wallMs":5}"#),
            Some(TaskRunnerEvent::Done { wall_ms: 5 })
        );
    }
}
