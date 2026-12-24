// What the scan leaves alone besides the home caches: folders of macOS and installed programs,
// build folders a program uses, and in the others what no build brings back.

use super::*;

use caches::Proc;
use std::os::unix::ffi::{OsStrExt, OsStringExt};

// ----- System folders -----

// Below /, on macOS: what is in them belongs to macOS or to installed programs, Homebrew's in /opt
// or /usr/local included
const SYSTEM: [&str; 11] = [
    "Applications",
    "Library",
    "System",
    "bin",
    "cores",
    "nix",
    "opt",
    "private/etc",
    "private/var",
    "sbin",
    "usr",
];
// In those, or named here for the reader: temporary folders, where people build too, and the Data
// volume, which holds what / shows
const SCANNED: [&str; 4] = [
    DATA,
    "private/tmp",
    "private/var/folders",
    "private/var/tmp",
];
const DATA: &str = "System/Volumes/Data";

#[derive(Clone)]
pub(crate) struct System {
    // By device and inode, since a path can name the same folder another way: whether the scan
    // leaves it alone
    folders: HashMap<(u64, u64), bool>,
    // The paths of SCANNED
    scanned: Vec<PathBuf>,
}

impl System {
    // The system folders below root: / but in tests. Its Data volume has its own usr, which holds
    // /usr/local and is not the usr / shows.
    pub(crate) fn below(root: &Path) -> System {
        let mut system = System {
            folders: HashMap::new(),
            scanned: Vec::new(),
        };
        if cfg!(target_os = "macos") {
            for base in [root.to_path_buf(), root.join(DATA)] {
                for name in SYSTEM {
                    if let Some(id) = folder_id(&base.join(name)) {
                        system.folders.insert(id, true);
                    }
                }
                for name in SCANNED {
                    if let Some(id) = folder_id(&base.join(name)) {
                        system.folders.insert(id, false);
                        system.scanned.push(base.join(name));
                    }
                }
            }
        }
        system
    }

    // Whether the folder with this lstat is one the scan leaves alone
    pub(crate) fn holds(&self, meta: &fs::Metadata) -> bool {
        self.folders.get(&file_id(meta)) == Some(&true)
    }

    // The system folder path, a real path, is or is in. The nearest listed folder decides.
    pub(crate) fn over<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.ancestors()
            .find_map(|folder| {
                let meta = fs::symlink_metadata(folder).ok()?;
                let &left_alone = self.folders.get(&file_id(&meta))?;
                Some(left_alone.then_some(folder))
            })
            .flatten()
    }

    // The folders scanned all the same in a system folder the walk leaves alone, but those in
    // another of them
    pub(crate) fn scanned_in(&self, folder: &Path) -> Vec<PathBuf> {
        let inside: Vec<&PathBuf> = self
            .scanned
            .iter()
            .filter(|path| path.starts_with(folder))
            .collect();
        inside
            .iter()
            .filter(|path| {
                !inside
                    .iter()
                    .any(|other| other != *path && path.starts_with(other))
            })
            .map(|path| path.to_path_buf())
            .collect()
    }
}

// Whether the scan passes by a home folder's entry of this name: programs keep their data in
// Library and the hidden folders, with tools they installed, macOS the user's media in the others
pub(crate) fn apart_at_home(name: &OsStr) -> bool {
    holds_data(name)
        || ["Applications", "Movies", "Music", "Pictures"]
            .iter()
            .any(|apart| name == *apart)
}

// Whether a home folder's entry of this name is where programs keep their data
pub(crate) fn holds_data(name: &OsStr) -> bool {
    name == "Library" || name.as_bytes().starts_with(b".")
}

// Whether folder is the top of a git checkout: a worktree's .git is a file
pub(crate) fn is_checkout(folder: &Path) -> bool {
    fs::symlink_metadata(folder.join(".git")).is_ok()
}

// ----- Build folders in use -----

