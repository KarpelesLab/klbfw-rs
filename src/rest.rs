use crate::apikey::ApiKey;
use crate::client::Config;
use crate::error::{RestError, Result};
use crate::response::Response;
use crate::token::Token;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Overall request timeout for REST calls.
const REST_TIMEOUT: Duration = Duration::from_secs(300);
/// Connection establishment timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Callback invoked with the new token each time the client renews it.
pub type TokenRenewedFn = dyn Fn(&Token) + Send + Sync;

/// Client for REST API requests.
///
/// Holds the configuration, optional authentication (token or API key), and any
/// custom headers, and exposes methods to make requests.
#[derive(Clone)]
pub struct Client {
    /// Configuration
    config: Config,
    /// Optional authentication token (shared so renewals persist across calls)
    token: Arc<Mutex<Option<Token>>>,
    /// Optional API key
    api_key: Option<ApiKey>,
    /// Extra headers applied to every request (in insertion order)
    headers: Vec<(String, String)>,
    /// Optional callback invoked after each successful token renewal
    on_token_renewed: Option<Arc<TokenRenewedFn>>,
}

impl Client {
    /// Create a new REST context with default configuration
    pub fn new() -> Self {
        Client {
            config: Config::default(),
            token: Arc::new(Mutex::new(None)),
            api_key: None,
            headers: Vec::new(),
            on_token_renewed: None,
        }
    }

    /// Create a new REST context with custom configuration
    pub fn with_config(config: Config) -> Self {
        Client {
            config,
            token: Arc::new(Mutex::new(None)),
            api_key: None,
            headers: Vec::new(),
            on_token_renewed: None,
        }
    }

    /// Set the authentication token
    pub fn with_token(self, token: Token) -> Self {
        *self.token.lock().unwrap() = Some(token);
        self
    }

    /// Get a copy of the current authentication token, if any.
    ///
    /// When an access token expires the client renews it transparently and
    /// keeps the renewed token (shared across clones of this client). Read it
    /// back here after making requests to persist it — a renewal may rotate
    /// the refresh token, which invalidates the one originally supplied. To be
    /// told when that happens, see [`Client::on_token_renewed`].
    pub fn token(&self) -> Option<Token> {
        self.token.lock().unwrap().clone()
    }

    /// Register a callback invoked with the new token each time an expired
    /// token is renewed (builder style) — the place to persist it.
    ///
    /// The callback runs on the thread making the request, after the client
    /// has stored the renewed token and before the request is retried. Only
    /// one callback is kept; calling this again replaces it.
    pub fn on_token_renewed(mut self, callback: impl Fn(&Token) + Send + Sync + 'static) -> Self {
        self.on_token_renewed = Some(Arc::new(callback));
        self
    }

    /// Set the API key
    pub fn with_api_key(mut self, api_key: ApiKey) -> Self {
        self.api_key = Some(api_key);
        self
    }

    /// Add a custom header applied to every request (builder style).
    ///
    /// Custom headers are sent in addition to the headers the client sets
    /// automatically (`Authorization`, `Content-Type`, ...); they do not
    /// replace them. Call multiple times to add several headers, including
    /// repeated header names.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Add several custom headers applied to every request (builder style).
    ///
    /// Headers are appended to any already set; see [`with_header`](Self::with_header).
    pub fn with_headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.headers
            .extend(headers.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    /// Add a custom header applied to every request (in place).
    pub fn set_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.headers.push((name.into(), value.into()));
    }

    /// The custom headers configured on this context.
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// Enable debug mode
    pub fn with_debug(mut self, debug: bool) -> Self {
        self.config.set_debug(debug);
        self
    }

    /// Get the configuration
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Make a REST API request and unmarshal the response data into the target type
    ///
    /// # Arguments
    /// * `path` - API endpoint path
    /// * `method` - HTTP method (GET, POST, PUT, etc.)
    /// * `param` - Request parameters or body content
    ///
    /// # Returns
    /// The unmarshaled response data of type T
    pub fn apply<T, P>(&self, path: &str, method: &str, param: P) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
        P: Serialize,
    {
        let response = self.do_request(path, method, param)?;
        response.apply()
    }

