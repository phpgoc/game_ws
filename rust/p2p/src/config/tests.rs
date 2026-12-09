use super::*;

#[test]
fn generated_android_turn_secret_has_256_bits_and_passes_turn_validation() {
    let secret = generate_ephemeral_turn_secret().expect("system RNG provides an ephemeral secret");
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&secret)
        .expect("ephemeral secret is URL-safe base64");
    assert_eq!(decoded.len(), 32);
    let config = P2pServiceConfig::for_lan_embedded(0, secret.clone())
        .expect("ephemeral secret is accepted by the embedded service config");
    config.validate().expect("ICE and TURN configuration match");

    let ice = config
        .ice_for_bound_turn(SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_TURN_PORT)))
        .expect("bound TURN endpoint produces a valid ICE config");
    let event = ice
        .issue_event_at(7, 0, 1000)
        .expect("ephemeral secret signs the advertised TURN credential");
    let username = format!("{}:7", event.credential_expires_at);
    let expected_password = turn_password(&config.turn.turn_secret, &username).unwrap();
    assert_eq!(
        event.ice_servers[1].credential.as_deref(),
        Some(expected_password.as_str()),
    );
}

fn service_config(port: u16) -> P2pServiceConfig {
    P2pServiceConfig {
        ice: IceServiceConfig::new(
            vec!["stun:public.example.test:4000".into()],
            vec!["turn:public.example.test:4000?transport=udp".into()],
            "matching-turn-test-secret".into(),
            600,
        )
        .unwrap(),
        turn: EmbeddedTurnConfig::new(
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            55000,
            60000,
            "matching-turn-test".into(),
            "matching-turn-test-secret".into(),
            600,
        )
        .unwrap(),
    }
}

#[test]
fn mismatched_signing_secret_is_rejected_for_fixed_and_automatic_ports() {
    for port in [0, 3478] {
        let mut config = service_config(port);
        config.turn.turn_secret = "another-valid-turn-secret".into();
        let error = config
            .ice_for_bound_turn(SocketAddr::from((Ipv4Addr::LOCALHOST, 3478)))
            .expect_err("signaling and embedded TURN must share one signing secret");
        assert!(error.to_string().contains("secret"));
        assert!(!format!("{error:#}").contains(&config.turn.turn_secret));
        assert!(!format!("{error:#}").contains(&config.ice.turn_secret));
    }
}

#[test]
fn mismatched_credential_lifetime_is_rejected_for_fixed_and_automatic_ports() {
    for port in [0, 3478] {
        for ttl in [300, 1200] {
            let mut config = service_config(port);
            config.turn.credential_ttl_seconds = ttl;
            let error = config
                .ice_for_bound_turn(SocketAddr::from((Ipv4Addr::LOCALHOST, 3478)))
                .expect_err("the advertised lifetime must match TURN verification");
            assert!(error.to_string().contains("TTL"));
        }
    }
}

#[test]
fn consistent_fixed_port_config_preserves_custom_public_urls_and_credentials() {
    let config = service_config(3478);
    let ice = config
        .ice_for_bound_turn(SocketAddr::from((Ipv4Addr::LOCALHOST, 3478)))
        .unwrap();
    let event = ice.issue_event_at(7, 0, 1000).unwrap();
    assert_eq!(event.ice_servers[0].urls, config.ice.stun_urls);
    assert_eq!(event.ice_servers[1].urls, config.ice.turn_urls);
    assert_eq!(event.credential_expires_at, "1600");
    assert_eq!(
        event.ice_servers[1].credential.as_deref(),
        Some(
            turn_password(&config.turn.turn_secret, "1600:7")
                .unwrap()
                .as_str()
        ),
    );
}
