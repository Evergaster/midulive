//! Compositor para Linux.
//!
//! Implementa la misma API que el compositor Metal de macOS para desacoplar el
//! engine de la plataforma. Rasteriza con Vulkan mediante wgpu cuando hay un
//! dispositivo disponible y conserva un fallback CPU funcional. La entrada y la
//! salida todavía pasan por memoria CPU; el salto a DMA-BUF debe sustituir estas
//! copias sin cambiar el engine.

use super::sys::{
    BufferPool, ColorMatrix, PIXEL_FORMAT_32BGRA, PIXEL_FORMAT_NV12_FULL_RANGE,
    PIXEL_FORMAT_NV12_VIDEO_RANGE, PIXEL_FORMAT_R8, PixelBuffer,
};
use crate::config::{
    ChatHighlight, ChatMessage, Countdown, Mask, Scene, Source, SourceKind, TwitchAlert, contain,
};
use std::collections::HashMap;

#[derive(Clone)]
enum LayerContent {
    Color(u32),
    Frame(PixelBuffer),
}

/// Forma a la que se recorta una capa (px de lienzo).
#[derive(Clone, Copy)]
struct Shape {
    w: f32,
    h: f32,
    radius: f32,
    border: f32,
    border_rgb: u32,
}

#[derive(Clone, Default)]
struct LayerFx {
    /// Máscara R8 de la persona alineada con el contenido de la capa.
    person: Option<PixelBuffer>,
    /// Recorta a esta forma y dibuja su borde.
    shape: Option<Shape>,
    /// Capa de sombra: desenfoque (px de lienzo) y opacidad.
    shadow: Option<(f32, f32)>,
}

/// Una capa ya resuelta: contenido + rectángulo de destino en coordenadas de lienzo.
#[derive(Clone)]
pub struct Layer {
    content: LayerContent,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    opacity: f32,
    region: [f32; 4],
    fx: LayerFx,
}

const FULL_REGION: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// Frame de una fuente y, si se le quita el fondo, la máscara de la persona.
pub struct SourceFrame {
    pub frame: PixelBuffer,
    pub person: Option<PixelBuffer>,
}

/// Dónde se renderiza: salida de programa o preview.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Program,
    Preview(u32, u32),
}

/// Recursos del renderer. Conserva la forma de la API macOS para que `core` no
/// dependa de Metal; en Linux el dispositivo es un compositor Vulkan/wgpu.
#[derive(Clone)]
pub struct GpuResources {
    vulkan:
        Option<std::sync::Arc<parking_lot::Mutex<platform::vulkan_compositor::VulkanCompositor>>>,
}

impl GpuResources {
    pub fn prepare() -> Option<Self> {
        let vulkan = match platform::vulkan_compositor::VulkanCompositor::new() {
            Ok(compositor) => {
                log::info!("Compositor Vulkan activo: {}", compositor.adapter_name());
                Some(std::sync::Arc::new(parking_lot::Mutex::new(compositor)))
            }
            Err(error) => {
                log::warn!("Compositor Vulkan no disponible; se usa CPU: {error}");
                None
            }
        };
        Some(Self { vulkan })
    }
}

/// Render ya calculado. En CPU `submit_*` rasteriza de inmediato y
/// `complete_render` sólo entrega el resultado, igual que un comando GPU ya esperado.
pub struct PendingRender {
    buffer: PixelBuffer,
    preview: Option<PixelBuffer>,
}

pub struct TwitchLayers {
    pub layers: Vec<Layer>,
    pub preview_only: bool,
}

type ImageCache = std::rc::Rc<std::cell::RefCell<HashMap<String, Option<PixelBuffer>>>>;
type TextCache = std::rc::Rc<std::cell::RefCell<HashMap<(String, u32, u32), Option<PixelBuffer>>>>;

pub struct Compositor {
    resources: GpuResources,
    canvas: (u32, u32),
    images: ImageCache,
    texts: TextCache,
    /// Tamaño nativo de cada fuente (según el último frame o recurso cargado).
    pub native_sizes: HashMap<u64, (f32, f32)>,
    sizes_changed: bool,
    chat: Option<std::sync::Arc<ChatHighlight>>,
    feed_messages: std::sync::Arc<Vec<ChatMessage>>,
    alert: Option<std::sync::Arc<TwitchAlert>>,
    /// Dónde queda la tarjeta de chat en el lienzo.
    pub chat_rect: Option<(f32, f32, f32, f32)>,
    twitch_layers: Vec<Layer>,
    twitch_preview_only: bool,
    vulkan_failed: bool,
    zero_copy_output: bool,
}

impl Compositor {
    pub fn new(gpu: GpuResources) -> Self {
        Self {
            resources: gpu,
            canvas: (0, 0),
            images: Default::default(),
            texts: Default::default(),
            native_sizes: HashMap::new(),
            sizes_changed: false,
            chat: None,
            feed_messages: Default::default(),
            alert: None,
            chat_rect: None,
            twitch_layers: Vec::new(),
            twitch_preview_only: false,
            vulkan_failed: false,
            zero_copy_output: false,
        }
    }

    pub fn renderer(&self) -> super::gpu::Renderer {
        if let Some(vulkan) = &self.resources.vulkan
            && !self.vulkan_failed
        {
            return super::gpu::Renderer::Vulkan {
                name: vulkan.lock().adapter_name().to_string(),
            };
        }
        super::gpu::Renderer::Cpu
    }

    pub fn set_canvas(&mut self, width: u32, height: u32) {
        self.canvas = (width, height);
    }

    pub fn release_unused_pools(&mut self, _program: bool, _preview: bool) {}

    pub fn finish_transition(&self) {}

    pub fn share_images(&mut self, other: &Compositor) {
        self.images = other.images.clone();
        self.texts = other.texts.clone();
    }

    pub fn clear_images(&self) {
        self.images.borrow_mut().clear();
        self.texts.borrow_mut().clear();
    }

    pub fn retain_sources(
        &mut self,
        keep: &HashMap<u64, bool>,
        chat: Option<std::sync::Arc<ChatHighlight>>,
    ) {
        self.chat = chat;
        let previous = self.native_sizes.len();
        self.native_sizes.retain(|id, _| keep.contains_key(id));
        self.sizes_changed |= self.native_sizes.len() != previous;
    }

    pub fn take_sizes_changed(&mut self) -> bool {
        std::mem::take(&mut self.sizes_changed)
    }

    fn note_size(&mut self, id: u64, size: (f32, f32)) {
        self.sizes_changed |= self.native_sizes.insert(id, size) != Some(size);
    }

    #[cfg(test)]
    pub fn compose(
        &mut self,
        scene: &Scene,
        frame_for: impl FnMut(usize) -> Option<SourceFrame>,
    ) -> Vec<Layer> {
        self.compose_at(scene, crate::config::now_ms(), frame_for)
    }

