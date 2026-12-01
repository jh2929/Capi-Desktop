use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use handy_cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde_json::json;
use tauri::Emitter;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

const MODEL_FILENAME: &str = "ggml-base-q5_1.bin";
const MODEL_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base-q5_1.bin";
const TARGET_SAMPLE_RATE: u32 = 16_000;
const MAX_RECORD_SECS: u64 = 15;
const VAD_SILENCE_STOP_MS: u64 = 850;

pub struct ActiveCaptureSession {
    pub stop_flag: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
    pub finalized: Arc<AtomicBool>,
    pub samples: Arc<Mutex<Vec<f32>>>,
    pub worker: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone)]
pub struct VoiceEngineState {
    pub model_dir: PathBuf,
    pub model_ctx: Arc<Mutex<Option<Arc<WhisperContext>>>>,
    pub model_loading: Arc<AtomicBool>,
    pub active_session: Arc<Mutex<Option<ActiveCaptureSession>>>,
}

impl VoiceEngineState {
    pub fn new(capi_dir: &Path) -> Self {
        Self {
            model_dir: capi_dir.join("models"),
            model_ctx: Arc::new(Mutex::new(None)),
            model_loading: Arc::new(AtomicBool::new(false)),
            active_session: Arc::new(Mutex::new(None)),
        }
    }

    pub fn model_path(&self) -> PathBuf {
        self.model_dir.join(MODEL_FILENAME)
    }
}

pub fn prewarm_voice_engine(state: VoiceEngineState) {
    tauri::async_runtime::spawn(async move {
        let _ = ensure_model_loaded(&state).await;
    });
}

pub async fn ensure_model_loaded(state: &VoiceEngineState) -> Result<Arc<WhisperContext>, String> {
    if let Ok(guard) = state.model_ctx.lock() {
        if let Some(ref ctx) = *guard {
            return Ok(ctx.clone());
        }
    }

    // Wait briefly if startup prewarm is already loading/downloading
    while state.model_loading.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(80)).await;
        if let Ok(guard) = state.model_ctx.lock() {
            if let Some(ref ctx) = *guard {
                return Ok(ctx.clone());
            }
        }
    }

    if let Ok(guard) = state.model_ctx.lock() {
        if let Some(ref ctx) = *guard {
            return Ok(ctx.clone());
        }
    }

    state.model_loading.store(true, Ordering::SeqCst);
    let model_dir = state.model_dir.clone();
    let model_path = state.model_path();

    let res = async {
        if !model_dir.exists() {
            std::fs::create_dir_all(&model_dir)
                .map_err(|e| format!("No se pudo crear carpeta de modelos de voz: {e}"))?;
        }

        let needs_download = match std::fs::metadata(&model_path) {
            Ok(m) => m.len() < 20_000_000,
            Err(_) => true,
        };

        if needs_download {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(120))
                .build()
                .map_err(|e| format!("Error creando cliente HTTP para modelo de voz: {e}"))?;

            let resp = client
                .get(MODEL_URL)
                .send()
                .await
                .map_err(|e| format!("No se pudo descargar el modelo de voz: {e}"))?;

            if !resp.status().is_success() {
                return Err(format!(
                    "Descarga del modelo de voz falló (HTTP {})",
                    resp.status()
                ));
            }

            let bytes = resp
                .bytes()
                .await
                .map_err(|e| format!("Error leyendo bytes del modelo de voz: {e}"))?;

            let tmp_path = model_path.with_extension("bin.tmp");
            tokio::task::spawn_blocking({
                let tmp_path = tmp_path.clone();
                let model_path = model_path.clone();
                move || -> Result<(), String> {
                    std::fs::write(&tmp_path, &bytes)
                        .map_err(|e| format!("Error guardando modelo de voz: {e}"))?;
                    std::fs::rename(&tmp_path, &model_path)
                        .map_err(|e| format!("Error finalizando modelo de voz: {e}"))?;
                    Ok(())
                }
            })
            .await
            .map_err(|e| format!("Error en tarea de guardado: {e}"))??;
        }

        let path_str = model_path.to_string_lossy().to_string();
        let ctx = tokio::task::spawn_blocking(move || {
            WhisperContext::new_with_params(&path_str, WhisperContextParameters::default())
                .map_err(|e| format!("Error inicializando motor Whisper: {e}"))
        })
        .await
        .map_err(|e| format!("Error cargando Whisper: {e}"))??;

        let arc_ctx = Arc::new(ctx);
        if let Ok(mut guard) = state.model_ctx.lock() {
            *guard = Some(arc_ctx.clone());
        }
        Ok(arc_ctx)
    }
    .await;

    state.model_loading.store(false, Ordering::SeqCst);
    res
}

