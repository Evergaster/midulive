// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Capa segura sobre las APIs del sistema que usa Midulive.
//!
//! Todo el código `unsafe` del proyecto vive en este crate. En macOS son llamadas
//! FFI a los frameworks del sistema; en Linux los backends PipeWire/V4L2/Vulkan
//! seguirán la misma regla. La aplicación (`midulive`) declara
//! `#![forbid(unsafe_code)]` y sólo usa estas APIs.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod audio_devices;

#[cfg(target_os = "macos")]
pub mod aac;
#[cfg(target_os = "macos")]
pub mod av;
#[cfg(target_os = "macos")]
pub mod capture;
#[cfg(target_os = "macos")]
pub mod cf;
#[cfg(target_os = "macos")]
pub mod cg;
#[cfg(target_os = "macos")]
pub mod ci;
#[cfg(target_os = "macos")]
pub mod cm;
#[cfg(target_os = "macos")]
pub mod consts;
#[cfg(target_os = "macos")]
#[path = "cv_macos.rs"]
pub mod cv;
#[cfg(target_os = "macos")]
pub mod fs;
#[cfg(target_os = "macos")]
pub mod input;
#[cfg(target_os = "macos")]
pub mod iokit;
#[cfg(target_os = "macos")]
pub mod metal;
#[cfg(target_os = "macos")]
#[path = "process_macos.rs"]
pub mod process;
#[cfg(target_os = "macos")]
pub mod text;
#[cfg(target_os = "macos")]
pub mod vision;
#[cfg(target_os = "macos")]
pub mod vt;
#[cfg(target_os = "macos")]
pub mod web;

pub mod app_audio;

#[cfg(target_os = "linux")]
#[path = "aac_linux.rs"]
pub mod aac;
#[cfg(target_os = "linux")]
mod annexb;
#[cfg(target_os = "linux")]
#[path = "cg_linux.rs"]
pub mod cg;
#[cfg(target_os = "linux")]
#[path = "ci_linux.rs"]
pub mod ci;
#[cfg(target_os = "linux")]
#[path = "cv_linux.rs"]
pub mod cv;
#[cfg(target_os = "linux")]
pub mod dmabuf;
#[cfg(target_os = "linux")]
#[path = "h264_linux.rs"]
pub mod h264;
#[cfg(target_os = "linux")]
#[path = "input_linux.rs"]
pub mod input;
#[cfg(target_os = "linux")]
#[path = "iokit_linux.rs"]
pub mod iokit;
#[cfg(target_os = "linux")]
pub mod mic;
#[cfg(target_os = "linux")]
pub mod nvenc;
#[cfg(target_os = "linux")]
pub mod pipewire;
#[cfg(target_os = "linux")]
#[path = "process_linux.rs"]
pub mod process;
#[cfg(target_os = "linux")]
pub mod v4l2;
#[cfg(target_os = "linux")]
pub mod vaapi;
#[cfg(target_os = "linux")]
pub mod vulkan;
#[cfg(target_os = "linux")]
pub mod vulkan_compositor;
#[cfg(target_os = "linux")]
pub mod vulkan_shared;
#[cfg(target_os = "linux")]
pub mod vulkan_video;
#[cfg(target_os = "linux")]
pub mod x11;
#[cfg(target_os = "linux")]
#[path = "web_linux.rs"]
pub mod web;

/// Ejecuta una función en el contexto de autorelease del sistema operativo.
/// En Linux no existe autoreleasepool: es una llamada directa.
#[cfg(target_os = "linux")]
pub fn autoreleasepool<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// Ejecuta una función en un autoreleasepool de Objective-C.
#[cfg(target_os = "macos")]
pub fn autoreleasepool<R>(f: impl FnOnce() -> R) -> R {
    objc2::rc::autoreleasepool(|_| f())
}

/// Ejecuta código de Rust llamado desde el sistema (callbacks, delegados,
/// bloques) dentro de un `autoreleasepool`. Un pánico no puede atravesar marcos
/// de C/Objective-C: si ocurre, el hook ya lo ha registrado en disco y se
/// devuelve el valor de reserva sin tumbar la emisión.
pub(crate) fn from_system_or<R>(default: R, f: impl FnOnce() -> R) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| autoreleasepool(f))) {
        Ok(value) => value,
        Err(_) => default,
    }
}

pub(crate) fn from_system(f: impl FnOnce()) {
    from_system_or((), f);
}
