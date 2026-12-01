use capi_engine::Engine;
use discord_rich_presence::{activity, DiscordIpc, DiscordIpcClient};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::WebviewWindowBuilder;
use tauri::{Emitter, Manager};

pub mod cast;
pub mod mcp;
pub mod voice;
pub use mcp::run_stdio_mcp;

struct LocalServerState {
    port: u16,
    token: String,
}

#[derive(serde::Serialize)]
struct LocalServerInfo {
    port: u16,
    token: String,
}

#[derive(Clone, Default)]
pub(crate) struct LocalRoots(Arc<Mutex<Vec<PathBuf>>>);

impl LocalRoots {
    fn allow(&self, path: &std::path::Path) -> bool {
        let Ok(mut roots) = self.0.lock() else {
            return false;
        };
        if roots.iter().any(|root| path.starts_with(root)) {
            return true;
        }
        roots.push(path.to_path_buf());
        roots.len() <= 32
    }

    fn contains(&self, path: &std::path::Path) -> bool {
        self.0
            .lock()
            .map(|roots| roots.iter().any(|root| path.starts_with(root)))
            .unwrap_or(false)
    }

    fn get_all(&self) -> Vec<PathBuf> {
        self.0.lock().map(|roots| roots.clone()).unwrap_or_default()
    }
}

fn normalize_for_loose_match(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn find_audio_file_recursive(
    dir: &std::path::Path,
    target_filename: Option<&std::ffi::OsStr>,
    target_stem: Option<&std::ffi::OsStr>,
    title_hint: Option<&str>,
    _artist_hint: Option<&str>,
    depth: usize,
    max_depth: usize,
) -> Option<std::path::PathBuf> {
    if depth > max_depth {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();

    let target_fname_str = target_filename.map(|f| f.to_string_lossy().to_string());
    let target_stem_str = target_stem.map(|f| f.to_string_lossy().to_string());
    let target_norm = target_stem_str.as_deref().map(normalize_for_loose_match);
    let title_norm = title_hint
        .map(normalize_for_loose_match)
        .filter(|s| !s.is_empty());

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                let ext_lower = ext.to_lowercase();
                if matches!(
                    ext_lower.as_str(),
                    "mp3" | "m4a" | "webm" | "opus" | "wav" | "flac" | "ogg" | "aac"
                ) {
                    let entry_fname = entry.file_name();
                    let entry_fname_str = entry_fname.to_string_lossy();

                    // 1. Exact filename match
                    if let Some(ref target) = target_fname_str {
                        if entry_fname_str == *target
                            || entry_fname_str.eq_ignore_ascii_case(target)
                        {
                            return Some(path);
                        }
                    }

                    // 2. Stem match (ignoring extension / case)
                    if let Some(entry_stem) = path.file_stem().and_then(|s| s.to_str()) {
                        if let Some(ref stem) = target_stem_str {
                            if entry_stem == *stem || entry_stem.eq_ignore_ascii_case(stem) {
                                return Some(path);
                            }
                        }

                        // 3. Normalized alphanumeric match
                        let entry_norm = normalize_for_loose_match(entry_stem);
                        if let Some(ref t_norm) = target_norm {
                            if !t_norm.is_empty()
                                && (entry_norm == *t_norm
                                    || entry_norm.contains(t_norm)
                                    || t_norm.contains(&entry_norm))
                            {
                                return Some(path);
                            }
                        }

                        // 4. Title hint match
                        if let Some(ref t_title) = title_norm {
                            if entry_norm.contains(t_title) {
                                return Some(path);
                            }
                        }
                    }
                }
            }
        } else if path.is_dir() {
            let dir_name = entry.file_name();
            let name_str = dir_name.to_string_lossy();
            if name_str != "cache" && name_str != "engine" && !name_str.starts_with('.') {
                subdirs.push(path);
            }
        }
    }

    for subdir in subdirs {
        if let Some(found) = find_audio_file_recursive(
            &subdir,
            target_filename,
            target_stem,
            title_hint,
            _artist_hint,
            depth + 1,
            max_depth,
        ) {
            return Some(found);
        }
    }

    None
}

fn collect_all_audio_files_recursive(
    dir: &std::path::Path,
    depth: usize,
    max_depth: usize,
    files: &mut Vec<std::path::PathBuf>,
) {
    if depth > max_depth {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    let ext_lower = ext.to_lowercase();
                    if matches!(
                        ext_lower.as_str(),
                        "mp3" | "m4a" | "webm" | "opus" | "wav" | "flac" | "ogg" | "aac"
                    ) {
                        files.push(path);
                    }
                }
            } else if path.is_dir() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str != "cache" && name_str != "engine" && !name_str.starts_with('.') {
                    collect_all_audio_files_recursive(&path, depth + 1, max_depth, files);
                }
            }
        }
    }
}

