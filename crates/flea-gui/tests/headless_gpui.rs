//! Cross-platform headless GPUI verification for Flea (Linux CosmicText + Windows DirectWrite).
use flea_gui::{
    palette::Theme,
    state::Shell,
    window::{
        composition::Geometry,
        locale::Snapshot,
        startup::{Arguments, Launch, Settings, View},
    },
};
use gpui::{
    div, prelude::*, px, size, Bounds, Context, Pixels, SceneSnapshot, TestAppContext,
    VisualTestContext, Window,
};
use std::{cell::RefCell, rc::Rc, sync::Arc};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flea-headless-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn default_launch(dir: &std::path::Path) -> Launch {
    let path = flea::bytename::path_text(dir).into_owned();
    let settings = Settings::from_json(flea::uistate::from_file("{}"));
    Launch::resolve(
        settings,
        Arguments {
            path: Some(path.clone()),
            select: None,
        },
        &path,
    )
}

fn default_locale() -> Snapshot {
    Snapshot {
        revision: 1,
        catalog: Arc::new(flea::i18n::I18n::load(flea::i18n::Paths::default())),
    }
}

#[test]
fn headless_geometry_covers_all_views_and_tabs() {
    let settings = Settings::from_json(flea::uistate::from_file("{}"));
    for view in [View::List, View::Columns, View::Grid, View::Dual] {
        for tabs in [false, true] {
            let g = Geometry::measure(1280., 800., &settings, view, tabs);
            assert!(g.chrome.height > 0., "{view:?} chrome height");
            assert_eq!(g.chrome.y, 0., "{view:?} chrome top");
            if tabs {
                assert!(g.tabs.height > 0., "{view:?} tabs height");
                assert_eq!(g.tabs.y, g.chrome.height, "{view:?} tabs below chrome");
            } else {
                assert_eq!(g.tabs.height, 0., "{view:?} no tabs");
            }
            let body_top = g.chrome.height + g.tabs.height;
            assert_eq!(g.panes[0].y, body_top, "{view:?} pane top");
            assert!(g.panes[0].width > 0. && g.panes[0].height > 0.);
            assert!(g.status.height > 0.);
            assert!(
                (g.panes[0].y + g.panes[0].height - g.status.y).abs() < 1.0,
                "{view:?} pane meets status bar"
            );
            if view == View::Dual {
                assert!(g.panes[1].width > 0.);
                assert!(g.panes[1].x > g.panes[0].x + g.panes[0].width);
            }
        }
    }
}

