//! Mezclador de audio (48 kHz estéreo float) y codificador AAC-LC (Media Foundation).

use super::flv::{self, MediaPacket};
use super::monitor::MonitorTap;
use super::noise::{NoiseGate, NoiseSuppressor};
use super::voice::{ClipDetector, LIMITER_LOOKAHEAD, Limiter, VoiceChain};
use anyhow::{Result, bail};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::{Arc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const SAMPLE_RATE: u32 = 48_000;
pub const BLOCK_FRAMES: usize = 1024;
const CHANNELS: usize = 2;
/// Latencia máxima acumulada por entrada antes de descartar (≈170 ms).
const MAX_BUFFERED: usize = BLOCK_FRAMES * 8;
const PRIME_LEVEL: usize = BLOCK_FRAMES * 2;
/// Desfase máximo absorbido como flujo continuo (25 ms = 1200 muestras):
/// evita insertar ceros o recortar muestras por el jitter de los relojes de captura.
const JITTER_TOLERANCE: usize = SAMPLE_RATE as usize / 40;
/// Desfase sostenido (≈4 ms) a partir del cual se corrige la deriva del reloj
/// del dispositivo con una muestra de más o de menos por paquete: muy por
/// encima del jitter de entrega y muy por debajo de `JITTER_TOLERANCE`. Sin
/// esto, un micro USB a 50 ppm acumula 25 ms en unos minutos y se corrige de
/// golpe (un corte con fundido audible) decenas de veces en un directo largo.
const DRIFT_SLIP: usize = SAMPLE_RATE as usize / 250;

fn load_f32(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}

fn store_f32(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed);
}

/// Una entrada del mezclador (micrófono, audio del sistema…).
pub struct AudioInput {
    buf: Mutex<InputBuffer>,
    primed: AtomicBool,
    volume: AtomicU32,
    muted: AtomicBool,
    peak: [AtomicU32; 2],
    /// Marca de tiempo (ns) del último push; para saber si la entrada está viva.
    last_push_ns: AtomicU64,
    /// Micrófono: si sólo llega señal por un canal, se oye por los dos.
    fix_one_sided: bool,
    /// Paso alto y compresor (ver `voice`), antes del volumen.
    voice_processing: AtomicBool,
    /// Supresión de ruido y puerta (ver `noise`), antes de la cadena de voz.
    noise_suppression: AtomicBool,
    noise_gate: AtomicBool,
    /// Umbral de la puerta en dBFS (bits de un f32).
    gate_threshold_db: AtomicU32,
    /// Micrófono: vigila si la señal ya llega recortada del dispositivo.
    detect_clips: bool,
    /// Micrófono: copia de lo que se mezcla para la escucha (ver `monitor`).
    monitor: Option<Arc<MonitorTap>>,
    /// Marca de tiempo (ns) del último recorte en la entrada.
    last_clip_ns: AtomicU64,
    /// Último aviso en el registro y recortes contados desde entonces.
    clip_log: Mutex<(u64, u32)>,
}

/// Tiempo que el mezclador muestra el aviso de saturación tras un recorte.
const CLIP_HOLD_NS: u64 = 3_000_000_000;
/// Como mucho un aviso de saturación por minuto en el registro.
const CLIP_LOG_INTERVAL_NS: u64 = 60_000_000_000;

#[derive(Default)]
struct InputBuffer {
    samples: VecDeque<[f32; CHANNELS]>,
    /// Ancla temporal cuando la fuente tiene reloj de presentación: instante de
    /// referencia y muestras ya consumidas desde él (sin acumular redondeos a ns).
    anchor: Option<(Instant, u64)>,
    /// Lo siguiente que llegue debe entrar con fundido (el último paquete se
    /// descartó entero tras un fundido de salida).
    fade_next: bool,
    one_sided: OneSided,
    voice: VoiceChain,
    /// Si el último bloque pasó por `voice` (al reactivarlo se parte de cero).
    voice_active: bool,
    /// Se crea al activar la supresión (su estado ocupa bastante) y se suelta al quitarla.
    suppressor: Option<NoiseSuppressor>,
    gate: NoiseGate,
    gate_active: bool,
    clips: ClipDetector,
}

/// Detecta un micro que sólo entrega por un canal (una interfaz de dos entradas
/// con el micro en la 1): sin esto, la voz saldría sólo por la izquierda.
#[derive(Default)]
struct OneSided {
    /// Canal que se copia al otro.
    active: Option<usize>,
    /// Muestras seguidas con señal en un solo canal / en los dos.
    one: usize,
    both: usize,
}

/// Con señal: por encima de -50 dBFS (RMS del paquete).
const ONE_SIDED_SIGNAL: f32 = 0.003;
/// El otro canal, 40 dB (o más) por debajo: mudo.
const ONE_SIDED_RATIO: f32 = 0.01;
/// Un segundo seguido antes de cambiar de modo.
const ONE_SIDED_HOLD: usize = SAMPLE_RATE as usize;

impl OneSided {
    /// Analiza las muestras recién añadidas y, si toca, copia el canal con voz al otro.
    fn process(&mut self, samples: &mut VecDeque<[f32; CHANNELS]>, from: usize) {
        let n = samples.len().saturating_sub(from);
        if n == 0 {
            return;
        }
        let mut energy = [0f32; 2];
        for s in samples.range(from..) {
            energy[0] += s[0] * s[0];
            energy[1] += s[1] * s[1];
        }
        let rms = energy.map(|e| (e / n as f32).sqrt());
        let loud = if rms[0] >= rms[1] { 0 } else { 1 };
        if rms[loud] > ONE_SIDED_SIGNAL {
            if rms[1 - loud] < rms[loud] * ONE_SIDED_RATIO {
                self.one += n;
                self.both = 0;
                if self.active.is_none() && self.one >= ONE_SIDED_HOLD {
                    self.active = Some(loud);
                    log::info!("Micrófono: sólo llega señal por el canal {}; se oye por los dos", if loud == 0 { "izquierdo" } else { "derecho" });
                }
            } else if rms[1 - loud] >= rms[loud] * 0.1 {
                self.both += n;
                self.one = 0;
                if self.active.is_some() && self.both >= ONE_SIDED_HOLD {
                    self.active = None;
                    log::info!("Micrófono: llega señal por los dos canales; vuelve a estéreo");
                }
            }
        }
        if let Some(ch) = self.active {
            for s in samples.range_mut(from..) {
                s[1 - ch] = s[ch];
            }
        }
    }
}

impl InputBuffer {
    fn start(&self) -> Option<Instant> {
        self.anchor.map(|(origin, pos)| origin + sample_duration_u64(pos))
    }

    fn end(&self) -> Option<Instant> {
        self.anchor.map(|(origin, pos)| origin + sample_duration_u64(pos + self.samples.len() as u64))
    }

    fn advance(&mut self, samples: usize) {
        if let Some((_, pos)) = &mut self.anchor {
            *pos += samples as u64;
        }
    }
}

fn sample_duration_u64(samples: u64) -> Duration {
    Duration::from_nanos((u128::from(samples) * 1_000_000_000 / u128::from(SAMPLE_RATE)) as u64)
}

#[cfg(test)]
fn sample_duration(samples: usize) -> Duration {
    sample_duration_u64(samples as u64)
}

fn sample_distance(later: Instant, earlier: Instant) -> usize {
    ((later.saturating_duration_since(earlier).as_nanos() * u128::from(SAMPLE_RATE) + 500_000_000)
        / 1_000_000_000) as usize
}

