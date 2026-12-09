//! Typed pointers and the context that make code above the heap safe Rust
//! (`docs/src/content/docs/development/design/memory-safety.md`).
//!
//! The examples, which are doc tests of what the borrow checker refuses, are in `handle.md`.
#![doc = include_str!("handle.md")]
#![deny(unsafe_op_in_unsafe_fn)]

use {
    crate::{
        Heap, HeapResult, flag_bits,
        object::{Rcomplex, Sexp, SexpType, gp},
    },
    std::{marker::PhantomData, mem::MaybeUninit, ptr::NonNull},
};

/// The permission to use the heap, under the handle scope `'s`.
///
/// It is a capability and not a reference to the heap's memory: each method dereferences the
/// heap for one operation. Native code that re-enters the runtime makes a second `Cx` while the
/// first is suspended in the native call, and no two `&mut Heap` exist at once.
pub struct Cx<'s> {
    heap: NonNull<Heap>,
    scope: Brand<'s>,
}

impl<'s> Cx<'s> {
    /// A context over `heap` whose scope is the handle stack as it stands.
    ///
    /// # Safety
    ///
    /// `heap` outlives the context, only this thread uses it, and no other context is in use
    /// until this one is dropped or lent to the code that makes the next one. The caller
    /// chooses `'s`, so it must end before the handle stack is released below its current
    /// height.
    pub unsafe fn enter(heap: NonNull<Heap>) -> Cx<'s> {
        Cx {
            heap,
            scope: PhantomData,
        }
    }

    /// The heap, for code that calls the raw API.
    ///
    /// # Safety
    ///
    /// The caller releases no handle that a `Local` of a live scope relies on, and upholds the
    /// raw API's own rules.
    pub unsafe fn raw_heap(&mut self) -> &mut Heap {
        // SAFETY: `enter`'s caller promised the heap is live and this context is the one in use.
        unsafe { &mut *self.heap.as_ptr() }
    }

    /// Keeps `value` alive until the scope ends. It takes `&self` because a push onto the
    /// handle stack frees nothing, and the value being rooted still borrows the context. A
    /// `Local` of an enclosing scope is rooted again here to become this scope's result.
    #[inline]
    pub fn root<T: Kind>(&self, value: impl Pointer<T>) -> Local<'s, T> {
        let raw = value.raw();
        // SAFETY: the heap is live (`enter`), and the handle stack is not borrowed by anything
        // a `&Cx` hands out.
        unsafe { (*self.heap.as_ptr()).root(raw) };
        Local {
            raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }

    /// The cell `environment`'s own frame holds for `symbol` as it stands. A slot frame's
    /// environment answers for its cells alone ([`Heap::own_cell`]), so no variable moves.
    #[inline]
    pub fn own_binding<'a>(
        &'a self,
        environment: impl Pointer<Environment>,
        symbol: impl Pointer<Symbol>,
    ) -> Option<Gc<'a, Binding>> {
        // SAFETY: the heap is live, both objects are live, and the read allocates nothing.
        let cell = unsafe { (*self.heap.as_ptr()).own_cell(environment.raw(), symbol.raw())? };
        // SAFETY: the environment holds the cell, and nothing collects while `self` is borrowed.
        Some(unsafe { Gc::adopt(cell) })
    }

    /// The position on the interpreter's frame stack of the live slot frame `environment`
    /// stands for ([`Heap::slot_owner`]).
    #[inline]
    pub fn slot_owner(&self, environment: impl Pointer<Environment>) -> Option<usize> {
        // SAFETY: the heap and the environment are live, and the read allocates nothing.
        unsafe { (*self.heap.as_ptr()).slot_owner(environment.raw()) }
    }

    /// Stores `value` as the value of the unforced `promise` and drops its environment
    /// ([`Heap::settle_promise`]). It takes `&self` because the store frees nothing: an object
    /// that loses its last counted reference is only listed for the next collection.
    #[inline]
    pub fn settle_promise(&self, promise: impl Pointer<Promise>, value: impl Pointer<Value>) {
        // SAFETY: the heap and both objects are live, and the store counts the reference and
        // runs the write barrier without allocating or freeing.
        unsafe { (*self.heap.as_ptr()).settle_promise(promise.raw(), value.raw()) }
    }

    /// Collects now if allocating `bytes` would pass the collection trigger, so that the
    /// `_uncollected` allocations of at most `bytes` that follow need no check of their own.
    /// Every object the caller still uses must be rooted.
    #[inline]
    pub fn reserve(&mut self, bytes: usize) {
        // SAFETY: the heap is live, and `&mut self` means no `Gc` of this context is in use, so
        // whatever a collection frees or moves is unreachable or rooted.
        unsafe { (*self.heap.as_ptr()).reserve(bytes, &[]) }
    }

    /// A new function frame enclosed by `enclosure` that stands for a running slot frame
    /// (`gp::FUNCTION_FRAME`, `gp::PENDING_FRAME` and `gp::COMPILED_FRAME`), made without a
    /// collection check: it follows a [`Cx::reserve`] that covers it. It takes `&self` because
    /// an allocation that cannot collect frees and moves nothing.
    #[inline]
    pub fn new_pending_frame_uncollected<'a>(
        &'a self,
        enclosure: impl Pointer<Environment>,
    ) -> HeapResult<Gc<'a, Environment>> {
        // SAFETY: the heap and the enclosure are live, the allocation collects nothing, and the
        // new environment lives until the next safepoint, which `'a` ends before. The flags
        // name no slot owner, which the frame records next.
        unsafe {
            let environment =
                (*self.heap.as_ptr()).alloc_environment_uncollected(enclosure.raw(), 0)?;
            environment.set_gp_bits(
                gp::FUNCTION_FRAME | gp::PENDING_FRAME | gp::COMPILED_FRAME,
                true,
            );
            Ok(Gc::adopt(environment))
        }
    }

    /// A new function frame (`gp::FUNCTION_FRAME`) enclosed by `enclosure` with room for
    /// `bindings` cells, made without a collection check: it follows a [`Cx::reserve`] that
    /// covers it. It takes `&self` because an allocation that cannot collect frees and moves
    /// nothing.
    #[inline]
    pub fn new_function_frame_uncollected<'a>(
        &'a self,
        enclosure: impl Pointer<Environment>,
        bindings: usize,
    ) -> HeapResult<Gc<'a, Environment>> {
        // SAFETY: the heap and the enclosure are live, the allocation collects nothing, and the
        // new environment lives until the next safepoint, which `'a` ends before.
        unsafe {
            let environment =
                (*self.heap.as_ptr()).alloc_environment_uncollected(enclosure.raw(), bindings)?;
            environment.set_gp_bits(gp::FUNCTION_FRAME, true);
            Ok(Gc::adopt(environment))
        }
    }

    /// A new unforced promise of `code` in `environment`, made without a collection check: it
    /// follows a [`Cx::reserve`] that covers it.
    #[inline]
    pub fn new_promise_uncollected<'a>(
        &'a self,
        code: impl Pointer<Value>,
        environment: impl Pointer<Environment>,
    ) -> HeapResult<Gc<'a, Promise>> {
        // SAFETY: the heap, the code and the environment are live, the allocation collects
        // nothing, and the promise lives until the next safepoint, which `'a` ends before.
        unsafe {
            let heap = &mut *self.heap.as_ptr();
            let unbound = heap.known.unbound;
            let promise = heap.alloc_triple_uncollected(
                SexpType::Promise,
                unbound,
                code.raw(),
                environment.raw(),
            )?;
            Ok(Gc::adopt(promise))
        }
    }

    /// Binds the formals `bindings` in the new function frame `environment`, which binds
    /// nothing yet, without a collection check ([`Heap::define_formals_uncollected`]), and
    /// marks them as its formals, which its listing puts last.
    pub fn define_formals_uncollected(
        &self,
        environment: impl Pointer<Environment>,
        bindings: &[LocalBinding<'_>],
    ) -> HeapResult<()> {
        // SAFETY: as in `define_locals_uncollected`.
        unsafe {
            let formals = std::slice::from_raw_parts(
                bindings.as_ptr().cast::<crate::Formal>(),
                bindings.len(),
            );
            let heap = &mut *self.heap.as_ptr();
            heap.define_formals_uncollected(environment.raw(), formals)?;
            heap.mark_frame_formals(environment.raw());
            Ok(())
        }
    }

    /// Binds `bindings`, none of which the function frame `environment` binds yet, without a
    /// collection check ([`Heap::define_locals_uncollected`]). It takes `&self` because the
    /// cells it makes cannot collect: the caller has reserved room or inhibited collection.
    pub fn define_locals_uncollected(
        &self,
        environment: impl Pointer<Environment>,
        bindings: &[LocalBinding<'_>],
    ) -> HeapResult<()> {
        // SAFETY: a binding is laid out as a formal, the heap, the environment and every bound
        // object are live, and the cells are made without a collection.
        unsafe {
            let formals = std::slice::from_raw_parts(
                bindings.as_ptr().cast::<crate::Formal>(),
                bindings.len(),
            );
            (*self.heap.as_ptr()).define_locals_uncollected(environment.raw(), formals)
        }
    }

    /// Records that the environment stands for the live slot frame at `owner` whose slot
    /// names are `names` ([`Heap::set_slot_owner`]).
    ///
    /// # Safety
    ///
    /// The record holds `names` without counting them, so something must keep them alive for
    /// as long as the environment stands for the frame: the frame's function does.
    #[inline]
    pub unsafe fn set_slot_owner(
        &self,
        environment: impl Pointer<Environment>,
        owner: usize,
        names: Gc<'_>,
    ) {
        // SAFETY: the heap and the environment are live, and the caller keeps the names alive.
        unsafe { (*self.heap.as_ptr()).set_slot_owner(environment.raw(), Some((owner, names.raw))) }
    }

    /// Records that the environment stands for no slot frame any more and clears its
    /// `gp::SLOT_FRAME` flags, which tell the heap to read the slot owner. An environment that
    /// stands for none keeps its count of removed bindings in the same field, so it is left as
    /// it is.
    #[inline]
    pub fn release_slot_frame(&self, environment: impl Pointer<Environment>) {
        let environment = environment.raw();
        // SAFETY: the heap and the environment are live, and no call allocates.
        unsafe {
            let heap = &mut *self.heap.as_ptr();
            if heap.slot_owner(environment).is_some() {
                heap.set_slot_owner(environment, None);
            }
            environment.set_gp_bits(gp::SLOT_FRAME, false);
        }
    }

    /// Gives up what the environment of a returning slot frame holds once nothing outlives the
    /// frame through it ([`Heap::discard_frame`]). It frees nothing at once, so `value`, which
    /// the frame returns, stays valid.
    #[inline]
    pub fn discard_frame(
        &self,
        environment: impl Pointer<Environment>,
        value: impl Pointer<Value>,
    ) {
        // SAFETY: the heap and both objects are live, and releasing references frees nothing
        // by itself.
        unsafe { (*self.heap.as_ptr()).discard_frame(environment.raw(), value.raw()) }
    }

    /// Binds `symbol` to `value` in `environment`'s own frame, making the binding when the
    /// frame has none ([`Heap::define`]).
    pub fn define(
        &mut self,
        environment: impl Pointer<Environment>,
        symbol: impl Pointer<Symbol>,
        value: impl Pointer<Value>,
    ) -> HeapResult<()> {
        // SAFETY: the heap and the three objects are live, and `&mut self` means no `Gc` of this
        // context is in use while a new binding allocates.
        unsafe { (*self.heap.as_ptr()).define(environment.raw(), symbol.raw(), value.raw()) }
    }

    /// Stores `value` in `binding` ([`Heap::set_binding_value`]).
    pub fn set_binding_value(
        &mut self,
        binding: impl Pointer<Binding>,
        value: impl Pointer<Value>,
    ) -> HeapResult<()> {
        // SAFETY: the heap and both objects are live, and `&mut self` covers the write barrier.
        unsafe { (*self.heap.as_ptr()).set_binding_value(binding.raw(), value.raw()) }
    }

    /// Tells a method's slot frame environment the names of its dispatch variables
    /// ([`Heap::expect_dispatch_variables`]).
    #[inline]
    pub fn expect_dispatch_variables<'a>(
        &self,
        environment: impl Pointer<Environment>,
        symbols: impl Iterator<Item = Gc<'a, Symbol>>,
    ) {
        // SAFETY: the heap, the environment and the symbols are live, and recording a name
        // allocates nothing.
        unsafe {
            (*self.heap.as_ptr())
                .expect_dispatch_variables(environment.raw(), symbols.map(|symbol| symbol.raw))
        }
    }

    /// Lists a closure frame's bindings as a call binds them ([`Heap::order_frame`]).
    #[inline]
    pub fn order_frame(
        &self,
        environment: impl Pointer<Environment>,
        rank: impl Fn(Gc<'_, Symbol>) -> Option<u32>,
        formals: u32,
    ) {
        // SAFETY: the heap and the environment are live, every symbol the frame binds is live,
        // and ordering the bindings allocates nothing.
        unsafe {
            (*self.heap.as_ptr()).order_frame(
                environment.raw(),
                |symbol| rank(Gc::adopt(symbol)),
                formals,
            )
        }
    }

    /// Stores `value` as the value of `promise`, which counts the reference and runs the
    /// write barrier. It takes `&self` because the store frees nothing.
    #[inline]
    pub fn set_promise_value(&self, promise: impl Pointer<Promise>, value: impl Pointer<Value>) {
        // SAFETY: the heap and both objects are live, and the store frees nothing.
        unsafe { (*self.heap.as_ptr()).set_car(promise.raw(), value.raw()) }
    }

    /// Stores `code` as the expression of `promise` ([`Cx::set_promise_value`]).
    #[inline]
    pub fn set_promise_code(&self, promise: impl Pointer<Promise>, code: impl Pointer<Value>) {
        // SAFETY: as for `set_promise_value`.
        unsafe { (*self.heap.as_ptr()).set_cdr(promise.raw(), code.raw()) }
    }

    /// Stores `environment` in the environment field of `promise`, an environment, code or
    /// `NULL` ([`Gc::environment`], [`Cx::set_promise_value`]).
    #[inline]
    pub fn set_promise_environment(
        &self,
        promise: impl Pointer<Promise>,
        environment: impl Pointer<Value>,
    ) {
        // SAFETY: as for `set_promise_value`.
        unsafe { (*self.heap.as_ptr()).set_tag(promise.raw(), environment.raw()) }
    }

    /// Stores `compiled` in the attribute field of `promise` ([`Gc::compiled`],
    /// [`Cx::set_promise_value`]).
    #[inline]
    pub fn set_promise_compiled(
        &self,
        promise: impl Pointer<Promise>,
        compiled: impl Pointer<Value>,
    ) {
        // SAFETY: as for `set_promise_value`.
        unsafe { (*self.heap.as_ptr()).set_attrib(promise.raw(), compiled.raw()) }
    }

    /// The answer `read` finds in the heap, or else the answer `make` makes, which may
    /// allocate. [`Cx::read_or`] for an answer that always exists.
    #[inline]
    pub fn read_or_make<'a, T: Kind, E>(
        &'a mut self,
        read: impl for<'r> FnOnce(&'r Cx<'s>) -> Option<Gc<'r, T>>,
        make: impl FnOnce(&'a mut Cx<'s>) -> Result<Gc<'a, T>, E>,
    ) -> Result<Gc<'a, T>, E> {
        let this: *mut Cx<'s> = self;
        // SAFETY: as in `read_or`.
        if let Some(answer) = read(unsafe { &*this }) {
            return Ok(answer);
        }
        make(unsafe { &mut *this })
    }

    /// The answer `read` finds in the heap, or else the answer of `rest`, which may allocate.
    /// Because the answer borrows the context, a caller returns it before the next safepoint
    /// and it needs no root.
    #[inline]
    pub fn read_or<'a, T: Kind, E>(
        &'a mut self,
        read: impl for<'r> FnOnce(&'r Cx<'s>) -> Option<Gc<'r, T>>,
        rest: impl FnOnce(&'a mut Cx<'s>) -> Result<Option<Gc<'a, T>>, E>,
    ) -> Result<Option<Gc<'a, T>>, E> {
        let this: *mut Cx<'s> = self;
        // SAFETY: `this` is the exclusive borrow `self`, used as a shared borrow for `'a` when
        // `read` answers and as itself when `read` declines, never both: `read` must accept
        // every lifetime, so it keeps neither the context nor a pointer when it declines.
        // The borrow checker cannot see that the two uses exclude each other (its "problem
        // case 3"), which is the only reason this is not written as a plain `if let`.
        if let Some(answer) = read(unsafe { &*this }) {
            return Ok(Some(answer));
        }
        rest(unsafe { &mut *this })
    }

    /// The answer of `read`, which may allocate and borrows the context, rooted in this scope
    /// so that it outlives the next safepoint. One function then serves a caller that hands
    /// the answer straight on and a caller that keeps it.
    #[inline]
    pub fn root_answer<T: Kind, E>(
        &mut self,
        read: impl for<'a> FnOnce(&'a mut Cx<'s>) -> Result<Gc<'a, T>, E>,
    ) -> Result<Local<'s, T>, E> {
        let raw = read(self)?.raw;
        // SAFETY: the heap is live, and the answer was live when `read` returned; nothing has
        // run since.
        unsafe { (*self.heap.as_ptr()).root(raw) };
        Ok(Local {
            raw,
            scope: PhantomData,
            kind: PhantomData,
        })
    }

    /// A new vector of `length` elements: zeros, `NULL`s or empty strings.
    #[inline]
    pub fn alloc<T: Vector>(&mut self, length: usize) -> HeapResult<Fresh<'s, T>> {
        // SAFETY: the heap is live, and `&mut self` means no slice or unrooted value is alive.
        let heap = unsafe { &mut *self.heap.as_ptr() };
        // SAFETY: `T::TYPE` is a vector type, and a length over `isize::MAX` casts to a
        // negative one, which the heap refuses.
        let raw = unsafe { heap.alloc_vector_rooted(T::TYPE, length as isize)? };
        Ok(Fresh {
            raw,
            scope: PhantomData,
            kind: PhantomData,
        })
    }

    /// A new vector of `length` elements for one fill that writes every element: a number
    /// vector skips the zeroing [`Cx::alloc`] does.
    #[inline]
    pub fn alloc_unfilled<T: Vector>(&mut self, length: usize) -> HeapResult<Unfilled<'s, T>> {
        // SAFETY: the heap is live, and `&mut self` means no slice or unrooted value is alive.
        let heap = unsafe { &mut *self.heap.as_ptr() };
        let raw = match T::TYPE {
            SexpType::Logical
            | SexpType::Integer
            | SexpType::Real
            | SexpType::I64
            | SexpType::Complex
            | SexpType::Raw => {
                // SAFETY: the elements are written before anything reads them, by
                // `Unfilled::fill`, the only way to the vector.
                unsafe { heap.alloc_vector_uninit(T::TYPE, length)? }
            }
            // A list or string vector is filled with `NULL` or the empty string, because a
            // collection may trace it before the fill. The heap's inline path keeps that one
            // call deep, as for a number vector.
            // SAFETY: `T::TYPE` is a vector type, and a length past `isize` wraps to a
            // negative one, which the heap refuses.
            _ => unsafe { heap.alloc_vector_inline(T::TYPE, length as isize)? },
        };
        heap.root(raw);
        Ok(Unfilled {
            raw,
            scope: PhantomData,
            kind: PhantomData,
        })
    }

    /// A new vector of the one element `value`.
    #[inline]
    pub fn scalar<T: Atomic>(&mut self, value: T::Element) -> HeapResult<Fresh<'s, T>> {
        // The heap's scalar slot covers the five R number types; an `I64` takes the general path.
        if T::TYPE == SexpType::I64 {
            return Ok(self.alloc_unfilled::<T>(1)?.fill(std::iter::once(value)));
        }
        const { assert!(size_of::<T::Element>() <= 16) };
        let mut payload = [0u64; 2];
        // SAFETY: an atomic element is plain data of at most the payload's 16 bytes, and the
        // two do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&raw const value).cast::<u8>(),
                payload.as_mut_ptr().cast::<u8>(),
                size_of::<T::Element>(),
            );
        }
        // SAFETY: the heap is live, and `&mut self` means no slice or unrooted value is alive.
        let heap = unsafe { &mut *self.heap.as_ptr() };
        // SAFETY: `T::TYPE` is one of the number types the scalar slot holds.
        let raw = unsafe { heap.alloc_scalar(T::TYPE, payload)? };
        heap.root(raw);
        Ok(Fresh {
            raw,
            scope: PhantomData,
            kind: PhantomData,
        })
    }

    /// Runs `body` in a nested handle scope: whatever it roots is released on return, and its
    /// result is rooted again in this scope.
    #[inline]
    pub fn scope<T: Kind, E: Reroot>(
        &mut self,
        body: impl for<'inner> FnOnce(&mut Cx<'inner>) -> Result<Local<'inner, T>, E>,
    ) -> Result<Local<'s, T>, E> {
        // SAFETY: the heap is live.
        let mark = unsafe { (*self.heap.as_ptr()).handle_mark() };
        let mut inner = Cx {
            heap: self.heap,
            scope: PhantomData,
        };
        let result = body(&mut inner);
        // SAFETY: the heap is live. Every `Local` and `Fresh` of the inner scope is gone,
        // because `'inner` is not nameable outside `body`, so nothing relies on the handles
        // above `mark` except the result, which is rooted again before anything can collect.
        let heap = unsafe { &mut *self.heap.as_ptr() };
        heap.release_handles(mark);
        match result {
            Ok(value) => {
                heap.root(value.raw);
                Ok(Local {
                    raw: value.raw,
                    scope: PhantomData,
                    kind: PhantomData,
                })
            }
            Err(error) => {
                error.reroot(heap);
                Err(error)
            }
        }
    }
}

