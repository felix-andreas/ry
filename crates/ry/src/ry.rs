pub mod check_cache;
pub mod cli;
pub mod command_line;
pub mod config;
pub mod console_link;
pub mod debug_adapter;
pub mod diagnostics;
pub mod executable;
mod installed;
pub mod load;
mod namespace;
pub mod position;
pub mod preflight;
pub mod repl_completer;
mod scope_oracle;
pub mod server;
pub mod stats;

pub use semantics::ANALYSIS_STACK_SIZE;

/// Runs `work` across one scoped thread per worker state, pulling indices from a shared counter
/// so uneven per-file cost balances across cores. Returning `None` stops that worker early.
pub(crate) fn in_parallel<S: Send, T: Send>(
    states: Vec<S>,
    count: usize,
    should_stop: &(impl Fn() -> bool + Sync),
    work: impl Fn(&S, usize) -> Option<T> + Sync,
) -> Vec<(usize, T)> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let handles: Vec<_> = states
            .into_iter()
            .map(|state| {
                let (next, work) = (&next, &work);
                std::thread::Builder::new()
                    .stack_size(ANALYSIS_STACK_SIZE)
                    .spawn_scoped(scope, move || {
                        let mut done = Vec::new();
                        while !should_stop() {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            if index >= count {
                                break;
                            }
                            let Some(result) = work(&state, index) else {
                                break;
                            };
                            done.push((index, result));
                        }
                        done
                    })
                    .expect("an analysis thread must spawn")
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            })
            .collect()
    })
}
