//! Codificador de vídeo en Windows: H.264 o HEVC con Media Foundation (MFT
//! por hardware —NVENC, Quick Sync o AMF— o uno de software si Windows lo trae).

use super::*;
use crate::config::EncoderKind;
use crate::engine::flv;
use platform::mf::{self, Encoder, Output, Settings};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

mod nal;

/// Entre dos intentos de recrear la sesión.
const REBUILD_COOLDOWN: Duration = Duration::from_secs(2);

/// Lo que usa la salida del codificador, en su hilo.
struct OutputCtx {
    sink: PacketSink,
    track: u8,
    hevc: bool,
    last_config: Mutex<Vec<u8>>,
    encoded: AtomicU64,
    failed: AtomicU64,
    /// Sesión vigente: lo que entregue una sesión ya sustituida se descarta.
    generation: AtomicU64,
    /// La sesión vigente informó de que dejó de funcionar.
    lost: AtomicBool,
}

/// Lo que comparte el codificador con el hilo que recrea su sesión.
struct Shared {
    session: Mutex<Option<Encoder>>,
    keyframes: Arc<KeyframeClock>,
    /// Envíos seguidos rechazados.
    rejected: AtomicU32,
    rebuilding: AtomicBool,
    last_rebuild: Mutex<Option<Instant>>,
    /// 0 sin sesión, 1 software, 2 hardware.
    hardware: AtomicU8,
}

pub struct VideoEncoder {
    shared: Arc<Shared>,
    ctx: Arc<OutputCtx>,
    cfg: VideoEncoderConfig,
    bitrate_kbps: AtomicU32,
}

fn settings(cfg: &VideoEncoderConfig, kbps: u32) -> Settings {
    let fps = cfg.fps.clamp(1, 1000);
    Settings {
        codec: if cfg.kind.is_hevc() { mf::Codec::Hevc } else { mf::Codec::H264 },
        width: cfg.width,
        height: cfg.height,
        fps,
        bitrate_kbps: kbps,
        constant_bitrate: cfg.rate_control == RateControl::Cbr,
        quality: cfg.quality,
        profile: match cfg.profile {
            H264Profile::Baseline => mf::Profile::Baseline,
            H264Profile::Main => mf::Profile::Main,
            H264Profile::High => mf::Profile::High,
        },
        // Los keyframes los pide `keyframe_at` en ticks del lienzo; el MFT sólo
        // pone uno si pasa un segundo más sin ninguno.
        max_keyframe_interval: fps * (cfg.keyframe_sec.clamp(1, 10) + 1),
        low_latency: cfg.real_time,
        prefer_hardware: cfg.kind != EncoderKind::H264Software,
    }
}

/// Abre una sesión cuya salida lleva el número `generation`.
fn open_session(cfg: &VideoEncoderConfig, kbps: u32, ctx: &Arc<OutputCtx>, generation: u64) -> Result<Encoder> {
    let output_ctx = ctx.clone();
    let sink = Box::new(move |out| on_output(&output_ctx, generation, out));
    let session = Encoder::new(settings(cfg, kbps), sink).map_err(|e| {
        anyhow::anyhow!(
            "{}",
            trf!(
                "No se pudo crear el codificador {} (Media Foundation: {e})",
                "Could not create the {} encoder (Media Foundation: {e})",
                cfg.kind.label()
            )
        )
    })?;
    if cfg.kind != EncoderKind::H264Software && !session.is_hardware() {
        log::warn!("Media Foundation: no hay codificador por hardware para {}; se usa {}", cfg.kind.label(), session.name());
    } else {
        log::info!("Media Foundation: {} {}×{}", session.name(), cfg.width, cfg.height);
    }
    Ok(session)
}

