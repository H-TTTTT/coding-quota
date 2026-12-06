use super::*;

/// MiniMax 国内编程套餐：使用套餐 key 只读查询官方 Token Plan 额度。
pub(super) async fn fetch(client: &reqwest::Client, cred: StoredCred) -> ProviderReport {
    let identity = cred.identity.clone();
    match fetch_with_refresh(client, &cred, "minimax-code-cn", |client, token| {
        Box::pin(get_json(
            client,
            "https://api.minimaxi.com/v1/token_plan/remains",
            bearer(token),
        ))
    })
    .await
    {
        Ok((_, body)) => {
            let mut report = parse_minimax(identity, body);
            if report.error.is_none() {
                // 积分和重置卡不在 remains 里。订阅 Key 调这两项会 401；
                // 只在本机 MiniMax Code 登录态仍有效时补查，失败不掩盖额度窗口。
                attach_minimax_account(client, &mut report).await;
            }
            report
        }
        Err(err) => ProviderReport::err(ProviderId::Minimax, identity, err),
    }
}

fn parse_minimax(identity: Option<String>, body: Value) -> ProviderReport {
    if body
        .pointer("/base_resp/status_code")
        .and_then(Value::as_i64)
        != Some(0)
    {
        return ProviderReport::err(ProviderId::Minimax, identity, "MiniMax quota query failed");
    }
    let Some(remains) = body.get("model_remains").and_then(Value::as_array) else {
        return ProviderReport::err(
            ProviderId::Minimax,
            identity,
            "invalid MiniMax quota payload",
        );
    };
    let mut windows = Vec::with_capacity(remains.len() * 2);
    for item in remains {
        let model = item
            .get("model_name")
            .and_then(Value::as_str)
            .unwrap_or("general");
        for (id, label, percent_field, status_field, end_field) in [
            (
                "minimax-5h",
                "5h window",
                "current_interval_remaining_percent",
                "current_interval_status",
                "end_time",
            ),
            (
                "minimax-week",
                "Weekly",
                "current_weekly_remaining_percent",
                "current_weekly_status",
                "weekly_end_time",
            ),
        ] {
            if item.get(status_field).and_then(Value::as_i64) == Some(3) {
                continue;
            }
            let Some(remaining) = number(item.get(percent_field)).filter(|value| value.is_finite())
            else {
                continue;
            };
            let reset = millis_to_dt(number(item.get(end_field)));
            // 当前接口的 general 是套餐共享额度。计数字段可能为 0，
            // 不能由 0/0 编造次数或覆盖官方剩余百分比。
            let window = if model == "general" {
                QuotaWindow::from_used_percent(id, label, 100.0 - remaining, reset)
            } else {
                QuotaWindow::from_used_percent(
                    &format!("{id}-{model}"),
                    &format!("{model} · {label}"),
                    100.0 - remaining,
                    reset,
                )
            };
            windows.push(window);
        }
    }
    if windows.is_empty() {
        return ProviderReport::err(ProviderId::Minimax, identity, "no MiniMax quota windows");
    }
    ProviderReport::ok(
        ProviderId::Minimax,
        "MiniMax Coding Plan",
        identity,
        None,
        windows,
    )
}

/// MiniMax Code 把访问令牌写在本机 OAuth 文件里。访问令牌过期后，积分和
/// 重置卡接口会 401，因此这里按 MiniMax Code 官方 `oauth2/token` 协议安全续期：
/// 只刷新当前（generation 最大）记录，保留其它记录与字段，原子写回并保存
/// 轮换后的 refresh token；失败时不删除凭据、不伪造额度。
struct McodeSession {
    access_token: String,
    origin: &'static str,
    agent_origin: &'static str,
}

const MCODE_REGIONS: [(&str, &str, &str); 3] = [
    ("cn", "https://www.minimaxi.com", "https://agent.minimax.cn"),
    ("en", "https://www.minimax.io", "https://agent.minimax.io"),
    (
        "global",
        "https://www.minimax.io",
        "https://agent.minimax.io",
    ),
];

