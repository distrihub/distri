//! Outbound requests only reach public addresses (T69).

use std::net::IpAddr;

use std::net::SocketAddr;
use std::sync::Arc;

use crate::net_guard::{
    check_resolved, is_internal_hostname, is_public_ip, is_refused, is_trusted_url,
    resolve_checked, trust_url_prefix, Guard, Lookup, LookupFuture,
};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

#[test]
fn non_public_addresses_are_refused() {
    for a in [
        "127.0.0.1",
        "127.255.0.9",
        "10.1.2.3",
        "172.16.0.1",
        "172.31.255.255",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "100.127.255.255",
        "0.0.0.0",
        "0.1.2.3",
        "224.0.0.1",
        "255.255.255.255",
        "240.0.0.1",
        "192.0.2.1",
        "198.51.100.1",
        "203.0.113.1",
        "198.18.0.1",
        "192.0.0.8",
        "::1",
        "::",
        "fc00::1",
        "fd00:ec2::254",
        "fe80::1",
        "fec0::1",
        "ff02::1",
        "2001:db8::1",
        // 3fff::/20 documentation (RFC 9637)
        "3fff::1",
        "3fff:fff:ffff::1",
        // v4 inside v6: mapped, translated, compatible, NAT64, 6to4
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "::ffff:10.0.0.1",
        "::ffff:0:127.0.0.1",
        "::127.0.0.1",
        "64:ff9b::a9fe:a9fe",
        "64:ff9b::7f00:1",
        "64:ff9b:1::a00:1",
        // local-use NAT64 is refused even when its tail is a public v4
        "64:ff9b:1::808:808",
        "64:ff9b:1:ffff::808:808",
        "2002:7f00:1::",
        "2002:a9fe:a9fe::1",
    ] {
        assert!(!is_public_ip(ip(a)), "{a} must be refused");
    }
}

#[test]
fn public_addresses_are_allowed() {
    for a in [
        "8.8.8.8",
        "1.1.1.1",
        "93.184.216.34",
        "172.32.0.1",
        "100.128.0.1",
        "2606:4700:4700::1111",
        "2a00:1450:4001::200e",
        "::ffff:8.8.8.8",
        "64:ff9b::808:808",
        "2002:808:808::1",
        // just outside 3fff::/20
        "3fff:1000::1",
    ] {
        assert!(is_public_ip(ip(a)), "{a} must be allowed");
    }
}

#[test]
fn internal_host_names_are_refused() {
    for h in [
        "localhost",
        "LOCALHOST.",
        "api.localhost",
        "printer.local",
        "redis.default.svc",
        "redis.default.svc.cluster.local",
        "metadata.google.internal",
        "router.lan",
        "nas.home.arpa",
        "postgres",
        "",
    ] {
        assert!(is_internal_hostname(h), "{h} must be refused");
    }
    for h in ["example.com", "api.github.com", "localhost.example.com"] {
        assert!(!is_internal_hostname(h), "{h} must be allowed");
    }
}

#[test]
fn urls_are_checked_before_any_lookup() {
    let g = Guard::STRICT;
    for u in [
        "http://127.0.0.1/",
        "http://127.1:8080/",
        "http://2130706433/",
        "http://0x7f000001/",
        "http://10.0.0.5/x",
        "http://169.254.169.254/latest/meta-data/",
        "http://[::1]/",
        "http://[::ffff:127.0.0.1]/",
        "http://[::ffff:a9fe:a9fe]/",
        "http://[fd00:ec2::254]/",
        "http://localhost:3000/",
        "http://internal-service/",
        "ftp://example.com/",
        "file:///etc/hosts",
        "gopher://example.com/",
    ] {
        assert!(g.check_url_str(u).is_err(), "{u} must be refused");
    }
    for u in [
        "https://example.com/",
        "http://8.8.8.8/",
        "https://[2606:4700:4700::1111]/",
    ] {
        assert!(g.check_url_str(u).is_ok(), "{u} must be allowed");
    }
}

#[test]
fn the_test_switch_allows_private_but_not_other_schemes() {
    // distri's test runs set DISTRI_ALLOW_PRIVATE_FETCH (.cargo/config.toml).
    let open = Guard::current();
    assert!(
        open.allows_private(),
        "the test run allows private addresses"
    );
    assert!(open.check_url_str("http://127.0.0.1/").is_ok());
    assert!(open.check_url_str("file:///etc/hosts").is_err());
}

async fn refused(url: &str) -> bool {
    match Guard::STRICT.client().get(url).send().await {
        Err(e) => e.is_refused(),
        Ok(_) => false,
    }
}

