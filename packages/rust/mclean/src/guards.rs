// What the scan leaves alone besides the home caches: folders of macOS and installed programs,
// build folders a program uses, and in the others what no build brings back. And how it tells a
// build folder by the files Cargo keeps in it.

use super::*;

use caches::Proc;
#[cfg(target_os = "macos")]
use std::os::macos::fs::MetadataExt as _;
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

// ----- Coding agents' folders -----

// Where coding agents put the worktrees and scratch copies they build in: paths from a home folder,
// '*' for any run of characters in a name. All else in the folders these begin with is the agent's:
// its records, and plugins, skills and servers that may run from a build folder of their own.
const WORK: [&[&str]; 6] = [
    &[".claude", "worktrees"],
    &[".claude-worktrees"],
    &[".codex", "worktrees"],
    &[".cursor", "worktrees"],
    &[".gemini", "antigravity*", "brain", "*", "scratch"],
    &[".gemini", "antigravity*", "worktrees"],
];

// Whether a home folder's entry of this name is a coding agent's, whatever is in it
pub(crate) fn is_agents(name: &OsStr) -> bool {
    WORK.iter().any(|parts| name == parts[0])
}

// The folders of WORK there are below home, never through a link nor on another volume
pub(crate) fn work_places(home: &Path) -> Vec<PathBuf> {
    let Ok(volume) = fs::symlink_metadata(home).map(|meta| meta.dev()) else {
        return Vec::new();
    };
    let real = |path: &PathBuf| {
        fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && meta.dev() == volume)
    };
    let mut places: Vec<PathBuf> = WORK
        .iter()
        .flat_map(|parts| {
            parts.iter().fold(vec![home.to_path_buf()], |above, part| {
                let below = above.iter().flat_map(|folder| named(folder, part));
                below.filter(real).collect()
            })
        })
        .collect();
    places.sort();
    places
}

// Whether a build ran in a folder between such a place and home: what is in the place can be a part
// of it
pub(crate) fn built_around(place: &Path, home: &Path) -> bool {
    let above = place.ancestors().skip(1).take_while(|above| *above != home);
    above
        .into_iter()
        .any(|above| fs::symlink_metadata(above.join(RUSTC_INFO)).is_ok())
}

// The paths in folder a part of WORK stands for. One that cannot be listed has none.
fn named(folder: &Path, part: &str) -> Vec<PathBuf> {
    if !part.contains('*') {
        return vec![folder.join(part)];
    }
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .filter(|entry| caches::glob(part.as_bytes(), entry.file_name().as_bytes()))
        .map(|entry| entry.path())
        .collect()
}

// ----- Build folders by Cargo's own files -----

// Cargo writes the tag into a folder it makes, not into one that was there. Its first line is the
// same whatever tool wrote it, and the next one names the tool.
const TAG: &str = "CACHEDIR.TAG";
const SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
const BY_CARGO: &[u8] = b"created by cargo";
// Longer than any tool's tag
const TAG_MAX: u64 = 4096;
// What rustc answered Cargo: in the folder a build keeps its parts in, never in one with downloads
pub(crate) const RUSTC_INFO: &str = ".rustc_info.json";
// Cargo's locks, in a profile's folder: debug, release, <platform>/release
const LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];
// What else a build puts at the top: files, Finder's included, and folders. sp1's recursion
// crates write include, and cargo llvm-cov builds in a folder of its own, with its profiles beside.
const TOP_FILES: [&str; 6] = [
    TAG,
    RUSTC_INFO,
    ".rustdoc_fingerprint.json",
    ".future-incompat-report.json",
    ".cargo-lock",
    ".DS_Store",
];
const TOP_FOLDERS: [&str; 9] = [
    "debug",
    "release",
    "tmp",
    "doc",
    "package",
    "include",
    "deploy",
    "cargo-timings",
    "llvm-cov-target",
];

// What Cargo's own files say about a folder, whatever its name
#[derive(Debug, PartialEq)]
pub(crate) enum CargoMade {
    // Nothing
    No,
    // A build ran in it, but it is a project, or was there before Cargo: what is in it can be a
    // part of that build
    Around,
    // Cargo made it for a build, and someone keeps these in it too
    Shared(Vec<String>),
    // Build output and nothing else, with one of its locks
    Whole(PathBuf),
}

pub(crate) fn cargo_made(folder: &Path) -> CargoMade {
    if fs::symlink_metadata(folder.join(RUSTC_INFO)).is_err() {
        return CargoMade::No;
    }
    // ps's and lsof's answers are compared as text: a name they may write another way is not told
    let plain = folder
        .to_str()
        .is_some_and(|path| !path.chars().any(char::is_control));
    if !plain
        || !is_file(&folder.join(RUSTC_INFO))
        || !is_tagged(folder, BY_CARGO)
        || is_project(folder)
    {
        return CargoMade::Around;
    }
    match (lock_below(folder), others_in(folder)) {
        (Some(lock), Some(others)) if others.is_empty() => CargoMade::Whole(lock),
        (Some(_), Some(others)) => CargoMade::Shared(others),
        _ => CargoMade::Around,
    }
}

// Whether a folder is a crate's or a repository's own
fn is_project(folder: &Path) -> bool {
    is_checkout(folder) || fs::symlink_metadata(folder.join("Cargo.toml")).is_ok()
}

