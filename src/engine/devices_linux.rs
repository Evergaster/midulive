//! Captura de dispositivos en Linux.
//!
//! Esta es la capa de compatibilidad inicial: enumera cámaras V4L2 cuando existen
//! y deja los puntos de arranque con la misma API que macOS. Las implementaciones
//! PipeWire/xdg-desktop-portal, V4L2 y PulseAudio/PipeWire viven en
//! `crates/platform` conforme se van completando.

use super::audio::{AudioInput, SAMPLE_RATE};
use super::capture::{DisplayRef, FrameSlot};
use crate::config::VideoSettings;
use platform::mic::CaptureSource;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub uuid: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

pub use platform::audio_devices::DeviceInfo;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

/// En Linux el permiso lo concede xdg-desktop-portal en cada sesión; no hay un
/// ajuste persistente que se pueda consultar antes de pedir la captura.
pub fn screen_permission() -> bool {
    true
}

pub fn request_screen_permission() -> bool {
    true
}

/// Enumera lo que X11 permite leer directamente. En Wayland la enumeración
/// privilegiada no existe sin consentimiento: el portal la solicita al iniciar.
pub fn list_shareable() -> ShareableContent {
    if wayland_session() {
        // Wayland no permite enumerar pantallas/ventanas sin consentimiento: el
        // portal muestra su selector al arrancar la captura.
        return ShareableContent::default();
    }
    let mut content = ShareableContent::default();
    if let Ok(displays) = platform::x11::displays() {
        content.displays = displays
            .into_iter()
            .map(|display| DisplayInfo {
                id: display.id,
                uuid: display.name.clone(),
                width: display.width,
                height: display.height,
            })
            .collect();
    }
    if let Ok(windows) = platform::x11::windows() {
        content.windows = windows
            .into_iter()
            .map(|window| WindowInfo {
                id: window.id,
                title: window.title,
                app: window.app,
                width: window.width,
                height: window.height,
            })
            .collect();
    }
    content
}

pub fn display_names() -> HashMap<u32, String> {
    if wayland_session() {
        return HashMap::new();
    }
    platform::x11::displays()
        .unwrap_or_default()
        .into_iter()
        .map(|display| (display.id, display.name))
        .collect()
}

pub fn main_display_id() -> u32 {
    if wayland_session() {
        return 0;
    }
    platform::x11::displays()
        .unwrap_or_default()
        .into_iter()
        .find(|display| display.primary)
        .or_else(|| platform::x11::displays().unwrap_or_default().into_iter().next())
        .map(|display| display.id)
        .unwrap_or(0)
}

pub fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind.eq_ignore_ascii_case("wayland"))
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    platform::v4l2::list_devices().into_iter().map(|device| {
        let id = device.path.to_string_lossy().into_owned();
        DeviceInfo { name: format!("{} ({id})", device.name), id }
    }).collect()
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    platform::mic::input_devices()
}

pub fn default_microphone() -> Option<DeviceInfo> {
    platform::mic::default_input_device()
}

/// En Linux no existe el uniqueID USB de CoreAudio. Se conserva la heurística
/// para perfiles importados de OBS/macOS.
pub fn name_from_unique_id(id: &str) -> Option<String> {
    let mut parts = id.split(':');
    if parts.next()? != "AppleUSBAudioEngine" {
        return None;
    }
    let product = parts.nth(1)?.trim();
    (!product.is_empty()).then(|| product.to_string())
}

#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Display { display: DisplayRef, cursor: bool },
    Window(u32),
    SystemAudio,
}

enum VideoCapture {
    Portal { _capture: platform::pipewire::PortalCapture },
    X11 { _capture: platform::x11::X11Capture },
}

/// Las sesiones se detienen al soltar sus handles de captura.
pub struct ScreenCapture {
    target: ScreenTarget,
    system_audio: Option<platform::mic::MicCapture>,
    audio_started: Instant,
    _video: Option<VideoCapture>,
}

impl ScreenCapture {
    pub fn start(
        target: ScreenTarget,
        slot: Option<Arc<FrameSlot>>,
        audio: Option<Arc<AudioInput>>,
        video: &VideoSettings,
        active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let system_audio = if matches!(target, ScreenTarget::SystemAudio) {
            audio.and_then(|input| {
                let Some(id) = platform::mic::default_monitor_id() else {
                    log::warn!("No se encontró una fuente de audio del sistema Linux");
                    return None;
                };
                start_audio(CaptureSource::SystemMonitor(&id), input)
                .map_err(|error| log::warn!("No se pudo capturar el audio del sistema Linux: {error}"))
                .ok()
            })
        } else {
            None
        };
        let video_capture = slot.and_then(|slot| {
            let cursor = matches!(target, ScreenTarget::Display { cursor: true, .. });
            let consuming = active.clone();
            let publish = move |frame| {
                if active.as_ref().is_none_or(|active| active.load(std::sync::atomic::Ordering::Acquire)) {
                    slot.publish(frame);
                }
            };
            if wayland_session() {
                use platform::pipewire::{PortalCapture, PortalSource};
                let source = match &target {
                    ScreenTarget::Display { display, .. } => PortalSource::Monitor(match display {
                        DisplayRef::Id(id) => Some(*id),
                        DisplayRef::Uuid(_) => None,
                    }),
                    ScreenTarget::Window(id) => PortalSource::Window(*id),
                    ScreenTarget::SystemAudio => return None,
                };
                return Some(VideoCapture::Portal {
                    _capture: PortalCapture::start(source, cursor, video.fps, consuming, publish),
                });
            }
            use platform::x11::{X11Capture, X11Target};
            let target = match &target {
                ScreenTarget::Display { display, .. } => {
                    let displays = platform::x11::displays().unwrap_or_default();
                    let id = display.resolve(displays.iter().map(|display| display.id), |id| {
                        displays.iter().find(|display| display.id == id).map(|display| display.name.clone()).unwrap_or_default()
                    })?;
                    X11Target::Display(id)
                }
                ScreenTarget::Window(id) => X11Target::Window(*id),
                ScreenTarget::SystemAudio => return None,
            };
            X11Capture::start(target, cursor, video.fps, publish)
                .map(|capture| VideoCapture::X11 { _capture: capture })
                .map_err(|error| log::warn!("No se pudo iniciar la captura X11: {error}"))
                .ok()
        });
        Self { target, system_audio, audio_started: Instant::now(), _video: video_capture }
    }

