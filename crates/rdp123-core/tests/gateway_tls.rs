use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use ironrdp_mstsgu::{GwClient, GwConnectTarget, GwErrorKind};
use rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

#[tokio::test]
async fn untrusted_gateways_and_https_proxies_cannot_receive_credentials() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    if let Ok(endpoint) = std::env::var("RDP123_TEST_GATEWAY_ENDPOINT") {
        let target = GwConnectTarget {
            gw_endpoint: endpoint,
            gw_user: "fixture-user".into(),
            gw_pass: "fixture-password".into(),
            smart_card: None,
            server: "internal.invalid".into(),
        };
        let result = GwClient::connect_with_port_and_strict_consent(
            &target,
            "test-client",
            3391,
            &mut |_| panic!("an untrusted gateway cannot ask for consent"),
        )
        .await;
        assert!(matches!(result, Err(ref error) if matches!(error.kind(), GwErrorKind::Tls)));
        return;
    }

    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![identity.cert.der().clone()],
        PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der()).into(),
    )
    .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    for via_proxy in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        // Use a child process so the test does not change proxy variables of concurrent tests.
        let child = tokio::task::spawn_blocking(move || {
            let proxy = format!("https://proxy-user:fixture-pass@{address}");
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "untrusted_gateways_and_https_proxies_cannot_receive_credentials",
                    "--nocapture",
                ])
                .env(
                    "RDP123_TEST_GATEWAY_ENDPOINT",
                    if via_proxy {
                        "gateway.invalid".into()
                    } else {
                        address
                    },
                )
                .env("HTTPS_PROXY", &proxy)
                .env("https_proxy", &proxy)
                .env("NO_PROXY", if via_proxy { "" } else { "*" })
                .env("no_proxy", if via_proxy { "" } else { "*" })
                .status()
                .unwrap()
        });
        let acceptor = acceptor.clone();
        tokio::time::timeout(Duration::from_secs(10), async {
            let (tcp, _) = listener.accept().await.unwrap();
            assert!(
                acceptor.accept(tcp).await.is_err(),
                "no authenticated HTTP before trusted TLS"
            );
            assert!(child.await.unwrap().success());
        })
        .await
        .unwrap();
    }
}
