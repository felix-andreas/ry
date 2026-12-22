---
title: Tier 1 on generic code
description: "How the optimizing tier pays off on closure bodies that call builtins and closures on lists, objects and strings: calls without a frame, native forms on boxed values, and a cost model that counts the work saved"
---

Generic code is a closure body that does no numeric work of its own: it checks its arguments,
reads fields of a list or slots of an object, compares strings and calls small helpers. An
application's test suite is almost all generic code. The profile summary of a test user's suite of
about 400 files attributed 36% of its time to tier-0 bytecode and none to compiled code, and
turning the JIT off changed the time of one of its files by 4%.

The design has tier 1 pay off on generic code through three things, in this order of value:

1. **A call of a small closure runs in the caller's compiled code**, on a window of registers and
   with no frame in the interpreter. This removes the largest cost tier 0 has there. It is built.
2. **A builtin that only inspects a value runs as a few machine instructions** on the boxed value
   (`is.null(x)`, `length(x)`, `x$name` on a plain list, `a == "b"` on strings). It is planned.
3. **What compiled code cannot do itself costs about what it costs in tier 0**, so that compiling
   a body with one inlined call and ten other instructions is a gain and not a loss. The call
   that cannot be inlined is built this way, and runs of other instructions are planned.

No third compiler is added. "Stages" at the end says which parts exist. The sections before it
give the evidence, then the design of each part.

Three terms recur. A **step** is one instruction that compiled code hands to tier 0. An **inlined
frame** (`Action::Frame`) is a callee's plan run on a window of registers above the caller's, with
exits that build the interpreter's frames when something needs them. An **inlined body**
(`Action::Inline`) is a callee whose instructions have no effect, compiled into the caller as if
written there.

## Where generic code spends its time

The table splits the instructions of the app-suite workload (`tools/bench/appsuite`) with the JIT
off by what the function that ran them does. The counts are callgrind's, each function's own
instructions, on an unoptimized-link build, so they order the costs and do not time them. The
profile summary's tier-0 share is larger than the handlers' row here because it is a share of
time, and it counts as tier 0 everything a running body does that no other category of the summary
claims, allocation included.

| What runs | Share of instructions |
|---|---|
| Closure calls: binding arguments, promises, the frame, the return | 16.7% |
| The heap: allocation, binding cells, string cache, releasing frames | 13.5% |
| Tier 0's instruction handlers, including their dispatch | 7.8% |
| Calling a builtin: argument vector, checks, the dispatch on its arguments | 5.9% |
| Everything else: the builtins themselves, native package code, start-up | 56.1% |

Two conclusions follow.

