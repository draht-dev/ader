//! The list of an index. The file itself is never taken from a program: an entry in it can lie below `.git`, where a later
//! checkout would write it, and its bits and times can hide a change.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use super::process::{Ask, Git, Sees};
use super::Halt;

/// The name of the empty file, which is also what a file announced with `git add -N` has.
const EMPTY: [&str; 2] = [
    "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
    "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813",
];
/// Such an entry, in what `ls-files --debug` prints.
const ANNOUNCED: u32 = 1 << 29;

/// Mode, object and stage: more than one for a file with a conflict.
pub type Entry = (String, String, String);
/// By path.
pub type Entries = BTreeMap<Vec<u8>, Vec<Entry>>;

/// The entries of the index at `file`, or of the repository's own. `file` is also where to look for its version.
pub fn entries(git: &Git<'_>, repo: &Path, sees: Sees, file: &Path, own: bool) -> Result<Entries, Halt> {
    let version =
        version(file).map_err(|e| Halt::Failed(format!("cannot read an index of the repository: {e}")))?;
    let Some(version) = version else { return Ok(Entries::new()) };
    // The bits of an entry are only in later versions, and printing them all takes twice as long.
    let args: &[&str] =
        if version == 2 { &["ls-files", "-s", "-z"] } else { &["ls-files", "-s", "-z", "--debug"] };
    let list = git.ask(&Ask { index: (!own).then_some(file), ..Ask::new(repo, sees, args) })?;
    parse(&list).ok_or_else(|| Halt::Failed("git ls-files: its list cannot be read".into()))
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

fn parse(list: &[u8]) -> Option<Entries> {
    let mut found = Entries::new();
    let mut rest = list;
    while !rest.is_empty() {
        let end = rest.iter().position(|b| *b == 0)?;
        let (entry, after) = (&rest[..end], &rest[end + 1..]);
        let tab = entry.iter().position(|b| *b == b'\t')?;
        let mut words = std::str::from_utf8(&entry[..tab]).ok()?.split(' ').map(str::to_owned);
        let (mode, object, stage) = (words.next()?, words.next()?, words.next()?);
        let details = after.starts_with(b"  ctime: ");
        let mut announced = false;
        rest = after;
        if details {
            let end = after.windows(7).position(|part| part == b"flags: ")? + 7;
            let line = after[end..].iter().position(|b| *b == b'\n')?;
            let flags = u32::from_str_radix(std::str::from_utf8(&after[end..end + line]).ok()?, 16).ok()?;
            announced = flags & ANNOUNCED != 0 && EMPTY.contains(&object.as_str());
            rest = &after[end + line + 1..];
        }
        // Nothing is staged yet of an announced file. Taken over it would be staged as an empty one.
        if !announced {
            found.entry(entry[tab + 1..].to_vec()).or_default().push((mode, object, stage));
        }
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_with_details_leaves_out_what_is_only_announced() {
        let empty = EMPTY[0];
        let list = format!(
            "100644 {empty} 0\tempty\0  ctime: 1:2\n  size: 0\tflags: 0\n100644 {empty} 0\tnew\nline\0  ctime: 0:0\n  \
             size: 0\tflags: 20004000\n120000 {empty} 2\tb\tc\0  ctime: 1:2\n  size: 0\tflags: 2000\n"
        );
        let found = parse(list.as_bytes()).unwrap();
        assert_eq!(found.keys().map(|k| &k[..]).collect::<Vec<_>>(), [&b"b\tc"[..], b"empty"]);
        assert_eq!(found[&b"b\tc"[..]], [("120000".into(), empty.into(), "2".into())]);
        assert!(parse(b"100644 abc 0\tcut").is_none() && parse(b"100644\t\0").is_none());
    }
}
