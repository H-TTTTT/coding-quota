//! Read-only native Codex Desktop / CLI rollouts. Only accounting metadata is retained.

use super::{parse_timestamp, pi, provider_id, FileKey, FileUsage, UsageEvent};
use crate::model::ProviderId;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

// Tool results (e.g. embedded images) can occupy tens of MB on a single line.
// Do not allocate those lines just to skip them. Accounting records are small.
const MAX_ROW: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct Row {
    #[serde(rename = "type")]
    kind: String,
    timestamp: Option<String>,
    payload: Payload,
}

#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: Option<String>,
    model_provider: Option<String>,
    model: Option<String>,
    response_id: Option<Box<str>>,
    usage: Option<Tokens>,
    info: Option<Snapshot>,
}

#[derive(Deserialize)]
struct Snapshot {
    last_token_usage: Option<Tokens>,
    total_token_usage: Option<Tokens>,
}

#[derive(Deserialize)]
struct Tokens {
    total_tokens: Option<u64>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

impl Tokens {
    fn total(self) -> Option<u64> {
        // Cached input and reasoning output are subsets, not extra tokens.
        self.total_tokens
            .or_else(|| self.input_tokens?.checked_add(self.output_tokens?))
    }
}

#[derive(PartialEq, Eq, Hash)]
enum Key {
    Response(Box<str>),
    // Older rollouts have no response ID. A copied history retains the exact
    // event timestamp and counters, even when the fork's session ID changes.
    Legacy(String, Option<u64>, u64),
}

pub(super) struct Record {
    key: Key,
    event: UsageEvent,
}

pub(super) fn read_file(path: &Path) -> io::Result<Vec<Record>> {
    read_session(BufReader::with_capacity(128 * 1024, File::open(path)?))
}

fn read_session(mut reader: impl BufRead) -> io::Result<Vec<Record>> {
    let mut line = Vec::new();
    let mut records = Vec::new();
    let mut found_header = false;
    let mut model = None;
    let mut previous = None;
    let mut per_response = false;
    loop {
        line.clear();
        let len = reader.by_ref().take(MAX_ROW).read_until(b'\n', &mut line)?;
        if len == 0 {
            break;
        }
        if len as u64 == MAX_ROW && !line.ends_with(b"\n") {
            reader.skip_until(b'\n')?;
            continue;
        }
        // Rollout envelopes put type before the body. Skip large unrelated
        // messages without decoding or searching their contents.
        let prefix = String::from_utf8_lossy(&line[..line.len().min(512)]);
        if !prefix.contains("\"token_usage_record\"")
            && !prefix.contains("\"turn_context\"")
            && !prefix.contains("\"session_meta\"")
            && !prefix.contains("\"token_count\"")
        {
            continue;
        }
        let raw = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line);
        let Ok(row) = serde_json::from_slice::<Row>(raw) else {
            continue;
        };
        let payload = row.payload;
        if !found_header {
            if row.kind != "session_meta" {
                continue;
            }
            if payload.model_provider.as_deref().and_then(provider_id) != Some(ProviderId::Codex) {
                return Ok(Vec::new());
            }
            found_header = true;
            model = payload.model;
            continue;
        }
        if row.kind == "turn_context" {
            model = payload.model;
            continue;
        }
        let Some(raw_time) = row.timestamp else {
            continue;
        };
        let Some(timestamp) = parse_timestamp(&raw_time) else {
            continue;
        };
        let (key, total_tokens) = match row.kind.as_str() {
            "token_usage_record" => {
                let Some(usage) = payload.usage.and_then(Tokens::total).filter(|n| *n > 0) else {
                    continue;
                };
                // Newer clients emit token_usage_record before the matching
                // token_count snapshot. Preserve any older, snapshot-only prefix
                // when resuming an old rollout, but never add both streams.
                per_response = true;
                let key = match payload.response_id.filter(|id| !id.trim().is_empty()) {
                    Some(id) => Key::Response(id),
                    None => Key::Legacy(raw_time, None, usage),
                };
                (key, usage)
            }
            "event_msg" if !per_response && payload.kind.as_deref() == Some("token_count") => {
                let Some(info) = payload.info else { continue };
                let running = info.total_token_usage.and_then(Tokens::total);
                let last = info.last_token_usage.and_then(Tokens::total);
                if running.is_some() && running == previous {
                    continue;
                }
                let delta = running.and_then(|n| n.checked_sub(previous.unwrap_or(0)));
                if running.is_some() {
                    previous = running;
                }
                let Some(usage) = last.or(delta) else {
                    continue;
                };
                (Key::Legacy(raw_time, running, usage), usage)
            }
            _ => continue,
        };
        if total_tokens > 0 {
            let model = payload
                .model
                .as_deref()
                .or(model.as_deref())
                .unwrap_or("未标记模型");
            records.push(Record {
                key,
                event: UsageEvent {
                    provider: ProviderId::Codex,
                    timestamp,
                    model: model.to_owned(),
                    total_tokens,
                },
            });
        }
    }
    Ok(records)
}

