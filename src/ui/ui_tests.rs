//! Pruebas de integración de la UI en ventana headless.

use super::main_view::{BOTTOM, LEFT, MainView, RIGHT, Shell, TOP, drag_crop};
use super::{dialogs, gpu, settings};
use crate::config::{Canvas, Config, Crop, MIN_VISIBLE, Platform, SourceKind};
use gpui_kit::component::WindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext, WindowOptions};

mod canvases;
mod editing;
mod bench;

/// Fuerza layout, prepaint y paint de un frame completo (detecta pánicos de render).
fn frame(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    window.refresh();
    let _ = window.draw(cx);
}

fn test_config() -> Config {
    // Perfil aislado: nunca toca la configuración real ni abre dispositivos.
    let dir = std::env::temp_dir().join(format!("midulive-ui-test-{}", std::process::id()));
    crate::config::use_test_dir(dir);
    let mut config = Config::default();
    config.audio.mic_enabled = false;
    config.audio.system_enabled = false;
    config
}

pub(super) fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<MainView>) {
    let (handle, shell) = open_shell(cx, test_config());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    (handle, main)
}

fn open_shell(cx: &mut TestAppContext, config: Config) -> (AnyWindowHandle, Entity<Shell>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_reduce_motion(true);
    });
    let (handle, shell) = cx
        .update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Shell::new(config, window, cx))
            })
        })
        .expect("open window");
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    (handle, shell)
}

#[gpui_kit::test]
fn quit_can_be_cancelled_during_a_stream_and_recording(cx: &mut TestAppContext) {
    let mut config = test_config();
    config.output.record_dir = Config::path().parent().unwrap().to_string_lossy().into_owned();
    let dest = config.destinations.iter_mut().find(|d| d.platform == Platform::Instagram).unwrap();
    dest.server = "rtmp://127.0.0.1:9/live".into();
    dest.key = "test".into();
    dest.enabled = true;
    let (window, shell) = open_shell(cx, config);
    let main = shell.read_with(cx, |s, _| s.main().clone());
    let path = main.update(cx, |m, _| {
        m.engine.start_stream(&m.config).unwrap();
        m.engine.start_record(&m.config).unwrap()
    });
    cx.update_window(window, |_, window, cx| {
        main.update(cx, |m, cx| settings::open(m, window, cx));
        frame(window, cx);
    }).unwrap();
    cx.dispatch_action(window, super::Quit);
    cx.dispatch_action(window, super::Quit);
    cx.simulate_prompt_answer("Cancelar");
    cx.run_until_parked();
    assert!(!cx.has_pending_prompt());
    main.read_with(cx, |m, _| {
        assert!(m.engine.is_streaming() && m.engine.is_recording());
    });
    cx.dispatch_action(window, super::Quit);
    cx.simulate_prompt_answer("Detener y salir");
    cx.run_until_parked();
    assert!(cx.update_window(window, |_, _, _| ()).is_err());
    main.read_with(cx, |m, _| {
        assert!(!m.engine.is_streaming() && !m.engine.is_recording());
    });
    let recording = std::fs::read(&path).unwrap();
    assert!(recording.windows(4).any(|tag| tag == b"moov"), "MP4 finalizado al salir");
    std::fs::remove_file(path).unwrap();
}

#[gpui_kit::test]
fn quit_while_idle_closes_without_prompting(cx: &mut TestAppContext) {
    let (window, _main) = open(cx);
    cx.dispatch_action(window, super::Quit);
    assert!(!cx.has_pending_prompt());
    assert!(cx.update_window(window, |_, _, _| ()).is_err());
}

/// El panel inferior y la barra de estado son vistas cacheadas: ni los frames
/// del preview ni los vúmetros (~60 Hz) las reconstruyen, el tick de cada
/// segundo en reposo sólo repinta la barra de estado y un cambio del estado de
/// la app repinta las dos.
#[gpui_kit::test]
fn dock_repaints_only_what_changes(cx: &mut TestAppContext) {
    let (handle, shell) = open_shell(cx, test_config());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    // Sin `refresh`: un frame normal reutiliza lo que no está sucio.
    let draw = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            let _ = window.draw(cx);
        })
        .unwrap()
    };
    let renders = |cx: &mut TestAppContext| shell.read_with(cx, |shell, cx| shell.dock_renders(cx));
    draw(cx);
    draw(cx);
    let start = renders(cx);
    assert!(start.0 > 0 && start.1 > 0, "se pintan al abrir: {start:?}");

    let meters = shell.read_with(cx, |shell, _| shell.dock_meters());
    for _ in 0..3 {
        meters.update(cx, |_, cx| cx.notify());
        draw(cx);
        shell.update(cx, |s, cx| s.notify_preview(cx));
        draw(cx);
    }
    assert_eq!(renders(cx), start, "ni los vúmetros ni el preview reconstruyen el panel");
    let panels = shell.read_with(cx, |shell, cx| shell.dock_panel_renders(cx));

    main.update(cx, |m, cx| m.tick(cx));
    draw(cx);
    assert_eq!(renders(cx), (start.0, start.1 + 1), "en reposo, el tick sólo repinta la barra de estado");

    assert_eq!(shell.read_with(cx, |shell, cx| shell.dock_panel_renders(cx)), panels, "ni sus columnas");
    main.update(cx, |_, cx| cx.notify());
    draw(cx);
    assert_eq!(renders(cx), (start.0 + 1, start.1 + 2), "un cambio de la app repinta las dos");
    assert_eq!(shell.read_with(cx, |shell, cx| shell.dock_panel_renders(cx)), panels.map(|n| n + 1), "y todas las columnas");
    main.update(cx, |m, _| m.engine.shutdown());
}

