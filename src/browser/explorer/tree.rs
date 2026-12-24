use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub(in crate::browser) struct Entry {
    pub(super) name: OsString,
    pub(in crate::browser) path: PathBuf,
    pub(in crate::browser) is_dir: bool,
}

pub(super) enum ExplorerRow {
    Entry { entry: Entry, depth: usize },
    Notice { message: String, depth: usize },
}

pub(in crate::browser) struct PrFileFilter {
    files: HashSet<PathBuf>,
    folders: HashSet<PathBuf>,
}

impl PrFileFilter {
    pub(in crate::browser) fn new(root: &Path, prefix: &Path, filenames: Vec<String>) -> Self {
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

pub(in crate::browser) struct FileTree {
    root_entries: io::Result<Vec<Entry>>,
    expanded: HashMap<PathBuf, io::Result<Vec<Entry>>>,
    rows: Vec<ExplorerRow>,
    pr_filter: Option<PrFileFilter>,
}

impl FileTree {
    pub(in crate::browser) fn new(root_entries: io::Result<Vec<Entry>>) -> Self {
        let mut tree = Self {
            root_entries,
            expanded: HashMap::new(),
            rows: Vec::new(),
            pr_filter: None,
        };
        tree.rebuild();
        tree
    }

    pub(super) fn toggle_folder(&mut self, folder: PathBuf) {
        if self.expanded.remove(&folder).is_none() {
            let entries = read_entries(&folder);
            self.expanded.insert(folder, entries);
        }
        self.rebuild();
    }

    pub(super) fn reveal(&mut self, root: &Path, path: &Path) -> Option<usize> {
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

    pub(super) fn set_pr_filter(&mut self, root: &Path, filter: Option<PrFileFilter>) {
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

    pub(super) fn rows(&self) -> &[ExplorerRow] {
        &self.rows
    }

    pub(super) fn is_expanded(&self, path: &Path) -> bool {
        self.expanded.contains_key(path)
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

pub(in crate::browser) fn read_entries(directory: &Path) -> io::Result<Vec<Entry>> {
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

#[cfg(test)]
mod tests {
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