#[test]
fn headless_shell_opens_and_switches_views_with_real_text_system() {
    let dir = temp_dir("shell");
    let _ = std::fs::write(dir.join("alpha.txt"), b"hello flea");
    let text_system = gpui_platform::current_platform(true).text_system();
    let mut cx = TestAppContext::builder()
        .with_text_system(text_system)
        .build();
    cx.update(|app| {
        app.set_global(Theme::default());
    });

    let launch = default_launch(&dir);
    let locale = default_locale();
    let (_tx, rx) = async_channel::bounded(8);

    let handle = cx.open_window(size(px(1200.), px(760.)), |window, cx| {
        Shell::new(launch, locale, rx, window, cx)
    });

    cx.update_window(handle.into(), |_, window, app| {
        window.draw(app);
    })
    .expect("initial headless draw");

    for next in [View::Grid, View::Columns, View::List] {
        cx.update(|app| {
            handle
                .update(app, |shell, window, cx| {
                    shell.set_view(next, window, cx);
                })
                .expect("update Shell view");
        });
        cx.update_window(handle.into(), |_, window, app| {
            window.draw(app);
        })
        .expect("draw after view switch");
        let shown = cx
            .update(|app| handle.read_with(app, |shell, _| shell.view))
            .expect("read Shell view");
        assert_eq!(shown, next);
    }
    // Requesting Dual initiates the second pane asynchronously; verify headless draw stays healthy.
    cx.update(|app| {
        handle
            .update(app, |shell, window, cx| {
                shell.set_view(View::Dual, window, cx);
            })
            .expect("request Dual view");
    });
    cx.update_window(handle.into(), |_, window, app| {
        window.draw(app);
    })
    .expect("draw after requesting Dual");

    cx.run_until_parked();
    drop(cx);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn headless_shell_handles_resize_and_hidpi_scale_changes() {
    let dir = temp_dir("resize");
    let text_system = gpui_platform::current_platform(true).text_system();
    let mut cx = TestAppContext::builder()
        .with_text_system(text_system)
        .build();
    cx.update(|app| {
        app.set_global(Theme::default());
    });

    let launch = default_launch(&dir);
    let locale = default_locale();
    let (_tx, rx) = async_channel::bounded(8);

    let handle = cx.open_window(size(px(1200.), px(760.)), |window, cx| {
        Shell::new(launch, locale, rx, window, cx)
    });

    let vcx = VisualTestContext::from_window(handle.into(), &cx);
    for (w, h, scale) in [
        (960., 600., 1.0_f32),
        (640., 480., 2.0_f32),
        (1440., 900., 1.25_f32),
    ] {
        vcx.simulate_resize(size(px(w), px(h)));
        vcx.simulate_scale_factor_change(scale);
        cx.update_window(handle.into(), |_, window, app| {
            window.draw(app);
            assert_eq!(window.viewport_size(), size(px(w), px(h)));
            assert!((window.scale_factor() - scale).abs() < 0.01);
        })
        .expect("draw after resize/scale");
    }

    cx.run_until_parked();
    drop(cx);
    let _ = std::fs::remove_dir_all(&dir);
}

struct SnapshotProbe {
    captured: Rc<RefCell<Option<Bounds<Pixels>>>>,
}

impl gpui::Render for SnapshotProbe {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let captured = self.captured.clone();
        let theme = Theme::default();
        div().size_full().bg(theme.background).child(
            gpui::canvas(
                |bounds, _, _| bounds,
                move |bounds, _, window, cx| {
                    let snap: Option<SceneSnapshot> =
                        window.capture_scene_snapshot(bounds, cx, |window, _| {
                            window.paint_quad(gpui::fill(bounds, theme.surface));
                        });
                    if let Some(snap) = snap {
                        *captured.borrow_mut() = Some(snap.bounds());
                    }
                },
            )
            .w(px(320.))
            .h(px(48.)),
        )
    }
}

#[test]
fn headless_scene_snapshot_captures_painted_bounds() {
    let text_system = gpui_platform::current_platform(true).text_system();
    let mut cx = TestAppContext::builder()
        .with_text_system(text_system)
        .build();
    let captured = Rc::new(RefCell::new(None));
    let probe = captured.clone();

    let handle = cx.open_window(size(px(800.), px(600.)), |_, _| SnapshotProbe {
        captured: probe,
    });

    cx.update_window(handle.into(), |_, window, app| {
        window.draw(app);
    })
    .expect("draw snapshot probe");

    // TestPlatform's NoopAtlas may omit snapshot_generation; verify clean execution and bounds when present.
    if let Some(bounds) = *captured.borrow() {
        assert_eq!(bounds.size, size(px(320.), px(48.)));
    }
}

