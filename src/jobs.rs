//! The job table: every pipeline the shell has started and not yet
//! cleaned up, whether it's running in the foreground, the background,
//! or stopped with Ctrl-Z.
//!
//! A "job" is one pipeline (`ls | grep x` is one job with two processes).
//! All processes in a job share a *process group*, whose id (the `pgid`)
//! is the pid of the first process. Signals like Ctrl-C and Ctrl-Z are
//! delivered by the terminal to a whole process group, which is why
//! grouping matters.

use nix::sys::signal::Signal;
use nix::sys::termios::Termios;
use nix::sys::wait::WaitStatus;
use nix::unistd::Pid;

/// What we last heard about a single process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    Running,
    Stopped,
    Exited(i32),
    Killed(Signal),
}

#[derive(Debug)]
pub struct Process {
    pub pid: Pid,
    pub state: ProcessState,
}

impl Process {
    pub fn is_done(&self) -> bool {
        matches!(
            self.state,
            ProcessState::Exited(_) | ProcessState::Killed(_)
        )
    }
}

#[derive(Debug)]
pub struct Job {
    /// The small number users type: the `1` in `fg %1`.
    pub id: usize,
    pub pgid: Pid,
    pub processes: Vec<Process>,
    /// The command line, for display in `jobs`.
    pub command: String,
    /// Terminal settings the job had when it was stopped, so `fg` can put
    /// them back (matters for programs like `vim` or `less`).
    pub tmodes: Option<Termios>,
    /// Whether we've already printed "Stopped" for the current stop, so
    /// the message isn't repeated before every prompt.
    pub stop_reported: bool,
}

impl Job {
    /// Every process has exited or been killed.
    pub fn is_completed(&self) -> bool {
        self.processes.iter().all(Process::is_done)
    }

    /// Nothing is running, and at least one process is stopped.
    pub fn is_stopped(&self) -> bool {
        !self.is_completed()
            && self
                .processes
                .iter()
                .all(|p| p.is_done() || p.state == ProcessState::Stopped)
    }

    /// After sending SIGCONT, mark everything still alive as running again.
    pub fn mark_running(&mut self) {
        for p in self.processes.iter_mut().filter(|p| !p.is_done()) {
            p.state = ProcessState::Running;
        }
        self.stop_reported = false;
    }

    /// The state of the last process in the pipeline decides how the job
    /// as a whole is described (same as bash).
    pub fn final_state(&self) -> ProcessState {
        self.processes
            .last()
            .map(|p| p.state)
            .unwrap_or(ProcessState::Exited(0))
    }

    /// A short word for `jobs` output.
    pub fn status_label(&self) -> String {
        if self.is_stopped() {
            return "Stopped".to_string();
        }
        if !self.is_completed() {
            return "Running".to_string();
        }
        match self.final_state() {
            ProcessState::Exited(0) => "Done".to_string(),
            ProcessState::Exited(code) => format!("Exit {}", code),
            ProcessState::Killed(sig) => describe_signal(sig).to_string(),
            _ => "Done".to_string(),
        }
    }
}

/// Human-friendly names for the signals people commonly run into.
pub fn describe_signal(sig: Signal) -> &'static str {
    match sig {
        Signal::SIGINT => "Interrupt",
        Signal::SIGKILL => "Killed",
        Signal::SIGTERM => "Terminated",
        Signal::SIGSEGV => "Segmentation fault",
        Signal::SIGABRT => "Aborted",
        Signal::SIGHUP => "Hangup",
        Signal::SIGQUIT => "Quit",
        Signal::SIGPIPE => "Broken pipe",
        other => other.as_str(),
    }
}

#[derive(Debug, Default)]
pub struct JobTable {
    jobs: Vec<Job>,
}