    pub fn needs_restart(&self) -> bool {
        if !matches!(self.target, ScreenTarget::SystemAudio) || self.audio_started.elapsed() < Duration::from_secs(3) {
            return false;
        }
        let monitor = platform::mic::default_monitor_id();
        match &self.system_audio {
            Some(stream) => stream.failed() || monitor.is_some_and(|id| id != stream.device_id()),
            None => monitor.is_some(),
        }
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        log::debug!("Captura Linux {:?} detenida", self.target);
    }
}

fn start_audio(source: CaptureSource<'_>, input: Arc<AudioInput>) -> Result<platform::mic::MicCapture, String> {
    platform::mic::MicCapture::start(source, move |samples, channels, rate| {
        if channels == 0 || samples.is_empty() {
            return;
        }
        if rate == 48_000 {
            input.push_interleaved(samples, channels, None);
        } else {
            let frames = samples.len() / channels;
            input.push_resampled(frames, rate, None, |i| {
                if channels == 1 {
                    [samples[i]; 2]
                } else {
                    [samples[i * channels], samples[i * channels + 1]]
                }
            });
        }
    })
}

pub struct AvCapture {
    _camera: Option<platform::v4l2::CameraCapture>,
    mic: Option<platform::mic::MicCapture>,
    mic_request: Option<(Option<String>, Instant)>,
}

impl AvCapture {
    pub fn camera(device_id: &str, slot: Arc<FrameSlot>, _canvas: (u32, u32), active: Arc<AtomicBool>) -> Self {
        let camera = match platform::v4l2::CameraCapture::start(device_id, move |frame| {
            if active.load(std::sync::atomic::Ordering::Acquire) {
                slot.publish(frame);
            }
        }) {
            Ok(camera) => Some(camera),
            Err(error) => {
                log::warn!("No se pudo iniciar la cámara {}: {error}", if device_id.is_empty() { "predeterminada" } else { device_id });
                None
            }
        };
        Self { _camera: camera, mic: None, mic_request: None }
    }

    pub fn microphone(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        let result = match device_id {
            Some(id) => start_audio(CaptureSource::Microphone(Some(id)), input.clone()).or_else(|error| {
                log::warn!("No se pudo abrir el micrófono elegido, se usa el predeterminado: {error}");
                start_audio(CaptureSource::Microphone(None), input)
            }),
            None => start_audio(CaptureSource::Microphone(None), input),
        };
        let mic = result.map_err(|error| log::warn!("No se pudo iniciar el micrófono Linux: {error}")).ok();
        Self { _camera: None, mic, mic_request: Some((device_id.map(str::to_owned), Instant::now())) }
    }

    pub fn needs_restart(&self, follow_default: bool) -> bool {
        let Some((wanted, started)) = &self.mic_request else { return false };
        if started.elapsed() < Duration::from_secs(3) {
            return false;
        }
        let current = match &self.mic {
            Some(stream) if stream.failed() => return true,
            Some(stream) => Some(stream.device_id()),
            None => None,
        };
        if let Some(wanted) = wanted {
            if current == Some(wanted) {
                return false;
            }
            if platform::mic::input_devices().iter().any(|device| device.id == *wanted) {
                return true;
            }
        }
        (follow_default || current.is_none())
            && platform::mic::default_input_device().is_some_and(|device| Some(device.id.as_str()) != current)
    }
}

/// Captura del audio de una aplicación (PipeWire) conectada a una entrada del
/// mezclador. La captura se reabre sola si el flujo desaparece (ver
/// `platform::app_audio`); soltar el handle la detiene.
pub struct AppAudio {
    _capture: Option<platform::app_audio::AppAudioCapture>,
}

impl AppAudio {
    pub fn start(app: &str, stream: &str, preferred_serial: Option<u32>, input: Arc<AudioInput>) -> Self {
        let capture = platform::app_audio::AppAudioCapture::start(app, stream, preferred_serial, move |samples, channels, rate| {
            if channels == 0 || samples.is_empty() {
                return;
            }
            if rate == SAMPLE_RATE {
                input.push_interleaved(samples, channels, None);
            } else {
                let frames = samples.len() / channels;
                input.push_resampled(frames, rate, None, |i| {
                    if channels == 1 {
                        [samples[i]; 2]
                    } else {
                        [samples[i * channels], samples[i * channels + 1]]
                    }
                });
            }
        })
        .map_err(|error| log::warn!("No se pudo capturar el audio de la aplicación «{app}»: {error}"))
        .ok();
        Self { _capture: capture }
    }
}
