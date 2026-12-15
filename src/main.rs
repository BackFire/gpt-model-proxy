mod config;
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, StatusCode, header::*},
    response::Response,
};
use config::{Config, Route};
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use futures_util::{StreamExt, stream};
use reqwest::{Client, Url};
use serde_json::value::RawValue;
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::SocketAddr,
    sync::Arc,
};
type Payload = BTreeMap<String, Box<RawValue>>;
struct Proxy {
    cfg: Config,
    client: Client,
}
type Error = (StatusCode, String);
fn bad(s: &str) -> Error {
    (StatusCode::BAD_REQUEST, format!("{s}\n"))
}
fn upstream<T>(_: T) -> Error {
    eprintln!("proxy request failed");
    (StatusCode::BAD_GATEWAY, "proxy request failed\n".into())
}
fn header<'a>(h: &'a HeaderMap, k: &str) -> &'a str {
    h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("")
}
fn strip(h: &mut HeaderMap) {
    let names: Vec<_> = h
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_owned())
        .collect();
    for n in names {
        h.remove(n);
    }
    for n in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        h.remove(n);
    }
}
fn decode(data: &[u8], encoding: &str, limit: usize) -> Result<Payload, Error> {
    let mut buf = Vec::new();
    let plain = match encoding {
        "" | "identity" => data,
        "gzip" => {
            MultiGzDecoder::new(data)
                .take((limit as u64).saturating_add(1))
                .read_to_end(&mut buf)
                .map_err(|_| bad("invalid gzip"))?;
            if buf.len() > limit {
                return Err(large());
            }
            &buf
        }
        _ => {
            return Err((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported request content encoding\n".into(),
            ));
        }
    };
    serde_json::from_slice(plain)
        .map_err(|_| bad("JSON request body is required for model routing"))
}
fn large() -> Error {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        "request body is larger than rewrite limit\n".into(),
    )
}
fn rewrite(mut p: Payload, field: &str, model: &str, gzip: bool) -> Result<Vec<u8>, Error> {
    p.insert(
        field.into(),
        serde_json::value::to_raw_value(model).map_err(upstream)?,
    );
    let bytes = serde_json::to_vec(&p).map_err(upstream)?;
    if !gzip {
        return Ok(bytes);
    }
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&bytes).map_err(upstream)?;
    enc.finish().map_err(upstream)
}
fn target(r: &Route, uri: &axum::http::Uri) -> Result<Url, Error> {
    let mut url = Url::parse(&r.upstream_base_url).map_err(upstream)?;
    let base = url.path().trim_end_matches('/');
    let path = uri.path();
    if !base.is_empty() && path != base && !path.starts_with(&format!("{base}/")) {
        url.set_path(&format!("{base}{path}"))
    } else {
        url.set_path(path)
    }
    if let Some(q) = uri.query() {
        let joined = url
            .query()
            .map(|old| format!("{old}&{q}"))
            .unwrap_or_else(|| q.into());
        url.set_query(Some(&joined))
    }
    Ok(url)
}
async fn proxy(
    State(s): State<Arc<Proxy>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
) -> Result<Response, Error> {
    let c = &s.cfg;
    let (parts, body) = req.into_parts();
    let mut h = parts.headers;
    strip(&mut h);
    let ct = header(&h, "content-type").to_ascii_lowercase();
    let json = ct.contains("application/json") || ct.contains("+json");
    let mut route = c.default_route.as_ref();
    let mut input = body.into_data_stream();
    let mut data = Vec::new();
    let mut passthrough =
        !json || (!c.routed && route.is_some_and(|r| r.upstream_model.is_empty()));
    if !passthrough {
        if header(&h, "content-length")
            .parse::<usize>()
            .is_ok_and(|n| n > c.max_rewrite_bytes)
        {
            if c.routed {
                return Err(large());
            }
            passthrough = true;
        }
        while !passthrough && let Some(chunk) = input.next().await {
            data.extend_from_slice(&chunk.map_err(|_| bad("invalid body"))?);
            if data.len() > c.max_rewrite_bytes {
                if c.routed {
                    return Err(large());
                }
                passthrough = true
            }
        }
    }
    let body = if passthrough {
        reqwest::Body::wrap_stream(
            stream::iter((!data.is_empty()).then(|| Ok(Bytes::from(data)))).chain(input),
        )
    } else {
        let encoding = header(&h, "content-encoding").trim().to_ascii_lowercase();
        match decode(&data, &encoding, c.max_rewrite_bytes) {
            Ok(p) => {
                let model = p
                    .get(&c.model_field)
                    .and_then(|v| serde_json::from_str::<String>(v.get()).ok())
                    .unwrap_or_default();
                if c.routed {
                    if model.trim().is_empty() {
                        return Err(bad("request model is required"));
                    }
                    route = c.routes.get(&model).or(route);
                    if route.is_none() {
                        return Err(bad(&format!("no route configured for model {model:?}")));
                    }
                }
                if let Some(r) = route
                    && p.contains_key(&c.model_field)
                    && !r.upstream_model.is_empty()
                    && r.upstream_model != model
                {
                    data = rewrite(p, &c.model_field, &r.upstream_model, encoding == "gzip")?;
                }
            }
            Err(e) if c.routed => return Err(e),
            Err(_) => {
                if !matches!(c.log_level.as_str(), "error") {
                    eprintln!("request rewrite skipped")
                }
            }
        }
        h.remove(CONTENT_LENGTH);
        reqwest::Body::from(data)
    };
    let r = route.ok_or_else(|| bad("JSON request body is required for model routing"))?;
    let url = target(r, &parts.uri)?;
    if !c.preserve_host || !h.contains_key(HOST) {
        h.insert(HOST, url.authority().parse().map_err(upstream)?);
    }
    h.insert("x-forwarded-host", h[HOST].clone());
    let old = header(&h, "x-forwarded-for");
    let ip = peer.ip();
    let forwarded = if old.is_empty() {
        ip.to_string()
    } else {
        format!("{old}, {ip}")
    };
    h.insert("x-forwarded-for", forwarded.parse().map_err(upstream)?);
    let ua = header(&h, "user-agent").trim().to_lowercase();
    if !c.user_agent.is_empty()
        && !["codex/", "codex-", "codex_"]
            .iter()
            .any(|p| ua.starts_with(p))
    {
        h.insert(USER_AGENT, c.user_agent.parse().map_err(upstream)?);
    }
    if !r.api_key.is_empty() {
        h.insert(
            AUTHORIZATION,
            format!("Bearer {}", r.api_key).parse().map_err(upstream)?,
        );
    }
    let res = s
        .client
        .request(parts.method, url)
        .headers(h)
        .body(body)
        .send()
        .await
        .map_err(upstream)?;
    let status = res.status();
    let mut headers = res.headers().clone();
    strip(&mut headers);
    headers.remove("alt-svc");
    let mut out = Response::new(Body::from_stream(res.bytes_stream()));
    *out.status_mut() = status;
    *out.headers_mut() = headers;
    Ok(out)
}
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (cfg, timeout) = Config::load()?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut listeners = Vec::new();
    for a in &cfg.listen_addrs {
        listeners.push(tokio::net::TcpListener::bind(a).await?)
    }
    let app = Router::new()
        .fallback(proxy)
        .with_state(Arc::new(Proxy { cfg, client }));
    let mut tasks = tokio::task::JoinSet::new();
    let (tx, rx) = tokio::sync::watch::channel(false);
    for l in listeners {
        let service = app
            .clone()
            .into_make_service_with_connect_info::<SocketAddr>();
        let mut stop = rx.clone();
        tasks.spawn(async move {
            axum::serve(l, service)
                .with_graceful_shutdown(async move {
                    let _ = stop.changed().await;
                })
                .await
        });
    }
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{},res=tasks.join_next()=>{res.unwrap()??;}}
    tx.send(true)?;
    tokio::time::timeout(timeout, async {
        while let Some(r) = tasks.join_next().await {
            r??;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    Ok(())
}
