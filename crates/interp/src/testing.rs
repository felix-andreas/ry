//! The interpreter's fuzz contracts, shared by the in-tree harness (`tests/test_fuzz.rs`) and the
//! coverage-guided `fuzz/` targets so both check exactly the same properties. Each one runs
//! without base R or libR, on an interpreter it installs on first use.

use {
    crate::{
        bytecode, code_image, deparse, eval,
        handles::Held,
        lower, serialize,
        unwind::Unwind,
        values::{self, holds_stand_in},
    },
    heap::{
        Heap,
        object::{CARD_ELEMENTS, LARGEST_SMALL_BYTES, Sexp, SexpType, VECTOR_DATA_OFFSET},
    },
    smallvec::SmallVec,
    std::sync::{Mutex, Once},
    syntax::testing::Entropy,
};

/// Runs `body` with the interpreter installed. The interpreter is single-threaded, so callers on
/// different threads take turns.
pub fn with_interpreter<T>(body: impl FnOnce() -> T) -> T {
    static INSTALL: Once = Once::new();
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    INSTALL.call_once(|| {
        let heap: &'static mut Heap = Box::leak(Box::new(Heap::new()));
        // SAFETY: the heap lives for the rest of the process, and the lock above keeps every
        // use of the interpreter on one thread at a time.
        unsafe {
            crate::install(heap, crate::default_hooks());
            crate::interp().show_error_messages = false;
        }
    });
    body()
}

/// Lowering any text must not panic: it either fails with a parse error or produces expressions,
/// and every expression it produces must deparse without panicking.
pub fn check_lowering_input(text: &str) {
    refusal(text);
}

/// `ry check` and the runtime give one verdict on a text: the runtime refuses to parse it exactly
/// when the `syntax` crate's parse holds an error outside a `#:` comment. A text only one of them
/// refuses is a script that runs with a syntax diagnostic in the editor, or one the editor calls
/// clean and the runtime stops on.
///
/// The same text with `#: ` before every line is all comments to R, so the runtime must parse it
/// whatever the lines hold.
///
/// A text that holds a stand-in for a byte outside UTF-8 is exempt: only the runtime reads such
/// bytes, and it refuses them where GNU R's lexer does.
pub fn check_parse_verdict(text: &str) {
    if holds_stand_in(text) {
        return;
    }
    let mut commented = String::with_capacity(text.len() + 16);
    commented.push_str("#: ");
    for character in text.chars() {
        commented.push(character);
        if matches!(character, '\n' | '\r') {
            commented.push_str("#: ");
        }
    }
    for (text, is_comments) in [(text, false), (commented.as_str(), true)] {
        let diagnosed = syntax::parse(text)
            .errors()
            .iter()
            .find(|error| !error.in_annotation)
            .map(|error| error.message.clone());
        match (&diagnosed, &refusal(text)) {
            (None, Some(refused)) => {
                panic!("the syntax crate accepts {text:?} and the runtime refuses it: {refused}")
            }
            (Some(diagnosed), None) => {
                panic!("the runtime parses {text:?} and the syntax crate reports: {diagnosed}")
            }
            (Some(diagnosed), Some(_)) if is_comments => {
                panic!("{text:?} is all comments to R and is refused: {diagnosed}")
            }
            _ => {}
        }
    }
}

/// The runtime's reason to refuse `text`, or `None` once it has parsed the text and deparsed
/// every expression.
fn refusal(text: &str) -> Option<String> {
    with_interpreter(|| {
        let mark = crate::heap().handle_mark();
        // SAFETY: the interpreter is installed.
        let refused = unsafe {
            match lower::parse_text(text, "<fuzz>") {
                Ok(expressions) => {
                    for index in 0..values::length(expressions) {
                        deparse::deparse_lines(
                            expressions.element(index),
                            60,
                            deparse::options::KEEP_INTEGER,
                        );
                    }
                    None
                }
                Err(Unwind::Error(error)) => Some(error.message),
                Err(other) => Some(format!("{other:?}")),
            }
        };
        crate::heap().release_handles(mark);
        refused
    })
}

/// A base tree saved by another build has that build's prologues in its functions, among them
/// ones in front of closures a function defines. Installing a fast path must hash such a body
/// as the code GNU R has, and leave this build's prologue alone in it: an inner closure gets
/// its prologue from this build's own table afterwards.
pub fn check_saved_prologues_replaced() {
    const PLAIN: &str = "function(x) { inner <- function(y) y + 1; inner(x) }";
    const SAVED: &str = "function(x) { .Internal(ryOuter()); \
        { inner <- function(y) { .Internal(ryGone()); y + 1 }; inner(x) } }";
    const INSTALLED: &str =
        "function(x) { .Internal(ryOuter()); { inner <- function(y) y + 1; inner(x) } }";
    with_interpreter(|| {
        let mark = crate::heap().handle_mark();
        // SAFETY: the interpreter is installed, and the handle scope roots what is parsed.
        let checked = unsafe {
            (|| -> Result<(), Unwind> {
                let parts = |text: &str| -> Result<(Sexp, Sexp), Unwind> {
                    let definition = lower::parse_text(text, "<test>")?.element(0);
                    Ok((definition.cdr().car(), definition.cdr().cdr().car()))
                };
                let hash_of = |formals: Sexp, body: Sexp| {
                    let mut hash = crate::session::FNV_OFFSET;
                    crate::session::stable_hash(formals, &mut hash);
                    crate::session::stable_hash(body, &mut hash);
                    hash
                };
                let (formals, plain) = parts(PLAIN)?;
                let expected = hash_of(formals, plain);
                let (_, installed) = parts(INSTALLED)?;
                let wanted = hash_of(formals, installed);
                for (label, text) in [("plain", PLAIN), ("saved", SAVED), ("installed", INSTALLED)]
                {
                    let (_, body) = parts(text)?;
                    let (hash, unchanged) = crate::handles::with(|context| {
                        let formals = crate::handles::adopt(context, formals);
                        let body = crate::handles::adopt(context, body);
                        let block = crate::base_fast_paths::with_prologue(
                            context, formals, body, "f", "ryOuter", expected, false,
                        )?;
                        let Some(block) = block else {
                            panic!("the {label} body did not hash as GNU R's code");
                        };
                        Ok((hash_of(formals.raw(), block.raw()), block.is(body)))
                    })?;
                    assert_eq!(
                        hash, wanted,
                        "the {label} body did not come out with this build's prologue alone"
                    );
                    if label == "installed" {
                        assert!(unchanged, "a body that needs no change was rebuilt");
                    }
                }
                Ok(())
            })()
        };
        crate::heap().release_handles(mark);
        if checked.is_err() {
            panic!("the prologue check raised an R error");
        }
    });
}

/// Reading any byte stream as a serialized object must fail with an R error or succeed, never
/// panic. Returns whether the stream read as an object.
///
/// A valid stream can name more memory than it holds: a compact sequence is three numbers and
/// reads as a vector of any length. The check therefore runs with a low ceiling on one
/// allocation, so that its memory is bounded by the size of the input.
pub fn check_unserialize_input(bytes: &[u8]) -> bool {
    const ALLOCATION_CEILING: usize = 16 * 1024 * 1024;
    with_interpreter(|| {
        let mark = crate::heap().handle_mark();
        let ceiling = crate::heap().set_allocation_ceiling(ALLOCATION_CEILING);
        // SAFETY: the interpreter is installed.
        let read = unsafe { serialize::unserialize(bytes, values::nil()).is_ok() };
        crate::heap().set_allocation_ceiling(ceiling);
        crate::truncate_frames(crate::interp(), 0);
        crate::interp().foreign_calls.clear();
        crate::heap().release_handles(mark);
        read
    })
}

/// Generates a program over `a` and `b` and checks that the tier-0 bytecode agrees with the AST
/// evaluator on it: the program's value evaluated directly must equal its value as a closure body
/// on each of the first three calls, the second and later of which run compiled bytecode. The
/// compiled body runs in a slot frame, so it runs again with the frame's environment in each of
/// its states, reached before the body and after it: made but binding nothing, holding the one
/// variable a lookup asked for, and holding every variable. Invariants are on, so the frame is
/// checked whenever its environment takes every variable.
pub fn check_bytecode_agreement(entropy: &mut impl Entropy) {
    syntax::testing::enable_invariants();
    let body = program(entropy);
    let arguments = [
        "3L",
        "-2.5",
        "NA",
        "TRUE",
        "2147483647L",
        "0",
        "NA_integer_",
        "[3L]",
        "[-2.5, 1]",
        "[TRUE]",
    ];
    let a = arguments[entropy.below(arguments.len())];
    let b = arguments[entropy.below(arguments.len())];
    check_bytecode_program(&body, a, b);
}

/// [`check_bytecode_agreement`]'s check of one program, `body`, with `a` and `b` bound to the
/// given argument texts.
pub fn check_bytecode_program(body: &str, a: &str, b: &str) {
    syntax::testing::enable_invariants();
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        let (direct, compiled) = unsafe { outcomes(body, a, b) };
        for (call, outcome) in compiled.iter().enumerate() {
            assert_eq!(
                &direct,
                outcome,
                "call {}: `{body}` with a = {a}, b = {b}",
                call + 1
            );
        }
    });
}

/// One compiled arithmetic site, called with a seeded sequence of operand pairs of changing
/// kinds, agrees with the AST evaluator on every call. Tier 0 specializes the site to the kinds
/// it sees and must undo the specialization when they change, give up after repeated undos,
/// and leave an NA or overflowing integer result and every operand that is not a plain scalar
/// to the generic instruction.
pub fn check_quickening_agreement(entropy: &mut impl Entropy) {
    syntax::testing::enable_invariants();
    const OPERANDS: &[&str] = &[
        "3L",
        "-7L",
        "2147483647L",
        "-2147483647L",
        "NA_integer_",
        "0L",
        "2.5",
        "-0.0",
        "NaN",
        "NA_real_",
        "Inf",
        "1e308",
        "TRUE",
        "NA",
        "c(1L, 2L)",
        "c(a = 1)",
        "c(x = 2L)",
        "[3L]",
        "[1.5]",
    ];
    const OPERATORS: &[&str] = &[
        "+", "-", "*", "/", "==", "!=", "<", ">", "<=", ">=", "^", "%%",
    ];
    let operator = OPERATORS[entropy.below(OPERATORS.len())];
    let body = match entropy.below(3) {
        0 => format!("a {operator} b"),
        1 => format!("r <- a; j <- 0L; while (j < 3L) {{ r <- r {operator} b; j <- j + 1L }}; r"),
        _ => format!("x <- a {operator} b; y <- b {operator} a; c(x, y)"),
    };
    let mut calls: Vec<(&str, &str)> = Vec::new();
    for _ in 0..2 + entropy.below(10) {
        // Runs of one kind let a site specialize before the kind changes.
        let a = OPERANDS[entropy.below(OPERANDS.len())];
        let b = OPERANDS[entropy.below(OPERANDS.len())];
        for _ in 0..1 + entropy.below(3) {
            calls.push((a, b));
        }
    }
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            run(&format!("f <- function(a, b) {{ {body} }}"));
            for (call, &(a, b)) in calls.iter().enumerate() {
                let direct = run(&format!("a <- {a}\nb <- {b}\n{{ {body} }}"));
                let compiled = run(&format!("f({a}, {b})"));
                assert_eq!(
                    direct,
                    compiled,
                    "call {}: `{body}` with a = {a}, b = {b}, after {:?}",
                    call + 1,
                    &calls[..call]
                );
            }
        }
    });
}

