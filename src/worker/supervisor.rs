//! One single-threaded Linux subreaper per task. Only this process waits
//! for its descendants. A second task has an independent process tree.
#![allow(unsafe_code)]

#[path = "isolation.rs"]
mod isolation;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, BufRead, PipeReader, PipeWriter, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::WorkerConfig;

#[derive(Serialize, Deserialize)]
struct Launch {
    mailbox: PathBuf,
    registered: bool,
    nested: bool,
    env: BTreeMap<String, String>,
    descendant_grace: Duration,
    sigkill_grace: Duration,
    // On the monotonic clock, which all processes of a host share. The
    // helper enforces it alone, even while the worker waits for the mailbox.
    deadline: Duration,
}

pub(super) fn monotonic() -> Result<Duration> {
    let mut now = unsafe { std::mem::zeroed::<libc::timespec>() };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } == -1 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(Duration::new(now.tv_sec.try_into()?, now.tv_nsec.try_into()?))
}

#[derive(Serialize, Deserialize)]
pub(super) enum Report {
    LaunchFailed(String),
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
        exceeded_grace: bool,
        timed_out: bool,
        lost_output: Option<String>,
    },
}

/// The final delimiter may have reached the helper, or the helper
/// could not be reaped. Neither case permits publishing a non-start.
#[derive(Debug)]
pub(super) struct HandoffUnconfirmed;
impl std::fmt::Display for HandoffUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("job supervisor handoff unconfirmed")
    }
}
impl std::error::Error for HandoffUnconfirmed {}

// Always use the trusted worker environment to locate the local engine
// and the exact running binary. Task variables go only to the script.
pub(super) fn command(cfg: &WorkerConfig, nested: bool) -> Result<Command> {
    if nested && (cfg.binding.is_some() || !cfg.simulated_engine) {
        let mut cmd = Command::new("podman");
        cmd.args(["--remote=false", "unshare"]).arg(cfg.supervisor_exe.canonicalize()?);
        Ok(cmd)
    } else {
        Ok(Command::new(&cfg.supervisor_exe))
    }
}

// Keep task-supplied environment variables out of the helper itself.
// The newline authorizes launch. EOF afterwards asks the helper to stop,
// including when the worker dies without sending a cancellation.
pub(super) fn spawn(
    cfg: &WorkerConfig,
    nested: bool,
    cmd: &mut Command,
    stdout: &Path,
    env: &BTreeMap<String, String>,
    deadline: Duration,
    check: &mut impl FnMut() -> Result<()>,
) -> Result<Child> {
    let request = serde_json::to_vec(&Launch {
        mailbox: std::path::absolute(&cfg.mailbox)?,
        registered: cfg.binding.is_some(),
        nested: nested && (cfg.binding.is_some() || !cfg.simulated_engine),
        env: env.clone(),
        descendant_grace: cfg.descendant_grace,
        sigkill_grace: cfg.sigkill_grace,
        deadline,
    })?;
    ensure!(!request.contains(&b'\n'), "invalid job launch framing");
    // A terminal interrupt goes to the worker. It closes the pipe so the
    // helper can finish cleanup, even on a foreground worker run.
    let mut child = cmd
        .args(["worker", "supervise"])
        .arg(std::path::absolute(stdout)?)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    // Transfer the inert JSON first. A large environment may block the
    // sending worker long enough for cancellation or the time limit.
    let mut input = child.stdin.take().context(HandoffUnconfirmed)?;
    let prepare = check().and_then(|()| {
        input.write_all(&request).context("preparing job supervisor")?;
        check()
    });
    if let Err(error) = prepare {
        drop(input);
        child.wait().context(HandoffUnconfirmed)?;
        return Err(error);
    }
    if let Err(error) = input.write_all(b"\n") {
        drop(input);
        let _ = child.wait();
        return Err(error).context(HandoffUnconfirmed);
    }
    child.stdin = Some(input);
    Ok(child)
}

pub(super) fn report(child: &mut Child, status: ExitStatus) -> Result<Report> {
    ensure!(status.success(), "job supervisor exited with {status}");
    let pipe = child.stdout.take().context("missing supervisor output")?;
    serde_json::from_reader(pipe).context("missing job completion report")
}