// Run by bare name, as ps is: no warnings, no name lookups, and for each process its command and
// what it has open
pub(crate) const LSOF_ARGS: [&str; 5] = ["-w", "-n", "-P", "-F", "pcfn"];
// A removal goes by an answer no older than this
pub(crate) const RECENT: Duration = Duration::from_secs(2);
// They run a project's programs from its node_modules without naming it: next-server shows only
// that name, and works in the project
const NODE: [&str; 7] = ["node", "nodejs", "bun", "deno", "npm", "pnpm", "yarn"];
// They read a file because it changed, and need none
const INDEXERS: [&str; 5] = [
    "mds",
    "mds_stores",
    "mdworker",
    "mdworker_shared",
    "fseventsd",
];

// How a process holds a path
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hold {
    // It works there
    Cwd,
    // It runs from it
    Program,
    // It has it open: Cargo its lock files in target, while it builds
    File,
    // It loaded a library from it
    Library,
}

#[derive(Debug, PartialEq)]
struct Open {
    pid: u32,
    hold: Hold,
    path: PathBuf,
}

// The programs that run and what each has open
struct Running {
    procs: Vec<Proc>,
    open: Vec<Open>,
    // Each process's command as lsof names it
    commands: HashMap<u32, String>,
}

impl Running {
    // From ps's and lsof's output, but mclean's own
    fn new(ps: &str, lsof: &str, me: u32, home: &Path) -> Running {
        let mut running = Running {
            procs: caches::processes(ps, me, home),
            open: Vec::new(),
            commands: HashMap::new(),
        };
        let (mut pid, mut hold, mut started) = (me, None, false);
        for line in lsof.lines() {
            // Each line is a letter that says what the rest is
            let Some((field, value)) = line.split_at_checked(1) else {
                continue;
            };
            match field {
                "p" => {
                    // One it cannot read counts as mclean's: left out
                    pid = value.parse().unwrap_or(me);
                    started = false;
                }
                "c" if pid != me => {
                    running.commands.insert(pid, value.to_string());
                }
                "f" => {
                    hold = match value {
                        "cwd" => Some(Hold::Cwd),
                        // The first is the program itself, the rest what it loaded; Linux calls
                        // that mem
                        "txt" if !started => {
                            started = true;
                            Some(Hold::Program)
                        }
                        "txt" | "mem" => Some(Hold::Library),
                        _ if value.bytes().all(|b| b.is_ascii_digit()) => Some(Hold::File),
                        _ => None,
                    };
                }
                "n" if pid != me && value.starts_with('/') => {
                    if let Some(hold) = hold.take() {
                        let path = unescaped(value);
                        running.open.push(Open { pid, hold, path });
                    }
                }
                _ => {}
            }
        }
        running
    }

    // The name of a user of folder: of the program it runs from there, whose path ps splits at a
    // space, or as ps shows it
    fn name(&self, pid: u32, folder: &Path) -> &str {
        let program = self
            .open
            .iter()
            .find(|open| open.pid == pid && open.hold == Hold::Program)
            .filter(|open| open.path.starts_with(folder))
            .and_then(|open| open.path.file_name()?.to_str());
        let proc = || self.procs.iter().find(|proc| proc.pid == pid);
        program
            .or_else(|| proc().map(|proc| proc.program.as_str()))
            .unwrap_or(self.command(pid))
    }

    fn command(&self, pid: u32) -> &str {
        self.commands.get(&pid).map_or("", String::as_str)
    }

    // The processes that run Node.js or the like
    fn node(&self) -> HashSet<u32> {
        let by_program = self
            .open
            .iter()
            .filter(|open| open.hold == Hold::Program)
            .filter(|open| {
                open.path
                    .file_name()
                    .is_some_and(|name| NODE.iter().any(|node| name == *node))
            })
            .map(|open| open.pid);
        let by_command = self
            .commands
            .iter()
            .filter(|(_, command)| NODE.contains(&command.as_str()))
            .map(|(&pid, _)| pid);
        by_program.chain(by_command).collect()
    }