pub fn resample_to_16k_mono(input: &[f32], src_rate: u32, channels: usize) -> Vec<f32> {
    if input.is_empty() || channels == 0 || src_rate == 0 {
        return Vec::new();
    }

    let frame_count = input.len() / channels;
    if frame_count == 0 {
        return Vec::new();
    }

    let mono: Vec<f32> = if channels == 1 {
        input.to_vec()
    } else {
        (0..frame_count)
            .map(|i| {
                let base = i * channels;
                let sum: f32 = input[base..base + channels].iter().copied().sum();
                sum / channels as f32
            })
            .collect()
    };

    if src_rate == TARGET_SAMPLE_RATE {
        return mono;
    }

    let ratio = TARGET_SAMPLE_RATE as f64 / src_rate as f64;
    let out_len = ((mono.len() as f64) * ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = (i as f64) / ratio;
        let idx = src_pos.floor() as usize;
        let frac = (src_pos - idx as f64) as f32;
        let s0 = mono.get(idx).copied().unwrap_or(0.0);
        let s1 = mono.get(idx + 1).copied().unwrap_or(s0);
        out.push(s0 + (s1 - s0) * frac);
    }
    out
}

fn calc_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
    (sum_sq / samples.len() as f32).sqrt()
}

fn trim_silence(samples: &[f32]) -> &[f32] {
    let window = 320; // 20ms at 16kHz
    if samples.len() < window * 2 {
        return samples;
    }
    let threshold = 0.004f32;
    let mut start_idx = 0usize;
    let mut end_idx = samples.len();

    let mut i = 0;
    while i + window <= samples.len() {
        if calc_rms(&samples[i..i + window]) > threshold {
            start_idx = i.saturating_sub(window * 4);
            break;
        }
        i += window;
    }

    let mut j = samples.len();
    while j >= window {
        let s = j - window;
        if calc_rms(&samples[s..j]) > threshold {
            end_idx = (j + window * 4).min(samples.len());
            break;
        }
        j -= window;
    }

    if end_idx <= start_idx {
        samples
    } else {
        &samples[start_idx..end_idx]
    }
}

pub fn clean_transcribed_text(raw: &str) -> String {
    let mut cleaned = raw.trim().to_string();
    for artifact in [
        "[BLANK_AUDIO]",
        "[Música]",
        "[MÚSICA]",
        "[Music]",
        "[MUSIC]",
        "(Música)",
        "(Music)",
        "(music)",
        "[Silence]",
        "[Silencio]",
        "[Aplausos]",
        "[Applause]",
    ] {
        cleaned = cleaned.replace(artifact, "");
    }
    let trimmed = cleaned.trim();
    // Strip single trailing punctuation added by Whisper for cleaner music search queries
    let no_punct = trimmed.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | '!' | '?'));
    no_punct.trim().to_string()
}

