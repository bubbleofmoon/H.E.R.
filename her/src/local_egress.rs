//! Unconditional loopback-only egress enforcement for offline Playbook evaluation over real
//! `Eval set` inputs (Track 11 #534, ADR 0013).
//!
//! Enforced unconditionally in BOTH production and tests:
//! - Accepts strictly `http://127.0.0.1:<port>`, `http://[::1]:<port>`, or `http://localhost:<port>`
//!   (with optional clean path prefix).
//! - Refuses `https://`, remote hosts, non-loopback private IPs (`10.*`, `192.168.*`, `172.16.*`),
//!   unspecified addresses (`0.0.0.0`, `[::]`), link-local metadata IPs (`169.254.*`), and URLs
//!   with userinfo, queries, fragments, or path-traversal segments.
//! - Provides dedicated `reqwest::Client` / `genai::Client` configured with `.no_proxy()` and an
//!   unconditional `LoopbackOnlyResolver` so real `Eval set` payloads cannot leak via proxy env vars
//!   or DNS rebinding.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};

/// Unconditionally validates that `url` targets a strict loopback HTTP origin
/// (`http://127.0.0.1:<port>`, `http://[::1]:<port>`, or `http://localhost:<port>`) with optional
/// clean path segments. Enforced identically in production and tests.
pub(crate) fn ensure_loopback_only_endpoint(url: &str) -> Result<(), String> {
    if url.is_empty()
        || url.trim() != url
        || url
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
    {
        return Err("local egress endpoint must be a clean http:// loopback URL".to_string());
    }
    let after_scheme = url
        .strip_prefix("http://")
        .ok_or_else(|| "local egress endpoint must use http:// (https and remote schemes are blocked)".to_string())?;
    let parsed = url::Url::parse(url)
        .map_err(|_| "local egress endpoint is not a valid URL".to_string())?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("local egress endpoint must not contain credentials, query, or fragment".to_string());
    }
    let raw_path = after_scheme.find('/').map(|idx| &after_scheme[idx..]);
    let authority = &after_scheme[..after_scheme.len() - raw_path.map_or(0, str::len)];
    if authority.is_empty()
        || authority.chars().any(|ch| {
            matches!(ch, '/' | '?' | '#' | '@' | '\\')
                || ch.is_ascii_control()
                || ch.is_ascii_whitespace()
        })
        || authority.ends_with(':')
    {
        return Err("local egress endpoint authority is invalid".to_string());
    }
    if let Some(path) = raw_path {
        if path.contains("//") {
            return Err("local egress endpoint path must not contain empty segments".to_string());
        }
        let lower = path.to_ascii_lowercase();
        if lower.contains("%2f") || lower.contains("%5c") {
            return Err("local egress endpoint path must not contain encoded slashes".to_string());
        }
        let inner = path.strip_prefix('/').unwrap_or(path);
        let inner = inner.strip_suffix('/').unwrap_or(inner);
        if !inner.is_empty()
            && inner.split('/').any(|seg| {
                seg.is_empty()
                    || seg == "."
                    || seg == ".."
                    || seg.eq_ignore_ascii_case("%2e")
                    || seg.eq_ignore_ascii_case("%2e%2e")
                    || seg.eq_ignore_ascii_case(".%2e")
                    || seg.eq_ignore_ascii_case("%2e.")
            })
        {
            return Err("local egress endpoint path must not contain dot segments".to_string());
        }
    }

    let (host_str, port_str) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| "local egress endpoint has an invalid IPv6 authority".to_string())?;
        let port = tail
            .strip_prefix(':')
            .ok_or_else(|| "local egress endpoint requires an explicit :<port>".to_string())?;
        let v6 = host
            .parse::<Ipv6Addr>()
            .map_err(|_| "local egress endpoint IPv6 host must be [::1]".to_string())?;
        if v6 != Ipv6Addr::LOCALHOST {
            return Err("local egress endpoint IPv6 host must be strictly [::1]".to_string());
        }
        (host, port)
    } else {
        let (host, port) = authority
            .rsplit_once(':')
            .ok_or_else(|| "local egress endpoint requires an explicit :<port>".to_string())?;
        let allowed_host = host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost");
        if !allowed_host {
            return Err(format!(
                "local egress endpoint host '{host}' blocked: only 127.0.0.1, [::1], or localhost allowed"
            ));
        }
        (host, port)
    };
    let _ = host_str;
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("local egress endpoint requires a numeric non-zero port".to_string());
    }
    let port = port_str
        .parse::<u16>()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| "local egress endpoint port must be between 1 and 65535".to_string())?;
    let _ = port;
    Ok(())
}

/// DNS resolver that unconditionally refuses every host except `localhost`, `127.0.0.1`, and `::1`.
pub(crate) struct LoopbackOnlyResolver;

