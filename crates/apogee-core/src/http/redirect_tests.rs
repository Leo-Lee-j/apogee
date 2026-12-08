use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn sensitive_headers_follow_same_origin_but_never_cross_origin() {
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let destination_address = destination.local_addr().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let destination_requests = Arc::new(Mutex::new(Vec::new()));
    let destination_seen = destination_requests.clone();
    let destination_worker = tokio::spawn(async move {
        loop {
            let (mut socket, _) = destination.accept().await.unwrap();
            let request = read_headers(&mut socket).await;
            destination_seen.lock().unwrap().push(request);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        }
    });
    let source_requests = Arc::new(Mutex::new(Vec::new()));
    let source_seen = source_requests.clone();
    let source_worker = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_headers(&mut socket).await;
            let path = request.split_whitespace().nth(1).unwrap();
            let location = if path == "/start" {
                "/cross".to_string()
            } else {
                format!("http://{destination_address}/end")
            };
            source_seen.lock().unwrap().push(request);
            socket.write_all(format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        }
    });
    let root = std::env::temp_dir().join(format!("apogee-redirect-{}", Uuid::new_v4()));
    let spool = Spool::new(&root).unwrap();
    let session = HttpSession::default();
    // Exercise both global and session pools, alternating guarded and ordinary
    // requests to catch accidental reuse of a client with the wrong policy.
    for session in [None, Some(&session)] {
        for case in 0..7 {
            let mut spec: RequestSpec = serde_json::from_value(serde_json::json!({
                "method": "GET", "url": format!("http://{address}/start"),
                "settings": {"proxyUrl": "direct://", "timeoutMs": 5000, "followRedirects": true}
            }))
            .unwrap();
            let mut header = KeyValue {
                key: "X-Custom".into(),
                value: "fixture-credential".into(),
                enabled: true,
                description: None,
                kind: ValueKind::Text,
            };
            match case {
                0 | 2 => {
                    spec.auth = AuthConfig::ApiKey {
                        key: header.key.clone(),
                        value: "fixture-auth-key".into(),
                        location: ApiKeyIn::Header,
                    };
                    if case == 2 {
                        spec.headers.push(header);
                    }
                }
                1 => {}
                3 => {
                    header.kind = ValueKind::Secret;
                    spec.headers.push(header);
                }
                4 => {
                    header.key = "X-Api-Key".into();
                    spec.headers.push(header);
                }
                5 => {
                    header.kind = ValueKind::Secret;
                    header.enabled = false;
                    spec.headers.push(header);
                }
                6 => spec.headers.push(header),
                _ => unreachable!(),
            }
            let guarded = matches!(case, 0 | 2 | 3 | 4);
            let before = destination_requests.lock().unwrap().len();
            let (_sender, cancel) = tokio::sync::oneshot::channel();
            let outcome =
                execute_with_session(Uuid::new_v4(), &spec, None, &spool, cancel, |_| {}, session)
                    .await;
            let Outcome::Done(meta) = outcome else {
                panic!("unexpected outcome: {outcome:?}");
            };
            assert_eq!(meta.status, if guarded { 302 } else { 200 }, "case {case}");
            assert_eq!(
                destination_requests.lock().unwrap().len() - before,
                usize::from(!guarded)
            );
            let source = source_requests.lock().unwrap();
            assert!(source[source.len() - 2].starts_with("GET /start "));
            assert!(source.last().unwrap().starts_with("GET /cross "));
            if guarded {
                let expected = if case == 0 {
                    "fixture-auth-key"
                } else {
                    "fixture-credential"
                };
                assert!(source.last().unwrap().contains(expected));
            }
        }
    }
    source_worker.abort();
    destination_worker.abort();
    drop(spool);
    std::fs::remove_dir_all(root).unwrap();
}

async fn read_headers(socket: &mut tokio::net::TcpStream) -> String {
    let mut bytes = Vec::new();
    while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
        let mut buffer = [0; 2048];
        let count = socket.read(&mut buffer).await.unwrap();
        assert!(count > 0);
        bytes.extend_from_slice(&buffer[..count]);
    }
    String::from_utf8(bytes).unwrap()
}