// What a folder holds at its top that is no build's. None if it cannot be listed: half a listing
// tells nothing.
fn others_in(folder: &Path) -> Option<Vec<String>> {
    let mut others = Vec::new();
    for entry in fs::read_dir(folder).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if !is_output(&entry.path(), &name) {
            others.push(name.to_string_lossy().into_owned());
        }
    }
    others.sort();
    Some(others)
}

// Whether an entry at the top of a build folder is a build's: by its name, or as a folder a file in
// it proves to be one, with nothing else at its top. A project never is.
fn is_output(path: &Path, name: &OsStr) -> bool {
    if !is_real_folder(path) {
        return TOP_FILES.iter().any(|known| name == *known) && is_file(path);
    }
    if is_closed(path) || is_project(path) {
        return false;
    }
    is_known(name)
        || match proof(path) {
            None => false,
            Some(Proof::Theirs(_)) => true,
            Some(Proof::Builds(_)) => others_in(path).is_some_and(|others| others.is_empty()),
        }
}

// Whether a build or an editor's checks give a folder at the top this name: rust-analyzer's are
// flycheck0, flycheck1
fn is_known(name: &OsStr) -> bool {
    let check = name.as_bytes().strip_prefix(b"flycheck");
    TOP_FOLDERS.iter().any(|known| name == *known)
        || check.is_some_and(|number| !number.is_empty() && number.iter().all(u8::is_ascii_digit))
}

// The file that proves a folder of any other name to be a build's
enum Proof {
    // A lock, in a profile's folder, or another tool's tag: all that is in it is theirs
    Theirs(PathBuf),
    // Cargo's tag, or a lock one folder down, as in a platform's folder: builds are in it, and
    // someone can keep more there
    Builds(PathBuf),
}

fn proof(folder: &Path) -> Option<Proof> {
    let ran = fs::symlink_metadata(folder.join(RUSTC_INFO)).is_ok();
    if let Some(lock) = lock_in(folder) {
        return Some(if ran {
            Proof::Builds(lock)
        } else {
            Proof::Theirs(lock)
        });
    }
    if is_tagged(folder, b"") {
        let tag = folder.join(TAG);
        return Some(if ran || is_tagged(folder, BY_CARGO) {
            Proof::Builds(tag)
        } else {
            Proof::Theirs(tag)
        });
    }
    let inner = folders_in(folder);
    inner
        .iter()
        .find_map(|inner| lock_in(inner))
        .map(Proof::Builds)
}

// The proof of each folder at the top of a build folder that its name does not tell, and in those
// that hold builds
fn proofs(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for inner in folders_in(folder) {
        if inner.file_name().is_some_and(is_known) {
            continue;
        }
        match proof(&inner) {
            None => {}
            Some(Proof::Theirs(file)) => found.push(file),
            Some(Proof::Builds(file)) => {
                found.push(file);
                found.extend(proofs(&inner));
            }
        }
    }
    found
}

// A folder to list only if asked to: a Photos library, about which macOS can ask, or one kept in
// the cloud, which would be downloaded
fn is_closed(folder: &Path) -> bool {
    folder.file_name().is_some_and(is_photos_library)
        || fs::symlink_metadata(folder).is_ok_and(|meta| in_cloud(&meta))
}

const PHOTOS_LIBRARY: &[u8] = b".photoslibrary";

pub(crate) fn is_photos_library(name: &OsStr) -> bool {
    let name = name.as_bytes();
    name.len() >= PHOTOS_LIBRARY.len()
        && name[name.len() - PHOTOS_LIBRARY.len()..].eq_ignore_ascii_case(PHOTOS_LIBRARY)
}

// Never through a link: these are asked about what is removed
fn is_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

