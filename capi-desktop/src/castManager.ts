import { invoke } from "@tauri-apps/api/core";

export interface CastDevice {
  id: string;
  name: string;
  type: "chromecast" | "android_tv" | "smart_tv" | "airplay" | "speaker";
  model?: string;
  ip?: string;
  port?: number;
  location?: string;
  control_url?: string;
  rendering_control_url?: string;
}

export interface CastServerInfo {
  active: boolean;
  port: number;
  token: string;
  lan_ip: string;
  tv_url: string;
}

export interface TransmitResult {
  ok: boolean;
  direct_cast: boolean;
  method: string;
  tv_url: string;
  message: string;
}

export interface CastTrackPayload {
  id?: string;
  title?: string;
  artist?: string;
  album?: string;
  url?: string;
  thumbnail?: string;
  position?: number;
}

export type CastState = "disconnected" | "connecting" | "connected";

export interface CastSession {
  state: CastState;
  device: CastDevice | null;
  volume: number;
  muted: boolean;
  muteLocal: boolean;
  isScanning: boolean;
  tvUrl: string | null;
  method: string | null;
  statusMessage: string | null;
}

type Listener = (session: CastSession) => void;

class CastManager {
  private session: CastSession = {
    state: "disconnected",
    device: null,
    volume: 1,
    muted: false,
    muteLocal: true,
    isScanning: false,
    tvUrl: null,
    method: null,
    statusMessage: null,
  };

  private listeners: Set<Listener> = new Set();
  private availableDevices: CastDevice[] = [];
  private volumeTimer: number | null = null;

  public getSession(): CastSession {
    return { ...this.session };
  }

  public getAvailableDevices(): CastDevice[] {
    return [...this.availableDevices];
  }

  public subscribe(listener: Listener): () => void {
    this.listeners.add(listener);
    listener({ ...this.session });
    return () => {
      this.listeners.delete(listener);
    };
  }

  private notify() {
    for (const listener of this.listeners) {
      listener({ ...this.session });
    }
  }

  public async scanDevices(): Promise<CastDevice[]> {
    this.session = { ...this.session, isScanning: true };
    this.notify();

    try {
      const found = await invoke<CastDevice[]>("descubrir_dispositivos_cast");
      if (Array.isArray(found)) {
        const manualDevices = this.availableDevices.filter(d => d.id.startsWith("manual_"));
        const merged = [...found];
        for (const m of manualDevices) {
          if (!merged.some(d => d.ip === m.ip)) {
            merged.push(m);
          }
        }
        this.availableDevices = merged;
      }
    } catch (err) {
      console.warn("[CastManager] Error discovering network cast devices:", err);
    } finally {
      this.session = { ...this.session, isScanning: false };
      this.notify();
    }

    return this.availableDevices;
  }

  public addManualDevice(ip: string, name: string = "Smart TV"): CastDevice {
    const cleanIp = ip.trim();
    const newDev: CastDevice = {
      id: `manual_${cleanIp}`,
      name: name || `Smart TV (${cleanIp})`,
      type: "smart_tv",
      model: "Dispositivo LAN",
      ip: cleanIp,
      port: 8009,
    };

    const existingIdx = this.availableDevices.findIndex(d => d.ip === cleanIp);
    if (existingIdx >= 0) {
      this.availableDevices[existingIdx] = newDev;
    } else {
      this.availableDevices.unshift(newDev);
    }
    this.notify();
    return newDev;
  }

  public async startTvScreen(): Promise<CastServerInfo | null> {
    try {
      const info = await invoke<CastServerInfo>("iniciar_servidor_cast", {
        targetIp: null,
      });
      const tvDevice: CastDevice =
        this.session.device || {
          id: "capi_tv_screen",
          name: "Pantalla Capi TV",
          type: "smart_tv",
          model: "Navegador de TV / QR",
          ip: "tv_browser",
          port: info.port,
        };

      this.session = {
        ...this.session,
        state: "connected",
        device: tvDevice,
        tvUrl: info.tv_url,
        method: this.session.method || "tv_browser",
        statusMessage: "Abre este enlace o escanea el QR en tu TV",
      };
      this.notify();
      return info;
    } catch (err) {
      console.warn("[CastManager] Error starting Capi TV server:", err);
      return null;
    }
  }

