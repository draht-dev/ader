//! Whose files a program can change under bubblewrap. The kernel copies a file or folder into the overlay before its first
//! change, with owner and group, and only the user and their main group exist in there. What belongs to anybody else
//! cannot be copied and so not be changed (draht-dev/ader#79). Landlock has no such limit.

use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;

use rustix::process::{getgid, getgroups, getuid};

/// What programs print, in lower case, when the kernel cannot copy a file: with glibc, with musl, and the name of the
/// error, which Node adds.
const SIGNS: [&str; 3] =
    ["value too large for defined data type", "value too large for data type", "eoverflow"];

/// Why bubblewrap cannot change most of `entries`, which lie directly in `folder`, and what the user can do about it. The
/// owner of the folder itself does not matter, because ader makes the top of the overlay. A few entries of somebody else
/// are no reason to give up bubblewrap: [`hint`] speaks of those.
pub fn problem(entries: impl Iterator<Item = Metadata>, folder: &str) -> Option<(String, Option<String>)> {
    let (user, main) = (getuid().as_raw(), getgid().as_raw());
    // How many belong to which group, and to other users (`None`).
    let mut owners: BTreeMap<Option<u32>, usize> = BTreeMap::new();
    for entry in entries {
        *owners.entry((entry.uid() == user).then(|| entry.gid())).or_default() += 1;
    }
    let own = owners.remove(&Some(main)).unwrap_or(0);
    if owners.values().sum::<usize>() <= own {
        return None;
    }
    let (owner, _) = owners.into_iter().max_by_key(|(_, count)| *count)?;
    let place = if folder == "." { "here".to_owned() } else { format!("in `{folder}`") };
    let Some(group) = owner else {
        return Some((format!("bubblewrap cannot change files of another user, as they are {place}"), None));
    };
    let (name, main) = (group_name(group), shown(main));
    let why = format!(
        "bubblewrap cannot change files of the group `{}` {place}, because your main group is `{main}`",
        shown(group)
    );
    // `sg` takes a name, and only of a group the user is in.
    let member = getgroups().is_ok_and(|groups| groups.iter().any(|gid| gid.as_raw() == group));
    let start = name
        .filter(|_| member)
        .map_or(String::new(), |name| format!("`sg {name} -c ader` starts ader with that group, and "));
    Some((why, Some(format!("{start}`chgrp -hR {main} {}` gives the files to yours", quoted(folder)))))
}

/// For a program that failed under bubblewrap, from what it printed.
pub fn hint(output: [&[u8]; 2]) -> Option<String> {
    let shows = |text: &[u8]| {
        let text = String::from_utf8_lossy(text).to_lowercase();
        SIGNS.iter().any(|sign| text.contains(sign))
    };
    output.into_iter().any(shows).then(|| {
        let main = shown(getgid().as_raw());
        format!(
            "Some of these files belong to another group than the user's main group (`{main}`), and bubblewrap cannot \
             change those. Tell the user: `find . ! -group {main}` lists them, `chgrp -h {main} <file>` repairs it."
        )
    })
}

fn shown(gid: u32) -> String {
    group_name(gid).unwrap_or_else(|| gid.to_string())
}

fn group_name(gid: u32) -> Option<String> {
    let groups = fs::read_to_string("/etc/group").ok()?;
    groups.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        (fields.nth(1)?.parse() == Ok(gid)).then(|| name.to_owned())
    })
}

/// `path` as a shell takes it.
fn quoted(path: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-/".contains(c);
    if path.chars().all(plain) {
        path.to_owned()
    } else {
        format!("'{}'", path.replace('\'', r"'\''"))
    }
}
