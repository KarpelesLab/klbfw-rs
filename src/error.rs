use crate::response::Response;
use std::fmt;

/// Main error type for REST API operations
#[derive(Debug)]
#[non_exhaustive]
pub enum RestError {
    /// Error returned by REST API endpoint
    Api {
        message: String,
        code: Option<i32>,
        request_id: Option<String>,
        response: Box<Response>,
    },

    /// HTTP transport error
    Http {
        status: u16,
        body: String,
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },

    /// Login required error
    LoginRequired,

    /// Token renewal errors
    NoClientId,

    NoRefreshToken,

    /// Request building error
    RequestBuild(String),

    /// JSON serialization/deserialization error
    Json(serde_json::Error),

    /// HTTP transport error (native only — the HTTP stack is not built on wasm)
    #[cfg(not(target_arch = "wasm32"))]
    Transport(rsurl::Error),

    /// Base64 decoding error (native only — used by the HTTP/API-key paths)
    #[cfg(not(target_arch = "wasm32"))]
    Base64Decode(base64::DecodeError),

    /// IO error
    Io(std::io::Error),

    /// Spot-network transport error (feature `spot`) — the reply could not be
    /// carried over the Spot connection.
    Spot(String),

    /// The operation was cancelled through its cancel token (see
    /// `upload::UploadOptions::cancel_token`). Never retried.
    Cancelled,

    /// Other errors
    Other(String),
}

impl fmt::Display for RestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RestError::Api { message, .. } => write!(f, "REST API error: {message}"),
            RestError::Http { status, body, .. } => write!(f, "HTTP error {status}: {body}"),
            RestError::LoginRequired => f.write_str("login required"),
            RestError::NoClientId => f.write_str("no client_id provided for token renewal"),
            RestError::NoRefreshToken => {
                f.write_str("no refresh token available and access token has expired")
            }
            RestError::RequestBuild(e) => write!(f, "failed to build request: {e}"),
            RestError::Json(e) => write!(f, "JSON error: {e}"),
            #[cfg(not(target_arch = "wasm32"))]
            RestError::Transport(e) => write!(f, "transport error: {e}"),
            #[cfg(not(target_arch = "wasm32"))]
            RestError::Base64Decode(e) => write!(f, "Base64 decode error: {e}"),
            RestError::Io(e) => write!(f, "IO error: {e}"),
            RestError::Spot(e) => write!(f, "Spot transport error: {e}"),
            RestError::Cancelled => f.write_str("operation cancelled"),
            RestError::Other(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for RestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RestError::Http { source, .. } => source
                .as_deref()
                .map(|e| e as &(dyn std::error::Error + 'static)),
            RestError::Json(e) => Some(e),
            #[cfg(not(target_arch = "wasm32"))]
            RestError::Transport(e) => Some(e),
            #[cfg(not(target_arch = "wasm32"))]
            RestError::Base64Decode(e) => Some(e),
            RestError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for RestError {
    fn from(e: serde_json::Error) -> Self {
        RestError::Json(e)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<rsurl::Error> for RestError {
    fn from(e: rsurl::Error) -> Self {
        match e {
            rsurl::Error::Cancelled => RestError::Cancelled,
            e => RestError::Transport(e),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<base64::DecodeError> for RestError {
    fn from(e: base64::DecodeError) -> Self {
        RestError::Base64Decode(e)
    }
}

impl From<std::io::Error> for RestError {
    fn from(e: std::io::Error) -> Self {
        RestError::Io(e)
    }
}

impl RestError {
    /// Create a new API error from a Response
    pub fn from_response(response: Response) -> Self {
        let message = response
            .error
            .clone()
            .unwrap_or_else(|| "unknown error".to_string());
        let code = response.code;
        let request_id = response.request_id.clone();

        RestError::Api {
            message,
            code,
            request_id,
            response: Box::new(response),
        }
    }

    /// Create a new HTTP error
    pub fn http(
        status: u16,
        body: String,
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        RestError::Http {
            status,
            body,
            source,
        }
    }

    /// Check if this error is a permission denied error (403)
    pub fn is_permission_denied(&self) -> bool {
        matches!(
            self,
            RestError::Api {
                code: Some(403),
                ..
            }
        )
    }

    /// Check if this error is a not found error (404)
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            RestError::Api {
                code: Some(404),
                ..
            }
        )
    }

    /// Check if this error is a cancellation ([`RestError::Cancelled`]).
    pub fn is_cancelled(&self) -> bool {
        matches!(self, RestError::Cancelled)
    }

    /// Get the HTTP status code if this is an API error
    pub fn status_code(&self) -> Option<i32> {
        match self {
            RestError::Api { code, .. } => *code,
            RestError::Http { status, .. } => Some(*status as i32),
            _ => None,
        }
    }
}

/// Result type for REST operations
pub type Result<T> = std::result::Result<T, RestError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_permission_denied() {
        let response = Response {
            result: "error".to_string(),
            data: None,
            error: Some("permission denied".to_string()),
            code: Some(403),
            extra: None,
            token: None,
            paging: None,
            job: None,
            time: None,
            access: None,
            exception: None,
            redirect_url: None,
            redirect_code: None,
            request_id: None,
        };

        let error = RestError::from_response(response);
        assert!(error.is_permission_denied());
    }

    #[test]
    fn test_error_not_found() {
        let response = Response {
            result: "error".to_string(),
            data: None,
            error: Some("not found".to_string()),
            code: Some(404),
            extra: None,
            token: None,
            paging: None,
            job: None,
            time: None,
            access: None,
            exception: None,
            redirect_url: None,
            redirect_code: None,
            request_id: None,
        };

        let error = RestError::from_response(response);
        assert!(error.is_not_found());
    }
}
