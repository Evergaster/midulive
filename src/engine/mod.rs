pub mod audio;
#[cfg(target_os = "macos")]
pub mod browser;
#[cfg(target_os = "linux")]
#[path = "browser_linux.rs"]
pub mod browser;
pub mod capture;
#[cfg(target_os = "macos")]
pub mod compositor;
#[cfg(target_os = "linux")]
#[path = "compositor_linux.rs"]
pub mod compositor;
pub mod core;
#[cfg(target_os = "macos")]
pub mod devices;
#[cfg(target_os = "linux")]
#[path = "devices_linux.rs"]
pub mod devices;
pub mod enhanced;
pub mod flv;
pub mod gpu;
#[cfg(target_os = "macos")]
pub mod media;
#[cfg(target_os = "linux")]
#[path = "media_linux.rs"]
pub mod media;
pub mod output;
pub mod recorder;
pub mod rtmp;
#[cfg(target_os = "macos")]
pub mod segment;
#[cfg(target_os = "linux")]
#[path = "segment_linux.rs"]
pub mod segment;
pub mod seams;
pub mod sys;
#[cfg(target_os = "macos")]
pub mod video_encoder;
#[cfg(target_os = "linux")]
#[path = "video_encoder_linux.rs"]
pub mod video_encoder;
pub mod voice;

pub use self::core::{DestStats, Engine, FrameHealth, Stats};
pub use self::output::DestState;

use self::audio::AudioInput;
use self::capture::{CaptureKey, FrameSlot};
use crate::config::VideoSettings;
use self::seams::CaptureSessionHandle;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(super) fn frame_timings_enabled() -> bool {
    std::env::var_os("MIDULIVE_FRAME_TIMINGS").is_some_and(|v| v == "1")
}

/// Control en vivo de una captura que aporta audio a la mezcla: el vídeo
/// (bucle y silencio) o el audio de una aplicación. Se guarda con la captura
/// para ajustar volumen y silencio sin reiniciarla.
#[derive(Clone)]
pub enum CaptureControl {
    Video(Arc<media::VideoControl>),
    #[cfg(target_os = "linux")]
    ApplicationAudio(Arc<AudioInput>),
}

/// Arranca la captura de vídeo o de audio de aplicación para `key`. La sesión
/// se detiene al soltar el valor devuelto. `control` es el control en vivo de
/// las capturas que aportan audio; `consuming` indica si alguien usa los frames
/// (las páginas web no se capturan si no).
pub fn start_capture(
    key: &CaptureKey,
    slot: Arc<FrameSlot>,
    video: &VideoSettings,
    control: Option<CaptureControl>,
    consuming: &Arc<AtomicBool>,
) -> CaptureSessionHandle {
    use devices::{AvCapture, ScreenCapture, ScreenTarget};
    match key {
        CaptureKey::Display { display, cursor } => {
            let target = ScreenTarget::Display { display: display.clone(), cursor: *cursor };
            Arc::new(ScreenCapture::start(target, Some(slot), None, video, Some(consuming.clone())))
        }
        CaptureKey::Window(id) => {
            let target = ScreenTarget::Window(*id);
            Arc::new(ScreenCapture::start(target, Some(slot), None, video, Some(consuming.clone())))
        }
        CaptureKey::Camera(device) => {
            Arc::new(AvCapture::camera(device, slot, (video.height.min(video.width), video.fps), consuming.clone()))
        }
        CaptureKey::Video(path) => {
            let control = match control {
                Some(CaptureControl::Video(control)) => control,
                _ => Arc::default(),
            };
            Arc::new(media::VideoPlayer::start(path, slot, control, consuming.clone(), video.fps))
        }
        CaptureKey::Browser(source) => Arc::new(browser::BrowserCapture::start(source, slot, consuming.clone())),
        #[cfg(target_os = "linux")]
        CaptureKey::ApplicationAudio { app, stream, serial } => {
            let input = match control {
                Some(CaptureControl::ApplicationAudio(input)) => input,
                _ => Arc::new(AudioInput::default()),
            };
            Arc::new(devices::AppAudio::start(app, stream, *serial, input))
        }
    }
}

pub fn start_mic(device: Option<&str>, input: Arc<AudioInput>) -> Option<CaptureSessionHandle> {
    Some(Arc::new(devices::AvCapture::microphone(device, input)))
}

pub fn start_system_audio(input: Arc<AudioInput>) -> Option<CaptureSessionHandle> {
    let video = VideoSettings::default();
    Some(Arc::new(devices::ScreenCapture::start(devices::ScreenTarget::SystemAudio, None, Some(input), &video, None)))
}