fn is_real_folder(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

// Whether folder has a cache directory tag that says by: any tool's for an empty one
fn is_tagged(folder: &Path, by: &[u8]) -> bool {
    let tag = folder.join(TAG);
    let readable = fs::symlink_metadata(&tag)
        .is_ok_and(|meta| meta.is_file() && meta.len() <= TAG_MAX && !in_cloud(&meta));
    readable
        && fs::read(&tag).is_ok_and(|text| {
            text.starts_with(SIGNATURE)
                && (by.is_empty() || text.windows(by.len()).any(|part| part == by))
        })
}

// One of Cargo's locks in a folder
fn lock_in(folder: &Path) -> Option<PathBuf> {
    let mut locks = LOCKS.iter().map(|lock| folder.join(lock));
    locks.find(|lock| is_file(lock))
}

// One of Cargo's locks one or two folders below a folder, the nearer first
fn lock_below(folder: &Path) -> Option<PathBuf> {
    let near = folders_in(folder);
    let far = || near.iter().flat_map(|folder| folders_in(folder));
    near.iter()
        .find_map(|folder| lock_in(folder))
        .or_else(|| far().find_map(|folder| lock_in(&folder)))
}

// The folders in a folder that may be listed, no links, by name
fn folders_in(folder: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    let mut folders: Vec<PathBuf> = entries
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .map(|entry| entry.path())
        .filter(|folder| !is_closed(folder))
        .collect();
    folders.sort();
    folders
}

// What goes last of a build folder told by Cargo's files, in this order, so that the next run
// still tells what an interrupted one leaves: the lock and the proofs of the folders in it, each
// before the folder it is in, then the other two files, the tag after all: Cargo writes no new one
pub(crate) fn told_by(folder: &Path, lock: &Path) -> Vec<PathBuf> {
    let mut last: Vec<PathBuf> = proofs(folder)
        .iter()
        .map(PathBuf::as_path)
        .chain([lock])
        .flat_map(|file| file.ancestors().take_while(|path| *path != folder))
        .map(Path::to_path_buf)
        .collect();
    let depth = |path: &PathBuf| path.components().count();
    last.sort_by(|a, b| depth(b).cmp(&depth(a)).then_with(|| a.cmp(b)));
    last.dedup();
    last.extend([RUSTC_INFO, TAG].map(|name| folder.join(name)));
    last
}

// Puts Cargo's tag, whose text this is, back into a folder that could not be removed
pub(crate) fn put_tag(folder: &Path, text: &[u8]) {
    let tag = fs::File::options()
        .write(true)
        .create_new(true)
        .open(folder.join(TAG));
    // Without it the folder is found no more, but nothing in it is lost
    let _ = tag.and_then(|mut tag| tag.write_all(text));
}

pub(crate) fn tag_text(folder: &Path) -> io::Result<Vec<u8>> {
    fs::read(folder.join(TAG))
}

// A placeholder for a file or folder kept in the cloud: reading or listing it would download it
#[cfg(target_os = "macos")]
pub(crate) fn in_cloud(meta: &fs::Metadata) -> bool {
    is_dataless(meta.st_flags())
}

#[cfg(not(target_os = "macos"))]
fn in_cloud(_: &fs::Metadata) -> bool {
    false
}

// st_flags: such a placeholder (only the kernel sets it)
#[cfg(target_os = "macos")]
pub(crate) const SF_DATALESS: u32 = 0x4000_0000;

#[cfg(target_os = "macos")]
pub(crate) fn is_dataless(flags: u32) -> bool {
    flags & SF_DATALESS != 0
}

// ----- Build folders in use -----

// Run by bare name, as ps is: no warnings, no name lookups, and for each process its command and
// what it has open
pub(crate) const LSOF_ARGS: [&str; 5] = ["-w", "-n", "-P", "-F", "pcfn"];
// A removal goes by an answer no older than this
const RECENT: Duration = Duration::from_secs(2);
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
        let rust = kind == Kind::Target;
        let node = if rust { HashSet::new() } else { self.node() };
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
                // A project open in an editor: rust-analyzer loads the project's macros from
                // target, and builds them again
                Hold::Library => {
                    inside && !(rust && self.command(open.pid).starts_with("rust-analyzer"))
                }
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
    // How old an answer a removal goes by
    pub(crate) recent: Duration,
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
            recent: RECENT,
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
    let Some(top) = folder.ancestors().skip(1).find(|above| is_checkout(above)) else {
        return Ok(0);
    };
    let Some(name) = folder.strip_prefix(top).ok().and_then(Path::to_str) else {
        return Err("its path is not UTF-8".to_string());
    };
    // Not as a pattern, which a name with a colon in front or a star in it is to git; and in any
    // case, since on a volume that ignores it the index can have the path in another. All of the
    // path from the top: git compares the part it runs in as it is written.
    let names = if name.is_ascii() {
        vec![format!(":(literal,icase){name}")]
    } else {
        // It knows the case of ASCII letters only. Not found: an ASCII name on the disk whose
        // tracked files have a letter that stands for one of its, as in Strasse and Straße.
        let any = name.split('/').map(any_case).collect::<Vec<_>>().join("/");
        vec![
            format!(":(icase,glob){any}"),
            format!(":(icase,glob){any}/**"),
        ]
    };
    let mut git = Command::new("git");
    git.current_dir(top)
        .env("GIT_OPTIONAL_LOCKS", "0")
        // Set where a git hook or alias runs mclean: another repository's
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        // Each says how to read every name, and git takes no two that disagree
        .env_remove("GIT_LITERAL_PATHSPECS")
        .env_remove("GIT_GLOB_PATHSPECS")
        .env_remove("GIT_NOGLOB_PATHSPECS")
        .env_remove("GIT_ICASE_PATHSPECS")
        // For a folder it has no list of, git would ask the repository's remote, through a program
        // the repository's own settings can name
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        // Its errors in English, for the check below
        .env("LC_ALL", "C");
    // Another setting of the repository's that can name a program to run: fsmonitor
    let mut args = vec!["-c", "core.fsmonitor=false", "ls-files", "-z", "--"];
    args.extend(names.iter().map(String::as_str));
    let (listed, said) = run_output(git, "git", &args, PROBE_LIMIT)?;
    // Without such a list git says so, names no file, and ends as if all went well. Not so if only
    // a repository it borrows objects from is gone: the names are in the index.
    let is_error = |line: &&str| {
        (line.starts_with("error:") || line.starts_with("fatal:"))
            && !line.contains(" alternate object ")
            && !line.ends_with("check .git/objects/info/alternates")
    };
    if let Some(error) = said.lines().find(is_error) {
        return Err(format!("git ls-files: {error}"));
    }
    let listed = listed.split_terminator('\0');
    if name.is_ascii() {
        return Ok(listed.count());
    }
    // Of the files in all folders with such a path, those in this one
    let id = |path: &Path| fs::symlink_metadata(path).map(|meta| file_id(&meta));
    let this = id(folder).map_err(|e| e.to_string())?;
    let depth = Path::new(name).components().count();
    // One that is a link by now, or below a link, leads to files git does not track there
    let is_real = |path: &Path| {
        let mut parts = path.ancestors().filter(|part| !part.as_os_str().is_empty());
        parts.all(|part| !top.join(part).is_symlink())
    };
    let mut same: HashMap<PathBuf, bool> = HashMap::new();
    let inside = listed.filter(|file| {
        let above: PathBuf = Path::new(file).components().take(depth).collect();
        *same.entry(above).or_insert_with_key(|above| {
            id(&top.join(above)).is_ok_and(|id| id == this) && is_real(above)
        })
    });
    Ok(inside.count())
}

