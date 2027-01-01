//! ry's R home and `R CMD`: package installation, `R CMD SHLIB` and `R CMD config` in Rust,
//! and the `R` and `Rscript` command lines, which run R code on ry's interpreter.
//!
//! A package is installed the way GNU R's `R CMD INSTALL` installs one, in two halves. The
//! build half is Rust: the package's `configure` script runs with `R_HOME` pointing at ry's R
//! home, and its `src/` directory is compiled by `make` with the package's `Makevars`, the R
//! home's `etc/Makeconf` and `share/make/shlib.mk`, against ry's headers and ry's `libR`. The
//! R-level half (`install.R`) runs on ry's interpreter and calls the `tools` functions GNU R's
//! installer calls, so the installation has GNU R's layout: `Meta/`, a lazy-load database of
//! the package's R code, lazy data, and the help database and indices. Nothing at install time
//! runs a GNU R process.
//!
//! The R home is assembled by [`assemble`]. Base R's packages, `share/` and `etc/` files are
//! linked from a base R tree: the one ry builds from GNU R's pinned source release ([`base`]),
//! or a GNU R installation that `R_HOME` names. `include/`, `lib/libR.so`, `etc/Makeconf` and
//! the `bin/` front ends are ry's own.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fmt,
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
};

/// ry implements the API that data.table guards on its revision (`R_mapAttrib`, the resizable
/// vectors) whatever base R it runs, so it reports at least this revision, as the interpreter
/// does (`interp::system::MINIMUM_SVN_REVISION`).
pub const MINIMUM_SVN_REVISION: u32 = 89194;

/// The version of the binary interface that ry's headers (`crates/libr/include`) give compiled
/// code: what their inline functions and macros read and write without calling into libR. An
/// installation records it as `RyAbi:`, and `dyn.load` refuses a package ry compiled under another
/// version (`stale_native_build`), because its code may skip what libR now does on its behalf.
/// Bump it whenever a header change makes code compiled against the old headers unsafe to run.
///
/// 1: `DATAPTR_RO` and `STRING_PTR_RO` call into libR, which keeps the collector's write barrier
/// for writes through the pointer; ry 0.4.5 and earlier inlined them and recorded no `RyAbi:`.
pub const NATIVE_ABI: u32 = 1;

/// The R-level half of an installation, run on ry's interpreter.
const INSTALL_DRIVER: &str = include_str!("install.R");
const CODE_IMAGE_DRIVER: &str = include_str!("code-image.R");

/// ry's C headers, `crates/libr/include` as built, by path relative to `include/`.
mod headers {
    include!(concat!(env!("OUT_DIR"), "/headers.rs"));
}

pub mod base;
pub mod front_end;
pub mod images;
mod makeconf;

use makeconf::{expand_make, make_assignments};

#[derive(Debug)]
pub enum Error {
    Io(PathBuf, io::Error),
    Command(String, String),
    Package(String),
    Usage(String),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(path, error) => write!(formatter, "{}: {error}", path.display()),
            Error::Command(command, output) => write!(formatter, "{command} failed:\n{output}"),
            Error::Package(message) => write!(formatter, "ERROR: {message}"),
            Error::Usage(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> Error + '_ {
    move |error| Error::Io(path.to_path_buf(), error)
}

/// The file name of ry's libR in an R home's `lib/`: the name compiled packages link against.
pub const LIBR_FILE: &str = if cfg!(target_os = "macos") {
    "libR.dylib"
} else if cfg!(windows) {
    "R.dll"
} else {
    "libR.so"
};

/// Where ry's libR sits in an R home: `lib/` on Unix, and `bin/x64/` on Windows, where GNU R
/// keeps `R.dll` beside the import library packages link against.
pub fn libr_path(home: &Path) -> PathBuf {
    if cfg!(windows) {
        home.join("bin").join("x64").join(LIBR_FILE)
    } else {
        home.join("lib").join(LIBR_FILE)
    }
}

/// GNU R's reference BLAS and LAPACK, which `tools/base-r/lapack.sh` builds beside the runtime on
/// Linux and an R home keeps in `lib/`.
const REFERENCE_LINEAR_ALGEBRA: [&str; 2] = ["libRblas.so", "libRlapack.so"];

/// The operating system an R home builds packages for. It fixes the conventions GNU R follows
/// there: the shared-object suffix, the architecture directory under `libs/`, and which
/// platform-specific `Makevars`, `Makefile` and `configure` files take precedence over a
/// package's portable ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOs,
    Windows,
}

impl Platform {
    pub const HOST: Platform = if cfg!(windows) {
        Platform::Windows
    } else if cfg!(target_os = "macos") {
        Platform::MacOs
    } else {
        Platform::Linux
    };

    /// The platform an R home was assembled for, read back from its `etc/Makeconf`, so the
    /// home stays the one source of truth for how its packages are built.
    pub fn of_home(home: &Path) -> Result<Platform> {
        let path = home.join("etc/Makeconf");
        let variables = make_assignments(
            &fs::read_to_string(&path).map_err(io_error(&path))?,
            &home.display().to_string(),
            &mut |path| fs::read_to_string(path).ok(),
        );
        let get = |name: &str| {
            expand_make(variables.get(name).map_or("", String::as_str), &variables)
                .trim()
                .to_owned()
        };
        Ok(
            match (get("SHLIB_EXT").as_str(), get("DYLIB_EXT").as_str()) {
                (".dll", _) => Platform::Windows,
                (_, ".dylib") => Platform::MacOs,
                _ => Platform::Linux,
            },
        )
    }

    /// The suffix of a package's shared object. macOS uses `.so` too, as GNU R does there.
    pub fn shlib_ext(self) -> &'static str {
        match self {
            Platform::Windows => ".dll",
            Platform::Linux | Platform::MacOs => ".so",
        }
    }

    /// `R_ARCH`: GNU R's Windows build installs a package's libraries under `libs/x64`.
    pub fn arch(self) -> &'static str {
        match self {
            Platform::Windows => "/x64",
            Platform::Linux | Platform::MacOs => "",
        }
    }

    /// The candidates for a build file, most specific first: on Windows `Makevars.ucrt`, then
    /// `Makevars.win`, then `Makevars`. `configure` and `Makefile` have no portable fallback
    /// there, because GNU R does not expect a Unix configure script or Makefile to run on
    /// Windows.
    fn build_files(self, base: &str) -> Vec<String> {
        match self {
            Platform::Windows if matches!(base, "configure" | "Makefile") => {
                vec![format!("{base}.ucrt"), format!("{base}.win")]
            }
            Platform::Windows => vec![
                format!("{base}.ucrt"),
                format!("{base}.win"),
                base.to_owned(),
            ],
            Platform::Linux | Platform::MacOs => vec![base.to_owned()],
        }
    }

    /// The first of a package's build files `directory` holds.
    fn build_file(self, directory: &Path, base: &str) -> Option<PathBuf> {
        self.build_files(base)
            .into_iter()
            .map(|name| directory.join(name))
            .find(|path| path.is_file())
    }
}

/// The toolchain an R home is configured with.
#[derive(Clone, Debug)]
pub struct Toolchain {
    pub cc: String,
    pub cxx: String,
    pub fc: String,
    pub blas_libs: String,
    pub lapack_libs: String,
    pub flibs: String,
    pub cppflags: String,
    pub ldflags: String,
    /// The compiler flag that enables OpenMP, or empty where the compiler has none (Apple's
    /// clang), in which case packages build single-threaded as they do under CRAN's R.
    pub openmp: String,
}

impl Default for Toolchain {
    /// The GNU toolchain with the system's reference BLAS and LAPACK, which is what GNU R's
    /// Linux builds and the package binaries of the corpus link against. On macOS it is Apple's
    /// clang with the Accelerate framework's BLAS and LAPACK, which every Mac has, and no Fortran
    /// runtime: CRAN's gfortran and Homebrew's keep `libgfortran` off the linker's default path,
    /// so a bare `-lgfortran` in `FLIBS` fails every package that links `$(FLIBS)` after LAPACK,
    /// Fortran code or not (Matrix does). On Windows it is [`Toolchain::rtools`].
    fn default() -> Toolchain {
        if cfg!(windows) {
            return Toolchain::rtools();
        }
        if cfg!(target_os = "macos") {
            return Toolchain {
                cc: "clang".into(),
                cxx: "clang++".into(),
                fc: "gfortran".into(),
                blas_libs: "-framework Accelerate".into(),
                lapack_libs: "-framework Accelerate".into(),
                flibs: "-lm".into(),
                cppflags: String::new(),
                ldflags: String::new(),
                openmp: String::new(),
            };
        }
        Toolchain {
            cc: "gcc".into(),
            cxx: "g++".into(),
            fc: "gfortran".into(),
            blas_libs: "-lblas".into(),
            lapack_libs: "-llapack".into(),
            flibs: "-lgfortran -lm -lquadmath".into(),
            cppflags: String::new(),
            ldflags: String::new(),
            openmp: "-fopenmp".into(),
        }
    }
}

impl Toolchain {
    /// Rtools, the toolchain CRAN builds Windows packages with and GNU R's Windows installer
    /// expects: its UCRT GCC on `PATH`, and the BLAS and LAPACK DLLs of the R installation.
    pub fn rtools() -> Toolchain {
        Toolchain {
            cc: "gcc".into(),
            cxx: "g++".into(),
            fc: "gfortran".into(),
            blas_libs: r#"-L"$(R_HOME)/bin/x64" -lRblas"#.into(),
            lapack_libs: r#"-L"$(R_HOME)/bin/x64" -lRlapack"#.into(),
            flibs: "-lgfortran -lquadmath".into(),
            cppflags: String::new(),
            ldflags: String::new(),
            openmp: "-fopenmp".into(),
        }
    }

    /// The toolchain for building packages on this platform against the base R at `base`. ry's
    /// own base tree has no `etc/Makeconf` and gets [`Toolchain::default`]. Beside a GNU R
    /// installation, on macOS it is the one GNU R's own `etc/Makeconf` names, because the compilers and
    /// libraries vary by installer: CRAN's R uses Apple's clang, the gfortran in `/opt/gfortran`
    /// and its own `libRblas`, Homebrew's uses Homebrew's gcc and OpenBLAS, and neither has a
    /// usable default. On Linux it is [`Toolchain::default`] linking the BLAS and LAPACK that
    /// `Makeconf` names (see [`Toolchain::with_makeconf_libraries`]). On Windows it is Rtools.
    pub fn for_base(base: &Path) -> Result<Toolchain> {
        if cfg!(windows) {
            return Ok(Toolchain::default());
        }
        let path = base.join("etc").join("Makeconf");
        if !path.exists() {
            return Ok(Toolchain::default());
        }
        let text = fs::read_to_string(&path).map_err(io_error(&path))?;
        Ok(if cfg!(target_os = "macos") {
            Toolchain::from_makeconf(&text, base)
        } else {
            Toolchain::default().with_makeconf_libraries(&text, base)
        })
    }

    /// This toolchain linking the BLAS and LAPACK that GNU R's `Makeconf` names, where it names
    /// one. A distribution's R names the bare `-lblas` and `-llapack` the default has, but an R
    /// on a system without a global library path records where they are (nixpkgs writes
    /// `-L/nix/store/...-blas-3/lib -lblas`), and the linker finds them nowhere else. An empty
    /// `LAPACK_LIBS` beside a set `BLAS_LIBS` is kept: GNU R then takes LAPACK from the BLAS,
    /// which packages link after `$(LAPACK_LIBS)` anyway.
    pub fn with_makeconf_libraries(self, text: &str, base: &Path) -> Toolchain {
        let variables = make_assignments(text, &base.display().to_string(), &mut |path| {
            fs::read_to_string(path).ok()
        });
        let get = |name: &str| {
            expand_make(variables.get(name).map_or("", String::as_str), &variables)
                .trim()
                .to_owned()
        };
        let blas_libs = get("BLAS_LIBS");
        if blas_libs.is_empty() {
            return self;
        }
        Toolchain {
            blas_libs,
            lapack_libs: get("LAPACK_LIBS"),
            ..self
        }
    }

    /// Reads a toolchain from the text of GNU R's `Makeconf`, expanding `$(VAR)` references
    /// against the file's own assignments and `R_HOME` against `base`, since ry's home
    /// does not hold GNU R's BLAS or LAPACK.
    pub fn from_makeconf(text: &str, base: &Path) -> Toolchain {
        let variables = make_assignments(text, &base.display().to_string(), &mut |path| {
            fs::read_to_string(path).ok()
        });
        let get = |name: &str| {
            expand_make(variables.get(name).map_or("", String::as_str), &variables)
                .trim()
                .to_owned()
        };
        let defaults = Toolchain::default();
        let or = |value: String, fallback: &str| match value.is_empty() {
            true => fallback.to_owned(),
            false => value,
        };
        // `CXX17` is the bare compiler; `CXX` may already carry a `-std` flag.
        let cxx = match get("CXX17") {
            value if value.is_empty() => get("CXX"),
            value => value,
        };
        Toolchain {
            cc: or(get("CC"), "clang"),
            cxx: or(cxx, "clang++"),
            fc: or(get("FC"), &defaults.fc),
            blas_libs: or(get("BLAS_LIBS"), "-framework Accelerate"),
            lapack_libs: or(get("LAPACK_LIBS"), "-framework Accelerate"),
            flibs: get("FLIBS"),
            cppflags: get("CPPFLAGS"),
            ldflags: get("LDFLAGS"),
            openmp: get("SHLIB_OPENMP_CFLAGS"),
        }
    }
}

/// Where the pieces of an R home come from.
pub struct HomeSources<'a> {
    /// ry's headers (`crates/libr/include`).
    pub include: &'a Path,
    /// ry's built `libR.so`, which holds the interpreter.
    pub libr: &'a Path,
    /// The front end that `bin/R` and `bin/Rscript` run: `ry-rcmd`, or `ry` itself.
    pub rcmd: &'a Path,
    /// The base R tree whose base packages, `share/` and `etc/` files the home links to: ry's
    /// own ([`base::build`]) or a GNU R installation.
    pub base: &'a Path,
    pub toolchain: Toolchain,
}

/// The front ends ry answers itself; every other `bin/` script of GNU R (`build`, `check`,
/// `Rdconv`, `REMOVE` and the rest) is linked, and runs R code through ry's `bin/R`.
const OWN_SCRIPTS: &[&str] = &["R", "Rscript", "Rcmd", "INSTALL", "SHLIB", "config", "exec"];

/// Creates ry's R home at `root`: `include/`, `lib/libR.so` (`libR.dylib`), `etc/Makeconf`,
/// `share/make/shlib.mk` and the `bin/` front ends, with base R's packages in `library/` and
/// the rest of `share/`, `etc/` and `bin/` linked from GNU R.
pub fn assemble(root: &Path, sources: &HomeSources<'_>) -> Result<()> {
    assemble_as(root, root, sources)
}

/// [`assemble`] into `root` a home whose scripts and `Makeconf` name it `home`, where it will be
/// moved.
fn assemble_as(root: &Path, home: &Path, sources: &HomeSources<'_>) -> Result<()> {
    for directory in ["bin", "etc", "lib", "share/make", "library"] {
        let path = root.join(directory);
        fs::create_dir_all(&path).map_err(io_error(&path))?;
    }
    copy_tree(sources.include, &root.join("include"))?;
    let base_description = sources.base.join("library/base/DESCRIPTION");
    let version = BaseVersion::read(&base_description)?;
    // The headers present the version of the base R the interpreter runs, as `R.version` does,
    // so a package's C code and its R code take the same version branches.
    write(&root.join("include/Rversion.h"), &version.header())?;
    let libr = libr_path(root);
    if let Some(parent) = libr.parent() {
        fs::create_dir_all(parent).map_err(io_error(parent))?;
    }
    // Replacing rather than overwriting keeps a running session's mapping of the old file valid.
    // A hard link costs no space, and a rebuild writes a new file rather than into this one.
    remove_file_if_present(&libr)?;
    if fs::hard_link(sources.libr, &libr).is_err() {
        fs::copy(sources.libr, &libr).map_err(io_error(&libr))?;
    }
    // GNU R's reference BLAS and LAPACK, built beside the runtime (`tools/base-r/lapack.sh`), are
    // where linear algebra falls back to when the system has neither, as in GNU R's own home.
    for name in REFERENCE_LINEAR_ALGEBRA {
        let built = sources.libr.with_file_name(name);
        if cfg!(windows) || !built.is_file() {
            continue;
        }
        let installed = root.join("lib").join(name);
        remove_file_if_present(&installed)?;
        if fs::hard_link(&built, &installed).is_err() {
            fs::copy(&built, &installed).map_err(io_error(&installed))?;
        }
    }
    // A Windows linker resolves `-lR` through the import library the build wrote next to R.dll.
    let import_library = sources.libr.with_file_name("libR.dll.a");
    if cfg!(windows) && import_library.exists() {
        let installed = root.join("bin/x64/libR.dll.a");
        fs::copy(&import_library, &installed).map_err(io_error(&installed))?;
    }
    let toolchain = versioned_linear_algebra(&sources.toolchain);
    write(
        &root.join("etc/Makeconf"),
        &makeconf(home, &toolchain, Platform::HOST),
    )?;
    write(&root.join("share/make/shlib.mk"), SHLIB_MK)?;
    // The interpreter registers an `ry` namespace with no path, so `packageDescription("ry")`
    // searches the library, and `sessionInfo()` fails on a loaded namespace it cannot describe.
    // The version is the one the namespace's `spec` gives (`namespace_source` in `crates/interp/src/standard_library.rs`).
    let ry_package = root.join("library/ry");
    fs::create_dir_all(&ry_package).map_err(io_error(&ry_package))?;
    write(
        &ry_package.join("DESCRIPTION"),
        "Package: ry\nVersion: 0.0.0\nPriority: base\nTitle: The ry Runtime and Standard Library\n\
         Description: Built into ry's interpreter.\nLicense: GPL (>= 2)\n",
    )?;

    let gnu = sources.base;
    let gnu_share = wrapper_directory(gnu, "R_SHARE_DIR").unwrap_or_else(|| gnu.join("share"));
    let gnu_doc = wrapper_directory(gnu, "R_DOC_DIR").unwrap_or_else(|| gnu.join("doc"));
    let base_library = gnu.join("library");
    for entry in read_directory(&base_library)? {
        // A package ry installed into its own library wins over GNU R's copy.
        let target = root
            .join("library")
            .join(entry.file_name().unwrap_or_default());
        if !target.exists() || target.is_symlink() {
            link(&entry, &target)?;
        }
    }
    refresh_start_image(sources.base, sources.rcmd, sources.libr)?;
    for entry in read_directory(&gnu_share)? {
        let name = entry.file_name().unwrap_or_default();
        if name == "make" {
            for file in read_directory(&entry)? {
                if file.file_name().is_some_and(|file| file != "shlib.mk") {
                    link(
                        &file,
                        &root
                            .join("share/make")
                            .join(file.file_name().unwrap_or_default()),
                    )?;
                }
            }
        } else {
            link(&entry, &root.join("share").join(name))?;
        }
    }
    if gnu_doc.exists() {
        link(&gnu_doc, &root.join("doc"))?;
    }
    for entry in read_directory(&gnu.join("etc"))? {
        let name = entry.file_name().unwrap_or_default();
        if name != "Makeconf" && name != "ldpaths" {
            link(&entry, &root.join("etc").join(name))?;
        }
    }
    if cfg!(windows) {
        return assemble_windows_front_ends(root, sources, gnu);
    }
    for entry in read_directory(&gnu.join("bin"))? {
        let name = entry.file_name().unwrap_or_default();
        if !OWN_SCRIPTS.iter().any(|own| name == *own) && entry.is_file() {
            link(&entry, &root.join("bin").join(name))?;
        }
    }

    // The scripts run the front end through a link named `ry-rcmd`, which is how a multi-call
    // `ry` knows to act as the front end (`front_end::invoked_as_front_end`).
    let front_end = root.join("bin/exec/ry-rcmd");
    fs::create_dir_all(root.join("bin/exec")).map_err(io_error(&root.join("bin/exec")))?;
    link(sources.rcmd, &front_end)?;
    let rcmd = format!("{}/bin/exec/ry-rcmd", home.display());
    let home = home.display();
    let r_version = &version.version;
    let gnu_doc = gnu_doc.display();
    // `R_SHARE_DIR`, `R_INCLUDE_DIR` and `R_DOC_DIR` stay plain `NAME='value'` lines: the
    // interpreter reads them back from this script, as it does from GNU R's.
    write_script(
        &root.join("bin/R"),
        &format!(
            r#"#!/bin/sh
# ry's R front end. R CMD INSTALL, SHLIB and config are ry's; other R CMD commands are GNU R's
# scripts, which run R code through this front end on ry's interpreter.
R_HOME='{home}'
export R_HOME
R_SHARE_DIR='{home}/share'
export R_SHARE_DIR
R_INCLUDE_DIR='{home}/include'
export R_INCLUDE_DIR
R_DOC_DIR='{gnu_doc}'
export R_DOC_DIR
# As GNU R's script does, options before CMD or RHOME are read and dropped, up to --args, and
# those that turn off start-up files export it, so every R process the command starts obeys them.
skipped=0
value=
for argument in "$@"; do
    if [ -n "$value" ]; then
        value=
    else
        case "$argument" in
        --args)
            break
            ;;
        RHOME)
            echo "$R_HOME"
            exit 0
            ;;
        CMD)
            shift $((skipped + 1))
            exec "$R_HOME/bin/Rcmd" "$@"
            ;;
        -e | -f | -g | --gui | -d | --debugger | --arch)
            value=yes
            ;;
        --no-environ)
            R_ENVIRON='' R_ENVIRON_USER=''
            export R_ENVIRON R_ENVIRON_USER
            ;;
        --no-site-file)
            R_PROFILE=''
            export R_PROFILE
            ;;
        --no-init-file)
            R_PROFILE_USER=''
            export R_PROFILE_USER
            ;;
        --vanilla)
            R_ENVIRON='' R_ENVIRON_USER='' R_PROFILE='' R_PROFILE_USER=''
            export R_ENVIRON R_ENVIRON_USER R_PROFILE R_PROFILE_USER
            ;;
        esac
    fi
    skipped=$((skipped + 1))
