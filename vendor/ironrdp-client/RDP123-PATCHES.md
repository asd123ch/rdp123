# RDP123 changes to ironrdp-client

Based on crates.io `ironrdp-client` 0.3.0, IronRDP commit
[`de18d6d`](https://github.com/Devolutions/IronRDP/tree/de18d6d59a6f13f2d0f56f8ddd92bf0f4a6fc680/crates/ironrdp-client).
The crate archive SHA-256 is `092b8c916870bf92e954c3aae5fbd1d75677ee2f7f199e5df62010b82fd09bf7`.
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
