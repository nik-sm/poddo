//! Private mounts for cooperative tasks. The registered sandbox must not
//! bind aliases of either protected tree (including writable ancestors).
//! This is not a security boundary against a hostile same-uid peer.
use std::{ffi::CString, fs, io, os::unix::ffi::OsStrExt, path::Path, ptr};

use anyhow::{Context, Result, ensure};

fn success(rc: libc::c_int) -> io::Result<()> {
    if rc == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

// The worker may have inherited descriptors from a launcher. Only script
// stdin and provisional stdout/stderr are intended to cross this exec.
fn close_on_exec() -> Result<()> {
    for entry in fs::read_dir("/proc/self/fd")? {
        let fd: i32 = entry?.file_name().to_str().context("invalid file descriptor")?.parse()?;
        if fd > 2 {
            // SAFETY: set the close-on-exec flag only, without taking ownership.
            success(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
        }
    }
    Ok(())
}

fn hide(dir: &Path) -> Result<()> {
    let path = CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: all strings are NUL terminated and valid for this syscall.
    success(unsafe {
        libc::mount(
            c"none".as_ptr(),
            path.as_ptr(),
            c"tmpfs".as_ptr(),
            libc::MS_RDONLY | libc::MS_NODEV | libc::MS_NOSUID | libc::MS_NOEXEC,
            c"size=4k,mode=000".as_ptr().cast(),
        )
    })
    .with_context(|| format!("mask {}", dir.display()))
}

/// Private mounts, and for ordinary jobs also process IDs, with this one
/// UID and GID mapped to themselves. For nested jobs Podman already supplied
/// a user namespace and its mappings.
fn new_namespaces(nested: bool) -> Result<()> {
    // SAFETY: plain system calls that only alter this process.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let flags = if nested { 0 } else { libc::CLONE_NEWUSER | libc::CLONE_NEWPID };
    success(unsafe { libc::unshare(flags | libc::CLONE_NEWNS) }).context("create private job mounts")?;
    if !nested {
        for (file, map) in
            [("uid_map", format!("{uid} {uid} 1")), ("setgroups", "deny".into()), ("gid_map", format!("{gid} {gid} 1"))]
        {
            fs::write(Path::new("/proc/self").join(file), map).context("set up the job's user namespace")?;
        }
    }
    // SAFETY: all mount pointers are either valid strings or unused.
    success(unsafe {
        libc::mount(ptr::null(), c"/".as_ptr(), ptr::null(), libc::MS_REC | libc::MS_PRIVATE, ptr::null())
    })
    .context("isolate job mount propagation")
}

/// Try in a child, because a failure can come too late to undo. Ubuntu lets
/// programs create a user namespace but then denies them any rights in it.
fn namespaces_work() -> Result<bool> {
    // SAFETY: this process has a single thread, and the child only exits.
    let child = unsafe { libc::fork() };
    success(child)?;
    if child == 0 {
        let failed = new_namespaces(false).is_err();
        unsafe { libc::_exit(failed.into()) };
    }
    let mut status = 0;
    success(unsafe { libc::waitpid(child, &raw mut status, 0) })?;
    Ok(status == 0)
}

/// Called only in the dedicated single-threaded supervisor.
/// Returns whether the next child starts a PID namespace of its own.
pub(super) fn enter(mailbox: &Path, registered: bool, nested: bool) -> Result<bool> {
    close_on_exec()?;
    // Tests and the demo run without a sandbox, also where this is not
    // allowed. Jobs of registered workers never start without it.
    if !registered && !nested && !namespaces_work()? {
        return Ok(false);
    }
    new_namespaces(nested)?;
    if registered {
        ensure!(mailbox == Path::new("/mailbox"), "unexpected registered mailbox");
    }
    if registered {
        // Give each job its own /tmp, in its scratch folder. Its own path is
        // too long for the sockets that some programs create there.
        // SAFETY: constant paths. The helper runs in the job's folder.
        success(unsafe { libc::mount(c"tmp".as_ptr(), c"/tmp".as_ptr(), ptr::null(), libc::MS_BIND, ptr::null()) })
            .context("give the job its own /tmp")?;
    }
    hide(mailbox)?;
    Ok(!nested)
}

/// Show the job only its own processes. A container that masks parts of
/// /proc forbids this, as when a worker runs inside another container. The
/// job then still sees the worker's processes but cannot signal them.
pub(super) fn fresh_proc() {
    let flags = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    // SAFETY: constant strings, no data.
    unsafe {
        libc::mount(c"proc".as_ptr(), c"/proc".as_ptr(), c"proc".as_ptr(), flags, ptr::null());
    }
}
