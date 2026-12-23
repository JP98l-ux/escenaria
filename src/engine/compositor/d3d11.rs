// Backend de render con Direct3D 11. Se incluye en `compositor.rs` con
// `include!` para compartir sus tipos privados.
//
// A tener en cuenta:
// - los buffers viven en la CPU (`platform::cv`): las fuentes se suben a
//   texturas en cada frame y la salida se lee de vuelta;
// - el preview es BGRA (lo pinta GPUI como imagen), no NV12;
// - el filtro Lanczos del shader cubre
//   reducciones de hasta 2×.

use platform::d3d11::{Device as D3dDevice, Draw, Format as TexFormat, UNIFORM_WORDS};

const SHADERS: &str = r#"
cbuffer Uniforms : register(b0) {
    float4 rect;   // esquinas en clip space: x0, y0 (arriba-izq), x1, y1 (abajo-der)
    float4 color;  // color sólido (modo 0)
    float4 decode; // y_offset, y_scale, c_scale, opacidad
    float4 region; // parte visible de la textura (recorte): u0, v0, u1, v1
    int4 modes;    // origen (0 color, 1 BGRA, 2 NV12), color origen (bit0 = BT.709, bit1 = Display P3),
                   // plano destino (0 = BGRA, 1 = Y, 2 = CbCr), flags destino (bit0 = 709, bit1 = rango vídeo)
    float4 shape;  // forma en px de destino: ancho, alto, radio de las esquinas, grosor del borde
    float4 quad;   // quad en px de destino: ancho, alto; sombra: desenfoque (px), opacidad
    float4 border; // color del borde (rgb)
    int4 fx;       // x: recortar a la forma, y: sin uso, z: capa de sombra; w: hay recorte de UV
};

Texture2D tex0 : register(t0);
Texture2D tex1 : register(t1);
SamplerState smp : register(s0);

struct VertexOut {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
    float2 local : TEXCOORD1; // 0..1 dentro del quad
};

VertexOut vs_main(uint vid : SV_VertexID) {
    static const float2 unit[6] = {
        float2(0, 0), float2(1, 0), float2(0, 1),
        float2(1, 0), float2(1, 1), float2(0, 1),
    };
    float2 p = unit[vid];
    VertexOut o;
    o.position = float4(lerp(rect.x, rect.z, p.x), lerp(rect.y, rect.w, p.y), 0.0, 1.0);
    o.uv = lerp(region.xy, region.zw, p);
    o.local = p;
    return o;
}

float2 texture_size(Texture2D t) {
    uint w, h;
    t.GetDimensions(w, h);
    return float2(w, h);
}

// Mantiene la muestra dentro del recorte.
float2 inside(float2 uv, float2 size) {
    if (fx.w == 0) return uv;
    float2 half_texel = 0.5 / size;
    float2 mid = (region.xy + region.zw) * 0.5;
    float2 lo = min(region.xy + half_texel, mid);
    float2 hi = max(region.zw - half_texel, mid);
    return clamp(uv, lo, hi);
}

// Lanczos-2 separable para reducciones >1,25×.
float4 sample_filtered(Texture2D t, float2 uv) {
    float2 size = texture_size(t);
    float2 dst_step = (region.zw - region.xy) / max(quad.xy, float2(1.0, 1.0));
    float2 scale = dst_step * size;
    if (max(scale.x, scale.y) <= 1.25) {
        return t.SampleLevel(smp, inside(uv, size), 0);
    }
    static const float off[4] = { -1.25, -0.4167, 0.4167, 1.25 };
    static const float w[4] = { -0.0704, 0.5704, 0.5704, -0.0704 };
    float4 sum = float4(0.0, 0.0, 0.0, 0.0);
    for (int j = 0; j < 4; j++) {
        float4 row = float4(0.0, 0.0, 0.0, 0.0);
        for (int i = 0; i < 4; i++) {
            float2 p = inside(uv + float2(off[i], off[j]) * dst_step, size);
            row += t.SampleLevel(smp, p, 0) * w[i];
        }
        sum += row * w[j];
    }
    return sum;
}

float4 sample_bgra(Texture2D t, float2 uv) {
    float4 sum = saturate(sample_filtered(t, uv));
    sum.rgb = min(sum.rgb, sum.aaa);
    return sum;
}

float rounded_box(float2 p, float2 half_size, float r) {
    r = clamp(r, 0.0, min(half_size.x, half_size.y));
    float2 q = abs(p) - half_size + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

float3 srgb_to_linear(float3 c) {
    return c <= 0.04045 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4);
}

float3 linear_to_srgb(float3 c) {
    c = saturate(c);
    return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1.0 / 2.4) - 0.055;
}

float3 p3_to_srgb(float3 c) {
    float3 lin = srgb_to_linear(saturate(c));
    float3 o = float3(
         1.2249401 * lin.r - 0.2249401 * lin.g,
        -0.0420569 * lin.r + 1.0420569 * lin.g,
        -0.0196376 * lin.r - 0.0786361 * lin.g + 1.0982737 * lin.b
    );
    return linear_to_srgb(o);
}

