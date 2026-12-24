mod tree;

use std::{
    ops::Range,
    path::{Path, PathBuf},
};

use gpui::{
    Context, Div, PathBuilder, Stateful, UniformListScrollHandle, Window, canvas, div, point,
    prelude::*, px, rgb, uniform_list,
};

use super::{
    FileBrowser,
    ui::{
        ACCENT, ACTIVE_BG, BORDER_COLOR, CHROME_BG, HOVER_BG, MUTED_TEXT, TextTooltip,
        ellipsized_text,
    },
};

use tree::ExplorerRow;
pub(super) use tree::{FileTree, PrFileFilter, read_entries};

#[derive(Clone, Copy)]
enum ExplorerIcon {
    ChevronRight,
    ChevronDown,
    Folder,
    OpenFolder,
    File,
}

pub(super) const SIDEBAR_DEFAULT_WIDTH: f32 = 250.;
const SIDEBAR_MIN_WIDTH: f32 = 150.;
const SIDEBAR_DIVIDER_WIDTH: f32 = 6.;
const PREVIEW_MIN_WIDTH_WHILE_RESIZING: f32 = 280.;

pub(super) struct SidebarResize;

impl gpui::Render for SidebarResize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size(px(0.))
    }
}

impl FileBrowser {
    pub(super) fn apply_pr_filter(&mut self, filter: Option<PrFileFilter>) {
        self.file_tree.set_pr_filter(&self.root, filter);
        self.entries_scroll = UniformListScrollHandle::new();
        if let Some(path) = self.preview.as_ref().map(|preview| preview.path.clone()) {
            self.reveal_file_in_tree(&path);
        }
    }