// A part of a path as a pattern of git's: itself, or any name if it has other letters than ASCII's
fn any_case(part: &str) -> String {
    if !part.is_ascii() {
        return "*".to_string();
    }
    let mut pattern = String::new();
    for c in part.chars() {
        if "*?[]\\".contains(c) {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern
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
    pub(crate) fn staying(&self, target: &Path) -> u64 {
        staying(target, &self.keypairs)
    }
}

// The keypairs at path, a file or a folder, in the deploy folders of all build folders in it: one of
// any name can hold others, and projects with theirs. An error if one is a link to a file there that
// is no keypair itself: the link would stay, and the file go.
pub(crate) fn keypairs_in(path: &Path) -> io::Result<Vec<PathBuf>> {
    let is_deploy = |folder: &Path| folder.file_name().is_some_and(|name| name == "deploy");
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        // Gone meanwhile
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        let keypair =
            path.file_name().is_some_and(is_keypair) && path.parent().is_some_and(is_deploy);
        return Ok(if keypair {
            vec![path.to_path_buf()]
        } else {
            Vec::new()
        });
    }
    let mut found = Vec::new();
    let mut folders = vec![path.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            // Gone meanwhile, or not to be listed: what is in it cannot be removed then either
            Err(e) if [ErrorKind::NotFound, ErrorKind::PermissionDenied].contains(&e.kind()) => {
                continue;
            }
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                folders.push(entry.path());
            } else if is_deploy(&folder) && is_keypair(&entry.file_name()) {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    let (links, files): (Vec<&PathBuf>, _) = found.iter().partition(|path| path.is_symlink());
    if !links.is_empty() {
        let top = fs::canonicalize(path)?;
        let stay: HashSet<PathBuf> = files
            .into_iter()
            .filter_map(|file| fs::canonicalize(file).ok())
            .collect();
        for link in links {
            // One that leads nowhere loses nothing
            if fs::canonicalize(link).is_ok_and(|to| to.starts_with(&top) && !stay.contains(&to)) {
                let link = link.display();
                return Err(io::Error::other(format!(
                    "{link} is a link to a file in it"
                )));
            }
        }
    }
    Ok(found)
}

// What stays of a build folder told by Cargo's files, if it has keypairs: they, and Cargo's tag in
// it and in each build folder in it that they are in, or what else proves that one. Cargo writes no
// new tag into a folder that is there, and without it no later run would tell the folder.
pub(crate) fn with_tags(folder: &Path, keypairs: Vec<PathBuf>) -> Vec<PathBuf> {
    if keypairs.is_empty() {
        return keypairs;
    }
    let mut above: Vec<&Path> = keypairs
        .iter()
        .flat_map(|keypair| keypair.ancestors().skip(1))
        .filter(|above| *above != folder && above.starts_with(folder))
        .collect();
    above.sort();
    above.dedup();
    let tag = |folder: &Path| is_tagged(folder, b"").then(|| folder.join(TAG));
    let mut stays: Vec<PathBuf> = above
        .into_iter()
        .filter_map(|above| {
            tag(above).or_else(|| match proof(above)? {
                Proof::Theirs(file) | Proof::Builds(file) => Some(file),
            })
        })
        .collect();
    stays.push(folder.join(TAG));
    stays.extend(keypairs);
    stays
}

// What the files that stay in a build folder take, with the folders they are in and the build
// folder. Without any, nothing stays.
pub(crate) fn staying(folder: &Path, files: &[PathBuf]) -> u64 {
    let paths: HashSet<&Path> = files
        .iter()
        .flat_map(|file| file.ancestors().take_while(|path| path.starts_with(folder)))
        .collect();
    paths
        .into_iter()
        .filter_map(|path| fs::symlink_metadata(path).ok())
        // A file with more links is not in the target's size either
        .filter(|meta| meta.is_dir() || meta.nlink() <= 1)
        .map(|meta| disk_bytes(&meta))
        .sum()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use crate::tests::{CARGO_TAG, du, link, put, scratch};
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
p20\nctail\nfcwd\nn/\nftxt\nn/usr/bin/tail\nf3\nn/w/app/.next/trace\nf4\nn/w/app/target-old/x\n\
p21\ncpython\nfcwd\nn/\nftxt\nn/usr/bin/python\nftxt\nn/w/app/target/release/libm.so\n\
p22\ncrust-analyzer\nfcwd\nn/\nftxt\nn/x/ra\nftxt\nn/w/app/target/debug/deps/libn.dylib\n";
        let running = running("", lsof);
        assert_eq!(
            users_of(&running, "/w/app"),
            [
                // Cargo's lock, a program run from it, a shell in it, a library loaded from it; not
                // those the editor's rust-analyzer loaded, nor Spotlight's worker, nor mclean itself
                vec![10, 11, 12, 21],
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
        assert_eq!(uses.recent, RECENT);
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
            git(&["--literal-pathspecs", "add", "--force", "--", file]);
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
        // Names git reads as patterns, and one the index has in another case
        for name in [
            ":out",
            "a*b",
            "[x]",
            "(x)src",
            "!not",
            "-n",
            "b c",
            "сборка",
        ] {
            put_repository(&repo, &[&format!("odd/{name}/x"), &format!("odd/{name}/y")]);
            assert_eq!(tracked(&repo.join("odd").join(name)), Ok(2), "{name}");
        }
        assert_eq!(tracked(&repo.join("odd/a?b")), Ok(0));
        assert_eq!(tracked(&repo.join("odd/*")), Ok(0));
        assert_eq!(tracked(&repo.join("odd/aXb")), Ok(0));
        assert_eq!(tracked(&repo.join("TARGET")), Ok(1));
        // Also a folder above it, renamed by its case alone, which git does not notice
        fs::rename(repo.join("app"), repo.join("app-old")).unwrap();
        fs::rename(repo.join("app-old"), repo.join("App")).unwrap();
        assert_eq!(tracked(&repo.join("App/node_modules")), Ok(2));
        fs::rename(repo.join("App"), repo.join("app")).unwrap();
        // A name that cannot be asked about is no "tracks nothing"
        let bytes = OsStr::from_bytes(b"\xff");
        assert!(tracked(&repo.join(bytes)).is_err());
        // Outside a repository
        assert_eq!(tracked(&root.join("other/target")), Ok(0));
        // One that git cannot read is no "tracks nothing"
        fs::remove_file(repo.join(".git/HEAD")).unwrap();
        assert!(tracked(&repo.join("app/target")).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_repositorys_settings_run_no_program() {
        let root = fs::canonicalize(scratch("git-programs")).unwrap();
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        put_repository(&repo, &["app/target/x", "lib/y"]);
        let git = |args: &[&str]| {
            let mut git = Command::new("git");
            // Not by the user's settings: hooks, signing
            git.env("GIT_CONFIG_GLOBAL", "/dev/null");
            git.env("GIT_CONFIG_NOSYSTEM", "1");
            let output = git.current_dir(&repo).args(args).output().unwrap();
            let said = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "git {args:?}: {said}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        // The index names app as a whole, and what is in app is only at the remote
        let tree = git(&["write-tree"]);
        git(&["sparse-checkout", "set", "--cone", "--sparse-index", "lib"]);
        let app = git(&["rev-parse", &format!("{tree}:app")]);
        let object = repo.join(".git/objects").join(&app[..2]).join(&app[2..]);
        fs::remove_file(object).unwrap();
        let marker = root.join("ran");
        let program = format!("touch '{}'; false", marker.display());
        for (name, value) in [
            ("core.repositoryFormatVersion", "1"),
            ("extensions.partialClone", "origin"),
            ("remote.origin.promisor", "true"),
            ("remote.origin.url", "ssh://example.invalid/x"),
            ("core.sshCommand", &program),
            ("core.fsmonitor", &program),
        ] {
            git(&["config", name, value]);
        }
        let _ = fs::remove_file(&marker);
        put(&repo.join("app/target/x"), 10, SystemTime::now());
        // git cannot tell, which is no "tracks nothing"
        let told = tracked(&repo.join("app/target"));
        assert!(told.is_err(), "{told:?}");
        assert!(!marker.exists(), "a program of the repository's ran");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn files_git_tracks_are_counted_in_any_case_of_any_letter() {
        let root = fs::canonicalize(scratch("git-case")).unwrap();
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        // The names on the disk change their case alone, which git does not notice
        let renamed = [
            ("Проект", "проект"),
            ("Café", "cafÉ"),
            ("a/Б*[x]", "a/б*[x]"),
            ("a/i\\j/Ж", "a/i\\j/ж"),
        ];
        let files: Vec<String> = renamed
            .iter()
            .map(|(name, _)| format!("{name}/target/x"))
            .chain(["Другой/target/y".to_string(), "a/k/ж/target/y".to_string()])
            .collect();
        put_repository(&repo, &files.iter().map(String::as_str).collect::<Vec<_>>());
        for (from, to) in renamed {
            // On a volume that heeds it, another folder
            if !repo.join(to).exists() {
                continue;
            }
            fs::rename(repo.join(from), repo.join("aside")).unwrap();
            fs::rename(repo.join("aside"), repo.join(to)).unwrap();
            assert_eq!(tracked(&repo.join(to).join("target")), Ok(1), "{to}");
        }
        assert_eq!(tracked(&repo.join("Другой/target")), Ok(1));
        // Only those in the folder itself: others have such a path to git too
        put(&repo.join("Ж/target/x"), 10, SystemTime::now());
        assert_eq!(tracked(&repo.join("Ж/target")), Ok(0));
        fs::rename(repo.join("Другой"), repo.join("aside")).unwrap();
        link(&repo.join("Ж"), &repo.join("Другой"));
        assert_eq!(tracked(&repo.join("Ж/target")), Ok(0));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_nearest_repository_says_what_git_tracks() {
        let root = fs::canonicalize(scratch("git-nearest")).unwrap();
        let (outer, inner) = (root.join("outer"), root.join("outer/lib/sub"));
        fs::create_dir_all(&inner).unwrap();
        put_repository(&inner, &["target/kept"]);
        put_repository(&outer, &["a", "target/kept"]);
        assert_eq!(tracked(&inner.join("target")), Ok(1));
        // It borrows objects from a repository that is gone, of which git tells in two ways
        let missing = root.join("gone");
        for borrowed in [missing.join("deep/objects"), missing, root.join("a\nb")] {
            let from = format!("{}\n", borrowed.display());
            fs::write(inner.join(".git/objects/info/alternates"), from).unwrap();
            assert_eq!(tracked(&inner.join("target")), Ok(1));
            assert_eq!(tracked(&inner.join("other")), Ok(0));
        }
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

    #[test]
    fn a_folder_is_told_by_the_files_cargo_keeps_in_it() {
        let root = scratch("cargo-made");
        let now = SystemTime::now();
        let folders = Cell::new(0);
        // A folder with a tag and .rustc_info.json, and these files
        let with = |files: &[&str]| {
            folders.set(folders.get() + 1);
            let folder = root.join(format!("{}/out", folders.get()));
            put(&folder.join(RUSTC_INFO), 10, now);
            fs::write(folder.join(TAG), CARGO_TAG).unwrap();
            for file in files {
                put(&folder.join(file), 10, now);
            }
            folder
        };
        let whole = |folder: &Path, lock: &str| CargoMade::Whole(folder.join(lock));
        let tool = "Signature: 8a477f597d28d172789f06886806bc55\n# created by a tool\n";

        // Every lock, in a profile's folder or a platform's, the nearer first
        for lock in LOCKS {
            for at in ["debug", "release", "my-profile", "sbf/release", "a/b"] {
                let lock = format!("{at}/{lock}");
                let folder = with(&[&lock]);
                assert_eq!(cargo_made(&folder), whole(&folder, &lock), "{lock}");
            }
        }
        let folder = with(&["a/b/.cargo-lock", "c/.cargo-lock"]);
        assert_eq!(cargo_made(&folder), whole(&folder, "c/.cargo-lock"));
        // All that a build puts at the top
        let folder = with(&[
            "debug/.cargo-lock",
            "release/deps/x",
            "tmp/x",
            "doc/x",
            "package/x",
            "include/x",
            "deploy/x",
            "cargo-timings/x",
            ".rustdoc_fingerprint.json",
            ".future-incompat-report.json",
            ".cargo-lock",
            ".DS_Store",
            "sbf/release/.cargo-lock",
            "custom/.cargo-build-lock",
            "elf-compilation/x",
        ]);
        fs::write(folder.join("elf-compilation").join(TAG), tool).unwrap();
        assert_eq!(
            cargo_made(&folder),
            whole(&folder, "custom/.cargo-build-lock")
        );

        // Anything else: someone keeps it there. No profile's lock is at the top or deeper, and no
        // tag without the signature says a tool made a folder.
        for other in [
            "notes/x",
            "notes.txt",
            "debug2/x",
            "deep/a/b/.cargo-lock",
            "untold/CACHEDIR.TAG",
            ".hidden",
            "Doc.md",
        ] {
            let folder = with(&["debug/.cargo-lock", other]);
            let name = other.split('/').next().unwrap().to_string();
            assert_eq!(cargo_made(&folder), CargoMade::Shared(vec![name]));
        }
        // rust-analyzer's checks, which it numbers
        let folder = with(&["debug/.cargo-lock", "flycheck0/stdout", "flycheck12/x"]);
        assert_eq!(cargo_made(&folder), whole(&folder, "debug/.cargo-lock"));
        for other in ["flycheck", "flycheck1a", "flychecks"] {
            let folder = with(&["debug/.cargo-lock", &format!("{other}/stdout")]);
            let others = vec![other.to_string()];
            assert_eq!(cargo_made(&folder), CargoMade::Shared(others));
        }
        // A folder in it goes with it only if it would go if found alone: not a project, whatever
        // its name, nor one with something of someone's beside the builds, at any depth
        let nested = |files: &[&str], tags: &[(&str, &str)]| {
            let folder = with(&[&["debug/.cargo-lock"], files].concat());
            for (at, text) in tags {
                fs::write(folder.join(at).join(TAG), text).unwrap();
            }
            cargo_made(&folder)
        };
        let build = ["in/debug/.cargo-lock", "in/.rustc_info.json"];
        let platform = [
            "in/release/.cargo-lock",
            "in/debug/x",
            "in/bench2/.cargo-lock",
        ];
        for files in [&build[..], &platform, &["in/a/debug/.cargo-lock"]] {
            for tags in [&[("in", CARGO_TAG), ("in/a", CARGO_TAG)][..], &[]] {
                let deep = files.iter().any(|file| file.starts_with("in/a/"));
                if deep && tags.is_empty() {
                    continue;
                }
                let tags = if deep {
                    tags
                } else {
                    &tags[..tags.len().min(1)]
                };
                let made = nested(files, tags);
                assert!(matches!(made, CargoMade::Whole(_)), "{files:?} {made:?}");
                let kept = if deep { "in/a/NOTES.md" } else { "in/NOTES.md" };
                for more in [
                    kept,
                    "in/notes/x",
                    "in/.git/HEAD",
                    "in/.git",
                    "in/Cargo.toml",
                ] {
                    let files = [files, &[more]].concat();
                    let others = vec!["in".to_string()];
                    assert_eq!(nested(&files, tags), CargoMade::Shared(others), "{files:?}");
                }
            }
        }
        for name in ["release", "tmp", "deploy", "flycheck0"] {
            for project in [".git/HEAD", "Cargo.toml"] {
                let made = nested(&[&format!("{name}/{project}")], &[]);
                assert_eq!(made, CargoMade::Shared(vec![name.to_string()]));
            }
        }
        // The one cargo llvm-cov builds in has its profiles beside the builds
        let cov = [
            "llvm-cov-target/debug/.cargo-lock",
            "llvm-cov-target/w-1-2.profraw",
        ];
        assert!(matches!(nested(&cov, &[]), CargoMade::Whole(_)));
        // In a profile's folder, and in another tool's, all is theirs
        let made = nested(
            &["bench2/.cargo-lock", "bench2/any", "cov/any"],
            &[("cov", tool)],
        );
        assert!(matches!(made, CargoMade::Whole(_)), "{made:?}");
        // One with a tag and a build's answers is no longer only that tool's
        let made = nested(&["cov/any", "cov/.rustc_info.json"], &[("cov", tool)]);
        assert_eq!(made, CargoMade::Shared(vec!["cov".to_string()]));
        // Nor is a profile's folder with them
        let made = nested(
            &["in/.cargo-lock", "in/.rustc_info.json", "in/NOTES.md"],
            &[],
        );
        assert_eq!(made, CargoMade::Shared(vec!["in".to_string()]));
        // A Photos library is not listed, whatever is in it
        for library in ["A.photoslibrary", "b.PhotosLibrary"] {
            let made = nested(&[&format!("{library}/originals/.cargo-lock")], &[]);
            assert_eq!(made, CargoMade::Shared(vec![library.to_string()]));
            let folder = with(&[&format!("{library}/.cargo-lock")]);
            assert_eq!(cargo_made(&folder), CargoMade::Around);
        }

        // What goes last tells the folder, and each in it whose name does not
        let folder = with(&[
            "debug/.cargo-lock",
            "release/.cargo-lock",
            "bench2/.cargo-lock",
            "cov/any",
            "sbf/release/.cargo-lock",
            "sbf/bench3/.cargo-lock",
            "in/debug/.cargo-lock",
            "in/.rustc_info.json",
        ]);
        for (at, text) in [("cov", tool), ("sbf", CARGO_TAG)] {
            fs::write(folder.join(at).join(TAG), text).unwrap();
        }
        let lock = folder.join("bench2/.cargo-lock");
        assert_eq!(cargo_made(&folder), CargoMade::Whole(lock.clone()));
        let last = told_by(&folder, &lock).into_iter();
        let last: Vec<PathBuf> = last
            .map(|path| path.strip_prefix(&folder).unwrap().to_path_buf())
            .collect();
        let expected = [
            "in/debug/.cargo-lock",
            "sbf/bench3/.cargo-lock",
            "bench2/.cargo-lock",
            "cov/CACHEDIR.TAG",
            "in/debug",
            "sbf/CACHEDIR.TAG",
            "sbf/bench3",
            "bench2",
            "cov",
            "in",
            "sbf",
            RUSTC_INFO,
            TAG,
        ];
        assert_eq!(last, expected.map(PathBuf::from));
        // A link is not what its name says, nor what it points to
        let outside = with(&["debug/.cargo-lock"]);
        for name in ["release", "tmp", ".DS_Store", "linked"] {
            let folder = with(&["debug/.cargo-lock"]);
            link(&outside, &folder.join(name));
            let others = vec![name.to_string()];
            assert_eq!(cargo_made(&folder), CargoMade::Shared(others));
        }
        // A folder by a file's name, and a file by a folder's
        let folder = with(&["debug/.cargo-lock", ".DS_Store/x", "doc"]);
        let others = vec![".DS_Store".to_string(), "doc".to_string()];
        assert_eq!(cargo_made(&folder), CargoMade::Shared(others));

        // A project, also as a worktree, whose .git is a file
        for project in [".git/HEAD", ".git", "Cargo.toml"] {
            let folder = with(&["debug/.cargo-lock", project, "notes/x"]);
            assert_eq!(cargo_made(&folder), CargoMade::Around, "{project}");
        }

        // Without one of the three, or with something else in its place
        assert_eq!(cargo_made(&with(&[])), CargoMade::Around);
        for lock in [".cargo-lock", "a/b/c/.cargo-lock", "debug/cargo-lock"] {
            assert_eq!(cargo_made(&with(&[lock])), CargoMade::Around, "{lock}");
        }
        let folder = with(&["debug/.cargo-lock/x"]);
        assert_eq!(cargo_made(&folder), CargoMade::Around);
        let folder = with(&["debug/x"]);
        link(
            &outside.join("debug/.cargo-lock"),
            &folder.join("debug/.cargo-lock"),
        );
        assert_eq!(cargo_made(&folder), CargoMade::Around);
        for at in ["debug", "sbf/release"] {
            let folder = with(&["sbf/x"]);
            link(&outside.join("debug"), &folder.join(at));
            assert_eq!(cargo_made(&folder), CargoMade::Around, "{at}");
        }
        for (name, without) in [(TAG, CargoMade::Around), (RUSTC_INFO, CargoMade::No)] {
            let folder = with(&["debug/.cargo-lock"]);
            fs::remove_file(folder.join(name)).unwrap();
            assert_eq!(cargo_made(&folder), without);
            link(&outside.join(name), &folder.join(name));
            assert_eq!(cargo_made(&folder), CargoMade::Around, "a link {name}");
            fs::remove_file(folder.join(name)).unwrap();
            fs::create_dir(folder.join(name)).unwrap();
            assert_eq!(cargo_made(&folder), CargoMade::Around, "a folder {name}");
        }
        // Tags of other tools, and of none
        let unsigned = "# This file is a cache directory tag created by cargo.\n";
        let long = format!("{CARGO_TAG}{}", "x".repeat(TAG_MAX as usize));
        for text in ["", tool, unsigned, &format!(" {CARGO_TAG}"), &long] {
            let folder = with(&["debug/.cargo-lock"]);
            fs::write(folder.join(TAG), text).unwrap();
            assert_eq!(cargo_made(&folder), CargoMade::Around, "{text:.60}");
        }

        // Names ps and lsof may write another way
        for (name, told) in [
            (&b"a b"[..], true),
            ("сборка".as_bytes(), true),
            (b"a*[b]:-", true),
            (b"a\nb", false),
            (b"a\x1bb", false),
        ] {
            let folder = with(&["debug/.cargo-lock"]);
            let named = folder.with_file_name(OsStr::from_bytes(name));
            fs::rename(&folder, &named).unwrap();
            let made = cargo_made(&named);
            assert_eq!(made != CargoMade::Around, told, "{}", named.display());
        }
        assert_eq!(cargo_made(&root), CargoMade::No);
        assert_eq!(cargo_made(&root.join("nowhere")), CargoMade::No);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn coding_agents_work_in_worktrees_and_scratch_folders() {
        let home = scratch("work-places");
        let work = [
            ".claude/worktrees",
            ".claude-worktrees",
            ".codex/worktrees",
            ".cursor/worktrees",
            ".gemini/antigravity/brain/one/scratch",
            ".gemini/antigravity/brain/two/scratch",
            ".gemini/antigravity/worktrees",
            ".gemini/antigravity-ide/worktrees",
        ];
        let others = [
            ".claude/plugins",
            ".claude/projects/worktrees",
            ".claude.bak/worktrees",
            ".codex/scratch",
            ".cursor/extensions",
            ".gemini/worktrees",
            ".gemini/other/worktrees",
            ".gemini/antigravity/scratch",
            ".gemini/antigravity/brain/scratch",
            ".gemini/antigravity/brain/one/two/scratch",
            ".gemini-old/antigravity/worktrees",
            ".local/share/worktrees",
            "worktrees",
        ];
        assert_eq!(work_places(&home), Vec::<PathBuf>::new());
        for folder in work.iter().chain(&others) {
            fs::create_dir_all(home.join(folder)).unwrap();
        }
        let mut expected = work.map(|folder| home.join(folder)).to_vec();
        expected.sort();
        assert_eq!(work_places(&home), expected);
        // Never through a link, at any step, nor a file
        let elsewhere = scratch("work-elsewhere");
        for (folder, linked) in [
            (".claude", ".claude"),
            (".codex", ".codex/worktrees"),
            (".gemini", ".gemini/antigravity/brain"),
            (".gemini", ".gemini/antigravity-ide"),
        ] {
            let moved = elsewhere.join(linked.replace('/', "_"));
            fs::rename(home.join(linked), &moved).unwrap();
            link(&moved, &home.join(linked));
            expected.retain(|place| !place.starts_with(home.join(linked)));
            assert_eq!(work_places(&home), expected, "{folder}: {linked}");
            assert!(!expected.iter().any(|place| built_around(place, &home)));
        }
        fs::remove_dir(home.join(".cursor/worktrees")).unwrap();
        put(&home.join(".cursor/worktrees"), 10, SystemTime::now());
        expected.retain(|place| !place.starts_with(home.join(".cursor")));
        assert_eq!(work_places(&home), expected);
        assert!(work_places(&home.join("nowhere")).is_empty());

        for name in [
            ".claude",
            ".claude-worktrees",
            ".codex",
            ".cursor",
            ".gemini",
        ] {
            assert!(is_agents(OsStr::new(name)), "{name}");
            assert!(apart_at_home(OsStr::new(name)) && holds_data(OsStr::new(name)));
        }
        for name in [
            ".claude.bak",
            ".gemini-old",
            "claude",
            ".local",
            "worktrees",
        ] {
            assert!(!is_agents(OsStr::new(name)), "{name}");
        }
        fs::remove_dir_all(home).unwrap();
        fs::remove_dir_all(elsewhere).unwrap();
    }
}
