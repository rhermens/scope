use std::time::Duration;

use async_io::Timer;
use gpui::{Context, Div, Task, div, prelude::*, px, relative, rgb};

use crate::references::{Startup, StartupResult};

use super::{
    FileBrowser,
    ui::{CHROME_BG, HOVER_BG, MUTED_TEXT, status_item},
};

pub(super) struct ServerStartup {
    result: Option<StartupResult>,
    _task: Task<()>,
}

impl FileBrowser {
    pub(super) fn track_startup(&mut self, (name, startup): Startup, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            // Fast servers can initialize before the startup spinner has painted.
            let minimum_display = Timer::after(Duration::from_millis(350));
            let result = startup
                .await
                .unwrap_or_else(|_| Err("Disconnected during startup".into()));
            if result.is_ok() {
                minimum_display.await;
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(status) = this.server_startup.get_mut(name) {
                    status.result = Some(result);
                    cx.notify();
                }
            });
        });
        self.server_startup.insert(
            name,
            ServerStartup {
                result: None,
                _task: task,
            },
        );
    }

    pub(super) fn render_status_bar(&self, cx: &Context<Self>) -> Div {
        let checking_references = self.checking_references();
        let checking_dependencies = self.checking_dependencies();
        let activity = match (checking_references, checking_dependencies) {
            (true, true) => "Finding uses and checking dependencies…",
            (true, false) => "Finding workspace uses…",
            (false, true) => "Checking workspace dependencies…",
            (false, false) => "Idle",
        };
        let starting = self
            .server_startup
            .values()
            .any(|status| status.result.is_none());
        let lsp_status = if self.server_startup.is_empty() {
            "Not started".into()
        } else {
            self.server_startup
                .iter()
                .map(|(name, status)| match &status.result {
                    None => format!("{name} starting…"),
                    Some(Ok(())) => format!("{name} ready"),
                    Some(Err(error)) => format!("{name} failed: {error}"),
                })
                .collect::<Vec<_>>()
                .join(" · ")
        };

        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_4()
            .px_3()
            .h(px(30.))
            .bg(rgb(CHROME_BG))
            .text_xs()
            .text_color(rgb(MUTED_TEXT))
            .child(self.render_sidebar_toggle(cx))
            .child(
                div()
                    .id("open-file-picker")
                    .role(gpui::Role::Button)
                    .flex_shrink_0()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|button| button.bg(rgb(HOVER_BG)))
                    .on_click(cx.listener(|this, _, window, cx| this.open_file_picker(window, cx)))
                    .child("Find file…"),
            )
            .children(self.render_pull_request_status(cx))
            .children(self.render_pr_mode(cx))
            .child(status_item("activity-status", activity, None).flex_1())
            .child(
                status_item(
                    "lsp-status",
                    format!("LSP: {lsp_status}"),
                    starting.then_some("startup-spinner"),
                )
                .max_w(relative(0.7)),
            )
    }
}