/// En directo, el tick de cada segundo rehace lo que muestra el reloj, los kbps
/// y el estado de los destinos (barras superior y de estado, columnas de
/// destinos y controles), no escenas, fuentes, mezclador ni lo que sólo sigue a
/// la app (Ajustes, editor de fuente…).
#[gpui_kit::test]
fn live_tick_only_rebuilds_the_live_stats(cx: &mut TestAppContext) {
    let mut config = test_config();
    let dest = config.destinations.iter_mut().find(|d| d.platform == Platform::Instagram).unwrap();
    dest.server = "rtmp://127.0.0.1:9/live".into();
    dest.key = "test".into();
    dest.enabled = true;
    let (handle, shell) = open_shell(cx, config);
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let draw = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            let _ = window.draw(cx);
        })
        .unwrap()
    };
    main.update(cx, |m, cx| {
        m.engine.start_stream(&m.config).unwrap();
        m.tick(cx);
    });
    draw(cx);
    // Lo que observa la app entera (preview, Ajustes, paneles) no se entera.
    let app_changes = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = app_changes.clone();
    let _sub = cx.update(|cx| cx.observe(&main, move |_, _| counter.set(counter.get() + 1)));
    let (dock, status) = shell.read_with(cx, |shell, cx| shell.dock_renders(cx));
    let [scenes, sources, mixer, dests, controls] = shell.read_with(cx, |shell, cx| shell.dock_panel_renders(cx));
    main.update(cx, |m, cx| m.tick(cx));
    draw(cx);
    assert_eq!(shell.read_with(cx, |shell, cx| shell.dock_renders(cx)), (dock + 1, status + 1), "panel y barra de estado");
    assert_eq!(
        shell.read_with(cx, |shell, cx| shell.dock_panel_renders(cx)),
        [scenes, sources, mixer, dests + 1, controls + 1],
        "del panel, sólo destinos y controles",
    );
    assert_eq!(app_changes.get(), 0, "sin avisar a toda la ventana");
    main.update(cx, |m, _| {
        m.engine.stop_stream();
        m.engine.shutdown();
    });
}

/// Arrastrar una fuente en el preview sólo repinta el preview hasta soltarla;
/// entonces se repinta el resto (deshacer, panel de fuentes…).
#[gpui_kit::test]
fn dragging_in_the_preview_only_rebuilds_the_preview(cx: &mut TestAppContext) {
    let (handle, shell) = open_shell(cx, test_config());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let draw = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            let _ = window.draw(cx);
        })
        .unwrap()
    };
    let id = main.update(cx, |m, cx| {
        let id = m.add_source("Color".into(), SourceKind::Color { rgb: 0x112233 }, cx);
        m.fit_to_canvas(id, cx);
        m.test_drag_step(Some((960., 540.)), true, cx);
        id
    });
    draw(cx);
    let renders = |cx: &mut TestAppContext| {
        shell.read_with(cx, |shell, cx| (shell.dock_renders(cx), shell.preview_renders(cx)))
    };
    let (dock, mut preview) = renders(cx);
    for step in 1..=3 {
        main.update(cx, |m, cx| m.test_drag_step(Some((960. + step as f32 * 10., 540.)), false, cx));
        draw(cx);
        let (now, previewed) = renders(cx);
        assert_eq!(now, dock, "paso {step}: ni el panel ni la barra de estado");
        assert!(previewed > preview, "paso {step}: el preview sí");
        preview = previewed;
    }
    main.update(cx, |m, cx| m.test_drag_step(None, false, cx));
    draw(cx);
    let (after, _) = renders(cx);
    assert_eq!(after.0, dock.0 + 1, "al soltar se repinta el panel");
    main.update(cx, |m, _| {
        assert_eq!(m.source(id).unwrap().x, 30.);
        m.engine.shutdown();
    });
}

