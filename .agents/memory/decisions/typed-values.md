# Decisions: Typed values in memory

How typed values live natively: list, string, dictionary and box layouts, allocation pools, reference counts and ownership.

## Typed values are native, immutable, acyclic and freed by reference counts

**Status:** built, except the per-type struct-of-arrays pools with 32-bit references, which "Typed boxes have shapes, and a tag type is a union of them" supersedes.

- **Shape.** Typed ry's own values (numbers, `Str`, `List`, `Dict`, `Set`, records, tuples, tags, closures) live outside the R heap. They are immutable and acyclic (a closure never captures itself; recursion goes through a lifted definition), so compiler-inserted Perceus reference counts free them deterministically, with borrowed reads ("A local read out of a list borrows it while the owner holds it"), field moves, drop specialization and reuse of a uniquely held block. No tracing collector sees them, so compiled frames need no stack maps.
- **R boundary.** R values stay under the collector and meet typed code only at the boundary: an entry stub checks a guess and runs a second compiled copy that reads the R value in place, or the program converts explicitly (`List.from_r`). References go one way: a native block may preserve an R value, but every native value crossing to R is converted (a typed closure becomes an R closure over converted captures), so no cycle spans both heaps. R values in compiled locals sit on the handle stack.
- **Why.** Exact counts make in-place update a count-of-one test, freeing deterministic and leaks checkable at the end of every test. Native layouts are the Rust-shaped data the 1.5 to 2 times Rust bar needs; R vector headers, intern tables and collector tracing would cost on every operation.
- **Cost.** A `List<F64>` reaches C only through a copy; an ALTREP wrapper is the deferred fix. Design and test matrix: `development/design/typed-runtime.md`.

## A ry list is one item word

**Status:** built.

- **Shape.** `Item::Array(id)` is a ry list held as one counted pointer word; `id` interns the item type in `crates/typed/src/shapes.rs` (`array_of`, `array_item`), so `Item` stays `Copy` and one word at any nesting. Stores use `Type::held_item`; `Type::item` is unchanged because comparison, `rep` and vector conversion must keep refusing a list of lists. `ry_list_drop` dispatches on the header's kind, so a box releases a list field like any object word. In R, a list of ry lists is an R list of Arrays.
- **`Bool` joins logical.** A `Bool` is a never-`NA` logical in the same word, so a branch or `return` mixing them joins as logical (`joined`, `exit` in `lower.rs`); pidigits' comparison helpers return a comparison in one branch and `Bool.false` in another.
- **An empty `I64` sum is 0** in `ry_sum_i64` and `ry_elementwise`, as in the standard library.
- **A copying push grows from the length** (`ry_list_push`), not the shared list's capacity, which otherwise doubled on every copy in a loop of field updates and asked for gigabytes after about 30 steps.
- **Measured.** Typed pidigits (a big integer is a record of limbs) runs natively in about 0.03 s against about 0.45 s untyped, same checksum.
- **Pinned by** `typed-record-list-fields.scenario` and the list-field cases of `typed_core_keeps_tier_zero_semantics_for_records_tags_and_text` (`crates/jit/tests/test_tiers.rs`), which also check for leaks.

## Converting a record tree at the typed boundary takes one shape-table borrow and no per-node allocation

**Status:** built.

- **Shape.** `to_box` finds shapes through `by_layout`, a dense vector indexed by layout id (ids come from an append-only interner), scanning that layout's few shapes with no hashing or allocation. `shapes::with` lends the whole table to one conversion, and `Shapes::converted` interns, confirms and returns words, masks and static box in one call. Fields convert into stack buffers laid out as the box (offsets are prefix sums of `item_words`), so the box fills with one copy.
- **`from_box` borrows briefly**: it copies out the layout and items, because allocating an R record may collect and so run R code that reaches the table.
- **Stack** is checked every `STACK_CHECK_LEVELS` levels, so deep chains (200,000 levels) convert both ways without querying the stack per node.
- **Measured.** Warm Ir per `expr_tree` typed iteration (a 570,000-node tree held by R, converted every iteration) fell from about 429M to about 226M; the rest was per-node work the R representation forces, which lazy records remove (next entry).

## A typed record or tag that R holds stays a box until R reads into it

**Status:** built.

