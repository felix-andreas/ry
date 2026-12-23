//! A routine of a builtin library that panics, or that asks for more memory than there is, raises
//! an R error, and the interpreter goes on. The interpreter runs here without base R.

use {
    heap::object::Sexp,
    interp::{
        builtin_libraries::{self, NativeCall},
        eval, lower,
        testing::with_interpreter,
        unwind::{R, Unwind},
        values,
    },
};

#[test]
fn a_failing_routine_raises_an_error() {
    with_interpreter(|| {
        // SAFETY: the interpreter is installed, and every handle comes from its heap.
        unsafe {
            builtin_libraries::register_routines(
                "stats",
                &[("LogLin", panics), ("DoubleCentre", allocates)],
            );
            builtin_libraries::load("stats", "stats").expect("the library loads");
            for _ in 0..3 {
                check_error(
                    "f <- function() .Call(\"LogLin\", 1, 2, 3, 4, 5, 6, 7)\nf()",
                    "internal error in ry's 'LogLin' routine: a bad index",
                );
                check_error(
                    "f <- function() .Call(\"DoubleCentre\", 1)\nf()",
                    "cannot allocate vector of size 4194304.0 Gb",
                );
            }
            let value = evaluate("1 + 1").expect("the interpreter goes on");
            assert_eq!(values::reals(value), [2.0]);
        }
    });
}

unsafe fn panics(_call: &NativeCall<'_>) -> R<Sexp> {
    panic!("a bad index")
}

/// Asks for more than the address space of any supported machine.
unsafe fn allocates(_call: &NativeCall<'_>) -> R<Sexp> {
    let bytes = Vec::<u8>::with_capacity(1 << 52);
    // SAFETY: the interpreter is installed.
    unsafe { values::scalar_real(bytes.capacity() as f64) }
}

unsafe fn check_error(code: &str, expected: &str) {
    // SAFETY: the interpreter is installed, and every handle comes from its heap.
    let outcome = unsafe { evaluate(code) };
    let failure = outcome.map(drop).expect_err("the routine fails");
    assert!(failure.contains(expected), "{failure:?}, not {expected:?}");
}

unsafe fn evaluate(text: &str) -> Result<Sexp, String> {
    // SAFETY: the interpreter is installed, and every handle comes from its heap.
    unsafe {
        let expressions = lower::parse_text(text, "<test>").map_err(message)?;
        let mut value = values::nil();
        for index in 0..values::length(expressions) {
            interp::interp().error_message.clear();
            value = eval::eval(expressions.element(index), values::global_env()).map_err(
                |failure| format!("{}{}", message(failure), interp::interp().error_message),
            )?;
        }
        Ok(value)
    }
}

fn message(unwind: Unwind) -> String {
    match unwind {
        Unwind::Error(failure) => failure.message,
        _ => String::new(),
    }
}
