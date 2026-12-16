//! Seams multiplataforma del engine.
//!
//! Los tipos concretos siguen viviendo detrás de módulos `cfg` y en
//! `crates/platform`; estos traits son el contrato estable que el núcleo puede
//! usar sin depender de ScreenCaptureKit, PipeWire, X11 o del backing concreto
//! de un frame (memoria CPU, IOSurface o, más adelante, DMA-BUF/Vulkan).

use std::any::Any;
use std::sync::Arc;

/// Metadatos comunes de un frame de vídeo, independientemente de su backing.
///
/// La CPU sigue accediendo por la API segura concreta de `PixelBuffer`; este
/// trait separa lo que compositores/codificadores necesitan para negociar
/// formato y tamaño. Un frame DMA-BUF/Vulkan podrá implementarlo sin exponer
/// memoria CPU ni `unsafe` al crate principal.
pub trait VideoFrame: Send + Sync {
    fn width(&self) -> usize;
    fn height(&self) -> usize;
    fn pixel_format(&self) -> u32;
    fn is_planar(&self) -> bool;
    #[cfg(test)]
    fn is_bt601(&self) -> bool;
}

impl VideoFrame for platform::cv::PixelBuffer {
    fn width(&self) -> usize {
        self.width()
    }

    fn height(&self) -> usize {
        self.height()
    }

    fn pixel_format(&self) -> u32 {
        self.pixel_format()
    }

    fn is_planar(&self) -> bool {
        self.is_planar()
    }

    #[cfg(test)]
    fn is_bt601(&self) -> bool {
        self.is_bt601()
    }
}

/// Ciclo de vida de una captura abierta. Al soltar el handle se detiene.
///
/// `needs_restart` permite al núcleo reabrir dispositivos físicos sin conocer
/// AVFoundation/V4L2; fuentes que no se degradan así (pantalla, navegador,
/// archivo) usan la implementación por defecto.
pub trait CaptureSession: Send + Sync + 'static {
    fn as_any(&self) -> &dyn Any;

    fn needs_restart(&self, _follow_default: bool) -> bool {
        false
    }
}

pub type CaptureSessionHandle = Arc<dyn CaptureSession>;

/// Contrato de codificador de vídeo usado por el núcleo. La implementación
/// concreta cambia entre VideoToolbox, Vulkan Video, NVENC y OpenH264 según la
/// plataforma/capacidades, pero el control de bitrate, keyframes, tamaños y
/// consumo de frames queda fuera de esos backends.
pub trait VideoEncoderSeam: Send + Sync + 'static {
    /// `Some(true)` si usa hardware, `Some(false)` si es software y `None` si el
    /// backend no lo informa.
    fn hardware(&self) -> Option<bool>;
    #[cfg(target_os = "linux")]
    fn backend_name(&self) -> Option<&'static str> {
        None
    }
    /// Puede consumir `PixelBuffer::gpu_texture()` sin readback CPU.
    fn accepts_gpu_frames(&self) -> bool {
        false
    }
    fn bitrate_kbps(&self) -> u32;
    fn set_bitrate(&self, kbps: u32) -> bool;
    fn request(&self, need: super::video_encoder::KeyframeNeed);
    fn encode_at(
        &self,
        frame: &platform::cv::PixelBuffer,
        pts_ms: u64,
        duration_ms: u64,
        tick: super::video_encoder::FrameTick,
    ) -> bool;
    fn frames_encoded(&self) -> u64;
    fn frames_failed(&self) -> u64;
    /// Espera a paquetes retrasados del backend antes de cerrar la salida.
    fn flush(&self) {}
}

impl VideoEncoderSeam for super::video_encoder::VideoEncoder {
    fn hardware(&self) -> Option<bool> {
        super::video_encoder::VideoEncoder::hardware(self)
    }

