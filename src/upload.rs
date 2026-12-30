//! File uploads to the platform.
//!
//! [`upload`] (or [`upload_with`] for cancelling, progress and tuning) asks an
//! API endpoint where to send a file, then sends it by one of three methods,
//! chosen from the endpoint's answer ([`UploadMethod`]):
//!
//! * **S3 multipart** when the answer carries AWS bucket details
//!   (`Cloud_Aws_Bucket_Upload__`, `Key`, `Bucket_Endpoint`) and the file is
//!   over 64 MiB or of unknown size. A file of known size up to 64 MiB is sent
//!   as a single `PUT` to the `PUT` URL instead.
//! * **Parts** (`Content-Range` blocks of `Blocksize` bytes to the `PUT` URL)
//!   when the answer has a `Blocksize` (a number or a numeric string) and no
//!   AWS details.
//! * **Single PUT** of the whole file otherwise.
//!
//! When an answer offers both S3 and `Blocksize`, S3 wins, as in the
//! JavaScript library, so both libraries exercise the same server path for
//! the same endpoint.
//!
//! Bodies are streamed: a single `PUT` reads the file as it is sent, and a
//! multipart part is spooled to memory or an un-named temporary file (see
//! [`UploadInfo::part_memory_threshold`]) and streamed from there. Parts are
//! sent by up to [`UploadInfo::parallel_uploads`] worker threads, each part
//! (and a single `PUT`) is tried up to [`UploadInfo::max_attempts`] times, and
//! a [`CancelToken`] stops everything within about 100 ms, returning
//! [`RestError::Cancelled`] (an S3 multipart upload is then aborted, so its
//! parts are not kept).

mod http;

use crate::error::{RestError, Result};
use crate::response::Response;
use crate::rest::Client;
use purecrypto::hash::{sha256, Digest, Sha256};
use rsurl::TempBlob;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// Cancellation handle for uploads (re-exported from rsurl).
///
/// Clones share one state: call [`CancelToken::cancel`] from any thread (a
/// Cancel button, a shutdown handler) to stop every upload holding a clone.
pub use rsurl::CancelToken;

/// Overall request timeout for uploads (1 hour).
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(3600);
/// Connection establishment timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest time an upload connection may go without any progress.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Time limit for the best-effort S3 `AbortMultipartUpload` request.
const ABORT_TIMEOUT: Duration = Duration::from_secs(30);
/// Files up to this size are sent as one `PUT` even when S3 is offered.
const S3_SINGLE_PUT_MAX: u64 = 64 * 1024 * 1024;
/// Largest single `PUT` accepted (S3's own limit).
const SINGLE_PUT_MAX: u64 = 5 * 1024 * 1024 * 1024;

/// Limits for requests that carry upload data.
const DATA_LIMITS: http::Limits = http::Limits {
    connect: CONNECT_TIMEOUT,
    idle: IDLE_TIMEOUT,
    total: UPLOAD_TIMEOUT,
};

/// Lowercase-hex encode a byte slice.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// A writer that hashes what goes through it.
struct HashingWriter<'a, W> {
    inner: W,
    hasher: &'a mut Sha256,
}

impl<W: Write> Write for HashingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Spool up to `max` bytes from `reader` into anonymous temporary storage
/// (short only at EOF), returning the hex SHA-256 of the bytes too when
/// `hash` is set.
///
/// The part lives in memory up to `memory_threshold` bytes and spills to an
/// **un-named** OS temp file beyond that ([`rsurl::TempBlob`]: `O_TMPFILE` on
/// Linux, create-then-unlink elsewhere, delete-on-close on Windows), so a
/// crashing process leaves nothing behind in the temp directory.
fn read_part<R: Read>(
    reader: &mut R,
    max: u64,
    memory_threshold: u64,
    hash: bool,
) -> Result<(TempBlob, Option<String>)> {
    let mut part = TempBlob::with_threshold(memory_threshold);
    let mut src = reader.take(max);
    if hash {
        let mut hasher = Sha256::new();
        io::copy(
            &mut src,
            &mut HashingWriter {
                inner: &mut part,
                hasher: &mut hasher,
            },
        )?;
        Ok((part, Some(hex(&hasher.finalize()))))
    } else {
        io::copy(&mut src, &mut part)?;
        Ok((part, None))
    }
}

/// Legacy progress callback: called with a **delta** in bytes.
///
/// It is called once with `0` when the upload starts, then with the number of
/// body bytes written to the socket since the previous call, as they are
/// written (about every 64 KiB, possibly from worker threads). When an attempt
/// at a part fails and the part is retried, it is called with a **negative**
/// delta that takes that attempt's bytes back, so the sum of all deltas is
/// always the number of bytes currently counted as sent. For a running total
/// and the file size, use [`UploadOptions::on_progress`] instead.
pub type UploadProgressFn = Box<dyn Fn(i64) + Send + Sync>;

/// Running-total progress callback; see [`UploadOptions::on_progress`].
type ProgressTotalFn = dyn Fn(UploadProgress) + Send + Sync;

/// A progress report: a **running total**, not a delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct UploadProgress {
    /// File bytes written to the socket so far, over all parts. It goes down
    /// when a failed attempt's bytes are taken back before a retry.
    pub sent: u64,
    /// Size of the file, when known.
    pub total: Option<u64>,
}

impl UploadProgress {
    /// `sent / total` in `0.0..=1.0`, when the size is known (an empty file
    /// counts as complete).
    pub fn fraction(&self) -> Option<f64> {
        self.total.map(|t| {
            if t == 0 {
                1.0
            } else {
                (self.sent as f64 / t as f64).min(1.0)
            }
        })
    }
}

/// How an upload is sent, as chosen from the server's answer; see the
/// [module docs](self) for the rules. Returned by [`UploadInfo::method`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UploadMethod {
    /// `Content-Range` parts of `blocksize` bytes, `PUT` to the `PUT` URL.
    Parts {
        /// Part size in bytes, from the server's `Blocksize`.
        blocksize: u64,
    },
    /// An S3 multipart upload (signed by the platform's `signV4` endpoint).
    S3Multipart,
    /// The whole file in one `PUT` to the `PUT` URL. Needs the file size and
    /// at most 5 GiB.
    SinglePut,
}

/// Options for [`upload_with`] and [`UploadInfo::apply_options`].
///
/// ```no_run
/// use klbfw::upload::{upload_with, CancelToken, UploadOptions};
/// # let ctx = klbfw::Client::new();
/// # let file = std::fs::File::open("video.mp4")?;
/// let cancel = CancelToken::new();
/// let options = UploadOptions::new()
///     .cancel_token(cancel.clone())
///     .on_progress(|p| {
///         if let Some(f) = p.fraction() {
///             println!("{:.1}%", f * 100.0);
///         }
///     });
/// // `cancel.cancel()` from another thread stops the upload.
/// let response = upload_with(
///     &ctx, "Misc/Debug:testUpload", "POST", Default::default(),
///     file, "video/mp4", options,
/// )?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct UploadOptions {
    cancel: Option<CancelToken>,
    progress: Option<Arc<ProgressTotalFn>>,
    parallel_uploads: Option<usize>,
    max_attempts: Option<u32>,
    retry_backoff: Option<Duration>,
}

impl fmt::Debug for UploadOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadOptions")
            .field("cancel", &self.cancel)
            .field("progress", &self.progress.as_ref().map(|_| "Fn"))
            .field("parallel_uploads", &self.parallel_uploads)
            .field("max_attempts", &self.max_attempts)
            .field("retry_backoff", &self.retry_backoff)
            .finish()
    }
}

impl UploadOptions {
    /// Default options: no cancel token, no progress callback, and the
    /// [`UploadInfo`] defaults for everything else.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stop the upload when `token` is cancelled. Every request of the upload
    /// watches it: the transfer in flight is torn down within about 100 ms,
    /// nothing is retried, an S3 multipart upload is aborted, and the upload
    /// returns [`RestError::Cancelled`]. (The short platform API calls made
    /// along the way, such as `signV4` and `Complete`, are not interrupted;
    /// the token is checked before each.)
    pub fn cancel_token(mut self, token: CancelToken) -> Self {
        self.cancel = Some(token);
        self
    }