/// Tier 0 resumes an activation at any pc it reaches, as it does when the optimizing tier
/// deoptimizes there. A test tier takes every activation of a random closure over at entry,
/// single-steps it through `k` instructions, and hands it back through the same
/// [`bytecode::TierExit::Resume`] path compiled code exits by. For every `k` up to the number
/// of instructions the call runs, the result must equal tier 0's alone.
pub fn check_resume_at_every_pc(entropy: &mut impl Entropy) {
    use {
        bytecode::{Machine, Stepped, Tier, TierExit},
        std::cell::Cell,
    };
    thread_local! {
        static TARGET: Cell<Option<Sexp>> = const { Cell::new(None) };
        static BUDGET: Cell<Option<usize>> = const { Cell::new(None) };
        static STEPS: Cell<usize> = const { Cell::new(0) };
    }
    unsafe fn enter(machine: &mut Machine<'_>) -> Option<TierExit> {
        if TARGET.get() != Some(machine.function) {
            return None;
        }
        // Only the outermost activation is taken over, so a recursive call runs in tier 0.
        let budget = BUDGET.take()?;
        let mut pc = 0;
        for taken in 0..budget {
            match unsafe { bytecode::step(machine, pc) } {
                Ok(Stepped::At(next)) => pc = next,
                Ok(Stepped::Returned(value)) => {
                    STEPS.set(taken + 1);
                    return Some(TierExit::Finished(Ok(value)));
                }
                Err(unwind) => {
                    STEPS.set(taken + 1);
                    return Some(TierExit::Finished(Err(unwind)));
                }
            }
        }
        STEPS.set(budget);
        Some(TierExit::Resume { pc, pending: None })
    }
    syntax::testing::enable_invariants();
    let body = program(entropy);
    let arguments = [
        "3L",
        "-2.5",
        "NA",
        "TRUE",
        "2147483647L",
        "0",
        "[3L]",
        "[-2.5, 1]",
    ];
    let a = arguments[entropy.below(arguments.len())];
    let b = arguments[entropy.below(arguments.len())];
    with_interpreter(|| {
        // SAFETY: the interpreter is installed, and the test tier is removed before returning.
        unsafe {
            // Restores the tier even when an assertion fails, so later tests sharing the
            // interpreter do not run under the test tier.
            struct Restore(Option<Tier>);
            impl Drop for Restore {
                fn drop(&mut self) {
                    TARGET.set(None);
                    bytecode::set_tier(self.0);
                }
            }
            let _restore = Restore(bytecode::tier().copied());
            // Installed before `f` exists, so its first entry already schedules the tier.
            bytecode::set_tier(Some(Tier {
                enter,
                entry_threshold: 1,
                worth_recording: |_| false,
                back_edge: |_, _| None,
                back_edge_threshold: bytecode::NEVER,
                call: |_| None,
                ahead: |_| {},
            }));
            let reset = format!("a <- {a}\nb <- {b}\ns <- 7L\nk <- 0L\ni <- 0L");
            run(&reset);
            run(&format!("f <- function(a, b) {{ {body} }}"));
            let function = values::install("f")
                .and_then(|symbol| eval::eval(symbol, values::global_env()))
                .ok();
            TARGET.set(function);
            let call = format!("f({a}, {b})");
            // With no budget the test tier declines, so this call runs in tier 0 alone.
            let alone = run(&call);
            let mut budget = 0;
            loop {
                run(&reset);
                BUDGET.set(Some(budget));
                STEPS.set(0);
                let resumed = run(&call);
                assert_eq!(
                    alone, resumed,
                    "resumed after {budget} instructions: `{body}` with a = {a}, b = {b}"
                );
                assert!(BUDGET.take().is_none(), "the test tier never took `f` over");
                if STEPS.get() < budget {
                    break;
                }
                budget += 1;
            }
        }
    });
}

/// A random element-wise tree over vector operands, the shape the tier-0 compiler fuses into
/// one pass, gives the same value from the fused pass as from the AST evaluator: the same NA
/// and NaN payloads, the same NA on integer overflow, the same recycling and reductions.
pub fn check_fused_agreement(entropy: &mut impl Entropy) {
    let operands = [
        "rep(c(1.5, NA, -2, NaN, 0, 1e308), 40)",
        "rep(c(NaN, 2, NA, -0.5, 3, -1e308), 40)",
        "rep(c(2147483647L, -3L, NA, 0L, 7L, -2147483647L), 40)",
        "rep(c(1L, 2L, 3L, 4L, 5L, 6L), 40)",
        "rep(c(TRUE, NA, FALSE, TRUE, FALSE, TRUE), 40)",
        "rep(c(0.25, -4, 9, 1, 16, 100), 40)",
        "rep(c(2, -1), 40)",
        "rep(c(3L, 1L, 2L), 40)",
        "c(2, -1)",
        "5",
        "-2L",
        // Builtins only: the interpreter here has no base R closures such as `complex()`.
        "rep(c(1.5-2i, NA, NaN+1i, Inf+0i, 0i, -1e308+1e308i), 40)",
        "rep(c(0.5+0.5i, -1i, 2+0i), 80)",
        "2+0i",
    ];
    let a = operands[entropy.below(operands.len())];
    let b = operands[entropy.below(operands.len())];
    let tree = fused_expression(entropy, 3);
    let body = match entropy.below(5) {
        0 => format!("sum({tree})"),
        1 => format!("any({tree})"),
        2 => format!("all({tree})"),
        _ => tree,
    };
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        let (direct, compiled) = unsafe { outcomes(&body, a, b) };
        for (call, outcome) in compiled.iter().enumerate() {
            assert_eq!(
                &direct,
                outcome,
                "call {}: `{body}` with a = {a}, b = {b}",
                call + 1
            );
        }
    });
}

/// Generates nested calls that pass variables and code as arguments, and checks that the compiled
/// closure, whose calls hand their callees pooled argument references, agrees with the AST
/// evaluator, whose calls make ordinary promises. The callees force their arguments late or not at
/// all, write the caller's variable through `parent.frame` before forcing, keep an argument in a
/// closure that outlives the call, and pass `...` on whole or as `..1` and `..2`, which a slot
/// frame cannot express as references, so building the call's arguments gives up part way. The
/// forwarding sites meet a `...` of ever different counts and names, some of which do not match
/// the callee, so each site's plan for what `...` held is made, checked, refused and remade. Each
/// call's references go back to the pool when it returns, so later calls reuse references that
/// earlier ones forced, and the runs before and after the frame gets its environment check
/// references made both ways.
pub fn check_argument_reference_agreement(entropy: &mut impl Entropy) {
    syntax::testing::enable_invariants();
    const OPERANDS: &[&str] = &["3L", "-2L", "0L", "7L", "NA_integer_"];
    let mut statements = vec!["x <- a".to_owned(), "y <- b".to_owned()];
    for _ in 0..1 + entropy.below(5) {
        let target = ["x", "y"][entropy.below(2)];
        let statement = match entropy.below(5) {
            0 => format!(
                "kept <- keep({}); {target} <- {target} + 1L; {target} <- kept()",
                reference_argument(entropy, 1)
            ),
            1 => format!(
                "{target} <- {}({}, {})",
                ["dots", "forward"][entropy.below(2)],
                reference_argument(entropy, 1),
                reference_argument(entropy, 1)
            ),
            2 => {
                let arguments: Vec<String> = (0..entropy.below(4))
                    .map(|_| {
                        let name = ["", "", "p = ", "q = "][entropy.below(4)];
                        format!("{name}{}", reference_argument(entropy, 1))
                    })
                    .collect();
                format!(
                    "{target} <- {}({})",
                    ["forward", "around"][entropy.below(2)],
                    arguments.join(", ")
                )
            }
            _ => format!("{target} <- {}", reference_call(entropy, 2)),
        };
        statements.push(statement);
    }
    statements.push("c(x, y)".to_owned());
    let body = statements.join("\n");
    let a = OPERANDS[entropy.below(OPERANDS.len())];
    let b = OPERANDS[entropy.below(OPERANDS.len())];
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        let (direct, compiled) = unsafe {
            run("parent <- function(n) .Internal(parent.frame(n))");
            run("late <- function(p, q) { q; p }");
            run("lazy <- function(p, q) if (is.na(p) || p > 0L) p else q");
            run("twice <- function(p) p + p");
            run("writes <- function(p) { .Internal(assign(\"x\", 100L, parent(1L), FALSE)); p }");
            run("keep <- function(p) function() p");
            run("dots <- function(...) late(..2, ..1)");
            run("forward <- function(...) late(...)");
            run("around <- function(first, ...) lazy(..., q = first)");
            run("x <- 0L; y <- 0L");
            outcomes(&body, a, b)
        };
        for (call, outcome) in compiled.iter().enumerate() {
            assert_eq!(
                &direct,
                outcome,
                "call {}: `{body}` with a = {a}, b = {b}",
                call + 1
            );
        }
    });
}

/// A call of one of [`check_argument_reference_agreement`]'s callees.
fn reference_call(entropy: &mut impl Entropy, depth: usize) -> String {
    match entropy.below(4) {
        0 => format!(
            "late({}, {})",
            reference_argument(entropy, depth),
            reference_argument(entropy, depth)
        ),
        1 => format!(
            "lazy({}, {})",
            reference_argument(entropy, depth),
            reference_argument(entropy, depth)
        ),
        2 => format!("twice({})", reference_argument(entropy, depth)),
        _ => format!("writes({})", reference_argument(entropy, depth)),
    }
}

/// An argument: a variable, which a slot frame passes as a slot reference, code, which it
/// passes as a code reference, or a nested call.
fn reference_argument(entropy: &mut impl Entropy, depth: usize) -> String {
    match entropy.below(if depth == 0 { 3 } else { 4 }) {
        0 => "x".to_owned(),
        1 => "y".to_owned(),
        2 => format!("{} + 1L", ["x", "y"][entropy.below(2)]),
        _ => reference_call(entropy, depth - 1),
    }
}

/// Generates a program that reads and writes attributes, names and elements and combines values
/// with `c()`, and checks that the compiled closure, whose calls take the builtins' direct
/// entries, agrees with the AST evaluator, whose calls take the full builtins.
pub fn check_element_access_agreement(entropy: &mut impl Entropy) {
    let body = element_program(entropy);
    let a = ELEMENT_ARGUMENTS[entropy.below(ELEMENT_ARGUMENTS.len())];
    let b = ELEMENT_INDICES[entropy.below(ELEMENT_INDICES.len())];
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        let (direct, compiled) = unsafe { outcomes(&body, a, b) };
        for (call, outcome) in compiled.iter().enumerate() {
            assert_eq!(
                &direct,
                outcome,
                "call {}: `{body}` with a = {a}, b = {b}",
                call + 1
            );
        }
    });
}

/// A closure that writes elements of its argument answers on every call what the same statements
/// answer once at top level, and leaves the caller's value as it was. A second and a third call
/// run the closure's reused frame and its call sites' plans, and the argument's length sits at a
/// storage threshold (`storage_lengths`), where a value changes its representation.
pub fn check_replacement_agreement(entropy: &mut impl Entropy) {
    let lengths = storage_lengths();
    let length = lengths[entropy.below(lengths.len())];
    let kind = &REPLACEMENT_KINDS[entropy.below(REPLACEMENT_KINDS.len())];
    let columns = match length % 8 == 0 && length >= 16 && entropy.chance(1, 2) {
        true => Some(length / 8),
        false => None,
    };
    let vector = kind.subject.replace('N', &length.to_string());
    let subject = match columns {
        Some(columns) => format!("{{ m <- {vector}; attr(m, \"dim\") <- c(8L, {columns}L); m }}"),
        None => vector,
    };
    let body = replacement_program(entropy, length, kind, columns);
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            let case = format!("`{body}` with x = {subject}");
            assert_ne!(
                run(&format!("a0 <- {subject}")),
                "error",
                "the subject does not evaluate: {subject}"
            );
            let before = run("a0");
            let direct = run(&format!(
                "x <- a0\nlocal_value <- {{ {body} }}\nlocal_value"
            ));
            assert_eq!(
                before,
                run("a0"),
                "the direct run changed its source: {case}"
            );
            run(&format!("f <- function(x) {{ {body} }}"));
            for call in 1..=3 {
                assert_eq!(direct, run("f(a0)"), "call {call}: {case}");
                assert_eq!(
                    before,
                    run("a0"),
                    "call {call} changed its argument: {case}"
                );
            }
        }
    });
}

