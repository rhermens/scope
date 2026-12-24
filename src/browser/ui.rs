use std::time::Duration;

use gpui::{Animation, AnimationExt, Context, Div, Window, div, prelude::*, px, rgb};

pub(super) const CHROME_BG: u32 = 0x09090b;
pub(super) const PANE_BG: u32 = 0x17171c;
pub(super) const CARD_BG: u32 = 0x1d1d24;
pub(super) const HOVER_BG: u32 = 0x26262e;
pub(super) const ACTIVE_BG: u32 = 0x2a293d;
pub(super) const BORDER_COLOR: u32 = 0x2d2d36;
pub(super) const TEXT_COLOR: u32 = 0xeeeef1;
pub(super) const MUTED_TEXT: u32 = 0xa2a2ad;
pub(super) const ACCENT: u32 = 0xa6a3f4;

pub(super) struct TextTooltip(pub(super) gpui::SharedString);

impl gpui::Render for TextTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(480.))
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(rgb(BORDER_COLOR))
            .bg(rgb(HOVER_BG))
            .text_color(rgb(TEXT_COLOR))
            .text_sm()
            .whitespace_normal()
            .child(self.0.clone())
    }
}

pub(super) fn ellipsized_text(
    id: &'static str,
    full_text: impl Into<gpui::SharedString>,
) -> gpui::InteractiveText {
    let full_text = full_text.into();
    let text = gpui::StyledText::new(full_text.clone());
    let layout = text.layout().clone();
    gpui::InteractiveText::new(id, text).tooltip(move |_, _, cx| {
        // Compare against the actual layout, which includes any ellipsis GPUI added.
        (layout.text() != &*full_text).then(|| cx.new(|_| TextTooltip(full_text.clone())).into())
    })
}

pub(super) fn status_item(
    id: &'static str,
    label: impl Into<gpui::SharedString>,
    spinner: Option<&'static str>,
) -> Div {
    div()
        .flex()
        .items_center()
        .min_w_0()
        .gap_2()
        .when_some(spinner, |item, id| item.child(render_spinner(id)))
        .child(
            div()
                .min_w_0()
                .whitespace_nowrap()
                .text_ellipsis()
                .overflow_hidden()
                .child(ellipsized_text(id, label)),
        )
}

fn render_spinner(id: &'static str) -> Div {
    div()
        .relative()
        .size(px(14.))
        .flex_shrink_0()
        .child(
            div()
                .size_full()
                .rounded_full()
                .border_1()
                .border_color(rgb(BORDER_COLOR)),
        )
        .child(
            div()
                .absolute()
                .size(px(3.))
                .rounded_full()
                .bg(rgb(ACCENT))
                .with_animation(
                    id,
                    Animation::new(Duration::from_millis(850)).repeat(),
                    |dot, phase| {
                        let (y, x) = (phase * std::f32::consts::TAU).sin_cos();
                        dot.left(px(5.5 + x * 6.0)).top(px(5.5 + y * 6.0))
                    },
                ),
        )
}