pub fn transcribe_samples(ctx: &WhisperContext, samples: &[f32]) -> Result<String, String> {
    let trimmed = trim_silence(samples);
    if trimmed.len() < (TARGET_SAMPLE_RATE as usize / 6) {
        return Ok(String::new());
    }

    let mut padded = if trimmed.len() < TARGET_SAMPLE_RATE as usize {
        let mut buf = Vec::with_capacity(TARGET_SAMPLE_RATE as usize + 1600);
        buf.extend_from_slice(trimmed);
        buf.resize(TARGET_SAMPLE_RATE as usize, 0.0);
        buf
    } else {
        let mut buf = Vec::with_capacity(trimmed.len() + 3200);
        buf.extend_from_slice(trimmed);
        buf.resize(trimmed.len() + 3200, 0.0);
        buf
    };

    // Normalize peak gently if mic input is quiet
    let peak = padded.iter().fold(0.0f32, |acc, &x| acc.max(x.abs()));
    if peak > 0.005 && peak < 0.35 {
        let gain = (0.7 / peak).min(8.0);
        for s in &mut padded {
            *s = (*s * gain).clamp(-1.0, 1.0);
        }
    }

    let mut state = ctx
        .create_state()
        .map_err(|e| format!("Error creando estado Whisper: {e}"))?;

    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8) as i32)
        .unwrap_or(4);
    params.set_n_threads(threads);
    params.set_language(None); // Auto-detect Spanish, English, etc.
    params.set_translate(false);
    params.set_no_context(true);
    params.set_single_segment(true);
    params.set_no_timestamps(true);
    params.set_suppress_blank(true);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_initial_prompt(
        "Búsqueda de música en español e inglés. Canciones, artistas: Melendi, Bad Bunny, Queen, The Weeknd, Coldplay.",
    );

    state
        .full(params, &padded)
        .map_err(|e| format!("Error transcribiendo audio: {e}"))?;

    let num_segments = state.full_n_segments();
    let mut combined = String::new();
    for i in 0..num_segments {
        if let Some(seg) = state.get_segment(i) {
            if let Ok(seg_text) = seg.to_str_lossy() {
                if !combined.is_empty() {
                    combined.push(' ');
                }
                combined.push_str(seg_text.trim());
            }
        }
    }

    Ok(clean_transcribed_text(&combined))
}

fn pick_input_host_and_device() -> Result<(handy_cpal::Host, handy_cpal::Device), String> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(host) = handy_cpal::host_from_id(handy_cpal::HostId::PulseAudio) {
            if let Some(dev) = host.default_input_device() {
                return Ok((host, dev));
            }
        }
    }
    let host = handy_cpal::default_host();
    let dev = host
        .default_input_device()
        .ok_or_else(|| "No se encontró ningún micrófono disponible en el sistema.".to_string())?;
    Ok((host, dev))
}