/// A guarded call to a base builtin answers what a fresh lookup finds while its name is bound,
/// rebound and unbound by every route a program has, and while its closure's environment is
/// detached from the base frames and attached again. Each case binds a fresh name in base to
/// `length`, so the name starts unbound everywhere else and the guard's cheap check (the name's
/// `BOUND_ELSEWHERE` bit, the enclosure's `DETACHED` bit and the base value) is live until the
/// first rebinding. Three closures call the name: one at top level, one nested in a function
/// frame, and one whose environment the case moves around; a fourth function, already compiled,
/// rebinds the name in its own frame after its nested closure ran, and a fifth binds the name for
/// the first time on a call that runs compiled, so the name sits in a slot of the live frame its
/// nested closure looks through. Every call runs compiled and must agree with the same call
/// evaluated directly in the closure's environment.
pub fn check_shadowing_agreement(entropy: &mut impl Entropy) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CASES: AtomicUsize = AtomicUsize::new(0);
    syntax::testing::enable_invariants();
    let name = format!("guarded_{}", CASES.fetch_add(1, Ordering::Relaxed));
    let values = ["class", "length", "function(x) \"closure\"", "17"];
    let targets = [
        "globalenv()",
        ".Internal(environment(shadow_g1))",
        "shadow_e",
    ];
    let arguments = ["1:3", "NULL", "list(1, 2)", "\"a\""];
    let setup = format!(
        "{{ .Internal(assign(\"{name}\", length, baseenv(), FALSE))
           shadow_g0 <- function(x) {name}(x)
           shadow_maker <- function() function(x) {name}(x)
           shadow_g1 <- shadow_maker()
           shadow_e <- .Internal(new.env(TRUE, globalenv(), 29L))
           shadow_g2 <- function(x) {name}(x)
           environment(shadow_g2) <- shadow_e
           shadow_rebinder <- function(v) {{ g <- function(x) {name}(x); g(1); {name} <- v; g }}
           shadow_late <- function(bind, v, a) {{
             if (bind) {name} <- v
             g <- function(x) {name}(x)
             compiled <- g(a)
             shadow_direct <<- .Internal(eval(quote({name}(a)), .Internal(environment(g)), NULL))
             compiled
           }}
           shadow_late(FALSE, NULL, 1)
           shadow_late(FALSE, NULL, 1)
           NULL }}"
    );
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            assert_ne!(run(&setup), "error", "the setup fails: {setup}");
            let mut log = vec![setup.clone()];
            for step in 0..16 {
                // Every closure runs compiled on the fast path before anything rebinds the name.
                let choice = if step < 3 { 0 } else { entropy.below(19) };
                let value = values[entropy.below(values.len())];
                let target = targets[entropy.below(targets.len())];
                let statement = match choice {
                    0..=4 => {
                        let closure = entropy.below(3);
                        let argument = arguments[entropy.below(arguments.len())];
                        let direct = run(&format!(
                            ".Internal(eval(quote({name}({argument})), \
                             .Internal(environment(shadow_g{closure})), NULL))"
                        ));
                        if step < 2 {
                            assert_ne!(direct, "error", "the unshadowed call fails: {name}");
                        }
                        for call in 0..3 {
                            let compiled = run(&format!("shadow_g{closure}({argument})"));
                            assert_eq!(
                                direct,
                                compiled,
                                "call {} of shadow_g{closure}({argument}) after:\n{}",
                                call + 1,
                                log.join("\n")
                            );
                        }
                        continue;
                    }
                    17 | 18 => {
                        let argument = arguments[entropy.below(arguments.len())];
                        let call = format!("shadow_late(TRUE, {value}, {argument})");
                        // A call that fails leaves the direct answer unset, which reads as an
                        // error too.
                        run("shadow_direct <- quote(error)");
                        let compiled = run(&call);
                        assert_eq!(
                            run("shadow_direct"),
                            compiled,
                            "{call} after:\n{}",
                            log.join("\n")
                        );
                        log.push(call);
                        continue;
                    }
                    5 => format!("{name} <- {value}"),
                    6 => format!("(function() {name} <<- {value})()"),
                    7 => format!(".Internal(assign(\"{name}\", {value}, {target}, FALSE))"),
                    8 => format!("shadow_t <- {target}; shadow_t${name} <- {value}"),
                    9 => format!("shadow_t <- {target}; shadow_t[[\"{name}\"]] <- {value}"),
                    10 => format!(
                        ".Internal(delayedAssign(\"{name}\", {value}, globalenv(), {target}))"
                    ),
                    11 => format!(
                        ".Internal(makeActiveBinding(quote({name}), function() {value}, {target}))"
                    ),
                    12 => format!(".Internal(list2env(list({name} = {value}), {target}))"),
                    13 => format!(".Internal(assign(\"{name}\", {value}, baseenv(), FALSE))"),
                    14 => format!(".Internal(remove(\"{name}\", {target}, FALSE))"),
                    15 => match entropy.below(5) {
                        // A binding made while its frame was detached, which marks nothing until
                        // the frame is attached; the closure's environment is that frame, or a
                        // child made while it was still detached.
                        3 | 4 => format!(
                            "shadow_d <- .Internal(new.env(TRUE, emptyenv(), 29L)); \
                             shadow_c <- .Internal(new.env(TRUE, shadow_d, 29L)); \
                             .Internal(assign(\"{name}\", {value}, shadow_d, FALSE)); \
                             .Internal(`parent.env<-`(shadow_d, globalenv())); \
                             environment(shadow_g2) <- {}",
                            if entropy.below(2) == 0 {
                                "shadow_d"
                            } else {
                                "shadow_c"
                            }
                        ),
                        // A detached environment, made detached or made and then reattached.
                        0 => "environment(shadow_g2) <- \
                              .Internal(new.env(TRUE, emptyenv(), 29L))"
                            .to_owned(),
                        1 => "shadow_d <- .Internal(new.env(TRUE, globalenv(), 29L)); \
                              .Internal(`parent.env<-`(shadow_d, emptyenv())); \
                              environment(shadow_g2) <- shadow_d"
                            .to_owned(),
                        _ => "environment(shadow_g2) <- shadow_e".to_owned(),
                    },
                    _ => format!("shadow_g1 <- shadow_rebinder({value})"),
                };
                run(&statement);
                log.push(statement);
            }
            run(&format!(
                "{{ .Internal(remove(c(\"{name}\", \"shadow_g0\", \"shadow_g1\", \"shadow_g2\", \
                 \"shadow_maker\", \"shadow_e\", \"shadow_rebinder\", \"shadow_late\", \
                 \"shadow_direct\"), globalenv(), FALSE)) }}"
            ));
        }
    });
}

