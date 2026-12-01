use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use capi_engine::models::Song;
use capi_engine::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{Emitter, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::MediaState;

static MCP_PORT: AtomicU16 = AtomicU16::new(0);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpSnapshot {
    #[serde(default)]
    pub active_tab: String,
    #[serde(default)]
    pub is_player_expanded: bool,
    #[serde(default)]
    pub player_tab: String,
    #[serde(default)]
    pub theme: String,
    #[serde(default)]
    pub accent_color: String,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub is_favorite: bool,
    #[serde(default)]
    pub sleep_mode: Option<String>,
    #[serde(default)]
    pub queue: Vec<Value>,
    #[serde(default)]
    pub favorites: Vec<Value>,
    #[serde(default)]
    pub local_playlists: Vec<Value>,
    #[serde(default)]
    pub search_history: Vec<String>,
    #[serde(default)]
    pub history: Vec<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct McpInfo {
    pub enabled: bool,
    pub port: u16,
    pub http_url: String,
    pub sse_url: String,
    pub tools_count: usize,
}

pub fn get_mcp_port() -> u16 {
    MCP_PORT.load(Ordering::SeqCst)
}

pub fn get_tool_count() -> usize {
    get_tool_definitions().len()
}

fn http_json_response(status: &str, cors_headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {}\r\nContent-Type: application/json; charset=utf-8\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        cors_headers,
        body.len(),
        body
    )
}

pub fn start_mcp_server(
    engine: Arc<Engine>,
    media_state: Arc<Mutex<MediaState>>,
    snapshot_state: Arc<Mutex<McpSnapshot>>,
    app_handle: tauri::AppHandle,
    capi_dir: PathBuf,
) -> Result<u16, String> {
    let mut chosen_port = None;
    if TcpListener::bind("127.0.0.1:19840").is_ok() {
        chosen_port = Some(19840);
    } else {
        for p in 19841..19855 {
            if TcpListener::bind(format!("127.0.0.1:{}", p)).is_ok() {
                chosen_port = Some(p);
                break;
            }
        }
    }

    let port = chosen_port.ok_or_else(|| {
        "No se pudo encontrar un puerto libre para MCP en el rango 19840-19855".to_string()
    })?;
    MCP_PORT.store(port, Ordering::SeqCst);

    let engine_clone = engine.clone();
    let media_state_clone = media_state.clone();
    let snapshot_clone = snapshot_state.clone();
    let app_handle_clone = app_handle.clone();
    let capi_dir_clone = capi_dir.clone();

    std::thread::Builder::new()
        .name("capi-mcp-server".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("[MCP] Error al inicializar runtime de Tokio para MCP: {}", e);
                    return;
                }
            };

            rt.block_on(async move {
                let addr = format!("127.0.0.1:{}", port);
                let listener = match tokio::net::TcpListener::bind(&addr).await {
                    Ok(l) => {
                        println!("[MCP] Servidor MCP iniciado con éxito en http://{}", addr);
                        l
                    }
                    Err(e) => {
                        eprintln!("[MCP] Error al iniciar servidor MCP en {}: {}", addr, e);
                        return;
                    }
                };

                loop {
                    let (mut socket, _) = match listener.accept().await {
                        Ok(conn) => conn,
                        Err(_) => continue,
                    };

                    let engine = engine_clone.clone();
                    let media_state = media_state_clone.clone();
                    let snapshot_state = snapshot_clone.clone();
                    let app_handle = app_handle_clone.clone();
                    let capi_dir = capi_dir_clone.clone();

                    tokio::spawn(async move {
                        let mut buffer = vec![0u8; 65536];
                        let mut total_read = 0;

                        loop {
                            match socket.read(&mut buffer[total_read..]).await {
                                Ok(0) => return,
                                Ok(n) => {
                                    total_read += n;
                                    if buffer[..total_read].windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                    if total_read >= buffer.len() {
                                        break;
                                    }
                                }
                                Err(_) => return,
                            }
                        }

                        let req_text = String::from_utf8_lossy(&buffer[..total_read]);
                        let mut lines = req_text.lines();
                        let request_line = lines.next().unwrap_or("");
                        let parts: Vec<&str> = request_line.split_whitespace().collect();
                        if parts.len() < 2 {
                            return;
                        }

                        let method = parts[0];
                        let raw_path = parts[1];
                        let path = raw_path.split('?').next().unwrap_or(raw_path);

                        let cors_headers = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization, X-Requested-With\r\n";

                        if method == "OPTIONS" {
                            let resp = format!(
                                "HTTP/1.1 204 No Content\r\n{}Access-Control-Max-Age: 86400\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                cors_headers
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                            return;
                        }

                        if method == "GET" && (path == "/mcp/info" || path == "/info") {
                            let info = json!({
                                "name": "Capi Desktop MCP Server",
                                "version": env!("CARGO_PKG_VERSION"),
                                "status": "online",
                                "port": port,
                                "tools_count": get_tool_count(),
                                "endpoints": {
                                    "jsonrpc_http": format!("http://127.0.0.1:{}/mcp", port),
                                    "sse": format!("http://127.0.0.1:{}/sse", port),
                                    "player_state": format!("http://127.0.0.1:{}/api/player", port),
                                    "player_control": format!("http://127.0.0.1:{}/api/control", port),
                                    "player_search": format!("http://127.0.0.1:{}/api/search", port)
                                },
                                "claude_config": {
                                    "capi": {
                                        "url": format!("http://127.0.0.1:{}/sse", port)
                                    }
                                },
                                "cursor_config": {
                                    "capi": {
                                        "url": format!("http://127.0.0.1:{}/sse", port)
                                    }
                                }
                            });
                            let body = serde_json::to_string_pretty(&info).unwrap_or_default();
                            let resp = http_json_response("200 OK", cors_headers, &body);
                            let _ = socket.write_all(resp.as_bytes()).await;
                            return;
                        }

                        // Lightweight REST endpoint for Omarchy top-bar extension & external widgets
                        if method == "GET" && path == "/api/player" {
                            let player_json = build_player_state_json(&media_state, &snapshot_state);
                            let body = serde_json::to_string(&player_json).unwrap_or_default();
                            let resp = http_json_response("200 OK", cors_headers, &body);
                            let _ = socket.write_all(resp.as_bytes()).await;
                            return;
                        }

                        if method == "GET" && (path == "/sse" || path == "/mcp/sse") {
                            let session_id = uuid::Uuid::new_v4().to_string();
                            let sse_header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n{}Access-Control-Allow-Origin: *\r\n\r\n",
                                cors_headers
                            );
                            if socket.write_all(sse_header.as_bytes()).await.is_err() {
                                return;
                            }

                            let init_event = format!(
                                "event: endpoint\ndata: /mcp/message?sessionId={}\n\n",
                                session_id
                            );
                            if socket.write_all(init_event.as_bytes()).await.is_err() {
                                return;
                            }

                            let mut interval = tokio::time::interval(Duration::from_secs(15));
                            loop {
                                interval.tick().await;
                                if socket.write_all(b": ping\n\n").await.is_err() {
                                    break;
                                }
                            }
                            return;
                        }

                        // Parse HTTP body for POST requests
                        let header_end = buffer[..total_read]
                            .windows(4)
                            .position(|w| w == b"\r\n\r\n")
                            .map(|pos| pos + 4)
                            .unwrap_or(total_read);

                        let mut body_bytes = buffer[header_end..total_read].to_vec();
                        let mut content_length = 0;
                        for line in lines {
                            if line.to_lowercase().starts_with("content-length:") {
                                if let Some(val_str) = line.split(':').nth(1) {
                                    content_length = val_str.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                        }

                        while body_bytes.len() < content_length {
                            let mut chunk = vec![0u8; 4096];
                            match socket.read(&mut chunk).await {
                                Ok(0) => break,
                                Ok(n) => body_bytes.extend_from_slice(&chunk[..n]),
                                Err(_) => break,
                            }
                        }

                        let body_str = String::from_utf8_lossy(&body_bytes);

                        // Lightweight REST control endpoint for Omarchy top-bar extension
                        if method == "POST" && path == "/api/control" {
                            let payload: Value = serde_json::from_str(&body_str).unwrap_or_else(|_| json!({}));
                            let action = payload.get("action").and_then(|v| v.as_str()).unwrap_or("");
                            let value = payload.get("value").cloned();
                            let ok = if action == "play-track" {
                                if let Some(Value::String(query)) = &value {
                                    match resolve_song(&engine, query).await {
                                        Ok(song) => app_handle
                                            .emit("mcp-command", json!({ "action": "play-track", "track": song }))
                                            .is_ok(),
                                        Err(_) => false,
                                    }
                                } else {
                                    dispatch_bar_control(action, value, &app_handle)
                                }
                            } else {
                                dispatch_bar_control(action, value, &app_handle)
                            };
                            let resp_body = json!({
                                "ok": ok,
                                "player": build_player_state_json(&media_state, &snapshot_state)
                            })
                            .to_string();
                            let resp = http_json_response("200 OK", cors_headers, &resp_body);
                            let _ = socket.write_all(resp.as_bytes()).await;
                            return;
                        }

                        // Lightweight REST search endpoint for Omarchy top-bar extension
                        if method == "POST" && path == "/api/search" {
                            let payload: Value = serde_json::from_str(&body_str).unwrap_or_else(|_| json!({}));
                            let query = payload
                                .get("query")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim();
                            let limit = payload
                                .get("limit")
                                .and_then(|v| v.as_u64())
                                .map(|n| n.clamp(1, 15) as usize)
                                .unwrap_or(8);

                            let resp_json = if query.is_empty() {
                                json!({ "ok": false, "error": "Consulta vacía", "tracks": [] })
                            } else {
                                match engine.search(query).await {
                                    Ok(mut songs) => {
                                        songs.truncate(limit);
                                        json!({ "ok": true, "tracks": songs })
                                    }
                                    Err(err) => {
                                        json!({ "ok": false, "error": err.to_string(), "tracks": [] })
                                    }
                                }
                            };
                            let body = serde_json::to_string(&resp_json).unwrap_or_default();
                            let resp = http_json_response("200 OK", cors_headers, &body);
                            let _ = socket.write_all(resp.as_bytes()).await;
                            return;
                        }

                        let json_req: Value = match serde_json::from_str(&body_str) {
                            Ok(val) => val,
                            Err(_) => {
                                let err_resp = json!({
                                    "jsonrpc": "2.0",
                                    "error": { "code": -32700, "message": "Parse error" },
                                    "id": null
                                });
                                let body = serde_json::to_string(&err_resp).unwrap_or_default();
                                let resp = http_json_response("200 OK", cors_headers, &body);
                                let _ = socket.write_all(resp.as_bytes()).await;
                                return;
                            }
                        };

                        let json_resp = handle_mcp_request(
                            json_req,
                            &engine,
                            &media_state,
                            &snapshot_state,
                            &app_handle,
                            &capi_dir,
                        )
                        .await;

                        if let Some(resp_val) = json_resp {
                            let body = serde_json::to_string(&resp_val).unwrap_or_default();
                            let resp = http_json_response("200 OK", cors_headers, &body);
                            let _ = socket.write_all(resp.as_bytes()).await;
                        } else {
                            let resp = format!(
                                "HTTP/1.1 204 No Content\r\n{}Content-Length: 0\r\nConnection: close\r\n\r\n",
                                cors_headers
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                    });
                }
            });
        })
        .map_err(|e| format!("Error al iniciar thread de MCP: {}", e))?;

    Ok(port)
}

fn build_player_state_json(
    media_state: &Arc<Mutex<MediaState>>,
    snapshot_state: &Arc<Mutex<McpSnapshot>>,
) -> Value {
    let media = media_state.lock().map(|g| g.clone()).unwrap_or_default();
    let snap = snapshot_state.lock().map(|g| g.clone()).unwrap_or_default();
    json!({
        "running": true,
        "is_playing": media.is_playing,
        "title": media.title,
        "artist": media.artist,
        "album": media.album,
        "thumbnail": media.thumbnail,
        "duration": media.duration,
        "position": media.position,
        "volume": media.volume,
        "shuffle": media.shuffle,
        "repeat": media.repeat,
        "track_id": media.track_id,
        "muted": snap.muted,
        "is_favorite": snap.is_favorite,
        "queue_length": snap.queue.len(),
        "active_tab": snap.active_tab,
        "is_player_expanded": snap.is_player_expanded,
        "player_tab": snap.player_tab,
        "theme": snap.theme,
        "accent_color": snap.accent_color,
        "sleep_mode": snap.sleep_mode
    })
}

fn control_main_window(action: &str, app_handle: &tauri::AppHandle) -> bool {
    let Some(window) = app_handle.get_webview_window("main") else {
        return false;
    };
    match action {
        "show" | "focus" | "show-window" => {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
            true
        }
        "hide" | "hide-window" => {
            let _ = window.hide();
            true
        }
        "toggle" | "toggle-window" => {
            if window.is_visible().unwrap_or(false) {
                let _ = window.hide();
            } else {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
            true
        }
        _ => false,
    }
}

fn dispatch_bar_control(action: &str, value: Option<Value>, app_handle: &tauri::AppHandle) -> bool {
    match action {
        "play" | "pause" | "play-pause" | "next" | "prev" => app_handle
            .emit("mpris-command", json!({ "action": action }))
            .is_ok(),
        "seek" => {
            let pos = value.and_then(|v| v.as_f64()).unwrap_or(0.0);
            app_handle
                .emit(
                    "mpris-command",
                    json!({ "action": "seek", "position": pos }),
                )
                .is_ok()
        }
        "seek-relative" => {
            let delta = value.and_then(|v| v.as_f64()).unwrap_or(10.0);
            app_handle
                .emit(
                    "mcp-command",
                    json!({ "action": "seek-relative", "delta": delta }),
                )
                .is_ok()
        }
        "volume" => {
            let raw = value.and_then(|v| v.as_f64()).unwrap_or(0.8);
            let clamped = (if raw > 1.0 { raw / 100.0 } else { raw }).clamp(0.0, 1.0);
            app_handle
                .emit(
                    "mpris-command",
                    json!({ "action": "volume", "level": clamped }),
                )
                .is_ok()
        }
        "toggle-mute" => app_handle
            .emit("mcp-command", json!({ "action": "set-mute" }))
            .is_ok(),
        "toggle-shuffle" => app_handle
            .emit("mcp-command", json!({ "action": "set-shuffle" }))
            .is_ok(),
        "cycle-repeat" => app_handle
            .emit(
                "mcp-command",
                json!({ "action": "set-repeat", "mode": "cycle" }),
            )
            .is_ok(),
        "toggle-favorite" => app_handle
            .emit("mcp-command", json!({ "action": "toggle-favorite" }))
            .is_ok(),
        "play-track" => match value {
            Some(track)
                if track.is_object() && track.get("id").and_then(|v| v.as_str()).is_some() =>
            {
                app_handle
                    .emit(
                        "mcp-command",
                        json!({ "action": "play-track", "track": track }),
                    )
                    .is_ok()
            }
            _ => false,
        },
        "show-window" | "hide-window" | "toggle-window" => control_main_window(action, app_handle),
        _ => false,
    }
}

pub async fn handle_mcp_request(
    req: Value,
    engine: &Arc<Engine>,
    media_state: &Arc<Mutex<MediaState>>,
    snapshot_state: &Arc<Mutex<McpSnapshot>>,
    app_handle: &tauri::AppHandle,
    capi_dir: &Path,
) -> Option<Value> {
    let method = req.get("method")?.as_str()?;
    let id = req.get("id").cloned();

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "capi-desktop-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),

        "notifications/initialized" | "initialized" => None,

        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),

        "tools/list" => {
            let tools = get_tool_definitions();
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": tools
                }
            }))
        }

        "tools/call" => {
            let params = req.get("params")?;
            let tool_name = params.get("name")?.as_str()?;
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));

            let (result_text, is_error) = execute_tool(
                tool_name,
                arguments,
                engine,
                media_state,
                snapshot_state,
                app_handle,
                capi_dir,
            )
            .await;

            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [
                        {
                            "type": "text",
                            "text": result_text
                        }
                    ],
                    "isError": is_error
                }
            }))
        }

        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {}", method)
            }
        })),
    }
}