impl Default for AudioInput {
    fn default() -> Self {
        Self {
            buf: Mutex::default(),
            primed: AtomicBool::new(false),
            volume: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
            peak: [AtomicU32::new(0), AtomicU32::new(0)],
            last_push_ns: AtomicU64::new(0),
            fix_one_sided: false,
            voice_processing: AtomicBool::new(false),
            noise_suppression: AtomicBool::new(false),
            noise_gate: AtomicBool::new(false),
            gate_threshold_db: AtomicU32::new(super::noise::GATE_DEFAULT_DB.to_bits()),
            detect_clips: false,
            monitor: None,
            last_clip_ns: AtomicU64::new(0),
            clip_log: Mutex::new((0, 0)),
        }
    }
}

#[inline(always)]
fn sanitize_stereo([l, r]: [f32; 2]) -> [f32; 2] {
    [if l.is_finite() { l } else { 0.0 }, if r.is_finite() { r } else { 0.0 }]
}

impl AudioInput {
    /// Entrada del micrófono (ver `OneSided`).
    pub fn microphone() -> Self {
        Self { fix_one_sided: true, detect_clips: true, monitor: Some(Arc::default()), ..Self::default() }
    }

    /// Cola de la escucha; sólo la tiene el micrófono.
    pub fn monitor_tap(&self) -> Option<&Arc<MonitorTap>> {
        self.monitor.as_ref()
    }

    /// Paso alto y compresor de voz (ver `voice`).
    pub fn set_voice_processing(&self, on: bool) {
        self.voice_processing.store(on, Ordering::Relaxed);
    }

    /// La señal llegó recortada del dispositivo hace poco: hay que bajar la
    /// ganancia de entrada (en el micro, la interfaz o Ajustes del Sistema).
    pub fn clipping(&self) -> bool {
        let last = self.last_clip_ns.load(Ordering::Relaxed);
        last != 0 && super::sys::now_ns().saturating_sub(last) < CLIP_HOLD_NS
    }

    fn report_clips(&self, clips: u32) {
        let now = super::sys::now_ns();
        self.last_clip_ns.store(now, Ordering::Relaxed);
        let mut log = self.clip_log.lock();
        log.1 = log.1.saturating_add(clips);
        if log.0 == 0 || now.saturating_sub(log.0) >= CLIP_LOG_INTERVAL_NS {
            log::warn!(
                "Micrófono: la señal llega saturada del dispositivo ({} recortes); baja la ganancia de entrada",
                log.1
            );
            *log = (now, 0);
        }
    }

    /// Supresión de ruido con RNNoise (ver `noise`).
    pub fn set_noise_suppression(&self, on: bool) {
        self.noise_suppression.store(on, Ordering::Relaxed);
    }

    /// Puerta de ruido y su umbral de apertura en dBFS (ver `noise`).
    pub fn set_noise_gate(&self, on: bool, threshold_db: f32) {
        store_f32(&self.gate_threshold_db, threshold_db);
        self.noise_gate.store(on, Ordering::Relaxed);
    }

    /// Pone los filtros al día con los interruptores: lo que se activa parte de
    /// cero y el supresor se suelta al quitarlo. Devuelve si hay que procesar.
    fn sync_filters(&self, buf: &mut InputBuffer) -> bool {
        let voice = self.voice_processing.load(Ordering::Relaxed);
        if voice != buf.voice_active {
            buf.voice.reset();
            buf.voice_active = voice;
        }
        let suppress = self.noise_suppression.load(Ordering::Relaxed);
        if suppress != buf.suppressor.is_some() {
            buf.suppressor = suppress.then(NoiseSuppressor::default);
        }
        let gate = self.noise_gate.load(Ordering::Relaxed);
        if gate != buf.gate_active {
            buf.gate = NoiseGate::default();
            buf.gate_active = gate;
        }
        buf.gate.set_threshold(load_f32(&self.gate_threshold_db));
        voice || suppress || gate || self.detect_clips
    }

    /// Antes del volumen: cuenta los recortes de la entrada y aplica, en este
    /// orden, supresión de ruido, puerta y cadena de voz a las `n` muestras que
    /// se van a mezclar.
    fn process_voice(&self, buf: &mut InputBuffer, n: usize) {
        if !self.sync_filters(buf) {
            return;
        }
        let InputBuffer { samples, voice: chain, voice_active, suppressor, gate, gate_active, clips: detector, .. } =
            buf;
        let (front, back) = samples.as_mut_slices();
        let in_front = n.min(front.len());
        let mut clips = 0;
        for part in [&mut front[..in_front], &mut back[..n - in_front]] {
            if self.detect_clips {
                clips += detector.scan(part);
            }
            if let Some(suppressor) = suppressor {
                suppressor.process(part);
            }
            if *gate_active {
                gate.process(part);
            }
            if *voice_active {
                chain.process(part);
            }
        }
        if clips > 0 {
            self.report_clips(clips);
        }
    }

