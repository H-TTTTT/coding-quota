use super::*;

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CLAUDE_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
const CLAUDE_TRACE_URL: &str = "https://api.anthropic.com/cdn-cgi/trace";
const CLAUDE_TRACE_FALLBACK_URL: &str = "https://claude.ai/cdn-cgi/trace";
/// 与 WSL 内正版 `@anthropic-ai/claude-code` 保持一致的客户端标识，避免暴露第三方自研 UA。
const CLAUDE_CLI_UA: &str = "claude-cli/2.1.310 (external, cli)";

/// 套餐名很少变：进程内按账号记住 6 小时，避免每轮刷新都多查一次 profile。
/// usage 接口限流很紧（与 omp / Claude Code 共用同一账号额度，omp 遇到 429 也不重试）。
const CLAUDE_PLAN_TTL: Duration = Duration::from_secs(6 * 3600);
type ClaudePlanMemo = Option<(Option<String>, String, std::time::Instant)>;
static CLAUDE_PLAN: std::sync::Mutex<ClaudePlanMemo> = std::sync::Mutex::new(None);

fn remembered_claude_plan(identity: Option<&str>) -> Option<String> {
    let memo = CLAUDE_PLAN.lock().ok()?;
    let (who, plan, at) = memo.as_ref()?;
    (who.as_deref() == identity && at.elapsed() < CLAUDE_PLAN_TTL).then(|| plan.clone())
}

fn remember_claude_plan(identity: Option<&str>, plan: &str) {
    if let Ok(mut memo) = CLAUDE_PLAN.lock() {
        *memo = Some((
            identity.map(str::to_string),
            plan.to_string(),
            std::time::Instant::now(),
        ));
    }
}

const CLAUDE_DEFAULT_EXPECTED_IP: &str = "192.220.35.115";

fn claude_trace_is_us(trace: &str) -> bool {
    let expected_ip = std::env::var("CLAUDE_EXPECTED_IP")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| CLAUDE_DEFAULT_EXPECTED_IP.to_string());
    let want_ip = format!("ip={expected_ip}");
    let has_us = trace.lines().any(|line| line.trim() == "loc=US");
    let has_ip = trace.lines().any(|line| line.trim() == want_ip);
    has_us && has_ip
}

fn claude_trace_summary(trace: &str) -> String {
    let info: Vec<&str> = trace
        .lines()
        .map(str::trim)
        .filter(|line| {
            line.starts_with("ip=") || line.starts_with("loc=") || line.starts_with("colo=")
        })
        .collect();
    if info.is_empty() {
        "trace empty".into()
    } else {
        info.join(" ")
    }
}

/// 每次查询 Claude 官方额度前先用无凭据请求检验目标域名出口是否为美国节点（`loc=US`）。
/// 若笔记本切换网络或软路由分流失效，立即在本地熔断，绝不携带 OAuth Token 裸连。
async fn verify_claude_us_egress(client: &reqwest::Client) -> Result<(), String> {
    let override_url = std::env::var("CLAUDE_TRACE_URL_OVERRIDE")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let primary = override_url.as_deref().unwrap_or(CLAUDE_TRACE_URL);
    let fetch_trace = |url: String| async move {
        let response = client
            .get(&url)
            .header(USER_AGENT, HeaderValue::from_static(CLAUDE_CLI_UA))
            .send()
            .await
            .map_err(|err| brief(&err))?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }
        response.text().await.map_err(|err| brief(&err))
    };
    let trace = match fetch_trace(primary.to_string()).await {
        Ok(text) if !text.trim().is_empty() => text,
        Err(err) if override_url.is_some() => {
            return Err(format!("blocked: Claude egress trace failed ({err})"));
        }
        _ => fetch_trace(CLAUDE_TRACE_FALLBACK_URL.to_string())
            .await
            .map_err(|err| format!("blocked: Claude egress trace failed ({err})"))?,
    };
    if claude_trace_is_us(&trace) {
        Ok(())
    } else {
        Err(format!(
            "blocked: Claude egress is not dedicated residential US IP ({})",
            claude_trace_summary(&trace)
        ))
    }
}