- **Shape.** `from_box` returns a lazy record: an R record of the right layout whose layout word carries `heap::object::LAZY_RECORD`, slot 0 holds the box, all slots marked raw (the collector traces nothing), refcount `REFCOUNT_MAX` (no in-place update writes to it). `interp::records::slot_value` and `with_slots` fill it one level on first read (children become lazy records), and every other slot reader goes through them; `identical()` fills through `settle_uncollected`, which holds off collection, and compares two lazy records over one box without filling. `to_box` of a lazy record takes another reference to its box. `Interp::lazy_records` owns one reference per lazy record and releases it at the collection that finds it dead or filled, safe because the heap never moves objects.
- **Compiled code** never reads into one: it fails the JIT's exact layout compare for `$` and the native field load (`jit::native::field` checks the layout word's sign), so the interpreter path fills it; the layout branch masks the bit off; `argument_word` does not pass one natively.
- **Native memory.** Boxes are malloc'd and invisible to the collector, so `from_box` runs a minor collection once the typed core's live object count passes a threshold (at least 2^20), then doubles the threshold past what survived.
- **Filling roots the record first**, because the reader may hold it only in a register and a collection mid-fill would release the box being read.
- **Measured.** The convert-down-and-back round trip was about 227M of 230M warm instructions per `expr_tree` typed iteration; with lazy records it is about 24M, same checksum.
- **Not done:** a record R built itself still converts deeply per call, and a filled record keeps no link to its box.
- **Pinned by** `typed-lazy-records.scenario`, also under collection stress with the JIT forced on.

## A record or tag that stays in its function has no box

**Status:** built.

