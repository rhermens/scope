use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    ops::ControlFlow,
    path::{Path, PathBuf},
    process::{self, Stdio},
    sync::Arc,
    time::Duration,
};

use async_io::Timer;
use async_lsp::{
    LanguageServer, MainLoop, ResponseError, ServerSocket, lsp_types::*, router::Router,
};
use async_process::Command;
use futures::{
    StreamExt,
    channel::{mpsc, oneshot},
    future::{Either, select},
};
use gpui::BackgroundExecutor;
use serde_json::json;

use crate::syntax::{Language, ReferenceOwner, ReferenceSource, SymbolDocument};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const INDEX_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Server {
    Rust,
    TypeScript,
}

impl Server {
    fn for_workspace<'a>(files: impl IntoIterator<Item = &'a Path>) -> Vec<Self> {
        let mut rust = false;
        let mut typescript = false;
        for path in files {
            let server = match path.file_name().and_then(|name| name.to_str()) {
                Some("Cargo.toml" | "rust-project.json") => Some(Self::Rust),
                Some("tsconfig.json" | "jsconfig.json" | "package.json") => Some(Self::TypeScript),
                _ => Language::for_path(path).ok().map(Self::for_language),
            };
            match server {
                Some(Self::Rust) => rust = true,
                Some(Self::TypeScript) => typescript = true,
                None => {}
            }
        }
        [
            rust.then_some(Self::Rust),
            typescript.then_some(Self::TypeScript),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn for_language(language: Language) -> Self {
        match language {
            Language::Rust => Self::Rust,
            Language::JavaScript | Language::Jsx | Language::TypeScript | Language::Tsx => {
                Self::TypeScript
            }
        }
    }

    fn executable(self) -> &'static str {
        match self {
            Self::Rust => "rust-analyzer",
            Self::TypeScript => "typescript-language-server",
        }
    }
}

pub(crate) struct ReferenceTarget {
    path: PathBuf,
    language: Language,
    text: Arc<str>,
    positions: Vec<(usize, Position)>,
}

impl ReferenceTarget {
    pub(crate) fn for_document(path: PathBuf, document: &SymbolDocument) -> Self {
        let positions = document
            .symbols
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, symbol)| Some((index, symbol.reference_position?)))
            .collect();
        Self {
            path,
            language: document.language,
            text: document.text.clone(),
            positions,
        }
    }
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Reference {
    pub(crate) path: PathBuf,
    pub(crate) line: u32,
    pub(crate) column: u32,
}

pub(crate) struct ReferenceNode {
    pub(crate) owner: ReferenceOwner,
    pub(crate) sites: Vec<Reference>,
}

pub(crate) struct ReferenceGroup {
    pub(crate) path: PathBuf,
    pub(crate) parent: ReferenceOwner,
    pub(crate) nodes: Vec<ReferenceNode>,
}

pub(crate) struct ReferencedSymbol {
    pub(crate) index: usize,
    pub(crate) groups: Vec<ReferenceGroup>,
}

impl ReferencedSymbol {
    fn new(index: usize, groups: Vec<ReferenceGroup>) -> Option<Self> {
        (!groups.is_empty()).then_some(Self { index, groups })
    }
}

pub(crate) type ReferenceResult = Result<Vec<ReferencedSymbol>, String>;
pub(crate) type DependencyResult = Result<Vec<DependencyGroup>, String>;

