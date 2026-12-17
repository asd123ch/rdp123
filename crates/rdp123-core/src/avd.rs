//! Experimental public-cloud Azure Virtual Desktop. Accounts and launch files
//! belong to the current app process, never to the saved connections document.
use std::{sync::Arc, time::Duration};

use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ironrdp_client::{
    avd::{AvdGatewayChallenge, AvdHostPopTokenRequest, AvdTokenProvider},
    cloud::{self, AvdResourceKind, CloudPcClient},
    config::{Config, ConfigBuilder, TransportKind},
};
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_propertyset::PropertySet;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use url::Url;
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::rdsaad::{
    authorization_code, random_state, AUTHORIZE_ENDPOINT, CLIENT_ID, REDIRECT_URI, TOKEN_ENDPOINT,
};
use crate::{profile, rdp_file};

const SCOPE: &str = "https://www.wvd.microsoft.com/.default offline_access openid profile";
const SIGN_IN_AGAIN: &str = "Azure sign-in expired or was refused. Sign in again under Workspaces.";

pub struct SignIn {
    state: String,
    verifier: Zeroizing<String>,
}

impl SignIn {
    pub fn begin() -> Result<(Self, String, String)> {
        let state = random_state()?;
        let verifier = Zeroizing::new(random_state()?);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = Url::parse(AUTHORIZE_ENDPOINT)?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", CLIENT_ID),
            ("redirect_uri", REDIRECT_URI),
            ("response_type", "code"),
            ("response_mode", "query"),
            ("scope", SCOPE),
            ("prompt", "select_account"),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        Ok((Self { state, verifier }, url.into(), REDIRECT_URI.into()))
    }

    pub async fn finish(self, redirect: String) -> Result<Account> {
        let code = Zeroizing::new(
            authorization_code(&redirect, &self.state)
                .map_err(|_| anyhow::anyhow!("Microsoft sign-in cancelled or invalid."))?,
        );
        let mut tokens = token_request(
            TOKEN_ENDPOINT,
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", REDIRECT_URI),
                ("scope", SCOPE),
            ],
        )
        .await?;
        let refresh = tokens
            .refresh_token
            .take()
            .filter(|s| !s.is_empty())
            .context(SIGN_IN_AGAIN)?;
        Ok(Account(Arc::new(Tokens {
            label: tokens
                .id_token
                .as_deref()
                .and_then(username_hint)
                .or_else(|| username_hint(&tokens.access_token)),
            refresh: Mutex::new(Zeroizing::new(refresh)),
            first: Mutex::new(Some(Zeroizing::new(std::mem::take(
                &mut tokens.access_token,
            )))),
        })))
    }
}

#[derive(Deserialize, ZeroizeOnDrop)]
struct Response {
    id_token: Option<String>,
    access_token: String,
    refresh_token: Option<String>,
}

async fn token_request(endpoint: &str, pairs: &[(&str, &str)]) -> Result<Response> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut fields = pairs.to_vec();
    fields.push(("client_id", CLIENT_ID));
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .build()?
        .post(endpoint)
        .form(&fields)
        .send()
        .await
        .context("Cannot reach Microsoft sign-in.")?;
    ensure!(response.status().is_success(), SIGN_IN_AGAIN);
    let response: Response = response
        .json()
        .await
        .context("Invalid Microsoft sign-in response.")?;
    ensure!(!response.access_token.is_empty(), SIGN_IN_AGAIN);
    Ok(response)
}

// IronRDP's default OAuth provider writes a JSON refresh-token cache. Reuse the
// Mac sign-in instead and keep rotating refresh tokens only in memory.
struct Tokens {
    label: Option<String>,
    refresh: Mutex<Zeroizing<String>>,
    first: Mutex<Option<Zeroizing<String>>>,
}

