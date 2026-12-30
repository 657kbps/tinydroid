//! Multiple devices may run on the same computer (use separate --data folders and ports when running concurrently).
use crate::{os, Opt};
use tinydroid_core::machine::Machine;

/// With this code a process ends when --program is misused.
pub const TAKEN: i32 = 3;

/// Before anything is read or written: allow multiple instances; only verify --program callers.
pub fn claim(o: &mut Opt, _turn: bool) {
    // a program of an app must be started by the device itself
    if o.program {
        if !os::one::child() {
            eprintln!("--program: no app has started this");
            std::process::exit(TAKEN);
        }
    }
}

/// No machine-wide single-instance lock is enforced.
pub fn look(_m: &mut Machine) {}
