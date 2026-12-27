//! Bounded, cancellable process I/O; no shell and no unbounded Command::output buffers.
mod capture;
#[cfg(windows)]
mod job;
mod pipe;
mod stream;

pub use capture::spawn_suspended;
#[cfg(windows)]
pub use job::{attach_job_or_reap, ProcessTreeJob};
pub use capture::{
    join_with_deadline, run_to_completion, run_to_completion_reporting, run_with_timeout,
    run_with_timeout_cancel, run_with_timeout_cancel_limit, run_with_timeout_control_limit,
    CapturedOutput, SpawnFailure,
};
pub use stream::{run, run_with_idle_timeout, DEFAULT_IDLE_TIMEOUT};

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests;
