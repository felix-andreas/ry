---
title: Licensing
description: Which licence covers the ry program, each crate, the C headers and the editor extensions
---

The released `ry` program is licensed under the GNU General Public License, version 2 or later
(GPL-2.0-or-later), the same terms as GNU R.

The reason is that parts of ry's runtime are translations of GNU R's C code, such as its
distribution functions, random number generators and plotmath, so the crates that contain them,
and every crate that links one, are GPL. The tooling crates that do not link the runtime (the
parser, formatter, type checker and editor features) are under the Universal Permissive License
(UPL-1.0), so any project can reuse them as libraries. The C headers
that packages compile against are LGPL-2.1-or-later, as R's own headers are, so a compiled package
may choose its own licence. This is the arrangement R itself uses, with GPL code behind LGPL
headers, and it resembles FFmpeg, whose build becomes GPL when its GPL parts are enabled.

Some Rust crates that `ry` links are Apache-2.0, which is compatible with version 3 of the GPL but
not version 2, so the `ry` binary as a whole is passed on under GPL-3.0-or-later. ry's own sources
are available under version 2 or later.

The full texts are in [`LICENSE`](https://github.com/felix-andreas/ry/blob/main/LICENSE), and each
release archive carries it. The source code of a release is its git tag.

## Every part and its licence

| Part | Licence |
| --- | --- |
| `numeric`, the numeric kernels | GPL-2.0-or-later |
| `interp`, the R interpreter | GPL-2.0-or-later |
| `stats`, `graphics`, `frames`, `services`, the interpreter's leaf crates | GPL-2.0-or-later |
| `table`, the table engine, which uses `numeric`'s kernels | GPL-2.0-or-later |
| `typed`, the typed core | GPL-2.0-or-later |
| `jit`, the compiler | GPL-2.0-or-later |
| `libr`, R's C API as a `libR` shared library | GPL-2.0-or-later |
| the fuzz targets in `fuzz/` | GPL-2.0-or-later |
| the C headers in `crates/libr/include` | LGPL-2.1-or-later |
| `syntax`, `semantics`, `format`, `ide` | UPL-1.0 |
| `heap`, `ssa`, `sniff`, `rdb`, `crash` | UPL-1.0 |
| `rcmd`, with its `install.R`, and `repl` | UPL-1.0 |
| `loader`, the package loader, with its R scripts | UPL-1.0 |
| `ry-lang` (`crates/ry`), the sources of the `ry` program, with its R scripts | UPL-1.0 |
| `oracle`, the differential test harness | UPL-1.0 |
| the type stubs in `types/`, the tools and scripts | UPL-1.0 |
| the docs site in `docs/` | UPL-1.0 (its Geist fonts are OFL-1.1) |
| the VS Code and Zed extensions in `editors/` | MIT |
| `patches/iana-time-zone` | MIT OR Apache-2.0, as upstream |
| third-party crates and C libraries in `ry` | their own; see [`THIRD_PARTY_NOTICES`](https://github.com/felix-andreas/ry/blob/main/THIRD_PARTY_NOTICES) |

A crate is GPL exactly when it contains code translated from GNU R or depends on a crate that
does. `repl` embeds the built `libR` as bytes but does not link it, so it is UPL-1.0, and so are
`loader` and `ry-lang`, which reach the runtime only through `repl`. The released `ry` binary
carries that `libR`, which is why the program as a whole is GPL. A VS Code
extension built for one platform bundles the `ry` binary, so its `LICENSE` holds the MIT licence
for the extension's own code followed by ry's `LICENSE`, and it carries `THIRD_PARTY_NOTICES`.

`just notices` regenerates `THIRD_PARTY_NOTICES` from `Cargo.lock`, the crates' licence files and
the provenance headers below, and `just notices --check` fails when the file is stale or a crate's
`license` field breaks the rule above.

## Code derived from GNU R

Each file below starts with a header that names its GNU R sources and keeps their copyright lines.
The paths are relative to `crates/`.

| File | GNU R sources |
| --- | --- |
| `numeric/src/rmath.rs` | `src/nmath/`: `toms708.c`, `pnorm.c`, `qnorm.c`, `ptukey.c`, `qtukey.c`, `pnt.c`, `pt.c`, `qt.c`, `qbeta.c`, `chebyshev.c`, `gamma.c`, `lgamma.c`, `pgamma.c`, `cospi.c`, `stirlerr.c`, `bd0.c`, `dbinom.c`, `dpois.c` |
| `numeric/src/fft.rs` | `src/library/stats/src/fft.c` |
| `interp/src/distributions.rs` | `src/nmath/`: `rgamma.c`, `rbeta.c`, `rpois.c`, `rbinom.c`, `rhyper.c` |
| `interp/src/random.rs` | `src/nmath/snorm.c`, `src/nmath/sexp.c`, `src/main/RNG.c`, `src/main/random.c` |
| `interp/src/arith.rs` | `src/main/complex.c` (complex `asin`, `acos`, `atan`) |
| `graphics/src/plotmath.rs` | `src/main/plotmath.c` |
| `graphics/src/routines.rs` | `src/library/graphics/src/plot3d.c` (contour labels, `persp`) |
| `graphics/src/engine.rs` | `src/main/xspline.c` |
| `stats/src/hypothesis_tests.rs` | `src/library/stats/src/swilk.c`, `src/library/stats/src/prho.c` |
| `stats/src/nlm.rs` | `src/appl/uncmin.c` |
| `stats/src/optimize.rs` | `src/appl/integrate.c`, `src/library/stats/src/optimize.c` |
| `stats/src/loess.rs` | `src/library/stats/src/loessf.f` |
| `stats/src/routines.rs` | `src/library/stats/src/lowess.c` |
| `stats/src/spline.rs` | `src/library/stats/src/sbart.c`, `src/library/stats/src/qsbart.f`, `src/appl/interv.c` |
| `interp/src/register_s3_methods.R` | `src/library/base/R/namespace.R` (`registerS3methods`) |

`stats/src/lbfgsb.rs` follows the BSD-licensed L-BFGS-B 3.0 reference code and keeps its notice, and
the font metrics in `graphics/src/routines.rs` and `graphics/src/render.rs` come from Adobe's AFM
files under Adobe's terms; both notices are in `THIRD_PARTY_NOTICES`. `register_s3_methods.R` is a copy of one base R function whose per-method loops run natively,
and it replaces the installed function only when that is exactly the code it was copied from.

## Base R

The `ry` binary carries a build of base R: the R code, help pages, data sets and `share/` files of
the packages GNU R ships with its interpreter (base, compiler, datasets, graphics,
grDevices, grid, methods, parallel, splines, stats, stats4, tcltk, tools and utils), plus grid's
and splines' C code compiled against ry's headers. These are GNU R's own files under GNU R's
licence, GPL-2.0-or-later, and the build includes R's `COPYING`.

They are not vendored in ry's repository. The build (`tools/base-r/build.sh`, behind `just
base-r`) downloads the R source release that `tools/base-r/VERSION` names from CRAN, checks it
against the SHA-256 in `tools/base-r/SHA256SUMS`, and applies the patches in
`tools/base-r/patches/`. The corresponding source of a release is therefore that tarball and the
patches at its git tag. The build's `ry-base.txt` records the version and the tarball's checksum.