/// Hace vigente `session`: desde aquí se descarta lo que entregue la anterior.
fn install(shared: &Shared, ctx: &OutputCtx, session: Encoder, generation: u64) -> Option<Encoder> {
    let mut current = shared.session.lock();
    shared.hardware.store(if session.is_hardware() { 2 } else { 1 }, Ordering::Relaxed);
    ctx.generation.store(generation, Ordering::Release);
    ctx.lost.store(false, Ordering::Release);
    shared.rejected.store(0, Ordering::Relaxed);
    // La sesión nueva empieza en keyframe (y, en un grupo, todas las calidades con ella).
    shared.keyframes.request(KeyframeNeed::Now);
    current.replace(session)
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, (cfg.width, cfg.height), sink)
    }

    pub fn new_track(cfg: &VideoEncoderConfig, track: u8, input_size: (u32, u32), sink: PacketSink) -> Result<Self> {
        Self::new_in_group(cfg, track, input_size, sink, KeyframeClock::new())
    }

    /// `input_size` es el del lienzo: si es otro, cada frame se escala al de `cfg`.
    pub fn new_in_group(
        cfg: &VideoEncoderConfig,
        track: u8,
        _input_size: (u32, u32),
        sink: PacketSink,
        keyframes: Arc<KeyframeClock>,
    ) -> Result<Self> {
        let kbps = cfg.bitrate_kbps.clamp(100, 500_000);
        let ctx = Arc::new(OutputCtx {
            sink,
            track,
            hevc: cfg.kind.is_hevc(),
            last_config: Mutex::new(Vec::new()),
            encoded: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            lost: AtomicBool::new(false),
        });
        let session = open_session(cfg, kbps, &ctx, 1)?;
        let shared = Arc::new(Shared {
            session: Mutex::new(None),
            keyframes,
            rejected: AtomicU32::new(0),
            rebuilding: AtomicBool::new(false),
            last_rebuild: Mutex::new(None),
            hardware: AtomicU8::new(0),
        });
        install(&shared, &ctx, session, 1);
        Ok(Self { shared, ctx, cfg: cfg.clone(), bitrate_kbps: AtomicU32::new(kbps) })
    }

    pub fn hardware(&self) -> Option<bool> {
        match self.shared.hardware.load(Ordering::Relaxed) {
            0 => None,
            code => Some(code == 2),
        }
    }

    /// Bitrate de vídeo actual (kbps).
    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Relaxed)
    }

    /// Cambia el bitrate sin reiniciar la sesión (bitrate dinámico).
    pub fn set_bitrate(&self, kbps: u32) -> bool {
        let kbps = kbps.clamp(100, 500_000);
        let ok = self.shared.session.lock().as_ref().is_some_and(|s| s.set_bitrate(kbps));
        if ok {
            self.bitrate_kbps.store(kbps, Ordering::Relaxed);
        }
        ok
    }

    /// Pide un keyframe (a todo su grupo, si comparte reloj).
    pub fn request(&self, need: KeyframeNeed) {
        self.shared.keyframes.request(need);
    }

    fn keyframe_at(&self, tick: FrameTick) -> bool {
        self.shared.keyframes.decide(tick, self.cfg.keyframe_sec)
    }

    /// Codifica un frame con su tiempo de medios como reloj del GOP (sin lienzo).
    #[cfg(test)]
    pub fn encode(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64) -> bool {
        let fps = self.cfg.fps.max(1);
        let tick = FrameTick { index: pts_ms * u64::from(fps) / 1000, fps, align: 1 };
        self.encode_at(frame, pts_ms, duration_ms, tick)
    }

    pub fn encode_at(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64, tick: FrameTick) -> bool {
        let shared = &self.shared;
        let keyframe = self.keyframe_at(tick);
        let (accepted, alive) = match &*shared.session.lock() {
            Some(session) => (session.encode(frame.clone(), pts_ms, duration_ms, keyframe), session.is_alive()),
            None => (false, false),
        };
        let rejected = if accepted {
            shared.rejected.store(0, Ordering::Relaxed);
            0
        } else {
            if keyframe {
                shared.keyframes.request(KeyframeNeed::Now);
            }
            self.ctx.failed.fetch_add(1, Ordering::Relaxed);
            shared.rejected.fetch_add(1, Ordering::Relaxed) + 1
        };
        if let Some(reason) = self.lost(alive, rejected) {
            self.recover(reason);
        }
        accepted
    }

    /// Si la sesión ya no codifica, por qué.
    fn lost(&self, alive: bool, rejected: u32) -> Option<String> {
        if !alive || self.ctx.lost.load(Ordering::Acquire) {
            return Some("la sesión dejó de funcionar".into());
        }
        // Un segundo de frames (mínimo 10) rechazados seguidos: el codificador
        // no avanza (su cola sigue llena).
        let limit = self.cfg.fps.max(10);
        (rejected >= limit).then(|| format!("{rejected} envíos rechazados"))
    }

    /// Sustituye la sesión por otra igual, creada en otro hilo: crearla no
    /// debe parar el hilo de composición. Quien usa este codificador no nota el cambio.
    fn recover(&self, reason: String) {
        let shared = &self.shared;
        {
            let mut last = shared.last_rebuild.lock();
            let now = Instant::now();
            if last.is_some_and(|t| now.saturating_duration_since(t) < REBUILD_COOLDOWN) {
                return;
            }
            if shared.rebuilding.swap(true, Ordering::AcqRel) {
                return;
            }
            *last = Some(now);
        }
        let (w, h) = (self.cfg.width, self.cfg.height);
        log::warn!("Codificador {} {w}×{h} sin respuesta ({reason}): se recrea la sesión", self.cfg.kind.label());
        let (shared, ctx, cfg) = (self.shared.clone(), self.ctx.clone(), self.cfg.clone());
        let kbps = self.bitrate_kbps();
        let rebuild = move || {
            let generation = ctx.generation.load(Ordering::Acquire) + 1;
            match open_session(&cfg, kbps, &ctx, generation) {
                Ok(session) => {
                    let old = install(&shared, &ctx, session, generation);
                    log::info!("Codificador {w}×{h} recreado");
                    *shared.last_rebuild.lock() = Some(Instant::now());
                    shared.rebuilding.store(false, Ordering::Release);
                    // Fuera del cerrojo: cerrar la anterior espera a su hilo.
                    drop(old);
                }
                Err(e) => {
                    log::error!("No se pudo recrear el codificador {w}×{h}: {e:#}");
                    *shared.last_rebuild.lock() = Some(Instant::now());
                    shared.rebuilding.store(false, Ordering::Release);
                }
            }
        };
        if let Err(e) = std::thread::Builder::new().name("escenaria-mf-rebuild".into()).spawn(rebuild) {
            log::error!("No se pudo lanzar la recreación del codificador: {e}");
            self.shared.rebuilding.store(false, Ordering::Release);
        }
    }

    pub fn frames_encoded(&self) -> u64 {
        self.ctx.encoded.load(Ordering::Relaxed)
    }

    pub fn frames_failed(&self) -> u64 {
        self.ctx.failed.load(Ordering::Relaxed)
    }
}

