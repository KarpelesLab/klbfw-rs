use klbfw::{upload, Client};
use purecrypto::hash::sha256;
use std::collections::HashMap;
use std::io::Cursor;

/// Generate test data of specified size
fn generate_test_data(size: usize) -> Vec<u8> {
    let mut data = vec![0u8; size];
    oscall::rand::fill(&mut data).expect("system random generator");
    data
}

/// Calculate SHA256 hash of data
fn calculate_sha256(data: &[u8]) -> String {
    sha256(data).iter().map(|b| format!("{:02x}", b)).collect()
}

#[test]
#[ignore] // Run with: cargo test --test upload_tests -- --ignored
fn test_upload_standard() {
    let ctx = Client::new();

    // Generate 16MB of test data
    let data = generate_test_data(16 * 1024 * 1024);
    let expected_hash = calculate_sha256(&data);

    println!("Testing standard upload (16MB)...");
    println!("Expected hash: {}", expected_hash);

    let mut params = HashMap::new();
    params.insert("filename".to_string(), serde_json::json!("test.bin"));
    params.insert("put_only".to_string(), serde_json::json!(false));

    let reader = Cursor::new(data);

    let response = upload(
        &ctx,
        "Misc/Debug:testUpload",
        "POST",
        params,
        reader,
        "application/octet-stream",
        Some(Box::new(|bytes| {
            println!("Progress: {} bytes uploaded", bytes);
        })),
    )
    .expect("failed to do standard upload");

    // Verify we got a Blob__ field in the response
    let blob_value = response
        .get_string("Blob__")
        .expect("expected Blob__ field in response");

    assert!(!blob_value.is_empty(), "Blob__ field should not be empty");

    println!("Standard upload test passed!");
    println!("Response: {:?}", response.raw());
}

#[test]
#[ignore]
fn test_upload_put_only() {
    let ctx = Client::new();

    // Generate 2MB of test data
    let data = generate_test_data(2 * 1024 * 1024);
    let expected_hash = calculate_sha256(&data);

    println!("Testing PUT-only upload (2MB)...");
    println!("Expected hash: {}", expected_hash);

    let mut params = HashMap::new();
    params.insert(
        "filename".to_string(),
        serde_json::json!("test_put_only.bin"),
    );
    params.insert("put_only".to_string(), serde_json::json!(true));

    let reader = Cursor::new(data);

    let response = upload(
        &ctx,
        "Misc/Debug:testUpload",
        "POST",
        params,
        reader,
        "application/octet-stream",
        None,
    )
    .expect("failed to do PUT-only upload");

    // Verify we got a Blob__ field in the response
    let blob_value = response
        .get_string("Blob__")
        .expect("expected Blob__ field in response");

    assert!(!blob_value.is_empty(), "Blob__ field should not be empty");

    // Verify SHA256 matches
    if let Some(sha_value) = response.get_string("SHA256") {
        assert_eq!(
            sha_value, expected_hash,
            "SHA256 mismatch: expected {}, got {}",
            expected_hash, sha_value
        );
        println!("SHA256 verified: {}", sha_value);
    }

    println!("PUT-only upload test passed!");
}

#[test]
#[ignore]
fn test_upload_empty() {
    let ctx = Client::new();

    println!("Testing empty file upload...");

    let data = Vec::new();
    let expected_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    let mut params = HashMap::new();
    params.insert("filename".to_string(), serde_json::json!("empty.bin"));
    params.insert("put_only".to_string(), serde_json::json!(false));

    let reader = Cursor::new(data);

    let response = upload(
        &ctx,
        "Misc/Debug:testUpload",
        "POST",
        params,
        reader,
        "application/octet-stream",
        None,
    )
    .expect("failed to do empty standard upload");

    // Verify the SHA256 of an empty file
    if let Some(sha_value) = response.get_string("SHA256") {
        assert_eq!(
            sha_value, expected_hash,
            "Expected SHA256 of empty file to be {}, got {}",
            expected_hash, sha_value
        );
        println!("SHA256 verified: {}", sha_value);
    }

    println!("Empty upload test passed!");
}