    pub fn compose_at(
        &mut self,
        scene: &Scene,
        now_ms: u64,
        mut frame_for: impl FnMut(usize) -> Option<SourceFrame>,
    ) -> Vec<Layer> {
        self.chat_rect = None;
        let mut layers = Vec::with_capacity(scene.sources.len());
        for (index, source) in scene.sources.iter().enumerate() {
            if !source.visible || !source.kind.is_visual() || source.w < 1.0 || source.h < 1.0 || source.opacity <= 0.001 {
                continue;
            }
            match &source.kind {
                // Ya se descartó arriba con `is_visual`: sólo aporta audio.
                SourceKind::ApplicationAudio(_) => {}
                SourceKind::Color { rgb } => {
                    self.note_size(source.id, (source.w, source.h));
                    layers.push(layer(
                        LayerContent::Color(*rgb),
                        source.x,
                        source.y,
                        source.w,
                        source.h,
                        source.opacity,
                    ));
                }
                SourceKind::Text { text, size, rgb } => {
                    if let Some(frame) = self.text_frame(text, *size, *rgb) {
                        self.push_frame_layer(&mut layers, source, frame, None);
                    }
                }
                SourceKind::Countdown(countdown) => {
                    let text = countdown.display_text(now_ms);
                    if let Some(frame) =
                        self.text_frame(&text, countdown.style.size, countdown.style.rgb)
                    {
                        self.push_frame_layer(&mut layers, source, frame, None);
                    }
                }
                SourceKind::Image { path } => {
                    let loaded = self.image_frame(path);
                    if let Some(frame) = loaded {
                        self.push_frame_layer(&mut layers, source, frame, None);
                    }
                }
                SourceKind::Chat(style) => {
                    if let Some(chat) = &self.chat {
                        let text = format!("{}: {}", chat.name, chat.text);
                        if let Some(frame) = self.text_frame(&text, style.size, chat.color) {
                            self.push_frame_layer(&mut layers, source, frame, None);
                            if let Some(last) = layers.last() {
                                self.chat_rect = Some((last.x, last.y, last.w, last.h));
                            }
                        }
                    }
                }
                SourceKind::ChatFeed(style) => {
                    self.note_size(source.id, (source.w, source.h));
                    let mut y = source.y + source.h;
                    let line_h = style.size * 1.35;
                    let mut count = 0;
                    let feed_messages = self.feed_messages.clone();
                    for message in feed_messages
                        .iter()
                        .rev()
                        .filter(|m| style.platforms.includes(m.platform))
                    {
                        if count >= 8 || y - line_h < source.y {
                            break;
                        }
                        let text = format!("{}: {}", message.content.name, message.content.text);
                        if let Some(frame) =
                            self.text_frame(&text, style.size, message.content.color)
                        {
                            let scale = (source.w / frame.width() as f32).min(1.0);
                            let h = frame.height() as f32 * scale;
                            y -= h;
                            layers.push(layer(
                                LayerContent::Frame(frame),
                                source.x,
                                y,
                                source.w,
                                h,
                                source.opacity,
                            ));
                        }
                        count += 1;
                    }
                }
                SourceKind::TwitchAlerts(style) => {
                    if let Some(alert) = self.alert.clone() {
                        if alert.test || style.shows(alert.event) {
                            let text = if alert.text.is_empty() {
                                format!("{} · {}", alert.name, alert.title)
                            } else {
                                format!("{} · {} — {}", alert.name, alert.title, alert.text)
                            };
                            if let Some(frame) = self.text_frame(&text, style.size, style.rgb) {
                                let scale = (source.w / frame.width() as f32).min(1.0);
                                let w = frame.width() as f32 * scale;
                                let h = frame.height() as f32 * scale;
                                let x = source.x + (source.w - w) / 2.0;
                                let y = source.y + (source.h - h) / 2.0;
                                self.twitch_layers.push(layer(
                                    LayerContent::Frame(frame),
                                    x,
                                    y,
                                    w,
                                    h,
                                    source.opacity,
                                ));
                                self.twitch_preview_only = alert.test;
                            }
                        }
                    }
                }
                SourceKind::Display { .. }
                | SourceKind::Window { .. }
                | SourceKind::Camera { .. }
                | SourceKind::Video { .. }
                | SourceKind::Browser(_) => {
                    if let Some(input) = frame_for(index) {
                        self.push_frame_layer(&mut layers, source, input.frame, input.person);
                    }
                }
            }
        }
        layers
    }

    fn push_frame_layer(
        &mut self,
        layers: &mut Vec<Layer>,
        source: &Source,
        frame: PixelBuffer,
        person: Option<PixelBuffer>,
    ) {
        let (iw, ih) = (frame.width() as f32, frame.height() as f32);
        if iw < 1.0 || ih < 1.0 {
            return;
        }
        self.note_size(source.id, (iw, ih));
        let ((x, y, w, h), _) = contain(source.rect(), source.crop.visible((iw, ih)));
        let region = source.crop.uv((iw, ih));
        let effects = &source.effects;
        let person = person.filter(|_| effects.remove_background);
        let radius = match effects.mask {
            Mask::None => 0.0,
            Mask::Rounded => effects.radius.max(0.0),
            Mask::Circle => 1.0e6,
        };
        let border = effects.border_width.clamp(0.0, w.min(h) / 2.0);
        // El círculo es de verdad un círculo, centrado en la imagen (no una cápsula).
        let (shape_w, shape_h) = if effects.mask == Mask::Circle {
            (w.min(h), w.min(h))
        } else {
            (w, h)
        };
        let shape = Shape {
            w: shape_w,
            h: shape_h,
            radius,
            border,
            border_rgb: effects.border_rgb,
        };
        if effects.shadow {
            let blur = (w.min(h) * 0.05).clamp(6.0, 48.0);
            let dy = blur * 0.45;
            // La silueta de la persona proyecta su sombra en el mismo rectángulo;
            // la forma, en uno ampliado para que quepa el desenfoque.
            let (sx, sy, sw, sh) = if person.is_some() {
                (x, y + dy, w, h)
            } else {
                (
                    x - blur * 1.5,
                    y - blur * 1.5 + dy,
                    w + blur * 3.0,
                    h + blur * 3.0,
                )
            };
            let mut shadow = layer(LayerContent::Color(0), sx, sy, sw, sh, source.opacity);
            shadow.region = region;
            shadow.fx = LayerFx {
                person: person.clone(),
                shape: Some(shape),
                shadow: Some((blur, 0.5)),
            };
            layers.push(shadow);
        }
        let shaped = effects.mask != Mask::None || border > 0.0;
        let mut layer = layer(LayerContent::Frame(frame), x, y, w, h, source.opacity);
        layer.region = region;
        layer.fx = LayerFx {
            person,
            shape: shaped.then_some(shape),
            shadow: None,
        };
        layers.push(layer);
    }

    fn image_frame(&mut self, path: &str) -> Option<PixelBuffer> {
        if let Some(cached) = self.images.borrow().get(path) {
            return cached.clone();
        }
        let loaded = load_image(path);
        self.images
            .borrow_mut()
            .insert(path.to_string(), loaded.clone());
        loaded
    }

    fn text_frame(&mut self, text: &str, size: f32, rgb: u32) -> Option<PixelBuffer> {
        let key = (text.to_string(), size.to_bits(), rgb);
        if let Some(cached) = self.texts.borrow().get(&key) {
            return cached.clone();
        }
        let rendered = rasterize_text(text, size, rgb);
        self.texts.borrow_mut().insert(key, rendered.clone());
        rendered
    }

    pub fn waiting_for_images(&self) -> bool {
        false
    }