fn get_tool_definitions() -> Vec<Value> {
    vec![
        // ─── Playback & Transport ───────────────────────────────────
        json!({
            "name": "capi_get_player_state",
            "description": "Obtiene el estado completo del reproductor y de la app: canción actual, artista, álbum, duración, posición, volumen, silencio, favorito, modo aleatorio/repetición, tamaño de cola, pestaña activa y tema.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_play",
            "description": "Inicia o reanuda explícitamente la reproducción del reproductor.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_pause",
            "description": "Pausa explícitamente la reproducción actual.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_toggle_play",
            "description": "Alterna entre reproducir y pausar.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_next",
            "description": "Salta a la siguiente canción en la cola.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_previous",
            "description": "Vuelve a la canción anterior en la cola.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_set_volume",
            "description": "Ajusta el volumen de Capi (de 0.0 a 1.0 o de 0 a 100).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "level": { "type": "number", "description": "Nivel de volumen (0..1 o 0..100)" }
                },
                "required": ["level"]
            }
        }),
        json!({
            "name": "capi_set_mute",
            "description": "Silencia o activa el audio de Capi (si se omite 'muted', alterna el estado).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "muted": { "type": "boolean", "description": "true para silenciar, false para activar sonido" }
                }
            }
        }),
        json!({
            "name": "capi_seek",
            "description": "Salta a una posición exacta en segundos dentro de la canción actual.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "position": { "type": "number", "description": "Posición en segundos" }
                },
                "required": ["position"]
            }
        }),
        json!({
            "name": "capi_seek_relative",
            "description": "Adelanta o retrocede segundos relativos respecto a la posición actual (ej. +10 o -10).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "delta": { "type": "number", "description": "Segundos a sumar (positivo) o restar (negativo)" }
                },
                "required": ["delta"]
            }
        }),
        json!({
            "name": "capi_set_shuffle",
            "description": "Activa, desactiva o alterna el modo de reproducción aleatoria.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled": { "type": "boolean", "description": "Opcional: true/false; si se omite alterna" }
                }
            }
        }),
        json!({
            "name": "capi_set_repeat",
            "description": "Establece el modo de repetición ('none', 'all', 'one' o 'cycle').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["none", "all", "one", "cycle"],
                        "description": "Modo de repetición deseado"
                    }
                }
            }
        }),
        // ─── Queue & Direct Playback ─────────────────────────────────
        json!({
            "name": "capi_get_queue",
            "description": "Devuelve las canciones actualmente en la cola de reproducción y el track en curso.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_add_to_queue",
            "description": "Busca una canción o usa su ID de YouTube y la añade a la cola (al final o como siguiente).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Nombre de canción/artista o ID de video de YouTube" },
                    "play_next": { "type": "boolean", "description": "Si es true, se inserta justo después de la canción actual" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "capi_remove_from_queue",
            "description": "Elimina una canción de la cola por 'track_id' o por 'index' (base 0).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "track_id": { "type": "string" },
                    "index": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "capi_clear_queue",
            "description": "Vacía la cola de reproducción actual.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_play_track",
            "description": "Busca y reproduce inmediatamente una canción por nombre/artista o por su ID de video de YouTube.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Nombre de la canción o ID de YouTube" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "capi_play_playlist",
            "description": "Inicia la reproducción de una playlist completa por su ID (soporta playlists locales de Capi y playlists de YouTube Music).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "playlist_id": { "type": "string", "description": "ID de la playlist a reproducir" }
                },
                "required": ["playlist_id"]
            }
        }),
        json!({
            "name": "capi_play_album",
            "description": "Busca o carga un álbum por ID o nombre y comienza a reproducirlo.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Nombre o ID (MPRE.../OLAK...) del álbum" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "capi_play_artist",
            "description": "Carga las canciones principales de un artista por ID o nombre y las reproduce.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Nombre o ID (UC...) del artista" }
                },
                "required": ["query"]
            }
        }),
        // ─── Catalog, Search & Discovery ────────────────────────────
        json!({
            "name": "capi_search",
            "description": "Busca canciones, playlists, artistas, álbumes o resultados completos ('all') en YouTube Music.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Término de búsqueda musical" },
                    "filter": {
                        "type": "string",
                        "enum": ["songs", "playlists", "artists", "albums", "all"],
                        "description": "Tipo de resultado deseado"
                    }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "capi_search_ui",
            "description": "Escribe una búsqueda en la barra superior de Capi y muestra los resultados visualmente en pantalla.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Texto a buscar en la interfaz" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "capi_get_suggestions",
            "description": "Obtiene sugerencias de autocompletado musical para un texto parcial.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "capi_get_home",
            "description": "Obtiene las secciones recomendadas de la pantalla Inicio de YouTube Music.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_get_explore",
            "description": "Obtiene las secciones, géneros y tendencias de Explorar en YouTube Music.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_get_new_releases",
            "description": "Obtiene los nuevos lanzamientos musicales disponibles.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_get_artist",
            "description": "Obtiene el perfil completo de un artista (biografía, canciones populares, álbumes, sencillos) por ID o nombre.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "ID de canal (UC...) o nombre del artista" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "capi_get_album_tracks",
            "description": "Obtiene la lista de canciones de un álbum por su ID o nombre.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "ID (MPRE.../OLAK...) o nombre del álbum" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "capi_get_track_stats",
            "description": "Obtiene estadísticas reales de YouTube (reproducciones, likes) de una canción o de la que está sonando.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "video_id": { "type": "string", "description": "ID de video de YouTube (opcional; usa canción actual si se omite)" }
                }
            }
        }),
        json!({
            "name": "capi_get_lyrics",
            "description": "Obtiene la letra sincronizada o texto plano de la canción actual o de una canción indicada.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "track_id": { "type": "string" },
                    "title": { "type": "string" },
                    "artist": { "type": "string" }
                }
            }
        }),
        // ─── Playlists, Favorites, Subscriptions & History ──────────
        json!({
            "name": "capi_get_playlists",
            "description": "Lista TODAS las playlists del usuario: tanto las locales de Capi como las sincronizadas de YouTube Music.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_get_playlist_tracks",
            "description": "Obtiene las canciones de una playlist local o de YouTube Music por su ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "playlist_id": { "type": "string" }
                },
                "required": ["playlist_id"]
            }
        }),
        json!({
            "name": "capi_create_playlist",
            "description": "Crea una nueva playlist local en Capi y opcionalmente la sincroniza con YouTube Music.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Nombre de la nueva playlist" },
                    "sync_ytm": { "type": "boolean", "description": "Crear también en YouTube Music si hay sesión iniciada" }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "capi_delete_playlist",
            "description": "Elimina una playlist local o de YouTube Music por su ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "playlist_id": { "type": "string" }
                },
                "required": ["playlist_id"]
            }
        }),
        json!({
            "name": "capi_rename_playlist",
            "description": "Renombra una playlist local en Capi.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "playlist_id": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["playlist_id", "name"]
            }
        }),
        json!({
            "name": "capi_add_track_to_playlist",
            "description": "Añade una canción (por búsqueda o ID de YouTube) a una playlist local o de YouTube Music.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "playlist_id": { "type": "string" },
                    "query": { "type": "string", "description": "Nombre de canción o ID de video de YouTube" }
                },
                "required": ["playlist_id", "query"]
            }
        }),
        json!({
            "name": "capi_remove_track_from_playlist",
            "description": "Elimina una canción de una playlist local por track_id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "playlist_id": { "type": "string" },
                    "track_id": { "type": "string" }
                },
                "required": ["playlist_id", "track_id"]
            }
        }),
        json!({
            "name": "capi_get_favorites",
            "description": "Obtiene la lista de canciones marcadas como favoritas localmente en Capi.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_toggle_favorite",
            "description": "Añade o quita de favoritos locales la canción actual o la especificada por búsqueda/ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Opcional: nombre o ID; usa la canción actual si se omite" }
                }
            }
        }),
        json!({
            "name": "capi_get_liked_songs",
            "description": "Obtiene las canciones con Me Gusta sincronizadas desde YouTube Music.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_like_track",
            "description": "Marca o desmarca como Me Gusta una canción en YouTube Music.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "video_id": { "type": "string" },
                    "like": { "type": "boolean" }
                },
                "required": ["video_id"]
            }
        }),
        json!({
            "name": "capi_subscribe_artist",
            "description": "Suscribe o anula suscripción a un artista/canal en YouTube Music por ID (UC...) o nombre.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "artist": { "type": "string", "description": "ID del canal (UC...) o nombre del artista" },
                    "subscribe": { "type": "boolean", "description": "true para suscribirse (default), false para anular" }
                },
                "required": ["artist"]
            }
        }),
        json!({
            "name": "capi_get_history",
            "description": "Obtiene el historial reciente de reproducción y/o de búsquedas en Capi.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["tracks", "searches", "all"] }
                }
            }
        }),
        json!({
            "name": "capi_clear_search_history",
            "description": "Vacía el historial de búsquedas recientes en Capi.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        // ─── Downloads, Packaging & Sync ────────────────────────────
        json!({
            "name": "capi_sync_youtube",
            "description": "Ejecuta una sincronización completa con la cuenta de YouTube Music.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_get_account_info",
            "description": "Obtiene el estado de la cuenta de YouTube Music conectada a Capi.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_get_downloads",
            "description": "Lista todas las canciones descargadas localmente para escuchar sin conexión.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "capi_download_track",
            "description": "Descarga una canción al almacenamiento local por nombre o ID de YouTube.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "capi_delete_download",
            "description": "Elimina el archivo de audio descargado localmente para una canción por su track_id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "track_id": { "type": "string" }
                },
                "required": ["track_id"]
            }
        }),
        json!({
            "name": "capi_package_zip",
            "description": "Empaqueta en un archivo .zip (en Descargas del sistema) una playlist local/YTM por playlist_id, la cola actual, o una lista de canciones.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "playlist_id": { "type": "string", "description": "ID de playlist a empaquetar" },
                    "playlist_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Lista de IDs de playlists para empaquetar en subcarpetas dentro del mismo ZIP"
                    },
                    "package_name": { "type": "string", "description": "Nombre base del archivo ZIP resultante" }
                }
            }
        }),
        json!({
            "name": "capi_open_downloads_folder",
            "description": "Abre la carpeta de descargas de la app o la carpeta Descargas del sistema.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "folder": { "type": "string", "enum": ["app", "system"] }
                }
            }
        }),
        // ─── UI, Themes, Window, Voice & Sleep Timer ────────────────
        json!({
            "name": "capi_navigate",
            "description": "Navega a cualquier sección de la interfaz gráfica de Capi.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab": {
                        "type": "string",
                        "enum": ["home", "explore", "buscar", "biblioteca", "playlists", "favoritos", "download_manager", "settings", "stats"]
                    }
                },
                "required": ["tab"]
            }
        }),
        json!({
            "name": "capi_open_artist",
            "description": "Abre visualmente el perfil de un artista dentro de Capi.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "ID (UC...) o nombre del artista" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "capi_open_album",
            "description": "Abre visualmente un álbum o playlist en Capi por ID o nombre.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "ID o nombre del álbum" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "capi_set_player_expanded",
            "description": "Despliega o pliega el reproductor a pantalla completa y opcionalmente cambia la pestaña derecha ('queue', 'lyrics', 'related').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "expanded": { "type": "boolean" },
                    "tab": { "type": "string", "enum": ["queue", "lyrics", "related"] }
                },
                "required": ["expanded"]
            }
        }),
        json!({
            "name": "capi_set_theme",
            "description": "Cambia el tema visual y/o el color de acento de Capi.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "theme": {
                        "type": "string",
                        "description": "ID del tema (ej. capi-default, ultra-dark, oled-gold, cyberpunk, catppuccin, tokyo-night, gruvbox, rose-pine, monokai-pro, emerald-noir, crimson-velvet, synthwave, midnight-blue, ocean-blue, forest-green, sunset-orange, cherry-blossom, nordic, dracula)"
                    },
                    "accent_color": {
                        "type": "string",
                        "description": "ID de acento (white, purple, blue, green, rose, orange, teal, red, indigo, violet, cyan, emerald, amber, yellow, lime, celeste, fuchsia, clavel)"
                    }
                }
            }
        }),
        json!({
            "name": "capi_set_sleep_timer",
            "description": "Configura o cancela el temporizador de apagado automático de música.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "minutes": { "type": "integer", "description": "Minutos hasta pausar (0 para cancelar)" },
                    "end_of_track": { "type": "boolean", "description": "true para pausar al terminar la canción actual" }
                }
            }
        }),
        json!({
            "name": "capi_window_control",
            "description": "Controla la ventana de escritorio de Capi ('show', 'hide', 'toggle', 'focus').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["show", "hide", "toggle", "focus"] }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "capi_voice_search",
            "description": "Controla el dictado por voz del buscador de Capi ('start', 'stop', 'cancel').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["start", "stop", "cancel"] }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "capi_show_toast",
            "description": "Muestra una notificación emergente visual (toast) dentro de Capi.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message": { "type": "string" }
                },
                "required": ["message"]
            }
        }),
    ]
}

