//! An async-lsp frontend plus one worker thread owning the salsa database. Edits
//! cancel in-flight analysis cooperatively; a worker panic terminates the process.
//!
//! The worker never touches the transport or a thread directly: its outgoing traffic goes
//! through [`Outbox`] and its scheduling through [`run_job`], so [`simulation`] can drive the
//! same code from one seed without a socket, a runtime or a second thread.

pub mod simulation;

use {
    crate::{
        check_cache,
        cli::{
            analysable_source, collect_r_files, data_file_key, document_kind, exclude_matcher,
            is_package_source, lazy_datasets, project_order, project_stub_paths,
            read_project_stubs, scan_data_files, sniff_data_file,
        },
        config::{
            CONFIG_FILE_NAME, CONFIG_FILE_NAMES, Config, ConfigError, INLINE_ANNOTATIONS_OFF,
            LINTR_FILE_NAME, suggested_table,
        },
        console_link::{ConsoleLink, identifier_at},
        diagnostics::{
            apply_suppressions, document_diagnostics, first_wave_diagnostics, settle_suppressions,
        },
        installed::{InstalledPackages, source_cache},
        namespace::namespace_import_problems,
        position::{LineColumn, LineIndex},
    },
    async_lsp::{
        ClientSocket, ErrorCode, LanguageClient, LanguageServer, ResponseError,
        client_monitor::ClientProcessMonitorLayer,
        lsp_types::{self, request},
        panic::CatchUnwindLayer,
        router::Router,
        server::LifecycleLayer,
        tracing::TracingLayer,
    },
    futures::future::BoxFuture,
    ide::{
        CompletionItem, CompletionKind, DefinitionTarget, DocumentSymbol, DocumentSymbolKind,
        FoldKind, HoverDefinition, NavigationTarget, SemanticClass, SignatureData, StubTarget,
    },
    salsa::{Durability, Setter},
    semantics::{
        AnalysisSettings, DataFiles, DocumentKind, ProjectFiles, RootDatabase, SourceFile,
        SourcePaths,
        diagnostics::{
            Applicability, Diagnostic, Severity, applicable_fixes, parse_stage_diagnostics,
            project_fold_shares, warm_project_folds,
        },
        metadata::{
            NativeSymbols, PackageMetadata, attached_union, attaching_changes_findings,
            file_attached_namespaces, normalized_imports, parse_description_collate,
            parse_description_dependencies, parse_description_package, parse_namespace,
            qualified_names, registered_s3_methods,
        },
        project_global_names,
        stubs::{
            StubSources, after_keyword, namespace_exports, namespace_known,
            shipped_export_manifests, shipped_stub_sources, stub_source_problems,
        },
    },
    simulation::Outgoing,
    std::{
        cmp::Reverse,
        collections::{BTreeMap, BTreeSet, HashMap, HashSet},
        env, fs,
        hash::{DefaultHasher, Hash, Hasher},
        mem,
        num::NonZero,
        ops::{ControlFlow, Range},
        panic::{self, AssertUnwindSafe},
        path::{Path, PathBuf},
        process,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::{Duration, Instant},
    },
    syntax::{
        SyntaxElement, SyntaxKind, SyntaxNode, TextRange, TextSize, TokenAtOffset,
        highlight::classify_type_token,
        is_syntactic_name,
        literate::{is_literate_extension, r_regions, r_source_of_literate},
    },
    tokio::{runtime::Handle, sync::oneshot},
    tower::ServiceBuilder,
};

#[tokio::main(flavor = "current_thread")]
pub async fn run(debug: bool) {
    install_panic_hook();
    let runtime = Handle::current();

    let (server, _) = async_lsp::MainLoop::new_server(|client| {
        let (sender, receiver) = mpsc::channel::<Job>();
        let cancel = CancelHandle::default();

        let seed = WorkerSeed {
            outbox: Outbox::Client {
                client: client.clone(),
                runtime: runtime.clone(),
            },
            debug,
            consoles: true,
            cancel: cancel.clone(),
            executable: env::current_exe().unwrap_or_default(),
            installed_packages: true,
        };
        thread::Builder::new()
            .name("ry-analysis".to_owned())
            .stack_size(crate::ANALYSIS_STACK_SIZE)
            .spawn(move || run_worker(seed, receiver))
            .expect("analysis worker thread should spawn");

        // No ConcurrencyLayer: its backpressure deadlocks pending request futures against
        // the mainloop's dispatch, and the serial worker is the concurrency bound anyway.
        ServiceBuilder::new()
            .layer(TracingLayer::default())
            .layer(LifecycleLayer::default())
            .layer(CatchUnwindLayer::default())
            .layer(ClientProcessMonitorLayer::new(client.clone()))
            .service(Router::from_language_server(ServerState { sender, cancel }))
    });

    #[cfg(unix)]
    let (stdin, stdout) = (
        async_lsp::stdio::PipeStdin::lock_tokio().expect("stdin"),
        async_lsp::stdio::PipeStdout::lock_tokio().expect("stdout"),
    );
    #[cfg(not(unix))]
    let (stdin, stdout) = (
        tokio_util::compat::TokioAsyncReadCompatExt::compat(tokio::io::stdin()),
        tokio_util::compat::TokioAsyncWriteCompatExt::compat_write(tokio::io::stdout()),
    );

    server
        .run_buffered(stdin, stdout)
        .await
        .expect("language server main loop failed");
}

/// Files primed per idle unit. Small enough that pending publishes and lowering interleave
/// with the cold check; large enough to keep every core busy.
const PRIME_BATCH: usize = 64;

/// The token exists only once the worker builds the database, so it arrives late
/// through the shared slot.
#[derive(Clone, Default)]
struct CancelHandle {
    state: Arc<Mutex<CancelState>>,
    /// Jobs sent to the worker that it has not received yet. A parallel background unit polls
    /// this between files, because salsa clears a handle's cancellation flag whenever a
    /// top-level query returns, so a flip that lands at the end of one query is lost.
    queued: Arc<AtomicUsize>,
}

#[derive(Default)]
struct CancelState {
    token: Option<salsa::CancellationToken>,
    /// How many [`Worker::armed`] scopes the worker is inside. The token flips only while this
    /// is positive, because a query fetch on a flipped token unwinds, and outside a scope
    /// nothing catches the unwind: it would stop the worker. A read outside every scope runs
    /// to completion instead.
    armed: u32,
    /// A cancellation that arrived while the worker was outside every scope. The next scope of
    /// the same job flips the token as it opens, so the job still yields at its next read.
    pending: bool,
    /// Whether the worker is running background work (the semantic wave, priming), which a
    /// request preempts. One lock covers both fields so a request can never cancel another
    /// request that started after the background unit ended.
    idle: bool,
    /// Tokens of the database clones a parallel background unit runs on. Salsa's tokens are
    /// per handle, so cancelling the worker's own token would not stop them. A helper's reads
    /// all run inside a catch of their own, so its token flips at any time.
    helpers: Vec<salsa::CancellationToken>,
}

impl CancelState {
    fn cancel(&mut self) {
        match self.token.as_ref() {
            Some(token) if self.armed > 0 => token.cancel(),
            _ => self.pending = true,
        }
        for helper in &self.helpers {
            helper.cancel();
        }
    }
}

impl CancelHandle {
    fn cancel(&self) {
        self.state.lock().expect("cancel state lock").cancel();
    }

    /// A background unit is cancelled and requeued, so the request runs next instead of
    /// waiting for a whole file's settled diagnostics.
    fn preempt_idle(&self) {
        let mut state = self.state.lock().expect("cancel state lock");
        if state.idle && state.token.is_some() {
            state.cancel();
        }
    }

    fn arm(&self) {
        let mut state = self.state.lock().expect("cancel state lock");
        state.armed += 1;
        if state.pending
            && let Some(token) = state.token.as_ref()
        {
            token.cancel();
            state.pending = false;
        }
    }

    /// Whether the token is left flipped as the outermost scope closes: the flip landed after
    /// the scope's last query returned, so no read consumed it, and the worker must replace
    /// its handle before reading outside a scope.
    fn disarm(&self) -> bool {
        let mut state = self.state.lock().expect("cancel state lock");
        state.armed -= 1;
        let left_flipped = state.armed == 0
            && state
                .token
                .as_ref()
                .is_some_and(salsa::CancellationToken::is_cancelled);
        if left_flipped {
            state.pending = true;
        }
        left_flipped
    }

    /// A job starts on the newest state, so what an earlier job was asked to abandon no
    /// longer applies.
    fn begin_job(&self) {
        self.state.lock().expect("cancel state lock").pending = false;
    }

    /// Counted before the send, so a background unit never misses a job already on its way.
    fn job_sent(&self) {
        self.queued.fetch_add(1, Ordering::SeqCst);
    }

    fn job_received(&self) {
        self.queued.fetch_sub(1, Ordering::SeqCst);
    }

    fn has_queued_jobs(&self) -> bool {
        self.queued.load(Ordering::SeqCst) > 0
    }

    /// A job queued before the helpers were registered still stops them.
    fn set_helpers(&self, helpers: Vec<salsa::CancellationToken>) {
        let mut state = self.state.lock().expect("cancel state lock");
        if self.has_queued_jobs() {
            for helper in &helpers {
                helper.cancel();
            }
        }
        state.helpers = helpers;
    }

    fn set_idle(&self, idle: bool) {
        self.state.lock().expect("cancel state lock").idle = idle;
    }

    fn install(&self, token: salsa::CancellationToken) {
        self.state.lock().expect("cancel state lock").token = Some(token);
    }
}

fn install_panic_hook() {
    let default_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        // Cancellation is not a fault; process death is the worker loop's decision, not the hook's.
        if info.payload().is::<salsa::Cancelled>() {
            return;
        }
        default_hook(info);
    }));
}

enum Job {
    Initialize(
        Box<lsp_types::InitializeParams>,
        oneshot::Sender<Result<lsp_types::InitializeResult, ResponseError>>,
    ),
    Run(Box<dyn FnOnce(&mut Worker) + Send>),
}

struct WorkerSeed {
    outbox: Outbox,
    /// Surfaces internal analysis facts (hover debug sections). Deliberately not a
    /// `ry.toml` key: the config file is a user-facing contract.
    debug: bool,
    cancel: CancelHandle,
    /// Whether hover and completion may ask a running console in the workspace. Off in the
    /// simulator, which must not depend on processes outside it.
    consoles: bool,
    /// The ry binary whose `ry check` records the server may trust: a record is keyed by the
    /// binary that wrote it.
    executable: PathBuf,
    /// Whether navigation may read installed R packages. Off in the simulator, which must not
    /// depend on the machine's R library.
    installed_packages: bool,
}

/// Where the worker's server-to-client traffic goes. Every message the worker originates
/// passes through here, which is what lets a simulation record the exact transcript.
enum Outbox {
    Client {
        client: ClientSocket,
        runtime: Handle,
    },
    Recorder(Arc<Mutex<Vec<simulation::Outgoing>>>),
}

fn run_worker(seed: WorkerSeed, receiver: mpsc::Receiver<Job>) {
    let mut seed = Some(seed);
    let mut worker: Option<Worker> = None;
    loop {
        let job = if worker.as_ref().is_some_and(Worker::has_idle_work) {
            match receiver.try_recv() {
                Ok(job) => Some(job),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        } else {
            match receiver.recv() {
                Ok(job) => Some(job),
                Err(_) => return,
            }
        };
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
            run_job(&mut seed, &mut worker, job);
        }));
        if let Err(payload) = outcome {
            // The token flips only inside an armed scope, which catches the unwind, so this is a
            // coherence panic; serving a corrupted analysis state is worse than dying. A
            // cancellation that escaped never reached the panic hook, so this line names it.
            let reason = match payload.downcast_ref::<salsa::Cancelled>() {
                Some(cancelled) => format!("an uncaught cancellation ({cancelled:?})"),
                None => "a panic".to_owned(),
            };
            tracing::error!("analysis worker stopped by {reason}; exiting");
            process::exit(1);
        }
    }
}

/// One scheduling step of the worker: a queued job, or one unit of idle work when `job` is
/// `None`. The production loop and the simulator both schedule through this function, so the
/// simulator exercises exactly the worker's own transitions.
fn run_job(seed: &mut Option<WorkerSeed>, worker: &mut Option<Worker>, job: Option<Job>) {
    // The seed holds the handle until initialize hands it to the worker.
    let cancel = match (seed.as_ref(), worker.as_ref()) {
        (Some(seed), _) => Some(&seed.cancel),
        (None, Some(worker)) => Some(&worker.cancel),
        (None, None) => None,
    };
    if job.is_some()
        && let Some(cancel) = cancel
    {
        cancel.job_received();
    }
    match job {
        Some(Job::Initialize(params, reply)) => {
            let seed = seed.take().expect("initialize arrives exactly once");
            let (initialized, result) = Worker::initialize(seed, *params);
            *worker = Some(initialized);
            // The receiver is gone only when the client cancelled the request.
            reply.send(Ok(result)).ok();
        }
        job => match worker.as_mut() {
            Some(worker) => {
                match job {
                    Some(Job::Run(work)) => {
                        worker.cancel.begin_job();
                        work(worker)
                    }
                    // A cancellation recorded since the queue was found empty belongs to a job
                    // already on its way, so the idle unit keeps it and yields at its first read.
                    _ => {
                        worker.cancel.set_idle(true);
                        worker.run_idle_unit();
                        worker.cancel.set_idle(false);
                    }
                }
            }
            // LSP allows dropping notifications before initialize.
            None => tracing::warn!("dropping a job that arrived before initialize"),
        },
    }
}

struct ServerState {
    sender: mpsc::Sender<Job>,
    cancel: CancelHandle,
}

impl ServerState {
    fn read<T, F>(&self, build: F) -> BoxFuture<'static, Result<T, ResponseError>>
    where
        T: Send + 'static,
        F: FnOnce(&mut Worker) -> Result<T, ResponseError> + Send + 'static,
    {
        let (reply, receive) = oneshot::channel();
        let job = Job::Run(Box::new(move |worker| {
            // An edit that lands mid-request cancels its queries; the client asks again for the
            // new text, so the answer is `ContentModified` rather than a dead worker.
            let response = worker.armed(build).unwrap_or_else(|_| {
                Err(ResponseError::new(
                    ErrorCode::CONTENT_MODIFIED,
                    "the document changed during the request",
                ))
            });
            // The receiver is gone only when the client cancelled the request.
            reply.send(response).ok();
        }));
        // Queued first: a background unit cancelled before the request is queued would just
        // start the next one.
        let response = self.submit(job, receive);
        self.cancel.preempt_idle();
        response
    }

    fn submit<T: Send + 'static>(
        &self,
        job: Job,
        receive: oneshot::Receiver<Result<T, ResponseError>>,
    ) -> BoxFuture<'static, Result<T, ResponseError>> {
        self.cancel.job_sent();
        if self.sender.send(job).is_err() {
            return Box::pin(async { Err(worker_gone_error()) });
        }
        Box::pin(async move { receive.await.unwrap_or_else(|_| Err(worker_gone_error())) })
    }

    /// Cancels before enqueueing: a read inside an armed scope abandons, and a job outside
    /// every scope records the cancellation for its next scope. A send failure is
    /// unrecoverable.
    fn notify<F>(&self, build: F) -> ControlFlow<async_lsp::Result<()>>
    where
        F: FnOnce(&mut Worker) + Send + 'static,
    {
        // Counted first: a helper whose query returns as the cancel lands loses the flag
        // to salsa's uncancel, and only the counter then stops it before the next file.
        self.cancel.job_sent();
        self.cancel.cancel();
        if self.sender.send(Job::Run(Box::new(build))).is_err() {
            panic!("analysis worker is gone; cannot apply a notification");
        }
        ControlFlow::Continue(())
    }
}

fn record_outgoing(record: &Mutex<Vec<Outgoing>>, message: Outgoing) {
    record.lock().expect("simulation outbox lock").push(message);
}

fn worker_gone_error() -> ResponseError {
    ResponseError::new(ErrorCode::INTERNAL_ERROR, "analysis worker unavailable")
}

