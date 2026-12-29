//! Typed pointers and the context that make code above the heap safe Rust
//! (`docs/src/content/docs/development/design/memory-safety.md`).
//!
//! Compile-fail doc tests of what the borrow checker refuses live in `handle.md`.
#![doc = include_str!("handle.md")]
#![deny(unsafe_op_in_unsafe_fn)]

use {
    crate::{
        Formal, Heap, HeapResult, flag_bits,
        object::{Rcomplex, Sexp, SexpType, gp},
    },
    std::{
        marker::PhantomData,
        mem::{MaybeUninit, align_of, offset_of, size_of},
        ptr::NonNull,
    },
};

/// Invariant in `'s`, so a pointer of one scope never passes for another's.
type Brand<'s> = PhantomData<fn(&'s ()) -> &'s ()>;

/// Permission to use the heap under handle scope `'s`. Each method dereferences the heap for one
/// operation so native callbacks may construct a nested `Cx` without aliasing `&mut Heap`.
pub struct Cx<'s> {
    heap: NonNull<Heap>,
    scope: Brand<'s>,
}

macro_rules! cx_forwards {
    ($($(#[$doc:meta])* $name:ident(& $self_:ident $(, $arg:ident: $ty:ty)*) $(-> $ret:ty)? => $heap_fn:ident($($pass:expr),*);)*) => {$(
        $(#[$doc])*
        #[inline]
        pub fn $name(& $self_ $(, $arg: $ty)*) $(-> $ret)? {
            // SAFETY: the heap and argument handles are live; this call neither collects nor frees.
            unsafe { (*$self_.heap.as_ptr()).$heap_fn($($pass),*) }
        }
    )*};
}

impl<'s> Cx<'s> {
    /// # Safety
    /// `heap` outlives the context, only this thread uses it, no other `Cx` is active
    /// concurrently, and `'s` ends before handles below the current mark are released.
    pub unsafe fn enter(heap: NonNull<Heap>) -> Cx<'s> {
        Cx {
            heap,
            scope: PhantomData,
        }
    }

    #[inline(always)]
    fn child<'inner>(&self) -> Cx<'inner> {
        Cx {
            heap: self.heap,
            scope: PhantomData,
        }
    }

    /// Keeps `value` alive until this scope ends. Takes `&self` because pushing onto the handle
    /// stack frees nothing, so `value` may still borrow the context. Re-rooting a `Local` from an
    /// enclosing scope promotes it into this scope's result.
    #[inline]
    pub fn root<T: Kind>(&self, value: impl Pointer<T>) -> Local<'s, T> {
        let raw = value.raw();
        // SAFETY: pushing onto the handle stack frees nothing and aliases no `&Cx` borrow.
        unsafe { (*self.heap.as_ptr()).root(raw) };
        Local::new(raw)
    }

    /// The cell `environment`'s own frame holds for `symbol` as it stands. A slot frame answers
    /// for its cells alone ([`Heap::own_cell`]), so no variable moves.
    #[inline]
    pub fn own_binding<'a>(
        &'a self,
        environment: impl Pointer<Environment>,
        symbol: impl Pointer<Symbol>,
    ) -> Option<Gc<'a, Binding>> {
        // SAFETY: both objects are live and reading `own_cell` allocates nothing.
        let cell = unsafe { (*self.heap.as_ptr()).own_cell(environment.raw(), symbol.raw())? };
        Some(Gc::new(cell))
    }

    /// Collects if allocating `bytes` would pass the trigger, so the `_uncollected` calls of at
    /// most `bytes` that follow need no check of their own. Every object still used must be rooted.
    #[inline]
    pub fn reserve(&mut self, bytes: usize) {
        // SAFETY: `&mut self` ensures no unrooted `Gc` borrows this context across collection.
        unsafe { (*self.heap.as_ptr()).reserve(bytes, &[]) }
    }

    pub fn define(
        &mut self,
        environment: impl Pointer<Environment>,
        symbol: impl Pointer<Symbol>,
        value: impl Pointer<Value>,
    ) -> HeapResult<()> {
        // SAFETY: objects are live and `&mut self` covers a possible allocation.
        unsafe { (*self.heap.as_ptr()).define(environment.raw(), symbol.raw(), value.raw()) }
    }

    pub fn set_binding_value(
        &mut self,
        binding: impl Pointer<Binding>,
        value: impl Pointer<Value>,
    ) -> HeapResult<()> {
        // SAFETY: both objects are live and `&mut self` covers the write barrier.
        unsafe { (*self.heap.as_ptr()).set_binding_value(binding.raw(), value.raw()) }
    }

    cx_forwards! {
        slot_owner(&self, environment: impl Pointer<Environment>) -> Option<usize>
            => slot_owner(environment.raw());
        /// Stores `value` as the unforced `promise`'s value and drops its environment. Takes
        /// `&self` because it frees nothing: a zero-count object waits for the next collection.
        settle_promise(&self, promise: impl Pointer<Promise>, value: impl Pointer<Value>)
            => settle_promise(promise.raw(), value.raw());
        /// Releases what a returning slot frame's environment holds once nothing escapes through
        /// it. Frees nothing immediately, so the returned `value` stays valid.
        discard_frame(&self, environment: impl Pointer<Environment>, value: impl Pointer<Value>)
            => discard_frame(environment.raw(), value.raw());
        /// Stores `value` as the promise's value (`&self`: counts and runs the write barrier
        /// without freeing).
        set_promise_value(&self, promise: impl Pointer<Promise>, value: impl Pointer<Value>)
            => set_car(promise.raw(), value.raw());
        set_promise_code(&self, promise: impl Pointer<Promise>, code: impl Pointer<Value>)
            => set_cdr(promise.raw(), code.raw());
        set_promise_environment(&self, promise: impl Pointer<Promise>, environment: impl Pointer<Value>)
            => set_tag(promise.raw(), environment.raw());
        set_promise_compiled(&self, promise: impl Pointer<Promise>, compiled: impl Pointer<Value>)
            => set_attrib(promise.raw(), compiled.raw());
    }

    #[inline]
    fn new_frame_uncollected<'a>(
        &'a self,
        enclosure: impl Pointer<Environment>,
        bindings: usize,
        flags: u16,
    ) -> HeapResult<Gc<'a, Environment>> {
        // SAFETY: caller reserved space; allocation cannot collect, and `'a` ends before safepoint.
        unsafe {
            let env =
                (*self.heap.as_ptr()).alloc_environment_uncollected(enclosure.raw(), bindings)?;
            env.set_gp_bits(flags, true);
            Ok(Gc::new(env))
        }
    }

    /// Pending slot-frame environment made without a collection check after a covering
    /// [`Cx::reserve`]. Takes `&self` because an uncollected allocation frees and moves nothing.
    #[inline]
    pub fn new_pending_frame_uncollected<'a>(
        &'a self,
        enclosure: impl Pointer<Environment>,
    ) -> HeapResult<Gc<'a, Environment>> {
        self.new_frame_uncollected(
            enclosure,
            0,
            gp::FUNCTION_FRAME | gp::PENDING_FRAME | gp::COMPILED_FRAME,
        )
    }

    /// Function frame with room for `bindings` cells, made without a collection check after a
    /// covering [`Cx::reserve`].
    #[inline]
    pub fn new_function_frame_uncollected<'a>(
        &'a self,
        enclosure: impl Pointer<Environment>,
        bindings: usize,
    ) -> HeapResult<Gc<'a, Environment>> {
        self.new_frame_uncollected(enclosure, bindings, gp::FUNCTION_FRAME)
    }

    /// Unforced promise made without a collection check after a covering [`Cx::reserve`].
    #[inline]
    pub fn new_promise_uncollected<'a>(
        &'a self,
        code: impl Pointer<Value>,
        environment: impl Pointer<Environment>,
    ) -> HeapResult<Gc<'a, Promise>> {
        // SAFETY: caller reserved space; allocation cannot collect, and `'a` ends before safepoint.
        unsafe {
            let heap = &mut *self.heap.as_ptr();
            let unbound = heap.known.unbound;
            let promise = heap.alloc_triple_uncollected(
                SexpType::Promise,
                unbound,
                code.raw(),
                environment.raw(),
            )?;
            Ok(Gc::new(promise))
        }
    }

    /// Binds `bindings` into an empty function frame without a collection check and marks them as
    /// its formals, which listing puts last.
    pub fn define_formals_uncollected(
        &self,
        environment: impl Pointer<Environment>,
        bindings: &[LocalBinding<'_>],
    ) -> HeapResult<()> {
        // SAFETY: `LocalBinding` matches `Formal` in layout; caller reserved space.
        unsafe {
            let heap = &mut *self.heap.as_ptr();
            heap.define_formals_uncollected(environment.raw(), as_formals(bindings))?;
            heap.mark_frame_formals(environment.raw());
            Ok(())
        }
    }

    /// Binds `bindings` (none already bound in `environment`) without a collection check; caller
    /// has reserved room or inhibited collection.
    pub fn define_locals_uncollected(
        &self,
        environment: impl Pointer<Environment>,
        bindings: &[LocalBinding<'_>],
    ) -> HeapResult<()> {
        // SAFETY: `LocalBinding` matches `Formal` in layout; caller reserved space.
        unsafe {
            (*self.heap.as_ptr()).define_locals_uncollected(environment.raw(), as_formals(bindings))
        }
    }

    /// # Safety
    /// Caller must keep `names` alive for as long as `environment` stands for the slot frame.
    #[inline]
    pub unsafe fn set_slot_owner(
        &self,
        environment: impl Pointer<Environment>,
        owner: usize,
        names: Gc<'_>,
    ) {
        // SAFETY: heap and environment are live; caller keeps `names` alive.
        unsafe { (*self.heap.as_ptr()).set_slot_owner(environment.raw(), Some((owner, names.raw))) }
    }

    #[inline]
    pub fn release_slot_frame(&self, environment: impl Pointer<Environment>) {
        let environment = environment.raw();
        // An environment that stands for no slot frame keeps its count of removed bindings in the
        // same field, so leave it intact when no slot owner is recorded.
        // SAFETY: heap and environment are live and neither call allocates.
        unsafe {
            let heap = &mut *self.heap.as_ptr();
            if heap.slot_owner(environment).is_some() {
                heap.set_slot_owner(environment, None);
            }
            environment.set_gp_bits(gp::SLOT_FRAME, false);
        }
    }

    #[inline]
    pub fn expect_dispatch_variables<'a>(
        &self,
        environment: impl Pointer<Environment>,
        symbols: impl Iterator<Item = Gc<'a, Symbol>>,
    ) {
        // SAFETY: environment and symbols are live and recording allocates nothing.
        unsafe {
            (*self.heap.as_ptr())
                .expect_dispatch_variables(environment.raw(), symbols.map(|symbol| symbol.raw))
        }
    }

    #[inline]
    pub fn order_frame(
        &self,
        environment: impl Pointer<Environment>,
        rank: impl Fn(Gc<'_, Symbol>) -> Option<u32>,
        formals: u32,
    ) {
        // SAFETY: environment and its symbols are live and ordering allocates nothing.
        unsafe {
            (*self.heap.as_ptr()).order_frame(
                environment.raw(),
                |symbol| rank(Gc::new(symbol)),
                formals,
            )
        }
    }

    /// Returns what `read` finds without allocating, or falls back to `make`, which may allocate.
    /// Use [`Cx::read_or`] when the answer is optional.
    #[inline]
    pub fn read_or_make<'a, T: Kind, E>(
        &'a mut self,
        read: impl for<'r> FnOnce(&'r Cx<'s>) -> Option<Gc<'r, T>>,
        make: impl FnOnce(&'a mut Cx<'s>) -> Result<Gc<'a, T>, E>,
    ) -> Result<Gc<'a, T>, E> {
        let this: *mut Cx<'s> = self;
        // SAFETY: `read` accepts any lifetime `'r`, so when it returns `None` it keeps neither the
        // context nor any pointer. The two uses never overlap (NLL problem case 3).
        if let Some(answer) = read(unsafe { &*this }) {
            return Ok(answer);
        }
        // SAFETY: `read` returned `None`, so its shared borrow has ended.
        make(unsafe { &mut *this })
    }

    /// Returns what `read` finds without allocating, or falls back to `rest`, which may allocate.
    /// The returned [`Gc`] borrows the context so callers that return immediately need no root.
    #[inline]
    pub fn read_or<'a, T: Kind, E>(
        &'a mut self,
        read: impl for<'r> FnOnce(&'r Cx<'s>) -> Option<Gc<'r, T>>,
        rest: impl FnOnce(&'a mut Cx<'s>) -> Result<Option<Gc<'a, T>>, E>,
    ) -> Result<Option<Gc<'a, T>>, E> {
        let this: *mut Cx<'s> = self;
        // SAFETY: `read` accepts any lifetime `'r`, so when it returns `None` it keeps neither the
        // context nor any pointer. The two uses never overlap (NLL problem case 3).
        if let Some(answer) = read(unsafe { &*this }) {
            return Ok(Some(answer));
        }
        // SAFETY: `read` returned `None`, so its shared borrow has ended.
        rest(unsafe { &mut *this })
    }

    /// Roots the borrowed [`Gc`] returned by `read` in this scope so it survives later safepoints.
    #[inline]
    pub fn root_answer<T: Kind, E>(
        &mut self,
        read: impl for<'a> FnOnce(&'a mut Cx<'s>) -> Result<Gc<'a, T>, E>,
    ) -> Result<Local<'s, T>, E> {
        let raw = read(self)?.raw;
        // SAFETY: `raw` is live on return from `read` with no allocation since.
        unsafe { (*self.heap.as_ptr()).root(raw) };
        Ok(Local::new(raw))
    }

    /// Allocates a vector initialized with zeros, `NULL`s, or empty strings.
    #[inline]
    pub fn alloc<T: Vector>(&mut self, length: usize) -> HeapResult<Fresh<'s, T>> {
        // SAFETY: `&mut self` prevents live borrows; `T::TYPE` is a vector type, and a length
        // over `isize::MAX` wraps to a negative one, which the heap refuses.
        let raw = unsafe { (*self.heap.as_ptr()).alloc_vector_rooted(T::TYPE, length as isize)? };
        Ok(Fresh::new(raw))
    }

    /// Allocates a vector for a single initializing pass: atomic vectors skip zeroing.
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
                // SAFETY: elements are initialized by `Unfilled::fill` or `fill_slots` before any
                // read, which are the only ways out of `Unfilled`.
                unsafe { heap.alloc_vector_uninit(T::TYPE, length)? }
            }
            _ => {
                // Handle vectors are pre-filled with `NULL` or `""` because a collection may trace
                // them before the caller fills them.
                // SAFETY: `T::TYPE` is a vector type, and a length past `isize::MAX` wraps to a
                // negative one, which the heap refuses.
                unsafe { heap.alloc_vector_inline(T::TYPE, length as isize)? }
            }
        };
        heap.root(raw);
        Ok(Unfilled {
            raw,
            scope: PhantomData,
            kind: PhantomData,
        })
    }

    #[inline]
    pub fn scalar<T: Atomic>(&mut self, value: T::Element) -> HeapResult<Fresh<'s, T>> {
        // The heap's scalar slot covers the five R number types; an `I64` takes the general path.
        if T::TYPE == SexpType::I64 {
            return Ok(self.alloc_unfilled::<T>(1)?.fill(std::iter::once(value)));
        }
        const { assert!(size_of::<T::Element>() <= 16) };
        let mut payload = [0u64; 2];
        // SAFETY: plain data of at most 16 bytes copied into non-overlapping stack buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&raw const value).cast::<u8>(),
                payload.as_mut_ptr().cast::<u8>(),
                size_of::<T::Element>(),
            );
        }
        // SAFETY: the heap is live, and `&mut self` means no slice or unrooted value is alive.
        let heap = unsafe { &mut *self.heap.as_ptr() };
        // SAFETY: `T::TYPE` is one of the five R number types the scalar slot holds.
        let raw = unsafe { heap.alloc_scalar(T::TYPE, payload)? };
        heap.root(raw);
        Ok(Fresh::new(raw))
    }

    /// Runs `body` in a nested handle scope, releasing its roots on return and re-rooting the
    /// result in this scope.
    #[inline]
    pub fn scope<T: Kind, E: Reroot>(
        &mut self,
        body: impl for<'inner> FnOnce(&mut Cx<'inner>) -> Result<Local<'inner, T>, E>,
    ) -> Result<Local<'s, T>, E> {
        self.scope_enclosed(|inner, _| body(inner))
    }

    /// Like [`Cx::scope`], but passes an [`Enclosing`] witness so `body` can read handles from
    /// this scope.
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
        // SAFETY: the heap is live, and no allocation has run since `scope_reading` released the
        // inner handles, so `raw` is still live.
        let heap = unsafe { &mut *self.heap.as_ptr() };
        raw.map(|raw| {
            heap.root(raw);
            Local::new(raw)
        })
    }

    /// Nested scope brand without a handle mark: roots stay on the stack until this scope or the
    /// caller's own mark releases them (used by interpreter frames).
    #[inline(always)]
    pub fn branded<V>(
        &mut self,
        body: impl for<'inner> FnOnce(&mut Cx<'inner>, Enclosing<'s, 'inner>) -> V,
    ) -> V {
        let mut inner = self.child();
        body(&mut inner, Enclosing::new())
    }

    /// Nested handle scope that reads handles from this scope and returns plain data `V`. Because
    /// `'inner` is higher-ranked, no inner handle can escape in `V`.
    #[inline]
    pub fn scope_reading<V, E: Reroot>(
        &mut self,
        body: impl for<'inner> FnOnce(&mut Cx<'inner>, Enclosing<'s, 'inner>) -> Result<V, E>,
    ) -> Result<V, E> {
        // SAFETY: the heap is live.
        let mark = unsafe { (*self.heap.as_ptr()).handle_mark() };
        let mut inner = self.child();
        let result = body(&mut inner, Enclosing::new());
        // SAFETY: the heap is live, `inner` has ended, and every handle of `'inner` is gone
        // because `'inner` is higher-ranked; an error is re-rooted before anything can collect.
        let heap = unsafe { &mut *self.heap.as_ptr() };
        heap.release_handles(mark);
        if let Err(error) = &result {
            error.reroot(heap);
        }
        result
    }

    /// Runs `step` in a fresh nested scope per iteration, releasing each iteration's roots before
    /// the next and re-rooting only the carried value so long trampolines hold O(1) handles.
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
            // SAFETY: the heap is live, and `carried` is live: either `first`, rooted in `'s`, or
            // the previous iteration's `next`, released with no allocation since.
            let heap = unsafe { &mut *self.heap.as_ptr() };
            heap.root(carried);
            let mut inner = self.child();
            let result = step(&mut inner, Enclosing::new(), Local::new(carried));
            // SAFETY: the heap is live, `inner` has ended, and no handle of `'inner` outlives
            // `step` except its result, which is re-rooted before anything can collect.
            let heap = unsafe { &mut *self.heap.as_ptr() };
            heap.release_handles(mark);
            match result {
                Ok(Step::Next(next)) => carried = next.raw,
                Ok(Step::Done(value)) => {
                    heap.root(value.raw);
                    return Ok(Local::new(value.raw));
                }
                Err(error) => {
                    error.reroot(heap);
                    return Err(error);
                }
            }
        }
    }
}

