use {
    crate::{
        check_cache::{self, CacheUse, FileOutcome, Fingerprint, Plan},
        config,
        diagnostics::{document_diagnostics, settle_suppressions},
        namespace,
        position::LineIndex,
    },
    console::style,
    ide::{
        InferredAnnotation, TextEdit, apply_data_table_rewrites, data_table_rewrites,
        inferred_annotations,
    },
    ignore::gitignore::{Gitignore, GitignoreBuilder},
    loader::SourceEncoding,
    memchr::memchr2_iter,
    miette::{
        GraphicalReportHandler, GraphicalTheme, LabeledSpan, MietteError, MietteSpanContents,
        Severity as ReportSeverity, SourceCode, SourceSpan, SpanContents,
    },
    rustc_hash::{FxHashMap, FxHashSet},
    salsa::{Durability, Setter},
    semantics::{
        AnalysisSettings, DataFiles, Db, DocumentKind, ProjectFiles, RootDatabase, SourceFile,
        SourcePaths,
        diagnostics::{
            Applicability, Diagnostic, RelatedLocation, Severity, applicable_fixes, apply_fixes,
            derive_from_syntax, project_fold_shares,
        },
        lints::LintLevel,
        metadata::{
            NamespaceFile, OS_TYPE, PackageMetadata, attached_union, normalized_imports,
            parse_description_collate, parse_description_dependencies, parse_description_lazy_data,
            parse_description_package, parse_namespace, qualified_names, registered_s3_methods,
        },
        stubs::{
            StubSources, namespace_exports, namespace_known, shipped_export_manifests,
            shipped_stub_sources, stub_source_problems,
        },
        test_document_kind,
    },
    std::{
        borrow::Cow,
        cmp::Reverse,
        collections::{BTreeMap, BTreeSet, HashMap},
        env, fmt, fs,
        io::{self, Read},
        iter, mem,
        num::NonZero,
        path::{Path, PathBuf},
        sync::{
            LazyLock,
            atomic::{AtomicUsize, Ordering},
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    },
    syntax::{
        TextRange,
        literate::{is_literate_extension, r_source_of_literate},
    },
};

/// A run summary: not a finding, so a plain line rather than a report.
pub fn info(message: &str) {
    eprintln!("{}", style(message).bold());
}

pub fn warn(message: &str) {
    report(&Report {
        severity: ReportSeverity::Warning,
        message,
        ..Report::default()
    });
}

pub fn error(message: &str) {
    report(&Report {
        message,
        ..Report::default()
    });
}

pub fn error_because(message: &str, cause: &(dyn std::error::Error + 'static)) {
    report(&Report {
        message,
        cause: Some(cause),
        ..Report::default()
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Clean,
    Findings,
}

/// Already reported on stderr; `main` exits 2.
#[derive(Debug)]
pub struct CommandError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    /// Rendered diagnostics with source snippets, on stderr
    Human,
    /// One JSON object per diagnostic (JSON Lines), on stdout
    Json,
}

/// Diagnostics below the floor are neither rendered nor counted toward the exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum MinSeverity {
    Warning,
    Error,
}

/// Which fixes `ry check` applies before it reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixMode {
    Off,
    Safe,
    All,
}

/// A fix can enable another (removing an arm can expose the next unreachable one), so fixing
/// repeats until a pass changes nothing, up to this many passes.
const MAX_FIX_PASSES: usize = 10;

pub fn check(
    maybe_files: Option<&[PathBuf]>,
    output: OutputFormat,
    min_severity: MinSeverity,
    fix: FixMode,
    annotate: bool,
    cache: CacheUse,
) -> Result<Outcome, CommandError> {
    let groups = project_groups(maybe_files)?;
    let mut n_files = 0;
    let mut n_diagnostics = 0;
    let mut n_problem_files = 0;
    let mut n_failures = 0;
    let mut n_fixed = 0;
    let mut n_fixable = 0;
    let mut n_unsafe_fixable = 0;
    let mut n_annotated = 0;
    // A lambda's signature is read from the types the checker records for editor features.
    let purpose = match annotate {
        true => Purpose::Rewrites,
        false => Purpose::Diagnostics,
    };
    for (root, config, requested) in groups {
        let mut analysis =
            analyze_project(&root, &root, config.clone(), &requested, cache, purpose)?;
        if fix != FixMode::Off {
            for _ in 0..MAX_FIX_PASSES {
                let fixed = apply_check_fixes(&analysis, fix == FixMode::All)?;
                if fixed == 0 {
                    break;
                }
                n_fixed += fixed;
                analysis =
                    analyze_project(&root, &root, config.clone(), &requested, cache, purpose)?;
            }
        }
        if annotate {
            let annotated = write_inferred_annotations(&analysis)?;
            if annotated > 0 {
                n_annotated += annotated;
                analysis = analyze_project(
                    &root,
                    &root,
                    config.clone(),
                    &requested,
                    cache,
                    Purpose::Diagnostics,
                )?;
            }
        }
        n_failures += analysis.failures;
        for file in analysis
            .files
            .iter()
            .filter(|file| file.requested && fixes_apply(file))
        {
            n_fixable += applicable_fixes(&file.diagnostics, false).len();
            n_unsafe_fixable += applicable_fixes(&file.diagnostics, true).len();
        }
        for (path, source, problems) in &analysis.stub_problems {
            let rendered = render_findings(output, min_severity, path, source, problems, &|_| None);
            n_diagnostics += rendered;
            n_problem_files += usize::from(rendered > 0);
        }
        for (text, rendered) in render_project_findings(&analysis, output, min_severity) {
            n_files += 1;
            n_diagnostics += rendered;
            n_problem_files += usize::from(rendered > 0);
            print_findings(output, &text);
        }
        if let Some((path, source, problems)) = &analysis.namespace {
            let rendered = render_findings(output, min_severity, path, source, problems, &|_| None);
            n_diagnostics += rendered;
            n_problem_files += usize::from(rendered > 0);
        }
        // Freeing every memo one by one costs close to a second on a large project, and the
        // process is about to exit.
        std::mem::forget(analysis);
    }

    if n_failures > 0 {
        return Err(CommandError);
    }
    // Always summarize: silence would read as success on a run that matched nothing.
    if output == OutputFormat::Human {
        if n_fixed > 0 {
            let fixes = if n_fixed == 1 { "fix" } else { "fixes" };
            println!("applied {n_fixed} {fixes}");
        }
        if n_annotated > 0 {
            let annotations = if n_annotated == 1 {
                "annotation"
            } else {
                "annotations"
            };
            println!("added {n_annotated} inferred {annotations}");
        }
        report_check_summary(n_files, n_problem_files, n_diagnostics);
        let unsafe_only = n_unsafe_fixable.saturating_sub(n_fixable);
        match (n_fixable, unsafe_only) {
            (0, 0) => {}
            (0, more) => println!("{more} fixable with `ry check --fix --unsafe-fixes`"),
            (safe, 0) => println!("{safe} fixable with `ry check --fix`"),
            (safe, more) => {
                println!("{safe} fixable with `ry check --fix` ({more} more with `--unsafe-fixes`)")
            }
        }
    }
    Ok(if n_diagnostics == 0 {
        Outcome::Clean
    } else {
        Outcome::Findings
    })
}

/// The named paths, or the working directory, grouped by the project each belongs to: the
/// project's root, its configuration, and the canonical paths named inside it. Analysis always
/// covers the whole project root and only reporting is scoped to the named paths, so a verdict
/// cannot depend on how the paths were spelled.
fn project_groups(
    maybe_files: Option<&[PathBuf]>,
) -> Result<Vec<(PathBuf, config::Config, Vec<PathBuf>)>, CommandError> {
    let root: Vec<PathBuf> = vec![".".into()];
    let files = maybe_files.unwrap_or(&root);
    let mut groups: Vec<(PathBuf, config::Config, Vec<PathBuf>)> = Vec::new();
    for file in files {
        let config = match config::Config::discover(file) {
            Ok(config) => config,
            Err(err) => {
                report(&err);
                return Err(CommandError);
            }
        };
        warn_config(&config);
        let target = fs::canonicalize(file).map_err(|err| {
            error_because(&format!("failed to resolve: {}", file.display()), &err);
            CommandError
        })?;
        let root = project_root_for_target(&target);
        match groups.iter_mut().find(|(existing, _, _)| *existing == root) {
            Some((_, _, requested)) => requested.push(target),
            None => groups.push((root, config, vec![target])),
        }
    }
    Ok(groups)
}

/// `ry migrate data-table`: rewrites the data.table code in the named files as DataFrame code,
/// with the rewrites the editor offers as code actions. Without `write`, it prints each file's
/// diff instead of changing it.
pub fn migrate_data_table(
    maybe_files: Option<&[PathBuf]>,
    write: bool,
) -> Result<Outcome, CommandError> {
    let mut n_rewrites = 0;
    let mut n_files = 0;
    for (root, config, requested) in project_groups(maybe_files)? {
        let analysis = analyze_project(
            &root,
            &root,
            config,
            &requested,
            CacheUse::Off,
            Purpose::Rewrites,
        )?;
        if analysis.failures > 0 {
            return Err(CommandError);
        }
        for file in analysis
            .files
            .iter()
            .filter(|file| file.requested && fixes_apply(file))
        {
            let rewrites = data_table_rewrites(&analysis.db, file.file);
            let applied = rewrites
                .iter()
                .filter(|rewrite| rewrite.replacement.is_some())
                .count();
            if applied == 0 {
                continue;
            }
            let original = fs::read_to_string(&file.path).map_err(|err| {
                error_because(&format!("failed to read: {}", file.path.display()), &err);
                CommandError
            })?;
            // A literate document's analysis blanks its prose without moving an offset, so the
            // rewrites apply to the document itself, unless it changed since it was read.
            if analysable_source(&file.path, original.clone()) != analysis.source(file) {
                continue;
            }
            let migrated = apply_data_table_rewrites(&original, &rewrites);
            n_rewrites += applied;
            n_files += 1;
            if write {
                fs::write(&file.path, migrated).map_err(|err| {
                    error_because(&format!("failed to write: {}", file.path.display()), &err);
                    CommandError
                })?;
            } else {
                eprintln!("Diff in {}:", file.path.display());
                print_diff(&original, &migrated);
            }
        }
        std::mem::forget(analysis);
    }
    let rewrites = if n_rewrites == 1 {
        "rewrite"
    } else {
        "rewrites"
    };
    let files = if n_files == 1 { "file" } else { "files" };
    match (n_rewrites, write) {
        (0, _) => println!("no data.table code to rewrite"),
        (_, true) => println!("applied {n_rewrites} {rewrites} in {n_files} {files}"),
        (_, false) => println!(
            "{n_rewrites} {rewrites} in {n_files} {files}; apply them with `ry migrate data-table --write`"
        ),
    }
    Ok(Outcome::Clean)
}

/// Writes the fixes for every requested file back to disk and returns how many changed a file.
/// The edits apply to the file as it is on disk, which for a literate document still has its
/// prose: the analysis blanks prose without moving any offset.
fn apply_check_fixes(
    analysis: &ProjectAnalysis,
    include_unsafe: bool,
) -> Result<usize, CommandError> {
    let mut applied = 0;
    for file in analysis
        .files
        .iter()
        .filter(|file| file.requested && fixes_apply(file))
    {
        let fixes = applicable_fixes(&file.diagnostics, include_unsafe);
        if fixes.is_empty() {
            continue;
        }
        let original = fs::read_to_string(&file.path).map_err(|err| {
            error_because(&format!("failed to read: {}", file.path.display()), &err);
            CommandError
        })?;
        // A file that changed on disk since the analysis would take edits at stale offsets.
        if analysable_source(&file.path, original.clone()) != analysis.source(file) {
            continue;
        }
        let edited = apply_fixes(&original, &fixes);
        // A fix whose replacement equals what is there changes nothing, and counting it would
        // keep the fix loop going until its pass limit.
        if edited == original {
            continue;
        }
        fs::write(&file.path, edited).map_err(|err| {
            error_because(&format!("failed to write: {}", file.path.display()), &err);
            CommandError
        })?;
        applied += fixes.len();
    }
    Ok(applied)
}

/// Writes the inferred annotation of every unannotated top-level binding in the requested files
/// and returns how many it wrote. One pass is enough: an annotation states what inference
/// already found, so it exposes no further binding to annotate.
fn write_inferred_annotations(analysis: &ProjectAnalysis) -> Result<usize, CommandError> {
    let mut written = 0;
    for file in analysis
        .files
        .iter()
        .filter(|file| file.requested && fixes_apply(file))
    {
        let annotations: Vec<InferredAnnotation> = inferred_annotations(&analysis.db, file.file)
            .into_iter()
            .filter(InferredAnnotation::in_whole_file)
            .collect();
        if annotations.is_empty() {
            continue;
        }
        let count = annotations.len();
        let mut edits: Vec<TextEdit> = annotations
            .into_iter()
            .flat_map(|annotation| annotation.edits)
            .collect();
        let original = fs::read_to_string(&file.path).map_err(|err| {
            error_because(&format!("failed to read: {}", file.path.display()), &err);
            CommandError
        })?;
        if analysable_source(&file.path, original.clone()) != analysis.source(file) {
            continue;
        }
        // Every edit is an insertion at a distinct offset, so applying them from the end keeps
        // each earlier offset valid.
        edits.sort_by_key(|edit| Reverse(edit.range.start()));
        let mut edited = original;
        for edit in edits {
            edited.replace_range(
                usize::from(edit.range.start())..usize::from(edit.range.end()),
                &edit.replacement,
            );
        }
        fs::write(&file.path, edited).map_err(|err| {
            error_because(&format!("failed to write: {}", file.path.display()), &err);
            CommandError
        })?;
        written += count;
    }
    Ok(written)
}

/// A file with a syntax error takes no fixes, because they were computed on a recovered tree and
/// may not mean what they say.
fn fixes_apply(file: &AnalyzedFile) -> bool {
    !file
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code == "syntax-error")
}

