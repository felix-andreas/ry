# interp

- **New code uses the handle types** (`Cx`, `Local`, `Owned`; `development/design/memory-safety.md`), and safe forms of raw helpers go into `handles.rs`. Remove `unsafe` instead of raising a count in `tools/unsafe-baseline.txt`.
- **A fast path that reads vector storage refuses `flag_bits::ARRAY`**, or it skips the checks in `arrays.rs`.
- **Reading elements:** `standard::<T>()` is `None` for an ALTREP vector. Use `handles::dense` where `None` would mean "absent". Attributes can be ALTREP too.
- **Writing elements:** take the copy from `values::shallow_duplicate`. `attribute_copy` and `replacement_copy` may return a wrapper without storage. Fill a fresh list or character vector through its slice, then call `count_written_elements` once.
- **Read a closure's body through `bytecode::closure_body`.** `NULL` is a valid body, so never use it to mark a free table slot.
- **Read code words through `op_of`**, because quickened opcodes are visible only to tier 0's dispatch. A fast handler makes no calls.
- **Get a frame's environment through `eval::frame_env`**, and never walk the bindings of one flagged `gp::SLOT_FRAME`. After running anything that can ask for the frame, test it again before writing a slot.
- **An argument forwarded through `...` is the caller's own promise.** Treat a value read through a promise as shared, and detach a reference (`eval::detach`) that outlives its call.
- **`R_PreserveObject` counts no reference.** Ask `Heap::is_preserved` as well.
- **Names compare through `values::same_string`**, never by pointer, because one spelling has a `CHARSXP` per encoding.
- **A profile summary never chooses a path.** `activity::observers()` decides, not `activity::enabled()`.
- **A prologue is guarded by a hash of the R body, declines what it does not model, and keeps every frame R code could see.** The hashes are of GNU R 4.6.2. After removing a `FAST_PATHS` entry, rebuild the tree (`just base-r`).
- **State the environment can change is derived again in `session::start_from_image`.** `Sys.getenv` reads `environ` each time.
- **`perl = TRUE` goes through `pcre.rs`**, never the crate's `Regex`, which is quadratic. BLAS buffers go through `Placed`.
- **Gate a behavior GNU R changed on `system::r_at_least`.**
- **An enclosure chain can end at `NULL`.** Step through `eval::outer_scope`.
- **`setMethod`'s work is saved at install time**, so reinstall packages after changing it.
- **Tests run inside `testing::with_interpreter`.** Those that link `frames` belong in `crates/frames/tests`, and the test binaries stay apart, because a process has one interpreter.
