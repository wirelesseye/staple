pub mod completion;
pub mod definition;
pub mod hover;
mod macros;
pub mod semantic;
mod signature;
pub mod source_projection;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use lsp_server::{Connection, Message, Notification, Request, Response};
use lsp_types::notification::{
    DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, Notification as _,
    PublishDiagnostics,
};
use lsp_types::request::{
    CodeActionRequest, Completion, GotoDefinition, HoverRequest, References, Request as _,
    ResolveCompletionItem, SemanticTokensFullRequest, SignatureHelpRequest,
};
use lsp_types::*;
use staple_compiler::macro_build::MacroBuildConfig;
use staple_compiler::{NameResolver, ProgramLoader, TypeChecker};
use staple_syntax::{Diagnostic as StapleDiagnostic, DiagnosticCode, Severity, Span};

use crate::lsp::completion::CompletionIndex;
use crate::lsp::definition::DefinitionEntry;
use crate::lsp::hover::HoverEntry;
use crate::lsp::semantic::SemanticEntry;

#[derive(Default)]
struct Document {
    text: String,
    version: i32,
    semantic_tokens: Vec<SemanticToken>,
    hover_entries: Vec<HoverEntry>,
    definition_entries: Vec<DefinitionEntry>,
    last_analysis: Option<Analysis>,
    last_resolved: Option<ResolvedDefinitions>,
    reference_entries: Vec<definition::ReferenceEntry>,
    last_typed: Option<KeptAnalysis>,
}

#[derive(Clone)]
struct Analysis {
    source: String,
    completion_index: CompletionIndex,
    semantic_entries: Vec<SemanticEntry>,
    hover_entries: Vec<HoverEntry>,
    /// The last analysis of a buffer that parsed, kept while the buffer does
    /// not: a region the recovered parse discards, such as a receiver typed
    /// together with a trailing `|>`, has no completion entries of its own.
    parsed: Option<Box<Analysis>>,
}

#[derive(Clone)]
struct ResolvedDefinitions {
    source: String,
    path: PathBuf,
    entries: Vec<DefinitionEntry>,
}

struct KeptAnalysis {
    typed: Rc<staple_compiler::TypedModule>,
    source: String,
    path: PathBuf,
    references: Vec<definition::ReferenceEntry>,
}

struct Server {
    connection: Connection,
    documents: HashMap<Uri, Document>,
    published_by_root: HashMap<Uri, HashSet<Uri>>,
    stdlib: Option<PathBuf>,
    /// How macro calls expand.
    macros: MacroSetup,
}

/// How the server expands macro calls.
enum MacroSetup {
    /// With compiled macros' libraries, built in the background.
    Builds(Box<macros::MacroBuilds>),
    /// Not at all, for the reason given: a call that needs a library stays
    /// unexpanded and says why.
    Unavailable(String),
    /// With the libraries the caches have, as a server's analysis does, for
    /// tests.
    #[cfg(test)]
    Analysis,
}

impl MacroSetup {
    fn builds(&self) -> Option<&macros::MacroBuilds> {
        match self {
            Self::Builds(builds) => Some(builds),
            _ => None,
        }
    }

    fn builds_mut(&mut self) -> Option<&mut macros::MacroBuilds> {
        match self {
            Self::Builds(builds) => Some(builds),
            _ => None,
        }
    }
}

fn package_config(path: &Path) -> Option<staple_project::PackageGraph> {
    let mut directory = path.parent()?;
    loop {
        let manifest = directory.join("staple.kdl");
        if manifest.is_file() {
            return staple_project::load_package_graph(&manifest).ok();
        }
        directory = directory.parent()?;
    }
}

fn normalized_source_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        let Some(parent) = path.parent() else {
            return path.to_owned();
        };
        let Some(file_name) = path.file_name() else {
            return path.to_owned();
        };
        std::fs::canonicalize(parent)
            .map(|parent| parent.join(file_name))
            .unwrap_or_else(|_| path.to_owned())
    })
}

/// Re-parses the editor buffer so its `SyntaxId`s match the ones the loaded
/// program assigned to this file. The program parses its modules from a shared
/// counter, so unless this file happened to be parsed first its ids are offset
/// from a plain `parse` by a constant; recovering that constant from the
/// program's own module for `path` and re-parsing from it realigns the two.
/// Returns `None` when the file isn't in the program or is already aligned, in
/// which case the caller keeps the original `parse` output.
fn rebased_surface(
    resolved: &staple_compiler::ResolvedModule,
    path: &Path,
    editor_module: &staple_syntax::Module,
    text: &str,
) -> Option<staple_syntax::Module> {
    let program = resolved.program();
    let program_last_id = program
        .modules()
        .iter()
        .find(|source| {
            !source.companion
                && source.path == path
                && source
                    .parent
                    .is_none_or(|parent| program.module(parent).path != source.path)
        })?
        .syntax
        .syntax
        .id
        .0;
    let base = program_last_id.checked_sub(editor_module.syntax.id.0)?;
    if base == 0 {
        return None;
    }
    staple_syntax::parse_at(text, base).ok()
}

fn is_standard_library_source(config: &staple_project::PackageGraph, path: &Path) -> bool {
    let package = config.root_package();
    package.name == "std"
        && normalized_source_path(path).starts_with(normalized_source_path(package.source_root()))
}

pub fn run(arguments: Vec<std::ffi::OsString>) -> ExitCode {
    if let Err(error) = serve(arguments) {
        eprintln!("staple: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn serve(arguments: Vec<std::ffi::OsString>) -> Result<(), String> {
    let stdlib = parse_options(arguments)?;
    let (connection, io_threads) = Connection::stdio();
    initialize(&connection)?;

    let mut server = Server {
        connection,
        documents: HashMap::new(),
        published_by_root: HashMap::new(),
        macros: MacroSetup::Unavailable(String::new()),
        stdlib,
    };
    server.macros = match MacroBuildConfig::for_current_executable().and_then(|config| {
        macros::MacroBuilds::new(MacroBuildConfig {
            announce_standard_library: false,
            ..config
        })
    }) {
        Ok(builds) => MacroSetup::Builds(Box::new(builds)),
        Err(message) => {
            eprintln!("staple: macros are not expanded: {message}");
            MacroSetup::Unavailable(message)
        }
    };
    let result = server.event_loop();
    drop(server);
    result?;
    io_threads.join().map_err(|error| error.to_string())
}

fn initialize(connection: &Connection) -> Result<(), String> {
    let (initialize_id, initialize_params) = connection
        .initialize_start()
        .map_err(|error| error.to_string())?;
    let _: InitializeParams = serde_json::from_value(initialize_params)
        .map_err(|error| format!("invalid initialize parameters: {error}"))?;
    let capabilities = ServerCapabilities {
        position_encoding: Some(PositionEncodingKind::UTF16),
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                legend: semantic::legend(),
                range: Some(false),
                full: Some(SemanticTokensFullOptions::Bool(true)),
                work_done_progress_options: WorkDoneProgressOptions::default(),
            },
        )),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(vec![
                " ".to_owned(),
                "(".to_owned(),
                "<".to_owned(),
                ",".to_owned(),
            ]),
            retrigger_characters: Some(vec![",".to_owned()]),
            work_done_progress_options: WorkDoneProgressOptions::default(),
        }),
        definition_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
        completion_provider: Some(CompletionOptions {
            resolve_provider: Some(true),
            trigger_characters: Some(vec![">".to_owned(), ".".to_owned()]),
            all_commit_characters: None,
            work_done_progress_options: WorkDoneProgressOptions::default(),
            completion_item: None,
        }),
        ..ServerCapabilities::default()
    };
    let result = InitializeResult {
        capabilities,
        server_info: Some(ServerInfo {
            name: "staple-lsp".to_owned(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        }),
    };
    connection
        .initialize_finish(initialize_id, serde_json::to_value(result).unwrap())
        .map_err(|error| error.to_string())
}