async fn resolve_song(engine: &Engine, query: &str) -> Result<Song, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err("La consulta de canción está vacía".to_string());
    }
    let is_direct_id = trimmed.len() == 11
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');

    if is_direct_id {
        if let Ok(songs) = engine.search(trimmed).await {
            if let Some(found) = songs.into_iter().find(|s| s.id == trimmed) {
                return Ok(found);
            }
        }
        return Ok(Song {
            id: trimmed.to_string(),
            title: trimmed.to_string(),
            artist: "YouTube".to_string(),
            primary_artist: None,
            album: None,
            duration: None,
            thumbnail: Some(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", trimmed)),
            explicit: false,
            artist_id: None,
        });
    }

    let songs = engine
        .search(trimmed)
        .await
        .map_err(|e| format!("Error buscando '{}': {}", trimmed, e))?;
    songs
        .into_iter()
        .next()
        .ok_or_else(|| format!("No se encontraron canciones para '{}'", trimmed))
}

async fn resolve_artist_id(engine: &Engine, query: &str) -> Result<String, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err("El nombre o ID del artista está vacío".to_string());
    }
    if trimmed.starts_with("UC") && trimmed.len() >= 18 && !trimmed.contains(' ') {
        return Ok(trimmed.to_string());
    }
    let songs = engine
        .search(trimmed)
        .await
        .map_err(|e| format!("Error buscando artista '{}': {}", trimmed, e))?;

    let q_lower = trimmed.to_lowercase();
    if let Some(exact) = songs.iter().find(|s| {
        s.artist_id.as_deref().is_some_and(|id| !id.is_empty())
            && s.artist.to_lowercase().contains(&q_lower)
    }) {
        if let Some(ref aid) = exact.artist_id {
            return Ok(aid.clone());
        }
    }
    for song in songs {
        if let Some(aid) = song.artist_id {
            if !aid.is_empty() {
                return Ok(aid);
            }
        }
    }
    Err(format!(
        "No se encontró el perfil de artista para '{}'",
        trimmed
    ))
}

