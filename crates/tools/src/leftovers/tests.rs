use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

use ader_config::Allow;
use tempfile::TempDir;

use super::*;

type Step = Box<dyn FnMut(&OsStr)>;

thread_local! {
    /// What somebody else does with the directory of that name: when the search has seen it and is about to open it or to
    /// take it away, and when the removal has emptied it.
    static MEANWHILE: RefCell<Option<Step>> = const { RefCell::new(None) };
}

pub(super) fn somebody_else_acts(name: &OsStr) {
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

/// Goes with everything in it, also with what ader closed.
struct Gone(TempDir);

impl Drop for Gone {
    fn drop(&mut self) {
        let _ = remove_tree(self.0.path());
    }
}

/// A directory with an `.ader`, as every project has it before a program starts.
fn project() -> (Gone, PathBuf) {
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join(".ader")).unwrap();
    (Gone(dir), root)
}

fn sandbox(root: &Path, write: &str) -> Sandbox {
    let allow = Allow {
        read: vec![".".into()],
        write: vec![write.into()],
        exec: vec![],
        net: vec![],
        env_files: false,
    };
    Sandbox::new(root, &allow).unwrap()
}

/// What a program was given: all of `dirs`, with everything in them.
fn given(roots: &[&Path], dirs: &[&Path]) -> Native {
    let dirs = dirs.iter().map(|dir| fs::symlink_metadata(dir).unwrap()).filter(fs::Metadata::is_dir);
    Native {
        roots: roots.iter().map(|root| (*root).to_owned()).collect(),
        dirs: dirs.map(|meta| (meta.dev(), meta.ino())).collect(),
    }
}

/// The clean-up of the project `root` after a program that could write in all of `roots`. As always, it was given what is
/// in the project's own directory, but not that directory itself.
fn clean_roots(root: &Path, roots: &[&Path]) -> Planted {
    let inside: Vec<PathBuf> = names(root).into_iter().map(|name| root.join(name)).collect();
    let (project, mut dirs): (Vec<&Path>, Vec<&Path>) = roots.iter().partition(|dir| **dir == root);
    dirs.extend(project.iter().flat_map(|_| &inside).map(PathBuf::as_path));
    remove_planted(&sandbox(root, "."), &given(roots, &dirs), &scratch(root))
}

/// The program's own directory. In most tests it is not there.
fn scratch(root: &Path) -> PathBuf {
    root.join(".ader/scratch")
}

fn clean(root: &Path) -> Planted {
    clean_roots(root, &[root])
}

/// The number of each name in a list, and where it was.
fn lines(list: &Path) -> Vec<(usize, String)> {
    let text = fs::read_to_string(list).unwrap();
    let lines = text.lines().filter_map(|line| line.split_once('\t'));
    lines.map(|(number, was)| (number.parse().unwrap(), was.to_owned())).collect()
}

