//! 本机 OMP、Claude Code 与 Antigravity 桌面客户端的 token 用量。
//!
//! 按模型调用聚合成当日（北京时间 0 点清零）/ 近 7 天 / 30 天与本机累计。
//! 「本机累计」只是当前设备仍保留的日志合计，不等于服务端账号累计。
//! JSONL 按 (mtime, size) 缓存，Antigravity SQLite 同时观察 WAL；扫描结果保留 120 秒。
//! Antigravity 仅只读本机记录，不调用模型、额度接口或认证接口。

use crate::credentials;
use crate::model::{ProviderId, UsageModel, UsageRow};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

mod agy;

/// 聚合结果的保鲜间隔：与挂件刷新节奏一致，避免每轮都重扫目录。
const REFRESH_INTERVAL: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
struct UsageEvent {
    provider: ProviderId,
    timestamp: i64,
    model: String,
    total_tokens: u64,
}

/// 文件级缓存键：任一维度变化才重新解析。
#[derive(Clone, PartialEq)]
struct FileKey {
    mtime: SystemTime,
    size: u64,
    /// SQLite 的新调用可能仍在 WAL，主数据库的 mtime/size 此时不会变化。
    wal: Option<(SystemTime, u64)>,
}

#[derive(Default)]
struct Store {
    files: HashMap<PathBuf, (FileKey, Vec<UsageEvent>)>,
    scanned_at: Option<Instant>,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

/// 把本机聚合挂到报表上：缺失授权的卡片不挂；已有的远端行保留在后面。
pub fn attach(report: &mut crate::model::ProviderReport) {
    if report.is_missing() {
        return;
    }
    let mut rows = rows_for(report.provider);
    if rows.is_empty() {
        return;
    }
    let existing = report.usage.take().unwrap_or_default();
    rows.extend(existing);
    report.usage = Some(rows);
}

fn rows_for(provider: ProviderId) -> Vec<UsageRow> {
    refresh_if_stale();
    let guard = STORE.lock().ok();
    let events: Vec<UsageEvent> = guard
        .as_ref()
        .and_then(|guard| guard.as_ref())
        .map(|store| {
            store
                .files
                .values()
                .flat_map(|(_, events)| events.iter())
                .filter(|event| event.provider == provider)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if provider == ProviderId::Antigravity {
        let (gemini, claude_gpt): (Vec<UsageEvent>, Vec<UsageEvent>) =
            events.into_iter().partition(|e| is_gemini_model(&e.model));
        let mut rows = Vec::new();
        let mut gemini_rows = aggregate(gemini);
        for row in &mut gemini_rows {
            row.group = Some("gemini".into());
        }
        rows.extend(gemini_rows);
        let mut claude_gpt_rows = aggregate(claude_gpt);
        for row in &mut claude_gpt_rows {
            row.group = Some("claude_gpt".into());
        }
        rows.extend(claude_gpt_rows);
        rows
    } else {
        aggregate(events)
    }
}

fn is_gemini_model(model: &str) -> bool {
    model.to_ascii_lowercase().starts_with("gemini")
}
/// 当日北京时间 00:00:00 对应的 UTC 秒级时间戳（每天 0 点清零）。
fn beijing_midnight_cutoff(now: i64) -> i64 {
    const BEIJING_OFFSET: i64 = 8 * 3_600;
    const DAY_SECS: i64 = 86_400;
    let beijing_now = now.saturating_add(BEIJING_OFFSET);
    beijing_now.div_euclid(DAY_SECS) * DAY_SECS - BEIJING_OFFSET
}

/// 按事件时间聚合为 1d（北京时间 0 点起）/ 7d / 30d / 本机累计四档；零值档不输出。
fn aggregate(events: Vec<UsageEvent>) -> Vec<UsageRow> {
    aggregate_at(events, chrono::Utc::now().timestamp())
}

fn aggregate_at(events: Vec<UsageEvent>, now: i64) -> Vec<UsageRow> {
    // (id, 英文说明, 下限秒级时间戳)；1d 为当日北京时间 0 点，「本机累计」无时间下限。
    let buckets: [(&str, &str, i64); 4] = [
        ("1d", "last 1 day", beijing_midnight_cutoff(now)),
        ("7d", "last 7 days", now.saturating_sub(7 * 86_400)),
        ("30d", "last 30 days", now.saturating_sub(30 * 86_400)),
        ("all", "local total", i64::MIN),
    ];
    let mut models: [HashMap<String, u64>; 4] = Default::default();
    let mut totals = [0_u64; 4];
    for event in events {
        for (index, (_, _, cutoff)) in buckets.iter().enumerate() {
            if event.timestamp >= *cutoff {
                totals[index] += event.total_tokens;
                *models[index].entry(event.model.clone()).or_default() += event.total_tokens;
            }
        }
    }
    let mut rows = Vec::new();
    for ((id, label, _), (total, models)) in buckets.iter().zip(totals.into_iter().zip(models)) {
        if total == 0 {
            continue;
        }
        rows.push(UsageRow {
            id: id.to_string(),
            label: label.to_string(),
            source: "local".into(),
            total_tokens: total,
            group: None,
            models: sorted_models(models),
        });
    }
    rows
}

fn sorted_models(models: HashMap<String, u64>) -> Vec<UsageModel> {
    let mut models: Vec<UsageModel> = models
        .into_iter()
        .map(|(name, total_tokens)| UsageModel { name, total_tokens })
        .collect();
    models.sort_by(|a, b| {
        b.total_tokens
            .cmp(&a.total_tokens)
            .then(a.name.cmp(&b.name))
    });
    models
}

fn refresh_if_stale() {
    let mut guard = match STORE.lock() {
        Ok(guard) => guard,
        Err(_) => return,
    };
    if let Some(store) = guard.as_ref() {
        if store
            .scanned_at
            .is_some_and(|at| at.elapsed() < REFRESH_INTERVAL)
        {
            return;
        }
    }
    let mut store = guard.take().unwrap_or_default();
    let mut roots = Vec::new();
    if let Some(root) = credentials::omp_sessions_root() {
        roots.push(root);
    }
    for root in credentials::claude_projects_roots() {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    let agy_root = credentials::antigravity_conversations_root();
    scan_roots(&mut store, &roots, agy_root.as_deref());
    store.scanned_at = Some(Instant::now());
    *guard = Some(store);
}

/// 增量扫描：JSONL 与原生 SQLite 各自解析，未变的事件直接复用，避免反复累加。
fn scan_roots(store: &mut Store, roots: &[PathBuf], agy_root: Option<&Path>) {
    let mut current: Vec<PathBuf> = Vec::new();
    for root in roots {
        collect_jsonl(root, &mut current);
    }
    if let Some(root) = agy_root {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "db") && path.is_file() {
                    current.push(path);
                }
            }
        }
    }
    let mut next = HashMap::new();
    for path in current {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let native = path.extension().is_some_and(|ext| ext == "db");
        let wal = native
            .then(|| {
                let mut wal = path.as_os_str().to_os_string();
                wal.push("-wal");
                let meta = std::fs::metadata(wal).ok()?;
                Some((meta.modified().ok()?, meta.len()))
            })
            .flatten();
        let key = FileKey {
            mtime: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            size: meta.len(),
            wal,
        };
        let previous = store.files.remove(&path);
        if previous.as_ref().is_some_and(|(old, _)| *old == key) {
            next.insert(path, previous.unwrap());
            continue;
        }
        let events = if native {
            agy::read_database(&path)
        } else {
            Some(parse_file(&path))
        };
        if let Some(events) = events {
            next.insert(path, (key, events));
        } else if let Some(previous) = previous {
            // 正在建表/被锁定时保留上次有效统计，且不记录新 key，后续继续重读。
            next.insert(path, previous);
        }
    }
    store.files = next;
}

fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "jsonl") {
            out.push(path);
        }
    }
}