fn parse_options(
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<Option<PathBuf>, String> {
    let mut arguments = arguments.into_iter();
    let mut stdlib = None;
    while let Some(argument) = arguments.next() {
        if argument == "--stdio" {
            // `vscode-languageclient` appends this conventional transport flag.
            // Staple LSP currently supports stdio exclusively, so it is a no-op.
            continue;
        } else if argument == "--stdlib" {
            stdlib = Some(PathBuf::from(
                arguments.next().ok_or("expected a path after `--stdlib`")?,
            ));
        } else if argument == "-h" || argument == "--help" {
            return Err("usage: staple lsp [--stdlib <path>]".to_owned());
        } else {
            return Err(format!(
                "unknown option `{}`\nusage: staple lsp [--stdlib <path>]",
                argument.to_string_lossy()
            ));
        }
    }
    Ok(stdlib)
}

/// How long the server waits after an edit for another before analyzing.
const ANALYSIS_DELAY: Duration = Duration::from_millis(100);

/// The longest a steady stream of edits postpones analysis.
const MAX_ANALYSIS_DELAY: Duration = Duration::from_millis(500);

impl Server {
    /// Handles messages until the client disconnects or shuts the server down.
    /// An edit is analyzed once no message has arrived for [`ANALYSIS_DELAY`],
    /// so a burst of typing is analyzed once, and before any request, so a
    /// request sees the current text. A finished macro build has every open
    /// document analyzed again, and a queued one is started when it is due.
    fn event_loop(&mut self) -> Result<(), String> {
        let mut pending: Vec<Uri> = Vec::new();
        let mut first_pending = Instant::now();
        let mut last_message = Instant::now();
        let mut finished = self
            .macros
            .builds()
            .map_or_else(crossbeam_channel::never, |macros| macros.finished.clone());
        loop {
            let analysis_due = (!pending.is_empty())
                .then(|| (last_message + ANALYSIS_DELAY).min(first_pending + MAX_ANALYSIS_DELAY));
            let build_due = self
                .macros
                .builds()
                .and_then(macros::MacroBuilds::next_start);
            let wait = analysis_due
                .into_iter()
                .chain(build_due)
                .min()
                .map(|due| due.saturating_duration_since(Instant::now()));
            let timeout = wait.map_or_else(crossbeam_channel::never, crossbeam_channel::after);
            let message = crossbeam_channel::select! {
                recv(self.connection.receiver) -> message => match message {
                    Ok(message) => message,
                    Err(_) => return Ok(()),
                },
                recv(finished) -> result => {
                    if result.is_err() {
                        // The build thread is gone; nothing more will finish.
                        finished = crossbeam_channel::never();
                        continue;
                    }
                    for uri in self.documents.keys() {
                        if !pending.contains(uri) {
                            pending.push(uri.clone());
                        }
                    }
                    self.analyze_pending(&mut pending)?;
                    continue;
                }
                recv(timeout) -> _ => {
                    if analysis_due.is_some_and(|due| due <= Instant::now()) {
                        self.analyze_pending(&mut pending)?;
                    }
                    if let Some(macros) = self.macros.builds_mut() {
                        macros.start_due();
                    }
                    continue;
                }
            };
            last_message = Instant::now();
            match message {
                Message::Request(request) => {
                    if self
                        .connection
                        .handle_shutdown(&request)
                        .map_err(|error| error.to_string())?
                    {
                        return Ok(());
                    }
                    self.analyze_pending(&mut pending)?;
                    self.request(request)?;
                }
                Message::Notification(notification)
                    if notification.method == DidChangeTextDocument::METHOD =>
                {
                    if let Some(uri) = self.change(notification)? {
                        if let Some(macros) = self.macros.builds_mut() {
                            macros.edited();
                        }
                        if pending.is_empty() {
                            first_pending = Instant::now();
                        }
                        if !pending.contains(&uri) {
                            pending.push(uri);
                        }
                    }
                    if first_pending.elapsed() >= MAX_ANALYSIS_DELAY {
                        self.analyze_pending(&mut pending)?;
                    }
                }
                Message::Notification(notification) => {
                    self.analyze_pending(&mut pending)?;
                    self.notification(notification)?;
                }
                Message::Response(_) => {}
            }
        }
    }

    fn analyze_pending(&mut self, pending: &mut Vec<Uri>) -> Result<(), String> {
        for uri in std::mem::take(pending) {
            self.analyze(&uri)?;
        }
        Ok(())
    }

    /// Applies an edit to its document, returning the document's URI if it is
    /// open.
    fn change(&mut self, notification: Notification) -> Result<Option<Uri>, String> {
        let params: DidChangeTextDocumentParams =
            serde_json::from_value(notification.params).map_err(|error| error.to_string())?;
        let uri = params.text_document.uri;
        match (
            self.documents.get_mut(&uri),
            params.content_changes.into_iter().last(),
        ) {
            (Some(document), Some(change)) => {
                document.text = change.text;
                document.version = params.text_document.version;
                Ok(Some(uri))
            }
            _ => Ok(None),
        }
    }

    fn request(&mut self, request: Request) -> Result<(), String> {
        if request.method == SemanticTokensFullRequest::METHOD {
            let params: SemanticTokensParams =
                serde_json::from_value(request.params).map_err(|error| error.to_string())?;
            let data = self
                .documents
                .get(&params.text_document.uri)
                .map(|document| document.semantic_tokens.clone())
                .unwrap_or_default();
            let result = SemanticTokensResult::Tokens(SemanticTokens {
                result_id: None,
                data,
            });
            self.connection
                .sender
                .send(Message::Response(Response::new_ok(
                    request.id,
                    serde_json::to_value(result).unwrap(),
                )))
                .map_err(|error| error.to_string())?;
        } else if request.method == Completion::METHOD {
            let params: CompletionParams =
                serde_json::from_value(request.params).map_err(|error| error.to_string())?;
            let uri = &params.text_document_position.text_document.uri;
            let requested_position = params.text_document_position.position;
            let mut items = self
                .documents
                .get(uri)
                .and_then(|document| {
                    let offset = semantic::offset(&document.text, requested_position)?;
                    if params
                        .context
                        .as_ref()
                        .and_then(|context| context.trigger_character.as_deref())
                        == Some(">")
                        && !document.text.get(..offset)?.ends_with("|>")
                    {
                        return Some(Vec::new());
                    }
                    let previous = document.last_analysis.as_ref()?;
                    let previous_offset =
                        TextChange::between(&previous.source, &document.text).old_offset(offset);
                    let Some((receiver, qualified, name)) =
                        completion_receiver(&document.text, offset)
                    else {
                        return Some(previous.completion_index.items(previous_offset));
                    };
                    // A receiver the latest analysis discarded with a syntax
                    // error is looked up in the last analysis that parsed.
                    let indexed = std::iter::once(previous)
                        .chain(previous.parsed.as_deref())
                        .map(|analysis| {
                            let receiver = TextChange::between(&analysis.source, &document.text)
                                .old_offset(receiver);
                            match qualified {
                                true => analysis.completion_index.qualifier_items(receiver),
                                false => analysis.completion_index.method_items(receiver),
                            }
                        })
                        .find(|items| !items.is_empty());
                    Some(indexed.unwrap_or_else(|| {
                        match qualified {
                            true => previous
                                .completion_index
                                .named_qualifier_items(name, previous_offset),
                            false => previous
                                .completion_index
                                .named_method_items(name, previous_offset),
                        }
                    }))
                })
                .unwrap_or_else(crate::lsp::completion::keywords);
            // Cross-module suggestions carry a `data` payload; stamp the
            // document URI onto it so `completionItem/resolve` can locate the
            // buffer when computing the `use` insertion edit.
            let uri_string = uri.as_str().to_owned();
            for item in &mut items {
                if let Some(data) = item.data.as_mut()
                    && let Some(object) = data.as_object_mut()
                    && object.contains_key("staple.import")
                {
                    object.insert(
                        "staple.uri".to_owned(),
                        serde_json::Value::String(uri_string.clone()),
                    );
                }
            }
            let result = CompletionResponse::Array(items);
            self.connection
                .sender
                .send(Message::Response(Response::new_ok(
                    request.id,
                    serde_json::to_value(result).unwrap(),
                )))
                .map_err(|error| error.to_string())?;
        } else if request.method == ResolveCompletionItem::METHOD {
            let mut item: CompletionItem =
                serde_json::from_value(request.params).map_err(|error| error.to_string())?;
            if let Some(data) = item.data.clone() {
                let import = data.get("staple.import").and_then(|value| value.as_str());
                let name = data.get("staple.item").and_then(|value| value.as_str());
                let document_uri = data.get("staple.uri").and_then(|value| value.as_str());
                if let (Some(import), Some(name), Some(document_uri)) = (import, name, document_uri)
                {
                    let text = document_uri
                        .parse::<Uri>()
                        .ok()
                        .and_then(|uri| self.documents.get(&uri))
                        .map(|document| document.text.clone());
                    if let Some(text) = text {
                        item.additional_text_edits =
                            crate::lsp::completion::resolve_import_edits(&text, import, name);
                    }
                }
            }
            self.connection
                .sender
                .send(Message::Response(Response::new_ok(
                    request.id,
                    serde_json::to_value(item).unwrap(),
                )))
                .map_err(|error| error.to_string())?;
        } else if request.method == CodeActionRequest::METHOD {
            let params: CodeActionParams =
                serde_json::from_value(request.params).map_err(|error| error.to_string())?;
            let actions: CodeActionResponse = self
                .documents
                .get(&params.text_document.uri)
                .map(|document| import_code_actions(&params.text_document.uri, document, &params))
                .unwrap_or_default();
            self.connection
                .sender
                .send(Message::Response(Response::new_ok(
                    request.id,
                    serde_json::to_value(actions).unwrap(),
                )))
                .map_err(|error| error.to_string())?;
        } else if request.method == References::METHOD {
            let params: ReferenceParams =
                serde_json::from_value(request.params).map_err(|error| error.to_string())?;
            let result = reference_locations(&self.documents, &params);
            self.connection
                .sender
                .send(Message::Response(Response::new_ok(
                    request.id,
                    serde_json::to_value(result).unwrap(),
                )))
                .map_err(|error| error.to_string())?;
        } else if request.method == GotoDefinition::METHOD {
            let params: GotoDefinitionParams =
                serde_json::from_value(request.params).map_err(|error| error.to_string())?;
            let uri = &params.text_document_position_params.text_document.uri;
            let requested_position = params.text_document_position_params.position;
            let result = self.documents.get(uri).and_then(|document| {
                let offset = semantic::offset(&document.text, requested_position)?;
                let entry = document
                    .definition_entries
                    .iter()
                    .filter(|entry| entry.range.start <= offset && offset < entry.range.end)
                    .min_by_key(|entry| entry.range.end - entry.range.start)?;
                let origin_selection_range = lsp_range(&document.text, entry.range.clone());
                let links = entry
                    .targets
                    .iter()
                    .filter_map(|target| {
                        let is_entry = document
                            .last_resolved
                            .as_ref()
                            .is_some_and(|resolved| resolved.path == target.path);
                        let target_uri = if is_entry {
                            uri.clone()
                        } else {
                            path_to_uri(&target.path)?
                        };
                        let target_text = if is_entry || &target_uri == uri {
                            document.text.clone()
                        } else {
                            std::fs::read_to_string(&target.path).ok()?
                        };
                        Some(LocationLink {
                            origin_selection_range: Some(origin_selection_range),
                            target_uri,
                            target_range: lsp_range(&target_text, target.range.clone()),
                            target_selection_range: lsp_range(
                                &target_text,
                                target.selection_range.clone(),
                            ),
                        })
                    })
                    .collect::<Vec<_>>();
                (!links.is_empty()).then_some(GotoDefinitionResponse::Link(links))
            });
            self.connection
                .sender
                .send(Message::Response(Response::new_ok(
                    request.id,
                    serde_json::to_value(result).unwrap(),
                )))
                .map_err(|error| error.to_string())?;
        } else if request.method == SignatureHelpRequest::METHOD {
            let params: SignatureHelpParams =
                serde_json::from_value(request.params).map_err(|error| error.to_string())?;
            let position = params.text_document_position_params;
            let result = self
                .documents
                .get(&position.text_document.uri)
                .and_then(|document| {
                    let offset = semantic::offset(&document.text, position.position)?;
                    signature::help(&document.text, &document.hover_entries, offset)
                });
            self.connection
                .sender
                .send(Message::Response(Response::new_ok(
                    request.id,
                    serde_json::to_value(result).unwrap(),
                )))
                .map_err(|error| error.to_string())?;
        } else if request.method == HoverRequest::METHOD {
            let params: HoverParams =
                serde_json::from_value(request.params).map_err(|error| error.to_string())?;
            let uri = &params.text_document_position_params.text_document.uri;
            let requested_position = params.text_document_position_params.position;
            let result = self.documents.get(uri).and_then(|document| {
                let offset = semantic::offset(&document.text, requested_position)?;
                let width = document
                    .hover_entries
                    .iter()
                    .filter(|entry| entry.range.start <= offset && offset < entry.range.end)
                    .map(|entry| entry.range.end - entry.range.start)
                    .min()?;
                let mut entries = document
                    .hover_entries
                    .iter()
                    .filter(|entry| {
                        entry.range.start <= offset
                            && offset < entry.range.end
                            && entry.range.end - entry.range.start == width
                    })
                    .collect::<Vec<_>>();
                entries.sort_by(|left, right| {
                    left.signature
                        .cmp(&right.signature)
                        .then(left.documentation.cmp(&right.documentation))
                        .then(left.module.cmp(&right.module))
                });
                entries.dedup();
                let entry = entries.first()?;
                let (start_line, start_character) =
                    semantic::position(&document.text, entry.range.start);
                let (end_line, end_character) = semantic::position(&document.text, entry.range.end);
                let value = render_hover_markdown(&entries);
                Some(Hover {
                    contents: HoverContents::Markup(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value,
                    }),
                    range: Some(Range::new(
                        Position::new(start_line, start_character),
                        Position::new(end_line, end_character),
                    )),
                })
            });
            self.connection
                .sender
                .send(Message::Response(Response::new_ok(
                    request.id,
                    serde_json::to_value(result).unwrap(),
                )))
                .map_err(|error| error.to_string())?;
        } else {
            self.connection
                .sender
                .send(Message::Response(Response::new_err(
                    request.id,
                    lsp_server::ErrorCode::MethodNotFound as i32,
                    format!("unsupported request `{}`", request.method),
                )))
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn notification(&mut self, notification: Notification) -> Result<(), String> {
        match notification.method.as_str() {
            DidOpenTextDocument::METHOD => {
                let params: DidOpenTextDocumentParams = serde_json::from_value(notification.params)
                    .map_err(|error| error.to_string())?;
                let uri = params.text_document.uri;
                self.documents.insert(
                    uri.clone(),
                    Document {
                        text: params.text_document.text,
                        version: params.text_document.version,
                        semantic_tokens: Vec::new(),
                        hover_entries: Vec::new(),
                        definition_entries: Vec::new(),
                        last_analysis: None,
                        last_resolved: None,
                        reference_entries: Vec::new(),
                        last_typed: None,
                    },
                );
                self.analyze(&uri)?;
            }
            DidChangeTextDocument::METHOD => {
                if let Some(uri) = self.change(notification)? {
                    self.analyze(&uri)?;
                }
            }
            DidCloseTextDocument::METHOD => {
                let params: DidCloseTextDocumentParams =
                    serde_json::from_value(notification.params)
                        .map_err(|error| error.to_string())?;
                self.documents.remove(&params.text_document.uri);
                self.clear_diagnostics(&params.text_document.uri)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn analyze(&mut self, uri: &Uri) -> Result<(), String> {
        let Some(document) = self.documents.get(uri) else {
            return Ok(());
        };
        let text = document.text.clone();
        let version = document.version;
        let Some(path) = uri_to_path(uri) else {
            let tokens =
                semantic::tokens(&text, staple_syntax::parse(&text).ok().as_ref(), None, None);
            self.documents.get_mut(uri).unwrap().semantic_tokens = tokens;
            self.documents.get_mut(uri).unwrap().hover_entries.clear();
            self.documents
                .get_mut(uri)
                .unwrap()
                .definition_entries
                .clear();
            return self.publish(
                uri.clone(),
                vec![lsp_diagnostic(
                    &text,
                    0..0,
                    "Staple language analysis requires a file URI".to_owned(),
                )],
                Some(version),
            );
        };

        // A buffer that does not parse is analyzed with the regions that keep
        // it from parsing blanked out. Blanking keeps every offset, so results
        // for `analysis_text` apply to `text` as they are.
        let recovered = staple_syntax::parse_recovering(&text);
        let analysis_text = recovered.source;
        let parse_error = recovered.error;
        let parsed = recovered.module;
        let mut grouped: HashMap<Uri, Vec<lsp_types::Diagnostic>> = HashMap::new();
        if let Some(error) = &parse_error {
            grouped.entry(uri.clone()).or_default().push(lsp_diagnostic(
                &text,
                error.offset..error.offset,
                error.message.clone(),
            ));
        }
        let mut resolved_for_tokens = None;
        let mut typed_for_tokens = None;
        let mut hover_entries = Vec::new();
        let mut document_completion = None;
        let mut definition_entries = None;
        let mut reference_entries = Vec::new();
        let mut definition_path = path.clone();
        // The editor's own `parse` numbers `SyntaxId`s from zero, which only
        // lines up with the loaded program when this file was parsed first.
        // Once the program is loaded we re-parse the buffer starting from the
        // id the program assigned this module, so hover/definition/semantic
        // walks over the surface tree query the resolver with matching ids.
        let mut rebased_module: Option<staple_syntax::Module> = None;
        // Resolution and checking recover from errors, so a module with
        // errors is still analyzed; only the first failing phase's
        // diagnostics are published, since later ones mostly follow from it.
        let mut analyzed = false;
        let mut analysis_has_errors = parse_error.is_some();
        if let Some(module) = &parsed {
            match load_program(self.stdlib.as_deref(), &path, &analysis_text) {
                Err(error) if parse_error.is_none() => {
                    add_load_diagnostic(&mut grouped, error, uri, &text)
                }
                Err(_) => {}
                Ok(program) => {
                    let import_errors = program.import_errors().to_vec();
                    let loading_failed = parse_error.is_some() || !import_errors.is_empty();
                    if parse_error.is_none() {
                        for error in import_errors {
                            add_load_diagnostic(&mut grouped, error, uri, &text);
                        }
                    }
                    let (resolved, diagnostics) = self.resolve(program, &path, &analysis_text);
                    let resolution_failed = loading_failed || !diagnostics.is_empty();
                    if !loading_failed {
                        add_compiler_diagnostics(&mut grouped, diagnostics, uri, &text);
                    }
                    if let Some(resolved) = resolved {
                        analysis_has_errors |= resolution_failed;
                        definition_path = normalized_source_path(&path);
                        rebased_module =
                            rebased_surface(&resolved, &definition_path, module, &analysis_text);
                        let surface = rebased_module.as_ref().unwrap_or(module);
                        definition_entries = Some(definition::entries_at_path(
                            &definition_path,
                            surface,
                            &resolved,
                            None,
                        ));
                        let (typed, diagnostics) =
                            TypeChecker::new().check_recovering_or_return(resolved);
                        analysis_has_errors |= !diagnostics.is_empty();
                        if !resolution_failed {
                            add_compiler_diagnostics(&mut grouped, diagnostics, uri, &text);
                        }
                        let typed = match typed {
                            Ok(typed) => Some(Rc::new(typed)),
                            Err(resolved) => {
                                resolved_for_tokens = Some(resolved);
                                None
                            }
                        };
                        if let Some(typed) = &typed
                            && !analysis_has_errors
                        {
                            let warnings = staple_compiler::check_warnings(typed);
                            add_compiler_diagnostics(&mut grouped, warnings, uri, &text);
                        }
                        if let Some(typed) = typed {
                            let surface = rebased_module.as_ref().unwrap_or(module);
                            let index = definition::index_at_path(
                                &definition_path,
                                surface,
                                typed.resolved(),
                                Some(&typed),
                            );
                            definition_entries = Some(index.definitions);
                            reference_entries = index.references;
                            hover_entries =
                                hover::entries_at_path(&definition_path, surface, &typed);
                            let completion_index = crate::lsp::completion::index(surface, &typed);
                            typed_for_tokens = Some(typed);
                            document_completion = Some(completion_index);
                            analyzed = true;
                        }
                    }
                }
            }
        }

        let mut current_semantic = semantic::entries_at_path(
            &text,
            &definition_path,
            rebased_module.as_ref().or(parsed.as_ref()),
            resolved_for_tokens
                .as_ref()
                .or(typed_for_tokens.as_ref().map(|typed| typed.resolved())),
            typed_for_tokens.as_deref(),
        );
        let document = self.documents.get_mut(uri).unwrap();
        // Never mix IDs from a recovered program with those of the kept program.
        if (!analysis_has_errors || document.last_typed.is_none())
            && let Some(typed) = &typed_for_tokens
        {
            document.last_typed = Some(KeptAnalysis {
                typed: Rc::clone(typed),
                source: text.clone(),
                path: definition_path.clone(),
                references: reference_entries,
            });
        }
        document.reference_entries = document.last_typed.as_ref().map_or_else(Vec::new, |kept| {
            let change = TextChange::between(&kept.source, &text);
            kept.references
                .iter()
                .filter_map(|entry| remap_reference(entry, kept, &text, change))
                .collect()
        });
        if let Some(mut entries) = definition_entries {
            // Discarded regions have no entries of their own yet.
            if parse_error.is_some()
                && let Some(resolved) = &document.last_resolved
            {
                for entry in remap_definition_entries(&text, resolved) {
                    if !entries.iter().any(|current| current.range == entry.range) {
                        entries.push(entry);
                    }
                }
            }
            document.definition_entries = entries.clone();
            document.last_resolved = Some(ResolvedDefinitions {
                source: text.clone(),
                path: definition_path,
                entries,
            });
        } else if let Some(resolved) = &document.last_resolved {
            document.definition_entries = remap_definition_entries(&text, resolved);
        } else {
            document.definition_entries.clear();
        }
        if analyzed {
            if analysis_has_errors && let Some(previous) = &document.last_analysis {
                hover_entries = merge_hover_entries(&text, hover_entries, previous);
                if parse_error.is_some() {
                    current_semantic =
                        merge_semantic_entries(&text, current_semantic, previous, false);
                }
            }
            document.semantic_tokens = semantic::encode(&text, &current_semantic);
            document.hover_entries = hover_entries.clone();
            let parsed = match parse_error {
                Some(_) => document.last_analysis.take().map(|mut previous| {
                    previous.parsed.take().unwrap_or_else(|| Box::new(previous))
                }),
                None => None,
            };
            document.last_analysis = Some(Analysis {
                source: text.clone(),
                completion_index: document_completion
                    .expect("type-checked analysis builds completion data"),
                semantic_entries: current_semantic,
                hover_entries,
                parsed,
            });
        } else if let Some(previous) = &document.last_analysis {
            let merged_semantic = merge_semantic_entries(&text, current_semantic, previous, true);
            document.semantic_tokens = semantic::encode(&text, &merged_semantic);
            document.hover_entries = remap_hover_entries(&text, previous);
        } else {
            document.semantic_tokens = semantic::encode(&text, &current_semantic);
            document.hover_entries.clear();
        }

        let old = self.published_by_root.remove(uri).unwrap_or_default();
        let new = grouped.keys().cloned().collect::<HashSet<_>>();
        for stale in old.difference(&new) {
            self.publish(stale.clone(), Vec::new(), None)?;
        }
        for (diagnostic_uri, diagnostics) in grouped {
            let diagnostic_version = (diagnostic_uri == *uri).then_some(version);
            self.publish(diagnostic_uri, diagnostics, diagnostic_version)?;
        }
        self.published_by_root.insert(uri.clone(), new);
        Ok(())
    }

    /// Resolves an analysis's program: with compiled macros, without building
    /// any library; or leaving every call that needs a library unexpanded.
    fn resolve(
        &mut self,
        program: staple_compiler::Program,
        path: &Path,
        text: &str,
    ) -> (
        Option<staple_compiler::ResolvedModule>,
        Vec<StapleDiagnostic>,
    ) {
        match &mut self.macros {
            MacroSetup::Builds(macros) => {
                let source = macros::ProgramSource {
                    stdlib: self.stdlib.clone(),
                    path: path.to_path_buf(),
                    text: text.to_owned(),
                };
                macros.resolve(program, &source)
            }
            MacroSetup::Unavailable(reason) => {
                let backend =
                    staple_compiler::macro_build::UnavailableMacroBackend::new(reason.clone());
                staple_compiler::with_macro_backend(Box::new(backend), || {
                    NameResolver::new().resolve_program_recovering(program)
                })
            }
            #[cfg(test)]
            MacroSetup::Analysis => resolver().resolve_program_recovering(program),
        }
    }

    fn clear_diagnostics(&mut self, root: &Uri) -> Result<(), String> {
        if let Some(uris) = self.published_by_root.remove(root) {
            for uri in uris {
                self.publish(uri, Vec::new(), None)?;
            }
        }
        Ok(())
    }

    fn publish(
        &self,
        uri: Uri,
        diagnostics: Vec<lsp_types::Diagnostic>,
        version: Option<i32>,
    ) -> Result<(), String> {
        let params = PublishDiagnosticsParams::new(uri, diagnostics, version);
        self.connection
            .sender
            .send(Message::Notification(Notification::new(
                PublishDiagnostics::METHOD.to_owned(),
                params,
            )))
            .map_err(|error| error.to_string())
    }
}

/// Adds the previous analysis's semantic entries for unchanged text to
/// `current`. With `replace`, they take the place of current entries for the
/// same range; otherwise they only fill text no current entry covers.
fn merge_semantic_entries(
    source: &str,
    current: Vec<SemanticEntry>,
    previous: &Analysis,
    replace: bool,
) -> Vec<SemanticEntry> {
    let change = TextChange::between(&previous.source, source);
    let mut covered = current
        .iter()
        .map(|entry| entry.start..entry.end)
        .collect::<Vec<_>>();
    covered.sort_by_key(|range| range.start);
    let mut merged = current
        .into_iter()
        .map(|entry| ((entry.start, entry.end), entry))
        .collect::<HashMap<_, _>>();
    for entry in &previous.semantic_entries {
        if entry.token_type > semantic::PROPERTY {
            continue;
        }
        let Some((start, end)) = change.remap(entry.start, entry.end) else {
            continue;
        };
        if previous.source.get(entry.start..entry.end) != source.get(start..end) {
            continue;
        }
        let entry = SemanticEntry {
            start,
            end,
            token_type: entry.token_type,
            modifiers: entry.modifiers,
        };
        if replace {
            merged.insert((start, end), entry);
        } else {
            let before = covered.partition_point(|range| range.start < end);
            if before == 0 || covered[before - 1].end <= start {
                merged.insert((start, end), entry);
            }
        }
    }
    let mut entries = merged.into_values().collect::<Vec<_>>();
    entries.sort_by_key(|entry| (entry.start, entry.end));
    entries
}

/// Renders the hover popup markdown for the entries that cover a position.
/// rust-analyzer style: when an entry names its defining module, that module
/// path gets its own fenced block above the signature's fenced block.
fn render_hover_markdown(entries: &[&HoverEntry]) -> String {
    entries
        .iter()
        .map(|entry| {
            let mut rendered = String::new();
            if let Some(module) = &entry.module {
                rendered.push_str("```staple\n");
                rendered.push_str(module);
                rendered.push_str("\n```\n\n");
            }
            rendered.push_str("```staple\n");
            rendered.push_str(&entry.signature);
            rendered.push_str("\n```");
            if let Some(instantiation) = &entry.instantiation {
                rendered.push_str("\ninstantiated to:\n```staple\n");
                rendered.push_str(instantiation);
                rendered.push_str("\n```");
            }
            if !entry.documentation.is_empty() {
                rendered.push_str("\n\n");
                rendered.push_str(&entry.documentation.join("\n"));
            }
            rendered
        })
        .collect::<Vec<_>>()
        .join("\n\n---\n\n")
}

/// Replaces the hover entries a module with errors could only type as
/// `<error>` with the previous analysis's entries for the same unchanged text.
fn merge_hover_entries(
    source: &str,
    current: Vec<HoverEntry>,
    previous: &Analysis,
) -> Vec<HoverEntry> {
    let remapped = remap_hover_entries(source, previous);
    let mut merged = current
        .into_iter()
        .filter(|entry| {
            !entry.signature.contains("<error>")
                || !remapped
                    .iter()
                    .any(|previous| previous.range == entry.range)
        })
        .collect::<Vec<_>>();
    for entry in remapped {
        if !merged.iter().any(|current| current.range == entry.range) {
            merged.push(entry);
        }
    }
    merged
}

fn remap_hover_entries(source: &str, previous: &Analysis) -> Vec<HoverEntry> {
    let change = TextChange::between(&previous.source, source);
    previous
        .hover_entries
        .iter()
        .filter_map(|entry| {
            let (start, end) = change.remap(entry.range.start, entry.range.end)?;
            let range = start..end;
            (previous.source.get(entry.range.clone())? == source.get(range.clone())?).then(|| {
                HoverEntry {
                    range,
                    signature: entry.signature.clone(),
                    documentation: entry.documentation.clone(),
                    module: entry.module.clone(),
                    instantiation: entry.instantiation.clone(),
                }
            })
        })
        .collect()
}

/// Maps a reference in `kept`'s source to `source`, which `change` turns it
/// into.
fn remap_reference(
    entry: &definition::ReferenceEntry,
    kept: &KeptAnalysis,
    source: &str,
    change: TextChange,
) -> Option<definition::ReferenceEntry> {
    let (start, end) = change.remap(entry.range.start, entry.range.end)?;
    let range = start..end;
    if kept.source.get(entry.range.clone())? != source.get(range.clone())? {
        return None;
    }
    Some(definition::ReferenceEntry {
        range,
        ..entry.clone()
    })
}

fn reference_locations(
    documents: &HashMap<Uri, Document>,
    params: &ReferenceParams,
) -> Option<Vec<Location>> {
    let uri = &params.text_document_position.text_document.uri;
    let document = documents.get(uri)?;
    let kept = document.last_typed.as_ref()?;
    let offset = semantic::offset(&document.text, params.text_document_position.position)?;
    let selected = document
        .reference_entries
        .iter()
        .filter(|entry| entry.range.contains(&offset))
        .min_by_key(|entry| entry.range.len())?;
    if selected.definitions.is_empty() {
        return None;
    }
    let resolved = kept.typed.resolved();
    let targets = definition::declaration_targets(resolved);
    // Derive the stdlib directory from the loaded program, including when the
    // server used the default library location rather than an explicit flag.
    let std_root = resolved.program().standard_library_core().and_then(|id| {
        resolved
            .program()
            .module(id)
            .path
            .parent()
            .map(Path::to_owned)
    });
    let in_std = |path: &Path| std_root.as_ref().is_some_and(|root| path.starts_with(root));
    let include_std = in_std(&kept.path);
    let mut entries = document.reference_entries.clone();
    entries.extend(definition::references_in_program(
        resolved,
        Some(&kept.typed),
        |source| source.path != kept.path && (include_std || !in_std(&source.path)),
    ));
    let declarations = selected
        .definitions
        .iter()
        .filter_map(|id| targets.get(id))
        .map(|target| (target.path.clone(), target.selection_range.clone()))
        .collect::<Vec<_>>();
    let mut hits = entries
        .into_iter()
        .filter(|entry| {
            entry
                .definitions
                .iter()
                .any(|id| selected.definitions.contains(id))
        })
        .map(|entry| (entry.path, entry.range))
        .collect::<Vec<_>>();
    // Declaration positions belong to the kept source and need the same edit
    // mapping as uses before includeDeclaration can be applied.
    let declarations = declarations
        .into_iter()
        .filter_map(|(path, range)| {
            if path == kept.path {
                let entry = definition::ReferenceEntry {
                    path,
                    range,
                    definitions: Vec::new(),
                };
                let change = TextChange::between(&kept.source, &document.text);
                let mapped = remap_reference(&entry, kept, &document.text, change)?;
                Some((mapped.path, mapped.range))
            } else {
                Some((path, range))
            }
        })
        .collect::<Vec<_>>();
    if params.context.include_declaration {
        hits.extend(declarations);
    } else {
        hits.retain(|hit| !declarations.contains(hit));
    }
    let mut locations = hits
        .into_iter()
        .filter_map(|(path, range)| {
            let target_uri = if path == kept.path {
                uri.clone()
            } else {
                path_to_uri(&path)?
            };
            let open = documents.get(&target_uri).or_else(|| {
                documents
                    .iter()
                    .find(|(uri, _)| {
                        uri_to_path(uri).is_some_and(|p| normalized_source_path(&p) == path)
                    })
                    .map(|(_, document)| document)
            });
            let text = match open {
                Some(document) => document.text.clone(),
                None => std::fs::read_to_string(&path).ok()?,
            };
            // Aliases can differ from the cursor spelling. Compare each hit
            // with its own saved token when another open buffer is dirty.
            let name = text.get(range.clone())?;
            if path != kept.path && open.is_some() {
                let saved = std::fs::read_to_string(&path).ok()?;
                if saved.get(range.clone())? != name {
                    return None;
                }
            }
            Some(Location {
                uri: target_uri,
                range: lsp_range(&text, range),
            })
        })
        .collect::<Vec<_>>();
    locations.sort_by(|a, b| {
        a.uri
            .as_str()
            .cmp(b.uri.as_str())
            .then(a.range.start.line.cmp(&b.range.start.line))
            .then(a.range.start.character.cmp(&b.range.start.character))
            .then(a.range.end.line.cmp(&b.range.end.line))
            .then(a.range.end.character.cmp(&b.range.end.character))
    });
    locations.dedup();
    (!locations.is_empty()).then_some(locations)
}

fn remap_definition_entries(source: &str, resolved: &ResolvedDefinitions) -> Vec<DefinitionEntry> {
    let change = TextChange::between(&resolved.source, source);
    resolved
        .entries
        .iter()
        .filter_map(|entry| {
            let (start, end) = change.remap(entry.range.start, entry.range.end)?;
            let range = start..end;
            if resolved.source.get(entry.range.clone())? != source.get(range.clone())? {
                return None;
            }
            let targets = entry
                .targets
                .iter()
                .filter_map(|target| {
                    if target.path != resolved.path {
                        return Some(target.clone());
                    }
                    let (range_start, range_end) =
                        change.remap(target.range.start, target.range.end)?;
                    let (selection_start, selection_end) =
                        change.remap(target.selection_range.start, target.selection_range.end)?;
                    Some(definition::DefinitionTarget {
                        path: target.path.clone(),
                        range: range_start..range_end,
                        selection_range: selection_start..selection_end,
                    })
                })
                .collect::<Vec<_>>();
            (!targets.is_empty()).then_some(DefinitionEntry { range, targets })
        })
        .collect()
}

/// "Import `name` from `module`" quick fixes for the unknown-name diagnostics
/// the client passed in `params.context`. Candidate modules come from the last
/// analysis's cross-module index, so this needs one prior analysis of the
/// file's package to have got as far as type checking.
fn import_code_actions(
    uri: &Uri,
    document: &Document,
    params: &CodeActionParams,
) -> CodeActionResponse {
    if let Some(only) = &params.context.only
        && !only.contains(&CodeActionKind::QUICKFIX)
    {
        return Vec::new();
    }
    let Some(previous) = document.last_analysis.as_ref() else {
        return Vec::new();
    };

    let mut actions = Vec::new();
    let mut seen = HashSet::new();
    for diagnostic in &params.context.diagnostics {
        if !diagnostic.message.starts_with("unknown ") {
            continue;
        }
        let Some(name) = diagnostic.message.split('`').nth(1) else {
            continue;
        };
        let modules = previous.completion_index.modules_exporting(name);
        let preferred = modules.len() == 1;
        for module_path in modules {
            let title = format!("Import `{name}` from `{module_path}`");
            if !seen.insert(title.clone()) {
                continue;
            }
            let Some(edits) =
                crate::lsp::completion::resolve_import_edits(&document.text, &module_path, name)
            else {
                continue;
            };
            if edits.is_empty() {
                continue;
            }
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title,
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diagnostic.clone()]),
                edit: Some(WorkspaceEdit {
                    changes: Some(HashMap::from([(uri.clone(), edits)])),
                    document_changes: None,
                    change_annotations: None,
                }),
                command: None,
                is_preferred: preferred.then_some(true),
                disabled: None,
                data: None,
            }));
        }
    }
    actions
}