/// Where the names on the shelf were, in the order of their numbers.
fn listed(planted: &Planted) -> Vec<String> {
    lines(planted.list.as_ref().unwrap()).into_iter().map(|(_, was)| was).collect()
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn set(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Nests directories called `name` in `dir`, more than a path can name. Returns the innermost one.
fn nest(dir: &Path, name: &str, levels: usize) -> OwnedFd {
    let mut at = openat(CWD, dir, path_flags(), Mode::empty()).unwrap();
    for _ in 0..levels {
        mkdirat(&at, name, Mode::RWXU).unwrap();
        at = openat(&at, name, path_flags(), Mode::empty()).unwrap();
    }
    at
}

/// Without `.ader`.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.retain(|name| name != ".ader");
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
    fs::create_dir(root.join(".ader")).unwrap();
    let src = root.join("src");
    let (sb, given) = (sandbox(&root, "src"), given(&[&src], &[&src]));
    set(&above.join("parent"), 0o000);
    set(&above, 0o600);
    let planted = remove_planted(&sb, &given, &scratch(&root));
    assert_eq!(mode(&above), 0o600);
    set(&above, 0o700);
    assert_eq!(mode(&above.join("parent")), 0o000);
    set(&above.join("parent"), 0o700);
    assert!(names(&src).is_empty(), "{planted:?}");
    assert_eq!((listed(&planted), planted.incomplete), (vec!["src/.git".to_owned()], None));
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
    fs::create_dir(root.join("sub")).unwrap();
    symlink(outside.join("repo/.git"), root.join("sub/.git")).unwrap();
    let planted = clean(&root);
    assert!(names(&root.join("sub")).is_empty(), "{planted:?}");
    assert_eq!((planted.count, planted.incomplete), (1, None));
    assert!(outside.join("repo/.git").exists());
    assert_eq!(mode(&outside.join("closed")), 0o000);
    set(&outside.join("closed"), 0o700);
}

/// Here it is no link yet when the search sees it.
#[test]
fn a_link_that_comes_during_the_search_leads_it_nowhere() {
    let (_outside_dir, outside) = project();
    fs::create_dir(outside.join(".git")).unwrap();
    let (_dir, root) = project();
    let sub = root.join("area/sub");
    fs::create_dir_all(&sub).unwrap();
    let (at, to) = (sub.clone(), outside.clone());
    let step = move |name: &OsStr| {
        if name == "sub" {
            fs::remove_dir(&at).unwrap();
            symlink(&to, &at).unwrap();
        }
    };
    let planted = meanwhile(step, || clean(&root));
    assert!(sub.join(".git").exists(), "{planted:?}");
    assert_eq!((planted.count, planted.incomplete), (0, None));
}

/// Another program can put a link in the place of a directory after ader resolved the write roots.
#[test]
fn a_write_root_that_became_a_link_is_not_searched() {
    let (_other_dir, other) = project();
    fs::create_dir_all(other.join("out/.git")).unwrap();
    let (_dir, root) = project();
    fs::create_dir_all(root.join("area/out")).unwrap();
    let out = root.join("area/out");
    let (sb, given) = (sandbox(&root, "area/out"), given(&[&out], &[&out]));
    fs::remove_dir_all(root.join("area")).unwrap();
    symlink(&other, root.join("area")).unwrap();
    let planted = remove_planted(&sb, &given, &scratch(&root));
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
    assert!(planted.removed.iter().all(|(_, why)| why == "nested too deep, moved away"), "{planted:?}");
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
    fs::create_dir_all(root.join("a/.git")).unwrap();
    let planted = clean_roots(&root, &[closed, &root]);
    assert_eq!(planted.count, 1);
    assert_eq!(planted.incomplete.unwrap(), "cannot search /root: Permission denied (os error 13)");
}

#[test]
fn what_is_new_where_the_program_could_not_write_stays() {
    let (_dir, root) = project();
    let open = ["open", "shut/open", "replaced"].map(|dir| root.join(dir));
    open.iter().for_each(|dir| fs::create_dir_all(dir).unwrap());
    let (sb, given) = (sandbox(&root, "."), given(&[&root], &open.each_ref().map(PathBuf::as_path)));
    // Somebody moves one of them, and puts another directory in the place of another one.
    fs::rename(root.join("open"), root.join("shut/moved")).unwrap();
    fs::rename(root.join("replaced"), root.join("shut/old")).unwrap();
    let theirs = [
        "HEAD",
        "new/.git/HEAD",
        "replaced/.git",
        "replaced/sub/HEAD",
        "shut/.git",
        "shut/new/sub/ader.toml",
    ];
    let taken = ["shut/moved/sub/HEAD", "shut/old/.git", "shut/open/.git"];
    for path in theirs.iter().chain(&taken) {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), path).unwrap();
    }
    drop(nest(&root.join("shut"), "d", 300));
    let planted = remove_planted(&sb, &given, &scratch(&root));
    for path in theirs {
        assert_eq!(fs::read_to_string(root.join(path)).unwrap(), path);
    }
    assert!(root.join("shut").join("d/".repeat(300)).exists());
    let mut found = listed(&planted);
    found.sort();
    assert_eq!(found, taken);
    assert_eq!((planted.count, planted.incomplete), (3, None));
}

/// Nothing in it is given to a program. If it holds what ader cannot search, that is no reason to refuse every call.
#[test]
fn the_configuration_of_ader_is_not_searched() {
    let (_dir, root) = project();
    let closed = root.join("area/settings/closed");
    fs::create_dir_all(&closed).unwrap();
    fs::write(root.join("area/settings/ader.toml"), "").unwrap();
    let mut sb = sandbox(&root, ".");
    sb.protect_global_config(&root.join("area/settings/ader.toml")).unwrap();
    set(&closed, 0);
    let changed = || fs::symlink_metadata(&closed).map(|meta| (meta.ctime(), meta.ctime_nsec())).unwrap();
    let before = changed();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let planted = remove_planted(&sb, &given(&[&root], &[]), &scratch(&root));
    // The search would have opened and closed it.
    assert_eq!(changed(), before);
    assert_eq!((planted.count, planted.incomplete), (0, None));
}