    /// Call `f` with the **running total** of bytes sent (see
    /// [`UploadProgress`]) as body bytes are written to the socket: once with
    /// `0` at the start, then about every 64 KiB. With parallel parts it is
    /// called from worker threads, one call at a time.
    pub fn on_progress(mut self, f: impl Fn(UploadProgress) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(f));
        self
    }

    /// Set [`UploadInfo::parallel_uploads`].
    pub fn parallel_uploads(mut self, n: usize) -> Self {
        self.parallel_uploads = Some(n);
        self
    }

    /// Set [`UploadInfo::max_attempts`].
    pub fn max_attempts(mut self, n: u32) -> Self {
        self.max_attempts = Some(n);
        self
    }

    /// Set [`UploadInfo::retry_backoff`].
    pub fn retry_backoff(mut self, base: Duration) -> Self {
        self.retry_backoff = Some(base);
        self
    }
}

/// Upload configuration and state for file uploads.
/// Supports different upload methods: direct PUT, multi-part uploads, and AWS S3 uploads.
pub struct UploadInfo {
    /// PUT URL for upload
    put: String,
    /// Complete endpoint to call after upload
    complete: String,
    /// Context for making API calls
    ctx: Client,
    /// Upper bound on the size of a single multipart part, in MB (defaults to
    /// 1024). The part size is otherwise chosen automatically to target ~10000
    /// parts; this caps that value.
    pub max_part_size: i64,
    /// Number of parts sent at the same time, each by its own worker thread
    /// (defaults to 3; `0` counts as 1). Up to this many parts, plus the one
    /// being read from the file, exist at once, in memory or in un-named
    /// temporary files (see [`part_memory_threshold`](Self::part_memory_threshold)).
    pub parallel_uploads: usize,
    /// Multipart parts up to this many bytes are held in memory; larger ones
    /// are spooled to an un-named temporary file (no directory entry, so
    /// nothing is left behind if the process dies) and streamed from there.
    /// Defaults to 1 MiB ([`rsurl::tmpfile::DEFAULT_SPILL_THRESHOLD`]); set to
    /// `u64::MAX` to never touch the disk.
    pub part_memory_threshold: u64,
    /// Attempts per part, and for a single `PUT` (defaults to 3; `0` counts
    /// as 1). Network errors and HTTP 408, 429 and 5xx answers are retried;
    /// other answers and cancellation are not.
    pub max_attempts: u32,
    /// Wait before the first retry; the n-th retry waits n times this
    /// (defaults to 1 s, so 1 s then 2 s).
    pub retry_backoff: Duration,
    /// Legacy delta progress callback
    progress: Option<Arc<UploadProgressFn>>,
    /// Running-total progress callback
    progress_total: Option<Arc<ProgressTotalFn>>,
    /// Cancellation handle
    cancel: Option<CancelToken>,

    // PUT upload specific
    blocksize: Option<u64>,

    // AWS upload specific
    aws_id: Option<String>,
    aws_key: Option<String>,
    aws_region: Option<String>,
    aws_name: Option<String>,
    aws_host: Option<String>,
    aws_upload_id: Option<String>,
    aws_tags: Arc<Mutex<Vec<String>>>,
    /// URL scheme for the bucket endpoint (`http` only in tests).
    aws_scheme: &'static str,
}

impl fmt::Debug for UploadInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadInfo")
            .field("method", &self.method())
            .field("max_part_size", &self.max_part_size)
            .field("parallel_uploads", &self.parallel_uploads)
            .field("part_memory_threshold", &self.part_memory_threshold)
            .field("max_attempts", &self.max_attempts)
            .field("retry_backoff", &self.retry_backoff)
            .finish_non_exhaustive()
    }
}

/// Extract the `UploadId` from an S3 `InitiateMultipartUploadResult` document.
///
/// A minimal forward-only XML scan: it tracks element depth, skips the prolog,
/// comments, processing instructions and doctype, and returns as soon as the
/// `UploadId` element directly under the root element is closed — the rest of
/// the document is never read. Namespace prefixes are ignored when matching
/// the name. Returns `None` if the element is missing, empty, contains child
/// elements, uses an unknown entity, or the document is cut short.
fn find_upload_id(xml: &str) -> Option<String> {
    let mut rest = xml;
    let mut depth = 0usize;
    // Raw text of the UploadId element while we are inside it.
    let mut capture: Option<String> = None;

    loop {
        let lt = rest.find('<')?;
        if let Some(text) = capture.as_mut() {
            text.push_str(&decode_xml_text(&rest[..lt])?);
        }
        rest = &rest[lt..];

        if let Some(r) = rest.strip_prefix("<!--") {
            rest = &r[r.find("-->")? + 3..];
        } else if let Some(r) = rest.strip_prefix("<![CDATA[") {
            let end = r.find("]]>")?;
            if let Some(text) = capture.as_mut() {
                text.push_str(&r[..end]);
            }
            rest = &r[end + 3..];
        } else if rest.starts_with("<?") {
            rest = &rest[rest.find("?>")? + 2..];
        } else if rest.starts_with("<!") {
            rest = &rest[rest.find('>')? + 1..];
        } else if let Some(r) = rest.strip_prefix("</") {
            rest = &r[r.find('>')? + 1..];
            depth = depth.checked_sub(1)?;
            if let Some(text) = capture.take() {
                let id = text.trim();
                return (!id.is_empty()).then(|| id.to_string());
            }
        } else {
            // Start tag: find its end, skipping '>' inside quoted attribute values.
            let mut quote = None;
            let end = rest
                .char_indices()
                .skip(1)
                .find_map(|(i, c)| match (quote, c) {
                    (None, '"' | '\'') => {
                        quote = Some(c);
                        None
                    }
                    (Some(q), _) if c == q => {
                        quote = None;
                        None
                    }
                    (None, '>') => Some(i),
                    _ => None,
                })?;
            let tag = &rest[1..end];
            rest = &rest[end + 1..];
            if capture.is_some() {
                return None; // UploadId must not contain child elements
            }
            if tag.ends_with('/') {
                continue; // self-closing: depth unchanged
            }
            depth += 1;
            let name = tag
                .split(|c: char| c.is_ascii_whitespace())
                .next()
                .unwrap_or("");
            let local = name.rsplit(':').next().unwrap_or(name);
            if depth == 2 && local == "UploadId" {
                capture = Some(String::new());
            }
        }
    }
}

/// Decode XML character data: the five predefined entities plus numeric
/// character references. Returns `None` on an unknown or malformed entity.
fn decode_xml_text(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let r = &rest[amp + 1..];
        let semi = r.find(';')?;
        let ent = &r[..semi];
        let c = match ent {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let code = if let Some(hex) = ent.strip_prefix("#x") {
                    u32::from_str_radix(hex, 16).ok()?
                } else {
                    ent.strip_prefix('#')?.parse().ok()?
                };
                char::from_u32(code)?
            }
        };
        out.push(c);
        rest = &r[semi + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// Authorization response structure
#[derive(Debug, Deserialize)]
struct UploadAuth {
    authorization: String,
}

/// Read the server's `Blocksize`: a positive integer, as a JSON number or a
/// numeric string (the platform sends many numbers as strings).
fn parse_blocksize(v: &Value) -> Option<u64> {
    let n = match v {
        Value::Number(n) => n.as_u64().or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && *f >= 0.0 && *f <= u64::MAX as f64)
                .map(|f| f as u64)
        }),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }?;
    (n > 0).then_some(n)
}

