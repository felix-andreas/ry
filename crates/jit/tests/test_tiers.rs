//! Differential and fuzz coverage between tiers: every random program must give tier 0 and the
//! JIT the same value or error. The programs cover the JIT's specialized shapes (scalar and
//! vector loops, element reads and writes, branches, `break` and `next`, integer overflow, `NA`)
//! and its slow paths (defaults that read or assign the body's variables, failed speculation).
//! The JIT runs with `Mode::Stress`, which compiles a body on its second call and a loop on its
//! first backward jump, so both entry and on-stack replacement are exercised.
//!
//! `FUZZ_ITERS` raises the budget.

use {
    heap::{Collection, GcStress, Heap, object::Sexp},
    interp::{
        deparse, eval, lower,
        unwind::{Jump, Unwind},
        values,
    },
    jit::Mode,
    std::sync::Once,
    syntax::testing::{SplitMix64, for_each_seed},
};

static INSTALL: Once = Once::new();

fn install() {
    INSTALL.call_once(|| {
        let heap: &'static mut Heap = Box::leak(Box::new(Heap::new()));
        // SAFETY: the heap lives for the rest of the process, and the tests in this file run on
        // one thread (see `with_interpreter`).
        unsafe {
            interp::install(heap, interp::default_hooks());
            interp::interp().show_error_messages = false;
        }
    });
}

/// The interpreter is single-threaded, so the tests take turns.
fn with_interpreter<T>(body: impl FnOnce() -> T) -> T {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    install();
    let result = body();
    // Each test runs on a thread of its own, and the typed core counts and pools its values
    // per thread. A typed record R drops is released at the collection that finds it dead, so
    // that collection runs here, on the thread that made the record, rather than in a later
    // test whose count it would throw off.
    // SAFETY: the interpreter is installed and this thread holds it.
    unsafe { interp::heap().collect(Collection::Major) };
    result
}

const ARGUMENTS: &[&str] = &[
    "3L",
    "-2.5",
    "NA",
    "TRUE",
    "2147483647L",
    "0",
    "NA_integer_",
    "7",
    "-1L",
    "4.25",
    "FALSE",
    "10L",
];
const VECTORS: &[&str] = &[
    "c(1, 2.5, -3, 4)",
    "1:6",
    "c(TRUE, NA, FALSE)",
    "c(0.5, NA, 2)",
    // The test interpreter has no `numeric`, and this is the same empty double vector.
    "0[0L]",
    "c(-2L, 5L, NA)",
];

#[test]
fn fuzz_jit_agrees_with_tier_zero() {
    with_interpreter(|| {
        let (mut runs, mut errors) = (0, 0);
        for_each_seed(300, |seed| {
            let mut rng = SplitMix64(seed);
            let body = program(&mut rng);
            let call = format!(
                "(a = {}, b = {}, v = {})",
                ARGUMENTS[rng.below(ARGUMENTS.len())],
                ARGUMENTS[rng.below(ARGUMENTS.len())],
                VECTORS[rng.below(VECTORS.len())]
            );
            // SAFETY: the interpreter is installed.
            let (reference, compiled) = unsafe { outcomes(seed as usize, &body, &call) };
            runs += 1;
            errors += usize::from(reference.starts_with("error"));
            for (run, outcome) in compiled.iter().enumerate() {
                assert_eq!(
                    &reference,
                    outcome,
                    "seed {seed}, call {}: f{call} with body\n{body}",
                    run + 1
                );
            }
        });
        // Programs that fail early compare nothing, so most must run to a value. A replay of one
        // seed says nothing about the share.
        eprintln!("{errors} of {runs} programs failed");
        assert!(
            runs < 50 || errors * 2 < runs,
            "{errors} of {runs} programs failed"
        );
    });
}

#[test]
fn seeds_agree_across_tiers() {
    // Each seed says whether tier 0 fails on it, since a seed that fails by accident (a base R
    // closure the test interpreter lacks, say) compares nothing.
    let seeds = [
        // A default that reads a variable the loop made dirty.
        (
            "total <- 0L\nfor (i in 1:n) total <- total + i\nk",
            "(n = 10L)",
            false,
        ),
        // A default that assigns a variable the body caches.
        ("s <- 1\nfor (i in 1:3) s <- s + 1\nd\ns", "(n = 1L)", false),
        // Integer overflow becomes NA, in the loop and after it.
        (
            "x <- 2147483600L\nfor (i in 1:n) x <- x + 10L\nx",
            "(n = 10L)",
            false,
        ),
        // A vector that turns from double to list mid-loop, which fails a speculation.
        (
            "out <- rep(0, n)\nfor (i in 1:n) { if (i == 4L) out <- c(list(), out); out[[i]] <- i * 2 }\nout",
            "(n = 6L)",
            false,
        ),
        // Nested loops with break and next.
        (
            "s <- 0\nfor (i in 1:n) { for (j in 1:i) { if (j == 3L) next; if (s > 40) break; s <- s + j } }\ns",
            "(n = 9L)",
            false,
        ),
        // A loop condition that becomes NA, which is an error.
        (
            "x <- 1\nwhile (x < 10) { x <- x * 2; if (x > 6) x <- NA }\nx",
            "(n = 1L)",
            true,
        ),
        // Growing a vector past its end, which tier 0 does with the frame written back.
        (
            "x <- c()\nfor (i in 1:n) x[i] <- i * 2\nx",
            "(n = 5L)",
            false,
        ),
        // Matrix element stores: integers into a double matrix in place, a copy of a shared
        // matrix, a value that changes the matrix's type, a reshaped matrix, truncated double
        // subscripts, and a subscript out of bounds, which is an error.
        (
            "m <- rep(0, n * n)\ndim(m) <- c(n, n)\nfor (i in 1:n) for (j in 1:n) m[i, j] <- i * j\nm",
            "(n = 6L)",
            false,
        ),
        (
            "m <- rep(0, 4L)\ndim(m) <- c(2L, 2L)\nk <- m\nfor (i in 1:n) m[1L, i %% 2L + 1L] <- i\nlist(m, k)",
            "(n = 5L)",
            false,
        ),
        (
            "m <- rep(TRUE, 6L)\ndim(m) <- c(3L, 2L)\nfor (i in 1:n) m[i %% 3L + 1L, i %% 2L + 1L] <- if (i < 4L) NA else i\nm",
            "(n = 7L)",
            false,
        ),
        (
            "m <- rep(0, 4L)\ndim(m) <- c(2L, 2L)\nfor (i in 1:n) { if (i == 2L) attr(m, \"dim\") <- c(1L, 4L); m[1L, i %% 4L + 1L] <- i * 1.5 }\nm",
            "(n = 6L)",
            false,
        ),
        (
            "m <- rep(0L, 9L)\ndim(m) <- c(3L, 3L)\nfor (i in 1:n) m[i * 0.7 + 1, 2.9] <- i\nm",
            "(n = 3L)",
            false,
        ),
        // Matrix element reads beside stores, a read that turns from integer to double, and
        // one out of bounds.
        (
            "m <- rep(0L, 6L)\ndim(m) <- c(2L, 3L)\nfor (k in 1:n) for (j in 1:3) { m[k %% 2L + 1L, j] <- m[k %% 2L + 1L, j] + k; if (k == 20L) m <- m * 0.5 }\nm",
            "(n = 30L)",
            false,
        ),
        (
            "m <- rep(1.5, 4L)\ndim(m) <- c(2L, 2L)\ns <- 0\nfor (i in 1:n) s <- s + m[1L, i]\ns",
            "(n = 3L)",
            true,
        ),
        (
            "m <- rep(0, 4L)\ndim(m) <- c(2L, 2L)\nfor (i in 1:n) m[i, 1L] <- i\nm",
            "(n = 3L)",
            true,
        ),
        // A `next` inside `switch`, which leaves compiled code from a nested evaluation.
        (
            "s <- 0\nfor (i in 1:n) { s <- s + 1; if (i %% 2 == 0) switch(\"a\", a = next) }\ns",
            "(n = 3000L)",
            false,
        ),
        // A block that an inner loop's `break` also enters, after a different sequence was
        // bound, so its element read must not reuse the sequence checked on the other path.
        (
            "x <- 1:n\ns <- 0\nfor (i in 1:n) { for (j in 1:2) { if (i %% 3L == 0L) { x <- n:1; break }; x <- 1:n }; s <- s * 2 + x[i] }\ns",
            "(n = 30L)",
            false,
        ),
        // Subsetting a plain vector, which reaches the element intrinsic.
        (
            "s <- 0\nfor (i in 1:n) s <- s + v[(i %% 2L) + 1L] * v[[1L]]\ns",
            "(n = 50L)",
            false,
        ),
        // A subject that gains a class mid-loop dispatches, and the method sees its index
        // unevaluated.
        (
            "`[.tagged` <- function(x, i) substitute(i)\nx <- 1:3\nout <- list()\nfor (j in 1:n) { if (j == 3L) class(x) <- \"tagged\"; out[[j]] <- x[j + 1L] }\nout",
            "(n = 4L)",
            false,
        ),
        // A missing formal as the index selects everything.
        (
            "g <- function(i) v[i]\nfor (j in 1:n) r <- g()\nr",
            "(n = 3L)",
            false,
        ),
        // A formal that is only called shadows a function of the same name in the enclosure.
        (
            "h <- function(x) -1\ng <- function(h) { s <- 0; for (i in 1:n) s <- s + h(i); s }\nc(g(function(x) x * 2), g(function(x) x * 3))",
            "(n = 4L)",
            false,
        ),
        // Num and Str functions, which compiled code calls directly as leaves, and an
        // unchecked division by zero, which is an error.
        (
            "s <- 0\nfor (i in 1:n) { s <- Num.add(s, Num.sqrt(i * 1)); if (Str.is_empty(\"\")) s <- Num.add(s, 1) }\nNum.div_trunc(s, 0L)",
            "(n = 30L)",
            true,
        ),
        (
            "s <- 0L\nfor (i in 1:n) s <- Num.bitwise_xor(s, Num.shift_left_by(i, 2L))\ns",
            "(n = 30L)",
            false,
        ),
        // Record fields of every slot kind, which reach the field intrinsic.
        (
            "r <- (x = 1.5, y = 2L, z = TRUE, w = \"s\")\ns <- 0\nfor (i in 1:n) { s <- s + r$x * r$y; if (r$z) s <- s + 1 }\nlist(s, r$w)",
            "(n = 50L)",
            false,
        ),
        // A record of another layout mid-loop fails the layout guard.
        (
            "r <- (x = 1, y = 2)\ns <- 0\nfor (i in 1:n) { if (i == 3L) r <- (y = 5, x = 10); s <- s + r$x }\ns",
            "(n = 8L)",
            false,
        ),
        // The same layout with an integer where a double was fails the slot check.
        (
            "r <- (x = 1, y = 2)\ns <- 0\nfor (i in 1:n) { if (i == 3L) r <- (x = 4L, y = 2); s <- s + r$x }\ns",
            "(n = 8L)",
            false,
        ),
        // A list where a record was takes `$`'s own path.
        (
            "r <- (x = 1, y = 2)\ns <- 0\nfor (i in 1:n) { if (i == 3L) r <- list(x = 7); s <- s + r$x }\ns",
            "(n = 8L)",
            false,
        ),
        // Tuple items with constant indices reach the slot intrinsic; a list where the tuple was
        // hands the read back to `[[`'s path.
        (
            "t <- (1.5, 2L, \"s\")\ns <- 0\nfor (i in 1:n) { if (i == 6L) t <- list(10, 20L, \"l\"); s <- s + t[[1L]] * t[[2]] }\nlist(s, t[[3L]])",
            "(n = 9L)",
            false,
        ),
        // A list element read speculates on the doubles it saw, and an integer, a length-two
        // vector and a logical each fail the check and take tier 0's path.
        (
            "l <- list(1.5, 2.5, 3.5)\ns <- 0\nfor (i in 1:n) { if (i == 5L) l[[2L]] <- 7L; if (i == 7L) l[[2L]] <- c(1, 2); if (i == 9L) l[[2L]] <- TRUE; s <- s + l[[2L]] * l[[(i %% 3L) + 1L]] }\ns",
            "(n = 12L)",
            false,
        ),
        // A compiled `match` over tags, tuples, records and literals, with nested payloads.
        (
            "s <- 0\nfor (i in 1:n) { v <- if (i %% 4L == 0L) :Some((i, 2)) else if (i %% 4L == 1L) :None else if (i %% 4L == 2L) (x = i, y = 1L) else \"k\"\ns <- s + match (v) { :Some((a, b)) => a * b, :None => 1, (x = a, y = 1L) => a, \"k\" | \"j\" => 0.5, _ => 100 } }\ns",
            "(n = 40L)",
            false,
        ),
        // Guarded arms in a compiled loop: the guard reads the pattern's names and a loop
        // variable, and a failing guard falls through to the next arm.
        (
            "s <- 0\nfor (i in 1:n) { v <- if (i %% 3L == 0L) :Some(i) else (i, 2L)\ns <- s + match (v) { :Some(x) if (x > 10L) => x, :Some(x) => -1, (a, b) if (a * b > i + 5L) => a, (a, b) => 0.5 } }\ns",
            "(n = 30L)",
            false,
        ),
        // A guard that calls a closure on a bound name evaluates that call in a scratch frame,
        // beside an inlined guard, in every tier.
        (
            "big <- function(z) z > 4\ns <- 0\nfor (i in 1:n) { s <- s + match (:Some(i %% 7L)) { :Some(x) if (big(x)) => 1, :Some(x) if (abs(x - 2L) < 1L) => 10, _ => 0.5 } }\ns",
            "(n = 30L)",
            false,
        ),
        // A guard on a string binding, and a tuple wider than the unboxed slot mask, whose
        // trailing numbers are boxed while earlier ones wait to be stored.
        (
            "s <- 0\nfor (i in 1:n) { t <- (i + 1.5, i + 2.5, i + 3.5, i + 4.5, i + 5.5, i + 6.5, i + 7.5, i + 8.5, i + 9.5, i + 10.5, i + 11.5, i + 12.5, i + 13.5, i + 14.5, i + 15.5, i + 16.5, i + 17.5, i + 18.5, i + 19.5, i + 20.5, i + 21.5, i + 22.5, i + 23.5, i + 24.5, i + 25.5, i + 26.5, i + 27.5, i + 28.5, i + 29.5, i + 30.5, i + 31.5, i + 32.5, i + 33.5, i + 34.5, i + 35.5, i + 36.5, i + 37.5, i + 38.5, i + 39.5, i + 40.5, i + 41.5, i + 42.5, i + 43.5, i + 44.5, i + 45.5, i + 46.5, i + 47.5, i + 48.5, i + 49.5, i + 50.5, i + 51.5, i + 52.5, i + 53.5, i + 54.5, i + 55.5, i + 56.5, i + 57.5, i + 58.5, i + 59.5, i + 60.5, i + 61.5, i + 62.5, i + 63.5, i + 64.5, i + 65.5, i + 66.5, i + 67.5, i + 68.5, i + 69.5, i + 70.5)\ns <- s + t[[66L]] + t[[70L]]\ns <- s + match (:Some(if (i %% 3L == 0L) \"aaa\" else \"b\")) { :Some(x) if (x == \"aaa\") => 1, _ => 0.5 } }\ns",
            "(n = 30L)",
            false,
        ),
        // Records, tuples and tags built in compiled code from unboxed doubles, integers,
        // logicals and NA, and from a boxed vector, read back through fields and `match`.
        (
            "s <- 0\nk <- 0L\nfor (i in 1:n) { r <- (a = i * 0.5, b = i, c = i > 3L, d = if (i == 7L) NA_real_ else 1, e = c(i, 2L))\nt <- (r$a, i + 1L)\ng <- :Pt(x = r$b, y = r$a)\ns <- s + r$a + r$b + r$d + t[[1L]] + match (g) { :Pt(x = x, y = y) => x * y }\nif (r$c) k <- k + r$e[[2L]] }\nlist(s, k)",
            "(n = 12L)",
            false,
        ),
        // A tag pattern with `..`, constructors in the loop, and no arm matching at the end.
        (
            "s <- 0L\nfor (i in 1:n) { r <- if (i < n) :Ok(i) else :Other(i)\ns <- s + match (r) { :Ok(..) => 1L, :Err(e) => e } }\ns",
            "(n = 12L)",
            true,
        ),
        // A boxed field, then a missing one, which is an error.
        (
            "r <- (x = c(1, 2), y = 2)\ns <- 0\nfor (i in 1:n) { if (i == 5L) r <- (y = 1,); s <- s + r$x[[1L]] }\ns",
            "(n = 8L)",
            true,
        ),
        // Closures whose bodies are blocks inline: locals, a rebound formal, a free variable a
        // local shadows without touching the outer binding, and a trailing `return()`.
        (
            "y <- 100\nscale <- function(x, k) { a <- x * k; b <- a + 1; return(b - 0.5) }\nbump <- function(x) { x <- x + 1L; x * 2L }\nfree <- function(x) { y <- y + x; y }\ns <- 0\nt <- 0L\nfor (i in 1:n) { s <- s + scale(i, 0.5) + free(i); t <- t + bump(i) }\nlist(s, t, y)",
            "(n = 40L)",
            false,
        ),
        // An inlined block whose local turns from integer to double fails its speculation in
        // the middle of the block, and tier 0 reruns the whole call.
        (
            "step <- function(x) { a <- x + x; b <- a * 3L; b - x }\ns <- 0\nfor (i in 1:n) s <- s + step(if (i > 20L) i + 0.5 else i)\ns",
            "(n = 40L)",
            false,
        ),
        // An inlined typed closure keeps its checks: a call reached only after the loop compiled
        // fails on its argument, or on its value, exactly as in tier 0.
        (
            "flag <- function(a: logical) -> logical !a\ns <- 0\nfor (i in 1:n) if (i > 300L) s <- s + flag(1.5)\ns",
            "(n = 600L)",
            true,
        ),
        (
            "half <- function(a: double) -> integer a / 2\ns <- 0\nfor (i in 1:n) if (i > 300L) s <- s + half(2.5)\ns",
            "(n = 600L)",
            true,
        ),
        (
            "half <- function(a: double) -> double a / 2\ns <- 0\nfor (i in 1:n) if (i > 300L) s <- s + half(i)\ns",
            "(n = 600L)",
            false,
        ),
        // A variable forgotten across an opaque call keeps its type as a guess, which an
        // opaque call that rebinds it to another type must fail.
        (
            "g <- function() total <<- 5L\ntotal <- 0\nfor (i in 1:n) { if (i == 450L) g(); if (i > 300L) total <- total + 1L }\ntotal",
            "(n = 600L)",
            false,
        ),
        // Reading Array items, which a double position past the last item cannot do.
        (
            "x <- List.from_r(as.numeric(1:n) / n)\ns <- 0\nfor (i in 1:n) s <- s + x[[i]]\ns",
            "(n = 600L)",
            false,
        ),
        (
            "x <- List.from_r(c(1, 2, 3))\ns <- 0\nfor (i in 1:n) s <- s + x[[if (i > 300L) 3.5 else 2]]\ns",
            "(n = 600L)",
            true,
        ),
        // Storing items keeps an Array an Array, through the copy a shared one needs.
        (
            "out <- List.from_r(rep(0, n))\nfor (i in 1:n) out[[i]] <- i * 2\nlist(out[[n]], .ry_is_list(out))",
            "(n = 600L)",
            false,
        ),
        (
            "a <- List.from_r(rep(0, n))\nb <- a\nfor (i in 1:n) b[[i]] <- 1\nlist(.ry_is_list(b), sum(b), .ry_is_list(a), sum(a))",
            "(n = 600L)",
            false,
        ),
        // A missing value cannot be an item, so storing one leaves the Array to tier 0.
        (
            "out <- List.from_r(rep(0, n))\nfor (i in 1:n) out[[i]] <- if (i == 400L) 0 / 0 else i * 2\nlist(.ry_is_list(out), out[[400]], out[[n]])",
            "(n = 600L)",
            false,
        ),
        // An R integer becomes `I64` in a list, and a `List<I64>` has no R vector to fall back
        // to, so storing an R value in one is an error in every tier.
        (
            "out <- List.from_r(rep(0L, n))\nfor (i in 1:n) out[[i]] <- if (i == 400L) NA_integer_ else i\nlist(.ry_is_list(out), out[[400]], out[[n]])",
            "(n = 600L)",
            true,
        ),
        // A loop compiled before the one after it has run: the second loop guesses an integer
        // sequence, and a double one deoptimizes.
        (
            "s <- 0\nfor (x in 1:n) s <- s + x\nfor (y in as.numeric(1:n) / 2) s <- s + y\ns",
            "(n = 600L)",
            false,
        ),
        // An integer and a double joined stay what they were: integer arithmetic on the
        // integer side, `typeof` and `NA` all see the original value.
        (
            "out <- NULL\nfor (i in 1:n) { r <- if (i %% 2L == 0L) i else 0.5; out <- c(out, .Internal(typeof(r)), r + 1L, r < 3, r / 2) }\nout",
            "(n = 300L)",
            false,
        ),
        (
            "out <- NULL\nfor (i in 1:n) { r <- if (i == 2L) NA_integer_ else if (i == 3L) NA_real_ else i; out <- c(out, r * 2, .Internal(typeof(r))) }\nout",
            "(n = 300L)",
            false,
        ),
        // A loop-carried variable that alternates between integer and double.
        (
            "x <- 0L\nfor (i in 1:n) x <- if (i %% 2L == 0L) x + 1L else x * 1.5\nc(x, .Internal(typeof(x)))",
            "(n = 40L)",
            false,
        ),
        // A modulus too large to be accurate warns, which compiled code leaves to tier 0.
        (
            "s <- 0\nfor (i in 1:n) { x <- if (i == 20L) 1e308 else i + 0.5; s <- s + x %% 7 }\ns",
            "(n = 40L)",
            false,
        ),
        // A promise forced by a load whose type guard then fails keeps the visibility it set.
        (
            "wv <- function(x) .Internal(withVisible(x))\nseen <- 0L\nfor (i in 1:n) if (wv(if (i < 400L) i else y <- 2.5)$visible) seen <- seen + 1L\nseen",
            "(n = 600L)",
            false,
        ),
    ];
    with_interpreter(|| {
        for (case, (body, call, fails)) in seeds.iter().enumerate() {
            // SAFETY: the interpreter is installed.
            let (reference, compiled) = unsafe { outcomes(1_000_000 + case, body, call) };
            assert_eq!(
                reference.starts_with("error"),
                *fails,
                "seed {case} gave {reference}"
            );
            for (run, outcome) in compiled.iter().enumerate() {
                assert_eq!(
                    &reference,
                    outcome,
                    "seed {case}, call {}: f{call} with body\n{body}",
                    run + 1
                );
            }
        }
    });
}

/// A speculation that fails after a load forced its promise must not make tier 0 load the
/// variable again: the forced promise would read as visible, though forcing `n <- 0` left the
/// value invisible. The integer call makes the compiled code speculate on an integer `x`.
#[test]
fn a_failed_speculation_after_forcing_keeps_the_value_invisible() {
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            jit::install_mode(Mode::Stress);
            run("visibility <- function(x) .Internal(withVisible(x))[[2L]]");
            let outcomes: Vec<String> = ["n <- 0", "3L", "3L", "n <- 0", "3L", "n <- 0"]
                .iter()
                .map(|argument| run(&format!("visibility({argument})")))
                .collect();
            jit::install_mode(Mode::Off);
            assert_eq!(
                outcomes,
                ["FALSE", "TRUE", "TRUE", "FALSE", "TRUE", "FALSE"]
            );
        }
    });
}

/// `Dict.len` and `Set.len` return a ry `I64`, so compiled code must not return the count as an
/// R integer. A short loop runs the body in tier 0 and a long one enters it in compiled code, so
/// both paths are pinned.
#[test]
fn collection_lengths_keep_their_type_in_compiled_code() {
    with_interpreter(|| unsafe {
        let definitions = [
            "dict_len <- function(n) { d <- Dict.empty(); for (i in 1:n) NULL; Dict.len(d) }",
            "set_len <- function(n) { s <- Set.insert(Set.empty(), 2L); for (i in 1:n) NULL; Set.len(s) }",
            "dict_empty <- function(n) { d <- Dict.empty(); for (i in 1:n) NULL; Dict.is_empty(d) }",
        ];
        for definition in definitions {
            run(definition);
        }
        let calls = |mode| {
            jit::install_mode(mode);
            let outcomes: Vec<String> = ["dict_len", "set_len", "dict_empty"]
                .iter()
                .flat_map(|name| {
                    ["3L", "100000L"].map(|n| run(&format!(".Internal(typeof({name}({n})))")))
                })
                .collect();
            jit::install_mode(Mode::Off);
            outcomes
        };
        let interpreted = calls(Mode::Off);
        assert_eq!(interpreted[..4], ["\"I64\""; 4], "{interpreted:?}");
        assert_eq!(interpreted[4], "\"logical\"", "{interpreted:?}");
        assert_eq!(calls(Mode::On), interpreted);
        assert_eq!(calls(Mode::Stress), interpreted);
    });
}

#[test]
fn native_functions_agree_across_tiers() {
    // Scalar functions called with unboxed arguments run as native functions, recursion
    // included, and every way R would warn or fail leaves the call to tier 0. Each case defines
    // its functions globally, then runs a body that calls them in a loop.
    let cases = [
        (
            "fi <- function(x) if (x < 2L) x else fi(x - 1L) + fi(x - 2L)",
            "s <- 0L\nfor (i in 1:n) s <- s + fi(i %% 15L)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "g <- function(x) if (x > 0L) x * x else -x",
            "s <- 0\nfor (i in 1:n) s <- s + g(i * 100L)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "g <- function(x) if (x > 1) x else 0",
            "s <- 0\nfor (i in 1:n) s <- s + g(if (i == 400L) NA_real_ else i)\ns",
            "(n = 600L)",
            true,
        ),
        (
            "deep <- function(x) if (x <= 0) 0 else 1 + deep(x - 1)",
            "s <- 0\nfor (i in 1:n) s <- s + deep(if (i == 500L) 1e5 else 3)\ns",
            "(n = 600L)",
            true,
        ),
        (
            "r <- function(x) if (x > -1000) sqrt(x) + log(x + 400) else 0",
            "s <- 0\nfor (i in 1:n) s <- s + r(i - 300L)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "h <- function(x) { y <- x * 2; if (y > 900) return(y - 1); z <- 0; if (y > 400) z <- 1; y + z }",
            "s <- 0\nfor (i in 1:n) s <- s + h(i)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "q <- function(x) (x > 3L) || (x < 0L)\np <- function(x) if (x > 3 && x < 8) 1L else 2L",
            "s <- 0L\nfor (i in 1:n) s <- s + q(i - 300L) + p(i %% 10L)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "q <- function(x) (x > 3L) && (x < 500L)",
            "s <- 0L\nfor (i in 1:n) s <- s + q(if (i == 450L) NA_integer_ else i)\ns",
            "(n = 600L)",
            false,
        ),
        (
            // Closure arguments are promises: `b` is forced first and finds the global `y`.
            "y <- 100L\nlz2 <- function(a, b) b + a\nlz <- function(x) lz2(y <- x, y)",
            "s <- 0L\nfor (i in 1:n) s <- s + lz(1L)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "lz1 <- function(a) 1L\nlzr <- function(x) { lz1(return(5L)); x }",
            "s <- 0L\nfor (i in 1:n) s <- s + lzr(1L)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "half <- function(a: double) -> double if (a > 0) a / 2 else 0",
            "s <- 0\nfor (i in 1:n) s <- s + half(i)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "bad <- function(a: double) -> integer if (a > 0) a / 2 else 0",
            "s <- 0\nfor (i in 1:n) s <- s + bad(i)\ns",
            "(n = 600L)",
            true,
        ),
        (
            "sq <- function(x) if (x > 0) x * x else 0L\nh2 <- function(x) if (x > 1) sq(x) + 1 else 0",
            "sq <<- function(x) if (x > 0) x * x else 0L\ns <- 0\nfor (i in 1:n) { if (i == 400L) sq <<- function(x) if (x > 0) -x else 1L; s <- s + h2(i) }\ns",
            "(n = 600L)",
            false,
        ),
        (
            "md <- function(x) if (x > 0) x %% 7 else 0",
            "s <- 0\nfor (i in 1:n) s <- s + md(if (i == 400L) 1e300 else i + 0.5)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "m <- function(x, y) if (x > y) x %/% y + x %% y + 0.5 else floor(y / 3) + abs(x) - !x",
            "s <- 0\nfor (i in 1:n) s <- s + m(i, 7L) + m(-i, 1000L)\ns",
            "(n = 600L)",
            false,
        ),
        // Small callees compile into their callers: their locals stay their own, a `break`
        // inside one leaves only its own loop, and a failure inside one fails the caller.
        (
            "ia <- function(x) { s <- x * 2; s + 1 }\nib <- function(x) { s <- 10; for (k in 1:3) { if (k > 2) break; s <- s + ia(k + x) }; s }",
            "s <- 0\nfor (i in 1:n) s <- s + ib(i)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "ic <- function(x) { t <- 0L; for (k in 1:x) { if (k > 4L) break; t <- t + k }; t }\nid <- function(x) { t <- 0L; for (j in 1:3) t <- t + ic(x + j); t }",
            "s <- 0L\nfor (i in 1:n) s <- s + id(i %% 9L)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "ie <- function(x) x + 1L\nif2 <- function(x) ie(ie(x)) * 2L\nig <- function(x) if2(x) - ie(x)",
            "s <- 0L\nfor (i in 1:n) s <- s + ig(if (i == 400L) 2147483646L else i)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "fr <- function(x) if (x < 2L) x else fr(x - 1L) + fr(x - 2L)\nih <- function(x) fr(x) + fr(x + 1L)",
            "s <- 0L\nfor (i in 1:n) s <- s + ih(i %% 12L)\ns",
            "(n = 600L)",
            false,
        ),
        // Loops and vector reads: a native function takes a plain vector as its object.
        (
            "dot <- function(x, y) { s <- 0; for (i in seq_along(x)) s <- s + x[[i]] * y[i]; s }",
            "p <- c(1, 2.5, -3)\nq <- c(2, 0.5, 4)\ns <- 0\nfor (i in 1:n) s <- s + dot(p, q) + i\ns",
            "(n = 600L)",
            false,
        ),
        (
            "el <- function(x, i) x[[i]] + 1L",
            "p <- c(4L, NA, 6L)\ns <- 0L\nfor (i in 1:n) s <- s + el(p, if (i == 500L) 4L else 1L + i %% 3L)\ns",
            "(n = 600L)",
            true,
        ),
        (
            "ed <- function(x, i) x[i] * 2",
            "p <- c(0.5, 1.5)\ns <- 0\nfor (i in 1:n) s <- s + ed(p, if (i == 500L) 2.9 else 1.2)\ns",
            "(n = 600L)",
            false,
        ),
        // `x[TRUE]` recycles the logical over the whole vector; `x[[TRUE]]` is the first element.
        (
            "lg <- function(x) length(x[TRUE]) * 10 + x[[TRUE]]",
            "p <- c(0.5, 1.5, 2)\ns <- 0\nfor (i in 1:n) s <- s + lg(p)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "cnt <- function(n) { k <- 0L; i <- 0L; while (TRUE) { i <- i + 1L; if (i > n) break; if (i %% 3L == 0L) next; k <- k + i }; k }",
            "s <- 0L\nfor (i in 1:n) s <- s + cnt(i %% 40L)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "rp <- function(n) { i <- 0; repeat { i <- i + 1; if (i >= n) return(i * 2) } }",
            "s <- 0\nfor (i in 1:n) s <- s + rp(i %% 30L)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "cs <- function(a, b) { s <- 0L; for (j in a:b) s <- s + j; s }",
            "s <- 0L\nfor (i in 1:n) s <- s + cs(i %% 7L, 3) + cs(4L, -i %% 5L)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "cd <- function(a) { s <- 0; for (j in a:3) s <- s + j; s }",
            "s <- 0\nfor (i in 1:n) s <- s + cd(if (i == 300L) 0.5 else 1)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "sm <- function(x) { s <- 0; for (v in x) { if (v > 2) next; s <- s + v }; s }",
            "p <- c(1, 2.5, 0.25)\ns <- 0\nfor (i in 1:n) s <- s + sm(p) + length(p)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "sl <- function(n) { s <- 0L; for (i in seq_len(n)) s <- s + i; s }",
            "s <- 0L\nfor (i in 1:n) s <- s + sl(if (i == 450L) -1L else i %% 9L)\ns",
            "(n = 600L)",
            true,
        ),
        (
            "sc <- function(x) { if (x > 0) { t <- x * 2; x <- t }; for (j in 1:3) { u <- j; x <- x + u }; x }\nln <- function(x) length(x) + 0.5",
            "p <- c(TRUE, NA)\ns <- 0\nfor (i in 1:n) s <- s + sc(i - 300) + ln(p) + ln(i)\ns",
            "(n = 600L)",
            false,
        ),
        (
            "spin <- function(n) { i <- 0L; while (i < n) i <- i + 1L; i }",
            "s <- 0L\nfor (i in 1:n) s <- s + spin(if (i == 300L) NA_integer_ else i)\ns",
            "(n = 600L)",
            true,
        ),
    ];
    with_interpreter(|| {
        for (case, (definitions, body, call, fails)) in cases.iter().enumerate() {
            // SAFETY: the interpreter is installed.
            let (reference, compiled) = unsafe {
                run(definitions);
                outcomes(2_000_000 + case, body, call)
            };
            assert_eq!(
                reference.starts_with("error"),
                *fails,
                "case {case} gave {reference}"
            );
            for (run, outcome) in compiled.iter().enumerate() {
                assert_eq!(
                    &reference,
                    outcome,
                    "case {case}, call {}: f{call} after\n{definitions}\nwith body\n{body}",
                    run + 1
                );
            }
        }
    });
}