impl<'s> Cx<'s> {
    /// [`Cx::scope`] for a body that also reads handles of this scope, which the [`Enclosing`]
    /// it receives passes in.
    #[inline]
    pub fn scope_enclosed<T: Kind, E: Reroot>(
        &mut self,
        body: impl for<'inner> FnOnce(
            &mut Cx<'inner>,
            Enclosing<'s, 'inner>,
        ) -> Result<Local<'inner, T>, E>,
    ) -> Result<Local<'s, T>, E> {
        let raw =
            self.scope_reading(|inner, enclosing| body(inner, enclosing).map(|value| value.raw));
        // SAFETY: the heap is live, and the result was a handle of the released scope, so no
        // allocation has run since its root was released.
        let heap = unsafe { &mut *self.heap.as_ptr() };
        raw.map(|raw| {
            heap.root(raw);
            Local {
                raw,
                scope: PhantomData,
                kind: PhantomData,
            }
        })
    }

    /// A nested brand without a handle mark: what the body roots stays on the stack until this
    /// scope releases it. It suits a body whose roots something else releases as it ends, such
    /// as an interpreter frame, which releases to its own mark when it is left and roots the
    /// value it returns.
    #[inline(always)]
    pub fn branded<V>(
        &mut self,
        body: impl for<'inner> FnOnce(&mut Cx<'inner>, Enclosing<'s, 'inner>) -> V,
    ) -> V {
        let mut inner = Cx {
            heap: self.heap,
            scope: PhantomData,
        };
        body(
            &mut inner,
            Enclosing {
                enclosing: PhantomData,
                inner: PhantomData,
            },
        )
    }

    /// A nested handle scope for a body that reads handles of this scope and hands out plain
    /// data: it receives an [`Enclosing`], which passes those handles in, and whatever it roots
    /// is released on return. A loop that runs R code for each element uses it, so that the
    /// roots of one element are released before the next and nothing is allocated to carry
    /// the element's result out. `V` cannot name the nested scope, which is higher-ranked, so
    /// no handle of it leaves the body.
    #[inline]
    pub fn scope_reading<V, E: Reroot>(
        &mut self,
        body: impl for<'inner> FnOnce(&mut Cx<'inner>, Enclosing<'s, 'inner>) -> Result<V, E>,
    ) -> Result<V, E> {
        // SAFETY: the heap is live.
        let mark = unsafe { (*self.heap.as_ptr()).handle_mark() };
        let mut inner = Cx {
            heap: self.heap,
            scope: PhantomData,
        };
        let result = body(
            &mut inner,
            Enclosing {
                enclosing: PhantomData,
                inner: PhantomData,
            },
        );
        // SAFETY: the heap is live, and no handle of the inner scope outlives `body`, as in
        // [`Cx::scope`]; an error is rooted again before anything can collect.
        let heap = unsafe { &mut *self.heap.as_ptr() };
        heap.release_handles(mark);
        if let Err(error) = &result {
            error.reroot(heap);
        }
        result
    }
}