/// Whether a failed attempt is worth retrying: network failures and
/// overload/server-error statuses, never a cancellation.
fn is_retryable(e: &RestError) -> bool {
    match e {
        RestError::Transport(t) => matches!(
            t,
            rsurl::Error::Io(_) | rsurl::Error::BadResponse(_) | rsurl::Error::UnexpectedEof
        ),
        RestError::Http { status, .. } => matches!(*status, 408 | 429 | 500..=599),
        _ => false,
    }
}

/// Run `attempt` up to `max_attempts` times (at least once). Before retry n
/// (1-based) it waits `backoff * n` through `sleep`, which returns `false`
/// when the wait was cut short by a stop. Stops retrying as soon as `stopped`
/// says so; never retries a non-retryable error.
fn retry<T>(
    max_attempts: u32,
    backoff: Duration,
    stopped: &dyn Fn() -> bool,
    sleep: &dyn Fn(Duration) -> bool,
    mut attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    let max_attempts = max_attempts.max(1);
    let mut n = 1;
    loop {
        match attempt() {
            Ok(v) => return Ok(v),
            Err(e) => {
                if n >= max_attempts || !is_retryable(&e) || stopped() {
                    return Err(e);
                }
                if !sleep(backoff.saturating_mul(n)) {
                    return Err(e);
                }
                n += 1;
            }
        }
    }
}

/// Cancellation state of one upload: the caller's token, plus an internal
/// flag raised when a part fails for good so the other workers stop too.
struct Control<'a> {
    user: Option<&'a CancelToken>,
    failed: AtomicBool,
}

impl<'a> Control<'a> {
    fn new(user: Option<&'a CancelToken>) -> Self {
        Control {
            user,
            failed: AtomicBool::new(false),
        }
    }

    fn user_cancelled(&self) -> bool {
        self.user.is_some_and(|t| t.is_cancelled())
    }

    /// Whether in-flight work should stop (cancelled, or another part failed).
    fn stopped(&self) -> bool {
        self.user_cancelled() || self.failed.load(Ordering::SeqCst)
    }