float4 to_target(float3 rgb, float alpha) {
    if (modes.z == 0) return float4(rgb, alpha); // BGRA premultiplicado
    bool bt709 = (modes.w & 1) != 0;
    bool video_range = (modes.w & 2) != 0;
    float3 k = bt709 ? float3(0.2126, 0.7152, 0.0722) : float3(0.299, 0.587, 0.114);
    float luma = dot(k, rgb);
    if (modes.z == 1) {
        float value = video_range ? (16.0 / 255.0) * alpha + luma * (219.0 / 255.0) : luma;
        return float4(value, 0.0, 0.0, alpha);
    }
    float cb = (rgb.b - luma) / (bt709 ? 1.8556 : 1.772);
    float cr = (rgb.r - luma) / (bt709 ? 1.5748 : 1.402);
    float scale = video_range ? 224.0 / 255.0 : 1.0;
    float center = video_range ? 128.0 / 255.0 : 0.5;
    return float4(center * alpha + cb * scale, center * alpha + cr * scale, 0.0, alpha);
}

float4 ps_main(VertexOut i) : SV_Target {
    float opacity = decode.w;

    if (fx.z == 1) {
        float2 p = (i.local - 0.5) * quad.xy;
        float d = rounded_box(p, shape.xy * 0.5, shape.z);
        float blur = max(quad.z, 0.5);
        float a = 1.0 - smoothstep(-blur, blur, d);
        a *= quad.w * opacity;
        return to_target(float3(0.0, 0.0, 0.0), a);
    }

    float3 rgb;
    float alpha;
    if (modes.x == 0) {
        rgb = color.rgb * opacity;
        alpha = opacity;
    } else if (modes.x == 1) {
        float4 c = sample_bgra(tex0, i.uv);
        if ((modes.y & 2) != 0 && c.a > 0.0001) {
            c.rgb = p3_to_srgb(c.rgb / c.a) * c.a;
        }
        rgb = c.rgb * opacity;
        alpha = c.a * opacity;
    } else {
        float y = (saturate(sample_filtered(tex0, i.uv).r) - decode.x) * decode.y;
        float c_center = (decode.x > 0.0) ? (128.0 / 255.0) : 0.5;
        float2 c = (saturate(sample_filtered(tex1, i.uv).rg) - c_center) * decode.z;
        float3 v;
        if ((modes.y & 1) != 0) {
            v = float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x);
        } else {
            v = float3(y + 1.402 * c.y, y - 0.3441 * c.x - 0.7141 * c.y, y + 1.772 * c.x);
        }
        if ((modes.y & 2) != 0) {
            v = p3_to_srgb(v);
        }
        rgb = saturate(v) * opacity;
        alpha = opacity;
    }

    if (fx.x == 1) {
        float2 p = (i.local - 0.5) * quad.xy;
        float d = rounded_box(p, shape.xy * 0.5, shape.z);
        float outer = saturate(0.5 - d);
        float bw = shape.w;
        if (bw > 0.0) {
            float inner = saturate(0.5 - (d + bw));
            float ring = outer - inner;
            rgb = rgb * inner + border.rgb * ring * opacity;
            alpha = alpha * inner + ring * opacity;
        } else {
            rgb *= outer;
            alpha *= outer;
        }
    }
    return to_target(rgb, alpha);
}
"#;

/// Plano de destino (`modes.z` del shader).
const PLANE_BGRA: i32 = 0;
const PLANE_Y: i32 = 1;
const PLANE_CBCR: i32 = 2;

#[derive(Clone, Copy)]
struct Uniforms {
    rect: [f32; 4],
    color: [f32; 4],
    decode: [f32; 4],
    region: [f32; 4],
    modes: [i32; 4],
    shape: [f32; 4],
    quad: [f32; 4],
    border: [f32; 4],
    fx: [i32; 4],
}

impl Uniforms {
    fn set_nv12(&mut self, bt601: bool, video_range: bool, p3: bool) {
        self.modes[0] = 2;
        self.modes[1] = i32::from(!bt601) | (i32::from(p3) << 1);
        if video_range {
            self.decode[0] = 16.0 / 255.0;
            self.decode[1] = 255.0 / 219.0;
            self.decode[2] = 255.0 / 224.0;
        }
    }

    /// En el orden del `cbuffer`.
    fn words(&self) -> [u32; UNIFORM_WORDS] {
        let floats = |v: [f32; 4]| v.map(f32::to_bits);
        let ints = |v: [i32; 4]| v.map(|i| i as u32);
        let parts = [
            floats(self.rect),
            floats(self.color),
            floats(self.decode),
            floats(self.region),
            ints(self.modes),
            floats(self.shape),
            floats(self.quad),
            floats(self.border),
            ints(self.fx),
        ];
        let mut words = [0u32; UNIFORM_WORDS];
        for (chunk, part) in words.chunks_exact_mut(4).zip(parts) {
            chunk.copy_from_slice(&part);
        }
        words
    }
}

type Texture = platform::d3d11::Texture;

/// Recursos de GPU que comparten los dos lienzos (ver `Compositor::new`).
#[derive(Clone)]
pub struct GpuResources(D3dDevice);

