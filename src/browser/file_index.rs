use std::path::{Path, PathBuf};

pub(super) struct FileIndex {
    pub(super) paths: Vec<PathBuf>,
    pub(super) labels: Vec<String>,
}

impl FileIndex {
    pub(super) fn load(root: &Path) -> Self {
        Self::from_paths(Self::visible_paths(root).collect())
    }

    pub(super) fn visible_paths(root: &Path) -> impl Iterator<Item = PathBuf> + '_ {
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

    pub(super) fn search(&self, query: &str) -> Vec<usize> {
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
mod tests {
    use std::{fs, io};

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
}
