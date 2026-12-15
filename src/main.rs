// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Midulive: alternativa nativa a OBS para macOS. Todo el código `unsafe` (FFI con
//! los frameworks del sistema) vive en `crates/platform`, tras APIs seguras.
#![forbid(unsafe_code)]

#[macro_use]
mod i18n;
mod config;
mod engine;
mod logging;
mod mcp;
mod obs_import;
mod selftest;
mod tiktok;
mod twitch;
#[cfg(target_os = "macos")]
mod update;
mod youtube;
mod ui;

fn main() {
    let access = match std::env::args_os().nth(1).as_deref().and_then(|arg| arg.to_str()) {
        Some("--mcp") => Some(mcp::Access::Full),
        Some("--mcp-capture") => Some(mcp::Access::Capture),
        _ => None,
    };
    if let Some(access) = access {
        if let Err(error) = mcp::run_stdio(access) {
            eprintln!("Midulive MCP: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    // WebKit (fuentes de navegador) usa en este proceso su propio asignador, cuyo
    // hilo de limpieza suspende periódicamente todos los hilos (también los de
    // audio y composición) y gasta ~1,5 puntos de CPU con una página abierta. Con
    // el `malloc` del sistema (`Malloc=1`) no existe ese hilo. Sólo afecta a este
    // proceso (la página se ejecuta en el suyo).
    //
    // La variable tiene que estar en el entorno desde el principio: al abrir la
    // app la pone LaunchServices (`LSEnvironment` del Info.plist). Lanzada de otro
    // modo (`cargo run`, terminal), el proceso se reemplaza a sí mismo con ella
    // (`exec`, mismo PID): cambiar el entorno en marcha no es seguro, porque los
    // frameworks del sistema ya han creado hilos que podrían leerlo a la vez.
    if std::env::var_os("Malloc").is_none() {
        relaunch_with_env("Malloc", "1");
    }
    #[cfg(feature = "noise-filter")]
    if std::env::var_os("ORT_DYLIB_PATH").is_none_or(|path| path.is_empty()) {
        let filename = if cfg!(target_os = "macos") { "libonnxruntime.dylib" } else { "libonnxruntime.so" };
        let library = config::Config::path().with_file_name("onnxruntime").join(filename);
        if library.is_file() && let Ok(library) = library.canonicalize() {
            relaunch_with_env("ORT_DYLIB_PATH", &library);
        }
    }
    logging::init();
    log::info!(
        "Midulive {} · {} {} · {}",
        env!("CARGO_PKG_VERSION"),
        if cfg!(target_os = "macos") { "macOS" } else { "Linux" },
        platform::process::sysctl_string("kern.osproductversion").unwrap_or_default(),
        platform::process::sysctl_string("machdep.cpu.brand_string").unwrap_or_default(),
    );
    let args: Vec<String> = std::env::args().collect();
    #[cfg(target_os = "macos")]
    if args.iter().any(|a| a == update::FINISH_FLAG) {
        let code = update::finish(&args);
        logging::flush();
        std::process::exit(code);
    }
    if args.iter().any(|a| a == "--import-obs") {
        std::process::exit(obs_import::cli(&args));
    }
    if args.iter().any(|a| a == "--selftest") {
        // La prueba corre en un hilo; el principal atiende el run loop como en la app real
        // (AVFoundation lo necesita para entregar muestras).
        std::thread::spawn(move || std::process::exit(selftest::run(&args)));
        // Las fuentes de navegador necesitan NSApplication (sin icono en el Dock).
        #[cfg(target_os = "macos")]
        {
            if let Some(mtm) = objc2::MainThreadMarker::new() {
                let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
                app.setActivationPolicy(objc2_app_kit::NSApplicationActivationPolicy::Accessory);
            }
            objc2_core_foundation::CFRunLoop::run();
        }
        #[cfg(target_os = "linux")]
        {
            loop {
                std::thread::park();
            }
        }
        #[cfg(target_os = "macos")]
        return;
    }
    ui::run();
}

/// Reemplaza el proceso por el mismo ejecutable, con los mismos argumentos y
/// `key=value` en el entorno. Sólo vuelve si no se pudo (y se sigue sin ella).
fn relaunch_with_env(key: &str, value: impl AsRef<std::ffi::OsStr>) {
    use std::os::unix::process::CommandExt;
    let Ok(exe) = std::env::current_exe() else { return };
    let mut args = std::env::args_os();
    let arg0 = args.next().unwrap_or_else(|| exe.clone().into_os_string());
    let value = value.as_ref();
    let error = std::process::Command::new(&exe).arg0(arg0).args(args).env(key, value).exec();
    eprintln!("[WARN] No se pudo relanzar con {key}={}: {error}", value.to_string_lossy());
}