    pub fn has_fresh_images(&self) -> bool {
        false
    }

    pub fn set_clock(&mut self, _tick: std::time::Instant) {}

    pub fn animating(&self) -> bool {
        false
    }

    pub fn update_feeds(
        &mut self,
        messages: &std::sync::Arc<Vec<ChatMessage>>,
        _live: bool,
    ) -> bool {
        let changed = !std::sync::Arc::ptr_eq(&self.feed_messages, messages)
            && self.feed_messages != *messages;
        self.feed_messages = messages.clone();
        changed
    }

    pub fn needs_chat_settle(&self) -> bool {
        false
    }

    pub fn set_twitch_alert(&mut self, alert: Option<std::sync::Arc<TwitchAlert>>) {
        self.alert = alert;
    }

    pub fn take_twitch_layers(&mut self) -> Option<TwitchLayers> {
        let layers = std::mem::take(&mut self.twitch_layers);
        let preview_only = std::mem::take(&mut self.twitch_preview_only);
        (!layers.is_empty()).then_some(TwitchLayers {
            layers,
            preview_only,
        })
    }

    pub fn shows_twitch_alert(&self) -> bool {
        self.alert.is_some()
    }

    /// La salida zero-copy sólo es correcta cuando el codificador que recibirá
    /// este lienzo es Vulkan Video. El engine la activa por lienzo antes de
    /// componer; NVENC/OpenH264 siguen necesitando el readback CPU.
    pub fn set_zero_copy_output(&mut self, enabled: bool) {
        self.zero_copy_output = enabled;
    }

    pub fn render(&mut self, layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        self.render_frame_inner(layers, target, None, false)
            .map(|(frame, _)| frame)
    }

    pub fn render_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        self.render_frame_inner(layers, target, preview_size, true)
    }

    fn render_frame_inner(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
        allow_gpu_output: bool,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let (w, h) = self.target_size(target)?;
        let gpu_output = allow_gpu_output
            && self.zero_copy_output
            && matches!(target, Target::Program)
            && platform::vulkan_shared::shared()
                .ok()
                .is_some_and(|shared| shared.video_capable());
        let output = self.render_layers(layers, w, h, target, gpu_output)?;
        let scaled = if matches!(target, Target::Program) {
            preview_size.and_then(|(pw, ph)| {
                let preview_layer = self.full_layer(output.clone(), 1.0);
                self.render_layers(&[preview_layer], pw, ph, Target::Preview(pw, ph), false)
            })
        } else {
            None
        };
        Some((output, scaled))
    }

    pub fn submit_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let (buffer, preview) = self.render_frame(layers, target, preview_size)?;
        Some(PendingRender { buffer, preview })
    }

    pub fn render_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let mut first = first.to_vec();
        for layer in &mut first {
            layer.opacity *= if second.is_some() { 1.0 } else { opacity };
        }
        let mut layers = first;
        if let Some(second) = second {
            let mut second = second.to_vec();
            for layer in &mut second {
                layer.opacity *= opacity;
            }
            layers.extend(second);
        }
        self.render_frame(&layers, target, preview_size)
    }

    pub fn submit_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let (buffer, preview) =
            self.render_transition(first, second, opacity, target, preview_size)?;
        Some(PendingRender { buffer, preview })
    }

    pub fn complete_render(
        &mut self,
        pending: PendingRender,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        Some((pending.buffer, pending.preview))
    }

    pub fn full_layer(&self, frame: PixelBuffer, opacity: f32) -> Layer {
        let (w, h) = self.canvas;
        layer(
            LayerContent::Frame(frame),
            0.0,
            0.0,
            w as f32,
            h as f32,
            opacity,
        )
    }

    pub fn render_preview_from_output(
        &mut self,
        output: &PixelBuffer,
        pw: u32,
        ph: u32,
    ) -> Option<PixelBuffer> {
        let (w, h) = (pw.max(1), ph.max(1));
        let preview = self.full_layer(output.clone(), 1.0);
        self.render_layers(&[preview], w, h, Target::Preview(w, h), false)
    }

    fn render_layers(
        &mut self,
        layers: &[Layer],
        width: u32,
        height: u32,
        target: Target,
        gpu_output: bool,
    ) -> Option<PixelBuffer> {
        let scaled;
        let layers = if matches!(target, Target::Preview(..)) && (width, height) != self.canvas {
            let sx = width as f32 / self.canvas.0.max(1) as f32;
            let sy = height as f32 / self.canvas.1.max(1) as f32;
            let scale = sx.min(sy);
            scaled = layers.iter().cloned().map(|mut layer| {
                layer.x *= sx;
                layer.y *= sy;
                layer.w *= sx;
                layer.h *= sy;
                if let Some(shape) = &mut layer.fx.shape {
                    shape.w *= sx;
                    shape.h *= sy;
                    shape.radius *= scale;
                    shape.border *= scale;
                }
                if let Some((blur, _)) = &mut layer.fx.shadow {
                    *blur *= scale;
                }
                layer
            }).collect::<Vec<_>>();
            scaled.as_slice()
        } else {
            layers
        };
        if !self.vulkan_failed
            && let Some(vulkan) = &self.resources.vulkan
        {
            match render_layers_vulkan(vulkan, layers, width, height, target, gpu_output) {
                Ok(frame) => return Some(frame),
                Err(VulkanRenderError::Unsupported) => {
                    log::debug!("Una capa no tiene representación Vulkan; frame por CPU");
                }
                Err(VulkanRenderError::Failed(error)) => {
                    self.vulkan_failed = true;
                    log::warn!("Compositor Vulkan falló; el resto de la sesión usa CPU: {error}");
                }
            }
        }
        render_layers(layers, width, height, target)
    }

    fn target_size(&self, target: Target) -> Option<(u32, u32)> {
        let (w, h) = match target {
            Target::Program => self.canvas,
            Target::Preview(w, h) => (w, h),
        };
        (w > 0 && h > 0 && w <= 16384 && h <= 16384).then_some((w, h))
    }
}

struct PreparedMask<'a> {
    data: &'a [u8],
    width: u32,
    height: u32,
    stride: usize,
}

impl PreparedMask<'_> {
    fn as_vulkan(&self) -> platform::vulkan_compositor::MaskPlane<'_> {
        platform::vulkan_compositor::MaskPlane {
            data: &self.data,
            width: self.width,
            height: self.height,
            stride: self.stride,
        }
    }
}

enum PreparedContent<'a> {
    Color(u32),
    GpuBgra {
        texture: wgpu::Texture,
    },
    Bgra {
        data: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
    },
    Nv12 {
        y: &'a [u8],
        uv: &'a [u8],
        width: u32,
        height: u32,
        y_stride: usize,
        uv_stride: usize,
        video_range: bool,
        bt601: bool,
    },
}