done
exec '{rcmd}' R "$@"
"#
        ),
    )?;
    write_script(
        &root.join("bin/Rcmd"),
        &format!(
            r#"#!/bin/sh
# R CMD: ry answers INSTALL, SHLIB and config; any other command is the script of that name in
# bin/, or a program on PATH, run with R's environment.
test $# -eq 0 && exec "$R_HOME/bin/R" --help
R_CMD="$R_HOME/bin/Rcmd"
R_VERSION={r_version}
R_OSTYPE=unix
TEXINPUTS=".:${{TEXINPUTS:+$TEXINPUTS:}}$R_SHARE_DIR/texmf/tex/latex:"
BIBINPUTS=".:${{BIBINPUTS:+$BIBINPUTS:}}$R_SHARE_DIR/texmf/bibtex/bib:"
BSTINPUTS=".:${{BSTINPUTS:+$BSTINPUTS:}}$R_SHARE_DIR/texmf/bibtex/bst:"
export R_CMD R_VERSION R_OSTYPE TEXINPUTS BIBINPUTS BSTINPUTS
if test -f "$R_HOME/etc/Renviron"; then
    . "$R_HOME/etc/Renviron"
    export `sed 's/^ *#.*//; s/^\([^=]*\)=.*/\1/' "$R_HOME/etc/Renviron"`
fi
extra=
case "$1" in
INSTALL|SHLIB|config)
    exec '{rcmd}' CMD "$@"
    ;;
Rd2txt)
    cmd="$R_HOME/bin/Rdconv"
    extra="-t txt"
    ;;
*)
    if test -x "$R_HOME/bin/$1"; then
        cmd="$R_HOME/bin/$1"
    else
        cmd="$1"
    fi
    ;;
esac
shift
exec "$cmd" $extra "$@"
"#
        ),
    )?;
    // `install.packages` refuses source packages unless `bin/INSTALL` exists, and scripts call
    // `bin/SHLIB` and `bin/config` directly, so these forward to ry's `R CMD`.
    for command in ["INSTALL", "SHLIB", "config"] {
        write_script(
            &root.join("bin").join(command),
            &format!("#!/bin/sh\nexec '{home}/bin/R' CMD {command} \"$@\"\n"),
        )?;
    }
    write_script(
        &root.join("bin/Rscript"),
        &format!(
            "#!/bin/sh\n# ry's Rscript: runs an R file or -e expressions on ry's interpreter.\n\
             R_HOME='{home}'\nexport R_HOME\nR_SHARE_DIR='{home}/share'\nexport R_SHARE_DIR\n\
             R_INCLUDE_DIR='{home}/include'\nexport R_INCLUDE_DIR\nR_DOC_DIR='{gnu_doc}'\nexport R_DOC_DIR\n\
             exec '{rcmd}' Rscript \"$@\"\n"
        ),
    )
}

/// Writes the images of the runtime `libr` into the base tree `base` when the tree holds none
/// this runtime loads: none of its build, or one of an older format. A home links the base
/// tree's packages, so without this every start in the home would quietly take the slow path.
/// Other builds' images are left in place ([`images`]). A base without a manifest, such as a GNU R
/// installation, has no images and is left as it is.
///
/// The process then holds a shared lock on its build's start-up image until it exits
/// ([`images::hold_start_image`]), so another build's writer does not prune the images this
/// process is about to load. The lock is taken before the image is checked, and a start that
/// loses a race with a pruner finds the image gone and writes it again.
fn refresh_start_image(base: &Path, rcmd: &Path, libr: &Path) -> Result<()> {
    type Current = unsafe extern "C" fn(*const std::ffi::c_char) -> std::ffi::c_int;
    if !base.join(base::MANIFEST).is_file() {
        return Ok(());
    }
    let build = front_end::runtime_identity(libr)?;
    let library = front_end::load_runtime(libr)?;
    let current = unsafe { library.get::<Current>(b"ry_start_image_current\0") }
        .map(|entry| *entry)
        .map_err(|error| Error::Usage(format!("{} is not ry's runtime: {error}", libr.display())));
    // Unloading a Rust library that may have started threads or registered thread-local
    // destructors is unsound, and the process that assembles a home usually runs it next.
    std::mem::forget(library);
    let current = current?;
    let image = images::start_image(base, &build);
    let path = std::ffi::CString::new(image.to_string_lossy().into_owned())
        .map_err(|_| Error::Usage(format!("{} contains a NUL byte", image.display())))?;
    let is_current = || unsafe { current(path.as_ptr()) } == 1;
    // Each round either finds a current image under the lock or writes one, so only a pruner
    // that removes the new image before this process locks it forces another round.
    for _ in 0..3 {
        if let Some(held) = images::hold_start_image(&image).map_err(io_error(&image))?
            && is_current()
        {
            hold(held);
            return Ok(());
        }
        rewrite_stale_image(&image, base, is_current, || {
            if image_log() {
                eprintln!(
                    "ry: image written: the start-up and code images of build {build} into {}",
                    base.display()
                );
            }
            base::write_start_image(base, rcmd, libr, None).map(drop)
        })?;
    }
    Ok(())
}

/// Whether `RY_IMAGE_LOG` asks for a line on standard error about every image a start writes or
/// cannot use (`interp::image::report_unused`), as `tools/bench/bench.py` does for every process
/// it times.
fn image_log() -> bool {
    std::env::var_os("RY_IMAGE_LOG").is_some_and(|value| !value.is_empty())
}

/// Runs `write` when `is_current` says the start-up image at `image` is stale. A current image
/// is only read, so a home can be assembled over a base tree it cannot write, such as an
/// installed release or a shared cache. The writer relinks `lib` and `bin/exec` inside the base
/// tree, so homes assembled at once over the same stale image take turns under a lock in the
/// base tree, and the later ones find the image current.
fn rewrite_stale_image(
    image: &Path,
    base: &Path,
    is_current: impl Fn() -> bool,
    write: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if is_current() {
        return Ok(());
    }
    let lock_path = base.join(".start-image.lock");
    let lock = fs::File::create(&lock_path).map_err(|error| {
        Error::Usage(format!(
            "the base R tree {} has no start-up image of this build of ry ({}), and it cannot \
             be written to add one ({}: {error}); run `just start-image` with write access to it",
            base.display(),
            image.display(),
            lock_path.display(),
        ))
    })?;
    lock.lock().map_err(io_error(&lock_path))?;
    if is_current() {
        return Ok(());
    }
    write()
}

/// The toolchain with `-lblas` and `-llapack` spelled as the versioned files, `-l:libblas.so.3`
/// and `-l:liblapack.so.3`. The bare names need the unversioned `libblas.so` that only a
/// distribution's development package installs, while the runtime opens `libblas.so.3`, so a
/// system without that package would run linear algebra but fail to link a package that uses it
/// (Matrix, quadprog). The linker resolves the file when the package links, which keeps the
/// home independent of what the system had installed when the home was built.
fn versioned_linear_algebra(toolchain: &Toolchain) -> Toolchain {
    let mut versioned = toolchain.clone();
    if cfg!(target_os = "linux") {
        if toolchain.blas_libs == "-lblas" {
            versioned.blas_libs = "-l:libblas.so.3".into();
        }
        if toolchain.lapack_libs == "-llapack" {
            versioned.lapack_libs = "-l:liblapack.so.3".into();
        }
    }
    versioned
}

/// ry's R home for the runtime library `libr`, assembled in the user's cache on first use
/// ([`cached_home`]) from `libr`, a front end, and the base R tree `base`. A `base` that is
/// already one of ry's homes (a process started by a home's `bin/R` inherits its `R_HOME`) is
/// returned as it is. The front end is
/// the `ry-rcmd` beside `libr` when there is one (a development build), and otherwise the
/// running executable, which is `ry` (a release, whose runtime is extracted from `ry` itself) or
/// a front end already.
pub fn runtime_home(libr: &Path, base: &Path) -> Result<PathBuf> {
    if is_ry_home(base) {
        if let Some(lock) = lock_home(base)? {
            hold(lock);
        }
        // A process the home started, such as a worker, keeps its build's images as its parent
        // does ([`refresh_start_image`]).
        let image = images::start_image(base, &front_end::runtime_identity(libr)?);
        if let Some(held) = images::hold_start_image(&image).map_err(io_error(&image))? {
            hold(held);
        }
        return Ok(base.to_path_buf());
    }
    let beside = libr.with_file_name(if cfg!(windows) {
        "ry-rcmd.exe"
    } else {
        "ry-rcmd"
    });
    let rcmd = if beside.is_file() {
        beside
    } else {
        std::env::current_exe().map_err(io_error(Path::new("the running executable")))?
    };
    let cache = cache_directory()
        .ok_or_else(|| {
            Error::Package(
                "ry's R home lives in a cache directory, and none of XDG_CACHE_HOME, LOCALAPPDATA \
                 (on Windows) or HOME is set"
                    .into(),
            )
        })?
        .join("ry")
        .join("home");
    cached_home(&cache, libr, &rcmd, base)
}

/// Whether `home` is an R home ry assembled, which carries the `.libr` record of the runtime it
/// was assembled for.
pub fn is_ry_home(home: &Path) -> bool {
    home.join(".libr").is_file()
}

/// The user's cache directory: `XDG_CACHE_HOME`, then `%LOCALAPPDATA%` on Windows, then
/// `~/.cache`. ry's extracted runtime and its R homes both live here, so they must agree.
pub fn cache_directory() -> Option<PathBuf> {
    let variable = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    variable("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            cfg!(windows)
                .then(|| variable("LOCALAPPDATA"))
                .flatten()
                .map(PathBuf::from)
        })
        .or_else(|| variable("HOME").map(|home| Path::new(&home).join(".cache")))
}

/// ry's R home for the runtime `libr` and the front end `rcmd`, assembled under `cache` the
/// first time it is asked for, with ry's embedded headers and the base R tree `base`.
/// The home is named by everything it is built from, so a rebuilt `libR` or another base R gets
/// a home of its own, and a home in use is never rewritten.
///
/// Every process that uses a home holds a shared lock on its `.lock` file until it exits, and a
/// process that assembles a new home removes each stale home whose lock it can take
/// ([`prune_stale_homes`]).
pub fn cached_home(cache: &Path, libr: &Path, rcmd: &Path, base: &Path) -> Result<PathBuf> {
    let home = cache.join(format!("{:016x}", home_key(libr, rcmd, base)?));
    if home.join("etc").join("Makeconf").exists()
        && let Some(lock) = lock_home(&home)?
    {
        hold(lock);
        // Another build's images can have pushed this one's out of the base tree since the home
        // was assembled ([`images::prune`]).
        refresh_start_image(base, rcmd, libr)?;
        return Ok(home);
    }
    fs::create_dir_all(cache).map_err(io_error(cache))?;
    // Assembled beside its final place and renamed into it, so a process that finds the home
    // finds it whole, and two processes assembling at once both succeed. The staging directory
    // is locked from the start, so a pruner skips it while it is assembled.
    let staging = cache.join(format!(
        ".{}-{}",
        home.file_name().unwrap_or_default().to_string_lossy(),
        staging_suffix()
    ));
    if staging.exists() {
        fs::remove_dir_all(&staging).map_err(io_error(&staging))?;
    }
    fs::create_dir_all(&staging).map_err(io_error(&staging))?;
    let lock_path = staging.join(LOCK_FILE);
    let lock = File::create(&lock_path).map_err(io_error(&lock_path))?;
    lock.lock().map_err(io_error(&lock_path))?;
    let include = staging.join(".headers");
    for (relative, contents) in headers::HEADERS {
        let path = include.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io_error(parent))?;
        }
        fs::write(&path, contents).map_err(io_error(&path))?;
    }
    let assembled = assemble_as(
        &staging,
        &home,
        &HomeSources {
            include: &include,
            libr,
            rcmd,
            base,
            toolchain: Toolchain::for_base(base)?,
        },
    )
    .and_then(|()| fs::remove_dir_all(&include).map_err(io_error(&include)))
    // What the home was built from, so a later pruner can tell whether it is stale.
    .and_then(|()| {
        write(
            &staging.join(".libr"),
            &format!("{}\n{}\n{}", libr.display(), rcmd.display(), base.display()),
        )
    });
    if let Err(error) = assembled {
        // The assembly error is the one to report; a staging directory left behind wastes disk
        // but is never mistaken for a home, and the next pruner removes it.
        drop(fs::remove_dir_all(&staging));
        return Err(error);
    }
    // The lock is released and retaken on the final path under the cache's lock, which every
    // pruner holds while it works, so none can take the new home in between. Windows cannot
    // rename a directory that holds an open file, which is why the lock cannot simply be kept
    // across the rename.
    let cache_lock = lock_cache(cache)?;
    drop(lock);
    match fs::rename(&staging, &home) {
        Ok(()) => {
            let lock = lock_home(&home)?.ok_or_else(|| {
                Error::Io(
                    home.clone(),
                    io::Error::other("the home vanished while it was locked"),
                )
            })?;
            hold(lock);
            prune_stale_homes(cache, &home, &cache_lock);
            Ok(home)
        }
        // Another process renamed its home into place first.
        Err(_) if home.join("etc").join("Makeconf").exists() => {
            fs::remove_dir_all(&staging).map_err(io_error(&staging))?;
            drop(cache_lock);
            cached_home(cache, libr, rcmd, base)
        }
        Err(error) => {
            // The rename error is the one to report, as for a failed assembly above.
            drop(fs::remove_dir_all(&staging));
            Err(Error::Io(home, error))
        }
    }
}

/// The file in every home, and in every staging directory, that processes lock.
const LOCK_FILE: &str = ".lock";

/// The name prefix of a home a pruner moved away to delete.
const REMOVING: &str = ".removing-";

/// The locks this process holds on the homes and start-up images it uses, kept open until it
/// exits.
static HELD_HOMES: Mutex<Vec<File>> = Mutex::new(Vec::new());

fn hold(lock: File) {
    // A poisoned list still holds its locks; only the new one would be lost, and losing it
    // would let another process remove a home this one uses.
    let mut held = HELD_HOMES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    held.push(lock);
}

/// A shared lock on `home`, or `None` when a pruner removed the home before the lock was
/// taken. A home from an older ry has no lock file, and the first process to use it adds one.
fn lock_home(home: &Path) -> Result<Option<File>> {
    let path = home.join(LOCK_FILE);
    let lock = match File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::Io(path, error)),
    };
    lock.lock_shared().map_err(io_error(&path))?;
    // A pruner moves a home away before it deletes it, so a home still in its place after the
    // lock is taken stays until this process exits.
    Ok(home.join("etc").join("Makeconf").exists().then_some(lock))
}

/// The cache-wide lock that orders pruning against a new home's rename and lock downgrade.
fn lock_cache(cache: &Path) -> Result<File> {
    let path = cache.join(LOCK_FILE);
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(io_error(&path))?;
    lock.lock().map_err(io_error(&path))?;
    Ok(lock)
}

/// Removes every home and staging directory under `cache` other than `current` that is stale
/// and that no process holds: its lock can be taken exclusively. A home is stale when the files
/// it was built from would no longer name it, because one was rebuilt or deleted; a home built
/// by an older ry records too little to tell, and counts as stale. Removal is best effort,
/// because a home left behind costs only disk and the next assembly tries again.
fn prune_stale_homes(cache: &Path, current: &Path, _cache_lock: &File) {
    let Ok(entries) = read_directory(cache) else {
        return;
    };
    for entry in entries {
        if entry == current || !entry.is_dir() {
            continue;
        }
        let name = entry.file_name().unwrap_or_default().to_string_lossy();
        let removing = name.starts_with(REMOVING);
        let staging = name.starts_with('.') && !removing;
        if !name.starts_with('.') && (!is_ry_home(&entry) || !is_stale(&entry)) {
            continue;
        }
        // A staging directory without its lock yet is being created this instant, while a home
        // from an older ry, and one a pruner failed to delete, have no lock to take.
        let lock = match File::options().write(true).open(entry.join(LOCK_FILE)) {
            Ok(lock) => Some(lock),
            Err(error) if error.kind() == io::ErrorKind::NotFound && !staging => None,
            Err(_) => continue,
        };
        if let Some(lock) = &lock
            && let Err(TryLockError::WouldBlock | TryLockError::Error(_)) = lock.try_lock()
        {
            continue;
        }
        // Moved out of its place first, so a process that opened its lock file before this
        // one took it finds no home there once it gets its lock, and assembles its own.
        let doomed = if removing {
            entry.clone()
        } else {
            cache.join(format!("{REMOVING}{}", staging_suffix()))
        };
        if doomed == entry || fs::rename(&entry, &doomed).is_ok() {
            drop(fs::remove_dir_all(&doomed));
        }
        drop(lock);
    }
}