#[test]
#[ignore]
fn test_upload_empty_put_only() {
    let ctx = Client::new();

    println!("Testing empty file upload (PUT-only)...");

    let data = Vec::new();
    let expected_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    let mut params = HashMap::new();
    params.insert(
        "filename".to_string(),
        serde_json::json!("empty_put_only.bin"),
    );
    params.insert("put_only".to_string(), serde_json::json!(true));

    let reader = Cursor::new(data);

    let response = upload(
        &ctx,
        "Misc/Debug:testUpload",
        "POST",
        params,
        reader,
        "application/octet-stream",
        None,
    )
    .expect("failed to do empty PUT-only upload");

    // Verify the SHA256 of an empty file
    if let Some(sha_value) = response.get_string("SHA256") {
        assert_eq!(
            sha_value, expected_hash,
            "Expected SHA256 of empty file to be {}, got {}",
            expected_hash, sha_value
        );
        println!("SHA256 verified: {}", sha_value);
    }

    println!("Empty PUT-only upload test passed!");
}

#[test]
#[ignore]
fn test_upload_65k() {
    let ctx = Client::new();

    // Generate exactly 65536 bytes of random data
    let data = generate_test_data(65536);
    let expected_hash = calculate_sha256(&data);

    println!("Testing 65K upload...");
    println!("Expected hash: {}", expected_hash);

    let mut params = HashMap::new();
    params.insert("filename".to_string(), serde_json::json!("test_65k.bin"));

    let reader = Cursor::new(data);

    let response = upload(
        &ctx,
        "Misc/Debug:testUpload",
        "POST",
        params,
        reader,
        "application/octet-stream",
        None,
    )
    .expect("failed to do 65K upload");

    // Verify the SHA256 from the response
    if let Some(sha_value) = response.get_string("SHA256") {
        assert_eq!(
            sha_value, expected_hash,
            "Expected SHA256 {}, got {}",
            expected_hash, sha_value
        );
        println!("SHA256 verified: {}", sha_value);
    }

    // Verify we got a Blob__ field in the response
    let blob_value = response
        .get_string("Blob__")
        .expect("expected Blob__ field in response");

    assert!(!blob_value.is_empty(), "Blob__ field should not be empty");

    println!("65K upload test passed!");
}

#[test]
#[ignore]
fn test_upload_with_progress() {
    let ctx = Client::new();

    // Generate 5MB of test data
    let data = generate_test_data(5 * 1024 * 1024);

    println!("Testing upload with progress tracking (5MB)...");

    let mut params = HashMap::new();
    params.insert(
        "filename".to_string(),
        serde_json::json!("test_progress.bin"),
    );

    let reader = Cursor::new(data);

    use std::sync::{Arc, Mutex};
    let total_uploaded = Arc::new(Mutex::new(0i64));
    let total_clone = Arc::clone(&total_uploaded);

    let response = upload(
        &ctx,
        "Misc/Debug:testUpload",
        "POST",
        params,
        reader,
        "application/octet-stream",
        Some(Box::new(move |bytes| {
            let mut total = total_clone.lock().unwrap();
            *total += bytes;
            println!("Progress callback: +{} bytes (total: {})", bytes, *total);
        })),
    )
    .expect("failed to do upload with progress");

    let final_total = *total_uploaded.lock().unwrap();
    println!("Total uploaded: {} bytes", final_total);
    assert!(final_total > 0, "Progress callback should have been called");

    // Verify we got a Blob__ field
    let blob_value = response
        .get_string("Blob__")
        .expect("expected Blob__ field in response");

    assert!(!blob_value.is_empty(), "Blob__ field should not be empty");

    println!("Upload with progress test passed!");
}

