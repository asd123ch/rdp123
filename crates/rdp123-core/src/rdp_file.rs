use crate::{
    profile::parse_gateway_endpoint, AudioMode, AuthenticationMode, ClipboardMode, ColorQuality,
    Connection, ConnectionKind, GatewaySettings, PasswordPolicy, ResolutionMode,
};
use anyhow::{bail, ensure, Context, Result};
use std::{collections::BTreeMap, io::Read, net::Ipv6Addr};

pub fn new_rdp(address: &str, username: &str) -> Result<Connection> {
    let address = address.trim();
    let (host, port) = if address.parse::<Ipv6Addr>().is_ok() {
        (address, 3389)
    } else {
        crate::profile::parse_endpoint(address, 3389).map_err(|_| {
            anyhow::anyhow!(
                "Enter a hostname or IP address, optionally with a port. Use [IPv6]:port for IPv6."
            )
        })?
    };
    let mut c = Connection::new(host, ConnectionKind::Rdp);
    c.host = host.into();
    c.port = port;
    c.username = username.trim().into();
    c.rdp.password_policy = PasswordPolicy::AlwaysAsk;
    c.validate()?;
    Ok(c)
}

pub struct Import {
    pub connection: Connection,
    pub ignored: Vec<String>,
    pub size_fallback: bool,
}

pub(crate) fn read_text(reader: impl Read) -> Result<String> {
    const MAX: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    reader.take(MAX + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX, "RDP files must be at most 1 MB.");
    let text = if let Some(data) = bytes.strip_prefix(&[255, 254]) {
        let (pairs, remainder) = data.as_chunks::<2>();
        ensure!(remainder.is_empty(), "Incomplete UTF-16 file.");
        String::from_utf16(
            &pairs
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect::<Vec<_>>(),
        )?
    } else {
        String::from_utf8(bytes)?
    };
    Ok(text)
}

pub(crate) fn properties(text: &str) -> Result<BTreeMap<String, (&str, &str)>> {
    let mut fields = BTreeMap::new();
    for line in text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        let (key, rest) = line.split_once(':').context("Invalid RDP line.")?;
        let key = key.trim().to_ascii_lowercase();
        ensure!(
            !key.is_empty()
                && key.len() <= 96
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" _.-".contains(&b)),
            "Invalid RDP property name."
        );
        let (kind, value) = rest.split_once(':').context("Invalid RDP property.")?;
        ensure!(
            !value.chars().any(char::is_control)
                && fields.insert(key, (kind, value.trim())).is_none(),
            "Duplicate or malformed RDP property."
        );
    }
    Ok(fields)
}

