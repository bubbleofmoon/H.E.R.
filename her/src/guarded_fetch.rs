//! Unified guarded HTTP fetch seam (`DnsResolver`, `HttpTransfer`, and hardened `curl` adapter).
//!
//! All trust decisions stay in Rust: URL syntax/scheme/credentials, pre-DNS `.localhost`/`.local`
//! checks, DNS resolution (with timeout), public-IP validation (matching the frozen JS `isPrivateIp`
//! policy), redirect revalidation, byte/character caps, and overall time budgets.
//!
//! The production transport runs the platform `curl` (`curl.exe` on Windows, `curl` elsewhere)
//! hidden (`command_without_console`), with `-q` as the first argument, cleared config/proxy
//! environment variables, `--noproxy *`, `--max-redirs 0`, bracketed IPv6 `--resolve` pinning,
//! `-K -` stdin configuration (so URLs, headers, and API keys never appear on the command line),
//! `ChildGuard` kill-on-drop, and Linux `PR_SET_PDEATHSIG`.

use std::io::{Read, Write};
use std::net::{IpAddr, ToSocketAddrs};
use std::process::Stdio;
use std::time::{Duration, Instant};

use url::Url;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const DNS_TIMEOUT: Duration = Duration::from_secs(5);

/// Environment variables that point curl at a config file (`curlrc`) or proxy; cleared on every
/// curl invocation.
pub(crate) const CURL_ENV_CLEARED: [&str; 13] = [
    "CURL_HOME",
    "XDG_CONFIG_HOME",
    "HOME",
    "APPDATA",
    "USERPROFILE",
    "http_proxy",
    "HTTP_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
];

/// Host and scheme admission policy for a guarded fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchPolicy {
    /// Media, voice, and auxiliary `web_fetch`: HTTP or HTTPS, no credentials, no `localhost`/
    /// `.localhost`/`.local`, and only public unicast IP addresses.
    PublicHttpOrHttps,
    /// Release feeds and signed assets (`release.rs`, SnowLuma upgrades): HTTPS to public hosts,
    /// or HTTP/HTTPS to a loopback fixture (`127.0.0.1`, `[::1]`, `localhost`) when the initial URL
    /// is loopback; no credentials or fragment. A public initial URL can never redirect to loopback,
    /// private IPs, or plain HTTP.
    ReleaseHttpsOrLoopbackFixture,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TransferError {
    Timeout,
    Interrupted,
    Other(String),
}

pub(crate) struct Head {
    pub status: u16,
    pub location: Option<String>,
}

pub(crate) enum Flow {
    Continue,
    /// Stop reading early on purpose (not an error, e.g. redirect head or character cap reached).
    Stop,
    /// Abort reading with an explicit error (e.g. response exceeds byte cap or disallowed redirect).
    Abort(String),
}

pub(crate) struct TransferRequest<'a> {
    pub url: &'a Url,
    pub pin: IpAddr,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub budget: Duration,
    pub connect_timeout: Option<Duration>,
    pub max_filesize: Option<usize>,
}

/// Hostname resolution seam: production uses `SystemDnsResolver`, tests inject fixed tables.
pub(crate) trait DnsResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String>;

    fn resolve_within(
        &self,
        host: &str,
        port: u16,
        max_wait: Duration,
    ) -> Result<Vec<IpAddr>, String> {
        let _ = max_wait;
        self.resolve(host, port)
    }
}

/// Monotonic clock seam: production uses `SystemClock`, tests inject deterministic clocks.
pub(crate) trait Clock {
    fn now(&self) -> Instant;
}

pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Single-hop HTTP transfer seam: production uses `CurlTransfer`, tests inject scripted doubles.
pub(crate) trait HttpTransfer {
    fn transfer(
        &self,
        request: &TransferRequest<'_>,
        on_head: &mut dyn FnMut(&Head) -> Flow,
        on_body: &mut dyn FnMut(&[u8]) -> Flow,
    ) -> Result<(Head, bool), TransferError>;
}

pub(crate) struct SystemDnsResolver;

impl DnsResolver for SystemDnsResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
        system_resolve(host, port)
    }

    fn resolve_within(
        &self,
        host: &str,
        port: u16,
        max_wait: Duration,
    ) -> Result<Vec<IpAddr>, String> {
        system_resolve_within(host, port, max_wait)
    }
}

pub(crate) struct CurlTransfer;

impl HttpTransfer for CurlTransfer {
    fn transfer(
        &self,
        request: &TransferRequest<'_>,
        on_head: &mut dyn FnMut(&Head) -> Flow,
        on_body: &mut dyn FnMut(&[u8]) -> Flow,
    ) -> Result<(Head, bool), TransferError> {
        run_transfer(request, on_head, on_body)
    }
}

pub(crate) struct FnResolver<F>(pub F);

impl<F> DnsResolver for FnResolver<F>
where
    F: Fn(&str, u16) -> Result<Vec<IpAddr>, String>,
{
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
        (self.0)(host, port)
    }
}

pub(crate) struct FnBoundedResolver<F>(pub F);

impl<F> DnsResolver for FnBoundedResolver<F>
where
    F: Fn(&str, u16, Duration) -> Result<Vec<IpAddr>, String>,
{
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
        (self.0)(host, port, DNS_TIMEOUT)
    }

    fn resolve_within(
        &self,
        host: &str,
        port: u16,
        max_wait: Duration,
    ) -> Result<Vec<IpAddr>, String> {
        (self.0)(host, port, max_wait)
    }
}

pub(crate) struct FnTransfer<F>(pub F);

impl<F> HttpTransfer for FnTransfer<F>
where
    F: Fn(
        &TransferRequest<'_>,
        &mut dyn FnMut(&Head) -> Flow,
        &mut dyn FnMut(&[u8]) -> Flow,
    ) -> Result<(Head, bool), TransferError>,
{
    fn transfer(
        &self,
        request: &TransferRequest<'_>,
        on_head: &mut dyn FnMut(&Head) -> Flow,
        on_body: &mut dyn FnMut(&[u8]) -> Flow,
    ) -> Result<(Head, bool), TransferError> {
        (self.0)(request, on_head, on_body)
    }
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Returns true when tests or parity fixtures require blocking all non-loopback network targets.
pub(crate) fn block_public_hosts() -> bool {
    cfg!(test) || cfg!(feature = "parity-clock") || env_truthy("HER_TEST_BLOCK_PUBLIC_HOSTS")
}

#[cfg(any(test, feature = "parity-clock"))]
fn validate_fake_curl_path(
    path: &std::path::Path,
    temp_root: &std::path::Path,
) -> Option<std::path::PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || crate::guarded_file::is_link(&meta) {
        return None;
    }
    let parent = path.parent()?;
    if !crate::guarded_file::is_plain_directory(parent) {
        return None;
    }
    let canonical_temp = std::fs::canonicalize(temp_root).ok()?;
    let canonical_path = std::fs::canonicalize(path).ok()?;
    if !canonical_path.starts_with(&canonical_temp) {
        return None;
    }
    Some(canonical_path)
}

#[cfg(any(test, feature = "parity-clock"))]
fn fake_curl_program() -> Option<std::path::PathBuf> {
    let raw = std::env::var_os("HER_TEST_FAKE_CURL")?;
    if raw.is_empty() {
        return None;
    }
    validate_fake_curl_path(std::path::Path::new(&raw), &std::env::temp_dir())
}

#[cfg(not(any(test, feature = "parity-clock")))]
fn fake_curl_program() -> Option<std::path::PathBuf> {
    None
}

// ----- address policy (JS isPrivateIp / resolveSafeAddresses) --------------------------------------------------------

fn is_private_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 10
        || a == 127
        || a == 0
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 100 && (64..=127).contains(&b))
        || (a == 198 && (18..=19).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || a >= 224
}

fn ipv4_from_segments(hi: u16, lo: u16) -> std::net::Ipv4Addr {
    std::net::Ipv4Addr::from(((hi as u32) << 16) | (lo as u32))
}

fn embedded_ipv4(v6: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    let s = v6.segments();
    if s[0] == 0x2002 {
        return Some(ipv4_from_segments(s[1], s[2]));
    }
    match s {
        [0, 0, 0, 0, 0, 0xffff, hi, lo]
        | [0, 0, 0, 0, 0xffff, 0, hi, lo]
        | [0, 0, 0, 0, 0, 0, hi, lo]
        | [0x0064, 0xff9b, 0, 0, 0, 0, hi, lo] => Some(ipv4_from_segments(hi, lo)),
        _ => None,
    }
}

fn is_private_ipv6(v6: std::net::Ipv6Addr) -> bool {
    let s = v6.segments();
    if s == [0; 8]
        || s == [0, 0, 0, 0, 0, 0, 0, 1]
        || (s[0] & 0xfe00) == 0xfc00
        || (s[0] & 0xff80) == 0xfe80
        || (s[0] & 0xff00) == 0xff00
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001)
        || (s[0] == 0x2001 && matches!(s[1], 0x0db8 | 0x0002 | 0x0010 | 0x0020))
    {
        return true;
    }
    embedded_ipv4(v6).is_some_and(is_private_ipv4)
}

fn is_private_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_ipv4(v4),
        IpAddr::V6(v6) => is_private_ipv6(v6),
    }
}

/// JS `isPrivateIp`: anything that is not a valid public unicast literal is "private".
pub fn is_private_ip(ip: &str) -> bool {
    if let Some(inner) = ip.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner.contains('%')
            || inner
                .parse::<std::net::Ipv6Addr>()
                .map_or(true, is_private_ipv6);
    }
    if ip.contains('%') {
        return true;
    }
    ip.parse::<IpAddr>().map_or(true, is_private_addr)
}

pub fn ip_allowed(ip: IpAddr) -> bool {
    !is_private_addr(ip)
}

/// IPv4 first, the two families interleaved.
pub(crate) fn order_addresses(addresses: &[IpAddr]) -> Vec<IpAddr> {
    let v4: Vec<IpAddr> = addresses.iter().copied().filter(IpAddr::is_ipv4).collect();
    let v6: Vec<IpAddr> = addresses.iter().copied().filter(IpAddr::is_ipv6).collect();
    let mut out = Vec::new();
    for i in 0..v4.len().max(v6.len()) {
        out.extend(v4.get(i));
        out.extend(v6.get(i));
    }
    out
}

