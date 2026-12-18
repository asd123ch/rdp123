# RDP123 changes to ironrdp-client

Based on crates.io `ironrdp-client` 0.2.0, IronRDP commit
[`e174c27`](https://github.com/Devolutions/IronRDP/tree/e174c2749df6abe00ff75e0b88e5e8f4a8ce3207/crates/ironrdp-client).
The crate archive SHA-256 is `61e8bbf5712bc8c38aff8a2ac220d2e8c858b47837e284a602278b05e63659f1`.
Only `src/cloud.rs` differs from the published sources:

- Send matching RDWeb web-client User-Agent and X-MS-User-Agent headers for
  discovery, feeds and downloads. The default TSWorkspace identifier alone
  can cause HTTP 400 (INCOMPATIBLE_CLIENT_VERSION). This is a compatibility
  identifier, not a separate authentication mechanism.
- Accept an empty TenantFeedURLs document or HTTP 204 during discovery only.
  Keep malformed responses, access failures and signature errors distinct.
- Return only known service codes from the error header or first 8 KiB of
  the response. Never expose the response text.
- Under the test-only dependency feature, allow injecting a local HTTPS client.

When updating IronRDP, check these differences against the new release and
run `cargo test -p rdp123-core --test avd_feed` to exercise all three requests.