pub struct DiscordState {
    pub client: std::sync::Arc<Mutex<Option<DiscordIpcClient>>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct MediaState {
    pub is_playing: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub thumbnail: String,
    pub duration: f64,
    pub position: f64,
    pub volume: f64,
    pub shuffle: bool,
    pub repeat: String,
    #[serde(default)]
    pub stream_url: String,
    #[serde(default)]
    pub track_id: String,
    #[serde(default)]
    pub lyric_line: String,
    #[serde(default)]
    pub next_lyric_line: String,
}

impl Default for MediaState {
    fn default() -> Self {
        Self {
            is_playing: false,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            thumbnail: String::new(),
            duration: 0.0,
            position: 0.0,
            volume: 0.8,
            shuffle: false,
            repeat: "none".to_string(),
            stream_url: String::new(),
            track_id: String::new(),
            lyric_line: String::new(),
            next_lyric_line: String::new(),
        }
    }
}

pub(crate) static ACTIVE_PROXY_CONNECTIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
pub(crate) const MAX_PROXY_CONNECTIONS: usize = 32;

struct ProxyConnGuard;
impl Drop for ProxyConnGuard {
    fn drop(&mut self) {
        ACTIVE_PROXY_CONNECTIONS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub(crate) struct HttpServerContext {
    pub capi_dir: PathBuf,
    pub client: reqwest::blocking::Client,
    pub app: tauri::AppHandle,
    pub media_state: Arc<Mutex<MediaState>>,
    pub token: String,
    pub roots: LocalRoots,
    pub is_lan_cast: bool,
    pub local_port: u16,
    pub local_token: String,
    pub cast_volume: Arc<Mutex<f64>>,
}

fn build_proxy_http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
        .connect_timeout(std::time::Duration::from_secs(8))
        .pool_idle_timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| format!("No se pudo crear el cliente HTTP del proxy: {}", e))
}

fn is_allowed_lan_origin(origin: &str, host_header: Option<&str>) -> bool {
    if let Some(host) = host_header {
        if origin == format!("http://{}", host) {
            return true;
        }
    }
    if let Ok(parsed) = reqwest::Url::parse(origin) {
        if parsed.scheme() == "https" {
            if let Some(h) = parsed.host_str() {
                if h == "gstatic.com" || h.ends_with(".gstatic.com") || h == "cast.google.com" {
                    return true;
                }
            }
        }
        if parsed.scheme() == "http" {
            if let Some(std::net::IpAddr::V4(v4)) = parsed
                .host_str()
                .and_then(|h| h.parse::<std::net::IpAddr>().ok())
            {
                return v4.is_private() || v4.is_loopback();
            }
        }
    }
    false
}

pub(crate) fn handle_http_connection(mut stream: std::net::TcpStream, ctx: HttpServerContext) {
    let _guard = ProxyConnGuard;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(15)));

    let capi_dir_check = ctx.capi_dir.clone();
    let client = ctx.client;
    let app = ctx.app;
    let media_state = ctx.media_state;
    let token = ctx.token;
    let roots = ctx.roots;

    let mut buffer = [0; 4096];
    if let Ok(n) = stream.read(&mut buffer) {
        let request = String::from_utf8_lossy(&buffer[..n]);
        let first_line = request.lines().next().unwrap_or("");
        let parts: Vec<&str> = first_line.split_whitespace().collect();
        if parts.len() >= 2 && (parts[0] == "GET" || parts[0] == "HEAD" || parts[0] == "OPTIONS") {
            let is_head = parts[0] == "HEAD";
            let is_options = parts[0] == "OPTIONS";
            let path_and_query = parts[1];

            let mut origin_header = None;
            let mut host_header = None;
            for line in request.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let key_lower = k.trim().to_ascii_lowercase();
                    if key_lower == "origin" {
                        origin_header = Some(v.trim().to_string());
                    } else if key_lower == "host" {
                        host_header = Some(v.trim().to_string());
                    }
                }
            }

            if let Some(ref o) = origin_header {
                let mut is_allowed = o == "tauri://localhost"
                    || o == "http://tauri.localhost"
                    || o == "https://tauri.localhost"
                    || o.starts_with("http://localhost:")
                    || o.starts_with("http://127.0.0.1:");
                if !is_allowed && ctx.is_lan_cast {
                    is_allowed = is_allowed_lan_origin(o, host_header.as_deref());
                }
                if !is_allowed {
                    let resp =
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                    return;
                }
            }

            let allow_origin = match origin_header {
                Some(ref o) => o.clone(),
                None => "*".to_string(),
            };
            let cors = format!(
                "Access-Control-Allow-Origin: {}\r\n\
Access-Control-Allow-Methods: GET, HEAD, OPTIONS\r\n\
Access-Control-Allow-Headers: Range, Content-Type, Authorization, X-Capi-Token\r\n\
Access-Control-Expose-Headers: Content-Range, Content-Length, Accept-Ranges\r\n\
Vary: Origin\r\n",
                allow_origin
            );

            if is_options {
                let resp = format!(
                    "HTTP/1.1 204 No Content\r\n{}Content-Length: 0\r\nConnection: keep-alive\r\n\r\n",
                    cors
                );
                let _ = stream.write_all(resp.as_bytes());
                return;
            }

            if !has_valid_token_req(path_and_query, &request, &token) {
                let resp = format!(
                    "HTTP/1.1 403 Forbidden\r\n{}Content-Length: 0\r\nConnection: close\r\n\r\n",
                    cors
                );
                let _ = stream.write_all(resp.as_bytes());
                return;
            }

            let req_path = path_and_query.split('?').next().unwrap_or(path_and_query);

            // ─── Logo Asset: /logo.png or /assets/Logo.png ───────
            if req_path == "/logo.png" || req_path == "/assets/Logo.png" {
                let png = cast::logo_png_bytes();
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nCache-Control: public, max-age=86400\r\n{}\r\n",
                    png.len(),
                    cors
                );
                let _ = stream.write_all(headers.as_bytes());
                if !is_head {
                    let _ = stream.write_all(png);
                }
                return;
            }

            // ─── TV Cast Screen: /tv ────────────────────
            if req_path == "/tv" || req_path == "/cast/receiver" {
                let html = cast::render_tv_html(&token);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n{}Content-Length: {}\r\n\r\n",
                        cors,
                        html.len()
                    )
                    .as_bytes(),
                );
                if !is_head {
                    let _ = stream.write_all(html.as_bytes());
                }
                return;
            }
            // ─── Media Control API ─────────────────────
            if path_and_query.starts_with("/api/") {
                let api_path = req_path;
                let api_query = path_and_query
                    .split_once('?')
                    .map(|(_, query)| query)
                    .unwrap_or("");
                match api_path {
                    "/api/play-pause" => {
                        let _ =
                            app.emit("mpris-command", serde_json::json!({"action": "play-pause"}));
                        let body = b"{\"ok\":true}";
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\n\r\n",
                                cors,
                                body.len()
                            )
                            .as_bytes(),
                        );
                        if !is_head {
                            let _ = stream.write_all(body);
                        }
                    }
                    "/api/next" => {
                        let _ = app.emit("mpris-command", serde_json::json!({"action": "next"}));
                        let body = b"{\"ok\":true}";
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\n\r\n",
                                cors,
                                body.len()
                            )
                            .as_bytes(),
                        );
                        if !is_head {
                            let _ = stream.write_all(body);
                        }
                    }
                    "/api/prev" => {
                        let _ = app.emit("mpris-command", serde_json::json!({"action": "prev"}));
                        let body = b"{\"ok\":true}";
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\n\r\n",
                                cors,
                                body.len()
                            )
                            .as_bytes(),
                        );
                        if !is_head {
                            let _ = stream.write_all(body);
                        }
                    }
                    "/api/volume" => {
                        let resp = if let Some(level_str) = api_query.split("level=").nth(1) {
                            if let Ok(level) =
                                level_str.split('&').next().unwrap_or("").parse::<f64>()
                            {
                                let _ = app.emit(
                                    "mpris-command",
                                    serde_json::json!({"action": "volume", "level": level}),
                                );
                                "{\"ok\":true}"
                            } else {
                                "{\"ok\":false,\"error\":\"invalid volume\"}"
                            }
                        } else {
                            "{\"ok\":false,\"error\":\"missing level\"}"
                        };
                        let body = if is_head { "" } else { resp };
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\n\r\n{}",
                                cors,
                                resp.len(),
                                body
                            )
                            .as_bytes(),
                        );
                    }
                    "/api/seek" => {
                        let resp = if let Some(pos_str) = api_query.split("position=").nth(1) {
                            if let Ok(pos) = pos_str.split('&').next().unwrap_or("").parse::<f64>()
                            {
                                let _ = app.emit(
                                    "mpris-command",
                                    serde_json::json!({"action": "seek", "position": pos}),
                                );
                                "{\"ok\":true}"
                            } else {
                                "{\"ok\":false,\"error\":\"invalid position\"}"
                            }
                        } else {
                            "{\"ok\":false,\"error\":\"missing position\"}"
                        };
                        let body = if is_head { "" } else { resp };
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\n\r\n{}",
                                cors,
                                resp.len(),
                                body
                            )
                            .as_bytes(),
                        );
                    }
                    p if p == "/api/status" || p == "/api/state" => {
                        let mut snapshot = match media_state.lock() {
                            Ok(g) => g.clone(),
                            Err(_) => {
                                let err = b"{\"ok\":false,\"error\":\"lock failed\"}";
                                let _ = stream.write_all(
                                    format!(
                                        "HTTP/1.1 500 Error\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\n\r\n",
                                        cors,
                                        err.len()
                                    )
                                    .as_bytes(),
                                );
                                if !is_head {
                                    let _ = stream.write_all(err);
                                }
                                return;
                            }
                        };
                        if ctx.is_lan_cast {
                            let lan_host = host_header.clone().unwrap_or_else(|| {
                                format!(
                                    "{}:{}",
                                    cast::get_local_subnet_ips().0,
                                    stream
                                        .local_addr()
                                        .map(|a| a.port())
                                        .unwrap_or(ctx.local_port)
                                )
                            });
                            snapshot.stream_url = cast::rewrite_url_for_lan(
                                &snapshot.stream_url,
                                &lan_host,
                                ctx.local_port,
                                &ctx.local_token,
                                &token,
                            );
                            if snapshot.thumbnail.contains("127.0.0.1")
                                || snapshot.thumbnail.contains("localhost")
                            {
                                snapshot.thumbnail = cast::rewrite_url_for_lan(
                                    &snapshot.thumbnail,
                                    &lan_host,
                                    ctx.local_port,
                                    &ctx.local_token,
                                    &token,
                                );
                            }
                            if let Ok(cast_vol) = ctx.cast_volume.lock() {
                                snapshot.volume = *cast_vol;
                            }
                        }
                        let json = serde_json::to_string(&snapshot).unwrap_or_default();
                        let body = if is_head { "" } else { json.as_str() };
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\n\r\n{}",
                                cors,
                                json.len(),
                                body
                            )
                            .as_bytes(),
                        );
                    }
                    _ => {
                        let err = "{\"ok\":false,\"error\":\"unknown\"}";
                        let body = if is_head { "" } else { err };
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\n\r\n{}",
                                cors,
                                err.len(),
                                body
                            )
                            .as_bytes(),
                        );
                    }
                }
                return;
            }

            // ─── Image proxy: /image?url=... ───────────
            if path_and_query.starts_with("/image") {
                if let Some((_, rest)) = path_and_query.split_once("url=") {
                    let encoded_url = rest
                        .split("&token=")
                        .next()
                        .unwrap_or(rest)
                        .split('&')
                        .next()
                        .unwrap_or("");
                    let img_url = match urlencoding::decode(encoded_url) {
                        Ok(d) => d.into_owned(),
                        Err(_) => encoded_url.to_string(),
                    };
                    if !is_allowed_image_url(&img_url) {
                        let resp =
                            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes());
                        return;
                    }
                    if let Ok(mut resp) = client.get(&img_url).send() {
                        let status = resp.status();
                        let content_type = resp
                            .headers()
                            .get("content-type")
                            .and_then(|h| h.to_str().ok())
                            .unwrap_or("image/jpeg");
                        let content_length_hdr = resp
                            .headers()
                            .get("content-length")
                            .and_then(|h| h.to_str().ok())
                            .map(|len| format!("Content-Length: {}\r\n", len))
                            .unwrap_or_else(|| "Connection: close\r\n".to_string());
                        let cache_control = resp
                            .headers()
                            .get("cache-control")
                            .and_then(|h| h.to_str().ok())
                            .unwrap_or("public, max-age=86400");
                        let status_line = format!(
                            "HTTP/1.1 {} {}\r\n",
                            status.as_u16(),
                            status.canonical_reason().unwrap_or("OK")
                        );
                        let response_headers = format!(
                            "{}Content-Type: {}\r\n{}Cache-Control: {}\r\n{}\r\n",
                            status_line, content_type, content_length_hdr, cache_control, cors
                        );
                        let _ = stream.write_all(response_headers.as_bytes());
                        if !is_head {
                            let mut buf = [0; 65536];
                            while let Ok(n) = resp.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                if stream.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                        }
                    } else {
                        let resp = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes());
                    }
                } else {
                    let resp =
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                }
                return;
            }

            // ─── Audio stream proxy: /play?url=... ─────
            if let Some((_, rest)) = path_and_query.split_once("url=") {
                let encoded_url = rest
                    .split("&token=")
                    .next()
                    .unwrap_or(rest)
                    .split('&')
                    .next()
                    .unwrap_or("");
                let decoded_url = match urlencoding::decode(encoded_url) {
                    Ok(d) => d.into_owned(),
                    Err(_) => encoded_url.to_string(),
                };
                if !is_allowed_play_url(&decoded_url) {
                    let resp =
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                    return;
                }

                let mut range_header = None;
                for line in request.lines() {
                    if line.to_lowercase().starts_with("range:") {
                        range_header = Some(line.to_string());
                    }
                }
                println!(
                    "[PROXY] Incoming request for url: {}",
                    &decoded_url[..std::cmp::min(100, decoded_url.len())]
                );

                let wants_full = range_header.is_none();
                let (range_start, range_end, upstream_range) =
                    parse_client_range(range_header.as_deref());

                // (b) Reintentar cuando upstream devuelve 206 con body vacío o falla la conexión inicial
                let mut initial_response = None;
                for attempt in 0..3 {
                    let req = client.get(&decoded_url).header("Range", &upstream_range);
                    if let Ok(resp) = req.send() {
                        let status = resp.status();
                        if status.is_success() || status == reqwest::StatusCode::PARTIAL_CONTENT {
                            initial_response = Some(resp);
                            break;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(150 * (attempt + 1)));
                }

                let mut response = match initial_response {
                    Some(r) => r,
                    None => {
                        let resp = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes());
                        return;
                    }
                };

                let status = response.status();
                let headers = response.headers();

                let content_type = headers
                    .get("content-type")
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or("audio/mp4");
                let upstream_length = headers.get("content-length").and_then(|h| h.to_str().ok());
                let content_range = headers
                    .get("content-range")
                    .and_then(|h| h.to_str().ok())
                    .map(str::to_string);

                let (status_line, content_length, content_range) =
                    if wants_full && status == reqwest::StatusCode::PARTIAL_CONTENT {
                        // `bytes=0-` devuelve el archivo completo como
                        // 206; se presenta como 200 para que WebKit
                        // no limite la duración al primer bloque.
                        let total = content_range
                            .as_deref()
                            .and_then(|value| value.rsplit('/').next())
                            .filter(|value| *value != "*")
                            .map(str::to_string)
                            .or_else(|| upstream_length.map(str::to_string));
                        ("HTTP/1.1 200 OK\r\n".to_string(), total, None)
                    } else {
                        (
                            format!(
                                "HTTP/1.1 {} {}\r\n",
                                status.as_u16(),
                                status.canonical_reason().unwrap_or("OK")
                            ),
                            upstream_length.map(str::to_string),
                            content_range,
                        )
                    };

                let conn_hdr = if ctx.is_lan_cast {
                    "close"
                } else {
                    "keep-alive"
                };
                let mut response_headers = format!(
                                "{}Content-Type: {}\r\nAccept-Ranges: bytes\r\nConnection: {}\r\ntransferMode.dlna.org: Streaming\r\ncontentFeatures.dlna.org: DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000\r\n{}",
                                status_line, content_type, conn_hdr, cors
                            );
                if let Some(ref length) = content_length {
                    response_headers.push_str(&format!("Content-Length: {}\r\n", length));
                }
                if let Some(ref range_val) = content_range {
                    response_headers.push_str(&format!("Content-Range: {}\r\n", range_val));
                }
                response_headers.push_str("\r\n");

                let _ = stream.set_nodelay(true);
                if stream.write_all(response_headers.as_bytes()).is_ok() {
                    let _ = stream.flush();
                    if !is_head {
                        let expected_bytes: Option<u64> = content_length
                            .as_deref()
                            .and_then(|l| l.parse::<u64>().ok());
                        let mut buf = [0; 65536];
                        let mut total_bytes: u64 = 0;
                        let mut consecutive_empty_resumes = 0;
                        let write_start = std::time::Instant::now();

                        loop {
                            let mut bytes_read = 0;
                            match response.read(&mut buf) {
                                Ok(n) => bytes_read = n,
                                Err(e) => {
                                    println!("[PROXY] Read error from upstream: {}", e);
                                }
                            }

                            if bytes_read > 0 {
                                consecutive_empty_resumes = 0;
                                if stream.write_all(&buf[..bytes_read]).is_err() {
                                    break;
                                }
                                let _ = stream.flush();
                                total_bytes += bytes_read as u64;
                            }

                            if let Some(expected) = expected_bytes {
                                if total_bytes >= expected {
                                    break;
                                }
                            }

                            // Si el chunk upstream termina antes de alcanzar total_bytes == expected_bytes:
                            // (a) Validar total_bytes == Content-Length y continuar chunk con Range: bytes={siguiente}-
                            if bytes_read == 0 {
                                if let Some(expected) = expected_bytes {
                                    if total_bytes < expected {
                                        let next_start = range_start.saturating_add(total_bytes);
                                        let resume_range = if let Some(re) = range_end {
                                            format!("bytes={}-{}", next_start, re)
                                        } else {
                                            format!("bytes={}-", next_start)
                                        };
                                        println!("[PROXY] Stream chunk ended at {}/{} bytes. Resuming upstream with Range: {}", total_bytes, expected, resume_range);

                                        // (b) Reintentar si upstream devuelve 206 con body vacío
                                        let mut resumed_resp = None;
                                        for attempt in 0..4 {
                                            let req = client
                                                .get(&decoded_url)
                                                .header("Range", &resume_range);
                                            if let Ok(r) = req.send() {
                                                let s = r.status();
                                                if s.is_success()
                                                    || s == reqwest::StatusCode::PARTIAL_CONTENT
                                                {
                                                    resumed_resp = Some(r);
                                                    break;
                                                }
                                            }
                                            std::thread::sleep(std::time::Duration::from_millis(
                                                200 * (attempt + 1),
                                            ));
                                        }

                                        if let Some(r) = resumed_resp {
                                            consecutive_empty_resumes += 1;
                                            if consecutive_empty_resumes >= 4 {
                                                println!("[PROXY] Upstream repeatedly returned empty body on resume, stopping.");
                                                break;
                                            }
                                            response = r;
                                            continue;
                                        } else {
                                            println!(
                                                "[PROXY] Upstream resume failed after retries."
                                            );
                                            break;
                                        }
                                    } else {
                                        break;
                                    }
                                } else {
                                    break;
                                }
                            }
                        }
                        println!(
                            "[PROXY] Finished sending stream. Total bytes: {} | Time: {}ms",
                            total_bytes,
                            write_start.elapsed().as_millis()
                        );
                    }
                }
                return;
            } else if let Some((_, rest)) = path_and_query.split_once("path=") {
                let encoded_path = rest.split('&').next().unwrap_or(rest);
                let decoded_str = match urlencoding::decode(encoded_path) {
                    Ok(d) => d.into_owned(),
                    Err(_) => encoded_path.to_string(),
                };

                let param_title = path_and_query
                    .split("title=")
                    .nth(1)
                    .and_then(|s| s.split('&').next())
                    .and_then(|s| urlencoding::decode(s).ok())
                    .map(|s| s.into_owned());
                let param_artist = path_and_query
                    .split("artist=")
                    .nth(1)
                    .and_then(|s| s.split('&').next())
                    .and_then(|s| urlencoding::decode(s).ok())
                    .map(|s| s.into_owned());

                let initial_path = std::path::PathBuf::from(&decoded_str);
                let mut resolved_path = initial_path.clone();
                let mut exists = resolved_path.is_file();

                // Si la ruta exacta no existe en disco, buscar recursivamente en Capi y en raíces locales (hasta 15 niveles de profundidad)
                if !exists {
                    let target_filename = initial_path.file_name();
                    let target_stem = initial_path.file_stem();

                    if let Some(found) = find_audio_file_recursive(
                        &capi_dir_check,
                        target_filename,
                        target_stem,
                        param_title.as_deref(),
                        param_artist.as_deref(),
                        0,
                        15,
                    ) {
                        resolved_path = found;
                        exists = true;
                    } else {
                        for root_dir in roots.get_all() {
                            if let Some(found) = find_audio_file_recursive(
                                &root_dir,
                                target_filename,
                                target_stem,
                                param_title.as_deref(),
                                param_artist.as_deref(),
                                0,
                                15,
                            ) {
                                resolved_path = found;
                                exists = true;
                                break;
                            }
                        }
                    }
                }

                let file_path = resolved_path.as_path();
                let is_audio_ext = file_path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .map(|ext| {
                        let ext_lower = ext.to_lowercase();
                        ext_lower == "mp3"
                            || ext_lower == "wav"
                            || ext_lower == "ogg"
                            || ext_lower == "m4a"
                            || ext_lower == "flac"
                            || ext_lower == "aac"
                            || ext_lower == "webm"
                            || ext_lower == "opus"
                    })
                    .unwrap_or(false);
                let canonical = std::fs::canonicalize(file_path).ok();
                let under_root = canonical
                    .as_ref()
                    .map(|path| path.starts_with(&capi_dir_check) || roots.contains(path))
                    .unwrap_or(false);
                let is_allowed = exists && file_path.is_file() && is_audio_ext && under_root;
                if is_allowed {
                    if let Ok(mut file) = File::open(file_path) {
                        let file_size = match file.metadata() {
                            Ok(m) => m.len(),
                            Err(_) => {
                                let _ = write!(stream, "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n");
                                return;
                            }
                        };

                        if file_size == 0 {
                            let resp = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes());
                            return;
                        }

                        let mut range_start = 0u64;
                        let mut range_end = file_size.saturating_sub(1);
                        let mut is_partial = false;

                        for line in request.lines() {
                            let line_lower = line.to_lowercase();
                            if line_lower.starts_with("range:") {
                                if let Some((_, range_part)) = line.split_once("bytes=") {
                                    let range_str = range_part.trim();
                                    let range_parts: Vec<&str> = range_str.split('-').collect();
                                    if let Ok(start) = range_parts[0].parse::<u64>() {
                                        if start >= file_size {
                                            let resp = format!(
                                                                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                                                file_size
                                                            );
                                            let _ = stream.write_all(resp.as_bytes());
                                            return;
                                        }
                                        range_start = start;
                                        is_partial = true;
                                    }
                                    if range_parts.len() > 1 && !range_parts[1].is_empty() {
                                        if let Ok(end) = range_parts[1].parse::<u64>() {
                                            range_end = end.min(file_size.saturating_sub(1));
                                            if range_end < range_start {
                                                let resp = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                                let _ = stream.write_all(resp.as_bytes());
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        let content_length = range_end - range_start + 1;
                        let status_line = if is_partial {
                            "HTTP/1.1 206 Partial Content\r\n"
                        } else {
                            "HTTP/1.1 200 OK\r\n"
                        };

                        let ext = file_path
                            .extension()
                            .and_then(|e| e.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        let mime_type = match ext.as_str() {
                            "m4a" => "audio/mp4",
                            "mp3" => "audio/mpeg",
                            "wav" => "audio/wav",
                            "ogg" => "audio/ogg",
                            "flac" => "audio/flac",
                            "aac" => "audio/aac",
                            "webm" => "audio/webm",
                            "opus" => "audio/opus",
                            _ => "application/octet-stream",
                        };

                        let conn_hdr = if ctx.is_lan_cast {
                            "close"
                        } else {
                            "keep-alive"
                        };
                        let mut response_headers = format!(
                                        "{}Content-Type: {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: {}\r\ntransferMode.dlna.org: Streaming\r\ncontentFeatures.dlna.org: DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000\r\n{}",
                                        status_line, mime_type, content_length, conn_hdr, cors
                                    );

                        if is_partial {
                            response_headers.push_str(&format!(
                                "Content-Range: bytes {}-{}/{}\r\n",
                                range_start, range_end, file_size
                            ));
                        }

                        response_headers.push_str("\r\n");

                        if stream.write_all(response_headers.as_bytes()).is_ok() && !is_head {
                            use std::io::Seek;
                            if file.seek(std::io::SeekFrom::Start(range_start)).is_ok() {
                                let mut chunk = [0; 65536];
                                let mut remaining = content_length;
                                while remaining > 0 {
                                    let to_read =
                                        std::cmp::min(remaining, chunk.len() as u64) as usize;
                                    match file.read(&mut chunk[..to_read]) {
                                        Ok(0) => break,
                                        Ok(bytes_read) => {
                                            if stream.write_all(&chunk[..bytes_read]).is_err() {
                                                break;
                                            }
                                            remaining -= bytes_read as u64;
                                        }
                                        Err(_) => break,
                                    }
                                }
                            }
                        }
                        return;
                    }
                }
            }
        }
        let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(response.as_bytes());
    }
}

fn start_local_server(
    capi_dir: PathBuf,
    app: tauri::AppHandle,
    media_state: std::sync::Arc<std::sync::Mutex<MediaState>>,
    token: String,
    roots: LocalRoots,
    client: reqwest::blocking::Client,
) -> Result<u16, String> {
    let port = (12761..12771)
        .find(|&p| TcpListener::bind(format!("127.0.0.1:{}", p)).is_ok())
        .ok_or("No se pudo encontrar un puerto libre en el rango 12761-12770".to_string())?;
    let listener = TcpListener::bind(format!("127.0.0.1:{}", port))
        .map_err(|e| format!("No se pudo bindear al puerto {}: {}", port, e))?;
    println!("[PROXY] Server started on port {}", port);
    let capi_dir = capi_dir.canonicalize().unwrap_or(capi_dir);
    let cast_volume = Arc::new(Mutex::new(1.0));
    let ctx = HttpServerContext {
        capi_dir,
        client,
        app,
        media_state,
        token,
        roots,
        is_lan_cast: false,
        local_port: port,
        local_token: String::new(),
        cast_volume,
    };

    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            if ACTIVE_PROXY_CONNECTIONS.load(std::sync::atomic::Ordering::Relaxed)
                >= MAX_PROXY_CONNECTIONS
            {
                let _ = stream
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n");
                continue;
            }
            ACTIVE_PROXY_CONNECTIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let conn_ctx = ctx.clone();
            std::thread::spawn(move || {
                handle_http_connection(stream, conn_ctx);
            });
        }
    });

    Ok(port)
}