impl<'s> Cx<'s> {
    /// Runs `step` in a fresh nested handle scope per iteration, from `first`, until it is
    /// [`Step::Done`]. Each iteration's roots are released before the next, and the value it
    /// hands on is rooted again in the next one's scope, so a loop of any length holds a
    /// constant number of handles. A trampoline uses it to run a chain of calls in one place.
    #[inline]
    pub fn scope_loop<T: Kind, U: Kind, E: Reroot>(
        &mut self,
        first: Local<'s, T>,
        mut step: impl for<'inner> FnMut(
            &mut Cx<'inner>,
            Enclosing<'s, 'inner>,
            Local<'inner, T>,
        ) -> Result<Step<'inner, T, U>, E>,
    ) -> Result<Local<'s, U>, E> {
        // SAFETY: the heap is live.
        let mark = unsafe { (*self.heap.as_ptr()).handle_mark() };
        let mut carried = first.raw;
        loop {
            // SAFETY: the heap is live, and `carried` is live: it is `first`, which this scope
            // roots, or the value of the last iteration, whose root was released with no
            // allocation since.
            let heap = unsafe { &mut *self.heap.as_ptr() };
            heap.root(carried);
            let mut inner = Cx {
                heap: self.heap,
                scope: PhantomData,
            };
            let value = Local {
                raw: carried,
                scope: PhantomData,
                kind: PhantomData,
            };
            let result = step(
                &mut inner,
                Enclosing {
                    enclosing: PhantomData,
                    inner: PhantomData,
                },
                value,
            );
            // SAFETY: as in [`Cx::scope`]: no handle of the iteration's scope outlives `step`
            // but its result, which is rooted again before anything can collect.
            let heap = unsafe { &mut *self.heap.as_ptr() };
            heap.release_handles(mark);
            match result {
                Ok(Step::Next(next)) => carried = next.raw,
                Ok(Step::Done(value)) => {
                    heap.root(value.raw);
                    return Ok(Local {
                        raw: value.raw,
                        scope: PhantomData,
                        kind: PhantomData,
                    });
                }
                Err(error) => {
                    error.reroot(heap);
                    return Err(error);
                }
            }
        }
    }
}