/// Cada salida de la sesión `generation`, en el hilo del codificador.
fn on_output(ctx: &OutputCtx, generation: u64, out: Output) {
    if ctx.generation.load(Ordering::Acquire) != generation {
        return;
    }
    let frame = match out {
        Output::Frame(frame) => frame,
        Output::Dropped => {
            ctx.failed.fetch_add(1, Ordering::Relaxed);
            return;
        }
        Output::Failed(e) => {
            log::warn!("Codificador de vídeo perdido: {e}");
            ctx.lost.store(true, Ordering::Release);
            return;
        }
    };
    let ts_ms = frame.pts_ms.clamp(0, i64::from(u32::MAX)) as u32;
    let unit = nal::AccessUnit::parse(&frame.data, ctx.hevc);
    if frame.keyframe {
        send_config(ctx, &unit, frame.sequence_header.as_deref(), ts_ms);
    }
    if unit.nalus.is_empty() {
        return;
    }
    // Sin frames B: el orden de decodificación es el de presentación (CTS 0).
    let len = unit.len_prefixed();
    let packet = flv::video_frame_track(len, frame.keyframe, ts_ms, 0, ctx.hevc, ctx.track, |body| {
        unit.write_len_prefixed(body);
        true
    });
    if let Some(packet) = packet {
        ctx.encoded.fetch_add(1, Ordering::Relaxed);
        (ctx.sink)(packet);
    }
}