/// One project's analysis, as `ry check` reports it and as `ry load`'s strict-mode check reads
/// it. Analysis always covers the whole project root, so names resolve across it, but only the
/// files the caller asked about are checked: the others' `diagnostics` are empty.
pub(crate) struct ProjectAnalysis {
    pub db: RootDatabase,
    pub files: Vec<AnalyzedFile>,
    /// A broken override stub's dropped declarations: its path, text and findings.
    pub stub_problems: Vec<(PathBuf, String, Vec<Diagnostic>)>,
    /// `NAMESPACE`'s findings, when the project has one.
    pub namespace: Option<(PathBuf, String, Vec<Diagnostic>)>,
    /// Files that could not be read, each already reported.
    pub failures: usize,
}

pub(crate) struct AnalyzedFile {
    pub path: PathBuf,
    pub file: SourceFile,
    pub requested: bool,
    pub diagnostics: Vec<Diagnostic>,
    /// A literate document's own text. Analysis reads its prose blanked, but a reader of a
    /// diagnostic's snippet needs to see the prose around the chunk.
    pub document: Option<String>,
}

impl ProjectAnalysis {
    /// The text lives only in the database, so a large project holds one copy of it.
    pub fn source(&self, file: &AnalyzedFile) -> &str {
        file.file.text(&self.db)
    }

    /// The text a diagnostic's snippet shows: the document itself, prose included.
    pub fn shown_source<'a>(&'a self, file: &'a AnalyzedFile) -> &'a str {
        file.document
            .as_deref()
            .unwrap_or_else(|| self.source(file))
    }

    /// Resolves a related range against the document it lives in, which is often another file.
    pub(crate) fn related_note(&self, related: &RelatedLocation) -> Option<RelatedNote<'_>> {
        let analyzed = self
            .files
            .iter()
            .find(|analyzed| analyzed.file == related.file)?;
        Some(RelatedNote {
            path: &analyzed.path,
            source: self.shown_source(analyzed),
            range: related.range,
            message: related.message.clone(),
        })
    }
}

/// What a project analysis is for, which decides whether its item checks keep the facts only
/// editor features and rewrites read ([`semantics::Db::editor_facts`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    Diagnostics,
    Rewrites,
}

/// Analyzes the R files under `walk` as one project rooted at `root`, whose `ry.toml`, stubs,
/// `DESCRIPTION` and `NAMESPACE` apply, and checks the files under `requested`.
pub(crate) fn analyze_project(
    root: &Path,
    walk: &Path,
    config: config::Config,
    requested: &[PathBuf],
    cache: CacheUse,
    purpose: Purpose,
) -> Result<ProjectAnalysis, CommandError> {
    let cache = match check_cache::is_project(root) {
        true => cache,
        false => CacheUse::Off,
    };
    let (analysis, reused) =
        analyze_project_with(root, walk, config.clone(), requested, cache, purpose)?;
    // Reused findings must be exactly the ones a fresh run computes.
    if reused && syntax::testing::invariants_enabled() {
        let fresh = analyze_project_with(root, walk, config, requested, CacheUse::Off, purpose)?.0;
        let source_files = |analysis: &ProjectAnalysis| -> Vec<SourceFile> {
            analysis.files.iter().map(|file| file.file).collect()
        };
        let (reused_files, fresh_files) = (source_files(&analysis), source_files(&fresh));
        let comparable = |diagnostics: &[Diagnostic], files: &[SourceFile]| -> Vec<_> {
            diagnostics
                .iter()
                .map(|diagnostic| check_cache::recorded_form(diagnostic, files))
                .collect()
        };
        // A fresh run without the cache checks only the requested files.
        for (cached, recomputed) in analysis
            .files
            .iter()
            .zip(&fresh.files)
            .filter(|(cached, _)| cached.requested)
        {
            assert_eq!(
                comparable(&cached.diagnostics, &reused_files),
                comparable(&recomputed.diagnostics, &fresh_files),
                "the check cache reused stale findings for {}",
                cached.path.display()
            );
        }
        assert_eq!(
            analysis
                .namespace
                .as_ref()
                .map(|(_, _, problems)| comparable(problems, &reused_files)),
            fresh
                .namespace
                .as_ref()
                .map(|(_, _, problems)| comparable(problems, &fresh_files)),
            "the check cache reused stale NAMESPACE findings"
        );
    }
    Ok(analysis)
}