    // The processes that use a build folder: each one's name and pid, once, in the order of pids
    fn users(&self, kind: Kind, folder: &Path) -> Vec<(&str, u32)> {
        // A project open in an editor: rust-analyzer loads the project's macros from target, and
        // builds them again
        let loaded_counts = kind != Kind::Target;
        let node = if loaded_counts {
            self.node()
        } else {
            HashSet::new()
        };
        let holding = self.open.iter().filter(|open| {
            let inside = open.path.starts_with(folder);
            match open.hold {
                Hold::Cwd => {
                    inside
                        || (node.contains(&open.pid)
                            && folder
                                .parent()
                                .is_some_and(|project| open.path.starts_with(project)))
                }
                Hold::Program | Hold::File => inside,
                Hold::Library => inside && loaded_counts,
            }
        });
        let naming = self.procs.iter().filter(|proc| proc.reaches(folder));
        let mut pids: Vec<u32> = holding
            .map(|open| open.pid)
            .chain(naming.map(|proc| proc.pid))
            .filter(|&pid| !INDEXERS.contains(&self.command(pid)))
            .collect();
        pids.sort_unstable();
        pids.dedup();
        pids.into_iter()
            .map(|pid| (self.name(pid, folder), pid))
            .collect()
    }
}

// A name as lsof writes it: \xd0 for a byte its locale has no character for, \n for a line's end,
// \\ for a backslash
fn unescaped(name: &str) -> PathBuf {
    let bytes = name.as_bytes();
    let mut path = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let (byte, length) = match bytes[at..] {
            [b'\\', b'x', high, low, ..] => {
                let digit = |b: u8| (b as char).to_digit(16);
                match (digit(high), digit(low)) {
                    (Some(high), Some(low)) => ((high * 16 + low) as u8, 4),
                    _ => (b'\\', 1),
                }
            }
            [b'\\', b'\\', ..] => (b'\\', 2),
            [b'\\', b'n', ..] => (b'\n', 2),
            [b'\\', b't', ..] => (b'\t', 2),
            [b'\\', b'r', ..] => (b'\r', 2),
            [b'\\', b'b', ..] => (8, 2),
            [b'\\', b'f', ..] => (12, 2),
            _ => (bytes[at], 1),
        };
        path.push(byte);
        at += length;
    }
    PathBuf::from(OsString::from_vec(path))
}

// Asks ps and lsof: what each printed
type Ask = dyn Fn() -> Result<(String, String), String>;

// Which programs use a build folder, asked when the scan meets the first and again for the
// removals. By default nothing is asked and nothing is in use.
#[derive(Default)]
pub(crate) struct Uses {
    ask: Option<Box<Ask>>,
    home: PathBuf,
    // The last answer, and when it was asked for
    last: RefCell<Option<(Instant, Result<Running, String>)>>,
    // Whether a failure to tell was warned about: once is enough
    pub(crate) warned: Cell<bool>,
}

impl Uses {
    pub(crate) fn asking(
        home: Option<&Path>,
        ask: impl Fn() -> Result<(String, String), String> + 'static,
    ) -> Uses {
        Uses {
            ask: Some(Box::new(ask)),
            home: home.map(Path::to_path_buf).unwrap_or_default(),
            ..Uses::default()
        }
    }

    // The next question is asked anew
    pub(crate) fn forget(&self) {
        *self.last.borrow_mut() = None;
    }

    // By whom a build folder is used, if it is, going by an answer no older than age; or why
    // nobody can tell
    pub(crate) fn of(
        &self,
        kind: Kind,
        folder: &Path,
        age: Duration,
    ) -> Result<Option<String>, String> {
        let Some(ask) = &self.ask else {
            return Ok(None);
        };
        let mut last = self.last.borrow_mut();
        if last.as_ref().is_none_or(|(at, _)| at.elapsed() > age) {
            // Timed from before the question: what starts meanwhile may be missing in the answer
            let at = Instant::now();
            let me = std::process::id();
            let running = ask().map(|(ps, lsof)| Running::new(&ps, &lsof, me, &self.home));
            *last = Some((at, running));
        }
        match last.as_ref() {
            Some((_, Ok(running))) => {
                let users = running.users(kind, folder);
                Ok((!users.is_empty()).then(|| caches::in_use_by(&users)))
            }
            Some((_, Err(e))) => Err(e.clone()),
            None => Ok(None),
        }
    }
}

// ----- What no build brings back -----