/// What one iteration of [`Cx::scope_loop`] ends with: the value the next one starts from, or
/// the loop's result.
pub enum Step<'s, T: Kind, U: Kind> {
    Next(Local<'s, T>),
    Done(Local<'s, U>),
}

/// Proof that the scope `'s` encloses the scope `'inner`, which [`Cx::scope_reading`] hands
/// its body: a handle of `'s` stays rooted for all of `'inner`, so it is a handle of `'inner`
/// too.
#[derive(Clone, Copy)]
pub struct Enclosing<'s, 'inner> {
    enclosing: Brand<'s>,
    inner: Brand<'inner>,
}

impl<'s, 'inner> Enclosing<'s, 'inner> {
    #[inline(always)]
    pub fn pass<T: Kind>(self, value: Local<'s, T>) -> Local<'inner, T> {
        Local {
            raw: value.raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }
}

/// An error type a scope can pass outward: it roots again whatever heap objects it carries.
///
/// # Safety
///
/// After `reroot`, every object the error gives access to is on the handle stack.
pub unsafe trait Reroot {
    fn reroot(&self, heap: &mut Heap);
}

// SAFETY: a heap error carries no object.
unsafe impl Reroot for crate::HeapError {
    fn reroot(&self, _heap: &mut Heap) {}
}

/// A pointer read from the heap and not rooted. It borrows the context it was read through, so
/// it ends at the next safepoint. It is laid out as the pointer, so a vector's element storage
/// reads as a slice of them ([`Gc::elements`]).
#[repr(transparent)]
pub struct Gc<'a, T: Kind = Value> {
    raw: Sexp,
    borrow: PhantomData<&'a ()>,
    kind: PhantomData<T>,
}

impl<T: Kind> Clone for Gc<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Kind> Copy for Gc<'_, T> {}

impl<'a, T: Kind> Gc<'a, T> {
    /// # Safety
    ///
    /// `raw` is a live object that `T` admits, and it stays live for `'a`.
    #[inline]
    pub unsafe fn adopt(raw: Sexp) -> Gc<'a, T> {
        Gc {
            raw,
            borrow: PhantomData,
            kind: PhantomData,
        }
    }

    #[inline]
    pub fn raw(self) -> Sexp {
        self.raw
    }

    #[inline]
    pub fn value(self) -> Gc<'a, Value> {
        Gc {
            raw: self.raw,
            borrow: PhantomData,
            kind: PhantomData,
        }
    }

    #[inline]
    pub fn r_type(self) -> SexpType {
        // SAFETY: the object is live for `'a`.
        unsafe { self.raw.kind() }
    }

    /// Whether more than one object refers to this one ([`Local::is_shared`]).
    #[inline]
    pub fn is_shared(self) -> bool {
        // SAFETY: the object is live for `'a`.
        unsafe { self.raw.refcount() > 1 }
    }

    /// Whether any of the flags `bits` (`object::gp`) is set in the object's header.
    #[inline]
    pub fn has_flag(self, bits: u16) -> bool {
        // SAFETY: the object is live for `'a`, and the test reads its header.
        unsafe { self.raw.has_gp(bits) }
    }

    /// Whether this and `other` are one object. Strings have no such test, because one text
    /// can be several objects: compare them with `interp::handles::same_text`.
    #[inline]
    pub fn is<U: Identity>(self, other: impl Pointer<U>) -> bool
    where
        T: Identity,
    {
        self.raw == other.raw()
    }

    /// This pointer as a `U`, when the object is one.
    #[inline]
    pub fn downcast<U: Exact>(self) -> Option<Gc<'a, U>> {
        admits::<U>(self.raw).then_some(Gc {
            raw: self.raw,
            borrow: PhantomData,
            kind: PhantomData,
        })
    }

    /// This pointer as a standard vector of `U`, or `None` when the object is another type or
    /// an ALTREP vector of `U`'s type, which has no element storage. Only a path that falls
    /// back to one that expands ALTREP objects may read that `None` as "not a `U`".
    #[inline]
    pub fn standard<U: Vector>(self) -> Option<Gc<'a, U>> {
        admits::<U>(self.raw).then_some(Gc {
            raw: self.raw,
            borrow: PhantomData,
            kind: PhantomData,
        })
    }
}

impl<'a, T: Vector> Gc<'a, T> {
    #[inline]
    pub fn len(self) -> usize {
        // SAFETY: a standard vector keeps its length in its header.
        unsafe { self.raw.length() as usize }
    }

    #[inline]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
}

impl<'a, T: Atomic> Gc<'a, T> {
    /// The elements, which live as long as the borrow that keeps the object from collection.
    #[inline]
    pub fn as_slice(self) -> &'a [T::Element] {
        // SAFETY: the vector stores `length` initialized elements, and no write is open while
        // the context is borrowed shared.
        unsafe { self.raw.slice() }
    }
}

impl<'a, T: Elements> Gc<'a, T> {
    /// The elements, which live as long as the borrow that keeps the vector from collection.
    #[inline]
    pub fn elements(self) -> &'a [Gc<'a, T::Element>] {
        // SAFETY: `Gc` is laid out as a `Sexp`, and a standard vector of pointers stores
        // `length` live objects of the element kind, which no store replaces while the context
        // is borrowed shared.
        unsafe {
            std::slice::from_raw_parts(self.raw.data() as *const Gc<'a, T::Element>, self.len())
        }
    }

    #[inline]
    pub fn get(self, index: usize) -> Gc<'a, T::Element> {
        assert!(index < self.len(), "element index out of bounds");
        // SAFETY: the index is in bounds of a standard vector of pointers, each a live object
        // of the element kind.
        unsafe { Gc::adopt(*(self.raw.data() as *const Sexp).add(index)) }
    }
}

impl<'a> Gc<'a, Chars> {
    /// The string's bytes.
    #[inline]
    pub fn bytes(self) -> &'a [u8] {
        // SAFETY: a live `CHARSXP` holds `length` bytes, and it is live for `'a`.
        unsafe { self.raw.bytes() }
    }

    /// Whether any of the encoding marks `bits` (`object::gp`) is set.
    #[inline]
    pub fn has_mark(self, bits: u16) -> bool {
        // SAFETY: the pointer is a live object, whose header holds the marks.
        unsafe { self.raw.has_gp(bits) }
    }

    /// Whether the heap found the bytes to be valid UTF-8 when it interned them.
    #[inline]
    pub fn is_valid_utf8(self) -> bool {
        // SAFETY: the pointer is a live `CHARSXP`.
        unsafe { self.raw.is_valid_utf8() }
    }
}

impl<'a> Gc<'a, Symbol> {
    /// The symbol's print name.
    #[inline]
    pub fn name(self) -> Gc<'a, Chars> {
        // SAFETY: a symbol's `car` is its print name, a `CHARSXP` that the symbol keeps alive.
        unsafe { Gc::adopt(self.raw.car()) }
    }

    /// The builtin `.Internal(name(...))` calls for this name, or `NULL`.
    #[inline]
    pub fn internal(self) -> Gc<'a> {
        // SAFETY: a symbol's `tag` holds its internal function or `NULL`, and the builtin table
        // keeps every internal for as long as the heap lives.
        unsafe { Gc::adopt(self.raw.tag()) }
    }
}

impl<'a> Gc<'a, Pairlist> {
    /// The cell's value.
    #[inline]
    pub fn head(self) -> Gc<'a> {
        // SAFETY: the cell is live for `'a` and keeps its fields alive.
        unsafe { Gc::adopt(self.raw.car()) }
    }

    /// The cell's tag: a symbol, or `NULL`.
    #[inline]
    pub fn tag(self) -> Gc<'a> {
        // SAFETY: as for `head`.
        unsafe { Gc::adopt(self.raw.tag()) }
    }

    /// The next cell, or what ends the list.
    #[inline]
    pub fn rest(self) -> Gc<'a> {
        // SAFETY: as for `head`.
        unsafe { Gc::adopt(self.raw.cdr()) }
    }
}

impl<'a> Gc<'a, Language> {
    /// The function position of the call.
    #[inline]
    pub fn head(self) -> Gc<'a> {
        // SAFETY: the cell is live for `'a` and keeps its fields alive.
        unsafe { Gc::adopt(self.raw.car()) }
    }

    /// The call's arguments: a pairlist, or `NULL`.
    #[inline]
    pub fn rest(self) -> Gc<'a> {
        // SAFETY: as for `head`.
        unsafe { Gc::adopt(self.raw.cdr()) }
    }
}