#[test]
#[ignore]
fn test_upload_aws_multipart() {
    let ctx = Client::new();

    // 70MB forces the AWS S3 multipart path (file_size > 64MB in do_upload),
    // which the smaller tests never reach. This exercises the SigV4 signing
    // string, per-part PUTs, finalize, and the handleComplete step.
    let data = generate_test_data(70 * 1024 * 1024);
    let expected_hash = calculate_sha256(&data);

    println!("Testing AWS multipart upload (70MB)...");
    println!("Expected hash: {}", expected_hash);

    let mut params = HashMap::new();
    params.insert("filename".to_string(), serde_json::json!("test_aws.bin"));

    let reader = Cursor::new(data);

    use std::sync::{Arc, Mutex};
    let total_uploaded = Arc::new(Mutex::new(0i64));
    let total_clone = Arc::clone(&total_uploaded);

    let response = upload(
        &ctx,
        "Misc/Debug:testUpload",
        "POST",
        params,
        reader,
        "application/octet-stream",
        Some(Box::new(move |bytes| {
            *total_clone.lock().unwrap() += bytes;
        })),
    )
    .expect("failed to do AWS multipart upload");

    // All bytes should have been reported through the progress callback.
    assert_eq!(
        *total_uploaded.lock().unwrap(),
        70 * 1024 * 1024,
        "progress total should equal the file size"
    );

    // Verify the SHA256 computed server-side matches.
    if let Some(sha_value) = response.get_string("SHA256") {
        assert_eq!(
            sha_value, expected_hash,
            "SHA256 mismatch: expected {}, got {}",
            expected_hash, sha_value
        );
        println!("SHA256 verified: {}", sha_value);
    }

    let blob_value = response
        .get_string("Blob__")
        .expect("expected Blob__ field in response");

    assert!(!blob_value.is_empty(), "Blob__ field should not be empty");

    println!("AWS multipart upload test passed!");
}

// ---------------------------------------------------------------------------
// Offline tests: an in-process HTTP mock of the platform API on 127.0.0.1.
// ---------------------------------------------------------------------------

mod mock {
    use klbfw::client::Config;
    use klbfw::Client;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Duration;

