//! Name the right command after a wrong one, and explain wrong database
//! arguments without repeating them, because they can hold secrets.
use std::ffi::OsString;

use clap::{
    Command, CommandFactory, Error,
    error::{ContextKind, ContextValue, ErrorKind},
};

use crate::cli::Cli;

/// Words from similar tools. Real command names are found without this list.
const OTHER_WORDS: &[(&str, &[&str])] = &[
    ("db set", &["podly db put"]),
    ("db remove", &["podly db delete"]),
    ("db rm", &["podly db delete"]),
    ("db ls", &["podly db list"]),
    ("worker status", &["podly worker doctor", "podly cluster nodes"]),
    ("describe", &["podly info", "podly cluster status ID"]),
    ("inspect", &["podly info", "podly cluster status ID"]),
    ("show", &["podly info", "podly cluster status ID"]),
    ("info", &["podly cluster status ID"]),
    ("drain", &["podly worker stop --drain"]),
    ("run", &["podly cluster submit"]),
    ("exec", &["podly run -- CMD", "podly cluster submit", "podly worker shell"]),
    ("list", &["podly ls", "podly cluster status"]),
    ("ls", &["podly cluster status"]),
    ("ps", &["podly ls", "podly cluster status"]),
    ("jobs", &["podly cluster status"]),
    ("tasks", &["podly cluster status"]),
    ("queue", &["podly cluster status"]),
    ("workers", &["podly cluster nodes"]),
    ("retry", &["podly cluster resubmit"]),
    ("rerun", &["podly cluster resubmit"]),
    ("kill", &["podly cluster cancel", "podly stop"]),
    ("delete", &["podly cluster cleanup"]),
    ("rm", &["podly cluster cleanup", "podly stop"]),
    ("tail", &["podly cluster logs -f"]),
    ("top", &["podly cluster dashboard"]),
    ("watch", &["podly cluster dashboard"]),
];

/// All visible commands whose last word is `word`.
fn named(cmd: &Command, path: &str, word: &str, found: &mut Vec<String>) {
    for sub in cmd.get_subcommands().filter(|c| !c.is_hide_set()) {
        let path = format!("{path} {}", sub.get_name());
        if sub.get_name() == word {
            found.push(path.clone());
        }
        named(sub, &path, word, found);
    }
}

fn commands_for(group: &str, word: &str) -> Vec<String> {
    let mut found = Vec::new();
    named(&Cli::command(), "podly", word, &mut found);
    let in_group = format!("{group} {word}");
    for (_, commands) in OTHER_WORDS.iter().filter(|(w, _)| *w == word || *w == in_group) {
        found.extend(commands.iter().map(ToString::to_string));
    }
    found.dedup();
    // Prefer the group that was typed. The database is seldom meant otherwise.
    for keep in [format!("podly {group} "), "podly db ".into()] {
        let (inside, outside): (Vec<_>, Vec<_>) = found.into_iter().partition(|c| c.starts_with(&keep));
        found = match (keep == "podly db ", outside.is_empty(), inside.is_empty()) {
            (true, false, _) if group != "db" => outside,
            (false, _, false) => inside,
            _ => [inside, outside].concat(),
        };
    }
    found
}

fn strings(error: &Error, kind: ContextKind) -> Vec<String> {
    match error.get(kind) {
        Some(ContextValue::String(s)) => vec![s.clone()],
        Some(ContextValue::Strings(s)) => s.clone(),
        _ => vec![],
    }
}

fn quoted(commands: &[String]) -> String {
    commands.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(" or ")
}

