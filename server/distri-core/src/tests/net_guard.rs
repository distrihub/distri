//! Outbound requests only reach public addresses (T69).

use std::net::IpAddr;

use crate::net_guard::{is_internal_hostname, is_public_ip, is_refused, FetchError, Guard};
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
        // v4 inside v6: mapped, translated, compatible, NAT64, 6to4
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "::ffff:10.0.0.1",
        "::ffff:0:127.0.0.1",
        "::127.0.0.1",
        "64:ff9b::a9fe:a9fe",
        "64:ff9b::7f00:1",
        "64:ff9b:1::a00:1",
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
    let open = Guard::current();
    assert!(open.allows_private(), "distri-core's tests start allowed");
    assert!(open.check_url_str("http://127.0.0.1/").is_ok());
    assert!(open.check_url_str("file:///etc/hosts").is_err());
}

async fn refused(url: &str) -> bool {
    let g = Guard::STRICT;
    match g.send(g.client().get(url)).await {
        Err(e) => e.is_refused(),
        Ok(_) => false,
    }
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
async fn a_name_that_resolves_to_a_private_address_is_refused_at_lookup() {
    // `localhost` would also be refused by name; the resolver refuses it by
    // its addresses too.
    let err = crate::net_guard::resolve_checked("localhost", Guard::STRICT)
        .await
        .unwrap_err();
    assert!(is_refused(err.as_ref()));

    // A client whose request skips the URL check still refuses at lookup.
    let res = Guard::STRICT
        .client()
        .get("http://localhost:9/")
        .send()
        .await
        .unwrap_err();
    assert!(FetchError::from(res).is_refused());
}

#[tokio::test]
async fn a_redirect_to_a_private_address_is_refused() {
    // The first hop is a test server (allowed through `current`), the
    // redirect target is checked by the strict policy it carries.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", "http://169.254.169.254/latest/"),
        )
        .mount(&server)
        .await;
    let client = reqwest::Client::builder()
        .redirect(Guard::STRICT.redirect_policy(None))
        .build()
        .unwrap();
    let err = client.get(server.uri()).send().await.unwrap_err();
    assert!(FetchError::from(err).is_refused());

    for target in ["http://[::1]/", "http://localhost/", "http://10.1.1.1/"] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", target))
            .mount(&server)
            .await;
        let err = client.get(server.uri()).send().await.unwrap_err();
        assert!(
            FetchError::from(err).is_refused(),
            "redirect to {target} followed"
        );
    }
}