pub(crate) fn run(stdout: &Path) -> Result<()> {
    let mut line = Vec::new();
    io::stdin().lock().read_until(b'\n', &mut line)?;
    ensure!(line.ends_with(b"\n"), "incomplete job launch");
    let request: Launch = serde_json::from_slice(&line)?;
    let report = match separate(&request, stdout) {
        Ok(Role::Parent(status)) => {
            ensure!(status.success(), "job process exited with {status}");
            return Ok(());
        }
        Ok(Role::Supervisor(stdout)) => match launch(&request, stdout) {
            Ok((script, streams)) => supervise(script, streams, &request)?,
            Err(error) => Report::LaunchFailed(format!("{error:#}")),
        },
        Err(error) => Report::LaunchFailed(format!("{error:#}")),
    };
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &report)?;
    output.flush()?;
    Ok(())
}

enum Role {
    Supervisor(File),
    Parent(ExitStatus),
}

/// Give the job its own mounts and process IDs. This process then only
/// waits, while its child becomes process 1 for the job. The kernel ends
/// everything in there with it, and a job cannot signal it or anything
/// outside.
///
/// Jobs that use nested Podman do NOT get this protection. They share the
/// worker's process space and can signal it. Podman writes process IDs of
/// its containers to files, and after the job the worker runs Podman again
/// to clean up. Seen from outside the job, those numbers would name other
/// processes, possibly the worker itself.
fn separate(request: &Launch, stdout: &Path) -> Result<Role> {
    ensure!(!stop_requested(0)?, "worker stopped before launch");
    let stdout = File::create(stdout)?;
    if !isolation::enter(&request.mailbox, request.registered, request.nested)? {
        return Ok(Role::Supervisor(stdout));
    }
    // SAFETY: this process has a single thread.
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()).context("start job process"),
        0 => {
            if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) } == -1 {
                return Err(io::Error::last_os_error()).context("tie job to its supervisor");
            }
            isolation::fresh_proc();
            Ok(Role::Supervisor(stdout))
        }
        child => loop {
            let mut status = 0;
            if unsafe { libc::waitpid(child, &mut status, 0) } == child {
                return Ok(Role::Parent(ExitStatus::from_raw(status)));
            }
            let error = io::Error::last_os_error();
            // Without a report the worker keeps this job's reservation.
            ensure!(error.kind() == io::ErrorKind::Interrupted, "cannot wait for job process: {error}");
        },
    }
}

/// Output of the script on its way to a log file. A script that opens
/// /dev/stdout for writing would truncate the log if it held the file itself.
struct Stream {
    pipe: PipeReader,
    log: File,
    open: bool,
    /// Why the rest of the output is missing from the log.
    failed: Option<String>,
}

impl Stream {
    fn new(log: File) -> Result<(Self, PipeWriter)> {
        let (pipe, writer) = io::pipe()?;
        // SAFETY: only changes the flags of our own descriptor.
        if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            return Err(io::Error::last_os_error()).context("prepare script output");
        }
        Ok((Self { pipe, log, open: true, failed: None }, writer))
    }

    /// Copy what is there now. False once every writer has closed it.
    fn copy(&mut self) -> bool {
        let mut buffer = [0; 65536];
        // Return regularly, so that endless output cannot delay a stop.
        for _ in 0..16 {
            match self.pipe.read(&mut buffer) {
                Ok(0) => return false,
                // With a full disk keep reading, or the script would hang.
                Ok(_) if self.failed.is_some() => {}
                Ok(n) => {
                    let written = self.log.write_all(buffer.get(..n).unwrap_or_default());
                    self.failed = written.err().map(|e| e.to_string());
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return e.kind() == io::ErrorKind::WouldBlock,
            }
        }
        true
    }
}

/// Run the program named in the script's first line, as the kernel would.
/// This also works if scratch forbids executing files. Bash is the default.
fn interpreter(script: &Path) -> Result<Command> {
    let mut line = Vec::new();
    io::BufReader::new(File::open(script)?).take(4096).read_until(b'\n', &mut line)?;
    let line = String::from_utf8_lossy(&line);
    let mut cmd = match line.strip_prefix("#!").map(str::trim) {
        None | Some("") => Command::new("bash"),
        Some(line) => {
            // Everything after the program is one argument, on Linux.
            let (program, argument) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let mut cmd = Command::new(program);
            cmd.args(Some(argument.trim()).filter(|a| !a.is_empty()));
            cmd
        }
    };
    cmd.arg(script);
    Ok(cmd)
}

