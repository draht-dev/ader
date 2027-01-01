//! ader's own Git processes. They read what a program left behind and write to the user's repository, so they run in the
//! same kind of sandbox as programs: without a network, with the system call filter, and with nothing of the project but
//! the folder of the repository. The repository can say what it wants about hooks and helpers.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ader_sandbox::{Backend, Net, Os, Spec, View, SETUP_FAILED, SUPERVISE};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::process::{kill_process, kill_process_group, Pid, Signal};

use super::settings::numbered;
use super::Halt;
use crate::exec::nonblocking;
use crate::stage::Stop;

/// How often a waiting call looks whether it is to go on.
const TICK: Timespec = Timespec { tv_sec: 0, tv_nsec: 20_000_000 };
/// How long a process gets to end by itself.
const GRACE: Duration = Duration::from_secs(10);
/// More than any list of a repository needs. What a program left behind can be made to print anything.
const MAX_OUTPUT: usize = 1 << 30;
/// Of a message of Git, for the answer to the model. The reason comes last in it, after two long paths.
const MAX_MESSAGE: usize = 2000;

/// Stronger than what the repository says.
const OWN: [(&str, &str); 9] = [
    ("core.hooksPath", "/dev/null"),
    ("core.fsmonitor", "false"),
    ("core.splitIndex", "false"),
    ("core.logAllRefUpdates", "true"),
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
    ("protocol.allow", "never"),
    ("log.showRoot", "true"),
    ("log.showSignature", "false"),
];

/// The user's configuration, as these processes see it.
const IDENTITY: &str = "user";

/// Asked while a process runs: whether the call goes on.
pub type Alive<'a> = &'a (dyn Fn() -> Result<(), Stop> + Sync);

/// Which version of the repository's folder a process gets, and of the project's if it gets that one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sees {
    /// As it is.
    Live,
    /// As the program left it.
    Changed,
    /// As it is, to write to. Settings and what belongs to others stay read-only.
    Writable,
}

/// What a process reads.
#[derive(Debug, Clone, Copy)]
pub enum Input<'a> {
    None,
    Text(&'a [u8]),
    File(&'a Path),
}

/// How to start Git.
#[derive(Debug, Clone)]
pub struct Runner {
    pub helper: PathBuf,
    pub bwrap: PathBuf,
    pub git: PathBuf,
    /// What `git` needs to start: the folders of programs and the links to them.
    pub read: Vec<PathBuf>,
    pub links: Vec<(PathBuf, PathBuf)>,
    /// `PATH`, and what the user says about the committer in `[sandbox.env]`.
    pub env: Vec<(OsString, OsString)>,
    /// [`super::UserSettings::identity`].
    pub identity: String,
    /// [`super::Repositories::hooks`]. They ran with the program, where the files are that they need.
    pub hooks: BTreeSet<String>,
    /// A folder of the call. Every process gets one in it.
    pub dir: PathBuf,
}

/// One process. Everything but the arguments has a common value.
pub struct Ask<'a> {
    /// The folder of the repository with the `HEAD`.
    pub repo: &'a Path,
    pub args: &'a [&'a str],
    pub sees: Sees,
    pub input: Input<'a>,
    /// A file for its output, instead of [`Output::out`].
    pub out: Option<&'a Path>,
    /// Another index than the one of the repository.
    pub index: Option<&'a Path>,
    /// The project, for one that has to look at the files themselves. Nobody else sees them.
    pub project: Option<&'a Path>,
}

impl<'a> Ask<'a> {
    pub fn new(repo: &'a Path, sees: Sees, args: &'a [&'a str]) -> Self {
        Self { repo, args, sees, input: Input::None, out: None, index: None, project: None }
    }
}

pub struct Output {
    pub ok: bool,
    pub out: Vec<u8>,
    pub err: Vec<u8>,
}

/// The runner together with the folder of the repository and the changes to it.
pub struct Git<'a> {
    runner: &'a Runner,
    top: &'a Path,
    upper: &'a Path,
    /// [`super::Staged::files`].
    files: &'a [(PathBuf, PathBuf)],
    /// What stays read-only for a process that writes.
    fixed: Vec<PathBuf>,
    alive: Alive<'a>,
    /// The call is past the point where it can be given up.
    late: AtomicBool,
    started: AtomicUsize,
}