impl PreparedContent<'_> {
    fn as_vulkan(&self) -> platform::vulkan_compositor::VulkanLayerContent<'_> {
        use platform::vulkan_compositor::{BgraPlane, Nv12Planes, VulkanLayerContent};
        match self {
            Self::Color(rgb) => VulkanLayerContent::Color(*rgb),
            Self::GpuBgra { texture } => VulkanLayerContent::BgraTexture(texture.clone()),
            Self::Bgra {
                data,
                width,
                height,
                stride,
            } => VulkanLayerContent::Bgra(BgraPlane {
                data,
                width: *width,
                height: *height,
                stride: *stride,
            }),
            Self::Nv12 {
                y,
                uv,
                width,
                height,
                y_stride,
                uv_stride,
                video_range,
                bt601,
            } => VulkanLayerContent::Nv12(Nv12Planes {
                y,
                uv,
                width: *width,
                height: *height,
                y_stride: *y_stride,
                uv_stride: *uv_stride,
                video_range: *video_range,
                bt601: *bt601,
            }),
        }
    }
}

fn plane_bounds(data: &[u8], stride: usize, row_bytes: usize, rows: usize) -> Option<()> {
    (stride >= row_bytes
        && data.len()
            >= stride
                .checked_mul(rows.checked_sub(1)?)?
                .checked_add(row_bytes)?)
    .then_some(())
}

fn prepare_mask<'a>(mask: &'a PixelBuffer) -> Option<PreparedMask<'a>> {
    if mask.pixel_format() != PIXEL_FORMAT_R8 {
        return None;
    }
    let lock = mask.lock_read()?;
    let plane = lock.plane(0)?;
    let width = mask.width();
    let height = mask.height();
    plane_bounds(plane.data, plane.stride, width, height)?;
    Some(PreparedMask {
        data: plane.data,
        width: width as u32,
        height: height as u32,
        stride: plane.stride,
    })
}

fn prepare_content<'a>(content: &'a LayerContent) -> Option<PreparedContent<'a>> {
    match content {
        LayerContent::Color(rgb) => Some(PreparedContent::Color(*rgb)),
        LayerContent::Frame(frame) if frame.gpu_texture().is_some() => frame
            .gpu_texture()
            .cloned()
            .map(|texture| PreparedContent::GpuBgra { texture }),
        LayerContent::Frame(frame) if frame.pixel_format() == PIXEL_FORMAT_32BGRA => {
            let lock = frame.lock_read()?;
            let plane = lock.plane(0)?;
            let width = frame.width();
            let height = frame.height();
            plane_bounds(plane.data, plane.stride, width.checked_mul(4)?, height)?;
            Some(PreparedContent::Bgra {
                data: plane.data,
                width: width as u32,
                height: height as u32,
                stride: plane.stride,
            })
        }
        LayerContent::Frame(frame) if frame.is_planar() => {
            let lock = frame.lock_read()?;
            let y_plane = lock.plane(0)?;
            let uv_plane = lock.plane(1)?;
            let width = frame.width();
            let height = frame.height();
            let chroma_height = height.div_ceil(2);
            plane_bounds(y_plane.data, y_plane.stride, width, height)?;
            let uv_width = width.div_ceil(2) * 2;
            plane_bounds(uv_plane.data, uv_plane.stride, uv_width, chroma_height)?;
            Some(PreparedContent::Nv12 {
                y: y_plane.data,
                uv: uv_plane.data,
                width: width as u32,
                height: height as u32,
                y_stride: y_plane.stride,
                uv_stride: uv_plane.stride,
                video_range: frame.pixel_format() == PIXEL_FORMAT_NV12_VIDEO_RANGE,
                bt601: frame.is_bt601(),
            })
        }
        _ => None,
    }
}

fn bgra_frame_data_to_buffer(frame: platform::vulkan_compositor::BgraFrameData) -> Option<PixelBuffer> {
    PixelBuffer::from_bgra_plane(
        frame.width,
        frame.height,
        ColorMatrix::Bt601,
        frame.data,
        frame.stride,
    )
}

fn nv12_frame_data_to_buffer(
    frame: platform::vulkan_compositor::Nv12FrameData,
    matrix: ColorMatrix,
    video_range: bool,
) -> Option<PixelBuffer> {
    let format = if video_range {
        PIXEL_FORMAT_NV12_VIDEO_RANGE
    } else {
        PIXEL_FORMAT_NV12_FULL_RANGE
    };
    let pool = BufferPool::new(frame.width, frame.height, format, matrix)?;
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        {
            let mut plane = lock.plane_mut(0)?;
            for y in 0..frame.height as usize {
                let row = plane.row_mut(y, frame.width as usize)?;
                let start = y * frame.y_stride;
                row.copy_from_slice(&frame.data[start..start + frame.width as usize]);
            }
        }
        {
            let mut plane = lock.plane_mut(1)?;
            let chroma_height = frame.height.div_ceil(2) as usize;
            for y in 0..chroma_height {
                let row = plane.row_mut(y, frame.uv_stride)?;
                let start = frame.uv_offset + y * frame.uv_stride;
                row.copy_from_slice(&frame.data[start..start + frame.uv_stride]);
            }
        }
    }
    Some(out.into_shared())
}

enum VulkanRenderError {
    Unsupported,
    Failed(String),
}

fn render_layers_vulkan(
    vulkan: &std::sync::Arc<parking_lot::Mutex<platform::vulkan_compositor::VulkanCompositor>>,
    layers: &[Layer],
    width: u32,
    height: u32,
    target: Target,
    gpu_output: bool,
) -> Result<PixelBuffer, VulkanRenderError> {
    use platform::vulkan_compositor::VulkanLayer;
    // Si una capa no puede subirse a GPU, no la omitimos silenciosamente:
    // falla el intento completo y el caller reintenta el frame por CPU.
    let visible: Vec<&Layer> = layers
        .iter()
        .filter(|layer| layer.w > 0.0 && layer.h > 0.0 && layer.opacity > 0.0)
        .collect();
    let mut prepared = Vec::with_capacity(visible.len());
    let mut prepared_masks = Vec::with_capacity(visible.len());
    for layer in &visible {
        let Some(content) = prepare_content(&layer.content) else {
            return Err(VulkanRenderError::Unsupported);
        };
        let mask = match &layer.fx.person {
            Some(mask) => Some(prepare_mask(mask).ok_or(VulkanRenderError::Unsupported)?),
            None => None,
        };
        prepared.push(content);
        prepared_masks.push(mask);
    }
    let gpu_layers: Vec<VulkanLayer<'_>> = visible
        .iter()
        .zip(&prepared)
        .zip(&prepared_masks)
        .map(|((layer, content), mask)| VulkanLayer {
            content: content.as_vulkan(),
            x: layer.x,
            y: layer.y,
            w: layer.w,
            h: layer.h,
            opacity: layer.opacity,
            region: layer.region,
            shape: layer
                .fx
                .shape
                .map(|shape| platform::vulkan_compositor::VulkanShape {
                    w: shape.w,
                    h: shape.h,
                    radius: shape.radius,
                    border: shape.border,
                    border_rgb: shape.border_rgb,
                }),
            shadow: layer
                .fx
                .shadow
                .map(|(blur, alpha)| platform::vulkan_compositor::VulkanShadow { blur, alpha }),
            person: mask.as_ref().map(PreparedMask::as_vulkan),
        })
        .collect();
    let (bt601, video_range) = match target {
        Target::Program => (false, true),
        Target::Preview(..) => (true, false),
    };
    let matrix = if bt601 {
        ColorMatrix::Bt601
    } else {
        ColorMatrix::Bt709
    };
    if gpu_output {
        let texture = vulkan
            .lock()
            .render_rgba_texture(width, height, &gpu_layers, bt601, video_range)
            .map_err(VulkanRenderError::Failed)?;
        let format = if video_range {
            PIXEL_FORMAT_NV12_VIDEO_RANGE
        } else {
            PIXEL_FORMAT_NV12_FULL_RANGE
        };
        return PixelBuffer::from_gpu_texture(width, height, format, matrix, texture).ok_or_else(
            || VulkanRenderError::Failed("no se pudo publicar la salida GPU Vulkan".to_string()),
        );
    }
    if matches!(target, Target::Preview(..)) {
        let frame = vulkan
            .lock()
            .render_bgra(width, height, &gpu_layers, bt601, video_range)
            .map_err(VulkanRenderError::Failed)?;
        return bgra_frame_data_to_buffer(frame).ok_or_else(|| {
            VulkanRenderError::Failed("no se pudo copiar la salida BGRA Vulkan".to_string())
        });
    }
    let frame = vulkan
        .lock()
        .render_nv12(width, height, &gpu_layers, bt601, video_range)
        .map_err(VulkanRenderError::Failed)?;
    nv12_frame_data_to_buffer(frame, matrix, video_range).ok_or_else(|| {
        VulkanRenderError::Failed("no se pudo copiar la salida NV12 Vulkan".to_string())
    })
}

