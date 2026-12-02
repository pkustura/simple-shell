//! The shell itself: reading lines, running builtins, and moving jobs
//! between the foreground and background.

use std::env;
use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::mem::ManuallyDrop;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use home::home_dir;
use nix::errno::Errno;
use nix::sys::signal::{killpg, Signal};
use nix::sys::termios::{tcgetattr, tcsetattr, SetArg, Termios};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::{getpgrp, getpid, setpgid, tcgetpgrp, tcsetpgrp, Pid};
use owo_colors::OwoColorize;

use crate::exec::{self, SpawnOptions};
use crate::jobs::{describe_signal, Job, JobTable, ProcessState};
use crate::parser::{self, Pipeline};
use crate::signals;

pub struct Shell {
    /// Job control is only possible when we're attached to a terminal.
    /// When input comes from a file or pipe, we just run commands.
    job_control: bool,
    /// Our own copy of the terminal's file descriptor. Children may have
    /// their stdin redirected, but this one always points at the terminal.
    tty: Option<OwnedFd>,
    /// The shell's own process group.
    pgid: Pid,
    /// Terminal settings to restore whenever the shell gets the terminal
    /// back (a program like `vim` changes them while it runs).
    tmodes: Option<Termios>,
    jobs: JobTable,
    /// Set when `exit` was refused because of stopped jobs; a second
    /// `exit` in a row really exits.
    exit_warned: bool,
}

/// The result of trying to read one line of input.
enum Input {
    Line(String),
    /// Ctrl-C was pressed while typing.
    Interrupted,
    /// Ctrl-D on an empty line, or the end of a script.
    Eof,
}

impl Shell {
    pub fn new() -> Shell {
        let interactive = io::stdin().is_terminal();
        let mut shell = Shell {
            job_control: interactive,
            tty: None,
            pgid: getpgrp(),
            tmodes: None,
            jobs: JobTable::default(),
            exit_warned: false,
        };
        if interactive {
            shell.init_job_control();
        }
        shell
    }

    /// Take ownership of the terminal, following the steps from the GNU
    /// libc manual's "Initializing the Shell" section.
    fn init_job_control(&mut self) {
        let stdin = io::stdin();

        // If we were started in the background (`simple-shell &` from
        // another shell), wait until we're brought to the foreground.
        // SIGTTIN stops us until then.
        loop {
            match tcgetpgrp(stdin.as_fd()) {
                Ok(foreground) if foreground != getpgrp() => {
                    let _ = killpg(getpgrp(), Signal::SIGTTIN);
                }
                _ => break,
            }
        }

        signals::install_shell_handlers();

        // Put the shell in its own process group so that job control
        // signals meant for commands never hit the shell. This fails if
        // we're already a group/session leader, which is fine.
        let me = getpid();
        let _ = setpgid(me, me);
        self.pgid = getpgrp();

        match stdin.as_fd().try_clone_to_owned() {
            Ok(tty) => {
                let _ = tcsetpgrp(&tty, self.pgid);
                self.tmodes = tcgetattr(&tty).ok();
                self.tty = Some(tty);
            }
            Err(_) => self.job_control = false,
        }
    }

    /// The read-eval loop. Never returns; the shell exits via `exit`.
    pub fn run(&mut self) -> ! {
        loop {
            self.reap_jobs();
            self.report_jobs();
            if self.job_control {
                print_prompt();
            }
            match read_line() {
                Input::Line(line) => self.execute_line(&line),
                Input::Interrupted => println!(),
                Input::Eof => {
                    if self.job_control {
                        println!();
                    }
                    self.exit(0);
                }
            }
        }
    }

    pub fn execute_line(&mut self, line: &str) {
        let pipelines = match parser::parse(line) {
            Ok(pipelines) => pipelines,
            Err(e) => return err_log(e),
        };
        for pipeline in pipelines {
            self.execute_pipeline(&pipeline);
        }
    }

