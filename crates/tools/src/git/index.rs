//! The list of an index. The file itself is never taken from a program: an entry in it can lie below `.git`, where a later
//! checkout would write it, and its bits and times can hide a change.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use super::process::{Ask, Git, Sees};
use super::repo::Repository;
use super::Halt;

/// The name of the empty file, which is also what a file announced with `git add -N` has.
const EMPTY: [&[u8]; 2] = [
    b"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
    b"473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813",
];
/// Such an entry, in what `ls-files --debug` prints.
const ANNOUNCED: u32 = 1 << 29;
/// What it has here for its stage. Nothing is staged yet of the file: taken over it would be staged as an empty one.
const NO_STAGE: &str = "announced";
/// One whose file is not in the project, because it is outside of what a sparse checkout has.
const OUTSIDE: u32 = 1 << 30;

/// Mode, object and stage: more than one for a file with a conflict.
pub type Entry = (String, String, String);
/// By path.
pub type Entries = BTreeMap<Vec<u8>, Vec<Entry>>;

/// What Git lists of an index.
#[derive(Debug, Default)]
pub struct List {
    pub entries: Entries,
    /// The paths that a sparse checkout leaves out.
    pub outside: BTreeSet<Vec<u8>>,
}

/// The index at `file`, or of the repository's own. `file` is also where to look for its version.
pub fn list(git: &Git<'_>, repo: &Path, sees: Sees, file: &Path, own: bool) -> Result<List, Halt> {
    let cannot = |e| Halt::Failed(format!("cannot read an index of the repository: {e}"));
    let Some(version) = version(file).map_err(cannot)? else { return Ok(List::default()) };
    // The bits of an entry are only in later versions, and printing them all takes twice as long. Of an index in two files
    // each has a version. The other file is next to the repository's index, or next to the program's.
    let mut folders = [Some(repo), file.parent()].into_iter().flatten();
    let split =
        folders.try_fold(false, |found, folder| Ok(found || may_be_split(folder)?)).map_err(cannot)?;
    let plain = version == 2 && !split;
    let args: &[&str] = if plain { &["ls-files", "-s", "-z"] } else { &["ls-files", "-s", "-z", "--debug"] };
    let list = git.ask(&Ask { index: (!own).then_some(file), ..Ask::new(repo, sees, args) })?;
    parse(&list).ok_or_else(|| Halt::Failed("git ls-files: its list cannot be read".into()))
}