**A baseline compiler has nothing to win.** A compiler that emits one call per instruction removes
dispatch and operand decoding, which are a part of the 7.8%. Measured per instruction, tier 0
spends about 10 instructions on dispatch and decoding for a plain instruction, and entering
compiled code costs 560 more than entering the body in tier 0 (next section), so a generic body
would need about 55 instructions per call before a baseline compile broke even, and a compiled
body's builtin and closure calls are handed back to tier 0 at a cost above that saving. ry built
that tier once and it ran more instructions than tier 0 (`decisions/jit-ssa.md`, "No baseline
tier, and code images hold bytecode only"). The baseline tiers of JavaScriptCore and V8 remove
their interpreters' dispatch and operand decoding and reuse the interpreters' inline caches. Tier 0
has quickened handlers and inline caches for variable reads, function lookups, fields and calls,
so the dispatch share is all a baseline tier could remove here.

**The call is the cost to remove.** A closure call and its return take about 830 instructions in
tier 0 for a callee without arguments. An established calling handler adds about 210 to that call
and about 970 to a call with three arguments, because the arguments then need promises. A test
suite runs every expectation under a calling handler. The
helpers of generic code are short (`function(x, name) x[[name]]`, a guard, a default), so the call
often costs more than the callee's body.

## What compiled code costs against tier 0

Each number is a difference in callgrind instructions between the compiled path and tier 0's path
for the same work, measured on bodies called from a loop in a bytecode function, as real callers
call them. The cost model's constants (`crates/jit/src/jit.rs`) are these numbers; only
`SAVING_PER_CALL` is an estimate. A saving per instruction includes the variable loads and stores
around the instruction that compiled code keeps in machine registers.

| Mechanism | Against tier 0 | Constant |
|---|---|---|
| Entering compiled code instead of starting the body in the dispatch loop | About 375 more, plus about 40 for each argument the body reads: the tier's entry (260), the scheduled entry's dispatch (284), the boxed result and the code's prologue, less tier 0's return (229). Bodies that add one, two, four and eight arguments (`a1 + a2 + 1`) fit 375 plus 39 per argument once their additions' savings are added back | `ENTRY_COST` (375) |
| A variable read from the frame, against one kept in a machine register | About 40 for an argument passed as a constant | `LOAD_COST` (40) |
| An instruction handed to tier 0 (a step) | 60 to 70 more for the helper call alone; about 180 with the registers reloaded after it | `STEP_COST` |
| A closure call handed to tier 0 | About 225 more (225 for `g(a)` where `g` takes `...`, so it is not inlined; 219 for `z <- g(a)`). Tier 0's fast closure call (`fast_call_generic`) is the same call, so the difference is its wrapper: the step's helper (`jit_step`, about 140), the stepped call's setup in `step_call` (about 50) and the stepped return to compiled code (about 35) | `CALL_STEP_COST` (225) |
| A closure call into the callee's compiled code (a direct call) | About 140 more: 512 a call against tier 0's 373 in `expr_tree`'s `evaluate`, over 1,128,392 calls. Both push and pop the same frame (`push_planned_frame`, `pop_planned_frame`), 290 in the direct call against tier 0's 373 with its dispatch; the rest is the compiled entry's activation (`jit::run`, about 120), `run_at` (about 65) and the step helper with its guard | `DIRECT_CALL_COST` (140) |
| The body's own call, entered directly | About 80 more than tier 0's call and return (837 against 756 in `expr_tree`'s `evaluate`, warmed): the planned frame's push (about half, in an instance specialized to the site's class, as tier 0's is) and pop, `jit::enter_direct` with the few activation fields loop-free code reads, and `jit_direct_call`. The callee's entry skips tier 0's, so the call pays no `ENTRY_COST`. Priced at the measured cost, a body of `expr_tree` compiles that runs slower (+0.6%), so the price is 285 | `OWN_CALL_COST` (285) |
| A variable written back to the frame before a step that can run R code | About 170 to 210 more than tier 0's assignment, which stores into the frame as it goes. In a body of 20 lines whose plan has seven such write-backs, the write-back path (the flush, the boxed scalar, the assignment) runs 1,940 instructions a call against 435 for tier 0's assignments. The first write of a variable in an activation allocates its box in both tiers, and the helper path around it costs about 280 a variable ("Measured", "Write-backs") | `WRITE_BACK_COST` |
| A variable written back inside a loop, stored by compiled code into the box its slot holds from the pass before | About 33, which is less than tier 0's assignment (about 60). The model charges it in full, because the saving of the native instruction already credits the assignment | `REWRITE_COST` (30) |
| A call inlined with a frame, no arguments | About 600 fewer. The functions involved account for 585: tier 0's call (368) and return (459), less the first start (152), the start (12), the register window (40) and the compiled code (38). The `f()` row of "Measured" with the entry added back gives about 640 | `SAVING_PER_FRAME` |
| A call inlined with a frame, three arguments | 510 to 630 fewer | |
| The first start of an inlined call in an entry | 152, once per entry of the compiled body for each call | |
| Scalar arithmetic | 134 fewer on doubles (`a + a`, `a * a`), 117 on integers | `SAVING_PER_ARITHMETIC` (120) |
| A scalar comparison, or one operand of `&&` or `||` | 86 to 97 fewer for a comparison with a constant (`x <- a > 1` against `x <- a`, and `a > 0 &&` against `a &&`), 84 for each of the two logic instructions of an operand | `SAVING_PER_COMPARISON` (85) |
| Another native instruction | `!` 132 fewer, `is.null` 145, an element store `x[[1L]] <- a` 84 and `x[i] <- a` 211, `length` 222, `a[2L]` 271, `a[[2L]]` 342, `max(a, b)` about 260, `sqrt` 540. A `list()` with its arguments written out also counts as one | `SAVING_PER_NATIVE` (130) |
| A `switch` on a string selector | About 200 fewer: compiled code compares the interned selector with the alternatives' names by identity and steps only for any other selector. A loop pass that picks one of four strings and switches on it runs 1,243 against 1,440 with the switch stepped | `SAVING_PER_NATIVE` (130) |
| An assignment of a variable compiled code keeps in a register | `x <- 1` 75 fewer, `x <- a` 94, `x <- y` 96 | `SAVING_PER_ASSIGNMENT` (75) |
| Starting a `for` loop | About 260 fewer: compiled code sets up the sequence and the counter itself. Loops of one, three and ten passes over `seq_len` leave 262 to 397 unexplained once their passes are priced | `SAVING_PER_LOOP_START` (260) |
| A read through tier 0's fast handler | `x <- a$p` 65 fewer with its assignment, so the read itself costs about 30 more | `FAST_READ_COST` (30) |
| A store through tier 0's fast handler | `x$p <- a` 128 more | `FAST_STORE_COST` (130) |
| A builtin call whose signals wait for tier 0 | 20 to 62 fewer: `trunc(a)` 605 against tier 0's 641, `c(a, 1)` 739 against 794, `dim(m)` 205 against 267, and with a named argument `c(u = a, v = 1)` 1,699 against 1,747 and `round(a, digits = 1L)` 2,193 against 2,213 | None: the model counts the call for nothing |
| A statement tier 0 runs as one fused pass (`x <- a * 2 + 1` on a vector) | 165 more: compiled code calls the pass through a helper. The model charges the statement's instructions as steps instead, which is more | |
| An inlined body, a native call or a traversal | The call and its boxing, estimated at 1,000 fewer | `SAVING_PER_CALL` |

Two facts in the table shape the design. A step can never be free, so a body that is one step
after another loses in compiled code whatever the entry costs, and such a body is not compiled.
And one call inlined with a frame covers the entry and one argument read with about 185 instructions to spare, so a thin wrapper around one
small callee is worth compiling only narrowly, and a body with two inlined calls clearly.

## The design

### A call compiles one of four ways

| The callee | Compiles to | Cost against tier 0's call |
|---|---|---|
| Has no effect and reads only its arguments | An inlined body (`Action::Inline`) | Saves the call |
| Has a plan that runs on registers until something needs its frame | An inlined frame (`Action::Frame`) | Saves the call |
| Is a typed or numeric closure with a native function | A native call (`Action::NativeCall`) | Saves the call and the boxing |
| Anything else | Tier 0's own call instruction, entered in place | A step |

Compiled code has no call path of its own for the last row. A call path of its own was measured
and rejected: it evaluated the arguments in compiled code and pushed the callee's frame through
the interpreter's general entry, and a body that made one such call ran about 940 instructions
more than in tier 0, the entry included, while the cost model credited the call as a saving
("Before" in the tables below). Tier 0's call instruction skips the promises at a site whose
arguments are effect free, so it is the cheaper call.

### Inlined frames for generic callees

An inlined frame runs the callee's plan on a window of registers above the caller's, with no
environment, no promises and no frame record. An instruction of the callee that could run R code or
look at the call is an exit that builds the frames first (`decisions/jit-ssa.md`, "Tier 1 leaves
compiled code through frame states"). Generic callees qualify under these rules:

- **A callee without type feedback is planned from its instructions alone.** Tier 0 runs a
  one-expression closure without an activation and records nothing about it. Every call of such a
  body runs the instructions before its first branch, so those count as run, and whatever follows
  the branch is planned as never run: an instruction there that needs the frame is an exit. Its
  values are boxed. A callee whose exits turn out frequent is no longer inlined (see "Code that
  keeps leaving is retired"), so a wrong guess costs a bounded number of exits and one recompile.
- **An argument may be any constant.** A string, `NULL` or a constant vector is passed as the
  object the call's syntax tree holds, which is what tier 0 binds. The callee treats it like any
  value a caller passes: its first element store copies.
- **A calling handler does not stop an inlined call.** While a call has no frame, an instruction
  run for it signals nothing. A plain error comes back unsignalled. A condition that is signalled
  where it is raised (a warning, or an error with a class of its own such as a subscript out of
  bounds) abandons the instruction instead, because its handler is R code that would see a stack
  without the call. Either way the exit repeats the instruction in tier 0 under the rebuilt
  frames, where it signals. That mechanism does not depend on whether a handler is established, so
  neither the call's start nor the quiet steps inside it test for one. A handler's R code runs
  only after an exit, where it finds every frame and every promise as tier 0 would have left them.
- **A profile summary does not stop an inlined call.** A profile that changes which path runs
  measures another program. The summary attributes an inlined callee's time to compiled code and
  to its caller's row. An exit under the summary pushes the frames it rebuilds, where a call
  that starts under the summary runs whole on the general path (`eval::Entering`).

These callees keep their frame, and their call is a step:

| The callee or the call | Why |
|---|---|
| The callee loops | A loop needs a counter and an entry of its own |
| The callee reads `...` or `..N` as a value, or the call passes `...` at a site tier 0 has not planned | The arguments are not known at the site |
| A formal the call leaves out has a default that is code | The default runs in the callee's frame |
| An argument the callee reads may have an effect | The effect must happen where a promise would be forced |
| The callee is longer than 512 instruction words, the nesting is deeper than 3, or the call is recursive | The compile is bounded |
| The callee is typed, or has more than 64 formals | A typed callee has its native function |
| The callee has a native entry (a base closure that tier 0 runs in native code) | Tier 0's call runs neither its body nor a frame |
| The callee's environment may not outlive the compiled code | The code holds the callee by its address |
| The callee runs an instruction only tier 0 has, or a call that needs its own frame, on every path | Every call would exit |

On the app-suite workload these are most callees, which is the limit stage 4 lifts.

### Steps run on a view of the activation that is kept

A step is an instruction compiled code hands to tier 0: a builtin with no native form, a call it
cannot inline, an assignment into a list. Tier 0 runs an instruction against its view of the
activation (the code, the constants, the registers, the frame header, the inline caches), and
building that view costs about as much as a simple instruction.

- **The view is built at an activation's first step and kept** (`bytecode::Stepper`, one per
  compiled activation and one per inlined call's activation). The addresses it holds do not move
  while the activation runs compiled. A stepped closure call that enters its callee in place points
  the interpreter's state at the callee's code while the callee runs, and every way out of the
  callee points it back at the caller, so the view survives the call.
- **A variable handed to tier 0 is the frame's own object while it is clean** (`box_for_tier0`,
  `crates/jit/src/codegen.rs`). An argument passed on, or a variable returned as it was loaded,
  is the object compiled code unboxed it from (the frame's value, or the value a promise or the
  enclosure holds), so it reaches tier 0 without a fresh box. Boxing it again would allocate on
  every call: a body that passes its argument to a closure and returns it spent about 1,900
  instructions a call in young collections.
- **A step's end is one byte**, not a result that carries a value or an unwind
  (`bytecode::StepEnd`). A failed step leaves its unwind in the view, and the helper takes it from
  there on the cold path.
- **A closure call is recognized by its opcode byte**, because tier 0 quickens no closure call's
  word, and every other instruction goes straight to its handler.

### The entry does only what an entry needs

- **A scheduled entry of a body with compiled code goes to the code**, without the tier schedule's
  cases for bodies that are still counting or recording.
- **The first start of an inlined call in an entry cannot panic**, so it runs without the panic
  guard and writes the call's activation record in place. A body that calls its callee once per
  entry starts every call this way, so the first start is the common start there.

### Code that keeps leaving is retired

Compiled code leaves for tier 0 at an exit. A failed speculation discards the code, and the body
recompiles without the speculation. An exit for another reason says nothing against the code: an
instruction failed, or an inline fast path of the body's own frame did not apply. Such an exit
costs more than several entries save, and some bodies take one on most calls: `tryCatchOne` leaves
whenever its expression signals, and `is()` returns through `return()` inside `switch`, which
unwinds through a step.

So every such exit counts, and "frequent" has one meaning throughout: at least 16 exits, and more
than one for every eight entries (`runtime::frequent`).

| What keeps leaving | Counted by | When frequent |
|---|---|---|
| An inlined frame that needs its real frame | `count_handoff`, per callee | The callee is marked to keep its frame, and the caller recompiles with the call as a step |
| The compiled body itself, through a pending unwind | `count_leave`, per body | The code is discarded and the body stays in tier 0 for good |
| One instruction of the body, through a hand-off or an abandoned signal | `count_exit`, per exit | The instruction is marked in the feedback (`feedback::HANDED_OFF`), and the body recompiles with it as a step |

The body's count covers a window: when 16 exits were not frequent among the entries since the
count began, the count starts again, so exits spread thinly over a long run never add up to a
retirement. A retirement is final, because the model has no evidence that a second compile of the
same body would leave less often. A body with a loop is exempt, because a loop entered by on-stack
replacement runs compiled without an entry being counted, so its entries do not say how much the
code ran.

An exit's count is measured against the work between its hand-offs: the body's entries plus the
passes of the innermost `for` loop around the instruction, so a read past the end on every pass
of a long loop is frequent and one at the end of each run of a loop is not. The remedy keeps the
body: the native form of `x[i]`, of integer arithmetic or of a builtin call has tier 0's step as
its general form, and the step handles in place what the native form left for. This is
JavaScriptCore's frequent exit site, with a step where the DFG would drop a speculation. An
instruction with no step to fall back on (a `for` over an empty sequence) refuses the body, and
so does a marked instruction that leaves again.

### The cost model counts the work saved

A loop-free body compiles when the work its plan saves per call, times the calls it expects, covers
the compile (`jit.rs`, `unpaid`). The saving is counted in tier-0 instructions the plan removes:

| The plan has | Saving per activation |
|---|---|
| An inlined frame | `SAVING_PER_FRAME`, plus what the callee's own plan saves |
| An inlined body, a native call, a traversal | `SAVING_PER_CALL` |
| A native instruction | `SAVING_PER_ARITHMETIC`, `SAVING_PER_COMPARISON` or `SAVING_PER_NATIVE`, by its kind |
| An assignment kept in a register | `SAVING_PER_ASSIGNMENT` |
| The start of a `for` loop | `SAVING_PER_LOOP_START` |
| A read through tier 0's fast handler | Minus `FAST_READ_COST` |
| A store through tier 0's fast handler | Minus `FAST_STORE_COST` |
| A builtin call whose signals wait for tier 0 | Nothing |
| A step | Minus `STEP_COST` |
| A closure call handed to tier 0 | Minus `CALL_STEP_COST` |
| A closure call into another callee's compiled code | Minus `DIRECT_CALL_COST` |
| The body's own recursive call | Minus `OWN_CALL_COST` |
| A variable that may differ from the frame before a step that can run R code | Minus `WRITE_BACK_COST` |
| The same inside a loop, for an unboxed scalar at a site with at most six such variables | Minus `REWRITE_COST` |
| The entry, for the share of calls that come from tier 0 | Minus `ENTRY_COST` |
| A variable read from the frame outside the loops | Minus `LOAD_COST` |

Only the instructions on paths the body has taken count (`Plan::ran`). Tier 0's `JumpUnless`
records each direction it takes, and the model follows the recorded directions from the entry. A
body that returns early on every call, such as `match.fun` given a function, has native work and
calls on a path it never runs, and a model that counts them compiles it for savings it never
makes.

A loop-free body counts the work of a mean call (`BodyWork::per_call`). Each block on a taken
path gets a share of the call: a two-way branch taken both ways splits its share evenly, a
`switch` gives each remaining arm and its default an equal share, and a branch the plan decided
(a guard, a `JumpUnless` taken one way) passes its whole share on. A recursive tree walk such as
`expr_tree`'s `evaluate` has five calls of itself in the body but makes about one per call, and
every call but the outermost comes from compiled code, so only the share of calls that come from
tier 0 pays `ENTRY_COST`. Summing every taken path and charging the entry on every call refused
`evaluate`, which compiled runs 13% fewer instructions a call than in tier 0.

A call that never ran while tier 0 recorded, such as the `stop()` under an argument check, counts
as no work, and so does the function lookup that feeds it.

A body is refused for good when its saving per call would not cover the compile even if it were
called `HORIZON_CALLS` times, which includes every body whose saving is zero or less. A body that
passes that test and is called too rarely waits and is asked again, and each refusal doubles the
wait. A body with an inlined frame is planned before the model is asked, because only the plan
knows what its callees save.

A body with loops is asked the same question in backward jumps instead of calls. When one of its
loops asks, the model counts the work of one pass through that loop, leaving out the loops nested
in it, because the body counts the backward jumps of all its loops together (`Plan::work`,
`BodyWork.hot`). The body compiles when that saving, times the backward jumps it expects, covers
the compile (`jit.rs`, `unpaid_loop`). It expects `HORIZON_EDGES` backward jumps, or as many as
the body has taken once that is more:

| The loop's pass saves | The body compiles |
|---|---|
| Enough that `HORIZON_EDGES` passes cover the compile | At the back-edge threshold |
| Less | Once it has taken as many backward jumps as the compile costs in passes, and at least twice as many as at the refusal |
| Nothing | Never from this loop, and it asks again when the taken backward jumps have doubled |

The first row holds every numeric loop in a body of a few hundred instructions: one native
instruction per pass is enough there. The second row is the large body with a loop that mostly
steps, such as base R's `rbind.data.frame` or `apply`: compiling it costs as much as millions of
its passes save, and most sessions never run that many. Waiting until tier 0 has run them bounds
the loss, because the compile then costs at most what tier 0 has spent on the saving it would have
made.

A hot `for` loop also says how many passes one run of it takes, and entering compiled code in
the middle of it costs an entry. A loop over a call's two arguments turns hot because the call
does, and each activation enters compiled code for a pass or two. So the model prices one call
of the body from the running loop: the work around the loops once, plus the loop's run length in
passes, less the entry. The loop's request is refused while that saves nothing (`jit.rs`,
`short_loop`), and the loop asks again after as many backward jumps again as the body has taken,
which a loop that sometimes runs long reaches soon. The run length decides, not the passes left
at the request: a loop of ten passes reaches the threshold on the same pass of every call, often
its last, and it repays the entry on the next call all the same. A `while` or `repeat` loop does
not say how long it runs and is not asked, and neither is a loop nested in another, whose passes
the outer loop multiplies.

A body with loops can also turn hot by its calls. Its profile holds the backward jumps it has
taken and the entries it has counted, so the model prices one call by measurement: the work
around the loops once, plus the mean pass through a loop for each backward jump the body takes
per entry, less the entry (`jit.rs`, `saving_per_call_with_loops`). That saving is asked the
same question as a loop-free body's (`unpaid`). A body whose loops run two passes per call is
thereby priced as the short body it is, and a body whose work around the loops is steps that
save nothing is left to its loops (`MOSTLY_TIER0`), which enter compiled code past those steps.

A body trained into a code image arrives hot by its entries at its first call, before the
session has counted a backward jump or a call rate for it. The session that trained the image
measured both, so the image keeps its decision: a body the training session compiled in the
default mode is flagged (`runtime::TRAINED`), and the measured tests pass a flagged body. The
tests that read only the plan apply to it as to any other body.

### Native forms on boxed values (stage 2, partly built)

The planner's types describe numbers and numeric vectors, and every other value is `Boxed`. Generic
code asks a boxed value a few questions that the object's header answers, so these calls compile
to a test of the header and a few loads, under the guard on the builtin's binding that every
speculated function has:

| Call | Native form | State |
|---|---|---|
| `is.null(x)`, `is.list(x)`, `is.character(x)`, `is.function(x)` and the other type predicates | A test of the kind byte against a set of kinds | Built |
| `length(x)` on a vector that is neither an object nor ALTREP | A load of the length | Built |
| `!x` and `is.na(x)` on a scalar without attributes that is not ALTREP (logical for `!`; logical, integer or double for `is.na`) | A load of the element and a compare | Built |
| `names(x)` on a vector that is neither an object nor ALTREP | A walk of the attribute list: the names attribute, or `NULL` when the vector has neither names nor `dim` | Built |
| `for (v in x)` over a character vector, a vector with attributes or a factor | The loop's counter in a register; the start prepares the sequence as tier 0 does, and each pass reads one element through tier 0's reader | Built |
| `x$name`, `x[["name"]]` on a plain list | The position cached for the list's names, then a load | Planned |
| `a == b`, `a != b` on string scalars | A pointer compare of the interned strings, `NA` aside | Planned |
| `missing(x)` in an inlined call | The call's own passing record, a constant | Planned |
| `nchar(x)`, `identical(a, b)` on scalars, `inherits(x, "class")` | A helper that runs no R code | Planned |

A value the test cannot answer (an object, where a method or a class decides, or an ALTREP
vector) calls the builtin on a cold path of the same code, not an exit, so a call site that sees
both keeps its compiled code.

A `for` loop over a pairlist stays in tier 0, because only tier 0's loop state holds the
position in the list: the loop's start hands the instruction to tier 0, and an entry in the
middle of such a loop is declined.

Arithmetic and comparison on boxed operands, such as `a == b` on strings or `x + y` on vectors
with attributes, runs as tier 0's step. The step dispatches only when an operand is an object,
which it tests, so in a call inlined without its frame it needs no frame and the callee keeps its
inlined form. An operand whose type the planner does not know keeps the step opaque.

Every other builtin call from compiled code is one helper call with its signals deferred. A builtin
that has a condition to signal while a handler waits abandons the call, so the body leaves and
tier 0 signals under the real frame. The call therefore needs no handler test and no write-back of
the variables before it, with or without handlers established. The helper tests the arguments
first: one that could run R code (an object, an environment, an ALTREP vector) sends the call to
the validated step instead.

When the arguments are positional and the plan knows the builtin, compiled code passes the
builtin's definition and the call expression as constants to `jit_call_positional`. That helper
makes the call with `call_positional`, the function tier 0 uses for the same instruction, so both
tiers choose the builtin's entry the same way. Every other call goes through `jit_call_builtin`,
which runs tier 0's instruction.

### Stretches (stage 3, planned)

Consecutive steps run as one stretch: compiled code writes back the variables once, tier 0's
dispatch loop runs from the first instruction to the last, and compiled code reloads once. A body
whose plan is one stretch is not compiled.

The measurements that motivate stretches come from the "helper of 20 lines" body of
`r15_plain_function_bodies.R`: two inlined frames, ten native instructions, four steps that can
run R code and a loop over strings. Compiled, it runs within 1% of tier 0's instructions. What
the inlined frames and the native instructions save is spent on the entry, on the steps' helper
calls, and above all on writing the variables back before each step that can read the frame. The
model charges each of those write-backs, so the body stays in tier 0 in every mode but `stress`.
One write-back and one reload per stretch is the structural answer for such a body, and a direct
call from compiled code into a callee's compiled code (stage 4) removes the entry that every
compiled callee pays.

### Forced compilation costs no more than tier 0

`RY_JIT=force` asks for compiled code as early as possible: a body is asked about at its second
entry and a loop at its first backward jump. It skips the model's payback tests, which weigh the
compile against the calls a body expects, and keeps the steady-state tests: a body or loop whose
compiled activation the model prices above tier 0's is refused in this mode too (`SMALL` for a
saving per call of zero, `STEPPING_LOOP`, `MOSTLY_TIER0`, `SHORT_LOOP`). The rule forced
compilation meets is therefore per compiled body: in the steady state a compiled activation runs
at most the instructions tier 0 runs for it. The "Forced" columns below measure that. The
session's total time includes every compile, which is the cost the mode is asked to pay.

`RY_JIT=stress` compiles every body that compiles at all, whatever the model says. The
differential tests, the everything-compiled oracle engine and the fuzzers run it, because their
subject is whether compiled code agrees with tier 0, and the bodies the model refuses reach the
most exits.

## Measured

Each row is one pattern of `tools/bench/appsuite/patterns/r15_plain_function_bodies.R`: a closure
called from a loop, in callgrind instructions per call, the loop included. The counts cover 32,000
calls that start after a collection. "Default" is the tier as a session runs it, and "Forced" is
`RY_JIT=force`.

| Body | JIT off | Default | Forced |
|---|---|---|---|
| f() with no argument | 1,627 | 1,544 | 1,544 |
| a function that defines and calls a function | 5,422 | 5,437 | 5,437 |
| lapply over 3 with a function that reads a local | 18,566 | 18,578 | 18,579 |
| two argument guards with stop() | 3,961 | 2,379 | 2,379 |
| a function that passes ... on | 3,777 | 3,793 | 3,794 |
| field(x, name) as x[[name]] | 2,201 | 2,213 | 2,212 |
| 10 scalar assignments | 4,339 | 1,988 | 1,987 |
| if / else if chain on a string | 5,807 | 5,824 | 5,826 |
| switch() on a string | 2,218 | 2,230 | 2,230 |
| reads of x$a, x$a$b, x[['a']][['b']] | 5,047 | 4,204 | 4,204 |
| writes of x$a, x[['a']], x$a$b | 14,203 | 14,221 | 14,220 |
| f(a) with one argument | 1,776 | 1,735 | 1,736 |
| for loop that sums 10 elements | 9,543 | 3,967 | 3,967 |
| for loop that fills 10 elements | 9,066 | 5,010 | 5,010 |
| for loop that copies 5 list fields | 17,131 | 17,273 | 17,241 |
| list() of 4 named fields with paste0() | 9,129 | 9,143 | 9,143 |
| helper of 20 lines | 22,140 | 22,187 | 22,189 |
| f(a, b, c) by position | 1,896 | 1,758 | 1,758 |
| f(a, b = , c = ) by name | 1,899 | 1,758 | 1,758 |
| f(a) with two default arguments | 3,051 | 3,065 | 3,065 |
| a function that passes 3 arguments on | 2,852 | 1,985 | 1,985 |
| a chain of 5 calls | 5,016 | 3,784 | 3,784 |
| a function that tests missing(b) | 3,066 | 3,082 | 3,080 |
| a function that returns early | 1,915 | 1,904 | 1,903 |

The same loops inside `withCallingHandlers`, as a test suite runs them:

| Body | JIT off | Default | Forced |
|---|---|---|---|
| f() with no argument | 1,825 | 1,737 | 1,744 |
| a function that defines and calls a function | 5,478 | 5,495 | 5,495 |
| lapply over 3 with a function that reads a local | 18,632 | 18,649 | 18,649 |
| two argument guards with stop() | 3,961 | 2,380 | 2,380 |
| a function that passes ... on | 4,662 | 4,679 | 4,679 |
| field(x, name) as x[[name]] | 3,142 | 2,429 | 2,429 |
| 10 scalar assignments | 5,370 | 2,407 | 2,407 |
| if / else if chain on a string | 6,028 | 6,045 | 6,045 |
| switch() on a string | 2,218 | 2,235 | 2,235 |
| reads of x$a, x$a$b, x[['a']][['b']] | 5,047 | 4,204 | 4,204 |
| writes of x$a, x[['a']], x$a$b | 14,221 | 14,238 | 14,238 |
| f(a) with one argument | 2,746 | 2,154 | 2,154 |
| for loop that sums 10 elements | 10,536 | 5,456 | 5,456 |
| for loop that fills 10 elements | 9,070 | 5,015 | 5,015 |
| for loop that copies 5 list fields | 17,129 | 17,272 | 17,241 |
| list() of 4 named fields with paste0() | 9,125 | 9,143 | 9,143 |
| helper of 20 lines | 23,462 | 23,510 | 23,510 |
| f(a, b, c) by position | 2,867 | 2,177 | 2,177 |
| f(a, b = , c = ) by name | 2,867 | 2,177 | 2,177 |
| f(a) with two default arguments | 4,043 | 4,060 | 4,060 |
| a function that passes 3 arguments on | 4,636 | 2,404 | 2,404 |
| a chain of 5 calls | 7,746 | 4,963 | 4,963 |
| a function that tests missing(b) | 3,063 | 3,080 | 3,080 |
| a function that returns early | 2,942 | 2,323 | 2,323 |

The patterns of `tools/bench/appsuite/patterns/r02_argument_checks.R`:

| Body | JIT off | Default | Forced |
|---|---|---|---|
| function with an argument check | 145,301 | 145,403 | 145,377 |
| match.arg() | 9,102 | 9,134 | 9,115 |
| stopifnot() with two conditions | 6,379 | 6,419 | 6,396 |
| identical() of two short vectors | 3,987 | 4,000 | 4,000 |
| check_args(...) alone | 106,406 | 106,474 | 106,475 |
| list(...) of three values | 5,863 | 5,880 | 5,880 |
| ifelse() on a scalar | 4,129 | 4,144 | 4,144 |
| nested ifelse() with is.na() | 11,169 | 11,183 | 11,184 |
| isTRUE() | 4,092 | 4,104 | 4,104 |
| inherits(x, 'Date') | 1,873 | 1,889 | 1,889 |
| is(x, 'character') | 4,393 | 4,405 | 4,405 |
| missing() and default arguments | 4,899 | 4,914 | 4,917 |

With the tier on, tier 0 counts back edges and entries for it: 17 instructions per back edge, the
measuring loop's included. A count that is 17 above "JIT off" is therefore a body that runs in
tier 0 unchanged, and a body with loops of its own or with closures called from a builtin pays the
same counts again. No row of either mode is above "JIT off" by more than those counts, which stay
under 1% of every row.

The rows that gain are bodies with an inlined frame, native arithmetic, a loop with a native
counter or a field read, and they gain most under a handler, where tier 0's call makes promises:
a chain of five calls runs in under two thirds of tier 0's instructions there. Every body of
`r02_argument_checks.R` is steps around builtins and closures that keep their frame, so none
compiles and both modes match tier 0.

The two modes agree on every row, because forced compilation keeps the tests of what a compiled
activation costs. What it adds is the compiles. The `bodies` section of the app-suite workload
(`tools/bench/appsuite/app_workload.R`) shows both, in instructions for the whole process at two
scales:

| Scale | JIT off | Default | Forced |
|---|---|---|---|
| 0.1 | 1,377,828,236 | 1,384,168,284 | 3,089,804,953 |
| 0.2 | 2,337,249,486 | 2,348,551,206 | 4,050,783,519 |
| Difference | 959,421,250 | 964,382,922 | 960,978,566 |

The difference between the scales is the section's steady state, where the three modes are
within 1% of each other. The rest of the forced column is compiling every body that passes the
steady-state tests at its second entry.

On the app-suite workload the default mode compiles one body, the loop that drives the `bodies`
section, and JIT on runs 0.3% more instructions than JIT off (`SCALE=0.3`). The hot bodies are steps around
calls that keep their frame (they pass `...`, run an instruction only tier 0 has, or call a
closure that needs its own frame), with a few native instructions between them, and the model
prices their write-backs above what the native instructions save. With the model's constants
lowered by hand until three of the `bodies` section's bodies compile, the section runs level
with tier 0: each entry of a compiled body costs about 1,000 instructions through the scheduled
entry, its write-backs cost about 1,250 a round, of which 63% are the first write of a variable
in a fresh frame, and the three compiles cost about 100M instructions, 80% of them in Cranelift.
So the workload's ceiling for this tier is set by the entry and the compile, not by the calls
between compiled bodies, and the order of the stages follows that: a lean entry and a cheaper
compile before stretches and direct calls.

The entry boxes a scalar result from the heap's free cells without the helper's handle scope, and
clears its register window inline: a body of eight additions on one argument runs 1,517
instructions a call compiled against 2,029 in tier 0. With every constant of the model at its
measured value ("What compiled code costs against tier 0"), the workload compiles nothing. Of the
bodies the model refuses at `SCALE=0.3`, 54 do too little natively to repay the entry, 11 run too
rarely and 9 have no type feedback yet; the `bodies` driver loop is refused because it has not
run long enough to repay its compile. The JIT on runs 26.618G instructions against 26.565G with
it off (+0.20%), which is the cost of counting and deciding. cli's `match_selector`, a `while`
loop around two closure calls, shows the model's remaining error: it predicts about 65
instructions saved per call where compiled code runs about 65 more (30,414 against 30,349), and
it is refused only because it runs too rarely. A closure call handed to tier 0 costs about 225
more than tier 0's own call, so the bodies the model refuses are mostly steps between which too
little runs natively: the levers are a cheaper entry and compile for loop-free bodies, inlining
through `...`, and a direct call into a callee's compiled code.

A direct call pushes the frame tier 0 pushes for its own call and runs the callee's compiled code
on it, so `sys.call`, `sys.function`, `parent.frame`, `on.exit`, handlers and restarts see the
frames tier 0 makes. It costs about 140 more than tier 0's call and about 85 less than a call
handed to tier 0, so it pays only inside a body that compiles for its own native work.
A recursive body that is mostly calls pays once its own calls skip tier 0's machine:
`jit::enter_direct` enters proven loop-free code nested in the caller's entry, sharing the
caller's parked state, and an own call reuses the caller's code and hints. Compiled code also
computes before the call each argument that tier 0 would compute with `simple_value` (slot reads,
`x$name`, scalar arithmetic and comparisons, guarded by the operators' bindings), natively on the
caller's frame, and hands the values to the frame's push, which binds them where tier 0 would run
`simple_value` on the argument's code (`bytecode::simple_steps`). A result that could be `NA`,
`NaN` or an integer overflow is left to the push. `expr_tree`'s `evaluate` runs
1,136 instructions a call compiled against 1,623 in tier 0. Compiled code loads an argument
reference without the general force: a forced reference gives its value, and an unforced one
with simple code computes it on the caller's slots (`bytecode::read_simple_argument`).

### Write-backs

A loop that assigns scalars and calls a closure writes the same variables back on every pass.
The kernel is two such loops, with seven write-backs per pair of passes (callgrind instructions
per pair, every body compiled, the callee too):

| | Per pair of passes | Of which the write-back path |
|---|---|---|
| Tier 0 | 3,230 | |
| Compiled, every write through the guarded helper | 4,511 | 1,277 |
| Compiled, the helper stores into the box the slot holds | 3,896 | 663 |
| Compiled, the store inline in the loop | 3,466 | 232 |

The compiled rows include the entry of the compiled callee, which costs about 600 more per
pair than tier 0 runs it for, so the default mode, which leaves the callee in tier 0, runs the
loops below tier 0. The guarded helper pays a panic guard and a handle scope per variable, then
tier 0's own in-place assignment. The helper's direct path tests the box and stores, at about
93 a variable, and the inline store costs about 33.

Outside a loop the frame is fresh and each write-back allocates the variable's box, as tier 0's
first assignment does. A straight-line body that writes three variables back before a call
spends 831 instructions on the path (870 through the guarded helper), so `WRITE_BACK_COST`
holds there, and the inline store is emitted only at sites inside a loop.

## How it compares

| System | What it does for generic code | ry |
|---|---|---|
| JavaScriptCore DFG, V8 Maglev | Inline small callees by feedback, replace property reads by a shape check and a load, keep values in registers | Inlined frames and registers are built. Kind checks and the position cached for a list's names are stage 2 |
| Ř | Elides environments and promises, and specializes a callee per call context | An inlined frame is both elisions at once. A callee's plan is built once per compilation of a caller, with the arguments of each site checked against it |
| JavaScriptCore Baseline, V8 Sparkplug | A template per bytecode, reusing the interpreter's inline caches | Rejected after measurement: dispatch and decoding are a small share, and tier 0 already quickens and caches |
| YJIT | A block version per type context | Not adopted: generic R values need a kind test per use, which the guard on entry to a native form already is |
| LuaJIT | Traces through calls, each exit with a snapshot of the interpreter's state | Not adopted: a trace through an R call needs the same snapshots as an inlined frame's exits, and method inlining has them without a trace recorder |

## Stages

Each stage is one change, measured with the app-suite workload's total time and compiled share,
the per-pattern instruction counts above, and the kernels, public and code-bases suites.

1. **Built.** Inlined frames for generic callees (no feedback, constant arguments, calling
   handlers, the profile summary), tier 0's own call in place of compiled code's, steps on a kept
   view that survives a stepped closure call, the frame's own objects handed to tier 0, the
   leaner entry, retiring code that keeps leaving, and the cost model in saved work.
2. **Partly built.** Type predicates and `length` on the value's header, builtin calls with
   deferred signals, loops over boxed sequences, boxed arithmetic inside inlined frames, the exit
   profile that turns an instruction that keeps leaving into a step, a body with loops priced by
   its measured passes per call, write-backs charged in the model, write-backs inside a loop
   stored in place by compiled code, and forced compilation held to tier 0's cost per body.
   Planned:
   the other native forms in the table.
3. Planned. Stretches of tier-0 instructions.
4. **Partly built.** A direct call from compiled code into a callee's compiled code, and a
   `switch` on a string selector compared by identity against the interned names. Planned: calls
   with a frame made from an inlined frame, `...` passed through, argument expressions that are
   effect-free builtin calls, and a compiled entry cheap enough for recursion.
