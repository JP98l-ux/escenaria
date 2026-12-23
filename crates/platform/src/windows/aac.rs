//! Codificador AAC-LC (Windows): el MFT AAC de Media Foundation, con el
//! remuestreador de Media Foundation delante cuando la salida no va a 48 kHz.
//!
//! El MFT sólo acepta PCM de 16 bits a 44,1 o 48 kHz y 96/128/160/192 kbps:
//! el bitrate pedido se ajusta al más cercano.

use super::com::Mta;
use super::mf::Runtime;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::GUID;

/// Parámetros que el codificador no admite.
const PARAM_ERR: i32 = -50;
/// Frecuencias que acepta el MFT AAC.
const AAC_RATES: [u32; 2] = [44_100, 48_000];
/// Bytes por segundo que acepta el MFT AAC (96, 128, 160 y 192 kbps).
const AAC_BYTE_RATES: [u32; 4] = [12_000, 16_000, 20_000, 24_000];
/// AAC-LC, nivel 2 (el valor por defecto del MFT).
const AAC_LC_LEVEL_2: u32 = 0x29;
/// El MFT ya recorta su retardo inicial: un clic decodificado con ffmpeg sale
/// en su frame de entrada. Lo que retiene se cuenta como bloques sin paquete.
const ENCODER_DELAY: u32 = 0;
/// Margen del búfer de salida cuando el MFT no informa de su tamaño.
const MIN_OUTPUT_BYTES: u32 = 8_192;
const HNS_PER_SECOND: i64 = 10_000_000;

/// Codifica bloques de PCM float32 intercalado en paquetes AAC-LC crudos.
pub struct AacEncoder {
    // Los MFT se sueltan antes que el runtime y el MTA (orden de declaración).
    encoder: IMFTransform,
    resampler: Option<IMFTransform>,
    channels: u32,
    frames_per_packet: u32,
    input_rate: u32,
    output_rate: u32,
    encoder_output_bytes: u32,
    /// Frames entregados a cada MFT, para sus marcas de tiempo.
    resampler_frames: i64,
    encoder_frames: i64,
    ready: VecDeque<Vec<u8>>,
    current: Vec<u8>,
    _runtime: Runtime,
    _mta: Mta,
}

// SAFETY: el MFT AAC y el remuestreador están registrados como "Both" (sin
// afinidad de hilo) y todos los usos pasan por `&mut self`.
unsafe impl Send for AacEncoder {}

impl AacEncoder {
    /// `frames_per_packet` es el tamaño de bloque de `encode` (1024 en AAC-LC).
    /// Si `output_rate` no es `sample_rate`, Media Foundation convierte la frecuencia.
    pub fn new(
        sample_rate: u32,
        output_rate: u32,
        channels: u32,
        frames_per_packet: u32,
        bitrate_bps: u32,
    ) -> Result<Self, i32> {
        if !(8_000..=384_000).contains(&sample_rate)
            || !AAC_RATES.contains(&output_rate)
            || !(1..=2).contains(&channels)
            || !(1..=4096).contains(&frames_per_packet)
        {
            return Err(PARAM_ERR);
        }
        let mta = Mta::acquire().map_err(|e| e.code().0)?;
        let runtime = Runtime::start().ok_or(PARAM_ERR)?;
        let byte_rate = closest_byte_rate(bitrate_bps);
        if byte_rate * 8 != bitrate_bps {
            log::info!("AAC: {bitrate_bps} bps no está disponible en Windows; se usan {} bps", byte_rate * 8);
        }
        let encoder = create_encoder(output_rate, channels, byte_rate).map_err(code)?;
        let resampler = (sample_rate != output_rate)
            .then(|| create_resampler(sample_rate, output_rate, channels))
            .transpose()
            .map_err(code)?;
        // SAFETY: MFT recién creado y configurado.
        let encoder_output_bytes = unsafe { encoder.GetOutputStreamInfo(0) }.map_err(code)?.cbSize.max(MIN_OUTPUT_BYTES);
        Ok(Self {
            encoder,
            resampler,
            channels,
            frames_per_packet,
            input_rate: sample_rate,
            output_rate,
            encoder_output_bytes,
            resampler_frames: 0,
            encoder_frames: 0,
            ready: VecDeque::new(),
            current: Vec::new(),
            _runtime: runtime,
            _mta: mta,
        })
    }