    fn execute_pipeline(&mut self, pipeline: &Pipeline) {
        // `exit` only counts as "the second exit in a row" if nothing
        // else ran in between.
        let exit_warned = std::mem::replace(&mut self.exit_warned, false);

        // Builtins run inside the shell (`cd` has to change *our*
        // directory). They're only recognized as a lone command, not as
        // part of a pipeline, and redirections are ignored for them.
        if let [command] = pipeline.commands.as_slice() {
            let args: Vec<&str> = command.argv.iter().map(String::as_str).collect();
            if self.run_builtin(&args, exit_warned) {
                return;
            }
        }

        let options = SpawnOptions {
            foreground: !pipeline.background,
            job_control: self.job_control,
            tty: self.tty.as_ref().map(|t| t.as_raw_fd()),
        };
        let Some(launched) = exec::spawn_pipeline(pipeline, &options) else {
            return;
        };
        let id = self
            .jobs
            .add(launched.pgid, launched.pids, pipeline.to_string());

        if pipeline.background {
            println!("[{}] {}", id, launched.pgid);
        } else {
            self.foreground(id, false);
        }
    }

    // ---------------------------------------------------------------
    // Builtins
    // ---------------------------------------------------------------

    /// Run `args` if it's a builtin. Returns false if it isn't one.
    fn run_builtin(&mut self, args: &[&str], exit_warned: bool) -> bool {
        match args {
            ["exit", rest @ ..] => {
                let code = match rest.first().map(|s| s.parse::<i32>()) {
                    None => 0,
                    Some(Ok(code)) => code,
                    Some(Err(_)) => {
                        err_log(format!("exit: {}: numeric argument required", rest[0]));
                        2
                    }
                };
                if self.jobs.has_stopped() && !exit_warned {
                    err_log(
                        "There are stopped jobs. Type `exit` again to quit anyway.".to_string(),
                    );
                    self.exit_warned = true;
                } else {
                    self.exit(code);
                }
            }
            ["cd", rest @ ..] => change_dir(rest.first().copied()),
            ["jobs", ..] => self.list_jobs(),
            ["fg", rest @ ..] => match self.find_job(rest.first().copied()) {
                Ok(id) => {
                    if let Some(job) = self.jobs.get(id) {
                        println!("{}", job.command);
                    }
                    self.foreground(id, true);
                }
                Err(e) => err_log(format!("fg: {}", e)),
            },
            ["bg", rest @ ..] => match self.find_job(rest.first().copied()) {
                Ok(id) => self.background(id),
                Err(e) => err_log(format!("bg: {}", e)),
            },
            // `kill %1`: only handled here when a job spec is used. Plain
            // `kill 1234` falls through to the system's `kill` program.
            ["kill", rest @ ..] if rest.iter().any(|a| a.starts_with('%')) => self.kill_jobs(rest),
            _ => return false,
        }
        true
    }

    /// `kill [-SIGNAL] %job...`: signal every process in the job's group.
    fn kill_jobs(&mut self, args: &[&str]) {
        let (signal, targets) = match args.split_first() {
            Some((first, rest)) if first.starts_with('-') => match parse_signal(&first[1..]) {
                Some(sig) => (sig, rest),
                None => return err_log(format!("kill: {}: invalid signal", first)),
            },
            _ => (Signal::SIGTERM, args),
        };
        for target in targets {
            let job = match self.find_job(Some(target)) {
                Ok(id) => self.jobs.get(id).unwrap(),
                Err(e) => {
                    err_log(format!("kill: {}", e));
                    continue;
                }
            };
            if let Err(e) = killpg(job.pgid, signal) {
                err_log(format!("kill: {}: {}", target, e));
            } else if job.is_stopped() {
                // A stopped process won't act on most signals until it's
                // continued, so wake it up (bash does the same).
                let _ = killpg(job.pgid, Signal::SIGCONT);
            }
        }
    }

    /// Turn `%2`, `2` or nothing (the current job) into a job id.
    fn find_job(&self, spec: Option<&str>) -> Result<usize, String> {
        if !self.job_control {
            return Err("no job control in this shell".to_string());
        }
        let id = match spec {
            None => self.jobs.current_id().ok_or("no current job")?,
            Some(spec) => spec
                .trim_start_matches('%')
                .parse()
                .map_err(|_| format!("{}: no such job", spec))?,
        };
        match self.jobs.get(id) {
            Some(_) => Ok(id),
            None => Err(format!("%{}: no such job", id)),
        }
    }

