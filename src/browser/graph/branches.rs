use std::{ops::Range, path::Path};

use gpui::{Context, Div, PathBuilder, Stateful, canvas, div, point, prelude::*, px, rgb};

use crate::{
    references::{DependencyGroup, ReferenceGroup},
    syntax::ReferenceOwner,
};

use super::{
    BRANCH_HEADING_HEIGHT, BRANCH_INSET, BranchDirection, BranchGroupKey, GraphPage, GraphPageKey,
    local_edges::LocalGraph,
};
use crate::browser::{
    FileBrowser,
    ui::{ACCENT, BORDER_COLOR, CARD_BG, HOVER_BG, MUTED_TEXT, TEXT_COLOR, ellipsized_text},
};

struct BranchHeading<'a> {
    label: Div,
    detail: String,
    path: Option<&'a Path>,
}

impl FileBrowser {
    pub(super) fn branch_label(label: impl Into<gpui::SharedString>) -> Div {
        div()
            .px_2()
            .py_1()
            .text_xs()
            .text_color(rgb(MUTED_TEXT))
            .child(label.into())
    }

    pub(super) fn render_reference_groups(
        &self,
        symbol: usize,
        groups: &[&ReferenceGroup],
        graph: &mut LocalGraph<'_>,
        cx: &Context<Self>,
    ) -> Div {
        let groups = graph.reference_branches(symbol, groups);
        let key = GraphPageKey::Groups(symbol, BranchDirection::Incoming);
        let page = self.graph_page(key, groups.len());
        let start = page.range.start;
        let end = page.range.end;
        div()
            .flex()
            .flex_col()
            .children(groups[page.range.clone()].iter().enumerate().map(
                |(offset, (group, nodes))| {
                    let index = start + offset;
                    let location = match &group.parent {
                        ReferenceOwner::Named { line, .. } => {
                            format!("{}:{line}", group.path.display())
                        }
                        _ => group.path.display().to_string(),
                    };
                    let count = nodes
                        .iter()
                        .find(|node| node.owner == group.parent)
                        .map_or(0, |node| node.sites.len());
                    let nodes = nodes.iter().filter_map(|node| match &node.owner {
                        ReferenceOwner::Named { name, line, .. } if node.owner != group.parent => {
                            Some((name, line, node.sites.len()))
                        }
                        _ => None,
                    });
                    let row_count = nodes.clone().count();
                    let rows = |range: Range<usize>| {
                        nodes
                            .skip(range.start)
                            .take(range.len())
                            .map(|(name, line, count)| {
                                let label = Self::render_reference_label(
                                    &format!("{name} · line {line}"),
                                    count,
                                );
                                self.render_file_link(label.pl_4().pr_2().py_1(), &group.path, cx)
                            })
                            .collect()
                    };
                    self.render_branch_card(
                        (symbol, BranchDirection::Incoming, index),
                        BranchHeading {
                            label: Self::render_reference_label(
                                Self::owner_name(&group.parent),
                                count,
                            ),
                            detail: location,
                            path: Some(&group.path),
                        },
                        (row_count, rows),
                        Self::render_branch_edge(
                            BranchDirection::Incoming,
                            index == start,
                            index + 1 == end,
                        ),
                        cx,
                    )
                },
            ))
            .when(page.count > 1, |groups| {
                groups.child(self.render_graph_pager(key, &page, cx))
            })
    }

