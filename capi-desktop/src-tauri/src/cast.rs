use crate::{
    handle_http_connection, HttpServerContext, LocalRoots, MediaState, ACTIVE_PROXY_CONNECTIONS,
    MAX_PROXY_CONNECTIONS,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

const LOGO_PNG: &[u8] = include_bytes!("../icons/128x128@2x.png");

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DispositivoCastDTO {
    pub id: String,
    pub name: String,
    pub r#type: String,
    pub model: String,
    pub ip: String,
    pub port: u16,
    pub location: Option<String>,
    pub control_url: Option<String>,
    #[serde(default)]
    pub rendering_control_url: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CastServerInfo {
    pub active: bool,
    pub port: u16,
    pub token: String,
    pub lan_ip: String,
    pub tv_url: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TransmitResult {
    pub ok: bool,
    pub direct_cast: bool,
    pub method: String,
    pub tv_url: String,
    pub message: String,
}

#[derive(Clone, Debug)]
pub enum CastV2Command {
    Load {
        stream_url: String,
        content_type: String,
        title: String,
        artist: String,
        album: String,
        thumbnail: String,
        position: f64,
    },
    Play,
    Pause,
    Seek(f64),
    SetVolume(f64),
    Stop,
}

#[derive(Clone)]
pub enum ActiveCastTarget {
    Chromecast {
        ip: String,
        cmd_tx: mpsc::Sender<CastV2Command>,
    },
    Dlna {
        av_transport_url: String,
        rendering_control_url: Option<String>,
    },
    WebOs {
        ip: String,
    },
    TvBrowser,
}

pub struct CastServerState {
    pub active: Arc<AtomicBool>,
    pub port: Arc<Mutex<Option<u16>>>,
    pub token: Arc<Mutex<String>>,
    pub cast_volume: Arc<Mutex<f64>>,
    pub capi_dir: PathBuf,
    pub local_port: u16,
    pub local_token: String,
    pub app: tauri::AppHandle,
    pub media_state: Arc<Mutex<MediaState>>,
    pub(crate) roots: LocalRoots,
    pub http_client: reqwest::blocking::Client,
    pub active_target: Arc<tokio::sync::Mutex<Option<ActiveCastTarget>>>,
}

impl CastServerState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        capi_dir: PathBuf,
        local_port: u16,
        local_token: String,
        app: tauri::AppHandle,
        media_state: Arc<Mutex<MediaState>>,
        roots: LocalRoots,
        http_client: reqwest::blocking::Client,
    ) -> Self {
        Self {
            active: Arc::new(AtomicBool::new(false)),
            port: Arc::new(Mutex::new(None)),
            token: Arc::new(Mutex::new(String::new())),
            cast_volume: Arc::new(Mutex::new(1.0)),
            capi_dir,
            local_port,
            local_token,
            app,
            media_state,
            roots,
            http_client,
            active_target: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    pub fn get_cast_volume(&self) -> f64 {
        self.cast_volume.lock().map(|v| *v).unwrap_or(1.0)
    }

    pub fn set_cast_volume(&self, vol: f64) {
        if let Ok(mut g) = self.cast_volume.lock() {
            *g = vol.clamp(0.0, 1.0);
        }
    }

    pub fn ensure_started(&self, target_ip: Option<&str>) -> Result<CastServerInfo, String> {
        let lan_ip = target_ip
            .map(resolver_ip_local_para_tv)
            .filter(|ip| ip != "127.0.0.1")
            .unwrap_or_else(|| get_local_subnet_ips().0);

        if self.active.load(Ordering::SeqCst) {
            let port = self
                .port
                .lock()
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "Puerto cast no disponible".to_string())?;
            let token = self.token.lock().map_err(|e| e.to_string())?.clone();
            let tv_url = format!("http://{}:{}/tv?token={}", lan_ip, port, token);
            return Ok(CastServerInfo {
                active: true,
                port,
                token,
                lan_ip,
                tv_url,
            });
        }

        let port = (12771..12786)
            .find(|&p| TcpListener::bind(format!("0.0.0.0:{}", p)).is_ok())
            .ok_or_else(|| {
                "No se pudo abrir ningún puerto LAN en el rango 12771-12785".to_string()
            })?;
        let listener = TcpListener::bind(format!("0.0.0.0:{}", port))
            .map_err(|e| format!("No se pudo iniciar servidor LAN en puerto {}: {}", port, e))?;

        let raw_uuid = uuid::Uuid::new_v4().simple().to_string();
        let token = raw_uuid[..16].to_string();

        {
            let mut p_guard = self.port.lock().map_err(|e| e.to_string())?;
            *p_guard = Some(port);
        }
        {
            let mut t_guard = self.token.lock().map_err(|e| e.to_string())?;
            *t_guard = token.clone();
        }
        self.active.store(true, Ordering::SeqCst);

        let active_flag = self.active.clone();
        let ctx = HttpServerContext {
            capi_dir: self.capi_dir.clone(),
            client: self.http_client.clone(),
            app: self.app.clone(),
            media_state: self.media_state.clone(),
            token: token.clone(),
            roots: self.roots.clone(),
            is_lan_cast: true,
            local_port: self.local_port,
            local_token: self.local_token.clone(),
            cast_volume: self.cast_volume.clone(),
        };

        println!("[CAST] Servidor LAN iniciado en 0.0.0.0:{}", port);

        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                if !active_flag.load(Ordering::SeqCst) {
                    break;
                }
                if ACTIVE_PROXY_CONNECTIONS.load(Ordering::Relaxed) >= MAX_PROXY_CONNECTIONS {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }
                ACTIVE_PROXY_CONNECTIONS.fetch_add(1, Ordering::SeqCst);
                let conn_ctx = ctx.clone();
                std::thread::spawn(move || {
                    handle_http_connection(stream, conn_ctx);
                });
            }
            println!("[CAST] Servidor LAN detenido en puerto {}", port);
        });

        let tv_url = format!("http://{}:{}/tv?token={}", lan_ip, port, token);
        Ok(CastServerInfo {
            active: true,
            port,
            token,
            lan_ip,
            tv_url,
        })
    }

    pub fn stop_listener(&self) {
        let was_active = self.active.swap(false, Ordering::SeqCst);
        if was_active {
            if let Ok(mut p_guard) = self.port.lock() {
                if let Some(p) = p_guard.take() {
                    let _ = TcpStream::connect_timeout(
                        &SocketAddr::from(([127, 0, 0, 1], p)),
                        std::time::Duration::from_millis(150),
                    );
                }
            }
            if let Ok(mut t_guard) = self.token.lock() {
                t_guard.clear();
            }
        }
    }
}

pub fn logo_png_bytes() -> &'static [u8] {
    LOGO_PNG
}

pub fn resolver_ip_local_para_tv(target_ip: &str) -> String {
    if let Ok(target_addr) = format!("{}:80", target_ip).parse::<SocketAddr>() {
        if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
            if socket.connect(target_addr).is_ok() {
                if let Ok(local) = socket.local_addr() {
                    return local.ip().to_string();
                }
            }
        }
    }
    "127.0.0.1".to_string()
}

pub fn get_local_subnet_ips() -> (String, Vec<String>) {
    let mut local_ip = "127.0.0.1".to_string();
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("1.1.1.1:80").is_ok() {
            if let Ok(addr) = socket.local_addr() {
                local_ip = addr.ip().to_string();
            }
        }
    }

    let mut ips = Vec::new();
    let parts: Vec<&str> = local_ip.split('.').collect();
    if parts.len() == 4 {
        let prefix = format!("{}.{}.{}", parts[0], parts[1], parts[2]);
        for i in 1..=254 {
            ips.push(format!("{}.{}", prefix, i));
        }
    }
    (local_ip, ips)
}

pub fn rewrite_url_for_lan(
    raw_url: &str,
    lan_host: &str,
    local_port: u16,
    local_token: &str,
    cast_token: &str,
) -> String {
    if raw_url.is_empty() {
        return String::new();
    }
    let mut out = raw_url.to_string();
    let local_bases = [
        format!("http://127.0.0.1:{}", local_port),
        format!("http://localhost:{}", local_port),
    ];
    let target_base = format!("http://{}", lan_host);
    for base in &local_bases {
        if out.contains(base) {
            out = out.replace(base, &target_base);
        }
    }
    if out.contains("127.0.0.1") {
        let ip_only = lan_host.split(':').next().unwrap_or(lan_host);
        out = out.replace("127.0.0.1", ip_only);
    } else if out.contains("localhost") {
        let ip_only = lan_host.split(':').next().unwrap_or(lan_host);
        out = out.replace("localhost", ip_only);
    }
    if !local_token.is_empty() && !cast_token.is_empty() && out.contains(local_token) {
        out = out.replace(
            &format!("token={}", local_token),
            &format!("token={}", cast_token),
        );
    }
    out
}

pub fn infer_audio_mime(stream_url: &str) -> &'static str {
    let lower = stream_url.to_ascii_lowercase();
    if let Some(idx) = lower.find("url=") {
        let rest = &lower[idx + 4..];
        if rest.contains("mime%3daudio%2fwebm")
            || rest.contains("mime%3daudio%252fwebm")
            || rest.contains("mime=audio/webm")
        {
            return "audio/webm";
        }
        if rest.contains("mime%3daudio%2fmp4")
            || rest.contains("mime%3daudio%252fmp4")
            || rest.contains("mime=audio/mp4")
        {
            return "audio/mp4";
        }
    }
    if lower.contains(".mp3") {
        "audio/mpeg"
    } else if lower.contains(".flac") {
        "audio/flac"
    } else if lower.contains(".ogg") {
        "audio/ogg"
    } else if lower.contains(".wav") {
        "audio/wav"
    } else if lower.contains(".webm") || lower.contains(".opus") {
        "audio/webm"
    } else if lower.contains(".aac") {
        "audio/aac"
    } else {
        "audio/mp4"
    }
}