    fn check(&self) -> Result<()> {
        if self.user_cancelled() {
            Err(RestError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Sleep `d`, waking every [`http::POLL`] to check [`stopped`](Self::stopped).
    /// Returns `false` if stopped.
    fn sleep(&self, d: Duration) -> bool {
        let end = std::time::Instant::now() + d;
        loop {
            if self.stopped() {
                return false;
            }
            let now = std::time::Instant::now();
            if now >= end {
                return true;
            }
            std::thread::sleep((end - now).min(http::POLL));
        }
    }
}

/// Progress accounting shared by every request of one upload.
struct Tracker<'a> {
    sent: Mutex<u64>,
    total: Option<u64>,
    delta: Option<&'a UploadProgressFn>,
    running: Option<&'a ProgressTotalFn>,
}

impl Tracker<'_> {
    /// Count `d` more (or, when negative, fewer) bytes as sent and report it.
    /// Callbacks run under the lock so totals are reported in order.
    fn add(&self, d: i64) {
        let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        *sent = sent.saturating_add_signed(d);
        if let Some(cb) = self.delta {
            cb(d);
        }
        if let Some(cb) = self.running {
            cb(UploadProgress {
                sent: *sent,
                total: self.total,
            });
        }
    }
}

/// One attempt at sending `len` bytes of `body`: counts bytes into `tracker`
/// as they are written and takes them back if the attempt fails or the
/// server rejects it, so a retry starts from a clean count.
#[allow(clippy::too_many_arguments)]
fn send_counted(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &mut dyn Read,
    len: u64,
    ctl: &Control<'_>,
    tracker: &Tracker<'_>,
    what: &str,
) -> Result<http::Response> {
    let mut counted: u64 = 0;
    let stopped = || ctl.stopped();
    let r = http::send(
        method,
        url,
        headers,
        body,
        len,
        &stopped,
        DATA_LIMITS,
        &mut |n| {
            counted += n;
            tracker.add(n as i64);
        },
    );
    let r = match r {
        Ok(resp) if (200..300).contains(&resp.status) => Ok(resp),
        Ok(resp) => Err(RestError::http(
            resp.status,
            format!(
                "{what} failed with status {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            ),
            None,
        )),
        Err(e) => Err(e),
    };
    if r.is_err() && counted > 0 {
        tracker.add(-(counted.min(i64::MAX as u64) as i64));
    }
    r
}

/// A part read from the file, ready to send.
struct Part {
    /// 1-based part number.
    no: u32,
    /// Offset of the part's first byte in the file.
    offset: u64,
    blob: TempBlob,
    /// Hex SHA-256 of the part, when the method signs payloads.
    sha256: Option<String>,
}

/// Upload a file to a REST API endpoint
///
/// Same as [`upload_with`] with default [`UploadOptions`] and the legacy
/// delta `progress` callback (see [`UploadProgressFn`]).
///
/// # Arguments
/// * `ctx` - REST context for authentication
/// * `path` - API endpoint path
/// * `method` - HTTP method for initial request
/// * `params` - Parameters for initial API request
/// * `reader` - Reader for file content
/// * `mime_type` - MIME type of the file
/// * `progress` - Optional progress callback
pub fn upload<R: Read + Seek>(
    ctx: &Client,
    path: &str,
    method: &str,
    params: HashMap<String, Value>,
    reader: R,
    mime_type: &str,
    progress: Option<UploadProgressFn>,
) -> Result<Response> {
    upload_inner(
        ctx,
        path,
        method,
        params,
        reader,
        mime_type,
        progress,
        UploadOptions::default(),
    )
}

/// Upload a file to a REST API endpoint, with [`UploadOptions`] for
/// cancelling, running-total progress, parallelism and retries.
///
/// Asks `path` (with `params`, plus `size` when the reader's length can be
/// found by seeking) where to send the file, sends it by the method the
/// answer selects (see the [module docs](self)), and returns the response of
/// the completion call. A cancelled upload returns [`RestError::Cancelled`].
pub fn upload_with<R: Read + Seek>(
    ctx: &Client,
    path: &str,
    method: &str,
    params: HashMap<String, Value>,
    reader: R,
    mime_type: &str,
    options: UploadOptions,
) -> Result<Response> {
    upload_inner(ctx, path, method, params, reader, mime_type, None, options)
}

#[allow(clippy::too_many_arguments)]
fn upload_inner<R: Read + Seek>(
    ctx: &Client,
    path: &str,
    method: &str,
    mut params: HashMap<String, Value>,
    mut reader: R,
    mime_type: &str,
    progress: Option<UploadProgressFn>,
    options: UploadOptions,
) -> Result<Response> {
    // Try to determine file size
    let file_size = reader.seek(SeekFrom::End(0)).ok().and_then(|size| {
        reader.seek(SeekFrom::Start(0)).ok()?;
        Some(size as i64)
    });

    // Add size to params if known
    if let Some(size) = file_size {
        params
            .entry("size".to_string())
            .or_insert(Value::Number(size.into()));
    }

    if options.cancel.as_ref().is_some_and(|t| t.is_cancelled()) {
        return Err(RestError::Cancelled);
    }

    // Make initial API request to get upload info
    let response = ctx.do_request(path, method, params)?;
    let upload_info: HashMap<String, Value> = response.apply()?;

    // Prepare upload
    let mut uploader = UploadInfo::prepare(upload_info, ctx.clone())?;
    if let Some(progress_fn) = progress {
        uploader.set_progress(progress_fn);
    }
    uploader.apply_options(options);

    // Perform upload
    uploader.do_upload(&mut reader, mime_type, file_size)
}

impl UploadInfo {
    /// Prepare an upload from server response
    pub fn prepare(req: HashMap<String, Value>, ctx: Client) -> Result<Self> {
        let put = req
            .get("PUT")
            .and_then(|v| v.as_str())
            .ok_or_else(|| RestError::Other("Missing PUT parameter".to_string()))?
            .to_string();

        let complete = req
            .get("Complete")
            .and_then(|v| v.as_str())
            .ok_or_else(|| RestError::Other("Missing Complete parameter".to_string()))?
            .to_string();

        let mut uploader = UploadInfo {
            put,
            complete,
            ctx,
            max_part_size: 1024,
            parallel_uploads: 3,
            part_memory_threshold: rsurl::tmpfile::DEFAULT_SPILL_THRESHOLD,
            max_attempts: 3,
            retry_backoff: Duration::from_secs(1),
            progress: None,
            progress_total: None,
            cancel: None,
            blocksize: req.get("Blocksize").and_then(parse_blocksize),
            aws_id: None,
            aws_key: None,
            aws_region: None,
            aws_name: None,
            aws_host: None,
            aws_upload_id: None,
            aws_tags: Arc::new(Mutex::new(Vec::new())),
            aws_scheme: "https",
        };

        // Check for AWS S3 parameters
        if let Some(aws_id) = req
            .get("Cloud_Aws_Bucket_Upload__")
            .and_then(|v| v.as_str())
        {
            if let Some(bucket) = req.get("Bucket_Endpoint").and_then(|v| v.as_object()) {
                if let (Some(key), Some(region), Some(name), Some(host)) = (
                    req.get("Key").and_then(|v| v.as_str()),
                    bucket.get("Region").and_then(|v| v.as_str()),
                    bucket.get("Name").and_then(|v| v.as_str()),
                    bucket.get("Host").and_then(|v| v.as_str()),
                ) {
                    uploader.aws_id = Some(aws_id.to_string());
                    uploader.aws_key = Some(key.to_string());
                    uploader.aws_region = Some(region.to_string());
                    uploader.aws_name = Some(name.to_string());
                    uploader.aws_host = Some(host.to_string());
                }
            }
        }

        Ok(uploader)
    }

    /// The method this upload uses for a large file or one of unknown size.
    /// See [`method_for_size`](Self::method_for_size) for a given size.
    pub fn method(&self) -> UploadMethod {
        self.method_for_size(None)
    }

    /// The method [`do_upload`](Self::do_upload) uses for a file of
    /// `file_size` bytes (`None`: unknown). The rules are in the
    /// [module docs](self): S3 multipart when offered, except for a known size
    /// up to 64 MiB (single `PUT`); otherwise `Blocksize` parts when offered;
    /// otherwise a single `PUT`.
    pub fn method_for_size(&self, file_size: Option<u64>) -> UploadMethod {
        if self.aws_id.is_some() {
            match file_size {
                Some(size) if size <= S3_SINGLE_PUT_MAX => UploadMethod::SinglePut,
                _ => UploadMethod::S3Multipart,
            }
        } else if let Some(blocksize) = self.blocksize {
            UploadMethod::Parts { blocksize }
        } else {
            UploadMethod::SinglePut
        }
    }

    /// Set the legacy delta progress callback (see [`UploadProgressFn`]).
    pub fn set_progress(&mut self, progress: UploadProgressFn) {
        self.progress = Some(Arc::new(progress));
    }

    /// Set a running-total progress callback (see
    /// [`UploadOptions::on_progress`]). It can be used together with
    /// [`set_progress`](Self::set_progress).
    pub fn set_on_progress(&mut self, f: impl Fn(UploadProgress) + Send + Sync + 'static) {
        self.progress_total = Some(Arc::new(f));
    }

    /// Stop the upload when `token` is cancelled (see
    /// [`UploadOptions::cancel_token`]).
    pub fn set_cancel_token(&mut self, token: CancelToken) {
        self.cancel = Some(token);
    }

    /// The cancel token set on this upload, if any.
    pub fn cancel_token(&self) -> Option<&CancelToken> {
        self.cancel.as_ref()
    }

    /// Apply `options`; settings it leaves unset keep their current values.
    pub fn apply_options(&mut self, options: UploadOptions) {
        if let Some(t) = options.cancel {
            self.cancel = Some(t);
        }
        if let Some(p) = options.progress {
            self.progress_total = Some(p);
        }
        if let Some(n) = options.parallel_uploads {
            self.parallel_uploads = n;
        }
        if let Some(n) = options.max_attempts {
            self.max_attempts = n;
        }
        if let Some(d) = options.retry_backoff {
            self.retry_backoff = d;
        }
    }

    /// Perform the upload
    ///
    /// Sends the file by [`method_for_size`](Self::method_for_size)`(file_size)`
    /// and returns the response of the completion call. A single `PUT` needs
    /// `file_size` and reads exactly that many bytes from the reader's current
    /// position (seeking back there to retry).
    pub fn do_upload<R: Read + Seek>(
        &mut self,
        reader: &mut R,
        mime_type: &str,
        file_size: Option<i64>,
    ) -> Result<Response> {
        let size = file_size.map(|s| s.max(0) as u64);
        let cancel = self.cancel.clone();
        let ctl = Control::new(cancel.as_ref());
        ctl.check()?;
        let progress = self.progress.clone();
        let progress_total = self.progress_total.clone();
        let tracker = Tracker {
            sent: Mutex::new(0),
            total: size,
            delta: progress.as_deref(),
            running: progress_total.as_deref(),
        };

        // Report start
        tracker.add(0);

        match self.method_for_size(size) {
            UploadMethod::Parts { blocksize } => {
                self.part_upload(reader, mime_type, blocksize, &ctl, &tracker)
            }
            UploadMethod::S3Multipart => self.aws_upload(reader, mime_type, size, &ctl, &tracker),
            UploadMethod::SinglePut => self.put_upload(reader, mime_type, size, &ctl, &tracker),
        }
    }

    /// Run `attempt` with this upload's retry policy.
    fn with_retry<T>(&self, ctl: &Control<'_>, attempt: impl FnMut() -> Result<T>) -> Result<T> {
        let r = retry(
            self.max_attempts,
            self.retry_backoff,
            &|| ctl.stopped(),
            &|d| ctl.sleep(d),
            attempt,
        );
        if ctl.user_cancelled() {
            return Err(RestError::Cancelled);
        }
        r
    }

    /// Single PUT of the whole file, streamed from the reader
    fn put_upload<R: Read + Seek>(
        &self,
        reader: &mut R,
        mime_type: &str,
        file_size: Option<u64>,
        ctl: &Control<'_>,
        tracker: &Tracker<'_>,
    ) -> Result<Response> {
        let size = file_size
            .ok_or_else(|| RestError::Other("File size required for PUT upload".to_string()))?;

        if size > SINGLE_PUT_MAX {
            return Err(RestError::Other(
                "File too large for PUT upload (>5GB)".to_string(),
            ));
        }

        let start = reader.stream_position()?;
        self.with_retry(ctl, || {
            reader.seek(SeekFrom::Start(start))?;
            send_counted(
                "PUT",
                &self.put,
                &[("Content-Type", mime_type)],
                &mut reader.by_ref().take(size),
                size,
                ctl,
                tracker,
                "PUT upload",
            )
        })?;

        ctl.check()?;
        self.complete()
    }

    /// Read the file into parts of `part_size` bytes and hand them to `send`
    /// on up to `parallel_uploads` worker threads. Stops at the first part
    /// that fails for good (after its retries) or on cancellation. With
    /// `min_one_part`, an empty file still yields one (empty) part. Returns
    /// the number of parts sent.
    fn run_parts<R: Read>(
        &self,
        reader: &mut R,
        part_size: u64,
        hash: bool,
        min_one_part: bool,
        ctl: &Control<'_>,
        send: &(dyn Fn(&mut Part) -> Result<()> + Sync),
    ) -> Result<u32> {
        let workers = self.parallel_uploads.max(1);
        let first_err: Mutex<Option<RestError>> = Mutex::new(None);
        let fail = |e: RestError| {
            let mut slot = first_err.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(e);
            }
            ctl.failed.store(true, Ordering::SeqCst);
        };

        let mut parts = 0u32;
        // Rendezvous channel: a part is read only once a worker is free to
        // take the previous one, bounding parts in existence to workers + 1.
        let (tx, rx) = mpsc::sync_channel::<Part>(0);
        let rx = Mutex::new(rx);
        std::thread::scope(|s| {
            let rx = &rx;
            let fail = &fail;
            for _ in 0..workers {
                s.spawn(move || loop {
                    let next = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok(mut part) = next else { break };
                    if ctl.stopped() {
                        continue; // drain without sending
                    }
                    if let Err(e) = send(&mut part) {
                        fail(e);
                    }
                });
            }

            let mut offset = 0u64;
            while !ctl.stopped() {
                let (blob, sha256) =
                    match read_part(reader, part_size, self.part_memory_threshold, hash) {
                        Ok(v) => v,
                        Err(e) => {
                            fail(e);
                            break;
                        }
                    };
                let len = blob.len();
                if len == 0 && !(min_one_part && parts == 0) {
                    break;
                }
                parts += 1;
                let part = Part {
                    no: parts,
                    offset,
                    blob,
                    sha256,
                };
                offset += len;
                if tx.send(part).is_err() {
                    break;
                }
                if len < part_size {
                    break; // EOF
                }
            }
            drop(tx);
        });

        ctl.check()?;
        if let Some(e) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(e);
        }
        Ok(parts)
    }