fn internal_error(error: impl std::fmt::Display) -> ResponseError {
    ResponseError::new(ErrorCode::INTERNAL_ERROR, error.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PositionEncoding {
    Utf8,
    Utf16,
}

struct Worker {
    outbox: Outbox,
    cancel: CancelHandle,
    current_token: salsa::CancellationToken,
    /// Fault injection for the simulator: the cancellation token flips at the given
    /// cancellable checkpoint of the current job, which is how a simulated edit lands while a
    /// query is in flight. Always `None` outside a simulation.
    cancel_at_checkpoint: Option<usize>,
    debug: bool,
    encoding: PositionEncoding,
    supports_pull_diagnostics: bool,
    supports_diagnostic_refresh: bool,
    supports_label_offsets: bool,
    supports_snippets: bool,
    workspace_root: PathBuf,
    console: ConsoleLink,
    config: Config,
    pending_config_error: Option<String>,
    db: RootDatabase,
    files: HashMap<PathBuf, SourceFile>,
    /// Ordered, because a refresh walks it and the order of the publishes it owes is observable.
    open_documents: BTreeSet<PathBuf>,
    stub_documents: HashMap<PathBuf, String>,
    /// Aligned with the `StubSources` order: shipped sources point at materialized
    /// cache copies, overrides at their real files. `None` when materialization failed.
    stub_source_paths: Vec<Option<PathBuf>>,
    installed: Option<InstalledPackages>,
    namespace_documents: HashMap<PathBuf, String>,
    /// Read when `DESCRIPTION` or `data/` changes on disk, never per `NAMESPACE` keystroke,
    /// because naming a saved image's objects unserializes all of it.
    lazy_datasets: Option<Vec<String>>,
    collate_order: Vec<String>,
    virtual_document_uris: HashMap<PathBuf, lsp_types::Url>,
    /// Most recent last.
    pending_semantic_publishes: Vec<PathBuf>,
    /// Workspace files whose attach facts the startup warm-up has not scanned yet. Until it
    /// has, the attach union stays unapplied: applying it per file would re-run every
    /// diagnostic each time it grows.
    unscanned: Vec<PathBuf>,
    /// Workspace files whose per-item naming the startup warm-up has not derived yet. Every
    /// project-wide name map folds all of them, so while any remain, the first wave skips the
    /// lints (which read those maps) and the semantic wave waits.
    unwarmed: Vec<PathBuf>,
    /// Results are never published.
    prime_queue: Vec<PathBuf>,
    /// Set when [`project_global_names`] must re-run before the next editor request.
    editor_folds_stale: bool,
    /// Open documents whose text is still at MEDIUM durability. Salsa never backdates a memo
    /// whose durability drops, so the first LOW write to a file re-derives everything that
    /// depends on it. Idle time pays that once, so the first keystroke does not.
    pending_lowering: Vec<PathBuf>,
    /// Open documents whose durability just dropped to LOW and whose memos have not yet been
    /// re-derived at LOW. Warming them in idle time keeps the first keystroke fast without
    /// sending a `publishDiagnostics` notification.
    pending_warming: Vec<PathBuf>,
    /// Whether the last walk over the `source()` literals met one that names no file on disk.
    /// Such a literal starts to resolve when the file appears, which no edit announces.
    source_literal_unresolved: bool,
    /// Set when a cancellation interrupted the attach union. The edit that cancelled it may be
    /// to a file whose `library()` calls did not change, so nothing else would recompute the
    /// union: idle time owes it.
    attached_union_stale: bool,
    /// The fix-bearing findings of each open document's last settled publish, with the text they
    /// were computed for. Editors ask for code actions on every cursor move, and the fixes they
    /// offer must be the ones on screen, so a request reuses this instead of re-deriving the file.
    published_fixes: HashMap<SourceFile, PublishedFixes>,
    /// The text the editor holds for each open literate document (`.Rmd`, `.qmd`, `.Rnw`).
    /// Analysis reads the document as one R script with its prose blanked
    /// (`syntax::literate`), which has the same bytes offsets and line breaks, so ranges need
    /// no translation; positions are counted on this text, because a blanked character can
    /// have a different UTF-16 width.
    literate_documents: HashMap<SourceFile, String>,
    /// Findings restored from the last `ry check` record at startup, for files whose text and
    /// dependencies are unchanged since. The first wave shows them until analysis catches up,
    /// so opening a large project shows its findings at once. Any change to the inputs drops
    /// them all: a change to one file can change another's findings.
    recorded_diagnostics: HashMap<SourceFile, Vec<Diagnostic>>,
}

struct PublishedFixes {
    text: String,
    diagnostics: Vec<Diagnostic>,
}

struct WorkspaceMetadata {
    imports: Vec<(String, Option<String>)>,
    dependencies: BTreeSet<String>,
    collate: Vec<String>,
    package: Option<String>,
    native_symbols: NativeSymbols,
    qualified_names: Option<BTreeSet<String>>,
    s3_methods: BTreeMap<String, BTreeSet<String>>,
}

impl Worker {
    fn initialize(
        seed: WorkerSeed,
        params: lsp_types::InitializeParams,
    ) -> (Worker, lsp_types::InitializeResult) {
        let offers_utf8 = params
            .capabilities
            .general
            .as_ref()
            .and_then(|general| general.position_encodings.as_ref())
            .is_some_and(|kinds| kinds.contains(&lsp_types::PositionEncodingKind::UTF8));
        let encoding = if offers_utf8 {
            PositionEncoding::Utf8
        } else {
            PositionEncoding::Utf16
        };
        let supports_pull_diagnostics = params
            .capabilities
            .text_document
            .as_ref()
            .is_some_and(|text| text.diagnostic.is_some());
        let supports_diagnostic_refresh = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.diagnostic.as_ref())
            .and_then(|diagnostic| diagnostic.refresh_support)
            .unwrap_or(false);
        let supports_label_offsets = params
            .capabilities
            .text_document
            .as_ref()
            .and_then(|text| text.signature_help.as_ref())
            .and_then(|help| help.signature_information.as_ref())
            .and_then(|info| info.parameter_information.as_ref())
            .and_then(|parameter| parameter.label_offset_support)
            .unwrap_or(false);
        let supports_snippets = params
            .capabilities
            .text_document
            .as_ref()
            .and_then(|text| text.completion.as_ref())
            .and_then(|completion| completion.completion_item.as_ref())
            .and_then(|item| item.snippet_support)
            .unwrap_or(false);

        // The workspace root comes from the client, never the process cwd.
        let workspace_root = params
            .workspace_folders
            .as_ref()
            .and_then(|folders| folders.first())
            .and_then(|folder| folder.uri.to_file_path().ok())
            .or_else(|| {
                #[allow(deprecated)]
                params
                    .root_uri
                    .as_ref()
                    .and_then(|uri| uri.to_file_path().ok())
            })
            .unwrap_or_else(|| PathBuf::from("."));

        let (config, pending_config_error) = match Config::discover(&workspace_root) {
            Ok(config) => (config, None),
            Err(error) => (Config::default(), Some(error)),
        };

        let db = RootDatabase::default();
        let current_token = salsa::Database::cancellation_token(&db);
        seed.cancel.install(current_token.clone());

        let mut worker = Worker {
            outbox: seed.outbox,
            cancel: seed.cancel,
            current_token,
            cancel_at_checkpoint: None,
            debug: seed.debug,
            encoding,
            supports_pull_diagnostics,
            supports_diagnostic_refresh,
            supports_label_offsets,
            supports_snippets,
            console: ConsoleLink::new(seed.consoles.then_some(workspace_root.as_path())),
            workspace_root,
            config,
            pending_config_error: pending_config_error.as_ref().map(config_message),
            db,
            files: HashMap::new(),
            open_documents: BTreeSet::new(),
            stub_documents: HashMap::new(),
            stub_source_paths: Vec::new(),
            installed: None,
            namespace_documents: HashMap::new(),
            lazy_datasets: None,
            collate_order: Vec::new(),
            virtual_document_uris: HashMap::new(),
            pending_semantic_publishes: Vec::new(),
            unscanned: Vec::new(),
            unwarmed: Vec::new(),
            prime_queue: Vec::new(),
            editor_folds_stale: false,
            pending_lowering: Vec::new(),
            pending_warming: Vec::new(),
            source_literal_unresolved: false,
            attached_union_stale: false,
            published_fixes: HashMap::new(),
            literate_documents: HashMap::new(),
            recorded_diagnostics: HashMap::new(),
        };
        // Every input starts at MEDIUM durability, like the workspace files: a memo is only as
        // durable as its least durable input, and nearly every memo reads the stubs or the
        // settings, so one LOW input would make a keystroke deep-verify the whole project.
        worker.install_stubs();
        let _: AnalysisSettings = AnalysisSettings::builder(
            worker.config.check.inline_annotations,
            worker.config.check.strict,
            worker.config.check.prelude,
        )
        .durability(Durability::MEDIUM)
        .new(&worker.db);
        worker.refresh_lazy_datasets();
        let metadata = worker.current_metadata();
        worker.collate_order = metadata.collate;
        // No file has been scanned yet, so nothing is attached.
        let _: PackageMetadata = PackageMetadata::builder(
            metadata.imports,
            metadata.dependencies,
            Default::default(),
            metadata.package,
            metadata.native_symbols,
            metadata.qualified_names,
        )
        .s3_methods(metadata.s3_methods)
        .durability(Durability::MEDIUM)
        .new(&worker.db);
        let _: DataFiles = DataFiles::builder(scan_data_files(&worker.workspace_root))
            .durability(Durability::MEDIUM)
            .new(&worker.db);
        if seed.installed_packages {
            worker.installed = Some(InstalledPackages::new(
                &worker.workspace_root,
                source_cache(),
            ));
        }
        worker.load_workspace_sources();
        worker.recorded_diagnostics = worker.restore_recorded_diagnostics(&seed.executable);

        let result = initialize_result(encoding);
        (worker, result)
    }

    fn install_stubs(&mut self) {
        let mut sources = shipped_stub_sources();
        self.stub_source_paths = materialize_shipped_stubs(&sources);
        for (path, stem) in project_stub_paths(&self.workspace_root) {
            match fs::read_to_string(&path) {
                Ok(text) => {
                    sources.push((stem, text));
                    self.stub_source_paths.push(Some(path));
                }
                Err(error) => {
                    tracing::warn!(
                        "skipping unreadable override stub {}: {error}",
                        path.display()
                    )
                }
            }
        }
        let _: StubSources = StubSources::builder(sources, shipped_export_manifests())
            .durability(Durability::MEDIUM)
            .new(&self.db);
    }

    /// The open NAMESPACE buffer wins over disk; DESCRIPTION is not a tracked
    /// document, so it is read from disk.
    fn current_metadata(&self) -> WorkspaceMetadata {
        let namespace_path = self.workspace_root.join("NAMESPACE");
        let namespace_text = self
            .namespace_documents
            .get(&namespace_path)
            .cloned()
            .or_else(|| fs::read_to_string(&namespace_path).ok());
        let namespace_file = namespace_text
            .as_deref()
            .map(parse_namespace)
            .unwrap_or_default();
        let qualified_names = qualified_names(
            namespace_text.is_some().then_some(&namespace_file),
            self.lazy_datasets.clone(),
        );
        let imports = normalized_imports(&namespace_file.imports);
        let s3_methods = registered_s3_methods(&namespace_file);
        let native_symbols = namespace_file.native_symbols;
        let description_text = fs::read_to_string(self.workspace_root.join("DESCRIPTION"));
        let dependencies = description_text
            .as_deref()
            .map(parse_description_dependencies)
            .unwrap_or_default();
        let collate = description_text
            .as_deref()
            .map(parse_description_collate)
            .unwrap_or_default();
        let package = description_text
            .as_deref()
            .ok()
            .and_then(parse_description_package);
        WorkspaceMetadata {
            imports,
            dependencies,
            collate,
            package,
            native_symbols,
            qualified_names,
            s3_methods,
        }
    }

    /// When the project-wide attach union moves, every file's resolution universe changes, so
    /// all diagnostics refresh. The union reads each file's memoized scan, so recomputing it
    /// rescans only the files whose text changed, but it still visits every file: a keystroke
    /// calls it only when the edited file's own scan moved. A cancelled union is queued as
    /// idle work.
    fn refresh_attached(&mut self) {
        self.attached_union_stale = false;
        if !self.unscanned.is_empty() {
            return;
        }
        let union =
            self.cancellable(|worker| attached_union(&worker.db, worker.files.values().copied()));
        match union {
            Ok(union) => self.apply_attached_union(union),
            Err(_) => self.attached_union_stale = true,
        }
    }

    fn apply_attached_union(&mut self, union: BTreeSet<String>) {
        let metadata = PackageMetadata::get(&self.db);
        if metadata.attached(&self.db) == &union {
            return;
        }
        metadata.set_attached(&mut self.db).to(union);
        self.refresh_all_diagnostics();
    }

    fn refresh_lazy_datasets(&mut self) {
        let description = fs::read_to_string(self.workspace_root.join("DESCRIPTION")).ok();
        self.lazy_datasets = lazy_datasets(&self.workspace_root, description.as_deref());
    }

    /// A real change refreshes all diagnostics; a `Collate` change reorders the project.
    fn refresh_metadata(&mut self) {
        let current = self.current_metadata();
        let collate_changed = current.collate != self.collate_order;
        if collate_changed {
            self.collate_order = current.collate;
            self.rebuild_project_files();
        }
        let metadata = PackageMetadata::get(&self.db);
        let facts_changed = metadata.imports(&self.db) != &current.imports
            || metadata.dependencies(&self.db) != &current.dependencies
            || metadata.package(&self.db) != &current.package
            || metadata.native_symbols(&self.db) != &current.native_symbols
            || metadata.qualified_names(&self.db) != &current.qualified_names
            || metadata.s3_methods(&self.db) != &current.s3_methods;
        if facts_changed {
            metadata.set_imports(&mut self.db).to(current.imports);
            metadata
                .set_dependencies(&mut self.db)
                .to(current.dependencies);
            metadata.set_package(&mut self.db).to(current.package);
            metadata
                .set_native_symbols(&mut self.db)
                .to(current.native_symbols);
            metadata
                .set_qualified_names(&mut self.db)
                .to(current.qualified_names);
            metadata.set_s3_methods(&mut self.db).to(current.s3_methods);
        }
        if facts_changed || collate_changed {
            self.refresh_all_diagnostics();
        }
    }

    fn load_workspace_sources(&mut self) {
        let r_path = self.workspace_root.join("R");
        if r_path.is_dir() {
            let entries =
                fs::read_dir(&r_path).expect("listing the workspace R directory must succeed");
            let mut paths: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_file() && is_package_source(path))
                .collect();
            paths.sort();
            for path in paths {
                let text = fs::read_to_string(&path)
                    .expect("reading a workspace source file must succeed");
                // Files change at MEDIUM durability until the user edits them, so an edit to
                // one open file revalidates every memo that reads only the others in O(1)
                // instead of walking its dependencies.
                let file = SourceFile::builder(text, DocumentKind::Package)
                    .durability(Durability::MEDIUM)
                    .new(&self.db);
                self.files.insert(path, file);
            }
            // Largest first, so the last file a warm-up thread picks up is a small one.
            let mut cold: Vec<(PathBuf, usize)> = self
                .files
                .iter()
                .map(|(path, &file)| (path.clone(), file.text(&self.db).len()))
                .collect();
            cold.sort_by_key(|(path, size)| (Reverse(*size), path.clone()));
            let cold: Vec<PathBuf> = cold.into_iter().map(|(path, _)| path).collect();
            self.unscanned = cold.clone();
            self.unwarmed = cold.clone();
            self.prime_queue = cold;
        }
        self.rebuild_project_files();
    }

    /// The findings of the last `ry check` that still hold, by file. `ry check` and the server
    /// key the record the same way ([`check_cache::key`]), and [`check_cache::plan`] decides
    /// which files kept their findings. A changed file's surface is computed over the server's
    /// own files, so the plan can be stricter than a fresh `ry check` but never reuses findings
    /// whose file changed. Only files the server loaded are restored.
    fn restore_recorded_diagnostics(
        &self,
        executable: &Path,
    ) -> HashMap<SourceFile, Vec<Diagnostic>> {
        let root =
            fs::canonicalize(&self.workspace_root).unwrap_or_else(|_| self.workspace_root.clone());
        if !check_cache::is_project(&root) {
            return HashMap::new();
        }
        let Some(record) = check_cache::load(&root) else {
            return HashMap::new();
        };
        let Ok(exclude) = exclude_matcher(&self.config, &root) else {
            return HashMap::new();
        };
        let Ok(paths) = collect_r_files(&root, exclude.as_ref()) else {
            return HashMap::new();
        };
        let Ok(stubs) = read_project_stubs(&root) else {
            return HashMap::new();
        };
        let namespace = fs::read_to_string(root.join("NAMESPACE")).ok();
        let description = fs::read_to_string(root.join("DESCRIPTION")).ok();
        let key = check_cache::key(
            &check_cache::build_identity(executable),
            &self.config,
            &root,
            &scan_data_files(&root),
            namespace.as_deref(),
            description.as_deref(),
            stubs
                .iter()
                .map(|stub| (stub.stem.as_str(), stub.text.as_str())),
        );
        // The server keys its files by the root as the client spelled it, which differs from
        // the canonical root when the project is opened through a symbolic link.
        let loaded: Vec<Option<SourceFile>> = paths
            .iter()
            .map(|path| {
                let relative = path.strip_prefix(&root).unwrap_or(path);
                self.files.get(&self.workspace_root.join(relative)).copied()
            })
            .collect();
        let mut contents = Vec::with_capacity(paths.len());
        for (path, file) in paths.iter().zip(&loaded) {
            let content = match file {
                Some(file) => check_cache::fingerprint(file.text(&self.db)),
                None => match fs::read_to_string(path) {
                    Ok(text) => check_cache::fingerprint(&analysable_source(path, text)),
                    Err(_) => return HashMap::new(),
                },
            };
            contents.push(content);
        }
        // A changed file the server did not load has no surface here, which plans a fresh run.
        let surface_of = |index: usize| match loaded.get(index).copied().flatten() {
            Some(file) => check_cache::surface(
                file.text(&self.db),
                &semantics::parse(&self.db, file).syntax_node(),
                &project_fold_shares(&self.db, file),
            ),
            None => check_cache::Fingerprint::default(),
        };
        let attaches_of = |index: usize| {
            let file = loaded.get(index).copied().flatten()?;
            Some(file_attached_namespaces(&self.db, file))
        };
        let changes_findings = |namespace: &str| attaching_changes_findings(&self.db, namespace);
        let plan = check_cache::plan(
            Some(record),
            key,
            &paths,
            &contents,
            |_| true,
            surface_of,
            check_cache::Attaching {
                files: |index| loaded.get(index).is_some_and(Option::is_some),
                attaches_of,
                changes_findings,
            },
        );
        let (record, stale) = match plan {
            check_cache::Plan::Fresh => return HashMap::new(),
            check_cache::Plan::Replay(record) => (record, vec![false; paths.len()]),
            check_cache::Plan::Partial { previous, stale } => (previous, stale),
        };
        let file_at = |index: usize| loaded.get(index).copied().flatten();
        loaded
            .iter()
            .enumerate()
            .filter(|&(index, _)| !stale.get(index).copied().unwrap_or(true))
            .filter_map(|(index, file)| Some((((*file)?), record.diagnostics(index, file_at)?)))
            .collect()
    }

    /// In the order the last-writer-wins symbol index and the CLI agree on.
    ///
    /// The file list is LOW although the files start at MEDIUM. Every project-wide map reads
    /// it, so those maps are LOW from the start, and a file's first edit (its drop from MEDIUM
    /// to LOW) lets them backdate. Salsa never backdates a memo whose durability drops, so a
    /// MEDIUM list would make that first edit re-execute every name lookup and item check in
    /// the project.
    fn rebuild_project_files(&mut self) {
        self.sync_sourced_files();
        let order = project_order(&self.workspace_root, &self.collate_order);
        let mut ordered: Vec<(&PathBuf, &SourceFile)> = self.files.iter().collect();
        ordered.sort_by_cached_key(|(path, _)| order(path));
        let source_paths: BTreeMap<String, SourceFile> = ordered
            .iter()
            .filter_map(|(path, file)| {
                Some((
                    crate::cli::relative_source_path(path, &self.workspace_root)?,
                    **file,
                ))
            })
            .collect();
        let files: Vec<SourceFile> = ordered.into_iter().map(|(_, file)| *file).collect();
        match SourcePaths::try_get(&self.db) {
            Some(paths) => {
                if paths.paths(&self.db) != &source_paths {
                    paths
                        .set_paths(&mut self.db)
                        .with_durability(Durability::LOW)
                        .to(source_paths);
                }
            }
            None => {
                let _paths = SourcePaths::builder(source_paths)
                    .durability(Durability::LOW)
                    .new(&self.db);
            }
        }
        match ProjectFiles::try_get(&self.db) {
            Some(project) => {
                project
                    .set_files(&mut self.db)
                    .with_durability(Durability::LOW)
                    .to(files);
            }
            None => {
                // A singleton: queries reach it through `ProjectFiles::get`.
                let _project = ProjectFiles::builder(files)
                    .durability(Durability::LOW)
                    .new(&self.db);
            }
        }
    }

    /// A token left flipped outside every scope would unwind the next read there, which nothing
    /// catches, so a handle whose flip no read consumed is replaced by a fresh one on the same
    /// storage.
    fn replace_handle(&mut self) {
        self.db = self.db.clone();
        self.current_token = salsa::Database::cancellation_token(&self.db);
        self.cancel.install(self.current_token.clone());
    }

    fn has_idle_work(&self) -> bool {
        !self.unwarmed.is_empty()
            || self.attached_union_stale
            || !self.pending_semantic_publishes.is_empty()
            || !self.pending_lowering.is_empty()
            || !self.pending_warming.is_empty()
            || !self.prime_queue.is_empty()
            || self.editor_folds_stale
    }

    fn run_idle_unit(&mut self) {
        // The semantic wave reads the project-wide maps, so it waits for the warm-up: on one
        // thread it would derive the same maps several times slower.
        if !self.unwarmed.is_empty() {
            self.warm_up();
            return;
        }
        // Next, because a changed attach set refreshes every document's diagnostics.
        if self.attached_union_stale {
            self.refresh_attached();
            return;
        }
        if let Some(path) = self.pending_semantic_publishes.pop() {
            if !self.open_documents.contains(&path) {
                return;
            }
            match self.cancellable(|worker| worker.settled_diagnostics(&path)) {
                Ok(Some(diagnostics)) => {
                    let uri = self.document_uri(&path);
                    self.publish(uri, diagnostics, None);
                }
                Ok(None) => {}
                Err(_) => self.pending_semantic_publishes.push(path),
            }
            return;
        }
        if self.editor_folds_stale {
            // Goto and references consult this fold for every library call. Lowering an open
            // file drops its durability, and salsa never backdates across that drop, so the
            // fold re-runs once (about 20 ms at 300,000 lines) and the first request would
            // otherwise pay for it.
            self.editor_folds_stale = false;
            if let Some(files) = ProjectFiles::try_get(&self.db)
                && self
                    .cancellable(|worker| project_global_names(&worker.db, files).len())
                    .is_err()
            {
                self.editor_folds_stale = true;
            }
            return;
        }
        if let Some(path) = self.pending_warming.pop() {
            if self.open_documents.contains(&path)
                && let Some(&file) = self.files.get(&path)
            {
                let config = self.config.clone();
                if self
                    .cancellable(|worker| {
                        drop(document_diagnostics(&worker.db, file, &config));
                        ide::warm_completion_indexes(&worker.db, file);
                    })
                    .is_err()
                {
                    self.pending_warming.push(path);
                }
            }
            return;
        }
        if let Some(path) = self.pending_lowering.pop() {
            if self.open_documents.contains(&path)
                && let Some(&file) = self.files.get(&path)
            {
                let text = file.text(&self.db).to_owned();
                file.set_text(&mut self.db)
                    .with_durability(Durability::LOW)
                    .to(text);
                self.pending_warming.retain(|owed| owed != &path);
                self.pending_warming.push(path);
                self.editor_folds_stale = true;
            }
            return;
        }
        if !self.prime_queue.is_empty() {
            let batch_start = self.prime_queue.len().saturating_sub(PRIME_BATCH);
            let batch = self.prime_queue.split_off(batch_start);
            let config = self.config.clone();
            let (_, rest) = self.in_parallel(batch, |db, file| {
                drop(document_diagnostics(db, file, &config));
                ide::warm_completion_indexes(db, file);
            });
            self.prime_queue.extend(rest);
        }
    }

    /// Scans every file's attach facts and applies their union once, then derives the per-file
    /// folds the project-wide maps read, across all cores. Naming every item is left to the
    /// prime queue: a file's check names only the items its interface reaches.
    fn warm_up(&mut self) {
        if !self.unscanned.is_empty() {
            let paths = mem::take(&mut self.unscanned);
            let (_, rest) = self.in_parallel(paths, |db, file| {
                drop(file_attached_namespaces(db, file));
            });
            self.unscanned = rest;
            if !self.unscanned.is_empty() {
                return;
            }
            self.attached_union_stale = true;
        }
        // Before the folds: every memo that reads the attach set would re-run after it.
        if self.attached_union_stale {
            self.refresh_attached();
            if self.attached_union_stale {
                return;
            }
        }
        let paths = mem::take(&mut self.unwarmed);
        let cancel = self.cancel.clone();
        // A cancel can be lost to salsa's uncancel between two files, so each file checks the
        // queue and is requeued when it stopped early.
        let (done, mut rest) = self.in_parallel(paths, |db, file| {
            if cancel.has_queued_jobs() {
                return false;
            }
            warm_project_folds(db, file);
            true
        });
        rest.extend(
            done.into_iter()
                .filter(|(_, complete)| !complete)
                .map(|(path, _)| path),
        );
        self.unwarmed = rest;
        if self.unwarmed.is_empty() {
            self.editor_folds_stale = true;
            // Open files so far published only their parse diagnostics.
            self.refresh_all_diagnostics();
        }
    }

    /// Runs `work` on one database clone per core. Returns each finished path's result and
    /// the paths a cancellation left undone, for the caller to requeue.
    fn in_parallel<T: Send>(
        &mut self,
        paths: Vec<PathBuf>,
        work: impl Fn(&RootDatabase, SourceFile) -> T + Sync,
    ) -> (Vec<(PathBuf, T)>, Vec<PathBuf>) {
        let jobs: Vec<(PathBuf, SourceFile)> = paths
            .into_iter()
            .filter_map(|path| Some((path.clone(), *self.files.get(&path)?)))
            .collect();
        let workers = thread::available_parallelism()
            .map(NonZero::get)
            .unwrap_or(1)
            .min(jobs.len());
        let clones: Vec<RootDatabase> = (0..workers).map(|_| self.db.clone()).collect();
        self.cancel.set_helpers(
            clones
                .iter()
                .map(salsa::Database::cancellation_token)
                .collect(),
        );
        // Shared rather than dealt out: per-file cost varies by orders of magnitude.
        let next = AtomicUsize::new(0);
        let finished: Vec<(usize, T)> = thread::scope(|scope| {
            let handles: Vec<_> = clones
                .into_iter()
                .map(|db| {
                    let (next, work, jobs, cancel) = (&next, &work, &jobs, &self.cancel);
                    thread::Builder::new()
                        .stack_size(crate::ANALYSIS_STACK_SIZE)
                        .spawn_scoped(scope, move || {
                            let mut done = Vec::new();
                            while !cancel.has_queued_jobs() {
                                let index = next.fetch_add(1, Ordering::Relaxed);
                                let Some((_, file)) = jobs.get(index) else {
                                    break;
                                };
                                match salsa::Cancelled::catch(AssertUnwindSafe(|| work(&db, *file)))
                                {
                                    Ok(result) => done.push((index, result)),
                                    Err(_) => break,
                                }
                            }
                            done
                        })
                        .expect("an analysis thread must spawn")
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|payload| panic::resume_unwind(payload))
                })
                .collect()
        });
        self.cancel.set_helpers(Vec::new());
        let mut slots: Vec<Option<T>> = jobs.iter().map(|_| None).collect();
        for (index, result) in finished {
            if let Some(slot) = slots.get_mut(index) {
                *slot = Some(result);
            }
        }
        let mut done = Vec::new();
        let mut rest = Vec::new();
        for ((path, _), slot) in jobs.into_iter().zip(slots) {
            match slot {
                Some(result) => done.push((path, result)),
                None => rest.push(path),
            }
        }
        (done, rest)
    }

    /// A unit of work an edit may interrupt. It is a checkpoint where the simulator lands an
    /// edit, and its reads run [`armed`](Worker::armed).
    fn cancellable<T>(
        &mut self,
        body: impl FnOnce(&mut Worker) -> T,
    ) -> Result<T, salsa::Cancelled> {
        self.armed(|worker| {
            if let Some(remaining) = worker.cancel_at_checkpoint.as_mut() {
                if *remaining == 0 {
                    worker.cancel_at_checkpoint = None;
                    worker.cancel.cancel();
                } else {
                    *remaining -= 1;
                }
            }
            body(worker)
        })
    }

    /// Runs `body` with the cancellation token armed, so a queued job interrupts its reads, and
    /// catches the unwind. Outside every such scope the token never flips, so a tracked read
    /// there cannot stop the worker: it runs to completion.
    fn armed<T>(&mut self, body: impl FnOnce(&mut Worker) -> T) -> Result<T, salsa::Cancelled> {
        self.cancel.arm();
        let result = salsa::Cancelled::catch(AssertUnwindSafe(|| body(self)));
        if self.cancel.disarm() {
            self.replace_handle();
        }
        result
    }

    fn document_path(&mut self, uri: &lsp_types::Url) -> Option<PathBuf> {
        if uri.scheme() == "file" {
            return uri.to_file_path().ok();
        }
        let path = self.virtual_document_path(uri);
        self.virtual_document_uris.insert(path.clone(), uri.clone());
        Some(path)
    }

    /// Deterministic and injective; a pure table key, never read from disk.
    fn virtual_document_path(&self, uri: &lsp_types::Url) -> PathBuf {
        let encoded = uri
            .as_str()
            .replace('%', "%25")
            .replace('/', "%2F")
            .replace('\\', "%5C");
        self.workspace_root.join(".ry-virtual").join(encoded)
    }

    fn document_uri(&self, path: &Path) -> lsp_types::Url {
        if let Some(uri) = self.virtual_document_uris.get(path) {
            return uri.clone();
        }
        lsp_types::Url::from_file_path(path).expect("tracked paths convert to URIs")
    }

    /// The analyzed file a request names, with its current text.
    fn document(&mut self, uri: &lsp_types::Url) -> Option<(SourceFile, String)> {
        let path = self.document_path(uri)?;
        let &file = self.files.get(&path)?;
        Some((file, self.text(file)))
    }

    /// Also resolves the request's cursor to an offset in that text.
    fn document_at(
        &mut self,
        position: &lsp_types::TextDocumentPositionParams,
    ) -> Option<(SourceFile, String, TextSize)> {
        let (file, text) = self.document(&position.text_document.uri)?;
        let offset = self.to_offset(&text, position.position);
        Some((file, text, offset))
    }

    /// Package and test files are read from disk, so a closed or changed one reloads.
    /// Whether a file belongs to the package namespace, the set the server loads from disk at
    /// startup and keeps loaded while it is closed. Test and helper files are analyzed only
    /// while open, so closing one or seeing it change on disk must not pull it into the
    /// project, or the session would diverge from a server started fresh on the same disk.
    fn is_package_path(&self, path: &Path) -> bool {
        document_kind(path, &self.workspace_root) == DocumentKind::Package
    }

    fn text(&self, file: SourceFile) -> String {
        match self.literate_documents.get(&file) {
            Some(document) => document.clone(),
            None => file.text(&self.db).to_owned(),
        }
    }

    fn to_offset(&self, text: &str, position: lsp_types::Position) -> TextSize {
        let index = LineIndex::new(text);
        let column = LineColumn {
            line: position.line,
            column: position.character,
        };
        match self.encoding {
            PositionEncoding::Utf8 => index.offset(column, text),
            PositionEncoding::Utf16 => index.offset_utf16(column, text),
        }
    }

    fn to_position(&self, text: &str, offset: TextSize) -> lsp_types::Position {
        let index = LineIndex::new(text);
        let column = match self.encoding {
            PositionEncoding::Utf8 => index.line_column(offset),
            PositionEncoding::Utf16 => index.line_column_utf16(offset, text),
        };
        lsp_types::Position::new(column.line, column.column)
    }

    fn to_text_range(&self, text: &str, range: lsp_types::Range) -> TextRange {
        // A client may send a reversed range; it still names the same span.
        let start = self.to_offset(text, range.start);
        let end = self.to_offset(text, range.end);
        TextRange::new(start.min(end), start.max(end))
    }

    fn to_range(&self, text: &str, range: TextRange) -> lsp_types::Range {
        lsp_types::Range {
            start: self.to_position(text, range.start()),
            end: self.to_position(text, range.end()),
        }
    }

    /// A refusal (the file does not parse) is "no edits": the editor keeps
    /// the text as typed. One line table serves every edit.
    fn format_edits(
        &self,
        text: &str,
        edits: Result<Vec<format::TextEdit>, format::FormatError>,
    ) -> Option<Vec<lsp_types::TextEdit>> {
        let edits = match edits {
            Ok(edits) => edits,
            Err(error) => {
                tracing::info!("formatting refused: {error}");
                return None;
            }
        };
        let index = LineIndex::new(text);
        let position = |offset: TextSize| {
            let column = match self.encoding {
                PositionEncoding::Utf8 => index.line_column(offset),
                PositionEncoding::Utf16 => index.line_column_utf16(offset, text),
            };
            lsp_types::Position::new(column.line, column.column)
        };
        Some(
            edits
                .into_iter()
                .map(|edit| lsp_types::TextEdit {
                    range: lsp_types::Range {
                        start: position(edit.range.start()),
                        end: position(edit.range.end()),
                    },
                    new_text: edit.new_text,
                })
                .collect(),
        )
    }

    fn to_range_in(&self, file: SourceFile, range: TextRange) -> lsp_types::Range {
        let text = self.text(file);
        self.to_range(&text, range)
    }

    fn convert_hierarchy_item(
        &self,
        item: ide::CallHierarchyItem,
    ) -> Option<lsp_types::CallHierarchyItem> {
        let path = self.path_of(item.file)?;
        Some(lsp_types::CallHierarchyItem {
            name: item.name,
            kind: if item.is_function {
                lsp_types::SymbolKind::FUNCTION
            } else {
                lsp_types::SymbolKind::VARIABLE
            },
            tags: None,
            detail: item.detail,
            uri: self.document_uri(path),
            range: self.to_range_in(item.file, item.range),
            selection_range: self.to_range_in(item.file, item.selection),
            data: None,
        })
    }

    /// The client hands back an item from an earlier answer, and the function is found again at
    /// its name.
    fn resolve_hierarchy_item(
        &mut self,
        item: &lsp_types::CallHierarchyItem,
    ) -> Option<ide::CallHierarchyItem> {
        // Only a function re-resolves from its name. A caller shown as a top-level statement
        // starts at whatever that statement calls first, which would name a different function.
        if item.kind != lsp_types::SymbolKind::FUNCTION {
            return None;
        }
        let (file, text) = self.document(&item.uri)?;
        let offset = self.to_offset(&text, item.selection_range.start);
        let files = ProjectFiles::get(&self.db);
        // Every item this server hands out sits at its function's own definition, so its name
        // resolves back into the same file. One that resolves elsewhere is stale (the function
        // moved since the answer), and both directions decline it: outgoing call ranges are
        // relative to the item's document, and incoming calls would describe a different item.
        self.cancellable(|worker| ide::call_hierarchy_item(&worker.db, files, file, offset))
            .ok()
            .flatten()
            .filter(|resolved| resolved.file == file)
    }

    fn path_of(&self, file: SourceFile) -> Option<&PathBuf> {
        self.files
            .iter()
            .find(|(_, candidate)| **candidate == file)
            .map(|(path, _)| path)
    }

    fn render_hover_definition(&mut self, definition: &HoverDefinition) -> Option<String> {
        match definition {
            HoverDefinition::Local {
                target,
                maybe_undefined,
            } => {
                let location = self.render_source_location(target)?;
                let mut summary = format!("Local variable, defined at `{location}`");
                if *maybe_undefined {
                    summary.push_str("\n\n_May be undefined on some paths._");
                }
                Some(summary)
            }
            HoverDefinition::Global { target } => {
                let location = self.render_source_location(target)?;
                Some(format!("Package global, defined at `{location}`"))
            }
            HoverDefinition::Stub {
                namespace,
                overloads,
                declaration,
                documentation,
            } => {
                let mut summary = if *overloads > 1 {
                    format!(
                        "From the `{namespace}` package (+{} overloads).",
                        overloads - 1
                    )
                } else {
                    format!("From the `{namespace}` package.")
                };
                if let Some(location) =
                    declaration.and_then(|target| self.render_stub_source_location(target))
                {
                    summary.push_str(&format!(" Declared at `{location}`."));
                }
                if let Some(documentation) = documentation {
                    summary = format!("{documentation}\n\n{summary}");
                }
                Some(summary)
            }
            HoverDefinition::Package(target) => self.installed.as_mut()?.documentation(target),
        }
    }

    /// Just the file name: goto-definition does the jumping.
    fn render_stub_source_location(&self, target: StubTarget) -> Option<String> {
        let path = self.stub_source_paths.get(target.source_index)?.as_ref()?;
        let sources = StubSources::get(&self.db);
        let (_, text) = sources.sources(&self.db).get(target.source_index)?;
        let index = LineIndex::new(text);
        let position = index.line_column_chars(target.range.start(), text);
        Some(format!(
            "{}:{}:{}",
            path.file_name()?.to_string_lossy(),
            position.line + 1,
            position.column + 1
        ))
    }

    fn definition_location(&mut self, target: DefinitionTarget) -> Option<lsp_types::Location> {
        match target {
            DefinitionTarget::Package(target) => {
                let (source, range) = self.installed.as_mut()?.definition(&target)?;
                let range = TextRange::new(
                    TextSize::from(u32::try_from(range.start).ok()?),
                    TextSize::from(u32::try_from(range.end).ok()?),
                );
                Some(lsp_types::Location {
                    uri: lsp_types::Url::from_file_path(source.path.as_ref()?).ok()?,
                    range: self.to_range(&source.text, range),
                })
            }
            DefinitionTarget::Project(target) => {
                let path = self.path_of(target.file)?;
                Some(lsp_types::Location {
                    uri: self.document_uri(path),
                    range: self.to_range_in(target.file, target.range),
                })
            }
            DefinitionTarget::Stub(target) => self.stub_location(target),
        }
    }

    fn stub_location(&self, target: StubTarget) -> Option<lsp_types::Location> {
        let path = self.stub_source_paths.get(target.source_index)?.as_ref()?;
        let sources = StubSources::get(&self.db);
        let (_, text) = sources.sources(&self.db).get(target.source_index)?;
        Some(lsp_types::Location {
            uri: lsp_types::Url::from_file_path(path).ok()?,
            range: self.to_range(text, target.range),
        })
    }

    fn render_source_location(&self, target: &NavigationTarget) -> Option<String> {
        let path = self.path_of(target.file)?;
        let display = path
            .strip_prefix(&self.workspace_root)
            .unwrap_or(path)
            .display();
        let text = self.text(target.file);
        let index = LineIndex::new(&text);
        let position = index.line_column_chars(target.range.start(), &text);
        Some(format!(
            "{display}:{}:{}",
            position.line + 1,
            position.column + 1
        ))
    }

    fn did_open(&mut self, params: lsp_types::DidOpenTextDocumentParams) {
        let Some(path) = self.document_path(&params.text_document.uri) else {
            tracing::warn!("unusable URI in didOpen: {}", params.text_document.uri);
            return;
        };
        // A generated installed-package source is for reading: analysing it would make every
        // function of the package a project global.
        if self.is_generated_package_source(&path) {
            return;
        }
        let version = params.text_document.version;
        if path
            .extension()
            .is_some_and(|extension| extension == "Rtypes")
        {
            self.sync_stub_document(path, params.text_document.text, version);
            return;
        }
        if path.file_name().is_some_and(|name| name == "NAMESPACE") {
            self.sync_namespace_document(path, params.text_document.text, version);
            return;
        }

        let kind = document_kind(&path, &self.workspace_root);
        let literate = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(is_literate_extension);
        let document = literate.then(|| params.text_document.text.clone());
        self.open_documents.insert(path.clone());
        let mut params = params;
        if literate {
            params.text_document.text = r_source_of_literate(&params.text_document.text);
        }
        match self.files.get(&path) {
            // Opening usually shows the text already on disk, so lowering its durability
            // waits for idle time: the drop defeats backdating, and everything derived from
            // the file re-runs once. Before the warm-up has derived anything from it, the drop
            // is cheap, and lowering at once spares a second check of the file.
            Some(&file) => {
                if *file.text(&self.db) == params.text_document.text && self.unwarmed.is_empty() {
                    if !self.pending_lowering.contains(&path) {
                        self.pending_lowering.push(path.clone());
                    }
                } else {
                    if *file.text(&self.db) != params.text_document.text {
                        self.recorded_diagnostics.clear();
                    }
                    file.set_text(&mut self.db)
                        .with_durability(Durability::LOW)
                        .to(params.text_document.text);
                }
            }
            None => {
                self.recorded_diagnostics.clear();
                let file = SourceFile::new(&self.db, params.text_document.text, kind);
                self.files.insert(path.clone(), file);
                self.rebuild_project_files();
            }
        }
        if let (Some(document), Some(&file)) = (document, self.files.get(&path)) {
            self.literate_documents.insert(file, document);
        }
        self.refresh_attached();
        if !self.supports_pull_diagnostics {
            self.publish_first_wave(&path, version);
        }
    }

    fn did_change(&mut self, params: lsp_types::DidChangeTextDocumentParams) {
        self.recorded_diagnostics.clear();
        let Some(path) = self.document_path(&params.text_document.uri) else {
            tracing::warn!("unusable URI in didChange: {}", params.text_document.uri);
            return;
        };
        if self.is_generated_package_source(&path) {
            return;
        }
        let version = params.text_document.version;

        if let Some(text) = self.stub_documents.remove(&path) {
            let updated = self.apply_content_changes(text, &params.content_changes);
            self.sync_stub_document(path, updated, version);
            return;
        }
        if let Some(text) = self.namespace_documents.remove(&path) {
            let updated = self.apply_content_changes(text, &params.content_changes);
            self.sync_namespace_document(path, updated, version);
            return;
        }

        if !self.open_documents.contains(&path) {
            self.report_error(&format!(
                "didChange for a document that is not open: {}",
                path.display()
            ));
            return;
        }
        let &file = self
            .files
            .get(&path)
            .expect("open documents are always tracked");
        let text = self.text(file);
        let mut updated = self.apply_content_changes(text, &params.content_changes);
        if let std::collections::hash_map::Entry::Occupied(mut e) =
            self.literate_documents.entry(file)
        {
            let analysed = r_source_of_literate(&updated);
            e.insert(updated);
            updated = analysed;
        }
        self.pending_lowering.retain(|owed| owed != &path);
        self.pending_warming.retain(|owed| owed != &path);
        // The loaded scripts are a function of each file's `source()` literals and of which of
        // them name a file on disk. An edit can change only the edited file's literals, so the
        // walk over every file runs when they changed, or while some literal names no file,
        // because that file can appear without the client reporting it.
        let sourced_before = self.source_calls(file);
        // The attach union is a function of each file's `library()` calls, and an edit can
        // change only the edited file's, so the walk over every file runs when they changed.
        // While a union is owed the comparison decides nothing, so the scan is skipped. A
        // notification queued behind this one has already flipped the cancellation token, so
        // the read can be cancelled like any other, and then the union counts as moved.
        let attached_before = if !self.attached_union_stale && self.unscanned.is_empty() {
            self.cancellable(|worker| file_attached_namespaces(&worker.db, file))
                .ok()
        } else {
            None
        };
        file.set_text(&mut self.db)
            .with_durability(Durability::LOW)
            .to(updated);
        if (self.source_literal_unresolved || self.source_calls(file) != sourced_before)
            && self.sync_sourced_files()
        {
            self.rebuild_project_files();
        }
        let attached_moved = match attached_before {
            Some(before) => self
                .cancellable(|worker| file_attached_namespaces(&worker.db, file))
                .map_or(true, |after| after != before),
            None => true,
        };
        if attached_moved {
            self.refresh_attached();
        }
        if !self.supports_pull_diagnostics {
            self.publish_first_wave(&path, version);
        }
    }

    /// Makes the loaded scripts exactly the open documents plus every script a package file or
    /// an open document `source()`s by a literal path, transitively, read from disk. The server
    /// otherwise knows only the package sources and the open documents, and a sourced helper's
    /// definitions resolve names in the script that sources it. Keeping the set a function of
    /// the open documents means a session matches a fresh start: a helper nobody sources any
    /// more is dropped. Returns whether the set changed.
    fn sync_sourced_files(&mut self) -> bool {
        // The server keys files by the root as the client spelled it, which differs from the
        // canonical root when the project is opened through a symbolic link.
        let root =
            fs::canonicalize(&self.workspace_root).unwrap_or_else(|_| self.workspace_root.clone());
        let mut reachable: BTreeSet<PathBuf> = BTreeSet::new();
        let mut pending: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|(path, file)| {
                self.open_documents.contains(*path) || *file.kind(&self.db) == DocumentKind::Package
            })
            .map(|(path, _)| path.clone())
            .collect();
        let mut changed = false;
        self.source_literal_unresolved = false;
        while let Some(path) = pending.pop() {
            let Some(&file) = self.files.get(&path) else {
                continue;
            };
            let literals = self.source_calls(file);
            let directory = path.parent().map(Path::to_path_buf);
            for literal in literals {
                // `sourced_files` follows no absolute path, so loading its file would only hold
                // an unread file.
                if semantics::is_absolute_path(&literal) {
                    continue;
                }
                let candidates = directory
                    .iter()
                    .map(|directory| directory.join(&literal))
                    .chain([self.workspace_root.join(&literal)]);
                let Some(target) = candidates
                    .filter_map(|candidate| fs::canonicalize(candidate).ok())
                    .filter(|canonical| canonical.is_file())
                    .find_map(|canonical| {
                        crate::cli::relative_source_path(&canonical, &root)
                            .map(|relative| self.workspace_root.join(relative))
                    })
                else {
                    self.source_literal_unresolved = true;
                    continue;
                };
                if self.open_documents.contains(&target) || !reachable.insert(target.clone()) {
                    continue;
                }
                if !self.files.contains_key(&target) {
                    let Ok(text) = fs::read_to_string(&target) else {
                        continue;
                    };
                    let kind = document_kind(&target, &self.workspace_root);
                    let source = SourceFile::builder(analysable_source(&target, text), kind)
                        .durability(Durability::MEDIUM)
                        .new(&self.db);
                    self.files.insert(target.clone(), source);
                    changed = true;
                }
                pending.push(target);
            }
        }
        let before = self.files.len();
        let database = &self.db;
        let open_documents = &self.open_documents;
        self.files.retain(|path, file| {
            open_documents.contains(path)
                || *file.kind(database) == DocumentKind::Package
                || reachable.contains(path)
        });
        changed || self.files.len() != before
    }

    /// The literal paths `file` passes to `source()`. The loaded set must be complete, so the
    /// read runs outside every armed scope, where a queued job cannot abandon it.
    fn source_calls(&self, file: SourceFile) -> Vec<String> {
        semantics::file_source_calls(&self.db, file).clone()
    }

    /// Stubs and NAMESPACE are tracked as text, outside the analyzed project.
    fn sync_stub_document(&mut self, path: PathBuf, text: String, version: i32) {
        self.recorded_diagnostics.clear();
        if !self.supports_pull_diagnostics {
            let diagnostics = self.stub_diagnostics(&text);
            let uri = self.document_uri(&path);
            self.publish(uri, diagnostics, Some(version));
        }
        self.stub_documents.insert(path, text);
    }

    fn sync_namespace_document(&mut self, path: PathBuf, text: String, version: i32) {
        self.recorded_diagnostics.clear();
        self.namespace_documents.insert(path.clone(), text.clone());
        self.refresh_metadata();
        if !self.supports_pull_diagnostics {
            let diagnostics = self.namespace_diagnostics(&text);
            let uri = self.document_uri(&path);
            self.publish(uri, diagnostics, Some(version));
        }
    }

    /// Each ranged change refers to the state after the previous ones; a change
    /// without a range replaces the whole document.
    fn apply_content_changes(
        &self,
        mut text: String,
        changes: &[lsp_types::TextDocumentContentChangeEvent],
    ) -> String {
        for change in changes {
            match change.range {
                None => text = change.text.clone(),
                Some(range) => {
                    let range = self.to_text_range(&text, range);
                    text.replace_range(Range::<usize>::from(range), &change.text);
                }
            }
        }
        text
    }

    fn is_generated_package_source(&self, path: &Path) -> bool {
        self.installed
            .as_ref()
            .is_some_and(|installed| installed.is_generated(path))
    }

    /// An edit republishes only the edited document, so a save is when every open document's
    /// settled publish catches up with edits made elsewhere. That holds whatever was saved: a
    /// NAMESPACE or stub buffer is open in the editor but is not an analyzed open document,
    /// and the saved file's own content reaches analysis through the buffer or the watcher.
    fn did_save(&mut self) {
        self.refresh_all_diagnostics();
    }

    fn did_close(&mut self, params: lsp_types::DidCloseTextDocumentParams) {
        let Some(path) = self.document_path(&params.text_document.uri) else {
            return;
        };
        if self.is_generated_package_source(&path) {
            return;
        }
        if self.stub_documents.remove(&path).is_some() {
            return;
        }
        if self.namespace_documents.remove(&path).is_some() {
            // The closed buffer reverts to the on-disk NAMESPACE.
            self.refresh_metadata();
            return;
        }
        self.open_documents.remove(&path);
        if let Some(file) = self.files.get(&path) {
            self.published_fixes.remove(file);
            self.literate_documents.remove(file);
        }
        self.pending_semantic_publishes.retain(|owed| owed != &path);
        self.pending_lowering.retain(|owed| owed != &path);
        self.pending_warming.retain(|owed| owed != &path);

        if self.is_package_path(&path) {
            // A closed package file reverts to its on-disk text, discarding unsaved edits.
            match fs::read_to_string(&path) {
                Ok(text) => {
                    if let Some(&file) = self.files.get(&path) {
                        if *file.text(&self.db) != text {
                            self.recorded_diagnostics.clear();
                        }
                        file.set_text(&mut self.db)
                            .with_durability(Durability::MEDIUM)
                            .to(text);
                    }
                    self.refresh_attached();
                    return;
                }
                Err(error) => {
                    // The close can race a delete/rename; retract below.
                    tracing::warn!("re-reading closed file failed: {error}");
                }
            }
        }
        self.recorded_diagnostics.clear();
        self.files.remove(&path);
        self.virtual_document_uris.remove(&path);
        self.rebuild_project_files();
        self.refresh_attached();
    }

    fn did_change_watched_files(&mut self, params: lsp_types::DidChangeWatchedFilesParams) {
        self.recorded_diagnostics.clear();
        let mut config_changed = false;
        let mut metadata_changed = false;
        let mut reloaded_document = false;
        let mut data_changed = false;
        let mut datasets_changed = false;
        for change in &params.changes {
            let Ok(path) = change.uri.to_file_path() else {
                continue;
            };
            if path.starts_with(self.workspace_root.join("data"))
                || path.file_name().is_some_and(|name| name == "DESCRIPTION")
            {
                datasets_changed = true;
                metadata_changed = true;
            }
            if let Some(key) = data_file_key(&self.workspace_root, &path) {
                let data_files = DataFiles::get(&self.db);
                let mut layouts = data_files.layouts(&self.db).clone();
                let changed = match sniff_data_file(&path) {
                    Some(layout) => layouts.insert(key, layout.clone()) != Some(layout),
                    None => layouts.remove(&key).is_some(),
                };
                if changed {
                    data_files.set_layouts(&mut self.db).to(layouts);
                    data_changed = true;
                }
                continue;
            }
            // Matched by file name, not full path: tolerates symlinked roots
            // and case-normalizing clients.
            if path
                .file_name()
                .is_some_and(|name| name == "NAMESPACE" || name == "DESCRIPTION")
            {
                metadata_changed = true;
            }
            if path
                .file_name()
                .is_some_and(|name| name == CONFIG_FILE_NAME || name == LINTR_FILE_NAME)
            {
                // Re-discover: a deleted workspace config falls back to an ancestor or defaults.
                match Config::discover(&self.workspace_root) {
                    Ok(config) => {
                        config_changed |= config != self.config;
                        let inline_annotations = config.check.inline_annotations;
                        let strict = config.check.strict;
                        let prelude = config.check.prelude;
                        self.config = config;
                        let settings = AnalysisSettings::get(&self.db);
                        if *settings.inline_annotations(&self.db) != inline_annotations {
                            settings
                                .set_inline_annotations(&mut self.db)
                                .to(inline_annotations);
                        }
                        if *settings.strict(&self.db) != strict {
                            settings.set_strict(&mut self.db).to(strict);
                        }
                        if *settings.prelude(&self.db) != prelude {
                            settings.set_prelude(&mut self.db).to(prelude);
                        }
                        self.report_config_warnings();
                        self.publish_config_diagnostics(None);
                    }
                    Err(error) => {
                        let message = config_message(&error);
                        self.report_error(&format!(
                            "{message}; keeping the previous configuration"
                        ));
                        self.publish_config_diagnostics(Some(&error));
                    }
                }
            } else if self.is_package_path(&path)
                && is_package_source(&path)
                && !self.open_documents.contains(&path)
            {
                match fs::read_to_string(&path) {
                    Ok(text) => match self.files.get(&path) {
                        Some(&file) => {
                            file.set_text(&mut self.db)
                                .with_durability(Durability::MEDIUM)
                                .to(text);
                            reloaded_document = true;
                        }
                        None => {
                            let kind = document_kind(&path, &self.workspace_root);
                            let file = SourceFile::builder(text, kind)
                                .durability(Durability::MEDIUM)
                                .new(&self.db);
                            self.files.insert(path.clone(), file);
                            self.rebuild_project_files();
                            reloaded_document = true;
                        }
                    },
                    Err(_) => {
                        if self.files.remove(&path).is_some() {
                            self.rebuild_project_files();
                            reloaded_document = true;
                        }
                    }
                }
            } else if path
                .extension()
                .is_some_and(|extension| extension == "R" || extension == "r")
                && !self.open_documents.contains(&path)
            {
                // A script outside the package is loaded only while something sources it, so a
                // change to one re-reads it, and a created or deleted one can change which
                // `source()` calls resolve.
                match (self.files.get(&path), fs::read_to_string(&path)) {
                    (Some(&file), Ok(text)) => {
                        file.set_text(&mut self.db)
                            .with_durability(Durability::MEDIUM)
                            .to(analysable_source(&path, text));
                    }
                    _ => {
                        self.files.remove(&path);
                        self.rebuild_project_files();
                    }
                }
                reloaded_document = true;
            }
        }
        if reloaded_document {
            self.refresh_attached();
        }
        if datasets_changed {
            self.refresh_lazy_datasets();
        }
        if metadata_changed {
            self.refresh_metadata();
        }
        if config_changed || data_changed {
            self.refresh_all_diagnostics();
        }
    }

    fn initialized(&mut self) {
        if let Some(message) = self.pending_config_error.take() {
            self.report_error(&message);
            let location = Config::discover_path(&self.workspace_root)
                .and_then(|path| Config::from_path(path).err());
            self.publish_config_diagnostics(location.as_ref());
        }
        self.report_config_warnings();
        self.register_file_watchers();
    }

    fn register_file_watchers(&self) {
        let mut watchers = vec![
            lsp_types::FileSystemWatcher {
                glob_pattern: lsp_types::GlobPattern::Relative(lsp_types::RelativePattern {
                    base_uri: lsp_types::OneOf::Right(
                        lsp_types::Url::from_file_path(self.workspace_root.join("R"))
                            .unwrap_or_else(|_| self.document_uri(&self.workspace_root)),
                    ),
                    pattern: "*.[rRsSq]".to_owned(),
                }),
                kind: None,
            },
            lsp_types::FileSystemWatcher {
                glob_pattern: lsp_types::GlobPattern::Relative(lsp_types::RelativePattern {
                    base_uri: lsp_types::OneOf::Right(self.document_uri(&self.workspace_root)),
                    pattern: format!("{{{CONFIG_FILE_NAME},{LINTR_FILE_NAME}}}"),
                }),
                kind: None,
            },
            lsp_types::FileSystemWatcher {
                glob_pattern: lsp_types::GlobPattern::Relative(lsp_types::RelativePattern {
                    base_uri: lsp_types::OneOf::Right(self.document_uri(&self.workspace_root)),
                    pattern: "{NAMESPACE,DESCRIPTION}".to_owned(),
                }),
                kind: None,
            },
            lsp_types::FileSystemWatcher {
                glob_pattern: lsp_types::GlobPattern::Relative(lsp_types::RelativePattern {
                    base_uri: lsp_types::OneOf::Right(self.document_uri(&self.workspace_root)),
                    pattern: "**/*.{csv,tsv,CSV,TSV}".to_owned(),
                }),
                kind: None,
            },
            // A dataset `pkg::name` reaches lives in `data/`.
            lsp_types::FileSystemWatcher {
                glob_pattern: lsp_types::GlobPattern::Relative(lsp_types::RelativePattern {
                    base_uri: lsp_types::OneOf::Right(self.document_uri(&self.workspace_root)),
                    pattern: "data/*".to_owned(),
                }),
                kind: None,
            },
        ];
        // A governing config above the workspace root must reload live too.
        if let Some(config_path) = Config::discover_path(&self.workspace_root)
            && let Some(parent) = config_path.parent()
            && parent != self.workspace_root
        {
            watchers.push(lsp_types::FileSystemWatcher {
                glob_pattern: lsp_types::GlobPattern::Relative(lsp_types::RelativePattern {
                    base_uri: lsp_types::OneOf::Right(self.document_uri(parent)),
                    pattern: CONFIG_FILE_NAME.to_owned(),
                }),
                kind: None,
            });
        }
        let registration = lsp_types::Registration {
            id: "workspace/didChangeWatchedFiles".to_owned(),
            method: "workspace/didChangeWatchedFiles".to_owned(),
            register_options: Some(
                serde_json::to_value(lsp_types::DidChangeWatchedFilesRegistrationOptions {
                    watchers,
                })
                .expect("watcher options serialize"),
            ),
        };
        let params = lsp_types::RegistrationParams {
            registrations: vec![registration],
        };
        match &self.outbox {
            Outbox::Client { client, runtime } => {
                let mut client = client.clone();
                runtime.spawn(async move {
                    if let Err(error) = client.register_capability(params).await {
                        tracing::error!("file watcher registration failed: {error}");
                    }
                });
            }
            Outbox::Recorder(record) => {
                record_outgoing(record, Outgoing::RegisterCapability(params))
            }
        }
    }

    fn publish(
        &self,
        uri: lsp_types::Url,
        diagnostics: Vec<lsp_types::Diagnostic>,
        version: Option<i32>,
    ) {
        let params = lsp_types::PublishDiagnosticsParams::new(uri, diagnostics, version);
        match &self.outbox {
            Outbox::Client { client, .. } => {
                if let Err(error) = client.clone().publish_diagnostics(params) {
                    tracing::error!("publishing diagnostics failed: {error}");
                }
            }
            Outbox::Recorder(record) => {
                record_outgoing(record, Outgoing::PublishDiagnostics(params))
            }
        }
    }

    fn publish_first_wave(&mut self, path: &Path, version: i32) {
        debug_assert!(
            !self.supports_pull_diagnostics,
            "pull-diagnostics clients never receive pushed diagnostics"
        );
        if self.supports_pull_diagnostics {
            return;
        }
        let Some(&file) = self.files.get(path) else {
            return;
        };
        let config = self.config.clone();
        let diagnostics = self
            .cancellable(|worker| {
                let rendered = worker.fast_diagnostics(file, &config);
                worker.finish_diagnostics(file, rendered)
            })
            .unwrap_or_default();
        let uri = self.document_uri(path);
        self.publish(uri, diagnostics, Some(version));
        self.defer_semantic_publish(path);
    }

    /// A file's findings restored from the last `ry check` while they still hold. Otherwise,
    /// before the startup warm-up ends, only the parse diagnostics: the lints read the
    /// project-wide maps, which one thread would take seconds to derive.
    fn fast_diagnostics(&self, file: SourceFile, config: &Config) -> Vec<Diagnostic> {
        if let Some(recorded) = self.recorded_diagnostics.get(&file) {
            recorded.clone()
        } else if self.unwarmed.is_empty() {
            first_wave_diagnostics(&self.db, file, config)
        } else {
            parse_stage_diagnostics(&self.db, file)
        }
    }

    fn defer_semantic_publish(&mut self, path: &Path) {
        debug_assert!(
            !self.supports_pull_diagnostics,
            "pull-diagnostics clients never receive pushed diagnostics"
        );
        if self.supports_pull_diagnostics {
            return;
        }
        self.pending_semantic_publishes.retain(|owed| owed != path);
        self.pending_semantic_publishes.push(path.to_path_buf());
    }

    fn settled_diagnostics(&mut self, path: &Path) -> Option<Vec<lsp_types::Diagnostic>> {
        let &file = self.files.get(path)?;
        let config = self.config.clone();
        let text = self.text(file);
        let published = settle_suppressions(document_diagnostics(&self.db, file, &config), &text);
        let fixable = published
            .iter()
            .filter(|diagnostic| ide::has_quick_fix(diagnostic))
            .cloned()
            .collect();
        let converted = published
            .into_iter()
            .map(|diagnostic| self.convert_diagnostic(&text, diagnostic))
            .collect();
        self.published_fixes.insert(
            file,
            PublishedFixes {
                text,
                diagnostics: fixable,
            },
        );
        Some(converted)
    }

    /// The settled findings that carry a fix, from the last publish while the text still matches
    /// it, and derived afresh otherwise. Suppressions apply first, so a suppressed finding
    /// offers nothing.
    fn fixable_diagnostics(&self, file: SourceFile, text: &str) -> Vec<Diagnostic> {
        if let Some(published) = self.published_fixes.get(&file)
            && published.text == text
        {
            return published.diagnostics.clone();
        }
        apply_suppressions(document_diagnostics(&self.db, file, &self.config), text)
            .into_iter()
            .filter(ide::has_quick_fix)
            .collect()
    }

    fn finish_diagnostics(
        &self,
        file: SourceFile,
        rendered: Vec<Diagnostic>,
    ) -> Vec<lsp_types::Diagnostic> {
        let text = self.text(file);
        let rendered = apply_suppressions(rendered, &text);
        rendered
            .into_iter()
            .map(|diagnostic| self.convert_diagnostic(&text, diagnostic))
            .collect()
    }

    fn convert_diagnostic(&self, text: &str, diagnostic: Diagnostic) -> lsp_types::Diagnostic {
        // The unnecessary tag lets editors fade a value no read uses.
        let tags = matches!(
            diagnostic.code,
            "unused" | "unused-parameter" | "unused-import"
        )
        .then(|| vec![lsp_types::DiagnosticTag::UNNECESSARY]);
        let related_information: Vec<lsp_types::DiagnosticRelatedInformation> = diagnostic
            .related
            .iter()
            .filter_map(|related| {
                let path = self.path_of(related.file)?;
                Some(lsp_types::DiagnosticRelatedInformation {
                    location: lsp_types::Location {
                        uri: self.document_uri(path),
                        range: self.to_range_in(related.file, related.range),
                    },
                    message: related.message.to_string(),
                })
            })
            .collect();
        lsp_types::Diagnostic {
            range: self.to_range(text, diagnostic.range),
            severity: Some(match diagnostic.severity {
                Severity::Error => lsp_types::DiagnosticSeverity::ERROR,
                Severity::Warning => lsp_types::DiagnosticSeverity::WARNING,
            }),
            code: Some(lsp_types::NumberOrString::String(
                diagnostic.code.to_owned(),
            )),
            code_description: None,
            source: Some("ry".into()),
            message: diagnostic.message,
            related_information: (!related_information.is_empty()).then_some(related_information),
            tags,
            data: None,
        }
    }

    fn stub_diagnostics(&self, text: &str) -> Vec<lsp_types::Diagnostic> {
        let index = LineIndex::new(text);
        stub_source_problems(&self.db, text)
            .into_iter()
            .map(|problem| {
                let start = index.line_start(problem.line as u32);
                let end = start + index.line_length(problem.line as u32, text);
                self.convert_diagnostic(
                    text,
                    Diagnostic::new(
                        TextRange::new(start.into(), end.into()),
                        Severity::Error,
                        "stub",
                        problem.message,
                    ),
                )
            })
            .collect()
    }

    fn namespace_diagnostics(&self, text: &str) -> Vec<lsp_types::Diagnostic> {
        let imports = parse_namespace(text).imports;
        let knows = |package: &str| namespace_known(&self.db, package).unwrap_or(false);
        let exports = |package: &str, name: &str| namespace_exports(&self.db, package, name);
        namespace_import_problems(&imports, &knows, &exports)
            .into_iter()
            .map(|diagnostic| self.convert_diagnostic(text, diagnostic))
            .collect()
    }

    /// Published on the config file itself; `None` clears it.
    fn publish_config_diagnostics(&self, error: Option<&ConfigError>) {
        let config_path = self.workspace_root.join(CONFIG_FILE_NAME);
        let Ok(uri) = lsp_types::Url::from_file_path(&config_path) else {
            return;
        };
        let diagnostics = match error {
            Some(error) => {
                let (line, column) = error.parse_location().unwrap_or((1, 1));
                let start = lsp_types::Position::new(
                    line.saturating_sub(1) as u32,
                    column.saturating_sub(1) as u32,
                );
                let end = lsp_types::Position::new(start.line, start.character + 1);
                vec![lsp_types::Diagnostic {
                    range: lsp_types::Range { start, end },
                    severity: Some(lsp_types::DiagnosticSeverity::ERROR),
                    code: Some(lsp_types::NumberOrString::String("config".to_owned())),
                    code_description: None,
                    source: Some("ry".into()),
                    message: error.to_string(),
                    related_information: None,
                    tags: None,
                    data: None,
                }]
            }
            None => Vec::new(),
        };
        self.publish(uri, diagnostics, None);
    }

    /// Pull clients with refresh support re-pull; push clients get every open
    /// document re-published at idle time.
    fn refresh_all_diagnostics(&mut self) {
        if self.supports_pull_diagnostics {
            if self.supports_diagnostic_refresh {
                match &self.outbox {
                    Outbox::Client { client, runtime } => {
                        let mut client = client.clone();
                        runtime.spawn(async move {
                            if let Err(error) = client.workspace_diagnostic_refresh(()).await {
                                tracing::warn!("diagnostic refresh request failed: {error}");
                            }
                        });
                    }
                    Outbox::Recorder(record) => {
                        record_outgoing(record, Outgoing::DiagnosticRefresh)
                    }
                }
            }
            return;
        }
        let open: Vec<PathBuf> = self
            .open_documents
            .iter()
            .filter(|path| self.files.contains_key(*path))
            .cloned()
            .collect();
        for path in open {
            self.defer_semantic_publish(&path);
        }
    }

    fn report_error(&self, message: &str) {
        self.show_message(lsp_types::MessageType::ERROR, message.to_owned());
    }

    fn show_message(&self, typ: lsp_types::MessageType, message: String) {
        let params = lsp_types::ShowMessageParams { typ, message };
        match &self.outbox {
            Outbox::Client { client, .. } => {
                if let Err(error) = client.clone().show_message(params) {
                    tracing::error!("showing a message failed: {error}");
                }
            }
            Outbox::Recorder(record) => record_outgoing(record, Outgoing::ShowMessage(params)),
        }
    }

    fn report_config_warnings(&self) {
        if !self.config.unknown_keys.is_empty() {
            let keys = self
                .config
                .unknown_keys
                .iter()
                .map(|key| match suggested_table(key) {
                    Some(table) => format!("`{key}` (it belongs under `[{table}]`)"),
                    None => format!("`{key}`"),
                })
                .collect::<Vec<_>>()
                .join(", ");
            // Name the file actually loaded: it may be the former `roughly.toml`.
            let file = self
                .config
                .source_directory
                .as_deref()
                .map(|directory| {
                    CONFIG_FILE_NAMES
                        .into_iter()
                        .find(|name| directory.join(name).is_file())
                        .unwrap_or(CONFIG_FILE_NAME)
                })
                .unwrap_or(CONFIG_FILE_NAME);
            let pronoun = if self.config.unknown_keys.len() == 1 {
                "it"
            } else {
                "them"
            };
            self.show_message(
                lsp_types::MessageType::WARNING,
                format!(
                    "{file} sets {keys}, which this version of ry does not know, so it is \
                     ignoring {pronoun}. Check the spelling, or update ry."
                ),
            );
        }
        if !self.config.check.inline_annotations {
            self.show_message(
                lsp_types::MessageType::WARNING,
                format!("ry: {INLINE_ANNOTATIONS_OFF}."),
            );
        }
    }
}