#[test]
fn traversals_agree_across_tiers() {
    // A library traversal whose callback inlines runs as a compiled loop. A list or an element
    // the loop does not expect, an `NA` answer or an integer overflow hands the call back to
    // tier 0, which must then give the same value or error.
    // `List.from_r` turns R integers into boxed `I64`s, so the list of R integers the compiled
    // integer loops read is written as a literal.
    let integers = (1..=50)
        .map(|item| format!("{item}L"))
        .collect::<Vec<_>>()
        .join(", ");
    let definitions = format!(
        "xs <- List.from_r(1:50 + 0)\nys <- [{integers}]\nflip <- 0L\n\
         add <- function(acc, x) acc + x\nstep <- add\n\
         ds <- Dict.insert(Dict.insert(Dict.insert(Dict.empty(), 1L, 10), 2L, 20), 3L, 30)\n\
         sd <- Dict.insert(Dict.insert(Dict.empty(), \"a\", 1), \"b\", 2)\n\
         st <- Set.from_list(List.from_r(1:20 + 0.5))"
    );
    let cases = [
        ("List.walk(xs, 0, function(acc, x) acc + x * b)", false),
        ("List.walk(ys, 0L, function(acc, x) acc + x)", false),
        (
            "List.walk(list(2147483647L, 1L), 0L, function(acc, x) acc + x)",
            false,
        ),
        ("List.walk(xs, 0, add) + List.walk(xs, 1, add)", false),
        (
            "flip <<- flip + 1L\nif (flip %% 3L == 0L) step <<- function(acc, x) x + acc else step <<- add\nList.walk(xs, 0, step)",
            false,
        ),
        (
            "b <- b + 0\nList.walk(xs, 0, function(acc, x) acc + x * b)",
            false,
        ),
        (
            "s <- 0\nfor (l in list(xs, list(), ys)) s <- s + List.walk(l, 1, function(acc, x) acc * 0.5 + x * b)\ns",
            false,
        ),
        (
            "flip <<- flip + 1L\nl <- if (flip %% 2L == 0L) list(1, 2) else list(1, 2L)\nList.walk(l, 0, function(acc, x) acc + x)",
            false,
        ),
        (
            "List.walk(list(1, \"a\"), 0, function(acc, x) acc + x)",
            true,
        ),
        ("List.walk(c(1, 2), 0, function(acc, x) acc + x)", true),
        ("List.map(xs, function(x) x * 2)", false),
        ("List.map(ys, function(x) x %/% 3L)", false),
        ("List.map(ys, function(x) x > 25L)", false),
        ("List.map(list(), function(x) x * 2)", false),
        ("List.keep_if(xs, function(x) x > 20)", false),
        ("List.drop_if(ys, function(x) x %% 3L == 0L)", false),
        ("List.keep_if(list(a = 1, b = 5), function(x) x > 2)", false),
        ("List.any(xs, function(x) x > 40)", false),
        ("List.any(xs, function(x) x < 0)", false),
        ("List.all(ys, function(x) x > 0L)", false),
        ("List.all(ys, function(x) x < 10L)", false),
        ("List.count_if(xs, function(x) x > b * 10)", false),
        ("List.any(list(1, NA_real_, 3), function(x) x > 2)", true),
        ("List.count_if(list(1, 2), function(x) x)", true),
        (
            "List.walk(xs, 0, function(acc: double, x: double) -> double acc + x)",
            false,
        ),
        ("List.find_first(xs, function(x) x > 20)", false),
        ("List.find_last(ys, function(x) x %% 7L == 0L)", false),
        ("List.find_first_index(xs, function(x) x > 20)", false),
        ("List.find_last_index(xs, function(x) x < 0)", false),
        ("List.find_first(list(), function(x) x > 0)", false),
        ("List.find_first(list(1, NA, 3), function(x) x > 2)", true),
        (
            "List.walk_backwards(xs, 0, function(acc, x) acc * 0.5 + x)",
            false,
        ),
        (
            "List.walk_with_index(xs, 0, function(acc, x, i) acc + x * i)",
            false,
        ),
        (
            "List.walk_from(ys, 10L, 0L, function(acc, x) acc + x)",
            false,
        ),
        (
            "List.walk_from(ys, 60, 0L, function(acc, x) acc + x)",
            false,
        ),
        (
            "List.walk_from(ys, 2.5, 0L, function(acc, x) acc + x)",
            true,
        ),
        ("List.walk_from(ys, 0L, 0L, function(acc, x) acc + x)", true),
        (
            "List.walk_until(xs, 0, function(acc, x) if (acc > 100) :Break(acc) else :Continue(acc + x))",
            false,
        ),
        (
            "List.walk_backwards_until(ys, 0L, function(acc, x) if (x < 10L) :Break(acc) else :Continue(acc + x))",
            false,
        ),
        (
            "List.walk_with_index_until(xs, 0, function(acc, x, i) { if (i > 5L) :Break(acc) else :Continue(acc + x) })",
            false,
        ),
        (
            "List.walk_from_until(ys, 3L, 0L, function(acc, x) :Continue(acc + x))",
            false,
        ),
        (
            "List.walk_until(list(1, NA, 3), 0, function(acc, x) if (x > 1) :Break(acc) else :Continue(acc + x))",
            true,
        ),
        (
            "List.walk_until(xs, 0, function(acc, x) if (acc > 10) :Stop(acc) else :Continue(acc + x))",
            true,
        ),
        ("List.map_with_index(xs, function(x, i) x * i)", false),
        ("List.map(xs, function(x) if (x > 25) x else -1)", false),
        ("Dict.walk(ds, 0, function(acc, k, v) acc + k * v)", false),
        ("Dict.walk(sd, 0, function(acc, k, v) acc + v)", false),
        (
            "Dict.walk(Dict.empty(), 0, function(acc, k, v) acc + v)",
            false,
        ),
        (
            "Dict.walk_until(ds, 0L, function(acc, k, v) if (k > 1L) :Break(acc) else :Continue(acc + k))",
            false,
        ),
        ("Set.walk(st, 0, function(acc, x) acc + x)", false),
        (
            "Set.walk_until(st, 0, function(acc, x) if (acc > 20) :Break(acc) else :Continue(acc + x))",
            false,
        ),
        ("Dict.walk(xs, 0, function(acc, k, v) acc + v)", true),
    ];
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe { run(&definitions) };
        for (case, (body, fails)) in cases.iter().enumerate() {
            // SAFETY: the interpreter is installed.
            let (reference, compiled) = unsafe { outcomes(3_000_000 + case, body, "()") };
            assert_eq!(
                reference.starts_with("error: "),
                *fails,
                "case {case} gave {reference}"
            );
            for (run, outcome) in compiled.iter().enumerate() {
                assert_eq!(&reference, outcome, "case {case}, call {}: {body}", run + 1);
            }
        }
    });
}

#[test]
fn run_time_binding_shadows_cached_global_function() {
    // Once compiled code has cached the global `g`, a `g` bound in the activation's own frame at
    // run time, in ways the compiler cannot see, must shadow it. The oracle case
    // `environments__hidden_function_bindings` covers `assign` into `parent.frame()`, which needs
    // base R's closures.
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run("g <- function() \"global\"");
        let definitions = [
            "via_default <- function(set, x = if (set) (g <- function() \"local\")) { x; g() }",
            "gen <- function(x, set) { if (set) g <- function() \"local\"; UseMethod(\"gen\") }\ngen.default <- function(x, set) g()",
        ];
        let calls = ["via_default", "gen"];
        let mut outcomes = Vec::new();
        for (definition, name) in definitions.iter().zip(calls) {
            run(definition);
            let call = |set: &str| {
                if name == "gen" {
                    format!("gen(1, {set})")
                } else {
                    format!("{name}({set})")
                }
            };
            for _ in 0..3 {
                run(&call("FALSE"));
            }
            outcomes.push((name, run(&call("TRUE"))));
        }
        jit::install_mode(Mode::Off);
        // R 4.4 stopped forwarding the generic's locals to the method, so from then on the
        // method's `g` is the global one.
        let forwarded = if interp::system::r_at_least(4, 4) {
            "\"global\""
        } else {
            "\"local\""
        };
        for (name, outcome) in outcomes {
            let expected = if name == "gen" {
                forwarded
            } else {
                "\"local\""
            };
            assert_eq!(outcome, expected, "{name}");
        }
    });
}

#[test]
fn closures_from_one_site_share_code_but_not_lookups() {
    // Each call of `make` makes a new closure from one `function` expression, so the closures
    // share one compiled body. Code whose functions all live in long-lived environments runs
    // for every closure, but each new enclosure's lookups are checked again: one that binds its
    // own `g` must reach it, and a closure that calls a function local to its enclosure must
    // call its own.
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run("g <- function(v) v + 1\napply1 <- function(f, x) f(x)");
        run(
            "make <- function(shadow) { if (shadow) g <- function(v) \"local\"; apply1(function(v) g(v), 1) }",
        );
        run("scaled <- function(k) { h <- function(v) v * k; apply1(function(v) h(v), 1) }");
        let mut outcomes = Vec::new();
        for _ in 0..4 {
            outcomes.push(("make(FALSE)", run("make(FALSE)"), "2"));
        }
        outcomes.push(("make(TRUE)", run("make(TRUE)"), "\"local\""));
        outcomes.push(("make(FALSE)", run("make(FALSE)"), "2"));
        for k in 1..6 {
            outcomes.push((
                "scaled",
                run(&format!("scaled({k})")),
                ["1", "2", "3", "4", "5"][k - 1],
            ));
        }
        jit::install_mode(Mode::Off);
        for (call, outcome, expected) in outcomes {
            assert_eq!(outcome, expected, "{call}");
        }
    });
}

/// Compiled code loads a variable inline when it sits in the activation's frame or an enclosing
/// function frame and holds a value or a forced promise, and hands every other load to the
/// runtime. These calls cross each case: a forced argument, an enclosing binding whose type
/// changes under the code (the inline load must deoptimize), an active binding, and an argument
/// that is an integer in one closure and a double in another of the same code, which loads as
/// `Num`.
#[test]
fn inline_variable_loads_agree_with_tier_zero() {
    let calls = [
        "g(1L)",
        "g(2L)",
        "g(1.5)",
        "g(3L)",
        "assign('k', 2.5, envir = environment(g))",
        "g(1L)",
        "g(2L)",
        "assign('k', 'a', envir = environment(g))",
        "g(1L)",
        "makeActiveBinding('j', function() 4L, environment(g))",
        "h <- local({ j <- 1L; function(x) { s <- 0; for (i in 1:3) s <- s + x * j; s } })",
        "h(1L)",
        "h(2L)",
        "environment(h) <- environment(g)",
        "h(1L)",
        "h(2L)",
        "p <- make(2)",
        "q <- make(0.5)",
        "p(1L)",
        "q(1.5)",
        "p(2L)",
        "q(2.5)",
        "typeof(p(3L))",
        "q(NA_integer_)",
        "p(NA)",
        "typeof(q(4L))",
    ];
    let mut outcomes = Vec::new();
    with_interpreter(|| unsafe {
        for mode in [Mode::Off, Mode::Stress] {
            jit::install_mode(mode);
            run("make <- function(k) function(x) { s <- 0; for (i in 1:3) s <- s + x * k; s }");
            run("g <- make(2L)");
            let mut results = vec![run("g(1L)")];
            // A body the code generator rejects would run in tier 0 and agree trivially.
            assert!(
                mode == Mode::Off || has_compiled_code("g"),
                "g did not compile, so nothing probed"
            );
            results.extend(calls.iter().map(|call| run(call)));
            outcomes.push(results);
        }
        jit::install_mode(Mode::Off);
    });
    assert_eq!(outcomes[0], outcomes[1]);
}

/// A closure call compiled code runs as an inlined frame has no frame of its own until
/// something needs it. Each program below makes the call need one after it has run without:
/// an error or a warning the callee raises, a value of another type than the callee's code
/// expects, `substitute`, `missing`, `sys.call` and `sys.function` in the callee, a
/// superassignment, and a function the callee looks up being replaced. The frame the call
/// gets then must be the one tier 0 would have given it, with every formal still bound to
/// its argument: a formal the callee never read stays unevaluated.
#[test]
fn inlined_frames_agree_with_tier_zero() {
    let programs: &[(&str, &str, &[&str])] = &[
        (
            "callee(1L, 2)",
            "rate <- 2
             callee <- function(x, k) { if (x > 90L) stop('too big: ', x); y <- x * k * rate; y + 1 }
             caller <- function(n) { s <- 0; i <- 0L; while (i < n) { i <- i + 1L; s <- s + callee(i, 2) }; s }",
            &[
                "caller(80L)",
                "caller(100L)",
                "caller(80L)",
                "rate <- 3L",
                "caller(80L)",
                "rate <- c(1, 2)",
                "caller(3L)",
                "rate <- 'a'",
                "caller(3L)",
                "rate <- 2",
                "caller(80L)",
            ],
        ),
        (
            "callee(1L, 2)",
            "callee <- function(x, d) { if (x > 90L) warning('big ', x); if (x > 95L) return(sys.call()); x / d }
             caller <- function(n) { s <- 0; i <- 0L; while (i < n) { i <- i + 1L; s <- s + callee(i, 2) }; s }",
            &[
                "caller(80L)",
                "caller(93L)",
                "caller(80L)",
            ],
        ),
        (
            "callee(1L, stop('never forced'))",
            "callee <- function(x, unused) {
               if (x > 90L) return(list(substitute(x), missing(unused), substitute(unused), nargs(), sys.function()))
               x + 1L
             }
             caller <- function(n) {
               s <- 0L; i <- 0L
               while (i < n) { i <- i + 1L; r <- callee(i * 1L, stop('never forced')); if (is.list(r)) return(r); s <- s + r }
               s
             }",
            &["caller(80L)", "caller(100L)", "caller(80L)"],
        ),
        (
            "middle(1L, 2)",
            "base <- 10
             inner <- function(a) { if (a > 180) stop('inner fails at ', a); a + base }
             middle <- function(x, k) { if (x < 0L) stop('negative'); t <- inner(x * k); t * 2 }
             caller <- function(n) { s <- 0; i <- 0L; while (i < n) { i <- i + 1L; s <- s + middle(i, 2) }; s }",
            &[
                "caller(80L)",
                "caller(100L)",
                "caller(80L)",
                "base <- 20L",
                "caller(80L)",
                "inner <- function(a) a - 1",
                "caller(80L)",
            ],
        ),
        (
            "callee(1L, 2)",
            "make <- function(step) { count <- 0; function(x, k) { if (x > 90L) count <<- count + 1; x * k + step } }
             callee <- make(3)
             caller <- function(n) { s <- 0; i <- 0L; while (i < n) { i <- i + 1L; s <- s + callee(i, 2) }; s }",
            &[
                "caller(80L)",
                "caller(100L)",
                "environment(callee)$count",
                "callee <- make(5)",
                "caller(80L)",
                "caller(100L)",
                "environment(callee)$count",
            ],
        ),
        (
            "callee(1L, 2)",
            "callee <- function(x, k) { if (x < 0L) stop('negative'); x * k }
             caller <- function(n, k) { s <- 0; i <- 0L; while (i < n) { i <- i + 1L; s <- s + callee(i, k) }; s }",
            &[
                "caller(80L, 2)",
                "caller(80L, 2L)",
                "caller(80L, 2)",
                "caller(3L, c(1, 2))",
                "caller(3L, 'a')",
                "caller(3L)",
                "caller(0L)",
                "caller(80L, 2)",
            ],
        ),
        (
            "callee(c(1, 2, 3), 2L)",
            "callee <- function(v, i) { if (i < 1L) stop('low'); w <- v; w[[i]] <- 0; w[[1L]] + v[[i]] }
             caller <- function(n) { v <- c(1, 2, 3); s <- 0; i <- 0L; while (i < n) { i <- i + 1L; s <- s + callee(v, 1L + i %% 3L) }; s + sum(v) }",
            &["caller(80L)", "caller(81L)"],
        ),
        (
            "callee(1L)",
            "callee <- function(x, k = 2, label = NULL, extra = stop('never')) {
               if (x > 90L) return(list(missing(k), missing(label), missing(extra), nargs(), sys.call(), k, label))
               if (is.null(label)) x * k else 0
             }
             caller <- function(n) {
               s <- 0; i <- 0L
               while (i < n) { i <- i + 1L; r <- callee(i); if (is.list(r)) return(r); s <- s + r + callee(k = 3, x = i) }
               s
             }",
            &["caller(80L)", "caller(100L)", "caller(80L)"],
        ),
        (
            "callee(1L)",
            "callee <- function(x, twice = x * 2L, unset) {
               if (x > 95L) return(unset)
               if (x > 90L) return(list(twice, missing(twice), missing(unset), substitute(twice), nargs()))
               x + 1L
             }
             caller <- function(n) {
               s <- 0L; i <- 0L
               while (i < n) { i <- i + 1L; r <- callee(x = i); if (is.list(r)) return(r); s <- s + r }
               s
             }
             outer <- function(n) tryCatch(caller(n), error = function(e) conditionMessage(e))",
            &["caller(80L)", "caller(93L)", "caller(80L)", "outer(100L)", "caller(80L)"],
        ),
    ];
    let mut outcomes = Vec::new();
    let mut inlined = 0;
    with_interpreter(|| unsafe {
        for mode in [Mode::Off, Mode::Stress] {
            jit::install_mode(mode);
            let mut results = Vec::new();
            for (warm, setup, calls) in programs {
                run(setup);
                // The callee is inlined from the code and the types its own calls left.
                for _ in 0..3 {
                    results.push(run(warm));
                }
                let first = calls.first().copied().unwrap_or("caller(80L)");
                results.push(run(first));
                results.push(run(first));
                if mode == Mode::Stress
                    && let Ok(caller) = eval::eval(
                        lower::parse_text("caller", "<test>")
                            .map(|parsed| parsed.element(0))
                            .unwrap_or(values::nil()),
                        values::global_env(),
                    )
                {
                    inlined += usize::from(jit::inlined_frames(caller) > 0);
                }
                results.extend(calls.iter().map(|call| run(call)));
            }
            outcomes.push(results);
        }
        jit::install_mode(Mode::Off);
    });
    assert_eq!(outcomes[0], outcomes[1]);
    // A planner that inlined none of the calls would agree trivially.
    assert!(inlined >= 6, "only {inlined} callers inlined a frame");
}

/// A compiled body's call of a closure it does not inline is a tier-0 step that enters the
/// callee in place and stops when the callee returns to it, so the code after the call stays
/// compiled. Each callee assigns a formal or loops, which keeps it from being inlined, and
/// each program leaves the call another way: a plain return, an error past the caller, an
/// error a handler in an outer call catches, a `break` and a `next` raised by forcing an
/// argument inside the callee, an `on.exit` handler, a callee that looks at and assigns into
/// the caller's frame, and recursion. Once a program's code has settled, a call that raises
/// nothing may not leave compiled code at all.
#[test]
fn stepped_closure_calls_agree_with_tier_zero() {
    let programs: &[(&str, &[&str], &str)] = &[
        (
            "callee <- function(x, k = NULL) { if (is.null(k)) k <- 2L; x * k }
             caller <- function(n) { s <- 0L; i <- 0L; while (i < n) { i <- i + 1L; s <- s + callee(i) }; s }",
            &["caller(50L)"],
            "caller(30L)",
        ),
        (
            "callee <- function(x, k = NULL) { if (is.null(k)) k <- 2L; if (x > 40L) stop('too big: ', x); x * k }
             caller <- function(n) { s <- 0L; i <- 0L; while (i < n) { i <- i + 1L; s <- s + callee(i) }; s }
             outer <- function(n) tryCatch(caller(n), error = function(e) conditionMessage(e))",
            &["caller(30L)", "caller(50L)", "outer(50L)", "outer(30L)"],
            "caller(30L)",
        ),
        (
            "callee <- function(x, action) { x <- x + 0L; if (x > 40L) action; x }
             caller <- function(n) { s <- 0L; i <- 0L; while (i < n) { i <- i + 1L; s <- s + callee(i, break) }; c(s, i) }",
            &["caller(30L)", "caller(50L)"],
            "caller(30L)",
        ),
        (
            "callee <- function(x, action) { x <- x + 0L; if (x %% 7L == 0L) action; x }
             caller <- function(n) { s <- 0L; i <- 0L; while (i < n) { i <- i + 1L; s <- s + callee(i, next) }; c(s, i) }",
            &["caller(30L)", "caller(50L)"],
            "caller(6L)",
        ),
        (
            "count <- 0L
             callee <- function(x) { on.exit(count <<- count + 1L); t <- 0L; for (j in 1:3) t <- t + x; t }
             caller <- function(n) { s <- 0L; i <- 0L; while (i < n) { i <- i + 1L; s <- s + callee(i) }; s }",
            &["caller(30L)", "count"],
            "caller(30L)",
        ),
        (
            "seen <- 0L
             callee <- function(x) { x <- x * 2L; seen <<- x; if (x > 80L) return(list(sys.call(), nargs())); x }
             caller <- function(n) {
               s <- 0L; i <- 0L
               while (i < n) { i <- i + 1L; r <- callee(i); if (is.list(r)) return(list(r, seen, s)); s <- s + r + seen }
               s
             }",
            &["caller(30L)", "caller(50L)"],
            "caller(30L)",
        ),
        (
            "fib <- function(n) if (n < 2L) n else fib(n - 1L) + fib(n - 2L)
             caller <- function(n) { s <- 0L; i <- 0L; while (i < n) { i <- i + 1L; s <- s + fib(i %% 12L) }; s }",
            &["caller(30L)", "fib(15L)"],
            "caller(30L)",
        ),
        // Compiled code reads `node$left` for the own call's frame push, which takes that
        // value only where the argument would be read at once, and declines anything but a
        // plain list holding the exact name: a classed node's method runs, a partial name
        // matches, an environment's binding is read, and a promise is never forced early.
        (
            "`$.boxed` <- function(x, name) if (name == 'kind') 'num' else 100
             leaf <- function(v) list(kind = 'num', value = v)
             env <- as.environment(list(kind = 'add', left = leaf(7), right = leaf(8)))
             boxed <- list(kind = 'num', value = 5); class(boxed) <- 'boxed'
             loud <- list(left = 1, right = 2); class(loud) <- 'loud'
             `$.loud` <- function(x, name) { seen <<- c(seen, name); 1 }
             seen <- NULL
             plain <- list(kind = 'add', left = list(kind = 'neg', inner = leaf(2)), right = leaf(4))
             odd <- list(
               list(kind = 'add', left = leaf(10), left = leaf(20), right = leaf(3)),
               list(kind = 'add', left = boxed, right = env),
               list(kind = 'neg', inner = list(kind = 'add', left_side = leaf(4), right = leaf(5))))
             evaluate <- function(node) switch(node$kind,
               num = node$value,
               neg = -evaluate(node$inner),
               add = evaluate(node$left) + evaluate(node$right))
             first <- function(a, b) a
             lazy <- function(node) first(node$left, node$right)",
            &[
                "lazy(plain)",
                "lazy(plain)",
                "evaluate(odd[[1L]])",
                "evaluate(odd[[2L]])",
                "evaluate(odd[[3L]])",
                "lazy(loud)",
                "seen",
            ],
            "evaluate(plain)",
        ),
        // Compiled code computes arithmetic and comparisons on the caller's variables for the
        // push, and leaves it what may warn or keep an `NA` or `NaN` payload: an overflow, an
        // `NA` or `NaN` operand, `%%` on a double or a negative integer.
        (
            "callee <- function(a, b, c, d, e, f) if (e) c(a, b, c, d, f) else c(d, c, b, a, f)
             caller <- function(n, y) {
               s <- 0; i <- 0L
               while (i < n) { i <- i + 1L; s <- s + sum(callee(i + y, i * 2L, i / y, y %% i, i < y, y - 1)) }
               s
             }",
            &[
                "caller(30L, 2.5)",
                "caller(30L, NA_integer_)",
                "caller(30L, NaN)",
                "caller(30L, -7L)",
                "caller(30L, Inf)",
                "caller(30L, .Machine$integer.max)",
                "caller(30L, 1e300)",
            ],
            "caller(30L, 2L)",
        ),
    ];
    syntax::testing::enable_invariants();
    let mut outcomes = Vec::new();
    with_interpreter(|| unsafe {
        for mode in [Mode::Off, Mode::Stress] {
            jit::install_mode(mode);
            let mut results = Vec::new();
            for (index, (setup, calls, steady)) in programs.iter().enumerate() {
                run(setup);
                for _ in 0..3 {
                    results.push(run(steady));
                }
                results.extend(calls.iter().map(|call| run(call)));
                for _ in 0..20 {
                    results.push(run(steady));
                }
                let before = jit::deoptimizations();
                for _ in 0..20 {
                    results.push(run(steady));
                }
                assert_eq!(
                    jit::deoptimizations(),
                    before,
                    "program {index} still leaves compiled code"
                );
                interp::heap().update_policy(|policy| policy.stress = GcStress::EveryAllocation);
                results.push(run(steady));
                interp::heap().update_policy(|policy| policy.stress = GcStress::Off);
            }
            outcomes.push(results);
        }
        jit::install_mode(Mode::Off);
    });
    assert_eq!(outcomes[0], outcomes[1]);
}

/// Every mix of argument kinds agrees across the tiers under `enable_invariants()`. The sites
/// pass up to three arguments, each a variable in the caller's slots, code on them or a
/// constant, and the callee keeps the arguments in order. Beside each one, a callee with a
/// defaulted formal, an argument the callee never forces, and an error raised while forcing an
/// argument take the generic push from the same site.
#[test]
fn argument_kinds_agree_across_tiers() {
    let kinds = ["v", "(v + 2L)", "7L"];
    let formals = ["a", "b", "c"];
    let mut programs = Vec::new();
    for arity in 0..=3u32 {
        for mix in 0..3usize.pow(arity) {
            let arguments: Vec<String> = (0..arity as usize)
                .map(|index| {
                    kinds[mix / 3usize.pow(index as u32) % 3].replace('v', &format!("v{index}"))
                })
                .collect();
            let used = &formals[..arity as usize];
            let body = if arity == 0 {
                "t <- 1L; t".to_owned()
            } else {
                format!("t <- 0L; t <- t + {}; t * 10L + a", used.join(" * 3L + "))
            };
            programs.push(format!(
                "callee <- function({formals}) {{ {body} }}
                 caller <- function(n) {{
                   s <- 0L; i <- 0L; v0 <- 1L; v1 <- 2L; v2 <- 3L
                   while (i < n) {{ i <- i + 1L; v0 <- v0 + 1L; s <- s + callee({arguments}) }}
                   s
                 }}",
                formals = used.join(", "),
                arguments = arguments.join(", "),
            ));
        }
    }
    let rebinds = [
        "callee <- function(a, b = 5L, c = 6L) a + b + c",
        "callee <- function(a, b, c) 1L",
        "callee <- function(a, b, c) { if (a > 20L) stop('large ', a); a }",
    ];
    syntax::testing::enable_invariants();
    let mut outcomes = Vec::new();
    with_interpreter(|| unsafe {
        for mode in [Mode::Off, Mode::Stress] {
            jit::install_mode(mode);
            let mut results = Vec::new();
            for program in &programs {
                run(program);
                for _ in 0..25 {
                    results.push(run("caller(30L)"));
                }
                for rebind in rebinds {
                    run(rebind);
                    results.push(run("caller(30L)"));
                }
                interp::heap().update_policy(|policy| policy.stress = GcStress::EveryAllocation);
                results.push(run(program));
                results.push(run("caller(30L)"));
                interp::heap().update_policy(|policy| policy.stress = GcStress::Off);
            }
            outcomes.push(results);
        }
        jit::install_mode(Mode::Off);
    });
    assert_eq!(outcomes[0], outcomes[1]);
}

/// A callee tier 1 refuses stays in tier 0 while the loop that calls it compiles. The compiled
/// loop enters it in place on every iteration, and the callee's return must come back to the
/// compiled code rather than run the rest of the caller in tier 0. `wrap` takes `...` so that
/// compiled code does not run it without entering it.
#[test]
fn a_compiled_loop_enters_a_tier_zero_callee_in_place() {
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::On);
        let back_edges = interp::bytecode::tier().map_or(0, |tier| tier.back_edge_threshold);
        run("wrap <- function(x, ...) is.null(x)
             caller <- function(n) { s <- 0L; i <- 0L; while (i < n) { i <- i + 1L; if (!wrap(i)) s <- s + i }; s }");
        let n = i64::from(back_edges) + 2_000;
        assert_eq!(
            run(&format!("caller({n}L)")),
            format!("{}L", n * (n + 1) / 2)
        );
        assert!(has_compiled_code("caller"), "caller did not compile");
        assert!(!has_compiled_code("wrap"), "wrap compiled");
        let before = jit::deoptimizations();
        assert_eq!(run("caller(1000L)"), "500500L");
        assert_eq!(
            jit::deoptimizations(),
            before,
            "the call left compiled code"
        );
        jit::install_mode(Mode::Off);
    });
}

/// A caller that passes one of its own formals on to an inlined call before reading it must
/// leave the formal's promise unforced until the callee reads it, through every inlined call
/// the variable travels. Each program forces the promise at a point only laziness explains: a
/// callee that reads the formal on some calls only, a variable reassigned between the call and
/// the caller's own read, a promise with an effect, a missing argument, and an argument that
/// raises. Compiled code that cannot take such a variable without running code leaves for
/// tier 0, and it must stop doing so on every call: each program ends with a call repeated
/// until its compiled code has settled, and from then on the call may not leave compiled code
/// at all. The oracle case `jit__inlined_frames_lazy_arguments` covers what needs base R: a
/// promise that looks at the frames it is forced under, and `assign` into the caller.
#[test]
fn inlined_frames_keep_passed_formals_lazy() {
    let programs: &[(&str, &str, &[&str], &str)] = &[
        (
            "{ v <- 1; caller(v, 1L) }",
            "v <- 1
             bump <- function() v <<- v + 100
             inner <- function(y, c) { if (c < 0L) stop('negative: ', c); if (c > 0L) y else 0 }
             middle <- function(x, c) { if (c < 0L) stop('negative: ', c); inner(x, c) + 0 }
             caller <- function(a, c) { r <- middle(a, c); bump(); r + a }",
            &[
                "{ v <- 1; caller(v, 0L) }",
                "{ v <- 1; caller(v, 1L) }",
                "{ s <- 0; for (i in 1:60) { v <- 1; s <- s + caller(v, i %% 2L) }; s }",
                "caller(v, -1L)",
                "caller(stop('a forced'), 0L)",
                "caller(stop('a forced'), 1L)",
                "caller(, 1L)",
            ],
            "{ v <- 1; caller(v, 1L) + caller(v, 0L) }",
        ),
        (
            "caller(FALSE)",
            "ignore <- function(y) 1
             middle <- function(x, flag, set) { ignore(x); if (flag) set(); x }
             caller <- function(flag) { v <- 1; set <- function() v <<- 99; middle(v, flag, set) }",
            &[
                "{ s <- 0; for (i in 1:60) s <- s + caller(FALSE); s }",
                "caller(TRUE)",
            ],
            "caller(FALSE) + caller(TRUE)",
        ),
        (
            "caller(2L, 3)",
            "callee <- function(x, k) { if (x < 0L) stop('negative'); x * k }
             caller <- function(i, k) { r <- callee(i, k); r + k }
             through <- function(i, k) caller(i, k)
             kk <- 4",
            &[
                "caller(2L, 3L)",
                "caller(2L, kk)",
                "caller(2L, kk + 1)",
                "through(2L, kk)",
                "through(2L, kk * 2)",
                "caller(2L, 'a')",
                "caller(2L)",
                "through(2L)",
                "{ s <- 0; for (i in 1:60) s <- s + caller(i, kk); s }",
                "{ s <- 0; for (i in 1:60) s <- s + through(i, kk); s }",
                "{ s <- 0; for (i in 1:60) s <- s + caller(i, kk + i); s }",
            ],
            "caller(2L, kk) + through(3L, kk) + caller(3L, kk + 1)",
        ),
        (
            "caller(1L, 2)",
            "callee <- function(x, unused) {
               if (x > 90L) return(list(missing(unused), substitute(unused), nargs()))
               x + 1L
             }
             caller <- function(i, u) { r <- callee(i, u); r }",
            &[
                "caller(1L, stop('never forced'))",
                "caller(100L, stop('never forced'))",
                "caller(100L)",
                "caller(1L)",
                "{ s <- 0L; for (i in 1:60) s <- s + caller(i, stop('never forced')); s }",
            ],
            "caller(1L, stop('never forced'))",
        ),
        (
            "caller(2L, 3)",
            "seen <- 0L
             callee <- function(x, k) { if (x < 0L) stop('negative'); if (x > 50L) x * k else x }
             caller <- function(i, k) callee(i, k)",
            &[
                "caller(2L, { seen <- seen + 1L; 3 })",
                "seen",
                "caller(60L, { seen <- seen + 1L; 3 })",
                "seen",
                "{ s <- 0; for (i in 1:60) s <- s + caller(i + 20L, { seen <- seen + 1L; 3 }); s }",
                "seen",
            ],
            "caller(2L, { seen <- seen + 1L; 3 }) + caller(60L, { seen <- seen + 1L; 3 })",
        ),
    ];
    let mut outcomes = Vec::new();
    let mut inlined = 0;
    with_interpreter(|| unsafe {
        for mode in [Mode::Off, Mode::Stress] {
            jit::install_mode(mode);
            let mut results = Vec::new();
            for (index, (warm, setup, calls, steady)) in programs.iter().enumerate() {
                run(setup);
                for _ in 0..3 {
                    results.push(run(warm));
                }
                if mode == Mode::Stress
                    && let Ok(parsed) = lower::parse_text("caller", "<test>")
                    && let Ok(caller) = eval::eval(parsed.element(0), values::global_env())
                {
                    inlined += usize::from(jit::inlined_frames(caller) > 0);
                }
                results.extend(calls.iter().map(|call| run(call)));
                for _ in 0..100 {
                    results.push(run(steady));
                }
                let before = jit::deoptimizations();
                for _ in 0..100 {
                    results.push(run(steady));
                }
                assert_eq!(
                    jit::deoptimizations(),
                    before,
                    "program {index} still leaves compiled code on every call"
                );
            }
            outcomes.push(results);
        }
        jit::install_mode(Mode::Off);
    });
    assert_eq!(outcomes[0], outcomes[1]);
    // A planner that inlined none of the calls would agree trivially.
    assert!(inlined >= 3, "only {inlined} callers inlined a frame");
}