/// La capa de diálogos se reconstruye con cada frame de la ventana: el cuerpo
/// de Ajustes va cacheado y no se rehace con los frames del preview.
#[gpui_kit::test]
fn settings_body_is_not_rebuilt_by_preview_frames(cx: &mut TestAppContext) {
    let (handle, shell) = open_shell(cx, test_config());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let draw = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            let _ = window.draw(cx);
        })
        .unwrap()
    };
    cx.update_window(handle, |_, window, cx| main.update(cx, |m, cx| settings::open_tab(m, 1, window, cx)))
        .unwrap();
    draw(cx);
    draw(cx);
    let start = settings::renders();
    assert!(start > 0, "se pinta al abrir");
    for _ in 0..3 {
        shell.update(cx, |s, cx| s.notify_preview(cx));
        draw(cx);
    }
    assert_eq!(settings::renders(), start, "los frames del preview no lo reconstruyen");
    main.update(cx, |_, cx| cx.notify());
    draw(cx);
    assert_eq!(settings::renders(), start + 1, "un cambio de la app sí");
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn application_audio_source_is_audio_only_and_its_editor_renders(cx: &mut TestAppContext) {
    use crate::config::ApplicationAudio;
    // Ventana alta: el canal «Audio de las aplicaciones» queda dentro del
    // área visible y el desplegable se puede pulsar de verdad.
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_reduce_motion(true);
    });
    let options = gpui_kit::WindowOptions {
        window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds {
            origin: gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(0.)),
            size: gpui_kit::size(gpui_kit::px(1400.), gpui_kit::px(1400.)),
        })),
        ..gpui_kit::WindowOptions::default()
    };
    let (handle, shell) = cx
        .update(|cx| {
            gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Shell::new(test_config(), window, cx)))
        })
        .expect("open window");
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let audio = ApplicationAudio {
        app: "aplicacion-de-prueba".into(),
        stream: "flujo.wav".into(),
        serial: None,
        ..Default::default()
    };
    let id = main.update(cx, |m, cx| {
        m.add_source("Audio de aplicación".into(), SourceKind::ApplicationAudio(audio), cx)
    });
    main.read_with(cx, |m, _| {
        let source = m.source(id).unwrap();
        assert!(!source.kind.is_visual(), "no tiene imagen en el lienzo");
        assert!(!source.kind.supports_crop() && !source.kind.supports_effects());
        assert_eq!(source.kind.type_label(), "Audio de aplicación");
    });
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| dialogs::edit_source(m, id, window, cx));
        frame(window, cx);
        frame(window, cx);
        window.close_dialog(cx);
    })
    .unwrap();
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn each_application_source_can_be_controlled_independently_from_the_mixer(cx: &mut TestAppContext) {
    use crate::config::ApplicationAudio;
    let (handle, shell) = open_shell(cx, test_config());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let audio = |app: &str| {
        SourceKind::ApplicationAudio(ApplicationAudio { app: app.into(), stream: format!("{app}.wav"), ..Default::default() })
    };
    let zen = main.update(cx, |m, cx| m.add_source("Zen — YouTube".into(), audio("Zen"), cx));
    let spotify = main.update(cx, |m, cx| m.add_source("Spotify".into(), audio("Spotify"), cx));
    main.read_with(cx, |m, _| {
        let listed = m.application_audio_sources();
        assert_eq!(listed.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Zen — YouTube", "Spotify"]);
        assert!(listed.iter().all(|s| !s.muted && (s.volume - 1.0).abs() < 0.001));
        assert!(m.app_audio_sliders.contains_key(&zen) && m.app_audio_sliders.contains_key(&spotify));
    });
    // Silenciar Zen no toca a Spotify ni al silencio general del bus.
    main.update(cx, |m, cx| m.set_application_audio_muted(zen, true, cx));
    main.update(cx, |m, cx| m.set_application_audio_volume(zen, 0.4, cx));
    main.read_with(cx, |m, _| {
        let state = |id| match &m.source(id).unwrap().kind {
            SourceKind::ApplicationAudio(audio) => (audio.volume, audio.muted),
            _ => panic!("no es una fuente de aplicación"),
        };
        assert_eq!(state(zen), (0.4, true), "Zen queda silenciada y con su volumen");
        assert_eq!(state(spotify), (1.0, false), "Spotify sigue sonando igual");
        assert!(!m.config.audio.app_muted, "el bus general no se silencia");
    });
    main.update(cx, |m, cx| m.set_application_audio_volume(spotify, 0.75, cx));
    main.read_with(cx, |m, _| {
        let state = |id| match &m.source(id).unwrap().kind {
            SourceKind::ApplicationAudio(audio) => (audio.volume, audio.muted),
            _ => panic!("no es una fuente de aplicación"),
        };
        assert_eq!(state(zen), (0.4, true));
        assert_eq!(state(spotify), (0.75, false));
    });
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    main.update(cx, |m, _| m.engine.shutdown());
}

/// El editor de una fuente y el panel de GPU tienen alto variable: van medidos
/// y cacheados, así que los frames del preview no los rehacen; un cambio de la
/// app, sí. El hueco que reservan es el alto natural de su contenido.
#[gpui_kit::test]
fn variable_height_dialogs_are_not_rebuilt_by_preview_frames(cx: &mut TestAppContext) {
    use super::measured;
    let (handle, shell) = open_shell(cx, test_config());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let id = main.update(cx, |m, cx| m.add_source("Texto".into(), SourceKind::Text { text: "Hola".into(), size: 48., rgb: 0xFFFFFF }, cx));
    let draw = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            let _ = window.draw(cx);
        })
        .unwrap()
    };
    let open_editor = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| main.update(cx, |m, cx| dialogs::edit_source(m, id, window, cx))).unwrap()
    };
    let open_gpu = |cx: &mut TestAppContext| cx.update_window(handle, |_, window, cx| gpu::open(main.clone(), window, cx)).unwrap();
    for open in [&open_editor as &dyn Fn(&mut TestAppContext), &open_gpu] {
        open(cx);
        // El primer frame lo mide sin caché; el segundo lo reserva con su alto.
        draw(cx);
        draw(cx);
        let start = measured::renders();
        for _ in 0..5 {
            shell.update(cx, |s, cx| s.notify_preview(cx));
            draw(cx);
        }
        assert_eq!(measured::renders(), start, "los frames del preview no lo reconstruyen");
        main.update(cx, |_, cx| cx.notify());
        draw(cx);
        assert_eq!(measured::renders(), start + 1, "un cambio de la app sí");
        cx.update_window(handle, |_, window, cx| window.close_dialog(cx)).unwrap();
        draw(cx);
    }

    // Si el contenido crece (aparecen avisos), el hueco toma el alto nuevo.
    open_gpu(cx);
    draw(cx);
    draw(cx);
    let before = measured::last_height().unwrap();
    main.update(cx, |m, cx| {
        m.stats.gpu.low_power_mode = true;
        m.stats.gpu.renderer = crate::engine::gpu::Renderer::Failed;
        cx.notify();
    });
    draw(cx);
    let grown = measured::last_height().unwrap();
    assert!(grown > before, "{grown:?} > {before:?}");
    draw(cx);
    let start = measured::renders();
    shell.update(cx, |s, cx| s.notify_preview(cx));
    draw(cx);
    assert_eq!(measured::renders(), start, "con el alto nuevo vuelve a la caché");
    assert_eq!(measured::last_height(), Some(grown));
    main.update(cx, |m, _| m.engine.shutdown());
}

/// El nivel de los vúmetros se pinta encima de sus pistas: el panel anota dónde
/// quedan (micro, sistema y máster; L y R) y siguen ahí aunque el panel se
/// reutilice de la caché.
#[gpui_kit::test]
fn meter_levels_are_painted_over_their_tracks(cx: &mut TestAppContext) {
    let (handle, shell) = open_shell(cx, test_config());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let slots = shell.read_with(cx, |shell, _| shell.meter_slots());
    let tracks: Vec<_> = slots.iter().map(|slot| slot.expect("cada barra anota su posición").0).collect();
    for track in &tracks {
        assert_eq!(f32::from(track.size.height), 4., "{track:?}");
        assert!(f32::from(track.size.width) > 100., "{track:?}");
    }
    // L y R de cada canal, una debajo de otra; los canales, de arriba abajo.
    for pair in tracks.chunks(2) {
        assert_eq!(pair[0].origin.x, pair[1].origin.x);
        assert_eq!(f32::from(pair[1].origin.y - pair[0].origin.y), 7.);
    }
    assert!(tracks[2].origin.y > tracks[1].origin.y && tracks[4].origin.y > tracks[3].origin.y);
    // Con nivel, el panel no se reconstruye y las posiciones no cambian.
    let meters = shell.read_with(cx, |shell, _| shell.dock_meters());
    let before = shell.read_with(cx, |shell, cx| shell.dock_renders(cx));
    meters.update(cx, |m, cx| {
        m.db = [-6., -3., -30., -12., -48., -48., 0., -60.];
        cx.notify();
    });
    cx.update_window(handle, |_, window, cx| {
        let _ = window.draw(cx);
    })
    .unwrap();
    assert_eq!(shell.read_with(cx, |shell, cx| shell.dock_renders(cx)), before);
    assert_eq!(shell.read_with(cx, |shell, _| shell.meter_slots()), slots);
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn renders_main_window_and_every_settings_tab(cx: &mut TestAppContext) {
    let mut config = test_config();
    config.vertical.enabled = true;
    config.add_vertical_destination(Platform::YouTube);
    let (handle, shell) = open_shell(cx, config);
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    main.update(cx, |m, cx| m.set_editing(Canvas::Vertical, cx));
    for tab in 0..6 {
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| settings::open_tab(m, tab, window, cx));
            frame(window, cx);
            assert!(window.has_active_dialog(cx), "ajustes, pestaña {tab}");
            window.close_dialog(cx);
        })
        .unwrap();
    }
    // Cada destino desplegado (cuenta, campos y opciones de su plataforma).
    let ids: Vec<u64> = main.read_with(cx, |m, _| m.config.destinations.iter().map(|d| d.id).collect());
    for id in ids {
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| settings::open_destination(m, id, window, cx));
            frame(window, cx);
            assert!(window.has_active_dialog(cx), "ajustes, destino {id}");
            window.close_dialog(cx);
        })
        .unwrap();
    }
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
#[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
fn monitoring_output_is_saved_independently_of_the_microphone(cx: &mut TestAppContext) {
    use ::platform::audio_devices::DeviceInfo;

    let (handle, main) = open(cx);
    let mic = Some("test-microphone".to_string());
    let output = "test-headphones".to_string();
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| {
            m.config.audio.mic_device = mic.clone();
            m.playback.connected = vec![DeviceInfo { id: output.clone(), name: "Test headphones".into() }];
            settings::open_tab(m, 3, window, cx);
        });
        frame(window, cx);
    }).unwrap();

    let mut cx = gpui_kit::VisualTestContext::from_window(handle, cx);
    let selector = cx.debug_bounds("monitor-output-device").unwrap();
    cx.simulate_click(gpui_kit::point(selector.left() + gpui_kit::px(10.), selector.center().y), gpui_kit::Modifiers::none());
    cx.update(|window, cx| frame(window, cx));
    cx.simulate_keystrokes("down down enter");

    main.update(&mut cx, |m, _| {
        assert_eq!(m.config.audio.monitor_output_device.as_deref(), Some(output.as_str()));
        assert_eq!(m.config.audio.mic_device, mic);
        assert!(!m.config.audio.mic_enabled);
        assert!(!m.config.audio.system_enabled);
        m.save_now();
        assert_eq!(Config::load().audio, m.config.audio);
        m.engine.shutdown();
    });
}