/// Whether an index in `folder` can have most of its entries in another file, `sharedindex.<hex>`.
fn may_be_split(folder: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(folder)? {
        if entry?.file_name().as_encoded_bytes().starts_with(b"sharedindex.") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The version in the first bytes of an index, `None` if there is no file.
fn version(file: &Path) -> io::Result<Option<u32>> {
    let mut head = [0; 8];
    match File::open(file) {
        Ok(mut file) => file.read_exact(&mut head)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    Ok(Some(u32::from_be_bytes([head[4], head[5], head[6], head[7]])))
}

fn parse(list: &[u8]) -> Option<List> {
    let (mut found, mut outside) = (Entries::new(), BTreeSet::new());
    let mut rest = list;
    while !rest.is_empty() {
        let end = rest.iter().position(|b| *b == 0)?;
        let (entry, after) = (&rest[..end], &rest[end + 1..]);
        let tab = entry.iter().position(|b| *b == b'\t')?;
        let mut words = std::str::from_utf8(&entry[..tab]).ok()?.split(' ').map(str::to_owned);
        let (mode, object, mut stage) = (words.next()?, words.next()?, words.next()?);
        let details = after.starts_with(b"  ctime: ");
        rest = after;
        if details {
            let end = after.windows(7).position(|part| part == b"flags: ")? + 7;
            let line = after[end..].iter().position(|b| *b == b'\n')?;
            let flags = u32::from_str_radix(std::str::from_utf8(&after[end..end + line]).ok()?, 16).ok()?;
            if flags & ANNOUNCED != 0 && EMPTY.contains(&object.as_bytes()) {
                stage = NO_STAGE.to_owned();
            }
            if flags & OUTSIDE != 0 {
                outside.insert(entry[tab + 1..].to_vec());
            }
            rest = &after[end + line + 1..];
        }
        found.entry(entry[tab + 1..].to_vec()).or_default().push((mode, object, stage));
    }
    Some(List { entries: found, outside })
}

/// The user's index as it is now, in a file of the call.
#[derive(Debug)]
pub struct Snapshot {
    pub file: PathBuf,
    /// What is in it and where it is from, `None` if there is no index.
    pub live: Option<(Vec<u8>, Metadata)>,
    pub entries: Entries,
}

impl Snapshot {
    /// An error if somebody staged something since the program started.
    pub fn take(git: &Git<'_>, repo: &Repository, name: &str) -> Result<Self, Halt> {
        let path = repo.own.join("index");
        let cannot = |e: io::Error| Halt::Failed(format!("cannot read {}: {e}", path.display()));
        let live = read(&path).map_err(cannot)?;
        let bytes = live.as_ref().map(|(bytes, _)| bytes.as_slice());
        let file = git.scratch().join(name);
        put(&file, bytes).map_err(cannot)?;
        let list = |file: &Path| list(git, &repo.own, Sees::Live, file, false).map(|list| list.entries);
        let entries = list(&file)?;
        let kept = repo.kept.as_deref().map(fs::read).transpose().map_err(cannot)?;
        // `git status` writes the file again, too.
        if kept.as_deref() != bytes && repo.kept.as_deref().map_or(Ok(Entries::new()), list)? != entries {
            return Err(Halt::Theirs(vec![(path, "changed".into())]));
        }
        Ok(Self { file, live, entries })
    }
}

/// A file of the repository with its metadata, `None` if there is none.
pub fn read(path: &Path) -> io::Result<Option<(Vec<u8>, Metadata)>> {
    let mut file = match ader_hooks::open_regular(OpenOptions::new().read(true), path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some((bytes, file.metadata()?)))
}

/// Writes `text` to `path`, or removes the file.
pub fn put(path: &Path, text: Option<&[u8]>) -> io::Result<()> {
    match text {
        Some(text) => fs::write(path, text),
        None => {
            fs::remove_file(path)
                .or_else(|e| if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
        }
    }
}

/// What turns one list of entries into another.
#[derive(Debug, Default)]
pub struct Difference {
    /// For `git update-index -z --index-info`.
    pub text: Vec<u8>,
    /// The files that new entries name.
    pub objects: Vec<String>,
}

/// `None` if they are the same. Git cannot be told to announce a file here, only to forget one.
pub fn difference(from: &Entries, to: &Entries) -> Option<Difference> {
    let Difference { mut text, mut objects } = Difference::default();
    let changed = from.keys().chain(to.keys()).filter(|path| from.get(*path) != to.get(*path));
    let changed: std::collections::BTreeSet<_> = changed.collect();
    for path in changed {
        let mut add = |head: String| {
            text.extend_from_slice(head.as_bytes());
            text.extend_from_slice(path);
            text.push(0);
        };
        if let Some((_, object, _)) = from.get(path).and_then(|old| old.first()) {
            add(format!("0 {}\t", "0".repeat(object.len())));
        }
        let staged = to.get(path).into_iter().flatten().filter(|(.., stage)| stage != NO_STAGE);
        for (mode, object, stage) in staged {
            add(format!("{mode} {object} {stage}\t"));
            // The commit of a submodule is not in this repository.
            if mode != "160000" {
                objects.push(object.clone());
            }
        }
    }
    (!text.is_empty()).then_some(Difference { text, objects })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_is_only_announced_is_never_staged_but_can_be_forgotten() {
        let empty = std::str::from_utf8(EMPTY[0]).unwrap();
        let list = format!(
            "100644 {empty} 0\tempty\0  ctime: 1:2\n  size: 0\tflags: 0\n100644 {empty} 0\tnew\nline\0  ctime: 0:0\n  \
             size: 0\tflags: 20004000\n120000 {empty} 2\tb\tc\0  ctime: 1:2\n  size: 0\tflags: 2000\n"
        );
        let List { entries: found, outside } = parse(list.as_bytes()).unwrap();
        assert!(outside.is_empty());
        assert_eq!(found.keys().map(|k| &k[..]).collect::<Vec<_>>(), [&b"b\tc"[..], b"empty", b"new\nline"]);
        assert_eq!(found[&b"b\tc"[..]], [("120000".into(), empty.into(), "2".into())]);
        let mut without = found.clone();
        without.remove(&b"new\nline"[..]);
        assert!(difference(&without, &found).is_none());
        let gone = difference(&found, &without).unwrap();
        assert_eq!(gone.text, format!("0 {}\tnew\nline\0", "0".repeat(40)).into_bytes());
        assert!(parse(b"100644 abc 0\tcut").is_none() && parse(b"100644\t\0").is_none());
    }

    #[test]
    fn a_path_that_differs_is_replaced_with_all_its_stages() {
        let entries = |list: &str| parse(list.replace('|', "\0").as_bytes()).unwrap().entries;
        let before = entries("100644 aa 0\tsame|100644 bb 0\tclash|100644 cc 0\tgone|");
        let after = entries("100644 aa 0\tsame|100644 d1 1\tclash|100644 d2 2\tclash|160000 ee 0\tsub|");
        let Difference { text, objects } = difference(&before, &after).unwrap();
        let expected = "0 00\tclash|100644 d1 1\tclash|100644 d2 2\tclash|0 00\tgone|160000 ee 0\tsub|";
        assert_eq!(String::from_utf8(text).unwrap().replace('\0', "|"), expected);
        assert_eq!(objects, ["d1", "d2"]);
        assert!(difference(&before, &before).is_none());
    }
}