/// A calling handler does not stop an inlined call: the call runs without its frame however
/// often a handler is established around it. What a handler sees of a condition signalled
/// inside an inlined call needs base R, so the oracle case `jit__inlined_frames_under_handlers`
/// pins it.
#[test]
fn inlined_frames_run_under_calling_handlers() {
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run("first <- function(x) { if (x < 0) stop('negative'); x + 1 }
             second <- function(x) { if (x < 0) stop('negative'); x * 2 }
             third <- function(x) { if (x < 0) stop('negative'); x - 3 }
             fourth <- function(x) { if (x < 0) stop('negative'); x / 4 }
             often <- function(x) first(x) + second(x) + third(x) + fourth(x)
             handled <- function(f) {
               .Internal(.addCondHands('warning', list(function(w) NULL), globalenv(), NULL, TRUE))
               f(1)
             }");
        for callee in ["first", "second", "third", "fourth"] {
            run(&format!("for (i in 1:5) {callee}(1)"));
        }
        let frames = || {
            let parsed = lower::parse_text("often", "<test>").ok()?;
            let function = eval::eval(parsed.element(0), values::global_env()).ok()?;
            Some(jit::inlined_frames(function))
        };
        let expected = run("often(1)");
        for _ in 0..3 {
            assert_eq!(run("often(1)"), expected);
        }
        assert_eq!(frames(), Some(4), "the caller inlines its four calls");

        let before = jit::deoptimizations();
        for _ in 0..200 {
            assert_eq!(run("handled(often)"), expected);
        }
        assert_eq!(frames(), Some(4), "a handler costs no frame");
        assert_eq!(
            jit::deoptimizations(),
            before,
            "a handler makes no inlined call leave"
        );

        // A callee's rare branch leaves compiled code from inside the inlined call, with or
        // without a handler around it.
        assert_eq!(run("often(-1)"), run("first(-1)"));
        assert_eq!(run("handled(function(x) often(-x))"), run("first(-1)"));
        assert!(jit::deoptimizations() > before);
        jit::install_mode(Mode::Off);
    });
}

/// A body stops leaving compiled code once it has left on most of its entries, after 16 exits
/// for each reason. Where an inlined call needs its frame every time, as a class test that
/// always takes the branch its callee's profile never saw, the body recompiles with the callee
/// called in tier 0. Where an error unwinds through the body on every call, as under a
/// `tryCatch` that catches one each time, the code is retired and the body runs in tier 0: the
/// caller is counted once for its inlined callee and once for itself, and the callee once.
#[test]
fn a_body_that_leaves_on_every_call_is_retired() {
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run(
            "kind <- function(x) { if (x < 0) return('negative'); 'other' }
             test <- function(x) { if (x < 0) return(TRUE); FALSE }
             classify <- function(x) { label <- kind(x); if (test(x)) label else 'none' }
             raise <- function(x) { if (x < 0) stop('negative'); x }
             failing <- function(x) { value <- raise(x); value + 1 }",
        );
        for callee in ["kind", "test", "raise"] {
            run(&format!("for (i in 1:5) {callee}(1)"));
        }
        for (caller, most, retired) in [("classify", 16, false), ("failing", 48, true)] {
            for _ in 0..3 {
                run(&format!("{caller}(1)"));
            }
            assert!(has_compiled_code(caller), "{caller} compiles");
            let expected = run(&format!("{caller}(-1)"));
            let before = jit::deoptimizations();
            for _ in 0..500 {
                assert_eq!(run(&format!("{caller}(-1)")), expected);
            }
            let left = jit::deoptimizations() - before;
            assert!(
                left <= most,
                "{caller} left compiled code {left} times in 500 calls"
            );
            assert_eq!(has_compiled_code(caller), !retired, "{caller}");
        }
        jit::install_mode(Mode::Off);
    });
}

/// A compiled body calls a builtin without asking whether a handler is established, and a
/// builtin that has a condition to signal under a calling handler leaves compiled code so that
/// tier 0 signals it under the body's frame. A handler alone therefore costs no exit. A body
/// whose builtin warns under a handler on every call stops being inlined after 16 such calls,
/// and after 16 more on its own it recompiles with that call as tier 0's step, which signals
/// in place. What the handler sees needs base R, so the oracle case
/// `jit__builtin_conditions_from_compiled_code` pins it.
#[test]
fn a_builtin_that_warns_under_a_handler_on_every_call_becomes_a_step() {
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run("count <- function(text) { parsed <- as.integer(text); if (is.na(parsed)) 0L else parsed + 1L }
             handled <- function(text) {
               .Internal(.addCondHands('warning', list(function(w) NULL), globalenv(), NULL, TRUE))
               count(text)
             }");
        for _ in 0..3 {
            run("count('7')");
        }
        assert!(has_compiled_code("count"), "count compiles");

        let before = jit::deoptimizations();
        let expected = run("count('7')");
        for _ in 0..200 {
            assert_eq!(run("handled('7')"), expected);
        }
        assert_eq!(
            jit::deoptimizations(),
            before,
            "a handler makes no builtin call leave"
        );

        let expected = run("handled('seven')");
        assert!(expected.starts_with("0L"), "{expected}");
        let before = jit::deoptimizations();
        for _ in 0..500 {
            assert_eq!(run("handled('seven')"), expected);
        }
        let left = jit::deoptimizations() - before;
        assert!(
            (1..=48).contains(&left),
            "count left compiled code {left} times in 500 calls"
        );
        assert!(has_compiled_code("count"), "count recompiles");
        jit::install_mode(Mode::Off);
    });
}

/// Compiled code calls a builtin's direct entry with the builtin fixed when the body compiled,
/// after its own test that no argument is an object, an ALTREP vector or an environment.
/// Random bodies of positional builtin calls run in tier 0 and compiled, first on the plain
/// values they compiled for, then on classed values with methods, compact sequences,
/// environments, strings and `NULL`, which take the full call or raise an error.
#[test]
fn fuzz_builtin_entries_agree_with_tier_zero() {
    const ARGUMENTS: &[&str] = &[
        "2.5",
        "-7L",
        "TRUE",
        "NA",
        "NULL",
        "1:6",
        "c(3, 1, 2)",
        "'text'",
        "'12'",
        "c(a = 1L, b = 2L)",
        "money",
        "scope",
        "grid",
        "list(1, 'b')",
        "1e10",
        "-1",
    ];
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            run("money <- 12.75; class(money) <- 'money'
                 max.money <- function(..., na.rm = FALSE) 'max.money'
                 c.money <- function(...) 'c.money'
                 trunc.money <- function(x, ...) 'trunc.money'
                 length.money <- function(x) 99L
                 dim.money <- function(x) c(9L, 9L)
                 scope <- (function() environment())()
                 grid <- 1:4; dim(grid) <- c(2L, 2L)");
        }
        let mut compiled = 0;
        let mut runs = 0;
        for_each_seed(200, |seed| {
            let mut rng = SplitMix64(seed);
            let statements = (0..1 + rng.below(4))
                .map(|index| format!("v{index} <- {}", builtin_call(&mut rng, 2)))
                .collect::<Vec<_>>();
            let values = (0..statements.len())
                .map(|index| format!("v{index}"))
                .collect::<Vec<_>>()
                .join(", ");
            // Bodies with a loop keep the results of one pass in the boxes of the next.
            let body = statements.join("; ");
            let body = if rng.below(2) == 0 {
                format!("for (i in 1:3) {{ {body} }}")
            } else {
                format!("i <- 2L; {body}")
            };
            let setup = format!("body <- function(x, y) {{ {body}; list({values}) }}");
            let mut calls = vec!["body(1.5, 2L)".to_owned(); 4];
            for _ in 0..12 {
                let x = ARGUMENTS[rng.below(ARGUMENTS.len())];
                let y = ARGUMENTS[rng.below(ARGUMENTS.len())];
                calls.push(format!("body({x}, {y})"));
            }
            calls.push("body(1.5, 2L)".to_owned());
            let mut outcomes = Vec::new();
            // SAFETY: the interpreter is installed.
            unsafe {
                for (mode, stress) in [
                    (Mode::Off, GcStress::Off),
                    (Mode::Stress, GcStress::Off),
                    (Mode::Stress, GcStress::EveryAllocation),
                ] {
                    if stress != GcStress::Off && seed % 4 != 0 {
                        continue;
                    }
                    jit::install_mode(mode);
                    run(&setup);
                    let mut results = Vec::new();
                    for (index, call) in calls.iter().enumerate() {
                        results.push(run(call));
                        if index == 3 {
                            compiled += usize::from(
                                mode == Mode::Stress
                                    && stress == GcStress::Off
                                    && has_compiled_code("body"),
                            );
                            interp::heap().update_policy(|policy| policy.stress = stress);
                        }
                    }
                    interp::heap().update_policy(|policy| policy.stress = GcStress::Off);
                    outcomes.push(results);
                }
                jit::install_mode(Mode::Off);
            }
            runs += 1;
            for results in &outcomes[1..] {
                for (index, call) in calls.iter().enumerate() {
                    assert_eq!(
                        outcomes[0][index], results[index],
                        "seed {seed}, call {index} ({call}) of\n{setup}"
                    );
                }
            }
        });
        eprintln!("{compiled} of {runs} bodies compiled");
        assert!(
            runs < 50 || compiled * 2 > runs,
            "only {compiled} of {runs} bodies compiled"
        );
    });
}

/// A random positional call of a builtin with an entry of its own, for
/// [`fuzz_builtin_entries_agree_with_tier_zero`].
fn builtin_call(rng: &mut SplitMix64, depth: usize) -> String {
    const UNARY: &[&str] = &[
        "trunc",
        "as.integer",
        "as.double",
        "as.character",
        "sum",
        "prod",
        "dim",
        "length",
        "names",
        "abs",
        "floor",
        "is.na",
        "seq_len",
        "max",
        "min",
        "c",
        "range",
        "unclass",
    ];
    const BINARY: &[&str] = &["c", "max", "min", "sum", "prod", "range"];
    let argument = |rng: &mut SplitMix64| match rng.below(if depth == 0 { 4 } else { 6 }) {
        0 => "x".to_owned(),
        1 => "y".to_owned(),
        2 => "i".to_owned(),
        3 => "1.25".to_owned(),
        _ => builtin_call(rng, depth - 1),
    };
    if rng.below(2) == 0 {
        let name = UNARY[rng.below(UNARY.len())];
        format!("{name}({})", argument(rng))
    } else {
        let name = BINARY[rng.below(BINARY.len())];
        format!("{name}({}, {})", argument(rng), argument(rng))
    }
}

/// An instruction whose native form keeps handing it to tier 0 is recompiled as tier 0's step,
/// and the rest of the body stays compiled. `pick` reads `x[i]` natively until every call
/// reads past the end, which only tier 0 answers; `total` does the same on every iteration of
/// its loop, where the body's entries say nothing and the loop's index measures how close
/// together the hand-offs are; `add` overflows on every call, which only tier 0 warns about.
#[test]
fn an_instruction_that_keeps_leaving_becomes_a_step() {
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run("x <- c(3L, 5L, 8L)
             big <- 2147483647L
             pick <- function(x, i) { v <- x[i]; n <- 0L; for (k in 1:2) n <- n + k; v + n }
             total <- function(x, n) { s <- 0L; for (k in 1:n) { v <- x[k]; if (!is.na(v)) s <- s + v }; s }
             add <- function(a, b) { s <- a + b; n <- 0L; for (k in 1:2) n <- n + k; s + n }");
        for (warm, storm, most) in [
            ("pick(x, 2L)", "pick(x, 9L)", 40),
            ("total(x, 3L)", "total(x, 2000L)", 40),
            ("add(1L, 2L)", "add(big, 1L)", 40),
        ] {
            let name = warm.split('(').next().unwrap_or(warm);
            for _ in 0..5 {
                run(warm);
            }
            assert!(has_compiled_code(name), "{name} compiles");
            let before = jit::deoptimizations();
            for _ in 0..5 {
                run(warm);
            }
            assert_eq!(jit::deoptimizations(), before, "{name} stays compiled");

            jit::install_mode(Mode::Off);
            let expected = run(storm);
            jit::install_mode(Mode::Stress);
            let before = jit::deoptimizations();
            for _ in 0..300 {
                assert_eq!(run(storm), expected, "{storm}");
            }
            let left = jit::deoptimizations() - before;
            assert!(
                (16..=most).contains(&left),
                "{name} left compiled code {left} times"
            );
            assert!(has_compiled_code(name), "{name} recompiles");
            assert_eq!(run(warm), {
                jit::install_mode(Mode::Off);
                let value = run(warm);
                jit::install_mode(Mode::Stress);
                value
            });
        }
        jit::install_mode(Mode::Off);
    });
}

/// An instruction that has no step to fall back on and keeps leaving ends the body's compiled
/// code: a `for` over an empty sequence binds its variable to `NULL`, which only tier 0 does.
#[test]
fn a_body_whose_loop_keeps_starting_empty_is_refused() {
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run("x <- c(3L, 5L, 8L)
             none <- x[0L]
             sum_of <- function(v) { s <- 0L; for (e in v) s <- s + e; s }");
        for _ in 0..5 {
            run("sum_of(x)");
        }
        assert!(has_compiled_code("sum_of"), "sum_of compiles");
        let before = jit::deoptimizations();
        for _ in 0..300 {
            assert_eq!(run("sum_of(none)"), "0L");
        }
        let left = jit::deoptimizations() - before;
        assert!(
            (16..=32).contains(&left),
            "sum_of left compiled code {left} times"
        );
        assert!(!has_compiled_code("sum_of"), "sum_of is refused");
        assert_eq!(run("sum_of(x)"), "16L");
        jit::install_mode(Mode::Off);
    });
}

/// A `for` loop over a sequence whose elements have no unboxed form (strings, a vector with
/// names or a class, a factor) runs compiled: its start prepares the sequence as tier 0 does
/// and its step reads each element with tier 0's reader, so no sequence with an element
/// leaves compiled code. A loop over no elements binds `NULL`, which only tier 0 does.
#[test]
fn loops_over_boxed_sequences_agree_with_tier_zero() {
    let calls = [
        "count(tags)",
        "gathered(tags)",
        "last(tags)",
        "gathered(named)",
        "last(named)",
        "gathered(dated)",
        "last(dated)",
        "count(level)",
        "gathered(level)",
        "gathered(pieces)",
        "last(pieces)",
        "gathered(1:3)",
        "last(seq_len(4L))",
        "gathered(c(TRUE, NA))",
        "gathered(2.5)",
    ];
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run("tags <- c('a', 'bb', 'ccc')
             named <- c(a = 1, b = 2.5, c = 4)
             dated <- c(10, 20); class(dated) <- 'Date'
             level <- c(2L, 1L, 2L); attr(level, 'levels') <- c('bb', 'high'); class(level) <- 'factor'
             pieces <- list('x', 2L, 3.5)
             count <- function(v) { n <- 0L; for (e in v) if (e == 'bb') n <- n + 10L else n <- n + length(e); n }
             gathered <- function(v) { out <- NULL; for (e in v) out <- c(out, e); out }
             last <- function(v) { for (e in v) kept <- e; kept }");
        for name in ["count", "gathered", "last"] {
            for _ in 0..12 {
                run(&format!("{name}(tags)"));
            }
            assert!(has_compiled_code(name), "{name} compiles");
        }
        jit::install_mode(Mode::Off);
        let expected: Vec<String> = calls.iter().map(|call| run(call)).collect();
        assert_eq!(expected[0], "12L");
        assert_eq!(expected[8], "c(\"high\", \"bb\", \"high\")");
        let empty = run("gathered(tags[0L])");
        jit::install_mode(Mode::Stress);
        let before = jit::deoptimizations();
        for _ in 0..3 {
            for (call, expected) in calls.iter().zip(&expected) {
                assert_eq!(&run(call), expected, "{call}");
            }
        }
        assert_eq!(
            jit::deoptimizations(),
            before,
            "a loop over elements stays compiled"
        );
        for _ in 0..300 {
            assert_eq!(run("gathered(tags[0L])"), empty);
            assert_eq!(run("gathered(NULL)"), empty);
        }
        let left = jit::deoptimizations() - before;
        assert!(
            (16..=32).contains(&left),
            "gathered left compiled code {left} times"
        );
        assert_eq!(run("gathered(tags)"), expected[1]);
        jit::install_mode(Mode::Off);
    });
}

/// Comparing strings and arithmetic on plain vectors run no R code, so a callee made of them
/// is inlined without a frame. An operand with a class may dispatch to a method, which needs
/// the callee's frame: the call leaves compiled code and tier 0 runs it.
#[test]
fn inlined_arithmetic_on_boxed_values_agrees_with_tier_zero() {
    let calls = [
        "total(kinds)",
        "scaled(v, 5L)",
        "total(c('a', NA))",
        "scaled(c(1L, NA), 3L)",
        "total(list('a', 'b'))",
        "total(list('a', tagged))",
        "scaled(tagged, 2L)",
        "total(kinds)",
        "scaled(v, 5L)",
    ];
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run("kinds <- c('a', 'b', 'a')
             v <- c(1, 2, 3)
             tagged <- 'b'; class(tagged) <- 'tagged'
             `==.tagged` <- function(e1, e2) TRUE
             `*.tagged` <- function(e1, e2) 40
             weight <- function(kind) if (kind == 'a') 1 else 2
             scale <- function(x, k) x * k + 1
             total <- function(kinds) { s <- 0; for (kind in kinds) s <- s + weight(kind); s }
             scaled <- function(x, n) { s <- 0; for (i in 1:n) s <- s + sum(scale(x, i)); s }");
        for warm in [
            "weight('a')",
            "scale(v, 2L)",
            "total(kinds)",
            "scaled(v, 5L)",
        ] {
            for _ in 0..5 {
                run(warm);
            }
        }
        jit::install_mode(Mode::Off);
        let expected: Vec<String> = calls.iter().map(|call| run(call)).collect();
        jit::install_mode(Mode::Stress);
        for name in ["total", "scaled"] {
            let closure = eval::eval(
                lower::parse_text(name, "<test>")
                    .map(|parsed| parsed.element(0))
                    .unwrap_or(values::nil()),
                values::global_env(),
            );
            assert!(
                closure.is_ok_and(|closure| jit::inlined_frames(closure) > 0),
                "{name} inlines its callee"
            );
        }
        let before = jit::deoptimizations();
        for _ in 0..5 {
            assert_eq!(run("total(kinds)"), expected[0]);
            assert_eq!(run("scaled(v, 5L)"), expected[1]);
        }
        assert_eq!(
            jit::deoptimizations(),
            before,
            "plain operands stay compiled"
        );
        for _ in 0..3 {
            for (call, expected) in calls.iter().zip(&expected) {
                assert_eq!(&run(call), expected, "{call}");
            }
        }
        jit::install_mode(Mode::Off);
    });
}

/// A hand-off that is rare among a loop's iterations keeps the instruction's native form:
/// one read in 200 is past the end, and each of them leaves.
#[test]
fn a_rare_hand_off_in_a_loop_keeps_its_native_form() {
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run("x <- c(3L, 5L, 8L)
             index <- rep(c(rep(2L, 199), 9L), 40)
             total <- function(x, index) { s <- 0L; for (k in seq_along(index)) { v <- x[index[k]]; if (!is.na(v)) s <- s + v }; s }
             near <- rep(2L, 50)");
        for _ in 0..5 {
            run("total(x, near)");
        }
        assert!(has_compiled_code("total"), "total compiles");
        jit::install_mode(Mode::Off);
        let expected = run("total(x, index)");
        jit::install_mode(Mode::Stress);
        for _ in 0..3 {
            let before = jit::deoptimizations();
            assert_eq!(run("total(x, index)"), expected);
            assert_eq!(
                jit::deoptimizations() - before,
                40,
                "each read past the end leaves once"
            );
        }
        jit::install_mode(Mode::Off);
    });
}

/// Random callers that loop over a call of a random three-formal closure. The callee computes
/// with its arguments and two globals, may pass a formal on to a second closure that reads it
/// past a threshold only, and past a threshold it does something only a real frame can answer
/// (an error, a warning, `sys.call`, `substitute`, `missing`, forcing its lazy third argument,
/// a superassignment, a local that changes type). The calls first stay below the threshold,
/// so the compiled caller runs the callee without a frame, then cross it, change an
/// argument's type, rebind a global, and pass the caller a promise with an effect, a missing
/// argument, and its own caller's formal. In half the programs the caller and `outer` take
/// `...` and the caller passes it on: to the callee, to a wrapper that collects and forwards
/// `...`, or to a wrapper whose formals receive it and pass them on by name.
#[test]
fn fuzz_inlined_frames_agree_with_tier_zero() {
    with_interpreter(|| {
        let (mut runs, mut inlined) = (0, 0);
        for_each_seed(150, |seed| {
            let mut rng = SplitMix64(seed);
            let (setup, calls) = inlined_program(&mut rng);
            let mut outcomes = Vec::new();
            // Every third seed runs the compiled caller a second time with a collection before
            // each allocation, alternating between the two stress modes: a deoptimization exit
            // allocates the frames it rebuilds while the values that go into them exist only in
            // the compiled code's registers.
            let stresses: &[GcStress] = match seed % 6 {
                0 => &[GcStress::Off, GcStress::EveryAllocation],
                3 => &[GcStress::Off, GcStress::Young],
                _ => &[GcStress::Off],
            };
            // SAFETY: the interpreter is installed.
            unsafe {
                jit::install_mode(Mode::Off);
                run(&setup);
                outcomes.push(calls.iter().map(|call| run(call)).collect::<Vec<_>>());
                for stress in stresses {
                    jit::install_mode(Mode::Stress);
                    run(&setup);
                    let mut results = Vec::new();
                    for (index, call) in calls.iter().enumerate() {
                        results.push(run(call));
                        if index != 4 {
                            continue;
                        }
                        if *stress == GcStress::Off
                            && let Ok(parsed) = lower::parse_text("caller", "<test>")
                            && let Ok(caller) = eval::eval(parsed.element(0), values::global_env())
                        {
                            inlined += usize::from(jit::inlined_frames(caller) > 0);
                        }
                        interp::heap().update_policy(|policy| policy.stress = *stress);
                    }
                    interp::heap().update_policy(|policy| policy.stress = GcStress::Off);
                    outcomes.push(results);
                }
                jit::install_mode(Mode::Off);
            }
            runs += 1;
            for results in &outcomes[1..] {
                for (index, call) in calls.iter().enumerate() {
                    assert_eq!(
                        outcomes[0][index], results[index],
                        "seed {seed}, call {index} ({call}) of\n{setup}"
                    );
                }
            }
        });
        // A planner that refused every call a frame would agree trivially. A replay of one seed
        // says nothing about the share.
        eprintln!("{inlined} of {runs} callers inlined a frame");
        assert!(
            runs < 50 || inlined * 4 > runs,
            "only {inlined} of {runs} callers inlined a frame"
        );
    });
}

/// The definitions of a random `callee` and `caller` and the calls that exercise them, for
/// [`fuzz_inlined_frames_agree_with_tier_zero`].
fn inlined_program(rng: &mut SplitMix64) -> (String, Vec<String>) {
    const FIRST: &[&str] = &[
        "x * y",
        "x + y * scale",
        "x - 1L",
        "y / 2",
        "x %% 3L",
        "x * x",
        "scale + y",
        "x + offset",
    ];
    const SECOND: &[&str] = &[
        "t + x",
        "t * 2",
        "t - y",
        "x",
        "t * scale",
        "offset - t",
        "inner(x, y)",
        "inner(x, z)",
        "inner(t, x) + inner(x, y)",
    ];
    const LAST: &[&str] = &[
        "t + u",
        "u",
        "t",
        "t * u + x",
        "if (x > 2L) t else u",
        "u - y",
    ];
    const RARE: &[&str] = &[
        "stop('failed at ', x)",
        "warning('odd ', x)",
        "return(list(sys.call()))",
        "return(list(substitute(y), substitute(z)))",
        "return(list(missing(z), nargs()))",
        "return(list(missing(y), missing(z), substitute(y)))",
        "return(list(sys.function()))",
        "return(list(z))",
        "return(list(x, y, t))",
        "seen <<- x",
        "t <- 'text'",
        "scale <<- 3L",
        "t <- z",
    ];
    const FORMALS: &[&str] = &[
        "x, y, z",
        "x, y, z",
        "x, y = 2, z = 3L",
        "x, y = x * 2L, z = NULL",
        "x, y = 1.5, z",
        "x, y, z = stop('default forced')",
    ];
    const FIRST_ARGUMENT: &[&str] = &["i", "i * 2L", "i + 1L", "n - i"];
    const SECOND_ARGUMENT: &[&str] = &["k", "2", "i * 0.5", "s", "3L"];
    const THIRD_ARGUMENT: &[&str] = &["stop('z forced')", "i", "k", "warning('z forced')", "s * 2"];
    let pick = |rng: &mut SplitMix64, items: &[&str]| items[rng.below(items.len())].to_owned();
    // An assigned formal is a local from then on: the frame a deoptimization builds must hold
    // the assigned value, not the argument, and the formal is no longer missing.
    const ASSIGNED: &[&str] = &[
        "x <- x + 1L",
        "y <- x",
        "y <- y * 2",
        "if (x %% 2L == 0L) y <- 5L",
        "z <- 4L",
        "if (x > 5L) x <- x - 1L",
    ];
    let threshold = 8 + rng.below(20);
    let mut body = Vec::new();
    // A local that shadows a global and is never assigned: after a deoptimization tier 0
    // must find its slot unbound and read the global, whatever a call inlined beside this
    // one left in the window the two share.
    if rng.chance(1, 2) {
        body.push("if (x < 0L) scale <- 0L".to_owned());
    }
    if rng.chance(1, 4) {
        body.push(pick(rng, ASSIGNED));
    }
    body.push(format!("t <- {}", pick(rng, FIRST)));
    if rng.chance(1, 4) {
        body.push(pick(rng, ASSIGNED));
    }
    if rng.chance(2, 3) {
        body.push(format!("if (x > {threshold}L) {}", pick(rng, RARE)));
    }
    body.push(format!("u <- {}", pick(rng, SECOND)));
    if rng.chance(1, 2) {
        body.push(format!("if (x > {}L) {}", threshold + 3, pick(rng, RARE)));
    }
    body.push(pick(rng, LAST));
    // A call that names its arguments or leaves a formal out binds the frame a
    // deoptimization builds from tier 0's own matching of the call, defaults included.
    let (first, second, third) = (
        pick(rng, FIRST_ARGUMENT),
        pick(rng, SECOND_ARGUMENT),
        pick(rng, THIRD_ARGUMENT),
    );
    let arguments = match rng.below(12) {
        0 | 1 => format!("{first}, {second}"),
        2 => format!("y = {second}, x = {first}"),
        3 => format!("{first}, z = {third}"),
        4 => format!("z = {third}, {first}, {second}"),
        5 => first.clone(),
        6 => format!("{first}, , {third}"),
        _ => format!("{first}, {second}, {third}"),
    };
    let formals = pick(rng, FORMALS);
    // An element of the compiled caller's `...` reaches the callee as its own argument, inside
    // a wrapper's `...`, or through a wrapper's formal that an inlined frame passes by name.
    const DOTS_ARGUMENTS: &[&str] = &[
        "2",
        "2, 3L",
        "scale, 4L",
        "{ seen <- seen + 1L; 2 }, offset",
        "2.5, z = stop('z forced')",
    ];
    let (dots, target) = match rng.below(6) {
        0 => (pick(rng, DOTS_ARGUMENTS), format!("callee({first}, ...)")),
        1 => (pick(rng, DOTS_ARGUMENTS), format!("gather({first}, ...)")),
        2 => (pick(rng, DOTS_ARGUMENTS), format!("via({first}, ...)")),
        _ => (String::new(), format!("callee({arguments})")),
    };
    let beside = match rng.below(3) {
        0 => "",
        1 => "s <- s + beside(i)\n",
        _ => "s <- s + beside(i) + inner(i, 1L)\n",
    };
    // A global that changes its type in the middle of the loop fails the callee's guard on
    // it in an iteration after the first, when the calls beside it have run and returned.
    let retype = if rng.chance(1, 2) {
        "if (i == 5L && is.double(scale)) scale <<- 2L\n"
    } else {
        ""
    };
    let setup = format!(
        "scale <- 2\noffset <- 5L\nseen <- 0L\n\
         inner <- function(a, b) {{\nif (a > {}L) return(b)\na\n}}\n\
         beside <- function(a) {{\nb <- a + 1L\nif (b > 1000000L) b <- 0L\nb * 2L\n}}\n\
         callee <- function({formals}) {{\n{}\n}}\n\
         gather <- function(a, ...) callee(a, ...)\n\
         via <- function(a, b, c) callee(a, b, c)\n\
         caller <- function(n, k, ...) {{\ns <- 0\ni <- 0L\nwhile (i < n) {{\ni <- i + 1L\n{retype}{beside}\
         r <- {target}\nif (is.list(r)) return(r)\ns <- s + r\n}}\ns\n}}\n\
         outer <- function(n, k, ...) caller(n, k, ...)\nbeside(1L)\nbeside(2L)",
        threshold + 1,
        body.join("\n")
    );
    let calls = [
        "callee(1L, 2, 3)",
        "callee(2L, 2, 3)",
        "callee(3L, 2, 3)",
        "caller(3L, 2)",
        "caller(3L, 2)",
        "caller(40L, 2)",
        "seen",
        "caller(3L, 2)",
        "caller(40L, 2)",
        "caller(3L, 2L)",
        "caller(3L, 'a')",
        "scale <- 3L",
        "caller(3L, 2)",
        "caller(40L, 2)",
        "offset <- 1.5",
        "caller(3L, 2)",
        "caller(40L, 2.5)",
        "seen",
        "scale",
        "caller(3L, scale * 1)",
        "caller(40L, { seen <- seen + 100L; 2 })",
        "seen",
        "outer(3L, 2)",
        "outer(40L, scale + 1)",
        "outer(40L, { seen <- seen + 100L; 2 })",
        "seen",
        "caller(3L)",
        "outer(40L)",
    ];
    let calls = calls.iter().map(|&call| match call.strip_suffix(')') {
        Some(head)
            if !dots.is_empty() && (call.starts_with("caller(") || call.starts_with("outer(")) =>
        {
            // The dots follow `k`, which a call of only `n` leaves empty.
            let gap = if head.contains(',') { "" } else { ", " };
            format!("{head}, {gap}{dots})")
        }
        _ => call.to_owned(),
    });
    (setup, calls.collect())
}

/// A loop that calls a function argument named like a global function compiles once. The call's
/// lookup stops at the frame, so the code holds no speculation on the global, which would fail
/// at every loop entry while the argument is a function and invalidate the code.
#[test]
fn a_loop_calling_an_argument_named_like_a_global_compiles_once() {
    let (value, compiles) = with_interpreter(|| unsafe {
        use heap::activity::{self, Counter};
        jit::install_mode(Mode::Stress);
        run("f <- function(x) x");
        run(
            "repeat_call <- function(n, f) { s <- 0L\ni <- 0L\nwhile (i < n) { s <- s + f(i)\ni <- i + 1L }\ns }",
        );
        activity::set_enabled(true);
        let before = activity::counter(Counter::JitCompiles);
        let value = run("repeat_call(30000L, function(x) 2L)");
        let compiles = activity::counter(Counter::JitCompiles) - before;
        activity::set_enabled(false);
        jit::install_mode(Mode::Off);
        (value, compiles)
    });
    assert_eq!(value, "60000L");
    assert!(
        compiles <= 2,
        "{compiles} compiles: the loop's code was invalidated"
    );
}

/// Compiled code calls an active binding at every read, as tier 0 does. The first compiled run
/// that meets the binding hands its activation to tier 0 once, after the load, and the body
/// compiled again loads the variable at each read, so calls after the first neither compile nor
/// deoptimize. The binding returns a new value at each call, so a reused value shows in the sum.
#[test]
fn active_bindings_are_called_at_every_compiled_read() {
    let mut calls = Vec::new();
    with_interpreter(|| unsafe {
        use heap::activity::{self, Counter};
        jit::install_mode(Mode::Stress);
        run("reads <- 0L");
        let bound = run(
            ".Internal(makeActiveBinding(quote(counted), function() { reads <<- reads + 1L; reads }, .Internal(environment(NULL))))",
        );
        assert!(!bound.starts_with("error"), "{bound}");
        run("active <- function(n) { s <- counted\nfor (i in 1:n) s <- s + counted\ns }");
        let integer = |text: String| -> i64 {
            text.trim_end_matches('L')
                .parse()
                .unwrap_or_else(|_| panic!("{text} is not an integer"))
        };
        activity::set_enabled(true);
        for _ in 0..5 {
            let compiles = activity::counter(Counter::JitCompiles);
            let deoptimizations = activity::counter(Counter::JitDeoptimizations);
            let before = integer(run("reads"));
            let value = integer(run("active(50L)"));
            let after = integer(run("reads"));
            calls.push((
                before,
                after,
                value,
                activity::counter(Counter::JitCompiles) - compiles,
                activity::counter(Counter::JitDeoptimizations) - deoptimizations,
            ));
        }
        activity::set_enabled(false);
        jit::install_mode(Mode::Off);
    });
    for (call, &(before, after, value, _, _)) in calls.iter().enumerate() {
        assert_eq!(
            after - before,
            51,
            "call {call} read the binding {} times",
            after - before
        );
        assert_eq!(value, (before + 1..=after).sum::<i64>(), "call {call}");
    }
    let compiles: u64 = calls.iter().map(|call| call.3).sum();
    let deoptimizations: u64 = calls.iter().map(|call| call.4).sum();
    assert!(compiles >= 1, "active never compiled");
    assert!(
        deoptimizations <= 1,
        "{deoptimizations} deoptimizations over five calls: {calls:?}"
    );
    for (call, row) in calls.iter().enumerate().skip(1) {
        assert_eq!(
            (row.3, row.4),
            (0, 0),
            "call {call} compiled or deoptimized: {calls:?}"
        );
    }
}

