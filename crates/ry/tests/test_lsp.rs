use {
    async_lsp::{
        ErrorCode, LanguageServer, MainLoop, ServerSocket,
        concurrency::ConcurrencyLayer,
        lsp_types::{
            ClientCapabilities, CodeAction, CodeActionContext, CodeActionKind, CodeActionOrCommand,
            CodeActionParams, CompletionClientCapabilities, CompletionItemCapability,
            CompletionParams, CompletionResponse, Diagnostic, DiagnosticClientCapabilities,
            DiagnosticSeverity, DiagnosticWorkspaceClientCapabilities, DidChangeTextDocumentParams,
            DidChangeWatchedFilesParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
            DidSaveTextDocumentParams, DocumentDiagnosticParams, DocumentDiagnosticReport,
            DocumentDiagnosticReportResult, DocumentFormattingParams,
            DocumentOnTypeFormattingParams, DocumentRangeFormattingParams, DocumentSymbol,
            DocumentSymbolParams, DocumentSymbolResponse, FileChangeType, FileEvent,
            FormattingOptions, GeneralClientCapabilities, GotoDefinitionParams,
            GotoDefinitionResponse, Hover, HoverContents, HoverParams, InitializeParams,
            InitializeResult, InitializedParams, InlayHint, InlayHintParams, InsertTextFormat,
            Location, NumberOrString, ParameterInformationSettings, ParameterLabel,
            PartialResultParams, Position, PositionEncodingKind, PublishDiagnosticsParams, Range,
            ReferenceContext, ReferenceParams, RenameParams, SemanticTokens, SemanticTokensParams,
            SemanticTokensResult, ShowMessageParams, SignatureHelp,
            SignatureHelpClientCapabilities, SignatureHelpParams, SignatureInformationSettings,
            SymbolKind, TextDocumentClientCapabilities, TextDocumentContentChangeEvent,
            TextDocumentIdentifier, TextDocumentItem, TextDocumentPositionParams, TextEdit, Url,
            VersionedTextDocumentIdentifier, WorkDoneProgressParams, WorkspaceClientCapabilities,
            WorkspaceEdit, WorkspaceFolder,
            notification::{PublishDiagnostics, ShowMessage},
            request::{RegisterCapability, WorkspaceDiagnosticRefresh},
        },
        panic::CatchUnwindLayer,
        router::Router,
    },
    ry::server::simulation::{ClientOptions, Notification, Outgoing, Simulation},
    std::{fs, future::ready, ops::ControlFlow, path::PathBuf, process::Stdio, time::Duration},
    tempfile::TempDir,
    tokio::{
        sync::mpsc::{self, UnboundedReceiver, UnboundedSender},
        task::JoinHandle,
        time::{self, Instant, timeout},
    },
    tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt},
    tower::ServiceBuilder,
};

const TIMEOUT: Duration = Duration::from_secs(10);

struct TestContext {
    server: ServerSocket,
    diagnostics: UnboundedReceiver<PublishDiagnosticsParams>,
    /// Deferred publishes for different documents interleave in idle order, so a
    /// wait for one URI must stash, not drop, the others.
    stash: Vec<PublishDiagnosticsParams>,
    refreshes: UnboundedReceiver<()>,
    messages: UnboundedReceiver<ShowMessageParams>,
    mainloop: JoinHandle<()>,
    init_result: InitializeResult,
    workspace_dir: PathBuf,
    _temp_dir: TempDir,
}

struct TestClientState {
    diagnostics: UnboundedSender<PublishDiagnosticsParams>,
    refreshes: UnboundedSender<()>,
    messages: UnboundedSender<ShowMessageParams>,
}

#[derive(Default)]
struct Launch<'a> {
    files: &'a [(&'a str, &'a str)],
    capabilities: ClientCapabilities,
    env: &'a [(&'a str, &'a str)],
    args: &'a [&'a str],
    without_r_directory: bool,
}

async fn setup_test(files: &[(&str, &str)]) -> TestContext {
    setup_with(files, ClientCapabilities::default()).await
}

async fn setup_with(files: &[(&str, &str)], capabilities: ClientCapabilities) -> TestContext {
    launch(Launch {
        files,
        capabilities,
        ..Launch::default()
    })
    .await
}

async fn launch(options: Launch<'_>) -> TestContext {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    // The cwd is the temp root while the client announces `workspace/` as the root,
    // so every test exercises root-from-initialize.
    let workspace_dir = temp_dir.path().join("workspace");
    fs::create_dir_all(&workspace_dir).expect("failed to create workspace directory");
    if !options.without_r_directory {
        fs::create_dir_all(workspace_dir.join("R")).expect("failed to create R directory");
    }
    for (relative, text) in options.files {
        let path = workspace_dir.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("failed to create parent directory");
        }
        fs::write(path, text).expect("failed to write initial test file");
    }

    let (diagnostics_sender, diagnostics) = mpsc::unbounded_channel();
    let (refresh_sender, refreshes) = mpsc::unbounded_channel();
    let (message_sender, messages) = mpsc::unbounded_channel();
    let (mainloop, mut server) = MainLoop::new_client(|_server| {
        let mut router = Router::new(TestClientState {
            diagnostics: diagnostics_sender,
            refreshes: refresh_sender,
            messages: message_sender,
        });
        router
            .notification::<PublishDiagnostics>(|state, params| {
                state
                    .diagnostics
                    .send(params)
                    .expect("diagnostics channel closed unexpectedly");
                ControlFlow::Continue(())
            })
            .notification::<ShowMessage>(|state, params| {
                state
                    .messages
                    .send(params)
                    .expect("messages channel closed unexpectedly");
                ControlFlow::Continue(())
            })
            .request::<RegisterCapability, _>(|_, _| ready(Ok(())))
            .request::<WorkspaceDiagnosticRefresh, _>(|state, _| {
                state
                    .refreshes
                    .send(())
                    .expect("refresh channel closed unexpectedly");
                ready(Ok(()))
            });
        ServiceBuilder::new()
            .layer(CatchUnwindLayer::default())
            .layer(ConcurrencyLayer::default())
            .service(router)
    });

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_ry"))
        .arg("server")
        .args(options.args)
        .current_dir(temp_dir.path())
        .envs(options.env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn ry server");
    let stdout = child.stdout.take().expect("missing stdout").compat();
    let stdin = child.stdin.take().expect("missing stdin").compat_write();
    let mainloop = tokio::spawn(async move {
        if let Err(error) = mainloop.run_buffered(stdout, stdin).await {
            eprintln!("mainloop error: {error}");
        }
        drop(child);
    });

    let init_result = server
        .initialize(InitializeParams {
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: Url::from_file_path(&workspace_dir).expect("invalid workspace path"),
                name: "root".into(),
            }]),
            capabilities: options.capabilities,
            ..InitializeParams::default()
        })
        .await
        .expect("initialize failed");
    server
        .initialized(InitializedParams {})
        .expect("initialized notification failed");
    time::sleep(Duration::from_millis(200)).await;

    TestContext {
        server,
        diagnostics,
        stash: Vec::new(),
        refreshes,
        messages,
        mainloop,
        init_result,
        workspace_dir,
        _temp_dir: temp_dir,
    }
}

impl TestContext {
    fn workspace_uri(&self, relative: &str) -> Url {
        Url::from_file_path(self.workspace_dir.join(relative)).expect("workspace file URI")
    }

    fn open(&mut self, relative: &str, text: &str) -> Url {
        let uri = self.workspace_uri(relative);
        self.open_uri(&uri, text);
        uri
    }

