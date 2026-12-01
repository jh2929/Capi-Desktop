use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::{
    HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, COOKIE, ORIGIN, REFERER,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};
use tokio::sync::RwLock;

use crate::error::EngineError;
use crate::models::{Song, YtItem};

const YTM_CLIENT_NAME: &str = "67";
const YTM_CLIENT_VERSION: &str = "1.20241111.01.00";
const YTM_ORIGIN: &str = "https://music.youtube.com";
const YTM_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MediaInfo {
    pub video_id: String,
    pub view_count: Option<u64>,
    pub likes: Option<u64>,
    pub dislikes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct YtmSession {
    pub cookie: String,
    pub visitor_data: Option<String>,
    pub data_sync_id: Option<String>,
    pub account_name: Option<String>,
    pub account_email: Option<String>,
    pub account_photo: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YtmAccountState {
    pub logged_in: bool,
    pub name: Option<String>,
    pub email: Option<String>,
    pub photo: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YtmPlaylist {
    pub id: String,
    pub title: String,
    pub thumbnail: Option<String>,
    pub song_count: Option<u32>,
    pub is_editable: bool,
    #[serde(default)]
    pub tracks: Vec<Song>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YtmArtist {
    pub id: String,
    pub name: String,
    pub thumbnail: Option<String>,
    pub subscribers: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct YtmSyncData {
    pub liked_songs: Vec<Song>,
    pub playlists: Vec<YtmPlaylist>,
    pub artists: Vec<YtmArtist>,
    pub albums: Vec<YtItem>,
}

/// Gestor de sincronización y peticiones autenticadas a YouTube Music.
pub struct YtmClient {
    http: reqwest::Client,
    storage_file: PathBuf,
    session: RwLock<YtmSession>,
    media_cache: RwLock<HashMap<String, (MediaInfo, Instant)>>,
}

impl YtmClient {
    pub fn new(storage_dir: PathBuf) -> Self {
        let storage_file = storage_dir.join("ytm_session.json");
        let initial_session = if storage_file.exists() {
            std::fs::read_to_string(&storage_file)
                .ok()
                .and_then(|data| serde_json::from_str::<YtmSession>(&data).ok())
                .unwrap_or_default()
        } else {
            YtmSession::default()
        };

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent(YTM_USER_AGENT)
            .build()
            .unwrap_or_default();

        Self {
            http,
            storage_file,
            session: RwLock::new(initial_session),
            media_cache: RwLock::new(HashMap::new()),
        }
    }

    pub async fn is_logged_in(&self) -> bool {
        let session = self.session.read().await;
        extract_sapisid(&session.cookie).is_some()
    }

    pub async fn get_account_state(&self) -> YtmAccountState {
        let session = self.session.read().await;
        let logged_in = extract_sapisid(&session.cookie).is_some();
        YtmAccountState {
            logged_in,
            name: session.account_name.clone(),
            email: session.account_email.clone(),
            photo: session.account_photo.clone(),
        }
    }

    pub async fn save_session(
        &self,
        cookie: String,
        visitor_data: Option<String>,
        data_sync_id: Option<String>,
    ) -> Result<YtmAccountState, EngineError> {
        {
            let mut session = self.session.write().await;
            session.cookie = cookie;
            if visitor_data.is_some() {
                session.visitor_data = visitor_data;
            }
            if data_sync_id.is_some() {
                session.data_sync_id = data_sync_id;
            }
        }
        self.persist_session().await?;

        // Intentar actualizar la info del perfil automáticamente
        let _ = self.refresh_account_info().await;
        Ok(self.get_account_state().await)
    }

    pub async fn clear_session(&self) -> Result<(), EngineError> {
        {
            let mut session = self.session.write().await;
            *session = YtmSession::default();
        }
        if self.storage_file.exists() {
            let _ = std::fs::remove_file(&self.storage_file);
        }
        Ok(())
    }

    async fn persist_session(&self) -> Result<(), EngineError> {
        let session = self.session.read().await;
        if let Ok(json) = serde_json::to_string_pretty(&*session) {
            let _ = std::fs::write(&self.storage_file, json);
        }
        Ok(())
    }

    // ─── Cabeceras y Peticiones InnerTube ─────────────────────────────

    fn build_headers(&self, session: &YtmSession) -> HeaderMap {
        self.build_headers_for(session, YTM_ORIGIN, YTM_CLIENT_NAME, YTM_CLIENT_VERSION)
    }

    fn build_headers_for(
        &self,
        session: &YtmSession,
        origin: &str,
        client_name: &str,
        client_version: &str,
    ) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert("X-Goog-Api-Format-Version", HeaderValue::from_static("1"));
        if let Ok(val) = HeaderValue::from_str(client_name) {
            headers.insert("X-YouTube-Client-Name", val);
        }
        if let Ok(val) = HeaderValue::from_str(client_version) {
            headers.insert("X-YouTube-Client-Version", val);
        }
        if let Ok(val) = HeaderValue::from_str(origin) {
            headers.insert(ORIGIN, val.clone());
            headers.insert("X-Origin", val);
        }
        if let Ok(val) = HeaderValue::from_str(&format!("{origin}/")) {
            headers.insert(REFERER, val);
        }

        if let Some(ref vd) = session.visitor_data {
            if let Ok(val) = HeaderValue::from_str(vd) {
                headers.insert("X-Goog-Visitor-Id", val);
            }
        }

        if extract_sapisid(&session.cookie).is_some() {
            headers.insert("X-Goog-AuthUser", HeaderValue::from_static("0"));
            if let Ok(cookie_val) = HeaderValue::from_str(&session.cookie) {
                headers.insert(COOKIE, cookie_val);
            }
            let auth_str = build_sapisid_auth_header(&session.cookie, origin);
            if let Ok(auth_val) = HeaderValue::from_str(&auth_str) {
                headers.insert(AUTHORIZATION, auth_val);
            }
        }

        headers
    }

    fn build_context_json(&self, session: &YtmSession) -> Value {
        self.build_context_json_with_visitor(session, session.visitor_data.as_deref())
    }

    fn build_context_json_with_visitor(
        &self,
        session: &YtmSession,
        visitor_override: Option<&str>,
    ) -> Value {
        let user_obj = if let Some((delegated, primary)) = session
            .data_sync_id
            .as_deref()
            .and_then(|id| id.split_once("||"))
            .filter(|(d, p)| !d.trim().is_empty() && !p.trim().is_empty())
        {
            let _ = primary;
            serde_json::json!({
                "onBehalfOfUser": delegated.trim(),
                "lockedSafetyMode": false
            })
        } else {
            serde_json::json!({
                "lockedSafetyMode": false
            })
        };

        let mut client = serde_json::json!({
            "clientName": "WEB_REMIX",
            "clientVersion": YTM_CLIENT_VERSION,
            "hl": "es",
            "gl": "ES"
        });
        if let Some(vd) = visitor_override.filter(|v| !v.trim().is_empty()) {
            client["visitorData"] = Value::String(vd.to_string());
        }

        serde_json::json!({
            "client": client,
            "user": user_obj
        })
    }

    // ─── Cantidad de Reproducciones (Media Info) ──────────────────────

    pub fn clean_video_id(video_id: &str) -> String {
        if video_id.contains("v=") {
            video_id
                .split("v=")
                .nth(1)
                .and_then(|s| s.split('&').next())
                .unwrap_or(video_id)
        } else if video_id.contains('/') {
            video_id.split('/').next_back().unwrap_or(video_id)
        } else {
            video_id
        }
        .trim()
        .to_string()
    }

    pub async fn get_cached_media_info(&self, clean_id: &str) -> Option<MediaInfo> {
        let cache = self.media_cache.read().await;
        if let Some((info, timestamp)) = cache.get(clean_id) {
            if timestamp.elapsed() < Duration::from_secs(600) && info.view_count.is_some() {
                return Some(info.clone());
            }
        }
        None
    }

    pub async fn cache_media_info(&self, clean_id: &str, info: &MediaInfo) {
        if info.view_count.is_some() {
            let mut cache = self.media_cache.write().await;
            cache.insert(clean_id.to_string(), (info.clone(), Instant::now()));
        }
    }

    pub async fn fetch_ytm_player_views(
        &self,
        clean_id: &str,
        fallback_visitor_data: Option<&str>,
    ) -> Option<u64> {
        let session = self.session.read().await;
        let vd = session.visitor_data.as_deref().or(fallback_visitor_data);
        let body = serde_json::json!({
            "context": self.build_context_json_with_visitor(&session, vd),
            "videoId": clean_id
        });
        let mut headers = self.build_headers(&session);
        if !headers.contains_key("X-Goog-Visitor-Id") {
            if let Some(v) = vd.and_then(|s| HeaderValue::from_str(s).ok()) {
                headers.insert("X-Goog-Visitor-Id", v);
            }
        }
        drop(session);

        let res = self
            .http
            .post("https://music.youtube.com/youtubei/v1/player?prettyPrint=false")
            .timeout(Duration::from_secs(5))
            .headers(headers)
            .json(&body)
            .send()
            .await
            .ok()?;

        let json = res.json::<Value>().await.ok()?;
        let view_str = json["videoDetails"]["viewCount"].as_str()?;
        view_str.parse::<u64>().ok()
    }

    pub async fn fetch_ryd_fallback(
        &self,
        clean_id: &str,
    ) -> (Option<u64>, Option<u64>, Option<u64>) {
        let url = format!("https://returnyoutubedislikeapi.com/Votes?videoId={clean_id}");
        let res = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(5))
            .send()
            .await;

        if let Ok(res) = res {
            if res.status().is_success() {
                if let Ok(json) = res.json::<Value>().await {
                    let view_count = json["viewCount"].as_u64();
                    let likes = json["likes"].as_u64();
                    let dislikes = json["dislikes"].as_u64();
                    return (view_count, likes, dislikes);
                }
            }
        }
        (None, None, None)
    }

    pub async fn get_media_info(&self, video_id: &str) -> Result<MediaInfo, EngineError> {
        let clean_id = Self::clean_video_id(video_id);

        if clean_id.is_empty()
            || clean_id.starts_with('/')
            || clean_id.contains('\\')
            || clean_id.starts_with("local:")
        {
            return Ok(MediaInfo {
                video_id: clean_id,
                view_count: None,
                likes: None,
                dislikes: None,
            });
        }

        if let Some(cached) = self.get_cached_media_info(&clean_id).await {
            return Ok(cached);
        }

        let (ytm_views, (ryd_views, likes, dislikes)) = tokio::join!(
            self.fetch_ytm_player_views(&clean_id, None),
            self.fetch_ryd_fallback(&clean_id)
        );

        let view_count = ytm_views.or(ryd_views);

        let info = MediaInfo {
            video_id: clean_id.clone(),
            view_count,
            likes,
            dislikes,
        };

        self.cache_media_info(&clean_id, &info).await;

        Ok(info)
    }

    // ─── Suscribirse / Desuscribirse a Canal ─────────────────────────

    pub async fn resolve_channel_id(&self, browse_id: &str) -> Result<String, EngineError> {
        if browse_id.starts_with("UC") {
            return Ok(browse_id.to_string());
        }

        let session = self.session.read().await;
        let body = serde_json::json!({
            "context": self.build_context_json(&session),
            "browseId": browse_id
        });
        let headers = self.build_headers(&session);
        drop(session);

        let response = self
            .http
            .post("https://music.youtube.com/youtubei/v1/browse")
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| EngineError::Network(format!("Error al consultar artista: {e}")))?;

        let json: Value = response
            .json()
            .await
            .map_err(|e| EngineError::Network(e.to_string()))?;

        if let Some(cid) = json["header"]["musicImmersiveHeaderRenderer"]["subscriptionButton"]
            ["subscribeButtonRenderer"]["channelId"]
            .as_str()
        {
            if cid.starts_with("UC") {
                return Ok(cid.to_string());
            }
        }
        if let Some(cid) = json["header"]["musicVisualHeaderRenderer"]["subscriptionButton"]
            ["subscribeButtonRenderer"]["channelId"]
            .as_str()
        {
            if cid.starts_with("UC") {
                return Ok(cid.to_string());
            }
        }

        let json_str = json.to_string();
        if let Some(pos) = json_str.find("\"channelId\":\"UC") {
            let start = pos + 13;
            if let Some(end) = json_str[start..].find('"') {
                return Ok(json_str[start..start + end].to_string());
            }
        }

        Ok(browse_id.to_string())
    }

    pub async fn subscribe_channel(
        &self,
        channel_id: &str,
        subscribe: bool,
    ) -> Result<bool, EngineError> {
        let action_path = if subscribe {
            "subscription/subscribe"
        } else {
            "subscription/unsubscribe"
        };

        {
            let session = self.session.read().await;
            if extract_sapisid(&session.cookie).is_none() {
                return Err(EngineError::Unavailable(
                    "Inicia sesión con YouTube Music para suscribirte a canales.".into(),
                ));
            }
        }

        let clean_id = if channel_id.starts_with("UC") {
            channel_id.to_string()
        } else {
            self.resolve_channel_id(channel_id)
                .await
                .unwrap_or_else(|_| channel_id.to_string())
        };

        // 1. Intentar en YouTube Music InnerTube
        let session = self.session.read().await.clone();
        let ytm_endpoint = format!("https://music.youtube.com/youtubei/v1/{action_path}");
        let ytm_body = serde_json::json!({
            "context": self.build_context_json(&session),
            "channelIds": [clean_id]
        });
        let ytm_headers = self.build_headers(&session);

        let ytm_res = self
            .http
            .post(&ytm_endpoint)
            .headers(ytm_headers)
            .json(&ytm_body)
            .send()
            .await;

        let last_err;
        match ytm_res {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                let has_error_obj = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v.get("error").cloned())
                    .is_some();
                if status.is_success() && !has_error_obj {
                    return Ok(true);
                }
                last_err = format!("YTM HTTP {status}: {text}");
            }
            Err(e) => {
                last_err = format!("YTM network error: {e}");
            }
        }

        // 2. Fallback directo a www.youtube.com InnerTube (WEB client)
        let yt_endpoint = format!("https://www.youtube.com/youtubei/v1/{action_path}");
        let mut web_context = self.build_context_json(&session);
        web_context["client"]["clientName"] = Value::String("WEB".to_string());
        web_context["client"]["clientVersion"] = Value::String("2.20250101.00.00".to_string());
        let yt_body = serde_json::json!({
            "context": web_context,
            "channelIds": [clean_id]
        });
        let yt_headers =
            self.build_headers_for(&session, "https://www.youtube.com", "1", "2.20250101.00.00");

        let yt_res = self
            .http
            .post(&yt_endpoint)
            .headers(yt_headers)
            .json(&yt_body)
            .send()
            .await
            .map_err(|e| EngineError::Network(format!("Error al suscribirse: {e}")))?;

        let status = yt_res.status();
        let text = yt_res.text().await.unwrap_or_default();
        let has_error_obj = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("error").cloned())
            .is_some();
        if status.is_success() && !has_error_obj {
            return Ok(true);
        }

        Err(EngineError::Network(format!(
            "No se pudo completar la suscripción ({status}). Detalle: {last_err} | {text}"
        )))
    }

    // ─── Crear, Eliminar y Editar Playlists en YouTube Music ──────────

    pub async fn create_playlist(&self, title: &str) -> Result<String, EngineError> {
        let endpoint = "https://music.youtube.com/youtubei/v1/playlist/create";
        let session = self.session.read().await;
        if extract_sapisid(&session.cookie).is_none() {
            return Err(EngineError::Unavailable(
                "Inicia sesión con YouTube Music para crear playlists sincronizadas.".into(),
            ));
        }

        let body = serde_json::json!({
            "context": self.build_context_json(&session),
            "title": title,
            "privacyStatus": "PRIVATE"
        });
        let headers = self.build_headers(&session);
        drop(session);

        let response = self
            .http
            .post(endpoint)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                EngineError::Network(format!("Error al crear playlist en YouTube: {e}"))
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let err_txt = response.text().await.unwrap_or_default();
            return Err(EngineError::Network(format!(
                "YouTube rechazó la creación de la playlist ({status}): {err_txt}"
            )));
        }

        let json: Value = response
            .json()
            .await
            .map_err(|e| EngineError::Network(format!("Respuesta inválida de YouTube: {e}")))?;

        let playlist_id = json["playlistId"]
            .as_str()
            .or_else(|| json["id"].as_str())
            .ok_or_else(|| {
                EngineError::Network("No se encontró el identificador de la playlist creada".into())
            })?;

        Ok(playlist_id.to_string())
    }

    pub async fn delete_playlist(&self, playlist_id: &str) -> Result<bool, EngineError> {
        let endpoint = "https://music.youtube.com/youtubei/v1/playlist/delete";
        let session = self.session.read().await;
        if extract_sapisid(&session.cookie).is_none() {
            return Err(EngineError::Unavailable(
                "Inicia sesión con YouTube Music para eliminar playlists.".into(),
            ));
        }

        let clean_id = strip_vl(playlist_id);
        let body = serde_json::json!({
            "context": self.build_context_json(&session),
            "playlistId": clean_id
        });
        let headers = self.build_headers(&session);
        drop(session);

        let response = self
            .http
            .post(endpoint)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| EngineError::Network(format!("Error al eliminar playlist: {e}")))?;

        Ok(response.status().is_success())
    }

    pub async fn add_to_playlist(
        &self,
        playlist_id: &str,
        video_id: &str,
    ) -> Result<bool, EngineError> {
        let endpoint = "https://music.youtube.com/youtubei/v1/browse/edit_playlist";
        let session = self.session.read().await;
        if extract_sapisid(&session.cookie).is_none() {
            return Err(EngineError::Unavailable(
                "Inicia sesión con YouTube Music para agregar canciones a la playlist.".into(),
            ));
        }

        let clean_id = strip_vl(playlist_id);
        let body = serde_json::json!({
            "context": self.build_context_json(&session),
            "playlistId": clean_id,
            "actions": [
                {
                    "addedVideoId": video_id,
                    "action": "ACTION_ADD_VIDEO"
                }
            ]
        });
        let headers = self.build_headers(&session);
        drop(session);

        let response = self
            .http
            .post(endpoint)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                EngineError::Network(format!("Error al agregar canción a playlist: {e}"))
            })?;

        Ok(response.status().is_success())
    }

    // ─── Like / Dislike / RemoveLike a Canción ────────────────────────

    pub async fn like_video(&self, video_id: &str, like: bool) -> Result<bool, EngineError> {
        let endpoint = if like {
            "https://music.youtube.com/youtubei/v1/like/like"
        } else {
            "https://music.youtube.com/youtubei/v1/like/removelike"
        };

        let session = self.session.read().await;
        if extract_sapisid(&session.cookie).is_none() {
            return Err(EngineError::Unavailable(
                "Inicia sesión con YouTube Music para dar Me Gusta.".into(),
            ));
        }

        let body = serde_json::json!({
            "context": self.build_context_json(&session),
            "target": {
                "videoId": video_id
            }
        });
        let headers = self.build_headers(&session);

        let response = self
            .http
            .post(endpoint)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| EngineError::Network(format!("Error al modificar like: {e}")))?;

        Ok(response.status().is_success())
    }

    // ─── Info de la Cuenta ───────────────────────────────────────────

    pub async fn refresh_account_info(&self) -> Result<YtmAccountState, EngineError> {
        let session = self.session.read().await;
        if extract_sapisid(&session.cookie).is_none() {
            return Ok(YtmAccountState {
                logged_in: false,
                name: None,
                email: None,
                photo: None,
            });
        }

        let body = serde_json::json!({
            "context": self.build_context_json(&session)
        });
        let headers = self.build_headers(&session);
        drop(session);

        let response = self
            .http
            .post("https://music.youtube.com/youtubei/v1/account/account_menu")
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| EngineError::Network(format!("Error al obtener menú de cuenta: {e}")))?;

        if !response.status().is_success() {
            return Err(EngineError::Unavailable(format!(
                "YouTube devolvió HTTP {}",
                response.status()
            )));
        }

        let json: Value = response
            .json()
            .await
            .map_err(|e| EngineError::Network(e.to_string()))?;

        let header = json["actions"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|a| {
                a["openPopupAction"]["popup"]["multiPageMenuRenderer"]["header"]
                    ["activeAccountHeaderRenderer"]
                    .as_object()
            });

        if let Some(h) = header {
            let name = h
                .get("accountName")
                .and_then(|r| r["runs"].as_array())
                .and_then(|a| a.first())
                .and_then(|r| r["text"].as_str())
                .map(|s| s.to_string());

            let email = h
                .get("email")
                .and_then(|r| r["runs"].as_array())
                .and_then(|a| a.first())
                .and_then(|r| r["text"].as_str())
                .map(|s| s.to_string());

            let photo = h
                .get("accountPhoto")
                .and_then(|p| p["thumbnails"].as_array())
                .and_then(|t| t.last())
                .and_then(|th| th["url"].as_str())
                .map(|s| s.to_string());

            {
                let mut session = self.session.write().await;
                session.account_name = name.clone();
                session.account_email = email.clone();
                session.account_photo = photo.clone();
            }
            let _ = self.persist_session().await;

            return Ok(YtmAccountState {
                logged_in: true,
                name,
                email,
                photo,
            });
        }

        Ok(self.get_account_state().await)
    }

    // ─── Sincronización: Canciones Favoritas (Liked Music "LM") ───────

    pub async fn fetch_liked_songs(&self) -> Result<Vec<Song>, EngineError> {
        let session = self.session.read().await;
        if extract_sapisid(&session.cookie).is_none() {
            return Err(EngineError::Unavailable(
                "Inicia sesión para sincronizar tus canciones favoritas.".into(),
            ));
        }

        let context_json = self.build_context_json(&session);
        let headers = self.build_headers(&session);
        drop(session);

        let body = serde_json::json!({
            "context": context_json,
            "browseId": "VLLM"
        });

        let response = self
            .http
            .post("https://music.youtube.com/youtubei/v1/browse")
            .headers(headers.clone())
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                EngineError::Network(format!("Error al sincronizar canciones favoritas: {e}"))
            })?;

        let json: Value = response
            .json()
            .await
            .map_err(|e| EngineError::Network(e.to_string()))?;

        let mut songs = Vec::new();
        let mut continuation = extract_playlist_shelf_tracks(&json, &mut songs);

        // Continuación para páginas adicionales de favoritos (hasta 25 páginas)
        let mut pages = 0;
        while let Some(token) = continuation {
            if pages >= 25 {
                break;
            }
            pages += 1;

            let cont_body = serde_json::json!({
                "context": context_json,
                "continuation": token
            });

            if let Ok(cont_resp) = self
                .http
                .post("https://music.youtube.com/youtubei/v1/browse")
                .headers(headers.clone())
                .json(&cont_body)
                .send()
                .await
            {
                if let Ok(cont_json) = cont_resp.json::<Value>().await {
                    let prev_count = songs.len();
                    continuation = extract_playlist_continuation_tracks(&cont_json, &mut songs);
                    if songs.len() == prev_count && continuation.is_none() {
                        break;
                    }
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        Ok(songs)
    }

    // ─── Sincronización: Playlists del Usuario ─────────────────────────

    pub async fn fetch_saved_playlists(&self) -> Result<Vec<YtmPlaylist>, EngineError> {
        let session = self.session.read().await;
        if extract_sapisid(&session.cookie).is_none() {
            return Err(EngineError::Unavailable(
                "Inicia sesión para sincronizar tus playlists.".into(),
            ));
        }

        let context_json = self.build_context_json(&session);
        let headers = self.build_headers(&session);
        drop(session);

        let body = serde_json::json!({
            "context": context_json,
            "browseId": "FEmusic_liked_playlists"
        });

        let response = self
            .http
            .post("https://music.youtube.com/youtubei/v1/browse")
            .headers(headers.clone())
            .json(&body)
            .send()
            .await
            .map_err(|e| EngineError::Network(format!("Error al sincronizar playlists: {e}")))?;

        let json: Value = response
            .json()
            .await
            .map_err(|e| EngineError::Network(e.to_string()))?;

        let mut playlists = Vec::new();
        collect_playlists_from_browse(&json, &mut playlists);

        // Continuación para páginas adicionales de playlists
        let mut continuation = find_continuation_token(&json);
        let mut pages = 0;
        while let Some(token) = continuation {
            if pages >= 25 {
                break;
            }
            pages += 1;

            let cont_body = serde_json::json!({
                "context": context_json,
                "continuation": token
            });

            if let Ok(cont_resp) = self
                .http
                .post("https://music.youtube.com/youtubei/v1/browse")
                .headers(headers.clone())
                .json(&cont_body)
                .send()
                .await
            {
                if let Ok(cont_json) = cont_resp.json::<Value>().await {
                    let prev_count = playlists.len();
                    collect_playlists_from_browse(&cont_json, &mut playlists);
                    continuation = find_continuation_token(&cont_json);
                    if playlists.len() == prev_count {
                        break;
                    }
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        // Fallback: si FEmusic_liked_playlists no devuelve listas, consultar FEmusic_library_landing
        if playlists.is_empty() {
            let body_landing = serde_json::json!({
                "context": context_json,
                "browseId": "FEmusic_library_landing"
            });
            if let Ok(resp_landing) = self
                .http
                .post("https://music.youtube.com/youtubei/v1/browse")
                .headers(headers.clone())
                .json(&body_landing)
                .send()
                .await
            {
                if let Ok(json_landing) = resp_landing.json::<Value>().await {
                    collect_playlists_from_browse(&json_landing, &mut playlists);
                }
            }
        }

        // Normalizar IDs y filtrar playlists duplicadas o no deseadas (LM / SE)
        playlists.retain(|p| p.id != "LM" && p.id != "SE" && !p.title.trim().is_empty());

        Ok(playlists)
    }

    // ─── Obtener canciones de una playlist autenticada ────────────────

    pub async fn fetch_playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Song>, EngineError> {
        let session = self.session.read().await;
        if extract_sapisid(&session.cookie).is_none() {
            return Err(EngineError::Unavailable(
                "Inicia sesión para sincronizar la playlist con tu cuenta.".into(),
            ));
        }

        let clean_id = strip_vl(playlist_id);
        let browse_id = if clean_id.starts_with("VL") {
            clean_id.to_string()
        } else {
            format!("VL{}", clean_id)
        };

        let context_json = self.build_context_json(&session);
        let headers = self.build_headers(&session);
        drop(session);

        let body = serde_json::json!({
            "context": context_json,
            "browseId": browse_id
        });

        let response = self
            .http
            .post("https://music.youtube.com/youtubei/v1/browse")
            .headers(headers.clone())
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                EngineError::Network(format!("Error al obtener playlist autenticada: {e}"))
            })?;

        let json: Value = response
            .json()
            .await
            .map_err(|e| EngineError::Network(e.to_string()))?;

        let mut songs = Vec::new();
        let mut continuation = extract_playlist_shelf_tracks(&json, &mut songs);
        let expected_count = extract_playlist_song_count(&json);

        // Si ya obtuvimos la cantidad esperada de canciones, terminar de inmediato
        if let Some(exp) = expected_count {
            if songs.len() >= exp {
                songs.truncate(exp);
                return Ok(songs);
            }
        }

        // Seguir continuaciones si la playlist tiene más de 100 canciones
        let mut pages = 0;
        while let Some(token) = continuation {
            if let Some(exp) = expected_count {
                if songs.len() >= exp {
                    songs.truncate(exp);
                    break;
                }
            }
            if pages >= 25 {
                break;
            }
            pages += 1;

            let cont_body = serde_json::json!({
                "context": context_json,
                "continuation": token
            });

            if let Ok(cont_resp) = self
                .http
                .post("https://music.youtube.com/youtubei/v1/browse")
                .headers(headers.clone())
                .json(&cont_body)
                .send()
                .await
            {
                if let Ok(cont_json) = cont_resp.json::<Value>().await {
                    let prev_count = songs.len();
                    continuation = extract_playlist_continuation_tracks(&cont_json, &mut songs);
                    if songs.len() == prev_count && continuation.is_none() {
                        break;
                    }
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        if let Some(exp) = expected_count {
            if songs.len() > exp {
                songs.truncate(exp);
            }
        }

        Ok(songs)
    }

    // ─── Sincronización: Artistas Suscritos ───────────────────────────

    pub async fn fetch_subscribed_artists(&self) -> Result<Vec<YtmArtist>, EngineError> {
        let session = self.session.read().await;
        if extract_sapisid(&session.cookie).is_none() {
            return Err(EngineError::Unavailable(
                "Inicia sesión para sincronizar tus artistas suscritos.".into(),
            ));
        }

        let body = serde_json::json!({
            "context": self.build_context_json(&session),
            "browseId": "FEmusic_library_corpus_artists"
        });
        let headers = self.build_headers(&session);
        drop(session);

        let response = self
            .http
            .post("https://music.youtube.com/youtubei/v1/browse")
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| EngineError::Network(format!("Error al sincronizar artistas: {e}")))?;

        let json: Value = response
            .json()
            .await
            .map_err(|e| EngineError::Network(e.to_string()))?;

        let mut artists = Vec::new();
        collect_artists_from_browse(&json, &mut artists);
        Ok(artists)
    }

    // ─── Sincronización Completa ─────────────────────────────────────

    pub async fn full_sync(&self) -> Result<YtmSyncData, EngineError> {
        let (liked_songs_res, playlists_res, artists_res) = tokio::join!(
            self.fetch_liked_songs(),
            self.fetch_saved_playlists(),
            self.fetch_subscribed_artists()
        );

        let liked_songs = liked_songs_res.unwrap_or_default();
        let mut playlists = playlists_res.unwrap_or_default();
        let artists = artists_res.unwrap_or_default();

        // Precargar en paralelo las canciones exactas de cada playlist para guardarlas al instante
        let pl_ids: Vec<String> = playlists.iter().map(|p| p.id.clone()).collect();
        let mut tracks_map: HashMap<String, Vec<Song>> = HashMap::new();

        for chunk in pl_ids.chunks(4) {
            let chunk_futs = chunk.iter().map(|id| async {
                let tracks = self.fetch_playlist_tracks(id).await.unwrap_or_default();
                (id.clone(), tracks)
            });
            let results = futures::future::join_all(chunk_futs).await;
            for (id, tracks) in results {
                tracks_map.insert(id, tracks);
            }
        }

        for pl in &mut playlists {
            if let Some(tracks) = tracks_map.remove(&pl.id) {
                if !tracks.is_empty() {
                    pl.song_count = Some(tracks.len() as u32);
                }
                pl.tracks = tracks;
            }
        }

        Ok(YtmSyncData {
            liked_songs,
            playlists,
            artists,
            albums: Vec::new(),
        })
    }
}

// ─── Helpers de Hash y Parsing ────────────────────────────────────────

pub fn strip_vl(id: &str) -> &str {
    id.strip_prefix("VL").unwrap_or(id)
}

fn find_continuation_token(val: &Value) -> Option<String> {
    if let Value::Object(map) = val {
        if let Some(next_c) = map.get("nextContinuationData") {
            if let Some(token) = next_c["continuation"].as_str() {
                return Some(token.to_string());
            }
        }
        if let Some(reload_c) = map.get("reloadContinuationData") {
            if let Some(token) = reload_c["continuation"].as_str() {
                return Some(token.to_string());
            }
        }
        for (_, v) in map {
            if let Some(token) = find_continuation_token(v) {
                return Some(token);
            }
        }
    } else if let Value::Array(arr) = val {
        for v in arr {
            if let Some(token) = find_continuation_token(v) {
                return Some(token);
            }
        }
    }
    None
}

pub fn extract_sapisid(cookie: &str) -> Option<&str> {
    let mut fallback = None;
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            let key = k.trim();
            if key == "SAPISID" {
                return Some(v.trim());
            } else if key == "__Secure-3PAPISID" || key == "__Secure-1PAPISID" {
                fallback = Some(v.trim());
            }
        }
    }
    fallback
}

pub fn generate_sapisid_hash(sapisid: &str, origin: &str) -> (u64, String) {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut hasher = Sha1::new();
    hasher.update(format!("{timestamp} {sapisid} {origin}").as_bytes());
    let hash = format!("{:x}", hasher.finalize());
    (timestamp, hash)
}

fn build_sapisid_auth_header(cookie: &str, origin: &str) -> String {
    let mut parts = Vec::new();
    let mut sapisid_val = None;
    let mut p1_val = None;
    let mut p3_val = None;

    for part in cookie.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if key == "SAPISID" {
                sapisid_val = Some(val);
            } else if key == "__Secure-1PAPISID" {
                p1_val = Some(val);
            } else if key == "__Secure-3PAPISID" {
                p3_val = Some(val);
            }
        }
    }

    if let Some(s) = sapisid_val.or(p3_val).or(p1_val) {
        let (ts, h) = generate_sapisid_hash(s, origin);
        parts.push(format!("SAPISIDHASH {ts}_{h}"));
    }
    if let Some(s) = p1_val {
        let (ts, h) = generate_sapisid_hash(s, origin);
        parts.push(format!("SAPISID1PHASH {ts}_{h}"));
    }
    if let Some(s) = p3_val {
        let (ts, h) = generate_sapisid_hash(s, origin);
        parts.push(format!("SAPISID3PHASH {ts}_{h}"));
    }

    parts.join(" ")
}