- **Shape.** `typed::unbox` (`crates/typed/src/unbox.rs`) runs after lowering and before fusion and ownership. A local holding a record or tag becomes one `Int` local for the shape plus one local per field some instruction reads. Constructions assign the shape constant and copy read fields, a payload-less tag (`shapes::constant_shape`) assigns its shape, `Op::ShapeOf` and `Op::Field` read the variables. Every assignment of the old local assigns the new ones at the same place, so a read sees the same value on every path. Running before ownership means no count operation ever exists for a removed box.
- **Rejected: a dominance rule** (a single dominating construction). It treated locals as SSA values and missed boxes built on both arms of an `if` or rebuilt per loop iteration. Locals are variables, and a variable holding a box can simply become several variables. So `match (Str.to_i64(text)) { :Ok(n) => ...; :Err(_) => ... }` no longer builds `:Ok(n)` on one branch only to take it apart after the join, and no dominator tree is needed.
- **Groups.** Locals copied into each other form a group (union-find over `Op::Copy`), replaced whole or not at all. A group keeps its boxes when a member is a parameter's box, is assigned by anything but a construction, in-group copy or static tag, or is used other than as a shape read, field read or in-group copy (an argument, a list item, a field of a kept box, the result); or when reads of one field differ in type, or constructions store types the field type does not cover (`fits` allows equal types, a `Bool` stored as its logical, and a tag of a known union stored as a tag of any union).
- **Payload-less tag variables** are replaced too when some instruction builds for the group, so a `match` compares a register instead of loading from the static box, which `orders` pays per item for its region tag. A group nothing builds for (a box a call returned, or an earlier round's variables) is left alone.
- **A field only one shape has** may be dead-but-live after a join (liveness is not path-sensitive). Sound because locals start at zero, a zero string, list or box counts as nothing (`backend::dup`/`drop` test it), and a live local holds zero or a value it owns.
- **Nested boxes** go in later rounds (`MAX_ROUNDS` is 4): once the outer box is gone, the inner one's only uses are copies and reads. A field nobody reads gets no variable, so a box only stored in such a field goes too.
- **Measured.** With this and inlining, `orders` went from about 19 to about 2.3 times its Rust twin's time (iterate build), and the group rule halved `team_scores` (two of its four boxes per row are parse results matched at once). Compile cost is three linear walks and one rewrite per round.
- **Pinned by** `crates/typed/tests/test_typed/unbox.rs` (hand-built IR per rule), `typed-records-unboxed.scenario`, and the loop case of `typed_core_keeps_tier_zero_semantics_for_records_tags_and_text` in `crates/jit/tests/test_tiers.rs` (tags with string payloads built on different branches, read after the join).

## A typed free calls a register-preserving entry

**Status:** built.

- The backend compiles one thunk per free routine in Cranelift's preserve-all convention (`CallConv::Preserving` in `crates/ssa`) and calls that, so values live across a drop stay in registers. The spills came from the host call's convention (the allocator assumes it clobbers every caller-saved register), not from its frequency, so inlining only the count test did not help.

## Short strings are built and hashed as two words

**Status:** built.

- A string of at most 15 bytes is two words with inline bytes. `values::str_from_bytes` builds them from overlapping fixed-size reads (two 8-byte reads for 8 to 15 bytes, two 4-byte reads for 4 to 7, byte reads below) with no `memcpy`, and `values::key_hash` mixes the two words. Equal inline strings have equal words because bytes past the length are zero. The crate is little-endian only (`compile_error!`), which the layout relies on.
- `typed::usable_string` skips UTF-8 validation for a CHARSXP with `VALID_UTF8` set (interning sets it).
- **Pinned by** `test_values::strings_switch_to_heap_past_fifteen_bytes`, which checks the exact words for every length from 0 to 15.

## One thread-local holds every typed allocation pool

**Status:** built.

- `values::Pools` holds the free stacks, large classes and `live` counter in one thread-local, resolved once per `object_alloc`/`object_free` and passed down (`block_alloc_in`, `block_free_in`), because in `libR.so` each thread-local read is a `__tls_get_addr` call. Its cost still shows in `team_scores` (`ry_box_new` is about 84 instructions). Next step: backlog, "Typed ry against Rust".

## A dropped value passes down to the parts that give it

**Status:** settled.

- An R call compiles natively where the program drops its value (`RUse::Unused`), because no conversion of the result is needed. The rule follows the value: a `{` block, a parenthesis, the branches of an `if` and the arms of a `match` drop their value when the construct's own value is dropped, and a loop body always drops its value (`Lowering::part`).
- The checker's `native` rule accepts the same positions (the last statement of a loop body, a bare loop body, a branch in statement position): `tests/native/clean-r-statement-tails.R` pins them, and `blocked-r-call-read-branch.R` pins that a branch whose value is assigned refuses.
- A dropped `match` also changes how its arms may disagree (`lower::Expected::Dropped`, `decisions/typed-stdlib.md`, "Stray shapes").

## A native set is a native dictionary with a placeholder value column

**Status:** settled.

- `Type::Set(item)` is laid out as the native dictionary (`ry_dict_new`) whose value column holds one logical `TRUE` per element, so `Set.contains`, `insert` and `remove` are hashed (`Op::DictContains`, `DictInsert`, `DictRemove`) and the elements keep first-insertion order, as the interpreter's set does. The type stays distinct from `Dict<T, Bool>` so a set never meets a dictionary function; `Type::entry_items` gives the key and value items of both.
- Every rebuilt set is a loop of the dictionary's: `union` is `Dict.insert_all`'s, `intersection` and `difference` are `keep_shared`'s and `remove_all`'s without the value compare, and `map`, `join_map`, `keep_if`, `drop_if`, `walk` and `walk_until` pass the callback the element alone. `Set.map` inserts each result, so equal results merge.
- `Set.empty()` takes its element type from the checker (`CheckedType::Set`, `.ry_items(Set.empty(), "Set<Str>")`) or from a walk step's state annotation, as `Dict.empty()` does. Elements are `I64` or `Str`; `Set.with_capacity` compiles as `Dict.with_capacity` does, and `Set.capacity` is not compiled.
- A change to a type's layout bumps `file::VERSION`, so a typed file written for the old layout is rejected rather than misread.

## A native dictionary's value layout comes from the checker's spelling of the value type

**Status:** settled.

- `Dict` values may be any layout a `List` holds: `Bool`, records, tuples, lists and tags, besides `I64`, `F64` and `Str`. Keys stay `INT`, `I64`, `DBL` or `STR`. Object values are counted pointers, and every owned slot (a `STR` or `OBJECT` key or value) goes through `dup_items` and `drop_items`, so a removed entry's value is reset (`Str::EMPTY`, null) and `dict_free` drops every slot below the entry count.
- The checker spells the value type for the runtime (`CheckedType::Dict { key, value }`, `check::stored_spelling`), as in `.ry_items(Dict.empty(), "Dict<I64, Record{x: I64, y: I64}>")`, in the `TypeRenderer`'s canonical grammar, and `lower::spelled_item` interns the shape. So a dictionary is laid out before its first insert, and a read of an empty one needs no pending layout. `types::stored_spelling` is the one source of truth: the checker spells through its inference table (`check::stored_view`), and the native check's `DictEntries` blocker calls it through the item's type definitions (`peel`), so a value type with no spelling (a field name outside ASCII letters, digits, `_` and `.`, an open or empty record, an R vector, a set inside a list) is an `interpreted` finding exactly when the lowering would refuse it.
- Every tag value is `Item::Tag(shapes::ANY)` and spells as `:`: every tag shares one boxed layout, so the union never needs to reach the runtime. An empty dictionary in a slot annotated with a tag union has a value type that is a variable bounded by the union, and the bound alone settles the spelling.
- Dictionaries, sets and functions as values stay interpreted (`Uncompiled::DictEntries`), because a stored item (`ir::Item`) has no dictionary, set or function kind, so a `List` cannot hold them natively either.
- `Dict.keep_shared` compares two list values whole (`Op::Compare` on `Item::Array`, the runtime's structural `object_equal`), and two empty lists are equal whatever storage kind the tier that built them chose.
- `key_hash` and `key_equal` read an `I64` key as its whole word; reading it as an `INT` merged keys that share their low 32 bits.

## A field read moves a list out of a record no one else holds

**Status:** settled.

- **Problem.** `(..acc, values = List.append(acc$values, x), label = acc$label)` reads `values` with a dup and reads `acc` again afterwards, so the old box still holds the list at `Op::Push`, which copies it: a loop of such updates whose record escapes to a call (and so is not unboxed) was quadratic (20,000, 40,000 and 80,000 appends: 0.056, 0.18 and 0.71 s in a debug build; with the fix 0.013, 0.009 and 0.017 s, `typed-record-list-updates.scenario`).
- **Mechanism.** `ownership::take_unread_fields` turns `Op::Field` of a counted pointer into `Op::Take` when the rest of the block reads the box only for other fields until it overwrites the box, or ends with the box dead. At run time a box with a count of one gives the field up and keeps a null in its slot, which `box_free` and the drop already skip; a shared box counts the field again as `Field` does. The list then has a count of one and the append reuses it.
- **Scope.** Counted pointers only (vectors, lists, dicts, sets, boxes), not strings, and one block, which covers updates without control flow in their values. A parameter is a counted local only when it owns its reference (next to the entry below).

## A self call hands its owned arguments over

**Status:** settled.

- **Problem.** A parameter borrows its caller's reference, so `grown <- step((..acc, values = List.append(acc$values, x)), ...)` in a recursion that is not a tail call read the field from a box the caller still held, and `Op::Push` copied the list at every level: 2,000, 4,000, 8,000 and 16,000 levels took 0.011, 0.01, 0.036 and 0.163 s in a debug build; owned, 16,000 and 64,000 levels take 0.003 and 0.009 s.
- **Inference** (`ownership::own_consumed_params`, as in Lean 4's borrow inference). In a function that calls itself, a counted parameter owns its reference (`Function::owned`, one bit per parameter, the first 64) when it, a copy of it, or an object field read out of it reaches an operand an instruction takes, or an argument of an owned parameter of a self call. The rule runs to a fixed point, so a parameter passed down unchanged owns as the one it is passed to does. `loop_tail_calls` marks every counted parameter a self tail call assigns.
- **Calls.** A self call moves an owned argument that dies there and gives the callee a new reference to one read again. Only an instruction's first eight operands have a move bit (`Inst::moves`), so any instruction copies a later operand instead of taking it. A self tail call with more than 64 arguments is not compiled, because the loop needs every parameter owned. Every other caller borrows, so a function with owned parameters that calls itself compiles to two functions: the entry, built as IR (`backend::wrapper`), takes a reference to each owned argument and calls the body, which the self calls reach directly (`backend::Ids`). Without self calls left, the body takes the references after its stack check.
- **Failure.** A callee that gives up drops what it owns, its owned parameters included, and the body's stack check drops them before giving up, so a caller never drops an argument it handed over. An owned parameter no instruction reads is dropped in a new entry block.

## A local read out of a list borrows it while the owner holds it

**Status:** settled.

- **Problem.** A nested-list read in a loop counted every step: regexdna's match loop made about nine count operations per alternative, over half its compiled instructions.
- **Rule.** `ownership::borrowed` makes a counted local borrow, as a parameter does, when one instruction assigns it, a `Copy` of another local or an `ItemAt` or `Get` of a list or vector, and the owner at the root of that chain (a counted local other than a record or tag box, or a parameter that borrows its caller's reference) is live and not assigned wherever the local is live or read. The instruction carries `Inst::borrows`, takes no reference and is never dropped; an instruction that would take it copies it. A returned local stays counted.
- **Why it holds.** Only an instruction that takes a value changes it in place, and an owner cannot be taken while it is live, so the owner keeps the value and its items alive and unchanged. `Op::Take` is the exception: it empties a field of a live box whose count is one (`take_unread_fields`), and it sees reads of the box only, so a box lends nothing and a copy of it owns a reference. A destination that borrows never takes its source's reference, so a source that dies there is dropped, not moved. Links of a chain need no liveness of their own: a rejected link becomes the owner of the locals below it, so a candidate's failure is final only when no link of its chain failed in the same round.
- **Effect.** regexdna's compiled code runs about 0.44 billion instructions on 300 KB, against 1.05 billion when every such local counts (callgrind, debug build), and 0.7 s against 1.07 s on 3 MB. A local's liveness depends only on its own reads and writes, so the pass reuses the one liveness analysis.
- **Open.** A local assigned on several paths (a variable a branch sets) stays counted, a record field read (`Op::Field`) does not borrow, and neither does a copy of a box; letting `take_unread_fields` treat a borrowed copy's reads as reads of its owner would lift the last.
