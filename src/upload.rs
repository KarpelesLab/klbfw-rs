use crate::error::{RestError, Result};
use crate::response::Response;
use crate::rest::Client;
use purecrypto::hash::sha256;
use rsurl::TempBlob;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Overall request timeout for uploads (1 hour).
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(3600);
/// Connection establishment timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Lowercase-hex encode a byte slice.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// Spool up to `max` bytes from `reader` into anonymous temporary storage
/// (short only at EOF).
///
/// The part lives in memory up to `memory_threshold` bytes and spills to an
/// **un-named** OS temp file beyond that ([`rsurl::TempBlob`]: `O_TMPFILE` on
/// Linux, create-then-unlink elsewhere, delete-on-close on Windows), so a
/// crashing process leaves nothing behind in the temp directory.
fn read_part<R: Read>(reader: &mut R, max: i64, memory_threshold: u64) -> Result<TempBlob> {
    let mut part = TempBlob::with_threshold(memory_threshold);
    io::copy(&mut reader.take(max.max(0) as u64), &mut part)?;
    Ok(part)
}

/// Progress callback function type for upload progress tracking
pub type UploadProgressFn = Box<dyn Fn(i64) + Send + Sync>;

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
    /// Number of parallel uploads (defaults to 3)
    pub parallel_uploads: usize,
    /// Multipart parts up to this many bytes are held in memory; larger ones
    /// are spooled to an un-named temporary file (no directory entry, so
    /// nothing is left behind if the process dies). Defaults to 1 MiB
    /// ([`rsurl::tmpfile::DEFAULT_SPILL_THRESHOLD`]); set to `u64::MAX` to
    /// never touch the disk.
    pub part_memory_threshold: u64,
    /// Progress callback
    progress: Option<Arc<UploadProgressFn>>,

    // PUT upload specific
    blocksize: Option<i64>,

    // AWS upload specific
    aws_id: Option<String>,
    aws_key: Option<String>,
    aws_region: Option<String>,
    aws_name: Option<String>,
    aws_host: Option<String>,
    aws_upload_id: Option<String>,
    aws_tags: Arc<Mutex<Vec<String>>>,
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

/// Numeral wait group for managing parallel operations with a maximum count
struct NumeralWaitGroup {
    count: Arc<(Mutex<i32>, Condvar)>,
}

impl NumeralWaitGroup {
    fn new() -> Self {
        NumeralWaitGroup {
            count: Arc::new((Mutex::new(0), Condvar::new())),
        }
    }

    fn add(&self, delta: i32) {
        let (lock, cvar) = &*self.count;
        let mut count = lock.lock().unwrap();
        *count += delta;
        if delta < 0 {
            cvar.notify_all();
        }
    }

    fn done(&self) {
        self.add(-1);
    }

    fn wait(&self, min: i32) {
        let (lock, cvar) = &*self.count;
        let mut count = lock.lock().unwrap();
        while *count > min {
            count = cvar.wait(count).unwrap();
        }
    }
}