    /// Frames de retardo del codificador.
    pub fn leading_frames(&self) -> u32 {
        ENCODER_DELAY
    }

    /// Codifica exactamente un bloque (`frames_per_packet` frames intercalados).
    /// Devuelve el paquete AAC crudo, o `None` si el codificador aún lo retiene.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        let samples = (self.frames_per_packet as usize).saturating_mul(self.channels as usize);
        if pcm.len() != samples {
            return Err(PARAM_ERR);
        }
        match self.resampler.clone() {
            Some(resampler) => self.resample_and_encode(&resampler, pcm),
            None => self.encode_pcm16(&to_pcm16(pcm)),
        }
        .map_err(code)?;
        Ok(match self.ready.pop_front() {
            Some(packet) => {
                self.current = packet;
                Some(&self.current)
            }
            None => None,
        })
    }

    /// Descarta lo que retiene el codificador (tras una discontinuidad).
    pub fn reset(&mut self) {
        for transform in std::iter::once(&self.encoder).chain(&self.resampler) {
            // SAFETY: mensaje sin datos a un MFT propio.
            let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        }
        self.ready.clear();
        (self.resampler_frames, self.encoder_frames) = (0, 0);
    }

    fn resample_and_encode(&mut self, resampler: &IMFTransform, pcm: &[f32]) -> windows::core::Result<()> {
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_ne_bytes()).collect();
        let frames = self.frames_per_packet as i64;
        let sample = make_sample(&bytes, self.resampler_frames, frames, self.input_rate)?;
        self.resampler_frames += frames;
        // SAFETY: muestra válida para un MFT propio.
        unsafe { resampler.ProcessInput(0, &sample, 0)? };
        // Lo bastante para un bloque aunque la salida vaya más rápida que la entrada.
        let capacity = (samples_at(frames, self.input_rate, self.output_rate) + 64) as u32 * self.channels * 2 * 2;
        while let Some(resampled) = pull(resampler, capacity)? {
            self.encode_pcm16_bytes(&resampled)?;
        }
        Ok(())
    }

    fn encode_pcm16(&mut self, pcm: &[i16]) -> windows::core::Result<()> {
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_ne_bytes()).collect();
        self.encode_pcm16_bytes(&bytes)
    }

    fn encode_pcm16_bytes(&mut self, bytes: &[u8]) -> windows::core::Result<()> {
        // El MFT rechaza entrada mientras tenga salida pendiente.
        self.collect()?;
        let frames = (bytes.len() / (self.channels as usize * 2)) as i64;
        let sample = make_sample(bytes, self.encoder_frames, frames, self.output_rate)?;
        self.encoder_frames += frames;
        // SAFETY: muestra válida para un MFT propio.
        unsafe { self.encoder.ProcessInput(0, &sample, 0)? };
        self.collect()
    }

    fn collect(&mut self) -> windows::core::Result<()> {
        while let Some(packet) = pull(&self.encoder, self.encoder_output_bytes)? {
            if !packet.is_empty() {
                self.ready.push_back(packet);
            }
        }
        Ok(())
    }
}

fn code(e: windows::core::Error) -> i32 {
    e.code().0
}

fn closest_byte_rate(bitrate_bps: u32) -> u32 {
    let wanted = bitrate_bps / 8;
    AAC_BYTE_RATES.into_iter().min_by_key(|rate| rate.abs_diff(wanted)).unwrap_or(AAC_BYTE_RATES[1])
}

fn samples_at(frames: i64, from: u32, to: u32) -> i64 {
    frames * i64::from(to) / i64::from(from)
}

