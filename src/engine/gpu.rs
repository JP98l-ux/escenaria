//! Estado de la GPU para la barra de estado: uso, dispositivo Direct3D, límites
//! que impone Windows (temperatura, bajo consumo) y qué parte del pipeline se
//! está haciendo de verdad en la GPU o, sin avisar, en la CPU.

use crate::config::EncoderKind;
use crate::i18n::tr;
use std::time::{Duration, Instant};

/// Estado del compositor de GPU.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Renderer {
    /// Todavía no se ha compuesto nada.
    #[default]
    Pending,
    /// Compone en la GPU con Direct3D 11 en este adaptador.
    Direct3D { name: String },
    /// No se pudo crear el dispositivo de GPU o compilar los shaders.
    Failed,
}

pub use platform::host::Thermal;

/// Codificador activo de un lienzo y si el codificador confirma que usa el chip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderStatus {
    pub canvas: crate::config::Canvas,
    pub kind: EncoderKind,
    /// `None`: el codificador no lo informa.
    pub hardware: Option<bool>,
    /// Para quién es, si no es el codificador del lienzo (p. ej. «Twitch 1280×720»).
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuStats {
    pub renderer: Renderer,
    /// Uso de la GPU en todo el sistema (%), como el Administrador de tareas.
    pub utilization: Option<f32>,
    /// Media de los últimos segundos: los avisos no saltan por un pico suelto.
    pub utilization_avg: Option<f32>,
    pub thermal: Thermal,
    pub low_power_mode: bool,
}

/// Lee el uso de GPU una vez por segundo como mucho.
#[derive(Default)]
pub(crate) struct GpuSampler {
    last: Option<Instant>,
    utilization: Option<f32>,
    avg: Option<f32>,
    thermal: Thermal,
    low_power_mode: bool,
}

impl GpuSampler {
    pub fn sample(&mut self, renderer: &Renderer) -> GpuStats {
        let now = Instant::now();
        if !self.last.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(900)) {
            self.last = Some(now);
            self.utilization = platform::host::gpu_utilization();
            self.avg = match (self.avg, self.utilization) {
                (Some(avg), Some(u)) => Some(avg + (u - avg) * 0.35),
                (_, u) => u,
            };
            (self.thermal, self.low_power_mode) = platform::host::power_state();
        }
        GpuStats {
            renderer: renderer.clone(),
            utilization: self.utilization,
            utilization_avg: self.avg,
            thermal: self.thermal,
            low_power_mode: self.low_power_mode,
        }
    }
}

// ---------- Diagnóstico ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Warn,
    Bad,
}

/// Arreglo que el panel puede aplicar con un botón.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fix {
    UseHardwareEncoder,
    OpenBatterySettings,
    OpenVideoSettings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    pub title: String,
    /// Por qué pasa.
    pub why: String,
    /// Qué hacer.
    pub fix: String,
    pub action: Option<Fix>,
}

/// Uso de GPU (media de unos segundos) a partir del que se avisa.
pub const BUSY_PERCENT: f32 = 90.;

