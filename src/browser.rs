use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    fs, io,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use async_io::Timer;
use gpui::{
    Animation, AnimationExt, Context, Div, PathBuilder, ScrollHandle, Stateful, Task,
    UniformListScrollHandle, Window, canvas, div, point, prelude::*, px, relative, rgb,
    uniform_list,
};

use crate::{
    github::{PullRequest, PullRequestLookup},
    references::{
        Dependency, DependencyGroup, DependencyResult, ReferenceClient, ReferenceGroup,
        ReferenceNode, ReferenceResult, ReferenceTarget, ReferencedSymbol, Startup, StartupResult,
    },
    symbols::DeclaredSymbol,
    syntax::{ReferenceOwner, SymbolDocument, load_symbols},
};

#[derive(Clone)]
struct Entry {
    name: OsString,
    path: PathBuf,
    is_dir: bool,
}

enum ExplorerRow {
    Entry { entry: Entry, depth: usize },
    Notice { message: String, depth: usize },
}

struct PrFileFilter {
    files: HashSet<PathBuf>,
    folders: HashSet<PathBuf>,
}

impl PrFileFilter {
    fn new(root: &Path, prefix: &Path, filenames: Vec<String>) -> Self {
        let mut files = HashSet::new();
        let mut folders = HashSet::new();
        for filename in filenames {
            let path = Path::new(&filename);
            if !path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
            {
                continue;
            }
            let Ok(relative) = path.strip_prefix(prefix) else {
                continue;
            };
            let local = root.join(relative);
            if !local.is_file() {
                continue;
            }
            folders.extend(
                local
                    .ancestors()
                    .skip(1)
                    .take_while(|&folder| folder != root)
                    .map(Path::to_path_buf),
            );
            files.insert(local);
        }
        Self { files, folders }
    }

    fn includes(&self, entry: &Entry) -> bool {
        if entry.is_dir {
            self.folders.contains(&entry.path)
        } else {
            self.files.contains(&entry.path)
        }
    }
}

struct FileTree {
    root_entries: io::Result<Vec<Entry>>,
    expanded: HashMap<PathBuf, io::Result<Vec<Entry>>>,
    rows: Vec<ExplorerRow>,
    pr_filter: Option<PrFileFilter>,
}

impl FileTree {
    fn new(root_entries: io::Result<Vec<Entry>>) -> Self {
        let mut tree = Self {
            root_entries,
            expanded: HashMap::new(),
            rows: Vec::new(),
            pr_filter: None,
        };
        tree.rebuild();
        tree
    }

    fn toggle_folder(&mut self, folder: PathBuf) {
        if self.expanded.remove(&folder).is_none() {
            let entries = read_entries(&folder);
            self.expanded.insert(folder, entries);
        }
        self.rebuild();
    }

    fn reveal(&mut self, root: &Path, path: &Path) -> Option<usize> {
        if self
            .pr_filter
            .as_ref()
            .is_some_and(|filter| !filter.files.contains(path))
        {
            return None;
        }
        let parent = path.parent().filter(|parent| parent.starts_with(root))?;
        let folders: Vec<_> = parent
            .ancestors()
            .take_while(|&folder| folder != root)
            .collect();
        let mut changed = false;
        for folder in folders.into_iter().rev() {
            self.expanded
                .entry(folder.to_path_buf())
                .or_insert_with(|| {
                    changed = true;
                    read_entries(folder)
                });
        }
        if changed {
            self.rebuild();
        }
        self.rows
            .iter()
            .position(|row| matches!(row, ExplorerRow::Entry { entry, .. } if entry.path == path))
    }

    fn set_pr_filter(&mut self, root: &Path, filter: Option<PrFileFilter>) {
        if let Some(filter) = &filter {
            self.root_entries = read_entries(root);
            for (path, entries) in &mut self.expanded {
                if filter.folders.contains(path) {
                    *entries = read_entries(path);
                }
            }
        }
        self.pr_filter = filter;
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.rows.clear();
        Self::append_rows(
            &self.root_entries,
            &self.expanded,
            self.pr_filter.as_ref(),
            0,
            &mut self.rows,
        );
    }

    fn append_rows(
        entries: &io::Result<Vec<Entry>>,
        expanded: &HashMap<PathBuf, io::Result<Vec<Entry>>>,
        filter: Option<&PrFileFilter>,
        depth: usize,
        rows: &mut Vec<ExplorerRow>,
    ) {
        let message = match entries {
            Ok(entries) => {
                let start = rows.len();
                for entry in entries
                    .iter()
                    .filter(|entry| filter.is_none_or(|filter| filter.includes(entry)))
                {
                    rows.push(ExplorerRow::Entry {
                        entry: entry.clone(),
                        depth,
                    });
                    if entry.is_dir
                        && let Some(children) = expanded.get(&entry.path)
                    {
                        Self::append_rows(children, expanded, filter, depth + 1, rows);
                    }
                }
                if rows.len() != start {
                    return;
                }
                if filter.is_some() {
                    "No PR files here".into()
                } else {
                    "Empty folder".into()
                }
            }
            Err(error) => format!("Can't open folder: {error}"),
        };
        rows.push(ExplorerRow::Notice { message, depth });
    }
}