/// Upload a file to a REST API endpoint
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
    mut params: HashMap<String, Value>,
    mut reader: R,
    mime_type: &str,
    progress: Option<UploadProgressFn>,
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

    // Make initial API request to get upload info
    let response = ctx.do_request(path, method, params)?;
    let upload_info: HashMap<String, Value> = response.apply()?;

    // Prepare upload
    let mut uploader = UploadInfo::prepare(upload_info, ctx.clone())?;
    if let Some(progress_fn) = progress {
        uploader.set_progress(progress_fn);
    }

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
            progress: None,
            blocksize: None,
            aws_id: None,
            aws_key: None,
            aws_region: None,
            aws_name: None,
            aws_host: None,
            aws_upload_id: None,
            aws_tags: Arc::new(Mutex::new(Vec::new())),
        };

        // Check for blocksize (new multipart method)
        if let Some(bs) = req.get("Blocksize").and_then(|v| v.as_f64()) {
            uploader.blocksize = Some(bs as i64);
            return Ok(uploader);
        }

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

    /// Set progress callback
    pub fn set_progress(&mut self, progress: UploadProgressFn) {
        self.progress = Some(Arc::new(progress));
    }

    /// Report progress
    fn report_progress(&self, bytes: i64) {
        if let Some(ref progress) = self.progress {
            progress(bytes);
        }
    }

    /// Perform the upload
    pub fn do_upload<R: Read + Seek>(
        &mut self,
        reader: &mut R,
        mime_type: &str,
        file_size: Option<i64>,
    ) -> Result<Response> {
        // Report start
        self.report_progress(0);

        // Choose upload method
        if let Some(blocksize) = self.blocksize {
            self.part_upload(reader, mime_type, blocksize)
        } else if self.aws_id.is_some() {
            if file_size.is_none() || file_size.unwrap() > 64 * 1024 * 1024 {
                self.aws_upload(reader, mime_type, file_size)
            } else {
                self.put_upload(reader, mime_type, file_size)
            }
        } else {
            self.put_upload(reader, mime_type, file_size)
        }
    }

    /// Simple PUT upload for small files
    fn put_upload<R: Read>(
        &self,
        reader: &mut R,
        mime_type: &str,
        file_size: Option<i64>,
    ) -> Result<Response> {
        let size = file_size
            .ok_or_else(|| RestError::Other("File size required for PUT upload".to_string()))?;

        if size > 5 * 1024 * 1024 * 1024 {
            return Err(RestError::Other(
                "File too large for PUT upload (>5GB)".to_string(),
            ));
        }

        // Read entire file into memory
        let mut buffer = Vec::with_capacity(size as usize);
        reader.read_to_end(&mut buffer)?;

        // Perform PUT request
        let response = rsurl::Request::new("PUT", &self.put)?
            .header("Content-Type", mime_type)
            .max_time(UPLOAD_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .body(buffer)
            .send()?;

        if !(200..300).contains(&response.status) {
            return Err(RestError::http(
                response.status,
                format!("PUT upload failed with status {}", response.status),
                None,
            ));
        }

        // Report progress
        self.report_progress(size);

        // Complete upload
        self.complete()
    }

    /// Multipart upload using blocksize
    fn part_upload<R: Read>(
        &mut self,
        reader: &mut R,
        mime_type: &str,
        blocksize: i64,
    ) -> Result<Response> {
        let nwg = NumeralWaitGroup::new();
        let mut part_no = 0;

        loop {
            nwg.wait((self.parallel_uploads - 1) as i32);
            part_no += 1;

            // Read up to blocksize bytes for this part
            let part = read_part(reader, blocksize, self.part_memory_threshold)?;
            let copied = part.len() as i64;

            if copied == 0 {
                break;
            }

            // Upload this part
            let nwg_clone = NumeralWaitGroup {
                count: Arc::clone(&nwg.count),
            };
            nwg.add(1);

            self.upload_part(part, mime_type, part_no, blocksize, nwg_clone)?;

            if copied < blocksize {
                break; // EOF
            }
        }

        nwg.wait(0);
        self.complete()
    }

    /// Upload a single part
    fn upload_part(
        &self,
        part: TempBlob,
        mime_type: &str,
        part_no: i32,
        blocksize: i64,
        nwg: NumeralWaitGroup,
    ) -> Result<()> {
        let size = part.len() as i64;
        let start = (part_no - 1) as i64 * blocksize;
        let end = start + size - 1;

        let response = rsurl::Request::new("PUT", &self.put)?
            .header("Content-Type", mime_type)
            .header("Content-Range", &format!("bytes {}-{}/*", start, end))
            .max_time(UPLOAD_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .body(part.to_vec()?)
            .send()?;

        if !(200..300).contains(&response.status) {
            nwg.done();
            return Err(RestError::http(
                response.status,
                format!("Part upload failed with status {}", response.status),
                None,
            ));
        }

        self.report_progress(size);
        nwg.done();
        Ok(())
    }

    /// AWS S3 multipart upload for large files
    fn aws_upload<R: Read>(
        &mut self,
        reader: &mut R,
        mime_type: &str,
        file_size: Option<i64>,
    ) -> Result<Response> {
        // Choose the part size in bytes: aim for ~10000 parts with a 5 MiB floor
        // (S3's multipart minimum). When the size is unknown (streaming), fall
        // back to 526 MiB, which stays under 10000 parts up to ~5 TB. This
        // matches the reference JS client; the previous MB-rounded formula could
        // overshoot S3's 10000-part limit for some sizes. The auto value is then
        // capped by the caller-configurable `max_part_size` (kept at or above the
        // 5 MiB floor so the clamp range stays valid).
        let cap = self
            .max_part_size
            .saturating_mul(1024 * 1024)
            .max(5 * 1024 * 1024);
        let block_size: i64 = match file_size {
            Some(size) => {
                if size > 5 * 1024 * 1024 * 1024 * 1024 {
                    return Err(RestError::Other(
                        "File exceeds AWS S3 5TB limit".to_string(),
                    ));
                }
                // ceil(size / 10000); size is non-negative here.
                ((size + 9999) / 10000).clamp(5 * 1024 * 1024, cap)
            }
            None => 551550976.min(cap),
        };

        // Initialize AWS multipart upload
        self.aws_init(mime_type)?;

        let nwg = NumeralWaitGroup::new();
        let mut part_no = 0;

        loop {
            nwg.wait((self.parallel_uploads - 1) as i32);
            part_no += 1;

            // Read up to max_bytes for this part
            let max_bytes = block_size;
            let part = read_part(reader, max_bytes, self.part_memory_threshold)?;
            let copied = part.len() as i64;

            if copied == 0 && part_no != 1 {
                break;
            }

            // Upload this part to AWS
            let nwg_clone = NumeralWaitGroup {
                count: Arc::clone(&nwg.count),
            };
            nwg.add(1);

            self.aws_upload_part(part, part_no, nwg_clone)?;

            if copied < max_bytes {
                break; // EOF
            }
        }

        nwg.wait(0);

        // Finalize AWS upload
        self.aws_finalize()?;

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

    /// Upload a single part to AWS S3
    fn aws_upload_part(&self, part: TempBlob, part_no: i32, nwg: NumeralWaitGroup) -> Result<()> {
        let size = part.len() as i64;

        let upload_id = self
            .aws_upload_id
            .as_ref()
            .ok_or_else(|| RestError::Other("AWS upload not initialized".to_string()))?;

        let query = format!("partNumber={}&uploadId={}", part_no, upload_id);
        let response = self.aws_request("PUT", &query, part.to_vec()?, None)?;

        // Get ETag from response
        let etag = response
            .header("ETag")
            .ok_or_else(|| RestError::Other("Missing ETag in AWS response".to_string()))?
            .to_string();

        // Store ETag
        self.set_tag(part_no, etag);

        self.report_progress(size);
        nwg.done();
        Ok(())
    }

    /// Store ETag for a part
    fn set_tag(&self, part_no: i32, tag: String) {
        let mut tags = self.aws_tags.lock().unwrap();
        let pos = (part_no - 1) as usize;

        while tags.len() <= pos {
            tags.push(String::new());
        }
        tags[pos] = tag;
    }

    /// Initialize AWS multipart upload
    fn aws_init(&mut self, mime_type: &str) -> Result<()> {
        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), mime_type.to_string());
        headers.insert("X-Amz-Acl".to_string(), "private".to_string());

        let response = self.aws_request("POST", "uploads=", Vec::new(), Some(headers))?;

        let body = response.text()?;
        let upload_id = find_upload_id(&body).ok_or_else(|| {
            RestError::Other("Failed to parse AWS response: no UploadId found".to_string())
        })?;

        self.aws_upload_id = Some(upload_id);
        Ok(())
    }

    /// Finalize AWS multipart upload
    fn aws_finalize(&self) -> Result<()> {
        let tags = self.aws_tags.lock().unwrap();

        let mut xml = String::from("<CompleteMultipartUpload>");
        for (n, tag) in tags.iter().enumerate() {
            xml.push_str(&format!(
                "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                n + 1,
                tag
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");

        let upload_id = self
            .aws_upload_id
            .as_ref()
            .ok_or_else(|| RestError::Other("AWS upload not initialized".to_string()))?;

        let query = format!("uploadId={}", upload_id);
        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), "text/xml".to_string());

        let response = self.aws_request("POST", &query, xml.into_bytes(), Some(headers))?;

        // Read response to ensure completion
        let _ = response.text()?;
        Ok(())
    }

    /// Make an AWS S3 request with signature
    fn aws_request(
        &self,
        method: &str,
        query: &str,
        buffer: Vec<u8>,
        headers: Option<HashMap<String, String>>,
    ) -> Result<rsurl::Response> {
        let mut headers = headers.unwrap_or_default();

        // Calculate body hash (sha256 of the empty input is the well-known
        // e3b0c4... digest, so the empty case needs no special handling).
        let body_hash = hex(&sha256(&buffer));

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| RestError::Other(format!("system clock before unix epoch: {}", e)))?;
        let timestamp = chrono::DateTime::from_timestamp(now.as_secs() as i64, 0)
            .ok_or_else(|| RestError::Other("invalid system timestamp".to_string()))?
            .format("%Y%m%dT%H%M%SZ")
            .to_string();
        let date = &timestamp[..8];

        headers.insert("X-Amz-Content-Sha256".to_string(), body_hash.clone());
        headers.insert("X-Amz-Date".to_string(), timestamp.clone());

        let aws_key = self.aws_key.as_ref().unwrap();
        let aws_name = self.aws_name.as_ref().unwrap();
        let aws_host = self.aws_host.as_ref().unwrap();
        let aws_region = self.aws_region.as_ref().unwrap();
        let aws_id = self.aws_id.as_ref().unwrap();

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
        let mut header_keys: Vec<&String> = headers.keys().collect();
        header_keys.sort();
        for key in header_keys {
            let lower = key.to_lowercase();
            if lower.starts_with("x-") {
                auth_parts.push(format!("{}:{}", lower, headers[key]));
                signed_headers.push(lower);
            }
        }

        auth_parts.push(String::new());
        auth_parts.push(signed_headers.join(";"));
        auth_parts.push(body_hash.clone());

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

        headers.insert("Authorization".to_string(), auth.authorization);

        // Build URL
        let url = format!("https://{}/{}/{}?{}", aws_host, aws_name, aws_key, query);

        // Make request
        let mut request = rsurl::Request::new(method, &url)?
            .max_time(UPLOAD_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT);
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

    #[test]
    fn test_read_part() {
        // Threshold 0 spills every part to an un-named file; u64::MAX never does.
        for threshold in [0, u64::MAX] {
            let mut reader = std::io::Cursor::new(b"0123456789".to_vec());
            let part = read_part(&mut reader, 4, threshold).unwrap();
            assert_eq!(part.is_in_memory(), threshold == u64::MAX);
            assert_eq!(part.to_vec().unwrap(), b"0123");
            assert_eq!(read_part(&mut reader, 4, threshold).unwrap().len(), 4);
            // Short read at EOF, then empty.
            let tail = read_part(&mut reader, 4, threshold).unwrap();
            assert_eq!(tail.to_vec().unwrap(), b"89");
            assert!(read_part(&mut reader, 4, threshold).unwrap().is_empty());
        }
    }

    #[test]
    fn test_numeral_wait_group() {
        let nwg = NumeralWaitGroup::new();
        nwg.add(5);
        nwg.done();
        nwg.done();
        nwg.wait(3);
        // Should not block since count is 3
    }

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