fn token_endpoint(authority: &str) -> Result<String> {
    let authority = ironrdp_client::avd::normalize_oauth_authority(authority)?;
    let tenant = authority
        .strip_prefix("https://login.microsoftonline.com/")
        .context("Unexpected Microsoft authority.")?;
    ensure!(
        matches!(tenant, "common" | "organizations") || uuid::Uuid::parse_str(tenant).is_ok(),
        "Invalid Azure tenant."
    );
    Ok(format!(
        "https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token"
    ))
}

impl Tokens {
    async fn exchange(&self, endpoint: &str, scope: &str, proof: Option<&str>) -> Result<String> {
        let mut refresh = self.refresh.lock().await;
        let mut fields = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh.as_str()),
            ("scope", scope),
        ];
        if let Some(proof) = proof {
            fields.push(("req_cnf", proof));
        }
        let mut tokens = token_request(endpoint, &fields).await?;
        if let Some(next) = tokens.refresh_token.take().filter(|s| !s.is_empty()) {
            *refresh = Zeroizing::new(next);
        }
        Ok(std::mem::take(&mut tokens.access_token))
    }
}

// An open window must not retain a removed account's refresh token.
struct SessionTokens(std::sync::Weak<Tokens>);

impl SessionTokens {
    fn exchange(&self, authority: &str, scope: &str, proof: Option<&str>) -> Result<String> {
        let endpoint = token_endpoint(authority)?;
        let tokens = self.0.upgrade().context(SIGN_IN_AGAIN)?;
        // The session runtime can stop polling when the window closes. Drive
        // this worker's request timeout independently, as IronRDP does.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(tokens.exchange(&endpoint, scope, proof))
    }
}

impl AvdTokenProvider for SessionTokens {
    // IronRDP calls these synchronous hooks on its blocking worker pool.
    fn acquire_gateway_token(&self, request: &AvdGatewayChallenge) -> Result<(String, String)> {
        ensure!(
            request.client_id == CLIENT_ID
                && request.resource.trim_end_matches('/') == "https://www.wvd.microsoft.com",
            "Unexpected Azure gateway resource."
        );
        let token = self.exchange(&request.authority, SCOPE, None)?;
        let username = request
            .username_hint
            .clone()
            .or_else(|| username_hint(&token))
            .unwrap_or_default();
        Ok((token, username))
    }

    fn acquire_host_pop_token(&self, request: &AvdHostPopTokenRequest) -> Result<String> {
        let device = request
            .resource_uri
            .strip_prefix("ms-device-service://a4a365df-50f1-4397-bc59-1a1564b8bb9c/")
            .context("Unexpected desktop resource.")?;
        let id = device
            .strip_prefix("id/")
            .or_else(|| device.strip_prefix("name/"))
            .unwrap_or_default();
        ensure!(
            request.client_id == CLIENT_ID
                && !id.is_empty()
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c)),
            "Invalid desktop resource."
        );
        let scope = format!("{}/user_impersonation offline_access", request.resource_uri);
        self.exchange(&request.authority, &scope, Some(&request.req_cnf))
    }
}

// An optional display/login hint only. Never use unverified claims to choose
// a tenant, resource, endpoint or access policy.
fn username_hint(token: &str) -> Option<String> {
    let body = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&body).ok()?;
    ["preferred_username", "upn", "unique_name"]
        .iter()
        .find_map(|key| {
            claims
                .get(key)?
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
                .map(str::to_owned)
        })
}

#[derive(Clone)]
pub struct Account(Arc<Tokens>);

#[derive(Clone)]
pub struct Desktop {
    pub workspace: String,
    pub name: String,
    owner: std::sync::Weak<Tokens>,
    source: Source,
}

#[derive(Clone)]
enum Source {
    Download(Url),
    Inline(Arc<Zeroizing<String>>),
}

fn workspace_error(action: &str, error: cloud::Error) -> anyhow::Error {
    match error {
        cloud::Error::HttpStatus(status) => {
            anyhow::Error::new(error).context(format!("Could not {action} (HTTP {status})."))
        }
        other => other.into(),
    }
}

impl Account {
    /// For display only. Distinct sessions can have the same username.
    pub fn label(&self) -> Option<&str> {
        self.0.label.as_deref()
    }