impl GpuResources {
    pub fn prepare() -> Option<Self> {
        let start = std::time::Instant::now();
        match D3dDevice::new(SHADERS) {
            Ok(device) => {
                if super::frame_timings_enabled() {
                    log::info!("Preparación Direct3D: {:.2} ms", start.elapsed().as_secs_f64() * 1000.0);
                }
                Some(Self(device))
            }
            Err(e) => {
                log::warn!("Direct3D 11: {e}");
                None
            }
        }
    }
}

/// Estado de Direct3D de un compositor.
struct Gpu {
    device: D3dDevice,
    /// Texturas libres para subir frames y como destino, con el último frame en
    /// que se usaron, y las que usa el frame en curso (vuelven a libres al terminarlo).
    free: Vec<(bool, Texture, u64)>,
    in_use: Vec<(bool, Texture)>,
    /// Texturas compartidas de la captura de pantalla ya abiertas en este
    /// dispositivo, por id, con el último frame en que se usaron.
    shared: HashMap<u64, (Texture, u64)>,
    frame: u64,
    warned_format: bool,
    warned_shared: bool,
    /// Destinos NV12 compartidos de la salida de programa: el codificador los
    /// abre sin que el frame pase por la CPU. Uno vuelve a usarse cuando nadie
    /// retiene ya su frame.
    outputs: Vec<platform::d3d11::SharedNv12>,
    /// `false` si se pidió la salida por la CPU o la GPU no deja compartir NV12.
    shared_output: bool,
    /// Frames de la GPU que lee el render en curso y, por señal de la fence,
    /// los de renders que la GPU aún no terminó: retenerlos impide que quien
    /// los escribió (la captura) reutilice su textura mientras se lee.
    inputs: Vec<PixelBuffer>,
    in_flight: std::collections::VecDeque<(u64, Vec<PixelBuffer>)>,
    /// Copias del preview camino de la CPU y el último leído, por si el
    /// siguiente aún no ha llegado.
    readback: platform::d3d11::Readback,
    last_preview: Option<PixelBuffer>,
    warned_ready: bool,
}

/// El preview se lee sin esperar a la GPU (con un frame de retraso). En los
/// tests se espera, para comparar cada render con lo esperado.
const DEFERRED_PREVIEW: bool = !cfg!(test);

/// Una textura compartida que lleva tantos frames sin usarse se suelta (su
/// captura se cerró o cambió de tamaño).
const SHARED_IDLE_FRAMES: u64 = 120;
/// Ídem las propias. Menos, porque volver a crearlas es barato y al cambiar de
/// tamaño la ventana hay unas por cada píxel.
const FREE_IDLE_FRAMES: u64 = 60;
/// Destinos de salida en la GPU a la vez: los retienen las colas de los
/// codificadores y el motor. Si se agotan, ese frame sale por la CPU.
const MAX_SHARED_OUTPUTS: usize = 16;

impl Gpu {
    fn new(resources: GpuResources) -> Self {
        Self {
            device: resources.0,
            free: Vec::new(),
            in_use: Vec::new(),
            shared: HashMap::new(),
            frame: 0,
            warned_format: false,
            warned_shared: false,
            outputs: Vec::new(),
            shared_output: platform::mf::gpu_frames_enabled(),
            inputs: Vec::new(),
            in_flight: std::collections::VecDeque::new(),
            readback: platform::d3d11::Readback::default(),
            last_preview: None,
            warned_ready: false,
        }
    }

    /// Un frame de otro dispositivo para leer en este render: la GPU esperará
    /// a que esté terminado y el frame queda retenido hasta que se lea.
    fn use_input(&mut self, frame: &PixelBuffer) -> bool {
        if !self.device.wait_ready(frame) {
            if !self.warned_ready {
                self.warned_ready = true;
                log::warn!("No se pudo esperar en la GPU a un frame compartido: se omite");
            }
            return false;
        }
        self.inputs.push(frame.clone());
        true
    }

    /// Suelta los frames de entrada de los renders que la GPU ya terminó.
    fn release_finished_inputs(&mut self) {
        if !self.inputs.is_empty() {
            match self.device.signal() {
                Some(ready) => self.in_flight.push_back((ready.value(), std::mem::take(&mut self.inputs))),
                // Sin fences, la salida y el preview esperan en la CPU a la GPU: ya terminó.
                None => self.inputs.clear(),
            }
        }
        let done = self.device.completed().unwrap_or(u64::MAX);
        while self.in_flight.front().is_some_and(|(value, _)| *value <= done) {
            self.in_flight.pop_front();
        }
    }