pub fn render_tv_html(token: &str) -> String {
    let html = r#"<!DOCTYPE html>
<html lang="es">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Capi TV</title>
  <link rel="preconnect" href="https://fonts.googleapis.com">
  <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
  <link href="https://fonts.googleapis.com/css2?family=Plus+Jakarta+Sans:wght@400;500;600;700;800;900&display=swap" rel="stylesheet">
  <style>
    * { margin: 0; padding: 0; box-sizing: border-box; }
    html, body {
      width: 100vw;
      height: 100vh;
      overflow: hidden;
      background: #07070a;
      font-family: 'Plus Jakarta Sans', -apple-system, BlinkMacSystemFont, sans-serif;
      color: #ffffff;
      user-select: none;
    }
    .bg-blur {
      position: fixed;
      inset: -18%;
      background-size: cover;
      background-position: center;
      filter: blur(100px) brightness(0.38) saturate(1.9);
      transform: scale(1.16);
      transition: background-image 1.1s ease, opacity 0.8s ease;
      z-index: 1;
    }
    .bg-overlay {
      position: fixed;
      inset: 0;
      background:
        radial-gradient(circle at 30% 45%, rgba(208, 188, 255, 0.10) 0%, rgba(0, 0, 0, 0.45) 50%, rgba(5, 5, 8, 0.90) 100%);
      z-index: 2;
    }
    .header {
      position: fixed;
      top: 36px;
      left: 48px;
      right: 48px;
      display: flex;
      align-items: center;
      justify-content: space-between;
      z-index: 10;
    }
    .brand {
      display: flex;
      align-items: center;
      gap: 14px;
    }
    .brand-logo {
      width: 44px;
      height: 44px;
      border-radius: 14px;
      overflow: hidden;
      box-shadow: 0 10px 30px rgba(0, 0, 0, 0.5), 0 0 24px rgba(208, 188, 255, 0.25);
      border: 1px solid rgba(255, 255, 255, 0.16);
      background: #14121b;
    }
    .brand-logo img {
      width: 100%;
      height: 100%;
      object-fit: cover;
      display: block;
    }
    .brand-text {
      font-size: 28px;
      font-weight: 900;
      letter-spacing: -0.04em;
      text-shadow: 0 2px 18px rgba(0,0,0,0.7);
    }
    .brand-tag {
      font-size: 12px;
      font-weight: 700;
      text-transform: uppercase;
      letter-spacing: 0.14em;
      padding: 4px 10px;
      border-radius: 999px;
      background: rgba(255, 255, 255, 0.10);
      border: 1px solid rgba(255, 255, 255, 0.15);
      color: #e6dcff;
    }
    .status-pill {
      display: flex;
      align-items: center;
      gap: 9px;
      padding: 8px 16px;
      border-radius: 999px;
      background: rgba(16, 16, 22, 0.55);
      backdrop-filter: blur(18px);
      border: 1px solid rgba(255, 255, 255, 0.12);
      font-size: 13px;
      font-weight: 600;
      color: rgba(255, 255, 255, 0.85);
    }
    .status-dot {
      width: 9px;
      height: 9px;
      border-radius: 50%;
      background: #4ade80;
      box-shadow: 0 0 12px #4ade80;
    }
    .status-dot.paused {
      background: #fbbf24;
      box-shadow: 0 0 10px #fbbf24;
    }
    .status-dot.idle {
      background: #a1a1aa;
      box-shadow: none;
    }
    .stage {
      position: relative;
      z-index: 5;
      width: 100vw;
      height: 100vh;
      padding: 110px 64px 72px;
      display: flex;
      align-items: center;
      justify-content: center;
      gap: clamp(32px, 5vw, 72px);
    }
    .cover-wrap {
      flex-shrink: 0;
      width: min(42vw, 56vh, 480px);
      height: min(42vw, 56vh, 480px);
      border-radius: 34px;
      overflow: hidden;
      background: #131318;
      border: 1.5px solid rgba(255, 255, 255, 0.18);
      box-shadow: 0 36px 96px rgba(0, 0, 0, 0.85), 0 0 80px rgba(208, 188, 255, 0.18);
      transition: transform 0.6s cubic-bezier(0.16, 1, 0.3, 1);
    }
    .cover-wrap.playing {
      transform: scale(1.02);
    }
    .cover-img {
      width: 100%;
      height: 100%;
      object-fit: cover;
      display: block;
    }
    .info-col {
      flex: 1;
      max-width: 680px;
      min-width: 0;
      display: flex;
      flex-direction: column;
      gap: 18px;
    }
    .track-title {
      font-size: clamp(28px, 3.7vw, 54px);
      font-weight: 800;
      line-height: 1.1;
      letter-spacing: -0.03em;
      display: -webkit-box;
      -webkit-line-clamp: 2;
      -webkit-box-orient: vertical;
      overflow: hidden;
      text-shadow: 0 4px 24px rgba(0, 0, 0, 0.55);
    }
    .track-artist {
      font-size: clamp(18px, 2.1vw, 28px);
      font-weight: 600;
      color: rgba(255, 255, 255, 0.78);
      white-space: nowrap;
      overflow: hidden;
      text-overflow: ellipsis;
    }
    .track-album {
      font-size: 14px;
      font-weight: 600;
      color: rgba(208, 188, 255, 0.85);
      letter-spacing: 0.02em;
    }
    .lyrics-box {
      margin-top: 6px;
      padding: 16px 20px;
      border-radius: 20px;
      background: rgba(255, 255, 255, 0.06);
      border: 1px solid rgba(255, 255, 255, 0.10);
      backdrop-filter: blur(18px);
      display: none;
      flex-direction: column;
      gap: 6px;
    }
    .lyrics-box.visible { display: flex; }
    .lyric-now {
      font-size: clamp(16px, 1.7vw, 23px);
      font-weight: 700;
      color: #ffffff;
      line-height: 1.3;
    }
    .lyric-next {
      font-size: clamp(13px, 1.3vw, 17px);
      font-weight: 500;
      color: rgba(255, 255, 255, 0.45);
      line-height: 1.3;
    }
    .progress-wrap {
      margin-top: 8px;
      display: flex;
      flex-direction: column;
      gap: 8px;
    }
    .progress-track {
      width: 100%;
      height: 7px;
      border-radius: 999px;
      background: rgba(255, 255, 255, 0.16);
      overflow: hidden;
    }
    .progress-fill {
      height: 100%;
      width: 0%;
      border-radius: 999px;
      background: linear-gradient(90deg, #d0bcff 0%, #ffffff 100%);
      transition: width 0.25s linear;
    }
    .time-row {
      display: flex;
      justify-content: space-between;
      font-size: 13px;
      font-weight: 600;
      color: rgba(255, 255, 255, 0.65);
      font-variant-numeric: tabular-nums;
    }
    .controls {
      margin-top: 6px;
      display: flex;
      align-items: center;
      gap: 14px;
    }
    .ctrl-btn {
      appearance: none;
      border: 1px solid rgba(255, 255, 255, 0.14);
      background: rgba(255, 255, 255, 0.08);
      color: #ffffff;
      border-radius: 999px;
      width: 52px;
      height: 52px;
      display: inline-flex;
      align-items: center;
      justify-content: center;
      cursor: pointer;
      transition: transform 0.15s ease, background 0.15s ease, border-color 0.15s ease;
    }
    .ctrl-btn.primary {
      width: 60px;
      height: 60px;
      background: #ffffff;
      color: #0b0b0f;
      border-color: #ffffff;
    }
    .ctrl-btn:hover, .ctrl-btn:focus-visible {
      outline: none;
      transform: scale(1.08);
      border-color: #d0bcff;
      box-shadow: 0 0 0 3px rgba(208, 188, 255, 0.35);
    }
    .ctrl-btn svg {
      width: 22px;
      height: 22px;
      fill: currentColor;
    }
    .unlock-banner {
      position: fixed;
      bottom: 28px;
      left: 50%;
      transform: translateX(-50%);
      z-index: 30;
      padding: 12px 24px;
      border-radius: 999px;
      background: rgba(208, 188, 255, 0.95);
      color: #140f24;
      font-size: 15px;
      font-weight: 800;
      box-shadow: 0 14px 40px rgba(0, 0, 0, 0.6);
      cursor: pointer;
      display: none;
      align-items: center;
      gap: 10px;
    }
    .unlock-banner.visible { display: flex; }
    @media (max-width: 860px) {
      .stage {
        flex-direction: column;
        text-align: center;
        padding: 96px 28px 40px;
        gap: 24px;
      }
      .cover-wrap {
        width: min(62vw, 38vh);
        height: min(62vw, 38vh);
      }
      .info-col { align-items: center; width: 100%; }
      .progress-wrap { width: 100%; }
      .header { top: 22px; left: 24px; right: 24px; }
    }
    audio { display: none; }
  </style>
</head>
<body>
  <div class="bg-blur" id="bgBlur"></div>
  <div class="bg-overlay"></div>

  <header class="header">
    <div class="brand">
      <div class="brand-logo">
        <img src="/logo.png?token=__CAPI_TOKEN__" alt="Capi">
      </div>
      <span class="brand-text">Capi</span>
      <span class="brand-tag">TV</span>
    </div>
    <div class="status-pill">
      <span class="status-dot idle" id="statusDot"></span>
      <span id="statusText">Esperando transmisión</span>
    </div>
  </header>

  <main class="stage">
    <div class="cover-wrap" id="coverWrap">
      <img id="coverImg" class="cover-img" src="/logo.png?token=__CAPI_TOKEN__" alt="Carátula">
    </div>

    <div class="info-col">
      <div>
        <h1 class="track-title" id="trackTitle">Listo para transmitir</h1>
        <p class="track-artist" id="trackArtist">Elige una canción en Capi desde tu compu</p>
        <p class="track-album" id="trackAlbum"></p>
      </div>

      <div class="lyrics-box" id="lyricsBox">
        <div class="lyric-now" id="lyricNow"></div>
        <div class="lyric-next" id="lyricNext"></div>
      </div>

      <div class="progress-wrap">
        <div class="progress-track">
          <div class="progress-fill" id="progressFill"></div>
        </div>
        <div class="time-row">
          <span id="timeElapsed">0:00</span>
          <span id="timeDuration">0:00</span>
        </div>
      </div>

      <div class="controls">
        <button class="ctrl-btn" id="btnPrev" title="Anterior" aria-label="Anterior">
          <svg viewBox="0 0 24 24"><path d="M6 6h2v12H6zm3.5 6l8.5 6V6z"/></svg>
        </button>
        <button class="ctrl-btn primary" id="btnPlayPause" title="Reproducir / Pausar" aria-label="Reproducir o Pausar">
          <svg id="iconPlay" viewBox="0 0 24 24"><path d="M8 5v14l11-7z"/></svg>
          <svg id="iconPause" viewBox="0 0 24 24" style="display:none"><path d="M6 19h4V5H6v14zm8-14v14h4V5h-4z"/></svg>
        </button>
        <button class="ctrl-btn" id="btnNext" title="Siguiente" aria-label="Siguiente">
          <svg viewBox="0 0 24 24"><path d="M6 18l8.5-6L6 6v12zM16 6v12h2V6h-2z"/></svg>
        </button>
      </div>
    </div>
  </main>

  <button class="unlock-banner" id="unlockBanner">
    Haz clic o presiona OK para activar el audio en la TV
  </button>

  <audio id="tvAudio" autoplay preload="auto"></audio>

  <script>
    const CAPI_TOKEN = "__CAPI_TOKEN__";
    const LOGO_URL = "/logo.png?token=" + encodeURIComponent(CAPI_TOKEN);
    const coverImg = document.getElementById('coverImg');
    const coverWrap = document.getElementById('coverWrap');
    const bgBlur = document.getElementById('bgBlur');
    const trackTitle = document.getElementById('trackTitle');
    const trackArtist = document.getElementById('trackArtist');
    const trackAlbum = document.getElementById('trackAlbum');
    const lyricsBox = document.getElementById('lyricsBox');
    const lyricNow = document.getElementById('lyricNow');
    const lyricNext = document.getElementById('lyricNext');
    const progressFill = document.getElementById('progressFill');
    const timeElapsed = document.getElementById('timeElapsed');
    const timeDuration = document.getElementById('timeDuration');
    const statusDot = document.getElementById('statusDot');
    const statusText = document.getElementById('statusText');
    const iconPlay = document.getElementById('iconPlay');
    const iconPause = document.getElementById('iconPause');
    const unlockBanner = document.getElementById('unlockBanner');
    const tvAudio = document.getElementById('tvAudio');

    let lastTrackKey = '';
    let lastRawThumb = '';
    let remoteState = { is_playing: false, position: 0, duration: 0 };
    let pendingSeek = null;

    function fmt(sec) {
      if (!sec || isNaN(sec) || sec < 0) return '0:00';
      const s = Math.floor(sec);
      const m = Math.floor(s / 60);
      const r = String(s % 60).padStart(2, '0');
      return `${m}:${r}`;
    }

    function tryPlayAudio() {
      if (!tvAudio.src) return;
      const p = tvAudio.play();
      if (p && typeof p.then === 'function') {
        p.then(() => {
          unlockBanner.classList.remove('visible');
        }).catch((err) => {
          if (err && err.name === 'NotAllowedError') {
            unlockBanner.classList.add('visible');
          }
        });
      }
    }

    coverImg.addEventListener('error', () => {
      if (lastRawThumb && lastRawThumb.startsWith('https://') && !coverImg.src.includes('/image?')) {
        const proxied = '/image?url=' + encodeURIComponent(lastRawThumb) + '&token=' + encodeURIComponent(CAPI_TOKEN);
        coverImg.src = proxied;
        bgBlur.style.backgroundImage = `url('${proxied}')`;
      } else if (coverImg.src !== LOGO_URL) {
        coverImg.src = LOGO_URL;
      }
    });

    tvAudio.addEventListener('loadedmetadata', () => {
      if (pendingSeek !== null && pendingSeek > 1.5) {
        try { tvAudio.currentTime = pendingSeek; } catch (_) {}
        pendingSeek = null;
      }
      if (remoteState.is_playing) tryPlayAudio();
    });

    async function sendCmd(path) {
      try {
        await fetch(path + (path.includes('?') ? '&' : '?') + 'token=' + encodeURIComponent(CAPI_TOKEN));
        setTimeout(sync, 180);
      } catch (_) {}
    }

    document.getElementById('btnPrev').addEventListener('click', () => sendCmd('/api/prev'));
    document.getElementById('btnPlayPause').addEventListener('click', () => {
      tryPlayAudio();
      sendCmd('/api/play-pause');
    });
    document.getElementById('btnNext').addEventListener('click', () => sendCmd('/api/next'));
    unlockBanner.addEventListener('click', tryPlayAudio);

    document.addEventListener('click', () => {
      if (remoteState.is_playing && tvAudio.paused && tvAudio.src) {
        tryPlayAudio();
      }
    });
    document.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' || e.key === ' ') {
        if (unlockBanner.classList.contains('visible')) {
          tryPlayAudio();
        }
      } else if (e.key === 'MediaPlayPause') {
        sendCmd('/api/play-pause');
      } else if (e.key === 'MediaTrackNext') {
        sendCmd('/api/next');
      } else if (e.key === 'MediaTrackPrevious') {
        sendCmd('/api/prev');
      }
    });

    async function sync() {
      try {
        const ctrl = new AbortController();
        const timer = setTimeout(() => ctrl.abort(), 1500);
        const res = await fetch('/api/state?token=' + encodeURIComponent(CAPI_TOKEN), { signal: ctrl.signal });
        clearTimeout(timer);
        if (!res.ok) return;
        const s = await res.json();
        if (!s) return;

        remoteState = s;

        if (s.title) {
          trackTitle.textContent = s.title;
          trackArtist.textContent = s.artist || 'Capi Music';
          trackAlbum.textContent = s.album || '';
          document.title = `${s.title} • Capi TV`;
        }

        if (s.thumbnail && s.thumbnail !== lastRawThumb) {
          lastRawThumb = s.thumbnail;
          coverImg.src = s.thumbnail;
          bgBlur.style.backgroundImage = `url('${s.thumbnail}')`;
        }

        if (s.lyric_line) {
          lyricsBox.classList.add('visible');
          lyricNow.textContent = s.lyric_line;
          lyricNext.textContent = s.next_lyric_line || '';
        } else {
          lyricsBox.classList.remove('visible');
        }

        const vol = typeof s.volume === 'number' ? Math.max(0, Math.min(1, s.volume)) : 1;
        if (Math.abs(tvAudio.volume - vol) > 0.01) {
          tvAudio.volume = vol;
        }

        const trackKey = (s.track_id || '') + '|' + (s.stream_url || '');
        if (s.stream_url && trackKey !== lastTrackKey) {
          lastTrackKey = trackKey;
          pendingSeek = s.position || 0;
          tvAudio.src = s.stream_url;
          if (s.is_playing) {
            tryPlayAudio();
          }
        } else if (s.stream_url) {
          if (s.is_playing) {
            if (tvAudio.paused) tryPlayAudio();
            if (tvAudio.readyState >= 1 && typeof s.position === 'number' && Math.abs(tvAudio.currentTime - s.position) > 3.0) {
              try { tvAudio.currentTime = s.position; } catch (_) {}
            }
          } else if (!tvAudio.paused) {
            tvAudio.pause();
          }
        }

        if (s.stream_url) {
          if (s.is_playing) {
            statusDot.className = 'status-dot';
            statusText.textContent = 'Transmitiendo desde Capi';
            coverWrap.classList.add('playing');
            iconPlay.style.display = 'none';
            iconPause.style.display = 'block';
          } else {
            statusDot.className = 'status-dot paused';
            statusText.textContent = 'En pausa';
            coverWrap.classList.remove('playing');
            iconPlay.style.display = 'block';
            iconPause.style.display = 'none';
          }
        } else {
          statusDot.className = 'status-dot idle';
          statusText.textContent = 'Esperando canción';
        }
      } catch (_) {}
    }

    setInterval(() => {
      const dur = remoteState.duration || (isFinite(tvAudio.duration) ? tvAudio.duration : 0) || 0;
      const cur = (tvAudio.src && !tvAudio.paused && tvAudio.currentTime > 0)
        ? tvAudio.currentTime
        : (remoteState.position || 0);
      timeElapsed.textContent = fmt(cur);
      timeDuration.textContent = fmt(dur);
      const pct = dur > 0 ? Math.max(0, Math.min(100, (cur / dur) * 100)) : 0;
      progressFill.style.width = pct.toFixed(2) + '%';
    }, 250);

    setInterval(sync, 800);
    sync();
  </script>