#[derive(Clone, serde::Serialize)]
struct DownloadProgress {
    track_id: String,
    progress: f64,
}

#[tauri::command]
async fn buscar_cancion(
    engine: tauri::State<'_, Arc<Engine>>,
    query: String,
) -> Result<String, String> {
    let songs = engine.search(&query).await.map_err(|e| e.to_string())?;
    serde_json::to_string(&songs).map_err(|e| e.to_string())
}

#[tauri::command]
async fn buscar_cancion_progresivo(
    engine: tauri::State<'_, Arc<Engine>>,
    query: String,
    continuation: Option<String>,
) -> Result<String, String> {
    let page = if let Some(ctoken) = continuation.filter(|s| !s.trim().is_empty()) {
        engine
            .search_continuation(&ctoken)
            .await
            .map_err(|e| e.to_string())?
    } else {
        engine
            .search_page(&query)
            .await
            .map_err(|e| e.to_string())?
    };
    serde_json::to_string(&page).map_err(|e| e.to_string())
}

#[tauri::command]
async fn obtener_stream(
    engine: tauri::State<'_, Arc<Engine>>,
    id: String,
) -> Result<String, String> {
    let stream = engine.stream(&id).await.map_err(|e| e.to_string())?;
    serde_json::to_string(&stream).map_err(|e| e.to_string())
}

#[tauri::command]
async fn obtener_playlist(
    engine: tauri::State<'_, Arc<Engine>>,
    id: String,
) -> Result<String, String> {
    let songs = engine
        .playlist_tracks(&id)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_string(&songs).map_err(|e| e.to_string())
}

fn sanitize_for_path(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c == '/'
                || c == '\\'
                || c == ':'
                || c == '*'
                || c == '?'
                || c == '"'
                || c == '<'
                || c == '>'
                || c == '|'
                || c.is_control()
            {
                '_'
            } else {
                c
            }
        })
        .collect();

    let trimmed = cleaned.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "Desconocido".to_string()
    } else {
        trimmed.to_string()
    }
}

fn extract_primary_artist(artist: &str, title: &str) -> String {
    let raw_artist = artist.trim();

    let is_unknown = raw_artist.is_empty()
        || raw_artist.eq_ignore_ascii_case("desconocido")
        || raw_artist.eq_ignore_ascii_case("artista desconocido")
        || raw_artist.eq_ignore_ascii_case("unknown")
        || raw_artist.eq_ignore_ascii_case("unknown artist")
        || raw_artist.eq_ignore_ascii_case("youtube")
        || raw_artist.eq_ignore_ascii_case("capi");

    let candidate = if is_unknown {
        if let Some((possible_artist, _)) = title.split_once(" - ") {
            let p = possible_artist.trim();
            if !p.is_empty() {
                p
            } else {
                "Desconocido"
            }
        } else {
            "Desconocido"
        }
    } else {
        raw_artist
    };

    let mut primary = candidate;

    // Split on comma first (standard for multiple artists tag e.g. "Rawayana, Danny Ocean")
    if let Some((first, _)) = primary.split_once(',') {
        let f = first.trim();
        if !f.is_empty() {
            primary = f;
        }
    }

    // Split on semicolon
    if let Some((first, _)) = primary.split_once(';') {
        let f = first.trim();
        if !f.is_empty() {
            primary = f;
        }
    }

    // Split on " / "
    if let Some((first, _)) = primary.split_once(" / ") {
        let f = first.trim();
        if !f.is_empty() {
            primary = f;
        }
    }

    // Split on " & "
    if let Some((first, _)) = primary.split_once(" & ") {
        let f = first.trim();
        if !f.is_empty() {
            primary = f;
        }
    }

    // Case-insensitive collaboration indicators
    let lower = primary.to_lowercase();
    let separators = [
        " feat. ",
        " feat ",
        " ft. ",
        " ft ",
        " featuring ",
        " with ",
        " x ",
        " vs. ",
        " vs ",
    ];
    for sep in separators {
        if let Some(pos) = lower.find(sep) {
            let prefix = primary[..pos].trim();
            if !prefix.is_empty() {
                primary = prefix;
                break;
            }
        }
    }

    sanitize_for_path(primary)
}

#[tauri::command]
async fn descargar_cancion(
    app: tauri::AppHandle,
    track_id: String,
    title: String,
    artist: String,
    primary_artist: Option<String>,
    url: String,
) -> Result<String, String> {
    let music_dir = app.path().app_data_dir().map_err(|e| {
        format!(
            "No se pudo resolver el directorio de datos de la app: {}",
            e
        )
    })?;

    let capi_dir = music_dir.join("Capi");
    if !capi_dir.exists() {
        std::fs::create_dir_all(&capi_dir)
            .map_err(|e| format!("No se pudo crear el directorio de Capi: {}", e))?;
    }

    let clean_artist = if let Some(ref pa) = primary_artist {
        let trimmed = pa.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("desconocido") {
            sanitize_for_path(trimmed)
        } else {
            extract_primary_artist(&artist, &title)
        }
    } else {
        extract_primary_artist(&artist, &title)
    };

    let artist_dir = capi_dir.join(&clean_artist);
    if !artist_dir.exists() {
        std::fs::create_dir_all(&artist_dir)
            .map_err(|e| format!("No se pudo crear la carpeta del artista: {}", e))?;
    }

    let ext = if url.contains("mime=audio%2Fmp4")
        || url.contains("mime=audio/mp4")
        || url.contains("mime=audio%2Fm4a")
    {
        "m4a"
    } else {
        "webm"
    };

    let clean_title = sanitize_for_path(&title);
    let filename = format!("{} - {}.{}", clean_artist, clean_title, ext);
    let dest_path = artist_dir.join(&filename);
    let part_path = artist_dir.join(format!("{}.part", filename));

    // Si ya existe y es válido, retornar inmediatamente
    if dest_path.exists() {
        if let Ok(meta) = std::fs::metadata(&dest_path) {
            if meta.len() > 1024 {
                let _ = app.emit(
                    "download-progress",
                    DownloadProgress {
                        track_id: track_id.clone(),
                        progress: 100.0,
                    },
                );
                if let Some(p) = dest_path.to_str() {
                    return Ok(p.to_string());
                }
            }
        }
    }

    let client = build_fast_download_client()?;
    fast_download_url_to_part(&client, &url, &part_path, Some((&app, &track_id))).await?;

    // Renombrado atómico a archivo final
    std::fs::rename(&part_path, &dest_path)
        .map_err(|e| format!("Error al mover archivo a ruta final: {}", e))?;

    // Progreso final 100%
    let _ = app.emit(
        "download-progress",
        DownloadProgress {
            track_id: track_id.clone(),
            progress: 100.0,
        },
    );

    let absolute_path = dest_path
        .to_str()
        .ok_or_else(|| "Error convirtiendo la ruta final a texto".to_string())?
        .to_string();

    Ok(absolute_path)
}

fn build_fast_download_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(90))
        .pool_idle_timeout(std::time::Duration::from_secs(30))
        .pool_max_idle_per_host(24)
        .tcp_nodelay(true)
        .build()
        .map_err(|e| format!("Error creando cliente HTTP: {}", e))
}