    pub fn set_volume(&self, v: f32) {
        let v = if v.is_finite() { v.clamp(0.0, 2.0) } else { 1.0 };
        store_f32(&self.volume, v);
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::Relaxed);
    }

    /// Pico por canal (0..1+) desde la última lectura.
    pub fn take_peak(&self) -> (f32, f32) {
        (
            f32::from_bits(self.peak[0].swap(0, Ordering::Relaxed)),
            f32::from_bits(self.peak[1].swap(0, Ordering::Relaxed)),
        )
    }

    pub fn is_live(&self) -> bool {
        let last = self.last_push_ns.load(Ordering::Relaxed);
        last != 0 && super::sys::now_ns().saturating_sub(last) < 500_000_000
    }

    pub fn clear(&self) {
        let mut buf = self.buf.lock();
        buf.samples.clear();
        buf.anchor = None;
        buf.fade_next = false;
        buf.one_sided = OneSided::default();
        buf.voice.reset();
        if buf.suppressor.is_some() {
            buf.suppressor = Some(NoiseSuppressor::default());
        }
        buf.gate = NoiseGate::default();
        buf.clips.reset();
        self.primed.store(false, Ordering::Relaxed);
    }

    // Si se supera la latencia máxima, sólo se conserva la mitad más reciente.
    // Descarta antes de copiar para que ni un bloque grande haga crecer el anillo.
    fn append(&self, frames: usize, at: Option<Instant>, write: impl FnOnce(&mut VecDeque<[f32; CHANNELS]>, std::ops::Range<usize>)) {
        let mut buf = self.buf.lock();
        let mut first = 0;
        let mut fade_in = std::mem::take(&mut buf.fade_next);
        // Corrección de deriva: +1 inserta una muestra, -1 la quita.
        let mut slip = 0i8;
        if let Some(at) = at {
            if let Some(end) = buf.end() {
                let gap = sample_distance(at, end);
                let overlap = sample_distance(end, at);
                if gap >= MAX_BUFFERED {
                    buf.samples.clear();
                    buf.anchor = Some((at, 0));
                    fade_in = true;
                } else if gap > JITTER_TOLERANCE {
                    fade_tail(&mut buf.samples);
                    let capacity = MAX_BUFFERED.saturating_sub(gap + frames);
                    let discard = buf.samples.len().saturating_sub(capacity);
                    buf.samples.drain(..discard);
                    buf.advance(discard);
                    buf.samples.extend(std::iter::repeat_n([0.; CHANNELS], gap));
                    fade_in = true;
                } else if overlap > JITTER_TOLERANCE {
                    first = overlap.min(frames);
                    if first > 0 {
                        fade_tail(&mut buf.samples);
                        fade_in = true;
                    }
                } else if gap > DRIFT_SLIP {
                    slip = 1;
                } else if overlap > DRIFT_SLIP && frames > 1 {
                    first = 1;
                    slip = -1;
                }
                // Con |at - end| <= JITTER_TOLERANCE el paquete sigue al anterior
                // sin insertar ceros ni recortar muestras (evita chasquidos cada 512 muestras).
            } else {
                buf.anchor = Some((at, 0));
            }
        }
        let buffered = buf.samples.len();
        let total = buffered + frames - first;
        if total > MAX_BUFFERED {
            let discard = total - MAX_BUFFERED / 2;
            buf.samples.drain(..discard.min(buffered));
            first += discard.saturating_sub(buffered);
            buf.advance(discard);
        }
        let added_at = buf.samples.len();
        buf.samples.reserve(frames - first + 1);
        write(&mut buf.samples, first..frames);
        // Un driver defectuoso o un archivo dañado nunca debe envenenar la mezcla,
        // los vúmetros ni el detector `OneSided` con NaN/Inf.
        for s in buf.samples.range_mut(added_at..) {
            *s = sanitize_stereo(*s);
        }
        if self.fix_one_sided {
            let buf = &mut *buf;
            buf.one_sided.process(&mut buf.samples, added_at);
        }
        if slip > 0 && buf.samples.len() > added_at {
            // Una muestra interpolada entre la anterior y la primera nueva.
            let next = buf.samples[added_at];
            let prev = if added_at > 0 { buf.samples[added_at - 1] } else { next };
            buf.samples.insert(added_at, [(prev[0] + next[0]) * 0.5, (prev[1] + next[1]) * 0.5]);
        }
        if fade_in {
            if buf.samples.len() > added_at {
                fade_head(&mut buf.samples, added_at);
            } else {
                buf.fade_next = true;
            }
        }
        self.last_push_ns.store(super::sys::now_ns(), Ordering::Relaxed);
    }

    fn push_with(&self, frames: usize, at: Option<Instant>, sample: impl Fn(usize) -> [f32; 2]) {
        self.append(frames, at, |buf, range| buf.extend(range.map(sample)));
    }

    /// Muestras intercaladas con `channels` canales.
    pub fn push_interleaved(&self, samples: &[f32], channels: usize, at: Option<Instant>) {
        match channels {
            0 => {}
            1 => self.push_with(samples.len(), at, |i| [samples[i]; 2]),
            2 => {
                let (stereo, _) = samples.as_chunks::<CHANNELS>();
                self.append(stereo.len(), at, |buf, range| buf.extend(&stereo[range]));
            }
            n => self.push_with(samples.len() / n, at, |i| [samples[i * n], samples[i * n + 1]]),
        }
    }

    #[cfg(test)]
    fn push_planar(&self, left: &[f32], right: &[f32], at: Instant) {
        let frames = left.len().min(right.len());
        self.push_with(frames, Some(at), |i| [left[i], right[i]]);
    }

    /// Suma un bloque al `mix`. Devuelve true si la entrada aportó muestras a la mezcla.
    fn mix_into(&self, mix: &mut [f32], block_time: Instant) -> bool {
        let (mix, remainder) = mix.as_chunks_mut::<CHANNELS>();
        debug_assert!(remainder.is_empty());
        let mut buf = self.buf.lock();
        let offset = if let Some(start) = buf.start() {
            let late = sample_distance(block_time, start).min(buf.samples.len());
            buf.samples.drain(..late);
            buf.advance(late);
            let start = buf.start().unwrap();
            let offset = sample_distance(start, block_time).min(mix.len());
            let count = (mix.len() - offset).min(buf.samples.len());
            buf.advance(count);
            if count == 0 {
                return false;
            }
            offset
        } else {
            if !self.primed.load(Ordering::Relaxed) {
                if buf.samples.len() < PRIME_LEVEL {
                    return false;
                }
                self.primed.store(true, Ordering::Relaxed);
            }
            if buf.samples.len() < mix.len() {
                self.primed.store(false, Ordering::Relaxed);
                if buf.samples.is_empty() {
                    return false;
                }
            }
            0
        };
        let mix = &mut mix[offset..];
        let gain = if self.muted.load(Ordering::Relaxed) { 0.0 } else { load_f32(&self.volume) };
        let mut peak = [0f32; 2];
        let n = mix.len().min(buf.samples.len());
        if gain == 0.0 {
            buf.samples.drain(..n);
            return false;
        }
        self.process_voice(&mut buf, n);
        if let Some(tap) = self.monitor.as_ref().filter(|tap| tap.is_active()) {
            tap.push(buf.samples.range(..n).map(|s| sanitize_stereo(*s).map(|x| (x * gain).clamp(-1.0, 1.0))));
        }
        let buf = &mut buf.samples;
        // Por tramos contiguos del búfer circular (bucles que el compilador vectoriza).
        let (front, back) = buf.as_slices();
        let front = &front[..n.min(front.len())];
        let back = &back[..n - front.len()];
        let (first, second) = mix[..n].split_at_mut(front.len());
        for (dst, src) in [(first, front), (second, back)] {
            for (out, sample) in dst.iter_mut().zip(src) {
                for ch in 0..CHANNELS {
                    let v = sample[ch] * gain;
                    out[ch] += v;
                    peak[ch] = peak[ch].max(v.abs());
                }
            }
        }
        buf.drain(..n);
        for ch in 0..2 {
            let prev = load_f32(&self.peak[ch]);
            if peak[ch] > prev {
                store_f32(&self.peak[ch], peak[ch]);
            }
        }
        true
    }
}

/// Rampa corta (≈0,67 ms a 48 kHz) para evitar chasquidos ante cortes reales o
/// correcciones de deriva en emisiones largas.
const FADE_SAMPLES: usize = 32;

fn fade_tail(samples: &mut VecDeque<[f32; CHANNELS]>) {
    let n = samples.len().min(FADE_SAMPLES);
    if n < 2 {
        return;
    }
    let start = samples.len() - n;
    for i in 0..n {
        let gain = (n - 1 - i) as f32 / (n - 1) as f32;
        for ch in 0..CHANNELS {
            samples[start + i][ch] *= gain;
        }
    }
}

fn fade_head(samples: &mut VecDeque<[f32; CHANNELS]>, from: usize) {
    let added = samples.len().saturating_sub(from);
    let n = added.min(FADE_SAMPLES);
    if n < 2 {
        return;
    }
    for i in 0..n {
        let gain = i as f32 / (n - 1) as f32;
        for ch in 0..CHANNELS {
            samples[from + i][ch] *= gain;
        }
    }
}

/// Limitador suave: deja pasar hasta 0,9 y comprime por encima, sin llegar
/// nunca a 1. Sin ramas, para que el bucle de la mezcla se vectorice.
#[inline(always)]
fn soft_clip(s: f32) -> f32 {
    // Un driver o dispositivo virtual defectuoso puede entregar NaN o infinitos:
    // nunca deben llegar al codificador AAC (también sin ramas).
    let s = if s.is_finite() { s } else { 0.0 };
    let a = s.abs();
    let over = (a - 0.9).max(0.0);
    let clipped = (0.9 + 0.1 * (over / (over + 0.1))).copysign(s);
    if a > 0.9 { clipped } else { s }
}

// ---------- AAC ----------

pub use platform::aac::AacEncoder;

/// Codificador AAC-LC a `rate` Hz para bloques de `BLOCK_FRAMES` frames estéreo a 48 kHz.
fn aac_encoder(rate: u32, bitrate_kbps: u32) -> Result<AacEncoder> {
    let bitrate = bitrate_kbps.clamp(64, 320) * 1000;
    match AacEncoder::new(SAMPLE_RATE, rate, CHANNELS as u32, BLOCK_FRAMES as u32, bitrate) {
        Ok(encoder) => Ok(encoder),
        Err(status) => {
            let api = "Media Foundation" ;
            bail!(
                "{}",
                trf!("No se pudo crear el codificador AAC ({api} {status})", "Could not create the AAC encoder ({api} {status})")
            )
        }
    }
}

