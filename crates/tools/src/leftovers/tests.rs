use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};

use ader_config::Allow;
use rustix::fs::mkdirat;
use tempfile::TempDir;

use super::*;

type Step = Box<dyn FnMut(&OsStr)>;

thread_local! {
    /// What somebody else does when nothing is left in the directory of that name.
    static MEANWHILE: RefCell<Option<Step>> = const { RefCell::new(None) };
}

pub(super) fn before_going_up(name: &OsStr) {
    MEANWHILE.with(|step| {
        if let Some(step) = &mut *step.borrow_mut() {
            step(name);
        }
    });
}

fn meanwhile<T>(step: impl FnMut(&OsStr) + 'static, body: impl FnOnce() -> T) -> T {
    MEANWHILE.with(|slot| *slot.borrow_mut() = Some(Box::new(step)));
    let result = body();
    MEANWHILE.with(|slot| *slot.borrow_mut() = None);
    result
}

fn project() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    (dir, root)
}

/// The clean-up of a project where programs may write everything and nothing protected was there before.
fn clean(root: &Path) -> Planted {
    let allow = Allow { read: vec![".".into()], write: vec![".".into()], exec: vec![], net: vec![] };
    let sb = Sandbox::new(root, &allow).unwrap();
    remove_planted(&sb, &[root.to_owned()], &BTreeSet::new())
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn set(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Nests directories called \`name\` in \`dir\`, more than a path can name. Returns the innermost one.
fn nest(dir: &Path, name: &str, levels: usize) -> OwnedFd {
    let mut at = openat(CWD, dir, path_flags(), Mode::empty()).unwrap();
    for _ in 0..levels {
        mkdirat(&at, name, Mode::RWXU).unwrap();
        at = openat(&at, name, path_flags(), Mode::empty()).unwrap();
    }
    at
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

// ---- the search ----

#[test]
fn a_closed_directory_is_searched_and_gets_its_mode_back() {
    let (_dir, root) = project();
    let closed = [("a/b/c", 0o000), ("a/b", 0o500), ("a/d", 0o044), ("a", 0o600)];
    for (name, _) in closed {
        fs::create_dir_all(root.join(name)).unwrap();
        fs::write(root.join(name).join("HEAD"), "x").unwrap();
    }
    for (name, mode) in closed {
        set(&root.join(name), mode);
    }
    let planted = clean(&root);
    // From the outside to the inside, or the test gets nowhere.
    for (name, before) in closed.into_iter().rev() {
        let path = root.join(name);
        assert_eq!(mode(&path), before, "{name}");
        set(&path, 0o700);
        assert!(!path.join("HEAD").exists(), "{name}: {planted:?}");
    }
    assert_eq!((planted.count, planted.incomplete), (4, None));
}

#[test]
fn a_closed_directory_above_the_project_does_not_keep_the_search_out() {
    if geteuid().is_root() {
        return;
    }
    let (_dir, base) = project();
    let above = base.join("above");
    let root = above.join("parent/project");
    fs::create_dir_all(root.join("src/.git")).unwrap();
    let allow = Allow { read: vec![".".into()], write: vec!["src".into()], exec: vec![], net: vec![] };
    let sb = Sandbox::new(&root, &allow).unwrap();
    set(&above.join("parent"), 0o000);
    set(&above, 0o600);
    let planted = remove_planted(&sb, &[root.join("src")], &BTreeSet::new());
    assert_eq!(mode(&above), 0o600);
    set(&above, 0o700);
    assert_eq!(mode(&above.join("parent")), 0o000);
    set(&above.join("parent"), 0o700);
    assert!(names(&root.join("src")).is_empty(), "{planted:?}");
    assert_eq!(planted.incomplete, None);
}

#[test]
fn a_link_leads_the_search_nowhere() {
    let (_outside_dir, outside) = project();
    fs::create_dir_all(outside.join("closed")).unwrap();
    fs::create_dir_all(outside.join("repo/.git")).unwrap();
    set(&outside.join("closed"), 0o000);
    let (_dir, root) = project();
    symlink(outside.join("closed"), root.join("closed")).unwrap();
    symlink(&outside, root.join("up")).unwrap();
    // This one is new itself.
    symlink(outside.join("repo/.git"), root.join(".git")).unwrap();
    let planted = clean(&root);
    assert_eq!(names(&root), ["closed", "up"]);
    assert_eq!((planted.count, planted.incomplete), (1, None));
    assert!(outside.join("repo/.git").exists());
    assert_eq!(mode(&outside.join("closed")), 0o000);
    set(&outside.join("closed"), 0o700);
}

/// Another program can put a link in the place of a directory after ader resolved the write roots.
#[test]
fn a_write_root_that_became_a_link_is_not_searched() {
    let (_other_dir, other) = project();
    fs::create_dir_all(other.join("out/.git")).unwrap();
    let (_dir, root) = project();
    fs::create_dir_all(root.join("area/out")).unwrap();
    let allow = Allow { read: vec![".".into()], write: vec!["area/out".into()], exec: vec![], net: vec![] };
    let sb = Sandbox::new(&root, &allow).unwrap();
    fs::remove_dir_all(root.join("area")).unwrap();
    symlink(&other, root.join("area")).unwrap();
    let planted = remove_planted(&sb, &[root.join("area/out")], &BTreeSet::new());
    assert!(other.join("out/.git").exists());
    assert_eq!((planted.count, planted.incomplete), (0, None));
}

#[test]
fn a_directory_that_no_search_reaches_goes_as_a_whole() {
    let (_dir, root) = project();
    drop(nest(&root, "d", 300));
    let deepest: PathBuf = std::iter::repeat_n("d", 256).collect();
    fs::write(root.join(&deepest).join("file"), "x").unwrap();
    // Longer than a path can be, although there are only 20 of them.
    let name = "n".repeat(250);
    drop(nest(&root, &name, 20));
    let planted = clean(&root);
    assert_eq!((planted.count, &planted.incomplete), (2, &None));
    assert!(planted.removed.iter().all(|(_, why)| why == "nested too deep, removed"), "{planted:?}");
    assert_eq!(names(&root.join(&deepest)), ["file"], "the limit itself is searched");
    let long: PathBuf = std::iter::repeat_n(&name, 15).collect();
    assert!(root.join(long).exists());
    // What is left can be searched, so the next program is not refused.
    assert_eq!(clean(&root).count, 0);
}

#[test]
fn the_first_paths_are_named_and_all_are_counted() {
    let (_dir, root) = project();
    for i in 0..25 {
        fs::create_dir_all(root.join(format!("{i}/.git"))).unwrap();
    }
    let planted = clean(&root);
    assert_eq!((planted.removed.len(), planted.kept.len(), planted.count), (NAMED, 0, 25));
    assert!((0..25).all(|i| names(&root.join(i.to_string())).is_empty()));
}

/// The rest is searched all the same.
#[test]
fn a_root_that_cannot_be_searched_is_reported() {
    // Closed, and not of this user.
    let closed = Path::new("/root");
    if geteuid().is_root()
        || fs::read_dir(closed).map_or_else(|e| e.kind(), |_| io::ErrorKind::Other)
            != io::ErrorKind::PermissionDenied
    {
        return;
    }
    let (_dir, root) = project();
    fs::create_dir_all(root.join(".git")).unwrap();
    let allow = Allow { read: vec![".".into()], write: vec![".".into()], exec: vec![], net: vec![] };
    let sb = Sandbox::new(&root, &allow).unwrap();
    let planted = remove_planted(&sb, &[closed.to_owned(), root.clone()], &BTreeSet::new());
    assert_eq!(planted.count, 1);
    assert_eq!(planted.incomplete.unwrap(), "cannot search /root: Permission denied (os error 13)");
}

// ---- the removal ----

/// On a small stack, so that a step per level would not fit.
fn remove_on_a_small_stack(path: &Path) -> io::Result<()> {
    let path = path.to_owned();
    let small = std::thread::Builder::new().stack_size(128 << 10);
    small.spawn(move || remove_tree(&path)).unwrap().join().unwrap()
}

#[test]
fn a_directory_is_removed_however_deep_it_goes() {
    let (_dir, root) = project();
    let tree = root.join("tree");
    fs::create_dir(&tree).unwrap();
    let bottom = nest(&tree, "d", 3_000);
    for name in ["d", "e"] {
        mkdirat(&bottom, name, Mode::RWXU).unwrap();
    }
    // While it is open the system keeps all the directories above it in memory, and each removal gets slower.
    drop(bottom);
    fs::create_dir_all(tree.join("d/beside/it")).unwrap();
    fs::write(tree.join("d/d/file"), "x").unwrap();
    remove_on_a_small_stack(&tree).unwrap();
    assert!(names(&root).is_empty(), "{:?}", names(&root));
}

#[test]
fn neither_a_closed_directory_nor_a_link_stops_the_removal_or_leads_it_elsewhere() {
    let (_outside_dir, outside) = project();
    fs::create_dir(outside.join("dir")).unwrap();
    fs::write(outside.join("dir/file"), "keep").unwrap();
    let (_dir, root) = project();
    let tree = root.join("tree");
    fs::create_dir_all(tree.join("a/b/c")).unwrap();
    fs::create_dir_all(tree.join("e")).unwrap();
    fs::write(tree.join("a/b/c/file"), "x").unwrap();
    symlink(&outside, tree.join("a/b/up")).unwrap();
    symlink(outside.join("dir/file"), tree.join("a/link")).unwrap();
    symlink("nowhere", tree.join("a/b/c/gone")).unwrap();
    for (path, mode) in [("a/b/c/file", 0), ("a/b/c", 0), ("a/b", 0o500), ("a", 0o444), ("e", 0), ("", 0)] {
        set(&tree.join(path), mode);
    }
    remove_tree(&tree).unwrap();
    assert!(names(&root).is_empty(), "{:?}", names(&root));
    assert_eq!(fs::read_to_string(outside.join("dir/file")).unwrap(), "keep");
}

#[test]
fn what_was_moved_away_meanwhile_does_not_lead_the_removal_elsewhere() {
    let (_dir, root) = project();
    for name in ["b", "c"] {
        fs::create_dir_all(root.join("tree/a").join(name)).unwrap();
        // Where one of them goes there are others of the same names.
        fs::create_dir_all(root.join("mine").join(name)).unwrap();
        fs::write(root.join("mine").join(name).join("file"), "keep").unwrap();
    }
    let base = root.clone();
    let step = move |name: &OsStr| {
        // The first of the two. The other one is still to be removed.
        if name == "b" || name == "c" {
            fs::rename(base.join("tree/a").join(name), base.join("mine/moved")).unwrap();
        }
    };
    let e = meanwhile(step, || remove_tree(&root.join("tree"))).unwrap_err();
    assert!(e.to_string().contains("moved away"), "{e}");
    assert_eq!(names(&root.join("mine")), ["b", "c", "moved"]);
    for name in ["b", "c"] {
        assert_eq!(fs::read_to_string(root.join("mine").join(name).join("file")).unwrap(), "keep");
    }
}

#[test]
fn what_cannot_be_removed_loses_its_name_and_the_rest_goes() {
    let (_dir, root) = project();
    let sub = root.join("sub");
    for name in ["objects/pack", "refs"] {
        fs::create_dir_all(sub.join(".git").join(name)).unwrap();
    }
    fs::write(sub.join(".git/config"), "x").unwrap();
    for i in 0..20 {
        fs::create_dir_all(root.join(format!("more/{i}/.git"))).unwrap();
    }
    let at = sub.clone();
    // Somebody writes into the directory that was just emptied.
    let step = move |name: &OsStr| {
        if name == "pack" {
            let git = fs::read_dir(&at).unwrap().next().unwrap().unwrap().path();
            fs::write(git.join("objects/pack/new"), "x").unwrap();
        }
    };
    let planted = meanwhile(step, || clean(&root));
    let left = names(&sub);
    assert!(left.len() == 1 && left[0].starts_with("ader-removed-"), "{left:?}");
    assert_eq!(names(&sub.join(&left[0])), ["objects"], "the rest is gone");
    // It is not lost among the others.
    let [(path, why)] = &planted.kept[..] else { panic!("{planted:?}") };
    assert_eq!(path, &sub.join(".git"));
    assert!(why.starts_with("could NOT be removed: ") && why.contains(&left[0]), "{why}");
    assert_eq!((planted.removed.len(), planted.count), (NAMED, 21));
}