/// The analysis, and whether any finding in it came from the check cache.
fn analyze_project_with(
    root: &Path,
    walk: &Path,
    config: config::Config,
    requested: &[PathBuf],
    cache: CacheUse,
    purpose: Purpose,
) -> Result<(ProjectAnalysis, bool), CommandError> {
    // Hashing the ry binary for the record's key takes as long as reading the sources, so the
    // two overlap.
    let build = (cache == CacheUse::ReadWrite).then(|| {
        thread::spawn(|| check_cache::build_identity(&env::current_exe().unwrap_or_default()))
    });
    let mut failures = 0;
    let exclude = exclude_matcher(&config, root)?;
    let mut db = match purpose {
        Purpose::Diagnostics => RootDatabase::for_command(false),
        Purpose::Rewrites => RootDatabase::for_command(true),
    };
    // The sources and the environment are independent inputs, and a large `NAMESPACE` takes
    // as long to parse as the walk and the reads take, so the two overlap. `DESCRIPTION` is
    // read first because it names the sources' encoding.
    let description_source = fs::read_to_string(root.join("DESCRIPTION")).ok();
    let encoding = SourceEncoding::of(description_source.as_deref().unwrap_or_default());
    let (sources, environment) = thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let mut paths = collect_r_files(walk, exclude.as_ref())?;
            // `exclude` scopes the project walk; it does not veto a file named directly.
            for target in requested {
                if !target.is_dir() && !paths.contains(target) {
                    paths.push(target.clone());
                }
            }
            Ok::<_, CommandError>(read_sources(paths, encoding))
        });
        let environment = install_environment(&db, root, &config, description_source);
        match reader.join() {
            Ok(sources) => (sources, environment),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    });
    let sources = sources?;
    let ProjectEnvironment {
        metadata,
        namespace_source,
        namespace_file,
        description_source,
        collate,
        project_stubs,
        stub_problems,
        data_files,
        failures: environment_failures,
    } = environment;
    failures += environment_failures;
    let namespace_path = root.join("NAMESPACE");

    let mut checked: Vec<(PathBuf, String, Option<String>)> = Vec::with_capacity(sources.len());
    let mut reported: Vec<bool> = Vec::with_capacity(sources.len());
    for (path, read) in sources {
        let (source, document) = match read {
            Ok(read) => read,
            Err(err) => {
                failures += 1;
                error_because(&format!("failed to read: {}", path.display()), &err);
                continue;
            }
        };
        let asked_about = requested
            .iter()
            .any(|target| path == *target || path.starts_with(target));
        reported.push(asked_about);
        checked.push((path, source, document));
    }

    // Analysis follows the project order; diagnostics still print in discovery order.
    let order = project_order(root, &collate);
    let mut ordered: Vec<usize> = (0..checked.len()).collect();
    ordered.sort_by_cached_key(|&index| order(&checked[index].0));
    let kinds: Vec<DocumentKind> = checked
        .iter()
        .map(|(path, _, _)| document_kind(path, root))
        .collect();
    // Tests and scripts read the package namespace but add nothing to it, so nothing in them can
    // change a package file's findings. A run asked only about package files, as `ry load`'s
    // strict check is, leaves them out of the project and never parses them.
    let package_only = reported
        .iter()
        .zip(&kinds)
        .all(|(&asked_about, &kind)| !asked_about || kind == DocumentKind::Package);
    let reached: Vec<bool> = kinds
        .iter()
        .map(|&kind| !package_only || kind == DocumentKind::Package)
        .collect();
    let mut files: Vec<Option<SourceFile>> = vec![None; checked.len()];
    let mut project = Vec::with_capacity(checked.len());
    let mut source_paths = BTreeMap::new();
    for index in ordered {
        let (path, source, _) = &mut checked[index];
        // `ordered` is a permutation, so each source is moved out exactly once.
        let file = SourceFile::builder(mem::take(source), kinds[index])
            .durability(Durability::HIGH)
            .new(&db);
        files[index] = Some(file);
        if reached[index] {
            project.push(file);
        }
        // A file a package-only run leaves unanalysed can still be sourced by name, and then
        // the check reads it as a fresh one would.
        if let Some(relative) = relative_source_path(path, root) {
            source_paths.insert(relative, file);
        }
    }
    let _: SourcePaths = SourcePaths::builder(source_paths)
        .durability(Durability::HIGH)
        .new(&db);
    let files: Vec<SourceFile> = files.into_iter().flatten().collect();
    let _: ProjectFiles = ProjectFiles::builder(project.clone())
        .durability(Durability::HIGH)
        .new(&db);
    // Hashing the binary and every source only pays when a record is read or written.
    let (key, contents) = match cache {
        CacheUse::ReadWrite => {
            let build = match build.map(JoinHandle::join) {
                Some(Ok(build)) => build,
                Some(Err(panic)) => std::panic::resume_unwind(panic),
                None => String::new(),
            };
            let key = check_cache::key(
                &build,
                &config,
                root,
                &data_files,
                namespace_source.as_deref(),
                description_source.as_deref(),
                project_stubs
                    .iter()
                    .map(|stub| (stub.stem.as_str(), stub.text.as_str())),
            );
            let contents: Vec<Fingerprint> = files
                .iter()
                .map(|&file| check_cache::fingerprint(file.text(&db)))
                .collect();
            (key, contents)
        }
        CacheUse::Off => (Fingerprint::default(), Vec::new()),
    };
    let (paths, documents): (Vec<PathBuf>, Vec<Option<String>>) = checked
        .into_iter()
        .map(|(path, _, document)| (path, document))
        .unzip();
    let mut plan = match cache {
        CacheUse::Off => Plan::Fresh,
        CacheUse::ReadWrite => {
            let analysed = |index: usize| reached.get(index).copied().unwrap_or(true);
            check_cache::plan(
                check_cache::load(root),
                key,
                &paths,
                &contents,
                analysed,
                |index| {
                    let file = files[index];
                    check_cache::surface(
                        file.text(&db),
                        &semantics::parse(&db, file).syntax_node(),
                        &project_fold_shares(&db, file),
                    )
                },
                check_cache::Attaching {
                    files: analysed,
                    attaches_of: |index| {
                        Some(semantics::metadata::file_attached_namespaces(
                            &db,
                            files[index],
                        ))
                    },
                    changes_findings: |namespace: &str| {
                        semantics::metadata::attaching_changes_findings(&db, namespace)
                    },
                },
            )
        }
    };
    // The NAMESPACE verdict reads the tokens of the files a run analyses, so a package-only run
    // and a full one disagree on it when the files outside the package use a name the package
    // does not. The record does not say which kind of run wrote it, so such a record's verdict
    // is recomputed while every file's findings are still replayed.
    if let Plan::Replay(record) = &plan {
        let tokens_of = |only_package: bool| -> FxHashSet<&str> {
            (0..files.len())
                .filter(|&index| !only_package || kinds[index] == DocumentKind::Package)
                .flat_map(|index| record.tokens(index).unwrap_or_default())
                .map(String::as_str)
                .collect()
        };
        if tokens_of(true) != tokens_of(false)
            && let Plan::Replay(record) = mem::replace(&mut plan, Plan::Fresh)
        {
            let stale = vec![false; files.len()];
            plan = Plan::Partial {
                previous: record,
                stale,
            };
        }
    }
    if let Plan::Replay(record) = &plan {
        let per_file: Option<Vec<Vec<Diagnostic>>> = (0..files.len())
            .map(|index| record.diagnostics(index, |index| files.get(index).copied()))
            .collect();
        let namespace = record.namespace(|index| files.get(index).copied());
        if let (Some(per_file), Some(namespace)) = (per_file, namespace) {
            let namespace = match (namespace, &namespace_source) {
                (Some(problems), Some(source)) => Some((namespace_path, source.clone(), problems)),
                _ => None,
            };
            let files = analyzed_files(paths, documents, files, reported, per_file);
            let analysis = ProjectAnalysis {
                db,
                files,
                stub_problems,
                namespace,
                failures,
            };
            return Ok((analysis, true));
        }
        plan = Plan::Fresh;
    }
    // A file whose recorded findings cannot be read back is checked again.
    let mut recorded: Vec<Option<Vec<Diagnostic>>> = (0..files.len()).map(|_| None).collect();
    if let Plan::Partial { previous, stale } = &mut plan {
        for (index, stale) in stale.iter_mut().enumerate() {
            if !*stale {
                recorded[index] = previous.diagnostics(index, |index| files.get(index).copied());
                *stale = recorded[index].is_none();
            }
        }
    }
    let stale = |index: usize| match &plan {
        Plan::Partial { stale, .. } => stale.get(index).copied().unwrap_or(true),
        Plan::Fresh | Plan::Replay(_) => true,
    };
    // Salsa storage-handle clones share memos, so threads compute disjoint files concurrently.
    // Workers need the analysis stack: interface resolution recurses per dependency edge.
    let workers = thread::available_parallelism()
        .map(NonZero::get)
        .unwrap_or(1)
        .min(files.len().max(1));
    // Largest files first, so the last file a worker picks up is a small one.
    let mut by_size: Vec<usize> = (0..files.len()).collect();
    by_size.sort_by_cached_key(|&index| Reverse(files[index].text(&db).len()));
    // Only stale files go through the passes below. A file whose findings are reused is still
    // analysed when a stale file's check reaches it, but only as far as that check needs.
    let checked_order: Vec<usize> = by_size
        .iter()
        .copied()
        .filter(|&index| stale(index) && reached[index])
        .collect();
    let previous = match &plan {
        Plan::Partial { previous, .. } => Some(previous),
        Plan::Fresh | Plan::Replay(_) => None,
    };
    // Only the requested files are checked. Another file's items are still analysed where a
    // requested file's check reaches them, but its own findings would only be thrown away, so
    // the record keeps it as unchecked and a later run that asks about it checks it.
    let checked = |index: usize| reported.get(index).copied().unwrap_or(false);

    // Everything later passes read from a tree is derived here, across all cores, so a check
    // that reaches another file never walks that file's tree on its own thread.
    let imported = namespace::tracked_names(&namespace_file.imports, &namespace_file.exports);
    let want_tokens = namespace_source.is_some() && !imported.is_empty();
    let mut file_tokens: Vec<FxHashSet<&str>> = vec![FxHashSet::default(); files.len()];
    let mut surfaces: Vec<Option<Fingerprint>> = vec![None; files.len()];
    for (index, (tokens, surface)) in in_parallel(&db, workers, &checked_order, |db, index| {
        let file = files[index];
        let _held = db.trees().hold(file);
        // A file that is not checked contributes only its share of the project-wide maps.
        if checked(index) {
            derive_from_syntax(db, file, &config.lint);
        } else {
            semantics::diagnostics::warm_project_folds(db, file);
            semantics::metadata::file_attached_namespaces(db, file);
        }
        let root = semantics::parse(db, file).syntax_node();
        let mut tokens = FxHashSet::default();
        if want_tokens {
            namespace::collect_used_tokens(&root, &imported, &mut tokens);
        }
        // A partial plan exists only when every recorded surface matches, so only a file
        // recorded without one needs its surface computed.
        let surface = match (cache, previous) {
            (CacheUse::ReadWrite, None) => Some(check_cache::surface(
                file.text(db),
                &root,
                &project_fold_shares(db, file),
            )),
            (CacheUse::ReadWrite, Some(previous)) if previous.surface(index).is_none() => Some(
                check_cache::surface(file.text(db), &root, &project_fold_shares(db, file)),
            ),
            (CacheUse::ReadWrite, Some(_)) | (CacheUse::Off, _) => None,
        };
        (tokens, surface)
    }) {
        file_tokens[index] = tokens;
        surfaces[index] = surface;
    }
    // An unanalysed file whose text changed loses its surface, and the findings of every file of
    // its kind, which the next run that analyses them checks again (see `check_cache`).
    let unreached_changed = previous.is_some_and(|previous| {
        (0..files.len())
            .any(|index| !reached[index] && previous.content(index) != contents.get(index).copied())
    });
    if let Some(previous) = previous {
        for index in 0..files.len() {
            let changed = previous.content(index) != contents.get(index).copied();
            if let Some(surface) = previous.surface(index)
                && (reached[index] || !changed)
            {
                surfaces[index] = Some(surface);
            }
            if unreached_changed && !reached[index] {
                recorded[index] = None;
            }
            if !stale(index) {
                file_tokens[index] = previous
                    .tokens(index)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|token| imported.get(token.as_str()))
                    .collect();
            }
        }
    }
    // A stale file's check folds project-wide maps over every file, so the reused files' shares
    // are derived across all cores rather than on the first checking thread.
    if previous.is_some() {
        let reused: Vec<usize> = by_size
            .iter()
            .copied()
            .filter(|&index| !stale(index) && reached[index])
            .collect();
        in_parallel(&db, workers, &reused, |db, index| {
            semantics::diagnostics::warm_project_folds(db, files[index]);
        });
    }
    // A package-only run judges NAMESPACE by the package alone, as a fresh one would, so the
    // recorded tokens of the files it leaves unanalysed stay in the record but out of the verdict.
    let used_tokens: FxHashSet<&str> = file_tokens
        .iter()
        .zip(&reached)
        .filter(|(_, reached)| **reached)
        .flat_map(|(tokens, _)| tokens.iter().copied())
        .collect();
    // A kept record carries the set this run's files attach, read from the record for the files
    // whose text it saw.
    let attached = match previous {
        Some(previous) => previous.attached(),
        None => attached_union(&db, project),
    };
    if !attached.is_empty() {
        metadata.set_attached(&mut db).to(attached.clone());
    }

    let checked_by_size: Vec<usize> = checked_order
        .iter()
        .copied()
        .filter(|&index| checked(index))
        .collect();
    // Every item is named across cores first: a file's check names the items of other files its
    // interface reaches, and two threads reaching the same item would block on one claim. The
    // interface edges follow for the same reason.
    in_parallel(&db, workers, &checked_order, |db, index| {
        if checked(index) {
            for &item in semantics::item_tree(db, files[index]) {
                semantics::item_naming(db, item);
            }
        }
    });
    // The edges read the project-wide name maps, which read every item. Built inside one item's
    // edges, a map would run on one core while the others wait on it, and leave that handle's
    // reused query-stack frame sized for the whole project, which every later query at the same
    // depth would clear. So each layer's maps are built first, on a throwaway handle of its own.
    if let Some(project) = ProjectFiles::try_get(&db) {
        thread::scope(|scope| {
            for test in [false, true] {
                let db = db.clone();
                scope.spawn(move || match test {
                    true => {
                        semantics::test_definitions(&db, project);
                        semantics::test_conditional_slot_items(&db, project);
                    }
                    false => {
                        semantics::package_definitions(&db, project);
                        semantics::conditional_slot_items(&db, project);
                    }
                });
            }
        });
    }
    in_parallel(&db, workers, &checked_order, |db, index| {
        if checked(index) {
            for &item in semantics::item_tree(db, files[index]) {
                semantics::item_interface_edges(db, item);
            }
        }
    });
    // Each file's walk for its cyclic groups reads the edges of every item the file reaches, so
    // it follows the edge pass rather than computing other files' edges on its own thread.
    if let Some(project) = ProjectFiles::try_get(&db) {
        in_parallel(&db, workers, &checked_order, |db, index| {
            if checked(index) {
                semantics::file_interface_groups(db, project, files[index]);
            }
        });
    }
    // Whether the file's findings are known, from the record or from this run.
    let has_findings: Vec<bool> = (0..files.len())
        .map(|index| recorded[index].is_some() || checked(index))
        .collect();
    let mut per_file: Vec<Vec<Diagnostic>> = recorded
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect();
    // The namespace verdict reads only naming and the stubs, so it runs on a spare handle
    // beside the checks instead of after them, on cores the checks leave
    // idle as they finish.
    let namespace = thread::scope(|scope| {
        let verdict = namespace_source.as_ref().map(|namespace_source| {
            let db = db.clone();
            let (namespace_file, used_tokens) = (&namespace_file, &used_tokens);
            let unused_import = config.lint.unused_import;
            let namespace_path = namespace_path.clone();
            scope.spawn(move || {
                let problems = namespace_problems(&db, namespace_file, used_tokens, unused_import);
                (namespace_path, namespace_source.clone(), problems)
            })
        });
        for (index, diagnostics) in in_parallel(&db, workers, &checked_by_size, |db, index| {
            let rendered = document_diagnostics(db, files[index], &config);
            settle_suppressions(rendered, files[index].text(db))
        }) {
            per_file[index] = diagnostics;
        }
        verdict.map(|verdict| match verdict.join() {
            Ok(verdict) => verdict,
            Err(panic) => std::panic::resume_unwind(panic),
        })
    });
    if cache == CacheUse::ReadWrite {
        let positions: FxHashMap<SourceFile, u32> = files
            .iter()
            .enumerate()
            .map(|(index, &file)| (file, index as u32))
            .collect();
        let outcomes = (0..files.len())
            .map(|index| {
                let dependencies = match (&plan, stale(index)) {
                    (Plan::Partial { previous, .. }, false) => {
                        previous.dependencies(index).unwrap_or_default().to_vec()
                    }
                    // An unchecked file is stale in the next run whatever it depends on.
                    _ if !has_findings[index] => Vec::new(),
                    _ => semantics::file_dependency_files(&db, files[index])
                        .iter()
                        .filter_map(|file| positions.get(file).copied())
                        .collect(),
                };
                let unchanged = previous.is_some_and(|previous| {
                    previous.content(index) == contents.get(index).copied()
                });
                let attaches = match previous.and_then(|previous| previous.attaches(index)) {
                    Some(attaches) if unchanged => Some(attaches.to_vec()),
                    _ if reached[index] => Some(
                        semantics::metadata::file_attached_namespaces(&db, files[index])
                            .into_iter()
                            .collect(),
                    ),
                    _ => None,
                };
                FileOutcome {
                    path: &paths[index],
                    content: contents[index],
                    surface: surfaces[index],
                    attaches,
                    dependencies,
                    tokens: file_tokens[index]
                        .iter()
                        .map(|&token| token.to_owned())
                        .collect(),
                    diagnostics: has_findings[index].then(|| per_file[index].as_slice()),
                }
            })
            .collect();
        let namespace_problems = namespace
            .as_ref()
            .map(|(_, _, problems)| problems.as_slice());
        if let Some(record) =
            check_cache::record(key, &files, outcomes, namespace_problems, &attached)
            && let Err(err) = check_cache::store(root, &record)
        {
            warn(&format!(
                "could not write the check cache in {}: {err}",
                root.join(check_cache::DIRECTORY).display()
            ));
        }
    }
    let reused = matches!(plan, Plan::Partial { .. });
    let files = analyzed_files(paths, documents, files, reported, per_file);
    Ok((
        ProjectAnalysis {
            db,
            files,
            stub_problems,
            namespace,
            failures,
        },
        reused,
    ))
}

/// The `NAMESPACE` findings: imports of unknown names, exports nothing defines, and, as the
/// `unused-import` lint, imports no file uses.
fn namespace_problems(
    db: &RootDatabase,
    namespace_file: &NamespaceFile,
    used_tokens: &FxHashSet<&str>,
    unused_import: LintLevel,
) -> Vec<Diagnostic> {
    let knows = |package: &str| namespace_known(db, package).unwrap_or(false);
    let exports = |package: &str, name: &str| namespace_exports(db, package, name);
    let mut problems =
        namespace::namespace_import_problems(&namespace_file.imports, &knows, &exports);
    // R resolves an export with `exists()` from the namespace, which inherits through base
    // and the default search path, so `export(diff)` beside `diff.git_repository` loads.
    let defines = |name: &str| {
        ProjectFiles::try_get(db).is_some_and(|files| semantics::package_binds(db, files, name))
            || semantics::check::DEFAULT_SEARCH_PATH
                .iter()
                .any(|package| namespace_exports(db, package, name))
    };
    problems.extend(namespace::namespace_export_problems(
        &namespace_file.exports,
        &namespace_file.imports,
        &defines,
        &knows,
        &exports,
        used_tokens,
    ));
    problems.extend(namespace::unused_import_diagnostics(
        &namespace_file.imports,
        used_tokens,
        unused_import,
    ));
    problems
}

/// A package's analysis kept from one check to the next within a process, so a check after
/// an edit re-derives only what the edit invalidated. A console session's reloads each check a
/// strict package, and a fresh [`analyze_project`] would analyze all of `R/` every time.
pub(crate) struct PackageCheck {
    /// Every code file of `R/`, each requested, with its findings when strict mode covers it.
    pub analysis: ProjectAnalysis,
    /// Of the inputs besides the code files. Changing one rebuilds the analysis: they reach
    /// every file, and they change far less often than the code.
    environment: u64,
    /// Override stubs that could not be read, each reported when the analysis was built.
    environment_failures: usize,
    metadata: PackageMetadata,
    project: ProjectFiles,
    collate: Vec<String>,
    encoding: SourceEncoding,
}

