use super::*;

pub(super) async fn fetch(client: &reqwest::Client, cred: StoredCred) -> ProviderReport {
    let Some(key) = resolve_secret(&cred, "zhipu-coding-plan") else {
        return ProviderReport::err(ProviderId::Glm, cred.identity, "missing API key");
    };
    let urls = [
        (
            "https://open.bigmodel.cn/api/monitor/usage/quota/limit",
            "https://open.bigmodel.cn/api/biz/customer-package-reset/list?targetType=PERSONAL",
        ),
        (
            "https://bigmodel.cn/api/monitor/usage/quota/limit",
            "https://bigmodel.cn/api/biz/customer-package-reset/list?targetType=PERSONAL",
        ),
    ];
    let mut last_err = "no endpoint responded".to_string();
    for (quota_url, reset_url) in urls {
        match get_json(client, quota_url, raw_auth(&key)).await {
            Ok(body) => {
                // 官网的重置管理单独查询库存；只读 list，不调用消耗重置卡的 use。
                // 库存不可用时不伪造零次，也不让正常额度查询失败。
                let resets = get_json(client, reset_url, raw_auth(&key)).await.ok();
                let mut report = parse_glm(cred.identity, body, resets.as_ref());
                if let Some(remote) = glm_model_usage(client, quota_url, &key).await {
                    report.usage = Some(vec![remote]);
                }
                return report;
            }
            Err(err) => last_err = err,
        }
    }
    ProviderReport::err(ProviderId::Glm, cred.identity, last_err)
}

/// 智谱服务端近 30 天模型 token 用量：与额度接口同族的只读查询，失败不影响卡片。
async fn glm_model_usage(
    client: &reqwest::Client,
    quota_url: &str,
    key: &str,
) -> Option<crate::model::UsageRow> {
    let url = quota_url.replace("/quota/limit", "/model-usage");
    let now = chrono::Local::now();
    let start = now - chrono::Duration::days(30);
    let query = format!(
        "startTime={}&endTime={}",
        urlencoding_compat(&start.format("%Y-%m-%d %H:%M:%S").to_string()),
        urlencoding_compat(&now.format("%Y-%m-%d %H:%M:%S").to_string()),
    );
    let body = get_json(client, &format!("{url}?{query}"), raw_auth(key))
        .await
        .ok()?;
    parse_glm_model_usage(&body)
}

fn urlencoding_compat(value: &str) -> String {
    // 智谱接口要求 %YY 形式的空格编码；手写替换避免引入 urlencoding 依赖。
    value.replace(' ', "%20").replace(':', "%3A")
}

fn parse_glm_model_usage(body: &Value) -> Option<crate::model::UsageRow> {
    let root = body.get("data").unwrap_or(body);
    let models = root.get("modelDataList")?.as_array()?;
    let mut parsed: Vec<crate::model::UsageModel> = Vec::new();
    let mut total = 0_u64;
    for model in models {
        let name = model
            .get("modelName")
            .or_else(|| model.get("modelCode"))
            .and_then(Value::as_str)?
            .trim();
        if name.is_empty() {
            continue;
        }
        let tokens: u64 = model
            .get("tokensUsage")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| match value {
                        Value::Number(n) => n.as_u64(),
                        Value::String(s) => s.parse().ok(),
                        _ => None,
                    })
                    .sum()
            })
            .unwrap_or(0);
        if tokens > 0 {
            parsed.push(crate::model::UsageModel {
                name: name.to_string(),
                total_tokens: tokens,
            });
            total += tokens;
        }
    }
    if total == 0 {
        return None;
    }
    parsed.sort_by(|a, b| {
        b.total_tokens
            .cmp(&a.total_tokens)
            .then(a.name.cmp(&b.name))
    });
    Some(crate::model::UsageRow {
        id: "30d".into(),
        label: "last 30 days (server)".into(),
        source: "remote".into(),
        total_tokens: total,
        group: None,
        models: parsed,
    })
}