    /// Destino de salida libre de `width`×`height` (lados pares) y el frame que
    /// lo retiene desde ya, o `None` si la salida va por la CPU o no queda ninguno.
    fn output_target(&mut self, width: usize, height: usize) -> Option<([Texture; 2], PixelBuffer)> {
        if !self.shared_output || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return None;
        }
        let size_of = |t: &platform::d3d11::SharedNv12| (t.planes()[0].width, t.planes()[0].height);
        // Los de otro tamaño se sueltan en cuanto nadie retiene su frame.
        self.outputs.retain(|t| !t.is_free() || size_of(t) == (width, height));
        let ix = match self.outputs.iter().position(|t| t.is_free() && size_of(t) == (width, height)) {
            Some(ix) => ix,
            None if self.outputs.len() >= MAX_SHARED_OUTPUTS => return None,
            None => match self.device.shared_nv12(width, height) {
                Some(target) => {
                    self.outputs.push(target);
                    self.outputs.len() - 1
                }
                None => {
                    self.shared_output = false;
                    log::warn!("La GPU no deja compartir la salida NV12 con el codificador: sale por la CPU");
                    return None;
                }
            },
        };
        let target = &self.outputs[ix];
        Some((target.planes().clone(), target.frame()?))
    }

    /// Planos de una salida NV12 en la GPU (propia o, si no, abierta de otro dispositivo).
    fn shared_nv12(&mut self, surface: &platform::cv::SharedSurface) -> Option<[Texture; 2]> {
        if let Some(target) = self.outputs.iter().find(|t| t.id() == surface.id()) {
            return Some(target.planes().clone());
        }
        let planes = self.device.open_shared_nv12(surface);
        if planes.is_none() && !self.warned_shared {
            self.warned_shared = true;
            log::warn!("No se pudo abrir una salida NV12 compartida en la GPU del compositor");
        }
        planes
    }

    fn renderer(&self) -> super::gpu::Renderer {
        super::gpu::Renderer::Direct3D { name: self.device.adapter_name().to_string() }
    }

    fn release_unused(&mut self) {
        // Sin renders en marcha, se espera a la GPU para soltar ya sus entradas.
        let _ = self.device.finish_shared();
        self.inputs.clear();
        self.in_flight.clear();
        self.readback = platform::d3d11::Readback::default();
        self.last_preview = None;
        self.free.clear();
        self.in_use.clear();
        self.shared.clear();
        self.outputs.clear();
        self.device.release_unused();
    }

    /// Textura de `format` y tamaño para este frame (reutiliza una libre).
    fn texture(&mut self, format: TexFormat, width: usize, height: usize, target: bool) -> Option<Texture> {
        let fits = |(t, tex, _): &(bool, Texture, u64)| *t == target && tex.format == format && (tex.width, tex.height) == (width, height);
        let texture = match self.free.iter().position(fits) {
            Some(ix) => self.free.swap_remove(ix).1,
            None => self.device.texture(format, width, height, target)?,
        };
        self.in_use.push((target, texture.clone()));
        Some(texture)
    }

    /// Sube un plano de un buffer de la CPU a una textura de este frame.
    fn upload(&mut self, buffer: &PixelBuffer, plane: usize, format: TexFormat) -> Option<Texture> {
        let lock = buffer.lock_read()?;
        let plane = lock.plane(plane)?;
        let texture = self.texture(format, plane.width, plane.height, false)?;
        self.device.upload(&texture, plane.data, plane.stride).then_some(texture)
    }

    /// La imagen de un frame que vive en la GPU (captura de pantalla), sin copiarla.
    fn shared(&mut self, surface: &platform::cv::SharedSurface) -> Option<Texture> {
        let frame = self.frame;
        if let Some((texture, used)) = self.shared.get_mut(&surface.id()) {
            *used = frame;
            return Some(texture.clone());
        }
        let Some(texture) = self.device.open_shared(surface) else {
            if !self.warned_shared {
                self.warned_shared = true;
                log::warn!("No se pudo abrir la captura de pantalla compartida en la GPU del compositor");
            }
            return None;
        };
        self.shared.insert(surface.id(), (texture.clone(), frame));
        Some(texture)
    }

    /// Las texturas de este frame quedan libres para el siguiente.
    fn end_frame(&mut self) {
        self.release_finished_inputs();
        self.frame += 1;
        let frame = self.frame;
        self.free.extend(self.in_use.drain(..).map(|(target, texture)| (target, texture, frame)));
        self.free.retain(|(.., used)| frame - *used <= FREE_IDLE_FRAMES);
        self.device.end_frame();
        self.shared.retain(|_, (_, used)| frame - *used <= SHARED_IDLE_FRAMES);
    }
}

/// Resultado de un render en la GPU: planos NV12 (programa) o BGRA (preview).
enum Planes {
    Nv12([Texture; 2]),
    /// NV12 en un destino compartido con el codificador, con el frame que lo representa.
    Shared([Texture; 2], PixelBuffer),
    Bgra(Texture),
}

/// Render ya terminado (Direct3D lo hace al momento).
pub struct PendingRender {
    buffer: PixelBuffer,
    preview: Option<PixelBuffer>,
}

impl Compositor {
    /// La GPU se perdió (p. ej. el driver se reinició): hacen falta un
    /// compositor y unos `GpuResources` nuevos.
    pub fn is_gpu_lost(&self) -> bool {
        self.gpu.device.is_lost()
    }

    /// Renderiza las capas en `target`: la salida de programa (NV12 rango
    /// vídeo BT.709, para el codificador) o el preview (BGRA).
    pub fn render(&mut self, layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        self.render_frame(layers, target, None).map(|(frame, _)| frame)
    }