async fn fast_download_url_to_part(
    client: &reqwest::Client,
    url: &str,
    part_path: &std::path::Path,
    progress_target: Option<(&tauri::AppHandle, &str)>,
) -> Result<(), String> {
    // Sondear tamaño total y soporte de Range con una petición ultraligera de 1 byte
    let probe_res = client
        .get(url)
        .header("Range", "bytes=0-0")
        .header("Referer", "https://music.youtube.com/")
        .send()
        .await
        .map_err(|e| format!("Error conectando con el stream de audio: {}", e))?;

    let status = probe_res.status();
    let (supports_range, total_size, immediate_stream) =
        if status == reqwest::StatusCode::PARTIAL_CONTENT {
            let total = if let Some(cr) = probe_res
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
            {
                cr.rsplit('/')
                    .next()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(0)
            } else {
                0
            };
            (total > 0, total, None)
        } else if status.is_success() {
            let len = probe_res.content_length().unwrap_or(0);
            (false, len, Some(probe_res))
        } else {
            return Err(format!(
                "El servidor de audio devolvió error HTTP {}",
                status
            ));
        };

    let downloaded_atomic = Arc::new(AtomicU64::new(0));
    let last_emit_instant = Arc::new(Mutex::new(std::time::Instant::now()));

    if supports_range && total_size >= 512 * 1024 {
        let num_segments: u64 = if total_size > 12 * 1024 * 1024 {
            6
        } else if total_size > 2 * 1024 * 1024 {
            4
        } else {
            3
        };

        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(part_path)
            .map_err(|e| format!("No se pudo crear archivo temporal: {}", e))?;
        file.set_len(total_size)
            .map_err(|e| format!("No se pudo preasignar espacio para descarga: {}", e))?;

        let shared_file = Arc::new(Mutex::new(file));
        let segment_size = total_size.div_ceil(num_segments);
        let mut handles = Vec::with_capacity(num_segments as usize);

        for seg_idx in 0..num_segments {
            let seg_start = seg_idx * segment_size;
            let seg_end = ((seg_idx + 1) * segment_size - 1).min(total_size - 1);
            let client = client.clone();
            let url = url.to_string();
            let shared_file = shared_file.clone();
            let downloaded_atomic = downloaded_atomic.clone();
            let last_emit_instant = last_emit_instant.clone();
            let progress_app = progress_target.map(|(a, id)| (a.clone(), id.to_string()));

            handles.push(tokio::spawn(async move {
                let mut downloaded_in_seg: u64 = 0;
                let seg_len = seg_end - seg_start + 1;
                let mut attempts = 0;

                while downloaded_in_seg < seg_len {
                    if attempts >= 4 {
                        return Err("Segmento fallido tras múltiples reintentos".to_string());
                    }

                    let req_start = seg_start + downloaded_in_seg;
                    let req_end = seg_end;

                    let res = match client
                        .get(&url)
                        .header("Range", format!("bytes={}-{}", req_start, req_end))
                        .header("Referer", "https://music.youtube.com/")
                        .send()
                        .await
                    {
                        Ok(r) if r.status().is_success() => r,
                        _ => {
                            attempts += 1;
                            tokio::time::sleep(std::time::Duration::from_millis(350 * attempts))
                                .await;
                            continue;
                        }
                    };

                    let mut stream = res.bytes_stream();
                    let mut stream_err = false;

                    while let Some(chunk_res) = stream.next().await {
                        match chunk_res {
                            Ok(chunk) => {
                                let chunk_len = chunk.len() as u64;
                                let write_offset = req_start + downloaded_in_seg;

                                {
                                    let mut f = match shared_file.lock() {
                                        Ok(guard) => guard,
                                        Err(_) => {
                                            return Err("Fallo bloqueando archivo para escritura"
                                                .to_string())
                                        }
                                    };
                                    if f.seek(std::io::SeekFrom::Start(write_offset)).is_err()
                                        || f.write_all(chunk.as_ref()).is_err()
                                    {
                                        return Err(
                                            "Error escribiendo segmento en disco".to_string()
                                        );
                                    }
                                }

                                downloaded_in_seg += chunk_len;
                                let total_dl = downloaded_atomic
                                    .fetch_add(chunk_len, Ordering::Relaxed)
                                    + chunk_len;

                                if let Some((ref app_h, ref tid)) = progress_app {
                                    let should_emit = last_emit_instant
                                        .lock()
                                        .map(|mut last| {
                                            if last.elapsed()
                                                >= std::time::Duration::from_millis(80)
                                            {
                                                *last = std::time::Instant::now();
                                                true
                                            } else {
                                                false
                                            }
                                        })
                                        .unwrap_or(false);

                                    if should_emit {
                                        let pct = ((total_dl as f64 / total_size as f64) * 100.0)
                                            .min(99.0);
                                        let _ = app_h.emit(
                                            "download-progress",
                                            DownloadProgress {
                                                track_id: tid.clone(),
                                                progress: pct,
                                            },
                                        );
                                    }
                                }
                            }
                            Err(_) => {
                                stream_err = true;
                                break;
                            }
                        }
                    }

                    if stream_err {
                        attempts += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(350 * attempts)).await;
                    }
                }
                Ok(())
            }));
        }

        for handle in handles {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let _ = std::fs::remove_file(part_path);
                    return Err(e);
                }
                Err(e) => {
                    let _ = std::fs::remove_file(part_path);
                    return Err(format!("Descarga de segmento interrumpida: {}", e));
                }
            }
        }

        if let Ok(mut f) = shared_file.lock() {
            let _ = f.flush();
        };
    } else {
        let mut file = std::io::BufWriter::with_capacity(
            256 * 1024,
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(part_path)
                .map_err(|e| format!("No se pudo crear archivo temporal: {}", e))?,
        );

        let res = match immediate_stream {
            Some(r) => r,
            None => client
                .get(url)
                .header("Referer", "https://music.youtube.com/")
                .send()
                .await
                .map_err(|e| format!("Error en petición de audio: {}", e))?,
        };

        let stream_total = if total_size > 0 {
            total_size
        } else {
            res.content_length().unwrap_or(0)
        };

        let mut stream = res.bytes_stream();
        let mut total_dl: u64 = 0;

        while let Some(chunk_res) = stream.next().await {
            match chunk_res {
                Ok(chunk) => {
                    if let Err(e) = file.write_all(chunk.as_ref()) {
                        let _ = std::fs::remove_file(part_path);
                        return Err(format!("Error escribiendo datos: {}", e));
                    }
                    total_dl += chunk.len() as u64;

                    if let Some((app_h, tid)) = progress_target {
                        let should_emit = last_emit_instant
                            .lock()
                            .map(|mut last| {
                                if last.elapsed() >= std::time::Duration::from_millis(80) {
                                    *last = std::time::Instant::now();
                                    true
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false);

                        if should_emit && stream_total > 0 {
                            let pct = ((total_dl as f64 / stream_total as f64) * 100.0).min(99.0);
                            let _ = app_h.emit(
                                "download-progress",
                                DownloadProgress {
                                    track_id: tid.to_string(),
                                    progress: pct,
                                },
                            );
                        }
                    }
                }
                Err(e) => {
                    let _ = std::fs::remove_file(part_path);
                    return Err(format!("Interrupción en stream de descarga: {}", e));
                }
            }
        }

        file.flush()
            .map_err(|e| format!("Error al sincronizar archivo en disco: {}", e))?;
    }

    let metadata = std::fs::metadata(part_path)
        .map_err(|e| format!("Fallo al validar metadatos del archivo: {}", e))?;
    if metadata.len() < 1024 || (total_size > 0 && metadata.len() != total_size) {
        let _ = std::fs::remove_file(part_path);
        return Err("Descarga inválida: El archivo final está corrupto o incompleto".to_string());
    }

    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackageTrackInput {
    id: String,
    title: String,
    artist: String,
    primary_artist: Option<String>,
    existing_path: Option<String>,
    folder: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PackageResult {
    zip_path: String,
    total_tracks: usize,
    reused_count: usize,
    downloaded_count: usize,
    failed_tracks: Vec<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PackageProgress {
    phase: String,
    completed: usize,
    total: usize,
    reused_count: usize,
    downloaded_count: usize,
    failed_count: usize,
    current_title: String,
}

fn resolve_track_clean_artist(track: &PackageTrackInput) -> String {
    if let Some(ref pa) = track.primary_artist {
        let trimmed = pa.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("desconocido") {
            return sanitize_for_path(trimmed);
        }
    }
    extract_primary_artist(&track.artist, &track.title)
}

fn build_capi_audio_index(
    capi_dir: &std::path::Path,
) -> std::collections::HashMap<String, PathBuf> {
    let mut index = std::collections::HashMap::new();
    if !capi_dir.exists() {
        return index;
    }
    let mut files = Vec::new();
    collect_all_audio_files_recursive(capi_dir, 0, 3, &mut files);
    for path in files {
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            let norm = normalize_for_loose_match(stem);
            if !norm.is_empty() {
                index.entry(norm).or_insert(path);
            }
        }
    }
    index
}

fn resolve_existing_audio_path_with_index(
    capi_dir: &std::path::Path,
    index: &std::collections::HashMap<String, PathBuf>,
    track: &PackageTrackInput,
) -> Option<PathBuf> {
    if let Some(ref existing) = track.existing_path {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            let clean_existing = trimmed.strip_prefix("file://").unwrap_or(trimmed);
            let p = PathBuf::from(clean_existing);
            if p.is_file()
                && std::fs::metadata(&p)
                    .map(|m| m.len() > 1024)
                    .unwrap_or(false)
            {
                return Some(p);
            }
        }
    }

    if track.id.starts_with("file://") || track.id.starts_with('/') {
        let raw = track.id.strip_prefix("file://").unwrap_or(&track.id);
        let p = PathBuf::from(raw);
        if p.is_file()
            && std::fs::metadata(&p)
                .map(|m| m.len() > 1024)
                .unwrap_or(false)
        {
            return Some(p);
        }
    }

    if !capi_dir.exists() {
        return None;
    }

    let clean_artist = resolve_track_clean_artist(track);
    let clean_title = sanitize_for_path(&track.title);
    let artist_dir = capi_dir.join(&clean_artist);
    let base = format!("{} - {}", clean_artist, clean_title);

    for ext in ["m4a", "webm", "mp3", "opus", "flac", "ogg", "aac", "wav"] {
        let candidate = artist_dir.join(format!("{}.{}", base, ext));
        if candidate.is_file()
            && std::fs::metadata(&candidate)
                .map(|m| m.len() > 1024)
                .unwrap_or(false)
        {
            return Some(candidate);
        }
    }

    let norm_stem = normalize_for_loose_match(&base);
    if let Some(found) = index.get(&norm_stem) {
        if found.is_file()
            && std::fs::metadata(found)
                .map(|m| m.len() > 1024)
                .unwrap_or(false)
        {
            return Some(found.clone());
        }
    }

    None
}

#[cfg(test)]
fn resolve_existing_audio_path(
    capi_dir: &std::path::Path,
    track: &PackageTrackInput,
) -> Option<PathBuf> {
    let index = build_capi_audio_index(capi_dir);
    resolve_existing_audio_path_with_index(capi_dir, &index, track)
}

fn unique_zip_dest_path(dir: &std::path::Path, base_name: &str) -> PathBuf {
    let clean_base = sanitize_for_path(base_name);
    let stem = if clean_base.is_empty() {
        "Capi_Paquete".to_string()
    } else {
        clean_base
    };
    let first = dir.join(format!("{}.zip", stem));
    if !first.exists() {
        return first;
    }
    for i in 1..1000 {
        let candidate = dir.join(format!("{} ({}).zip", stem, i));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{}-{}.zip", stem, uuid::Uuid::new_v4()))
}

fn compute_file_crc32_and_size(path: &std::path::Path) -> Result<(u32, u32), String> {
    let mut src =
        File::open(path).map_err(|e| format!("No se pudo abrir '{}': {}", path.display(), e))?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| format!("Error leyendo '{}': {}", path.display(), e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let size_u32 = u32::try_from(total).map_err(|_| {
        format!(
            "El archivo '{}' excede 4 GiB para ZIP estándar",
            path.display()
        )
    })?;
    Ok((hasher.finalize(), size_u32))
}

fn write_stored_zip_with_progress<F>(
    zip_path: &std::path::Path,
    entries: &[(String, PathBuf)],
    mut on_entry: F,
) -> Result<(), String>
where
    F: FnMut(usize, usize, &str),
{
    struct PreparedEntry {
        name_bytes: Vec<u8>,
        src_path: PathBuf,
        crc32: u32,
        size: u32,
    }
    struct CentralRecord {
        name_bytes: Vec<u8>,
        crc32: u32,
        size: u32,
        local_header_offset: u32,
    }

    // 1. Calcular CRC32 por hardware en paralelo una sola vez por ruta única
    let mut unique_paths: Vec<PathBuf> = Vec::new();
    let mut path_to_idx: std::collections::HashMap<PathBuf, usize> =
        std::collections::HashMap::new();
    for (_, src_path) in entries {
        if !path_to_idx.contains_key(src_path) {
            let idx = unique_paths.len();
            path_to_idx.insert(src_path.clone(), idx);
            unique_paths.push(src_path.clone());
        }
    }

    let worker_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, unique_paths.len().max(1));
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let mut crc_results: Vec<Option<Result<(u32, u32), String>>> =
        (0..unique_paths.len()).map(|_| None).collect();
    let results_mutex = Mutex::new(&mut crc_results);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= unique_paths.len() {
                    break;
                }
                let res = compute_file_crc32_and_size(&unique_paths[idx]);
                if let Ok(mut guard) = results_mutex.lock() {
                    guard[idx] = Some(res);
                }
            });
        }
    });

    let mut unique_meta: Vec<(u32, u32)> = Vec::with_capacity(unique_paths.len());
    for res_opt in crc_results.iter_mut() {
        let pair = res_opt
            .take()
            .unwrap_or_else(|| Err("Error interno calculando CRC32".to_string()))?;
        unique_meta.push(pair);
    }

    let mut prepared: Vec<PreparedEntry> = Vec::with_capacity(entries.len());
    for (entry_name, src_path) in entries {
        let u_idx = path_to_idx[src_path];
        let (crc32, size) = unique_meta[u_idx];
        let name_bytes = entry_name.as_bytes().to_vec();
        if name_bytes.len() > u16::MAX as usize {
            return Err("Nombre de archivo demasiado largo para ZIP".to_string());
        }
        prepared.push(PreparedEntry {
            name_bytes,
            src_path: src_path.clone(),
            crc32,
            size,
        });
    }

    // 2. Escribir todo el archivo ZIP secuencialmente en una sola pasada con buffer de 4 MiB
    let raw_file =
        File::create(zip_path).map_err(|e| format!("No se pudo crear el archivo ZIP: {}", e))?;
    let mut writer = std::io::BufWriter::with_capacity(4 * 1024 * 1024, raw_file);
    let mut central_records: Vec<CentralRecord> = Vec::with_capacity(prepared.len());
    let mut current_offset: u64 = 0;
    let mut copy_buf = vec![0u8; 1024 * 1024];
    let total_entries = prepared.len();

    for (idx, entry) in prepared.into_iter().enumerate() {
        let name_len = entry.name_bytes.len() as u16;
        let local_offset_u32 = u32::try_from(current_offset)
            .map_err(|_| "El archivo ZIP excede el límite de 4 GiB".to_string())?;

        let mut local_header = [0u8; 30];
        local_header[0..4].copy_from_slice(&0x04034b50u32.to_le_bytes());
        local_header[4..6].copy_from_slice(&20u16.to_le_bytes());
        local_header[6..8].copy_from_slice(&0x0800u16.to_le_bytes()); // UTF-8
        local_header[8..10].copy_from_slice(&0u16.to_le_bytes()); // STORE
        local_header[10..12].copy_from_slice(&0u16.to_le_bytes());
        local_header[12..14].copy_from_slice(&0x5421u16.to_le_bytes());
        local_header[14..18].copy_from_slice(&entry.crc32.to_le_bytes());
        local_header[18..22].copy_from_slice(&entry.size.to_le_bytes());
        local_header[22..26].copy_from_slice(&entry.size.to_le_bytes());
        local_header[26..28].copy_from_slice(&name_len.to_le_bytes());
        local_header[28..30].copy_from_slice(&0u16.to_le_bytes());

        writer
            .write_all(&local_header)
            .and_then(|_| writer.write_all(&entry.name_bytes))
            .map_err(|e| format!("Error escribiendo cabecera ZIP: {}", e))?;

        let mut src = File::open(&entry.src_path)
            .map_err(|e| format!("No se pudo abrir '{}': {}", entry.src_path.display(), e))?;
        let mut written_bytes: u64 = 0;
        loop {
            let n = src
                .read(&mut copy_buf)
                .map_err(|e| format!("Error leyendo '{}': {}", entry.src_path.display(), e))?;
            if n == 0 {
                break;
            }
            writer
                .write_all(&copy_buf[..n])
                .map_err(|e| format!("Error escribiendo en ZIP: {}", e))?;
            written_bytes += n as u64;
        }

        current_offset += 30 + (entry.name_bytes.len() as u64) + written_bytes;
        let entry_label = String::from_utf8_lossy(&entry.name_bytes).to_string();
        central_records.push(CentralRecord {
            name_bytes: entry.name_bytes,
            crc32: entry.crc32,
            size: entry.size,
            local_header_offset: local_offset_u32,
        });
        on_entry(idx + 1, total_entries, &entry_label);
    }

    let cd_start = current_offset;
    let mut cd_size: u64 = 0;
    for rec in &central_records {
        let name_len = rec.name_bytes.len() as u16;
        let mut cd = [0u8; 46];
        cd[0..4].copy_from_slice(&0x02014b50u32.to_le_bytes());
        cd[4..6].copy_from_slice(&20u16.to_le_bytes());
        cd[6..8].copy_from_slice(&20u16.to_le_bytes());
        cd[8..10].copy_from_slice(&0x0800u16.to_le_bytes());
        cd[10..12].copy_from_slice(&0u16.to_le_bytes());
        cd[12..14].copy_from_slice(&0u16.to_le_bytes());
        cd[14..16].copy_from_slice(&0x5421u16.to_le_bytes());
        cd[16..20].copy_from_slice(&rec.crc32.to_le_bytes());
        cd[20..24].copy_from_slice(&rec.size.to_le_bytes());
        cd[24..28].copy_from_slice(&rec.size.to_le_bytes());
        cd[28..30].copy_from_slice(&name_len.to_le_bytes());
        cd[42..46].copy_from_slice(&rec.local_header_offset.to_le_bytes());

        writer
            .write_all(&cd)
            .and_then(|_| writer.write_all(&rec.name_bytes))
            .map_err(|e| format!("Error escribiendo directorio central ZIP: {}", e))?;
        cd_size += 46 + rec.name_bytes.len() as u64;
    }

    let count_u16 = u16::try_from(central_records.len())
        .map_err(|_| "Demasiados archivos para ZIP estándar".to_string())?;
    let cd_size_u32 = u32::try_from(cd_size)
        .map_err(|_| "Directorio central ZIP demasiado grande".to_string())?;
    let cd_offset_u32 =
        u32::try_from(cd_start).map_err(|_| "Offset de directorio ZIP excede 4 GiB".to_string())?;

    let mut eocd = [0u8; 22];
    eocd[0..4].copy_from_slice(&0x06054b50u32.to_le_bytes());
    eocd[8..10].copy_from_slice(&count_u16.to_le_bytes());
    eocd[10..12].copy_from_slice(&count_u16.to_le_bytes());
    eocd[12..16].copy_from_slice(&cd_size_u32.to_le_bytes());
    eocd[16..20].copy_from_slice(&cd_offset_u32.to_le_bytes());

    writer
        .write_all(&eocd)
        .and_then(|_| writer.flush())
        .map_err(|e| format!("Error finalizando archivo ZIP: {}", e))?;

    Ok(())
}