fn lsp_range(source: &str, range: std::ops::Range<usize>) -> Range {
    let (start_line, start_character) = semantic::position(source, range.start.min(source.len()));
    let (end_line, end_character) = semantic::position(source, range.end.min(source.len()));
    Range::new(
        Position::new(start_line, start_character),
        Position::new(end_line, end_character),
    )
}

#[derive(Debug, Clone, Copy)]
struct TextChange {
    unchanged_prefix: usize,
    old_suffix_start: usize,
    new_suffix_start: usize,
}

fn completion_receiver(text: &str, offset: usize) -> Option<(usize, bool, &str)> {
    let before_cursor = text.get(..offset)?;
    let line_start = before_cursor.rfind('\n').map_or(0, |index| index + 1);
    let line = &before_cursor[line_start..];
    let pipe = line.rfind("|>");
    let dot = line.rfind('.');
    let (separator, width, qualified) = match (pipe, dot) {
        (Some(pipe), Some(dot)) if dot > pipe => (dot, 1, true),
        (Some(pipe), _) => (pipe, 2, false),
        (None, Some(dot)) => (dot, 1, true),
        _ => return None,
    };
    let prefix = &line[separator + width..];
    let prefix = if qualified {
        prefix
    } else {
        prefix.trim_start()
    };
    if prefix
        .chars()
        .all(|character| character == '_' || character.is_alphanumeric())
        && separator > 0
    {
        let receiver_text = line[..separator].trim_end();
        let receiver_end = line_start + receiver_text.len();
        let receiver = receiver_text
            .rsplit_once(|character: char| {
                !(character == '_' || character == '.' || character.is_alphanumeric())
            })
            .map_or(receiver_text, |(_, receiver)| receiver);
        Some((receiver_end, qualified, receiver))
    } else {
        None
    }
}

