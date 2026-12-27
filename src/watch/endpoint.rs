use crate::Config;
use anyhow::{Context, Result, ensure};
use std::net::{IpAddr, SocketAddr};
use url::{Host, Url};

const INVALID: &str = "INVALID_WEBHOOK_URL: invalid destination";
const BLOCKED: &str = "WEBHOOK_SSRF_BLOCKED: disallowed destination";
pub fn hosts(c: &Config) -> Vec<&str> {
    c.get("TG_WEBHOOK_ALLOWED_HOSTS")
        .unwrap_or("127.0.0.1,localhost,::1")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}
fn allowed(rule: &str, host: &str, port: u16) -> bool {
    let rule = rule.to_ascii_lowercase();
    let name = if rule.parse::<IpAddr>().is_ok() {
        rule.as_str()
    } else if let Some((n, p)) = rule.rsplit_once(':').filter(|_| !rule.ends_with(']')) {
        if p.parse::<u16>() != Ok(port) {
            return false;
        }
        n
    } else {
        &rule
    };
    if let Some(suffix) = name.strip_prefix("*.") {
        return !suffix.is_empty()
            && host.parse::<IpAddr>().is_err()
            && host != "localhost"
            && host.ends_with(&format!(".{suffix}"));
    }
    let name = if name.starts_with('[') || name.ends_with(']') {
        let Some(ip) = name.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
            return false;
        };
        return ip
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|v| v.to_string() == host);
    } else {
        name
    };
    name == host
        || name
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.to_string() == host)
}
fn global(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_documentation()
                || a == 0
                || a >= 224
                || matches!(
                    (a, b, c),
                    (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18..=19, _)
                ))
        }
        IpAddr::V6(v) => {
            let [a, b, ..] = v.segments();
            (0x2000..=0x3fff).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}
fn parse(raw: &str) -> Result<Url> {
    ensure!(
        !raw.chars()
            .any(|c| c.is_control() || c == '\\' || c.is_whitespace()),
        "{INVALID}"
    );
    let authority = raw
        .split_once("://")
        .context(INVALID)?
        .1
        .split(['/', '?', '#'])
        .next()
        .context(INVALID)?;
    ensure!(
        !authority.is_empty() && !authority.contains(['@', '%']) && !authority.ends_with(':'),
        "{INVALID}"
    );
    let url = Url::parse(raw).map_err(|_| anyhow::anyhow!(INVALID))?;
    if let Some(Host::Domain(domain)) = url.host() {
        ensure!(
            domain.len() <= 253
                && domain.split('.').all(|label| {
                    (1..=63).contains(&label.len())
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }),
            "{INVALID}"
        );
    }
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.port() != Some(0),
        "{INVALID}"
    );
    Ok(url)
}
pub fn redact(raw: &str) -> String {
    parse(raw)
        .map(|u| format!("{}/***", u.origin().ascii_serialization()))
        .unwrap_or_else(|_| "<redacted>".into())
}
pub async fn client(cfg: &Config, raw: &str) -> Result<(reqwest::Client, Url)> {
    let url = parse(raw)?;
    let port = url.port_or_known_default().context(INVALID)?;
    let (host, literal) = match url.host().context(INVALID)? {
        Host::Domain(s) => (s.to_owned(), None),
        Host::Ipv4(ip) => (ip.to_string(), Some(IpAddr::V4(ip))),
        Host::Ipv6(ip) => (ip.to_string(), Some(IpAddr::V6(ip))),
    };
    ensure!(
        hosts(cfg).iter().any(|r| allowed(r, &host, port)),
        "{BLOCKED}"
    );
    let local = host == "localhost" || literal.is_some_and(|ip| ip.to_canonical().is_loopback());
    ensure!(
        url.scheme() == "https" || (local && cfg.flag("TG_WEBHOOK_ALLOW_HTTP_LOOPBACK", true)),
        "{INVALID}"
    );
    let timeout = std::time::Duration::from_secs(
        cfg.number("TG_WEBHOOK_TIMEOUT_SEC", 10).clamp(1, 300) as u64,
    );
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(timeout);
    if literal.is_none() {
        let addrs: Vec<SocketAddr> =
            tokio::time::timeout(timeout, tokio::net::lookup_host((host.as_str(), port)))
                .await
                .ok()
                .and_then(Result::ok)
                .context(INVALID)?
                .collect();
        ensure!(
            !addrs.is_empty()
                && addrs.iter().all(|a| if local {
                    a.ip().to_canonical().is_loopback()
                } else {
                    global(a.ip())
                }),
            "{BLOCKED}"
        );
        // Pin every connection to the addresses verified above, preserving TLS SNI.
        builder = builder.resolve_to_addrs(&host, &addrs);
    }
    Ok((
        builder
            .build()
            .map_err(|_| anyhow::anyhow!("WEBHOOK_ERROR: client unavailable"))?,
        url,
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rules() {
        assert!(allowed("*.example.org:8443", "a.example.org", 8443));
        assert!(!allowed("*.example.org", "example.org", 443));
        assert!(!allowed("*.example.org:8443", "a.example.org", 443));
        assert!(allowed("[::1]:80", "::1", 80));
        assert!(!allowed("[::1]:80", "::1", 443));
        assert!(!allowed("[localhost]", "localhost", 443));
        assert!(!allowed("127.0.0.1]", "127.0.0.1", 443));
        for ip in [
            "127.0.0.1",
            "::ffff:10.0.0.1",
            "fe80::1",
            "100.64.0.1",
            "::1",
            "192.0.2.1",
            "2001:db8::1",
        ] {
            assert!(!global(ip.parse().unwrap()))
        }
    }
    #[test]
    fn secrets() {
        for url in [
            "https://user@x/",
            "https://x\\@y",
            "https://[::1%25a]/",
            "https://x\ny/",
            "https://@x/",
            "https://example.org:/",
            "https://a..example.org/",
            "https://.example.org/",
        ] {
            assert!(parse(url).is_err())
        }
        assert_eq!(redact("https://x:9443/key?a=b#c"), "https://x:9443/***")
    }
}