#[cfg(test)]
fn write_stored_zip(
    zip_path: &std::path::Path,
    entries: &[(String, PathBuf)],
) -> Result<(), String> {
    write_stored_zip_with_progress(zip_path, entries, |_, _, _| {})
}

async fn download_track_for_package(
    engine: &Engine,
    client: &reqwest::Client,
    track_id: &str,
    temp_dir: &std::path::Path,
    idx: usize,
) -> Result<PathBuf, String> {
    let mut last_err = String::new();
    for attempt in 0..3 {
        let stream_res = if attempt == 0 {
            engine.stream(track_id).await
        } else {
            engine.stream_fresh(track_id).await
        };

        let stream_info = match stream_res {
            Ok(s) => s,
            Err(e) => {
                last_err = format!("Error resolviendo stream: {}", e);
                tokio::time::sleep(std::time::Duration::from_millis(350 * (attempt as u64 + 1)))
                    .await;
                continue;
            }
        };

        let url = stream_info.url;
        let ext = if url.contains("mime=audio%2Fmp4")
            || url.contains("mime=audio/mp4")
            || url.contains("mime=audio%2Fm4a")
            || stream_info.mime.contains("mp4")
        {
            "m4a"
        } else {
            "webm"
        };

        let part_path = temp_dir.join(format!(
            "track_{}_{}.part",
            idx,
            sanitize_for_path(track_id)
        ));
        let final_path = temp_dir.join(format!(
            "track_{}_{}.{}",
            idx,
            sanitize_for_path(track_id),
            ext
        ));

        match fast_download_url_to_part(client, &url, &part_path, None).await {
            Ok(()) => {
                std::fs::rename(&part_path, &final_path)
                    .map_err(|e| format!("Error moviendo temporal: {}", e))?;
                return Ok(final_path);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&part_path);
                last_err = e;
                tokio::time::sleep(std::time::Duration::from_millis(400 * (attempt as u64 + 1)))
                    .await;
            }
        }
    }
    Err(last_err)
}

#[tauri::command]
async fn empaquetar_canciones(
    app: tauri::AppHandle,
    engine: tauri::State<'_, Arc<Engine>>,
    tracks: Vec<PackageTrackInput>,
    package_name: String,
) -> Result<PackageResult, String> {
    if tracks.is_empty() {
        return Err("No hay canciones para empaquetar.".to_string());
    }

    let app_data = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("No se pudo resolver el directorio de la app: {}", e))?;
    let capi_dir = app_data.join("Capi");

    let downloads_dir = app
        .path()
        .download_dir()
        .or_else(|_| app.path().home_dir().map(|h| h.join("Downloads")))
        .unwrap_or_else(|_| app_data.clone());
    if !downloads_dir.exists() {
        std::fs::create_dir_all(&downloads_dir)
            .map_err(|e| format!("No se pudo crear la carpeta de Descargas: {}", e))?;
    }

    let total_tracks = tracks.len();
    let _ = app.emit(
        "package-progress",
        PackageProgress {
            phase: "resolving".to_string(),
            completed: 0,
            total: total_tracks,
            reused_count: 0,
            downloaded_count: 0,
            failed_count: 0,
            current_title: "Analizando archivos locales...".to_string(),
        },
    );

    let temp_dir = std::env::temp_dir().join(format!("capi-pkg-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("No se pudo crear directorio temporal: {}", e))?;

    // Indexar el directorio de descargas de la app una sola vez
    let capi_dir_clone = capi_dir.clone();
    let audio_index = tokio::task::spawn_blocking(move || build_capi_audio_index(&capi_dir_clone))
        .await
        .unwrap_or_default();

    struct RequestedEntry {
        folder: Option<String>,
        display_stem: String,
        track_id: String,
        title: String,
    }

    let mut requested_entries: Vec<RequestedEntry> = Vec::with_capacity(total_tracks);
    let mut unique_ready_map: std::collections::HashMap<String, PathBuf> =
        std::collections::HashMap::new();
    let mut unique_missing: Vec<(usize, PackageTrackInput)> = Vec::new();
    let mut seen_unique_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (idx, trk) in tracks.into_iter().enumerate() {
        let clean_artist = resolve_track_clean_artist(&trk);
        let clean_title = sanitize_for_path(&trk.title);
        let display_stem = format!("{} - {}", clean_artist, clean_title);
        let folder = trk
            .folder
            .as_deref()
            .map(sanitize_for_path)
            .filter(|f| !f.is_empty());

        requested_entries.push(RequestedEntry {
            folder,
            display_stem,
            track_id: trk.id.clone(),
            title: trk.title.clone(),
        });

        if seen_unique_ids.insert(trk.id.clone()) {
            if let Some(existing_path) =
                resolve_existing_audio_path_with_index(&capi_dir, &audio_index, &trk)
            {
                unique_ready_map.insert(trk.id.clone(), existing_path);
            } else {
                unique_missing.push((idx, trk));
            }
        }
    }

    let unique_total = seen_unique_ids.len();
    let reused_count = unique_ready_map.len();
    let reused_atomic = Arc::new(AtomicU64::new(reused_count as u64));
    let downloaded_atomic = Arc::new(AtomicU64::new(0));
    let failed_atomic = Arc::new(AtomicU64::new(0));

    let _ = app.emit(
        "package-progress",
        PackageProgress {
            phase: if unique_missing.is_empty() {
                "zipping".to_string()
            } else {
                "downloading".to_string()
            },
            completed: reused_count,
            total: unique_total,
            reused_count,
            downloaded_count: 0,
            failed_count: 0,
            current_title: unique_missing
                .first()
                .map(|(_, t)| t.title.clone())
                .unwrap_or_else(|| "Preparando archivo ZIP...".to_string()),
        },
    );

    // FASE 1: Descargar en paralelo las canciones únicas faltantes usando multi-segmento HTTP Range
    let mut downloaded_map: std::collections::HashMap<String, PathBuf> =
        std::collections::HashMap::new();
    let mut failed_by_id: std::collections::HashSet<String> = std::collections::HashSet::new();

    if !unique_missing.is_empty() {
        let client = build_fast_download_client()?;
        let track_concurrency = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(4, 8);
        let semaphore = Arc::new(tokio::sync::Semaphore::new(track_concurrency));
        let engine_arc = engine.inner().clone();

        let tasks = unique_missing.into_iter().map(|(idx, trk)| {
            let app_h = app.clone();
            let eng = engine_arc.clone();
            let cli = client.clone();
            let tmp = temp_dir.clone();
            let sem = semaphore.clone();
            let r_cnt = reused_atomic.clone();
            let d_cnt = downloaded_atomic.clone();
            let f_cnt = failed_atomic.clone();
            async move {
                let res = match sem.acquire().await {
                    Ok(_permit) => download_track_for_package(&eng, &cli, &trk.id, &tmp, idx).await,
                    Err(e) => Err(format!("Error de concurrencia: {}", e)),
                };

                match &res {
                    Ok(_) => {
                        d_cnt.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        f_cnt.fetch_add(1, Ordering::Relaxed);
                    }
                }

                let rc = r_cnt.load(Ordering::Relaxed) as usize;
                let dc = d_cnt.load(Ordering::Relaxed) as usize;
                let fc = f_cnt.load(Ordering::Relaxed) as usize;
                let _ = app_h.emit(
                    "package-progress",
                    PackageProgress {
                        phase: "downloading".to_string(),
                        completed: rc + dc + fc,
                        total: unique_total,
                        reused_count: rc,
                        downloaded_count: dc,
                        failed_count: fc,
                        current_title: trk.title.clone(),
                    },
                );

                (trk.id, trk.title, res)
            }
        });

        let outcomes = futures_util::future::join_all(tasks).await;
        for (track_id, title, res) in outcomes {
            match res {
                Ok(path) => {
                    downloaded_map.insert(track_id, path);
                }
                Err(err) => {
                    eprintln!("[Empaquetar] Falló para '{}': {}", title, err);
                    failed_by_id.insert(track_id);
                }
            }
        }
    }

    let downloaded_count = downloaded_map.len();
    let mut zip_entries: Vec<(String, PathBuf)> = Vec::with_capacity(requested_entries.len());
    let mut used_names = std::collections::HashSet::new();
    let mut failed_tracks: Vec<String> = Vec::new();

    for req in requested_entries {
        let path_opt = unique_ready_map
            .get(&req.track_id)
            .or_else(|| downloaded_map.get(&req.track_id));

        if let Some(path) = path_opt {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("m4a");
            let base_entry = match &req.folder {
                Some(f) => format!("{}/{}", f, req.display_stem),
                None => req.display_stem.clone(),
            };
            let mut entry_name = format!("{}.{}", base_entry, ext);
            let mut suffix = 2usize;
            while !used_names.insert(entry_name.to_lowercase()) {
                entry_name = format!("{} ({}).{}", base_entry, suffix, ext);
                suffix += 1;
            }
            zip_entries.push((entry_name, path.clone()));
        } else if failed_by_id.contains(&req.track_id) {
            failed_tracks.push(req.title);
        }
    }

    if zip_entries.is_empty() {
        let _ = tokio::fs::remove_dir_all(&temp_dir).await;
        return Err("No se pudo obtener ningún archivo de audio para empaquetar.".to_string());
    }

    // FASE 2: Empaquetar todos los archivos en .zip aprovechando todos los núcleos de CPU
    let zip_total = zip_entries.len();
    let failed_count = failed_tracks.len();
    let _ = app.emit(
        "package-progress",
        PackageProgress {
            phase: "zipping".to_string(),
            completed: 0,
            total: zip_total,
            reused_count,
            downloaded_count,
            failed_count,
            current_title: "Calculando CRC32 y creando ZIP...".to_string(),
        },
    );

    let final_zip_path = unique_zip_dest_path(&downloads_dir, &package_name);
    let part_zip_path = downloads_dir.join(format!(
        ".{}.part",
        final_zip_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("capi-package.zip")
    ));

    let app_zip = app.clone();
    let write_res = tokio::task::spawn_blocking({
        let part = part_zip_path.clone();
        move || {
            write_stored_zip_with_progress(&part, &zip_entries, |done, tot, label| {
                let _ = app_zip.emit(
                    "package-progress",
                    PackageProgress {
                        phase: "zipping".to_string(),
                        completed: done,
                        total: tot,
                        reused_count,
                        downloaded_count,
                        failed_count,
                        current_title: label.to_string(),
                    },
                );
            })
        }
    })
    .await
    .map_err(|e| format!("Error interno al crear ZIP: {}", e))?;

    let _ = tokio::fs::remove_dir_all(&temp_dir).await;

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&part_zip_path);
        return Err(e);
    }

    std::fs::rename(&part_zip_path, &final_zip_path)
        .map_err(|e| format!("Error al guardar el archivo ZIP final: {}", e))?;

    let zip_path_str = final_zip_path
        .to_str()
        .ok_or_else(|| "No se pudo convertir la ruta del ZIP a texto.".to_string())?
        .to_string();

    let _ = app.emit(
        "package-progress",
        PackageProgress {
            phase: "done".to_string(),
            completed: zip_total,
            total: zip_total,
            reused_count,
            downloaded_count,
            failed_count,
            current_title: final_zip_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("paquete.zip")
                .to_string(),
        },
    );

    Ok(PackageResult {
        zip_path: zip_path_str,
        total_tracks,
        reused_count,
        downloaded_count,
        failed_tracks,
    })
}

