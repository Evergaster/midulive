//! Compositor offscreen sobre Vulkan usando wgpu.
//!
//! La API acepta capas CPU (BGRA/NV12/color) y devuelve NV12 en memoria. Las
//! conversiones de color y el alpha blending se hacen en GPU; la lectura final
//! a CPU existe porque el codificador actual es OpenH264. Cuando haya Vulkan
//! Video/DMA-BUF, las mismas texturas de entrada y la salida planar podrán
//! permanecer en GPU sin cambiar la semántica de las capas.

use bytemuck::{Pod, Zeroable};
use std::collections::HashMap;
use wgpu::util::DeviceExt;

/// Plano BGRA de entrada, en bytes CPU.
#[derive(Clone, Copy, Debug)]
pub struct BgraPlane<'a> {
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: usize,
}

/// Planos NV12 de entrada, en bytes CPU.
#[derive(Clone, Copy, Debug)]
pub struct Nv12Planes<'a> {
    pub y: &'a [u8],
    pub uv: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub y_stride: usize,
    pub uv_stride: usize,
    /// `true` para luma 16..235/chroma 16..240; `false` para rango completo.
    pub video_range: bool,
    /// `true` para BT.601; `false` para BT.709.
    pub bt601: bool,
}

/// Plano R8 de una máscara de persona, en bytes CPU.
#[derive(Clone, Copy, Debug)]
pub struct MaskPlane<'a> {
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: usize,
}

/// Contenido rasterizable de una capa.
#[derive(Clone, Debug)]
pub enum VulkanLayerContent<'a> {
    /// RGB empaquetado como 0xRRGGBB, opaco.
    Color(u32),
    Bgra(BgraPlane<'a>),
    /// Textura BGRA/RGBA ya residente en este mismo dispositivo wgpu/Vulkan.
    BgraTexture(wgpu::Texture),
    Nv12(Nv12Planes<'a>),
}

/// Forma de recorte/borde en píxeles del lienzo.
#[derive(Clone, Copy, Debug)]
pub struct VulkanShape {
    pub w: f32,
    pub h: f32,
    pub radius: f32,
    pub border: f32,
    pub border_rgb: u32,
}

/// Sombra proyectada por una capa. `blur` y `alpha` están en coordenadas del lienzo.
#[derive(Clone, Copy, Debug)]
pub struct VulkanShadow {
    pub blur: f32,
    pub alpha: f32,
}

/// Capa en coordenadas de píxel del lienzo. `region` es el recorte UV [u0,v0,u1,v1].
#[derive(Clone, Debug)]
pub struct VulkanLayer<'a> {
    pub content: VulkanLayerContent<'a>,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub opacity: f32,
    pub region: [f32; 4],
    pub shape: Option<VulkanShape>,
    pub shadow: Option<VulkanShadow>,
    /// Máscara R8 alineada con el UV del contenido; recorta a la persona.
    pub person: Option<MaskPlane<'a>>,
}

/// NV12 devuelto en disposición compacta: plano Y seguido del plano UV.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nv12FrameData {
    pub width: u32,
    pub height: u32,
    pub y_stride: usize,
    pub uv_stride: usize,
    pub uv_offset: usize,
    pub data: Vec<u8>,
}

impl Nv12FrameData {
    pub fn y_plane(&self) -> &[u8] {
        &self.data[..self.uv_offset]
    }

    pub fn uv_plane(&self) -> &[u8] {
        &self.data[self.uv_offset..]
    }
}

/// Salida BGRA leída de GPU para preview. `stride` está alineado a 256 bytes,
/// igual que los pools CPU usados para subir frames a wgpu.
pub struct BgraFrameData {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub stride: usize,
}

/// Contexto persistente de composición Vulkan/wgpu.
pub struct VulkanCompositor {
    // Rust destruye los campos en orden de declaración. Los recursos hijos deben
    // liberarse antes que `queue`/`device`; en NVIDIA, si un bind group queda como
    // última referencia del contexto wgpu, el driver puede segfaultar al salir.
    targets: HashMap<(u32, u32, bool, bool), TargetResources>,
    retired_targets: Vec<TargetResources>,
    retired_frames: Vec<(wgpu::SubmissionIndex, FrameKeepalive)>,
    color_pipeline: wgpu::RenderPipeline,
    bgra_pipeline: wgpu::RenderPipeline,
    nv12_pipeline: wgpu::RenderPipeline,
    convert_pipeline: wgpu::ComputePipeline,
    uv_convert_pipeline: wgpu::ComputePipeline,
    uniform_layout: wgpu::BindGroupLayout,
    bgra_layout: wgpu::BindGroupLayout,
    nv12_layout: wgpu::BindGroupLayout,
    convert_layout: wgpu::BindGroupLayout,
    dummy_mask_texture: wgpu::Texture,
    sampler: wgpu::Sampler,
    queue: wgpu::Queue,
    device: wgpu::Device,
    adapter_name: String,
}

impl Drop for VulkanCompositor {
    fn drop(&mut self) {
        // La salida zero-copy no espera cada submission frame a frame. Antes de
        // destruir targets/vistas persistentes hay que dejar que la cola termine;
        // si no, wgpu puede resolver una vista ya destruida al finalizar comandos.
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
    }
}

#[allow(dead_code)]
struct FrameKeepalive {
    buffers: Vec<wgpu::Buffer>,
    textures: Vec<wgpu::Texture>,
    views: Vec<wgpu::TextureView>,
    bind_groups: Vec<wgpu::BindGroup>,
}

struct TargetResources {
    color_texture: wgpu::Texture,
    _params_buffer: wgpu::Buffer,
    color_view: wgpu::TextureView,
    nv12_buffer: wgpu::Buffer,
    readback_buffer: wgpu::Buffer,
    bgra_readback_buffer: Option<wgpu::Buffer>,
    convert_bind_group: wgpu::BindGroup,
    y_stride: usize,
    uv_stride: usize,
    chroma_width: usize,
    chroma_height: usize,
    byte_len: usize,
}

impl VulkanCompositor {
    /// Inicializa un dispositivo Vulkan sin surface. Falla si el sistema sólo
    /// ofrece GL u otro backend: la ruta de composición de este módulo debe ser Vulkan.
    pub fn new() -> Result<Self, String> {
        let shared = crate::vulkan_shared::shared()?;
        let device = shared.device.clone();
        let queue = shared.queue.clone();
        let adapter_name = shared.adapter_name.clone();
        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("midulive-layer-uniform-layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let bgra_layout = textured_layout(&device, "midulive-bgra-layout", false);
        let nv12_layout = textured_layout(&device, "midulive-nv12-layout", true);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("midulive-compositor-shaders"),
            source: wgpu::ShaderSource::Wgsl(SHADERS.into()),
        });
        let target = wgpu::ColorTargetState {
            format: wgpu::TextureFormat::Bgra8Unorm,
            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
            write_mask: wgpu::ColorWrites::ALL,
        };
        let color_pipeline = render_pipeline(
            &device,
            &shader,
            "color",
            &[&uniform_layout],
            "fs_color",
            &target,
        );
        let bgra_pipeline = render_pipeline(
            &device,
            &shader,
            "bgra",
            &[&bgra_layout],
            "fs_bgra",
            &target,
        );
        let nv12_pipeline = render_pipeline(
            &device,
            &shader,
            "nv12",
            &[&nv12_layout],
            "fs_nv12",
            &target,
        );