</body>
</html>"#;
    html.replace("__CAPI_TOKEN__", token)
}

// ─── XML & SSDP / mDNS Discovery Helpers ─────────────────────────────────────

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}", tag);
    let close = format!("</{}>", tag);
    let start_tag = xml.find(&open)?;
    let after_open = xml[start_tag + open.len()..].find('>')?;
    let content_start = start_tag + open.len() + after_open + 1;
    let content_end = xml[content_start..].find(&close)?;
    let val = xml[content_start..content_start + content_end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

pub fn extract_upnp_service_control_url(
    xml: &str,
    service_urn: &str,
    base_url: &str,
) -> Option<String> {
    let mut search_from = 0usize;
    while let Some(rel_start) = xml[search_from..].find("<service>") {
        let block_start = search_from + rel_start;
        let Some(rel_end) = xml[block_start..].find("</service>") else {
            break;
        };
        let block = &xml[block_start..block_start + rel_end + 10];
        if block.contains(service_urn) {
            if let Some(raw_ctrl) = extract_xml_tag(block, "controlURL") {
                if raw_ctrl.starts_with("http://") || raw_ctrl.starts_with("https://") {
                    return Some(raw_ctrl);
                }
                let trimmed_base = base_url.trim_end_matches('/');
                return Some(if raw_ctrl.starts_with('/') {
                    format!("{}{}", trimmed_base, raw_ctrl)
                } else {
                    format!("{}/{}", trimmed_base, raw_ctrl)
                });
            }
        }
        search_from = block_start + rel_end + 10;
    }
    None
}

fn base_url_from_location(loc: &str, fallback_ip: &str, fallback_port: u16) -> String {
    if let Ok(parsed) = reqwest::Url::parse(loc) {
        format!(
            "{}://{}:{}",
            parsed.scheme(),
            parsed.host_str().unwrap_or(fallback_ip),
            parsed.port_or_known_default().unwrap_or(fallback_port)
        )
    } else {
        format!("http://{}:{}", fallback_ip, fallback_port)
    }
}

fn classify_device_type(name: &str, model: &str) -> String {
    let combined = format!("{} {}", name, model).to_lowercase();
    if combined.contains("chromecast") || combined.contains("google cast") {
        "chromecast".to_string()
    } else if combined.contains("android tv")
        || combined.contains("google tv")
        || combined.contains("bravia")
        || combined.contains("shield")
    {
        "android_tv".to_string()
    } else if combined.contains("nest")
        || combined.contains("speaker")
        || combined.contains("sonos")
        || combined.contains("homepod")
        || combined.contains("soundbar")
    {
        "speaker".to_string()
    } else {
        "smart_tv".to_string()
    }
}

fn build_mdns_ptr_query(service: &str) -> Vec<u8> {
    let mut pkt = vec![
        0x00, 0x00, // ID
        0x00, 0x00, // Flags (standard query)
        0x00, 0x01, // QDCOUNT = 1
        0x00, 0x00, // ANCOUNT
        0x00, 0x00, // NSCOUNT
        0x00, 0x00, // ARCOUNT
    ];
    for label in service.split('.') {
        if !label.is_empty() && label.len() < 64 {
            pkt.push(label.len() as u8);
            pkt.extend_from_slice(label.as_bytes());
        }
    }
    pkt.push(0x00); // root label
    pkt.extend_from_slice(&12u16.to_be_bytes()); // QTYPE = PTR
    pkt.extend_from_slice(&0x8001u16.to_be_bytes()); // QCLASS = IN + QU (unicast reply)
    pkt
}

fn skip_dns_name(buf: &[u8], mut offset: usize) -> Option<usize> {
    let mut jumped = false;
    let mut end_offset = offset;
    let mut guard = 0;
    while offset < buf.len() && guard < 64 {
        guard += 1;
        let len = buf[offset];
        if len == 0 {
            if !jumped {
                end_offset = offset + 1;
            }
            return Some(end_offset);
        }
        if (len & 0xC0) == 0xC0 {
            if offset + 1 >= buf.len() {
                return None;
            }
            if !jumped {
                end_offset = offset + 2;
                jumped = true;
            }
            let ptr = (((len as usize) & 0x3F) << 8) | (buf[offset + 1] as usize);
            offset = ptr;
        } else {
            offset += 1 + (len as usize);
            if !jumped {
                end_offset = offset;
            }
        }
    }
    None
}

pub fn parse_mdns_googlecast_txt(buf: &[u8]) -> (Option<String>, Option<String>, Option<u16>) {
    if buf.len() < 12 {
        return (None, None, None);
    }
    let qdcount = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let ancount = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let nscount = u16::from_be_bytes([buf[8], buf[9]]) as usize;
    let arcount = u16::from_be_bytes([buf[10], buf[11]]) as usize;

    let mut offset = 12usize;
    for _ in 0..qdcount {
        let Some(next) = skip_dns_name(buf, offset) else {
            return (None, None, None);
        };
        if next + 4 > buf.len() {
            return (None, None, None);
        }
        offset = next + 4;
    }

    let mut friendly_name = None;
    let mut model_name = None;
    let mut srv_port = None;

    for _ in 0..(ancount + nscount + arcount) {
        let Some(after_name) = skip_dns_name(buf, offset) else {
            break;
        };
        if after_name + 10 > buf.len() {
            break;
        }
        let rtype = u16::from_be_bytes([buf[after_name], buf[after_name + 1]]);
        let rdlength = u16::from_be_bytes([buf[after_name + 8], buf[after_name + 9]]) as usize;
        let rdata_start = after_name + 10;
        let rdata_end = rdata_start + rdlength;
        if rdata_end > buf.len() {
            break;
        }
        let rdata = &buf[rdata_start..rdata_end];
        if rtype == 33 && rdata.len() >= 6 {
            // SRV record: priority(2), weight(2), port(2)
            srv_port = Some(u16::from_be_bytes([rdata[4], rdata[5]]));
        } else if rtype == 16 {
            // TXT record: length-prefixed key=val entries
            let mut pos = 0usize;
            while pos < rdata.len() {
                let l = rdata[pos] as usize;
                pos += 1;
                if pos + l > rdata.len() {
                    break;
                }
                if let Ok(entry) = std::str::from_utf8(&rdata[pos..pos + l]) {
                    if let Some(v) = entry.strip_prefix("fn=") {
                        if !v.trim().is_empty() {
                            friendly_name = Some(v.trim().to_string());
                        }
                    } else if let Some(v) = entry.strip_prefix("md=") {
                        if !v.trim().is_empty() {
                            model_name = Some(v.trim().to_string());
                        }
                    }
                }
                pos += l;
            }
        }
        offset = rdata_end;
    }

    (friendly_name, model_name, srv_port)
}

fn merge_device(map: &mut HashMap<String, DispositivoCastDTO>, incoming: DispositivoCastDTO) {
    if let Some(existing) = map.get_mut(&incoming.ip) {
        if (existing.name.starts_with("Smart TV (")
            || existing.name.starts_with("Dispositivo de Red ("))
            && !incoming.name.starts_with("Smart TV (")
            && !incoming.name.starts_with("Dispositivo de Red (")
        {
            existing.name = incoming.name;
        }
        if (existing.model == "Dispositivo de red" || existing.model.starts_with("Puerto "))
            && !incoming.model.is_empty()
            && !incoming.model.starts_with("Puerto ")
        {
            existing.model = incoming.model;
        }
        if existing.r#type == "smart_tv" && incoming.r#type != "smart_tv" {
            existing.r#type = incoming.r#type;
        }
        if existing.control_url.is_none() && incoming.control_url.is_some() {
            existing.control_url = incoming.control_url;
        }
        if existing.rendering_control_url.is_none() && incoming.rendering_control_url.is_some() {
            existing.rendering_control_url = incoming.rendering_control_url;
        }
        if existing.location.is_none() && incoming.location.is_some() {
            existing.location = incoming.location;
        }
        if incoming.port == 8008 || incoming.port == 8009 || incoming.port == 3000 {
            existing.port = incoming.port;
        }
    } else {
        map.insert(incoming.ip.clone(), incoming);
    }
}