pub enum Step<'s, T: Kind, U: Kind> {
    Next(Local<'s, T>),
    Done(Local<'s, U>),
}

/// Proof that scope `'s` encloses `'inner`, allowing handles of `'s` to pass into `'inner`.
#[derive(Clone, Copy)]
pub struct Enclosing<'s, 'inner> {
    enclosing: Brand<'s>,
    inner: Brand<'inner>,
}

impl<'s, 'inner> Enclosing<'s, 'inner> {
    #[inline(always)]
    fn new() -> Enclosing<'s, 'inner> {
        Enclosing {
            enclosing: PhantomData,
            inner: PhantomData,
        }
    }

    #[inline(always)]
    pub fn pass<T: Kind>(self, value: Local<'s, T>) -> Local<'inner, T> {
        Local::new(value.raw)
    }
}

/// # Safety
/// After `reroot`, every heap object reachable from `self` must be on the handle stack.
pub unsafe trait Reroot {
    fn reroot(&self, heap: &mut Heap);
}

// SAFETY: `HeapError` holds no heap handles.
unsafe impl Reroot for crate::HeapError {
    fn reroot(&self, _heap: &mut Heap) {}
}

macro_rules! impl_copy_handle {
    ($name:ident, $lt:lifetime, $marker:ident) => {
        impl<T: Kind> Clone for $name<'_, T> {
            fn clone(&self) -> Self {
                *self
            }
        }

        impl<T: Kind> Copy for $name<'_, T> {}

        impl<T: Kind> sealed::Sealed for $name<'_, T> {}

        impl<T: Kind> Pointer<T> for $name<'_, T> {
            #[inline]
            fn raw(self) -> Sexp {
                self.raw
            }
        }

        impl<$lt, T: Kind> $name<$lt, T> {
            #[inline(always)]
            fn new(raw: Sexp) -> Self {
                Self {
                    raw,
                    $marker: PhantomData,
                    kind: PhantomData,
                }
            }

            /// # Safety
            /// `raw` must be a live object admitted by `T` for the duration of `$lt`.
            #[inline]
            pub unsafe fn adopt(raw: Sexp) -> Self {
                Self::new(raw)
            }

            #[inline]
            pub fn raw(self) -> Sexp {
                self.raw
            }

            #[inline]
            pub fn value(self) -> $name<$lt, Value> {
                $name::new(self.raw)
            }

            #[inline]
            pub fn r_type(self) -> SexpType {
                // SAFETY: the handle guarantees its object is live.
                unsafe { self.raw.kind() }
            }

            /// Whether this is a primitive called with the values of its arguments.
            #[inline]
            pub fn takes_values(self) -> bool {
                // SAFETY: the handle guarantees its object is live.
                unsafe { self.raw.takes_values() }
            }

            /// Whether this is a primitive called with the expressions of its arguments.
            #[inline]
            pub fn takes_expressions(self) -> bool {
                // SAFETY: the handle guarantees its object is live.
                unsafe { self.raw.takes_expressions() }
            }

            /// Whether more than one object refers to this one. An element of a shared list is
            /// still reachable through that list's other owners even when this is false.
            #[inline]
            pub fn is_shared(self) -> bool {
                // SAFETY: the handle guarantees its object is live.
                unsafe { self.raw.refcount() > 1 }
            }

            /// Pointer identity. Excluded for [`Chars`] because one text can be interned as
            /// several objects with distinct encoding marks.
            #[inline]
            pub fn is<U: Identity>(self, other: impl Pointer<U>) -> bool
            where
                T: Identity,
            {
                self.raw == other.raw()
            }

            #[inline]
            pub fn downcast<U: Exact>(self) -> Option<$name<$lt, U>> {
                admits::<U>(self.raw).then_some($name::new(self.raw))
            }

            /// Narrows to a standard vector of `U`, returning `None` for ALTREP vectors (which
            /// have no element storage). Only paths that fall back to expanding ALTREP may treat
            /// `None` as "not a `U`".
            #[inline]
            pub fn standard<U: Vector>(self) -> Option<$name<$lt, U>> {
                admits::<U>(self.raw).then_some($name::new(self.raw))
            }
        }

        impl<$lt, T: Vector> $name<$lt, T> {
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
    };
}

macro_rules! impl_gc_fields {
    ($($kind:ty { $($name:ident => $raw_fn:ident $(as $ret_kind:ty)?;)* })*) => {$(
        impl<'a> Gc<'a, $kind> {$(
            #[inline]
            pub fn $name(self) -> Gc<'a $(, $ret_kind)?> {
                // SAFETY: the object is live for `'a` and keeps its field alive; every narrowed
                // return kind upholds the field invariant documented at the invocation site below.
                Gc::new(unsafe { self.raw.$raw_fn() })
            }
        )*}
    )*};
}