        let convert_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("midulive-nv12-convert-layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let convert_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("midulive-nv12-convert-pipeline-layout"),
                bind_group_layouts: &[Some(&convert_layout)],
                immediate_size: 0,
            });
        let convert_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("midulive-nv12-convert-pipeline"),
            layout: Some(&convert_pipeline_layout),
            module: &shader,
            entry_point: Some("cs_y"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        // Las entradas de luma y croma comparten layout pero son pipelines
        // separadas para evitar branching por workgroup.
        let convert_uv_pipeline =
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("midulive-nv12-convert-uv-pipeline"),
                layout: Some(&convert_pipeline_layout),
                module: &shader,
                entry_point: Some("cs_uv"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("midulive-linear-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let dummy_mask_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("midulive-opaque-person-mask"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &dummy_mask_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &[255u8; 256],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        Ok(Self {
            targets: HashMap::new(),
            retired_targets: Vec::new(),
            retired_frames: Vec::new(),
            color_pipeline,
            bgra_pipeline,
            nv12_pipeline,
            convert_pipeline,
            uv_convert_pipeline: convert_uv_pipeline,
            uniform_layout,
            bgra_layout,
            nv12_layout,
            convert_layout,
            dummy_mask_texture,
            sampler,
            queue,
            device,
            adapter_name,
        })
    }

    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    /// Rasteriza capas y devuelve la textura BGRA del dispositivo compartido,
    /// sin readback ni conversión CPU. Vulkan Video la convierte a NV12 en GPU.
    pub fn render_rgba_texture(
        &mut self,
        width: u32,
        height: u32,
        layers: &[VulkanLayer<'_>],
        bt601: bool,
        video_range: bool,
    ) -> Result<wgpu::Texture, String> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return Err(format!("tamaño de lienzo no admitido {width}x{height}"));
        }
        self.reclaim_in_flight()?;
        if !self
            .targets
            .contains_key(&(width, height, bt601, video_range))
            && self.targets.len() >= 4
        {
            self.retire_current_targets();
        }
        self.ensure_target(width, height, bt601, video_range)?;
        let (texture, submission, keepalive) = {
            let target = self
                .targets
                .get(&(width, height, bt601, video_range))
                .ok_or("target Vulkan no inicializado")?;
            let (submission, keepalive) = self.render_color_layers(width, height, layers, target)?;
            (target.color_texture.clone(), submission, keepalive)
        };
        self.retired_frames.push((submission, keepalive));
        Ok(texture)
    }

    /// Rasteriza capas y lee el target BGRA para preview. Sigue siendo una
    /// copia GPU→CPU, pero evita la conversión compute a NV12 y la posterior
    /// conversión flotante YUV→RGB en la UI.
    pub fn render_bgra(
        &mut self,
        width: u32,
        height: u32,
        layers: &[VulkanLayer<'_>],
        bt601: bool,
        video_range: bool,
    ) -> Result<BgraFrameData, String> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return Err(format!("tamaño de lienzo no admitido {width}x{height}"));
        }
        if !self
            .targets
            .contains_key(&(width, height, bt601, video_range))
            && self.targets.len() >= 4
        {
            self.retire_current_targets();
        }
        self.ensure_target(width, height, bt601, video_range)?;
        let target = self
            .targets
            .get(&(width, height, bt601, video_range))
            .ok_or("target Vulkan no inicializado")?;
        let bgra_readback_buffer = target
            .bgra_readback_buffer
            .as_ref()
            .ok_or("target BGRA Vulkan sin readback")?;
        let (render_submission, render_keepalive) =
            self.render_color_layers(width, height, layers, target)?;
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(render_submission),
                timeout: Some(std::time::Duration::from_secs(10)),
            })
            .map_err(|error| format!("falló la espera del render Vulkan: {error}"))?;
        drop(render_keepalive);
        self.retired_frames.clear();
        self.retired_targets.clear();

        let stride = align(width as usize * 4, 256);
        let byte_len = stride * height as usize;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("midulive-bgra-readback-encoder"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target.color_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: bgra_readback_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride as u32),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let submission = self.queue.submit(std::iter::once(encoder.finish()));
        let (sender, receiver) = std::sync::mpsc::channel();
        bgra_readback_buffer
            .slice(..byte_len as u64)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(std::time::Duration::from_secs(10)),
            })
            .map_err(|error| format!("falló la espera del readback BGRA Vulkan: {error}"))?;
        receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .map_err(|error| format!("no llegó el mapeo BGRA Vulkan: {error}"))?
            .map_err(|error| format!("no se pudo mapear la salida BGRA Vulkan: {error}"))?;
        let mapped = bgra_readback_buffer
            .slice(..byte_len as u64)
            .get_mapped_range()
            .map_err(|error| format!("rango mapeado BGRA no disponible: {error}"))?;
        let data = mapped[..byte_len].to_vec();
        drop(mapped);
        bgra_readback_buffer.unmap();
        Ok(BgraFrameData { width, height, data, stride })
    }

    /// Rasteriza capas y convierte el resultado a NV12 compacto. `bt601` y
    /// `video_range` describen la salida (Program usa BT.709/vídeo; preview BT.601/completo).
    pub fn render_nv12(
        &mut self,
        width: u32,
        height: u32,
        layers: &[VulkanLayer<'_>],
        bt601: bool,
        video_range: bool,
    ) -> Result<Nv12FrameData, String> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return Err(format!("tamaño de lienzo no admitido {width}x{height}"));
        }
        let uv_convert_pipeline = self.uv_convert_pipeline.clone();
        // Las dimensiones de preview pueden cambiar al redimensionar la ventana;
        // limita los targets persistentes para no acumular VRAM sin cota.
        if !self
            .targets
            .contains_key(&(width, height, bt601, video_range))
            && self.targets.len() >= 4
        {
            self.retire_current_targets();
        }
        self.ensure_target(width, height, bt601, video_range)?;
        let target = self
            .targets
            .get(&(width, height, bt601, video_range))
            .ok_or("target Vulkan no inicializado")?;

        let (render_submission, render_keepalive) =
            self.render_color_layers(width, height, layers, target)?;
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(render_submission),
                timeout: Some(std::time::Duration::from_secs(10)),
            })
            .map_err(|error| format!("falló la espera del render Vulkan: {error}"))?;
        drop(render_keepalive);
        self.retired_frames.clear();
        self.retired_targets.clear();
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("midulive-nv12-convert-encoder"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("midulive-nv12-convert-pass"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.convert_pipeline);
            pass.set_bind_group(0, &target.convert_bind_group, &[]);
            pass.dispatch_workgroups(div_ceil(width, 4 * 8), div_ceil(height, 8), 1);
            pass.set_pipeline(&uv_convert_pipeline);
            pass.set_bind_group(0, &target.convert_bind_group, &[]);
            pass.dispatch_workgroups(
                div_ceil(target.chroma_width as u32, 2 * 8),
                div_ceil(target.chroma_height as u32, 8),
                1,
            );
        }
        encoder.copy_buffer_to_buffer(
            &target.nv12_buffer,
            0,
            &target.readback_buffer,
            0,
            target.byte_len as u64,
        );
        let submission = self.queue.submit(std::iter::once(encoder.finish()));
        let (sender, receiver) = std::sync::mpsc::channel();
        target
            .readback_buffer
            .slice(..target.byte_len as u64)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(std::time::Duration::from_secs(10)),
            })
            .map_err(|error| format!("falló la espera del compositor Vulkan: {error}"))?;
        receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .map_err(|error| format!("no llegó el mapeo Vulkan: {error}"))?
            .map_err(|error| format!("no se pudo mapear la salida NV12 Vulkan: {error}"))?;
        let mapped = target
            .readback_buffer
            .slice(..target.byte_len as u64)
            .get_mapped_range()
            .map_err(|error| format!("rango mapeado NV12 no disponible: {error}"))?;
        let out = compact_nv12(
            &mapped,
            width,
            height,
            target.y_stride,
            target.uv_stride,
            target.chroma_width,
            target.chroma_height,
        );
        drop(mapped);
        target.readback_buffer.unmap();
        Ok(out)
    }

    /// Rasteriza las capas en el target BGRA persistente. Los recursos temporales
    /// pueden soltarse tras `submit`: wgpu conserva las referencias internas hasta
    /// completar el comando en GPU.
    fn render_color_layers(
        &self,
        width: u32,
        height: u32,
        layers: &[VulkanLayer<'_>],
        target: &TargetResources,
    ) -> Result<(wgpu::SubmissionIndex, FrameKeepalive), String> {
        // wgpu no conserva siempre las vistas/bind groups temporales hasta ejecutar
        // el comando (se reprodució como `TextureViewId` inexistente). El caller
        // los retiene hasta esperar la submission o durante unos pocos frames.

        let mut keepalive_buffers: Vec<wgpu::Buffer> = Vec::new();
        let mut keepalive_textures: Vec<wgpu::Texture> = Vec::new();
        let mut keepalive_views: Vec<wgpu::TextureView> = Vec::new();
        let mut keepalive_bind_groups: Vec<wgpu::BindGroup> = Vec::new();
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("midulive-vulkan-compositor-encoder"),
            });
        // Una variante de Twitch puede recomponer la salida Program sobre sí misma.
        // Vulkan prohíbe muestrear la textura que simultáneamente es attachment;
        // copia esa entrada a una textura temporal dentro de GPU.
        let self_input_copy = layers
            .iter()
            .find_map(|layer| match &layer.content {
                VulkanLayerContent::BgraTexture(texture) if *texture == target.color_texture => {
                    Some(texture.clone())
                }
                _ => None,
            })
            .map(|texture| {
                let copy = self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("midulive-vulkan-self-input-copy"),
                    size: texture.size(),
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: texture.format(),
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                encoder.copy_texture_to_texture(
                    texture.as_image_copy(),
                    copy.as_image_copy(),
                    texture.size(),
                );
                copy
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("midulive-layer-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.color_view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            for layer in layers {
                if layer.w <= 0.0 || layer.h <= 0.0 || layer.opacity <= 0.0 {
                    continue;
                }
                let uniform = layer_uniform(layer, width, height);
                let uniform_buffer =
                    self.device
                        .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                            label: Some("midulive-layer-uniform"),
                            contents: bytemuck::bytes_of(&uniform),
                            usage: wgpu::BufferUsages::UNIFORM,
                        });
                keepalive_buffers.push(uniform_buffer.clone());
                let mask_texture = if let Some(mask) = layer.person {
                    let Some(texture) = self.upload_r8(mask) else {
                        continue;
                    };
                    texture
                } else {
                    self.dummy_mask_texture.clone()
                };
                let mask_view = mask_texture.create_view(&wgpu::TextureViewDescriptor::default());
                keepalive_textures.push(mask_texture.clone());
                keepalive_views.push(mask_view.clone());
                match &layer.content {
                    VulkanLayerContent::Color(_) => {
                        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("midulive-color-bind-group"),
                            layout: &self.uniform_layout,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: uniform_buffer.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 3,
                                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 4,
                                    resource: wgpu::BindingResource::TextureView(&mask_view),
                                },
                            ],
                        });
                        keepalive_bind_groups.push(bind.clone());
                        pass.set_pipeline(&self.color_pipeline);
                        pass.set_bind_group(0, &bind, &[]);
                        pass.draw(0..4, 0..1);
                    }
                    VulkanLayerContent::Bgra(plane) => {
                        let Some(texture) = self.upload_bgra(*plane) else {
                            continue;
                        };
                        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("midulive-bgra-bind-group"),
                            layout: &self.bgra_layout,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: uniform_buffer.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu::BindingResource::TextureView(&view),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 3,
                                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 4,
                                    resource: wgpu::BindingResource::TextureView(&mask_view),
                                },
                            ],
                        });
                        keepalive_textures.push(texture.clone());
                        keepalive_views.push(view.clone());
                        keepalive_bind_groups.push(bind.clone());
                        pass.set_pipeline(&self.bgra_pipeline);
                        pass.set_bind_group(0, &bind, &[]);
                        pass.draw(0..4, 0..1);
                    }
                    VulkanLayerContent::BgraTexture(texture) => {
                        let texture = if *texture == target.color_texture {
                            self_input_copy.clone().unwrap_or_else(|| texture.clone())
                        } else {
                            texture.clone()
                        };
                        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("midulive-bgra-texture-bind-group"),
                            layout: &self.bgra_layout,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: uniform_buffer.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu::BindingResource::TextureView(&view),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 3,
                                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 4,
                                    resource: wgpu::BindingResource::TextureView(&mask_view),
                                },
                            ],
                        });
                        keepalive_textures.push(texture.clone());
                        keepalive_views.push(view.clone());
                        keepalive_bind_groups.push(bind.clone());
                        pass.set_pipeline(&self.bgra_pipeline);
                        pass.set_bind_group(0, &bind, &[]);
                        pass.draw(0..4, 0..1);
                    }
                    VulkanLayerContent::Nv12(planes) => {
                        let Some((y_texture, uv_texture)) = self.upload_nv12(*planes) else {
                            continue;
                        };
                        let y_view = y_texture.create_view(&wgpu::TextureViewDescriptor::default());
                        let uv_view =
                            uv_texture.create_view(&wgpu::TextureViewDescriptor::default());
                        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("midulive-nv12-bind-group"),
                            layout: &self.nv12_layout,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: uniform_buffer.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu::BindingResource::TextureView(&y_view),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 2,
                                    resource: wgpu::BindingResource::TextureView(&uv_view),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 3,
                                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 4,
                                    resource: wgpu::BindingResource::TextureView(&mask_view),
                                },
                            ],
                        });
                        keepalive_textures.push(y_texture.clone());
                        keepalive_textures.push(uv_texture.clone());
                        keepalive_views.push(y_view.clone());
                        keepalive_views.push(uv_view.clone());
                        keepalive_bind_groups.push(bind.clone());
                        pass.set_pipeline(&self.nv12_pipeline);
                        pass.set_bind_group(0, &bind, &[]);
                        pass.draw(0..4, 0..1);
                    }
                }
            }
        }
        // wgpu/llvmpipe no garantiza de forma fiable la visibilidad render→compute
        // dentro de la misma submission (se observaron frames negros aleatorios).
        // La primera versión prioriza exactitud: separa las submissions y espera
        // a la rasterización antes de convertir a NV12. Cuando se implementen
        // barreras/recursos persistentes con ash podrá eliminarse esta espera.
        if let Some(copy) = self_input_copy {
            keepalive_textures.push(copy);
        }
        let render_submission = self.queue.submit(std::iter::once(encoder.finish()));
        Ok((
            render_submission,
            FrameKeepalive {
                buffers: keepalive_buffers,
                textures: keepalive_textures,
                views: keepalive_views,
                bind_groups: keepalive_bind_groups,
            },
        ))
    }

    fn retire_current_targets(&mut self) {
        let old_targets = std::mem::take(&mut self.targets);
        self.retired_targets.extend(old_targets.into_values());
    }

    fn reclaim_in_flight(&mut self) -> Result<(), String> {
        let idle = self
            .device
            .poll(wgpu::PollType::Poll)
            .map(|status| status.is_queue_empty())
            .map_err(|error| format!("falló el sondeo del compositor Vulkan: {error}"))?;
        if !idle {
            if self.retired_frames.len() < 3 {
                return Ok(());
            }
            let (submission, _) = self.retired_frames.last().expect("submissions en vuelo");
            self.device.poll(wgpu::PollType::Wait {
                submission_index: Some(submission.clone()),
                timeout: Some(std::time::Duration::from_secs(10)),
            }).map_err(|error| format!("falló la espera de recursos Vulkan en vuelo: {error}"))?;
        }
        self.retired_frames.clear();
        self.retired_targets.clear();
        Ok(())
    }

    fn ensure_target(
        &mut self,
        width: u32,
        height: u32,
        bt601: bool,
        video_range: bool,
    ) -> Result<(), String> {
        if self
            .targets
            .contains_key(&(width, height, bt601, video_range))
        {
            return Ok(());
        }
        let color_texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("midulive-vulkan-color-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let y_stride = align(width as usize, 4);
        let chroma_width = width.div_ceil(2) as usize;
        let chroma_height = height.div_ceil(2) as usize;
        let uv_stride = align(chroma_width * 2, 4);
        let byte_len = y_stride * height as usize + uv_stride * chroma_height;
        let nv12_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("midulive-nv12-storage"),
            size: byte_len as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("midulive-nv12-readback"),
            size: byte_len as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let bgra_stride = align(width as usize * 4, 256);
        let bgra_readback_buffer = (bt601 && !video_range).then(|| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("midulive-bgra-readback"),
                size: (bgra_stride * height as usize) as u64,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            })
        });
        let params = ConvertParams {
            width,
            height,
            y_stride: y_stride as u32,
            uv_stride: uv_stride as u32,
            chroma_width: chroma_width as u32,
            chroma_height: chroma_height as u32,
            flags: u32::from(bt601) | (u32::from(video_range) << 1),
            _pad: 0,
        };
        let params_buffer = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("midulive-convert-params"),
                contents: bytemuck::bytes_of(&params),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let convert_bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("midulive-convert-bind-group"),
            layout: &self.convert_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&color_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: nv12_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: params_buffer.as_entire_binding(),
                },
            ],
        });
        self.targets.insert(
            (width, height, bt601, video_range),
            TargetResources {
                color_texture,
                _params_buffer: params_buffer,
                color_view,
                nv12_buffer,
                readback_buffer,
                bgra_readback_buffer,
                convert_bind_group,
                y_stride,
                uv_stride,
                chroma_width,
                chroma_height,
                byte_len,
            },
        );
        Ok(())
    }

    fn upload_bgra(&self, plane: BgraPlane<'_>) -> Option<wgpu::Texture> {
        if plane.width == 0 || plane.height == 0 || plane.stride < plane.width as usize * 4 {
            return None;
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("midulive-bgra-input"),
            size: wgpu::Extent3d {
                width: plane.width,
                height: plane.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        upload_texture(
            &self.queue,
            &texture,
            plane.data,
            plane.stride,
            plane.width as usize * 4,
            plane.height as usize,
        )?;
        Some(texture)
    }

    fn upload_r8(&self, plane: MaskPlane<'_>) -> Option<wgpu::Texture> {
        if plane.width == 0 || plane.height == 0 || plane.stride < plane.width as usize {
            return None;
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("midulive-person-mask-input"),
            size: wgpu::Extent3d {
                width: plane.width,
                height: plane.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        upload_texture(
            &self.queue,
            &texture,
            plane.data,
            plane.stride,
            plane.width as usize,
            plane.height as usize,
        )?;
        Some(texture)
    }

    fn upload_nv12(&self, planes: Nv12Planes<'_>) -> Option<(wgpu::Texture, wgpu::Texture)> {
        if planes.width == 0
            || planes.height == 0
            || planes.y_stride < planes.width as usize
            || planes.uv_stride < planes.width.div_ceil(2) as usize * 2
        {
            return None;
        }
        let make = |width, height, format, label| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let chroma_width = planes.width.div_ceil(2);
        let chroma_height = planes.height.div_ceil(2);
        let y_texture = make(
            planes.width,
            planes.height,
            wgpu::TextureFormat::R8Unorm,
            "midulive-nv12-y-input",
        );
        let uv_texture = make(
            chroma_width,
            chroma_height,
            wgpu::TextureFormat::Rg8Unorm,
            "midulive-nv12-uv-input",
        );
        upload_texture(
            &self.queue,
            &y_texture,
            planes.y,
            planes.y_stride,
            planes.width as usize,
            planes.height as usize,
        )?;
        upload_texture(
            &self.queue,
            &uv_texture,
            planes.uv,
            planes.uv_stride,
            chroma_width as usize * 2,
            chroma_height as usize,
        )?;
        Some((y_texture, uv_texture))
    }
}

fn textured_layout(device: &wgpu::Device, label: &str, nv12: bool) -> wgpu::BindGroupLayout {
    let mut entries = vec![wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }];
    entries.push(wgpu::BindGroupLayoutEntry {
        binding: 1,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    });
    if nv12 {
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        });
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: 3,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        });
    } else {
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: 3,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        });
    }
    entries.push(wgpu::BindGroupLayoutEntry {
        binding: 4,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    });
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &entries,
    })
}

