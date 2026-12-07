//! ry's command line: the clap model of every subcommand, and how `ry run`, `ry R` and the
//! legacy `ry repl` resolve to one [`Session`] shape, so `main` dispatches on what to run rather
//! than on how it was spelled.

use {
    crate::cli::{MinSeverity, OutputFormat},
    clap::{Args, Parser, Subcommand, ValueEnum},
    std::path::PathBuf,
};

#[derive(Debug, Parser)]
// Clap defaults to the package name, `ry-lang`; the command is `ry`.
#[command(name = "ry", version = env!("RY_VERSION"), after_help = EXPERIMENTAL_FEATURES_HELP)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
    /// Ignored ... here only to please VS Code
    #[arg(long, default_value_t = true, hide = true)]
    pub stdio: bool,
    // Documented only in the root help's trailing section: a clap global cannot be
    // hidden from subcommand help selectively.
    #[arg(long, global = true, hide = true)]
    pub experimental_features: Option<Vec<String>>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Lint and type-check the given files or directories
    ///
    /// Analysis covers the whole project the paths belong to, which is the
    /// directory holding `ry.toml` or `DESCRIPTION`. Cross-file names therefore
    /// resolve the same however the paths are named, and only reporting is
    /// scoped to what was named. The exit status is 0 for no findings, 1 for
    /// findings, and 2 for a usage or IO failure.
    /// Type errors are opt-in via `[check] typing` in `ry.toml`.
    Check {
        /// R files to check
        files: Option<Vec<PathBuf>>,
        /// Diagnostic output format
        #[arg(long, value_enum, default_value = "human")]
        output: OutputFormat,
        /// Only report diagnostics at or above this severity (and only they
        /// affect the exit code)
        #[arg(long, value_enum, default_value = "warning")]
        min_severity: MinSeverity,
        /// Apply the safe fixes in place, then report what remains
        #[arg(long, default_value_t = false)]
        fix: bool,
        /// With `--fix`, also apply fixes that guess what you meant, such as
        /// the nearest spelling of a misspelled name
        #[arg(long, default_value_t = false, requires = "fix")]
        unsafe_fixes: bool,
        /// Write the inferred type of each unannotated top-level function and binding as its
        /// annotation, inline or as a `#:` comment as `[check] inline-annotations` says, then
        /// report what remains
        #[arg(long, default_value_t = false)]
        annotate: bool,
        /// Check every file again instead of reusing the findings recorded in `.ry_cache/`
        /// for files that did not change
        #[arg(long, default_value_t = false)]
        no_cache: bool,
    },
    /// Run the formatter on the given files or directories
    #[command(alias = "format")]
    Fmt {
        /// R files to format
        files: Option<Vec<PathBuf>>,
        /// Exit with error if files would be modified without making changes
        #[arg(long, default_value_t = false)]
        check: bool,
        /// Show diff instead of modifying files; exit with error if changes needed
        #[arg(long, default_value_t = false)]
        diff: bool,
        /// Format only the lines this range touches, in a single file: `LINE`, `START-END`, or
        /// `LINE:COLUMN-LINE:COLUMN`, counting from 1
        #[arg(long, value_name = "RANGE")]
        range: Option<crate::cli::FormatRange>,
        /// Print verbose output
        #[arg(short, long, default_value_t = false)]
        verbose: bool,
    },
    /// Rewrite code written for another library into ry's own equivalents
    #[command(subcommand)]
    Migrate(Migrate),
    /// Run an R script on ry's runtime, or open ry's console without one
    ///
    /// Everything after FILE goes to the script. A top-level error in the script exits 1,
    /// and so does a script strict mode refuses.
    Run {
        #[command(flatten)]
        session: SessionArguments,
        /// Kept for scripts written before `ry R` existed: `gnu-r` runs on GNU R
        #[arg(long, value_enum, hide = true)]
        runtime: Option<Runtime>,
        /// Do not load the package the working directory belongs to into the console
        #[arg(long, conflicts_with = "script")]
        no_load: bool,
        /// Compile the script's typed functions before it starts, instead of each at its
        /// first call
        // `requires` alone does not refuse `--aot -i FILE`: an option that conflicts with a
        // required argument lifts the requirement, so every console option is named here.
        #[arg(
            long,
            requires = "script",
            conflicts_with_all = ["interactive", "keybindings", "no_load"]
        )]
        aot: bool,
        /// Write a summary of where the run spent its time to FILE when it ends. The summary
        /// holds no source code, identifiers or data, so it is safe to share
        #[arg(long, value_name = "FILE")]
        profile_summary: Option<PathBuf>,
    },
    /// Run an R script on GNU R, or open a GNU R console without one
    ///
    /// The console has ry's highlighting and completion, and both the console and scripts
    /// run with inline type annotations erased. Everything after FILE goes to the script.
    #[command(name = "R")]
    R {
        #[command(flatten)]
        session: SessionArguments,
        /// Do not load the package the working directory belongs to into the console
        #[arg(long, conflicts_with = "script")]
        no_load: bool,
    },
    /// The console's earlier name: `ry R`, or with `--runtime ry`, `ry run`
    #[command(hide = true)]
    Repl {
        #[arg(long, value_enum, default_value_t)]
        keybindings: Keybindings,
        /// Execute this R file before the first prompt
        #[arg(long, short)]
        file: Option<PathBuf>,
        #[arg(long)]
        no_load: bool,
        #[arg(long, value_enum)]
        runtime: Option<Runtime>,
    },
    /// Load an R package from source, lazily, and run code against it
    ///
    /// Function definitions, and in strict mode pure constants, are bound lazily, so each is
    /// parsed and evaluated on first use, and other top-level code runs in collation order. The
    /// exit status is 0 when the package loaded and the code ran without a top-level error.
    Load {
        /// The package, or any path inside it
        #[arg(default_value = ".")]
        path: PathBuf,
        /// With `--emit-plan`, plan a full load whatever the state says
        #[arg(long, hide = true, default_value_t = false)]
        full: bool,
        /// `gnu-r` loads on GNU R instead of ry's runtime
        #[arg(long, value_enum, hide = true)]
        runtime: Option<Runtime>,
        /// R code to run after loading (repeatable)
        #[arg(long = "expr", short = 'e')]
        expressions: Vec<String>,
        /// An R file to run after loading
        #[arg(long, short)]
        file: Option<PathBuf>,
        #[command(flatten)]
        startup: StartupArguments,
        /// Write a load plan for a plain R session to this file instead of loading
        #[arg(long, hide = true)]
        emit_plan: Option<PathBuf>,
        /// Where `--emit-plan` keeps what the session has loaded
        #[arg(long, hide = true, requires = "emit_plan")]
        state: Option<PathBuf>,
        /// A file holding the values R gave the conditions of `if` directives in `NAMESPACE`
        #[arg(long, hide = true, requires = "emit_plan")]
        conditions: Option<PathBuf>,
        /// Print R code that defines `load_all()` for a plain R session, then exit
        #[arg(long, default_value_t = false, conflicts_with_all = ["emit_plan", "expressions", "file"])]
        r_entry: bool,
        /// Write a summary of where the load and the code after it spent their time to FILE
        /// when the session ends. The summary holds no source code, identifiers or data, so it
        /// is safe to share
        #[arg(long, value_name = "FILE", conflicts_with_all = ["emit_plan", "r_entry"])]
        profile_summary: Option<PathBuf>,
    },
    /// Run a package's testthat tests against the package loaded from source, lazily
    ///
    /// The package loads as with `ry load`, and the files in `tests/testthat` run as with
    /// `devtools::test()`. The exit status is 0 when every test passed and 1 when one failed.
    /// With `--jobs`, the files run in that many worker processes. With `--watch`, every edit
    /// reloads only what changed and reruns the tests it can affect first, then the rest.
    Test {
        /// The package, or any path inside it
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Run only the test files whose names match this regular expression
        #[arg(long)]
        filter: Option<String>,
        /// Run the test files in N worker processes, or in this process with 1. Without it, a
        /// package whose DESCRIPTION sets `Config/testthat/parallel: true` gets one worker per
        /// core, and any other package runs in this process
        #[arg(long, short = 'j', value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
        jobs: Option<u32>,
        /// A testthat reporter by name, such as `progress`, `summary` or `junit`
        #[arg(long)]
        reporter: Option<String>,
        /// Keep running, and rerun tests after every edit
        #[arg(long, default_value_t = false)]
        watch: bool,
        #[command(flatten)]
        startup: StartupArguments,
        /// `gnu-r` runs on GNU R instead of ry's runtime
        #[arg(long, value_enum, hide = true)]
        runtime: Option<Runtime>,
        /// Write a summary of where the load and the tests spent their time to FILE when the
        /// session ends. The summary holds no source code, identifiers or data, so it is safe to
        /// share
        #[arg(long, value_name = "FILE", conflicts_with = "watch")]
        profile_summary: Option<PathBuf>,
    },
    /// Generate a package's documentation with roxygen2, as `devtools::document()` does
    ///
    /// The package is loaded lazily, as `ry load` does, so roxygen2 reads the code without a
    /// full load. The output files are the ones `devtools::document()` writes.
    Document {
        /// The package, or any path inside it
        #[arg(default_value = ".")]
        path: PathBuf,
        /// A roxygen2 roclet to run, such as `rd` or `namespace` (repeatable; default: the
        /// package's own, which are `collate`, `namespace` and `rd` unless it sets them)
        #[arg(long = "roclet")]
        roclets: Vec<String>,
        #[command(flatten)]
        startup: StartupArguments,
        /// `gnu-r` runs on GNU R instead of ry's runtime
        #[arg(long, value_enum, hide = true)]
        runtime: Option<Runtime>,
    },
    /// Build a package's source tarball, as `devtools::build()` does
    ///
    /// The tarball is the one `R CMD build` makes, run on ry's runtime with the options
    /// `devtools::build()` passes: vignettes are rebuilt, data is not re-saved, and no PDF
    /// manual is made. It is written beside the package directory unless `--output` names
    /// another directory. With `--aot` the package is installed instead, as `ry install` does,
    /// with the machine code of its typed functions compiled ahead of time. With `--aot --exe`
    /// the path is a script, and the output is an executable that runs it with its typed
    /// functions compiled ahead of time.
    Build {
        /// The package, or any path inside it; with `--exe`, the script
        #[arg(default_value = ".")]
        path: PathBuf,
        /// The directory to write the tarball to (default: the package directory's parent);
        /// with `--exe`, the executable to write (default: the script's name without `.R`, in
        /// the current directory)
        #[arg(long, short)]
        output: Option<PathBuf>,
        /// Ship the vignettes as they are instead of rebuilding them
        #[arg(long, default_value_t = false, conflicts_with = "aot")]
        no_vignettes: bool,
        /// Write the package's R code as plain R that GNU R and its tools read, with each
        /// statement's inline annotations moved into `#:` comments above it
        #[arg(long, default_value_t = false, conflicts_with = "aot")]
        plain_r: bool,
        /// Install the package with its typed functions compiled ahead of time into its typed
        /// code file, as `ry install` does
        #[arg(long, default_value_t = false)]
        aot: bool,
        /// With `--aot`, build an executable that runs the script `path` names
        #[arg(
            long,
            default_value_t = false,
            requires = "aot",
            conflicts_with = "library"
        )]
        exe: bool,
        /// The library to install into with `--aot`
        #[arg(long, short, requires = "aot")]
        library: Option<PathBuf>,
        /// `gnu-r` builds with GNU R instead of ry's runtime
        #[arg(long, value_enum, hide = true)]
        runtime: Option<Runtime>,
    },
    /// Install a package from source, as `devtools::install()` does
    ///
    /// The package is built into a tarball, as `ry build --no-vignettes` does, and installed
    /// from it with ry's `R CMD INSTALL`, into the first library of `.libPaths()` unless
    /// `--library` names another. The package's dependencies must already be installed.
    Install {
        /// The package, or any path inside it
        #[arg(default_value = ".")]
        path: PathBuf,
        /// The library to install into
        #[arg(long, short)]
        library: Option<PathBuf>,
        /// Train the package's compiled code image on `tests`, `examples` or a script before
        /// writing it, so that code that ran hot starts optimized in every session
        #[arg(long, value_name = "WORKLOAD")]
        train: Option<String>,
        /// `gnu-r` installs with GNU R instead of ry's runtime
        #[arg(long, value_enum, hide = true)]
        runtime: Option<Runtime>,
    },
    /// Run a debugger for editors: the Debug Adapter Protocol on stdin and stdout
    ///
    /// The client launches an R script, which runs on ry's runtime with breakpoints,
    /// stepping, the call stack and frame variables; `browser()` stops there too. The exit
    /// status is the script's.
    DebugAdapter,
    /// Run the language server
    #[command(alias = "lsp")]
    Server {
        /// Ignored ... here only to please VS Code
        #[arg(long, default_value_t = true, hide = true)]
        stdio: bool,
        /// Enable verbose logging (ignored for now)
        #[arg(short, long, default_value_t = false, hide = true)]
        verbose: bool,
        /// Surface internal analysis facts in hover debug sections. This is a
        /// developer aid for working on ry itself. Setting `RY_DEBUG=1` in the
        /// environment turns on the same thing.
        #[arg(long, default_value_t = false)]
        debug: bool,
    },
    /// Debugging and development commands
    #[command(subcommand)]
    Debug(Debug),
}