/// A popup has no room for a snippet, so it names the file the published finding
/// is anchored in.
fn config_message(error: &ConfigError) -> String {
    match error.file() {
        Some(file) => format!("{file}: {error}"),
        None => error.to_string(),
    }
}

fn initialize_result(encoding: PositionEncoding) -> lsp_types::InitializeResult {
    lsp_types::InitializeResult {
        capabilities: lsp_types::ServerCapabilities {
            position_encoding: Some(match encoding {
                PositionEncoding::Utf8 => lsp_types::PositionEncodingKind::UTF8,
                PositionEncoding::Utf16 => lsp_types::PositionEncodingKind::UTF16,
            }),
            code_action_provider: Some(lsp_types::CodeActionProviderCapability::Options(
                lsp_types::CodeActionOptions {
                    code_action_kinds: Some(vec![
                        lsp_types::CodeActionKind::QUICKFIX,
                        lsp_types::CodeActionKind::REFACTOR_EXTRACT,
                        lsp_types::CodeActionKind::REFACTOR_INLINE,
                        lsp_types::CodeActionKind::REFACTOR_REWRITE,
                        lsp_types::CodeActionKind::SOURCE_FIX_ALL,
                    ]),
                    ..Default::default()
                },
            )),
            completion_provider: Some(lsp_types::CompletionOptions {
                trigger_characters: Some(["$", "@", ":", "\""].map(str::to_owned).to_vec()),
                ..Default::default()
            }),
            definition_provider: Some(lsp_types::OneOf::Left(true)),
            type_definition_provider: Some(lsp_types::TypeDefinitionProviderCapability::Simple(
                true,
            )),
            diagnostic_provider: Some(lsp_types::DiagnosticServerCapabilities::Options(
                lsp_types::DiagnosticOptions {
                    identifier: Some("ry".to_owned()),
                    inter_file_dependencies: true,
                    workspace_diagnostics: false,
                    work_done_progress_options: Default::default(),
                },
            )),
            document_formatting_provider: Some(lsp_types::OneOf::Left(true)),
            document_range_formatting_provider: Some(lsp_types::OneOf::Left(true)),
            document_on_type_formatting_provider: Some(
                lsp_types::DocumentOnTypeFormattingOptions {
                    first_trigger_character: "\n".to_owned(),
                    more_trigger_character: Some(vec!["}".to_owned()]),
                },
            ),
            document_symbol_provider: Some(lsp_types::OneOf::Left(true)),
            hover_provider: Some(lsp_types::HoverProviderCapability::Simple(true)),
            inlay_hint_provider: Some(lsp_types::OneOf::Left(true)),
            signature_help_provider: Some(lsp_types::SignatureHelpOptions {
                trigger_characters: Some(["(", ","].map(str::to_owned).to_vec()),
                retrigger_characters: None,
                work_done_progress_options: Default::default(),
            }),
            references_provider: Some(lsp_types::OneOf::Left(true)),
            document_highlight_provider: Some(lsp_types::OneOf::Left(true)),
            call_hierarchy_provider: Some(lsp_types::CallHierarchyServerCapability::Simple(true)),
            code_lens_provider: Some(lsp_types::CodeLensOptions {
                resolve_provider: Some(true),
            }),
            folding_range_provider: Some(lsp_types::FoldingRangeProviderCapability::Simple(true)),
            selection_range_provider: Some(lsp_types::SelectionRangeProviderCapability::Simple(
                true,
            )),
            rename_provider: Some(lsp_types::OneOf::Left(true)),
            semantic_tokens_provider: Some(
                lsp_types::SemanticTokensServerCapabilities::SemanticTokensOptions(
                    lsp_types::SemanticTokensOptions {
                        legend: lsp_types::SemanticTokensLegend {
                            // In `semantic_class_index` order. R grammars already color R's
                            // tokens, so plain R gets only the classes they cannot know.
                            token_types: vec![
                                lsp_types::SemanticTokenType::TYPE,
                                lsp_types::SemanticTokenType::TYPE_PARAMETER,
                                lsp_types::SemanticTokenType::PARAMETER,
                                lsp_types::SemanticTokenType::OPERATOR,
                                lsp_types::SemanticTokenType::DECORATOR,
                                lsp_types::SemanticTokenType::KEYWORD,
                                lsp_types::SemanticTokenType::ENUM_MEMBER,
                                lsp_types::SemanticTokenType::FUNCTION,
                                lsp_types::SemanticTokenType::NAMESPACE,
                                lsp_types::SemanticTokenType::PROPERTY,
                                lsp_types::SemanticTokenType::METHOD,
                            ],
                            token_modifiers: vec![
                                lsp_types::SemanticTokenModifier::DEFAULT_LIBRARY,
                            ],
                        },
                        full: Some(lsp_types::SemanticTokensFullOptions::Bool(true)),
                        range: Some(true),
                        work_done_progress_options: Default::default(),
                    },
                ),
            ),
            text_document_sync: Some(lsp_types::TextDocumentSyncCapability::Options(
                lsp_types::TextDocumentSyncOptions {
                    open_close: Some(true),
                    change: Some(lsp_types::TextDocumentSyncKind::INCREMENTAL),
                    save: Some(lsp_types::TextDocumentSyncSaveOptions::SaveOptions(
                        lsp_types::SaveOptions {
                            include_text: Some(false),
                        },
                    )),
                    ..Default::default()
                },
            )),
            workspace_symbol_provider: Some(lsp_types::OneOf::Left(true)),
            ..Default::default()
        },
        server_info: Some(lsp_types::ServerInfo {
            // Not `CARGO_PKG_NAME` (`ry-lang`): editors show this string, and the product is `ry`.
            name: "ry".to_owned(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        }),
    }
}

impl LanguageServer for ServerState {
    type Error = ResponseError;
    type NotifyResult = ControlFlow<async_lsp::Result<()>>;

    fn initialize(
        &mut self,
        params: lsp_types::InitializeParams,
    ) -> BoxFuture<'static, Result<lsp_types::InitializeResult, Self::Error>> {
        let (reply, receive) = oneshot::channel();
        self.submit(Job::Initialize(Box::new(params), reply), receive)
    }

    fn initialized(&mut self, _: lsp_types::InitializedParams) -> Self::NotifyResult {
        self.notify(|worker| worker.initialized())
    }

    fn did_open(&mut self, params: lsp_types::DidOpenTextDocumentParams) -> Self::NotifyResult {
        self.notify(move |worker| worker.did_open(params))
    }

    fn did_change(&mut self, params: lsp_types::DidChangeTextDocumentParams) -> Self::NotifyResult {
        self.notify(move |worker| worker.did_change(params))
    }

    fn did_save(&mut self, _params: lsp_types::DidSaveTextDocumentParams) -> Self::NotifyResult {
        self.notify(|worker| worker.did_save())
    }

    fn did_close(&mut self, params: lsp_types::DidCloseTextDocumentParams) -> Self::NotifyResult {
        self.notify(move |worker| worker.did_close(params))
    }

    fn did_change_watched_files(
        &mut self,
        params: lsp_types::DidChangeWatchedFilesParams,
    ) -> Self::NotifyResult {
        self.notify(move |worker| worker.did_change_watched_files(params))
    }

    fn did_change_configuration(
        &mut self,
        _: lsp_types::DidChangeConfigurationParams,
    ) -> Self::NotifyResult {
        ControlFlow::Continue(())
    }

    fn hover(
        &mut self,
        params: lsp_types::HoverParams,
    ) -> BoxFuture<'static, Result<Option<lsp_types::Hover>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, text, offset)) =
                worker.document_at(&params.text_document_position_params)
            else {
                return Ok(None);
            };
            let files = ProjectFiles::get(&worker.db);
            let hover = worker
                .cancellable(|worker| ide::hover(&worker.db, files, file, offset))
                .unwrap_or_default();
            let debug = if worker.debug {
                worker
                    .cancellable(|worker| ide::hover_debug(&worker.db, file, offset))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let names_global = worker
                .cancellable(|worker| {
                    names_a_console_global(
                        &semantics::parse(&worker.db, file).syntax_node(),
                        offset,
                        hover.as_ref().and_then(|hover| hover.definition.as_ref()),
                    )
                })
                .unwrap_or(false);
            let live = names_global
                .then(|| console_value(worker, &text, usize::from(offset)))
                .flatten();
            if hover.is_none()
                && let Some(live) = live
            {
                return Ok(Some(lsp_types::Hover {
                    contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
                        kind: lsp_types::MarkupKind::Markdown,
                        value: live,
                    }),
                    range: None,
                }));
            }
            Ok(hover.map(|hover| {
                let mut value = format!("```r\n{}\n```", hover.lines.join("\n"));
                if let Some(live) = &live {
                    value.push_str("\n\n---\n\n");
                    value.push_str(live);
                }
                if let Some(summary) = hover
                    .definition
                    .as_ref()
                    .and_then(|definition| worker.render_hover_definition(definition))
                {
                    value.push_str("\n\n");
                    value.push_str(&summary);
                }
                if !debug.is_empty() {
                    value.push_str("\n\n---\n\n### Debug");
                    for section in &debug {
                        value.push_str(&format!(
                            "\n\n**{}**\n\n```\n{}\n```",
                            section.title, section.body
                        ));
                    }
                }
                lsp_types::Hover {
                    contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
                        kind: lsp_types::MarkupKind::Markdown,
                        value,
                    }),
                    range: Some(worker.to_range(&text, hover.range)),
                }
            }))
        })
    }

    fn definition(
        &mut self,
        params: lsp_types::GotoDefinitionParams,
    ) -> BoxFuture<'static, Result<Option<lsp_types::GotoDefinitionResponse>, Self::Error>> {
        self.read(move |worker| {
            let position = params.text_document_position_params;
            let Some(path) = worker.document_path(&position.text_document.uri) else {
                return Ok(None);
            };
            if let Some(stub) = worker.stub_documents.get(&path).cloned() {
                let offset = worker.to_offset(&stub, position.position);
                return Ok(stub_type_definition(&stub, offset).map(|range| {
                    lsp_types::GotoDefinitionResponse::Scalar(lsp_types::Location {
                        uri: position.text_document.uri.clone(),
                        range: worker.to_range(&stub, range),
                    })
                }));
            }
            let Some((file, _, offset)) = worker.document_at(&position) else {
                return Ok(None);
            };
            let files = ProjectFiles::get(&worker.db);
            let targets = worker
                .cancellable(|worker| ide::definition(&worker.db, files, file, offset))
                .unwrap_or_default();
            let mut locations: Vec<lsp_types::Location> = targets
                .into_iter()
                .filter_map(|target| worker.definition_location(target))
                .collect();
            Ok(match locations.len() {
                0 => None,
                1 => locations
                    .pop()
                    .map(lsp_types::GotoDefinitionResponse::Scalar),
                _ => Some(lsp_types::GotoDefinitionResponse::Array(locations)),
            })
        })
    }

    fn type_definition(
        &mut self,
        params: request::GotoTypeDefinitionParams,
    ) -> BoxFuture<'static, Result<Option<request::GotoTypeDefinitionResponse>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, _, offset)) = worker.document_at(&params.text_document_position_params)
            else {
                return Ok(None);
            };
            let files = ProjectFiles::get(&worker.db);
            let target = worker
                .cancellable(|worker| ide::type_definition(&worker.db, files, file, offset))
                .unwrap_or_default();
            Ok(target.and_then(|target| {
                Some(lsp_types::GotoDefinitionResponse::Scalar(
                    worker.definition_location(target)?,
                ))
            }))
        })
    }

    fn references(
        &mut self,
        params: lsp_types::ReferenceParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::Location>>, Self::Error>> {
        self.read(move |worker| {
            let include_declaration = params.context.include_declaration;
            let Some((file, _, offset)) = worker.document_at(&params.text_document_position) else {
                return Ok(None);
            };
            let files = ProjectFiles::get(&worker.db);
            let occurrences = worker
                .cancellable(|worker| {
                    ide::references(&worker.db, files, file, offset, include_declaration)
                })
                .unwrap_or_default();
            let locations: Vec<lsp_types::Location> = occurrences
                .into_iter()
                .filter_map(|occurrence| {
                    let path = worker.path_of(occurrence.file)?;
                    Some(lsp_types::Location {
                        uri: worker.document_uri(path),
                        range: worker.to_range_in(occurrence.file, occurrence.range),
                    })
                })
                .collect();
            Ok((!locations.is_empty()).then_some(locations))
        })
    }

    fn prepare_call_hierarchy(
        &mut self,
        params: lsp_types::CallHierarchyPrepareParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::CallHierarchyItem>>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, _, offset)) = worker.document_at(&params.text_document_position_params)
            else {
                return Ok(None);
            };
            let files = ProjectFiles::get(&worker.db);
            let item = worker
                .cancellable(|worker| ide::call_hierarchy_item(&worker.db, files, file, offset))
                .unwrap_or_default();
            Ok(item
                .and_then(|item| worker.convert_hierarchy_item(item))
                .map(|item| vec![item]))
        })
    }

    fn incoming_calls(
        &mut self,
        params: lsp_types::CallHierarchyIncomingCallsParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::CallHierarchyIncomingCall>>, Self::Error>>
    {
        self.read(move |worker| {
            let Some(item) = worker.resolve_hierarchy_item(&params.item) else {
                return Ok(None);
            };
            let files = ProjectFiles::get(&worker.db);
            let calls = worker
                .cancellable(|worker| ide::incoming_calls(&worker.db, files, &item))
                .unwrap_or_default();
            Ok(Some(
                calls
                    .into_iter()
                    .filter_map(|call| {
                        let from_ranges = call
                            .ranges
                            .iter()
                            .map(|range| worker.to_range_in(call.item.file, *range))
                            .collect();
                        Some(lsp_types::CallHierarchyIncomingCall {
                            from: worker.convert_hierarchy_item(call.item)?,
                            from_ranges,
                        })
                    })
                    .collect(),
            ))
        })
    }

    fn outgoing_calls(
        &mut self,
        params: lsp_types::CallHierarchyOutgoingCallsParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::CallHierarchyOutgoingCall>>, Self::Error>>
    {
        self.read(move |worker| {
            let Some(item) = worker.resolve_hierarchy_item(&params.item) else {
                return Ok(None);
            };
            let files = ProjectFiles::get(&worker.db);
            let calls = worker
                .cancellable(|worker| ide::outgoing_calls(&worker.db, files, &item))
                .unwrap_or_default();
            Ok(Some(
                calls
                    .into_iter()
                    .filter_map(|call| {
                        let from_ranges = call
                            .ranges
                            .iter()
                            .map(|range| worker.to_range_in(item.file, *range))
                            .collect();
                        Some(lsp_types::CallHierarchyOutgoingCall {
                            to: worker.convert_hierarchy_item(call.item)?,
                            from_ranges,
                        })
                    })
                    .collect(),
            ))
        })
    }

    fn document_highlight(
        &mut self,
        params: lsp_types::DocumentHighlightParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::DocumentHighlight>>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, text, offset)) =
                worker.document_at(&params.text_document_position_params)
            else {
                return Ok(None);
            };
            let files = ProjectFiles::get(&worker.db);
            let occurrences = worker
                .cancellable(|worker| ide::references(&worker.db, files, file, offset, true))
                .unwrap_or_default();
            let highlights: Vec<lsp_types::DocumentHighlight> = occurrences
                .into_iter()
                .filter(|occurrence| occurrence.file == file)
                .map(|occurrence| lsp_types::DocumentHighlight {
                    range: worker.to_range(&text, occurrence.range),
                    kind: None,
                })
                .collect();
            Ok((!highlights.is_empty()).then_some(highlights))
        })
    }

    fn rename(
        &mut self,
        params: lsp_types::RenameParams,
    ) -> BoxFuture<'static, Result<Option<lsp_types::WorkspaceEdit>, Self::Error>> {
        self.read(move |worker| {
            let new_name = params.new_name;
            if !is_syntactic_name(&new_name) {
                return Err(ResponseError::new(
                    ErrorCode::INVALID_PARAMS,
                    format!("`{new_name}` is not a valid R identifier"),
                ));
            }
            // `..1` is syntactic, but it names an element of `...`, so a binding of it could
            // never be read back.
            if new_name.strip_prefix("..").is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            }) {
                return Err(ResponseError::new(
                    ErrorCode::INVALID_PARAMS,
                    format!("`{new_name}` refers to an element of `...` and cannot name a binding"),
                ));
            }
            let Some((file, _, offset)) = worker.document_at(&params.text_document_position) else {
                return Ok(None);
            };
            let files = ProjectFiles::get(&worker.db);
            let occurrences =
                match worker.cancellable(|worker| ide::rename(&worker.db, files, file, offset)) {
                    Ok(occurrences) => occurrences,
                    // A mutation must never degrade to a null edit.
                    Err(_) => {
                        return Err(ResponseError::new(
                            ErrorCode::CONTENT_MODIFIED,
                            "rename was cancelled by a concurrent edit",
                        ));
                    }
                };
            Ok(occurrences.map(|occurrences| {
                let mut changes: HashMap<lsp_types::Url, Vec<lsp_types::TextEdit>> = HashMap::new();
                for occurrence in occurrences {
                    let Some(path) = worker.path_of(occurrence.file) else {
                        continue;
                    };
                    changes.entry(worker.document_uri(path)).or_default().push(
                        lsp_types::TextEdit {
                            range: worker.to_range_in(occurrence.file, occurrence.range),
                            new_text: new_name.clone(),
                        },
                    );
                }
                lsp_types::WorkspaceEdit {
                    changes: Some(changes),
                    ..Default::default()
                }
            }))
        })
    }

    fn completion(
        &mut self,
        params: lsp_types::CompletionParams,
    ) -> BoxFuture<'static, Result<Option<lsp_types::CompletionResponse>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, text, offset)) = worker.document_at(&params.text_document_position)
            else {
                return Ok(None);
            };
            // Prose is blank to analysis, where every name would complete.
            if worker.literate_documents.contains_key(&file)
                && !r_regions(&text).iter().any(|region| {
                    region.range.start <= usize::from(offset)
                        && usize::from(offset) <= region.range.end
                })
            {
                return Ok(None);
            }
            let files = ProjectFiles::get(&worker.db);
            let result = worker
                .cancellable(|worker| {
                    ide::completion_with(&worker.db, files, file, offset, &mut worker.installed)
                })
                .unwrap_or_default();
            let (mut items, is_incomplete) = match result {
                Some(result) => (
                    result
                        .items
                        .into_iter()
                        .enumerate()
                        .map(|(rank, item)| {
                            convert_completion_item(item, rank, worker.supports_snippets)
                        })
                        .collect::<Vec<_>>(),
                    result.is_incomplete,
                ),
                None => (Vec::new(), false),
            };
            items.extend(console_completions(
                worker,
                &text,
                usize::from(offset),
                &items,
            ));
            Ok((!items.is_empty()).then_some({
                lsp_types::CompletionResponse::List(lsp_types::CompletionList {
                    is_incomplete,
                    items,
                })
            }))
        })
    }

    fn inlay_hint(
        &mut self,
        params: lsp_types::InlayHintParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::InlayHint>>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, text)) = worker.document(&params.text_document.uri) else {
                return Ok(None);
            };
            let viewport = worker.to_text_range(&text, params.range);
            let hints = worker
                .cancellable(|worker| ide::inlay_hints(&worker.db, file, Some(viewport)))
                .unwrap_or_default();
            Ok(Some(
                hints
                    .into_iter()
                    .map(|hint| lsp_types::InlayHint {
                        position: worker.to_position(&text, hint.offset),
                        label: lsp_types::InlayHintLabel::String(hint.label),
                        kind: Some(match hint.kind {
                            ide::InlayHintKind::Type => lsp_types::InlayHintKind::TYPE,
                            ide::InlayHintKind::Parameter => lsp_types::InlayHintKind::PARAMETER,
                        }),
                        text_edits: None,
                        tooltip: None,
                        padding_left: Some(false),
                        padding_right: Some(false),
                        data: None,
                    })
                    .collect(),
            ))
        })
    }

    fn signature_help(
        &mut self,
        params: lsp_types::SignatureHelpParams,
    ) -> BoxFuture<'static, Result<Option<lsp_types::SignatureHelp>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, _, offset)) = worker.document_at(&params.text_document_position_params)
            else {
                return Ok(None);
            };
            let help = worker
                .cancellable(|worker| {
                    ide::signature_help_with(&worker.db, file, offset, &mut worker.installed)
                })
                .unwrap_or_default();
            Ok(help.map(|help| {
                let active_parameter = help
                    .signatures
                    .get(help.active_signature)
                    .and_then(|signature| signature.active_parameter);
                let signatures = help
                    .signatures
                    .into_iter()
                    .map(|signature| convert_signature(signature, worker.supports_label_offsets))
                    .collect();
                lsp_types::SignatureHelp {
                    signatures,
                    active_signature: Some(help.active_signature as u32),
                    active_parameter: active_parameter.map(|index| index as u32),
                }
            }))
        })
    }

    fn code_action(
        &mut self,
        params: lsp_types::CodeActionParams,
    ) -> BoxFuture<'static, Result<Option<lsp_types::CodeActionResponse>, Self::Error>> {
        self.read(move |worker| {
            let Some(path) = worker.document_path(&params.text_document.uri) else {
                return Ok(None);
            };
            let Some(&file) = worker.files.get(&path) else {
                return Ok(None);
            };
            let text = worker.text(file);
            let range = worker.to_text_range(&text, params.range);
            // An editor that asks only for the fix-all action (on save, typically) gets nothing
            // else, and one that asks only for quick fixes never gets it.
            let only = params.context.only.as_deref();
            let wants = |kind: &lsp_types::CodeActionKind| {
                only.is_none_or(|kinds| {
                    kinds
                        .iter()
                        .any(|asked| kind.as_str().starts_with(asked.as_str()))
                })
            };
            let wants_quick_fixes = wants(&lsp_types::CodeActionKind::QUICKFIX);
            let wants_fix_all = wants(&lsp_types::CodeActionKind::SOURCE_FIX_ALL);
            let wants_refactors = [
                lsp_types::CodeActionKind::REFACTOR_EXTRACT,
                lsp_types::CodeActionKind::REFACTOR_INLINE,
                lsp_types::CodeActionKind::REFACTOR_REWRITE,
            ]
            .iter()
            .any(&wants);
            let actions = worker
                .cancellable(|worker| {
                    let fixable = worker.fixable_diagnostics(file, &text);
                    let mut actions = Vec::new();
                    if wants_quick_fixes {
                        actions.extend(ide::diagnostic_fixes(&fixable, range));
                        actions.extend(ide::import_fixes(
                            &worker.db,
                            file,
                            &fixable,
                            range,
                            &mut worker.installed,
                        ));
                        actions.extend(ide::code_actions(&worker.db, file, range));
                    }
                    if wants_refactors {
                        // `only: ["refactor.extract"]` (an extract keybinding) asks for one
                        // kind, so each refactoring is filtered by its own.
                        actions.extend(
                            ide::refactors(&worker.db, file, range)
                                .into_iter()
                                .filter(|action| wants(&lsp_action_kind(action.kind))),
                        );
                    }
                    // Listed beside the quick fixes only when it does more than one of them.
                    let worth_listing =
                        only.is_some() || applicable_fixes(&fixable, false).len() > 1;
                    if wants_fix_all
                        && worth_listing
                        && let Some(action) = ide::fix_all(&fixable)
                    {
                        actions.push(action);
                    }
                    actions
                })
                .unwrap_or_default();
            if actions.is_empty() {
                return Ok(None);
            }
            let uri = worker.document_uri(&path);
            Ok(Some(
                actions
                    .into_iter()
                    .map(|action| {
                        let edits: Vec<lsp_types::TextEdit> = action
                            .edits
                            .into_iter()
                            .map(|edit| lsp_types::TextEdit {
                                range: worker.to_range(&text, edit.range),
                                new_text: edit.replacement,
                            })
                            .collect();
                        // An editor's "fix" shortcut applies the preferred action unseen, so only
                        // a fix that keeps the code's meaning may be preferred.
                        let is_preferred = (action.kind
                            == ide::CodeActionKind::DiagnosticFix(Applicability::Safe))
                        .then_some(true);
                        lsp_types::CodeActionOrCommand::CodeAction(lsp_types::CodeAction {
                            kind: Some(lsp_action_kind(action.kind)),
                            title: action.title,
                            is_preferred,
                            edit: Some(lsp_types::WorkspaceEdit {
                                changes: Some(HashMap::from([(uri.clone(), edits)])),
                                ..Default::default()
                            }),
                            ..Default::default()
                        })
                    })
                    .collect(),
            ))
        })
    }

    /// The minimal edits, not one whole-document replacement, so an editor
    /// keeps the cursor, folds and scroll position on the lines that do not
    /// change.
    fn formatting(
        &mut self,
        params: lsp_types::DocumentFormattingParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::TextEdit>>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, text)) = worker.document(&params.text_document.uri) else {
                return Ok(None);
            };
            // A literate document formats chunk by chunk, so its prose is never touched.
            let edits = match worker.literate_documents.contains_key(&file) {
                true => format::format_chunks(&text, worker.config.format).map(|edits| {
                    edits
                        .into_iter()
                        .map(|(range, new_text)| format::TextEdit {
                            range: TextRange::new(
                                TextSize::try_from(range.start).unwrap_or_default(),
                                TextSize::try_from(range.end).unwrap_or_default(),
                            ),
                            new_text,
                        })
                        .collect()
                }),
                false => format::format_edits(&text, worker.config.format),
            };
            Ok(worker.format_edits(&text, edits))
        })
    }

    /// The selection is cut out of the whole file's layout, so formatting a
    /// selection and formatting the file never disagree about a line.
    fn range_formatting(
        &mut self,
        params: lsp_types::DocumentRangeFormattingParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::TextEdit>>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, text)) = worker.document(&params.text_document.uri) else {
                return Ok(None);
            };
            // A selection in a literate document can span prose; formatting it is whole chunks.
            if worker.literate_documents.contains_key(&file) {
                return Ok(None);
            }
            let selection = worker.to_text_range(&text, params.range);
            Ok(worker.format_edits(
                &text,
                format::format_range(&text, worker.config.format, selection),
            ))
        })
    }

    /// Typing a line break lays out the line it finished, and typing `}` lays
    /// out the line it closes. Both are range formatting over that one line.
    fn on_type_formatting(
        &mut self,
        params: lsp_types::DocumentOnTypeFormattingParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::TextEdit>>, Self::Error>> {
        self.read(move |worker| {
            let position = params.text_document_position;
            let Some((_, text)) = worker.document(&position.text_document.uri) else {
                return Ok(None);
            };
            let caret = worker.to_offset(&text, position.position);
            let cursor_line_start = text[..usize::from(caret)]
                .rfind('\n')
                .map_or(0, |at| at + 1);
            if params.ch != "\n" {
                // A `}` finishes the construct it closes, so the selection
                // runs from where that statement starts.
                let root = syntax::parse(&text).syntax_node();
                let start = root
                    .token_at_offset(caret)
                    .left_biased()
                    .filter(|token| token.kind() == SyntaxKind::R_BRACE)
                    .and_then(|token| {
                        token.parent_ancestors().find(|node| {
                            node.parent().is_some_and(|parent| {
                                matches!(
                                    parent.kind(),
                                    SyntaxKind::SOURCE_FILE | SyntaxKind::BRACE_EXPR
                                )
                            })
                        })
                    })
                    .map_or(caret, |statement| statement.text_range().start());
                let edits = format::format_range(
                    &text,
                    worker.config.format,
                    TextRange::new(start.min(caret), caret),
                );
                return Ok(worker.format_edits(&text, edits));
            }
            // Formatting deletes blank lines at the end of the file and before
            // a `}`, and collapses runs of them, so it would undo the Enter the
            // user just pressed to open up space. A blank finished line
            // therefore has nothing to lay out, and a finished line with code
            // is laid out in a probe without the blank lines from the cursor
            // on (the indented cursor line among them), with no edit allowed
            // to reach the cursor's line. Offsets before it are the same in
            // both texts.
            let is_blank = |line: &str| line.trim().is_empty();
            let finished_line_start = text[..cursor_line_start.saturating_sub(1)]
                .rfind('\n')
                .map_or(0, |at| at + 1);
            if cursor_line_start == 0 || is_blank(&text[finished_line_start..cursor_line_start]) {
                return Ok(None);
            }
            let mut blank_run_end = cursor_line_start;
            while blank_run_end < text.len() {
                let line_end = text[blank_run_end..]
                    .find('\n')
                    .map_or(text.len(), |at| blank_run_end + at + 1);
                if !is_blank(&text[blank_run_end..line_end]) {
                    break;
                }
                blank_run_end = line_end;
            }
            let probe = [&text[..cursor_line_start], &text[blank_run_end..]].concat();
            let finished_line_break = TextSize::try_from(cursor_line_start - 1).unwrap_or_default();
            let cursor_line_start = TextSize::try_from(cursor_line_start).unwrap_or_default();
            let edits = format::format_range(
                &probe,
                worker.config.format,
                TextRange::empty(finished_line_break),
            )
            .map(|mut edits| {
                edits.retain(|edit| {
                    edit.range.start() < cursor_line_start && edit.range.end() <= cursor_line_start
                });
                edits
            });
            Ok(worker.format_edits(&text, edits))
        })
    }

    fn document_symbol(
        &mut self,
        params: lsp_types::DocumentSymbolParams,
    ) -> BoxFuture<'static, Result<Option<lsp_types::DocumentSymbolResponse>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, text)) = worker.document(&params.text_document.uri) else {
                return Ok(None);
            };
            let symbols = worker
                .cancellable(|worker| ide::document_symbols(&worker.db, file))
                .unwrap_or_default();
            let symbols: Vec<lsp_types::DocumentSymbol> = symbols
                .into_iter()
                .filter_map(|symbol| to_lsp_document_symbol(worker, &text, symbol))
                .collect();
            Ok(Some(lsp_types::DocumentSymbolResponse::Nested(symbols)))
        })
    }

    fn symbol(
        &mut self,
        params: lsp_types::WorkspaceSymbolParams,
    ) -> BoxFuture<'static, Result<Option<lsp_types::WorkspaceSymbolResponse>, Self::Error>> {
        self.read(move |worker| {
            let files = ProjectFiles::get(&worker.db);
            let query = params.query;
            let symbols = worker
                .cancellable(|worker| ide::workspace_symbols(&worker.db, files, &query))
                .unwrap_or_default();
            #[allow(deprecated)]
            let symbols: Vec<lsp_types::SymbolInformation> = symbols
                .into_iter()
                .filter_map(|symbol| {
                    let path = worker.path_of(symbol.target.file)?;
                    Some(lsp_types::SymbolInformation {
                        name: symbol.name,
                        kind: lsp_document_symbol_kind(symbol.kind),
                        tags: None,
                        deprecated: None,
                        location: lsp_types::Location {
                            uri: worker.document_uri(path),
                            range: worker.to_range_in(symbol.target.file, symbol.target.range),
                        },
                        container_name: None,
                    })
                })
                .collect();
            Ok(Some(lsp_types::WorkspaceSymbolResponse::Flat(symbols)))
        })
    }

    fn code_lens(
        &mut self,
        params: lsp_types::CodeLensParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::CodeLens>>, Self::Error>> {
        self.read(move |worker| {
            let uri = params.text_document.uri;
            let Some((file, text)) = worker.document(&uri) else {
                return Ok(None);
            };
            let literate = worker.literate_documents.contains_key(&file);
            // A literate document is rendered, not run, so it only gets reference counts.
            let lenses: Vec<_> = worker
                .cancellable(|worker| ide::code_lenses(&worker.db, file))
                .unwrap_or_default()
                .into_iter()
                .filter(|lens| !literate || lens.kind == ide::CodeLensKind::References)
                .collect();
            let uri_argument = serde_json::Value::String(uri.to_string());
            let mut result = Vec::new();
            for lens in lenses {
                let range = worker.to_range(&text, lens.range);
                let command = |title: &str, command: &str, arguments: Vec<serde_json::Value>| {
                    lsp_types::CodeLens {
                        range,
                        command: Some(lsp_types::Command {
                            title: title.to_owned(),
                            command: command.to_owned(),
                            arguments: Some(arguments),
                        }),
                        data: None,
                    }
                };
                match lens.kind {
                    ide::CodeLensKind::RunFile => {
                        result.push(command(
                            "Run file",
                            "ry.runFile",
                            vec![uri_argument.clone()],
                        ));
                    }
                    ide::CodeLensKind::Test { name } => {
                        let arguments = vec![uri_argument.clone(), serde_json::Value::String(name)];
                        result.push(command("Run test", "ry.runTest", arguments.clone()));
                        result.push(command("Debug test", "ry.debugTest", arguments));
                    }
                    ide::CodeLensKind::References => result.push(lsp_types::CodeLens {
                        range,
                        command: None,
                        data: Some(uri_argument.clone()),
                    }),
                }
            }
            Ok(Some(result))
        })
    }

    /// Only a reference count is left to resolve. Its command passes the client plain LSP
    /// locations: `ry.showReferences` is the client's, because the editor's own peek command
    /// takes editor types that no server can send.
    fn code_lens_resolve(
        &mut self,
        lens: lsp_types::CodeLens,
    ) -> BoxFuture<'static, Result<lsp_types::CodeLens, Self::Error>> {
        self.read(move |worker| {
            let Some(uri) = lens
                .data
                .as_ref()
                .and_then(|data| data.as_str())
                .and_then(|uri| lsp_types::Url::parse(uri).ok())
            else {
                return Ok(lens);
            };
            let position = lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: uri.clone() },
                position: lens.range.start,
            };
            let Some((file, _, offset)) = worker.document_at(&position) else {
                return Ok(lens);
            };
            let files = ProjectFiles::get(&worker.db);
            // A cancelled search fails the request as `ContentModified` instead of showing a
            // count of zero.
            let occurrences = ide::references(&worker.db, files, file, offset, false);
            let locations: Vec<lsp_types::Location> = occurrences
                .into_iter()
                .filter_map(|occurrence| {
                    let path = worker.path_of(occurrence.file)?;
                    Some(lsp_types::Location {
                        uri: worker.document_uri(path),
                        range: worker.to_range_in(occurrence.file, occurrence.range),
                    })
                })
                .collect();
            let title = match locations.len() {
                1 => "1 reference".to_owned(),
                count => format!("{count} references"),
            };
            let command = match locations.is_empty() {
                true => lsp_types::Command {
                    title,
                    command: String::new(),
                    arguments: None,
                },
                false => lsp_types::Command {
                    title,
                    command: "ry.showReferences".to_owned(),
                    arguments: Some(vec![
                        serde_json::Value::String(uri.to_string()),
                        serde_json::to_value(lens.range.start).map_err(internal_error)?,
                        serde_json::to_value(&locations).map_err(internal_error)?,
                    ]),
                },
            };
            Ok(lsp_types::CodeLens {
                command: Some(command),
                ..lens
            })
        })
    }

    fn folding_range(
        &mut self,
        params: lsp_types::FoldingRangeParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::FoldingRange>>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, _)) = worker.document(&params.text_document.uri) else {
                return Ok(None);
            };
            let folds = worker
                .cancellable(|worker| ide::folding_ranges(&worker.db, file))
                .unwrap_or_default();
            Ok(Some(
                folds
                    .into_iter()
                    .map(|fold| lsp_types::FoldingRange {
                        start_line: fold.start_line,
                        start_character: None,
                        end_line: fold.end_line,
                        end_character: None,
                        kind: Some(match fold.kind {
                            FoldKind::Comment => lsp_types::FoldingRangeKind::Comment,
                            FoldKind::Block | FoldKind::Section | FoldKind::Region => {
                                lsp_types::FoldingRangeKind::Region
                            }
                        }),
                        collapsed_text: None,
                    })
                    .collect(),
            ))
        })
    }

    fn selection_range(
        &mut self,
        params: lsp_types::SelectionRangeParams,
    ) -> BoxFuture<'static, Result<Option<Vec<lsp_types::SelectionRange>>, Self::Error>> {
        self.read(move |worker| {
            let Some((file, text)) = worker.document(&params.text_document.uri) else {
                return Ok(None);
            };
            let mut selections = Vec::new();
            for position in params.positions {
                let offset = worker.to_offset(&text, position);
                let ranges = worker
                    .cancellable(|worker| ide::selection_ranges(&worker.db, file, offset))
                    .unwrap_or_default();
                // The protocol links each range to its parent, so the chain is built outermost
                // first.
                let mut selection: Option<lsp_types::SelectionRange> = None;
                for range in ranges.into_iter().rev() {
                    selection = Some(lsp_types::SelectionRange {
                        range: worker.to_range(&text, range),
                        parent: selection.map(Box::new),
                    });
                }
                // Every position needs an answer, so an empty chain falls back to the cursor.
                selections.push(selection.unwrap_or(lsp_types::SelectionRange {
                    range: lsp_types::Range::new(position, position),
                    parent: None,
                }));
            }
            Ok(Some(selections))
        })
    }

    fn semantic_tokens_full(
        &mut self,
        params: lsp_types::SemanticTokensParams,
    ) -> BoxFuture<'static, Result<Option<lsp_types::SemanticTokensResult>, Self::Error>> {
        self.read(move |worker| {
            let Some(path) = worker.document_path(&params.text_document.uri) else {
                return Ok(None);
            };
            if let Some(stub) = worker.stub_documents.get(&path).cloned() {
                let tokens = stub_semantic_tokens(&stub, worker.encoding);
                return Ok(Some(lsp_types::SemanticTokensResult::Tokens(
                    lsp_types::SemanticTokens {
                        result_id: None,
                        data: tokens,
                    },
                )));
            }
            let Some(&file) = worker.files.get(&path) else {
                return Ok(None);
            };
            let text = worker.text(file);
            let tokens = ry_semantic_tokens(&worker.db, file, &text, worker.encoding, None);
            Ok(Some(lsp_types::SemanticTokensResult::Tokens(
                lsp_types::SemanticTokens {
                    result_id: None,
                    data: tokens,
                },
            )))
        })
    }

    fn semantic_tokens_range(
        &mut self,
        params: lsp_types::SemanticTokensRangeParams,
    ) -> BoxFuture<'static, Result<Option<lsp_types::SemanticTokensRangeResult>, Self::Error>> {
        self.read(move |worker| {
            let Some(path) = worker.document_path(&params.text_document.uri) else {
                return Ok(None);
            };
            // A stub is small and has no tree, so its range request answers with every token.
            if let Some(stub) = worker.stub_documents.get(&path).cloned() {
                let tokens = stub_semantic_tokens(&stub, worker.encoding);
                return Ok(Some(lsp_types::SemanticTokensRangeResult::Tokens(
                    lsp_types::SemanticTokens {
                        result_id: None,
                        data: tokens,
                    },
                )));
            }
            let Some(&file) = worker.files.get(&path) else {
                return Ok(None);
            };
            let text = worker.text(file);
            let viewport = worker.to_text_range(&text, params.range);
            let tokens =
                ry_semantic_tokens(&worker.db, file, &text, worker.encoding, Some(viewport));
            Ok(Some(lsp_types::SemanticTokensRangeResult::Tokens(
                lsp_types::SemanticTokens {
                    result_id: None,
                    data: tokens,
                },
            )))
        })
    }

    fn document_diagnostic(
        &mut self,
        params: lsp_types::DocumentDiagnosticParams,
    ) -> BoxFuture<'static, Result<lsp_types::DocumentDiagnosticReportResult, Self::Error>> {
        self.read(move |worker| {
            let Some(path) = worker.document_path(&params.text_document.uri) else {
                return Ok(empty_full_diagnostic_report());
            };
            if let Some(stub) = worker.stub_documents.get(&path).cloned() {
                let diagnostics = worker.stub_diagnostics(&stub);
                return Ok(diagnostic_report(diagnostics, params.previous_result_id));
            }
            if let Some(namespace) = worker.namespace_documents.get(&path).cloned() {
                let diagnostics = worker.namespace_diagnostics(&namespace);
                return Ok(diagnostic_report(diagnostics, params.previous_result_id));
            }
            if !worker.files.contains_key(&path) {
                // A pull may legitimately target an untracked document.
                return Ok(empty_full_diagnostic_report());
            }
            // Fault injection for the cancelled-pull test: the marker file lets the test
            // order its edit strictly after this pull started, so the cancellation flip
            // targets this pull's token rather than one a queued job would refresh away.
            if let Some(delay) = env::var("RY_TEST_DELAY_PULL_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
            {
                if let Ok(marker) = env::var("RY_TEST_PULL_MARKER") {
                    fs::write(&marker, b"pulling")
                        .expect("the cancelled-pull test marker must be writable");
                }
                let deadline = Instant::now() + Duration::from_millis(delay);
                while !worker.current_token.is_cancelled() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
            }
            // The warm-up's end asks the client to pull again, so a client that cannot
            // be asked waits for the full report instead of keeping a parse-only one.
            if !worker.unwarmed.is_empty()
                && worker.supports_diagnostic_refresh
                && let Some(&file) = worker.files.get(&path)
            {
                let report = worker.cancellable(|worker| {
                    let config = worker.config.clone();
                    let rendered = worker.fast_diagnostics(file, &config);
                    worker.finish_diagnostics(file, rendered)
                });
                return match report {
                    Ok(diagnostics) => {
                        Ok(diagnostic_report(diagnostics, params.previous_result_id))
                    }
                    Err(_) => Err(diagnostics_cancelled_error()),
                };
            }
            match worker.cancellable(|worker| worker.settled_diagnostics(&path)) {
                Ok(Some(diagnostics)) => {
                    Ok(diagnostic_report(diagnostics, params.previous_result_id))
                }
                Ok(None) => Ok(empty_full_diagnostic_report()),
                // A pull report is authoritative and cached: a cancelled read
                // must never become "this document is clean".
                Err(_) => Err(diagnostics_cancelled_error()),
            }
        })
    }
}