// ---------- Mezclador ----------

pub type AudioSinkFn = Box<dyn Fn(MediaPacket) + Send + Sync>;

struct Encoding {
    encoder: AacEncoder,
    sink: AudioSinkFn,
    started: Instant,
    /// Frecuencia del AAC. Las posiciones de abajo van en muestras a esta frecuencia.
    rate: u32,
    /// Marca de sus paquetes (`flv::audio_track` o `flv::CLEAN_AUDIO`).
    track: u8,
    next_sample: Option<i64>,
    resync_at: Option<Instant>,
    /// Bloques PCM entregados y paquetes AAC recibidos desde que el codificador
    /// empezó de cero: lo que falta por salir.
    blocks: u64,
    packets: u64,
    sent_header: bool,
    bitrate_kbps: u32,
    /// Errores seguidos del codificador.
    failures: u32,
}

impl Encoding {
    fn new(rate: u32, track: u8, bitrate_kbps: u32, started: Instant, sink: AudioSinkFn) -> Result<Self> {
        Ok(Self {
            encoder: aac_encoder(rate, bitrate_kbps)?,
            sink, started, rate, track, next_sample: None, resync_at: None, blocks: 0, packets: 0,
            // Sólo se emite la cabecera de la mezcla a 48 kHz; cada destino la
            // adapta (`flv::header_at_rate`) y la limpia usa la misma.
            sent_header: track != 0,
            bitrate_kbps, failures: 0,
        })
    }

    /// Codifica la mezcla sin la música (ver `Mixer::add_clean`).
    fn is_clean(&self) -> bool {
        self.track == flv::CLEAN_AUDIO
    }

    /// El codificador empieza de cero (lo que retenía se pierde).
    fn restart(&mut self) {
        self.encoder.reset();
        self.next_sample = None;
        (self.blocks, self.packets) = (0, 0);
    }

    /// Muestras que separan el siguiente bloque PCM del siguiente paquete AAC:
    /// las que retiene el codificador y la anticipación del limitador. El PTS se
    /// adelanta en esa cantidad para que el audio siga en sincronía con el vídeo.
    fn pending_samples(&self) -> i64 {
        let at_rate = |samples: u64| (samples * u64::from(self.rate) / u64::from(SAMPLE_RATE)) as i64;
        i64::from(self.encoder.leading_frames())
            + at_rate(LIMITER_LOOKAHEAD as u64 + self.blocks * BLOCK_FRAMES as u64)
            - (self.packets * BLOCK_FRAMES as u64) as i64
    }

    fn encode(&mut self, mix: &[f32], block_time: Instant, discontinuity: bool) {
        if block_time < self.started {
            return;
        }
        if discontinuity {
            // El PCM retenido por AAC pertenece al tramo anterior a la pausa.
            self.restart();
        }
        if self.resync_at.is_some_and(|at| block_time >= at) {
            // Reancla el reloj manteniendo el retardo del codificador. La grabación
            // comparte estos paquetes AAC y necesita que sigan siendo contiguos.
            self.resync_at = None;
            self.next_sample = None;
        }
        if !self.sent_header {
            (self.sink)(flv::audio_sequence_header());
            self.sent_header = true;
        }
        let next = match self.next_sample {
            Some(next) => next,
            None => {
                let elapsed = block_time.saturating_duration_since(self.started);
                let sample = (elapsed.as_nanos() * u128::from(self.rate) / 1_000_000_000) as i64;
                sample - self.pending_samples()
            }
        };
        self.next_sample = Some(next);
        self.blocks += 1;
        // El codificador puede consumir varios bloques antes de devolver el primero.
        // El PTS sigue a la primera muestra del paquete, no a la llamada al codificador.
        match self.encoder.encode(mix) {
            Ok(Some(aac)) => {
                self.failures = 0;
                if next >= 0 {
                    let ts_ms = next as u64 * 1000 / u64::from(self.rate);
                    (self.sink)(flv::audio_frame_track(aac, ts_ms as u32, self.track));
                }
                self.packets += 1;
                self.next_sample = Some(next + BLOCK_FRAMES as i64);
            }
            Ok(None) => {}
            Err(e) => {
                self.failures += 1;
                if self.failures.is_power_of_two() {
                    log::warn!("Error del codificador AAC ({} seguidos): {e:#}", self.failures);
                }
                // Si reiniciarlo no basta, uno nuevo (si no, el directo sigue sin audio).
                if self.failures % 8 == 0 {
                    match aac_encoder(self.rate, self.bitrate_kbps) {
                        Ok(fresh) => {
                            self.encoder = fresh;
                            log::info!("Codificador AAC recreado");
                        }
                        Err(e) => log::error!("No se pudo recrear el codificador AAC: {e:#}"),
                    }
                }
                self.restart();
            }
        }
    }
}

/// La mezcla sin la música: su copia antes de sumarla y su propio limitador.
#[derive(Default)]
struct CleanMix {
    samples: Vec<f32>,
    limiter: Limiter,
}

/// Nivel de un programa que se capta por separado.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppLevel<'a> {
    pub exe: &'a str,
    pub volume: f32,
    pub muted: bool,
}

/// Una entrada por programa cuando no se capta todo el audio del sistema (ver
/// `system_plan`). `system_audio` las llena; aquí se mezclan.
#[derive(Default)]
pub struct AppInputs(Mutex<Vec<(String, Arc<AudioInput>)>>);