/// Checks the code files of the package at `root`, as [`analyze_project`] checks `R/`, but
/// only in the files strict mode covers. It reuses `previous` when that analyzed the same
/// inputs besides the code files, so only what changed since is derived again.
pub(crate) fn check_package_code(
    previous: Option<PackageCheck>,
    root: &Path,
    config: &config::Config,
) -> Result<PackageCheck, CommandError> {
    let environment = environment_key(root, config);
    let mut check = match previous {
        Some(previous) if previous.environment == environment => previous,
        _ => {
            // Kept for edits, so the queries keep their firewalls.
            let db = RootDatabase::default();
            let description_source = fs::read_to_string(root.join("DESCRIPTION")).ok();
            let installed = install_environment(&db, root, config, description_source);
            let project = ProjectFiles::builder(Vec::new())
                .durability(Durability::HIGH)
                .new(&db);
            let encoding =
                SourceEncoding::of(installed.description_source.as_deref().unwrap_or_default());
            PackageCheck {
                analysis: ProjectAnalysis {
                    db,
                    files: Vec::new(),
                    stub_problems: installed.stub_problems,
                    namespace: None,
                    failures: installed.failures,
                },
                environment,
                environment_failures: installed.failures,
                metadata: installed.metadata,
                project,
                collate: installed.collate,
                encoding,
            }
        }
    };
    let fresh = check.analysis.files.is_empty();
    let exclude = exclude_matcher(config, root)?;
    let mut read = read_sources(
        collect_r_files(&root.join("R"), exclude.as_ref())?,
        check.encoding,
    );
    {
        let order = project_order(root, &check.collate);
        read.sort_by_cached_key(|(path, _)| order(path));
    }
    let known: FxHashMap<PathBuf, SourceFile> = check
        .analysis
        .files
        .drain(..)
        .map(|analyzed| (analyzed.path, analyzed.file))
        .collect();
    let db = &mut check.analysis.db;
    let mut failures = 0;
    let mut files = Vec::with_capacity(read.len());
    for (path, read) in read {
        let text = match read {
            Ok((text, _)) => text,
            Err(err) => {
                failures += 1;
                error_because(&format!("failed to read: {}", path.display()), &err);
                continue;
            }
        };
        let file = match known.get(&path) {
            Some(&file) => {
                if file.text(db) != text.as_str() {
                    file.set_text(db).with_durability(Durability::LOW).to(text);
                }
                file
            }
            // A file that joins later is edited like any other; the first ones stay high
            // until edited, so a memo that reads only them skips verification.
            None => SourceFile::builder(text, document_kind(&path, root))
                .durability(if fresh {
                    Durability::HIGH
                } else {
                    Durability::LOW
                })
                .new(db),
        };
        files.push(AnalyzedFile {
            path,
            file,
            requested: true,
            diagnostics: Vec::new(),
            document: None,
        });
    }
    let source_files: Vec<SourceFile> = files.iter().map(|analyzed| analyzed.file).collect();
    let attached = attached_union(db, source_files.iter().copied());
    if check.project.files(db) != &source_files {
        check
            .project
            .set_files(db)
            .with_durability(Durability::HIGH)
            .to(source_files);
    }
    if check.metadata.attached(db) != &attached {
        check.metadata.set_attached(db).to(attached);
    }
    let db = &check.analysis.db;
    let strict: Vec<usize> = (0..files.len())
        .filter(|&index| semantics::file_is_strict(db, files[index].file))
        .collect();
    let workers = thread::available_parallelism()
        .map(NonZero::get)
        .unwrap_or(1)
        .min(files.len().max(1));
    if fresh {
        // As in `analyze_project_with`: deriving every file's syntax facts, names and
        // interface edges across cores first keeps the checks below from walking other
        // files' trees on their own threads, or blocking on one another's claims.
        let every: Vec<usize> = (0..files.len()).collect();
        in_parallel(db, workers, &every, |db, index| {
            derive_from_syntax(db, files[index].file, &config.lint);
            let items = semantics::item_tree(db, files[index].file);
            for &item in items {
                semantics::item_naming(db, item);
            }
            for &item in items {
                semantics::item_interface_edges(db, item);
            }
        });
    }
    for (index, diagnostics) in in_parallel(db, workers, &strict, |db, index| {
        let file = files[index].file;
        settle_suppressions(document_diagnostics(db, file, config), file.text(db))
    }) {
        files[index].diagnostics = diagnostics;
    }
    check.analysis.files = files;
    check.analysis.failures = check.environment_failures + failures;
    Ok(check)
}

/// Hashes what [`install_environment`] reads, so a check can tell whether a kept analysis
/// still describes the package.
fn environment_key(root: &Path, config: &config::Config) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    format!("{config:?}").hash(&mut hasher);
    for name in ["DESCRIPTION", "NAMESPACE"] {
        fs::read(root.join(name)).ok().hash(&mut hasher);
    }
    for (path, stem) in project_stub_paths(root) {
        stem.hash(&mut hasher);
        fs::read(&path).ok().hash(&mut hasher);
    }
    format!("{:?}", scan_data_files(root)).hash(&mut hasher);
    hasher.finish()
}

/// The inputs of a project's analysis besides its R files, as [`install_environment`] read
/// them.
struct ProjectEnvironment {
    metadata: PackageMetadata,
    namespace_source: Option<String>,
    namespace_file: NamespaceFile,
    description_source: Option<String>,
    collate: Vec<String>,
    project_stubs: Vec<ProjectStub>,
    /// A broken override stub's dropped declarations: its path, text and findings.
    stub_problems: Vec<(PathBuf, String, Vec<Diagnostic>)>,
    data_files: BTreeMap<String, sniff::Layout>,
    /// Override stubs that could not be read, each already reported.
    failures: usize,
}

/// Reads the inputs of the project at `root` besides its R files (stubs, settings,
/// `NAMESPACE` and data files) into `db`, which holds no inputs yet, along with the already
/// read `DESCRIPTION`.
fn install_environment(
    db: &RootDatabase,
    root: &Path,
    config: &config::Config,
    description_source: Option<String>,
) -> ProjectEnvironment {
    let mut failures = 0;
    // Override stubs fold on top of the shipped corpus (later sources win); an
    // unreadable one is an I/O failure.
    let project_stubs = match read_project_stubs(root) {
        Ok(project_stubs) => project_stubs,
        Err((path, err)) => {
            failures += 1;
            error_because(
                &format!("failed to read override stub: {}", path.display()),
                &err,
            );
            Vec::new()
        }
    };
    let mut stub_sources = shipped_stub_sources();
    stub_sources.extend(
        project_stubs
            .iter()
            .map(|stub| (stub.stem.clone(), stub.text.clone())),
    );

    // A command's check changes one input after analysis starts: the attached namespaces,
    // known only once every file is parsed. Every other input is high durability, so a memo
    // that never read the attached set skips verification in the revision that sets it.
    let _: StubSources = StubSources::builder(stub_sources, shipped_export_manifests())
        .durability(Durability::HIGH)
        .new(db);
    let _: AnalysisSettings = AnalysisSettings::builder(
        config.check.inline_annotations,
        config.check.strict,
        config.check.prelude,
    )
    .durability(Durability::HIGH)
    .new(db);

    let namespace_path = root.join("NAMESPACE");
    let namespace_source = fs::read_to_string(&namespace_path).ok();
    let namespace_file = namespace_source
        .as_deref()
        .map(parse_namespace)
        .unwrap_or_default();
    let dependencies = description_source
        .as_deref()
        .map(parse_description_dependencies)
        .unwrap_or_default();
    let collate = description_source
        .as_deref()
        .map(parse_description_collate)
        .unwrap_or_default();
    let metadata = PackageMetadata::builder(
        normalized_imports(&namespace_file.imports),
        dependencies,
        BTreeSet::new(),
        description_source
            .as_deref()
            .and_then(parse_description_package),
        namespace_file.native_symbols.clone(),
        qualified_names(
            namespace_source.is_some().then_some(&namespace_file),
            lazy_datasets(root, description_source.as_deref()),
        ),
    )
    .s3_methods(registered_s3_methods(&namespace_file))
    .durability(Durability::HIGH)
    .attached_durability(Durability::LOW)
    .new(db);

    // A broken override stub silently changes what every file checks against, so
    // its dropped declarations are reported as findings. This reads the stub library, so it
    // must follow the metadata input: a high-durability memo computed before that input
    // existed is never re-verified, and would keep every conditional namespace inactive.
    let mut stub_problems = Vec::new();
    for stub in &project_stubs {
        let stub_text = &stub.text;
        let stub_index = LineIndex::new(stub_text);
        let problems: Vec<Diagnostic> = stub_source_problems(db, stub_text)
            .into_iter()
            .map(|problem| {
                let start = stub_index.line_start(problem.line as u32);
                let end = start + stub_index.line_length(problem.line as u32, stub_text);
                Diagnostic::new(
                    TextRange::new(start.into(), end.into()),
                    Severity::Error,
                    "stub",
                    problem.message,
                )
            })
            .collect();
        stub_problems.push((stub.path.clone(), stub_text.clone(), problems));
    }

    let data_files = scan_data_files(root);
    let _: DataFiles = DataFiles::builder(data_files.clone())
        .durability(Durability::HIGH)
        .new(db);
    ProjectEnvironment {
        metadata,
        namespace_source,
        namespace_file,
        description_source,
        collate,
        project_stubs,
        stub_problems,
        data_files,
        failures,
    }
}

fn analyzed_files(
    paths: Vec<PathBuf>,
    documents: Vec<Option<String>>,
    files: Vec<SourceFile>,
    reported: Vec<bool>,
    per_file: Vec<Vec<Diagnostic>>,
) -> Vec<AnalyzedFile> {
    paths
        .into_iter()
        .zip(files)
        .zip(reported)
        .zip(per_file)
        .zip(documents)
        .map(
            |((((path, file), requested), diagnostics), document)| AnalyzedFile {
                path,
                file,
                requested,
                diagnostics,
                document,
            },
        )
        .collect()
}

/// A file's R source and, for a literate document, the document text it was extracted from.
type DecodedSource = (String, Option<String>);

/// Reads every source across cores, in `paths` order. A cold check reads a thousand files
/// before anything else can start, so a serial read is a visible slice of its wall time. Each
/// file is decoded in `encoding`, the package's declared one, as R reads its code.
fn read_sources(
    paths: Vec<PathBuf>,
    encoding: SourceEncoding,
) -> Vec<(PathBuf, io::Result<DecodedSource>)> {
    let workers = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(paths.len())
        .max(1);
    let chunk = paths.len().div_ceil(workers).max(1);
    let read: Vec<io::Result<DecodedSource>> = thread::scope(|scope| {
        let handles: Vec<_> = paths
            .chunks(chunk)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|path| {
                            read_encoded(path, encoding).map(|text| {
                                if is_literate_path(path) {
                                    (r_source_of_literate(&text), Some(text))
                                } else {
                                    (text, None)
                                }
                            })
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("read worker should not panic"))
            .collect()
    });
    paths.into_iter().zip(read).collect()
}

fn read_encoded(path: &Path, encoding: SourceEncoding) -> io::Result<String> {
    encoding.decode(fs::read(path)?).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the file is not valid UTF-8; a package whose code is latin1 declares \
             `Encoding: latin1` in DESCRIPTION",
        )
    })
}

/// Runs `work` for every index in `order` across `workers` threads.
fn in_parallel<T: Send>(
    db: &RootDatabase,
    workers: usize,
    order: &[usize],
    work: impl Fn(&RootDatabase, usize) -> T + Sync,
) -> Vec<(usize, T)> {
    let mut results = Vec::with_capacity(order.len());
    // Shared rather than dealt out: check times vary by orders of magnitude per file.
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        let handles: Vec<_> = (0..workers.min(order.len()))
            .map(|_| {
                let db = db.clone();
                let (next, work) = (&next, &work);
                thread::Builder::new()
                    .stack_size(crate::ANALYSIS_STACK_SIZE)
                    .spawn_scoped(scope, move || {
                        let mut done = Vec::new();
                        while let Some(&index) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                            done.push((index, work(&db, index)));
                        }
                        done
                    })
                    .expect("check worker thread should spawn")
            })
            .collect();
        for handle in handles {
            results.extend(handle.join().expect("check worker should not panic"));
        }
    });
    results
}

/// An empty tree exits clean: a monorepo stage with no R in it yet must not fail a pipeline.
/// The files with problems include a stub file or NAMESPACE, which are not counted as checked.
fn report_check_summary(n_files: usize, n_problem_files: usize, n_diagnostics: usize) {
    let files = |count: usize| if count == 1 { "file" } else { "files" };
    if n_diagnostics == 0 {
        println!("{n_files} {} checked, no problems", files(n_files));
        return;
    }
    let problems = if n_diagnostics == 1 {
        "problem"
    } else {
        "problems"
    };
    if n_problem_files >= n_files {
        println!(
            "{n_diagnostics} {problems} in {n_problem_files} {}",
            files(n_problem_files)
        );
    } else {
        println!("{n_diagnostics} {problems} in {n_problem_files} of {n_files} files");
    }
}

/// For a literate document, the R its chunks contain with prose blanked, so
/// reported ranges still point into the original file.
pub(crate) fn analysable_source(path: &Path, text: String) -> String {
    let literate = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(is_literate_extension);
    if literate {
        r_source_of_literate(&text)
    } else {
        text
    }
}

pub(crate) fn warn_config(config: &config::Config) {
    for warning in config.warnings() {
        warn(&warning);
    }
}

/// The anchor is canonicalized to agree with the canonicalized walk paths: on
/// Windows those carry `\\?\`, and a non-canonical anchor would never match.
pub(crate) fn exclude_matcher(
    config: &config::Config,
    target: &Path,
) -> Result<Option<Gitignore>, CommandError> {
    if config.check.exclude.is_empty() {
        return Ok(None);
    }
    let root = config.source_directory.clone().unwrap_or_else(|| {
        if target.is_dir() {
            target.to_path_buf()
        } else {
            target.parent().unwrap_or(target).to_path_buf()
        }
    });
    let root = fs::canonicalize(&root).unwrap_or(root);
    let mut builder = GitignoreBuilder::new(&root);
    for pattern in &config.check.exclude {
        if let Err(err) = builder.add_line(None, pattern) {
            error(&format!(
                "invalid `[check] exclude` pattern '{pattern}': {err}"
            ));
            return Err(CommandError);
        }
    }
    match builder.build() {
        Ok(gitignore) => Ok(Some(gitignore)),
        Err(err) => {
            error(&format!("invalid `[check] exclude` configuration: {err}"));
            Err(CommandError)
        }
    }
}

/// `path` relative to `root` with `/` separators, the key a literal `source("...")` call is
/// resolved against.
pub(crate) fn relative_source_path(path: &Path, root: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let parts: Option<Vec<&str>> = relative
        .components()
        .map(|component| component.as_os_str().to_str())
        .collect();
    Some(parts?.join("/"))
}

/// Vendored dependency infrastructure rather than project code; scopes only the walk.
const VENDORED_DIRECTORIES: [&str; 5] = ["renv", "packrat", "revdep", ".Rproj.user", ".Rcheck"];