/// Entries with empty names are dropped: the protocol forbids them.
#[allow(deprecated)] // `deprecated` is a required field of `DocumentSymbol`
fn to_lsp_document_symbol(
    worker: &Worker,
    text: &str,
    symbol: DocumentSymbol,
) -> Option<lsp_types::DocumentSymbol> {
    if symbol.name.is_empty() {
        return None;
    }
    let children: Vec<lsp_types::DocumentSymbol> = symbol
        .children
        .into_iter()
        .filter_map(|child| to_lsp_document_symbol(worker, text, child))
        .collect();
    Some(lsp_types::DocumentSymbol {
        name: symbol.name,
        detail: symbol.detail,
        kind: lsp_document_symbol_kind(symbol.kind),
        tags: None,
        deprecated: None,
        range: worker.to_range(text, symbol.range),
        selection_range: worker.to_range(text, symbol.selection),
        children: (!children.is_empty()).then_some(children),
    })
}

fn lsp_document_symbol_kind(kind: DocumentSymbolKind) -> lsp_types::SymbolKind {
    match kind {
        DocumentSymbolKind::Function => lsp_types::SymbolKind::FUNCTION,
        DocumentSymbolKind::Value => lsp_types::SymbolKind::VARIABLE,
        DocumentSymbolKind::TypeDefinition => lsp_types::SymbolKind::STRUCT,
        DocumentSymbolKind::AliasDefinition | DocumentSymbolKind::S4Generic => {
            lsp_types::SymbolKind::INTERFACE
        }
        DocumentSymbolKind::S4Class | DocumentSymbolKind::R6Class => lsp_types::SymbolKind::CLASS,
        DocumentSymbolKind::S4Method | DocumentSymbolKind::R6Method => {
            lsp_types::SymbolKind::METHOD
        }
        DocumentSymbolKind::R6Field | DocumentSymbolKind::S4Slot => lsp_types::SymbolKind::FIELD,
        DocumentSymbolKind::Tag => lsp_types::SymbolKind::ENUM_MEMBER,
        // The kind RStudio's outline and the R language server use for sections.
        DocumentSymbolKind::Section => lsp_types::SymbolKind::STRING,
    }
}

