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
        #[serde(deserialize_with = "item_count")]
        items_done: u64,
        #[serde(deserialize_with = "positive_item_count")]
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
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_millis"
        )]
        ms: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Done {
        #[serde(deserialize_with = "millis")]
        wall_ms: u64,
    },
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

use crate::protocol::{is_plain_name, js_len, MAX_SAFE_INTEGER, MAX_TASK_ITEMS};

fn item_count<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let v = u64::deserialize(d)?;
    if v > MAX_TASK_ITEMS {
        return Err(serde::de::Error::custom("at most 200 items"));
    }
    Ok(v)
}

fn positive_item_count<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let v = item_count(d)?;
    if v == 0 {
        return Err(serde::de::Error::custom("itemsTotal is at least 1"));
    }
    Ok(v)
}

fn millis<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let v = u64::deserialize(d)?;
    if v > MAX_SAFE_INTEGER {
        return Err(serde::de::Error::custom(
            "larger than a JavaScript number holds exactly",
        ));
    }
    Ok(v)
}

fn present_millis<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    millis(d).map(Some)
}

fn item_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = String::deserialize(d)?;
    if !is_plain_name(&v) {
        return Err(serde::de::Error::custom(
            "item ids are plain lowercase names",
        ));
    }
    Ok(v)
}

fn checked_text<E: serde::de::Error>(v: String) -> Result<String, E> {
    if js_len(&v) > 500 {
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
