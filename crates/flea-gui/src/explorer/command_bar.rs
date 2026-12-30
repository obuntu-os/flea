//! Windows 11 File Explorer Command Bar surface (Row 3 in Explorer layout).
//!
//! All actions route directly through Flea's existing `Shell::run_builtin_action`,
//! `Shell::set_view`, and `Shell::change_settings` — zero duplicated file-op logic.

use super::LayoutPreset;
use crate::{
    list::{Metrics, Palette, Typeface, HAIRLINE},
    state::Shell,
    window::startup::View,
};
use flea::jsondoc::Json;
use gpui::{div, prelude::*, px, Context, MouseButton, Render, SharedString, WeakEntity, Window};

pub(crate) struct CommandBar {
    pub shell: WeakEntity<Shell>,
    pub view: View,
    pub preview_open: bool,
    pub has_selection: bool,
    pub layout: LayoutPreset,
}

impl CommandBar {
    pub(crate) fn new(shell: WeakEntity<Shell>) -> Self {
        Self {
            shell,
            view: View::List,
            preview_open: false,
            has_selection: false,
            layout: LayoutPreset::Explorer,
        }
    }
}

impl Shell {
    /// Applies a hot-reloaded `LayoutPreset` from OSmund `layout.json`.
    pub(crate) fn apply_osmund_layout(
        &mut self,
        preset: LayoutPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.launch.settings.render().layout != preset {
            let patch = Json::Obj(vec![(
                "layout".to_owned(),
                Json::Str(preset.as_str().to_owned()),
            )]);
            self.change_settings(patch, window, cx);
        }
    }

    /// Applies a `view` or `layout = "commander"` change from a settings patch.
    pub(crate) fn apply_view_or_layout(
        &mut self,
        patch: &Json,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = patch.get("view").and_then(Json::as_str) {
            let kind = match view {
                "grid" => View::Grid,
                "columns" => View::Columns,
                "dual" => View::Dual,
                _ => View::List,
            };
            self.set_view(kind, window, cx);
        } else if matches!(
            patch
                .get("layout")
                .and_then(Json::as_str)
                .and_then(LayoutPreset::from_word),
            Some(LayoutPreset::Commander)
        ) {
            self.set_view(View::Dual, window, cx);
        }
    }

    /// Mounts or updates the Explorer Command Bar only while Explorer layout is active.
    pub(crate) fn sync_explorer_bar(&mut self, cx: &mut Context<Self>) {
        let layout = self.launch.settings.render().layout;
        if !layout.is_explorer() {
            if self.slots.command_bar.take().is_some() || self.explorer_bar.take().is_some() {
                self.refresh_shared_slots();
            }
            return;
        }
        let preview_open = self
            .launch
            .settings
            .render()
            .preview(self.view)
            .unwrap_or(false);
        let has_selection = self.panes[self.focus_side]
            .as_ref()
            .is_some_and(|host| !host.selected.is_empty() || host.pane.held.total > 0);
        let view = self.view;
        let bar = match &self.explorer_bar {
            Some(bar) => bar.clone(),
            None => {
                let weak = cx.entity().downgrade();
                let bar = cx.new(|_| CommandBar::new(weak));
                self.slots.command_bar = Some(bar.clone().into());
                self.explorer_bar = Some(bar.clone());
                self.refresh_shared_slots();
                bar
            }
        };
        let changed = bar.update(cx, |bar, cx| {
            let dirty = bar.view != view
                || bar.preview_open != preview_open
                || bar.has_selection != has_selection
                || bar.layout != layout;
            if dirty {
                bar.view = view;
                bar.preview_open = preview_open;
                bar.has_selection = has_selection;
                bar.layout = layout;
                cx.notify();
            }
            dirty
        });
        if changed {
            self.refresh_shared_slots();
        }
    }
}

