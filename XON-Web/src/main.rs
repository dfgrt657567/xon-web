use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use moviebox_tui::providers::ResolutionIntent;
use moviebox_tui::providers::models::{ProviderKind, Release};
use moviebox_tui::service::MovieBoxService;
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

static INDEX_HTML: &str = include_str!("../static/index.html");
static DASH_JS: &[u8] = include_bytes!("../static/dash.all.min.js");
static HLS_JS: &[u8] = include_bytes!("../static/hls.min.js");

struct ProxyEntry {
    base_dir: String,
    headers: Vec<(String, String)>,
}

static SERVICE: OnceLock<MovieBoxService> = OnceLock::new();
static PROXY_MAP: OnceLock<Mutex<HashMap<String, Arc<ProxyEntry>>>> = OnceLock::new();
static PROXY_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn svc() -> &'static MovieBoxService {
    SERVICE.get_or_init(MovieBoxService::new)
}

fn pmap() -> &'static Mutex<HashMap<String, Arc<ProxyEntry>>> {
    PROXY_MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pclient() -> &'static reqwest::Client {
    PROXY_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap()
    })
}

#[derive(Deserialize)]
struct PlayReq {
    release: serde_json::Value,
    mirror: serde_json::Value,
}

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(7860);

    let _ = svc().init_moviebox().await;

    let addr = format!("0.0.0.0:{port}");
    let listener = TcpListener::bind(&addr).await.expect("bind failed");
    println!("XON-Web listening on http://{addr}");

    loop {
        if let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(handle_conn(stream));
        }
    }
}

async fn write_response(
    wr: &mut tokio::net::tcp::OwnedWriteHalf,
    status: &str,
    content_type: &str,
    body: &[u8],
) {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: *\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = wr.write_all(hdr.as_bytes()).await;
    let _ = wr.write_all(body).await;
}

async fn write_json(wr: &mut tokio::net::tcp::OwnedWriteHalf, val: serde_json::Value) {
    let s = val.to_string();
    write_response(wr, "200 OK", "application/json; charset=utf-8", s.as_bytes()).await;
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let dk = percent_decode_str(k).decode_utf8_lossy().to_string();
            let dv = percent_decode_str(&v.replace('+', " "))
                .decode_utf8_lossy()
                .to_string();
            map.insert(dk, dv);
        }
    }
    map
}