    /// Multipart upload using blocksize
    fn part_upload<R: Read>(
        &self,
        reader: &mut R,
        mime_type: &str,
        blocksize: u64,
        ctl: &Control<'_>,
        tracker: &Tracker<'_>,
    ) -> Result<Response> {
        self.run_parts(reader, blocksize, false, false, ctl, &|part| {
            self.upload_part(part, mime_type, ctl, tracker)
        })?;
        ctl.check()?;
        self.complete()
    }

    /// Upload a single part (with retries)
    fn upload_part(
        &self,
        part: &mut Part,
        mime_type: &str,
        ctl: &Control<'_>,
        tracker: &Tracker<'_>,
    ) -> Result<()> {
        let size = part.blob.len();
        let end = (part.offset + size).saturating_sub(1);
        let range = format!("bytes {}-{}/*", part.offset, end);

        self.with_retry(ctl, || {
            part.blob.seek(SeekFrom::Start(0))?;
            send_counted(
                "PUT",
                &self.put,
                &[("Content-Type", mime_type), ("Content-Range", &range)],
                &mut part.blob,
                size,
                ctl,
                tracker,
                "Part upload",
            )
            .map(|_| ())
        })
    }

    /// AWS S3 multipart upload for large files
    fn aws_upload<R: Read>(
        &mut self,
        reader: &mut R,
        mime_type: &str,
        file_size: Option<u64>,
        ctl: &Control<'_>,
        tracker: &Tracker<'_>,
    ) -> Result<Response> {
        // Choose the part size in bytes: aim for ~10000 parts with a 5 MiB floor
        // (S3's multipart minimum). When the size is unknown (streaming), fall
        // back to 526 MiB, which stays under 10000 parts up to ~5 TB. This
        // matches the reference JS client; the previous MB-rounded formula could
        // overshoot S3's 10000-part limit for some sizes. The auto value is then
        // capped by the caller-configurable `max_part_size` (kept at or above the
        // 5 MiB floor so the clamp range stays valid).
        const MIN_PART: u64 = 5 * 1024 * 1024;
        let cap = (self.max_part_size.max(0) as u64)
            .saturating_mul(1024 * 1024)
            .max(MIN_PART);
        let block_size: u64 = match file_size {
            Some(size) => {
                if size > 5 * 1024 * 1024 * 1024 * 1024 {
                    return Err(RestError::Other(
                        "File exceeds AWS S3 5TB limit".to_string(),
                    ));
                }
                // ceil(size / 10000)
                size.div_ceil(10000).clamp(MIN_PART, cap)
            }
            None => 551550976u64.min(cap),
        };

        // Initialize AWS multipart upload
        self.aws_init(mime_type, ctl)?;

        let result = self
            .run_parts(reader, block_size, true, true, ctl, &|part| {
                self.aws_upload_part(part, ctl, tracker)
            })
            .and_then(|parts| {
                ctl.check()?;
                self.aws_finalize(parts, ctl)
            });
        if let Err(e) = result {
            // Don't leave the uploaded parts stored (and billed) in the bucket.
            self.aws_abort();
            return Err(e);
        }

        // Trigger the server-side completion handler. The AWS multipart path
        // uses a dedicated endpoint rather than the generic Complete URL.
        let aws_id = self
            .aws_id
            .as_ref()
            .ok_or_else(|| RestError::Other("AWS upload not initialized".to_string()))?;
        self.ctx.do_request(
            &format!("Cloud/Aws/Bucket/Upload/{}:handleComplete", aws_id),
            "POST",
            HashMap::<String, Value>::new(),
        )
    }

    /// Upload a single part to AWS S3 (with retries; each attempt is signed
    /// afresh)
    fn aws_upload_part(
        &self,
        part: &mut Part,
        ctl: &Control<'_>,
        tracker: &Tracker<'_>,
    ) -> Result<()> {
        let size = part.blob.len();
        let upload_id = self
            .aws_upload_id
            .as_ref()
            .ok_or_else(|| RestError::Other("AWS upload not initialized".to_string()))?;
        let body_hash = part
            .sha256
            .clone()
            .ok_or_else(|| RestError::Other("AWS part hash missing".to_string()))?;
        let query = format!("partNumber={}&uploadId={}", part.no, upload_id);

        let etag = self.with_retry(ctl, || {
            ctl.check()?;
            let (url, headers) = self.aws_sign("PUT", &query, &body_hash, Vec::new())?;
            let headers: Vec<(&str, &str)> = headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            part.blob.seek(SeekFrom::Start(0))?;
            let resp = send_counted(
                "PUT",
                &url,
                &headers,
                &mut part.blob,
                size,
                ctl,
                tracker,
                "AWS part upload",
            )?;
            resp.header("ETag")
                .map(str::to_string)
                .ok_or_else(|| RestError::Other("Missing ETag in AWS response".to_string()))
        })?;

        self.set_tag(part.no, etag);
        Ok(())
    }

    /// Store ETag for a part
    fn set_tag(&self, part_no: u32, tag: String) {
        let mut tags = self.aws_tags.lock().unwrap_or_else(|e| e.into_inner());
        let pos = (part_no - 1) as usize;

        while tags.len() <= pos {
            tags.push(String::new());
        }
        tags[pos] = tag;
    }

    /// Initialize AWS multipart upload
    fn aws_init(&mut self, mime_type: &str, ctl: &Control<'_>) -> Result<()> {
        ctl.check()?;
        let headers = vec![
            ("Content-Type".to_string(), mime_type.to_string()),
            ("X-Amz-Acl".to_string(), "private".to_string()),
        ];

        let response = self.aws_request(
            "POST",
            "uploads=",
            Vec::new(),
            headers,
            ctl.user,
            UPLOAD_TIMEOUT,
        )?;

        let body = response.text()?;
        let upload_id = find_upload_id(&body).ok_or_else(|| {
            RestError::Other("Failed to parse AWS response: no UploadId found".to_string())
        })?;

        self.aws_upload_id = Some(upload_id);
        Ok(())
    }

