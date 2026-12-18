use std::{
    ffi::CString,
    fs,
    io::Read,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};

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
        if !self.output(&["version"])?.success() {
            bail!("podman does not answer (on macOS: podman machine start)");
        }
        Ok(())
    }

    fn checked(&self, args: &[&str], context: &str) -> Result<CmdOutput> {
        let out = self.output(args)?;
        if !out.success() {
            bail!("{context}: {}", out.stderr.trim());
        }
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

    fn running(&self, container: &str) -> bool {
        self.inspect("container", "{{.State.Running}}", container).as_deref() == Some("true")
    }

    fn container_label(&self, container: &str, label: &str) -> Option<String> {
        self.inspect("container", &format!("{{{{index .Config.Labels \"{label}\"}}}}"), container)
    }
}

pub struct OsPodman;

fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    })
}

impl Podman for OsPodman {
    fn output(&self, args: &[&str]) -> Result<CmdOutput> {
        let out = Command::new("podman")
            .args(args)
            .output()
            .with_context(|| format!("failed to run `podman {}`", args.join(" ")))?;
        Ok(CmdOutput {
            code: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    fn output_with_timeout(&self, args: &[&str], timeout: Duration) -> Result<CmdOutput> {
        let mut child = Command::new("podman")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to spawn `podman {}`", args.join(" ")))?;
        let (t_out, t_err) = (spawn_pipe_reader(child.stdout.take()), spawn_pipe_reader(child.stderr.take()));
        let start = Instant::now();
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if start.elapsed() >= timeout {
                let _ = child.kill();
                let _ = child.wait();
                let _ = (t_out.join(), t_err.join());
                bail!("command `podman {}` timed out after {}s", args.join(" "), timeout.as_secs());
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        Ok(CmdOutput {
            code: status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned(),
            stderr: String::from_utf8_lossy(&t_err.join().unwrap_or_default()).into_owned(),
        })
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

pub fn cpu_isa() -> String {
    if let Ok(text) = fs::read_to_string("/proc/cpuinfo") {
        let flags = text.lines().find(|l| l.starts_with("flags")).unwrap_or("");
        for isa in ["avx512bw", "avx512f", "avx2", "avx", "sse4_2"] {
            if flags.split_whitespace().any(|f| f == isa) {
                return if isa.starts_with("avx512") { "avx512".into() } else { isa.into() };
            }
        }
    }
    std::env::consts::ARCH.into()
}

#[allow(unsafe_code)]
pub fn load_1m() -> f64 {
    let mut avg = [0.0f64; 3];
    if unsafe { libc::getloadavg(avg.as_mut_ptr(), 3) } >= 1 { (avg[0] * 100.0).round() / 100.0 } else { 0.0 }
}

#[allow(unsafe_code)]
pub fn mem_gb() -> (u64, u64) {
    if let Ok(text) = fs::read_to_string("/proc/meminfo") {
        let gb = |key: &str| {
            let value = text.lines().filter_map(|line| line.split_once(':')).rfind(|(k, _)| k.trim() == key)?.1;
            let kb = value.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            Some(kb / (1024 * 1024))
        };
        let total = gb("MemTotal").unwrap_or_default().max(1);
        let available = gb("MemAvailable").or_else(|| gb("MemFree")).unwrap_or_default();
        return (total, available);
    }
    #[cfg(target_os = "macos")]
    {
        let (mut mem, mut len) = (0u64, std::mem::size_of::<u64>());
        if unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                std::ptr::from_mut(&mut mem).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } == 0
        {
            let gb = (mem / (1024 * 1024 * 1024)).max(1);
            return (gb, gb / 2);
        }
    }
    (8, 4)
}

#[allow(unsafe_code)]
pub fn statvfs_free_gb(path: &Path) -> Result<u64> {
    let probe = if path.exists() { path } else { path.parent().unwrap_or(Path::new("/")) };
    let cpath =
        CString::new(probe.as_os_str().as_bytes()).with_context(|| format!("invalid path {}", probe.display()))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("statvfs failed for {}", probe.display()));
    }
    let bytes = u128::from(st.f_bavail) * u128::from(st.f_frsize);
    Ok(u64::try_from(bytes / (1024 * 1024 * 1024)).unwrap_or(u64::MAX))
}
