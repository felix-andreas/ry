# Tooling, builds, benchmarks and documents

## Settled by the user

- **Every stage is fuzzed from its first commit**, and everything is fuzzable, simulatable and scriptable (`development/robustness.md`).
- **The toolchain is a dated nightly with std's allocator API.** It moves in one commit that fixes what breaks. The `allocator-api2` polyfill was rejected.
- **CI and the tests that need no GNU R run on manual dispatch**, never on push: agents commit to main many times an hour. A release also calls the latter.
- **The VS Code extension is published on the Marketplace only**, not on Open VSX.
- **Release builds share the ry.cachix.org cache**, pushed per release and nightly because of its 5 GB limit.
- **The tagline is "A type checker and a fast runtime for R, written in Rust."**, word for word wherever ry is described. Step 3 of the guide is "Switch to the ry runtime". There is one guide page, in its own section with the tour, and getting started has no example.
- **A landing snippet teaches exactly its tab's concept**, to an R user who has never seen ry, with the fewest annotations. The DataFrame tab shows the Polars-style API. Nothing implies that types buy speed beyond the measured results.

## Licences

- **Code translated from GNU R lives in GPL crates, and a UPL crate never depends on one.** `crates/libr/include` is LGPL, as R's public headers are, so a package keeps its own licence. It must not copy the GPL-only `Rinterface.h` or `Rembedded.h`.

## Release builds

- **What trains the release build.** One program set trains the profile, BOLT and the order of the start image: every oracle case, the kernels and applications, and every second untyped public benchmark program with the JIT on and off, with typed versions only with the JIT on (typed loops with it off made up 88% of the counts). **The three measured code bases never train it.** Measured on about a fifth of their test files, they ran in 0.96 to 0.97 of the time of a build trained mostly on typed loops.
- **Rejected training inputs:** ten CRAN suites (2% on suites outside the set, at most 0.8% on the code bases, applications 2% slower, nine more minutes) and code shaped like the code bases (1 to 3% more there, kernels 7% slower). Two programs order the start image; one alone made package loads 2 to 4% slower.
- **Profile flags go through `RUSTC_WRAPPER`.** `RUSTFLAGS` changes symbol hashes, and the profile then silently matches about 1% of functions.
- **BOLT needs LLVM 20.** Version 18 produced a library that crashed. Only functions that the profile saw run are instrumented, because all of them need over 14 GB.
- **Release numbers come from `release` only.** `iterate` compiles in a third of the time and is up to 28% off on single kernels. `profiling` keeps fat LTO, because thin LTO changes the inlining a profile must show.
- **The Linux release is built natively on Ubuntu 22.04, so it needs glibc 2.35.** A static binary cannot load `libR`, and musl's allocator made `ry check` 2 to 5 times slower.
- **The binary links no Apple framework, and shipping a macOS SDK was rejected (user criteria: fewer dependencies, no licensing exposure).** `patches/iana-time-zone` must match the version and features chrono asks for, or cargo silently uses the real crate.
- **Separate symbol files were rejected.** A crash report must name functions on the user's machine.
- **Linux arm64 and Intel macOS are not released**, because their runtimes have never run.

## Build loop

- **Worktrees keep their own target directories.** A shared one blocks on cargo's lock and rebuilds.
- **The Cranelift codegen backend cannot build interp** (explicit tail calls, variadic calls) and broke unwinding in the language server. `-Zthreads`, `debug = 0` and unpacked debug info changed nothing.
- **`ry-lang` does not depend on `libr`.** Every checker-only build would compile the runtime.
- **Prebuilt trees are archives, not nix derivations.** They must be the builds that the oracle recorded, and a rebuild does not reproduce the bytes.

## Benchmarks

- **No benchmark number is typed into prose.** The results files render them.
- **Compare two builds only in the same rounds.** The same build timed twice 100 minutes apart differed by 14 to 27% on a shared machine. Pinning cores, disabling address randomization and taking the fastest run did not help.
- **The hot suite replays entries from package code.** Hot bodies anywhere take promises into package frames, and their times nest. Read changes between its predictions, never a prediction against measured time.
- **A builtin's timing must not depend on the cases before it.** Hundreds of megabytes of live inputs made allocating calls look 2 to 4 times slower. Timed calls read variables, because both engines fold constants.

## Fuzzing

- **The parser's known differences from GNU R are one list of rules**, not expected output, which pins GNU R's wording.
- **One generator of typed programs serves all analysis fuzzers.** Random bytes test nothing: 3 of 1,500 inputs held a token.
- **A fuzzed engine gets forty times GNU R's own time on the same program**, at least the base limit and at most five times it: the engines are debug builds under collection stress. A higher fixed limit was rejected, because a real hang would cost as much as the slowest honest program.
- **The default suite does not compare against live GNU R**, because about half of the generated builtin programs differ in messages or accepted types.