/// Unrooted pointer borrowing the context; ends at the next safepoint.
#[repr(transparent)]
pub struct Gc<'a, T: Kind = Value> {
    raw: Sexp,
    borrow: PhantomData<&'a ()>,
    kind: PhantomData<T>,
}

impl_copy_handle!(Gc, 'a, borrow);

impl<'a, T: Kind> Gc<'a, T> {
    #[inline]
    pub fn has_flag(self, bits: u16) -> bool {
        // SAFETY: the object is live for `'a`.
        unsafe { self.raw.has_gp(bits) }
    }
}

impl<'a, T: Atomic> Gc<'a, T> {
    #[inline]
    pub fn as_slice(self) -> &'a [T::Element] {
        // SAFETY: standard vector with `length` elements; context is borrowed shared.
        unsafe { self.raw.slice() }
    }
}

impl<'a, T: Elements> Gc<'a, T> {
    #[inline]
    pub fn elements(self) -> &'a [Gc<'a, T::Element>] {
        // SAFETY: `Gc` is `repr(transparent)` over `Sexp`; context is borrowed shared.
        unsafe {
            std::slice::from_raw_parts(self.raw.data() as *const Gc<'a, T::Element>, self.len())
        }
    }

    #[inline]
    pub fn get(self, index: usize) -> Gc<'a, T::Element> {
        // SAFETY: `self` is a live standard handle vector whose elements stay live for the borrow.
        unsafe { element_at(self.raw, self.len(), index) }
    }
}

