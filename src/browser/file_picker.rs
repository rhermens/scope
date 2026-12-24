use std::{ops::Range, time::Duration};

use async_io::Timer;
use gpui::{
    Context, Div, Task, UniformListScrollHandle, Window, div, prelude::*, px, rgb, uniform_list,
};

use super::{
    FileBrowser,
    file_index::FileIndex,
    ui::{
        ACCENT, ACTIVE_BG, BORDER_COLOR, CARD_BG, HOVER_BG, MUTED_TEXT, PANE_BG, TEXT_COLOR,
        ellipsized_text, status_item,
    },
};

gpui::actions!(scope, [OpenFilePicker]);

pub(super) struct FilePicker {
    focus: gpui::FocusHandle,
    previous_focus: Option<gpui::FocusHandle>,
    query: String,
    cursor: usize,
    index: Option<std::sync::Arc<FileIndex>>,
    matches: Vec<usize>,
    selected: usize,
    scroll: UniformListScrollHandle,
    _index_task: Task<()>,
    search_task: Option<Task<()>>,
    searching: bool,
}

impl FileBrowser {
    pub(super) fn open_file_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(picker) = &self.picker {
            picker.focus.focus(window, cx);
            return;
        }

        let root = self.root.clone();
        let load = cx
            .background_executor()
            .spawn(async move { FileIndex::load(&root) });
        let task = cx.spawn(async move |this, cx| {
            let index = std::sync::Arc::new(load.await);
            let _ = this.update(cx, |this, cx| {
                if let Some(picker) = &mut this.picker {
                    picker.index = Some(index);
                    this.search_picker(cx);
                }
            });
        });
        let previous_focus = window.focused(cx);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.picker = Some(FilePicker {
            focus,
            previous_focus,
            query: String::new(),
            cursor: 0,
            index: None,
            matches: Vec::new(),
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            _index_task: task,
            search_task: None,
            searching: false,
        });
        cx.notify();
    }

    fn close_file_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(picker) = self.picker.take() {
            picker
                .previous_focus
                .as_ref()
                .unwrap_or(&self.workspace_focus)
                .focus(window, cx);
            cx.notify();
        }
    }

    fn search_picker(&mut self, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        let Some(index) = picker.index.clone() else {
            cx.notify();
            return;
        };
        picker.search_task = None;
        picker.selected = 0;
        picker.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
        if picker.query.is_empty() {
            picker.searching = false;
            picker.matches = (0..index.paths.len()).collect();
        } else {
            picker.searching = true;
            picker.matches.clear();
            let query = picker.query.clone();
            let search = cx.background_executor().spawn(async move {
                Timer::after(Duration::from_millis(45)).await;
                index.search(&query)
            });
            picker.search_task = Some(cx.spawn(async move |this, cx| {
                let matches = search.await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(picker) = &mut this.picker {
                        picker.matches = matches;
                        picker.searching = false;
                        cx.notify();
                    }
                });
            }));
        }
        cx.notify();
    }

    fn picker_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        let key = &event.keystroke;
        let editing = match key.key.as_str() {
            "escape" => {
                self.close_file_picker(window, cx);
                false
            }
            "enter" => {
                let selected = picker.selected;
                self.open_picker_result(selected, window, cx);
                false
            }
            "up" | "down" if !picker.matches.is_empty() => {
                picker.selected = if key.key == "up" {
                    picker.selected.saturating_sub(1)
                } else {
                    (picker.selected + 1).min(picker.matches.len() - 1)
                };
                picker
                    .scroll
                    .scroll_to_item(picker.selected, gpui::ScrollStrategy::Nearest);
                false
            }
            "left" | "right" | "home" | "end" => {
                picker.cursor = match key.key.as_str() {
                    "left" => picker.query[..picker.cursor]
                        .char_indices()
                        .next_back()
                        .map_or(0, |(offset, _)| offset),
                    "right" => {
                        picker.cursor
                            + picker.query[picker.cursor..]
                                .chars()
                                .next()
                                .map_or(0, char::len_utf8)
                    }
                    "home" => 0,
                    _ => picker.query.len(),
                };
                false
            }
            "backspace" if picker.cursor > 0 => {
                let offset = picker.query[..picker.cursor]
                    .char_indices()
                    .next_back()
                    .map_or(0, |(offset, _)| offset);
                picker.query.drain(offset..picker.cursor);
                picker.cursor = offset;
                true
            }
            "delete" if picker.cursor < picker.query.len() => {
                let count = picker.query[picker.cursor..]
                    .chars()
                    .next()
                    .map_or(0, char::len_utf8);
                picker.query.drain(picker.cursor..picker.cursor + count);
                true
            }
            "v" if key.modifiers.control || key.modifiers.platform => {
                let Some(value) = cx.read_from_clipboard().and_then(|item| item.text()) else {
                    return;
                };
                let value = value.replace(['\n', '\r', '\0'], " ");
                picker.query.insert_str(picker.cursor, &value);
                picker.cursor += value.len();
                true
            }
            _ if !key.modifiers.control && !key.modifiers.platform => {
                let Some(value) = key
                    .key_char
                    .as_deref()
                    .filter(|s| !s.chars().any(char::is_control))
                else {
                    return;
                };
                picker.query.insert_str(picker.cursor, value);
                picker.cursor += value.len();
                true
            }
            _ => return,
        };
        cx.stop_propagation();
        if editing {
            self.search_picker(cx);
        } else {
            cx.notify();
        }
    }

    fn open_picker_result(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &self.picker else { return };
        let Some(path) = picker
            .matches
            .get(row)
            .and_then(|&index| picker.index.as_ref()?.paths.get(index))
        else {
            return;
        };
        let path = self.root.join(path);
        self.close_file_picker(window, cx);
        self.open_file(path, cx);
    }

    pub(super) fn render_file_picker(&self, cx: &Context<Self>) -> Option<Div> {
        let picker = self.picker.as_ref()?;
        let shortcut = if cfg!(target_os = "macos") {
            "⌘P"
        } else {
            "Ctrl+P"
        };
        let query = if picker.query.is_empty() {
            "Type a file name or path…".to_owned()
        } else {
            format!(
                "{}│{}",
                &picker.query[..picker.cursor],
                &picker.query[picker.cursor..]
            )
        };
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(64.))
                .px_4()
                .child(
                    div()
                        .id("file-picker-backdrop")
                        .absolute()
                        .inset_0()
                        .bg(gpui::rgba(0x000000a0))
                        .occlude()
                        .on_click(
                            cx.listener(|this, _, window, cx| this.close_file_picker(window, cx)),
                        ),
                )
                .child(
                    div()
                        .id("file-picker")
                        .relative()
                        .w(px(600.))
                        .max_w_full()
                        .rounded_xl()
                        .border_1()
                        .border_color(rgb(BORDER_COLOR))
                        .bg(rgb(PANE_BG))
                        .overflow_hidden()
                        .occlude()
                        .role(gpui::Role::Dialog)
                        .aria_label("Find workspace file")
                        .track_focus(&picker.focus)
                        .on_key_down(cx.listener(Self::picker_key_down))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .px_3()
                                .py_2()
                                .text_color(rgb(MUTED_TEXT))
                                .text_xs()
                                .child("Find workspace file")
                                .child(shortcut),
                        )
                        .child(
                            div()
                                .mx_3()
                                .mb_2()
                                .px_2()
                                .py_2()
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(ACCENT))
                                .bg(rgb(CARD_BG))
                                .text_color(rgb(if picker.query.is_empty() {
                                    MUTED_TEXT
                                } else {
                                    TEXT_COLOR
                                }))
                                .whitespace_nowrap()
                                .text_ellipsis_start()
                                .overflow_hidden()
                                .child(query),
                        )
                        .child(
                            match (
                                picker.index.is_some(),
                                picker.searching,
                                picker.matches.len(),
                            ) {
                                (false, _, _) => status_item(
                                    "picker-indexing-label",
                                    "Finding workspace files…",
                                    Some("picker-indexing-spinner"),
                                )
                                .px_3()
                                .py_2()
                                .into_any_element(),
                                (_, true, _) => status_item(
                                    "picker-matching-label",
                                    "Finding matches…",
                                    Some("picker-matching-spinner"),
                                )
                                .px_3()
                                .py_2()
                                .into_any_element(),
                                (_, _, 0) => div()
                                    .px_3()
                                    .py_2()
                                    .text_color(rgb(MUTED_TEXT))
                                    .child("No matching files")
                                    .into_any_element(),
                                (_, _, count) => uniform_list(
                                    "picker-results",
                                    count,
                                    cx.processor(|this, range: Range<usize>, _, cx| {
                                        let Some(picker) = &this.picker else {
                                            return Vec::new();
                                        };
                                        let Some(index) = &picker.index else {
                                            return Vec::new();
                                        };
                                        range
                                            .filter_map(|row| {
                                                let label =
                                                    index.labels.get(*picker.matches.get(row)?)?;
                                                Some(
                                                    div()
                                                        .id(row)
                                                        .h(px(26.))
                                                        .px_3()
                                                        .flex()
                                                        .items_center()
                                                        .cursor_pointer()
                                                        .when(row == picker.selected, |item| {
                                                            item.bg(rgb(ACTIVE_BG))
                                                        })
                                                        .hover(|item| item.bg(rgb(HOVER_BG)))
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.open_picker_result(
                                                                    row, window, cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(
                                                            div()
                                                                .min_w_0()
                                                                .whitespace_nowrap()
                                                                .text_ellipsis_start()
                                                                .overflow_hidden()
                                                                .child(ellipsized_text(
                                                                    "picker-path",
                                                                    label.clone(),
                                                                )),
                                                        ),
                                                )
                                            })
                                            .collect::<Vec<_>>()
                                    }),
                                )
                                .h(px(26. * count.min(9) as f32))
                                .track_scroll(&picker.scroll)
                                .into_any_element(),
                            },
                        )
                        .child(
                            div()
                                .px_3()
                                .py_2()
                                .border_t_1()
                                .border_color(rgb(BORDER_COLOR))
                                .text_color(rgb(MUTED_TEXT))
                                .text_xs()
                                .child("↑ ↓ Select · Enter Open · Esc Close"),
                        ),
                ),
        )
    }
}
