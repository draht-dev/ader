//! `ader trust`: shows what a project asks for beyond the user's own settings and allows it after a yes.

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ader_config::{Ask, Trust};

use crate::{config_fault, root_problem, sink, USAGE_ERROR};

pub fn run(root: Option<PathBuf>, yes: bool) -> ExitCode {
    let root = root.unwrap_or_else(|| PathBuf::from("."));
    let refused = |why: &dyn std::fmt::Display| {
        sink::say(format_args!("ader: {why}"));
        ExitCode::from(USAGE_ERROR)
    };
    if let Some(why) = root_problem(&root) {
        return refused(&why);
    }
    let root = std::path::absolute(&root).unwrap_or(root);
    let file = match ader_config::global_config_file(|name| std::env::var_os(name)) {
        Ok(Some(file)) => file,
        Ok(None) => return refused(&"there is no place for the global file: HOME is not set"),
        Err(e) => return refused(&e),
    };
    let trust = match ader_config::ask(&file, &root) {
        Ok(trust) => trust,
        Err(e) => {
            sink::say(format_args!("ader: {e}"));
            return ExitCode::from(config_fault(&e));
        }
    };
    if trust.asks.is_empty() {
        sink::answer(&format!("{} asks for nothing that you do not allow already.", trust.project.display()));
        return ExitCode::SUCCESS;
    }
    sink::answer(&summary(&trust));
    if !yes {
        if !io::stdin().is_terminal() {
            return refused(
                &"nothing was changed: on a terminal `ader trust` asks, elsewhere it needs --yes",
            );
        }
        sink::answer("\nAllow this? [y/N]");
        let mut line = String::new();
        let read = io::stdin().read_line(&mut line);
        if read.is_err() || !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            sink::answer("Nothing was changed.");
            return ExitCode::from(1);
        }
    }
    if let Err(e) = trust.save() {
        sink::say(format_args!("ader: cannot write {}: {e}", trust.file().display()));
        return ExitCode::from(1);
    }
    sink::answer(&format!("Written to {}.", trust.file().display()));
    ExitCode::SUCCESS
}

/// `message` with the folder that was `given` with `-C` in the command it recommends.
pub fn named(message: String, given: Option<&Path>) -> String {
    let Some(dir) = given.and_then(Path::to_str) else { return message };
    let plain = dir.chars().all(|c| c.is_ascii_alphanumeric() || "/._-~+".contains(c))
        && !dir.starts_with(['~', '-']);
    let dir = if plain { dir.to_owned() } else { format!("'{}'", dir.replace('\'', r"'\''")) };
    message.replace("`ader trust`", &format!("`ader trust -C {dir}`"))
}

fn summary(trust: &Trust) -> String {
    let asks: Vec<String> = trust.asks.iter().map(|ask| format!("  - {}", describe(ask))).collect();
    format!(
        "The ader.toml of this project asks for more than you allow:\n{}\n\n\
         This would allow it in {}, for every branch and worktree of the project:\n\n{}",
        asks.join("\n"),
        trust.file().display(),
        trust.section.trim_end()
    )
}

fn describe(ask: &Ask) -> String {
    // Quoted, so that no name can look like a part of the text around it.
    let values = ask.values.iter().map(|v| format!("{v:?}")).collect::<Vec<_>>().join(", ");
    match ask.field.as_str() {
        "allow.exec" => format!("start programs: {values}"),
        "allow.net" => format!("reach hosts in the network: {values}"),
        "allow.read" => format!("read: {values}"),
        "allow.write" => format!("write: {values}"),
        "allow.env_files" => "read and change `.env` files".to_owned(),
        "sandbox.git" => "commit with Git".to_owned(),
        "sandbox.backend" if ask.values == ["off"] => {
            "run programs and MCP servers WITHOUT the sandbox: they can read and change everything you can"
                .to_owned()
        }
        _ => format!("{}: {values}", ask.field),
    }
}
