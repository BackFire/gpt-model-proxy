use axum::{
    Router,
    body::Bytes,
    http::{HeaderMap, Uri},
};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    process::{Child, Command},
    time::Duration,
};
struct Running(Child, std::path::PathBuf);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}
async fn echo(h: HeaderMap, uri: Uri, b: Bytes) -> ([(&'static str, &'static str); 1], String) {
    let mut plain = vec![];
    if h.contains_key("content-encoding") {
        GzDecoder::new(&b[..]).read_to_end(&mut plain).unwrap();
    } else {
        plain.extend(&b)
    }
    ([("alt-svc","h3")],json!({"body":serde_json::from_slice::<Value>(&plain).unwrap_or_default(),"ua":h["user-agent"].to_str().unwrap(),"auth":h["authorization"].to_str().unwrap(),"uri":uri.to_string()}).to_string())
}
#[tokio::test]
async fn routing() {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", l.local_addr().unwrap());
    let app=Router::new().route("/v1/responses",axum::routing::post(||async{([("content-type","text/event-stream")],"data: {\"response\":{\"usage\":{\"input_tokens\":2,\"output_tokens\":1,\"total_tokens\":3}}}\n\n")})).fallback(echo);
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let dir = std::env::temp_dir().join(format!("proxy-test-{addr}"));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("config");
    let log = dir.join("log");
    std::fs::write(&path,json!({"listen_addr":addr.to_string(),"observation_log":log,"user_agent":"replacement","max_rewrite_bytes":1024,"routes":{"a":{"upstream_base_url":base,"upstream_model":"b","api_key_env":"TEST_ROUTE"}},"default_route":{"upstream_base_url":base,"override_api_key":false}}).to_string()).unwrap();
    let _guard = Running(
        Command::new(env!("CARGO_BIN_EXE_gpt-model-proxy"))
            .env_clear()
            .env("GMP_CONFIG", &path)
            .env("TEST_ROUTE", "mock")
            .spawn()
            .unwrap(),
        dir,
    );
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let post = |path: &str| {
        client
            .post(format!("http://{addr}/{path}"))
            .header("content-type", "application/json")
            .bearer_auth("input")
    };
    let input = br#"{"model":"a","id":9007199254740993}"#;
    for gzip in [true, false] {
        let mut r = post("v1/test?q=1").header("user-agent", "codex-tui/1");
        if gzip {
            let mut e = GzEncoder::new(Vec::new(), Compression::default());
            e.write_all(input).unwrap();
            r = r
                .header("content-encoding", "gzip")
                .body(e.finish().unwrap())
        } else {
            r = r.body(input.as_slice())
        }
        let res = r.send().await.unwrap();
        assert!(!res.headers().contains_key("alt-svc"));
        let v: Value = serde_json::from_slice(&res.bytes().await.unwrap()).unwrap();
        assert_eq!(
            v,
            json!({"body":{"model":"b","id":9007199254740993u64},"ua":"codex-tui/1","auth":"Bearer mock","uri":"/v1/test?q=1"})
        );
    }
    let r = post("test")
        .body(r#"{"model":"other"}"#)
        .send()
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&r.bytes().await.unwrap()).unwrap();
    assert_eq!(v["auth"], "Bearer input");
    assert_eq!(v["ua"], "replacement");
    for (b, code) in [("{}".to_owned(), 400), ("x".repeat(1025), 413)] {
        assert_eq!(post("test").body(b).send().await.unwrap().status(), code)
    }
    assert_eq!(
        post("test")
            .header("content-encoding", "br")
            .body("x")
            .send()
            .await
            .unwrap()
            .status(),
        415
    );
    for _ in 0..2 {
        let res = post("responses")
            .header("session-id", "private-session")
            .body(r#"{"model":"a","input":"private-text"}"#)
            .send()
            .await
            .unwrap();
        assert!(res.text().await.unwrap().starts_with("data: "));
    }
}
