//! What ry runs in place of a function's own code. A native fast path is a statement in front of
//! a function's body, or a rewritten body, and a program must see neither: the closure keeps the
//! body GNU R's function has, and [`FastPaths`] holds the expression its compiled code is made
//! from. The compiler asks for it whenever it compiles a closure ([`expression_to_run`]).
//!
//! An entry belongs to one definition: the formals, the body and the environment the function was
//! installed with, all compared by identity. A closure that a program edits, redefines or moves
//! to another environment differs in one of them and runs its own code. So does one that
//! `debug()` flags, because a debugger steps through the code its user sees. A function that
//! another one's body defines has a new environment on each call, so its entry is matched through
//! the function that makes it.

use {
    crate::{
        bytecode,
        handles::{self, Closure, Cx, Environment, Gc, Local},
        interp,
        session::FNV_OFFSET,
        unwind::R,
    },
    heap::{
        Marker,
        object::{Sexp, gp},
    },
};

/// The definitions that run another expression than their body, as columns that a lookup scans:
/// there are about a hundred, and only compiling a closure looks.
#[derive(Default)]
pub struct FastPaths {
    bodies: Vec<Sexp>,
    formals: Vec<Sexp>,
    environments: Vec<Sexp>,
    /// The body whose evaluation makes the closure, or the definition's own body.
    makers: Vec<Sexp>,
    expressions: Vec<Sexp>,
}

impl FastPaths {
    /// # Safety
    /// A collection is marking.
    pub(crate) unsafe fn trace(&self, marker: &mut Marker<'_>) {
        for column in self.columns() {
            for &object in column {
                marker.mark(object);
            }
        }
    }

    /// The columns, which have one length and which the start-up image stores.
    pub(crate) fn columns(&self) -> [&Vec<Sexp>; 5] {
        [
            &self.bodies,
            &self.formals,
            &self.environments,
            &self.makers,
            &self.expressions,
        ]
    }

    /// The fast paths whose [`FastPaths::columns`] are `columns`.
    pub(crate) fn from_columns(
        [bodies, formals, environments, makers, expressions]: [Vec<Sexp>; 5],
    ) -> FastPaths {
        FastPaths {
            bodies,
            formals,
            environments,
            makers,
            expressions,
        }
    }

    fn position(&self, body: Sexp, formals: Sexp) -> Option<usize> {
        (0..self.bodies.len())
            .find(|&index| self.bodies[index] == body && self.formals[index] == formals)
    }

    fn is_nested(&self, index: usize) -> bool {
        self.makers[index] != self.bodies[index]
    }

    /// The expression of definition `index` for `function`, which `defined_in` is the environment
    /// of or of the function that makes it.
    fn expression_at<'a>(
        &self,
        index: usize,
        function: Gc<'a, Closure>,
        defined_in: Gc<'a, Environment>,
    ) -> Option<Gc<'a>> {
        let runs = defined_in.raw() == self.environments[index]
            && !function.has_flag(gp::CLOSURE_DEBUG | gp::CLOSURE_STEP);
        // SAFETY: the table keeps its expressions, and only code that changes the heap changes it.
        runs.then(|| unsafe { Gc::adopt(self.expressions[index]) })
    }

    /// Drops the definitions made in `environment`, a namespace that is unloaded.
    pub(crate) fn forget_environment(&mut self, environment: Local<'_, Environment>) {
        let mut index = 0;
        while index < self.environments.len() {
            if self.environments[index] == environment.raw() {
                self.bodies.swap_remove(index);
                self.formals.swap_remove(index);
                self.environments.swap_remove(index);
                self.makers.swap_remove(index);
                self.expressions.swap_remove(index);
            } else {
                index += 1;
            }
        }
    }
}

/// The expression that `function`, a closure defined with `body`, runs instead of `body`, if
/// any. The environment of a closure that another definition makes is the frame of the call that
/// made it, which that definition's environment encloses.
pub fn expression_to_run<'a>(function: Gc<'a, Closure>, body: Gc<'a>) -> Option<Gc<'a>> {
    let paths = &interp().globals.fast_paths;
    let index = paths.position(body.raw(), function.formals().raw())?;
    let environment = function.environment();
    let defined_in = match paths.is_nested(index) {
        true => environment.enclosure()?,
        false => environment,
    };
    paths.expression_at(index, function, defined_in)
}