/// A call of a generated closure answers the same, and leaves the same state, whether calls
/// bind arguments to their values where the callee's order of evaluation allows
/// ([`crate::effects::demoted`]) or bind every argument to a promise. The callee reads its
/// formals around `$`, `[` and `[[` on S3 objects whose methods assign what other arguments
/// read, a plain list holding such an object, an environment with an active binding, branches,
/// loops, warnings and assignments to formals; the caller passes variables, objects and code that
/// assigns, in half the programs under a calling handler that assigns what an argument reads.
/// Each program runs its caller through the AST evaluator first and tier 0 afterwards.
pub fn check_eager_binding_agreement(entropy: &mut impl Entropy) {
    const FORMALS: [&str; 3] = ["p", "q", "w"];
    const NUMBERS: [&str; 8] = [
        "a1",
        "a2",
        "a3",
        "g1",
        "3",
        "{ g1 <<- g1 + 7; g1 }",
        "{ cnt <<- cnt + 1; cnt }",
        "{ a3 <- a3 + 1; a3 }",
    ];
    // `nl` holds an object as an element, the one shape only element reads reach, so it comes twice.
    const OBJECTS: [&str; 5] = ["o", "pl", "e", "nl", "nl"];
    // Each formal is a number or an object for the whole program, so most reads succeed.
    let objects: [bool; 3] = std::array::from_fn(|_| entropy.chance(1, 3));
    fn read(entropy: &mut impl Entropy, objects: &[bool; 3], assigned: bool) -> String {
        let index = entropy.below(FORMALS.len());
        let formal = FORMALS[index];
        if !objects[index] || assigned {
            return match entropy.below(6) {
                0 => format!("length({formal})"),
                _ => formal.to_owned(),
            };
        }
        match entropy.below(7) {
            0 => format!("{formal}$f"),
            1 => format!("{formal}[[\"f\"]]"),
            2 => format!("{formal}[[1]]"),
            3 => format!("length({formal})"),
            4 => format!("length({formal}[[1]][[1]])"),
            5 => format!("{{ for (v in {formal}) s <- s + length(v); 0 }}"),
            _ => format!("{formal}$f + {formal}[[\"f\"]]"),
        }
    }
    fn statement(entropy: &mut impl Entropy, objects: &[bool; 3], depth: usize) -> String {
        if entropy.chance(1, 8) {
            return format!("s <- s + {WARNS}");
        }
        match entropy.below(if depth == 0 { 3 } else { 7 }) {
            0 | 1 => format!("s <- s + {}", read(entropy, objects, false)),
            2 => {
                let numbers: SmallVec<[&str; 3]> = (0..FORMALS.len())
                    .filter(|&index| !objects[index])
                    .map(|index| FORMALS[index])
                    .collect();
                match numbers.get(entropy.below(numbers.len().max(1))) {
                    Some(formal) => format!("{formal} <- {}", read(entropy, objects, true)),
                    None => format!("s <- s + {}", read(entropy, objects, false)),
                }
            }
            3 => format!(
                "if (s > {}) {{ {} }} else {{ {} }}",
                entropy.below(4),
                statement(entropy, objects, depth - 1),
                statement(entropy, objects, depth - 1)
            ),
            4 => format!(
                "for (k in 1:2) {{ {} }}",
                statement(entropy, objects, depth - 1)
            ),
            5 => format!(
                "if (s > 500) return(s); {}",
                statement(entropy, objects, depth - 1)
            ),
            _ => format!(
                "{}; {}",
                statement(entropy, objects, depth - 1),
                statement(entropy, objects, depth - 1)
            ),
        }
    }
    let statements: Vec<String> = (0..entropy.below(3) + 1)
        .map(|_| statement(entropy, &objects, 2))
        .collect();
    let defaulted = !objects[2] && entropy.chance(1, 2);
    let default = if defaulted {
        [" = 5", " = g1"][entropy.below(2)]
    } else {
        ""
    };
    let mut passed: Vec<&str> = objects
        .iter()
        .map(|&object| {
            if object {
                OBJECTS[entropy.below(OBJECTS.len())]
            } else {
                NUMBERS[entropy.below(NUMBERS.len())]
            }
        })
        .collect();
    if defaulted && entropy.chance(1, 2) {
        passed.pop();
    }
    let program = format!(
        "g1 <- 1; g2 <- 2; cnt <- 0
         touch <- function(value) {{
           frame <- .Internal(parent.frame(2L))
           for (name in c(\"a1\", \"a2\", \"a3\")) .Internal(assign(name, value, frame, FALSE))
         }}
         `$.spy` <- function(x, name) {{ g1 <<- g1 + 100; touch(-7); 1 }}
         `[[.spy` <- function(x, i) {{ g2 <<- g2 + 1000; touch(-9); 3 }}
         length.spy <- function(x) {{ g1 <<- -g1; touch(50); 4L }}
         o <- list(f = 1); class(o) <- \"spy\"
         pl <- list(f = 10)
         nl <- list(f = o)
         e <- .Internal(new.env(TRUE, globalenv(), 29L))
         .Internal(makeActiveBinding(quote(f), function() {{ cnt <<- cnt + 1; 0 }}, e))
         callee <- function(p, q, w{default}) {{ s <- 0; {}; s }}
         caller <- function(n) {{
           r <- 0
           for (i in 1:n) {{ g2 <<- g2 + i; a1 <- g1; a2 <- i; a3 <- cnt; r <- c(r, callee({})) }}
           r
         }}
         {}
         list(caller(1), caller(3), caller(6), caller(2), g1, g2, cnt)",
        statements.join("; "),
        passed.join(", "),
        heard(entropy, "g1 <<- g1 + 500")
    );
    let (eager, lazy) = eager_and_lazy(&program);
    assert_eq!(
        eager, lazy,
        "eager binding changes the answer of\n{program}"
    );
}

/// A generated callee answers the same, and leaves the same state, whether calls bind arguments
/// to their values where its order of evaluation allows or bind every argument to a promise.
/// Its body and defaults come from a grammar over what the order check follows (`list`, `rep`,
/// `c`, `[`, `[[`, `$`, `[[<-`, `for`, `if`, `repeat`, `while`, `break`, `next`, `switch`,
/// defaults that read other formals, an inner closure) applied to formals whose arguments are
/// numbers the caller reads from `a`, an S3 object whose `+`, `$` and `[[` methods assign `a`, an
/// environment whose active binding assigns it, or lists of those. A statement can signal a
/// warning, for which half the programs establish a calling handler that assigns `a`.
pub fn check_eager_binding_grammar(entropy: &mut impl Entropy) {
    const FORMALS: [&str; 3] = ["x", "y", "z"];
    // A focused callee dispatches on `x` first and passes `y` the caller's `a`, the order a wrong
    // eager binding shows in; the rest of the grammar would hit that order only rarely.
    let focused = entropy.chance(1, 2);
    let mut scope: Vec<(String, Shape)> = Vec::new();
    let mut formals = Vec::new();
    let mut arguments = Vec::new();
    for name in FORMALS {
        let defaulted = !scope.is_empty() && !(focused && name == "y") && entropy.chance(1, 2);
        let shape = if defaulted {
            let (default, shape) = grammar_value(entropy, &scope, 3);
            formals.push(format!("{name} = {default}"));
            shape
        } else {
            formals.push(name.to_owned());
            let leaf = match (focused, name) {
                (true, "x") => [Leaf::Object, Leaf::Object, Leaf::Environment][entropy.below(3)],
                (true, "y") => Leaf::Number,
                _ => {
                    [Leaf::Number, Leaf::Number, Leaf::Object, Leaf::Environment][entropy.below(4)]
                }
            };
            Shape {
                depth: u8::from(entropy.chance(1, 3)) * u8::from(!(focused && name == "y")),
                leaf,
            }
        };
        if !defaulted || entropy.chance(1, 2) {
            let leaf = match shape.leaf {
                Leaf::Number if focused && name == "y" => "a",
                Leaf::Number => ["a", "a", "a", "3", "{ cnt <<- cnt + 1; a }"][entropy.below(5)],
                Leaf::Object => "o",
                Leaf::Environment => "e",
            };
            let argument = match (shape.depth, shape.leaf) {
                (0, _) => leaf.to_owned(),
                (1, Leaf::Number) => "pn".to_owned(),
                (1, Leaf::Object) => "pl".to_owned(),
                (1, Leaf::Environment) => "pe".to_owned(),
                (depth, _) => format!(
                    "{}{leaf}{}",
                    "list(".repeat(depth.into()),
                    ")".repeat(depth.into())
                ),
            };
            arguments.push(format!("{name} = {argument}"));
        }
        scope.push((name.to_owned(), shape));
    }
    let mut locals = 0;
    let mut statements = Vec::new();
    if focused {
        let mut first = vec![scope[0].clone()];
        statements.push(grammar_statement(entropy, &mut first, 2, &mut locals));
        scope.extend(first.into_iter().skip(1));
    }
    for _ in 0..entropy.below(4) + usize::from(!focused) {
        statements.push(grammar_statement(entropy, &mut scope, 2, &mut locals));
    }
    // A formal left out of the result is read only where the body or a default reads it.
    let mut returned: Vec<&str> = FORMALS
        .into_iter()
        .filter(|name| (focused && *name == "y") || entropy.chance(2, 3))
        .collect();
    if entropy.chance(1, 2) {
        returned.reverse();
    }
    returned.insert(0, "s");
    let program = format!(
        "a <- 1; cnt <- 0
         `+.bump` <- function(e1, e2) {{ a <<- a + 100; cnt <<- cnt + 1; 1 }}
         `$.bump` <- function(x, name) {{ a <<- a + 200; cnt <<- cnt + 1; 1 }}
         `[[.bump` <- function(x, i) {{ a <<- a + 300; cnt <<- cnt + 1; 1 }}
         o <- list(f = 1); class(o) <- \"bump\"
         e <- .Internal(new.env(TRUE, globalenv(), 29L))
         .Internal(makeActiveBinding(quote(z), function() {{ a <<- a + 1000; cnt <<- cnt + 1; 1 }}, e))
         pl <- list(o); pe <- list(e); pn <- list(5)
         callee <- function({}) {{ s <- 0; {}; list({}) }}
         caller <- function(n) {{
           r <- list()
           for (i in 1:n) {{ a <<- i; r <- c(r, list(callee({}))) }}
           r
         }}
         {}
         list(caller(1), caller(3), caller(6), caller(2), a, cnt)",
        formals.join(", "),
        statements.join("; "),
        returned.join(", "),
        arguments.join(", "),
        heard(entropy, "a <<- a + 5000; cnt <<- cnt + 1")
    );
    let (eager, lazy) = eager_and_lazy(&program);
    assert_eq!(
        eager, lazy,
        "eager binding changes the answer of\n{program}"
    );
}

/// An expression whose operator signals a warning.
const WARNS: &str = "length(c(1, 2) + c(1, 2, 3))";

/// The part of base R that brings a builtin's warning to a calling handler, for programs that run
/// without base R.
pub const SIGNAL_WARNING: &str = "
    .Internal(assign(\".signalSimpleWarning\", function(msg, call) {
      w <- list(message = msg, call = call)
      class(w) <- c(\"simpleWarning\", \"warning\", \"condition\")
      .Internal(.signalCondition(w, msg, call))
    }, baseenv(), FALSE))";

/// A statement that makes `caller` run under a calling handler for warnings that runs `body`, or
/// nothing in half the programs.
fn heard(entropy: &mut impl Entropy, body: &str) -> String {
    if entropy.chance(1, 2) {
        return String::new();
    }
    format!(
        "{SIGNAL_WARNING}
         quiet <- caller
         caller <- function(n) {{
           here <- .Internal(environment(NULL))
           .Internal(.addCondHands(\"warning\", list(function(w) {{ {body} }}), here, here, TRUE))
           quiet(n)
         }}"
    )
}

/// What a value of [`check_eager_binding_grammar`] is: `depth` lists around a leaf.
#[derive(Clone, Copy)]
struct Shape {
    depth: u8,
    leaf: Leaf,
}

#[derive(Clone, Copy)]
enum Leaf {
    Number,
    Object,
    Environment,
}

/// A statement of [`check_eager_binding_grammar`]'s callee over the variables in `scope`, to
/// which an assignment at the top level (`depth` 2) adds a local.
fn grammar_statement(
    entropy: &mut impl Entropy,
    scope: &mut Vec<(String, Shape)>,
    depth: usize,
    locals: &mut usize,
) -> String {
    let top = depth == 2;
    if entropy.chance(1, 8) {
        return format!("s <- s + {WARNS}");
    }
    match entropy.below(if depth == 0 { 2 } else { 8 }) {
        0 | 1 => {
            let (value, shape) = grammar_value(entropy, scope, 3);
            match (shape.depth, shape.leaf) {
                (0, Leaf::Number) => format!("s <- s + {value}[[1]]"),
                _ => format!("s <- s + length({value})"),
            }
        }
        2 | 3 if top => {
            let (value, shape) = grammar_value(entropy, scope, 3);
            let local = format!("t{locals}");
            *locals += 1;
            let (text, shape) = if entropy.chance(1, 2) {
                (format!("{local} <- {value}"), shape)
            } else {
                let stored = Shape {
                    depth: shape.depth + 1,
                    ..shape
                };
                (
                    format!("{local} <- list(1); {local}[[1]] <- {value}"),
                    stored,
                )
            };
            scope.push((local, shape));
            text
        }
        // The local holds the value only where the loop exits: past a `break`, at its head after
        // a `next`, or after a `while` condition. `s` is never negative, so the jump is taken.
        7 if top => {
            let (value, shape) = grammar_value(entropy, scope, 3);
            let local = format!("t{locals}");
            let text = match entropy.below(4) {
                0 => format!(
                    "{local} <- 1; repeat {{ {local} <- {value}; if (s > -1) break; {local} <- 1; break }}"
                ),
                1 => format!(
                    "for (k{locals} in 1:2) {{ {local} <- {value}; if (s > -1) next; {local} <- 1 }}"
                ),
                2 => format!(
                    "w{locals} <- 0; while ({{ {local} <- {value}; w{locals} < 1 }}) {{ w{locals} <- w{locals} + 1; {local} <- 1 }}"
                ),
                _ => format!(
                    "repeat {{ {local} <- {value}; switch(if (s > -1) \"one\" else \"two\", one = break, two = NULL); {local} <- 1; break }}"
                ),
            };
            *locals += 1;
            scope.push((local, shape));
            text
        }
        4 => {
            let (value, shape) = grammar_value(entropy, scope, 2);
            let element = match (shape.depth, shape.leaf) {
                (0, Leaf::Environment) => return format!("s <- s + length({value})"),
                (0, _) => Shape {
                    depth: 0,
                    leaf: Leaf::Number,
                },
                (depth, leaf) => Shape {
                    depth: depth - 1,
                    leaf,
                },
            };
            // The body reads the element first, the one read its order of evaluation hinges on.
            let body = match entropy.chance(1, 2) {
                true => {
                    grammar_statement(entropy, &mut vec![("el".to_owned(), element)], 0, locals)
                }
                false => {
                    let mut inner = scope.clone();
                    inner.push(("el".to_owned(), element));
                    grammar_statement(entropy, &mut inner, depth - 1, locals)
                }
            };
            format!("for (el in {value}) {{ {body} }}")
        }
        _ => format!(
            "if (s > {}) {{ {} }} else {{ {} }}",
            entropy.below(3),
            grammar_statement(entropy, &mut scope.clone(), depth - 1, locals),
            grammar_statement(entropy, &mut scope.clone(), depth - 1, locals)
        ),
    }
}

/// A value of [`check_eager_binding_grammar`]'s callee: a variable from `scope` under up to
/// `steps` builtins, and the shape of the result.
fn grammar_value(
    entropy: &mut impl Entropy,
    scope: &[(String, Shape)],
    steps: usize,
) -> (String, Shape) {
    let (mut text, mut shape) = scope[entropy.below(scope.len())].clone();
    for _ in 0..entropy.below(steps + 1) {
        // An inner closure makes the callee lazy for every argument, so it stays rare.
        let choice = if entropy.chance(1, 30) {
            7
        } else {
            entropy.below(7)
        };
        let number = Shape {
            depth: 0,
            leaf: Leaf::Number,
        };
        (text, shape) = match (shape.depth, shape.leaf, choice) {
            (_, _, 0) => (
                format!("list({text})"),
                Shape {
                    depth: shape.depth + 1,
                    ..shape
                },
            ),
            (_, _, 7) => (format!("(function(v) v)({text})"), shape),
            (1.., _, 1..=3) => (
                format!("{text}[[1]]"),
                Shape {
                    depth: shape.depth - 1,
                    ..shape
                },
            ),
            (1.., _, _) => (
                [
                    format!("rep({text}, 2)"),
                    format!("c({text}, {text})"),
                    format!("{text}[1]"),
                ][entropy.below(3)]
                .clone(),
                shape,
            ),
            (0, Leaf::Number, _) => (
                [
                    format!("({text} + 1)"),
                    format!("rep({text}, 2)[[2]]"),
                    format!("c({text}, 1)[1]"),
                    format!("{text}[[1]]"),
                ][entropy.below(4)]
                .clone(),
                number,
            ),
            (0, Leaf::Object, _) => (
                [
                    format!("{text}$f"),
                    format!("{text}[[\"f\"]]"),
                    format!("({text} + 1)"),
                ][entropy.below(3)]
                .clone(),
                number,
            ),
            (0, Leaf::Environment, _) => (
                [format!("{text}$z"), format!("{text}[[\"z\"]]")][entropy.below(2)].clone(),
                number,
            ),
        };
    }
    (text, shape)
}

/// `program` answers `expected`, GNU R's answer, both when calls bind arguments to their values
/// where the callee's order of evaluation allows and when they bind every argument to a promise.
pub fn check_eager_binding_program(program: &str, expected: &str) {
    let (eager, lazy) = eager_and_lazy(program);
    assert_eq!(lazy, expected, "promises answer wrongly for\n{program}");
    assert_eq!(
        eager, expected,
        "eager binding changes the answer of\n{program}"
    );
}

/// A recursive function that passes on expressions of its own formals answers the same, and
/// leaves the same count of effects, whether a read at the end of a chain of argument
/// references settles the whole chain on its callers' slots or forces each reference by running
/// its code (`bytecode::set_chain_settling`). The expressions mix integers, doubles, `NA`, an
/// overflow, a list element, a classed operand whose `+` method counts, and a block with an
/// effect, and the body reads a formal before its recursive call, after it, or never.
pub fn check_reference_chains(entropy: &mut impl Entropy) {
    const LEAVES: [&str; 10] = [
        "x",
        "y",
        "x",
        "y",
        "1L",
        "2.5",
        "NA_integer_",
        "l$f",
        "m",
        "{ cnt <<- cnt + 1L; 3L }",
    ];
    const OPERATORS: [&str; 5] = ["+", "-", "*", "%%", "/"];
    const STARTS: [&str; 6] = ["1L", "2.5", "NA", "l$f", "m", "{ cnt <<- cnt + 1L; 4L }"];
    fn expression(entropy: &mut impl Entropy, depth: usize) -> String {
        if depth == 0 || entropy.chance(1, 3) {
            return LEAVES[entropy.below(LEAVES.len())].to_owned();
        }
        format!(
            "{} {} {}",
            expression(entropy, depth - 1),
            OPERATORS[entropy.below(OPERATORS.len())],
            expression(entropy, depth - 1)
        )
    }
    fn argument(entropy: &mut impl Entropy) -> String {
        let value = expression(entropy, 2);
        if entropy.chance(1, 6) {
            format!("({value}) == {}", LEAVES[entropy.below(LEAVES.len())])
        } else {
            value
        }
    }
    let before = ["0", "x", "y"][entropy.below(3)];
    let leaf = expression(entropy, 2);
    let (first, second) = (argument(entropy), argument(entropy));
    let after = ["r", "r + x", "r + y", "s + r"][entropy.below(4)];
    let calls: Vec<String> = (0..4)
        .map(|_| {
            format!(
                "f({}L, {}, {})",
                entropy.below(12) + 1,
                STARTS[entropy.below(STARTS.len())],
                STARTS[entropy.below(STARTS.len())]
            )
        })
        .collect();
    let program = format!(
        "cnt <- 0L
         l <- list(f = 6L)
         m <- 1; class(m) <- \"bump\"
         `+.bump` <- function(e1, e2) {{ cnt <<- cnt + 10L; 1 }}
         f <- function(n, x, y) {{
           s <- {before}
           if (n == 0L) return(s + {leaf})
           r <- f(n - 1L, {first}, {second})
           {after}
         }}
         list({}, cnt)",
        calls.join(", ")
    );
    let (settled, forced) = with_and_without(&program, crate::bytecode::set_chain_settling);
    assert_eq!(
        settled, forced,
        "settling a chain of references changes the answer of\n{program}"
    );
}

/// `program`'s answers with eager binding and with every argument a promise, with the order
/// check's shortcut cross-checked against its fixpoint.
fn eager_and_lazy(program: &str) -> (String, String) {
    with_and_without(program, crate::effects::set_summaries)
}

/// `program`'s answers under invariants with a shortcut on and with it turned off by `switch`.
fn with_and_without(program: &str, switch: fn(bool)) -> (String, String) {
    syntax::testing::enable_invariants();
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            let on = run(program);
            switch(false);
            let off = run(program);
            switch(true);
            (on, off)
        }
    })
}

/// S3 dispatch finds the method a full walk of the scope finds while the method names are bound,
/// rebound and unbound by every route a program has: in the global frame, a function frame, an
/// argument, a child environment, a methods table attached to base or detached from it, base
/// itself, a delayed or active binding, a frame bound while detached and attached later, and a
/// slot of a compiled function's live frame that no earlier call bound.
/// Each case uses a fresh generic, so every name starts bound nowhere and its lookups take the
/// path that reads only the base binding until something binds it. With invariants on, that
/// path checks each answer against the full walk, so a disagreement fails the case; the log of
/// statements is part of the failure.
pub fn check_s3_lookup_agreement(entropy: &mut impl Entropy) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CASES: AtomicUsize = AtomicUsize::new(0);
    syntax::testing::enable_invariants();
    let generic = format!("lkgen{}", CASES.fetch_add(1, Ordering::Relaxed));
    let classes = ["lka", "lkb"];
    let values = [
        "function(x, ...) \"one\"",
        "function(x, ...) c(\"two\", NextMethod())",
        "function(x, ...) .Generic",
        "17",
    ];
    let targets = [
        "globalenv()",
        "lk_e",
        "lk_table",
        "baseenv()",
        ".Internal(environment(lk_caller))",
    ];
    let setup = format!(
        "{{ {generic} <- function(x, ...) UseMethod(\"{generic}\")
           {generic}.default <- function(x, ...) \"default\"
           lk_obj <- 1
           class(lk_obj) <- c(\"lka\", \"lkb\")
           lk_table <- .Internal(new.env(TRUE, baseenv(), 29L))
           .__S3MethodsTable__. <- lk_table
           lk_e <- .Internal(new.env(TRUE, globalenv(), 29L))
           lk_caller <- function() {generic}(lk_obj)
           lk_nested <- function() {{ inner <- function() {generic}(lk_obj); inner() }}
           lk_binder <- function(v) {{ {generic}.lka <- v; {generic}(lk_obj) }}
           lk_argument <- function({generic}.lkb) {generic}(lk_obj)
           lk_late <- function(bind, v) {{ if (bind) {generic}.lka <- v; {generic}(lk_obj) }}
           lk_late(FALSE, NULL)
           lk_late(FALSE, NULL)
           NULL }}"
    );
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            assert_ne!(run(&setup), "error", "the setup fails: {setup}");
            let mut log = vec![setup.clone()];
            for _ in 0..24 {
                let name = format!("{generic}.{}", classes[entropy.below(classes.len())]);
                let value = values[entropy.below(values.len())];
                let target = targets[entropy.below(targets.len())];
                let statement = match entropy.below(18) {
                    16 | 17 => format!("lk_late(TRUE, {value})"),
                    0 => format!("{generic}(lk_obj)"),
                    1 => "lk_caller()".to_owned(),
                    2 => "lk_nested()".to_owned(),
                    3 => format!(".Internal(eval(quote({generic}(lk_obj)), lk_e, NULL))"),
                    4 => format!("lk_binder({value})"),
                    5 => format!("lk_argument({value})"),
                    6 => format!("{name} <- {value}"),
                    7 => format!(".Internal(assign(\"{name}\", {value}, {target}, FALSE))"),
                    8 => format!(".Internal(remove(\"{name}\", {target}, FALSE))"),
                    9 => format!(
                        ".Internal(delayedAssign(\"{name}\", {value}, globalenv(), {target}))"
                    ),
                    10 => format!(
                        ".Internal(makeActiveBinding(quote({name}), function() {value}, {target}))"
                    ),
                    11 => format!(
                        "lk_d <- .Internal(new.env(TRUE, emptyenv(), 29L)); \
                         .Internal(assign(\"{name}\", {value}, lk_d, FALSE)); \
                         .Internal(`parent.env<-`(lk_d, globalenv())); \
                         environment(lk_caller) <- lk_d"
                    ),
                    12 => "lk_table <- .Internal(new.env(TRUE, emptyenv(), 29L)); \
                           .__S3MethodsTable__. <- lk_table"
                        .to_owned(),
                    13 => "lk_table <- .Internal(new.env(TRUE, baseenv(), 29L)); \
                           .__S3MethodsTable__. <- lk_table"
                        .to_owned(),
                    14 => "environment(lk_caller) <- lk_e".to_owned(),
                    _ => format!(
                        "length(lk_obj); length.{} <- function(x) 7L; length(lk_obj)",
                        classes[entropy.below(classes.len())]
                    ),
                };
                log.push(statement.clone());
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&statement)));
                if let Err(payload) = outcome {
                    let message = payload
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| {
                            payload
                                .downcast_ref::<&str>()
                                .map(|text| (*text).to_owned())
                        })
                        .unwrap_or_default();
                    panic!("{message}\nafter:\n{}", log.join("\n"));
                }
            }
            run(&format!(
                "{{ .Internal(remove(c(\"{generic}\", \"{generic}.default\", \"{generic}.lka\", \
                 \"{generic}.lkb\", \"lk_obj\", \"lk_table\", \".__S3MethodsTable__.\", \"lk_e\", \
                 \"lk_d\", \"lk_caller\", \"lk_nested\", \"lk_binder\", \"lk_argument\", \
                 \"lk_late\", \"length.lka\", \"length.lkb\"), globalenv(), FALSE)) }}"
            ));
            run(&format!(
                "{{ .Internal(remove(c(\"{generic}.lka\", \"{generic}.lkb\"), baseenv(), FALSE)) }}"
            ));
        }
    });
}