/// A profile summary counts a run without changing the paths it takes. Under the summary a loop
/// that calls a small closure and reads a list element gives the same value, counts each
/// closure call once whichever way it ran, and counts no builtin call for the element reads,
/// which stay on the inline path. The elements come from a list because that read allocates
/// nothing: the read of a numeric vector's element declines to the builtin whenever the heap
/// has no free cell at hand, which depends on the tests that ran before.
#[test]
fn a_summary_counts_calls_without_leaving_the_fast_paths() {
    const CALLS: u64 = 5000;
    for mode in [Mode::Off, Mode::Stress] {
        let (plain, summarized, closures, builtins) = with_interpreter(|| unsafe {
            use heap::activity::{self, Counter};
            jit::install_mode(mode);
            run("add <- function(a, b) a + b");
            run(
                "walk <- function(v, n) { s <- 0\ni <- 1L\nwhile (i <= n) { s <- add(s, v[[i]])\ni <- i + 1L }\ns }",
            );
            run(
                "values <- list(1, 2)\nk <- 0L\nwhile (k < 12L) { values <- c(values, values)\nk <- k + 1L }",
            );
            // Twice first, so tier 0 has quickened the body and the forced tier has compiled it.
            run("walk(values, 5000L)");
            let plain = run("walk(values, 5000L)");
            activity::set_enabled(true);
            let calls = |counter| activity::counter(counter);
            let closures = calls(Counter::ClosureCalls) + calls(Counter::InlinedCalls);
            let builtins = calls(Counter::BuiltinCalls);
            let summarized = run("walk(values, 5000L)");
            let closures = calls(Counter::ClosureCalls) + calls(Counter::InlinedCalls) - closures;
            let builtins = calls(Counter::BuiltinCalls) - builtins;
            activity::set_enabled(false);
            jit::install_mode(Mode::Off);
            (plain, summarized, closures, builtins)
        });
        assert_eq!(plain, summarized, "{mode:?}");
        assert_eq!(closures, CALLS + 1, "{mode:?}: closure calls counted");
        assert!(
            builtins < CALLS / 10,
            "{mode:?}: {builtins} builtin calls, so the element reads left the inline path"
        );
    }
}

/// A call that leaves compiled code from inside an inlined callee is counted once. Its inlined
/// entry counted it, so the frame the exit builds for tier 0 must not count it again.
#[test]
fn a_summary_counts_a_deoptimized_inlined_call_once() {
    let (value, inlined, counted, deoptimized) = with_interpreter(|| unsafe {
        use heap::activity::{self, Counter};
        jit::install_mode(Mode::Stress);
        run("pick <- function(x) { if (x < 0) stop('negative'); x + 1 }
             twice <- function(x) pick(x) + pick(x)");
        run("for (i in 1:5) pick(1)");
        for _ in 0..3 {
            run("twice(1)");
        }
        let inlined = lower::parse_text("twice", "<test>")
            .ok()
            .and_then(|parsed| eval::eval(parsed.element(0), values::global_env()).ok())
            .map_or(0, |function| jit::inlined_frames(function));
        activity::set_enabled(true);
        let calls =
            || activity::counter(Counter::ClosureCalls) + activity::counter(Counter::InlinedCalls);
        let (before, deoptimizations) = (calls(), jit::deoptimizations());
        let value = run("twice(-1)");
        let counted = calls() - before;
        let deoptimized = jit::deoptimizations() - deoptimizations;
        activity::set_enabled(false);
        jit::install_mode(Mode::Off);
        (value, inlined, counted, deoptimized)
    });
    assert_eq!(inlined, 2, "twice inlines its two calls");
    assert!(deoptimized > 0, "the rare branch never left compiled code");
    assert!(value.starts_with("error"), "{value}");
    // `twice`, the `pick` whose rare branch left compiled code, and nothing after the error.
    assert_eq!(counted, 2, "closure calls counted");
}

#[test]
fn formal_shadows_enclosing_function() {
    // `sum` names a base function, but the call must reach the function passed in its place.
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run("shadowing <- function(sum, n) {\nfor (i in 1:n) NULL\nsum(1, 2)\n}");
        let outcomes: Vec<String> = (0..4)
            .map(|_| run("shadowing(function(...) 99, 3L)"))
            .collect();
        jit::install_mode(Mode::Off);
        for outcome in outcomes {
            assert_eq!(outcome, "99");
        }
    });
}

#[test]
fn a_body_that_could_run_nothing_natively_never_records() {
    // The closures take `...` so that they are not wrappers, which compiled code, a top-level
    // loop's included, runs without entering. `oldClass` has no native form, so whatever its
    // profile, compiled code for `wrap` would hand its only call back to tier 0. It is refused
    // when its recording window would open, and never records. `twice` and `sum_of` do
    // arithmetic, so they record. `sum_of` then compiles, but one multiplication saves less
    // than entering compiled code costs, so `twice` is refused for good once it is hot and
    // keeps the feedback a compiled caller needs to inline it.
    with_interpreter(|| unsafe {
        use interp::bytecode::{PROFILE, profile};
        jit::install_mode(Mode::On);
        let threshold = interp::bytecode::tier().map_or(0, |tier| tier.entry_threshold);
        let window = interp::bytecode::recording_start(threshold);
        let profile_of = |name: &str| {
            let function = values::install(name)
                .and_then(|symbol| eval::eval(symbol, values::global_env()))
                .unwrap_or_else(|_| panic!("{name} is not defined"));
            let code = function.cdr();
            assert_eq!(
                code.kind(),
                heap::object::SexpType::Bytecode,
                "{name} has no byte code"
            );
            values::ints(code.cdr().element(PROFILE)).to_vec()
        };
        run(concat!(
            "wrap <- function(x, ...) oldClass(x)\n",
            "twice <- function(x, ...) x * 2\n",
            "sum_of <- function(x, ...) {\n",
            "  y <- x * 2 + 1; z <- y * y - x; (z - y) * (y + x) + z\n",
            "}",
        ));
        let ran = run(&format!(
            "for (i in 1:{}) {{ wrap(i); twice(i); sum_of(i) }}",
            window + 1
        ));
        assert_eq!(ran, "NULL");
        let (wrap, twice, sum_of) = (
            profile_of("wrap"),
            profile_of("twice"),
            profile_of("sum_of"),
        );
        assert_eq!(
            wrap[profile::TIER_STATE],
            -1,
            "wrap was not refused: {wrap:?} {twice:?} {window}"
        );
        assert_eq!(wrap[profile::RECORDING], 0, "wrap records");
        assert_eq!(twice[profile::RECORDING], 1, "twice does not record");
        assert_eq!(sum_of[profile::RECORDING], 1, "sum_of does not record");
        run(&format!(
            "for (i in 1:{threshold}) {{ wrap(i); twice(i); sum_of(i) }}"
        ));
        assert!(has_compiled_code("sum_of"), "sum_of did not compile");
        assert!(!has_compiled_code("wrap"), "wrap compiled");
        assert!(!has_compiled_code("twice"), "twice compiled");
        let twice = profile_of("twice");
        assert!(
            twice[profile::TIER_STATE] < 0 && twice[profile::RECORDING] == 0,
            "twice was not refused for good: {twice:?}"
        );
        jit::install_mode(Mode::Off);
    });
}

#[test]
fn a_hot_body_that_runs_rarely_waits_to_compile() {
    // `rare` reaches the entry threshold, but it makes one of every 201 closure calls, so its
    // expected calls cannot repay a compile: it is refused, not for good, and its count starts
    // over. A second refusal doubles the wait. Called back to back, the same body then
    // compiles. `rare` takes `...` for the reason `wrap` does above.
    with_interpreter(|| unsafe {
        use interp::bytecode::{PROFILE, profile};
        jit::install_mode(Mode::On);
        let threshold = interp::bytecode::tier().map_or(0, |tier| tier.entry_threshold);
        let profile_of = || {
            let function = values::install("rare")
                .and_then(|symbol| eval::eval(symbol, values::global_env()))
                .unwrap_or_else(|_| panic!("rare is not defined"));
            values::ints(function.cdr().cdr().element(PROFILE)).to_vec()
        };
        run("rare <- function(x, ...) { y <- x * 3 + 1; z <- y * y - x; (z - y) * (y + x) + z }");
        run("other <- function(x) { y <- x + 1; y }");
        run(&format!(
            "for (i in 1:{}) {{ for (j in 1:200) other(j); rare(i) }}",
            threshold + 1
        ));
        let counters = profile_of();
        assert!(!has_compiled_code("rare"), "rare compiled: {counters:?}");
        assert!(
            counters[profile::TIER_STATE] >= 0,
            "rare was refused for good: {counters:?}"
        );
        assert!(
            counters[profile::ENTRIES] < 10,
            "rare's count went on: {counters:?}"
        );
        run(&format!(
            "for (i in 1:{}) {{ for (j in 1:200) other(j); rare(i) }}",
            threshold + 1
        ));
        let counters = profile_of();
        assert!(!has_compiled_code("rare"), "rare compiled: {counters:?}");
        assert!(
            counters[profile::ENTRIES] < 10 - threshold,
            "a second refusal did not double rare's wait: {counters:?}"
        );
        run(&format!("for (i in 1:{}) rare(i)", 2 * threshold));
        assert!(
            has_compiled_code("rare"),
            "rare did not compile: {:?}",
            profile_of()
        );
        jit::install_mode(Mode::Off);
    });
}

/// A call reads each of its arguments from the frame once, so the four additions of `thin`
/// save less than entering compiled code costs, and it runs in tier 0 however hot it is.
/// `thick` adds as much to a value it has read and compiles. Both take `...` so that the
/// loop's calls do not inline them.
#[test]
fn a_body_that_only_reads_its_arguments_does_not_compile() {
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::On);
        let threshold = interp::bytecode::tier().map_or(0, |tier| tier.entry_threshold);
        run("thin <- function(a, b, d, e, g, ...) a + b + d + e + g");
        run("thick <- function(a, ...) a + a + a + a + a + a + a + a + a");
        run(&format!(
            "for (i in 1:{}) {{ thin(i, 1, 2, 3, 4); thick(i) }}",
            2 * threshold
        ));
        assert!(!has_compiled_code("thin"), "thin compiled");
        assert!(has_compiled_code("thick"), "thick did not compile");
        jit::install_mode(Mode::Off);
    });
}

/// `Mode::Force` leaves out the tests of whether a body runs often enough to repay its compile
/// and keeps the tests of what one compiled activation costs. `twice` saves less than entering
/// compiled code costs, so only `Mode::Stress` compiles it, and `sum_of` compiles in both.
#[test]
fn forced_compilation_refuses_a_body_that_costs_more_than_tier_zero() {
    for (mode, twice_compiles) in [(Mode::Force, false), (Mode::Stress, true)] {
        with_interpreter(|| unsafe {
            jit::install_mode(mode);
            run(concat!(
                "twice <- function(x, ...) x * 2\n",
                "sum_of <- function(x, ...) {\n",
                "  y <- x * 2 + 1; z <- y * y - x; (z - y) * (y + x) + z\n",
                "}",
            ));
            for _ in 0..6 {
                assert_eq!(run("twice(4)"), "8");
                assert_eq!(run("sum_of(2)"), "149");
            }
            assert!(has_compiled_code("sum_of"), "{mode:?}: sum_of compiles");
            assert_eq!(
                has_compiled_code("twice"),
                twice_compiles,
                "{mode:?}: twice"
            );
            jit::install_mode(Mode::Off);
        });
    }
}

/// A `for` loop turns hot in a body whose calls stay in tier 0. Its runs are one pass long, and
/// a call of one pass costs more compiled than in tier 0, because each element store before the
/// loop costs more in compiled code, so the body waits, and it compiles when the loop runs long.
#[test]
fn a_hot_loop_whose_runs_are_short_waits_for_a_long_run() {
    with_interpreter(|| unsafe {
        use interp::bytecode::{PROFILE, profile};
        jit::install_mode(Mode::Force);
        run(concat!(
            "check <- function(a, ...) {\n",
            "  y <- list(p = 0)\n",
            "  y$p <- a; y$p <- a; y$p <- a; y$p <- a; y$p <- a; y$p <- a\n",
            "  n <- 0L\n",
            "  for (v in a) n <- n + v * 2L + 1L\n",
            "  n\n",
            "}",
        ));
        for _ in 0..200 {
            assert_eq!(run("check(1L)"), "3L");
        }
        let function = values::install("check")
            .and_then(|symbol| eval::eval(symbol, values::global_env()))
            .expect("check is defined");
        let counters = values::ints(function.cdr().cdr().element(PROFILE)).to_vec();
        assert!(
            !has_compiled_code("check"),
            "check compiled for a loop of one pass: {counters:?}"
        );
        assert!(
            counters[profile::TIER_STATE] >= 0,
            "check was refused for good: {counters:?}"
        );
        assert_eq!(run("check(1:2000)"), "4004000L");
        assert!(has_compiled_code("check"), "check did not compile");
        assert_eq!(run("check(1L)"), "3L");
        jit::install_mode(Mode::Off);
    });
}

/// A loop of ten passes repays an entry on every call, whichever pass its backward jumps turn
/// hot on. The body takes ten backward jumps per call, so the threshold falls on the last pass
/// of a call, where the running activation has nothing left to gain.
#[test]
fn a_short_loop_that_repays_an_entry_compiles_on_its_last_pass() {
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::On);
        let threshold = interp::bytecode::tier().map_or(0, |tier| tier.back_edge_threshold);
        run(concat!(
            "fill <- function(x) {\n",
            "  oldClass(x)\n",
            "  for (k in seq_along(x)) x[k] <- k * 2\n",
            "  x\n",
            "}",
        ));
        run("ten <- c(0, 0, 0, 0, 0, 0, 0, 0, 0, 0)");
        for _ in 0..threshold / 10 + 100 {
            assert_eq!(run("fill(ten)[10]"), "20");
        }
        assert!(has_compiled_code("fill"), "fill did not compile");
        jit::install_mode(Mode::Off);
    });
}

/// A body with a loop that turns hot by its calls is priced by the passes its loop has run per
/// call. `few` and `many` are the same body. `few` runs no pass per call, so only the work around
/// the loop is left to repay entering compiled code, which it does not: its calls stop asking,
/// and its loop may still compile it. `many` runs three passes per call and compiles.
#[test]
fn a_body_with_a_loop_is_priced_by_its_passes_per_call() {
    with_interpreter(|| unsafe {
        use interp::bytecode::{PROFILE, profile};
        jit::install_mode(Mode::On);
        let entries = interp::bytecode::tier().map_or(0, |tier| tier.entry_threshold);
        let body = "function(x) { n <- 0L; for (v in x) n <- n + v * 2L + 1L; n }";
        run(&format!("few <- {body}; many <- {body}"));
        for _ in 0..entries + 100 {
            assert_eq!(run("few(NULL)"), "0L");
            assert_eq!(run("many(c(1L, 2L, 3L))"), "15L");
        }
        let function = values::install("few")
            .and_then(|symbol| eval::eval(symbol, values::global_env()))
            .expect("few is defined");
        let counters = values::ints(function.cdr().cdr().element(PROFILE)).to_vec();
        assert!(
            !has_compiled_code("few"),
            "few compiled for no pass per call: {counters:?}"
        );
        assert!(
            counters[profile::TIER_STATE] >= 0,
            "few was refused for good: {counters:?}"
        );
        assert!(has_compiled_code("many"), "many did not compile");
        assert_eq!(run("few(1:20000)"), "400040000L");
        assert!(
            has_compiled_code("few"),
            "few did not compile for a long loop"
        );
        jit::install_mode(Mode::Off);
    });
}

/// A body that held compiled code when its code image was written compiles at its first call
/// in a session started from the image, where its entries come from the image and no backward
/// jump is counted. `trained` and `fresh` arrive the same way, hot by entries with one pass of
/// the loop per call, and only `trained` carries the image's flag. The scenario
/// `install-code-image` runs the same through a real image.
#[test]
fn a_body_trained_into_a_code_image_compiles_at_its_first_call() {
    with_interpreter(|| unsafe {
        use interp::bytecode::{PROFILE, profile};
        jit::install_mode(Mode::On);
        let entries = interp::bytecode::tier().map_or(0, |tier| tier.entry_threshold);
        let body = "function(x) { n <- 0L; for (v in x) n <- n + v * 2L + 1L; n }";
        run(&format!("trained <- {body}; fresh <- {body}"));
        for (name, state) in [("trained", profile::TIER_TRAINED), ("fresh", 0)] {
            assert_eq!(run(&format!("{name}(5L)")), "11L");
            let function = values::install(name)
                .and_then(|symbol| eval::eval(symbol, values::global_env()))
                .unwrap_or_else(|_| panic!("{name} is not defined"));
            let counters = values::ints_mut(function.cdr().cdr().element(PROFILE));
            counters[profile::ENTRIES] = entries;
            counters[profile::BACK_EDGES] = 0;
            counters[profile::EDGES_BEFORE] = 0;
            counters[profile::TIER_STATE] = state;
            counters[profile::NEXT] = i32::MIN;
            assert_eq!(run(&format!("{name}(5L)")), "11L");
        }
        assert!(has_compiled_code("trained"), "trained did not compile");
        assert!(
            !has_compiled_code("fresh"),
            "fresh compiled for one pass per call"
        );
        jit::install_mode(Mode::Off);
    });
}

/// A loop compiles when the backward jumps its body is expected to take repay the compile.
/// `short` and `long` run the same loop, which saves one native instruction per pass. `short`
/// compiles at the back-edge threshold. `long` holds enough other code that compiling it costs
/// more than the loop saves within the horizon, so it is refused, not for good, and compiles
/// once it has taken the backward jumps that would have repaid the compile.
#[test]
fn a_loop_compiles_once_its_backward_jumps_repay_the_body() {
    with_interpreter(|| unsafe {
        use interp::bytecode::{PROFILE, profile};
        jit::install_mode(Mode::On);
        let threshold = interp::bytecode::tier().map_or(0, |tier| tier.back_edge_threshold);
        let profile_of = |name: &str| {
            let function = values::install(name)
                .and_then(|symbol| eval::eval(symbol, values::global_env()))
                .unwrap_or_else(|_| panic!("{name} is not defined"));
            values::ints(function.cdr().cdr().element(PROFILE)).to_vec()
        };
        let padding: String = (0..60)
            .map(|index| format!("p{index} <- c(n, {index}); "))
            .collect();
        run("short <- function(n) { last <- 0; for (j in 1:n) last <- c(j, j); last }");
        run(&format!(
            "long <- function(n) {{ if (n < 0) {{ {padding} }}; last <- 0; \
             for (j in 1:n) last <- c(j, j); last }}"
        ));
        run("short(2); short(2); long(2); long(2)");
        run(&format!("short({})", 2 * threshold));
        assert!(
            has_compiled_code("short"),
            "short did not compile: {:?}",
            profile_of("short")
        );
        // Past the wait a long body starts with, so the loop has asked once.
        run(&format!("long({})", 20 * threshold));
        let counters = profile_of("long");
        assert!(!has_compiled_code("long"), "long compiled: {counters:?}");
        assert!(
            counters[profile::TIER_STATE] >= 0 && counters[profile::BACK_EDGES] < 0,
            "long is not waiting: {counters:?}"
        );
        let wait = threshold - counters[profile::BACK_EDGES];
        assert!(
            wait < 400 * threshold,
            "long waits for more backward jumps than the test runs: {counters:?}"
        );
        run(&format!("long({})", wait + threshold));
        assert!(
            has_compiled_code("long"),
            "long did not compile: {:?}",
            profile_of("long")
        );
        jit::install_mode(Mode::Off);
    });
}

#[test]
fn a_recursion_past_a_raised_depth_limit_fails_as_in_tier_zero() {
    // A native function that runs out of depth budget fails as a whole and tier 0 runs the
    // call again, trying the native function at every nested call. The budget shrinks with
    // the interpreter's depth, so those attempts stay cheap. With a budget of the whole
    // remaining depth each time, the work was quadratic in the limit, and a recursion past a
    // limit of 500,000 took minutes to report its error.
    with_interpreter(|| unsafe {
        let limit = std::mem::replace(&mut interp::interp().max_depth, 100_000);
        run("deep <- function(n) if (n == 0) 0 else 1 + deep(n - 1)");
        let mut outcomes = Vec::new();
        for mode in [Mode::Off, Mode::On] {
            jit::install_mode(mode);
            outcomes.push((run("deep(4000)"), run("deep(300000)")));
        }
        interp::interp().max_depth = limit;
        assert_eq!(outcomes[0], outcomes[1]);
        assert_eq!(outcomes[0].0, "4000");
        assert!(outcomes[0].1.starts_with("error: "), "{}", outcomes[0].1);
    });
}

#[test]
fn fully_typed_closure_compiles_at_its_first_call() {
    // The signature stands in for the profile, so a first call runs compiled code: a typed
    // scalar function runs as a native function from its first call, whose values fix the
    // argument types. An argument that computes is evaluated first when that is pure
    // (`c(1, 2.5)`), and otherwise stays a promise only the frame may force (`abs(...)`); a
    // straight-line body then waits until it is hot. An assignment the tier-0 compiler fuses
    // (`acc <- acc + ...`) compiles too, though its fused pass has not run yet. A call whose
    // values the declared types do not predict still gets tier 0's answer.
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::On);
        let cases = [
            (
                "ft <- function(x: double, y: double) -> double x * y + 1",
                "ft(2, 3)",
                "7",
                Some(true),
            ),
            (
                "fi <- function(x: double) -> double x * 2",
                "fi(2L)",
                "4",
                None,
            ),
            (
                "fv <- function(v: double[], k: integer) -> double v[2L] * k",
                "fv(c(1, 2.5), 2L)",
                "5",
                Some(true),
            ),
            (
                "fw <- function(v: double[], k: integer) -> double v[2L] * k",
                "fw(abs(c(-1, 2.5)), 2L)",
                "5",
                Some(false),
            ),
            (
                "fe <- function(x: double) -> double x + 1",
                "fe(\"a\")",
                "error",
                None,
            ),
            (
                "fu <- function(x: double, y) -> double x + y",
                "fu(1, 2)",
                "3",
                Some(true),
            ),
            (
                "fl <- function(v: double[]) -> double { s <- 0; for (i in seq_along(v)) s <- s + v[i]; s }",
                "fl(c(1, 2.5))",
                "3.5",
                Some(true),
            ),
            (
                "fa <- function(x: integer[]) -> integer { acc <- 0L; for (i in 1:4) acc <- acc + (x[[2L]] + 1L); acc }",
                "fa(1:3)",
                "12L",
                Some(true),
            ),
            (
                "fc <- function(x: double[]) -> double if ((x[[2]] * 2) > 0) x[[1L]] - x[[1L]] else x[[1L]]",
                "fc(c(1, 2.5))",
                "0",
                Some(true),
            ),
        ];
        let mut outcomes = Vec::new();
        for (index, (definition, call, _, _)) in cases.iter().enumerate() {
            run(definition);
            let outcome = run(call);
            let name = format!("f{}", ["t", "i", "v", "w", "e", "u", "l", "a", "c"][index]);
            let compiled = has_compiled_code(&name);
            outcomes.push((outcome, compiled));
        }
        // A straight-line body the first call left alone still compiles once it is hot.
        run("for (i in 1:5000) ft(2, 3)");
        let hot = has_compiled_code("ft");
        jit::install_mode(Mode::Off);
        assert!(hot, "ft never compiled after 5000 calls");
        for ((definition, call, expected, eager), (outcome, compiled)) in cases.iter().zip(outcomes)
        {
            let agrees = if *expected == "error" {
                outcome.starts_with("error: ")
            } else {
                outcome == *expected
            };
            assert!(agrees, "{definition}; {call} gave {outcome}");
            // A call the seeds mispredict deoptimizes and discards the code, so only the others
            // say whether the first call compiled.
            if let Some(eager) = eager {
                assert_eq!(compiled, *eager, "{definition}; {call}");
            }
        }
    });
}

#[test]
fn a_redefined_callee_recompiles_its_caller() {
    // A native function embeds the functions it calls, so each redefinition compiles the caller
    // again. The last one cannot compile, after more functions were replaced than are in use.
    with_interpreter(|| unsafe {
        let outcomes = [Mode::Off, Mode::On, Mode::Stress].map(|mode| {
            jit::install_mode(mode);
            run("redefined_caller <- function(x: double) -> double { redefined(x) + abs(x) }");
            let mut outcomes = Vec::new();
            for step in 1..=5 {
                run(&format!(
                    "redefined <- function(x: double) -> double {{ sqrt(x) + {step} }}"
                ));
                outcomes.push(run("redefined_caller(4)"));
            }
            outcomes.push(run("abs <- function(x) 1000"));
            outcomes.push(run("redefined_caller(4)"));
            run(".Internal(remove(\"abs\", globalenv(), FALSE))");
            outcomes.push(run("redefined_caller(4)"));
            run(".Internal(remove(\"redefined\", globalenv(), FALSE))");
            outcomes.push(run("redefined_caller(4)"));
            outcomes
        });
        jit::install_mode(Mode::Off);
        assert_eq!(outcomes[0][4], "11");
        assert_eq!(outcomes[0], outcomes[1]);
        assert_eq!(outcomes[0], outcomes[2]);
    });
}

/// A type a random typed closure may declare for a formal: its annotation, expressions over the
/// formal (written `@`) that give a number, arguments that pass its check, and arguments that
/// fail it.
struct Formal {
    annotation: &'static str,
    uses: &'static [&'static str],
    passing: &'static [&'static str],
    failing: &'static [&'static str],
}

const FORMALS: &[Formal] = &[
    Formal {
        annotation: "double",
        uses: &["@", "@ * 2", "@ + 1L", "-@"],
        // An integer and a logical pass a `double` check; a length-two double passes the
        // storage check, though the compiled code expects a scalar.
        passing: &["2.5", "-1", "3L", "TRUE", "NA_real_", "c(1, 2)", "1e308"],
        failing: &["\"a\"", "list(1)", "NULL"],
    },
    Formal {
        annotation: "integer",
        uses: &["@", "@ * 2L", "@ %/% 2L", "@ + 0.5"],
        // A whole-number double passes an `integer` check.
        passing: &[
            "3L",
            "NA_integer_",
            "TRUE",
            "4",
            "-7L",
            "c(1L, 2L)",
            "2147483647L",
        ],
        failing: &["2.5", "\"a\"", "NA_real_"],
    },
    Formal {
        annotation: "logical",
        uses: &["(if (@) 1L else 2.5)", "@ + 1L", "!@"],
        passing: &["TRUE", "FALSE", "NA", "c(TRUE, FALSE)"],
        failing: &["1L", "0.5", "\"TRUE\""],
    },
    Formal {
        annotation: "character",
        uses: &["(@ == \"a\")", "(if (@ == \"b\") 1 else 0L)"],
        passing: &["\"a\"", "\"b\"", "NA_character_"],
        failing: &["1", "TRUE"],
    },
    Formal {
        annotation: "double[]",
        uses: &["@[1L]", "@[[2L]]", "length(@)", "@[2] * 2"],
        passing: &["c(1, 2.5, 3)", "numeric(0)", "1:3", "c(NA, 1)", "5"],
        failing: &["c(\"a\", \"b\")", "list(1, 2)"],
    },
    Formal {
        annotation: "integer[]",
        uses: &["@[1L]", "@[[2L]] + 1L", "length(@)"],
        passing: &["1:4", "c(NA, 2L)", "c(1, 2)", "integer(0)"],
        failing: &["c(1.5, 2)", "\"a\""],
    },
    Formal {
        annotation: "list[double]",
        uses: &["@[[1L]]", "@[[2]] * 2", "length(@)"],
        passing: &[
            "list(1, 2.5)",
            "list(1L, 2)",
            "list(\"a\", 1)",
            "list(c(1, 2), 3)",
        ],
        failing: &["c(1, 2)", "(1, 2)"],
    },
    Formal {
        annotation: "Record{a: double, b: integer}",
        uses: &["@$a", "@$b * 2L", "@$a + @$b"],
        passing: &[
            "(a = 1.5, b = 2L)",
            "(b = 2L, a = 1.5)",
            "(a = 1L, b = 2L)",
            "(a = c(1, 2), b = NA_integer_)",
        ],
        failing: &["list(a = 1, b = 2L)", "1"],
    },
    Formal {
        annotation: "Tuple{double, integer}",
        uses: &["@[[1L]]", "@[[2L]] + 1L", "@[[1]] * @[[2]]"],
        passing: &["(1.5, 2L)", "(1L, 2L)", "(NA_real_, 3L)", "(\"s\", 1L)"],
        failing: &["list(1, 2L)", "c(1, 2)"],
    },
];

/// A return annotation and how the body's number becomes a value of that type (written `@`),
/// which the number's own type may still violate.
const RETURNS: &[(&str, &str)] = &[
    ("double", "@"),
    ("integer", "@"),
    ("logical", "@ > 0"),
    ("double[]", "c(@, 1)"),
    ("list[double]", "list(@)"),
    ("Record{v: double}", "(v = @,)"),
    ("Tuple{double, double}", "(@, 2)"),
    ("", "@"),
];

/// Random fully typed closures, half of which loop and so compile at their first call, called with arguments that
/// pass and fail their checks, too many and too few, and returning values that may fail the
/// return check, against the same calls with the JIT off. The calls repeat, so compiled code
/// that deoptimizes after its first call is exercised too.
#[test]
fn typed_natives_keep_tier_zero_semantics_at_their_edges() {
    // `$` and `[[` of a tag are errors, so no native reads a payload that way. A promise a
    // native call read is forced, so a later reader through `...` sees the same value.
    // A loop that rebinds a record runs natively and leaves nothing rooted once it returns.
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::On);
        let cases = [
            (
                "type Pos = :Pos(double)\nfp <- function(t: Pos) -> double t[[1]]\nfp(:Pos(1))",
                "error: a tag has no items; read its payload with `match`",
            ),
            (
                "type Opt = :Some(v: double) | :None\nfo <- function(t: Opt) -> double t$v\nfo(:Some(v = 1))",
                "error: a tag has no fields; read its payload with `match`",
            ),
            (
                "fd <- function(y: double) -> double y + 1\n\
                 hd <- function(...) { fd(...); xd <<- 2; list(...)[[1]] }\n\
                 xd <- 1\nhd(xd)",
                "1",
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(run(text), expected, "{text}");
        }
        run("fg <- function(n: integer) -> double {\n\
             s <- (x = 0, y = 1)\n\
             i <- 0L\n\
             while (i < n) { s <- (x = s$x + 1, y = s$y); i <- i + 1L }\n\
             s$x\n}");
        // The first call compiles, which roots the closure for the session.
        assert_eq!(run("fg(10L)"), "10");
        let before = interp::heap().handle_mark();
        assert_eq!(run("fg(100000L)"), "1e+05");
        assert_eq!(interp::heap().handle_mark(), before);
        assert!(has_compiled_code("fg"), "the record loop runs natively");
        jit::install_mode(Mode::Off);
    });
}