impl TextChange {
    fn between(old: &str, new: &str) -> Self {
        let mut prefix = old
            .as_bytes()
            .iter()
            .zip(new.as_bytes())
            .take_while(|(left, right)| left == right)
            .count();
        while !old.is_char_boundary(prefix) || !new.is_char_boundary(prefix) {
            prefix -= 1;
        }

        let maximum_suffix = old.len().saturating_sub(prefix).min(new.len() - prefix);
        let mut suffix = old
            .as_bytes()
            .iter()
            .rev()
            .zip(new.as_bytes().iter().rev())
            .take(maximum_suffix)
            .take_while(|(left, right)| left == right)
            .count();
        while !old.is_char_boundary(old.len() - suffix) || !new.is_char_boundary(new.len() - suffix)
        {
            suffix -= 1;
        }

        Self {
            unchanged_prefix: prefix,
            old_suffix_start: old.len() - suffix,
            new_suffix_start: new.len() - suffix,
        }
    }

    fn old_offset(self, new_offset: usize) -> usize {
        if new_offset <= self.unchanged_prefix {
            new_offset
        } else if new_offset >= self.new_suffix_start {
            self.old_suffix_start + (new_offset - self.new_suffix_start)
        } else {
            self.unchanged_prefix
        }
    }

    fn remap(self, start: usize, end: usize) -> Option<(usize, usize)> {
        if end <= self.unchanged_prefix {
            Some((start, end))
        } else if start >= self.old_suffix_start {
            Some((
                self.new_suffix_start + start - self.old_suffix_start,
                self.new_suffix_start + end - self.old_suffix_start,
            ))
        } else {
            None
        }
    }
}

fn add_load_diagnostic(
    grouped: &mut HashMap<Uri, Vec<lsp_types::Diagnostic>>,
    error: staple_compiler::LoadDiagnostic,
    entry_uri: &Uri,
    entry_text: &str,
) {
    let uri = error
        .source
        .as_deref()
        .and_then(path_to_uri)
        .unwrap_or_else(|| entry_uri.clone());
    let source = source_for(&uri, entry_uri, entry_text);
    grouped.entry(uri).or_default().push(lsp_diagnostic(
        &source,
        error.range.unwrap_or(0..0),
        error.message,
    ));
}

fn add_compiler_diagnostics(
    grouped: &mut HashMap<Uri, Vec<lsp_types::Diagnostic>>,
    diagnostics: Vec<StapleDiagnostic>,
    entry_uri: &Uri,
    entry_text: &str,
) {
    for diagnostic in diagnostics {
        let (uri, range) = match diagnostic.span {
            Span::User { source, range, .. } => (
                source
                    .as_deref()
                    .and_then(|source| path_to_uri(Path::new(source)))
                    .unwrap_or_else(|| entry_uri.clone()),
                range,
            ),
            Span::Compiler => (entry_uri.clone(), 0..0),
        };
        let source = source_for(&uri, entry_uri, entry_text);
        let mut converted = lsp_diagnostic(&source, range, diagnostic.message);
        converted.severity = Some(match diagnostic.severity {
            Severity::Error => DiagnosticSeverity::ERROR,
            Severity::Warning => DiagnosticSeverity::WARNING,
            Severity::Information => DiagnosticSeverity::INFORMATION,
        });
        converted.code = diagnostic
            .code
            .map(|code| lsp_types::NumberOrString::String(code.name().to_owned()));
        if diagnostic.code == Some(DiagnosticCode::UnusedVariables) {
            converted.tags = Some(vec![lsp_types::DiagnosticTag::UNNECESSARY]);
        }
        grouped.entry(uri).or_default().push(converted);
    }
}

fn lsp_diagnostic(
    source: &str,
    range: std::ops::Range<usize>,
    message: String,
) -> lsp_types::Diagnostic {
    let start = range.start.min(source.len());
    let end = range.end.min(source.len()).max(start);
    let range = trim_diagnostic_range(source, start..end);
    let start = range.start;
    let end = range.end;
    let (start_line, start_character) = semantic::position(source, start);
    let (end_line, end_character) = semantic::position(source, end);
    lsp_types::Diagnostic {
        range: Range::new(
            Position::new(start_line, start_character),
            Position::new(end_line, end_character),
        ),
        severity: Some(DiagnosticSeverity::ERROR),
        source: Some("staple".to_owned()),
        message,
        ..lsp_types::Diagnostic::default()
    }
}

fn trim_diagnostic_range(source: &str, range: std::ops::Range<usize>) -> std::ops::Range<usize> {
    let Some(text) = source.get(range.clone()) else {
        return range;
    };
    let leading = text.len() - text.trim_start_matches(char::is_whitespace).len();
    let trailing = text.len() - text.trim_end_matches(char::is_whitespace).len();
    if leading + trailing >= text.len() {
        range
    } else {
        range.start + leading..range.end - trailing
    }
}

fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    if uri.scheme().map(|scheme| scheme.as_str()) != Some("file") {
        return None;
    }
    let bytes = percent_decode(uri.path().as_str())?;
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

fn path_to_uri(path: &Path) -> Option<Uri> {
    if !path.is_absolute() {
        return None;
    }
    format!("file://{}", percent_encode(&path.to_string_lossy()))
        .parse()
        .ok()
}