fn parse_file(path: &Path) -> Vec<UsageEvent> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut events: Vec<UsageEvent> = Vec::new();
    let mut claude_msg_index: HashMap<String, usize> = HashMap::new();
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            continue;
        };
        // 逐行先做包含判断，绝大多数行（用户输入、工具输出）不含 usage。
        if !line.contains("\"usage\"") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let message = row
            .get("message")
            .filter(|message| message.is_object())
            .unwrap_or(&row);
        let model_raw = message.get("model").and_then(Value::as_str);
        let is_claude_code_assistant = message.get("provider").is_none()
            && (row.get("type").and_then(Value::as_str) == Some("assistant")
                || message.get("role").and_then(Value::as_str) == Some("assistant"));
        let inferred_claude_code_provider = is_claude_code_assistant
            .then_some(model_raw)
            .flatten()
            .and_then(provider_from_claude_code_model);
        let Some(provider) = message
            .get("provider")
            .and_then(Value::as_str)
            .and_then(provider_id)
            .or(inferred_claude_code_provider)
        else {
            continue;
        };
        let Some(usage) = message.get("usage").and_then(Value::as_object) else {
            continue;
        };
        let total = usage
            .get("totalTokens")
            .or_else(|| usage.get("total_tokens"))
            .and_then(as_u64)
            .unwrap_or_else(|| {
                [
                    "input",
                    "output",
                    "reasoningTokens",
                    "cacheRead",
                    "cacheWrite",
                    "input_tokens",
                    "output_tokens",
                    "cache_read_input_tokens",
                    "cache_creation_input_tokens",
                ]
                .iter()
                .map(|key| usage.get(*key).and_then(as_u64).unwrap_or(0))
                .sum()
            });
        if total == 0 {
            continue;
        }
        let model = model_raw.unwrap_or("未标记模型").to_string();
        let timestamp = row
            .get("timestamp")
            .or_else(|| message.get("timestamp"))
            .and_then(Value::as_str)
            .and_then(parse_timestamp)
            .unwrap_or(0);
        let event = UsageEvent {
            provider,
            timestamp,
            model,
            total_tokens: total,
        };
        if inferred_claude_code_provider.is_some() {
            if let Some(msg_id) = message
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                if let Some(&idx) = claude_msg_index.get(msg_id) {
                    events[idx] = event;
                    continue;
                }
                claude_msg_index.insert(msg_id.to_string(), events.len());
            }
        }
        events.push(event);
    }
    events
}

