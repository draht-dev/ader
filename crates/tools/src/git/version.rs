//! Whether the Git here is new enough to commit with.

use std::path::Path;
use std::time::{Duration, Instant};

use super::process::{Ask, Git, Runner, Sees};
use super::Halt;
use crate::stage::Stop;

/// Older ones keep back what `git update-ref --stdin` answers, and every commit would wait for it until the call's deadline.
const OLDEST: [u32; 3] = [2, 33, 1];
/// It takes a few milliseconds.
const PATIENCE: Duration = Duration::from_secs(5);

/// What `git version` says. `repo` is a repository.
pub fn ask(runner: &Runner, repo: &Path) -> Result<String, String> {
    let cannot = |why: &dyn std::fmt::Display| format!("`git version` failed: {why}");
    let runner = Runner { dir: runner.dir.join("version"), ..runner.clone() };
    let until = Instant::now() + PATIENCE;
    let alive = || if Instant::now() < until { Ok(()) } else { Err(Stop::CommandTimeout) };
    let git = Git::new(&runner, repo, repo, &[], Vec::new(), &alive).map_err(|e| cannot(&e))?;
    let said = git.ask(&Ask::new(repo, Sees::Live, &["version"])).map_err(|halt| match halt {
        Halt::Failed(why) => cannot(&why),
        _ => cannot(&"it did not end"),
    })?;
    Ok(String::from_utf8_lossy(&said).trim().to_owned())
}

/// Why this one cannot be used. `said`: see [`ask`].
pub fn check(said: &str) -> Result<(), String> {
    let [major, minor, patch] = OLDEST;
    let needed = format!("ader needs Git {major}.{minor}.{patch} or newer for this");
    let name = said.strip_prefix("git version ").and_then(|rest| rest.split_whitespace().next());
    // It can end in something else: `2.39.5 (Apple Git-154)`, `2.34.1.windows.1`, `2.50.0-rc1`.
    let number = |part: &str| {
        let end = part.find(|c: char| !c.is_ascii_digit()).unwrap_or(part.len());
        part[..end].parse::<u32>().ok()
    };
    let mut parts = name.unwrap_or_default().split('.');
    let (Some(first), Some(second)) = (parts.next().and_then(number), parts.next().and_then(number)) else {
        return Err(format!("{needed}, and cannot read which one is here"));
    };
    let found = [first, second, parts.next().and_then(number).unwrap_or(0)];
    if found >= OLDEST {
        Ok(())
    } else {
        Err(format!("{needed}, and the one here is {}", name.unwrap_or_default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_new_enough_or_not_whatever_follows_it() {
        for new in ["2.33.1", "2.39.5 (Apple Git-154)", "2.34.1.windows.1", "2.50.0-rc1", "2.54.GIT", "3.0.0"]
        {
            assert_eq!(check(&format!("git version {new}")), Ok(()), "{new}");
        }
        for old in ["2.33.0", "2.33.0.rc2", "2.31.1", "2.9.5", "1.99.9"] {
            let why = check(&format!("git version {old}")).unwrap_err();
            assert!(why.ends_with(&format!("the one here is {old}")), "{why}");
        }
        for odd in
            ["", "git version", "git version x.y", "git version 2", "2.50.0", "git version 99999999999.1"]
        {
            assert!(check(odd).unwrap_err().contains("cannot read"), "{odd}");
        }
    }
}