fn resolve_with_timeout(
    host: &str,
    max_wait: Duration,
    lookup: impl FnOnce() -> Result<Vec<IpAddr>, String> + Send + 'static,
) -> Result<Vec<IpAddr>, String> {
    let wait = max_wait.min(DNS_TIMEOUT);
    if wait.is_zero() {
        return Err(format!("操作超时(0ms)：DNS 解析 {host}"));
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let host_owned = host.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(lookup());
    });
    match rx.recv_timeout(wait) {
        Ok(result) => result,
        Err(_) => Err(format!(
            "操作超时({}ms)：DNS 解析 {host_owned}",
            wait.as_millis().max(1)
        )),
    }
}

// Incoming image resolution already owns a bounded blocking worker. The caller
// races its deadline independently. An OS lookup that cannot be cancelled must
// keep this slot until it returns, even when its answer is too late to use.
pub(crate) fn media_lookup_within(
    host: &str,
    max_wait: Duration,
    lookup: impl FnOnce() -> Result<Vec<IpAddr>, String>,
) -> Result<Vec<IpAddr>, String> {
    let wait = max_wait.min(DNS_TIMEOUT);
    let start = Instant::now();
    if !wait.is_zero() {
        let result = lookup();
        if start.elapsed() < wait {
            return result;
        }
    }
    Err(format!("操作超时({}ms)：DNS 解析 {host}", wait.as_millis()))
}

pub(crate) fn resolve_media(host: &str, port: u16, wait: Duration) -> Result<Vec<IpAddr>, String> {
    media_lookup_within(host, wait, || system_lookup(host, port))
}

pub(crate) fn system_resolve(host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
    system_resolve_within(host, port, DNS_TIMEOUT)
}

pub(crate) fn system_resolve_within(
    host: &str,
    port: u16,
    max_wait: Duration,
) -> Result<Vec<IpAddr>, String> {
    if max_wait.is_zero() {
        return Err(format!("操作超时(0ms)：DNS 解析 {host}"));
    }
    let lookup_host = host.to_string();
    resolve_with_timeout(host, max_wait, move || system_lookup(&lookup_host, port))
}

fn system_lookup(host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
    if block_public_hosts() && !is_loopback_host_str(&normalize_host(host)) {
        if fake_curl_program().is_some() {
            return Ok(vec![IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 1))]);
        }
        return Err(format!("public host blocked in tests: {host}"));
    }
    (host, port)
        .to_socket_addrs()
        .map(|addrs| addrs.map(|a| a.ip()).collect())
        .map_err(|e| e.to_string())
}

fn normalize_host(hostname: &str) -> String {
    let lowered = hostname.to_ascii_lowercase();
    let h = lowered.strip_prefix('[').unwrap_or(&lowered);
    let h = h.strip_suffix(']').unwrap_or(h);
    h.strip_suffix('.').unwrap_or(h).to_string()
}

fn is_local_name(h: &str) -> bool {
    h == "localhost" || h.ends_with(".localhost") || h.ends_with(".local")
}

fn is_loopback_host_str(h: &str) -> bool {
    h == "localhost" || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn resolve_public_addresses_within(
    hostname: &str,
    port: u16,
    resolver: &dyn DnsResolver,
    max_wait: Option<Duration>,
) -> Result<Vec<IpAddr>, String> {
    let h = normalize_host(hostname);
    if h.is_empty() {
        return Err("主机名为空".to_string());
    }
    if is_local_name(&h) {
        return Err("已拦截内网或本地地址".to_string());
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        if !ip_allowed(ip) {
            return Err("已拦截内网或本地地址".to_string());
        }
        return Ok(vec![ip]);
    }
    let addresses = match max_wait {
        Some(wait) => {
            if wait.is_zero() {
                return Err("请求超出时限".to_string());
            }
            resolver.resolve_within(&h, port, wait)
        }
        None => resolver.resolve(&h, port),
    }
    .map_err(|e| format!("域名解析失败：{e}"))?;
    if addresses.is_empty() {
        return Err("DNS 未返回任何记录".to_string());
    }
    if addresses.iter().any(|a| !ip_allowed(*a)) {
        return Err("解析结果命中私有或本地 IP，已拦截".to_string());
    }
    let ordered = order_addresses(&addresses);
    Ok(if ordered.is_empty() {
        vec![addresses[0]]
    } else {
        ordered
    })
}

#[cfg(test)]
pub(crate) fn resolve_public_addresses(hostname: &str, port: u16) -> Result<Vec<IpAddr>, String> {
    resolve_public_addresses_within(hostname, port, &SystemDnsResolver, None)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedHttpUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub rest: String,
}

fn has_empty_authority(trimmed: &str) -> bool {
    trimmed
        .split_once("://")
        .is_some_and(|(_, after)| after.starts_with('/'))
}

/// Parse an HTTP(S) URL without credentials and with a non-empty host.
pub(crate) fn parse_http_url_parts(raw: &str) -> Option<ParsedHttpUrl> {
    let trimmed = crate::aux_text::js_trim(raw);
    if has_empty_authority(trimmed) {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    let scheme = url.scheme().to_string();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str().filter(|h| !h.is_empty())?.to_string();
    let port = url.port_or_known_default()?;
    let rest = url[url::Position::BeforePath..].to_string();
    Some(ParsedHttpUrl {
        scheme,
        host,
        port,
        rest,
    })
}

/// Validate URL syntax and static host/IP rules (pre-DNS) according to `policy`.
/// Used by configuration validation (`release::validate_url`, `release::validate_registry_url`)
/// as well as before every network transfer.
pub(crate) fn validate_url_syntax(raw: &str, policy: FetchPolicy) -> Result<Url, String> {
    let trimmed = crate::aux_text::js_trim(raw);
    if has_empty_authority(trimmed) {
        return Err(match policy {
            FetchPolicy::ReleaseHttpsOrLoopbackFixture => "release URL is invalid".to_string(),
            FetchPolicy::PublicHttpOrHttps => "URL 无效".to_string(),
        });
    }
    let url = Url::parse(trimmed).map_err(|_| match policy {
        FetchPolicy::ReleaseHttpsOrLoopbackFixture => "release URL is invalid".to_string(),
        FetchPolicy::PublicHttpOrHttps => "URL 无效".to_string(),
    })?;
    match policy {
        FetchPolicy::PublicHttpOrHttps => {
            if url.scheme() != "http" && url.scheme() != "https" {
                return Err("仅允许 http/https".to_string());
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err("URL 不能包含凭据".to_string());
            }
            let host = url
                .host_str()
                .filter(|h| !h.is_empty())
                .ok_or_else(|| "主机名为空".to_string())?;
            let h = normalize_host(host);
            if is_local_name(&h) || (h.parse::<IpAddr>().is_ok() && is_private_ip(&h)) {
                return Err("已拦截内网或本地地址".to_string());
            }
        }
        FetchPolicy::ReleaseHttpsOrLoopbackFixture => {
            let host_raw = url.host_str().filter(|h| !h.is_empty());
            let loopback = host_raw.is_some_and(|h| is_loopback_host_str(&normalize_host(h)));
            if !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
                || !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
            {
                return Err(
                    "release URL requires HTTPS or a loopback HTTP fixture, without credentials or fragment"
                        .to_string(),
                );
            }
            let h = normalize_host(host_raw.unwrap_or(""));
            if !loopback
                && (is_local_name(&h) || (h.parse::<IpAddr>().is_ok() && is_private_ip(&h)))
            {
                return Err("release URL cannot target a private or local address".to_string());
            }
        }
    }
    Ok(url)
}

pub(crate) struct Validated {
    pub url: Url,
    pub addresses: Vec<IpAddr>,
    pub is_loopback: bool,
}

fn validate_and_resolve_within(
    raw: &str,
    policy: FetchPolicy,
    seen_non_loopback: bool,
    resolver: &dyn DnsResolver,
    max_wait: Option<Duration>,
    #[cfg(test)] allow_loopback_pin_for_test: bool,
) -> Result<Validated, String> {
    let url = validate_url_syntax(raw, policy)?;
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "主机名为空".to_string())?;
    let port = url.port_or_known_default().unwrap_or(80);
    let h = normalize_host(host);
    let is_loopback = is_loopback_host_str(&h);

    if policy == FetchPolicy::ReleaseHttpsOrLoopbackFixture && is_loopback {
        if seen_non_loopback {
            return Err("redirect to loopback address is refused".to_string());
        }
        let addresses = if let Ok(ip) = h.parse::<IpAddr>() {
            vec![ip]
        } else {
            // Host is literal "localhost": resolve and require every address to be loopback.
            let resolved = resolver
                .resolve(&h, port)
                .map_err(|e| format!("域名解析失败：{e}"))?;
            if resolved.is_empty() {
                return Err("DNS 未返回任何记录".to_string());
            }
            if resolved.iter().any(|ip| !ip.is_loopback()) {
                return Err("localhost resolved to a non-loopback address".to_string());
            }
            order_addresses(&resolved)
        };
        return Ok(Validated {
            url,
            addresses,
            is_loopback: true,
        });
    }

    // For non-loopback targets (and all PublicHttpOrHttps targets):
    if seen_non_loopback
        && policy == FetchPolicy::ReleaseHttpsOrLoopbackFixture
        && url.scheme() != "https"
    {
        return Err("release redirect must remain HTTPS".to_string());
    }

    #[cfg(test)]
    if allow_loopback_pin_for_test {
        let resolved = resolver
            .resolve(&h, port)
            .map_err(|e| format!("域名解析失败：{e}"))?;
        if resolved.is_empty() {
            return Err("DNS 未返回任何记录".to_string());
        }
        return Ok(Validated {
            url,
            addresses: order_addresses(&resolved),
            is_loopback: false,
        });
    }

    let addresses = resolve_public_addresses_within(host, port, resolver, max_wait)?;
    Ok(Validated {
        url,
        addresses,
        is_loopback: false,
    })
}

fn validate_fetch_url_within(
    raw: &str,
    resolver: &dyn DnsResolver,
    max_wait: Option<Duration>,
) -> Result<Validated, String> {
    validate_and_resolve_within(
        raw,
        FetchPolicy::PublicHttpOrHttps,
        false,
        resolver,
        max_wait,
        #[cfg(test)]
        false,
    )
}

// ----- hardened curl transport ---------------------------------------------------------------------------------------

/// The system curl: `curl.exe` on Windows, `curl` elsewhere.
pub(crate) fn curl_program() -> &'static str {
    curl_program_for(cfg!(windows))
}

