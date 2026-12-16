//! Where a workspace secret may be sent (T7145): its `allowed_hosts`.
//!
//! An entry is a host the secret may go to over `https`: `api.example.com`
//! (port 443) or `api.example.com:8443`. An entry written `http://host` (or
//! `http://host:port`) also allows plain http to that host; hosts write it
//! only where an agent already called that host over http. Hosts compare as
//! the URL standard reads them (case, IDNA, IPv6 brackets), the same parser
//! the request is sent with. An entry with anything else in it (a path, a
//! user, a query, whitespace, another scheme) matches nothing.
//!
//! A list names hosts, not where in the request the secret goes: it should
//! name hosts that serve one tenant, not one that stores or echoes what any
//! caller sends.

use url::Url;

/// `(scheme, host, port)` of an entry, or `None` when it is not one.
fn parse_entry(entry: &str) -> Option<(&'static str, String, u16)> {
    let entry = entry.trim();
    let (scheme, rest) = match entry.get(..7) {
        Some(p) if p.eq_ignore_ascii_case("http://") => ("http", &entry[7..]),
        _ => ("https", entry),
    };
    if rest.is_empty()
        || rest.chars().any(char::is_whitespace)
        || rest.contains(['/', '\\', '@', '?', '#'])
        || rest.contains("://")
    {
        return None;
    }
    let parsed = Url::parse(&format!("{scheme}://{rest}")).ok()?;
    Some((scheme, parsed.host_str()?.to_string(), parsed.port_or_known_default()?))
}

/// An entry, normalized as stored and shown: `host`, `host:port` (a port
/// other than 443), or `http://host[:port]` (a port other than 80). `None`
/// when it is not an entry.
pub fn normalize_host_entry(entry: &str) -> Option<String> {
    let (scheme, host, port) = parse_entry(entry)?;
    Some(match (scheme, port) {
        ("https", 443) => host,
        ("https", p) => format!("{host}:{p}"),
        (_, 80) => format!("http://{host}"),
        (_, p) => format!("http://{host}:{p}"),
    })
}

/// Whether `url` may carry a secret whose allowed hosts are `hosts`.
pub fn host_allowed(url: &str, hosts: &[String]) -> bool {
    let Ok(target) = Url::parse(url) else {
        return false;
    };
    let scheme = match target.scheme() {
        "https" => "https",
        "http" => "http",
        _ => return false,
    };
    let (Some(host), Some(port)) = (target.host_str(), target.port_or_known_default()) else {
        return false;
    };
    hosts
        .iter()
        .filter_map(|e| parse_entry(e))
        .any(|(s, h, p)| s == scheme && h == host && p == port)
}

/// The host a request names, for a refusal: the host of the URL as written,
/// before any `$NAME` in it is filled in. When the host itself is a `$NAME`
/// (or does not parse), a placeholder: a refusal never shows a secret.
pub fn named_host(url_template: &str) -> String {
    Url::parse(url_template)
        .ok()
        .and_then(|u| {
            let host = u.host_str()?.to_string();
            let shown = match (u.scheme(), u.port()) {
                ("https", None) => host,
                ("https", Some(p)) => format!("{host}:{p}"),
                (s, None) => format!("{s}://{host}"),
                (s, Some(p)) => format!("{s}://{host}:{p}"),
            };
            (!shown.contains('$')).then_some(shown)
        })
        .unwrap_or_else(|| "the host this request names".to_string())
}

/// What a caller is told when a secret may not go where they asked: what
/// to do, never the value.
pub fn refusal(name: &str, allowed: &[String], host: &str) -> String {
    if allowed.is_empty() {
        format!("This secret ({name}) can't be sent to any host yet. Ask an admin to allow {host}.")
    } else {
        format!(
            "This secret ({name}) can only be sent to: {}. Ask an admin to allow {host}.",
            allowed.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(list: &[&str]) -> Vec<String> {
        list.iter().map(|h| h.to_string()).collect()
    }

    #[test]
    fn https_host_and_port() {
        let crm = hosts(&["crm.example.com"]);
        assert!(host_allowed("https://crm.example.com/v1/x?q=1", &crm));
        assert!(host_allowed("https://CRM.Example.com:443/", &crm));
        assert!(host_allowed("https://crm.example.com/", &hosts(&["CRM.EXAMPLE.COM"])));
        assert!(!host_allowed("http://crm.example.com/", &crm));
        assert!(!host_allowed("https://evil.example/", &crm));
        assert!(!host_allowed("https://a.crm.example.com/", &crm));
        assert!(!host_allowed("https://crm.example.com.evil.example/", &crm));
        assert!(!host_allowed("https://crm.example.com:8443/", &crm));
        assert!(host_allowed("https://crm.example.com:8443/", &hosts(&["crm.example.com:8443"])));
        assert!(!host_allowed("https://crm.example.com@evil.example/", &crm));
        assert!(!host_allowed("https://crm.example.com/", &[]));
        assert!(!host_allowed("not a url", &crm));
        assert!(!host_allowed("ftp://crm.example.com/", &crm));
    }

    #[test]
    fn an_http_entry_allows_plain_http_to_that_host_only() {
        let plain = hosts(&["http://legacy.example.com"]);
        assert!(host_allowed("http://legacy.example.com/x", &plain));
        assert!(!host_allowed("https://legacy.example.com/x", &plain));
        assert!(!host_allowed("http://legacy.example.com:8080/x", &plain));
        assert!(host_allowed("http://legacy.example.com:8080/x", &hosts(&["HTTP://legacy.example.com:8080"])));
        assert!(!host_allowed("http://other.example.com/x", &plain));
    }

    #[test]
    fn entries_normalize_as_the_check_reads_them() {
        for (entry, want) in [
            (" CRM.Example.com ", "crm.example.com"),
            ("crm.example.com:443", "crm.example.com"),
            ("crm.example.com:8443", "crm.example.com:8443"),
            ("[::1]:8443", "[::1]:8443"),
            ("http://Legacy.example.com:80", "http://legacy.example.com"),
            ("http://legacy.example.com:8080", "http://legacy.example.com:8080"),
        ] {
            assert_eq!(normalize_host_entry(entry).as_deref(), Some(want), "{entry:?}");
        }
        for bad in [
            "https://crm.example.com",
            "ftp://crm.example.com",
            "crm.example.com/x",
            "http://crm.example.com/x",
            "a b",
            "u@crm.example.com",
            "crm.example.com\\x",
            "",
            "http://",
            "crm.example.com:99999",
        ] {
            assert_eq!(normalize_host_entry(bad), None, "{bad:?}");
            assert!(!host_allowed("https://crm.example.com/", &hosts(&[bad])), "{bad:?}");
        }
    }

    #[test]
    fn a_refusal_names_the_written_host_never_a_value() {
        assert_eq!(named_host("https://evil.example/x?k=$KEY"), "evil.example");
        assert_eq!(named_host("http://evil.example:8080/x"), "http://evil.example:8080");
        assert_eq!(named_host("https://$KEY.example/x"), "the host this request names");
        assert_eq!(named_host("$BASE/x"), "the host this request names");
        assert_eq!(
            refusal("$CRM_KEY", &hosts(&["crm.example.com"]), "evil.example"),
            "This secret ($CRM_KEY) can only be sent to: crm.example.com. Ask an admin to allow evil.example."
        );
        assert_eq!(
            refusal("$CRM_KEY", &[], "evil.example"),
            "This secret ($CRM_KEY) can't be sent to any host yet. Ask an admin to allow evil.example."
        );
    }
}