    /// Execute a REST API request and return the raw Response object
    ///
    /// # Arguments
    /// * `path` - API endpoint path
    /// * `method` - HTTP method (GET, POST, PUT, etc.)
    /// * `param` - Request parameters or body content
    ///
    /// # Returns
    /// The raw Response object
    pub fn do_request<P>(&self, path: &str, method: &str, param: P) -> Result<Response>
    where
        P: Serialize,
    {
        let param_json = serde_json::to_value(param)?;
        self.request_inner(path, method, &param_json, true)
    }

    /// Inner request implementation.
    ///
    /// `allow_renew` guards token renewal so an expired token triggers exactly
    /// one retry.
    fn request_inner(
        &self,
        path: &str,
        method: &str,
        param_json: &serde_json::Value,
        allow_renew: bool,
    ) -> Result<Response> {
        // Build base URL
        let base_url = self.config.base_url();
        let url = format!("{}/_special/rest/{}", base_url, path);

        let mut query_params: HashMap<String, String> = HashMap::new();
        let mut body_bytes: Vec<u8> = Vec::new();

        match method {
            "GET" | "HEAD" | "OPTIONS" => {
                // Parameters go in query string
                let param_str = serde_json::to_string(param_json)?;
                query_params.insert("_".to_string(), param_str);
            }
            "PUT" | "POST" | "PATCH" => {
                // Parameters go in request body
                body_bytes = serde_json::to_vec(param_json)?;
            }
            "DELETE" => {
                // No parameters
            }
            _ => {
                return Err(RestError::RequestBuild(format!(
                    "Unsupported HTTP method: {}",
                    method
                )))
            }
        }

        // Apply API key authentication if present
        if let Some(ref api_key) = self.api_key {
            api_key.apply_params(method, path, &mut query_params, &body_bytes)?;
        }

        // Build the full URL with an (optional) query string.
        let full_url = if query_params.is_empty() {
            url
        } else {
            let query = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(query_params.iter())
                .finish();
            format!("{}?{}", url, query)
        };

        // Snapshot the current token (used only when not authenticating by key).
        let current_token = if self.api_key.is_none() {
            self.token.lock().unwrap().clone()
        } else {
            None
        };

        let (content_type, body) = if body_bytes.is_empty() {
            (None, body_bytes)
        } else {
            (Some("application/json"), body_bytes)
        };
        let raw = self.send(
            method,
            path,
            &full_url,
            current_token.as_ref().map(|t| t.access_token.as_str()),
            content_type,
            body,
        )?;
        let status = raw.status;
        let request_id = raw.request_id;
        let body = raw.body;

        // Parse response
        let mut response: Response = serde_json::from_slice(&body).map_err(|e| {
            if !(200..400).contains(&status) {
                RestError::http(
                    status,
                    String::from_utf8_lossy(&body).to_string(),
                    Some(Box::new(e)),
                )
            } else {
                RestError::Json(e)
            }
        })?;

        response.request_id = request_id;

        // Check for token expiration and renew if needed
        if allow_renew {
            if let Some(token) = current_token {
                if response.token.as_deref() == Some("invalid_request_token")
                    && response.extra.as_deref() == Some("token_expired")
                {
                    if self.config.debug() {
                        eprintln!("[rest] Token expired, attempting renewal");
                    }

                    // Renew and persist the new token so later calls reuse it.
                    let renewed = self.renew_token(&token)?;
                    *self.token.lock().unwrap() = Some(renewed.clone());
                    if let Some(ref callback) = self.on_token_renewed {
                        callback(&renewed);
                    }

                    // Retry the request once with the renewed token.
                    return self.request_inner(path, method, param_json, false);
                }
            }
        }

        // Check for redirect
        if response.result == "redirect" {
            if response.exception.as_deref() == Some("Exception\\Login") {
                return Err(RestError::LoginRequired);
            }
            return Err(RestError::from_response(response));
        }

        // Check for error response
        if response.result == "error" {
            return Err(RestError::from_response(response));
        }

        Ok(response)
    }