#[derive(Clone, Copy)]
enum ExplorerIcon {
    ChevronRight,
    ChevronDown,
    Folder,
    OpenFolder,
    File,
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

enum ReferenceLookup {
    Pending,
    Scheduled,
    Checking,
    Complete(ReferenceResult),
}

struct Preview {
    path: PathBuf,
    workspace_path: Option<PathBuf>,
    document: io::Result<SymbolDocument>,
    references: ReferenceLookup,
}

type ReferenceBranch<'a> = (&'a ReferenceGroup, Vec<&'a ReferenceNode>);
type DependencyBranch<'a> = (&'a ReferenceOwner, Vec<&'a Dependency>);
type SymbolBounds = gpui::Bounds<gpui::Pixels>;
type LocalEdge = (usize, usize);
type EdgeRoute = (LocalEdge, usize);

struct LocalGraph<'a> {
    path: Option<&'a Path>,
    symbols: HashMap<usize, usize>,
    edges: BTreeMap<LocalEdge, BranchDirection>,
    bounds: Rc<RefCell<HashMap<usize, SymbolBounds>>>,
}

impl<'a> LocalGraph<'a> {
    fn new(path: Option<&'a Path>, symbols: &[DeclaredSymbol]) -> Self {
        Self {
            path,
            symbols: symbols
                .iter()
                .enumerate()
                .map(|(index, symbol)| (symbol.offset, index))
                .collect(),
            edges: BTreeMap::new(),
            bounds: Rc::default(),
        }
    }

    fn target(
        &self,
        path: &Path,
        owner: &ReferenceOwner,
        parent: Option<&ReferenceOwner>,
    ) -> Option<usize> {
        if self.path != Some(path) {
            return None;
        }
        let node = |owner: &ReferenceOwner| match owner {
            ReferenceOwner::Named { offset, .. } => self.symbols.get(offset).copied(),
            _ => None,
        };
        node(owner).or_else(|| parent.and_then(node))
    }

