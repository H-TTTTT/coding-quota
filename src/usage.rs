//! 本机 OMP、Pi、原生 Codex、Claude Code 与 Antigravity 桌面客户端的 token 用量。
//!
//! 按模型调用聚合成当日（北京时间 0 点清零）/ 近 7 天 / 30 天与本机累计。
//! 「本机累计」只是当前设备仍保留的日志合计，不等于服务端账号累计。
//! JSONL 按 (mtime, size) 缓存，Antigravity SQLite 同时观察 WAL；扫描结果保留 120 秒。
//! Antigravity 仅只读本机记录，不调用模型、额度接口或认证接口。

use crate::credentials;
use crate::model::{ProviderId, UsageModel, UsageRow};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

mod agy;
mod codex;
mod pi;

/// 聚合结果的保鲜间隔：与挂件刷新节奏一致，避免每轮都重扫目录。
const REFRESH_INTERVAL: Duration = Duration::from_secs(120);
/// 会话目录扫描的最大深度。正常布局只有两三层，这是给异常链接结构的兜底。
const MAX_SCAN_DEPTH: usize = 12;

#[derive(Debug, Clone)]
struct UsageEvent {
    provider: ProviderId,
    timestamp: i64,
    model: String,
    total_tokens: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Session,
    Pi,
    Codex,
    Antigravity,
}

/// 文件级缓存键：任一维度变化才重新解析。
#[derive(Clone, PartialEq)]
struct FileKey {
    source: Source,
    mtime: SystemTime,
    size: u64,
    /// SQLite 的新调用可能仍在 WAL，主数据库的 mtime/size 此时不会变化。
    wal: Option<(SystemTime, u64)>,
}

/// OMP 导入及 Pi 分支都会保留原始条目 ID 和消息时间；provider/model 可能被改名。
#[derive(Debug, PartialEq, Eq, Hash)]
struct SessionEntryKey {
    id: Box<str>,
    timestamp_ms: i64,
}

impl SessionEntryKey {
    fn new(id: Option<&str>, timestamp_ms: i64) -> Option<Self> {
        Some(Self {
            id: id.filter(|id| !id.is_empty())?.into(),
            timestamp_ms,
        })
    }
}

#[derive(Default)]
struct SessionUsage {
    events: Vec<UsageEvent>,
    omp_entries: Vec<SessionEntryKey>,
    codex_response_ids: Vec<Box<str>>,
}

enum FileUsage {
    Session(SessionUsage),
    Pi(Vec<pi::Record>),
    Codex(Vec<codex::Record>),
    Antigravity(Vec<UsageEvent>),
}

impl FileUsage {
    fn base_events(&self) -> &[UsageEvent] {
        match self {
            Self::Session(session) => &session.events,
            // Pi 和原生 Codex 先跨文件去重，再作为增量加入。
            Self::Pi(_) | Self::Codex(_) => &[],
            Self::Antigravity(events) => events,
        }
    }
}

#[derive(Default)]
struct Store {
    files: HashMap<PathBuf, (FileKey, FileUsage)>,
    supplemental_events: Vec<UsageEvent>,
    scanned_at: Option<Instant>,
}

impl Store {
    fn events_for(&self, provider: ProviderId) -> Vec<UsageEvent> {
        self.files
            .values()
            .flat_map(|(_, usage)| usage.base_events())
            .chain(&self.supplemental_events)
            .filter(|event| event.provider == provider)
            .cloned()
            .collect()
    }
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
        .map(|store| store.events_for(provider))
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
                totals[index] = totals[index].saturating_add(event.total_tokens);
                let model_total = models[index].entry(event.model.clone()).or_default();
                *model_total = model_total.saturating_add(event.total_tokens);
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
    let pi_root = credentials::pi_sessions_root();
    let codex_home = credentials::codex_home();
    let agy_root = credentials::antigravity_conversations_root();
    scan_roots(
        &mut store,
        &roots,
        pi_root.as_deref(),
        codex_home.as_deref(),
        agy_root.as_deref(),
    );
    store.scanned_at = Some(Instant::now());
    *guard = Some(store);
}