fn parse_duration_str(s: &str) -> Option<u32> {
    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        2 => {
            let m: u32 = parts[0].trim().parse().ok()?;
            let s: u32 = parts[1].trim().parse().ok()?;
            Some(m * 60 + s)
        }
        3 => {
            let h: u32 = parts[0].trim().parse().ok()?;
            let m: u32 = parts[1].trim().parse().ok()?;
            let s: u32 = parts[2].trim().parse().ok()?;
            Some(h * 3600 + m * 60 + s)
        }
        _ => None,
    }
}

fn extract_playlist_song_count(json: &Value) -> Option<usize> {
    let check_runs = |runs: &Value| -> Option<usize> {
        if let Some(arr) = runs.as_array() {
            for run in arr {
                if let Some(text) = run.get("text").and_then(|t| t.as_str()) {
                    let trimmed = text.trim();
                    for word in trimmed.split_whitespace() {
                        let clean: String = word.chars().filter(|c| c.is_ascii_digit()).collect();
                        if let Ok(num) = clean.parse::<usize>() {
                            if num > 0 {
                                return Some(num);
                            }
                        }
                    }
                }
            }
        }
        None
    };

    let pointers = [
        "/header/musicResponsiveHeaderRenderer/secondSubtitle/runs",
        "/header/musicResponsiveHeaderRenderer/subtitle/runs",
        "/header/musicEditablePlaylistDetailHeaderRenderer/header/musicResponsiveHeaderRenderer/secondSubtitle/runs",
        "/header/musicEditablePlaylistDetailHeaderRenderer/header/musicResponsiveHeaderRenderer/subtitle/runs",
        "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicResponsiveHeaderRenderer/secondSubtitle/runs",
        "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicResponsiveHeaderRenderer/subtitle/runs",
        "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicEditablePlaylistDetailHeaderRenderer/header/musicResponsiveHeaderRenderer/secondSubtitle/runs",
        "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicEditablePlaylistDetailHeaderRenderer/header/musicResponsiveHeaderRenderer/subtitle/runs",
    ];

    for ptr in &pointers {
        if let Some(runs) = json.pointer(ptr) {
            if let Some(c) = check_runs(runs) {
                return Some(c);
            }
        }
    }

    None
}