    fn open_uri(&mut self, uri: &Url, text: &str) {
        self.server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "r".into(),
                    version: 1,
                    text: text.to_owned(),
                },
            })
            .expect("didOpen failed");
    }

    /// A `None` range replaces the whole document.
    fn change(&mut self, uri: &Url, version: i32, range: Option<Range>, text: &str) {
        self.server
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range,
                    range_length: None,
                    text: text.to_owned(),
                }],
            })
            .expect("didChange failed");
    }

    fn save(&mut self, uri: &Url) {
        self.server
            .did_save(DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                text: None,
            })
            .expect("didSave failed");
    }

    fn close(&mut self, uri: &Url) {
        self.server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            })
            .expect("didClose failed");
    }

    fn notify_watched_file_changed(&mut self, relative: &str, typ: FileChangeType) {
        let uri = self.workspace_uri(relative);
        self.server
            .did_change_watched_files(DidChangeWatchedFilesParams {
                changes: vec![FileEvent { uri, typ }],
            })
            .expect("didChangeWatchedFiles failed");
    }

    fn drain_diagnostics(&mut self) {
        self.stash.clear();
        while self.diagnostics.try_recv().is_ok() {}
    }

    /// Skips (and consumes) the versioned first-wave publishes; returns the next
    /// version-less one.
    async fn recv_diagnostics(&mut self, uri: &Url) -> PublishDiagnosticsParams {
        self.recv_publish(uri, true).await
    }

    async fn recv_first_diagnostics(&mut self, uri: &Url) -> PublishDiagnosticsParams {
        self.recv_publish(uri, false).await
    }

    async fn recv_publish(&mut self, uri: &Url, settled: bool) -> PublishDiagnosticsParams {
        let wanted = |params: &PublishDiagnosticsParams| {
            params.uri == *uri && (!settled || params.version.is_none())
        };
        if let Some(index) = self.stash.iter().position(wanted) {
            let params = self.stash.remove(index);
            let mut seen = 0;
            self.stash.retain(|stashed| {
                seen += 1;
                seen > index || stashed.uri != *uri
            });
            return params;
        }
        timeout(TIMEOUT, async {
            loop {
                let params = self
                    .diagnostics
                    .recv()
                    .await
                    .expect("diagnostics channel closed");
                if wanted(&params) {
                    return params;
                }
                if params.uri != *uri {
                    self.stash.push(params);
                }
            }
        })
        .await
        .expect("timed out waiting for diagnostics")
    }

    async fn recv_message(&mut self) -> ShowMessageParams {
        timeout(TIMEOUT, self.messages.recv())
            .await
            .expect("timed out waiting for a message")
            .expect("messages channel closed")
    }

    async fn recv_refresh(&mut self) {
        timeout(TIMEOUT, self.refreshes.recv())
            .await
            .expect("timed out waiting for the diagnostic refresh request")
            .expect("refresh channel closed");
    }

    async fn hover(
        &mut self,
        uri: &Url,
        line: u32,
        character: u32,
    ) -> async_lsp::Result<Option<Hover>> {
        self.server
            .hover(HoverParams {
                text_document_position_params: position_params(uri, line, character),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
    }

    async fn hover_markdown(&mut self, uri: &Url, line: u32, character: u32) -> String {
        let hover = self
            .hover(uri, line, character)
            .await
            .expect("hover failed")
            .expect("expected a hover");
        let HoverContents::Markup(markup) = hover.contents else {
            panic!("expected markdown hover");
        };
        markup.value
    }

    async fn hover_range(&mut self, uri: &Url, line: u32, character: u32) -> Range {
        self.hover(uri, line, character)
            .await
            .expect("hover failed")
            .expect("expected a hover")
            .range
            .expect("hover should report a range")
    }

    async fn definition(
        &mut self,
        uri: &Url,
        line: u32,
        character: u32,
    ) -> async_lsp::Result<Option<GotoDefinitionResponse>> {
        self.server
            .definition(GotoDefinitionParams {
                text_document_position_params: position_params(uri, line, character),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .await
    }

    async fn definition_location(&mut self, uri: &Url, line: u32, character: u32) -> Location {
        let response = self
            .definition(uri, line, character)
            .await
            .expect("definition failed")
            .expect("expected a definition");
        let GotoDefinitionResponse::Scalar(location) = response else {
            panic!("expected a scalar definition");
        };
        location
    }

    async fn references(
        &mut self,
        uri: &Url,
        line: u32,
        character: u32,
        include_declaration: bool,
    ) -> async_lsp::Result<Option<Vec<Location>>> {
        self.server
            .references(ReferenceParams {
                text_document_position: position_params(uri, line, character),
                context: ReferenceContext {
                    include_declaration,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .await
    }

    async fn completion(
        &mut self,
        uri: &Url,
        line: u32,
        character: u32,
    ) -> async_lsp::Result<Option<CompletionResponse>> {
        self.server
            .completion(CompletionParams {
                text_document_position: position_params(uri, line, character),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
    }

    async fn signature_help(
        &mut self,
        uri: &Url,
        line: u32,
        character: u32,
    ) -> async_lsp::Result<Option<SignatureHelp>> {
        self.server
            .signature_help(SignatureHelpParams {
                context: None,
                text_document_position_params: position_params(uri, line, character),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
    }

    async fn rename(
        &mut self,
        uri: &Url,
        line: u32,
        character: u32,
        new_name: &str,
    ) -> async_lsp::Result<Option<WorkspaceEdit>> {
        self.server
            .rename(RenameParams {
                text_document_position: position_params(uri, line, character),
                new_name: new_name.to_owned(),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
    }

    async fn inlay_hints(
        &mut self,
        uri: &Url,
        range: Range,
    ) -> async_lsp::Result<Option<Vec<InlayHint>>> {
        self.server
            .inlay_hint(InlayHintParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range,
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
    }

    async fn formatting(&mut self, uri: &Url) -> async_lsp::Result<Option<Vec<TextEdit>>> {
        self.server
            .formatting(DocumentFormattingParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                options: FormattingOptions::default(),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
    }

    /// `text`, the open document's contents, after the formatting edits.
    async fn formatted(&mut self, uri: &Url, text: &str) -> String {
        let edits = self
            .formatting(uri)
            .await
            .expect("formatting failed")
            .expect("expected formatting edits");
        apply_edits(text, &edits)
    }

    async fn on_type_formatting(
        &mut self,
        uri: &Url,
        position: Position,
        typed: &str,
    ) -> Option<Vec<TextEdit>> {
        self.server
            .on_type_formatting(DocumentOnTypeFormattingParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position,
                },
                ch: typed.to_owned(),
                options: FormattingOptions::default(),
            })
            .await
            .expect("on-type formatting failed")
    }

    async fn range_formatting(
        &mut self,
        uri: &Url,
        range: Range,
    ) -> async_lsp::Result<Option<Vec<TextEdit>>> {
        self.server
            .range_formatting(DocumentRangeFormattingParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range,
                options: FormattingOptions::default(),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
    }

    async fn document_symbols(&mut self, uri: &Url) -> Vec<DocumentSymbol> {
        let response = self
            .server
            .document_symbol(DocumentSymbolParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .await
            .expect("document_symbol request failed")
            .expect("expected document symbols");
        let DocumentSymbolResponse::Nested(symbols) = response else {
            panic!("expected nested symbols: {response:?}");
        };
        symbols
    }

    async fn semantic_tokens(&mut self, uri: &Url) -> SemanticTokens {
        let result = self
            .server
            .semantic_tokens_full(SemanticTokensParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .await
            .expect("semantic tokens request failed")
            .expect("expected semantic tokens");
        let SemanticTokensResult::Tokens(tokens) = result else {
            panic!("expected a tokens result");
        };
        tokens
    }

    async fn document_diagnostic(
        &mut self,
        uri: &Url,
        previous_result_id: Option<String>,
    ) -> DocumentDiagnosticReportResult {
        self.server
            .document_diagnostic(diagnostic_params(uri, previous_result_id))
            .await
            .expect("pull diagnostics failed")
    }

    async fn code_actions(&mut self, uri: &Url, range: Range) -> Vec<CodeActionOrCommand> {
        self.server
            .code_action(CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range,
                context: CodeActionContext::default(),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .await
            .expect("codeAction request failed")
            .unwrap_or_default()
    }

    async fn shutdown(mut self) {
        self.server.shutdown(()).await.expect("shutdown failed");
        self.server.exit(()).expect("exit failed");
        timeout(TIMEOUT, self.mainloop)
            .await
            .expect("timed out waiting for the server to exit")
            .expect("the client main loop panicked");
    }
}

fn position_params(uri: &Url, line: u32, character: u32) -> TextDocumentPositionParams {
    TextDocumentPositionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        position: Position::new(line, character),
    }
}

fn diagnostic_params(uri: &Url, previous_result_id: Option<String>) -> DocumentDiagnosticParams {
    DocumentDiagnosticParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        identifier: Some("ry".into()),
        previous_result_id,
        work_done_progress_params: WorkDoneProgressParams::default(),
        partial_result_params: PartialResultParams::default(),
    }
}

fn pull_capabilities(refresh_support: bool) -> ClientCapabilities {
    ClientCapabilities {
        text_document: Some(TextDocumentClientCapabilities {
            diagnostic: Some(DiagnosticClientCapabilities::default()),
            ..TextDocumentClientCapabilities::default()
        }),
        workspace: refresh_support.then(|| WorkspaceClientCapabilities {
            diagnostic: Some(DiagnosticWorkspaceClientCapabilities {
                refresh_support: Some(true),
            }),
            ..WorkspaceClientCapabilities::default()
        }),
        ..ClientCapabilities::default()
    }
}

fn messages(published: PublishDiagnosticsParams) -> Vec<String> {
    published
        .diagnostics
        .into_iter()
        .map(|diagnostic| diagnostic.message)
        .collect()
}

fn report_messages(report: DocumentDiagnosticReportResult) -> Vec<String> {
    match report {
        DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) => full
            .full_document_diagnostic_report
            .items
            .into_iter()
            .map(|item| item.message)
            .collect(),
        other => panic!("expected a full report, got: {other:?}"),
    }
}

fn mentions(messages: &[String], needle: &str) -> bool {
    messages.iter().any(|message| message.contains(needle))
}

#[tokio::test]
async fn initialize_reports_capabilities() {
    let context = setup_test(&[]).await;
    let capabilities = &context.init_result.capabilities;
    assert!(capabilities.hover_provider.is_some());
    assert!(capabilities.definition_provider.is_some());
    assert!(capabilities.references_provider.is_some());
    assert!(capabilities.rename_provider.is_some());
    assert!(capabilities.completion_provider.is_some());
    assert!(capabilities.document_formatting_provider.is_some());
    assert_eq!(
        capabilities.document_range_formatting_provider,
        Some(async_lsp::lsp_types::OneOf::Left(true))
    );
    assert!(capabilities.document_on_type_formatting_provider.is_some());
    assert!(capabilities.document_symbol_provider.is_some());
    assert!(capabilities.inlay_hint_provider.is_some());
    assert!(capabilities.signature_help_provider.is_some());
    assert!(capabilities.semantic_tokens_provider.is_some());
    assert!(capabilities.diagnostic_provider.is_some());
    assert_eq!(
        capabilities.position_encoding,
        Some(PositionEncodingKind::UTF16)
    );
    assert_eq!(
        context
            .init_result
            .server_info
            .as_ref()
            .map(|info| info.name.as_str()),
        Some("ry")
    );
    context.shutdown().await;
}

#[tokio::test]
async fn utf8_is_negotiated_when_offered_and_positions_count_bytes() {
    let capabilities = ClientCapabilities {
        general: Some(GeneralClientCapabilities {
            position_encodings: Some(vec![
                PositionEncodingKind::UTF8,
                PositionEncodingKind::UTF16,
            ]),
            ..GeneralClientCapabilities::default()
        }),
        ..ClientCapabilities::default()
    };
    let mut context = setup_with(&[], capabilities).await;
    assert_eq!(
        context.init_result.capabilities.position_encoding,
        Some(PositionEncodingKind::UTF8)
    );
    let uri = context.open("R/utf8_emoji.R", "target <- 1L\ny <- f(\"🦀\", target)\n");
    // Byte column 17 is inside `target` (bytes 15..21).
    let range = context.hover_range(&uri, 1, 17).await;
    assert_eq!(
        (range.start.character, range.end.character),
        (15, 21),
        "expected the UTF-8 byte span of `target` after an emoji, got: {range:?}"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn diagnostics_arrive_in_a_fast_wave_then_a_settled_wave() {
    let mut context = setup_test(&[]).await;
    let broken = context.open("R/bad.R", "x <- (\nbad_type <- 1L + \"a\"\n");
    let unresolved = context.open("R/unresolved.R", "main <- function() missing_helper()\n");

    // The first wave is versioned and carries the cheap classes.
    let first = context.recv_first_diagnostics(&broken).await;
    assert_eq!(first.version, Some(1));
    let first = messages(first);
    assert!(mentions(&first, "unclosed `(`"), "{first:?}");

    let first = messages(context.recv_first_diagnostics(&unresolved).await);
    assert!(
        !mentions(&first, "missing_helper"),
        "name resolution is not part of the first wave: {first:?}"
    );
    let settled = messages(context.recv_diagnostics(&unresolved).await);
    assert!(
        mentions(&settled, "missing_helper"),
        "the settled wave carries the unresolved reference: {settled:?}"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn burst_of_edits_settles_on_the_final_text() {
    let mut context = setup_test(&[]).await;
    let uri = context.open("R/burst.R", "x <- 1\n");
    context.recv_diagnostics(&uri).await;
    for version in 2..=6 {
        let text = if version == 6 {
            "x <- T\n".to_owned()
        } else {
            format!("x <- {version}\n")
        };
        context.change(&uri, version, None, &text);
    }
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let published = messages(context.recv_diagnostics(&uri).await);
        if published.len() == 1 && published[0].contains("use TRUE, not T, for Boolean values") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "never settled on the final text: {published:?}"
        );
    }
    context.shutdown().await;
}

#[tokio::test]
async fn hover_shows_types_and_definition_summaries() {
    let mut context = setup_test(&[]).await;
    let uri = context.open(
        "R/hover.R",
        "count <- 1L\nuse <- function() {\n  value <- count + 1\n  value + print(value)\n}\n",
    );
    context.recv_diagnostics(&uri).await;

    let declaration = context.hover_markdown(&uri, 0, 2).await;
    assert!(declaration.contains("integer"), "{declaration}");

    // A read of the file's own top-level binding is a package global.
    let global = context.hover_markdown(&uri, 2, 12).await;
    assert!(
        global.contains("Package global, defined at `R/hover.R:1:1`"),
        "{global}"
    );

    // A local read points at its defining write.
    let local = context.hover_markdown(&uri, 3, 3).await;
    assert!(
        local.contains("Local variable, defined at `R/hover.R:3:3`"),
        "{local}"
    );

    // A stub name reports its declaring namespace.
    let stub = context.hover_markdown(&uri, 3, 11).await;
    assert!(stub.contains("From the `base` package."), "{stub}");

    assert!(!global.contains("### Debug"), "{global}");
    context.shutdown().await;
}

#[tokio::test]
async fn debug_flag_adds_hover_debug_sections() {
    let mut context = launch(Launch {
        args: &["--debug"],
        ..Launch::default()
    })
    .await;
    let uri = context.open("R/debug.R", "count <- 1L\nuse <- count\n");
    context.recv_diagnostics(&uri).await;

    let markdown = context.hover_markdown(&uri, 1, 8).await;
    for marker in ["### Debug", "**Lowering**", "**Naming**", "**Parsing**"] {
        assert!(markdown.contains(marker), "{markdown}");
    }
    context.shutdown().await;
}

#[tokio::test]
async fn positions_count_utf16_units_by_default() {
    let mut context = setup_test(&[]).await;

    // The emoji is 4 UTF-8 bytes / 2 UTF-16 units inside the string.
    let emoji = context.open("R/emoji.R", "s <- \"😀\"\ncount <- 1L\n");
    context.recv_diagnostics(&emoji).await;
    let range = context.hover_range(&emoji, 1, 2).await;
    assert_eq!(range, Range::new(Position::new(1, 0), Position::new(1, 5)));

    // `é` is one UTF-16 code unit but two UTF-8 bytes, so the byte column of
    // `target` (16) differs from its UTF-16 column (15).
    let bmp = context.open("R/bmp.R", "target <- 1L\ny <- f(\"café\", target)\n");
    let range = context.hover_range(&bmp, 1, 17).await;
    assert_eq!(range.start.line, 1);
    assert_eq!(
        (range.start.character, range.end.character),
        (15, 21),
        "expected the UTF-16 span of `target`, got: {range:?}"
    );

    // `caféx` is five scalars / five UTF-16 units but six UTF-8 bytes.
    let goto = context.open("R/goto.R", "caféx <- 1L\ny <- caféx\n");
    let location = context.definition_location(&goto, 1, 7).await;
    assert_eq!(location.range.start, Position::new(0, 0));
    assert_eq!(
        location.range.end.character, 5,
        "expected the UTF-16 end column of `caféx`, got: {:?}",
        location.range
    );

    // `café_fn` is seven UTF-16 units but eight UTF-8 bytes.
    let symbol_uri = context.open("R/symbol.R", "café_fn <- function() 1\n");
    let symbols = context.document_symbols(&symbol_uri).await;
    let symbol = symbols
        .iter()
        .find(|symbol| symbol.name == "café_fn")
        .expect("expected the café_fn symbol");
    assert_eq!(symbol.selection_range.start.character, 0);
    assert_eq!(
        symbol.selection_range.end.character, 7,
        "expected the UTF-16 end column of `café_fn`, got: {:?}",
        symbol.selection_range
    );

    // `🦀` is 2 UTF-16 units / 4 UTF-8 bytes / 1 scalar; the `T` lint span
    // diverges: UTF-16 = 11..12, UTF-8 byte = 13..14.
    let emoji_diagnostic = context.open("R/emoji_diag.R", "\"🦀\"; x <- T\n");
    let published = context.recv_diagnostics(&emoji_diagnostic).await;
    let true_diagnostic = published
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.message.contains("TRUE"))
        .unwrap_or_else(|| {
            panic!(
                "expected a T-vs-TRUE diagnostic, got: {:?}",
                published.diagnostics
            )
        });
    assert_eq!(true_diagnostic.range.start.line, 0);
    assert_eq!(
        (
            true_diagnostic.range.start.character,
            true_diagnostic.range.end.character,
        ),
        (11, 12),
        "expected the UTF-16 span of `T`, got: {:?}",
        true_diagnostic.range
    );

    // Each emoji is 4 UTF-8 bytes and 2 UTF-16 units, so a byte-counting range
    // formatter would pick the wrong column here.
    let format_uri = context.open("R/emoji_fmt.R", "a<-\"😀😀\"\nb<-\"🎉\"\nc<-1\n");
    context.recv_diagnostics(&format_uri).await;
    let edits = context
        .range_formatting(
            &format_uri,
            Range::new(Position::new(1, 5), Position::new(1, 5)),
        )
        .await
        .expect("range formatting failed")
        .expect("expected range formatting edits");
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].new_text, "b <- \"🎉\"\n");
    assert_eq!(
        edits[0].range,
        Range::new(Position::new(1, 0), Position::new(2, 0))
    );

    context.shutdown().await;
}

#[tokio::test]
async fn stub_names_lead_to_their_declaration_site() {
    let mut context = setup_test(&[]).await;
    let uri = context.open("R/stub.R", "sizes <- head(1:9)\n");
    context.recv_diagnostics(&uri).await;

    let location = context.definition_location(&uri, 0, 10).await;
    let path = location.uri.path();
    assert!(
        path.ends_with("utils.Rtypes"),
        "expected the materialized utils stub, got {path}"
    );
    let text = fs::read_to_string(
        location
            .uri
            .to_file_path()
            .expect("stub location is a file path"),
    )
    .expect("the materialized stub file exists on disk");
    let line = text
        .lines()
        .nth(location.range.start.line as usize)
        .expect("the location's line exists");
    assert!(
        line.starts_with("head :"),
        "the location points at head's declaration, got: {line}"
    );

    let markdown = context.hover_markdown(&uri, 0, 10).await;
    assert!(
        markdown.contains("From the `utils` package")
            && markdown.contains("Declared at `utils.Rtypes:"),
        "expected the stub declaration location in: {markdown}"
    );
    context.shutdown().await;
}

/// Applies LSP edits to an ASCII text, where a character column is a byte.
fn apply_edits(text: &str, edits: &[TextEdit]) -> String {
    let offset = |position: Position| {
        let line_start: usize = text
            .split_inclusive('\n')
            .take(position.line as usize)
            .map(str::len)
            .sum();
        (line_start + position.character as usize).min(text.len())
    };
    let mut result = text.to_owned();
    for edit in edits.iter().rev() {
        result.replace_range(
            offset(edit.range.start)..offset(edit.range.end),
            &edit.new_text,
        );
    }
    result
}

#[tokio::test]
async fn range_formatting_lays_out_only_the_lines_a_selection_touches() {
    let mut context = setup_test(&[]).await;
    let text = "x<-1\ny<-2\nz<-3\n";
    let uri = context.open("R/fmt.R", text);
    context.recv_diagnostics(&uri).await;

    // Part of the middle line, a bare caret on it, the whole line as an editor
    // sends it (stopping at the next line's first column), and the same range
    // sent end first all take exactly that line.
    for range in [
        Range::new(Position::new(1, 1), Position::new(1, 2)),
        Range::new(Position::new(1, 2), Position::new(1, 2)),
        Range::new(Position::new(1, 0), Position::new(2, 0)),
        Range::new(Position::new(1, 3), Position::new(1, 1)),
    ] {
        let edits = context
            .range_formatting(&uri, range)
            .await
            .expect("range formatting failed")
            .expect("expected range formatting edits");
        assert_eq!(
            apply_edits(text, &edits),
            "x<-1\ny <- 2\nz<-3\n",
            "{range:?}"
        );
    }

    // A range past the end clamps to the document.
    let edits = context
        .range_formatting(&uri, Range::new(Position::new(2, 0), Position::new(99, 99)))
        .await
        .expect("range formatting failed")
        .expect("expected range formatting edits");
    assert_eq!(apply_edits(text, &edits), "x<-1\ny<-2\nz <- 3\n");

    // A file that does not parse is refused, while a laid-out selection is answered with no edits.
    let broken = context.open("R/bad.R", "x <- (\ny<-2\n");
    let laid_out = context.open("R/done.R", "x <- 1\ny <- 2\nz<-3\n");
    context.recv_diagnostics(&broken).await;
    context.recv_diagnostics(&laid_out).await;
    let edits = context
        .range_formatting(
            &broken,
            Range::new(Position::new(1, 0), Position::new(1, 4)),
        )
        .await
        .expect("range formatting failed");
    assert!(edits.is_none(), "{edits:?}");
    let edits = context
        .range_formatting(
            &laid_out,
            Range::new(Position::new(0, 0), Position::new(1, 6)),
        )
        .await
        .expect("range formatting failed")
        .expect("an answer, not a refusal");
    assert!(edits.is_empty(), "{edits:?}");
    context.shutdown().await;
}

#[tokio::test]
async fn formatting_replaces_only_the_lines_that_change_and_refuses_broken_files() {
    let mut context = setup_test(&[]).await;
    let uri = context.open("R/fmt.R", "x <- 1\ny<-2\nz <- 3\n");
    let done = context.open("R/done.R", "x <- 1\ny <- 2\n");
    let broken = context.open("R/bad.R", "y <- (\n");
    context.recv_diagnostics(&uri).await;
    context.recv_diagnostics(&done).await;
    context.recv_diagnostics(&broken).await;
    let edits = context
        .formatting(&uri)
        .await
        .expect("formatting failed")
        .expect("expected formatting edits");
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].new_text, "y <- 2\n");
    assert_eq!(
        edits[0].range,
        Range::new(Position::new(1, 0), Position::new(2, 0))
    );
    let edits = context
        .formatting(&done)
        .await
        .expect("formatting failed")
        .expect("an answer, not a refusal");
    assert!(edits.is_empty(), "{edits:?}");

    let edits = context
        .formatting(&broken)
        .await
        .expect("formatting failed");
    assert!(edits.is_none(), "{edits:?}");
    context.shutdown().await;
}

#[tokio::test]
async fn on_type_formatting_lays_out_the_line_just_finished() {
    let mut context = setup_test(&[]).await;
    // The editor has inserted the line break and indented the new line.
    let text = "f <- function(x) {\n  y<-x+1\n  \n}\n";
    let uri = context.open("R/type.R", text);
    context.recv_diagnostics(&uri).await;
    let edits = context
        .on_type_formatting(&uri, Position::new(2, 2), "\n")
        .await
        .expect("expected edits");
    assert_eq!(
        apply_edits(text, &edits),
        "f <- function(x) {\n  y <- x + 1\n  \n}\n",
        "the finished line is laid out, and the cursor's line keeps its indentation"
    );

    let closed = "if(a){\n  b\n  }\n";
    let closed_uri = context.open("R/close.R", closed);
    context.recv_diagnostics(&closed_uri).await;
    let edits = context
        .on_type_formatting(&closed_uri, Position::new(2, 3), "}")
        .await
        .expect("expected edits");
    assert_eq!(apply_edits(closed, &edits), "if (a) {\n  b\n}\n");
    context.shutdown().await;
}

/// Whatever Enter just opened up stays: on-type formatting may lay out the
/// finished line, but whole-file formatting's blank-line rules (no trailing blank
/// lines, at most one blank line in a row, none before a `}`) never apply to the
/// line breaks around the cursor.
#[tokio::test]
async fn on_type_formatting_keeps_the_line_breaks_just_typed() {
    let mut context = setup_test(&[]).await;
    let cases = [
        // Enter at the end of the last line, and again on the new last line.
        ("x <- 1\n\n", Position::new(1, 0), "x <- 1\n\n"),
        ("x <- 1\n\n", Position::new(2, 0), "x <- 1\n\n"),
        ("x <- 1\n\n\n", Position::new(3, 0), "x <- 1\n\n\n"),
        // The finished line is still laid out when blank lines follow it.
        ("x<-1\n\n\n", Position::new(1, 0), "x <- 1\n\n\n"),
        // Enter twice between two statements, for a blank line between them.
        (
            "x <- 1\n\ny <- 2\n",
            Position::new(1, 0),
            "x <- 1\n\ny <- 2\n",
        ),
        (
            "x <- 1\n\n\ny <- 2\n",
            Position::new(2, 0),
            "x <- 1\n\n\ny <- 2\n",
        ),
        (
            "x <- 1\n\n\n\ny <- 2\n",
            Position::new(3, 0),
            "x <- 1\n\n\n\ny <- 2\n",
        ),
        // Enter at the start of a statement that follows a blank line.
        (
            "x <- 1\n\n\ny <- 2\n",
            Position::new(3, 0),
            "x <- 1\n\n\ny <- 2\n",
        ),
        // Enter on a blank line before a `}`, with the editor's indentation.
        (
            "f <- function() {\n  x <- 1\n  \n  \n}\n",
            Position::new(3, 2),
            "f <- function() {\n  x <- 1\n  \n  \n}\n",
        ),
        (
            "f <- function() {\n  x<-1\n  \n  \n}\n",
            Position::new(2, 2),
            "f <- function() {\n  x <- 1\n  \n  \n}\n",
        ),
    ];
    for (index, (text, position, expected)) in cases.into_iter().enumerate() {
        let uri = context.open(&format!("R/enter_{index}.R"), text);
        context.recv_diagnostics(&uri).await;
        let edits = context
            .on_type_formatting(&uri, position, "\n")
            .await
            .unwrap_or_default();
        assert_eq!(
            apply_edits(text, &edits),
            expected,
            "Enter at {position:?} in {text:?}: {edits:?}"
        );
    }
    context.shutdown().await;
}

#[tokio::test]
async fn pull_diagnostics_report_known_diagnostics_and_unchanged_repeats() {
    let mut context = setup_with(&[], pull_capabilities(false)).await;
    let uri = context.open("R/warn.R", "x <- T\n");
    let DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) =
        context.document_diagnostic(&uri, None).await
    else {
        panic!("expected a full report");
    };
    assert_eq!(full.full_document_diagnostic_report.items.len(), 1);

    let result_id = full
        .full_document_diagnostic_report
        .result_id
        .expect("result id");
    let repeat = context.document_diagnostic(&uri, Some(result_id)).await;
    assert!(
        matches!(
            repeat,
            DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Unchanged(_))
        ),
        "expected an unchanged report"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn pull_diagnostics_are_empty_for_clean_and_untracked_documents() {
    let mut context = setup_with(&[], pull_capabilities(false)).await;
    let clean = context.open("R/clean.R", "x <- 1\n");
    let untracked = context.workspace_uri("R/never_opened.R");
    for uri in [clean, untracked] {
        let items = report_messages(context.document_diagnostic(&uri, None).await);
        assert!(items.is_empty(), "{uri}: {items:?}");
    }
    context.shutdown().await;
}

#[tokio::test]
async fn pull_client_without_refresh_support_gets_neither_push_nor_refresh() {
    let mut context = setup_with(&[], pull_capabilities(false)).await;
    context.open("R/warn.R", "x = 1\n");
    let uri = context.open("R/dep.R", "y <- 1\n");
    context.save(&uri);
    time::sleep(Duration::from_millis(400)).await;
    assert!(
        context.diagnostics.try_recv().is_err(),
        "push must be suppressed for pull clients"
    );
    assert!(
        context.refreshes.try_recv().is_err(),
        "a client without refresh support must not receive refresh requests"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn dependency_affecting_save_requests_diagnostic_refresh() {
    let mut context = setup_with(&[], pull_capabilities(true)).await;
    let uri = context.open("R/dep.R", "x <- 1\n");
    context.save(&uri);
    context.recv_refresh().await;
    context.shutdown().await;
}

/// An edit to a package file leaves other open documents' pushes as they were until a save, and
/// any save must then bring them up to date, including a save of a document the server does not
/// analyze as R: an open NAMESPACE, or one it never saw opened.
#[test]
fn any_save_republishes_documents_that_an_edit_elsewhere_changed() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let root = temp_dir.path();
    let files = [
        ("DESCRIPTION", "Package: shapes\nVersion: 0.1.0\n"),
        ("NAMESPACE", "export(square)\n"),
        ("R/shapes.R", "square <- function(side) side * side\n"),
        ("scripts/analysis.R", "square(4)\n"),
    ];
    for (relative, text) in files {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("failed to create parent directory");
        }
        fs::write(path, text).expect("failed to write initial test file");
    }
    let uri = |relative: &str| Url::from_file_path(root.join(relative)).expect("absolute path");
    let (shapes, analysis, namespace) = (
        uri("R/shapes.R"),
        uri("scripts/analysis.R"),
        uri("NAMESPACE"),
    );
    let options = ClientOptions {
        pull_diagnostics: false,
        utf8: false,
        cold: false,
    };
    let mut simulation = Simulation::start(root, options);
    let open = |uri: &Url, language: &str, text: &str| {
        Notification::DidOpen(DidOpenTextDocumentParams {
            text_document: TextDocumentItem::new(
                uri.clone(),
                language.to_owned(),
                1,
                text.to_owned(),
            ),
        })
    };
    let rewrite = |uri: &Url, version: i32, text: &str| {
        Notification::DidChange(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier::new(uri.clone(), version),
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.to_owned(),
            }],
        })
    };
    let save = |uri: &Url| {
        Notification::DidSave(DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier::new(uri.clone()),
            text: None,
        })
    };
    // Whether the last publish for `analysis` reports `square` as unresolved.
    let unresolved_square = |simulation: &mut Simulation| {
        simulation.settle();
        simulation
            .drain_outgoing()
            .into_iter()
            .filter_map(|message| match message {
                Outgoing::PublishDiagnostics(params) if params.uri == analysis => Some(params),
                _ => None,
            })
            .next_back()
            .map(|params| {
                messages(params)
                    .iter()
                    .any(|message| message.contains("`square`"))
            })
    };

    simulation.notify(open(&shapes, "r", "square <- function(side) side * side\n"));
    simulation.notify(open(&analysis, "r", "square(4)\n"));
    simulation.notify(open(&namespace, "namespace", "export(square)\n"));
    assert_eq!(unresolved_square(&mut simulation), Some(false));

    simulation.notify(rewrite(&shapes, 2, "cube <- function(side) side^3\n"));
    assert_eq!(unresolved_square(&mut simulation), None);
    simulation.notify(save(&namespace));
    assert_eq!(unresolved_square(&mut simulation), Some(true));

    simulation.notify(rewrite(
        &shapes,
        3,
        "square <- function(side) side * side\n",
    ));
    assert_eq!(unresolved_square(&mut simulation), None);
    simulation.notify(save(&uri("R/never_opened.R")));
    assert_eq!(unresolved_square(&mut simulation), Some(false));
}

#[tokio::test]
async fn malformed_config_falls_back_to_defaults_and_reports() {
    let mut context = setup_test(&[("ry.toml", "[check]\ntyping = 1\n")]).await;
    let message = context.recv_message().await;
    assert!(
        message.message.contains("invalid config"),
        "{}",
        message.message
    );

    let config = context.workspace_uri("ry.toml");
    let published = context.recv_first_diagnostics(&config).await.diagnostics;
    assert_eq!(published.len(), 1, "{published:?}");
    assert_eq!(
        published[0].code,
        Some(NumberOrString::String("config".to_owned()))
    );
    assert!(
        published[0].message.contains("invalid config"),
        "{}",
        published[0].message
    );

    let uri = context.open("R/clean.R", "x <- 1\n");
    let published = messages(context.recv_diagnostics(&uri).await);
    assert!(published.is_empty(), "{published:?}");
    context.shutdown().await;
}

#[tokio::test]
async fn ancestor_config_governs_a_workspace_without_its_own() {
    let mut context = setup_test(&[("../ry.toml", "[format]\nindent-width = 7\n")]).await;
    let text = "f <- function(x) {\nx + 1\n}\n";
    let uri = context.open("R/indent.R", text);
    context.drain_diagnostics();
    let formatted = context.formatted(&uri, text).await;
    assert!(
        formatted.contains("       x + 1"),
        "expected 7-space indentation from the ancestor config, got:\n{formatted}"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn config_reloads_and_a_failed_reload_keeps_the_previous_config() {
    let mut context = setup_test(&[("ry.toml", "[format]\nindent-width = 4\n")]).await;
    let text = "f <- function(x) {\nx + 1\n}\n";
    let uri = context.open("R/indent.R", text);
    context.drain_diagnostics();
    let indented = |width: usize| format!("f <- function(x) {{\n{}x + 1\n}}\n", " ".repeat(width));
    assert_eq!(
        context.formatted(&uri, text).await,
        indented(4),
        "the initial config governs"
    );

    fs::write(
        context.workspace_dir.join("ry.toml"),
        "[format]\nindent-width = 3\n",
    )
    .expect("update config");
    context.notify_watched_file_changed("ry.toml", FileChangeType::CHANGED);
    assert_eq!(
        context.formatted(&uri, text).await,
        indented(3),
        "the reloaded config governs"
    );

    fs::write(
        context.workspace_dir.join("ry.toml"),
        "[check]\ntyping = 1\n",
    )
    .expect("write broken config");
    context.notify_watched_file_changed("ry.toml", FileChangeType::CHANGED);
    let message = context.recv_message().await;
    assert!(
        message
            .message
            .contains("keeping the previous configuration"),
        "{}",
        message.message
    );
    assert_eq!(
        context.formatted(&uri, text).await,
        indented(3),
        "the previous config keeps governing"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn config_reload_refreshes_push_diagnostics() {
    let mut context = setup_test(&[("ry.toml", "[check]\nunused = false\n")]).await;
    let uri = context.open("R/dead.R", "f <- function() {\n  dead <- 1\n  2\n}\n");
    let settled = messages(context.recv_diagnostics(&uri).await);
    assert!(settled.is_empty(), "unused is off initially: {settled:?}");

    fs::write(
        context.workspace_dir.join("ry.toml"),
        "[check]\nunused = true\n",
    )
    .expect("update config");
    context.notify_watched_file_changed("ry.toml", FileChangeType::CHANGED);

    let refreshed = messages(context.recv_diagnostics(&uri).await);
    assert!(
        mentions(&refreshed, "never used"),
        "the config toggle re-publishes with the unused finding: {refreshed:?}"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn config_reload_requests_refresh_for_pull_clients() {
    let mut context = setup_with(
        &[("ry.toml", "[check]\nunused = false\n")],
        pull_capabilities(true),
    )
    .await;
    context.open("R/dead.R", "f <- function() 1\n");
    fs::write(
        context.workspace_dir.join("ry.toml"),
        "[check]\nunused = true\n",
    )
    .expect("update config");
    context.notify_watched_file_changed("ry.toml", FileChangeType::CHANGED);
    context.recv_refresh().await;
    context.shutdown().await;
}

#[tokio::test]
async fn deeply_nested_documents_do_not_kill_the_server() {
    let mut context = setup_test(&[]).await;

    let deep = format!("value <- {}1{}\n", "f(".repeat(900), ")".repeat(900));
    let deep_uri = context.open("R/deep_valid.R", &deep);
    context.recv_diagnostics(&deep_uri).await;

    let malformed = format!("value <- {}1{}\n", "f(".repeat(2000), ")".repeat(1000));
    let malformed_uri = context.open("R/deep_malformed.R", &malformed);
    context.recv_diagnostics(&malformed_uri).await;

    // Formatting recurses over the tree too; it must answer or refuse without dying.
    let formatted = context.formatting(&deep_uri).await;
    assert!(
        matches!(formatted, Ok(_) | Err(async_lsp::Error::Response(_))),
        "{formatted:?}"
    );

    let probe_uri = context.open("R/probe.R", "x <- 1\n");
    let published = messages(context.recv_diagnostics(&probe_uri).await);
    assert!(
        published.is_empty(),
        "the server still answers cleanly after the deep documents: {published:?}"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn namespace_buffer_publishes_import_validation() {
    let mut context = setup_test(&[]).await;
    let uri = context.open(
        "NAMESPACE",
        "import(stats)\nimportFrom(stats, sd, medain)\nimportFrom(dplyr, mutate)\n",
    );
    let published = context.recv_first_diagnostics(&uri).await.diagnostics;
    assert_eq!(
        published.len(),
        1,
        "only the known-namespace typo is reported: {published:?}"
    );
    let diagnostic = &published[0];
    assert!(
        diagnostic
            .message
            .contains("`medain` is not exported by `stats`, so this package will not load"),
        "unexpected message: {diagnostic:?}"
    );
    assert_eq!(
        diagnostic.severity,
        Some(DiagnosticSeverity::ERROR),
        "R refuses to load such a package: {diagnostic:?}"
    );
    assert_eq!(
        diagnostic.range.start.line, 1,
        "reports on the importFrom line"
    );

    context.change(
        &uri,
        2,
        Some(Range::new(Position::new(1, 22), Position::new(1, 28))),
        "median",
    );
    let published = context.recv_first_diagnostics(&uri).await.diagnostics;
    assert!(
        published.is_empty(),
        "the corrected NAMESPACE is clean: {published:?}"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn initialize_without_r_directory() {
    let mut context = launch(Launch {
        without_r_directory: true,
        ..Launch::default()
    })
    .await;
    assert!(
        context
            .init_result
            .capabilities
            .text_document_sync
            .is_some(),
        "expected initialize to succeed without an R directory"
    );

    fs::create_dir_all(context.workspace_dir.join("R")).expect("create R directory");
    fs::write(context.workspace_dir.join("R/created_later.R"), "x <- T\n")
        .expect("write test file");
    context.notify_watched_file_changed("R/created_later.R", FileChangeType::CREATED);

    let uri = context.open("R/created_later.R", "x <- T\n");
    let published = messages(context.recv_diagnostics(&uri).await);
    assert!(
        mentions(&published, "TRUE"),
        "expected diagnostics after creating R directory and file, got: {published:?}"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn requests_for_unopened_non_file_uris_answer_gracefully() {
    let mut context = setup_test(&[("R/main.R", "x <- 1L")]).await;
    let untitled = Url::parse("untitled:Untitled-9").expect("untitled uri should parse");

    let hover = context.hover(&untitled, 0, 0).await;
    assert!(
        matches!(hover, Err(_) | Ok(None)),
        "hover on an unopened non-file uri must be answered, got: {hover:?}"
    );

    let report = context.document_diagnostic(&untitled, None).await;
    assert!(
        matches!(
            report,
            DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(_))
        ),
        "a pull on an unopened non-file uri returns an empty full report"
    );

    let uri = context.open("R/main.R", "x <- 1L");
    context.recv_diagnostics(&uri).await;
    context.shutdown().await;
}

#[tokio::test]
async fn untitled_document_is_served_as_a_standalone_script() {
    let mut context = setup_test(&[]).await;
    let untitled = Url::parse("untitled:Untitled-1").expect("untitled uri should parse");
    context.open_uri(&untitled, "answer <- 42L\nfinal <- answer == NA\n");

    let published = messages(context.recv_diagnostics(&untitled).await);
    assert!(
        mentions(&published, "is.na()"),
        "expected the equals-na lint on the untitled buffer, got: {published:?}"
    );

    let markdown = context.hover_markdown(&untitled, 1, 10).await;
    assert!(markdown.contains("integer"), "{markdown}");
    context.shutdown().await;
}

#[tokio::test]
async fn did_close_survives_a_failing_disk_reread() {
    let mut context = setup_test(&[]).await;
    fs::create_dir_all(context.workspace_dir.join("R/casualty.R"))
        .expect("create directory posing as a source file");

    let casualty = context.open("R/casualty.R", "x <- 1\n");
    context.drain_diagnostics();
    context.close(&casualty);

    let uri = context.open("R/still_alive.R", "x <- T\n");
    let published = messages(context.recv_diagnostics(&uri).await);
    assert!(
        mentions(&published, "TRUE"),
        "expected the server to survive the failing close-time re-read, got: {published:?}"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn an_open_buffer_shadows_the_disk_until_closed() {
    let mut context = setup_with(
        &[
            ("R/helper.R", "helper <- function() 1L\n"),
            ("R/consumer.R", "value <- helper()\n"),
        ],
        pull_capabilities(false),
    )
    .await;
    let helper = context.open("R/helper.R", "helper <- function() 1L\n");
    let consumer = context.open("R/consumer.R", "value <- helper()\n");

    fs::write(
        context.workspace_dir.join("R/helper.R"),
        "renamed_on_disk <- 1L\n",
    )
    .expect("rewrite helper on disk");
    context.notify_watched_file_changed("R/helper.R", FileChangeType::CHANGED);
    let disk_changed = report_messages(context.document_diagnostic(&consumer, None).await);
    assert!(!mentions(&disk_changed, "`helper`"), "{disk_changed:?}");

    fs::write(
        context.workspace_dir.join("R/helper.R"),
        "helper <- function() 1L\n",
    )
    .expect("restore helper on disk");
    context.change(&helper, 2, None, "renamed_in_buffer <- 1L\n");
    let edited = report_messages(context.document_diagnostic(&consumer, None).await);
    assert!(mentions(&edited, "`helper`"), "{edited:?}");

    context.close(&helper);
    let closed = report_messages(context.document_diagnostic(&consumer, None).await);
    assert!(!mentions(&closed, "`helper`"), "{closed:?}");
    context.shutdown().await;
}

#[tokio::test]
async fn a_malformed_edit_suppresses_then_restores_semantic_diagnostics() {
    let mut context = setup_with(&[], pull_capabilities(false)).await;
    let uri = context.open("R/main.R", "value <- helper()\n");
    let clean = report_messages(context.document_diagnostic(&uri, None).await);
    assert!(mentions(&clean, "`helper`"), "{clean:?}");

    context.change(&uri, 2, None, "value <- helper(\n");
    let malformed = report_messages(context.document_diagnostic(&uri, None).await);
    assert!(!mentions(&malformed, "`helper`"), "{malformed:?}");
    assert!(!malformed.is_empty(), "the syntax error is reported");

    context.change(&uri, 3, None, "value <- helper()\n");
    let restored = report_messages(context.document_diagnostic(&uri, None).await);
    assert!(mentions(&restored, "`helper`"), "{restored:?}");
    context.shutdown().await;
}

#[tokio::test]
async fn pull_diagnostics_match_pushed_across_files() {
    let mut context = setup_test(&[]).await;
    let file_a = context.open("R/match_a.R", "x <- T\n");
    let file_b = context.open("R/match_b.R", "y <- F\n");

    let pushed_a = messages(context.recv_diagnostics(&file_a).await);
    let pushed_b = messages(context.recv_diagnostics(&file_b).await);
    let pulled_a = report_messages(context.document_diagnostic(&file_a, None).await);
    let pulled_b = report_messages(context.document_diagnostic(&file_b, None).await);

    assert_eq!(pulled_a, pushed_a);
    assert_eq!(pulled_b, pushed_b);
    assert!(!pulled_a.is_empty() && !pulled_b.is_empty());
    context.shutdown().await;
}

#[tokio::test]
async fn breaking_one_file_leaves_its_dependents_untouched() {
    let mut context = setup_test(&[]).await;
    let library = context.open("R/library.R", "shared_helper <- function() 1L\n");
    let consumer = context.open("R/consumer.R", "value <- shared_helper()\n");
    let settled = messages(context.recv_diagnostics(&consumer).await);
    assert!(settled.is_empty(), "the consumer starts clean: {settled:?}");

    context.change(
        &library,
        2,
        Some(Range::new(Position::new(1, 0), Position::new(1, 0))),
        "broken <- function() {\n",
    );
    let broken = loop {
        let settled = context.recv_diagnostics(&library).await;
        if !settled.diagnostics.is_empty() {
            break settled;
        }
    };
    assert!(
        broken
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code
                == Some(NumberOrString::String("syntax-error".to_owned()))),
        "the broken file reports its syntax error and nothing else: {:?}",
        broken.diagnostics
    );

    // Saving while broken refreshes every open document; `shared_helper` still resolves.
    context.save(&consumer);
    let after_break = messages(context.recv_diagnostics(&consumer).await);
    assert!(
        after_break.is_empty(),
        "the consumer is untouched while its dependency is mid-edit: {after_break:?}"
    );
    context.shutdown().await;
}

/// The edit is sent only after the held pull announces itself through the marker
/// file, so its cancellation provably lands in flight; the retry must succeed.
#[tokio::test]
async fn cancelled_pull_is_retryable_and_recovers() {
    let marker_dir = tempfile::tempdir().expect("marker dir");
    let marker = marker_dir.path().join("pull.marker");
    let marker_text = marker.to_str().expect("utf-8 marker path");
    let mut context = launch(Launch {
        capabilities: pull_capabilities(false),
        env: &[
            ("RY_TEST_DELAY_PULL_MS", "1000"),
            ("RY_TEST_PULL_MARKER", marker_text),
        ],
        ..Launch::default()
    })
    .await;
    let uri = context.open("R/cancel.R", "x = 1\n");

    // Socket sends are eager, so the request is written before the edit.
    let pending = context
        .server
        .document_diagnostic(diagnostic_params(&uri, None));
    timeout(TIMEOUT, async {
        while !marker.exists() {
            time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the server never started holding the pull");
    context.change(&uri, 2, None, "y <- T\n");

    let result = pending.await;
    let Err(async_lsp::Error::Response(error)) = result else {
        panic!("expected the cancelled-pull error, got {result:?}");
    };
    assert_eq!(error.code, ErrorCode::SERVER_CANCELLED, "{error:?}");
    let data = error.data.as_ref().expect("cancellation data");
    assert_eq!(
        data.get("retriggerRequest")
            .and_then(|value| value.as_bool()),
        Some(true),
        "{data:?}"
    );

    let retried = report_messages(context.document_diagnostic(&uri, None).await);
    assert!(
        mentions(&retried, "TRUE"),
        "expected the boolean-shorthand lint on the edited text: {retried:?}"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn completion() {
    let mut context = setup_test(&[]).await;
    let uri = context.open("R/comp.R", "my_function <- function(x) x\nmy_f\n");
    context.drain_diagnostics();

    let response = context
        .completion(&uri, 1, 4)
        .await
        .expect("completion request failed")
        .expect("expected completions");
    let CompletionResponse::List(list) = response else {
        panic!("expected a CompletionList response carrying isIncomplete");
    };
    assert!(
        !list.is_incomplete,
        "small candidate set should not be marked incomplete"
    );
    let my_function = list
        .items
        .iter()
        .find(|item| item.label == "my_function")
        .unwrap_or_else(|| {
            panic!(
                "expected 'my_function' in completions, got: {:?}",
                list.items
            )
        });
    assert!(
        my_function.insert_text.is_none() && my_function.insert_text_format.is_none(),
        "a non-snippet client must get plain-label insertion"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn completion_inserts_call_snippets_for_functions() {
    let capabilities = ClientCapabilities {
        text_document: Some(TextDocumentClientCapabilities {
            completion: Some(CompletionClientCapabilities {
                completion_item: Some(CompletionItemCapability {
                    snippet_support: Some(true),
                    ..CompletionItemCapability::default()
                }),
                ..CompletionClientCapabilities::default()
            }),
            ..TextDocumentClientCapabilities::default()
        }),
        ..ClientCapabilities::default()
    };
    let mut context = setup_with(&[], capabilities).await;
    let uri = context.open(
        "R/snip.R",
        "snip_args <- function(x) x\nsnip_none <- function() 1L\nsn\n",
    );
    context.drain_diagnostics();

    let response = context
        .completion(&uri, 2, 2)
        .await
        .expect("completion request failed")
        .expect("expected completions");
    let CompletionResponse::List(list) = response else {
        panic!("expected a list response");
    };
    let item = |label: &str| {
        list.items
            .iter()
            .find(|item| item.label == label)
            .unwrap_or_else(|| panic!("expected a {label} item"))
    };
    let snip_args = item("snip_args");
    assert_eq!(
        snip_args.insert_text.as_deref(),
        Some("snip_args($0)"),
        "a function taking arguments drops the cursor between the parens"
    );
    assert_eq!(
        snip_args.insert_text_format,
        Some(InsertTextFormat::SNIPPET)
    );
    assert_eq!(
        snip_args
            .command
            .as_ref()
            .map(|command| command.command.as_str()),
        Some("editor.action.triggerParameterHints"),
        "inserting a call asks the editor for parameter hints"
    );
    assert_eq!(
        item("snip_none").insert_text.as_deref(),
        Some("snip_none()$0"),
        "a zero-argument function drops the cursor past the parens"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn signature_help_labels_parameters_by_offset_or_substring() {
    let offset_capabilities = ClientCapabilities {
        text_document: Some(TextDocumentClientCapabilities {
            signature_help: Some(SignatureHelpClientCapabilities {
                signature_information: Some(SignatureInformationSettings {
                    parameter_information: Some(ParameterInformationSettings {
                        label_offset_support: Some(true),
                    }),
                    ..SignatureInformationSettings::default()
                }),
                ..SignatureHelpClientCapabilities::default()
            }),
            ..TextDocumentClientCapabilities::default()
        }),
        ..ClientCapabilities::default()
    };
    for (capabilities, offsets) in [
        (offset_capabilities, true),
        (ClientCapabilities::default(), false),
    ] {
        let mut context = setup_with(&[], capabilities).await;
        let uri = context.open("R/sig.R", "result <- lapply()\n");
        let help = context
            .signature_help(&uri, 0, 17)
            .await
            .expect("signature_help request failed")
            .expect("signature help expected inside the call");
        // `lapply` is an overload set, so the list carries every declared
        // candidate; the labels under test are the active one's.
        let active = help.active_signature.expect("an active signature") as usize;
        let signature = &help.signatures[active];
        let parameter_texts: Vec<&str> = signature
            .parameters
            .as_ref()
            .expect("signature parameters expected")
            .iter()
            .map(|parameter| match &parameter.label {
                ParameterLabel::LabelOffsets([start, end]) if offsets => signature
                    .label
                    .get(*start as usize..*end as usize)
                    .expect("parameter offsets must slice the label"),
                ParameterLabel::Simple(text) if !offsets => text.as_str(),
                label => panic!("label offset support is {offsets}, but got {label:?}"),
            })
            .collect();
        assert_eq!(
            parameter_texts,
            ["X: list[named: T]", "FUN: fn(T) -> U", "...: Any"]
        );
        assert_eq!(help.active_parameter, Some(0));
        context.shutdown().await;
    }
}

#[tokio::test]
async fn inlay_hints_respect_requested_viewport() {
    let mut context = setup_test(&[]).await;
    let uri = context.open(
        "R/hints.R",
        "count <- 1L\nlabel <- \"hello\"\nratio <- 2L\n",
    );
    context.drain_diagnostics();

    let hints = context
        .inlay_hints(&uri, Range::new(Position::new(1, 0), Position::new(1, 16)))
        .await
        .expect("inlay hint request failed")
        .expect("expected inlay hints");
    let lines: Vec<u32> = hints.iter().map(|hint| hint.position.line).collect();
    assert_eq!(
        lines,
        vec![1],
        "only the in-viewport hint should be returned"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn rename_and_references_use_analysis_across_files() {
    let mut context =
        setup_test(&[("R/a.R", "value <- 1L\n"), ("R/b.R", "result <- value\n")]).await;
    let file_a = context.open("R/a.R", "value <- 1L\n");
    let file_b = context.workspace_uri("R/b.R");
    context.drain_diagnostics();

    let changes = context
        .rename(&file_a, 0, 1, "renamed")
        .await
        .expect("rename request failed")
        .expect("expected rename edit")
        .changes
        .expect("expected rename changes");
    let file_a_edits = changes.get(&file_a).expect("missing file A edits");
    assert_eq!(file_a_edits.len(), 1);
    assert_eq!(file_a_edits[0].new_text, "renamed");
    assert_eq!(file_a_edits[0].range.start, Position::new(0, 0));
    let file_b_edits = changes.get(&file_b).expect("missing file B edits");
    assert_eq!(file_b_edits.len(), 1);
    assert_eq!(file_b_edits[0].range.start, Position::new(0, 10));

    for refused in ["..1", "..12", "if", "_x", "1x"] {
        let result = context.rename(&file_a, 0, 1, refused).await;
        let Err(async_lsp::Error::Response(error)) = result else {
            panic!("expected `{refused}` to be refused, got {result:?}");
        };
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS, "{error:?}");
    }
    for accepted in ["...", "..x", ".x", "x_1.y"] {
        let edit = context
            .rename(&file_a, 0, 1, accepted)
            .await
            .expect("rename request failed");
        assert!(edit.is_some(), "expected `{accepted}` to be accepted");
    }

    let locations = context
        .references(&file_a, 0, 1, true)
        .await
        .expect("references request failed")
        .expect("expected reference locations");
    assert!(
        locations
            .iter()
            .any(|location| location.uri == file_a && location.range.start.line == 0),
        "expected the declaration in file A, got: {locations:?}"
    );
    assert!(
        locations
            .iter()
            .any(|location| location.uri == file_b && location.range.start.character == 10),
        "expected the cross-file use in file B, got: {locations:?}"
    );

    let without_declaration = context
        .references(&file_a, 0, 1, false)
        .await
        .expect("references request failed")
        .expect("expected reference locations");
    assert!(
        without_declaration
            .iter()
            .all(|location| location.uri != file_a),
        "expected the declaration to be excluded, got: {without_declaration:?}"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn document_symbols_cover_functions_type_definitions_and_classes() {
    let mut context = setup_test(&[]).await;
    let functions = context.open(
        "R/syms.R",
        "add <- function(x, y) x + y\nmultiply <- function(a, b) a * b\n",
    );
    let types = context.open(
        "R/typed_syms.R",
        "#: @type point {list{x: double, y: double}}\n\n#: @alias points {list[point]}\nmake <- function() 1L\n",
    );
    let classes = context.open(
        "R/classes.R",
        "setClass(\"Person\", representation(name = \"character\"))\n\
         Account <- R6Class(\"Account\",\n\
         \x20 public = list(\n\
         \x20   balance = 0,\n\
         \x20   deposit = function(amount) invisible(self)\n\
         \x20 )\n\
         )\n",
    );
    context.drain_diagnostics();
    let find = |symbols: &[DocumentSymbol], name: &str| -> DocumentSymbol {
        symbols
            .iter()
            .find(|symbol| symbol.name == name)
            .cloned()
            .unwrap_or_else(|| panic!("expected `{name}` in the outline: {symbols:?}"))
    };

    let symbols = context.document_symbols(&functions).await;
    assert_eq!(find(&symbols, "add").kind, SymbolKind::FUNCTION);
    find(&symbols, "multiply");

    let symbols = context.document_symbols(&types).await;
    let point = find(&symbols, "point");
    assert_eq!(point.kind, SymbolKind::STRUCT);
    assert_eq!(point.detail.as_deref(), Some("@type"));
    assert_eq!(find(&symbols, "points").kind, SymbolKind::INTERFACE);
    // Item bindings still appear alongside type definitions.
    find(&symbols, "make");

    let symbols = context.document_symbols(&classes).await;
    assert_eq!(find(&symbols, "Person").kind, SymbolKind::CLASS);
    let account = find(&symbols, "Account");
    assert_eq!(account.kind, SymbolKind::CLASS);
    let members = account.children.as_deref().expect("R6 members nest");
    assert_eq!(find(members, "balance").kind, SymbolKind::FIELD);
    let deposit = find(members, "deposit");
    assert_eq!(deposit.kind, SymbolKind::METHOD);
    assert_eq!(deposit.detail.as_deref(), Some("fn(amount)"));
    context.shutdown().await;
}

#[tokio::test]
async fn out_of_bounds_positions_are_safe_on_every_entry_point() {
    let mut context = setup_test(&[]).await;
    let uri = context.open("R/oob.R", "alpha <- 1\n\nbeta <- 2\n");
    context.drain_diagnostics();

    // A character past the end of the empty line 1, and a line past the end.
    for (line, character) in [(1, 50), (50, 0)] {
        context
            .hover(&uri, line, character)
            .await
            .expect("hover must not panic the server");
        context
            .definition(&uri, line, character)
            .await
            .expect("definition must not panic the server");
        context
            .references(&uri, line, character, true)
            .await
            .expect("references must not panic the server");
        context
            .completion(&uri, line, character)
            .await
            .expect("completion must not panic the server");
        let signature = context
            .signature_help(&uri, line, character)
            .await
            .expect("signature help must not panic the server");
        assert!(signature.is_none(), "OOB signature help should be None");
        let rename = context
            .rename(&uri, line, character, "renamed")
            .await
            .expect("rename must not panic the server");
        assert!(rename.is_none(), "OOB rename should be None");
    }

    // Inlay hints over an oversized viewport are clamped, not fatal.
    context
        .inlay_hints(&uri, Range::new(Position::new(0, 0), Position::new(99, 99)))
        .await
        .expect("inlay hints must not panic the server");
    context.shutdown().await;
}

#[tokio::test]
async fn ry_syntax_gets_semantic_tokens() {
    let mut context = setup_test(&[]).await;
    let source = "type Shape<T> = :Circle(radius: T) | :Empty\n\
                  area <- function(s: Shape<double>) {\n\
                  \x20 match (s) {\n\
                  \x20   :Circle(radius = r) => r\n\
                  \x20   :Empty => 0\n\
                  \x20 }\n\
                  }\n";
    let uri = context.open("R/tokens.R", source);
    context.drain_diagnostics();
    let tokens = context.semantic_tokens(&uri).await;
    let lines: Vec<&str> = source.lines().collect();
    let (mut line, mut column) = (0usize, 0usize);
    let mut classified = Vec::new();
    for token in &tokens.data {
        line += token.delta_line as usize;
        column = if token.delta_line == 0 {
            column + token.delta_start as usize
        } else {
            token.delta_start as usize
        };
        let text = &lines[line][column..column + token.length as usize];
        classified.push((text.to_owned(), token.token_type));
    }
    // Legend indices: type 0, typeParameter 1, parameter 2, operator 3, decorator 4,
    // keyword 5, enumMember 6, function 7, namespace 8.
    for expected in [
        ("area", 7),
        ("s", 2),
        ("type", 5),
        ("Shape", 0),
        ("T", 1),
        ("Circle", 6),
        ("radius", 2),
        ("Empty", 6),
        ("match", 5),
        ("=>", 3),
    ] {
        assert!(
            classified
                .iter()
                .any(|(text, class)| text == expected.0 && *class == expected.1),
            "{expected:?} missing from {classified:?}"
        );
    }
    assert!(
        !classified.iter().any(|(text, _)| text == "r"),
        "a local that is neither a function nor a parameter stays with the R grammar: {classified:?}"
    );
    context.shutdown().await;
}

#[tokio::test]
async fn stub_documents_are_served_with_parse_diagnostics() {
    let mut context = setup_test(&[]).await;
    let uri = context.open(
        "stubs/project.Rtypes",
        "good_helper : fn(x: double) -> double\nsize : Frobnicate\n",
    );
    let published = context.recv_first_diagnostics(&uri).await.diagnostics;
    assert_eq!(published.len(), 1, "{published:?}");
    let diagnostic = &published[0];
    assert!(
        diagnostic.message.contains("does not load") && diagnostic.message.contains("Frobnicate"),
        "{diagnostic:?}"
    );
    assert_eq!(diagnostic.range.start.line, 1, "whole-line on the bad line");

    context.change(&uri, 2, None, "good_helper : fn(x: double) -> double\n");
    let published = context.recv_first_diagnostics(&uri).await.diagnostics;
    assert!(published.is_empty(), "{published:?}");
    context.shutdown().await;
}

#[tokio::test]
async fn stub_documents_answer_pull_diagnostics() {
    let mut context = setup_with(&[], pull_capabilities(false)).await;
    let uri = context.open("stubs/project.Rtypes", "size : Frobnicate\n");
    let items = report_messages(context.document_diagnostic(&uri, None).await);
    assert_eq!(items.len(), 1, "{items:?}");
    assert!(items[0].contains("does not load"), "{items:?}");
    context.shutdown().await;
}

#[tokio::test]
async fn stub_documents_get_semantic_tokens_and_type_definitions() {
    let mut context = setup_test(&[]).await;
    let uri = context.open(
        "stubs/project.Rtypes",
        "@type frame\nmake_frame : fn(n: integer) -> frame\n",
    );
    context.drain_diagnostics();

    let tokens = context.semantic_tokens(&uri).await;
    assert!(
        !tokens.data.is_empty(),
        "a stub buffer must produce semantic tokens"
    );

    // The cursor sits on the `frame` return-type reference (line 1, col 32).
    let location = context.definition_location(&uri, 1, 32).await;
    assert_eq!(location.uri, uri);
    assert_eq!(
        location.range,
        Range::new(Position::new(0, 6), Position::new(0, 11))
    );
    context.shutdown().await;
}

#[tokio::test]
async fn pull_client_opening_workspace_file_never_receives_push_and_clears_vector_logic_lint() {
    let buggy = "check_value <- function(d) {\n  if (is.na(d) | is.infinite(d)) {\n    return(TRUE)\n  }\n  FALSE\n}\n";
    let fixed = "check_value <- function(d) {\n  if (is.na(d) || is.infinite(d)) {\n    return(TRUE)\n  }\n  FALSE\n}\n";
    let expected = "use ||, not |, in an `if` condition: | works element by element and always evaluates both sides";

    for refresh_support in [true, false] {
        let mut context = setup_with(
            &[
                ("DESCRIPTION", "Package: guards\nVersion: 0.1.0\n"),
                ("R/check.R", buggy),
            ],
            pull_capabilities(refresh_support),
        )
        .await;
        // Let startup warm-up finish before opening the workspace file so `did_open` takes the
        // `pending_lowering` path (matching an editor opening a file after startup).
        time::sleep(Duration::from_millis(200)).await;
        let uri = context.open("R/check.R", buggy);

        let DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(initial)) =
            context.document_diagnostic(&uri, None).await
        else {
            panic!("expected a full diagnostic report after didOpen");
        };
        assert_eq!(
            initial.full_document_diagnostic_report.items.len(),
            1,
            "{initial:?}"
        );
        assert_eq!(
            initial.full_document_diagnostic_report.items[0].message,
            expected
        );
        let id_buggy = initial
            .full_document_diagnostic_report
            .result_id
            .expect("result_id on initial report");

        // Let idle lowering and warming finish; a pull client must still never receive a push.
        time::sleep(Duration::from_millis(200)).await;
        assert!(
            context.diagnostics.try_recv().is_err(),
            "pull client (refresh={refresh_support}) must never receive publishDiagnostics after didOpen"
        );

        // Repeating with `previous_result_id` reports Unchanged.
        let repeat = context
            .document_diagnostic(&uri, Some(id_buggy.clone()))
            .await;
        assert!(
            matches!(
                repeat,
                DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Unchanged(_))
            ),
            "expected Unchanged repeat, got {repeat:?}"
        );

        // Incremental range edit inserting a second `|` right after `|` (col 16 on line 1).
        let pipe_end = Position::new(1, 16);
        context.change(&uri, 2, Some(Range::new(pipe_end, pipe_end)), "|");
        let DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(cleared)) =
            context
                .document_diagnostic(&uri, Some(id_buggy.clone()))
                .await
        else {
            panic!("expected a full report after incremental `|` -> `||` edit");
        };
        assert!(
            cleared.full_document_diagnostic_report.items.is_empty(),
            "vector-logic lint must clear after incremental edit: {cleared:?}"
        );
        let id_clean = cleared
            .full_document_diagnostic_report
            .result_id
            .expect("result_id on clean report");
        assert_ne!(id_clean, id_buggy);

        // Repeat pull on clean buffer returns Unchanged.
        let repeat_clean = context
            .document_diagnostic(&uri, Some(id_clean.clone()))
            .await;
        assert!(
            matches!(
                repeat_clean,
                DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Unchanged(_))
            ),
            "expected Unchanged clean repeat, got {repeat_clean:?}"
        );

        // Full-text `didChange` (`range: None`) re-introducing `|` and then fixing it to `||`.
        context.change(&uri, 3, None, buggy);
        let DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(reintroduced)) =
            context
                .document_diagnostic(&uri, Some(id_clean.clone()))
                .await
        else {
            panic!("expected a full report after full-text edit re-introducing `|`");
        };
        assert_eq!(
            reintroduced.full_document_diagnostic_report.items.len(),
            1,
            "{reintroduced:?}"
        );
        let id_again = reintroduced
            .full_document_diagnostic_report
            .result_id
            .expect("result_id on reintroduced report");

        context.change(&uri, 4, None, fixed);
        let DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(cleared_full)) =
            context.document_diagnostic(&uri, Some(id_again)).await
        else {
            panic!("expected a full report after full-text edit fixing `|` -> `||`");
        };
        assert!(
            cleared_full
                .full_document_diagnostic_report
                .items
                .is_empty(),
            "vector-logic lint must clear after full-text edit: {cleared_full:?}"
        );

        context.save(&uri);
        time::sleep(Duration::from_millis(200)).await;
        assert!(
            context.diagnostics.try_recv().is_err(),
            "pull client (refresh={refresh_support}) must never receive publishDiagnostics"
        );
        context.shutdown().await;
    }
}

#[tokio::test]
async fn push_client_clears_vector_logic_lint_after_incremental_full_and_quickfix_edits() {
    let buggy = "check_value <- function(d) {\n  if (is.na(d) | is.infinite(d)) {\n    return(TRUE)\n  }\n  FALSE\n}\n";
    let fixed = "check_value <- function(d) {\n  if (is.na(d) || is.infinite(d)) {\n    return(TRUE)\n  }\n  FALSE\n}\n";
    let expected = "use ||, not |, in an `if` condition: | works element by element and always evaluates both sides";

    let mut context = setup_test(&[
        ("DESCRIPTION", "Package: guards\nVersion: 0.1.0\n"),
        ("R/check.R", buggy),
    ])
    .await;
    let uri = context.open("R/check.R", buggy);
    let settled = context.recv_diagnostics(&uri).await;
    assert_eq!(messages(settled), vec![expected.to_owned()]);

    // Incremental range edit replacing `|` (line 1, col 15..16) with `||`.
    context.change(
        &uri,
        2,
        Some(Range::new(Position::new(1, 15), Position::new(1, 16))),
        "||",
    );
    let first_wave = context.recv_first_diagnostics(&uri).await;
    assert_eq!(first_wave.version, Some(2));
    assert!(
        first_wave.diagnostics.is_empty(),
        "first wave must clear vector-logic after incremental edit: {first_wave:?}"
    );
    let settled = context.recv_diagnostics(&uri).await;
    assert!(
        settled.diagnostics.is_empty(),
        "settled wave must clear vector-logic after incremental edit: {settled:?}"
    );

    // Full-text `didChange` (`range: None`) re-introducing `|` and then fixing it to `||`.
    context.change(&uri, 3, None, buggy);
    assert_eq!(
        messages(context.recv_diagnostics(&uri).await),
        vec![expected.to_owned()]
    );
    context.change(&uri, 4, None, fixed);
    let first_wave = context.recv_first_diagnostics(&uri).await;
    assert_eq!(first_wave.version, Some(4));
    assert!(
        first_wave.diagnostics.is_empty(),
        "first wave must clear vector-logic after full-text edit: {first_wave:?}"
    );
    let settled = context.recv_diagnostics(&uri).await;
    assert!(
        settled.diagnostics.is_empty(),
        "settled wave must clear vector-logic after full-text edit: {settled:?}"
    );

    // Quick fix via `textDocument/codeAction`.
    context.change(&uri, 5, None, buggy);
    assert_eq!(
        messages(context.recv_diagnostics(&uri).await),
        vec![expected.to_owned()]
    );
    let actions = context
        .code_actions(&uri, Range::new(Position::new(1, 15), Position::new(1, 16)))
        .await;
    let action = actions
        .into_iter()
        .find_map(|item| match item {
            CodeActionOrCommand::CodeAction(action) if action.title == "Change to `||`" => {
                Some(action)
            }
            _ => None,
        })
        .expect("expected `Change to `||`` quick fix");
    let edits = action
        .edit
        .and_then(|edit| edit.changes)
        .and_then(|mut changes| changes.remove(&uri))
        .expect("quick fix edits");
    assert_eq!(edits.len(), 1);
    context.change(&uri, 6, Some(edits[0].range), &edits[0].new_text);
    let first_wave = context.recv_first_diagnostics(&uri).await;
    assert_eq!(first_wave.version, Some(6));
    assert!(
        first_wave.diagnostics.is_empty(),
        "first wave must clear vector-logic after quick fix: {first_wave:?}"
    );
    let settled = context.recv_diagnostics(&uri).await;
    assert!(
        settled.diagnostics.is_empty(),
        "settled wave must clear vector-logic after quick fix: {settled:?}"
    );
    context.shutdown().await;
}

/// Every lint that ships a quick fix clears its own diagnostic when the quick fix returned by
/// `textDocument/codeAction` is applied via incremental `didChange`, under both pull and push
/// diagnostics, and pull clients never receive pushed document diagnostics.
#[test]
fn every_lint_quick_fix_clears_its_diagnostic_via_code_action() {
    let cases: &[(&str, &str)] = &[
        ("any-is-na", "f <- function(x) if (any(is.na(x))) 1\n"),
        ("assignment-operator", "value = 1L\n"),
        ("boolean-shorthand", "flag <- T\n"),
        (
            "class-equals",
            "f <- function(x) if (class(x) == \"lm\") 1\n",
        ),
        ("comparison-negation", "f <- function(x) if (!(x == 1)) 1\n"),
        (
            "condition-message",
            "f <- function(x) stop(paste0(\"bad \", x))\n",
        ),
        ("empty-assignment", "value <- {}\n"),
        ("equals-na", "f <- function(x) if (x == NA) 1\n"),
        ("fixed-regex", "f <- function(x) grepl(\"abc\", x)\n"),
        ("length-levels", "f <- function(x) length(levels(x))\n"),
        (
            "length-sequence",
            "f <- function(x) for (i in 1:length(x)) i\n",
        ),
        ("length-test", "f <- function(x) if (length(x == 0)) 1\n"),
        ("lengths", "f <- function(x) sapply(x, length)\n"),
        ("literal-coercion", "value <- as.integer(1)\n"),
        ("matrix-apply", "f <- function(m) apply(m, 1, sum)\n"),
        ("numeric-leading-zero", "value <- .5\n"),
        ("nzchar", "f <- function(x) nchar(x) == 0\n"),
        ("order-subset", "f <- function(x) x[order(x)]\n"),
        ("outer-negation", "f <- function(x) all(!x)\n"),
        (
            "paste-sep",
            "f <- function(x) paste(\"a\", x, sep = \"\")\n",
        ),
        ("redundant-equals", "f <- function(ok) if (ok == TRUE) 1\n"),
        (
            "redundant-return",
            "f <- function(x) {\n  return(x + 1)\n}\n",
        ),
        ("sample-int", "f <- function(n) sample(1:n, 2)\n"),
        ("scalar-in", "f <- function(x) x %in% \"a\"\n"),
        ("single-quotes", "value <- 'hello'\n"),
        (
            "testthat-expectation",
            "f <- function(x) expect_equal(x, NULL)\n",
        ),
        (
            "trailing-comma",
            "f <- function(a, b) a + b\nvalue <- f(1, 2,)\n",
        ),
        ("unnecessary-concatenation", "value <- c(\"a\")\n"),
        (
            "unnecessary-lambda",
            "f <- function(xs) lapply(xs, function(x) toupper(x))\n",
        ),
        (
            "vector-logic",
            "f <- function(d) if (is.na(d) | is.infinite(d)) 1\n",
        ),
        (
            "which-grepl",
            "f <- function(x) which(grepl(\"a\", x, fixed = TRUE))\n",
        ),
        (
            "while-true",
            "f <- function() {\n  while (TRUE) {\n    break\n  }\n}\n",
        ),
        ("yoda-test", "f <- function(x) expect_equal(2, x)\n"),
    ];
    let mut config = String::from("[lint]\n");
    for (code, _) in cases {
        config.push_str(&format!("{code} = \"warn\"\n"));
    }

    for pull_diagnostics in [true, false] {
        for (code, source) in cases {
            let temp_dir = tempfile::tempdir().expect("tempdir");
            let root = temp_dir.path();
            fs::write(root.join("DESCRIPTION"), "Package: fixes\nVersion: 0.1.0\n")
                .expect("write DESCRIPTION");
            fs::write(root.join("ry.toml"), &config).expect("write ry.toml");
            fs::create_dir_all(root.join("R")).expect("create R/");
            let file_path = root.join("R/case.R");
            fs::write(&file_path, source).expect("write R/case.R");
            let uri = Url::from_file_path(&file_path).expect("file URI");

            let mut simulation = Simulation::start(
                root,
                ClientOptions {
                    pull_diagnostics,
                    utf8: false,
                    cold: false,
                },
            );
            simulation.notify(Notification::DidOpen(DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(
                    uri.clone(),
                    "r".to_owned(),
                    1,
                    (*source).to_owned(),
                ),
            }));
            simulation.settle();

            if pull_diagnostics {
                for message in simulation.drain_outgoing() {
                    if let Outgoing::PublishDiagnostics(params) = message {
                        panic!("pull mode pushed diagnostics on open for `{code}`: {params:?}");
                    }
                }
            } else {
                let last_push = simulation
                    .drain_outgoing()
                    .into_iter()
                    .filter_map(|message| match message {
                        Outgoing::PublishDiagnostics(params) if params.uri == uri => Some(params),
                        _ => None,
                    })
                    .next_back()
                    .unwrap_or_else(|| panic!("push mode emitted nothing for `{code}`"));
                assert!(
                    last_push
                        .diagnostics
                        .iter()
                        .any(|d| d.code == Some(NumberOrString::String((*code).to_owned()))),
                    "push mode missed `{code}` in {last_push:?}"
                );
            }

            let pull_id = simulation.document_diagnostic(&uri, None);
            simulation.settle();
            let report = simulation
                .take_response(pull_id)
                .expect("pull response")
                .expect("pull ok");
            let items: Vec<Diagnostic> =
                serde_json::from_value(report["items"].clone()).expect("items deserialize");
            let target = items
                .iter()
                .find(|d| d.code == Some(NumberOrString::String((*code).to_owned())))
                .unwrap_or_else(|| panic!("expected `{code}` diagnostic in {items:?}"));
            let previous_result_id = report["resultId"].as_str().map(str::to_owned);

            let action_id =
                simulation.code_action(&uri, target.range, Some(vec![CodeActionKind::QUICKFIX]));
            simulation.settle();
            let actions_value = simulation
                .take_response(action_id)
                .expect("codeAction response")
                .expect("codeAction ok");
            let actions: Vec<CodeAction> = serde_json::from_value(actions_value.clone())
                .unwrap_or_else(|error| {
                    panic!("codeAction for `{code}`: {error} in {actions_value}")
                });
            let edits = actions
                .iter()
                .find_map(|action| {
                    action
                        .edit
                        .as_ref()
                        .and_then(|edit| edit.changes.as_ref())
                        .and_then(|changes| changes.get(&uri))
                        .filter(|edits| !edits.is_empty())
                        .cloned()
                })
                .unwrap_or_else(|| panic!("no quick-fix edit offered for `{code}`: {actions:?}"));
            let changes: Vec<TextDocumentContentChangeEvent> = edits
                .into_iter()
                .map(|edit| TextDocumentContentChangeEvent {
                    range: Some(edit.range),
                    range_length: None,
                    text: edit.new_text,
                })
                .collect();
            simulation.notify(Notification::DidChange(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier::new(uri.clone(), 2),
                content_changes: changes,
            }));
            simulation.settle();

            let outgoing = simulation.drain_outgoing();
            if pull_diagnostics {
                for message in outgoing {
                    if let Outgoing::PublishDiagnostics(params) = message {
                        panic!("pull mode pushed diagnostics after fix for `{code}`: {params:?}");
                    }
                }
            } else {
                let pushes: Vec<PublishDiagnosticsParams> = outgoing
                    .into_iter()
                    .filter_map(|message| match message {
                        Outgoing::PublishDiagnostics(params) if params.uri == uri => Some(params),
                        _ => None,
                    })
                    .collect();
                assert!(
                    pushes.len() >= 2,
                    "push mode should emit first and settled waves for `{code}`: {pushes:?}"
                );
                for push in &pushes {
                    assert!(
                        !push
                            .diagnostics
                            .iter()
                            .any(|d| d.code == Some(NumberOrString::String((*code).to_owned()))),
                        "push mode kept stale `{code}` after quick fix: {push:?}"
                    );
                }
            }

            let after_id = simulation.document_diagnostic(&uri, previous_result_id);
            simulation.settle();
            let after_report = simulation
                .take_response(after_id)
                .expect("after pull response")
                .expect("after pull ok");
            assert_eq!(
                after_report["kind"].as_str(),
                Some("full"),
                "fixing `{code}` must yield a Full pull report, got {after_report}"
            );
            let after_items: Vec<Diagnostic> =
                serde_json::from_value(after_report["items"].clone())
                    .expect("after items deserialize");
            assert!(
                !after_items
                    .iter()
                    .any(|d| d.code == Some(NumberOrString::String((*code).to_owned()))),
                "pull mode kept stale `{code}` after quick fix: {after_items:?}"
            );
        }
    }
}
