//! `ry check`'s on-disk record of the last run's findings, kept in `.ry_cache/` at the project
//! root. A run reuses a file's findings when nothing they can depend on changed, so a repeat
//! check of an unchanged project only reads and hashes its files.
//!
//! A file's findings depend on its own text, on what the project's name-keyed maps read from
//! every file (top-level declarations, and each file's share of the project-wide folds, such as
//! the S3 generics and the type declarations), and on the files whose exports its check reads
//! through interface edges. The record keeps each file's text fingerprint, its *surface*
//! fingerprint (see [`surface`]), and the files its check reached. When every changed file
//! keeps its surface, only the changed files and the files that reached them are checked again;
//! any other change checks everything.
//!
//! A run checks only the files it was asked about, so the record may hold files with no
//! findings recorded: the run analysed them only as far as the requested files' checks reached
//! them. A later run treats such a file as stale. `ry load` relies on this to share the record
//! with `ry check` while checking only `R/`.
//!
//! A run asked only about package files leaves the tests and scripts unanalysed, because they
//! read the package namespace but add nothing to it. Such a file is recorded without a surface,
//! and so is every file of theirs whose text changed, and every file that kind could affect is
//! recorded unchecked. A changed file without a recorded surface therefore cannot invalidate any
//! recorded findings, and a later run computes its surface. For the same reason a run that
//! leaves a file unanalysed does not compare that file's surface when its text changed.

use {
    crate::config::{self, Config},
    rustc_hash::{FxHashMap, FxHasher},
    semantics::{
        SourceFile,
        diagnostics::{Applicability, Diagnostic, Fix, RelatedLocation, Severity},
    },
    serde::{Deserialize, Serialize},
    std::{
        borrow::Cow,
        collections::BTreeSet,
        fmt::Debug,
        fs,
        hash::{DefaultHasher, Hasher},
        io,
        path::{Path, PathBuf},
        sync::{LazyLock, Mutex, PoisonError},
    },
    syntax::{SyntaxKind, SyntaxNode, TextRange},
};

pub const DIRECTORY: &str = ".ry_cache";
const RECORD: &str = "check.json";
/// Bumped whenever the record's layout or its reuse rule changes.
const FORMAT: u32 = 6;

/// Whether a run may read and write the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheUse {
    Off,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint(u64, u64);

/// Two independent 64-bit hashes, so an accidental collision needs both to collide. The record
/// is keyed by the ry binary itself, so neither hash has to be stable across ry releases.
pub struct Fingerprinter {
    fast: FxHasher,
    sip: DefaultHasher,
}