impl_gc_fields! {
    Symbol {
        // SAFETY: a symbol's `car` is its print name, a `CHARSXP` that the symbol keeps alive.
        name => car as Chars;
        // SAFETY: a symbol's `tag` holds its internal function or `NULL`, and the builtin table
        // keeps every internal alive for as long as the heap lives.
        internal => tag;
    }
    Pairlist {
        head => car;
        tag => tag;
        rest => cdr;
    }
    Language {
        head => car;
        rest => cdr;
    }
    Promise {
        code => cdr;
        result => car;
        environment => tag;
        // The interpreter stores compiled promise code or a slot-frame argument reference in
        // `attrib`, which a promise otherwise never uses.
        compiled => attrib;
    }
    Closure {
        formals => car;
        body => cdr;
        // SAFETY: a closure's environment is always an environment.
        environment => tag as Environment;
    }
    Bytecode {
        constants => cdr;
    }
    Binding {
        content => cdr;
    }
}

impl<'a> Gc<'a, Chars> {
    #[inline]
    pub fn bytes(self) -> &'a [u8] {
        // SAFETY: `CHARSXP` is live for `'a`.
        unsafe { self.raw.bytes() }
    }

    #[inline]
    pub fn has_mark(self, bits: u16) -> bool {
        // SAFETY: object is live for `'a`.
        unsafe { self.raw.has_gp(bits) }
    }

    #[inline]
    pub fn is_valid_utf8(self) -> bool {
        // SAFETY: `CHARSXP` is live for `'a`.
        unsafe { self.raw.is_valid_utf8() }
    }
}

