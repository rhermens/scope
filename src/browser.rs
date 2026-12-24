mod explorer;
mod file_index;
mod file_picker;
mod graph;
mod preview;
mod pull_request;
mod status_bar;
mod ui;

use std::{collections::BTreeMap, path::PathBuf};

use gpui::{Context, UniformListScrollHandle, Window, div, prelude::*, px, rgb};

use crate::references::ReferenceClient;

use self::{
    explorer::{FileTree, SIDEBAR_DEFAULT_WIDTH, SidebarResize, read_entries},
    file_picker::FilePicker,
    graph::GraphState,
    preview::Preview,
    pull_request::PullRequestState,
    status_bar::ServerStartup,
    ui::{CHROME_BG, TEXT_COLOR},
};

pub(crate) use file_picker::OpenFilePicker;

pub(crate) struct FileBrowser {
    root: PathBuf,
    file_tree: FileTree,
    pull_request: PullRequestState,
    preview: Option<Preview>,
    picker: Option<FilePicker>,
    workspace_focus: gpui::FocusHandle,
    file_history: Vec<PathBuf>,
    entries_scroll: UniformListScrollHandle,
    sidebar_width: gpui::Pixels,
    sidebar_visible: bool,
    graph: GraphState,
    server_startup: BTreeMap<&'static str, ServerStartup>,
}

impl FileBrowser {
    pub(crate) fn new(root: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace_focus = cx.focus_handle();
        workspace_focus.focus(window, cx);
        let entries = read_entries(&root);
        let mut reference_client = ReferenceClient::default();
        let startups = reference_client.start_workspace(
            &root,
            entries
                .iter()
                .flatten()
                .filter(|entry| !entry.is_dir)
                .map(|entry| entry.path.as_path()),
            cx.background_executor(),
        );
        let mut browser = Self {
            file_tree: FileTree::new(entries),
            pull_request: PullRequestState::new(window, cx),
            root,
            preview: None,
            picker: None,
            workspace_focus,
            file_history: Vec::new(),
            entries_scroll: UniformListScrollHandle::new(),
            sidebar_width: px(SIDEBAR_DEFAULT_WIDTH),
            sidebar_visible: true,
            graph: GraphState::new(reference_client),
            server_startup: BTreeMap::new(),
        };
        browser.enable_graph_ignore_filter(cx);
        browser.refresh_pull_request(cx);
        for startup in startups {
            browser.track_startup(startup, cx);
        }
        browser
    }
}

impl Render for FileBrowser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.schedule_graph_lookup(window, cx);
        let sidebar_width = self
            .sidebar_width
            .min(Self::sidebar_width_limit(window.viewport_size().width));
        div()
            .id("workspace")
            .track_focus(&self.workspace_focus)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(CHROME_BG))
            .text_color(rgb(TEXT_COLOR))
            .text_sm()
            .on_action(cx.listener(|this, _: &OpenFilePicker, window, cx| {
                this.open_file_picker(window, cx);
            }))
            .on_drag_move(
                cx.listener(|this, event: &gpui::DragMoveEvent<SidebarResize>, _, cx| {
                    this.resize_sidebar(event, cx);
                }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(self.sidebar_visible, |layout| {
                        layout
                            .child(self.render_explorer(sidebar_width, cx))
                            .child(Self::render_sidebar_divider())
                    })
                    .child(self.render_preview(cx)),
            )
            .child(self.render_status_bar(cx))
            .children(self.render_file_picker(cx))
    }
}