pub(crate) struct DependencyGroup {
    pub(crate) caller: ReferenceOwner,
    pub(crate) dependencies: Vec<Dependency>,
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Dependency {
    pub(crate) path: PathBuf,
    pub(crate) owner: ReferenceOwner,
    pub(crate) exported_parent: Option<ReferenceOwner>,
    pub(crate) line: usize,
}
pub(crate) type StartupResult = Result<(), String>;
pub(crate) type Startup = (&'static str, oneshot::Receiver<StartupResult>);

pub(crate) struct GraphLookup {
    pub(crate) references: oneshot::Receiver<ReferenceResult>,
    pub(crate) dependencies: Vec<(usize, oneshot::Receiver<DependencyResult>)>,
    pub(crate) startup: Option<Startup>,
}

struct Query {
    target: ReferenceTarget,
    references: Option<oneshot::Sender<ReferenceResult>>,
    dependencies: Vec<(Position, oneshot::Sender<DependencyResult>)>,
}

impl Query {
    fn fail(self, error: String) {
        if let Some(reply) = self.references {
            let _ = reply.send(Err(error.clone()));
        }
        for (_, reply) in self.dependencies {
            let _ = reply.send(Err(error.clone()));
        }
    }

    async fn run(self, server: &mut ServerSocket, workspace: &Path, definitions_supported: bool) {
        if self
            .references
            .as_ref()
            .is_none_or(|reply| reply.is_canceled())
            && self
                .dependencies
                .iter()
                .all(|(_, reply)| reply.is_canceled())
        {
            return;
        }
        let (path, document) = match open_document(server, workspace, &self.target) {
            Ok(document) => document,
            Err(error) => return self.fail(error),
        };
        let mut dependency_server = server.clone();
        let references = async {
            if let Some(mut reply) = self.references
                && !reply.is_canceled()
            {
                let result =
                    find_referenced_symbols(server, workspace, &self.target, &document, &mut reply)
                        .await;
                let _ = reply.send(result);
            }
        };
        let dependencies = async {
            for (anchor, mut reply) in self.dependencies {
                if reply.is_canceled() {
                    continue;
                }
                let result = if definitions_supported {
                    find_dependencies(
                        &mut dependency_server,
                        workspace,
                        &self.target,
                        (&path, &document),
                        anchor,
                        &mut reply,
                    )
                    .await
                } else {
                    Err("The language server does not support definition lookup".into())
                };
                let _ = reply.send(result);
            }
        };
        // Both lookups use one open document on the same language server.
        futures::future::join(references, dependencies).await;
        let _ = server.did_close(DidCloseTextDocumentParams {
            text_document: document,
        });
    }
}

#[derive(Default)]
pub(crate) struct ReferenceClient {
    sessions: HashMap<Server, mpsc::UnboundedSender<Query>>,
}

impl ReferenceClient {
    pub(crate) fn start_workspace<'a>(
        &mut self,
        workspace: &Path,
        files: impl IntoIterator<Item = &'a Path>,
        executor: &BackgroundExecutor,
    ) -> Vec<Startup> {
        Server::for_workspace(files)
            .into_iter()
            .filter_map(|server| self.session(workspace, server, executor).1)
            .collect()
    }

    fn session(
        &mut self,
        workspace: &Path,
        server: Server,
        executor: &BackgroundExecutor,
    ) -> (&mpsc::UnboundedSender<Query>, Option<Startup>) {
        if self
            .sessions
            .get(&server)
            .is_some_and(|session| session.is_closed())
        {
            self.sessions.remove(&server);
        }
        let mut startup = None;
        let session = self.sessions.entry(server).or_insert_with(|| {
            let (sender, receiver) = mpsc::unbounded();
            let (ready, result) = oneshot::channel();
            startup = Some((server.executable(), result));
            executor
                .spawn(run_session(
                    workspace.to_path_buf(),
                    server,
                    receiver,
                    ready,
                ))
                .detach();
            sender
        });
        (session, startup)
    }

    pub(crate) fn lookup_graph(
        &mut self,
        workspace: &Path,
        target: ReferenceTarget,
        executor: &BackgroundExecutor,
    ) -> GraphLookup {
        let (reply, references) = oneshot::channel();
        if target.positions.is_empty() {
            let _ = reply.send(Ok(Vec::new()));
            return GraphLookup {
                references,
                dependencies: Vec::new(),
                startup: None,
            };
        }

        let (requests, dependencies) = target
            .positions
            .iter()
            .map(|&(index, anchor)| {
                let (reply, result) = oneshot::channel();
                ((anchor, reply), (index, result))
            })
            .unzip();
        let server = Server::for_language(target.language);
        let startup = self.enqueue(
            workspace,
            server,
            Query {
                target,
                references: Some(reply),
                dependencies: requests,
            },
            executor,
        );
        GraphLookup {
            references,
            dependencies,
            startup,
        }
    }

    pub(crate) fn dependencies(
        &mut self,
        workspace: &Path,
        target: ReferenceTarget,
        anchor: Position,
        executor: &BackgroundExecutor,
    ) -> (oneshot::Receiver<DependencyResult>, Option<Startup>) {
        let (reply, result) = oneshot::channel();
        let server = Server::for_language(target.language);
        let startup = self.enqueue(
            workspace,
            server,
            Query {
                target,
                references: None,
                dependencies: vec![(anchor, reply)],
            },
            executor,
        );
        (result, startup)
    }

    fn enqueue(
        &mut self,
        workspace: &Path,
        server: Server,
        query: Query,
        executor: &BackgroundExecutor,
    ) -> Option<Startup> {
        let (session, startup) = self.session(workspace, server, executor);
        if let Err(error) = session.unbounded_send(query) {
            error.into_inner().fail(format!(
                "{} stopped. Retry the lookup.",
                server.executable()
            ));
        }
        startup
    }
}

async fn run_session(
    workspace: PathBuf,
    server: Server,
    mut queries: mpsc::UnboundedReceiver<Query>,
    ready: oneshot::Sender<StartupResult>,
) {
    let mut ready = Some(ready);
    if let Err(error) = connect(&workspace, server, &mut queries, &mut ready).await {
        queries.close();
        if let Some(ready) = ready.take() {
            let _ = ready.send(Err(error.clone()));
        }
        while let Some(query) = queries.next().await {
            query.fail(error.clone());
        }
    }
}

async fn connect(
    workspace: &Path,
    kind: Server,
    queries: &mut mpsc::UnboundedReceiver<Query>,
    ready: &mut Option<oneshot::Sender<StartupResult>>,
) -> Result<(), String> {
    let workspace = workspace
        .canonicalize()
        .map_err(|error| format!("Can't open the language server workspace: {error}"))?;
    let name = kind.executable();
    let mut command = Command::new(name);
    if kind == Server::TypeScript {
        command.arg("--stdio");
    }
    let mut child = command
        .current_dir(&workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("Can't start {name}: {error}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| format!("No stdin for {name}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("No stdout for {name}"))?;

    let (report_indexed, indexed) = oneshot::channel();
    let (mainloop, mut server) = MainLoop::new_client(|_| {
        let mut router = Router::<_, ResponseError>::new(Some(report_indexed));
        router.unhandled_notification(|ready, notice| {
            // rust-analyzer can accept LSP requests before it discovers the Cargo workspace.
            if notice.method == "experimental/serverStatus"
                && notice.params["quiescent"].as_bool() == Some(true)
                && let Some(ready) = ready.take()
            {
                let result = if notice.params["health"].as_str() == Some("error") {
                    Err(notice.params["message"]
                        .as_str()
                        .unwrap_or("rust-analyzer could not load the workspace")
                        .to_owned())
                } else {
                    Ok(())
                };
                let _ = ready.send(result);
            }
            ControlFlow::Continue(())
        });
        router
    });
    let transport = mainloop.run_buffered(stdout, stdin);
    let requests = async {
        let result = serve(&workspace, kind, &mut server, indexed, queries, ready).await;
        if result.is_ok() {
            // Let the transport deliver `exit` before dropping the server process.
            let _ = wait_for(
                child.status(),
                Duration::from_secs(2),
                "Language server did not exit",
            )
            .await;
        }
        result
    };
    match select(Box::pin(transport), Box::pin(requests)).await {
        Either::Left((result, _)) => Err(match result {
            Ok(()) => format!("{name} disconnected"),
            Err(error) => format!("{name} disconnected: {error}"),
        }),
        Either::Right((result, _)) => result,
    }
}

async fn serve(
    workspace: &Path,
    kind: Server,
    server: &mut ServerSocket,
    indexed: oneshot::Receiver<Result<(), String>>,
    queries: &mut mpsc::UnboundedReceiver<Query>,
    ready: &mut Option<oneshot::Sender<StartupResult>>,
) -> Result<(), String> {
    let uri = Url::from_directory_path(workspace)
        .map_err(|()| "Can't convert the workspace path to a file URI")?;
    let is_rust = kind == Server::Rust;
    let init_options = if is_rust {
        json!({"cargo": {"buildScripts": {"enable": false}}, "procMacro": {"enable": false}, "checkOnSave": false})
    } else {
        // The syntax server can return an empty result while the semantic project loads.
        json!({"disableAutomaticTypingAcquisition": true, "tsserver": {"useSyntaxServer": "never"}})
    };
    #[allow(deprecated)]
    let params = InitializeParams {
        process_id: Some(process::id()),
        root_uri: Some(uri.clone()),
        workspace_folders: Some(vec![WorkspaceFolder {
            uri,
            name: workspace
                .file_name()
                .unwrap_or(workspace.as_os_str())
                .to_string_lossy()
                .into_owned(),
        }]),
        capabilities: ClientCapabilities {
            general: Some(GeneralClientCapabilities {
                position_encodings: Some(vec![PositionEncodingKind::UTF16]),
                ..Default::default()
            }),
            experimental: is_rust.then(|| json!({"serverStatusNotification": true})),
            ..Default::default()
        },
        initialization_options: Some(init_options),
        ..Default::default()
    };
    let init = wait_for(
        server.initialize(params),
        REQUEST_TIMEOUT,
        "Language server initialization timed out",
    )
    .await?
    .map_err(|error| error.to_string())?;
    if init
        .capabilities
        .position_encoding
        .is_some_and(|encoding| encoding != PositionEncodingKind::UTF16)
    {
        return Err("The language server did not accept UTF-16 positions".into());
    }
    match init.capabilities.references_provider {
        Some(OneOf::Left(false)) | None => {
            return Err("The language server does not provide references".into());
        }
        _ => {}
    }
    server
        .initialized(InitializedParams {})
        .map_err(|error| error.to_string())?;
    if is_rust {
        wait_for(
            indexed,
            INDEX_TIMEOUT,
            "rust-analyzer is still indexing the workspace",
        )
        .await?
        .map_err(|_| "rust-analyzer stopped while indexing")??;
    }

    if let Some(ready) = ready.take() {
        let _ = ready.send(Ok(()));
    }
    let definitions_supported = !matches!(
        init.capabilities.definition_provider,
        Some(OneOf::Left(false)) | None
    );
    while let Some(query) = queries.next().await {
        query.run(server, workspace, definitions_supported).await;
    }
    if matches!(
        wait_for(
            server.shutdown(()),
            REQUEST_TIMEOUT,
            "Language server shutdown timed out"
        )
        .await,
        Ok(Ok(()))
    ) {
        let _ = server.exit(());
    }
    Ok(())
}

fn open_document(
    server: &mut ServerSocket,
    workspace: &Path,
    target: &ReferenceTarget,
) -> Result<(PathBuf, TextDocumentIdentifier), String> {
    let path = target
        .path
        .canonicalize()
        .map_err(|error| format!("Can't open the selected file: {error}"))?;
    if !path.starts_with(workspace) {
        return Err("The selected file is outside the workspace".into());
    }
    let uri =
        Url::from_file_path(&path).map_err(|()| "Can't convert the selected path to a file URI")?;
    let document = TextDocumentIdentifier { uri: uri.clone() };
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri,
                language_id: target.language.lsp_id().into(),
                version: 1,
                text: target.text.to_string(),
            },
        })
        .map_err(|error| error.to_string())?;
    Ok((path, document))
}

