use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use ironrdp_mstsgu::{GwClient, GwConnectTarget, GwErrorKind, GwTunnelPolicy};
use zeroize::Zeroize;

use super::{ConnectFailure, EventCb, SessionEvent};

/// Credentials used only on the HTTPS connection to the gateway.
pub struct GatewayConfig {
    pub endpoint: String,
    pub username: String,
    pub password: String,
}

impl Drop for GatewayConfig {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

pub(super) const AUTHORIZATION_ENDED: &str =
    "The RD Gateway ended this session. Connect again to check the current access policy.";

pub(super) struct Policy {
    pub clipboard: bool,
    pub files: bool,
    pub audio: bool,
    pub idle_timeout: Option<Duration>,
    authorization: Option<ironrdp_mstsgu::GwAuthorizationStatus>,
}

impl Policy {
    pub const UNRESTRICTED: Self = Self {
        clipboard: true,
        files: true,
        audio: true,
        idle_timeout: None,
        authorization: None,
    };

    pub fn authorization_ended(&self) -> bool {
        self.authorization.as_ref().is_some_and(|s| s.ended())
    }

    fn from_tunnel(policy: &GwTunnelPolicy) -> anyhow::Result<Self> {
        // MS-TSGU 2.2.10.17: HTTP_TUNNEL_AUTH_RESPONSE_OPTIONAL.
        const ENABLE_ALL: u32 = 0x8000_0000;
        const DISABLE_ALL: u32 = 0x4000_0000;
        const DRIVE: u32 = 1;
        const PRINTER: u32 = 2;
        const PORT: u32 = 4;
        const CLIPBOARD: u32 = 8;
        const PNP: u32 = 16;
        let flags = policy.redirection_flags.unwrap_or(0);
        if flags & !(ENABLE_ALL | DISABLE_ALL | DRIVE | PRINTER | PORT | CLIPBOARD | PNP) != 0
            || (flags & ENABLE_ALL != 0 && flags & DISABLE_ALL != 0)
        {
            anyhow::bail!("This RD Gateway requires an unsupported redirection policy.");
        }
        if policy.soh_response.as_ref().is_some_and(|v| !v.is_empty()) {
            anyhow::bail!(
                "This RD Gateway requires a device health check that RDP123 cannot perform."
            );
        }
        Ok(Self {
            clipboard: flags & (DISABLE_ALL | CLIPBOARD) == 0,
            files: flags & (DISABLE_ALL | CLIPBOARD | DRIVE) == 0,
            // No drives, printers, ports, or plug-and-play devices are otherwise redirected.
            audio: flags & DISABLE_ALL == 0,
            idle_timeout: policy
                .idle_timeout_minutes
                .filter(|&v| v > 0)
                .map(|m| Duration::from_secs(u64::from(m) * 60)),
            authorization: None,
        })
    }
}

const GATEWAY_TIMEOUT: Duration = Duration::from_secs(120);

pub(super) async fn open(
    gateway: &GatewayConfig,
    host: &str,
    port: u16,
    shutdown: &AtomicBool,
    event_cb: &mut EventCb,
) -> Result<(GwClient, SocketAddr, Policy), ConnectFailure> {
    crate::profile::parse_gateway_endpoint(&gateway.endpoint).map_err(ConnectFailure::fatal)?;
    if gateway.username.trim().is_empty() || gateway.password.is_empty() {
        return Err(ConnectFailure::fatal(anyhow!(
            "Enter the RD Gateway username and password."
        )));
    }
    let target = GwConnectTarget {
        gw_endpoint: gateway.endpoint.clone(),
        gw_user: gateway.username.clone(),
        gw_pass: gateway.password.clone(),
        smart_card: None,
        server: host.to_owned(),
    };
    let deadline = Instant::now() + GATEWAY_TIMEOUT;
    let mut consent = |message: &str| ask_consent(message, shutdown, deadline, event_cb);
    let result = tokio::time::timeout(
        GATEWAY_TIMEOUT,
        GwClient::connect_with_port_and_strict_consent(&target, "RDP123", port, &mut consent),
    )
    .await;
    let (stream, addr) = result.map_err(|_| ConnectFailure::fatal(anyhow!(
        "The RD Gateway did not complete the connection in time. Check the gateway address and any sign-in prompt."
    )))?.map_err(|e| gateway_failure(e.kind()))?;
    let mut policy = Policy::from_tunnel(stream.tunnel_policy()).map_err(ConnectFailure::fatal)?;
    policy.authorization = Some(stream.authorization_status());
    Ok((stream, addr, policy))
}

// IronRDP asks synchronously on this session's dedicated thread. A closed window,
// a dismissed prompt or an expired handshake must never count as consent.
fn ask_consent(
    message: &str,
    shutdown: &AtomicBool,
    deadline: Instant,
    event_cb: &mut EventCb,
) -> bool {
    if message.trim().is_empty()
        || message.len() > 4096
        || message
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
        || shutdown.load(Ordering::Acquire)
        || Instant::now() >= deadline
    {
        return false;
    }
    let (reply, rx) = mpsc::channel();
    event_cb(SessionEvent::GatewayConsent {
        message: message.to_owned(),
        reply,
    });
    while !shutdown.load(Ordering::Acquire) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(accepted) => {
                return accepted && !shutdown.load(Ordering::Acquire) && Instant::now() < deadline
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    false
}

fn gateway_failure(kind: &GwErrorKind) -> ConnectFailure {
    let reason = match kind {
        GwErrorKind::Tcp => return ConnectFailure::retryable(anyhow!("Could not reach the RD Gateway. Check the gateway address, port, and network connection.")),
        GwErrorKind::Tls => "Could not establish a trusted TLS connection to the RD Gateway or its HTTPS proxy. Check the hostname and certificate trust in macOS.",
        GwErrorKind::ConsentDeclined => "The RD Gateway consent notice was declined or could not be confirmed.",
        GwErrorKind::HttpStatus(401 | 403) => "The RD Gateway denied access. Check the gateway credentials and permissions.",
        GwErrorKind::HttpStatus(407) => "The proxy requires authentication before it will connect to the RD Gateway.",
        GwErrorKind::GatewayCode(code) => return ConnectFailure::fatal(anyhow!("The RD Gateway refused the connection (0x{code:08X}). Ask your administrator to check access to the target computer.")),
        GwErrorKind::UnsupportedExtendedAuthentication(_) | GwErrorKind::UnsupportedFeature => "This RD Gateway requires a feature or sign-in method that RDP123 does not support.",
        GwErrorKind::HttpStatus(status) => return ConnectFailure::fatal(anyhow!("The RD Gateway returned HTTP {status}. Check its address and gateway configuration.")),
        _ => "Could not set up the RD Gateway tunnel. Check the gateway address, sign-in method, and access policy.",
    };
    ConnectFailure::fatal(anyhow!(reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_policy_never_enables_a_denied_channel() {
        for (flags, clipboard, files, audio) in [
            (0, true, true, true),
            (0x8000_0000, true, true, true),
            (0x4000_0000, false, false, false),
            (1, true, false, true),
            (8, false, false, true),
            (2 | 4 | 16, true, true, true),
        ] {
            let policy = Policy::from_tunnel(&GwTunnelPolicy {
                redirection_flags: Some(flags),
                idle_timeout_minutes: Some(3),
                soh_response: None,
            })
            .unwrap();
            assert_eq!(
                (policy.clipboard, policy.files, policy.audio),
                (clipboard, files, audio)
            );
            assert_eq!(policy.idle_timeout, Some(Duration::from_secs(180)));
        }
        let default = Policy::from_tunnel(&GwTunnelPolicy::default()).unwrap();
        assert!(
            default.clipboard && default.files && default.audio && default.idle_timeout.is_none()
        );
        for flags in [0xc000_0000, 0x40] {
            assert!(Policy::from_tunnel(&GwTunnelPolicy {
                redirection_flags: Some(flags),
                ..Default::default()
            })
            .is_err());
        }
        assert!(Policy::from_tunnel(&GwTunnelPolicy {
            soh_response: Some(vec![1]),
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn gateway_consent_requires_an_explicit_live_reply_for_the_full_notice() {
        let shutdown = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(2);
        for decision in [Some(true), Some(false), None] {
            let mut cb: EventCb = Box::new(move |event| {
                let SessionEvent::GatewayConsent { message, reply } = event else {
                    panic!("wrong event")
                };
                assert_eq!(message, "First line\nLast line");
                if let Some(accepted) = decision {
                    reply.send(accepted).unwrap();
                }
            });
            assert_eq!(
                ask_consent("First line\nLast line", &shutdown, deadline, &mut cb),
                decision == Some(true)
            );
        }
        let mut cb: EventCb = Box::new(|_| panic!("unsupported or obsolete prompt"));
        for message in ["", "\0notice", &"x".repeat(4097)] {
            assert!(!ask_consent(message, &shutdown, deadline, &mut cb));
        }
        assert!(!ask_consent("late", &shutdown, Instant::now(), &mut cb));
        shutdown.store(true, Ordering::Release);
        assert!(!ask_consent("closed", &shutdown, deadline, &mut cb));
    }

    #[test]
    fn gateway_does_not_retry_denied_credentials_policy_or_tls() {
        assert!(gateway_failure(&GwErrorKind::Tcp).into_parts().1);
        for kind in [
            GwErrorKind::Tls,
            GwErrorKind::HttpStatus(401),
            GwErrorKind::HttpStatus(403),
            GwErrorKind::GatewayCode(1),
            GwErrorKind::ConsentDeclined,
            GwErrorKind::Custom,
        ] {
            assert!(!gateway_failure(&kind).into_parts().1);
        }
    }
}