/// `R/` files form the package namespace. Of the files directly in `tests/testthat/`, the
/// helper and setup files fill the environment testthat runs every test file in, and the rest
/// are test files, each in its own child of it. Every surface assigning a [`DocumentKind`]
/// must call this, or it analyses a different program. Not the ordering key: that is `R/`
/// membership alone.
pub(crate) fn document_kind(path: &Path, root: &Path) -> DocumentKind {
    if path.starts_with(root.join("R")) {
        return DocumentKind::Package;
    }
    if path
        .parent()
        .is_none_or(|parent| parent != root.join("tests").join("testthat"))
    {
        return DocumentKind::Script;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    test_document_kind(file_name)
}

/// How much of a data file the checker sniffs: enough rows to type the columns, and little
/// enough that a project with large data files still starts fast.
const DATA_FILE_HEAD_BYTES: u64 = 64 * 1024;

/// The layouts of the project's `.csv` and `.tsv` files, keyed by their path relative to
/// `root`, so `fread("data/prices.csv")` types with the file's columns. Data directories are
/// commonly gitignored, so this walk ignores `.gitignore` and skips only hidden and vendored
/// directories.
pub(crate) fn scan_data_files(root: &Path) -> BTreeMap<String, sniff::Layout> {
    let mut builder = ignore::WalkBuilder::new(root);
    builder.standard_filters(false).hidden(true);
    builder.filter_entry(|entry| {
        let is_dir = entry
            .file_type()
            .is_some_and(|file_type| file_type.is_dir());
        !(is_dir
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| VENDORED_DIRECTORIES.contains(&name)))
    });
    builder
        .build()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let key = data_file_key(root, path)?;
            Some((key, sniff_data_file(path)?))
        })
        .collect()
}

/// The datasets the project's own `pkg::name` falls back to ([`qualified_names`]): none unless
/// `DESCRIPTION` sets `LazyData`. A dataset that cannot be read makes the set unknowable, which
/// silences the check rather than reporting every read.
pub(crate) fn lazy_datasets(root: &Path, description: Option<&str>) -> Option<Vec<String>> {
    if !description.is_some_and(parse_description_lazy_data) {
        return Some(Vec::new());
    }
    match rdb::dataset_names(root) {
        Ok(names) => Some(names),
        Err(error) => {
            tracing::debug!("the package's datasets are unknown: {error}");
            None
        }
    }
}

/// The project-relative key of a data file, or `None` for any other path.
pub(crate) fn data_file_key(root: &Path, path: &Path) -> Option<String> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    if extension != "csv" && extension != "tsv" {
        return None;
    }
    let relative = path.strip_prefix(root).ok()?;
    let parts: Vec<&str> = relative
        .components()
        .map(|component| component.as_os_str().to_str())
        .collect::<Option<_>>()?;
    Some(parts.join("/"))
}

/// An unreadable data file has no layout, and reads of it type with unknown columns.
pub(crate) fn sniff_data_file(path: &Path) -> Option<sniff::Layout> {
    let file = fs::File::open(path).ok()?;
    let mut head = Vec::new();
    file.take(DATA_FILE_HEAD_BYTES)
        .read_to_end(&mut head)
        .ok()?;
    Some(sniff::sniff_head(&head))
}

pub(crate) fn collect_r_files(
    target: &Path,
    exclude: Option<&Gitignore>,
) -> Result<Vec<PathBuf>, CommandError> {
    let mut builder = ignore::WalkBuilder::new(target);
    // Honour `.gitignore` even outside a git checkout.
    builder.require_git(false);
    // One predicate for both rules: `filter_entry` replaces the previous closure
    // rather than composing with it.
    let gitignore = exclude.filter(|_| target.is_dir()).cloned();
    builder.filter_entry(move |entry| {
        let is_dir = entry
            .file_type()
            .is_some_and(|file_type| file_type.is_dir());
        if is_dir
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| VENDORED_DIRECTORIES.contains(&name))
        {
            return false;
        }
        let Some(gitignore) = &gitignore else {
            return true;
        };
        let relative = entry
            .path()
            .strip_prefix(gitignore.path())
            .unwrap_or_else(|_| entry.path());
        !gitignore
            .matched_path_or_any_parents(relative, is_dir)
            .is_ignore()
    });
    builder
        .build()
        .filter_map(|entry| match entry {
            Ok(entry) => {
                let path = entry.into_path();
                (is_package_source(&path)
                    || path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| {
                            extension == "R" || extension == "r" || is_literate_extension(extension)
                        }))
                .then_some(Ok(path))
            }
            Err(err) => {
                error(&err.to_string());
                Some(Err(CommandError))
            }
        })
        .collect()
}

/// R CMD INSTALL sources every `.R`, `.r`, `.S`, `.s` and `.q` file directly in a package's `R/`
/// directory, the one beside `DESCRIPTION`, and Hmisc, VGAM and boot keep code in the S-era
/// extensions. Elsewhere, such as in `src/` or a vendored `src/R/`, a `.s` file is assembly, so
/// only the package's `R/` widens the set.
pub(crate) fn is_package_source(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        return false;
    };
    let Some(directory) = path
        .parent()
        .filter(|directory| directory.file_name().is_some_and(|name| name == "R"))
    else {
        return false;
    };
    match extension {
        "R" | "r" => true,
        "S" | "s" | "q" => directory
            .parent()
            .is_some_and(|package| package.join("DESCRIPTION").is_file()),
        _ => false,
    }
}

/// `<root>/stubs/*.Rtypes` in path order, each with its file stem (the namespace label).
pub(crate) fn project_stub_paths(root: &Path) -> Vec<(PathBuf, String)> {
    let Ok(entries) = fs::read_dir(root.join("stubs")) else {
        return Vec::new();
    };
    let mut stubs: Vec<(PathBuf, String)> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "Rtypes")
        })
        .map(|path| {
            let stem = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            (path, stem)
        })
        .collect();
    stubs.sort();
    stubs
}

pub(crate) struct ProjectStub {
    pub(crate) path: PathBuf,
    /// The namespace label.
    pub(crate) stem: String,
    pub(crate) text: String,
}

/// Every project stub, or the first one that cannot be read.
pub(crate) fn read_project_stubs(
    root: &Path,
) -> Result<Vec<ProjectStub>, (PathBuf, std::io::Error)> {
    project_stub_paths(root)
        .into_iter()
        .map(|(path, stem)| match fs::read_to_string(&path) {
            Ok(text) => Ok(ProjectStub { path, stem, text }),
            Err(err) => Err((path, err)),
        })
        .collect()
}

/// Package documents first, then scripts. Package files follow a load's order
/// (`loader::collate_code_files`): the `Collate` field's files, then the rest with those of `R/`
/// before those of a subdirectory, each by path. A load never runs the other operating system's
/// subdirectory (`R/windows/` on Unix), so its files come first, where every loaded definition
/// of the same name overrides them. The server, `check`, and the stats agree on this order, so
/// the last-writer-wins symbol index selects the same winners everywhere, and the winner is the
/// definition a load leaves bound.
pub(crate) fn project_order<'a>(
    root: &'a Path,
    collate: &'a [String],
) -> impl Fn(&Path) -> (bool, bool, usize, bool, String) + 'a {
    let r_path = root.join("R");
    let other_os = if OS_TYPE == "unix" { "windows" } else { "unix" };
    let collate_rank: HashMap<&str, usize> = collate
        .iter()
        .enumerate()
        .map(|(rank, name)| (name.as_str(), rank))
        .collect();
    move |path| {
        // A `Collate` entry is a path relative to `R/`, such as `unix/a.R`.
        let relative = path
            .strip_prefix(&r_path)
            .ok()
            .map(|relative| relative.to_string_lossy().replace('\\', "/"));
        let rank = relative
            .as_deref()
            .and_then(|relative| collate_rank.get(relative))
            .copied()
            .unwrap_or(usize::MAX);
        let in_other_os = relative
            .as_deref()
            .is_some_and(|relative| relative.starts_with(&format!("{other_os}/")));
        (
            relative.is_none(),
            !in_other_os,
            rank,
            relative
                .as_deref()
                .is_some_and(|relative| relative.contains('/')),
            path.strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/"),
        )
    }
}

/// Renders each requested file's findings, in file order, with how many each rendered. A
/// check that reports thousands of findings spends most of its tail in the renderer, so the
/// files render across cores.
fn render_project_findings(
    analysis: &ProjectAnalysis,
    output: OutputFormat,
    min_severity: MinSeverity,
) -> Vec<(String, usize)> {
    let files = &analysis.files;
    let sources: Vec<&str> = files
        .iter()
        .map(|file| analysis.shown_source(file))
        .collect();
    let mut positions: FxHashMap<SourceFile, usize> = FxHashMap::default();
    for (index, file) in files.iter().enumerate() {
        positions.entry(file.file).or_insert(index);
    }
    let resolve_note = |related: &RelatedLocation| {
        let &index = positions.get(&related.file)?;
        Some(RelatedNote {
            path: &files.get(index)?.path,
            source: sources.get(index)?,
            range: related.range,
            message: related.message.clone(),
        })
    };
    let requested: Vec<usize> = (0..files.len())
        .filter(|&index| files[index].requested)
        .collect();
    let workers = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(requested.len())
        .max(1);
    let next = AtomicUsize::new(0);
    let mut rendered: Vec<(usize, String, usize)> = thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let (next, requested, resolve_note) = (&next, &requested, &resolve_note);
                let (files, sources) = (files, &sources);
                scope.spawn(move || {
                    let mut done = Vec::new();
                    while let Some(&index) = requested.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let file = &files[index];
                        let mut text = String::new();
                        let count = render_findings_into(
                            &mut text,
                            output,
                            min_severity,
                            &file.path,
                            sources[index],
                            &file.diagnostics,
                            resolve_note,
                        );
                        done.push((index, text, count));
                    }
                    done
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("render worker should not panic"))
            .collect()
    });
    rendered.sort_unstable_by_key(|&(index, _, _)| index);
    rendered
        .into_iter()
        .map(|(_, text, count)| (text, count))
        .collect()
}

/// Renders the findings at or above the floor, prints them, and returns how many it rendered.
pub(crate) fn render_findings<'a>(
    output: OutputFormat,
    min_severity: MinSeverity,
    path: &Path,
    source: &str,
    diagnostics: &[Diagnostic],
    resolve_note: &dyn Fn(&RelatedLocation) -> Option<RelatedNote<'a>>,
) -> usize {
    let mut text = String::new();
    let rendered = render_findings_into(
        &mut text,
        output,
        min_severity,
        path,
        source,
        diagnostics,
        resolve_note,
    );
    print_findings(output, &text);
    rendered
}

/// Human findings go to stderr, JSON records to stdout.
fn print_findings(output: OutputFormat, text: &str) {
    match output {
        OutputFormat::Human => eprint!("{text}"),
        OutputFormat::Json => print!("{text}"),
    }
}

/// Appends the findings at or above the floor to `out` and returns how many it rendered.
fn render_findings_into<'a>(
    out: &mut String,
    output: OutputFormat,
    min_severity: MinSeverity,
    path: &Path,
    source: &str,
    diagnostics: &[Diagnostic],
    resolve_note: &dyn Fn(&RelatedLocation) -> Option<RelatedNote<'a>>,
) -> usize {
    if diagnostics.is_empty() {
        return 0;
    }
    let mut line_index = None;
    let mut snippet_lines = None;
    let mut rendered = 0;
    let fixable = !diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code == "syntax-error");
    for diagnostic in diagnostics {
        if min_severity == MinSeverity::Error && diagnostic.severity != Severity::Error {
            continue;
        }
        rendered += 1;
        let related: Vec<RelatedNote> =
            diagnostic.related.iter().filter_map(resolve_note).collect();
        match output {
            OutputFormat::Human => {
                let lines = snippet_lines.get_or_insert_with(|| LineStarts::new(source));
                render_human_diagnostic(out, path, source, lines, diagnostic, &related, fixable)
            }
            OutputFormat::Json => {
                let index = line_index.get_or_insert_with(|| LineIndex::new(source));
                render_json_diagnostic(out, path, source, index, diagnostic, &related)
            }
        }
    }
    rendered
}

/// A related range often sits in another document, so each note carries its own text.
pub(crate) struct RelatedNote<'a> {
    pub(crate) path: &'a Path,
    pub(crate) source: &'a str,
    pub(crate) range: TextRange,
    pub(crate) message: Cow<'static, str>,
}

fn render_human_diagnostic(
    out: &mut String,
    path: &Path,
    source: &str,
    lines: &LineStarts,
    diagnostic: &Diagnostic,
    related: &[RelatedNote],
    fixable: bool,
) {
    let related_lines: Vec<LineStarts> = related
        .iter()
        .map(|note| LineStarts::new(note.source))
        .collect();
    out.push_str(&report_text(&Report {
        // A suppression comment must spell the code, so the human output leads with it.
        code: Some(diagnostic.code),
        severity: match diagnostic.severity {
            Severity::Warning => ReportSeverity::Warning,
            Severity::Error => ReportSeverity::Error,
        },
        message: &diagnostic.message,
        snippet: Some(Snippet {
            source: NamedText::new(path, source, lines),
            label: primary_label(source, diagnostic.range),
        }),
        related: related
            .iter()
            .zip(&related_lines)
            .map(|(note, note_lines)| Report {
                // Advice keeps a reader from counting a companion location as a second problem.
                severity: ReportSeverity::Advice,
                message: &note.message,
                snippet: Some(Snippet {
                    source: NamedText::new(note.path, note.source, note_lines),
                    label: primary_label(note.source, note.range),
                }),
                ..Report::default()
            })
            .collect(),
        help: diagnostic.fix.as_ref().map(|fix| {
            let command = match fix.applicability {
                Applicability::Safe => "`ry check --fix`",
                Applicability::Unsafe => "`ry check --fix --unsafe-fixes`",
            };
            // `fixes_apply` refuses a file with a syntax error, so promising the fix would be
            // wrong until that error is gone.
            match fixable {
                true => format!("{} ({command} applies it)", fix.title),
                false => format!(
                    "{} ({command} applies it once the syntax error is fixed)",
                    fix.title
                ),
            }
        }),
        ..Report::default()
    }));
    out.push('\n');
}

