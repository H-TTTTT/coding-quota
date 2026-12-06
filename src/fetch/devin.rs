use super::*;

/// Devin 首选官方 seat-management 接口（omp 同款）：日/周两个窗口的实时剩余与
/// 重置时刻一次拿全。失败或无凭据时退回 CLI 横幅 + user_status 缓存。
pub(super) async fn maybe_fetch(
    client: &reqwest::Client,
    cred: Option<StoredCred>,
    only: Option<ProviderId>,
    skip: &[ProviderId],
) -> Option<ProviderReport> {
    if only.is_some_and(|wanted| wanted != ProviderId::Devin) || skip.contains(&ProviderId::Devin) {
        return None;
    }
    // 连续失败退避：跳过本轮（无论走接口还是横幅）
    if let Some(report) = deferred_report(ProviderId::Devin, None) {
        return Some(report);
    }
    // 首选 seat-management 接口：日/周两个窗口都是实时值
    if let Some(cred) = cred {
        let report = fetch_devin_api(client, cred).await;
        if report.error.is_none() {
            if let Ok(mut state) = backoff().lock() {
                state.succeed(ProviderId::Devin);
            }
            return Some(report);
        }
    }
    // 回退：CLI 横幅（实时，但只有更紧的那条）+ user_status 缓存补另一条。
    // 横幅是同步阻塞（最长 25s），挪到 blocking 线程池，不拖住其他平台。
    let report = tokio::task::spawn_blocking(fetch_devin)
        .await
        .unwrap_or_else(|_| ProviderReport::err(ProviderId::Devin, None, "devin 刷新线程异常"));
    if let Ok(mut state) = backoff().lock() {
        if report.error.is_none() {
            state.succeed(ProviderId::Devin);
        } else {
            state.fail(ProviderId::Devin);
        }
    }
    Some(report)
}

const DEVIN_USER_STATUS_URL: &str =
    "https://server.codeium.com/exa.seat_management_pb.SeatManagementService/GetUserStatus";
/// OAuth token 放进 protobuf metadata 的 apiKey 字段时要加这个前缀
/// （omp 的 Yat/F0o 同款）；api_key 类凭据不加。
const DEVIN_SESSION_PREFIX: &str = "devin-session-token$";

async fn fetch_devin_api(client: &reqwest::Client, cred: StoredCred) -> ProviderReport {
    let identity = cred.identity.clone();
    let Some(token) = resolve_secret(&cred, "devin") else {
        return ProviderReport::err(ProviderId::Devin, identity, "missing token (devin)");
    };
    let result = post_devin_user_status(client, &token, cred.kind.as_deref()).await;
    // 与 fetch_with_refresh 同语义：401 才强制刷新重试一次
    let result = match result {
        Err(err) if err.starts_with("HTTP 401") => {
            match credentials::secret_from_omp("devin", cred.oauth_account, true) {
                Some(fresh) if fresh != token => {
                    post_devin_user_status(client, &fresh, cred.kind.as_deref()).await
                }
                _ => Err(err),
            }
        }
        other => other,
    };
    match result {
        Ok(bytes) => parse_devin_response(&bytes, identity),
        Err(err) => ProviderReport::err(ProviderId::Devin, identity, err),
    }
}

async fn post_devin_user_status(
    client: &reqwest::Client,
    token: &str,
    kind: Option<&str>,
) -> Result<Vec<u8>, String> {
    // OAuth token 需要前缀，api_key 原样；已带前缀的不重复加（omp F0o 同款）
    let api_key = if kind == Some("api_key") || token.starts_with(DEVIN_SESSION_PREFIX) {
        token.to_string()
    } else {
        format!("{DEVIN_SESSION_PREFIX}{token}")
    };
    let response = client
        .post(DEVIN_USER_STATUS_URL)
        .header("content-type", "application/proto")
        .header("connect-protocol-version", "1")
        .header("accept", "*/*")
        .body(devin_user_status_request(&api_key))
        .send()
        .await
        .map_err(|err| brief(&err))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    response
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|err| brief(&err))
}