impl<'a> Git<'a> {
    pub fn new(
        runner: &'a Runner,
        top: &'a Path,
        upper: &'a Path,
        files: &'a [(PathBuf, PathBuf)],
        fixed: Vec<PathBuf>,
        alive: Alive<'a>,
    ) -> io::Result<Self> {
        DirBuilder::new().mode(0o700).recursive(true).create(runner.dir.join("scratch"))?;
        fs::write(runner.dir.join(IDENTITY), &runner.identity)?;
        let (late, started) = (AtomicBool::new(false), AtomicUsize::new(0));
        Ok(Self { runner, top, upper, files, fixed, alive, late, started })
    }

    /// Whether the call goes on.
    pub fn alive(&self) -> Result<(), Stop> {
        if self.late.load(Ordering::Relaxed) {
            Ok(())
        } else {
            (self.alive)()
        }
    }

    /// From here on nothing stops the call.
    pub fn finish(&self) {
        self.late.store(true, Ordering::Relaxed);
    }

    /// A place for files that these processes write.
    pub fn scratch(&self) -> PathBuf {
        self.runner.dir.join("scratch")
    }

    fn command(&self, ask: &Ask<'_>) -> io::Result<Command> {
        let n = self.started.fetch_add(1, Ordering::Relaxed);
        let (dir, scratch) = (self.runner.dir.join(n.to_string()), self.scratch());
        DirBuilder::new().mode(0o700).create(&dir)?;
        let fixed = [
            ("HOME", scratch.as_os_str().to_owned()),
            ("LC_ALL", "C".into()),
            ("GIT_CONFIG_GLOBAL", self.runner.dir.join(IDENTITY).into()),
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
            ("GIT_OPTIONAL_LOCKS", "0".into()),
            ("GIT_NO_LAZY_FETCH", "1".into()),
            ("GIT_NO_REPLACE_OBJECTS", "1".into()),
            ("GIT_TERMINAL_PROMPT", "0".into()),
        ];
        let mut env = vec![("GIT_LITERAL_PATHSPECS".into(), "1".into())];
        env.extend(self.runner.env.iter().cloned());
        env.extend(fixed.into_iter().map(|(name, value)| (name.into(), value)));
        let hooks: Vec<String> =
            self.runner.hooks.iter().map(|name| format!("hook.{name}.enabled")).collect();
        env.extend(numbered(0, OWN.into_iter().chain(hooks.iter().map(|key| (key.as_str(), "false")))));
        env.extend(ask.index.map(|index| ("GIT_INDEX_FILE".into(), index.into())));
        // Without the files: a submodule's settings name a folder that is not there.
        env.extend(ask.project.is_none().then(|| ("GIT_WORK_TREE".into(), "/".into())));
        let mut read = self.runner.read.clone();
        read.push(self.runner.dir.join(IDENTITY));
        // One that a program had is not in the writable place.
        read.extend(ask.index.filter(|index| !index.starts_with(&scratch)).map(Path::to_owned));
        read.extend(ask.project.map(Path::to_owned));
        let (mut views, mut write, mut read_only) = (Vec::new(), Vec::new(), Vec::new());
        match ask.sees {
            Sees::Live => read.push(self.top.to_owned()),
            Sees::Changed => {
                let mut left = |dest: &Path, upper: &Path| {
                    views.push(View { dest: Os::new(dest), upper: Os::new(upper) });
                };
                if ask.project.is_some() {
                    self.files.iter().for_each(|(dest, upper)| left(dest, upper));
                }
                // The last one: it can be in the project.
                left(self.top, self.upper);
            }
            Sees::Writable => {
                write.push(Os::new(self.top));
                read_only.extend(self.fixed.iter().map(Os::new));
            }
        }
        let mut args = vec![format!("--git-dir={}", text(ask.repo)?)];
        args.extend(ask.args.iter().map(|arg| (*arg).to_owned()));
        let spec = Spec {
            backend: Backend::Bwrap,
            bwrap: Some(Os::new(&self.runner.bwrap)),
            program: Os::new(&self.runner.git),
            argv0: "git".into(),
            args,
            cwd: Os::new(ask.project.unwrap_or(Path::new("/"))),
            env: env.iter().map(|(name, value)| (Os::new(name), Os::new(value))).collect(),
            read: read.iter().map(Os::new).collect(),
            links: self.runner.links.iter().map(|(link, to)| (Os::new(link), Os::new(to))).collect(),
            write,
            write_dirs: Default::default(),
            overlays: Vec::new(),
            views,
            read_only,
            hidden: Vec::new(),
            scratch: Os::new(&scratch),
            net: Net::None,
            landlock_abi_cap: None,
        };
        let job = dir.join("job.json");
        let description = serde_json::to_vec(&spec).map_err(io::Error::other)?;
        private(&job)?.write_all(&description)?;
        let mut command = Command::new(&self.runner.helper);
        command.arg(SUPERVISE).arg(&job).env_clear().stderr(Stdio::piped());
        command.stdout(ask.out.map_or(Ok(Stdio::piped()), |out| private(out).map(Stdio::from))?);
        match ask.input {
            Input::Text(input) => {
                // Not a pipe: nobody has to feed it while the output is read.
                let path = dir.join("input");
                private(&path)?.write_all(input)?;
                command.stdin(File::open(path)?);
            }
            Input::File(path) => {
                command.stdin(File::open(path)?);
            }
            Input::None => {
                command.stdin(Stdio::null());
            }
        }
        Ok(command)
    }