pub fn import(reader: impl Read) -> Result<Import> {
    let text = read_text(reader)?;
    let mut fields = properties(&text)?;
    let value = |key: &str| fields.get(key).map_or("", |(_, v)| *v);
    let gateway = value("gatewayhostname").split(':').next().unwrap_or("");
    if value("resourceprovider").eq_ignore_ascii_case("arm")
        || !value("armpath").is_empty()
        || !value("wvd endpoint pool").is_empty()
        || gateway
            .trim_end_matches('.')
            .to_ascii_lowercase()
            .ends_with(".wvd.microsoft.com")
    {
        bail!(
            "Azure Virtual Desktop: use Settings → Workspaces or Open Azure File for signed files."
        );
    }
    let mut get = |key: &str, ty: &str| -> Result<Option<&str>> {
        match fields.remove(key) {
            Some((t, v)) if t.eq_ignore_ascii_case(ty) => Ok(Some(v)),
            None => Ok(None),
            _ => bail!("Invalid type for {key}."),
        }
    };
    let address = get("full address", "s")?.context("Missing full address.")?;
    let mut c = new_rdp(address, get("username", "s")?.unwrap_or(""))?;
    c.domain = get("domain", "s")?
        .filter(|s| !s.is_empty())
        .map(String::from);
    if let Some(p) = get("server port", "i")? {
        let port = p.parse::<u16>().context("Invalid server port.")?;
        ensure!(
            address == c.host || address.ends_with(']') || c.port == port,
            "Conflicting server ports."
        );
        c.port = port;
    }
    let opts = &mut c.rdp;
    let admin = get("administrative session", "i")?;
    let console = get("connect to console", "i")?;
    opts.administrative_session = match admin.or(console) {
        Some("1") => true,
        None | Some("0") => false,
        _ => bail!("Invalid administrative session setting."),
    };
    opts.authentication = match get("enablerdsaadauth", "i")? {
        Some("1") => AuthenticationMode::EntraWeb,
        None | Some("0") => AuthenticationMode::Password,
        _ => bail!("Invalid Entra authentication setting."),
    };
    opts.clipboard = match get("redirectclipboard", "i")? {
        Some("1") => ClipboardMode::Bidirectional,
        None | Some("0") => ClipboardMode::Disabled,
        _ => bail!("Invalid clipboard setting."),
    };
    opts.audio = match get("audiomode", "i")? {
        Some("0") => AudioMode::ThisComputer,
        Some("1") => AudioMode::RemoteComputer,
        None | Some("2") => AudioMode::Never,
        _ => bail!("Invalid audio setting."),
    };
    opts.fullscreen = match get("screen mode id", "i")? {
        Some("2") => true,
        None | Some("1") => false,
        _ => bail!("Invalid screen mode."),
    };
    let mut ignored = Vec::new();
    match get("session bpp", "i")? {
        Some("16") => opts.color_quality = ColorQuality::Medium16,
        Some("32") | None => {}
        _ => ignored.push("session bpp".into()),
    }
    let dimensions = (get("desktopwidth", "i"), get("desktopheight", "i"));
    let has_size = !matches!(dimensions, (Ok(None), Ok(None)));
    if let (Ok(Some(w)), Ok(Some(h))) = dimensions {
        opts.resolution = w
            .parse()
            .ok()
            .zip(h.parse().ok())
            .filter(|&size| crate::profile::valid_resolution(size));
        if opts.resolution.is_some() {
            opts.resolution_mode = ResolutionMode::Fixed;
        }
    }
    let size_fallback = has_size && opts.resolution.is_none();
    let server = get("gatewayhostname", "s")?.unwrap_or("");
    let method = get("gatewayusagemethod", "i")?;
    c.validate()?;
    match (method, server) {
        // Automatic mode tries a direct connection first. No hostname means no fallback.
        (None | Some("0" | "2" | "4"), "") => {}
        (Some("1"), s) if !s.is_empty() => {
            parse_gateway_endpoint(s)?;
            // A file cannot authorise forwarding the PC password to another server.
            c.rdp.gateway = Some(GatewaySettings {
                server: s.into(),
                use_pc_credentials: false,
                username: String::new(),
                password_policy: PasswordPolicy::AlwaysAsk,
            });
        }
        (Some("1"), "") => bail!("RD Gateway is required but gatewayhostname is empty."),
        _ => {
            bail!("Cannot safely import gatewayusagemethod with this gateway. Set it up manually.")
        }
    }
    if let Some((kind, value)) = fields.get("gatewaybrokeringtype") {
        ensure!(
            kind.eq_ignore_ascii_case("i") && *value == "0",
            "Unsupported gatewaybrokeringtype. For Azure desktops use Settings → Workspaces."
        );
    }
    for (key, (kind, value)) in &fields {
        if key.starts_with("gateway")
            // Empty string placeholders on direct exports cannot supply a gateway or a token.
            && !(server.is_empty() && kind.eq_ignore_ascii_case("s") && value.is_empty())
            && !matches!(
                key.as_str(),
                "gatewaycredentialssource" | "gatewaycredentialsource" | "gatewayprofileusagemethod" | "gatewaybrokeringtype"
            )
        {
            if key == "gatewayaccesstoken" {
                bail!("Cannot import gatewayaccesstoken. Configure the gateway manually.");
            }
            if crate::BETA_DIAGNOSTICS {
                bail!("Unsupported RD Gateway field: {key}. Configure the connection manually.");
            }
            bail!("Unknown RD Gateway field. Configure the connection manually.");
        }
        if !value.is_empty() && !is_export_default(key, kind, value) {
            ignored.push(key.clone());
        }
    }
    Ok(Import {
        connection: c,
        ignored,
        size_fallback,
    })
}