#[test]
fn fuzz_argument_expressions_agree_with_tier_zero() {
    // A native call evaluates a pure argument expression before the call instead of building
    // its promise. Random expressions over constants, variables, `NA`, integer overflow, a
    // classed value and a shadowed operator must give the same value, warnings and errors as
    // tier 0. The JIT calls only a typed closure natively, so `nf` is typed; an argument that
    // evaluates to a logical or an integer reaches it as one, which is how `NA` meets `NaN`.
    with_interpreter(|| unsafe {
        run("nf <- function(x: double, y: double) -> double x * 2 + y
             big <- 2147483647L
             w <- 2.5
             i <- 3L
             cls <- structure(1, class = \"tagged\")
             Ops.tagged <- function(e1, e2) 99");
        for_each_seed(300, |seed| {
            let mut rng = SplitMix64(seed);
            let first = argument_expression(&mut rng, 0);
            let second = argument_expression(&mut rng, 0);
            let shadow = if rng.chance(1, 8) {
                "`-` <- function(e1, e2) 42\n"
            } else {
                ""
            };
            let body =
                format!("{{ {shadow}s <- 0\nfor (k in 1:30) s <- s + nf({first}, {second})\ns }}");
            let text = format!("(function() {body})()");
            jit::install_mode(Mode::Off);
            let reference = run(&text);
            jit::install_mode(Mode::Stress);
            let compiled = run(&text);
            jit::install_mode(Mode::Off);
            assert_eq!(
                reference, compiled,
                "seed {seed}: nf({first}, {second}) {shadow}"
            );
        });
    });
}

/// A random argument expression: mostly the shapes evaluated before a native call, with some
/// that must be left to the promise.
fn argument_expression(rng: &mut SplitMix64, depth: usize) -> String {
    let leaves = [
        "1",
        "-2.5",
        "3L",
        "NA",
        "NA_integer_",
        "TRUE",
        "w",
        "i",
        "big",
        "cls",
        "NaN",
        "1e308",
    ];
    if depth > 3 || rng.chance(1, 3) {
        return leaves[rng.below(leaves.len())].to_owned();
    }
    let left = argument_expression(rng, depth + 1);
    match rng.below(5) {
        0 => format!("-{left}"),
        1 => format!("({left})"),
        2 => format!("c({left})"),
        _ => {
            let operators = ["+", "-", "*", "/"];
            let right = argument_expression(rng, depth + 1);
            format!("{left} {} {right}", operators[rng.below(operators.len())])
        }
    }
}

#[test]
fn break_and_next_route_through_nested_steps() {
    // A stepped instruction can run a closure that tier 1 also compiled, which steps instructions
    // of its own. A `break` or `next` forced inside the inner body must still resume the outer
    // loop after the inner step returns, rather than the inner one or the step's caller. The
    // `break` in `outer` also makes the optimizing tier hand back a resume at the loop's exit,
    // the instruction right after the backward `Jump`.
    let definitions = [
        "inner <- function(n, v) { t <- 0; for (j in seq_len(n)) { if (j == 2) next; t <- t + j }; t + v }",
        "outer <- function(m) { s <- 0; for (i in 1:m) { s <- s + inner(i, if (i == 4) break else if (i == 2) next else i) }; s }",
        "through <- function(m) { s <- 0; for (i in 1:m) { s <- s + sum(vapply(seq_len(i), function(k) inner(k, k), 0)); if (i == 3) next; if (s > 40) break }; s }",
    ];
    let calls = [
        "outer(6)",
        "outer(6)",
        "outer(3)",
        "outer(1)",
        "through(8)",
        "through(8)",
        "through(2)",
        "outer(6)",
    ];
    let mut outcomes = Vec::new();
    with_interpreter(|| unsafe {
        for mode in [Mode::Off, Mode::Stress] {
            jit::install_mode(mode);
            for definition in definitions {
                run(definition);
            }
            outcomes.push(calls.iter().map(|call| run(call)).collect::<Vec<_>>());
        }
        jit::install_mode(Mode::Off);
    });
    assert_eq!(outcomes[0], outcomes[1]);
}

#[test]
fn fuzz_typed_closures_agree_with_tier_zero() {
    with_interpreter(|| {
        let (mut runs, mut eager) = (0, 0);
        for_each_seed(400, |seed| {
            let mut rng = SplitMix64(seed);
            let names = ["x", "y", "z"];
            let formals: Vec<&Formal> = (0..rng.below(3) + 1)
                .map(|_| &FORMALS[rng.below(FORMALS.len())])
                .collect();
            let uses = |rng: &mut SplitMix64| {
                let index = rng.below(formals.len());
                let template = formals[index].uses[rng.below(formals[index].uses.len())];
                format!("({})", template.replace('@', names[index]))
            };
            let mut number = uses(&mut rng);
            for _ in 0..rng.below(3) {
                let operator = ["+", "-", "*", "/"][rng.below(4)];
                number = format!("{number} {operator} {}", uses(&mut rng));
            }
            // Only a body that can run long compiles at its first call under `Mode::On`, so
            // half the bodies loop to keep the harness reaching first-call code.
            let number = match rng.below(4) {
                0 | 2 => format!(
                    "{{ acc <- 0L; for (i in 1:{}) acc <- acc + {number}; acc }}",
                    rng.below(4) + 1
                ),
                1 => format!(
                    "if ({} > 0) {number} else {}",
                    uses(&mut rng),
                    uses(&mut rng)
                ),
                _ => number,
            };
            let (returned, wrap) = RETURNS[rng.below(RETURNS.len())];
            let body = wrap.replace('@', &format!("({number})"));
            let signature = formals
                .iter()
                .zip(names)
                .map(|(formal, name)| format!("{name}: {}", formal.annotation))
                .collect::<Vec<_>>()
                .join(", ");
            let arrow = if returned.is_empty() {
                String::new()
            } else {
                format!(" -> {returned}")
            };
            let definition = format!("function({signature}){arrow} {{ {body} }}");
            let calls: Vec<String> = (0..6)
                .map(|_| {
                    let mut arguments: Vec<String> = formals
                        .iter()
                        .map(|formal| {
                            let values = if rng.chance(1, 4) {
                                formal.failing
                            } else {
                                formal.passing
                            };
                            values[rng.below(values.len())].to_owned()
                        })
                        .collect();
                    match rng.below(10) {
                        0 => {
                            arguments.pop();
                        }
                        1 => arguments.push("1".to_owned()),
                        2 => {
                            // By name, in reverse order.
                            arguments = arguments
                                .into_iter()
                                .zip(names)
                                .map(|(argument, name)| format!("{name} = {argument}"))
                                .rev()
                                .collect();
                        }
                        _ => {}
                    }
                    format!("({})", arguments.join(", "))
                })
                .collect();
            let mode = if rng.chance(1, 4) {
                Mode::Stress
            } else {
                Mode::On
            };
            // SAFETY: the interpreter is installed.
            let (reference, compiled, compiled_at_first_call) = unsafe {
                let run_all = |name: &str, mode: Mode| {
                    jit::install_mode(mode);
                    run(&format!("{name} <- {definition}"));
                    let first = run(&format!("{name}{}", calls[0]));
                    let compiled = has_compiled_code(name);
                    let mut outcomes = vec![first];
                    outcomes.extend(calls[1..].iter().map(|call| run(&format!("{name}{call}"))));
                    jit::install_mode(Mode::Off);
                    (outcomes, compiled)
                };
                let (reference, _) = run_all(&format!("typed_reference_{seed}"), Mode::Off);
                let (compiled, eager) = run_all(&format!("typed_compiled_{seed}"), mode);
                (reference, compiled, eager)
            };
            runs += 1;
            eager += usize::from(compiled_at_first_call);
            for (index, (expected, outcome)) in reference.iter().zip(&compiled).enumerate() {
                assert_eq!(
                    expected,
                    outcome,
                    "seed {seed}, call {}: f{} with\nf <- {definition}",
                    index + 1,
                    calls[index]
                );
            }
        });
        // The harness is about first-call compilation, so it must reach it.
        eprintln!("{eager} of {runs} closures compiled at their first call");
        assert!(
            runs < 50 || eager * 5 > runs,
            "only {eager} of {runs} closures compiled at their first call"
        );
    });
}

/// Whether the global closure `name` holds compiled code right now, or runs as a native
/// function.
unsafe fn has_compiled_code(name: &str) -> bool {
    unsafe {
        let function = lower::parse_text(name, "<test>")
            .and_then(|parsed| eval::eval(parsed.element(0), values::global_env()));
        function.is_ok_and(|function| {
            function.kind() == heap::object::SexpType::Closure
                && (jit::has_native(function)
                    || typed::has_compiled(function)
                    || function.cdr().kind() == heap::object::SexpType::Bytecode
                        && function.cdr().cdr().element(interp::bytecode::TIER1) != values::nil())
        })
    }
}

/// The outcome of four calls of a closure with `body` under tier 0, then of four calls of a
/// fresh closure with the same body under the forced JIT.
/// Each closure is new, so each run starts from its own profile.
unsafe fn outcomes(case: usize, body: &str, call: &str) -> (String, Vec<String>) {
    unsafe {
        let formals = "a = 1L, b = 2, v = c(1, 2), n = 5L, k = total * 2L, d = (s <- 100)";
        let define = |name: &str| run(&format!("{name} <- function({formals}) {{\n{body}\n}}"));
        let calls = |name: &str| {
            (0..4)
                .map(|_| run(&format!("{name}{call}")))
                .collect::<Vec<_>>()
        };
        jit::install_mode(Mode::Off);
        let reference_name = format!("reference_{case}");
        define(&reference_name);
        let reference = calls(&reference_name);
        jit::install_mode(Mode::Stress);
        let compiled_name = format!("compiled_{case}");
        define(&compiled_name);
        let compiled = calls(&compiled_name);
        jit::install_mode(Mode::Off);
        for outcome in &reference[1..] {
            assert_eq!(
                &reference[0], outcome,
                "tier 0 is not deterministic on case {case}:\n{body}"
            );
        }
        (reference[0].clone(), compiled)
    }
}

/// The deparsed value of the last expression of `text` in the global environment, or `error`.
unsafe fn run(text: &str) -> String {
    unsafe {
        let mark = interp::heap().handle_mark();
        let outcome = (|| -> Result<Sexp, Unwind> {
            let expressions = lower::parse_text(text, "<fuzz>")?;
            let mut value = values::nil();
            for index in 0..values::length(expressions) {
                value = eval::eval(expressions.element(index), values::global_env())?;
            }
            Ok(value)
        })();
        // A message names no call, because the tiers run closures of different names.
        let mut rendered = match outcome {
            Ok(value) => {
                deparse::deparse_lines(value, 60, deparse::options::KEEP_INTEGER).join("\n")
            }
            Err(Unwind::Error(error)) => format!("error: {}", error.message),
            // An error no handler caught ran the default handler, which recorded the message
            // after a head that names the call.
            Err(Unwind::Jump(Jump::TopLevel)) => {
                let text = &interp::interp().error_message;
                // The head breaks the line when the call is long, so the break moves with the
                // closure's name and is normalized away.
                let message = match text.strip_prefix("Error: ") {
                    Some(message) => message,
                    None => text
                        .split_once(" :")
                        .map_or(text.as_str(), |(_, message)| message),
                };
                let message: Vec<&str> = message.split_whitespace().collect();
                format!("error: {}", message.join(" "))
            }
            Err(_) => "error: a jump to the top level".to_owned(),
        };
        for (_, message) in std::mem::take(&mut interp::interp().warnings) {
            rendered.push_str(&format!("\nwarning: {message}"));
        }
        interp::interp().frames.clear();
        interp::heap().release_handles(mark);
        rendered
    }
}

/// A random body over the formals `a`, `b`, `v`, `n`, `k` and `d`: a setup that also builds a
/// record `r`, a tuple `u`, a list `l` and a tag `g`, one or two loops or branches, and a final
/// expression.
fn program(rng: &mut SplitMix64) -> String {
    let mut statements = vec![
        "total <- 0L".to_owned(),
        "i <- 1L".to_owned(),
        "s <- 1L".to_owned(),
        // The generated setup may read any of these before it assigns it.
        "r <- (x = 1, y = 2L)".to_owned(),
        "u <- (1L, 2)".to_owned(),
        "l <- list(1, 2L, 3)".to_owned(),
        "g <- :None".to_owned(),
        format!("s <- {}", expression(rng, 2)),
        format!("r <- {}", record(rng)),
        format!("u <- {}", tuple(rng)),
        format!(
            "l <- list({}, {}, {})",
            expression(rng, 1),
            expression(rng, 1),
            expression(rng, 1)
        ),
        format!("g <- {}", tag(rng)),
    ];
    for _ in 0..rng.below(2) + 1 {
        statements.push(match rng.below(10) {
            0 => format!(
                "for (i in 1:{}) {{ s <- s + {}; if ({}) next; if ({}) break }}",
                rng.below(6) + 1,
                expression(rng, 2),
                condition(rng),
                condition(rng)
            ),
            1 => format!(
                "t <- 0L\nwhile (t < {}L) {{ t <- t + 1L; s <- {} }}",
                rng.below(5),
                expression(rng, 2)
            ),
            2 => "for (x in v) s <- s + x".to_owned(),
            3 => format!("for (i in seq_along(v)) v[i] <- v[i] * {}", leaf(rng)),
            4 => format!(
                "w <- rep(0, n)\nfor (i in 1:n) w[i] <- i + {}\ns <- s + w[n]",
                leaf(rng)
            ),
            5 => format!(
                "for (i in 1:n) total <- total + {}\ns <- {}",
                ["i", "1L", "2147483000L"][rng.below(3)],
                ["k", "s", "d"][rng.below(3)]
            ),
            // Values rebuilt every iteration, sometimes in another layout or as a plain list,
            // and read back through `$`, `[[` and `match`.
            6 | 7 => {
                let mut body = Vec::new();
                for _ in 0..rng.below(3) + 1 {
                    body.push(match rng.below(5) {
                        0 => format!("r <- {}", record(rng)),
                        1 => format!("u <- {}", tuple(rng)),
                        2 => format!(
                            "g <- if (i %% {}L == 0L) :Some({}) else {}",
                            rng.below(3) + 1,
                            expression(rng, 1),
                            tag(rng)
                        ),
                        3 => format!(
                            "l[[{}L]] <- {}",
                            rng.below(3) + 1,
                            if rng.chance(1, 6) {
                                "c(1, 2)".to_owned()
                            } else {
                                expression(rng, 1)
                            }
                        ),
                        _ => format!("s <- s + {}", structured(rng, 1)),
                    });
                }
                body.push(format!("s <- s + {}", structured(rng, 1)));
                format!(
                    "for (i in 1:{}) {{ {} }}",
                    rng.below(6) + 1,
                    body.join("; ")
                )
            }
            // A loop-carried variable that alternates between integer and double.
            8 => format!(
                "m <- {}\nfor (i in 1:{}) m <- if (i %% 2L == 0L) m + {} else m * {}\ns <- s + m",
                ["0L", "1", "a", "b"][rng.below(4)],
                rng.below(8) + 1,
                ["1L", "i", "a", "0.5"][rng.below(4)],
                ["1.5", "2L", "b", "i"][rng.below(4)]
            ),
            _ => format!(
                "s <- if ({}) {} else {}",
                condition(rng),
                expression(rng, 2),
                expression(rng, 2)
            ),
        });
    }
    statements.push(
        [
            "s",
            "v",
            "list(s, v, total)",
            "c(s, total)",
            "c(.Internal(typeof(s)), .Internal(typeof(total)))",
            "list(s, r, u, l, g)",
        ][rng.below(6)]
        .to_owned(),
    );
    statements.join("\n")
}

fn expression(rng: &mut SplitMix64, depth: usize) -> String {
    if depth == 0 || rng.below(3) == 0 {
        return leaf(rng);
    }
    match rng.below(8) {
        0 => format!("-({})", expression(rng, depth - 1)),
        1 => format!(
            "(if ({}) {} else {})",
            condition(rng),
            expression(rng, depth - 1),
            expression(rng, depth - 1)
        ),
        2 => format!("v[{}]", ["1L", "2", "i", "length(v)"][rng.below(4)]),
        3 => structured(rng, depth - 1),
        _ => {
            let operators = ["+", "-", "*", "/", "^", "%/%", "%%", "==", "<", ">=", "!="];
            format!(
                "({} {} {})",
                expression(rng, depth - 1),
                operators[rng.below(operators.len())],
                expression(rng, depth - 1)
            )
        }
    }
}

/// A read of `r`, `u`, `l` or `g`: a field, an item, or a `match` over them or over a number.
fn structured(rng: &mut SplitMix64, depth: usize) -> String {
    match rng.below(9) {
        0 => format!("r${}", ["x", "y"][rng.below(2)]),
        1 => format!("u[[{}]]", ["1L", "2L", "2"][rng.below(3)]),
        2 => format!("l[[{}]]", ["1L", "3L", "(i %% 3L) + 1L", "2"][rng.below(4)]),
        3 | 4 => {
            let mut arms = vec![
                format!("  :Some(z) if (z > {}) => z", leaf(rng)),
                "  :Some(z) => -z".to_owned(),
                "  :Pt(x = px, y = py) => px * py".to_owned(),
                "  :None => 0.5".to_owned(),
                "  :Pt(..) => 2L".to_owned(),
            ];
            shuffle(rng, &mut arms);
            arms.truncate(rng.below(arms.len()) + 1);
            if rng.below(4) != 0 {
                arms.push("  _ => 1L".to_owned());
            }
            format!("(match (g) {{\n{}\n}})", arms.join(",\n"))
        }
        5 => {
            let mut arms = vec![
                "  (z, 1L) => z".to_owned(),
                format!("  (z, w) if (w < {}) => w", leaf(rng)),
                "  (z, w) => z + w".to_owned(),
                "  (x = z, y = w) => z - w".to_owned(),
            ];
            shuffle(rng, &mut arms);
            arms.push("  _ => 3".to_owned());
            format!(
                "(match ({}) {{\n{}\n}})",
                ["u", "r"][rng.below(2)],
                arms.join(",\n")
            )
        }
        6 => {
            let mut arms = vec![
                "  1 => 10".to_owned(),
                "  2L => 20L".to_owned(),
                "  TRUE => 30".to_owned(),
                "  0 | 3 => 0.25".to_owned(),
                format!("  z if (z > {}) => z", leaf(rng)),
            ];
            shuffle(rng, &mut arms);
            arms.push("  _ => 0.5".to_owned());
            format!(
                "(match ({}) {{\n{}\n}})",
                expression(rng, depth),
                arms.join(",\n")
            )
        }
        7 => format!(
            "(match ({}) {{ (x = z, y = w) => z * w, _ => 0 }})",
            record(rng)
        ),
        _ => format!(
            "(match ({}) {{ :Pt(x = z, y = w) => z + w, :Some(z) => z, _ => -1L }})",
            tag(rng)
        ),
    }
}

/// A record with fields `x` and `y`, in either order, or sometimes a list with those names.
fn record(rng: &mut SplitMix64) -> String {
    let (x, y) = (expression(rng, 1), expression(rng, 1));
    match rng.below(6) {
        0 => format!("(y = {y}, x = {x})"),
        1 => format!("list(x = {x}, y = {y})"),
        2 => format!("(x = {x}, y = {y}, z = v)"),
        _ => format!("(x = {x}, y = {y})"),
    }
}

/// A pair, sometimes as a plain list.
fn tuple(rng: &mut SplitMix64) -> String {
    let (first, second) = (expression(rng, 1), expression(rng, 1));
    if rng.chance(1, 6) {
        format!("list({first}, {second})")
    } else {
        format!("({first}, {second})")
    }
}

fn tag(rng: &mut SplitMix64) -> String {
    match rng.below(3) {
        0 => format!(":Some({})", expression(rng, 1)),
        1 => ":None".to_owned(),
        _ => format!(
            ":Pt(x = {}, y = {})",
            expression(rng, 1),
            expression(rng, 1)
        ),
    }
}

fn shuffle<T>(rng: &mut SplitMix64, items: &mut [T]) {
    for index in (1..items.len()).rev() {
        items.swap(index, rng.below(index + 1));
    }
}

fn condition(rng: &mut SplitMix64) -> String {
    let comparison = |rng: &mut SplitMix64| {
        let operators = ["<", ">", "==", "!=", "<=", ">="];
        // `NA` in a condition is an error, which ends the program before it compares anything,
        // so conditions avoid literal `NA` and leave it to the arguments.
        let leaf = |rng: &mut SplitMix64| loop {
            let leaf = leaf(rng);
            if leaf != "NA" {
                break leaf;
            }
        };
        format!(
            "{} {} {}",
            leaf(rng),
            operators[rng.below(operators.len())],
            leaf(rng)
        )
    };
    match rng.below(4) {
        0 => format!("{} && {}", comparison(rng), comparison(rng)),
        1 => format!("{} || {}", comparison(rng), comparison(rng)),
        _ => comparison(rng),
    }
}

fn leaf(rng: &mut SplitMix64) -> String {
    let leaves = [
        "a", "b", "s", "i", "total", "1L", "2", "0.5", "NA", "TRUE", "-1L", "1e308", "0L", "3L",
    ];
    leaves[rng.below(leaves.len())].to_owned()
}

/// A scalar of the stdlib fuzz model: `None` is `NA`.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Scalar {
    Int(Option<i32>),
    Dbl(Option<f64>),
    Lgl(Option<bool>),
}

/// What a callback-taking library call gives in the model: a value, or an error.
#[derive(Clone, PartialEq, Debug)]
enum Model {
    Scalar(Scalar),
    List(Vec<Scalar>),
    Found(Option<Scalar>),
    /// A count or a position, which the library gives as an `I64`.
    Whole(i64),
    FoundWhole(i64),
    Error,
}

#[test]
fn fuzz_stdlib_traversals_agree_with_model() {
    // Random lists (integer, double, mixed, with `NA` and values near the integer limit) through
    // every library traversal the JIT compiles into a loop, each checked against a model of the
    // library in Rust. Tier 0 and compiled code must both give the model's value, so a hand-off
    // from the loop (an `NA` answer, an overflow, an element of another type, a collection that
    // is not one, a list, which fails the loop's type guard as an ALTREP list does) must still
    // end where the model says.
    with_interpreter(|| {
        let (mut runs, mut errors) = (0, 0);
        for_each_seed(300, |seed| {
            let mut rng = SplitMix64(seed);
            let (body, model) = stdlib_case(&mut rng);
            // The model's value is rendered as R source, and what that evaluates to is the
            // value both tiers must give.
            let wanted = match &model {
                Model::Error => "error".to_owned(),
                // SAFETY: the interpreter is installed.
                value => unsafe { run(&render(value)) },
            };
            runs += 1;
            errors += usize::from(model == Model::Error);
            // SAFETY: the interpreter is installed.
            let (reference, compiled) = unsafe { outcomes(4_000_000 + seed as usize, &body, "()") };
            // The model knows values only, so tier 0's warnings are left out of that
            // comparison; compiled code must match tier 0 warnings included.
            let value: Vec<&str> = reference
                .lines()
                .filter(|line| !line.starts_with("warning: "))
                .collect();
            let value = value.join("\n");
            // The model says that a call fails, not with which message.
            let value = if value.starts_with("error") {
                "error".to_owned()
            } else {
                value
            };
            assert_eq!(value, wanted, "tier 0 on {body}");
            for (run, outcome) in compiled.iter().enumerate() {
                assert_eq!(outcome, &reference, "compiled call {} on {body}", run + 1);
            }
        });
        // Cases that expect an error compare less, so most must give a value. A replay of one
        // seed says nothing about the share.
        eprintln!("{errors} of {runs} stdlib cases expected an error");
        assert!(
            runs < 50 || errors * 2 < runs,
            "{errors} of {runs} stdlib cases expected an error"
        );
    });
}

/// A random library traversal call and what the model says it gives.
fn stdlib_case(rng: &mut SplitMix64) -> (String, Model) {
    let items = random_items(rng);
    let all_int = items.iter().all(|item| matches!(item, Scalar::Int(_)));
    let has_na = items.iter().any(|&item| is_na(item));
    let list = if rng.chance(1, 25) {
        // Not a list: the library's own argument error.
        let rendered: Vec<String> = items.iter().map(|&item| scalar(item)).collect();
        return (
            format!(
                "List.walk(c({}), 0, function(acc, x) acc + x)",
                rendered.join(", ")
            ),
            Model::Error,
        );
    } else {
        render(&Model::List(items.clone()))
    };
    let initial = if rng.chance(1, 2) {
        Scalar::Int(Some(0))
    } else {
        Scalar::Dbl(Some(0.0))
    };
    let threshold = if rng.chance(1, 2) {
        Scalar::Int(Some(rng.below(40) as i32))
    } else {
        Scalar::Dbl(Some(rng.below(160) as f64 / 4.0 - 10.0))
    };
    let (init, limit) = (scalar(initial), scalar(threshold));
    let forwards: Vec<usize> = (0..items.len()).collect();
    let backwards: Vec<usize> = (0..items.len()).rev().collect();
    let add = |acc: Scalar, x: Scalar| arith(acc, x, '+');
    let array = homogeneous_array(rng, &items);
    let (call, model) = match rng.below(14) {
        0 => {
            let (name, order) = if rng.chance(1, 2) {
                ("walk", &forwards)
            } else {
                ("walk_backwards", &backwards)
            };
            if rng.chance(1, 2) {
                let model = fold(&items, order, initial, |acc, x, _| Ok(add(acc, x)));
                (
                    format!("List.{name}({list}, {init}, function(acc, x) acc + x)"),
                    model,
                )
            } else {
                let model = fold(&items, order, initial, |acc, x, _| {
                    Ok(add(arith(acc, Scalar::Dbl(Some(0.5)), '*'), x))
                });
                (
                    format!("List.{name}({list}, {init}, function(acc, x) acc * 0.5 + x)"),
                    model,
                )
            }
        }
        1 => {
            let model = fold(&items, &forwards, initial, |acc, x, i| {
                Ok(add(acc, arith(x, Scalar::Int(Some(i as i32 + 1)), '*')))
            });
            (
                format!(
                    "List.walk_with_index({list}, {init}, function(acc, x, i) acc + x * Num.to_r(i))"
                ),
                model,
            )
        }
        2 => {
            let (start, text) = random_start(rng, items.len());
            let model = match start {
                Some(start) => fold(
                    &items,
                    &forwards[start.min(items.len())..],
                    initial,
                    |acc, x, _| Ok(add(acc, x)),
                ),
                None => Model::Error,
            };
            (
                format!("List.walk_from({list}, {text}, {init}, function(acc, x) acc + x)"),
                model,
            )
        }
        3 => {
            let (name, order, start) = match rng.below(3) {
                0 => ("walk_until".to_owned(), forwards.clone(), String::new()),
                1 => (
                    "walk_backwards_until".to_owned(),
                    backwards.clone(),
                    String::new(),
                ),
                _ => {
                    let (start, text) = random_start(rng, items.len());
                    match start {
                        Some(start) => (
                            "walk_from_until".to_owned(),
                            forwards[start.min(items.len())..].to_vec(),
                            format!("{text}, "),
                        ),
                        None => {
                            return (
                                format!(
                                    "List.walk_from_until({list}, {text}, {init}, function(acc, x) :Continue(acc + x))"
                                ),
                                Model::Error,
                            );
                        }
                    }
                }
            };
            let model = walk_until(&items, &order, initial, |acc, x, _| {
                Ok(match truth(compare(acc, threshold))? {
                    true => (true, acc),
                    false => (false, add(acc, x)),
                })
            });
            (
                format!(
                    "List.{name}({list}, {start}{init}, function(acc, x) if (acc > {limit}) :Break(acc) else :Continue(acc + x))"
                ),
                model,
            )
        }
        4 => {
            let model = walk_until(&items, &forwards, initial, |acc, x, i| {
                Ok(match i as f64 + 1.0 > number(threshold) {
                    true => (true, acc),
                    false => (false, add(acc, x)),
                })
            });
            (
                format!(
                    "List.walk_with_index_until({list}, {init}, function(acc, x, i) {{ if (Num.to_r(i) > {limit}) :Break(acc) else :Continue(acc + x) }})"
                ),
                model,
            )
        }
        5 => {
            let (text, mapped): (String, Result<Vec<Scalar>, ()>) = match rng.below(4) {
                0 => (
                    format!("x * {limit}"),
                    Ok(items.iter().map(|&x| arith(x, threshold, '*')).collect()),
                ),
                1 => (
                    format!("x + {limit}"),
                    Ok(items.iter().map(|&x| arith(x, threshold, '+')).collect()),
                ),
                2 => (
                    format!("x > {limit}"),
                    Ok(items.iter().map(|&x| compare(x, threshold)).collect()),
                ),
                _ => (
                    format!("if (x > {limit}) x else {init}"),
                    items
                        .iter()
                        .map(|&x| {
                            Ok(if truth(compare(x, threshold))? {
                                x
                            } else {
                                initial
                            })
                        })
                        .collect(),
                ),
            };
            let model = mapped.map_or(Model::Error, Model::List);
            (format!("List.map({list}, function(x) {text})"), model)
        }
        6 => {
            let mapped = items
                .iter()
                .enumerate()
                .map(|(i, &x)| arith(x, Scalar::Int(Some(i as i32 + 1)), '*'))
                .collect();
            (
                format!("List.map_with_index({list}, function(x, i) x * Num.to_r(i))"),
                Model::List(mapped),
            )
        }
        7 if all_int && !has_na && !items.is_empty() => {
            // Integer and double keys are one key type, so the keys are distinct integers and
            // the values the list's elements.
            let mut dict = "Dict.empty()".to_owned();
            for (at, &value) in items.iter().enumerate() {
                dict = format!("Dict.insert({dict}, {}L, {})", at + 1, scalar(value));
            }
            let model = fold(&items, &forwards, initial, |acc, x, i| {
                Ok(add(acc, arith(Scalar::Int(Some(i as i32 + 1)), x, '*')))
            });
            (
                format!("Dict.walk({dict}, {init}, function(acc, k, v) acc + k * v)"),
                model,
            )
        }
        8 if !has_na && (all_int || items.iter().all(|item| matches!(item, Scalar::Dbl(_)))) => {
            let mut distinct: Vec<Scalar> = Vec::new();
            for &item in &items {
                if !distinct.contains(&item) {
                    distinct.push(item);
                }
            }
            let order: Vec<usize> = (0..distinct.len()).collect();
            let model = walk_until(&distinct, &order, initial, |acc, x, _| {
                Ok(match truth(compare(acc, threshold))? {
                    true => (true, acc),
                    false => (false, add(acc, x)),
                })
            });
            (
                format!(
                    "Set.walk_until(Set.from_list({list}), {init}, function(acc, x) if (acc > {limit}) :Break(acc) else :Continue(acc + x))"
                ),
                model,
            )
        }
        _ => {
            let modulus = rng.below(5) + 2;
            let remainder = rng.below(modulus);
            let (text, predicate): (String, Box<dyn Fn(Scalar) -> Scalar>) =
                if all_int && rng.chance(1, 2) {
                    (
                        format!("x %% {modulus}L == {remainder}L"),
                        Box::new(move |x| match x {
                            Scalar::Int(Some(x)) => {
                                Scalar::Lgl(Some(x.rem_euclid(modulus as i32) == remainder as i32))
                            }
                            _ => Scalar::Lgl(None),
                        }),
                    )
                } else {
                    (
                        format!("x > {limit}"),
                        Box::new(move |x| compare(x, threshold)),
                    )
                };
            let answers = |order: &[usize]| -> Vec<(usize, Scalar)> {
                order.iter().map(|&at| (at, predicate(items[at]))).collect()
            };
            let (name, model) = match rng.below(9) {
                0 | 1 => {
                    let keep = rng.chance(1, 2);
                    let mut kept = Vec::new();
                    let mut model = None;
                    for (at, answer) in answers(&forwards) {
                        match truth(answer) {
                            Ok(passes) if passes == keep => kept.push(items[at]),
                            Ok(_) => {}
                            Err(()) => model = Some(Model::Error),
                        }
                        if model.is_some() {
                            break;
                        }
                    }
                    let name = if keep { "keep_if" } else { "drop_if" };
                    (name, model.unwrap_or(Model::List(kept)))
                }
                2 => (
                    "any",
                    search(
                        &answers(&forwards),
                        true,
                        |_| Model::Scalar(Scalar::Lgl(Some(true))),
                        Model::Scalar(Scalar::Lgl(Some(false))),
                    ),
                ),
                3 => (
                    "all",
                    search(
                        &answers(&forwards),
                        false,
                        |_| Model::Scalar(Scalar::Lgl(Some(false))),
                        Model::Scalar(Scalar::Lgl(Some(true))),
                    ),
                ),
                4 => {
                    let mut count = 0;
                    let mut model = None;
                    for (_, answer) in answers(&forwards) {
                        match truth(answer) {
                            Ok(passes) => count += i32::from(passes),
                            Err(()) => {
                                model = Some(Model::Error);
                                break;
                            }
                        }
                    }
                    ("count_if", model.unwrap_or(Model::Whole(i64::from(count))))
                }
                choice => {
                    let last = choice >= 7;
                    let index = choice % 2 == 0;
                    let order = if last { &backwards } else { &forwards };
                    let model = search(
                        &answers(order),
                        true,
                        |at| match index {
                            true => Model::FoundWhole(at as i64 + 1),
                            false => Model::Found(Some(items[at])),
                        },
                        Model::Found(None),
                    );
                    let name = match (last, index) {
                        (false, false) => "find_first",
                        (false, true) => "find_first_index",
                        (true, false) => "find_last",
                        (true, true) => "find_last_index",
                    };
                    (name, model)
                }
            };
            (format!("List.{name}({list}, function(x) {text})"), model)
        }
    };
    // An Array holds the same items, but the compiled loop must hand it back to tier 0, the
    // path an ALTREP list takes too. A traversal that returns a collection would return an
    // Array, which the model does not describe, so only the other ones use it.
    match array {
        Some(array) if call.starts_with("List.") && !matches!(model, Model::List(_)) => {
            (call.replacen(&list, &array, 1), model)
        }
        _ => (call, model),
    }
}

/// The items as a list literal, now and then, when they share one type and none is `NA`.
fn homogeneous_array(rng: &mut SplitMix64, items: &[Scalar]) -> Option<String> {
    // An Array holds no `NA`, so a list with one stays a list.
    let all_int = items
        .iter()
        .all(|item| matches!(item, Scalar::Int(Some(_))));
    let all_dbl = items
        .iter()
        .all(|item| matches!(item, Scalar::Dbl(Some(_))));
    if items.is_empty() || !(all_int || all_dbl) || !rng.chance(1, 4) {
        return None;
    }
    let rendered: Vec<String> = items.iter().map(|&item| scalar(item)).collect();
    Some(format!("[{}]", rendered.join(", ")))
}

/// Up to 24 numbers: integers, doubles or a mix, now and then `NA` or an integer near the limit,
/// which overflows when added.
fn random_items(rng: &mut SplitMix64) -> Vec<Scalar> {
    let length = rng.below(25);
    let kind = rng.below(3);
    let with_na = rng.chance(1, 4);
    let large = rng.chance(1, 8);
    (0..length)
        .map(|_| {
            let int = kind == 0 || (kind == 2 && rng.chance(1, 2));
            if with_na && rng.chance(1, 8) {
                return if int {
                    Scalar::Int(None)
                } else {
                    Scalar::Dbl(None)
                };
            }
            match int {
                true if large && rng.chance(1, 3) => {
                    Scalar::Int(Some(i32::MAX - rng.below(100) as i32))
                }
                true => Scalar::Int(Some(rng.below(80) as i32 - 20)),
                false => Scalar::Dbl(Some(rng.below(320) as f64 / 4.0 - 20.0)),
            }
        })
        .collect()
}

/// A `walk_from` start position: a whole number, or now and then one the library refuses.
fn random_start(rng: &mut SplitMix64, length: usize) -> (Option<usize>, String) {
    let start = rng.below(length + 4);
    match rng.below(6) {
        0 => (None, format!("{start}.5")),
        1 => (
            start.checked_sub(1).filter(|_| start > 0),
            format!("{start}L"),
        ),
        2 => (Some(start), format!("{}", start + 1)),
        _ => (Some(start), format!("{}L", start + 1)),
    }
}

fn fold(
    items: &[Scalar],
    order: &[usize],
    initial: Scalar,
    step: impl Fn(Scalar, Scalar, usize) -> Result<Scalar, ()>,
) -> Model {
    let mut state = initial;
    for &at in order {
        match step(state, items[at], at) {
            Ok(next) => state = next,
            Err(()) => return Model::Error,
        }
    }
    Model::Scalar(state)
}

fn walk_until(
    items: &[Scalar],
    order: &[usize],
    initial: Scalar,
    step: impl Fn(Scalar, Scalar, usize) -> Result<(bool, Scalar), ()>,
) -> Model {
    let mut state = initial;
    for &at in order {
        match step(state, items[at], at) {
            Ok((broke, next)) => {
                state = next;
                if broke {
                    break;
                }
            }
            Err(()) => return Model::Error,
        }
    }
    Model::Scalar(state)
}

/// Stops at the first answer equal to `stop`, an `NA` answer being an error.
fn search(
    answers: &[(usize, Scalar)],
    stop: bool,
    stopped: impl Fn(usize) -> Model,
    otherwise: Model,
) -> Model {
    for &(at, answer) in answers {
        match truth(answer) {
            Ok(passes) if passes == stop => return stopped(at),
            Ok(_) => {}
            Err(()) => return Model::Error,
        }
    }
    otherwise
}

fn is_na(value: Scalar) -> bool {
    matches!(
        value,
        Scalar::Int(None) | Scalar::Dbl(None) | Scalar::Lgl(None)
    )
}

/// A number as a double, `NaN` for `NA`.
fn number(value: Scalar) -> f64 {
    match value {
        Scalar::Int(Some(x)) => f64::from(x),
        Scalar::Dbl(Some(x)) => x,
        Scalar::Lgl(Some(x)) => f64::from(u8::from(x)),
        _ => f64::NAN,
    }
}

/// R's `+`, `-` and `*`: integer when both sides are, with overflow giving `NA`.
fn arith(left: Scalar, right: Scalar, operator: char) -> Scalar {
    match (left, right) {
        (Scalar::Int(a), Scalar::Int(b)) => Scalar::Int(a.zip(b).and_then(|(a, b)| {
            let value = match operator {
                '+' => a.checked_add(b),
                '-' => a.checked_sub(b),
                _ => a.checked_mul(b),
            };
            value.filter(|&value| value != i32::MIN)
        })),
        _ if is_na(left) || is_na(right) => Scalar::Dbl(None),
        _ => {
            let (a, b) = (number(left), number(right));
            Scalar::Dbl(Some(match operator {
                '+' => a + b,
                '-' => a - b,
                _ => a * b,
            }))
        }
    }
}

fn compare(left: Scalar, right: Scalar) -> Scalar {
    if is_na(left) || is_na(right) {
        return Scalar::Lgl(None);
    }
    Scalar::Lgl(Some(number(left) > number(right)))
}

/// A condition's value, an `NA` one being an error.
fn truth(value: Scalar) -> Result<bool, ()> {
    match value {
        Scalar::Lgl(Some(flag)) => Ok(flag),
        _ => Err(()),
    }
}

fn scalar(value: Scalar) -> String {
    match value {
        Scalar::Int(Some(x)) => format!("{x}L"),
        Scalar::Int(None) => "NA_integer_".to_owned(),
        Scalar::Dbl(Some(x)) => format!("{x:?}"),
        Scalar::Dbl(None) => "NA_real_".to_owned(),
        Scalar::Lgl(Some(true)) => "TRUE".to_owned(),
        Scalar::Lgl(Some(false)) => "FALSE".to_owned(),
        Scalar::Lgl(None) => "NA".to_owned(),
    }
}

fn render(model: &Model) -> String {
    match model {
        Model::Scalar(value) => scalar(*value),
        Model::List(items) => {
            let rendered: Vec<String> = items.iter().map(|&item| scalar(item)).collect();
            format!("list({})", rendered.join(", "))
        }
        Model::Found(Some(value)) => format!(":Ok({})", scalar(*value)),
        Model::Found(None) => ":Err(:NotFound)".to_owned(),
        Model::Whole(value) => format!("{value}i64"),
        Model::FoundWhole(value) => format!(":Ok({value}i64)"),
        Model::Error => "stop(\"the model fails\")".to_owned(),
    }
}

/// Typed closures over records, tuples and tags run as native functions once the JIT is on:
/// construction, field reads, `match` and recursion over a tagged union. Each program must give
/// the same values and errors with the JIT off, on, and forced, including where a field holds
/// `NA`, an integer overflows, or no arm matches.
#[test]
fn fuzz_typed_record_natives_agree_with_tier_zero() {
    with_interpreter(|| {
        let mut runs = 0;
        for_each_seed(150, |seed| {
            let mut rng = SplitMix64(seed);
            let program = record_program(&mut rng);
            let calls: Vec<String> = (0..5)
                .map(|_| {
                    let n = rng.below(12);
                    let x = ["1.5", "-2", "0", "NA_real_", "3.25", "1e308"][rng.below(6)];
                    let k = ["3L", "0L", "NA_integer_", "2147483647L", "-4L"][rng.below(5)];
                    format!("({n}L, {x}, {k})")
                })
                .collect();
            let modes = [Mode::Off, Mode::On, Mode::Stress];
            // SAFETY: the interpreter is installed.
            let outcomes: Vec<Vec<String>> = unsafe {
                modes
                    .iter()
                    .enumerate()
                    .map(|(index, &mode)| {
                        jit::install_mode(mode);
                        let suffix = format!("_{seed}_{index}");
                        let text = program.replace('@', &suffix);
                        run(&text);
                        let outcomes = calls
                            .iter()
                            .map(|call| run(&format!("total{suffix}{call}")))
                            .collect();
                        jit::install_mode(Mode::Off);
                        outcomes
                    })
                    .collect()
            };
            runs += 1;
            for (mode, outcome) in modes.iter().zip(&outcomes).skip(1) {
                for (index, (expected, got)) in outcomes[0].iter().zip(outcome).enumerate() {
                    assert_eq!(
                        expected, got,
                        "seed {seed}, {mode:?}, call total{}:\n{program}",
                        calls[index]
                    );
                }
            }
        });
        assert!(runs > 0);
    });
}

/// A program of typed functions over a record, a tagged union and a recursive tree, ending in
/// `total@(n, x, k)`, with `@` standing for a suffix that keeps each run's functions apart.
fn record_program(rng: &mut SplitMix64) -> String {
    let scalar = |rng: &mut SplitMix64| {
        [
            "x",
            "x * 2",
            "x - i",
            "i * k",
            "x / i",
            "max(x, i)",
            "min(k, i)",
            "abs(x) + 1",
            "k + 0.5",
            "i %/% 2L + k",
            "-x",
        ][rng.below(11)]
        .to_owned()
    };
    let mut arms = vec![
        format!(
            "    :Circle(r = r) => r * {}",
            ["r", "2", "x"][rng.below(3)]
        ),
        "    :Rect(w = w, h = h) => w * h".to_owned(),
        format!("    :Dot => {}", ["0", "x", "1L"][rng.below(3)]),
        "    :Pair(a = a, b = b) => a - b".to_owned(),
    ];
    shuffle(rng, &mut arms);
    arms.truncate(rng.below(arms.len()) + 1);
    if rng.chance(1, 2) {
        arms.push(format!(
            "    _ => {}",
            ["-1", "x", "NA_real_"][rng.below(3)]
        ));
    }
    let point_fields = if rng.chance(1, 2) {
        format!("(x = {}, y = {})", scalar(rng), scalar(rng))
    } else {
        format!("(y = {}, x = {})", scalar(rng), scalar(rng))
    };
    let accumulate = match rng.below(4) {
        0 => "acc <- acc + area@(s, x)",
        1 => "acc <- acc + area@(s, x) + p$x * p$y",
        2 => "acc <- acc + p[[\"y\"]] + depth@(tree@(i %% 4L, x))",
        _ => "acc <- acc + max(area@(s, x), p$x) + sum@(tree@(i %% 3L, x))",
    };
    format!(
        "shape@ <- function(i: integer, x: double, k: integer) {{
  m <- i %% 5L
  if (m == 0L) :Circle(r = {circle}) else if (m == 1L) :Rect(w = {width}, h = {height}) else if (m == 2L) :Dot else if (m == 3L) :Pair(a = {left}, b = {right}) else :Other(v = i)
}}
area@ <- function(s, x: double) -> double {{
  match (s) {{
{arms}
  }}
}}
point@ <- function(i: integer, x: double, k: integer) {point_fields}
tree@ <- function(d: integer, x: double) {{
  if (d <= 0L) return(:Leaf(value = x))
  :Node(left = tree@(d - 1L, x + 1), right = tree@(d - 2L, x * 2))
}}
depth@ <- function(t) -> integer {{
  match (t) {{
    :Leaf(value = v) => 1L
    :Node(left = l, right = r) => max(depth@(l), depth@(r)) + 1L
  }}
}}
sum@ <- function(t) -> double {{
  match (t) {{
    :Leaf(value = v) => v
    :Node(left = l, right = r) => sum@(l) + sum@(r)
  }}
}}
total@ <- function(n: integer, x: double, k: integer) -> double {{
  acc <- 0
  for (i in seq_len(n)) {{
    s <- shape@(i, x, k)
    p <- point@(i, x, k)
    {accumulate}
  }}
  acc
}}",
        circle = scalar(rng),
        width = scalar(rng),
        height = scalar(rng),
        left = scalar(rng),
        right = scalar(rng),
        arms = arms.join("\n"),
    )
}