/// Whether the name at `offset` can refer to a variable of the console's global environment: an
/// identifier, not a word in a string or comment, and not a function's own local, which only
/// shares the name with a global.
fn names_a_console_global(
    root: &SyntaxNode,
    offset: TextSize,
    definition: Option<&HoverDefinition>,
) -> bool {
    let token = match root.token_at_offset(offset) {
        TokenAtOffset::Single(token) => token,
        TokenAtOffset::Between(left, right) => match right.kind() == SyntaxKind::IDENT {
            true => right,
            false => left,
        },
        TokenAtOffset::None => return false,
    };
    if token.kind() != SyntaxKind::IDENT {
        return false;
    }
    let in_function = token
        .parent_ancestors()
        .any(|node| node.kind() == SyntaxKind::FUNCTION_DEF);
    !(in_function && matches!(definition, Some(HoverDefinition::Local { .. })))
}

/// The live value of the variable at `offset` in the workspace's running console, as hover text.
fn console_value(worker: &mut Worker, text: &str, offset: usize) -> Option<String> {
    let (name, owner) = identifier_at(text, offset)?;
    if name.is_empty() || owner.is_some() {
        return None;
    }
    let globals = worker.console.globals()?;
    let global = globals.get(name)?;
    let class = global.class.as_deref().unwrap_or(&global.kind);
    let mut value = format!("In the console: `{class}`");
    if let Some(summary) = &global.summary {
        value.push_str(&format!("\n\n```r\n{summary}\n```"));
    }
    if !global.columns.is_empty() {
        let columns: Vec<String> = global
            .columns
            .iter()
            .map(|(name, kind)| format!("`{name}` {kind}"))
            .collect();
        value.push_str(&format!("\n\nColumns: {}", columns.join(", ")));
    }
    Some(value)
}

