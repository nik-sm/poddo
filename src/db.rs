//! The CLI owns the two-directory layout. Only Podly DB opens records.
use std::{
    fs,
    io::{self, IsTerminal, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use podly_db::{Change, Database, DatabaseId, Version, check_external_path};
use serde::{Deserialize, Serialize};

mod write;

#[derive(Debug, Args)]
pub struct DbArgs {
    /// Emit one JSON object on stdout
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Command,
}

impl DbArgs {
    pub(crate) fn only_prints(&self) -> bool {
        use Command::{Check, Get, History, List, Status};
        matches!(self.cmd, Check(_) | Get { .. } | History(_) | List { .. } | Status(_))
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create data and attempts under a new or empty directory
    Init {
        #[arg(value_name = "DB_DIR")]
        path: PathBuf,
    },
    /// Show the database ID, visible version and key count
    Status(Store),
    /// Validate the visible prefix. Later commits may exist
    Check(Store),
    /// Show put and delete counts for each visible commit
    History(Store),
    /// Print the value of a key (exit 3 if absent)
    Get {
        #[command(flatten)]
        store: Store,
        #[command(flatten)]
        key: Key,
        /// Write the exact bytes, without a final newline
        #[arg(long, conflicts_with = "json")]
        raw: bool,
    },
    /// List keys in byte order from one snapshot
    List {
        #[command(flatten)]
        store: Store,
        /// Include values, which may contain secrets
        #[arg(long)]
        values: bool,
    },
    /// Put UTF-8 text or read exact value bytes with --stdin
    Put {
        #[command(flatten)]
        proposal: write::Proposal,
        #[command(flatten)]
        key: Key,
        /// UTF-8 value (visible in process listings and shell history)
        #[arg(required_unless_present = "stdin", conflicts_with = "stdin")]
        value: Option<String>,
        /// Read the value from stdin, including any trailing newline
        #[arg(long)]
        stdin: bool,
    },
    /// Delete a key, even if absent
    Delete {
        #[command(flatten)]
        proposal: write::Proposal,
        #[command(flatten)]
        key: Key,
    },
    /// Apply a JSON array of changes from stdin atomically
    #[command(after_help = r#"Example input: [{"put":["A","0"]},{"put":["B",{"hex":"01"}]},{"delete":"X"}]
Use UTF-8 strings or {"hex":"..."} for keys and values. Each key must be unique."#)]
    Transaction(write::Proposal),
    /// Look up a saved attempt without resubmitting it
    Resolve {
        #[command(flatten)]
        store: Store,
        /// Attempt name printed by a write or supplied with --attempt
        name: String,
        /// Submit this exact attempt again at its original base
        #[arg(long)]
        retry: bool,
    },
}

#[derive(Debug, Args)]
struct Store {
    /// Database root containing data/ and attempts/
    #[arg(value_name = "DB_DIR")]
    path: PathBuf,
    /// Require this 32-digit hexadecimal database ID
    #[arg(long)]
    id: Option<String>,
}

impl Store {
    fn open(&self) -> Result<Database> {
        let data = self.path.join("data");
        match &self.id {
            Some(id) => Database::reopen(data, parse_id(id)?),
            None => Database::open(data),
        }
        .context("cannot open database")
    }
}

#[derive(Debug, Args)]
struct Key {
    /// UTF-8 key, or hex digits with --key-hex
    key: String,
    /// Decode KEY as hexadecimal bytes
    #[arg(long)]
    key_hex: bool,
}

impl Key {
    fn decode(self) -> Result<Vec<u8>> {
        if self.key_hex { unhex(&self.key) } else { Ok(self.key.into_bytes()) }
    }
}

fn parse_id(id: &str) -> Result<DatabaseId> {
    ensure!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()), "expected 32 hexadecimal database ID digits");
    Ok(u128::from_str_radix(id, 16)?.to_be_bytes())
}

fn unhex(s: &str) -> Result<Vec<u8>> {
    ensure!(
        s.len().is_multiple_of(2) && s.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected pairs of hexadecimal digits"
    );
    s.as_bytes().as_chunks::<2>().0.iter().map(|pair| Ok(u8::from_str_radix(str::from_utf8(pair)?, 16)?)).collect()
}

fn token(v: Version) -> String {
    format!("{:032x}:{}", u128::from_be_bytes(v.database()), v.revision())
}

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Bytes {
    Text(String),
    Hex { hex: String },
}

impl std::fmt::Display for Bytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(s) => write!(f, "{s:?}"),
            Self::Hex { hex } => write!(f, "0x{hex}"),
        }
    }
}

fn bytes(data: &[u8]) -> Bytes {
    match str::from_utf8(data) {
        Ok(text) => Bytes::Text(text.into()),
        Err(_) => {
            use std::fmt::Write;
            let mut hex = String::with_capacity(data.len() * 2);
            for b in data {
                // Formatting into a String is infallible.
                let _ = write!(hex, "{b:02x}");
            }
            Bytes::Hex { hex }
        }
    }
}

#[derive(Serialize)]
struct Entry {
    key: Bytes,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Bytes>,
}

