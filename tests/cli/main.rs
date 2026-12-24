//! What people and agents see of the `loadmaster` executable: each test runs it on a
//! machine of its own.

mod sandbox;

mod cancel;
mod check;
mod doctor;
mod errors;
mod guide;
mod held;
#[cfg(target_os = "macos")]
mod in_a_sandbox;
mod max_wait;
mod order;
mod outside;
mod recovery;
mod report;
mod run;
mod soak;
mod status;
mod stop;
mod tune;
