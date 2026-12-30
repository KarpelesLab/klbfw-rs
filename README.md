# klbfw-rs

[![CI](https://github.com/KarpelesLab/klbfw-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/KarpelesLab/klbfw-rs/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/klbfw.svg)](https://crates.io/crates/klbfw)
[![docs.rs](https://img.shields.io/docsrs/klbfw)](https://docs.rs/klbfw)
[![MSRV](https://img.shields.io/badge/rust-1.95%2B-blue.svg)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/KarpelesLab/klbfw-rs)

A Rust implementation of the KarpelesLab REST Framework client library.

This library provides a comprehensive client for interacting with RESTful API services, featuring authentication, token renewal, and response parsing.

## Features

- **Simple API**: Easy-to-use methods for RESTful requests with JSON encoding/decoding
- **Multiple Authentication Methods**:
  - OAuth2 token management with automatic renewal
  - API key authentication with secure Ed25519 request signing
- **Robust Error Handling**: Detailed error types with conversion to Rust standard error types
- **Custom Time Type**: Handles API timestamps with microsecond precision
- **Response Parsing**: Path-based value access in responses
- **File Upload Support**:
  - Direct PUT uploads for small files
  - Multipart uploads for medium files
  - AWS S3 multipart uploads for large files (with automatic part size calculation)
  - Progress tracking callbacks
  - Parallel upload support
- **Pure-Rust stack**: HTTP via [`rsurl`](https://crates.io/crates/rsurl), Ed25519/SHA-256 via [`purecrypto`](https://crates.io/crates/purecrypto), and IDNA host encoding via [`intl`](https://crates.io/crates/intl) — no `reqwest`/`ed25519-dalek`/`openssl` dependencies

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
klbfw = "0.1"
```

## Usage

### Basic Request

```rust
use klbfw::Client;
use serde::Deserialize;

#[derive(Deserialize)]
struct User {
    id: String,
    name: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Create a client
    let ctx = Client::new();

    // Make a simple GET request
    let user: User = ctx.apply("Users/Get", "GET", serde_json::json!({
        "userId": "123"
    }))?;

    println!("User: {} ({})", user.name, user.id);
    Ok(())
}
```

> **Note:** `Client` was named `RestContext` before v0.1.3. The old name
> remains available as a deprecated type alias and will be removed in a future
> release; switch to `Client`.

### Token Authentication

```rust
use klbfw::{Client, Token};

let token = Token::new(
    "access_token".to_string(),
    "refresh_token".to_string(),
    "client_id".to_string(),
    3600,
);

let ctx = Client::new().with_token(token);

// Make authenticated requests
let response = ctx.do_request("Protected/Resource", "GET", serde_json::json!({}))?;

// An expired access token is renewed automatically. Read the current token
// back to persist it (the refresh token may have been rotated).
if let Some(token) = ctx.token() {
    // save token.access_token / token.refresh_token
}

// Or be notified at the moment of renewal:
let ctx = ctx.on_token_renewed(|token| {
    // save token.access_token / token.refresh_token
});
```

To obtain a token from an OAuth2 authorization code (`authorization_code`
grant), let the client exchange it; the token is installed on the client and
returned so it can be persisted:

```rust
use klbfw::Client;

let ctx = Client::new();
let token = ctx.exchange_code("client_id", "code_from_redirect")?;
// ctx (and its clones) now authenticate with `token` and renew it when it expires
```

The token endpoint may answer with the bare OAuth2 token or with the token in
the usual REST envelope; both are accepted, for code exchange and renewal.

### API Key Authentication

```rust
use klbfw::{Client, ApiKey};

let api_key = ApiKey::new(
    "key-12345".to_string(),
    "base64_encoded_secret",
)?;

let ctx = Client::new().with_api_key(api_key);

// Requests are automatically signed
let response = ctx.do_request("Protected/Resource", "GET", serde_json::json!({}))?;
```

### Custom Configuration

```rust
use klbfw::{Client, Config};

let config = Config::new(
    "https".to_string(),
    "api.example.com".to_string(),
).with_debug(true);

let ctx = Client::with_config(config);
```

To point at a different host while keeping the default `https` scheme, use
`Config::for_host`:

```rust
use klbfw::{Client, Config};

let ctx = Client::with_config(Config::for_host("api.example.com"));
```

### Custom Headers

Attach custom headers that are sent with every request made through the
client. They are added alongside the headers the client manages automatically
(`Authorization`, `Content-Type`, ...) and do not replace them.

```rust
use klbfw::Client;

let ctx = Client::new()
    .with_header("X-Request-Source", "my-app")
    .with_headers([
        ("X-Feature-Flag", "beta"),
        ("Accept-Language", "en-US"),
    ]);
```

`set_header` adds a header in place (non-builder style), and `headers()`
returns the configured headers.

### File Upload

```rust
use klbfw::{upload, Client};
use std::fs::File;
use std::collections::HashMap;

let ctx = Client::new();
let file = File::open("largefile.dat")?;

// Upload with progress tracking
let response = upload(
    &ctx,
    "Files/Upload",
    "POST",
    HashMap::new(),
    file,
    "application/octet-stream",
    Some(Box::new(|bytes| {
        println!("Uploaded {} bytes", bytes);
    })),
)?;
```

The library automatically chooses the best upload method:
- **Direct PUT**: For files < 5GB with known size
- **Multipart Upload**: For medium files when server provides blocksize
- **AWS S3 Multipart**: For large files (>64MB) with automatic part size calculation

## Implemented Features

Based on the Go version (~/projects/rest):

### Core API Methods
- ✅ `apply()` - Makes REST API request and unmarshals response
- ✅ `do_request()` - Executes request and returns raw Response

### Type System
- ✅ `Time` - Custom time type with JSON serialization matching API format
- ✅ `Response` - REST API response with standard fields
- ✅ `Param` - Convenience type for parameters
- ✅ `RestError` - Comprehensive error type with conversion to std errors

### Authentication
- ✅ `Token` - OAuth2 token with automatic renewal
- ✅ `ApiKey` - API key with Ed25519 signing

### HTTP Client
- ✅ Configurable HTTP client with connection pooling
- ✅ Request/response handling
- ✅ Error parsing and handling

### File Upload
- ✅ Direct PUT upload for small files
- ✅ Multipart/chunked upload
- ✅ AWS S3 multipart upload for large files
- ✅ Progress tracking callbacks
- ✅ Parallel upload support
- ✅ Automatic upload method selection

## Differences from Go Version

1. **Blocking vs Async**: This Rust version implements a blocking client using `rsurl`. The Go version uses standard `http.Client` which is also blocking.

2. **Context**: Instead of Go's `context.Context`, this version uses `Client` which holds the client configuration and authentication.

3. **Error Handling**: Uses Rust's `Result` type with a single `RestError` enum that implements `std::error::Error` and converts from the underlying error types.

4. **Generics**: The Rust version uses generics for type-safe response parsing, similar to the Go version's generic `As` function.

## Testing

### Unit Tests

Run unit tests with:

```bash
cargo test --lib
```

All unit tests pass successfully (15 tests).

### Integration Tests

Integration tests use actual API endpoints (`Misc/Debug:*`) and are marked with `#[ignore]` by default.

To run all integration tests:

```bash
cargo test --tests -- --ignored
```

To run specific test suites:

```bash
# Run only REST API tests (8 tests)
cargo test --test integration_tests -- --ignored

# Run only upload tests (6 tests)
cargo test --test upload_tests -- --ignored
```

Integration tests verify:
- REST API calls with various endpoints
- Error handling and unwrapping
- Parameter passing and response parsing
- File uploads (empty, small, large files)
- Upload progress tracking
- SHA256 verification of uploaded files

See `tests/README.md` for more details.

## License

MIT

## Port Notes

This is a direct port of the Go library from `~/projects/rest`. Key features implemented:
- Base API access methods (`apply`, `do_request`)
- Time type with custom JSON serialization/deserialization
- Response type with all standard fields
- Error types matching Go implementation
- Token and API key authentication
- HTTP client configuration
- File upload with multiple strategies (PUT, multipart, AWS S3)
- Progress tracking and parallel uploads

The implementation maintains compatibility with the existing API while following Rust idioms and best practices.