/// A better message than Clap's, if there is one.
pub fn explain(error: &Error, args: impl Iterator<Item = OsString>) -> Option<String> {
    let args: Vec<_> = args.map(|a| a.to_string_lossy().into_owned()).filter(|a| a != "help").collect();
    let group = args.iter().find(|a| !a.starts_with('-')).map(String::as_str).unwrap_or_default();
    let database = group == "db";
    if !error.use_stderr() || error.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
        return None;
    }
    if error.kind() == ErrorKind::InvalidSubcommand {
        let word = strings(error, ContextKind::InvalidSubcommand).pop()?;
        let group = if group == word { "" } else { group };
        match (group, word.as_str()) {
            ("", "restart") => return Some("to restart this sandbox, run `podly stop` then `podly run`".into()),
            ("images", "ls" | "list") => return Some("list local images with `podman images`".into()),
            _ => {}
        }
        let prefix = if group.is_empty() { "podly".into() } else { format!("podly {group}") };
        let mut better = commands_for(group, &word);
        if better.is_empty() {
            let similar = strings(error, ContextKind::SuggestedSubcommand);
            better = similar.iter().map(|name| format!("{prefix} {name}")).collect();
        }
        let problem =
            if database { "unknown database command".into() } else { format!("there is no `{prefix} {word}`") };
        return Some(match &better[..] {
            [] => format!("{problem}. See `{prefix} --help`"),
            better => format!("{problem}. Did you mean {}?", quoted(better)),
        });
    }
    if !database {
        let word = strings(error, ContextKind::InvalidArg).pop()?;
        if error.kind() != ErrorKind::UnknownArgument || word.starts_with('-') {
            return None;
        }
        // Arguments may include secrets in -e or in the command itself.
        let usage = match group {
            "run" => "podly run [OPTIONS]",
            "tmp" => "podly tmp [OPTIONS]",
            "attach" => "podly attach NAME",
            "worker" if args.get(1).is_some_and(|arg| arg == "shell") => "podly worker shell [OPTIONS]",
            _ => return None,
        };
        return Some(format!("put -- before the command to run: `{usage} -- COMMAND [ARGS...]`"));
    }
    // These names come from the definitions, except for unknown arguments.
    let invalid = strings(error, ContextKind::InvalidArg);
    let problem = match error.kind() {
        ErrorKind::MissingRequiredArgument => format!("missing {}", invalid.join(" ")),
        ErrorKind::ArgumentConflict => {
            let prior = strings(error, ContextKind::PriorArg);
            format!("use only one of {}", [invalid, prior].concat().join(" and "))
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation => format!("invalid value for {}", invalid.join(" ")),
        ErrorKind::UnknownArgument if invalid.iter().any(|a| a.starts_with('-')) => {
            "unknown option. Put -- before a key or value that starts with -".into()
        }
        ErrorKind::UnknownArgument => "too many arguments. Quote text that contains spaces".into(),
        _ => "invalid arguments".into(),
    };
    let usage = error.get(ContextKind::Usage).map(|usage| format!("\n{usage}")).unwrap_or_default();
    Some(format!("{problem}{usage}\nSee `podly db COMMAND --help`"))
}

// Elsewhere there are no worker and cluster commands to suggest.
#[cfg(target_os = "linux")]
#[test]
fn wrong_commands_lead_to_the_right_ones() {
    use clap::Parser;
    for (typed, expected) in [
        ("status", "`podly cluster status`?"),
        ("submit", "`podly cluster submit`?"),
        ("start", "`podly worker start`?"),
        ("describe", "`podly info` or `podly cluster status ID`?"),
        ("cluster submti", "`podly cluster submit`?"),
        ("cluster describe x", "mean `podly cluster status ID`?"),
        ("cluster run x", "mean `podly cluster submit`?"),
        ("cluster stats", "`podly cluster status`?"),
        ("cluster start", "`podly worker start`?"),
        ("worker drain", "`podly worker stop --drain`?"),
        ("get x", "`podly db get`?"),
        ("restart", "`podly stop` then `podly run`"),
        ("images ls", "`podman images`"),
        ("images list", "`podman images`"),
        ("tmp --offline ls", "`podly tmp [OPTIONS] -- COMMAND [ARGS...]`"),
        ("run -e KEY=private echo hello", "`podly run [OPTIONS] -- COMMAND [ARGS...]`"),
        ("attach demo echo hello", "`podly attach NAME -- COMMAND [ARGS...]`"),
        ("worker shell echo hello", "`podly worker shell [OPTIONS] -- COMMAND [ARGS...]`"),
        ("frobnicate", "See `podly --help`"),
        ("cluster frobnicate", "See `podly cluster --help`"),
    ] {
        let args = || typed.split(' ').map(OsString::from);
        let error = Cli::try_parse_from(std::iter::once("podly".into()).chain(args())).unwrap_err();
        let text = explain(&error, args()).unwrap();
        assert!(!text.contains("private"));
        assert!(text.ends_with(expected), "{typed}: {text}");
    }
    // Every command that we suggest exists.
    for command in OTHER_WORDS.iter().flat_map(|(_, commands)| *commands) {
        let mut cmd = &Cli::command();
        for word in command.split(' ').skip(1).take_while(|w| w.starts_with(char::is_lowercase)) {
            cmd = cmd.find_subcommand(word).unwrap_or_else(|| panic!("{command}"));
        }
    }
}