impl<'a> Gc<'a, Promise> {
    #[inline]
    pub fn set_flags(self, bits: u16, on: bool) {
        // SAFETY: promise is live for `'a`; forcing-state bits are not borrowed across writes.
        unsafe { self.raw.set_gp_bits(bits, on) }
    }
}

impl<'a> Gc<'a, Closure> {
    #[inline]
    pub fn clear_step(self) {
        // SAFETY: closure is live for `'a`; single-step bit is not borrowed across writes.
        unsafe { self.raw.set_gp_bits(gp::CLOSURE_STEP, false) }
    }
}

/// Variable binding passed to [`Cx::define_locals_uncollected`]; layout-compatible with [`Formal`].
#[derive(Clone, Copy)]
#[repr(C)]
pub struct LocalBinding<'a> {
    pub symbol: Gc<'a, Symbol>,
    pub value: Gc<'a>,
    pub missing: bool,
}

const _: () = {
    assert!(size_of::<LocalBinding<'static>>() == size_of::<Formal>());
    assert!(align_of::<LocalBinding<'static>>() == align_of::<Formal>());
    assert!(offset_of!(LocalBinding<'static>, symbol) == offset_of!(Formal, symbol));
    assert!(offset_of!(LocalBinding<'static>, value) == offset_of!(Formal, value));
    assert!(offset_of!(LocalBinding<'static>, missing) == offset_of!(Formal, missing));
};

impl<'a> Gc<'a, Environment> {
    #[inline]
    pub fn enclosure(self) -> Option<Gc<'a, Environment>> {
        // SAFETY: environment is live for `'a` and keeps its enclosure alive.
        unsafe {
            let enclosure = self.raw.enclosure();
            (enclosure.kind() == SexpType::Environment).then(|| Gc::new(enclosure))
        }
    }

    #[inline(always)]
    pub fn may_bind(self, symbol: impl Pointer<Symbol>) -> bool {
        // SAFETY: environment is live for `'a`.
        unsafe { (*self.raw.frame_ptr()).may_bind(symbol.raw()) }
    }

    #[inline]
    pub fn clear_compiled_frame(self) {
        // SAFETY: environment is live for `'a`; header bit is not borrowed across writes.
        unsafe { self.raw.set_gp_bits(gp::COMPILED_FRAME, false) }
    }
}

impl<'a> Gc<'a, Binding> {
    #[inline]
    pub fn is_active(self) -> bool {
        // SAFETY: cell is live for `'a`.
        unsafe { self.raw.has_gp(gp::ACTIVE_BINDING) }
    }

    #[inline]
    pub fn is_locked(self) -> bool {
        // SAFETY: cell is live for `'a`.
        unsafe { self.raw.has_gp(gp::BINDING_LOCKED) }
    }
}

/// Pointer rooted in handle scope `'s`.
#[repr(transparent)]
pub struct Local<'s, T: Kind = Value> {
    raw: Sexp,
    scope: Brand<'s>,
    kind: PhantomData<T>,
}

impl_copy_handle!(Local, 's, scope);

impl<'s, T: Kind> Local<'s, T> {
    /// # Safety
    /// Every element of `raw` is live, admitted by `T`, and rooted for `'s`.
    #[inline]
    pub unsafe fn adopt_slice<'a>(raw: &'a [Sexp]) -> &'a [Local<'s, T>] {
        // SAFETY: `Local` is `repr(transparent)` over `Sexp`.
        unsafe { &*(std::ptr::from_ref(raw) as *const [Local<'s, T>]) }
    }

    #[inline]
    pub fn references(self) -> Option<u16> {
        // SAFETY: object is rooted for `'s`.
        unsafe { self.raw.references() }
    }

    #[inline]
    pub fn read<'a>(self, _cx: &'a Cx<'_>) -> Gc<'a, T>
    where
        's: 'a,
    {
        Gc::new(self.raw)
    }

    #[inline]
    pub fn attributes<'a>(self, _cx: &'a Cx<'_>) -> Gc<'a, Value>
    where
        's: 'a,
    {
        // SAFETY: object is rooted and its attributes stay live until a safepoint.
        Gc::new(unsafe { self.raw.attrib() })
    }
}

impl<'s, T: Atomic> Local<'s, T> {
    #[inline]
    pub fn as_slice<'a>(self, _cx: &'a Cx<'_>) -> &'a [T::Element]
    where
        's: 'a,
    {
        // SAFETY: standard vector; writes need `&mut Cx`.
        unsafe { self.raw.slice() }
    }
}

impl<'s, T: Elements> Local<'s, T> {
    #[inline]
    pub fn get<'a>(self, _cx: &'a Cx<'_>, index: usize) -> Gc<'a, T::Element>
    where
        's: 'a,
    {
        // SAFETY: `self` is a live standard handle vector whose elements stay live for the borrow.
        unsafe { element_at(self.raw, self.len(), index) }
    }

    #[inline]
    pub fn iter<'a>(self, _cx: &'a Cx<'_>) -> impl ExactSizeIterator<Item = Gc<'a, T::Element>>
    where
        's: 'a,
    {
        // Reading the length once lets a loop that also fills a result compile to one counter: a
        // length reloaded per element cannot be hoisted past stores into the result.
        // SAFETY: a standard handle vector stores `length` pointers to live objects of
        // `T::Element`, and neither length nor elements change without `&mut Cx`.
        let elements: &'a [Sexp] = unsafe { self.raw.slice() };
        elements.iter().map(|&element| Gc::new(element))
    }
}

impl<'s> Local<'s, Chars> {
    #[inline]
    pub fn bytes<'a>(self, _cx: &'a Cx<'_>) -> &'a [u8]
    where
        's: 'a,
    {
        // SAFETY: `CHARSXP` is rooted and native code cannot run while `_cx` is borrowed.
        unsafe { self.raw.bytes() }
    }
}

/// Pointer kept in a structure that a root source marks; neither `Copy` nor `Clone`.
#[repr(transparent)]
pub struct Held<T: Kind = Value> {
    raw: Sexp,
    kind: PhantomData<T>,
}

impl<T: Kind> Held<T> {
    /// # Safety
    /// `raw` is live, admitted by `T`, and stored in a traced root source before the next safepoint.
    #[inline]
    pub unsafe fn adopt(raw: Sexp) -> Held<T> {
        Held {
            raw,
            kind: PhantomData,
        }
    }

    #[inline]
    pub fn get<'a>(&self, _cx: &'a Cx<'_>) -> Gc<'a, T> {
        Gc::new(self.raw)
    }

    #[inline]
    pub fn raw(&self) -> Sexp {
        self.raw
    }
}

impl Held<Value> {
    #[inline]
    pub fn null(cx: &Cx<'_>) -> Held<Value> {
        // SAFETY: `NULL` is immortal for the heap's lifetime.
        Held {
            raw: unsafe { (*cx.heap.as_ptr()).nil() },
            kind: PhantomData,
        }
    }
}

macro_rules! impl_ref_len {
    ($($name:ident < $($lt:lifetime),+ >),*) => {$(
        impl<T: Vector> $name<$($lt,)+ T> {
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
    )*};
}

/// Freshly allocated vector nothing else can observe yet, so filling it needs no ownership check.
pub struct Fresh<'s, T: Vector> {
    raw: Sexp,
    scope: Brand<'s>,
    kind: PhantomData<T>,
}

impl_ref_len!(Fresh<'_>, Write<'_, '_>);

impl<'s, T: Vector> Fresh<'s, T> {
    #[inline(always)]
    fn new(raw: Sexp) -> Fresh<'s, T> {
        Fresh {
            raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }

    /// # Safety
    /// `raw` is a rooted standard vector of `T::TYPE` with no other pointer to it.
    #[inline]
    pub unsafe fn adopt(raw: Sexp) -> Fresh<'s, T> {
        debug_assert!(admits::<T>(raw), "a pointer of the wrong kind");
        Fresh::new(raw)
    }

    #[inline]
    pub fn raw(&self) -> Sexp {
        self.raw
    }

    /// Exposes the vector as a shared handle in this scope.
    #[inline]
    pub fn finish(self) -> Local<'s, T> {
        Local::new(self.raw)
    }

    /// Keeps exclusive write ownership after other code may read the handle via [`Owned::get`].
    #[inline]
    pub fn owned(self) -> Owned<'s, T> {
        Owned::new(self.raw)
    }
}

impl<T: Atomic> Fresh<'_, T> {
    #[inline]
    pub fn as_slice(&self) -> &[T::Element] {
        // SAFETY: standard vector owned exclusively by `self`.
        unsafe { self.raw.slice() }
    }

    /// Mutable elements to fill; needs no context because atomic vectors hold no GC pointers.
    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [T::Element] {
        // SAFETY: standard vector owned exclusively by `&mut self`.
        unsafe { self.raw.slice_mut() }
    }
}

impl<T: Elements> Fresh<'_, T> {
    #[inline]
    pub fn get<'a>(&self, _cx: &'a Cx<'_>, index: usize) -> Gc<'a, T::Element> {
        // SAFETY: `self` is a live standard handle vector whose elements stay live for the borrow.
        unsafe { element_at(self.raw, self.len(), index) }
    }

    /// Stores one element. A collection between two stores can promote the object, so each store
    /// runs the write barrier.
    #[inline(always)]
    pub fn set(&mut self, cx: &Cx<'_>, index: usize, value: impl Pointer<T::Element>) {
        assert!(index < self.len(), "element index out of bounds");
        // SAFETY: the heap is live, index is in bounds, vector is standard, and value is live of
        // the element kind; a store frees nothing.
        unsafe { (*cx.heap.as_ptr()).set_element(self.raw, index, value.raw()) }
    }
}

/// Unfilled vector from [`Cx::alloc_unfilled`]. Holds no borrow of `Cx` so elements may come from
/// slices borrowed after allocation and be written in one pass.
pub struct Unfilled<'s, T: Vector> {
    raw: Sexp,
    scope: Brand<'s>,
    kind: PhantomData<T>,
}

impl<'s, T: Atomic> Unfilled<'s, T> {
    #[inline(always)]
    pub fn fill(self, elements: impl Iterator<Item = T::Element>) -> Fresh<'s, T> {
        // SAFETY: `self` exclusively owns the standard vector; tail is zeroed.
        let slots = unsafe { uninit_slots::<T::Element>(self.raw) };
        let mut written = 0;
        // The slots lead the zip, so a slice-backed `elements` takes the zip's indexed path, which
        // vectorizes, rather than a loop that tests both iterators' ends per element.
        for (slot, element) in slots.iter_mut().zip(elements) {
            slot.write(element);
            written += 1;
        }
        let rest = &mut slots[written..];
        // SAFETY: all-zero bytes are valid for every `Atomic::Element`.
        unsafe { std::ptr::write_bytes(rest.as_mut_ptr(), 0, rest.len()) };
        Fresh::new(self.raw)
    }

    /// # Safety
    /// `write` must initialize every slot of the slice it receives.
    #[inline(always)]
    pub unsafe fn fill_slots(
        self,
        write: impl FnOnce(&mut [MaybeUninit<T::Element>]),
    ) -> Fresh<'s, T> {
        // SAFETY: `self` exclusively owns the standard vector and caller initializes every slot.
        write(unsafe { uninit_slots::<T::Element>(self.raw) });
        Fresh::new(self.raw)
    }
}

impl<'s, T: Elements> Unfilled<'s, T> {
    /// Writes slots directly and counts references once afterwards, paying one pass instead of a
    /// write barrier per element.
    #[inline(always)]
    pub fn fill_elements<'a>(
        self,
        cx: &'a Cx<'_>,
        elements: impl Iterator<Item = Gc<'a, T::Element>>,
    ) -> Fresh<'s, T> {
        // SAFETY: exclusive standard vector pre-filled with the uncounted fill `alloc_vector`
        // wrote, which `count_written_elements` requires; every written element is live.
        unsafe {
            for (slot, element) in self.raw.slice_mut::<Sexp>().iter_mut().zip(elements) {
                *slot = element.raw();
            }
            (*cx.heap.as_ptr()).count_written_elements(self.raw);
        }
        Fresh::new(self.raw)
    }

    /// Lets `write` copy opaque [`Item`]s from `source` into `self` like plain data (for
    /// permutations or recycling), then counts references once afterwards.
    #[inline(always)]
    pub fn fill_from(
        self,
        cx: &Cx<'_>,
        source: Local<'_, T>,
        write: impl for<'call> FnOnce(&mut [Item<'call>], &[Item<'call>]),
    ) -> Fresh<'s, T> {
        // SAFETY: `self` is distinct from `source`, `Item` is transparent `Sexp`, and the context
        // is borrowed so no collection runs while `write` copies elements; every slot afterwards
        // holds a live element or the uncounted fill `alloc_vector` wrote, which
        // `count_written_elements` requires.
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
        Fresh::new(self.raw)
    }
}

