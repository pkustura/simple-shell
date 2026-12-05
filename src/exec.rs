//! Starting the processes of a pipeline.
//!
//! We still use `std::process::Command` like the original shell did, but
//! job control needs a few things done *inside the child*, after `fork`
//! and before `exec`. `CommandExt::pre_exec` lets us run a closure at
//! exactly that point. In it we:
//!
//! 1. Put the child into the job's process group (`setpgid`).
//! 2. If it's a foreground job, hand it the terminal (`tcsetpgrp`).
//! 3. Restore default signal handling (the shell ignores Ctrl-Z etc.).
//! 4. Apply redirections with `dup2`, in the order they were written.
//!
//! Steps 1 and 2 are also done by the parent. Whichever of parent and
//! child runs first wins, and the other call is a harmless no-op. Doing it
//! in both places avoids a race where the program starts reading the
//! terminal before the parent has made it the foreground job.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, Stdio};

use nix::unistd::{getpid, setpgid, tcsetpgrp, Pid};

use crate::parser::{Pipeline, Redirect, RedirectMode, RedirectTarget, SimpleCommand};
use crate::shell::err_log;
use crate::signals;

/// How a pipeline should be started.
pub struct SpawnOptions {
    /// Run in the foreground (gets the terminal) or in the background.
    pub foreground: bool,
    /// Whether job control is on (only when the shell is interactive).
    pub job_control: bool,
    /// The shell's terminal, used by the child to make itself foreground.
    pub tty: Option<RawFd>,
}

/// What was actually started. Some commands in a pipeline may have
/// failed to start (e.g. a typo), so `pids` can be shorter than the
/// pipeline.
pub struct Launched {
    pub pgid: Pid,
    pub pids: Vec<Pid>,
}

/// Start every command of a pipeline, connected with pipes and all in
/// one process group. Returns `None` if nothing could be started.
pub fn spawn_pipeline(pipeline: &Pipeline, options: &SpawnOptions) -> Option<Launched> {
    let mut pgid: Option<Pid> = None;
    let mut pids = Vec::new();
    // The read end of the pipe coming out of the previous command.
    let mut previous_stdout: Option<ChildStdout> = None;
    let last = pipeline.commands.len() - 1;

    for (i, command) in pipeline.commands.iter().enumerate() {
        let stdin = match previous_stdout.take() {
            Some(pipe) => Some(Stdio::from(pipe)),
            // The command before us failed to start; give this one an
            // empty input instead of letting it read the terminal.
            None if i > 0 => Some(Stdio::null()),
            None => None,
        };

        match spawn_command(command, stdin, i != last, pgid, options) {
            Ok(mut child) => {
                let pid = Pid::from_raw(child.id() as i32);
                let group = *pgid.get_or_insert(pid);
                if options.job_control {
                    // Same as in the child (see module docs). This can fail
                    // if the child already ran `exec`, which is fine.
                    let _ = setpgid(pid, group);
                }
                previous_stdout = child.stdout.take();
                pids.push(pid);
                // We don't keep `child`: dropping a `Child` doesn't kill or
                // wait for it. We track it by pid in the job table instead.
            }
            Err(message) => err_log(message),
        }
    }

    pgid.map(|pgid| Launched { pgid, pids })
}

/// Start one program, with optional piped stdin/stdout and redirections.
fn spawn_command(
    command: &SimpleCommand,
    stdin: Option<Stdio>,
    pipe_stdout: bool,
    pgid: Option<Pid>,
    options: &SpawnOptions,
) -> Result<Child, String> {
    let program = &command.argv[0];
    let mut cmd = Command::new(program);
    cmd.args(&command.argv[1..]);
    if let Some(stdin) = stdin {
        cmd.stdin(stdin);
    }
    if pipe_stdout {
        cmd.stdout(Stdio::piped());
    }

    // Open redirect files here in the parent, so errors can name the file.
    // `dups` lists (source fd, target fd) pairs for the child to `dup2`.
    // `open_files` keeps the files alive until after the fork.
    let mut dups: Vec<(RawFd, RawFd)> = Vec::new();
    let mut open_files: Vec<File> = Vec::new();
    for redirect in &command.redirects {
        match &redirect.target {
            RedirectTarget::File(path) => {
                let file = open_redirect(redirect, path).map_err(|e| format!("{}: {}", path, e))?;
                dups.push((file.as_raw_fd(), redirect.fd));
                open_files.push(file);
            }
            RedirectTarget::Fd(source) => dups.push((*source, redirect.fd)),
        }
    }

    // Copy plain values into the closure (it must own everything it uses).
    let job_control = options.job_control;
    let foreground = options.foreground;
    let tty = options.tty;
    let pgid = pgid.map(|p| p.as_raw()).unwrap_or(0);

    // Safety: the closure runs in the forked child, where only
    // async-signal-safe functions may be called. Everything below is a
    // thin wrapper over a system call and does not allocate.
    unsafe {
        cmd.pre_exec(move || {
            if job_control {
                let me = getpid();
                // pgid 0 means "start a new group named after me".
                let group = if pgid == 0 { me } else { Pid::from_raw(pgid) };
                let _ = setpgid(me, group);
                if let (true, Some(tty)) = (foreground, tty) {
                    let _ = tcsetpgrp(BorrowedFd::borrow_raw(tty), group);
                }
                signals::reset_for_child();
            }
            for &(source, target) in &dups {
                if source == target {
                    // `dup2` would do nothing, but the fd may be marked
                    // close-on-exec. Clear that so it survives `exec`.
                    if libc::fcntl(target, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else if libc::dup2(source, target) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }

    let result = cmd.spawn().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => format!("{}: command not found", program),
        _ => format!("{}: {}", program, e),
    });
    // `open_files` is dropped here: the parent closes its copies, and the
    // child keeps the ones it `dup2`'d onto 0/1/2.
    drop(open_files);
    result
}

fn open_redirect(redirect: &Redirect, path: &str) -> io::Result<File> {
    match redirect.mode {
        RedirectMode::Read => File::open(path),
        RedirectMode::Write => File::create(path),
        RedirectMode::Append => OpenOptions::new().append(true).create(true).open(path),
    }
}
