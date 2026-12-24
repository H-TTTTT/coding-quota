use super::*;

#[cfg(any(windows, test))]
pub(super) mod proxy;

pub(super) async fn fetch(client: &reqwest::Client, cred: StoredCred) -> ProviderReport {
    // 只让 Codex 跟随 Windows 系统代理。额度、401 重试和重置卡共用本轮的连接。
    #[cfg(windows)]
    let system_client = match proxy::system_client() {
        Ok(client) => client,
        Err(err) => return ProviderReport::err(ProviderId::Codex, cred.identity, err),
    };
    #[cfg(windows)]
    let client = system_client.as_ref().unwrap_or(client);

    let plan = cred.plan.clone();
    let account_fallback = cred.account_id.clone();
    let detail_fallback = account_fallback.clone();
    let result = fetch_with_refresh(client, &cred, "openai-codex", move |client, token| {
        let mut headers = bearer(token);
        if let Some(account_id) =
            credentials::chatgpt_account_id(token, account_fallback.as_deref())
        {
            if let Ok(value) = HeaderValue::from_str(&account_id) {
                headers.insert("ChatGPT-Account-Id", value);
            }
        }
        Box::pin(get_json(
            client,
            "https://chatgpt.com/backend-api/wham/usage",
            headers,
        ))
    })
    .await;
    match result {
        Ok((token, body)) => {
            let identity = credentials::jwt_email(&token).or(cred.identity);
            // 重置卡明细端点提供每张卡的 expires_at（usage 只给数量）；
            // 只读查询，失败静默——数量照常显示，只是没有到期日期。
            let mut detail_headers = bearer(&token);
            if let Some(account_id) =
                credentials::chatgpt_account_id(&token, detail_fallback.as_deref())
            {
                if let Ok(value) = HeaderValue::from_str(&account_id) {
                    detail_headers.insert("ChatGPT-Account-Id", value);
                }
            }
            let detail = get_json(
                client,
                "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits",
                detail_headers,
            )
            .await
            .ok();
            parse_codex(identity, plan, body, detail.as_ref())
        }
        Err(err) => ProviderReport::err(ProviderId::Codex, cred.identity, err),
    }
}

fn parse_codex(
    identity: Option<String>,
    plan: Option<String>,
    body: Value,
    credits_detail: Option<&Value>,
) -> ProviderReport {
    let plan_label = body
        .get("plan_type")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .or(plan);
    let mut windows = Vec::new();
    if let Some(rate) = body.get("rate_limit") {
        push_codex_window(&mut windows, rate.get("primary_window"), false);
        push_codex_window(&mut windows, rate.get("secondary_window"), false);
    }
    if let Some(code_review) = body.pointer("/code_review_rate_limit/primary_window") {
        push_codex_window(&mut windows, Some(code_review), true);
    }
    if windows.is_empty() {
        return ProviderReport::err(ProviderId::Codex, identity, "no quota windows");
    }
    let mut report = ProviderReport::ok(
        ProviderId::Codex,
        "OpenAI Codex",
        identity,
        plan_label,
        windows,
    );
    let reset_credits =
        number(body.pointer("/rate_limit_reset_credits/available_count")).map(|value| value as i64);
    report.resets_left = reset_credits;
    // 重置卡与智谱保持一致显示在主限流窗口（7 天窗口 / 5 小时窗口）进度条下方。
    if let Some(primary) = report.windows.first_mut() {
        primary.resets_left = reset_credits;
        primary.resets_expire = codex_earliest_reset_expiry(credits_detail);
    }
    report.credit_balance = body.get("credits").and_then(|credits| {
        if credits.get("unlimited").and_then(Value::as_bool) == Some(true) {
            Some(CreditBalance::Unlimited)
        } else {
            number(credits.get("balance"))
                .filter(|balance| balance.is_finite())
                .map(CreditBalance::Limited)
        }
    });
    report
}