    /// Finalize AWS multipart upload of `parts` parts
    fn aws_finalize(&self, parts: u32, ctl: &Control<'_>) -> Result<()> {
        let xml = {
            let tags = self.aws_tags.lock().unwrap_or_else(|e| e.into_inner());
            if tags.len() != parts as usize || tags.iter().any(|t| t.is_empty()) {
                return Err(RestError::Other(
                    "AWS upload is missing part ETags".to_string(),
                ));
            }
            let mut xml = String::from("<CompleteMultipartUpload>");
            for (n, tag) in tags.iter().enumerate() {
                xml.push_str(&format!(
                    "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                    n + 1,
                    tag
                ));
            }
            xml.push_str("</CompleteMultipartUpload>");
            xml
        };

        let upload_id = self
            .aws_upload_id
            .as_ref()
            .ok_or_else(|| RestError::Other("AWS upload not initialized".to_string()))?;

        let query = format!("uploadId={}", upload_id);
        let headers = vec![("Content-Type".to_string(), "text/xml".to_string())];

        let response = self.aws_request(
            "POST",
            &query,
            xml.into_bytes(),
            headers,
            ctl.user,
            UPLOAD_TIMEOUT,
        )?;

        // Read response to ensure completion
        let _ = response.text()?;
        Ok(())
    }

    /// Best-effort `AbortMultipartUpload`, so a failed or cancelled upload
    /// leaves no parts stored. Not cancellable (it runs because of a cancel);
    /// errors are ignored.
    fn aws_abort(&self) {
        let Some(upload_id) = self.aws_upload_id.as_ref() else {
            return;
        };
        let query = format!("uploadId={}", upload_id);
        let _ = self.aws_request(
            "DELETE",
            &query,
            Vec::new(),
            Vec::new(),
            None,
            ABORT_TIMEOUT,
        );
    }

    /// Have the platform sign an S3 request (`signV4`); returns the URL and
    /// the full header set to send.
    fn aws_sign(
        &self,
        method: &str,
        query: &str,
        body_hash: &str,
        mut headers: Vec<(String, String)>,
    ) -> Result<(String, Vec<(String, String)>)> {
        let missing = || RestError::Other("AWS upload not initialized".to_string());
        let aws_key = self.aws_key.as_ref().ok_or_else(missing)?;
        let aws_name = self.aws_name.as_ref().ok_or_else(missing)?;
        let aws_host = self.aws_host.as_ref().ok_or_else(missing)?;
        let aws_region = self.aws_region.as_ref().ok_or_else(missing)?;
        let aws_id = self.aws_id.as_ref().ok_or_else(missing)?;

        let timestamp = crate::time::Time::now()?.amz_date();
        let date = &timestamp[..8];

        headers.push(("X-Amz-Content-Sha256".to_string(), body_hash.to_string()));
        headers.push(("X-Amz-Date".to_string(), timestamp.clone()));

        // Build the string-to-sign for the server's signV4 endpoint. The server
        // reconstructs the AWS SigV4 canonical request from these newline-joined
        // lines, so every signed-header line, the signed-headers list, and the
        // trailing payload hash must be present — otherwise AWS rejects the
        // signature with HTTP 400. This mirrors the reference JS client.
        let mut auth_parts = vec![
            "AWS4-HMAC-SHA256".to_string(),
            timestamp.clone(),
            format!("{}/{}/s3/aws4_request", date, aws_region),
            method.to_string(),
            format!("/{}/{}", aws_name, aws_key),
            query.to_string(),
            format!("host:{}", aws_host),
        ];

        // Sign "host" plus every x-* header, ordered by header name.
        let mut signed_headers = vec!["host".to_string()];
        let mut amz: Vec<(String, &str)> = headers
            .iter()
            .map(|(k, v)| (k.to_lowercase(), v.as_str()))
            .filter(|(k, _)| k.starts_with("x-"))
            .collect();
        amz.sort();
        for (lower, value) in amz {
            auth_parts.push(format!("{}:{}", lower, value));
            signed_headers.push(lower);
        }

        auth_parts.push(String::new());
        auth_parts.push(signed_headers.join(";"));
        auth_parts.push(body_hash.to_string());

        // Get signature from API
        let auth_str = auth_parts.join("\n");
        let mut params = HashMap::new();
        params.insert("headers".to_string(), Value::String(auth_str));

        let auth_response = self.ctx.do_request(
            &format!("Cloud/Aws/Bucket/Upload/{}:signV4", aws_id),
            "POST",
            params,
        )?;
        let auth: UploadAuth = auth_response.apply()?;

        headers.push(("Authorization".to_string(), auth.authorization));

        let url = format!(
            "{}://{}/{}/{}?{}",
            self.aws_scheme, aws_host, aws_name, aws_key, query
        );
        Ok((url, headers))
    }

    /// Make a small (in-memory body) signed AWS S3 request through rsurl
    fn aws_request(
        &self,
        method: &str,
        query: &str,
        buffer: Vec<u8>,
        headers: Vec<(String, String)>,
        cancel: Option<&CancelToken>,
        max_time: Duration,
    ) -> Result<rsurl::Response> {
        // sha256 of the empty input is the well-known e3b0c4... digest, so the
        // empty case needs no special handling.
        let body_hash = hex(&sha256(&buffer));
        let (url, headers) = self.aws_sign(method, query, &body_hash, headers)?;

        let mut request = rsurl::Request::new(method, &url)?
            .max_time(max_time)
            .connect_timeout(CONNECT_TIMEOUT);
        if let Some(token) = cancel {
            request = request.cancel_token(token.clone());
        }
        for (k, v) in &headers {
            request = request.header(k, v);
        }
        let response = request.body(buffer).send()?;

        if !(200..300).contains(&response.status) {
            return Err(RestError::http(
                response.status,
                format!("AWS request failed with status {}", response.status),
                None,
            ));
        }

        Ok(response)
    }