impl<'a> Gc<'a, Promise> {
    /// The expression the promise evaluates.
    #[inline]
    pub fn code(self) -> Gc<'a> {
        // SAFETY: the promise is live for `'a` and keeps its expression alive.
        unsafe { Gc::adopt(self.raw.cdr()) }
    }

    /// The promise's value, or the unbound marker until it is forced.
    #[inline]
    pub fn result(self) -> Gc<'a> {
        // SAFETY: the promise is live for `'a` and keeps its value alive.
        unsafe { Gc::adopt(self.raw.car()) }
    }

    /// Sets or clears the interpreter's flags `bits` of the promise: its forcing state, which
    /// only the interpreter reads.
    #[inline]
    pub fn set_flags(self, bits: u16, on: bool) {
        // SAFETY: the promise is live for `'a`, and the flags are bits of its header that no
        // reader keeps across a change.
        unsafe { self.raw.set_gp_bits(bits, on) }
    }

    /// The environment the expression is evaluated in, `NULL` once the promise is forced. An
    /// argument reference ([`gp::ARGUMENT_REFERENCE`]) keeps its caller's environment or code
    /// here, or `NULL`.
    #[inline]
    pub fn environment(self) -> Gc<'a> {
        // SAFETY: the promise is live for `'a` and keeps its environment alive.
        unsafe { Gc::adopt(self.raw.tag()) }
    }

    /// The compiled code the promise runs in place of its expression, or `NULL`: the
    /// interpreter keeps it in the attribute field, which a promise otherwise never uses. A slot
    /// frame's argument reference keeps the frame and slot it reads here.
    #[inline]
    pub fn compiled(self) -> Gc<'a> {
        // SAFETY: the promise is live for `'a` and keeps its attribute field alive.
        unsafe { Gc::adopt(self.raw.attrib()) }
    }
}

impl<'a> Gc<'a, Closure> {
    /// Clears the debugger's single-step flag ([`gp::CLOSURE_STEP`]) of the closure.
    #[inline]
    pub fn clear_step(self) {
        // SAFETY: the closure is live for `'a`, and the flag is a bit of its header that only
        // the debugger reads, never across a change.
        unsafe { self.raw.set_gp_bits(gp::CLOSURE_STEP, false) }
    }

    /// The formals: a pairlist of defaults, each tagged with its formal's name, or `NULL`.
    #[inline]
    pub fn formals(self) -> Gc<'a> {
        // SAFETY: the closure is live for `'a` and keeps its formals alive.
        unsafe { Gc::adopt(self.raw.car()) }
    }

    /// The body: the expression the closure was defined with, or the code it compiled to.
    #[inline]
    pub fn body(self) -> Gc<'a> {
        // SAFETY: the closure is live for `'a` and keeps its body alive.
        unsafe { Gc::adopt(self.raw.cdr()) }
    }

    /// The environment the closure was defined in, which encloses the environment of a call.
    #[inline]
    pub fn environment(self) -> Gc<'a, Environment> {
        // SAFETY: the closure is live for `'a` and keeps its environment alive, and a closure's
        // environment is always an environment.
        unsafe { Gc::adopt(self.raw.tag()) }
    }
}

impl<'a> Gc<'a, Bytecode> {
    /// The constant pool, a list whose leading entries the interpreter reserves for the code's
    /// own tables.
    #[inline]
    pub fn constants(self) -> Gc<'a> {
        // SAFETY: the code object is live for `'a` and keeps its constants alive.
        unsafe { Gc::adopt(self.raw.cdr()) }
    }
}

/// A variable a function frame binds: its symbol, its value and whether it is a missing
/// formal ([`Cx::define_locals_uncollected`]). It is laid out as a [`Formal`], so a list of
/// them binds without a copy.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct LocalBinding<'a> {
    pub symbol: Gc<'a, Symbol>,
    pub value: Gc<'a>,
    pub missing: bool,
}