/// Qué no va como debería, de más a menos grave. `configured` es el
/// codificador elegido en Ajustes (para avisar antes de emitir).
pub fn diagnose(
    gpu: &GpuStats,
    encoders: &[EncoderStatus],
    configured: EncoderKind,
    frames_lagged: u64,
) -> Vec<Finding> {
    let mut out = Vec::new();
    if gpu.renderer == Renderer::Failed {
        out.push(Finding {
            level: Level::Bad,
            title: tr("La composición no tiene GPU", "Compositing has no GPU").into(),
            why: tr(
                    "No se pudo crear el dispositivo Direct3D 11 del compositor: la escena no se compone y el preview, la emisión y la grabación se quedan sin imagen.",
                    "Could not create the compositor's Direct3D 11 device: the scene is not composited and the preview, stream and recording get no picture.",
                )
            
            .into(),
            fix: tr(
                    "Reinicia Escenaria y, si sigue igual, el equipo. Actualiza el controlador de la tarjeta gráfica; en una máquina virtual, activa la aceleración 3D.",
                    "Restart Escenaria and, if it persists, the computer. Update the graphics driver; in a virtual machine, turn on 3D acceleration.",
                )
            
            .into(),
            action: None,
        });
    }
    for e in encoders.iter().filter(|e| e.kind != EncoderKind::H264Software && e.hardware == Some(false)) {
        out.push(Finding {
            level: Level::Bad,
            title: trf!(
                "El codificador del lienzo {} va por CPU",
                "The {} canvas encoder is running on the CPU",
                e.canvas.label().to_lowercase()
            ),
            why: trf!(
                "Se pidió {} pero Windows informa de que no usa el codificador de la GPU: la CPU hace el trabajo.",
                "{} was requested but Windows reports it is not using the GPU's encoder: the CPU is doing the work.",
                e.kind.label()
            ),
            fix: tr(
                "Detén y vuelve a iniciar la emisión. Si se repite, cierra otras apps que codifiquen vídeo (videollamadas, otra app de streaming o grabación): la GPU admite pocas sesiones a la vez.",
                "Stop and restart the stream. If it happens again, close other apps that encode video (video calls, another streaming or recording app): the GPU only supports a few sessions at once.",
            )
            .into(),
            action: None,
        });
    }
    let software_live = encoders.iter().any(|e| e.kind == EncoderKind::H264Software);
    if software_live || (encoders.is_empty() && configured == EncoderKind::H264Software) {
        out.push(Finding {
            level: Level::Warn,
            title: tr("Codificación por software", "Software encoding").into(),
            why: trf!(
                "{} codifica en la CPU: más carga y más calor que el codificador por hardware, que deja la CPU libre.",
                "{} encodes on the CPU: more load and more heat than the hardware encoder, which leaves the CPU free.",
                EncoderKind::H264Software.label()
            ),
            fix: if software_live {
                tr(
                    "Cambia a H.264 por hardware; se aplicará en la próxima emisión.",
                    "Switch to hardware H.264; it will apply on the next stream.",
                )
                .into()
            } else {
                tr("Cambia a H.264 por hardware antes de emitir.", "Switch to hardware H.264 before going live.").into()
            },
            action: (configured == EncoderKind::H264Software).then_some(Fix::UseHardwareEncoder),
        });
    }
    if gpu.thermal >= Thermal::Serious {
        let critical = gpu.thermal == Thermal::Critical;
        out.push(Finding {
            level: if critical { Level::Bad } else { Level::Warn },
            title: tr("El equipo se está calentando", "The computer is heating up").into(),
            why: if critical {
                tr(
                    "Estado térmico crítico: Windows baja la frecuencia de la GPU y la CPU para enfriarse y pueden perderse frames.",
                    "Critical thermal state: Windows lowers the GPU and CPU clock speeds to cool down and frames may be dropped.",
                )
            } else {
                tr(
                    "Estado térmico alto: Windows baja la frecuencia de la GPU y la CPU para enfriarse y pueden perderse frames.",
                    "High thermal state: Windows lowers the GPU and CPU clock speeds to cool down and frames may be dropped.",
                )
            }
            .into(),
            fix: tr(
                "Deja espacio para la ventilación, cierra apps pesadas o baja los fps o la resolución.",
                "Leave room for ventilation, close heavy apps or lower the fps or resolution.",
            )
            .into(),
            action: Some(Fix::OpenVideoSettings),
        });
    }
    if gpu.low_power_mode {
        out.push(Finding {
            level: Level::Warn,
            title: tr("Ahorro de batería activado", "Battery saver is on")
            
            .into(),
            why: tr(
                    "Windows limita el rendimiento de la GPU y la CPU para ahorrar batería.",
                    "Windows limits GPU and CPU performance to save battery.",
                )
            
            .into(),
            fix: tr(
                    "Desactívalo en Configuración → Sistema → Energía y batería (o conecta el cargador).",
                    "Turn it off in Settings → System → Power & battery (or plug in the charger).",
                )
            
            .into(),
            action: Some(Fix::OpenBatterySettings),
        });
    }
    if let Some(avg) = gpu.utilization_avg.filter(|u| *u >= BUSY_PERCENT) {
        let lagged = if frames_lagged > 0 {
            trf!(
                " Ya se han perdido {frames_lagged} frames por retraso de renderizado.",
                " {frames_lagged} frames have already been dropped due to rendering lag."
            )
        } else {
            String::new()
        };
        out.push(Finding {
            level: Level::Warn,
            title: trf!("GPU casi al límite ({avg:.0} %)", "GPU almost maxed out ({avg:.0}%)"),
            why: trf!(
                "La GPU de todo el sistema está ocupada: la composición puede no llegar a tiempo a cada frame.{lagged}",
                "The system-wide GPU is busy: compositing may not make it in time for every frame.{lagged}"
            ),
            fix: tr(
                "Cierra apps que usen la GPU (juegos, vídeo en el navegador), quita fuentes de navegador o vídeo que no se vean, o baja los fps o la resolución.",
                "Close apps that use the GPU (games, video in the browser), remove browser or video sources that are not visible, or lower the fps or resolution.",
            )
            .into(),
            action: Some(Fix::OpenVideoSettings),
        });
    }
    out.sort_by(|a, b| b.level.cmp(&a.level));
    out
}