/// Preserve OMP and already deduplicated Pi usage. Add each new native response
/// once, even if it was copied to another branch or the archive directory.
pub(super) fn dedup_events(
    files: &HashMap<PathBuf, (FileKey, FileUsage)>,
    pi: &[&pi::Record],
) -> Vec<UsageEvent> {
    let mut native: Vec<_> = files
        .iter()
        .filter_map(|(path, (_, file))| match file {
            FileUsage::Codex(records) if !records.is_empty() => Some((path, records)),
            _ => None,
        })
        .collect();
    if native.is_empty() {
        return Vec::new();
    }
    native.sort_unstable_by_key(|&(path, _)| path);
    let mut responses: HashSet<&str> = pi
        .iter()
        .filter_map(|row| row.response_id.as_deref())
        .collect();
    for (_, file) in files.values() {
        if let FileUsage::Session(session) = file {
            responses.extend(session.codex_response_ids.iter().map(AsRef::as_ref));
        }
    }
    let mut legacy = HashSet::new();
    native
        .into_iter()
        .flat_map(|(_, records)| records)
        .filter(|record| match &record.key {
            Key::Response(id) => responses.insert(id.as_ref()),
            key => legacy.insert(key),
        })
        .map(|record| record.event.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str =
        r#"{"type":"session_meta","payload":{"model_provider":"openai","id":"native"}}"#;

    #[test]
    fn per_response_amount_wins_over_snapshots_and_subtotals() {
        let rows = format!(
            r#"{HEADER}
{{"type":"turn_context","payload":{{"model":"gpt-context"}}}}
{{"type":"token_usage_record","timestamp":"2026-12-19T15:59:59.999Z","payload":{{"response_id":"a","usage":{{"total_tokens":120,"input_tokens":100,"cached_input_tokens":80,"output_tokens":20,"reasoning_output_tokens":10}},"thread_token_usage":{{"total_tokens":950}}}}}}
{{"type":"event_msg","timestamp":"2026-12-19T16:00:03Z","payload":{{"type":"token_count","info":{{"last_token_usage":{{"total_tokens":120}},"total_token_usage":{{"total_tokens":950}}}}}}}}
{{"type":"token_usage_record","timestamp":"2026-12-19T16:00:04Z","payload":{{"response_id":"b","model":"gpt-actual","usage":{{"input_tokens":25,"cached_input_tokens":10,"output_tokens":5,"reasoning_output_tokens":2}},"turn_token_usage":{{"total_tokens":150}}}}}}
{{"type":"token_usage_record","timestamp":"2026-12-19T16:00:06Z","payload":{{"usage":{{"total_tokens":0,"input_tokens":21,"output_tokens":1}}}}}}
{{"type":"token_usage_record","payload":{{"usage":{{"total_tokens":33}}}}}}
{{"type":"token_usage_record","payload":
"#
        );
        let records = read_session(rows.as_bytes()).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].event.model, "gpt-context");
        assert_eq!(records[0].event.total_tokens, 120);
        assert_eq!(records[1].event.model, "gpt-actual");
        assert_eq!(records[1].event.total_tokens, 30);
        let totals = super::super::aggregate_at(
            records.into_iter().map(|r| r.event).collect(),
            parse_timestamp("2026-12-19T16:01:00Z").unwrap(),
        );
        assert_eq!(totals[0].total_tokens, 30);
        assert_eq!(totals[3].total_tokens, 150);
    }

    #[test]
    fn legacy_snapshots_are_not_cumulative_and_survive_a_format_upgrade() {
        let snapshot = |current: u64, last: Option<u64>| {
            serde_json::json!({
                "timestamp":"2026-12-19T16:00:00Z", "type":"event_msg",
                "payload": {"type":"token_count", "info": {
                    "total_token_usage":{"total_tokens":current},
                    "last_token_usage": last.map(|n| serde_json::json!({"total_tokens":n})),
                }}
            })
            .to_string()
        };
        let data = [
            HEADER.to_string(), snapshot(40, Some(40)), snapshot(40, Some(40)),
            snapshot(52, None), snapshot(7, Some(7)),
            r#"{"type":"token_usage_record","timestamp":"2026-12-19T16:00:10Z","payload":{"response_id":"new","usage":{"total_tokens":9}}}"#.to_string(),
            snapshot(16, Some(9)),
        ].join("\n");
        let tokens: Vec<_> = read_session(data.as_bytes())
            .unwrap()
            .into_iter()
            .map(|r| r.event.total_tokens)
            .collect();
        assert_eq!(tokens, [40, 12, 7, 9]);
    }

    #[test]
    fn requires_openai_rollout_and_skips_large_or_unrelated_rows() {
        let row = r#"{"type":"token_usage_record","timestamp":"2026-12-19T16:00:00Z","payload":{"response_id":"a","usage":{"total_tokens":8}}}"#;
        for header in [
            "",
            r#"{"type":"session_meta","payload":{"model_provider":"other"}}"#,
        ] {
            assert!(read_session(format!("{header}\n{row}").as_bytes())
                .unwrap()
                .is_empty());
        }
        let data = format!("{HEADER}\n{}\n{row}", "x".repeat(MAX_ROW as usize + 20));
        assert_eq!(read_session(data.as_bytes()).unwrap().len(), 1);
    }
}