    /// Send one HTTP request with the client's custom headers, timeouts and
    /// (optionally) a bearer token, returning the raw answer.
    fn send(
        &self,
        method: &str,
        path: &str,
        full_url: &str,
        bearer: Option<&str>,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> Result<RawResponse> {
        let mut request = rsurl::Request::new(method, full_url)?
            .header("Sec-Rest-Http", "false")
            .max_time(REST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT);

        // Apply user-supplied custom headers before the client-managed ones so
        // that Authorization/Content-Type set below take precedence.
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }

        if let Some(access_token) = bearer {
            request = request.header("Authorization", &format!("Bearer {}", access_token));
        }

        if let Some(content_type) = content_type {
            request = request.header("Content-Type", content_type).body(body);
        }

        let start = std::time::Instant::now();
        let http_response = request.send()?;
        let status = http_response.status;
        let request_id = http_response.header("X-Request-Id").map(|s| s.to_string());

        if self.config.debug() {
            let duration = start.elapsed();
            eprintln!(
                "[rest] {} {} => {:?} (status: {})",
                method, path, duration, status
            );
        }

        Ok(RawResponse {
            status,
            request_id,
            body: http_response.body,
        })
    }

    /// Exchange an OAuth2 authorization code for a token (the
    /// `authorization_code` grant) and install it on this client.
    ///
    /// On success the token is stored on the client — shared with its clones,
    /// exactly as [`with_token`](Self::with_token) would — so the following
    /// requests are authenticated with it and renewed automatically once it
    /// expires. It is also returned so it can be persisted. `client_id` is
    /// recorded in the token (the server does not echo it) to keep it
    /// renewable. [`on_token_renewed`](Self::on_token_renewed) is not called:
    /// this is a new token, not a renewal.
    ///
    /// The token endpoint may answer with the bare OAuth2 token object or with
    /// the token under `data` in the usual REST envelope; both are accepted.
    /// An enveloped error (for example an invalid or already used code) is
    /// returned as [`RestError::Api`], and the token
    /// held by the client is left unchanged.
    ///
    /// ```no_run
    /// use klbfw::Client;
    ///
    /// let client = Client::new();
    /// let token = client.exchange_code("my-client-id", "code-from-redirect")?;
    /// // save token.access_token / token.refresh_token
    /// # Ok::<(), klbfw::RestError>(())
    /// ```
    pub fn exchange_code(&self, client_id: &str, code: &str) -> Result<Token> {
        let mut token = self.token_request(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code),
        ])?;
        token.client_id = client_id.to_string();
        *self.token.lock().unwrap() = Some(token.clone());
        Ok(token)
    }

    /// Renew an expired token, returning the renewed token.
    fn renew_token(&self, token: &Token) -> Result<Token> {
        if !token.has_client_id() {
            return Err(RestError::NoClientId);
        }
        if !token.has_refresh_token() {
            return Err(RestError::NoRefreshToken);
        }

        let mut renewed = self.token_request(&[
            ("grant_type", "refresh_token"),
            ("client_id", &token.client_id),
            ("refresh_token", &token.refresh_token),
        ])?;

        // The renewal response does not echo the client_id; carry it over so
        // the token remains renewable.
        renewed.client_id = token.client_id.clone();

        // The server may omit refresh_token when it does not rotate it; the
        // previous one then stays valid (RFC 6749 §6).
        if !renewed.has_refresh_token() {
            renewed.refresh_token = token.refresh_token.clone();
        }

        Ok(renewed)
    }

    /// POST a grant to the `OAuth2:token` endpoint and read the token back.
    ///
    /// The grant is sent as `application/x-www-form-urlencoded` (as the
    /// JavaScript library does), without the client's token or API key — the
    /// grant carries its own credentials, and sending an expired bearer token
    /// along would only get in the way. Custom headers still apply.
    fn token_request(&self, grant: &[(&str, &str)]) -> Result<Token> {
        let url = format!("{}/_special/rest/OAuth2:token", self.config.base_url());
        let body = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(grant.iter().copied())
            .append_pair("noraw", "true")
            .finish()
            .into_bytes();

        let raw = self.send(
            "POST",
            "OAuth2:token",
            &url,
            None,
            Some("application/x-www-form-urlencoded"),
            body,
        )?;
        parse_token_response(raw)
    }
}