fn parse_glm(identity: Option<String>, body: Value, reset_body: Option<&Value>) -> ProviderReport {
    let data = body.get("data").unwrap_or(&body);
    let plan = data
        .get("level")
        .and_then(|v| v.as_str())
        .map(|s| format!("Coding Plan {}", s.to_ascii_uppercase()));
    let Some(limits) = data.get("limits").and_then(|v| v.as_array()) else {
        return ProviderReport::err(ProviderId::Glm, identity, "invalid quota payload");
    };
    let reset_data = reset_body
        .filter(|body| {
            body.get("code").and_then(Value::as_i64) == Some(200)
                && body.get("success").and_then(Value::as_bool) == Some(true)
        })
        .and_then(|body| body.get("data"));
    let available_resets = |field: &str| -> (Option<i64>, Option<DateTime<Utc>>) {
        let Some(cards) = reset_data
            .and_then(|data| data.get(field))
            .and_then(Value::as_array)
        else {
            return (None, None);
        };
        // 与官网一致以 available 为准，不能把过期/不可用记录算进库存；
        // 到期时间取可用卡里最早的一张（先到期的最紧迫）。
        let usable: Vec<&Value> = cards
            .iter()
            .filter(|card| card.get("available").and_then(Value::as_bool) == Some(true))
            .collect();
        let count = Some(usable.len() as i64);
        let earliest = usable
            .iter()
            .filter_map(|card| card.get("expireTime").and_then(Value::as_str))
            .filter_map(parse_beijing_datetime)
            .min();
        (count, earliest)
    };

    let mut windows = Vec::new();
    for limit in limits {
        let kind = limit.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let unit = limit.get("unit").and_then(|v| v.as_i64()).unwrap_or(0);
        let used_percent = number(limit.get("percentage")).unwrap_or(0.0);
        let reset = millis_to_dt(number(limit.get("nextResetTime")));
        let (id, label) = match (kind, unit) {
            ("TOKENS_LIMIT" | "CREDIT_LIMIT", 3) => ("glm-5h", "5h window"),
            ("TOKENS_LIMIT" | "CREDIT_LIMIT", 6) => ("glm-week", "Weekly"),
            ("TIME_LIMIT", _) => ("glm-mcp", "MCP / tools"),
            ("TOKENS_LIMIT" | "CREDIT_LIMIT", _) => ("glm-credit", "Credits"),
            _ => continue,
        };
        let mut window = glm_count_window(id, label, limit, reset)
            .unwrap_or_else(|| QuotaWindow::from_used_percent(id, label, used_percent, reset));
        let (resets, resets_expire) = match id {
            "glm-5h" => available_resets("fiveHourResets"),
            "glm-week" => available_resets("weekResets"),
            _ => (None, None),
        };
        window.resets_left = resets;
        window.resets_expire = resets_expire;
        windows.push(window);
    }
    if windows.is_empty() {
        return ProviderReport::err(ProviderId::Glm, identity, "no quota windows");
    }
    ProviderReport::ok(
        ProviderId::Glm,
        "Zhipu Coding Plan",
        identity,
        plan,
        windows,
    )
}
/// 官网 expireTime 形如 "2026-10-18 22:07:42"，北京时间语义（无时区标记）。
fn parse_beijing_datetime(raw: &str) -> Option<DateTime<Utc>> {
    use chrono::FixedOffset;
    let cst = FixedOffset::east_opt(8 * 3600)?;
    chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S")
        .ok()?
        .and_local_timezone(cst)
        .single()
        .map(|dt| dt.with_timezone(&Utc))
}

