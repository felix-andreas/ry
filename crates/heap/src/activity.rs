//! Runtime activity word and event counters behind `ry run --profile-summary`.
//!
//! The R thread publishes one atomic word (`Activity` in the low byte, detail above) and updates
//! single-writer counters with relaxed load/store pairs (avoiding locked RMW overhead). Call fast
//! paths inspect `HOOKS` with one load: a summary never changes which path a call takes
//! ([`observers`] force the general path, while [`SUMMARY`] and [`SAMPLE_TICK`] only add
//! recording). The sampling thread sets [`SAMPLE_TICK`] and the R thread reads its own frames on
//! the next stack change rather than publishing frames per call.

use std::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering},
};

macro_rules! define_metric_enum {
    (
        pub enum $name:ident {
            $($variant:ident => ($key:literal, $desc:literal)),* $(,)?
        }
    ) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum $name {
            $($variant,)*
        }

        impl $name {
            pub const ALL: [$name; [$($name::$variant),*].len()] = [$($name::$variant),*];

            pub fn describe(self) -> &'static str {
                match self {
                    $($name::$variant => $desc,)*
                }
            }

            pub fn key(self) -> &'static str {
                match self {
                    $($name::$variant => $key,)*
                }
            }
        }
    };
}

// `Conditions` and `Introspection` are never published by the R thread: the summary reclassifies
// `Builtin` samples into them by builtin name.
define_metric_enum! {
    pub enum Activity {
        Other => ("other", "other (start-up, parsing, printing)"),
        Interpreter => ("interpreter", "tier 0 bytecode instructions"),
        Evaluator => ("evaluator", "AST evaluator (uncompiled code)"),
        CallSetup => ("call_setup", "closure call setup (matching, promises, frame)"),
        Lookup => ("lookup", "variable and function lookup (cache misses)"),
        Builtin => ("builtin", "builtins"),
        S3Dispatch => ("s3_dispatch", "S3 method lookup"),
        S4Dispatch => ("s4_dispatch", "S4 method selection"),
        Native => ("native", "native code (.Call, .External, .C)"),
        Conditions => ("conditions", "condition handling"),
        Introspection => ("introspection", "frame introspection (sys.call, parent.frame, ...)"),
        Collector => ("collector", "garbage collection"),
        JitCompile => ("jit_compile", "JIT compilation"),
        Compiled => ("compiled", "JIT-compiled code"),
        Profiler => ("profiler", "profile summary bookkeeping"),
    }
}

impl Activity {
    pub fn from_word(word: u32) -> Activity {
        Activity::ALL
            .get((word & 0xff) as usize)
            .copied()
            .unwrap_or(Activity::Other)
    }
}

define_metric_enum! {
    pub enum Counter {
        ClosureCalls => ("closure_calls", "closure calls"),
        NativeEntries => ("native_entries", "closure calls run natively, without a frame"),
        InlinedCalls => ("inlined_calls", "closure calls inlined into compiled code, without a frame"),
        BuiltinCalls => ("builtin_calls", "builtin calls (outside inline fast paths)"),
        PromisesCreated => ("promises_created", "promises created"),
        ArgumentReferences => ("argument_references", "arguments passed as references to a caller's slot"),
        PromisesForced => ("promises_forced", "promises forced"),
        FormalsMatchedByName => ("formals_matched_by_name", "calls matched by name or partially"),
        DotsCalls => ("dots_calls", "calls passing `...`"),
        S3Dispatches => ("s3_dispatches", "S3 dispatches"),
        S4Dispatches => ("s4_dispatches", "S4 dispatches"),
        NativeCalls => ("native_calls", "native calls"),
        ConditionsSignalled => ("conditions_signalled", "conditions signalled"),
        HandlersEstablished => ("handlers_established", "handlers established"),
        JitCompiles => ("jit_compiles", "JIT compilations"),
        JitRefusals => ("jit_refusals", "JIT compile attempts refused"),
        JitDeoptimizations => ("jit_deoptimizations", "JIT deoptimizations"),
        JitEntries => ("jit_entries", "entries into compiled code"),
        LookupMisses => ("lookup_misses", "lookups past the inline caches"),
        FrameEnvironments => ("frame_environments", "slot frames that made an environment to stand for them"),
        FramesReified => ("frames_reified", "slot frames that switched to reading their variables by name"),
        VariablesBoxed => ("variables_boxed", "variables moved from a slot into a binding cell"),
        FramesLifted => ("frames_lifted", "slot frames whose environment took every variable, to be listed or to outlive them"),
        PackageCalls => ("package_calls", "calls to closures of package namespaces"),
        PackageCallsDirect => ("package_calls_direct", "package calls that ran in slots, with no argument promise and no environment"),
        DoCallsInlined => ("do_calls_inlined", "do.call calls run without its body"),
    }
}

pub const BUILTIN_SLOTS: usize = 4096;
const LABEL_SLOTS: usize = 1024;
/// Interpreter sites come first (up to 64), then one slot per builtin.
const REASON_SLOTS: usize = 64 + BUILTIN_SLOTS;

