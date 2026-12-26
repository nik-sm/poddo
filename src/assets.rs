use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

pub const TASK_SPEC_MD: &str = include_str!("../docs/task-spec.md");

pub const GLOBAL_DEFAULTS: &[(&str, &str)] = &[
    ("allowlist.txt", include_str!("../allowlist.default")),
    ("env.txt", include_str!("../env.default")),
    ("podman-options.txt", include_str!("../podman-options.default")),
];

pub const PROJECT_TEMPLATES: &[(&str, &str)] = &[
    ("env.txt.example", include_str!("../templates/env.txt.example")),
    ("volumes.txt", include_str!("../templates/volumes.txt")),
    ("Containerfile.example", include_str!("../templates/Containerfile.example")),
    ("cluster_config.toml.example", include_str!("../templates/cluster_config.toml.example")),
];

const BUNDLED_FILES: &[(&str, &str, bool)] = &[
    ("Containerfile", include_str!("../Containerfile"), false),
    ("Containerfile.proxy", include_str!("../Containerfile.proxy"), false),
    ("squid.conf", include_str!("../squid.conf"), false),
    ("entrypoint.sh", include_str!("../entrypoint.sh"), true),
    ("defaults/zshrc", include_str!("../defaults/zshrc"), false),
    ("defaults/tmux.conf", include_str!("../defaults/tmux.conf"), false),
];

/// Only files baked into each image count. squid.conf is mounted at runtime.
pub(crate) fn image_checksum(proxy: bool) -> String {
    let mut hash = crc32fast::Hasher::new();
    for &(name, body, executable) in BUNDLED_FILES {
        if name != "squid.conf" && (name == "Containerfile.proxy") == proxy {
            hash.update(name.as_bytes());
            hash.update(&[u8::from(executable)]);
            hash.update(body.as_bytes());
        }
    }
    format!("{:08x}", hash.finalize())
}

/// Materializes embedded image build and proxy assets into `$STATE_DIR/assets/<hash>/`.
///
/// Places files under `state_dir` (inside `$HOME`) rather than `/tmp` or `$TMPDIR`,
/// because Podman Machine on macOS often cannot bind-mount `/var/folders/...`.
pub fn materialize(state_dir: &Path) -> Result<PathBuf> {
    let mut hasher = crc32fast::Hasher::new();
    for (rel, body, _) in BUNDLED_FILES {
        hasher.update(rel.as_bytes());
        hasher.update(body.as_bytes());
    }
    let hash = hasher.finalize();

    let assets_root = state_dir.join("assets");
    let dir = assets_root.join(format!("{hash:08x}"));
    if dir.join(".ready").exists() {
        return Ok(dir);
    }

    fs::create_dir_all(&assets_root)?;
    let staging = tempfile::tempdir_in(&assets_root)?;
    let tmp = staging.path();
    fs::create_dir(tmp.join("defaults"))?;

    for (rel, body, executable) in BUNDLED_FILES {
        let dst = tmp.join(rel);
        fs::write(&dst, body).with_context(|| format!("write {}", dst.display()))?;
        if *executable {
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o755))
                .with_context(|| format!("chmod {}", dst.display()))?;
        }
    }
    fs::write(tmp.join(".ready"), b"ok\n")?;

    match fs::rename(tmp, &dir) {
        Ok(()) => {
            let _ = staging.keep();
        }
        Err(_) if dir.exists() => {} // Another process published the same assets.
        Err(e) => return Err(e).with_context(|| format!("materialize assets to {}", dir.display())),
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn materialize_writes_assets_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let d1 = materialize(tmp.path()).unwrap();
        let d2 = materialize(tmp.path()).unwrap();
        assert_eq!(d1, d2);
        assert!(d1.join("Containerfile").exists());
        assert!(d1.join("squid.conf").exists());
        assert!(d1.join("defaults/zshrc").exists());
    }
}