/// What `ry run` and `ry R` share. Options come before FILE, because everything after it
/// belongs to the script, as with `Rscript`.
#[derive(Debug, Args)]
pub struct SessionArguments {
    /// The R script to run, then the arguments it reads with `commandArgs(trailingOnly =
    /// TRUE)`; without a script, the console opens
    // One positional for both: clap stops reading options only once a trailing positional has
    // its first value, so a separate FILE would let `script.R --help` print ry's help.
    #[arg(trailing_var_arg = true, value_name = "FILE] [ARGS")]
    pub script: Vec<String>,
    /// Run FILE, then open the console instead of exiting
    #[arg(short, long, value_name = "FILE", conflicts_with = "script")]
    pub interactive: Option<PathBuf>,
    /// Editing keybindings for the console
    #[arg(long, value_enum, default_value_t, conflicts_with = "script")]
    pub keybindings: Keybindings,
    #[command(flatten)]
    pub startup: StartupArguments,
}

/// How a session starts, for every command that starts one.
#[derive(Debug, Args)]
pub struct StartupArguments {
    /// Start without the user profile (`R_PROFILE_USER`, else `./.Rprofile`, else
    /// `~/.Rprofile`), which a session otherwise runs once base R has loaded, as Rscript does
    #[arg(long, visible_alias = "vanilla")]
    pub no_init_file: bool,
}

