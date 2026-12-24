//! Windows 桌面启动没有终端里的代理变量。仅为 Codex 补读当前用户的手动代理，
//! 不给共享客户端开启全局 system-proxy，也不修改进程环境变量。

use super::super::http_client_builder;

#[cfg(windows)]
pub(super) fn system_client() -> Result<Option<reqwest::Client>, &'static str> {
    // Windows 环境变量名不区分大小写。显式配置交回共享客户端，保留 reqwest
    // 原有的环境代理、认证和 NO_PROXY 语义。HTTP_PROXY 不用于 HTTPS 请求。
    let explicit = explicit_proxy().is_some();
    let no_proxy = std::env::var("NO_PROXY").unwrap_or_default();
    client_for(explicit, &no_proxy, current_user_proxy)
}

#[cfg(windows)]
fn explicit_proxy() -> Option<String> {
    ["HTTPS_PROXY", "ALL_PROXY"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|v| !v.is_empty()))
}

/// OMP 续期使用 auth.openai.com，与额度请求的目标不同，需单独判断代理例外。
#[cfg(windows)]
pub(in crate::fetch) fn omp_proxy_port() -> Option<u16> {
    let (servers, bypass) = match explicit_proxy() {
        Some(proxy) => (proxy, String::new()),
        None => current_user_proxy()?,
    };
    let no_proxy = std::env::var("NO_PROXY").unwrap_or_default();
    local_http_port(https_server(&servers)?, &bypass, &no_proxy)
}

/// 只传本机 HTTP 代理的端口，不把原始代理地址、用户名或密码带进 WSL 命令行。
fn local_http_port(server: &str, bypass: &str, no_proxy: &str) -> Option<u16> {
    const AUTH_HOST: &str = "auth.openai.com";
    for rule in bypass
        .split(|c: char| c == ';' || c.is_whitespace())
        .chain(no_proxy.split(','))
    {
        let rule = rule.trim().to_ascii_lowercase();
        let rule = rule.strip_suffix(":443").unwrap_or(&rule);
        let domain = rule.trim_start_matches("*.").trim_start_matches('.');
        if rule == "*"
            || AUTH_HOST == domain
            || AUTH_HOST
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
        {
            return None;
        }
    }
    let url = if server.contains("://") {
        reqwest::Url::parse(server)
    } else {
        reqwest::Url::parse(&format!("http://{server}"))
    }
    .ok()?;
    if url.scheme() != "http"
        || !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    url.port_or_known_default().filter(|&port| port != 0)
}

/// None 复用原客户端：没有系统代理时仍走默认路由（包括家庭软路由）。
/// 每次实际查询重新读取设置，代理启停或换端口无需重启挂件。
fn client_for(
    explicit: bool,
    no_proxy: &str,
    settings: impl FnOnce() -> Option<(String, String)>,
) -> Result<Option<reqwest::Client>, &'static str> {
    if explicit {
        return Ok(None);
    }
    let Some((servers, bypass)) = settings() else {
        return Ok(None);
    };
    let Some(server) = https_server(&servers) else {
        return Ok(None);
    };
    // Windows 的 https= 指的是目标协议；代理本身通常是 HTTP CONNECT。
    let exclusions = bypass
        .split(|c: char| c == ';' || c.is_whitespace())
        .filter(|host| !host.is_empty() && !host.eq_ignore_ascii_case("<local>"))
        .map(|host| host.strip_prefix("*.").unwrap_or(host))
        .chain(std::iter::once(no_proxy))
        .collect::<Vec<_>>()
        .join(",");
    let proxy = reqwest::Proxy::https(server)
        .map_err(|_| "Codex 系统代理地址无效")?
        .no_proxy(reqwest::NoProxy::from_string(&exclusions));
    // 已配置代理却连接失败时不擅自绕过它直连，也不把代理地址写进错误信息。
    http_client_builder()
        .proxy(proxy)
        .build()
        .map(Some)
        .map_err(|_| "Codex 系统代理初始化失败")
}

/// 支持统一的 host:port 以及 http=...;https=... 分协议配置。
fn https_server(servers: &str) -> Option<&str> {
    let mut common = None;
    for entry in servers.split(|c: char| c == ';' || c.is_whitespace()) {
        match entry.split_once('=') {
            Some((scheme, server)) if scheme.eq_ignore_ascii_case("https") => {
                return (!server.is_empty()).then_some(server);
            }
            None if !entry.is_empty() && common.is_none() => common = Some(entry),
            _ => {}
        }
    }
    common
}