/// Envía la cabecera de secuencia si cambió. Conjuntos de parámetros del
/// propio keyframe o, si el MFT no los repite, los de su tipo de salida.
fn send_config(ctx: &OutputCtx, unit: &nal::AccessUnit<'_>, header: Option<&[u8]>, ts_ms: u32) {
    let from_header = header.map(|h| nal::AccessUnit::parse(h, ctx.hevc)).unwrap_or_default();
    let Some(config) = unit.decoder_config(&from_header, ctx.hevc) else {
        return;
    };
    let mut last = ctx.last_config.lock();
    if *last != config {
        let mut packet = flv::video_sequence_header_track(&config, ctx.hevc, ctx.track);
        packet.ts_ms = ts_ms;
        (ctx.sink)(packet);
        *last = config;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::sys::{BufferPool, ColorMatrix};
    use platform::cv::format::NV12_VIDEO_RANGE;

    fn config(width: u32, height: u32, fps: u32, keyframe_sec: u32) -> VideoEncoderConfig {
        VideoEncoderConfig {
            width,
            height,
            fps,
            bitrate_kbps: 800,
            keyframe_sec,
            kind: EncoderKind::H264Hardware,
            profile: H264Profile::High,
            rate_control: RateControl::Cbr,
            real_time: true,
            quality: None,
        }
    }

    #[test]
    fn first_packets_are_the_sequence_header_and_a_keyframe() {
        let (tx, rx) = std::sync::mpsc::channel();
        let encoder = VideoEncoder::new(&config(640, 360, 60, 2), Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
        let pool = BufferPool::new(640, 360, NV12_VIDEO_RANGE, ColorMatrix::Bt709).unwrap();
        assert!(encoder.encode(&pool.next().unwrap(), 123, 17));
        drop(encoder); // vacía el codificador
        let packets: Vec<_> = rx.into_iter().collect();
        assert_eq!(packets.len(), 2, "{:?}", packets.iter().map(|p| (p.header, p.keyframe)).collect::<Vec<_>>());
        assert!(packets[0].header);
        assert!(packets[1].keyframe && !packets[1].header);
        assert_eq!(packets[1].ts_ms, 123);
    }

    #[test]
    fn emits_periodic_keyframes_in_media_time_from_a_scaled_canvas() {
        let pool = BufferPool::new(640, 360, NV12_VIDEO_RANGE, ColorMatrix::Bt709).unwrap();
        let frame = pool.next().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let encoder = VideoEncoder::new_track(&config(320, 180, 4, 1), 1, (640, 360), Box::new(move |pkt| {
            tx.send(pkt).unwrap()
        }))
        .unwrap();
        for pts in [0, 250, 500, 750, 1000] {
            assert!(encoder.encode(&frame, pts, 250));
        }
        drop(encoder);
        let packets: Vec<_> = rx.into_iter().collect();
        assert!(packets.iter().all(|p| p.track == 1));
        let keyframes: Vec<_> = packets.iter().filter(|p| !p.header && p.keyframe).map(|p| p.ts_ms).collect();
        assert!(keyframes.starts_with(&[0]) && keyframes.contains(&1000), "{keyframes:?}");
    }

    #[test]
    fn hevc_starts_with_an_hvcc_header_when_available() {
        let cfg = VideoEncoderConfig { kind: EncoderKind::HevcHardware, ..config(640, 360, 30, 2) };
        let (tx, rx) = std::sync::mpsc::channel();
        let encoder = match VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())) {
            Ok(encoder) => encoder,
            // Sin MFT HEVC (ni por hardware ni las extensiones de Windows).
            Err(e) if e.to_string().contains("no hay ningún codificador") => return eprintln!("sin HEVC: {e}"),
            Err(e) => panic!("{e:#}"),
        };
        let pool = BufferPool::new(640, 360, NV12_VIDEO_RANGE, ColorMatrix::Bt709).unwrap();
        assert!(encoder.encode(&pool.next().unwrap(), 40, 33));
        drop(encoder);
        let packets: Vec<_> = rx.into_iter().collect();
        assert_eq!(packets.len(), 2);
        // Cabecera extendida de Enhanced RTMP con «hvc1» y un hvcC versión 1.
        assert!(packets[0].header && &packets[0].data[1..5] == b"hvc1" && packets[0].data[5] == 1);
        assert!(packets[1].keyframe && &packets[1].data[1..5] == b"hvc1");
        assert_eq!(packets[1].ts_ms, 40);
    }
}
