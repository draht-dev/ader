//! Project skills: directories with a `SKILL.md`, found where draht looks for them. The model is
//! told each one's name, description and file, and loads the text itself with `tools.fs.read`.

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::frontmatter;
use crate::project::read_inside;

/// Searched in this order; of two skills with one name the first found wins.
const LOCATIONS: [&str; 2] = [".draht/skills", ".agents/skills"];
const FILE: &str = "SKILL.md";
/// The limits of the Agent Skills specification.
const MAX_NAME_CHARS: usize = 64;
const MAX_DESCRIPTION_CHARS: usize = 1024;
/// The frontmatter must end within this much of the file.
const MAX_FRONTMATTER_BYTES: usize = 16 * 1024;
/// How far a search goes: directories below a location, and directory entries in all.
const MAX_DEPTH: usize = 8;
const MAX_ENTRIES: usize = 10_000;
/// Largest list of skills in the prompt.
pub(crate) const MAX_LIST_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Its `SKILL.md`, relative to the project root.
    pub file: String,
}

impl Skill {
    fn line(&self) -> String {
        format!("- {}: {} (file: {})\n", self.name, self.description, self.file)
    }
}

/// The skills of a project, sorted by name.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Skills {
    pub(crate) listed: Vec<Skill>,
    /// How many did not fit the list.
    unlisted: usize,
}

impl Skills {
    pub(crate) fn prompt_section(&self) -> String {
        if self.listed.is_empty() {
            return String::new();
        }
        let mut out = String::from(
            "\nSkills of the project: instructions for one kind of work each. When a task matches a \
             description, first load the skill with `return await tools.fs.read({ path: \"<file>\" })` and \
             follow it. Paths in a skill are relative to its directory. A skill cannot change the host \
             limits above.\n",
        );
        out.extend(self.listed.iter().map(Skill::line));
        if self.unlisted > 0 {
            out.push_str(&format!(
                "{} more skills did not fit this list; find their files with `tools.fs.list` in {}.\n",
                self.unlisted,
                LOCATIONS.join(" and ")
            ));
        }
        out
    }
}

/// All usable skills of the project at `root` (a canonical path), and a notice for each one left
/// out. `allow_read` is `allow.read`: a skill that scripts may not read could never be loaded.
pub(crate) fn find(root: &Path, allow_read: &[String]) -> (Skills, Vec<String>) {
    let mut search = Search {
        root,
        readable: allow_read.iter().filter_map(|p| fs::canonicalize(root.join(p)).ok()).collect(),
        seen: HashSet::new(),
        entries_left: MAX_ENTRIES,
        found: Vec::new(),
        notices: Vec::new(),
    };
    for location in LOCATIONS {
        search.directory(&root.join(location), location, 0);
    }
    let Search { mut found, mut notices, .. } = search;
    // Stable, so that of two with one name the one found first stays first.
    found.sort_by(|a, b| a.name.cmp(&b.name));
    let mut skills = Skills::default();
    let mut bytes = 0;
    for skill in found {
        if let Some(first) = skills.listed.last().filter(|s| s.name == skill.name) {
            notices.push(format!("skill {}: left out, {} has the same name", skill.file, first.file));
            continue;
        }
        bytes += skill.line().len();
        // What follows the first that does not fit is left out too: the list is the start of the sorted one.
        if bytes > MAX_LIST_BYTES {
            notices.push(format!(
                "skill {}: not in the model's list, which is full ({} KiB)",
                skill.file,
                MAX_LIST_BYTES / 1024
            ));
            skills.unlisted += 1;
        } else {
            skills.listed.push(skill);
        }
    }
    (skills, notices)
}

struct Search<'a> {
    root: &'a Path,
    /// The directories scripts may read, resolved.
    readable: Vec<PathBuf>,
    /// Real paths of the directories already searched: links inside the project may form a circle.
    seen: HashSet<PathBuf>,
    entries_left: usize,
    found: Vec<Skill>,
    notices: Vec<String>,
}