impl JobTable {
    /// Add a new job and return its id. Ids count up from 1, reusing
    /// numbers once the higher jobs are gone (like bash).
    pub fn add(&mut self, pgid: Pid, pids: Vec<Pid>, command: String) -> usize {
        let id = self.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1;
        let processes = pids
            .into_iter()
            .map(|pid| Process {
                pid,
                state: ProcessState::Running,
            })
            .collect();
        self.jobs.push(Job {
            id,
            pgid,
            processes,
            command,
            tmodes: None,
            stop_reported: false,
        });
        id
    }

    pub fn get(&self, id: usize) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    pub fn get_mut(&mut self, id: usize) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }

    pub fn remove(&mut self, id: usize) -> Option<Job> {
        let index = self.jobs.iter().position(|j| j.id == id)?;
        Some(self.jobs.remove(index))
    }

    /// The "current" job (marked `+` in `jobs`), which `fg` and `bg` use
    /// when no job is named: the most recently started one.
    pub fn current_id(&self) -> Option<usize> {
        self.jobs.iter().map(|j| j.id).max()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Job> {
        self.jobs.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Job> {
        self.jobs.iter_mut()
    }

    pub fn has_stopped(&self) -> bool {
        self.jobs.iter().any(Job::is_stopped)
    }

    /// Record a status we got back from `waitpid`. Returns the id of the
    /// job the process belonged to, if we know about it.
    pub fn update(&mut self, status: WaitStatus) -> Option<usize> {
        let (pid, state) = match status {
            WaitStatus::Exited(pid, code) => (pid, ProcessState::Exited(code)),
            WaitStatus::Signaled(pid, sig, _core_dumped) => (pid, ProcessState::Killed(sig)),
            WaitStatus::Stopped(pid, _sig) => (pid, ProcessState::Stopped),
            // Anything else (e.g. ptrace events) we don't care about.
            _ => return None,
        };
        for job in self.jobs.iter_mut() {
            if let Some(process) = job.processes.iter_mut().find(|p| p.pid == pid) {
                process.state = state;
                return Some(job.id);
            }
        }
        None
    }

    /// Ids of every job whose processes have all finished.
    /// Used before each prompt to print "[1]+ Done  sleep 5".
    pub fn completed_ids(&self) -> Vec<usize> {
        self.jobs
            .iter()
            .filter(|j| j.is_completed())
            .map(|j| j.id)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pid(n: i32) -> Pid {
        Pid::from_raw(n)
    }

    #[test]
    fn ids_count_up_and_get_reused() {
        let mut t = JobTable::default();
        assert_eq!(t.add(pid(10), vec![pid(10)], "a".into()), 1);
        assert_eq!(t.add(pid(20), vec![pid(20)], "b".into()), 2);
        t.remove(2);
        assert_eq!(t.add(pid(30), vec![pid(30)], "c".into()), 2);
        assert_eq!(t.current_id(), Some(2));
    }

    #[test]
    fn job_states_follow_its_processes() {
        let mut t = JobTable::default();
        let id = t.add(pid(10), vec![pid(10), pid(11)], "a | b".into());

        t.update(WaitStatus::Stopped(pid(10), Signal::SIGTSTP));
        assert!(
            !t.get(id).unwrap().is_stopped(),
            "one process still running"
        );

        t.update(WaitStatus::Stopped(pid(11), Signal::SIGTSTP));
        assert!(t.get(id).unwrap().is_stopped());
        assert_eq!(t.get(id).unwrap().status_label(), "Stopped");

        t.get_mut(id).unwrap().mark_running();
        t.update(WaitStatus::Exited(pid(10), 0));
        t.update(WaitStatus::Signaled(pid(11), Signal::SIGINT, false));
        let job = t.get(id).unwrap();
        assert!(job.is_completed());
        assert_eq!(job.status_label(), "Interrupt");
        assert_eq!(t.completed_ids(), vec![id]);
    }

    #[test]
    fn unknown_pids_are_ignored() {
        let mut t = JobTable::default();
        assert_eq!(t.update(WaitStatus::Exited(pid(99), 0)), None);
    }
}