fn percent_decode(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex(*bytes.get(index + 1)?)?;
            let low = hex(*bytes.get(index + 2)?)?;
            decoded.push(high * 16 + low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Some(decoded)
}

fn hex(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn source_for(uri: &Uri, entry_uri: &Uri, entry_text: &str) -> String {
    if uri == entry_uri {
        return entry_text.to_owned();
    }
    uri_to_path(uri)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default()
}

/// Loads the program an analysis of `path` checks, with `text` as the file's
/// contents: from its package when it is in one, else on its own.
fn load_program(
    stdlib: Option<&Path>,
    path: &Path,
    text: &str,
) -> Result<staple_compiler::Program, staple_compiler::LoadDiagnostic> {
    let mut loader = ProgramLoader::new().recovering_imports();
    if let Some(stdlib) = stdlib {
        loader = loader.with_standard_library_root(stdlib);
    }
    let config = package_config(path);
    let use_package_graph = config
        .as_ref()
        .is_some_and(|config| !is_standard_library_source(config, path));
    if use_package_graph && let Some(config) = &config {
        loader = loader.with_package_graph(config.clone());
    }
    match use_package_graph {
        true => loader.load_package_graph_source_at(path, text),
        false => loader.load_source_at(path, text),
    }
}

/// A resolver for tests that resolves as the server's analyses do: with the
/// libraries the tests' macro cache has, building none. The standard
/// library's is built first.
#[cfg(test)]
fn resolver() -> TestResolver {
    TestResolver { building: false }
}

/// A resolver for tests that builds every macro library it needs, sharing
/// the tests' macro cache.
#[cfg(test)]
fn building_resolver() -> TestResolver {
    TestResolver { building: true }
}

#[cfg(test)]
struct TestResolver {
    building: bool,
}

#[cfg(test)]
impl TestResolver {
    fn resolve_program(
        self,
        program: staple_compiler::Program,
    ) -> Result<staple_compiler::ResolvedModule, Vec<StapleDiagnostic>> {
        self.run(|resolver| resolver.resolve_program(program))
    }

    fn resolve_program_recovering(
        self,
        program: staple_compiler::Program,
    ) -> (
        Option<staple_compiler::ResolvedModule>,
        Vec<StapleDiagnostic>,
    ) {
        self.run(|resolver| resolver.resolve_program_recovering(program))
    }

    fn run<T>(self, resolve: impl FnOnce(NameResolver) -> T) -> T {
        let resolver = NameResolver::new();
        let config = MacroBuildConfig::for_embedding().expect("tests have a macro server");
        if self.building {
            return resolve(resolver.with_macro_build(config));
        }
        build_standard_library();
        let backend = staple_compiler::macro_build::CompiledMacroBackend::for_analysis(
            config,
            staple_compiler::macro_build::LibraryRecord::default(),
        )
        .expect("tests have a macro server");
        staple_compiler::with_macro_backend(Box::new(backend), || resolve(resolver))
    }
}

/// Builds the standard library's macros into the tests' macro cache, once
/// per process.
#[cfg(test)]
fn build_standard_library() {
    static BUILT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    BUILT.get_or_init(|| {
        let stdlib = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("stdlib");
        let path = std::env::temp_dir().join("staple-lsp-standard-library.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(stdlib)
            .load_source_at(&path, "let value: I32 = 1\n")
            .unwrap();
        building_resolver().resolve_program(program).unwrap();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::notification::{Exit, Initialized};
    use lsp_types::request::{Initialize, Shutdown};
    use std::time::Duration;

    #[test]
    fn projects_expanded_macro_argument_features_to_the_call_site() {
        let source = concat!(
            "use std.syntax.(parse_quote, Expr, Ident)\n",
            "def target = () => 1\n",
            "macro invoke: Ident -> Expr = name: Ident => parse_quote { $name () }\n",
            "macro discard: Expr -> Expr = _: Expr => parse_quote { 1 }\n",
            "let result = invoke target\n",
            "let ignored = discard target\n",
        );
        let path = std::env::temp_dir().join("staple-lsp-macro-argument-features.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let surface = staple_syntax::parse(source).unwrap();
        let analysis_path = typed
            .resolved()
            .program()
            .module(typed.resolved().program().entry())
            .path
            .clone();
        let argument_start = source.find("invoke target").unwrap() + "invoke ".len();
        let argument_range = argument_start..argument_start + "target".len();
        let discarded_start = source.rfind("target").unwrap();
        let discarded_range = discarded_start..discarded_start + "target".len();
        let declaration_start = source.find("target").unwrap();

        let semantics = semantic::entries_at_path(
            source,
            &analysis_path,
            Some(&surface),
            Some(typed.resolved()),
            Some(&typed),
        );
        assert!(
            semantics.iter().any(|entry| {
                entry.start == argument_range.start
                    && entry.end == argument_range.end
                    && entry.token_type == semantic::FUNCTION
            }),
            "semantic entries: {semantics:?}"
        );

        let hovers = hover::entries_at_path(&analysis_path, &surface, &typed);
        assert!(
            hovers.iter().any(|entry| {
                entry.range == argument_range && entry.signature.contains("target")
            }),
            "hover entries: {hovers:?}"
        );

        let definitions =
            definition::entries_at_path(&analysis_path, &surface, typed.resolved(), Some(&typed));
        assert!(
            definitions.iter().any(|entry| {
                entry.range == argument_range
                    && entry.targets.iter().any(|target| {
                        target.selection_range.start == declaration_start
                            && &source[target.selection_range.clone()] == "target"
                    })
            }),
            "definition entries: {definitions:?}"
        );
        assert!(!semantics.iter().any(|entry| {
            entry.start == discarded_range.start
                && entry.end == discarded_range.end
                && entry.token_type == semantic::FUNCTION
        }));
        assert!(
            !hovers.iter().any(|entry| {
                entry.range == discarded_range && entry.signature.contains("target")
            })
        );
        assert!(
            !definitions
                .iter()
                .any(|entry| entry.range == discarded_range)
        );
    }

    #[test]
    fn projects_type_and_pattern_arguments_through_raw_quotes() {
        let source = concat!(
            "use std.syntax.(quote, Expr, Type, Pattern)\n",
            "macro bind = (pattern: Pattern; ty: Type; value: Expr) => quote { let $pattern: $ty = $value }\n",
            "macro destructure = (pattern: Pattern; value: Expr) => quote { let $pattern = $value }\n",
            "bind pair ((I32, I32)) (20, 22)\n",
            "destructure ((left, right)) pair\n",
        );
        let path = std::env::temp_dir().join("staple-lsp-raw-macro-argument-features.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let surface = staple_syntax::parse(source).unwrap();
        let analysis_path = typed
            .resolved()
            .program()
            .module(typed.resolved().program().entry())
            .path
            .clone();
        let pair_declaration = source.find("bind pair").unwrap() + "bind ".len();
        let pair_reference = source.rfind("pair").unwrap();
        let left = source.rfind("left").unwrap();
        let i32 = source.find("((I32").unwrap() + 2;

        let semantics = semantic::entries_at_path(
            source,
            &analysis_path,
            Some(&surface),
            Some(typed.resolved()),
            Some(&typed),
        );
        for (start, kind) in [
            (pair_declaration, semantic::VARIABLE),
            (pair_reference, semantic::VARIABLE),
            (left, semantic::VARIABLE),
            (i32, semantic::TYPE),
        ] {
            assert!(
                semantics
                    .iter()
                    .any(|entry| entry.start == start && entry.token_type == kind),
                "missing semantic entry at {start}: {semantics:?}"
            );
        }

        let hovers = hover::entries_at_path(&analysis_path, &surface, &typed);
        for start in [pair_declaration, pair_reference, left, i32] {
            assert!(
                hovers.iter().any(|entry| entry.range.start == start),
                "missing hover at {start}: {hovers:?}"
            );
        }

        let definitions =
            definition::entries_at_path(&analysis_path, &surface, typed.resolved(), Some(&typed));
        assert!(
            definitions.iter().any(|entry| {
                entry.range.start == pair_reference
                    && entry
                        .targets
                        .iter()
                        .any(|target| target.selection_range.start == pair_declaration)
            }),
            "definition entries: {definitions:?}"
        );
        for start in [pair_declaration, left, i32] {
            assert!(
                definitions.iter().any(|entry| entry.range.start == start),
                "missing definition at {start}: {definitions:?}"
            );
        }
    }

    #[test]
    fn parses_server_options() {
        assert_eq!(
            parse_options(Vec::<std::ffi::OsString>::new()).unwrap(),
            None
        );
        assert_eq!(
            parse_options(["--stdlib".into(), "/tmp/stdlib".into()]).unwrap(),
            Some(PathBuf::from("/tmp/stdlib")),
        );
        assert_eq!(parse_options(["--stdio".into()]).unwrap(), None);
        assert_eq!(
            parse_options(["--stdio".into(), "--stdlib".into(), "/tmp/stdlib".into(),]).unwrap(),
            Some(PathBuf::from("/tmp/stdlib")),
        );
    }

    #[test]
    fn preserves_unchanged_successful_semantics_and_hover_after_an_edit() {
        let old = "def good = () => 1\ngood\n";
        let new = "def good = () => 1\nbroken ???\ngood\n";
        let declaration = old.find("good").unwrap();
        let reference = old.rfind("good").unwrap();
        let previous = Analysis {
            source: old.to_owned(),
            completion_index: CompletionIndex::default(),
            parsed: None,
            semantic_entries: vec![
                SemanticEntry {
                    start: declaration,
                    end: declaration + 4,
                    token_type: semantic::FUNCTION,
                    modifiers: 0,
                },
                SemanticEntry {
                    start: reference,
                    end: reference + 4,
                    token_type: semantic::FUNCTION,
                    modifiers: 0,
                },
            ],
            hover_entries: vec![HoverEntry {
                range: reference..reference + 4,
                signature: "def good: () -> I32".to_owned(),
                documentation: Vec::new(),
                module: None,
                instantiation: None,
            }],
        };

        let semantics = merge_semantic_entries(new, Vec::new(), &previous, true);
        assert_eq!(semantics.len(), 2);
        assert!(
            semantics
                .iter()
                .all(|entry| entry.token_type == semantic::FUNCTION)
        );
        assert!(
            semantics
                .iter()
                .all(|entry| &new[entry.start..entry.end] == "good")
        );

        let hover = remap_hover_entries(new, &previous);
        assert_eq!(hover.len(), 1);
        assert_eq!(&new[hover[0].range.clone()], "good");
        assert_eq!(hover[0].signature, "def good: () -> I32");
        assert_eq!(hover[0].module, previous.hover_entries[0].module);
    }

    #[test]
    fn hover_markdown_leads_with_a_fenced_module_path() {
        let with_module = HoverEntry {
            range: 0..1,
            signature: "def println: String -> () / IO".to_owned(),
            documentation: vec!["Prints a line.".to_owned()],
            module: Some("std.io".to_owned()),
            instantiation: None,
        };
        let rendered = render_hover_markdown(&[&with_module]);
        assert_eq!(
            rendered,
            "```staple\nstd.io\n```\n\n```staple\ndef println: String -> () / IO\n```\n\nPrints a line."
        );
        assert!(rendered.starts_with("```staple\nstd.io\n```\n\n```staple"));

        let without_module = HoverEntry {
            range: 0..1,
            signature: "let x: I32".to_owned(),
            documentation: Vec::new(),
            module: None,
            instantiation: None,
        };
        assert_eq!(
            render_hover_markdown(&[&without_module]),
            "```staple\nlet x: I32\n```"
        );

        let instantiated = HoverEntry {
            range: 0..1,
            signature: "def identity: <T> move T -> T".to_owned(),
            documentation: Vec::new(),
            module: Some("example".to_owned()),
            instantiation: Some("identity: move I32 -> I32".to_owned()),
        };
        assert_eq!(
            render_hover_markdown(&[&instantiated]),
            "```staple\nexample\n```\n\n```staple\ndef identity: <T> move T -> T\n```\n\
             instantiated to:\n```staple\nidentity: move I32 -> I32\n```"
        );
    }

    #[test]
    fn definition_ranges_use_utf16_and_crlf_positions() {
        let source = "😀\r\nlet café = 1\r\ncafé\r\n";
        let declaration = source.find("café").unwrap();
        let reference = source.rfind("café").unwrap();
        assert_eq!(
            lsp_range(source, declaration..declaration + "café".len()),
            Range::new(Position::new(1, 4), Position::new(1, 8))
        );
        assert_eq!(
            lsp_range(source, reference..reference + "café".len()),
            Range::new(Position::new(2, 0), Position::new(2, 4))
        );
    }

    #[test]
    fn diagnostics_do_not_include_preceding_blank_lines() {
        let source = concat!(
            "macro what: Expr -> Expr = x => parse_quote {$x}\n",
            "\n",
            "\n",
            "missing\n",
            "\n",
            "def main = () => ()\n",
        );
        let path = std::env::temp_dir().join("staple-diagnostic-leading-trivia.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let diagnostics = resolver().resolve_program(program).unwrap_err();
        let diagnostic = diagnostics
            .into_iter()
            .find(|diagnostic| diagnostic.message.contains("missing"))
            .expect("missing name diagnostic");
        let Span::User { range, .. } = diagnostic.span else {
            panic!("expected a source diagnostic")
        };
        assert!(range.start < source.find("missing").unwrap());
        let diagnostic = lsp_diagnostic(source, range, diagnostic.message);

        assert_eq!(
            diagnostic.range,
            Range::new(Position::new(3, 0), Position::new(3, 7))
        );
    }

    #[test]
    fn analyzes_an_empty_open_package_root_against_its_own_source() {
        let root = std::env::temp_dir().join(format!(
            "staple-lsp-empty-package-root-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("staple.kdl"), "package \"example\"\n").unwrap();
        std::fs::write(root.join("src/main.sta"), "42\n").unwrap();
        std::fs::write(root.join("src/root.sta"), "").unwrap();
        let root_path = std::fs::canonicalize(root.join("src/root.sta")).unwrap();
        let uri = path_to_uri(&root_path).unwrap();
        let (connection, _client) = Connection::memory();
        let mut server = Server {
            connection,
            documents: HashMap::from([(
                uri.clone(),
                Document {
                    text: String::new(),
                    version: 1,
                    ..Document::default()
                },
            )]),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Analysis,
            stdlib: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            ),
        };

        server
            .analyze(&uri)
            .expect("an empty opened root module should not project entry ranges onto itself");
        assert!(server.documents[&uri].semantic_tokens.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn analyzes_an_open_standard_library_module_from_its_package() {
        let stdlib = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("stdlib");
        let path = std::fs::canonicalize(stdlib.join("std/flow.sta")).unwrap();
        let source = std::fs::read_to_string(&path).unwrap();
        let uri = path_to_uri(&path).unwrap();
        let (connection, _client) = Connection::memory();
        let mut server = Server {
            connection,
            documents: HashMap::from([(
                uri.clone(),
                Document {
                    text: source.clone(),
                    version: 1,
                    ..Document::default()
                },
            )]),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Analysis,
            stdlib: Some(stdlib),
        };

        server.analyze(&uri).unwrap();

        let document = &server.documents[&uri];
        let imported = source.find("Expr").unwrap();
        assert!(
            document
                .hover_entries
                .iter()
                .any(|entry| { entry.range.start <= imported && imported < entry.range.end })
        );
        assert!(
            document
                .definition_entries
                .iter()
                .any(|entry| { entry.range.start <= imported && imported < entry.range.end })
        );
    }

    #[test]
    fn hover_and_semantics_track_a_macro_call_in_a_non_first_package_module() {
        // `main.sta` is parsed after the package-root module, so the editor's
        // own `parse` numbers its `SyntaxId`s below the ones the program gave
        // it. Without realigning them, hover on the `when` macro call reported
        // a neighbouring node's type (`I32`) and the semantic classifier
        // mislabelled the token.
        let root = std::env::temp_dir().join(format!(
            "staple-lsp-macro-call-shift-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("staple.kdl"), "package \"hello_world\"\n").unwrap();
        std::fs::write(root.join("src/root.sta"), "/// Test docs\npub mod").unwrap();
        let source = concat!(
            "use std.io.println\n",
            "\n",
            "let x = 3\n",
            "let y: I32 = x + 30\n",
            "\n",
            "when {\n",
            "    True => println \"123\"\n",
            "}\n",
            "\n",
            "println \"Hello, world!\"\n",
        );
        std::fs::write(root.join("src/main.sta"), source).unwrap();
        let path = std::fs::canonicalize(root.join("src/main.sta")).unwrap();
        let uri = path_to_uri(&path).unwrap();
        let (connection, _client) = Connection::memory();
        let mut server = Server {
            connection,
            documents: HashMap::from([(
                uri.clone(),
                Document {
                    text: source.to_owned(),
                    version: 1,
                    ..Document::default()
                },
            )]),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Analysis,
            stdlib: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            ),
        };

        server.analyze(&uri).unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        let document = &server.documents[&uri];
        let when = source.find("when {").unwrap();

        let hover = document
            .hover_entries
            .iter()
            .find(|entry| entry.range.start <= when && when < entry.range.end)
            .unwrap_or_else(|| panic!("no hover entry for `when`: {:?}", document.hover_entries));
        assert!(
            hover.signature.contains("macro") && hover.signature.contains("when"),
            "`when` hover should describe the macro, got {:?}",
            hover.signature
        );
        assert!(
            !hover.signature.contains("I32"),
            "`when` hover should not report a neighbouring node's type, got {:?}",
            hover.signature
        );

        let semantics = &document
            .last_analysis
            .as_ref()
            .expect("analysis succeeded")
            .semantic_entries;
        let token = semantics
            .iter()
            .find(|entry| entry.start == when && entry.end == when + "when".len())
            .unwrap_or_else(|| panic!("no semantic token for `when`: {semantics:?}"));
        assert_eq!(
            token.token_type,
            semantic::MACRO,
            "`when` should be classified as a macro"
        );

        let println = source.find("println").unwrap();
        let println_hover = document
            .hover_entries
            .iter()
            .find(|entry| {
                entry.range.start <= println
                    && println < entry.range.end
                    && &source[entry.range.clone()] == "println"
            })
            .unwrap_or_else(|| {
                panic!("no hover entry for `println`: {:?}", document.hover_entries)
            });
        assert_eq!(
            println_hover.module.as_deref(),
            Some("std.io"),
            "`println` hover should name its defining module"
        );

        let x_decl = source.find("let x = 3").unwrap() + "let ".len();
        let x_hover = document
            .hover_entries
            .iter()
            .find(|entry| entry.range.start == x_decl && &source[entry.range.clone()] == "x")
            .unwrap_or_else(|| panic!("no hover entry for `x`: {:?}", document.hover_entries));
        assert_eq!(
            x_hover.module.as_deref(),
            Some("hello_world.main"),
            "a current-package binding should also name its defining module"
        );
    }

    #[test]
    fn hover_names_the_defining_module_for_a_sibling_package_module() {
        let root =
            std::env::temp_dir().join(format!("staple-lsp-sibling-module-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("staple.kdl"), "package \"widgets\"\n").unwrap();
        std::fs::write(root.join("src/root.sta"), "pub mod\n").unwrap();
        std::fs::write(
            root.join("src/helpers.sta"),
            "pub mod\npub let greeting = \"hi\"\n",
        )
        .unwrap();
        let source = "use helpers.greeting\ngreeting\n";
        std::fs::write(root.join("src/main.sta"), source).unwrap();
        let path = std::fs::canonicalize(root.join("src/main.sta")).unwrap();
        let uri = path_to_uri(&path).unwrap();
        let (connection, _client) = Connection::memory();
        let mut server = Server {
            connection,
            documents: HashMap::from([(
                uri.clone(),
                Document {
                    text: source.to_owned(),
                    version: 1,
                    ..Document::default()
                },
            )]),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Analysis,
            stdlib: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            ),
        };

        server.analyze(&uri).unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        let document = &server.documents[&uri];
        let reference = source.rfind("greeting").unwrap();
        let hover = document
            .hover_entries
            .iter()
            .find(|entry| {
                entry.range.start == reference && &source[entry.range.clone()] == "greeting"
            })
            .unwrap_or_else(|| {
                panic!(
                    "no hover entry for `greeting`: {:?}",
                    document.hover_entries
                )
            });
        assert_eq!(
            hover.module.as_deref(),
            Some("widgets.helpers"),
            "a reference to a sibling module's binding should name that module"
        );
    }

    #[test]
    fn hover_names_the_defining_module_without_a_manifest() {
        let root =
            std::env::temp_dir().join(format!("staple-lsp-no-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("helpers.sta"),
            "pub mod\npub let greeting = \"hi\"\n",
        )
        .unwrap();
        let source = "use helpers.greeting\ngreeting\n";
        std::fs::write(root.join("main.sta"), source).unwrap();
        let path = std::fs::canonicalize(root.join("main.sta")).unwrap();
        let uri = path_to_uri(&path).unwrap();
        let (connection, _client) = Connection::memory();
        let mut server = Server {
            connection,
            documents: HashMap::from([(
                uri.clone(),
                Document {
                    text: source.to_owned(),
                    version: 1,
                    ..Document::default()
                },
            )]),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Analysis,
            stdlib: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            ),
        };

        server.analyze(&uri).unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        let document = &server.documents[&uri];
        let reference = source.rfind("greeting").unwrap();
        let hover = document
            .hover_entries
            .iter()
            .find(|entry| {
                entry.range.start == reference && &source[entry.range.clone()] == "greeting"
            })
            .unwrap_or_else(|| {
                panic!(
                    "no hover entry for `greeting`: {:?}",
                    document.hover_entries
                )
            });
        assert_eq!(
            hover.module.as_deref(),
            Some("helpers"),
            "without a manifest the module is named by its module-root-relative path"
        );
    }

    #[test]
    fn analyzes_a_module_with_errors() {
        let root = std::env::temp_dir().join(format!("staple-lsp-errors-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("main.sta");
        std::fs::write(&path, "").unwrap();
        let path = std::fs::canonicalize(path).unwrap();
        let uri = path_to_uri(&path).unwrap();
        let header = "def double = (x: I32) => x * 2\n";
        for (error, expected) in [
            ("let other = missing\n", "unknown"),
            ("let text: String = double 21\n", "String"),
            ("use nowhere.thing\n", "could not resolve module"),
            (
                "def broken = (y: I32) => {\n    let z: = y\n    z\n}\n",
                "expected",
            ),
            ("let pair = (double 1,\n", "expected"),
        ] {
            let source = format!("{header}{error}double 4\n");
            let (connection, client) = Connection::memory();
            let mut server = Server {
                connection,
                documents: HashMap::from([(
                    uri.clone(),
                    Document {
                        text: source.clone(),
                        version: 1,
                        ..Document::default()
                    },
                )]),
                published_by_root: HashMap::new(),
                macros: MacroSetup::Analysis,
                stdlib: Some(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .parent()
                        .unwrap()
                        .join("stdlib"),
                ),
            };
            server.analyze(&uri).unwrap();

            let Message::Notification(notification) = client.receiver.try_recv().unwrap() else {
                panic!("expected diagnostics")
            };
            let published: PublishDiagnosticsParams =
                serde_json::from_value(notification.params).unwrap();
            assert_eq!(
                published.diagnostics.len(),
                1,
                "{:?}",
                published.diagnostics
            );
            assert!(
                published.diagnostics[0].message.contains(expected),
                "{:?}",
                published.diagnostics
            );

            let document = &server.documents[&uri];
            let reference = source.rfind("double").unwrap();
            let hover = document
                .hover_entries
                .iter()
                .find(|entry| entry.range.start == reference)
                .unwrap_or_else(|| panic!("no hover for `double`: {:?}", document.hover_entries));
            assert!(hover.signature.contains("I32"), "{}", hover.signature);
            let definition = document
                .definition_entries
                .iter()
                .find(|entry| entry.range.start == reference)
                .expect("definition entry for `double`");
            assert_eq!(
                &source[definition.targets[0].selection_range.clone()],
                "double"
            );
            let analysis = document.last_analysis.as_ref().expect("analysis");
            assert!(analysis.semantic_entries.iter().any(|entry| {
                entry.start == reference && entry.token_type == semantic::FUNCTION
            }));
            assert!(
                analysis
                    .completion_index
                    .items(source.len())
                    .iter()
                    .any(|item| item.label == "double")
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn keeps_previous_results_for_a_region_a_syntax_error_discards() {
        let root =
            std::env::temp_dir().join(format!("staple-lsp-discarded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("main.sta");
        std::fs::write(&path, "").unwrap();
        let path = std::fs::canonicalize(path).unwrap();
        let uri = path_to_uri(&path).unwrap();
        let header =
            "def double = (x: I32) => x * 2\ndef f = () => {\n    let a = double 1\n    a\n";
        let (connection, _client) = Connection::memory();
        let mut server = Server {
            connection,
            documents: HashMap::from([(
                uri.clone(),
                Document {
                    text: format!("{header}}}\n"),
                    version: 1,
                    ..Document::default()
                },
            )]),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Analysis,
            stdlib: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            ),
        };
        server.analyze(&uri).unwrap();

        // Without its closing brace, the whole of `f` is discarded.
        let source = header.to_owned();
        server.documents.get_mut(&uri).unwrap().text = source.clone();
        server.analyze(&uri).unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        let document = &server.documents[&uri];
        let reference = source.rfind("double").unwrap();
        let hover = document
            .hover_entries
            .iter()
            .find(|entry| entry.range.start == reference)
            .unwrap_or_else(|| panic!("no hover for `double`: {:?}", document.hover_entries));
        assert!(hover.signature.contains("I32"), "{}", hover.signature);
        assert!(
            document
                .definition_entries
                .iter()
                .any(|entry| entry.range.start == reference)
        );
        let analysis = document.last_analysis.as_ref().expect("analysis");
        assert!(
            analysis.semantic_entries.iter().any(|entry| {
                entry.start == reference && entry.token_type == semantic::FUNCTION
            })
        );
    }

    #[test]
    fn references_search_siblings_and_hide_dirty_buffer_hits() {
        let root =
            std::env::temp_dir().join(format!("staple-reference-siblings-{}", std::process::id()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("staple.kdl"),
            "package \"refs\" {\n    kind \"library\"\n    root \"src\"\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/root.sta"),
            "pub mod\npub def shared = () => ()\n",
        )
        .unwrap();
        let sibling = "pub mod\nuse package.shared\nshared ()\n";
        std::fs::write(root.join("src/sibling.sta"), sibling).unwrap();
        let source = "use package.shared\nshared ()\n";
        std::fs::write(root.join("src/main.sta"), source).unwrap();
        let uri = path_to_uri(&std::fs::canonicalize(root.join("src/main.sta")).unwrap()).unwrap();
        let sibling_uri =
            path_to_uri(&std::fs::canonicalize(root.join("src/sibling.sta")).unwrap()).unwrap();
        let (connection, _client) = Connection::memory();
        let mut server = Server {
            connection,
            documents: HashMap::from([(
                uri.clone(),
                Document {
                    text: source.to_owned(),
                    ..Document::default()
                },
            )]),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Analysis,
            stdlib: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            ),
        };
        server.analyze(&uri).unwrap();
        let params = ReferenceParams {
            text_document_position: TextDocumentPositionParams::new(
                TextDocumentIdentifier::new(uri),
                Position::new(1, 1),
            ),
            context: ReferenceContext {
                include_declaration: false,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let hits = reference_locations(&server.documents, &params).unwrap();
        assert_eq!(hits.iter().filter(|hit| hit.uri == sibling_uri).count(), 2);
        server.documents.insert(
            sibling_uri.clone(),
            Document {
                text: sibling.replace("shared", "absent"),
                ..Document::default()
            },
        );
        let hits = reference_locations(&server.documents, &params).unwrap();
        assert!(hits.iter().all(|hit| hit.uri != sibling_uri));
        assert_eq!(hits.len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn references_use_utf16_and_survive_broken_buffers() {
        let source = "// 😀\r\nlet café = 1\r\ncafé\r\ncafé\r\n";
        let uri: Uri = "file:///tmp/staple-references-utf16.sta".parse().unwrap();
        let (connection, client) = Connection::memory();
        let mut server = Server {
            connection,
            documents: HashMap::from([(
                uri.clone(),
                Document {
                    text: source.to_owned(),
                    ..Document::default()
                },
            )]),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Analysis,
            stdlib: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            ),
        };
        server.analyze(&uri).unwrap();
        let mut params = ReferenceParams {
            text_document_position: TextDocumentPositionParams::new(
                TextDocumentIdentifier::new(uri.clone()),
                Position::new(2, 1),
            ),
            context: ReferenceContext {
                include_declaration: false,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        server
            .request(Request {
                id: 99.into(),
                method: References::METHOD.to_owned(),
                params: serde_json::to_value(&params).unwrap(),
            })
            .unwrap();
        let Message::Response(response) = recv(&client) else {
            panic!("expected references")
        };
        let hits: Vec<Location> =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        assert_eq!(
            hits.iter().map(|hit| hit.range).collect::<Vec<_>>(),
            vec![
                Range::new(Position::new(2, 0), Position::new(2, 4)),
                Range::new(Position::new(3, 0), Position::new(3, 4)),
            ]
        );
        params.context.include_declaration = true;
        assert_eq!(
            reference_locations(&server.documents, &params)
                .unwrap()
                .len(),
            3
        );
        server.documents.get_mut(&uri).unwrap().text =
            format!("{source}def broken = \"unterminated");
        server.analyze(&uri).unwrap();
        params.text_document_position.position = Position::new(2, 1);
        let hits = reference_locations(&server.documents, &params).unwrap();
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].range.start, Position::new(1, 4));
        assert_eq!(hits[2].range.start, Position::new(3, 0));
    }

    #[test]
    fn serves_the_core_protocol_in_memory() {
        let (server_connection, client) = Connection::memory();
        let server = std::thread::spawn(|| {
            initialize(&server_connection).unwrap();
            Server {
                connection: server_connection,
                documents: HashMap::new(),
                published_by_root: HashMap::new(),
                macros: MacroSetup::Analysis,
                stdlib: Some(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .parent()
                        .unwrap()
                        .join("stdlib"),
                ),
            }
            .event_loop()
            .unwrap();
        });

        client
            .sender
            .send(Message::Request(Request {
                id: 1.into(),
                method: Initialize::METHOD.to_owned(),
                params: serde_json::to_value(InitializeParams::default()).unwrap(),
            }))
            .unwrap();
        let Message::Response(response) = recv(&client) else {
            panic!("expected initialize response")
        };
        assert_eq!(response.id, 1.into());
        let result: InitializeResult =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        assert_eq!(
            result.capabilities.position_encoding,
            Some(PositionEncodingKind::UTF16)
        );
        assert!(result.capabilities.semantic_tokens_provider.is_some());
        assert_eq!(
            result.capabilities.references_provider,
            Some(OneOf::Left(true))
        );
        assert_eq!(
            result.capabilities.hover_provider,
            Some(HoverProviderCapability::Simple(true))
        );
        assert_eq!(
            result.capabilities.definition_provider,
            Some(OneOf::Left(true))
        );
        assert_eq!(
            result
                .capabilities
                .completion_provider
                .as_ref()
                .unwrap()
                .trigger_characters
                .as_ref()
                .unwrap(),
            &[">", "."]
        );
        assert!(result.capabilities.signature_help_provider.is_some());
        client
            .sender
            .send(Message::Notification(Notification::new(
                Initialized::METHOD.to_owned(),
                InitializedParams {},
            )))
            .unwrap();

        let uri: Uri = "file:///tmp/staple-lsp-test.sta".parse().unwrap();
        client
            .sender
            .send(Message::Notification(Notification::new(
                DidOpenTextDocument::METHOD.to_owned(),
                DidOpenTextDocumentParams {
                    text_document: TextDocumentItem::new(
                        uri.clone(),
                        "staple".to_owned(),
                        1,
                        "def broken = \"unterminated".to_owned(),
                    ),
                },
            )))
            .unwrap();
        let Message::Notification(notification) = recv(&client) else {
            panic!("expected diagnostics")
        };
        let diagnostics: PublishDiagnosticsParams =
            serde_json::from_value(notification.params).unwrap();
        assert!(!diagnostics.diagnostics.is_empty());

        client
            .sender
            .send(Message::Request(Request {
                id: 2.into(),
                method: SemanticTokensFullRequest::METHOD.to_owned(),
                params: serde_json::to_value(SemanticTokensParams {
                    text_document: TextDocumentIdentifier::new(uri.clone()),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                })
                .unwrap(),
            }))
            .unwrap();
        let Message::Response(response) = recv(&client) else {
            panic!("expected token response")
        };
        let result: SemanticTokensResult =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        assert!(matches!(result, SemanticTokensResult::Tokens(tokens) if !tokens.data.is_empty()));

        client
            .sender
            .send(Message::Notification(Notification::new(
                DidChangeTextDocument::METHOD.to_owned(),
                DidChangeTextDocumentParams {
                    text_document: VersionedTextDocumentIdentifier::new(uri.clone(), 2),
                    content_changes: vec![TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: "let okay = 1\nokay\n".to_owned(),
                    }],
                },
            )))
            .unwrap();
        let Message::Notification(notification) = recv(&client) else {
            panic!("expected cleared diagnostics")
        };
        let diagnostics: PublishDiagnosticsParams =
            serde_json::from_value(notification.params).unwrap();
        assert!(diagnostics.diagnostics.is_empty());

        client
            .sender
            .send(Message::Request(Request {
                id: 4.into(),
                method: HoverRequest::METHOD.to_owned(),
                params: serde_json::to_value(HoverParams {
                    text_document_position_params: TextDocumentPositionParams::new(
                        TextDocumentIdentifier::new(uri.clone()),
                        Position::new(0, 5),
                    ),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .unwrap(),
            }))
            .unwrap();
        let Message::Response(response) = recv(&client) else {
            panic!("expected hover response")
        };
        assert_eq!(response.id, 4.into());
        let hover: Option<Hover> =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        assert!(
            matches!(hover, Some(Hover { contents: HoverContents::Markup(content), .. }) if content.value.contains("I32"))
        );
        client
            .sender
            .send(Message::Request(Request {
                id: 8.into(),
                method: Completion::METHOD.to_owned(),
                params: serde_json::to_value(CompletionParams {
                    text_document_position: TextDocumentPositionParams::new(
                        TextDocumentIdentifier::new(uri.clone()),
                        Position::new(1, 1),
                    ),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .unwrap(),
            }))
            .unwrap();
        let Message::Response(response) = recv(&client) else {
            panic!("expected completion response")
        };
        let completion: CompletionResponse =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        let CompletionResponse::Array(items) = completion else {
            panic!("expected a completion array")
        };
        assert!(items.iter().any(|item| item.label == "okay"));
        assert!(items.iter().any(|item| item.label == "def"));
        // A cross-module suggestion from the standard library, carrying the
        // payload the resolve step turns into a `use` insertion.
        let external = items
            .iter()
            .find(|item| {
                item.data
                    .as_ref()
                    .and_then(|data| data.get("staple.import"))
                    .is_some()
            })
            .expect("a standard-library suggestion should be offered")
            .clone();
        let import_path = external.data.as_ref().unwrap()["staple.import"]
            .as_str()
            .unwrap()
            .to_owned();
        client
            .sender
            .send(Message::Request(Request {
                id: 9.into(),
                method: ResolveCompletionItem::METHOD.to_owned(),
                params: serde_json::to_value(&external).unwrap(),
            }))
            .unwrap();
        let Message::Response(response) = recv(&client) else {
            panic!("expected completion resolve response")
        };
        assert_eq!(response.id, 9.into());
        let resolved: CompletionItem =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        let edits = resolved
            .additional_text_edits
            .expect("resolve attaches a use insertion");
        assert!(
            edits
                .iter()
                .any(|edit| edit.new_text.contains(&format!("use {import_path}."))),
            "edits: {edits:?}"
        );

        client
            .sender
            .send(Message::Request(Request {
                id: 6.into(),
                method: GotoDefinition::METHOD.to_owned(),
                params: serde_json::to_value(GotoDefinitionParams {
                    text_document_position_params: TextDocumentPositionParams::new(
                        TextDocumentIdentifier::new(uri.clone()),
                        Position::new(1, 1),
                    ),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                })
                .unwrap(),
            }))
            .unwrap();
        let Message::Response(response) = recv(&client) else {
            panic!("expected definition response")
        };
        let definition: Option<GotoDefinitionResponse> =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        assert!(
            matches!(
                &definition,
                Some(GotoDefinitionResponse::Link(links))
                    if links.len() == 1
                        && links[0].target_selection_range.start == Position::new(0, 4)
            ),
            "definition: {definition:?}"
        );

        client
            .sender
            .send(Message::Notification(Notification::new(
                DidChangeTextDocument::METHOD.to_owned(),
                DidChangeTextDocumentParams {
                    text_document: VersionedTextDocumentIdentifier::new(uri.clone(), 3),
                    content_changes: vec![TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: "let okay = 1\nbroken ???\nokay\n".to_owned(),
                    }],
                },
            )))
            .unwrap();
        let Message::Notification(notification) = recv(&client) else {
            panic!("expected current diagnostics")
        };
        let diagnostics: PublishDiagnosticsParams =
            serde_json::from_value(notification.params).unwrap();
        assert!(!diagnostics.diagnostics.is_empty());

        client
            .sender
            .send(Message::Request(Request {
                id: 5.into(),
                method: HoverRequest::METHOD.to_owned(),
                params: serde_json::to_value(HoverParams {
                    text_document_position_params: TextDocumentPositionParams::new(
                        TextDocumentIdentifier::new(uri.clone()),
                        Position::new(2, 1),
                    ),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .unwrap(),
            }))
            .unwrap();
        let Message::Response(response) = recv(&client) else {
            panic!("expected preserved hover response")
        };
        let hover: Option<Hover> =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        assert!(
            matches!(hover, Some(Hover { contents: HoverContents::Markup(content), .. }) if content.value.contains("let okay: I32"))
        );

        client
            .sender
            .send(Message::Request(Request {
                id: 7.into(),
                method: GotoDefinition::METHOD.to_owned(),
                params: serde_json::to_value(GotoDefinitionParams {
                    text_document_position_params: TextDocumentPositionParams::new(
                        TextDocumentIdentifier::new(uri.clone()),
                        Position::new(2, 1),
                    ),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                })
                .unwrap(),
            }))
            .unwrap();
        let Message::Response(response) = recv(&client) else {
            panic!("expected preserved definition response")
        };
        let definition: Option<GotoDefinitionResponse> =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        assert!(
            matches!(
                &definition,
                Some(GotoDefinitionResponse::Link(links))
                    if links.len() == 1
                        && links[0].target_selection_range.start == Position::new(0, 4)
            ),
            "definition: {definition:?}"
        );

        client
            .sender
            .send(Message::Request(Request {
                id: 9.into(),
                method: Completion::METHOD.to_owned(),
                params: serde_json::to_value(CompletionParams {
                    text_document_position: TextDocumentPositionParams::new(
                        TextDocumentIdentifier::new(uri.clone()),
                        Position::new(2, 1),
                    ),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .unwrap(),
            }))
            .unwrap();
        let Message::Response(response) = recv(&client) else {
            panic!("expected preserved completion response")
        };
        let completion: CompletionResponse =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        assert!(matches!(
            completion,
            CompletionResponse::Array(items) if items.iter().any(|item| item.label == "okay")
        ));

        client
            .sender
            .send(Message::Notification(Notification::new(
                DidCloseTextDocument::METHOD.to_owned(),
                DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier::new(uri),
                },
            )))
            .unwrap();
        client
            .sender
            .send(Message::Request(Request {
                id: 3.into(),
                method: Shutdown::METHOD.to_owned(),
                params: serde_json::Value::Null,
            }))
            .unwrap();
        loop {
            if matches!(recv(&client), Message::Response(response) if response.id == 3.into()) {
                break;
            }
        }
        client
            .sender
            .send(Message::Notification(Notification::new(
                Exit::METHOD.to_owned(),
                (),
            )))
            .unwrap();
        server.join().unwrap();
    }

    #[test]
    fn coalesces_quick_edits_and_analyzes_before_a_request() {
        let (server_connection, client) = Connection::memory();
        let server = std::thread::spawn(|| {
            initialize(&server_connection).unwrap();
            Server {
                connection: server_connection,
                documents: HashMap::new(),
                published_by_root: HashMap::new(),
                macros: MacroSetup::Analysis,
                stdlib: Some(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .parent()
                        .unwrap()
                        .join("stdlib"),
                ),
            }
            .event_loop()
            .unwrap();
        });
        let send = |message| client.sender.send(message).unwrap();
        send(Message::Request(Request {
            id: 1.into(),
            method: Initialize::METHOD.to_owned(),
            params: serde_json::to_value(InitializeParams::default()).unwrap(),
        }));
        assert!(matches!(recv(&client), Message::Response(_)));
        send(Message::Notification(Notification::new(
            Initialized::METHOD.to_owned(),
            InitializedParams {},
        )));

        let uri: Uri = "file:///tmp/staple-lsp-coalesce-test.sta".parse().unwrap();
        let change = |version: i32, text: &str| {
            Message::Notification(Notification::new(
                DidChangeTextDocument::METHOD.to_owned(),
                DidChangeTextDocumentParams {
                    text_document: VersionedTextDocumentIdentifier::new(uri.clone(), version),
                    content_changes: vec![TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: text.to_owned(),
                    }],
                },
            ))
        };
        let tokens = |id: i32| {
            Message::Request(Request {
                id: id.into(),
                method: SemanticTokensFullRequest::METHOD.to_owned(),
                params: serde_json::to_value(SemanticTokensParams {
                    text_document: TextDocumentIdentifier::new(uri.clone()),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                })
                .unwrap(),
            })
        };
        let valid = "pub def answer = () => 1\n";
        let broken = "def broken = \"unterminated";
        send(Message::Notification(Notification::new(
            DidOpenTextDocument::METHOD.to_owned(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(
                    uri.clone(),
                    "staple".to_owned(),
                    1,
                    valid.to_owned(),
                ),
            },
        )));

        // A broken edit replaced at once is never analyzed: the request
        // analyzes the newest text first, which has no diagnostics.
        send(change(2, broken));
        send(change(3, valid));
        send(tokens(2));
        loop {
            match recv(&client) {
                Message::Response(response) if response.id == 2.into() => break,
                Message::Notification(notification) => {
                    let published: PublishDiagnosticsParams =
                        serde_json::from_value(notification.params).unwrap();
                    assert!(published.diagnostics.is_empty(), "{published:?}");
                }
                other => panic!("unexpected {other:?}"),
            }
        }

        // An edit with no request after it is analyzed once the edits stop.
        send(change(4, broken));
        let Message::Notification(notification) = recv(&client) else {
            panic!("expected diagnostics")
        };
        let published: PublishDiagnosticsParams =
            serde_json::from_value(notification.params).unwrap();
        assert_eq!(published.version, Some(4));
        assert!(!published.diagnostics.is_empty());

        send(Message::Request(Request {
            id: 3.into(),
            method: Shutdown::METHOD.to_owned(),
            params: serde_json::Value::Null,
        }));
        assert!(matches!(recv(&client), Message::Response(response) if response.id == 3.into()));
        send(Message::Notification(Notification::new(
            Exit::METHOD.to_owned(),
            (),
        )));
        server.join().unwrap();
    }

    fn recv(connection: &Connection) -> Message {
        connection
            .receiver
            // Only a guard against a hung server: each response re-analyzes
            // the standard library, which takes well over 5 seconds when the
            // workspace suite runs alongside parallel builds.
            .recv_timeout(Duration::from_secs(60))
            .unwrap()
    }

    #[test]
    fn offers_an_import_quick_fix_for_an_unknown_name() {
        let root = std::env::temp_dir().join(format!(
            "staple-lsp-import-quick-fix-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("staple.kdl"),
            "package \"demo\" {\n    root \"src\"\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/root.sta"), "pub mod\n").unwrap();
        std::fs::write(
            root.join("src/helpers.sta"),
            "pub mod\n\npub def greet = () => 0\n",
        )
        .unwrap();
        let path = std::fs::canonicalize({
            std::fs::write(root.join("src/main.sta"), "pub mod\n").unwrap();
            root.join("src/main.sta")
        })
        .unwrap();
        let uri = path_to_uri(&path).unwrap();
        let (connection, client) = Connection::memory();
        let mut server = Server {
            connection,
            documents: HashMap::from([(
                uri.clone(),
                Document {
                    text: "pub mod\n\ndef main = () => 0\n".to_owned(),
                    version: 1,
                    ..Document::default()
                },
            )]),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Analysis,
            stdlib: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            ),
        };

        // A clean analysis first, so the cross-module index is available.
        server.analyze(&uri).unwrap();
        assert!(server.documents[&uri].last_analysis.is_some());

        // Now introduce a reference to an item that lives in a sibling module.
        let broken = "pub mod\n\ndef main = () => greet ()\n";
        server.documents.get_mut(&uri).unwrap().text = broken.to_owned();
        server.analyze(&uri).unwrap();

        let diagnostic = loop {
            match recv(&client) {
                Message::Notification(notification)
                    if notification.method == PublishDiagnostics::METHOD =>
                {
                    let params: PublishDiagnosticsParams =
                        serde_json::from_value(notification.params).unwrap();
                    if let Some(diagnostic) = params
                        .diagnostics
                        .into_iter()
                        .find(|diagnostic| diagnostic.message.starts_with("unknown "))
                    {
                        break diagnostic;
                    }
                }
                _ => {}
            }
        };

        server
            .request(Request {
                id: 1.into(),
                method: CodeActionRequest::METHOD.to_owned(),
                params: serde_json::to_value(CodeActionParams {
                    text_document: TextDocumentIdentifier::new(uri.clone()),
                    range: diagnostic.range,
                    context: CodeActionContext {
                        diagnostics: vec![diagnostic.clone()],
                        only: None,
                        trigger_kind: None,
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                })
                .unwrap(),
            })
            .unwrap();

        let Message::Response(response) = recv(&client) else {
            panic!("expected a code action response")
        };
        let actions: CodeActionResponse =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        let CodeActionOrCommand::CodeAction(action) = actions
            .into_iter()
            .find(|action| {
                matches!(action, CodeActionOrCommand::CodeAction(action)
                    if action.title == "Import `greet` from `helpers`")
            })
            .expect("an import quick fix should be offered")
        else {
            unreachable!()
        };
        assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
        assert_eq!(action.is_preferred, Some(true));
        let edits = action
            .edit
            .and_then(|edit| edit.changes)
            .and_then(|mut changes| changes.remove(&uri))
            .expect("the quick fix edits the current document");
        assert!(
            edits
                .iter()
                .any(|edit| edit.new_text.contains("use helpers.greet"))
        );
    }

    #[test]
    fn offers_an_import_quick_fix_after_a_standalone_file_drops_its_use() {
        // Mirrors commenting out `use std.io.println` in a lone `.sta` file that
        // has no `staple.kdl`: it compiled a moment ago, so the last successful
        // cross-module index still knows where `println` lives.
        let root = std::env::temp_dir().join(format!(
            "staple-lsp-import-quick-fix-standalone-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = std::fs::canonicalize({
            std::fs::write(root.join("hello.sta"), "use std.io.println\n").unwrap();
            root.join("hello.sta")
        })
        .unwrap();
        let uri = path_to_uri(&path).unwrap();
        let (connection, client) = Connection::memory();
        let mut server = Server {
            connection,
            documents: HashMap::from([(
                uri.clone(),
                Document {
                    text: "use std.io.println\n\nprintln \"Hello, world!\"\n".to_owned(),
                    version: 1,
                    ..Document::default()
                },
            )]),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Analysis,
            stdlib: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            ),
        };

        server.analyze(&uri).unwrap();
        assert!(server.documents[&uri].last_analysis.is_some());

        let broken = "\n\nprintln \"Hello, world!\"\n";
        server.documents.get_mut(&uri).unwrap().text = broken.to_owned();
        server.analyze(&uri).unwrap();

        let diagnostic = loop {
            match recv(&client) {
                Message::Notification(notification)
                    if notification.method == PublishDiagnostics::METHOD =>
                {
                    let params: PublishDiagnosticsParams =
                        serde_json::from_value(notification.params).unwrap();
                    if let Some(diagnostic) = params
                        .diagnostics
                        .into_iter()
                        .find(|diagnostic| diagnostic.message.contains("`println`"))
                    {
                        break diagnostic;
                    }
                }
                _ => {}
            }
        };

        server
            .request(Request {
                id: 1.into(),
                method: CodeActionRequest::METHOD.to_owned(),
                params: serde_json::to_value(CodeActionParams {
                    text_document: TextDocumentIdentifier::new(uri.clone()),
                    range: diagnostic.range,
                    context: CodeActionContext {
                        diagnostics: vec![diagnostic.clone()],
                        only: None,
                        trigger_kind: None,
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                })
                .unwrap(),
            })
            .unwrap();

        let Message::Response(response) = recv(&client) else {
            panic!("expected a code action response")
        };
        let actions: CodeActionResponse =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        assert!(
            actions.iter().any(|action| matches!(action,
                CodeActionOrCommand::CodeAction(action)
                    if action.title == "Import `println` from `std.io`")),
            "actions: {actions:?}"
        );
    }
    #[test]
    fn pipe_completion_detects_whitespace_and_complete_receivers() {
        for text in [
            "value |> ",
            "value |> met",
            "(make ()) |> ",
            "value |> first 1 |> ",
        ] {
            let (receiver_end, qualified, _) = completion_receiver(text, text.len()).unwrap();
            assert!(!qualified);
            assert_eq!(receiver_end, text.rfind("|>").unwrap() - 1);
        }
        let text = "value |> Trait.met";
        assert!(completion_receiver(text, text.len()).unwrap().1);
        assert!(completion_receiver("value >", 7).is_none());
        assert!(completion_receiver("value^", 6).is_none());
    }
    #[test]
    fn pipe_completion_uses_cached_chain_types_and_ignores_comparisons() {
        let root = std::env::temp_dir().join(format!("staple-lsp-pipes-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = concat!(
            "type Wrapped wrap I32\n",
            "companion Wrapped { pub def first: Wrapped -> I32 -> I32 = Wrapped value => n => value + n }\n",
            "trait Last T { last: T -> I32 }\n",
            "impl Last I32 { last = value => value }\n",
            "let value = Wrapped 2\n",
            "(value |> first 1)\n",
        );
        std::fs::write(root.join("main.sta"), source).unwrap();
        let uri = path_to_uri(&std::fs::canonicalize(root.join("main.sta")).unwrap()).unwrap();
        let (connection, client) = Connection::memory();
        let mut server = Server {
            connection,
            documents: HashMap::from([(
                uri.clone(),
                Document {
                    text: source.to_owned(),
                    version: 1,
                    ..Document::default()
                },
            )]),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Analysis,
            stdlib: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            ),
        };
        server.analyze(&uri).unwrap();
        assert!(server.documents[&uri].last_analysis.is_some());
        for (id, suffix, trigger, expect_method) in [
            (1, " |>", true, true),
            (2, " |> la", false, true),
            (3, " >", true, false),
        ] {
            let text = format!("{}{suffix}", source.trim_end());
            server.documents.get_mut(&uri).unwrap().text = text.clone();
            let (line, character) = semantic::position(&text, text.len());
            server.request(Request {
                id: id.into(), method: Completion::METHOD.to_owned(),
                params: serde_json::json!({
                    "textDocument": { "uri": uri }, "position": { "line": line, "character": character },
                    "context": if trigger { serde_json::json!({"triggerKind": 2, "triggerCharacter": ">"}) } else { serde_json::json!({"triggerKind": 1}) },
                }),
            }).unwrap();
            let response = loop {
                if let Message::Response(response) = recv(&client) {
                    break response;
                }
            };
            let items: Vec<CompletionItem> =
                serde_json::from_value(response.response_result.unwrap()).unwrap();
            if expect_method {
                assert!(items.iter().any(|item| item.label == "last"), "{items:?}");
                assert!(!items.iter().any(|item| item.label == "first"));
            } else {
                assert!(items.is_empty(), "{items:?}");
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }
    /// Typing `|>` breaks the parse, and the recovered analysis discards the
    /// receiver's line; completion still finds the receiver in the analysis
    /// from before the `|>`.
    #[test]
    fn pipe_completion_survives_the_syntax_error_of_a_trailing_pipe() {
        let root =
            std::env::temp_dir().join(format!("staple-lsp-trailing-pipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("main.sta");
        std::fs::write(&path, "").unwrap();
        let path = std::fs::canonicalize(&path).unwrap();
        let uri = path_to_uri(&path).unwrap();
        for (head, tail) in [
            ("", "\n"),
            ("def f = () => {\n    let x = 1\n    ", "\n    0\n}\n"),
        ] {
            let (connection, client) = Connection::memory();
            let mut server = Server {
                connection,
                documents: HashMap::from([(
                    uri.clone(),
                    Document {
                        text: format!("{head}{tail}"),
                        version: 1,
                        ..Document::default()
                    },
                )]),
                published_by_root: HashMap::new(),
                macros: MacroSetup::Analysis,
                stdlib: Some(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .parent()
                        .unwrap()
                        .join("stdlib"),
                ),
            };
            let mut text = String::new();
            for typed in ["\"hello\"", "\"hello\" |", "\"hello\" |>"] {
                text = format!("{head}{typed}{tail}");
                server.documents.get_mut(&uri).unwrap().text = text.clone();
                server.analyze(&uri).unwrap();
            }
            let (line, character) = semantic::position(&text, text.find("|>").unwrap() + 2);
            server
                .request(Request {
                    id: 1.into(),
                    method: Completion::METHOD.to_owned(),
                    params: serde_json::json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character },
                        "context": { "triggerKind": 2, "triggerCharacter": ">" },
                    }),
                })
                .unwrap();
            let response = loop {
                if let Message::Response(response) = recv(&client) {
                    break response;
                }
            };
            let items: Vec<CompletionItem> =
                serde_json::from_value(response.response_result.unwrap()).unwrap();
            assert!(
                items.iter().any(|item| item.label == "to_string"),
                "{head:?}: {items:?}"
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
    /// A receiver typed together with its `|>`, so that it never type-checked
    /// on its own, falls back to the name of the innermost local binding or
    /// parameter in the last successful analysis.
    #[test]
    fn pipe_completion_falls_back_to_local_names() {
        let root =
            std::env::temp_dir().join(format!("staple-lsp-local-pipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("main.sta");
        std::fs::write(&path, "").unwrap();
        let path = std::fs::canonicalize(&path).unwrap();
        let uri = path_to_uri(&path).unwrap();
        let head = concat!(
            "let value = 1\n",
            "def f = (value: Result<I32, String>) => I32 :: {\n",
            "    let local: List<I32> = List.new ()\n",
        );
        let tail = "    0\n}\n";
        for (receiver, expected) in [("value", "unwrap"), ("local", "push")] {
            let (connection, _client) = Connection::memory();
            let mut server = Server {
                connection,
                documents: HashMap::from([(
                    uri.clone(),
                    Document {
                        text: format!("{head}{tail}"),
                        version: 1,
                        ..Document::default()
                    },
                )]),
                published_by_root: HashMap::new(),
                macros: MacroSetup::Analysis,
                stdlib: Some(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .parent()
                        .unwrap()
                        .join("stdlib"),
                ),
            };
            server.analyze(&uri).unwrap();
            assert!(server.documents[&uri].last_analysis.is_some());
            let typed = format!("{head}    {receiver} |>\n{tail}");
            server.documents.get_mut(&uri).unwrap().text = typed.clone();
            server.analyze(&uri).unwrap();
            let document = &server.documents[&uri];
            let previous = document.last_analysis.as_ref().unwrap();
            let offset = typed.find("|>").unwrap() + 2;
            let change = TextChange::between(&previous.source, &document.text);
            let (receiver_end, _, name) = completion_receiver(&document.text, offset).unwrap();
            assert!(
                previous
                    .completion_index
                    .method_items(change.old_offset(receiver_end))
                    .is_empty(),
                "the receiver is new text",
            );
            let labels = previous
                .completion_index
                .named_method_items(name, change.old_offset(offset))
                .into_iter()
                .map(|item| item.label)
                .collect::<Vec<_>>();
            assert!(
                labels.contains(&expected.to_owned()),
                "{receiver}: {labels:?}"
            );
            // The parameter shadows the module-level `value: I32`.
            assert!(
                !labels.contains(&"cmp".to_owned()),
                "{receiver}: {labels:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A server with compiled macros and a document at a fresh path, with a
    /// macro name no earlier run has built a library for.
    fn compiled_macro_server(
        test: &str,
        load_limit: usize,
    ) -> (Server, Connection, Uri, PathBuf, String) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("staple-lsp-{test}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("main.sta");
        std::fs::write(&path, "").unwrap();
        let path = std::fs::canonicalize(path).unwrap();
        let uri = path_to_uri(&path).unwrap();
        let config = MacroBuildConfig::for_embedding().unwrap();
        let macros = macros::MacroBuilds::with_load_limit(config, load_limit).unwrap();
        let (connection, client) = Connection::memory();
        let server = Server {
            connection,
            documents: HashMap::new(),
            published_by_root: HashMap::new(),
            macros: MacroSetup::Builds(Box::new(macros)),
            stdlib: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            ),
        };
        (server, client, uri, root, format!("{test}_{nonce}"))
    }

    /// Sets the document's text and analyzes it, returning the diagnostics
    /// it has now.
    fn analyze_text(
        server: &mut Server,
        client: &Connection,
        uri: &Uri,
        text: &str,
    ) -> Vec<lsp_types::Diagnostic> {
        let document = server.documents.entry(uri.clone()).or_default();
        document.text = text.to_owned();
        document.version += 1;
        server.analyze(uri).unwrap();
        let mut diagnostics = None;
        while let Ok(message) = client.receiver.try_recv() {
            if let Message::Notification(notification) = message
                && notification.method == PublishDiagnostics::METHOD
            {
                let published: PublishDiagnosticsParams =
                    serde_json::from_value(notification.params).unwrap();
                if published.uri == *uri {
                    diagnostics = Some(published.diagnostics);
                }
            }
        }
        // A document with no diagnostics, before or now, gets none published.
        diagnostics.unwrap_or_default()
    }

    /// Runs the build the last analysis queued, on this thread.
    fn build_queued(server: &mut Server) -> macros::BuildOutcome {
        let macros = server.macros.builds_mut().unwrap();
        let job = macros.take_queued().expect("a queued build");
        macros.run_now(&job)
    }

    /// A document with a macro that needs a library (a template needs
    /// none), and a call of it.
    fn macro_source(name: &str, result: &str) -> String {
        format!(
            "use std.syntax.(Expr, parse_quote)\n\n\
             macro {name}: Expr -> Expr = value => {{\n    \
             let unused: I32 = 0\n    \
             parse_quote {{ {result} }}\n}}\n\n\
             pub let number: I32 = {name} 1\n"
        )
    }

    #[test]
    fn an_edited_macro_expands_as_before_until_its_build_finishes() {
        let (mut server, client, uri, root, name) = compiled_macro_server("edited_macro", 64);

        // No library yet: the call stays unexpanded, and that is information.
        let first = macro_source(&name, "$value");
        let diagnostics = analyze_text(&mut server, &client, &uri, &first);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0].message.contains("is being compiled"),
            "{diagnostics:?}"
        );
        assert_eq!(
            diagnostics[0].severity,
            Some(DiagnosticSeverity::INFORMATION)
        );
        assert_eq!(build_queued(&mut server), macros::BuildOutcome::Changed);
        let diagnostics = analyze_text(&mut server, &client, &uri, &first);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        // The edit expands with the old library, then with the new one.
        let edited = macro_source(&name, "\"text\"");
        let diagnostics = analyze_text(&mut server, &client, &uri, &edited);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(build_queued(&mut server), macros::BuildOutcome::Changed);
        let diagnostics = analyze_text(&mut server, &client, &uri, &edited);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].message.contains("String"), "{diagnostics:?}");
        assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::ERROR));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A document with a computed constant, `square` of `argument`, read
    /// by a binding.
    fn constant_source(argument: &str) -> String {
        format!(
            "def square = (x: U8) => x * x\n\n\
             const Area: U8 = square {argument}\n\n\
             pub let area: U8 = Area\n"
        )
    }

    #[test]
    fn without_a_macro_server_calls_stay_unexpanded_and_say_why() {
        let missing = std::env::temp_dir()
            .join(format!("staple-lsp-no-macro-server-{}", std::process::id()))
            .join("staple-macro-server");
        let config = MacroBuildConfig {
            server: missing,
            ..MacroBuildConfig::for_embedding().unwrap()
        };
        let Err(reason) = macros::MacroBuilds::new(config) else {
            panic!("builds set up without a macro server");
        };
        assert!(
            reason.starts_with("could not find the macro server `"),
            "{reason}"
        );
        let (mut server, client, uri, root, name) = compiled_macro_server("no_macro_server", 64);
        server.macros = MacroSetup::Unavailable(reason.clone());

        // Nothing that needs a library expands, the standard library's
        // macros included, and each says why as information.
        let diagnostics = analyze_text(&mut server, &client, &uri, &macro_source(&name, "$value"));
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::INFORMATION)),
            "{diagnostics:?}"
        );
        // The call waits on the standard library's macros its macro uses.
        let call = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.range.start.line == 7)
            .unwrap_or_else(|| panic!("{diagnostics:?}"));
        assert!(
            call.message
                .ends_with(&format!("` is not expanded: {reason}")),
            "{diagnostics:?}"
        );

        let diagnostics = analyze_text(&mut server, &client, &uri, &constant_source("7u8"));
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::INFORMATION)),
            "{diagnostics:?}"
        );
        let constant = diagnostics
            .iter()
            .find(|diagnostic| {
                diagnostic.message == format!("constant `Area` is not computed: {reason}")
            })
            .unwrap_or_else(|| panic!("{diagnostics:?}"));
        assert_eq!(constant.range.start.line, 2, "{diagnostics:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_constant_is_left_as_written_until_its_library_is_built() {
        let (mut server, client, uri, root, _) = compiled_macro_server("pending_constant", 64);

        // No library yet: the initializer stays as written, and that is
        // information at the initializer.
        let first = constant_source("7u8");
        let diagnostics = analyze_text(&mut server, &client, &uri, &first);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].message, "constant `Area` is being compiled",
            "{diagnostics:?}"
        );
        assert_eq!(
            diagnostics[0].severity,
            Some(DiagnosticSeverity::INFORMATION)
        );
        assert_eq!(diagnostics[0].range.start.line, 2, "{diagnostics:?}");
        assert_eq!(build_queued(&mut server), macros::BuildOutcome::Changed);
        let diagnostics = analyze_text(&mut server, &client, &uri, &first);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        // An edit that overflows computes with the old library until the
        // new one is built, which reports the overflow.
        let edited = constant_source("20u8");
        let diagnostics = analyze_text(&mut server, &client, &uri, &edited);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(build_queued(&mut server), macros::BuildOutcome::Changed);
        let diagnostics = analyze_text(&mut server, &client, &uri, &edited);
        assert!(
            diagnostics.iter().any(|diagnostic| diagnostic
                .message
                .contains("arithmetic overflow while computing constant `Area`")
                && diagnostic.severity == Some(DiagnosticSeverity::ERROR)),
            "{diagnostics:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unused_names_are_shown_as_warnings_until_there_is_an_error() {
        let (mut server, client, uri, root, _) = compiled_macro_server("unused_names", 64);
        let source = "def f = () => {\n    let unused = 1\n    2\n}\nf ()\n";
        let diagnostics = analyze_text(&mut server, &client, &uri, source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        let warning = &diagnostics[0];
        assert_eq!(warning.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            warning.code,
            Some(lsp_types::NumberOrString::String(
                "unused_variables".to_owned()
            ))
        );
        assert_eq!(
            warning.tags,
            Some(vec![lsp_types::DiagnosticTag::UNNECESSARY])
        );
        assert_eq!(warning.range.start, lsp_types::Position::new(1, 8));
        assert_eq!(warning.range.end, lsp_types::Position::new(1, 14));

        let broken = format!("{source}let wrong: I32 = \"text\"\n");
        let diagnostics = analyze_text(&mut server, &client, &uri, &broken);
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR)),
            "{diagnostics:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_edit_outside_a_macro_uses_its_library_without_a_build() {
        let (mut server, client, uri, root, name) = compiled_macro_server("unchanged_macro", 64);
        let source = macro_source(&name, "$value");
        analyze_text(&mut server, &client, &uri, &source);
        assert_eq!(build_queued(&mut server), macros::BuildOutcome::Changed);
        let diagnostics = analyze_text(&mut server, &client, &uri, &source);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        // The edit moves the macro and adds code it doesn't reach, so its
        // library is used as it is and nothing is built.
        let edited = format!("pub def double = (x: I32) => x * 2\n\n{source}");
        let diagnostics = analyze_text(&mut server, &client, &uri, &edited);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert!(server.macros.builds_mut().unwrap().take_queued().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_macro_that_fails_to_build_reports_it_and_the_rest_is_analyzed() {
        let (mut server, client, uri, root, name) = compiled_macro_server("failing_macro", 64);
        let source = format!(
            "use std.syntax.(Expr, parse_quote)\n\n\
             macro {name}: Expr -> Expr = value => {{\n    \
             let wrong: I32 = \"text\"\n    \
             parse_quote {{ $value }}\n}}\n\n\
             def double = (x: I32) => x * 2\n\n\
             pub let number: I32 = {name} 1\n"
        );
        let diagnostics = analyze_text(&mut server, &client, &uri, &source);
        assert!(
            diagnostics[0].message.contains("is being compiled"),
            "{diagnostics:?}"
        );
        assert_eq!(build_queued(&mut server), macros::BuildOutcome::Changed);

        let diagnostics = analyze_text(&mut server, &client, &uri, &source);
        assert!(!diagnostics.is_empty());
        let wrong_line = source[..source.find("let wrong").unwrap()]
            .matches('\n')
            .count() as u32;
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.range.start.line == wrong_line
                    && diagnostic.severity == Some(DiagnosticSeverity::ERROR)),
            "{diagnostics:?}"
        );
        // The rest of the document is still analyzed.
        let double = source.find("def double").unwrap() + "def ".len();
        let document = &server.documents[&uri];
        assert!(
            document
                .hover_entries
                .iter()
                .any(|entry| entry.range.contains(&double)),
            "no hover entry for `double`"
        );
        // No further build is queued for a failure already recorded.
        assert!(server.macros.builds_mut().unwrap().take_queued().is_none());

        // A line added above the macro moves the error: the recorded failure
        // is reported until a build places it again.
        let moved = format!("\n{source}");
        let diagnostics = analyze_text(&mut server, &client, &uri, &moved);
        assert!(!diagnostics.is_empty());
        assert_eq!(build_queued(&mut server), macros::BuildOutcome::Changed);
        let diagnostics = analyze_text(&mut server, &client, &uri, &moved);
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.range.start.line == wrong_line + 1),
            "{diagnostics:?}"
        );
        assert!(server.macros.builds_mut().unwrap().take_queued().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_build_a_newer_analysis_no_longer_wants_is_dropped() {
        let (mut server, client, uri, root, name) = compiled_macro_server("stale_build", 64);
        let first = macro_source(&name, "$value");
        analyze_text(&mut server, &client, &uri, &first);
        let stale = server.macros.builds_mut().unwrap().take_queued().unwrap();

        // The macro is edited before the first build runs.
        let edited = macro_source(&name, "$value + 1");
        analyze_text(&mut server, &client, &uri, &edited);
        let current = server.macros.builds_mut().unwrap().take_queued().unwrap();
        assert_eq!(
            server.macros.builds().unwrap().run_now(&stale),
            macros::BuildOutcome::Dropped
        );
        assert_eq!(
            server.macros.builds().unwrap().run_now(&current),
            macros::BuildOutcome::Changed
        );
        let diagnostics = analyze_text(&mut server, &client, &uri, &edited);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        // The first version's library was never built: going back to it
        // expands with the newest library and queues its build.
        let diagnostics = analyze_text(&mut server, &client, &uri, &first);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert!(server.macros.builds_mut().unwrap().take_queued().is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_macro_server_restarts_after_its_load_limit() {
        let (mut server, client, uri, root, name) = compiled_macro_server("load_limit", 1);
        let source = macro_source(&name, "$value");
        analyze_text(&mut server, &client, &uri, &source);
        assert_eq!(build_queued(&mut server), macros::BuildOutcome::Changed);

        // Each analysis loads the libraries it calls again, under its own
        // module numbers, so with a limit of one a later load restarts the
        // server, and the macro still runs.
        let diagnostics = analyze_text(&mut server, &client, &uri, &source);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let starts = server.macros.builds().unwrap().server_starts();
        let diagnostics = analyze_text(&mut server, &client, &uri, &source);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert!(server.macros.builds().unwrap().server_starts() > starts);
        let _ = std::fs::remove_dir_all(root);
    }
}
