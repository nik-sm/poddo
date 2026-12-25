//! Each invocation starts without HOME, Podman or a sandbox configuration.
#![expect(clippy::disallowed_macros, reason = "literal JSON fixtures in assertions")]
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use podly_db::{Change, Database, Outcome};
use serde_json::{Value, json};

fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_podly"));
    cmd.env_clear().env("PATH", "").current_dir(root).arg("db");
    cmd
}

fn run(root: &Path, args: &[&str], input: &[u8], code: i32) -> Output {
    let mut p =
        cli(root).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    p.stdin.take().unwrap().write_all(input).unwrap();
    let out = p.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
    if matches!(code, 1 | 2) {
        assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{out:?}");
    } else if code != 3 || args.contains(&"--json") {
        assert!(out.stderr.is_empty(), "{out:?}");
    }
    out
}

fn result(root: &Path, args: &[&str], code: i32) -> Value {
    let mut args = args.to_vec();
    args.push("--json");
    let out = run(root, &args, &[], code);
    assert!(!out.stdout.contains(&0x1b));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn initialize_existing_mount_point_and_validate_visible_history() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let created = result(root, &["init", "."], 0);
    let id = created["database"].as_str().unwrap();
    assert_eq!(created, json!({"database":id, "version":format!("{id}:0")}));
    assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    assert!(root.join("attempts").is_dir());
    run(root, &["init", "."], &[], 1);
    let mut db = Database::open(root.join("data")).unwrap();
    let a = db.snapshot().unwrap().prepare([Change::Put(vec![255], b"secret".to_vec())]).unwrap();
    assert_eq!(db.commit(&a).unwrap(), Outcome::Committed);
    let v = format!("{id}:1");
    assert_eq!(result(root, &["status", ".", "--id", id], 0), json!({"database":id,"version":v,"keys":1}));
    assert_eq!(result(root, &["get", ".", "absent"], 3), json!({"version":v,"value":null}));
    assert_eq!(result(root, &["get", ".", "--key-hex", "ff"], 0), json!({"version":v,"value":"secret"}));
    assert_eq!(result(root, &["list", "."], 0), json!({"version":v,"entries":[{"key":{"hex":"ff"}}]}));
    assert_eq!(
        result(root, &["history", "."], 0),
        json!({"version":v,"commits":[{"revision":"1","puts":1,"deletes":0}]})
    );
    assert_eq!(
        result(root, &["check", "."], 0),
        json!({"version":v,"scope":"visible_prefix","later_commits_possible":true})
    );
    assert!(String::from_utf8_lossy(&run(root, &["check", "."], &[], 0).stdout).contains("Later commits may exist"));
    fs::write(root.join("data/1"), "corrupt-secret").unwrap();
    let out = run(root, &["check", ".", "--json"], &[], 1);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("secret"));
}

#[test]
fn init_refuses_unrelated_contents_and_reopen_detects_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let id = result(root, &["init", "x"], 0)["database"].clone();
    run(root, &["init", "."], &[], 1);
    fs::rename(root.join("x"), root.join("original")).unwrap();
    result(root, &["init", "x"], 0);
    run(root, &["status", "x", "--id", id.as_str().unwrap()], &[], 1);
    run(root, &["get", "x", "secret", "--raw", "--json"], &[], 2);
}

fn transaction(root: &Path, name: &str, changes: &[u8], extra: &[&str], code: i32) -> Value {
    let mut args = vec!["transaction", ".", "--json", "--attempt", name];
    args.extend_from_slice(extra);
    serde_json::from_slice(&run(root, &args, changes, code).stdout).unwrap()
}