/// How many directories of one kind ry extracts into the cache (`ry/runtime/<key>/` and
/// `ry/base/<key>/`) stay there: the current one and the others extracted most recently, so
/// switching between a few installed versions of ry extracts each only once.
pub const KEPT_EXTRACTED: usize = 3;

/// The ledger of a directory of extracted copies: their keys, oldest extraction first.
const EXTRACTED_LEDGER: &str = ".ledger";

/// Takes a shared lock on `directory`, a copy ry extracted into the cache, and holds it until
/// the process exits, so no pruner removes the copy while this process uses it. Returns false,
/// holding nothing, when the directory is not in place or `complete` says it is unfinished.
/// A cache where the lock cannot be taken (read-only, or a file system without locks) still
/// serves a complete copy, unprotected from pruners, because a missing lock must not stop ry.
pub fn hold_extracted(directory: &Path, complete: impl Fn() -> bool) -> bool {
    let path = directory.join(LOCK_FILE);
    let mut options = File::options();
    options.create(true).truncate(false).write(true);
    // Without delete sharing, Windows moves no directory while this file is open in it, so a
    // pruner cannot take the copy away between this open and the lock.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0x1 | 0x2);
    let lock = match options.open(&path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
        Err(_) => return complete(),
    };
    if lock.lock_shared().is_err() {
        return complete();
    }
    if !locks_in_place(&lock, &path) || !complete() {
        return false;
    }
    hold(lock);
    true
}

/// Records `key` as the newest copy in `parent` (`ry/runtime` or `ry/base` of the cache), then
/// removes every copy but `key` and the [`KEPT_EXTRACTED`] `- 1` others extracted most
/// recently, unless a process holds it ([`hold_extracted`]). Copies the ledger does not list,
/// such as those of an older ry, count as oldest, in the order of their names. Returns the
/// removed copies in that order.
///
/// The order comes from the ledger, never from file times, and the ledger changes only under
/// `parent`'s lock, by renaming a complete file over it. Removal is best effort: a copy left
/// behind costs only disk, and the next extraction tries again.
pub fn prune_extracted(parent: &Path, key: &str) -> io::Result<Vec<PathBuf>> {
    let parent_lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join(LOCK_FILE))?;
    parent_lock.lock()?;
    let mut copies = Vec::new();
    let mut leftovers = Vec::new();
    for entry in fs::read_dir(parent)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if !path.is_dir() {
            // A ledger written only under this lock is left over from a crashed prune.
            if name.starts_with(&format!(".{EXTRACTED_LEDGER}.")) {
                drop(fs::remove_file(&path));
            }
            continue;
        }
        if name.starts_with(REMOVING) {
            leftovers.push(path);
        } else if !name.starts_with('.') && name != key {
            copies.push(name);
        }
    }
    copies.sort();
    let ledger = parent.join(EXTRACTED_LEDGER);
    let recorded = match fs::read_to_string(&ledger) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    // Oldest first: unrecorded copies by name, then the ledger's order.
    let recorded: Vec<&str> = recorded
        .lines()
        .filter(|line| *line != key && copies.iter().any(|copy| copy == line))
        .collect();
    let mut order: Vec<&str> = copies
        .iter()
        .map(String::as_str)
        .filter(|copy| !recorded.contains(copy))
        .collect();
    order.extend(&recorded);
    let mut removed = Vec::new();
    let doomed_count = order.len().saturating_sub(KEPT_EXTRACTED - 1);
    for copy in &order[..doomed_count] {
        let path = parent.join(copy);
        // Created when missing, as for a copy of an ry that takes no locks, so a process that
        // starts holding the copy now waits for this lock. A copy whose lock cannot be taken
        // may be in use, so it stays.
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.join(LOCK_FILE));
        let Ok(lock) = lock else { continue };
        if lock.try_lock().is_err() {
            continue;
        }
        // Moved out of its place first, so a process that opened the lock file before this one
        // took it finds no copy there once it gets its lock, and extracts its own.
        let doomed = parent.join(format!("{REMOVING}{}", staging_suffix()));
        let mut moved = fs::rename(&path, &doomed).is_ok();
        drop(lock);
        if !moved {
            // Windows renames no directory that holds an open file, the lock included; with
            // the lock closed, the rename succeeds only if no process has the copy open.
            moved = fs::rename(&path, &doomed).is_ok();
        }
        if moved {
            removed.push(path);
            leftovers.push(doomed);
        }
    }
    let staging = parent.join(format!(".{EXTRACTED_LEDGER}.{}", staging_suffix()));
    let mut text: String = order
        .iter()
        .filter(|copy| !removed.contains(&parent.join(copy)))
        .map(|copy| format!("{copy}\n"))
        .collect();
    text.push_str(key);
    text.push('\n');
    fs::write(&staging, text)?;
    fs::rename(&staging, &ledger)?;
    for leftover in leftovers {
        // Windows refuses to delete a library some process still maps; the next prune retries.
        drop(fs::remove_dir_all(&leftover));
    }
    Ok(removed)
}

/// Whether `lock`, opened at `path`, is still the file there: a pruner may have moved the copy
/// away while this process waited for the lock, and another process extracted a new copy in
/// its place. On Windows the open file keeps its directory from moving, so presence suffices.
#[cfg(unix)]
fn locks_in_place(lock: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (lock.metadata(), fs::metadata(path)) {
        (Ok(locked), Ok(current)) => locked.dev() == current.dev() && locked.ino() == current.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn locks_in_place(_lock: &File, path: &Path) -> bool {
    path.exists()
}

/// Whether the files `home` was built from would no longer name it.
fn is_stale(home: &Path) -> bool {
    let Ok(record) = fs::read_to_string(home.join(".libr")) else {
        return true;
    };
    let [libr, rcmd, base] = record.split('\n').collect::<Vec<_>>()[..] else {
        return true;
    };
    let name = home.file_name().unwrap_or_default().to_string_lossy();
    match home_key(Path::new(libr), Path::new(rcmd), Path::new(base)) {
        Ok(key) => format!("{key:016x}") != name,
        Err(_) => true,
    }
}

/// The hash that names the home built from `libr`, `rcmd` and `base`: their paths, the sizes
/// and modification times of the two binaries, the base's build manifest and ry's version.
fn home_key(libr: &Path, rcmd: &Path, base: &Path) -> Result<u64> {
    let stamp = |path: &Path| -> Result<String> {
        let metadata = fs::metadata(path).map_err(io_error(path))?;
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |time| time.as_nanos());
        Ok(format!(
            "{}\0{}\0{modified}",
            path.display(),
            metadata.len()
        ))
    };
    // A base rebuilt in place keeps its path, so its manifest tells the builds apart. A GNU R
    // installation has none.
    let manifest_path = base.join(base::MANIFEST);
    let manifest = match fs::read_to_string(&manifest_path) {
        Ok(manifest) => manifest,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(io_error(&manifest_path)(error)),
    };
    let key = [
        env!("CARGO_PKG_VERSION").to_owned(),
        stamp(libr)?,
        stamp(rcmd)?,
        base.display().to_string(),
        manifest,
    ]
    .join("\n");
    Ok(fnv1a(key.as_bytes()))
}

/// The Windows front ends: `bin/R.exe`, `bin/Rscript.exe` and `bin/x64/Rcmd.exe` are copies of
/// `ry-rcmd`, which reads which one it is from its own file name and finds the home from its
/// location, because Windows runs no shell scripts. GNU R's own executables are never linked:
/// ry answers every front end, and the BLAS and LAPACK DLLs are the only binaries taken from
/// GNU R, for the packages that link them.
fn assemble_windows_front_ends(root: &Path, sources: &HomeSources<'_>, gnu: &Path) -> Result<()> {
    for front_end in [
        "bin/R.exe",
        "bin/Rscript.exe",
        "bin/x64/R.exe",
        "bin/x64/Rscript.exe",
        "bin/x64/Rcmd.exe",
        "bin/x64/Rterm.exe",
    ] {
        let path = root.join(front_end);
        remove_file_if_present(&path)?;
        // `ry.exe` carries the runtime when it is the front end, so a link saves its size six
        // times over.
        if fs::hard_link(sources.rcmd, &path).is_err() {
            fs::copy(sources.rcmd, &path).map_err(io_error(&path))?;
        }
    }
    for library in ["Rblas.dll", "Rlapack.dll", "Riconv.dll"] {
        let from = gnu.join("bin/x64").join(library);
        if from.exists() {
            let to = root.join("bin/x64").join(library);
            remove_file_if_present(&to)?;
            fs::copy(&from, &to).map_err(io_error(&to))?;
        }
    }
    Ok(())
}

/// The variables GNU R's `Rcmd.exe` sets from the home's `etc/Rcmd_environ` before it runs an
/// `R CMD` command, in the order it sets them; `lookup` reads the environment they start from.
/// The R home links GNU R's own file, which the Windows installer edits to put the Rtools of
/// that R version first on `PATH`, so `make`, the compilers and the assembler they run come
/// from Rtools whatever other toolchain `PATH` holds. A home without the file sets nothing,
/// as GNU R's front end does.
pub fn command_environment(
    home: &Path,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Vec<(String, String)>> {
    let path = home.join("etc").join("Rcmd_environ");
    match fs::read_to_string(&path) {
        Ok(text) => Ok(renviron_assignments(&text, lookup)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(Error::Io(path, error)),
    }
}

/// The assignments of an `Renviron` file, read as GNU R's `process_Renviron` reads one
/// (`src/main/Renviron.c`): every `NAME=value` line sets its variable, even one already set,
/// after `${NAME}`, `${NAME-default}` and `${NAME:-default}` expand against the variables set so
/// far. A line whose name or expanded value is empty sets nothing.
fn renviron_assignments(
    text: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut assignments: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let line = line.trim_ascii();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let get = |variable: &str| {
            assignments
                .iter()
                .rev()
                .find(|(name, _)| name == variable)
                .map(|(_, value)| value.clone())
                .or_else(|| lookup(variable))
        };
        let (name, value) = (name.trim_ascii(), expand_renviron(value.trim_ascii(), &get));
        if !name.is_empty() && !value.is_empty() {
            assignments.push((name.to_owned(), unquote_renviron(&value)));
        }
    }
    assignments
}

/// Replaces each `${...}` term of `value` with its expansion, as `findterm` does. Like GNU R, it
/// stops at the first `$` that does not start a complete term.
fn expand_renviron(value: &str, get: &impl Fn(&str) -> Option<String>) -> String {
    let mut expanded = String::new();
    let mut rest = value;
    while let Some(start) = rest.find('$')
        && rest[start + 1..].starts_with('{')
        && let Some(end) = closing_brace(&rest[start + 2..]).map(|end| start + 2 + end)
    {
        expanded.push_str(&rest[..start]);
        expanded.push_str(&expand_term(&rest[start..=end], get));
        rest = &rest[end + 1..];
    }
    expanded.push_str(rest);
    expanded
}

/// The position of the brace that closes a term whose opening brace precedes `text`.
fn closing_brace(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (position, byte) in text.bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' if depth == 0 => return Some(position),
            b'}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// One `${NAME}`, `${NAME-default}` or `${NAME:-default}` term, as `subterm` expands it: the
/// default applies when the variable is unset, or with `:-` also when it is empty, and is itself
/// expanded only when it is a whole term.
fn expand_term(term: &str, get: &impl Fn(&str) -> Option<String>) -> String {
    let Some(inner) = term
        .strip_prefix("${")
        .and_then(|inner| inner.strip_suffix('}'))
    else {
        return term.to_owned();
    };
    let inner = inner.trim_ascii();
    let (name, default, colon) = match inner.split_once('-') {
        Some((name, default)) if name.len() > 1 && name.ends_with(':') => {
            (&name[..name.len() - 1], Some(default), true)
        }
        Some((name, default)) => (name, Some(default), false),
        None => (inner, None, false),
    };
    match get(name) {
        Some(value) if !colon || !value.is_empty() => value,
        _ => default.map_or_else(String::new, |default| expand_term(default, get)),
    }
}

/// Removes the quotes around sections of an expanded value, as GNU R's `Putenv` does: a
/// backslash inside quotes is kept unless it escapes the quote, and outside quotes it is dropped
/// unless doubled. This is why a Windows path in an unquoted value must use forward slashes.
fn unquote_renviron(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut unquoted = Vec::with_capacity(bytes.len());
    let mut quote = None;
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        let previous = index.checked_sub(1).and_then(|before| bytes.get(before));
        let next = bytes.get(index + 1);
        let escaped = previous == Some(&b'\\');
        match quote {
            None if (byte == b'"' || byte == b'\'') && !escaped => quote = Some(byte),
            Some(open) if byte == open && !escaped => quote = None,
            None if byte == b'\\' => {
                if next == Some(&b'\\') {
                    unquoted.push(b'\\');
                }
            }
            Some(open) if byte == b'\\' && next == Some(&open) => {}
            _ => unquoted.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&unquoted).into_owned()
}

/// A directory GNU R's `bin/R` wrapper exports as a plain `NAME=value` line. Debian keeps
/// `share/` and `doc/` under `/usr/share/R` rather than in the R home.
fn wrapper_directory(gnu_home: &Path, name: &str) -> Option<PathBuf> {
    let wrapper = fs::read_to_string(gnu_home.join("bin/R")).ok()?;
    wrapper.lines().find_map(|line| {
        let (key, value) = line.trim().split_once('=')?;
        let value = value.trim_matches(|character| character == '\'' || character == '"');
        (key == name && !value.is_empty() && !value.contains('$')).then(|| PathBuf::from(value))
    })
}

fn read_directory(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory).map_err(io_error(directory))? {
        entries.push(entry.map_err(io_error(directory))?.path());
    }
    entries.sort();
    Ok(entries)
}

fn remove_file_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::Io(path.to_path_buf(), error)),
    }
}

/// Points `link_path` at `target`, replacing an older link or file.
fn link(target: &Path, link_path: &Path) -> Result<()> {
    if link_path.is_dir() && !link_path.is_symlink() {
        fs::remove_dir_all(link_path).map_err(io_error(link_path))?;
    } else {
        remove_file_if_present(link_path)?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link_path).map_err(io_error(link_path))?;
    // Windows creates symbolic links only with Developer Mode or administrator rights, so
    // without them the home holds a copy. Wine reports success without creating the link,
    // which the existence check catches.
    #[cfg(windows)]
    {
        let linked = if target.is_dir() {
            std::os::windows::fs::symlink_dir(target, link_path)
        } else {
            std::os::windows::fs::symlink_file(target, link_path)
        };
        if linked.is_err() || !link_path.exists() {
            if target.is_dir() {
                copy_tree(target, link_path)?;
            } else {
                fs::copy(target, link_path).map_err(io_error(link_path))?;
            }
        }
    }
    Ok(())
}

/// What an `R` or `Rscript` command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Session {
    /// `--help`: text to print, with no session.
    Print(String),
    /// A command line GNU R refuses before it starts: the message for stderr, and exit status 2.
    Fatal(String),
    /// `--version`, which prints [`version_text`]; `rscript` is `Rscript --version`.
    Version { rscript: bool },
    /// A session that runs `file`, or `expressions` (`-e`), or else R code read from stdin.
    Run {
        file: Option<String>,
        expressions: Option<String>,
        /// The command line after the program, as `commandArgs()` reports it after the
        /// program's path: what follows `--args` in it is `commandArgs(TRUE)`.
        command_line: Vec<String>,
        /// `Rscript --default-packages=`, which becomes `R_DEFAULT_PACKAGES`.
        default_packages: Option<String>,
        /// Off with `--vanilla` or `--no-site-file`.
        site_profile: bool,
        /// Off with `--vanilla` or `--no-init-file`.
        user_profile: bool,
        /// Whether the site and user `Renviron` files are read: off with `--vanilla` or
        /// `--no-environ`.
        environ: bool,
        /// Whether each line of input is echoed after its prompt: `R` without `--no-echo`.
        echo: bool,
        /// Whether GNU R's greeting comes first: `R` without `--no-echo` or `--quiet`.
        greeting: bool,
    },
}

/// Which startup profiles and environment files a command line turns off, from GNU R's
/// options for them.
struct Profiles {
    site: bool,
    user: bool,
    environ: bool,
}

impl Profiles {
    /// Reads one option, returning whether it was a profile option.
    fn read(&mut self, option: &str) -> bool {
        match option {
            "--vanilla" => {
                self.site = false;
                self.user = false;
                self.environ = false;
            }
            "--no-environ" => self.environ = false,
            "--no-site-file" => self.site = false,
            "--no-init-file" => self.user = false,
            _ => return false,
        }
        true
    }
}

/// What `R --version`, or with `rscript` `Rscript --version`, prints for the R home at `home`.
pub fn version_text(home: &Path, rscript: bool) -> Result<String> {
    let version = BaseVersion::read(&home.join("library/base/DESCRIPTION"))?;
    // Scripts check this line for the R version (parallelly runs it before starting workers), so
    // it is GNU R's exactly.
    if rscript {
        return Ok(format!(
            "Rscript (R) version {} ({}-{}-{})\n",
            version.version, version.year, version.month, version.day
        ));
    }
    Ok(format!(
        "R version {} ({}-{}-{}) (ry {})\nry's runtime: R code runs on ry's interpreter.\n",
        version.version,
        version.year,
        version.month,
        version.day,
        env!("CARGO_PKG_VERSION")
    ))
}

/// The version of a base package, from its `DESCRIPTION`: the R version ry presents.
struct BaseVersion {
    version: String,
    year: String,
    month: String,
    day: String,
    revision: u32,
}