#[derive(Debug, Subcommand)]
pub enum Migrate {
    /// Rewrite data.table code as DataFrame code
    ///
    /// Each form with an exact DataFrame equivalent is rewritten, the same rewrites the editor
    /// offers as code actions, and everything else is left as it is. Without `--write`, the
    /// changes are printed as a diff.
    DataTable {
        /// R files or directories to rewrite
        files: Option<Vec<PathBuf>>,
        /// Write the rewritten files in place instead of printing a diff
        #[arg(long, default_value_t = false)]
        write: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum Debug {
    /// Print the syntax tree for the given file
    Ast { path: PathBuf },
    /// Analyze a workspace and report where time and memory go
    AnalysisStats { path: Option<PathBuf> },
    /// Rewrite the given R files in place as the plain R program they mean, with every inline
    /// annotation removed
    Erase { paths: Vec<PathBuf> },
    /// Print the type the checker gives the name or expression at a position, as the editor's
    /// hover shows it
    Type {
        /// `FILE:LINE:COLUMN`, with the line and the column (in characters) counted from 1
        position: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Runtime {
    /// GNU R, loaded from its installation
    #[value(name = "gnu-r")]
    GnuR,
    /// ry's own interpreter
    Ry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Keybindings {
    #[default]
    Emacs,
    Vi,
}

/// What `ry run`, `ry R` and `ry repl` were asked to do, whatever the spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub runtime: Runtime,
    pub mode: Mode,
    /// Run the user profile once base R has loaded.
    pub user_profile: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Run the script and exit with its status.
    Script {
        file: PathBuf,
        arguments: Vec<String>,
        /// Compile the script's typed functions before it starts (`ry run --aot`).
        ahead: bool,
    },
    /// Open the console, after running `file` when there is one.
    Console {
        file: Option<PathBuf>,
        keybindings: Keybindings,
        /// Load the package the working directory belongs to; only GNU R's console can yet.
        load_package: bool,
    },
}

impl Command {
    /// The session a running command asks for, or `None` for the commands that only read
    /// source. `runtime_variable` is the value of `RY_RUNTIME`, which a `--runtime` flag
    /// overrides and `ry R` ignores.
    pub fn session(&self, runtime_variable: Option<&str>) -> Option<Session> {
        let session = match self {
            Command::Run {
                session,
                runtime,
                no_load,
                aot,
                ..
            } => Session {
                runtime: resolve_runtime(*runtime, runtime_variable, Runtime::Ry),
                mode: session_mode(session, !no_load, *aot),
                user_profile: !session.startup.no_init_file,
            },
            Command::R { session, no_load } => Session {
                runtime: Runtime::GnuR,
                mode: session_mode(session, !no_load, false),
                user_profile: !session.startup.no_init_file,
            },
            Command::Repl {
                keybindings,
                file,
                no_load,
                runtime,
            } => Session {
                runtime: resolve_runtime(*runtime, runtime_variable, Runtime::GnuR),
                mode: Mode::Console {
                    file: file.clone(),
                    keybindings: *keybindings,
                    load_package: !no_load,
                },
                user_profile: true,
            },
            _ => return None,
        };
        Some(session)
    }

    /// The runtime a command loads into its own process, or `None` for one that loads none.
    /// `ry test` and `ry document` are absent: they start R's own front end.
    pub fn embedded_runtime(&self, runtime_variable: Option<&str>) -> Option<Runtime> {
        match self {
            Command::Load { runtime, .. } => {
                Some(resolve_runtime(*runtime, runtime_variable, Runtime::Ry))
            }
            _ => self
                .session(runtime_variable)
                .map(|session| session.runtime),
        }
    }
}

/// The flag wins, then `RY_RUNTIME`, then the command's default. An unknown `RY_RUNTIME`
/// value is ignored, as an unset one is.
pub fn resolve_runtime(
    flag: Option<Runtime>,
    runtime_variable: Option<&str>,
    default: Runtime,
) -> Runtime {
    flag.or(match runtime_variable {
        Some("ry") => Some(Runtime::Ry),
        Some("gnu-r") => Some(Runtime::GnuR),
        _ => None,
    })
    .unwrap_or(default)
}

fn session_mode(session: &SessionArguments, load_package: bool, ahead: bool) -> Mode {
    match session.script.split_first() {
        Some((file, arguments)) => Mode::Script {
            file: PathBuf::from(file),
            arguments: arguments.to_vec(),
            ahead,
        },
        None => Mode::Console {
            file: session.interactive.clone(),
            keybindings: session.keybindings,
            load_package,
        },
    }
}

const EXPERIMENTAL_FEATURES_HELP: &str = "Global options:
      --experimental-features <FEATURES>
          Enable experimental features (space-separated, or \"all\" for every one).
          No feature is experimental right now. A name is ignored with a warning.";