impl AppInputs {
    /// Deja exactamente las entradas de `levels`, en su orden. Las que siguen
    /// conservan su audio: cambiar un volumen no corta nada.
    pub fn set(&self, levels: &[AppLevel<'_>]) {
        let mut inputs = self.0.lock();
        if !inputs.iter().map(|(exe, _)| exe.as_str()).eq(levels.iter().map(|l| l.exe)) {
            let mut old = std::mem::take(&mut *inputs);
            *inputs = levels
                .iter()
                .map(|level| match old.iter().position(|(exe, _)| exe == level.exe) {
                    Some(ix) => old.swap_remove(ix),
                    None => (level.exe.to_string(), Arc::default()),
                })
                .collect();
        }
        for ((_, input), level) in inputs.iter().zip(levels) {
            input.set_volume(level.volume);
            input.set_muted(level.muted);
        }
    }

    pub fn get(&self, exe: &str) -> Option<Arc<AudioInput>> {
        self.0.lock().iter().find(|(name, _)| name == exe).map(|(_, input)| input.clone())
    }

    /// Pico de cada programa desde la última lectura y si llega su audio, en
    /// el orden de `set`.
    pub fn for_each_level(&self, mut f: impl FnMut(usize, (f32, f32), bool)) {
        for (ix, (_, input)) in self.0.lock().iter().enumerate() {
            f(ix, input.take_peak(), input.is_live());
        }
    }

    fn mix_into(&self, mix: &mut [f32], block_time: Instant) {
        for (_, input) in self.0.lock().iter() {
            input.mix_into(mix, block_time);
        }
    }
}

pub struct Mixer {
    pub mic: Arc<AudioInput>,
    pub system: Arc<AudioInput>,
    /// Los programas elegidos, cuando no se capta todo el sistema.
    pub apps: Arc<AppInputs>,
    /// La música separada del audio del sistema (ver `engine::music`): suena
    /// en el directo, pero no en la mezcla limpia.
    pub music: Arc<AudioInput>,
    /// Entradas que van y vienen (audio de las fuentes de vídeo). Se sueltan
    /// solas cuando su dueño desaparece.
    media: Mutex<Vec<Weak<AudioInput>>>,
    /// A 48 kHz (la primera), si algún destino lo pide a otra frecuencia y,
    /// con `add_clean`, la mezcla sin la música.
    encodings: Mutex<Vec<Encoding>>,
    /// Limitador del máster (ver `voice::Limiter`); sólo lo usa el hilo de audio.
    limiter: Mutex<Limiter>,
    clean: Mutex<CleanMix>,
    master_peak: [AtomicU32; 2],
    running: AtomicBool,
}

/// Limita la mezcla y devuelve su pico por canal.
fn limit(limiter: &mut Limiter, mix: &mut [f32], discontinuity: bool) -> [f32; 2] {
    let (frames, _) = mix.as_chunks_mut::<CHANNELS>();
    if discontinuity {
        limiter.reset();
    }
    // También sin entradas: el limitador retrasa la señal y tiene que
    // soltar lo último que sonó.
    limiter.process(frames);
    // Tras el limitador no debería actuar nunca; queda como red (y filtra NaN).
    let mut peak = [0f32; 2];
    for frame in frames {
        for ch in 0..CHANNELS {
            let s = soft_clip(frame[ch]);
            frame[ch] = s;
            peak[ch] = peak[ch].max(s.abs());
        }
    }
    peak
}

impl Mixer {
    pub fn start() -> Arc<Self> {
        let mixer = Arc::new(Self {
            mic: Arc::new(AudioInput::microphone()),
            system: Arc::new(AudioInput::default()),
            apps: Arc::default(),
            music: Arc::new(AudioInput::default()),
            media: Mutex::new(Vec::new()),
            encodings: Mutex::default(),
            limiter: Mutex::default(),
            clean: Mutex::default(),
            master_peak: [AtomicU32::new(0), AtomicU32::new(0)],
            running: AtomicBool::new(true),
        });
        let weak = Arc::downgrade(&mixer);
        std::thread::Builder::new()
            .name("escenaria-audio".into())
            .spawn(move || {
                // Un bloque cada 21 ms: QoS interactiva para despertar a tiempo.
                platform::process::set_thread_qos(platform::process::ThreadQos::UserInteractive);
                let origin = Instant::now();
                let block_ns = BLOCK_FRAMES as u128 * 1_000_000_000;
                let boundary = |i: u64| {
                    origin + Duration::from_nanos((u128::from(i) * block_ns / u128::from(SAMPLE_RATE)) as u64)
                };
                let mut index = 0;
                let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
                loop {
                    let deadline = boundary(index + 1);
                    let now = Instant::now();
                    if deadline > now {
                        std::thread::sleep(deadline - now);
                    }
                    let Some(mixer) = weak.upgrade() else { break };
                    if !mixer.running.load(Ordering::Relaxed) {
                        break;
                    }
                    let now = Instant::now();
                    let discontinuity = now.saturating_duration_since(deadline) > Duration::from_millis(250);
                    if discontinuity {
                        // Se retoma el último bloque completo, incluso tras la suspensión del equipo.
                        let elapsed = now.saturating_duration_since(origin).as_nanos();
                        index = ((elapsed * u128::from(SAMPLE_RATE) / block_ns) as u64).saturating_sub(1);
                    }
                    mixer.process(&mut mix, boundary(index), discontinuity);
                    index += 1;
                }
            })
            .expect("spawn audio thread");
        mixer
    }

    fn process(&self, mix: &mut [f32], block_time: Instant, discontinuity: bool) {
        mix.fill(0.0);
        self.mic.mix_into(mix, block_time);
        self.system.mix_into(mix, block_time);
        self.apps.mix_into(mix, block_time);
        self.media.lock().retain(|input| {
            let Some(input) = input.upgrade() else { return false };
            input.mix_into(mix, block_time);
            true
        });
        let mut encodings = self.encodings.lock();
        let mut clean = self.clean.lock();
        let wants_clean = encodings.iter().any(Encoding::is_clean);
        if wants_clean {
            clean.samples.clear();
            clean.samples.extend_from_slice(mix);
        }
        // Siempre: así su búfer no acumula lo que suena sin nadie que lo codifique.
        self.music.mix_into(mix, block_time);
        let peak = limit(&mut self.limiter.lock(), mix, discontinuity);
        for ch in 0..2 {
            if peak[ch] > load_f32(&self.master_peak[ch]) {
                store_f32(&self.master_peak[ch], peak[ch]);
            }
        }
        if wants_clean {
            let CleanMix { samples, limiter } = &mut *clean;
            limit(limiter, samples, discontinuity);
        }
        for encoding in encodings.iter_mut() {
            let pcm = if encoding.is_clean() { &clean.samples[..] } else { &mix[..] };
            encoding.encode(pcm, block_time, discontinuity);
        }
    }

    /// Añade una entrada a la mezcla mientras siga viva.
    pub fn add_input(&self, input: &Arc<AudioInput>) {
        self.media.lock().push(Arc::downgrade(input));
    }

    pub fn take_master_peak(&self) -> (f32, f32) {
        (
            f32::from_bits(self.master_peak[0].swap(0, Ordering::Relaxed)),
            f32::from_bits(self.master_peak[1].swap(0, Ordering::Relaxed)),
        )
    }

    pub fn start_encoding(&self, bitrate_kbps: u32, sink: AudioSinkFn) -> Result<Instant> {
        let mut encoding = Encoding::new(SAMPLE_RATE, flv::audio_track(SAMPLE_RATE), bitrate_kbps, Instant::now(), sink)?;
        // Crear el codificador lleva unos ms: el reloj empieza después.
        let started = Instant::now();
        encoding.started = started;
        *self.encodings.lock() = vec![encoding];
        Ok(started)
    }

    /// Codifica el mismo audio también a `rate` Hz, con el mismo reloj, hasta
    /// `stop_encoding`. No hace nada si ya se codifica a esa frecuencia.
    pub fn add_rate(&self, rate: u32, bitrate_kbps: u32, sink: AudioSinkFn) -> Result<()> {
        self.add_track(rate, flv::audio_track(rate), bitrate_kbps, sink)
    }

    /// Codifica también, a 48 kHz y con el mismo reloj, la mezcla sin
    /// `music` (paquetes `flv::CLEAN_AUDIO`) hasta `stop_encoding`. Sin
    /// música separada suena igual que la del directo.
    pub fn add_clean(&self, bitrate_kbps: u32, sink: AudioSinkFn) -> Result<()> {
        self.add_track(SAMPLE_RATE, flv::CLEAN_AUDIO, bitrate_kbps, sink)
    }

    /// Una codificación más con la marca `track`, si aún no la hay.
    fn add_track(&self, rate: u32, track: u8, bitrate_kbps: u32, sink: AudioSinkFn) -> Result<()> {
        let started = {
            let encodings = self.encodings.lock();
            match encodings.first() {
                Some(first) if encodings.iter().all(|e| e.track != track) => first.started,
                _ => return Ok(()),
            }
        };
        let encoding = Encoding::new(rate, track, bitrate_kbps, started, sink)?;
        let mut encodings = self.encodings.lock();
        // Puede haber cambiado mientras se creaba el codificador.
        if encodings.first().is_some_and(|e| e.started == started) && encodings.iter().all(|e| e.track != track) {
            encodings.push(encoding);
        }
        Ok(())
    }

    pub(super) fn resync(&self, at: Instant) {
        for enc in self.encodings.lock().iter_mut() {
            // mix_into descarta las muestras vencidas por su PTS. Las futuras
            // ya están alineadas y pueden cruzar la resincronización sin un corte.
            enc.resync_at = Some(at);
        }
    }