fn launch(request: &Launch, stdout: File) -> Result<(Child, Vec<Stream>)> {
    // A parent may have ignored SIGCHLD. We must retain waitable children.
    if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR
        || unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == -1
    {
        return Err(io::Error::last_os_error()).context("setting up job subreaper");
    }
    ensure!(!stop_requested(0)?, "worker stopped before launch");
    // SAFETY: duplicates our own stderr, which the worker opened as the log.
    let stderr = unsafe { File::from_raw_fd(libc::dup(libc::STDERR_FILENO)) };
    let (out, out_writer) = Stream::new(stdout)?;
    let (err, err_writer) = Stream::new(stderr)?;
    let mut cmd = interpreter(Path::new("./run.sh"))?;
    cmd.envs(&request.env).stdin(Stdio::null()).stdout(out_writer).stderr(err_writer);
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    ensure!(!stop_requested(0)?, "worker stopped before launch");
    let program = cmd.get_program().to_string_lossy().into_owned();
    let script = cmd.spawn().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => {
            anyhow::anyhow!("`{program}`, which should run this script, is not in the worker image")
        }
        _ => anyhow::Error::from(e).context(format!("cannot run the script with `{program}`")),
    })?;
    Ok((script, vec![out, err]))
}

fn supervise(script: Child, mut streams: Vec<Stream>, request: &Launch) -> Result<Report> {
    let leader = libc::pid_t::try_from(script.id())?;
    let mut exit = None;
    let mut stopping = None;
    let mut sent_term = BTreeSet::new();
    let mut exceeded_grace = false;
    let mut timed_out = false;
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG | libc::__WALL) };
        if pid > 0 {
            sent_term.remove(&pid);
            if pid == leader && exit.is_none() {
                exit = Some((ExitStatus::from_raw(status), Instant::now()));
            }
            continue;
        }
        if pid == -1 {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ECHILD) => {
                    // The only completion point. Neither a script exit nor
                    // an empty /proc snapshot establishes an empty tree.
                    let (status, _) = exit.context("missing script exit status")?;
                    for stream in streams.iter_mut().filter(|s| s.open) {
                        while stream.copy() && wait_readable(std::slice::from_ref(stream), 0)? {}
                    }
                    return Ok(Report::Exited {
                        code: status.code(),
                        signal: status.signal(),
                        exceeded_grace,
                        timed_out,
                        lost_output: streams.into_iter().find_map(|s| s.failed),
                    });
                }
                _ => return Err(error.into()),
            }
        }

        streams.iter_mut().for_each(|s| s.open = s.open && s.copy());
        if let Some(start) = stopping {
            let signal = if Instant::now().duration_since(start) >= request.sigkill_grace {
                libc::SIGKILL
            } else {
                libc::SIGTERM
            };
            signal_children(signal, &mut sent_term)?;
            wait_readable(&streams, 25)?;
        } else {
            exceeded_grace = exit.is_some_and(|(_, at)| at.elapsed() >= request.descendant_grace);
            timed_out = monotonic()? >= request.deadline;
            wait_readable(&streams, 25)?;
            if exceeded_grace || timed_out || stop_requested(0)? {
                // While the leader is unreaped its process group ID cannot
                // be reused. Later rounds address verified children only.
                if exit.is_none() && unsafe { libc::kill(-leader, libc::SIGTERM) } == 0 {
                    sent_term.insert(leader);
                }
                stopping = Some(Instant::now());
            }
        }
    }
}

/// Wait for output, a stop request or the time to pass.
fn wait_readable(streams: &[Stream], timeout_ms: libc::c_int) -> io::Result<bool> {
    let poll = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let mut fds: Vec<_> = streams.iter().filter(|s| s.open).map(|s| poll(s.pipe.as_raw_fd())).collect();
    // SAFETY: the array outlives the call and its length matches.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if ready == -1 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(error) };
    }
    Ok(ready > 0)
}