const _: () = {
    use std::mem::{align_of, offset_of, size_of};
    assert!(size_of::<LocalBinding<'static>>() == size_of::<crate::Formal>());
    assert!(align_of::<LocalBinding<'static>>() == align_of::<crate::Formal>());
    assert!(offset_of!(LocalBinding<'static>, symbol) == offset_of!(crate::Formal, symbol));
    assert!(offset_of!(LocalBinding<'static>, value) == offset_of!(crate::Formal, value));
    assert!(offset_of!(LocalBinding<'static>, missing) == offset_of!(crate::Formal, missing));
};

impl<'a> Gc<'a, Environment> {
    /// The environment that encloses this one, which lookups continue in, or `None` when the
    /// enclosure is `NULL`, as it is for the empty environment and the namespace registry.
    #[inline]
    pub fn enclosure(self) -> Option<Gc<'a, Environment>> {
        // SAFETY: the environment is live for `'a` and keeps its enclosure alive, and every
        // enclosure but the empty environment's is an environment.
        unsafe {
            let enclosure = self.raw.enclosure();
            (enclosure.kind() == SexpType::Environment).then(|| Gc::adopt(enclosure))
        }
    }

    /// Whether the environment's own frame may bind `symbol` ([`crate::Heap::may_bind`]):
    /// `false` proves it does not, and `true` asks for a search of its cells or slots.
    #[inline(always)]
    pub fn may_bind(self, symbol: impl Pointer<Symbol>) -> bool {
        // SAFETY: the environment is live for `'a`, and the test reads its frame's filter.
        unsafe { (*self.raw.frame_ptr()).may_bind(symbol.raw()) }
    }

    /// Clears the flag that says compiled code's registers may hold the frame's values
    /// (`gp::COMPILED_FRAME`), once the frame's body has returned. The frame flags that decide
    /// where its variables live are set only by the heap's frame operations.
    #[inline]
    pub fn clear_compiled_frame(self) {
        // SAFETY: the environment is live for `'a`, and the flag is a bit of its header that no
        // reader keeps across a change.
        unsafe { self.raw.set_gp_bits(gp::COMPILED_FRAME, false) }
    }
}

impl<'a> Gc<'a, Binding> {
    /// The bound value: a variable's value, a promise, or an active binding's function.
    #[inline]
    pub fn content(self) -> Gc<'a> {
        // SAFETY: the cell is live for `'a` and keeps its value alive.
        unsafe { Gc::adopt(self.raw.cdr()) }
    }

    /// Whether reading the binding calls a function instead.
    #[inline]
    pub fn is_active(self) -> bool {
        // SAFETY: the cell is live, and the test reads its header.
        unsafe { self.raw.has_gp(gp::ACTIVE_BINDING) }
    }

    /// Whether an assignment to the binding is an error.
    #[inline]
    pub fn is_locked(self) -> bool {
        // SAFETY: the cell is live, and the test reads its header.
        unsafe { self.raw.has_gp(gp::BINDING_LOCKED) }
    }
}

/// A pointer rooted in the handle scope `'s`.
#[repr(transparent)]
pub struct Local<'s, T: Kind = Value> {
    raw: Sexp,
    scope: Brand<'s>,
    kind: PhantomData<T>,
}

impl<T: Kind> Clone for Local<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Kind> Copy for Local<'_, T> {}

impl<'s, T: Kind> Local<'s, T> {
    /// # Safety
    ///
    /// `raw` is a live object that `T` admits, and a root keeps it alive for `'s`.
    #[inline]
    pub unsafe fn adopt(raw: Sexp) -> Local<'s, T> {
        Local {
            raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }

    /// A caller's raw values as values of the scope, without copying them.
    ///
    /// # Safety
    ///
    /// Each of `raw` is a live object that `T` admits, and a root keeps it alive for `'s`.
    #[inline]
    pub unsafe fn adopt_slice<'a>(raw: &'a [Sexp]) -> &'a [Local<'s, T>] {
        // SAFETY: the caller's contract, and `Local` is `repr(transparent)` over `Sexp`.
        unsafe { &*(std::ptr::from_ref(raw) as *const [Local<'s, T>]) }
    }

    #[inline]
    pub fn raw(self) -> Sexp {
        self.raw
    }

    #[inline]
    pub fn value(self) -> Local<'s, Value> {
        Local {
            raw: self.raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }

    #[inline]
    pub fn r_type(self) -> SexpType {
        // SAFETY: the object is rooted.
        unsafe { self.raw.kind() }
    }

    /// Whether more than one object refers to this one, so that a change must go into a copy.
    /// An element of a shared list is reachable through that list's other owners even when
    /// this is false for the element.
    #[inline]
    pub fn is_shared(self) -> bool {
        // SAFETY: the object is rooted.
        unsafe { self.raw.refcount() > 1 }
    }

    /// How many references reach this object, counted above the floor a package's ALTREP
    /// instance starts from ([`Sexp::references`]), or `None` once the count saturated.
    #[inline]
    pub fn references(self) -> Option<u16> {
        // SAFETY: the object is rooted.
        unsafe { self.raw.references() }
    }

    /// Whether this and `other` are one object. Strings have no such test, because one text
    /// can be several objects: compare them with `interp::handles::same_text`.
    #[inline]
    pub fn is<U: Identity>(self, other: impl Pointer<U>) -> bool
    where
        T: Identity,
    {
        self.raw == other.raw()
    }

    /// This pointer as a `U`, when the object is one.
    #[inline]
    pub fn downcast<U: Exact>(self) -> Option<Local<'s, U>> {
        admits::<U>(self.raw).then_some(Local {
            raw: self.raw,
            scope: PhantomData,
            kind: PhantomData,
        })
    }

    /// This pointer as a standard vector of `U`, or `None` when the object is another type or
    /// an ALTREP vector of `U`'s type, which has no element storage. Only a path that falls
    /// back to one that expands ALTREP objects may read that `None` as "not a `U`".
    #[inline]
    pub fn standard<U: Vector>(self) -> Option<Local<'s, U>> {
        admits::<U>(self.raw).then_some(Local {
            raw: self.raw,
            scope: PhantomData,
            kind: PhantomData,
        })
    }

    /// The object as a pointer that borrows the context, for the readers [`Gc`] has.
    #[inline]
    pub fn read<'a>(self, _cx: &'a Cx<'_>) -> Gc<'a, T>
    where
        's: 'a,
    {
        Gc {
            raw: self.raw,
            borrow: PhantomData,
            kind: PhantomData,
        }
    }

    /// The attribute list, or `NULL`.
    #[inline]
    pub fn attributes<'a>(self, _cx: &'a Cx<'_>) -> Gc<'a, Value>
    where
        's: 'a,
    {
        // SAFETY: the object is rooted, and what it refers to is live until a safepoint.
        unsafe { Gc::adopt(self.raw.attrib()) }
    }
}

impl<'s, T: Vector> Local<'s, T> {
    #[inline]
    pub fn len(self) -> usize {
        // SAFETY: a standard vector keeps its length in its header.
        unsafe { self.raw.length() as usize }
    }

    #[inline]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
}

impl<'s, T: Atomic> Local<'s, T> {
    /// The elements. The slice borrows the context, so no safepoint and no in-place write
    /// happens while it lives.
    #[inline]
    pub fn as_slice<'a>(self, _cx: &'a Cx<'_>) -> &'a [T::Element]
    where
        's: 'a,
    {
        // SAFETY: a standard vector of this kind stores `length` elements of `T::Element`,
        // and writes to a visible object need `&mut Cx`.
        unsafe { self.raw.slice() }
    }
}

impl<'s, T: Elements> Local<'s, T> {
    /// One element. A list or string vector hands out no slice, so a store through `&Cx`
    /// never changes memory a slice borrows.
    #[inline]
    pub fn get<'a>(self, _cx: &'a Cx<'_>, index: usize) -> Gc<'a, T::Element>
    where
        's: 'a,
    {
        assert!(index < self.len(), "element index out of bounds");
        // SAFETY: the index is in bounds, a standard vector of this kind stores pointers to
        // live objects of the element kind, and they stay live until a safepoint.
        unsafe { Gc::adopt(*(self.raw.data() as *const Sexp).add(index)) }
    }

    /// The elements in order. The walk reads the length once, which is what lets a loop that
    /// also fills a result compile to one counter: a length reloaded for each element cannot
    /// be hoisted past the stores into the result.
    #[inline]
    pub fn iter<'a>(self, _cx: &'a Cx<'_>) -> impl ExactSizeIterator<Item = Gc<'a, T::Element>>
    where
        's: 'a,
    {
        // SAFETY: a standard vector of this kind stores `length` pointers to live objects of
        // the element kind. Neither the length nor an element of a visible object changes
        // without `&mut Cx`, which the borrow of the context rules out while the walk lives.
        let elements: &'a [Sexp] = unsafe { self.raw.slice() };
        // SAFETY: each element stays live until a safepoint, which also needs `&mut Cx`.
        elements
            .iter()
            .map(|&element| unsafe { Gc::adopt(element) })
    }
}

impl<'s> Local<'s, Chars> {
    /// The string's bytes. They borrow the context although the string is rooted, because
    /// native code can write into a string's bytes in place.
    #[inline]
    pub fn bytes<'a>(self, _cx: &'a Cx<'_>) -> &'a [u8]
    where
        's: 'a,
    {
        // SAFETY: a live `CHARSXP` holds `length` bytes, it is rooted for `'s`, and nothing
        // runs native code while `_cx` is borrowed.
        unsafe { self.raw.bytes() }
    }
}

/// A pointer kept in a structure that a root source marks, such as an interpreter frame. It
/// reads as a [`Gc`] for as long as the context is borrowed, and it is neither `Copy` nor
/// `Clone`, so it cannot leave the structure that keeps its object alive.
#[repr(transparent)]
pub struct Held<T: Kind = Value> {
    raw: Sexp,
    kind: PhantomData<T>,
}

impl<T: Kind> Held<T> {
    /// # Safety
    ///
    /// `raw` is a live object that `T` admits, and the `Held` is stored where a root source
    /// marks it before the next safepoint.
    #[inline]
    pub unsafe fn adopt(raw: Sexp) -> Held<T> {
        Held {
            raw,
            kind: PhantomData,
        }
    }

    /// The object, for as long as the context is borrowed: the structure that holds it is
    /// marked at every collection.
    #[inline]
    pub fn get<'a>(&self, _cx: &'a Cx<'_>) -> Gc<'a, T> {
        Gc {
            raw: self.raw,
            borrow: PhantomData,
            kind: PhantomData,
        }
    }

    #[inline]
    pub fn raw(&self) -> Sexp {
        self.raw
    }
}

impl Held<Value> {
    /// `NULL`, which lives as long as the heap, so it needs no root source.
    #[inline]
    pub fn null(cx: &Cx<'_>) -> Held<Value> {
        // SAFETY: the context's heap outlives every borrow of it.
        let raw = unsafe { (*cx.heap.as_ptr()).nil() };
        Held {
            raw,
            kind: PhantomData,
        }
    }
}

/// A new object nothing else can see. It is the only pointer to its object until `finish`,
/// which is why filling it needs no ownership check.
pub struct Fresh<'s, T: Vector> {
    raw: Sexp,
    scope: Brand<'s>,
    kind: PhantomData<T>,
}

impl<'s, T: Vector> Fresh<'s, T> {
    /// A new object some other code allocated, such as a copy.
    ///
    /// # Safety
    ///
    /// `raw` is a standard vector of type `T::TYPE`, it is rooted until `'s` ends, and no other
    /// pointer to it exists.
    #[inline]
    pub unsafe fn adopt(raw: Sexp) -> Fresh<'s, T> {
        debug_assert!(admits::<T>(raw), "a pointer of the wrong kind");
        Fresh {
            raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        // SAFETY: a standard vector keeps its length in its header.
        unsafe { self.raw.length() as usize }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The raw pointer, for code that calls the raw API.
    #[inline]
    pub fn raw(&self) -> Sexp {
        self.raw
    }

    /// The object as a value other code may see. It was rooted when it was allocated.
    #[inline]
    pub fn finish(self) -> Local<'s, T> {
        Local {
            raw: self.raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }

    /// The object as one its holder may keep writing after other code has read it.
    #[inline]
    pub fn owned(self) -> Owned<'s, T> {
        Owned {
            raw: self.raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }
}

impl<T: Atomic> Fresh<'_, T> {
    #[inline]
    pub fn as_slice(&self) -> &[T::Element] {
        // SAFETY: the vector stores `length` initialized elements, and only `self` reaches it.
        unsafe { self.raw.slice() }
    }

    /// The elements, to fill. It needs no context, because the object holds no pointers and a
    /// collection in between leaves it alone.
    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [T::Element] {
        // SAFETY: as for `as_slice`, and `&mut self` makes this the only borrow.
        unsafe { self.raw.slice_mut() }
    }
}

impl<T: Elements> Fresh<'_, T> {
    /// One element: the one stored last at `index`, or the filler the allocation wrote there.
    #[inline]
    pub fn get<'a>(&self, _cx: &'a Cx<'_>, index: usize) -> Gc<'a, T::Element> {
        assert!(index < self.len(), "element index out of bounds");
        // SAFETY: the index is in bounds, and a new vector of pointers holds live objects of
        // the element kind from its allocation on, which stay live until a safepoint.
        unsafe { Gc::adopt(*(self.raw.data() as *const Sexp).add(index)) }
    }

    /// Stores one element. A collection between two stores can promote the object, so each
    /// store runs the write barrier. It is inlined as [`Stores::set`] is, so a builder's
    /// per-element store costs no call.
    #[inline(always)]
    pub fn set(&mut self, cx: &Cx<'_>, index: usize, value: impl Pointer<T::Element>) {
        assert!(index < self.len(), "element index out of bounds");
        // SAFETY: the heap is live, the index is in bounds, the vector is a standard one, and
        // the value is a live object of the element kind. A store frees nothing.
        unsafe { (*cx.heap.as_ptr()).set_element(self.raw, index, value.raw()) }
    }
}

/// A new vector whose elements are still to be written, from [`Cx::alloc_unfilled`]. It holds
/// no borrow of the context, so the elements may come from slices the context lends after the
/// allocation, and its one fill writes them in a single pass.
pub struct Unfilled<'s, T: Vector> {
    raw: Sexp,
    scope: Brand<'s>,
    kind: PhantomData<T>,
}

impl<'s, T: Atomic> Unfilled<'s, T> {
    /// The vector with `elements` in order, and zeros after them when they run out.
    #[inline(always)]
    pub fn fill(self, elements: impl Iterator<Item = T::Element>) -> Fresh<'s, T> {
        // SAFETY: the vector is a standard one of `T` that only `self` reaches, with room for
        // `length` elements, and any bit pattern written as `MaybeUninit` is a valid slot.
        let slots = unsafe {
            std::slice::from_raw_parts_mut(
                self.raw.data() as *mut MaybeUninit<T::Element>,
                self.raw.length() as usize,
            )
        };
        // The slots lead the zip, so a slice-backed `elements` takes the zip's indexed path,
        // which vectorizes, rather than a loop that tests both iterators' ends per element.
        let mut written = 0;
        for (slot, element) in slots.iter_mut().zip(elements) {
            slot.write(element);
            written += 1;
        }
        let rest = &mut slots[written..];
        // SAFETY: zero bytes are a valid number of every atomic element type.
        unsafe { std::ptr::write_bytes(rest.as_mut_ptr(), 0, rest.len()) };
        Fresh {
            raw: self.raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }
}

impl<'s, T: Atomic> Unfilled<'s, T> {
    /// The vector after `write` has written its slots, which are not zeroed first.
    ///
    /// # Safety
    ///
    /// `write` initializes every slot of the slice it receives.
    #[inline(always)]
    pub unsafe fn fill_slots(
        self,
        write: impl FnOnce(&mut [MaybeUninit<T::Element>]),
    ) -> Fresh<'s, T> {
        // SAFETY: as in `fill`, and the caller initializes every slot.
        let slots = unsafe {
            std::slice::from_raw_parts_mut(
                self.raw.data() as *mut MaybeUninit<T::Element>,
                self.raw.length() as usize,
            )
        };
        write(slots);
        Fresh {
            raw: self.raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }
}

impl<'s, T: Elements> Unfilled<'s, T> {
    /// The vector with `elements` in order, and the type's fill (`NULL` or the empty string)
    /// after them. The slots are written directly and counted as references once afterwards,
    /// which costs a list or string vector one pass instead of a barrier per element.
    #[inline(always)]
    pub fn fill_elements<'a>(
        self,
        cx: &'a Cx<'_>,
        elements: impl Iterator<Item = Gc<'a, T::Element>>,
    ) -> Fresh<'s, T> {
        // SAFETY: the vector is a standard one of `T` that only `self` reaches, so no slice of
        // it is alive, and each element is a live object of the element kind. Every slot held
        // the uncounted fill `alloc_vector` writes, which `count_written_elements` requires.
        unsafe {
            for (slot, element) in self.raw.slice_mut::<Sexp>().iter_mut().zip(elements) {
                *slot = element.raw();
            }
            (*cx.heap.as_ptr()).count_written_elements(self.raw);
        }
        Fresh {
            raw: self.raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }

    /// The vector after `write` has moved elements of `source` into its slots, which hold the
    /// type's fill until written. `write` sees both vectors as slices of [`Item`]s it can copy
    /// but not read, so a kernel that only moves elements (a permutation, a recycling
    /// placement) runs on them as on numbers, and the slots are counted as references once.
    #[inline(always)]
    pub fn fill_from(
        self,
        cx: &Cx<'_>,
        source: Local<'_, T>,
        write: impl for<'call> FnOnce(&mut [Item<'call>], &[Item<'call>]),
    ) -> Fresh<'s, T> {
        // SAFETY: the vector is a standard one of `T` that only `self` reaches, so it is not
        // `source` and no slice of it is alive. `source` is a rooted standard vector of `T`,
        // whose slots hold live elements of the element kind, and `Item` is a transparent
        // `Sexp` branded with this call alone. The context is borrowed, so nothing collects while `write` runs, and every
        // slot afterwards holds such an element or the uncounted fill `alloc_vector` wrote,
        // which `count_written_elements` requires.
        unsafe {
            let target = self.raw.slice_mut::<Sexp>();
            let source = source.raw.slice::<Sexp>();
            write(
                std::slice::from_raw_parts_mut(
                    target.as_mut_ptr().cast::<Item<'_>>(),
                    target.len(),
                ),
                std::slice::from_raw_parts(source.as_ptr().cast::<Item<'_>>(), source.len()),
            );
            (*cx.heap.as_ptr()).count_written_elements(self.raw);
        }
        Fresh {
            raw: self.raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }
}

/// An element of a list or character vector on its way from one vector's slot to another's,
/// in [`Unfilled::fill_from`]. It can be copied but not read, and its invariant lifetime is the
/// one call that hands it out, so an item cannot be kept past it or written by a later call.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Item<'call>(Sexp, Brand<'call>);

/// Exclusive access to an existing object. It holds the context, so no R code runs, nothing
/// allocates and no slice taken earlier is alive while the object is written.
pub struct Write<'a, 's, T: Vector> {
    cx: &'a mut Cx<'s>,
    raw: Sexp,
    kind: PhantomData<T>,
}

impl<T: Vector> Write<'_, '_, T> {
    #[inline]
    pub fn len(&self) -> usize {
        // SAFETY: a standard vector keeps its length in its header.
        unsafe { self.raw.length() as usize }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T: Atomic> Write<'_, '_, T> {
    /// The elements to write, and the reader for every other object.
    #[inline]
    pub fn split(&mut self) -> (&mut [T::Element], Reader<'_>) {
        (
            // SAFETY: the object is the caller's alone (the `Owned` it came from), and the reader
            // refuses to hand out its storage a second time.
            unsafe { self.raw.slice_mut() },
            Reader {
                target: self.raw,
                borrow: PhantomData,
            },
        )
    }
}

impl<T: Elements> Write<'_, '_, T> {
    /// The element stores, and the reader for every object including this one.
    #[inline]
    pub fn split_elements(&mut self) -> (Stores<'_, T>, Reader<'_>) {
        (
            Stores {
                heap: self.cx.heap,
                raw: self.raw,
                borrow: PhantomData,
                kind: PhantomData,
            },
            Reader {
                target: self.raw,
                borrow: PhantomData,
            },
        )
    }
}

/// The writing half of a [`Write`] to a list or string vector.
pub struct Stores<'r, T: Elements> {
    heap: NonNull<Heap>,
    raw: Sexp,
    borrow: PhantomData<&'r mut ()>,
    kind: PhantomData<T>,
}

impl<T: Elements> Stores<'_, T> {
    #[inline(always)]
    pub fn set(&mut self, index: usize, value: impl Pointer<T::Element>) {
        // SAFETY: a standard vector keeps its length in its header.
        assert!(
            index < unsafe { self.raw.length() as usize },
            "element index out of bounds"
        );
        // SAFETY: as for `Fresh::set`.
        unsafe { (*self.heap.as_ptr()).set_element(self.raw, index, value.raw()) }
    }
}

/// Reads other objects while a [`Write`] is open.
pub struct Reader<'r> {
    target: Sexp,
    borrow: PhantomData<&'r ()>,
}

