//! Hooks and settings of a repository that lie where programs cannot see them. Git does not mind when one is missing: it
//! would commit without the hook, or add a file that the user ignores, and say nothing.

use std::fs;
use std::path::Path;

use super::repo::{Repositories, Repository};
use super::settings::{expand, Raw, UserSettings};

/// Files with settings that can be links. A folder that is one stands for what is in it.
const LINKS: [&str; 5] = ["config", "config.worktree", "info", "info/exclude", "info/attributes"];

/// Why programs cannot commit, if Git would look for something in vain there. `hidden` says what of the way to a path they
/// cannot see. What the user's global settings name is shown to them.
pub fn unseen(
    repos: &Repositories,
    settings: &UserSettings,
    home: Option<&Path>,
    hidden: &dyn Fn(&Path) -> Option<String>,
) -> Option<String> {
    let global =
        settings.values.iter().find(|(key, _)| *key == "core.hooksPath").map(|(_, dir)| dir.as_str());
    let look = Look { home, hidden };
    repos.all.iter().find_map(|repo| {
        let files = repos.files(repo).unwrap_or_else(|| repos.project.clone());
        let raw = Raw::of(home, &repo.own, &repo.settings());
        look.settings(repo, &files, &raw)
            .or_else(|| look.hooks(repo, &files, raw.last("core.hookspath"), global))
    })
}

struct Look<'a> {
    home: Option<&'a Path>,
    hidden: &'a dyn Fn(&Path) -> Option<String>,
}