    pub fn stop_encoding(&self) {
        self.encodings.lock().clear();
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_noise(bitrate_kbps: u32) -> (usize, usize) {
        let mut enc = aac_encoder(SAMPLE_RATE, bitrate_kbps).expect("encoder");
        let (mut produced, mut bytes) = (0, 0);
        let mut seed = 0x2545_F491u32;
        for _ in 0..60 {
            let pcm: Vec<f32> = (0..BLOCK_FRAMES * CHANNELS)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    (seed as f32 / u32::MAX as f32 - 0.5) * 0.8
                })
                .collect();
            if let Some(aac) = enc.encode(&pcm).unwrap() {
                produced += 1;
                bytes += aac.len();
            }
        }
        (produced, bytes / produced.max(1))
    }

    #[test]
    fn aac_encodes_blocks_at_requested_bitrate() {
        let (produced, avg_low) = encode_noise(96);
        assert!(produced >= 58, "sólo {produced} paquetes AAC");
        assert!((180..330).contains(&avg_low), "96 kbps → {avg_low} bytes");
        // 96 kbps ≈ 256 bytes/paquete. El AAC de Windows llega a 192 kbps (≈ 512).
        let (high_kbps, high_bytes) = (192, 420..620) ;
        let (_, avg_high) = encode_noise(high_kbps);
        assert!(high_bytes.contains(&avg_high), "{high_kbps} kbps → {avg_high} bytes");
    }