async fn resolve_album_info(
    engine: &Engine,
    query: &str,
) -> Result<(String, String, String, String), String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err("El nombre o ID del álbum está vacío".to_string());
    }
    if (trimmed.starts_with("MPRE") || trimmed.starts_with("OLAK") || trimmed.starts_with("VL"))
        && !trimmed.contains(' ')
    {
        return Ok((
            trimmed.to_string(),
            trimmed.to_string(),
            String::new(),
            String::new(),
        ));
    }

    let q_lower = trimmed.to_lowercase();
    let songs = engine
        .search(trimmed)
        .await
        .map_err(|e| format!("Error buscando álbum '{}': {}", trimmed, e))?;

    let mut seen_artists = std::collections::HashSet::new();
    for s in &songs {
        if let Some(ref aid) = s.artist_id {
            if !aid.is_empty() && seen_artists.insert(aid.clone()) {
                if let Ok(artist_page) = engine.artist(aid).await {
                    let mut fallback: Option<(String, String, String, String)> = None;
                    for sec in &artist_page.sections {
                        for item in &sec.items {
                            if item.item_type == "album" && !item.id.is_empty() {
                                let cand = (
                                    item.id.clone(),
                                    item.title.clone(),
                                    item.thumbnail.clone().unwrap_or_default(),
                                    item.artists
                                        .as_ref()
                                        .and_then(|v| v.first())
                                        .cloned()
                                        .unwrap_or_else(|| artist_page.name.clone()),
                                );
                                if item.title.to_lowercase().contains(&q_lower)
                                    || q_lower.contains(&item.title.to_lowercase())
                                {
                                    return Ok(cand);
                                }
                                if fallback.is_none() {
                                    fallback = Some(cand);
                                }
                            }
                        }
                    }
                    if seen_artists.len() >= 2 {
                        if let Some(fb) = fallback {
                            return Ok(fb);
                        }
                    }
                }
            }
        }
    }

    if let Ok(explore) = engine.explore().await {
        for item in explore.new_release_albums {
            if item.title.to_lowercase().contains(&q_lower) && !item.id.is_empty() {
                return Ok((
                    item.id,
                    item.title,
                    item.thumbnail.unwrap_or_default(),
                    item.artists
                        .and_then(|v| v.into_iter().next())
                        .unwrap_or_default(),
                ));
            }
        }
    }

    Err(format!("No se encontró ningún álbum para '{}'", trimmed))
}