impl BaseVersion {
    fn read(description: &Path) -> Result<Self> {
        let text = fs::read_to_string(description).map_err(io_error(description))?;
        let field = |name: &str| {
            text.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key == name).then(|| value.trim().to_owned())
            })
        };
        let version = field("Version").ok_or_else(|| {
            Error::Package(format!("{} has no Version field", description.display()))
        })?;
        // The revision and release date live in `SVN-REVISION` of the GNU R home the base
        // package really belongs to; ry's own home links `library/base` there.
        let svn = description
            .parent()
            .and_then(|base| fs::canonicalize(base).ok())
            .and_then(|base| Some(base.parent()?.parent()?.join("SVN-REVISION")))
            .and_then(|path| fs::read_to_string(path).ok())
            .unwrap_or_default();
        let svn_field = |name: &str| {
            svn.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key == name).then(|| value.trim().to_owned())
            })
        };
        let date = svn_field("Last Changed Date").unwrap_or_default();
        let mut date = date.splitn(3, '-').map(str::to_owned);
        let revision = svn_field("Revision")
            .and_then(|revision| revision.parse().ok())
            .unwrap_or(0);
        Ok(BaseVersion {
            version,
            year: date.next().unwrap_or_default(),
            month: date.next().unwrap_or_default(),
            day: date.next().unwrap_or_default(),
            revision: revision.max(MINIMUM_SVN_REVISION),
        })
    }

    fn header(&self) -> String {
        let parts: Vec<&str> = self.version.split('.').collect();
        let part = |index: usize| parts.get(index).copied().unwrap_or("0");
        let (major, minor, patch) = (part(0), part(1), part(2));
        let revision = self.revision;
        format!(
            "/* SPDX-License-Identifier: LGPL-2.1-or-later */\n\
             /* Generated by ry's R home assembly from the base package it runs, as R.version reports it. */\n\
             #ifndef R_VERSION_H\n#define R_VERSION_H\n\n\
             #define R_Version(v, p, s) (((v) * 65536) + ((p) * 256) + (s))\n\
             #define R_VERSION R_Version({major}, {minor}, {patch})\n\
             #define R_NICK \"ry\"\n\
             #define R_MAJOR \"{major}\"\n\
             #define R_MINOR \"{minor}.{patch}\"\n\
             #define R_STATUS \"\"\n\
             #define R_YEAR \"{year}\"\n#define R_MONTH \"{month}\"\n#define R_DAY \"{day}\"\n\
             #define R_SVN_REVISION {revision}\n\
             #define R_FILEVERSION {major}, {minor}{patch}, {revision}, 0\n\n#endif\n",
            year = self.year,
            month = self.month,
            day = self.day,
        )
    }
}

/// Reads GNU R's `R [options] [< infile]` command line. `--vanilla`, `--no-site-file` and
/// `--no-init-file` turn the startup profiles off, and `--no-echo` and `-q` the echo and the
/// greeting; other session options that change nothing in a non-interactive run on ry
/// (`--no-save`, memory sizes) are accepted and ignored. As in GNU R, an unknown option or a
/// stray argument is reported on stdout and the session runs anyway, with the argument still in
/// `commandArgs()` (callr's hooks append some). A session that reads code from a `stdin` that is
/// not a terminal must say whether it saves the workspace at the end, which `--no-echo`, `-f` and
/// `-e` imply, as GNU R requires.
pub fn r_command_line(arguments: &[String], stdin_is_terminal: bool) -> Result<Session> {
    let mut file = None;
    let mut expressions: Vec<String> = Vec::new();
    let mut rest = arguments.iter();
    let (mut echo, mut greeting) = (true, true);
    let (mut save_chosen, mut interactive) = (false, stdin_is_terminal);
    let mut profiles = Profiles {
        site: true,
        user: true,
        environ: true,
    };
    while let Some(argument) = rest.next() {
        save_chosen |= matches!(
            argument.as_str(),
            "--save" | "--no-save" | "--vanilla" | "--no-echo" | "--slave" | "-s" | "-f" | "-e"
        ) || argument.starts_with("--file=");
        interactive |= argument == "--interactive";
        if profiles.read(argument) {
            continue;
        }
        match argument.as_str() {
            "--args" => break,
            "--no-echo" | "--slave" | "-s" => (echo, greeting) = (false, false),
            "-q" | "--quiet" | "--silent" => greeting = false,
            "--version" => return Ok(Session::Version { rscript: false }),
            "-h" | "--help" => {
                return Ok(Session::Print(
                    "Usage: R [options] [< infile] [> outfile]\n   or: R CMD command [arguments]\n\n\
                     Options: --version, --vanilla, --no-echo, -f FILE, -e EXPR, --args\n"
                        .into(),
                ));
            }
            "-f" => {
                file = Some(rest.next().cloned().ok_or_else(|| {
                    Error::Usage("option '-f' requires a filename argument".into())
                })?);
            }
            "-e" => {
                expressions.push(rest.next().cloned().ok_or_else(|| {
                    Error::Usage("option '-e' requires a non-empty argument".into())
                })?);
            }
            "-d" | "-g" | "--gui" | "--debugger" | "--arch" | "--encoding" => {
                rest.next();
            }
            other => {
                if let Some(path) = other.strip_prefix("--file=") {
                    file = Some(path.to_owned());
                } else if !other.starts_with('-') {
                    println!("ARGUMENT '{other}' __ignored__\n");
                } else if !KNOWN_R_OPTIONS.iter().any(|known| {
                    other == *known || (known.ends_with('=') && other.starts_with(known))
                }) {
                    println!("WARNING: unknown option '{other}'\n");
                }
            }
        }
    }
    if !save_chosen && !interactive {
        return Ok(Session::Fatal(
            "Fatal error: you must specify '--save', '--no-save' or '--vanilla'\n".into(),
        ));
    }
    Ok(Session::Run {
        // `-f -` and `--file=-` read stdin, as no file does.
        file: file.filter(|path| path != "-"),
        expressions: (!expressions.is_empty()).then(|| expressions.join("\n")),
        command_line: arguments.to_vec(),
        default_packages: None,
        site_profile: profiles.site,
        user_profile: profiles.user,
        environ: profiles.environ,
        echo,
        greeting,
    })
}

/// The options GNU R's front end and `R_common_command_line` accept; one ending in `=` takes its
/// value in the same argument. Anything else that starts with `-` draws GNU R's warning.
const KNOWN_R_OPTIONS: &[&str] = &[
    "--save",
    "--no-save",
    "--no-environ",
    "--no-site-file",
    "--no-init-file",
    "--restore",
    "--no-restore",
    "--no-restore-data",
    "--no-restore-history",
    "--vanilla",
    "--no-readline",
    "--slave",
    "--no-echo",
    "-s",
    "-q",
    "--quiet",
    "--silent",
    "--interactive",
    "--verbose",
    "--min-vsize=",
    "--max-vsize=",
    "--min-nsize=",
    "--max-nsize=",
    "--max-ppsize=",
    "--max-connections=",
    "--encoding=",
    "--debugger=",
    "--debugger-args=",
    "--gui=",
    "--arch=",
    "--default-packages=",
];

/// Reads `Rscript [options] (FILE | -e EXPR...) [args]`: options come first, then the file or
/// the expressions, and everything after is for `commandArgs(TRUE)`. The command line
/// `commandArgs()` reports is the one GNU R's Rscript hands to R: `--no-echo --no-restore`, the
/// options, `--file=FILE` or each `-e` with its spaces, newlines and tabs written `~+~`, `~n~`
/// and `~t~`, and `--args` before any arguments.
pub fn rscript_command_line(arguments: &[String]) -> Result<Session> {
    let mut command_line = vec!["--no-echo".to_owned(), "--no-restore".to_owned()];
    let mut expressions: Vec<String> = Vec::new();
    let mut default_packages = None;
    let mut profiles = Profiles {
        site: true,
        user: true,
        environ: true,
    };
    let mut index = 0;
    while let Some(argument) = arguments.get(index) {
        if !expressions.is_empty() && argument != "-e" {
            // As in GNU R's Rscript, only another `-e` follows the first one; anything else
            // starts the arguments, options included.
            break;
        } else if profiles.read(argument) {
            command_line.push(argument.clone());
            index += 1;
        } else if argument == "-e" {
            let expression = arguments
                .get(index + 1)
                .ok_or_else(|| Error::Usage("-e not followed by an expression".into()))?;
            expressions.push(expression.clone());
            command_line.push("-e".to_owned());
            command_line.push(
                expression
                    .replace(' ', "~+~")
                    .replace('\n', "~n~")
                    .replace('\t', "~t~"),
            );
            index += 2;
        } else if argument == "--version" {
            return Ok(Session::Version { rscript: true });
        } else if let Some(packages) = argument.strip_prefix("--default-packages=") {
            default_packages = Some(packages.to_owned());
            index += 1;
        } else if argument.starts_with("--") {
            // `--verbose` is Rscript's own; R sees every other option.
            if argument != "--verbose" {
                command_line.push(argument.clone());
            }
            index += 1;
        } else {
            break;
        }
    }
    let (file, rest) = if expressions.is_empty() {
        let file = arguments
            .get(index)
            .ok_or_else(|| Error::Usage("Usage: Rscript [options] file [args]\n   or: Rscript [options] -e expr [-e expr2 ...] [args]".into()))?;
        command_line.push(format!("--file={file}"));
        (
            Some(file.clone()),
            arguments.get(index + 1..).unwrap_or(&[]),
        )
    } else {
        (None, arguments.get(index..).unwrap_or(&[]))
    };
    if !rest.is_empty() {
        command_line.push("--args".to_owned());
        command_line.extend(rest.iter().cloned());
    }
    Ok(Session::Run {
        file: file.filter(|path| path != "-"),
        expressions: (!expressions.is_empty()).then(|| expressions.join("\n")),
        command_line,
        default_packages,
        site_profile: profiles.site,
        user_profile: profiles.user,
        environ: profiles.environ,
        echo: false,
        greeting: false,
    })
}

fn write(path: &Path, text: &str) -> Result<()> {
    fs::write(path, text).map_err(io_error(path))
}

fn write_script(path: &Path, text: &str) -> Result<()> {
    write(path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(io_error(path))?;
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).map_err(io_error(to))?;
    for entry in fs::read_dir(from).map_err(io_error(from))? {
        let entry = entry.map_err(io_error(from))?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        if source.is_dir() {
            copy_tree(&source, &target)?;
        } else {
            fs::copy(&source, &target).map_err(io_error(&target))?;
        }
    }
    Ok(())
}

