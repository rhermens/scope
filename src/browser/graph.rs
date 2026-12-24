mod branches;
mod local_edges;
mod view;

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
};

use gpui::{Context, ScrollHandle, Task, Window};

use crate::{
    references::{
        Dependency, DependencyGroup, DependencyResult, ReferenceClient, ReferenceGroup,
        ReferenceResult, ReferenceTarget, ReferencedSymbol,
    },
    syntax::ReferenceOwner,
};

use super::{FileBrowser, file_index::FileIndex};

const BRANCH_INSET: f32 = 24.;
const BRANCH_HEADING_HEIGHT: f32 = 44.;

pub(super) struct GraphState {
    scroll: ScrollHandle,
    ignore_filter: GraphIgnoreFilter,
    reference_client: ReferenceClient,
    expanded_symbols: HashSet<usize>,
    expanded_groups: HashSet<BranchGroupKey>,
    pages: HashMap<GraphPageKey, usize>,
    dependency_lookups: HashMap<usize, DependencyLookup>,
    reference_task: Option<Task<()>>,
}

impl GraphState {
    pub(super) fn new(reference_client: ReferenceClient) -> Self {
        Self {
            scroll: ScrollHandle::new(),
            ignore_filter: GraphIgnoreFilter::Off,
            reference_client,
            expanded_symbols: HashSet::new(),
            expanded_groups: HashSet::new(),
            pages: HashMap::new(),
            dependency_lookups: HashMap::new(),
            reference_task: None,
        }
    }
}

pub(super) enum ReferenceLookup {
    Pending,
    Scheduled,
    Checking,
    Complete(ReferenceResult),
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

enum GraphIgnoreFilter {
    Off,
    Loading { _task: Task<()> },
    On(HashSet<PathBuf>),
}

impl GraphIgnoreFilter {
    fn includes(&self, path: &Path) -> bool {
        match self {
            Self::Off | Self::Loading { .. } => true,
            Self::On(paths) => paths.contains(path),
        }
    }

    fn reference_groups<'a>(
        &'a self,
        row: &'a ReferencedSymbol,
    ) -> impl Iterator<Item = &'a ReferenceGroup> {
        row.groups
            .iter()
            .filter(move |group| self.includes(&group.path))
    }

    fn dependency_groups<'a>(
        &'a self,
        groups: &'a [DependencyGroup],
    ) -> impl Iterator<Item = (&'a ReferenceOwner, Vec<&'a Dependency>)> {
        groups.iter().filter_map(move |group| {
            let dependencies: Vec<_> = group
                .dependencies
                .iter()
                .filter(|dependency| self.includes(&dependency.path))
                .collect();
            (!dependencies.is_empty()).then_some((&group.caller, dependencies))
        })
    }
}