#[test]
fn guard_exact_snapshot_and_keep_receipts_distinct() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let init = result(root, &["init", "."], 0);
    let version = init["version"].as_str().unwrap();
    let guard = ["--if-version", version, "--prepare-only"];
    let batch = br#"[{"put":["A","1"]},{"put":["B","0"]}]"#;
    let expected = |name, outcome| json!({"attempt":name, "base": version, "target":"1", "outcome":outcome});
    for name in ["a", "b"] {
        assert_eq!(transaction(root, name, batch, &guard, 0), expected(name, "prepared"));
        assert_eq!(result(root, &["resolve", ".", name], 5), expected(name, "unknown"));
    }
    assert_eq!(result(root, &["resolve", ".", "b", "--retry"], 0), expected("b", "committed"));
    assert_eq!(result(root, &["resolve", ".", "b", "--retry"], 0), expected("b", "committed"));
    assert_eq!(result(root, &["resolve", ".", "a", "--retry"], 4), expected("a", "conflict"));
    let v = format!("{}:1", init["database"].as_str().unwrap());
    let mismatch = transaction(root, "old", batch, &guard, 6);
    assert_eq!(mismatch, json!({"outcome":"version_mismatch", "version":v}));
    assert!(!root.join("attempts/old.attempt").exists());
    // An independent reader can lag behind the caller's guarded snapshot.
    let ahead = format!("{}:2", init["database"].as_str().unwrap());
    let behind = transaction(root, "future", batch, &["--if-version", &ahead], 6);
    assert_eq!(behind, mismatch);
    assert!(!root.join("attempts/future.attempt").exists());
    assert_eq!(
        result(root, &["list", ".", "--values"], 0),
        json!({"version":v,"entries":[{"key":"A","value":"1"},{"key":"B","value":"0"}]})
    );
    assert_eq!(result(root, &["put", ".", "B", "1", "--if-version", &v, "--attempt", "change"], 0)["target"], "2");
    assert_eq!(result(root, &["delete", ".", "B", "--attempt", "del"], 0)["target"], "3");
    assert_eq!(result(root, &["get", ".", "B"], 3)["value"], Value::Null);
}

#[test]
fn binary_empty_and_control_bytes_round_trip_without_terminal_escapes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    result(root, &["init", "."], 0);
    let data = b"\0\n\xff\x1b";
    run(root, &["put", ".", "--key-hex", "ff00", "--attempt", "p1", "--stdin"], data, 0);
    assert_eq!(run(root, &["get", ".", "--key-hex", "FF00", "--raw"], &[], 0).stdout, data);
    assert_eq!(result(root, &["get", ".", "--key-hex", "ff00"], 0)["value"], json!({"hex":"000aff1b"}));
    transaction(
        root,
        "p2",
        br#"[{"put":["",""]},{"put":[{"hex":"00"},{"hex":"1b0a"}]},{"delete":{"hex":"ff00"}}]"#,
        &[],
        0,
    );
    assert_eq!(
        result(root, &["list", ".", "--values"], 0)["entries"],
        json!([{"key":"","value":""},{"key":"\0","value":"\x1b\n"}])
    );
    assert!(!run(root, &["list", ".", "--values"], &[], 0).stdout.contains(&0x1b));
    assert!(run(root, &["get", ".", "", "--raw"], &[], 0).stdout.is_empty());
    assert!(run(root, &["get", ".", "--key-hex", "ff00", "--raw"], &[], 3).stdout.is_empty());
    run(root, &["put", ".", "name", "two\nlines"], &[], 0);
    assert_eq!(run(root, &["get", ".", "name"], &[], 0).stdout, b"two\nlines\n");
    assert!(run(root, &["get", ".", "absent"], &[], 3).stdout.is_empty());
    run(root, &["--json", "get", ".", "", "--raw"], &[], 2);
}

#[test]
fn malformed_input_never_echoes_secrets_or_creates_an_attempt() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    result(root, &["init", "."], 0);
    for input in [
        "[]",
        "not-secret",
        r#"[{"secret": "x"}]"#,
        r#"[{"put":["a","secret"],"delete":"b"}]"#,
        r#"[{"delete":"a","delete":"secret"}]"#,
        r#"[{"delete":["podly"]}]"#,
        r#"[{"put":["a",{"hex":"ff","other":"secret"}]}]"#,
        r#"[{"put":["a",{"hex":"fd","hex":"ff"}]}]"#,
        r#"[{"put":["a",{"hex":"f"}]}]"#,
        r#"[{"delete":"a"},{"put":[{"hex":"61"},"secret"]}]"#,
        r#"[{"delete":"secret"}] []"#,
    ] {
        let out = run(root, &["transaction", ".", "--attempt", "bad", "--json"], input.as_bytes(), 1);
        assert!(!String::from_utf8_lossy(&out.stderr).contains("secret"));
    }
    for (args, code) in [
        (vec!["put", ".", "k", "secret", "--secret"], 2),
        (vec!["put", ".", "k", "secret", "extra-secret", "--attempt", "n"], 2),
        (vec!["put", ".", "k", "secret", "--attempt", "n", "--stdin"], 2),
        (vec!["put", ".", "k", "secret", "--attempt", "n", "--if-version", "secret"], 1),
        (vec!["delete", ".", "secret", "--attempt", "n", "--key-hex"], 1),
    ] {
        let out = run(root, &args, &[], code);
        assert!(!String::from_utf8_lossy(&out.stderr).contains("secret"));
    }
    assert_eq!(root.join("attempts").read_dir().unwrap().count(), 0);
}