pub(crate) fn curl_program_for(windows: bool) -> &'static str {
    if windows {
        "curl.exe"
    } else {
        "curl"
    }
}

fn config_quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0B}' => out.push_str("\\v"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn has_header_ctl(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

/// Build the hardened curl `Command` and its `-K -` stdin configuration payload.
/// `-q` is placed first and config/proxy env vars are cleared so no external `curlrc` or proxy
/// setting can override pinned resolution.
pub(crate) fn build_curl_command(
    transfer: &TransferRequest<'_>,
) -> Result<(std::process::Command, String), TransferError> {
    build_curl_command_with(transfer, std::ffi::OsStr::new(curl_program()))
}

fn build_curl_command_with(
    transfer: &TransferRequest<'_>,
    program: &std::ffi::OsStr,
) -> Result<(std::process::Command, String), TransferError> {
    if has_header_ctl(transfer.url.as_str()) {
        return Err(TransferError::Other("URL 包含非法控制字符".to_string()));
    }
    for (name, value) in &transfer.headers {
        if has_header_ctl(name) || has_header_ctl(value) {
            return Err(TransferError::Other("请求头包含非法控制字符".to_string()));
        }
    }
    if transfer.body.as_deref().is_some_and(|b| b.contains('\0')) {
        return Err(TransferError::Other("请求体包含非法控制字符".to_string()));
    }

    let max_secs = format!("{:.3}", transfer.budget.as_secs_f64().max(0.001));
    let connect_budget = transfer
        .connect_timeout
        .map_or(transfer.budget, |cap| transfer.budget.min(cap));
    let connect_secs = format!("{:.3}", connect_budget.as_secs_f64().max(0.001));
    let proto = if transfer.url.scheme() == "https" {
        "=https"
    } else {
        "=http"
    };

    let mut command = crate::subprocess::command_without_console(program);
    for name in CURL_ENV_CLEARED {
        command.env(name, "");
    }
    command.args([
        "-q",
        "-sS",
        "-i",
        "--globoff",
        "--max-redirs",
        "0",
        "--proto",
        proto,
        "--noproxy",
        "*",
        "--connect-timeout",
        &connect_secs,
        "--max-time",
        &max_secs,
    ]);
    if let Some(max_filesize) = transfer.max_filesize {
        command.args(["--max-filesize", &max_filesize.to_string()]);
    }
    if let Some(host) = transfer.url.host_str() {
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        if bare.parse::<IpAddr>().is_err() {
            let port = transfer.url.port_or_known_default().unwrap_or(80);
            let pin = match transfer.pin {
                IpAddr::V4(v4) => v4.to_string(),
                IpAddr::V6(v6) => format!("[{v6}]"),
            };
            command.args(["--resolve", &format!("{host}:{port}:{pin}")]);
        }
    }
    command
        .args(["-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut config = format!("url = {}\n", config_quote(transfer.url.as_str()));
    for (name, value) in &transfer.headers {
        config.push_str(&format!(
            "header = {}\n",
            config_quote(&format!("{name}: {value}"))
        ));
    }
    if let Some(body) = &transfer.body {
        config.push_str(&format!("data-raw = {}\n", config_quote(body)));
    }
    Ok((command, config))
}

fn spawn_curl(transfer: &TransferRequest<'_>) -> Result<ChildGuard, TransferError> {
    let fake_curl = if block_public_hosts() {
        fake_curl_program()
    } else {
        None
    };
    if block_public_hosts() && fake_curl.is_none() {
        let non_loopback_ip_url = match transfer.url.host() {
            Some(url::Host::Ipv4(ip)) => !ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => !ip.is_loopback(),
            Some(url::Host::Domain(_)) => false,
            None => true,
        };
        if !transfer.pin.is_loopback() || non_loopback_ip_url {
            return Err(TransferError::Other(
                "public host blocked in tests".to_string(),
            ));
        }
    }
    let (mut command, config) = match fake_curl.as_deref() {
        Some(program) => build_curl_command_with(transfer, program.as_os_str())?,
        None => build_curl_command(transfer)?,
    };
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let parent = unsafe { libc::getpid() };
        // SAFETY: only async-signal-safe prctl/getppid between fork and exec; the child dies with this parent.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(std::io::Error::other("parent exited before curl exec"));
                }
                Ok(())
            });
        }
    }
    let mut child = command
        .spawn()
        .map_err(|e| TransferError::Other(format!("调用 curl 失败：{e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(config.as_bytes());
    }
    Ok(ChildGuard(child))
}

fn parse_head(raw: &[u8]) -> Option<Head> {
    let text = String::from_utf8_lossy(raw);
    let mut lines = text.split("\r\n");
    let status = lines
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    let location = lines.find_map(|l| {
        let (name, value) = l.split_once(':')?;
        name.eq_ignore_ascii_case("location")
            .then(|| value.trim().to_string())
    });
    Some(Head { status, location })
}

enum ReadEnd {
    Stopped(Head),
    Aborted(String),
    Eof(Option<Head>),
}

fn read_response(
    stdout: &mut impl Read,
    on_head: &mut dyn FnMut(&Head) -> Flow,
    on_body: &mut dyn FnMut(&[u8]) -> Flow,
) -> ReadEnd {
    let mut pending: Vec<u8> = Vec::new();
    let mut head: Option<Head> = None;
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let n = match stdout.read(&mut chunk) {
            Ok(0) | Err(_) => return ReadEnd::Eof(head),
            Ok(n) => n,
        };
        if head.is_some() {
            match on_body(&chunk[..n]) {
                Flow::Continue => continue,
                Flow::Stop => return ReadEnd::Stopped(head.take().expect("head present")),
                Flow::Abort(message) => return ReadEnd::Aborted(message),
            }
        }
        pending.extend_from_slice(&chunk[..n]);
        while let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
            let Some(parsed) = parse_head(&pending[..end]) else {
                return ReadEnd::Aborted("响应头无法解析".to_string());
            };
            let rest = pending.split_off(end + 4);
            pending.clear();
            if (100..200).contains(&parsed.status) && parsed.status != 101 {
                pending = rest;
                continue;
            }
            match on_head(&parsed) {
                Flow::Continue => {}
                Flow::Stop => return ReadEnd::Stopped(parsed),
                Flow::Abort(message) => return ReadEnd::Aborted(message),
            }
            if !rest.is_empty() {
                match on_body(&rest) {
                    Flow::Continue => {}
                    Flow::Stop => return ReadEnd::Stopped(parsed),
                    Flow::Abort(message) => return ReadEnd::Aborted(message),
                }
            }
            head = Some(parsed);
            break;
        }
        if head.is_none() && pending.len() > MAX_HEADER_BYTES {
            return ReadEnd::Aborted("响应头过大".to_string());
        }
    }
}

pub(crate) fn run_transfer(
    transfer: &TransferRequest<'_>,
    on_head: &mut dyn FnMut(&Head) -> Flow,
    on_body: &mut dyn FnMut(&[u8]) -> Flow,
) -> Result<(Head, bool), TransferError> {
    let mut child = spawn_curl(transfer)?;
    let mut stdout = child
        .0
        .stdout
        .take()
        .ok_or_else(|| TransferError::Other("curl 无输出".to_string()))?;
    let mut stderr = child.0.stderr.take();
    let diagnostics = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(s) = stderr.as_mut() {
            let _ = Read::take(s, 8192).read_to_string(&mut text);
        }
        text
    });
    let outcome = read_response(&mut stdout, on_head, on_body);
    if !matches!(outcome, ReadEnd::Eof(_)) {
        let _ = child.0.kill();
    }
    drop(stdout);
    let code = child.0.wait().ok().and_then(|s| s.code());
    let diagnostics = diagnostics.join().unwrap_or_default();
    match outcome {
        ReadEnd::Stopped(head) => Ok((head, false)),
        ReadEnd::Aborted(message) => Err(TransferError::Other(message)),
        ReadEnd::Eof(Some(head)) if code == Some(0) => Ok((head, true)),
        ReadEnd::Eof(_) if code == Some(28) => Err(TransferError::Timeout),
        ReadEnd::Eof(Some(_)) if code == Some(63) => {
            Err(TransferError::Other("响应体超过大小上限".to_string()))
        }
        ReadEnd::Eof(Some(_)) => Err(TransferError::Interrupted),
        ReadEnd::Eof(None) => {
            if code == Some(63) {
                return Err(TransferError::Other("响应体超过大小上限".to_string()));
            }
            let text = diagnostics.trim().trim_start_matches("curl: ");
            Err(TransferError::Other(if text.is_empty() {
                "curl 无输出".to_string()
            } else {
                text.to_string()
            }))
        }
    }
}

// ----- guarded fetch orchestration -----------------------------------------------------------------------------------