/// GetUserStatusRequest { 1: Metadata }，Metadata 只填 omp 实际发送的那组字段
/// （1=ideName, 2=extensionVersion, 3=apiKey, 4=locale, 5=os, 7=ideVersion,
/// 12=extensionName, 28=ideType），服务端只认 apiKey。
fn devin_user_status_request(api_key: &str) -> Vec<u8> {
    let mut metadata = Vec::new();
    proto_put_str(&mut metadata, 1, "devin-cli");
    proto_put_str(&mut metadata, 2, "3000.11.3");
    proto_put_str(&mut metadata, 3, api_key);
    proto_put_str(&mut metadata, 4, "en");
    proto_put_str(&mut metadata, 5, "linux");
    proto_put_str(&mut metadata, 7, "3000.11.3");
    proto_put_str(&mut metadata, 12, "chisel");
    proto_put_str(&mut metadata, 28, "chisel");
    let mut body = Vec::new();
    proto_put_bytes(&mut body, 1, &metadata);
    body
}

/// 响应 GetUserStatusResponse { 1: userStatus{ 7: email, 13: planStatus{ 1:
/// planInfo{2: planName}, 14: 日剩余%, 15: 周剩余%, 17/18: 重置 unix 秒 } } }。
/// 字段号与 2026-09-28 实测响应及 user_status 缓存一致。
fn parse_devin_response(bytes: &[u8], fallback_identity: Option<String>) -> ProviderReport {
    let Some(user_status) = proto_field(bytes, 1) else {
        return ProviderReport::err(ProviderId::Devin, fallback_identity, "响应缺少 userStatus");
    };
    let Some(plan_status) = proto_field(&user_status, 13) else {
        return ProviderReport::err(ProviderId::Devin, fallback_identity, "响应缺少 planStatus");
    };
    let now = Utc::now();
    let plan = proto_field(&plan_status, 1)
        .and_then(|plan_info| proto_field(&plan_info, 2))
        .and_then(|bytes| proto_string(&bytes));
    let identity = proto_field(&user_status, 7)
        .and_then(|bytes| proto_string(&bytes))
        .or(fallback_identity);
    // proto3 省略零值字段：剩余 0% 时 f14/f15 缺席，按 0 处理
    let mut windows = Vec::new();
    for (id, label, remaining_field, reset_field) in [
        ("daily", "Daily", 14_u64, 17_u64),
        ("weekly", "Weekly", 15, 18),
    ] {
        let remaining = proto_varint_field(&plan_status, remaining_field).unwrap_or(0);
        let reset_at = proto_varint_field(&plan_status, reset_field)
            .filter(|secs| *secs > 1_600_000_000 && *secs > now.timestamp())
            .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0));
        windows.push(QuotaWindow::from_used_percent(
            id,
            label,
            100.0 - remaining as f64,
            reset_at,
        ));
    }
    ProviderReport::ok(ProviderId::Devin, "Devin", identity, plan, windows)
}

fn proto_put_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        out.push(if value == 0 { byte } else { byte | 0x80 });
        if value == 0 {
            return;
        }
    }
}

fn proto_put_str(out: &mut Vec<u8>, field: u64, value: &str) {
    proto_put_bytes(out, field, value.as_bytes());
}

fn proto_put_bytes(out: &mut Vec<u8>, field: u64, value: &[u8]) {
    proto_put_varint(out, (field << 3) | 2);
    proto_put_varint(out, value.len() as u64);
    out.extend_from_slice(value);
}

fn devin_executable() -> Option<std::path::PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    let path = std::path::PathBuf::from(local)
        .join("devin")
        .join("cli")
        .join("bin")
        .join("devin.exe");
    path.is_file().then_some(path)
}