    async fn bearer(&self) -> Result<Zeroizing<String>> {
        if let Some(token) = self.0.first.lock().await.take() {
            return Ok(token);
        }
        self.0
            .exchange(TOKEN_ENDPOINT, SCOPE, None)
            .await
            .map(Zeroizing::new)
    }

    pub async fn desktops(&self) -> Result<Vec<Desktop>> {
        let client = CloudPcClient::new()?;
        let url = Url::parse("https://rdweb.wvd.microsoft.com/api/arm/feeddiscovery")?;
        let token = self.bearer().await?;
        let feeds = client
            .discover_avd_feeds(url, &token)
            .await
            .map_err(|e| workspace_error("find your workspaces", e))?;
        ensure!(feeds.len() <= 128, "Too many Azure workspace feeds.");
        let mut desktops = Vec::new();
        for sub in feeds {
            let feed = client
                .fetch_avd_workspace_feed(sub.feed_url, &token)
                .await
                .map_err(|e| workspace_error("load the workspace desktop list", e))?;
            let workspace = feed
                .workspace_name
                .or(sub.tenant_display_name)
                .unwrap_or(sub.tenant_id);
            for resource in feed.resources {
                if resource.kind != AvdResourceKind::Desktop {
                    continue;
                }
                let source = match (resource.rdp_file_url, resource.embedded_rdp) {
                    (Some(url), _) => Source::Download(url),
                    (_, Some(file)) => Source::Inline(Arc::new(Zeroizing::new(file))),
                    _ => continue,
                };
                desktops.push(Desktop {
                    workspace: workspace.clone(),
                    name: resource.title,
                    owner: Arc::downgrade(&self.0),
                    source,
                });
            }
        }
        desktops.sort_by(|a, b| (&a.workspace, &a.name).cmp(&(&b.workspace, &b.name)));
        Ok(desktops)
    }

    pub fn open_file(&self, reader: impl std::io::Read) -> Result<Launch> {
        let file = Zeroizing::new(rdp_file::read_text(reader)?);
        cloud::verify_rdp_signature(&file).context("Cannot verify this Azure desktop file.")?;
        self.parse_verified(&file, None)
    }
}

impl Desktop {
    pub async fn launch(self) -> Result<Launch> {
        // A menu selection must never borrow the currently selected account's credentials.
        let account = Account(self.owner.upgrade().context(SIGN_IN_AGAIN)?);
        let file = match self.source {
            Source::Download(url) => {
                let token = account.bearer().await?;
                let (file, _) = CloudPcClient::new()?
                    .download_avd_rdp_file(url, &token)
                    .await
                    .map_err(|e| workspace_error("download the desktop connection file", e))?;
                Arc::new(Zeroizing::new(file))
            }
            Source::Inline(file) => file,
        };
        account.parse_verified(&file, Some(self.name))
    }
}

pub struct Launch {
    pub name: String,
    builder: ConfigBuilder,
}