#[gpui_kit::test]
fn source_editing_flow(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    // Añadir texto abre el editor de propiedades.
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| dialogs::add_source(m, dialogs::NewSource::Text, window, cx));
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        frame(window, cx);
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| dialogs::add_source(m, dialogs::NewSource::Color, window, cx));
        window.close_all_dialogs(cx);
        main.update(cx, |m, cx| dialogs::rename_scene(m, window, cx));
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        frame(window, cx);
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
    })
    .unwrap();

    main.update(cx, |m, cx| {
        let sources = &m.config.active_scene().sources;
        assert_eq!(sources.len(), 2);
        assert!(matches!(sources[0].kind, SourceKind::Text { .. }));
        let color_id = sources[1].id;
        assert_eq!(m.selected, Some(color_id), "la fuente nueva queda seleccionada");

        // La fuente de color ocupa todo el lienzo: arrastrarla 100 px la mueve.
        m.test_drag((960., 540.), (1060., 640.), false, cx);
        let s = m.source(color_id).unwrap();
        assert_eq!((s.x, s.y), (100., 100.));

        // Cerca del borde se imanta a 0.
        m.test_drag((960., 540.), (865., 445.), false, cx);
        let s = m.source(color_id).unwrap();
        assert_eq!((s.x, s.y), (0., 0.));

        // Redimensionar desde la esquina inferior derecha mantiene la proporción 16:9.
        m.test_drag((1920., 1080.), (960., 800.), false, cx);
        let s = m.source(color_id).unwrap();
        assert_eq!((s.x, s.y, s.w, s.h), (0., 0., 960., 540.));

        // Bloqueada no se mueve.
        m.source_mut(color_id).unwrap().locked = true;
        m.test_drag((100., 100.), (300., 300.), false, cx);
        assert_eq!(m.source(color_id).unwrap().x, 0.);
        m.source_mut(color_id).unwrap().locked = false;

        m.fit_to_canvas(color_id, cx);
        let s = m.source(color_id).unwrap();
        assert_eq!((s.x, s.y, s.w, s.h), (0., 0., 1920., 1080.));
    });
}

#[gpui_kit::test]
fn stream_requires_a_configured_destination(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| {
            assert!(m.config.destinations.iter().any(|d| d.platform == Platform::Kick));
            m.toggle_stream(window, cx);
            assert!(!m.engine.is_streaming(), "sin destinos no debe emitir");
        });
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        frame(window, cx);
        let _ = window;
    })
    .unwrap();
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn side_handles_resize_one_axis_of_color_sources(cx: &mut TestAppContext) {
    let (_handle, main) = open(cx);
    main.update(cx, |m, cx| {
        let id = m.add_source("Color".into(), SourceKind::Color { rgb: 0xFF0000 }, cx);
        // Lateral derecho: sólo cambia el ancho.
        m.test_drag((1920., 540.), (1500., 700.), false, cx);
        assert_eq!(m.source(id).unwrap().rect(), (0., 0., 1500., 1080.));
        // Lateral superior: baja el borde de arriba sin tocar el de abajo.
        m.test_drag((750., 0.), (750., 100.), false, cx);
        assert_eq!(m.source(id).unwrap().rect(), (0., 100., 1500., 980.));
        // Un color sólido no se recorta.
        m.set_crop(id, Crop { left: 10., ..Crop::default() }, cx);
        assert!(m.source(id).unwrap().crop.is_empty());
    });
}

#[core::prelude::v1::test]
fn dragging_crop_handles() {
    let native = (1920., 1080.);
    // Pantalla a media escala en (100, 100): arrastrar el lateral izquierdo 50 px
    // recorta 100 px de la imagen original y deja el resto donde estaba.
    let rect = (100., 100., 960., 540.);
    let (moved, crop) = drag_crop(LEFT, (50., 0.), native, rect, Crop::default());
    assert_eq!(crop, Crop { left: 100., ..Crop::default() });
    assert_eq!(moved, (150., 100., 910., 540.));

    // Esquina inferior derecha con ⌥: recorta los dos lados a la vez.
    let (moved, crop) = drag_crop(RIGHT | BOTTOM, (-80., -40.), native, rect, Crop::default());
    assert_eq!(crop, Crop { right: 160., bottom: 80., ..Crop::default() });
    assert_eq!(moved, (100., 100., 880., 500.));

    // Volver hacia fuera deshace el recorte, pero nunca más allá de la imagen.
    let (moved, crop) = drag_crop(TOP, (0., -500.), native, (100., 150., 960., 490.), Crop { top: 100., ..Crop::default() });
    assert!(crop.is_empty());
    assert_eq!(moved, (100., 100., 960., 540.));

    // El borde arrastrado choca contra el opuesto y siempre queda algo visible.
    let start = Crop { right: 900., ..Crop::default() };
    let (_, crop) = drag_crop(LEFT, (5000., 0.), native, (0., 0., 1020., 1080.), start);
    assert_eq!(crop.left, 1920. - 900. - MIN_VISIBLE);
    assert_eq!(crop.right, 900.);
}

