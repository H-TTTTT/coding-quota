use super::*;

pub(super) async fn fetch(client: &reqwest::Client, cred: StoredCred) -> ProviderReport {
    let identity = cred.identity.clone();
    match fetch_with_refresh(client, &cred, "kimi-code", |client, token| {
        Box::pin(get_json(
            client,
            "https://api.kimi.com/coding/v1/usages",
            bearer(token),
        ))
    })
    .await
    {
        Ok((_, body)) => parse_kimi(identity, body),
        Err(err) => ProviderReport::err(ProviderId::Kimi, identity, err),
    }
}

fn parse_kimi(identity: Option<String>, body: Value) -> ProviderReport {
    let data = body.get("data").unwrap_or(&body);
    let usages = data.get("usages");
    let mut windows = Vec::new();

    // usages.limit_5h / limit_7d 是官方字段（used_ratio 为 0..1）。
    // 旧块里 limits[] 装的是 5 小时限额、usage 块是周额度（历史上误标为
    // Total quota）；usages 子对象缺失时逐条退回旧块。月额度不在 coding API 里。
    if let Some(window) = kimi_ratio_window(usages, "limit_5h", "kimi-5h", "5h limit") {
        windows.push(window);
    } else if let Some(limits) = data.get("limits").and_then(|v| v.as_array()) {
        for (idx, item) in limits.iter().enumerate() {
            let detail = item.get("detail").unwrap_or(item);
            let label = item
                .get("name")
                .or_else(|| detail.get("name"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| kimi_window_label(item, idx));
            if let Some(window) = usage_row(&format!("kimi-{idx}"), detail, &label) {
                windows.push(window);
            }
        }
    }
    if let Some(window) = kimi_ratio_window(usages, "limit_7d", "kimi-week", "Weekly") {
        windows.push(window);
    } else if let Some(usage) = data.get("usage") {
        if let Some(window) = usage_row("kimi-usage", usage, "Weekly") {
            windows.push(window);
        }
    }
    if windows.is_empty() {
        return ProviderReport::err(ProviderId::Kimi, identity, "no quota windows");
    }
    ProviderReport::ok(ProviderId::Kimi, "Kimi Code", identity, None, windows)
}

fn kimi_ratio_window(
    usages: Option<&Value>,
    key: &str,
    id: &str,
    label: &str,
) -> Option<QuotaWindow> {
    let entry = usages?.get(key)?;
    let ratio = number(entry.get("used_ratio"))?;
    Some(QuotaWindow::from_used_percent(
        id,
        label,
        ratio * 100.0,
        parse_reset(entry),
    ))
}

fn kimi_window_label(item: &Value, idx: usize) -> String {
    let window = item.get("window").unwrap_or(item);
    let duration = number(window.get("duration")).unwrap_or(0.0);
    let unit = window
        .get("timeUnit")
        .or_else(|| item.get("timeUnit"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if unit.contains("MINUTE") && duration >= 60.0 {
        format!("{}h limit", (duration / 60.0) as i64)
    } else if unit.contains("HOUR") {
        format!("{}h limit", duration as i64)
    } else if unit.contains("DAY") {
        format!("{}d limit", duration as i64)
    } else {
        format!("Limit #{}", idx + 1)
    }
}

fn usage_row(id: &str, data: &Value, default_label: &str) -> Option<QuotaWindow> {
    let limit = number(data.get("limit"));
    let used = number(data.get("used")).or_else(|| {
        number(data.get("remaining"))
            .zip(limit)
            .map(|(remain, limit)| (limit - remain).max(0.0))
    });
    let reset = parse_reset(data);
    let label = data
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(default_label);
    match (used, limit) {
        (Some(used), Some(limit)) => Some(QuotaWindow::from_used_limit(
            id, label, used, limit, "count", reset,
        )),
        (Some(used), None) => Some(QuotaWindow::from_used_percent(id, label, used, reset)),
        _ => None,
    }
}
