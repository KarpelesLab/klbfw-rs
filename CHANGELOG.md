# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.1](https://github.com/KarpelesLab/klbfw-rs/compare/v0.2.0...v0.2.1) - 2026-12-30

### Added

- *(upload)* cancel, live progress, streamed bodies, parallel parts with retry
- *(error)* add RestError::Cancelled
- *(token)* add Client::exchange_code for the authorization_code grant

### Fixed

- *(token)* read the OAuth2:token answer bare or enveloped

### Other

- *(time)* use a 100 ns-aligned value in the SystemTime round trip
- *(readme)* describe upload method choice, streaming, retry and cancel
- *(upload)* offline tests against an in-process mock server
- *(deps)* update rsurl to 0.1.25

## [0.2.0](https://github.com/KarpelesLab/klbfw-rs/compare/v0.1.8...v0.2.0) - 2026-12-09

### Other

- [**breaking**] drop chrono, thiserror and rand dependencies
- *(upload)* replace quick-xml with a minimal UploadId scanner
- *(apikey)* generate request nonces with oscall instead of uuid

## [0.1.8](https://github.com/KarpelesLab/klbfw-rs/compare/v0.1.7...v0.1.8) - 2026-10-18

### Other

- bump MSRV to 1.95
- *(deps)* update purecrypto to 0.10

## [0.1.7](https://github.com/KarpelesLab/klbfw-rs/compare/v0.1.6...v0.1.7) - 2026-10-06

### Added

- *(token)* add on_token_renewed callback
- *(token)* expose renewed token, tolerate missing refresh_token

### Fixed

- *(client)* keep Client UnwindSafe and RefUnwindSafe

## [0.1.6](https://github.com/KarpelesLab/klbfw-rs/compare/v0.1.5...v0.1.6) - 2026-10-06

### Added

- *(upload)* spool multipart parts to un-named temp files, build on fullrust

## [0.1.5](https://github.com/KarpelesLab/klbfw-rs/compare/v0.1.4...v0.1.5) - 2026-09-20

### Other

- bump MSRV to 1.89
- bump thiserror 2.0, base64 0.23, intl 0.6, quick-xml 0.42, rand 0.10
- bump purecrypto to 0.9

## [0.1.4](https://github.com/KarpelesLab/klbfw-rs/compare/v0.1.3...v0.1.4) - 2026-07-27

### Added

- build on wasm32 (HTTP stack native-only; response/error/spot cross-target)
- REST-over-Spot via optional `spot` feature (SpotClient + spot_do_request/spot_apply)

## [0.1.3](https://github.com/KarpelesLab/klbfw-rs/compare/v0.1.2...v0.1.3) - 2026-07-08

### Added

- add Config::for_host constructor
- add custom headers to RestContext

### Other

- apply rustfmt to deprecation attribute and re-exports
- rename RestContext to Client, deprecate old name

### Added

- `Client`, the new name for the REST client type
- `Client::with_header`, `with_headers`, `set_header`, and `headers` to
  attach custom headers to every request
- `Config::for_host` to target a non-default host while keeping the default
  `https` scheme

### Deprecated

- `RestContext` is deprecated in favor of `Client`; it remains available as a
  type alias for backward compatibility

## [0.1.2](https://github.com/KarpelesLab/klbfw-rs/compare/v0.1.1...v0.1.2) - 2026-06-30

### Fixed

- restore max_part_size field to keep upload fix non-breaking
- correct AWS S3 multipart upload for files over 64MB

## [0.1.1](https://github.com/KarpelesLab/klbfw-rs/compare/v0.1.0...v0.1.1) - 2026-06-29

### Other

- Stop tracking Cargo.lock (library crate)
- Replace reqwest/ed25519-dalek/url stack with KarpelesLab crates; fix review issues
- Add CI workflow and fix lints to pass it
- Add README badges and bump MSRV to 1.88
- Add release-plz workflow for automated releases