    #[derive(Debug, Clone)]
    pub struct Req {
        pub method: String,
        pub target: String,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    impl Req {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    pub type Reply = (u16, Vec<u8>);
    type Handler = dyn Fn(&Req) -> Reply + Send + Sync;

    /// A tiny HTTP/1.1 server, stopped and joined on drop. A request whose
    /// target starts with `/stall` gets its head read and is then left
    /// hanging (its body never read) until the server stops.
    pub struct Mock {
        pub port: u16,
        log: Arc<Mutex<Vec<Req>>>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Mock {
        pub fn start(handler: impl Fn(&Req) -> Reply + Send + Sync + 'static) -> Mock {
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
                            let (h, l, s) = (handler.clone(), log2.clone(), stop2.clone());
                            conns.push(std::thread::spawn(move || serve(sock, &*h, &l, &s)));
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

        pub fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{}", self.port, path)
        }

        pub fn client(&self) -> Client {
            Client::with_config(Config::new(
                "http".into(),
                format!("127.0.0.1:{}", self.port),
            ))
        }

        pub fn requests(&self) -> Vec<Req> {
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

    fn serve(sock: TcpStream, handler: &Handler, log: &Mutex<Vec<Req>>, stop: &AtomicBool) {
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
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            let (k, v) = l.split_once(':').unwrap();
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        if target.starts_with("/stall") {
            log.lock().unwrap().push(Req {
                method,
                target,
                headers,
                body: Vec::new(),
            });
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
            return;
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
        let (status, body) = handler(&req);
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let mut sock = sock;
        let _ = sock.write_all(head.as_bytes());
        let _ = sock.write_all(&body);
    }

    pub fn api(data: serde_json::Value) -> Reply {
        let body = serde_json::json!({"result": "success", "data": data});
        (200, serde_json::to_vec(&body).unwrap())
    }
}

use klbfw::upload::{upload_with, CancelToken, UploadInfo, UploadMethod, UploadOptions};
use mock::{api, Mock};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A platform mock whose upload endpoint answers with `answer` (the `PUT` URL
/// filled in with `put_path`), and that completes with `Blob__`.
fn platform(put_path: &'static str, answer: serde_json::Value, fail_first: bool) -> Mock {
    let port = Arc::new(Mutex::new(0u16));
    let port2 = port.clone();
    let tries = Arc::new(AtomicU32::new(0));
    let mock = Mock::start(move |req| {
        let t = req.target.as_str();
        if t.contains("Misc/Debug:testUpload") {
            let mut a = answer.clone();
            a["PUT"] = format!("http://127.0.0.1:{}{}", port2.lock().unwrap(), put_path).into();
            a["Complete"] = "Misc/Debug:complete".into();
            return api(a);
        }
        if t.contains("Misc/Debug:complete") {
            return api(serde_json::json!({"Blob__": "blob-1"}));
        }
        if req.method == "PUT" && t.starts_with(put_path) {
            if fail_first && tries.fetch_add(1, Ordering::SeqCst) == 0 {
                return (502, b"bad gateway".to_vec());
            }
            return (200, Vec::new());
        }
        (404, Vec::new())
    });
    *port.lock().unwrap() = mock.port;
    mock
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn offline_parts_with_string_blocksize_in_parallel() {
    let mock = platform("/put", serde_json::json!({"Blocksize": "1048576"}), false);
    let data = pattern(5 * 1024 * 1024 + 123);
    let totals = Arc::new(Mutex::new(Vec::new()));
    let t2 = totals.clone();
    let resp = upload_with(
        &mock.client(),
        "Misc/Debug:testUpload",
        "POST",
        HashMap::new(),
        Cursor::new(data.clone()),
        "application/octet-stream",
        UploadOptions::new()
            .parallel_uploads(3)
            .on_progress(move |p| t2.lock().unwrap().push(p)),
    )
    .unwrap();
    assert_eq!(resp.get_string("Blob__").unwrap(), "blob-1");

    let reqs = mock.requests();
    // The initial call carries the size.
    let init: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(init["size"], data.len());

    // Reassemble from Content-Range.
    let mut out = vec![0u8; data.len()];
    let puts: Vec<_> = reqs.iter().filter(|r| r.method == "PUT").collect();
    assert_eq!(puts.len(), 6);
    for r in &puts {
        let range = r.header("Content-Range").unwrap();
        let span = range
            .strip_prefix("bytes ")
            .unwrap()
            .strip_suffix("/*")
            .unwrap();
        let (a, b) = span.split_once('-').unwrap();
        let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
        assert_eq!(b - a + 1, r.body.len());
        out[a..=b].copy_from_slice(&r.body);
    }
    assert_eq!(out, data);
    assert!(reqs.last().unwrap().target.contains("Misc/Debug:complete"));

    let totals = totals.lock().unwrap();
    assert_eq!(totals[0].sent, 0);
    assert_eq!(totals[0].total, Some(data.len() as u64));
    assert!(totals.windows(2).all(|w| w[0].sent <= w[1].sent));
    assert_eq!(totals.last().unwrap().sent, data.len() as u64);
    assert_eq!(totals.last().unwrap().fraction(), Some(1.0));
    assert!(totals.len() > puts.len() * 2, "reported during parts");
}

#[test]
fn offline_single_put_is_streamed_and_retried() {
    let mock = platform("/put", serde_json::json!({}), true);
    let data = pattern(3 * 1024 * 1024);
    let sum = Arc::new(AtomicI64::new(0));
    let sum2 = sum.clone();
    let mut up = UploadInfo::prepare(
        serde_json::from_value(serde_json::json!({
            "PUT": mock.url("/put"),
            "Complete": "Misc/Debug:complete",
        }))
        .unwrap(),
        mock.client(),
    )
    .unwrap();
    assert_eq!(up.method(), UploadMethod::SinglePut);
    up.set_progress(Box::new(move |d| {
        sum2.fetch_add(d, Ordering::SeqCst);
    }));
    up.apply_options(UploadOptions::new().retry_backoff(Duration::from_millis(10)));
    let resp = up
        .do_upload(
            &mut Cursor::new(data.clone()),
            "application/octet-stream",
            Some(data.len() as i64),
        )
        .unwrap();
    assert_eq!(resp.get_string("Blob__").unwrap(), "blob-1");

    let puts: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| r.method == "PUT")
        .collect();
    assert_eq!(puts.len(), 2, "the 502 was retried");
    for r in &puts {
        assert_eq!(r.header("Content-Length"), Some("3145728"));
        assert_eq!(r.header("Content-Type"), Some("application/octet-stream"));
        assert_eq!(r.body, data);
    }
    // Deltas: the failed attempt's bytes were taken back.
    assert_eq!(sum.load(Ordering::SeqCst), data.len() as i64);
}

#[test]
fn offline_cancel_stops_a_stalled_put() {
    let mock = platform("/stall", serde_json::json!({}), false);
    let token = CancelToken::new();
    let t2 = token.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        t2.cancel();
        Instant::now()
    });
    // Large enough to fill the socket buffers of a peer that never reads.
    let data = vec![0u8; 64 * 1024 * 1024];
    let err = upload_with(
        &mock.client(),
        "Misc/Debug:testUpload",
        "POST",
        HashMap::new(),
        Cursor::new(data),
        "application/octet-stream",
        UploadOptions::new().cancel_token(token),
    )
    .unwrap_err();
    let cancelled_at = canceller.join().unwrap();
    assert!(err.is_cancelled(), "{err:?}");
    assert!(matches!(err, klbfw::RestError::Cancelled));
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(2),
        "returned {:?} after cancel",
        cancelled_at.elapsed()
    );
    let reqs = mock.requests();
    assert!(reqs.iter().any(|r| r.target.starts_with("/stall")));
    assert!(!reqs
        .iter()
        .any(|r| r.target.contains("Misc/Debug:complete")));
}

#[test]
fn offline_cancelled_before_start_sends_nothing() {
    let mock = platform("/put", serde_json::json!({}), false);
    let token = CancelToken::new();
    token.cancel();
    let err = upload_with(
        &mock.client(),
        "Misc/Debug:testUpload",
        "POST",
        HashMap::new(),
        Cursor::new(vec![1u8; 10]),
        "text/plain",
        UploadOptions::new().cancel_token(token),
    )
    .unwrap_err();
    assert!(err.is_cancelled());
    assert!(mock.requests().is_empty());
}

#[test]
fn offline_part_rejection_is_not_retried() {
    let mock = Mock::start(|req| {
        if req.method == "PUT" {
            (403, b"denied".to_vec())
        } else {
            (404, Vec::new())
        }
    });
    let mut up = UploadInfo::prepare(
        serde_json::from_value(serde_json::json!({
            "PUT": mock.url("/put"),
            "Complete": "Misc/Debug:complete",
            "Blocksize": 4,
        }))
        .unwrap(),
        mock.client(),
    )
    .unwrap();
    assert_eq!(up.method(), UploadMethod::Parts { blocksize: 4 });
    up.parallel_uploads = 1;
    let err = up
        .do_upload(&mut Cursor::new(b"0123456789".to_vec()), "text/plain", None)
        .unwrap_err();
    assert_eq!(err.status_code(), Some(403));
    let puts = mock.requests().iter().filter(|r| r.method == "PUT").count();
    assert_eq!(puts, 1, "a 403 stops the upload at once");
}