fn as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn parse_timestamp(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Utc).timestamp())
}

/// Claude Code 原生会话 JSONL 不带 `provider` 字段，仅按模型名前缀归属到对应平台卡片。
fn provider_from_claude_code_model(model: &str) -> Option<ProviderId> {
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("claude-") {
        Some(ProviderId::Claude)
    } else if lower.starts_with("glm-") {
        Some(ProviderId::Glm)
    } else {
        None
    }
}

/// OMP 凭据库里的 provider 名映射到卡片平台；未识别的不计。
fn provider_id(raw: &str) -> Option<ProviderId> {
    match raw {
        "openai-codex" | "openai" | "codex" => Some(ProviderId::Codex),
        "anthropic" => Some(ProviderId::Claude),
        "xai-oauth" | "xai" => Some(ProviderId::Grok),
        "zhipu-coding-plan" | "zhipuai-coding-plan" | "zai" => Some(ProviderId::Glm),
        "kimi-code" | "kimi-for-coding" | "kimi" => Some(ProviderId::Kimi),
        "cursor" => Some(ProviderId::Cursor),
        "devin" => Some(ProviderId::Devin),
        "google-antigravity" => Some(ProviderId::Antigravity),
        "deepseek" => Some(ProviderId::Deepseek),
        "minimax-code-cn" => Some(ProviderId::Minimax),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_session(dir: &Path, name: &str, lines: &[String]) -> PathBuf {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, lines.join("\n")).unwrap();
        path
    }

    fn usage_line(provider: &str, model: &str, timestamp: &str, total: u64) -> String {
        serde_json::json!({
            "type": "message",
            "timestamp": timestamp,
            "message": {
                "provider": provider,
                "model": model,
                "usage": {"totalTokens": total}
            }
        })
        .to_string()
    }

    /// 解析必须只认 message 行的 usage；未知平台、零值与非 message 行都不计。
    #[test]
    fn parse_file_filters_provider_and_zero_totals() {
        let dir = std::env::temp_dir().join(format!("cq-usage-parse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = write_session(
            &dir,
            "a.jsonl",
            &[
                usage_line("zhipu-coding-plan", "glm-5.3", "2026-10-01T00:00:00Z", 100),
                usage_line("no-such-provider", "x", "2026-10-01T00:00:00Z", 500),
                usage_line("zhipu-coding-plan", "glm-5.3", "2026-10-01T01:00:00Z", 0),
                serde_json::json!({
                    "type": "message",
                    "timestamp": "2026-10-01T02:00:00Z",
                    "message": {
                        "provider": "zhipu-coding-plan",
                        "model": "glm-5.3",
                        "usage": {"input": 30, "output": 10, "reasoningTokens": 5,
                                  "cacheRead": 4, "cacheWrite": 1}
                    }
                })
                .to_string(),
                serde_json::json!({"type": "user", "message": {"provider": "zhipu-coding-plan"}})
                    .to_string(),
                "not json at all".to_string(),
            ],
        );
        let events = parse_file(&path);
        assert_eq!(events.len(), 2, "未知平台、零值与非 message 行都不计");
        assert_eq!(events[0].total_tokens, 100);
        // totalTokens 缺失时按五个分项求和（30+10+5+4+1）。
        assert_eq!(events[1].total_tokens, 50);
        assert_eq!(
            events[0].timestamp,
            chrono::DateTime::parse_from_rfc3339("2026-10-01T00:00:00Z")
                .unwrap()
                .timestamp()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 时间桶按事件时间归入 1d/7d/30d/累计；模型明细按用量降序。
    #[test]
    fn aggregate_buckets_by_event_time_with_model_details() {
        // 固定在北京时间 2026-10-21 12:00:00（04:00:00Z），避免跨零点导致断言受执行时刻影响。
        let now = parse_timestamp("2026-10-21T12:00:00+08:00").unwrap();
        let event = |hours_ago: i64, model: &str, total: u64| UsageEvent {
            provider: ProviderId::Codex,
            timestamp: now - hours_ago * 3600,
            model: model.to_string(),
            total_tokens: total,
        };
        let rows = aggregate_at(
            vec![
                event(1, "gpt-6-astra", 1_000),
                event(72, "gpt-6-astra", 10_000),
                event(24 * 10, "gpt-5.6-luna", 100_000),
                event(24 * 40, "gpt-5.6-luna", 1_000_000),
                event(2, "gpt-6-astra", 50),
            ],
            now,
        );
        let totals: Vec<(String, u64)> = rows
            .iter()
            .map(|row| (row.id.clone(), row.total_tokens))
            .collect();
        assert_eq!(
            totals,
            vec![
                ("1d".into(), 1_050),
                ("7d".into(), 11_050),
                ("30d".into(), 111_050),
                ("all".into(), 1_111_050),
            ]
        );
        // 7 天桶只含 72 小时内的事件，luna 要到 30 天桶才出现。
        let weekly = &rows[1];
        assert_eq!(weekly.models.len(), 1);
        assert_eq!(weekly.models[0].name, "gpt-6-astra");
        assert_eq!(weekly.models[0].total_tokens, 11_050);
        let monthly = &rows[2];
        assert_eq!(monthly.models[0].name, "gpt-5.6-luna");
        assert_eq!(monthly.models[0].total_tokens, 100_000);
        assert!(rows.iter().all(|row| row.source == "local"));
    }

    /// 1 天用量按北京时间每日 00:00:00 清零，而非滚动 24 小时。
    #[test]
    fn daily_bucket_resets_at_beijing_midnight() {
        // 当前为北京时间 2026-10-21 00:05:00（距昨夜 23:59:59 仅过 5 分钟）。
        let now = parse_timestamp("2026-10-21T00:05:00+08:00").unwrap();
        let event = |ts: &str, total: u64| UsageEvent {
            provider: ProviderId::Codex,
            timestamp: parse_timestamp(ts).unwrap(),
            model: "gpt-5.4".into(),
            total_tokens: total,
        };
        let before_midnight_only =
            aggregate_at(vec![event("2026-10-20T23:59:59+08:00", 8_000)], now);
        assert!(
            before_midnight_only.iter().all(|row| row.id != "1d"),
            "昨夜 23:59:59 的用量在 00:00 后必须从 1d 清零"
        );
        assert_eq!(before_midnight_only[0].id, "7d");
        assert_eq!(before_midnight_only[0].total_tokens, 8_000);

        let across_midnight = aggregate_at(
            vec![
                event("2026-10-20T23:59:59+08:00", 8_000),
                event("2026-10-21T00:00:00+08:00", 300),
            ],
            now,
        );
        assert_eq!(across_midnight[0].id, "1d");
        assert_eq!(across_midnight[0].total_tokens, 300);
        assert_eq!(across_midnight[1].id, "7d");
        assert_eq!(across_midnight[1].total_tokens, 8_300);
    }

    #[test]
    fn test_is_gemini_model() {
        assert!(is_gemini_model("gemini-3.8-flash"));
        assert!(is_gemini_model("Gemini-2.5-Pro"));
        assert!(is_gemini_model("gemini-1.5-flash"));
        assert!(!is_gemini_model("claude-opus-4-6"));
        assert!(!is_gemini_model("claude-3-7-sonnet"));
        assert!(!is_gemini_model("gpt-4o"));
    }

    #[test]
    fn parse_file_supports_claude_code_native_assistant_jsonl_and_dedupes_message_id() {
        let dir = std::env::temp_dir().join(format!("cq-claude-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = write_session(
            &dir,
            "claude.jsonl",
            &[
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": "2026-10-23T01:00:00Z",
                    "message": {
                        "id": "msg_01stream",
                        "role": "assistant",
                        "model": "claude-sonnet-4-5-20250929",
                        "usage": {
                            "input_tokens": 100,
                            "cache_creation_input_tokens": 200,
                            "cache_read_input_tokens": 300,
                            "output_tokens": 10
                        }
                    }
                })
                .to_string(),
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": "2026-10-23T01:00:02Z",
                    "message": {
                        "id": "msg_01stream",
                        "role": "assistant",
                        "model": "claude-sonnet-4-5-20250929",
                        "usage": {
                            "input_tokens": 100,
                            "cache_creation_input_tokens": 200,
                            "cache_read_input_tokens": 300,
                            "output_tokens": 50
                        }
                    }
                })
                .to_string(),
            ],
        );
        let events = parse_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(events.len(), 1, "同一 message.id 的流式分片只保留最终一条");
        assert_eq!(events[0].provider, ProviderId::Claude);
        assert_eq!(events[0].model, "claude-sonnet-4-5-20250929");
        assert_eq!(events[0].total_tokens, 650);
    }

    #[test]
    fn parse_file_maps_claude_code_glm_jsonl_and_dedupes_message_id() {
        let dir = std::env::temp_dir().join(format!("cq-claude-glm-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = write_session(
            &dir,
            "claude-glm.jsonl",
            &[
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": "2026-11-24T01:20:39.592Z",
                    "message": {
                        "id": "msg_20261124092007319d859af9fa4ae3",
                        "role": "assistant",
                        "model": "glm-5.4",
                        "usage": {
                            "input_tokens": 4855,
                            "cache_creation_input_tokens": 0,
                            "cache_read_input_tokens": 256512,
                            "output_tokens": 1000
                        }
                    }
                })
                .to_string(),
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": "2026-11-24T01:20:45.172Z",
                    "message": {
                        "id": "msg_20261124092007319d859af9fa4ae3",
                        "role": "assistant",
                        "model": "glm-5.4",
                        "usage": {
                            "input_tokens": 4855,
                            "cache_creation_input_tokens": 0,
                            "cache_read_input_tokens": 256512,
                            "output_tokens": 2402
                        }
                    }
                })
                .to_string(),
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": "2026-11-24T01:21:05.317Z",
                    "message": {
                        "id": "msg_202611240920470175eef49e284ae7",
                        "role": "assistant",
                        "model": "glm-5.4[1m]",
                        "usage": {
                            "input_tokens": 3354,
                            "cache_creation_input_tokens": 0,
                            "cache_read_input_tokens": 261312,
                            "output_tokens": 1139
                        }
                    }
                })
                .to_string(),
            ],
        );
        let events = parse_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            events.len(),
            2,
            "同 message.id 流式分片应去重，不同消息保留"
        );
        assert_eq!(events[0].provider, ProviderId::Glm);
        assert_eq!(events[0].model, "glm-5.4");
        assert_eq!(events[0].total_tokens, 4855 + 256512 + 2402);
        assert_eq!(events[1].provider, ProviderId::Glm);
        assert_eq!(events[1].model, "glm-5.4[1m]");
        assert_eq!(events[1].total_tokens, 3354 + 261312 + 1139);
    }
}