mod countdown {
    use super::{dialogs, frame, open};
    use crate::config::{CountdownState, SourceKind};
    use crate::engine::compositor::countdown_size;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext};

    #[gpui_kit::test]
    fn add_control_and_restyle_a_countdown(cx: &mut TestAppContext) {
        let (handle, main) = open(cx);
        // Añadirla abre el editor; se pinta un frame completo con el diálogo.
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| dialogs::add_source(m, dialogs::NewSource::Countdown, window, cx));
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| {
            frame(window, cx);
            assert!(window.has_active_dialog(cx));
            window.close_dialog(cx);
        })
        .unwrap();

        let id = main.update(cx, |m, cx| {
            let source = m.config.active_scene().sources.last().unwrap().clone();
            let SourceKind::Countdown(c) = &source.kind else { panic!("no es una cuenta atrás") };
            assert_eq!(c.state, CountdownState::Stopped);
            // La caja mide lo mismo que el texto rasterizado y queda centrada.
            let (w, h) = countdown_size(c).unwrap();
            assert_eq!((source.w, source.h), (w, h));
            assert_eq!(source.x, ((1920. - w) / 2.).round());
            assert_eq!(source.y, ((1080. - h) / 2.).round());

            m.countdown_toggle(source.id, cx);
            let running = |m: &crate::ui::main_view::MainView| match &m.source(source.id).unwrap().kind {
                SourceKind::Countdown(c) => c.state,
                _ => unreachable!(),
            };
            assert!(matches!(running(m), CountdownState::Running { .. }));
            m.countdown_toggle(source.id, cx);
            assert!(matches!(running(m), CountdownState::Paused { .. }));
            m.countdown_reset(source.id, cx);
            assert_eq!(running(m), CountdownState::Stopped);
            m.countdown_toggle(source.id, cx);
            source.id
        });

        // Editor abierto con la cuenta atrás en marcha (rama «En marcha» del render).
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| dialogs::edit_source(m, id, window, cx));
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| {
            frame(window, cx);
            window.close_dialog(cx);
        })
        .unwrap();

        main.update(cx, |m, cx| {
            m.edit_countdown(id, crate::config::Countdown::reset, cx);
            let before = m.source(id).unwrap().rect();
            // Sólo el color: la caja no cambia.
            assert!(!m.edit_countdown(id, |c| c.style.rgb = 0xFF0000, cx));
            assert_eq!(m.source(id).unwrap().rect(), before);
            // Letra al doble: la caja crece alrededor de su centro.
            assert!(m.edit_countdown(id, |c| c.style.size *= 2., cx));
            let after = m.source(id).unwrap().rect();
            assert!(after.2 > before.2 * 1.6 && after.3 > before.3 * 1.6, "{before:?} → {after:?}");
            let center = |r: (f32, f32, f32, f32)| (r.0 + r.2 / 2., r.1 + r.3 / 2.);
            let (a, b) = (center(before), center(after));
            assert!((a.0 - b.0).abs() <= 1. && (a.1 - b.1).abs() <= 1.);
            // Una caja escalada a mano conserva su escala al cambiar el texto.
            let source = m.source_mut(id).unwrap();
            (source.w, source.h) = (after.2 / 2., after.3 / 2.);
            assert!(m.edit_countdown(id, |c| c.style.prefix = "Empezamos en".into(), cx));
            let SourceKind::Countdown(c) = &m.source(id).unwrap().kind else { unreachable!() };
            let (w, _) = countdown_size(c).unwrap();
            let scaled = m.source(id).unwrap().w;
            assert!((scaled - w / 2.).abs() <= 1., "{scaled} ≈ {}", w / 2.);
        });
        main.update(cx, |m, _| m.engine.shutdown());
    }

    #[gpui_kit::test]
    fn countdown_starts_and_resets_when_shown(cx: &mut TestAppContext) {
        let (_, main) = open(cx);
        main.update(cx, |m, cx| {
            let countdown = crate::config::Countdown { duration_secs: 60, ..Default::default() };
            let id = m.add_source("Cuenta".into(), SourceKind::Countdown(countdown), cx);
            let state = |m: &crate::ui::main_view::MainView| match &m.source(id).unwrap().kind {
                SourceKind::Countdown(c) => c.state,
                _ => unreachable!(),
            };
            let set_visible = |m: &mut crate::ui::main_view::MainView, cx: &mut _, on| {
                m.source_mut(id).unwrap().visible = on;
                m.scene_changed(cx);
            };
            let paused = CountdownState::Paused { remaining_ms: 5_000 };
            let pause = |m: &mut crate::ui::main_view::MainView, cx: &mut _| {
                m.edit_countdown(id, |c| c.state = paused, cx);
            };
            assert_eq!(state(m), CountdownState::Stopped, "crearla no es mostrarla");

            // Ocultar y mostrar: vuelve a empezar desde la duración completa.
            pause(m, cx);
            set_visible(m, cx, false);
            assert_eq!(state(m), paused, "ocultarla no la toca");
            set_visible(m, cx, true);
            let CountdownState::Running { ends_at_ms } = state(m) else { panic!("debería estar en marcha") };
            assert!(ends_at_ms >= crate::config::now_ms() + 55_000);

            // Cambiar a otra escena y volver también cuenta como mostrarla.
            pause(m, cx);
            let home = m.config.active_scene;
            m.add_scene(cx);
            assert_eq!(m.source(id), None);
            m.config.active_scene = home;
            m.scene_changed(cx);
            assert!(matches!(state(m), CountdownState::Running { .. }));

            // Sólo reiniciar: queda parada con la duración completa.
            m.edit_countdown(id, |c| c.auto_start = false, cx);
            pause(m, cx);
            set_visible(m, cx, false);
            set_visible(m, cx, true);
            assert_eq!(state(m), CountdownState::Stopped);

            // Ninguna de las dos: se queda como estaba.
            m.edit_countdown(id, |c| c.auto_reset = false, cx);
            pause(m, cx);
            set_visible(m, cx, false);
            set_visible(m, cx, true);
            assert_eq!(state(m), paused);
        });
        main.update(cx, |m, _| m.engine.shutdown());
    }
}