impl<'r> Reader<'r> {
    /// The elements of `source`, or `None` when `source` is the object being written. The
    /// caller then reads from the mutable slice it already holds.
    #[inline]
    pub fn slice<'s: 'r, T: Atomic>(&self, source: Local<'s, T>) -> Option<&'r [T::Element]> {
        // SAFETY: the source is rooted, nothing allocates while the write is open, and it is
        // not the object being written.
        (source.raw != self.target).then(|| unsafe { source.raw.slice() })
    }

    /// One element of `source`, which may be the object being written: a single load never
    /// overlaps a store.
    #[inline]
    pub fn element<'s: 'r, T: Elements>(
        &self,
        source: Local<'s, T>,
        index: usize,
    ) -> Gc<'r, T::Element> {
        assert!(index < source.len(), "element index out of bounds");
        // SAFETY: as for `Local::get`. Stores made meanwhile free nothing.
        unsafe { Gc::adopt(*(source.raw.data() as *const Sexp).add(index)) }
    }
}

/// An object the caller alone refers to, apart from the one place it is stored in, so changing
/// it where it is changes no other R value. A [`Fresh`] vector is one; an existing object
/// becomes one through [`Owned::assume`], after the test its holder defines (a reference count
/// of one and no uncounted holder). Code that updates a variable asks for its `Owned` value
/// once, copies when there is none, and writes only through the result.
#[repr(transparent)]
pub struct Owned<'s, T: Kind = Value> {
    raw: Sexp,
    scope: Brand<'s>,
    kind: PhantomData<T>,
}

