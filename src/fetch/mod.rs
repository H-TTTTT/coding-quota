use crate::backoff::Backoff;
use crate::credentials::{self, CredentialSet, StoredCred};
use crate::model::{
    CreditBalance, MoneyBalance, ProviderId, ProviderReport, QuotaWindow, Snapshot,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::{DateTime, TimeZone, Utc};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, USER_AGENT};
use serde_json::Value;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

const UA: &str = "coding-quota/0.1";
const TIMEOUT: Duration = Duration::from_secs(20);
/// 连接建立阶段（含 DNS、TCP 与 TLS）的上限，并非每个 IP 的独立超时。
/// 为较慢的解析、握手或调度预留时间；整个请求仍受 TIMEOUT 的总时限约束。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 失败的平台先按 5 分钟退避（与挂件的刷新节奏一致），连续失败翻倍，1 小时封顶。
const BACKOFF_BASE: Duration = Duration::from_secs(300);
const BACKOFF_MAX: Duration = Duration::from_secs(3600);

/// 复用同一个 HTTP client：连接与 TLS 会话能跨轮复用，不必每轮重建连接池、重做握手。
static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

fn http_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
}

fn http_client() -> Result<&'static reqwest::Client, String> {
    CLIENT
        .get_or_init(|| {
            http_client_builder()
                .build()
                .map_err(|err| format!("http client: {err}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// 每个平台各自的失败退避状态：成功即清零，进程重启即重置。
static BACKOFF: OnceLock<Mutex<Backoff>> = OnceLock::new();

fn backoff() -> &'static Mutex<Backoff> {
    BACKOFF.get_or_init(|| Mutex::new(Backoff::new(BACKOFF_BASE, BACKOFF_MAX)))
}

/// 还在退避中的平台：本轮不发请求，只回一条说明（旧额度由缓存回填，界面照常显示）。
fn deferred_report(provider: ProviderId, identity: Option<String>) -> Option<ProviderReport> {
    let (failures, wait) = backoff().lock().ok()?.deferred(provider)?;
    Some(ProviderReport::err(
        provider,
        identity,
        format!("连续 {failures} 次失败（{}后自动重试）", minutes_cn(wait)),
    ))
}

fn minutes_cn(wait: Duration) -> String {
    let minutes = (wait.as_secs_f64() / 60.0).ceil().max(1.0) as u64;
    format!("{minutes} 分钟")
}

/// 取数一轮，每路完成立刻回调：界面不必等最慢的一路（Devin 横幅最长 25s）才有数据。
/// 返回的 Snapshot 仍是本轮全部报表，顺序固定（见 `ProviderId::ALL`），供 CLI / TUI 使用。
pub async fn fetch_all_streaming(
    creds: &CredentialSet,
    only: Option<ProviderId>,
    skip: &[ProviderId],
    mut on_report: impl FnMut(ProviderReport),
) -> Snapshot {
    let client = match http_client() {
        Ok(client) => client,
        Err(err) => {
            let reports: Vec<ProviderReport> = ProviderId::ALL
                .iter()
                .copied()
                .filter(|provider| only.is_none_or(|wanted| wanted == *provider))
                .filter(|provider| !skip.contains(provider))
                .map(|provider| ProviderReport::err(provider, None, err.clone()))
                .collect();
            return Snapshot {
                fetched_at: Utc::now(),
                reports,
            };
        }
    };

    let skip: Arc<[ProviderId]> = Arc::from(skip);
    let mut tasks = tokio::task::JoinSet::new();
    // 遍历 ALL 分发，不在这里另列一份平台清单：新增平台只需加进 ALL，
    // 漏加凭据分支会被 CredentialSet::for_provider 的穷尽 match 挡住编译。
    for &provider in ProviderId::ALL {
        let skip = skip.clone();
        let cred = creds.for_provider(provider);
        tasks.spawn(async move {
            match provider {
                // Antigravity 走官方客户端的本地 Hub，不用 omp 凭据
                ProviderId::Antigravity => antigravity::maybe_fetch(only, &skip).await,
                // Devin 首选 seat-management 接口（日/周都实时）；无凭据或失败时退回
                // CLI 横幅（阻塞调用，由 maybe_devin 挪到 blocking 线程池）。
                ProviderId::Devin => devin::maybe_fetch(client, cred, only, &skip).await,
                _ => maybe_fetch(client, provider, cred, only, &skip).await,
            }
        });
    }

    let mut reports = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Some(report)) => {
                on_report(report.clone());
                reports.push(report);
            }
            Ok(None) => {}
            // 任务 panic：只有这一路本轮没有数据，其他平台照常显示
            Err(_) => {}
        }
    }
    // 并行回来的是完成顺序，卡片位置要按平台固定顺序排，否则每轮跳位置
    reports.sort_by_key(|report| report.provider.ordinal());
    Snapshot {
        fetched_at: Utc::now(),
        reports,
    }
}