/// Calls closures whose formals change under one shared body, with invariants on, so every entry
/// record a call reads is checked against the formals it is keyed on
/// (`eval::kept_shape`). Each call is made directly, through `do.call`, through `lapply` and
/// through S3 dispatch, and all four must agree.
pub fn check_entry_record_agreement(entropy: &mut impl Entropy) {
    syntax::testing::enable_invariants();
    let shapes = [
        "function(a, b = 2) NULL",
        "function(a, b = a + 1) NULL",
        "function(a = 1, b, c = NULL) NULL",
        "function(b, a) NULL",
        "function(a, ...) NULL",
        "function(a, b = \"x\", c = b) NULL",
        "function(a) NULL",
        "function(a, b, c, d = 4L) NULL",
    ];
    let values = ["1", "2L", "\"p\"", "NULL", "er_obj"];
    let setup = "{ a <- \"ga\"; b <- \"gb\"
           er_f <- function(a, b) c(if (missing(a)) \"-\" else a, if (missing(b)) \"-\" else b)
           er_g <- er_f
           er_lapply <- function(X, FUN, ...) .Internal(lapply(X, FUN))
           er_gen <- function(x, ...) UseMethod(\"er_gen\")
           er_obj <- 1
           class(er_obj) <- \"er\"
           NULL }";
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            assert_ne!(run(setup), "error", "the setup fails: {setup}");
            let mut log = vec![setup.to_owned()];
            for _ in 0..24 {
                if entropy.below(3) == 0 {
                    let shape = shapes[entropy.below(shapes.len())];
                    let target = ["er_g", "er_f"][entropy.below(2)];
                    let statement = format!(
                        "{target} <- .Internal(as.function.default(c(.Internal(formals({shape})), \
                         list(.Internal(body(er_f)))), globalenv()))"
                    );
                    log.push(statement.clone());
                    assert_ne!(run(&statement), "error", "after:\n{}", log.join("\n"));
                    continue;
                }
                let count = entropy.below(4);
                let arguments: Vec<&str> = (0..count)
                    .map(|_| values[entropy.below(values.len())])
                    .collect();
                let all = arguments.join(", ");
                let direct = format!("er_g({all})");
                log.push(direct.clone());
                let expected = run(&direct);
                let mut paths = vec![format!(
                    ".Internal(do.call(er_g, list({all}), globalenv()))"
                )];
                if let Some((first, rest)) = arguments.split_first() {
                    let rest: String = rest.iter().map(|value| format!(", {value}")).collect();
                    paths.push(format!("er_lapply(list({first}), er_g{rest})[[1L]]"));
                    if *first == "er_obj" {
                        paths.push(format!("{{ er_gen.er <- er_g; er_gen({all}) }}"));
                    }
                }
                for path in paths {
                    let outcome = run(&path);
                    assert_eq!(
                        outcome,
                        expected,
                        "{path} disagrees with the direct call after:\n{}",
                        log.join("\n")
                    );
                }
            }
            run(
                "{ .Internal(remove(c(\"a\", \"b\", \"er_f\", \"er_g\", \"er_lapply\", \
                 \"er_gen\", \"er_gen.er\", \"er_obj\"), globalenv(), FALSE)) }",
            );
        }
    });
}

fn fused_expression(entropy: &mut impl Entropy, depth: usize) -> String {
    if depth == 0 || entropy.below(4) == 0 {
        let leaves = ["a", "b", "a", "b", "2", "1L", "0.5", "NA", "TRUE"];
        // Calls the pass cannot compute, which it evaluates ahead into registers: some with
        // side effects whose order against the variable reads shows in the value.
        let calls = [
            "rev(a)",
            "mean(b)",
            "{ k <<- k + 1L; k }",
            "{ assign(\"a\", rev(a)); 2 }",
            "`-`(b)",
        ];
        if entropy.below(5) == 0 {
            return calls[entropy.below(calls.len())].to_owned();
        }
        return leaves[entropy.below(leaves.len())].to_owned();
    }
    match entropy.below(8) {
        0 => format!("-({})", fused_expression(entropy, depth - 1)),
        1 => format!("!({})", fused_expression(entropy, depth - 1)),
        2 => {
            let functions = [
                "exp", "sqrt", "abs", "floor", "log10", "sin", "trunc", "sign",
            ];
            format!(
                "{}({})",
                functions[entropy.below(functions.len())],
                fused_expression(entropy, depth - 1)
            )
        }
        3 => format!(
            "({} {} {})",
            fused_expression(entropy, depth - 1),
            ["&", "|"][entropy.below(2)],
            fused_expression(entropy, depth - 1)
        ),
        _ => {
            let operators = ["+", "-", "*", "/", "^", "==", "<", ">=", "!="];
            format!(
                "({} {} {})",
                fused_expression(entropy, depth - 1),
                operators[entropy.below(operators.len())],
                fused_expression(entropy, depth - 1)
            )
        }
    }
}

unsafe fn outcomes(body: &str, a: &str, b: &str) -> (String, Vec<String>) {
    // The direct run assigns its locals globally, which the closure would then read, so
    // every run starts from the same globals.
    let reset = format!("a <- {a}\nb <- {b}\ns <- 7L\nk <- 0L\ni <- 0L");
    // A reset that errors part way would leave the previous case's globals behind.
    assert_ne!(
        run(&reset),
        "error",
        "the operands do not evaluate: {reset}"
    );
    let direct = run(&format!("local_value <- {{ {body} }}\nlocal_value"));
    run(&format!("f <- function(a, b) {{ {body} }}"));
    // Each observer asks more of its caller's environment: `named` only makes it, `read`
    // looks one variable up in it, which moves that variable out of its slot, and `listed`
    // reads its bindings as a whole, which moves them all.
    run("parent <- function(n) .Internal(parent.frame(n))");
    run("named <- function() parent(1L)");
    run("read <- function() .Internal(exists(\"b\", parent(1L), \"any\", FALSE))");
    run("listed <- function() .Internal(ls(parent(1L), TRUE, TRUE))");
    let mut compiled: Vec<String> = (0..3)
        .map(|_| {
            run(&reset);
            run(&format!("f({a}, {b})"))
        })
        .collect();
    for observer in ["named", "read", "listed"] {
        run(&format!(
            "before <- function(a, b) {{ {observer}(); {body} }}"
        ));
        run(&format!(
            "after <- function(a, b) {{ result <- {{ {body} }}; {observer}(); result }}"
        ));
        for function in ["before", "after"] {
            for _ in 0..2 {
                run(&reset);
                compiled.push(run(&format!("{function}({a}, {b})")));
            }
        }
    }
    (direct, compiled)
}