    fn list_jobs(&mut self) {
        self.reap_jobs();
        let current = self.jobs.current_id();
        for job in self.jobs.iter() {
            println!("{}", format_job(job, current));
        }
        // Finished jobs are shown once by `jobs`, then forgotten.
        for id in self.jobs.completed_ids() {
            self.jobs.remove(id);
        }
        for job in self.jobs.iter_mut().filter(|j| j.is_stopped()) {
            job.stop_reported = true;
        }
    }

    fn exit(&mut self, code: i32) -> ! {
        // Stopped jobs would be left frozen forever once we're gone, so
        // hang them up and wake them so they can handle it (like bash).
        if self.job_control {
            for job in self.jobs.iter().filter(|j| j.is_stopped()) {
                let _ = killpg(job.pgid, Signal::SIGHUP);
                let _ = killpg(job.pgid, Signal::SIGCONT);
            }
        }
        std::process::exit(code);
    }

    // ---------------------------------------------------------------
    // Job control
    // ---------------------------------------------------------------

    /// Give a job the terminal and wait until it finishes or stops.
    /// With `resume`, also send it SIGCONT (for `fg` on a stopped job).
    fn foreground(&mut self, id: usize, resume: bool) {
        let Some(job) = self.jobs.get_mut(id) else {
            return;
        };

        if let Some(tty) = &self.tty {
            let _ = tcsetpgrp(tty, job.pgid);
            if let (true, Some(modes)) = (resume, &job.tmodes) {
                let _ = tcsetattr(tty, SetArg::TCSADRAIN, modes);
            }
        }
        if resume {
            let _ = killpg(job.pgid, Signal::SIGCONT);
            job.mark_running();
        }

        self.wait_for(id);

        // Take the terminal back, remembering the job's terminal settings
        // in case it was stopped and gets resumed later.
        if let Some(tty) = &self.tty {
            let _ = tcsetpgrp(tty, self.pgid);
            if let Some(job) = self.jobs.get_mut(id) {
                job.tmodes = tcgetattr(tty).ok();
            }
            if let Some(modes) = &self.tmodes {
                let _ = tcsetattr(tty, SetArg::TCSADRAIN, modes);
            }
        }

        let Some(job) = self.jobs.get_mut(id) else {
            return;
        };
        if job.is_stopped() {
            // `^Z` was already echoed by the terminal; start a new line.
            println!();
            job.stop_reported = true;
            let current = self.jobs.current_id();
            println!("{}", format_job(self.jobs.get(id).unwrap(), current));
        } else if job.is_completed() {
            match job.final_state() {
                // Ctrl-C: the terminal echoed `^C`; just end the line.
                ProcessState::Killed(Signal::SIGINT) => println!(),
                // A closed pipe is normal (`yes | head`), stay quiet.
                ProcessState::Killed(Signal::SIGPIPE) => {}
                ProcessState::Killed(sig) => err_log(describe_signal(sig).to_string()),
                _ => {}
            }
            self.jobs.remove(id);
        }
    }

    /// Resume a stopped job without giving it the terminal.
    fn background(&mut self, id: usize) {
        let Some(job) = self.jobs.get_mut(id) else {
            return;
        };
        if !job.is_stopped() {
            return err_log(format!("bg: job {} already in background", id));
        }
        let _ = killpg(job.pgid, Signal::SIGCONT);
        job.mark_running();
        println!("[{}] {} &", job.id, job.command);
    }