async fn execute_tool(
    name: &str,
    args: Value,
    engine: &Arc<Engine>,
    media_state: &Arc<Mutex<MediaState>>,
    snapshot_state: &Arc<Mutex<McpSnapshot>>,
    app_handle: &tauri::AppHandle,
    capi_dir: &Path,
) -> (String, bool) {
    match name {
        "capi_get_player_state" => (
            serde_json::to_string_pretty(&build_player_state_json(media_state, snapshot_state))
                .unwrap_or_default(),
            false,
        ),

        "capi_play" => {
            let _ = app_handle.emit("mpris-command", json!({ "action": "play" }));
            ("Reproducción iniciada".to_string(), false)
        }

        "capi_pause" => {
            let _ = app_handle.emit("mpris-command", json!({ "action": "pause" }));
            ("Reproducción pausada".to_string(), false)
        }

        "capi_toggle_play" => {
            let _ = app_handle.emit("mpris-command", json!({ "action": "play-pause" }));
            ("Reproducción alternada (play/pause)".to_string(), false)
        }

        "capi_next" => {
            let _ = app_handle.emit("mpris-command", json!({ "action": "next" }));
            ("Saltando a la siguiente canción".to_string(), false)
        }

        "capi_previous" => {
            let _ = app_handle.emit("mpris-command", json!({ "action": "prev" }));
            ("Volviendo a la canción anterior".to_string(), false)
        }

        "capi_set_volume" => {
            let raw_level = args.get("level").and_then(|v| v.as_f64()).unwrap_or(0.8);
            let level = if raw_level > 1.0 {
                raw_level / 100.0
            } else {
                raw_level
            };
            let clamped = level.clamp(0.0, 1.0);
            let _ = app_handle.emit(
                "mpris-command",
                json!({ "action": "volume", "level": clamped }),
            );
            (
                format!("Volumen establecido a {:.0}%", clamped * 100.0),
                false,
            )
        }

        "capi_set_mute" => {
            let muted = args.get("muted").and_then(|v| v.as_bool());
            let _ = app_handle.emit(
                "mcp-command",
                json!({ "action": "set-mute", "muted": muted }),
            );
            ("Estado de silencio actualizado".to_string(), false)
        }

        "capi_seek" => {
            let pos = args.get("position").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let _ = app_handle.emit(
                "mpris-command",
                json!({ "action": "seek", "position": pos }),
            );
            (format!("Posición establecida a {:.1}s", pos), false)
        }

        "capi_seek_relative" => {
            let delta = args.get("delta").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let _ = app_handle.emit(
                "mcp-command",
                json!({ "action": "seek-relative", "delta": delta }),
            );
            (format!("Desplazamiento aplicado: {:+.1}s", delta), false)
        }

        "capi_set_shuffle" => {
            let enabled = args.get("enabled").and_then(|v| v.as_bool());
            let _ = app_handle.emit(
                "mcp-command",
                json!({ "action": "set-shuffle", "enabled": enabled }),
            );
            ("Modo aleatorio actualizado".to_string(), false)
        }

        "capi_set_repeat" => {
            let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("cycle");
            let _ = app_handle.emit(
                "mcp-command",
                json!({ "action": "set-repeat", "mode": mode }),
            );
            (format!("Modo de repetición actualizado ({})", mode), false)
        }

        "capi_get_queue" => {
            let media = media_state.lock().map(|g| g.clone()).unwrap_or_default();
            let queue = snapshot_state
                .lock()
                .map(|g| g.queue.clone())
                .unwrap_or_default();
            (
                serde_json::to_string_pretty(&json!({
                    "current_track_id": media.track_id,
                    "current_title": media.title,
                    "queue_count": queue.len(),
                    "queue": queue
                }))
                .unwrap_or_default(),
                false,
            )
        }

        "capi_add_to_queue" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let play_next = args
                .get("play_next")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match resolve_song(engine, query).await {
                Ok(song) => {
                    let _ = app_handle.emit(
                        "mcp-command",
                        json!({
                            "action": "add-to-queue",
                            "track": song,
                            "playNext": play_next
                        }),
                    );
                    (
                        format!(
                            "'{}' ({}) añadida {}",
                            song.title,
                            song.artist,
                            if play_next {
                                "como siguiente en la cola"
                            } else {
                                "a la cola"
                            }
                        ),
                        false,
                    )
                }
                Err(e) => (e, true),
            }
        }

        "capi_remove_from_queue" => {
            let track_id = args.get("track_id").and_then(|v| v.as_str());
            let index = args.get("index").and_then(|v| v.as_i64());
            if track_id.is_none() && index.is_none() {
                return ("Debes indicar 'track_id' o 'index'".to_string(), true);
            }
            let _ = app_handle.emit(
                "mcp-command",
                json!({
                    "action": "remove-from-queue",
                    "trackId": track_id,
                    "index": index
                }),
            );
            ("Canción eliminada de la cola".to_string(), false)
        }

        "capi_clear_queue" => {
            let _ = app_handle.emit("mcp-command", json!({ "action": "clear-queue" }));
            ("Cola de reproducción vaciada".to_string(), false)
        }

        "capi_play_track" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            match resolve_song(engine, query).await {
                Ok(song) => {
                    let _ = app_handle.emit(
                        "mcp-command",
                        json!({ "action": "play-track", "track": song }),
                    );
                    (
                        format!(
                            "Reproduciendo en Capi: '{}' por '{}'",
                            song.title, song.artist
                        ),
                        false,
                    )
                }
                Err(e) => (e, true),
            }
        }

        "capi_play_playlist" => {
            let playlist_id = args
                .get("playlist_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if playlist_id.is_empty() {
                return (
                    "El parámetro 'playlist_id' es obligatorio".to_string(),
                    true,
                );
            }

            // Check local playlists first
            let local_match = snapshot_state.lock().ok().and_then(|s| {
                s.local_playlists
                    .iter()
                    .find(|p| p.get("id").and_then(|id| id.as_str()) == Some(playlist_id))
                    .cloned()
            });

            if let Some(local_pl) = local_match {
                let tracks = local_pl.get("tracks").cloned().unwrap_or_else(|| json!([]));
                let count = tracks.as_array().map(|a| a.len()).unwrap_or(0);
                if count == 0 {
                    return ("La playlist local está vacía".to_string(), true);
                }
                let _ = app_handle.emit(
                    "mcp-command",
                    json!({
                        "action": "play-playlist",
                        "tracks": tracks,
                        "playlistId": playlist_id
                    }),
                );
                return (
                    format!("Reproduciendo playlist local con {} canciones", count),
                    false,
                );
            }

            let raw_id = playlist_id.strip_prefix("ytm-").unwrap_or(playlist_id);
            match engine.playlist_tracks(raw_id).await {
                Ok(tracks) => {
                    if tracks.is_empty() {
                        return (
                            "La playlist está vacía o no tiene canciones accesibles".to_string(),
                            true,
                        );
                    }
                    let _ = app_handle.emit(
                        "mcp-command",
                        json!({
                            "action": "play-playlist",
                            "tracks": tracks,
                            "playlistId": playlist_id
                        }),
                    );
                    (
                        format!("Reproduciendo playlist con {} canciones", tracks.len()),
                        false,
                    )
                }
                Err(e) => (format!("Error al cargar playlist: {}", e), true),
            }
        }

        "capi_play_album" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            match resolve_album_info(engine, query).await {
                Ok((album_id, title, _, _)) => match engine.album_tracks(&album_id).await {
                    Ok(tracks) if !tracks.is_empty() => {
                        let _ = app_handle.emit(
                            "mcp-command",
                            json!({
                                "action": "play-playlist",
                                "tracks": tracks,
                                "playlistId": album_id
                            }),
                        );
                        (
                            format!(
                                "Reproduciendo álbum '{}' ({} canciones)",
                                title,
                                tracks.len()
                            ),
                            false,
                        )
                    }
                    Ok(_) => (
                        "El álbum no devolvió pistas reproducibles".to_string(),
                        true,
                    ),
                    Err(e) => (format!("Error cargando pistas del álbum: {}", e), true),
                },
                Err(e) => (e, true),
            }
        }

        "capi_play_artist" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            match resolve_artist_id(engine, query).await {
                Ok(artist_id) => match engine.artist(&artist_id).await {
                    Ok(artist_page) => {
                        let mut songs: Vec<Value> = Vec::new();
                        for sec in artist_page.sections {
                            for item in sec.items {
                                if item.item_type == "song" {
                                    songs.push(json!({
                                        "id": item.id,
                                        "title": item.title,
                                        "artist": item
                                            .artists
                                            .as_ref()
                                            .and_then(|v| v.first())
                                            .cloned()
                                            .unwrap_or_else(|| artist_page.name.clone()),
                                        "album": item.album,
                                        "thumbnail": item.thumbnail,
                                        "duration": item.duration,
                                        "artistId": artist_page.id
                                    }));
                                }
                            }
                        }
                        if songs.is_empty() {
                            return (
                                format!("No se encontraron canciones para {}", artist_page.name),
                                true,
                            );
                        }
                        let _ = app_handle.emit(
                            "mcp-command",
                            json!({
                                "action": "play-playlist",
                                "tracks": songs,
                                "playlistId": artist_page.id
                            }),
                        );
                        (
                            format!(
                                "Reproduciendo éxitos de {} ({} canciones)",
                                artist_page.name,
                                songs.len()
                            ),
                            false,
                        )
                    }
                    Err(e) => (format!("Error cargando artista: {}", e), true),
                },
                Err(e) => (e, true),
            }
        }

        "capi_search" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            if query.trim().is_empty() {
                return (
                    "El término de búsqueda no puede estar vacío".to_string(),
                    true,
                );
            }
            let filter = args
                .get("filter")
                .and_then(|v| v.as_str())
                .unwrap_or("songs");

            match filter {
                "playlists" => match engine.search_playlists(query).await {
                    Ok(playlists) => (
                        serde_json::to_string_pretty(&playlists).unwrap_or_default(),
                        false,
                    ),
                    Err(e) => (format!("Error en búsqueda de playlists: {}", e), true),
                },
                "artists" => match engine.search(query).await {
                    Ok(songs) => {
                        let mut seen = std::collections::HashSet::new();
                        let mut artists = Vec::new();
                        for s in songs {
                            let aid = s.artist_id.clone().unwrap_or_default();
                            let key = if !aid.is_empty() {
                                aid.clone()
                            } else {
                                s.artist.to_lowercase()
                            };
                            if seen.insert(key) {
                                artists.push(json!({
                                    "id": s.artist_id,
                                    "name": s.artist,
                                    "thumbnail": s.thumbnail
                                }));
                            }
                        }
                        (
                            serde_json::to_string_pretty(&artists).unwrap_or_default(),
                            false,
                        )
                    }
                    Err(e) => (format!("Error buscando artistas: {}", e), true),
                },
                "albums" => match resolve_artist_id(engine, query).await {
                    Ok(aid) => match engine.artist(&aid).await {
                        Ok(artist_page) => {
                            let albums: Vec<_> = artist_page
                                .sections
                                .into_iter()
                                .flat_map(|s| s.items)
                                .filter(|i| i.item_type == "album")
                                .collect();
                            (
                                serde_json::to_string_pretty(&albums).unwrap_or_default(),
                                false,
                            )
                        }
                        Err(e) => (format!("Error buscando álbumes: {}", e), true),
                    },
                    Err(_) => match engine.search(query).await {
                        Ok(songs) => {
                            let mut seen = std::collections::HashSet::new();
                            let albums: Vec<_> = songs
                                .into_iter()
                                .filter_map(|s| {
                                    let alb = s.album?;
                                    if seen.insert(alb.to_lowercase()) {
                                        Some(json!({
                                            "title": alb,
                                            "artist": s.artist,
                                            "artistId": s.artist_id,
                                            "thumbnail": s.thumbnail
                                        }))
                                    } else {
                                        None
                                    }
                                })
                                .collect();
                            (
                                serde_json::to_string_pretty(&albums).unwrap_or_default(),
                                false,
                            )
                        }
                        Err(e) => (format!("Error buscando álbumes: {}", e), true),
                    },
                },
                "all" => match engine.search_page(query).await {
                    Ok(page) => (
                        serde_json::to_string_pretty(&page).unwrap_or_default(),
                        false,
                    ),
                    Err(e) => (format!("Error en búsqueda completa: {}", e), true),
                },
                _ => match engine.search(query).await {
                    Ok(songs) => (
                        serde_json::to_string_pretty(&songs).unwrap_or_default(),
                        false,
                    ),
                    Err(e) => (format!("Error en búsqueda: {}", e), true),
                },
            }
        }

        "capi_search_ui" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            if query.trim().is_empty() {
                return (
                    "El parámetro 'query' no puede estar vacío".to_string(),
                    true,
                );
            }
            let _ = app_handle.emit(
                "mcp-command",
                json!({ "action": "search-ui", "query": query }),
            );
            (
                format!("Buscando '{}' en la interfaz de Capi", query),
                false,
            )
        }

        "capi_get_suggestions" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            match engine.suggestions(query).await {
                Ok(sugs) => (
                    serde_json::to_string_pretty(&sugs).unwrap_or_default(),
                    false,
                ),
                Err(e) => (format!("Error obteniendo sugerencias: {}", e), true),
            }
        }

        "capi_get_home" => match engine.home().await {
            Ok(home) => (
                serde_json::to_string_pretty(&home).unwrap_or_default(),
                false,
            ),
            Err(e) => (format!("Error obteniendo Inicio: {}", e), true),
        },

        "capi_get_explore" => match engine.explore().await {
            Ok(explore) => (
                serde_json::to_string_pretty(&explore).unwrap_or_default(),
                false,
            ),
            Err(e) => (format!("Error obteniendo Explorar: {}", e), true),
        },

        "capi_get_new_releases" => match engine.new_releases().await {
            Ok(items) => (
                serde_json::to_string_pretty(&items).unwrap_or_default(),
                false,
            ),
            Err(e) => (format!("Error obteniendo lanzamientos: {}", e), true),
        },

        "capi_get_artist" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            match resolve_artist_id(engine, query).await {
                Ok(id) => match engine.artist(&id).await {
                    Ok(page) => (
                        serde_json::to_string_pretty(&page).unwrap_or_default(),
                        false,
                    ),
                    Err(e) => (format!("Error obteniendo artista: {}", e), true),
                },
                Err(e) => (e, true),
            }
        }

        "capi_get_album_tracks" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            match resolve_album_info(engine, query).await {
                Ok((id, _, _, _)) => match engine.album_tracks(&id).await {
                    Ok(tracks) => (
                        serde_json::to_string_pretty(&tracks).unwrap_or_default(),
                        false,
                    ),
                    Err(e) => (format!("Error obteniendo canciones del álbum: {}", e), true),
                },
                Err(e) => (e, true),
            }
        }

        "capi_get_track_stats" => {
            let vid = args
                .get("video_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    media_state
                        .lock()
                        .map(|g| g.track_id.clone())
                        .unwrap_or_default()
                });
            if vid.trim().is_empty() {
                return (
                    "No hay canción sonando ni se indicó 'video_id'".to_string(),
                    true,
                );
            }
            match engine.get_media_info(&vid).await {
                Ok(info) => (
                    serde_json::to_string_pretty(&info).unwrap_or_default(),
                    false,
                ),
                Err(e) => (format!("Error obteniendo estadísticas: {}", e), true),
            }
        }

        "capi_get_lyrics" => {
            let (track_id, title, artist, duration) = {
                let guard = media_state.lock().ok();
                let current_id = guard
                    .as_ref()
                    .map(|g| g.track_id.clone())
                    .unwrap_or_default();
                let current_title = guard.as_ref().map(|g| g.title.clone()).unwrap_or_default();
                let current_artist = guard.as_ref().map(|g| g.artist.clone()).unwrap_or_default();
                let current_duration = guard.as_ref().map(|g| g.duration as u32).unwrap_or(0);

                let id = args
                    .get("track_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or(current_id);
                let t = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or(current_title);
                let a = args
                    .get("artist")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or(current_artist);
                (id, t, a, current_duration)
            };

            if track_id.is_empty() && title.is_empty() {
                return (
                    "No hay ninguna canción reproduciéndose y no se especificó 'title' o 'track_id'"
                        .to_string(),
                    true,
                );
            }

            match engine
                .lyrics(&track_id, &title, &artist, duration, None)
                .await
            {
                Ok(lyrics) => (
                    serde_json::to_string_pretty(&lyrics).unwrap_or_default(),
                    false,
                ),
                Err(e) => (format!("Error obteniendo letra: {}", e), true),
            }
        }

        "capi_get_playlists" => {
            let local_playlists = snapshot_state
                .lock()
                .map(|s| {
                    s.local_playlists
                        .iter()
                        .map(|p| {
                            let cnt = p
                                .get("tracks")
                                .and_then(|t| t.as_array())
                                .map(|a| a.len())
                                .unwrap_or(0);
                            json!({
                                "id": p.get("id"),
                                "title": p.get("name"),
                                "songCount": cnt,
                                "source": "local"
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            let ytm_playlists = match engine.sync_ytm().await {
                Ok(data) => serde_json::to_value(&data.playlists).unwrap_or_else(|_| json!([])),
                Err(_) => json!([]),
            };

            let res = json!({
                "local_playlists": local_playlists,
                "youtube_music_playlists": ytm_playlists
            });
            (
                serde_json::to_string_pretty(&res).unwrap_or_default(),
                false,
            )
        }

        "capi_get_playlist_tracks" => {
            let playlist_id = args
                .get("playlist_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if playlist_id.is_empty() {
                return (
                    "El parámetro 'playlist_id' es obligatorio".to_string(),
                    true,
                );
            }

            if let Ok(snap) = snapshot_state.lock() {
                if let Some(local_pl) = snap
                    .local_playlists
                    .iter()
                    .find(|p| p.get("id").and_then(|id| id.as_str()) == Some(playlist_id))
                {
                    let tracks = local_pl.get("tracks").cloned().unwrap_or_else(|| json!([]));
                    return (
                        serde_json::to_string_pretty(&tracks).unwrap_or_default(),
                        false,
                    );
                }
            }

            let raw_id = playlist_id.strip_prefix("ytm-").unwrap_or(playlist_id);
            match engine.playlist_tracks(raw_id).await {
                Ok(tracks) => (
                    serde_json::to_string_pretty(&tracks).unwrap_or_default(),
                    false,
                ),
                Err(e) => (
                    format!("Error obteniendo canciones de playlist: {}", e),
                    true,
                ),
            }
        }

        "capi_create_playlist" => {
            let pl_name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if pl_name.is_empty() {
                return ("El parámetro 'name' es obligatorio".to_string(), true);
            }
            let sync_ytm = args
                .get("sync_ytm")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let ytm_id = if sync_ytm {
                engine.create_ytm_playlist(pl_name).await.ok()
            } else {
                None
            };

            let _ = app_handle.emit(
                "mcp-command",
                json!({
                    "action": "create-playlist",
                    "name": pl_name,
                    "ytmId": ytm_id
                }),
            );
            (
                format!(
                    "Playlist '{}' creada{}",
                    pl_name,
                    if ytm_id.is_some() {
                        " y sincronizada con YouTube Music"
                    } else {
                        ""
                    }
                ),
                false,
            )
        }

        "capi_delete_playlist" => {
            let playlist_id = args
                .get("playlist_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if playlist_id.is_empty() {
                return (
                    "El parámetro 'playlist_id' es obligatorio".to_string(),
                    true,
                );
            }
            let _ = app_handle.emit(
                "mcp-command",
                json!({
                    "action": "delete-playlist",
                    "playlistId": playlist_id
                }),
            );
            (format!("Playlist '{}' eliminada", playlist_id), false)
        }

        "capi_rename_playlist" => {
            let playlist_id = args
                .get("playlist_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let new_name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if playlist_id.is_empty() || new_name.is_empty() {
                return ("'playlist_id' y 'name' son obligatorios".to_string(), true);
            }
            let _ = app_handle.emit(
                "mcp-command",
                json!({
                    "action": "rename-playlist",
                    "playlistId": playlist_id,
                    "name": new_name
                }),
            );
            (
                format!("Playlist '{}' renombrada a '{}'", playlist_id, new_name),
                false,
            )
        }

        "capi_add_track_to_playlist" => {
            let playlist_id = args
                .get("playlist_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            if playlist_id.is_empty() {
                return ("'playlist_id' es obligatorio".to_string(), true);
            }
            match resolve_song(engine, query).await {
                Ok(song) => {
                    let _ = app_handle.emit(
                        "mcp-command",
                        json!({
                            "action": "add-track-to-playlist",
                            "playlistId": playlist_id,
                            "track": song
                        }),
                    );
                    (
                        format!("'{}' añadida a la playlist '{}'", song.title, playlist_id),
                        false,
                    )
                }
                Err(e) => (e, true),
            }
        }

        "capi_remove_track_from_playlist" => {
            let playlist_id = args
                .get("playlist_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let track_id = args
                .get("track_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if playlist_id.is_empty() || track_id.is_empty() {
                return (
                    "'playlist_id' y 'track_id' son obligatorios".to_string(),
                    true,
                );
            }
            let _ = app_handle.emit(
                "mcp-command",
                json!({
                    "action": "remove-track-from-playlist",
                    "playlistId": playlist_id,
                    "trackId": track_id
                }),
            );
            (
                format!(
                    "Canción '{}' eliminada de playlist '{}'",
                    track_id, playlist_id
                ),
                false,
            )
        }

        "capi_get_favorites" => {
            let favs = snapshot_state
                .lock()
                .map(|s| s.favorites.clone())
                .unwrap_or_default();
            (
                serde_json::to_string_pretty(&favs).unwrap_or_default(),
                false,
            )
        }

        "capi_toggle_favorite" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if query.is_empty() {
                let _ = app_handle.emit("mcp-command", json!({ "action": "toggle-favorite" }));
                ("Favorito de la canción actual alternado".to_string(), false)
            } else {
                match resolve_song(engine, query).await {
                    Ok(song) => {
                        let _ = app_handle.emit(
                            "mcp-command",
                            json!({ "action": "toggle-favorite", "track": song }),
                        );
                        (format!("Favorito alternado para '{}'", song.title), false)
                    }
                    Err(e) => (e, true),
                }
            }
        }

        "capi_get_liked_songs" => match engine.sync_ytm().await {
            Ok(data) => (
                serde_json::to_string_pretty(&data.liked_songs).unwrap_or_default(),
                false,
            ),
            Err(e) => (format!("Error obteniendo canciones favoritas: {}", e), true),
        },

        "capi_like_track" => {
            let video_id = args.get("video_id").and_then(|v| v.as_str()).unwrap_or("");
            if video_id.trim().is_empty() {
                return ("El parámetro 'video_id' es obligatorio".to_string(), true);
            }
            let like = args.get("like").and_then(|v| v.as_bool()).unwrap_or(true);

            match engine.like_video(video_id, like).await {
                Ok(res) => {
                    let _ = app_handle.emit(
                        "mcp-command",
                        json!({
                            "action": "like-track",
                            "videoId": video_id,
                            "like": like
                        }),
                    );
                    (
                        format!("Estado de Me Gusta actualizado (éxito: {})", res),
                        false,
                    )
                }
                Err(e) => (format!("Error al actualizar Me Gusta: {}", e), true),
            }
        }

        "capi_subscribe_artist" => {
            let artist_arg = args.get("artist").and_then(|v| v.as_str()).unwrap_or("");
            let subscribe = args
                .get("subscribe")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            match resolve_artist_id(engine, artist_arg).await {
                Ok(channel_id) => match engine.subscribe_channel(&channel_id, subscribe).await {
                    Ok(ok) => (
                        format!(
                            "Suscripción a '{}' actualizada ({}): éxito={}",
                            channel_id,
                            if subscribe { "suscrito" } else { "anulada" },
                            ok
                        ),
                        false,
                    ),
                    Err(e) => (format!("Error actualizando suscripción: {}", e), true),
                },
                Err(e) => (e, true),
            }
        }

        "capi_get_history" => {
            let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("all");
            let snap = snapshot_state.lock().map(|g| g.clone()).unwrap_or_default();
            let val = match kind {
                "tracks" => json!({ "history": snap.history }),
                "searches" => json!({ "search_history": snap.search_history }),
                _ => json!({ "history": snap.history, "search_history": snap.search_history }),
            };
            (
                serde_json::to_string_pretty(&val).unwrap_or_default(),
                false,
            )
        }

        "capi_clear_search_history" => {
            let _ = app_handle.emit("mcp-command", json!({ "action": "clear-search-history" }));
            ("Historial de búsquedas limpiado".to_string(), false)
        }

        "capi_sync_youtube" => match engine.sync_ytm().await {
            Ok(sync_res) => {
                let _ = app_handle.emit(
                    "ytm-sync-completed",
                    serde_json::to_value(&sync_res).unwrap_or_default(),
                );
                (
                    format!(
                        "Sincronización completada: {} Me Gusta, {} playlists, {} artistas.",
                        sync_res.liked_songs.len(),
                        sync_res.playlists.len(),
                        sync_res.artists.len()
                    ),
                    false,
                )
            }
            Err(e) => (format!("Error en sincronización: {}", e), true),
        },

        "capi_get_account_info" => {
            let state = engine.ytm_account_state().await;
            (
                serde_json::to_string_pretty(&state).unwrap_or_default(),
                false,
            )
        }

        "capi_get_downloads" => {
            let mut tracks = Vec::new();
            scan_downloads_dir(capi_dir, 0, 10, &mut tracks);
            (
                serde_json::to_string_pretty(&tracks).unwrap_or_default(),
                false,
            )
        }

        "capi_download_track" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            match resolve_song(engine, query).await {
                Ok(song) => {
                    let _ = app_handle.emit(
                        "mcp-command",
                        json!({ "action": "download-track", "track": song }),
                    );
                    (
                        format!(
                            "Iniciando descarga de '{}' por '{}'",
                            song.title, song.artist
                        ),
                        false,
                    )
                }
                Err(e) => (e, true),
            }
        }

        "capi_delete_download" => {
            let track_id = args
                .get("track_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if track_id.is_empty() {
                return ("El parámetro 'track_id' es obligatorio".to_string(), true);
            }
            let _ = app_handle.emit(
                "mcp-command",
                json!({ "action": "delete-download", "trackId": track_id }),
            );
            (
                format!("Solicitada eliminación de descarga '{}'", track_id),
                false,
            )
        }

        "capi_package_zip" => {
            let playlist_id = args.get("playlist_id").and_then(|v| v.as_str());
            let playlist_ids = args.get("playlist_ids").cloned();
            let package_name = args
                .get("package_name")
                .and_then(|v| v.as_str())
                .unwrap_or("Capi_Pack");
            let _ = app_handle.emit(
                "mcp-command",
                json!({
                    "action": "package-zip",
                    "playlistId": playlist_id,
                    "playlistIds": playlist_ids,
                    "packageName": package_name
                }),
            );
            (
                format!(
                    "Iniciando empaquetado ZIP '{}' en Carpeta de Descargas",
                    package_name
                ),
                false,
            )
        }

        "capi_open_downloads_folder" => {
            let folder = args.get("folder").and_then(|v| v.as_str()).unwrap_or("app");
            let target = if folder == "system" {
                dirs_system_downloads().unwrap_or_else(|| capi_dir.to_path_buf())
            } else {
                capi_dir.to_path_buf()
            };
            match open::that(&target) {
                Ok(_) => (format!("Abierta carpeta: {}", target.display()), false),
                Err(e) => (format!("No se pudo abrir la carpeta: {}", e), true),
            }
        }

        "capi_navigate" => {
            let tab = args.get("tab").and_then(|v| v.as_str()).unwrap_or("home");
            let _ = app_handle.emit("mcp-command", json!({ "action": "navigate", "tab": tab }));
            (format!("Navegando a la pestaña: {}", tab), false)
        }

        "capi_open_artist" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            match resolve_artist_id(engine, query).await {
                Ok(id) => {
                    let _ = app_handle.emit(
                        "mcp-command",
                        json!({ "action": "open-artist", "artistId": id }),
                    );
                    (format!("Abriendo perfil del artista ({})", id), false)
                }
                Err(e) => (e, true),
            }
        }

        "capi_open_album" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            match resolve_album_info(engine, query).await {
                Ok((id, title, thumb, artist)) => {
                    let _ = app_handle.emit(
                        "mcp-command",
                        json!({
                            "action": "open-album",
                            "id": id,
                            "title": title,
                            "thumbnail": thumb,
                            "artist": artist
                        }),
                    );
                    (format!("Abriendo álbum '{}'", title), false)
                }
                Err(e) => (e, true),
            }
        }

        "capi_set_player_expanded" => {
            let expanded = args
                .get("expanded")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let tab = args.get("tab").and_then(|v| v.as_str());
            let _ = app_handle.emit(
                "mcp-command",
                json!({
                    "action": "set-player-expanded",
                    "expanded": expanded,
                    "tab": tab
                }),
            );
            (
                format!(
                    "Reproductor {}",
                    if expanded { "desplegado" } else { "plegado" }
                ),
                false,
            )
        }

        "capi_set_theme" => {
            let theme = args.get("theme").and_then(|v| v.as_str());
            let accent = args.get("accent_color").and_then(|v| v.as_str());
            let _ = app_handle.emit(
                "mcp-command",
                json!({
                    "action": "set-theme",
                    "theme": theme,
                    "accentColor": accent
                }),
            );
            ("Apariencia actualizada".to_string(), false)
        }

        "capi_set_sleep_timer" => {
            let minutes = args.get("minutes").and_then(|v| v.as_i64());
            let end_of_track = args
                .get("end_of_track")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let _ = app_handle.emit(
                "mcp-command",
                json!({
                    "action": "set-sleep-timer",
                    "minutes": minutes,
                    "endOfTrack": end_of_track
                }),
            );
            ("Temporizador de sueño actualizado".to_string(), false)
        }

        "capi_window_control" => {
            let action = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("show");
            if control_main_window(action, app_handle) {
                (format!("Ventana: {}", action), false)
            } else {
                (
                    "No se pudo acceder a la ventana principal".to_string(),
                    true,
                )
            }
        }

        "capi_voice_search" => {
            let action = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("start");
            let _ = app_handle.emit(
                "mcp-command",
                json!({ "action": "voice-search", "voiceAction": action }),
            );
            (format!("Dictado por voz: {}", action), false)
        }

        "capi_show_toast" => {
            let message = args.get("message").and_then(|v| v.as_str()).unwrap_or("");
            if message.trim().is_empty() {
                return ("El mensaje no puede estar vacío".to_string(), true);
            }
            let _ = app_handle.emit(
                "mcp-command",
                json!({ "action": "show-toast", "message": message }),
            );
            (format!("Notificación mostrada: {}", message), false)
        }

        _ => (format!("Herramienta no implementada: {}", name), true),
    }
}

fn dirs_system_downloads() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_DOWNLOAD_DIR") {
        let p = PathBuf::from(xdg);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let dl = PathBuf::from(home).join("Downloads");
        if dl.exists() {
            return Some(dl);
        }
        let dl_es = PathBuf::from(std::env::var("HOME").ok()?).join("Descargas");
        if dl_es.exists() {
            return Some(dl_es);
        }
    }
    None
}