/// `Sys.getenv`, `Sys.setenv` and `Sys.unsetenv` agree with the C library, compared by their
/// deparsed results because the bare interpreter has no `identical()`: after a random
/// sequence of changes made from R and from Rust, every name reads back what `getenv()` returns,
/// a set reports which names `setenv()` accepts, and an unset reports `TRUE` for every name. The
/// names overlap as prefixes of one another, repeat within a call, are empty, hold `=` or are not
/// ASCII, and a value may itself look like the rest of an entry (`A` set to `B=x` is what a lookup
/// of `A=B` finds).
pub fn check_environment_agreement(entropy: &mut impl Entropy) {
    const NAMES: &[&str] = &[
        "RY_FUZZ_ENV",
        "RY_FUZZ_ENV_A",
        "RY_FUZZ_ENVA",
        "RY_FUZZ_EN",
        "RY_FUZZ_ENV=B",
        "",
        "RY_FUZZ_\u{e9}",
        "NA",
    ];
    const VALUES: &[&str] = &["a", "", "B=x", "\u{e9}t\u{e9}", "NA", "x y", "=", "long"];
    fn text(entropy: &mut impl Entropy, table: &[&str]) -> String {
        match table[entropy.below(table.len())] {
            "long" => "v".repeat(300),
            other => other.to_owned(),
        }
    }
    fn quoted(text: &str) -> String {
        let mut out = String::from("\"");
        for character in text.chars() {
            match character {
                '"' | '\\' => {
                    out.push('\\');
                    out.push(character);
                }
                ' '..='~' => out.push(character),
                _ => out.push_str(&format!("\\u{{{:x}}}", u32::from(character))),
            }
        }
        out.push('"');
        out
    }
    fn vector(items: &[String]) -> String {
        let items: Vec<String> = items.iter().map(|item| quoted(item)).collect();
        format!("c({})", items.join(", "))
    }
    fn valid(name: &str) -> bool {
        !name.is_empty() && !name.contains('=')
    }
    with_interpreter(|| {
        for name in NAMES.iter().filter(|name| valid(name)) {
            // SAFETY: the interpreter lock is held, and nothing else in the process changes these
            // variables.
            unsafe { std::env::remove_var(name) };
        }
        for step in 0..12 {
            let count = 1 + entropy.below(3);
            let names: Vec<String> = (0..count).map(|_| text(entropy, NAMES)).collect();
            match entropy.below(4) {
                0 => {
                    for name in names.iter().filter(|name| valid(name)) {
                        let value = text(entropy, VALUES);
                        // SAFETY: as above.
                        unsafe { std::env::set_var(name, value) };
                    }
                }
                1 => {
                    let new_values: Vec<String> =
                        (0..count).map(|_| text(entropy, VALUES)).collect();
                    let accepted: Vec<&str> = names
                        .iter()
                        .map(|name| if valid(name) { "TRUE" } else { "FALSE" })
                        .collect();
                    let call = format!(
                        ".Internal(Sys.setenv({}, {}))",
                        vector(&names),
                        vector(&new_values)
                    );
                    let expected = format!("c({})", accepted.join(", "));
                    // SAFETY: the interpreter is installed.
                    let (actual, expected) = unsafe { (run(&call), run(&expected)) };
                    assert_eq!(actual, expected, "step {step}: {call}");
                    // The last of a repeated name wins, as consecutive `setenv()` calls leave it.
                    for (name, value) in names.iter().zip(&new_values).rev() {
                        if valid(name) {
                            assert_eq!(
                                std::env::var(name).ok().as_deref(),
                                Some(value.as_str()),
                                "step {step}: {call} left {name}"
                            );
                            break;
                        }
                    }
                }
                2 => {
                    let call = format!(".Internal(Sys.unsetenv({}))", vector(&names));
                    let expected = format!("c({})", vec!["TRUE"; count].join(", "));
                    // SAFETY: the interpreter is installed.
                    let (actual, expected) = unsafe { (run(&call), run(&expected)) };
                    assert_eq!(actual, expected, "step {step}: {call}");
                    for name in names.iter().filter(|name| valid(name)) {
                        assert!(
                            std::env::var_os(name).is_none(),
                            "step {step}: {call} kept {name}"
                        );
                    }
                }
                _ => {}
            }
            let probe: Vec<String> = (0..1 + entropy.below(4))
                .map(|_| text(entropy, NAMES))
                .collect();
            let expected: Vec<String> = probe
                .iter()
                .map(|name| {
                    let found = (!name.is_empty()).then(|| std::env::var_os(name)).flatten();
                    found.map_or_else(
                        || "<unset>".to_owned(),
                        |value| value.to_string_lossy().into_owned(),
                    )
                })
                .collect();
            let call = format!(".Internal(Sys.getenv({}, \"<unset>\"))", vector(&probe));
            // SAFETY: the interpreter is installed.
            let (actual, expected) = unsafe { (run(&call), run(&vector(&expected))) };
            assert_ne!(actual, "error", "step {step}: {call}");
            assert_eq!(actual, expected, "step {step}: {call}");
        }
        for name in NAMES.iter().filter(|name| valid(name)) {
            // SAFETY: as above.
            unsafe { std::env::remove_var(name) };
        }
    });
}

/// Bodies that put into a code object what the arithmetic generator does not: strings, nested
/// functions, named arguments and calls the compiler leaves to the evaluator.
const IMAGE_BODIES: &[&str] = &[
    "g <- function(x, y = 2L) x * y + a; g(b) + g(a, y = 3L)",
    "v <- c(first = a, second = b); if (length(v) > 1L) v[[\"second\"]] else \"none\"",
    "h <- function(n) { total <- 0; for (i in seq_len(n)) total <- total + i; total }; h(3L) + a",
    "s <- list(x = a, y = \"text\", z = NULL); is.null(s$z) && !is.null(s$x)",
    "k <- 0L; repeat { k <- k + 1L; if (k >= 3L) break }; k * b",
    // Calling `g` compiles its argument `one()` into promise code, which has no statement record
    // and no argument after the call, so the call site's three constants end that code's table.
    "one <- function() a; g <- function(x) x; g(one())",
    // A compiled `switch` tests the arm it chose by identity against the arm's own constant, so
    // the decoded code must give back the scalar its arm test compares with. Each name below
    // runs a different arm, and the empty alternatives fall through to the next one.
    "pick <- \"integer\"; x <- switch(pick, integer = , double = 1L, logical = 2L, 3L); pick <- \"logical\"; y <- switch(pick, integer = , double = 1L, logical = 2L, 3L); pick <- \"none\"; z <- switch(pick, integer = , double = 1L, logical = 2L, 3L); x * 100L + y * 10L + z",
];

/// A compiled closure survives the code image's encoding: decoding its code against the same
/// body gives an object that encodes to the same bytes and computes what the AST evaluator
/// computes, trained or not, and every mutation of the encoding decodes or fails with an R error.
pub fn check_code_image_round_trip(entropy: &mut impl Entropy) {
    let body = if entropy.below(3) == 0 {
        IMAGE_BODIES[entropy.below(IMAGE_BODIES.len())].to_owned()
    } else {
        program(entropy)
    };
    let arguments = ["3L", "-2.5", "NA", "TRUE", "0", "[3L]"];
    let a = arguments[entropy.below(arguments.len())];
    let b = arguments[entropy.below(arguments.len())];
    let mutations: Vec<(usize, u8)> = (0..8)
        .map(|_| (entropy.below(1 << 16), entropy.below(256) as u8))
        .collect();
    code_image_round_trip(&body, a, b, &mutations);
}

/// Every body of the image battery survives the round trip of
/// [`check_code_image_round_trip`], so a shape the battery pins is checked on every run rather
/// than only on the seeds that draw it.
pub fn check_image_bodies_round_trip() {
    for body in IMAGE_BODIES {
        code_image_round_trip(body, "3L", "-2.5", &[]);
    }
}

fn code_image_round_trip(body: &str, a: &str, b: &str, mutations: &[(usize, u8)]) {
    with_interpreter(|| {
        // SAFETY: the interpreter is installed, and every object it reads is rooted by the
        // global environment or the handle scope.
        unsafe {
            let (direct, _) = outcomes(body, a, b);
            let mark = crate::heap().handle_mark();
            let reset = format!("a <- {a}\nb <- {b}\ns <- 7L\nk <- 0L\ni <- 0L");
            let global = values::global_env();
            let compiled = (|| -> Result<Option<(Sexp, Sexp, Sexp)>, Unwind> {
                let function = eval::find_var(values::install("f")?, global)?;
                let Ok(code) = bytecode::compiled_body(function)? else {
                    return Ok(None);
                };
                Ok(Some((function, code, bytecode::closure_body(function))))
            })();
            let Ok(Some((function, code, source))) = compiled else {
                crate::heap().release_handles(mark);
                return;
            };
            for trained in [false, true] {
                let Some(bytes) = code_image::encode(code, source, trained) else {
                    continue;
                };
                let decoded =
                    code_image::decode_untrusted(&bytes, source).unwrap_or_else(|failure| {
                        panic!("`{body}`: an encoded code object must decode: {failure:?}")
                    });
                crate::heap().root(decoded);
                assert_eq!(
                    code_image::encode(decoded, source, trained).as_deref(),
                    Some(&bytes[..]),
                    "`{body}`: decoding then encoding must give the same bytes (trained: {trained})"
                );
                let copy = eval::make_closure(function.car(), source, values::nil(), global)
                    .unwrap_or_else(|_| panic!("cannot make a closure"));
                crate::heap().set_cdr(copy, decoded);
                eval::define(
                    values::install("g_image").unwrap_or_else(|_| panic!("cannot install")),
                    copy,
                    global,
                )
                .unwrap_or_else(|_| panic!("cannot define the decoded closure"));
                run(&reset);
                let outcome = run(&format!("g_image({a}, {b})"));
                assert_eq!(
                    direct, outcome,
                    "`{body}` with a = {a}, b = {b}: the decoded code must compute what the \
                     evaluator does (trained: {trained})"
                );
                for &(position, value) in mutations {
                    let mut mutated = bytes.clone();
                    let at = position % mutated.len().max(1);
                    match mutated.get_mut(at) {
                        Some(byte) if value % 4 != 0 => *byte ^= value,
                        _ => mutated.truncate(at),
                    }
                    // A mutation may decode to some other valid object; it must only never panic.
                    if let Ok(object) = code_image::decode_untrusted(&mutated, source) {
                        crate::heap().root(object);
                    }
                }
            }
            crate::heap().release_handles(mark);
        }
    });
}

/// An image file's record table and streams read back as they were written, an image of another
/// build or another version of its database reads as absent, and a corrupted file reads as absent
/// or fails with a message, never panics or names a payload or stream outside the file.
pub fn check_code_image_file(entropy: &mut impl Entropy) {
    let count = entropy.below(6);
    let mut offset = 0u64;
    let mut records = Vec::new();
    let mut streams = Vec::new();
    let mut payloads = Vec::new();
    for _ in 0..count {
        offset += 1 + entropy.below(1000) as u64;
        records.push((offset, entropy.below(5000) as u32));
        streams.push(
            (0..entropy.below(60))
                .map(|_| entropy.below(256) as u8)
                .collect::<Vec<u8>>(),
        );
        payloads.push(
            (0..entropy.below(40))
                .map(|_| entropy.below(256) as u8)
                .collect::<Vec<u8>>(),
        );
    }
    let stamp = code_image::DatabaseStamp {
        length: offset + entropy.below(100) as u64,
        modified: entropy.next_u64(),
    };
    let table: Vec<(u64, u32, &[u8])> = records
        .iter()
        .zip(&streams)
        .map(|(&(offset, length), stream)| (offset, length, &stream[..]))
        .collect();
    let build = "fuzz-build";
    let trained = entropy.below(2) == 0;
    let mutations: Vec<(usize, u8)> = (0..1 + entropy.below(4))
        .map(|_| (entropy.below(1 << 16), entropy.below(256) as u8))
        .collect();
    with_interpreter(|| {
        let bytes = code_image::image_bytes(build, trained, stamp, &table, &payloads)
            .unwrap_or_else(|_| panic!("a small image must write"));
        let entries = code_image::parse(&bytes, build, stamp)
            .unwrap_or_else(|message| panic!("a written image must parse: {message}"))
            .unwrap_or_else(|unused| panic!("a written image must apply to its build: {unused:?}"));
        assert_eq!(entries.len(), records.len());
        let at = |offset: u64, length: u32| {
            let start = offset as usize;
            bytes.get(start..start + length as usize)
        };
        for (entry, (record, (stream, payload))) in entries
            .iter()
            .zip(records.iter().zip(streams.iter().zip(&payloads)))
        {
            assert_eq!((entry.offset, entry.length), *record);
            assert_eq!(
                at(entry.payload_offset, entry.payload_length),
                Some(&payload[..])
            );
            assert_eq!(
                at(entry.stream_offset, entry.stream_length),
                Some(&stream[..])
            );
        }
        assert_eq!(
            code_image::parse(&bytes, "another-build", stamp).map(|parsed| parsed.err()),
            Ok(Some(code_image::Unused::Build))
        );
        for other in [
            code_image::DatabaseStamp {
                length: stamp.length + 1,
                ..stamp
            },
            code_image::DatabaseStamp {
                modified: stamp.modified ^ 1,
                ..stamp
            },
        ] {
            assert_eq!(
                code_image::parse(&bytes, build, other).map(|parsed| parsed.err()),
                Ok(Some(code_image::Unused::Database))
            );
        }
        let mut mutated = bytes.clone();
        for &(position, value) in &mutations {
            let at = position % mutated.len().max(1);
            match mutated.get_mut(at) {
                Some(byte) if value % 4 != 0 => *byte ^= value,
                _ => mutated.truncate(at),
            }
        }
        if let Ok(Ok(entries)) = code_image::parse(&mutated, build, stamp) {
            for entry in entries {
                assert!(
                    entry.payload_offset + u64::from(entry.payload_length) <= mutated.len() as u64,
                    "a parsed image must not name a payload outside the file"
                );
                assert!(
                    entry.stream_offset + u64::from(entry.stream_length) <= mutated.len() as u64,
                    "a parsed image must not name a stream outside the file"
                );
            }
        }
    });
}

/// How [`check_code_image_load`] damages the image it loads from.
const LOAD_MODES: usize = 6;

