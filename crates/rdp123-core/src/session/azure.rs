//! Adapter for IronRDP's AVD-only high-level client. Normal RDP uses the
//! existing session loop, including its own channels and certificate policy.
use anyhow::{bail, ensure, Context, Result};
use ironrdp_client::{
    output_channel::output_channel,
    rdp::{RdpClient, RdpInputEvent as Input, RdpOutputEvent as Output},
};
use ironrdp_input::Database;
use std::{sync::atomic::Ordering, time::Duration};
use tokio::sync::mpsc::Receiver;

use super::{
    EventCb, PendingCommands, SessionCommand, SessionConfig, SessionEvent, SharedFramebuffer,
};
use crate::profile::MAX_REMOTE_DIMENSION;

fn connection_failure(error: &super::ConnectorError) -> String {
    use super::ConnectorErrorKind as Kind;
    let mut message = String::from("Azure Virtual Desktop could not connect. Sign in again and refresh your workspace. If this persists, check your organisation’s access policy.");
    if crate::BETA_DIAGNOSTICS {
        // Never format the error itself: it can include the full broker response.
        let stage = match error.kind() {
            Kind::EntraAuth(code) => format!("Entra 0x{code:08X}"),
            Kind::AccessDenied => "Access denied".into(),
            Kind::Credssp(_) => "CredSSP".into(),
            Kind::Rdstls(_) => "RDSTLS".into(),
            Kind::Negotiation(_) => "Negotiation".into(),
            Kind::Decode(_) | Kind::Encode(_) => "RDP protocol".into(),
            _ if error.location().file().ends_with("/avd.rs") => "Azure gateway".into(),
            _ => "Connection".into(),
        };
        message.push_str(&format!(" [{stage}, AVD-{}]", error.location().line()));
    }
    message
}

#[test]
fn failure_does_not_leak_server_content_or_build_paths() {
    use ironrdp_connector::{ConnectorError, ConnectorErrorExt};
    let error = ConnectorError::reason("private context", "sensitive broker response");
    let message = connection_failure(&error);
    assert!(!message.contains("private") && !message.contains("sensitive"));
    assert!(!message.contains(".rs"));
    assert_eq!(message.contains("AVD-"), crate::BETA_DIAGNOSTICS);
}

fn size(fb: &SharedFramebuffer, w: u16, h: u16, events: &EventCb) -> Result<()> {
    ensure!(
        (1..=MAX_REMOTE_DIMENSION).contains(&w) && (1..=MAX_REMOTE_DIMENSION).contains(&h),
        "Azure returned an unsupported desktop size."
    );
    if fb.dimensions() != (w, h) {
        fb.resize(w, h);
        events(SessionEvent::Resized {
            width: w,
            height: h,
        });
    }
    Ok(())
}

pub(super) async fn run(
    launch: crate::avd::Launch,
    config: &SessionConfig,
    fb: &SharedFramebuffer,
    mut commands: Receiver<SessionCommand>,
    pending: &PendingCommands,
    events: &EventCb,
) -> Result<()> {
    let (tx, mut output) = output_channel(16);
    let client =
        RdpClient::new(launch.config(config.width, config.height)?, tx).with_desktop_updates();
    let sender = client.input_sender();
    let send = |input| {
        sender
            .try_send(input)
            .map_err(|_| anyhow::anyhow!("Azure desktop stopped accepting input."))
    };
    let mut keys = Database::new();
    let mut connected = false;
    let deadline = tokio::time::sleep(Duration::from_secs(120));
    tokio::pin!(deadline);
    // Poll the non-Send IronRDP client on this session's thread. Drain its
    // final output event even if the driver finishes first.
    let mut driver = Box::pin(client.run());
    let mut finished = false;
    loop {
        if connected && pending.release_all_keys.swap(false, Ordering::AcqRel) {
            let released = keys.release_all();
            if !released.is_empty() {
                send(Input::FastPath(released))?;
            }
        }
        tokio::select! {
            () = &mut driver, if !finished => finished = true,
            _ = &mut deadline, if !connected => bail!("Azure Virtual Desktop connection timed out."),
            command = commands.recv() => {
                let Some(command) = command else { return Ok(()) };
                if matches!(command, SessionCommand::ReleaseAllKeys) {
                    continue; // handled above, even when the queue was full
                }
                match super::resolve_pending_command(command,pending) {
                    Some(SessionCommand::Shutdown) => return Ok(()),
                    Some(SessionCommand::Input(events)) if connected => {
                        let (ops,_) = super::translate_input(events,config.swap_cmd_alt);
                        let batch = keys.apply(ops);
                        if !batch.is_empty() { send(Input::FastPath(batch))?; }
                    }
                    Some(SessionCommand::Resize { width,height,scale }) if connected =>
                        send(Input::Resize{width,height,scale_factor:scale.unwrap_or(100),physical_size:None})?,
                    _ => {}
                }
            }
            event = output.recv() => match event.context("Azure session ended unexpectedly.")? {
                Output::DesktopSize(s) => size(fb,s.width,s.height,events)?,
                Output::Connected => {
                    connected = true;
                    let (width,height) = fb.dimensions();
                    events(SessionEvent::Connected{width,height});
                    send(Input::FastPath([super::initial_keyboard_sync_event()].into_iter().collect()))?;
                }
                Output::DesktopUpdate(update) => {
                    size(fb,update.width().get(),update.height().get(),events)?;
                    fb.blit_desktop(&update);
                    let r = update.region();
                    events(SessionEvent::FrameUpdated{x:r.left,y:r.top,width:r.right-r.left+1,height:r.bottom-r.top+1});
                }
                Output::PointerBitmap(p) => events(SessionEvent::PointerBitmap {
                    width:p.width,height:p.height,hotspot_x:p.hotspot_x,hotspot_y:p.hotspot_y,rgba:p.bitmap_data.clone()
                }),
                Output::PointerDefault => events(SessionEvent::PointerDefault),
                Output::PointerHidden => events(SessionEvent::PointerHidden),
                Output::Terminated(result) => {
                    let reason = match result {
                        Ok(reason) if super::is_remote_logoff(&reason) => super::REMOTE_ENDED,
                        _ => "Azure Virtual Desktop disconnected.",
                    };
                    events(SessionEvent::Disconnected{reason:reason.into()});
                    return Ok(());
                }
                Output::ConnectionFailure(error) => bail!(connection_failure(&error)),
                _ => {}
            }
        }
    }
}
