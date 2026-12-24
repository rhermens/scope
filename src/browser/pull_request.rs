use gpui::{Context, Div, Stateful, Task, Window, div, prelude::*, relative, rgb};

use crate::github::{PullRequest, PullRequestLookup};

use super::{
    FileBrowser,
    explorer::PrFileFilter,
    ui::{ACCENT, ACTIVE_BG, CARD_BG, HOVER_BG, TEXT_COLOR, TextTooltip, ellipsized_text},
};

pub(super) struct PullRequestState {
    lookup: PullRequestLookup,
    lookup_task: Option<Task<()>>,
    mode: PrMode,
    _activation: gpui::Subscription,
}

impl PullRequestState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FileBrowser>) -> Self {
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.refresh_pull_request(cx);
            }
        });
        Self {
            lookup: PullRequestLookup::Checking,
            lookup_task: None,
            mode: PrMode::Off,
            _activation: activation,
        }
    }
}

enum PrMode {
    Off,
    Loading { _task: Task<()> },
    On,
    Unavailable(&'static str),
}

impl FileBrowser {
    pub(super) fn refresh_pull_request(&mut self, cx: &mut Context<Self>) {
        if self.pull_request.lookup_task.is_some() {
            return;
        }
        if !matches!(self.pull_request.lookup, PullRequestLookup::Open(_)) {
            self.pull_request.lookup = PullRequestLookup::Checking;
            cx.notify();
        }
        let root = self.root.clone();
        let lookup = cx
            .background_executor()
            .spawn(async move { PullRequest::for_current_branch(&root).await });
        self.pull_request.lookup_task = Some(cx.spawn(async move |this, cx| {
            let pull_request = lookup.await;
            let _ = this.update(cx, |this, cx| {
                this.pull_request.lookup_task = None;
                this.update_pull_request(pull_request, cx);
                cx.notify();
            });
        }));
    }

    fn update_pull_request(&mut self, lookup: PullRequestLookup, cx: &mut Context<Self>) {
        let same_pr = matches!(
            (&self.pull_request.lookup, &lookup),
            (PullRequestLookup::Open(old), PullRequestLookup::Open(new)) if old.url == new.url,
        );
        let changed = matches!(
            (&self.pull_request.lookup, &lookup),
            (PullRequestLookup::Open(old), PullRequestLookup::Open(new))
                if !old.same_revision(new),
        );
        self.pull_request.lookup = lookup;
        if !same_pr && !matches!(self.pull_request.mode, PrMode::Off) {
            self.pull_request.mode = PrMode::Off;
            self.apply_pr_filter(None);
        } else if same_pr
            && changed
            && matches!(self.pull_request.mode, PrMode::On | PrMode::Loading { .. })
        {
            self.load_pr_filter(cx);
        }
    }

    fn toggle_pr_mode(&mut self, cx: &mut Context<Self>) {
        if matches!(self.pull_request.mode, PrMode::Off | PrMode::Unavailable(_)) {
            self.load_pr_filter(cx);
        } else {
            self.pull_request.mode = PrMode::Off;
            self.apply_pr_filter(None);
            cx.notify();
        }
    }

    fn load_pr_filter(&mut self, cx: &mut Context<Self>) {
        let PullRequestLookup::Open(pr) = &self.pull_request.lookup else {
            return;
        };
        let pr = pr.clone();
        let root = self.root.clone();
        let work = cx.background_executor().spawn(async move {
            let changed = pr.changed_files(&root).await?;
            Ok(PrFileFilter::new(
                &root,
                &changed.workspace_prefix,
                changed.filenames,
            ))
        });
        let task = cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(filter) => {
                        this.pull_request.mode = PrMode::On;
                        this.apply_pr_filter(Some(filter));
                    }
                    Err(reason) => {
                        this.pull_request.mode = PrMode::Unavailable(reason);
                        this.apply_pr_filter(None);
                    }
                }
                cx.notify();
            });
        });
        self.pull_request.mode = PrMode::Loading { _task: task };
        cx.notify();
    }

    pub(super) fn render_pr_mode(&self, cx: &Context<Self>) -> Option<Stateful<Div>> {
        if !matches!(self.pull_request.lookup, PullRequestLookup::Open(_)) {
            return None;
        }
        let (label, detail, active) = match self.pull_request.mode {
            PrMode::Off => (
                "PR mode",
                "Show only files changed in this pull request.",
                false,
            ),
            PrMode::Loading { .. } => ("PR mode…", "Loading changed files. Click to cancel.", true),
            PrMode::On => ("PR mode", "PR mode is on. Click to show all files.", true),
            PrMode::Unavailable(reason) => ("PR mode: Retry", reason, false),
        };
        Some(
            div()
                .id("pr-mode")
                .role(gpui::Role::Button)
                .aria_label(detail)
                .flex_shrink_0()
                .px_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .bg(rgb(if active { ACTIVE_BG } else { CARD_BG }))
                .text_color(rgb(if active { ACCENT } else { TEXT_COLOR }))
                .hover(|button| button.bg(rgb(HOVER_BG)))
                .tooltip(move |_, cx| cx.new(|_| TextTooltip(detail.into())).into())
                .on_click(cx.listener(|this, _, _, cx| this.toggle_pr_mode(cx)))
                .child(label),
        )
    }

    fn render_pull_request(pr: &PullRequest, cx: &Context<Self>) -> Stateful<Div> {
        let label = format!("PR #{}", pr.number);
        let url = pr.url.clone();
        div()
            .id("branch-pull-request")
            .role(gpui::Role::Button)
            .aria_label(format!("{label}: {}", pr.title))
            .flex()
            .items_center()
            .gap_1()
            .flex_shrink_0()
            .min_w_0()
            .max_w(relative(0.35))
            .px_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .hover(|button| button.bg(rgb(HOVER_BG)))
            .on_click(cx.listener(move |_, _, _, cx| cx.open_url(url.as_str())))
            .child(div().flex_shrink_0().text_color(rgb(ACCENT)).child(label))
            .child(
                div()
                    .min_w_0()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(ellipsized_text("pull-request-title", pr.title.clone())),
            )
    }

    pub(super) fn render_pull_request_status(&self, cx: &Context<Self>) -> Option<Stateful<Div>> {
        let (label, detail) = match &self.pull_request.lookup {
            PullRequestLookup::Open(pr) => return Some(Self::render_pull_request(pr, cx)),
            PullRequestLookup::NotRepository => return None,
            PullRequestLookup::Checking => {
                ("Checking PR…", "Checking GitHub for the current branch.")
            }
            PullRequestLookup::NoOpen => (
                "No open PR",
                "GitHub found no open pull request for this branch. Click to retry.",
            ),
            PullRequestLookup::Unavailable(reason) => ("PR unavailable", *reason),
        };
        let retry = self.pull_request.lookup_task.is_none();
        Some(
            div()
                .id("branch-pull-request-status")
                .flex_shrink_0()
                .px_2()
                .py_1()
                .rounded_md()
                .aria_label(detail)
                .tooltip(move |_, cx| cx.new(|_| TextTooltip(detail.into())).into())
                .when(retry, |button| {
                    button
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .hover(|button| button.bg(rgb(HOVER_BG)))
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_pull_request(cx)))
                })
                .child(label),
        )
    }
}