/// The raw answer to an HTTP request.
struct RawResponse {
    status: u16,
    request_id: Option<String>,
    body: Vec<u8>,
}

/// Read the answer of the `OAuth2:token` endpoint, which comes in one of two
/// shapes: the REST envelope (`{"result": ..., "data": {token}}`), used at
/// least for errors, or the bare OAuth2 token object.
///
/// A JSON object with a `result` key is read as an envelope: an error or
/// redirect becomes the usual [`RestError`], success yields the token under
/// `data`. Anything else is read as the token itself.
fn parse_token_response(raw: RawResponse) -> Result<Token> {
    let RawResponse {
        status,
        request_id,
        body,
    } = raw;
    let http_ok = (200..400).contains(&status);
    let http_error = |source: Option<Box<dyn std::error::Error + Send + Sync>>| {
        RestError::http(status, String::from_utf8_lossy(&body).to_string(), source)
    };

    let value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(e) if http_ok => return Err(RestError::Json(e)),
        Err(e) => return Err(http_error(Some(Box::new(e)))),
    };

    if value.get("result").is_some() {
        let mut response: Response = serde_json::from_value(value)?;
        response.request_id = request_id;
        return match response.result.as_str() {
            "redirect" if response.exception.as_deref() == Some("Exception\\Login") => {
                Err(RestError::LoginRequired)
            }
            "error" | "redirect" => Err(RestError::from_response(response)),
            _ => response.apply(),
        };
    }

    match serde_json::from_value(value) {
        Ok(token) if http_ok => Ok(token),
        Ok(_) => Err(http_error(None)),
        Err(e) if http_ok => Err(RestError::Json(e)),
        Err(e) => Err(http_error(Some(Box::new(e)))),
    }
}

// The `dyn Fn` renewal callback would otherwise strip these auto traits from
// `Client`. A panic can leave nothing torn here: the callback is only ever
// called through a shared reference, and the remaining state is plain data
// behind a (poisoning) `Mutex`.
impl std::panic::UnwindSafe for Client {}
impl std::panic::RefUnwindSafe for Client {}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

/// Deprecated alias for [`Client`].
///
/// The type was renamed to [`Client`] to better match Rust conventions; this
/// alias keeps existing code compiling.
#[deprecated(
    since = "0.1.3",
    note = "renamed to `Client`; use `klbfw::Client` instead"
)]
pub type RestContext = Client;

/// Convenience function to create a new REST context and make a request
pub fn apply<T, P>(path: &str, method: &str, param: P) -> Result<T>
where
    T: serde::de::DeserializeOwned,
    P: Serialize,
{
    Client::new().apply(path, method, param)
}

