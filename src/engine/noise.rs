//! Limpieza del micrófono antes de la cadena de voz (ver `voice`):
//!
//! - Supresión de ruido con RNNoise (ventilador, teclado, zumbido). Trabaja
//!   en mono y por bloques de 10 ms, así que la voz sale con ese retraso más el
//!   propio del filtro. Respecto al vídeo queda muy por debajo de lo que se
//!   nota, así que no se compensa.
//! - Puerta de ruido: silencia el micro mientras no se habla.

use super::audio::SAMPLE_RATE;
use nnnoiseless::DenoiseState;
use std::collections::VecDeque;

const CHANNELS: usize = 2;

/// Bloque de RNNoise: 480 muestras (10 ms a 48 kHz).
const FRAME: usize = DenoiseState::FRAME_SIZE;
/// RNNoise espera muestras en la escala de un entero de 16 bits.
const I16_SCALE: f32 = 32768.0;

/// Supresor de ruido: entra un bloque de cualquier tamaño y sale el mismo
/// número de muestras, con un retraso fijo de `FRAME`.
pub struct NoiseSuppressor {
    state: Box<DenoiseState<'static>>,
    /// Entrada mono pendiente hasta completar un bloque.
    pending: Vec<f32>,
    /// Salida ya procesada; empieza con `FRAME` ceros, que son el retraso.
    ready: VecDeque<f32>,
    output: Vec<f32>,
    /// El primer bloque trae artefactos de arranque: sale en silencio.
    warmed_up: bool,
}

impl Default for NoiseSuppressor {
    fn default() -> Self {
        let mut ready = VecDeque::with_capacity(2 * FRAME);
        ready.extend(std::iter::repeat_n(0.0, FRAME));
        Self {
            state: DenoiseState::new(),
            pending: Vec::with_capacity(FRAME),
            ready,
            output: vec![0.0; FRAME],
            warmed_up: false,
        }
    }
}

impl NoiseSuppressor {
    pub fn process(&mut self, frames: &mut [[f32; CHANNELS]]) {
        for frame in frames {
            let mono = (frame[0] + frame[1]) * 0.5;
            self.pending.push(if mono.is_finite() { mono * I16_SCALE } else { 0.0 });
            if self.pending.len() == FRAME {
                self.run_block();
            }
            // Nunca vacía: hay `FRAME` muestras de margen y cada bloque repone otras tantas.
            let out = self.ready.pop_front().unwrap_or(0.0);
            *frame = [out, out];
        }
    }

    fn run_block(&mut self) {
        self.state.process_frame(&mut self.output, &self.pending);
        self.pending.clear();
        if self.warmed_up {
            self.ready.extend(self.output.iter().map(|x| (x / I16_SCALE).clamp(-1.0, 1.0)));
        } else {
            self.ready.extend(std::iter::repeat_n(0.0, FRAME));
            self.warmed_up = true;
        }
    }
}

/// Umbral de la puerta por defecto y límites aceptados (dBFS).
pub const GATE_DEFAULT_DB: f32 = -45.0;
pub const GATE_MIN_DB: f32 = -70.0;
pub const GATE_MAX_DB: f32 = -20.0;
/// Se cierra unos dB por debajo de donde se abre: sin esto, una voz que ronda
/// el umbral haría temblar la puerta.
const GATE_HYSTERESIS_DB: f32 = 6.0;
/// Abre casi al instante para no comerse el inicio de las palabras.
const GATE_ATTACK_MS: f32 = 1.0;
/// Sigue abierta tras la última muestra fuerte: cubre pausas entre sílabas.
const GATE_HOLD_MS: f32 = 200.0;
const GATE_RELEASE_MS: f32 = 150.0;

fn time_coef(ms: f32) -> f32 {
    (-1.0 / (ms * 0.001 * SAMPLE_RATE as f32)).exp()
}

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Puerta de ruido con histéresis, mantenimiento y fundidos.
pub struct NoiseGate {
    threshold_db: f32,
    open_level: f32,
    close_level: f32,
    open: bool,
    hold_left: usize,
    gain: f32,
    attack: f32,
    release: f32,
}

impl Default for NoiseGate {
    fn default() -> Self {
        let mut gate = Self {
            threshold_db: f32::NAN,
            open_level: 0.0,
            close_level: 0.0,
            open: false,
            hold_left: 0,
            gain: 0.0,
            attack: time_coef(GATE_ATTACK_MS),
            release: time_coef(GATE_RELEASE_MS),
        };
        gate.set_threshold(GATE_DEFAULT_DB);
        gate
    }
}