    pub(super) fn render_dependency_groups(
        &self,
        symbol: usize,
        groups: &[DependencyGroup],
        graph: &mut LocalGraph<'_>,
        cx: &Context<Self>,
    ) -> Div {
        let visible_groups: Vec<_> = self.graph.ignore_filter.dependency_groups(groups).collect();
        if visible_groups.is_empty() {
            let message = if groups.is_empty() {
                "No workspace dependencies"
            } else {
                "No unignored workspace dependencies"
            };
            return Self::branch_label(message).pl(px(BRANCH_INSET + 8.));
        }
        let visible_groups = graph.dependency_branches(symbol, visible_groups);
        let key = GraphPageKey::Groups(symbol, BranchDirection::Outgoing);
        let page = self.graph_page(key, visible_groups.len());
        let start = page.range.start;
        let end = page.range.end;
        div()
            .flex()
            .flex_col()
            .children(visible_groups[page.range.clone()].iter().enumerate().map(
                |(offset, (caller, dependencies))| {
                    let index = start + offset;
                    let detail = match caller {
                        ReferenceOwner::Named { line, .. } => format!("Line {line}"),
                        _ => "Calling scope".into(),
                    };
                    let rows = |range: Range<usize>| {
                        dependencies[range]
                            .iter()
                            .map(|dependency| {
                                let name = Self::owner_name(&dependency.owner);
                                let label = match &dependency.exported_parent {
                                    Some(parent) => {
                                        format!("{} · {name}", Self::owner_name(parent))
                                    }
                                    None => name.to_owned(),
                                };
                                let row = div()
                                    .pl_4()
                                    .pr_2()
                                    .py_1()
                                    .child(Self::render_reference_label(&label, 0))
                                    .child(Self::branch_detail(format!(
                                        "{}:{}",
                                        dependency.path.display(),
                                        dependency.line
                                    )));
                                self.render_file_link(row, &dependency.path, cx)
                            })
                            .collect()
                    };
                    self.render_branch_card(
                        (symbol, BranchDirection::Outgoing, index),
                        BranchHeading {
                            label: Self::render_reference_label(Self::owner_name(caller), 0),
                            detail,
                            path: None,
                        },
                        (dependencies.len(), rows),
                        Self::render_branch_edge(
                            BranchDirection::Outgoing,
                            index == start,
                            index + 1 == end,
                        ),
                        cx,
                    )
                },
            ))
            .when(page.count > 1, |groups| {
                groups.child(self.render_graph_pager(key, &page, cx))
            })
    }

    fn owner_name(owner: &ReferenceOwner) -> &str {
        match owner {
            ReferenceOwner::Named { name, .. } => name,
            ReferenceOwner::Module => "Module scope",
            ReferenceOwner::Unknown => "Unresolved symbol",
        }
    }

