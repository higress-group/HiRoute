//! Explicit browser origins on the primary enterprise console listener.
use http::{HeaderMap, header};
use std::{env, net::SocketAddr};

const CONFIG: &str = "HIROUTE_MANAGEMENT_CONSOLE_ORIGINS";
const INVALID: &str =
    "HIROUTE_MANAGEMENT_CONSOLE_ORIGINS requires comma-separated HTTP(S) DNS origins";

pub(super) struct ProxyOrigin {
    scheme: &'static str,
    authority: String,
    authority_with_port: String,
}

impl ProxyOrigin {
    pub(super) fn from_environment() -> Result<Vec<Self>, &'static str> {
        match env::var(CONFIG) {
            Ok(value) => Self::parse_list(&value),
            Err(env::VarError::NotPresent) => Ok(Vec::new()),
            Err(env::VarError::NotUnicode(_)) => Err(INVALID),
        }
    }

    pub(super) fn parse_list(value: &str) -> Result<Vec<Self>, &'static str> {
        if value.trim().is_empty() {
            return Ok(Vec::new());
        }
        value
            .split(',')
            .map(|entry| Self::parse(entry.trim()).ok_or(INVALID))
            .collect()
    }

    fn parse(value: &str) -> Option<Self> {
        let (scheme, authority, default_port) = if let Some(host) = value.strip_prefix("https://") {
            ("https://", host, 443)
        } else {
            ("http://", value.strip_prefix("http://")?, 80)
        };
        let (name, port) = match authority.split_once(':') {
            Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => {
                (name, port.parse::<u16>().ok()?)
            }
            Some(_) => return None,
            None => (authority, default_port),
        };
        let name = name.to_ascii_lowercase();
        if port == 0 || !valid_proxy_name(&name) {
            return None;
        }
        let authority_with_port = format!("{name}:{port}");
        Some(Self {
            scheme,
            authority: if port == default_port {
                name
            } else {
                authority_with_port.clone()
            },
            authority_with_port,
        })
    }

    fn matches_authority(&self, host: &str) -> bool {
        host.eq_ignore_ascii_case(&self.authority)
            || host.eq_ignore_ascii_case(&self.authority_with_port)
    }
}

