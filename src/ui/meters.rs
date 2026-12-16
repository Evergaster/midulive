//! Vúmetros del mezclador. Leen los picos del motor ~60 veces por segundo y los
//! pasan por dos etapas:
//!
//! 1. Pico retenido: subida inmediata (un pico, y sobre todo una saturación, no
//!    se pierde) y caída a velocidad constante en dB.
//! 2. Barra: persigue al pico retenido con una constante de tiempo corta, que
//!    redondea los saltos y los cambios de dirección para que se mueva fluida.
//!
//! El color sigue una escala fija por zonas de dB (verde → amarillo → rojo): cada
//! tramo de la barra tiene siempre el mismo color, así se ve de un vistazo cuándo
//! el audio va demasiado fuerte.
//!
//! Es una entidad aparte de `MainView` para que su refresco sólo repinte el
//! panel inferior y no todas las vistas que observan el estado de la app.

use super::palette;
use arrayvec::ArrayVec;
use crate::engine::Engine;
use gpui_kit::*;
use std::time::{Duration, Instant};

/// Suelo de los medidores (dB FS).
pub const FLOOR_DB: f32 = -60.;
/// Cada cuánto se leen los picos (~60 Hz).
const INTERVAL: Duration = Duration::from_millis(16);
/// Con la ventana oculta (el preview no se pinta) basta con leerlos de vez en
/// cuando: los picos se acumulan entre lecturas y no se pierde ninguno.
const HIDDEN_INTERVAL: Duration = Duration::from_millis(250);
/// Velocidad de caída del pico retenido.
const RELEASE_DB_PER_SEC: f32 = 22.;
/// Constante de tiempo con la que la barra sigue al pico retenido.
const SMOOTH_SECS: f32 = 0.03;
/// A menos de esto del suelo la barra se da por vacía (el seguimiento exponencial
/// nunca llega del todo y, si no, en silencio se repintaría sin parar).
const SNAP_DB: f32 = 0.05;
/// Cambio mínimo que merece repintar (≈ 0,2 % del ancho de la barra).
const REDRAW_DB: f32 = 0.12;
/// Mientras llegan frames del preview, los vúmetros se actualizan en el mismo
/// repintado que cada frame y el temporizador sólo cubre los huecos: espera
/// este margen de más para no adelantarse al siguiente frame. Si no, en una
/// pantalla de 120 Hz cada frame del preview y cada lectura de los vúmetros
/// serían repintados distintos de toda la ventana.
const PREVIEW_SLACK: Duration = Duration::from_millis(4);
/// Un frame del preview más antiguo que esto ya no marca el ritmo.
const PREVIEW_RECENT: Duration = Duration::from_millis(100);
/// Umbral de señal para el estado del canal, por encima del suelo del vúmetro.
const SIGNAL_DB: f32 = -55.;

/// Pico lineal (0…1+) → dB FS, con suelo en `FLOOR_DB`.
pub fn to_db(peak: f32) -> f32 {
    (20. * peak.max(1e-6).log10()).max(FLOOR_DB)
}

/// Avanza el pico retenido `dt` segundos hacia el último pico leído.
pub fn hold(held_db: f32, peak_db: f32, dt: f32) -> f32 {
    if peak_db >= held_db {
        peak_db
    } else {
        (held_db - RELEASE_DB_PER_SEC * dt).max(peak_db)
    }
}

/// Avanza la barra `dt` segundos hacia el pico retenido.
pub fn follow(shown_db: f32, held_db: f32, dt: f32) -> f32 {
    let k = 1. - (-dt / SMOOTH_SECS).exp();
    let db = shown_db + (held_db - shown_db) * k;
    if db - FLOOR_DB < SNAP_DB { FLOOR_DB } else { db }
}

/// Fracción de la barra (0…1) para un nivel en dB.
pub fn fraction(db: f32) -> f32 {
    ((db - FLOOR_DB) / -FLOOR_DB).clamp(0., 1.)
}