/// The bodies of typed closures over vectors: whole-vector arithmetic and comparisons, element
/// reads and writes in and out of range, reductions of empty and `NA` vectors, and loops that
/// build vectors by index. `v` is `double[]`, `w` is `integer[]` and `n` is `integer`.
const VECTOR_BODIES: &[&str] = &[
    "sum(v * 2 + 1)",
    "sum(v + w)",
    "length(v) + length(w)",
    "max(v)",
    "min(w)",
    "sum(w)",
    "sum(v) / length(v)",
    "v[[n]]",
    "w[[n]] + 1L",
    "sum(v > 1)",
    "{ out <- rep(0, n); for (i in seq_len(n)) out[[i]] <- i * 0.5; sum(out) }",
    "{ out <- v; for (i in seq_along(out)) out[[i]] <- out[[i]] * 2; sum(out) + sum(v) }",
    "{ total <- 0L; for (x in w) total <- total + x; total }",
    "{ s <- 0; i <- 1L; while (i <= length(v)) { s <- s + v[[i]]; i <- i + 1L }; s }",
    "{ x <- v * w; y <- x - v; sum(y) / length(y) }",
    "{ k <- seq_len(n); sum(k * k) }",
    "{ u <- v; u[[1L]] <- 100; u[[1L]] + v[[1L]] }",
    "sqrt(sum(abs(v)))",
    "{ z <- w %% 3L; sum(z == 0L) }",
    "{ z <- w %/% 2L; sum(z) }",
    "{ total <- 0; for (i in seq_len(n)) { if (i %% 2L == 0L) next; if (i > 7L) break; total <- total + v[[1L]] }; total }",
];

const VECTOR_ARGUMENTS: &[(&str, &str, &str)] = &[
    ("c(1, 2.5, -3, 4)", "c(2L, 5L, 7L, 1L)", "3L"),
    ("c(0.5, 2)", "1:2", "1L"),
    ("c(1, NA, 3)", "c(1L, NA, 3L)", "2L"),
    ("0[0L]", "1L[0L]", "0L"),
    ("c(1e308, 1e308)", "c(2147483647L, 1L)", "2L"),
    ("c(3, 4, 5)", "c(1L, 2L, 3L)", "5L"),
    ("2", "4L", "1L"),
    ("c(NaN, 1)", "c(-1L, -2L)", "-1L"),
];

/// Random typed closures over vectors give the same values and errors as tier 0, and leave no
/// native value alive once they return.
#[test]
fn fuzz_typed_vector_closures_agree_with_tier_zero() {
    with_interpreter(|| {
        let (mut runs, mut compiled_runs) = (0, 0);
        for_each_seed(300, |seed| {
            let mut rng = SplitMix64(seed);
            let body = VECTOR_BODIES[rng.below(VECTOR_BODIES.len())];
            let returned = ["double", "integer", ""][rng.below(3)];
            let arrow = if returned.is_empty() {
                String::new()
            } else {
                format!(" -> {returned}")
            };
            let definition =
                format!("function(v: double[], w: integer[], n: integer){arrow} {{ {body} }}");
            let calls: Vec<String> = (0..4)
                .map(|_| {
                    let (v, w, n) = VECTOR_ARGUMENTS[rng.below(VECTOR_ARGUMENTS.len())];
                    // The arguments are variables, since the typed core takes values it can read
                    // without forcing a promise.
                    format!("{{ v <- {v}; w <- {w}; n <- {n}; FUNCTION(v, w, n) }}")
                })
                .collect();
            // SAFETY: the interpreter is installed.
            let (reference, compiled, typed) = unsafe {
                let run_all = |name: &str, mode: Mode| {
                    jit::install_mode(mode);
                    run(&format!("{name} <- {definition}"));
                    let outcomes: Vec<String> = calls
                        .iter()
                        .map(|call| run(&call.replace("FUNCTION", name)))
                        .collect();
                    jit::install_mode(Mode::Off);
                    outcomes
                };
                let reference = run_all(&format!("vector_reference_{seed}"), Mode::Off);
                let name = format!("vector_compiled_{seed}");
                let compiled = run_all(&name, Mode::On);
                let function = lower::parse_text(&name, "<test>")
                    .and_then(|parsed| eval::eval(parsed.element(0), values::global_env()));
                let typed = function.is_ok_and(typed::has_compiled);
                (reference, compiled, typed)
            };
            runs += 1;
            compiled_runs += usize::from(typed);
            for (index, (expected, outcome)) in reference.iter().zip(&compiled).enumerate() {
                assert_eq!(
                    expected,
                    outcome,
                    "seed {seed}, call {}: {} with\nFUNCTION <- {definition}",
                    index + 1,
                    calls[index]
                );
            }
            // SAFETY: the typed core's counters are thread-local and only read.
            let live = unsafe { typed::values::ry_live_objects() };
            assert_eq!(
                live, 0,
                "seed {seed} leaked {live} native values with\nf <- {definition}"
            );
        });
        eprintln!("{compiled_runs} of {runs} closures ran on the typed core");
        assert!(
            // A third of the closures declare a return type their body does not produce, and the
            // typed core leaves those to the interpreter, which reports the failed check.
            runs < 50 || compiled_runs * 2 > runs - runs / 3,
            "only {compiled_runs} of {runs} closures ran on the typed core"
        );
    });
}

#[test]
fn typed_core_keeps_tier_zero_semantics_at_scope_and_na_edges() {
    // Each case defines `FUNCTION` and calls it with variables, which the typed core reads
    // without forcing a promise.
    let cases: &[(&str, &[&str])] = &[
        // A name a loop body or a branch creates is unset on the path that skips it.
        (
            "function(n: integer) -> integer { for (i in seq_len(n)) { v <- rep(0, 2L) }; length(v) }",
            &["{ x <- 2L; FUNCTION(x) }", "{ x <- 0L; FUNCTION(x) }"],
        ),
        (
            "function(b: logical) -> integer { if (b) { v <- rep(0, 3L) }; length(v) }",
            &["{ x <- TRUE; FUNCTION(x) }", "{ x <- FALSE; FUNCTION(x) }"],
        ),
        // Both branches set it, so it is set after the `if`.
        (
            "function(b: logical) -> integer { if (b) y <- 1L else y <- 2L; y }",
            &["{ x <- TRUE; FUNCTION(x) }", "{ x <- FALSE; FUNCTION(x) }"],
        ),
        (
            "function(n: integer) -> integer { k <- 0L; while (k < n) { s <- k; k <- k + 1L }; s }",
            &["{ x <- 3L; FUNCTION(x) }", "{ x <- 0L; FUNCTION(x) }"],
        ),
        // The loop ends where it started even when the body reassigns the end's variable.
        (
            "function(m: integer) -> integer { n <- m; s <- 0L; for (i in seq_len(n)) { s <- s + 1L; n <- 2L }; s }",
            &["{ x <- 5L; FUNCTION(x) }"],
        ),
        (
            "function(m: integer) -> integer { n <- m; s <- 0L; for (n in 1:n) s <- s + 1L; s }",
            &["{ x <- 3L; FUNCTION(x) }"],
        ),
        // An `if` whose branches differ in type, and an `if` without `else`.
        (
            "function(b: logical) -> integer { x <- if (b) 1L else 2.5; length(x) }",
            &["{ x <- TRUE; FUNCTION(x) }"],
        ),
        (
            "function(b: logical) -> integer | NULL if (b) 1L",
            &["{ x <- FALSE; FUNCTION(x) }"],
        ),
        // An `if` whose branches are such `if`s has a value nothing may read either, even
        // when its own branches agree.
        (
            "function(x: character) (if (x == \"a\") (if (x == \"b\") 1 else 0L) else (if (x == \"b\") 1 else 0L))",
            &["{ a <- \"a\"; FUNCTION(a) }", "{ a <- \"c\"; FUNCTION(a) }"],
        ),
        (
            "function(b: logical) if (b) (if (b) 1 else 0L)",
            &["{ x <- TRUE; FUNCTION(x) }", "{ x <- FALSE; FUNCTION(x) }"],
        ),
        (
            "function(b: logical, c: logical) if (b) (if (c) 1 else 0L) else return(2L)",
            &[
                "{ x <- TRUE; y <- FALSE; FUNCTION(x, y) }",
                "{ x <- FALSE; y <- FALSE; FUNCTION(x, y) }",
            ],
        ),
        // A local function sees the names where it is defined, and the latest value of each.
        (
            "function(n: integer) -> integer { y <- 1L; g <- function(k: integer) -> integer k + y; \
             h <- function(y: integer) -> integer g(0L); h(n) }",
            &["{ x <- 100L; FUNCTION(x) }"],
        ),
        (
            "function(x: integer) -> integer { h <- function(y: integer) -> integer y + x; x <- 100L; h(1L) }",
            &["{ a <- 2L; FUNCTION(a) }"],
        ),
        (
            "function(b: logical, x: integer) -> integer { g <- function(y: integer) -> integer y + 1L; \
             if (b) g <- function(y: integer) -> integer y * 10L; g(x) }",
            &[
                "{ a <- FALSE; z <- 2L; FUNCTION(a, z) }",
                "{ a <- TRUE; z <- 2L; FUNCTION(a, z) }",
            ],
        ),
        // `seq_along(NULL)` is empty.
        (
            "function(n: integer) -> integer { x <- NULL; s <- n; for (i in seq_along(x)) s <- s + 1L; s }",
            &["{ a <- 0L; FUNCTION(a) }"],
        ),
        // A double `%%` that loses all accuracy warns, and `NA` formats as R does.
        (
            "function(a: double, b: double) -> double a %% b",
            &["{ x <- 1e20; y <- 3; FUNCTION(x, y) }"],
        ),
        (
            "function(x: integer) -> character as.character(x)",
            &["{ a <- NA_integer_; FUNCTION(a) }"],
        ),
    ];
    with_interpreter(|| {
        for (case, &(definition, calls)) in cases.iter().enumerate() {
            // SAFETY: the interpreter is installed.
            let (reference, compiled) = unsafe {
                let run_all = |name: &str, mode: Mode| {
                    jit::install_mode(mode);
                    run(&format!("{name} <- {definition}"));
                    let outcomes: Vec<String> = calls
                        .iter()
                        .map(|call| run(&call.replace("FUNCTION", name)))
                        .collect();
                    jit::install_mode(Mode::Off);
                    outcomes
                };
                let reference = run_all(&format!("edge_reference_{case}"), Mode::Off);
                let compiled = run_all(&format!("edge_compiled_{case}"), Mode::On);
                (reference, compiled)
            };
            assert_eq!(reference, compiled, "case {case}: FUNCTION <- {definition}");
            // SAFETY: the typed core's counters are thread-local and only read.
            let live = unsafe { typed::values::ry_live_objects() };
            assert_eq!(live, 0, "case {case} leaked {live} native values");
        }
    });
}

/// How far the cases of one test may raise the process's peak resident memory. Other tests run
/// in parallel, so the bound leaves them room; a value built in full before a size check fails
/// costs gigabytes.
const PEAK_GROWTH_LIMIT: u64 = 1 << 30;

/// The process's peak resident memory in bytes (`VmHWM`), where the system reports it.
fn peak_resident_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
    let kilobytes: u64 = line
        .trim_start_matches("VmHWM:")
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    Some(kilobytes * 1024)
}

