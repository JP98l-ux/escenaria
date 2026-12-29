pub mod audio;
pub mod browser;
pub mod browser_page;
pub mod capture;
pub mod compositor;
pub mod core;
pub mod devices;
pub mod enhanced;
pub mod flv;
pub mod gpu;
pub mod media;
pub mod monitor;
pub mod music;
pub mod noise;
pub mod output;
pub mod recorder;
pub mod replay;
pub mod rtmp;
pub mod sys;
mod system_audio;
pub mod system_plan;
pub mod video_encoder;
pub mod voice;

pub use self::core::{DestStats, Engine, FrameHealth, Stats};
pub use self::output::DestState;

use self::audio::AudioInput;
use self::capture::{CaptureKey, FrameSlot};
use crate::config::VideoSettings;
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(super) fn frame_timings_enabled() -> bool {
    std::env::var_os("ESCENARIA_FRAME_TIMINGS").is_some_and(|v| v == "1")
}

/// Arranca la captura de vídeo para `key`. La sesión se detiene al soltar el valor devuelto.
/// `control` sólo se usa con vídeos: su audio y si se repite. `consuming` indica
/// si alguien usa los frames (las páginas web no se capturan si no).
pub fn start_capture(
    key: &CaptureKey,
    slot: Arc<FrameSlot>,
    video: &VideoSettings,
    control: Option<Arc<media::VideoControl>>,
    consuming: &Arc<AtomicBool>,
) -> Arc<dyn Any + Send + Sync> {
    use devices::{AvCapture, ScreenCapture, ScreenTarget};
    match key {
        CaptureKey::Display { display, cursor } => {
            let target = ScreenTarget::Display { display: display.clone(), cursor: *cursor };
            Arc::new(ScreenCapture::start(target, Some(slot), None, video, Some(consuming.clone())))
        }
        CaptureKey::Window(window) => {
            let target = ScreenTarget::Window(window.clone());
            Arc::new(ScreenCapture::start(target, Some(slot), None, video, Some(consuming.clone())))
        }
        CaptureKey::Camera(device) => {
            Arc::new(AvCapture::camera(device, slot, (video.height.min(video.width), video.fps), consuming.clone()))
        }
        CaptureKey::Video(path) => {
            Arc::new(media::VideoPlayer::start(path, slot, control.unwrap_or_default(), consuming.clone(), video.fps))
        }
        CaptureKey::Browser(source) => Arc::new(browser::BrowserCapture::start(source, slot, consuming.clone())),
    }
}

/// Baja al mínimo el ritmo de una captura de pantalla o ventana abierta que no
/// se ve (o lo restaura). Las demás siguen igual.
pub fn set_capture_standby(session: &(dyn Any + Send + Sync), standby: bool) {
    if let Some(capture) = session.downcast_ref::<devices::ScreenCapture>() {
        capture.set_standby(standby);
    }
}

pub fn start_mic(device: Option<&str>, input: Arc<AudioInput>) -> Option<Arc<dyn Any + Send + Sync>> {
    Some(Arc::new(devices::AvCapture::microphone(device, input)))
}

/// Audio del sistema hacia `mixer.system` o, si sólo se captan unos programas,
/// hacia `mixer.apps`. La música separada (ver `music`) va a `mixer.music`.
pub fn start_system_audio(mixer: &audio::Mixer, plan: &Arc<system_plan::SystemPlan>) -> Option<Arc<dyn Any + Send + Sync>> {
    let inputs = system_audio::Inputs {
        system: mixer.system.clone(),
        music: mixer.music.clone(),
        apps: mixer.apps.clone(),
    };
    Some(Arc::new(system_audio::SystemAudio::start(inputs, plan.clone())))
}