fn find_first_playlist_shelf(json: &Value) -> Option<&Value> {
    // 1. Camino directo: twoColumnBrowseResultsRenderer -> secondaryContents -> sectionListRenderer -> contents
    if let Some(sec) = json.pointer(
        "/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents",
    ) {
        if let Some(arr) = sec.as_array() {
            for item in arr {
                if let Some(shelf) = item.get("musicPlaylistShelfRenderer") {
                    return Some(shelf);
                }
                if let Some(shelf) =
                    item.pointer("/itemSectionRenderer/contents/0/musicPlaylistShelfRenderer")
                {
                    return Some(shelf);
                }
                if let Some(shelf) = item.get("musicShelfRenderer") {
                    let title = shelf
                        .pointer("/title/runs/0/text")
                        .and_then(|t| t.as_str())
                        .unwrap_or("");
                    let tl = title.to_lowercase();
                    if !tl.contains("sugerencia")
                        && !tl.contains("suggestion")
                        && !tl.contains("relacionad")
                    {
                        return Some(shelf);
                    }
                }
            }
        }
    }

    // 2. Camino directo: singleColumnBrowseResultsRenderer -> tabs[0] -> tabRenderer -> content -> sectionListRenderer -> contents
    if let Some(sec) = json.pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents") {
        if let Some(arr) = sec.as_array() {
            for item in arr {
                if let Some(shelf) = item.get("musicPlaylistShelfRenderer") {
                    return Some(shelf);
                }
                if let Some(shelf) = item.pointer("/itemSectionRenderer/contents/0/musicPlaylistShelfRenderer") {
                    return Some(shelf);
                }
                if let Some(shelf) = item.get("musicShelfRenderer") {
                    let title = shelf.pointer("/title/runs/0/text").and_then(|t| t.as_str()).unwrap_or("");
                    let tl = title.to_lowercase();
                    if !tl.contains("sugerencia") && !tl.contains("suggestion") && !tl.contains("relacionad") {
                        return Some(shelf);
                    }
                }
            }
        }
    }

    // 3. Fallback: buscar únicamente el primer musicPlaylistShelfRenderer
    find_shelf_by_name(json, "musicPlaylistShelfRenderer")
}