/// Branded handle element copyable only within one [`Unfilled::fill_from`] call.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Item<'call>(Sexp, Brand<'call>);

/// Exclusive in-place write guard borrowing `&mut Cx`, preventing R calls, allocation, or live
/// slices while mutating.
pub struct Write<'a, 's, T: Vector> {
    cx: &'a mut Cx<'s>,
    raw: Sexp,
    kind: PhantomData<T>,
}

impl<T: Atomic> Write<'_, '_, T> {
    #[inline]
    pub fn split(&mut self) -> (&mut [T::Element], Reader<'_>) {
        (
            // SAFETY: exclusive `Owned` vector; `Reader` refuses to alias `target`.
            unsafe { self.raw.slice_mut() },
            Reader {
                target: self.raw,
                borrow: PhantomData,
            },
        )
    }
}

impl<T: Elements> Write<'_, '_, T> {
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
        // SAFETY: the heap is live, index is in bounds, the vector is a standard one, and value is
        // a live object of the element kind; a store frees nothing.
        unsafe { (*self.heap.as_ptr()).set_element(self.raw, index, value.raw()) }
    }
}

pub struct Reader<'r> {
    target: Sexp,
    borrow: PhantomData<&'r ()>,
}

impl<'r> Reader<'r> {
    /// Returns `None` when `source` is the vector being written, so the caller reads from its
    /// existing mutable slice instead of aliasing it.
    #[inline]
    pub fn slice<'s: 'r, T: Atomic>(&self, source: Local<'s, T>) -> Option<&'r [T::Element]> {
        // SAFETY: `source` is rooted, distinct from `target`, and no allocation runs during write.
        (source.raw != self.target).then(|| unsafe { source.raw.slice() })
    }

    /// Reads one element of `source`, which may be the vector being written because a single load
    /// never overlaps a store.
    #[inline]
    pub fn element<'s: 'r, T: Elements>(
        &self,
        source: Local<'s, T>,
        index: usize,
    ) -> Gc<'r, T::Element> {
        // SAFETY: `source` is rooted and stores cannot free elements during an active write.
        unsafe { element_at(source.raw, source.len(), index) }
    }
}

