use std::{io, path::PathBuf};

use gpui::{Context, Div, div, prelude::*, rgb};

use crate::syntax::{SymbolDocument, load_symbols};

use super::{
    FileBrowser,
    graph::ReferenceLookup,
    ui::{BORDER_COLOR, HOVER_BG, MUTED_TEXT, PANE_BG, TEXT_COLOR, ellipsized_text},
};

pub(super) struct Preview {
    pub(super) path: PathBuf,
    pub(super) workspace_path: Option<PathBuf>,
    pub(super) document: io::Result<SymbolDocument>,
    pub(super) references: ReferenceLookup,
}

impl FileBrowser {
    pub(super) fn open_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.file_history.last() != Some(&path) {
            self.file_history.push(path.clone());
        }
        self.show_file(path, cx);
    }

    fn can_go_back(&self) -> bool {
        self.file_history.len() > usize::from(self.preview.is_some())
    }

    fn go_back(&mut self, cx: &mut Context<Self>) {
        if !self.can_go_back() {
            return;
        }
        if self.preview.is_some() {
            self.file_history.pop();
        }
        if let Some(path) = self.file_history.last().cloned() {
            self.show_file(path, cx);
        }
    }

    fn show_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.reveal_file_in_tree(&path);
        let document = load_symbols(&path);
        self.clear_references();
        let references = if document.as_ref().is_ok_and(|document| {
            document
                .symbols
                .items
                .iter()
                .any(|symbol| symbol.reference_position.is_some())
        }) {
            ReferenceLookup::Pending
        } else {
            ReferenceLookup::Complete(Ok(Vec::new()))
        };
        let workspace_path = self.root.canonicalize().ok().and_then(|root| {
            let path = path.canonicalize().ok()?;
            Some(path.strip_prefix(root).ok()?.to_path_buf())
        });
        self.preview = Some(Preview {
            workspace_path,
            path,
            document,
            references,
        });
        cx.notify();
    }

    pub(super) fn render_preview(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .mt_2()
            .mr_2()
            .mb_1()
            .flex()
            .flex_col()
            .rounded_xl()
            .border_1()
            .border_color(rgb(BORDER_COLOR))
            .bg(rgb(PANE_BG))
            .overflow_hidden()
            .when(self.preview.is_some() || self.can_go_back(), |panel| {
                panel.child(self.render_file_title(cx))
            })
            .children(
                self.preview
                    .as_ref()
                    .map(|preview| match &preview.document {
                        Ok(document) => self.render_symbols(preview, document, cx),
                        Err(error) => div().p_4().child(format!("Can't preview file: {error}")),
                    }),
            )
    }

    fn render_file_title(&self, cx: &Context<Self>) -> Div {
        let can_go_back = self.can_go_back();
        let title = self.preview.as_ref().map_or_else(
            || "No file selected".into(),
            |preview| {
                preview
                    .path
                    .file_name()
                    .unwrap_or(preview.path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            },
        );
        div()
            .mx_4()
            .pt_3()
            .pb_2()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(rgb(BORDER_COLOR))
            .child(
                div()
                    .id("back-file")
                    .flex_shrink_0()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_xs()
                    .text_color(rgb(if can_go_back { TEXT_COLOR } else { MUTED_TEXT }))
                    .when(can_go_back, |button| {
                        button
                            .cursor_pointer()
                            .hover(|button| button.bg(rgb(HOVER_BG)))
                            .on_click(cx.listener(|this, _, _, cx| this.go_back(cx)))
                    })
                    .child("← Back"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_base()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(ellipsized_text("preview-filename", title)),
            )
            .when(self.preview.is_some(), |title| {
                title.child(self.render_graph_ignore_toggle(cx))
            })
    }
}