impl Account {
    fn parse_verified(&self, file: &str, name: Option<String>) -> Result<Launch> {
        let fields = rdp_file::properties(file)?;
        let get = |key: &str, kind: &str| -> Result<Option<&str>> {
            match fields.get(key) {
                Some((k, value)) if k.eq_ignore_ascii_case(kind) => Ok(Some(*value)),
                Some(_) => anyhow::bail!("Invalid type for {key}."),
                None => Ok(None),
            }
        };
        ensure!(
            get("resourceprovider", "s")?.is_some_and(|s| s.eq_ignore_ascii_case("arm"))
                && get("gatewaybrokeringtype", "i")?.is_none_or(|v| v == "1"),
            "Select an Azure Virtual Desktop connection file."
        );
        ensure!(
            get("remoteapplicationmode", "i")?.unwrap_or("0") == "0",
            "RemoteApps are not supported."
        );
        ensure!(
            get("enablerdsaadauth", "i")? == Some("1"),
            "Only desktops with Microsoft Entra sign-in are supported in this preview."
        );
        let gateway = get("gatewayhostname", "s")?.context("Missing Azure gateway.")?;
        let (host, port) = profile::parse_gateway_endpoint(gateway)?;
        ensure!(
            port == 443 && host.to_ascii_lowercase().ends_with(".wvd.microsoft.com"),
            "Only public Azure Virtual Desktop gateways on port 443 are supported."
        );
        // Never pass arbitrary file settings (credentials, extensions, transport overrides) to the client.
        let address = get("full address", "s")?.context("Missing desktop address.")?;
        let (destination, port) = profile::parse_endpoint(address, 3389)?;
        ensure!(port == 3389, "Invalid Azure desktop port.");
        let mut props = PropertySet::new();
        props.insert("gatewaybrokeringtype", 1i64);
        props.insert("enablerdsaadauth", 1i64);
        for key in [
            "armpath",
            "wvd endpoint pool",
            "aadtenantid",
            "remoteapplicationprogram",
            "loadbalanceinfo",
        ] {
            if let Some(value) = get(key, "s")?.filter(|s| !s.is_empty()) {
                props.insert(key, value.to_owned());
            }
        }
        let builder = ConfigBuilder::new()
            .with_property_set(&props)?
            .with_destination(ironrdp_client::config::Destination::from_parts(
                destination.to_owned(),
                port,
            ))
            .with_transport(TransportKind::Gateway {
                endpoint: host.to_owned(),
                prefer_direct: false,
            })
            .with_avd_token_provider(Arc::new(SessionTokens(Arc::downgrade(&self.0))))
            .with_client_build(0)
            .with_client_dir("")
            .with_client_name("RDP123")
            .with_platform(MajorPlatformType::MACINTOSH)
            .with_pointer_software_rendering(false)
            .with_server_pointer(true)
            .with_graphics_pipeline(false);
        Ok(Launch {
            name: name.unwrap_or(
                get("remotedesktopname", "s")?
                    .unwrap_or(destination)
                    .to_owned(),
            ),
            builder,
        })
    }
}