async fn handle_conn(stream: TcpStream) {
    let (rd, mut wr) = stream.into_split();
    let mut reader = BufReader::new(rd);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let raw_target = parts[1];

    let mut content_len: usize = 0;
    let mut range_hdr: Option<String> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.trim().eq_ignore_ascii_case("range") {
                range_hdr = Some(v.trim().to_string());
            }
        }
    }

    if method.eq_ignore_ascii_case("OPTIONS") {
        let resp = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\nContent-Length: 0\r\n\r\n";
        let _ = wr.write_all(resp.as_bytes()).await;
        return;
    }

    let mut body_bytes = vec![0u8; content_len.min(2 * 1024 * 1024)];
    if !body_bytes.is_empty() && reader.read_exact(&mut body_bytes).await.is_err() {
        return;
    }

    let (path, query_str) = match raw_target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_target, ""),
    };
    let q = parse_query(query_str);

    if path == "/" || path == "/index.html" {
        write_response(&mut wr, "200 OK", "text/html; charset=utf-8", INDEX_HTML.as_bytes()).await;
    } else if path == "/dash.all.min.js" {
        write_response(&mut wr, "200 OK", "application/javascript; charset=utf-8", DASH_JS).await;
    } else if path == "/hls.min.js" {
        write_response(&mut wr, "200 OK", "application/javascript; charset=utf-8", HLS_JS).await;
    } else if path == "/health" {
        write_json(&mut wr, json!({"ok": true})).await;
    } else if path == "/api/homepage" {
        let tab = q.get("tab").map(String::as_str).unwrap_or("all");
        let mut merged = Vec::new();
        let mut seen = HashSet::new();
        let mut first_err = String::new();
        let tabs: &[&str] = if tab == "all" { &["0", "1", "2"] } else { &[tab] };
        for t in tabs {
            match svc().homepage(t, 1).await {
                Ok((items, _)) => {
                    for it in items {
                        let key = format!("{:?}:{}", it.id.provider, it.id.value);
                        if seen.insert(key) {
                            merged.push(it);
                        }
                    }
                }
                Err(e) => {
                    if first_err.is_empty() {
                        first_err = e;
                    }
                }
            }
        }
        if merged.is_empty() {
            let queries: &[&str] = match tab {
                "1" => &["marvel", "batman", "inception"],
                "2" => &["hindi", "spider", "drama"],
                _ => &["2025", "2026", "avengers", "hindi"],
            };
            for qstr in queries {
                let (r1, r2) = tokio::join!(
                    svc().search_typed(ProviderKind::FourKHdHub, qstr, 1),
                    svc().search_typed(ProviderKind::Dramachi, qstr, 1),
                );
                for res in [r1, r2] {
                    if let Ok(items) = res {
                        for it in items {
                            let key = format!("{:?}:{}", it.id.provider, it.id.value);
                            if seen.insert(key) {
                                merged.push(it);
                            }
                        }
                    }
                }
                if merged.len() >= 40 {
                    break;
                }
            }
        }
        let ok = !merged.is_empty() || first_err.is_empty();
        write_json(&mut wr, json!({"type":"catalog","ok":ok,"error":if ok {""} else {&first_err},"data":merged})).await;
    } else if path == "/api/search" {
        let query = q.get("q").cloned().unwrap_or_default();
        let mut merged = Vec::new();
        let mut seen = HashSet::new();
        let mut first_err = String::new();
        for prov in [ProviderKind::MovieBox, ProviderKind::FourKHdHub, ProviderKind::Dramachi] {
            let mut res = svc().search_typed(prov, &query, 1).await;
            if res.is_err() && prov == ProviderKind::MovieBox {
                let _ = svc().init_moviebox().await;
                res = svc().search_typed(prov, &query, 1).await;
            }
            match res {
                Ok(items) => {
                    for it in items {
                        let key = format!("{:?}:{}", prov, it.id.value);
                        if seen.insert(key) {
                            merged.push(it);
                        }
                    }
                }
                Err(e) => {
                    if first_err.is_empty() {
                        first_err = e.to_string();
                    }
                }
            }
        }
        let ok = !merged.is_empty() || first_err.is_empty();
        write_json(&mut wr, json!({"type":"catalog","ok":ok,"error":if ok {""} else {&first_err},"data":merged})).await;
    } else if path == "/api/suggest" {
        let query = q.get("q").cloned().unwrap_or_default();
        let list = svc().suggest(&query).await.unwrap_or_default();
        write_json(&mut wr, json!({"type":"suggest","ok":true,"data":list})).await;
    } else if path == "/api/details" {
        let prov = q.get("provider").and_then(|s| ProviderKind::parse(s)).unwrap_or(ProviderKind::MovieBox);
        let id = q.get("id").cloned().unwrap_or_default();
        match svc().details_typed(prov, &id).await {
            Ok(d) => write_json(&mut wr, json!({"type":"details","ok":true,"data":d})).await,
            Err(e) => write_json(&mut wr, json!({"type":"details","ok":false,"error":e.to_string()})).await,
        }
    } else if path == "/api/streams" {
        let prov = q.get("provider").and_then(|s| ProviderKind::parse(s)).unwrap_or(ProviderKind::MovieBox);
        let id = q.get("id").cloned().unwrap_or_default();
        let s: usize = q.get("season").and_then(|x| x.parse().ok()).unwrap_or(0);
        let e: usize = q.get("episode").and_then(|x| x.parse().ok()).unwrap_or(0);
        match svc().episode_streams(prov, &id, s, e).await {
            Ok(rels) => {
                let mut subs = Vec::new();
                if let Some(rid) = rels.first().and_then(|r| r.resource_id.as_deref()) {
                    if !rid.is_empty() {
                        subs = svc().get_ext_captions(&id, rid, &[], s, e).await.unwrap_or_default();
                    }
                }
                write_json(&mut wr, json!({"type":"streams","ok":true,"data":rels,"subtitles":subs})).await;
            }
            Err(err) => write_json(&mut wr, json!({"type":"streams","ok":false,"error":err.to_string()})).await,
        }
    } else if path == "/api/play" {
        let Ok(req) = serde_json::from_slice::<PlayReq>(&body_bytes) else {
            write_json(&mut wr, json!({"ok":false,"error":"bad json"})).await;
            return;
        };
        let mut url = req.mirror.get("resolver_url").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let mut hdrs: Vec<(String, String)> = serde_json::from_value(req.mirror.get("headers").cloned().unwrap_or(json!([]))).unwrap_or_default();
        let prov = req.release.get("provider").and_then(|v| v.as_str()).unwrap_or("");
        let direct = req.mirror.get("direct_file").and_then(|v| v.as_bool()).unwrap_or(false);
        if prov == "fourkhdhub" && !direct {
            if let Ok(rel) = serde_json::from_value::<Release>(req.release) {
                match svc().resolve_fourk_release(&rel, ResolutionIntent::Playback).await {
                    Ok(src) if !src.url.is_empty() => {
                        url = src.url;
                        hdrs = src.headers;
                    }
                    Ok(_) | Err(_) => {
                        write_json(&mut wr, json!({"type":"play_error","ok":false,"error":"Mirror resolve failed"})).await;
                        return;
                    }
                }
            }
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed).to_string();
        let (base_dir, file_part) = match url.rsplit_once('/') {
            Some((b, f)) => (format!("{b}/"), f.to_string()),
            None => (url.clone(), String::new()),
        };
        if let Ok(mut m) = pmap().lock() {
            if m.len() > 64 {
                m.clear();
            }
            m.insert(id.clone(), Arc::new(ProxyEntry { base_dir, headers: hdrs }));
        }
        write_json(&mut wr, json!({"type":"play_url","url":format!("/proxy/m/{id}/{file_part}")})).await;
    } else if let Some(rest) = path.strip_prefix("/proxy/m/") {
        let Some((tok, rel)) = rest.split_once('/') else {
            return;
        };
        let entry = pmap().lock().ok().and_then(|m| m.get(tok).cloned());
        let Some(entry) = entry else {
            write_response(&mut wr, "404 Not Found", "text/plain", b"expired").await;
            return;
        };
        let target_url = if rel.is_empty() {
            entry.base_dir.trim_end_matches('/').to_string()
        } else {
            format!("{}{}", entry.base_dir, rel)
        };
        let mut req = pclient().get(&target_url);
        for (k, v) in &entry.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(r) = range_hdr {
            req = req.header("Range", r);
        }
        let Ok(mut resp) = req.send().await else {
            write_response(&mut wr, "502 Bad Gateway", "text/plain", b"upstream error").await;
            return;
        };
        let status = resp.status();
        let ct = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("application/octet-stream").to_string();
        let cr = resp.headers().get(reqwest::header::CONTENT_RANGE).and_then(|v| v.to_str().ok()).map(str::to_string);
        let cl = resp.content_length();
        let mut hdr = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Expose-Headers: Content-Length, Content-Range\r\nAccept-Ranges: bytes\r\nConnection: close\r\n",
            status.as_u16(),
            status.canonical_reason().unwrap_or("OK"),
            ct
        );
        if let Some(len) = cl {
            hdr.push_str(&format!("Content-Length: {len}\r\n"));
        }
        if let Some(range) = cr {
            hdr.push_str(&format!("Content-Range: {range}\r\n"));
        }
        hdr.push_str("\r\n");
        if wr.write_all(hdr.as_bytes()).await.is_err() {
            return;
        }
        while let Ok(Some(chunk)) = resp.chunk().await {
            if wr.write_all(&chunk).await.is_err() {
                break;
            }
        }
    } else {
        write_response(&mut wr, "404 Not Found", "text/plain", b"Not Found").await;
    }
}