fn layer(content: LayerContent, x: f32, y: f32, w: f32, h: f32, opacity: f32) -> Layer {
    Layer {
        content,
        x,
        y,
        w,
        h,
        opacity,
        region: FULL_REGION,
        fx: LayerFx::default(),
    }
}

fn rgb(rgb: u32) -> [u8; 3] {
    [
        ((rgb >> 16) & 255) as u8,
        ((rgb >> 8) & 255) as u8,
        (rgb & 255) as u8,
    ]
}

fn load_image(path: &str) -> Option<PixelBuffer> {
    let image = image::open(path).ok()?.to_rgba8();
    let (w, h) = image.dimensions();
    let pool = BufferPool::new(w, h, PIXEL_FORMAT_32BGRA, ColorMatrix::Bt709)?;
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        let mut plane = lock.plane_mut(0)?;
        for y in 0..h as usize {
            let row = plane.row_mut(y, w as usize * 4)?;
            for (x, dst) in row.chunks_exact_mut(4).enumerate() {
                let px = image.get_pixel(x as u32, y as u32).0;
                dst.copy_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
    }
    Some(out.into_shared())
}

trait RowMut<'a> {
    fn row_mut(&mut self, y: usize, len: usize) -> Option<&mut [u8]>;
}

impl<'a> RowMut<'a> for platform::cv::PlaneMut<'a> {
    fn row_mut(&mut self, y: usize, len: usize) -> Option<&mut [u8]> {
        let start = y.checked_mul(self.stride)?;
        let end = start.checked_add(len.min(self.stride))?;
        (end <= self.data.len()).then_some(&mut self.data[start..end])
    }
}

fn font() -> Option<ab_glyph::FontArc> {
    static FONT: std::sync::OnceLock<Option<ab_glyph::FontArc>> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        const PATHS: &[&str] = &[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
        ];
        let load_font = |path: &str| {
            std::fs::read(path)
                .ok()
                .and_then(|data| ab_glyph::FontArc::try_from_vec(data).ok())
        };
        PATHS.iter().copied().find_map(load_font).or_else(|| {
            // Fontconfig descubre las fuentes de otras distribuciones y las del usuario.
            let matches = std::process::Command::new("fc-match")
                .args(["--sort", "--format", "%{file}\n", "sans-serif:style=Regular"])
                .output()
                .ok()?;
            if !matches.status.success() {
                return None;
            }
            String::from_utf8_lossy(&matches.stdout).lines().find_map(load_font)
        })
    })
    .clone()
}

fn measure_text(text: &str, size: f32) -> Option<(f32, f32)> {
    use ab_glyph::{Font, ScaleFont};
    let font = font()?;
    let scaled = font.as_scaled(size.max(1.0));
    let mut width = 0.0f32;
    let mut previous = None;
    for c in text.chars() {
        let id = font.glyph_id(c);
        if let Some(previous) = previous {
            width += scaled.kern(previous, id);
        }
        width += scaled.h_advance(id);
        previous = Some(id);
    }
    let height = (scaled.ascent() - scaled.descent()).max(size);
    Some((width.ceil().max(1.0), height.ceil().max(1.0)))
}

fn rasterize_text(text: &str, size: f32, rgb_value: u32) -> Option<PixelBuffer> {
    use ab_glyph::{Font, ScaleFont, point};
    if text.is_empty() {
        return None;
    }
    let font = font()?;
    let size = size.clamp(6.0, 500.0);
    let scaled = font.as_scaled(size);
    let (width, height) = measure_text(text, size)?;
    let (width, height) = (width as u32 + 2, height as u32 + 2);
    if width > 8192 || height > 4096 {
        return None;
    }
    let mut rgba = vec![0u8; width as usize * height as usize * 4];
    let color = rgb(rgb_value);
    let mut x = 1.0f32;
    let baseline = scaled.ascent() + 1.0;
    let mut previous = None;
    for c in text.chars() {
        let id = font.glyph_id(c);
        if let Some(previous) = previous {
            x += scaled.kern(previous, id);
        }
        let glyph = id.with_scale_and_position(size, point(x, baseline));
        x += scaled.h_advance(id);
        previous = Some(id);
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, coverage| {
                let px = bounds.min.x as i32 + gx as i32;
                let py = bounds.min.y as i32 + gy as i32;
                if px < 0 || py < 0 || px >= width as i32 || py >= height as i32 {
                    return;
                }
                let at = (py as usize * width as usize + px as usize) * 4;
                let alpha = (coverage * 255.0).min(255.0) as u8;
                rgba[at] = color[0];
                rgba[at + 1] = color[1];
                rgba[at + 2] = color[2];
                rgba[at + 3] = alpha;
            });
        }
    }
    let pool = BufferPool::new(width, height, PIXEL_FORMAT_32BGRA, ColorMatrix::Bt709)?;
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        let mut plane = lock.plane_mut(0)?;
        for y in 0..height as usize {
            let row = plane.row_mut(y, width as usize * 4)?;
            for (x, dst) in row.chunks_exact_mut(4).enumerate() {
                let at = (y * width as usize + x) * 4;
                dst.copy_from_slice(&[rgba[at + 2], rgba[at + 1], rgba[at], rgba[at + 3]]);
            }
        }
    }
    Some(out.into_shared())
}

fn sample_bgra(frame: &PixelBuffer, u: f32, v: f32) -> Option<[u8; 4]> {
    let (w, h) = (frame.width(), frame.height());
    let x = (u.clamp(0.0, 1.0) * w.saturating_sub(1) as f32).round() as usize;
    let y = (v.clamp(0.0, 1.0) * h.saturating_sub(1) as f32).round() as usize;
    let lock = frame.lock_read()?;
    let plane = lock.plane(0)?;
    let row = plane.row(y, w * 4);
    let px = row.get(x * 4..x * 4 + 4)?;
    Some([px[2], px[1], px[0], px[3]])
}