pub(super) fn fetch_devin() -> ProviderReport {
    // 横幅是实时数据（日/周中更紧的那个，见 merge_devin_banner）。实测 devin
    // 运行中并行拉起互不影响（用户日常就高频多开；清理用 PID 树精确终止，不留孤儿）。
    // 横幅失败再退回 user_status 缓存兜底。
    let report = fetch_devin_banner();
    if report.error.is_some() {
        if let Some(cached) = parse_devin_cache() {
            return cached;
        }
    }
    report
}

fn fetch_devin_banner() -> ProviderReport {
    let Some(exe) = devin_executable() else {
        return ProviderReport::missing(ProviderId::Devin);
    };
    // 横幅只在拥有真实控制台时渲染：CREATE_NO_WINDOW 下 devin 直接不画 TUI。
    // conhost --headless 给它一个隐形控制台；cwd 用已信任目录，避免目录信任弹窗。
    let mut command = credentials::hidden_command("conhost.exe");
    command
        .arg("--headless")
        .arg("--")
        .arg(&exe)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if let Some(trusted) = devin_trusted_cwd() {
        command.current_dir(trusted);
    }
    let Ok(mut child) = command.spawn() else {
        return ProviderReport::err(ProviderId::Devin, None, "无法启动 devin.exe");
    };
    let mut stdout = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::Read;
        let Some(stream) = stdout.as_mut() else {
            return;
        };
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx
                        .send(String::from_utf8_lossy(&chunk[..n]).into_owned())
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(25);
    let mut text = String::new();
    let mut banner = None;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        while let Ok(part) = rx.try_recv() {
            text.push_str(&part);
        }
        let clean = strip_ansi(&text);
        if let Some(found) = parse_devin_banner(&clean) {
            banner = Some(found);
            break;
        }
    }
    // conhost 只是壳，child.kill() 杀不掉里面的 devin.exe；孤儿 devin 会持有
    // session 锁。只终止自己拉起的这棵进程树，绝不按进程名杀别人的 devin。
    let _ = credentials::hidden_command("taskkill")
        .args(["/PID", &child.id().to_string(), "/T", "/F"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let _ = child.wait();

    match banner {
        Some((plan, remaining, reset_in)) => {
            let now = Utc::now();
            let reset_at = reset_in
                .as_deref()
                .and_then(parse_devin_reset)
                .map(|secs| now + chrono::Duration::seconds(secs));
            // 缓存只在同账号（同套餐名）时可用
            let cached = parse_devin_cache()
                .filter(|cached| cached.plan.as_deref() == Some(plan.as_str()))
                .map(|cached| cached.windows)
                .unwrap_or_default();
            let windows = merge_devin_banner(100.0 - remaining, reset_at, &cached, now);
            ProviderReport::ok(ProviderId::Devin, "Devin", None, Some(plan), windows)
        }
        None => ProviderReport::err(ProviderId::Devin, None, "未从 devin 横幅捕获到额度"),
    }
}

/// devin 横幅只显示日/周额度里「更紧」的那一个：09-18 实测「9% · resets in 2d 4h」是
/// 周额度（当时日额度 100%），09-23「15% · resets in 5h 17m」是日额度（周额度 58%）。
/// 按重置时间认领：超过 1 天才重置的只能是周额度；与缓存里周额度的重置时刻（整周不变）
/// 对得上的是周额度，否则是日额度。每周最后一天日/周同一时刻重置、两者都对得上时，
/// 取缓存里用得更多的那个。横幅值是实时的，另一个额度只能取缓存（真实 devin 会话
/// 启动时才刷新）。
fn merge_devin_banner(
    used_percent: f64,
    reset_at: Option<DateTime<Utc>>,
    cached: &[QuotaWindow],
    now: DateTime<Utc>,
) -> Vec<QuotaWindow> {
    // 横幅超过 1 天时只精确到小时（「2d 4h」）；日/周重置时刻要么相同要么相差整天，
    // 2 小时余量足够区分。
    const TOLERANCE_SECS: i64 = 2 * 3600;
    let daily = cached.iter().find(|window| window.id == "daily");
    let weekly = cached.iter().find(|window| window.id == "weekly");
    let matches = |window: Option<&QuotaWindow>| match (reset_at, window.and_then(|w| w.reset_at)) {
        (Some(banner), Some(cached)) => (banner - cached).num_seconds().abs() <= TOLERANCE_SECS,
        _ => false,
    };
    let banner_is_weekly = match reset_at {
        None => None,
        Some(at) if (at - now).num_seconds() > 24 * 3600 + TOLERANCE_SECS => Some(true),
        Some(_) => match (matches(weekly), matches(daily)) {
            (true, true) => weekly
                .zip(daily)
                .map(|(weekly, daily)| weekly.used_fraction >= daily.used_fraction),
            (true, false) => Some(true),
            (false, _) if !cached.is_empty() => Some(false),
            (false, _) => None,
        },
    };
    let banner =
        |id: &str, label: &str| QuotaWindow::from_used_percent(id, label, used_percent, reset_at);
    match banner_is_weekly {
        Some(true) => daily
            .cloned()
            .into_iter()
            .chain([banner("weekly", "Weekly")])
            .collect(),
        Some(false) => [banner("daily", "Daily")]
            .into_iter()
            .chain(weekly.cloned())
            .collect(),
        // 认不出来（无缓存且 1 天内重置，或横幅没给重置时间）：有缓存用缓存，
        // 否则如实标成「当前额度」，不硬套日/周。
        None if !cached.is_empty() => cached.to_vec(),
        None => vec![banner("current", "Current limit")],
    }
}

/// 从 user_status 缓存读额度。缓存是 JSON 包 base64 的 protobuf，f13 内关键字段：
/// f1.2=套餐名，f14=日额度剩余%，f15=周额度剩余%，
/// f17=日额度重置锚点（未消费时停留在过去，不展示），f18=周额度重置时间戳。
/// 注意：缓存只在真实 devin 进程启动时刷新，长跑任务期间会滞后。
fn parse_devin_cache() -> Option<ProviderReport> {
    parse_devin_cache_inner()
}

fn parse_devin_cache_inner() -> Option<ProviderReport> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    let dir = std::path::PathBuf::from(local).join("devin").join("cli");
    let newest = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("user_status.")
        })
        .max_by_key(|entry| entry.metadata().ok().and_then(|m| m.modified().ok()))?;
    let raw = std::fs::read_to_string(newest.path()).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let payload = base64_decode(value.get("payload")?.as_str()?)?;
    let quota = proto_field(&payload, 13)?;
    let plan = proto_field(&quota, 1)
        .and_then(|plan_msg| proto_field(&plan_msg, 2))
        .and_then(|bytes| proto_string(&bytes))
        .unwrap_or_else(|| "Unknown".into());
    let weekly = proto_varint_field(&quota, 15).unwrap_or(0);
    if !(0..=100).contains(&weekly) {
        return None;
    }
    // proto3 省略零值字段：额度耗尽时 f14/f15 干脆不出现，按 0% 剩余处理，
    // 否则用尽期间日/周额度行会整行消失。
    let daily = proto_varint_field(&quota, 14).unwrap_or(0);
    let daily_reset_raw = proto_varint_field(&quota, 17);
    let weekly_reset_raw = proto_varint_field(&quota, 18);
    // f17/f18 实测语义：额度没动过时是「过去的老锚点」，有消费后才是当前窗口的重置时刻。
    // 因此：剩余 100% 与窗口边界无关，照常显示（不展示过期锚点）；
    // 有消费但重置时刻已过，说明缓存属于已过期窗口（比如跨过了 16 点日重置），值不可信，整行不显示。
    let now = Utc::now().timestamp();
    let mut windows = Vec::new();
    let mut push = |id: &str, label: &str, remaining: i64, reset_raw: Option<i64>| {
        if !(0..=100).contains(&remaining) {
            return;
        }
        if remaining < 100 {
            match reset_raw {
                Some(secs) if secs > now => windows.push(QuotaWindow::from_used_percent(
                    id,
                    label,
                    100.0 - remaining as f64,
                    chrono::DateTime::from_timestamp(secs, 0),
                )),
                _ => {}
            }
        } else {
            windows.push(QuotaWindow::from_used_percent(id, label, 0.0, None));
        }
    };
    push("daily", "Daily", daily, daily_reset_raw);
    push("weekly", "Weekly", weekly, weekly_reset_raw);
    if windows.is_empty() {
        return None;
    }
    Some(ProviderReport::ok(
        ProviderId::Devin,
        "Devin",
        None,
        Some(plan),
        windows,
    ))
}