    /// Complete the upload by calling the complete endpoint
    fn complete(&self) -> Result<Response> {
        self.ctx
            .do_request(&self.complete, "POST", HashMap::<String, Value>::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Cursor};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn test_read_part() {
        // Threshold 0 spills every part to an un-named file; u64::MAX never does.
        for threshold in [0, u64::MAX] {
            let mut reader = Cursor::new(b"0123456789".to_vec());
            let (part, hash) = read_part(&mut reader, 4, threshold, true).unwrap();
            assert_eq!(part.is_in_memory(), threshold == u64::MAX);
            assert_eq!(part.to_vec().unwrap(), b"0123");
            assert_eq!(hash.unwrap(), hex(&sha256(b"0123")));
            let (part, hash) = read_part(&mut reader, 4, threshold, false).unwrap();
            assert_eq!((part.len(), hash), (4, None));
            // Short read at EOF, then empty.
            let (tail, _) = read_part(&mut reader, 4, threshold, false).unwrap();
            assert_eq!(tail.to_vec().unwrap(), b"89");
            let (empty, hash) = read_part(&mut reader, 4, threshold, true).unwrap();
            assert!(empty.is_empty());
            assert_eq!(hash.unwrap(), hex(&sha256(b"")));
        }
    }

    #[test]
    fn test_parse_blocksize() {
        use serde_json::json;
        assert_eq!(parse_blocksize(&json!(5242880)), Some(5242880));
        assert_eq!(parse_blocksize(&json!("5242880")), Some(5242880));
        assert_eq!(parse_blocksize(&json!(" 1024 ")), Some(1024));
        assert_eq!(parse_blocksize(&json!(1024.0)), Some(1024));
        for bad in [
            json!(0),
            json!("0"),
            json!(-5),
            json!("-5"),
            json!(1.5),
            json!("abc"),
            json!(""),
            json!(null),
            json!(true),
            json!([1]),
        ] {
            assert_eq!(parse_blocksize(&bad), None, "{bad}");
        }
    }

    fn info(extra: serde_json::Value) -> UploadInfo {
        let mut req: HashMap<String, Value> = serde_json::from_value(extra).unwrap();
        req.insert("PUT".into(), "http://127.0.0.1:1/put".into());
        req.insert("Complete".into(), "Misc/Debug:complete".into());
        UploadInfo::prepare(req, Client::new()).unwrap()
    }

    fn aws_fields() -> serde_json::Value {
        serde_json::json!({
            "Cloud_Aws_Bucket_Upload__": "clabu-1",
            "Key": "upload/key",
            "Bucket_Endpoint": {"Region": "us-east-1", "Name": "bucket", "Host": "s3.example"},
        })
    }

    #[test]
    fn test_method_choice() {
        let plain = info(serde_json::json!({}));
        assert_eq!(plain.method(), UploadMethod::SinglePut);
        assert_eq!(plain.method_for_size(Some(10)), UploadMethod::SinglePut);

        let parts = info(serde_json::json!({"Blocksize": "1048576"}));
        let want = UploadMethod::Parts { blocksize: 1048576 };
        assert_eq!(parts.method(), want);
        assert_eq!(parts.method_for_size(Some(10)), want);

        let s3 = info(aws_fields());
        assert_eq!(s3.method(), UploadMethod::S3Multipart);
        assert_eq!(s3.method_for_size(Some(64 << 20)), UploadMethod::SinglePut);
        assert_eq!(
            s3.method_for_size(Some((64 << 20) + 1)),
            UploadMethod::S3Multipart
        );

        // Both offered: S3 wins, as in the JS library.
        let mut both = aws_fields();
        both["Blocksize"] = 1048576.into();
        let both = info(both);
        assert_eq!(both.method(), UploadMethod::S3Multipart);
        assert_eq!(both.method_for_size(Some(10)), UploadMethod::SinglePut);
    }

    #[test]
    fn test_retry_policy() {
        let http = |status| RestError::http(status, String::new(), None);
        let net = || RestError::Transport(rsurl::Error::UnexpectedEof);
        assert!(is_retryable(&net()));
        assert!(is_retryable(&http(503)));
        assert!(is_retryable(&http(429)));
        assert!(!is_retryable(&http(403)));
        assert!(!is_retryable(&RestError::Cancelled));
        assert!(!is_retryable(&RestError::Transport(
            rsurl::Error::Cancelled
        )));
        assert!(!is_retryable(&RestError::Io(io::Error::other("disk"))));

        let sleeps = Mutex::new(Vec::new());
        let sleep = |d| {
            sleeps.lock().unwrap().push(d);
            true
        };
        let never = || false;
        let base = Duration::from_millis(10);

        // Fails twice, then succeeds on the third attempt; growing waits.
        let calls = AtomicUsize::new(0);
        let r = retry(3, base, &never, &sleep, || {
            match calls.fetch_add(1, Ordering::SeqCst) {
                0 | 1 => Err(net()),
                _ => Ok(7),
            }
        });
        assert_eq!(r.unwrap(), 7);
        assert_eq!(*sleeps.lock().unwrap(), vec![base, base * 2]);

        // Gives up after max_attempts, returning the last error.
        calls.store(0, Ordering::SeqCst);
        let r: Result<()> = retry(3, base, &never, &sleep, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(http(500))
        });
        assert_eq!(r.unwrap_err().status_code(), Some(500));
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Cancellation and non-retryable errors are not retried; 0 attempts
        // still means one.
        for (attempts, err) in [(3, RestError::Cancelled), (3, http(404)), (0, net())] {
            calls.store(0, Ordering::SeqCst);
            let mut err = Some(err);
            let _ = retry(attempts, base, &never, &sleep, || -> Result<()> {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(err.take().unwrap_or(RestError::Cancelled))
            });
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }

        // A stop between attempts ends the retries.
        calls.store(0, Ordering::SeqCst);
        let _ = retry(3, base, &|| true, &sleep, || -> Result<()> {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(net())
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_upload_progress_fraction() {
        let p = |sent, total| UploadProgress { sent, total };
        assert_eq!(p(5, Some(10)).fraction(), Some(0.5));
        assert_eq!(p(0, Some(0)).fraction(), Some(1.0));
        assert_eq!(p(5, None).fraction(), None);
    }

    // ---- In-process mock of the platform API and an S3 bucket ----------

    #[derive(Debug, Clone)]
    struct Req {
        method: String,
        target: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Req {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    type Handler = dyn Fn(&Req) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync;

    /// A tiny HTTP/1.1 server on 127.0.0.1, stopped and joined on drop.
    struct Mock {
        port: u16,
        log: Arc<Mutex<Vec<Req>>>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Mock {
        fn start(
            handler: impl Fn(&Req) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync + 'static,
        ) -> Mock {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let log = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let handler: Arc<Handler> = Arc::new(handler);
            let (log2, stop2) = (log.clone(), stop.clone());
            let thread = std::thread::spawn(move || {
                let mut conns = Vec::new();
                while !stop2.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((sock, _)) => {
                            let (h, l) = (handler.clone(), log2.clone());
                            conns.push(std::thread::spawn(move || serve(sock, &*h, &l)));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
                for c in conns {
                    let _ = c.join();
                }
            });
            Mock {
                port,
                log,
                stop,
                thread: Some(thread),
            }
        }

        fn client(&self) -> Client {
            Client::with_config(crate::client::Config::new(
                "http".into(),
                format!("127.0.0.1:{}", self.port),
            ))
        }

        fn requests(&self) -> Vec<Req> {
            self.log.lock().unwrap().clone()
        }
    }

    impl Drop for Mock {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn serve(sock: TcpStream, handler: &Handler, log: &Mutex<Vec<Req>>) {
        sock.set_nonblocking(false).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut r = BufReader::new(sock.try_clone().unwrap());
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut it = line.split_whitespace();
        let method = it.next().unwrap_or("").to_string();
        let target = it.next().unwrap_or("").to_string();
        let mut headers = Vec::new();
        loop {
            line.clear();
            r.read_line(&mut line).unwrap();
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            let (k, v) = l.split_once(':').unwrap();
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        let len: usize = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.parse().unwrap())
            .unwrap_or(0);
        let mut body = vec![0; len];
        if r.read_exact(&mut body).is_err() {
            return;
        }
        let req = Req {
            method,
            target,
            headers,
            body,
        };
        log.lock().unwrap().push(req.clone());
        let (status, hdrs, body) = handler(&req);
        let mut out = format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in hdrs {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        out.push_str("\r\n");
        let mut sock = sock;
        let _ = sock.write_all(out.as_bytes());
        let _ = sock.write_all(&body);
    }

    fn api_ok(data: serde_json::Value) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let body = serde_json::json!({"result": "success", "data": data});
        (200, Vec::new(), serde_json::to_vec(&body).unwrap())
    }

    /// An S3 mock: initiate, parts (the first attempt at part 2 gets a 503),
    /// complete, abort, plus the platform's signV4 and handleComplete.
    fn s3_mock(fail_part: Option<u32>) -> Mock {
        let attempts = Arc::new(Mutex::new(HashMap::<String, u32>::new()));
        Mock::start(move |req| {
            let t = req.target.as_str();
            if t.contains(":signV4") {
                return api_ok(serde_json::json!({"authorization": "AWS4-HMAC-SHA256 sig"}));
            }
            if t.contains(":handleComplete") {
                return api_ok(serde_json::json!({"Blob__": "blob-1"}));
            }
            if req.method == "POST" && t.ends_with("?uploads=") {
                let xml = "<InitiateMultipartUploadResult><UploadId>up-1</UploadId>\
                           </InitiateMultipartUploadResult>";
                return (200, Vec::new(), xml.into());
            }
            if req.method == "PUT" && t.contains("partNumber=") {
                let no: u32 = t
                    .split("partNumber=")
                    .nth(1)
                    .unwrap()
                    .split('&')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                let n = {
                    let mut a = attempts.lock().unwrap();
                    let n = a.entry(no.to_string()).or_default();
                    *n += 1;
                    *n
                };
                if Some(no) == fail_part || (no == 2 && n == 1) {
                    return (503, Vec::new(), b"slow down".to_vec());
                }
                return (
                    200,
                    vec![("ETag".into(), format!("\"etag-{no}\""))],
                    Vec::new(),
                );
            }
            if req.method == "POST" && t.contains("uploadId=") {
                return (
                    200,
                    Vec::new(),
                    b"<CompleteMultipartUploadResult/>".to_vec(),
                );
            }
            if req.method == "DELETE" {
                return (204, Vec::new(), Vec::new());
            }
            (404, Vec::new(), Vec::new())
        })
    }

    fn s3_info(mock: &Mock) -> UploadInfo {
        let mut req: HashMap<String, Value> = serde_json::from_value(aws_fields()).unwrap();
        req.insert(
            "PUT".into(),
            format!("http://127.0.0.1:{}/put", mock.port).into(),
        );
        req.insert("Complete".into(), "Misc/Debug:complete".into());
        req.get_mut("Bucket_Endpoint").unwrap()["Host"] = format!("127.0.0.1:{}", mock.port).into();
        let mut up = UploadInfo::prepare(req, mock.client()).unwrap();
        up.aws_scheme = "http";
        up.retry_backoff = Duration::from_millis(10);
        up
    }

    #[test]
    fn test_s3_multipart_parallel_with_retry() {
        let mock = s3_mock(None);
        let mut up = s3_info(&mock);
        // 12 MiB with 5 MiB parts: parts of 5, 5 and 2 MiB.
        let data: Vec<u8> = (0..12 << 20).map(|i: u32| (i % 251) as u8).collect();
        let totals = Arc::new(Mutex::new(Vec::new()));
        let t2 = totals.clone();
        up.set_on_progress(move |p| t2.lock().unwrap().push(p));
        up.part_memory_threshold = 0; // stream parts from temp files
        up.max_part_size = 5; // MB: the 5 MiB S3 minimum

        let resp = up
            .do_upload(&mut Cursor::new(&data), "application/octet-stream", None)
            .unwrap();
        assert_eq!(resp.get_string("Blob__").unwrap(), "blob-1");

        let reqs = mock.requests();
        let mut parts: Vec<&Req> = reqs
            .iter()
            .filter(|r| r.method == "PUT" && r.target.contains("partNumber="))
            .collect();
        assert_eq!(parts.len(), 4, "part 2 is sent twice");
        parts.sort_by_key(|r| r.target.clone());
        let mut seen = HashMap::new();
        for r in &parts {
            let hash = r.header("X-Amz-Content-Sha256").unwrap();
            assert_eq!(hash, hex(&sha256(&r.body)), "payload hash matches the body");
            let no: usize = r
                .target
                .split("partNumber=")
                .nth(1)
                .unwrap()
                .split('&')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            seen.insert(no, r.body.clone());
        }
        let joined: Vec<u8> = (1..=3).flat_map(|n| seen[&n].clone()).collect();
        assert_eq!(joined, data);

        let complete = reqs
            .iter()
            .find(|r| r.method == "POST" && r.target.contains("uploadId=up-1"))
            .unwrap();
        let xml = String::from_utf8(complete.body.clone()).unwrap();
        for n in 1..=3 {
            assert!(xml.contains(&format!(
                "<PartNumber>{n}</PartNumber><ETag>\"etag-{n}\"</ETag>"
            )));
        }
        assert!(!reqs.iter().any(|r| r.method == "DELETE"));

        let totals = totals.lock().unwrap();
        assert_eq!(totals.first().unwrap().sent, 0);
        assert_eq!(totals.last().unwrap().sent, data.len() as u64);
        assert!(totals.len() > 10, "reported during parts: {}", totals.len());
    }

    #[test]
    fn test_s3_failure_aborts() {
        let mock = s3_mock(Some(1));
        let mut up = s3_info(&mock);
        up.max_attempts = 2;
        let data = vec![7u8; 6 << 20];
        let err = up
            .do_upload(&mut Cursor::new(&data), "application/octet-stream", None)
            .unwrap_err();
        assert_eq!(err.status_code(), Some(503));
        let reqs = mock.requests();
        let part1 = reqs
            .iter()
            .filter(|r| r.target.contains("partNumber=1&"))
            .count();
        assert_eq!(part1, 2, "retried once, then gave up");
        let abort = reqs
            .iter()
            .find(|r| r.method == "DELETE")
            .expect("abort sent");
        assert!(abort.target.ends_with("?uploadId=up-1"));
        assert!(!reqs.iter().any(|r| r.target.contains(":handleComplete")));
    }

    #[test]
    fn test_s3_cancel_aborts() {
        let mock = s3_mock(None);
        let mut up = s3_info(&mock);
        let token = CancelToken::new();
        up.set_cancel_token(token.clone());
        let t2 = token.clone();
        // Cancel as soon as the first part bytes go out.
        up.set_on_progress(move |p| {
            if p.sent > 0 {
                t2.cancel();
            }
        });
        let data = vec![1u8; 11 << 20];
        let err = up
            .do_upload(&mut Cursor::new(&data), "application/octet-stream", None)
            .unwrap_err();
        assert!(err.is_cancelled(), "{err:?}");
        let reqs = mock.requests();
        assert!(reqs.iter().any(|r| r.method == "DELETE"), "abort sent");
        assert!(!reqs
            .iter()
            .any(|r| r.method == "POST" && r.target.ends_with("?uploadId=up-1")));
    }

    #[test]
    fn test_parallel_parts_bound() {
        // Parts are handed out over a rendezvous channel: with N workers the
        // number of parts in flight never exceeds N.
        let in_flight = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let mut up = info(serde_json::json!({"Blocksize": 4}));
        up.parallel_uploads = 2;
        let ctl = Control::new(None);
        let n = up
            .run_parts(
                &mut Cursor::new(vec![0u8; 40]),
                4,
                false,
                false,
                &ctl,
                &|_part| {
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(n, 10);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }
}

// The previous tests for the S3 XML scanner follow.
#[cfg(test)]
mod xml_tests {
    use super::*;

    #[test]
    fn test_parse_aws_initiate_response() {
        let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<InitiateMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
   <Bucket>example-bucket</Bucket>
   <Key>example-object</Key>
   <UploadId>VXBsb2FkIElEIGZvciA2aWWpbmcncyBteS1tb3ZpZS5tMnRzIHVwbG9hZA</UploadId>
</InitiateMultipartUploadResult>"#;
        assert_eq!(
            find_upload_id(body).as_deref(),
            Some("VXBsb2FkIElEIGZvciA2aWWpbmcncyBteS1tb3ZpZS5tMnRzIHVwbG9hZA")
        );
    }

    #[test]
    fn test_find_upload_id_edge_cases() {
        // Entities, CDATA, comments, prefixes and quoted '>' in attributes.
        assert_eq!(
            find_upload_id(
                "<?xml version=\"1.0\"?><!-- <UploadId>no</UploadId> -->\
                 <s3:R a=\"x>y\"><s3:UploadId>a&amp;b&#x41;<![CDATA[<c>]]></s3:UploadId></s3:R>"
            )
            .as_deref(),
            Some("a&bA<c>")
        );
        // A nested UploadId (not a direct child of the root) is ignored.
        assert_eq!(
            find_upload_id("<R><X><UploadId>no</UploadId></X><UploadId>yes</UploadId></R>")
                .as_deref(),
            Some("yes")
        );
        // Stops at the first match; trailing garbage is never read.
        assert_eq!(
            find_upload_id("<R><UploadId>id</UploadId><<<&bogus;").as_deref(),
            Some("id")
        );
        // Self-closing siblings don't change depth.
        assert_eq!(
            find_upload_id("<R><Bucket/><UploadId>id</UploadId></R>").as_deref(),
            Some("id")
        );
        assert_eq!(find_upload_id("<R><UploadId/></R>"), None);
        assert_eq!(find_upload_id("<R><UploadId></UploadId></R>"), None);
        assert_eq!(find_upload_id("<R><UploadId>a<b/></UploadId></R>"), None);
        assert_eq!(find_upload_id("<R><UploadId>a&nope;</UploadId></R>"), None);
        assert_eq!(find_upload_id("<R><UploadId>truncated"), None);
        assert_eq!(find_upload_id("<UploadId>root</UploadId>"), None);
        assert_eq!(find_upload_id(""), None);
    }
}