async fn find_referenced_symbols(
    server: &mut ServerSocket,
    workspace: &Path,
    target: &ReferenceTarget,
    document: &TextDocumentIdentifier,
    reply: &mut oneshot::Sender<ReferenceResult>,
) -> ReferenceResult {
    let lookup = async {
        let mut sources = HashMap::new();
        let mut symbols = Vec::new();
        for &(index, position) in &target.positions {
            let locations = wait_for(
                server.references(ReferenceParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: document.clone(),
                        position,
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: ReferenceContext {
                        include_declaration: false,
                    },
                }),
                REQUEST_TIMEOUT,
                "Reference lookup timed out",
            )
            .await?
            .map_err(|error| error.to_string())?
            .unwrap_or_default();
            let references = workspace_references(workspace, locations);
            let groups = group_references(workspace, references, &mut sources);
            if let Some(symbol) = ReferencedSymbol::new(index, groups) {
                symbols.push(symbol);
            }
        }
        Ok(symbols)
    };
    let result = match select(Box::pin(lookup), reply.cancellation()).await {
        Either::Left((result, _)) => result,
        Either::Right(_) => Ok(Vec::new()),
    };
    result
}

async fn find_dependencies(
    server: &mut ServerSocket,
    workspace: &Path,
    target: &ReferenceTarget,
    document: (&Path, &TextDocumentIdentifier),
    anchor: Position,
    reply: &mut oneshot::Sender<DependencyResult>,
) -> DependencyResult {
    let source = ReferenceSource::new(target.language, target.text.clone())
        .map_err(|error| error.to_string())?;
    let (scope, candidates) = source
        .dependency_scope(anchor)
        .ok_or("Can't locate the selected declaration")?;
    let (path, document) = document;
    let lookup = async {
        let mut locations = Vec::new();
        for position in candidates {
            let response = server
                .request::<request::GotoDefinition>(GotoDefinitionParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: document.clone(),
                        position,
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
                .await
                .map_err(|error| error.to_string())?;
            match response {
                Some(GotoDefinitionResponse::Scalar(location)) => {
                    locations.push((position, location))
                }
                Some(GotoDefinitionResponse::Array(items)) => {
                    locations.extend(items.into_iter().map(|location| (position, location)))
                }
                Some(GotoDefinitionResponse::Link(links)) => {
                    locations.extend(links.into_iter().map(|link| {
                        (
                            position,
                            Location::new(link.target_uri, link.target_selection_range),
                        )
                    }))
                }
                None => {}
            }
        }
        Ok(locations)
    };
    let result = match select(
        Box::pin(wait_for(
            lookup,
            REQUEST_TIMEOUT,
            "Dependency lookup timed out",
        )),
        reply.cancellation(),
    )
    .await
    {
        Either::Left((result, _)) => result.and_then(|result| result),
        Either::Right(_) => Ok(Vec::new()),
    };
    let mut groups: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    let mut sources = HashMap::new();
    let relative = path.strip_prefix(workspace).ok();
    for (position, location) in result? {
        // A definition inside the selected declaration is local, not a dependency.
        if location.uri == document.uri && (scope.start..scope.end).contains(&location.range.start)
        {
            continue;
        }
        let Some(definition) = workspace_reference(workspace, location) else {
            continue;
        };
        let target = if Some(definition.path.as_path()) == relative {
            Some(&source)
        } else {
            reference_source(workspace, &definition.path, &mut sources)
        };
        let (owner, exported_parent) = target
            .map(|target| target.dependency_owners_at(definition.line, definition.column))
            .unwrap_or((ReferenceOwner::Unknown, None));
        let line = match &owner {
            ReferenceOwner::Named { line, .. } => *line,
            _ => definition.line as usize,
        };
        let caller = source.dependency_caller_at(position);
        groups.entry(caller).or_default().insert(Dependency {
            path: definition.path,
            owner,
            exported_parent,
            line,
        });
    }
    Ok(groups
        .into_iter()
        .map(|(caller, dependencies)| DependencyGroup {
            caller,
            dependencies: dependencies.into_iter().collect(),
        })
        .collect())
}

fn group_references(
    workspace: &Path,
    references: Vec<Reference>,
    sources: &mut HashMap<PathBuf, Option<ReferenceSource>>,
) -> Vec<ReferenceGroup> {
    let mut groups: BTreeMap<_, BTreeMap<_, Vec<_>>> = BTreeMap::new();
    for reference in references {
        let (owner, parent) = reference_source(workspace, &reference.path, sources).map_or(
            (ReferenceOwner::Unknown, ReferenceOwner::Unknown),
            |source| source.owners_at(reference.line, reference.column),
        );
        groups
            .entry((reference.path.clone(), parent))
            .or_default()
            .entry(owner)
            .or_default()
            .push(reference);
    }
    groups
        .into_iter()
        .map(|((path, parent), owners)| ReferenceGroup {
            path,
            parent,
            nodes: owners
                .into_iter()
                .map(|(owner, sites)| ReferenceNode { owner, sites })
                .collect(),
        })
        .collect()
}

fn reference_source<'a>(
    workspace: &Path,
    relative_path: &Path,
    sources: &'a mut HashMap<PathBuf, Option<ReferenceSource>>,
) -> Option<&'a ReferenceSource> {
    sources
        .entry(relative_path.to_path_buf())
        .or_insert_with(|| {
            let path = workspace.join(relative_path).canonicalize().ok()?;
            if !path.starts_with(workspace) {
                return None;
            }
            ReferenceSource::load(&path).ok()
        })
        .as_ref()
}

