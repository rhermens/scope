use gpui::{Context, Div, Stateful, div, prelude::*, px, rgb};

use crate::{references::ReferenceGroup, symbols::DeclaredSymbol, syntax::SymbolDocument};

use super::{
    BRANCH_HEADING_HEIGHT, BRANCH_INSET, BranchDirection, GraphIgnoreFilter, ReferenceLookup,
    local_edges::LocalGraph,
};
use crate::browser::{
    FileBrowser,
    preview::Preview,
    ui::{
        ACCENT, ACTIVE_BG, BORDER_COLOR, CARD_BG, HOVER_BG, MUTED_TEXT, TEXT_COLOR,
        ellipsized_text, status_item,
    },
};

impl FileBrowser {
    fn render_symbol_node(
        &self,
        symbol: &DeclaredSymbol,
        index: usize,
        groups: Option<&[&ReferenceGroup]>,
        graph: &mut LocalGraph<'_>,
        cx: &Context<Self>,
    ) -> Div {
        let expanded = self.graph.expanded_symbols.contains(&index);
        let arrow = if expanded { "▴" } else { "▾" };
        let indicator = match groups {
            Some(groups) => {
                let count = groups.iter().map(|group| group.nodes.len()).sum::<usize>();
                format!("{count} {arrow}")
            }
            None => arrow.into(),
        };
        let card = div()
            .id(("symbol-node", index))
            .h(px(BRANCH_HEADING_HEIGHT + 2.))
            .flex()
            .flex_col()
            .justify_center()
            .px_3()
            .rounded_md()
            .border_1()
            .border_color(rgb(if expanded { ACCENT } else { BORDER_COLOR }))
            .bg(rgb(if expanded { ACTIVE_BG } else { CARD_BG }))
            .cursor_pointer()
            .hover(|card| card.border_color(rgb(ACCENT)))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_symbol(index, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .overflow_hidden()
                            .child(ellipsized_text("symbol-name", symbol.name.clone())),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(rgb(ACCENT))
                            .child(indicator),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED_TEXT))
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(ellipsized_text(
                        "symbol-detail",
                        format!("{} · {} · line {}", symbol.kind, symbol.scope, symbol.line),
                    )),
            )
            .when(
                graph.has_path() && !self.graph.expanded_symbols.is_empty(),
                |card| card.relative().child(graph.anchor(index)),
            );
        let column = || div().flex_1().min_w_0();
        div()
            .flex()
            .items_start()
            .child(column().when(expanded, |column| match groups {
                Some([]) => column.child(Self::branch_label("No visible uses")),
                Some(groups) => {
                    column.child(self.render_reference_groups(index, groups, graph, cx))
                }
                None if symbol.reference_position.is_some() && self.checking_references() => {
                    column.child(Self::render_branch_loading(
                        index,
                        BranchDirection::Incoming,
                    ))
                }
                None => column,
            }))
            .child(column().child(card))
            .child(column().when(
                expanded && self.graph.dependency_lookups.contains_key(&index),
                |column| column.child(self.render_dependencies(index, graph, cx)),
            ))
    }

    fn render_dependencies(
        &self,
        index: usize,
        graph: &mut LocalGraph<'_>,
        cx: &Context<Self>,
    ) -> Div {
        let status = self
            .graph
            .dependency_lookups
            .get(&index)
            .and_then(|lookup| lookup.result.as_ref());
        let message = match status {
            None => return Self::render_branch_loading(index, BranchDirection::Outgoing),
            Some(Err(error)) => format!("Can't check dependencies: {error}"),
            Some(Ok(groups)) => return self.render_dependency_groups(index, groups, graph, cx),
        };
        Self::branch_label(message).pl(px(BRANCH_INSET + 8.))
    }

    fn render_branch_loading(index: usize, direction: BranchDirection) -> Div {
        let (label_id, label, spinner_id, inset) = match direction {
            BranchDirection::Incoming => (
                "reference-loading-label",
                "Finding uses…",
                "reference-loading-spinner",
                8.,
            ),
            BranchDirection::Outgoing => (
                "dependency-loading-label",
                "Checking dependencies…",
                "dependency-loading-spinner",
                BRANCH_INSET + 8.,
            ),
        };
        div().child(
            div()
                .id((spinner_id, index))
                .pl(px(inset))
                .py_1()
                .text_xs()
                .text_color(rgb(MUTED_TEXT))
                .child(status_item(label_id, label, Some(spinner_id))),
        )
    }

    pub(in crate::browser) fn render_symbols(
        &self,
        preview: &Preview,
        document: &SymbolDocument,
        cx: &Context<Self>,
    ) -> Div {
        let rows = match &preview.references {
            ReferenceLookup::Complete(Ok(rows)) => Some(rows.as_slice()),
            _ => None,
        };
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .px_4()
            .pb_3()
            .when(document.symbols.items.is_empty(), |panel| {
                panel.child(Self::branch_label("No symbols found").pt_1())
            })
            .when(!document.symbols.items.is_empty(), |panel| {
                let mut graph =
                    LocalGraph::new(preview.workspace_path.as_deref(), &document.symbols.items);
                let nodes: Vec<_> = document
                    .symbols
                    .items
                    .iter()
                    .enumerate()
                    .map(|(index, symbol)| {
                        let groups: Option<Vec<_>> = rows.map(|rows| {
                            rows.binary_search_by_key(&index, |row| row.index)
                                .ok()
                                .map(|row| self.graph.ignore_filter.reference_groups(&rows[row]))
                                .into_iter()
                                .flatten()
                                .collect()
                        });
                        self.render_symbol_node(symbol, index, groups.as_deref(), &mut graph, cx)
                    })
                    .collect();
                let edges = (graph.has_edges()).then(|| graph.overlay());
                panel.child(
                    div()
                        .id("reference-graph")
                        .mt_2()
                        .flex_1()
                        .min_h_0()
                        .overflow_scroll()
                        .track_scroll(&self.graph.scroll)
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .min_w(px(480.))
                                .flex()
                                .flex_col()
                                .gap_3()
                                .child(
                                    div()
                                        .flex()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .child(Self::branch_label("Used by")),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .child(Self::branch_label("Symbol")),
                                        )
                                        .child(
                                            div().flex_1().min_w_0().child(
                                                Self::branch_label("Dependencies")
                                                    .pl(px(BRANCH_INSET + 8.)),
                                            ),
                                        ),
                                )
                                .children(nodes)
                                .children(edges),
                        ),
                )
            })
            .when(document.symbols.unresolved_reexports, |panel| {
                panel.child(Self::branch_label("Wildcard re-exports not resolved").pt_1())
            })
            .when_some(
                match &preview.references {
                    ReferenceLookup::Complete(Err(error)) => Some(error),
                    _ => None,
                },
                |panel, error| panel.child(div().pt_1().child(format!("Can't find uses: {error}"))),
            )
    }

    pub(in crate::browser) fn render_graph_ignore_toggle(
        &self,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let (label, active) = match &self.graph.ignore_filter {
            GraphIgnoreFilter::Off => ("Hide ignored: Off", false),
            GraphIgnoreFilter::Loading { .. } => ("Hide ignored: Loading…", true),
            GraphIgnoreFilter::On(_) => ("Hide ignored: On", true),
        };
        div()
            .id("toggle-graph-ignore")
            .role(gpui::Role::Button)
            .flex_shrink_0()
            .px_2()
            .py_1()
            .rounded_md()
            .text_xs()
            .bg(rgb(if active { ACTIVE_BG } else { CARD_BG }))
            .text_color(rgb(if active { ACCENT } else { TEXT_COLOR }))
            .cursor_pointer()
            .hover(|button| button.bg(rgb(HOVER_BG)))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_graph_ignore_filter(cx)))
            .child(label)
    }
}