// ---- where the names go ----

#[test]
fn what_is_taken_away_is_kept_with_a_note_where_it_was() {
    let (_dir, root) = project();
    fs::create_dir_all(root.join("a/.git/objects")).unwrap();
    fs::write(root.join("a/.git/objects/history"), "all of it").unwrap();
    // Its own mode does not keep it there, and what a program calls its directories does not forge a line.
    set(&root.join("a/.git"), 0o000);
    let odd = root.join("a").join(OsStr::from_bytes(b"b\n7\tc\xe9"));
    fs::create_dir(&odd).unwrap();
    fs::write(odd.join("HEAD"), "mine").unwrap();
    symlink("nowhere", root.join("a/HEAD")).unwrap();
    let planted = clean(&root);
    assert!(planted.removed.iter().all(|(_, how)| how == "moved away"), "{planted:?}");
    assert_eq!((planted.count, planted.kept.len(), planted.in_place), (3, 0, false));
    let list = planted.list.as_ref().unwrap();
    let shelf = &list.with_extension("");
    assert_eq!(names(&root.join(".ader/removed")).len(), 2);
    assert_eq!((list.parent().unwrap(), mode(list)), (&*root.join(".ader/removed"), 0o600));
    let name = shelf.file_name().unwrap().to_str().unwrap();
    assert!(fs::read_to_string(list).unwrap().contains(&format!("the directory `{name}`, each")));
    // A prompt that runs Git would run commands from the settings in there.
    assert_eq!(mode(shelf), 0);
    set(shelf, 0o700);
    assert_eq!(names(shelf), ["1", "2", "3"]);
    let place =
        |was: &str| shelf.join((listed(&planted).iter().position(|p| p == was).unwrap() + 1).to_string());
    assert_eq!(mode(&place("a/.git")), 0);
    set(&place("a/.git"), 0o700);
    assert_eq!(fs::read_to_string(place("a/.git").join("objects/history")).unwrap(), "all of it");
    assert_eq!(fs::read_to_string(place("a/b\\n7\\tc\\xe9/HEAD")).unwrap(), "mine");
    assert_eq!(fs::read_link(place("a/HEAD")).unwrap(), Path::new("nowhere"));
    // Another call has a place of its own.
    fs::write(root.join("a/HEAD"), "second").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let second = clean(&root);
    assert_ne!(second.list, planted.list);
    assert_eq!(listed(&second), ["a/HEAD"]);
}

/// Landlock does not keep a program from changing the mode of ader's own directory.
#[test]
fn a_closed_state_directory_is_no_obstacle() {
    let (_dir, root) = project();
    let removed = root.join(".ader/removed");
    fs::create_dir_all(&removed).unwrap();
    fs::create_dir_all(root.join("a/.git")).unwrap();
    set(&removed, 0o000);
    set(&root.join(".ader"), 0o000);
    let planted = clean(&root);
    assert_eq!(mode(&root.join(".ader")), 0o000);
    set(&root.join(".ader"), 0o700);
    assert_eq!(mode(&removed), 0o000);
    set(&removed, 0o700);
    assert_eq!(listed(&planted), ["a/.git"]);
}

/// The names in `dir` and below that nobody but ader gives.
fn renamed(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap().to_str().unwrap().starts_with("ader-removed-") {
            found.push(path.clone());
        }
        if fs::symlink_metadata(&path).unwrap().is_dir() {
            found.extend(renamed(&path));
        }
    }
    found
}