// How many files of folder git tracks. Outside a repository none, and git is not run.
pub(crate) fn tracked(folder: &Path) -> Result<usize, String> {
    let name = folder.file_name().and_then(OsStr::to_str);
    let (Some(parent), Some(name)) = (folder.parent(), name) else {
        return Ok(0);
    };
    if !parent.ancestors().any(is_checkout) {
        return Ok(0);
    }
    let mut git = Command::new("git");
    git.current_dir(parent)
        .env("GIT_OPTIONAL_LOCKS", "0")
        // Set where a git hook or alias runs mclean: another repository's
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    // A repository's own setting can name a program to run: fsmonitor
    let args = ["-c", "core.fsmonitor=false", "ls-files", "-z", "--", name];
    let listed = run_command(git, "git", &args, PROBE_LIMIT)?;
    Ok(listed.split_terminator('\0').count())
}

// Whether a file of target/deploy is a Solana program's address key: a build makes a new one, with
// another address, where it finds none
fn is_keypair(name: &OsStr) -> bool {
    name.as_bytes().ends_with(b"-keypair.json")
}

// A target's contents: what goes, and the keypairs that stay with the folders holding them
pub(crate) struct Contents {
    pub(crate) going: Vec<PathBuf>,
    pub(crate) keypairs: Vec<PathBuf>,
}

// None if the target holds no keypair: it goes whole
pub(crate) fn beside_keypairs(target: &Path) -> io::Result<Option<Contents>> {
    let deploy = target.join("deploy");
    let is_folder = |path: &Path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    if !is_folder(&deploy) {
        return Ok(None);
    }
    let mut contents = Contents {
        going: Vec::new(),
        keypairs: Vec::new(),
    };
    for entry in fs::read_dir(&deploy)? {
        let entry = entry?;
        let path = entry.path();
        if is_keypair(&entry.file_name()) && !is_folder(&path) {
            contents.keypairs.push(path);
        } else {
            contents.going.push(path);
        }
    }
    if contents.keypairs.is_empty() {
        return Ok(None);
    }
    for entry in fs::read_dir(target)? {
        let path = entry?.path();
        if path != deploy {
            contents.going.push(path);
        }
    }
    contents.going.sort();
    Ok(Some(contents))
}