/// Completions only the running console knows: after `name$`, the columns of the data frame
/// `name` holds there; otherwise the console's variables that analysis did not already offer.
fn console_completions(
    worker: &mut Worker,
    text: &str,
    offset: usize,
    existing: &[lsp_types::CompletionItem],
) -> Vec<lsp_types::CompletionItem> {
    let Some((_, owner)) = identifier_at(text, offset) else {
        return Vec::new();
    };
    // `identifier_at` checked that `offset` is a char boundary within the text.
    let before = &text[..offset.min(text.len())];
    let prefix = &before[before
        .trim_end_matches(|character: char| {
            character.is_alphanumeric() || character == '.' || character == '_'
        })
        .len()..];
    if owner.is_none() && prefix.is_empty() {
        return Vec::new();
    }
    let Some(globals) = worker.console.globals() else {
        return Vec::new();
    };
    let offered: HashSet<&str> = existing.iter().map(|item| item.label.as_str()).collect();
    let item = |label: &str, kind, detail: String| lsp_types::CompletionItem {
        label: label.to_owned(),
        kind: Some(kind),
        detail: Some(detail),
        sort_text: Some(format!("~{label}")),
        ..Default::default()
    };
    match owner {
        Some(owner) => globals
            .get(owner)
            .map(|global| {
                global
                    .columns
                    .iter()
                    .filter(|(column, _)| {
                        column.starts_with(prefix) && !offered.contains(column.as_str())
                    })
                    .map(|(column, kind)| {
                        item(
                            column,
                            lsp_types::CompletionItemKind::FIELD,
                            format!("{kind} (console)"),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        None => globals
            .values()
            .filter(|global| {
                global.name.starts_with(prefix) && !offered.contains(global.name.as_str())
            })
            .map(|global| {
                let class = global.class.as_deref().unwrap_or(&global.kind);
                item(
                    &global.name,
                    lsp_types::CompletionItemKind::VARIABLE,
                    format!("{class} (console)"),
                )
            })
            .collect(),
    }
}

/// `sort_text` carries ry's ranking: without it, clients order equally fuzzy-matched items by
/// label, which puts `break` ahead of the local the user is about to type.
fn convert_completion_item(
    item: CompletionItem,
    rank: usize,
    snippets: bool,
) -> lsp_types::CompletionItem {
    let kind = match item.kind {
        CompletionKind::Keyword => lsp_types::CompletionItemKind::KEYWORD,
        CompletionKind::Variable => lsp_types::CompletionItemKind::VARIABLE,
        CompletionKind::Function => lsp_types::CompletionItemKind::FUNCTION,
        CompletionKind::Field => lsp_types::CompletionItemKind::FIELD,
        CompletionKind::Tag => lsp_types::CompletionItemKind::ENUM_MEMBER,
        CompletionKind::Package => lsp_types::CompletionItemKind::MODULE,
    };
    let mut converted = lsp_types::CompletionItem {
        label: item.label.clone(),
        kind: Some(kind),
        sort_text: Some(format!("{rank:04}")),
        detail: item.detail,
        documentation: item.documentation.map(|documentation| {
            lsp_types::Documentation::MarkupContent(lsp_types::MarkupContent {
                kind: lsp_types::MarkupKind::Markdown,
                value: documentation,
            })
        }),
        ..Default::default()
    };
    if snippets && item.kind == CompletionKind::Function {
        // A known zero-argument signature drops the cursor past the parens;
        // everything else (arguments or unknown) drops it between them.
        converted.insert_text = Some(if item.takes_arguments == Some(false) {
            format!("{}()$0", item.label)
        } else {
            format!("{}($0)", item.label)
        });
        converted.insert_text_format = Some(lsp_types::InsertTextFormat::SNIPPET);
        converted.command = Some(lsp_types::Command {
            title: "trigger parameter hints".to_owned(),
            command: "editor.action.triggerParameterHints".to_owned(),
            arguments: None,
        });
    }
    converted
}

/// Label offsets are always UTF-16 code units per the LSP spec, independent
/// of the negotiated document encoding.
fn convert_signature(
    signature: SignatureData,
    label_offsets: bool,
) -> lsp_types::SignatureInformation {
    let parameters: Vec<lsp_types::ParameterInformation> = signature
        .parameters
        .iter()
        .map(|span| {
            let prefix = &signature.label[..usize::from(span.start())];
            let text = &signature.label[usize::from(span.start())..usize::from(span.end())];
            let label = if label_offsets {
                let start = prefix.encode_utf16().count() as u32;
                let length = text.encode_utf16().count() as u32;
                lsp_types::ParameterLabel::LabelOffsets([start, start + length])
            } else {
                lsp_types::ParameterLabel::Simple(text.to_owned())
            };
            lsp_types::ParameterInformation {
                label,
                documentation: None,
            }
        })
        .collect();
    lsp_types::SignatureInformation {
        label: signature.label,
        documentation: None,
        parameters: Some(parameters),
        active_parameter: signature.active_parameter.map(|index| index as u32),
    }
}

fn empty_full_diagnostic_report() -> lsp_types::DocumentDiagnosticReportResult {
    lsp_types::DocumentDiagnosticReportResult::Report(lsp_types::DocumentDiagnosticReport::Full(
        lsp_types::RelatedFullDocumentDiagnosticReport {
            related_documents: None,
            full_document_diagnostic_report: lsp_types::FullDocumentDiagnosticReport {
                result_id: None,
                items: Vec::new(),
            },
        },
    ))
}

/// The result id is a content hash, not the document version: inter-file
/// dependencies move diagnostics without moving the version.
fn diagnostic_report(
    items: Vec<lsp_types::Diagnostic>,
    previous_result_id: Option<String>,
) -> lsp_types::DocumentDiagnosticReportResult {
    let mut hasher = DefaultHasher::new();
    serde_json::to_string(&items)
        .unwrap_or_default()
        .hash(&mut hasher);
    let result_id = format!("{:016x}", hasher.finish());
    if previous_result_id.as_deref() == Some(result_id.as_str()) {
        return lsp_types::DocumentDiagnosticReportResult::Report(
            lsp_types::DocumentDiagnosticReport::Unchanged(
                lsp_types::RelatedUnchangedDocumentDiagnosticReport {
                    related_documents: None,
                    unchanged_document_diagnostic_report:
                        lsp_types::UnchangedDocumentDiagnosticReport { result_id },
                },
            ),
        );
    }
    lsp_types::DocumentDiagnosticReportResult::Report(lsp_types::DocumentDiagnosticReport::Full(
        lsp_types::RelatedFullDocumentDiagnosticReport {
            related_documents: None,
            full_document_diagnostic_report: lsp_types::FullDocumentDiagnosticReport {
                result_id: Some(result_id),
                items,
            },
        },
    ))
}

/// Retryable cancellation: the wire shape `{"retriggerRequest": true}` makes
/// the client re-pull instead of caching an empty answer.
fn diagnostics_cancelled_error() -> ResponseError {
    ResponseError::new_with_data(
        ErrorCode::SERVER_CANCELLED,
        "diagnostics were cancelled by a concurrent edit",
        serde_json::to_value(lsp_types::DiagnosticServerCancellationData {
            retrigger_request: true,
        })
        .expect("cancellation data serializes"),
    )
}

/// `viewport` keeps the tokens that overlap it, for a range request on a large file.
fn ry_semantic_tokens(
    db: &RootDatabase,
    file: SourceFile,
    text: &str,
    encoding: PositionEncoding,
    viewport: Option<TextRange>,
) -> Vec<lsp_types::SemanticToken> {
    let spans = ide::semantic_tokens(db, file)
        .into_iter()
        .filter(|(range, _)| {
            viewport.is_none_or(|viewport| {
                range.start() < viewport.end() && viewport.start() < range.end()
            })
        })
        .collect();
    delta_encode_tokens(spans, text, encoding)
}

/// The class's token type index in the advertised legend, and its modifier bits.
fn semantic_class_index(class: SemanticClass) -> (u32, u32) {
    let token_type = match class {
        SemanticClass::Type => 0,
        SemanticClass::TypeParameter => 1,
        SemanticClass::Parameter => 2,
        SemanticClass::Operator => 3,
        SemanticClass::Decorator => 4,
        SemanticClass::Keyword => 5,
        SemanticClass::Tag => 6,
        SemanticClass::Function | SemanticClass::LibraryFunction => 7,
        SemanticClass::Namespace => 8,
        SemanticClass::Property => 9,
        SemanticClass::Method => 10,
    };
    // Bit 0 is `defaultLibrary`, the only advertised modifier.
    let modifiers = match class {
        SemanticClass::LibraryFunction => 1,
        _ => 0,
    };
    (token_type, modifiers)
}

/// Each declaration's type half runs through the annotation grammar, offset back
/// into the buffer.
fn stub_semantic_tokens(text: &str, encoding: PositionEncoding) -> Vec<lsp_types::SemanticToken> {
    let index = LineIndex::new(text);
    let mut spans: Vec<(TextRange, SemanticClass)> = Vec::new();
    for (line_number, raw_line) in text.lines().enumerate() {
        let line_start = index.line_start(line_number as u32) as usize;
        let content = match raw_line.find('#') {
            Some(at) => &raw_line[..at],
            None => raw_line,
        };
        let trimmed = content.trim_start();
        let indent = content.len() - trimmed.len();
        let trimmed = trimmed.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        let push = |spans: &mut Vec<(TextRange, SemanticClass)>,
                    start: usize,
                    len: usize,
                    class: SemanticClass| {
            let absolute = (line_start + start) as u32;
            spans.push((
                TextRange::new(absolute.into(), (absolute + len as u32).into()),
                class,
            ));
        };
        if let Some(rest) = after_keyword(trimmed, "@type") {
            push(&mut spans, indent, "@type".len(), SemanticClass::Decorator);
            let name = rest.trim_start();
            if !name.is_empty() {
                let name_start = indent + trimmed.len() - name.len();
                push(&mut spans, name_start, name.len(), SemanticClass::Type);
            }
            continue;
        }
        let Some(colon) = trimmed.find(" :") else {
            continue;
        };
        let mut type_offset = indent + colon + 2;
        let mut type_text = &trimmed[colon + 2..];
        let leading = type_text.len() - type_text.trim_start().len();
        type_offset += leading;
        type_text = type_text.trim_start();
        if let Some(rest) = type_text.strip_prefix("@masked") {
            push(
                &mut spans,
                type_offset,
                "@masked".len(),
                SemanticClass::Decorator,
            );
            let after = rest.trim_start();
            type_offset += type_text.len() - after.len();
            type_text = after;
        }
        if type_text.is_empty() {
            continue;
        }
        // The wrapped parse prefixes "#: " (3 bytes) before the type text.
        let parse = syntax::parse(&format!("#: {type_text}\n"));
        for element in parse.syntax_node().descendants_with_tokens() {
            let SyntaxElement::Token(token) = element else {
                continue;
            };
            let range = token.text_range();
            if u32::from(range.start()) < 3 || range.is_empty() {
                continue;
            }
            if let Some(class) = classify_type_token(&token) {
                let start = usize::from(range.start()) - 3;
                let length = usize::from(range.len());
                if start + length <= type_text.len() + 1 {
                    push(&mut spans, type_offset + start, length, class);
                }
            }
        }
    }
    delta_encode_tokens(spans, text, encoding)
}

fn delta_encode_tokens(
    mut spans: Vec<(TextRange, SemanticClass)>,
    text: &str,
    encoding: PositionEncoding,
) -> Vec<lsp_types::SemanticToken> {
    let index = LineIndex::new(text);
    spans.sort_by_key(|(range, _)| range.start());
    let mut data = Vec::new();
    let mut previous_line = 0u32;
    let mut previous_start = 0u32;
    for (range, class) in spans {
        let (token_type, token_modifiers_bitset) = semantic_class_index(class);
        let position = match encoding {
            PositionEncoding::Utf8 => index.line_column(range.start()),
            PositionEncoding::Utf16 => index.line_column_utf16(range.start(), text),
        };
        let length = match encoding {
            PositionEncoding::Utf8 => range.len().into(),
            PositionEncoding::Utf16 => text[usize::from(range.start())..usize::from(range.end())]
                .encode_utf16()
                .count() as u32,
        };
        let delta_line = position.line - previous_line;
        let delta_start = if delta_line == 0 {
            position.column - previous_start
        } else {
            position.column
        };
        data.push(lsp_types::SemanticToken {
            delta_line,
            delta_start,
            length,
            token_type,
            token_modifiers_bitset,
        });
        previous_line = position.line;
        previous_start = position.column;
    }
    data
}

/// Gives hover locations and goto-definition real files for the compiled-in
/// stubs. A failure degrades that source to "no location"; analysis never reads
/// these files.
fn materialize_shipped_stubs(shipped: &[(String, String)]) -> Vec<Option<PathBuf>> {
    let Some(cache) = dirs::cache_dir() else {
        return vec![None; shipped.len()];
    };
    let directory = cache
        .join("ry")
        .join("stubs")
        .join(env!("CARGO_PKG_VERSION"));
    if let Err(error) = fs::create_dir_all(&directory) {
        tracing::warn!(
            "stub locations unavailable: cannot create {}: {error}",
            directory.display()
        );
        return vec![None; shipped.len()];
    }
    shipped
        .iter()
        .map(|(namespace, text)| {
            let path = directory.join(format!("{namespace}.Rtypes"));
            let current = fs::read_to_string(&path).ok();
            if current.as_deref() != Some(text.as_str())
                && let Err(error) = fs::write(&path, text)
            {
                tracing::warn!("stub location unavailable: {}: {error}", path.display());
                return None;
            }
            Some(path)
        })
        .collect()
}

/// Stub files are self-contained: a type name resolves to its `@type NAME` line in
/// the same file.
fn stub_type_definition(text: &str, offset: TextSize) -> Option<TextRange> {
    let is_name_char =
        |character: char| character.is_alphanumeric() || character == '.' || character == '_';
    let at = usize::from(offset).min(text.len());
    let start = text[..at]
        .rfind(|character| !is_name_char(character))
        .map(|found| found + 1)
        .unwrap_or(0);
    let end = text[at..]
        .find(|character| !is_name_char(character))
        .map(|found| at + found)
        .unwrap_or(text.len());
    if start >= end {
        return None;
    }
    let word = &text[start..end];
    let index = LineIndex::new(text);
    for (line_number, raw_line) in text.lines().enumerate() {
        let trimmed = raw_line.trim_start();
        if let Some(rest) = after_keyword(trimmed, "@type")
            && rest.trim() == word
        {
            let indent = raw_line.len() - trimmed.len();
            let name_offset = indent + trimmed.len() - rest.trim_start().len();
            let line_start = index.line_start(line_number as u32) as usize;
            let start = (line_start + name_offset) as u32;
            return Some(TextRange::new(
                start.into(),
                (start + word.len() as u32).into(),
            ));
        }
    }
    None
}

fn lsp_action_kind(kind: ide::CodeActionKind) -> lsp_types::CodeActionKind {
    match kind {
        ide::CodeActionKind::FixAll => lsp_types::CodeActionKind::SOURCE_FIX_ALL,
        ide::CodeActionKind::ExtractVariable | ide::CodeActionKind::ExtractFunction => {
            lsp_types::CodeActionKind::REFACTOR_EXTRACT
        }
        ide::CodeActionKind::InlineVariable => lsp_types::CodeActionKind::REFACTOR_INLINE,
        ide::CodeActionKind::ConvertAnnotation => lsp_types::CodeActionKind::REFACTOR_REWRITE,
        _ => lsp_types::CodeActionKind::QUICKFIX,
    }
}