/// Nivel global (el del aviso más grave).
pub fn level(findings: &[Finding]) -> Level {
    findings.iter().map(|f| f.level).max().unwrap_or(Level::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Canvas;

    fn healthy() -> GpuStats {
        GpuStats {
            renderer: Renderer::Direct3D { name: "GeForce".into() },
            utilization: Some(30.),
            utilization_avg: Some(30.),
            ..GpuStats::default()
        }
    }

    #[test]
    fn todo_en_gpu_es_verde() {
        let enc = [EncoderStatus { canvas: Canvas::Main, kind: EncoderKind::H264Hardware, hardware: Some(true), detail: None }];
        assert!(diagnose(&healthy(), &enc, EncoderKind::H264Hardware, 0).is_empty());
        assert_eq!(level(&[]), Level::Ok);
    }

    #[test]
    fn codificador_que_cae_a_cpu_es_rojo() {
        let enc = [EncoderStatus { canvas: Canvas::Main, kind: EncoderKind::HevcHardware, hardware: Some(false), detail: None }];
        let f = diagnose(&healthy(), &enc, EncoderKind::HevcHardware, 0);
        assert_eq!(level(&f), Level::Bad);
        assert!(f[0].title.contains("CPU"));
    }

    #[test]
    fn software_avisa_antes_y_durante_la_emision() {
        let f = diagnose(&healthy(), &[], EncoderKind::H264Software, 0);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].action, Some(Fix::UseHardwareEncoder));
        let enc = [EncoderStatus { canvas: Canvas::Main, kind: EncoderKind::H264Software, hardware: Some(false), detail: None }];
        let f = diagnose(&healthy(), &enc, EncoderKind::H264Software, 0);
        assert_eq!(f.len(), 1, "el software elegido no es una caída a CPU");
        assert_eq!(level(&f), Level::Warn);
    }

    #[test]
    fn sin_gpu_y_gpu_saturada() {
        let mut gpu = healthy();
        gpu.renderer = Renderer::Failed;
        gpu.utilization_avg = Some(97.);
        gpu.low_power_mode = true;
        let f = diagnose(&gpu, &[], EncoderKind::H264Hardware, 12);
        assert_eq!(f.len(), 3);
        assert_eq!(f[0].level, Level::Bad, "lo más grave primero");
        assert!(f.iter().any(|f| f.why.contains("12 frames")));
    }

}
