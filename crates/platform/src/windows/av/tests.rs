use super::*;
use crate::windows::cm::{SampleBufferExt, seconds};
use crate::windows::com::Com;

const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;
const FPS: u32 = 30;
const RATE: u32 = 48_000;
/// Luma del cuadrante superior izquierdo (el resto, negro).
const BRIGHT: u8 = 235;
const DARK: u8 = 16;

/// MP4 de `secs` segundos (H.264 + AAC) con el SinkWriter de Media Foundation.
fn write_mp4(path: &std::path::Path, secs: u32) {
    let _com = Com::init();
    let _runtime = Runtime::start().unwrap();
    // SAFETY: objetos COM de este hilo; muestras recién creadas.
    unsafe {
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path.to_str().unwrap()), None, None).unwrap();
        let video_out = video_type(&MFVideoFormat_H264);
        video_out.SetUINT32(&MF_MT_AVG_BITRATE, 1_000_000).unwrap();
        let video = writer.AddStream(&video_out).unwrap();
        writer.SetInputMediaType(video, &video_type(&MFVideoFormat_NV12), None).unwrap();
        let audio_out = audio_type(&MFAudioFormat_AAC, 16);
        audio_out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 16_000).unwrap();
        let audio = writer.AddStream(&audio_out).unwrap();
        let audio_in = audio_type(&MFAudioFormat_PCM, 16);
        audio_in.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4).unwrap();
        audio_in.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * 4).unwrap();
        writer.SetInputMediaType(audio, &audio_in, None).unwrap();
        writer.BeginWriting().unwrap();

        let mut frame = vec![DARK; (WIDTH * HEIGHT) as usize];
        for y in 0..HEIGHT / 2 {
            frame[(y * WIDTH) as usize..][..(WIDTH / 2) as usize].fill(BRIGHT);
        }
        frame.extend(std::iter::repeat_n(128u8, (WIDTH * HEIGHT / 2) as usize));
        let frame_hns = 10_000_000 / i64::from(FPS);
        for i in 0..i64::from(secs * FPS) {
            writer.WriteSample(video, &sample(&frame, i * frame_hns, frame_hns)).unwrap();
        }
        // Bloques de 100 ms de un tono de 440 Hz.
        let block = RATE / 10;
        for b in 0..secs * 10 {
            let pcm: Vec<u8> = (0..block)
                .flat_map(|i| {
                    let t = f64::from(b * block + i) / f64::from(RATE);
                    let s = ((t * 440.0 * std::f64::consts::TAU).sin() * 8_000.0) as i16;
                    [s.to_ne_bytes(), s.to_ne_bytes()].concat()
                })
                .collect();
            writer.WriteSample(audio, &sample(&pcm, i64::from(b) * 1_000_000, 1_000_000)).unwrap();
        }
        writer.Finalize().unwrap();
    }
}

fn video_type(subtype: &GUID) -> IMFMediaType {
    // SAFETY: tipo recién creado.
    unsafe {
        let t = MFCreateMediaType().unwrap();
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
        t.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
        t.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(WIDTH) << 32) | u64::from(HEIGHT)).unwrap();
        t.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(FPS) << 32) | 1).unwrap();
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1).unwrap();
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).unwrap();
        t
    }
}

fn audio_type(subtype: &GUID, bits: u32) -> IMFMediaType {
    // SAFETY: tipo recién creado.
    unsafe {
        let t = MFCreateMediaType().unwrap();
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).unwrap();
        t.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE).unwrap();
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).unwrap();
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, bits).unwrap();
        t
    }
}

fn sample(bytes: &[u8], time: i64, duration: i64) -> IMFSample {
    // SAFETY: el búfer mide lo que se copia y sólo se escribe entre `Lock` y `Unlock`.
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes.len() as u32).unwrap();
        let mut data = std::ptr::null_mut();
        buffer.Lock(&mut data, None, None).unwrap();
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
        buffer.Unlock().unwrap();
        buffer.SetCurrentLength(bytes.len() as u32).unwrap();
        let sample = MFCreateSample().unwrap();
        sample.AddBuffer(&buffer).unwrap();
        sample.SetSampleTime(time).unwrap();
        sample.SetSampleDuration(duration).unwrap();
        sample
    }
}

/// Archivo de prueba propio de cada test (se borra al final).
struct TempMp4(std::path::PathBuf);