/// Las columnas cacheadas se maquetan como raíz: deben ocupar su columna (ni
/// más ni menos) y la barra de estado todo el ancho de la ventana.
#[gpui_kit::test]
#[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
fn cached_dock_panels_fill_their_columns(cx: &mut TestAppContext) {
    let (handle, shell) = open_shell(cx, test_config());
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    let columns = shell.read_with(cx, |shell, cx| shell.dock_columns(cx));
    let sizes: Vec<f32> = columns.read_with(cx, |c, _| c.sizes().iter().map(|w| f32::from(*w)).collect());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let mut cx = gpui_kit::VisualTestContext::from_window(handle, cx);
    let width = |cx: &mut gpui_kit::VisualTestContext, selector: &'static str| {
        f32::from(cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}")).size.width)
    };
    // Cada panel ocupa su columna menos 4 + 4 px de separación.
    for (ix, title) in ["Escenas", "Fuentes", "Mezclador de audio", "Destinos", "Controles"].into_iter().enumerate() {
        let selector: &'static str = Box::leak(format!("panel-{title}").into_boxed_str());
        assert_eq!(width(&mut cx, selector), sizes[ix] - 8., "{title}: {sizes:?}");
    }
    // Controles: además, 12 + 12 de margen.
    assert_eq!(width(&mut cx, "toggle-stream"), sizes[4] - 32., "{sizes:?}");
    assert!(width(&mut cx, "mixer-mic-device") <= sizes[2] - 32., "{sizes:?}");
    let window_width = cx.update(|window, _| f32::from(window.viewport_size().width));
    assert_eq!(width(&mut cx, "status-bar"), window_width);
    main.update(&mut cx, |m, _| m.engine.shutdown());
}

/// El indicador de GPU abre su panel; los avisos se pintan y sus botones
/// arreglan lo que dicen.
#[gpui_kit::test]
#[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
fn gpu_panel_explains_and_fixes(cx: &mut TestAppContext) {
    use crate::config::{Canvas, EncoderKind};
    use crate::engine::gpu::{EncoderStatus, Fix, Renderer};
    let (handle, main) = open(cx);
    main.update(cx, |m, _| {
        m.config.output.encoder = EncoderKind::H264Software;
        m.stats.gpu.renderer = Renderer::Failed;
        m.stats.gpu.utilization = Some(97.);
        m.stats.gpu.utilization_avg = Some(97.);
        m.stats.gpu.low_power_mode = true;
        m.stats.encoders =
            vec![EncoderStatus { canvas: Canvas::Main, kind: EncoderKind::H264Software, hardware: Some(false), backend: None, detail: None }];
    });
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(handle, cx);
    let bounds = vcx.debug_bounds("gpu-status").expect("indicador de GPU en la barra de estado");
    vcx.simulate_click(bounds.center(), gpui_kit::Modifiers::none());
    cx.update_window(handle, |_, window, cx| {
        frame(window, cx);
        assert!(window.has_active_dialog(cx), "el clic abre el panel");
        gpu::apply(Fix::UseHardwareEncoder, &main, window, cx);
        frame(window, cx);
        gpu::apply(Fix::OpenVideoSettings, &main, window, cx);
        frame(window, cx);
        assert!(window.has_active_dialog(cx), "cierra el panel y abre Ajustes → Vídeo");
        window.close_all_dialogs(cx);
    })
    .unwrap();
    main.update(cx, |m, _| {
        assert_eq!(m.config.output.encoder, EncoderKind::H264Hardware);
        m.engine.shutdown();
    });
}

/// Los fps de la barra de estado son un botón con menú: cambian los del
/// lienzo, salvo mientras se graba, y el modo ahorro del preview.
#[gpui_kit::test]
#[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
fn status_bar_fps_menu_changes_the_frame_rate(cx: &mut TestAppContext) {
    let mut config = test_config();
    config.output.record_dir = Config::path().parent().unwrap().to_string_lossy().into_owned();
    let (handle, shell) = open_shell(cx, config);
    let main = shell.read_with(cx, |s, _| s.main().clone());
    let mut vcx = gpui_kit::VisualTestContext::from_window(handle, cx);
    let bounds = vcx.debug_bounds("fps-status").expect("fps en la barra de estado");
    vcx.simulate_click(bounds.center(), gpui_kit::Modifiers::none());
    vcx.update(|window, cx| frame(window, cx));
    let path = main.update(&mut vcx, |m, cx| {
        assert_eq!(m.config.video.fps, 30);
        m.set_fps(60, cx);
        assert_eq!(m.config.video.fps, 60);
        let eco = m.config.video.eco_preview;
        m.toggle_eco_preview(cx);
        assert_eq!(m.config.video.eco_preview, !eco);
        #[cfg(target_os = "macos")]
        {
            assert!(m.config.hide_notifications, "activado por defecto");
            m.set_hide_notifications(false, cx);
            assert!(!m.config.hide_notifications);
            m.set_hide_notifications(true, cx);
        }
        let path = m.engine.start_record(&m.config).unwrap();
        m.set_fps(24, cx);
        assert_eq!(m.config.video.fps, 60, "no cambia mientras se graba");
        path
    });
    vcx.update(|window, cx| frame(window, cx));
    main.update(&mut vcx, |m, _| {
        m.engine.stop_record();
        m.engine.shutdown();
    });
    std::fs::remove_file(path).ok();
}