#[derive(Serialize)]
struct Row {
    revision: String,
    puts: usize,
    deletes: usize,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Report {
    Mismatch { outcome: &'static str, version: String },
    Receipt { attempt: String, outcome: &'static str, base: String, target: String },
    Created { database: String, version: String },
    Status { database: String, version: String, keys: usize },
    Check { version: String, scope: &'static str, later_commits_possible: bool },
    History { version: String, commits: Vec<Row> },
    Get { version: String, value: Option<Bytes> },
}

fn emit(out: &mut impl Write, report: Report) -> Result<()> {
    serde_json::to_writer(&mut *out, &report)?;
    writeln!(out)?;
    Ok(())
}

fn init(path: &Path) -> Result<Database> {
    let mut dir = fs::DirBuilder::new();
    dir.mode(0o700);
    // A trusted root may itself be a mount or a stable alias. Its two
    // children must be real, separate directories.
    match path.metadata() {
        Ok(meta) => {
            ensure!(
                meta.is_dir() && fs::read_dir(path)?.next().is_none(),
                "the folder is not empty. If it holds a database already, use it as it is"
            );
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            check_external_path(path)?;
            dir.create(path)?;
        }
        Err(e) => return Err(e.into()),
    }
    let data = path.join("data");
    check_external_path(&data)?;
    // The empty check is advisory. Exclusive creation decides the race.
    dir.create(path.join("attempts"))?;
    Ok(Database::create(data)?)
}

pub(crate) fn run(DbArgs { json, cmd }: DbArgs) -> Result<i32> {
    let mut out = io::stdout().lock();
    let mut code = 0;
    match cmd {
        Command::Put { proposal, key, value, .. } => {
            let key = key.decode()?;
            let value = match value {
                Some(value) => value.into_bytes(),
                None => write::stdin(16 * 1024 * 1024)?,
            };
            code = proposal.submit(vec![Change::Put(key, value)], json, &mut out)?;
        }
        Command::Delete { proposal, key } => {
            code = proposal.submit(vec![Change::Delete(key.decode()?)], json, &mut out)?;
        }
        Command::Transaction(proposal) => code = proposal.submit(write::batch()?, json, &mut out)?,
        Command::Resolve { store, name, retry } => code = write::resolve(store, name, retry, json, &mut out)?,

        Command::Init { path } => {
            let db = init(&path).with_context(|| format!("cannot confirm a new database in {}", path.display()))?;
            let id = format!("{:032x}", u128::from_be_bytes(db.id()));
            if json {
                emit(&mut out, Report::Created { version: format!("{id}:0"), database: id })?;
            } else {
                writeln!(out, "Created database {id} at revision 0")?;
            }
        }
        Command::Status(store) => {
            let view = store.open()?.snapshot()?;
            let v = view.version();
            let id = format!("{:032x}", u128::from_be_bytes(v.database()));
            let keys = view.iter().len();
            if json {
                emit(&mut out, Report::Status { version: token(v), database: id, keys })?;
            } else {
                writeln!(out, "Visible version {} ({keys} keys)", token(v))?;
            }
        }
        Command::Check(store) => {
            let v = store.open()?.inspect(|_| {})?;
            if json {
                emit(
                    &mut out,
                    Report::Check { version: token(v), scope: "visible_prefix", later_commits_possible: true },
                )?;
            } else {
                writeln!(out, "Validated visible history through {}. Later commits may exist.", token(v))?;
            }
        }
        Command::History(store) => {
            let mut commits = vec![];
            let v = store.open()?.inspect(|c| {
                commits.push(Row { revision: c.version.revision().to_string(), puts: c.puts, deletes: c.deletes })
            })?;
            if json {
                emit(&mut out, Report::History { version: token(v), commits })?;
            } else {
                writeln!(out, "Visible history through {}\nREVISION\tPUTS\tDELETES", token(v))?;
                for c in commits {
                    writeln!(out, "{}\t{}\t{}", c.revision, c.puts, c.deletes)?;
                }
            }
        }
        Command::Get { store, key, raw } => {
            // Clap only checks conflicts on the same subcommand as --json.
            if json && raw {
                crate::output::error("choose either --raw or --json");
                return Ok(2);
            }
            let key = key.decode()?;
            let view = store.open()?.snapshot()?;
            let version = token(view.version());
            let value = view.get(&key);
            if json {
                emit(&mut out, Report::Get { version, value: value.map(bytes) })?;
            } else if let Some(v) = value {
                let unsafe_to_show = |c: char| c.is_control() && !matches!(c, '\n' | '\t');
                match bytes(v) {
                    _ if raw => out.write_all(v)?,
                    Bytes::Hex { hex } => writeln!(out, "0x{hex}")?,
                    Bytes::Text(s) if out.is_terminal() => writeln!(out, "{}", s.replace(unsafe_to_show, "\u{fffd}"))?,
                    Bytes::Text(s) => writeln!(out, "{s}")?,
                }
            } else {
                crate::output::error("no such key");
            }
            if value.is_none() {
                code = 3;
            }
        }
        Command::List { store, values } => {
            let view = store.open()?.snapshot()?;
            let version = token(view.version());
            if json {
                write!(out, "{{\"version\":\"{version}\",\"entries\":[")?;
            } else {
                writeln!(out, "Visible version {version}")?;
            }
            for (i, (k, v)) in view.iter().enumerate() {
                let key = bytes(k);
                if json {
                    let row = Entry { key, value: values.then(|| bytes(v)) };
                    if i != 0 {
                        write!(out, ",")?;
                    }
                    serde_json::to_writer(&mut out, &row)?;
                } else if values {
                    writeln!(out, "{key}\t{}", bytes(v))?;
                } else {
                    writeln!(out, "{key}")?;
                }
            }
            if json {
                writeln!(out, "]}}")?;
            }
        }
    }
    out.flush()?;
    Ok(code)
}