#[test]
fn recovery_names_cannot_publish_through_a_path_alias() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("mount")).unwrap();
    symlink("mount", root.join("alias")).unwrap();
    result(root, &["init", "alias/"], 0);
    result(root, &["init", "other"], 0);
    let put = |name: &str| {
        run(root, &["put", "alias", "x", "secret", "--attempt", name], &[], 1);
    };
    for name in ["../data/1", "/abs", "a/b", "1.attempt", ".", ".."] {
        put(name);
    }
    run(root, &["put", "mount", "x", "secret", "--attempt=--help"], &[], 1);
    run(root, &["init", "alias/data/1"], &[], 1);
    let dir = root.join("mount/attempts");
    fs::rename(&dir, root.join("original")).unwrap();
    for db in ["data", "../other/data"] {
        symlink(db, &dir).unwrap();
        put("1");
        fs::remove_file(&dir).unwrap();
    }
    fs::rename(root.join("original"), &dir).unwrap();
    symlink("../data/1", dir.join("1.attempt")).unwrap();
    put("1");
    run(root, &["resolve", "mount", "1", "--retry"], &[], 1);
    for path in ["mount/data", "other/data"] {
        assert_eq!(root.join(path).read_dir().unwrap().count(), 1);
    }
    // Even when invoked from within the data directory, the name stays
    // under the selected root's attempts directory.
    result(&root.join("mount/data"), &["put", "..", "x", "v", "--attempt", "ok"], 0);
    let saved = dir.join("ok.attempt");
    assert_eq!(saved.metadata().unwrap().mode() & 0o077, 0);
    let bytes = fs::read(&saved).unwrap();
    put("ok");
    assert_eq!(bytes, fs::read(&saved).unwrap());
    fs::write(root.join("other/attempts/foreign.attempt"), &bytes).unwrap();
    run(root, &["resolve", "other", "foreign", "--retry"], &[], 1);
    fs::write(dir.join("bad.attempt"), b"secret").unwrap();
    let bad = run(root, &["resolve", "mount", "bad", "--retry"], &[], 1);
    assert!(!String::from_utf8_lossy(&bad.stderr).contains("secret"));
    assert_eq!(result(root, &["status", "other"], 0)["keys"], 0);
}