/// Clamped to the first line when the range spans more: drawing a whole
/// function buries the finding.
fn primary_label(source: &str, range: TextRange) -> LabeledSpan {
    const MAX_UNDERLINED_LINES: usize = 3;

    let start = usize::from(range.start());
    let mut end = usize::from(range.end()).min(source.len());
    // An empty range takes the character it points at; at end of file there is none.
    if end == start {
        end = source
            .get(start..)
            .and_then(|rest| rest.chars().next())
            .map_or(start, |character| start + character.len_utf8());
    }
    let spanned = source.get(start..end).unwrap_or_default();
    let lines = spanned.lines().count();
    if lines <= MAX_UNDERLINED_LINES {
        return LabeledSpan::new_primary_with_span(None, start..end);
    }
    let first_line_end = spanned
        .find('\n')
        .map_or(end, |newline| start + newline)
        .min(end);
    LabeledSpan::new_primary_with_span(
        Some(format!(
            "the range continues for {} more lines",
            lines.saturating_sub(1)
        )),
        start..first_line_end,
    )
}

/// Positions are 1-based like the human renderer; field names are a documented contract.
fn render_json_diagnostic(
    out: &mut String,
    path: &Path,
    source: &str,
    index: &LineIndex,
    diagnostic: &Diagnostic,
    related: &[RelatedNote],
) {
    let severity = match diagnostic.severity {
        Severity::Warning => "warning",
        Severity::Error => "error",
    };
    let start = index.line_column_chars(diagnostic.range.start(), source);
    let end = index.line_column_chars(diagnostic.range.end(), source);
    let related: Vec<serde_json::Value> = related
        .iter()
        .map(|note| {
            let index = LineIndex::new(note.source);
            let start = index.line_column_chars(note.range.start(), note.source);
            let end = index.line_column_chars(note.range.end(), note.source);
            serde_json::json!({
                "path": note.path.display().to_string(),
                "line": start.line + 1,
                "column": start.column + 1,
                "endLine": end.line + 1,
                "endColumn": end.column + 1,
                "message": note.message,
            })
        })
        .collect();
    let record = serde_json::json!({
        "path": path.display().to_string(),
        "line": start.line + 1,
        "column": start.column + 1,
        "endLine": end.line + 1,
        "endColumn": end.column + 1,
        "severity": severity,
        "code": diagnostic.code,
        "message": diagnostic.message,
        "related": related,
        "fix": diagnostic.fix.as_ref().map(|fix| {
            let start = index.line_column_chars(fix.range.start(), source);
            let end = index.line_column_chars(fix.range.end(), source);
            serde_json::json!({
                "title": fix.title,
                "applicability": match fix.applicability {
                    Applicability::Safe => "safe",
                    Applicability::Unsafe => "unsafe",
                },
                "line": start.line + 1,
                "column": start.column + 1,
                "endLine": end.line + 1,
                "endColumn": end.column + 1,
                "replacement": fix.replacement,
            })
        }),
    });
    out.push_str(&record.to_string());
    out.push('\n');
}

/// Config errors and type errors share one reporter so they never look like two tools.
#[derive(Debug)]
struct Report<'a> {
    severity: ReportSeverity,
    code: Option<&'a str>,
    message: &'a str,
    cause: Option<&'a (dyn std::error::Error + 'static)>,
    snippet: Option<Snippet<'a>>,
    related: Vec<Report<'a>>,
    help: Option<String>,
}

#[derive(Debug)]
struct Snippet<'a> {
    source: NamedText<'a>,
    label: LabeledSpan,
}

impl<'a> Default for Report<'a> {
    fn default() -> Report<'a> {
        Report {
            severity: ReportSeverity::Error,
            code: None,
            message: "",
            cause: None,
            snippet: None,
            related: Vec::new(),
            help: None,
        }
    }
}

impl fmt::Display for Report<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for Report<'_> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause
    }
}

impl miette::Diagnostic for Report<'_> {
    fn code(&self) -> Option<Box<dyn fmt::Display + '_>> {
        self.code
            .map(|code| Box::new(code) as Box<dyn fmt::Display>)
    }

    fn severity(&self) -> Option<ReportSeverity> {
        Some(self.severity)
    }

    fn source_code(&self) -> Option<&dyn SourceCode> {
        self.snippet
            .as_ref()
            .map(|snippet| &snippet.source as &dyn SourceCode)
    }

    fn help(&self) -> Option<Box<dyn fmt::Display + '_>> {
        self.help
            .as_ref()
            .map(|help| Box::new(help) as Box<dyn fmt::Display>)
    }

    fn labels(&self) -> Option<Box<dyn Iterator<Item = LabeledSpan> + '_>> {
        let snippet = self.snippet.as_ref()?;
        Some(Box::new(iter::once(snippet.label.clone())))
    }

    fn related(&self) -> Option<Box<dyn Iterator<Item = &dyn miette::Diagnostic> + '_>> {
        if self.related.is_empty() {
            return None;
        }
        Some(Box::new(
            self.related
                .iter()
                .map(|note| note as &dyn miette::Diagnostic),
        ))
    }
}

/// Colour and unicode on an attended terminal, monochrome unicode when colour is
/// refused, plain ASCII into a pipe or file.
pub fn report(diagnostic: &dyn miette::Diagnostic) {
    eprint!("{}", report_text(diagnostic));
}

fn report_text(diagnostic: &dyn miette::Diagnostic) -> String {
    let reporter = &*REPORTER;
    let mut rendered = String::new();
    if reporter
        .handler
        .render_report(&mut rendered, diagnostic)
        .is_err()
    {
        // Cannot fail; the fallback degrades a reporter bug rather than swallowing the finding.
        return format!("{diagnostic}\n");
    }
    let mut kept = String::with_capacity(rendered.len());
    for line in rendered.lines() {
        if closes_a_snippet(line, &reporter.closing_rule) {
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    kept
}

struct Reporter {
    handler: GraphicalReportHandler,
    closing_rule: String,
}

static REPORTER: LazyLock<Reporter> = LazyLock::new(|| {
    let mut theme = if console::colors_enabled_stderr() {
        GraphicalTheme::unicode()
    } else if console::user_attended_stderr() {
        GraphicalTheme::unicode_nocolor()
    } else {
        GraphicalTheme::none()
    };
    // A snippet is a window on the source, not a box: an unbroken gutter, no corner.
    theme.characters.vbar_break = theme.characters.vbar;
    theme.characters.ltop = theme.characters.hbar;
    theme.characters.underline = '^';

    let closing_rule = format!(
        "{}{}",
        theme.characters.lbot,
        theme.characters.hbar.to_string().repeat(CLOSING_RULE_WIDTH)
    );
    let handler = GraphicalReportHandler::new_themed(theme)
        // A companion location reads as part of the finding above it, not as its own report.
        .with_show_related_as_nested(true);
    let handler = match console::user_attended_stderr() {
        true => handler.with_width(console::Term::stderr().size().1 as usize),
        // A pipe has no width, and a wrapped line breaks `grep` and every tool reading the output.
        false => handler.with_wrap_lines(false),
    };
    Reporter {
        handler,
        closing_rule,
    }
});

/// The closing rule shares characters with the cause-chain arrows, so it cannot be
/// themed away. Only a line that is nothing but the rule counts: nested reports
/// indent theirs, and R source may spell anything.
fn closes_a_snippet(line: &str, closing_rule: &str) -> bool {
    line.trim_end()
        .strip_suffix(closing_rule)
        .is_some_and(|before| console::strip_ansi_codes(before).trim().is_empty())
}

/// Hardcoded in miette's `GraphicalReportHandler`, so an upgrade can move it;
/// `check_draws_the_snippet_as_a_window` then fails.
const CLOSING_RULE_WIDTH: usize = 4;

/// Line starts by miette's rule (`\n`, `\r\n`, or a lone `\r`). miette walks from
/// byte zero per span, so this bounds the walk to a binary search plus a window.
#[derive(Debug)]
struct LineStarts {
    starts: Vec<u32>,
}

impl LineStarts {
    fn new(text: &str) -> LineStarts {
        let mut starts = vec![0u32];
        let bytes = text.as_bytes();
        for offset in memchr2_iter(b'\n', b'\r', bytes) {
            // `\r\n` is one break, not two: its `\n` ends the line.
            if bytes[offset] == b'\r' && bytes.get(offset + 1) == Some(&b'\n') {
                continue;
            }
            starts.push(offset as u32 + 1);
        }
        LineStarts { starts }
    }

    /// Clamped to the last line.
    fn line_of(&self, offset: usize) -> usize {
        self.starts
            .partition_point(|&start| (start as usize) <= offset)
            .saturating_sub(1)
    }

    fn line_start(&self, line: usize) -> usize {
        self.starts
            .get(line)
            .map_or(usize::MAX, |&start| start as usize)
    }
}

/// Borrowed: [`miette::NamedSource`] owns its text and would copy the whole file
/// into every finding.
#[derive(Debug)]
struct NamedText<'a> {
    name: String,
    text: &'a str,
    lines: &'a LineStarts,
}

impl<'a> NamedText<'a> {
    fn new(path: &Path, text: &'a str, lines: &'a LineStarts) -> NamedText<'a> {
        static WORKING_DIRECTORY: LazyLock<Option<PathBuf>> =
            LazyLock::new(|| env::current_dir().ok());
        let name = WORKING_DIRECTORY
            .as_deref()
            .and_then(|directory| path.strip_prefix(directory).ok())
            .unwrap_or(path);
        NamedText {
            name: name.display().to_string(),
            text,
            lines,
        }
    }

    /// In characters; must agree with the column the JSON records carry.
    fn character_column(&self, offset: usize) -> usize {
        let Some(before) = self.text.get(..offset) else {
            return 0;
        };
        let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
        before.get(line_start..).unwrap_or_default().chars().count()
    }
}

impl SourceCode for NamedText<'_> {
    /// miette's own answer over a bounded window (the span's lines plus a margin),
    /// translated back to whole-file coordinates. Delegating keeps one implementation
    /// of what a snippet contains.
    fn read_span<'a>(
        &'a self,
        span: &SourceSpan,
        context_lines_before: usize,
        context_lines_after: usize,
    ) -> Result<Box<dyn SpanContents<'a> + 'a>, MietteError> {
        // Slack past the requested context so the inner walk breaks on a line boundary
        // rather than on running out of input.
        let first_line = self
            .lines
            .line_of(span.offset())
            .saturating_sub(context_lines_before + 1);
        let window_start = self.lines.line_start(first_line);
        let last_line = self
            .lines
            .line_of(span.offset() + span.len())
            .saturating_add(context_lines_after + 2);
        let window_end = self.lines.line_start(last_line).min(self.text.len());
        let Some(window) = self
            .text
            .get(window_start..window_end)
            .filter(|_| span.offset() >= window_start)
        else {
            return Err(MietteError::OutOfBounds);
        };

        let local = SourceSpan::from((span.offset() - window_start, span.len()));
        let contents = window.read_span(&local, context_lines_before, context_lines_after)?;
        let contents_span = SourceSpan::from((
            contents.span().offset() + window_start,
            contents.span().len(),
        ));
        Ok(Box::new(MietteSpanContents::new_named(
            self.name.clone(),
            contents.data(),
            contents_span,
            contents.line() + first_line,
            self.character_column(contents_span.offset()),
            contents.line_count() + first_line,
        )))
    }
}

/// The nearest ancestor with a config file or `DESCRIPTION`, else the target's
/// directory. Nearest wins whichever marker it is, so a repository-root `ry.toml`
/// does not swallow a package in a subdirectory.
fn project_root_for_target(target: &Path) -> PathBuf {
    let mut current = if target.is_dir() {
        Some(target)
    } else {
        target.parent()
    };
    while let Some(directory) = current {
        if config::CONFIG_FILE_NAMES
            .iter()
            .any(|name| directory.join(name).is_file())
            || directory.join("DESCRIPTION").is_file()
        {
            return directory.to_path_buf();
        }
        current = directory.parent();
    }
    analysis_root_for_target(target)
}

pub(crate) fn analysis_root_for_target(target: &Path) -> PathBuf {
    if target.is_dir() {
        return target.to_path_buf();
    }
    match target.parent() {
        Some(parent) if parent.file_name().is_some_and(|name| name == "R") => parent
            .parent()
            .map(|root| root.to_path_buf())
            .unwrap_or_else(|| parent.to_path_buf()),
        Some(parent) => parent.to_path_buf(),
        None => PathBuf::from("."),
    }
}

/// A `--range` for `ry format`: one-based lines, and optional one-based
/// character columns. A start without a column starts at its line's first
/// character, and an end without one takes its whole line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatRange {
    start: (usize, Option<usize>),
    end: (usize, Option<usize>),
}

impl std::str::FromStr for FormatRange {
    type Err = String;

    fn from_str(text: &str) -> Result<FormatRange, String> {
        let position = |part: &str| -> Result<(usize, Option<usize>), String> {
            let number = |digits: &str| match digits.parse::<usize>() {
                Ok(0) | Err(_) => Err(format!(
                    "`{part}` is not a position: write LINE or LINE:COLUMN, counting from 1"
                )),
                Ok(number) => Ok(number),
            };
            match part.split_once(':') {
                Some((line, column)) => Ok((number(line)?, Some(number(column)?))),
                None => Ok((number(part)?, None)),
            }
        };
        let (start, end) = text.split_once('-').unwrap_or((text, text));
        let range = FormatRange {
            start: position(start.trim())?,
            end: position(end.trim())?,
        };
        if range.end.0 < range.start.0 {
            return Err(format!("the range `{text}` ends before it starts"));
        }
        Ok(range)
    }
}