    /// Runs one process to its end. The thread that calls this has to live as long: the process ends with it.
    pub fn run(&self, ask: &Ask<'_>) -> Result<Output, Halt> {
        let cannot = |e: io::Error| Halt::Failed(format!("cannot run git: {e}"));
        let mut command = self.command(ask).map_err(cannot)?;
        let mut child = Running(Some(command.spawn().map_err(cannot)?));
        let mut pipes = child.pipes().map_err(cannot)?;
        while pipes.is_open() {
            self.alive()?;
            pipes.read().map_err(cannot)?;
        }
        let ok = child.wait().map_err(cannot)?;
        let Pipes { read: [out, err], .. } = pipes;
        Ok(Output { ok, out, err })
    }

    /// Its output, if it worked.
    pub fn ask(&self, ask: &Ask<'_>) -> Result<Vec<u8>, Halt> {
        let done = self.run(ask)?;
        if done.ok {
            return Ok(done.out);
        }
        Err(Halt::Failed(message(ask.args, &done.err)))
    }
}

/// What to say of a process that failed.
pub fn message(args: &[&str], err: &[u8]) -> String {
    let said = String::from_utf8_lossy(err);
    // Whole words: whoever masks secrets later would not recognise half of one.
    let mut short = String::new();
    for word in said.split_whitespace().take_while(|word| word.len() < MAX_MESSAGE) {
        if short.len() + word.len() > MAX_MESSAGE {
            break;
        }
        short.extend([word, " "]);
    }
    let said = short.strip_prefix(SETUP_FAILED).unwrap_or(&short).trim();
    format!("git {}: {}", args.first().unwrap_or(&""), if said.is_empty() { "it failed" } else { said })
}

fn text(path: &Path) -> io::Result<&str> {
    path.to_str().ok_or_else(|| io::Error::other(format!("{} is not text", path.display())))
}