async fn load_mcode_session(client: &reqwest::Client) -> Option<McodeSession> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let root = PathBuf::from(home)
        .join(".minimax")
        .join("auth")
        .join("prod");
    let mut best: Option<(i64, McodeSession)> = None;
    for (region, origin, agent_origin) in MCODE_REGIONS {
        let path = root.join(region).join("mcode-public").join("auth.json");
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let Ok(auth) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some((expires_at, access_token)) =
            select_mcode_access_token(&auth, Utc::now().timestamp_millis())
        else {
            continue;
        };
        let replace = best
            .as_ref()
            .map(|(best_exp, _)| expires_at > *best_exp)
            .unwrap_or(true);
        if replace {
            best = Some((
                expires_at,
                McodeSession {
                    access_token,
                    origin,
                    agent_origin,
                },
            ));
        }
    }
    if best.is_some() {
        return best.map(|(_, session)| session);
    }
    // 没有任何未过期访问令牌：按官方协议续期，而不是让积分/重置卡静默消失。
    for (region, origin, agent_origin) in MCODE_REGIONS {
        if let Some(session) =
            refresh_mcode_session(client, &root, region, origin, agent_origin, false).await
        {
            return Some(session);
        }
    }
    None
}

async fn force_refresh_mcode_session(client: &reqwest::Client) -> Option<McodeSession> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let root = PathBuf::from(home)
        .join(".minimax")
        .join("auth")
        .join("prod");
    for (region, origin, agent_origin) in MCODE_REGIONS {
        if let Some(session) =
            refresh_mcode_session(client, &root, region, origin, agent_origin, true).await
        {
            return Some(session);
        }
    }
    None
}

fn select_mcode_access_token(auth: &Value, now_ms: i64) -> Option<(i64, String)> {
    let records = auth.get("records")?.as_object()?;
    // 存在多代记录时只看最新 generation；同一代内再按 expiresAtMs 取最新。
    let current = records
        .values()
        .filter(|record| {
            record.get("tokenType").and_then(Value::as_str) == Some("Bearer")
                && record.get("clientId").and_then(Value::as_str) == Some("mcode-public")
        })
        .max_by_key(|record| {
            (
                record
                    .get("generation")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                record
                    .get("expiresAtMs")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            )
        })?;
    let expires_at = current.get("expiresAtMs").and_then(Value::as_i64)?;
    // 留 15 秒，避免请求发出时刚好过期。
    if expires_at <= now_ms.saturating_add(15_000) {
        return None;
    }
    let token = current
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())?;
    Some((expires_at, token.to_string()))
}