impl FormatRange {
    /// The byte range in `text`, or `None` when the range starts past the
    /// last line, which on the command line is a typo rather than a request
    /// to format the last line. A column past a line's end, or an end past
    /// the file's end, clamps to it.
    fn in_text(self, text: &str) -> Option<syntax::TextRange> {
        if self.start.0 > line_count(text) {
            return None;
        }
        let index = LineIndex::new(text);
        let offset = |(line, column): (usize, Option<usize>), is_end: bool| {
            let line = u32::try_from(line - 1).unwrap_or(u32::MAX);
            if line >= index.line_count() {
                return syntax::TextSize::of(text);
            }
            let line_start = index.line_start(line) as usize;
            let line_text = &text[line_start..];
            let line_text = &line_text[..line_text.find('\n').unwrap_or(line_text.len())];
            let within = match (column, is_end) {
                (Some(column), _) => line_text
                    .char_indices()
                    .nth(column - 1)
                    .map_or(line_text.len(), |(at, _)| at),
                (None, false) => 0,
                (None, true) => line_text.len(),
            };
            syntax::TextSize::try_from(line_start + within).unwrap_or_default()
        };
        let (start, end) = (offset(self.start, false), offset(self.end, true));
        Some(syntax::TextRange::new(start.min(end), start.max(end)))
    }
}

/// The lines a person sees in `text`: a final line break ends the last line
/// rather than starting an empty one, and an empty file still has line 1.
fn line_count(text: &str) -> usize {
    text.lines().count().max(1)
}

/// Files format on every core: each is independent, and the formatter does
/// no I/O, so the work divides without any shared state. Reports come out in
/// path order whatever order the workers finish in.
pub fn fmt(
    maybe_files: Option<&[PathBuf]>,
    check: bool,
    diff: bool,
    range: Option<FormatRange>,
    verbose: bool,
) -> Result<Outcome, CommandError> {
    let root: Vec<PathBuf> = vec![".".into()];
    let files = maybe_files.unwrap_or(&root);

    let paths_with_config = files
        .iter()
        .map(|file| {
            let mut config = config::Config::discover(file).map_err(|err| {
                report(&err);
                CommandError
            })?;
            // lintr's settings only concern lints, so formatting never warns about them.
            config.lintr_problems.clear();
            warn_config(&config);
            // `[check] exclude` scopes analysis, not formatting.
            let paths: Vec<PathBuf> = collect_r_files(file, None)?;
            Ok((paths, config.format))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let jobs: Vec<(PathBuf, format::Config)> = paths_with_config
        .into_iter()
        .flat_map(|(paths, config)| paths.into_iter().map(move |path| (path, config)))
        .collect();
    if range.is_some() && jobs.len() != 1 {
        error("`--range` formats part of one file, so pass exactly one file");
        return Err(CommandError);
    }
    if range.is_some() && jobs.iter().any(|(path, _)| is_literate_path(path)) {
        error(
            "`--range` formats part of an R file; an `.Rmd`, `.qmd` or `.Rnw` formats whole chunks",
        );
        return Err(CommandError);
    }

    let start_global = Instant::now();
    let workers = thread::available_parallelism()
        .map(NonZero::get)
        .unwrap_or(1)
        .min(jobs.len().max(1));
    let next = AtomicUsize::new(0);
    let mut results: Vec<(usize, FormatResult)> = Vec::with_capacity(jobs.len());
    thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let (next, jobs) = (&next, &jobs);
                thread::Builder::new()
                    // The formatter recurses once per nesting level of the code.
                    .stack_size(crate::ANALYSIS_STACK_SIZE)
                    .spawn_scoped(scope, move || {
                        let mut done = Vec::new();
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some((path, config)) = jobs.get(index) else {
                                break;
                            };
                            let result = format_file(path, *config, range, !(check || diff));
                            done.push((index, result));
                        }
                        done
                    })
                    .expect("format worker thread should spawn")
            })
            .collect();
        for handle in handles {
            results.extend(handle.join().expect("format worker should not panic"));
        }
    });
    results.sort_by_key(|(index, _)| *index);

    let n_files = jobs.len();
    let mut n_unformatted = 0;
    let mut n_errors = 0;
    let mut elapsed_total = Duration::ZERO;
    let mut bytes_total = 0usize;
    for ((path, _), (_, result)) in jobs.iter().zip(results) {
        match result {
            FormatResult::Unchanged { bytes, elapsed } => {
                bytes_total += bytes;
                elapsed_total += elapsed;
            }
            FormatResult::Changed {
                initial,
                new,
                elapsed,
                write_error,
            } => {
                bytes_total += initial.len();
                elapsed_total += elapsed;
                n_unformatted += 1;
                if diff {
                    eprintln!("Diff in {}:", path.display());
                    print_diff(&initial, &new);
                } else if check {
                    eprintln!("Would reformat: {}", style(path.display()).bold());
                } else if let Some(err) = write_error {
                    n_errors += 1;
                    error_because(
                        &format!("failed to write to file: {}", path.display()),
                        &err,
                    );
                }
            }
            FormatResult::ReadFailed(err) => {
                n_errors += 1;
                error_because(&format!("failed to format: {}", path.display()), &err);
            }
            FormatResult::Refused(err) => {
                n_errors += 1;
                error_because(&format!("failed to format: {}", path.display()), &err);
            }
            FormatResult::RangeOutsideFile { line, line_count } => {
                n_errors += 1;
                let plural = if line_count == 1 { "" } else { "s" };
                error(&format!(
                    "--range starts at line {line}, but {} has only {line_count} line{plural}",
                    path.display()
                ));
            }
        }
    }

    // Not a usage error: a pre-commit hook may pass only files of other kinds.
    if n_files == 0 {
        info("0 files formatted");
        return Ok(Outcome::Clean);
    }

    let (action_format, action_skip) = if check || diff {
        ("would be reformatted", "already formatted")
    } else {
        ("reformatted", "left unchanged")
    };
    // An unreadable or unparsable file is not "already formatted".
    let n_unchanged = n_files - n_unformatted - n_errors;
    let failed = if n_errors == 0 {
        String::new()
    } else {
        format!(
            ", {} file{} could not be formatted",
            n_errors,
            if n_errors == 1 { "" } else { "s" }
        )
    };
    info(&format!(
        "{} file{} {}, {} file{} {}{}",
        n_unformatted,
        if n_unformatted == 1 { "" } else { "s" },
        action_format,
        n_unchanged,
        if n_unchanged == 1 { "" } else { "s" },
        action_skip,
        failed
    ));

    if verbose {
        let global_elapsed = start_global.elapsed();
        // Files format in parallel, so the summed per-file time is CPU time
        // and only the global clock measures what the user waited.
        info(&format!(
            "Formatted {} in {} ms ({}/s), of which formatting took {} ms of CPU time",
            human_bytes(bytes_total as f64),
            global_elapsed.as_millis(),
            human_bytes(bytes_total as f64 / global_elapsed.as_secs_f64()),
            elapsed_total.as_millis(),
        ));
    }

    if n_errors > 0 {
        return Err(CommandError);
    }
    Ok(if (check || diff) && n_unformatted > 0 {
        Outcome::Findings
    } else {
        Outcome::Clean
    })
}

enum FormatResult {
    Unchanged {
        bytes: usize,
        elapsed: Duration,
    },
    Changed {
        initial: String,
        new: String,
        elapsed: Duration,
        write_error: Option<std::io::Error>,
    },
    ReadFailed(std::io::Error),
    Refused(format::FormatError),
    RangeOutsideFile {
        line: usize,
        line_count: usize,
    },
}

fn is_literate_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(is_literate_extension)
}

fn format_file(
    path: &Path,
    config: format::Config,
    range: Option<FormatRange>,
    write: bool,
) -> FormatResult {
    let initial = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => return FormatResult::ReadFailed(err),
    };
    let start = Instant::now();
    let formatted = match range {
        Some(range) => {
            let Some(selection) = range.in_text(&initial) else {
                return FormatResult::RangeOutsideFile {
                    line: range.start.0,
                    line_count: line_count(&initial),
                };
            };
            format::format_range(&initial, config, selection)
                .map(|edits| format::apply_edits(&initial, &edits))
        }
        // A literate document formats chunk by chunk, so its prose is never touched.
        None if is_literate_path(path) => format::format_literate(&initial, config),
        None => format::format(&initial, config),
    };
    let elapsed = start.elapsed();
    let new = match formatted {
        Ok(new) => new,
        Err(err) => return FormatResult::Refused(err),
    };
    if new == initial {
        return FormatResult::Unchanged {
            bytes: initial.len(),
            elapsed,
        };
    }
    let write_error = match write {
        true => fs::write(path, &new).err(),
        false => None,
    };
    FormatResult::Changed {
        initial,
        new,
        elapsed,
        write_error,
    }
}

/// Rewrites each file as its erasure, the same program `ry R` runs. A file with a syntax error is
/// refused, because its erasure would be a guess at what the broken code means.
pub fn erase(paths: &[PathBuf]) -> Result<(), CommandError> {
    let mut failed = false;
    for path in paths {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) => {
                error(&format!("{}: {err}", path.display()));
                failed = true;
                continue;
            }
        };
        let parse = syntax::parse(&text);
        if let Some(syntax_error) = parse.errors().first() {
            error(&format!(
                "{}: not erased, it has a syntax error: {}",
                path.display(),
                syntax_error.message
            ));
            failed = true;
            continue;
        }
        if let Err(err) = fs::write(path, syntax::erase_inline_annotations(&parse)) {
            error(&format!("{}: {err}", path.display()));
            failed = true;
        }
    }
    if failed { Err(CommandError) } else { Ok(()) }
}

pub fn ast(path: &Path) -> Result<(), CommandError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            error(&err.to_string());
            return Err(CommandError);
        }
    };
    let parse = syntax::parse(&text);
    eprintln!("{:#?}", parse.syntax_node());
    for error in parse.errors() {
        eprintln!(
            "error {:?}..{:?}: {}",
            u32::from(error.range.start()),
            u32::from(error.range.end()),
            error.message
        );
    }
    Ok(())
}

/// `ry debug type FILE:LINE:COLUMN`: the editor's hover at that position, so a user with only
/// the command line can see what the checker inferred. Typing is on whatever `ry.toml` says,
/// because the question is about the checker's types.
pub fn type_at(position: &str) -> Result<(), CommandError> {
    let parsed = position.rsplitn(3, ':').collect::<Vec<_>>();
    let [column, line, path] = parsed[..] else {
        error(&format!("expected FILE:LINE:COLUMN, found `{position}`"));
        return Err(CommandError);
    };
    let (Ok(line), Ok(column)) = (line.parse::<usize>(), column.parse::<usize>()) else {
        error(&format!(
            "expected a line and a column counted from 1 in `{position}`"
        ));
        return Err(CommandError);
    };
    let groups = project_groups(Some(&[PathBuf::from(path)]))?;
    let Some((root, mut config, requested)) = groups.into_iter().next() else {
        return Err(CommandError);
    };
    config.check.typing = true;
    let analysis = analyze_project(
        &root,
        &root,
        config,
        &requested,
        CacheUse::Off,
        Purpose::Rewrites,
    )?;
    let Some(file) = analysis.files.iter().find(|file| file.requested) else {
        error(&format!("{path} is not an R file ry analyzes"));
        return Err(CommandError);
    };
    let text = analysis.source(file);
    let index = LineIndex::new(text);
    if line == 0 || column == 0 {
        error("lines and columns count from 1");
        return Err(CommandError);
    }
    let lines = text.lines().count();
    if line > lines {
        error(&format!("{path} has {lines} lines"));
        return Err(CommandError);
    }
    let line = line as u32 - 1;
    let start = index.line_start(line) as usize;
    let line_text = &text[start..start + index.line_length(line, text) as usize];
    let Some(byte_column) = line_text
        .char_indices()
        .map(|(byte, _)| byte)
        .chain(iter::once(line_text.len()))
        .nth(column - 1)
    else {
        error(&format!(
            "line {} of {path} has {} characters",
            line + 1,
            line_text.chars().count()
        ));
        return Err(CommandError);
    };
    let offset = syntax::TextSize::from((start + byte_column) as u32);
    let hover = ProjectFiles::try_get(&analysis.db)
        .and_then(|project| ide::hover(&analysis.db, project, file.file, offset));
    match hover {
        Some(hover) => println!("{}", hover.lines.join("\n")),
        None => {
            error(&format!("no name or expression with a type at {position}"));
            return Err(CommandError);
        }
    }
    // Freeing every memo one by one costs close to a second on a large project, and the process
    // is about to exit.
    mem::forget(analysis);
    Ok(())
}

/// Names features had while they were experimental. They are always on now,
/// but editor configurations still pass them.
const GRADUATED_EXPERIMENTAL_FEATURES: &[&str] = &["range_formatting"];

/// No feature is experimental right now, so every name is ignored. A name is
/// a warning and never a usage error: an editor launches the language server
/// with the names its configuration lists, and refusing one would keep the
/// server from starting at all.
pub fn check_experimental_features(flags: &[String]) {
    for name in flags.iter().flat_map(|flag| flag.split(' ')) {
        match name {
            "" | "all" => {}
            name if GRADUATED_EXPERIMENTAL_FEATURES.contains(&name) => warn(&format!(
                "ignoring experimental feature '{name}': it is no longer experimental and is always on"
            )),
            name => warn(&format!(
                "unknown experimental feature: '{name}' (no feature is experimental right now)"
            )),
        }
    }
}