fn find_shelf_by_name<'a>(val: &'a Value, name: &str) -> Option<&'a Value> {
    if let Value::Object(map) = val {
        if let Some(shelf) = map.get(name) {
            return Some(shelf);
        }
        for (_, v) in map {
            if let Some(shelf) = find_shelf_by_name(v, name) {
                return Some(shelf);
            }
        }
    } else if let Value::Array(arr) = val {
        for v in arr {
            if let Some(shelf) = find_shelf_by_name(v, name) {
                return Some(shelf);
            }
        }
    }
    None
}

fn parse_shelf_contents(shelf: &Value, songs: &mut Vec<Song>) -> Option<String> {
    let mut next_token = None;
    if let Some(contents) = shelf.get("contents").and_then(|c| c.as_array()) {
        for item in contents {
            if let Some(renderer) = item.get("musicResponsiveListItemRenderer") {
                if let Some(song) = parse_song_renderer(renderer) {
                    if !songs.iter().any(|s| s.id == song.id) {
                        songs.push(song);
                    }
                }
            } else if let Some(cont_item) = item.get("continuationItemRenderer") {
                if let Some(token) = cont_item
                    .pointer("/continuationEndpoint/continuationCommand/token")
                    .and_then(|t| t.as_str())
                {
                    next_token = Some(token.to_string());
                } else if let Some(token) = cont_item
                    .pointer("/continuationEndpoint/nextContinuationData/continuation")
                    .and_then(|t| t.as_str())
                {
                    next_token = Some(token.to_string());
                }
            }
        }
    }

    if next_token.is_none() {
        if let Some(conts) = shelf.get("continuations").and_then(|c| c.as_array()) {
            for cont in conts {
                if let Some(t) = cont
                    .pointer("/nextContinuationData/continuation")
                    .and_then(|t| t.as_str())
                {
                    next_token = Some(t.to_string());
                    break;
                }
            }
        }
    }

    next_token
}