#[tauri::command]
pub async fn iniciar_dictado_voz(
    app: tauri::AppHandle,
    state: tauri::State<'_, VoiceEngineState>,
) -> Result<String, String> {
    // Cancel any previous session cleanly
    cancel_active_session(&state);

    // Ensure model is ready in RAM before or while starting capture
    let ctx = ensure_model_loaded(&state).await?;

    let (_host, device) = pick_input_host_and_device()?;
    let supported_cfg = device
        .default_input_config()
        .map_err(|e| format!("No se pudo obtener configuración del micrófono: {e}"))?;

    let src_rate = supported_cfg.sample_rate();
    let channels = supported_cfg.channels() as usize;
    let sample_format = supported_cfg.sample_format();
    let config: handy_cpal::StreamConfig = supported_cfg.into();

    let stop_flag = Arc::new(AtomicBool::new(false));
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let finalized = Arc::new(AtomicBool::new(false));
    let samples = Arc::new(Mutex::new(Vec::<f32>::with_capacity(
        TARGET_SAMPLE_RATE as usize * 8,
    )));

    let (tx, rx) = mpsc::channel::<Vec<f32>>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let worker_stop = stop_flag.clone();
    let worker_cancel = cancel_flag.clone();
    let worker_finalized = finalized.clone();
    let worker_samples = samples.clone();
    let active_slot = state.active_session.clone();
    let app_clone = app.clone();
    let ctx_clone = ctx.clone();

    let worker = std::thread::Builder::new()
        .name("capi-voice-capture".into())
        .spawn(move || {
            let err_cb = |err| {
                eprintln!("[VOICE] Stream error: {err}");
            };

            let stream_res = match sample_format {
                handy_cpal::SampleFormat::F32 => {
                    let tx = tx.clone();
                    device
                        .build_input_stream(
                            config.clone(),
                            move |data: &[f32], _| {
                                let resampled = resample_to_16k_mono(data, src_rate, channels);
                                let _ = tx.send(resampled);
                            },
                            err_cb,
                            None,
                        )
                        .map_err(|e| format!("Error abriendo flujo de audio: {e}"))
                }
                handy_cpal::SampleFormat::I16 => {
                    let tx = tx.clone();
                    device
                        .build_input_stream(
                            config.clone(),
                            move |data: &[i16], _| {
                                let floats: Vec<f32> =
                                    data.iter().map(|&s| s as f32 / 32768.0).collect();
                                let resampled = resample_to_16k_mono(&floats, src_rate, channels);
                                let _ = tx.send(resampled);
                            },
                            err_cb,
                            None,
                        )
                        .map_err(|e| format!("Error abriendo flujo de audio: {e}"))
                }
                handy_cpal::SampleFormat::U16 => {
                    let tx = tx.clone();
                    device
                        .build_input_stream(
                            config.clone(),
                            move |data: &[u16], _| {
                                let floats: Vec<f32> = data
                                    .iter()
                                    .map(|&s| (s as f32 - 32768.0) / 32768.0)
                                    .collect();
                                let resampled = resample_to_16k_mono(&floats, src_rate, channels);
                                let _ = tx.send(resampled);
                            },
                            err_cb,
                            None,
                        )
                        .map_err(|e| format!("Error abriendo flujo de audio: {e}"))
                }
                _ => Err("Formato de audio del micrófono no soportado".to_string()),
            };

            let stream = match stream_res {
                Ok(s) => {
                    if let Err(e) = s.play() {
                        let _ = ready_tx.send(Err(format!("No se pudo activar micrófono: {e}")));
                        return;
                    }
                    let _ = ready_tx.send(Ok(()));
                    s
                }
                Err(msg) => {
                    let _ = ready_tx.send(Err(msg));
                    return;
                }
            };

            let started_at = Instant::now();
            let mut last_level_emit = Instant::now();
            let mut noise_floor = 0.008f32;
            let mut speech_frames = 0u32;
            let mut speech_started = false;
            let mut silence_since: Option<Instant> = None;
            let mut auto_triggered = false;

            while !worker_stop.load(Ordering::SeqCst) && !worker_cancel.load(Ordering::SeqCst) {
                if started_at.elapsed() >= Duration::from_secs(MAX_RECORD_SECS) {
                    auto_triggered = true;
                    break;
                }

                match rx.recv_timeout(Duration::from_millis(40)) {
                    Ok(chunk) => {
                        let rms = calc_rms(&chunk);
                        if let Ok(mut buf) = worker_samples.lock() {
                            buf.extend_from_slice(&chunk);
                        }

                        // Calibrate noise floor over initial 180ms before speech
                        if started_at.elapsed() < Duration::from_millis(180) {
                            noise_floor = noise_floor.max(rms * 2.1).clamp(0.005, 0.035);
                        }

                        let speech_threshold = noise_floor.max(0.011);
                        let is_voice = rms >= speech_threshold;

                        if is_voice {
                            speech_frames = speech_frames.saturating_add(1);
                            if speech_frames >= 2 {
                                speech_started = true;
                            }
                            silence_since = None;
                        } else if speech_started {
                            let mark = silence_since.get_or_insert_with(Instant::now);
                            if mark.elapsed() >= Duration::from_millis(VAD_SILENCE_STOP_MS) {
                                auto_triggered = true;
                                break;
                            }
                        }

                        if last_level_emit.elapsed() >= Duration::from_millis(60) {
                            last_level_emit = Instant::now();
                            let norm = (rms * 10.0).clamp(0.0, 1.0);
                            let _ = app_clone.emit(
                                "voice-level",
                                json!({ "level": norm, "speech": speech_started }),
                            );
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }

            drop(stream);

            if auto_triggered
                && !worker_cancel.load(Ordering::SeqCst)
                && !worker_finalized.swap(true, Ordering::SeqCst)
            {
                let captured = worker_samples
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                if let Ok(mut guard) = active_slot.lock() {
                    *guard = None;
                }
                match transcribe_samples(&ctx_clone, &captured) {
                    Ok(text) if !text.is_empty() => {
                        let _ = app_clone.emit("voice-result", json!({ "text": text, "auto": true }));
                    }
                    Ok(_) => {
                        let _ = app_clone.emit(
                            "voice-error",
                            json!({ "message": "No se detectó voz clara. Intenta hablar más cerca del micrófono." }),
                        );
                    }
                    Err(e) => {
                        let _ = app_clone.emit("voice-error", json!({ "message": e }));
                    }
                }
            }
        })
        .map_err(|e| format!("No se pudo lanzar hilo de grabación: {e}"))?;

    match ready_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err("Tiempo de espera agotado abriendo micrófono.".to_string()),
    }

    let mut guard = state
        .active_session
        .lock()
        .map_err(|_| "Error bloqueando sesión de voz".to_string())?;
    *guard = Some(ActiveCaptureSession {
        stop_flag,
        cancel_flag,
        finalized,
        samples,
        worker: Some(worker),
    });

    Ok("ready".to_string())
}

#[tauri::command]
pub async fn detener_dictado_voz(
    state: tauri::State<'_, VoiceEngineState>,
) -> Result<String, String> {
    let session = {
        let mut guard = state
            .active_session
            .lock()
            .map_err(|_| "Error bloqueando sesión de voz".to_string())?;
        guard.take()
    };

    let Some(mut sess) = session else {
        return Ok(String::new());
    };

    if sess.finalized.swap(true, Ordering::SeqCst) {
        return Ok(String::new());
    }

    sess.stop_flag.store(true, Ordering::SeqCst);
    let ctx = ensure_model_loaded(&state).await?;

    tokio::task::spawn_blocking(move || {
        if let Some(worker) = sess.worker.take() {
            let _ = worker.join();
        }
        let captured = sess.samples.lock().map(|g| g.clone()).unwrap_or_default();
        let text = transcribe_samples(&ctx, &captured)?;
        if text.is_empty() {
            return Err("No se reconoció voz en el audio.".to_string());
        }
        Ok(text)
    })
    .await
    .map_err(|e| format!("Error finalizando dictado: {e}"))?
}

fn cancel_active_session(state: &VoiceEngineState) {
    if let Ok(mut guard) = state.active_session.lock() {
        if let Some(mut sess) = guard.take() {
            sess.cancel_flag.store(true, Ordering::SeqCst);
            sess.stop_flag.store(true, Ordering::SeqCst);
            sess.finalized.store(true, Ordering::SeqCst);
            if let Some(worker) = sess.worker.take() {
                std::thread::spawn(move || {
                    let _ = worker.join();
                });
            }
        }
    }
}

#[tauri::command]
pub fn cancelar_dictado_voz(state: tauri::State<'_, VoiceEngineState>) {
    cancel_active_session(&state);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_48k_stereo_to_16k_mono() {
        let stereo_48k = vec![0.5f32; 48_000 * 2];
        let mono_16k = resample_to_16k_mono(&stereo_48k, 48_000, 2);
        assert_eq!(mono_16k.len(), 16_000);
        assert!((mono_16k[0] - 0.5).abs() < 1e-4);
    }

    #[test]
    fn cleans_whisper_artifacts_and_trailing_punctuation() {
        assert_eq!(clean_transcribed_text("  Melendi. "), "Melendi");
        assert_eq!(
            clean_transcribed_text("[Música] Blinding Lights?"),
            "Blinding Lights"
        );
        assert_eq!(clean_transcribed_text("[BLANK_AUDIO]"), "");
    }
}