#[cfg(target_os = "linux")]
fn parse_avahi_browse_output(output: &str, service_type: &str) -> Vec<DispositivoCastDTO> {
    let mut results = Vec::new();
    for line in output.lines() {
        if !line.starts_with("=;") {
            continue;
        }
        let cols: Vec<&str> = line.splitn(10, ';').collect();
        if cols.len() < 10 || cols[2] != "IPv4" {
            continue;
        }
        let instance_name = cols[3].replace("\\032", " ").replace("\\.", ".");
        let ip = cols[7].trim().to_string();
        let port: u16 = cols[8].trim().parse().unwrap_or(8009);
        if ip.is_empty() || ip == "127.0.0.1" {
            continue;
        }
        let txt_raw = cols[9];
        let mut fn_name: Option<String> = None;
        let mut md_name: Option<String> = None;
        for part in txt_raw.split('"') {
            let trimmed = part.trim();
            if let Some(v) = trimmed.strip_prefix("fn=") {
                if !v.trim().is_empty() {
                    fn_name = Some(v.trim().to_string());
                }
            } else if let Some(v) = trimmed.strip_prefix("md=") {
                if !v.trim().is_empty() {
                    md_name = Some(v.trim().to_string());
                }
            }
        }

        if service_type == "_googlecast._tcp" {
            let name = fn_name.unwrap_or_else(|| instance_name.clone());
            let model = md_name.unwrap_or_else(|| "Google Cast".to_string());
            let dev_type = classify_device_type(&name, &model);
            results.push(DispositivoCastDTO {
                id: format!("{}_{}", ip, port),
                name,
                r#type: if dev_type == "smart_tv" {
                    "chromecast".to_string()
                } else {
                    dev_type
                },
                model,
                ip: ip.clone(),
                port,
                location: Some(format!("http://{}:8008/setup/eureka_info", ip)),
                control_url: None,
                rendering_control_url: None,
            });
        } else if service_type == "_androidtvremote2._tcp" {
            results.push(DispositivoCastDTO {
                id: format!("{}_8009", ip),
                name: instance_name,
                r#type: "android_tv".to_string(),
                model: "Android TV / Google TV".to_string(),
                ip: ip.clone(),
                port: 8009,
                location: Some(format!("http://{}:8008/setup/eureka_info", ip)),
                control_url: None,
                rendering_control_url: None,
            });
        }
    }
    results
}

#[cfg(target_os = "linux")]
async fn discover_via_avahi() -> Vec<DispositivoCastDTO> {
    let mut found = Vec::new();
    for service in ["_googlecast._tcp", "_androidtvremote2._tcp"] {
        let mut ran_ok = false;
        if let Ok(Ok(out)) = tokio::time::timeout(
            std::time::Duration::from_millis(400),
            tokio::process::Command::new("avahi-browse")
                .args(["-c", "-r", "-p", service])
                .output(),
        )
        .await
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let parsed = parse_avahi_browse_output(&text, service);
                if !parsed.is_empty() {
                    found.extend(parsed);
                    ran_ok = true;
                }
            }
        }
        if !ran_ok && service == "_googlecast._tcp" {
            if let Ok(Ok(out)) = tokio::time::timeout(
                std::time::Duration::from_millis(1400),
                tokio::process::Command::new("avahi-browse")
                    .args(["-t", "-r", "-p", service])
                    .output(),
            )
            .await
            {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    found.extend(parse_avahi_browse_output(&text, service));
                }
            }
        }
    }
    found
}