/// 按来源解析增量文件；缓存复用的是每个文件的原始统计，不会每轮累加。
fn scan_roots(
    store: &mut Store,
    roots: &[PathBuf],
    pi_root: Option<&Path>,
    codex_home: Option<&Path>,
    agy_root: Option<&Path>,
) {
    let mut current = HashMap::new();
    for root in roots {
        collect_jsonl(root, Source::Session, &mut current);
    }
    if let Some(root) = pi_root {
        collect_jsonl(root, Source::Pi, &mut current);
    }
    if let Some(home) = codex_home {
        for dir in ["sessions", "archived_sessions"] {
            collect_jsonl(&home.join(dir), Source::Codex, &mut current);
        }
    }
    if let Some(root) = agy_root {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "db") && path.is_file() {
                    current.insert(path, Source::Antigravity);
                }
            }
        }
    }
    let mut next = HashMap::new();
    for (path, source) in current {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let wal = (source == Source::Antigravity)
            .then(|| {
                let mut wal = path.as_os_str().to_os_string();
                wal.push("-wal");
                let meta = std::fs::metadata(wal).ok()?;
                Some((meta.modified().ok()?, meta.len()))
            })
            .flatten();
        let key = FileKey {
            source,
            mtime: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            size: meta.len(),
            wal,
        };
        let previous = store
            .files
            .remove(&path)
            .filter(|(old, _)| old.source == source);
        if previous.as_ref().is_some_and(|(old, _)| *old == key) {
            next.insert(path, previous.unwrap());
            continue;
        }
        let usage = match source {
            Source::Session => parse_file(&path).map(FileUsage::Session),
            Source::Pi => pi::read_file(&path).ok().map(FileUsage::Pi),
            Source::Codex => codex::read_file(&path).ok().map(FileUsage::Codex),
            Source::Antigravity => agy::read_database(&path).map(FileUsage::Antigravity),
        };
        if let Some(usage) = usage {
            next.insert(path, (key, usage));
        } else if let Some(previous) = previous {
            // 数据库锁定或文件暂不可读：保留上次有效统计，下轮仍重试。
            next.insert(path, previous);
        }
    }
    let pi = pi::dedup_records(&next);
    let native = codex::dedup_events(&next, &pi);
    store.supplemental_events = pi
        .into_iter()
        .map(|r| r.event.clone())
        .chain(native)
        .collect();
    store.files = next;
}

fn collect_jsonl(dir: &Path, source: Source, out: &mut HashMap<PathBuf, Source>) {
    collect_jsonl_into(dir, source, out, &mut HashSet::new(), 0);
}

/// 会话目录里的 junction / 符号链接可能指回祖先目录：跟着走会成环，一路递归到栈溢出，
/// 把挂件线程带崩。按真实路径去重（同一个目录只进一次），深度上限作为第二层兜底。
fn collect_jsonl_into(
    dir: &Path,
    source: Source,
    out: &mut HashMap<PathBuf, Source>,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) {
    if depth >= MAX_SCAN_DEPTH {
        return;
    }
    // canonicalize 解开符号链接并给出唯一路径；成环时第二次进入会被这里拦下。
    // 解析失败就退回原路径，同一路径仍然只进一次。
    let real = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(real) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let kind = if matches!(source, Source::Pi | Source::Codex) {
            // Pi / Codex 只扫描会话目录中的常规文件，不跟随子目录链接。
            entry.file_type()
        } else {
            std::fs::metadata(&path).map(|meta| meta.file_type())
        };
        let Ok(kind) = kind else {
            continue;
        };
        if kind.is_dir() {
            collect_jsonl_into(&path, source, out, visited, depth + 1);
        } else if kind.is_file()
            && path.extension().is_some_and(|ext| ext == "jsonl")
            && (source != Source::Codex
                || entry.file_name().to_string_lossy().starts_with("rollout-"))
        {
            out.entry(path).or_insert(source);
        }
    }
}

fn parse_file(path: &Path) -> Option<SessionUsage> {
    let file = std::fs::File::open(path).ok()?;
    let mut parsed = SessionUsage::default();
    let mut claude_msg_index: HashMap<String, usize> = HashMap::new();
    for line in BufReader::new(file).lines() {
        let line = match line {
            Ok(line) => line,
            Err(err) if err.kind() == io::ErrorKind::InvalidData => continue,
            Err(_) => return None,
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
                .fold(0, u64::saturating_add)
            });
        if total == 0 {
            continue;
        }
        if row.get("type").and_then(Value::as_str) == Some("message")
            && message.get("role").and_then(Value::as_str) == Some("assistant")
        {
            if let Some(key) = session_time_ms(
                message.get("timestamp").and_then(Value::as_i64),
                row.get("timestamp").and_then(Value::as_str),
            )
            .and_then(|time| SessionEntryKey::new(row.get("id").and_then(Value::as_str), time))
            {
                parsed.omp_entries.push(key);
            }
        }
        let Some(provider) = message
            .get("provider")
            .and_then(Value::as_str)
            .and_then(provider_id)
            .or(inferred_claude_code_provider)
        else {
            continue;
        };
        if provider == ProviderId::Codex {
            if let Some(id) = message
                .get("responseId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                parsed.codex_response_ids.push(id.into());
            }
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
                    parsed.events[idx] = event;
                    continue;
                }
                claude_msg_index.insert(msg_id.to_string(), parsed.events.len());
            }
        }
        parsed.events.push(event);
    }
    Some(parsed)
}

