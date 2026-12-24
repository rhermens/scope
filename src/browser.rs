use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    fs, io,
    ops::Range,
    path::{Path, PathBuf},
    time::Duration,
};

use async_io::Timer;
use gpui::{
    Animation, AnimationExt, Context, Div, PathBuilder, ScrollHandle, Stateful, Task,
    UniformListScrollHandle, Window, canvas, div, point, prelude::*, px, relative, rgb,
    uniform_list,
};

use crate::{
    references::{
        DependencyGroup, DependencyResult, ReferenceClient, ReferenceGroup, ReferenceResult,
        ReferenceTarget, ReferencedSymbol, Startup, StartupResult,
    },
    symbols::DeclaredSymbol,
    syntax::{ReferenceOwner, SymbolDocument, load_symbols},
};

struct Entry {
    name: OsString,
    path: PathBuf,
    is_dir: bool,
}

fn read_entries(directory: &Path) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        let is_dir = kind.is_dir() || (kind.is_symlink() && path.is_dir());
        entries.push(Entry {
            name: entry.file_name(),
            path,
            is_dir,
        });
    }
    entries.sort_unstable_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok(entries)
}

struct Preview {
    path: PathBuf,
    document: io::Result<SymbolDocument>,
    referenced_symbols: Option<ReferenceResult>,
}

struct DependencyLookup {
    result: Option<DependencyResult>,
    _task: Task<()>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum BranchDirection {
    Incoming,
    Outgoing,
}

type BranchGroupKey = (usize, BranchDirection, usize);

const GRAPH_PAGE_SIZE: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum GraphPageKey {
    Groups(usize, BranchDirection),
    Rows(BranchGroupKey),
}

struct GraphPage {
    index: usize,
    count: usize,
    range: Range<usize>,
}

impl GraphPage {
    fn new(index: usize, total: usize) -> Self {
        let count = total.div_ceil(GRAPH_PAGE_SIZE);
        let index = index.min(count.saturating_sub(1));
        let start = index * GRAPH_PAGE_SIZE;
        Self {
            index,
            count,
            range: start..start.saturating_add(GRAPH_PAGE_SIZE).min(total),
        }
    }
}

#[cfg(test)]
mod graph_page_tests {
    use super::*;

    #[test]
    fn large_branches_page_without_dropping_items() {
        let total = 1901;
        let first = GraphPage::new(0, total);
        assert_eq!(first.count, 96);
        assert_eq!(first.range, 0..20);
        for index in 0..first.count - 1 {
            let page = GraphPage::new(index, total);
            let next = GraphPage::new(index + 1, total);
            assert_eq!(page.range.len(), GRAPH_PAGE_SIZE);
            assert_eq!(page.range.end, next.range.start);
        }
        let last = GraphPage::new(usize::MAX, total);
        assert_eq!(last.index, first.count - 1);
        assert_eq!(last.range, 1900..1901);
    }

    #[test]
    fn empty_branches_have_no_pages() {
        let page = GraphPage::new(99, 0);
        assert_eq!(page.count, 0);
        assert_eq!(page.range, 0..0);
    }
}

struct BranchHeading<'a> {
    label: Div,
    detail: String,
    path: Option<&'a Path>,
}

const SIDEBAR_DEFAULT_WIDTH: f32 = 250.;
const SIDEBAR_MIN_WIDTH: f32 = 150.;
const SIDEBAR_DIVIDER_WIDTH: f32 = 6.;
const PREVIEW_MIN_WIDTH_WHILE_RESIZING: f32 = 280.;

struct SidebarResize;

impl gpui::Render for SidebarResize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size(px(0.))
    }
}

struct TextTooltip(gpui::SharedString);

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