    fn reference_branches<'g>(
        &mut self,
        symbol: usize,
        groups: &[&'g ReferenceGroup],
    ) -> Vec<ReferenceBranch<'g>> {
        groups
            .iter()
            .filter_map(|&group| {
                let nodes: Vec<_> = group
                    .nodes
                    .iter()
                    .filter(|node| {
                        let Some(from) = self.target(&group.path, &node.owner, Some(&group.parent))
                        else {
                            return true;
                        };
                        self.edges
                            .entry((from, symbol))
                            .or_insert(BranchDirection::Incoming);
                        false
                    })
                    .collect();
                (!nodes.is_empty()).then_some((group, nodes))
            })
            .collect()
    }

    fn dependency_branches<'g>(
        &mut self,
        symbol: usize,
        groups: Vec<DependencyBranch<'g>>,
    ) -> Vec<DependencyBranch<'g>> {
        groups
            .into_iter()
            .filter_map(|(caller, mut dependencies)| {
                dependencies.retain(|dependency| {
                    let Some(to) = self.target(
                        &dependency.path,
                        &dependency.owner,
                        dependency.exported_parent.as_ref(),
                    ) else {
                        return true;
                    };
                    // Both lookups can report the same directed edge.
                    self.edges.insert((symbol, to), BranchDirection::Outgoing);
                    false
                });
                (!dependencies.is_empty()).then_some((caller, dependencies))
            })
            .collect()
    }

    fn anchor(&self, index: usize) -> gpui::AnyElement {
        let anchors = self.bounds.clone();
        canvas(
            move |bounds, _, _| {
                anchors.borrow_mut().insert(index, bounds);
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }

    fn routes(&self, direction: BranchDirection) -> (usize, Vec<EdgeRoute>) {
        let mut edges: Vec<_> = self
            .edges
            .iter()
            .filter_map(|(&edge, &side)| (direction == side).then_some(edge))
            .collect();
        edges.sort_unstable_by_key(|&(from, to)| (from.min(to), from.max(to)));
        let mut lane_ends = Vec::new();
        let routes = edges
            .into_iter()
            .map(|(from, to)| {
                let start = from.min(to);
                let end = from.max(to);
                let lane =
                    if let Some(lane) = lane_ends.iter().position(|&previous| previous < start) {
                        lane_ends[lane] = end;
                        lane
                    } else {
                        lane_ends.push(end);
                        lane_ends.len() - 1
                    };
                ((from, to), lane)
            })
            .collect();
        (lane_ends.len(), routes)
    }

    fn overlay(self) -> gpui::AnyElement {
        let sides = [BranchDirection::Incoming, BranchDirection::Outgoing]
            .map(|direction| (direction, self.routes(direction)));
        let anchors = self.bounds;
        canvas(
            |_, _, _| {},
            move |_, (), window, _| {
                let anchors = anchors.borrow();
                for (direction, (lanes, routes)) in sides {
                    let incoming = direction == BranchDirection::Incoming;
                    let sign = if incoming { -1. } else { 1. };
                    let anchor_x = |bounds: &SymbolBounds| {
                        if incoming {
                            bounds.origin.x
                        } else {
                            bounds.origin.x + bounds.size.width
                        }
                    };
                    let anchor_y =
                        |bounds: &SymbolBounds| bounds.origin.y + bounds.size.height / 2.;
                    for ((from, to), lane) in routes {
                        let (Some(source), Some(target)) = (anchors.get(&from), anchors.get(&to))
                        else {
                            continue;
                        };
                        let start = point(
                            anchor_x(source),
                            anchor_y(source) + px(if from == to { -6. } else { 6. }),
                        );
                        let end = point(anchor_x(target), anchor_y(target) + px(6.));
                        // Keep local edges between the symbol and the existing branch trunk.
                        let offset =
                            4. + (BRANCH_INSET / 2. - 5.) * (lane + 1) as f32 / (lanes + 1) as f32;
                        let rail = start.x + px(sign * offset);
                        let mut edge = PathBuilder::stroke(px(1.25));
                        edge.move_to(start);
                        edge.line_to(point(rail, start.y));
                        edge.line_to(point(rail, end.y));
                        edge.line_to(end);
                        edge.move_to(point(end.x + px(sign * 4.), end.y - px(3.)));
                        edge.line_to(end);
                        edge.line_to(point(end.x + px(sign * 4.), end.y + px(3.)));
                        if let Ok(path) = edge.build() {
                            window.paint_path(path, rgb(LOCAL_EDGE_COLOR));
                        }
                    }
                }
            },
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }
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

#[cfg(test)]
mod local_graph_tests {
    use super::*;

    #[test]
    fn connects_matching_symbols_in_the_open_file_and_keeps_other_branches() -> io::Result<()> {
        let project = tempfile::tempdir()?;
        let path = project.path().join("lib.rs");
        fs::write(&path, "fn caller() { target(); }\npub fn target() {}\n")?;
        let document = load_symbols(&path)?;
        let symbols = &document.symbols.items;
        let owner = |index: usize| ReferenceOwner::Named {
            offset: symbols[index].offset,
            name: symbols[index].name.clone(),
            line: symbols[index].line,
        };
        let open = Path::new("lib.rs");
        let mut graph = LocalGraph::new(Some(open), symbols);
        let reference = ReferenceGroup {
            path: open.into(),
            parent: owner(0),
            nodes: vec![ReferenceNode {
                owner: ReferenceOwner::Unknown,
                sites: Vec::new(),
            }],
        };
        assert!(graph.reference_branches(1, &[&reference]).is_empty());
        assert!(matches!(
            graph.edges.get(&(0, 1)),
            Some(BranchDirection::Incoming)
        ));

        let dependency = |path: &Path, owner| Dependency {
            path: path.into(),
            line: symbols[1].line,
            owner,
            exported_parent: None,
        };
        let local = dependency(open, owner(1));
        let same_name_other_file = dependency(Path::new("other.rs"), owner(1));
        let no_matching_node = dependency(open, ReferenceOwner::Unknown);
        let branches = graph.dependency_branches(
            0,
            vec![(
                &ReferenceOwner::Module,
                vec![&local, &same_name_other_file, &no_matching_node],
            )],
        );
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].1, [&same_name_other_file, &no_matching_node]);
        assert_eq!(graph.edges.len(), 1);
        assert!(matches!(
            graph.edges.get(&(0, 1)),
            Some(BranchDirection::Outgoing)
        ));
        Ok(())
    }

    #[test]
    fn overlapping_edges_use_different_lanes() {
        let mut graph = LocalGraph::new(None, &[]);
        for edge in [(0, 3), (2, 1), (4, 5)] {
            graph.edges.insert(edge, BranchDirection::Outgoing);
        }
        let (lanes, routes) = graph.routes(BranchDirection::Outgoing);
        assert_eq!(lanes, 2);
        assert_eq!(routes, [((0, 3), 0), ((2, 1), 1), ((4, 5), 0)]);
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

gpui::actions!(scope, [OpenFilePicker]);

struct FilePicker {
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

struct FileIndex {
    paths: Vec<PathBuf>,
    labels: Vec<String>,
}

impl FileIndex {
    fn load(root: &Path) -> Self {
        Self::from_paths(Self::visible_paths(root).collect())
    }

    fn visible_paths(root: &Path) -> impl Iterator<Item = PathBuf> + '_ {
        ignore::WalkBuilder::new(root)
            .hidden(false)
            .require_git(false)
            .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git")
            .build()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
            .filter_map(move |entry| entry.path().strip_prefix(root).ok().map(Path::to_path_buf))
    }

    fn from_paths(mut paths: Vec<PathBuf>) -> Self {
        paths.sort_unstable();
        paths.dedup();

        let labels: Vec<_> = paths
            .iter()
            .map(|path| path.to_string_lossy().replace(['\n', '\r', '\t'], " "))
            .collect();
        Self { paths, labels }
    }

    fn search(&self, query: &str) -> Vec<usize> {
        let query = query.to_lowercase();
        let mut matches: Vec<_> = self
            .labels
            .iter()
            .enumerate()
            .filter_map(|(index, label)| {
                let label = label.to_lowercase();
                let mut rest = label.as_str();
                let mut start = None;
                let mut end = 0;
                for ch in query.chars() {
                    let offset = rest.find(ch)?;
                    start.get_or_insert(end + offset);
                    end += offset + ch.len_utf8();
                    rest = &label[end..];
                }
                let start = start.unwrap_or(0);
                Some((end - start, start, label.len(), index))
            })
            .collect();
        matches.sort_unstable();
        matches.into_iter().map(|(_, _, _, index)| index).collect()
    }
}

#[cfg(test)]
mod file_picker_tests {
    use super::*;

    fn fixture() -> FileIndex {
        FileIndex::from_paths(
            ["src/picker.rs", "src/path_cache.rs", "README.md"]
                .into_iter()
                .map(PathBuf::from)
                .collect(),
        )
    }

    #[test]
    fn search_ranks_compact_case_insensitive_matches_first() {
        let index = fixture();
        let paths: Vec<_> = index
            .search("PCR")
            .into_iter()
            .map(|row| index.paths[row].as_path())
            .collect();
        assert_eq!(
            paths,
            [Path::new("src/picker.rs"), Path::new("src/path_cache.rs")]
        );
        assert!(index.search("zzz").is_empty());
    }

    #[test]
    fn file_index_respects_gitignore_and_excludes_git_metadata() -> io::Result<()> {
        let project = tempfile::tempdir()?;
        let root = project.path();
        fs::write(root.join(".gitignore"), "*.log\n")?;
        fs::write(root.join("ignored.log"), "")?;
        fs::write(root.join(".visible"), "")?;
        fs::write(root.join("visible.rs"), "")?;
        fs::create_dir(root.join(".git"))?;
        fs::write(root.join(".git/config"), "")?;

        assert_eq!(
            FileIndex::load(root).paths,
            [".gitignore", ".visible", "visible.rs"].map(PathBuf::from),
        );
        Ok(())
    }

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

#[cfg(test)]
mod file_tree_tests {
    use super::*;

    fn visible_entries(root: &Path, tree: &FileTree) -> Vec<(PathBuf, usize)> {
        tree.rows
            .iter()
            .filter_map(|row| match row {
                ExplorerRow::Entry { entry, depth } => {
                    Some((entry.path.strip_prefix(root).unwrap().to_path_buf(), *depth))
                }
                ExplorerRow::Notice { .. } => None,
            })
            .collect()
    }

    #[test]
    fn folders_expand_inline_and_collapse_without_removing_siblings() -> io::Result<()> {
        let project = tempfile::tempdir()?;
        let root = project.path();
        let src = root.join("src");
        fs::create_dir(&src)?;
        fs::write(src.join("main.rs"), "")?;
        fs::write(root.join("README.md"), "")?;

        let mut tree = FileTree::new(read_entries(root));
        let top_level = vec![(PathBuf::from("src"), 0), (PathBuf::from("README.md"), 0)];
        assert_eq!(visible_entries(root, &tree), top_level);

        tree.toggle_folder(src.clone());
        assert_eq!(
            visible_entries(root, &tree),
            [
                (PathBuf::from("src"), 0),
                (PathBuf::from("src/main.rs"), 1),
                (PathBuf::from("README.md"), 0),
            ],
        );
        tree.toggle_folder(src);
        assert_eq!(visible_entries(root, &tree), top_level);
        Ok(())
    }

    #[test]
    fn revealing_a_file_expands_its_ancestors_only() -> io::Result<()> {
        let project = tempfile::tempdir()?;
        let root = project.path();
        fs::create_dir_all(root.join("src/nested"))?;
        fs::create_dir(root.join("docs"))?;
        let path = root.join("src/nested/main.rs");
        fs::write(&path, "")?;

        let mut tree = FileTree::new(read_entries(root));
        let index = tree.reveal(root, &path).expect("revealed file");
        assert!(matches!(
            &tree.rows[index],
            ExplorerRow::Entry { entry, depth: 2 } if entry.path == path
        ));
        assert!(!tree.expanded.contains_key(&root.join("docs")));
        Ok(())
    }

    #[test]
    fn pr_filter_keeps_changed_files_and_their_ancestors() -> io::Result<()> {
        let project = tempfile::tempdir()?;
        let root = project.path();
        let src = root.join("src");
        fs::create_dir(&src)?;
        fs::create_dir(root.join("docs"))?;
        fs::write(src.join("changed.rs"), "")?;
        fs::write(src.join("unchanged.rs"), "")?;
        fs::write(root.join("README.md"), "")?;

        let mut tree = FileTree::new(read_entries(root));
        tree.toggle_folder(src);
        let full = visible_entries(root, &tree);
        let filter = PrFileFilter::new(
            root,
            Path::new("workspace"),
            vec![
                "workspace/src/changed.rs".into(),
                "workspace/docs/removed.md".into(),
                "outside/README.md".into(),
                "workspace/../README.md".into(),
            ],
        );
        tree.set_pr_filter(root, Some(filter));
        assert_eq!(
            visible_entries(root, &tree),
            [
                (PathBuf::from("src"), 0),
                (PathBuf::from("src/changed.rs"), 1)
            ],
        );
        assert!(tree.reveal(root, &root.join("README.md")).is_none());
        assert_eq!(tree.reveal(root, &root.join("src/changed.rs")), Some(1));

        tree.set_pr_filter(root, None);
        assert_eq!(visible_entries(root, &tree), full);
        Ok(())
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
const LOCAL_EDGE_COLOR: u32 = 0x75cdb7;
const BRANCH_HEADING_HEIGHT: f32 = 44.;

struct ServerStartup {
    result: Option<StartupResult>,
    _task: Task<()>,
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
    ) -> impl Iterator<Item = (&'a ReferenceOwner, Vec<&'a crate::references::Dependency>)> {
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

enum PrMode {
    Off,
    Loading { _task: Task<()> },
    On,
    Unavailable(&'static str),
}

pub(crate) struct FileBrowser {
    root: PathBuf,
    file_tree: FileTree,
    pull_request: PullRequestLookup,
    pull_request_task: Option<Task<()>>,
    pr_mode: PrMode,
    _pull_request_activation: gpui::Subscription,
    preview: Option<Preview>,
    picker: Option<FilePicker>,
    workspace_focus: gpui::FocusHandle,
    file_history: Vec<PathBuf>,
    entries_scroll: UniformListScrollHandle,
    sidebar_width: gpui::Pixels,
    sidebar_visible: bool,
    graph_scroll: ScrollHandle,
    graph_ignore_filter: GraphIgnoreFilter,
    reference_client: ReferenceClient,
    server_startup: BTreeMap<&'static str, ServerStartup>,
    expanded_symbols: HashSet<usize>,
    expanded_groups: HashSet<BranchGroupKey>,
    graph_pages: HashMap<GraphPageKey, usize>,
    dependency_lookups: HashMap<usize, DependencyLookup>,
    reference_task: Option<Task<()>>,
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
        let pull_request_activation = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.refresh_pull_request(cx);
            }
        });
        let mut browser = Self {
            file_tree: FileTree::new(entries),
            pull_request: PullRequestLookup::Checking,
            pull_request_task: None,
            pr_mode: PrMode::Off,
            _pull_request_activation: pull_request_activation,
            root,
            preview: None,
            picker: None,
            workspace_focus,
            file_history: Vec::new(),
            entries_scroll: UniformListScrollHandle::new(),
            sidebar_width: px(SIDEBAR_DEFAULT_WIDTH),
            sidebar_visible: true,
            graph_scroll: ScrollHandle::new(),
            graph_ignore_filter: GraphIgnoreFilter::Off,
            reference_client,
            server_startup: BTreeMap::new(),
            expanded_symbols: HashSet::new(),
            expanded_groups: HashSet::new(),
            graph_pages: HashMap::new(),
            dependency_lookups: HashMap::new(),
            reference_task: None,
        };
        browser.enable_graph_ignore_filter(cx);
        browser.refresh_pull_request(cx);
        for startup in startups {
            browser.track_startup(startup, cx);
        }
        browser
    }

    fn refresh_pull_request(&mut self, cx: &mut Context<Self>) {
        if self.pull_request_task.is_some() {
            return;
        }
        if !matches!(self.pull_request, PullRequestLookup::Open(_)) {
            self.pull_request = PullRequestLookup::Checking;
            cx.notify();
        }
        let root = self.root.clone();
        let lookup = cx
            .background_executor()
            .spawn(async move { PullRequest::for_current_branch(&root).await });
        self.pull_request_task = Some(cx.spawn(async move |this, cx| {
            let pull_request = lookup.await;
            let _ = this.update(cx, |this, cx| {
                this.pull_request_task = None;
                this.update_pull_request(pull_request, cx);
                cx.notify();
            });
        }));
    }

    fn update_pull_request(&mut self, lookup: PullRequestLookup, cx: &mut Context<Self>) {
        let same_pr = matches!(
            (&self.pull_request, &lookup),
            (PullRequestLookup::Open(old), PullRequestLookup::Open(new)) if old.url == new.url,
        );
        let changed = matches!(
            (&self.pull_request, &lookup),
            (PullRequestLookup::Open(old), PullRequestLookup::Open(new))
                if !old.same_revision(new),
        );
        self.pull_request = lookup;
        if !same_pr && !matches!(self.pr_mode, PrMode::Off) {
            self.pr_mode = PrMode::Off;
            self.apply_pr_filter(None);
        } else if same_pr && changed && matches!(self.pr_mode, PrMode::On | PrMode::Loading { .. })
        {
            self.load_pr_filter(cx);
        }
    }

    fn toggle_pr_mode(&mut self, cx: &mut Context<Self>) {
        if matches!(self.pr_mode, PrMode::Off | PrMode::Unavailable(_)) {
            self.load_pr_filter(cx);
        } else {
            self.pr_mode = PrMode::Off;
            self.apply_pr_filter(None);
            cx.notify();
        }
    }

    fn load_pr_filter(&mut self, cx: &mut Context<Self>) {
        let PullRequestLookup::Open(pr) = &self.pull_request else {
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
                        this.pr_mode = PrMode::On;
                        this.apply_pr_filter(Some(filter));
                    }
                    Err(reason) => {
                        this.pr_mode = PrMode::Unavailable(reason);
                        this.apply_pr_filter(None);
                    }
                }
                cx.notify();
            });
        });
        self.pr_mode = PrMode::Loading { _task: task };
        cx.notify();
    }

    fn apply_pr_filter(&mut self, filter: Option<PrFileFilter>) {
        self.file_tree.set_pr_filter(&self.root, filter);
        self.entries_scroll = UniformListScrollHandle::new();
        if let Some(path) = self.preview.as_ref().map(|preview| preview.path.clone()) {
            self.reveal_file_in_tree(&path);
        }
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

    fn toggle_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.file_tree.toggle_folder(path);
        cx.notify();
    }

    fn reveal_file_in_tree(&mut self, path: &Path) {
        if let Some(index) = self.file_tree.reveal(&self.root, path) {
            self.entries_scroll
                .scroll_to_item(index, gpui::ScrollStrategy::Nearest);
        }
    }

    fn open_entry(&mut self, path: PathBuf, is_dir: bool, cx: &mut Context<Self>) {
        if is_dir {
            self.toggle_folder(path, cx);
        } else {
            self.open_file(path, cx);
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
            self.reference_client
                .lookup_graph(&self.root, target, cx.background_executor());
        if let Some(startup) = lookup.startup {
            self.track_startup(startup, cx);
        }
        for (index, result) in lookup.dependencies {
            self.watch_dependencies(index, result, cx);
        }
        let references = lookup.references;
        self.reference_task = Some(cx.spawn(async move |this, cx| {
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
                    if let Some(index) = sole_symbol.filter(|_| this.expanded_symbols.is_empty()) {
                        this.expand_symbol(index, cx);
                    }
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn toggle_graph_ignore_filter(&mut self, cx: &mut Context<Self>) {
        if matches!(self.graph_ignore_filter, GraphIgnoreFilter::Off) {
            self.enable_graph_ignore_filter(cx);
        } else {
            self.graph_ignore_filter = GraphIgnoreFilter::Off;
            self.expanded_groups.clear();
            self.graph_pages.clear();
        }
        cx.notify();
    }

    fn enable_graph_ignore_filter(&mut self, cx: &mut Context<Self>) {
        let root = self.root.clone();
        let load = cx
            .background_executor()
            .spawn(async move { FileIndex::visible_paths(&root).collect::<HashSet<_>>() });
        let task = cx.spawn(async move |this, cx| {
            let paths = load.await;
            let _ = this.update(cx, |this, cx| {
                this.graph_ignore_filter = GraphIgnoreFilter::On(paths);
                this.expanded_groups.clear();
                this.graph_pages.clear();
                cx.notify();
            });
        });
        self.graph_ignore_filter = GraphIgnoreFilter::Loading { _task: task };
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
                .is_some_and(|lookup| matches!(lookup.result, Some(Err(_))))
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
        if !self.dependency_lookups.contains_key(&index)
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
        let (result, startup) = self.reference_client.dependencies(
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

    fn render_entry(&self, index: usize, row: &ExplorerRow, cx: &Context<Self>) -> Stateful<Div> {
        let depth = match row {
            ExplorerRow::Entry { depth, .. } | ExplorerRow::Notice { depth, .. } => *depth,
        };
        let row_container = div()
            .id(index)
            .w_full()
            .h(px(26.))
            .pl(px(8. + depth as f32 * 14.))
            .pr_2()
            .flex()
            .items_center()
            .gap_1()
            .rounded_md();
        let entry = match row {
            ExplorerRow::Entry { entry, .. } => entry,
            ExplorerRow::Notice { message, .. } => {
                return row_container
                    .text_xs()
                    .text_color(rgb(MUTED_TEXT))
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(Self::ellipsized_text("folder-notice", message.clone()));
            }
        };
        let selected = self.preview.as_ref().is_some_and(|p| p.path == entry.path);
        let path = entry.path.clone();
        let is_dir = entry.is_dir;
        let name = entry.name.to_string_lossy().into_owned();
        let expanded = self.file_tree.expanded.contains_key(&entry.path);
        let icon = match (is_dir, expanded) {
            (true, true) => ExplorerIcon::OpenFolder,
            (true, false) => ExplorerIcon::Folder,
            (false, _) => ExplorerIcon::File,
        };
        row_container
            .role(gpui::Role::Button)
            .aria_label(name.clone())
            .when(is_dir, |row| row.aria_expanded(expanded))
            .cursor_pointer()
            .when(selected, |row| row.bg(rgb(ACTIVE_BG)))
            .hover(|row| row.bg(rgb(if selected { ACTIVE_BG } else { HOVER_BG })))
            .on_click(cx.listener(move |this, _, _, cx| this.open_entry(path.clone(), is_dir, cx)))
            .child(
                div()
                    .size(px(16.))
                    .flex_shrink_0()
                    .children(is_dir.then(|| {
                        Self::render_explorer_icon(if expanded {
                            ExplorerIcon::ChevronDown
                        } else {
                            ExplorerIcon::ChevronRight
                        })
                    })),
            )
            .child(Self::render_explorer_icon(icon))
            .child(
                div()
                    .min_w_0()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(Self::ellipsized_text("entry-name", name)),
            )
    }

    fn render_explorer_icon(icon: ExplorerIcon) -> impl IntoElement {
        canvas(
            |_, _, _| {},
            move |bounds, (), window, _| {
                let mut path = PathBuilder::stroke(px(1.25));
                let mut stroke = |points: &[(f32, f32)]| {
                    let (&(x, y), rest) = points.split_first().expect("Icon stroke is nonempty");
                    path.move_to(bounds.origin + point(px(x), px(y)));
                    for &(x, y) in rest {
                        path.line_to(bounds.origin + point(px(x), px(y)));
                    }
                };
                match icon {
                    ExplorerIcon::ChevronRight => stroke(&[(6., 4.), (10., 8.), (6., 12.)]),
                    ExplorerIcon::ChevronDown => stroke(&[(4., 6.), (8., 10.), (12., 6.)]),
                    ExplorerIcon::Folder => stroke(&[
                        (2., 13.),
                        (2., 4.),
                        (6., 4.),
                        (8., 6.),
                        (14., 6.),
                        (14., 13.),
                        (2., 13.),
                    ]),
                    ExplorerIcon::OpenFolder => {
                        stroke(&[
                            (2., 13.),
                            (2., 4.),
                            (6., 4.),
                            (8., 6.),
                            (13., 6.),
                            (13., 8.),
                        ]);
                        stroke(&[(2., 13.), (4., 8.), (15., 8.), (13., 13.), (2., 13.)]);
                    }
                    ExplorerIcon::File => {
                        stroke(&[
                            (4., 2.),
                            (9., 2.),
                            (13., 6.),
                            (13., 14.),
                            (4., 14.),
                            (4., 2.),
                        ]);
                        stroke(&[(9., 2.), (9., 6.), (13., 6.)]);
                    }
                }
                if let Ok(path) = path.build() {
                    let color = match icon {
                        ExplorerIcon::Folder | ExplorerIcon::OpenFolder => ACCENT,
                        _ => MUTED_TEXT,
                    };
                    window.paint_path(path, rgb(color));
                }
            },
        )
        .size(px(16.))
        .flex_shrink_0()
    }

    fn render_browser(&self, width: gpui::Pixels, cx: &Context<Self>) -> impl IntoElement {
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
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(BORDER_COLOR))
                    .text_xs()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Explorer"),
                    )
                    .child(
                        div()
                            .text_color(rgb(MUTED_TEXT))
                            .whitespace_nowrap()
                            .text_ellipsis_start()
                            .overflow_hidden()
                            .child(Self::ellipsized_text(
                                "workspace-path",
                                self.root.display().to_string(),
                            )),
                    ),
            )
            .child(
                uniform_list(
                    "explorer-entries",
                    self.file_tree.rows.len(),
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range
                            .filter_map(|index| {
                                this.file_tree
                                    .rows
                                    .get(index)
                                    .map(|row| this.render_entry(index, row, cx))
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .flex_1()
                .min_h_0()
                .track_scroll(&self.entries_scroll),
            )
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
        index: usize,
        groups: Option<&[&ReferenceGroup]>,
        graph: &mut LocalGraph<'_>,
        cx: &Context<Self>,
    ) -> Div {
        let expanded = self.expanded_symbols.contains(&index);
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
                            .child(Self::ellipsized_text("symbol-name", symbol.name.clone())),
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
                    .child(Self::ellipsized_text(
                        "symbol-detail",
                        format!("{} · {} · line {}", symbol.kind, symbol.scope, symbol.line),
                    )),
            )
            .when(
                graph.path.is_some() && !self.expanded_symbols.is_empty(),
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
                expanded && self.dependency_lookups.contains_key(&index),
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
                .child(Self::status_item(label_id, label, Some(spinner_id))),
        )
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

    fn render_dependency_groups(
        &self,
        symbol: usize,
        groups: &[DependencyGroup],
        graph: &mut LocalGraph<'_>,
        cx: &Context<Self>,
    ) -> Div {
        let visible_groups: Vec<_> = self.graph_ignore_filter.dependency_groups(groups).collect();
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
                                .map(|row| self.graph_ignore_filter.reference_groups(&rows[row]))
                                .into_iter()
                                .flatten()
                                .collect()
                        });
                        self.render_symbol_node(symbol, index, groups.as_deref(), &mut graph, cx)
                    })
                    .collect();
                let edges = (!graph.edges.is_empty()).then(|| graph.overlay());
                panel.child(
                    div()
                        .id("reference-graph")
                        .mt_2()
                        .flex_1()
                        .min_h_0()
                        .overflow_scroll()
                        .track_scroll(&self.graph_scroll)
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

    fn checking_dependencies(&self) -> bool {
        self.dependency_lookups
            .values()
            .any(|lookup| lookup.result.is_none())
    }

    fn checking_references(&self) -> bool {
        self.preview
            .as_ref()
            .is_some_and(|preview| matches!(preview.references, ReferenceLookup::Checking))
    }

    fn render_status_bar(&self, cx: &Context<Self>) -> Div {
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
            .when(
                matches!(self.pull_request, PullRequestLookup::Open(_)),
                |bar| bar.child(self.render_pr_mode(cx)),
            )
            .child(Self::status_item("activity-status", activity, None).flex_1())
            .child(
                Self::status_item(
                    "lsp-status",
                    format!("LSP: {lsp_status}"),
                    starting.then_some("startup-spinner"),
                )
                .max_w(relative(0.7)),
            )
    }

    fn render_pr_mode(&self, cx: &Context<Self>) -> Stateful<Div> {
        let (label, detail, active) = match self.pr_mode {
            PrMode::Off => (
                "PR mode",
                "Show only files changed in this pull request.",
                false,
            ),
            PrMode::Loading { .. } => ("PR mode…", "Loading changed files. Click to cancel.", true),
            PrMode::On => ("PR mode", "PR mode is on. Click to show all files.", true),
            PrMode::Unavailable(reason) => ("PR mode: Retry", reason, false),
        };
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
            .child(label)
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
                    .child(Self::ellipsized_text(
                        "pull-request-title",
                        pr.title.clone(),
                    )),
            )
    }

    fn render_pull_request_status(&self, cx: &Context<Self>) -> Option<Stateful<Div>> {
        let (label, detail) = match &self.pull_request {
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
        let retry = self.pull_request_task.is_none();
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

    fn open_file_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    fn render_file_picker(&self, picker: &FilePicker, cx: &Context<Self>) -> Div {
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
                            (false, _, _) => Self::status_item(
                                "picker-indexing-label",
                                "Finding workspace files…",
                                Some("picker-indexing-spinner"),
                            )
                            .px_3()
                            .py_2()
                            .into_any_element(),
                            (_, true, _) => Self::status_item(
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
                                                            .child(Self::ellipsized_text(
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
                    .flex_1()
                    .min_w_0()
                    .text_base()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(Self::ellipsized_text("preview-filename", title)),
            )
            .when(self.preview.is_some(), |title| {
                let (label, active) = match &self.graph_ignore_filter {
                    GraphIgnoreFilter::Off => ("Hide ignored: Off", false),
                    GraphIgnoreFilter::Loading { .. } => ("Hide ignored: Loading…", true),
                    GraphIgnoreFilter::On(_) => ("Hide ignored: On", true),
                };
                title.child(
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
                        .child(label),
                )
            })
    }
}

impl Render for FileBrowser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(preview) = &mut self.preview
            && matches!(preview.references, ReferenceLookup::Pending)
        {
            // Paint the symbol list before starting either lookup.
            preview.references = ReferenceLookup::Scheduled;
            cx.on_next_frame(window, |this, _, cx| this.start_graph_lookup(cx));
        }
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
            .when_some(self.picker.as_ref(), |layout, picker| {
                layout.child(self.render_file_picker(picker, cx))
            })
    }
}