fn render_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    name: &str,
    layouts: &[&wgpu::BindGroupLayout],
    fragment: &str,
    target: &wgpu::ColorTargetState,
) -> wgpu::RenderPipeline {
    let layouts: Vec<Option<&wgpu::BindGroupLayout>> =
        layouts.iter().map(|layout| Some(*layout)).collect();
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(&format!("midulive-{name}-pipeline-layout")),
        bind_group_layouts: &layouts,
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(&format!("midulive-{name}-pipeline")),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_quad"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fragment),
            targets: &[Some(target.clone())],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleStrip,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: None,
            polygon_mode: wgpu::PolygonMode::Fill,
            unclipped_depth: false,
            conservative: false,
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct LayerUniform {
    dst: [f32; 4],
    region: [f32; 4],
    color: [f32; 4],
    conversion: [f32; 4],
    canvas: [f32; 4],
    shape: [f32; 4],
    quad: [f32; 4],
    border: [f32; 4],
    fx: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ConvertParams {
    width: u32,
    height: u32,
    y_stride: u32,
    uv_stride: u32,
    chroma_width: u32,
    chroma_height: u32,
    flags: u32,
    _pad: u32,
}

fn layer_uniform(layer: &VulkanLayer<'_>, width: u32, height: u32) -> LayerUniform {
    let (color, conversion) = match &layer.content {
        VulkanLayerContent::Color(rgb) => (
            [
                ((*rgb >> 16) & 255) as f32 / 255.0,
                ((*rgb >> 8) & 255) as f32 / 255.0,
                (*rgb & 255) as f32 / 255.0,
                1.0,
            ],
            [layer.opacity, 0.0, 0.0, 0.0],
        ),
        VulkanLayerContent::Bgra(_) | VulkanLayerContent::BgraTexture(_) => {
            ([0.0; 4], [layer.opacity, 0.0, 0.0, 0.0])
        }
        VulkanLayerContent::Nv12(planes) => (
            [0.0; 4],
            [
                layer.opacity,
                f32::from(planes.video_range),
                f32::from(planes.bt601),
                0.0,
            ],
        ),
    };
    let shape = layer.shape.unwrap_or(VulkanShape {
        w: layer.w,
        h: layer.h,
        radius: 0.0,
        border: 0.0,
        border_rgb: 0,
    });
    let shadow = layer.shadow.unwrap_or(VulkanShadow {
        blur: 0.0,
        alpha: 0.0,
    });
    LayerUniform {
        dst: [layer.x, layer.y, layer.w, layer.h],
        region: layer.region,
        color,
        conversion,
        canvas: [width as f32, height as f32, 0.0, 0.0],
        shape: [shape.w, shape.h, shape.radius, shape.border],
        quad: [layer.w, layer.h, shadow.blur, shadow.alpha],
        border: [
            ((shape.border_rgb >> 16) & 255) as f32 / 255.0,
            ((shape.border_rgb >> 8) & 255) as f32 / 255.0,
            (shape.border_rgb & 255) as f32 / 255.0,
            1.0,
        ],
        fx: [
            f32::from(layer.shape.is_some() && layer.shadow.is_none()),
            f32::from(layer.shadow.is_some()),
            f32::from(layer.person.is_some()),
            0.0,
        ],
    }
}

fn upload_texture(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    data: &[u8],
    stride: usize,
    row_bytes: usize,
    rows: usize,
) -> Option<()> {
    if stride < row_bytes
        || data.len()
            < stride
                .checked_mul(rows.checked_sub(1)?)?
                .checked_add(row_bytes)?
    {
        return None;
    }
    let upload_stride = align(row_bytes, 256);
    let padded;
    let upload_data = if stride == upload_stride && data.len() >= stride * rows {
        data
    } else {
        let mut repacked = vec![0u8; upload_stride * rows];
        for y in 0..rows {
            let src = y * stride;
            repacked[y * upload_stride..y * upload_stride + row_bytes]
                .copy_from_slice(&data[src..src + row_bytes]);
        }
        padded = repacked;
        &padded
    };
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        upload_data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(upload_stride as u32),
            rows_per_image: Some(rows as u32),
        },
        wgpu::Extent3d {
            width: texture.width(),
            height: rows as u32,
            depth_or_array_layers: 1,
        },
    );
    Some(())
}