/// Unshared rooted object that may be mutated in place through [`Owned::write`]. Obtained from
/// [`Fresh::owned`] or [`Owned::assume`] after checking exclusive ownership.
#[repr(transparent)]
pub struct Owned<'s, T: Kind = Value> {
    raw: Sexp,
    scope: Brand<'s>,
    kind: PhantomData<T>,
}

impl<'s, T: Kind> Owned<'s, T> {
    #[inline(always)]
    fn new(raw: Sexp) -> Owned<'s, T> {
        Owned {
            raw,
            scope: PhantomData,
            kind: PhantomData,
        }
    }

    /// # Safety
    /// Nothing else may observe `object` except the single binding the caller is updating.
    #[inline]
    pub unsafe fn assume(object: Local<'s, T>) -> Owned<'s, T> {
        Owned::new(object.raw)
    }

    #[inline]
    pub fn get(&self) -> Local<'s, T> {
        Local::new(self.raw)
    }

    #[inline]
    pub fn finish(self) -> Local<'s, T> {
        self.get()
    }

    #[inline]
    pub fn value(self) -> Owned<'s, Value> {
        Owned::new(self.raw)
    }

    /// Narrows to a standard vector of `U`, returning `Err(self)` for other types or ALTREP.
    #[inline]
    pub fn standard<U: Vector>(self) -> Result<Owned<'s, U>, Owned<'s, T>> {
        if admits::<U>(self.raw) {
            Ok(Owned::new(self.raw))
        } else {
            Err(self)
        }
    }

    /// Temporarily narrows to kind `U` while borrowed, for callers whose vector kind is dynamic.
    #[inline]
    pub fn narrow<U: Kind>(&mut self) -> Option<&mut Owned<'s, U>> {
        // SAFETY: `Owned` is `repr(transparent)` over `Sexp` and `admits::<U>` checked the kind.
        admits::<U>(self.raw)
            .then(|| unsafe { &mut *std::ptr::from_mut(self).cast::<Owned<'s, U>>() })
    }
}

