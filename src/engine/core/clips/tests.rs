use super::*;
use crate::config::RecordQuality;
use std::time::{Duration, Instant};

fn config(dir: &std::path::Path) -> Config {
    let mut cfg = Config::default();
    cfg.audio.mic_enabled = false;
    cfg.audio.system_enabled = false;
    (cfg.video.width, cfg.video.height, cfg.video.fps) = (640, 360, 30);
    cfg.output.keyframe_interval_sec = 1;
    cfg.output.video_bitrate_kbps = 1000;
    cfg.output.record_dir = dir.to_str().unwrap().to_owned();
    cfg.clips.enabled = true;
    cfg
}

/// Codificadores abiertos: (principal, grabación).
fn encoders(engine: &Engine) -> (bool, bool) {
    let guard = engine.inner.session.lock();
    guard.as_ref().map_or((false, false), |s| (s.pipelines[0].is_some(), s.recording.is_some()))
}

fn wait_for_clip(engine: &Engine, seconds: u32) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while engine.clip_seconds().is_none_or(|ready| ready < seconds) {
        assert!(Instant::now() < deadline, "el búfer no se llena");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn clips_reuse_the_recording_encoder_and_cost_nothing_when_idle() {
    let files = tempfile::tempdir().unwrap();
    let cfg = config(files.path());
    let (engine, _preview) = Engine::new(&cfg);
    engine.sync_clips(&cfg).unwrap();
    assert_eq!(encoders(&engine), (false, false), "sin emitir ni grabar no se codifica nada");
    assert!(engine.save_clip(&cfg.output.record_dir).is_err());

    engine.start_record(&cfg).unwrap();
    engine.sync_clips(&cfg).unwrap();
    assert_eq!(encoders(&engine), (false, true), "ningún codificador de más");
    wait_for_clip(&engine, 1);
    let clip = engine.save_clip(&cfg.output.record_dir).unwrap().recv_blocking().unwrap().unwrap();
    assert!(clip.file_name().unwrap().to_string_lossy().starts_with("Clip "));
    // Para decodificarlo aparte: `ffmpeg -v error -i ARCHIVO -f null -`.
    if let Some(path) = std::env::var_os("ESCENARIA_MP4_OUT") {
        std::fs::copy(&clip, path).unwrap();
    }
    let bytes = std::fs::read(&clip).unwrap();
    // La grabación va en HEVC de serie.
    for tag in [b"ftyp", b"moov", b"hvcC"] {
        assert!(bytes.windows(4).any(|w| w == tag), "falta {}", String::from_utf8_lossy(tag));
    }

    engine.stop_record();
    engine.sync_clips(&cfg).unwrap();
    assert_eq!(encoders(&engine), (false, false), "al terminar se suelta el codificador");
    engine.shutdown();
    engine.wait_for_outputs();
}

#[test]
fn always_on_clips_follow_the_settings_and_yield_to_a_recording() {
    let files = tempfile::tempdir().unwrap();
    let mut cfg = config(files.path());
    cfg.clips.always = true;
    let (engine, _preview) = Engine::new(&cfg);
    engine.sync_clips(&cfg).unwrap();
    assert_eq!(encoders(&engine), (true, false));
    let hub = engine.hub(Canvas::Main).unwrap();
    engine.sync_clips(&cfg).unwrap();
    assert!(Arc::ptr_eq(&hub, &engine.hub(Canvas::Main).unwrap()), "sin cambios sigue el mismo");

    // Los clips no impiden cambiar el vídeo, y el codificador lo sigue.
    (cfg.video.width, cfg.video.height) = (320, 180);
    engine.set_video(&cfg.video);
    engine.sync_clips(&cfg).unwrap();
    let width = engine.inner.session.lock().as_ref().unwrap().pipelines[0].as_ref().unwrap().info.width;
    assert_eq!(width, 320);

    // Una grabación con su propio codificador basta para los dos.
    engine.start_record(&cfg).unwrap();
    engine.sync_clips(&cfg).unwrap();
    assert_eq!(encoders(&engine), (false, true));
    // Y si reutiliza el de la emisión, usa los ajustes de ahora.
    engine.stop_record();
    engine.sync_clips(&cfg).unwrap();
    cfg.output.video_bitrate_kbps = 700;
    cfg.output.record_quality = RecordQuality::SameAsStream;
    engine.start_record(&cfg).unwrap();
    let kbps = engine.inner.session.lock().as_ref().unwrap().pipelines[0].as_ref().unwrap().info.video_kbps;
    assert_eq!(kbps, 700);
    engine.stop_record();

    cfg.clips.enabled = false;
    engine.sync_clips(&cfg).unwrap();
    assert!(engine.inner.session.lock().is_none(), "desactivados no dejan nada en marcha");
    engine.shutdown();
    engine.wait_for_outputs();
}