/// Escala de color (dB, color); entre dos puntos el color se degrada. Verde con
/// margen, amarillo cuando ya va alto, rojo cuando roza la saturación.
fn color_stops() -> [(f32, Hsla); 5] {
    [
        (FLOOR_DB, palette::ok()),
        (-18., palette::ok()),
        (-9., palette::warn()),
        (-3., palette::live()),
        (0., palette::live()),
    ]
}

/// Mezcla lineal en RGB, como interpola GPUI los degradados.
fn mix(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let (a, b) = (a.to_rgb(), b.to_rgb());
    let l = |x: f32, y: f32| x + (y - x) * t;
    Rgba { r: l(a.r, b.r), g: l(a.g, b.g), b: l(a.b, b.b), a: l(a.a, b.a) }.into()
}

/// Tramos de una barra que llega hasta `db`: (ancho relativo a la barra, color
/// inicial, color final). Juntos pintan la escala de color cortada en el nivel.
pub fn segments(db: f32) -> ArrayVec<(f32, Hsla, Hsla), 4> {
    let stops = color_stops();
    let mut out = ArrayVec::new();
    for pair in stops.windows(2) {
        let ((a, from), (b, to)) = (pair[0], pair[1]);
        if db <= a {
            break;
        }
        let end = db.min(b);
        let to = if end < b { mix(from, to, (end - a) / (b - a)) } else { to };
        out.push((fraction(end) - fraction(a), from, to));
    }
    out
}

/// Siguiente lectura del temporizador tras la de `last`: con frames del preview
/// recientes, un poco más tarde, para que la lectura vaya con el siguiente frame.
fn next_due(last: Instant, last_preview: Option<Instant>, interval: Duration, now: Instant) -> Instant {
    let pacing = last_preview.is_some_and(|t| now.saturating_duration_since(t) < PREVIEW_RECENT);
    last + interval + if pacing { PREVIEW_SLACK } else { Duration::ZERO }
}

pub struct Meters {
    engine: Engine,
    /// Nivel mostrado (dB): micro L/R, sistema L/R, aplicación L/R, máster L/R.
    pub db: [f32; 8],
    mic_live: bool,
    system_live: bool,
    app_live: bool,
    /// El micrófono llega recortado del dispositivo.
    pub mic_clipping: bool,
    /// Pico retenido de cada barra (dB).
    held: [f32; 8],
    /// Niveles del último repintado.
    drawn: [f32; 8],
    last: Instant,
    /// Último frame del preview (marca el ritmo mientras llegan).
    last_preview: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputSignal {
    #[default]
    NoData,
    Quiet,
    Active,
}

impl InputSignal {
    fn from_meter(live: bool, left: f32, right: f32) -> Self {
        if !live {
            Self::NoData
        } else if left.max(right) >= SIGNAL_DB {
            Self::Active
        } else {
            Self::Quiet
        }
    }
}

impl Meters {
    pub fn input_signals(&self) -> [InputSignal; 3] {
        [
            InputSignal::from_meter(self.mic_live, self.db[0], self.db[1]),
            InputSignal::from_meter(self.system_live, self.db[2], self.db[3]),
            InputSignal::from_meter(self.app_live, self.db[4], self.db[5]),
        ]
    }