/// 只读取生效的手动代理；不启动脚本、不执行 PAC，也不探测任何本地端口。
#[cfg(windows)]
fn current_user_proxy() -> Option<(String, String)> {
    #[repr(C)]
    #[derive(Default)]
    struct Config {
        auto_detect: i32,
        auto_config_url: *mut u16,
        proxy: *mut u16,
        bypass: *mut u16,
    }
    #[link(name = "winhttp")]
    extern "system" {
        fn WinHttpGetIEProxyConfigForCurrentUser(config: *mut Config) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn lstrlenW(text: *const u16) -> i32;
        fn GlobalFree(ptr: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }

    let mut config = Config::default();
    // SAFETY: WinHTTP 成功时返回空指针或以 NUL 结尾的 UTF-16 字符串，
    // 先复制，再用 GlobalFree 逐一释放，包括未使用的自动配置 URL。
    unsafe {
        if WinHttpGetIEProxyConfigForCurrentUser(&mut config) == 0 {
            return None;
        }
        let copy = |ptr: *const u16| {
            if ptr.is_null() {
                String::new()
            } else {
                String::from_utf16_lossy(std::slice::from_raw_parts(ptr, lstrlenW(ptr) as usize))
            }
        };
        let server = copy(config.proxy);
        let bypass = copy(config.bypass);
        for ptr in [config.auto_config_url, config.proxy, config.bypass] {
            if !ptr.is_null() {
                GlobalFree(ptr.cast());
            }
        }
        (!server.is_empty()).then_some((server, bypass))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_router_and_explicit_environment_keep_the_existing_client() {
        assert!(client_for(false, "", || None).unwrap().is_none());
        let http_only = || Some(("http=proxy:8080".into(), String::new()));
        assert!(client_for(false, "", http_only).unwrap().is_none());
        assert!(
            client_for(true, "", || panic!("explicit proxy takes precedence"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn refresh_only_forwards_an_unauthenticated_loopback_http_port() {
        for server in ["127.0.0.1:9001", "http://localhost:9001/", "[::1]:9001"] {
            assert_eq!(
                local_http_port(server, "<local>;*.example.org", ""),
                Some(9001)
            );
        }
        for server in [
            "proxy.example.org:9001",
            "https://localhost:9001",
            "socks5://localhost:9001",
            "http://test@localhost:9001",
            "localhost:0",
            "localhost:1234/path",
        ] {
            assert_eq!(local_http_port(server, "", ""), None);
        }
    }

    #[test]
    fn refresh_honors_auth_host_exclusions_independently_of_chatgpt() {
        let proxy = "localhost:9002";
        for rule in ["*", "*.openai.com", ".openai.com", "AUTH.OPENAI.COM:443"] {
            assert_eq!(local_http_port(proxy, &format!("<local>;{rule}"), ""), None);
            assert_eq!(
                local_http_port(proxy, "", &format!("localhost,{rule}")),
                None
            );
        }
        assert_eq!(local_http_port(proxy, "chatgpt.com", "ai.com"), Some(9002));
    }

    #[test]
    fn accepts_shared_and_protocol_specific_windows_proxies() {
        assert_eq!(https_server(" 127.0.0.1:9001 "), Some("127.0.0.1:9001"));
        assert_eq!(
            https_server("http=localhost:9001; HTTPS=localhost:9002"),
            Some("localhost:9002")
        );
        assert_eq!(https_server("http://[::1]:9998"), Some("http://[::1]:9998"));
        assert_eq!(https_server("socks=127.0.0.1:1080"), None);
        assert_eq!(https_server(" ; "), None);
    }

    // 目标和模拟代理均在同一个临时回环端口。代理路径先发 CONNECT，直连先发 TLS 握手。
    // 不接触真实凭据、外网或用户的代理设置。
    #[tokio::test]
    async fn windows_proxy_tunnels_https_and_respects_both_exclusion_lists() {
        let direct = http_client_builder().no_proxy().build().unwrap();
        for (bypass, no_proxy, tunnel) in [
            (None, "", false), // 家庭软路由：没有 Windows 代理，客户端直接发 TLS。
            (Some("<local>;*.example.org"), "", true),
            (Some("<local>;127.0.0.1"), "", false),
            (Some("localhost"), "127.0.0.1", false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let settings = || bypass.map(|list| (addr.to_string(), list.to_string()));
            let client = client_for(false, no_proxy, settings)
                .unwrap()
                .unwrap_or_else(|| direct.clone());
            let request =
                tokio::spawn(async move { client.get(format!("https://{addr}/")).send().await });
            let first = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut byte = [0; 1];
                assert_eq!(stream.peek(&mut byte).await.unwrap(), 1);
                byte[0]
            })
            .await
            .unwrap();
            request.abort();
            assert_eq!(first, if tunnel { b'C' } else { 0x16 });
        }
    }
}
