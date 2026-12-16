//! Implementación PipeWire de `platform::app_audio` (Linux).
//!
//! Usa las herramientas oficiales de PipeWire, que ya vienen con el servidor:
//! `pw-dump` lista los nodos `Stream/Output/Audio` en JSON y `pw-record
//! --target <nodo> --container raw -` entrega el PCM del flujo elegido. Al
//! enlazar con el nodo de salida de la app, el sonido sigue saliendo por los
//! altavoces.

use super::AppAudioStream;
use serde_json::Value;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Espera tras terminar un flujo antes de buscar de nuevo la aplicación.
const RETRY_RESUME: Duration = Duration::from_millis(250);
/// Espera entre comprobaciones cuando la aplicación no está sonando: se
/// sondea `pw-dump` sin prisa.
const RETRY_IDLE: Duration = Duration::from_secs(1);
/// Cada cuánto se comprueba que el nodo capturado sigue existiendo. `pw-record`
/// no se cierra cuando su nodo objetivo desaparece: se queda entregando otra
/// entrada o silencio, así que hay que vigilarlo desde fuera.
const STREAM_CHECK: Duration = Duration::from_millis(750);

/// Busca una herramienta en el PATH y en las rutas habituales (la app puede
/// lanzarse desde el compositor con un PATH más corto).
fn tool(name: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for dir in ["/usr/bin", "/usr/sbin", "/bin", "/sbin", "/usr/local/bin"] {
        let candidate = std::path::Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn list_streams() -> Vec<AppAudioStream> {
    let Some(pw_dump) = tool("pw-dump") else { return Vec::new() };
    let Ok(output) = Command::new(pw_dump).stdin(Stdio::null()).stderr(Stdio::null()).output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let Ok(nodes) = serde_json::from_slice::<Value>(&output.stdout) else { return Vec::new() };
    let mut streams = Vec::new();
    for node in nodes.as_array().into_iter().flatten() {
        let info = &node["info"];
        let props = &info["props"];
        if props["media.class"].as_str() != Some("Stream/Output/Audio") {
            continue;
        }
        // Sólo los flujos que están sonando: un nodo en pausa (`idle`) no
        // entrega audio y `pw-record --target` se quedaría sin datos.
        if info["state"].as_str() != Some("running") {
            continue;
        }
        // `pw-record --target` espera el serial del nodo, no su id global.
        let Some(serial) = props["object.serial"]
            .as_u64()
            .or_else(|| node["id"].as_u64())
            .and_then(|value| u32::try_from(value).ok())
        else {
            continue;
        };
        let app = props["application.name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .or_else(|| props["node.name"].as_str().filter(|name| !name.is_empty()))
            .unwrap_or("Aplicación");
        let stream = props["media.name"].as_str().filter(|media| !media.is_empty()).unwrap_or("").to_string();
        streams.push(AppAudioStream { serial, app: app.to_string(), stream });
    }
    streams.sort_by(|a, b| a.app.to_lowercase().cmp(&b.app.to_lowercase()).then_with(|| a.stream.cmp(&b.stream)));
    streams
}

fn node_exists(serial: u32) -> bool {
    list_streams().iter().any(|stream| stream.serial == serial)
}

pub struct Capture {
    child: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    pub fn start(
        app: &str,
        stream: &str,
        preferred_serial: Option<u32>,
        mut on_samples: Box<dyn FnMut(&[f32], usize, u32) + Send + 'static>,
    ) -> Result<Self, String> {
        if tool("pw-dump").is_none() || tool("pw-record").is_none() {
            return Err("no se encontraron las herramientas de PipeWire (pw-dump / pw-record)".to_string());
        }
        let (app, stream) = (app.trim().to_string(), stream.trim().to_string());
        let child = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (child_thread, stop_thread) = (child.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("midulive-app-audio".into())
            .spawn(move || supervise(&app, &stream, preferred_serial, &child_thread, &stop_thread, &mut on_samples))
            .map_err(|error| format!("no se pudo iniciar el hilo de captura: {error}"))?;
        Ok(Self { child, stop, thread: Some(thread) })
    }
}

/// Mantiene viva la captura del flujo elegido: si no está sonando espera, y si
/// el flujo desaparece vuelve a abrir la captura cuando reaparece.
fn supervise(
    app: &str,
    stream: &str,
    preferred_serial: Option<u32>,
    child_cell: &Arc<Mutex<Option<Child>>>,
    stop: &Arc<AtomicBool>,
    on_samples: &mut Box<dyn FnMut(&[f32], usize, u32) + Send + 'static>,
) {
    let Some(pw_record) = tool("pw-record") else { return };
    let mut logged_missing = false;
    while !stop.load(Ordering::Relaxed) {
        let Some(target) = super::resolve_stream(app, stream, preferred_serial) else {
            if !logged_missing {
                log::info!("Audio de aplicación: esperando a que suene «{app}»");
                logged_missing = true;
            }
            sleep_unless_stopped(RETRY_IDLE, stop);
            continue;
        };
        logged_missing = false;
        let mut command = Command::new(&pw_record);
        command
            .args([
                "--target",
                &target.serial.to_string(),
                "--rate",
                "48000",
                "--channels",
                "2",
                "--format",
                "f32",
                "--latency",
                "20ms",
                "--container",
                "raw",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Si el proceso de Midulive muere de golpe, el hijo no debe quedar vivo.
        unsafe {
            use std::os::unix::process::CommandExt as _;
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let spawned = command.spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                log::warn!("Audio de aplicación: no se pudo iniciar pw-record: {error}");
                sleep_unless_stopped(RETRY_IDLE, stop);
                continue;
            }
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            sleep_unless_stopped(RETRY_IDLE, stop);
            continue;
        };
        log::info!("Capturando el audio de la aplicación: {}", target.label());
        *child_cell.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
        let (tx, rx) = mpsc::channel::<Vec<f32>>();
        let reader = std::thread::Builder::new()
            .name("midulive-app-audio-read".into())
            .spawn(move || read_stream(stdout, tx))
            .ok();
        let mut last_check = std::time::Instant::now();
        while !stop.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(samples) => on_samples(&samples, 2, 48_000),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if last_check.elapsed() >= STREAM_CHECK {
                last_check = std::time::Instant::now();
                if !node_exists(target.serial) {
                    log::info!("Audio de aplicación: «{}» dejó de sonar", target.label());
                    break;
                }
            }
        }
        // Cierra el proceso y espera al lector antes de volver a buscar la app.
        if let Some(mut child) = child_cell.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = reader {
            let _ = reader.join();
        }
        if !stop.load(Ordering::Relaxed) {
            sleep_unless_stopped(RETRY_RESUME, stop);
        }
    }
}

/// Lee el PCM f32 estéreo que entrega `pw-record` y lo pasa en trozos al
/// consumidor, manteniendo enteros los bytes que no completan una muestra.
fn read_stream(mut stdout: impl Read, tx: mpsc::Sender<Vec<f32>>) {
    let mut buf = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        match stdout.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                pending.extend_from_slice(&buf[..n]);
                let whole = pending.len() / 4 * 4;
                if whole >= 4 {
                    let mut samples = Vec::with_capacity(whole / 4);
                    for chunk in pending[..whole].chunks_exact(4) {
                        samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                    }
                    pending.drain(..whole);
                    if tx.send(samples).is_err() {
                        break;
                    }
                }
            }
        }
    }
}

fn sleep_unless_stopped(duration: Duration, stop: &AtomicBool) {
    let deadline = std::time::Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