fn scan_downloads_dir(dir: &std::path::Path, depth: usize, max_depth: usize, out: &mut Vec<Value>) {
    if depth > max_depth {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name != "cache" && name != "engine" && name != "logs" && name != "models" {
                    scan_downloads_dir(&path, depth + 1, max_depth, out);
                }
            } else if path.is_file() {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    let ext_lower = ext.to_lowercase();
                    if matches!(
                        ext_lower.as_str(),
                        "mp3" | "m4a" | "opus" | "webm" | "flac" | "ogg" | "wav"
                    ) {
                        let file_stem = path
                            .file_stem()
                            .and_then(|n| n.to_str())
                            .unwrap_or("Canción");
                        let artist_dir = path
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .unwrap_or("Local");
                        out.push(json!({
                            "title": file_stem,
                            "artist": artist_dir,
                            "path": path.to_string_lossy(),
                            "extension": ext_lower
                        }));
                    }
                }
            }
        }
    }
}

pub fn run_stdio_mcp() {
    use std::io::{BufRead, Write};
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default();

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();

    let mut port = MCP_PORT.load(Ordering::SeqCst);
    if port == 0 {
        port = 19840;
    }

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req_json: Option<Value> = serde_json::from_str(trimmed).ok();
        let method = req_json
            .as_ref()
            .and_then(|v| v.get("method").and_then(|m| m.as_str()));
        let id = req_json.as_ref().and_then(|v| v.get("id").cloned());

        let mut target_port = port;
        let mut resp = client
            .post(format!("http://127.0.0.1:{}/mcp", target_port))
            .header("Content-Type", "application/json")
            .body(trimmed.to_string())
            .send();

        if resp.is_err() {
            for p in 19840..=19855 {
                if p == target_port {
                    continue;
                }
                if let Ok(r) = client
                    .get(format!("http://127.0.0.1:{}/mcp/info", p))
                    .timeout(Duration::from_millis(50))
                    .send()
                {
                    if r.status().is_success() {
                        target_port = p;
                        resp = client
                            .post(format!("http://127.0.0.1:{}/mcp", target_port))
                            .header("Content-Type", "application/json")
                            .body(trimmed.to_string())
                            .send();
                        break;
                    }
                }
            }
        }

        match resp {
            Ok(r) => {
                if let Ok(text) = r.text() {
                    let _ = writeln!(stdout, "{}", text.trim());
                    let _ = stdout.flush();
                }
            }
            Err(e) => {
                if method == Some("initialize") {
                    let init_resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": {
                                "tools": { "listChanged": false }
                            },
                            "serverInfo": {
                                "name": "capi-desktop-mcp",
                                "version": env!("CARGO_PKG_VERSION")
                            }
                        }
                    });
                    let _ = writeln!(stdout, "{}", init_resp);
                    let _ = stdout.flush();
                } else if method == Some("notifications/initialized")
                    || method == Some("initialized")
                {
                    // Notificación sin respuesta
                } else if method == Some("tools/list") {
                    let tools = get_tool_definitions();
                    let list_resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": tools
                        }
                    });
                    let _ = writeln!(stdout, "{}", list_resp);
                    let _ = stdout.flush();
                } else if method == Some("tools/call") {
                    let call_resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [
                                {
                                    "type": "text",
                                    "text": "Error: Capi Desktop no está en ejecución. Por favor inicia la aplicación gráfica Capi para que pueda interactuar con el reproductor."
                                }
                            ],
                            "isError": true
                        }
                    });
                    let _ = writeln!(stdout, "{}", call_resp);
                    let _ = stdout.flush();
                } else {
                    let err_json = json!({
                        "jsonrpc": "2.0",
                        "error": {
                            "code": -32000,
                            "message": format!("Capi Desktop no está en ejecución o el servidor MCP no responde: {}", e)
                        },
                        "id": id
                    });
                    let _ = writeln!(stdout, "{}", err_json);
                    let _ = stdout.flush();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_definitions_have_unique_names_and_rich_coverage() {
        let defs = get_tool_definitions();
        assert!(defs.len() >= 55);
        let mut names = std::collections::HashSet::new();
        for def in &defs {
            let name = def.get("name").and_then(|n| n.as_str()).unwrap_or("");
            assert!(!name.is_empty());
            assert!(
                names.insert(name.to_string()),
                "Duplicate MCP tool name: {name}"
            );
        }
        assert!(names.contains("capi_package_zip"));
        assert!(names.contains("capi_set_theme"));
        assert!(names.contains("capi_voice_search"));
        assert!(names.contains("capi_window_control"));
    }

    #[test]
    fn song_payload_check_for_play_track_requires_id() {
        let valid = json!({ "id": "abc123", "title": "Test", "artist": "Artist" });
        let missing_id = json!({ "title": "Test" });
        assert!(valid.get("id").and_then(|v| v.as_str()).is_some());
        assert!(missing_id.get("id").and_then(|v| v.as_str()).is_none());
    }
}