#[test]
fn typed_core_keeps_tier_zero_semantics_for_records_tags_and_text() {
    // Each case runs on tier 0 and on the typed core, which must agree on every value and error,
    // and the typed core must take it. The cases cover boxes built and read natively, `match`
    // over a known union and over any tag from R, results, dictionaries and text.
    let helpers = [
        "tier_parse <- function(row: Str) -> Result<I64, :Bad> \
         match (Str.to_i64(row)) { :Ok(v) => :Ok(v * 2i64)\n :Err(_) => :Err(:Bad) }",
        "tier_area <- function(r: Record{w: F64, h: F64}) -> F64 r$w * r$h",
        "tier_bump <- function(found: Result<F64, :Missing>) -> Result<F64, :Missing> \
         match (found) { :Ok(v) => if (v >= 2) :Err(:Missing) else :Ok(v + 1)\n :Err(_) => :Ok(1) }",
        "tier_person <- function(row: Str) -> Result<Record{team: Str, score: F64}, :Bad | :Low> { \
         parts <- Str.split_on(row, \",\")\n match (Str.to_f64(parts[[2]])) { :Err(_) => :Err(:Bad)\n \
         :Ok(score) => if (score < 0) :Err(:Low) else :Ok((team = parts[[1]], score = score)) } }",
        "tier_grow <- function(acc: Record{n: I64, values: List<F64>}, i: I64, count: I64) -> \
         Record{n: I64, values: List<F64>} { if (i > count) return(acc)\n grown <- tier_grow((..acc, \
         values = List.append(acc$values, Num.to_f64(i))), i + 1i64, count)\n grown }",
        "tier_keep <- function(xs: List<I64>, n: I64) -> I64 if (n == 0i64) List.len(xs) else { \
         ys <- List.append(xs, n)\n tier_keep(ys, n - 1i64) + List.len(ys) }",
        "tier_unread <- function(xs: List<I64>, n: I64) -> I64 if (n == 0i64) 0i64 else if \
         (n > 3i64) tier_unread([n], n - 1i64) else 1i64 + tier_unread([n], n - 1i64)",
        "tier_bottom <- function(xs: List<I64>, n: I64) -> I64 if (n == 0i64) xs[[100i64]] else { \
         ys <- List.append(xs, n)\n tier_bottom(ys, n - 1i64) + 1i64 }",
    ];
    let cases: &[(&str, &[&str])] = &[
        // A record's fields sit in name order, whatever order the literal gives them in, and a
        // record passes natively to a typed closure.
        (
            "function(n: I64) -> F64 { r <- (h = 2, w = Num.to_f64(n)); tier_area(r) + r$h }",
            &["{ x <- 3i64; FUNCTION(x) }"],
        ),
        // A tag union built in the body is matched exhaustively, with payloads bound by
        // position and by name.
        (
            "function(n: I64) -> F64 { t <- if (n > 0i64) :Pos(Num.to_f64(n)) else if (n < 0i64) \
             :Neg(by = 1) else :Zero\n match (t) { :Pos(v) => v * 2\n :Neg(by = b) => -b\n :Zero => 0 } }",
            &[
                "{ x <- 4i64; FUNCTION(x) }",
                "{ x <- -4i64; FUNCTION(x) }",
                "{ x <- 0i64; FUNCTION(x) }",
            ],
        ),
        // A tag from R is any tag: a shape no arm names leaves the call to tier 0, which raises
        // the error that no arm matches.
        (
            "function(t: :A(F64) | :B) -> F64 match (t) { :A(v) => v + 1\n :B => 0\n :A(..) => -1 }",
            &[
                "{ x <- :A(2.5); FUNCTION(x) }",
                "{ x <- :B; FUNCTION(x) }",
                "{ x <- :C; FUNCTION(x) }",
                "{ x <- :A(\"s\"); FUNCTION(x) }",
            ],
        ),
        // A tag from R whose payload is a ry list converts deeply. An empty list converts when
        // its storage records the item type, and a bare `[]` leaves the call to tier 0.
        (
            "function(t: :Many(List<I64>) | :One(I64)) -> I64 match (t) { :Many(xs) => \
             List.sum(xs)\n :One(x) => x }",
            &[
                "{ x <- :Many([1i64, 2i64, 39i64]); FUNCTION(x) }",
                "{ x <- :Many(.ry_items([], \"I64\")); FUNCTION(x) }",
                "{ x <- :Many([]); FUNCTION(x) }",
            ],
        ),
        // A tag from R of a shape the annotation rejects, such as `:One(2.5)` for `:One(I64)`,
        // gives up for that shape alone: the function keeps its code for the calls after it. A
        // whole double converts to the declared `I64` as the interpreter's return check does.
        (
            "function(t: :One(I64) | :Two) -> I64 match (t) { :One(x) => x\n :Two => 0i64 }",
            &[
                "{ x <- :One(3i64); FUNCTION(x) }",
                "{ x <- :One(2.5); FUNCTION(x) }",
                "{ x <- :One(2); FUNCTION(x) }",
                "{ x <- :One(\"s\"); FUNCTION(x) }",
                "{ x <- :Two; FUNCTION(x) }",
            ],
        ),
        // Lists of lists, of strings and of tags convert too, and a list whose items differ
        // in type is released before the call falls back.
        (
            "function(t: :Rows(List<List<F64>>) | :Names(List<Str>) | :Kids(List<:Leaf(I64)>)) \
             -> F64 match (t) { :Rows(rows) => List.walk(rows, 0, \\(acc, r) acc + \
             Num.to_f64(List.len(r)))\n :Names(ns) => Num.to_f64(List.len(ns))\n \
             :Kids(ks) => List.walk(ks, 0, \\(acc, k) acc + match (k) { :Leaf(v) => Num.to_f64(v) }) }",
            &[
                "{ x <- :Rows([[1.5, 2.5], [3.5]]); FUNCTION(x) }",
                "{ x <- :Names([\"a\", \"b\"]); FUNCTION(x) }",
                "{ x <- :Kids([:Leaf(1i64), :Leaf(2i64)]); FUNCTION(x) }",
                "{ x <- :Rows([[1.5], [:Leaf(1i64)]]); FUNCTION(x) }",
            ],
        ),
        // A tag result crosses back to R.
        (
            "function(n: I64) -> Result<I64, :Odd> if (n %% 2i64 == 0i64) :Ok(n) else :Err(:Odd)",
            &["{ x <- 4i64; FUNCTION(x) }", "{ x <- 3i64; FUNCTION(x) }"],
        ),
        // Parsing gives a result, and `Result.with_default` unwraps it.
        (
            "function(s: Str) -> F64 Result.with_default(Str.to_f64(s), -1) + \
             Num.to_f64(Result.with_default(Str.to_i64(s), 7i64))",
            &[
                "{ x <- \"42\"; FUNCTION(x) }",
                "{ x <- \"2.5\"; FUNCTION(x) }",
                "{ x <- \"nan\"; FUNCTION(x) }",
                "{ x <- \"x\"; FUNCTION(x) }",
            ],
        ),
        // Tags with string payloads built on different branches of a loop body and matched after
        // the branches join: no box is built, and each pass reads the payload of the tag it
        // built, not one an earlier pass left behind.
        (
            "function(rows: List<Str>) -> F64 { total <- 0\n for (row in rows) { \
             found <- if (Str.count_utf8_bytes(row) > 20i64) :Long(row) else \
             match (Str.to_f64(row)) { :Ok(v) => :Num(v, row)\n :Err(_) => :Bad }\n \
             total <- total + match (found) { :Long(text) => Num.to_f64(Str.count_utf8_bytes(text))\n \
             :Num(v, text) => v + Num.to_f64(Str.count_utf8_bytes(text))\n :Bad => -1 } }\n total }",
            &[
                "{ x <- List.from_r(c(\"1.5\", \"a string that is longer than twenty bytes\", \"x\", \
                 \"22\", \"another string that is longer than twenty bytes\", \"nope\", \"3\")); \
                 FUNCTION(x) }",
                "{ x <- List.from_r(c(\"x\", \"y\")); FUNCTION(x) }",
            ],
        ),
        // A mapped typed closure, its `:Ok` payloads kept, and a dictionary folded and updated.
        (
            "function(rows: List<Str>) -> F64 { parsed <- List.map(rows, tier_parse)\n \
             kept <- List.keep_oks(parsed, function(p: Result<I64, :Bad>) -> Result<I64, :Bad> p)\n \
             totals <- List.walk(rows, Dict.empty(), function(d: Dict<Str, F64>, row: Str) -> Dict<Str, F64> \
             Dict.update(d, row, function(found: Result<F64, :Missing>) -> Result<F64, :Missing> \
             if (row == \"drop\") :Err(:Missing) else :Ok(Result.with_default(found, 0) + 1)))\n \
             Num.to_f64(List.sum(kept)) + Result.with_default(Dict.get(totals, \"1\"), -10) + \
             Result.with_default(Dict.get(totals, \"drop\"), -100) }",
            &[
                "{ x <- List.from_r(c(\"1\", \"x\", \"1\", \"drop\", \"5\")); FUNCTION(x) }",
                "{ x <- List.from_r(c(\"x\", \"y\")); FUNCTION(x) }",
            ],
        ),
        // A dictionary update that reads the payload where the key is found and where it is
        // missing, and removes a key it set before, by a function written at the call and by a
        // typed closure.
        (
            "function(rows: List<Str>) -> F64 { \
             inline <- List.walk(rows, Dict.empty(), function(d: Dict<Str, F64>, row: Str) -> Dict<Str, F64> \
             Dict.update(d, row, function(found: Result<F64, :Missing>) -> Result<F64, :Missing> \
             match (found) { :Ok(v) => if (v >= 2) :Err(:Missing) else :Ok(v + 1)\n :Err(_) => :Ok(1) }))\n \
             called <- List.walk(rows, Dict.empty(), function(d: Dict<Str, F64>, row: Str) -> Dict<Str, F64> \
             Dict.update(d, row, tier_bump))\n \
             Num.to_f64(Dict.len(inline)) * 1000 + Result.with_default(Dict.get(inline, \"b\"), -1) * 100 + \
             Num.to_f64(Dict.len(called)) * 10 + Result.with_default(Dict.get(called, \"a\"), -1) }",
            &[
                "{ x <- List.from_r(c(\"a\", \"b\", \"a\", \"c\", \"a\", \"b\")); FUNCTION(x) }",
                "{ x <- List.from_r(c(\"a\", \"a\", \"a\", \"a\")); FUNCTION(x) }",
                "{ x <- List.from_r(character(0)); FUNCTION(x) }",
            ],
        ),
        // Text: number formatting, repetition, case, splitting, joining and byte counts of
        // inline and heap strings. An f-string runs as `paste0`, which this interpreter without
        // base R lacks.
        (
            "function(n: I64, s: Str) -> Str { t <- Str.concat(Str.concat(s, \"-\"), Num.to_str(n))\n \
             u <- Str.concat(Str.repeat(t, 3), Str.with_ascii_uppercased(s))\n \
             parts <- Str.split_on(u, \"-\")\n \
             Str.concat(Str.join_with(parts, \"+\"), Num.to_str(Str.count_utf8_bytes(u))) }",
            &[
                "{ k <- 12i64; x <- \"ab\"; FUNCTION(k, x) }",
                "{ k <- 0i64; x <- \"héllo wörld, long enough\"; FUNCTION(k, x) }",
                "{ k <- 1i64; x <- \"\"; FUNCTION(k, x) }",
            ],
        ),
        // A split whose pieces are only read at fixed positions builds no list. A read past the
        // last piece is the error the list raises, a piece is read after the string's variable
        // changed, and a list that is assigned again on a branch or in a loop reads the split
        // it then holds.
        (
            "function(row: Str) -> Str { parts <- Str.split_on(row, \",\")\n \
             row <- \"x,y,z\"\n \
             Str.concat(Str.concat(parts[[3]], \"|\"), parts[[1]]) }",
            &[
                "{ x <- \"a,b,c\"; FUNCTION(x) }",
                "{ x <- \",b,a piece long enough for the heap,d\"; FUNCTION(x) }",
                "{ x <- \"a,b\"; FUNCTION(x) }",
                "{ x <- \"\"; FUNCTION(x) }",
            ],
        ),
        (
            "function(row: Str, other: Str, swap: Bool) -> Str { \
             parts <- Str.split_on(row, \"::\")\n \
             if (swap) parts <- Str.split_on(other, \"\")\n \
             first <- parts[[1]]\n total <- parts[[2]]\n \
             for (i in List.range(1, 3)) { total <- Str.concat(total, parts[[1]])\n \
             parts <- Str.split_on(Str.concat(first, Num.to_str(i)), \"1\") }\n \
             Str.concat(total, parts[[1]]) }",
            &[
                "{ x <- \"k1::v1::w\"; y <- \"whole\"; b <- FALSE; FUNCTION(x, y, b) }",
                "{ x <- \"a string long enough for the heap::é\"; y <- \"\"; b <- FALSE; FUNCTION(x, y, b) }",
                "{ x <- \"k1::v1\"; y <- \"whole\"; b <- TRUE; FUNCTION(x, y, b) }",
                "{ x <- \"k1\"; y <- \"whole\"; b <- FALSE; FUNCTION(x, y, b) }",
            ],
        ),
        // A loop that wraps its own value constructs a shape the `match` above it must already
        // test for on the first call.
        (
            "function(t: :Seed | :Wrapped(:Seed), n: I64) -> F64 { cur <- t\n total <- 0\n \
             i <- 0i64\n while (i < n) { total <- total + match (cur) { :Wrapped(x) => 1\n _ => 0 }\n \
             cur <- :Wrapped(cur)\n i <- i + 1i64 }\n total }",
            &[
                "{ x <- :Seed; k <- 3i64; FUNCTION(x, k) }",
                "{ x <- :Seed; k <- 3i64; FUNCTION(x, k) }",
            ],
        ),
        // A repeated string longer than R allows fails instead of aborting.
        (
            "function(s: Str, n: I64) -> I64 Str.count_utf8_bytes(Str.repeat(s, n))",
            &[
                "{ x <- \"ab\"; k <- 3i64; FUNCTION(x, k) }",
                "{ x <- \"ab\"; k <- 4000000000i64; FUNCTION(x, k) }",
            ],
        ),
        (
            "function(s: Str) -> Bool Str.starts_with(s, \"ab\") && !Str.ends_with(s, \"z\")",
            &[
                "{ x <- \"abc\"; FUNCTION(x) }",
                "{ x <- \"abz\"; FUNCTION(x) }",
                "{ x <- \"b\"; FUNCTION(x) }",
            ],
        ),
        // A record field holds a list. Each update copies the list the old record still holds,
        // and the copy's capacity grows from its length, past the point where doubling a shared
        // list's capacity on every copy used to ask for gigabytes.
        (
            "function(n: I64) -> I64 { column <- (name = \"a\", values = [0i64])\n \
             original <- column\n i <- 0i64\n while (i < n) { column <- (..column, values = \
             List.append(column$values, i))\n i <- i + 1i64 }\n \
             List.sum(column$values) + List.len(original$values) }",
            &["{ k <- 40i64; FUNCTION(k) }", "{ k <- 0i64; FUNCTION(k) }"],
        ),
        (
            "function(n: I64) -> List<List<I64>> List.append([[n], [n, n]], List.repeat(0i64, 2))",
            &["{ k <- 7i64; FUNCTION(k) }"],
        ),
        (
            "function(n: I64) -> I64 { rows <- [[n], [n, n]]\n total <- 0i64\n \
             for (row in rows) total <- total + List.sum(row)\n total + List.len(rows[[2]]) }",
            &["{ k <- 7i64; FUNCTION(k) }"],
        ),
        // An item read out of a list borrows it while the list holds it, and owns a reference
        // where the list is reassigned, returned or read for the last time before the item.
        (
            "function(rows: List<List<I64>>, x: I64) -> I64 { hits <- 0i64\n i <- 1i64\n \
             while (i <= List.len(rows)) { row <- rows[[i]]\n k <- 1i64\n \
             while (k <= List.len(row)) { if (row[[k]] == x) hits <- hits + i\n k <- k + 1i64 }\n \
             i <- i + 1i64 }\n hits }",
            &["{ a <- [[1i64, 2i64], [2i64, 3i64, 2i64]]; b <- 2i64; FUNCTION(a, b) }"],
        ),
        (
            "function(n: I64) -> I64 { rows <- [[n], [n, n]]\n first <- rows[[1]]\n \
             rows <- List.set(rows, 1, [0i64])\n List.sum(first) + List.sum(rows[[1]]) + List.len(rows) }",
            &["{ k <- 5i64; FUNCTION(k) }"],
        ),
        (
            "function(n: I64) -> List<I64> { rows <- [[n], [n, n]]\n row <- rows[[2]]\n row }",
            &["{ k <- 5i64; FUNCTION(k) }"],
        ),
        (
            "function(n: I64) -> List<I64> { rows <- [[n, n + 1i64], [n]]\n row <- rows[[1]]\n \
             List.append(row, List.len(rows)) }",
            &["{ k <- 5i64; FUNCTION(k) }"],
        ),
        // A copy of a record box owns a reference, so taking a field out of the box leaves the
        // copy's field in place.
        (
            "function(n: I64) -> I64 { rs <- [(items = [n, n, n], label = \"ab\")]\n r <- rs[[1]]\n \
             r2 <- r\n xs <- r$items\n k <- List.len(r2$items)\n s <- r$label\n \
             List.len(xs) + k + Str.count_utf8_bytes(s) }",
            &["{ k <- 5i64; FUNCTION(k) }"],
        ),
        (
            "function(n: I64) -> Record{name: Str, values: List<I64>} (name = \"b\", values = [n, n + 1i64])",
            &["{ k <- 1i64; FUNCTION(k) }"],
        ),
        // A `return` of a comparison and a later `Bool.false` join as a logical.
        (
            "function(x: I64, y: I64) -> Bool { if (x < y) return(Bool.true)\n Bool.false }",
            &[
                "{ a <- 1i64; b <- 2i64; FUNCTION(a, b) }",
                "{ a <- 2i64; b <- 1i64; FUNCTION(a, b) }",
            ],
        ),
        (
            "function(n: I64) -> I64 List.sum(List.drop_last([n], 1)) + List.sum(List.repeat(n, 0i64) * 2i64)",
            &["{ k <- 3i64; FUNCTION(k) }"],
        ),
        // A merge sort with the comparator inlined: stable, so equal keys keep their order, and
        // the strings it compares order as R's `<` does.
        (
            "function(n: I64) -> List<Tuple{Str, I64}> { xs <- List.map(List.range(1, n), \\(i) \
             (if (i %% 2i64 == 0i64) \"b\" else \"a\", i %% 3i64))\n \
             List.sort_with(xs, \\(a, b) match (Num.compare(b[[2]], a[[2]])) { \
             :EQ => if (a[[1]] < b[[1]]) :LT else if (a[[1]] > b[[1]]) :GT else :EQ\n \
             order => order }) }",
            &[
                "{ k <- 9i64; FUNCTION(k) }",
                "{ k <- 1i64; FUNCTION(k) }",
                "{ k <- 0i64; FUNCTION(k) }",
            ],
        ),
        (
            "function(xs: List<Str>, s: Str) -> List<Bool> xs <= s",
            &["{ a <- List.from_r(c(\"B\", \"a\", \"b\", \"\")); b <- \"b\"; FUNCTION(a, b) }"],
        ),
        // Two loops that each set `t` before reading it fuse; they stay apart where the producer
        // reads `t` after its store or carries it into its next iteration.
        (
            "function(xs: List<I64>) -> I64 { ys <- .ry_items(List.with_capacity(List.len(xs)), \"I64\")\n \
             for (x in xs) { t <- x * 2i64\n ys <- List.append(ys, t + 1i64) }\n total <- 0i64\n \
             for (y in ys) { t <- y * 3i64\n total <- total + t }\n total }",
            &["{ a <- [1i64, 2i64, 3i64, 4i64, 5i64]; FUNCTION(a) }"],
        ),
        (
            "function(xs: List<I64>) -> I64 { ys <- .ry_items(List.with_capacity(List.len(xs)), \"I64\")\n acc <- 0i64\n \
             for (x in xs) { t <- x * 2i64\n ys <- List.append(ys, x)\n acc <- acc + t }\n \
             total <- 0i64\n for (y in ys) { t <- y * 100i64\n total <- total + t }\n total + acc }",
            &["{ a <- [1i64, 2i64, 3i64, 4i64, 5i64]; FUNCTION(a) }"],
        ),
        (
            "function(xs: List<I64>) -> I64 { ys <- .ry_items(List.with_capacity(List.len(xs)), \"I64\")\n t <- 0i64\n \
             for (x in xs) { ys <- List.append(ys, x + t)\n t <- x }\n total <- 0i64\n \
             for (y in ys) { t <- y * 100i64\n total <- total + t }\n total }",
            &["{ a <- [1i64, 2i64, 3i64, 4i64, 5i64]; FUNCTION(a) }"],
        ),
        // A map, a filter and a walk in a row run as one loop that builds neither list, and the
        // lists' lengths are still known after it. The call is left to tier 0 where a row lacks
        // a piece and where no row is kept, as it is with the lists built.
        (
            "function(rows: List<Str>) -> F64 { parsed <- List.map(rows, tier_person)\n \
             people <- List.keep_oks(parsed, function(p: Result<Record{team: Str, score: F64}, :Bad | :Low>) \
             -> Result<Record{team: Str, score: F64}, :Bad | :Low> p)\n \
             totals <- List.walk(people, Dict.empty(), function(seen: Dict<Str, F64>, \
             person: Record{team: Str, score: F64}) -> Dict<Str, F64> Dict.update(seen, person$team, \
             function(found: Result<F64, :Missing>) -> Result<F64, :Missing> \
             :Ok(Result.with_default(found, 0) + person$score)))\n \
             Result.with_default(Dict.get(totals, \"a\"), -1) + 10 * Result.with_default(Dict.get(totals, \"b\"), -1) \
             + 100 * Num.to_f64(List.len(parsed) - List.len(people)) + 1000 * Num.to_f64(List.len(people)) }",
            &[
                "{ x <- List.from_r(c(\"a,1.5\", \"b,2\", \"a,3\")); FUNCTION(x) }",
                "{ x <- List.from_r(c(\"a,1.5\", \"b,x\", \"a,-3\", \"c,4\", \"a,0.25\")); FUNCTION(x) }",
                "{ x <- List.from_r(c(\"a,x\", \"b,-1\")); FUNCTION(x) }",
                "{ x <- List.from_r(c(\"a,1\", \"b\", \"a,2\")); FUNCTION(x) }",
                "{ x <- List.from_r(character(0)); FUNCTION(x) }",
            ],
        ),
        // The loop a list is fused into makes the list the loop after it builds, and that list
        // is returned.
        (
            "function(rows: List<Str>) -> List<I64> { parsed <- List.map(rows, tier_parse)\n \
             kept <- List.keep_oks(parsed, function(p: Result<I64, :Bad>) -> Result<I64, :Bad> p)\n \
             List.map(kept, \\(v) v + 1i64) }",
            &[
                "{ x <- List.from_r(c(\"1\", \"x\", \"20\", \"300\")); FUNCTION(x) }",
                "{ x <- List.from_r(c(\"x\", \"y\")); FUNCTION(x) }",
            ],
        ),
        // Two maps and a walk, whose state starts at the length of the first mapped list and
        // whose function reads it. A product that overflows gives up the fused loop as it does
        // the loop on its own.
        (
            "function(xs: List<I64>) -> I64 { a <- List.map(xs, \\(x) x * 2i64)\n n <- List.len(a)\n \
             b <- List.map(a, \\(x) x + n)\n List.walk(b, n, \\(acc, v) acc + v * n) + List.len(b) }",
            &[
                "{ x <- [1i64, 2i64, 39i64]; FUNCTION(x) }",
                "{ x <- [7i64]; FUNCTION(x) }",
                "{ x <- [1i64, 9007199254740993i64 * 1024i64, 3i64]; FUNCTION(x) }",
            ],
        ),
        // A `for` loop that appends and leaves early feeds the walk after it.
        (
            "function(n: I64) -> I64 { kept <- .ry_items(List.with_capacity(n), \"I64\")\n \
             for (i in List.range(1, n)) { if (i %% 3i64 != 0i64) kept <- List.append(kept, i * i)\n \
             if (i > 7i64) break }\n List.walk(kept, 0i64, \\(acc, v) acc + v) + List.len(kept) }",
            &[
                "{ n <- 5i64; FUNCTION(n) }",
                "{ n <- 20i64; FUNCTION(n) }",
                "{ n <- 0i64; FUNCTION(n) }",
                "{ n <- -1i64; FUNCTION(n) }",
            ],
        ),
        // A list of doubles holds no `NaN`, so a mapped `NaN` gives up the call although the
        // list it would have been stored in is never built.
        (
            "function(xs: List<F64>) -> F64 { a <- List.map(xs, \\(x) x / x)\n \
             List.walk(a, 0.5, \\(acc, v) acc + v) + Num.to_f64(List.len(a)) }",
            &[
                "{ x <- [1.5, 2, 4]; FUNCTION(x) }",
                "{ x <- [1.5, 0, 4]; FUNCTION(x) }",
            ],
        ),
        // Two maps of doubles and a walk become one loop through the `NaN` test the first
        // fusion leaves, and a mapped `NaN` in the second map still gives up the call.
        (
            "function(xs: List<F64>) -> F64 { a <- List.map(xs, \\(x) x / 2)\n \
             b <- List.map(a, \\(x) x / x)\n List.walk(b, 0.25, \\(acc, v) acc + v) }",
            &[
                "{ x <- [1.5, 2, 4]; FUNCTION(x) }",
                "{ x <- [1.5, 0, 4]; FUNCTION(x) }",
            ],
        ),
        // A sum of a mapped list adds the items where the map makes them, in order, and gives
        // up on an overflow of the running total as the sum on its own does.
        (
            "function(xs: List<I64>) -> I64 List.sum(List.map(List.map(xs, \\(x) x + 1i64), \\(x) x * 3i64))",
            &[
                "{ x <- [1i64, 2i64, 39i64]; FUNCTION(x) }",
                "{ x <- .ry_items(List.with_capacity(0i64), \"I64\"); FUNCTION(x) }",
                "{ x <- [3074457345618258600i64, 3074457345618258600i64]; FUNCTION(x) }",
            ],
        ),
        (
            "function(xs: List<F64>) -> F64 List.sum(List.map(xs, \\(x) x * x / 3))",
            &[
                "{ x <- [1.5, 2, 4]; FUNCTION(x) }",
                "{ x <- [1e300, 1e300]; FUNCTION(x) }",
            ],
        ),
        // A recursion that is not a tail call hands its owned arguments down: the list grows in
        // place through every level, an argument read again after the call is shared, an owned
        // parameter no one reads is dropped on entry, and a call that gives up at the bottom
        // drops what every level owns.
        (
            "function(count: I64) -> F64 List.sum(tier_grow((n = 0i64, values = [0.5]), 1i64, \
             count)$values)",
            &["{ x <- 50i64; FUNCTION(x) }"],
        ),
        (
            "function(n: I64) -> I64 tier_keep([1i64, 2i64], n)",
            &["{ x <- 6i64; FUNCTION(x) }"],
        ),
        (
            "function(n: I64) -> I64 tier_unread([0i64], n)",
            &["{ x <- 6i64; FUNCTION(x) }"],
        ),
        (
            "function(n: I64) -> I64 tier_bottom([1i64], n)",
            &["{ x <- 5i64; FUNCTION(x) }"],
        ),
        // A record with more fields than an instruction has move bits copies the later ones.
        (
            "function(n: I64) -> Record{a: I64, b: I64, c: I64, d: I64, e: I64, f: I64, g: I64, \
             h: I64, i: List<I64>} { xs <- [n, n]\n (a = n, b = n, c = n, d = n, e = n, f = n, \
             g = n, h = n, i = xs) }",
            &["{ x <- 3i64; FUNCTION(x) }"],
        ),
        // A walk that assigns what the loop before it reads is not moved into it.
        (
            "function(xs: List<I64>) -> I64 { seen <- 0i64\n a <- List.map(xs, \\(x) x + seen)\n \
             for (v in a) seen <- seen + v\n seen + List.len(a) }",
            &["{ x <- [1i64, 2i64, 39i64]; FUNCTION(x) }"],
        ),
    ];
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            for helper in helpers {
                run(helper);
            }
        }
        let peak_before = peak_resident_bytes();
        for (case, &(definition, calls)) in cases.iter().enumerate() {
            // SAFETY: the interpreter is installed.
            let (reference, compiled, typed) = unsafe {
                let run_all = |name: &str, mode: Mode| {
                    jit::install_mode(mode);
                    run(&format!("{name} <- {definition}"));
                    let outcomes: Vec<String> = calls
                        .iter()
                        .map(|call| run(&call.replace("FUNCTION", name)))
                        .collect();
                    jit::install_mode(Mode::Off);
                    outcomes
                };
                let reference = run_all(&format!("boxes_reference_{case}"), Mode::Off);
                let name = format!("boxes_compiled_{case}");
                let compiled = run_all(&name, Mode::On);
                let function = lower::parse_text(&name, "<test>")
                    .and_then(|parsed| eval::eval(parsed.element(0), values::global_env()));
                (reference, compiled, function.is_ok_and(typed::has_compiled))
            };
            assert_eq!(reference, compiled, "case {case}: FUNCTION <- {definition}");
            assert!(
                typed,
                "case {case} did not run on the typed core: {definition}"
            );
            // A record R holds may stand for a native value until a collection finds it dead,
            // so the count is taken after one.
            // SAFETY: the interpreter is installed, and the typed core's counters are
            // thread-local and only read.
            let live = unsafe {
                interp::heap().collect(Collection::Major);
                typed::values::ry_live_objects()
            };
            assert_eq!(live, 0, "case {case} leaked {live} native values");
        }
        // A case that fails for a value too large to build, such as the repeated string past
        // R's limit, must fail before building it, on every tier.
        if let (Some(before), Some(after)) = (peak_before, peak_resident_bytes()) {
            let grown = after.saturating_sub(before);
            assert!(
                grown < PEAK_GROWTH_LIMIT,
                "the cases raised peak memory by {} MB",
                grown >> 20
            );
        }
    });
}

#[test]
fn typed_calls_in_unforced_arguments_do_not_run() {
    // R runs an argument only when the callee forces it. A typed call is not run ahead of the
    // call that receives it, even though its native code changes nothing, because it may not
    // finish.
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            jit::install_mode(Mode::On);
            run("lazy_unused <- function(n: F64) -> F64 n + 1");
            run("lazy_first <- function(a: F64, b: F64) -> F64 a");
            run("lazy_wrapper <- function(x) lazy_first(x, lazy_unused(x))");
            for _ in 0..3 {
                assert_eq!(run("lazy_wrapper(2.5)"), run("2.5"));
            }
            let unused = lower::parse_text("lazy_unused", "<test>")
                .and_then(|parsed| eval::eval(parsed.element(0), values::global_env()));
            let ran = unused.is_ok_and(typed::has_compiled);
            jit::install_mode(Mode::Off);
            assert!(!ran, "an unforced typed argument ran");
        }
    });
}

#[test]
fn typed_to_typed_calls_evaluate_their_arguments_first() {
    // Typed ry is strict: a typed function's call of another typed function evaluates every
    // argument before the callee runs, on every tier, even one the callee never reads. A call
    // from R code keeps R's laziness.
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            for mode in [Mode::Off, Mode::On] {
                jit::install_mode(mode);
                run("eager_calls <- 0");
                run("eager_count <- function() { eager_calls <<- eager_calls + 1; 0 }");
                run("eager_first <- function(a: F64, b: F64) -> F64 a");
                run("eager_typed <- function(x: F64) -> F64 eager_first(x, eager_count())");
                run("eager_r <- function(x) eager_first(x, eager_count())");
                for _ in 0..3 {
                    assert_eq!(run("eager_typed(2.5)"), run("2.5"));
                    assert_eq!(run("eager_r(2.5)"), run("2.5"));
                }
                assert_eq!(run("eager_calls"), run("3"), "in mode {mode:?}");
            }
            jit::install_mode(Mode::Off);
        }
    });
}

#[test]
fn typed_calls_force_the_variables_they_pass_but_not_missing_ones() {
    // A typed function's call evaluates a variable it passes even when that variable is its own
    // still lazy argument from R code, and a local callee that never reads it changes nothing.
    // A missing argument it passes on stays missing, so `missing()` in the callee reads it.
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            for mode in [Mode::Off, Mode::On] {
                jit::install_mode(mode);
                run("pass_calls <- 0");
                run("pass_count <- function() { pass_calls <<- pass_calls + 1; 2 }");
                run("pass_local <- function(x: F64) -> F64 { \
                     h <- function(a: F64) -> F64 1; v <- h(x); v }");
                run("pass_missing <- function(a: double) missing(a)");
                run("pass_through <- function(b: double) pass_missing(b)");
                run("pass_r <- function(c) pass_through(c)");
                for _ in 0..3 {
                    assert_eq!(run("pass_local(pass_count())"), run("1"));
                    assert_eq!(run("pass_r()"), run("TRUE"), "in mode {mode:?}");
                    assert_eq!(run("pass_r(1)"), run("FALSE"), "in mode {mode:?}");
                }
                assert_eq!(run("pass_calls"), run("3"), "in mode {mode:?}");
            }
            jit::install_mode(Mode::Off);
        }
    });
}

#[test]
fn typed_core_runs_list_programs_without_stopping() {
    // Each case compiles and must finish natively on every call, agreeing with tier 0: native
    // code that stops and lets the interpreter run the call again gives the right value too, so
    // only the stop count shows that the case runs natively.
    let helpers = [
        "pair_walk <- function(k: I64) if (k == 0i64) (a = 0i64, b = 1i64) else { \
         r <- pair_walk(k - 1i64)\n (a = r$b, b = r$a + r$b) }",
    ];
    let cases: &[(&str, &[&str])] = &[
        (
            "function(x: List<F64>, y: List<F64>) -> F64 { z <- x + y\n w <- z * 2.5\n \
             List.sum(w) + List.sum(x - y) + List.sum(x / y) }",
            &["{ a <- List.from_r(c(1.5, 2, 3)); b <- List.from_r(c(0.5, 4, 8)); FUNCTION(a, b) }"],
        ),
        (
            "function(n: I64) -> I64 { rows <- List.repeat(List.range(1, n), n)\n \
             List.sum(List.join_map(rows, \\(row) row)) + List.len(rows) }",
            &["{ k <- 3i64; FUNCTION(k) }"],
        ),
        (
            "function(n: I64) -> I64 { rows <- List.map(List.range(1, n), \\(k) List.range(1, k))\n \
             flags <- List.map(List.range(1, n), \\(k) k > 2i64)\n \
             List.sum(List.join_map(rows, \\(row) row)) * 100i64 + List.len(List.keep_if(flags, \\(f) f)) }",
            &["{ k <- 5i64; FUNCTION(k) }"],
        ),
        // A recursive call's result is guessed from the branch of the result `if` that lowers.
        (
            "function(n: I64) -> I64 pair_walk(n)$a",
            &["{ k <- 10i64; FUNCTION(k) }"],
        ),
    ];
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        unsafe {
            for helper in helpers {
                run(helper);
            }
        }
        for (case, &(definition, calls)) in cases.iter().enumerate() {
            // SAFETY: the interpreter is installed.
            let (reference, compiled, typed, stops) = unsafe {
                let run_all = |name: &str, mode: Mode| {
                    jit::install_mode(mode);
                    run(&format!("{name} <- {definition}"));
                    let outcomes: Vec<String> = calls
                        .iter()
                        .map(|call| run(&call.replace("FUNCTION", name)))
                        .collect();
                    jit::install_mode(Mode::Off);
                    outcomes
                };
                let reference = run_all(&format!("unstopped_reference_{case}"), Mode::Off);
                let name = format!("unstopped_compiled_{case}");
                let before = typed::native_stops();
                let compiled = run_all(&name, Mode::On);
                let stops = typed::native_stops() - before;
                let function = lower::parse_text(&name, "<test>")
                    .and_then(|parsed| eval::eval(parsed.element(0), values::global_env()));
                (
                    reference,
                    compiled,
                    function.is_ok_and(typed::has_compiled),
                    stops,
                )
            };
            assert_eq!(reference, compiled, "case {case}: FUNCTION <- {definition}");
            assert!(
                typed,
                "case {case} did not run on the typed core: {definition}"
            );
            assert_eq!(stops, 0, "case {case} stopped in native code: {definition}");
        }
    });
}

#[test]
fn typed_core_does_not_convert_dictionary_updates() {
    // A dictionary's values all have its value type, so an update that gives a logical for a
    // `F64` dictionary is an error on every tier, never a conversion.
    let definition = "function(rows: List<Str>) -> F64 { totals <- List.walk(rows, Dict.empty(), \
        function(d: Dict<Str, F64>, row: Str) -> Dict<Str, F64> Dict.update(d, row, \
        function(found: Result<F64, :Missing>) -> Result<F64, :Missing> :Ok(TRUE)))\n \
        Result.with_default(Dict.get(totals, \"a\"), -1) }";
    let call = "{ x <- List.from_r(c(\"a\", \"b\")); FUNCTION(x) }";
    with_interpreter(|| {
        // SAFETY: the interpreter is installed.
        let (reference, compiled) = unsafe {
            let run_in = |name: &str, mode: Mode| {
                jit::install_mode(mode);
                run(&format!("{name} <- {definition}"));
                let outcomes: Vec<String> = (0..3)
                    .map(|_| run(&call.replace("FUNCTION", name)))
                    .collect();
                jit::install_mode(Mode::Off);
                outcomes
            };
            (
                run_in("update_reference", Mode::Off),
                run_in("update_compiled", Mode::On),
            )
        };
        assert_eq!(reference, compiled);
        assert!(reference[0].contains("must return"), "{reference:?}");
    });
}