/// Nothing is deleted then either, and what is left hinders no later program.
#[test]
fn what_cannot_be_moved_to_the_shelf_gets_another_name_in_its_place() {
    let shared = TempDir::new_in("/dev/shm").ok().map(Gone);
    for what in ["no directory of ader", "a file in its place", "another file system"] {
        let (_dir, root) = project();
        let (state, mut area) = (root.join(".ader"), root.join("area"));
        if what == "another file system" {
            let device = |path: &Path| fs::metadata(path).unwrap().dev();
            let Some(other) = shared.as_ref().filter(|Gone(other)| device(other.path()) != device(&root))
            else {
                continue;
            };
            area = other.0.path().canonicalize().unwrap();
        } else {
            fs::remove_dir(&state).unwrap();
        }
        if what == "a file in its place" {
            fs::write(&state, "of the user").unwrap();
        }
        for (path, text) in [("HEAD", "main"), ("logs/HEAD", "log"), ("config", "settings"), ("sub/x", "x")] {
            let path = area.join("repo/.git").join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        set(&area.join("repo/.git"), 0o500);
        let planted = clean_roots(&root, &[&area]);
        assert_eq!((planted.count, planted.kept.len(), &planted.list), (3, 0, &None), "{what}: {planted:?}");
        assert!(planted.in_place, "{what}: nobody would say what to do with them");
        let first = &planted.removed[0];
        assert_eq!(first.0, area.join("repo/.git"), "{what}");
        assert!(first.1.starts_with("renamed to `ader-removed-git-"), "{what}: {}", first.1);
        let [git] = &names(&area.join("repo"))[..] else { panic!("{what}: {planted:?}") };
        let git = area.join("repo").join(git);
        assert_eq!(mode(&git), 0o500, "{what}");
        let mut texts: Vec<_> = renamed(&git).iter().map(|p| fs::read_to_string(p).unwrap()).collect();
        texts.sort();
        assert_eq!(texts, ["log", "main"], "{what}");
        assert_eq!(fs::read_to_string(git.join("config")).unwrap(), "settings", "{what}");
        assert_eq!(fs::read_to_string(git.join("sub/x")).unwrap(), "x", "{what}");
        assert_eq!(clean_roots(&root, &[&area]).count, 0, "{what}");
        if what == "another file system" {
            assert!(names(&state.join("removed")).is_empty(), "an empty shelf is of no use");
            // The list has only what is there.
            for dir in [&area, &root] {
                fs::create_dir_all(dir.join("new/.git")).unwrap();
            }
            let planted = clean_roots(&root, &[&area, &root]);
            assert_eq!((planted.count, listed(&planted)), (2, vec!["new/.git".to_owned()]));
        }
    }
}

fn shelf(root: &Path) -> Shelf {
    Shelf { state: root.join(".ader"), scratch: Scratch::Gone, made: None, closed: Vec::new() }
}

fn opened(dir: &Path) -> OwnedFd {
    openat(CWD, dir, path_flags(), Mode::empty()).unwrap()
}

fn disarmed(dir: &Path, name: &str) -> (bool, String) {
    disarm(opened(dir).as_fd(), OsStr::new(name), Errno::NOSPC, &Scratch::Gone)
}

/// Two aders in two containers can have the same process number, at the same moment.
#[test]
fn a_shelf_that_is_there_already_is_not_touched() {
    let (_dir, root) = project();
    let other = root.join(".ader/removed/now");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("1"), "of the other one").unwrap();
    let mut shelf = shelf(&root);
    let made = shelf.make("now".into());
    assert_eq!(made.as_ref().err(), Some(&Errno::EXIST));
    shelf.made = Some(made);
    assert!(shelf.leave().is_empty());
    assert_eq!(names(&root.join(".ader/removed")), ["now"]);
    assert_eq!((names(&other), mode(&other) & 0o700), (vec!["1".to_owned()], 0o700));
}

#[test]
fn without_a_list_there_is_no_shelf() {
    let (_dir, root) = project();
    let removed = root.join(".ader/removed");
    fs::create_dir(&removed).unwrap();
    fs::write(removed.join("now.txt"), "of the other one").unwrap();
    let mut shelf = shelf(&root);
    let made = shelf.make("now".into());
    assert_eq!(made.as_ref().err(), Some(&Errno::EXIST));
    shelf.made = Some(made);
    assert!(shelf.leave().is_empty());
    assert_eq!(names(&removed), ["now.txt"]);
    assert_eq!(fs::read_to_string(removed.join("now.txt")).unwrap(), "of the other one");
}

/// A network file system can say that a move failed, and not even say where the name is now.
#[test]
fn a_shelf_that_turns_out_not_to_be_empty_is_closed() {
    let (_dir, root) = project();
    let mut shelf = shelf(&root);
    let made = shelf.make("now".into()).unwrap();
    fs::create_dir(root.join(".ader/removed/now/1")).unwrap();
    shelf.made = Some(Ok(made));
    let doubts = shelf.leave();
    assert!(doubts.last().unwrap().starts_with("`.ader/removed/now.txt` may lack something"), "{doubts:?}");
    assert_eq!(names(&root.join(".ader/removed")), ["now", "now.txt"]);
    assert_eq!(mode(&root.join(".ader/removed/now")), 0);
}

