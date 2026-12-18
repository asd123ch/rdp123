use std::{convert::Infallible, sync::Arc, time::Duration};

use http_body_util::Full;
use hyper::{body::Bytes, server::conn::http1, service::service_fn, Response};
use hyper_util::rt::TokioIo;
use ironrdp_client::cloud::{self, CloudPcClient};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use url::Url;

const HOST: &str = "test.wvd.microsoft.com";
const DISCOVERY: &str = "https://test.wvd.microsoft.com/api/arm/feeddiscovery";

async fn fixture() -> CloudPcClient {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let identity = rcgen::generate_simple_self_signed(vec![HOST.into()]).unwrap();
    let cert = identity.cert.der();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.clone()],
        rustls::pki_types::PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der()).into(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .tls_certs_only([reqwest::Certificate::from_der(cert).unwrap()])
        .resolve(HOST, listener.local_addr().unwrap())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    tokio::spawn(async move {
        let tls = TlsAcceptor::from(Arc::new(tls));
        while let Ok((tcp, _)) = listener.accept().await {
            let stream = tls.accept(tcp).await.unwrap();
            let service = service_fn(|request| async move {
                let headers = request.headers();
                let path = request.uri().path();
                let (status, body) = match path {
                    "/bad" => (
                        400,
                        r#"{"error":{"code":"INCOMPATIBLE_CLIENT_VERSION","message":"private@example.invalid"}}"#,
                    ),
                    "/unknown" => (
                        400,
                        r#"{"error":{"code":"private@example.invalid","message":"sensitive"}}"#,
                    ),
                    "/empty" => (200, "<TenantFeedURLs/>"),
                    "/no-content" => (204, ""),
                    "/wrong-cloud" => (
                        200,
                        r#"<TenantFeedURLs><TenantFeedURL TenantId="test" FeedURL="https://test.wvd.azure.us/webfeed"/></TenantFeedURLs>"#,
                    ),
                    "/throttled" => (429, "private@example.invalid"),
                    "/denied" => (403, "<TenantFeedURLs/>"),
                    _ if request.method() != "GET"
                        || headers["authorization"] != "Bearer fixture"
                        || !headers["user-agent"]
                            .to_str()
                            .unwrap()
                            .starts_with("com.microsoft.rdc.")
                        || headers.get("x-ms-user-agent") != headers.get("user-agent") =>
                    {
                        (400, "old client")
                    }
                    "/api/arm/feeddiscovery" => (
                        200,
                        r#"<TenantFeedURLs><TenantFeedURL TenantId="test" FeedURL="https://test.wvd.microsoft.com/list/feed"/></TenantFeedURLs>"#,
                    ),
                    "/list/feed" => (
                        200,
                        r#"<ResourceCollection><Publisher Name="Test"><Resource ID="pc"><ResourceFile URL="desktop.rdp"/></Resource></Publisher></ResourceCollection>"#,
                    ),
                    "/list/desktop.rdp" => (200, "full address:s:unsigned.invalid\r\n"),
                    _ => (404, ""),
                };
                let mut response = Response::builder().status(status);
                if path == "/throttled" {
                    response = response.header("x-ms-error-code", "TOO_MANY_REQUESTS");
                }
                Ok::<_, Infallible>(
                    response
                        .body(Full::new(Bytes::from_static(body.as_bytes())))
                        .unwrap(),
                )
            });
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        }
    });
    CloudPcClient::with_test_http(http)
}

#[tokio::test]
async fn feed_requests_send_both_client_headers_and_still_require_signed_files() {
    let client = fixture().await;
    let mut feeds = client
        .discover_avd_feeds(Url::parse(DISCOVERY).unwrap(), "fixture")
        .await
        .unwrap();
    let mut list = client
        .fetch_avd_workspace_feed(feeds.remove(0).feed_url, "fixture")
        .await
        .unwrap();
    let url = list.resources.remove(0).rdp_file_url.unwrap();
    assert_eq!(url.path(), "/list/desktop.rdp");
    assert!(matches!(
        client.download_avd_rdp_file(url, "fixture").await,
        Err(cloud::Error::InvalidRdpSignature(_))
    ));
}

#[tokio::test]
async fn feed_errors_are_distinct_from_empty_results_and_never_echo_server_data() {
    let client = fixture().await;
    let fetch = |path: &str| {
        client.discover_avd_feeds(
            Url::parse(DISCOVERY).unwrap().join(path).unwrap(),
            "fixture",
        )
    };
    let err = fetch("/bad").await.unwrap_err();
    assert!(err.to_string().contains("INCOMPATIBLE_CLIENT_VERSION"));
    assert!(!format!("{err:?} {err}").contains("private"));
    assert!(matches!(
        fetch("/unknown").await,
        Err(cloud::Error::HttpStatus(400))
    ));
    assert!(matches!(
        fetch("/denied").await,
        Err(cloud::Error::HttpStatus(403))
    ));
    assert!(fetch("/empty").await.unwrap().is_empty());
    assert!(fetch("/no-content").await.unwrap().is_empty());
    assert!(matches!(
        fetch("/wrong-cloud").await,
        Err(cloud::Error::InvalidXml(_))
    ));
    assert!(matches!(
        fetch("/throttled").await,
        Err(cloud::Error::AvdHttpStatus(429, "TOO_MANY_REQUESTS"))
    ));
    assert!(matches!(
        client
            .fetch_avd_workspace_feed(
                Url::parse(DISCOVERY).unwrap().join("/no-content").unwrap(),
                "fixture"
            )
            .await,
        Err(cloud::Error::HttpStatus(204))
    ));
}

#[test]
fn only_a_valid_empty_discovery_is_an_empty_list() {
    for body in [
        "<TenantFeedURLs />",
        "<?xml version=\"1.0\"?><TenantFeedURLs xmlns=\"urn:test\"> \n</TenantFeedURLs>",
    ] {
        assert!(cloud::parse_avd_feed_discovery_xml(body)
            .unwrap()
            .is_empty());
    }
    for body in [
        "",
        "<Error/>",
        "<TenantFeedURLs>",
        "<TenantFeedURLs><TenantFeedURL/></TenantFeedURLs>",
        "<TenantFeedURLs>Access denied</TenantFeedURLs>",
        "<TenantFeedURLs/><Error/>",
        r#"<TenantFeedURLs><TenantFeedURL TenantId="test" FeedURL="https://example.invalid/"/></TenantFeedURLs>"#,
    ] {
        assert!(cloud::parse_avd_feed_discovery_xml(body).is_err());
    }
}