impl FileBrowser {
    pub(super) fn schedule_graph_lookup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(preview) = &mut self.preview
            && matches!(preview.references, ReferenceLookup::Pending)
        {
            // Paint the symbol list before starting either lookup.
            preview.references = ReferenceLookup::Scheduled;
            cx.on_next_frame(window, |this, _, cx| this.start_graph_lookup(cx));
        }
    }

    fn start_graph_lookup(&mut self, cx: &mut Context<Self>) {
        let Some(preview) = &mut self.preview else {
            return;
        };
        if !matches!(preview.references, ReferenceLookup::Scheduled) {
            return;
        }
        let Ok(document) = &preview.document else {
            return;
        };
        preview.references = ReferenceLookup::Checking;
        let target = ReferenceTarget::for_document(preview.path.clone(), document);
        let lookup =
            self.graph
                .reference_client
                .lookup_graph(&self.root, target, cx.background_executor());
        if let Some(startup) = lookup.startup {
            self.track_startup(startup, cx);
        }
        for (index, result) in lookup.dependencies {
            self.watch_dependencies(index, result, cx);
        }
        let references = lookup.references;
        self.graph.reference_task = Some(cx.spawn(async move |this, cx| {
            let result = references.await.unwrap_or_else(|_| {
                Err("The language server disconnected. Reopen the file to retry.".into())
            });
            let _ = this.update(cx, |this, cx| {
                if let Some(preview) = &mut this.preview {
                    let sole_symbol = match result.as_deref() {
                        Ok([symbol]) => Some(symbol.index),
                        _ => None,
                    };
                    preview.references = ReferenceLookup::Complete(result);
                    if let Some(index) =
                        sole_symbol.filter(|_| this.graph.expanded_symbols.is_empty())
                    {
                        this.expand_symbol(index, cx);
                    }
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn toggle_graph_ignore_filter(&mut self, cx: &mut Context<Self>) {
        if matches!(self.graph.ignore_filter, GraphIgnoreFilter::Off) {
            self.enable_graph_ignore_filter(cx);
        } else {
            self.graph.ignore_filter = GraphIgnoreFilter::Off;
            self.graph.expanded_groups.clear();
            self.graph.pages.clear();
        }
        cx.notify();
    }

    pub(super) fn enable_graph_ignore_filter(&mut self, cx: &mut Context<Self>) {
        let root = self.root.clone();
        let load = cx
            .background_executor()
            .spawn(async move { FileIndex::visible_paths(&root).collect::<HashSet<_>>() });
        let task = cx.spawn(async move |this, cx| {
            let paths = load.await;
            let _ = this.update(cx, |this, cx| {
                this.graph.ignore_filter = GraphIgnoreFilter::On(paths);
                this.graph.expanded_groups.clear();
                this.graph.pages.clear();
                cx.notify();
            });
        });
        self.graph.ignore_filter = GraphIgnoreFilter::Loading { _task: task };
    }

    pub(super) fn clear_references(&mut self) {
        self.graph.reference_task = None;
        self.graph.expanded_symbols.clear();
        self.graph.expanded_groups.clear();
        self.graph.pages.clear();
        self.graph.dependency_lookups.clear();
        self.graph.scroll = ScrollHandle::new();
    }

    fn toggle_symbol(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.graph.expanded_symbols.remove(&index) {
            if self
                .graph
                .dependency_lookups
                .get(&index)
                .is_some_and(|lookup| matches!(lookup.result, Some(Err(_))))
            {
                self.graph.dependency_lookups.remove(&index);
            }
        } else {
            self.expand_symbol(index, cx);
        }
        cx.notify();
    }

    fn expand_symbol(&mut self, index: usize, cx: &mut Context<Self>) {
        self.graph.expanded_symbols.insert(index);
        if !self.graph.dependency_lookups.contains_key(&index)
            && self.preview.as_ref().is_some_and(|preview| {
                matches!(
                    preview.references,
                    ReferenceLookup::Checking | ReferenceLookup::Complete(_)
                )
            })
        {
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
        let (result, startup) = self.graph.reference_client.dependencies(
            &self.root,
            target,
            anchor,
            cx.background_executor(),
        );
        if let Some(startup) = startup {
            self.track_startup(startup, cx);
        }
        self.watch_dependencies(index, result, cx);
    }

    fn watch_dependencies(
        &mut self,
        index: usize,
        result: futures::channel::oneshot::Receiver<DependencyResult>,
        cx: &mut Context<Self>,
    ) {
        let task = cx.spawn(async move |this, cx| {
            let result = result.await.unwrap_or_else(|_| {
                Err("The language server disconnected. Reopen the node to retry.".into())
            });
            let _ = this.update(cx, |this, cx| {
                if let Some(lookup) = this.graph.dependency_lookups.get_mut(&index) {
                    lookup.result = Some(result);
                    cx.notify();
                }
            });
        });
        self.graph.dependency_lookups.insert(
            index,
            DependencyLookup {
                result: None,
                _task: task,
            },
        );
    }

    pub(super) fn checking_dependencies(&self) -> bool {
        self.graph
            .dependency_lookups
            .values()
            .any(|lookup| lookup.result.is_none())
    }

    pub(super) fn checking_references(&self) -> bool {
        self.preview
            .as_ref()
            .is_some_and(|preview| matches!(preview.references, ReferenceLookup::Checking))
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

#[cfg(test)]
mod ignore_filter_tests {
    use std::{fs, io};

    use super::*;

    #[test]
    fn graph_ignore_filter_hides_references_and_dependency_targets() -> io::Result<()> {
        use crate::references::Dependency;

        let project = tempfile::tempdir()?;
        let root = project.path();
        fs::create_dir(root.join("src"))?;
        fs::write(root.join(".gitignore"), "*.log\n")?;
        fs::write(root.join("src/.ignore"), "*.rs\n!keep.rs\n")?;
        let visible = Path::new("src/keep.rs");
        let ignored = Path::new("src/generated.rs");
        let log = Path::new("debug.log");
        for path in [visible, ignored, log] {
            fs::write(root.join(path), "")?;
        }

        let reference = |path: &Path| ReferenceGroup {
            path: path.into(),
            parent: ReferenceOwner::Module,
            nodes: Vec::new(),
        };
        let row = ReferencedSymbol {
            index: 0,
            groups: vec![reference(visible), reference(ignored)],
        };
        let dependency = |path: &Path| Dependency {
            path: path.into(),
            owner: ReferenceOwner::Module,
            exported_parent: None,
            line: 1,
        };
        let groups = [
            DependencyGroup {
                caller: ReferenceOwner::Module,
                dependencies: vec![dependency(ignored), dependency(visible)],
            },
            DependencyGroup {
                caller: ReferenceOwner::Unknown,
                dependencies: vec![dependency(log)],
            },
        ];

        let filter = GraphIgnoreFilter::On(FileIndex::visible_paths(root).collect());
        let refs: Vec<_> = filter
            .reference_groups(&row)
            .map(|group| group.path.as_path())
            .collect();
        assert_eq!(refs, [visible]);

        let deps: Vec<_> = filter.dependency_groups(&groups).collect();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].1.len(), 1);
        assert_eq!(deps[0].1[0].path.as_path(), visible);

        let off = GraphIgnoreFilter::Off;
        assert_eq!(off.reference_groups(&row).count(), 2);
        let deps: Vec<_> = off.dependency_groups(&groups).collect();
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].1.len(), 2);
        Ok(())
    }
}
