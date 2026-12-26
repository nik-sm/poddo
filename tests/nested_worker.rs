//! Only verification/check-nested.py supplies this private store.
//! No production CLI switch can delegate work to a host engine.
#![cfg(target_os = "linux")]

use std::{
    env,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

use anyhow::{Result, ensure};
use podly::{
    runner::OsPodman,
    worker::{WorkerConfig, run_worker},
};

#[test]
#[ignore = "requires verification/check-nested.py and a disposable local Podman store"]
fn private_engine() -> Result<()> {
    let root = env::current_dir()?;
    let binary = PathBuf::from(env::var("PODLY_BIN")?);
    ensure!(env::var("PODLY_NESTED_FIXTURE")? == root.to_string_lossy());
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(libc::SIGTERM, stop.clone())?;
    let cfg = WorkerConfig {
        instance_prefix: Some("fixture".into()),
        supervisor_exe: binary,
        ram_gb: 8,
        ..WorkerConfig::with_defaults("oak".into(), root.join("mb"), root.join("scratch"))
    };
    run_worker(cfg, Some(Arc::new(OsPodman)), stop)
}