/// Codex 重置卡明细：可用（status == "available"）卡中最早的 expires_at；
/// expires_at 为 null 的卡（协议定义为永不过期）不参与最早计算。
fn codex_earliest_reset_expiry(detail: Option<&Value>) -> Option<DateTime<Utc>> {
    let credits = detail?.get("credits")?.as_array()?;
    credits
        .iter()
        .filter(|credit| credit.get("status").and_then(Value::as_str) == Some("available"))
        .filter_map(|credit| credit.get("expires_at").and_then(Value::as_str))
        .filter(|raw| !raw.eq_ignore_ascii_case("null"))
        .filter_map(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .min()
}

fn push_codex_window(windows: &mut Vec<QuotaWindow>, raw: Option<&Value>, review: bool) {
    let Some(window) = raw else { return };
    let Some(used_percent) = number(window.get("used_percent")) else {
        return;
    };
    let seconds = number(window.get("limit_window_seconds")).unwrap_or(0.0) as i64;
    let (mut id, mut label) = match seconds {
        18000 => ("codex-5h", "5h"),
        604800 => ("codex-7d", "7 days"),
        2628000 => ("codex-month", "Monthly"),
        _ => ("codex-window", "Window"),
    };
    if review {
        id = "codex-review";
        label = "Code review";
    } else if seconds == 604800 && windows.iter().any(|item| item.id == "codex-7d") {
        id = "codex-spark";
        label = "7 days (Spark)";
    }
    let reset = unix_to_dt(number(window.get("reset_at")))
        .or_else(|| seconds_from_now(number(window.get("reset_after_seconds"))));
    windows.push(QuotaWindow::from_used_percent(
        id,
        label,
        used_percent,
        reset,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_credit_balance_is_separate_from_usage_and_reset_count() {
        for (credits, expected) in [
            (
                serde_json::json!({"unlimited": false, "balance": "62500.5"}),
                CreditBalance::Limited(62500.5),
            ),
            (
                serde_json::json!({"has_credits": false, "unlimited": false, "balance": 0}),
                CreditBalance::Limited(0.0),
            ),
            (
                serde_json::json!({"unlimited": true, "balance": "0"}),
                CreditBalance::Unlimited,
            ),
        ] {
            let report = parse_codex(
                None,
                None,
                serde_json::json!({
                    "plan_type": "pro",
                    "rate_limit": {"primary_window": {
                        "used_percent": 40, "limit_window_seconds": 18000
                    }},
                    "rate_limit_reset_credits": {"available_count": 2},
                    "credits": credits
                }),
                None,
            );
            assert_eq!(report.credit_balance, Some(expected));
            assert_eq!(report.resets_left, Some(2));
            assert_eq!(report.windows[0].resets_left, Some(2));
            assert_eq!(report.windows[0].used_fraction, 0.4);
        }
    }

    #[test]
    fn codex_unavailable_credit_balance_does_not_invent_zero() {
        for credits in [
            Value::Null,
            serde_json::json!({"has_credits": true}),
            serde_json::json!({"balance": "NaN"}),
        ] {
            let report = parse_codex(
                None,
                None,
                serde_json::json!({
                    "rate_limit": {"primary_window": {
                        "used_percent": 20, "limit_window_seconds": 18000
                    }},
                    "credits": credits
                }),
                None,
            );
            assert_eq!(report.credit_balance, None);
            assert_eq!(report.windows[0].used_fraction, 0.2);
            assert_eq!(report.resets_left, None);
            assert_eq!(report.windows[0].resets_left, None);
            assert!(report.error.is_none(), "{:?}", report.error);
        }
    }

    /// Codex 重置卡到期时间来自明细端点：只算 available 卡的最早 expires_at，
    /// null（永不过期）与已兑换/不可用卡不参与；明细缺失时无日期。
    #[test]
    fn codex_reset_expiry_takes_earliest_available_credit() {
        let body = serde_json::json!({
            "rate_limit": {"primary_window": {
                "used_percent": 10, "limit_window_seconds": 604800
            }},
            "rate_limit_reset_credits": {"available_count": 2}
        });
        let detail = serde_json::json!({
            "credits": [
                {"status": "redeemed", "expires_at": "2026-10-05T00:00:00Z"},
                {"status": "available", "expires_at": "2026-10-22T20:58:42Z"},
                {"status": "available", "expires_at": "2026-10-29T19:09:13Z"},
                {"status": "available", "expires_at": null}
            ],
            "available_count": 2
        });
        let report = parse_codex(None, None, body.clone(), Some(&detail));
        assert_eq!(
            report.windows[0].resets_expire,
            Some(
                DateTime::parse_from_rfc3339("2026-10-22T20:58:42Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );

        // 明细端点失败：数量照常，日期缺席。
        let report = parse_codex(None, None, body, None);
        assert_eq!(report.windows[0].resets_left, Some(2));
        assert_eq!(report.windows[0].resets_expire, None);
    }
}
