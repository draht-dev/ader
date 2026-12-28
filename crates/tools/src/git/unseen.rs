//! Hooks and settings of a repository that lie where programs cannot see them. Git does not mind when one is missing: it
//! would commit without the hook, or add a file that the user ignores, and say nothing.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::repo::{exists, Repositories, Repository};
use super::settings::{expand, Raw, UserSettings, HOOKS};

/// Why programs cannot commit, if Git would look for something in vain there. `hidden` says what of the way to a path they
/// cannot see.
pub fn unseen(
    repos: &Repositories,
    user: &UserSettings,
    home: Option<&Path>,
    hidden: &dyn Fn(&Path) -> Option<String>,
) -> Option<String> {
    repos.all.iter().find_map(|repo| {
        // The folder of a submodule stays when it is not checked out any more.
        let files = repos.files(repo).filter(|files| exists(&files.join(".git")))?;
        let raw = Raw::of(home, &repo.own, &repo.settings());
        let look = Look { repo, files: &files, raw: &raw, user, home, hidden };
        raw.unclear.clone().or_else(|| look.settings()).or_else(|| look.hooks())
    })
}

/// One of the repositories.
struct Look<'a> {
    repo: &'a Repository,
    /// Where the working tree is.
    files: &'a Path,
    raw: &'a Raw<'a>,
    user: &'a UserSettings,
    home: Option<&'a Path>,
    hidden: &'a dyn Fn(&Path) -> Option<String>,
}