fn private(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

/// A process that does not outlive this.
struct Running(Option<Child>);

impl Running {
    fn pipes(&mut self) -> io::Result<Pipes> {
        let gone = || io::Error::other("no pipe");
        let child = self.0.as_mut().ok_or_else(gone)?;
        let open = |pipe: Option<OwnedFd>| pipe.map(nonblocking).transpose();
        let (out, err) = (child.stdout.take().map(Into::into), child.stderr.take().map(Into::into));
        Ok(Pipes { open: [open(out)?, open(err)?], read: Default::default() })
    }

    fn wait(&mut self) -> io::Result<bool> {
        let status = self.0.as_mut().map(Child::wait).transpose()?;
        self.0 = None;
        Ok(status.is_some_and(|status| status.success()))
    }

    /// Whether it ended by itself in time.
    fn ended(&mut self, within: Duration) -> bool {
        let until = Instant::now() + within;
        while let Some(child) = &mut self.0 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                self.0 = None;
            } else if Instant::now() >= until {
                return false;
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        true
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let Some(pid) = self.0.as_ref().and_then(|child| Pid::from_raw(i32::try_from(child.id()).ok()?))
        else {
            return;
        };
        // The supervisor ends everything below it first.
        let _ = kill_process(pid, Signal::TERM);
        if !self.ended(GRACE) {
            let _ = kill_process_group(pid, Signal::KILL);
            if let Some(child) = &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

/// `git update-ref --stdin`, which holds the locks of the references from `prepare` to `commit`. It gives everything up
/// when this is dropped: it reads the end of its input.
pub struct Transaction {
    // In this order: the end of the input first, then the wait for the process.
    input: Option<File>,
    pipes: Pipes,
    child: Running,
}

impl Transaction {
    /// Starts one that writes `why` into the log of the references.
    pub fn start(git: &Git<'_>, repo: &Path, why: &str) -> Result<Self, Halt> {
        let cannot = |e: io::Error| Halt::Failed(format!("cannot run git update-ref: {e}"));
        let args = ["update-ref", "-m", why, "--stdin"];
        let mut command = git.command(&Ask::new(repo, Sees::Writable, &args)).map_err(cannot)?;
        let mut child = Running(Some(command.stdin(Stdio::piped()).spawn().map_err(cannot)?));
        let input = child.0.as_mut().and_then(|child| child.stdin.take()).map(OwnedFd::from);
        let input = input.map(nonblocking).transpose().map_err(cannot)?;
        Ok(Self { input, pipes: child.pipes().map_err(cannot)?, child })
    }

    /// Sends `commands`, the last of which is `last`, and waits until that is done. The inner error is what Git said.
    pub fn say(&mut self, git: &Git<'_>, commands: &str, last: &str) -> Result<Result<(), String>, Halt> {
        let cannot = |e: io::Error| Halt::Failed(format!("cannot run git update-ref: {e}"));
        let mut rest = commands.as_bytes();
        let answer = format!("{last}: ok\n");
        while !self.pipes.read[0].ends_with(answer.as_bytes()) {
            if !self.pipes.is_open() {
                return Ok(Err(message(&["update-ref"], &self.pipes.read[1])));
            }
            git.alive()?;
            match self.input.as_ref().map_or(Ok(0), |mut input| input.write(rest)) {
                Ok(n) => rest = &rest[n..],
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                // It ended before it read everything, and says why.
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => rest = &[],
                Err(e) => return Err(cannot(e)),
            }
            self.pipes.read().map_err(cannot)?;
        }
        Ok(Ok(()))
    }

    /// Lets the process end after its last command.
    pub fn end(mut self) {
        self.input = None;
        let _ = self.child.wait();
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        self.input = None;
        // Its locks are gone when it is.
        self.child.ended(GRACE);
    }
}

/// Standard output and error, and what came from them so far.
struct Pipes {
    open: [Option<File>; 2],
    read: [Vec<u8>; 2],
}

impl Pipes {
    fn is_open(&self) -> bool {
        self.open.iter().any(Option::is_some)
    }

    /// Reads what is there, or waits for one [`TICK`].
    fn read(&mut self) -> io::Result<()> {
        let mut fds: Vec<PollFd<'_>> =
            self.open.iter().flatten().map(|pipe| PollFd::new(pipe, PollFlags::IN)).collect();
        // An error (EINTR) just means one more round.
        let _ = poll(&mut fds, Some(&TICK));
        let mut chunk = [0; 64 * 1024];
        for (pipe, text) in self.open.iter_mut().zip(&mut self.read) {
            while let Some(file) = pipe {
                match file.read(&mut chunk) {
                    Ok(0) => *pipe = None,
                    Ok(n) if text.len() + n > MAX_OUTPUT => {
                        return Err(io::Error::other("its output is too large"))
                    }
                    Ok(n) => text.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }
}