fn extract_playlist_shelf_tracks(json: &Value, songs: &mut Vec<Song>) -> Option<String> {
    if let Some(shelf) = find_first_playlist_shelf(json) {
        parse_shelf_contents(shelf, songs)
    } else {
        None
    }
}

fn extract_playlist_continuation_tracks(
    cont_json: &Value,
    songs: &mut Vec<Song>,
) -> Option<String> {
    // 1. continuationContents.musicPlaylistShelfContinuation
    if let Some(pl_cont) = cont_json.pointer("/continuationContents/musicPlaylistShelfContinuation")
    {
        return parse_shelf_contents(pl_cont, songs);
    }

    // 2. continuationContents.musicShelfContinuation
    if let Some(shelf_cont) = cont_json.pointer("/continuationContents/musicShelfContinuation") {
        return parse_shelf_contents(shelf_cont, songs);
    }

    // 3. onResponseReceivedActions -> appendContinuationItemsAction
    if let Some(actions) = cont_json
        .get("onResponseReceivedActions")
        .and_then(|a| a.as_array())
    {
        for action in actions {
            if let Some(items) = action
                .pointer("/appendContinuationItemsAction/continuationItems")
                .and_then(|i| i.as_array())
            {
                let mut next_token = None;
                for item in items {
                    if let Some(renderer) = item.get("musicResponsiveListItemRenderer") {
                        if let Some(song) = parse_song_renderer(renderer) {
                            if !songs.iter().any(|s| s.id == song.id) {
                                songs.push(song);
                            }
                        }
                    } else if let Some(cont_item) = item.get("continuationItemRenderer") {
                        if let Some(token) = cont_item
                            .pointer("/continuationEndpoint/continuationCommand/token")
                            .and_then(|t| t.as_str())
                        {
                            next_token = Some(token.to_string());
                        } else if let Some(token) = cont_item
                            .pointer("/continuationEndpoint/nextContinuationData/continuation")
                            .and_then(|t| t.as_str())
                        {
                            next_token = Some(token.to_string());
                        }
                    }
                }
                return next_token;
            }
        }
    }

    // 4. continuationContents.sectionListContinuation
    if let Some(sec_contents) = cont_json
        .pointer("/continuationContents/sectionListContinuation/contents")
        .and_then(|c| c.as_array())
    {
        for sec in sec_contents {
            if let Some(shelf) = sec
                .get("musicPlaylistShelfRenderer")
                .or_else(|| sec.get("musicShelfRenderer"))
            {
                return parse_shelf_contents(shelf, songs);
            }
        }
    }

    None
}