impl Look<'_> {
    /// The settings files, the ones they include, and the lists they name. `files`: where the working tree is.
    fn settings(&self, repo: &Repository, files: &Path, raw: &Raw<'_>) -> Option<String> {
        let links = [&repo.own, &repo.common].into_iter().flat_map(|dir| LINKS.map(|name| dir.join(name)));
        let last =
            |key: &str| raw.last(key).map(|value| (key.to_owned(), value.to_owned(), files.to_owned()));
        let lists = ["core.excludesfile", "core.attributesfile"].into_iter().filter_map(last);
        let included =
            raw.included.iter().map(|(value, base)| ("include.path".into(), value.clone(), base.clone()));
        links
            .filter(|path| path.is_symlink())
            .find_map(|path| self.lost(&format!("`{}`", path.display()), &path))
            .or_else(|| included.chain(lists).find_map(|(key, value, base)| self.named(&key, &value, &base)))
    }

    /// The folder with the hooks, and the ones in it that are links. `named`: what the repository's settings say.
    fn hooks(
        &self,
        repo: &Repository,
        files: &Path,
        named: Option<&str>,
        global: Option<&str>,
    ) -> Option<String> {
        let dir = match (named, global) {
            // For Git that is a folder without hooks.
            (Some(""), _) => return None,
            (Some(value), _) => {
                let why = self.named("core.hookspath", value, files);
                if why.is_some() {
                    return why;
                }
                files.join(value)
            }
            (None, Some(global)) if Path::new(global).is_absolute() => return None,
            (None, Some(global)) => files.join(global),
            (None, None) => repo.common.join("hooks"),
        };
        let what = |path: &Path| format!("the hook `{}`", path.display());
        self.lost(&format!("`{}`", dir.display()), &dir).or_else(|| {
            let hooks = fs::read_dir(&dir).into_iter().flatten().flatten().map(|entry| entry.path());
            hooks
                .filter(|path| path.is_symlink() && path.is_file())
                .find_map(|path| self.lost(&what(&path), &path))
        })
    }

    /// Nothing for a setting that leads nowhere: for the user it is the same.
    fn named(&self, key: &str, value: &str, base: &Path) -> Option<String> {
        if !value.starts_with('~') {
            return self.lost(&format!("`{key} = {value}`"), &base.join(value));
        }
        // `None`: the home directory of somebody by name.
        expand(value, self.home).is_none_or(|path| path.exists()).then(|| {
            format!(
                "`{key} = {value}` in the repository's settings leads to a home directory, and programs have an empty one. \
                 Only the user can change this: write the whole path there and list it under `sandbox.read` in the global \
                 ader.toml"
            )
        })
    }

    /// Not for `/dev/null`, which some name to switch something off.
    fn lost(&self, what: &str, path: &Path) -> Option<String> {
        let place = (path.is_file() || path.is_dir()).then(|| (self.hidden)(path)).flatten()?;
        Some(format!(
            "{what} needs {place}, which programs cannot see. Only the user can change this: list that under `sandbox.read` \
             in the global ader.toml"
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// A repository in `p` and other folders beside it. Programs see what is in `p` and in `shared`.
    fn check(prepare: impl Fn(&Path)) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        for folder in ["p/.git/hooks", "p/.git/info", "p/tools", "shared", "other", "home/hooks"] {
            fs::create_dir_all(top.join(folder)).unwrap();
        }
        for file in ["p/tools/check", "shared/check", "other/check", "home/settings", "p/.git/config"] {
            fs::write(top.join(file), "").unwrap();
        }
        prepare(&top);
        let git = top.join("p/.git");
        let all = vec![Repository { own: git.clone(), common: git.clone(), kept: None, open: Vec::new() }];
        let repos = Repositories { project: top.join("p"), top: git, all, fixed: Vec::new() };
        let hidden = |path: &Path| {
            let real = path.canonicalize().unwrap();
            let seen = [top.join("p"), top.join("shared")].iter().any(|dir| real.starts_with(dir));
            (!seen).then(|| real.strip_prefix(&top).unwrap().display().to_string())
        };
        unseen(&repos, &UserSettings::default(), Some(&top.join("home")), &hidden)
    }

    #[test]
    fn a_hook_that_programs_cannot_see_is_named() {
        let link = |to: &'static str, at: &'static str| {
            check(move |top| {
                let _ = fs::remove_dir(top.join(at));
                symlink(top.join(to), top.join(at)).unwrap();
            })
        };
        for (to, at) in [
            ("p/tools", "p/.git/hooks"),
            ("shared", "p/.git/hooks"),
            ("nowhere", "p/.git/hooks"),
            ("p/tools/check", "p/.git/hooks/pre-commit"),
            ("shared/check", "p/.git/hooks/pre-commit"),
            ("nowhere", "p/.git/hooks/pre-commit"),
        ] {
            assert_eq!(link(to, at), None, "{at} to {to}");
        }
        for (to, at) in [
            ("other", "p/.git/hooks"),
            ("other/check", "p/.git/hooks/pre-commit"),
            ("other/check", "p/.git/info/exclude"),
            ("other", "p/.git/info"),
        ] {
            let why = link(to, at).unwrap_or_else(|| panic!("{at} to {to}"));
            assert!(why.contains(&format!("needs {to}, which")), "{at} to {to}: {why}");
        }
    }

    #[test]
    fn a_setting_that_leads_out_of_sight_is_named() {
        let with = |config: &'static str| {
            check(move |top| {
                let config = config.replace("TOP", top.to_str().unwrap());
                fs::write(top.join("p/.git/config"), config).unwrap();
                symlink(top.join("other/check"), top.join("p/link")).unwrap();
            })
        };
        for config in [
            "[core]\n\thooksPath = tools\n",
            "[core]\n\thooksPath = TOP/shared\n",
            "[core]\n\thooksPath = ../nowhere\n",
            "[core]\n\thooksPath = ~/nowhere\n",
            "[core]\n\thooksPath = /dev/null\n",
            "[core]\n\thooksPath =\n",
            "[core]\n\texcludesFile = /dev/null\n",
            "[include]\n\tpath = ../tools/check\n",
            "[include]\n\tpath = ~/nowhere\n",
            "[user]\n\tname = ~/hooks\n",
        ] {
            assert_eq!(with(config), None, "{config}");
        }
        for (config, named) in [
            ("[core]\n\thooksPath = ../other\n", "`core.hookspath = ../other`"),
            ("[core]\n\thooksPath = ~/hooks\n", "`core.hookspath = ~/hooks`"),
            ("[core]\n\thooksPath = ~somebody/hooks\n", "`core.hookspath = ~somebody/hooks`"),
            ("[core]\n\texcludesFile = TOP/other/check\n", "/other/check`"),
            ("[include]\n\tpath = ../../other/check\n", "`include.path = ../../other/check`"),
            ("[include]\n\tpath = ~/settings\n", "`include.path = ~/settings`"),
        ] {
            let why = with(config).unwrap_or_else(|| panic!("{config}"));
            assert!(why.contains(named), "{config}: {why}");
        }
    }

    #[test]
    fn hooks_that_the_user_does_not_use_do_not_matter() {
        let why = check(|top| {
            fs::write(top.join("p/.git/config"), "[core]\n\thooksPath = tools\n").unwrap();
            symlink(top.join("other/check"), top.join("p/.git/hooks/pre-commit")).unwrap();
        });
        assert_eq!(why, None);
    }
}