fn print_diff(old: &str, new: &str) {
    use {
        console::Style,
        similar::{ChangeTag, TextDiff},
    };

    struct Line(Option<usize>);
    impl fmt::Display for Line {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            match self.0 {
                None => write!(f, "    "),
                Some(index) => write!(f, "{:<4}", index + 1),
            }
        }
    }

    let diff = TextDiff::from_lines(old, new);
    for (index, group) in diff.grouped_ops(3).iter().enumerate() {
        if index > 0 {
            eprintln!("{:-^1$}", "-", 80);
        }
        for op in group {
            for change in diff.iter_inline_changes(op) {
                let (sign, sign_style) = match change.tag() {
                    ChangeTag::Delete => ("-", Style::new().red()),
                    ChangeTag::Insert => ("+", Style::new().green()),
                    ChangeTag::Equal => (" ", Style::new().dim()),
                };
                eprint!(
                    "{}{} |{}",
                    Line(change.old_index()),
                    Line(change.new_index()),
                    sign_style.apply_to(sign).bold(),
                );
                for (emphasized, value) in change.iter_strings_lossy() {
                    if emphasized {
                        eprint!("{}", sign_style.apply_to(value).underlined().on_black());
                    } else {
                        eprint!("{}", sign_style.apply_to(value));
                    }
                }
                if change.missing_newline() {
                    eprintln!();
                }
            }
        }
    }
}

fn human_bytes(bytes: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The windowed `read_span` must match miette's whole-file walk exactly, across
    /// every line ending, mid-line and boundary spans, and no trailing newline.
    #[test]
    fn the_windowed_snippet_matches_miettes_own() {
        let bodies = [
            "",
            "x",
            "x <- 1\n",
            "a <- 1\nb <- 2\nc <- 3\nd <- 4\ne <- 5\n",
            "a <- 1\r\nb <- 2\r\nc <- 3\r\nd <- 4\r\n",
            "a <- 1\rb <- 2\rc <- 3\r",
            "mixed <- 1\r\nlone <- 2\rboth <- 3\nlast <- 4",
            "caf\u{e9} <- \"\u{1f600}\"\nnext_line <- 2\n",
            "no_trailing_newline <- 1\nsecond <- 2",
            "\n\n\n\n",
        ];
        let mut compared = 0usize;
        for body in bodies {
            let lines = LineStarts::new(body);
            let named = NamedText {
                name: "probe.R".to_owned(),
                text: body,
                lines: &lines,
            };
            for start in 0..=body.len() {
                if !body.is_char_boundary(start) {
                    continue;
                }
                for length in 0..=4usize {
                    let span = SourceSpan::from((start, length));
                    for context in 0..=2usize {
                        let ours = named.read_span(&span, context, context);
                        let theirs = body.read_span(&span, context, context);
                        match (ours, theirs) {
                            (Ok(ours), Ok(theirs)) => {
                                let case = format!(
                                    "body {body:?} span {start}..+{length} context {context}"
                                );
                                assert_eq!(ours.data(), theirs.data(), "data: {case}");
                                assert_eq!(ours.span(), theirs.span(), "span: {case}");
                                assert_eq!(ours.line(), theirs.line(), "line: {case}");
                                assert_eq!(
                                    ours.line_count(),
                                    theirs.line_count(),
                                    "line count: {case}"
                                );
                                compared += 1;
                            }
                            (Err(_), Err(_)) => compared += 1,
                            (ours, theirs) => panic!(
                                "one side refused {body:?} span {start}..+{length} context \
                                 {context}: ours ok = {}, miette ok = {}",
                                ours.is_ok(),
                                theirs.is_ok()
                            ),
                        }
                    }
                }
            }
        }
        assert!(
            compared > 1_000,
            "expected a real sweep, compared {compared}"
        );
    }

    /// Seeded edits to a small package, each followed by a cached run of the whole project or of
    /// `R/` alone. Invariants are on, so
    /// every run that reuses recorded findings is compared with a fresh run and panics on any
    /// difference. Each sequence is one seed of `for_each_seed`, so `FUZZ_SEED` replays it and
    /// `FUZZ_ITERS` sets how many run; `CACHE_SEED=<seed>` is the same as `FUZZ_SEED=<seed>`.
    #[test]
    fn cached_checks_match_fresh_checks_across_seeded_edits() {
        syntax::testing::enable_invariants();
        if let Some(seed) = env::var("CACHE_SEED")
            .ok()
            .and_then(|seed| seed.parse().ok())
        {
            simulate_cached_checks(seed, 24);
            return;
        }
        syntax::testing::for_each_seed(3, |seed| simulate_cached_checks(seed, 24));
    }

    struct SimulatedFunction {
        name: String,
        parameters: Vec<&'static str>,
        body: Vec<String>,
    }

    struct SimulatedFile {
        /// The `# typing:` mode, since the default of type checking off reports few cross-file
        /// findings.
        mode: &'static str,
        functions: Vec<SimulatedFunction>,
        top_level: Vec<String>,
    }

    fn simulate_cached_checks(seed: u64, steps: usize) {
        let directory = tempfile::tempdir().expect("a temporary project directory");
        let root = fs::canonicalize(directory.path()).expect("a canonical project root");
        fs::create_dir_all(root.join("R")).expect("the R directory");
        fs::create_dir_all(root.join("scripts")).expect("the scripts directory");
        fs::write(
            root.join("ry.toml"),
            "[lint]\nunused-parameter = \"warn\"\n",
        )
        .expect("ry.toml");
        fs::write(
            root.join("DESCRIPTION"),
            "Package: simulated\nVersion: 0.1.0\nImports: stats, utils\n",
        )
        .expect("DESCRIPTION");
        fs::write(
            root.join("NAMESPACE"),
            "export(f0_0)\nimportFrom(stats, median)\nimportFrom(utils, head)\n",
        )
        .expect("NAMESPACE");
        let mut random = syntax::testing::SplitMix64(seed);
        let mut files: Vec<Option<SimulatedFile>> = Vec::new();
        for _ in 0..3 {
            files.push(Some(SimulatedFile {
                mode: "on",
                functions: Vec::new(),
                top_level: Vec::new(),
            }));
        }
        let mut next_name = 0usize;
        for index in 0..files.len() {
            for _ in 0..2 {
                let function = simulated_function(&mut random, index, &mut next_name, &files);
                if let Some(file) = &mut files[index] {
                    file.functions.push(function);
                }
            }
        }
        for step in 0..=steps {
            if step > 0 {
                simulated_edit(&mut random, &mut files, &mut next_name);
            }
            for (index, file) in files.iter().enumerate() {
                // Every fourth file is a script, which the package's folds also reach.
                let directory = if index % 4 == 3 { "scripts" } else { "R" };
                let path = root.join(directory).join(format!("file{index}.R"));
                match file {
                    Some(file) => {
                        fs::write(&path, render_simulated_file(file)).expect("a project file")
                    }
                    None if path.exists() => fs::remove_file(&path).expect("a removed file"),
                    None => {}
                }
            }
            let config = config::Config::discover(&root).expect("the simulated ry.toml");
            // Some runs ask about `R/` alone, as `ry load` does, and leave the scripts
            // unanalysed in the record the next full run plans against.
            let requested = match random.below(3) {
                0 => root.join("R"),
                _ => root.clone(),
            };
            let analysis = analyze_project(
                &root,
                &root,
                config,
                std::slice::from_ref(&requested),
                CacheUse::ReadWrite,
                Purpose::Diagnostics,
            );
            assert!(
                analysis.is_ok(),
                "seed {seed} step {step}: the check failed"
            );
        }
    }

    fn simulated_function(
        random: &mut syntax::testing::SplitMix64,
        file: usize,
        next_name: &mut usize,
        files: &[Option<SimulatedFile>],
    ) -> SimulatedFunction {
        // Some functions are S3 methods of another function, which becomes a generic once its
        // body calls `UseMethod`.
        let generics: Vec<&str> = files
            .iter()
            .flatten()
            .flat_map(|file| file.functions.iter())
            .map(|function| function.name.as_str())
            .filter(|name| !name.contains('.'))
            .collect();
        // An S3 method's unused `verbose` is reported only while its generic calls `UseMethod`.
        let (name, parameters) = match random.below(3) {
            0 if !generics.is_empty() => (
                format!("{}.m{next_name}", generics[random.below(generics.len())]),
                vec!["x", "verbose"],
            ),
            _ => (
                format!("f{file}_{next_name}"),
                match random.below(3) {
                    0 => vec!["x"],
                    1 => vec!["x", "y = 1L"],
                    _ => vec!["x", "y = \"a\"", "z = TRUE"],
                },
            ),
        };
        *next_name += 1;
        let body = (0..1 + random.below(3))
            .map(|_| simulated_statement(random, files))
            .collect();
        SimulatedFunction {
            name,
            parameters,
            body,
        }
    }

    fn simulated_statement(
        random: &mut syntax::testing::SplitMix64,
        files: &[Option<SimulatedFile>],
    ) -> String {
        let names: Vec<&str> = files
            .iter()
            .flatten()
            .flat_map(|file| file.functions.iter().map(|function| function.name.as_str()))
            .collect();
        let callee = match names.is_empty() {
            true => "f0_0",
            false => names[random.below(names.len())],
        };
        match random.below(26) {
            22..=23 => "UseMethod(\"generic\")".to_owned(),
            24 => "#: @type Money0 {double}".to_owned(),
            19 => format!("UseMethod(\"{callee}\")"),
            20 => format!("#: @type Money{} {{double}}", random.below(2)),
            21 => format!("#: Money{}\n  amount <- 1", random.below(2)),
            16 => format!("{callee}(\"a\")"),
            17 => format!("{callee}(1L) + 1L"),
            18 => format!("nchar({callee}(2L))"),
            0 => "x + 1L".to_owned(),
            12 => format!("counter_{} + 1L", random.below(2)),
            13 => format!("assigned_{}", random.below(2)),
            14 => format!("CONSTANT_{} + 1L", random.below(2)),
            15 => format!("new(\"Point{}\", x = 1)", random.below(2)),
            1 => format!("{callee}(x)"),
            2 => format!("{callee}(x, 2L, 3L, 4L)"),
            3 => format!("undefined_{}", random.below(3)),
            4 => "\"text\"".to_owned(),
            5 => format!("{callee}(x) + \"a\""),
            6 => format!("counter_{} <<- x", random.below(2)),
            7 => "library(stats)".to_owned(),
            8 => "median(x)".to_owned(),
            9 => "head(x, 2L)".to_owned(),
            10 => format!("assign(\"assigned_{}\", x)", random.below(2)),
            _ => "paste0(x, \"a\")".to_owned(),
        }
    }

    fn simulated_edit(
        random: &mut syntax::testing::SplitMix64,
        files: &mut Vec<Option<SimulatedFile>>,
        next_name: &mut usize,
    ) {
        let live: Vec<usize> = (0..files.len())
            .filter(|&index| files[index].is_some())
            .collect();
        let index = live[random.below(live.len())];
        match random.below(10) {
            0..=3 => {
                let statement = simulated_statement(random, files);
                let Some(file) = &mut files[index] else {
                    return;
                };
                if file.functions.is_empty() {
                    return;
                }
                let target = random.below(file.functions.len());
                let body = &mut file.functions[target].body;
                match random.below(3) {
                    0 if body.len() > 1 => {
                        body.remove(random.below(body.len()));
                    }
                    1 => {
                        let at = random.below(body.len());
                        body[at] = statement;
                    }
                    _ => body.insert(random.below(body.len() + 1), statement),
                }
            }
            4 => {
                let Some(file) = &mut files[index] else {
                    return;
                };
                if let Some(function) = file.functions.first_mut() {
                    match function.parameters.len() {
                        1 => function.parameters.push("y = 1L"),
                        _ => {
                            function.parameters.pop();
                        }
                    }
                }
            }
            5 => {
                let function = simulated_function(random, index, next_name, files);
                if let Some(file) = &mut files[index] {
                    file.functions.push(function);
                }
            }
            6 => {
                let Some(file) = &mut files[index] else {
                    return;
                };
                if !file.functions.is_empty() {
                    file.functions.remove(random.below(file.functions.len()));
                }
            }
            7 => {
                let line = match random.below(6) {
                    4 => format!("#: @type Money{} {{character}}", random.below(2)),
                    5 => format!(
                        "#: Money{}\nprice_{} <- \"a\"",
                        random.below(2),
                        random.below(2)
                    ),
                    0 => format!(
                        "setClass(\"Point{}\", representation(x = \"numeric\"))",
                        random.below(2)
                    ),
                    // A package no stub describes tolerates every bare read.
                    1 => ["library(utils)", "library(zzqqpkg)"][random.below(2)].to_owned(),
                    2 => format!("CONSTANT_{} <- {}", random.below(2), random.below(3)),
                    _ => format!("f0_0(\"{}\")", random.below(2)),
                };
                if let Some(file) = &mut files[index] {
                    file.top_level.push(line);
                }
            }
            8 => {
                if let Some(file) = &mut files[index] {
                    file.top_level.pop();
                }
            }
            _ => match random.below(2) {
                0 if live.len() > 1 => files[index] = None,
                _ => {
                    let function = simulated_function(random, files.len(), next_name, files);
                    files.push(Some(SimulatedFile {
                        mode: ["on", "off", "strict"][random.below(3)],
                        functions: vec![function],
                        top_level: Vec::new(),
                    }));
                }
            },
        }
    }

    fn render_simulated_file(file: &SimulatedFile) -> String {
        let mut text = format!("# typing: {}\n\n", file.mode);
        for function in &file.functions {
            text.push_str(&format!(
                "{} <- function({}) {{\n",
                function.name,
                function.parameters.join(", ")
            ));
            for statement in &function.body {
                text.push_str(&format!("  {statement}\n"));
            }
            text.push_str("}\n\n");
        }
        for line in &file.top_level {
            text.push_str(line);
            text.push('\n');
        }
        text
    }
}