/// Claude 订阅（Pro / Max）额度：Claude Code `/usage` 用的同一个 OAuth 接口。
/// profile 只用来识别套餐，失败不影响额度显示；若凭据文件已带套餐名则直接省去 profile 请求。
async fn fetch_single_claude(client: &reqwest::Client, cred: StoredCred) -> ProviderReport {
    let identity = cred.identity.clone();
    if cred.kind.as_deref() == Some("claude_code_oauth")
        && cred
            .expires_ms
            .is_some_and(|exp| exp <= chrono::Utc::now().timestamp_millis())
    {
        return ProviderReport::err(ProviderId::Claude, identity, "HTTP 401 登录令牌已过期");
    }
    if let Some(plan) = cred.plan.as_deref() {
        remember_claude_plan(identity.as_deref(), plan);
    }
    let remembered = remembered_claude_plan(identity.as_deref());
    let need_profile = remembered.is_none();
    match fetch_with_refresh(client, &cred, "anthropic", move |client, token| {
        Box::pin(async move {
            let usage = get_json(client, CLAUDE_USAGE_URL, claude_headers(token));
            let (usage, profile) = if need_profile {
                let profile = get_json(client, CLAUDE_PROFILE_URL, claude_headers(token));
                let (usage, profile) = tokio::join!(usage, profile);
                (usage, profile.unwrap_or(Value::Null))
            } else {
                (usage.await, Value::Null)
            };
            Ok(serde_json::json!({ "usage": usage?, "profile": profile }))
        })
    })
    .await
    {
        Ok((_, body)) => {
            let plan = remembered.or_else(|| {
                let plan = claude_plan(&body["profile"])?;
                remember_claude_plan(identity.as_deref(), &plan);
                Some(plan)
            });
            parse_claude(identity, &body["usage"], plan)
        }
        Err(err) => ProviderReport::err(ProviderId::Claude, identity, err),
    }
}

fn short_claude_tag(slot: &str, active: bool, identity: Option<&str>) -> String {
    let name = identity
        .and_then(|email| email.split('@').next())
        .filter(|s| !s.is_empty())
        .unwrap_or("account");
    if active {
        format!("★{slot}·{name}")
    } else {
        format!("{slot}·{name}")
    }
}

fn cached_claude_slot_windows(
    cached_windows: &[QuotaWindow],
    slot: &str,
    tag: &str,
    now: DateTime<Utc>,
) -> Vec<QuotaWindow> {
    let prefix = format!("claude-{slot}-");
    cached_windows
        .iter()
        .filter(|w| w.id.starts_with(&prefix))
        .map(|w| {
            let mut cloned = w.clone();
            let suffix = w
                .label
                .split_once(" · ")
                .map(|(_, rest)| rest)
                .unwrap_or(w.label.as_str());
            cloned.label = format!("{tag} · {suffix}");
            if cloned.reset_at.is_some_and(|reset| reset <= now) {
                cloned.used_fraction = 0.0;
                cloned.reset_at = None;
            }
            cloned
        })
        .collect()
}

pub(super) async fn fetch(client: &reqwest::Client, cred: StoredCred) -> ProviderReport {
    let identity = cred.identity.clone();
    if let Err(err) = verify_claude_us_egress(client).await {
        return ProviderReport::err(ProviderId::Claude, identity, err);
    }
    if cred.kind.as_deref() == Some("claude_code_oauth") {
        let profiles = credentials::load_claude_code_profiles(None);
        if profiles.len() >= 2 {
            let total = profiles.len();
            let has_explicit_active = profiles.iter().any(|p| p.active);
            let cached = crate::cache::Cache::load();
            let cached_report = cached.get(ProviderId::Claude);
            let cached_windows = cached_report
                .map(|r| r.windows.as_slice())
                .unwrap_or_default();
            let now = Utc::now();
            let now_ms = now.timestamp_millis();

            let mut windows = Vec::new();
            let mut active_identity = None;
            let mut first_plan = cached_report.and_then(|r| r.plan.clone());
            let mut active_err = None;
            let mut any_live = false;

            for (idx, p) in profiles.iter().enumerate() {
                let is_active = p.active || (!has_explicit_active && idx == 0);
                if is_active {
                    if let Some(id) = p.cred.identity.as_deref() {
                        active_identity = Some(format!("★{}: {id} (共{total}号)", p.slot));
                    }
                }
                if first_plan.is_none() && p.cred.plan.is_some() {
                    first_plan = p.cred.plan.clone();
                }
                let tag = short_claude_tag(&p.slot, is_active, p.cred.identity.as_deref());
                let slot_cached = cached_claude_slot_windows(cached_windows, &p.slot, &tag, now);

                // 防封原则：常规轮询只对当前激活槽位发起网络请求，不在同一连接/同一秒并发轮询多个账号；
                // 非激活槽位优先直接复用本地缓存额度，仅当尚无缓存且本地令牌未过期时才冷启动查一次。
                let should_query = is_active
                    || (slot_cached.is_empty()
                        && p.cred.expires_ms.map_or(true, |exp| exp > now_ms));
                if !should_query {
                    windows.extend(slot_cached);
                    continue;
                }

                let rep = fetch_single_claude(client, p.cred.clone()).await;
                if rep.plan.is_some() {
                    first_plan = rep.plan.clone();
                }
                if !rep.windows.is_empty() {
                    any_live = true;
                    for mut w in rep.windows {
                        w.id = format!("claude-{}-{}", p.slot, w.id);
                        w.label = format!("{tag} · {}", w.label);
                        windows.push(w);
                    }
                } else {
                    if is_active {
                        active_err = rep.error.map(|err| format!("{tag}: {err}"));
                    }
                    windows.extend(slot_cached);
                }
            }
            let header_identity = active_identity.or_else(|| {
                profiles.first().and_then(|p| {
                    p.cred
                        .identity
                        .as_ref()
                        .map(|id| format!("{id} (共{total}号)"))
                })
            });
            if any_live && active_err.is_none() {
                return ProviderReport::ok(
                    ProviderId::Claude,
                    "Claude",
                    header_identity,
                    first_plan,
                    windows,
                );
            }
            return ProviderReport::err(
                ProviderId::Claude,
                header_identity,
                active_err.unwrap_or_else(|| "HTTP 401 登录令牌已过期".into()),
            );
        }
    }
    fetch_single_claude(client, cred).await
}