impl Launch {
    pub(crate) fn config(self, width: u16, height: u16) -> Result<Config> {
        self.builder
            .with_desktop_width(width)
            .with_desktop_height(height)
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const FILE:&str = "resourceprovider:s:arm\nfull address:s:pool.example.com\ngatewayhostname:s:rdgateway.wvd.microsoft.com\nenablerdsaadauth:i:1\narmpath:s:/pool/desktop\n";

    fn account() -> Account {
        Account(Arc::new(Tokens {
            label: Some("shared@example.invalid".into()),
            refresh: Mutex::new(Zeroizing::new(String::new())),
            first: Mutex::new(None),
        }))
    }

    #[test]
    fn display_hint_is_optional_and_rejects_control_characters() {
        let jwt = |text| format!("header.{}.signature", URL_SAFE_NO_PAD.encode(text));
        assert_eq!(
            username_hint(&jwt(r#"{"preferred_username":"user@example.invalid"}"#)).as_deref(),
            Some("user@example.invalid")
        );
        assert_eq!(username_hint(&jwt(r#"{"upn":"bad\nlabel"}"#)), None);
        assert_eq!(username_hint("opaque"), None);
    }

    #[tokio::test]
    async fn desktop_stays_bound_to_its_account_even_with_identical_names() {
        let first = account();
        let second = account();
        let desktop = |a: &Account| Desktop {
            workspace: "Work".into(),
            name: "Desktop".into(),
            source: Source::Inline(Arc::new(Zeroizing::new(FILE.into()))),
            owner: Arc::downgrade(&a.0),
        };
        let a = desktop(&first);
        let b = desktop(&second);
        assert_eq!(first.label(), second.label());
        assert!(a.clone().launch().await.is_ok());
        drop(first);
        assert_eq!(a.launch().await.err().unwrap().to_string(), SIGN_IN_AGAIN);
        assert!(b.launch().await.is_ok());
    }

    #[test]
    fn workspace_http_errors_identify_the_failed_step_and_status() {
        let error = workspace_error(
            "download the desktop connection file",
            cloud::Error::HttpStatus(400),
        );
        assert_eq!(
            error.to_string(),
            "Could not download the desktop connection file (HTTP 400)."
        );
    }

    #[test]
    fn removed_account_cannot_issue_tokens_for_open_windows() {
        let account = account();
        let provider = SessionTokens(Arc::downgrade(&account.0));
        drop(account);
        let error = provider
            .exchange("https://login.windows.net/common", SCOPE, None)
            .unwrap_err();
        assert_eq!(error.to_string(), SIGN_IN_AGAIN);
    }

    #[tokio::test]
    async fn avd_broker_requires_trusted_tls_before_authentication() {
        use ironrdp_client::{
            output_channel::output_channel,
            rdp::{RdpClient, RdpOutputEvent},
        };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![identity.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der())
                .into(),
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let account = account();
        let mut launch = account.parse_verified(FILE, None).unwrap();
        launch.builder = launch.builder.with_transport(TransportKind::Gateway {
            endpoint: server.local_addr().unwrap().to_string(),
            prefer_direct: false,
        });
        let (sender, mut output) = output_channel(8);
        let client = RdpClient::new(launch.config(1280, 720).unwrap(), sender);
        tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(
                async {
                    let (socket, _) = server.accept().await.unwrap();
                    assert!(acceptor.accept(socket).await.is_err());
                },
                Box::pin(client.run())
            );
        })
        .await
        .unwrap();
        assert!(matches!(
            output.recv().await,
            Some(RdpOutputEvent::ConnectionFailure(_))
        ));
    }

    #[test]
    fn launch_forces_avd_without_direct_fallback() {
        let file = format!("{FILE}alternate shell:s:ignore\nironrdp_avd_gateway_token:s:ignore\n");
        let config = account()
            .parse_verified(&file, None)
            .unwrap()
            .config(1280, 720)
            .unwrap();
        assert!(
            matches!(config.transport(),ironrdp_client::config::Transport::Gateway(gw) if !gw.prefer_direct && gw.endpoint=="rdgateway.wvd.microsoft.com")
        );
        assert_eq!(
            config.properties().get::<i64>("gatewaybrokeringtype"),
            Some(1)
        );
        assert_eq!(
            config.properties().get::<&str>("armpath"),
            Some("/pool/desktop")
        );
        assert!(config.properties().get::<&str>("alternate shell").is_none());
    }

    #[test]
    fn rejects_unsigned_files_remote_apps_and_foreign_gateways() {
        let a = account();
        assert!(a.open_file(FILE.as_bytes()).is_err());
        for gateway in [
            "attacker.org",
            "evilwvd.microsoft.com",
            "x.wvd.microsoft.com:444",
            "x@a.wvd.microsoft.com",
        ] {
            assert!(a
                .parse_verified(&FILE.replace("rdgateway.wvd.microsoft.com", gateway), None)
                .is_err());
        }
        for extra in [
            "gatewaybrokeringtype:i:0",
            "remoteapplicationmode:i:1",
            "GatewayHostname:s:b.wvd.microsoft.com",
        ] {
            assert!(a.parse_verified(&format!("{FILE}{extra}"), None).is_err());
        }
    }

    #[test]
    fn authority_and_redirect_are_bound_to_microsoft() {
        assert_eq!(
            token_endpoint("https://login.windows.net/common").unwrap(),
            TOKEN_ENDPOINT
        );
        for host in [
            "https://login.microsoftonline.com.example/common",
            "https://login.microsoftonline.com/x?foo",
            "http://localhost/common",
        ] {
            assert!(token_endpoint(host).is_err());
        }
        let (login, url, _) = SignIn::begin().unwrap();
        assert!(url.contains("code_challenge_method=S256"));
        assert!(!url.contains(login.verifier.as_str()));
    }
}