#[tauri::command]
async fn borrar_cancion(app: tauri::AppHandle, path: String) -> Result<(), String> {
    let app_data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let capi_dir = app_data.join("Capi");
    let canonical_capi_dir = capi_dir.canonicalize().unwrap_or(capi_dir);

    let target = std::path::Path::new(&path);
    if !target.exists() {
        return Ok(());
    }
    let canonical_target = target
        .canonicalize()
        .map_err(|e| format!("Ruta inválida: {}", e))?;

    if !canonical_target.starts_with(&canonical_capi_dir) {
        return Err(
            "No está permitido borrar archivos fuera del directorio de descargas de Capi"
                .to_string(),
        );
    }

    if canonical_target.is_file() {
        tokio::fs::remove_file(&canonical_target)
            .await
            .map_err(|e| format!("No se pudo borrar el archivo: {}", e))?;

        // Si la carpeta del artista quedó vacía, limpiarla
        if let Some(parent) = canonical_target.parent() {
            if parent != canonical_capi_dir && parent.starts_with(&canonical_capi_dir) {
                if let Ok(mut entries) = tokio::fs::read_dir(parent).await {
                    if entries.next_entry().await.ok().flatten().is_none() {
                        let _ = tokio::fs::remove_dir(parent).await;
                    }
                }
            }
        }
    }
    Ok(())
}

#[tauri::command]
async fn obtener_home(
    engine: tauri::State<'_, Arc<Engine>>,
    continuation: Option<String>,
) -> Result<String, String> {
    let _ = continuation;
    let home = engine.home().await.map_err(|e| e.to_string())?;
    serde_json::to_string(&home).map_err(|e| e.to_string())
}

#[tauri::command]
async fn obtener_artista(
    engine: tauri::State<'_, Arc<Engine>>,
    id: String,
) -> Result<String, String> {
    let artist = engine.artist(&id).await.map_err(|e| e.to_string())?;
    serde_json::to_string(&artist).map_err(|e| e.to_string())
}

#[tauri::command]
async fn obtener_explorar(engine: tauri::State<'_, Arc<Engine>>) -> Result<String, String> {
    let explore = engine.explore().await.map_err(|e| e.to_string())?;
    serde_json::to_string(&explore).map_err(|e| e.to_string())
}

#[tauri::command]
async fn obtener_letras(
    engine: tauri::State<'_, Arc<Engine>>,
    id: String,
    artist: String,
    title: String,
    album: Option<String>,
    duration: i32,
    provider: Option<String>,
) -> Result<String, String> {
    let _ = album;
    let duration = u32::try_from(duration).unwrap_or(0);
    let lyrics = engine
        .lyrics(&id, &artist, &title, duration, provider.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_string(&lyrics).map_err(|e| e.to_string())
}

#[tauri::command]
async fn obtener_nuevos_lanzamientos(
    engine: tauri::State<'_, Arc<Engine>>,
) -> Result<String, String> {
    let releases = engine.new_releases().await.map_err(|e| e.to_string())?;
    serde_json::to_string(&releases).map_err(|e| e.to_string())
}

#[tauri::command]
async fn obtener_sugerencias(
    engine: tauri::State<'_, Arc<Engine>>,
    query: String,
) -> Result<String, String> {
    let suggestions = engine
        .suggestions(&query)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_string(&suggestions).map_err(|e| e.to_string())
}

#[tauri::command]
fn obtener_local_port(state: tauri::State<'_, LocalServerState>) -> LocalServerInfo {
    LocalServerInfo {
        port: state.port,
        token: state.token.clone(),
    }
}

fn parse_client_range(raw: Option<&str>) -> (u64, Option<u64>, String) {
    if let Some(line) = raw {
        let value = line
            .split_once(':')
            .map(|(_, v)| v.trim())
            .unwrap_or_else(|| line.trim());
        if let Some(spec) = value.to_lowercase().strip_prefix("bytes=") {
            let spec_trimmed = spec.trim();
            if let Some((start_s, end_s)) = spec_trimmed.split_once('-') {
                let start = start_s.trim().parse::<u64>().unwrap_or(0);
                let end = end_s.trim().parse::<u64>().ok();
                if let Some(e) = end {
                    if e < start {
                        return (0, None, "bytes=0-".to_string());
                    }
                    return (start, Some(e), format!("bytes={}-{}", start, e));
                }
                return (start, None, format!("bytes={}-", start));
            }
        }
    }
    (0, None, "bytes=0-".to_string())
}

fn has_valid_token_req(path_and_query: &str, request_text: &str, expected: &str) -> bool {
    for line in request_text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "x-capi-token" && val == expected {
                return true;
            }
            if key == "authorization" {
                if let Some(t) = val.strip_prefix("Bearer ") {
                    if t.trim() == expected {
                        return true;
                    }
                }
            }
        }
    }
    has_valid_token(path_and_query, expected)
}

fn has_valid_token(path_and_query: &str, expected: &str) -> bool {
    let Some((_, query)) = path_and_query.split_once('?') else {
        return false;
    };
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
        == Some(expected)
}

fn is_allowed_play_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    matches!(
        url.host_str(),
        Some(host)
            if host == "googlevideo.com" || host.ends_with(".googlevideo.com")
    )
}

pub(crate) fn is_allowed_image_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    matches!(
        url.host_str(),
        Some(host)
            if host == "ytimg.com"
                || host.ends_with(".ytimg.com")
                || host == "googleusercontent.com"
                || host.ends_with(".googleusercontent.com")
                || host == "ggpht.com"
                || host.ends_with(".ggpht.com")
    )
}

#[tauri::command]
fn obtener_info_sistema(app: tauri::AppHandle) -> String {
    let version = app.package_info().version.to_string();
    serde_json::json!({
        "app_version": version,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "daemon_pid": 0,
        "backend": "capi-engine (Rust)",
        "backend_version": capi_engine::VERSION
    })
    .to_string()
}

#[tauri::command]
async fn discord_connect(state: tauri::State<'_, DiscordState>) -> Result<bool, String> {
    let client_arc = state.client.clone();
    tokio::task::spawn_blocking(move || {
        let mut client_guard = client_arc.lock().map_err(|e| e.to_string())?;
        if client_guard.is_some() {
            return Ok(true);
        }
        let mut client = DiscordIpcClient::new("1249392288333889638").map_err(|e| e.to_string())?;
        client
            .connect()
            .map_err(|e| format!("Discord no está abierto: {}", e))?;
        *client_guard = Some(client);
        Ok(true)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn discord_update(
    state: tauri::State<'_, DiscordState>,
    title: String,
    artist: String,
    thumbnail: String,
    elapsed: i64,
    duration: i64,
    is_playing: bool,
) -> Result<(), String> {
    let client_arc = state.client.clone();
    tokio::task::spawn_blocking(move || {
        let mut client_guard = client_arc.lock().map_err(|e| e.to_string())?;
        if let Some(client) = client_guard.as_mut() {
            if !is_playing {
                if !title.is_empty() {
                    let mut assets = activity::Assets::new().large_text(&title);
                    if thumbnail.starts_with("http") {
                        assets = assets.large_image(&thumbnail);
                    } else {
                        assets = assets.large_image("logo");
                    }
                    let pause_state = format!("En pausa • {}", artist);
                    let act = activity::Activity::new()
                        .state(&pause_state)
                        .details(&title)
                        .assets(assets);
                    let _ = client.set_activity(act);
                } else {
                    let _ = client.clear_activity();
                }
                return Ok(());
            }

            let mut assets = activity::Assets::new().large_text(&title);

            if thumbnail.starts_with("http") {
                assets = assets.large_image(&thumbnail);
            } else {
                assets = assets.large_image("logo");
            }
            assets = assets.small_image("logo").small_text("Capi");

            let mut act = activity::Activity::new()
                .state(&artist)
                .details(&title)
                .assets(assets);

            if duration > 0 {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                let start = now - elapsed;
                let end = start + duration;
                let timestamps = activity::Timestamps::new().start(start).end(end);
                act = act.timestamps(timestamps);
            }

            let _ = client.set_activity(act);
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn discord_disconnect(state: tauri::State<'_, DiscordState>) -> Result<(), String> {
    let client_arc = state.client.clone();
    tokio::task::spawn_blocking(move || {
        let mut client_guard = client_arc.lock().map_err(|e| e.to_string())?;
        if let Some(mut client) = client_guard.take() {
            let _ = client.clear_activity();
            let _ = client.close();
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(serde::Serialize, Debug)]
struct LocalTrack {
    id: String,
    title: String,
    artist: String,
    thumbnail: String,
    duration: u32,
}

#[tauri::command]
fn seleccionar_carpeta() -> Option<String> {
    let result = rfd::FileDialog::new().pick_folder();
    result.map(|path| path.to_string_lossy().into_owned())
}

fn scan_audio_files_recursive(
    dir: &std::path::Path,
    depth: usize,
    max_depth: usize,
    tracks: &mut Vec<LocalTrack>,
) {
    if depth > max_depth {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan_audio_files_recursive(&path, depth + 1, max_depth, tracks);
            } else if path.is_file() {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    let ext_lower = ext.to_lowercase();
                    if ext_lower == "mp3"
                        || ext_lower == "wav"
                        || ext_lower == "m4a"
                        || ext_lower == "ogg"
                        || ext_lower == "flac"
                        || ext_lower == "aac"
                        || ext_lower == "webm"
                        || ext_lower == "opus"
                    {
                        let file_name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("Audio Local")
                            .to_string();

                        let title = path
                            .file_stem()
                            .and_then(|n| n.to_str())
                            .unwrap_or(&file_name)
                            .to_string();

                        let artist = path
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .unwrap_or("Archivo Local")
                            .to_string();

                        let path_str = path.to_string_lossy().into_owned();
                        let id = format!("local://{}", path_str);

                        tracks.push(LocalTrack {
                            id,
                            title,
                            artist: if artist == "Capi" || artist.is_empty() {
                                "Archivo Local".to_string()
                            } else {
                                artist
                            },
                            thumbnail: "".to_string(),
                            duration: 0,
                        });
                    }
                }
            }
        }
    }
}

#[tauri::command]
fn listar_archivos_locales(
    ruta: String,
    roots: tauri::State<'_, LocalRoots>,
) -> Result<Vec<LocalTrack>, String> {
    let dir_path = std::path::Path::new(&ruta);
    if !dir_path.exists() || !dir_path.is_dir() {
        return Err("La ruta no existe o no es un directorio".to_string());
    }
    if let Ok(canonical) = dir_path.canonicalize() {
        let _ = roots.allow(&canonical);
    }

    let mut tracks = Vec::new();
    scan_audio_files_recursive(dir_path, 0, 15, &mut tracks);

    Ok(tracks)
}

#[tauri::command]
async fn consolidar_carpetas_descargas(
    app: tauri::AppHandle,
) -> Result<std::collections::HashMap<String, String>, String> {
    let music_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let capi_dir = music_dir.join("Capi");
    if !capi_dir.exists() || !capi_dir.is_dir() {
        return Ok(std::collections::HashMap::new());
    }

    let mut path_mappings = std::collections::HashMap::new();

    // 1. Mover archivos sueltos en la raíz de Capi a la carpeta de su artista correspondiente
    if let Ok(entries) = std::fs::read_dir(&capi_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    let ext_lower = ext.to_lowercase();
                    if matches!(
                        ext_lower.as_str(),
                        "mp3" | "m4a" | "webm" | "opus" | "wav" | "flac" | "ogg" | "aac"
                    ) {
                        let file_name = entry.file_name();
                        let file_name_str = file_name.to_string_lossy();
                        let primary = extract_primary_artist(&file_name_str, "");
                        let target_dir = if !primary.is_empty() && primary != "Desconocido" {
                            capi_dir.join(&primary)
                        } else {
                            capi_dir.join("Desconocido")
                        };
                        let _ = std::fs::create_dir_all(&target_dir);
                        let target_path = target_dir.join(&file_name);
                        let old_path_str = path.to_string_lossy().to_string();
                        if !target_path.exists() {
                            if std::fs::rename(&path, &target_path).is_ok() {
                                path_mappings.insert(
                                    old_path_str,
                                    target_path.to_string_lossy().to_string(),
                                );
                            }
                        } else {
                            path_mappings
                                .insert(old_path_str, target_path.to_string_lossy().to_string());
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                }
            }
        }
    }

    // 2. Indexar recursivamente todos los archivos de audio en Capi (hasta 15 niveles) para mapear rutas antiguas y nombres de archivo
    let mut all_files = Vec::new();
    collect_all_audio_files_recursive(&capi_dir, 0, 15, &mut all_files);

    for actual_path in all_files {
        if let Some(file_name) = actual_path.file_name() {
            let file_name_str = file_name.to_string_lossy().to_string();
            let actual_path_str = actual_path.to_string_lossy().to_string();

            // Mapear la ruta antigua al estilo raíz: Capi/Cancion.m4a -> Capi/.../Cancion.m4a
            let old_root_path = capi_dir.join(file_name).to_string_lossy().to_string();
            if old_root_path != actual_path_str {
                path_mappings.insert(old_root_path, actual_path_str.clone());
            }

            // Mapear también por nombre simple de archivo
            path_mappings.insert(file_name_str, actual_path_str);
        }
    }

    Ok(path_mappings)
}

#[tauri::command]
async fn abrir_carpeta_descargas(app: tauri::AppHandle) -> Result<(), String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("Capi");
    if !dir.exists() {
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    }
    open::that(&dir).map_err(|e| format!("No se pudo abrir: {}", e))
}

#[tauri::command]
async fn abrir_carpeta_sistema_descargas(app: tauri::AppHandle) -> Result<(), String> {
    let dir = app
        .path()
        .download_dir()
        .or_else(|_| app.path().home_dir().map(|h| h.join("Downloads")))
        .map_err(|e| format!("No se pudo resolver Descargas: {}", e))?;
    if !dir.exists() {
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    }
    open::that(&dir).map_err(|e| format!("No se pudo abrir Descargas: {}", e))
}

#[derive(Serialize)]
struct StorageInfo {
    app_size: u64,
    downloads_size: u64,
    cache_size: u64,
    free_space: u64,
}

fn dir_size(path: &PathBuf) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total += dir_size(&p);
            } else if let Ok(meta) = p.metadata() {
                total += meta.len();
            }
        }
    }
    total
}

#[tauri::command]
fn obtener_espacio_almacenamiento(app: tauri::AppHandle) -> Result<StorageInfo, String> {
    let app_data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let capi_dir = app_data.join("Capi");
    let cache_dir = capi_dir.join("cache");

    let downloads_size = if capi_dir.exists() {
        let mut total = dir_size(&capi_dir);
        if cache_dir.exists() {
            total -= dir_size(&cache_dir);
        }
        total
    } else {
        0
    };

    let cache_size = if cache_dir.exists() {
        dir_size(&cache_dir)
    } else {
        0
    };

    let app_size = std::env::current_exe()
        .ok()
        .and_then(|p| p.metadata().ok())
        .map(|m| m.len())
        .unwrap_or(0);

    let free_space = Some(
        capi_dir
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("/")),
    )
    .and_then(|p| fs2::available_space(&p).ok())
    .unwrap_or(0);

    Ok(StorageInfo {
        app_size,
        downloads_size,
        cache_size,
        free_space,
    })
}