/// Las cifras de la barra de estado tienen ancho reservado: al cambiar CPU,
/// memoria, GPU o fps, nada de lo que hay a su izquierda se mueve.
#[gpui_kit::test]
#[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
fn status_bar_numbers_keep_their_width(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    let mut vcx = gpui_kit::VisualTestContext::from_window(handle, cx);
    let mut layout = |cpu: f32, mem: f32, gpu: f32, fps: f32| {
        main.update(&mut vcx, |m, cx| {
            m.stats.cpu_percent = cpu;
            m.stats.mem_mb = mem;
            m.stats.gpu.utilization = Some(gpu);
            m.stats.render_fps = fps;
            cx.notify();
        });
        vcx.update(|window, cx| frame(window, cx));
        ["fps-status", "gpu-status"].map(|selector| vcx.debug_bounds(selector).expect(selector))
    };
    let narrow = layout(1.1, 9., 1., 1.);
    let wide = layout(188.8, 8888., 100., 60.);
    assert_eq!(narrow, wide);
    main.update(&mut vcx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
#[cfg_attr(not(debug_assertions), ignore = "usa el selector del botón")]
fn resync_button_realigns_a_running_broadcast_twice(cx: &mut TestAppContext) {
    use crate::config::Destination;
    use std::time::{Duration, Instant};

    let (port, received) = crate::engine::core::fake_server();
    let mut config = test_config();
    config.output.record_dir = Config::path().parent().unwrap().to_string_lossy().into_owned();
    let mut dest = Destination::new(Platform::Custom);
    dest.enabled = true;
    dest.key = "local".into();
    dest.server = format!("rtmp://127.0.0.1:{port}/live");
    config.destinations = vec![dest];
    let (handle, shell) = open_shell(cx, config);
    let main = shell.read_with(cx, |s, _| s.main().clone());
    let mut cx = gpui_kit::VisualTestContext::from_window(handle, cx);
    cx.update(|window, cx| frame(window, cx));
    assert!(cx.debug_bounds("resync-stream").is_none());
    let recording = main.update(&mut cx, |m, _| {
        let path = m.engine.start_record(&m.config).unwrap();
        m.engine.start_stream(&m.config).unwrap();
        path
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let next = || received.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
    let mut before = loop {
        let msg = next();
        if msg.type_id == 9 && msg.timestamp >= 100 { break msg.timestamp; }
    };
    main.update(&mut cx, |m, cx| { m.stats = m.engine.stats(); cx.notify(); });
    cx.update(|window, cx| frame(window, cx));
    for _ in 0..2 {
        let button = cx.debug_bounds("resync-stream").expect("control visible en directo");
        cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
        let mut header = false;
        let mut key = None;
        loop {
            let msg = next();
            assert_ne!(msg.type_id, 0, "el clic conserva la conexión");
            if msg.type_id == 9 {
                if msg.payload[1] == 0 {
                    header = true;
                } else if header && key.is_none() {
                    assert_eq!(msg.payload[0] >> 4, 1, "la imagen se retoma en un keyframe");
                    assert!(msg.timestamp > before, "el reloj del directo sigue avanzando");
                    key = Some(msg.timestamp);
                }
            } else if msg.type_id == 8 && msg.payload[1] == 1 && let Some(ts) = key {
                assert!(msg.timestamp >= ts && msg.timestamp - ts < 150);
                before = msg.timestamp;
                break;
            }
        }
    }
    main.update(&mut cx, |m, cx| {
        assert!(m.engine.is_streaming());
        assert_eq!(m.engine.stop_record(), Some(recording));
        m.engine.stop_stream();
        assert!(!m.engine.resync_stream());
        m.stats = m.engine.stats();
        m.engine.shutdown();
        cx.notify();
    });
    cx.update(|window, cx| frame(window, cx));
    assert!(cx.debug_bounds("resync-stream").is_none());
}

/// Ajustes → Emisión con Twitch Enhanced Broadcasting activado, en pleno
/// directo y con Twitch emitiendo normal porque no estaba disponible.
#[gpui_kit::test]
fn renders_twitch_enhanced_settings(cx: &mut TestAppContext) {
    use crate::engine::enhanced::EnhancedState;
    let (handle, main) = open(cx);
    for state in [
        EnhancedState::Preparing,
        EnhancedState::Active { summary: "1080p H.264 · 720p H.264".into(), warning: Some("Aviso".into()) },
        EnhancedState::Fallback("GPU no soportada".into()),
    ] {
        main.update(cx, |m, _| {
            m.config.vertical.enabled = true;
            let twitch = m.config.destinations.iter_mut().find(|d| d.platform == Platform::Twitch).unwrap();
            twitch.enhanced = true;
            twitch.bandwidth_test = true;
            twitch.enabled = true;
            twitch.key = "live_x".into();
            m.stats.streaming = true;
            m.stats.enhanced = Some(state);
        });
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| settings::open_tab(m, 0, window, cx));
            frame(window, cx);
            assert!(window.has_active_dialog(cx));
            window.close_dialog(cx);
            frame(window, cx);
        })
        .unwrap();
    }
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn youtube_client_is_set_from_settings(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| settings::open_tab(m, 0, window, cx));
        frame(window, cx);
    })
    .unwrap();
    let mut cx = gpui_kit::VisualTestContext::from_window(handle, cx);
    // Los destinos empiezan plegados: el cliente OAuth está dentro del de YouTube.
    assert!(cx.debug_bounds("youtube-client-id").is_none());
    let youtube = main.read_with(&cx, |m, _| m.config.destinations.iter().position(|d| d.platform == Platform::YouTube).unwrap());
    let row = cx.debug_bounds(format!("settings-dest-{youtube}").leak()).expect("fila de YouTube");
    cx.simulate_click(row.center(), gpui_kit::Modifiers::default());
    cx.update(|window, cx| frame(window, cx));
    let input = cx.debug_bounds("youtube-client-id").expect("campo del Client ID");
    cx.simulate_click(input.center(), gpui_kit::Modifiers::default());
    cx.simulate_input("abc.apps");
    main.read_with(&cx, |m, _| assert_eq!(m.config.youtube_client.id, "abc.apps"));
    // Con el Client ID ya se puede conectar (y el formulario se vuelve a pintar).
    cx.update(|window, cx| frame(window, cx));
    main.update(&mut cx, |m, _| m.engine.shutdown());
}