    pub fn render_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let pending = self.submit_frame(layers, target, preview_size)?;
        self.complete_render(pending)
    }

    pub fn submit_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let result = self.encode_output(layers, target).and_then(|planes| self.finish_frame(planes, target, preview_size));
        self.gpu.end_frame();
        result
    }

    /// Las dos escenas del fundido se renderizan como programa y se mezclan.
    pub fn submit_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let result = (|| {
            let format = Target::Program.format();
            let first_planes = self.encode_nv12(first)?;
            let second_planes = match second {
                Some(layers) => Some(self.encode_nv12(layers)?),
                None => None,
            };
            let mut layers = arrayvec::ArrayVec::<Layer, 2>::new();
            let first_opacity = if second_planes.is_some() { 1.0 } else { opacity };
            layers.push(self.full_canvas_layer(LayerContent::Rendered(first_planes, format), first_opacity));
            if let Some(planes) = second_planes {
                layers.push(self.full_canvas_layer(LayerContent::Rendered(planes, format), opacity));
            }
            let planes = self.encode_output(&layers, target)?;
            self.finish_frame(planes, target, preview_size)
        })();
        self.gpu.end_frame();
        result
    }

    pub fn complete_render(&mut self, pending: PendingRender) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        Some((pending.buffer, pending.preview))
    }

    /// Lee el render a un buffer y, si se pide, el preview a partir de él.
    fn finish_frame(&mut self, planes: Planes, target: Target, preview_size: Option<(u32, u32)>) -> Option<PendingRender> {
        let preview = match (&planes, preview_size) {
            (Planes::Nv12(nv12) | Planes::Shared(nv12, _), Some((w, h))) => {
                let layer = self.full_canvas_layer(LayerContent::Rendered(nv12.clone(), target.format()), 1.0);
                match self.encode_layers(&[layer], Target::Preview(w, h))? {
                    Planes::Bgra(texture) => self.read_bgra(&texture),
                    Planes::Nv12(_) | Planes::Shared(..) => None,
                }
            }
            _ => None,
        };
        let buffer = match planes {
            Planes::Nv12([y, cbcr]) => self.read_nv12(&y, &cbcr)?,
            Planes::Bgra(texture) => self.read_bgra(&texture)?,
            // El codificador usa otro dispositivo: espera en su cola de la GPU a
            // que este frame esté terminado. Sin fences, se espera aquí.
            Planes::Shared(_, frame) => match self.gpu.device.signal() {
                Some(ready) => frame.with_gpu_ready(ready)?,
                None => {
                    if !self.gpu.device.finish_shared() {
                        log::warn!("La GPU no terminó a tiempo un frame de salida");
                        return None;
                    }
                    frame
                }
            },
        };
        Some(PendingRender { buffer, preview })
    }

    fn encode_nv12(&mut self, layers: &[Layer]) -> Option<[Texture; 2]> {
        match self.encode_layers(layers, Target::Program)? {
            Planes::Nv12(planes) => Some(planes),
            Planes::Shared(..) | Planes::Bgra(_) => None,
        }
    }

    /// Render final de un frame. El de programa va a un destino compartido con
    /// el codificador si se puede (los intermedios de un fundido, no: se
    /// muestrean en el mismo frame).
    fn encode_output(&mut self, layers: &[Layer], target: Target) -> Option<Planes> {
        if matches!(target, Target::Program) {
            let (w, h) = (self.canvas.0 as usize, self.canvas.1 as usize);
            if let Some((planes, frame)) = self.gpu.output_target(w, h) {
                self.draw(layers, &[(&planes[0], PLANE_Y), (&planes[1], PLANE_CBCR)], target.format())?;
                return Some(Planes::Shared(planes, frame));
            }
        }
        self.encode_layers(layers, target)
    }

    fn encode_layers(&mut self, layers: &[Layer], target: Target) -> Option<Planes> {
        match target {
            Target::Program => {
                let (w, h) = (self.canvas.0 as usize, self.canvas.1 as usize);
                let y = self.gpu.texture(TexFormat::R8, w, h, true)?;
                let cbcr = self.gpu.texture(TexFormat::Rg8, w.div_ceil(2), h.div_ceil(2), true)?;
                self.draw(layers, &[(&y, PLANE_Y), (&cbcr, PLANE_CBCR)], target.format())?;
                Some(Planes::Nv12([y, cbcr]))
            }
            Target::Preview(pw, ph) => {
                let (pw, ph) = (pw.max(16) as usize & !1, ph.max(16) as usize & !1);
                let bgra = self.gpu.texture(TexFormat::Bgra8, pw, ph, true)?;
                self.draw(layers, &[(&bgra, PLANE_BGRA)], target.format())?;
                Some(Planes::Bgra(bgra))
            }
        }
    }

    fn read_nv12(&mut self, y: &Texture, cbcr: &Texture) -> Option<PixelBuffer> {
        let (w, h) = (y.width as u32, y.height as u32);
        if self.out_pool.as_ref().is_none_or(|p| (p.width, p.height) != (w, h)) {
            self.out_pool = BufferPool::new(w, h, platform::cv::format::NV12_VIDEO_RANGE, ColorMatrix::Bt709);
        }
        let mut buffer = self.out_pool.as_ref()?.next_mut()?;
        {
            let mut lock = buffer.lock()?;
            for (index, texture) in [y, cbcr].into_iter().enumerate() {
                let plane = lock.plane_mut(index)?;
                if !self.gpu.device.read(texture, plane.data, plane.stride) {
                    return None;
                }
            }
        }
        Some(buffer.into_shared())
    }

    fn read_bgra(&mut self, texture: &Texture) -> Option<PixelBuffer> {
        let (w, h) = (texture.width as u32, texture.height as u32);
        if self.preview_pool.as_ref().is_none_or(|p| (p.width, p.height) != (w, h)) {
            self.preview_pool = BufferPool::new(w, h, platform::cv::format::BGRA, ColorMatrix::Bt709);
        }
        let mut buffer = self.preview_pool.as_ref()?.next_mut()?;
        let read = {
            let mut lock = buffer.lock()?;
            let plane = lock.plane_mut(0)?;
            if DEFERRED_PREVIEW {
                self.gpu.device.read_recent(&mut self.gpu.readback, texture, plane.data, plane.stride)
            } else {
                self.gpu.device.read(texture, plane.data, plane.stride)
            }
        };
        if !read {
            // Aún en la GPU: se repite el último del mismo tamaño.
            return self.gpu.last_preview.clone().filter(|p| (p.width() as u32, p.height() as u32) == (w, h));
        }
        let preview = buffer.into_shared();
        self.gpu.last_preview = Some(preview.clone());
        Some(preview)
    }

    /// El último preview, si al pedirlo la GPU aún no lo había terminado y ya
    /// está. Con la escena quieta no hay más renders que lo recojan: sin esto se
    /// quedaría a la vista la imagen anterior.
    pub fn late_preview(&mut self) -> Option<PixelBuffer> {
        let size = self.gpu.readback.pending_size()?;
        let pool = self.preview_pool.as_ref().filter(|p| (p.width as usize, p.height as usize) == size)?;
        let mut buffer = pool.next_mut()?;
        let read = {
            let mut lock = buffer.lock()?;
            let plane = lock.plane_mut(0)?;
            self.gpu.device.read_pending(&mut self.gpu.readback, plane.data, plane.stride)
        };
        if !read {
            return None;
        }
        let preview = buffer.into_shared();
        self.gpu.last_preview = Some(preview.clone());
        Some(preview)
    }

    /// Capa que cubre todo el lienzo con `frame` (un render anterior).
    pub fn full_layer(&self, frame: PixelBuffer, opacity: f32) -> Layer {
        self.full_canvas_layer(LayerContent::Frame(LayerFrame::Live(frame)), opacity)
    }

    fn full_canvas_layer(&self, content: LayerContent, opacity: f32) -> Layer {
        Layer {
            content,
            x: 0.0,
            y: 0.0,
            w: self.canvas.0 as f32,
            h: self.canvas.1 as f32,
            opacity,
            region: FULL_REGION,
            fx: LayerFx::default(),
        }
    }

    /// Preview a partir de la salida de programa ya renderizada (una sola capa).
    pub fn render_preview_from_output(&mut self, output: &PixelBuffer, pw: u32, ph: u32) -> Option<PixelBuffer> {
        let layer = self.full_layer(output.clone(), 1.0);
        self.render(&[layer], Target::Preview(pw, ph))
    }

    /// Uniformes y texturas de cada capa visible y un
    /// pase por plano de destino.
    fn draw(&mut self, layers: &[Layer], passes: &[(&Texture, i32)], target: Format) -> Option<()> {
        let (cw, ch) = (self.canvas.0 as f32, self.canvas.1 as f32);
        let k = passes.first()?.0.width as f32 / cw.max(1.0);
        // Una capa de color opaco que cubre todo el destino tapa las anteriores.
        let background = layers.iter().enumerate().rev().find_map(|(i, layer)| {
            let LayerContent::Color(rgb) = layer.content else { return None };
            (layer.opacity >= 1.0
                && layer.fx.shadow.is_none()
                && layer.fx.shape.is_none()
                && layer.x <= 0.0
                && layer.y <= 0.0
                && layer.x + layer.w >= cw
                && layer.y + layer.h >= ch)
                .then_some((i + 1, rgb))
        });
        let (first, rgb) = background.unwrap_or((0, 0));
        let mut prepared: Vec<(Uniforms, [Option<Texture>; 2])> = Vec::with_capacity(layers.len());
        for layer in &layers[first..] {
            if layer.x >= cw || layer.y >= ch || layer.x + layer.w <= 0.0 || layer.y + layer.h <= 0.0 {
                continue;
            }
            if let Some(entry) = self.prepare_layer(layer, cw, ch, k) {
                prepared.push(entry);
            }
        }
        let flags = (target.matrix == ColorMatrix::Bt709) as i32 | ((target.video_range as i32) << 1);
        let [y, cb, cr] = target.background(rgb);
        let rgb_clear = [(rgb >> 16) & 0xFF, (rgb >> 8) & 0xFF, rgb & 0xFF].map(|c| c as f32 / 255.0);
        for (texture, plane) in passes {
            let clear = match *plane {
                PLANE_Y => [y as f32, 0.0, 0.0, 1.0],
                PLANE_CBCR => [cb as f32, cr as f32, 0.0, 1.0],
                _ => [rgb_clear[0], rgb_clear[1], rgb_clear[2], 1.0],
            };
            let draws: Vec<Draw<'_>> = prepared
                .iter()
                .map(|(uniforms, textures)| {
                    let mut uniforms = *uniforms;
                    uniforms.modes[2] = *plane;
                    uniforms.modes[3] = flags;
                    // Sin croma, t1 repite t0.
                    let tex1 = textures[1].as_ref().or(textures[0].as_ref());
                    Draw { uniforms: uniforms.words(), textures: [textures[0].as_ref(), tex1] }
                })
                .collect();
            if !self.gpu.device.draw(texture, clear, &draws) {
                return None;
            }
        }
        Some(())
    }

    fn prepare_layer(&mut self, layer: &Layer, cw: f32, ch: f32, k: f32) -> Option<(Uniforms, [Option<Texture>; 2])> {
        let mut uniforms = Uniforms {
            rect: [
                layer.x / cw * 2.0 - 1.0,
                1.0 - layer.y / ch * 2.0,
                (layer.x + layer.w) / cw * 2.0 - 1.0,
                1.0 - (layer.y + layer.h) / ch * 2.0,
            ],
            color: [0.0; 4],
            decode: [0.0, 1.0, 1.0, layer.opacity.clamp(0.0, 1.0)],
            region: layer.region,
            modes: [0, 1, 0, 0],
            shape: [0.0; 4],
            quad: [layer.w * k, layer.h * k, 0.0, 0.0],
            border: [0.0; 4],
            fx: [0, 0, 0, i32::from(layer.region != FULL_REGION)],
        };
        if let Some(shape) = layer.fx.shape {
            uniforms.fx[0] = layer.fx.shadow.is_none() as i32;
            uniforms.shape = [shape.w * k, shape.h * k, shape.radius * k, shape.border * k];
            uniforms.border = [
                ((shape.border_rgb >> 16) & 0xFF) as f32 / 255.0,
                ((shape.border_rgb >> 8) & 0xFF) as f32 / 255.0,
                (shape.border_rgb & 0xFF) as f32 / 255.0,
                1.0,
            ];
        }
        if let Some((blur, alpha)) = layer.fx.shadow {
            uniforms.fx[2] = 1;
            uniforms.quad[2] = blur * k;
            uniforms.quad[3] = alpha;
        }
        match &layer.content {
            LayerContent::Color(rgb) => {
                uniforms.color = [
                    ((rgb >> 16) & 0xFF) as f32 / 255.0,
                    ((rgb >> 8) & 0xFF) as f32 / 255.0,
                    (rgb & 0xFF) as f32 / 255.0,
                    1.0,
                ];
                Some((uniforms, [None, None]))
            }
            LayerContent::Rendered([y, cbcr], format) => {
                uniforms.set_nv12(format.matrix == ColorMatrix::Bt601, format.video_range, false);
                Some((uniforms, [Some(y.clone()), Some(cbcr.clone())]))
            }
            LayerContent::Frame(LayerFrame::Raster(image)) => {
                let texture = match image.texture.get() {
                    Some(texture) => texture.clone(),
                    None => {
                        let lock = image.buffer.lock_read()?;
                        let plane = lock.plane(0)?;
                        let texture = self.gpu.device.texture(TexFormat::Bgra8, plane.width, plane.height, false)?;
                        if !self.gpu.device.upload(&texture, plane.data, plane.stride) {
                            return None;
                        }
                        let _ = image.texture.set(texture.clone());
                        texture
                    }
                };
                uniforms.modes[0] = 1;
                Some((uniforms, [Some(texture), None]))
            }
            LayerContent::Frame(LayerFrame::Live(frame)) => {
                let format = frame.pixel_format();
                let p3 = frame.is_p3();
                if format == platform::cv::format::BGRA {
                    let texture = match frame.gpu_surface() {
                        Some(surface) if self.gpu.use_input(frame) => self.gpu.shared(surface)?,
                        Some(_) => return None,
                        None => self.gpu.upload(frame, 0, TexFormat::Bgra8)?,
                    };
                    uniforms.modes[0] = 1;
                    uniforms.modes[1] = 1 | (i32::from(p3) << 1);
                    Some((uniforms, [Some(texture), None]))
                } else if format == platform::cv::format::NV12_VIDEO_RANGE || format == platform::cv::format::NV12_FULL_RANGE {
                    let [y, cbcr] = match frame.gpu_surface() {
                        // Una salida anterior (preview, variante de Twitch): ya está en la GPU.
                        Some(surface) if self.gpu.use_input(frame) => self.gpu.shared_nv12(surface)?,
                        Some(_) => return None,
                        None => [self.gpu.upload(frame, 0, TexFormat::R8)?, self.gpu.upload(frame, 1, TexFormat::Rg8)?],
                    };
                    uniforms.set_nv12(frame.is_bt601(), format == platform::cv::format::NV12_VIDEO_RANGE, p3);
                    Some((uniforms, [Some(y), Some(cbcr)]))
                } else {
                    if !self.gpu.warned_format {
                        self.gpu.warned_format = true;
                        log::warn!("Formato de píxel no soportado en una fuente: {format:#x}");
                    }
                    None
                }
            }
        }
    }
}