/// 取 protobuf 消息里指定字段号的原始字节（wire type 2）。
fn proto_field(data: &[u8], want: u64) -> Option<Vec<u8>> {
    let mut i = 0;
    while i < data.len() {
        let (tag, next) = proto_varint_at(data, i)?;
        i = next;
        let field = tag >> 3;
        match tag & 7 {
            0 => {
                let (_, next) = proto_varint_at(data, i)?;
                i = next;
            }
            1 => i += 8,
            5 => i += 4,
            2 => {
                let (len, next) = proto_varint_at(data, i)?;
                i = next;
                let end = i.checked_add(len as usize)?;
                if field == want {
                    return data.get(i..end).map(|slice| slice.to_vec());
                }
                i = end;
            }
            _ => return None,
        }
    }
    None
}

/// 取 varint 字段（wire 0）的数值。proto_field 只返回字节串字段。
fn proto_varint_field(data: &[u8], want: u64) -> Option<i64> {
    let mut i = 0;
    while i < data.len() {
        let (tag, next) = proto_varint_at(data, i)?;
        i = next;
        let field = tag >> 3;
        match tag & 7 {
            0 => {
                let (value, next) = proto_varint_at(data, i)?;
                i = next;
                if field == want {
                    return Some(value as i64);
                }
            }
            1 => i += 8,
            5 => i += 4,
            2 => {
                let (len, next) = proto_varint_at(data, i)?;
                i = next;
                let end = i.checked_add(len as usize)?;
                if end > data.len() {
                    return None;
                }
                i = end;
            }
            _ => return None,
        }
    }
    None
}