    fn render_branch_card<Row: IntoElement>(
        &self,
        key: BranchGroupKey,
        heading: BranchHeading<'_>,
        rows: (usize, impl FnOnce(Range<usize>) -> Vec<Row>),
        edge: impl IntoElement,
        cx: &Context<Self>,
    ) -> Div {
        let (symbol, direction, index) = key;
        let branch = match direction {
            BranchDirection::Incoming => "references",
            BranchDirection::Outgoing => "dependencies",
        };
        let (row_count, render_rows) = rows;
        let expandable = row_count > 0;
        let expanded = expandable && self.graph.expanded_groups.contains(&key);
        let BranchHeading {
            label,
            detail,
            path,
        } = heading;
        let title = div()
            .min_w_0()
            .flex_1()
            .h_full()
            .flex()
            .flex_col()
            .justify_center()
            .px_2()
            .child(label)
            .child(Self::branch_detail(detail));
        let title = match path {
            Some(path) => self.render_file_link(title, path, cx).into_any_element(),
            None => title.into_any_element(),
        };
        let toggle = |control: Stateful<Div>| {
            control
                .cursor_pointer()
                .hover(|control| control.bg(rgb(HOVER_BG)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.graph.expanded_groups.remove(&key) {
                        this.graph.expanded_groups.insert(key);
                    }
                    cx.notify();
                }))
        };
        div()
            .relative()
            .pb_2()
            .when(direction == BranchDirection::Incoming, |card| {
                card.pr(px(BRANCH_INSET))
            })
            .when(direction == BranchDirection::Outgoing, |card| {
                card.pl(px(BRANCH_INSET))
            })
            .child(edge)
            .child(
                div()
                    .id(gpui::SharedString::from(format!(
                        "{branch}-{symbol}-{index}"
                    )))
                    .rounded_md()
                    .overflow_hidden()
                    .border_1()
                    .border_color(rgb(BORDER_COLOR))
                    .bg(rgb(CARD_BG))
                    .child(
                        div()
                            .id("heading")
                            .h(px(BRANCH_HEADING_HEIGHT))
                            .flex()
                            .items_center()
                            .when(path.is_none() && expandable, toggle)
                            .child(title)
                            .when(expandable, |heading| {
                                let chevron = div()
                                    .w(px(24.))
                                    .h_full()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .text_color(rgb(ACCENT))
                                    .child(if expanded { "▾" } else { "▸" });
                                if path.is_some() {
                                    heading.child(toggle(chevron.id("toggle-group")))
                                } else {
                                    heading.child(chevron)
                                }
                            }),
                    )
                    .when(expanded, |card| {
                        let key = GraphPageKey::Rows(key);
                        let page = self.graph_page(key, row_count);
                        let start = page.range.start;
                        card.when(page.count > 1, |card| {
                            card.child(
                                self.render_graph_pager(key, &page, cx)
                                    .border_t_1()
                                    .border_color(rgb(BORDER_COLOR)),
                            )
                        })
                        .children(
                            render_rows(page.range)
                                .into_iter()
                                .enumerate()
                                .map(|(offset, row)| {
                                    div()
                                        .id(("branch-row", start + offset))
                                        .border_t_1()
                                        .border_color(rgb(BORDER_COLOR))
                                        .child(row)
                                }),
                        )
                    }),
            )
    }

    fn graph_page(&self, key: GraphPageKey, total: usize) -> GraphPage {
        GraphPage::new(self.graph.pages.get(&key).copied().unwrap_or(0), total)
    }

    fn render_graph_pager(&self, key: GraphPageKey, page: &GraphPage, cx: &Context<Self>) -> Div {
        let id = match key {
            GraphPageKey::Groups(symbol, BranchDirection::Incoming) => ("reference-pages", symbol),
            GraphPageKey::Groups(symbol, BranchDirection::Outgoing) => ("dependency-pages", symbol),
            GraphPageKey::Rows((_, _, group)) => ("row-pages", group),
        };
        let button = |id: &'static str, label: &'static str, target: Option<usize>| {
            div()
                .id(id)
                .px_1()
                .py_1()
                .rounded_md()
                .when_some(target, |button, index| {
                    button
                        .text_color(rgb(TEXT_COLOR))
                        .cursor_pointer()
                        .hover(|button| button.bg(rgb(HOVER_BG)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.graph.pages.insert(key, index);
                            cx.notify();
                        }))
                })
                .child(label)
        };
        div().child(
            div()
                .id(id)
                .flex()
                .justify_between()
                .items_center()
                .gap_1()
                .px_2()
                .text_xs()
                .text_color(rgb(MUTED_TEXT))
                .child(button("previous", "Previous", page.index.checked_sub(1)))
                .child(format!("{} / {}", page.index + 1, page.count))
                .child(button(
                    "next",
                    "Next",
                    (page.index + 1 < page.count).then_some(page.index + 1),
                )),
        )
    }

    fn render_file_link(&self, content: Div, path: &Path, cx: &Context<Self>) -> Stateful<Div> {
        let path = self.root.join(path);
        content
            .id("open-file")
            .cursor_pointer()
            .hover(|link| link.bg(rgb(HOVER_BG)))
            .on_click(cx.listener(move |this, _, _, cx| this.open_file(path.clone(), cx)))
    }

    fn branch_detail(detail: String) -> Div {
        div()
            .text_xs()
            .text_color(rgb(MUTED_TEXT))
            .whitespace_nowrap()
            .text_ellipsis_start()
            .overflow_hidden()
            .child(ellipsized_text("branch-detail", detail))
    }

    fn render_branch_edge(direction: BranchDirection, first: bool, last: bool) -> impl IntoElement {
        canvas(
            |_, _, _| {},
            move |bounds, (), window, _| {
                let left = bounds.origin.x;
                let right = left + bounds.size.width;
                let inset = px(BRANCH_INSET);
                let heading = bounds.origin.y + px(1. + BRANCH_HEADING_HEIGHT / 2.);
                let incoming = direction == BranchDirection::Incoming;
                let trunk = if incoming {
                    right - px(BRANCH_INSET / 2.)
                } else {
                    left + px(BRANCH_INSET / 2.)
                };
                let top = if first { heading } else { bounds.origin.y };
                let bottom = if last {
                    heading
                } else {
                    bounds.origin.y + bounds.size.height
                };
                let (start, end) = if incoming {
                    (right - inset, if first { right } else { trunk })
                } else {
                    (if first { left } else { trunk }, left + inset)
                };

                let mut edges = PathBuilder::stroke(px(1.));
                if top != bottom {
                    edges.move_to(point(trunk, top));
                    edges.line_to(point(trunk, bottom));
                }
                edges.move_to(point(start, heading));
                edges.line_to(point(end, heading));
                if first || !incoming {
                    edges.move_to(point(end - px(6.), heading - px(4.)));
                    edges.line_to(point(end - px(1.), heading));
                    edges.line_to(point(end - px(6.), heading + px(4.)));
                }
                if let Ok(path) = edges.build() {
                    window.paint_path(path, rgb(ACCENT));
                }
            },
        )
        .absolute()
        .inset_0()
    }

    fn render_reference_label(name: &str, count: usize) -> Div {
        div()
            .flex()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .min_w_0()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(ellipsized_text("reference-label", name.to_owned())),
            )
            .when(count > 0, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(rgb(ACCENT))
                        .child(format!("×{count}")),
                )
            })
    }
}