#[cfg(test)]
mod shared_output_tests {
    use super::*;
    use crate::config::{Scene, Source, SourceKind};

    #[test]
    fn resizing_the_preview_does_not_pile_up_textures() {
        let mut comp = Compositor::new(GpuResources::prepare().expect("Direct3D"));
        comp.set_canvas(640, 360);
        for step in 0..3 * FREE_IDLE_FRAMES as u32 {
            comp.render(&[], Target::Preview(200 + 2 * step, 100)).expect("preview");
        }
        let kept = comp.gpu.free.len() as u64;
        assert!(kept <= FREE_IDLE_FRAMES + 1, "{kept} texturas retenidas");
        assert!(!comp.is_gpu_lost());
    }

    fn bgra(frame: &PixelBuffer) -> Vec<u8> {
        let lock = frame.lock_read().expect("preview en la CPU");
        let plane = lock.plane(0).expect("plano");
        (0..plane.height).flat_map(|row| plane.row(row, frame.width() * 4).to_vec()).collect()
    }

    #[test]
    fn program_output_stays_on_the_gpu_and_matches_the_cpu_path() {
        let mut comp = Compositor::new(GpuResources::prepare().expect("Direct3D"));
        comp.set_canvas(192, 108);
        let mut scene = Scene::new("Salida");
        for (i, rgb) in [0xff0000, 0x00ff00, 0x3070ff].into_iter().enumerate() {
            let mut source = Source::new("Banda", SourceKind::Color { rgb }, (192, 108));
            source.set_rect((i as f32 * 50.0, i as f32 * 7.0, 61.0, 80.0));
            scene.sources.push(source);
        }
        let layers = comp.compose_at(&scene, crate::config::now_ms(), |_| None);
        let render = |comp: &mut Compositor, shared: bool| {
            comp.gpu.shared_output = shared;
            let (out, preview) = comp.render_frame(&layers, Target::Program, Some((96, 54))).unwrap();
            // El preview hecho después a partir de la salida (sin alerta de Twitch, así lo hace el motor).
            let again = comp.render_preview_from_output(&out, 96, 54).unwrap();
            (out, bgra(&preview.unwrap()), bgra(&again))
        };
        let (gpu_out, gpu_preview, gpu_again) = render(&mut comp, true);
        assert!(gpu_out.gpu_surface().is_some() && gpu_out.lock_read().is_none(), "la salida no pasa por la CPU");
        assert_eq!(gpu_out.pixel_format(), platform::cv::format::NV12_VIDEO_RANGE);
        let (cpu_out, cpu_preview, cpu_again) = render(&mut comp, false);
        assert!(cpu_out.gpu_surface().is_none());
        assert_eq!(gpu_preview, cpu_preview);
        assert_eq!(gpu_again, cpu_again);
        assert_eq!(gpu_again, gpu_preview);

        // Un destino se reutiliza cuando nadie retiene ya su frame.
        let held = comp.gpu.outputs.len();
        drop(gpu_out);
        let (again, ..) = render(&mut comp, true);
        assert_eq!(comp.gpu.outputs.len(), held);
        // Y si sigue retenido, se usa otro.
        let (other, ..) = render(&mut comp, true);
        assert_ne!(again.gpu_surface().map(|s| s.id()), other.gpu_surface().map(|s| s.id()));
    }