fn session_time_ms(message_ms: Option<i64>, entry_iso: Option<&str>) -> Option<i64> {
    message_ms
        .filter(|&time| time > 0 && chrono::DateTime::from_timestamp_millis(time).is_some())
        .or_else(|| {
            chrono::DateTime::parse_from_rfc3339(entry_iso?)
                .ok()
                .map(|time| time.timestamp_millis())
                .filter(|&time| time > 0)
        })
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
        let events = parse_file(&path).unwrap().events;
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

    #[test]
    fn merges_pi_without_recounting_omp_imports_or_forks_across_refreshes() {
        let dir = std::env::temp_dir().join(format!("cq-pi-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let omp = dir.join("omp");
        let pi = dir.join("pi");
        let midnight = parse_timestamp("2026-12-02T00:00:00+08:00").unwrap();
        let row = |id: &str, provider: &str, model: &str, time_ms: i64, total: u64| {
            serde_json::json!({
                "type": "message", "id": id, "timestamp": "2026-12-02T00:00:05+08:00",
                "message": {
                    "role": "assistant", "provider": provider, "model": model,
                    "timestamp": time_ms, "usage": {"totalTokens": total}
                }
            })
            .to_string()
        };
        let prev = midnight * 1000 - 1;
        let now = midnight * 1000 + 2;
        write_session(
            &omp,
            "history.jsonl",
            &[
                row("old", "google-antigravity", "gemini-4-carbon", prev, 900),
                row("other", "openrouter", "some-other-model", prev, 400),
            ],
        );
        let imported = row("old", "openai-codex", "relabelled", prev, 900);
        let imported_other = row("other", "zai-coding-cn", "glm-5.4", prev, 400);
        let unique_yesterday = row("yesterday", "openai-codex", "gpt-test", prev, 120);
        let unique_today = row("today", "openai-codex", "gpt-test", now, 80);
        let pi_session = |id: &str| format!(r#"{{"type":"session","version":3,"id":"{id}"}}"#);
        let original = write_session(
            &pi,
            "parent.jsonl",
            &[
                pi_session("parent"),
                imported.clone(),
                imported_other,
                unique_yesterday,
                unique_today.clone(),
            ],
        );
        write_session(
            &pi,
            "child.jsonl",
            &[
                pi_session("child"),
                imported,
                unique_today,
                // ID 只在会话内唯一，不同毫秒的新调用不能被折叠。
                row("today", "openai-codex", "gpt-test", now + 1, 20),
            ],
        );

        let mut store = Store::default();
        let scan = |store: &mut Store| {
            scan_roots(store, std::slice::from_ref(&omp), Some(&pi), None, None)
        };
        let codex =
            |store: &Store| aggregate_at(store.events_for(ProviderId::Codex), midnight + 60);
        scan(&mut store);
        let first = codex(&store);
        assert_eq!(first[0].total_tokens, 100, "当天不含前一毫秒的调用");
        assert_eq!(first[1].total_tokens, 220, "Pi 分支副本只计一次");
        assert_eq!(first[3].total_tokens, 220);
        assert_eq!(first[3].models[0].name, "gpt-test");
        assert_eq!(
            store.events_for(ProviderId::Antigravity)[0].total_tokens,
            900
        );
        assert!(store.events_for(ProviderId::Glm).is_empty());
        scan(&mut store);
        assert_eq!(codex(&store), first, "重复刷新不得重复增加用量");

        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&original)
            .unwrap();
        writeln!(
            file,
            "\n{}",
            row("next", "openai-codex", "gpt-test", now + 2, 25)
        )
        .unwrap();
        drop(file);
        scan(&mut store);
        assert_eq!(codex(&store)[0].total_tokens, 125);
        assert_eq!(codex(&store)[3].total_tokens, 245);
        std::fs::remove_file(original).unwrap();
        scan(&mut store);
        assert_eq!(codex(&store)[3].total_tokens, 100, "仍保留分支上可读的调用");
        // 指定的 Pi 目录和已知 OMP 目录重叠时也不改变 OMP 归属。
        scan_roots(
            &mut store,
            std::slice::from_ref(&omp),
            Some(&omp),
            None,
            None,
        );
        assert!(store.events_for(ProviderId::Codex).is_empty());
        assert_eq!(
            store.events_for(ProviderId::Antigravity)[0].total_tokens,
            900,
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_history_survives_pi_updates_and_native_copies() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "cq-native-codex-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let omp = dir.join("omp");
        let pi = dir.join("pi");
        let native = dir.join("codex");
        let when = "2026-12-20T01:00:00+08:00";
        let assistant = |id: &str, total: u64| {
            serde_json::json!({
                "type":"message", "id":id, "timestamp":when,
                "message":{"responseId":id, "role":"assistant", "provider":"openai-codex",
                    "model":"gpt-test", "usage":{"totalTokens":total}}
            })
            .to_string()
        };
        let call = |id: &str, total: u64| {
            serde_json::json!({
                "type":"token_usage_record", "timestamp":when,
                "payload":{"response_id":id, "model":"gpt-test", "usage":{"total_tokens":total}}
            })
            .to_string()
        };
        let header = r#"{"type":"session_meta","payload":{"model_provider":"openai"}}"#.to_string();
        write_session(&omp, "old.jsonl", &[assistant("omp", 100)]);
        let pi_log = write_session(
            &pi,
            "new.jsonl",
            &[
                r#"{"type":"session","id":"pi","version":3}"#.to_string(),
                assistant("omp", 100),
                assistant("pi", 20),
            ],
        );
        let active = write_session(
            &native,
            "sessions/2026/12/20/rollout-a.jsonl",
            &[
                header.clone(),
                call("omp", 100),
                call("pi", 20),
                call("native", 30),
            ],
        );
        write_session(
            &native,
            "archived_sessions/rollout-b.jsonl",
            &[header.clone(), call("native", 30), call("branch", 30)],
        );
        write_session(
            &native,
            "sessions/other.jsonl",
            &[header, call("unrelated", 999)],
        );
        let mut store = Store::default();
        let mut refresh = || {
            scan_roots(
                &mut store,
                std::slice::from_ref(&omp),
                Some(&pi),
                Some(&native),
                None,
            );
            store
                .events_for(ProviderId::Codex)
                .iter()
                .map(|event| event.total_tokens)
                .sum::<u64>()
        };
        assert_eq!(refresh(), 180);
        assert_eq!(refresh(), 180);
        let append = |path, line: String| {
            let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            writeln!(f, "\n{line}").unwrap();
        };
        append(&pi_log, assistant("next", 7));
        assert_eq!(refresh(), 187, "Pi 新消息不能覆盖原生历史");
        append(&active, call("next-native", 12));
        assert_eq!(refresh(), 199, "原生新请求不能覆盖 Pi 或 OMP");
        assert_eq!(refresh(), 199);
        std::fs::remove_dir_all(dir).unwrap();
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
        let events = parse_file(&path).unwrap().events;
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
        let events = parse_file(&path).unwrap().events;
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

    /// 异常嵌套的目录必须在深度上限处停下，否则递归会把线程栈撑爆。
    #[test]
    fn collect_jsonl_stops_at_the_depth_limit() {
        let root = std::env::temp_dir().join(format!("cq-usage-depth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let shallow = write_session(&root, "top.jsonl", &[]);
        // 比上限多几层，最深那层放一个 jsonl：应该扫不到
        let mut deep = root.clone();
        for level in 0..=MAX_SCAN_DEPTH {
            deep.push(format!("d{level}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        let buried = write_session(&deep, "deep.jsonl", &[]);

        let mut out = HashMap::new();
        collect_jsonl(&root, Source::Session, &mut out);
        assert!(out.contains_key(&shallow), "浅层文件应该照常扫到");
        assert!(!out.contains_key(&buried), "超过深度上限的文件不该扫到");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 符号链接指回祖先目录时，跟着 `metadata` 走会成环：不去重就会经由链接路径把
    /// 同一个真实目录反复扫一遍，直到撞上深度上限。这里断言成环路径不产生任何条目。
    #[cfg(unix)]
    #[test]
    fn collect_jsonl_does_not_loop_on_a_symlink_cycle() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("cq-usage-cycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let inner = root.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        let real = write_session(&inner, "real.jsonl", &[]);
        // inner/loop -> root：指回祖先
        symlink(&root, inner.join("loop")).unwrap();

        let mut out = HashMap::new();
        collect_jsonl(&root, Source::Session, &mut out);
        assert!(out.contains_key(&real), "真实文件仍要扫到");
        assert!(
            !out.keys()
                .any(|path| path.to_string_lossy().contains("loop")),
            "成环的链接路径不该产生条目，实际扫到：{:?}",
            out.keys().collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