impl Look<'_> {
    /// What the repository says about `key`, or else the user.
    fn last(&self, key: &str) -> Option<&str> {
        self.raw.last(&key.to_ascii_lowercase()).or_else(|| self.user.value(key))
    }

    /// The settings files that are links, the ones they include, and the lists they name.
    fn settings(&self) -> Option<String> {
        // A folder that is a link stands for what is in it.
        let info = ["info", "info/exclude", "info/attributes"].map(|name| self.repo.common.join(name));
        let mut links = self.repo.settings().into_iter().chain(info).filter(|path| path.is_symlink());
        let mut included = self.raw.included.iter();
        let mut lists = ["core.excludesFile", "core.attributesFile"].into_iter();
        links
            .find_map(|path| self.lost(&format!("`{}`", path.display()), &path))
            .or_else(|| included.find_map(|(value, base)| self.named("include.path", value, base)))
            .or_else(|| lists.find_map(|key| self.named(key, self.last(key)?, self.files)))
    }

    /// The folder with the hooks, and the ones in it that are links.
    fn hooks(&self) -> Option<String> {
        let (dir, why) = match self.last(HOOKS) {
            // For Git that is a folder without hooks.
            Some("") => return None,
            Some(value) => (self.files.join(value), self.named(HOOKS, value, self.files)),
            None => {
                let dir = self.repo.common.join("hooks");
                let why = self.lost(&format!("`{}`", dir.display()), &dir);
                (dir, why)
            }
        };
        // Git runs no other files, and none of its names has a dot, unlike `pre-commit.sample`.
        let runs = |path: &Path| fs::metadata(path).is_ok_and(|to| to.is_file() && to.mode() & 0o111 != 0);
        let entries = fs::read_dir(&dir).into_iter().flatten().flatten();
        let entries = entries.filter(|entry| !entry.file_name().as_encoded_bytes().contains(&b'.'));
        let entries = entries.map(|entry| entry.path());
        // Each hook of husky is a script that runs the one with the same name in the folder above, if there is one.
        let husky = dir.parent().filter(|_| dir.ends_with("_"));
        let mut links = entries
            .flat_map(|path| {
                let script = husky.and_then(|above| Some(above.join(path.file_name()?)));
                [Some(path).filter(|path| runs(path)), script]
            })
            .flatten()
            .filter(|path| path.is_symlink());
        why.or_else(|| links.find_map(|path| self.lost(&format!("the hook `{}`", path.display()), &path)))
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
    use std::os::unix::fs::{symlink, PermissionsExt};

    use ader_config::{Config, ReadGrant};
    use ader_sandbox::Backend;

    use super::*;
    use crate::paths::Sandbox;
    use crate::toolchain::Toolchains;

    /// A repository in `p` and other folders beside it. Programs see what is in `p`, in `shared` and what the user's own
    /// settings in `home` name.
    fn check(prepare: impl Fn(&Path)) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        for folder in ["p/.git/hooks", "p/.git/info", "p/tools", "shared", "other", "home/hooks"] {
            fs::create_dir_all(top.join(folder)).unwrap();
        }
        for file in ["p/tools/check", "shared/check", "other/check", "home/settings", "p/.git/config"] {
            fs::write(top.join(file), "").unwrap();
            fs::set_permissions(top.join(file), fs::Permissions::from_mode(0o755)).unwrap();
        }
        prepare(&top);
        let (git, home) = (top.join("p/.git"), top.join("home"));
        let repo = |own: &Path| Repository {
            own: own.to_owned(),
            common: own.to_owned(),
            kept: None,
            open: Vec::new(),
        };
        let all = vec![repo(&git), repo(&git.join("modules/lib"))];
        let repos = Repositories { project: top.join("p"), top: git.clone(), all, fixed: Vec::new() };
        let user = UserSettings::read(&git, &|name| (name == "HOME").then(|| home.clone().into())).unwrap();

        let mut config = Config::default();
        config.sandbox.read = vec![ReadGrant { name: top.join("shared"), target: top.join("shared") }];
        let sb = Sandbox::new(&top.join("p"), &config.allow).unwrap();
        let toolchains = Toolchains::new(&sb, &config.sandbox, &[]);
        let also: Vec<&Path> = user.files.iter().map(|file| file.as_path()).collect();
        let hidden = |path: &Path| toolchains.hidden(&sb, Backend::Bwrap, path, &also);
        let why = unseen(&repos, &user, Some(&home), &hidden)?;
        Some(why.replace(&format!("{}/", top.display()), ""))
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

    /// Its hook ends without an error when the script is missing, and the script need not be executable.
    #[test]
    fn a_script_of_husky_that_programs_cannot_see_is_named() {
        let with = |hooks: &'static str, script: &'static str, to: &'static str| {
            check(move |top| {
                for hook in ["_/pre-commit", "_/commit-msg", "_/husky.sh", "own/commit-msg"] {
                    let hook = top.join("p/.husky").join(hook);
                    fs::create_dir_all(hook.parent().unwrap()).unwrap();
                    fs::write(hook, "").unwrap();
                }
                let config = format!("[core]\n\thooksPath = {hooks}\n");
                fs::write(top.join("p/.git/config"), config).unwrap();
                fs::set_permissions(top.join("other/check"), fs::Permissions::from_mode(0o644)).unwrap();
                symlink(top.join(to), top.join("p/.husky").join(script)).unwrap();
            })
        };
        let why = with(".husky/_", "commit-msg", "other/check").unwrap();
        assert!(why.contains("the hook `p/.husky/commit-msg` needs other/check,"), "{why}");
        for (hooks, script, to) in [
            (".husky/_", "commit-msg", "p/tools/check"),
            (".husky/_", "commit-msg", "nowhere"),
            (".husky/_", "notes", "other/check"),
            (".husky/_", "husky.sh", "other/check"),
            (".husky", "commit-msg", "other/check"),
            (".husky/own", "commit-msg", "other/check"),
        ] {
            assert_eq!(with(hooks, script, to), None, "{hooks} {script} {to}");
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
            ("[core]\n\thooksPath = ../other\n", "`core.hooksPath = ../other`"),
            ("[core]\n\thooksPath = ~/hooks\n", "`core.hooksPath = ~/hooks`"),
            ("[core]\n\thooksPath = ~somebody/hooks\n", "`core.hooksPath = ~somebody/hooks`"),
            ("[core]\n\texcludesFile = TOP/other/check\n", "`core.excludesFile = other/check`"),
            ("[core]\n\tattributesFile = link\n", "`core.attributesFile = link`"),
            ("[include]\n\tpath = ../../other/check\n", "`include.path = ../../other/check`"),
            ("[include]\n\tpath = ~/settings\n", "`include.path = ~/settings`"),
            (
                "[includeIf \"gitdir:**/[Pp]/\"]\n\tpath = x\n",
                "p/.git/config has the condition `gitdir:**/[Pp]/`",
            ),
        ] {
            let why = with(config).unwrap_or_else(|| panic!("{config}"));
            assert!(why.contains(named), "{config}: {why}");
        }
    }

    /// Programs get what they name, but not each link on the way there.
    #[test]
    fn the_users_own_settings_count_where_the_repository_says_nothing() {
        let with = |global: &'static str, own: &'static str| {
            check(move |top| {
                fs::write(top.join("home/.gitconfig"), global).unwrap();
                fs::write(top.join("p/.git/config"), own.replace("TOP", top.to_str().unwrap())).unwrap();
                symlink(top.join("other/check"), top.join("p/link")).unwrap();
                symlink(top.join("other/check"), top.join("p/.git/hooks/pre-commit")).unwrap();
                symlink(top.join("other/check"), top.join("home/hooks/pre-commit")).unwrap();
                symlink(top.join("other/check"), top.join("home/second")).unwrap();
                fs::create_dir(top.join("home/far")).unwrap();
                symlink(top.join("home/second"), top.join("home/far/pre-commit")).unwrap();
            })
        };
        for (global, own) in [
            ("[core]\n\thooksPath = ~/hooks\n", ""),
            ("[core]\n\thooksPath = ~/hooks\n", "[core]\n\thooksPath = TOP/home/hooks\n"),
            ("[core]\n\thooksPath =\n", ""),
            ("[core]\n\thooksPath = tools\n\texcludesFile = tools/check\n", ""),
            (
                "[core]\n\thooksPath = tools\n\texcludesFile = link\n",
                "[core]\n\texcludesFile = tools/check\n",
            ),
        ] {
            assert_eq!(with(global, own), None, "{global}{own}");
        }
        for (global, named) in [
            ("", "the hook `p/.git/hooks/pre-commit` needs other/check,"),
            ("[core]\n\thooksPath = ~/far\n", "the hook `home/far/pre-commit` needs home/second (a link"),
            (
                "[core]\n\thooksPath = tools\n\texcludesFile = link\n",
                "`core.excludesFile = link` needs other/check,",
            ),
        ] {
            let why = with(global, "").unwrap_or_else(|| panic!("{global}"));
            assert!(why.contains(named), "{global}: {why}");
        }
    }

    #[test]
    fn what_git_does_not_use_does_not_matter() {
        let hidden = |top: &Path, at: &str| {
            fs::create_dir_all(top.join(at).parent().unwrap()).unwrap();
            symlink(top.join("other/check"), top.join(at)).unwrap();
        };
        let other_hooks = check(|top| {
            fs::write(top.join("p/.git/config"), "[core]\n\thooksPath = tools\n").unwrap();
            hidden(top, "p/.git/hooks/pre-commit");
        });
        assert_eq!(other_hooks, None);
        let not_executable = check(|top| {
            fs::set_permissions(top.join("other/check"), fs::Permissions::from_mode(0o644)).unwrap();
            hidden(top, "p/.git/hooks/README");
        });
        assert_eq!(not_executable, None);
        let switched_off = check(|top| {
            hidden(top, "p/.git/hooks/pre-commit.sample");
            hidden(top, "p/.git/hooks/commit-msg.off");
        });
        assert_eq!(switched_off, None);

        let worktree_settings = |on: &'static str| {
            check(move |top| {
                fs::write(top.join("p/.git/config"), format!("[extensions]\n\tworktreeConfig = {on}\n"))
                    .unwrap();
                hidden(top, "p/.git/config.worktree");
            })
        };
        assert_eq!(worktree_settings("false"), None);
        for on in ["true", "tr\\\nue"] {
            assert!(worktree_settings(on).is_some_and(|why| why.contains("config.worktree")), "{on}");
        }

        // Git keeps the folder of a submodule when it removes the files.
        let submodule = |checked_out: bool| {
            check(move |top| {
                hidden(top, "p/.git/modules/lib/hooks/pre-commit");
                let config = "[core]\n\tworktree = ../../../lib\n";
                fs::write(top.join("p/.git/modules/lib/config"), config).unwrap();
                // Git does not read this one here.
                let old = "[core]\n\tworktree = ../../../old\n";
                fs::write(top.join("p/.git/modules/lib/config.worktree"), old).unwrap();
                fs::create_dir(top.join("p/lib")).unwrap();
                if checked_out {
                    fs::write(top.join("p/lib/.git"), "gitdir: ../.git/modules/lib\n").unwrap();
                }
            })
        };
        assert_eq!(submodule(false), None);
        assert!(submodule(true).is_some_and(|why| why.contains("modules/lib/hooks/pre-commit")));
        // Where its files are can be in the second file, and the first one can end without a line end.
        let in_two_files = check(|top| {
            hidden(top, "p/.git/modules/lib/hooks/pre-commit");
            let lib = top.join("p/.git/modules/lib");
            fs::write(lib.join("config"), "[extensions]\n\tworktreeConfig = true").unwrap();
            fs::write(lib.join("config.worktree"), "[core]\n\tworktree = ../../../lib\n").unwrap();
            fs::create_dir(top.join("p/lib")).unwrap();
            fs::write(top.join("p/lib/.git"), "gitdir: ../.git/modules/lib\n").unwrap();
        });
        assert!(in_two_files.is_some_and(|why| why.contains("modules/lib/hooks/pre-commit")));
    }
}