pub async fn fetch_all(
    creds: &CredentialSet,
    only: Option<ProviderId>,
    skip: &[ProviderId],
) -> Snapshot {
    let mut snapshot = fetch_all_streaming(creds, only, skip, |_| {}).await;
    // 本机 OMP 用量与远端查询无关，统一在快照出口挂到各卡片上。
    for report in &mut snapshot.reports {
        crate::usage::attach(report);
    }
    snapshot
}

/// 停止本进程按需拉起的自有 Antigravity 后台（不触碰用户正常打开的客户端）。
pub async fn stop_background() {
    crate::antigravity::stop().await;
}

async fn maybe_fetch(
    client: &reqwest::Client,
    provider: ProviderId,
    cred: Option<StoredCred>,
    only: Option<ProviderId>,
    skip: &[ProviderId],
) -> Option<ProviderReport> {
    if only.is_some_and(|wanted| wanted != provider) {
        return None;
    }
    // 用户在挂件里退订（隐藏）的平台：完全不取数
    if skip.contains(&provider) {
        return None;
    }
    let Some(cred) = cred else {
        // 没有凭据：不发请求，也不占着退避状态（重新登录后要能立刻取数）
        if let Ok(mut state) = backoff().lock() {
            state.succeed(provider);
        }
        return Some(ProviderReport::missing(provider));
    };
    // 正版 Claude Code 凭据由 WSL 内的 `claude` 自行续期：本地已过期时直接返回简短提示，
    // 既不向 Anthropic 发送明知 401 的请求，也不写入指数退避（用户在 WSL 刷新后下一轮即可恢复）。
    if provider == ProviderId::Claude
        && cred.kind.as_deref() == Some("claude_code_oauth")
        && cred
            .expires_ms
            .is_some_and(|exp| exp <= chrono::Utc::now().timestamp_millis())
    {
        return Some(ProviderReport::err(
            ProviderId::Claude,
            cred.identity,
            "HTTP 401 登录令牌已过期",
        ));
    }
    // 连续失败、还在退避中的平台：本轮只回一条说明，旧额度由缓存回填
    if let Some(report) = deferred_report(provider, cred.identity.clone()) {
        return Some(report);
    }
    let report = match provider {
        ProviderId::Codex => codex::fetch(client, cred).await,
        ProviderId::Claude => claude::fetch(client, cred).await,
        ProviderId::Grok => grok::fetch(client, cred).await,
        ProviderId::Glm => glm::fetch(client, cred).await,
        ProviderId::Kimi => kimi::fetch(client, cred).await,
        ProviderId::Cursor => cursor::fetch(client, cred).await,
        // Antigravity 由自己的客户端本地接口取数，不进入 OMP 凭据分支。
        ProviderId::Antigravity => return None,
        ProviderId::Deepseek => deepseek::fetch(client, cred).await,
        ProviderId::Minimax => minimax::fetch(client, cred).await,
        // Devin 走 CLI 横幅，不使用 CredentialSet 里的凭据
        ProviderId::Devin => devin::fetch_devin(),
    };
    // 成功清零、失败退避：下一轮不再按原节奏硬撞（Claude 的端点与 Claude Code 共享限流）。
    // 但 Claude Code 本地令牌过期并未发起网络请求，不计入指数退避，以便 WSL 刷新后下一轮立即恢复。
    let local_claude_expired = provider == ProviderId::Claude
        && report
            .error
            .as_deref()
            .is_some_and(|err| err.contains("登录令牌已过期"));
    if let Ok(mut state) = backoff().lock() {
        if report.error.is_none() || local_claude_expired {
            state.succeed(provider);
        } else {
            state.fail(provider);
        }
    }
    Some(report)
}

type FetchFuture<'a> = std::pin::Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

/// Resolves a token, runs the request, and on HTTP 401 force-refreshes the
/// token through omp and retries once.
async fn fetch_with_refresh<F>(
    client: &reqwest::Client,
    cred: &StoredCred,
    omp_provider: &str,
    request: F,
) -> Result<(String, Value), String>
where
    F: for<'a> Fn(&'a reqwest::Client, &'a str) -> FetchFuture<'a>,
{
    let Some(token) = resolve_secret(cred, omp_provider) else {
        return Err(format!("missing token ({omp_provider})"));
    };
    match request(client, &token).await {
        Ok(body) => Ok((token, body)),
        Err(err)
            if err.starts_with("HTTP 401") && cred.kind.as_deref() != Some("claude_code_oauth") =>
        {
            let Some(fresh) = omp_secret(cred, omp_provider, true) else {
                return Err(err);
            };
            if fresh == token {
                return Err(err);
            }
            let body = request(client, &fresh).await?;
            Ok((fresh, body))
        }
        Err(err) => Err(err),
    }
}

fn resolve_secret(cred: &StoredCred, omp_provider: &str) -> Option<String> {
    // Try the stored token first. Refreshing preemptively from a stale
    // expires_ms value launches omp on every polling cycle; a real 401 is
    // the authoritative signal and fetch_with_refresh retries it once.
    cred.access
        .clone()
        .or_else(|| omp_secret(cred, omp_provider, false))
}