fn glm_count_window(
    id: &str,
    label: &str,
    limit: &Value,
    reset: Option<DateTime<Utc>>,
) -> Option<QuotaWindow> {
    let used = number(limit.get("currentValue")).or_else(|| number(limit.get("usage")))?;
    // `number` 只有在不小于已用量时才是总量：MCP 行的 number=1 是套餐标志位，
    // 真实总量在 currentValue + remaining（官网也按次数显示 MCP 月度额度）。
    let total = number(limit.get("number"))
        .filter(|total| *total >= used)
        .or_else(|| number(limit.get("remaining")).map(|remain| used + remain))?;
    if total > 1.0 {
        Some(QuotaWindow::from_used_limit(
            id, label, used, total, "count", reset,
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glm_quota_fixture() -> Value {
        serde_json::json!({
            "data": {
                "level": "pro",
                "limits": [
                    {"type": "TOKENS_LIMIT", "unit": 3, "percentage": 20},
                    {"type": "CREDIT_LIMIT", "unit": 6, "percentage": 60},
                    {"type": "TIME_LIMIT", "unit": 5, "usage": 10, "number": 100}
                ]
            }
        })
    }

    /// MCP 行的 `number` 是标志位（1）不是总量；真实总量 = currentValue + remaining
    /// （实测 number=1 / usage=4000 / currentValue=75 / remaining=3925）。
    /// 之前 75/4000 会被当成 1% 的百分比条，剩余次数根本显示不出来。
    #[test]
    fn glm_mcp_window_shows_remaining_counts_not_the_flag_number() {
        let body = serde_json::json!({
            "data": {"limits": [{
                "type": "TIME_LIMIT", "unit": 5,
                "number": 1, "usage": 4000, "currentValue": 75, "remaining": 3925
            }]}
        });
        let report = parse_glm(None, body, None);
        let window = &report.windows[0];
        assert_eq!(window.id, "glm-mcp");
        assert_eq!(window.used, Some(75.0));
        assert_eq!(window.limit, Some(4000.0));
        assert!((window.used_fraction - 75.0 / 4000.0).abs() < 1e-9);
        assert_eq!(window.resets_left, None);
    }

    #[test]
    fn glm_reset_cards_count_only_available_records_per_window() {
        let resets = serde_json::json!({
            "code": 200,
            "success": true,
            "data": {
                "fiveHourResets": [
                    {"available": true, "expireTime": "2026-10-18 22:07:42"},
                    {"available": false, "expireTime": "2026-10-01 00:00:00"},
                    {"available": true, "expireTime": "2026-10-28 11:19:01"},
                    {"available": "true", "expireTime": "2026-10-01 00:00:00"},
                    {"available": true, "expireTime": "not-a-date"},
                    {}
                ],
                "weekResets": [
                    {"available": true, "expireTime": "2026-10-28 11:19:01"},
                    {"available": false, "expireTime": "2026-09-30 00:00:00"}
                ]
            }
        });
        let report = parse_glm(None, glm_quota_fixture(), Some(&resets));
        assert!(report.error.is_none(), "{:?}", report.error);
        let windows: Vec<_> = report
            .windows
            .iter()
            .map(|window| {
                (
                    window.id.as_str(),
                    window.used_fraction,
                    window.resets_left,
                    window.resets_expire,
                )
            })
            .collect();
        assert_eq!(
            windows,
            [
                (
                    "glm-5h",
                    0.2,
                    Some(3),
                    // 不可用卡与坏日期不算：可用卡里最早的是 10-18（北京时间）。
                    Some(
                        DateTime::parse_from_rfc3339("2026-10-18T14:07:42Z")
                            .unwrap()
                            .with_timezone(&Utc),
                    ),
                ),
                (
                    "glm-week",
                    0.6,
                    Some(1),
                    Some(
                        DateTime::parse_from_rfc3339("2026-10-28T03:19:01Z")
                            .unwrap()
                            .with_timezone(&Utc),
                    ),
                ),
                ("glm-mcp", 0.1, None, None),
            ]
        );
    }

    #[test]
    fn glm_reset_inventory_distinguishes_zero_from_unknown() {
        for resets in [
            None,
            Some(serde_json::json!({"code": 401, "success": false, "data": {
                "fiveHourResets": [], "weekResets": []
            }})),
            Some(serde_json::json!({"code": 200, "success": true, "data": {
                "fiveHourResets": null, "weekResets": {}
            }})),
        ] {
            let report = parse_glm(None, glm_quota_fixture(), resets.as_ref());
            assert_eq!(report.windows[0].used_fraction, 0.2);
            assert_eq!(report.windows[1].used_fraction, 0.6);
            assert!(report
                .windows
                .iter()
                .all(|window| window.resets_left.is_none()));
            assert!(report.error.is_none(), "{:?}", report.error);
        }
        let empty = serde_json::json!({
            "code": 200, "success": true, "data": {
                "fiveHourResets": [], "weekResets": [{"available": false}]
            }
        });
        let report = parse_glm(None, glm_quota_fixture(), Some(&empty));
        assert_eq!(report.windows[0].resets_left, Some(0));
        assert_eq!(report.windows[1].resets_left, Some(0));
        assert_eq!(report.windows[2].resets_left, None);
    }
}