fn sample_nv12(frame: &PixelBuffer, u: f32, v: f32) -> Option<[u8; 4]> {
    let (w, h) = (frame.width(), frame.height());
    let x = (u.clamp(0.0, 1.0) * w.saturating_sub(1) as f32).round() as usize;
    let y = (v.clamp(0.0, 1.0) * h.saturating_sub(1) as f32).round() as usize;
    let lock = frame.lock_read()?;
    let y_plane = lock.plane(0)?;
    let uv_plane = lock.plane(1)?;
    let yv = *y_plane.row(y, w).get(x)? as f32;
    let cx = x / 2;
    let cy = y / 2;
    let row = uv_plane.row(cy, uv_plane.width);
    let cb = *row.get(cx * 2)? as f32 - 128.0;
    let cr = *row.get(cx * 2 + 1)? as f32 - 128.0;
    let video_range = frame.pixel_format() == PIXEL_FORMAT_NV12_VIDEO_RANGE;
    let luma = if video_range {
        (yv - 16.0) * 255.0 / 219.0
    } else {
        yv
    };
    let chroma = if video_range { cb * 255.0 / 224.0 } else { cb };
    let chroma_r = if video_range { cr * 255.0 / 224.0 } else { cr };
    let (r, g, b) = if frame.is_bt601() {
        (
            luma + 1.402 * chroma_r,
            luma - 0.3441 * chroma - 0.7141 * chroma_r,
            luma + 1.772 * chroma,
        )
    } else {
        (
            luma + 1.5748 * chroma_r,
            luma - 0.1873 * chroma - 0.4681 * chroma_r,
            luma + 1.8556 * chroma,
        )
    };
    Some([
        r.clamp(0.0, 255.0) as u8,
        g.clamp(0.0, 255.0) as u8,
        b.clamp(0.0, 255.0) as u8,
        255,
    ])
}

fn sample(content: &LayerContent, u: f32, v: f32) -> Option<[u8; 4]> {
    match content {
        LayerContent::Color(value) => {
            let [r, g, b] = rgb(*value);
            Some([r, g, b, 255])
        }
        LayerContent::Frame(frame) if frame.pixel_format() == PIXEL_FORMAT_32BGRA => {
            sample_bgra(frame, u, v)
        }
        LayerContent::Frame(frame) if frame.is_planar() => sample_nv12(frame, u, v),
        _ => None,
    }
}

fn sample_mask_plane(
    mask: &PixelBuffer,
    plane: &platform::cv::Plane<'_>,
    u: f32,
    v: f32,
) -> Option<f32> {
    if mask.pixel_format() != PIXEL_FORMAT_R8 {
        return None;
    }
    let (w, h) = (mask.width(), mask.height());
    if w == 0 || h == 0 {
        return None;
    }
    let x = (u.clamp(0.0, 1.0) * (w - 1) as f32).round() as usize;
    let y = (v.clamp(0.0, 1.0) * (h - 1) as f32).round() as usize;
    let start = y.checked_mul(plane.stride)?.checked_add(x)?;
    plane.data.get(start).map(|value| *value as f32 / 255.0)
}

fn rounded_box(px: f32, py: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let radius = radius.clamp(0.0, half_w.min(half_h));
    let qx = px.abs() - half_w + radius;
    let qy = py.abs() - half_h + radius;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - radius
}

