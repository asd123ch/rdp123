//! Experimental public-cloud Azure Virtual Desktop. Only remembered refresh
//! credentials go to Keychain, never to the saved connections document.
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
use crate::{profile, rdp_file, secrets};
use uuid::Uuid;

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

    pub async fn finish(self, redirect: String, remember: bool) -> Result<Account> {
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
        let refresh = Zeroizing::new(
            tokens
                .refresh_token
                .take()
                .filter(|s| !s.is_empty())
                .context(SIGN_IN_AGAIN)?,
        );
        let label = tokens
            .id_token
            .as_deref()
            .and_then(username_hint)
            .or_else(|| username_hint(&tokens.access_token));
        let key = remember.then(Uuid::new_v4);
        if let Some(key) = key {
            save_credentials(key, label.as_deref(), &refresh)?;
        }
        Ok(Account(Arc::new(Tokens {
            key,
            label,
            refresh: Mutex::new(Some(refresh)),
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
    if !response.status().is_success() {
        if crate::BETA_DIAGNOSTICS {
            let status = response.status().as_u16();
            let step = if pairs.iter().any(|(k, _)| *k == "refresh_token") {
                "refresh"
            } else {
                "sign-in"
            };
            let code = response
                .json::<MicrosoftError>()
                .await
                .ok()
                .and_then(|e| e.error_codes.first().copied())
                .map(|n| format!(", AADSTS{n}"))
                .unwrap_or_default();
            anyhow::bail!("Microsoft {step} failed (HTTP {status}{code}). {SIGN_IN_AGAIN}");
        }
        anyhow::bail!(SIGN_IN_AGAIN);
    }
    let response: Response = response
        .json()
        .await
        .context("Invalid Microsoft sign-in response.")?;
    ensure!(!response.access_token.is_empty(), SIGN_IN_AGAIN);
    Ok(response)
}

#[derive(Deserialize)]
struct MicrosoftError {
    error_codes: Vec<u32>,
}

fn save_credentials(key: Uuid, label: Option<&str>, refresh: &str) -> Result<()> {
    let bytes = Zeroizing::new(serde_json::to_vec(&(label, refresh))?);
    secrets::save_workspace(key, &bytes).context(
        "Cannot save Microsoft sign-in to Keychain. Check access or add without remembering.",
    )
}

struct Tokens {
    key: Option<Uuid>,
    label: Option<String>,
    refresh: Mutex<Option<Zeroizing<String>>>,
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
        let mut guard = self.refresh.lock().await;
        let refresh = guard.as_mut().context(SIGN_IN_AGAIN)?;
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
            if let Some(key) = self.key {
                save_credentials(key, self.label.as_deref(), refresh)?;
            }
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

pub enum WorkspaceListing {
    NoWorkspaces,
    Desktops(Vec<Desktop>),
}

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
        cloud::Error::AvdHttpStatus(status, code) => {
            let reason = match code {
                "INCOMPATIBLE_CLIENT_VERSION" => "Microsoft rejected the client version.",
                "INVALID_TOKEN" | "UNAUTHORIZED" => "Sign in again under Workspaces.",
                "ACCESS_DENIED" => "Microsoft denied access to this account.",
                "TOO_MANY_REQUESTS" => "Try again later.",
                _ => "Microsoft rejected the request.",
            };
            anyhow::Error::new(error).context(format!(
                "Could not {action} (HTTP {status}, {code}). {reason}"
            ))
        }
        cloud::Error::HttpStatus(status) => {
            anyhow::Error::new(error).context(format!("Could not {action} (HTTP {status})."))
        }
        other => other.into(),
    }
}

impl Account {
    pub fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn remembered() -> Result<Vec<Result<Self>>> {
        Ok(secrets::workspace_keys()?
            .into_iter()
            .map(|key| Self::restore(key, &secrets::workspace_data(key)?))
            .collect())
    }

    fn restore(key: Uuid, data: &[u8]) -> Result<Self> {
        let (label, refresh): (Option<String>, &str) = serde_json::from_slice(data)?;
        ensure!(!refresh.is_empty(), SIGN_IN_AGAIN);
        Ok(Self(Arc::new(Tokens {
            key: Some(key),
            label,
            refresh: Mutex::new(Some(Zeroizing::new(refresh.to_owned()))),
            first: Mutex::new(None),
        })))
    }

    // Serialise deletion with rotation so a late token cannot recreate the item.
    pub async fn forget(&self) -> Result<()> {
        let mut guard = self.0.refresh.lock().await;
        if let Some(key) = self.0.key {
            secrets::delete_workspace(key).context("Cannot remove the account from Keychain.")?;
        }
        *guard = None;
        self.0.first.lock().await.take();
        Ok(())
    }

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

    pub async fn workspace_listing(&self) -> Result<WorkspaceListing> {
        let client = CloudPcClient::new()?;
        let url = Url::parse("https://rdweb.wvd.microsoft.com/api/arm/feeddiscovery")?;
        let token = self.bearer().await?;
        let feeds = client
            .discover_avd_feeds(url, &token)
            .await
            .map_err(|e| workspace_error("find your workspaces", e))?;
        ensure!(feeds.len() <= 128, "Too many Azure workspace feeds.");
        if feeds.is_empty() {
            return Ok(WorkspaceListing::NoWorkspaces);
        }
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
        Ok(WorkspaceListing::Desktops(desktops))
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
            .with_local_time_zone(false)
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
            key: None,
            label: Some("shared@example.invalid".into()),
            refresh: Mutex::new(Some(Zeroizing::new(String::new()))),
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
    #[ignore = "uses a dedicated test service in the local macOS Keychain"]
    async fn workspace_keychain_round_trip() -> Result<()> {
        struct Cleanup(Uuid);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = secrets::delete_workspace(self.0);
            }
        }
        let a = Cleanup(Uuid::new_v4());
        let b = Cleanup(Uuid::new_v4());
        save_credentials(a.0, Some("same"), "initial")?;
        save_credentials(b.0, Some("same"), "other")?;
        save_credentials(a.0, Some("same"), "rotated")?;
        let accounts = Account::remembered()?
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        let selected = accounts.iter().find(|v| v.0.key == Some(a.0)).unwrap();
        assert_eq!(
            selected.0.refresh.lock().await.as_ref().unwrap().as_str(),
            "rotated"
        );
        selected.forget().await?;
        let keys = secrets::workspace_keys()?;
        assert!(!keys.contains(&a.0));
        assert!(keys.contains(&b.0));
        secrets::delete_workspace(b.0)?;
        assert!(!secrets::workspace_keys()?.contains(&b.0));
        Ok(())
    }

    #[tokio::test]
    async fn restored_accounts_keep_separate_credentials_and_no_access_token() {
        let data = br#"["same@example.invalid","refresh"]"#;
        let a = Account::restore(Uuid::new_v4(), data).unwrap();
        let b = Account::restore(Uuid::new_v4(), data).unwrap();
        assert!(a.same_session(&a.clone()));
        assert!(!a.same_session(&b));
        assert_eq!(a.label(), b.label());
        assert_ne!(a.0.key, b.0.key);
        assert!(a.0.first.lock().await.is_none());
        assert_eq!(
            a.0.refresh.lock().await.as_ref().unwrap().as_str(),
            "refresh"
        );
        assert!(Account::restore(Uuid::new_v4(), br#"[null,""]"#).is_err());
    }

    #[tokio::test]
    async fn forgetting_revokes_existing_handles_before_another_token_request() {
        let account = account();
        let other = account.clone();
        account.forget().await.unwrap();
        assert_eq!(
            other.bearer().await.err().unwrap().to_string(),
            SIGN_IN_AGAIN
        );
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
        let rejection = workspace_error(
            "find your workspaces",
            cloud::Error::AvdHttpStatus(400, "INCOMPATIBLE_CLIENT_VERSION"),
        );
        assert_eq!(rejection.to_string(),
            "Could not find your workspaces (HTTP 400, INCOMPATIBLE_CLIENT_VERSION). Microsoft rejected the client version.");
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