fn to_pcm16(pcm: &[f32]) -> Vec<i16> {
    pcm.iter().map(|s| (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16).collect()
}

fn create_encoder(rate: u32, channels: u32, byte_rate: u32) -> windows::core::Result<IMFTransform> {
    // SAFETY: CLSID del sistema; tipos recién creados y configurados aquí.
    unsafe {
        let encoder: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;
        // El MFT AAC exige el tipo de salida antes que el de entrada.
        let output = audio_type(&MFAudioFormat_AAC, rate, channels, 16)?;
        output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, byte_rate)?;
        output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // paquetes crudos, sin ADTS
        output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, AAC_LC_LEVEL_2)?;
        encoder.SetOutputType(0, &output, 0)?;
        encoder.SetInputType(0, &pcm_type(&MFAudioFormat_PCM, rate, channels, 16)?, 0)?;
        start(&encoder)?;
        Ok(encoder)
    }
}

fn create_resampler(from: u32, to: u32, channels: u32) -> windows::core::Result<IMFTransform> {
    // SAFETY: CLSID del sistema; tipos recién creados y configurados aquí.
    unsafe {
        let resampler: IMFTransform = CoCreateInstance(&CResamplerMediaObject, None, CLSCTX_INPROC_SERVER)?;
        resampler.SetInputType(0, &pcm_type(&MFAudioFormat_Float, from, channels, 32)?, 0)?;
        resampler.SetOutputType(0, &pcm_type(&MFAudioFormat_PCM, to, channels, 16)?, 0)?;
        start(&resampler)?;
        Ok(resampler)
    }
}

fn start(transform: &IMFTransform) -> windows::core::Result<()> {
    // SAFETY: mensajes sin datos a un MFT ya configurado.
    unsafe {
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
    }
}

fn audio_type(subtype: &GUID, rate: u32, channels: u32, bits: u32) -> windows::core::Result<IMFMediaType> {
    // SAFETY: tipo recién creado y sólo usado aquí.
    unsafe {
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
        media_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        media_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, bits)?;
        Ok(media_type)
    }
}

/// PCM (entero o float) sin comprimir.
fn pcm_type(subtype: &GUID, rate: u32, channels: u32, bits: u32) -> windows::core::Result<IMFMediaType> {
    let media_type = audio_type(subtype, rate, channels, bits)?;
    let block = channels * bits / 8;
    // SAFETY: tipo recién creado y sólo usado aquí.
    unsafe {
        media_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block)?;
        media_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, block * rate)?;
        media_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
    }
    Ok(media_type)
}

/// Muestra con una copia de `bytes`, con tiempo y duración en frames a `rate`.
fn make_sample(bytes: &[u8], start_frame: i64, frames: i64, rate: u32) -> windows::core::Result<IMFSample> {
    let len = u32::try_from(bytes.len()).map_err(|_| windows::core::Error::from_hresult(E_INVALIDARG_HRESULT))?;
    // SAFETY: el búfer mide `len` bytes y sólo se escribe entre `Lock` y `Unlock`.
    unsafe {
        let buffer = MFCreateMemoryBuffer(len)?;
        let mut data = std::ptr::null_mut();
        buffer.Lock(&mut data, None, None)?;
        if !data.is_null() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
        }
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(start_frame * HNS_PER_SECOND / i64::from(rate))?;
        sample.SetSampleDuration(frames * HNS_PER_SECOND / i64::from(rate))?;
        Ok(sample)
    }
}

const E_INVALIDARG_HRESULT: windows::core::HRESULT = windows::Win32::Foundation::E_INVALIDARG;

