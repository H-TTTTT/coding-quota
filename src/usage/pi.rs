//! 只读 Pi session JSONL。不加载 auth/models 配置，也不保留对话或工具正文。

use super::{provider_id, session_time_ms, FileKey, FileUsage, SessionEntryKey, UsageEvent};
use crate::model::ProviderId;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

pub(super) struct Record {
    pub(super) key: Option<SessionEntryKey>,
    pub(super) response_id: Option<Box<str>>,
    pub(super) event: UsageEvent,
}

#[derive(Deserialize)]
struct Header {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    version: Option<u32>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    timestamp: Option<String>,
    message: Option<Message>,
    provider: Option<String>,
    model: Option<String>,
    usage: Option<Tokens>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
    role: String,
    provider: Option<String>,
    model: Option<String>,
    response_model: Option<String>,
    response_id: Option<Box<str>>,
    timestamp: Option<i64>,
    usage: Option<Tokens>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tokens {
    total_tokens: Option<u64>,
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
}

impl Tokens {
    fn total(&self) -> Option<u64> {
        self.total_tokens.or_else(|| {
            // reasoning、缓存 TTL 明细等已经属于 output/cacheWrite，不能重复加。
            [self.input, self.output, self.cache_read, self.cache_write]
                .into_iter()
                .flatten()
                .try_fold(0, u64::checked_add)
        })
    }
}

pub(super) fn read_file(path: &Path) -> io::Result<Vec<Record>> {
    read_session(BufReader::with_capacity(64 * 1024, File::open(path)?))
}

fn read_session(mut reader: impl BufRead) -> io::Result<Vec<Record>> {
    let mut line = Vec::new();
    // 有些从 OMP 导入的 Pi 会话仍保留开头的 title 行。必须存在 session 头，
    // 不把 JSONL 工具产物/事件追踪文件当成会话。
    loop {
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(Vec::new());
        }
        let raw = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line);
        if !raw.iter().all(u8::is_ascii_whitespace) {
            match serde_json::from_slice::<Header>(raw) {
                Ok(head) if head.kind == "title" => {}
                Ok(head)
                    if head.kind == "session"
                        && head
                            .version
                            .is_some_and(|version| (1..=3).contains(&version))
                        && head.id.as_deref().is_some_and(|id| !id.is_empty()) =>
                {
                    break;
                }
                _ => return Ok(Vec::new()),
            }
        }
        line.clear();
    }

    let mut records = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let Ok(raw) = std::str::from_utf8(&line) else {
            continue;
        };
        if raw.contains("\"usage\"") {
            if let Some(record) = serde_json::from_str::<Entry>(raw)
                .ok()
                .and_then(parse_entry)
            {
                records.push(record);
            }
        }
    }
    Ok(records)
}

fn parse_entry(row: Entry) -> Option<Record> {
    let (provider, model, usage, message_ms, response_id) = match row.kind.as_str() {
        "message" => {
            let message = row.message?;
            if message.role != "assistant" {
                return None;
            }
            (
                message.provider,
                message
                    .response_model
                    .filter(|model| !model.trim().is_empty())
                    .or(message.model),
                message.usage,
                message.timestamp,
                message.response_id,
            )
        }
        "usage" => (row.provider, row.model, row.usage, None, None),
        _ => return None,
    };
    let provider = pi_provider_id(provider?.trim())?;
    let model = model?;
    let model = model.trim();
    let timestamp_ms = session_time_ms(message_ms, row.timestamp.as_deref())?;
    let total_tokens = usage?.total()?;
    if total_tokens == 0 || model.is_empty() {
        return None;
    }
    Some(Record {
        key: SessionEntryKey::new(row.id.as_deref(), timestamp_ms),
        response_id: response_id.filter(|id| provider == ProviderId::Codex && !id.is_empty()),
        event: UsageEvent {
            provider,
            timestamp: timestamp_ms / 1_000,
            model: model.into(),
            total_tokens,
        },
    })
}

fn pi_provider_id(raw: &str) -> Option<ProviderId> {
    match raw.to_ascii_lowercase().as_str() {
        "zai-coding-cn" => Some(ProviderId::Glm),
        "kimi-coding" => Some(ProviderId::Kimi),
        "minimax" | "minimax-cn" => Some(ProviderId::Minimax),
        raw => provider_id(raw),
    }
}