/// [`expression_to_run`] for code that is compiled inside the code of the function that makes the
/// closure. No call has made a frame, so `function` has the environment of that function.
pub fn expression_to_compile<'a>(function: Gc<'a, Closure>, body: Gc<'a>) -> Option<Gc<'a>> {
    let paths = &interp().globals.fast_paths;
    let index = paths.position(body.raw(), function.formals().raw())?;
    match paths.is_nested(index) {
        true => paths.expression_at(index, function, function.environment()),
        false => None,
    }
}

/// Makes `function` run `expression`, and every other closure over its formals, body and
/// environment.
pub fn install<'s>(context: &mut Cx<'s>, definition: &Definition<'s>, expression: Local<'_>) {
    let &Definition {
        owner,
        formals,
        body,
        source,
    } = definition;
    let environment = context.root(owner.read(context).environment());
    let paths = &mut interp().globals.fast_paths;
    match paths.position(body.raw(), formals.raw()) {
        Some(index) => {
            paths.environments[index] = environment.raw();
            paths.makers[index] = source.raw();
            paths.expressions[index] = expression.raw();
        }
        None => {
            paths.bodies.push(body.raw());
            paths.formals.push(formals.raw());
            paths.environments.push(environment.raw());
            paths.makers.push(source.raw());
            paths.expressions.push(expression.raw());
        }
    }
    // Code compiled before the fast path was known, which an owner keeps for the closures it
    // defines too.
    handles::set_closure_body(context, owner, source);
    bytecode::forget_shared_code(body);
    bytecode::forget_shared_code(source);
}

/// The code of a function that may get a fast path.
pub struct Definition<'s> {
    /// The closure with this code, or the one whose body defines the function.
    owner: Local<'s, Closure>,
    pub formals: Local<'s>,
    pub body: Local<'s>,
    /// The body of `owner`.
    source: Local<'s>,
}

impl<'s> Definition<'s> {
    /// The definition of `function`, or `None` for a value that is not a closure.
    pub fn of(context: &Cx<'s>, function: Local<'s>) -> Option<Definition<'s>> {
        let owner = function.downcast::<Closure>()?;
        let closure = owner.read(context);
        let source = context.root(handles::closure_source(closure)?);
        Some(Definition {
            owner,
            formals: context.root(closure.formals()),
            body: source,
            source,
        })
    }

    /// The definition of a function with `formals` and `body` that this one's body makes.
    pub fn nested(&self, formals: Local<'s>, body: Local<'s>) -> Definition<'s> {
        Definition {
            formals,
            body,
            ..*self
        }
    }

    /// The hash of the formals and of `body`, the same in every process, which recognizes the
    /// release the code is from. `RY_PRINT_FAST_PATH_HASHES=1` prints it, for updating a table
    /// of expected ones.
    pub fn hash_with(&self, context: &mut Cx<'_>, name: &str, body: Local<'_>) -> u64 {
        let mut hash = FNV_OFFSET;
        handles::stable_hash(context, self.formals, &mut hash);
        handles::stable_hash(context, body, &mut hash);
        if std::env::var_os("RY_PRINT_FAST_PATH_HASHES").is_some() {
            eprintln!("{name} {hash:#018x}");
        }
        hash
    }

    /// [`Definition::hash_with`] of the body itself.
    pub fn hash(&self, context: &mut Cx<'_>, name: &str) -> u64 {
        self.hash_with(context, name, self.body)
    }

    /// What the function runs instead of its body, if anything.
    pub fn running(&self, context: &Cx<'s>) -> Option<Local<'s>> {
        expression_to_run(self.owner.read(context), self.body.read(context))
            .map(|expression| context.root(expression))
    }

    /// Makes the function run `statement` in front of its body.
    pub fn install_in_front(&self, context: &mut Cx<'s>, statement: Local<'_>) -> R<()> {
        let rest = handles::cons(context, handles::null(), self.body, handles::null())?;
        let rest = handles::cons(context, handles::null(), statement, rest)?;
        let brace = handles::permanent_symbol(|symbols| symbols.brace);
        let block = handles::language(context, brace.value(), rest)?;
        install(context, self, block.value());
        Ok(())
    }
}