/// Una salida de un MFT síncrono que no reserva sus muestras; `None` si pide
/// más entrada.
fn pull(transform: &IMFTransform, capacity: u32) -> windows::core::Result<Option<Vec<u8>>> {
    // SAFETY: `ProcessOutput` recibe un arreglo de una estructura válida; las
    // interfaces que deja en ella se recuperan con `ManuallyDrop::take` para
    // liberarlas una vez. Lectura del búfer entre `Lock` y `Unlock`.
    unsafe {
        let sample = MFCreateSample()?;
        sample.AddBuffer(&MFCreateMemoryBuffer(capacity)?)?;
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(Some(sample)),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0;
        let result = transform.ProcessOutput(0, &mut buffers, &mut status);
        let sample = ManuallyDrop::take(&mut buffers[0].pSample);
        drop(ManuallyDrop::take(&mut buffers[0].pEvents));
        match result {
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            other => other?,
        }
        let Some(sample) = sample else { return Ok(None) };
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut data = std::ptr::null_mut();
        let mut len = 0;
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let bytes = if data.is_null() { Vec::new() } else { std::slice::from_raw_parts(data, len as usize).to_vec() };
        buffer.Unlock()?;
        Ok(Some(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: usize = 1024;

    fn tone(blocks: usize, rate: f32) -> Vec<Vec<f32>> {
        (0..blocks)
            .map(|b| {
                (0..BLOCK)
                    .flat_map(|i| {
                        let t = (b * BLOCK + i) as f32 / rate;
                        let s = (t * 440.0 * std::f32::consts::TAU).sin() * 0.5;
                        [s, s]
                    })
                    .collect()
            })
            .collect()
    }

    fn encode_all(encoder: &mut AacEncoder, blocks: &[Vec<f32>]) -> Vec<Vec<u8>> {
        blocks.iter().filter_map(|pcm| encoder.encode(pcm).unwrap().map(<[u8]>::to_vec)).collect()
    }

    #[test]
    fn encodes_one_packet_per_block_at_48_khz() {
        let mut encoder = AacEncoder::new(48_000, 48_000, 2, BLOCK as u32, 128_000).unwrap();
        let packets = encode_all(&mut encoder, &tone(100, 48_000.0));
        assert!(packets.len() >= 97, "sólo {} paquetes", packets.len());
        let average = packets.iter().map(Vec::len).sum::<usize>() / packets.len();
        // 128 kbps ≈ 341 bytes por paquete de 1024 frames.
        assert!((250..450).contains(&average), "{average} bytes por paquete");
        // Crudo, sin cabecera ADTS (0xFFF).
        assert!(packets.iter().all(|p| !(p[0] == 0xFF && p[1] & 0xF0 == 0xF0)));
    }

    #[test]
    fn resamples_to_44_1_khz() {
        let mut encoder = AacEncoder::new(48_000, 44_100, 2, BLOCK as u32, 128_000).unwrap();
        let packets = encode_all(&mut encoder, &tone(480, 48_000.0));
        // 480 bloques de 48 kHz ≈ 441 paquetes de 44,1 kHz (menos lo retenido).
        assert!((430..=441).contains(&packets.len()), "{} paquetes", packets.len());
    }

    #[test]
    fn reset_discards_what_was_retained() {
        let mut encoder = AacEncoder::new(48_000, 48_000, 2, BLOCK as u32, 128_000).unwrap();
        encode_all(&mut encoder, &tone(10, 48_000.0));
        encoder.reset();
        let packets = encode_all(&mut encoder, &tone(10, 48_000.0));
        assert!(packets.len() >= 8, "{} paquetes", packets.len());
    }

    #[test]
    fn rejects_unsupported_settings() {
        assert_eq!(AacEncoder::new(48_000, 32_000, 2, 1024, 128_000).err(), Some(PARAM_ERR));
        assert_eq!(AacEncoder::new(48_000, 48_000, 6, 1024, 128_000).err(), Some(PARAM_ERR));
        let mut encoder = AacEncoder::new(48_000, 48_000, 2, 1024, 128_000).unwrap();
        assert_eq!(encoder.encode(&[0.0; 10]).err(), Some(PARAM_ERR));
    }

    #[test]
    fn bitrate_snaps_to_the_closest_supported() {
        assert_eq!(closest_byte_rate(64_000), 12_000);
        assert_eq!(closest_byte_rate(160_000), 20_000);
        assert_eq!(closest_byte_rate(320_000), 24_000);
    }
}