    #[test]
    fn gpu_inputs_stay_held_until_the_gpu_has_read_them() {
        let mut comp = Compositor::new(GpuResources::prepare().expect("Direct3D"));
        comp.set_canvas(64, 36);
        let mut scene = Scene::new("Entrada");
        scene.sources.push(Source::new("Fondo", SourceKind::Color { rgb: 0x3070ff }, (64, 36)));
        let layers = comp.compose_at(&scene, crate::config::now_ms(), |_| None);
        let (out, _) = comp.render_frame(&layers, Target::Program, None).expect("salida");
        let ready = out.gpu_ready().expect("la salida se entrega sin esperar a la GPU").value();
        let surface = out.gpu_surface().unwrap().id();

        // Otra salida que lee la anterior (como la variante de Twitch).
        let layer = comp.full_layer(out, 1.0);
        let (variant, _) = comp.render_frame(&[layer], Target::Program, None).expect("variante");
        assert!(variant.gpu_ready().unwrap().value() > ready);
        assert!(comp.gpu.inputs.is_empty(), "las entradas pasan a esperar a la GPU al acabar el render");
        assert!(comp.gpu.device.finish_shared());
        comp.gpu.release_finished_inputs();
        assert!(comp.gpu.in_flight.is_empty(), "la GPU ya leyó la entrada: se suelta");
        let source = comp.gpu.outputs.iter().find(|t| t.id() == surface).expect("destino");
        assert!(source.is_free());
    }
}