pub(crate) fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Decode UTF-8 the way Node's `StringDecoder` does: invalid bytes become U+FFFD; an incomplete tail
/// is held back until more bytes arrive (`complete` flushes it as one U+FFFD).
pub(crate) fn decode_utf8(bytes: &[u8], complete: bool) -> String {
    let mut out = String::new();
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                out.push_str(text);
                return out;
            }
            Err(e) => {
                let (valid, after) = rest.split_at(e.valid_up_to());
                out.push_str(std::str::from_utf8(valid).unwrap_or(""));
                match e.error_len() {
                    Some(n) => {
                        out.push('\u{FFFD}');
                        rest = &after[n..];
                    }
                    None => {
                        if complete {
                            out.push('\u{FFFD}');
                        }
                        return out;
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum BudgetMode {
    PerHop {
        hop_timeout: Duration,
        attempt_cap: Option<Duration>,
    },
    Total {
        total_timeout: Duration,
        attempt_cap: Option<Duration>,
    },
    Deadline {
        deadline: Instant,
        attempt_cap: Option<Duration>,
    },
}

impl BudgetMode {
    fn hop(self, start: Instant, now: Instant) -> Result<(Instant, Option<Duration>), String> {
        let (end, bound_dns) = match self {
            Self::Total { total_timeout, .. } => (start + total_timeout, false),
            Self::Deadline { deadline, .. } => (deadline, true),
            Self::PerHop { hop_timeout, .. } => return Ok((now + hop_timeout, None)),
        };
        if end <= now {
            return Err("请求超出时限".to_string());
        }
        Ok((end, bound_dns.then_some(end - now)))
    }
}

pub(crate) type BodyAccept = (fn(&[u8]) -> bool, &'static str);

pub(crate) struct FetchOptions {
    pub policy: FetchPolicy,
    pub max_bytes: usize,
    pub max_redirects: usize,
    pub budget: BudgetMode,
    pub connect_timeout: Option<Duration>,
    pub max_addresses: usize,
    pub min_remaining: Duration,
    pub headers: Vec<(String, String)>,
    pub strip_fragment_on_redirect: bool,
    pub pass_max_filesize: bool,
    pub accept: Option<BodyAccept>,
    #[cfg(test)]
    pub allow_loopback_pin_for_test: bool,
}

pub(crate) struct TextFetchOptions {
    pub max_chars: usize,
    pub headers: Vec<(String, String)>,
    pub budget: BudgetMode,
    pub min_remaining: Duration,
    pub max_addresses: usize,
    pub max_redirects: usize,
}

pub(crate) struct BytesOutcome {
    pub bytes: Vec<u8>,
    pub url: String,
}

pub(crate) struct TextOutcome {
    pub url: String,
    pub status: u16,
    pub body: String,
    pub truncated: bool,
}

fn attempt_budget(
    mode: BudgetMode,
    hop_deadline: Instant,
    attempts_total: usize,
    min_remaining: Duration,
    now: Instant,
) -> Option<Duration> {
    let remaining = hop_deadline.saturating_duration_since(now);
    if remaining <= min_remaining || remaining.is_zero() {
        return None;
    }
    let attempt_cap = match mode {
        BudgetMode::PerHop { attempt_cap, .. }
        | BudgetMode::Total { attempt_cap, .. }
        | BudgetMode::Deadline { attempt_cap, .. } => attempt_cap,
    };
    let budget = match attempt_cap {
        Some(cap) if attempts_total > 1 => remaining.min(cap),
        _ => match mode {
            BudgetMode::PerHop { hop_timeout, .. } => remaining.min(hop_timeout),
            BudgetMode::Total { .. } | BudgetMode::Deadline { .. } => remaining,
        },
    };
    (!budget.is_zero()).then_some(budget)
}

fn bare_host(url: &Url) -> String {
    url.host_str()
        .unwrap_or("")
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string()
}

fn format_attempts_error(last_error: Option<String>, host: &str, attempts: usize) -> String {
    let mut err = last_error.unwrap_or_else(|| format!("请求失败：{host}"));
    if attempts > 1 && !err.is_empty() {
        err = format!("{err}（已尝试 {attempts} 个地址）");
    }
    err
}

fn transfer_error_message(error: &TransferError, host: &str) -> String {
    match error {
        TransferError::Timeout => format!("请求超时：{host}"),
        TransferError::Interrupted => "响应体读取中断".to_string(),
        TransferError::Other(message) => message.clone(),
    }
}

pub(crate) fn fetch_bytes_with(
    raw_url: &str,
    options: &FetchOptions,
    resolver: &dyn DnsResolver,
    transfer: &dyn HttpTransfer,
) -> Result<BytesOutcome, String> {
    fetch_bytes_with_clock(raw_url, options, resolver, transfer, &SystemClock, &|| false)
}

pub(crate) fn fetch_bytes_with_clock(
    raw_url: &str,
    options: &FetchOptions,
    resolver: &dyn DnsResolver,
    transfer: &dyn HttpTransfer,
    clock: &dyn Clock,
    cancelled: &dyn Fn() -> bool,
) -> Result<BytesOutcome, String> {
    enum BytesHopOutcome {
        Response(u16, Vec<u8>),
        Redirect(u16, String),
    }

    let check = || {
        if cancelled() {
            return Err("请求已取消".to_string());
        }
        if matches!(options.budget, BudgetMode::Deadline { deadline, .. } if clock.now() >= deadline) {
            return Err("请求超出时限".to_string());
        }
        Ok(())
    };
    let overall_start = clock.now();
    let mut current = raw_url.trim().to_string();
    let mut seen_non_loopback = false;

    for hop in 0..=options.max_redirects {
        check()?;
        let (hop_deadline, dns_limit) = options.budget.hop(overall_start, clock.now())?;
        let validated = validate_and_resolve_within(
            &current,
            options.policy,
            seen_non_loopback,
            resolver,
            dns_limit,
            #[cfg(test)]
            options.allow_loopback_pin_for_test,
        )?;
        seen_non_loopback |= !validated.is_loopback;
        let host = bare_host(&validated.url);
        let attempts = validated.addresses.len().min(options.max_addresses);
        let mut last_error: Option<String> = None;
        let mut hop_result: Option<Result<BytesHopOutcome, String>> = None;

        for pin in validated.addresses.iter().take(attempts) {
            check()?;
            let Some(budget) = attempt_budget(
                options.budget,
                hop_deadline,
                validated.addresses.len(),
                options.min_remaining,
                clock.now(),
            ) else {
                break;
            };
            let req = TransferRequest {
                url: &validated.url,
                pin: *pin,
                headers: options.headers.clone(),
                body: None,
                budget,
                connect_timeout: options.connect_timeout,
                max_filesize: options.pass_max_filesize.then_some(options.max_bytes),
            };
            let mut redirect: Option<(u16, String)> = None;
            let mut body = Vec::new();
            let mut aborted_by_policy = false;
            let mut on_head = |head: &Head| {
                if is_redirect(head.status) {
                    redirect = Some((head.status, head.location.clone().unwrap_or_default()));
                    Flow::Stop
                } else {
                    Flow::Continue
                }
            };
            let mut on_body = |chunk: &[u8]| {
                if let Err(error) = check() {
                    aborted_by_policy = true;
                    return Flow::Abort(error);
                }
                if body.len().saturating_add(chunk.len()) > options.max_bytes {
                    aborted_by_policy = true;
                    return Flow::Abort(format!(
                        "响应体超过大小上限（> {} 字节）",
                        options.max_bytes
                    ));
                }
                body.extend_from_slice(chunk);
                Flow::Continue
            };
            let response = transfer.transfer(&req, &mut on_head, &mut on_body);
            check()?;
            match response {
                Ok((head, complete)) => {
                    if let Some((status, loc)) = redirect {
                        hop_result = Some(Ok(BytesHopOutcome::Redirect(status, loc)));
                    } else if !complete {
                        last_error = Some("响应体读取中断".to_string());
                        continue;
                    } else {
                        hop_result = Some(Ok(BytesHopOutcome::Response(head.status, body)));
                    }
                    break;
                }
                Err(error) => {
                    let msg = transfer_error_message(&error, &host);
                    if aborted_by_policy {
                        hop_result = Some(Err(msg));
                        break;
                    }
                    last_error = Some(msg);
                }
            }
        }

        let (status, body) = match hop_result {
            Some(Ok(BytesHopOutcome::Redirect(status, loc))) => {
                if hop == options.max_redirects {
                    return Err("重定向超出次数限制，已中止".to_string());
                }
                if loc.is_empty() {
                    return Err(format!("重定向缺少 Location：{status}"));
                }
                let mut next = validated
                    .url
                    .join(&loc)
                    .map_err(|_| "URL 无效".to_string())?;
                if options.strip_fragment_on_redirect {
                    next.set_fragment(None);
                }
                current = next.to_string();
                continue;
            }
            Some(Ok(BytesHopOutcome::Response(status, body))) => (status, body),
            Some(Err(err)) => return Err(err),
            None => return Err(format_attempts_error(last_error, &host, attempts)),
        };

        // Public media requests never issue Range. A partial reply cannot prove a whole file.
        if !(200..300).contains(&status)
            || (status == 206 && options.policy == FetchPolicy::PublicHttpOrHttps)
        {
            return Err(format!("抓取失败：HTTP {status}"));
        }
        if body.len() > options.max_bytes {
            return Err(format!(
                "响应体超过大小上限（{} 字节 > {}）",
                body.len(),
                options.max_bytes
            ));
        }
        if let Some((accept_fn, refusal)) = options.accept {
            if !accept_fn(&body) {
                return Err(refusal.to_string());
            }
        }
        check()?;
        return Ok(BytesOutcome {
            bytes: body,
            url: current,
        });
    }
    Err("重定向超出次数限制，已中止".to_string())
}

pub(crate) fn fetch_text_with(
    raw_url: &str,
    options: &TextFetchOptions,
    resolver: &dyn DnsResolver,
    transfer: &dyn HttpTransfer,
) -> Result<TextOutcome, String> {
    fetch_text_with_clock(raw_url, options, resolver, transfer, &SystemClock)
}

pub(crate) fn fetch_text_with_clock(
    raw_url: &str,
    options: &TextFetchOptions,
    resolver: &dyn DnsResolver,
    transfer: &dyn HttpTransfer,
    clock: &dyn Clock,
) -> Result<TextOutcome, String> {
    enum HopOutcome {
        Page(TextOutcome),
        Redirect(u16, String),
    }

    let overall_start = clock.now();
    let mut current_raw = raw_url.to_string();
    for hop in 0..=options.max_redirects {
        let (hop_deadline, dns_limit) = options.budget.hop(overall_start, clock.now())?;
        let current = validate_fetch_url_within(&current_raw, resolver, dns_limit)?;
        let host = bare_host(&current.url);
        let attempts = current.addresses.len().min(options.max_addresses);
        let mut last_error: Option<String> = None;
        let mut attempted = 0usize;
        let mut outcome: Option<Result<HopOutcome, String>> = None;

        for pin in current.addresses.iter().take(attempts) {
            let remaining = hop_deadline.saturating_duration_since(clock.now());
            if remaining.is_zero() || remaining <= options.min_remaining {
                if last_error.is_none()
                    && matches!(
                        options.budget,
                        BudgetMode::Total { .. } | BudgetMode::Deadline { .. }
                    )
                {
                    last_error = Some("请求超出时限".to_string());
                }
                break;
            }
            attempted += 1;
            let budget = match options.budget {
                BudgetMode::PerHop {
                    hop_timeout,
                    attempt_cap,
                } => match attempt_cap {
                    Some(cap) if current.addresses.len() > 1 => remaining.min(cap),
                    _ => hop_timeout,
                },
                BudgetMode::Total { attempt_cap, .. }
                | BudgetMode::Deadline { attempt_cap, .. } => match attempt_cap {
                    Some(cap) if current.addresses.len() > 1 => remaining.min(cap),
                    _ => remaining,
                },
            };
            let req = TransferRequest {
                url: &current.url,
                pin: *pin,
                headers: options.headers.clone(),
                body: None,
                budget,
                connect_timeout: None,
                max_filesize: None,
            };
            let mut redirect: Option<(u16, String)> = None;
            let mut bytes: Vec<u8> = Vec::new();
            let mut on_head = |head: &Head| {
                if is_redirect(head.status) {
                    redirect = Some((head.status, head.location.clone().unwrap_or_default()));
                    Flow::Stop
                } else {
                    Flow::Continue
                }
            };
            let mut on_body = |chunk: &[u8]| {
                bytes.extend_from_slice(chunk);
                if bytes.len() >= options.max_chars
                    && decode_utf8(&bytes, false).chars().count() >= options.max_chars
                {
                    return Flow::Stop;
                }
                Flow::Continue
            };
            match transfer.transfer(&req, &mut on_head, &mut on_body) {
                Ok((head, complete)) => {
                    if let Some((status, location)) = redirect {
                        outcome = Some(Ok(HopOutcome::Redirect(status, location)));
                    } else {
                        let decoded = decode_utf8(&bytes, complete);
                        let truncated = decoded.chars().count() >= options.max_chars;
                        let body: String = decoded.chars().take(options.max_chars).collect();
                        outcome = Some(Ok(HopOutcome::Page(TextOutcome {
                            url: current.url.as_str().to_string(),
                            status: head.status,
                            body,
                            truncated,
                        })));
                    }
                    break;
                }
                Err(error) => last_error = Some(transfer_error_message(&error, &host)),
            }
        }

        match outcome {
            Some(Ok(HopOutcome::Page(page))) => return Ok(page),
            Some(Ok(HopOutcome::Redirect(status, location))) => {
                if hop == options.max_redirects {
                    return Err("重定向超出次数限制，已中止".to_string());
                }
                if location.is_empty() {
                    return Err(format!("重定向缺少 Location: {status}"));
                }
                let next = current
                    .url
                    .join(&location)
                    .map_err(|_| "URL 无效".to_string())?;
                current_raw = next.as_str().to_string();
            }
            Some(Err(err)) => return Err(err),
            None => {
                if attempted == 0 {
                    if let Some(err) = last_error {
                        return Err(err);
                    }
                }
                return Err(format_attempts_error(last_error, &host, attempts));
            }
        }
    }
    Err("重定向超出次数限制，已中止".to_string())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn post_json_with_deadline(
    url: &Url,
    addresses: &[IpAddr],
    headers: Vec<(String, String)>,
    body: &str,
    deadline: Instant,
    max_bytes: usize,
    transfer: &dyn HttpTransfer,
    clock: &dyn Clock,
) -> Result<(u16, String), String> {
    let attempts = addresses.len().min(2);
    if attempts == 0 {
        return Err("缺少可用的目标地址".to_string());
    }
    let initial_remaining = deadline.saturating_duration_since(clock.now());
    if initial_remaining.is_zero() {
        return Err("搜索请求超时".to_string());
    }
    let mut last_error: Option<String> = None;
    for (idx, pin) in addresses.iter().take(attempts).enumerate() {
        let remaining = deadline.saturating_duration_since(clock.now());
        if remaining.is_zero() || (idx > 0 && remaining <= Duration::from_millis(500)) {
            if last_error.is_none() {
                last_error = Some("搜索请求超时".to_string());
            }
            break;
        }
        let budget = if attempts == 1 || idx + 1 == attempts {
            remaining
        } else {
            let half = initial_remaining.div_f64(2.0);
            if half.is_zero() {
                remaining
            } else {
                remaining.min(half)
            }
        };
        if budget.is_zero() {
            if last_error.is_none() {
                last_error = Some("搜索请求超时".to_string());
            }
            break;
        }
        let req = TransferRequest {
            url,
            pin: *pin,
            headers: headers.clone(),
            body: Some(body.to_string()),
            budget,
            connect_timeout: None,
            max_filesize: Some(max_bytes),
        };
        let mut bytes: Vec<u8> = Vec::new();
        let aborted_by_policy = std::cell::Cell::new(false);
        let mut on_head = |head: &Head| {
            if (300..400).contains(&head.status) {
                aborted_by_policy.set(true);
                Flow::Abort(format!(
                    "搜索接口返回跳转状态（HTTP {}），拒绝跟随",
                    head.status
                ))
            } else {
                Flow::Continue
            }
        };
        let mut on_body = |chunk: &[u8]| {
            bytes.extend_from_slice(chunk);
            if bytes.len() > max_bytes {
                aborted_by_policy.set(true);
                Flow::Abort("搜索返回体超出体积上限，已切断".to_string())
            } else {
                Flow::Continue
            }
        };
        match transfer.transfer(&req, &mut on_head, &mut on_body) {
            Ok((head, _)) => {
                return Ok((head.status, String::from_utf8_lossy(&bytes).into_owned()))
            }
            Err(TransferError::Timeout) => {
                last_error = Some(format!(
                    "搜索请求超时（{}s）",
                    budget.as_secs_f64().round() as u64
                ));
            }
            Err(TransferError::Interrupted) => last_error = Some("搜索响应传输断开".to_string()),
            Err(TransferError::Other(message)) => {
                if aborted_by_policy.get() {
                    return Err(message);
                }
                last_error = Some(message);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "搜索调用异常".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScriptedResolver;
    impl DnsResolver for ScriptedResolver {
        fn resolve(&self, host: &str, _port: u16) -> Result<Vec<IpAddr>, String> {
            match host {
                "public.test" => Ok(vec!["93.184.216.34".parse().unwrap()]),
                "rebind.test" => Ok(vec!["10.0.0.5".parse().unwrap()]),
                "localhost" => Ok(vec!["127.0.0.1".parse().unwrap()]),
                "printer.local" | "sub.localhost" => {
                    panic!("pre-DNS rejection failed for {host}")
                }
                _ => Err("not found".into()),
            }
        }
    }

    struct ScriptedTransfer {
        status: u16,
        location: Option<String>,
        body: Vec<u8>,
        fail_timeout: bool,
    }
    impl HttpTransfer for ScriptedTransfer {
        fn transfer(
            &self,
            _request: &TransferRequest<'_>,
            on_head: &mut dyn FnMut(&Head) -> Flow,
            on_body: &mut dyn FnMut(&[u8]) -> Flow,
        ) -> Result<(Head, bool), TransferError> {
            if self.fail_timeout {
                return Err(TransferError::Timeout);
            }
            let head = Head {
                status: self.status,
                location: self.location.clone(),
            };
            if let Flow::Stop = on_head(&head) {
                return Ok((head, false));
            }
            for chunk in self.body.chunks(2) {
                match on_body(chunk) {
                    Flow::Continue => {}
                    Flow::Stop => return Ok((head, false)),
                    Flow::Abort(msg) => return Err(TransferError::Other(msg)),
                }
            }
            Ok((head, true))
        }
    }

    fn public_options(max_bytes: usize, max_redirects: usize, budget: Duration) -> FetchOptions {
        FetchOptions {
            policy: FetchPolicy::PublicHttpOrHttps,
            max_bytes,
            max_redirects,
            budget: BudgetMode::PerHop {
                hop_timeout: budget,
                attempt_cap: Some(Duration::from_secs(8)),
            },
            connect_timeout: None,
            max_addresses: 4,
            min_remaining: Duration::ZERO,
            headers: Vec::new(),
            strip_fragment_on_redirect: true,
            pass_max_filesize: true,
            accept: None,
            allow_loopback_pin_for_test: false,
        }
    }

    #[test]
    fn guarded_fetch_refuses_unsolicited_partial_media() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let bytes = STANDARD.decode(include_str!("../tests/fixtures/visual/sample.mp4.b64").trim()).unwrap();
        let opts = public_options(bytes.len(), 0, Duration::from_secs(5));
        for status in [200, 206] {
            let response = ScriptedTransfer {
                status,
                location: None,
                body: bytes.clone(),
                fail_timeout: false,
            };
            let got = fetch_bytes_with("https://public.test/video", &opts, &ScriptedResolver, &response);
            assert_eq!(got.is_ok(), status == 200, "HTTP {status}");
        }
    }

    #[test]
    fn guarded_fetch_enforces_size_cap() {
        let opts = public_options(4, 0, Duration::from_secs(5));
        let exact = ScriptedTransfer {
            status: 200,
            location: None,
            body: b"1234".to_vec(),
            fail_timeout: false,
        };
        assert_eq!(
            fetch_bytes_with("https://public.test/a", &opts, &ScriptedResolver, &exact)
                .unwrap()
                .bytes,
            b"1234"
        );
        let over = ScriptedTransfer {
            status: 200,
            location: None,
            body: b"12345".to_vec(),
            fail_timeout: false,
        };
        assert!(
            fetch_bytes_with("https://public.test/a", &opts, &ScriptedResolver, &over).is_err(),
            "oversized body must be rejected by size cap guard"
        );
    }

    #[test]
    fn guarded_fetch_enforces_timeout_budget() {
        let opts = public_options(1024, 0, Duration::ZERO);
        let ok = ScriptedTransfer {
            status: 200,
            location: None,
            body: b"ok".to_vec(),
            fail_timeout: false,
        };
        assert!(
            fetch_bytes_with("https://public.test/a", &opts, &ScriptedResolver, &ok).is_err(),
            "zero/expired timeout budget must fail before starting transfer"
        );
        let timed_out = ScriptedTransfer {
            status: 200,
            location: None,
            body: Vec::new(),
            fail_timeout: true,
        };
        let err = fetch_bytes_with(
            "https://public.test/a",
            &public_options(1024, 0, Duration::from_secs(5)),
            &ScriptedResolver,
            &timed_out,
        )
        .err()
        .unwrap();
        assert!(err.contains("超时"), "unexpected timeout message: {err}");
    }

    #[test]
    fn guarded_fetch_refuses_redirect_to_private_host() {
        let opts = public_options(1024, 5, Duration::from_secs(5));
        for target in [
            "http://127.0.0.1:3100/api/settings",
            "https://rebind.test/secret",
            "https://printer.local/secret",
        ] {
            let redir = ScriptedTransfer {
                status: 302,
                location: Some(target.into()),
                body: Vec::new(),
                fail_timeout: false,
            };
            assert!(
                fetch_bytes_with("https://public.test/a", &opts, &ScriptedResolver, &redir)
                    .is_err(),
                "redirect to {target} must be refused"
            );
        }
        // Public release origin must never downgrade or redirect to a loopback fixture.
        let release_opts = FetchOptions {
            policy: FetchPolicy::ReleaseHttpsOrLoopbackFixture,
            ..public_options(1024, 5, Duration::from_secs(5))
        };
        for target in [
            "http://127.0.0.1:3100/api/settings",
            "https://127.0.0.1:3100/api/settings",
            "http://public.test/downgrade",
        ] {
            let redir = ScriptedTransfer {
                status: 302,
                location: Some(target.into()),
                body: Vec::new(),
                fail_timeout: false,
            };
            assert!(
                fetch_bytes_with(
                    "https://public.test/feed",
                    &release_opts,
                    &ScriptedResolver,
                    &redir
                )
                .is_err(),
                "public release origin must refuse redirect to {target}"
            );
        }
    }

    #[test]
    fn release_fetch_refuses_loopback_to_public_to_loopback_redirect_chain() {
        struct MultiHopTransfer(std::collections::HashMap<String, (u16, Option<String>, Vec<u8>)>);
        impl HttpTransfer for MultiHopTransfer {
            fn transfer(
                &self,
                request: &TransferRequest<'_>,
                on_head: &mut dyn FnMut(&Head) -> Flow,
                on_body: &mut dyn FnMut(&[u8]) -> Flow,
            ) -> Result<(Head, bool), TransferError> {
                let (status, location, body) = self
                    .0
                    .get(request.url.as_str())
                    .cloned()
                    .unwrap_or((404, None, Vec::new()));
                let head = Head { status, location };
                if let Flow::Stop = on_head(&head) {
                    return Ok((head, false));
                }
                for chunk in body.chunks(4) {
                    match on_body(chunk) {
                        Flow::Continue => {}
                        Flow::Stop => return Ok((head, false)),
                        Flow::Abort(msg) => return Err(TransferError::Other(msg)),
                    }
                }
                Ok((head, true))
            }
        }

        let release_opts = FetchOptions {
            policy: FetchPolicy::ReleaseHttpsOrLoopbackFixture,
            ..public_options(1024, 5, Duration::from_secs(5))
        };
        let chain = MultiHopTransfer(std::collections::HashMap::from([
            (
                "http://127.0.0.1:3100/feed".into(),
                (302, Some("https://public.test/feed".into()), Vec::new()),
            ),
            (
                "https://public.test/feed".into(),
                (302, Some("http://127.0.0.1:3999/secret".into()), Vec::new()),
            ),
            (
                "http://127.0.0.1:3999/secret".into(),
                (200, None, b"loopback-secret".to_vec()),
            ),
            (
                "http://127.0.0.1:3100/local-start".into(),
                (302, Some("http://127.0.0.1:3100/local-end".into()), Vec::new()),
            ),
            (
                "http://127.0.0.1:3100/local-end".into(),
                (200, None, b"local-ok".to_vec()),
            ),
        ]));

        // Loopback-to-loopback redirects remain allowed for local test fixtures.
        assert_eq!(
            fetch_bytes_with(
                "http://127.0.0.1:3100/local-start",
                &release_opts,
                &ScriptedResolver,
                &chain
            )
            .unwrap()
            .bytes,
            b"local-ok"
        );

        // Once a hop leaves loopback for a public host, redirecting back to loopback must fail.
        let err = fetch_bytes_with(
            "http://127.0.0.1:3100/feed",
            &release_opts,
            &ScriptedResolver,
            &chain,
        )
        .err()
        .expect("loopback -> public -> loopback redirect chain must be refused");
        assert!(
            err.contains("loopback"),
            "unexpected error for multi-hop loopback redirect: {err}"
        );
    }

    #[test]
    fn guarded_fetch_refuses_private_and_local_hosts_pre_dns() {
        let opts = public_options(1024, 0, Duration::from_secs(5));
        let ok = ScriptedTransfer {
            status: 200,
            location: None,
            body: b"ok".to_vec(),
            fail_timeout: false,
        };
        for url in [
            "https://printer.local/a",
            "https://printer.local./a",
            "https://sub.localhost/a",
            "https://localhost/a",
            "http://169.254.169.254/latest/meta-data",
            "https://[::1]/a",
            "https://rebind.test/a",
        ] {
            assert!(
                fetch_bytes_with(url, &opts, &ScriptedResolver, &ok).is_err(),
                "host in {url} must be rejected"
            );
        }
    }

    #[test]
    fn curl_command_hardens_all_callers_with_q_cleared_env_stdin_and_bracketed_ipv6() {
        let url = Url::parse("https://cdn.test/a.png?token=secret").unwrap();
        let req = TransferRequest {
            url: &url,
            pin: "2606:4700::1".parse().unwrap(),
            headers: vec![("x-api-key".into(), "secret-key-value".into())],
            body: Some("{\"q\":1}".into()),
            budget: Duration::from_secs(5),
            connect_timeout: None,
            max_filesize: Some(1024),
        };
        let (command, config) = build_curl_command(&req).unwrap();
        let args: Vec<String> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.first().map(String::as_str), Some("-q"), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["--max-redirs", "0"]));
        assert!(args.windows(2).any(|w| w == ["--noproxy", "*"]));
        assert!(args.windows(2).any(|w| w == ["-K", "-"]));
        assert!(
            args.iter().any(|a| a == "cdn.test:443:[2606:4700::1]"),
            "{args:?}"
        );
        assert!(
            !args
                .iter()
                .any(|a| a.contains("secret") || a.contains("cdn.test/a.png")),
            "URL and secrets must stay in stdin config, never CLI args: {args:?}"
        );
        assert!(config.contains("url = \"https://cdn.test/a.png?token=secret\""));
        assert!(config.contains("header = \"x-api-key: secret-key-value\""));
        assert!(config.contains("data-raw = \"{\\\"q\\\":1}\""));

        let key = |name: &str| {
            if cfg!(windows) {
                name.to_ascii_uppercase()
            } else {
                name.to_string()
            }
        };
        let envs: std::collections::HashMap<String, Option<String>> = command
            .get_envs()
            .map(|(name, value)| {
                (
                    key(&name.to_string_lossy()),
                    value.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for name in CURL_ENV_CLEARED {
            assert_eq!(
                envs.get(&key(name)),
                Some(&Some(String::new())),
                "{name} must be cleared"
            );
        }
    }

    #[test]
    fn read_response_rejects_oversized_headers() {
        let huge = vec![b'X'; MAX_HEADER_BYTES + 32];
        let mut cursor = std::io::Cursor::new(huge);
        let end = read_response(&mut cursor, &mut |_| Flow::Continue, &mut |_| {
            Flow::Continue
        });
        assert!(matches!(end, ReadEnd::Aborted(_)));
    }

    #[test]
    fn is_private_ip_blocks_compressed_6to4_nat64_and_ipv4_compatible_addresses() {
        for blocked in [
            "2002:7f00::1",
            "2002:a00::1",
            "2002:c0a8::1",
            "2002:a9fe::1",
            "2002:ac10::1",
            "2002::1",
            "64:ff9b::1",
            "64:ff9b::",
            "::2",
        ] {
            assert!(
                is_private_ip(blocked),
                "{blocked} must be blocked as private"
            );
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!ip_allowed(ip), "ip_allowed({blocked}) must be false");
        }
    }

    #[test]
    fn is_private_ip_requires_matched_brackets_on_ipv6_only() {
        for rejected in [
            "[8.8.8.8",
            "8.8.8.8]",
            "[2606:4700::1",
            "[8.8.8.8]",
            "[93.184.216.34]",
        ] {
            assert!(
                is_private_ip(rejected),
                "{rejected} must be rejected as non-public"
            );
        }
        assert!(!is_private_ip("[2606:4700::1]"));
        assert!(!is_private_ip("8.8.8.8"));
    }

    #[test]
    fn curl_command_uses_data_raw_for_at_prefixed_body() {
        let url = Url::parse("https://api.test/search").unwrap();
        let req = TransferRequest {
            url: &url,
            pin: "93.184.216.34".parse().unwrap(),
            headers: Vec::new(),
            body: Some("@/etc/passwd".into()),
            budget: Duration::from_secs(5),
            connect_timeout: None,
            max_filesize: Some(1024),
        };
        let (_command, config) = build_curl_command(&req).unwrap();
        assert!(
            config.contains("data-raw = \"@/etc/passwd\""),
            "expected data-raw in config: {config}"
        );
        assert!(
            !config.contains("data-binary"),
            "data-binary must never be emitted: {config}"
        );

        let nul_req = TransferRequest {
            url: &url,
            pin: "93.184.216.34".parse().unwrap(),
            headers: Vec::new(),
            body: Some("abc\0def".into()),
            budget: Duration::from_secs(5),
            connect_timeout: None,
            max_filesize: Some(1024),
        };
        assert!(
            build_curl_command(&nul_req).is_err(),
            "NUL byte in body must be rejected before formatting curl stdin config"
        );
    }

    #[test]
    fn block_public_hosts_refuses_example_com_and_1_1_1_1_in_system_resolve_and_spawn_curl() {
        let ip_err = system_resolve("1.1.1.1", 443);
        assert!(
            ip_err.is_err(),
            "system_resolve must refuse public IP literal 1.1.1.1 in tests: {ip_err:?}"
        );
        assert!(
            block_public_hosts(),
            "block_public_hosts() must be true under cargo test"
        );
        let domain_err = system_resolve("example.com", 443);
        assert!(
            domain_err.is_err(),
            "system_resolve must refuse public domain example.com in tests: {domain_err:?}"
        );

        let example_url = Url::parse("https://example.com/test").unwrap();
        let req_public_pin = TransferRequest {
            url: &example_url,
            pin: "93.184.216.34".parse().unwrap(),
            headers: Vec::new(),
            body: None,
            budget: Duration::from_secs(1),
            connect_timeout: None,
            max_filesize: None,
        };
        assert!(
            spawn_curl(&req_public_pin).is_err(),
            "spawn_curl must refuse non-loopback pin in tests"
        );

        let ip_url = Url::parse("https://1.1.1.1/test").unwrap();
        let req_public_ip_url = TransferRequest {
            url: &ip_url,
            pin: "127.0.0.1".parse().unwrap(),
            headers: Vec::new(),
            body: None,
            budget: Duration::from_secs(1),
            connect_timeout: None,
            max_filesize: None,
        };
        assert!(
            spawn_curl(&req_public_ip_url).is_err(),
            "spawn_curl must refuse non-loopback IP literal URL in tests"
        );
    }

    #[test]
    fn validate_fake_curl_path_accepts_plain_temp_file_and_rejects_outside_paths() {
        let base = crate::install_root::development_root(std::env::temp_dir());
        let dir = tempfile::Builder::new()
            .prefix("her-fake-curl-test-")
            .tempdir_in(&base)
            .unwrap();
        let fake = dir.path().join("curl.exe");
        std::fs::write(&fake, b"fake").unwrap();

        assert!(
            validate_fake_curl_path(&fake, &base).is_some(),
            "plain file inside temp root must be accepted"
        );
        assert!(
            validate_fake_curl_path(std::path::Path::new("curl.exe"), &base).is_none(),
            "relative path must be rejected"
        );
        assert!(
            validate_fake_curl_path(
                std::path::Path::new("C:\\Windows\\System32\\curl.exe"),
                &base
            )
            .is_none(),
            "system path outside temp root must be rejected"
        );
        assert!(
            validate_fake_curl_path(std::path::Path::new("/usr/bin/curl"), &base).is_none(),
            "unix system path outside temp root must be rejected"
        );
    }

    struct TestFakeClock {
        anchor: Instant,
        elapsed: std::cell::Cell<Duration>,
    }

    impl TestFakeClock {
        fn new() -> Self {
            Self {
                anchor: Instant::now(),
                elapsed: std::cell::Cell::new(Duration::ZERO),
            }
        }

        fn advance(&self, delta: Duration) {
            self.elapsed.set(self.elapsed.get() + delta);
        }
    }

    impl Clock for TestFakeClock {
        fn now(&self) -> Instant {
            self.anchor + self.elapsed.get()
        }
    }

    #[test]
    fn deadline_mode_bounds_dns_redirects_and_preserves_per_hop_public_fetch() {
        let clock = TestFakeClock::new();
        let deadline = clock.now() + Duration::from_millis(1000);
        let resolver = FnResolver(|host: &str, _port: u16| {
            clock.advance(Duration::from_millis(200));
            match host {
                "hop0.example.test" => Ok(vec!["93.184.216.34".parse().unwrap()]),
                "hop1.example.test" => Ok(vec!["93.184.216.35".parse().unwrap()]),
                _ => Err("ENOTFOUND".into()),
            }
        });
        let seen = std::cell::RefCell::new(Vec::new());
        let xfer = FnTransfer(
            |req: &TransferRequest<'_>,
             on_head: &mut dyn FnMut(&Head) -> Flow,
             on_body: &mut dyn FnMut(&[u8]) -> Flow| {
                seen.borrow_mut().push((req.url.to_string(), req.budget));
                clock.advance(Duration::from_millis(150));
                if req.url.host_str() == Some("hop0.example.test") {
                    let head = Head {
                        status: 302,
                        location: Some("https://hop1.example.test/final".to_string()),
                    };
                    let _ = on_head(&head);
                    return Ok((head, false));
                }
                let head = Head {
                    status: 200,
                    location: None,
                };
                let _ = on_head(&head);
                let _ = on_body(b"ok");
                Ok((head, true))
            },
        );
        let opts = TextFetchOptions {
            max_chars: 1024,
            headers: Vec::new(),
            budget: BudgetMode::Deadline {
                deadline,
                attempt_cap: Some(Duration::from_secs(8)),
            },
            min_remaining: Duration::ZERO,
            max_addresses: 4,
            max_redirects: 5,
        };
        let out = fetch_text_with_clock("https://hop0.example.test/", &opts, &resolver, &xfer, &clock)
            .unwrap();
        assert_eq!(out.body, "ok");
        assert_eq!(
            seen.borrow().as_slice(),
            [
                ("https://hop0.example.test/".to_string(), Duration::from_millis(800)),
                ("https://hop1.example.test/final".to_string(), Duration::from_millis(450)),
            ]
        );

        // If redirect DNS consumes the remaining budget, the redirect transfer must not start.
        let clock2 = TestFakeClock::new();
        let deadline2 = clock2.now() + Duration::from_millis(500);
        let slow_redir_dns = FnResolver(|host: &str, _port: u16| {
            if host == "hop0.example.test" {
                clock2.advance(Duration::from_millis(150));
                Ok(vec!["93.184.216.34".parse().unwrap()])
            } else {
                clock2.advance(Duration::from_millis(400));
                Ok(vec!["93.184.216.35".parse().unwrap()])
            }
        });
        let started = std::cell::RefCell::new(Vec::new());
        let xfer2 = FnTransfer(
            |req: &TransferRequest<'_>,
             on_head: &mut dyn FnMut(&Head) -> Flow,
             _on_body: &mut dyn FnMut(&[u8]) -> Flow| {
                started.borrow_mut().push(req.url.to_string());
                let head = Head {
                    status: 302,
                    location: Some("https://hop1.example.test/final".to_string()),
                };
                let _ = on_head(&head);
                Ok((head, false))
            },
        );
        let opts2 = TextFetchOptions {
            max_chars: 1024,
            headers: Vec::new(),
            budget: BudgetMode::Deadline {
                deadline: deadline2,
                attempt_cap: Some(Duration::from_secs(8)),
            },
            min_remaining: Duration::ZERO,
            max_addresses: 4,
            max_redirects: 5,
        };
        let err = fetch_text_with_clock(
            "https://hop0.example.test/",
            &opts2,
            &slow_redir_dns,
            &xfer2,
            &clock2,
        )
        .err()
        .unwrap();
        assert_eq!(err, "请求超出时限");
        assert_eq!(started.borrow().as_slice(), ["https://hop0.example.test/"]);

        // Existing PerHop public-fetch contract: each hop gets a fresh hop_timeout.
        let clock3 = TestFakeClock::new();
        let seen_per_hop = std::cell::RefCell::new(Vec::new());
        let xfer3 = FnTransfer(
            |req: &TransferRequest<'_>,
             on_head: &mut dyn FnMut(&Head) -> Flow,
             on_body: &mut dyn FnMut(&[u8]) -> Flow| {
                seen_per_hop.borrow_mut().push(req.budget);
                clock3.advance(Duration::from_secs(15));
                if req.url.host_str() == Some("hop0.example.test") {
                    let head = Head {
                        status: 302,
                        location: Some("https://hop1.example.test/final".to_string()),
                    };
                    let _ = on_head(&head);
                    return Ok((head, false));
                }
                let head = Head {
                    status: 200,
                    location: None,
                };
                let _ = on_head(&head);
                let _ = on_body(b"per-hop-ok");
                Ok((head, true))
            },
        );
        let per_hop_opts = TextFetchOptions {
            max_chars: 1024,
            headers: Vec::new(),
            budget: BudgetMode::PerHop {
                hop_timeout: Duration::from_secs(20),
                attempt_cap: Some(Duration::from_secs(8)),
            },
            min_remaining: Duration::from_millis(250),
            max_addresses: 4,
            max_redirects: 5,
        };
        let ok = fetch_text_with_clock(
            "https://hop0.example.test/",
            &per_hop_opts,
            &FnResolver(|host: &str, _| match host {
                "hop0.example.test" => Ok(vec!["93.184.216.34".parse().unwrap()]),
                "hop1.example.test" => Ok(vec!["93.184.216.35".parse().unwrap()]),
                _ => Err("ENOTFOUND".into()),
            }),
            &xfer3,
            &clock3,
        )
        .unwrap();
        assert_eq!(ok.body, "per-hop-ok");
        assert_eq!(
            seen_per_hop.borrow().as_slice(),
            [Duration::from_secs(20), Duration::from_secs(20)]
        );
    }

    #[test]
    fn post_json_with_deadline_respects_remaining_and_blocks_expired_transfers() {
        let url = Url::parse("https://api.example.test/search").unwrap();
        let two_addrs: Vec<IpAddr> = vec![
            "93.184.216.34".parse().unwrap(),
            "93.184.216.35".parse().unwrap(),
        ];

        // Dual IP: attempt 0 gets half of remaining, attempt 1 gets remaining if > 500ms.
        let clock = TestFakeClock::new();
        let deadline = clock.now() + Duration::from_millis(1200);
        clock.advance(Duration::from_millis(200)); // 1000ms remaining
        let seen = std::cell::RefCell::new(Vec::new());
        let xfer = FnTransfer(
            |req: &TransferRequest<'_>,
             on_head: &mut dyn FnMut(&Head) -> Flow,
             on_body: &mut dyn FnMut(&[u8]) -> Flow| {
                seen.borrow_mut().push((req.pin.to_string(), req.budget));
                if req.pin == "93.184.216.34".parse::<IpAddr>().unwrap() {
                    clock.advance(Duration::from_millis(300)); // 700ms left
                    return Err(TransferError::Interrupted);
                }
                let head = Head {
                    status: 200,
                    location: None,
                };
                let _ = on_head(&head);
                let _ = on_body(br#"{"ok":true}"#);
                Ok((head, true))
            },
        );
        let (status, _) = post_json_with_deadline(
            &url,
            &two_addrs,
            Vec::new(),
            "{}",
            deadline,
            1024,
            &xfer,
            &clock,
        )
        .unwrap();
        assert_eq!(status, 200);
        assert_eq!(
            seen.borrow().as_slice(),
            [
                ("93.184.216.34".to_string(), Duration::from_millis(500)),
                ("93.184.216.35".to_string(), Duration::from_millis(700)),
            ]
        );

        // Expired deadline starts zero transfers.
        let clock_expired = TestFakeClock::new();
        let expired_deadline = clock_expired.now() + Duration::from_millis(100);
        clock_expired.advance(Duration::from_millis(100));
        let never = FnTransfer(
            |_: &TransferRequest<'_>,
             _: &mut dyn FnMut(&Head) -> Flow,
             _: &mut dyn FnMut(&[u8]) -> Flow| {
                panic!("transfer must not start after deadline")
            },
        );
        assert!(
            post_json_with_deadline(
                &url,
                &two_addrs,
                Vec::new(),
                "{}",
                expired_deadline,
                1024,
                &never,
                &clock_expired,
            )
            .is_err()
        );
    }

    #[test]
    fn media_deadline_rejects_late_bytes_and_stops_between_dns_and_transfer() {
        for cancelled in [true, false] {
            let clock = TestFakeClock::new();
            let allowance = Duration::from_secs(1);
            let mut opts = public_options(1024, 5, allowance);
            opts.budget = BudgetMode::Deadline {
                deadline: clock.now() + allowance,
                attempt_cap: None,
            };
            let resolved = std::cell::Cell::new(false);
            let resolver = FnResolver(|_: &str, _: u16| {
                resolved.set(true);
                Ok(vec!["93.184.216.34".parse().unwrap()])
            });
            let started = std::cell::Cell::new(false);
            let xfer = FnTransfer(
                |_: &TransferRequest<'_>,
                 on_head: &mut dyn FnMut(&Head) -> Flow,
                 on_body: &mut dyn FnMut(&[u8]) -> Flow| {
                    started.set(true);
                    let head = Head { status: 200, location: None };
                    let _ = on_head(&head);
                    let _ = on_body(b"ok");
                    clock.advance(allowance);
                    Ok((head, true))
                },
            );
            let result = fetch_bytes_with_clock(
                "https://public.test/a", &opts, &resolver, &xfer, &clock,
                &|| resolved.get() && cancelled,
            );
            assert!(result.is_err());
            assert!(resolved.get());
            assert_eq!(started.get(), !cancelled);
        }
    }

    #[test]
    fn media_deadline_passes_remaining_allowance_and_stops_after_exhausted_dns() {
        for late_resolver in [false, true] {
            let clock = TestFakeClock::new();
            let deadline = clock.now() + Duration::from_millis(1000);
            let mut opts = public_options(1024, 5, Duration::from_secs(5));
            opts.budget = BudgetMode::Deadline { deadline, attempt_cap: None };
            let dns_waits = std::cell::RefCell::new(Vec::new());
            let resolver = FnBoundedResolver(|host: &str, _port: u16, max_wait: Duration| {
                dns_waits.borrow_mut().push((host.to_string(), max_wait));
                match host {
                    "hop0.example.test" => {
                        clock.advance(Duration::from_millis(200));
                        Ok(vec!["93.184.216.34".parse().unwrap()])
                    }
                    "hop1.example.test" => {
                        clock.advance(Duration::from_millis(if late_resolver { 550 } else { 100 }));
                        Ok(vec!["93.184.216.35".parse().unwrap()])
                    }
                    _ => Err("ENOTFOUND".to_string()),
                }
            });
            let budgets = std::cell::RefCell::new(Vec::new());
            let xfer = FnTransfer(
                |req: &TransferRequest<'_>,
                 on_head: &mut dyn FnMut(&Head) -> Flow,
                 on_body: &mut dyn FnMut(&[u8]) -> Flow| {
                    budgets.borrow_mut().push(req.budget);
                    if req.url.host_str() == Some("hop0.example.test") {
                        clock.advance(Duration::from_millis(250));
                        let head = Head { status: 302, location: Some("https://hop1.example.test/final".to_string()) };
                        let _ = on_head(&head);
                        Ok((head, false))
                    } else {
                        clock.advance(Duration::from_millis(50));
                        let head = Head { status: 200, location: None };
                        let _ = on_head(&head);
                        let _ = on_body(b"ok");
                        Ok((head, true))
                    }
                },
            );
            let result = fetch_bytes_with_clock("https://hop0.example.test/start", &opts, &resolver, &xfer, &clock, &|| false);
            assert_eq!(dns_waits.borrow().as_slice(), &[
                ("hop0.example.test".to_string(), Duration::from_millis(1000)),
                ("hop1.example.test".to_string(), Duration::from_millis(550)),
            ]);
            if late_resolver {
                assert_eq!(budgets.borrow().as_slice(), &[Duration::from_millis(800)]);
                let err = result.err().unwrap();
                assert!(err.contains("请求超出时限"), "unexpected error: {err}");
            } else {
                let outcome = result.unwrap();
                assert_eq!(&outcome.bytes[..], b"ok");
                assert_eq!(budgets.borrow().as_slice(), &[Duration::from_millis(800), Duration::from_millis(450)]);
            }
        }
    }

    #[test]
    fn deadline_mode_bounds_dns_wait_incl_redirects_late_resolver_and_preserves_nonsearch() {
        // 1) system_resolve_within(Duration::ZERO) fails immediately without waiting 5s.
        let zero_err = system_resolve_within("localhost", 80, Duration::ZERO).unwrap_err();
        assert!(zero_err.contains("0ms"), "unexpected zero-wait error: {zero_err}");

        // 2) resolve_with_timeout aborts at max_wait instead of fixed 5000ms.
        let (unblock_tx, unblock_rx) = std::sync::mpsc::sync_channel::<()>(0);
        let bounded_err = resolve_with_timeout("slow.example.test", Duration::from_millis(60), move || {
            let _ = unblock_rx.recv();
            Ok(vec!["93.184.216.34".parse().unwrap()])
        })
        .unwrap_err();
        drop(unblock_tx);
        assert!(
            bounded_err.contains("操作超时(60ms)：DNS 解析 slow.example.test"),
            "expected 60ms bounded timeout, got: {bounded_err}"
        );

        // 3) BudgetMode::Deadline passes remaining deadline to resolve_within on every hop incl. redirects,
        //    and a late resolver advancing clock past deadline never starts transfer.
        let clock = TestFakeClock::new();
        let deadline = clock.now() + Duration::from_millis(1000);
        let dns_waits = std::cell::RefCell::new(Vec::new());
        let resolver = FnBoundedResolver(|host: &str, _port: u16, max_wait: Duration| {
            dns_waits.borrow_mut().push((host.to_string(), max_wait));
            match host {
                "hop0.example.test" => {
                    clock.advance(Duration::from_millis(200));
                    Ok(vec!["93.184.216.34".parse().unwrap()])
                }
                "hop1.example.test" => {
                    // Late resolver: returns Ok(ip) AFTER exhausting remaining 550ms deadline.
                    clock.advance(Duration::from_millis(550));
                    Ok(vec!["93.184.216.35".parse().unwrap()])
                }
                _ => Err("ENOTFOUND".to_string()),
            }
        });
        let started_urls = std::cell::RefCell::new(Vec::new());
        let xfer = FnTransfer(
            |req: &TransferRequest<'_>,
             on_head: &mut dyn FnMut(&Head) -> Flow,
             _on_body: &mut dyn FnMut(&[u8]) -> Flow| {
                started_urls.borrow_mut().push(req.url.to_string());
                if req.url.host_str() == Some("hop0.example.test") {
                    clock.advance(Duration::from_millis(250));
                    let head = Head {
                        status: 302,
                        location: Some("https://hop1.example.test/next".to_string()),
                    };
                    let _ = on_head(&head);
                    return Ok((head, false));
                }
                panic!("redirect transfer must not start after late resolver expires deadline");
            },
        );
        let opts = TextFetchOptions {
            max_chars: 1024,
            headers: Vec::new(),
            budget: BudgetMode::Deadline {
                deadline,
                attempt_cap: Some(Duration::from_secs(8)),
            },
            min_remaining: Duration::ZERO,
            max_addresses: 4,
            max_redirects: 5,
        };
        let err = fetch_text_with_clock("https://hop0.example.test/", &opts, &resolver, &xfer, &clock)
            .err()
            .unwrap();
        assert_eq!(err, "请求超出时限");
        assert_eq!(
            dns_waits.borrow().as_slice(),
            [
                ("hop0.example.test".to_string(), Duration::from_millis(1000)),
                ("hop1.example.test".to_string(), Duration::from_millis(550)),
            ]
        );
        assert_eq!(started_urls.borrow().as_slice(), ["https://hop0.example.test/"]);

        // 4) Non-search callers (PerHop and Total) keep calling DnsResolver::resolve (fixed 5s path),
        //    never resolve_within.
        struct NonSearchSpyResolver {
            resolve_calls: std::cell::Cell<usize>,
            bounded_calls: std::cell::Cell<usize>,
        }
        impl DnsResolver for NonSearchSpyResolver {
            fn resolve(&self, _host: &str, _port: u16) -> Result<Vec<IpAddr>, String> {
                self.resolve_calls.set(self.resolve_calls.get() + 1);
                Ok(vec!["93.184.216.34".parse().unwrap()])
            }
            fn resolve_within(
                &self,
                _host: &str,
                _port: u16,
                _max_wait: Duration,
            ) -> Result<Vec<IpAddr>, String> {
                self.bounded_calls.set(self.bounded_calls.get() + 1);
                panic!("non-search caller must keep using DnsResolver::resolve");
            }
        }
        let spy = NonSearchSpyResolver {
            resolve_calls: std::cell::Cell::new(0),
            bounded_calls: std::cell::Cell::new(0),
        };
        let ok_xfer = ScriptedTransfer {
            status: 200,
            location: None,
            body: b"ok".to_vec(),
            fail_timeout: false,
        };
        for budget in [
            BudgetMode::PerHop {
                hop_timeout: Duration::from_secs(20),
                attempt_cap: Some(Duration::from_secs(8)),
            },
            BudgetMode::Total {
                total_timeout: Duration::from_secs(20),
                attempt_cap: Some(Duration::from_secs(8)),
            },
        ] {
            let nonsearch_opts = TextFetchOptions {
                max_chars: 1024,
                headers: Vec::new(),
                budget,
                min_remaining: Duration::from_millis(250),
                max_addresses: 4,
                max_redirects: 2,
            };
            let out = fetch_text_with("https://public.test/", &nonsearch_opts, &spy, &ok_xfer).unwrap();
            assert_eq!(out.body, "ok");
        }
        assert_eq!(spy.resolve_calls.get(), 2);
        assert_eq!(spy.bounded_calls.get(), 0);
    }
}