const CHROME_BG: u32 = 0x09090b;
const PANE_BG: u32 = 0x17171c;
const CARD_BG: u32 = 0x1d1d24;
const HOVER_BG: u32 = 0x26262e;
const ACTIVE_BG: u32 = 0x2a293d;
const BORDER_COLOR: u32 = 0x2d2d36;
const TEXT_COLOR: u32 = 0xeeeef1;
const MUTED_TEXT: u32 = 0xa2a2ad;
const ACCENT: u32 = 0xa6a3f4;

const BRANCH_INSET: f32 = 24.;
const BRANCH_HEADING_HEIGHT: f32 = 44.;

struct ServerStartup {
    result: Option<StartupResult>,
    _task: Task<()>,
}

pub(crate) struct FileBrowser {
    root: PathBuf,
    directory: PathBuf,
    entries: io::Result<Vec<Entry>>,
    preview: Option<Preview>,
    file_history: Vec<PathBuf>,
    entries_scroll: UniformListScrollHandle,
    sidebar_width: gpui::Pixels,
    sidebar_visible: bool,
    graph_scroll: ScrollHandle,
    reference_client: ReferenceClient,
    server_startup: BTreeMap<&'static str, ServerStartup>,
    expanded_symbols: HashSet<usize>,
    expanded_groups: HashSet<BranchGroupKey>,
    graph_pages: HashMap<GraphPageKey, usize>,
    dependency_lookups: HashMap<usize, DependencyLookup>,
    reference_task: Option<Task<()>>,
}