fn is_export_default(key: &str, kind: &str, value: &str) -> bool {
    if !kind.eq_ignore_ascii_case("i") {
        return key == "allowed security protocols"
            && kind.eq_ignore_ascii_case("s")
            && value == "*";
    }
    match key {
        "gatewaybrokeringtype"
        | "targetisaadjoined"
        | "use redirection server name"
        | "remoteapplicationmode"
        | "promptcredentialonce"
        | "audiocapturemode"
        | "prompt for credentials on client"
        | "use multimon"
        | "redirectsmartcards"
        | "redirectprinters"
        | "autoreconnection enabled"
        | "forcehidpioptimizations"
        | "redirected video capture encoding quality" => value == "0",
        "networkautodetect"
        | "bandwidthautodetect"
        | "enablecredsspsupport"
        | "smart sizing"
        | "dynamic resolution" => value == "1",
        "authentication level" => value == "2",
        "connection type" => value == "7",
        "disable themes"
        | "disable cursor setting"
        | "disable menu anims"
        | "disable full window drag"
        | "allow font smoothing"
        | "disable wallpaper" => matches!(value, "0" | "1"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_unicode_profile() {
        let input="\u{feff}full address:s:pc.example:3390\r\nusername:s:René\r\ndomain:s:ORG\r\ndesktopwidth:i:1920\r\ndesktopheight:i:1080\r\nscreen mode id:i:2\r\nredirectclipboard:i:1\r\naudiomode:i:0\r\ngatewayusagemethod:i:1\r\ngatewayhostname:s:gw.example:444\r\nenablerdsaadauth:i:1";
        let utf16: Vec<_> = input.encode_utf16().flat_map(u16::to_le_bytes).collect();
        for bytes in [utf16.as_slice(), input.as_bytes()] {
            let c = import(bytes).unwrap().connection;
            assert_eq!(
                (&*c.host, c.port, &*c.username, c.domain.as_deref()),
                ("pc.example", 3390, "René", Some("ORG"))
            );
            assert_eq!(c.rdp.resolution, Some((1920, 1080)));
            assert!(c.rdp.fullscreen);
            assert_eq!(c.rdp.clipboard, ClipboardMode::Bidirectional);
            assert_eq!(c.rdp.audio, AudioMode::ThisComputer);
            assert_eq!(c.rdp.authentication, AuthenticationMode::EntraWeb);
            let gw = c.rdp.gateway.unwrap();
            assert_eq!(gw.server, "gw.example:444");
            assert!(!gw.use_pc_credentials && gw.username.is_empty());
        }
    }
    #[test]
    fn invalid_sizes_fall_back_without_discarding_other_settings() {
        for size in [
            "desktopwidth:i:65535\ndesktopheight:i:20",
            "desktopwidth:i:0\ndesktopheight:i:0",
            "desktopwidth:i:1920",
            "desktopheight:i:1080",
            "desktopwidth:i:1920\ndesktopheight:i:8193",
            "desktopwidth:i:-1\ndesktopheight:i:900",
            "desktopwidth:i:999999\ndesktopheight:i:1080",
            "desktopwidth:i:auto\ndesktopheight:i:1080",
            "desktopwidth:s:1920\ndesktopheight:i:1080",
        ] {
            let data = format!("full address:s:pc\nusername:s:test\nredirectclipboard:i:1\n{size}");
            let imported = import(data.as_bytes()).unwrap();
            assert!(imported.size_fallback, "{size}");
            let c = imported.connection;
            assert_eq!(c.rdp.resolution_mode, ResolutionMode::FitToWindow);
            assert_eq!(c.rdp.resolution, None);
            assert_eq!(c.rdp.clipboard, ClipboardMode::Bidirectional);
            assert_eq!(c.username, "test");
        }
        assert!(!import(&b"full address:s:pc"[..]).unwrap().size_fallback);
        let valid =
            import(&b"full address:s:pc\ndesktopwidth:i:200\ndesktopheight:i:8192"[..]).unwrap();
        assert!(!valid.size_fallback);
        assert_eq!(valid.connection.rdp.resolution_mode, ResolutionMode::Fixed);
        assert_eq!(valid.connection.rdp.resolution, Some((200, 8192)));
    }

    #[test]
    fn gateway_export_placeholders_are_not_active_settings() {
        let base = "full address:s:pc.example\ngatewayusagemethod:i:2\ngatewayhostname:s:\ngatewaybrokeringtype:i:0\n";
        for key in ["gatewayaccesstoken", "gatewayextension"] {
            let input = format!("{base}{key}:s:\n");
            assert!(import(input.as_bytes())
                .unwrap()
                .connection
                .rdp
                .gateway
                .is_none());
            let input = format!("{base}{key}:s:private-data\n");
            let message = import(input.as_bytes()).err().unwrap().to_string();
            assert!(!message.contains("private-data"));
            assert_eq!(
                message.contains(key),
                crate::BETA_DIAGNOSTICS || key == "gatewayaccesstoken"
            );
        }
    }

    #[test]
    fn cloud_files_are_never_imported_as_direct_connections() {
        for property in [
            "resourceprovider:s:ARM",
            "armpath:s:/pool",
            "wvd endpoint pool:s:pool",
            "gatewayhostname:s:rdgateway.wvd.microsoft.com",
        ] {
            let input = format!("full address:s:pool.example\n{property}");
            assert!(import(input.as_bytes())
                .err()
                .unwrap()
                .to_string()
                .contains("Workspaces"));
        }
        let direct = b"full address:s:azure.example\nenablerdsaadauth:i:1\narmpath:s:\ngatewaybrokeringtype:i:0";
        assert!(import(&direct[..]).is_ok());
    }

    #[test]
    fn imports_direct_export_with_empty_automatic_gateway_and_zero_size() {
        let file = b"full address:s:pc\r\ndesktopwidth:i:0\r\ndesktopheight:i:0\r\n\
                     gatewayusagemethod:i:2\r\ngatewayhostname:s:\r\ngatewaybrokeringtype:i:0\r\n";
        let imported = import(&file[..]).unwrap();
        assert!(imported.connection.rdp.gateway.is_none());
        assert!(imported.size_fallback);
        assert_eq!(
            imported.connection.rdp.resolution_mode,
            ResolutionMode::FitToWindow
        );
    }

    #[test]
    fn rejects_ambiguous_or_invalid_files() {
        for line in [
            "gatewaybrokeringtype:i:1",
            "gatewayusagemethod:i:1",
            "gatewayusagemethod:i:2\ngatewayhostname:s:gw",
            "gatewayhostname:s:gw",
            "gatewayusagemethod:i:3",
            "gatewayunknown:i:1",
            "FULL ADDRESS:s:evil",
            "server port:i:0",
            "username:b:secret",
            "desktopwidth:i:0\ndesktopheight:i:0\ngatewayhostname:s:gw",
            "desktopwidth:i:0\ndesktopwidth:i:1920",
            "bad",
            "username:s:bad\0value",
        ] {
            assert!(
                import(format!("full address:s:pc\n{line}").as_bytes()).is_err(),
                "{line}"
            );
        }
        assert!(import(&[255, 254, 0][..]).is_err());
        assert!(import(std::io::repeat(0)).is_err());
    }
    #[test]
    fn admin_session_takes_precedence_over_legacy_console() {
        for (properties, expected) in [
            ("", false),
            ("connect to console:i:1", true),
            ("administrative session:i:0\nconnect to console:i:1", false),
            ("connect to console:i:0\nadministrative session:i:1", true),
            ("administrative session:i:1\nconnect to console:i:1", true),
        ] {
            let input = format!("full address:s:pc\n{properties}");
            let imported = import(input.as_bytes()).unwrap();
            assert!(imported.ignored.is_empty(), "{properties}");
            assert_eq!(imported.connection.rdp.administrative_session, expected);
        }
        for invalid in ["administrative session:i:2", "connect to console:s:1"] {
            assert!(import(format!("full address:s:pc\n{invalid}").as_bytes()).is_err());
        }
    }

    #[test]
    fn import_reports_active_settings_not_empty_or_default_export_fields() {
        let data = b"full address:s:pc\ngatewaybrokeringtype:i:0\ngatewayaccesstoken:s:\n\
            alternate shell:s:\nredirectprinters:i:0\ndisable menu anims:i:1\n\
            authentication level:i:2\nenablecredsspsupport:i:1\nsmart sizing:i:1\n\
            redirectsmartcards:i:1\naudiocapturemode:i:1\nunknown:i:0";
        assert_eq!(
            import(&data[..]).unwrap().ignored,
            ["audiocapturemode", "redirectsmartcards", "unknown"]
        );
    }

    #[test]
    fn only_imports_allowed_fields() {
        let i=import(&b"full address:s:pc\ngatewayusagemethod:i:4\npassword 51:b:secret\nalternate shell:s:cmd.exe\ndrivestoredirect:s:*\nsignature:s:secret"[..]).unwrap();
        assert_eq!(
            i.ignored,
            [
                "alternate shell",
                "drivestoredirect",
                "password 51",
                "signature"
            ]
        );
        assert_eq!(i.connection.rdp.password_policy, PasswordPolicy::AlwaysAsk);
        assert_eq!(i.connection.rdp.clipboard, ClipboardMode::Disabled);
        assert!(i.connection.cert_fingerprint.is_none());
    }
    #[test]
    fn quick_addresses() {
        for (s, p) in [
            ("pc", 3389),
            ("127.0.0.1:443", 443),
            ("[::1]:3391", 3391),
            ("::1", 3389),
            ("[::1]", 3389),
        ] {
            assert_eq!(new_rdp(s, "alice").unwrap().port, p);
        }
        for s in ["", "user@pc", "pc:0", "bad host", "https://example.com"] {
            assert!(new_rdp(s, "alice").is_err());
        }
    }
}