/// Convenience function to create a new REST context and execute a request
pub fn do_request<P>(path: &str, method: &str, param: P) -> Result<Response>
where
    P: Serialize,
{
    Client::new().do_request(path, method, param)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rest_context_creation() {
        let ctx = Client::new();
        assert_eq!(ctx.config().scheme(), "https");
        assert_eq!(ctx.config().host(), "www.atonline.com");
    }

    #[test]
    fn test_client_auto_traits() {
        fn assert_auto<T: Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        assert_auto::<Client>();
    }

    #[test]
    fn test_token_getter() {
        let ctx = Client::new();
        assert!(ctx.token().is_none());

        let ctx = ctx.with_token(Token::new(
            "access123".to_string(),
            "refresh456".to_string(),
            "client789".to_string(),
            3600,
        ));
        // Clones share the token, so a renewal on one is visible on the other.
        let token = ctx.clone().token().unwrap();
        assert_eq!(token.access_token, "access123");
        assert_eq!(token.refresh_token, "refresh456");
    }

    #[test]
    fn test_rest_context_with_config() {
        let config = Config::new("http".to_string(), "localhost:8080".to_string());
        let ctx = Client::with_config(config);
        assert_eq!(ctx.config().scheme(), "http");
        assert_eq!(ctx.config().host(), "localhost:8080");
    }

    #[test]
    fn test_custom_headers() {
        let ctx = Client::new()
            .with_header("X-Custom", "one")
            .with_headers([("X-A", "a"), ("X-B", "b")]);
        assert_eq!(
            ctx.headers(),
            &[
                ("X-Custom".to_string(), "one".to_string()),
                ("X-A".to_string(), "a".to_string()),
                ("X-B".to_string(), "b".to_string()),
            ]
        );

        let mut ctx = ctx;
        ctx.set_header("X-C", "c");
        assert_eq!(ctx.headers().len(), 4);
    }

    fn raw(status: u16, body: &str) -> RawResponse {
        RawResponse {
            status,
            request_id: Some("req-1".to_string()),
            body: body.as_bytes().to_vec(),
        }
    }

    const BARE_TOKEN: &str = r#"{"access_token":"acc","refresh_token":"ref","token_type":"Bearer","expires_in":3600,"scope":"profile"}"#;

    #[test]
    fn test_parse_token_bare() {
        let token = parse_token_response(raw(200, BARE_TOKEN)).unwrap();
        assert_eq!(token.access_token, "acc");
        assert_eq!(token.refresh_token, "ref");
        assert_eq!(token.expires_in, 3600);
    }

    #[test]
    fn test_parse_token_enveloped() {
        let body = format!(r#"{{"result":"success","data":{BARE_TOKEN},"time":0.01}}"#);
        let token = parse_token_response(raw(200, &body)).unwrap();
        assert_eq!(token.access_token, "acc");
        assert_eq!(token.refresh_token, "ref");
    }

    #[test]
    fn test_parse_token_enveloped_error() {
        let body =
            r#"{"result":"error","error":"Invalid code","code":400,"token":"invalid_grant"}"#;
        for status in [200, 400] {
            match parse_token_response(raw(status, body)) {
                Err(RestError::Api {
                    message,
                    code,
                    request_id,
                    ..
                }) => {
                    assert_eq!(message, "Invalid code");
                    assert_eq!(code, Some(400));
                    assert_eq!(request_id.as_deref(), Some("req-1"));
                }
                other => panic!("expected an API error, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_parse_token_login_redirect() {
        let body = r#"{"result":"redirect","exception":"Exception\\Login"}"#;
        assert!(matches!(
            parse_token_response(raw(200, body)),
            Err(RestError::LoginRequired)
        ));
    }

    #[test]
    fn test_parse_token_garbage() {
        assert!(matches!(
            parse_token_response(raw(200, "not json")),
            Err(RestError::Json(_))
        ));
        assert!(matches!(
            parse_token_response(raw(502, "<html>Bad gateway</html>")),
            Err(RestError::Http { status: 502, .. })
        ));
        // A bare object that is not a token.
        assert!(matches!(
            parse_token_response(raw(200, r#"{"foo":1}"#)),
            Err(RestError::Json(_))
        ));
    }

    /// Serve the given answers, one per connection, on 127.0.0.1 and return
    /// a client pointed at it plus a handle yielding the raw requests read.
    fn mock_server(answers: Vec<String>) -> (Client, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                // Read the head, then Content-Length bytes of body.
                loop {
                    let n = stream.read(&mut chunk).unwrap();
                    assert!(n > 0, "connection closed before the request was read");
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let length = text[..head_end]
                            .lines()
                            .find_map(|l| {
                                let (name, value) = l.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if buf.len() >= head_end + 4 + length {
                            break;
                        }
                    }
                }
                requests.push(String::from_utf8_lossy(&buf).to_string());
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    answer.len(),
                    answer
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
            requests
        });
        let config = Config::new("http".to_string(), addr.to_string());
        (Client::with_config(config), handle)
    }

    #[test]
    fn test_exchange_code_bare_token() {
        let (client, server) = mock_server(vec![BARE_TOKEN.to_string()]);
        let client = client.with_header("X-Custom", "yes");
        let token = client.exchange_code("cid", "the code").unwrap();
        assert_eq!(token.access_token, "acc");
        assert_eq!(token.client_id, "cid");

        // Installed on the client (and its clones).
        let installed = client.clone().token().unwrap();
        assert_eq!(installed.access_token, "acc");
        assert_eq!(installed.client_id, "cid");

        let requests = server.join().unwrap();
        let request = &requests[0];
        assert!(request.starts_with("POST /_special/rest/OAuth2:token "));
        assert!(request
            .to_ascii_lowercase()
            .contains("content-type: application/x-www-form-urlencoded"));
        assert!(request.contains("X-Custom: yes"));
        assert!(!request.to_ascii_lowercase().contains("authorization:"));
        assert!(request
            .ends_with("grant_type=authorization_code&client_id=cid&code=the+code&noraw=true"));
    }

    #[test]
    fn test_exchange_code_error_keeps_token() {
        let (client, server) = mock_server(vec![
            r#"{"result":"error","error":"Invalid code","code":400}"#.to_string(),
        ]);
        let client = client.with_token(Token::new(
            "old".to_string(),
            "oldref".to_string(),
            "cid".to_string(),
            3600,
        ));
        let err = client.exchange_code("cid", "bad").unwrap_err();
        assert!(matches!(err, RestError::Api { ref message, .. } if message == "Invalid code"));
        assert_eq!(client.token().unwrap().access_token, "old");
        server.join().unwrap();
    }

    #[test]
    fn test_renewal_with_bare_token() {
        let expired = r#"{"result":"error","error":"Token expired","token":"invalid_request_token","extra":"token_expired"}"#;
        // Bare token without refresh_token: the old one must be kept.
        let renewed = r#"{"access_token":"new","token_type":"Bearer","expires_in":60}"#;
        let success = r#"{"result":"success","data":{"ok":true}}"#;
        let (client, server) = mock_server(vec![
            expired.to_string(),
            renewed.to_string(),
            success.to_string(),
        ]);
        let seen = Arc::new(Mutex::new(None));
        let seen_cb = Arc::clone(&seen);
        let client = client
            .with_token(Token::new(
                "old".to_string(),
                "ref".to_string(),
                "cid".to_string(),
                3600,
            ))
            .on_token_renewed(move |t| *seen_cb.lock().unwrap() = Some(t.access_token.clone()));

        let response = client.do_request("Some:thing", "GET", ()).unwrap();
        assert_eq!(response.get("ok"), Some(&serde_json::Value::Bool(true)));

        let token = client.token().unwrap();
        assert_eq!(token.access_token, "new");
        assert_eq!(token.refresh_token, "ref");
        assert_eq!(token.client_id, "cid");
        assert_eq!(seen.lock().unwrap().as_deref(), Some("new"));

        let requests = server.join().unwrap();
        assert!(requests[0].contains("Authorization: Bearer old"));
        assert!(requests[1]
            .ends_with("grant_type=refresh_token&client_id=cid&refresh_token=ref&noraw=true"));
        assert!(requests[2].contains("Authorization: Bearer new"));
    }

    #[test]
    #[allow(deprecated)]
    fn test_rest_context_alias() {
        // The deprecated alias still resolves to `Client`.
        let ctx: RestContext = RestContext::new();
        assert_eq!(ctx.config().host(), "www.atonline.com");
    }
}