async fn refresh_mcode_session(
    client: &reqwest::Client,
    root: &Path,
    region: &str,
    origin: &'static str,
    agent_origin: &'static str,
    force: bool,
) -> Option<McodeSession> {
    let base = root.join(region).join("mcode-public");
    let auth_path = base.join("auth.json");
    let state_path = base.join("auth-state.json");
    let mut auth = read_json_file(&auth_path)?;
    let state = read_json_file(&state_path).unwrap_or(Value::Null);
    let now = Utc::now().timestamp_millis();

    let records = auth.get_mut("records")?.as_object_mut()?;
    let current_key = records
        .iter()
        .max_by_key(|(_, record)| {
            record
                .get("generation")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        })
        .map(|(key, _)| key.clone())?;
    let record = records.get(&current_key)?.clone();
    let expires_at = record
        .get("expiresAtMs")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if !force && expires_at > now.saturating_add(15_000) {
        return None;
    }
    let refresh_token = record.get("refreshToken")?.as_str()?.to_string();
    if refresh_token.trim().is_empty() {
        return None;
    }
    let old_generation = record
        .get("generation")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let state_generation = state.get("generation").and_then(Value::as_i64).unwrap_or(0);
    let login_epoch = record.get("loginEpoch").cloned();
    let old_scopes = record.get("scopes").cloned();

    let token_endpoint = if region == "cn" {
        "https://account.minimax.cn/oauth2/token"
    } else {
        "https://account.minimax.io/oauth2/token"
    };
    let body = post_form(
        client,
        token_endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("client_id", "mcode-public"),
            ("scope", "agent.default"),
            ("audience", "agent-backend"),
        ],
    )
    .await
    .ok()?;
    if body.get("error").is_some() {
        return None;
    }
    let access_token = body.get("access_token")?.as_str()?.to_string();
    let new_refresh = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or(&refresh_token)
        .to_string();
    let expires_in = body.get("expires_in").and_then(Value::as_f64)?;
    if !expires_in.is_finite() || expires_in <= 0.0 {
        return None;
    }
    let is_bearer = body
        .get("token_type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("bearer"));
    if !is_bearer {
        return None;
    }

    let new_generation = old_generation.max(state_generation) + 1;
    let new_expires_at = now.saturating_add((expires_in * 1000.0) as i64);
    let scopes = match body.get("scope").and_then(Value::as_str) {
        Some(scope) => Value::Array(
            scope
                .split_whitespace()
                .map(|item| Value::String(item.to_string()))
                .collect(),
        ),
        None => old_scopes.unwrap_or_else(|| serde_json::json!(["agent.default"])),
    };

    let mut new_record = record.clone();
    let object = new_record.as_object_mut()?;
    object.insert("schemaVersion".into(), Value::from(1));
    object.insert("accessToken".into(), Value::String(access_token.clone()));
    object.insert("refreshToken".into(), Value::String(new_refresh));
    object.insert("tokenType".into(), Value::String("Bearer".into()));
    object.insert("clientId".into(), Value::String("mcode-public".into()));
    object.insert("scopes".into(), scopes.clone());
    object.insert("audience".into(), Value::String("agent-backend".into()));
    object.insert("expiresAtMs".into(), Value::from(new_expires_at));
    object.insert("generation".into(), Value::from(new_generation));
    if let Some(epoch) = login_epoch {
        object.insert("loginEpoch".into(), epoch);
    }
    if let Some(claims) = decode_jwt_payload(&access_token) {
        if let Some(subject) = claims.get("sub").and_then(Value::as_str) {
            object.insert("subject".into(), Value::String(subject.to_string()));
        }
        if let Some(account_id) = claims.get("account_id").and_then(Value::as_str) {
            object.insert("accountId".into(), Value::String(account_id.to_string()));
        }
    }
    records.insert(current_key, new_record);

    let mut new_state = if state.is_object() {
        state.clone()
    } else {
        serde_json::json!({})
    };
    let state_object = new_state.as_object_mut()?;
    state_object.insert("schemaVersion".into(), Value::from(2));
    state_object.insert("status".into(), Value::String("authenticated".into()));
    state_object.insert("storeKind".into(), Value::String("file".into()));
    state_object.insert("clientId".into(), Value::String("mcode-public".into()));
    state_object.insert("scopes".into(), scopes);
    state_object.insert("audience".into(), Value::String("agent-backend".into()));
    state_object.insert("buildEnv".into(), Value::String("prod".into()));
    state_object.insert("region".into(), Value::String(region.to_string()));
    state_object.insert("generation".into(), Value::from(new_generation));
    state_object.insert("expiresAtMs".into(), Value::from(new_expires_at));

    write_json_atomic(&auth_path, &auth).ok()?;
    write_json_atomic(&state_path, &new_state).ok()?;
    Some(McodeSession {
        access_token,
        origin,
        agent_origin,
    })
}

fn read_json_file(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_json_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
    let tmp = path.with_extension("json.coding-quota-tmp");
    let text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)? + "\n";
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, path)
}