    #[cfg(target_os = "linux")]
    fn backend_name(&self) -> Option<&'static str> {
        Some(super::video_encoder::VideoEncoder::backend_name(self))
    }

    #[cfg(target_os = "linux")]
    fn accepts_gpu_frames(&self) -> bool {
        super::video_encoder::VideoEncoder::accepts_gpu_frames(self)
    }

    fn bitrate_kbps(&self) -> u32 {
        super::video_encoder::VideoEncoder::bitrate_kbps(self)
    }

    fn set_bitrate(&self, kbps: u32) -> bool {
        super::video_encoder::VideoEncoder::set_bitrate(self, kbps)
    }

    fn request(&self, need: super::video_encoder::KeyframeNeed) {
        super::video_encoder::VideoEncoder::request(self, need);
    }

    fn encode_at(
        &self,
        frame: &platform::cv::PixelBuffer,
        pts_ms: u64,
        duration_ms: u64,
        tick: super::video_encoder::FrameTick,
    ) -> bool {
        super::video_encoder::VideoEncoder::encode_at(self, frame, pts_ms, duration_ms, tick)
    }

    fn frames_encoded(&self) -> u64 {
        super::video_encoder::VideoEncoder::frames_encoded(self)
    }

    fn frames_failed(&self) -> u64 {
        super::video_encoder::VideoEncoder::frames_failed(self)
    }

    #[cfg(target_os = "linux")]
    fn flush(&self) {
        super::video_encoder::VideoEncoder::flush(self);
    }
}

pub type VideoEncoderHandle = Arc<dyn VideoEncoderSeam>;

/// Contrato del codificador AAC usado por el mezclador. La implementación es
/// AudioToolbox en macOS y SoundKit en Linux; ambas consumen bloques PCM f32 y
/// devuelven access units AAC crudos retenidos internamente por el backend.
pub trait AudioEncoderSeam: Send + 'static {
    fn leading_frames(&self) -> u32;
    fn encode<'a>(&'a mut self, pcm: &[f32]) -> Result<Option<&'a [u8]>, i32>;
    fn reset(&mut self);
}

impl AudioEncoderSeam for super::audio::AacEncoder {
    fn leading_frames(&self) -> u32 {
        super::audio::AacEncoder::leading_frames(self)
    }

    fn encode<'a>(&'a mut self, pcm: &[f32]) -> Result<Option<&'a [u8]>, i32> {
        super::audio::AacEncoder::encode(self, pcm)
    }

    fn reset(&mut self) {
        super::audio::AacEncoder::reset(self);
    }
}

pub type AudioEncoderHandle = Box<dyn AudioEncoderSeam>;

/// Sesión de segmentación de persona. El núcleo sólo necesita saber su modo y
/// dónde publica los pares frame/máscara; Vision/tract quedan tras el trait.
pub trait SegmentationSeam: Send + Sync + 'static {
    fn fast(&self) -> bool;
    fn output(&self) -> Arc<super::capture::MaskedSlot>;
}

impl SegmentationSeam for super::segment::Segmenter {
    fn fast(&self) -> bool {
        self.fast
    }

    fn output(&self) -> Arc<super::capture::MaskedSlot> {
        self.output.clone()
    }
}

pub type SegmentationHandle = Box<dyn SegmentationSeam>;

impl CaptureSession for super::devices::ScreenCapture {
    fn as_any(&self) -> &dyn Any {
        self
    }

    #[cfg(target_os = "linux")]
    fn needs_restart(&self, _follow_default: bool) -> bool {
        super::devices::ScreenCapture::needs_restart(self)
    }
}

impl CaptureSession for super::devices::AvCapture {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn needs_restart(&self, follow_default: bool) -> bool {
        super::devices::AvCapture::needs_restart(self, follow_default)
    }
}

#[cfg(target_os = "linux")]
impl CaptureSession for super::devices::AppAudio {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn needs_restart(&self, _follow_default: bool) -> bool {
        false
    }
}

impl CaptureSession for super::media::VideoPlayer {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl CaptureSession for super::browser::BrowserCapture {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::sys::{BufferPool, ColorMatrix, PIXEL_FORMAT_NV12_VIDEO_RANGE};

    #[test]
    fn pixel_buffer_implements_the_cross_platform_frame_contract() {
        let pool =
            BufferPool::new(320, 240, PIXEL_FORMAT_NV12_VIDEO_RANGE, ColorMatrix::Bt601).unwrap();
        let frame = pool.next().unwrap();
        let seam: &dyn VideoFrame = &frame;
        assert_eq!((seam.width(), seam.height()), (320, 240));
        assert_eq!(seam.pixel_format(), PIXEL_FORMAT_NV12_VIDEO_RANGE);
        assert!(seam.is_planar());
        assert!(seam.is_bt601());
    }

    #[test]
    fn capture_sessions_are_type_erased_without_losing_identity() {
        struct Dummy(u32);
        impl CaptureSession for Dummy {
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        let session: CaptureSessionHandle = Arc::new(Dummy(7));
        assert!(!session.needs_restart(true));
        assert_eq!(
            session.as_any().downcast_ref::<Dummy>().map(|d| d.0),
            Some(7)
        );
    }
}