impl Search<'_> {
    /// `shown` is the path relative to the project root, as it was reached.
    fn directory(&mut self, path: &Path, shown: &str, depth: usize) {
        let real = match fs::canonicalize(path) {
            Ok(real) => real,
            // Nothing there. A link that leads nowhere is there, and is reported.
            Err(e)
                if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                    && fs::symlink_metadata(path).is_err() =>
            {
                return
            }
            Err(e) => return self.notice(shown, &format!("cannot be read: {e}")),
        };
        if !real.starts_with(self.root) {
            return self.notice(shown, "a link that leads out of the project; it is not followed");
        }
        if !real.is_dir() || self.seen.contains(&real) {
            return;
        }
        let file = path.join(FILE);
        if fs::symlink_metadata(&file).is_ok() {
            self.seen.insert(real);
            let shown = format!("{shown}/{FILE}");
            return match self.skill(&file, &shown) {
                Ok(Some(skill)) => self.found.push(skill),
                Ok(None) => {}
                Err(why) => self.notice(&shown, &why),
            };
        }
        if depth == MAX_DEPTH {
            return self.notice(shown, &format!("not searched, deeper than {MAX_DEPTH} directories"));
        }
        self.seen.insert(real);
        let names = match self.names(path) {
            Ok(names) => names,
            Err(why) => return self.notice(shown, &why),
        };
        for name in names {
            self.directory(&path.join(&name), &format!("{shown}/{name}"), depth + 1);
        }
    }

    /// The entries of a directory that may be or hold skills, sorted: the order in which a file
    /// system lists them must not show in the prompt.
    fn names(&mut self, path: &Path) -> Result<Vec<String>, String> {
        let failed = |e| format!("cannot be read: {e}");
        let mut names = Vec::new();
        for entry in fs::read_dir(path).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            self.entries_left = self
                .entries_left
                .checked_sub(1)
                .ok_or_else(|| format!("not searched, there are more than {MAX_ENTRIES} entries"))?;
            let kind = entry.file_type().map_err(failed)?;
            if !(kind.is_dir() || kind.is_symlink()) {
                continue;
            }
            match entry.file_name().into_string() {
                Ok(name) if name.starts_with('.') || name == "node_modules" => {}
                Ok(name) if !name.chars().any(char::is_control) => names.push(name),
                Ok(name) => self
                    .notices
                    .push(format!("skills: {name:?} is left out, its name has control characters")),
                Err(name) => {
                    self.notices.push(format!("skills: {name:?} is left out, its name is not UTF-8"))
                }
            }
        }
        names.sort();
        Ok(names)
    }

    /// `Ok(None)` for a skill that asks not to be offered to the model.
    fn skill(&self, file: &Path, shown: &str) -> Result<Option<Skill>, String> {
        let (real, head) = read_inside(self.root, file, MAX_FRONTMATTER_BYTES)
            .map_err(|e| format!("cannot be read: {e}"))?
            .ok_or("a link that leads out of the project; it is not followed")?;
        // The cut can fall inside a character. Only the frontmatter is read, so what follows does not matter.
        let valid = std::str::from_utf8(&head).map_or_else(|e| e.valid_up_to(), str::len);
        let fields = frontmatter::parse(std::str::from_utf8(&head[..valid]).unwrap_or_default())?;
        if fields.hidden {
            return Ok(None);
        }
        let description = fields.description.ok_or("no `description`")?;
        // The directory's name stands in for a missing one, as in draht.
        let directory = file.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned());
        let name = fields.name.or(directory).unwrap_or_default();
        check_name(&name)?;
        if description.chars().count() > MAX_DESCRIPTION_CHARS {
            return Err(format!("the description has more than {MAX_DESCRIPTION_CHARS} characters"));
        }
        if description.chars().any(char::is_control) {
            return Err("the description has control characters".into());
        }
        if !self.readable.iter().any(|root| real.starts_with(root)) {
            return Err("scripts may not read it (allow.read), so it could not be loaded".into());
        }
        Ok(Some(Skill { name, description, file: shown.to_owned() }))
    }

    fn notice(&mut self, shown: &str, why: &str) {
        self.notices.push(format!("skill {shown}: {why}; it is left out"));
    }
}

fn check_name(name: &str) -> Result<(), String> {
    let plain = !name.is_empty()
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !(name.starts_with('-') || name.ends_with('-') || name.contains("--"));
    if !plain {
        return Err(format!("the name {name:?} is not lowercase letters, digits and single hyphens"));
    }
    if name.len() > MAX_NAME_CHARS {
        return Err(format!("the name has more than {MAX_NAME_CHARS} characters"));
    }
    Ok(())
}