/// Hook bitmask checked on call fast paths (`SUMMARY | SAMPLE_TICK` stay on fast paths; other
/// bits force the general call path). Atomic because timer threads set the two tick bits.
static HOOKS: AtomicU8 = AtomicU8::new(0);
pub const SUMMARY: u8 = 1;
/// Set by `Rprof`'s timer thread and cleared when the R thread samples (replaces GNU R's `SIGPROF`).
pub const PROFILE_TICK: u8 = 2;
pub const DEBUGGER: u8 = 4;
pub const MOVES: u8 = 8;
pub const NO_OBJECT_SYSTEMS: u8 = 16;
/// Set only with [`SUMMARY`] while boundary-call capture runs; forces closures and evaluators onto
/// their frame path.
pub const CAPTURE: u8 = 32;
/// Set by the summary's sampling thread on each queued sample; cleared by the R thread once filed.
pub const SAMPLE_TICK: u8 = 64;

static CURRENT: AtomicU32 = AtomicU32::new(0);
static COUNTERS: [AtomicU64; Counter::ALL.len()] =
    [const { AtomicU64::new(0) }; Counter::ALL.len()];
static BUILTINS: [AtomicU64; BUILTIN_SLOTS] = [const { AtomicU64::new(0) }; BUILTIN_SLOTS];
static LABELS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static ALLOCATED: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];
static ALLOCATION_PERIOD: AtomicU64 = AtomicU64::new(0);
static ALLOCATION_SITES: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn update_hook(bit: u8, on: bool, order: Ordering) {
    if on {
        HOOKS.fetch_or(bit, order);
    } else {
        HOOKS.fetch_and(!bit, order);
    }
}

#[inline(always)]
pub fn enabled() -> bool {
    hooks() & SUMMARY != 0
}

pub fn set_enabled(on: bool) {
    update_hook(SUMMARY, on, Ordering::Relaxed);
}

#[inline(always)]
pub fn hooks() -> u8 {
    HOOKS.load(Ordering::Relaxed)
}

#[inline(always)]
pub fn observers() -> u8 {
    hooks() & !(SUMMARY | SAMPLE_TICK)
}

#[inline(always)]
pub fn summary_only() -> bool {
    let hooks = hooks();
    hooks != 0 && hooks & !(SUMMARY | SAMPLE_TICK) == 0
}

#[inline(always)]
pub fn sample_ticked() -> bool {
    hooks() & SAMPLE_TICK != 0
}

#[inline(always)]
pub fn profile_ticked() -> bool {
    hooks() & PROFILE_TICK != 0
}

pub fn set_profile_tick(on: bool) {
    update_hook(PROFILE_TICK, on, Ordering::Relaxed);
}

/// Uses `SeqCst` so clearing `SAMPLE_TICK` orders against samples queued before it was set.
pub fn set_hook(bit: u8, on: bool) {
    update_hook(bit, on, Ordering::SeqCst);
}

#[inline(always)]
pub fn current() -> u32 {
    CURRENT.load(Ordering::Relaxed)
}

#[inline(always)]
pub fn publish(activity: Activity) {
    CURRENT.store(activity as u32, Ordering::Relaxed);
}

#[inline(always)]
pub fn restore(word: u32) {
    CURRENT.store(word, Ordering::Relaxed);
}

#[must_use]
pub struct Scope {
    previous: u32,
    active: bool,
}

/// A non-local exit skipping drop (a `longjmp` through native code) leaves `CURRENT` stale only
/// until the next hook overwrites it.
#[inline(always)]
pub fn enter(activity: Activity, detail: u32) -> Scope {
    if !enabled() {
        return Scope {
            previous: 0,
            active: false,
        };
    }
    let previous = CURRENT.load(Ordering::Relaxed);
    CURRENT.store(activity as u32 | (detail << 8), Ordering::Relaxed);
    Scope {
        previous,
        active: true,
    }
}

impl Drop for Scope {
    #[inline(always)]
    fn drop(&mut self) {
        if self.active {
            CURRENT.store(self.previous, Ordering::Relaxed);
        }
    }
}

#[inline(always)]
pub fn count(counter: Counter) {
    if enabled() {
        bump(&COUNTERS[counter as usize]);
    }
}

#[inline(always)]
pub fn record(counter: Counter) {
    bump(&COUNTERS[counter as usize]);
}

#[inline(always)]
pub fn count_by(counter: Counter, events: u64) {
    if enabled() {
        let slot = &COUNTERS[counter as usize];
        slot.store(slot.load(Ordering::Relaxed) + events, Ordering::Relaxed);
    }
}

#[inline(always)]
pub fn record_builtin(index: usize) {
    bump(&COUNTERS[Counter::BuiltinCalls as usize]);
    bump(&BUILTINS[index % BUILTIN_SLOTS]);
}