fn workspace_reference(workspace: &Path, location: Location) -> Option<Reference> {
    let path = location.uri.to_file_path().ok()?;
    let relative = path.strip_prefix(workspace).ok()?;
    Some(Reference {
        path: relative.to_path_buf(),
        line: location.range.start.line.saturating_add(1),
        column: location.range.start.character.saturating_add(1),
    })
}

fn workspace_references(workspace: &Path, locations: Vec<Location>) -> Vec<Reference> {
    let mut references = locations
        .into_iter()
        .filter_map(|location| workspace_reference(workspace, location))
        .collect::<Vec<_>>();
    references.sort_unstable();
    references.dedup();
    references
}

async fn wait_for<T>(
    work: impl Future<Output = T>,
    timeout: Duration,
    message: &str,
) -> Result<T, String> {
    match select(Box::pin(work), Timer::after(timeout)).await {
        Either::Left((result, _)) => Ok(result),
        Either::Right(_) => Err(message.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error, fs};

    use super::*;
    use crate::syntax::load_symbols;

    #[test]
    fn keeps_only_symbols_with_workspace_references() {
        let groups = vec![ReferenceGroup {
            path: "consumer.ts".into(),
            parent: ReferenceOwner::Module,
            nodes: vec![ReferenceNode {
                owner: ReferenceOwner::Module,
                sites: vec![location("consumer.ts", 2, 1)],
            }],
        }];
        let results = [vec![], groups, vec![]];
        let visible = results
            .into_iter()
            .enumerate()
            .filter_map(|(index, references)| ReferencedSymbol::new(index, references))
            .map(|symbol| symbol.index)
            .collect::<Vec<_>>();
        assert_eq!(visible, [1]);
    }

    #[test]
    fn groups_distinct_owners_under_their_highest_named_parent() -> Result<(), Box<dyn Error>> {
        let project = tempfile::tempdir()?;
        let workspace = project.path().canonicalize()?;
        fs::write(
            workspace.join("caller.ts"),
            "answer();\nfunction useIt() {\n  answer();\n  answer();\n}\nfunction sameScope() {\n  function useIt() { answer(); }\n  function other() { answer(); }\n}\n",
        )?;
        let references = vec![
            location("caller.ts", 1, 1),
            location("caller.ts", 3, 3),
            location("caller.ts", 4, 3),
            location("caller.ts", 7, 22),
            location("caller.ts", 8, 22),
        ];
        let groups = group_references(&workspace, references, &mut HashMap::new());
        assert_eq!(groups.len(), 3);
        assert!(
            matches!(&groups[0].parent, ReferenceOwner::Named { name, line: 2, .. } if name == "useIt")
        );
        assert_eq!(groups[0].nodes.len(), 1);
        assert_eq!(groups[0].nodes[0].sites.len(), 2);
        assert!(
            matches!(&groups[1].parent, ReferenceOwner::Named { name, line: 6, .. } if name == "sameScope")
        );
        assert_eq!(groups[1].nodes.len(), 2);
        assert!(
            matches!(&groups[1].nodes[0].owner, ReferenceOwner::Named { name, line: 7, .. } if name == "useIt")
        );
        assert!(
            matches!(&groups[1].nodes[1].owner, ReferenceOwner::Named { name, line: 8, .. } if name == "other")
        );
        assert_eq!(groups[2].parent, ReferenceOwner::Module);
        Ok(())
    }

    #[test]
    fn detects_servers_from_workspace_markers_and_source_files() {
        let files = ["Cargo.toml", "tsconfig.json", "app.ts", "readme.md"];
        assert_eq!(
            Server::for_workspace(files.map(Path::new)),
            [Server::Rust, Server::TypeScript]
        );
        assert_eq!(
            Server::for_workspace([Path::new("app.jsx")]),
            [Server::TypeScript]
        );
        assert!(Server::for_workspace([Path::new("readme.md")]).is_empty());
    }

    #[test]
    #[ignore = "requires typescript-language-server on PATH"]
    fn typescript_finds_cross_file_references_on_first_lookup() -> Result<(), Box<dyn Error>> {
        let project = tempfile::tempdir()?;
        let api = project.path().join("api.ts");
        fs::write(project.path().join("tsconfig.json"), "{}")?;
        fs::write(
            &api,
            "export const unused = 0;\n/*é🚀*/ export const answer = 42;\n",
        )?;
        fs::write(
            project.path().join("consumer.ts"),
            "import { answer } from './api';\nfunction read() { return answer; }\n",
        )?;
        let symbols = lookup_symbols(
            project.path(),
            ReferenceTarget::for_document(api.clone(), &load_symbols(&api)?),
        )?;
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].index, 1);
        assert!(
            matches!(&symbols[0].groups[0].parent, ReferenceOwner::Named { name, line: 2, .. } if name == "read")
        );
        assert_eq!(
            symbols[0]
                .groups
                .iter()
                .flat_map(|group| &group.nodes)
                .flat_map(|node| node.sites.iter())
                .collect::<Vec<_>>(),
            [
                &location("consumer.ts", 2, 26),
                &location("consumer.ts", 1, 10)
            ]
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires typescript-language-server on PATH"]
    fn javascript_finds_references_to_aliased_and_default_exports() -> Result<(), Box<dyn Error>> {
        let project = tempfile::tempdir()?;
        let api = project.path().join("api.js");
        fs::write(project.path().join("jsconfig.json"), "{}")?;
        fs::write(
            &api,
            "const value = 42;\nexport { value as answer };\nexport default function() {}\n",
        )?;
        fs::write(
            project.path().join("consumer.js"),
            "import run, { answer } from './api.js';\nconsole.log(answer);\nrun();\n",
        )?;
        let aliased = lookup_from_file(project.path(), api.clone(), "answer")?;
        assert!(
            aliased.contains(&location("consumer.js", 2, 13)),
            "{aliased:?}"
        );
        let default = lookup_from_file(project.path(), api, "default")?;
        assert!(
            default.contains(&location("consumer.js", 3, 1)),
            "{default:?}"
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires rust-analyzer and Cargo on PATH"]
    fn rust_finds_references_and_dependencies_after_indexing() -> Result<(), Box<dyn Error>> {
        let project = tempfile::tempdir()?;
        let src = project.path().join("src");
        fs::create_dir(&src)?;
        fs::write(
            project.path().join("Cargo.toml"),
            "[package]\nname = 'scope-fixture'\nversion = '0.1.0'\nedition = '2024'\n",
        )?;
        let api = src.join("lib.rs");
        fs::write(
            &api,
            "mod caller;\nfn helper() -> i32 { 42 }\npub fn answer() -> i32 { let n = helper(); n }\n",
        )?;
        fs::write(
            src.join("caller.rs"),
            "pub fn call() -> i32 { crate::answer() }\n",
        )?;
        let document = load_symbols(&api)?;
        let (index, anchor) = document
            .symbols
            .items
            .iter()
            .enumerate()
            .find_map(|(index, symbol)| {
                (symbol.name == "answer").then_some((index, symbol.reference_position?))
            })
            .ok_or("Missing answer position")?;
        let target = ReferenceTarget::for_document(api, &document);
        let (references_reply, references) = oneshot::channel();
        let groups = run_query(project.path(), Server::Rust, |reply| Query {
            target,
            references: Some(references_reply),
            dependencies: vec![(anchor, reply)],
        })?;
        let rows = futures::executor::block_on(references)??;
        let sites: Vec<_> = rows
            .iter()
            .filter(|row| row.index == index)
            .flat_map(|row| &row.groups)
            .flat_map(|group| &group.nodes)
            .flat_map(|node| &node.sites)
            .collect();
        assert_eq!(sites, [&location("src/caller.rs", 1, 31)]);
        assert_eq!(groups.len(), 1);
        assert!(
            matches!(&groups[0].caller, ReferenceOwner::Named { name, .. } if name == "answer")
        );
        assert_eq!(groups[0].dependencies.len(), 1);
        assert_eq!(groups[0].dependencies[0].path, Path::new("src/lib.rs"));
        assert!(
            matches!(&groups[0].dependencies[0].owner, ReferenceOwner::Named { name, .. } if name == "helper")
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires typescript-language-server on PATH"]
    fn typescript_dependencies_group_shared_targets_by_their_caller() -> Result<(), Box<dyn Error>>
    {
        let project = tempfile::tempdir()?;
        let api = project.path().join("api.ts");
        fs::write(project.path().join("tsconfig.json"), "{}")?;
        fs::write(
            project.path().join("shared.ts"),
            "export interface Input { value: number }\nexport function helper(x: Input) { return x.value; }\nexport function finalize() { return 1; }\nexport const unrelated = 0;\n",
        )?;
        fs::write(
            &api,
            "import { helper as convert, Input, finalize, unrelated } from './shared';\nexport class Runner {\n  prepare(input: Input) { const result = convert(input); return result + convert(input); }\n  finish(input: Input) { return convert(input) + finalize(); }\n}\nexport const another = unrelated;\n",
        )?;
        let document = load_symbols(&api)?;
        let anchor = document.symbols.items[0]
            .reference_position
            .ok_or("Missing Runner position")?;
        let target = ReferenceTarget::for_document(api, &document);
        let groups = run_query(project.path(), Server::TypeScript, |reply| Query {
            target,
            references: None,
            dependencies: vec![(anchor, reply)],
        })?;
        assert_eq!(groups.len(), 2);
        assert!(
            matches!(&groups[0].caller, ReferenceOwner::Named { name, .. } if name == "prepare")
        );
        assert!(
            matches!(&groups[1].caller, ReferenceOwner::Named { name, .. } if name == "finish")
        );
        for (group, expected) in groups
            .iter()
            .zip([&["Input", "helper"][..], &["Input", "helper", "finalize"]])
        {
            assert!(
                group
                    .dependencies
                    .iter()
                    .all(|target| target.path == Path::new("shared.ts"))
            );
            let names = group
                .dependencies
                .iter()
                .map(|target| match &target.owner {
                    ReferenceOwner::Named { name, .. } => name.as_str(),
                    _ => "unnamed",
                })
                .collect::<Vec<_>>();
            assert_eq!(names, expected);
        }
        Ok(())
    }

    fn location(path: &str, line: u32, column: u32) -> Reference {
        Reference {
            path: path.into(),
            line,
            column,
        }
    }

    fn lookup_from_file(
        workspace: &Path,
        path: PathBuf,
        name: &str,
    ) -> Result<Vec<Reference>, Box<dyn Error>> {
        let document = load_symbols(&path)?;
        let index = document
            .symbols
            .items
            .iter()
            .position(|symbol| symbol.name == name)
            .ok_or("Missing declaration")?;
        lookup_symbols(workspace, ReferenceTarget::for_document(path, &document))?
            .into_iter()
            .find(|symbol| symbol.index == index)
            .map(|symbol| {
                let mut references = symbol
                    .groups
                    .into_iter()
                    .flat_map(|group| group.nodes)
                    .flat_map(|node| node.sites)
                    .collect::<Vec<_>>();
                references.sort_unstable();
                references
            })
            .ok_or_else(|| "No references for declaration".into())
    }

    fn lookup_symbols(
        workspace: &Path,
        target: ReferenceTarget,
    ) -> Result<Vec<ReferencedSymbol>, Box<dyn Error>> {
        run_query(workspace, Server::for_language(target.language), |reply| {
            Query {
                target,
                references: Some(reply),
                dependencies: Vec::new(),
            }
        })
    }

    fn run_query<T>(
        workspace: &Path,
        kind: Server,
        query: impl FnOnce(oneshot::Sender<Result<T, String>>) -> Query,
    ) -> Result<T, Box<dyn Error>> {
        let (sender, receiver) = mpsc::unbounded();
        let (reply, result) = oneshot::channel();
        let (ready, startup) = oneshot::channel();
        let lookup = async move {
            startup.await??;
            sender
                .unbounded_send(query(reply))
                .map_err(|_| "Couldn't queue the reference query")?;
            drop(sender);
            Ok(result.await??)
        };
        let (_, references) = futures::executor::block_on(futures::future::join(
            run_session(workspace.to_path_buf(), kind, receiver, ready),
            lookup,
        ));
        references
    }
}
