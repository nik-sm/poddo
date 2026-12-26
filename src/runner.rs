use std::{
    ffi::CString,
    fs,
    io::Read,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};

/// Fluent builder for subprocess argument lists.
#[derive(Debug, Clone, Default)]
pub struct ArgList(Vec<String>);

impl ArgList {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn push(&mut self, val: impl Into<String>) -> &mut Self {
        self.0.push(val.into());
        self
    }

    pub fn kv(&mut self, flag: &str, val: impl std::fmt::Display) -> &mut Self {
        self.push(flag).push(val.to_string())
    }

    pub fn env(&mut self, entry: impl std::fmt::Display) -> &mut Self {
        self.kv("-e", entry)
    }

    pub fn vol(&mut self, src: &Path, dst: impl std::fmt::Display, mode: &str) -> &mut Self {
        self.kv("-v", format!("{}:{dst}:{mode}", src.display()))
    }

    pub fn extend_str(&mut self, items: impl IntoIterator<Item = impl Into<String>>) -> &mut Self {
        self.0.extend(items.into_iter().map(Into::into));
        self
    }

    pub fn refs(&self) -> Vec<&str> {
        self.0.iter().map(String::as_str).collect()
    }
}

#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOutput {
    pub fn success(&self) -> bool {
        self.code == 0
    }

    pub fn nonempty_lines(&self) -> Vec<String> {
        self.stdout.lines().map(str::trim).filter(|l| !l.is_empty()).map(ToOwned::to_owned).collect()
    }
}

fn run_stdout(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub trait Podman: Send + Sync {
    fn output(&self, args: &[&str]) -> Result<CmdOutput>;
    fn output_with_timeout(&self, args: &[&str], _timeout: Duration) -> Result<CmdOutput> {
        self.output(args)
    }
    fn status(&self, args: &[&str]) -> Result<i32>;
    fn available(&self) -> bool;

    fn check_available(&self) -> Result<()> {
        if !self.available() {
            bail!(
                "podman not found (Ubuntu: apt install podman; Fedora: dnf install podman; macOS: brew install podman)"
            );
        }
        let version = self.checked(&["version", "--format", "{{.Client.Version}}"], "`podman version` failed")?;
        let mut parts = version.stdout.trim().split('.').map_while(|n| n.parse::<u32>().ok());
        if let (Some(major), Some(minor)) = (parts.next(), parts.next()) {
            ensure!((major, minor) >= (4, 3), "Podman {major}.{minor} is too old. Install 4.3 or later");
        }
        Ok(())
    }

    fn checked(&self, args: &[&str], context: &str) -> Result<CmdOutput> {
        let out = self.output(args)?;
        let fix = if out.stderr.contains("unresolvable CDI devices") {
            "\nPodman cannot find the GPUs. Describe them once with \
             `sudo nvidia-ctk cdi generate --output=/etc/cdi/nvidia.yaml`"
        } else {
            ""
        };
        // Podman logs its own cleanup before it says what went wrong.
        let start = if out.stderr.starts_with("Error: ") { 0 } else { out.stderr.find("\nError: ").unwrap_or(0) };
        let reason = out.stderr.get(start..).unwrap_or_default().trim();
        ensure!(out.success(), "{context}: {reason}{fix}");
        Ok(out)
    }

    fn inspect(&self, kind: &str, fmt: &str, name: &str) -> Option<String> {
        self.output(&[kind, "inspect", "-f", fmt, name])
            .ok()
            .filter(CmdOutput::success)
            .map(|o| o.stdout.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn lines(&self, args: &[&str]) -> Vec<String> {
        self.output(args).ok().filter(CmdOutput::success).map(|o| o.nonempty_lines()).unwrap_or_default()
    }

    fn logs(&self, container: &str) -> String {
        self.output(&["logs", container]).map(|o| format!("{}{}", o.stdout, o.stderr)).unwrap_or_default()
    }

    fn exists(&self, kind: &str, name: &str) -> bool {
        self.output(&[kind, "exists", name]).is_ok_and(|o| o.success())
    }

    // An unavailable Podman server is not evidence that a container stopped.
    fn check_running(&self, container: &str) -> Result<bool> {
        let out = self.output(&["container", "inspect", "-f", "{{.State.Running}}", container])?;
        match (out.code, out.stdout.trim()) {
            (0, "true") => Ok(true),
            (0, "false") => Ok(false),
            _ if self.output(&["container", "exists", container])?.code == 1 => Ok(false),
            _ => bail!("cannot inspect {container}: {}", out.stderr.trim()),
        }
    }

    fn running(&self, container: &str) -> bool {
        self.inspect("container", "{{.State.Running}}", container).as_deref() == Some("true")
    }
}

pub struct OsPodman;

fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Result<String>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.context("missing Podman output pipe")?.read_to_end(&mut bytes)?;
        Ok(String::from_utf8(bytes)?)
    })
}