async fn post_form(
    client: &reqwest::Client,
    url: &str,
    fields: &[(&str, &str)],
) -> Result<Value, String> {
    let response = client
        .post(url)
        .form(fields)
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

fn decode_jwt_payload(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let _ = parts.next()?;
    let payload = parts.next()?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn mcode_headers(token: &str, origin: &str) -> HeaderMap {
    let mut headers = bearer(token);
    if let Ok(value) = HeaderValue::from_str(origin) {
        headers.insert("Origin", value);
    }
    if let Ok(value) = HeaderValue::from_str(&format!("{origin}/")) {
        headers.insert("Referer", value);
    }
    headers
}

async fn attach_minimax_account(client: &reqwest::Client, report: &mut ProviderReport) {
    let Some(session) = load_mcode_session(client).await else {
        return;
    };
    if query_minimax_account_once(client, &session, report).await {
        if let Some(refreshed) = force_refresh_mcode_session(client).await {
            let _ = query_minimax_account_once(client, &refreshed, report).await;
        }
    }
}

/// 返回是否遇到服务端拒绝当前访问令牌（HTTP 401 或 status_code == 1004），供上层触发一次强制续期重试。
async fn query_minimax_account_once(
    client: &reqwest::Client,
    session: &McodeSession,
    report: &mut ProviderReport,
) -> bool {
    let mut unauthorized = false;
    if report.credit_balance.is_none() {
        // 用量弹窗的「积分」来自会员信息，不来自 token_plan_credit.remaining_credits。
        let credit_headers = mcode_headers(&session.access_token, session.agent_origin);
        let credit_url = format!(
            "{}/matrix/api/v1/commerce/get_membership_info",
            session.agent_origin
        );
        match post_json(client, &credit_url, credit_headers).await {
            Ok(body) => {
                if body
                    .pointer("/base_resp/status_code")
                    .and_then(Value::as_i64)
                    == Some(1004)
                {
                    unauthorized = true;
                } else {
                    apply_minimax_credits(report, &body);
                }
            }
            Err(err) if err.contains("401") => unauthorized = true,
            Err(_) => {}
        }
    }
    if report.windows.iter().all(|w| w.resets_left.is_none()) && report.resets_left.is_none() {
        let headers = mcode_headers(&session.access_token, session.origin);
        let card_url = format!(
            "{}/backend/account/reset_card/list?page=1&size=100",
            session.origin
        );
        match get_json(client, &card_url, headers).await {
            Ok(body) => {
                if body
                    .pointer("/base_resp/status_code")
                    .and_then(Value::as_i64)
                    == Some(1004)
                {
                    unauthorized = true;
                } else {
                    apply_minimax_reset_cards(report, &body);
                }
            }
            Err(err) if err.contains("401") => unauthorized = true,
            Err(_) => {}
        }
    }
    unauthorized
}

fn apply_minimax_credits(report: &mut ProviderReport, body: &Value) {
    if body
        .pointer("/base_resp/status_code")
        .and_then(Value::as_i64)
        != Some(0)
    {
        return;
    }
    // 与 MiniMax Code 用量弹窗相同：优先 op_credit_summary.total_remaining_amount，
    // 该字段缺失时才用 opcredit_balance。不读 remaining_credits、total_remains_credit
    // 或 tp_remains，那些字段和弹窗上的积分不是同一个数。
    let summary_amount = body.pointer("/op_credit_summary/total_remaining_amount");
    let amount = if summary_amount.is_some_and(|value| !value.is_null()) {
        credit_amount(summary_amount)
    } else {
        credit_amount(body.get("opcredit_balance"))
    };
    let Some(amount) = amount else {
        return;
    };
    report.credit_balance = Some(CreditBalance::Limited(amount));
}

fn credit_amount(value: Option<&Value>) -> Option<f64> {
    let parsed = match value? {
        Value::Number(amount) => amount.as_f64(),
        Value::String(raw) => raw.replace(',', "").trim().parse().ok(),
        _ => None,
    };
    parsed.filter(|amount| amount.is_finite() && *amount >= 0.0)
}

fn apply_minimax_reset_cards(report: &mut ProviderReport, body: &Value) {
    if body
        .pointer("/base_resp/status_code")
        .and_then(Value::as_i64)
        != Some(0)
    {
        return;
    }
    let cards = body.get("cards").and_then(Value::as_array);
    let count = body
        .get("total")
        .and_then(Value::as_i64)
        .or_else(|| cards.map(|cards| cards.len() as i64))
        .filter(|count| *count >= 0);
    let Some(count) = count else {
        return;
    };
    let earliest = cards.and_then(|cards| {
        cards
            .iter()
            .filter_map(|card| millis_to_dt(number(card.get("expire_time"))))
            .min()
    });
    // 签到重置卡清的是周窗口。周窗口不存在时挂到第一张额度条，避免到期日没处显示。
    let index = report
        .windows
        .iter()
        .position(|window| window.id == "minimax-week")
        .or_else(|| report.windows.first().map(|_| 0));
    if let Some(index) = index {
        let window = &mut report.windows[index];
        window.resets_left = Some(count);
        window.resets_expire = earliest;
    } else {
        report.resets_left = Some(count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimax_quota_fixture() -> Value {
        serde_json::json!({
            "base_resp": {"status_code": 0, "status_msg": "success"},
            "model_remains": [{
                "model_name": "general",
                "end_time": 1791924872012_i64,
                "weekly_end_time": 1792511672012_i64,
                "current_interval_status": 1,
                "current_interval_total_count": 0,
                "current_interval_usage_count": 0,
                "current_interval_remaining_percent": 97,
                "current_weekly_status": 1,
                "current_weekly_total_count": 0,
                "current_weekly_usage_count": 0,
                "current_weekly_remaining_percent": 99
            }]
        })
    }

    #[test]
    fn minimax_uses_official_remaining_percent_even_when_counts_are_zero() {
        let report = parse_minimax(None, minimax_quota_fixture());
        assert_eq!(report.windows.len(), 2);
        assert!((report.windows[0].used_fraction - 0.03).abs() < 1e-9);
        assert!((report.windows[1].used_fraction - 0.01).abs() < 1e-9);
        assert_eq!(
            report.windows[0].reset_at,
            Utc.timestamp_millis_opt(1791924872012).single()
        );
        assert_eq!(
            report.windows[1].reset_at,
            Utc.timestamp_millis_opt(1792511672012).single()
        );
        assert!(report
            .windows
            .iter()
            .all(|window| window.used.is_none() && window.limit.is_none()));
    }

    #[test]
    fn minimax_preserves_zero_remaining_and_does_not_invent_inactive_or_unknown_windows() {
        let mut body = minimax_quota_fixture();
        body["model_remains"][0]["current_interval_remaining_percent"] = serde_json::json!(0);
        body["model_remains"][0]["current_weekly_remaining_percent"] = serde_json::json!(100);
        let report = parse_minimax(None, body.clone());
        assert_eq!(report.windows[0].used_fraction, 1.0);
        assert_eq!(report.windows[1].used_fraction, 0.0);

        body["model_remains"][0]["current_interval_status"] = serde_json::json!(3);
        let report = parse_minimax(None, body.clone());
        assert_eq!(report.windows.len(), 1);
        assert_eq!(report.windows[0].id, "minimax-week");

        body["model_remains"][0]["current_weekly_remaining_percent"] = Value::Null;
        let report = parse_minimax(None, body);
        assert!(report.error.is_some());
        assert!(report.windows.is_empty());
    }

    #[test]
    fn minimax_business_failure_is_not_successful_quota_data() {
        let mut body = minimax_quota_fixture();
        body["base_resp"]["status_code"] = serde_json::json!(1004);
        let report = parse_minimax(None, body);
        assert!(report.error.is_some());
        assert!(report.windows.is_empty());
        let report = parse_minimax(
            None,
            serde_json::json!({
                "base_resp": {"status_code": 0},
                "model_remains": [{"current_interval_remaining_percent": "NaN"}]
            }),
        );
        assert!(report.error.is_some());
        assert!(report.windows.is_empty());
    }

    #[test]
    fn minimax_account_shows_known_zero_credits_and_weekly_reset_cards() {
        let mut report = parse_minimax(None, minimax_quota_fixture());
        apply_minimax_credits(
            &mut report,
            &serde_json::json!({
                "op_credit_summary": {
                    "total_remaining_amount": 0,
                    "free_remaining_amount": 0
                },
                "opcredit_balance": 50,
                "remaining_credits": 999,
                "api_key": "sk-test-must-not-leak",
                "base_resp": {"status_code": 0, "status_msg": "success"}
            }),
        );
        apply_minimax_reset_cards(
            &mut report,
            &serde_json::json!({
                "cards": [
                    {"card_id": "1", "expire_time": 1793376000000_i64},
                    {"card_id": "2", "expire_time": 1793116800000_i64},
                    {"card_id": "3", "expire_time": 1793462400000_i64}
                ],
                "total": 3,
                "base_resp": {"status_code": 0, "status_msg": "success"}
            }),
        );
        assert_eq!(report.credit_balance, Some(CreditBalance::Limited(0.0)));
        assert_eq!(report.windows[0].resets_left, None);
        assert_eq!(report.windows[1].id, "minimax-week");
        assert_eq!(report.windows[1].resets_left, Some(3));
        assert_eq!(
            report.windows[1].resets_expire,
            Utc.timestamp_millis_opt(1793116800000).single()
        );
        let encoded = serde_json::to_string(&report).expect("report serializes");
        assert!(
            !encoded.contains("sk-test-must-not-leak"),
            "subscription key echoed by the credit API must not enter the report"
        );
        assert!(report.error.is_none());
        assert!((report.windows[0].used_fraction - 0.03).abs() < 1e-9);
    }

    #[test]
    fn minimax_account_shows_usage_popover_credits_not_credit_pack_remainder() {
        let mut report = parse_minimax(None, minimax_quota_fixture());
        apply_minimax_credits(
            &mut report,
            &serde_json::json!({
                "op_credit_summary": {"total_remaining_amount": "1,200"},
                "opcredit_balance": 0,
                "total_remains_credit": 0,
                "remaining_credits": 0,
                "tp_remains": 136791529889.62,
                "base_resp": {"status_code": 0}
            }),
        );
        assert_eq!(report.credit_balance, Some(CreditBalance::Limited(1200.0)));

        let mut report = parse_minimax(None, minimax_quota_fixture());
        apply_minimax_credits(
            &mut report,
            &serde_json::json!({
                "opcredit_balance": 0,
                "remaining_credits": 1200,
                "base_resp": {"status_code": 0}
            }),
        );
        assert_eq!(report.credit_balance, Some(CreditBalance::Limited(0.0)));

        let mut report = parse_minimax(None, minimax_quota_fixture());
        apply_minimax_credits(
            &mut report,
            &serde_json::json!({
                "remaining_credits": 1200,
                "base_resp": {"status_code": 0}
            }),
        );
        assert_eq!(report.credit_balance, None);

        let mut report = parse_minimax(None, minimax_quota_fixture());
        apply_minimax_credits(
            &mut report,
            &serde_json::json!({
                "op_credit_summary": {"total_remaining_amount": "nope"},
                "opcredit_balance": 7,
                "base_resp": {"status_code": 0}
            }),
        );
        assert_eq!(report.credit_balance, None);
    }

    #[test]
    fn minimax_account_lookup_failure_does_not_invent_credits_or_hide_quota() {
        let mut report = parse_minimax(None, minimax_quota_fixture());
        apply_minimax_credits(
            &mut report,
            &serde_json::json!({"base_resp": {"status_code": 1004, "status_msg": "not login"}}),
        );
        apply_minimax_reset_cards(
            &mut report,
            &serde_json::json!({"base_resp": {"status_code": 1004, "status_msg": "not login"}}),
        );
        assert_eq!(report.credit_balance, None);
        assert!(report
            .windows
            .iter()
            .all(|window| window.resets_left.is_none()));
        assert!(report.error.is_none());
        assert_eq!(report.windows.len(), 2);

        let mut weekly_off = minimax_quota_fixture();
        weekly_off["model_remains"][0]["current_weekly_status"] = serde_json::json!(3);
        let mut report = parse_minimax(None, weekly_off);
        apply_minimax_reset_cards(
            &mut report,
            &serde_json::json!({
                "cards": [{"expire_time": 1793116800000_i64}],
                "total": 0,
                "base_resp": {"status_code": 0}
            }),
        );
        assert_eq!(report.windows.len(), 1);
        assert_eq!(report.windows[0].id, "minimax-5h");
        assert_eq!(report.windows[0].resets_left, Some(0));
        assert_eq!(
            report.windows[0].resets_expire,
            Utc.timestamp_millis_opt(1793116800000).single()
        );
    }

    #[test]
    fn mcode_access_token_ignores_expired_and_non_bearer_records() {
        let auth = serde_json::json!({
            "records": {
                "stale": {
                    "tokenType": "Bearer",
                    "clientId": "mcode-public",
                    "expiresAtMs": 20_000,
                    "accessToken": "stale-token"
                },
                "other": {
                    "tokenType": "Bearer",
                    "clientId": "other",
                    "expiresAtMs": 90_000,
                    "accessToken": "wrong-client"
                },
                "fresh": {
                    "tokenType": "Bearer",
                    "clientId": "mcode-public",
                    "expiresAtMs": 80_000,
                    "accessToken": " fresh-token "
                }
            }
        });
        assert!(
            select_mcode_access_token(&auth, 70_000).is_none(),
            "a token inside the 15s skew, and every other record, must be ignored"
        );
        assert_eq!(
            select_mcode_access_token(&auth, 1_000).map(|(_, token)| token),
            Some("fresh-token".to_string())
        );

        let multi_gen = serde_json::json!({
            "records": {
                "old": {
                    "tokenType": "Bearer",
                    "clientId": "mcode-public",
                    "generation": 5,
                    "expiresAtMs": 90_000,
                    "accessToken": "old-gen-token"
                },
                "current_expired": {
                    "tokenType": "Bearer",
                    "clientId": "mcode-public",
                    "generation": 30,
                    "expiresAtMs": 10_000,
                    "accessToken": "current-gen-token"
                }
            }
        });
        assert!(
        select_mcode_access_token(&multi_gen, 20_000).is_none(),
        "expired current generation must trigger refresh instead of falling back to an older generation"
    );
    }
}
