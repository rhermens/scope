use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) enum PullRequestLookup {
    Checking,
    NotRepository,
    NoOpen,
    Unavailable(&'static str),
    Open(PullRequest),
}

pub(crate) struct ChangedFiles {
    pub(crate) workspace_prefix: PathBuf,
    pub(crate) filenames: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct PullRequest {
    repository: GithubRepository,
    pub(crate) number: u64,
    head_sha: String,
    base_sha: String,
    pub(crate) title: String,
    pub(crate) url: async_lsp::lsp_types::Url,
}

impl PullRequest {
    pub(crate) async fn for_current_branch(root: &Path) -> PullRequestLookup {
        let Ok(branch) = git_output(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]).await
        else {
            return PullRequestLookup::Unavailable("Scope could not run Git in this workspace.");
        };
        if !branch.status.success() {
            return if branch.status.code() == Some(1) {
                PullRequestLookup::Unavailable(
                    "Git is not on a branch. Check out the pull request branch.",
                )
            } else {
                PullRequestLookup::NotRepository
            };
        }
        let Ok(branch) = std::str::from_utf8(&branch.stdout).map(str::trim) else {
            return PullRequestLookup::Unavailable("The current branch name is not valid UTF-8.");
        };
        let Ok(output) = git_output(root, &["remote", "-v"]).await else {
            return PullRequestLookup::Unavailable("Scope could not read the Git remotes.");
        };
        if !output.status.success() {
            return PullRequestLookup::Unavailable("Scope could not read the Git remotes.");
        }
        let remotes = github_remotes(&String::from_utf8_lossy(&output.stdout));
        let local_ref = format!("refs/heads/{branch}");
        let format = "--format=%(push:remotename)%00%(push:remoteref)%00%(upstream:remotename)%00%(upstream:remoteref)";
        let tracking = git_output(root, &["for-each-ref", format, &local_ref])
            .await
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default();
        let Some((head, head_branch)) = github_head(branch, &tracking, &remotes) else {
            return PullRequestLookup::Unavailable("This workspace has no github.com remote.");
        };
        let Ok(token) = std::env::var("GITHUB_TOKEN") else {
            return PullRequestLookup::Unavailable(
                "Set GITHUB_TOKEN in Scope's environment to check pull requests.",
            );
        };
        if token.trim().is_empty() {
            return PullRequestLookup::Unavailable(
                "Set GITHUB_TOKEN in Scope's environment to check pull requests.",
            );
        }

        let mut bases = Vec::new();
        for remote in remotes
            .get("upstream")
            .into_iter()
            .chain(remotes.get("origin"))
            .chain(remotes.values())
        {
            if let Some(repository) = &remote.fetch
                && !bases.contains(repository)
            {
                bases.push(repository.clone());
            }
        }
        if !bases.contains(&head) {
            bases.push(head.clone());
        }

        let Some(runtime) = Self::github_runtime() else {
            return PullRequestLookup::Unavailable(
                "Scope could not start the GitHub request runtime.",
            );
        };
        runtime
            .spawn(async move {
                match tokio::time::timeout(
                    Duration::from_secs(15),
                    Self::query_github(token, head, head_branch, bases),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => PullRequestLookup::Unavailable("The GitHub API request timed out."),
                }
            })
            .await
            .unwrap_or(PullRequestLookup::Unavailable(
                "The GitHub API request stopped.",
            ))
    }

    pub(crate) async fn changed_files(&self, root: &Path) -> Result<ChangedFiles, &'static str> {
        let prefix = git_output(root, &["rev-parse", "--show-prefix"])
            .await
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .ok_or("Scope could not locate the workspace inside the Git repository.")?;
        let workspace_prefix = PathBuf::from(prefix.strip_suffix('\n').unwrap_or(&prefix));
        let token = std::env::var("GITHUB_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty())
            .ok_or("Set GITHUB_TOKEN in Scope's environment to load PR files.")?;
        let runtime =
            Self::github_runtime().ok_or("Scope could not start the GitHub request runtime.")?;
        let pr = self.clone();
        let filenames = runtime
            .spawn(async move {
                tokio::time::timeout(Duration::from_secs(30), pr.changed_filenames(token))
                    .await
                    .map_err(|_| "The GitHub API request for PR files timed out.")?
            })
            .await
            .map_err(|_| "The GitHub API request stopped.")??;
        Ok(ChangedFiles {
            workspace_prefix,
            filenames,
        })
    }

    pub(crate) fn same_revision(&self, other: &Self) -> bool {
        self.head_sha == other.head_sha && self.base_sha == other.base_sha
    }

    fn github_runtime() -> Option<&'static tokio::runtime::Runtime> {
        static RUNTIME: std::sync::OnceLock<io::Result<tokio::runtime::Runtime>> =
            std::sync::OnceLock::new();
        RUNTIME
            .get_or_init(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
            })
            .as_ref()
            .ok()
    }

    async fn changed_filenames(&self, token: String) -> Result<Vec<String>, &'static str> {
        let github = octocrab::Octocrab::builder()
            .personal_token(token)
            .build()
            .map_err(|_| "Scope could not initialize the GitHub API client.")?;
        let route = format!(
            "/repos/{}/{}/pulls/{}/files",
            self.repository.owner, self.repository.name, self.number,
        );
        let mut page: octocrab::Page<octocrab::models::repos::DiffEntry> = github
            .get(route, Some(&[("per_page", 100)]))
            .await
            .map_err(|error| Self::request_error(&error))?;
        let mut filenames = Vec::new();
        loop {
            filenames.extend(page.items.into_iter().map(|file| file.filename));
            let next = github
                .get_page(&page.next)
                .await
                .map_err(|error| Self::request_error(&error))?;
            let Some(next) = next else { break };
            page = next;
        }
        Ok(filenames)
    }

    async fn query_github(
        token: String,
        head: GithubRepository,
        branch: String,
        mut bases: Vec<GithubRepository>,
    ) -> PullRequestLookup {
        let Ok(github) = octocrab::Octocrab::builder().personal_token(token).build() else {
            return PullRequestLookup::Unavailable(
                "Scope could not initialize the GitHub API client.",
            );
        };
        let head_ref = format!("{}:{branch}", head.owner);
        let mut last_error = None;
        let mut index = 0;
        let mut checked_fork = false;
        loop {
            while let Some(base) = bases.get(index) {
                index += 1;
                match github
                    .pulls(&base.owner, &base.name)
                    .list()
                    .state(octocrab::params::State::Open)
                    .head(&head_ref)
                    .per_page(1)
                    .send()
                    .await
                {
                    Ok(page) => {
                        if let Some(pr) = page.items.into_iter().next() {
                            return Self::from_api(base.clone(), pr);
                        }
                    }
                    Err(error) => {
                        let reason = Self::request_error(&error);
                        if matches!(&error, octocrab::Error::GitHub { source, .. } if source.status_code.as_u16() == 401)
                        {
                            return PullRequestLookup::Unavailable(reason);
                        }
                        last_error = Some(reason);
                    }
                }
            }

            // A fork can have an upstream PR even when its parent is not a local remote.
            if checked_fork {
                break;
            }
            checked_fork = true;
            match github.repos(&head.owner, &head.name).get().await {
                Ok(repository) => {
                    for related in [repository.parent, repository.source].into_iter().flatten() {
                        if let Some(repository) = related
                            .full_name
                            .as_deref()
                            .and_then(GithubRepository::from_path)
                            && !bases.contains(&repository)
                        {
                            bases.push(repository);
                        }
                    }
                }
                Err(error) => {
                    last_error = Some(Self::request_error(&error));
                }
            }
        }
        match last_error {
            Some(reason) => PullRequestLookup::Unavailable(reason),
            None => PullRequestLookup::NoOpen,
        }
    }

    fn request_error(error: &octocrab::Error) -> &'static str {
        match error {
            octocrab::Error::GitHub { source, .. } => match source.status_code.as_u16() {
                401 => "GitHub rejected GITHUB_TOKEN. Check that the token is valid.",
                403 | 404 => {
                    "GitHub denied repository access. Check that GITHUB_TOKEN can read its pull requests."
                }
                429 => "GitHub's API rate limit was reached. Try again later.",
                _ => "GitHub could not check for open pull requests.",
            },
            _ => "Scope could not reach the GitHub API.",
        }
    }

    fn from_api(
        repository: GithubRepository,
        pr: octocrab::models::pulls::PullRequest,
    ) -> PullRequestLookup {
        let Some(url) = pr
            .html_url
            .filter(|url| url.scheme() == "https" && url.host_str() == Some("github.com"))
        else {
            return PullRequestLookup::Unavailable(
                "GitHub did not return a valid pull request link.",
            );
        };
        PullRequestLookup::Open(Self {
            repository,
            number: pr.number,
            head_sha: pr.head.sha,
            base_sha: pr.base.sha,
            title: pr.title.unwrap_or_default(),
            url,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct GithubRepository {
    owner: String,
    name: String,
}

impl GithubRepository {
    fn from_remote(remote: &str) -> Option<Self> {
        if let Some((host, path)) = remote.split_once(':')
            && host.eq_ignore_ascii_case("git@github.com")
        {
            return Self::from_path(path);
        }
        let url = async_lsp::lsp_types::Url::parse(remote).ok()?;
        if url.host_str() != Some("github.com") {
            return None;
        }
        Self::from_path(url.path())
    }

    fn from_path(path: &str) -> Option<Self> {
        let (owner, name) = path.trim_matches('/').split_once('/')?;
        let name = name.strip_suffix(".git").unwrap_or(name);
        let valid = |part: &str| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        };
        (valid(owner) && valid(name)).then(|| Self {
            owner: owner.to_ascii_lowercase(),
            name: name.to_ascii_lowercase(),
        })
    }
}

#[derive(Default)]
struct GithubRemote {
    fetch: Option<GithubRepository>,
    push: Option<GithubRepository>,
}

fn github_remotes(output: &str) -> BTreeMap<String, GithubRemote> {
    let mut remotes = BTreeMap::<String, GithubRemote>::new();
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(url), Some(kind)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Some(repository) = GithubRepository::from_remote(url) else {
            continue;
        };
        let remote = remotes.entry(name.to_owned()).or_default();
        match kind {
            "(fetch)" => {
                remote.fetch.get_or_insert(repository);
            }
            "(push)" => {
                remote.push.get_or_insert(repository);
            }
            _ => {}
        }
    }
    remotes
}

fn github_head(
    branch: &str,
    tracking: &str,
    remotes: &BTreeMap<String, GithubRemote>,
) -> Option<(GithubRepository, String)> {
    let mut fields = tracking.trim_end_matches(['\n', '\r']).split('\0');
    let pushed = fields.next().zip(fields.next());
    let upstream = fields.next().zip(fields.next());
    let find_head = |(remote, git_ref)| {
        let remote = remotes.get(remote)?;
        let name = str::strip_prefix(git_ref, "refs/heads/")?;
        let repository = remote.push.as_ref().or(remote.fetch.as_ref())?;
        Some((repository.clone(), name.to_owned()))
    };
    pushed
        .and_then(find_head)
        .or_else(|| {
            upstream
                .filter(|&(_, git_ref)| git_ref.strip_prefix("refs/heads/") == Some(branch))
                .and_then(find_head)
        })
        .or_else(|| {
            let remote = remotes.get("origin").or_else(|| remotes.values().next())?;
            Some((
                remote.push.as_ref().or(remote.fetch.as_ref())?.clone(),
                branch.to_owned(),
            ))
        })
}

async fn git_output(root: &Path, args: &[&str]) -> io::Result<std::process::Output> {
    async_process::Command::new("git")
        .current_dir(root)
        .env_remove("GITHUB_TOKEN")
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_github_remotes() {
        let expected = GithubRepository {
            owner: "owner".into(),
            name: "scope".into(),
        };
        for url in [
            "https://github.com/Owner/scope.git",
            "git@github.com:Owner/scope.git",
            "ssh://git@github.com/Owner/scope",
        ] {
            assert_eq!(GithubRepository::from_remote(url), Some(expected.clone()));
        }
        assert!(GithubRepository::from_remote("https://example.com/owner/scope").is_none());
        assert!(
            GithubRepository::from_remote("https://github.com/owner/../scope/pull/42").is_none()
        );
    }

    #[test]
    fn uses_the_push_repository_and_remote_branch_as_the_pr_head() {
        let remotes = github_remotes(
            "origin\thttps://github.com/upstream/scope.git (fetch)\n\
             origin\tgit@github.com:contributor/scope.git (push)\n\
             upstream\thttps://github.com/upstream/scope.git (fetch)\n",
        );
        let (head, branch) = github_head(
            "local",
            "origin\0refs/heads/feature\0upstream\0refs/heads/main\n",
            &remotes,
        )
        .unwrap();
        assert_eq!(head.owner, "contributor");
        assert_eq!(branch, "feature");

        let (head, branch) = github_head("feature", "", &remotes).unwrap();
        assert_eq!(head.owner, "contributor");
        assert_eq!(branch, "feature");
    }
}