impl TempMp4 {
    fn new(name: &str, secs: u32) -> Self {
        let path = std::env::temp_dir().join(format!("escenaria-av-{}-{name}.mp4", std::process::id()));
        write_mp4(&path, secs);
        Self(path)
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TempMp4 {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn luma(image: &crate::windows::cv::PixelBuffer, x: usize, y: usize) -> u8 {
    image.lock_read().unwrap().plane(0).unwrap().row(y, x + 1)[x]
}

#[test]
fn reads_video_and_audio_of_a_file() {
    let file = TempMp4::new("read", 2);
    let asset = Asset::open(file.path());
    assert!((asset.duration_secs() - 2.0).abs() < 0.15, "duración {}", asset.duration_secs());
    assert!(asset.has_audio());
    let reader = asset.reader(Duration::ZERO, true, RATE, 2).unwrap();
    assert!(reader.has_video() && reader.has_audio());

    let frames: Vec<_> = std::iter::from_fn(|| reader.next_video()).collect();
    assert!(frames.len() >= 58, "{} fotogramas", frames.len());
    assert!(frames.windows(2).all(|w| w[0].pts() < w[1].pts()));
    let image = frames[10].image().unwrap();
    assert_eq!((image.width(), image.height()), (WIDTH as usize, HEIGHT as usize));
    assert_eq!(image.pixel_format(), format::NV12_VIDEO_RANGE);
    assert!(luma(&image, 10, 10).abs_diff(BRIGHT) < 24, "arriba a la izquierda: {}", luma(&image, 10, 10));
    assert!(luma(&image, 300, 220).abs_diff(DARK) < 24, "abajo a la derecha: {}", luma(&image, 300, 220));

    let mut audio_frames = 0;
    let mut pcm = Vec::new();
    while let Some(block) = reader.next_audio() {
        assert!(block.copy_f32(&mut pcm));
        assert_eq!(pcm.len(), block.sample_count() * 2);
        audio_frames += block.sample_count();
    }
    assert!((audio_frames as i64 - 2 * i64::from(RATE)).abs() < 4_096, "{audio_frames} fotogramas de audio");
    assert_eq!(reader.finish(), None);
}

#[test]
fn seeks_and_reads_audio_without_video() {
    let file = TempMp4::new("seek", 2);
    let reader = Asset::open(file.path()).reader(Duration::from_secs(1), false, 44_100, 1).unwrap();
    assert!(!reader.has_video() && reader.next_video().is_none());
    let first = reader.next_audio().unwrap();
    let at = seconds(first.pts());
    assert!((0.85..1.05).contains(&at), "empieza en {at} s");
    // Convertido a 44,1 kHz mono: ~1 s restante.
    let mut frames = first.sample_count();
    while let Some(block) = reader.next_audio() {
        frames += block.sample_count();
    }
    assert!((30_000..60_000).contains(&frames), "{frames} fotogramas");
}

#[test]
fn reports_display_size_and_missing_files() {
    let file = TempMp4::new("size", 1);
    assert_eq!(video_display_size(file.path()), Some((WIDTH as f32, HEIGHT as f32)));
    let missing = Asset::open("C:/no/existe.mp4");
    assert!(missing.duration_secs().is_nan());
    assert!(missing.reader(Duration::ZERO, true, RATE, 2).is_err());
    assert_eq!(video_display_size("C:/no/existe.mp4"), None);
}

#[test]
fn rotates_planes_clockwise() {
    // 3×2 de elementos de 1 byte: 1 2 3 / 4 5 6.
    let data = [1, 2, 3, 4, 5, 6];
    let src = PlaneRef { data: &data, stride: 3, size: (3, 2), elem: 1 };
    let rotate = |turns, stride: usize, rows: usize| {
        let mut out = vec![0; stride * rows];
        assert!(rotate_plane(&src, turns, &mut out, stride));
        out
    };
    assert_eq!(rotate(0, 3, 2), [1, 2, 3, 4, 5, 6]);
    assert_eq!(rotate(1, 2, 3), [4, 1, 5, 2, 6, 3]);
    assert_eq!(rotate(2, 3, 2), [6, 5, 4, 3, 2, 1]);
    assert_eq!(rotate(3, 2, 3), [3, 6, 2, 5, 1, 4]);
    // Elementos de 2 bytes (pares Cb/Cr) se mueven juntos.
    let pairs = [1, 2, 3, 4];
    let src = PlaneRef { data: &pairs, stride: 4, size: (2, 1), elem: 2 };
    let mut out = [0; 4];
    assert!(rotate_plane(&src, 1, &mut out, 2));
    assert_eq!(out, [1, 2, 3, 4]);
    assert!(!rotate_plane(&src, 1, &mut [0; 3], 2));
}
