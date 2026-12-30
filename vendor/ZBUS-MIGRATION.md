# Linux D-Bus dependencies

Mercury requires zbus 6.10 or later in the 6.x series for notifications,
desktop preferences and Secret Service. This minimum includes the fixes for
[RUSTSEC-2026-0724](https://rustsec.org/advisories/RUSTSEC-2026-0724) and
[RUSTSEC-2026-0740](https://rustsec.org/advisories/RUSTSEC-2026-0740).
The file picker uses rfd 0.18, which talks to the portal through system libdbus directly.
Two consumers still require their old public APIs. The workspace patches those
consumers while their upstream dependency constraints catch up.

- Iced uses [mundy 0.2.3](https://crates.io/crates/mundy/0.2.3) (Apache-2.0).
  The Linux preferences backend uses Variant and OwnedVariant with the proxy
  feature, following [mundy#31](https://github.com/tautropfli/mundy/pull/31).
- Reliquary uses [keyring 3.6.3](https://crates.io/crates/keyring/3.6.3)
  (MIT or Apache-2.0). Its production Rust code is unchanged. Tests use generated credentials,
  preserve empty and non-ASCII cases and omit credential values from failure
  messages. The manifest selects
  secret-service 6 and the same zbus minimum as Desktop. Both patches map the existing async-io feature
  to the default zbus runtime.

The directories contain the crates.io library sources, manifests, licenses,
readmes and required build script. The original archive SHA-256 values are

- keyring 3.6.3 `eebcc3aff044e5944a8fbaf69eb277d11986064cba30c468730e8b9909fb551c`
- mundy 0.2.3 `f32eb0db40f2df2bcfb05c93b8f73938d4c26ce9ac8881f1df0c8d3296921a73`

Remove each patch and its directory when the corresponding upstream accepts
a compatible dependency. Run `cargo tree --locked --target x86_64-unknown-linux-gnu -i zbus`
to check that only one supported zbus resolves, then run `cargo audit` and the
Linux desktop tests.