impl NoiseGate {
    /// Umbral de apertura en dBFS; fuera de rango se acota.
    pub fn set_threshold(&mut self, db: f32) {
        let db = if db.is_finite() { db.clamp(GATE_MIN_DB, GATE_MAX_DB) } else { GATE_DEFAULT_DB };
        if db == self.threshold_db {
            return;
        }
        self.threshold_db = db;
        self.open_level = db_to_gain(db);
        self.close_level = db_to_gain(db - GATE_HYSTERESIS_DB);
    }

    pub fn process(&mut self, frames: &mut [[f32; CHANNELS]]) {
        let hold = (GATE_HOLD_MS * 0.001 * SAMPLE_RATE as f32) as usize;
        for frame in frames {
            let level = frame[0].abs().max(frame[1].abs());
            if level >= self.open_level || (self.open && level >= self.close_level) {
                self.open = true;
                self.hold_left = hold;
            } else if self.hold_left > 0 {
                self.hold_left -= 1;
            } else {
                self.open = false;
            }
            let (target, coef) = if self.open { (1.0, self.attack) } else { (0.0, self.release) };
            self.gain = target + (self.gain - target) * coef;
            for x in frame {
                *x *= self.gain;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(freq: f32, amp: f32, frames: usize) -> Vec<[f32; 2]> {
        (0..frames)
            .map(|i| {
                let s = amp * (std::f32::consts::TAU * freq * i as f32 / SAMPLE_RATE as f32).sin();
                [s, s]
            })
            .collect()
    }

    /// Ruido blanco determinista (generador congruencial) en ±amp.
    fn noise(amp: f32, frames: usize) -> Vec<[f32; 2]> {
        let mut seed = 0x1234_5678u32;
        (0..frames)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let s = amp * ((seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0);
                [s, s]
            })
            .collect()
    }

    fn rms(frames: &[[f32; 2]]) -> f32 {
        (frames.iter().map(|f| f[0] * f[0]).sum::<f32>() / frames.len() as f32).sqrt()
    }

    #[test]
    fn suppressor_keeps_the_sample_count_with_any_block_size() {
        let mut suppressor = NoiseSuppressor::default();
        let mut total = 0;
        for size in [1, 7, 480, 481, 1000, 3] {
            let mut block = noise(0.1, size);
            suppressor.process(&mut block);
            assert_eq!(block.len(), size);
            assert!(block.iter().flatten().all(|x| x.is_finite() && x.abs() <= 1.0));
            total += size;
        }
        assert!(!suppressor.ready.is_empty(), "{total} muestras y el búfer se vació");
    }

    #[test]
    fn suppressor_removes_steady_noise_and_survives_nan() {
        let mut suppressor = NoiseSuppressor::default();
        let mut signal = noise(0.05, SAMPLE_RATE as usize * 2);
        signal[100] = [f32::NAN, f32::INFINITY];
        let before = rms(&signal[SAMPLE_RATE as usize..]);
        suppressor.process(&mut signal);
        let after = rms(&signal[SAMPLE_RATE as usize..]);
        assert!(signal.iter().flatten().all(|x| x.is_finite()));
        assert!(after < before * 0.3, "ruido {before} → {after}");
    }

    #[test]
    fn gate_silences_noise_below_threshold_and_passes_voice() {
        let mut gate = NoiseGate::default();
        gate.set_threshold(-40.0);
        // −50 dBFS: por debajo del umbral, se cierra.
        let mut hiss = noise(db_to_gain(-50.0), SAMPLE_RATE as usize);
        gate.process(&mut hiss);
        assert!(rms(&hiss[SAMPLE_RATE as usize / 2..]) < 1e-5);
        // −20 dBFS: abre enseguida y pasa casi intacta.
        let mut voice = tone(220.0, db_to_gain(-20.0), SAMPLE_RATE as usize / 2);
        let reference = rms(&voice[4800..]);
        gate.process(&mut voice);
        assert!((rms(&voice[4800..]) / reference - 1.0).abs() < 0.01);
    }

    #[test]
    fn gate_holds_through_short_pauses_and_clamps_threshold() {
        let mut gate = NoiseGate::default();
        gate.set_threshold(-40.0);
        gate.process(&mut tone(220.0, 0.3, 4800));
        // 50 ms de silencio: sigue abierta (mantenimiento de 200 ms).
        let mut pause = vec![[0.0; 2]; 2400];
        gate.process(&mut pause);
        assert!(gate.open && gate.gain > 0.99);

        gate.set_threshold(10.0);
        assert_eq!(gate.threshold_db, GATE_MAX_DB);
        gate.set_threshold(f32::NAN);
        assert_eq!(gate.threshold_db, GATE_DEFAULT_DB);
    }
}