fn compact_nv12(
    mapped: &[u8],
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
    chroma_width: usize,
    chroma_height: usize,
) -> Nv12FrameData {
    let (width, height) = (width as usize, height as usize);
    let tight_uv_stride = chroma_width * 2;
    let uv_offset = width * height;
    let mut data = vec![0u8; uv_offset + tight_uv_stride * chroma_height];
    for y in 0..height {
        let src = y * y_stride;
        data[y * width..(y + 1) * width].copy_from_slice(&mapped[src..src + width]);
    }
    for y in 0..chroma_height {
        let src = y_stride * height + y * uv_stride;
        let dst = uv_offset + y * tight_uv_stride;
        data[dst..dst + tight_uv_stride].copy_from_slice(&mapped[src..src + tight_uv_stride]);
    }
    Nv12FrameData {
        width: width as u32,
        height: height as u32,
        y_stride: width,
        uv_stride: tight_uv_stride,
        uv_offset,
        data,
    }
}

fn align(value: usize, alignment: usize) -> usize {
    value.div_ceil(alignment) * alignment
}

fn div_ceil(value: u32, divisor: u32) -> u32 {
    value.div_ceil(divisor)
}

const SHADERS: &str = r#"
struct LayerUniform {
    dst: vec4f,
    region: vec4f,
    color: vec4f,
    conversion: vec4f,
    canvas: vec4f,
    shape: vec4f,
    quad: vec4f,
    border: vec4f,
    fx: vec4f,
};

