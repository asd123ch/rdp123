# RDP123 changes to ironrdp-mstsgu

Based on crates.io `ironrdp-mstsgu` 0.1.2, IronRDP commit
[`5ea5b35`](https://github.com/Devolutions/IronRDP/tree/5ea5b359f3c1e6367237a51e9856d3d620989bba/crates/ironrdp-mstsgu).
Keep these differences in mind when upgrading:

- The RDP123 entry point requires trusted gateway TLS and a consent callback.
  HTTPS proxies also require a trusted certificate. TCP and TLS failures have
  separate error kinds. Gateway credentials are not printable and the target
  password is cleared on drop.
- Advertise client idle-timeout support on this path. Reject requests for a
  statement of health. Keep the primary tunnel only when reauthentication
  succeeds with the same policy and without new consent. Signal revocation to
  the session owner, including explicit failed channel closures.
- Report malformed control responses as errors, split writes to fit the RDG
  data frame, and consume each buffered input frame before receiving another.
- Use `tokio-tungstenite` 0.30. Preserve bytes buffered during a WebSocket
  upgrade and handle control frames separately from RDG data. Use the full
  gateway authority in HTTP requests, while validating TLS against the hostname.

The upstream consent suite runs in the workspace as `gateway_protocol`, with
additional tests for revocation, WebSocket upgrades and large transfers.
`gateway_tls` exercises certificate rejection on localhost. Neither replaces
a test against Microsoft RD Gateway.