#[inline(always)]
pub fn publish_builtin(index: usize) -> u32 {
    let running = CURRENT.load(Ordering::Relaxed);
    CURRENT.store(
        Activity::Builtin as u32 | ((index as u32) << 8),
        Ordering::Relaxed,
    );
    running
}

#[inline(always)]
fn bump(counter: &AtomicU64) {
    counter.store(counter.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
}

macro_rules! define_table_counter {
    (reason $table:ident, $count_fn:ident, $read_fn:ident) => {
        static $table: [AtomicU64; REASON_SLOTS] = [const { AtomicU64::new(0) }; REASON_SLOTS];

        pub fn $count_fn(reason: u32) {
            if let Some(slot) = $table.get(reason as usize) {
                bump(slot);
            }
        }

        pub fn $read_fn() -> Vec<(u32, u64)> {
            $table
                .iter()
                .enumerate()
                .filter_map(|(reason, slot)| {
                    let count = slot.load(Ordering::Relaxed);
                    (count > 0).then_some((reason as u32, count))
                })
                .collect()
        }
    };
    (label $table:ident, $count_fn:ident, $read_fn:ident) => {
        static $table: [AtomicU64; LABEL_SLOTS] = [const { AtomicU64::new(0) }; LABEL_SLOTS];

        pub fn $count_fn(id: u32) {
            if let Some(slot) = $table.get(id as usize) {
                bump(slot);
            }
        }

        pub fn $read_fn() -> Vec<(String, u64)> {
            by_label(&$table)
        }
    };
}

define_table_counter!(reason PACKAGE_FALLBACKS, count_package_fallback, package_fallbacks);
define_table_counter!(reason REIFICATIONS, count_reification, reifications);
define_table_counter!(label GENERAL_ASSIGNMENTS, count_general_assignment, general_assignments);
define_table_counter!(label JIT_REFUSALS, count_jit_refusal, jit_refusals);

fn by_label(slots: &[AtomicU64; LABEL_SLOTS]) -> Vec<(String, u64)> {
    let mut counts: Vec<(String, u64)> = slots
        .iter()
        .enumerate()
        .filter_map(|(id, slot)| {
            let count = slot.load(Ordering::Relaxed);
            (count > 0).then(|| {
                (
                    label_name(id as u32).unwrap_or_else(|| "?".to_owned()),
                    count,
                )
            })
        })
        .collect();
    counts.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    counts
}

pub fn counter(counter: Counter) -> u64 {
    COUNTERS[counter as usize].load(Ordering::Relaxed)
}

pub fn builtin_count(index: usize) -> u64 {
    BUILTINS
        .get(index)
        .map_or(0, |slot| slot.load(Ordering::Relaxed))
}

pub fn label(name: &str) -> u32 {
    let mut labels = lock_unpoisoned(&LABELS);
    if let Some(index) = labels.iter().position(|label| label == name) {
        return index as u32;
    }
    labels.push(name.to_owned());
    (labels.len() - 1) as u32
}

pub fn label_name(id: u32) -> Option<String> {
    lock_unpoisoned(&LABELS).get(id as usize).cloned()
}

pub fn set_allocation_period(period: u64) {
    ALLOCATION_PERIOD.store(period, Ordering::Relaxed);
}

#[inline(always)]
pub fn allocated(kind: u32) {
    if enabled() {
        count_allocation(kind);
    }
}

#[inline(never)]
fn count_allocation(kind: u32) {
    let counter = &ALLOCATED[kind as usize % ALLOCATED.len()];
    let count = counter.load(Ordering::Relaxed) + 1;
    counter.store(count, Ordering::Relaxed);
    let period = ALLOCATION_PERIOD.load(Ordering::Relaxed);
    if period != 0 && count.is_multiple_of(period) {
        sample_allocation_site(kind);
    }
}

#[cold]
#[inline(never)]
fn sample_allocation_site(kind: u32) {
    let trace = std::backtrace::Backtrace::force_capture().to_string();
    let frames: Vec<&str> = trace
        .lines()
        .filter_map(|line| {
            let (index, name) = line.trim_start().split_once(": ")?;
            index.parse::<u32>().ok()?;
            let skip = [
                "activity::",
                "backtrace",
                "Heap>::alloc",
                "Heap>::init_small",
                "heap::heap::Heap",
            ];
            (!skip.iter().any(|needle| name.contains(needle))).then_some(name)
        })
        .take(10)
        .collect();
    let key = format!("{kind}\t{}", frames.join(" < "));
    let mut sites = lock_unpoisoned(&ALLOCATION_SITES);
    match sites.iter_mut().find(|(site, _)| *site == key) {
        Some((_, count)) => *count += 1,
        None => sites.push((key, 1)),
    }
}

pub fn allocation_counts() -> [u64; 32] {
    std::array::from_fn(|kind| ALLOCATED[kind].load(Ordering::Relaxed))
}

pub fn allocation_sites() -> Vec<(String, u64)> {
    lock_unpoisoned(&ALLOCATION_SITES).clone()
}