fn parse_song_renderer(r: &Value) -> Option<Song> {
    let id = r["playlistItemData"]["videoId"]
        .as_str()
        .or_else(|| {
            r["overlay"]["musicItemThumbnailOverlayRenderer"]["content"]["musicPlayButtonRenderer"]
                ["playNavigationEndpoint"]["watchEndpoint"]["videoId"]
                .as_str()
        })
        .or_else(|| {
            r.pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/videoId")
                .and_then(|v| v.as_str())
        })?
        .to_string();

    let flex = r["flexColumns"].as_array()?;
    let col0 = flex.first()?;
    let title = col0["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"]
        .as_array()?
        .first()?["text"]
        .as_str()?
        .to_string();

    let mut artist = String::new();
    let mut album = None;
    let mut artist_id = None;

    if let Some(col1) = flex.get(1) {
        if let Some(runs) =
            col1["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"].as_array()
        {
            if let Some(first_run) = runs.first() {
                if let Some(t) = first_run["text"].as_str() {
                    artist = t.to_string();
                }
                artist_id = first_run["navigationEndpoint"]["browseEndpoint"]["browseId"]
                    .as_str()
                    .map(|s| s.to_string());
            }
            if runs.len() >= 3 {
                if let Some(alb_run) = runs.get(2) {
                    album = alb_run["text"].as_str().map(|s| s.to_string());
                }
            }
        }
    }

    let duration = r["fixedColumns"]
        .as_array()
        .and_then(|f| f.first())
        .and_then(|c| c["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"].as_array())
        .and_then(|runs| runs.first())
        .and_then(|r| r["text"].as_str())
        .and_then(parse_duration_str);

    let thumbnail = r["thumbnail"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"]
        .as_array()
        .and_then(|arr| arr.last())
        .and_then(|th| th["url"].as_str())
        .map(|s| s.to_string());

    let explicit = r["badges"]
        .as_array()
        .map(|b| {
            b.iter().any(|badge| {
                badge["musicInlineBadgeRenderer"]["icon"]["iconType"].as_str()
                    == Some("MUSIC_EXPLICIT_BADGE")
            })
        })
        .unwrap_or(false);

    Some(Song {
        id,
        title,
        artist,
        primary_artist: None,
        album,
        duration,
        thumbnail,
        explicit,
        artist_id,
    })
}

fn collect_playlists_from_browse(val: &Value, playlists: &mut Vec<YtmPlaylist>) {
    if let Value::Object(map) = val {
        if let Some(renderer) = map.get("musicTwoRowItemRenderer") {
            if let Some(pl) = parse_playlist_two_row(renderer) {
                if !playlists.iter().any(|p| p.id == pl.id) {
                    playlists.push(pl);
                }
            }
            return;
        }

        if let Some(renderer) = map.get("musicResponsiveListItemRenderer") {
            if let Some(pl) = parse_playlist_responsive(renderer) {
                if !playlists.iter().any(|p| p.id == pl.id) {
                    playlists.push(pl);
                }
            }
            return;
        }

        for (_, v) in map {
            collect_playlists_from_browse(v, playlists);
        }
    } else if let Value::Array(arr) = val {
        for v in arr {
            collect_playlists_from_browse(v, playlists);
        }
    }
}

fn parse_playlist_two_row(r: &Value) -> Option<YtmPlaylist> {
    let raw_browse_id = r["navigationEndpoint"]["browseEndpoint"]["browseId"]
        .as_str()
        .or_else(|| r["navigationEndpoint"]["watchEndpoint"]["playlistId"].as_str())?
        .to_string();

    let clean_id = strip_vl(&raw_browse_id).to_string();
    if clean_id == "LM" || clean_id == "SE" {
        return None;
    }

    let title = r["title"]["runs"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|t| t["text"].as_str())
        .or_else(|| r["title"]["simpleText"].as_str())?
        .to_string();

    let thumbnail = r["thumbnailRenderer"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"]
        .as_array()
        .or_else(|| r["thumbnail"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"].as_array())
        .and_then(|arr| arr.last())
        .and_then(|th| th["url"].as_str())
        .map(|s| s.to_string());

    let song_count = r["subtitle"]["runs"].as_array().and_then(|runs| {
        for run in runs {
            if let Some(text) = run["text"].as_str() {
                let digits: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
                if let Ok(count) = digits.parse::<u32>() {
                    return Some(count);
                }
            }
        }
        None
    });

    Some(YtmPlaylist {
        id: clean_id,
        title,
        thumbnail,
        song_count,
        is_editable: true,
        tracks: Vec::new(),
    })
}

fn parse_playlist_responsive(r: &Value) -> Option<YtmPlaylist> {
    let raw_browse_id = r["navigationEndpoint"]["browseEndpoint"]["browseId"]
        .as_str()
        .or_else(|| r["playlistItemData"]["playlistId"].as_str())
        .or_else(|| r["navigationEndpoint"]["watchEndpoint"]["playlistId"].as_str())?
        .to_string();

    let clean_id = strip_vl(&raw_browse_id).to_string();
    if clean_id == "LM" || clean_id == "SE" {
        return None;
    }

    if !raw_browse_id.starts_with("VL")
        && !clean_id.starts_with("PL")
        && !clean_id.starts_with("RD")
    {
        return None;
    }

    let flex = r["flexColumns"].as_array()?;
    let col0 = flex.first()?;
    let title = col0["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|t| t["text"].as_str())
        .or_else(|| {
            col0["musicResponsiveListItemFlexColumnRenderer"]["text"]["simpleText"].as_str()
        })?
        .to_string();

    let thumbnail = r["thumbnail"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"]
        .as_array()
        .or_else(|| {
            r["thumbnailRenderer"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"].as_array()
        })
        .and_then(|arr| arr.last())
        .and_then(|th| th["url"].as_str())
        .map(|s| s.to_string());

    let song_count = flex.get(1).and_then(|col| {
        col["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"]
            .as_array()
            .and_then(|runs| {
                for run in runs {
                    if let Some(text) = run["text"].as_str() {
                        let digits: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
                        if let Ok(count) = digits.parse::<u32>() {
                            return Some(count);
                        }
                    }
                }
                None
            })
    });

    Some(YtmPlaylist {
        id: clean_id,
        title,
        thumbnail,
        song_count,
        is_editable: true,
        tracks: Vec::new(),
    })
}

fn collect_artists_from_browse(val: &Value, artists: &mut Vec<YtmArtist>) {
    if let Value::Object(map) = val {
        if let Some(renderer) = map.get("musicTwoRowItemRenderer") {
            if let Some(art) = parse_artist_two_row(renderer) {
                if !artists.iter().any(|a| a.id == art.id) {
                    artists.push(art);
                }
            }
            return;
        }

        if let Some(renderer) = map.get("musicResponsiveListItemRenderer") {
            if let Some(art) = parse_artist_responsive(renderer) {
                if !artists.iter().any(|a| a.id == art.id) {
                    artists.push(art);
                }
            }
            return;
        }

        for (_, v) in map {
            collect_artists_from_browse(v, artists);
        }
    } else if let Value::Array(arr) = val {
        for v in arr {
            collect_artists_from_browse(v, artists);
        }
    }
}

fn parse_artist_responsive(r: &Value) -> Option<YtmArtist> {
    let browse_id = r["navigationEndpoint"]["browseEndpoint"]["browseId"]
        .as_str()?
        .to_string();

    let page_type = r["navigationEndpoint"]["browseEndpoint"]
        ["browseEndpointContextSupportedConfigs"]["browseEndpointContextMusicConfig"]["pageType"]
        .as_str()
        .unwrap_or("");
    if !page_type.contains("ARTIST") && !browse_id.starts_with("UC") {
        return None;
    }

    let flex = r["flexColumns"].as_array()?;
    let col0 = flex.first()?;
    let name = col0["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|t| t["text"].as_str())?
        .to_string();

    let thumbnail = r["thumbnail"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"]
        .as_array()
        .and_then(|arr| arr.last())
        .and_then(|th| th["url"].as_str())
        .map(|s| s.to_string());

    let subscribers = flex.get(1).and_then(|col| {
        col["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"]
            .as_array()
            .and_then(|runs| runs.first())
            .and_then(|r| r["text"].as_str())
            .map(|s| s.to_string())
    });

    Some(YtmArtist {
        id: browse_id,
        name,
        thumbnail,
        subscribers,
    })
}

fn parse_artist_two_row(r: &Value) -> Option<YtmArtist> {
    let browse_id = r["navigationEndpoint"]["browseEndpoint"]["browseId"]
        .as_str()?
        .to_string();

    let name = r["title"]["runs"].as_array()?.first()?["text"]
        .as_str()?
        .to_string();

    let thumbnail = r["thumbnailRenderer"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"]
        .as_array()
        .and_then(|arr| arr.last())
        .and_then(|th| th["url"].as_str())
        .map(|s| s.to_string());

    let subscribers = r["subtitle"]["runs"]
        .as_array()
        .and_then(|runs| runs.first())
        .and_then(|r| r["text"].as_str())
        .map(|s| s.to_string());

    Some(YtmArtist {
        id: browse_id,
        name,
        thumbnail,
        subscribers,
    })
}