impl Contents {
    // What stays takes: the keypairs, the target and its deploy folder
    pub(crate) fn staying(&self, target: &Path) -> u64 {
        self.keypairs
            .iter()
            .cloned()
            .chain([target.to_path_buf(), target.join("deploy")])
            .filter_map(|path| fs::symlink_metadata(path).ok())
            // A file with more links is not in the target's size either
            .filter(|meta| meta.is_dir() || meta.nlink() <= 1)
            .map(|meta| disk_bytes(&meta))
            .sum()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use crate::tests::{du, link, put, scratch};
    use std::fs::File;

    const ME: u32 = 7;

    fn running(ps: &str, lsof: &str) -> Running {
        Running::new(ps, lsof, ME, Path::new("/Users/me"))
    }

    // Who uses the project's folders: target, .next, node_modules
    fn users_of(running: &Running, project: &str) -> [Vec<u32>; 3] {
        [
            (Kind::Target, "target"),
            (Kind::Next, ".next"),
            (Kind::NodeModules, "node_modules"),
        ]
        .map(|(kind, name)| {
            let users = running.users(kind, &Path::new(project).join(name));
            users.into_iter().map(|(_, pid)| pid).collect()
        })
    }

    #[test]
    fn what_a_program_holds_says_which_folders_it_uses() {
        let lsof = "\
p7\ncmclean\nfcwd\nn/w/app/target\nf3\nn/w/app/target/x\n\
p10\nccargo\nfcwd\nn/w/app\nftxt\nn/opt/rust/cargo\nf5\nn/w/app/target/debug/.cargo-build-lock\n\
p11\ncapp\nfcwd\nn/\nftxt\nn/w/app/target/debug/app\nftxt\nn/usr/lib/dyld\n\
p12\nczsh\nfcwd\nn/w/app/target/debug\nftxt\nn/bin/zsh\n\
p13\ncrust-analyzer-p\nfcwd\nn/w/app\nftxt\nn/x/ra-srv\nftxt\nn/w/app/target/debug/deps/libm.dylib\n\
p14\ncnode\nfcwd\nn/w/app/packages/a\nftxt\nn/opt/node/bin/node\nf20\nn/dev/null\n\
p15\ncnext-server\nfcwd\nn/w/app\nftxt\nn/opt/node/bin/node\n\
p16\ncesbuild\nfcwd\nn/\nftxt\nn/w/app/node_modules/esbuild/bin/esbuild\n\
p17\ncpython\nfcwd\nn/\nftxt\nn/usr/bin/python\nftxt\nn/w/app/node_modules/m/m.node\n\
p18\ncmdworker_shared\nfcwd\nn/\nftxt\nn/usr/mdworker\nf4\nn/w/app/target/x\n\
p19\ncnode\nfcwd\nn/w/app2\nftxt\nn/opt/node/bin/node\n\
p20\nctail\nfcwd\nn/\nftxt\nn/usr/bin/tail\nf3\nn/w/app/.next/trace\nf4\nn/w/app/target-old/x\n";
        let running = running("", lsof);
        assert_eq!(
            users_of(&running, "/w/app"),
            [
                // Cargo's lock, a program run from it, a shell in it; not the library the editor's
                // rust-analyzer loaded, nor Spotlight's worker, nor mclean itself
                vec![10, 11, 12],
                // Node.js working in the project, by its file though its title says next-server
                vec![14, 15, 20],
                // And what runs from node_modules or loaded a library from it
                vec![14, 15, 16, 17],
            ]
        );
        assert_eq!(users_of(&running, "/w/app2"), [vec![], vec![19], vec![19]]);
        // The names end where the folder's does
        assert_eq!(users_of(&running, "/w/ap"), [vec![], vec![], vec![]]);
        let named = running.users(Kind::Target, Path::new("/w/app/target"));
        assert_eq!(named[0], ("cargo", 10));
    }

    #[test]
    fn a_program_that_names_a_folder_or_mounts_it_uses_it() {
        let ps = "\
    7     1 mclean /w/app/target\n\
   30     1 /opt/rust/rustc --out-dir /w/app/target/debug/deps\n\
   31     1 docker run -v /w:/w image\n\
   32     1 docker run -v /:/host image\n\
   33     1 claude --add-dir /w/app\n\
   34     1 less /w/app/target.txt\n\
   35     1 node /w/app/node_modules/.bin/next dev\n\
   36     1 sh -c X=/a/ sleep /w/app/.next/x\n";
        let running = running(ps, "p35\ncnode\n");
        assert_eq!(
            users_of(&running, "/w/app"),
            [vec![30, 31], vec![31, 36], vec![31, 35]]
        );
        let users = running.users(Kind::NodeModules, Path::new("/w/app/node_modules"));
        assert_eq!(
            caches::in_use_by(&users),
            "in use by docker (pid 31 and 1 more)"
        );
        assert_eq!(users[1], ("next", 35));
        // One without a name of its own goes by its shell's
        let users = running.users(Kind::Next, Path::new("/w/app/.next"));
        assert_eq!(users[1], ("sh", 36));
    }

    #[test]
    fn lsof_names_are_read_back() {
        for (written, name) in [
            (r"/a b", "/a b"),
            (r"/\xd0\x9f/\xf0\x9f\xa6\x80", "/П/🦀"),
            ("/П", "/П"),
            (r"/a\nb\tc\rd", "/a\nb\tc\rd"),
            // A backslash before an x is two characters of the name
            (r"/a\\xd0", r"/a\xd0"),
            (r"/a\q\x4", r"/a\q\x4"),
            ("/a\\", "/a\\"),
        ] {
            assert_eq!(unescaped(written), Path::new(name), "{written}");
        }
    }

    // Stops a test's process when the test ends, also when it fails
    struct Stopped(Child);

    impl Drop for Stopped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // This test program as at, which then only sleeps: macOS kills a copy of its own /bin/sleep
    fn sleeper(at: &Path) -> Command {
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::copy(std::env::current_exe().unwrap(), at).unwrap();
        let mut command = Command::new(at);
        command
            .args(["--exact", "guards::tests::sleeps_as_a_sleeper"])
            .env("MCLEAN_TEST_SLEEPER", "1")
            .stdout(Stdio::null());
        command
    }

    #[test]
    fn sleeps_as_a_sleeper() {
        if std::env::var_os("MCLEAN_TEST_SLEEPER").is_some() {
            thread::sleep(Duration::from_secs(60));
        }
    }

    // The real ps and lsof, on real processes, in folders whose names lsof writes in escapes
    #[cfg(target_os = "macos")]
    #[test]
    fn a_folder_a_real_program_uses_is_told() {
        let root = fs::canonicalize(scratch("uses-real")).unwrap();
        let w = root.join("Проект é — 1");
        let sleep = || {
            let mut command = Command::new("/bin/sleep");
            command.arg("60");
            command
        };
        let now = SystemTime::now();
        for project in ["open", "cwd", "runs", "names", "node", "idle"] {
            for dir in ["target", ".next", "node_modules"] {
                put(&w.join(project).join(dir).join("x"), 10, now);
            }
        }
        let mut open = sleep();
        open.stdin(File::open(w.join("open/target/x")).unwrap());
        let mut cwd = sleep();
        cwd.current_dir(w.join("cwd/target"));
        let runs = sleeper(&w.join("runs/node_modules/tool"));
        let mut names = Command::new("/bin/sh");
        names
            .args(["-c", "read line", "sh"])
            .arg(w.join("names/.next/x"))
            .stdin(Stdio::piped());
        // Not told by its arguments or files, only by where it works
        let mut node = sleeper(&root.join("bin/node"));
        node.current_dir(w.join("node"));
        let started: Vec<Stopped> = [open, cwd, runs, names, node]
            .into_iter()
            .map(|mut command| Stopped(command.spawn().unwrap()))
            .collect();

        // As in cron, without a UTF-8 locale: lsof writes these folders' names in escapes
        let open_files = || {
            let mut lsof = Command::new("/usr/sbin/lsof");
            lsof.env("LC_ALL", "C");
            run_command(lsof, "lsof", &LSOF_ARGS, PROBE_LIMIT)
        };
        assert!(open_files().unwrap().contains(r"/\xd0\x9f"));
        let uses = Uses::asking(None, move || Ok((caches::list_processes()?, open_files()?)));
        let used = |project: &str, kind: Kind, dir: &str| {
            uses.of(kind, &w.join(project).join(dir), Duration::MAX)
                .unwrap()
        };
        let by =
            |name: &str, at: usize| Some(format!("in use by {name} (pid {})", started[at].0.id()));
        let found = |project: &str| {
            [
                used(project, Kind::Target, "target"),
                used(project, Kind::Next, ".next"),
                used(project, Kind::NodeModules, "node_modules"),
            ]
        };
        assert_eq!(found("open"), [by("sleep", 0), None, None]);
        assert_eq!(found("cwd"), [by("sleep", 1), None, None]);
        assert_eq!(found("runs"), [None, None, by("tool", 2)]);
        // A shell counts as the command it runs
        assert_eq!(found("names"), [None, by("read", 3), None]);
        // Node.js counts as the script it runs, here the sleeper's argument
        let node = by("guards::tests::sleeps_as_a_sleeper", 4);
        assert_eq!(found("node"), [None, node.clone(), node]);
        assert_eq!(found("idle"), [None, None, None]);
        // Once they end, none is
        drop(started);
        assert!(used("open", Kind::Target, "target").is_some());
        uses.forget();
        for project in ["open", "cwd", "runs", "names", "node"] {
            assert_eq!(found(project), [None, None, None], "{project}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_answer_is_used_until_it_is_too_old() {
        let asked = std::rc::Rc::new(Cell::new(0));
        let count = std::rc::Rc::clone(&asked);
        let uses = Uses::asking(None, move || {
            count.set(count.get() + 1);
            Ok((String::new(), String::new()))
        });
        let of = |age| uses.of(Kind::Target, Path::new("/w/target"), age);
        assert_eq!((of(Duration::MAX), asked.get()), (Ok(None), 1));
        assert_eq!((of(Duration::MAX), asked.get()), (Ok(None), 1));
        // Older than allowed, and forgotten
        thread::sleep(Duration::from_millis(5));
        assert_eq!((of(Duration::from_millis(1)), asked.get()), (Ok(None), 2));
        uses.forget();
        assert_eq!((of(Duration::MAX), asked.get()), (Ok(None), 3));
        assert!(RECENT <= Duration::from_secs(2));
        // An unknown answer is no "not used"
        let uses = Uses::asking(None, || Err("lsof not found".to_string()));
        let unknown = uses.of(Kind::Target, Path::new("/w/target"), RECENT);
        assert_eq!(unknown, Err("lsof not found".to_string()));
    }

    // A repository in dir with files committed to its index
    pub(crate) fn put_repository(dir: &Path, files: &[&str]) {
        let git = |args: &[&str]| {
            let status = Command::new("git").current_dir(dir).args(args).status();
            assert!(status.unwrap().success(), "git {args:?}");
        };
        for file in files {
            put(&dir.join(file), 10, SystemTime::now());
        }
        git(&["init", "--quiet"]);
        for file in files {
            git(&["add", "--force", "--", file]);
        }
    }

    #[test]
    fn files_git_tracks_are_counted() {
        let root = fs::canonicalize(scratch("tracked")).unwrap();
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        put_repository(
            &repo,
            &[
                "app/node_modules/a/x",
                "app/node_modules/b y/ж\nz",
                "app/target-old/x",
                "target/x",
            ],
        );
        put(&repo.join("app/target/x"), 10, SystemTime::now());
        assert_eq!(tracked(&repo.join("app/node_modules")), Ok(2));
        assert_eq!(tracked(&repo.join("target")), Ok(1));
        // Untracked, though its name begins one that is tracked, and there is one above
        assert_eq!(tracked(&repo.join("app/target")), Ok(0));
        // Outside a repository
        assert_eq!(tracked(&root.join("other/target")), Ok(0));
        // One that git cannot read is no "tracks nothing"
        fs::remove_file(repo.join(".git/HEAD")).unwrap();
        assert!(tracked(&repo.join("app/target")).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_targets_keypairs_are_told_from_the_rest() {
        let root = scratch("keypairs");
        let target = root.join("target");
        let now = SystemTime::now();
        put(&target.join("debug/x"), 5000, now);
        put(&target.join("deploy/a.so"), 5000, now);
        // None: it goes whole, also with a deploy that is no folder of its own
        assert!(beside_keypairs(&target).unwrap().is_none());
        put(&root.join("out/a-keypair.json"), 10, now);
        put(&root.join("linked/x"), 10, now);
        link(&root.join("out"), &root.join("linked/deploy"));
        assert!(beside_keypairs(&root.join("linked")).unwrap().is_none());

        put(&target.join("deploy/a-keypair.json"), 200, now);
        link(&root.join("out/x"), &target.join("deploy/b-keypair.json"));
        // Neither: a folder of that name, one elsewhere, and other names
        put(&target.join("deploy/c-keypair.json/x"), 10, now);
        put(&target.join("deploy/keypair.json"), 10, now);
        put(&target.join("d-keypair.json"), 10, now);
        put(&target.join("deploy/a-keypair.json.bak"), 10, now);
        let contents = beside_keypairs(&target).unwrap().unwrap();
        let mut keypairs = contents.keypairs.clone();
        keypairs.sort();
        let deploy = target.join("deploy");
        assert_eq!(
            keypairs,
            [deploy.join("a-keypair.json"), deploy.join("b-keypair.json")]
        );
        assert_eq!(
            contents.going,
            [
                target.join("d-keypair.json"),
                target.join("debug"),
                deploy.join("a-keypair.json.bak"),
                deploy.join("a.so"),
                deploy.join("c-keypair.json"),
                deploy.join("keypair.json"),
            ]
        );
        let going: u64 = contents.going.iter().map(|path| du(path)).sum();
        assert_eq!(contents.staying(&target), du(&target) - going);
        fs::remove_dir_all(root).unwrap();
    }
}