/// Pi 记录与 OMP 会话记录去重：同一条调用可能既被 OMP 导入过、又在 Pi 里留有原记录。
/// OMP 优先——迁移可能为历史记录替换了模型/平台，不能按 Pi 的新标签重算。
pub(super) fn dedup_records(files: &HashMap<PathBuf, (FileKey, FileUsage)>) -> Vec<&Record> {
    let mut pi_files: Vec<_> = files
        .iter()
        .filter_map(|(path, (_, usage))| match usage {
            FileUsage::Pi(records) if !records.is_empty() => Some((path, records)),
            _ => None,
        })
        .collect();
    if pi_files.is_empty() {
        return Vec::new();
    }
    let mut seen: HashSet<_> = files
        .values()
        .filter_map(|(_, usage)| match usage {
            FileUsage::Session(session) => Some(session.omp_entries.iter()),
            _ => None,
        })
        .flatten()
        .collect();
    // 分支和克隆复制既有条目，但分支自己的新条目仍正常计入。
    pi_files.sort_unstable_by_key(|&(path, _)| path);
    pi_files
        .into_iter()
        .flat_map(|(_, records)| records)
        .filter(|record| record.key.as_ref().is_none_or(|key| seen.insert(key)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = r#"{"type":"session","version":3,"id":"test-session"}"#;

    #[test]
    fn reads_per_call_usage_and_model_not_selected_model() {
        let data = format!(
            r#"{{"type":"title","title":"Imported"}}
{HEADER}
{{"type":"model_change","provider":"openai-codex","modelId":"unused"}}
{{"type":"message","id":"one","timestamp":"2026-12-02T00:00:01Z","message":{{"role":"assistant","provider":"zai-coding-cn","model":"alias","responseModel":"glm-5.4","timestamp":1796169599999,"usage":{{"totalTokens":100,"output":40,"reasoningTokens":25}}}}}}
{{"type":"message","id":"two","timestamp":"2026-12-02T00:00:02Z","message":{{"role":"assistant","provider":"openai-codex","model":"gpt-6.2-sol","stopReason":"aborted","usage":{{"input":10,"output":20,"cacheRead":30,"cacheWrite":40,"cacheWrite1h":5,"reasoning":9}}}}}}
{{"type":"usage","id":"three","timestamp":"2026-12-02T00:00:03Z","kind":"cache_warm","provider":"kimi-coding","model":"kimi-for-coding","usage":{{"totalTokens":42}}}}
"#
        );
        let records = read_session(data.as_bytes()).unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].event.provider, ProviderId::Glm);
        assert_eq!(records[0].event.model, "glm-5.4");
        assert_eq!(records[0].event.total_tokens, 100);
        assert_eq!(records[0].event.timestamp, 1_796_169_599);
        assert_eq!(
            records[0].key.as_ref().unwrap().timestamp_ms,
            1_796_169_599_999
        );
        assert_eq!(records[1].event.provider, ProviderId::Codex);
        assert_eq!(records[1].event.total_tokens, 100);
        assert_eq!(
            records[1].event.timestamp,
            super::super::parse_timestamp("2026-12-02T00:00:02Z").unwrap()
        );
        assert_eq!(records[2].event.provider, ProviderId::Kimi);
        assert_eq!(records[2].event.total_tokens, 42);
    }

    #[test]
    fn excludes_unknown_platforms_non_usage_rows_and_malformed_lines() {
        let data = format!(
            r#"{HEADER}
{{"type":"message","message":{{"role":"toolResult","provider":"deepseek","model":"test","timestamp":1796169600000,"usage":{{"totalTokens":44}}}}}}
{{"type":"compaction","timestamp":"2026-12-02T00:00:01Z","usage":{{"totalTokens":55}},"tokensBefore":300000}}
{{"type":"message","message":{{"role":"assistant","provider":"openrouter","model":"glm-5.4","timestamp":1796169600000,"usage":{{"totalTokens":66}}}}}}
{{"type":"message","message":{{"role":"assistant","provider":"google","model":"gemini-4-carbon","timestamp":1796169600000,"usage":{{"totalTokens":77}}}}}}
{{"type":"message","message":{{"role":"assistant","provider":"deepseek","model":"test","timestamp":1796169600000,"usage":{{"totalTokens":0,"input":88}}}}}}
{{"type":"message","message":{{"role":"assistant","provider":"deepseek","model":"test","usage":{{"totalTokens":99}}}}}}
{{"type":"message","message":{{"role":"assistant","provider":"deepseek","model":"test","timestamp":1796169600000,"usage":{{"input":18446744073709551615,"output":1}}}}}}
{{"type":"usage","provider":"minimax-cn","model":"MiniMax-M3","timestamp":"2026-12-02T00:00:02Z","usage":{{"totalTokens":5}}}}
{{"type":"message","usage":
"#
        );
        let records = read_session(data.as_bytes()).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event.provider, ProviderId::Minimax);
        assert_eq!(records[0].event.total_tokens, 5);
        let sidecar = b"{\"type\":\"usage\",\"provider\":\"deepseek\",\"model\":\"test\",\"timestamp\":\"2026-12-02T00:00:00Z\",\"usage\":{\"totalTokens\":800}}";
        assert!(read_session(sidecar.as_slice()).unwrap().is_empty());
    }
}