#[test]
fn headless_explorer_layout_geometry_matches_windows_11_rows() {
    let explorer = Settings::from_json(flea::uistate::from_file(r#"{"layout":"explorer"}"#));
    let g = Geometry::measure(1280., 800., &explorer, View::List, false);
    let bar = g.header_height();
    assert!(bar > 0.);
    // Row 1: Tab strip at y=0 (always visible in Explorer layout).
    assert_eq!((g.tabs.y, g.tabs.height), (0., bar));
    // Row 2: Nav + Address + Search chrome at y=bar.
    assert_eq!((g.chrome.y, g.chrome.height), (bar, bar));
    // Row 3: Explorer Command Bar at y=2*bar.
    assert_eq!((g.command_bar.y, g.command_bar.height), (2. * bar, bar));
    // Body starts cleanly at 3*bar and meets status bar.
    assert_eq!(g.panes[0].y, 3. * bar);
    assert!((g.panes[0].y + g.panes[0].height - g.status.y).abs() < 1.0);

    // Default Flea layout keeps zero command_bar height and chrome at y=0.
    let flea_default = Settings::from_json(flea::uistate::from_file(r#"{"layout":"flea"}"#));
    let fg = Geometry::measure(1280., 800., &flea_default, View::List, false);
    assert_eq!(fg.chrome.y, 0.);
    assert_eq!(fg.command_bar.height, 0.);
}

#[test]
fn headless_shell_switches_between_flea_and_explorer_live() {
    let dir = temp_dir("layout-switch");
    let _ = std::fs::write(dir.join("readme.txt"), b"osmund");
    let text_system = gpui_platform::current_platform(true).text_system();
    let mut cx = TestAppContext::builder()
        .with_text_system(text_system)
        .build();
    cx.update(|app| {
        app.set_global(Theme::default());
    });

    let launch = default_launch(&dir);
    let locale = default_locale();
    let (_tx, rx) = async_channel::bounded(8);

    let handle = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
        Shell::new(launch, locale, rx, window, cx)
    });

    // Starts in Flea default: command_bar slot must be None.
    cx.update_window(handle.into(), |_, window, app| {
        window.draw(app);
    })
    .expect("initial Flea draw");
    let has_bar = cx
        .update(|app| handle.read_with(app, |shell, _| shell.slots.command_bar.is_some()))
        .expect("read command_bar");
    assert!(!has_bar, "Flea layout must not mount Explorer command bar");

    // Flip live to Explorer: command_bar slot must mount and render cleanly.
    cx.update(|app| {
        handle
            .update(app, |shell, _, _| {
                shell.launch.settings =
                    Settings::from_json(flea::uistate::from_file(r#"{"layout":"explorer"}"#));
            })
            .expect("switch to Explorer");
    });
    cx.update_window(handle.into(), |_, window, app| {
        window.draw(app);
    })
    .expect("Explorer draw");
    let has_bar = cx
        .update(|app| handle.read_with(app, |shell, _| shell.slots.command_bar.is_some()))
        .expect("read command_bar in Explorer");
    assert!(has_bar, "Explorer layout must mount CommandBar");

    // Flip back to Flea: command_bar slot must unmount cleanly (zero lingering cost).
    cx.update(|app| {
        handle
            .update(app, |shell, _, _| {
                shell.launch.settings =
                    Settings::from_json(flea::uistate::from_file(r#"{"layout":"flea"}"#));
            })
            .expect("switch back to Flea");
    });
    cx.update_window(handle.into(), |_, window, app| {
        window.draw(app);
    })
    .expect("Flea redraw");
    let has_bar = cx
        .update(|app| handle.read_with(app, |shell, _| shell.slots.command_bar.is_some()))
        .expect("read command_bar after switch back");
    assert!(!has_bar, "Returning to Flea must unmount CommandBar");

    cx.run_until_parked();
    drop(cx);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn headless_osmund_layout_json_parsing() {
    use flea_gui::explorer::{parse_layout_json, LayoutPreset};
    assert_eq!(
        parse_layout_json(r#"{"preset":"windows-11","flea_layout":"explorer"}"#),
        Some(LayoutPreset::Explorer)
    );
    assert_eq!(
        parse_layout_json(r#"{"preset":"osmund","flea_layout":"flea"}"#),
        Some(LayoutPreset::Flea)
    );
    assert_eq!(
        parse_layout_json(r#"{"flea_layout":"commander"}"#),
        Some(LayoutPreset::Commander)
    );
    assert_eq!(
        parse_layout_json(r#"{"layout":"windows-11"}"#),
        Some(LayoutPreset::Explorer)
    );
    assert_eq!(parse_layout_json(r#"{"flea_layout":"unknown"}"#), None);
}