#[derive(Serialize, Deserialize)]
pub struct Record {
    format: u32,
    key: Fingerprint,
    files: Vec<RecordedFile>,
    namespace: Option<Vec<RecordedDiagnostic>>,
    /// The packages the analysed files attach, which every recorded finding was computed under,
    /// because attach calls reach findings across files (`decisions/libr-rcmd.md`, "The strict
    /// load check analyses only the package").
    attached: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct RecordedFile {
    path: PathBuf,
    content: Fingerprint,
    /// `None` for a file the run that wrote the record left unanalysed (see the module docs).
    surface: Option<Fingerprint>,
    /// Positions, in the run's file order, of the files this file's findings depend on.
    dependencies: Vec<u32>,
    /// The NAMESPACE imports the file's code uses, which the NAMESPACE findings depend on.
    tokens: Vec<String>,
    /// The namespaces the recorded text attaches; `None` when no run that saw it analysed it.
    attaches: Option<Vec<String>>,
    /// `None` when the run that wrote the record did not check the file.
    diagnostics: Option<Vec<RecordedDiagnostic>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedDiagnostic {
    start: u32,
    end: u32,
    error: bool,
    code: String,
    message: String,
    related: Vec<RecordedRelated>,
    fix: Option<RecordedFix>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecordedRelated {
    file: u32,
    start: u32,
    end: u32,
    message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecordedFix {
    title: String,
    start: u32,
    end: u32,
    replacement: String,
    safe: bool,
}

/// What a run must compute, decided from the previous record before any analysis.
pub enum Plan {
    /// No usable record: check every file.
    Fresh,
    /// Nothing changed and every file was checked: every file's findings come from the record.
    Replay(Record),
    /// Only the files marked stale are checked; the others' findings come from the record. A
    /// file the recorded run did not check is stale.
    Partial { previous: Record, stale: Vec<bool> },
}

/// One file's part of a new record.
pub struct FileOutcome<'a> {
    pub path: &'a Path,
    pub content: Fingerprint,
    pub surface: Option<Fingerprint>,
    pub dependencies: Vec<u32>,
    pub tokens: Vec<String>,
    pub attaches: Option<Vec<String>>,
    /// `None` for a file this run did not check.
    pub diagnostics: Option<&'a [Diagnostic]>,
}

impl Fingerprinter {
    pub fn new() -> Self {
        Fingerprinter {
            fast: FxHasher::default(),
            sip: DefaultHasher::new(),
        }
    }

    pub fn text(&mut self, text: &str) -> &mut Self {
        self.bytes(text.as_bytes())
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        // The length first, so consecutive parts cannot shift into one another.
        self.fast.write_usize(bytes.len());
        self.sip.write_usize(bytes.len());
        self.fast.write(bytes);
        self.sip.write(bytes);
        self
    }

    pub fn finish(&self) -> Fingerprint {
        Fingerprint(self.fast.finish(), self.sip.finish())
    }
}

impl Default for Fingerprinter {
    fn default() -> Self {
        Self::new()
    }
}

pub fn fingerprint(text: &str) -> Fingerprint {
    Fingerprinter::new().text(text).finish()
}

/// The fingerprint of what other files' checks can read from a file without an interface edge:
/// its text with the body of each top-level function definition left out, and its share of
/// every project-wide fold (`semantics::diagnostics::project_fold_shares`), which covers what a
/// body contributes to them, such as a `UseMethod` call or a type declared inside it. A body
/// that can write or declare something outside its own frame (`<<-`, `assign`, `library`,
/// `setClass` and the like) also stays in.
pub fn surface(text: &str, root: &SyntaxNode, shares: &[String]) -> Fingerprint {
    let mut fingerprinter = Fingerprinter::new();
    for share in shares {
        fingerprinter.text(share);
    }
    fingerprinter.bytes(&[0]);
    let mut cursor = 0;
    for body in root
        .children()
        .filter_map(|statement| function_body(&statement))
    {
        let range = body.text_range();
        let (start, end) = (usize::from(range.start()), usize::from(range.end()));
        let (Some(kept), Some(body)) = (text.get(cursor..start), text.get(start..end)) else {
            continue;
        };
        if reaches_past_its_frame(body) {
            continue;
        }
        fingerprinter.text(kept);
        // A marker, so moving text across a body boundary changes the fingerprint.
        fingerprinter.bytes(&[0]);
        cursor = end;
    }
    if let Some(rest) = text.get(cursor..) {
        fingerprinter.text(rest);
    }
    fingerprinter.finish()
}

/// Whether `root` gets a record: a directory with no `ry.toml` or `DESCRIPTION`, such as one
/// holding a downloaded script, is no project.
pub fn is_project(root: &Path) -> bool {
    config::CONFIG_FILE_NAMES
        .iter()
        .chain(["DESCRIPTION"].iter())
        .any(|name| root.join(name).is_file())
}

/// The fingerprint of everything a run's findings depend on besides the files' text: the ry
/// binary (its [`build_identity`]), the settings, the root, the data files, `NAMESPACE`, `DESCRIPTION`
/// and the project stubs. `ry check` and the language server compute it the same way, so the
/// server trusts a record only when it would have computed the same findings.
pub fn key<'a>(
    build: &str,
    config: &Config,
    root: &Path,
    data_files: &impl Debug,
    namespace: Option<&str>,
    description: Option<&str>,
    stubs: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Fingerprint {
    // The settings name the directory that holds them, which `ry check .` and the server spell
    // differently.
    let mut config = config.clone();
    config.source_directory = config
        .source_directory
        .map(|directory| fs::canonicalize(&directory).unwrap_or(directory));
    let mut fingerprinter = Fingerprinter::new();
    fingerprinter
        .text(env!("CARGO_PKG_VERSION"))
        .text(build)
        .text(&format!("{config:?}"))
        .text(&root.to_string_lossy())
        .text(&format!("{data_files:?}"));
    for source in [namespace, description] {
        match source {
            Some(text) => fingerprinter.bytes(&[1]).text(text),
            None => fingerprinter.bytes(&[0]),
        };
    }
    for (stem, text) in stubs {
        fingerprinter.text(stem).text(text);
    }
    fingerprinter.finish()
}

/// Reads the record a previous run left at `root`. A missing, unreadable or outdated record is
/// no record: the run checks every file and writes a new one.
pub fn load(root: &Path) -> Option<Record> {
    let bytes = fs::read(root.join(DIRECTORY).join(RECORD)).ok()?;
    let record: Record = serde_json::from_slice(&bytes).ok()?;
    (record.format == FORMAT).then_some(record)
}

/// How a run's attached set is computed, which [`plan`] compares with the recorded one.
pub struct Attaching<Files, Of, Changes> {
    /// Whether the run's analysis attaches the file's calls.
    pub files: Files,
    /// The namespaces a file's text attaches, `None` when it cannot tell.
    pub attaches_of: Of,
    /// Whether attaching a namespace can change a finding.
    pub changes_findings: Changes,
}

/// Plans a run against the previous record. A record the plan keeps carries this run's
/// attached set.
pub fn plan(
    previous: Option<Record>,
    key: Fingerprint,
    paths: &[PathBuf],
    contents: &[Fingerprint],
    analysed: impl Fn(usize) -> bool,
    surface_of: impl Fn(usize) -> Fingerprint,
    attaching: Attaching<
        impl Fn(usize) -> bool,
        impl Fn(usize) -> Option<BTreeSet<String>>,
        impl Fn(&str) -> bool,
    >,
) -> Plan {
    let Attaching {
        files: attaching,
        attaches_of,
        changes_findings,
    } = attaching;
    let Some(mut previous) = previous else {
        return Plan::Fresh;
    };
    let same_files = previous.files.len() == paths.len()
        && previous
            .files
            .iter()
            .zip(paths)
            .all(|(recorded, path)| recorded.path == *path);
    if previous.key != key || !same_files {
        return Plan::Fresh;
    }
    let changed: Vec<bool> = previous
        .files
        .iter()
        .zip(contents)
        .map(|(recorded, content)| recorded.content != *content)
        .collect();
    // A run of another kind analyses other files, and their attach calls may differ. The
    // set is the one this run's analysis attaches, which in the server is only the files it
    // loaded, while `analysed` also covers the files whose changes it must notice.
    let mut attached = BTreeSet::new();
    for (index, recorded) in previous.files.iter().enumerate() {
        if !attaching(index) {
            continue;
        }
        match (&recorded.attaches, changed[index]) {
            (Some(attaches), false) => attached.extend(attaches.iter().cloned()),
            _ => match attaches_of(index) {
                Some(attaches) => attached.extend(attaches),
                None => return Plan::Fresh,
            },
        }
    }
    let effective = |set: &mut dyn Iterator<Item = &String>| -> BTreeSet<String> {
        set.filter(|namespace| changes_findings(namespace))
            .cloned()
            .collect()
    };
    if effective(&mut previous.attached.iter()) != effective(&mut attached.iter()) {
        return Plan::Fresh;
    }
    previous.attached = attached.into_iter().collect();
    let unchecked = |index: usize| {
        previous
            .files
            .get(index)
            .is_none_or(|recorded| recorded.diagnostics.is_none())
    };
    if !changed.contains(&true) && !(0..previous.files.len()).any(unchecked) {
        return Plan::Replay(previous);
    }
    for (index, recorded) in previous.files.iter().enumerate() {
        if changed[index]
            && analysed(index)
            && recorded
                .surface
                .is_some_and(|surface| surface != surface_of(index))
        {
            return Plan::Fresh;
        }
    }
    let stale = previous
        .files
        .iter()
        .enumerate()
        .map(|(index, recorded)| {
            changed[index]
                || unchecked(index)
                || recorded
                    .dependencies
                    .iter()
                    .any(|&dependency| changed.get(dependency as usize).copied().unwrap_or(true))
        })
        .collect();
    Plan::Partial { previous, stale }
}

impl Record {
    /// The recorded findings of the file at `index`, against this run's files. `None` for a
    /// file the recorded run did not check, or whose findings cannot be read back.
    pub fn diagnostics(
        &self,
        index: usize,
        file_at: impl Fn(usize) -> Option<SourceFile>,
    ) -> Option<Vec<Diagnostic>> {
        let recorded = self.files.get(index)?;
        recorded
            .diagnostics
            .as_ref()?
            .iter()
            .map(|diagnostic| restore(diagnostic, &file_at))
            .collect()
    }

    /// The recorded files, in the recorded run's order.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(|recorded| recorded.path.as_path())
    }

    pub fn dependencies(&self, index: usize) -> Option<&[u32]> {
        self.files
            .get(index)
            .map(|recorded| recorded.dependencies.as_slice())
    }

    pub fn surface(&self, index: usize) -> Option<Fingerprint> {
        self.files.get(index).and_then(|recorded| recorded.surface)
    }

    pub fn content(&self, index: usize) -> Option<Fingerprint> {
        self.files.get(index).map(|recorded| recorded.content)
    }

    pub fn tokens(&self, index: usize) -> Option<&[String]> {
        self.files
            .get(index)
            .map(|recorded| recorded.tokens.as_slice())
    }

    pub fn attaches(&self, index: usize) -> Option<&[String]> {
        self.files
            .get(index)
            .and_then(|recorded| recorded.attaches.as_deref())
    }

    pub fn attached(&self) -> BTreeSet<String> {
        self.attached.iter().cloned().collect()
    }

    pub fn namespace(
        &self,
        file_at: impl Fn(usize) -> Option<SourceFile>,
    ) -> Option<Option<Vec<Diagnostic>>> {
        match &self.namespace {
            None => Some(None),
            Some(diagnostics) => diagnostics
                .iter()
                .map(|diagnostic| restore(diagnostic, &file_at))
                .collect::<Option<Vec<_>>>()
                .map(Some),
        }
    }
}

/// Builds the record for this run. `None` when a finding cannot be recorded, such as one whose
/// related location lies outside the project's files; the previous record then stays, and the
/// next run plans against it, which is sound because every reuse is decided by content.
pub fn record(
    key: Fingerprint,
    files: &[SourceFile],
    outcomes: Vec<FileOutcome<'_>>,
    namespace: Option<&[Diagnostic]>,
    attached: &BTreeSet<String>,
) -> Option<Record> {
    let positions: FxHashMap<SourceFile, u32> = files
        .iter()
        .enumerate()
        .map(|(index, &file)| (file, index as u32))
        .collect();
    let recorded_files = outcomes
        .into_iter()
        .map(|outcome| {
            let diagnostics = match outcome.diagnostics {
                None => None,
                Some(diagnostics) => Some(
                    diagnostics
                        .iter()
                        .map(|diagnostic| recorded(diagnostic, &positions))
                        .collect::<Option<Vec<_>>>()?,
                ),
            };
            // A finding that points into another file shows that file's text.
            let mut dependencies = outcome.dependencies;
            dependencies.extend(
                diagnostics
                    .iter()
                    .flatten()
                    .flat_map(|diagnostic| diagnostic.related.iter())
                    .map(|related| related.file),
            );
            dependencies.sort_unstable();
            dependencies.dedup();
            let mut tokens = outcome.tokens;
            tokens.sort_unstable();
            Some(RecordedFile {
                path: outcome.path.to_path_buf(),
                content: outcome.content,
                surface: outcome.surface,
                dependencies,
                tokens,
                attaches: outcome.attaches,
                diagnostics,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let namespace = match namespace {
        None => None,
        Some(diagnostics) => Some(
            diagnostics
                .iter()
                .map(|diagnostic| recorded(diagnostic, &positions))
                .collect::<Option<Vec<_>>>()?,
        ),
    };
    Some(Record {
        format: FORMAT,
        key,
        files: recorded_files,
        namespace,
        attached: attached.iter().cloned().collect(),
    })
}

/// Writes the record beside a `.gitignore` that keeps the directory out of version control.
/// The record is written to a temporary file and renamed, so a concurrent run reads either the
/// old record or the new one, never half of one.
pub fn store(root: &Path, record: &Record) -> io::Result<()> {
    let directory = root.join(DIRECTORY);
    fs::create_dir_all(&directory)?;
    let ignore = directory.join(".gitignore");
    if !ignore.exists() {
        fs::write(&ignore, "# Created by ry; safe to delete.\n*\n")?;
    }
    let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
    let partial = directory.join(format!("{RECORD}.{}", std::process::id()));
    fs::write(&partial, bytes)?;
    fs::rename(&partial, directory.join(RECORD))
}

/// A finding as the record stores it, so two runs' findings compare without sharing a database.
pub(crate) fn recorded_form(
    diagnostic: &Diagnostic,
    files: &[SourceFile],
) -> Option<RecordedDiagnostic> {
    let positions: FxHashMap<SourceFile, u32> = files
        .iter()
        .enumerate()
        .map(|(index, &file)| (file, index as u32))
        .collect();
    recorded(diagnostic, &positions)
}

fn recorded(
    diagnostic: &Diagnostic,
    positions: &FxHashMap<SourceFile, u32>,
) -> Option<RecordedDiagnostic> {
    let related = diagnostic
        .related
        .iter()
        .map(|related| {
            Some(RecordedRelated {
                file: *positions.get(&related.file)?,
                start: related.range.start().into(),
                end: related.range.end().into(),
                message: related.message.to_string(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(RecordedDiagnostic {
        start: diagnostic.range.start().into(),
        end: diagnostic.range.end().into(),
        error: diagnostic.severity == Severity::Error,
        code: diagnostic.code.to_owned(),
        message: diagnostic.message.clone(),
        related,
        fix: diagnostic.fix.as_ref().map(|fix| RecordedFix {
            title: fix.title.clone(),
            start: fix.range.start().into(),
            end: fix.range.end().into(),
            replacement: fix.replacement.clone(),
            safe: fix.applicability == Applicability::Safe,
        }),
    })
}

fn restore(
    diagnostic: &RecordedDiagnostic,
    file_at: &impl Fn(usize) -> Option<SourceFile>,
) -> Option<Diagnostic> {
    let range =
        |start: u32, end: u32| (start <= end).then(|| TextRange::new(start.into(), end.into()));
    let related = diagnostic
        .related
        .iter()
        .map(|related| {
            Some(RelatedLocation {
                file: file_at(related.file as usize)?,
                range: range(related.start, related.end)?,
                message: Cow::Owned(related.message.clone()),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let fix = match &diagnostic.fix {
        None => None,
        Some(fix) => Some(Fix {
            title: fix.title.clone(),
            range: range(fix.start, fix.end)?,
            replacement: fix.replacement.clone(),
            applicability: match fix.safe {
                true => Applicability::Safe,
                false => Applicability::Unsafe,
            },
        }),
    };
    Some(Diagnostic {
        range: range(diagnostic.start, diagnostic.end)?,
        severity: match diagnostic.error {
            true => Severity::Error,
            false => Severity::Warning,
        },
        code: static_text(&diagnostic.code),
        message: diagnostic.message.clone(),
        related,
        fix,
    })
}

/// Identifies a ry binary by its bytes, so a record written by another build is never read
/// back, even one with the same size and modification time. Hashing the binary takes a few
/// milliseconds; an unreadable binary gets a fresh identity, so its record is never reused.
pub fn build_identity(executable: &Path) -> String {
    match fs::read(executable) {
        Ok(bytes) => {
            let mut hasher = FxHasher::default();
            hasher.write(&bytes);
            format!("{} {:x}", bytes.len(), hasher.finish())
        }
        Err(_) => format!("unreadable {}", std::process::id()),
    }
}

/// Diagnostic codes are static text in a finding, and a run reads only a few dozen distinct ones
/// back, so each is leaked once and shared.
fn static_text(text: &str) -> &'static str {
    static TEXTS: LazyLock<Mutex<FxHashMap<String, &'static str>>> =
        LazyLock::new(|| Mutex::new(FxHashMap::default()));
    let mut texts = TEXTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(&shared) = texts.get(text) {
        return shared;
    }
    let shared: &'static str = Box::leak(text.to_owned().into_boxed_str());
    texts.insert(text.to_owned(), shared);
    shared
}

/// The body of `name <- function(...) body` (or `=`, or `->`) at the top level.
fn function_body(statement: &SyntaxNode) -> Option<SyntaxNode> {
    if statement.kind() != SyntaxKind::BINARY_EXPR {
        return None;
    }
    let assigns = statement.children_with_tokens().any(|child| {
        matches!(
            child.kind(),
            SyntaxKind::LESS_MINUS | SyntaxKind::EQ | SyntaxKind::MINUS_GREATER
        )
    });
    if !assigns {
        return None;
    }
    let function = statement
        .children()
        .find(|child| child.kind() == SyntaxKind::FUNCTION_DEF)?;
    function
        .children()
        .last()
        .filter(|body| body.kind() != SyntaxKind::PARAMETER_LIST)
}

const DECLARING_CALLS: &[&str] = &[
    "assign",
    "attach",
    "attachNamespace",
    "delayedAssign",
    "library",
    "loadNamespace",
    "makeActiveBinding",
    "R6Class",
    "require",
    "requireNamespace",
    "setClass",
    "setClassUnion",
    "setGeneric",
    "setMethod",
    "setOldClass",
    "setRefClass",
    "setValidity",
    "source",
    "sys.source",
];

/// Read off the text rather than the tokens, so a word inside a string or a comment also counts:
/// a false alarm only keeps the body in the surface.
fn reaches_past_its_frame(body: &str) -> bool {
    if body.contains("<<-") || body.contains("->>") {
        return true;
    }
    body.split(|character: char| {
        !(character.is_alphanumeric() || character == '.' || character == '_')
    })
    .any(|word| DECLARING_CALLS.contains(&word))
}