/// 旧字段 five_hour / seven_day / seven_day_{opus,sonnet} 与新版 limits 数组
/// （kind = session / weekly_all / weekly_scoped）并存、正在迁移：旧字段优先，
/// 缺失时回落到 limits（与 omp 取法一致）。utilization / percent 都是 0–100 的已用百分比。
fn parse_claude(identity: Option<String>, usage: &Value, plan: Option<String>) -> ProviderReport {
    let limits = usage
        .get("limits")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let limit_of = |kind: &str| {
        limits
            .iter()
            .find(|item| item.get("kind").and_then(Value::as_str) == Some(kind))
    };
    let mut windows = Vec::new();
    for (id, label, legacy, kind) in [
        ("claude-5h", "5h window", "five_hour", "session"),
        ("claude-week", "Weekly", "seven_day", "weekly_all"),
    ] {
        if let Some(window) = claude_window(id, label, usage.get(legacy))
            .or_else(|| claude_window(id, label, limit_of(kind)))
        {
            windows.push(window);
        }
    }
    // 按模型单列的周额度（Max 套餐常见）：旧字段在前，limits 里同名模型不重复列出。
    let scoped = [
        ("Opus", usage.get("seven_day_opus")),
        ("Sonnet", usage.get("seven_day_sonnet")),
    ]
    .into_iter()
    .map(|(name, bucket)| (name.to_string(), bucket))
    .chain(
        limits
            .iter()
            .filter(|item| item.get("kind").and_then(Value::as_str) == Some("weekly_scoped"))
            .filter_map(|item| {
                let name = item.pointer("/scope/model/display_name")?.as_str()?.trim();
                (!name.is_empty()).then(|| (name.to_string(), Some(item)))
            }),
    );
    let mut seen: Vec<String> = Vec::new();
    for (name, bucket) in scoped {
        let key = name.to_ascii_lowercase();
        if seen.contains(&key) {
            continue;
        }
        let id = format!("claude-week-{key}");
        if let Some(window) = claude_window(&id, &format!("Weekly · {name}"), bucket) {
            seen.push(key);
            windows.push(window);
        }
    }
    if windows.is_empty() {
        return ProviderReport::err(ProviderId::Claude, identity, "no quota windows");
    }
    ProviderReport::ok(ProviderId::Claude, "Claude", identity, plan, windows)
}

fn claude_window(id: &str, label: &str, bucket: Option<&Value>) -> Option<QuotaWindow> {
    let bucket = bucket?;
    let used = number(bucket.get("utilization")).or_else(|| number(bucket.get("percent")))?;
    Some(QuotaWindow::from_used_percent(
        id,
        label,
        used,
        parse_iso(bucket.get("resets_at")),
    ))
}

/// 套餐取自 profile：rate_limit_tier 区分 Max 5x / 20x，organization_type 形如
/// claude_pro / claude_max。omp 凭据里的 orgName 是组织名（「xxx's Organization」），不是套餐。
fn claude_plan(profile: &Value) -> Option<String> {
    let org = profile.get("organization");
    let field = |key: &str| org.and_then(|org| org.get(key)).and_then(Value::as_str);
    let tier = field("rate_limit_tier").unwrap_or_default();
    if let Some((_, name)) = [("max_20x", "Max 20x"), ("max_5x", "Max 5x")]
        .into_iter()
        .find(|(marker, _)| tier.contains(marker))
    {
        return Some(name.to_string());
    }
    if let Some(kind) = field("organization_type").and_then(|kind| kind.strip_prefix("claude_")) {
        let mut chars = kind.chars();
        if let Some(first) = chars.next() {
            return Some(
                first
                    .to_uppercase()
                    .chain(chars)
                    .collect::<String>()
                    .replace('_', " "),
            );
        }
    }
    let flag = |key: &str| {
        profile
            .pointer(&format!("/account/{key}"))
            .and_then(Value::as_bool)
    };
    if flag("has_claude_max") == Some(true) {
        Some("Max".into())
    } else if flag("has_claude_pro") == Some(true) {
        Some("Pro".into())
    } else {
        None
    }
}

