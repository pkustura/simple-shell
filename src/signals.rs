//! Signal setup for the shell itself and for the programs it starts.
//!
//! The key idea: when you press Ctrl-C or Ctrl-Z, the *terminal* sends
//! SIGINT / SIGTSTP to whichever process group is in the foreground.
//! While a command runs, that's the command's group, so the shell never
//! sees those signals. While the shell sits at its prompt, the shell is
//! the foreground group, so it has to decide what Ctrl-C and Ctrl-Z do
//! to *it*:
//!
//! - Ctrl-C (SIGINT): throw away the half-typed line and show a new prompt.
//! - Ctrl-Z (SIGTSTP), Ctrl-\ (SIGQUIT): ignored; stopping the shell
//!   itself would leave you with no way to type.
//! - SIGTTOU / SIGTTIN: ignored. The kernel sends these when a background
//!   process touches the terminal. The shell needs to call `tcsetpgrp`
//!   while it might not be in the foreground, so it must not be stopped
//!   by them.

use std::sync::atomic::{AtomicBool, Ordering};

use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};

/// Set by the SIGINT handler, checked by the line reader.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// The signals the shell ignores while job control is on.
const IGNORED: [Signal; 4] = [
    Signal::SIGTSTP,
    Signal::SIGQUIT,
    Signal::SIGTTIN,
    Signal::SIGTTOU,
];

/// Signals whose disposition children must get back to default before
/// running a program (ignored signals stay ignored across `exec`).
const RESET_IN_CHILD: [Signal; 6] = [
    Signal::SIGINT,
    Signal::SIGTSTP,
    Signal::SIGQUIT,
    Signal::SIGTTIN,
    Signal::SIGTTOU,
    Signal::SIGCHLD,
];

/// A signal handler may only do very limited things (no allocating, no
/// printing), so this one just flips a flag.
extern "C" fn on_sigint(_signal: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Install the shell's own signal behavior. Call once at startup, only
/// when the shell is interactive.
pub fn install_shell_handlers() {
    let ignore = SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty());
    // No SA_RESTART: we *want* a blocked `read` to be interrupted by
    // Ctrl-C so the line reader can notice and give up on the line.
    let interrupt = SigAction::new(
        SigHandler::Handler(on_sigint),
        SaFlags::empty(),
        SigSet::empty(),
    );

    // Safety: we install a handler that only touches an atomic, and
    // `SigIgn`, both of which are fine for any signal.
    unsafe {
        for sig in IGNORED {
            let _ = sigaction(sig, &ignore);
        }
        let _ = sigaction(Signal::SIGINT, &interrupt);
    }
}

/// Restore default signal behavior. Runs in the child between `fork` and
/// `exec`, so a program like `sleep` can be interrupted and stopped
/// normally even though the shell ignores those signals.
///
/// Only async-signal-safe calls are allowed here (no allocation).
pub fn reset_for_child() {
    let default = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
    // Safety: restoring the default disposition is always allowed.
    unsafe {
        for sig in RESET_IN_CHILD {
            let _ = sigaction(sig, &default);
        }
    }
}

/// Returns true (once) if Ctrl-C was pressed since the last call.
pub fn take_interrupt() -> bool {
    INTERRUPTED.swap(false, Ordering::SeqCst)
}