/// A lookup that answers `addr` for every name.
fn stub_lookup(addr: SocketAddr) -> Lookup {
    Arc::new(move |_host: String| -> LookupFuture { Box::pin(async move { Ok(vec![addr]) }) })
}

#[tokio::test]
async fn a_strict_client_refuses_private_destinations() {
    // A live server on loopback: the strict client never reaches it.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    assert!(refused(&server.uri()).await, "{} reached", server.uri());
    for u in [
        "http://10.0.0.1/",
        "http://169.254.169.254/",
        "http://[::1]/",
        "http://[::ffff:127.0.0.1]/",
    ] {
        assert!(refused(u).await, "{u} reached");
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_public_looking_name_that_resolves_to_a_private_address_is_refused() {
    // The name passes the name rules; only its address gives it away.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let addr = *server.address();
    let url = format!("http://api.example.com:{}/", addr.port());
    assert!(Guard::STRICT.check_url_str(&url).is_ok());

    // The check on what a lookup answered.
    for private in ["127.0.0.1:0", "10.0.0.7:0", "169.254.169.254:0", "[::1]:0"] {
        let a: SocketAddr = private.parse().unwrap();
        let err = check_resolved("api.example.com", &[a], Guard::STRICT).unwrap_err();
        assert!(is_refused(err.as_ref()), "{private}");
    }
    // A name with one private record among public ones is refused whole.
    let mixed: Vec<SocketAddr> = vec!["8.8.8.8:0".parse().unwrap(), "10.0.0.1:0".parse().unwrap()];
    assert!(check_resolved("api.example.com", &mixed, Guard::STRICT).is_err());
    assert!(check_resolved("api.example.com", &mixed[..1], Guard::STRICT).is_ok());

    // A strict client whose lookup answers the loopback server never reaches it.
    let strict = Guard::STRICT
        .client_builder_with_lookup(stub_lookup(addr))
        .build()
        .unwrap();
    let err = strict.get(&url).send().await.unwrap_err();
    assert!(err.is_refused(), "{err:?}");
    assert!(server.received_requests().await.unwrap().is_empty());

    // The same stub with private addresses allowed does reach it: the stub is
    // what the client connects to.
    let open = Guard::current()
        .client_builder_with_lookup(stub_lookup(addr))
        .build()
        .unwrap();
    assert_eq!(open.get(&url).send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn internal_names_are_refused_at_lookup() {
    let err = resolve_checked("localhost", Guard::STRICT)
        .await
        .unwrap_err();
    assert!(is_refused(err.as_ref()));
}

#[tokio::test]
async fn a_redirect_to_a_private_address_is_refused() {
    // The first hop is a local test server (allowed); every redirect hop is
    // checked strictly.
    for target in [
        "http://169.254.169.254/latest/",
        "http://[::1]/",
        "http://[::ffff:127.0.0.1]/",
        "http://localhost/",
        "http://10.1.1.1/",
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", target))
            .mount(&server)
            .await;
        let client = Guard::current()
            .client_builder()
            .strict_redirects()
            .build()
            .unwrap();
        let err = client.get(server.uri()).send().await.unwrap_err();
        assert!(err.is_refused(), "redirect to {target} followed: {err:?}");
    }
}

#[test]
fn library_clients_check_their_base_url() {
    let g = Guard::STRICT;
    for base in [
        "http://127.0.0.1:11434/v1",
        "http://169.254.169.254",
        "http://localhost:8080",
    ] {
        assert!(g
            .client_builder()
            .build_for_base_url(base)
            .unwrap_err()
            .is_refused());
        assert!(g
            .reqwest012_client(Some(base), true, None)
            .unwrap_err()
            .is_refused());
    }
    assert!(g
        .client_builder()
        .build_for_base_url("https://api.openai.com/v1")
        .is_ok());
    assert!(g
        .reqwest012_client(Some("https://api.anthropic.com"), true, None)
        .is_ok());
}

#[test]
fn trusted_prefixes_cover_only_their_path() {
    trust_url_prefix("http://127.0.0.1:1341/mcp-apps/");
    let ok = |u: &str| is_trusted_url(&reqwest::Url::parse(u).unwrap());
    assert!(ok("http://127.0.0.1:1341/mcp-apps/browser"));
    assert!(!ok("http://127.0.0.1:1341/v1/agents"));
    assert!(!ok("http://127.0.0.1:1341/mcp-apps/../v1/agents"));
    assert!(!ok("http://127.0.0.1:1342/mcp-apps/browser"));
}