impl<'s, T: Kind> Owned<'s, T> {
    /// # Safety
    ///
    /// Nothing else can observe `object`: no variable, register, handle or other object refers
    /// to it except the one place the caller is updating.
    #[inline]
    pub unsafe fn assume(object: Local<'s, T>) -> Owned<'s, T> {
        Owned {
            raw: object.raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }

    /// The object, to read.
    #[inline]
    pub fn get(&self) -> Local<'s, T> {
        Local {
            raw: self.raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }

    /// The object as the value its holder stores.
    #[inline]
    pub fn finish(self) -> Local<'s, T> {
        self.get()
    }

    /// The object as a value of any kind.
    #[inline]
    pub fn value(self) -> Owned<'s, Value> {
        Owned {
            raw: self.raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }

    /// The object as a standard vector of `U`, or itself when it is another type or an ALTREP
    /// vector, which has no element storage to write.
    #[inline]
    pub fn standard<U: Vector>(self) -> Result<Owned<'s, U>, Owned<'s, T>> {
        if admits::<U>(self.raw) {
            Ok(Owned {
                raw: self.raw,
                scope: PhantomData,
                kind: PhantomData,
            })
        } else {
            Err(self)
        }
    }

    /// The object as kind `U` while the borrow lasts, or `None` when it is not one. Code whose
    /// vector kind is known only at run time keeps one `Owned` value and narrows it per write.
    #[inline]
    pub fn narrow<U: Kind>(&mut self) -> Option<&mut Owned<'s, U>> {
        // SAFETY: `Owned` is `repr(transparent)` over the pointer and the kind is a marker, so
        // the two types have one layout, and `admits` checked the object's kind.
        admits::<U>(self.raw)
            .then(|| unsafe { &mut *std::ptr::from_mut(self).cast::<Owned<'s, U>>() })
    }
}

impl<'s, T: Vector> Owned<'s, T> {
    /// Whether the vector's storage holds `length` elements, so that it can grow to that
    /// length where it is.
    #[inline]
    pub fn has_room(&self, length: usize) -> bool {
        // SAFETY: the object is rooted, and the test reads its header.
        unsafe {
            self.raw.flags() & flag_bits::RESIZABLE != 0
                && !self.raw.is_altrep()
                && length as isize <= self.raw.capacity()
        }
    }

    /// Access to write the vector's elements where they are.
    #[inline]
    pub fn write<'a>(&'a mut self, cx: &'a mut Cx<'s>) -> Write<'a, 's, T> {
        Write {
            cx,
            raw: self.raw,
            kind: PhantomData,
        }
    }
}

/// A pointer to a live object of kind `T`, rooted or not. Only this module's pointer types
/// implement it, because whatever does is trusted to name a live object of that kind.
pub trait Pointer<T: Kind>: Copy + sealed::Sealed {
    fn raw(self) -> Sexp;
}

impl<T: Kind> sealed::Sealed for Gc<'_, T> {}

impl<T: Kind> sealed::Sealed for Local<'_, T> {}

impl<T: Kind> Pointer<T> for Gc<'_, T> {
    #[inline]
    fn raw(self) -> Sexp {
        self.raw
    }
}

impl<T: Kind> Pointer<T> for Local<'_, T> {
    #[inline]
    fn raw(self) -> Sexp {
        self.raw
    }
}

/// What a pointer's object is. A vector kind means a standard vector, with its length in the
/// header and its elements behind it. An ALTREP object is an [`Alt`] whatever R type it
/// reports, so no element access reaches an object without element storage.
pub trait Kind: sealed::Sealed + 'static {
    #[doc(hidden)]
    fn admits(kind: SexpType, altrep: bool) -> bool;
}

/// A kind whose objects [`Local::downcast`] can recognize: whether an object is one does not
/// depend on ALTREP. A [`Vector`] kind is not one, because an ALTREP vector of its type has no
/// element storage: its caller chooses between [`Local::standard`], which leaves ALTREP
/// vectors out, and expanding them (`interp::handles::dense`).
pub trait Exact: Kind {}

/// A kind whose objects are compared by identity. Every kind but [`Chars`] is one: the heap
/// interns a text once per encoding mark, so two strings with the same text can be two objects.
pub trait Identity: Kind {}

/// A standard vector.
pub trait Vector: Kind {
    const TYPE: SexpType;
}

/// A vector of plain data.
pub trait Atomic: Vector {
    type Element: Copy + 'static;
}

/// A vector of pointers.
pub trait Elements: Vector {
    type Element: Kind;
}

/// Any object.
pub struct Value;

/// An ALTREP object. Its elements and its length come from its class's methods, which are
/// native code, so reading them is a safepoint.
pub struct Alt;

impl sealed::Sealed for Value {}

impl Kind for Value {
    fn admits(_kind: SexpType, _altrep: bool) -> bool {
        true
    }
}

impl Identity for Value {}

impl sealed::Sealed for Alt {}

impl Identity for Alt {}

impl Kind for Alt {
    fn admits(_kind: SexpType, altrep: bool) -> bool {
        altrep
    }
}

macro_rules! kinds {
    ($($(#[$doc:meta])* $name:ident = $type:ident, |$altrep:ident| $standard:expr;)*) => {$(
        $(#[$doc])*
        pub struct $name;

        impl sealed::Sealed for $name {}

        impl Kind for $name {
            #[inline]
            fn admits(kind: SexpType, $altrep: bool) -> bool {
                kind == SexpType::$type && $standard
            }
        }

        impl Identity for $name {}
    )*};
}

impl Exact for Value {}
impl Exact for Alt {}
impl Exact for Chars {}
impl Exact for Symbol {}
impl Exact for Pairlist {}
impl Exact for Language {}
impl Exact for Closure {}
impl Exact for Bytecode {}
impl Exact for Environment {}
impl Exact for Promise {}
impl Exact for Binding {}

// Only a vector can be an ALTREP object (`Heap::alloc_altrep`), so the other kinds are told by
// their type alone, which a walk over an attribute list tests for every cell and tag.
kinds! {
    Logical = Logical, |altrep| !altrep;
    Integer = Integer, |altrep| !altrep;
    Real = Real, |altrep| !altrep;
    Complex = Complex, |altrep| !altrep;
    Raw = Raw, |altrep| !altrep;
    /// A vector of 64-bit integers.
    I64 = I64, |altrep| !altrep;
    /// A character vector.
    Str = String, |altrep| !altrep;
    List = List, |altrep| !altrep;
    Expression = Expression, |altrep| !altrep;
    Symbol = Symbol, |_altrep| true;
    Pairlist = Pairlist, |_altrep| true;
    Language = Language, |_altrep| true;
    Closure = Closure, |_altrep| true;
    /// A compiled body.
    Bytecode = Bytecode, |_altrep| true;
    Environment = Environment, |_altrep| true;
    Promise = Promise, |_altrep| true;
    /// A variable's binding cell in an environment's frame.
    Binding = Binding, |_altrep| true;
}

/// One string, as a character vector's element. It is not an [`Identity`] kind.
pub struct Chars;

impl sealed::Sealed for Chars {}

impl Kind for Chars {
    #[inline]
    fn admits(kind: SexpType, _altrep: bool) -> bool {
        kind == SexpType::Char
    }
}

macro_rules! vectors {
    ($($name:ident: $trait:ident<$element:ty>;)*) => {$(
        impl Vector for $name {
            const TYPE: SexpType = SexpType::$name;
        }

        impl $trait for $name {
            type Element = $element;
        }
    )*};
}

vectors! {
    Logical: Atomic<i32>;
    Integer: Atomic<i32>;
    Real: Atomic<f64>;
    Complex: Atomic<Rcomplex>;
    Raw: Atomic<u8>;
    I64: Atomic<i64>;
    List: Elements<Value>;
    Expression: Elements<Value>;
}

impl Vector for Str {
    const TYPE: SexpType = SexpType::String;
}

impl Elements for Str {
    type Element = Chars;
}

mod sealed {
    pub trait Sealed {}
}

/// Invariant in `'s`, so a pointer of one scope never passes for a pointer of another.
type Brand<'s> = PhantomData<fn(&'s ()) -> &'s ()>;

#[inline]
fn admits<T: Kind>(raw: Sexp) -> bool {
    // SAFETY: every caller holds a live object.
    unsafe { T::admits(raw.kind(), raw.is_altrep()) }
}