impl Render for CommandBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::window::glass::producers::chrome_theme(window, cx);
        let ink = Palette::inherited(&window.text_style(), theme);
        let face = Typeface::for_window(window, cx);
        let height = Metrics::for_typeface(&face).chrome;
        let hair = theme.rule(ink.foreground, HAIRLINE);
        let hover_bg = theme.rule(ink.foreground, 0.08);
        let active_bg = theme.rule(ink.accent_frame, 0.18);
        let muted = ink.muted;
        let fg = ink.foreground;
        let accent = ink.accent_frame;

        let sep = || {
            div()
                .w(px(1.))
                .h(px((height * 0.52).round()))
                .mx(px(4.))
                .bg(hair)
                .flex_none()
        };

        let btn = |id: &'static str,
                   label: SharedString,
                   enabled: bool,
                   active: bool,
                   on_click: Box<dyn Fn(&mut Window, &mut gpui::App)>| {
            let text_col = if !enabled {
                muted
            } else if active {
                accent
            } else {
                fg
            };
            div()
                .id(id)
                .h(px((height - 6.).max(20.)))
                .px(px(8.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .whitespace_nowrap()
                .text_color(text_col)
                .when(active, |d| d.bg(active_bg))
                .when(enabled, |d| {
                    d.cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            window.prevent_default();
                            on_click(window, cx);
                        })
                })
                .child(label)
        };

        let shell_action = |action: &'static str| -> Box<dyn Fn(&mut Window, &mut gpui::App)> {
            let shell = self.shell.clone();
            Box::new(move |window, cx| {
                let _ = shell.update(cx, |shell, cx| {
                    let _ = shell.run_builtin_action(action, window, cx);
                });
            })
        };

        let next_view = match self.view {
            View::List => View::Grid,
            View::Grid => View::Columns,
            View::Columns | View::Dual => View::List,
        };
        let view_label: SharedString = match self.view {
            View::List => "View: Details".into(),
            View::Grid => "View: Icons".into(),
            View::Columns => "View: Columns".into(),
            View::Dual => "View: Dual".into(),
        };
        let shell_view = self.shell.clone();
        let on_view: Box<dyn Fn(&mut Window, &mut gpui::App)> = Box::new(move |window, cx| {
            let _ = shell_view.update(cx, |shell, cx| shell.set_view(next_view, window, cx));
        });

        let layout_label: SharedString = format!("Layout: {}", self.layout.label()).into();
        let next_layout = self.layout.next();
        let shell_layout = self.shell.clone();
        let on_layout: Box<dyn Fn(&mut Window, &mut gpui::App)> = Box::new(move |window, cx| {
            let _ = shell_layout.update(cx, |shell, cx| {
                let patch = Json::Obj(vec![(
                    "layout".to_owned(),
                    Json::Str(next_layout.as_str().to_owned()),
                )]);
                shell.change_settings(patch, window, cx);
            });
        });

        let has_sel = self.has_selection;
        let preview_on = self.preview_open;

        div()
            .id("explorer-command-bar")
            .relative()
            .size_full()
            .flex()
            .items_center()
            .justify_between()
            .px(px(8.))
            .bg(theme.surface)
            .font_family(face.font.family)
            .text_size(face.caption)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .overflow_hidden()
                    .child(btn(
                        "exp-new",
                        "+ New".into(),
                        true,
                        false,
                        shell_action("newFolder"),
                    ))
                    .child(sep())
                    .child(btn(
                        "exp-cut",
                        "Cut".into(),
                        has_sel,
                        false,
                        shell_action("cut"),
                    ))
                    .child(btn(
                        "exp-copy",
                        "Copy".into(),
                        has_sel,
                        false,
                        shell_action("copy"),
                    ))
                    .child(btn(
                        "exp-paste",
                        "Paste".into(),
                        true,
                        false,
                        shell_action("paste"),
                    ))
                    .child(btn(
                        "exp-rename",
                        "Rename".into(),
                        has_sel,
                        false,
                        shell_action("rename"),
                    ))
                    .child(btn(
                        "exp-delete",
                        "Delete".into(),
                        has_sel,
                        false,
                        shell_action("trash"),
                    ))
                    .child(sep())
                    .child(btn(
                        "exp-sort",
                        "Sort".into(),
                        true,
                        false,
                        shell_action("sortNext"),
                    ))
                    .child(btn("exp-view", view_label, true, false, on_view))
                    .child(btn(
                        "exp-props",
                        "Properties".into(),
                        has_sel,
                        false,
                        shell_action("properties"),
                    ))
                    .child(btn(
                        "exp-more",
                        "•••".into(),
                        true,
                        false,
                        shell_action("settings"),
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .flex_none()
                    .child(btn("exp-layout", layout_label, true, false, on_layout))
                    .child(sep())
                    .child(btn(
                        "exp-details",
                        "Details".into(),
                        true,
                        preview_on,
                        shell_action("togglePreview"),
                    )),
            )
            .child(
                div()
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .w_full()
                    .h(px(1.))
                    .bg(hair),
            )
    }
}