#[test]
fn typed_core_keeps_tier_zero_semantics_for_i64_and_list_arithmetic() {
    // Each case runs on tier 0 and on the typed core, which must agree on every value, error and
    // warning. The cases sit at the edges of native `I64` arithmetic, of list arithmetic fused
    // into one loop, and of the values the typed core reads from the library.
    let cases: &[(&str, &[&str])] = &[
        // `I64` arithmetic fails on overflow, and an exactly whole double converts at the boundary.
        (
            "function(a: I64, b: I64) -> I64 a * b + 1i64",
            &[
                "{ x <- 3i64; y <- 4i64; FUNCTION(x, y) }",
                "{ x <- Num.max_i64; y <- 2i64; FUNCTION(x, y) }",
                "{ x <- 3; y <- 4; FUNCTION(x, y) }",
                "{ x <- 2.5; y <- 4i64; FUNCTION(x, y) }",
            ],
        ),
        (
            "function(a: I64, b: I64) -> I64 a %% b",
            &[
                "{ x <- -7i64; y <- 2i64; FUNCTION(x, y) }",
                "{ x <- Num.min_i64; y <- -1i64; FUNCTION(x, y) }",
                "{ x <- 1i64; y <- 0i64; FUNCTION(x, y) }",
            ],
        ),
        (
            "function(n: I64) -> I64 { s <- 0i64; for (i in List.range(1, n)) s <- s + i * i; s }",
            &["{ x <- 10i64; FUNCTION(x) }", "{ x <- 0i64; FUNCTION(x) }"],
        ),
        // A remainder or quotient by a positive constant floors like any other, for a divisor
        // that is a power of two and for one that is not, and `Num.min_i64` divides without a
        // fault. A constant that is zero or negative takes the checked path.
        (
            "function(a: I64) -> I64 (a %% 8i64) * 1000000i64 + (a %/% 8i64) * 1000i64 \
             + (a %% 7i64) * 100i64 + a %/% 7i64",
            &[
                "{ x <- 29i64; FUNCTION(x) }",
                "{ x <- -29i64; FUNCTION(x) }",
                "{ x <- -8i64; FUNCTION(x) }",
                "{ x <- -7i64; FUNCTION(x) }",
                "{ x <- -1i64; FUNCTION(x) }",
                "{ x <- 0i64; FUNCTION(x) }",
            ],
        ),
        (
            "function(a: I64) -> I64 a %% 1i64 + a %/% 1i64",
            &[
                "{ x <- -5i64; FUNCTION(x) }",
                "{ x <- Num.min_i64; FUNCTION(x) }",
            ],
        ),
        (
            "function(a: I64) -> I64 (a %/% 4i64) %% 1000i64 + (a %% 3i64) + (a %/% 3i64) %% 1000i64",
            &[
                "{ x <- Num.min_i64; FUNCTION(x) }",
                "{ x <- Num.max_i64; FUNCTION(x) }",
            ],
        ),
        (
            "function(a: I64) -> I64 (a %% -3i64) * 100i64 + a %/% -3i64",
            &["{ x <- 7i64; FUNCTION(x) }", "{ x <- -7i64; FUNCTION(x) }"],
        ),
        (
            "function(a: I64) -> I64 a %/% 0i64",
            &["{ x <- 7i64; FUNCTION(x) }"],
        ),
        // A function that calls itself, which is lowered into itself once, recurses as before:
        // through both calls, past the depth one copy covers, and into an overflow.
        (
            "function(n: I64) -> I64 if (n < 2i64) n else FUNCTION(n - 1i64) + FUNCTION(n - 2i64)",
            &[
                "{ x <- 0i64; FUNCTION(x) }",
                "{ x <- 1i64; FUNCTION(x) }",
                "{ x <- 2i64; FUNCTION(x) }",
                "{ x <- 20i64; FUNCTION(x) }",
            ],
        ),
        (
            "function(n: I64, total: I64) -> I64 \
             if (n == 0i64) total else FUNCTION(n - 1i64, total * 3i64 + n)",
            &[
                "{ x <- 5i64; y <- 1i64; FUNCTION(x, y) }",
                "{ x <- 60i64; y <- 1i64; FUNCTION(x, y) }",
            ],
        ),
        // List arithmetic keeps the list, never recycles, and fails on a NaN item.
        (
            "function(x: List<F64>) -> F64 List.sum(x * 2 + x / 3 - 1)",
            &[
                "{ v <- [1, 2.5, -3]; FUNCTION(v) }",
                "{ v <- List.from_r(0[0L]); FUNCTION(v) }",
                "{ v <- [0, 1]; FUNCTION(v) }",
            ],
        ),
        // The sum adds in order in double precision, in one kernel or after an arithmetic one,
        // and over more items than a kernel handles at a time.
        (
            "function(x: List<F64>) -> F64 List.sum(x) + List.sum(x * 1) - 2",
            &[
                "{ v <- [1, 1e-16, 1e-16]; FUNCTION(v) }",
                "{ v <- List.map(List.range(1, 5000), \\(i) Num.to_f64(i) / 7); FUNCTION(v) }",
            ],
        ),
        (
            "function(x: List<F64>) -> F64 List.sum((x - x) / (x - x))",
            &["{ v <- [1, 2]; FUNCTION(v) }"],
        ),
        (
            "function(x: List<F64>, y: List<F64>) -> List<F64> x * y + x",
            &[
                "{ a <- [1, 2]; b <- [3, 4]; FUNCTION(a, b) }",
                "{ a <- [1, 2]; b <- [3, 4, 5]; FUNCTION(a, b) }",
            ],
        ),
        (
            "function(x: List<F64>) -> List<F64> (x %% 3) ^ 2 + x %/% 2",
            &["{ v <- [7, -2.5, 9]; FUNCTION(v) }"],
        ),
        (
            "function(x: List<I64>) -> I64 List.sum(x * x - x + 2i64)",
            &[
                "{ v <- List.range(1, 5); FUNCTION(v) }",
                "{ v <- [Num.max_i64, 1i64]; FUNCTION(v) }",
            ],
        ),
        // A library constant is read by value, and a user's binding of the same name wins.
        (
            "function(x: F64) -> F64 x * Num.pi + Num.e",
            &["{ a <- 2; FUNCTION(a) }"],
        ),
        // A missing argument takes its constant default.
        (
            "function(x: F64, k: F64 = 3) -> F64 x * k",
            &[
                "{ a <- 2; FUNCTION(a) }",
                "{ a <- 2; b <- 5; FUNCTION(a, b) }",
            ],
        ),
        // `Num.round` rounds half away from zero, and `Num.pow` fails on NaN.
        (
            "function(x: F64) -> I64 Num.round(x)",
            &["{ a <- 2.5; FUNCTION(a) }", "{ a <- -2.5; FUNCTION(a) }"],
        ),
        (
            "function(x: F64, y: F64) -> F64 Num.pow(x, y)",
            &[
                "{ a <- 2; b <- 10; FUNCTION(a, b) }",
                "{ a <- -8; b <- 0.5; FUNCTION(a, b) }",
            ],
        ),
        // An unsuffixed list literal is an R double list that a `List<I64>` parameter or result
        // converts item by item.
        (
            "function(xs: List<I64>) -> I64 List.sum(xs)",
            &[
                "{ v <- [1, 2, 3]; FUNCTION(v) }",
                "{ v <- List.range(1, 4); FUNCTION(v) }",
            ],
        ),
        // A counted loop over `List.range` keeps the list length limit.
        (
            "function(a: I64) -> I64 { n <- 0i64; for (i in List.range(a, a + 3000000000i64)) { \
             n <- n + 1i64; if (n > 5i64) break }; n }",
            &["{ x <- 1i64; FUNCTION(x) }"],
        ),
        (
            "function(a: I64) -> I64 { n <- 0i64; for (i in List.range(a, a + 3i64)) n <- n + i; n }",
            &["{ x <- 1i64; FUNCTION(x) }"],
        ),
        // `Num.pow` is the platform's `pow`, which differs from `^` in the last bit.
        (
            "function(x: F64, y: F64) -> F64 Num.pow(x, y) - x ^ y",
            &[
                "{ a <- 1.3; b <- 3; FUNCTION(a, b) }",
                "{ a <- 1.1; b <- 4; FUNCTION(a, b) }",
            ],
        ),
        // `List.count_if` counts TRUE answers and fails on NA, and `List.walk` folds.
        (
            "function(x: List<F64>) -> I64 List.count_if(x, function(v: F64) -> Bool v > 1)",
            &["{ a <- [0.5, 2, 3]; FUNCTION(a) }"],
        ),
        // A predicate that only compares its item with numbers counts over the whole list: the
        // number may sit on either side or be a local, and `&`, `|`, `!` and parentheses join
        // comparisons. A predicate that computes with the item runs per item with the same count.
        (
            "function(x: List<F64>, low: F64) -> I64 { high <- low + 2; \
             List.count_if(x, function(v: F64) -> Bool (v > low & !(v >= high)) | 0.25 == v) }",
            &[
                "{ a <- [0.25, 0.5, 2, 3, 2.5, -1]; b <- 0.5; FUNCTION(a, b) }",
                "{ a <- List.from_r(0[0L]); b <- 0.5; FUNCTION(a, b) }",
            ],
        ),
        (
            "function(x: List<F64>) -> I64 { counts <- function(v: F64) -> Bool v != 2; \
             List.count_if(x, counts) + List.count_if(x, function(v: F64) -> Bool v * 2 > 1) }",
            &["{ a <- [0.25, 0.5, 2, 3]; FUNCTION(a) }"],
        ),
        // A count whose whole mask is one logical step has no comparison in it.
        (
            "function(a: List<Bool>, b: List<Bool>) -> I64 \
             List.count_if(!a, function(v) v) * 100i64 + List.count_if(a & b, function(v) v) * 10i64 \
             + List.count_if(a | b, function(v) v)",
            &[
                "{ a <- [TRUE, TRUE, FALSE, TRUE]; b <- [TRUE, FALSE, FALSE, TRUE]; FUNCTION(a, b) }",
                "{ a <- [TRUE, TRUE]; b <- [FALSE, FALSE]; FUNCTION(a, b) }",
            ],
        ),
        // Counts in a row are computed in one pass over the inputs they share, a list counted
        // as it is among them.
        (
            "function(time: List<I64>, event: List<Bool>, treated: List<Bool>, t: I64) -> I64 { \
             count <- function(mask: List<Bool>) -> I64 List.count_if(mask, function(b) b); \
             risk <- time >= t; died <- time == t & event; \
             n <- count(risk); n1 <- count(risk & treated); d <- count(died); \
             d1 <- count(died & treated); e <- count(event); \
             n * 10000i64 + n1 * 1000i64 + d * 100i64 + d1 * 10i64 + e }",
            &[
                "{ a <- [1i64, 2i64, 2i64, 3i64, 2i64]; b <- [TRUE, TRUE, FALSE, TRUE, TRUE]; \
                 c <- [FALSE, TRUE, TRUE, TRUE, FALSE]; d <- 2i64; FUNCTION(a, b, c, d) }",
                "{ a <- List.map(List.range(1, 1000), \\(i) i %% 7i64); \
                 b <- List.map(List.range(1, 1000), \\(i) i %% 3i64 != 0i64); \
                 c <- List.map(List.range(1, 1000), \\(i) i %% 2i64 == 0i64); d <- 3i64; \
                 FUNCTION(a, b, c, d) }",
            ],
        ),
        // A count that reads an earlier count's result, or an input assigned between the two,
        // keeps its own pass.
        (
            "function(x: List<I64>, t: I64) -> I64 { \
             n <- List.count_if(x > t, function(b) b); m <- List.count_if(x > n, function(b) b); \
             t <- t + 1i64; k <- List.count_if(x > t, function(b) b); \
             n * 100i64 + m * 10i64 + k }",
            &["{ a <- [1i64, 2i64, 3i64, 4i64, 5i64]; b <- 2i64; FUNCTION(a, b) }"],
        ),
        // The item's name in the predicate hides an outer local of the same name.
        (
            "function(x: List<F64>, v: F64) -> I64 List.count_if(x, function(v: F64) -> Bool v <= 2)",
            &["{ a <- [0.25, 0.5, 2, 3]; b <- 9; FUNCTION(a, b) }"],
        ),
        // A branch on a comparison of two doubles takes either side for every operator, and an
        // undefined comparison stops the native code so the interpreter answers.
        (
            "function(x: List<F64>, t: F64) -> I64 { n <- 0i64; for (v in x) { \
             if (v > t) n <- n + 1i64; if (v != t) n <- n + 10i64; if (v <= t) n <- n + 100i64; \
             if (v == t) n <- n + 1000i64 else n <- n + 10000i64; \
             if (v < t) n <- n + 100000i64; if (v >= t) n <- n + 1000000i64 }; n }",
            &["{ a <- [0.25, 0.5, 2, 3, 2]; b <- 2; FUNCTION(a, b) }"],
        ),
        (
            "function(a: F64, b: F64) -> I64 { ratio <- a / b; if (ratio != ratio) 1i64 else 2i64 }",
            &[
                "{ x <- 1; y <- 2; FUNCTION(x, y) }",
                "{ x <- 0; y <- 0; tryCatch(FUNCTION(x, y), error = function(e) conditionMessage(e)) }",
            ],
        ),
        (
            "function(a: F64, b: F64) -> I64 { ratio <- a / b; if (ratio < 1) 1i64 else 2i64 }",
            &[
                "{ x <- 1; y <- 2; FUNCTION(x, y) }",
                "{ x <- 0; y <- 0; tryCatch(FUNCTION(x, y), error = function(e) conditionMessage(e)) }",
            ],
        ),
        (
            "function(x: List<F64>) -> F64 List.walk(x, 0, function(s: F64, v: F64) -> F64 s + v * v)",
            &[
                "{ a <- [1, 2, 3]; FUNCTION(a) }",
                "{ a <- List.from_r(0[0L]); FUNCTION(a) }",
            ],
        ),
        // `.ry_items`, which the preflight wraps around a typed empty list, lowers as its list.
        (
            "function(n: I64) -> I64 List.sum(.ry_items(List.map(List.range(1, n), \\(v) v * 2i64), \"I64\"))",
            &["{ x <- 3i64; FUNCTION(x) }", "{ x <- 0i64; FUNCTION(x) }"],
        ),
        // `List.with_capacity` gets its item type from `.ry_items` and fails on a negative room.
        (
            "function(n: I64) -> I64 { xs <- .ry_items(List.with_capacity(n), \"I64\"); for (i in List.range(1, n)) xs <- List.append(xs, i); List.sum(xs) }",
            &[
                "{ x <- 5i64; FUNCTION(x) }",
                "{ x <- 0i64; FUNCTION(x) }",
                "{ x <- -1i64; FUNCTION(x) }",
            ],
        ),
        // A loop counter that starts at 1 is never negative, so its remainders and quotients
        // need no correction and the small sums of them no overflow test. The argument can be
        // negative, so its remainder by a divisor that is only known to be positive is still
        // corrected.
        (
            "function(n: I64, a: I64) -> I64 { s <- 0i64\n for (i in List.range(1, n)) \
             s <- s + (i %% 7i64 + 1i64) * 100i64 + i %/% 3i64 + a %% (i %% 5i64 + 1i64) \
             + a %/% (i %% 4i64 + 2i64)\n s }",
            &[
                "{ n <- 20i64; a <- 17i64; FUNCTION(n, a) }",
                "{ n <- 20i64; a <- -17i64; FUNCTION(n, a) }",
                "{ n <- 20i64; a <- Num.min_i64; FUNCTION(n, a) }",
                "{ n <- 0i64; a <- 5i64; FUNCTION(n, a) }",
                "{ n <- -3i64; a <- 5i64; FUNCTION(n, a) }",
            ],
        ),
        // A test bounds what it guards: past `n < 2`, neither subtraction can overflow, and
        // the sum of the two still can.
        (
            "function(n: I64) -> I64 if (n < 2i64) n else (n - 1i64) + (n - 2i64)",
            &[
                "{ x <- Num.min_i64; FUNCTION(x) }",
                "{ x <- 1i64; FUNCTION(x) }",
                "{ x <- 2i64; FUNCTION(x) }",
                "{ x <- Num.max_i64; FUNCTION(x) }",
            ],
        ),
        // The other side of a test is bounded the other way, so its subtraction overflows for
        // the lowest values.
        (
            "function(n: I64) -> I64 if (n > 2i64) n else n - 2i64",
            &[
                "{ x <- Num.min_i64; FUNCTION(x) }",
                "{ x <- Num.min_i64 + 1i64; FUNCTION(x) }",
                "{ x <- Num.min_i64 + 2i64; FUNCTION(x) }",
                "{ x <- 2i64; FUNCTION(x) }",
                "{ x <- 3i64; FUNCTION(x) }",
            ],
        ),
        (
            "function(n: I64) -> I64 if (n == 5i64) n * 1000i64 else if (n != 7i64) n * 2i64 else n + Num.max_i64",
            &[
                "{ x <- 5i64; FUNCTION(x) }",
                "{ x <- 7i64; FUNCTION(x) }",
                "{ x <- Num.max_i64; FUNCTION(x) }",
                "{ x <- -4i64; FUNCTION(x) }",
            ],
        ),
        // A test of two variables says nothing about either one's own bounds.
        (
            "function(n: I64, m: I64) -> I64 if (n >= m) { if (m > 0i64) n - 1i64 else n - m } else m - n",
            &[
                "{ n <- Num.min_i64; m <- Num.min_i64; FUNCTION(n, m) }",
                "{ n <- Num.max_i64; m <- Num.min_i64; FUNCTION(n, m) }",
                "{ n <- Num.min_i64; m <- Num.max_i64; FUNCTION(n, m) }",
                "{ n <- 9i64; m <- 4i64; FUNCTION(n, m) }",
            ],
        ),
        // A variable assigned again after a test is no longer bounded by it.
        (
            "function(n: I64, big: I64) -> I64 { x <- n\n if (x >= 2i64) { x <- x - big\n x <- x - big\n \
             x <- x - 1i64 }\n x }",
            &[
                "{ n <- Num.max_i64; big <- Num.max_i64; FUNCTION(n, big) }",
                "{ n <- 5i64; big <- Num.max_i64; FUNCTION(n, big) }",
                "{ n <- 1i64; big <- Num.max_i64; FUNCTION(n, big) }",
            ],
        ),
        // A test inside a loop bounds the counter for the rest of the iteration only.
        (
            "function(n: I64, big: I64) -> I64 { s <- 0i64\n for (i in List.range(n, n + 3i64)) \
             { if (i < 0i64) s <- s + (i - big) else s <- s + (i + big) %/% 2i64 }\n s }",
            &[
                "{ n <- -2i64; big <- Num.max_i64; FUNCTION(n, big) }",
                "{ n <- -2i64; big <- 10i64; FUNCTION(n, big) }",
                "{ n <- -9i64; big <- Num.max_i64; FUNCTION(n, big) }",
            ],
        ),
        // A field that holds a comparison is a logical that is never `NA`, and a count of
        // such fields a small number.
        (
            "function(n: I64) -> F64 { total <- 0\n for (i in List.range(1, n)) \
             { order <- (quantity = i %% 7i64 + 1i64, loyal = i %% 3i64 == 0i64)\n \
             net <- Num.to_f64(order$quantity) * 1.5\n if (order$loyal) net <- net * 0.95\n \
             if (order$quantity > 5i64) net <- net - 1\n total <- total + net }\n total }",
            &["{ x <- 30i64; FUNCTION(x) }", "{ x <- 0i64; FUNCTION(x) }"],
        ),
        // A divisor that only a test makes positive, with a dividend of either sign and then
        // with one a second test makes not negative.
        (
            "function(a: I64, d: I64) -> I64 if (d > 0i64) a %% d + a %/% d else 0i64",
            &[
                "{ a <- Num.min_i64; d <- 1i64; FUNCTION(a, d) }",
                "{ a <- Num.min_i64; d <- 3i64; FUNCTION(a, d) }",
                "{ a <- -7i64; d <- 2i64; FUNCTION(a, d) }",
                "{ a <- 7i64; d <- Num.max_i64; FUNCTION(a, d) }",
                "{ a <- 7i64; d <- 0i64; FUNCTION(a, d) }",
            ],
        ),
        (
            "function(a: I64, d: I64) -> I64 if (d > 0i64) { if (a >= 0i64) a %/% d - a %% d else \
             -1i64 } else 0i64",
            &[
                "{ a <- Num.max_i64; d <- 1i64; FUNCTION(a, d) }",
                "{ a <- 0i64; d <- Num.max_i64; FUNCTION(a, d) }",
                "{ a <- 29i64; d <- 6i64; FUNCTION(a, d) }",
                "{ a <- -29i64; d <- 6i64; FUNCTION(a, d) }",
            ],
        ),
        // The inner counter starts at the outer one, which starts at 1, so both divisors are
        // positive.
        (
            "function(n: I64) -> I64 { s <- 0i64\n for (i in List.range(1, n)) \
             for (j in List.range(i, n)) s <- s + (j %% i) * (i %/% j + 1i64)\n s }",
            &[
                "{ x <- 6i64; FUNCTION(x) }",
                "{ x <- 0i64; FUNCTION(x) }",
                "{ x <- -3i64; FUNCTION(x) }",
            ],
        ),
        // An integer counter is never `NA`, also when it counts down or starts at the lowest
        // integer.
        (
            "function(n: integer) -> double { total <- 0\n for (i in seq_len(n)) \
             total <- total + i\n total }",
            &["{ x <- 10L; FUNCTION(x) }", "{ x <- 0L; FUNCTION(x) }"],
        ),
        (
            "function(a: integer, b: integer) -> double { total <- 0\n for (i in a:b) \
             total <- total + i\n total }",
            &[
                "{ a <- 3L; b <- -2L; FUNCTION(a, b) }",
                "{ a <- -2147483647L; b <- -2147483645L; FUNCTION(a, b) }",
                "{ a <- 2147483645L; b <- 2147483647L; FUNCTION(a, b) }",
            ],
        ),
        // The list searches and reshapes compile as loops with their function inlined: an
        // empty result, a missed search and a `NaN` that makes a comparison `NA` (which the
        // interpreter answers) all agree with tier 0.
        (
            "function(x: List<I64>, t: I64) -> I64 { kept <- List.keep_if(x, \\(v) v > t); \
             back <- List.reverse(kept); hit <- if (List.contains(back, t + 1i64)) 1000i64 else 0i64; \
             first <- if (List.is_empty(back)) 0i64 else back[[1]]; \
             List.len(kept) * 100i64 + first + hit }",
            &[
                "{ a <- [1i64, 5i64, 3i64, 7i64]; b <- 2i64; FUNCTION(a, b) }",
                "{ a <- [1i64, 5i64, 3i64, 7i64]; b <- 4i64; FUNCTION(a, b) }",
                "{ a <- [1i64, 2i64]; b <- 9i64; FUNCTION(a, b) }",
            ],
        ),
        (
            "function(x: List<F64>, t: F64) -> F64 { \
             at <- match (List.find_first_index(x, \\(v) v > t)) { :Ok(k) => Num.to_f64(k)\n :Err(_) => 0 - 1 }; \
             found <- Result.with_default(List.find_first(x, \\(v) v > t), 0); \
             spread <- Result.with_default(List.max(x), 0 - 100) - Result.with_default(List.min(x), 100); \
             at * 1000 + found * 10 + spread }",
            &[
                "{ a <- [0.5, 2, 3.5, 2, 3.5]; b <- 1; FUNCTION(a, b) }",
                "{ a <- [0.5, 2, 3.5]; b <- 10; FUNCTION(a, b) }",
                "{ a <- List.from_r(0[0L]); b <- 1; FUNCTION(a, b) }",
                "{ a <- List.from_r(c(1, NaN, 3)); b <- 5; FUNCTION(a, b) }",
            ],
        ),
        (
            "function(x: List<I64>, n: I64) -> I64 { chunks <- List.chunks_of(x, n); \
             sums <- List.map(chunks, \\(chunk) List.sum(chunk)); \
             pairs <- List.join_map(x, \\(v) [v, v * 10i64]); \
             products <- List.map2(x, sums, \\(a, b) a * b); \
             totals <- List.map3(x, x, sums, \\(a, b, c) a + b + c); \
             List.len(chunks) * 1000000i64 + List.sum(sums) * 10000i64 + List.sum(pairs) \
             + List.sum(products) * 100i64 + List.sum(totals) }",
            &[
                "{ a <- List.range(1, 7); b <- 3i64; FUNCTION(a, b) }",
                "{ a <- List.range(1, 6); b <- 10i64; FUNCTION(a, b) }",
                "{ a <- List.range(1, 6); b <- 0i64; FUNCTION(a, b) }",
                "{ a <- List.range(1, 6); b <- -1i64; FUNCTION(a, b) }",
            ],
        ),
        (
            "function(x: F64, s: Str, p: Str) -> Str \
             Str.concat(Num.to_str(Num.truncate(x)), Str.replace_each(s, p, \"xyz\"))",
            &[
                "{ a <- 2.7; b <- \"abcab\"; c <- \"ab\"; FUNCTION(a, b, c) }",
                "{ a <- -2.7; b <- \"aaa\"; c <- \"aa\"; FUNCTION(a, b, c) }",
                "{ a <- 0.5; b <- \"abc\"; c <- \"\"; FUNCTION(a, b, c) }",
                "{ a <- 1e30; b <- \"abc\"; c <- \"b\"; FUNCTION(a, b, c) }",
            ],
        ),
        // A comparison with `NaN` is `NA`, which a condition must still refuse.
        (
            "function(x: double) -> double { flag <- x > 0\n if (flag) 1 else 2 }",
            &["{ x <- NaN; FUNCTION(x) }", "{ x <- 1; FUNCTION(x) }"],
        ),
        // The interpreter builds an empty mapped, joined or chunked list without an item type,
        // and the typed core gives the same value for an empty input or result. The empty call
        // comes second, so it reaches the compiled code.
        (
            "function(n: I64) -> List<F64> List.join_map(List.range(1, n), \\(k) [Num.to_f64(k)])",
            &[
                "{ k <- 2i64; FUNCTION(k) }",
                "{ k <- 0i64; .Internal(typeof(FUNCTION(k))) }",
            ],
        ),
        (
            "function(n: I64) -> List<F64> List.join_map(List.range(1, n), \\(k) List.sublist([Num.to_f64(k)], 1i64, n - 2i64))",
            &[
                "{ k <- 3i64; FUNCTION(k) }",
                "{ k <- 2i64; .Internal(typeof(FUNCTION(k))) }",
            ],
        ),
        (
            "function(n: I64) -> List<F64> List.map2(List.range(1, n), List.range(1, 3i64), \\(a, b) Num.to_f64(a * b))",
            &[
                "{ k <- 5i64; FUNCTION(k) }",
                "{ k <- 0i64; .Internal(typeof(FUNCTION(k))) }",
            ],
        ),
        (
            "function(n: I64) -> I64 List.len(List.chunks_of(List.range(1, n), 2i64))",
            &["{ k <- 5i64; FUNCTION(k) }", "{ k <- 0i64; FUNCTION(k) }"],
        ),
        (
            "function(n: I64) -> List<List<I64>> List.chunks_of(List.range(1, n), 2i64)",
            &[
                "{ k <- 3i64; FUNCTION(k) }",
                "{ k <- 0i64; .Internal(typeof(FUNCTION(k))) }",
            ],
        ),
    ];
    with_interpreter(|| {
        for (case, &(definition, calls)) in cases.iter().enumerate() {
            // SAFETY: the interpreter is installed.
            let (reference, compiled, typed) = unsafe {
                let run_all = |name: &str, mode: Mode| {
                    jit::install_mode(mode);
                    run(&format!(
                        "{name} <- {}",
                        definition.replace("FUNCTION", name)
                    ));
                    let outcomes: Vec<String> = calls
                        .iter()
                        .map(|call| run(&call.replace("FUNCTION", name)))
                        .collect();
                    jit::install_mode(Mode::Off);
                    outcomes
                };
                let reference = run_all(&format!("native_reference_{case}"), Mode::Off);
                let name = format!("native_compiled_{case}");
                let compiled = run_all(&name, Mode::On);
                let function = lower::parse_text(&name, "<test>")
                    .and_then(|parsed| eval::eval(parsed.element(0), values::global_env()));
                (reference, compiled, function.is_ok_and(typed::has_compiled))
            };
            assert_eq!(reference, compiled, "case {case}: FUNCTION <- {definition}");
            assert!(
                typed,
                "case {case} did not run on the typed core: {definition}"
            );
            // A record R holds may stand for a native value until a collection finds it dead,
            // so the count is taken after one.
            // SAFETY: the interpreter is installed, and the typed core's counters are
            // thread-local and only read.
            let live = unsafe {
                interp::heap().collect(Collection::Major);
                typed::values::ry_live_objects()
            };
            assert_eq!(live, 0, "case {case} leaked {live} native values");
        }
        // A `-> List<I64>` result converts a list literal, which the typed core leaves to the
        // interpreter because its branches differ in storage.
        // SAFETY: the interpreter is installed.
        unsafe {
            run(
                "literal_result <- function(n: I64) -> List<I64> if (n > 0i64) List.range(1, n) else [1, 2]",
            );
            assert_eq!(
                run("{ a <- 0i64; literal_result(a) }"),
                run("List.range(1, 2)")
            );
        }
        // An empty list built at run time is stored as `logical`, so a `List<I64>` parameter or
        // result supplies its item type.
        // SAFETY: the interpreter is installed.
        unsafe {
            run("empty_items <- function(xs: List<I64>) .Internal(typeof(xs))");
            run(
                "empty_result <- function() -> List<I64> List.map(List.range(7L, 6), \\(v) v * 4i64)",
            );
            assert_eq!(
                run("empty_items(List.map(List.range(7L, 6), \\(v) v * 4i64))"),
                run("\"I64\"")
            );
            assert_eq!(run(".Internal(typeof(empty_result()))"), run("\"I64\""));
        }
        // A library constant the body assigns later is read as the local on the next iteration.
        // SAFETY: the interpreter is installed.
        unsafe {
            let definition = "function(n: I64) -> F64 { total <- 0; \
                for (i in List.range(1, n)) { total <- total + Num.pi; Num.pi <- 1 }; total }";
            let mut outcomes = Vec::new();
            for (name, mode) in [
                ("assigned_reference", Mode::Off),
                ("assigned_compiled", Mode::On),
            ] {
                jit::install_mode(mode);
                run(&format!("{name} <- {definition}"));
                outcomes.push(run(&format!("{{ k <- 3i64; {name}(k) }}")));
                outcomes.push(run(&format!("{{ k <- 3i64; {name}(k) }}")));
                jit::install_mode(Mode::Off);
            }
            assert_eq!(
                outcomes[..2],
                outcomes[2..],
                "an assigned Num.pi was read as the constant"
            );
        }
        // A user binding that shadows a library constant must be read instead of the constant.
        // SAFETY: the interpreter is installed.
        unsafe {
            jit::install_mode(Mode::On);
            run("shadowed <- function(x: F64) -> F64 x * Num.e");
            let before = run("{ a <- 1; shadowed(a) }");
            run("Num.e <- 10");
            let after = run("{ a <- 1; shadowed(a) }");
            run(".Internal(remove(\"Num.e\", environment(), FALSE))");
            jit::install_mode(Mode::Off);
            assert_ne!(before, after, "a shadowing binding of Num.e was ignored");
            assert!(after.contains("10"), "shadowed Num.e gave {after}");
        }
    });
}

/// The element operations compiled code hands to tier 0's handlers, each the body of a loop
/// over `i` with `x <- list(a = 1, b = 2)`, `p <- list(a = 1, bbb = 2)`, `v <- c(1, 2, 3, 4, 5,
/// 6)` and `k <- 2L` in scope. The last three take tier 0's generic handlers: a range subscript,
/// an append that converts the vector, and a partial match.
const ELEMENT_OPS: &[&str] = &[
    "y <- x[[k]]",
    "y <- x[2L]",
    "x[[k]] <- 5",
    "x[k] <- list(5)",
    "x$b <- k",
    "y <- x$b",
    "y <- x[[\"b\"]]",
    "y <- v[k:4L]",
    "w <- c(1, 2); w[[3L]] <- k",
    "y <- p$bb",
];

#[test]
fn a_body_at_a_dead_bodys_address_runs_its_own_code() {
    // Compiled code is found through the body it was compiled from, by the body's address. Once
    // a body dies, the allocator places new bodies at its address, and each must run its own
    // code rather than the dead one's.
    with_interpreter(|| unsafe {
        for mode in [Mode::Off, Mode::Stress] {
            jit::install_mode(mode);
            for i in 1..=300 {
                run(&format!(
                    "g <- function() {{ s <- 0; for (k in 1:3) s <- s + {i}; s }}"
                ));
                let outcome = run("g()");
                run("rm(g)");
                if i % 10 == 0 {
                    interp::heap().collect(heap::Collection::Major);
                }
                assert_eq!(outcome, (3 * i).to_string(), "{mode:?}, body {i}");
            }
            jit::install_mode(Mode::Off);
        }
    });
}

#[test]
fn a_parked_return_value_survives_its_exit() {
    // Forcing `x` runs `return(...)` for `h`, which compiled `g` parks in its activation until
    // the deoptimization exit hands it to tier 0. The exit writes `i` back first, which
    // allocates, and the returned list exists nowhere but in the parked unwind.
    with_interpreter(|| unsafe {
        jit::install_mode(Mode::Stress);
        run("g <- function(n, x) { i <- n + 1L; x; i }");
        run("h <- function(n) g(n, return(list(n, n * 2L)))");
        for n in 1..=3 {
            assert_eq!(run(&format!("h({n}L)")), format!("list({n}L, {}L)", 2 * n));
        }
        let heap = interp::heap();
        heap.update_policy(|policy| policy.stress = GcStress::EveryAllocation);
        let outcome = run("h(5L)");
        heap.update_policy(|policy| policy.stress = GcStress::Off);
        jit::install_mode(Mode::Off);
        assert_eq!(outcome, "list(5L, 10L)");
    });
}

/// A compiled element operation must never cost more instructions than tier 0's handler for the
/// same shape. The machine has no hardware counters to read, so each shape runs in a child of
/// this test binary under cachegrind, which counts instructions exactly; the cost of one
/// iteration is the difference between two loop lengths, which cancels startup. Without
/// valgrind, or in a debug build, the test has nothing to measure and passes with a note.
#[test]
fn element_ops_cost_no_more_than_tier_zero() {
    const NAME: &str = "element_ops_cost_no_more_than_tier_zero";
    if let (Ok(shape), Ok(mode), Ok(iterations)) = (
        std::env::var("RY_ELEMENT_SHAPE"),
        std::env::var("RY_ELEMENT_MODE"),
        std::env::var("RY_ELEMENT_ITERATIONS"),
    ) {
        let body = ELEMENT_OPS[shape.parse::<usize>().expect("a shape index")];
        with_interpreter(|| unsafe {
            jit::install_mode(if mode == "force" {
                Mode::Stress
            } else {
                Mode::Off
            });
            run(&format!(
                "f <- function(n) {{ x <- list(a = 1, b = 2); p <- list(a = 1, bbb = 2); v <- c(1, 2, 3, 4, 5, 6); k <- 2L; for (i in 1:n) {{ {body} }}; 0 }}"
            ));
            for _ in 0..3 {
                run("f(10L)");
            }
            assert_eq!(run(&format!("f({iterations}L)")), "0");
            jit::install_mode(Mode::Off);
        });
        return;
    }
    // Unoptimized code's instruction counts measure the Rust compiler's output, not the design.
    if cfg!(debug_assertions) {
        eprintln!("{NAME}: a debug build measures nothing; run it with --release");
        return;
    }
    if std::process::Command::new("valgrind")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("{NAME}: valgrind is not installed, so nothing was measured");
        return;
    }
    let executable = std::env::current_exe().expect("the test binary's path");
    let instructions = |shape: usize, mode: &str, iterations: u64| -> u64 {
        let output = std::process::Command::new("valgrind")
            .args([
                "--tool=cachegrind",
                "--cache-sim=no",
                "--smc-check=all-non-file",
                "--cachegrind-out-file=/dev/null",
            ])
            .arg(&executable)
            .args([NAME, "--exact", "--test-threads=1"])
            .env("RY_ELEMENT_SHAPE", shape.to_string())
            .env("RY_ELEMENT_MODE", mode)
            .env("RY_ELEMENT_ITERATIONS", iterations.to_string())
            .output()
            .expect("valgrind runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "the child failed:\n{stderr}");
        stderr
            .lines()
            .find_map(|line| line.split_once("I refs:"))
            .and_then(|(_, count)| count.trim().replace(',', "").parse().ok())
            .unwrap_or_else(|| panic!("no instruction count in:\n{stderr}"))
    };
    let (short, long) = (2_000, 4_000);
    let per_iteration = |shape: usize, mode: &str| {
        (instructions(shape, mode, long) - instructions(shape, mode, short)) / (long - short)
    };
    let measured: Vec<(u64, u64)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..ELEMENT_OPS.len())
            .map(|shape| {
                scope.spawn(move || (per_iteration(shape, "off"), per_iteration(shape, "force")))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("a measuring thread"))
            .collect()
    });
    let report: Vec<String> = ELEMENT_OPS
        .iter()
        .zip(&measured)
        .map(|(body, (off, force))| format!("{body}: tier 0 {off}, compiled {force}"))
        .collect();
    eprintln!("{}", report.join("\n"));
    for (body, (off, force)) in ELEMENT_OPS.iter().zip(&measured) {
        assert!(
            force <= off,
            "`{body}` costs {force} instructions per iteration compiled but {off} in tier 0"
        );
    }
}

/// Recursive closures that compiled code calls directly, with a frame record and a native call,
/// must behave as tier 0's calls do: the same values, the same `sys.call`, `sys.function` and
/// `sys.nframe` inside the callee, `on.exit` handlers run in the same order, `<<-` and errors
/// unwinding through compiled frames, and arms whose result type changes mid-recursion so that
/// compiled callees deoptimize while compiled callers wait on them.
#[test]
fn direct_calls_agree_with_tier_zero() {
    with_interpreter(|| {
        let (mut runs, mut errors) = (0, 0);
        for_each_seed(40, |seed| {
            let mut rng = SplitMix64(seed);
            let (setup, calls) = recursive_program(&mut rng);
            let mut outcomes = Vec::new();
            // SAFETY: the interpreter is installed.
            unsafe {
                for mode in [Mode::Off, Mode::Stress] {
                    jit::install_mode(mode);
                    run(&setup);
                    let mut results: Vec<String> = calls.iter().map(|call| run(call)).collect();
                    interp::heap()
                        .update_policy(|policy| policy.stress = GcStress::EveryAllocation);
                    results.push(run(&calls[0]));
                    interp::heap().update_policy(|policy| policy.stress = GcStress::Off);
                    outcomes.push(results);
                }
                jit::install_mode(Mode::Off);
            }
            assert_eq!(
                outcomes[0], outcomes[1],
                "seed {seed}: tier 0 first, the JIT second, for\n{setup}\ncalls {calls:?}"
            );
            runs += outcomes[0].len();
            errors += outcomes[0]
                .iter()
                .filter(|outcome| outcome.starts_with("error"))
                .count();
        });
        eprintln!("{errors} of {runs} calls failed");
        assert!(
            runs < 50 || errors * 4 < runs,
            "{errors} of {runs} calls failed"
        );
    });
}

/// A callee that compiled code calls directly loses its code when a function it calls is
/// redefined. The entry that finds the code gone runs in tier 0 and reschedules the tiers, so
/// the callee waits for the threshold again instead of asking the tiers at every entry. The
/// threshold is raised above stress's second entry, where the callee would recompile at once.
#[test]
fn a_direct_callee_that_loses_its_code_is_rescheduled() {
    with_interpreter(|| unsafe {
        use interp::bytecode::{PROFILE, Tier, profile};
        jit::install_mode(Mode::Stress);
        let tier = *interp::bytecode::tier().expect("the tier is installed");
        interp::bytecode::set_tier(Some(Tier {
            entry_threshold: 50,
            ..tier
        }));
        run(concat!(
            "helper <- function(x) x + 1\n",
            "callee <- function(n) if (n <= 0) helper(n) else callee(n - 1) * 2\n",
            "caller <- function(n) callee(n) + 1",
        ));
        // The caller calls the callee directly only when the callee has code at the caller's
        // compile.
        for _ in 0..60 {
            assert_eq!(run("callee(0)"), "1");
        }
        for _ in 0..60 {
            assert_eq!(run("caller(0)"), "2");
        }
        assert!(has_compiled_code("caller"), "caller did not compile");
        assert!(has_compiled_code("callee"), "callee did not compile");
        run("helper <- function(x) x + 2");
        assert_eq!(run("caller(0)"), "3");
        let function = values::install("callee")
            .and_then(|symbol| eval::eval(symbol, values::global_env()))
            .expect("callee is defined");
        let constants = function.cdr().cdr();
        let counters = values::ints(constants.element(PROFILE)).to_vec();
        assert!(
            constants.element(interp::bytecode::TIER1) == values::nil(),
            "the redefinition left callee's code: {counters:?}"
        );
        assert!(
            counters[profile::NEXT] > counters[profile::ENTRIES],
            "callee without code asks the tiers at every entry: {counters:?}"
        );
        jit::install_mode(Mode::Off);
    });
}

/// A tree builder and a recursive evaluator that dispatches on each node's kind with `switch`
/// and reads the node with `$`, with a random set of arms and an optional `on.exit` counter.
fn recursive_program(rng: &mut SplitMix64) -> (String, Vec<String>) {
    const ARMS: &[(&str, &str)] = &[
        ("add", "evaluate(node$left) + evaluate(node$right)"),
        ("mul", "(evaluate(node$left) * evaluate(node$right)) %% 97L"),
        ("neg", "-evaluate(node$left)"),
        ("half", "evaluate(node$left) / 2"),
        (
            "fail",
            "if (node$value %% 5L == 0L) .Internal(stop(FALSE, 'bad node')) else evaluate(node$right)",
        ),
        (
            "call",
            "length(sys.call()) + sys.function()(list(kind = 'leaf', value = 3L)) + evaluate(node$left)",
        ),
        ("depth", "sys.nframe() - base + evaluate(node$right)"),
        ("count", "{ visits <<- visits + 1L; evaluate(node$left) }"),
        (
            "leave",
            "{ on.exit(trail <<- c(trail, node$value)); evaluate(node$left) - 1L }",
        ),
        ("leaf", "node$value"),
    ];
    let mut kinds = Vec::new();
    let mut arms = Vec::new();
    for (kind, arm) in ARMS {
        if rng.chance(2, 3) {
            kinds.push(format!("'{kind}'"));
            arms.push(format!("{kind} = {arm}"));
        }
    }
    // An unknown kind falls to the default arm.
    kinds.push("'other'".to_owned());
    let exit = if rng.chance(1, 3) {
        "on.exit(exits <<- exits + 1L); "
    } else {
        ""
    };
    // The test interpreter has no base R, so the setup defines the frame functions as base R
    // does, and compiled code calls them as closures.
    let setup = format!(
        "sys.call <- function(which = 0L) .Internal(sys.call(which))
         sys.function <- function(which = 0L) .Internal(sys.function(which))
         sys.nframe <- function() .Internal(sys.nframe())
         kinds <- c({kinds})
         build <- function(depth, seed) {{
           if (depth == 0L) return(list(kind = 'leaf', value = seed %% 7L))
           list(kind = kinds[[seed %% {count}L + 1L]], value = seed,
                left = build(depth - 1L, (seed * 31L + 7L) %% 1009L),
                right = build(depth - 1L, (seed * 17L + 3L) %% 1013L))
         }}
         evaluate <- function(node) {{ {exit}switch(node$kind, {arms}, 0L) }}
         drive <- function(depth, seed) {{
           exits <<- 0L; visits <<- 0L; trail <<- NULL; base <<- sys.nframe() + 1L
           tree <- build(depth, seed)
           list(evaluate(tree), exits, visits, trail)
         }}",
        kinds = kinds.join(", "),
        count = kinds.len(),
        arms = arms.join(", "),
    );
    // The test interpreter has no `tryCatch`, so an error ends the call, and the next call reads
    // what the unwinding left behind.
    let mut calls = Vec::new();
    for _ in 0..8 {
        calls.push(format!(
            "drive({}L, {}L)",
            rng.below(5) + 1,
            rng.below(1000)
        ));
        calls.push("list(exits, visits, trail)".to_owned());
    }
    (setup, calls)
}
