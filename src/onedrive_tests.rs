//! ローカルHTTPサーバーでGraph要求の範囲・ヘッダー・応答判定を確認する。
use super::*;
use std::io::Write;
use std::net::TcpListener;

struct Reply {
    status: u16,
    body: Value,
}

fn mock(
    replies: Vec<Reply>,
    inspect: impl Fn(usize, &str, &[u8]) + Send + 'static,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let thread = std::thread::spawn(move || {
        for (i, reply) in replies.into_iter().enumerate() {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "要求が来ませんでした");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut data = Vec::new();
            let end = loop {
                let mut buffer = [0; 8192];
                let n = socket.read(&mut buffer).unwrap();
                assert_ne!(n, 0);
                data.extend_from_slice(&buffer[..n]);
                if let Some(end) = data.windows(4).position(|s| s == b"\r\n\r\n") {
                    break end + 4;
                }
            };
            let header = String::from_utf8(data[..end].to_vec())
                .unwrap()
                .to_lowercase();
            let len: usize = header
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap_or("0")
                .parse()
                .unwrap();
            while data.len() < end + len {
                let mut buffer = [0; 8192];
                let n = socket.read(&mut buffer).unwrap();
                assert_ne!(n, 0);
                data.extend_from_slice(&buffer[..n]);
            }
            inspect(i, &header, &data[end..end + len]);
            let body = reply.body.to_string();
            write!(socket, "HTTP/1.1 {} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nRetry-After: 0\r\nConnection: close\r\n\r\n{}", reply.status, body.len(), body).unwrap();
        }
    });
    (url, thread)
}

fn uploader<'a>(settings: &'a Settings, cancel: &'a AtomicBool, graph: String) -> Uploader<'a> {
    Uploader {
        http: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap(),
        settings,
        cancel,
        graph,
        token: "test-token".into(),
    }
}

fn fixture(name: &str, bytes: &[u8]) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("dev/temp/onedrive-tests")
        .join(std::process::id().to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn chunks_have_exact_ranges_and_no_bearer() {
    let size = CHUNK + 17;
    let (url, server) = mock(
        vec![
            Reply {
                status: 202,
                body: json!({"nextExpectedRanges": [format!("{CHUNK}-")]}),
            },
            Reply {
                status: 201,
                body: json!({"id":"file", "size":size}),
            },
        ],
        move |i, header, body| {
            assert!(!header.contains("authorization:"));
            let (start, end) = if i == 0 { (0, CHUNK) } else { (CHUNK, size) };
            assert!(header.contains(&format!(
                "content-range: bytes {}-{}/{}",
                start,
                end - 1,
                size
            )));
            assert_eq!(body.len(), end - start);
            assert!(body.iter().all(|b| *b == 71));
        },
    );
    let path = fixture("chunks.bin", &vec![71; size]);
    let settings = Settings::default();
    let cancel = AtomicBool::new(false);
    uploader(&settings, &cancel, String::new())
        .chunks(&url, &mut File::open(path).unwrap(), size as u64)
        .unwrap();
    server.join().unwrap();
}

#[test]
fn incomplete_final_response_is_failure() {
    let (url, server) = mock(
        vec![Reply {
            status: 202,
            body: json!({"nextExpectedRanges":["1-"]}),
        }],
        |_, _, _| {},
    );
    let path = fixture("incomplete.bin", b"x");
    let settings = Settings::default();
    let cancel = AtomicBool::new(false);
    assert!(uploader(&settings, &cancel, String::new())
        .chunks(&url, &mut File::open(path).unwrap(), 1)
        .is_err());
    server.join().unwrap();
}

#[test]
fn zero_file_uses_content_and_bearer() {
    let (url, server) = mock(
        vec![Reply {
            status: 201,
            body: json!({"id":"file", "size":0}),
        }],
        |_, header, body| {
            assert!(header.starts_with("put /me/drive/items/parent:/empty.bin:/content "));
            assert!(header.contains("authorization: bearer test-token"));
            assert!(body.is_empty());
        },
    );
    let path = fixture("empty.bin", b"");
    let settings = Settings::default();
    let cancel = AtomicBool::new(false);
    uploader(&settings, &cancel, url)
        .file("parent", &path)
        .unwrap();
    server.join().unwrap();
}

#[test]
fn missing_folder_is_created_and_throttle_retried() {
    let (url, server) = mock(
        vec![
            Reply {
                status: 429,
                body: json!({}),
            },
            Reply {
                status: 404,
                body: json!({}),
            },
            Reply {
                status: 201,
                body: json!({"id":"folder-id", "folder":{}}),
            },
        ],
        |i, header, body| {
            assert!(header.contains("authorization: bearer test-token"));
            if i == 2 {
                assert!(header.starts_with("post /me/drive/items/parent/children "));
                let body: Value = serde_json::from_slice(body).unwrap();
                assert_eq!(body["name"], "資料 #1");
                assert_eq!(body["@microsoft.graph.conflictBehavior"], "fail");
            } else {
                assert!(header.contains("%e8%b3%87%e6%96%99%20%231"));
            }
        },
    );
    let settings = Settings::default();
    let cancel = AtomicBool::new(false);
    assert_eq!(
        uploader(&settings, &cancel, url)
            .folder("parent", "資料 #1")
            .unwrap(),
        "folder-id"
    );
    server.join().unwrap();
}

#[test]
fn failures_are_sanitized_and_cancellation_prevents_request() {
    let (url, server) = mock(
        vec![Reply {
            status: 507,
            body: json!({"error":"secret upload url"}),
        }],
        |_, _, _| {},
    );
    let settings = Settings::default();
    let cancel = AtomicBool::new(false);
    let error = uploader(&settings, &cancel, url)
        .folder("parent", "folder")
        .unwrap_err();
    assert!(error.contains("507"));
    assert!(!error.contains("secret"));
    server.join().unwrap();
    cancel.store(true, Ordering::Relaxed);
    assert!(uploader(&settings, &cancel, "http://127.0.0.1:1".into())
        .folder("p", "f")
        .unwrap_err()
        .contains("中断"));
}