#[tauri::command]
pub async fn descubrir_dispositivos_cast() -> Result<Vec<DispositivoCastDTO>, String> {
    let mut device_map: HashMap<String, DispositivoCastDTO> = HashMap::new();

    // 1. SSDP Discovery (collect all replies per IP and fetch descriptors)
    let ssdp_requests = [
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n",
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:schemas-upnp-org:service:AVTransport:1\r\n\r\n",
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:dial-multiscreen-org:service:dial:1\r\n\r\n",
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: ssdp:all\r\n\r\n",
    ];

    let mut ssdp_locations: HashSet<(String, u16, Option<String>)> = HashSet::new();
    if let Ok(socket) = tokio::net::UdpSocket::bind("0.0.0.0:0").await {
        let _ = socket.set_broadcast(true);
        if let Ok(target_addr) = "239.255.255.250:1900".parse::<SocketAddr>() {
            for req in ssdp_requests {
                let _ = socket.send_to(req.as_bytes(), target_addr).await;
            }
            let mut buf = [0u8; 4096];
            let start = std::time::Instant::now();
            let timeout_dur = std::time::Duration::from_millis(1400);
            while start.elapsed() < timeout_dur {
                let remaining = timeout_dur.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    break;
                }
                if let Ok(Ok((len, peer))) =
                    tokio::time::timeout(remaining, socket.recv_from(&mut buf)).await
                {
                    if let Ok(resp_str) = std::str::from_utf8(&buf[..len]) {
                        let mut location: Option<String> = None;
                        for line in resp_str.lines() {
                            if line.to_ascii_lowercase().starts_with("location:") {
                                location = Some(line[9..].trim().to_string());
                            }
                        }
                        ssdp_locations.insert((peer.ip().to_string(), peer.port(), location));
                    }
                }
            }
        }
    }

    let http_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(800))
        .build()
        .unwrap_or_default();

    let ssdp_futs = ssdp_locations.into_iter().map(|(ip, peer_port, location)| {
        let client = http_client.clone();
        async move {
            let mut dev_name = format!("Smart TV ({})", ip);
            let mut dev_model = "Dispositivo de red".to_string();
            let mut control_url = None;
            let mut rendering_control_url = None;
            let mut loc_port = peer_port;

            if let Some(ref loc) = location {
                if let Ok(parsed) = reqwest::Url::parse(loc) {
                    if let Some(p) = parsed.port_or_known_default() {
                        loc_port = p;
                    }
                }
                if let Ok(xml_resp) = client.get(loc).send().await {
                    if let Ok(xml_body) = xml_resp.text().await {
                        if let Some(name) = extract_xml_tag(&xml_body, "friendlyName") {
                            dev_name = name;
                        }
                        if let Some(model) = extract_xml_tag(&xml_body, "modelName") {
                            dev_model = model;
                        }
                        let base = base_url_from_location(loc, &ip, loc_port);
                        control_url = extract_upnp_service_control_url(
                            &xml_body,
                            "urn:schemas-upnp-org:service:AVTransport:1",
                            &base,
                        );
                        rendering_control_url = extract_upnp_service_control_url(
                            &xml_body,
                            "urn:schemas-upnp-org:service:RenderingControl:1",
                            &base,
                        );
                    }
                }
            }

            let dev_type = classify_device_type(&dev_name, &dev_model);
            DispositivoCastDTO {
                id: format!("{}_{}", ip, loc_port),
                name: dev_name,
                r#type: dev_type,
                model: dev_model,
                ip,
                port: loc_port,
                location,
                control_url,
                rendering_control_url,
            }
        }
    });

    for dev in futures_util::future::join_all(ssdp_futs).await {
        merge_device(&mut device_map, dev);
    }

    // 2. mDNS Discovery for _googlecast._tcp.local (Chromecast / Google TV / Android TV)
    #[cfg(target_os = "linux")]
    {
        for dev in discover_via_avahi().await {
            merge_device(&mut device_map, dev);
        }
    }

    if let Ok(mdns_sock) = tokio::net::UdpSocket::bind("0.0.0.0:0").await {
        if let Ok(mdns_addr) = "224.0.0.251:5353".parse::<SocketAddr>() {
            let query = build_mdns_ptr_query("_googlecast._tcp.local");
            let _ = mdns_sock.send_to(&query, mdns_addr).await;
            let mut buf = [0u8; 4096];
            let start = std::time::Instant::now();
            let timeout_dur = std::time::Duration::from_millis(900);
            while start.elapsed() < timeout_dur {
                let remaining = timeout_dur.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    break;
                }
                if let Ok(Ok((len, peer))) =
                    tokio::time::timeout(remaining, mdns_sock.recv_from(&mut buf)).await
                {
                    let (fn_opt, md_opt, srv_port) = parse_mdns_googlecast_txt(&buf[..len]);
                    if fn_opt.is_some() || md_opt.is_some() || srv_port == Some(8009) {
                        let ip = peer.ip().to_string();
                        let name = fn_opt.unwrap_or_else(|| format!("Chromecast ({})", ip));
                        let model = md_opt.unwrap_or_else(|| "Google Cast".to_string());
                        let dev_type = if model.to_lowercase().contains("tv")
                            || name.to_lowercase().contains("tv")
                        {
                            "android_tv".to_string()
                        } else {
                            "chromecast".to_string()
                        };
                        merge_device(
                            &mut device_map,
                            DispositivoCastDTO {
                                id: format!("{}_8009", ip),
                                name,
                                r#type: dev_type,
                                model,
                                ip: ip.clone(),
                                port: srv_port.unwrap_or(8009),
                                location: Some(format!("http://{}:8008/setup/eureka_info", ip)),
                                control_url: None,
                                rendering_control_url: None,
                            },
                        );
                    }
                }
            }
        }
    }

    // 3. Two-phase throttled LAN subnet probe (avoids ARP storms on Wi-Fi)
    let (my_ip, subnet_ips) = get_local_subnet_ips();
    let subnet_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(800))
        .build()
        .unwrap_or_default();

    let probe_sem = Arc::new(tokio::sync::Semaphore::new(48));
    let mut alive_tasks = Vec::new();
    for ip in subnet_ips {
        if ip == my_ip {
            continue;
        }
        let sem = probe_sem.clone();
        alive_tasks.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await.ok()?;
            let sa: SocketAddr = format!("{}:8008", ip).parse().ok()?;
            match tokio::time::timeout(
                std::time::Duration::from_millis(350),
                tokio::net::TcpStream::connect(&sa),
            )
            .await
            {
                Ok(Ok(_)) => Some((ip, true)),
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    Some((ip, false))
                }
                _ => None,
            }
        }));
    }

    let mut alive_ips: Vec<(String, bool)> = Vec::new();
    for res in futures_util::future::join_all(alive_tasks)
        .await
        .into_iter()
        .flatten()
        .flatten()
    {
        alive_ips.push(res);
    }

    let mut scan_tasks = Vec::new();
    for (ip, port_8008_open) in alive_ips {
        let client_clone = subnet_client.clone();
        scan_tasks.push(tokio::spawn(async move {
            let ports: &[u16] = if port_8008_open {
                &[8008, 8009, 8001, 8060, 3000]
            } else {
                &[
                    8009, 8001, 8060, 3000, 7676, 9197, 49152, 49153, 52235, 1400,
                ]
            };
            let mut found_for_ip: Vec<DispositivoCastDTO> = Vec::new();
            for &port in ports {
                let Ok(sa) = format!("{}:{}", ip, port).parse::<SocketAddr>() else {
                    continue;
                };
                if let Ok(Ok(_)) = tokio::time::timeout(
                    std::time::Duration::from_millis(350),
                    tokio::net::TcpStream::connect(&sa),
                )
                .await
                {
                    if port == 8008 || port == 8009 {
                        let eureka_url = format!("http://{}:8008/setup/eureka_info", ip);
                        if let Ok(resp) = client_clone.get(&eureka_url).send().await {
                            if let Ok(text) = resp.text().await {
                                if let Ok(json_val) =
                                    serde_json::from_str::<serde_json::Value>(&text)
                                {
                                    let name = json_val
                                        .get("name")
                                        .and_then(|n| n.as_str())
                                        .unwrap_or("Chromecast / Google TV")
                                        .to_string();
                                    let model = json_val
                                        .get("device_info")
                                        .and_then(|d| d.get("model_name"))
                                        .and_then(|m| m.as_str())
                                        .unwrap_or("Chromecast")
                                        .to_string();
                                    let dev_type = classify_device_type(&name, &model);
                                    found_for_ip.push(DispositivoCastDTO {
                                        id: format!("{}_8009", ip),
                                        name,
                                        r#type: if dev_type == "smart_tv" {
                                            "chromecast".to_string()
                                        } else {
                                            dev_type
                                        },
                                        model,
                                        ip: ip.clone(),
                                        port: 8009,
                                        location: Some(eureka_url),
                                        control_url: None,
                                        rendering_control_url: None,
                                    });
                                    continue;
                                }
                            }
                        }
                        if port == 8009 {
                            found_for_ip.push(DispositivoCastDTO {
                                id: format!("{}_8009", ip),
                                name: format!("Google Cast ({})", ip),
                                r#type: "chromecast".to_string(),
                                model: "Chromecast / Android TV".to_string(),
                                ip: ip.clone(),
                                port: 8009,
                                location: None,
                                control_url: None,
                                rendering_control_url: None,
                            });
                        }
                    } else if port == 8001 {
                        let samsung_url = format!("http://{}:8001/api/v2/", ip);
                        if let Ok(resp) = client_clone.get(&samsung_url).send().await {
                            if let Ok(text) = resp.text().await {
                                if let Ok(json_val) =
                                    serde_json::from_str::<serde_json::Value>(&text)
                                {
                                    let name = json_val
                                        .get("name")
                                        .and_then(|n| n.as_str())
                                        .unwrap_or("Samsung Smart TV")
                                        .to_string();
                                    let model = json_val
                                        .get("device")
                                        .and_then(|d| d.get("modelName"))
                                        .and_then(|m| m.as_str())
                                        .unwrap_or("Samsung Tizen")
                                        .to_string();
                                    found_for_ip.push(DispositivoCastDTO {
                                        id: format!("{}_{}", ip, port),
                                        name,
                                        r#type: "smart_tv".to_string(),
                                        model,
                                        ip: ip.clone(),
                                        port,
                                        location: Some(samsung_url),
                                        control_url: None,
                                        rendering_control_url: None,
                                    });
                                    continue;
                                }
                            }
                        }
                    } else if port == 8060 {
                        let roku_url = format!("http://{}:8060/query/device-info", ip);
                        if let Ok(resp) = client_clone.get(&roku_url).send().await {
                            if let Ok(xml) = resp.text().await {
                                let name = extract_xml_tag(&xml, "friendly-device-name")
                                    .unwrap_or_else(|| "Roku TV".to_string());
                                found_for_ip.push(DispositivoCastDTO {
                                    id: format!("{}_{}", ip, port),
                                    name,
                                    r#type: "smart_tv".to_string(),
                                    model: "Roku OS".to_string(),
                                    ip: ip.clone(),
                                    port,
                                    location: Some(roku_url),
                                    control_url: None,
                                    rendering_control_url: None,
                                });
                                continue;
                            }
                        }
                    } else if port == 3000 {
                        found_for_ip.push(DispositivoCastDTO {
                            id: format!("{}_3000", ip),
                            name: format!("LG webOS TV ({})", ip),
                            r#type: "smart_tv".to_string(),
                            model: "LG webOS".to_string(),
                            ip: ip.clone(),
                            port: 3000,
                            location: None,
                            control_url: None,
                            rendering_control_url: None,
                        });
                    } else {
                        let desc_urls = [
                            format!("http://{}:{}/description.xml", ip, port),
                            format!("http://{}:{}/dev/0/desc.xml", ip, port),
                            format!("http://{}:{}/upnp/desc.xml", ip, port),
                            format!("http://{}:{}/dmr", ip, port),
                            format!("http://{}:{}/dmr.xml", ip, port),
                            format!("http://{}:{}/smp_4_", ip, port),
                            format!("http://{}:{}/xml/device_description.xml", ip, port),
                        ];
                        for d_url in desc_urls {
                            if let Ok(resp) = client_clone.get(&d_url).send().await {
                                if let Ok(xml) = resp.text().await {
                                    if !xml.contains("<root") && !xml.contains("AVTransport") {
                                        continue;
                                    }
                                    let name = extract_xml_tag(&xml, "friendlyName")
                                        .unwrap_or_else(|| format!("Smart TV ({})", ip));
                                    let model = extract_xml_tag(&xml, "modelName")
                                        .unwrap_or_else(|| "Smart TV / DLNA".to_string());
                                    let base = format!("http://{}:{}", ip, port);
                                    let control_url = extract_upnp_service_control_url(
                                        &xml,
                                        "urn:schemas-upnp-org:service:AVTransport:1",
                                        &base,
                                    );
                                    let rendering_control_url = extract_upnp_service_control_url(
                                        &xml,
                                        "urn:schemas-upnp-org:service:RenderingControl:1",
                                        &base,
                                    );
                                    let dev_type = classify_device_type(&name, &model);
                                    found_for_ip.push(DispositivoCastDTO {
                                        id: format!("{}_{}", ip, port),
                                        name,
                                        r#type: dev_type,
                                        model,
                                        ip: ip.clone(),
                                        port,
                                        location: Some(d_url),
                                        control_url,
                                        rendering_control_url,
                                    });
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            found_for_ip
        }));
    }

    for list in futures_util::future::join_all(scan_tasks)
        .await
        .into_iter()
        .flatten()
    {
        for dev in list {
            merge_device(&mut device_map, dev);
        }
    }

    let mut devices: Vec<DispositivoCastDTO> = device_map.into_values().collect();
    devices.sort_by_key(|a| a.name.to_lowercase());
    Ok(devices)
}

// ─── Minimal Google Cast V2 Protocol (Port 8009 TLS + Protobuf) ──────────────

fn write_varint(buf: &mut Vec<u8>, mut val: u64) {
    loop {
        let byte = (val & 0x7F) as u8;
        val >>= 7;
        if val == 0 {
            buf.push(byte);
            break;
        } else {
            buf.push(byte | 0x80);
        }
    }
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() && shift < 64 {
        let b = buf[*pos];
        *pos += 1;
        result |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
    None
}

fn write_pb_string(buf: &mut Vec<u8>, field_num: u8, s: &str) {
    write_varint(buf, ((field_num as u64) << 3) | 2);
    write_varint(buf, s.len() as u64);
    buf.extend_from_slice(s.as_bytes());
}

pub fn encode_cast_message(
    source_id: &str,
    destination_id: &str,
    namespace: &str,
    payload_utf8: &str,
) -> Vec<u8> {
    let mut pb = Vec::with_capacity(64 + payload_utf8.len());
    // field 1: protocol_version = 0 (CASTV2_1_0)
    write_varint(&mut pb, 1 << 3);
    write_varint(&mut pb, 0);
    // field 2: source_id
    write_pb_string(&mut pb, 2, source_id);
    // field 3: destination_id
    write_pb_string(&mut pb, 3, destination_id);
    // field 4: namespace
    write_pb_string(&mut pb, 4, namespace);
    // field 5: payload_type = 0 (STRING)
    write_varint(&mut pb, 5 << 3);
    write_varint(&mut pb, 0);
    // field 6: payload_utf8
    write_pb_string(&mut pb, 6, payload_utf8);

    let mut frame = Vec::with_capacity(4 + pb.len());
    frame.extend_from_slice(&(pb.len() as u32).to_be_bytes());
    frame.extend_from_slice(&pb);
    frame
}

#[derive(Debug, Default)]
pub struct DecodedCastMessage {
    pub source_id: String,
    pub destination_id: String,
    pub namespace: String,
    pub payload_utf8: String,
}

pub fn decode_cast_message(pb: &[u8]) -> Option<DecodedCastMessage> {
    let mut msg = DecodedCastMessage::default();
    let mut pos = 0usize;
    while pos < pb.len() {
        let tag = read_varint(pb, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match wire {
            0 => {
                let _ = read_varint(pb, &mut pos)?;
            }
            2 => {
                let len = read_varint(pb, &mut pos)? as usize;
                if pos + len > pb.len() {
                    return None;
                }
                let slice = &pb[pos..pos + len];
                pos += len;
                if let Ok(text) = std::str::from_utf8(slice) {
                    match field {
                        2 => msg.source_id = text.to_string(),
                        3 => msg.destination_id = text.to_string(),
                        4 => msg.namespace = text.to_string(),
                        6 => msg.payload_utf8 = text.to_string(),
                        _ => {}
                    }
                }
            }
            5 => {
                if pos + 4 > pb.len() {
                    return None;
                }
                pos += 4;
            }
            1 => {
                if pos + 8 > pb.len() {
                    return None;
                }
                pos += 8;
            }
            _ => return None,
        }
    }
    Some(msg)
}

async fn read_cast_frame<S: AsyncReadExt + Unpin>(
    stream: &mut S,
) -> Result<DecodedCastMessage, String> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| e.to_string())?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > 1_048_576 {
        return Err("Frame CastV2 inválido".to_string());
    }
    let mut pb = vec![0u8; len];
    stream
        .read_exact(&mut pb)
        .await
        .map_err(|e| e.to_string())?;
    decode_cast_message(&pb).ok_or_else(|| "Error decodificando protobuf CastV2".to_string())
}

async fn write_cast_frame<S: AsyncWriteExt + Unpin>(
    stream: &mut S,
    source_id: &str,
    destination_id: &str,
    namespace: &str,
    payload: &str,
) -> Result<(), String> {
    let frame = encode_cast_message(source_id, destination_id, namespace, payload);
    stream.write_all(&frame).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())
}

async fn connect_castv2_session(
    ip: &str,
    initial_cmd: CastV2Command,
) -> Result<mpsc::Sender<CastV2Command>, String> {
    let tcp = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        tokio::net::TcpStream::connect(format!("{}:8009", ip)),
    )
    .await
    .map_err(|_| "Timeout conectando al puerto 8009 de Chromecast".to_string())?
    .map_err(|e| format!("Error TCP 8009: {}", e))?;

    let native_tls_conn = native_tls::TlsConnector::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .map_err(|e| e.to_string())?;
    let tls_connector = tokio_native_tls::TlsConnector::from(native_tls_conn);
    let mut tls = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        tls_connector.connect(ip, tcp),
    )
    .await
    .map_err(|_| "Timeout TLS CastV2".to_string())?
    .map_err(|e| format!("Error TLS CastV2: {}", e))?;

    write_cast_frame(
        &mut tls,
        "sender-0",
        "receiver-0",
        "urn:x-cast:com.google.cast.tp.connection",
        r#"{"type":"CONNECT","origin":{}}"#,
    )
    .await?;

    write_cast_frame(
        &mut tls,
        "sender-0",
        "receiver-0",
        "urn:x-cast:com.google.cast.receiver",
        r#"{"type":"LAUNCH","appId":"CC1AD845","requestId":1}"#,
    )
    .await?;

    let mut transport_id: Option<String> = None;
    let mut session_id: Option<String> = None;
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_secs(12) {
        let msg =
            tokio::time::timeout(std::time::Duration::from_secs(6), read_cast_frame(&mut tls))
                .await
                .map_err(|_| "Timeout esperando respuesta de Chromecast".to_string())??;

        if msg.namespace == "urn:x-cast:com.google.cast.tp.heartbeat" {
            let _ = write_cast_frame(
                &mut tls,
                "sender-0",
                "receiver-0",
                "urn:x-cast:com.google.cast.tp.heartbeat",
                r#"{"type":"PONG"}"#,
            )
            .await;
            continue;
        }
        if msg.namespace == "urn:x-cast:com.google.cast.receiver" {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&msg.payload_utf8) {
                if let Some(apps) = val
                    .get("status")
                    .and_then(|s| s.get("applications"))
                    .and_then(|a| a.as_array())
                {
                    if let Some(app) = apps
                        .iter()
                        .find(|a| a.get("appId").and_then(|x| x.as_str()) == Some("CC1AD845"))
                    {
                        transport_id = app
                            .get("transportId")
                            .and_then(|x| x.as_str())
                            .map(str::to_string);
                        session_id = app
                            .get("sessionId")
                            .and_then(|x| x.as_str())
                            .map(str::to_string);
                        if transport_id.is_some() {
                            break;
                        }
                    }
                }
            }
        }
    }

    let transport = transport_id.ok_or_else(|| {
        "El dispositivo no devolvió transportId para Default Media Receiver".to_string()
    })?;

    write_cast_frame(
        &mut tls,
        "sender-0",
        &transport,
        "urn:x-cast:com.google.cast.tp.connection",
        r#"{"type":"CONNECT","origin":{}}"#,
    )
    .await?;

    let (cmd_tx, mut cmd_rx) = mpsc::channel::<CastV2Command>(16);
    let _ = cmd_tx.send(initial_cmd).await;

    tokio::spawn(async move {
        let mut req_id: u64 = 2;
        let mut media_session_id: Option<i64> = None;
        let mut last_load_payload: Option<serde_json::Value> = None;
        let mut tried_direct_fallback = false;
        let mut ping_interval = tokio::time::interval(std::time::Duration::from_secs(5));
        let mut read_buf: Vec<u8> = Vec::with_capacity(8192);
        let mut tmp = [0u8; 4096];

        loop {
            tokio::select! {
                _ = ping_interval.tick() => {
                    if write_cast_frame(
                        &mut tls,
                        "sender-0",
                        "receiver-0",
                        "urn:x-cast:com.google.cast.tp.heartbeat",
                        r#"{"type":"PING"}"#,
                    ).await.is_err() {
                        break;
                    }
                }
                read_res = tls.read(&mut tmp) => {
                    match read_res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            read_buf.extend_from_slice(&tmp[..n]);
                            while read_buf.len() >= 4 {
                                let frame_len = u32::from_be_bytes([
                                    read_buf[0], read_buf[1], read_buf[2], read_buf[3],
                                ]) as usize;
                                if frame_len == 0 || frame_len > 1_048_576 {
                                    return;
                                }
                                if read_buf.len() < 4 + frame_len {
                                    break;
                                }
                                let pb: Vec<u8> = read_buf.drain(..4 + frame_len).skip(4).collect();
                                let Some(msg) = decode_cast_message(&pb) else {
                                    continue;
                                };
                                if msg.namespace == "urn:x-cast:com.google.cast.tp.heartbeat"
                                    && msg.payload_utf8.contains("PING")
                                {
                                    let _ = write_cast_frame(
                                        &mut tls,
                                        "sender-0",
                                        "receiver-0",
                                        "urn:x-cast:com.google.cast.tp.heartbeat",
                                        r#"{"type":"PONG"}"#,
                                    ).await;
                                } else if msg.namespace == "urn:x-cast:com.google.cast.media" {
                                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&msg.payload_utf8) {
                                        let msg_type = v.get("type").and_then(|t| t.as_str());
                                        if msg_type == Some("LOAD_FAILED") || msg_type == Some("INVALID_REQUEST") {
                                            eprintln!("[CASTV2] Error en TV: {}", msg.payload_utf8);
                                            if msg_type == Some("LOAD_FAILED") && !tried_direct_fallback {
                                                tried_direct_fallback = true;
                                                if let Some(mut fallback_payload) = last_load_payload.clone() {
                                                    if let Some(cid) = fallback_payload
                                                        .get("media")
                                                        .and_then(|m| m.get("contentId"))
                                                        .and_then(|c| c.as_str())
                                                        .map(str::to_string)
                                                    {
                                                        if let Some((_, rest)) = cid.split_once("url=") {
                                                            let enc = rest
                                                                .split("&token=")
                                                                .next()
                                                                .unwrap_or(rest)
                                                                .split('&')
                                                                .next()
                                                                .unwrap_or("");
                                                            if let Ok(direct_url) = urlencoding::decode(enc) {
                                                                if direct_url.starts_with("https://") {
                                                                    req_id += 1;
                                                                    fallback_payload["requestId"] = serde_json::json!(req_id);
                                                                    fallback_payload["media"]["contentId"] = serde_json::json!(direct_url.into_owned());
                                                                    let _ = write_cast_frame(
                                                                        &mut tls,
                                                                        "sender-0",
                                                                        &transport,
                                                                        "urn:x-cast:com.google.cast.media",
                                                                        &fallback_payload.to_string(),
                                                                    ).await;
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        if let Some(arr) = v.get("status").and_then(|s| s.as_array()) {
                                            if let Some(first) = arr.first() {
                                                if let Some(msid) = first.get("mediaSessionId").and_then(|x| x.as_i64()) {
                                                    media_session_id = Some(msid);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                cmd_opt = cmd_rx.recv() => {
                    let Some(cmd) = cmd_opt else { break; };
                    req_id += 1;
                    match cmd {
                        CastV2Command::Load {
                            stream_url,
                            content_type,
                            title,
                            artist,
                            album,
                            thumbnail,
                            position,
                        } => {
                            tried_direct_fallback = false;
                            let images = if thumbnail.is_empty() {
                                serde_json::json!([])
                            } else {
                                serde_json::json!([{ "url": thumbnail }])
                            };
                            let payload = serde_json::json!({
                                "type": "LOAD",
                                "requestId": req_id,
                                "autoplay": true,
                                "currentTime": position.max(0.0),
                                "media": {
                                    "contentId": stream_url,
                                    "streamType": "BUFFERED",
                                    "contentType": content_type,
                                    "metadata": {
                                        "metadataType": 3,
                                        "title": title,
                                        "artist": artist,
                                        "albumArtist": artist,
                                        "albumName": album,
                                        "images": images
                                    }
                                }
                            });
                            last_load_payload = Some(payload.clone());
                            if write_cast_frame(
                                &mut tls,
                                "sender-0",
                                &transport,
                                "urn:x-cast:com.google.cast.media",
                                &payload.to_string(),
                            ).await.is_err() {
                                break;
                            }
                        }
                        CastV2Command::Play => {
                            if let Some(msid) = media_session_id {
                                let payload = serde_json::json!({
                                    "type": "PLAY",
                                    "requestId": req_id,
                                    "mediaSessionId": msid
                                });
                                let _ = write_cast_frame(
                                    &mut tls,
                                    "sender-0",
                                    &transport,
                                    "urn:x-cast:com.google.cast.media",
                                    &payload.to_string(),
                                ).await;
                            }
                        }
                        CastV2Command::Pause => {
                            if let Some(msid) = media_session_id {
                                let payload = serde_json::json!({
                                    "type": "PAUSE",
                                    "requestId": req_id,
                                    "mediaSessionId": msid
                                });
                                let _ = write_cast_frame(
                                    &mut tls,
                                    "sender-0",
                                    &transport,
                                    "urn:x-cast:com.google.cast.media",
                                    &payload.to_string(),
                                ).await;
                            }
                        }
                        CastV2Command::Seek(pos) => {
                            if let Some(msid) = media_session_id {
                                let payload = serde_json::json!({
                                    "type": "SEEK",
                                    "requestId": req_id,
                                    "mediaSessionId": msid,
                                    "currentTime": pos.max(0.0)
                                });
                                let _ = write_cast_frame(
                                    &mut tls,
                                    "sender-0",
                                    &transport,
                                    "urn:x-cast:com.google.cast.media",
                                    &payload.to_string(),
                                ).await;
                            }
                        }
                        CastV2Command::SetVolume(vol) => {
                            let payload = serde_json::json!({
                                "type": "SET_VOLUME",
                                "requestId": req_id,
                                "volume": { "level": vol.clamp(0.0, 1.0) }
                            });
                            let _ = write_cast_frame(
                                &mut tls,
                                "sender-0",
                                "receiver-0",
                                "urn:x-cast:com.google.cast.receiver",
                                &payload.to_string(),
                            ).await;
                        }
                        CastV2Command::Stop => {
                            if let Some(ref sid) = session_id {
                                let payload = serde_json::json!({
                                    "type": "STOP",
                                    "requestId": req_id,
                                    "sessionId": sid
                                });
                                let _ = write_cast_frame(
                                    &mut tls,
                                    "sender-0",
                                    "receiver-0",
                                    "urn:x-cast:com.google.cast.receiver",
                                    &payload.to_string(),
                                ).await;
                            }
                            break;
                        }
                    }
                }
            }
        }
    });

    Ok(cmd_tx)
}

// ─── Minimal RFC 6455 WebSocket Client for LG webOS SSAP (port 3000) ─────────

fn encode_ws_text_frame(text: &str) -> Vec<u8> {
    let payload = text.as_bytes();
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(0x81); // FIN + text frame
    if payload.len() < 126 {
        frame.push(0x80 | (payload.len() as u8));
    } else if payload.len() <= 65535 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    frame
}

async fn read_ws_text_frame(stream: &mut tokio::net::TcpStream) -> Result<String, String> {
    let mut hdr = [0u8; 2];
    stream
        .read_exact(&mut hdr)
        .await
        .map_err(|e| e.to_string())?;
    let masked = (hdr[1] & 0x80) != 0;
    let mut len = (hdr[1] & 0x7F) as u64;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream
            .read_exact(&mut ext)
            .await
            .map_err(|e| e.to_string())?;
        len = u16::from_be_bytes(ext) as u64;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream
            .read_exact(&mut ext)
            .await
            .map_err(|e| e.to_string())?;
        len = u64::from_be_bytes(ext);
    }
    if len > 1_048_576 {
        return Err("WS frame demasiado grande".to_string());
    }
    let mask_key = if masked {
        let mut m = [0u8; 4];
        stream.read_exact(&mut m).await.map_err(|e| e.to_string())?;
        Some(m)
    } else {
        None
    };
    let mut data = vec![0u8; len as usize];
    stream
        .read_exact(&mut data)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(m) = mask_key {
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn load_webos_client_key(capi_dir: &std::path::Path, ip: &str) -> Option<String> {
    let path = capi_dir.join("cast_keys.json");
    let content = std::fs::read_to_string(path).ok()?;
    let map: HashMap<String, String> = serde_json::from_str(&content).ok()?;
    map.get(ip).cloned()
}

fn save_webos_client_key(capi_dir: &std::path::Path, ip: &str, key: &str) {
    let path = capi_dir.join("cast_keys.json");
    let mut map: HashMap<String, String> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    map.insert(ip.to_string(), key.to_string());
    if let Ok(json) = serde_json::to_string_pretty(&map) {
        let _ = std::fs::write(path, json);
    }
}

async fn try_launch_webos_tv(
    ip: &str,
    tv_url: &str,
    capi_dir: &std::path::Path,
) -> Result<(), String> {
    let mut stream = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::net::TcpStream::connect(format!("{}:3000", ip)),
    )
    .await
    .map_err(|_| "Timeout conectando a LG webOS".to_string())?
    .map_err(|e| e.to_string())?;

    let ws_key = base64::engine::general_purpose::STANDARD.encode(uuid::Uuid::new_v4().as_bytes());
    let req = format!(
        "GET / HTTP/1.1\r\nHost: {}:3000\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
        ip, ws_key
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| e.to_string())?;

    let mut resp_buf = [0u8; 2048];
    let n = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        stream.read(&mut resp_buf),
    )
    .await
    .map_err(|_| "Timeout handshake WS LG webOS".to_string())?
    .map_err(|e| e.to_string())?;
    let resp_str = String::from_utf8_lossy(&resp_buf[..n]);
    if !resp_str.contains("101") {
        return Err("LG webOS no aceptó WebSocket".to_string());
    }

    let mut hasher = Sha1::new();
    hasher.update(format!("{}258EAFA5-E914-47DA-95CA-C5AB0DC85B11", ws_key).as_bytes());
    let _expected_accept = base64::engine::general_purpose::STANDARD.encode(hasher.finalize());

    let saved_key = load_webos_client_key(capi_dir, ip);
    let mut payload = serde_json::json!({
        "forcePairing": false,
        "pairingType": "PROMPT",
        "manifest": {
            "manifestVersion": 1,
            "appVersion": "1.0",
            "signed": {
                "created": "20240101",
                "appId": "com.capi.music",
                "vendorId": "com.capi",
                "localizedAppNames": { "": "Capi Music" },
                "localizedVendorNames": { "": "Capi" },
                "permissions": ["LAUNCH", "LAUNCH_WEBAPP", "CONTROL_AUDIO"]
            },
            "permissions": ["LAUNCH", "LAUNCH_WEBAPP", "CONTROL_AUDIO"]
        }
    });
    if let Some(ref key) = saved_key {
        payload["client-key"] = serde_json::Value::String(key.clone());
    }

    let reg_msg = serde_json::json!({
        "type": "register",
        "id": "capi_reg_1",
        "payload": payload
    });
    stream
        .write_all(&encode_ws_text_frame(&reg_msg.to_string()))
        .await
        .map_err(|e| e.to_string())?;

    let start = std::time::Instant::now();
    let mut registered = false;
    while start.elapsed() < std::time::Duration::from_secs(4) {
        let Ok(Ok(frame)) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_ws_text_frame(&mut stream),
        )
        .await
        else {
            break;
        };
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&frame) {
            if val.get("type").and_then(|t| t.as_str()) == Some("registered") {
                if let Some(new_key) = val
                    .get("payload")
                    .and_then(|p| p.get("client-key"))
                    .and_then(|k| k.as_str())
                {
                    save_webos_client_key(capi_dir, ip, new_key);
                }
                registered = true;
                break;
            }
        }
    }

    if !registered {
        return Err("Acepta el permiso en tu LG TV o usa el navegador de TV".to_string());
    }

    let open_msg = serde_json::json!({
        "type": "request",
        "id": "capi_open_1",
        "uri": "ssap://system.launcher/open",
        "payload": { "target": tv_url }
    });
    stream
        .write_all(&encode_ws_text_frame(&open_msg.to_string()))
        .await
        .map_err(|e| e.to_string())?;
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        read_ws_text_frame(&mut stream),
    )
    .await;

    Ok(())
}

// ─── DLNA SOAP Helpers ───────────────────────────────────────────────────────

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn format_dlna_time(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

async fn dlna_soap_post(
    client: &reqwest::Client,
    endpoint: &str,
    service: &str,
    action: &str,
    body_xml: &str,
) -> Result<(), String> {
    let resp = client
        .post(endpoint)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("SOAPAction", format!("\"{}#{}\"", service, action))
        .body(body_xml.to_string())
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(format!("DLNA {} HTTP {}", action, resp.status()))
    }
}

struct DlnaTrackMeta<'a> {
    stream_url: &'a str,
    title: &'a str,
    artist: &'a str,
    thumbnail: &'a str,
}

async fn send_dlna_play_track(
    client: &reqwest::Client,
    ip: &str,
    port: u16,
    control_url: Option<&str>,
    track: DlnaTrackMeta<'_>,
) -> Option<(String, Option<String>)> {
    let mut dlna_endpoints = Vec::new();
    let mut rendering_endpoint = None;
    if let Some(ctrl) = control_url {
        dlna_endpoints.push(ctrl.to_string());
    }

    let candidate_desc_urls = [
        format!("http://{}:{}/description.xml", ip, port),
        format!("http://{}:{}/dev/0/desc.xml", ip, port),
        format!("http://{}:{}/upnp/desc.xml", ip, port),
        format!("http://{}:9197/dmr", ip),
        format!("http://{}:7676/smp_4_", ip),
        format!("http://{}:7676/smp_23_", ip),
        format!("http://{}:52235/dmr.xml", ip),
        format!("http://{}:49152/description.xml", ip),
        format!("http://{}:49153/description.xml", ip),
        format!("http://{}:1400/xml/device_description.xml", ip),
    ];

    for desc_url in candidate_desc_urls {
        if let Ok(resp) = client.get(&desc_url).send().await {
            if let Ok(xml) = resp.text().await {
                let base = base_url_from_location(&desc_url, ip, port);
                if let Some(av) = extract_upnp_service_control_url(
                    &xml,
                    "urn:schemas-upnp-org:service:AVTransport:1",
                    &base,
                ) {
                    if !dlna_endpoints.contains(&av) {
                        dlna_endpoints.push(av);
                    }
                }
                if rendering_endpoint.is_none() {
                    rendering_endpoint = extract_upnp_service_control_url(
                        &xml,
                        "urn:schemas-upnp-org:service:RenderingControl:1",
                        &base,
                    );
                }
            }
        }
    }

    for fallback in [
        format!("http://{}:{}/AVTransport/control", ip, port),
        format!("http://{}:{}/upnp/control/AVTransport1", ip, port),
        format!("http://{}:{}/upnp/control/AVTransport", ip, port),
        format!("http://{}:9197/upnp/control/AVTransport1", ip),
        format!("http://{}:7676/smp_4_", ip),
        format!("http://{}:1400/MediaRenderer/AVTransport/Control", ip),
    ] {
        if !dlna_endpoints.contains(&fallback) {
            dlna_endpoints.push(fallback);
        }
    }

    let mime = infer_audio_mime(track.stream_url);
    let escaped_title = xml_escape(track.title);
    let escaped_artist = xml_escape(track.artist);
    let escaped_url = xml_escape(track.stream_url);
    let album_art_tag = if track.thumbnail.is_empty() {
        String::new()
    } else {
        let escaped_thumb = xml_escape(track.thumbnail);
        format!(
            "&lt;upnp:albumArtURI dlna:profileID=&quot;JPEG_MED&quot;&gt;{}&lt;/upnp:albumArtURI&gt;&lt;upnp:icon&gt;{}&lt;/upnp:icon&gt;",
            escaped_thumb, escaped_thumb
        )
    };

    let stop_body = r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:Stop xmlns:u="urn:schemas-upnp-org:service:AVTransport:1">
      <InstanceID>0</InstanceID>
    </u:Stop>
  </s:Body>
</s:Envelope>"#;

    let set_uri_body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:SetAVTransportURI xmlns:u="urn:schemas-upnp-org:service:AVTransport:1">
      <InstanceID>0</InstanceID>
      <CurrentURI>{}</CurrentURI>
      <CurrentURIMetaData>&lt;DIDL-Lite xmlns=&quot;urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/&quot; xmlns:dc=&quot;http://purl.org/dc/elements/1.1/&quot; xmlns:upnp=&quot;urn:schemas-upnp-org:metadata-1-0/upnp/&quot; xmlns:dlna=&quot;urn:schemas-dlna-org:metadata-1-0/&quot;&gt;&lt;item id=&quot;0&quot; parentID=&quot;-1&quot; restricted=&quot;1&quot;&gt;&lt;dc:title&gt;{}&lt;/dc:title&gt;&lt;dc:creator&gt;{}&lt;/dc:creator&gt;&lt;upnp:artist&gt;{}&lt;/upnp:artist&gt;{}&lt;upnp:class&gt;object.item.audioItem.musicTrack&lt;/upnp:class&gt;&lt;res protocolInfo=&quot;http-get:*:{}:DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000&quot;&gt;{}&lt;/res&gt;&lt;/item&gt;&lt;/DIDL-Lite&gt;</CurrentURIMetaData>
    </u:SetAVTransportURI>
  </s:Body>
</s:Envelope>"#,
        escaped_url,
        escaped_title,
        escaped_artist,
        escaped_artist,
        album_art_tag,
        mime,
        escaped_url
    );

    let play_body = r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:Play xmlns:u="urn:schemas-upnp-org:service:AVTransport:1">
      <InstanceID>0</InstanceID>
      <Speed>1</Speed>
    </u:Play>
  </s:Body>
</s:Envelope>"#;

    for target_endpoint in dlna_endpoints {
        let _ = dlna_soap_post(
            client,
            &target_endpoint,
            "urn:schemas-upnp-org:service:AVTransport:1",
            "Stop",
            stop_body,
        )
        .await;

        if dlna_soap_post(
            client,
            &target_endpoint,
            "urn:schemas-upnp-org:service:AVTransport:1",
            "SetAVTransportURI",
            &set_uri_body,
        )
        .await
        .is_ok()
            && dlna_soap_post(
                client,
                &target_endpoint,
                "urn:schemas-upnp-org:service:AVTransport:1",
                "Play",
                play_body,
            )
            .await
            .is_ok()
        {
            return Some((target_endpoint, rendering_endpoint));
        }
    }

    None
}

// ─── Tauri Commands ──────────────────────────────────────────────────────────

#[tauri::command]
pub fn iniciar_servidor_cast(
    cast_state: tauri::State<'_, CastServerState>,
    target_ip: Option<String>,
) -> Result<CastServerInfo, String> {
    cast_state.ensure_started(target_ip.as_deref())
}

#[tauri::command]
pub async fn detener_servidor_cast(
    cast_state: tauri::State<'_, CastServerState>,
) -> Result<bool, String> {
    let target = {
        let mut guard = cast_state.active_target.lock().await;
        guard.take()
    };

    match target {
        Some(ActiveCastTarget::Chromecast { cmd_tx, .. }) => {
            let _ = cmd_tx.send(CastV2Command::Stop).await;
        }
        Some(ActiveCastTarget::Dlna {
            av_transport_url, ..
        }) => {
            if let Ok(client) = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(2))
                .build()
            {
                let stop_body = r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body><u:Stop xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID></u:Stop></s:Body>
</s:Envelope>"#;
                let _ = dlna_soap_post(
                    &client,
                    &av_transport_url,
                    "urn:schemas-upnp-org:service:AVTransport:1",
                    "Stop",
                    stop_body,
                )
                .await;
            }
        }
        _ => {}
    }

    cast_state.stop_listener();
    Ok(true)
}

#[tauri::command]
pub async fn controlar_cast(
    cast_state: tauri::State<'_, CastServerState>,
    action: String,
    value: Option<f64>,
) -> Result<bool, String> {
    if action == "volume" {
        if let Some(v) = value {
            cast_state.set_cast_volume(v);
        }
    }

    let target = cast_state.active_target.lock().await.clone();
    match target {
        Some(ActiveCastTarget::Chromecast { cmd_tx, .. }) => {
            let cmd = match action.as_str() {
                "play" => Some(CastV2Command::Play),
                "pause" => Some(CastV2Command::Pause),
                "seek" => value.map(CastV2Command::Seek),
                "volume" => value.map(CastV2Command::SetVolume),
                "stop" => Some(CastV2Command::Stop),
                _ => None,
            };
            if let Some(c) = cmd {
                let _ = cmd_tx.send(c).await;
            }
        }
        Some(ActiveCastTarget::Dlna {
            av_transport_url,
            rendering_control_url,
        }) => {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(2))
                .build()
                .map_err(|e| e.to_string())?;
            match action.as_str() {
                "play" => {
                    let body = r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:Play xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID><Speed>1</Speed></u:Play></s:Body></s:Envelope>"#;
                    let _ = dlna_soap_post(
                        &client,
                        &av_transport_url,
                        "urn:schemas-upnp-org:service:AVTransport:1",
                        "Play",
                        body,
                    )
                    .await;
                }
                "pause" => {
                    let body = r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:Pause xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID></u:Pause></s:Body></s:Envelope>"#;
                    let _ = dlna_soap_post(
                        &client,
                        &av_transport_url,
                        "urn:schemas-upnp-org:service:AVTransport:1",
                        "Pause",
                        body,
                    )
                    .await;
                }
                "seek" => {
                    if let Some(pos) = value {
                        let target_time = format_dlna_time(pos);
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:Seek xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID><Unit>REL_TIME</Unit><Target>{}</Target></u:Seek></s:Body></s:Envelope>"#,
                            target_time
                        );
                        let _ = dlna_soap_post(
                            &client,
                            &av_transport_url,
                            "urn:schemas-upnp-org:service:AVTransport:1",
                            "Seek",
                            &body,
                        )
                        .await;
                    }
                }
                "volume" => {
                    if let (Some(vol), Some(rc_url)) = (value, rendering_control_url) {
                        let pct = (vol.clamp(0.0, 1.0) * 100.0).round() as u32;
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:SetVolume xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"><InstanceID>0</InstanceID><Channel>Master</Channel><DesiredVolume>{}</DesiredVolume></u:SetVolume></s:Body></s:Envelope>"#,
                            pct
                        );
                        let _ = dlna_soap_post(
                            &client,
                            &rc_url,
                            "urn:schemas-upnp-org:service:RenderingControl:1",
                            "SetVolume",
                            &body,
                        )
                        .await;
                    }
                }
                "stop" => {
                    let body = r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:Stop xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID></u:Stop></s:Body></s:Envelope>"#;
                    let _ = dlna_soap_post(
                        &client,
                        &av_transport_url,
                        "urn:schemas-upnp-org:service:AVTransport:1",
                        "Stop",
                        body,
                    )
                    .await;
                }
                _ => {}
            }
        }
        _ => {}
    }

    Ok(true)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn transmitir_a_dispositivo(
    cast_state: tauri::State<'_, CastServerState>,
    ip: String,
    port: u16,
    device_type: Option<String>,
    stream_url: String,
    title: String,
    artist: String,
    album: Option<String>,
    thumbnail: Option<String>,
    control_url: Option<String>,
    rendering_control_url: Option<String>,
    track_id: Option<String>,
    position: Option<f64>,
) -> Result<TransmitResult, String> {
    let clean_ip = ip.trim().to_string();
    let server_info = cast_state.ensure_started(if clean_ip.is_empty() {
        None
    } else {
        Some(&clean_ip)
    })?;

    let lan_host = format!("{}:{}", server_info.lan_ip, server_info.port);
    let resolved_stream_url = rewrite_url_for_lan(
        &stream_url,
        &lan_host,
        cast_state.local_port,
        &cast_state.local_token,
        &server_info.token,
    );

    let raw_thumb = thumbnail.unwrap_or_default();
    let resolved_thumb = if raw_thumb.contains("127.0.0.1") || raw_thumb.contains("localhost") {
        rewrite_url_for_lan(
            &raw_thumb,
            &lan_host,
            cast_state.local_port,
            &cast_state.local_token,
            &server_info.token,
        )
    } else {
        raw_thumb
    };

    // Update MediaState immediately so /tv gets the latest track & LAN stream without waiting 1s
    if let Ok(mut guard) = cast_state.media_state.lock() {
        if !title.is_empty() {
            guard.title = title.clone();
        }
        if !artist.is_empty() {
            guard.artist = artist.clone();
        }
        if let Some(ref alb) = album {
            guard.album = alb.clone();
        }
        if !resolved_thumb.is_empty() {
            guard.thumbnail = resolved_thumb.clone();
        }
        if !stream_url.is_empty() {
            guard.stream_url = stream_url.clone();
        }
        if let Some(ref tid) = track_id {
            guard.track_id = tid.clone();
        }
        if let Some(pos) = position {
            guard.position = pos;
        }
    }

    if clean_ip.is_empty() || clean_ip == "tv_browser" {
        let mut guard = cast_state.active_target.lock().await;
        *guard = Some(ActiveCastTarget::TvBrowser);
        return Ok(TransmitResult {
            ok: true,
            direct_cast: true,
            method: "tv_browser".to_string(),
            tv_url: server_info.tv_url,
            message: "Pantalla Capi TV lista en tu red local".to_string(),
        });
    }

    println!(
        "[CAST] Transmitiendo '{}' por '{}' a {}:{} (LAN: {})",
        title, artist, clean_ip, port, lan_host
    );

    let dev_type = device_type.unwrap_or_default().to_lowercase();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .map_err(|e| e.to_string())?;

    // 1. LG webOS TV -> launch Capi TV screen directly in TV browser
    if (port == 3000 || port == 3001)
        && try_launch_webos_tv(&clean_ip, &server_info.tv_url, &cast_state.capi_dir)
            .await
            .is_ok()
    {
        let mut guard = cast_state.active_target.lock().await;
        *guard = Some(ActiveCastTarget::WebOs { ip: clean_ip });
        return Ok(TransmitResult {
            ok: true,
            direct_cast: true,
            method: "webos_tv".to_string(),
            tv_url: server_info.tv_url,
            message: "Pantalla Capi TV abierta en tu LG TV".to_string(),
        });
    }

    // 2. Samsung Tizen Browser quick attempt (port 8001)
    if port == 8001 || port == 8002 {
        let browser_app_url = format!(
            "http://{}:8001/api/v2/applications/org.tizen.browser",
            clean_ip
        );
        if let Ok(resp) = client
            .post(&browser_app_url)
            .json(&serde_json::json!({ "url": server_info.tv_url }))
            .send()
            .await
        {
            if resp.status().is_success() {
                let mut guard = cast_state.active_target.lock().await;
                *guard = Some(ActiveCastTarget::TvBrowser);
                return Ok(TransmitResult {
                    ok: true,
                    direct_cast: true,
                    method: "samsung_browser".to_string(),
                    tv_url: server_info.tv_url,
                    message: "Pantalla Capi TV abierta en tu Samsung TV".to_string(),
                });
            }
        }
    }

    // 3. Google Cast V2 (Chromecast / Google TV / Android TV / Nest on port 8009)
    let is_cast_device =
        dev_type == "chromecast" || dev_type == "android_tv" || port == 8008 || port == 8009;
    if is_cast_device {
        // Reuse existing CastV2 session if connected to the same Chromecast IP
        let existing_tx = {
            let guard = cast_state.active_target.lock().await;
            match &*guard {
                Some(ActiveCastTarget::Chromecast {
                    ip: active_ip,
                    cmd_tx,
                }) if active_ip == &clean_ip && !cmd_tx.is_closed() => Some(cmd_tx.clone()),
                _ => None,
            }
        };

        let thumb_for_cast = if resolved_thumb.is_empty() {
            format!("http://{}/logo.png?token={}", lan_host, server_info.token)
        } else {
            resolved_thumb.clone()
        };

        let load_cmd = CastV2Command::Load {
            stream_url: resolved_stream_url.clone(),
            content_type: infer_audio_mime(&resolved_stream_url).to_string(),
            title: title.clone(),
            artist: artist.clone(),
            album: album.clone().unwrap_or_else(|| "Capi Music".to_string()),
            thumbnail: thumb_for_cast,
            position: position.unwrap_or(0.0),
        };

        if !resolved_stream_url.is_empty() {
            if let Some(tx) = existing_tx {
                if tx.send(load_cmd.clone()).await.is_ok() {
                    return Ok(TransmitResult {
                        ok: true,
                        direct_cast: true,
                        method: "chromecast".to_string(),
                        tv_url: server_info.tv_url,
                        message: "Audio y carátula enviados por Google Cast".to_string(),
                    });
                }
            }

            if let Ok(tx) = connect_castv2_session(&clean_ip, load_cmd).await {
                let mut guard = cast_state.active_target.lock().await;
                *guard = Some(ActiveCastTarget::Chromecast {
                    ip: clean_ip,
                    cmd_tx: tx,
                });
                return Ok(TransmitResult {
                    ok: true,
                    direct_cast: true,
                    method: "chromecast".to_string(),
                    tv_url: server_info.tv_url,
                    message: "Transmitiendo audio y pantalla en Chromecast / Google TV".to_string(),
                });
            }
        } else {
            // Connected before a song starts playing
            return Ok(TransmitResult {
                ok: true,
                direct_cast: true,
                method: "chromecast_ready".to_string(),
                tv_url: server_info.tv_url,
                message: "Conectado. Reproduce una canción para enviarla al TV".to_string(),
            });
        }
    }

    // 4. Roku TV Direct Cast (Port 8060)
    if port == 8060 && !resolved_stream_url.is_empty() {
        let encoded_u = urlencoding::encode(&resolved_stream_url);
        let encoded_t = urlencoding::encode(&title);
        let encoded_a = urlencoding::encode(&artist);
        let encoded_thumb = urlencoding::encode(&resolved_thumb);
        let roku_urls = [
            format!(
                "http://{}:8060/launch/15667?u={}&format=mp3&songTitle={}&artistName={}&albumArtUrl={}",
                clean_ip, encoded_u, encoded_t, encoded_a, encoded_thumb
            ),
            format!("http://{}:8060/input/15667?u={}&format=mp3", clean_ip, encoded_u),
            format!("http://{}:8060/launch/playonroku?u={}", clean_ip, encoded_u),
        ];
        for r_url in roku_urls {
            if let Ok(res) = client.post(&r_url).send().await {
                if res.status().is_success() {
                    return Ok(TransmitResult {
                        ok: true,
                        direct_cast: true,
                        method: "roku".to_string(),
                        tv_url: server_info.tv_url,
                        message: "Transmitiendo audio a Roku TV".to_string(),
                    });
                }
            }
        }
    }

    // 5. DLNA UPnP AVTransport MediaRenderer SOAP Playback
    if !resolved_stream_url.is_empty() {
        let dlna_thumb = if resolved_thumb.starts_with("https://")
            && crate::is_allowed_image_url(&resolved_thumb)
        {
            format!(
                "http://{}/image?url={}&token={}",
                lan_host,
                urlencoding::encode(&resolved_thumb),
                server_info.token
            )
        } else {
            resolved_thumb.clone()
        };

        if let Some((av_ep, rc_ep)) = send_dlna_play_track(
            &client,
            &clean_ip,
            port,
            control_url.as_deref(),
            DlnaTrackMeta {
                stream_url: &resolved_stream_url,
                title: &title,
                artist: &artist,
                thumbnail: &dlna_thumb,
            },
        )
        .await
        {
            let final_rc = rc_ep.or(rendering_control_url);
            let mut guard = cast_state.active_target.lock().await;
            *guard = Some(ActiveCastTarget::Dlna {
                av_transport_url: av_ep,
                rendering_control_url: final_rc,
            });
            return Ok(TransmitResult {
                ok: true,
                direct_cast: true,
                method: "dlna".to_string(),
                tv_url: server_info.tv_url,
                message: "Transmitiendo audio y metadatos por DLNA a la TV".to_string(),
            });
        }
    }

    // 6. Fallback: Capi TV web screen is active on LAN for the TV browser
    {
        let mut guard = cast_state.active_target.lock().await;
        *guard = Some(ActiveCastTarget::TvBrowser);
    }

    Ok(TransmitResult {
        ok: true,
        direct_cast: false,
        method: "tv_browser".to_string(),
        tv_url: server_info.tv_url,
        message: "Abre la pantalla Capi TV en el navegador de tu TV con el enlace o QR".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn castv2_protobuf_roundtrip() {
        let frame = encode_cast_message(
            "sender-0",
            "receiver-0",
            "urn:x-cast:com.google.cast.receiver",
            r#"{"type":"PING"}"#,
        );
        let len = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        assert_eq!(len, frame.len() - 4);
        let decoded = decode_cast_message(&frame[4..]).expect("decode CastMessage");
        assert_eq!(decoded.source_id, "sender-0");
        assert_eq!(decoded.destination_id, "receiver-0");
        assert_eq!(decoded.namespace, "urn:x-cast:com.google.cast.receiver");
        assert_eq!(decoded.payload_utf8, r#"{"type":"PING"}"#);
    }

    #[test]
    fn upnp_service_control_url_any_tag_order() {
        let xml = r#"
        <root>
          <device>
            <serviceList>
              <service>
                <controlURL>/upnp/control/RenderingControl1</controlURL>
                <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
              </service>
              <service>
                <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
                <controlURL>upnp/control/AVTransport1</controlURL>
              </service>
            </serviceList>
          </device>
        </root>"#;
        assert_eq!(
            extract_upnp_service_control_url(
                xml,
                "urn:schemas-upnp-org:service:RenderingControl:1",
                "http://192.168.1.50:9197"
            ),
            Some("http://192.168.1.50:9197/upnp/control/RenderingControl1".to_string())
        );
        assert_eq!(
            extract_upnp_service_control_url(
                xml,
                "urn:schemas-upnp-org:service:AVTransport:1",
                "http://192.168.1.50:9197"
            ),
            Some("http://192.168.1.50:9197/upnp/control/AVTransport1".to_string())
        );
    }

    #[test]
    fn rewrite_url_for_lan_replaces_host_and_token() {
        let local =
            "http://127.0.0.1:12761/play.m4a?url=https%3A%2F%2Fexample.com&token=localtok12345678";
        let rewritten = rewrite_url_for_lan(
            local,
            "192.168.1.15:12771",
            12761,
            "localtok12345678",
            "casttok87654321",
        );
        assert_eq!(
            rewritten,
            "http://192.168.1.15:12771/play.m4a?url=https%3A%2F%2Fexample.com&token=casttok87654321"
        );
    }

    #[test]
    fn infer_mime_detects_formats() {
        assert_eq!(
            infer_audio_mime("http://192.168.1.2:12771/play.m4a?url=abc"),
            "audio/mp4"
        );
        assert_eq!(
            infer_audio_mime("http://192.168.1.2:12771/play?path=song.mp3"),
            "audio/mpeg"
        );
        assert_eq!(
            infer_audio_mime(
                "http://192.168.1.2:12771/play.m4a?url=https%3A%2F%2Fx%3Fmime%3Daudio%2Fwebm"
            ),
            "audio/webm"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn avahi_browse_parses_googlecast_and_android_tv() {
        let sample = "=;wlp2s0;IPv4;onn\\.-4K-Streaming-Bo-960e0bc8;_googlecast._tcp;local;960e0bc8.local;192.168.0.117;8009;\"id=960e\" \"md=onn. 4K Streaming Box\" \"fn=huesped\"\n";
        let devs = parse_avahi_browse_output(sample, "_googlecast._tcp");
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].name, "huesped");
        assert_eq!(devs[0].ip, "192.168.0.117");
        assert_eq!(devs[0].port, 8009);
        assert_eq!(devs[0].model, "onn. 4K Streaming Box");
    }
}