/// 与 Claude Code / omp 一致带上 OAuth beta 头：目前服务端不强制，防日后收紧。
fn claude_headers(token: &str) -> HeaderMap {
    let mut headers = bearer(token);
    headers.insert(USER_AGENT, HeaderValue::from_static(CLAUDE_CLI_UA));
    headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("oauth-2025-04-20"),
    );
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Anthropic 正把额度从 five_hour / seven_day 迁到 limits 数组：旧字段为 null 时
    /// 必须回落到 limits，否则整张卡片退化成「no quota windows」。
    #[test]
    fn claude_usage_falls_back_to_limits_array() {
        let usage = serde_json::json!({
            "five_hour": null,
            "seven_day": null,
            "seven_day_opus": null,
            "limits": [
                {"kind": "session", "percent": 40, "resets_at": "2026-09-23T06:59:59.752087+00:00"},
                {"kind": "weekly_all", "percent": 10, "resets_at": "2026-09-28T03:59:59+00:00"},
                {"kind": "weekly_scoped", "percent": 70, "resets_at": null,
                 "scope": {"model": {"display_name": "Opus"}}}
            ]
        });
        let profile = serde_json::json!({
            "organization": {
                "organization_type": "claude_max",
                "rate_limit_tier": "default_claude_max_20x"
            }
        });
        let report = parse_claude(None, &usage, claude_plan(&profile));
        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(report.plan.as_deref(), Some("Max 20x"));
        let rows: Vec<(&str, f64)> = report
            .windows
            .iter()
            .map(|window| (window.label.as_str(), window.used_fraction))
            .collect();
        assert_eq!(
            rows,
            [("5h window", 0.4), ("Weekly", 0.1), ("Weekly · Opus", 0.7)]
        );
        assert!(report.windows[0].reset_at.is_some());
    }

    /// 无头 conhost 把模型选择器、按键提示、clipboard 图标文字挤进横幅同一行，
    /// 且与套餐名无空格粘连（两行均取自实际抓到的横幅）；套餐名只能剩套餐词。

    #[test]
    fn claude_egress_guard_requires_loc_us_and_headers_match_official_cli() {
        assert!(claude_trace_is_us(
            "fl=1164f88\nip=192.220.35.115\nloc=US\ncolo=LAX\n"
        ));
        assert!(!claude_trace_is_us("ip=104.224.153.31\nloc=US\ncolo=LAX\n"));
        assert!(!claude_trace_is_us("ip=1.2.3.4\nloc=CN\ncolo=HKG\n"));
        assert!(!claude_trace_is_us("ip=1.2.3.4\nloc=HK\n"));
        assert!(!claude_trace_is_us(""));
        assert_eq!(
            claude_trace_summary("fl=1\nip=192.220.35.115\nloc=CN\ncolo=SJC\n"),
            "ip=192.220.35.115 loc=CN colo=SJC"
        );
        let headers = claude_headers("probe-token");
        assert_eq!(
            headers.get(USER_AGENT).and_then(|v| v.to_str().ok()),
            Some("claude-cli/2.1.310 (external, cli)")
        );
        assert_eq!(
            headers.get("anthropic-beta").and_then(|v| v.to_str().ok()),
            Some("oauth-2025-04-20")
        );
    }

    #[test]
    fn cached_claude_slot_windows_updates_active_tag_and_resets_elapsed_window() {
        let now = Utc.with_ymd_and_hms(2026, 10, 26, 10, 0, 0).unwrap();
        let past = Some(now - chrono::Duration::minutes(5));
        let future = Some(now + chrono::Duration::days(5));
        let cached = vec![
            QuotaWindow::from_used_percent(
                "claude-1-claude-5h",
                "★1·ht9989 · 5h window",
                40.0,
                past,
            ),
            QuotaWindow::from_used_percent(
                "claude-1-claude-week",
                "★1·ht9989 · Weekly",
                12.0,
                future,
            ),
        ];
        let reused = cached_claude_slot_windows(&cached, "1", "1·ht9989", now);
        assert_eq!(reused.len(), 2);
        assert_eq!(reused[0].label, "1·ht9989 · 5h window");
        assert_eq!(
            reused[0].used_fraction, 0.0,
            "已过重置时刻的缓存窗口应归零（剩余 100%）"
        );
        assert_eq!(reused[0].reset_at, None);
        assert_eq!(reused[1].label, "1·ht9989 · Weekly");
        assert!((reused[1].used_fraction - 0.12).abs() < 1e-9);
        assert_eq!(reused[1].reset_at, future);
    }
}