// A descendant may keep either pipe open after Podman exits. Accept its
// inventory only after both readers reach EOF within the same timeout.
fn capture(mut child: Child, timeout: Duration) -> Result<CmdOutput> {
    let start = Instant::now();
    let stdout = spawn_pipe_reader(child.stdout.take());
    let stderr = spawn_pipe_reader(child.stderr.take());
    loop {
        let status = child.try_wait()?;
        if let Some(st) = status
            && stdout.is_finished()
            && stderr.is_finished()
        {
            return Ok(CmdOutput {
                code: st.code().context("podman terminated by signal")?,
                stdout: stdout.join().ok().context("cannot read Podman stdout")??,
                stderr: stderr.join().ok().context("cannot read Podman stderr")??,
            });
        }
        if start.elapsed() >= timeout {
            if status.is_none() {
                child.kill()?;
                child.wait()?;
            }
            // Let any remaining readers finish on EOF. Never trust partial output.
            bail!("timed out after {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn inherited_pipe_cannot_confirm_an_empty_inventory() {
    let mut child = Command::new("sh")
        .args(["-c", "sleep 1 & echo '[]'"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(child.wait().unwrap().success());
    let error = capture(child, Duration::from_millis(100)).unwrap_err();
    assert!(error.to_string().contains("timed out"));
}

impl Podman for OsPodman {
    fn output(&self, args: &[&str]) -> Result<CmdOutput> {
        let out = Command::new("podman")
            .args(args)
            .output()
            .with_context(|| format!("failed to run `podman {}`", args.join(" ")))?;
        Ok(CmdOutput {
            // Podman's "exists" returns 1 for confirmed absence. A killed
            // client leaves the answer unknown.
            code: out.status.code().context("podman terminated by signal")?,
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    fn output_with_timeout(&self, args: &[&str], timeout: Duration) -> Result<CmdOutput> {
        let child = Command::new("podman")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to spawn `podman {}`", args.join(" ")))?;
        capture(child, timeout).with_context(|| format!("command `podman {}` failed", args.join(" ")))
    }

    fn status(&self, args: &[&str]) -> Result<i32> {
        let st = Command::new("podman")
            .args(args)
            .status()
            .with_context(|| format!("failed to run `podman {}`", args.join(" ")))?;
        Ok(st.code().unwrap_or(1))
    }

    fn available(&self) -> bool {
        std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("podman").is_file()))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SelinuxMode {
    #[default]
    Disabled,
    Permissive,
    Enforcing,
}

#[derive(Debug, Clone)]
pub struct GpuInfo {
    pub index: u32,
    pub name: String,
}

/// Host environment hooks with real OS defaults so tests only override what they need.
pub trait HostEnv: Send + Sync {
    fn confirm(&self, question: &str) -> bool {
        crate::output::confirm(question)
    }

    #[allow(unsafe_code)]
    fn hostname(&self) -> String {
        let mut buf = [0u8; 256];
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
            let short = buf.split(|&b| b == 0 || b == b'.').next().unwrap_or_default();
            return String::from_utf8_lossy(short).into_owned();
        }
        "localhost".to_string()
    }

    fn selinux_mode(&self) -> SelinuxMode {
        match run_stdout("getenforce", &[]).as_deref().map(str::trim) {
            Some("Enforcing") => SelinuxMode::Enforcing,
            Some("Permissive") => SelinuxMode::Permissive,
            _ => SelinuxMode::Disabled,
        }
    }

    fn linger_enabled(&self, user: &str) -> Option<bool> {
        if cfg!(not(target_os = "linux")) {
            return None;
        }
        match run_stdout("loginctl", &["show-user", user, "-p", "Linger", "--value"])?.trim() {
            "yes" => Some(true),
            "no" => Some(false),
            _ => None,
        }
    }

    fn host_gpus(&self) -> Vec<GpuInfo> {
        let Some(stdout) = run_stdout("nvidia-smi", &["--query-gpu=index,name", "--format=csv,noheader"]) else {
            return Vec::new();
        };
        stdout
            .lines()
            .filter_map(|line| {
                let (idx, name) = line.split_once(',')?;
                Some(GpuInfo { index: idx.trim().parse().ok()?, name: name.trim().to_string() })
            })
            .collect()
    }

    fn env_var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn home_dir(&self) -> Result<PathBuf> {
        let p = PathBuf::from(std::env::var("HOME").context("HOME environment variable is not set")?);
        Ok(fs::canonicalize(&p).unwrap_or(p))
    }

    fn os_name(&self) -> &'static str {
        std::env::consts::OS
    }
}

pub struct OsHostEnv;
impl HostEnv for OsHostEnv {}

#[allow(unsafe_code)]
pub fn username() -> String {
    std::env::var("USER").unwrap_or_else(|_| format!("uid{}", unsafe { libc::geteuid() }))
}

pub fn logical_cpus() -> u32 {
    std::thread::available_parallelism().ok().and_then(|n| u32::try_from(n.get()).ok()).unwrap_or(1)
}

/// The processor type and the vector instructions that jobs often ask for.
pub fn cpu_tags() -> Vec<String> {
    let info = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let flags: Vec<_> = info.lines().find(|l| l.starts_with("flags")).unwrap_or("").split_whitespace().collect();
    let known = [("avx2", "avx2"), ("avx512f", "avx512")];
    let vector = known.iter().filter(|(flag, _)| flags.contains(flag)).map(|(_, tag)| *tag);
    vector.chain([std::env::consts::ARCH]).map(Into::into).collect()
}

pub fn mem_gb() -> u64 {
    fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| line.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse::<u64>().ok())
        })
        .map_or(8, |kb| (kb >> 20).max(1))
}

#[allow(unsafe_code)]
pub fn free_bytes(path: &Path) -> Result<u64> {
    let probe = if path.exists() { path } else { path.parent().unwrap_or(Path::new("/")) };
    let cpath =
        CString::new(probe.as_os_str().as_bytes()).with_context(|| format!("invalid path {}", probe.display()))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("statvfs failed for {}", probe.display()));
    }
    let bytes = u128::from(st.f_bavail) * u128::from(st.f_frsize);
    Ok(u64::try_from(bytes).unwrap_or(u64::MAX))
}

pub fn statvfs_free_gb(path: &Path) -> Result<u64> {
    Ok(free_bytes(path)? >> 30)
}

#[test]
fn podman_errors_are_short_and_explain_missing_gpus() {
    struct Failing(&'static str);
    impl Podman for Failing {
        fn output(&self, _: &[&str]) -> Result<CmdOutput> {
            Ok(CmdOutput { code: 125, stdout: String::new(), stderr: self.0.into() })
        }
        fn status(&self, _: &[&str]) -> Result<i32> {
            Ok(125)
        }
        fn available(&self) -> bool {
            true
        }
    }
    let message = |stderr| Failing(stderr).checked(&[], "failed to start").unwrap_err().to_string();
    assert_eq!(message("time=1 msg=\"cleanup\"\nError: no network\n"), "failed to start: Error: no network");
    assert_eq!(message("no such image\n"), "failed to start: no such image");
    assert!(message("Error: unresolvable CDI devices nvidia.com/gpu=all").contains("nvidia-ctk cdi generate"));
}