    /// Block until job `id` has completely finished or has stopped.
    fn wait_for(&mut self, id: usize) {
        while let Some(job) = self.jobs.get(id) {
            if job.is_completed() || job.is_stopped() {
                break;
            }
            // Wait for *any* child (pid -1), not just this job: a
            // background job finishing meanwhile is recorded too.
            // WUNTRACED makes waitpid also return when a child is stopped.
            match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WUNTRACED)) {
                Ok(status) => {
                    self.jobs.update(status);
                }
                Err(Errno::EINTR) => continue,
                Err(_) => {
                    // ECHILD: no children left at all. Shouldn't happen
                    // while the job is running, but don't hang if it does.
                    if let Some(job) = self.jobs.get_mut(id) {
                        for p in job.processes.iter_mut().filter(|p| !p.is_done()) {
                            p.state = ProcessState::Exited(0);
                        }
                    }
                    break;
                }
            }
        }
    }

    /// Collect status changes of background jobs without blocking.
    fn reap_jobs(&mut self) {
        loop {
            // WNOHANG: return right away instead of waiting.
            let flags = WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED;
            match waitpid(Pid::from_raw(-1), Some(flags)) {
                Ok(WaitStatus::StillAlive) => break,
                Ok(status) => {
                    self.jobs.update(status);
                }
                Err(Errno::EINTR) => continue,
                Err(_) => break, // ECHILD: no children at all
            }
        }
    }

    /// Before a prompt, tell the user about background jobs that finished
    /// or stopped since last time.
    fn report_jobs(&mut self) {
        let current = self.jobs.current_id();
        for job in self
            .jobs
            .iter_mut()
            .filter(|j| j.is_stopped() && !j.stop_reported)
        {
            println!("{}", format_job(job, current));
            job.stop_reported = true;
        }
        for id in self.jobs.completed_ids() {
            if let Some(job) = self.jobs.remove(id) {
                println!("{}", format_job(&job, current));
            }
        }
    }
}

/// Format a job like bash does: `[1]+  Stopped                 vim notes`.
fn format_job(job: &Job, current: Option<usize>) -> String {
    let marker = if Some(job.id) == current { '+' } else { ' ' };
    format!(
        "[{}]{}  {:<24}{}",
        job.id,
        marker,
        job.status_label(),
        job.command
    )
}

/// Accept `9`, `KILL` or `SIGKILL`.
fn parse_signal(name: &str) -> Option<Signal> {
    if let Ok(number) = name.parse::<i32>() {
        return Signal::try_from(number).ok();
    }
    let name = name.to_uppercase();
    let full = if name.starts_with("SIG") {
        name
    } else {
        format!("SIG{}", name)
    };
    full.parse().ok()
}

/// Read one line from stdin, one byte at a time.
///
/// Why not `stdin().read_line()`? Two reasons:
/// - It retries automatically when a signal interrupts it, so Ctrl-C
///   couldn't cancel the line.
/// - It reads ahead in big chunks. When the shell runs a script from a
///   pipe, that would swallow input meant for the commands we run.
fn read_line() -> Input {
    // Borrow fd 0 as a `File` without closing it when we're done.
    // Safety: fd 0 stays open for the whole life of the shell.
    let stdin = ManuallyDrop::new(unsafe { File::from_raw_fd(0) });
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    signals::take_interrupt(); // forget any Ctrl-C from before the prompt

    loop {
        match (&*stdin).read(&mut byte) {
            Ok(0) if bytes.is_empty() => return Input::Eof,
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => bytes.push(byte[0]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                if signals::take_interrupt() {
                    return Input::Interrupted;
                }
            }
            Err(_) => return Input::Eof,
        }
    }
    Input::Line(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn change_dir(dir_str: Option<&str>) {
    let pathbuf = match dir_str {
        Some(str) => Path::new(str.trim()).to_path_buf(),
        None => match home_dir() {
            Some(home) => home,
            None => return err_log("cd: no home directory".to_string()),
        },
    };
    if let Err(e) = env::set_current_dir(&pathbuf) {
        err_log(format!("cd: {}: {}", pathbuf.display(), e));
    }
}

/* handling colorized output to terminal */

pub fn err_log(s: String) {
    eprintln!("{}", s.on_red());
}

pub fn print_prompt() {
    match env::current_dir() {
        Ok(path) => print!("{}{}", path.display().green(), " $ ".green()),
        Err(_) => print!("{}", "? $ ".green()),
    }
    let _ = io::stdout().flush();
}