/// The `etc/Makeconf` of an R home at `root` that builds packages for `platform`: the variables
/// Writing R Extensions documents for `Makevars`, and the suffix rules that compile a package's
/// sources.
pub fn makeconf(root: &Path, toolchain: &Toolchain, platform: Platform) -> String {
    let Toolchain {
        cc,
        cxx,
        fc,
        blas_libs,
        lapack_libs,
        flibs,
        cppflags,
        ldflags,
        openmp,
    } = toolchain;
    // On macOS a package records no libR at all and resolves R's API with a flat lookup when
    // it loads, from the libR already in the process, so the same build loads under ry's
    // runtime and under GNU R. On
    // Linux the `libR.so` dependency is satisfied by soname from whichever libR is loaded.
    // On Windows every DLL names the DLLs it imports from, so packages link R.dll's import
    // library, and position-independent code is the default there.
    let (dylib_ext, shlib_ldflags, libr, pic) = match platform {
        Platform::MacOs => (
            ".dylib",
            "-dynamiclib -Wl,-headerpad_max_install_names -undefined dynamic_lookup",
            "",
            "-fpic",
        ),
        Platform::Linux => (".so", "-shared", r#"-L"$(R_HOME)/lib" -lR"#, "-fpic"),
        Platform::Windows => (
            ".dll",
            "-shared -static-libgcc",
            r#"-L"$(R_HOME)/bin/x64" -lR"#,
            "",
        ),
    };
    let shlib_ext = platform.shlib_ext();
    let r_arch = platform.arch();
    // GNU R's Windows `Makeconf` names its tools through `BINPREF`, which packages use too
    // (`$(BINPREF)gcc`, `$(PKG_CONFIG)`), and its `winshlib.mk` links a DLL exporting what the
    // package's `<name>-win.def` lists, or else every global symbol. Exporting every symbol
    // keeps `R_init_<name>` visible even when an object marks other symbols `dllexport`, which
    // turns the linker's automatic export off. A package that includes `libintl.h` has `vsnprintf`
    // redirected to `libintl_vsnprintf`, which GNU R's `R.dll` exports but ry's `libR` does not,
    // so the DLL links Rtools' gettext (`LIBINTL`).
    let platform_variables = match platform {
        Platform::Windows => {
            "BINPREF ?=\nIMPDIR = bin/x64\nPKG_CONFIG = $(BINPREF)pkg-config\n\
             DLLTOOL = $(BINPREF)dlltool\nNM = $(BINPREF)nm\nOBJDUMP = $(BINPREF)objdump\n\
             RESCOMP = $(BINPREF)windres\nSTRIP_SHARED_LIB = $(BINPREF)strip --strip-unneeded\n\
             STRIP_STATIC_LIB = $(BINPREF)strip --strip-debug\n\
             SHLIB_DEF = $(wildcard $(basename $(SHLIB))-win.def)\n\
             EXPORT_ALL_SYMBOLS = -Wl,--export-all-symbols\n\
             SHLIB_EXPORTS = $(if $(SHLIB_DEF),$(SHLIB_DEF),$(EXPORT_ALL_SYMBOLS))\n\
             LIBINTL = -lintl -liconv\n"
        }
        Platform::Linux | Platform::MacOs => "SHLIB_EXPORTS =\n",
    };
    format!(
        r#"# ry's build configuration for packages, read by R CMD INSTALL and R CMD SHLIB.

R_HOME = {home}
R_INCLUDE_DIR = $(R_HOME)/include
R_SHARE_DIR = $(R_HOME)/share
R_ARCH = {r_arch}
SHELL = /bin/sh

CC = {cc}
CFLAGS = -g -O2
CPICFLAGS = {pic}
C99 = $(CC) -std=gnu99
C11 = $(CC) -std=gnu11
C17 = $(CC) -std=gnu17
C23 = $(CC) -std=gnu2x
CXX = {cxx} -std=gnu++17
CXXFLAGS = -g -O2
CXXPICFLAGS = {pic}
CXX11 = {cxx}
CXX11STD = -std=gnu++11
CXX11FLAGS = -g -O2
CXX11PICFLAGS = {pic}
CXX14 = {cxx}
CXX14STD = -std=gnu++14
CXX14FLAGS = -g -O2
CXX14PICFLAGS = {pic}
CXX17 = {cxx}
CXX17STD = -std=gnu++17
CXX17FLAGS = -g -O2
CXX17PICFLAGS = {pic}
CXX20 = {cxx}
CXX20STD = -std=gnu++20
CXX20FLAGS = -g -O2
CXX20PICFLAGS = {pic}
CXX23 = {cxx}
CXX23STD = -std=gnu++23
CXX23FLAGS = -g -O2
CXX23PICFLAGS = {pic}
CXXCPP = $(CXX) -E
CPP = $(CC) -E
FC = {fc}
F77 = {fc}
FFLAGS = -g -O2
FCFLAGS = -g -O2
FPICFLAGS = {pic}
SAFE_FFLAGS = -g -O2 -ffloat-store
FLIBS = {flibs}
FCLIBS_XTRA =
OBJC = $(CC)
OBJCFLAGS = -g -O2
AR = ar
RANLIB = ranlib
LDFLAGS = {ldflags}
CPPFLAGS = {cppflags}
DYLIB_EXT = {dylib_ext}
SHLIB_EXT = {shlib_ext}
SHLIB_LD = $(CC)
SHLIB_LDFLAGS = {shlib_ldflags}
SHLIB_CXXLD = $(CXX)
SHLIB_CXXLDFLAGS = {shlib_ldflags}
SHLIB_FCLD = $(FC)
SHLIB_FCLDFLAGS = {shlib_ldflags}
SHLIB_OPENMP_CFLAGS = {openmp}
SHLIB_OPENMP_CXXFLAGS = {openmp}
SHLIB_OPENMP_FFLAGS = {openmp}
SHLIB_OPENMP_FCFLAGS = {openmp}
BLAS_LIBS = {blas_libs}
LAPACK_LIBS = {lapack_libs}
LIBM = -lm
LIBR = {libr}
LIBINTL =
TCLTK_CPPFLAGS =
TCLTK_LIBS =
JAVA_HOME =
R_XTRA_CPPFLAGS = -I"$(R_INCLUDE_DIR)" -DNDEBUG
{platform_variables}
ALL_CPPFLAGS = $(R_XTRA_CPPFLAGS) $(PKG_CPPFLAGS) $(CLINK_CPPFLAGS) $(CPPFLAGS)
ALL_CFLAGS = $(PKG_CFLAGS) $(CPICFLAGS) $(SHLIB_CFLAGS) $(CFLAGS)
ALL_CXXFLAGS = $(PKG_CXXFLAGS) $(CXXPICFLAGS) $(SHLIB_CXXFLAGS) $(CXXFLAGS)
ALL_FFLAGS = $(PKG_FFLAGS) $(FPICFLAGS) $(SHLIB_FFLAGS) $(FFLAGS)
ALL_FCFLAGS = $(PKG_FCFLAGS) $(FPICFLAGS) $(SHLIB_FFLAGS) $(FCFLAGS)
ALL_OBJCFLAGS = $(PKG_OBJCFLAGS) $(CPICFLAGS) $(SHLIB_CFLAGS) $(OBJCFLAGS)
ALL_LIBS = $(PKG_LIBS) $(SHLIB_LIBADD) $(LIBR) $(LIBINTL)

.SUFFIXES:
.SUFFIXES: .c .cc .cpp .cxx .f .f90 .f95 .m .o

.c.o:
	$(CC) $(ALL_CPPFLAGS) $(ALL_CFLAGS) -c $< -o $@
.cc.o:
	$(CXX) $(ALL_CPPFLAGS) $(ALL_CXXFLAGS) -c $< -o $@
.cpp.o:
	$(CXX) $(ALL_CPPFLAGS) $(ALL_CXXFLAGS) -c $< -o $@
.cxx.o:
	$(CXX) $(ALL_CPPFLAGS) $(ALL_CXXFLAGS) -c $< -o $@
.f.o:
	$(FC) $(ALL_FFLAGS) -c $< -o $@
.f90.o:
	$(FC) $(ALL_FCFLAGS) -c $< -o $@
.f95.o:
	$(FC) $(ALL_FCFLAGS) -c $< -o $@
.m.o:
	$(OBJC) $(ALL_CPPFLAGS) $(ALL_OBJCFLAGS) -c $< -o $@
"#,
        // GNU make and the MSYS2 shell read a backslash as an escape, so Windows paths use
        // forward slashes, which Windows accepts too.
        home = root.display().to_string().replace('\\', "/")
    )
}

/// `share/make/shlib.mk`: links the package's shared object from its objects.
const SHLIB_MK: &str = "# Links a package's shared object, as R CMD SHLIB and R CMD INSTALL do.

all: $(SHLIB)

$(SHLIB): $(OBJECTS)
\t@if test \"z$(OBJECTS)\" != \"z\"; then \\
\t  echo $(SHLIB_LINK) -o $@ $(SHLIB_EXPORTS) $(OBJECTS) $(ALL_LIBS); \\
\t  $(SHLIB_LINK) -o $@ $(SHLIB_EXPORTS) $(OBJECTS) $(ALL_LIBS); \\
\tfi

shlib-clean:
\t@rm -f $(OBJECTS) $(SHLIB)
";

/// Answers the `R` command line: `CMD INSTALL`, `CMD SHLIB`, `CMD config` and `RHOME`.
pub fn run(home: &Path, arguments: &[String]) -> Result<String> {
    match arguments {
        [rhome] if rhome == "RHOME" => Ok(format!("{}\n", home.display())),
        [cmd, command, rest @ ..] if cmd == "CMD" => match command.as_str() {
            "config" => {
                let [variable] = rest else {
                    return Err(Error::Usage("usage: R CMD config VAR".into()));
                };
                Ok(format!("{}\n", config(home, variable)?))
            }
            "SHLIB" => {
                let directory = std::env::current_dir().map_err(io_error(Path::new(".")))?;
                let mut output = None;
                let mut files = Vec::new();
                let mut link_flags = Vec::new();
                let mut rest = rest.iter();
                while let Some(argument) = rest.next() {
                    if argument == "-o" {
                        output = rest.next().cloned();
                    } else if let Some(name) = argument.strip_prefix("--output=") {
                        output = Some(name.to_owned());
                    } else if argument.starts_with("-l")
                        || argument.starts_with("-L")
                        || argument.ends_with(".a")
                    {
                        // Configure scripts probe for a system library with
                        // `R CMD SHLIB conftest.c -lfoo`, which links it in.
                        link_flags.push(argument.clone());
                    } else if !argument.starts_with('-') {
                        files.push(argument.clone());
                    }
                }
                let library = shlib(
                    home,
                    &directory,
                    &files,
                    output.as_deref(),
                    &[],
                    &link_flags,
                )?;
                Ok(format!("{}\n", library.display()))
            }
            "INSTALL" => {
                let mut library = None;
                let mut build = false;
                let mut options = InstallOptions::default();
                let mut packages = Vec::new();
                let mut rest = rest.iter();
                while let Some(argument) = rest.next() {
                    match argument.as_str() {
                        "-l" | "--library" => library = rest.next().map(PathBuf::from),
                        // GNU R's INSTALL drops empty arguments, which devtools passes in
                        // place of options it leaves out.
                        "" => {}
                        "--install-tests" => options.tests = true,
                        "--no-test-load" => options.test_load = false,
                        "--ry-no-code-image" => options.code_image = false,
                        "--ry-no-typed-code" => options.typed_code = false,
                        "--build" => build = true,
                        "--no-docs" | "--no-help" => options.driver_flags.push("--no-docs".into()),
                        // A single-architecture build has nothing to skip, and every build
                        // starts from a fresh copy, so there is nothing to clean beforehand.
                        "--no-multiarch" | "--preclean" => {}
                        // A package replaces the installed one only once it has built and
                        // loaded in a staging library, which is the protection GNU R's locks
                        // give; `install.packages(Ncpus = 2)` passes `--pkglock`.
                        "--lock" | "--no-lock" | "--pkglock" => {}
                        "--no-data" | "--no-inst" | "--no-demo" | "--no-exec" | "--no-R" => {
                            options.driver_flags.push(argument.clone());
                        }
                        other => {
                            if let Some(path) = other.strip_prefix("--library=") {
                                library = Some(PathBuf::from(path));
                            } else if let Some(training) = other.strip_prefix("--ry-train=") {
                                options.training = Training::parse(training)?;
                            } else if !other.starts_with('-') {
                                packages.push(PathBuf::from(other));
                            } else {
                                eprintln!("Warning: unknown option '{other}'");
                            }
                        }
                    }
                }
                let library = match library {
                    Some(library) => library,
                    None => default_library(home)?,
                };
                let mut output = String::new();
                for package in packages {
                    let installed = install(home, &package, &library, &options)?;
                    if build {
                        let tarball = package_binary(&installed)?;
                        output.push_str(&format!(
                            "packaged installation of '{}' as {}\n",
                            installed.name,
                            tarball.display()
                        ));
                    }
                    for report in &installed.images {
                        output.push_str(&format!("** {report}\n"));
                    }
                    output.push_str(&format!("* DONE ({})\n", installed.name));
                }
                Ok(output)
            }
            other => Err(Error::Usage(format!(
                "ry-rcmd answers R CMD INSTALL, SHLIB and config, not R CMD {other}; run it through bin/R"
            ))),
        },
        _ => Err(Error::Usage(
            "usage: R CMD INSTALL|SHLIB|config ... or R RHOME".into(),
        )),
    }
}

/// The library `R CMD INSTALL` installs into without `-l`: the first of `.libPaths()` in a
/// session of the home's R, as for GNU R, so `R_LIBS`, `R_LIBS_USER` and the site library
/// decide it in the same order.
pub fn default_library(home: &Path) -> Result<PathBuf> {
    let mut command = Command::new(home.join("bin").join("Rscript"));
    command.args(["--no-echo", "--no-restore", "-e", "cat(.libPaths()[1L])"]);
    let output = command
        .output()
        .map_err(|error| Error::Command(format!("{command:?}"), error.to_string()))?;
    if !output.status.success() {
        return Err(Error::Command(
            format!("{command:?}"),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    let library = String::from_utf8_lossy(&output.stdout);
    let library = library.trim();
    if library.is_empty() {
        return Err(Error::Package(
            "the R session reported no library to install into".into(),
        ));
    }
    Ok(PathBuf::from(library))
}

/// `R CMD config VAR`: the value `etc/Makeconf` gives the variable.
pub fn config(home: &Path, variable: &str) -> Result<String> {
    if !variable
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err(Error::Usage(format!(
            "R CMD config: unknown variable '{variable}'"
        )));
    }
    let makeconf = home.join("etc/Makeconf");
    // The origin first, because GNU R answers only for variables its configuration defines, not
    // for those make takes from the environment or its built-in rules.
    let printer = format!("print-variable:\n\t@echo '$(origin {variable})|'$({variable})\n");
    let output = Command::new("make")
        .args(["-s", "--no-print-directory", "-f"])
        .arg(&makeconf)
        .args(["-f", "-", "print-variable"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(printer.as_bytes())?;
            }
            child.wait_with_output()
        })
        .map_err(io_error(&makeconf))?;
    if !output.status.success() {
        return Err(Error::Command(
            format!("make -f {}", makeconf.display()),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    let printed = String::from_utf8_lossy(&output.stdout);
    let printed = printed.trim();
    let (origin, value) = printed.split_once('|').unwrap_or((printed, ""));
    if !matches!(origin, "file" | "override") {
        return Err(Error::Usage(format!(
            "ERROR: no information for variable '{variable}'"
        )));
    }
    Ok(value.trim().to_owned())
}

/// Why the shared library at `path` must not load, when it belongs to an installed package that ry
/// compiled against headers with another binary interface than this ry's (`NATIVE_ABI`). A library
/// outside a package's `libs/`, and a package GNU R compiled, always load: GNU R's package headers
/// reach element pointers through libR's functions, so they inline none of ry's accessors.
pub fn stale_native_build(path: &Path) -> Option<String> {
    let mut libs = path.parent()?;
    // A Windows package keeps its DLL under `libs/x64`.
    if libs.file_name()? != "libs" {
        libs = libs.parent()?;
    }
    if libs.file_name()? != "libs" {
        return None;
    }
    let package_dir = libs.parent()?;
    let path = package_dir.join("DESCRIPTION");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(format!(
                "cannot read {} to check which headers its package was compiled against: {error}",
                path.display()
            ));
        }
    };
    let description = Description::parse(&text);
    let built_by = description.get("RyBuilt")?;
    let headers = match description.get("RyAbi").map(str::parse::<u32>) {
        Some(Ok(abi)) if abi == NATIVE_ABI => return None,
        Some(Ok(abi)) if abi > NATIVE_ABI => "newer C headers",
        Some(Ok(_)) | None => "older C headers",
        Some(Err(_)) => "C headers of an unknown version",
    };
    let package = package_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let package = description.get("Package").unwrap_or(&package);
    Some(format!(
        "package '{package}' was compiled by ry {built_by} against {headers}, and its \
         compiled code is unsafe to run under this ry. Reinstall it with this ry: \
         install.packages(\"{package}\"), or R CMD INSTALL on its source (ry install for a \
         package you develop)."
    ))
}

/// A package's `DESCRIPTION`, as ordered fields.
#[derive(Clone, Debug, Default)]
pub struct Description {
    pub fields: Vec<(String, String)>,
}

impl Description {
    pub fn parse(text: &str) -> Description {
        let mut fields: Vec<(String, String)> = Vec::new();
        for line in text.lines() {
            if line.starts_with([' ', '\t']) {
                if let Some((_, value)) = fields.last_mut() {
                    value.push('\n');
                    value.push_str(line);
                }
            } else if let Some((name, value)) = line.split_once(':') {
                fields.push((name.trim().to_owned(), value.trim().to_owned()));
            }
        }
        Description { fields }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn set(&mut self, name: &str, value: String) {
        match self.fields.iter_mut().find(|(field, _)| field == name) {
            Some((_, existing)) => *existing = value,
            None => self.fields.push((name.to_owned(), value)),
        }
    }

    /// The package names a dependency field lists, without version constraints.
    pub fn packages(&self, name: &str) -> Vec<String> {
        self.get(name)
            .map(|value| {
                value
                    .split(',')
                    .filter_map(|entry| {
                        let entry = entry.trim();
                        let name = entry
                            .split(|character: char| character.is_whitespace() || character == '(')
                            .next()?;
                        (!name.is_empty() && name != "R").then(|| name.to_owned())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn render(&self) -> String {
        let mut text = String::new();
        for (name, value) in &self.fields {
            text.push_str(&format!("{name}: {value}\n"));
        }
        text
    }
}

/// An installed package.
#[derive(Debug)]
pub struct Installed {
    pub name: String,
    pub directory: PathBuf,
    /// The package's shared object, when it has compiled code.
    pub library: Option<PathBuf>,
    /// What writing the package's code image and typed code file reported, one line each: how
    /// many closures each compiled, or the warning that it was left out.
    pub images: Vec<String>,
}

/// How `R CMD INSTALL` installs a package.
#[derive(Clone, Debug)]
pub struct InstallOptions {
    /// Installs `tests/`, as `--install-tests` does.
    pub tests: bool,
    /// Loads the installed package in a fresh session before it replaces an older copy.
    pub test_load: bool,
    /// `--no-docs`, `--no-data`, `--no-inst`, `--no-demo`, `--no-exec` and `--no-R`, which the
    /// R-level half reads.
    pub driver_flags: Vec<String>,
    /// Writes the compiled code image beside each lazy-load database; `--ry-no-code-image` turns
    /// it off.
    pub code_image: bool,
    /// Writes the typed code file, the machine code of the package's typed functions, beside its
    /// lazy-load database; `--ry-no-typed-code` turns it off.
    pub typed_code: bool,
    /// The workload the code image is trained on before it is written (`--ry-train=`).
    pub training: Training,
}

/// The workload an install runs before it writes the package's code image, so that the image
/// carries the type feedback and tier counters the run left.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Training {
    /// Compiles every closure without running anything.
    #[default]
    None,
    /// Sources each `.R` file in the package's `tests/`.
    Tests,
    /// Runs the examples of the package's help pages.
    Examples,
    /// Sources a script.
    Script(PathBuf),
}

impl Training {
    /// Parses the value of `--ry-train=`: `tests`, `examples`, or the path of a script.
    pub fn parse(value: &str) -> Result<Training> {
        match value {
            "none" => Ok(Training::None),
            "tests" => Ok(Training::Tests),
            "examples" => Ok(Training::Examples),
            script => {
                let path = PathBuf::from(script);
                if !path.is_file() {
                    return Err(Error::Usage(format!(
                        "--ry-train takes tests, examples or the path of a script, and {script} is none of them"
                    )));
                }
                std::path::absolute(&path)
                    .map(Training::Script)
                    .map_err(io_error(&path))
            }
        }
    }
}

impl Default for InstallOptions {
    fn default() -> InstallOptions {
        InstallOptions {
            tests: false,
            test_load: true,
            driver_flags: Vec::new(),
            code_image: true,
            typed_code: true,
            training: Training::None,
        }
    }
}

/// Installs a package into `library`: a source package (a directory or a `.tar.gz`), or a binary
/// package that GNU R or ry installed before (it has a `Built:` field), which is copied as it
/// is.
pub fn install(
    home: &Path,
    package: &Path,
    library: &Path,
    options: &InstallOptions,
) -> Result<Installed> {
    fs::create_dir_all(library).map_err(io_error(library))?;
    // The R half runs in the build directory, where a relative library would name nothing.
    let library = &std::path::absolute(library).map_err(io_error(library))?;
    // Building happens outside the library, as in GNU R: a build tree inside a Cargo workspace
    // (such as a library in ry's own checkout) would make Cargo build the package as a member.
    let staging = tempdir(&std::env::temp_dir())?;
    let result = (|| {
        let directory = if package.is_dir() {
            package.to_path_buf()
        } else {
            unpack(package, &staging)?
        };
        let description_path = directory.join("DESCRIPTION");
        let description = Description::parse(
            &fs::read_to_string(&description_path).map_err(io_error(&description_path))?,
        );
        let name = description
            .get("Package")
            .ok_or_else(|| {
                Error::Package(format!(
                    "{} has no Package field",
                    description_path.display()
                ))
            })?
            .to_owned();
        if let Some(built) = description.get("Built") {
            install_binary(home, &directory, &name, built, library)
        } else {
            install_source(
                home,
                &directory,
                &name,
                description,
                library,
                &staging,
                options,
            )
        }
    })();
    drop(fs::remove_dir_all(&staging));
    result
}

/// The FNV-1a hash of `bytes`, which names a cached home the same way in every build of ry.
/// A name part unique to this process and moment, for staging files and directories that are
/// renamed into place. The process id alone is not enough: containers sharing a cache volume
/// often run with the same process id.
pub fn staging_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.subsec_nanos());
    format!("{}-{nanos:09}", std::process::id())
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn tempdir(near: &Path) -> Result<PathBuf> {
    for attempt in 0..1000u32 {
        let path = near.join(format!("ry-install-{}-{attempt}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(Error::Io(path, error)),
        }
    }
    Err(Error::Package("cannot create a staging directory".into()))
}

/// `R CMD INSTALL --build`: packs the installed package into
/// `<name>_<version>_R_<platform>.tar.gz` in the working directory, the binary package
/// `install.packages` and `R CMD INSTALL` take back.
fn package_binary(installed: &Installed) -> Result<PathBuf> {
    let description_path = installed.directory.join("DESCRIPTION");
    let description = Description::parse(
        &fs::read_to_string(&description_path).map_err(io_error(&description_path))?,
    );
    let field = |name: &str| {
        description.get(name).map(str::to_owned).ok_or_else(|| {
            Error::Package(format!(
                "{} has no {name} field",
                description_path.display()
            ))
        })
    };
    let version = field("Version")?;
    let built = field("Built")?;
    let platform = built.split(';').nth(1).map(str::trim).unwrap_or_default();
    let tarball = PathBuf::from(format!("{}_{version}_R_{platform}.tar.gz", installed.name));
    let parent = installed.directory.parent().ok_or_else(|| {
        Error::Package(format!("{} has no parent", installed.directory.display()))
    })?;
    let absolute = std::env::current_dir()
        .map_err(io_error(Path::new(".")))?
        .join(&tarball);
    run_command(
        Command::new("tar")
            .arg("-czf")
            .arg(&absolute)
            .arg("-C")
            .arg(parent)
            .arg(&installed.name),
    )?;
    Ok(tarball)
}

/// Unpacks a tarball into `staging` and returns the package directory inside it.
fn unpack(tarball: &Path, staging: &Path) -> Result<PathBuf> {
    let unpacked = staging.join("unpacked");
    fs::create_dir_all(&unpacked).map_err(io_error(&unpacked))?;
    run_command(
        Command::new("tar")
            .arg("-xf")
            .arg(tarball)
            .arg("-C")
            .arg(&unpacked),
    )?;
    let mut entries = fs::read_dir(&unpacked)
        .map_err(io_error(&unpacked))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.join("DESCRIPTION").exists());
    entries
        .next()
        .ok_or_else(|| Error::Package(format!("{} holds no package", tarball.display())))
}

fn run_command(command: &mut Command) -> Result<String> {
    let output = command
        .output()
        .map_err(|error| Error::Command(format!("{command:?}"), error.to_string()))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.success() {
        Ok(text)
    } else {
        Err(Error::Command(format!("{command:?}"), text))
    }
}

/// A binary package was built by an R that presents a version in `Built:`. GNU R refuses only
/// builds before R 3.0.0, and loads, for example, a 4.5 build under 4.6; ry does the same.
fn install_binary(
    home: &Path,
    directory: &Path,
    name: &str,
    built: &str,
    library: &Path,
) -> Result<Installed> {
    let version = built
        .trim_start_matches("R ")
        .split(';')
        .next()
        .unwrap_or("")
        .trim();
    let major: u32 = version
        .split('.')
        .next()
        .and_then(|major| major.parse().ok())
        .ok_or_else(|| {
            Error::Package(format!(
                "package '{name}' has an invalid Built field: {built}"
            ))
        })?;
    if major < 3 {
        return Err(Error::Package(format!(
            "package '{name}' was built before R 3.0.0: please re-install it"
        )));
    }
    if !built.contains(std::env::consts::ARCH) && built.contains("-") {
        let platform = built.split(';').nth(1).unwrap_or("").trim();
        if !platform.is_empty() && !platform.starts_with(std::env::consts::ARCH) {
            return Err(Error::Package(format!(
                "package '{name}' was built for {platform}"
            )));
        }
    }
    let target = library.join(name);
    replace_directory(directory, &target)?;
    let platform = Platform::of_home(home)?;
    let libs = libs_directory(&target, platform);
    let extension = platform.shlib_ext();
    let shared = libs.join(format!("{}{extension}", name.replace('.', "_")));
    let library_path = [libs.join(format!("{name}{extension}")), shared]
        .into_iter()
        .find(|path| path.exists());
    Ok(Installed {
        name: name.to_owned(),
        directory: target,
        library: library_path,
        images: Vec::new(),
    })
}

fn replace_directory(from: &Path, to: &Path) -> Result<()> {
    if to.exists() {
        fs::remove_dir_all(to).map_err(io_error(to))?;
    }
    copy_tree(from, to)
}

/// The library directories packages are found in: `library` itself, then `R_LIBS`, then the
/// R home's own library.
fn library_paths(home: &Path, library: &Path) -> Vec<PathBuf> {
    let mut paths = vec![library.to_path_buf()];
    if let Some(value) = std::env::var_os("R_LIBS") {
        paths.extend(std::env::split_paths(&value));
    }
    paths.push(home.join("library"));
    paths
}

fn find_package(paths: &[PathBuf], name: &str) -> Option<PathBuf> {
    paths
        .iter()
        .map(|path| path.join(name))
        .find(|path| path.join("DESCRIPTION").exists())
}

fn install_source(
    home: &Path,
    source: &Path,
    name: &str,
    mut description: Description,
    library: &Path,
    staging: &Path,
    options: &InstallOptions,
) -> Result<Installed> {
    // Building happens in a copy, because configure and make write into the source tree.
    let build = staging.join("build").join(name);
    copy_tree(source, &build)?;
    let staged_library = staging.join("installed");
    let target_staging = staged_library.join(name);
    fs::create_dir_all(&target_staging).map_err(io_error(&target_staging))?;
    let platform = Platform::of_home(home)?;
    let paths = library_paths(home, library);
    let src = build.join("src");
    let mut shared_object = None;
    let mut install_libs = false;
    if let Some(library_name) =
        compile_in(home, &build, name, &description, &paths, &target_staging)?
    {
        // GNU R builds a source directory in place, so its shared objects stay in `src`, where
        // `pkgbuild::compile_dll` and `pkgload::load_all` look for them after a libs-only
        // install. The build here runs in a copy, so the objects go back to the source tree.
        let source_src = source.join("src");
        if !source.starts_with(staging) && source_src.is_dir() {
            for entry in fs::read_dir(&src).map_err(io_error(&src))? {
                let path = entry.map_err(io_error(&src))?.path();
                let Some(file) = path.file_name().filter(|_| {
                    path.extension()
                        .is_some_and(|extension| Some(extension) == extension_of(platform))
                }) else {
                    continue;
                };
                let built = source_src.join(file);
                fs::copy(&path, &built).map_err(io_error(&built))?;
            }
        }
        // A package's `src/install.libs.R` installs its own libraries, and runs as R code in
        // the driver; otherwise every shared object `src` holds is installed, as GNU R does.
        if src.join("install.libs.R").exists() {
            install_libs = true;
        } else {
            let libs = libs_directory(&target_staging, platform);
            for entry in fs::read_dir(&src).map_err(io_error(&src))? {
                let path = entry.map_err(io_error(&src))?.path();
                let Some(file) = path.file_name().filter(|_| {
                    path.extension()
                        .is_some_and(|extension| Some(extension) == extension_of(platform))
                }) else {
                    continue;
                };
                fs::create_dir_all(&libs).map_err(io_error(&libs))?;
                let installed = libs.join(file);
                fs::copy(&path, &installed).map_err(io_error(&installed))?;
            }
            let symbols = src.join("symbols.rds");
            if symbols.exists() && libs.is_dir() {
                fs::copy(&symbols, libs.join("symbols.rds")).map_err(io_error(&symbols))?;
            }
        }
        shared_object = Some(library_name);
    }
    let renamed = format!("{}{}", name.replace('.', "_"), platform.shlib_ext());
    // `tools:::.install_package_description` copies the build's DESCRIPTION and adds `Built:`,
    // so the field that marks an installation as ry's goes in first.
    description.set("RyBuilt", env!("CARGO_PKG_VERSION").to_owned());
    description.set("RyAbi", NATIVE_ABI.to_string());
    write(&build.join("DESCRIPTION"), &description.render())?;
    let target = library.join(name);
    let driver = staging.join("install.R");
    write(&driver, INSTALL_DRIVER)?;
    let mut driver_arguments = vec![
        build.display().to_string(),
        staged_library.display().to_string(),
        target.display().to_string(),
    ];
    driver_arguments.extend(options.driver_flags.iter().cloned());
    if options.tests {
        driver_arguments.push("--install-tests".into());
    }
    if install_libs {
        driver_arguments.push("--install-libs".into());
    }
    let r_libs =
        std::env::join_paths(std::iter::once(staged_library.clone()).chain(paths.iter().cloned()))
            .map(|joined| joined.to_string_lossy().into_owned())
            .unwrap_or_default();
    run_r(home, &build, &driver, &driver_arguments, &r_libs).map_err(|error| {
        Error::Package(format!(
            "installing the R code of package '{name}' failed\n{error}"
        ))
    })?;
    let images = if options.code_image || options.typed_code {
        write_code_image(
            home,
            staging,
            &build,
            name,
            &staged_library,
            &r_libs,
            options,
        )
    } else {
        Vec::new()
    };
    if options.test_load {
        let check = staging.join("test-load.R");
        write(
            &check,
            "arguments <- commandArgs(TRUE)\ntools:::.test_load_package(arguments[[1L]], arguments[[2L]])\n",
        )?;
        run_r(
            home,
            staging,
            &check,
            &[name.to_owned(), staged_library.display().to_string()],
            &r_libs,
        )
        .map_err(|error| Error::Package(format!("loading failed for package '{name}'\n{error}")))?;
    }
    if target.exists() {
        fs::remove_dir_all(&target).map_err(io_error(&target))?;
    }
    fs::rename(&target_staging, &target)
        .or_else(|_| {
            copy_tree(&target_staging, &target).map_err(|error| io::Error::other(error.to_string()))
        })
        .map_err(io_error(&target))?;
    Ok(Installed {
        name: name.to_owned(),
        library: shared_object.and_then(|file| {
            [file, renamed]
                .into_iter()
                .map(|file| libs_directory(&target, platform).join(file))
                .find(|path| path.exists())
        }),
        directory: target,
        images,
    })
}

/// Writes the code image and the typed code file of the package `name` staged in
/// `staged_library`, as `options` asks, in a fresh session that loads it, trains on
/// `options.training`, and compiles every closure of its lazy-load database. Both speed up the
/// package's first calls but are not part of what the package means, so a failure leaves the
/// package without them and turns into a warning. Returns one report line per file written.
fn write_code_image(
    home: &Path,
    staging: &Path,
    build: &Path,
    name: &str,
    staged_library: &Path,
    r_libs: &str,
    options: &InstallOptions,
) -> Vec<String> {
    let driver = staging.join("code-image.R");
    let training = match &options.training {
        Training::None => "none".to_owned(),
        Training::Tests => "tests".to_owned(),
        Training::Examples => "examples".to_owned(),
        Training::Script(path) => path.display().to_string(),
    };
    let written = write(&driver, CODE_IMAGE_DRIVER).and_then(|()| {
        run_r(
            home,
            staging,
            &driver,
            &[
                name.to_owned(),
                staged_library.display().to_string(),
                build.display().to_string(),
                training,
                if options.code_image {
                    "image"
                } else {
                    "no-image"
                }
                .to_owned(),
                if options.typed_code {
                    "typed"
                } else {
                    "no-typed"
                }
                .to_owned(),
            ],
            r_libs,
        )
    });
    match written {
        Ok(output) => output
            .lines()
            .filter(|line| line.starts_with("typed code: ") || line.starts_with("code image: "))
            .map(str::to_owned)
            .collect(),
        Err(error) => vec![format!(
            "Warning: the code image of '{name}' was not written\n{error}"
        )],
    }
}

/// Builds the compiled code of the package source tree at `package` in place, against ry's R
/// home `home`, as `R CMD INSTALL --libs-only` builds it but without installing anything: its
/// `configure` script runs, then `src/` is compiled into `src/<package><ext>`, which `ry load`
/// then loads. The headers of the packages in `LinkingTo` are searched for in `libraries`, the
/// session's library paths, and then in the home's own library.
pub fn compile(home: &Path, package: &Path, libraries: &[PathBuf]) -> Result<()> {
    let description_path = package.join("DESCRIPTION");
    let description = Description::parse(
        &fs::read_to_string(&description_path).map_err(io_error(&description_path))?,
    );
    let name = description
        .get("Package")
        .ok_or_else(|| {
            Error::Package(format!(
                "{} has no Package field",
                description_path.display()
            ))
        })?
        .to_owned();
    // `configure` scripts may write into `R_PACKAGE_DIR`, which an installation keeps and a load
    // has no use for.
    let target = tempdir(&std::env::temp_dir())?;
    let mut paths = libraries.to_vec();
    paths.push(home.join("library"));
    let built = compile_in(home, package, &name, &description, &paths, &target);
    let removed = fs::remove_dir_all(&target).map_err(io_error(&target));
    built.and(removed)
}

/// Runs the `configure` script of the source tree `build` and compiles its `src/`, returning the
/// name of the shared object the package's name gives it, or `None` when it has no `src/`.
fn compile_in(
    home: &Path,
    build: &Path,
    name: &str,
    description: &Description,
    paths: &[PathBuf],
    target: &Path,
) -> Result<Option<String>> {
    let platform = Platform::of_home(home)?;
    let environment = build_environment(home, platform, name, target, paths)?;
    let src = build.join("src");
    // Objects that an earlier in-place build left in `src/` (`ry load`, or the copy of such a tree
    // that an install builds) hold the inline accessors of the headers they were compiled
    // against, and make rebuilds only what the sources outdate, so objects from other headers
    // than this ry's go first. The stamp names the headers' binary interface (`NATIVE_ABI`).
    let stamp = src.join(ABI_STAMP);
    let current = NATIVE_ABI.to_string();
    if src.is_dir() {
        match fs::read_to_string(&stamp) {
            Ok(text) if text.trim() == current => {}
            Ok(_) => remove_build_products(&src)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => remove_build_products(&src)?,
            Err(error) => return Err(Error::Io(stamp, error)),
        }
    }
    if let Some(configure) = platform.build_file(build, "configure") {
        run_command(
            Command::new("sh").arg(&configure).current_dir(build).envs(
                environment
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            ),
        )
        .map_err(|error| {
            Error::Package(format!(
                "configuration failed for package '{name}'\n{error}"
            ))
        })?;
    }
    if !src.is_dir() {
        return Ok(None);
    }
    let include_flags: Vec<String> = description
        .packages("LinkingTo")
        .iter()
        .filter_map(|dependency| find_package(paths, dependency))
        .map(|directory| format!("-I\"{}\"", directory.join("include").display()))
        .collect();
    // GNU R links `<package><ext>` with the package name as it is: a package whose name has a
    // dot renames the result in its Makevars (data.table's `mv $(SHLIB) data_table.dll`).
    let library_name = format!("{name}{}", platform.shlib_ext());
    if let Some(makefile) = platform.build_file(&src, "Makefile") {
        run_make(
            Command::new("make")
                .arg("-f")
                .arg(&makefile)
                .current_dir(&src)
                .envs(
                    environment
                        .iter()
                        .map(|(key, value)| (key.as_str(), value.as_str())),
                ),
        )
        .map_err(|error| {
            Error::Package(format!("compilation failed for package '{name}'\n{error}"))
        })?;
    } else {
        shlib(home, &src, &[], Some(&library_name), &include_flags, &[]).map_err(|error| {
            Error::Package(format!("compilation failed for package '{name}'\n{error}"))
        })?;
    }
    write(&stamp, &current)?;
    Ok(Some(library_name))
}

/// The file in a package's `src/` that names the binary interface of the headers its objects were
/// compiled against.
const ABI_STAMP: &str = ".ry-abi";

/// Deletes the objects and shared libraries under `directory`. Static libraries stay, because a
/// source package may ship one prebuilt.
fn remove_build_products(directory: &Path) -> Result<()> {
    for entry in fs::read_dir(directory).map_err(io_error(directory))? {
        let path = entry.map_err(io_error(directory))?.path();
        if path.is_dir() {
            remove_build_products(&path)?;
        } else if path.extension().is_some_and(|extension| {
            ["o", "so", "dll", "dylib", "sl"]
                .iter()
                .any(|known| extension == *known)
        }) {
            fs::remove_file(&path).map_err(io_error(&path))?;
        }
    }
    Ok(())
}

/// Runs an R file on ry's interpreter through the home's `bin/R`, in `directory`, with
/// `R_LIBS` set to `r_libs`, and returns its output or the output of the failed run.
fn run_r(
    home: &Path,
    directory: &Path,
    file: &Path,
    arguments: &[String],
    r_libs: &str,
) -> Result<String> {
    let platform = Platform::of_home(home)?;
    let front_end = if platform == Platform::Windows {
        home.join("bin").join("R.exe")
    } else {
        home.join("bin").join("R")
    };
    run_command(
        Command::new(front_end)
            .args(["--vanilla", "--no-echo", "-f"])
            .arg(file)
            .arg("--args")
            .args(arguments)
            .current_dir(directory)
            .env("R_LIBS", r_libs)
            .env("R_TESTS", "")
            .env("R_ARCH", platform.arch())
            .env("SHLIB_EXT", platform.shlib_ext())
            .env("LC_COLLATE", "C"),
    )
}

/// Where a package's shared objects go: `libs/`, or `libs/x64/` on Windows.
fn libs_directory(package: &Path, platform: Platform) -> PathBuf {
    package.join(format!("libs{}", platform.arch()))
}

fn extension_of(platform: Platform) -> Option<&'static OsStr> {
    Some(OsStr::new(platform.shlib_ext().trim_start_matches('.')))
}

/// `directory` put in front of the search path `inherited`.
fn path_with(directory: &Path, inherited: &OsStr) -> Result<String> {
    std::env::join_paths(
        std::iter::once(directory.to_path_buf()).chain(std::env::split_paths(inherited)),
    )
    .map(|joined| joined.to_string_lossy().into_owned())
    .map_err(|error| {
        Error::Package(format!(
            "cannot put {} on PATH: {error}",
            directory.display()
        ))
    })
}

/// A path as make and the shell read it. Both take a backslash for an escape, so Windows paths
/// use forward slashes, which Windows accepts too.
fn shell_path(path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text
    }
}

/// The environment `configure` and `make` run in, as GNU R's installer sets it.
fn build_environment(
    home: &Path,
    platform: Platform,
    name: &str,
    target: &Path,
    paths: &[PathBuf],
) -> Result<BTreeMap<String, String>> {
    let mut environment = BTreeMap::new();
    environment.insert(
        "PATH".to_owned(),
        path_with(
            &home.join("bin"),
            &std::env::var_os("PATH").unwrap_or_default(),
        )?,
    );
    environment.insert("R_HOME".to_owned(), shell_path(home));
    environment.insert("R_ARCH".to_owned(), platform.arch().to_owned());
    environment.insert("R_PACKAGE_NAME".to_owned(), name.to_owned());
    environment.insert("R_PACKAGE_DIR".to_owned(), shell_path(target));
    environment.insert(
        "R_INCLUDE_DIR".to_owned(),
        shell_path(&home.join("include")),
    );
    let libraries: Vec<String> = paths.iter().map(|path| shell_path(path)).collect();
    let libraries = std::env::join_paths(&libraries)
        .map_err(|error| Error::Package(format!("cannot join library paths: {error}")))?;
    environment.insert(
        "R_LIBS".to_owned(),
        libraries.to_string_lossy().into_owned(),
    );
    Ok(environment)
}

/// What the C++ standard in `Makevars` (`CXX_STD = CXX17`) selects, as `CXX` and its flags.
fn cxx_standard(makevars: &str) -> Option<String> {
    makevars.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name.trim() == "CXX_STD")
            .then(|| value.trim().to_owned())
            .filter(|value| value.starts_with("CXX") && value.len() > 3)
    })
}

/// Compiles the sources in `directory` into a shared object, as `R CMD SHLIB` does: `make` with
/// the package's `Makevars`, the R home's `Makeconf` and `shlib.mk`. With no `files`, every
/// C, C++ and Fortran source in the directory is compiled, unless `Makevars` names its own
/// `OBJECTS`. `link_flags` (`-l`, `-L` and archives) are added to the link line.
pub fn shlib(
    home: &Path,
    directory: &Path,
    files: &[String],
    output: Option<&str>,
    include_flags: &[String],
    link_flags: &[String],
) -> Result<PathBuf> {
    let platform = Platform::of_home(home)?;
    let makevars = platform.build_file(directory, "Makevars");
    let makevars_text = makevars
        .as_ref()
        .map(|path| fs::read_to_string(path).unwrap_or_default())
        .unwrap_or_default();
    let sources: Vec<String> = if files.is_empty() {
        let mut found: Vec<String> = fs::read_dir(directory)
            .map_err(io_error(directory))?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| {
                Path::new(name).extension().is_some_and(|extension| {
                    matches!(
                        extension.to_str(),
                        Some("c" | "cc" | "cpp" | "cxx" | "f" | "f90" | "f95")
                    )
                })
            })
            .collect();
        found.sort();
        found
    } else {
        files.to_vec()
    };
    let objects: Vec<String> = sources
        .iter()
        .filter_map(|source| {
            let (stem, extension) = source.rsplit_once('.')?;
            matches!(
                extension,
                "c" | "cc" | "cpp" | "cxx" | "f" | "f90" | "f95" | "m" | "o"
            )
            .then(|| format!("{stem}.o"))
        })
        .collect();
    let has = |extensions: &[&str]| {
        sources.iter().any(|source| {
            source
                .rsplit_once('.')
                .is_some_and(|(_, extension)| extensions.contains(&extension))
        })
    };
    let cxx = has(&["cc", "cpp", "cxx"]) || makevars_text.contains("CXX_STD");
    let fortran = has(&["f", "f90", "f95"]);
    let output = output.map_or_else(
        || {
            let stem = sources
                .first()
                .and_then(|source| source.rsplit_once('.').map(|(stem, _)| stem.to_owned()))
                .unwrap_or_else(|| "shlib".to_owned());
            format!("{stem}{}", platform.shlib_ext())
        },
        str::to_owned,
    );
    let mut command = Command::new("make");
    command.current_dir(directory);
    // On Windows `R CMD SHLIB` runs in the environment `Rcmd.exe` sets from `etc/Rcmd_environ`,
    // which puts Rtools ahead of other toolchains on `PATH`. Building base R calls this without
    // the front end, and another toolchain's `as` rejects the flags Rtools' GCC passes it.
    let r_home = home.display().to_string().replace('\\', "/");
    let environment = command_environment(home, |name| {
        if name == "R_HOME" {
            Some(r_home.clone())
        } else {
            std::env::var(name).ok()
        }
    })?;
    let search_path = environment
        .iter()
        .rfind(|(name, _)| name == "PATH")
        .map(|(_, value)| OsString::from(value))
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    command.envs(environment);
    if let Some(makevars) = &makevars {
        command.arg("-f").arg(makevars);
    }
    command.arg("-f").arg(home.join("etc/Makeconf"));
    if let Some(site) = site_makevars(home) {
        command.arg("-f").arg(site);
    }
    command.arg("-f").arg(home.join("share/make/shlib.mk"));
    // The user's Makevars comes last so it overrides the toolchain, as in GNU R; pkgbuild hides
    // the compilers by pointing `R_MAKEVARS_USER` at one that sets `CC = test`.
    if let Some(user) = user_makevars() {
        command.arg("-f").arg(user);
    }
    command.arg(format!("SHLIB={output}"));
    if !makevars_text.lines().any(|line| {
        line.split_once('=')
            .is_some_and(|(name, _)| name.trim().trim_end_matches(['+', ':']) == "OBJECTS")
    }) {
        command.arg(format!("OBJECTS={}", objects.join(" ")));
    }
    if let Some(standard) = cxx_standard(&makevars_text) {
        command.arg(format!("CXX=$({standard}) $({standard}STD)"));
        command.arg(format!("CXXFLAGS=$({standard}FLAGS)"));
        command.arg(format!("CXXPICFLAGS=$({standard}PICFLAGS)"));
        command.arg(format!("SHLIB_CXXLD=$({standard}) $({standard}STD)"));
    }
    let linker = if cxx {
        "$(SHLIB_CXXLD) $(SHLIB_CXXLDFLAGS) $(LDFLAGS)"
    } else if fortran {
        "$(SHLIB_FCLD) $(SHLIB_FCLDFLAGS) $(LDFLAGS)"
    } else {
        "$(SHLIB_LD) $(SHLIB_LDFLAGS) $(LDFLAGS)"
    };
    command.arg(format!("SHLIB_LINK={linker}"));
    let mut library_additions = Vec::new();
    if fortran {
        library_additions.push("$(FLIBS)".to_owned());
    }
    library_additions.extend(link_flags.iter().cloned());
    if !library_additions.is_empty() {
        command.arg(format!("SHLIB_LIBADD={}", library_additions.join(" ")));
    }
    if !include_flags.is_empty() {
        command.arg(format!("CLINK_CPPFLAGS={}", include_flags.join(" ")));
    }
    command.env("R_HOME", home);
    command.env("PATH", path_with(&home.join("bin"), &search_path)?);
    run_make(&mut command)?;
    Ok(directory.join(output))
}

/// Runs `make` with one job per processor unless `MAKEFLAGS` sets its own flags. GNU R builds
/// with one job, and a package with many sources (Matrix: about 130 s serially, 33 s with four
/// jobs) spends nearly its whole installation compiling. A Makevars that misses a dependency
/// between its targets fails only in parallel, so a failed parallel build runs again with one
/// job, which reuses the objects already built and reports the serial build's error.
fn run_make(command: &mut Command) -> Result<String> {
    let jobs = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    if jobs == 1 || std::env::var_os("MAKEFLAGS").is_some_and(|flags| !flags.is_empty()) {
        return run_command(command);
    }
    command.env("MAKEFLAGS", format!("-j{jobs}"));
    run_command(command).or_else(|_parallel_failure| {
        command.env_remove("MAKEFLAGS");
        run_command(command)
    })
}

/// The site Makevars GNU R reads after `Makeconf`: `R_MAKEVARS_SITE`, else `etc/Makevars.site`.
fn site_makevars(home: &Path) -> Option<PathBuf> {
    match std::env::var_os("R_MAKEVARS_SITE") {
        Some(path) if !path.is_empty() => Some(PathBuf::from(path)),
        _ => Some(home.join("etc/Makevars.site")).filter(|path| path.exists()),
    }
}

/// The user Makevars GNU R reads last: `R_MAKEVARS_USER`, else `~/.R/Makevars-<platform>`, else
/// `~/.R/Makevars`.
fn user_makevars() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("R_MAKEVARS_USER").filter(|path| !path.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let directory = PathBuf::from(std::env::var_os("HOME")?).join(".R");
    let platform = std::env::var("R_PLATFORM")
        .ok()
        .filter(|platform| !platform.is_empty());
    platform
        .map(|platform| directory.join(format!("Makevars-{platform}")))
        .into_iter()
        .chain([directory.join("Makevars")])
        .find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_image_needs_no_write_access_to_the_base_tree() {
        let base = std::env::temp_dir().join(format!("ry-read-only-base-{}", std::process::id()));
        fs::create_dir_all(&base).expect("temporary base tree");
        let image = base.join("ry-start.image");
        let mut permissions = fs::metadata(&base).expect("base metadata").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&base, permissions.clone()).expect("read-only base");
        let result =
            rewrite_stale_image(&image, &base, || true, || panic!("wrote a current image"));
        let lock_created = base.join(".start-image.lock").exists();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&base, permissions).expect("writable base");
        fs::remove_dir_all(&base).expect("remove temporary base tree");
        assert!(result.is_ok());
        assert!(!lock_created, "checking a current image created the lock");
    }

    #[test]
    fn stale_image_is_rewritten_once_under_the_lock() {
        let base = std::env::temp_dir().join(format!("ry-stale-base-{}", std::process::id()));
        fs::create_dir_all(&base).expect("temporary base tree");
        let image = base.join("ry-start.image");
        let checks = std::cell::Cell::new(0);
        let mut writes = 0;
        let result = rewrite_stale_image(
            &image,
            &base,
            || {
                checks.set(checks.get() + 1);
                false
            },
            || {
                writes += 1;
                Ok(())
            },
        );
        let lock_created = base.join(".start-image.lock").exists();
        fs::remove_dir_all(&base).expect("remove temporary base tree");
        assert!(result.is_ok());
        assert_eq!((checks.get(), writes), (2, 1));
        assert!(lock_created);
    }

    #[test]
    fn descriptions_parse_continuations_and_dependencies() {
        let description = Description::parse(
            "Package: demo\nLinkingTo: Rcpp (>= 1.0),\n    cpp11\nImports: R (>= 4.0), utils\n",
        );
        assert_eq!(description.get("Package"), Some("demo"));
        assert_eq!(description.packages("LinkingTo"), ["Rcpp", "cpp11"]);
        assert_eq!(description.packages("Imports"), ["utils"]);
    }

    #[test]
    fn rscript_version_is_one_line_like_gnu_r() -> Result<()> {
        let home = std::env::temp_dir().join(format!("ry-version-{}", std::process::id()));
        let base = home.join("library/base");
        fs::create_dir_all(&base).map_err(io_error(&base))?;
        let description = base.join("DESCRIPTION");
        fs::write(
            &description,
            "Package: base\nVersion: 4.5.1\nBuilt: R 4.5.1; ; 2025-06-13; unix\n",
        )
        .map_err(io_error(&description))?;
        let text = version_text(&home, true);
        fs::remove_dir_all(&home).map_err(io_error(&home))?;
        let text = text?;
        assert_eq!(text.lines().count(), 1);
        assert!(text.starts_with("Rscript (R) version 4.5.1 ("), "{text}");
        Ok(())
    }

    #[test]
    fn the_cxx_standard_comes_from_makevars() {
        assert_eq!(cxx_standard("CXX_STD = CXX17\n"), Some("CXX17".to_owned()));
        assert_eq!(cxx_standard("PKG_LIBS = -lz\n"), None);
    }

    /// An excerpt of the `etc/Makeconf` of CRAN's R 4.5 for Apple silicon.
    const CRAN_MACOS_MAKECONF: &str = "\
R_ARCH =
CC = clang -arch arm64
CXX = clang++ -arch arm64 -std=gnu++17
CXX17 = clang++ -arch arm64
CPPFLAGS = -I/opt/R/arm64/include
LDFLAGS = -L/opt/R/arm64/lib
FC = /opt/gfortran/bin/gfortran -mtune=native
FLIBS =  -L/opt/gfortran/lib/gcc/aarch64-apple-darwin20.0/14.2.0 \\
 -L/opt/gfortran/lib -lgfortran -lemutls_w -lheapt_w -lquadmath