/// Such a file system can do so for one name of many. What it moved is there then, under a number that is taken.
#[test]
fn a_move_with_an_unknown_end_keeps_its_line_and_its_number() {
    let (_dir, root) = project();
    fs::write(root.join("HEAD"), "x").unwrap();
    let dir = opened(&root);
    let mut shelf = shelf(&root);
    let mut take = |name: &str| shelf.take(dir.as_fd(), OsStr::new(name), Path::new(name));
    assert_eq!(take("gone"), Err(Errno::NOENT));
    let list = take("HEAD").unwrap();
    assert_eq!(lines(&list), [(1, "gone".to_owned()), (2, "HEAD".to_owned())]);
    assert_eq!(names(&list.with_extension("")), ["2"]);
    let doubts = shelf.leave();
    assert!(
        doubts.last().is_some_and(|it| it.contains(".txt` may lack something, or name something")),
        "{doubts:?}"
    );
}

/// Otherwise nobody would hear of it.
#[test]
fn what_came_to_the_shelf_without_a_word_is_reported() {
    for moved in [0, 1] {
        let (_dir, root) = project();
        for name in ["a/HEAD", "b/ader.toml", "c/gitdir"] {
            fs::create_dir(root.join(name).parent().unwrap()).unwrap();
            fs::write(root.join(name), name).unwrap();
        }
        let (at, mut seen) = (root.clone(), 0);
        let step = move |name: &OsStr| {
            let dir = match name.to_str() {
                Some("HEAD") => "a",
                Some("ader.toml") => "b",
                Some("gitdir") => "c",
                _ => return,
            };
            seen += 1;
            let path = at.join(dir).join(name);
            match seen {
                1 if moved == 1 => {}
                // It is on its way, but all that ader hears is that it is gone.
                2 => {
                    let made = fs::read_dir(at.join(".ader/removed")).unwrap().map(|e| e.unwrap().path());
                    fs::rename(path, made.filter(|path| path.is_dir()).last().unwrap().join("9")).unwrap();
                }
                _ => fs::remove_file(path).unwrap(),
            }
        };
        let planted = meanwhile(step, || clean(&root));
        assert_eq!(planted.count, moved, "{planted:?}");
        let said = planted.doubts.last().unwrap_or_else(|| panic!("{planted:?}"));
        assert!(said.contains(".txt` may lack something, or name something"), "{said}");
        // If there is nothing else to report, it has to be this.
        assert_eq!(planted.incomplete.is_some(), moved == 0, "{planted:?}");
    }
}

#[test]
fn a_move_never_replaces_what_is_there() {
    let (_dir, root) = project();
    for name in ["from", "to"] {
        fs::write(root.join(name), name).unwrap();
    }
    let dir = opened(&root);
    let to = |from: &str| relocate(dir.as_fd(), OsStr::new(from), None, "to");
    assert_eq!(to("from"), Err(Errno::EXIST));
    assert_eq!(["from", "to"].map(|name| fs::read_to_string(root.join(name)).unwrap()), ["from", "to"]);
    // What a network file system leaves that did it and lost the answer.
    assert_eq!(to("gone"), Ok(()));
}

