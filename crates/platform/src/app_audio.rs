//! Audio de una aplicación concreta: captura el flujo de salida de una app
//! (una pestaña, un reproductor, un juego) sin quitarle sonido a los altavoces.
//!
//! En Linux se habla con PipeWire a través de sus herramientas oficiales
//! (`pw-dump` para listar los nodos `Stream/Output/Audio` y `pw-record
//! --target <nodo>` para capturar uno). En el resto de sistemas la lista está
//! vacía y la captura devuelve un error: la app enseña la función sólo donde
//! se puede usar.

use self::imp::Capture as ImpCapture;

/// Un flujo de audio que una aplicación está reproduciendo ahora mismo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppAudioStream {
    /// `object.serial` del nodo en PipeWire: es el identificador que espera
    /// `pw-record --target`. PipeWire lo cambia cada vez que la aplicación
    /// recrea el flujo; se usa para capturar, no se guarda como verdad eterna.
    pub serial: u32,
    /// Aplicación (`application.name`), p. ej. «zen» o «Spotify».
    pub app: String,
    /// Flujo concreto (`media.name`), p. ej. una pestaña o un archivo. Puede
    /// coincidir con la aplicación o estar vacío.
    pub stream: String,
}

impl AppAudioStream {
    /// Texto para la interfaz: «app» o «app — flujo».
    pub fn label(&self) -> String {
        let app = self.app.trim();
        let stream = self.stream.trim();
        if stream.is_empty() || stream == app {
            app.to_string()
        } else {
            format!("{app} — {stream}")
        }
    }
}

/// Flujos de salida activos ahora mismo, ordenados por aplicación y flujo.
pub fn list_streams() -> Vec<AppAudioStream> {
    imp::list_streams()
}

/// Busca el flujo que corresponde a una selección guardada (`app` y, si la
/// hay, `stream`). Si el título del flujo cambió pero la app sigue sonando,
/// basta la aplicación; así una pestaña que cambia de título no pierde su
/// audio. `preferred_serial` desempata entre varios flujos iguales.
pub fn resolve_stream(app: &str, stream: &str, preferred_serial: Option<u32>) -> Option<AppAudioStream> {
    let app = app.trim();
    if app.is_empty() {
        return None;
    }
    let streams = list_streams();
    pick_stream(&streams, app, stream, preferred_serial).cloned()
}

/// Elige entre `streams` el flujo que corresponde a la selección.
pub fn pick_stream<'a>(
    streams: &'a [AppAudioStream],
    app: &str,
    stream: &str,
    preferred_serial: Option<u32>,
) -> Option<&'a AppAudioStream> {
    let app = app.trim();
    let candidates: Vec<&AppAudioStream> = streams.iter().filter(|s| s.app == app).collect();
    if candidates.is_empty() {
        return None;
    }
    if let Some(serial) = preferred_serial
        && let Some(found) = candidates.iter().find(|s| s.serial == serial)
    {
        return Some(found);
    }
    let stream = stream.trim();
    if !stream.is_empty()
        && let Some(found) = candidates.iter().find(|s| s.stream == stream)
    {
        return Some(found);
    }
    Some(candidates[0])
}

/// Captura en curso de un flujo de aplicación. Se mantiene viva sola: si la
/// aplicación deja de sonar o recrea su flujo, espera a que vuelva y lo
/// reabre sin que nadie tenga que reiniciarla. Al soltarla se detiene.
pub struct AppAudioCapture {
    _inner: ImpCapture,
}

impl AppAudioCapture {
    /// Empieza a capturar el flujo que corresponde a `(app, stream)` como PCM
    /// f32 estéreo a 48 kHz. `preferred_serial` desempata entre varios flujos
    /// de la misma aplicación. `on_samples` recibe trozos de muestras
    /// entrelazadas; `channels` y `rate` describen su formato.
    pub fn start(
        app: &str,
        stream: &str,
        preferred_serial: Option<u32>,
        on_samples: impl FnMut(&[f32], usize, u32) + Send + 'static,
    ) -> Result<Self, String> {
        ImpCapture::start(app, stream, preferred_serial, Box::new(on_samples)).map(|inner| Self { _inner: inner })
    }
}

#[cfg(target_os = "linux")]
#[path = "app_audio_linux.rs"]
mod imp;

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::AppAudioStream;

    pub fn list_streams() -> Vec<AppAudioStream> {
        Vec::new()
    }

    pub struct Capture;

    impl Capture {
        pub fn start(
            _app: &str,
            _stream: &str,
            _preferred_serial: Option<u32>,
            _on_samples: Box<dyn FnMut(&[f32], usize, u32) + Send + 'static>,
        ) -> Result<Self, String> {
            Err("La captura de audio de aplicaciones sólo está disponible en Linux (PipeWire)".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(serial: u32, app: &str, stream: &str) -> AppAudioStream {
        AppAudioStream { serial, app: app.into(), stream: stream.into() }
    }

    #[test]
    fn selection_prefers_serial_then_stream_then_application() {
        let streams = [stream(1, "zen", "Tema A"), stream(2, "zen", "Tema B"), stream(3, "Spotify", "")];
        let pick = |app, stream, serial| pick_stream(&streams, app, stream, serial).map(|s| s.serial);
        // El flujo exacto de la app.
        assert_eq!(pick("zen", "Tema B", None), Some(2));
        // Si la pestaña cambió de título, sigue valiendo cualquier flujo de la app.
        assert_eq!(pick("zen", "Título viejo", None), Some(1));
        // El serial guardado manda mientras siga siendo de la misma app.
        assert_eq!(pick("zen", "Tema B", Some(1)), Some(1));
        // Otra app no se cuela aunque el serial exista.
        assert_eq!(pick("zen", "Tema B", Some(3)), Some(2));
        assert_eq!(pick("Firefox", "", None), None);
        assert_eq!(pick("  ", "Tema A", None), None);
    }

    #[test]
    fn labels_join_application_and_stream_only_when_they_differ() {
        assert_eq!(stream(1, "zen", "Tema A").label(), "zen — Tema A");
        assert_eq!(stream(2, "Spotify", "Spotify").label(), "Spotify");
        assert_eq!(stream(3, "pw-play", "").label(), "pw-play");
    }
}