/// A closure fetched from a lazy-load database through its image computes what the evaluator
/// computes, whatever the image holds: a damaged file, a record whose closure count or entry does
/// not match, or a closure that shares the fetched body under other formals all fall back to
/// compiling, and code the decoder accepts from a mutated but rehashed payload runs without
/// crashing.
pub fn check_code_image_load(entropy: &mut impl Entropy) {
    syntax::testing::enable_invariants();
    let body = if entropy.below(3) == 0 {
        IMAGE_BODIES[entropy.below(IMAGE_BODIES.len())].to_owned()
    } else {
        program(entropy)
    };
    let arguments = ["3L", "-2.5", "NA", "TRUE", "0", "[3L]"];
    let a = arguments[entropy.below(arguments.len())];
    let b = arguments[entropy.below(arguments.len())];
    let mode = entropy.below(LOAD_MODES);
    let trained = entropy.below(2) == 0;
    let mutations: Vec<(usize, u8)> = (0..1 + entropy.below(4))
        .map(|_| (entropy.below(1 << 16), entropy.below(256) as u8))
        .collect();
    let directory = std::env::temp_dir().join(format!(
        "ry-code-image-load-{}-{}",
        std::process::id(),
        entropy.next_u64()
    ));
    with_interpreter(|| {
        // SAFETY: the interpreter is installed, and every object it reads is rooted by the
        // global environment or the handle scope.
        unsafe {
            let (direct, _) = outcomes(&body, a, b);
            let mark = crate::heap().handle_mark();
            let global = values::global_env();
            let reset = format!("a <- {a}\nb <- {b}\ns <- 7L\nk <- 0L\ni <- 0L");
            let function = eval::find_var(
                values::install("f").unwrap_or_else(|_| panic!("cannot install")),
                global,
            )
            .unwrap_or_else(|_| panic!("`f` must be defined"));
            let mut stream = b"X\n".to_vec();
            for word in [2, 0x0004_0300, 0x0002_0300] {
                stream.extend_from_slice(&i32::to_be_bytes(word));
            }
            // A closure is its flags, its environment, its formals and its body.
            for word in [3 | 1 << 10, 253] {
                stream.extend_from_slice(&i32::to_be_bytes(word));
            }
            let source = bytecode::closure_body(function);
            if !(xdr_item(&mut stream, function.car()) && xdr_item(&mut stream, source)) {
                crate::heap().release_handles(mark);
                return;
            }
            // The training run of an install: the record's closure runs before its code is
            // encoded, so a trained image carries the run's feedback.
            let (fetched, closures) = serialize::unserialize_with_closures(&stream, values::nil())
                .unwrap_or_else(|_| panic!("`{body}`: a written closure must read back"));
            crate::heap().root(fetched);
            let define = |name: &str, value: Sexp| {
                eval::define(
                    values::install(name).unwrap_or_else(|_| panic!("cannot install")),
                    value,
                    global,
                )
                .unwrap_or_else(|_| panic!("cannot define `{name}`"));
            };
            define("g_train", fetched);
            if trained {
                for _ in 0..3 {
                    run(&reset);
                    run(&format!("g_train({a}, {b})"));
                }
            }
            let pairs: Vec<(Sexp, Sexp)> = closures
                .iter()
                .map(|&closure| (closure, bytecode::closure_body(closure)))
                .collect();
            let mut summary = code_image::Summary::default();
            let mut payload = code_image::record_payload(&pairs, trained, &mut summary);
            let mut offset = 0u64;
            match mode {
                // The record names more closures than the stream makes.
                1 => {
                    payload[0] = payload[0].wrapping_add(1);
                }
                // The record's one closure has no code in the image.
                2 => payload = vec![1, 0],
                // No entry for the record that is fetched.
                3 => offset = 7,
                // The payload is mutated and then rehashed, so only the decoder and the
                // verifier stand between it and the interpreter.
                4 => {
                    for &(position, value) in &mutations {
                        let at = 1 + position % payload.len().max(1);
                        if let Some(byte) = payload.get_mut(at) {
                            *byte ^= value | 1;
                        }
                    }
                }
                _ => {}
            }
            std::fs::create_dir_all(&directory).unwrap_or_else(|failure| {
                panic!("cannot create {}: {failure}", directory.display())
            });
            let database = directory.join("fuzz.rdb");
            let database = database
                .to_str()
                .unwrap_or_else(|| panic!("a temporary path is text"));
            std::fs::write(database, vec![0u8; stream.len()])
                .unwrap_or_else(|failure| panic!("cannot write {database}: {failure}"));
            let stamp = code_image::DatabaseStamp::of(database)
                .unwrap_or_else(|failure| panic!("{failure}"))
                .unwrap_or_else(|| panic!("a temporary file has a modification time"));
            let build = "fuzz-build";
            let mut image = code_image::image_bytes(
                build,
                trained,
                stamp,
                &[(offset, stream.len() as u32, &stream[..])],
                &[payload],
            )
            .unwrap_or_else(|_| panic!("a small image must write"));
            // Raw damage: the file no longer matches its own hashes or framing.
            if mode == 0 {
                for &(position, value) in &mutations {
                    let at = position % image.len().max(1);
                    match image.get_mut(at) {
                        Some(byte) if value % 4 != 0 => *byte ^= value,
                        _ => image.truncate(at),
                    }
                }
            }
            std::fs::write(code_image::path(database, build), &image)
                .unwrap_or_else(|failure| panic!("cannot write the image: {failure}"));
            let previous = std::mem::replace(&mut crate::interp().code_image.build, build);
            let show = std::mem::replace(&mut crate::interp().show_error_messages, false);
            let loaded = (|| -> Result<Option<Sexp>, Unwind> {
                // The database holds zeros, so a record the image does not hold is read from the
                // stream directly, as decompressing it from the database would give it.
                let number = code_image::database(values::mkchar(database)?);
                let value = match code_image::source(number, 0, stream.len())? {
                    code_image::Source::Image(record) => {
                        code_image::read_image_record(number, &record, values::nil())?
                    }
                    _ => serialize::unserialize(&stream, values::nil())?,
                };
                Ok(Some(value))
            })();
            if let Ok(Some(value)) = loaded {
                crate::heap().root(value);
                assert_eq!(
                    value.kind(),
                    SexpType::Closure,
                    "`{body}`: a record reads back"
                );
                define("g_image", value);
                // Another closure over the fetched body must not take the code compiled for the
                // fetched closure's formals.
                let template = lower::parse_text("function(a, b, extra) NULL", "<fuzz>")
                    .and_then(|expressions| {
                        crate::heap().root(expressions);
                        eval::eval(expressions.element(0), global)
                    })
                    .unwrap_or_else(|_| panic!("cannot make a function"));
                crate::heap().root(template);
                let formals = template.car();
                let other = eval::make_closure(formals, value.cdr(), values::nil(), global)
                    .unwrap_or_else(|_| panic!("cannot make a closure"));
                crate::heap().root(other);
                assert_eq!(
                    code_image::take_pending(other, value.cdr()).ok().flatten(),
                    None,
                    "`{body}`: a closure with other formals took the fetched closure's code"
                );
                for call in 0..3 {
                    run(&reset);
                    let outcome = run(&format!("g_image({a}, {b})"));
                    if mode != 4 {
                        assert_eq!(
                            direct,
                            outcome,
                            "`{body}` with a = {a}, b = {b}, mode {mode}, call {}: a closure \
                             fetched through its image must compute what the evaluator does \
                             (trained: {trained})",
                            call + 1
                        );
                    }
                }
            }
            code_image::forget(database);
            crate::interp().code_image.build = previous;
            crate::interp().show_error_messages = show;
            crate::truncate_frames(crate::interp(), 0);
            crate::interp().foreign_calls.clear();
            run("rm(g_image, g_train)");
            if let Err(failure) = std::fs::remove_dir_all(&directory) {
                panic!("cannot remove {}: {failure}", directory.display());
            }
            crate::heap().release_handles(mark);
        }
    });
}

/// Writes `object` to `out` in R's XDR serialization, for the plain values a function's formals
/// and body hold. Returns `false`, leaving `out` partly written, for anything else.
unsafe fn xdr_item(out: &mut Vec<u8>, object: Sexp) -> bool {
    let word = |out: &mut Vec<u8>, value: i32| out.extend_from_slice(&value.to_be_bytes());
    let string = |out: &mut Vec<u8>, charsxp: Sexp| {
        if charsxp == values::na_string() {
            word(out, 9);
            word(out, -1);
        } else {
            let bytes = charsxp.bytes();
            word(out, 9 | 1 << 3 << 12);
            word(out, bytes.len() as i32);
            out.extend_from_slice(bytes);
        }
    };
    if object == values::nil() {
        word(out, 254);
        return true;
    }
    if object == values::global_env() {
        word(out, 253);
        return true;
    }
    if object == crate::heap().known().missing_arg {
        word(out, 251);
        return true;
    }
    let kind = object.kind();
    if kind != SexpType::Symbol && object.attrib() != values::nil() {
        return false;
    }
    match kind {
        SexpType::Symbol => {
            word(out, 1);
            string(out, object.car());
            true
        }
        SexpType::Pairlist | SexpType::Language => {
            let code = if kind == SexpType::Pairlist { 2 } else { 6 };
            let tagged = object.tag() != values::nil();
            word(out, code | i32::from(tagged) << 10);
            (!tagged || xdr_item(out, object.tag()))
                && xdr_item(out, object.car())
                && xdr_item(out, object.cdr())
        }
        SexpType::Integer | SexpType::Logical | SexpType::Real | SexpType::String => {
            let code = match kind {
                SexpType::Logical => 10,
                SexpType::Integer => 13,
                SexpType::Real => 14,
                _ => 16,
            };
            word(out, code);
            let count = values::length(object);
            word(out, count as i32);
            for index in 0..count {
                match kind {
                    SexpType::Real => {
                        let value = *(object.data() as *const f64).add(index);
                        out.extend_from_slice(&value.to_bits().to_be_bytes());
                    }
                    SexpType::String => string(out, values::string_elt(object, index)),
                    _ => word(out, *(object.data() as *const i32).add(index)),
                }
            }
            true
        }
        _ => false,
    }
}

/// The deparsed value of the last expression of `text` in the global environment, or `error`.
unsafe fn run(text: &str) -> String {
    let mark = crate::heap().handle_mark();
    let outcome = (|| -> Result<Sexp, Unwind> {
        let expressions = lower::parse_text(text, "<fuzz>")?;
        let mut value = values::nil();
        for index in 0..values::length(expressions) {
            value = eval::eval(expressions.element(index), values::global_env())?;
        }
        Ok(value)
    })();
    let rendered = match outcome {
        Ok(value) => deparse::deparse_lines(value, 60, deparse::options::KEEP_INTEGER).join("\n"),
        Err(_) => "error".to_owned(),
    };
    crate::truncate_frames(crate::interp(), 0);
    crate::interp().foreign_calls.clear();
    crate::heap().release_handles(mark);
    rendered
}

/// Assignments, a loop, and a final expression.
fn program(entropy: &mut impl Entropy) -> String {
    let mut statements = vec![format!("s <- {}", expression(entropy, 2))];
    match entropy.below(4) {
        0 => statements.push(format!(
            "for (i in 1:{}) {{ s <- s + {}; if ({}) next; if ({}) break }}",
            entropy.below(5) + 1,
            expression(entropy, 2),
            condition(entropy),
            condition(entropy)
        )),
        1 => statements.push(format!(
            "k <- 0L\nwhile (k < {}L) {{ k <- k + 1L; s <- {} }}",
            entropy.below(4),
            expression(entropy, 2)
        )),
        2 => statements.push(format!(
            "s <- if ({}) {} else {}",
            condition(entropy),
            expression(entropy, 2),
            expression(entropy, 2)
        )),
        _ => {}
    }
    statements.push(expression(entropy, 3));
    statements.join("\n")
}

const ELEMENT_SUBJECTS: &[&str] = &[
    "1:3",
    "c(1.5, NA, 3)",
    "c(a = 1L, b = 2L, a = 3L)",
    "c(\"p\", NA, \"\")",
    "c(TRUE, NA)",
    "c(x = 1+2i)",
    "list(1, \"x\", NULL)",
    "list(a = 1, b = list(c = 2), 3)",
    "list(a = NULL, ab = 2L)",
    "NULL",
    "as.raw(c(1, 255))",
];

const ELEMENT_INDICES: &[&str] = &[
    "1L",
    "2",
    "2.7",
    "0",
    "-1",
    "NA",
    "5L",
    "\"a\"",
    "\"b\"",
    "\"ab\"",
    "\"\"",
    "NA_character_",
    "c(1, 2)",
    "TRUE",
    "3",
];

/// The values `a` is called with: every element value that does not name a variable, since the
/// reset assigns `a` before any program variable exists.
const ELEMENT_ARGUMENTS: &[&str] = &[
    "1",
    "\"s\"",
    "NULL",
    "list(1)",
    "c(u = 2L)",
    "NA",
    "TRUE",
    "3:1",
];

const ELEMENT_VALUES: &[&str] = &[
    "1",
    "\"s\"",
    "NULL",
    "list(1)",
    "c(u = 2L)",
    "NA",
    "a",
    "x",
    "TRUE",
    "3:1",
];

const ATTRIBUTE_NAMES: &[&str] = &[
    "\"a\"",
    "\"names\"",
    "\"class\"",
    "\"dim\"",
    "\"row.names\"",
    "\"ab\"",
    "\"n\"",
    "\"dimnames\"",
];