fn proto_varint_at(data: &[u8], start: usize) -> Option<(u64, usize)> {
    let mut value = 0_u64;
    let mut shift = 0;
    let mut i = start;
    while i < data.len() {
        let byte = data[i];
        i += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, i));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

fn proto_string(data: &[u8]) -> Option<String> {
    Some(String::from_utf8_lossy(data).into_owned())
}

/// base64 标准字母表解码（payload 是无 padding 的概率极低，容错处理）。
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut buffer = 0_u32;
    let mut bits = 0;
    for ch in text.chars() {
        let digit = match ch {
            'A'..='Z' => ch as u32 - 'A' as u32,
            'a'..='z' => ch as u32 - 'a' as u32 + 26,
            '0'..='9' => ch as u32 - '0' as u32 + 52,
            '+' => 62,
            '/' => 63,
            _ => continue,
        };
        buffer = (buffer << 6) | digit;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

/// 从 trusted_workspaces.json 取第一个存在的已信任目录，作为 devin 的工作目录。
fn devin_trusted_cwd() -> Option<std::path::PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    let path = std::path::PathBuf::from(appdata)
        .join("devin")
        .join("cli")
        .join("trusted_workspaces.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value
        .get("trusted_paths")?
        .as_array()?
        .iter()
        .filter_map(|item| item.as_str())
        .map(std::path::PathBuf::from)
        .find(|dir| dir.is_dir())
}

/// 去掉 CSI/OSC 转义序列，TUI 横幅行里混着颜色码。
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for inner in chars.by_ref() {
                    if inner.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                for inner in chars.by_ref() {
                    if inner == '\x07' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// 匹配 `Pro · 9% remaining (resets in 2d 4h)`，返回 (套餐, 剩余百分比, 剩余时间原文)。
fn parse_devin_banner(text: &str) -> Option<(String, f64, Option<String>)> {
    for line in text.lines() {
        let line = line.trim();
        let Some((head, tail)) = line.split_once('·') else {
            continue;
        };
        let Some(rest) = tail.trim().strip_suffix(')') else {
            continue;
        };
        let Some((pct_part, reset_part)) = rest.split_once(" (resets in ") else {
            continue;
        };
        let Some(pct) = pct_part
            .trim()
            .strip_suffix("% remaining")
            .and_then(|raw| raw.trim().parse::<f64>().ok())
        else {
            continue;
        };
        let plan = head.trim();
        if plan.is_empty() {
            continue;
        }
        // 无头 conhost 会把 TUI 提示挤进横幅同一行：模型选择器
        // 「SWE-2 Max … Press alt+m to switch between available models」、
        // 「clipboard」图标文字、「Unsupported terminal」警告等，且常与套餐名
        // 无空格粘连（clipboardPro）。套餐名取行尾已知套餐词的后缀匹配。
        let plan = plan
            .rsplit_once("available models")
            .map(|(_, tail)| tail.trim())
            .unwrap_or(plan);
        let plan = plan
            .rsplit_once("best experience")
            .map(|(_, tail)| tail.trim())
            .unwrap_or(plan);
        let plan = ["Enterprise", "Team", "Free", "Pro", "Max", "Core"]
            .into_iter()
            .find(|name| plan.ends_with(name))
            .unwrap_or_else(|| plan.split_whitespace().last().unwrap_or(plan));
        let reset = reset_part.trim();
        return Some((
            plan.to_string(),
            pct,
            (!reset.is_empty()).then(|| reset.to_string()),
        ));
    }
    None
}

/// 「2d 4h」「3h」「45m」→ 秒。
fn parse_devin_reset(text: &str) -> Option<i64> {
    let mut seconds = 0_i64;
    let mut matched = false;
    for token in text.split_whitespace() {
        let (value, unit) = token.split_at(token.len().saturating_sub(1));
        let value: i64 = value.parse().ok()?;
        let unit = unit.to_ascii_lowercase();
        seconds += match unit.as_str() {
            "d" => value * 86_400,
            "h" => value * 3_600,
            "m" => value * 60,
            "s" => value,
            _ => return None,
        };
        matched = true;
    }
    matched.then_some(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devin_banner_plan_ignores_tui_noise() {
        for line in [
        "SWE-2 Max        Press alt+m to switch between available modelsPro · 0% remaining (resets in 5h)",
        "clipboardPro · 0% remaining (resets in 4h 30m)",
    ] {
        let (plan, pct, reset) = parse_devin_banner(line).expect("banner line must parse");
        assert_eq!(plan, "Pro", "{line}");
        assert_eq!(pct, 0.0);
        assert!(reset.is_some());
    }
    }

    /// 横幅只显示日/周里更紧的那个额度，必须按重置时间认领，不能一律当周额度
    /// （09-23 实测：横幅「15% · resets in 5h 17m」是日额度，周额度实为 58%）。
    #[test]
    fn devin_banner_is_attributed_by_reset_time() {
        let now = Utc.with_ymd_and_hms(2026, 9, 23, 2, 42, 0).unwrap();
        let at =
            |hours: i64, minutes: i64| Some(now + chrono::Duration::minutes(hours * 60 + minutes));
        let cached = |id: &str, remaining: f64, reset: Option<DateTime<Utc>>| {
            QuotaWindow::from_used_percent(id, id, 100.0 - remaining, reset)
        };
        let summary = |windows: Vec<QuotaWindow>| -> Vec<String> {
            windows
                .iter()
                .map(|w| format!("{}={:.0}", w.id, (1.0 - w.used_fraction) * 100.0))
                .collect()
        };

        // 日额度更紧：横幅归日额度，周额度取缓存
        let cache = [
            cached("daily", 20.0, at(5, 18)),
            cached("weekly", 58.0, at(101, 18)),
        ];
        let merged = merge_devin_banner(85.0, at(5, 17), &cache, now);
        assert_eq!(summary(merged), ["daily=15", "weekly=58"]);

        // 周最后一天且周额度更紧（日额度未动用，缓存里没有日重置时间）：横幅归周额度
        let cache = [
            cached("daily", 100.0, None),
            cached("weekly", 12.0, at(5, 10)),
        ];
        let merged = merge_devin_banner(91.0, at(5, 0), &cache, now);
        assert_eq!(summary(merged), ["daily=100", "weekly=9"]);

        // 日/周同一时刻重置：横幅是缓存里用得更多的那个
        let cache = [
            cached("daily", 60.0, at(3, 0)),
            cached("weekly", 25.0, at(3, 0)),
        ];
        let merged = merge_devin_banner(80.0, at(3, 0), &cache, now);
        assert_eq!(summary(merged), ["daily=60", "weekly=20"]);

        // 无缓存且 1 天内重置：认不出日/周，如实标成当前额度
        let merged = merge_devin_banner(50.0, at(3, 0), &[], now);
        assert_eq!(summary(merged), ["current=50"]);
    }

    /// seat-management 接口响应：日/周两个窗口的实时剩余 + 重置时刻一次拿全
    /// （字段布局与 2026-09-28 实测响应一致）。
    #[test]
    fn devin_user_status_response_parses_both_windows() {
        let now = Utc::now();
        let mut plan_info = Vec::new();
        proto_put_str(&mut plan_info, 2, "Pro");
        let mut plan_status = Vec::new();
        proto_put_bytes(&mut plan_status, 1, &plan_info);
        let put_varint_field = |out: &mut Vec<u8>, field: u64, value: u64| {
            proto_put_varint(out, field << 3);
            proto_put_varint(out, value);
        };
        put_varint_field(&mut plan_status, 14, 11);
        put_varint_field(
            &mut plan_status,
            17,
            (now + chrono::Duration::hours(22)).timestamp() as u64,
        );
        put_varint_field(&mut plan_status, 15, 6);
        put_varint_field(
            &mut plan_status,
            18,
            (now + chrono::Duration::days(6)).timestamp() as u64,
        );
        let mut user_status = Vec::new();
        proto_put_str(&mut user_status, 7, "h68886@gmail.com");
        proto_put_bytes(&mut user_status, 13, &plan_status);
        let mut response = Vec::new();
        proto_put_bytes(&mut response, 1, &user_status);

        let report = parse_devin_response(&response, None);
        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(report.plan.as_deref(), Some("Pro"));
        assert_eq!(report.identity.as_deref(), Some("h68886@gmail.com"));
        let rows: Vec<(&str, f64, bool)> = report
            .windows
            .iter()
            .map(|window| {
                (
                    window.id.as_str(),
                    (1.0 - window.used_fraction) * 100.0,
                    window.reset_at.is_some(),
                )
            })
            .collect();
        assert_eq!(rows.len(), 2);
        for (window, id, expected) in [(rows[0], "daily", 11.0), (rows[1], "weekly", 6.0)] {
            assert_eq!(window.0, id);
            assert!(window.2, "{id} 应带重置时间");
            assert!(
                (window.1 - expected).abs() < 0.01,
                "{id} 剩余 {word}%, 期望 {expected}%",
                word = window.1
            );
        }
    }
}