#[test]
fn interrupted_save_never_publishes_a_partial_recovery_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    result(root, &["init", "."], 0);
    // Limit file size in the child alone. Either SIGXFSZ or a short write
    // error interrupts the first file, before commit may be called.
    let out = Command::new("sh")
        .current_dir(root)
        .args([
            "-c",
            r#"ulimit -f 1 && exec "$@""#,
            "sh",
            env!("CARGO_BIN_EXE_podly"),
            "db",
            "put",
            ".",
            "k",
            &"x".repeat(8192),
            "--attempt",
            "partial",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let file = root.join("attempts/partial.attempt");
    assert!(!file.exists());
    let private = root.join("attempts").read_dir().unwrap().next().unwrap().unwrap().path();
    assert!(private.file_name().unwrap().to_str().unwrap().starts_with(".private-"));
    let prefix = fs::read(&private).unwrap();
    assert!(!prefix.is_empty() && prefix.len() < 8192);
    run(root, &["resolve", ".", "partial", "--retry"], &[], 1);
    assert_eq!(fs::read(private).unwrap(), prefix);
    // An old interrupted save from the earlier format also fails closed.
    fs::write(&file, &prefix).unwrap();
    run(root, &["resolve", ".", "partial", "--retry"], &[], 1);
    run(root, &["put", ".", "k", "new", "--attempt", "partial"], &[], 1);
    assert_eq!(fs::read(file).unwrap(), prefix);
    assert_eq!(result(root, &["history", "."], 0)["commits"], json!([]));
}

const OPEN: &[u8] = br#"[{"put":["A","1"]},{"put":["B","0"]}]"#;
const TRANSFER: &[u8] = br#"[{"put":["A","0"]},{"put":["B","1"]}]"#;

fn prepare_transfers(root: &Path) -> String {
    result(root, &["init", "."], 0);
    transaction(root, "opening", OPEN, &[], 0);
    let view = result(root, &["list", ".", "--values"], 0);
    assert_eq!(view["entries"], json!([{"key":"A","value":"1"},{"key":"B","value":"0"}]));
    let version = view["version"].as_str().unwrap();
    for name in ["first", "second"] {
        transaction(root, name, TRANSFER, &["--if-version", version, "--prepare-only"], 0);
    }
    version.to_string()
}

#[test]
fn independent_submitters_race_for_the_same_revision() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    prepare_transfers(root);
    let start =
        |name| cli(root).args(["resolve", ".", name, "--retry", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    let a = start("first");
    let b = start("second");
    let mut codes = vec![];
    for (name, child) in [("first", a), ("second", b)] {
        let output = child.wait_with_output().unwrap();
        let code = output.status.code().unwrap();
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result(root, &["resolve", ".", name], code), answer);
        codes.push(code);
    }
    codes.sort();
    assert_eq!(codes, [0, 4]);
    assert_eq!(
        result(root, &["list", ".", "--values"], 0)["entries"],
        json!([{"key":"A","value":"0"},{"key":"B","value":"1"}])
    );
    assert_eq!(result(root, &["history", "."], 0)["commits"].as_array().unwrap().len(), 2);
}

#[test]
fn kill_issuer_with_reply_blocked_then_recover_after_reversal() {
    use std::{
        os::{fd::OwnedFd, unix::net::UnixStream},
        time::{Duration, Instant},
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let base = prepare_transfers(root);
    // Saturate stdout before spawning, so no reply can reach a reader.
    // The saved attempt and the library's resolve form the publication barrier.
    let (_reader, mut writer) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    let full = writer.write_all(&vec![0; 8 * 1024 * 1024]).unwrap_err();
    assert_eq!(full.kind(), std::io::ErrorKind::WouldBlock);
    writer.set_nonblocking(false).unwrap();
    let mut issuer =
        cli(root).args(["resolve", ".", "first", "--retry", "--json"]).stdout(OwnedFd::from(writer)).spawn().unwrap();
    let db = Database::open(root.join("data")).unwrap();
    let saved = podly_db::Attempt::load(root.join("attempts/first.attempt")).unwrap();
    let start = Instant::now();
    while db.resolve(&saved).unwrap() != Outcome::Committed {
        assert!(issuer.try_wait().unwrap().is_none());
        if start.elapsed() > Duration::from_secs(10) {
            let _ = issuer.kill();
            let _ = issuer.wait();
            panic!("publication timeout");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    issuer.kill().unwrap();
    assert!(!issuer.wait().unwrap().success());
    transaction(root, "reverse", OPEN, &[], 0);
    result(root, &["delete", ".", "B", "--attempt", "remove"], 0);
    result(root, &["put", ".", "B", "0", "--attempt", "restore"], 0);
    let before = result(root, &["list", ".", "--values"], 0);
    assert_eq!(before["entries"], json!([{"key":"A","value":"1"},{"key":"B","value":"0"}]));
    for (name, code, outcome) in [("first", 0, "committed"), ("second", 4, "conflict")] {
        let expected = json!({"attempt":name,"base":base,"target":"2","outcome":outcome});
        assert_eq!(result(root, &["resolve", ".", name], code), expected);
        assert_eq!(result(root, &["resolve", ".", name, "--retry"], code), expected);
    }
    assert_eq!(result(root, &["list", ".", "--values"], 0), before);
}

#[test]
fn show_database_help_without_echoing_invalid_input() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run(tmp.path(), &[], &[], 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("resolve"));
    let error = Command::new(env!("CARGO_BIN_EXE_podly")).args(["help", "db", "put", "secret"]).output().unwrap();
    assert_eq!(error.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&error.stderr).contains("secret"));
    for (args, expected) in [
        (&["put", ".", "secret"][..], "missing <VALUE>"),
        (&["put", ".", "k", "secret", "--stdin"], "[VALUE]"),
        (&["put", ".", "k", "secret", "secret"], "too many arguments"),
        (&["put", ".", "k", "--secret"], "unknown option"),
        (&["put", ".", "k", "--secret", "--atempt", "secret"], "unknown option"),
        (&["set", ".", "k", "secret"], "`podly db put`"),
        (&["secret"], "podly db --help"),
    ] {
        let out = run(tmp.path(), args, &[], 2);
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(text.contains(expected) && !text.contains("secret"), "{args:?}: {text}");
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn competing_requests_cannot_overwrite_a_single_recovery_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    result(root, &["init", "."], 0);
    let start = |value| {
        cli(root)
            .args(["put", ".", "order", value, "--attempt", "same", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let a = start("first");
    let b = start("second");
    let mut winner = None;
    for (value, child) in [("first", a), ("second", b)] {
        let out = child.wait_with_output().unwrap();
        if out.status.success() {
            assert!(winner.replace(value).is_none());
        } else {
            assert_eq!(out.status.code(), Some(1));
            assert!(out.stdout.is_empty());
        }
    }
    assert_eq!(result(root, &["resolve", ".", "same", "--retry"], 0)["target"], "1");
    assert_eq!(result(root, &["get", ".", "order"], 0)["value"], winner.unwrap());
}

#[test]
fn an_expected_id_rejects_even_a_matching_recovery_name_after_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let init = result(root, &["init", "db"], 0);
    let id = init["database"].as_str().unwrap();
    let prepare = ["put", "db", "A", "1", "--attempt", "first", "--prepare-only"];
    result(root, &prepare, 0);
    fs::rename(root.join("db"), root.join("old")).unwrap();
    result(root, &["init", "db"], 0);
    result(root, &prepare, 0);
    run(root, &["resolve", "db", "first", "--id", id, "--retry"], &[], 1);
    run(root, &["delete", "db", "A", "--if-version", init["version"].as_str().unwrap(), "--attempt", "wrong"], &[], 1);
    assert_eq!(result(root, &["history", "db"], 0)["commits"], json!([]));
    assert!(!root.join("db/attempts/wrong.attempt").exists());
    assert_eq!(result(root, &["resolve", "old", "first", "--id", id, "--retry"], 0)["target"], "1");
}

#[test]
fn generated_names_recover_the_exact_saved_attempt_across_invocations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    result(root, &["init", "./inventory"], 0);
    let put = result(root, &["put", "./inventory", "apples", "12"], 0);
    let name = put["attempt"].as_str().unwrap();
    let saved = podly_db::Attempt::load(root.join(format!("inventory/attempts/{name}.attempt"))).unwrap();
    assert_eq!(name, format!("{:032x}", u128::from_be_bytes(saved.id())));
    assert_eq!(result(root, &["resolve", "./inventory", name, "--retry"], 0), put);

    let batch = run(root, &["transaction", "./inventory", "--prepare-only", "--json"], OPEN, 0);
    let prepared: Value = serde_json::from_slice(&batch.stdout).unwrap();
    let pending = prepared["attempt"].as_str().unwrap();
    assert_ne!(pending, name);
    assert_eq!(prepared["outcome"], "prepared");
    assert_eq!(result(root, &["resolve", "./inventory", pending], 5)["attempt"], pending);

    let delete = run(root, &["delete", "./inventory", "apples"], &[], 0);
    let text = String::from_utf8(delete.stdout).unwrap();
    let deleted = text.lines().find_map(|line| line.strip_prefix("Attempt ")).unwrap();
    assert_eq!(result(root, &["resolve", "./inventory", deleted], 0)["outcome"], "committed");
    assert_eq!(result(root, &["resolve", "./inventory", pending, "--retry"], 4)["attempt"], pending);
    assert_eq!(result(root, &["resolve", "./inventory", name], 0), put);
}

#[test]
fn broken_reply_reports_generated_name_without_echoing_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    result(root, &["init", "."], 0);
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = cli(root).args(["put", ".", "private-key", "private-value", "--json"]).stdout(writer).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let diagnostic = String::from_utf8(out.stderr).unwrap();
    assert!(!diagnostic.contains("private"));
    let entry = root.join("attempts").read_dir().unwrap().next().unwrap().unwrap();
    let path = entry.path();
    let name = path.file_stem().unwrap().to_str().unwrap();
    assert!(diagnostic.contains(name));
    assert_eq!(result(root, &["resolve", ".", name], 0)["outcome"], "committed");
}