#[tauri::command]
fn media_update_state(
    state: tauri::State<'_, Arc<Mutex<MediaState>>>,
    new_state: MediaState,
) -> Result<(), String> {
    let mut guard = state.lock().map_err(|e| e.to_string())?;
    *guard = new_state;
    Ok(())
}

#[tauri::command]
fn media_get_state(state: tauri::State<'_, Arc<Mutex<MediaState>>>) -> Result<MediaState, String> {
    let guard = state.lock().map_err(|e| e.to_string())?;
    Ok(guard.clone())
}

#[tauri::command]
async fn obtener_reproducciones(
    engine: tauri::State<'_, Arc<Engine>>,
    video_id: String,
) -> Result<String, String> {
    let info = engine
        .get_media_info(&video_id)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_string(&info).map_err(|e| e.to_string())
}

#[tauri::command]
async fn suscribirse_canal(
    engine: tauri::State<'_, Arc<Engine>>,
    channel_id: String,
    suscribir: bool,
) -> Result<bool, String> {
    engine
        .subscribe_channel(&channel_id, suscribir)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn crear_playlist_ytm(
    engine: tauri::State<'_, Arc<Engine>>,
    title: String,
) -> Result<String, String> {
    engine
        .create_ytm_playlist(&title)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn eliminar_playlist_ytm(
    engine: tauri::State<'_, Arc<Engine>>,
    playlist_id: String,
) -> Result<bool, String> {
    engine
        .delete_ytm_playlist(&playlist_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn agregar_cancion_playlist_ytm(
    engine: tauri::State<'_, Arc<Engine>>,
    playlist_id: String,
    video_id: String,
) -> Result<bool, String> {
    engine
        .add_to_ytm_playlist(&playlist_id, &video_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn like_cancion_ytm(
    engine: tauri::State<'_, Arc<Engine>>,
    video_id: String,
    like: bool,
) -> Result<bool, String> {
    engine
        .like_video(&video_id, like)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn obtener_estado_sesion_ytm(
    engine: tauri::State<'_, Arc<Engine>>,
) -> Result<String, String> {
    let state = engine.ytm_account_state().await;
    serde_json::to_string(&state).map_err(|e| e.to_string())
}

#[tauri::command]
async fn guardar_sesion_ytm(
    engine: tauri::State<'_, Arc<Engine>>,
    cookie: String,
    visitor_data: Option<String>,
    data_sync_id: Option<String>,
) -> Result<String, String> {
    let state = engine
        .save_ytm_session(cookie, visitor_data, data_sync_id)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_string(&state).map_err(|e| e.to_string())
}

#[tauri::command]
async fn cerrar_sesion_ytm(
    app: tauri::AppHandle,
    engine: tauri::State<'_, Arc<Engine>>,
) -> Result<(), String> {
    engine
        .clear_ytm_session()
        .await
        .map_err(|e| e.to_string())?;

    // Limpiar archivos de cookies de WebKit si existen para evitar recordar sesiones
    if let Ok(app_data) = app.path().app_data_dir() {
        let _ = std::fs::remove_file(app_data.join("cookies"));
        let _ = std::fs::remove_file(app_data.join("cookies.sqlite"));
    }

    Ok(())
}

#[tauri::command]
async fn sincronizar_ytm(engine: tauri::State<'_, Arc<Engine>>) -> Result<String, String> {
    let sync_data = engine.sync_ytm().await.map_err(|e| e.to_string())?;
    serde_json::to_string(&sync_data).map_err(|e| e.to_string())
}

#[tauri::command]
async fn abrir_login_ytm(
    app: tauri::AppHandle,
    engine: tauri::State<'_, Arc<Engine>>,
) -> Result<(), String> {
    // Si ya existe una ventana de login abierta y visible, traerla al frente
    for (label, win) in app.webview_windows() {
        if label.starts_with("login-ytm") {
            if win.is_visible().unwrap_or(false) {
                let _ = win.unminimize();
                let _ = win.set_focus();
                return Ok(());
            } else {
                let _ = win.destroy();
            }
        }
    }

    let win_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let win_label = format!("login-ytm-{}", win_id);

    let login_url =
        "https://accounts.google.com/ServiceLogin?continue=https%3A%2F%2Fmusic.youtube.com";
    let auth_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let auth_done_nav = auth_done.clone();
    let app_clone_nav = app.clone();
    let engine_clone_nav = engine.inner().clone();
    let rt_handle = tokio::runtime::Handle::current();
    let rt_handle_nav = rt_handle.clone();
    let win_label_nav = win_label.clone();
    let win_label_monitor = win_label.clone();

    let init_script = r#"
        (function() {
            function checkYtmAuth() {
                try {
                    if (window !== window.top) return;
                    if (window.__capi_auth_sent) return;
                    var h = window.location.hostname || "";
                    if (h === "music.youtube.com" || h === "www.youtube.com") {
                        var ck = document.cookie || "";
                        if (ck.indexOf("SAPISID") !== -1 || ck.indexOf("__Secure-3PAPISID") !== -1 || ck.indexOf("__Secure-1PAPISID") !== -1) {
                            window.__capi_auth_sent = true;
                            var vd = "";
                            var ds = "";
                            try {
                                if (window.yt && window.yt.config_) {
                                    vd = window.yt.config_.VISITOR_DATA || "";
                                    ds = window.yt.config_.DATASYNC_ID || "";
                                }
                                if (!vd && window.ytcfg && typeof window.ytcfg.get === 'function') {
                                    vd = window.ytcfg.get('VISITOR_DATA') || "";
                                    ds = window.ytcfg.get('DATASYNC_ID') || "";
                                }
                            } catch(e) {}
                            var payload = {
                                cookie: ck,
                                visitor_data: vd || null,
                                data_sync_id: ds || null
                            };
                            window.location.href = "https://capi.local/auth_success?payload=" + encodeURIComponent(JSON.stringify(payload));
                        }
                    }
                } catch(e) {}
            }
            setInterval(checkYtmAuth, 600);
            checkYtmAuth();
        })();
    "#;

    let _win = WebviewWindowBuilder::new(
        &app,
        &win_label,
        tauri::WebviewUrl::External(reqwest::Url::parse(login_url).map_err(|e| e.to_string())?),
    )
    .title("Iniciar sesión en YouTube Music - Capi")
    .inner_size(600.0, 750.0)
    .incognito(false)
    .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
    .initialization_script(init_script)
    .on_navigation(move |url| {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if url.host_str() == Some("capi.local") && url.path() == "/auth_success" {
                if let Some(payload_str) = url.query_pairs().find(|(k, _)| k == "payload").map(|(_, v)| v.into_owned()) {
                    if !auth_done_nav.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        let app_h = app_clone_nav.clone();
                        let eng = engine_clone_nav.clone();
                        let w_lbl = win_label_nav.clone();
                        rt_handle_nav.spawn(async move {
                            #[derive(serde::Deserialize)]
                            struct AuthPayload {
                                cookie: String,
                                visitor_data: Option<String>,
                                data_sync_id: Option<String>,
                            }
                            if let Ok(payload) = serde_json::from_str::<AuthPayload>(&payload_str) {
                                let mut cookie_map = std::collections::HashMap::new();
                                for part in payload.cookie.split(';') {
                                    if let Some((k, v)) = part.trim().split_once('=') {
                                        cookie_map.insert(k.trim().to_string(), v.trim().to_string());
                                    }
                                }
                                if let Some(w) = app_h.get_webview_window(&w_lbl) {
                                    if let Ok(native_cookies) = w.cookies() {
                                        for c in native_cookies {
                                            cookie_map.insert(c.name().to_string(), c.value().to_string());
                                        }
                                    }
                                }
                                let merged_cookie = cookie_map
                                    .into_iter()
                                    .map(|(k, v)| format!("{k}={v}"))
                                    .collect::<Vec<_>>()
                                    .join("; ");

                                match eng.save_ytm_session(merged_cookie, payload.visitor_data, payload.data_sync_id).await {
                                    Ok(account_state) => {
                                        let _ = app_h.emit("ytm-auth-result", serde_json::json!({
                                            "success": true,
                                            "name": account_state.name,
                                            "email": account_state.email
                                        }));
                                        // Sincronización automática inmediata en segundo plano (sin descargar música)
                                        if let Ok(sync_res) = eng.sync_ytm().await {
                                            let _ = app_h.emit("ytm-sync-completed", serde_json::to_value(&sync_res).unwrap_or_default());
                                        }
                                    }
                                    Err(err) => {
                                        let _ = app_h.emit("ytm-auth-result", serde_json::json!({
                                            "success": false,
                                            "cancelled": false,
                                            "message": format!("Error al guardar sesión: {}", err)
                                        }));
                                    }
                                }
                            }
                            if let Some(w) = app_h.get_webview_window(&w_lbl) {
                                let _ = w.destroy();
                            }
                        });
                    }
                }
                return false;
            }
            true
        }));
        result.unwrap_or(true)
    })
    .build()
    .map_err(|e| e.to_string())?;

    let app_clone = app.clone();
    let auth_done_monitor = auth_done.clone();

    // Tarea asíncrona para inyectar evaluación periódica y vigilar cierre
    tokio::spawn(async move {
        for _ in 0..300 {
            // Monitorear hasta 5 minutos
            tokio::time::sleep(tokio::time::Duration::from_millis(800)).await;

            if auth_done_monitor.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }

            let current_win = match app_clone.get_webview_window(&win_label_monitor) {
                Some(w) => w,
                None => {
                    // Ventana cerrada por el usuario antes de autenticarse
                    if !auth_done_monitor.load(std::sync::atomic::Ordering::SeqCst) {
                        let _ = app_clone.emit(
                            "ytm-auth-result",
                            serde_json::json!({
                                "success": false,
                                "cancelled": true,
                                "message": "Ventana de autenticación cerrada."
                            }),
                        );
                    }
                    break;
                }
            };

            // Inyectar script continuamente en caso de navegación SPA o redirección
            let _ = current_win.eval(init_script);
        }
    });

    Ok(())
}

#[tauri::command]
fn obtener_mcp_info() -> Result<mcp::McpInfo, String> {
    let port = mcp::get_mcp_port();
    Ok(mcp::McpInfo {
        enabled: port > 0,
        port,
        http_url: format!("http://127.0.0.1:{}/mcp", port),
        sse_url: format!("http://127.0.0.1:{}/sse", port),
        tools_count: mcp::get_tool_count(),
    })
}

#[tauri::command]
fn mcp_sync_snapshot(
    snapshot: mcp::McpSnapshot,
    state: tauri::State<'_, Arc<Mutex<mcp::McpSnapshot>>>,
) -> Result<(), String> {
    let mut guard = state
        .lock()
        .map_err(|_| "Error bloqueando snapshot MCP".to_string())?;
    *guard = snapshot;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--hidden"]),
        ))
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .setup(|app| {
            let handle = app.handle();

            if let Err(e) = (|| -> Result<(), String> {
                // Start localhost HTTP server for local music playback
                let app_data = handle
                    .path()
                    .app_data_dir()
                    .map_err(|e| format!("No se pudo resolver el directorio de datos: {}", e))?;
                let capi_dir = app_data.join("Capi");
                if !capi_dir.exists() {
                    std::fs::create_dir_all(&capi_dir)
                        .map_err(|e| format!("No se pudo crear el directorio de Capi: {}", e))?;
                }
                // Create cache directory
                let cache_dir = capi_dir.join("cache").join("audio");
                if !cache_dir.exists() {
                    std::fs::create_dir_all(&cache_dir)
                        .map_err(|e| format!("No se pudo crear el directorio de caché: {}", e))?;
                }

                // Motor Rust: se inicializa sin red ni tokens; el catálogo y
                // los streams se resuelven bajo demanda.
                let engine = Engine::new(capi_dir.join("engine"))
                    .map_err(|e| format!("No se pudo inicializar capi-engine: {e}"))?;
                let engine_arc = Arc::new(engine);
                app.manage(engine_arc.clone());

                let media_state = Arc::new(Mutex::new(MediaState::default()));
                let proxy_media_state = media_state.clone();
                let mcp_media_state = media_state.clone();
                app.manage(media_state);

                let mcp_snapshot_state = Arc::new(Mutex::new(mcp::McpSnapshot::default()));
                app.manage(mcp_snapshot_state.clone());

                // Iniciar servidor MCP interno para herramientas de IA
                let _ = mcp::start_mcp_server(
                    engine_arc.clone(),
                    mcp_media_state,
                    mcp_snapshot_state,
                    handle.clone(),
                    capi_dir.clone(),
                );

                let voice_state = voice::VoiceEngineState::new(&capi_dir);
                voice::prewarm_voice_engine(voice_state.clone());

                let token = std::env::var("CAPI_PROXY_TOKEN")
                    .ok()
                    .filter(|t| t.len() >= 16)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
                let local_roots = LocalRoots::default();
                let proxy_client = build_proxy_http_client()?;
                let local_port = start_local_server(
                    capi_dir.clone(),
                    handle.clone(),
                    proxy_media_state.clone(),
                    token.clone(),
                    local_roots.clone(),
                    proxy_client.clone(),
                )?;
                let cast_state = cast::CastServerState::new(
                    capi_dir,
                    local_port,
                    token.clone(),
                    handle.clone(),
                    proxy_media_state,
                    local_roots.clone(),
                    proxy_client,
                );
                app.manage(LocalServerState {
                    port: local_port,
                    token,
                });
                app.manage(cast_state);
                app.manage(local_roots);
                app.manage(DiscordState {
                    client: std::sync::Arc::new(Mutex::new(None)),
                });
                app.manage(voice_state);
                Ok(())
            })() {
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = std::fs::create_dir_all(
                        handle
                            .path()
                            .app_data_dir()
                            .map(|d| d.join("Capi").join("logs"))
                            .unwrap_or_default(),
                    );
                    if let Ok(log_path) = handle
                        .path()
                        .app_data_dir()
                        .map(|d| d.join("Capi").join("logs").join("crash.log"))
                    {
                        let _ = std::fs::write(&log_path, &e);
                    }
                    let dialog_msg = format!(
                        "No se pudo iniciar Capi:\n\n{}\n\nRevise el archivo de log en:\n{}",
                        e,
                        handle
                            .path()
                            .app_data_dir()
                            .map(|d| d
                                .join("Capi")
                                .join("logs")
                                .join("crash.log")
                                .display()
                                .to_string())
                            .unwrap_or_default()
                    );
                    rfd::MessageDialog::new()
                        .set_title("Capi - Error al iniciar")
                        .set_description(&dialog_msg)
                        .set_level(rfd::MessageLevel::Error)
                        .show();
                }
                return Err(e.into());
            }

            // ─── System Tray ────────────────────────────────────────
            if let Some(icon) = handle.default_window_icon() {
                if let Ok(show) =
                    MenuItem::with_id(handle, "show", "Mostrar ventana", true, None::<&str>)
                {
                    if let Ok(new_window) = MenuItem::with_id(
                        handle,
                        "new-window",
                        "Abrir otra ventana",
                        true,
                        None::<&str>,
                    ) {
                        if let Ok(quit) =
                            MenuItem::with_id(handle, "quit", "Salir", true, None::<&str>)
                        {
                            if let Ok(menu) = Menu::with_items(handle, &[&show, &new_window, &quit])
                            {
                                let _ = TrayIconBuilder::new()
                                    .icon(icon.clone())
                                    .tooltip("Capi")
                                    .menu(&menu)
                                    .on_menu_event(|handle, event| match event.id.as_ref() {
                                        "show" => {
                                            if let Some(window) = handle.get_webview_window("main")
                                            {
                                                let _ = window.show();
                                                let _ = window.set_focus();
                                            }
                                        }
                                        "new-window" => {
                                            let _ = WebviewWindowBuilder::new(
                                                handle,
                                                format!(
                                                    "main-{}",
                                                    std::time::SystemTime::now()
                                                        .duration_since(std::time::UNIX_EPOCH)
                                                        .unwrap_or_default()
                                                        .as_nanos()
                                                ),
                                                tauri::WebviewUrl::App("index.html".into()),
                                            )
                                            .title("Capi")
                                            .inner_size(1000.0, 700.0)
                                            .build();
                                        }
                                        "quit" => handle.exit(0),
                                        _ => {}
                                    })
                                    .on_tray_icon_event(|tray, event| {
                                        if let TrayIconEvent::Click {
                                            button: MouseButton::Left,
                                            button_state: MouseButtonState::Up,
                                            ..
                                        } = event
                                        {
                                            let handle = tray.app_handle();
                                            if let Some(window) = handle.get_webview_window("main")
                                            {
                                                if window.is_visible().unwrap_or(false) {
                                                    let _ = window.hide();
                                                } else {
                                                    let _ = window.show();
                                                    let _ = window.set_focus();
                                                }
                                            }
                                        }
                                    })
                                    .build(handle);
                            }
                        }
                    }
                }
            }

            // ─── Start hidden (autostart) ──────────────────────────
            let args: Vec<String> = std::env::args().collect();
            if args.contains(&"--hidden".to_string()) {
                if let Some(window) = handle.get_webview_window("main") {
                    window.hide()?;
                }
            }

            #[cfg(debug_assertions)]
            {
                if let Some(window) = handle.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            buscar_cancion,
            buscar_cancion_progresivo,
            obtener_stream,
            obtener_playlist,
            descargar_cancion,
            empaquetar_canciones,
            borrar_cancion,
            obtener_home,
            obtener_artista,
            obtener_explorar,
            obtener_letras,
            obtener_nuevos_lanzamientos,
            obtener_sugerencias,
            obtener_local_port,
            obtener_info_sistema,
            discord_connect,
            discord_update,
            discord_disconnect,
            seleccionar_carpeta,
            listar_archivos_locales,
            abrir_carpeta_descargas,
            abrir_carpeta_sistema_descargas,
            obtener_espacio_almacenamiento,
            media_update_state,
            media_get_state,
            cast::descubrir_dispositivos_cast,
            cast::transmitir_a_dispositivo,
            cast::iniciar_servidor_cast,
            cast::detener_servidor_cast,
            cast::controlar_cast,
            consolidar_carpetas_descargas,
            obtener_reproducciones,
            suscribirse_canal,
            crear_playlist_ytm,
            eliminar_playlist_ytm,
            agregar_cancion_playlist_ytm,
            like_cancion_ytm,
            obtener_estado_sesion_ytm,
            guardar_sesion_ytm,
            cerrar_sesion_ytm,
            sincronizar_ytm,
            abrir_login_ytm,
            obtener_mcp_info,
            mcp_sync_snapshot,
            voice::iniciar_dictado_voz,
            voice::detener_dictado_voz,
            voice::cancelar_dictado_voz
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_artist_extraction_and_sanitization() {
        assert_eq!(
            extract_primary_artist("Rawayana, Danny Ocean", "Binikini"),
            "Rawayana"
        );
        assert_eq!(
            extract_primary_artist("Rawayana, Carín León, Grupo Frontera", "Como De Sol A Sol"),
            "Rawayana"
        );
        assert_eq!(
            extract_primary_artist("Rawayana & Danny Ocean", "Binikini"),
            "Rawayana"
        );
        assert_eq!(
            extract_primary_artist("Rawayana feat. Danny Ocean", "Binikini"),
            "Rawayana"
        );
        assert_eq!(
            extract_primary_artist("Rawayana ft. Danny Ocean", "Binikini"),
            "Rawayana"
        );
        assert_eq!(
            extract_primary_artist("Rawayana / Danny Ocean", "Binikini"),
            "Rawayana"
        );
        assert_eq!(
            extract_primary_artist("Rawayana; Danny Ocean", "Binikini"),
            "Rawayana"
        );
        assert_eq!(
            extract_primary_artist("ELENA ROSE, Rawayana", "Luna de Miel"),
            "ELENA ROSE"
        );
        assert_eq!(
            extract_primary_artist("Artista Desconocido", "Queen - Bohemian Rhapsody"),
            "Queen"
        );
        assert_eq!(extract_primary_artist("", "Coldplay - Yellow"), "Coldplay");
        assert_eq!(extract_primary_artist("AC/DC", "Back In Black"), "AC_DC");
        assert_eq!(
            extract_primary_artist("Guns N' Roses", "Sweet Child O' Mine"),
            "Guns N' Roses"
        );
    }

    #[test]
    fn token_validation_requires_exact_match() {
        assert!(has_valid_token("/api/state?token=abc", "abc"));
        assert!(has_valid_token("/play?url=x&token=abc", "abc"));
        assert!(!has_valid_token("/api/state", "abc"));
        assert!(!has_valid_token("/api/state?token=abcd", "abc"));
        assert!(!has_valid_token("/api/state?token=abc&x=1", "abcd"));
    }

    #[test]
    fn parse_client_range_supports_full_and_partial_ranges() {
        assert_eq!(parse_client_range(None), (0, None, "bytes=0-".to_string()));
        assert_eq!(
            parse_client_range(Some("Range: bytes=0-")),
            (0, None, "bytes=0-".to_string())
        );
        assert_eq!(
            parse_client_range(Some("Range: bytes=1048576-")),
            (1_048_576, None, "bytes=1048576-".to_string())
        );
        assert_eq!(
            parse_client_range(Some("Range: bytes=0-999")),
            (0, Some(999), "bytes=0-999".to_string())
        );
        assert_eq!(
            parse_client_range(Some("Range: bytes=500-1500")),
            (500, Some(1500), "bytes=500-1500".to_string())
        );
        assert_eq!(
            parse_client_range(Some("bytes=200-100")),
            (0, None, "bytes=0-".to_string())
        );
    }

    #[test]
    fn play_allowlist_only_accepts_googlevideo_https() {
        assert!(is_allowed_play_url(
            "https://rr2---sn-uxjov8xo-h5gl.googlevideo.com/videoplayback?itag=140"
        ));
        assert!(!is_allowed_play_url(
            "http://rr2---sn-uxjov8xo-h5gl.googlevideo.com/videoplayback"
        ));
        assert!(!is_allowed_play_url("https://example.com/audio.mp4"));
        assert!(!is_allowed_play_url("https://googlevideo.com.evil.test/a"));
    }

    #[test]
    fn image_allowlist_only_accepts_youtube_image_hosts() {
        assert!(is_allowed_image_url(
            "https://yt3.googleusercontent.com/abc=w120-h120"
        ));
        assert!(is_allowed_image_url(
            "https://i.ytimg.com/vi/x/hqdefault.jpg"
        ));
        assert!(!is_allowed_image_url("https://example.com/image.jpg"));
    }

    #[test]
    fn local_roots_accept_new_roots_and_reject_others() {
        let roots = LocalRoots::default();
        let dir = std::env::temp_dir();
        let canonical = dir.canonicalize().unwrap();
        assert!(!roots.contains(&canonical));
        assert!(roots.allow(&canonical));
        assert!(roots.contains(&canonical));
    }

    #[test]
    fn find_audio_file_recursive_nested_10_folders_deep() {
        let temp_base = std::env::temp_dir().join(format!(
            "capi_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut deep_dir = temp_base.clone();
        for i in 1..=10 {
            deep_dir = deep_dir.join(format!("level_{}", i));
        }
        std::fs::create_dir_all(&deep_dir).unwrap();
        let test_song = deep_dir.join("The Weeknd_ Justice - Wake Me Up.m4a");
        std::fs::write(&test_song, b"dummy audio").unwrap();

        // 1. Find by exact filename
        let found = find_audio_file_recursive(
            &temp_base,
            Some(std::ffi::OsStr::new("The Weeknd_ Justice - Wake Me Up.m4a")),
            Some(std::ffi::OsStr::new("The Weeknd_ Justice - Wake Me Up")),
            None,
            None,
            0,
            15,
        );
        assert!(found.is_some());
        assert_eq!(
            found.unwrap().canonicalize().unwrap(),
            test_song.canonicalize().unwrap()
        );

        // 2. Find by stem match with different extension (e.g. .mp3 requested)
        let found_stem = find_audio_file_recursive(
            &temp_base,
            Some(std::ffi::OsStr::new("The Weeknd_ Justice - Wake Me Up.mp3")),
            Some(std::ffi::OsStr::new("The Weeknd_ Justice - Wake Me Up")),
            None,
            None,
            0,
            15,
        );
        assert!(found_stem.is_some());

        // 3. Find by title hint
        let found_title = find_audio_file_recursive(
            &temp_base,
            None,
            None,
            Some("Wake Me Up"),
            Some("The Weeknd"),
            0,
            15,
        );
        assert!(found_title.is_some());

        let _ = std::fs::remove_dir_all(&temp_base);
    }

    #[test]
    fn zip_writer_and_existing_audio_resolution() {
        let temp_base = std::env::temp_dir().join(format!(
            "capi_zip_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let capi_dir = temp_base.join("Capi");
        let artist_dir = capi_dir.join("Melendi");
        std::fs::create_dir_all(&artist_dir).unwrap();

        let audio_file = artist_dir.join("Melendi - Tu jardín con enanitos.m4a");
        let payload = vec![0x41u8; 4096];
        std::fs::write(&audio_file, &payload).unwrap();

        let track_input = PackageTrackInput {
            id: "4eP6Z2HYMBU".to_string(),
            title: "Tu jardín con enanitos".to_string(),
            artist: "Melendi".to_string(),
            primary_artist: Some("Melendi".to_string()),
            existing_path: None,
            folder: Some("Playlist 1".to_string()),
        };
        let resolved = resolve_existing_audio_path(&capi_dir, &track_input);
        assert_eq!(resolved.as_ref(), Some(&audio_file));

        let zip_path = temp_base.join("test_pack.zip");
        write_stored_zip(
            &zip_path,
            &[(
                "Melendi - Tu jardín con enanitos.m4a".to_string(),
                audio_file,
            )],
        )
        .unwrap();

        let zip_bytes = std::fs::read(&zip_path).unwrap();
        assert!(zip_bytes.starts_with(b"PK\x03\x04"));
        assert!(zip_bytes.windows(4).any(|w| w == b"PK\x01\x02"));
        assert!(zip_bytes.windows(4).any(|w| w == b"PK\x05\x06"));
        assert!(zip_bytes.len() > 4096);

        let _ = std::fs::remove_dir_all(&temp_base);
    }
}