impl FileBrowser {
    pub(crate) fn new(root: PathBuf, cx: &mut Context<Self>) -> Self {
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
            directory: root.clone(),
            entries,
            root,
            preview: None,
            file_history: Vec::new(),
            entries_scroll: UniformListScrollHandle::new(),
            sidebar_width: px(SIDEBAR_DEFAULT_WIDTH),
            sidebar_visible: true,
            graph_scroll: ScrollHandle::new(),
            reference_client,
            server_startup: BTreeMap::new(),
            expanded_symbols: HashSet::new(),
            expanded_groups: HashSet::new(),
            graph_pages: HashMap::new(),
            dependency_lookups: HashMap::new(),
            reference_task: None,
        };
        for startup in startups {
            browser.track_startup(startup, cx);
        }
        browser
    }

    fn track_startup(&mut self, (name, startup): Startup, cx: &mut Context<Self>) {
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

    fn open_directory(&mut self, directory: PathBuf, cx: &mut Context<Self>) {
        self.show_directory_entries(directory);
        self.preview = None;
        self.clear_references();
        cx.notify();
    }

    fn show_directory_entries(&mut self, directory: PathBuf) {
        self.entries = read_entries(&directory);
        self.directory = directory;
        self.entries_scroll = UniformListScrollHandle::new();
    }

    fn open_entry(&mut self, index: usize, cx: &mut Context<Self>) {
        let Ok(entries) = &self.entries else { return };
        let Some(entry) = entries.get(index) else {
            return;
        };
        if entry.is_dir {
            self.open_directory(entry.path.clone(), cx);
        } else {
            self.open_file(entry.path.clone(), cx);
        }
    }

    fn open_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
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
        if let Some(directory) = path
            .parent()
            .filter(|&directory| directory != self.directory.as_path())
        {
            self.show_directory_entries(directory.to_path_buf());
        }
        if let Ok(entries) = &self.entries
            && let Some(index) = entries.iter().position(|entry| entry.path == path)
        {
            self.entries_scroll
                .scroll_to_item(index, gpui::ScrollStrategy::Nearest);
        }
        let document = load_symbols(&path);
        self.clear_references();
        if let Ok(document) = &document {
            let target = ReferenceTarget::for_document(path.clone(), document);
            let (result, startup) =
                self.reference_client
                    .lookup(&self.root, target, cx.background_executor());
            if let Some(startup) = startup {
                self.track_startup(startup, cx);
            }
            self.reference_task = Some(cx.spawn(async move |this, cx| {
                let result = result.await.unwrap_or_else(|_| {
                    Err("The language server disconnected. Reopen the file to retry.".into())
                });
                let _ = this.update(cx, |this, cx| {
                    if let Some(preview) = &mut this.preview {
                        let sole_symbol = match result.as_deref() {
                            Ok([symbol]) => Some(symbol.index),
                            _ => None,
                        };
                        preview.referenced_symbols = Some(result);
                        if let Some(index) = sole_symbol {
                            this.expand_symbol(index, cx);
                        }
                        cx.notify();
                    }
                });
            }));
        }
        self.preview = Some(Preview {
            path,
            document,
            referenced_symbols: None,
        });
        cx.notify();
    }

    fn clear_references(&mut self) {
        self.reference_task = None;
        self.expanded_symbols.clear();
        self.expanded_groups.clear();
        self.graph_pages.clear();
        self.dependency_lookups.clear();
        self.graph_scroll = ScrollHandle::new();
    }

    fn toggle_symbol(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.expanded_symbols.remove(&index) {
            if self
                .dependency_lookups
                .get(&index)
                .is_some_and(|lookup| !matches!(lookup.result, Some(Ok(_))))
            {
                self.dependency_lookups.remove(&index);
            }
        } else {
            self.expand_symbol(index, cx);
        }
        cx.notify();
    }

    fn expand_symbol(&mut self, index: usize, cx: &mut Context<Self>) {
        self.expanded_symbols.insert(index);
        if !self.dependency_lookups.contains_key(&index) {
            self.load_dependencies(index, cx);
        }
    }

    fn load_dependencies(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(preview) = &self.preview else { return };
        let Ok(document) = &preview.document else {
            return;
        };
        let Some(anchor) = document
            .symbols
            .items
            .get(index)
            .and_then(|symbol| symbol.reference_position)
        else {
            return;
        };
        let target = ReferenceTarget::for_document(preview.path.clone(), document);
        let (result, startup) = self.reference_client.dependencies(
            &self.root,
            target,
            anchor,
            cx.background_executor(),
        );
        if let Some(startup) = startup {
            self.track_startup(startup, cx);
        }
        let task = cx.spawn(async move |this, cx| {
            let result = result.await.unwrap_or_else(|_| {
                Err("The language server disconnected. Reopen the node to retry.".into())
            });
            let _ = this.update(cx, |this, cx| {
                if let Some(lookup) = this.dependency_lookups.get_mut(&index) {
                    lookup.result = Some(result);
                    cx.notify();
                }
            });
        });
        self.dependency_lookups.insert(
            index,
            DependencyLookup {
                result: None,
                _task: task,
            },
        );
    }

    fn render_entry(&self, index: usize, entry: &Entry, cx: &Context<Self>) -> Stateful<Div> {
        let selected = self.preview.as_ref().is_some_and(|p| p.path == entry.path);
        let name = entry.name.to_string_lossy();
        let label = if entry.is_dir {
            format!("▸  {name}")
        } else {
            name.into_owned()
        };
        div()
            .id(index)
            .w_full()
            .h(px(26.))
            .px_3()
            .flex()
            .items_center()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |row| row.bg(rgb(ACTIVE_BG)))
            .hover(|row| row.bg(rgb(if selected { ACTIVE_BG } else { HOVER_BG })))
            .on_click(cx.listener(move |this, _, _, cx| this.open_entry(index, cx)))
            .child(
                div()
                    .min_w_0()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(Self::ellipsized_text("entry-name", label)),
            )
    }

    fn render_browser(&self, width: gpui::Pixels, cx: &Context<Self>) -> impl IntoElement {
        let parent = self
            .directory
            .parent()
            .filter(|_| self.directory != self.root);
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
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(BORDER_COLOR))
                    .text_xs()
                    .text_color(rgb(MUTED_TEXT))
                    .whitespace_nowrap()
                    .text_ellipsis_start()
                    .overflow_hidden()
                    .child(Self::ellipsized_text(
                        "directory-path",
                        self.directory.display().to_string(),
                    )),
            )
            .children(parent.map(|parent| {
                let parent = parent.to_path_buf();
                div()
                    .id("parent-directory")
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(HOVER_BG)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_directory(parent.clone(), cx);
                    }))
                    .child("↑  Parent folder")
            }))
            .child(match &self.entries {
                Ok(entries) if !entries.is_empty() => uniform_list(
                    "directory-entries",
                    entries.len(),
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        let Ok(entries) = &this.entries else {
                            return Vec::new();
                        };
                        range
                            .filter_map(|index| {
                                entries
                                    .get(index)
                                    .map(|entry| this.render_entry(index, entry, cx))
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .flex_1()
                .min_h_0()
                .track_scroll(&self.entries_scroll)
                .into_any_element(),
                Ok(_) => div()
                    .p_3()
                    .text_color(rgb(MUTED_TEXT))
                    .child("Empty folder")
                    .into_any_element(),
                Err(error) => div()
                    .p_3()
                    .child(format!("Can't open folder: {error}"))
                    .into_any_element(),
            })
    }

    fn sidebar_width_limit(window_width: gpui::Pixels) -> gpui::Pixels {
        (window_width - px(PREVIEW_MIN_WIDTH_WHILE_RESIZING + SIDEBAR_DIVIDER_WIDTH))
            .max(px(SIDEBAR_MIN_WIDTH))
    }

    fn render_sidebar_divider() -> impl IntoElement {
        div()
            .id("sidebar-divider")
            .w(px(SIDEBAR_DIVIDER_WIDTH))
            .flex_shrink_0()
            .h_full()
            .cursor_col_resize()
            .on_drag(SidebarResize, |_, _, _, cx| cx.new(|_| SidebarResize))
    }

    fn render_symbol_node(
        &self,
        symbol: &DeclaredSymbol,
        row: &ReferencedSymbol,
        cx: &Context<Self>,
    ) -> Div {
        let index = row.index;
        let expanded = self.expanded_symbols.contains(&index);
        let count = row
            .groups
            .iter()
            .map(|group| group.nodes.len())
            .sum::<usize>();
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
                            .child(Self::ellipsized_text("symbol-name", symbol.name.clone())),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(rgb(ACCENT))
                            .child(format!("{count} {}", if expanded { "▴" } else { "▾" })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED_TEXT))
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(Self::ellipsized_text(
                        "symbol-detail",
                        format!("{} · {} · line {}", symbol.kind, symbol.scope, symbol.line),
                    )),
            );
        let column = || div().flex_1().min_w_0();
        div()
            .flex()
            .items_start()
            .child(column().when(expanded, |column| {
                column.child(self.render_reference_groups(index, &row.groups, cx))
            }))
            .child(column().child(card))
            .child(column().when(expanded, |column| {
                column.child(self.render_dependencies(index, cx))
            }))
    }

    fn render_dependencies(&self, index: usize, cx: &Context<Self>) -> Div {
        let status = self
            .dependency_lookups
            .get(&index)
            .and_then(|lookup| lookup.result.as_ref());
        let message = match status {
            None => {
                return div().child(
                    div()
                        .id(("dependency-loading", index))
                        .pl(px(BRANCH_INSET + 8.))
                        .py_1()
                        .text_xs()
                        .text_color(rgb(MUTED_TEXT))
                        .child(Self::status_item(
                            "dependency-loading-label",
                            "Checking dependencies…",
                            Some("dependency-loading-spinner"),
                        )),
                );
            }
            Some(Err(error)) => format!("Can't check dependencies: {error}"),
            Some(Ok(groups)) if groups.is_empty() => "No workspace dependencies".into(),
            Some(Ok(groups)) => return self.render_dependency_groups(index, groups, cx),
        };
        Self::branch_label(message).pl(px(BRANCH_INSET + 8.))
    }

    fn branch_label(label: impl Into<gpui::SharedString>) -> Div {
        div()
            .px_2()
            .py_1()
            .text_xs()
            .text_color(rgb(MUTED_TEXT))
            .child(label.into())
    }

    fn render_reference_groups(
        &self,
        symbol: usize,
        groups: &[ReferenceGroup],
        cx: &Context<Self>,
    ) -> Div {
        let key = GraphPageKey::Groups(symbol, BranchDirection::Incoming);
        let page = self.graph_page(key, groups.len());
        let start = page.range.start;
        let end = page.range.end;
        div()
            .flex()
            .flex_col()
            .children(
                groups[page.range.clone()]
                    .iter()
                    .enumerate()
                    .map(|(offset, group)| {
                        let index = start + offset;
                        let location = match &group.parent {
                            ReferenceOwner::Named { line, .. } => {
                                format!("{}:{line}", group.path.display())
                            }
                            _ => group.path.display().to_string(),
                        };
                        let count = group
                            .nodes
                            .iter()
                            .find(|node| node.owner == group.parent)
                            .map_or(0, |node| node.sites.len());
                        let nodes = group.nodes.iter().filter_map(|node| match &node.owner {
                            ReferenceOwner::Named { name, line, .. }
                                if node.owner != group.parent =>
                            {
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
                                    self.render_file_link(
                                        label.pl_4().pr_2().py_1(),
                                        &group.path,
                                        cx,
                                    )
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
                    }),
            )
            .when(page.count > 1, |groups| {
                groups.child(self.render_graph_pager(key, &page, cx))
            })
    }

    fn render_dependency_groups(
        &self,
        symbol: usize,
        groups: &[DependencyGroup],
        cx: &Context<Self>,
    ) -> Div {
        let key = GraphPageKey::Groups(symbol, BranchDirection::Outgoing);
        let page = self.graph_page(key, groups.len());
        let start = page.range.start;
        let end = page.range.end;
        div()
            .flex()
            .flex_col()
            .children(
                groups[page.range.clone()]
                    .iter()
                    .enumerate()
                    .map(|(offset, group)| {
                        let index = start + offset;
                        let detail = match &group.caller {
                            ReferenceOwner::Named { line, .. } => format!("Line {line}"),
                            _ => "Calling scope".into(),
                        };
                        let rows = |range: Range<usize>| {
                            group.dependencies[range]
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
                                label: Self::render_reference_label(
                                    Self::owner_name(&group.caller),
                                    0,
                                ),
                                detail,
                                path: None,
                            },
                            (group.dependencies.len(), rows),
                            Self::render_branch_edge(
                                BranchDirection::Outgoing,
                                index == start,
                                index + 1 == end,
                            ),
                            cx,
                        )
                    }),
            )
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
        let expanded = expandable && self.expanded_groups.contains(&key);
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
                    if !this.expanded_groups.remove(&key) {
                        this.expanded_groups.insert(key);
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
        GraphPage::new(self.graph_pages.get(&key).copied().unwrap_or(0), total)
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
                            this.graph_pages.insert(key, index);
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
            .child(Self::ellipsized_text("branch-detail", detail))
    }

    fn ellipsized_text(
        id: &'static str,
        full_text: impl Into<gpui::SharedString>,
    ) -> gpui::InteractiveText {
        let full_text = full_text.into();
        let text = gpui::StyledText::new(full_text.clone());
        let layout = text.layout().clone();
        gpui::InteractiveText::new(id, text).tooltip(move |_, _, cx| {
            // Compare against the actual layout, which includes any ellipsis GPUI added.
            (layout.text() != &*full_text)
                .then(|| cx.new(|_| TextTooltip(full_text.clone())).into())
        })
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
                    .child(Self::ellipsized_text("reference-label", name.to_owned())),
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

    fn render_symbols(
        &self,
        preview: &Preview,
        document: &SymbolDocument,
        cx: &Context<Self>,
    ) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .px_4()
            .pb_3()
            .when(document.symbols.unresolved_reexports, |panel| {
                panel.child(
                    div()
                        .pt_1()
                        .text_xs()
                        .text_color(rgb(MUTED_TEXT))
                        .child("Wildcard re-exports not resolved"),
                )
            })
            .child(match &preview.referenced_symbols {
                None => Self::status_item(
                    "reference-loading-label",
                    "Checking references…",
                    Some("reference-loading-spinner"),
                )
                .pt_1()
                .text_color(rgb(MUTED_TEXT))
                .into_any_element(),
                Some(Err(error)) => div()
                    .pt_1()
                    .child(format!("Can't check references: {error}"))
                    .into_any_element(),
                Some(Ok(rows)) if rows.is_empty() => div()
                    .pt_1()
                    .child("No symbols have workspace references.")
                    .into_any_element(),
                Some(Ok(rows)) => div()
                    .id("reference-graph")
                    .mt_2()
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .track_scroll(&self.graph_scroll)
                    .child(
                        div()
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
                                            .child(Self::branch_label("References")),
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
                            .children(rows.iter().filter_map(|row| {
                                let symbol = document.symbols.items.get(row.index)?;
                                Some(self.render_symbol_node(symbol, row, cx))
                            })),
                    )
                    .into_any_element(),
            })
    }

    fn render_status_bar(&self, cx: &Context<Self>) -> Div {
        let checking_references = self.preview.as_ref().is_some_and(|preview| {
            preview.document.is_ok() && preview.referenced_symbols.is_none()
        });
        let checking_dependencies = self
            .dependency_lookups
            .values()
            .any(|lookup| lookup.result.is_none());
        let activity = if checking_references {
            "Checking workspace references…"
        } else if checking_dependencies {
            "Checking workspace dependencies…"
        } else {
            "Idle"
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
                Self::status_item(
                    "activity-status",
                    activity,
                    (checking_references || checking_dependencies).then_some("activity-spinner"),
                )
                .flex_1(),
            )
            .child(
                Self::status_item(
                    "lsp-status",
                    format!("LSP: {lsp_status}"),
                    starting.then_some("startup-spinner"),
                )
                .max_w(relative(0.7)),
            )
    }

    fn render_sidebar_toggle(&self, cx: &Context<Self>) -> Stateful<Div> {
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

    fn status_item(
        id: &'static str,
        label: impl Into<gpui::SharedString>,
        spinner: Option<&'static str>,
    ) -> Div {
        div()
            .flex()
            .items_center()
            .min_w_0()
            .gap_2()
            .when_some(spinner, |item, id| item.child(Self::render_spinner(id)))
            .child(
                div()
                    .min_w_0()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(Self::ellipsized_text(id, label)),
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

    fn render_preview(&self, cx: &Context<Self>) -> impl IntoElement {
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
                    .min_w_0()
                    .text_base()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(Self::ellipsized_text("preview-filename", title)),
            )
    }
}

impl Render for FileBrowser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sidebar_width = self
            .sidebar_width
            .min(Self::sidebar_width_limit(window.viewport_size().width));
        div()
            .id("workspace")
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(CHROME_BG))
            .text_color(rgb(TEXT_COLOR))
            .text_sm()
            .on_drag_move(
                cx.listener(|this, event: &gpui::DragMoveEvent<SidebarResize>, _, cx| {
                    let width = (event.event.position.x
                        - event.bounds.origin.x
                        - px(SIDEBAR_DIVIDER_WIDTH / 2.))
                    .max(px(SIDEBAR_MIN_WIDTH))
                    .min(Self::sidebar_width_limit(event.bounds.size.width));
                    if this.sidebar_visible && this.sidebar_width != width {
                        this.sidebar_width = width;
                        cx.notify();
                    }
                }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(self.sidebar_visible, |layout| {
                        layout
                            .child(self.render_browser(sidebar_width, cx))
                            .child(Self::render_sidebar_divider())
                    })
                    .child(self.render_preview(cx)),
            )
            .child(self.render_status_bar(cx))
    }
}