fn omp_secret(cred: &StoredCred, provider: &str, force: bool) -> Option<String> {
    // 仅在确实需要 OMP 取令牌时解析代理，不在普通刷新轮次启动 WSL。
    #[cfg(windows)]
    if provider == "openai-codex" {
        if let Some(port) = codex::proxy::omp_proxy_port() {
            return credentials::codex_secret_via_proxy(cred.oauth_account, force, port);
        }
    }
    credentials::secret_from_omp(provider, cred.oauth_account, force)
}

mod antigravity;
mod claude;
mod codex;
mod cursor;
mod deepseek;
mod devin;
mod glm;
mod grok;
mod kimi;
mod minimax;

async fn get_json(
    client: &reqwest::Client,
    url: &str,
    headers: HeaderMap,
) -> Result<Value, String> {
    let response = client
        .get(url)
        .headers(headers)
        .send()
        .await
        .map_err(|err| brief(&err))?;
    let status = response.status();
    let text = response.text().await.map_err(|err| brief(&err))?;
    if !status.is_success() {
        return Err(http_error(status, &text));
    }
    serde_json::from_str(&text).map_err(|_| "invalid JSON".to_string())
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    mut headers: HeaderMap,
) -> Result<Value, String> {
    headers.insert("Content-Type", HeaderValue::from_static("application/json"));
    let response = client
        .post(url)
        .headers(headers)
        .body("{}")
        .send()
        .await
        .map_err(|err| brief(&err))?;
    let status = response.status();
    let text = response.text().await.map_err(|err| brief(&err))?;
    if !status.is_success() {
        return Err(http_error(status, &text));
    }
    serde_json::from_str(&text).map_err(|_| "invalid JSON".to_string())
}

fn raw_auth(key: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(UA));
    if let Ok(value) = HeaderValue::from_str(key) {
        headers.insert(AUTHORIZATION, value);
    }
    headers.insert("Content-Type", HeaderValue::from_static("application/json"));
    headers
}

fn bearer(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(UA));
    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) {
        headers.insert(AUTHORIZATION, value);
    }
    headers.insert("Accept", HeaderValue::from_static("application/json"));
    headers
}

fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn millis_to_dt(ms: Option<f64>) -> Option<DateTime<Utc>> {
    let ms = ms?;
    if !ms.is_finite() || ms <= 0.0 {
        return None;
    }
    Utc.timestamp_millis_opt(ms as i64).single()
}

fn unix_to_dt(seconds: Option<f64>) -> Option<DateTime<Utc>> {
    let seconds = seconds?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Utc.timestamp_opt(seconds as i64, 0).single()
}

fn seconds_from_now(seconds: Option<f64>) -> Option<DateTime<Utc>> {
    let seconds = seconds?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Some(Utc::now() + chrono::Duration::seconds(seconds as i64))
}

fn parse_iso(value: Option<&Value>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?.as_str()?)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn parse_reset(data: &Value) -> Option<DateTime<Utc>> {
    for key in ["reset_at", "resetAt", "reset_time", "resetTime"] {
        if let Some(Value::String(raw)) = data.get(key) {
            if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
                return Some(dt.with_timezone(&Utc));
            }
        }
        if let Some(dt) =
            unix_to_dt(number(data.get(key))).or_else(|| millis_to_dt(number(data.get(key))))
        {
            return Some(dt);
        }
    }
    for key in ["reset_in", "resetIn", "ttl"] {
        if let Some(dt) = seconds_from_now(number(data.get(key))) {
            return Some(dt);
        }
    }
    None
}

/// 网络层错误压成一句短话：挂件一行放不下带完整 URL 的 reqwest 报错。
fn brief(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        "请求超时".to_string()
    } else if err.is_connect() {
        "连接失败".to_string()
    } else {
        // 其余错误去掉 Display 末尾附带的 " for url (...)"，正文照旧（已脱敏）
        let text = err.to_string();
        match text.find(" for url ") {
            Some(idx) => sanitize(&text[..idx]),
            None => sanitize(&text),
        }
    }
}

/// HTTP 错误压成一行简短中文（保留 `HTTP <code>` 前缀供 401 刷新等内部判断）。
/// 各家响应体往往是一大段 JSON 或 HTML，原样塞进挂件既把窗口横向撑宽又突兀刺眼。
fn http_error(status: reqwest::StatusCode, _text: &str) -> String {
    use reqwest::StatusCode;
    match status {
        StatusCode::UNAUTHORIZED => "HTTP 401 登录令牌已过期".to_string(),
        StatusCode::FORBIDDEN => "HTTP 403 访问被拒绝".to_string(),
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => {
            format!("HTTP {} 请求超时", status.as_u16())
        }
        StatusCode::TOO_MANY_REQUESTS => "HTTP 429 请求过于频繁，稍后自动重试".to_string(),
        s if s.is_server_error() => format!("HTTP {} 服务端暂不可用", s.as_u16()),
        s => format!("HTTP {}", s.as_u16()),
    }
}

fn sanitize(text: &str) -> String {
    let mut out = text.to_string();
    for key in ["Bearer ", "eyJ"] {
        if let Some(idx) = out.find(key) {
            out.replace_range(idx.., "[redacted]");
        }
    }
    out
}