fn stop_requested(timeout_ms: libc::c_int) -> io::Result<bool> {
    let mut input = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
    let ready = unsafe { libc::poll(&mut input, 1, timeout_ms) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(ready > 0)
}

fn namespace_pids(entry: &str) -> Result<Vec<libc::pid_t>> {
    let bytes = fs::read(Path::new("/proc").join(entry).join("status"))?;
    let status = String::from_utf8_lossy(&bytes);
    let ids = status.lines().find_map(|line| line.strip_prefix("NSpid:")).context("no PID namespace mapping")?;
    Ok(ids.split_whitespace().map(str::parse).collect::<Result<_, _>>()?)
}

fn signal_children(signal: libc::c_int, sent_term: &mut BTreeSet<libc::pid_t>) -> Result<()> {
    // /proc can belong to an outer namespace. Use our own column even
    // when a child lives in a further nested PID namespace.
    let column = namespace_pids("self")?.len().checked_sub(1).context("empty PID namespace mapping")?;
    for entry in fs::read_to_string("/proc/thread-self/children")?.split_whitespace() {
        let ids = namespace_pids(entry)?;
        let &pid = ids.get(column).context("missing child PID")?;
        ensure!(pid > 1, "unexpected child PID");
        // Give each new child a chance to handle TERM without repeatedly
        // interrupting its cleanup. Reaping permits the PID to be reused.
        if signal == libc::SIGTERM && !sent_term.insert(pid) {
            continue;
        }
        let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT | libc::__WALL;
        // No other thread can reap between this ownership check and kill.
        if unsafe { libc::waitid(libc::P_PID, pid.try_into()?, &mut info, flags) } == -1 {
            bail!("cannot verify job child {pid}: {}", io::Error::last_os_error());
        }
        if unsafe { info.si_pid() } == 0 && unsafe { libc::kill(pid, signal) } == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error.into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_handoff_is_not_a_staging_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = WorkerConfig::with_defaults("oak".into(), dir.path().join("mb"), dir.path().join("scratch"));
        let mut reader = Command::new("sh");
        reader.current_dir(dir.path()).args(["-c", "dd bs=1 count=1 >/dev/null 2>&1; exec 0<&-; touch closed"]);
        let start = Instant::now();
        let mut sent = false;
        let error =
            spawn(&cfg, false, &mut reader, &dir.path().join("stdout"), &BTreeMap::new(), Duration::MAX, &mut || {
                while sent && !dir.path().join("closed").exists() {
                    ensure!(start.elapsed() < Duration::from_secs(5), "reader did not close");
                    std::thread::sleep(Duration::from_millis(5));
                }
                if sent {
                    // Another test may be starting a process right now. Until its
                    // exec, that child also holds the reading end of our pipe.
                    std::thread::sleep(Duration::from_millis(200));
                }
                sent = true;
                Ok(())
            })
            .unwrap_err();
        assert!(error.is::<HandoffUnconfirmed>(), "{error:#}");
        Ok(())
    }

    #[test]
    fn stop_after_bulk_transfer_withholds_delimiter() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = WorkerConfig::with_defaults("oak".into(), dir.path().join("mailbox"), dir.path().join("scratch"));
        let mut recorder = Command::new("sh");
        recorder.current_dir(dir.path()).args(["-c", "cat > request"]);
        let mut ready = false;
        let env = BTreeMap::from([("large".into(), "x\ny".repeat(65536))]);
        let _ = spawn(&cfg, false, &mut recorder, &dir.path().join("stdout"), &env, Duration::MAX, &mut || {
            ensure!(!ready, "deadline");
            ready = true;
            Ok(())
        })
        .unwrap_err();
        let bytes = fs::read(dir.path().join("request"))?;
        assert_eq!(serde_json::from_slice::<Launch>(&bytes)?.env, env);
        assert!(!bytes.contains(&b'\n'));
        Ok(())
    }

    // Observe the authorization itself. Looking for a script side effect
    // can miss this bug if the helper sees EOF before starting Bash.
    #[test]
    fn stop_at_authorization_sends_no_launch_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = WorkerConfig::with_defaults("oak".into(), dir.path().join("mailbox"), dir.path().join("scratch"));
        let mut recorder = Command::new("sh");
        recorder.current_dir(dir.path()).args(["-c", "cat > request"]);
        let result =
            spawn(&cfg, false, &mut recorder, &dir.path().join("stdout"), &BTreeMap::new(), Duration::MAX, &mut || {
                bail!("stopped")
            });
        match result {
            Err(error) => assert_eq!(error.to_string(), "stopped"),
            Ok(child) => {
                child.wait_with_output()?;
                bail!("the worker authorized a stopped job");
            }
        }
        assert!(fs::read(dir.path().join("request"))?.is_empty());
        Ok(())
    }
}