  public async transmitTrack(track?: CastTrackPayload): Promise<TransmitResult | null> {
    if (this.session.state !== "connected" || !this.session.device) return null;
    const dev = this.session.device;
    if (!dev.ip || dev.ip === "tv_browser") return null;

    try {
      const res = await invoke<TransmitResult>("transmitir_a_dispositivo", {
        ip: dev.ip,
        port: dev.port || 8009,
        deviceType: dev.type,
        streamUrl: track?.url || "",
        title: track?.title || "Capi Audio Stream",
        artist: track?.artist || "Capi Music",
        album: track?.album || null,
        thumbnail: track?.thumbnail || null,
        controlUrl: dev.control_url || null,
        renderingControlUrl: dev.rendering_control_url || null,
        trackId: track?.id || null,
        position: track?.position ?? 0,
      });
      this.session = {
        ...this.session,
        tvUrl: res.tv_url || this.session.tvUrl,
        method: res.method || this.session.method,
        statusMessage: res.message || this.session.statusMessage,
      };
      this.notify();
      return res;
    } catch (err) {
      console.warn("[CastManager] Error transmitting track to TV:", err);
      return null;
    }
  }

  public async connect(
    device: CastDevice,
    _audioElement?: HTMLAudioElement | null,
    currentTrack?: CastTrackPayload
  ): Promise<TransmitResult | null> {
    this.session = {
      ...this.session,
      state: "connecting",
      device,
      statusMessage: `Conectando con ${device.name}...`,
    };
    this.notify();

    let result: TransmitResult | null = null;
    if (device.ip) {
      try {
        result = await invoke<TransmitResult>("transmitir_a_dispositivo", {
          ip: device.ip,
          port: device.port || 8009,
          deviceType: device.type,
          streamUrl: currentTrack?.url || "",
          title: currentTrack?.title || "Capi Audio Stream",
          artist: currentTrack?.artist || "Capi Music",
          album: currentTrack?.album || null,
          thumbnail: currentTrack?.thumbnail || null,
          controlUrl: device.control_url || null,
          renderingControlUrl: device.rendering_control_url || null,
          trackId: currentTrack?.id || null,
          position: currentTrack?.position ?? 0,
        });
      } catch (err) {
        console.warn("[CastManager] Transmit command notice:", err);
      }
    }

    this.session = {
      ...this.session,
      state: "connected",
      device,
      tvUrl: result?.tv_url || this.session.tvUrl,
      method: result?.method || "tv_browser",
      statusMessage: result?.message || `Listo para transmitir en ${device.name}`,
    };
    this.notify();
    return result;
  }

  public async control(
    action: "play" | "pause" | "seek" | "volume" | "stop",
    value?: number
  ): Promise<void> {
    if (this.session.state !== "connected") return;
    try {
      await invoke("controlar_cast", {
        action,
        value: value ?? null,
      });
    } catch (err) {
      console.warn("[CastManager] Error controlling cast playback:", err);
    }
  }

  public disconnect(): void {
    if (this.volumeTimer !== null) {
      window.clearTimeout(this.volumeTimer);
      this.volumeTimer = null;
    }
    invoke("detener_servidor_cast").catch(() => {});
    this.session = {
      ...this.session,
      state: "disconnected",
      device: null,
      tvUrl: null,
      method: null,
      statusMessage: null,
    };
    this.notify();
  }

  public setVolume(vol: number): void {
    const clamped = Math.max(0, Math.min(1, vol));
    this.session = {
      ...this.session,
      volume: clamped,
    };
    this.notify();

    if (this.volumeTimer !== null) {
      window.clearTimeout(this.volumeTimer);
    }
    this.volumeTimer = window.setTimeout(() => {
      this.volumeTimer = null;
      this.control("volume", clamped);
    }, 100);
  }

  public setMuteLocal(mute: boolean): void {
    this.session = {
      ...this.session,
      muteLocal: mute,
    };
    this.notify();
  }

  public toggleMute(): void {
    const nextMuted = !this.session.muted;
    this.session = {
      ...this.session,
      muted: nextMuted,
    };
    this.notify();
    this.control("volume", nextMuted ? 0 : this.session.volume);
  }
}

export const castManager = new CastManager();