fn smoothstep(edge0: f32, edge1: f32, value: f32) -> f32 {
    let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn shape_adjusted(
    layer: &Layer,
    src_rgb: [f32; 3],
    source_alpha: f32,
    local_x: f32,
    local_y: f32,
) -> Option<([f32; 3], f32)> {
    let px = (local_x - 0.5) * layer.w;
    let py = (local_y - 0.5) * layer.h;
    let shape = layer.fx.shape.unwrap_or(Shape {
        w: layer.w,
        h: layer.h,
        radius: 0.0,
        border: 0.0,
        border_rgb: 0,
    });
    let distance = rounded_box(px, py, shape.w * 0.5, shape.h * 0.5, shape.radius);
    if let Some((blur, shadow_alpha)) = layer.fx.shadow {
        let blur = blur.max(0.5);
        let coverage = 1.0 - smoothstep(-blur, blur, distance);
        let alpha = coverage * shadow_alpha * source_alpha;
        return (alpha > 0.0).then_some(([0.0, 0.0, 0.0], alpha));
    }
    let Some(shape) = layer.fx.shape else {
        return (source_alpha > 0.0).then_some((src_rgb, source_alpha));
    };
    let outer = (0.5 - distance).clamp(0.0, 1.0);
    if shape.border <= 0.0 {
        let alpha = source_alpha * outer;
        return (alpha > 0.0).then_some((src_rgb, alpha));
    }
    let inner = (0.5 - (distance + shape.border)).clamp(0.0, 1.0);
    let ring = (outer - inner).max(0.0);
    let opacity = layer.opacity.clamp(0.0, 1.0);
    let out_alpha = source_alpha * inner + ring * opacity;
    if out_alpha <= 0.000001 {
        return None;
    }
    let [br, bg, bb] = rgb(shape.border_rgb);
    let border = [br as f32 / 255.0, bg as f32 / 255.0, bb as f32 / 255.0];
    let mut out = [0.0f32; 3];
    for i in 0..3 {
        let premul = src_rgb[i] * source_alpha * inner + border[i] * ring * opacity;
        out[i] = premul / out_alpha;
    }
    Some((out, out_alpha))
}

fn blend_layer(dst: &mut [[f32; 4]], width: usize, height: usize, layer: &Layer) {
    let person_lock = layer.fx.person.as_ref().and_then(PixelBuffer::lock_read);
    let person_plane = person_lock.as_ref().and_then(|lock| lock.plane(0));
    let x0 = layer.x.floor().max(0.0) as usize;
    let y0 = layer.y.floor().max(0.0) as usize;
    let x1 = (layer.x + layer.w).ceil().min(width as f32) as usize;
    let y1 = (layer.y + layer.h).ceil().min(height as f32) as usize;
    if x0 >= x1 || y0 >= y1 || layer.w <= 0.0 || layer.h <= 0.0 {
        return;
    }
    let [u0, v0, u1, v1] = layer.region;
    for y in y0..y1 {
        let local_y = (y as f32 + 0.5 - layer.y) / layer.h;
        let v = v0 + local_y.clamp(0.0, 1.0) * (v1 - v0);
        for x in x0..x1 {
            let local_x = (x as f32 + 0.5 - layer.x) / layer.w;
            let u = u0 + local_x.clamp(0.0, 1.0) * (u1 - u0);
            let Some([r, g, b, a]) = sample(&layer.content, u, v) else {
                continue;
            };
            let mut base_alpha = (a as f32 / 255.0) * layer.opacity.clamp(0.0, 1.0);
            if let (Some(mask), Some(plane)) = (&layer.fx.person, &person_plane) {
                let Some(person) = sample_mask_plane(mask, plane, u, v) else {
                    continue;
                };
                base_alpha *= person;
            }
            let rgbf = [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0];
            let Some((srgb, sa)) = shape_adjusted(layer, rgbf, base_alpha, local_x, local_y) else {
                continue;
            };
            let px = &mut dst[y * width + x];
            let da = px[3];
            let inv = 1.0 - sa;
            for (out, src) in px.iter_mut().zip(srgb) {
                *out = src * sa + *out * inv;
            }
            px[3] = sa + da * inv;
        }
    }
}

fn write_bgra(rgba: &[[f32; 4]], width: usize, height: usize) -> Option<PixelBuffer> {
    let pool = BufferPool::new(width as u32, height as u32, PIXEL_FORMAT_32BGRA, ColorMatrix::Bt601)?;
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        let mut plane = lock.plane_mut(0)?;
        for y in 0..height {
            let row = plane.row_mut(y, width * 4)?;
            for x in 0..width {
                let px = rgba[y * width + x];
                let offset = x * 4;
                row[offset] = (px[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                row[offset + 1] = (px[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                row[offset + 2] = (px[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                row[offset + 3] = (px[3].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        }
    }
    Some(out.into_shared())
}

fn write_nv12(
    rgba: &[[f32; 4]],
    width: usize,
    height: usize,
    matrix: ColorMatrix,
    video_range: bool,
) -> Option<PixelBuffer> {
    let format = if video_range {
        PIXEL_FORMAT_NV12_VIDEO_RANGE
    } else {
        PIXEL_FORMAT_NV12_FULL_RANGE
    };
    let pool = BufferPool::new(width as u32, height as u32, format, matrix)?;
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        {
            let mut y_plane = lock.plane_mut(0)?;
            for y in 0..height {
                let row = y_plane.row_mut(y, width)?;
                for (x, dst) in row.iter_mut().enumerate().take(width) {
                    let px = rgba[y * width + x];
                    let (r, g, b) = (px[0], px[1], px[2]);
                    let luma = match matrix {
                        ColorMatrix::Bt709 => 0.2126 * r + 0.7152 * g + 0.0722 * b,
                        ColorMatrix::Bt601 => 0.299 * r + 0.587 * g + 0.114 * b,
                    };
                    let value = if video_range {
                        16.0 + luma * 219.0
                    } else {
                        luma * 255.0
                    };
                    *dst = value.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        {
            let mut uv_plane = lock.plane_mut(1)?;
            let chroma_w = width.div_ceil(2);
            let chroma_h = height.div_ceil(2);
            for cy in 0..chroma_h {
                let row = uv_plane.row_mut(cy, chroma_w * 2)?;
                for cx in 0..chroma_w {
                    // Promedia el bloque 2×2 disponible; evita el parpadeo cromático
                    // de muestrear sólo el píxel superior izquierdo en texto fino.
                    let mut sum = [0.0f32; 3];
                    let mut count = 0.0f32;
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let (x, y) = (cx * 2 + dx, cy * 2 + dy);
                            if x < width && y < height {
                                let px = rgba[y * width + x];
                                sum[0] += px[0];
                                sum[1] += px[1];
                                sum[2] += px[2];
                                count += 1.0;
                            }
                        }
                    }
                    let (r, g, b) = (sum[0] / count, sum[1] / count, sum[2] / count);
                    let (luma, cb_scale, cr_scale) = match matrix {
                        ColorMatrix::Bt709 => {
                            (0.2126 * r + 0.7152 * g + 0.0722 * b, 1.8556, 1.5748)
                        }
                        ColorMatrix::Bt601 => (0.299 * r + 0.587 * g + 0.114 * b, 1.772, 1.402),
                    };
                    let mut cb = (b - luma) / cb_scale;
                    let mut cr = (r - luma) / cr_scale;
                    if video_range {
                        cb *= 224.0 / 255.0;
                        cr *= 224.0 / 255.0;
                    }
                    row[cx * 2] = (128.0 + cb * 255.0).round().clamp(0.0, 255.0) as u8;
                    row[cx * 2 + 1] = (128.0 + cr * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
    Some(out.into_shared())
}

fn render_layers(layers: &[Layer], width: u32, height: u32, target: Target) -> Option<PixelBuffer> {
    let (width, height) = (width as usize, height as usize);
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return None;
    }
    let mut rgba = vec![[0.0f32; 4]; width * height];
    for layer in layers {
        blend_layer(&mut rgba, width, height, layer);
    }
    match target {
        Target::Program => write_nv12(&rgba, width, height, ColorMatrix::Bt709, true),
        Target::Preview(..) => write_bgra(&rgba, width, height),
    }
}

/// Tamaño natural de una imagen de archivo.
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    let (w, h) = image::image_dimensions(path).ok()?;
    Some((w as f32, h as f32))
}

/// Medida de una cuenta atrás con la rasterización CPU (fuentes del sistema).
pub fn countdown_size(countdown: &Countdown) -> Option<(f32, f32)> {
    let style = &countdown.style;
    let mut width = 0.0f32;
    let mut height = 0.0f32;
    for text in countdown.layout_texts() {
        let (w, h) = measure_text(&text, style.size)?;
        width = width.max(w);
        height = height.max(h);
    }
    let pad = if style.background {
        style.bg_padding.max(0.0) * 2.0
    } else {
        0.0
    };
    Some((width + pad, height + pad))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Mask, Source, SourceKind};

    fn vulkan_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap()
    }

    fn bgra_frame(width: u32, height: u32, rgba: [u8; 4]) -> PixelBuffer {
        let pool = BufferPool::new(width, height, PIXEL_FORMAT_32BGRA, ColorMatrix::Bt709).unwrap();
        let mut out = pool.next_mut().unwrap();
        {
            let mut lock = out.lock().unwrap();
            let mut plane = lock.plane_mut(0).unwrap();
            for y in 0..height as usize {
                let row = plane.row_mut(y, width as usize * 4).unwrap();
                for px in row.chunks_exact_mut(4) {
                    px.copy_from_slice(&[rgba[2], rgba[1], rgba[0], rgba[3]]);
                }
            }
        }
        out.into_shared()
    }

    fn luma(frame: &PixelBuffer, x: usize, y: usize) -> u8 {
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        plane.row(y, frame.width())[x]
    }

    #[test]
    fn preview_scales_the_entire_canvas_instead_of_clipping_the_far_edge() {
        let mut compositor = Compositor::new(GpuResources { vulkan: None });
        compositor.set_canvas(128, 72);
        let background = layer(LayerContent::Color(0xFF0000), 0.0, 0.0, 128.0, 72.0, 1.0);
        let marker = layer(LayerContent::Color(0x00FF00), 96.0, 48.0, 32.0, 24.0, 1.0);
        let (preview, _) = compositor.render_frame(&[background, marker], Target::Preview(64, 36), None).unwrap();
        let lock = preview.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        assert_eq!(&plane.row(4, 256)[16..20], &[0, 0, 255, 255]);
        assert_eq!(&plane.row(30, 256)[240..244], &[0, 255, 0, 255]);
    }

    #[test]
    fn compose_shape_effects_and_cpu_renderer_draws_them() {
        let mut scene = Scene::new("Efectos");
        let mut source = Source::new(
            "Pantalla",
            SourceKind::Display {
                display_id: 1,
                show_cursor: false,
                uuid: None,
            },
            (64, 64),
        );
        source.x = 16.0;
        source.y = 16.0;
        source.w = 32.0;
        source.h = 32.0;
        source.effects.mask = Mask::Rounded;
        source.effects.radius = 8.0;
        source.effects.border_width = 4.0;
        source.effects.border_rgb = 0xffffff;
        source.effects.shadow = true;
        scene.sources.push(source);

        let mut compositor = Compositor::new(GpuResources { vulkan: None });
        compositor.set_canvas(64, 64);
        let frame = bgra_frame(32, 32, [255, 0, 0, 255]);
        let layers = compositor.compose(&scene, |_| {
            Some(SourceFrame {
                frame: frame.clone(),
                person: None,
            })
        });
        assert_eq!(layers.len(), 2, "sombra + contenido");
        assert!(layers[0].fx.shadow.is_some());
        assert!(layers[1].fx.shape.is_some());

        let out = render_layers(&layers, 64, 64, Target::Program).unwrap();
        let outside = luma(&out, 2, 2);
        let border = luma(&out, 18, 32);
        let center = luma(&out, 32, 32);
        assert!(outside <= 40, "fuera debería quedar oscuro: {outside}");
        assert!(border > 190, "borde blanco inesperado: {border}");
        assert!(
            (50..=80).contains(&center),
            "centro rojo inesperado: {center}"
        );
    }

    #[test]
    fn vulkan_renderer_draws_shape_effects_when_available() {
        let _serial = vulkan_test_lock();
        let Some(resources) = GpuResources::prepare() else {
            return;
        };
        if resources.vulkan.is_none() {
            return;
        }
        let mut scene = Scene::new("Efectos Vulkan");
        let mut source = Source::new(
            "Pantalla",
            SourceKind::Display {
                display_id: 1,
                show_cursor: false,
                uuid: None,
            },
            (64, 64),
        );
        source.x = 16.0;
        source.y = 16.0;
        source.w = 32.0;
        source.h = 32.0;
        source.effects.mask = Mask::Rounded;
        source.effects.radius = 8.0;
        source.effects.border_width = 4.0;
        source.effects.border_rgb = 0xffffff;
        source.effects.shadow = true;
        scene.sources.push(source);

        let mut compositor = Compositor::new(resources);
        compositor.set_canvas(64, 64);
        let frame = bgra_frame(32, 32, [255, 0, 0, 255]);
        let layers = compositor.compose(&scene, |_| {
            Some(SourceFrame {
                frame: frame.clone(),
                person: None,
            })
        });
        let out = compositor.render(&layers, Target::Program).unwrap();
        let border = luma(&out, 18, 32);
        let center = luma(&out, 32, 32);
        assert!(border > 190, "borde Vulkan inesperado: {border}");
        assert!(
            (50..=80).contains(&center),
            "centro Vulkan inesperado: {center}"
        );
        drop(compositor);
        platform::vulkan_shared::shutdown();
    }

    fn r8_half_mask(width: u32, height: u32) -> PixelBuffer {
        let pool = BufferPool::new(width, height, PIXEL_FORMAT_R8, ColorMatrix::Bt709).unwrap();
        let mut out = pool.next_mut().unwrap();
        {
            let mut lock = out.lock().unwrap();
            let mut plane = lock.plane_mut(0).unwrap();
            for y in 0..height as usize {
                let row = plane.row_mut(y, width as usize).unwrap();
                row[..width as usize / 2].fill(0);
                row[width as usize / 2..].fill(255);
            }
        }
        out.into_shared()
    }

    fn cutout_layers() -> Vec<Layer> {
        let background = layer(LayerContent::Color(0xff0000), 0.0, 0.0, 16.0, 16.0, 1.0);
        let mut foreground = layer(
            LayerContent::Frame(bgra_frame(16, 16, [0, 0, 255, 255])),
            0.0,
            0.0,
            16.0,
            16.0,
            1.0,
        );
        foreground.fx.person = Some(r8_half_mask(16, 16));
        vec![background, foreground]
    }

    #[test]
    fn cpu_renderer_applies_person_cutout() {
        let out = render_layers(&cutout_layers(), 16, 16, Target::Program).unwrap();
        let left = luma(&out, 2, 8);
        let right = luma(&out, 13, 8);
        assert!(
            left > right + 15,
            "la máscara CPU no recortó: izquierda {left}, derecha {right}"
        );
    }

    #[test]
    fn vulkan_renderer_applies_person_cutout_when_available() {
        let _serial = vulkan_test_lock();
        let Some(resources) = GpuResources::prepare() else {
            return;
        };
        if resources.vulkan.is_none() {
            return;
        }
        let mut compositor = Compositor::new(resources);
        compositor.set_canvas(16, 16);
        let out = compositor
            .render(&cutout_layers(), Target::Program)
            .unwrap();
        let left = luma(&out, 2, 8);
        let right = luma(&out, 13, 8);
        assert!(
            left > right + 15,
            "la máscara Vulkan no recortó: izquierda {left}, derecha {right}"
        );
        drop(compositor);
        platform::vulkan_shared::shutdown();
    }

    fn nv12_frame(width: u32, height: u32, luma: u8, cb: u8, cr: u8) -> PixelBuffer {
        let pool = BufferPool::new(
            width,
            height,
            PIXEL_FORMAT_NV12_VIDEO_RANGE,
            ColorMatrix::Bt709,
        )
        .unwrap();
        let mut out = pool.next_mut().unwrap();
        {
            let mut lock = out.lock().unwrap();
            {
                let mut plane = lock.plane_mut(0).unwrap();
                for y in 0..height as usize {
                    plane.row_mut(y, width as usize).unwrap().fill(luma);
                }
            }
            {
                let mut plane = lock.plane_mut(1).unwrap();
                for y in 0..height.div_ceil(2) as usize {
                    let row = plane.row_mut(y, width.div_ceil(2) as usize * 2).unwrap();
                    for px in row.chunks_exact_mut(2) {
                        px[0] = cb;
                        px[1] = cr;
                    }
                }
            }
        }
        out.into_shared()
    }

    #[test]
    fn vulkan_renderer_accepts_person_cutout_on_nv12_input() {
        let _serial = vulkan_test_lock();
        let Some(resources) = GpuResources::prepare() else {
            return;
        };
        let Some(vulkan) = resources.vulkan.clone() else {
            return;
        };
        let background = layer(LayerContent::Color(0xff0000), 0.0, 0.0, 16.0, 16.0, 1.0);
        let mut foreground = layer(
            // Azul BT.709 en rango vídeo; sólo importa el contraste de luma.
            LayerContent::Frame(nv12_frame(16, 16, 32, 239, 118)),
            0.0,
            0.0,
            16.0,
            16.0,
            1.0,
        );
        foreground.fx.person = Some(r8_half_mask(16, 16));
        let layers = vec![background, foreground];
        let out = match render_layers_vulkan(&vulkan, &layers, 16, 16, Target::Program, false) {
            Ok(out) => out,
            Err(VulkanRenderError::Unsupported) => {
                panic!("Vulkan rechazó una máscara de persona sobre NV12")
            }
            Err(VulkanRenderError::Failed(error)) => {
                panic!("Vulkan falló con NV12+máscara: {error}")
            }
        };
        let left = luma(&out, 2, 8);
        let right = luma(&out, 13, 8);
        assert!(
            left > right + 10,
            "la máscara Vulkan/NV12 no recortó: izquierda {left}, derecha {right}"
        );
        drop(vulkan);
        platform::vulkan_shared::shutdown();
    }
}