/// Starts from a subject `x`, applies a few random reads and writes, and ends with `x`, its
/// attributes and the last value read.
fn element_program(entropy: &mut impl Entropy) -> String {
    fn pick<'a>(entropy: &mut impl Entropy, from: &[&'a str]) -> &'a str {
        from[entropy.below(from.len())]
    }
    let mut statements = vec![
        format!("x <- {}", pick(entropy, ELEMENT_SUBJECTS)),
        "v <- NULL".to_owned(),
        "i <- c(3L, 1L)".to_owned(),
    ];
    for _ in 0..entropy.below(5) + 1 {
        let statement = match entropy.below(16) {
            0 => format!(
                "attr(x, {}) <- {}",
                pick(entropy, ATTRIBUTE_NAMES),
                pick(entropy, ELEMENT_VALUES)
            ),
            1 => format!(
                "names(x) <- {}",
                pick(
                    entropy,
                    &[
                        "NULL",
                        "c(\"p\", \"q\", \"r\")",
                        "\"p\"",
                        "c(NA, \"q\")",
                        "1:2",
                        "b"
                    ]
                )
            ),
            2 => format!(
                "x[[{}]] <- {}",
                pick(entropy, ELEMENT_INDICES),
                pick(entropy, ELEMENT_VALUES)
            ),
            3 => format!("x <- c(x, {})", pick(entropy, ELEMENT_VALUES)),
            4 => format!("v <- x[[{}]]", pick(entropy, ELEMENT_INDICES)),
            5 => format!("v <- .subset2(x, {})", pick(entropy, ELEMENT_INDICES)),
            6 => format!(
                "v <- attr(x, {}{})",
                pick(entropy, ATTRIBUTE_NAMES),
                pick(entropy, &["", ", exact = TRUE", ", TRUE", ", NA"])
            ),
            7 => format!(
                "v <- c({}, {}, {})",
                pick(
                    entropy,
                    &["a", "x", "p = 1", "q = x", "NULL", "list(z = 1)"]
                ),
                pick(entropy, ELEMENT_VALUES),
                pick(
                    entropy,
                    &["b", "r = c(s = 1, 2)", "\"t\"", "NA_integer_", "3i"]
                )
            ),
            8 => format!(
                "v <- c(x, recursive = {})",
                pick(entropy, &["TRUE", "FALSE"])
            ),
            9 => "v <- names(x)".to_owned(),
            10 | 11 => format!(
                "x[{}] <- {}",
                pick(
                    entropy,
                    &[
                        "c(1L, 3L)",
                        "2:3",
                        "c(TRUE, FALSE, TRUE)",
                        "c(1, 1)",
                        "-1",
                        "c(0, 2)",
                        "c(NA, 1)",
                        "4:6",
                        "TRUE",
                        "c(2.9, 1)",
                        "i",
                        "2L",
                        "\"a\"",
                    ]
                ),
                pick(
                    entropy,
                    &[
                        "c(9, 8)",
                        "7L",
                        "c(TRUE, NA)",
                        "\"z\"",
                        "NULL",
                        "c(1L, 2L, 3L)",
                        "2+0i"
                    ]
                )
            ),
            12 => format!(
                "x[[{}]] <- x[[{}]]",
                pick(entropy, ELEMENT_INDICES),
                pick(entropy, ELEMENT_INDICES)
            ),
            // A closure made in the frame stores into the frame's variable: the subscript is a
            // constant, an argument, or a variable of the frame.
            13 => format!(
                "(function() x[[{}]] <<- {})()",
                pick(entropy, ELEMENT_INDICES),
                pick(entropy, ELEMENT_VALUES)
            ),
            14 => format!(
                "(function(j) x[j] <<- {})({})",
                pick(entropy, ELEMENT_VALUES),
                pick(entropy, ELEMENT_INDICES)
            ),
            _ => format!(
                "(function() {} <<- {})()",
                pick(entropy, &["x$ab", "x$n", "x[i]", "x[[b]]", "x[b]"]),
                pick(entropy, ELEMENT_VALUES)
            ),
        };
        statements.push(statement);
    }
    statements.push("list(x, attributes(x), v)".to_owned());
    statements.join("\n")
}

/// A vector kind the replacement programs write into: how to build one of `N` elements without
/// base R, a value of its own type, and a value that forces the vector to another type.
struct ReplacementKind {
    subject: &'static str,
    same: &'static str,
    other: &'static str,
}

const REPLACEMENT_KINDS: [ReplacementKind; 7] = [
    ReplacementKind {
        subject: "0 * (1:N)",
        same: "1.5",
        other: "\"s\"",
    },
    ReplacementKind {
        subject: "(1:N) + 0L",
        same: "7L",
        other: "1.5",
    },
    // A compact sequence, which a write must expand first.
    ReplacementKind {
        subject: "1:N",
        same: "7L",
        other: "1.5",
    },
    ReplacementKind {
        subject: "(1:N) > 0L",
        same: "NA",
        other: "2L",
    },
    ReplacementKind {
        subject: "as.character(1:N)",
        same: "\"s\"",
        other: "list(1)",
    },
    ReplacementKind {
        subject: "(1:N) * 1i",
        same: "2i",
        other: "\"s\"",
    },
    ReplacementKind {
        subject: "as.raw((1:N) %% 256L)",
        same: "as.raw(9L)",
        other: "as.raw(255L)",
    },
];

/// The lengths one below, at and one above each length at which a vector's storage changes:
/// a copy becomes a wrapper, a handle vector gets a second card, and a vector of each element
/// size leaves the small-object pages for an allocation of its own.
fn storage_lengths() -> Vec<usize> {
    let room = LARGEST_SMALL_BYTES - VECTOR_DATA_OFFSET;
    let mut lengths = vec![1, 2, 8];
    for threshold in [
        values::WRAP_THRESHOLD,
        CARD_ELEMENTS,
        room,
        room / 4,
        room / 8,
        room / 16,
    ] {
        lengths.extend([threshold - 1, threshold, threshold + 1]);
    }
    // Lengths a matrix of eight rows can have, on both sides of the same thresholds.
    lengths.extend([16, 72, room / 8 / 8 * 8, room / 8 / 8 * 8 + 8]);
    lengths
}

fn replacement_program(
    entropy: &mut impl Entropy,
    length: usize,
    kind: &ReplacementKind,
    columns: Option<usize>,
) -> String {
    let (same, other) = (kind.same, kind.other);
    let mut statements = Vec::new();
    for _ in 0..entropy.below(4) + 2 {
        let index = [1, 2, length, length + 1, length + 70][entropy.below(5)];
        let statement = match (entropy.below(12), columns) {
            (0..=3, Some(columns)) => {
                let row = [1, 2, 8][entropy.below(3)];
                let column = [1, 2, columns][entropy.below(3)];
                match entropy.below(4) {
                    0 | 1 => format!("x[{row}L, {column}L] <- {same}"),
                    2 => format!("x[{row}L, ] <- {same}"),
                    _ => format!("x[, {column}L] <- {same}"),
                }
            }
            (0 | 1, None) | (4, _) => format!("x[{index}L] <- {same}"),
            (2, None) | (5, _) => format!("x[[{index}L]] <- {same}"),
            (3, None) => format!("x[c(1L, {length}L)] <- {same}"),
            (6, _) => format!("x[{index}L] <- {other}"),
            (7, _) => format!("for (k in 1:3) x[k] <- {same}"),
            (8, _) => format!("y <- x; y[1L] <- {same}; x[{length}L] <- y[[1L]]"),
            (9, _) => format!("g <- function(z) {{ z[1L] <- {same}; z }}; x <- g(x); x <- g(x)"),
            (10, _) => format!("x <- c(x, {same})"),
            _ => [
                "names(x) <- NULL",
                "attr(x, \"n\") <- 1L",
                "x[2L] <- x[[1L]]",
            ][entropy.below(3)]
            .to_owned(),
        };
        statements.push(statement);
    }
    statements.push("list(x, attributes(x))".to_owned());
    statements.join("\n")
}

fn expression(entropy: &mut impl Entropy, depth: usize) -> String {
    if depth == 0 || entropy.below(3) == 0 {
        return leaf(entropy);
    }
    match entropy.below(5) {
        0 => format!("-({})", expression(entropy, depth - 1)),
        1 => format!(
            "(if ({}) {} else {})",
            condition(entropy),
            expression(entropy, depth - 1),
            expression(entropy, depth - 1)
        ),
        _ => {
            let operators = ["+", "-", "*", "/", "^", "%/%", "%%", "==", "<", ">=", "!="];
            format!(
                "({} {} {})",
                expression(entropy, depth - 1),
                operators[entropy.below(operators.len())],
                expression(entropy, depth - 1)
            )
        }
    }
}

fn condition(entropy: &mut impl Entropy) -> String {
    match entropy.below(4) {
        0 => format!("{} && {}", comparison(entropy), comparison(entropy)),
        1 => format!("{} || {}", comparison(entropy), comparison(entropy)),
        _ => comparison(entropy),
    }
}

fn comparison(entropy: &mut impl Entropy) -> String {
    let operators = ["<", ">", "==", "!=", "<=", ">="];
    format!(
        "{} {} {}",
        leaf(entropy),
        operators[entropy.below(operators.len())],
        leaf(entropy)
    )
}

const LEAVES: [&str; 12] = [
    "a", "b", "s", "1L", "2", "0.5", "NA", "TRUE", "-1L", "1e308", "0L", "3L",
];

fn leaf(entropy: &mut impl Entropy) -> String {
    LEAVES[entropy.below(LEAVES.len())].to_owned()
}

/// Drives a [`FrameStack`](crate::FrameStack) through random pushes, pops and truncations and
/// checks it against a vector of the live frames: every live frame reads back as pushed, and a
/// popped frame's slot keeps no reference to its condition stack or `on.exit` list once the
/// frame is gone, which the handler entry's reference count shows.
pub fn check_frame_stack(entropy: &mut impl Entropy) {
    use {
        crate::{
            Frame, FrameStack,
            conditions::{Handler, HandlerStack},
        },
        std::rc::Rc,
        thin_vec::ThinVec,
    };
    with_interpreter(|| {
        let nil = values::nil();
        let shared = Rc::new(Handler {
            class: nil,
            handler: nil,
            calling: false,
            calling_below: false,
            parent_env: nil,
            target: nil,
            next: None,
        });
        // SAFETY: every object the test frames hold is `nil`, which no collection moves or
        // frees.
        let frame = |id: u32, handlers: HandlerStack, exits: usize| unsafe {
            Frame {
                call: Held::adopt(nil),
                function: Held::adopt(nil),
                env: Held::adopt(nil),
                sys_parent: Held::adopt(nil),
                slots: crate::NO_SLOTS,
                missing: 0,
                caller: 0,
                pending: Held::adopt(nil),
                role: crate::FrameRole::Call,
                reified_by: crate::NOT_REIFIED,
                args: id,
                on_exit: (0..exits).map(|_| Held::adopt(nil)).collect::<ThinVec<_>>(),
                handlers,
                restarts: None,
                srcref: Held::adopt(nil),
                method_vars: 0,
                closures: 0,
                handle_mark: 0,
                previous_owner: 0,
                references: 0,
            }
        };
        let mut stack = FrameStack::new();
        // Each live frame's id and whether it holds the shared handler entry.
        let mut model: Vec<(u32, bool)> = Vec::new();
        for id in 0..entropy.below(400) as u32 {
            match entropy.below(6) {
                0..=2 => {
                    let holds = entropy.chance(1, 2);
                    let handlers = holds.then(|| Rc::clone(&shared));
                    let exits = if entropy.chance(1, 4) {
                        entropy.below(3)
                    } else {
                        0
                    };
                    if entropy.chance(1, 2) {
                        stack.push(frame(id, handlers, exits));
                    } else {
                        stack.push_with(|| frame(id, handlers, exits));
                    }
                    model.push((id, holds));
                }
                3 | 4 => {
                    let popped = stack.pop();
                    let expected = model.pop();
                    match (popped, expected) {
                        (None, None) => {}
                        (Some((handlers, restarts)), Some((_, holds))) => {
                            assert_eq!(
                                handlers.is_some(),
                                holds,
                                "pop handed back the wrong stack"
                            );
                            assert!(restarts.is_none());
                        }
                        _ => panic!("pop disagrees with the model on whether a frame was live"),
                    }
                }
                _ => {
                    let depth = entropy.below(model.len() + 2);
                    stack.truncate(depth);
                    model.truncate(depth);
                }
            }
            assert_eq!(stack.len(), model.len());
            for (frame, &(id, holds)) in stack.iter().zip(&model) {
                assert_eq!(frame.args, id);
                assert_eq!(frame.handlers.is_some(), holds);
            }
            let holders = model.iter().filter(|&&(_, holds)| holds).count();
            assert_eq!(
                Rc::strong_count(&shared),
                1 + holders,
                "a popped frame's slot still holds its handler entry"
            );
        }
        stack.clear();
        assert_eq!(Rc::strong_count(&shared), 1);
    });
}