fn valid_proxy_name(name: &str) -> bool {
    let last = name.rsplit('.').next().unwrap_or_default();
    name.len() <= 253
        && name != "localhost" && !name.ends_with(".localhost")
        // Numeric final labels can be interpreted as IPv4 addresses by browsers.
        && !last.bytes().all(|b| b.is_ascii_digit())
        && !last.strip_prefix("0x").is_some_and(|n| n.bytes().all(|b| b.is_ascii_hexdigit()))
        && name.split('.').all(|label| {
            !label.is_empty() && label.len() <= 63
                && !label.starts_with('-') && !label.ends_with('-')
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .map(|v| v.to_str())
        .transpose()
        .map_err(|_| ())?;
    if values.next().is_some() {
        return Err(());
    }
    Ok(value)
}

/// Return the checked browser origin, including when a same-origin GET omits Origin.
pub(super) fn admitted_origin(
    headers: &HeaderMap,
    local: SocketAddr,
    advertised: Option<SocketAddr>,
    proxies: &[ProxyOrigin],
) -> Option<String> {
    let host = single_header(headers, header::HOST.as_str()).ok()??;
    let origin = single_header(headers, header::ORIGIN.as_str()).ok()?;
    if !matches!(
        single_header(headers, "sec-fetch-site").ok()?,
        None | Some("same-origin" | "none")
    ) {
        return None;
    }

    let mut allowed = vec![super::auth::authority(local), local.to_string()];
    if let Some(address) = advertised {
        allowed.extend([super::auth::authority(address), address.to_string()]);
    }
    if local.ip().is_loopback() {
        allowed.extend([
            format!("127.0.0.1:{}", local.port()),
            format!("localhost:{}", local.port()),
            format!("[::1]:{}", local.port()),
        ]);
        if local.port() == 80 {
            allowed.extend(["127.0.0.1".into(), "localhost".into(), "[::1]".into()]);
        }
    }
    if allowed.iter().any(|a| a == host) {
        let authority = normalize_http(host, local.port());
        if origin.is_some_and(|value| {
            value
                .strip_prefix("http://")
                .map(|h| normalize_http(h, local.port()))
                != Some(authority)
        }) {
            return None;
        }
        return Some(format!("http://{authority}"));
    }

    let entry = proxies.iter().find(|entry| {
        entry.matches_authority(host)
            && origin.is_none_or(|value| {
                value
                    .strip_prefix(entry.scheme)
                    .is_some_and(|authority| entry.matches_authority(authority))
            })
    })?;
    Some(format!("{}{}", entry.scheme, entry.authority))
}

fn normalize_http(host: &str, port: u16) -> &str {
    if port == 80 {
        host.strip_suffix(":80").unwrap_or(host)
    } else {
        host
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_list_fails_as_a_whole_and_empty_list_is_disabled() {
        assert!(ProxyOrigin::parse_list(" ").unwrap().is_empty());
        for invalid in [
            "",
            "example.test",
            "ftp://example.test",
            "https://*.test",
            "https://example.test/",
            "https://example.test?x",
            "https://example.test#x",
            "https://user@example.test",
            "https://127.0.0.1",
            "https://[::1]",
            "https://LOCALHOST",
            "http://example..test",
            "http://example.test.",
            "http://-example.test",
            "http://example.test:65536",
            "http://example.test:0",
            "http://example.test:",
            "http://example.test:+80",
        ] {
            assert!(ProxyOrigin::parse_list(&format!("https://good.test,{invalid}")).is_err());
        }
    }

    #[test]
    fn proxy_matches_one_configured_scheme_host_and_port() {
        let proxies = ProxyOrigin::parse_list(
            "https://Console.Test:443, http://east.test:8081, http://west.test",
        )
        .unwrap();
        let local = "127.0.0.1:5838".parse().unwrap();
        let mut headers = HeaderMap::new();
        for (host, origin, expected) in [
            (
                "CONSOLE.test",
                Some("https://console.test:443"),
                Some("https://console.test"),
            ),
            ("console.test:443", None, Some("https://console.test")),
            (
                "east.test:8081",
                Some("http://east.test:8081"),
                Some("http://east.test:8081"),
            ),
            (
                "west.test:80",
                Some("http://WEST.test"),
                Some("http://west.test"),
            ),
            ("east.test", Some("http://east.test"), None),
            ("east.test:8081", Some("http://west.test"), None),
            ("east.test:8081", Some("http://east.test:8081:80"), None),
            ("west.test", Some("https://west.test"), None),
            ("west.test", Some("null"), None),
        ] {
            headers.insert(header::HOST, host.parse().unwrap());
            headers.remove(header::ORIGIN);
            if let Some(origin) = origin {
                headers.insert(header::ORIGIN, origin.parse().unwrap());
            }
            assert_eq!(
                admitted_origin(&headers, local, None, &proxies).as_deref(),
                expected
            );
        }
        headers.remove(header::ORIGIN);
        headers.append(header::HOST, "west.test".parse().unwrap());
        assert!(admitted_origin(&headers, local, None, &proxies).is_none());
    }

    #[test]
    fn host_origin_and_fetch_site_are_port_exact() {
        let local = "127.0.0.1:5838".parse().unwrap();
        let mut h = http::HeaderMap::new();
        h.insert(header::HOST, "127.0.0.1:5838".parse().unwrap());
        assert!(admitted_origin(&h, local, None, &[]).is_some());
        h.insert(header::ORIGIN, "http://127.0.0.1:5839".parse().unwrap());
        assert!(admitted_origin(&h, local, None, &[]).is_none());
        h.insert(header::ORIGIN, "http://127.0.0.1:5838".parse().unwrap());
        assert!(admitted_origin(&h, local, None, &[]).is_some());
        h.insert("sec-fetch-site", "same-site".parse().unwrap());
        assert!(admitted_origin(&h, local, None, &[]).is_none());
        h.remove("sec-fetch-site");
        h.insert(header::HOST, "evil.example:5838".parse().unwrap());
        assert!(admitted_origin(&h, local, None, &[]).is_none());
    }

    #[test]
    fn advertisement_is_explicit_port_exact_and_default_http_port_works() {
        let mut headers = http::HeaderMap::new();
        let local = "198.51.100.1:5838".parse().unwrap();
        let advertised = "192.0.2.1:5838".parse().unwrap();
        headers.insert(header::HOST, "192.0.2.1:5838".parse().unwrap());
        assert!(admitted_origin(&headers, local, None, &[]).is_none());
        assert!(admitted_origin(&headers, local, Some(advertised), &[]).is_some());
        headers.insert(header::HOST, "192.0.2.1:5839".parse().unwrap());
        assert!(admitted_origin(&headers, local, Some(advertised), &[]).is_none());
        for (host, origin) in [
            ("192.0.2.1", "http://192.0.2.1"),
            ("192.0.2.1:80", "http://192.0.2.1"),
            ("192.0.2.1", "http://192.0.2.1:80"),
        ] {
            headers.insert(header::HOST, host.parse().unwrap());
            headers.insert(header::ORIGIN, origin.parse().unwrap());
            assert!(
                admitted_origin(
                    &headers,
                    "198.51.100.1:80".parse().unwrap(),
                    Some("192.0.2.1:80".parse().unwrap()),
                    &[]
                )
                .is_some()
            );
        }
    }
}