/// En Ajustes → Emisión cada destino es una fila: al pulsarla se despliega, su
/// interruptor no la despliega y, sin clave, en vez de activarse se despliega.
#[gpui_kit::test]
fn settings_destination_rows_expand(cx: &mut TestAppContext) {
    let mut config = test_config();
    let kick = config.destinations.iter().position(|d| d.platform == Platform::Kick).unwrap();
    let twitch = config.destinations.iter().position(|d| d.platform == Platform::Twitch).unwrap();
    config.destinations[kick].key = "live_x".into();
    let (handle, shell) = open_shell(cx, config);
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| settings::open_tab(m, 0, window, cx));
        frame(window, cx);
    })
    .unwrap();
    let mut cx = gpui_kit::VisualTestContext::from_window(handle, cx);
    // Ajustes va cacheado: un frame sin cambios no vuelve a anotar sus límites.
    let redraw = |cx: &mut gpui_kit::VisualTestContext| {
        main.update(cx, |_, cx| cx.notify());
        cx.update(|window, cx| frame(window, cx));
    };
    let click = |cx: &mut gpui_kit::VisualTestContext, selector: String| {
        redraw(cx);
        let bounds = cx.debug_bounds(selector.clone().leak()).unwrap_or_else(|| panic!("{selector}"));
        cx.simulate_click(bounds.center(), gpui_kit::Modifiers::default());
    };
    // Alto del destino: sólo la fila plegado; la fila y sus campos, desplegado.
    let height = |cx: &mut gpui_kit::VisualTestContext, ix: usize| {
        redraw(cx);
        cx.debug_bounds(format!("settings-dest-block-{ix}").leak()).unwrap_or_else(|| panic!("destino {ix}")).size.height
    };
    let collapsed = height(&mut cx, kick);
    assert_eq!(height(&mut cx, twitch), collapsed, "empiezan plegados");

    // El interruptor de un destino con clave lo activa sin desplegar nada.
    click(&mut cx, format!("settings-dest-on-{kick}"));
    main.read_with(&cx, |m, _| assert!(m.config.destinations[kick].enabled));
    assert_eq!(height(&mut cx, kick), collapsed, "Kick sigue plegado");

    // Sin clave, el interruptor no lo activa: despliega el destino para ponérsela.
    click(&mut cx, format!("settings-dest-on-{twitch}"));
    main.read_with(&cx, |m, _| assert!(!m.config.destinations[twitch].enabled));
    assert!(height(&mut cx, twitch) > collapsed * 3., "Twitch desplegado");

    // Pulsar la fila la pliega; pulsar otra despliega sólo esa.
    click(&mut cx, format!("settings-dest-{twitch}"));
    assert_eq!(height(&mut cx, twitch), collapsed, "Twitch plegado");
    click(&mut cx, format!("settings-dest-{kick}"));
    assert!(height(&mut cx, kick) > collapsed, "Kick desplegado");
    click(&mut cx, format!("settings-dest-{twitch}"));
    assert!(height(&mut cx, twitch) > collapsed, "Twitch desplegado otra vez");
    assert_eq!(height(&mut cx, kick), collapsed, "y Kick plegado");
    main.update(&mut cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn chat_source_styles(cx: &mut TestAppContext) {
    use crate::config::{ChatBackground, ChatFeed};
    let (handle, main) = open(cx);
    let id = cx
        .update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| dialogs::add_source(m, dialogs::NewSource::ChatFeed, window, cx));
            frame(window, cx);
            main.read(cx).selected.expect("queda seleccionada")
        })
        .unwrap();
    let feed = |cx: &gpui_kit::VisualTestContext| {
        main.read_with(cx, |m, _| match &m.source(id).unwrap().kind {
            SourceKind::ChatFeed(feed) => feed.clone(),
            kind => panic!("{kind:?}"),
        })
    };
    let mut cx = gpui_kit::VisualTestContext::from_window(handle, cx);
    assert_eq!(feed(&cx), ChatFeed::default());
    let row = cx.debug_bounds("chat-presets").expect("estilos");
    for (name, preset) in ChatFeed::PRESETS.into_iter().rev() {
        let selector: &'static str = Box::leak(format!("chat-preset-{name}").into_boxed_str());
        let button = cx.debug_bounds(selector).expect(selector);
        assert!(button.right() <= row.right(), "{name} cabe en el diálogo");
        cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        cx.update(|window, cx| frame(window, cx));
        // Los campos toman los valores del estilo: ninguno lo deshace al aplicarse.
        assert_eq!(feed(&cx), ChatFeed::default().with_preset(preset), "{name}");
    }
    assert_eq!(feed(&cx).background, ChatBackground::Bubbles);
    main.update(&mut cx, |m, _| m.engine.shutdown());
}

/// El botón «Actualizar» sólo sale con una versión nueva, y se pinta en cada fase.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn update_button_follows_the_updater(cx: &mut TestAppContext) {
    use super::update::Phase;
    let (handle, main) = open(cx);
    let updater = main.read_with(cx, |m, _| m.updater.clone());
    let shown = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        gpui_kit::VisualTestContext::from_window(handle, cx).debug_bounds("update-button").is_some()
    };
    assert!(!shown(cx), "sin versión nueva no hay botón");
    updater.update(cx, |u, cx| {
        u.release = Some(crate::update::Release::sample("99.0.0", "## New\n\n- something\n"));
        u.phase = Phase::Available;
        cx.notify();
    });
    assert!(shown(cx), "con versión nueva");
    for phase in [
        Phase::Downloading(0.42),
        Phase::Ready(std::path::PathBuf::from("/tmp/Midulive.app")),
        Phase::Installing,
        Phase::Failed("sin red".into()),
    ] {
        updater.update(cx, |u, cx| {
            u.phase = phase.clone();
            cx.notify();
        });
        assert!(shown(cx), "{phase:?}");
    }
    updater.update(cx, |u, cx| {
        u.phase = Phase::Idle;
        cx.notify();
    });
    assert!(!shown(cx), "Idle oculta el botón");
    main.update(cx, |m, _| m.engine.shutdown());
}

/// El diálogo de novedades pinta cada versión con sus apartados.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn whats_new_lists_every_version(cx: &mut TestAppContext) {
    use crate::update::{Changes, Version};
    let (handle, main) = open(cx);
    let change = |version: &str, date: Option<&str>, sections: Vec<(&str, Vec<&str>)>| Changes {
        version: Version::parse(version).unwrap(),
        page: format!("https://github.com/midudev/midulive/releases/tag/v{version}"),
        date: date.map(str::to_string),
        sections: sections
            .into_iter()
            .map(|(title, items)| (title.to_string(), items.into_iter().map(str::to_string).collect()))
            .collect(),
    };
    let changes: std::rc::Rc<[Changes]> = vec![
        change("0.5.0", Some("2026-12-20"), vec![("New", vec!["show what's new after updating"]), ("Fixes", vec!["fix the chat"])]),
        change("0.4.0", None, vec![("Performance", vec!["lighter preview"])]),
        change("0.3.1", Some("not a date"), vec![]),
    ]
    .into();
    cx.update_window(handle, |_, window, cx| {
        super::update::open_whats_new(changes, Version::parse("0.3.0").unwrap(), window, cx);
        frame(window, cx);
        assert!(window.has_active_dialog(cx), "se abre el diálogo");
    })
    .unwrap();
    assert!(gpui_kit::VisualTestContext::from_window(handle, cx).debug_bounds("whats-new").is_some());
    main.update(cx, |m, _| m.engine.shutdown());
}

/// Un perfil abierto antes con una versión posterior anota esta sin enseñar nada.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn records_the_version_that_opened_the_profile(cx: &mut TestAppContext) {
    let mut config = test_config();
    config.last_version = "99.0.0".into();
    let (handle, shell) = open_shell(cx, config);
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    main.read_with(cx, |m, _| assert_eq!(m.config.last_version, env!("CARGO_PKG_VERSION")));
    cx.update_window(handle, |_, window, cx| assert!(!window.has_active_dialog(cx))).unwrap();
    main.update(cx, |m, _| m.engine.shutdown());
}