impl reqwest::dns::Resolve for LoopbackOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().trim_end_matches('.');
        if host.eq_ignore_ascii_case("localhost") {
            let addrs: reqwest::dns::Addrs = Box::new(
                [
                    SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                    SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
                ]
                .into_iter(),
            );
            return Box::pin(std::future::ready(Ok(addrs)));
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            if ip == IpAddr::V4(Ipv4Addr::LOCALHOST) || ip == IpAddr::V6(Ipv6Addr::LOCALHOST) {
                let addrs: reqwest::dns::Addrs =
                    Box::new(std::iter::once(SocketAddr::new(ip, 0)));
                return Box::pin(std::future::ready(Ok(addrs)));
            }
        }
        let err: Box<dyn std::error::Error + Send + Sync> =
            format!("non-loopback host blocked by local_egress: {host}").into();
        Box::pin(std::future::ready(Err(err)))
    }
}

/// Returns a dedicated process-wide `reqwest::Client` configured with `.redirect(Policy::none())`,
/// `.no_proxy()`, and unconditional `LoopbackOnlyResolver`.
pub(crate) fn loopback_reqwest_client() -> Result<reqwest::Client, &'static str> {
    static REQWEST_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = REQWEST_CLIENT.get() {
        return Ok(client.clone());
    }
    let built = genai::WebConfig::default()
        .apply_to_builder(reqwest::Client::builder())
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(Arc::new(LoopbackOnlyResolver))
        .build()
        .map_err(|_| "local egress reqwest client is unavailable")?;
    let _ = REQWEST_CLIENT.set(built.clone());
    Ok(REQWEST_CLIENT.get().cloned().unwrap_or(built))
}

/// Returns a dedicated process-wide `genai::Client` backed by `loopback_reqwest_client()`.
pub(crate) fn loopback_genai_client() -> Result<genai::Client, &'static str> {
    static GENAI_CLIENT: OnceLock<genai::Client> = OnceLock::new();
    if let Some(client) = GENAI_CLIENT.get() {
        return Ok(client.clone());
    }
    let web_client = loopback_reqwest_client()?;
    let built = genai::Client::builder()
        .with_reqwest(web_client)
        .build()
        .map_err(|_| "local egress genai client is unavailable")?;
    let _ = GENAI_CLIENT.set(built.clone());
    Ok(GENAI_CLIENT.get().cloned().unwrap_or(built))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::dns::Resolve;

    #[test]
    fn ensure_loopback_only_endpoint_accepts_strict_loopback_origins() {
        for valid in [
            "http://127.0.0.1:8080",
            "http://127.0.0.1:80",
            "http://127.0.0.1:11434/v1",
            "http://127.0.0.1:11434/v1/",
            "http://[::1]:8080",
            "http://[::1]:11434/v1/",
            "http://localhost:8080",
            "http://localhost:11434/v1",
            "http://LOCALHOST:11434/v1/",
        ] {
            assert!(
                ensure_loopback_only_endpoint(valid).is_ok(),
                "expected strict loopback endpoint to be accepted: {valid}"
            );
        }
    }

    #[test]
    fn ensure_loopback_only_endpoint_refuses_https_remote_and_private_ips() {
        for invalid in [
            "",
            "https://127.0.0.1:8080",
            "https://localhost:8080",
            "https://[::1]:8080",
            "https://api.openai.com/v1",
            "https://api.deepseek.com/v1",
            "http://api.openai.com:80/v1",
            "http://example.com:8080",
            "http://127.0.0.1",
            "http://localhost",
            "http://[::1]",
            "http://127.0.0.1:0",
            "http://127.0.0.2:8080",
            "http://10.0.0.1:8080",
            "http://192.168.1.50:8080",
            "http://172.16.0.1:8080",
            "http://169.254.169.254:80",
            "http://0.0.0.0:8080",
            "http://[::]:8080",
            "http://[fe80::1]:8080",
            "http://user:pass@127.0.0.1:8080",
            "http://127.0.0.1:8080?next=https://evil.test",
            "http://127.0.0.1:8080#frag",
            "http://127.0.0.1:8080/../v1",
            "http://127.0.0.1:8080//v1",
            "http://127.0.0.1:8080/%2e/v1",
        ] {
            assert!(
                ensure_loopback_only_endpoint(invalid).is_err(),
                "expected non-loopback or malformed endpoint to be refused: {invalid}"
            );
        }
    }

    #[test]
    fn loopback_resolver_and_clients_block_non_loopback_hosts() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let resolver = LoopbackOnlyResolver;
            let local_name: reqwest::dns::Name = "localhost".parse().unwrap();
            let resolved: Vec<SocketAddr> = resolver.resolve(local_name).await.unwrap().collect();
            assert!(!resolved.is_empty());
            assert!(resolved.iter().all(|addr| addr.ip().is_loopback()));

            for bad in ["api.example.com", "10.0.0.5", "192.168.1.2", "127.0.0.2"] {
                let name: reqwest::dns::Name = bad.parse().unwrap();
                assert!(
                    resolver.resolve(name).await.is_err(),
                    "resolver must refuse {bad}"
                );
            }

            let client = loopback_reqwest_client().unwrap();
            let err = client
                .get("http://api.example.com:8080/v1/models")
                .send()
                .await
                .unwrap_err();
            let msg = format!("{err:?}");
            assert!(
                msg.contains("loopback") || msg.contains("blocked") || err.is_connect(),
                "unexpected error: {msg}"
            );
            assert!(loopback_genai_client().is_ok());
        });
    }
}