    #[test]
    fn aac_reanchors_to_session_time_after_repeated_mixer_stalls() {
        let mixer = idle_mixer();
        let (tx, rx) = std::sync::mpsc::channel();
        let epoch = mixer.start_encoding(160, Box::new(move |pkt| {
            if !pkt.header { tx.send(pkt.ts_ms).unwrap(); }
        })).unwrap();
        let mut mix = vec![0.; BLOCK_FRAMES * CHANNELS];
        let mut reference = None;
        for (i, start_ms) in [500u32, 8500, 60000].into_iter().enumerate() {
            for block in 0..16 {
                let time = epoch + Duration::from_millis(u64::from(start_ms))
                    + Duration::from_nanos(block * BLOCK_FRAMES as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE));
                mixer.process(&mut mix, time, i != 0 && block == 0);
            }
            let pts: Vec<_> = rx.try_iter().map(|ts| i64::from(ts) - i64::from(start_ms)).collect();
            assert!(pts.len() >= 13);
            assert!(pts.windows(2).all(|w| matches!(w[1] - w[0], 21 | 22)));
            if let Some(reference) = &reference {
                assert_eq!(&pts, reference, "cada recuperación conserva el mismo desfase con el vídeo");
            } else {
                reference = Some(pts);
            }
        }
    }

    /// Instagram recibe el audio a 44,1 kHz: el mismo, con el mismo reloj.
    #[test]
    fn a_second_rate_keeps_the_clock_of_the_first() {
        let mixer = idle_mixer();
        let (tx, rx) = std::sync::mpsc::channel();
        let tx2 = tx.clone();
        let epoch = mixer.start_encoding(160, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
        for _ in 0..2 {
            let tx = tx2.clone();
            mixer.add_rate(44_100, 160, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
        }
        assert_eq!(mixer.encodings.lock().len(), 2, "una sola vez por frecuencia");
        let mut mix = vec![0.; BLOCK_FRAMES * CHANNELS];
        for i in 0..60 * u64::from(SAMPLE_RATE) / BLOCK_FRAMES as u64 {
            mixer.process(&mut mix, epoch + sample_duration_u64(i * BLOCK_FRAMES as u64), false);
        }
        let packets: Vec<_> = rx.try_iter().collect();
        assert_eq!(packets.iter().filter(|p| p.header).count(), 1, "la cabecera es la de 48 kHz");
        let last = [0, 1].map(|track| {
            let pts: Vec<_> = packets.iter().filter(|p| !p.header && p.track == track).map(|p| p.ts_ms).collect();
            let steps = if track == 0 { [21, 22] } else { [23, 24] };
            assert!(pts.windows(2).all(|w| steps.contains(&(w[1] - w[0]))), "sin huecos ni solapes");
            *pts.last().unwrap()
        });
        assert!(last[0].abs_diff(last[1]) < 60, "{last:?}");
    }

    #[test]
    fn manual_resync_keeps_shared_aac_continuous_for_recording() {
        let encode = |resync: bool| {
            let mixer = idle_mixer();
            let (tx, rx) = std::sync::mpsc::channel();
            let epoch = mixer.start_encoding(160, Box::new(move |pkt| {
                if !pkt.header { tx.send(pkt.ts_ms).unwrap(); }
            })).unwrap();
            let mut mix = vec![0.; BLOCK_FRAMES * CHANNELS];
            for i in 0..60 {
                let at = epoch + Duration::from_nanos(i * BLOCK_FRAMES as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE));
                mixer.mic.push_interleaved(&[0.25; BLOCK_FRAMES], 1, Some(at));
                if resync && matches!(i, 15 | 30 | 31) {
                    mixer.resync(at + Duration::from_millis(1));
                }
                mixer.process(&mut mix, at, false);
                // El primer bloque empieza con la anticipación del limitador en silencio.
                let skip = if i == 0 { LIMITER_LOOKAHEAD * CHANNELS } else { 0 };
                assert!(mix[skip..].iter().all(|s| *s == 0.25));
            }
            rx.try_iter().collect::<Vec<_>>()
        };
        let reference = encode(false);
        let resynced = encode(true);
        assert!(reference.len() >= 55);
        assert_eq!(resynced.len(), reference.len());
        assert!(resynced.iter().zip(reference).all(|(ts, expected)| ts.abs_diff(expected) <= 1));
    }

    #[test]
    fn timed_samples_absorb_callback_jitter_without_clicks_and_keep_real_gaps() {
        let block = Instant::now();
        // Simula paquetes de 512 muestras con jitter típico de una captura del sistema (±3 muestras):
        // la señal debe salir exactamente continua, sin ceros insertados ni muestras recortadas.
        let input = AudioInput::default();
        let total = BLOCK_FRAMES * 4;
        let signal: Vec<f32> = (0..total).map(|i| ((i as f32) * 0.05).sin() * 0.5).collect();
        let jitters: [i64; 8] = [0, 2, -1, 3, -2, 1, -3, 2];
        for (idx, chunk) in signal.chunks_exact(512).enumerate() {
            let nominal = idx as i64 * 512 + jitters[idx % jitters.len()];
            let at = if nominal >= 0 {
                block + sample_duration(nominal as usize)
            } else {
                block - sample_duration((-nominal) as usize)
            };
            input.push_interleaved(chunk, 1, Some(at));
        }
        let mut mix = vec![0.; total * CHANNELS];
        for (i, part) in mix.chunks_exact_mut(BLOCK_FRAMES * CHANNELS).enumerate() {
            assert!(input.mix_into(part, block + sample_duration(i * BLOCK_FRAMES)));
        }
        let expected: Vec<f32> = signal.iter().flat_map(|&v| [v, v]).collect();
        assert_eq!(mix, expected, "el jitter de captura no debe insertar ceros ni recortar muestras");

        // Desfase inicial de fase, hueco real (> JITTER_TOLERANCE) con rampa suave y pausa larga.
        for shift in [0, 1, 317, 1023] {
            let input = AudioInput::default();
            let at = |sample| Some(block + sample_duration(sample));
            let real_gap = JITTER_TOLERANCE + 40;
            input.push_interleaved(&[0.5; 40], 1, at(shift));
            input.push_interleaved(&[0.4; 40], 1, at(shift + 40 + real_gap));
            let blocks = (shift + 80 + real_gap).div_ceil(BLOCK_FRAMES);
            let mut mix = vec![0.; blocks * BLOCK_FRAMES * CHANNELS];
            for (i, part) in mix.chunks_exact_mut(BLOCK_FRAMES * CHANNELS).enumerate() {
                input.mix_into(part, block + sample_duration(i * BLOCK_FRAMES));
            }
            let frame = |idx: usize| mix[idx * 2];
            assert!((frame(shift) - 0.5).abs() < 1e-6);
            // Antes del hueco real hace fade-out a 0 y al volver hace fade-in hasta 0.4.
            assert!(frame(shift + 39).abs() < 1e-6, "rampa de salida antes del hueco");
            assert!(frame(shift + 40 + real_gap).abs() < 1e-6, "rampa de entrada tras el hueco");
            assert!((frame(shift + 40 + real_gap + 39) - 0.4).abs() < 1e-6);
            input.push_interleaved(&[0.8; 128], 1, at(blocks * BLOCK_FRAMES));
            let resume = block + Duration::from_secs(4);
            input.push_interleaved(&[0.9; 64], 1, Some(resume));
            let mut resumed = [0.; 128];
            input.mix_into(&mut resumed, resume);
            assert!(resumed[0].abs() < 1e-6 && (resumed[126] - 0.9).abs() < 1e-6);
        }
    }

    #[test]
    fn clock_drift_is_absorbed_one_sample_at_a_time_without_dips() {
        // Un dispositivo que entrega muestras un 0,1 % más rápido (y otro más
        // lento) que el reloj del sistema durante 40 s: sin corrección acumularía
        // 40 ms y se cortaría con fundido; corregido, una señal continua sale intacta.
        for drift in [1.001f64, 0.999] {
            let input = AudioInput::default();
            let origin = Instant::now();
            let packet = 480usize;
            let lead = Duration::from_millis(50);
            let mut sent = 0usize;
            let mut produced = 0usize;
            let mut out = Vec::new();
            for block in 0..(40 * SAMPLE_RATE as usize / BLOCK_FRAMES) {
                let block_time = origin + sample_duration(block * BLOCK_FRAMES);
                loop {
                    // Hora del sistema del paquete `sent`: su primera muestra según el reloj del dispositivo.
                    let at = origin + Duration::from_secs_f64(produced as f64 / (SAMPLE_RATE as f64 * drift));
                    if at > block_time + lead {
                        break;
                    }
                    input.push_interleaved(&[0.5; 480], 1, Some(at));
                    sent += 1;
                    produced += packet;
                }
                let mut mix = vec![0.; BLOCK_FRAMES * CHANNELS];
                input.mix_into(&mut mix, block_time);
                out.push(mix);
            }
            assert!(sent > 3900);
            for (i, mix) in out.iter().enumerate().skip(1) {
                assert!(mix.iter().all(|&v| (v - 0.5).abs() < 1e-6), "deriva {drift}: hueco en el bloque {i}");
            }
            let buffered = input.buf.lock().samples.len();
            assert!(buffered < JITTER_TOLERANCE * 3, "deriva {drift}: {buffered} muestras en cola");
        }
    }

    #[test]
    fn a_mic_on_one_channel_is_heard_on_both() {
        let input = AudioInput::microphone();
        let voice = |i: usize| ((i as f32) * 0.07).sin() * 0.3;
        let origin = Instant::now();
        let at = |packet: usize| origin + sample_duration(packet * 480);
        // Un segundo y medio de voz sólo por la izquierda (la derecha, mudo).
        for packet in 0..150 {
            let left: Vec<f32> = (0..480).map(|i| voice(packet * 480 + i)).collect();
            input.push_planar(&left, &[0.0; 480], at(packet));
        }
        let buf = input.buf.lock();
        let last = buf.samples.back().unwrap();
        assert_eq!(last[0], last[1], "tras 1 s se oye por los dos canales");
        assert!(buf.samples.iter().rev().take(100).any(|s| s[1].abs() > 0.1), "la derecha lleva la voz");
        drop(buf);
        // Un micro estéreo de verdad no se toca.
        let stereo = AudioInput::microphone();
        for packet in 0..150 {
            let l: Vec<f32> = (0..480).map(|i| voice(packet * 480 + i)).collect();
            let r: Vec<f32> = l.iter().map(|v| v * 0.5).collect();
            stereo.push_planar(&l, &r, at(packet));
        }
        let buf = stereo.buf.lock();
        let last = buf.samples.back().unwrap();
        assert!((last[1] - last[0] * 0.5).abs() < 1e-6);
        // Otras entradas (audio del sistema) nunca se tocan.
        let system = AudioInput::default();
        for packet in 0..150 {
            let left: Vec<f32> = (0..480).map(|i| voice(packet * 480 + i)).collect();
            system.push_planar(&left, &[0.0; 480], at(packet));
        }
        assert!(system.buf.lock().samples.iter().all(|s| s[1] == 0.0));
    }

    #[test]
    fn soft_clip_matches_the_reference_curve() {
        let reference = |s: f32| {
            let a = s.abs();
            if a > 0.9 { s.signum() * (0.9 + 0.1 * ((a - 0.9) / (a - 0.9 + 0.1))) } else { s }
        };
        for i in -40_000..=40_000 {
            let s = i as f32 / 10_000.0;
            assert_eq!(soft_clip(s).to_bits(), reference(s).to_bits(), "{s}");
        }
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(soft_clip(bad), 0.0, "{bad} no llega al codificador");
        }
        for s in [1e3, 1e9, f32::MAX] {
            assert_eq!(soft_clip(s).to_bits(), reference(s).to_bits());
            assert!(soft_clip(s) <= 1.0 && soft_clip(-s) >= -1.0);
        }
    }

    #[test]
    fn input_mixes_and_reports_peaks() {
        let input = AudioInput::default();
        let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
        assert!(!input.mix_into(&mut mix, Instant::now()), "sin datos no debe mezclar");
        input.push_interleaved(&vec![0.5f32; BLOCK_FRAMES * 3], 1, None);
        input.set_volume(0.5);
        assert!(input.mix_into(&mut mix, Instant::now()));
        assert!((mix[0] - 0.25).abs() < 1e-6 && (mix[1] - 0.25).abs() < 1e-6);
        let (l, r) = input.take_peak();
        assert!((l - 0.25).abs() < 1e-6 && (r - 0.25).abs() < 1e-6);
        input.set_muted(true);
        mix.fill(0.0);
        input.mix_into(&mut mix, Instant::now());
        assert_eq!(mix[0], 0.0);
    }

    /// Un mezclador sin hilo: las pruebas llaman a `process` a mano.
    fn idle_mixer() -> Mixer {
        Mixer {
            mic: Arc::new(AudioInput::default()),
            system: Arc::new(AudioInput::default()),
            apps: Arc::default(),
            music: Arc::new(AudioInput::default()),
            media: Mutex::new(Vec::new()),
            encodings: Mutex::default(),
            limiter: Mutex::default(),
            clean: Mutex::default(),
            master_peak: [AtomicU32::new(0), AtomicU32::new(0)],
            running: AtomicBool::new(false),
        }
    }

    #[test]
    fn music_sounds_live_but_not_in_the_clean_mix() {
        let mixer = idle_mixer();
        let packets = Arc::new(Mutex::new(Vec::new()));
        let sink = |packets: &Arc<Mutex<Vec<MediaPacket>>>| {
            let packets = packets.clone();
            Box::new(move |pkt: MediaPacket| packets.lock().push(pkt)) as AudioSinkFn
        };
        let epoch = mixer.start_encoding(160, sink(&packets)).unwrap();
        mixer.add_clean(160, sink(&packets)).unwrap();
        mixer.add_clean(160, sink(&packets)).unwrap();
        assert_eq!(mixer.encodings.lock().len(), 2, "una sola mezcla limpia");
        let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
        let at = |i: u64| epoch + sample_duration_u64(i * BLOCK_FRAMES as u64);
        mixer.system.push_interleaved(&vec![0.125f32; BLOCK_FRAMES * 2], 2, Some(at(0)));
        mixer.music.push_interleaved(&vec![0.25f32; BLOCK_FRAMES * 2], 2, Some(at(0)));
        mixer.process(&mut mix, at(0), false);
        let probe = LIMITER_LOOKAHEAD * CHANNELS;
        assert!((mix[probe] - 0.375).abs() < 1e-6, "el directo lleva la música: {}", mix[probe]);
        assert!((mixer.clean.lock().samples[probe] - 0.125).abs() < 1e-6, "la limpia no");
        for i in 1..40 {
            mixer.process(&mut mix, at(i), false);
        }
        let packets = packets.lock();
        let count = |track| packets.iter().filter(|p| !p.header && p.track == track).count();
        assert!(count(flv::CLEAN_AUDIO) > 0 && count(flv::CLEAN_AUDIO) == count(0));
        assert_eq!(packets.iter().filter(|p| p.header).count(), 1, "una sola cabecera AAC");
    }

    #[test]
    fn chosen_apps_mix_with_their_own_volume() {
        let mixer = idle_mixer();
        let level = |exe, volume, muted| AppLevel { exe, volume, muted };
        mixer.apps.set(&[level("Juego.exe", 0.5, false), level("Discord.exe", 1.0, true)]);
        let game = mixer.apps.get("Juego.exe").unwrap();
        for exe in ["Juego.exe", "Discord.exe"] {
            mixer.apps.get(exe).unwrap().push_interleaved(&vec![0.5f32; BLOCK_FRAMES * 6], 2, None);
        }
        let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
        mixer.process(&mut mix, Instant::now(), false);
        assert!((mix[LIMITER_LOOKAHEAD * CHANNELS] - 0.25).abs() < 1e-6, "sólo el juego, a la mitad");
        // Quitar uno conserva la entrada (y el audio) del otro.
        mixer.apps.set(&[level("Juego.exe", 1.0, false)]);
        assert!(Arc::ptr_eq(&game, &mixer.apps.get("Juego.exe").unwrap()));
        assert!(mixer.apps.get("Discord.exe").is_none());
    }

    #[test]
    fn media_inputs_mix_until_dropped() {
        let mixer = idle_mixer();
        let input = Arc::new(AudioInput::default());
        mixer.add_input(&input);
        input.push_interleaved(&vec![0.25f32; BLOCK_FRAMES * 6], 2, None);
        let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
        mixer.process(&mut mix, Instant::now(), false);
        // Sale con la anticipación del limitador.
        assert!((mix[LIMITER_LOOKAHEAD * CHANNELS] - 0.25).abs() < 1e-6, "el audio del vídeo debe sonar");
        drop(input);
        mixer.process(&mut mix, Instant::now(), false);
        assert!(mixer.media.lock().is_empty(), "la entrada soltada debe salir de la mezcla");
    }

    #[test]
    fn master_peak_follows_input_volume() {
        // La salida se mide después del volumen de cada entrada: es lo que se emite.
        let mixer = idle_mixer();
        let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
        mixer.mic.push_interleaved(&vec![0.4f32; BLOCK_FRAMES * 8], 1, None);
        mixer.process(&mut mix, Instant::now(), false);
        let (full, _) = mixer.take_master_peak();
        assert!((full - 0.4).abs() < 1e-6);
        // Cada cambio se nota en el bloque siguiente: el limitador retrasa la
        // salida y el primero todavía arrastra la cola del anterior.
        mixer.mic.set_volume(0.5);
        mixer.process(&mut mix, Instant::now(), false);
        mixer.take_master_peak();
        mixer.process(&mut mix, Instant::now(), false);
        let (half, _) = mixer.take_master_peak();
        assert!((half - 0.2).abs() < 1e-6, "con el micro al 50 % la salida marca {half}");
        mixer.mic.set_muted(true);
        mixer.process(&mut mix, Instant::now(), false);
        mixer.take_master_peak();
        mixer.process(&mut mix, Instant::now(), false);
        assert_eq!(mixer.take_master_peak(), (0., 0.));
    }

    #[test]
    fn hot_microphone_is_limited_and_reported_as_clipping() {
        // Un grito que ya llega recortado del micro, con el volumen a +3,5 dB
        // y el audio del sistema sumando encima: nada sale por encima de −1 dBFS.
        let mixer = Mixer { mic: Arc::new(AudioInput::microphone()), ..idle_mixer() };
        mixer.mic.set_voice_processing(true);
        mixer.mic.set_volume(1.5);
        assert!(!mixer.mic.clipping());
        let shout: Vec<f32> = (0..BLOCK_FRAMES * 4)
            .map(|i| (1.6 * (std::f32::consts::TAU * 220.0 * i as f32 / SAMPLE_RATE as f32).sin()).clamp(-1.0, 1.0))
            .collect();
        let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
        for _ in 0..3 {
            mixer.mic.push_interleaved(&shout, 1, None);
            mixer.system.push_interleaved(&vec![0.5; BLOCK_FRAMES * 8], 2, None);
            for _ in 0..4 {
                mixer.process(&mut mix, Instant::now(), false);
                let peak = mix.iter().fold(0f32, |m, s| m.max(s.abs()));
                assert!(peak <= super::super::voice::LIMITER_CEILING + 1e-5, "pico {peak}");
            }
        }
        assert!(mixer.mic.clipping(), "el recorte de la entrada se avisa");
        // El audio del sistema no se vigila: no es una entrada con ganancia que bajar.
        assert!(!mixer.system.clipping());
    }

    #[test]
    fn mixes_in_order_when_the_ring_buffer_wraps() {
        let input = AudioInput::default();
        let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
        // Llenar y vaciar a destiempo hace que el búfer circular dé la vuelta.
        let block = |l: f32, r: f32, frames: usize| -> Vec<f32> { (0..frames).flat_map(|_| [l, r]).collect() };
        for round in 0..20 {
            input.push_interleaved(&block(0.1, 0.9, BLOCK_FRAMES + 333), 2, None);
            mix.fill(0.0);
            if input.mix_into(&mut mix, Instant::now()) {
                assert!(mix.chunks(2).all(|f| f == [0.1, 0.9]), "ronda {round}: L/R intercalados en orden");
                let (l, r) = input.take_peak();
                assert!((l - 0.1).abs() < 1e-6 && (r - 0.9).abs() < 1e-6, "picos por canal: {l} {r}");
            }
        }
    }

    #[test]
    fn oversized_audio_keeps_the_same_tail_without_growing_the_ring() {
        let input = AudioInput::default();
        input.push_interleaved(&[0.25; 100], 1, None);
        let packet: Vec<_> = (0..MAX_BUFFERED * 3).map(|i| i as f32).collect();
        input.push_interleaved(&packet, 2, None);
        let mut buf = input.buf.lock();
        assert!(buf.samples.capacity() <= MAX_BUFFERED);
        assert_eq!(buf.samples.make_contiguous().as_flattened(), &packet[packet.len() - MAX_BUFFERED..]);
    }

    #[test]
    fn input_caps_latency() {
        let input = AudioInput::default();
        for _ in 0..100 {
            input.push_interleaved(&vec![0.1f32; BLOCK_FRAMES * 2], 2, None);
        }
        assert!(input.buf.lock().samples.len() <= MAX_BUFFERED);
    }
}