    fn toggle_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.file_tree.toggle_folder(path);
        cx.notify();
    }

    pub(super) fn reveal_file_in_tree(&mut self, path: &Path) {
        if let Some(index) = self.file_tree.reveal(&self.root, path) {
            self.entries_scroll
                .scroll_to_item(index, gpui::ScrollStrategy::Nearest);
        }
    }

    fn open_entry(&mut self, path: PathBuf, is_dir: bool, cx: &mut Context<Self>) {
        if is_dir {
            self.toggle_folder(path, cx);
        } else {
            self.open_file(path, cx);
        }
    }

    fn render_entry(&self, index: usize, row: &ExplorerRow, cx: &Context<Self>) -> Stateful<Div> {
        let depth = match row {
            ExplorerRow::Entry { depth, .. } | ExplorerRow::Notice { depth, .. } => *depth,
        };
        let row_container = div()
            .id(index)
            .w_full()
            .h(px(26.))
            .pl(px(8. + depth as f32 * 14.))
            .pr_2()
            .flex()
            .items_center()
            .gap_1()
            .rounded_md();
        let entry = match row {
            ExplorerRow::Entry { entry, .. } => entry,
            ExplorerRow::Notice { message, .. } => {
                return row_container
                    .text_xs()
                    .text_color(rgb(MUTED_TEXT))
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(ellipsized_text("folder-notice", message.clone()));
            }
        };
        let selected = self.preview.as_ref().is_some_and(|p| p.path == entry.path);
        let path = entry.path.clone();
        let is_dir = entry.is_dir;
        let name = entry.name.to_string_lossy().into_owned();
        let expanded = self.file_tree.is_expanded(&entry.path);
        let icon = match (is_dir, expanded) {
            (true, true) => ExplorerIcon::OpenFolder,
            (true, false) => ExplorerIcon::Folder,
            (false, _) => ExplorerIcon::File,
        };
        row_container
            .role(gpui::Role::Button)
            .aria_label(name.clone())
            .when(is_dir, |row| row.aria_expanded(expanded))
            .cursor_pointer()
            .when(selected, |row| row.bg(rgb(ACTIVE_BG)))
            .hover(|row| row.bg(rgb(if selected { ACTIVE_BG } else { HOVER_BG })))
            .on_click(cx.listener(move |this, _, _, cx| this.open_entry(path.clone(), is_dir, cx)))
            .child(
                div()
                    .size(px(16.))
                    .flex_shrink_0()
                    .children(is_dir.then(|| {
                        Self::render_explorer_icon(if expanded {
                            ExplorerIcon::ChevronDown
                        } else {
                            ExplorerIcon::ChevronRight
                        })
                    })),
            )
            .child(Self::render_explorer_icon(icon))
            .child(
                div()
                    .min_w_0()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(ellipsized_text("entry-name", name)),
            )
    }

    fn render_explorer_icon(icon: ExplorerIcon) -> impl IntoElement {
        canvas(
            |_, _, _| {},
            move |bounds, (), window, _| {
                let mut path = PathBuilder::stroke(px(1.25));
                let mut stroke = |points: &[(f32, f32)]| {
                    let (&(x, y), rest) = points.split_first().expect("Icon stroke is nonempty");
                    path.move_to(bounds.origin + point(px(x), px(y)));
                    for &(x, y) in rest {
                        path.line_to(bounds.origin + point(px(x), px(y)));
                    }
                };
                match icon {
                    ExplorerIcon::ChevronRight => stroke(&[(6., 4.), (10., 8.), (6., 12.)]),
                    ExplorerIcon::ChevronDown => stroke(&[(4., 6.), (8., 10.), (12., 6.)]),
                    ExplorerIcon::Folder => stroke(&[
                        (2., 13.),
                        (2., 4.),
                        (6., 4.),
                        (8., 6.),
                        (14., 6.),
                        (14., 13.),
                        (2., 13.),
                    ]),
                    ExplorerIcon::OpenFolder => {
                        stroke(&[
                            (2., 13.),
                            (2., 4.),
                            (6., 4.),
                            (8., 6.),
                            (13., 6.),
                            (13., 8.),
                        ]);
                        stroke(&[(2., 13.), (4., 8.), (15., 8.), (13., 13.), (2., 13.)]);
                    }
                    ExplorerIcon::File => {
                        stroke(&[
                            (4., 2.),
                            (9., 2.),
                            (13., 6.),
                            (13., 14.),
                            (4., 14.),
                            (4., 2.),
                        ]);
                        stroke(&[(9., 2.), (9., 6.), (13., 6.)]);
                    }
                }
                if let Ok(path) = path.build() {
                    let color = match icon {
                        ExplorerIcon::Folder | ExplorerIcon::OpenFolder => ACCENT,
                        _ => MUTED_TEXT,
                    };
                    window.paint_path(path, rgb(color));
                }
            },
        )
        .size(px(16.))
        .flex_shrink_0()
    }

    pub(super) fn render_explorer(
        &self,
        width: gpui::Pixels,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .w(width)
            .flex_shrink_0()
            .min_h_0()
            .px_2()
            .pt_2()
            .bg(rgb(CHROME_BG))
            .child(
                div()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(BORDER_COLOR))
                    .text_xs()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Explorer"),
                    )
                    .child(
                        div()
                            .text_color(rgb(MUTED_TEXT))
                            .whitespace_nowrap()
                            .text_ellipsis_start()
                            .overflow_hidden()
                            .child(ellipsized_text(
                                "workspace-path",
                                self.root.display().to_string(),
                            )),
                    ),
            )
            .child(
                uniform_list(
                    "explorer-entries",
                    self.file_tree.rows().len(),
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range
                            .filter_map(|index| {
                                this.file_tree
                                    .rows()
                                    .get(index)
                                    .map(|row| this.render_entry(index, row, cx))
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .flex_1()
                .min_h_0()
                .track_scroll(&self.entries_scroll),
            )
    }

    pub(super) fn resize_sidebar(
        &mut self,
        event: &gpui::DragMoveEvent<SidebarResize>,
        cx: &mut Context<Self>,
    ) {
        let width =
            (event.event.position.x - event.bounds.origin.x - px(SIDEBAR_DIVIDER_WIDTH / 2.))
                .max(px(SIDEBAR_MIN_WIDTH))
                .min(Self::sidebar_width_limit(event.bounds.size.width));
        if self.sidebar_visible && self.sidebar_width != width {
            self.sidebar_width = width;
            cx.notify();
        }
    }

    pub(super) fn sidebar_width_limit(window_width: gpui::Pixels) -> gpui::Pixels {
        (window_width - px(PREVIEW_MIN_WIDTH_WHILE_RESIZING + SIDEBAR_DIVIDER_WIDTH))
            .max(px(SIDEBAR_MIN_WIDTH))
    }

    pub(super) fn render_sidebar_divider() -> impl IntoElement {
        div()
            .id("sidebar-divider")
            .w(px(SIDEBAR_DIVIDER_WIDTH))
            .flex_shrink_0()
            .h_full()
            .cursor_col_resize()
            .on_drag(SidebarResize, |_, _, _, cx| cx.new(|_| SidebarResize))
    }

    pub(super) fn render_sidebar_toggle(&self, cx: &Context<Self>) -> Stateful<Div> {
        let label = if self.sidebar_visible {
            "Hide sidebar"
        } else {
            "Show sidebar"
        };
        div()
            .id("toggle-sidebar")
            .role(gpui::Role::Button)
            .aria_label(label)
            .aria_expanded(self.sidebar_visible)
            .size(px(26.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .cursor_pointer()
            .hover(|button| button.bg(rgb(HOVER_BG)))
            .tooltip(move |_, cx| cx.new(|_| TextTooltip(label.into())).into())
            .on_click(cx.listener(|this, _, _, cx| {
                this.sidebar_visible = !this.sidebar_visible;
                cx.notify();
            }))
            .child(
                div()
                    .w(px(16.))
                    .h(px(13.))
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(MUTED_TEXT))
                    .overflow_hidden()
                    .child(
                        div()
                            .w(px(5.))
                            .h_full()
                            .border_r_1()
                            .border_color(rgb(MUTED_TEXT))
                            .when(self.sidebar_visible, |pane| pane.bg(rgb(ACCENT))),
                    ),
            )
    }
}
