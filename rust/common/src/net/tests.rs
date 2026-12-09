use std::net::Ipv4Addr;

use super::resolve_host;

#[test]
fn resolve_host_accepts_ipv4_literal() {
    assert_eq!(
        resolve_host(Some("127.0.0.1".to_string())).unwrap(),
        Ipv4Addr::LOCALHOST
    );
}

#[test]
fn resolve_host_rejects_invalid_literal() {
    let error = resolve_host(Some("localhost".to_string())).unwrap_err();
    assert_eq!(error.to_string(), "invalid host: localhost");
}

#[test]
fn resolve_host_uses_a_private_interface_when_one_is_available() {
    match resolve_host(None) {
        Ok(host) => assert!(host.is_private()),
        Err(error) => assert_eq!(error.to_string(), "no private ipv4 found"),
    }
}