    pub fn new(engine: Engine, cx: &mut Context<Self>) -> Self {
        let visible = engine.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let interval = if visible.preview_visible() { INTERVAL } else { HIDDEN_INTERVAL };
                let Ok(due) = this.read_with(cx, |this, _| this.due(interval, Instant::now())) else { break };
                let wait = due.saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    cx.background_executor().timer(wait).await;
                }
                // Un frame del preview puede haberlos actualizado mientras tanto.
                let ticked = this.update(cx, |this, cx| {
                    if Instant::now() >= this.due(interval, Instant::now()) {
                        this.tick(cx);
                    }
                });
                if ticked.is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            engine,
            db: [FLOOR_DB; 8],
            mic_live: false,
            system_live: false,
            app_live: false,
            mic_clipping: false,
            held: [FLOOR_DB; 8],
            drawn: [FLOOR_DB; 8],
            last: Instant::now(),
            last_preview: None,
        }
    }

    /// Cuándo toca la siguiente lectura del temporizador.
    fn due(&self, interval: Duration, now: Instant) -> Instant {
        next_due(self.last, self.last_preview, interval, now)
    }

    /// Llega un frame del preview: se leen los picos ya para que el mismo
    /// repintado pinte ambos (salvo que la última lectura sea muy reciente).
    // Los tests headless no reciben frames del compositor (ver `PreviewView::new`).
    #[cfg_attr(test, allow(dead_code))]
    pub fn preview_frame(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.last_preview = Some(now);
        if now.saturating_duration_since(self.last) >= INTERVAL / 2 {
            self.tick(cx);
        }
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        // Tras una pausa larga (ventana oculta, sistema cargado) no se anima la caída acumulada.
        let dt = now.saturating_duration_since(self.last).as_secs_f32().min(0.1);
        self.last = now;
        let raw = self.engine.levels();
        let previous_signals = self.input_signals();
        let peaks = [
            raw.mic.0, raw.mic.1, raw.system.0, raw.system.1, raw.app.0, raw.app.1, raw.master.0, raw.master.1,
        ];
        let mut changed = self.mic_live != raw.mic_live
            || self.system_live != raw.system_live
            || self.app_live != raw.app_live
            || self.mic_clipping != raw.mic_clipping;
        self.mic_live = raw.mic_live;
        self.system_live = raw.system_live;
        self.app_live = raw.app_live;
        self.mic_clipping = raw.mic_clipping;
        for ((shown, held), peak) in self.db.iter_mut().zip(&mut self.held).zip(peaks) {
            *held = hold(*held, to_db(peak), dt);
            *shown = follow(*shown, *held, dt);
        }
        changed |= previous_signals != self.input_signals();
        // Sólo se repinta si el cambio se nota; en silencio no hay repintados.
        changed |= self.db.iter().zip(&self.drawn).any(|(db, drawn)| {
            (db - drawn).abs() >= REDRAW_DB || (*db == FLOOR_DB) != (*drawn == FLOOR_DB)
        });
        if changed {
            self.drawn = self.db;
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::InputSignal;
    use super::{FLOOR_DB, RELEASE_DB_PER_SEC, follow, fraction, hold, mix, palette, segments, to_db};
    use super::{INTERVAL, PREVIEW_RECENT, PREVIEW_SLACK, next_due};
    use std::time::Instant;

    #[test]
    fn input_status_distinguishes_samples_in_silence_from_missing_samples() {
        assert_eq!(InputSignal::from_meter(false, -10., -10.), InputSignal::NoData);
        assert_eq!(InputSignal::from_meter(true, FLOOR_DB, FLOOR_DB), InputSignal::Quiet);
        assert_eq!(InputSignal::from_meter(true, FLOOR_DB, -18.), InputSignal::Active);
    }

    /// Con frames del preview recientes, el temporizador espera un poco más para
    /// que la lectura vaya en el repintado del siguiente frame; sin ellos, su ritmo normal.
    #[test]
    fn timer_yields_to_preview_frames_while_they_arrive() {
        let start = Instant::now();
        assert_eq!(next_due(start, None, INTERVAL, start), start + INTERVAL);
        assert_eq!(next_due(start, Some(start), INTERVAL, start), start + INTERVAL + PREVIEW_SLACK);
        assert_eq!(next_due(start, Some(start), INTERVAL, start + PREVIEW_RECENT), start + INTERVAL);
        // A 60 fps el siguiente frame (16,7 ms) llega antes que el temporizador.
        assert!(next_due(start, Some(start), INTERVAL, start) > start + std::time::Duration::from_micros(16_667));
    }

    const DT: f32 = 1. / 60.;

    #[test]
    fn held_peak_rises_fast_and_falls_at_a_constant_rate() {
        // Subida: inmediata, para que una saturación no se pierda.
        assert_eq!(hold(FLOOR_DB, -1., DT), -1.);
        // Caída: lineal en dB, sin saltos, hasta el nuevo nivel.
        let mut db = -6.;
        let mut frames = 0;
        while db > -40. {
            let next = hold(db, FLOOR_DB, DT);
            assert!(db - next <= RELEASE_DB_PER_SEC * DT + 1e-4, "salto de {} dB", db - next);
            db = next;
            frames += 1;
        }
        let secs = frames as f32 * DT;
        assert!((1.3..1.8).contains(&secs), "caer 34 dB tarda {secs} s");
        // Nunca baja del pico actual.
        assert_eq!(hold(-10., -12., 1.), -12.);
    }

    /// Simula `frames` lecturas a 60 Hz; devuelve el máximo y el último nivel mostrado.
    fn run(shown: &mut f32, held: &mut f32, peaks: impl IntoIterator<Item = f32>) -> f32 {
        let mut max = FLOOR_DB;
        for peak in peaks {
            *held = hold(*held, peak, DT);
            *shown = follow(*shown, *held, DT);
            max = max.max(*shown);
        }
        max
    }

    #[test]
    fn bar_moves_smoothly_but_still_shows_clipping() {
        // Una subida brusca se reparte en varios fotogramas…
        let (mut shown, mut held) = (FLOOR_DB, FLOOR_DB);
        run(&mut shown, &mut held, [-6.]);
        assert!(shown < -30., "la barra salta de golpe a {shown} dB");
        // …pero llega enseguida (≈ 0,13 s) a menos de 1 dB.
        run(&mut shown, &mut held, std::iter::repeat_n(-6., 7));
        assert!(shown > -7., "la barra va lenta: {shown} dB");
        // Un solo bloque saturado entre silencio llega a la zona roja.
        let (mut shown, mut held) = (-30., -30.);
        let max = run(&mut shown, &mut held, std::iter::once(0.).chain(std::iter::repeat_n(FLOOR_DB, 20)));
        assert!(max > -3., "una saturación sólo llega a {max} dB");
        // En silencio acaba exactamente en el suelo (y deja de repintar).
        run(&mut shown, &mut held, std::iter::repeat_n(FLOOR_DB, 300));
        assert_eq!(shown, FLOOR_DB);
    }

    #[test]
    fn maps_levels_to_bar_fraction() {
        assert_eq!(to_db(0.), FLOOR_DB);
        assert!((to_db(1.) - 0.).abs() < 1e-4);
        assert_eq!(fraction(FLOOR_DB), 0.);
        assert_eq!(fraction(0.), 1.);
        assert!((fraction(-30.) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn segments_paint_a_fixed_color_scale_cut_at_the_level() {
        assert!(segments(FLOOR_DB).is_empty());
        // Nivel bajo: sólo verde.
        let low = segments(-30.);
        assert_eq!(low.len(), 1);
        assert_eq!((low[0].1, low[0].2), (palette::ok(), palette::ok()));
        assert!((low[0].0 - 0.5).abs() < 1e-6);
        // A media zona el último tramo acaba en el color intermedio, y la barra
        // completa ocupa justo hasta el nivel.
        let mid = segments(-13.5);
        assert_eq!(mid.len(), 2);
        assert_eq!(mid[1].2, mix(palette::ok(), palette::warn(), 0.5));
        assert!((mid.iter().map(|s| s.0).sum::<f32>() - fraction(-13.5)).abs() < 1e-6);
        // Al máximo se recorre toda la escala y acaba en rojo.
        let full = segments(0.);
        assert_eq!(full.len(), 4);
        assert_eq!(full[3].2, palette::live());
        assert!((full.iter().map(|s| s.0).sum::<f32>() - 1.).abs() < 1e-6);
    }
}