BLAS_LIBS = -L\"$(R_HOME)/lib$(R_ARCH)\" -lRblas
LAPACK_LIBS = -L\"$(R_HOME)/lib$(R_ARCH)\" -lRlapack
SHLIB_OPENMP_CFLAGS =
\tthis line is a recipe = and is skipped
";

    #[test]
    fn a_macos_toolchain_comes_from_gnu_r_makeconf() {
        let home = Path::new("/Library/Frameworks/R.framework/Resources");
        let toolchain = Toolchain::from_makeconf(CRAN_MACOS_MAKECONF, home);
        assert_eq!(toolchain.cc, "clang -arch arm64");
        assert_eq!(toolchain.cxx, "clang++ -arch arm64");
        assert_eq!(toolchain.fc, "/opt/gfortran/bin/gfortran -mtune=native");
        assert_eq!(
            toolchain.flibs,
            "-L/opt/gfortran/lib/gcc/aarch64-apple-darwin20.0/14.2.0 -L/opt/gfortran/lib \
             -lgfortran -lemutls_w -lheapt_w -lquadmath"
        );
        assert_eq!(
            toolchain.blas_libs,
            "-L\"/Library/Frameworks/R.framework/Resources/lib\" -lRblas"
        );
        assert_eq!(toolchain.cppflags, "-I/opt/R/arm64/include");
        assert_eq!(toolchain.ldflags, "-L/opt/R/arm64/lib");
        assert_eq!(toolchain.openmp, "", "Apple's clang has no OpenMP");
    }

    #[test]
    fn bare_blas_and_lapack_link_the_versioned_files_on_linux() {
        let bare = Toolchain {
            blas_libs: "-lblas".into(),
            lapack_libs: "-llapack".into(),
            ..Toolchain::default()
        };
        let versioned = versioned_linear_algebra(&bare);
        if cfg!(target_os = "linux") {
            assert_eq!(versioned.blas_libs, "-l:libblas.so.3");
            assert_eq!(versioned.lapack_libs, "-l:liblapack.so.3");
        } else {
            assert_eq!(versioned.blas_libs, "-lblas");
        }
        let located = Toolchain {
            blas_libs: "-L/nix/store/def-blas-3/lib -lblas".into(),
            ..bare
        };
        assert_eq!(
            versioned_linear_algebra(&located).blas_libs,
            "-L/nix/store/def-blas-3/lib -lblas"
        );
    }

    #[test]
    fn a_linux_toolchain_links_the_blas_and_lapack_gnu_r_makeconf_names() {
        let home = Path::new("/nix/store/abc-R-4.5.2/lib/R");
        let nix = "BLAS_LIBS = -L/nix/store/def-blas-3/lib -lblas\n\
                   LAPACK_LIBS = -L/nix/store/ghi-lapack-3/lib -llapack\n";
        let toolchain = Toolchain::default().with_makeconf_libraries(nix, home);
        assert_eq!(toolchain.blas_libs, "-L/nix/store/def-blas-3/lib -lblas");
        assert_eq!(
            toolchain.lapack_libs,
            "-L/nix/store/ghi-lapack-3/lib -llapack"
        );
        assert_eq!(toolchain.cc, Toolchain::default().cc);
        let internal = "BLAS_LIBS = -L\"$(R_HOME)/lib$(R_ARCH)\" -lRblas\nLAPACK_LIBS =\n";
        let toolchain = Toolchain::default().with_makeconf_libraries(internal, home);
        assert_eq!(
            toolchain.blas_libs,
            "-L\"/nix/store/abc-R-4.5.2/lib/R/lib\" -lRblas"
        );
        assert_eq!(toolchain.lapack_libs, "");
        let toolchain = Toolchain::default().with_makeconf_libraries("CC = gcc\n", home);
        assert_eq!(toolchain.blas_libs, "-lblas");
        assert_eq!(toolchain.lapack_libs, "-llapack");
    }

    /// What `make_assignments` and `expand_make` give each expression in each makefile, with
    /// `a.mk` and `self.mk` there to include. The rows from the differential harness against
    /// GNU make are pinned here: `:=` expands once, `+=` on it expands the appended text at once,
    /// `$$` survives a simple assignment, `$A` names the one-letter variable `A`, an empty append
    /// adds no space, a run of continuation lines collapses to one space, and a trailing `$`
    /// stays.
    #[test]
    fn make_expansion_follows_gnu_make() {
        const SELF_INCLUDING: &str = "A += x\ninclude self.mk\n";
        let appends = "A = x\nA += y\nB ?= $(A) ${C}\nB ?= no\nLOOP = $(LOOP)\n";
        let nested = "STD = 17\nCXX17 = clang++\nPADDED = 17 # the blank before # stays\n";
        let simple = "A = x # c\nB = $(A)y\nS := $(B) $$Q\nB = changed\nT := $(S)\nT += $(B)\n\
                      U += u\nU := $(U)v\nR_HOME = ignored\n";
        // A file that includes itself ends at the depth bound instead of recursing forever.
        let depth_bound = ["x"; 33].join(" ");
        let cases = [
            (appends, "$(B)", "x y "),
            (appends, "$(LOOP) $$ $(R_HOME)", " $ /My R"),
            (nested, "$(CXX$(STD))", "clang++"),
            (nested, "$(CXX$(PADDED))", ""),
            (nested, "-L\"$(R_HOME)/lib\"", "-L\"/My R/lib\""),
            (
                simple,
                "[$(S)] [$(T)] [$(U)]",
                "[x y $Q] [x y $Q changed] [uv]",
            ),
            (simple, "[$Ax] [$(R_HOME)]", "[x x] [/My R]"),
            (
                "A := x\nA += $(NONE)\nB = $$ \\\n    \\\n   \nB := $B17\nC := x$$$\n",
                "[$(A)] [$(B)] [$(C)]",
                "[x] [$ 17] [x$$]",
            ),
            // Each self-reference expands to nothing once, so a value that repeats one is linear
            // in its length rather than exponential.
            ("A = $(A)$(A)$(A)$(A)$(A)$(A)$(A)$(A)\n", "$(A)", ""),
            // An `=` in the comment after an `include` does not make the line an assignment.
            ("include a.mk # sets A=1\n", "$(A)", "1"),
            (SELF_INCLUDING, "$(A)", depth_bound.as_str()),
        ];
        for (makefile, expression, expected) in cases {
            let variables = make_assignments(makefile, "/My R", &mut |name| match name {
                "a.mk" => Some("A = 1\n".to_owned()),
                "self.mk" => Some(SELF_INCLUDING.to_owned()),
                _ => None,
            });
            assert_eq!(
                expand_make(expression, &variables),
                expected,
                "{expression} in\n{makefile}"
            );
        }
    }

    /// The variable names the generated makefiles assign. None is one of make's built-in
    /// variables, and `X` is one letter, so `$X` refers to it.
    const MAKE_NAMES: [&str; 5] = ["RA", "RB", "RC", "RAB", "X"];

    /// Generates makefiles from a seed, each with up to two included files, runs each through
    /// GNU make with `$(info ...)` lines that print every variable, and requires
    /// `make_assignments` and `expand_make` to print the same. A makefile make rejects (a
    /// recursive variable) is skipped, but ry must still expand it without hanging.
    #[test]
    fn make_expansion_agrees_with_gnu_make() {
        if Command::new("make").arg("--version").output().is_err() {
            eprintln!("skipping: GNU make is not installed");
            return;
        }
        let home = "/r h";
        let mut compared = 0usize;
        let mut total = 0usize;
        syntax::testing::for_each_seed(300, |seed| {
            let mut random = SplitMix64(seed);
            // `b.mk` includes nothing, so the includes never form a cycle.
            let parts = [
                ("a.mk", random_makefile(&mut random, &["b.mk"])),
                ("b.mk", random_makefile(&mut random, &[])),
            ];
            let makefile = random_makefile(&mut random, &["a.mk", "b.mk"]);
            let directory =
                std::env::temp_dir().join(format!("ry-rcmd-make-{}-{seed}", std::process::id()));
            fs::create_dir_all(&directory).expect("create the makefile directory");
            for (name, text) in &parts {
                fs::write(directory.join(name), text).expect("write an included makefile");
            }
            let variables = make_assignments(&makefile, home, &mut |path| {
                parts
                    .iter()
                    .find(|(name, _)| *name == path)
                    .map(|(_, text)| text.clone())
            });
            let ours: String = MAKE_NAMES
                .iter()
                .chain(&["R_HOME", "UNSET"])
                .map(|name| {
                    let value = variables.get(*name).map_or("", String::as_str);
                    format!("{name}=[{}]\n", expand_make(value, &variables))
                })
                .collect();
            total += 1;
            let names = MAKE_NAMES.iter().chain(&["R_HOME", "UNSET"]).copied();
            let theirs = gnu_make_info(&makefile, &directory, home, names);
            fs::remove_dir_all(&directory).expect("remove the makefile directory");
            let Some(theirs) = theirs else {
                return;
            };
            compared += 1;
            let shown: String = parts
                .iter()
                .map(|(name, text)| format!("{name}:\n{text}"))
                .collect();
            assert_eq!(ours, theirs, "makefile:\n{makefile}{shown}");
        });
        assert!(
            compared * 2 >= total,
            "GNU make rejected {} of {total} makefiles, so the harness compares too few",
            total - compared
        );
    }

    /// GNU R's own `Makeconf`, when GNU R is installed, expands as make expands it.
    #[test]
    fn gnu_r_makeconf_agrees_with_gnu_make() {
        let Some(path) = Command::new("R")
            .arg("RHOME")
            .output()
            .ok()
            .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
            .map(|home| home.join("etc/Makeconf"))
            .filter(|path| path.is_file())
        else {
            eprintln!("skipping: GNU R is not installed");
            return;
        };
        // R CMD sets `R_SHARE_DIR`, by which `Makeconf` names the `vars.mk` it includes.
        let Some(share) = Command::new("Rscript")
            .args(["-e", "cat(R.home('share'))"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        else {
            eprintln!("skipping: Rscript is not installed or failed");
            return;
        };
        let text = format!(
            "R_SHARE_DIR = {share}\n{}",
            fs::read_to_string(&path).expect("Makeconf is readable")
        );
        let home = "/r h";
        let variables = make_assignments(&text, home, &mut |path| fs::read_to_string(path).ok());
        assert!(
            variables.contains_key("R_PKGS_BASE"),
            "the included vars.mk was not read"
        );
        let ours: String = variables
            .iter()
            .map(|(name, value)| format!("{name}=[{}]\n", expand_make(value, &variables)))
            .collect();
        let theirs = gnu_make_info(
            &text,
            &std::env::temp_dir(),
            home,
            variables.keys().map(String::as_str),
        )
        .expect("make reads GNU R's Makeconf");
        assert_eq!(ours, theirs);
    }

    /// Arbitrary text never panics the parser or the expander, and expansion ends.
    #[test]
    fn arbitrary_makefiles_never_break_expansion() {
        syntax::testing::for_each_seed(500, |seed| {
            let mut random = SplitMix64(seed);
            let alphabet = [
                "$", "(", ")", "{", "}", "=", ":", "+", "?", "#", "\\", "\n", " ", "\t", "A", "RA",
                "é",
            ];
            let text: String = (0..random.below(80))
                .map(|_| alphabet[random.below(alphabet.len())])
                .collect();
            let variables = make_assignments(&text, "/r", &mut |_| None);
            for value in variables.values().chain([&text]) {
                expand_make(value, &variables);
            }
        });
    }

    use syntax::testing::SplitMix64;

    /// A makefile of assignments, comments and blank lines, and lines including the files
    /// named in `includes` (which must exist, except through `-include` and `sinclude`).
    fn random_makefile(random: &mut SplitMix64, includes: &[&str]) -> String {
        let operators = ["=", ":=", "::=", "+=", "?="];
        let mut makefile = String::new();
        for _ in 0..1 + random.below(8) {
            match random.below(14) {
                0 => makefile.push_str("# a comment \\\n  continued\n"),
                1 => makefile.push('\n'),
                2 | 3 if !includes.is_empty() => {
                    let name = includes[random.below(includes.len())];
                    let line = match random.below(5) {
                        0 => format!("include {name}"),
                        1 => format!("-include {name} missing.mk"),
                        2 => format!("sinclude $(UNSET){name} # a comment"),
                        // A reference to a variable whose text may name the file.
                        3 => format!("  include $(UNSET) {name}"),
                        _ => format!("include {name}\\\n  {name}"),
                    };
                    makefile.push_str(&line);
                    makefile.push('\n');
                }
                _ => {
                    let name = MAKE_NAMES[random.below(MAKE_NAMES.len())];
                    let operator = operators[random.below(operators.len())];
                    let space = if random.chance(1, 2) { " " } else { "" };
                    makefile.push_str(&format!("{name}{space}{operator}{space}"));
                    makefile.push_str(&random_make_value(random, 2));
                    if random.chance(1, 4) {
                        makefile.push_str(" # trailing comment");
                    }
                    makefile.push('\n');
                }
            }
        }
        makefile
    }

    fn random_make_value(random: &mut SplitMix64, depth: usize) -> String {
        let reference_names = ["RA", "RB", "RC", "RAB", "X", "R_HOME", "UNSET"];
        let mut value = String::new();
        for _ in 0..random.below(5) {
            match random.below(if depth == 0 { 6 } else { 9 }) {
                0 => value.push_str(["x", "-I/p", "17", "\"a b\"", "A", "B"][random.below(6)]),
                1 => value.push_str(["  ", " ", "\t"][random.below(3)]),
                2 => value.push_str("$$"),
                3 => value.push_str("$X"),
                4 => value.push_str(" \\\n   "),
                5 => value.push_str(["$A", "$"][random.below(2)]),
                6 | 7 => {
                    let name = reference_names[random.below(reference_names.len())];
                    match random.chance(1, 2) {
                        true => value.push_str(&format!("$({name})")),
                        false => value.push_str(&format!("${{{name}}}")),
                    }
                }
                _ => {
                    let inner = random_make_value(random, depth - 1);
                    value.push_str(&format!(
                        "$(R{})",
                        inner.replace(['(', ')', '#', '\\', '\n'], "")
                    ));
                }
            }
        }
        // A trailing backslash would continue the line.
        while value.ends_with('\\') {
            value.pop();
        }
        value
    }

    /// What GNU make prints for each of `names` in `makefile`, or `None` when make rejects
    /// the makefile.
    fn gnu_make_info<'a>(
        makefile: &str,
        directory: &Path,
        home: &str,
        names: impl Iterator<Item = &'a str>,
    ) -> Option<String> {
        use std::io::Write;
        let info: String = names
            .map(|name| format!("$(info {name}=[$({name})])\n"))
            .collect();
        let mut child = Command::new("make")
            .args(["-s", "--no-print-directory", "-f", "-"])
            .current_dir(directory)
            .arg(format!("R_HOME={home}"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("make starts");
        child
            .stdin
            .take()
            .expect("make has a stdin")
            .write_all(format!("{makefile}{info}all: ;@:\n").as_bytes())
            .expect("make reads the makefile");
        let output = child.wait_with_output().expect("make finishes");
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    #[test]
    fn windows_homes_build_dlls_under_libs_x64() {
        let root = std::env::temp_dir().join(format!("ry-rcmd-platform-{}", std::process::id()));
        fs::create_dir_all(root.join("etc")).expect("create etc");
        let text = makeconf(Path::new("C:\\R"), &Toolchain::rtools(), Platform::Windows);
        for line in [
            "R_HOME = C:/R",
            "R_ARCH = /x64",
            "SHLIB_EXT = .dll",
            "LIBR = -L\"$(R_HOME)/bin/x64\" -lR",
            "CPICFLAGS = \n",
            "BLAS_LIBS = -L\"$(R_HOME)/bin/x64\" -lRblas",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
        write(&root.join("etc/Makeconf"), &text).expect("write Makeconf");
        assert_eq!(
            Platform::of_home(&root).expect("platform"),
            Platform::Windows
        );
        let unix = makeconf(&root, &Toolchain::rtools(), Platform::Linux);
        write(&root.join("etc/Makeconf"), &unix).expect("write Makeconf");
        assert_eq!(Platform::of_home(&root).expect("platform"), Platform::Linux);
        assert_eq!(
            libs_directory(Path::new("pkg"), Platform::Windows),
            Path::new("pkg/libs/x64")
        );
        fs::remove_dir_all(&root).expect("remove home");
    }

    #[test]
    fn windows_build_files_prefer_ucrt_then_win() {
        let package =
            std::env::temp_dir().join(format!("ry-rcmd-build-files-{}", std::process::id()));
        fs::create_dir_all(&package).expect("create package");
        for file in ["Makevars", "Makevars.win", "configure", "Makefile"] {
            write(&package.join(file), "").expect("write build file");
        }
        let windows = Platform::Windows;
        assert_eq!(
            windows.build_file(&package, "Makevars"),
            Some(package.join("Makevars.win"))
        );
        write(&package.join("Makevars.ucrt"), "").expect("write Makevars.ucrt");
        assert_eq!(
            windows.build_file(&package, "Makevars"),
            Some(package.join("Makevars.ucrt"))
        );
        assert_eq!(windows.build_file(&package, "configure"), None);
        assert_eq!(windows.build_file(&package, "Makefile"), None);
        assert_eq!(
            Platform::Linux.build_file(&package, "Makevars"),
            Some(package.join("Makevars"))
        );
        assert_eq!(
            Platform::Linux.build_file(&package, "configure"),
            Some(package.join("configure"))
        );
        fs::remove_dir_all(&package).expect("remove package");
    }

    /// GNU R 4.5's `etc/Rcmd_environ` as its Windows installer leaves it, with the x86_64
    /// `INSTALLER-BUILD` lines uncommented.
    const RCMD_ENVIRON: &str = r#"## from R.sh
R_SHARE_DIR=${R_HOME}/share
R_INCLUDE_DIR=${R_HOME}/include
R_DOC_DIR=${R_HOME}/doc
R_ARCH=

## from Rcmd
R_OSTYPE=windows
TEXINPUTS=.;${TEXINPUTS};${R_SHARE_DIR}/texmf/tex/latex;
R_PAPERSIZE_USER=${R_PAPERSIZE}
R_PAPERSIZE=${R_PAPERSIZE-'a4'}
SED=${SED-sed}

## keep in step with Rprofile.windows
R_RTOOLS45_PATH="${RTOOLS45_HOME:-c:/rtools45}/x86_64-w64-mingw32.static.posix/bin;${RTOOLS45_HOME:-c:/rtools45}/usr/bin"
# INSTALLER-BUILD-aarch64:R_RTOOLS45_PATH="${RTOOLS45_AARCH64_HOME:-c:/rtools45-aarch64}/aarch64-w64-mingw32.static.posix/bin;${RTOOLS45_AARCH64_HOME:-c:/rtools45-aarch64}/usr/bin"
#   trailing slash to protect against trailing backslash in PATH
PATH="${R_CUSTOM_TOOLS_PATH:-${R_RTOOLS45_PATH}};${PATH}/"
"#;

    fn rcmd_environ(home: &Path, variables: &[(&str, &str)]) -> BTreeMap<String, String> {
        command_environment(home, |name| {
            variables
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| (*value).to_owned())
        })
        .expect("read Rcmd_environ")
        .into_iter()
        .collect()
    }

    /// The smoke test's runner puts MSYS2's clang64 ahead of Rtools on `PATH`, and its `as` is
    /// LLVM's, which rejects the `--gdwarf-5` Rtools' GCC passes. GNU R's front end puts
    /// Rtools first, and so does ry's.
    #[test]
    fn rcmd_environ_puts_rtools_ahead_of_other_toolchains() {
        let home = std::env::temp_dir().join(format!("ry-rcmd-environ-{}", std::process::id()));
        fs::create_dir_all(home.join("etc")).expect("create etc");
        assert!(
            rcmd_environ(&home, &[]).is_empty(),
            "a home without the file"
        );
        write(&home.join("etc/Rcmd_environ"), RCMD_ENVIRON).expect("write Rcmd_environ");
        let inherited = r"C:\msys64\clang64\bin;C:\rtools45\usr\bin;C:\Windows\";
        let environment = rcmd_environ(
            &home,
            &[("R_HOME", "C:/Users/me/ry/home"), ("PATH", inherited)],
        );
        assert_eq!(
            environment.get("PATH").map(String::as_str),
            Some(
                r"c:/rtools45/x86_64-w64-mingw32.static.posix/bin;c:/rtools45/usr/bin;C:\msys64\clang64\bin;C:\rtools45\usr\bin;C:\Windows\/"
            )
        );
        assert_eq!(
            environment.get("R_SHARE_DIR").map(String::as_str),
            Some("C:/Users/me/ry/home/share")
        );
        assert_eq!(
            environment.get("TEXINPUTS").map(String::as_str),
            Some(".;;C:/Users/me/ry/home/share/texmf/tex/latex;")
        );
        assert_eq!(
            environment.get("R_PAPERSIZE").map(String::as_str),
            Some("a4")
        );
        assert_eq!(environment.get("SED").map(String::as_str), Some("sed"));
        assert!(!environment.contains_key("R_ARCH"));
        assert!(!environment.contains_key("R_PAPERSIZE_USER"));

        let elsewhere = rcmd_environ(
            &home,
            &[
                ("R_HOME", "C:/R"),
                ("RTOOLS45_HOME", "D:/rtools45"),
                ("PATH", "C:/bin"),
                ("SED", "/usr/bin/sed"),
                ("R_PAPERSIZE", "letter"),
            ],
        );
        assert_eq!(
            elsewhere.get("R_RTOOLS45_PATH").map(String::as_str),
            Some("D:/rtools45/x86_64-w64-mingw32.static.posix/bin;D:/rtools45/usr/bin")
        );
        assert_eq!(
            elsewhere.get("SED").map(String::as_str),
            Some("/usr/bin/sed")
        );
        assert_eq!(
            elsewhere.get("R_PAPERSIZE_USER").map(String::as_str),
            Some("letter")
        );

        let custom = rcmd_environ(
            &home,
            &[("R_CUSTOM_TOOLS_PATH", "E:/tools/bin"), ("PATH", "C:/bin")],
        );
        assert_eq!(
            custom.get("PATH").map(String::as_str),
            Some("E:/tools/bin;C:/bin/")
        );
        fs::remove_dir_all(&home).expect("remove home");
    }

    /// Building base R runs `shlib` without the front end, so `shlib` itself must search the
    /// `PATH` that `etc/Rcmd_environ` sets: there the toolchain's `make` comes first.
    #[cfg(unix)]
    #[test]
    fn shlib_runs_make_on_the_path_rcmd_environ_sets() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("ry-rcmd-shlib-path-{}", std::process::id()));
        let (home, tools, source) = (root.join("home"), root.join("tools"), root.join("src"));
        for directory in [home.join("etc"), tools.clone(), source.clone()] {
            fs::create_dir_all(&directory).expect("create directory");
        }
        write(
            &home.join("etc/Makeconf"),
            &makeconf(&home, &Toolchain::default(), Platform::Linux),
        )
        .expect("write Makeconf");
        write(
            &home.join("etc/Rcmd_environ"),
            &format!("PATH=\"{}:${{PATH}}\"\n", tools.display()),
        )
        .expect("write Rcmd_environ");
        let make = tools.join("make");
        write(
            &make,
            "#!/bin/sh\nprintf '%s' \"$PATH\" > seen-path\n: > probe.so\n",
        )
        .expect("write make");
        fs::set_permissions(&make, fs::Permissions::from_mode(0o755)).expect("make executable");
        write(&source.join("probe.c"), "").expect("write source");

        let built = shlib(&home, &source, &[], Some("probe.so"), &[], &[]).expect("shlib");
        assert_eq!(built, source.join("probe.so"));
        let seen = fs::read_to_string(source.join("seen-path")).expect("make ran");
        let expected = format!("{}:{}:", home.join("bin").display(), tools.display());
        assert!(seen.starts_with(&expected), "make saw PATH={seen}");
        fs::remove_dir_all(&root).expect("remove root");
    }

    #[test]
    fn renviron_values_expand_and_unquote_as_gnu_r_reads_them() {
        let read = |text: &str, variables: &[(&str, &str)]| {
            renviron_assignments(text, |name| {
                variables
                    .iter()
                    .find(|(variable, _)| *variable == name)
                    .map(|(_, value)| (*value).to_owned())
            })
        };
        let pairs = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect()
        };
        // An assignment overrides a variable already set, unlike a shell's `${A:=b}`.
        assert_eq!(read("A=new", &[("A", "old")]), pairs(&[("A", "new")]));
        // `-` takes the default only when unset, `:-` also when empty.
        assert_eq!(
            read("A=${E-x}\nB=${E:-y}", &[("E", "")]),
            pairs(&[("B", "y")])
        );
        // Unquoted backslashes are dropped unless doubled; quoted ones are kept.
        assert_eq!(
            read(r#"A=C:\R\\x"C:\R"'it''s'"#, &[]),
            pairs(&[("A", r"C:R\xC:\Rits")])
        );
        // A default is expanded only when it is a whole term, and later lines see earlier ones.
        assert_eq!(
            read("A=1\nB=${U-${A}}\nC=${U-x${A}}", &[]),
            pairs(&[("A", "1"), ("B", "1"), ("C", "x${A}")])
        );
        // A `$` that starts no term stops expansion for the rest of the value.
        assert_eq!(read("A=$x ${H}", &[("H", "h")]), pairs(&[("A", "$x ${H}")]));
        assert_eq!(read("# A=1\nnot an assignment\n =1", &[]), pairs(&[]));
    }

    /// A Windows package DLL exports what its `<name>-win.def` lists, and otherwise every global
    /// symbol, as GNU R's `winshlib.mk` links it.
    #[test]
    fn windows_shlib_exports_follow_the_package_def_file() {
        let directory =
            std::env::temp_dir().join(format!("ry-rcmd-exports-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("create directory");
        let windows = format!(
            "SHLIB = twice.dll\n{}",
            makeconf(Path::new("C:\\R"), &Toolchain::rtools(), Platform::Windows)
        );
        let exports = |directory: &Path| {
            gnu_make_info(
                &windows,
                directory,
                "C:/R",
                ["SHLIB_EXPORTS", "LIBR", "CC"].into_iter(),
            )
            .expect("make reads the Windows Makeconf")
        };
        assert_eq!(
            exports(&directory),
            "SHLIB_EXPORTS=[-Wl,--export-all-symbols]\nLIBR=[-L\"C:/R/bin/x64\" -lR]\nCC=[gcc]\n"
        );
        write(&directory.join("twice-win.def"), "EXPORTS\nR_init_twice\n").expect("write def");
        assert!(exports(&directory).starts_with("SHLIB_EXPORTS=[twice-win.def]\n"));
        let unix = makeconf(Path::new("/r"), &Toolchain::default(), Platform::Linux);
        assert!(unix.contains("SHLIB_EXPORTS =\n") && SHLIB_MK.contains("$(SHLIB_EXPORTS)"));
        fs::remove_dir_all(&directory).expect("remove directory");
    }

    /// Pruning extracted copies keeps the current one and the two extracted most recently,
    /// counts copies the ledger lacks as oldest, spares a copy a process holds, and finishes the
    /// removal a pruner left behind.
    #[test]
    fn pruning_extracted_copies_keeps_the_recent_and_the_held() {
        let parent = std::env::temp_dir().join(format!("ry-rcmd-extracted-{}", std::process::id()));
        drop(fs::remove_dir_all(&parent));
        for copy in ["a", "b", "c", "d", "e", ".removing-1-000000001"] {
            fs::create_dir_all(parent.join(copy)).expect("create copy");
        }
        fs::write(parent.join(EXTRACTED_LEDGER), "c\nb\nvanished\n").expect("write ledger");
        fs::write(parent.join("..ledger.1-000000002"), "a\n").expect("write staged ledger");
        let held = File::create(parent.join("a").join(LOCK_FILE)).expect("create lock");
        held.lock_shared().expect("hold copy");
        let removed = prune_extracted(&parent, "e").expect("prune");
        assert_eq!(removed, vec![parent.join("d")]);
        let mut left: Vec<String> = fs::read_dir(&parent)
            .expect("list copies")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        left.sort();
        assert_eq!(left, [".ledger", ".lock", "a", "b", "c", "e"]);
        let ledger = fs::read_to_string(parent.join(EXTRACTED_LEDGER)).expect("read ledger");
        assert_eq!(ledger, "a\nc\nb\ne\n");
        assert!(hold_extracted(&parent.join("e"), || true));
        assert!(!hold_extracted(&parent.join("d"), || true));
        // A lock opened before its copy was moved away and replaced holds nothing in place.
        let replaced = parent.join("f");
        fs::create_dir_all(&replaced).expect("create copy");
        let stale = File::create(replaced.join(LOCK_FILE)).expect("create lock");
        fs::rename(&replaced, parent.join(".removing-2-000000003")).expect("move copy");
        fs::create_dir_all(&replaced).expect("recreate copy");
        File::create(replaced.join(LOCK_FILE)).expect("recreate lock");
        assert!(!locks_in_place(&stale, &replaced.join(LOCK_FILE)));
        drop(held);
        drop(fs::remove_dir_all(&parent));
    }

    /// A new home removes every stale home and abandoned staging directory that no process
    /// holds, and keeps a stale home a process still uses.
    #[test]
    fn assembling_a_home_prunes_stale_homes_nobody_holds() {
        let root = std::env::temp_dir().join(format!("ry-rcmd-prune-{}", std::process::id()));
        drop(fs::remove_dir_all(&root));
        let put = |path: &Path, text: &str| {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, text)
        };
        let base = root.join("base");
        put(
            &base.join("library/base/DESCRIPTION"),
            "Package: base\nVersion: 4.6.2\nBuilt: R 4.6.2; ; 2026-01-01; unix\n",
        )
        .expect("write base DESCRIPTION");
        for directory in ["share", "etc", "bin", "library"] {
            fs::create_dir_all(base.join(directory)).expect("create base directory");
        }
        let libr = root.join("build").join(LIBR_FILE);
        let rcmd = root.join("build/ry-rcmd");
        put(&libr, "first build").expect("write libR");
        put(&rcmd, "front end").expect("write front end");
        let cache = root.join("cache");
        let homes = || {
            let mut names: Vec<String> = read_directory(&cache)
                .expect("list cache")
                .iter()
                .filter(|entry| entry.is_dir())
                .map(|entry| {
                    entry
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            names.sort();
            names
        };
        let held = cached_home(&cache, &libr, &rcmd, &base).expect("first home");
        assert_eq!(
            cached_home(&cache, &libr, &rcmd, &base).expect("same home"),
            held
        );
        // A home from an older ry, which records no base, and a staging directory whose
        // assembly died: both are stale and unlocked.
        put(
            &cache.join("00000000000000aa/.libr"),
            "/old/libR.so\n/old/ry",
        )
        .expect("old home");
        put(&cache.join("00000000000000aa/etc/Makeconf"), "").expect("old Makeconf");
        put(&cache.join(".00000000000000bb-1-000000001/.lock"), "").expect("dead staging");
        // A rebuilt libR makes the first home stale, but this process still holds it.
        put(&libr, "second build, longer").expect("rebuild libR");
        let second = cached_home(&cache, &libr, &rcmd, &base).expect("second home");
        let mut expected: Vec<String> = [&held, &second]
            .iter()
            .map(|home| {
                home.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        expected.sort();
        assert_eq!(homes(), expected);
        // Once nothing holds them, the next home removes both.
        HELD_HOMES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        put(&libr, "third build, longer still").expect("rebuild libR");
        let third = cached_home(&cache, &libr, &rcmd, &base).expect("third home");
        assert_eq!(
            homes(),
            [third
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()]
        );
        fs::remove_dir_all(&root).expect("remove root");
    }
}