/// Without the line nobody would know where it was.
#[test]
fn what_cannot_be_written_down_does_not_go_to_the_shelf() {
    let (_dir, root) = project();
    for name in ["a/.git", "b/.git"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    let mut shelf = shelf(&root);
    let mut made = shelf.make("now".into()).unwrap();
    // Writing to it fails, and cutting it back, too.
    made.lines = Some(File::options().write(true).open("/dev/full").unwrap());
    shelf.made = Some(Ok(made));
    for name in ["a", "b"] {
        let dir = opened(&root.join(name));
        assert!(shelf.take(dir.as_fd(), OsStr::new(".git"), Path::new("x")).is_err());
        assert_eq!(names(&root.join(name)), [".git"]);
        // From then on nobody can tell which lines are right.
        assert!(matches!(&shelf.made, Some(Ok(Made { lines: None, count: 0, .. }))));
    }
    assert!(shelf.leave().is_empty());
    assert!(names(&root.join(".ader/removed")).is_empty());
}

#[test]
fn the_user_is_told_what_is_wrong_with_the_shelf() {
    let (_dir, root) = project();
    let doubts = |spoil: &dyn Fn(&mut Made)| {
        let mut shelf = shelf(&root);
        let mut made = shelf.make(format!("{:?}", std::time::Instant::now())).unwrap();
        mkdirat(&made.dir, "1", Mode::RWXU).unwrap();
        made.count = 1;
        spoil(&mut made);
        shelf.made = Some(Ok(made));
        shelf.leave()
    };
    // For root a closed directory is open.
    assert_eq!(doubts(&|_| {}).len(), usize::from(geteuid().is_root()));
    // Nobody can change the mode of this one, not even root.
    let [open, ..] = &doubts(&|made| made.dir = opened(Path::new("/proc/self/fd")))[..] else { panic!() };
    assert!(open.contains("could not be closed: do not go into it"), "{open}");
    for lines in [None, Some("/dev/null")] {
        let doubts = doubts(&|made| made.lines = lines.map(|file| File::open(file).unwrap()));
        assert!(doubts.last().unwrap().contains(".txt` may lack something"), "{doubts:?}");
    }
    let doubts = doubts(&|made| mkdirat(&made.dir, "2", Mode::RWXU).unwrap());
    assert!(doubts.last().is_some_and(|it| it.contains(".txt` may lack something")), "{doubts:?}");
}

/// It goes with the call anyway, and it can be what fills the disk.
#[test]
fn the_programs_own_directory_goes_as_soon_as_a_name_cannot_be_moved() {
    let (_dir, root) = project();
    let own = TempDir::new().unwrap();
    let scratch = own.path().join("scratch");
    let clean = || remove_planted(&sandbox(&root, "."), &given(&[&root], &[&root.join("a")]), &scratch);
    for name in [root.join("a/.git"), scratch.join("cache")] {
        fs::create_dir_all(name).unwrap();
    }
    assert_eq!(listed(&clean()), ["a/.git"]);
    assert!(scratch.exists(), "there was room");

    fs::create_dir(root.join("a/.git")).unwrap();
    let (state, away) = (root.join(".ader"), root.join("away"));
    fs::rename(&state, &away).unwrap();
    // Here there is room again when that is gone.
    let step = move |name: &OsStr| {
        if name == "cache" {
            fs::rename(&away, &state).unwrap();
        }
    };
    let planted = meanwhile(step, clean);
    assert_eq!((listed(&planted), planted.in_place), (vec!["a/.git".to_owned()], false));
    assert!(!scratch.exists());
}

/// Somebody has to delete it by hand then: no program under Landlock starts before.
#[test]
fn a_directory_that_no_search_reaches_is_closed_without_a_shelf() {
    let (_dir, root) = project();
    fs::remove_dir(root.join(".ader")).unwrap();
    drop(nest(&root, "d", 300));
    let planted = clean(&root);
    let [(path, how)] = &planted.kept[..] else { panic!("{planted:?}") };
    assert_eq!(path.strip_prefix(&root).unwrap().components().count(), 257);
    // Under its own name, which does no harm: another one could come up in the list that ader is reading.
    assert_eq!((names(path.parent().unwrap()), mode(path)), (vec!["d".to_owned()], 0));
    assert_eq!((planted.count, planted.removed.len()), (1, 0));
    // For root a closed directory is open. Then nobody knows what is in there, and ader says so.
    let open =
        planted.incomplete.is_some_and(|why| why.ends_with("` is nested too deep, and could not be closed"));
    let closed = how.starts_with("nested too deep, closed, because it cannot be moved: ");
    assert_eq!((open, closed), (geteuid().is_root(), !geteuid().is_root()), "{how}");
}

/// A program can fill the disk, and then there is no shelf. This must not become a way to stop the search.
#[test]
fn protected_names_in_each_other_end_no_search_without_a_shelf_either() {
    let (_dir, root) = project();
    fs::remove_dir(root.join(".ader")).unwrap();
    for name in ["a", "b/.git", "c/.git"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    drop(nest(&root.join("b/.git"), ".git", 3000));
    // Half of what a call has.
    let small = std::thread::Builder::new().stack_size(1 << 20);
    let at = root.clone();
    let planted = small.spawn(move || clean(&at)).unwrap().join().unwrap();
    // As root it says that the last one is still open.
    assert_eq!((planted.incomplete.is_some(), planted.kept.len()), (geteuid().is_root(), 0), "{planted:?}");
    // They have other names, down to the one that nobody searches. That one is closed.
    let mut at = root.join("b");
    let mut levels = 0;
    while levels == 0 || mode(&at) != 0 {
        let [name] = &names(&at)[..] else { panic!("{levels}: {:?}", names(&at)) };
        assert!(name.starts_with("ader-removed-git-"), "{levels}: {name}");
        at.push(name);
        levels += 1;
    }
    assert!(too_deep(&root, &at) && !too_deep(&root, at.parent().unwrap()), "{levels}");
    assert!(names(&root.join("c"))[0].starts_with("ader-removed-git-"));
    assert_eq!(planted.count, levels + 1);
}

/// On a full disk a directory can have no room for another name. Here somebody has taken the permission away.
#[test]
fn what_cannot_even_be_renamed_is_closed() {
    if geteuid().is_root() {
        return;
    }
    let (_dir, root) = project();
    for dir in ["a/.git/sub/.git", "b", "c/sub", "d", ".ader/scratch"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("b/.git"), "gitdir: ../elsewhere").unwrap();
    // Its other name goes with the program's own directory, so this one must not be deleted.
    fs::write(scratch(&root).join("new"), "ref: refs/heads/main").unwrap();
    fs::hard_link(scratch(&root).join("new"), root.join("d/HEAD")).unwrap();
    fs::write(root.join("c/sub/HEAD"), "ref: refs/heads/main").unwrap();
    let at = root.clone();
    let step = move |name: &OsStr| {
        if protected_name(name) {
            ["a", "b", "c/sub", "d"].iter().for_each(|dir| set(&at.join(dir), 0o500));
        }
    };
    let mut planted = meanwhile(step, || clean(&root));
    planted.kept.sort();
    let closed = ["a/.git", "b/.git", "c/sub/HEAD", "d/HEAD"].map(|name| root.join(name));
    assert_eq!(
        planted.kept.iter().map(|(path, _)| path).collect::<Vec<_>>(),
        closed.iter().collect::<Vec<_>>()
    );
    for (path, how) in &planted.kept {
        assert!(how.starts_with("closed, because it cannot be moved: Permission denied"), "{how}");
        assert_eq!(mode(path), 0);
    }
    assert_eq!((planted.count, planted.removed.len(), planted.list, planted.incomplete), (4, 0, None, None));
    // Whoever opens it again has everything back.
    set(&closed[0], 0o700);
    assert!(closed[0].join("sub/.git").exists());
}

/// A link can lead to a repository that came with the project, and nobody can close it.
#[test]
fn a_link_that_cannot_be_moved_is_deleted() {
    let (_dir, root) = project();
    fs::create_dir(root.join("data")).unwrap();
    symlink("data", root.join(".git")).unwrap();
    let (gone, how) = disarmed(&root, ".git");
    assert!(
        gone && how.starts_with("a link to `data`, deleted, because it cannot be moved: No space"),
        "{how}"
    );
    assert_eq!((names(&root), mode(&root.join("data")) & 0o700), (vec!["data".to_owned()], 0o700));
    // The user has to be able to make it again: every byte counts, and what does not fit is seen to be missing.
    let (data, long) = (root.join("data"), "x".repeat(1000));
    let escaped_target = format!("{}\\", &long[..299]);
    let targets: [(&[u8], &str); 5] = [
        (data.as_os_str().as_bytes(), &data.display().to_string()),
        (b"a\xffb\n", "a\\xffb\\n"),
        (&long.as_bytes()[..300], &long[..300]),
        (escaped_target.as_bytes(), &format!("{escaped_target}\\")),
        (long.as_bytes(), &format!("{}…{}", &long[..200], &long[..50])),
    ];
    for (target, shown) in targets {
        symlink(OsStr::from_bytes(target), root.join(".git")).unwrap();
        let (gone, how) = disarmed(&root, ".git");
        assert!(gone && how.starts_with(&format!("a link to `{shown}`, deleted, ")), "{how}");
    }
    // Here nobody can delete the link or close the directory, not even root.
    let own = Path::new("/proc").join(std::process::id().to_string());
    for name in ["cwd", "fd"] {
        let (gone, how) = disarmed(&own, name);
        assert!(!gone && how.starts_with("could NOT be removed: No space"), "{name}: {how}");
    }
}

/// Whoever closes a file closes it under all its names, and one of them can be the user's.
#[test]
fn a_file_with_other_names_that_cannot_be_moved_only_loses_this_one() {
    let (_dir, root) = project();
    let notes = root.join("notes");
    fs::write(&notes, "keep").unwrap();
    set(&notes, 0o640);
    for name in ["HEAD", "ader.toml"] {
        fs::hard_link(&notes, root.join(name)).unwrap();
        let (gone, how) = disarmed(&root, name);
        let meta = fs::metadata(&notes).unwrap();
        let (device, inode) = (meta.dev(), meta.ino());
        let expected = format!(
            "another name of the file with inode {inode} on device {device}, deleted, because it cannot be moved: No space"
        );
        assert!(gone && how.starts_with(&expected), "{how}");
        assert_eq!((names(&root), mode(&notes)), (vec!["notes".to_owned()], 0o640));
        assert_eq!(fs::read_to_string(&notes).unwrap(), "keep");
    }
    // This is its last name.
    let (gone, _) = disarmed(&root, "notes");
    assert_eq!((gone, names(&root), mode(&notes)), (false, vec!["notes".to_owned()], 0));
}

#[test]
fn a_link_in_scratch_does_not_count_if_removing_scratch_failed() {
    let (_dir, root) = project();
    let scratch = scratch(&root);
    fs::create_dir(&scratch).unwrap();
    fs::write(root.join("HEAD"), "keep").unwrap();
    let mut shelf = shelf(&root);
    shelf.scratch = Scratch::Pending(scratch.clone());
    shelf.state = root.join("missing");
    let dir = opened(&root);
    // The directory is no longer empty when removal reaches it.
    let at = root.clone();
    let step = move |name: &OsStr| {
        if name == "scratch" {
            fs::hard_link(at.join("HEAD"), at.join(".ader/scratch/copy")).unwrap();
        }
    };
    let name = OsStr::new("HEAD");
    let moved = meanwhile(step, || shelf.take(dir.as_fd(), name, Path::new(name)));
    assert!(moved.is_err() && scratch.join("copy").exists());
    let (gone, how) = disarm(dir.as_fd(), name, Errno::NOSPC, &shelf.scratch);
    assert!(!gone && how.contains("could NOT be removed"), "{how}");
    remove_tree(&scratch).unwrap();
    assert_eq!(fs::read_to_string(root.join("HEAD")).unwrap(), "keep");
}

/// Somebody else's directory can be closed to this user already. They could open it again.
#[test]
fn only_what_ader_closed_counts_as_closed() {
    // Nobody can change the mode of this one, and only its owner and root may read it.
    assert!(!shut(&opened(Path::new("/proc/1/fd"))));
    let (_dir, root) = project();
    assert_eq!(shut(&opened(&root.join(".ader"))), !geteuid().is_root());
}

// ---- deleting ader's own directory of a call ----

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

/// Whoever finds it knows that nobody works in there any more.
#[test]
fn the_lock_goes_last() {
    let (_dir, root) = project();
    let tree = root.join("tree");
    for dir in ["a/b", "c", "lock"] {
        fs::create_dir_all(tree.join(dir)).unwrap();
    }
    fs::write(tree.join("a/lock"), "").unwrap();
    // Here it is a directory like any other.
    remove_tree(&tree).unwrap();
    assert!(names(&root).is_empty());

    fs::create_dir_all(tree.join("a/b")).unwrap();
    fs::write(tree.join("lock"), "").unwrap();
    let (at, seen) = (tree.clone(), std::rc::Rc::new(RefCell::new(Vec::new())));
    let noted = seen.clone();
    let step = move |name: &OsStr| noted.borrow_mut().push((name.to_owned(), at.join("lock").exists()));
    meanwhile(step, || remove_tree(&tree)).unwrap();
    assert_eq!(*seen.borrow(), ["b", "a", "tree"].map(|name| (OsString::from(name), true)));
    assert!(names(&root).is_empty());
}

/// The rest goes, and the caller hears of it.
#[test]
fn what_cannot_be_deleted_stops_nothing_else() {
    let (_dir, root) = project();
    let tree = root.join("tree");
    for i in 0..5 {
        fs::create_dir_all(tree.join(format!("{i}/pack-{i}"))).unwrap();
    }
    fs::write(tree.join("lock"), "").unwrap();
    let (mut first, at) = (true, tree.clone());
    // Somebody writes into the first directory that was just emptied.
    let step = move |name: &OsStr| {
        let name = name.to_str().unwrap();
        if let Some(i) = name.strip_prefix("pack-").filter(|_| std::mem::take(&mut first)) {
            fs::write(at.join(i).join(name).join("new"), "x").unwrap();
        }
    };
    let e = meanwhile(step, || remove_tree(&tree)).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::DirectoryNotEmpty);
    // With the lock a later ader tries again.
    let [i, lock] = &names(&tree)[..] else { panic!("{:?}", names(&tree)) };
    assert_eq!(lock, "lock");
    assert_eq!(names(&tree.join(i).join(format!("pack-{i}"))), ["new"]);
}