@group(0) @binding(0) var<uniform> layer: LayerUniform;

struct VertexOut {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) local: vec2f,
};

@vertex
fn vs_quad(@builtin(vertex_index) index: u32) -> VertexOut {
    var positions = array<vec2f, 4>(
        vec2f(0.0, 0.0),
        vec2f(1.0, 0.0),
        vec2f(0.0, 1.0),
        vec2f(1.0, 1.0),
    );
    let p = positions[index];
    let pixel = layer.dst.xy + p * layer.dst.zw;
    let clip = vec2f(pixel.x / layer.canvas.x * 2.0 - 1.0, 1.0 - pixel.y / layer.canvas.y * 2.0);
    var out: VertexOut;
    out.position = vec4f(clip, 0.0, 1.0);
    out.uv = layer.region.xy + p * (layer.region.zw - layer.region.xy);
    out.local = p;
    return out;
}

fn sat(v: f32) -> f32 {
    return clamp(v, 0.0, 1.0);
}

// Distancia con signo (en px) al rectángulo redondeado centrado: negativa dentro.
fn rounded_box(p: vec2f, half_size: vec2f, radius: f32) -> f32 {
    let r = clamp(radius, 0.0, min(half_size.x, half_size.y));
    let q = abs(p) - half_size + vec2f(r, r);
    return length(max(q, vec2f(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
}

fn shadow_output(local: vec2f) -> vec4f {
    let p = (local - vec2f(0.5, 0.5)) * layer.quad.xy;
    let d = rounded_box(p, layer.shape.xy * 0.5, layer.shape.z);
    let blur = max(layer.quad.z, 0.5);
    let a = (1.0 - smoothstep(-blur, blur, d)) * layer.quad.w * layer.conversion.x;
    return vec4f(0.0, 0.0, 0.0, a);
}

// Recorta/antialiasa la forma y sustituye el anillo del borde. Devuelve color
// no premultiplicado porque el blend state aplica source-over con SrcAlpha.
fn shaped_output(rgb: vec3f, alpha: f32, local: vec2f) -> vec4f {
    if layer.fx.x < 0.5 {
        return vec4f(rgb, alpha);
    }
    let p = (local - vec2f(0.5, 0.5)) * layer.quad.xy;
    let d = rounded_box(p, layer.shape.xy * 0.5, layer.shape.z);
    let outer = sat(0.5 - d);
    let bw = layer.shape.w;
    if bw <= 0.0 {
        return vec4f(rgb, alpha * outer);
    }
    let inner = sat(0.5 - (d + bw));
    let ring = max(outer - inner, 0.0);
    let opacity = layer.conversion.x;
    let out_alpha = alpha * inner + ring * opacity;
    let premul = rgb * alpha * inner + layer.border.rgb * ring * opacity;
    let out_rgb = premul / max(vec3f(out_alpha, out_alpha, out_alpha), vec3f(0.000001, 0.000001, 0.000001));
    return vec4f(out_rgb, out_alpha);
}

@fragment
fn fs_color(in: VertexOut) -> @location(0) vec4f {
    if layer.fx.y > 0.5 {
        return person_shadow_output(in.local, in.uv);
    }
    return shaped_output(layer.color.rgb, layer.color.a * layer.conversion.x, in.local);
}

@group(0) @binding(1) var plane_a_tex: texture_2d<f32>;
@group(0) @binding(2) var plane_b_tex: texture_2d<f32>;
@group(0) @binding(3) var content_sampler: sampler;
@group(0) @binding(4) var person_tex: texture_2d<f32>;

// Muestreo con reducción: cuando la textura se dibuja más pequeña que su
// tamaño nativo (más de 1 téxel por píxel de salida), una sola muestra
// bilineal descarta téxeles y deja el texto sucio. Promediamos varios taps
// colocados para que la varianza del filtro coincida con la de la caja de la
// huella (≈ Lanczos en definición). En 1:1 es una sola muestra.
fn sample_scaled(tex: texture_2d<f32>, uv: vec2f) -> vec4f {
    let dims = vec2f(textureDimensions(tex, 0));
    let step_x = dpdx(uv) * dims;
    let step_y = dpdy(uv) * dims;
    let foot = max(length(step_x), length(step_y));
    if foot <= 1.42 {
        return textureSampleLevel(tex, content_sampler, uv, 0.0);
    }
    if foot <= 3.0 {
        // 2x2 taps bilineales a ±s con var(2 taps por eje) = 1/6 + s² = foot²/12.
        let k = sqrt(max(1.0 / 12.0 - 1.0 / (6.0 * foot * foot), 0.0));
        let dx = dpdx(uv) * k;
        let dy = dpdy(uv) * k;
        return 0.25 * (
            textureSampleLevel(tex, content_sampler, uv - dx - dy, 0.0) +
            textureSampleLevel(tex, content_sampler, uv + dx - dy, 0.0) +
            textureSampleLevel(tex, content_sampler, uv - dx + dy, 0.0) +
            textureSampleLevel(tex, content_sampler, uv + dx + dy, 0.0));
    }
    // Reducciones fuertes (miniaturas): rejilla 3x3 con varianza de caja.
    let k = sqrt(max(1.0 / 8.0 - 1.0 / (4.0 * foot * foot), 0.0));
    let gx = dpdx(uv) * k;
    let gy = dpdy(uv) * k;
    var sum = textureSampleLevel(tex, content_sampler, uv, 0.0);
    for (var jy = -1; jy <= 1; jy = jy + 1) {
        for (var jx = -1; jx <= 1; jx = jx + 1) {
            if jx == 0 && jy == 0 {
                continue;
            }
            let o = vec2f(
                gx.x * f32(jx) + gy.x * f32(jy),
                gx.y * f32(jx) + gy.y * f32(jy),
            );
            sum = sum + textureSampleLevel(tex, content_sampler, uv + o, 0.0);
        }
    }
    return sum / 9.0;
}

fn person_alpha(alpha: f32, uv: vec2f) -> f32 {
    if layer.fx.z < 0.5 {
        return alpha;
    }
    return alpha * textureSample(person_tex, content_sampler, uv).r;
}

fn person_shadow_output(local: vec2f, uv: vec2f) -> vec4f {
    var out = shadow_output(local);
    if layer.fx.z > 0.5 {
        out.a = out.a * textureSample(person_tex, content_sampler, uv).r;
    }
    return out;
}

@fragment
fn fs_bgra(in: VertexOut) -> @location(0) vec4f {
    if layer.fx.y > 0.5 {
        return person_shadow_output(in.local, in.uv);
    }
    let c = sample_scaled(plane_a_tex, in.uv);
    let alpha = person_alpha(c.a * layer.conversion.x, in.uv);
    return shaped_output(c.rgb, alpha, in.local);
}

fn nv12_to_rgb(y: f32, cb: f32, cr: f32, video_range: f32, bt601: f32) -> vec3f {
    var luma = y;
    var u = cb - 0.5;
    var v = cr - 0.5;
    if video_range > 0.5 {
        luma = (luma - 16.0 / 255.0) * 255.0 / 219.0;
        u = u * 255.0 / 224.0;
        v = v * 255.0 / 224.0;
    }
    if bt601 > 0.5 {
        return vec3f(
            luma + 1.402 * v,
            luma - 0.3441 * u - 0.7141 * v,
            luma + 1.772 * u,
        );
    }
    return vec3f(
        luma + 1.5748 * v,
        luma - 0.1873 * u - 0.4681 * v,
        luma + 1.8556 * u,
    );
}

@fragment
fn fs_nv12(in: VertexOut) -> @location(0) vec4f {
    let y = sample_scaled(plane_a_tex, in.uv).r;
    let uv = sample_scaled(plane_b_tex, in.uv).rg;
    let rgb = clamp(nv12_to_rgb(y, uv.x, uv.y, layer.conversion.y, layer.conversion.z), vec3f(0.0), vec3f(1.0));
    if layer.fx.y > 0.5 {
        return person_shadow_output(in.local, in.uv);
    }
    let alpha = person_alpha(layer.conversion.x, in.uv);
    return shaped_output(rgb, alpha, in.local);
}

struct ConvertParams {
    width: u32,
    height: u32,
    y_stride: u32,
    uv_stride: u32,
    chroma_width: u32,
    chroma_height: u32,
    flags: u32,
    pad: u32,
};

@group(0) @binding(0) var input_tex: texture_2d<f32>;
@group(0) @binding(1) var<storage, read_write> nv12_out: array<u32>;
@group(0) @binding(2) var<uniform> params: ConvertParams;

fn rgb_to_yuv(rgb: vec3f) -> vec3f {
    let bt601 = (params.flags & 1u) != 0u;
    var y = 0.0;
    var cb_scale = 1.0;
    var cr_scale = 1.0;
    if bt601 {
        y = 0.299 * rgb.r + 0.587 * rgb.g + 0.114 * rgb.b;
        cb_scale = 1.772;
        cr_scale = 1.402;
    } else {
        y = 0.2126 * rgb.r + 0.7152 * rgb.g + 0.0722 * rgb.b;
        cb_scale = 1.8556;
        cr_scale = 1.5748;
    }
    var cb = (rgb.b - y) / cb_scale;
    var cr = (rgb.r - y) / cr_scale;
    if (params.flags & 2u) != 0u {
        y = 16.0 / 255.0 + y * 219.0 / 255.0;
        cb = cb * 224.0 / 255.0;
        cr = cr * 224.0 / 255.0;
    }
    return vec3f(y, cb + 128.0 / 255.0, cr + 128.0 / 255.0);
}

fn byte_value(v: f32) -> u32 {
    return u32(clamp(round(v * 255.0), 0.0, 255.0));
}

fn pack4(a: u32, b: u32, c: u32, d: u32) -> u32 {
    return a | (b << 8u) | (c << 16u) | (d << 24u);
}

@compute @workgroup_size(8, 8, 1)
fn cs_y(@builtin(global_invocation_id) id: vec3u) {
    let x0 = id.x * 4u;
    let y = id.y;
    if x0 >= params.width || y >= params.height {
        return;
    }
    var bytes = array<u32, 4>(0u, 0u, 0u, 0u);
    for (var i = 0u; i < 4u; i = i + 1u) {
        let x = x0 + i;
        if x < params.width {
            let c = textureLoad(input_tex, vec2i(i32(x), i32(y)), 0).rgb;
            bytes[i] = byte_value(rgb_to_yuv(c).x);
        }
    }
    nv12_out[(y * params.y_stride + x0) / 4u] = pack4(bytes[0], bytes[1], bytes[2], bytes[3]);
}

@compute @workgroup_size(8, 8, 1)
fn cs_uv(@builtin(global_invocation_id) id: vec3u) {
    let cx0 = id.x * 2u;
    let cy = id.y;
    if cx0 >= params.chroma_width || cy >= params.chroma_height {
        return;
    }
    var bytes = array<u32, 4>(0u, 0u, 0u, 0u);
    for (var j = 0u; j < 2u; j = j + 1u) {
        let cx = cx0 + j;
        if cx < params.chroma_width {
            var sum = vec3f(0.0);
            var count = 0.0;
            for (var dy = 0u; dy < 2u; dy = dy + 1u) {
                for (var dx = 0u; dx < 2u; dx = dx + 1u) {
                    let x = cx * 2u + dx;
                    let y = cy * 2u + dy;
                    if x < params.width && y < params.height {
                        sum = sum + textureLoad(input_tex, vec2i(i32(x), i32(y)), 0).rgb;
                        count = count + 1.0;
                    }
                }
            }
            let yuv = rgb_to_yuv(sum / count);
            bytes[j * 2u] = byte_value(yuv.y);
            bytes[j * 2u + 1u] = byte_value(yuv.z);
        }
    }
    let byte_offset = cy * params.uv_stride + cx0 * 2u;
    nv12_out[(params.y_stride * params.height + byte_offset) / 4u] = pack4(bytes[0], bytes[1], bytes[2], bytes[3]);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap()
    }

    struct SharedGuard;

    impl Drop for SharedGuard {
        fn drop(&mut self) {
            crate::vulkan_shared::shutdown();
        }
    }

    #[test]
    fn renders_a_color_quad_to_nv12_on_vulkan() {
        let _serial = test_lock();
        let _shared_guard = SharedGuard;
        let Ok(mut compositor) = VulkanCompositor::new() else {
            eprintln!("wgpu/Vulkan no disponible; se omite compositor");
            return;
        };
        let layer = VulkanLayer {
            content: VulkanLayerContent::Color(0xff0000),
            x: 0.0,
            y: 0.0,
            w: 64.0,
            h: 64.0,
            opacity: 1.0,
            region: [0.0, 0.0, 1.0, 1.0],
            shape: None,
            shadow: None,
            person: None,
        };
        let frame = compositor
            .render_nv12(64, 64, &[layer], false, true)
            .unwrap();
        assert_eq!(frame.y_plane().len(), 64 * 64);
        let y = frame.data[0];
        assert!(
            (55..=72).contains(&y),
            "Y inesperado para rojo BT709 vídeo: {y}"
        );
        let uv = frame.uv_plane();
        assert!(
            uv[0] < 128 && uv[1] > 200,
            "UV inesperado para rojo: {:?}",
            &uv[..2]
        );
    }

    #[test]
    fn bgra_preview_readback_returns_color_on_vulkan() {
        let _serial = test_lock();
        let _shared_guard = SharedGuard;
        let Ok(mut compositor) = VulkanCompositor::new() else {
            eprintln!("wgpu/Vulkan no disponible; se omite readback BGRA");
            return;
        };
        let layer = VulkanLayer {
            content: VulkanLayerContent::Color(0xff0000),
            x: 0.0,
            y: 0.0,
            w: 64.0,
            h: 64.0,
            opacity: 1.0,
            region: [0.0, 0.0, 1.0, 1.0],
            shape: None,
            shadow: None,
            person: None,
        };
        let frame = compositor
            .render_bgra(64, 64, &[layer], true, false)
            .unwrap();
        let offset = 32 * frame.stride + 32 * 4;
        assert_eq!(frame.width, 64);
        assert!(frame.stride >= 64 * 4);
        assert_eq!(&frame.data[offset..offset + 4], &[0, 0, 255, 255]);
    }

    #[test]
    fn alpha_blends_bgra_over_color_on_vulkan() {
        let _serial = test_lock();
        let _shared_guard = SharedGuard;
        let Ok(mut compositor) = VulkanCompositor::new() else {
            eprintln!("wgpu/Vulkan no disponible; se omite compositor");
            return;
        };
        let mut bgra = Vec::new();
        for _ in 0..16 * 16 {
            bgra.extend_from_slice(&[255, 0, 0, 128]); // azul al ~50%
        }
        let layers = [
            VulkanLayer {
                content: VulkanLayerContent::Color(0xff0000),
                x: 0.0,
                y: 0.0,
                w: 16.0,
                h: 16.0,
                opacity: 1.0,
                region: [0.0, 0.0, 1.0, 1.0],
                shape: None,
                shadow: None,
                person: None,
            },
            VulkanLayer {
                content: VulkanLayerContent::Bgra(BgraPlane {
                    data: &bgra,
                    width: 16,
                    height: 16,
                    stride: 64,
                }),
                x: 0.0,
                y: 0.0,
                w: 16.0,
                h: 16.0,
                opacity: 1.0,
                region: [0.0, 0.0, 1.0, 1.0],
                shape: None,
                shadow: None,
                person: None,
            },
        ];
        let frame = compositor
            .render_nv12(16, 16, &layers, false, false)
            .unwrap();
        let max_y = frame.data.iter().take(16 * 16).max().copied().unwrap();
        assert!(
            (25..=45).contains(&max_y),
            "Y inesperado para púrpura al 50%: {max_y}"
        );
    }

    #[test]
    fn clips_rounded_corners_on_vulkan() {
        let _serial = test_lock();
        let _shared_guard = SharedGuard;
        let Ok(mut compositor) = VulkanCompositor::new() else {
            eprintln!("wgpu/Vulkan no disponible; se omite máscara");
            return;
        };
        let layer = VulkanLayer {
            content: VulkanLayerContent::Color(0xff0000),
            x: 0.0,
            y: 0.0,
            w: 64.0,
            h: 64.0,
            opacity: 1.0,
            region: [0.0, 0.0, 1.0, 1.0],
            shape: Some(VulkanShape {
                w: 64.0,
                h: 64.0,
                radius: 16.0,
                border: 0.0,
                border_rgb: 0xffffff,
            }),
            shadow: None,
            person: None,
        };
        let frame = compositor
            .render_nv12(64, 64, &[layer], false, true)
            .unwrap();
        let corner = frame.data[0];
        let center = frame.data[32 * 64 + 32];
        assert!(
            corner <= 20,
            "la esquina redondeada no quedó recortada: {corner}"
        );
        assert!(
            (55..=72).contains(&center),
            "centro rojo inesperado: {center}"
        );
    }

    #[test]
    fn draws_shape_border_on_vulkan() {
        let _serial = test_lock();
        let _shared_guard = SharedGuard;
        let Ok(mut compositor) = VulkanCompositor::new() else {
            eprintln!("wgpu/Vulkan no disponible; se omite borde");
            return;
        };
        let layer = VulkanLayer {
            content: VulkanLayerContent::Color(0x0000ff),
            x: 0.0,
            y: 0.0,
            w: 64.0,
            h: 64.0,
            opacity: 1.0,
            region: [0.0, 0.0, 1.0, 1.0],
            shape: Some(VulkanShape {
                w: 64.0,
                h: 64.0,
                radius: 0.0,
                border: 8.0,
                border_rgb: 0xffffff,
            }),
            shadow: None,
            person: None,
        };
        let frame = compositor
            .render_nv12(64, 64, &[layer], false, true)
            .unwrap();
        let border = frame.data[32 * 64 + 4];
        let center = frame.data[32 * 64 + 32];
        assert!(border > 210, "borde blanco inesperado: {border}");
        assert!(
            (24..=45).contains(&center),
            "interior azul inesperado: {center}"
        );
    }

    #[test]
    fn draws_shape_shadow_on_vulkan() {
        let _serial = test_lock();
        let _shared_guard = SharedGuard;
        let Ok(mut compositor) = VulkanCompositor::new() else {
            eprintln!("wgpu/Vulkan no disponible; se omite sombra");
            return;
        };
        let background = VulkanLayer {
            content: VulkanLayerContent::Color(0xffffff),
            x: 0.0,
            y: 0.0,
            w: 64.0,
            h: 64.0,
            opacity: 1.0,
            region: [0.0, 0.0, 1.0, 1.0],
            shape: None,
            shadow: None,
            person: None,
        };
        let shadow = VulkanLayer {
            content: VulkanLayerContent::Color(0),
            x: 15.0,
            y: 17.7,
            w: 34.0,
            h: 34.0,
            opacity: 1.0,
            region: [0.0, 0.0, 1.0, 1.0],
            shape: Some(VulkanShape {
                w: 16.0,
                h: 16.0,
                radius: 0.0,
                border: 0.0,
                border_rgb: 0,
            }),
            shadow: Some(VulkanShadow {
                blur: 6.0,
                alpha: 0.8,
            }),
            person: None,
        };
        let frame = compositor
            .render_nv12(64, 64, &[background, shadow], false, true)
            .unwrap();
        let corner = frame.data[0];
        let center = frame.data[32 * 64 + 32];
        assert!(corner > 210, "fondo blanco inesperado: {corner}");
        assert!(
            (35..=90).contains(&center),
            "sombra central inesperada: {center}"
        );
    }

    #[test]
    fn samples_nv12_input_on_vulkan() {
        let _serial = test_lock();
        let _shared_guard = SharedGuard;
        let Ok(mut compositor) = VulkanCompositor::new() else {
            eprintln!("wgpu/Vulkan no disponible; se omite NV12");
            return;
        };
        // Rojo BT.709 aproximado en rango vídeo: Y≈63, U≈90, V≈240.
        let y = vec![63u8; 16 * 16];
        let mut uv = Vec::new();
        for _ in 0..8 * 8 {
            uv.extend_from_slice(&[90, 240]);
        }
        let layer = VulkanLayer {
            content: VulkanLayerContent::Nv12(Nv12Planes {
                y: &y,
                uv: &uv,
                width: 16,
                height: 16,
                y_stride: 16,
                uv_stride: 16,
                video_range: true,
                bt601: false,
            }),
            x: 0.0,
            y: 0.0,
            w: 16.0,
            h: 16.0,
            opacity: 1.0,
            region: [0.0, 0.0, 1.0, 1.0],
            shape: None,
            shadow: None,
            person: None,
        };
        let frame = compositor
            .render_nv12(16, 16, &[layer], false, true)
            .unwrap();
        let out_y = frame.data[0];
        assert!(
            (55..=72).contains(&out_y),
            "Y inesperado tras ida y vuelta NV12: {out_y}"
        );
    }
    #[test]
    fn person_mask_cuts_out_bgra_on_vulkan() {
        let _serial = test_lock();
        let _shared_guard = SharedGuard;
        let Ok(mut compositor) = VulkanCompositor::new() else {
            eprintln!("wgpu/Vulkan no disponible; se omite recorte de persona");
            return;
        };
        let mut bgra = Vec::new();
        for _ in 0..16 * 16 {
            bgra.extend_from_slice(&[255, 0, 0, 255]); // azul opaco
        }
        let mut mask = vec![0u8; 16 * 16];
        for row in mask.chunks_exact_mut(16) {
            row[8..].fill(255);
        }
        let layers = [
            VulkanLayer {
                content: VulkanLayerContent::Color(0xff0000),
                x: 0.0,
                y: 0.0,
                w: 16.0,
                h: 16.0,
                opacity: 1.0,
                region: [0.0, 0.0, 1.0, 1.0],
                shape: None,
                shadow: None,
                person: None,
            },
            VulkanLayer {
                content: VulkanLayerContent::Bgra(BgraPlane {
                    data: &bgra,
                    width: 16,
                    height: 16,
                    stride: 64,
                }),
                x: 0.0,
                y: 0.0,
                w: 16.0,
                h: 16.0,
                opacity: 1.0,
                region: [0.0, 0.0, 1.0, 1.0],
                shape: None,
                shadow: None,
                person: Some(MaskPlane {
                    data: &mask,
                    width: 16,
                    height: 16,
                    stride: 16,
                }),
            },
        ];
        let frame = compositor
            .render_nv12(16, 16, &layers, false, true)
            .unwrap();
        let left = frame.data[8 * 16 + 2];
        let right = frame.data[8 * 16 + 13];
        assert!(
            left > right + 15,
            "la máscara no recortó: izquierda {left}, derecha {right}"
        );
    }
}