impl<'s, T: Vector> Owned<'s, T> {
    /// Whether this vector can grow in place to `length` elements without reallocating.
    #[inline]
    pub fn has_room(&self, length: usize) -> bool {
        // SAFETY: object is rooted.
        unsafe {
            self.raw.flags() & flag_bits::RESIZABLE != 0
                && !self.raw.is_altrep()
                && length as isize <= self.raw.capacity()
        }
    }

    #[inline]
    pub fn write<'a>(&'a mut self, cx: &'a mut Cx<'s>) -> Write<'a, 's, T> {
        Write {
            cx,
            raw: self.raw,
            kind: PhantomData,
        }
    }
}

/// Sealed trait for live handles of kind `T` (rooted or borrowing `Cx`).
pub trait Pointer<T: Kind>: Copy + sealed::Sealed {
    fn raw(self) -> Sexp;
}

/// Object kind marker. A [`Vector`] kind means a standard vector with element storage; ALTREP
/// objects are [`Alt`] regardless of R type so element access cannot reach non-standard storage.
pub trait Kind: sealed::Sealed + 'static {
    #[doc(hidden)]
    fn admits(kind: SexpType, altrep: bool) -> bool;
}

/// Kinds recognized by [`Local::downcast`] (excludes standard [`Vector`] kinds, which use `standard`).
pub trait Exact: Kind {}

/// Kinds comparable by pointer identity (excludes [`Chars`], which differs by encoding mark).
pub trait Identity: Kind {}

pub trait Vector: Kind {
    const TYPE: SexpType;
}

pub trait Atomic: Vector {
    type Element: Copy + 'static;
}

pub trait Elements: Vector {
    type Element: Kind;
}

macro_rules! define_kinds {
    ($($name:ident => |$kind:ident, $altrep:ident| $pred:expr $(, $($trait:ident),+)?;)*) => {$(
        pub struct $name;

        impl sealed::Sealed for $name {}

        impl Kind for $name {
            #[inline]
            fn admits($kind: SexpType, $altrep: bool) -> bool {
                $pred
            }
        }

        $($(impl $trait for $name {})+)?
    )*};
}

define_kinds! {
    Value => |_k, _a| true, Identity, Exact;
    Alt => |_k, a| a, Identity, Exact;
    Chars => |k, _a| k == SexpType::Char, Exact;
    Logical => |k, a| k == SexpType::Logical && !a, Identity;
    Integer => |k, a| k == SexpType::Integer && !a, Identity;
    Real => |k, a| k == SexpType::Real && !a, Identity;
    Complex => |k, a| k == SexpType::Complex && !a, Identity;
    Raw => |k, a| k == SexpType::Raw && !a, Identity;
    I64 => |k, a| k == SexpType::I64 && !a, Identity;
    Str => |k, a| k == SexpType::String && !a, Identity;
    List => |k, a| k == SexpType::List && !a, Identity;
    Expression => |k, a| k == SexpType::Expression && !a, Identity;
    // Only a vector can be an ALTREP object (`Heap::alloc_altrep`), so the other kinds are told by
    // their type alone.
    Symbol => |k, _a| k == SexpType::Symbol, Identity, Exact;
    Pairlist => |k, _a| k == SexpType::Pairlist, Identity, Exact;
    Language => |k, _a| k == SexpType::Language, Identity, Exact;
    Closure => |k, _a| k == SexpType::Closure, Identity, Exact;
    Bytecode => |k, _a| k == SexpType::Bytecode, Identity, Exact;
    Environment => |k, _a| k == SexpType::Environment, Identity, Exact;
    Promise => |k, _a| k == SexpType::Promise, Identity, Exact;
    Binding => |k, _a| k == SexpType::Binding, Identity, Exact;
}

macro_rules! impl_vectors {
    ($($name:ident = $sexp:ident: $trait:ident<$element:ty>;)*) => {$(
        impl Vector for $name {
            const TYPE: SexpType = SexpType::$sexp;
        }

        impl $trait for $name {
            type Element = $element;
        }
    )*};
}

impl_vectors! {
    Logical = Logical: Atomic<i32>;
    Integer = Integer: Atomic<i32>;
    Real = Real: Atomic<f64>;
    Complex = Complex: Atomic<Rcomplex>;
    Raw = Raw: Atomic<u8>;
    I64 = I64: Atomic<i64>;
    Str = String: Elements<Chars>;
    List = List: Elements<Value>;
    Expression = Expression: Elements<Value>;
}

mod sealed {
    pub trait Sealed {}
}

#[inline]
fn admits<T: Kind>(raw: Sexp) -> bool {
    // SAFETY: callers only pass live handles.
    unsafe { T::admits(raw.kind(), raw.is_altrep()) }
}

#[inline]
unsafe fn element_at<'a, E: Kind>(raw: Sexp, len: usize, index: usize) -> Gc<'a, E> {
    assert!(index < len, "element index out of bounds");
    // SAFETY: `index` is in bounds of a standard handle vector whose elements stay live for `'a`.
    Gc::new(unsafe { *(raw.data() as *const Sexp).add(index) })
}

#[inline(always)]
unsafe fn uninit_slots<'a, T>(raw: Sexp) -> &'a mut [MaybeUninit<T>] {
    // SAFETY: caller exclusively owns the standard vector of `length` elements.
    unsafe {
        std::slice::from_raw_parts_mut(raw.data() as *mut MaybeUninit<T>, raw.length() as usize)
    }
}

#[inline(always)]
unsafe fn as_formals<'a>(bindings: &'a [LocalBinding<'_>]) -> &'a [Formal] {
    // SAFETY: layout equality is asserted statically above.
    unsafe { std::slice::from_raw_parts(bindings.as_ptr().cast::<Formal>(), bindings.len()) }
}
