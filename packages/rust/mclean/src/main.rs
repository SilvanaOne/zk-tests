use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, BufRead, ErrorKind, IsTerminal, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// println! and eprintln! that ignore a closed stream, so `mclean -y 2>&1 | head` cannot stop a
// cleanup halfway, and that escape what a name could use to draw on the terminal. Inside held()
// the lines wait, in order, until it returns.
macro_rules! out {
    ($($arg:tt)*) => {{
        emit(false, format_args!($($arg)*));
    }};
}

macro_rules! err {
    ($($arg:tt)*) => {{
        emit(true, format_args!($($arg)*));
    }};
}

// The home caches, the scan's guards and mclean info, after the macros they use
mod caches;
mod guards;
#[cfg(target_os = "macos")]
mod info;

use guards::CargoMade;

const VERSION: &str = env!("CARGO_PKG_VERSION");
// Files in logs/devnet, logs/testnet and logs/mainnet not modified for this long are removed
const LOG_MAX_AGE_DAYS: u64 = 30;
const LOG_MAX_AGE: Duration = Duration::from_hours(LOG_MAX_AGE_DAYS * 24);
// macOS: a local Time Machine snapshot keeps deleted files allocated until it is thinned, which
// mclean does once it has removed at least this much
const THIN_MIN_BYTES: u64 = 1 << 30;
const THIN_ARGS: [&str; 4] = ["thinlocalsnapshots", "/", "99999999999", "4"];
// The name of the current docker context and the address of its daemon
const CONTEXT_INSPECT: [&str; 4] = [
    "context",
    "inspect",
    "--format",
    "{{.Name}} {{.Endpoints.docker.Host}}",
];
// How long a command may run before it is stopped and its step skipped with a warning
const PROBE_LIMIT: Duration = Duration::from_secs(60);
const PRUNE_LIMIT: Duration = Duration::from_mins(10);
const THIN_LIMIT: Duration = Duration::from_mins(5);
// How long to wait for a stopped command to go, or for output its own child keeps open
const GRACE: Duration = Duration::from_secs(2);
// After the prunes, macOS: free space is sampled this often while Docker returns what it pruned
const DOCKER_POLL: Duration = Duration::from_secs(1);
// Smaller changes in free space are other programs' noise: the least Docker must reclaim for a
// wait, the most a settled free space may still rise, and the margin of the shortfall hint
const DOCKER_NOISE: u64 = 64 << 20;
// Docker Desktop's VM trims its disk about 10 s after a prune, and ext4 commits every 5 s
const DOCKER_MIN: Duration = Duration::from_secs(15);
// Space that has not started to arrive by then is not waited for
const DOCKER_QUIET: Duration = Duration::from_secs(30);
// The longest wait, counted from the end of the prunes
const DOCKER_WAIT: Duration = Duration::from_secs(60);
// Samples whose first and last must be within DOCKER_NOISE for free space to count as settled
const DOCKER_SETTLE: usize = 5;
const DOCKER_HINT: &str = "Docker may still be returning space, a local snapshot may hold it, or other programs wrote meanwhile; check later with df -h /";

const USAGE: &str = "\
Usage: mclean [-n | --dry-run] [-y | --yes] [--fast]
       mclean info [--all]

Scans the current directory and everything below it, prints what it would do, and asks first.
In this order, it:
  removes build directories: node_modules (not with --fast) and .next next to a package.json,
  target next to a Cargo.toml, and one of any name that Cargo made for its builds: it has
  Cargo's CACHEDIR.TAG and .rustc_info.json, a lock file of Cargo's one or two folders down, and
  nothing but build output at its top. One stays while a program uses it (a build that runs, a
  dev server), or if git tracks files in it; a target's deploy/*-keypair.json files, the
  addresses of Solana programs, always stay
  removes every regular file older than 30 days (last modified), whatever its name, at any
  depth, in logs/devnet, logs/testnet and logs/mainnet; the folders, symlinks, sockets and
  FIFOs stay
  removes the prover keys o1js cached in a folder next to a package.json (step-pk-*, wrap-vk-*,
  srs-*, lagrange-basis-* and their .header files), nothing else in it; the next compile
  computes them again, which can take minutes. mclean info lists those kept elsewhere
  removes the home caches programs download or rebuild when needed: npm's cache, the crates
  Cargo unpacked, Go's modules and build cache, Homebrew's downloads, SP1's circuits, o1js's
  prover keys, older Pulumi plugins and more (mclean info lists them); each is skipped while a
  program uses it
  runs docker system prune -a -f, then docker builder prune -a -f on the builder of the current
  docker context, if its socket is this machine's (machine-wide; volumes are kept)
  on macOS, once the removals and Docker's prunes reach 1 GiB on the startup volume, thins local
  Time Machine snapshots (they keep deleted files allocated), which can delete all of them
  on macOS, waits up to 60 s for Docker to return the pruned space to macOS, and reports it
A confirmed run on macOS prints the free space before and after, on the home folder's volume
too if the caches are on another. The preview asks Docker for its disk usage, which can wake
Docker Desktop's VM; ps says which programs run and lsof what they have open, before the preview
and again before the build directories and the caches go. Neither sees a program inside a
container: a folder counts as used by one only while the command that mounts it runs, not for a
detached container. Mounting a folder holding it counts,
as does mounting the home folder or a folder above it other than / with docker, podman, nerdctl,
Lima's, colima, container, finch or cross.
Sizes are allocated blocks at scan time, a hard-linked file once, only when all its links are
removed. An APFS clone counts in full, as in du, though it shares its blocks: pnpm's store and
the node_modules it installs clone each other, so the space freed can be much less where such
clones remain; the free space line shows the real gain.
Symbolic links are never followed. The scan skips .git directories, app bundles, other volumes
mounted below it, and a node_modules with no package.json beside it: it holds installed tools,
such as npm in Homebrew's. Started inside a node_modules, it plans nothing there. A build
directory goes whole, with any .git or node_modules inside it; but one told by Cargo's files
stays if a folder at its top is a project, with a .git or a Cargo.toml.
It leaves the home caches to their own step, and in a home folder (HOME, or the one the user
database gives the folder's owner) it skips Library and the hidden folders, where programs keep
their data, and Applications, Pictures, Movies and Music. Started inside Library or a hidden
folder other than a coding agent's, it cleans only the git checkouts below it.
Of the hidden folders it does scan those where coding agents work: worktrees in ~/.claude,
~/.codex, ~/.cursor and ~/.gemini, ~/.claude-worktrees, and the scratch folders in ~/.gemini.
There it removes Rust build directories only. The rest of those agents' folders it never scans,
wherever it starts.
On macOS it never scans /Applications, /Library, /System, /opt, /usr, /private/etc, /private/var
(but the temporary folders in it), /nix, /bin, /sbin and /cores, wherever it starts.
Run it at or above a logs directory, and above a folder of prover keys: from inside logs/devnet
or that folder it finds none of those files.

mclean info reports what fills this Mac's disk and what else could be freed by hand. It removes
and changes nothing, and runs only read-only commands (diskutil, sysctl, hdiutil, defaults,
tmutil, docker context inspect, docker system df). It skips the folders macOS asks about, except
the one holding the current directory when run in a terminal (macOS may ask once); --all
measures them too.

Options:
  -n, --dry-run  Print the plan and exit; remove nothing (wins over --yes)
  -y, --yes      Do all of it without asking
      --fast     Keep node_modules unscanned, except in a .next, target or log folder it cleans
      --all      With info: also measure the folders macOS asks about (needs a terminal)
  -h, --help     Print this help
  -V, --version  Print the version

Exit status: 0 done, nothing to do, or a dry run; 1 a removal failed, the answer was not
yes, or the current directory cannot be read (info: the home folder); 2 bad arguments.
";

#[derive(Debug, PartialEq)]
enum Mode {
    Clean(Confirm, Modules),
    // mclean info: a read-only report of what fills the disk
    Info(Scope),
    Help,
    Version,
}

// What mclean info measures
#[derive(Clone, Copy, Debug, PartialEq)]
enum Scope {
    // All but the folders macOS asks about, except the one holding the current directory, in a
    // terminal
    Default,
    // Those too (--all)
    All,
}

// What happens once the plan is printed
#[derive(Clone, Copy, Debug, PartialEq)]
enum Confirm {
    DryRun,
    Ask,
    Yes,
}

// What a run does with node_modules. --fast keeps every one the walk meets, unscanned: sizing
// their many small files is most of a scan, and removing them costs a reinstall. A .next or
// target it removes, or a log folder it cleans, goes by its own rule, node_modules inside too.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Modules {
    #[default]
    Remove,
    Keep,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    NodeModules,
    Next,
    Target,
}

// A build directory, removed whole
struct BuildDir {
    kind: Kind,
    path: PathBuf,
    size: u64,
    id: (u64, u64),
    // Told by Cargo's own files in it, not by its name and the Cargo.toml beside it
    told: bool,
    // The files with more links whose bytes are in size
    linked: HashSet<(u64, u64)>,
}

// A folder that stays and the files in it that go: a logs/devnet, logs/testnet or logs/mainnet
// folder with its files older than the cut-off, or a project's o1js cache with its keys, each data
// file right before its header
struct Folder {
    path: PathBuf,
    files: Vec<PlannedFile>,
}

struct PlannedFile {
    path: PathBuf,
    size: u64,
    id: (u64, u64),
    mtime: (i64, i64),
}

// What the scan found to remove; scanning only reads
#[derive(Default)]
struct Plan {
    // Where the scan started, and that directory's device
    start: PathBuf,
    dev: u64,
    dirs: Vec<BuildDir>,
    logs: Vec<Folder>,
    keys: Vec<Folder>,
    shared: SharedInodes,
    warnings: u32,
    // The walk enters no node_modules. kept_modules counts those it met and keeps, none of them
    // sized: with Modules::Keep (--fast) all, else those with no package.json beside them
    modules: Modules,
    kept_modules: u32,
    // The build folders and keypairs that stay, a line each, and how many a program uses
    kept: Vec<String>,
    in_use: u32,
    // Where the walk does not go; why it did not start, the start being in a home cache, a folder
    // set aside, a system folder or among a coding agent's own files; and the home folders whose
    // Library and the like it passed by, and the system folders
    avoid: Avoid,
    held: Option<String>,
    passed_homes: Vec<PathBuf>,
    passed_system: Vec<PathBuf>,
    // The folder with programs' data the scan started in, ~/Library or a hidden one in a home
    // folder: only the git checkouts below it are the user's work, and in a coding agent's only
    // the Rust build folders in its worktrees and scratch folders go
    data: Option<PathBuf>,
}

// What the folder the walk is in is part of
#[derive(Clone, Copy)]
struct Place {
    // A package.json is beside it
    in_project: bool,
    goes: Goes,
    builds: Builds,
}

// What the scan plans to remove of what it finds in a folder
#[derive(Clone, Copy, Debug, PartialEq)]
enum Goes {
    // Every kind: the user's work
    All,
    // Rust build folders only: where a coding agent works
    Rust,
    // Nothing: programs' data, until the walk comes to a git checkout
    Nothing,
    // The same in a home folder where a coding agent works: in a checkout Rust build folders only
    NothingAtWork,
}

impl Goes {
    fn takes(self, kind: Kind) -> bool {
        self == Goes::All || (self == Goes::Rust && kind == Kind::Target)
    }
}

// Where the scan goes by Cargo's own files to tell a build folder
#[derive(Clone, Copy, Debug, PartialEq)]
enum Builds {
    // In the folder itself and below it
    Here,
    // Only below it: the walk started in it, or it is there for others to put builds in
    Below,
    // Not at all: it is in a folder a build ran in, and may be a part of that build
    No,
}

// Where the scan does not go. The home caches: their own step cleans HOME's, whatever it decides
// about each. The system folders. In a home folder, its Library and hidden folders: programs keep
// their data in them, and tools they install keep node_modules by a package.json; and its folders
// for apps and media. A home folder is HOME, or the one
// the user database gives a folder's owner: run as root (sudo -i, su), HOME is root's, and a walk
// from /Users passes every user's.
struct Avoid {
    // The home caches' roots by id, each with the index of its home folder
    caches: HashMap<(u64, u64), usize>,
    // The home folders known so far: ids and real paths
    homes: Vec<((u64, u64), PathBuf)>,
    // HOME's, whose caches the caches step cleans
    cleaned: Option<(u64, u64)>,
    // Each owner's home folder in the user database, looked up when the walk first meets a folder
    // they own, so no folder the walk never reaches is read
    owners: HashMap<u32, Option<(u64, u64)>>,
    database: fn(u32) -> Option<PathBuf>,
    // The folders of macOS and installed programs, and the build folders programs use
    system: guards::System,
    uses: guards::Uses,
}

impl Default for Avoid {
    fn default() -> Avoid {
        Avoid {
            caches: HashMap::new(),
            homes: Vec::new(),
            cleaned: None,
            owners: HashMap::new(),
            database: database_home,
            system: guards::System::below(Path::new("/")),
            uses: guards::Uses::default(),
        }
    }
}

impl Avoid {
    // From HOME's real path, if set. A path the walk builds can name the same folder another way:
    // folders are compared by device and inode.
    fn new(home: Option<&Path>) -> Avoid {
        let mut avoid = Avoid::default();
        avoid.cleaned = home.and_then(|home| avoid.add(home));
        avoid
    }

    // A home folder with its caches' roots, once; its id
    fn add(&mut self, home: &Path) -> Option<(u64, u64)> {
        let id = folder_id(home)?;
        if !self.homes.iter().any(|(seen, _)| *seen == id) {
            let index = self.homes.len();
            for root in caches::roots(home) {
                if let Some(root) = folder_id(&root) {
                    self.caches.entry(root).or_insert(index);
                }
            }
            self.homes.push((id, home.to_path_buf()));
        }
        Some(id)
    }

    // The home folder dir is, if it is one: HOME's, or its owner's, whose home must be theirs too
    fn home_at(&mut self, meta: &fs::Metadata) -> Option<&Path> {
        let owner = meta.uid();
        if !self.owners.contains_key(&owner) {
            let id = owned_home(owner, (self.database)(owner)).and_then(|home| self.add(&home));
            self.owners.insert(owner, id);
        }
        let id = file_id(meta);
        self.homes
            .iter()
            .find(|(home, _)| *home == id)
            .map(|(_, home)| home.as_path())
    }

    // The home folder start is in, if any, and the entry of it that holds start or is it. Known
    // home folders only: holding looks up those above start.
    fn home_entry<'a>(&self, start: &'a Path) -> Option<(&'a Path, &'a OsStr)> {
        start.ancestors().find_map(|entry| {
            let id = folder_id(entry.parent()?)?;
            let known = self.homes.iter().any(|(home, _)| *home == id);
            known.then_some((entry, entry.file_name()?))
        })
    }

    // Why a walk from start would plan what another step handles: start is in a home cache, or in a
    // folder an mclean run set aside to delete. start is a real path: each folder above it is one.
    fn holding(&mut self, start: &Path) -> Option<String> {
        let folders: Vec<(&Path, Option<fs::Metadata>)> = start
            .ancestors()
            .map(|folder| (folder, fs::symlink_metadata(folder).ok()))
            .collect();
        // The home folders above start first: a cache is below its home folder
        for meta in folders.iter().filter_map(|(_, meta)| meta.as_ref()) {
            self.home_at(meta);
        }
        for (folder, meta) in &folders {
            let name = folder.file_name()?;
            if caches::is_aside(name) {
                return Some(format!(
                    "{} is in {}, which an mclean run set aside to delete",
                    start.display(),
                    folder.display()
                ));
            }
            let found = meta
                .as_ref()
                .and_then(|meta| self.caches.get(&file_id(meta)));
            if let Some(&index) = found {
                let (id, home) = &self.homes[index];
                return Some(if self.cleaned == Some(*id) {
                    format!(
                        "{} is in the home cache {}, which the home caches below cover",
                        start.display(),
                        folder.display()
                    )
                } else {
                    format!(
                        "{} is in the home cache {}, which only a run with HOME={} cleans",
                        start.display(),
                        folder.display(),
                        home.display()
                    )
                });
            }
        }
        None
    }
}

// The real path of a user's home folder, if it is a folder they own: the user database gives
// system users folders such as /var/empty
fn owned_home(owner: u32, home: Option<PathBuf>) -> Option<PathBuf> {
    let home = fs::canonicalize(home?).ok()?;
    fs::symlink_metadata(&home)
        .is_ok_and(|meta| meta.is_dir() && meta.uid() == owner)
        .then_some(home)
}

// A directory's device and inode, not following a symlink
fn folder_id(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_dir)
        .map(|meta| file_id(&meta))
}

// An app bundle: a folder named *.app whose listing holds exactly Contents, with the Info.plist
// every macOS app has. A project named like a domain (notes.app) is none, with a contents folder
// on a case-insensitive volume too.
pub(crate) fn is_app_bundle(path: &Path, name: &OsStr) -> bool {
    name.as_encoded_bytes().ends_with(b".app")
        && fs::read_dir(path).is_ok_and(|mut entries| {
            entries.any(|entry| {
                entry.is_ok_and(|entry| {
                    entry.file_name() == "Contents" && entry.file_type().is_ok_and(|t| t.is_dir())
                })
            })
        })
        && fs::symlink_metadata(path.join("Contents/Info.plist")).is_ok_and(|meta| meta.is_file())
}

// macOS's Data volume, which / shows through firmlinks
const DATA_VOLUME: &str = "/System/Volumes/Data";

// Whether a folder of the Data volume is one / shows through a firmlink (/Users, /usr/local): a
// walk from / meets it there
fn firmlinked(path: &Path, meta: &fs::Metadata) -> bool {
    shown_at(Path::new("/"), Path::new(DATA_VOLUME), path, meta)
}

// Whether a folder in data is the same folder, by device and inode, at the same path below root,
// reached through no symbolic link: one a link at root points to (synthetic.conf, /home) is
// walked in data, since the walk never follows links
fn shown_at(root: &Path, data: &Path, path: &Path, meta: &fs::Metadata) -> bool {
    let Ok(rest) = path.strip_prefix(data) else {
        return false;
    };
    if rest.as_os_str().is_empty() {
        return false;
    }
    let shown = root.join(rest);
    fs::symlink_metadata(&shown).is_ok_and(|other| file_id(&other) == file_id(meta))
        && shown
            .parent()
            .is_some_and(|up| fs::canonicalize(up).is_ok_and(|real| real == up))
}

// What the removals freed off the startup volume, which thinning cannot return: the files' bytes
// when the start directory is elsewhere, the home caches' when the home folder is
fn off_startup(outcome: &Outcome, thin_here: bool, home_here: bool) -> u64 {
    let caches = outcome.caches.bytes;
    let files = outcome.removed_bytes() - caches;
    let mut off = 0;
    if !thin_here {
        off += files;
    }
    if !home_here {
        off += caches;
    }
    off
}

// The home folder the user database gives a user, which login sets HOME to
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn database_home(uid: u32) -> Option<PathBuf> {
    use std::ffi::{CStr, c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    // struct passwd
    #[repr(C)]
    struct Passwd {
        name: *mut c_char,
        password: *mut c_char,
        uid: u32,
        gid: u32,
        #[cfg(target_os = "macos")]
        change: i64,
        #[cfg(target_os = "macos")]
        class: *mut c_char,
        gecos: *mut c_char,
        dir: *mut c_char,
        shell: *mut c_char,
        #[cfg(target_os = "macos")]
        expire: i64,
    }
    unsafe extern "C" {
        unsafe fn getpwuid_r(
            uid: u32,
            entry: *mut Passwd,
            buffer: *mut c_char,
            size: usize,
            result: *mut *mut Passwd,
        ) -> c_int;
    }
    let mut buffer: Vec<c_char> = vec![0; 1 << 14];
    let mut entry = std::mem::MaybeUninit::<Passwd>::uninit();
    let mut result: *mut Passwd = std::ptr::null_mut();
    // SAFETY: entry, buffer and result are valid for writes, and buffer's size is passed with it
    let code = unsafe {
        getpwuid_r(
            uid,
            entry.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result,
        )
    };
    if code != 0 || result.is_null() {
        return None;
    }
    // SAFETY: result points to entry, which getpwuid_r filled; its strings are in buffer, alive
    let dir = unsafe { (*result).dir };
    if dir.is_null() {
        return None;
    }
    // SAFETY: a NUL-terminated string in buffer
    let dir = unsafe { CStr::from_ptr(dir) }.to_bytes();
    let dir = Path::new(OsStr::from_bytes(dir));
    dir.is_absolute().then(|| dir.to_path_buf())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn database_home(_: u32) -> Option<PathBuf> {
    None
}

// Files with more than one hard link met while sizing the plan, by (device, inode)
type SharedInodes = HashMap<(u64, u64), Shared>;

// A file with more than one link frees its blocks only once every link is removed
struct Shared {
    links_seen: u64,
    links: u64,
    bytes: u64,
    owner: Owner,
}

// The plan item a shared file's bytes count for: a build dir, or a file of a log folder or of an
// o1js cache
#[derive(Clone, Copy)]
enum Owner {
    Dir(usize),
    Log(usize, usize),
    Key(usize, usize),
}

// The Docker step: the local context to prune (its builder has the same name), its socket, and
// `docker system df` for the preview
struct DockerPlan {
    context: String,
    host: String,
    usage: String,
}

#[derive(Default)]
struct Tally {
    count: u32,
    bytes: u64,
}

// What a run removed, and what went wrong
#[derive(Default)]
struct Outcome {
    node_modules: Tally,
    next_dirs: Tally,
    target_dirs: Tally,
    old_logs: Tally,
    // The files of o1js's caches in projects
    keys: Tally,
    // Home caches cleaned and what they freed, and caches or parts of them a program used by the
    // time of the removal, left alone
    caches: Tally,
    in_use: u32,
    // What was removed off the startup volume, whose space thinning cannot return
    off_startup: u64,
    // Planned items that changed or went away between the scan and their removal
    skipped: u32,
    // "path: error" for each removal that failed; any of them makes the exit code 1
    failures: Vec<String>,
    // What the prunes reclaimed by Docker's own count, the sizes mclean could read added up, and
    // whether one printed a size it could not read. A prune that failed adds nothing.
    docker_reclaimed: u64,
    docker_unreadable: bool,
    // Scan, Docker and tmutil problems: reported, never failures
    warnings: u32,
}

// Runs a read-only command and returns what it printed, or why it failed: run with PROBE_LIMIT, or
// canned output in tests
type Probe<'a> = dyn Fn(&str, &[&str]) -> Result<String, String> + Sync + 'a;

// The wait for the space Docker's prunes free: Docker Desktop returns it to macOS seconds after a
// prune, as its VM trims its disk image, and only free space shows it
#[derive(Debug, PartialEq)]
struct Wait {
    // Free bytes right before the prunes
    base: u64,
    // Docker's count, as in Outcome
    reclaimed: u64,
    unreadable: bool,
    // Thinning ran after the prunes, so part of a rise can be its
    thinning: bool,
    // What thinning returns besides Docker's space: the removed bytes, when a local snapshot held
    // them, else 0
    thinned: u64,
    // How long the wait lasts at least before reaching the expected rise ends it: thinning can
    // return more than expected at once, before Docker's share arrives
    floor: Duration,
}

// Why a wait ended
#[derive(Clone, Copy, Debug, PartialEq)]
enum WaitEnd {
    // Free space rose by 90% of what was expected
    Reached,
    // Free space stopped rising
    Settled,
    // DOCKER_WAIT passed
    Limit,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::NodeModules => "node_modules",
            Kind::Next => ".next",
            Kind::Target => "target",
        }
    }
}

impl Folder {
    fn size(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }
}

impl Plan {
    fn dir_bytes(&self) -> u64 {
        self.dirs.iter().map(|dir| dir.size).sum()
    }

    fn log_bytes(&self) -> u64 {
        self.logs.iter().map(Folder::size).sum()
    }

    fn key_bytes(&self) -> u64 {
        self.keys.iter().map(Folder::size).sum()
    }

    // What the scan plans to remove, the home caches aside
    fn bytes(&self) -> u64 {
        self.dir_bytes() + self.log_bytes() + self.key_bytes()
    }

    fn is_empty(&self) -> bool {
        self.dirs.is_empty() && self.logs.is_empty() && self.keys.is_empty()
    }
}

impl fmt::Display for Tally {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.count, format_size(self.bytes))
    }
}

impl Outcome {
    fn tally(&mut self, kind: Kind) -> &mut Tally {
        match kind {
            Kind::NodeModules => &mut self.node_modules,
            Kind::Next => &mut self.next_dirs,
            Kind::Target => &mut self.target_dirs,
        }
    }

    fn removed_bytes(&self) -> u64 {
        self.node_modules.bytes
            + self.next_dirs.bytes
            + self.target_dirs.bytes
            + self.old_logs.bytes
            + self.keys.bytes
            + self.caches.bytes
    }

    // What was removed on the startup volume: what thinning can return
    fn startup_bytes(&self) -> u64 {
        self.removed_bytes().saturating_sub(self.off_startup)
    }

    fn fail(&mut self, path: &Path, error: impl fmt::Display) {
        err!("Failed to remove {}: {error}", path.display());
        self.failures.push(format!("{}: {error}", path.display()));
    }

    fn skip(&mut self, path: &Path) {
        out!("Skipped (changed since the scan): {}", path.display());
        self.skipped += 1;
    }
}

fn main() -> ExitCode {
    // Arguments first: a typo or a path exits 2 before anything is read
    let (confirm, modules) = match parse_args(std::env::args_os().skip(1)) {
        Ok(Mode::Clean(confirm, modules)) => (confirm, modules),
        // Before the current directory is read: info measures more than it
        Ok(Mode::Info(scope)) => return info_main(scope),
        Ok(Mode::Help) => {
            out!("mclean {VERSION}");
            let _ = write!(io::stdout(), "{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Mode::Version) => {
            out!("mclean {VERSION}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            err!("mclean: {e}");
            let _ = write!(io::stderr(), "{USAGE}");
            return ExitCode::from(2);
        }
    };
    // Read it now: a denied directory (macOS privacy settings) must not look like nothing to do
    let start = match std::env::current_dir().and_then(|dir| fs::read_dir(&dir).map(|_| dir)) {
        Ok(dir) => dir,
        Err(e) => {
            err!("Error: cannot read the current directory: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mode = match confirm {
        Confirm::DryRun => "dry run, nothing will be removed",
        Confirm::Ask => "asks before removing",
        Confirm::Yes => "--yes, removes without asking",
    };
    // Said before the scan, so a plan without node_modules lines cannot read as none found
    let fast = match modules {
        Modules::Remove => "",
        Modules::Keep => "; --fast, keeps node_modules",
    };
    out!(
        "mclean v{VERSION} ({mode}{fast}): scanning {}",
        start.display()
    );

    // Scan: read-only, builds the plan. The home caches are sized beside the scan: both mostly wait
    // for the disk. The files print first: a hung docker cannot hide them.
    let macos = cfg!(target_os = "macos");
    let cutoff = log_cutoff(SystemTime::now());
    let path_var = std::env::var_os("PATH");
    let ps = caches::list_processes;
    // The preview asks once, for the build folders and for the caches
    let listed = Arc::new(OnceLock::new());
    let preview_ps = move || -> Result<String, String> { listed.get_or_init(ps).clone() };
    let home = caches::home_folder();
    // The scan leaves the home caches to their own step, whatever it decides about each, and the
    // programs' data in each home folder alone
    let home_path = home.as_ref().ok().map(|home| home.path.as_path());
    let scan_ps = preview_ps.clone();
    let preview = Cell::new(true);
    let avoid = Avoid {
        uses: guards::Uses::asking(home_path, move || {
            let running = if preview.take() { scan_ps() } else { ps() }?;
            Ok((running, probe("lsof", &guards::LSOF_ARGS)?))
        }),
        ..Avoid::new(home_path)
    };
    let (plan, caches) = thread::scope(|threads| {
        let sizing = threads.spawn(|| caches::plan(home, preview_ps, path_var.as_deref(), cutoff));
        let plan = plan_cleanup(&start, cutoff, modules, avoid);
        (plan, sizing.join())
    });
    let caches = caches.unwrap_or_else(|_| caches::CachePlan::failed());
    print_file_plan(&plan);
    caches::print_plan(&caches);
    out!("Checking Docker and local snapshots...");
    let docker = docker_preview(&probe);
    // Thinning returns what is removed on the startup volume: below the start directory, in the
    // home folder, or both
    let thin_here = macos && on_startup_volume(&start);
    let home_here = macos && caches.home.as_deref().is_some_and(on_startup_volume);
    let snapshots = (thin_here || home_here).then(|| list_snapshots(&probe));
    // In the order they run
    print_docker_plan(&docker);
    if macos {
        let files = if thin_here { plan.bytes() } else { 0 };
        let home = if home_here { caches.bytes() } else { 0 };
        // The wait measures the start directory's volume
        let wait = thin_here && docker.is_ok();
        print_thin_plan(files + home, snapshots.as_ref(), docker.is_ok(), wait);
    }

    if plan.is_empty() && !caches.has_work() && docker.is_err() {
        if plan.warnings + caches.warnings > 0 {
            out!("Nothing to clean in what could be read.");
        } else {
            out!("Nothing to clean.");
        }
        if let Some(Ok(names)) = &snapshots {
            print_thin_hint(names);
        }
        return ExitCode::SUCCESS;
    }
    if confirm == Confirm::DryRun {
        out!("Dry run: nothing was removed.");
        return ExitCode::SUCCESS;
    }
    // Not answering yes exits 1, as apt and terraform do: the cleanup asked for did not happen
    if confirm == Confirm::Ask && !(show_prompt() && confirm_proceed(&mut io::stdin().lock())) {
        out!("Aborted: nothing was removed.");
        return ExitCode::FAILURE;
    }

    // Execute: removals, the home caches, then Docker, then on macOS snapshot thinning, which
    // returns the space of all of them, a wait for Docker's share, and the free space gained. Each
    // step reports as it ends: a later one can take minutes.
    let free_before = macos.then(free_space);
    // The home caches free space on the home folder's volume: measured too when that is another
    let home_volume = caches
        .home
        .as_deref()
        .filter(|home| macos && caches.has_work() && !same_volume(home, &start));
    let home_before = home_volume.map(free_space_at);
    let mut outcome = execute(&plan);
    caches::execute(&caches, ps, &mut outcome);
    outcome.off_startup += off_startup(&outcome, thin_here, home_here);
    outcome.warnings +=
        plan.warnings + caches.warnings + u32::from(matches!(snapshots, Some(Err(_))));
    print_removals(&outcome, &plan, &caches);
    // What the wait compares with: a df that fails here only means no wait
    let base = (thin_here && docker.is_ok())
        .then(free_space)
        .and_then(Result::ok);
    match &docker {
        Ok(docker) => prune_docker(&docker.context, &mut outcome),
        Err(e) => {
            out!("Docker skipped: {e}");
            outcome.warnings += 1;
        }
    }
    let pruned = Instant::now();
    let freed = outcome
        .startup_bytes()
        .saturating_add(outcome.docker_reclaimed);
    let due = (thin_here || home_here) && freed >= THIN_MIN_BYTES;
    let thinned = due && thin_snapshots(&mut outcome);
    let holding = snapshots
        .as_ref()
        .and_then(|listed| listed.as_ref().ok())
        .is_some_and(|names| snapshots_holding_files(names) > 0);
    match Wait::new(base, &outcome, thinned, holding) {
        Ok(wait) => wait_and_report(&wait, pruned),
        Err(Some(line)) => out!("{line}"),
        Err(None) => {}
    }
    let left = if due {
        snapshots_left(&mut outcome)
    } else {
        snapshots.and_then(Result::ok)
    };
    print_status(&outcome);
    if let Some(before) = free_before {
        print_free_space("Free space", before, free_space());
    }
    if let (Some(home), Some(before)) = (home_volume, home_before) {
        let label = format!("Free space on the volume of {}", home.display());
        print_free_space(&label, before, free_space_at(home));
    }
    if let Some(names) = &left {
        print_thin_hint(names);
    }
    if outcome.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(target_os = "macos")]
fn info_main(scope: Scope) -> ExitCode {
    info::main(scope)
}

#[cfg(not(target_os = "macos"))]
fn info_main(_: Scope) -> ExitCode {
    err!("mclean: mclean info needs macOS");
    ExitCode::from(2)
}

// Flags and the word info. Anything else, a path included, is an error before anything is
// scanned, so a typo can never start a cleanup.
fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Mode, String> {
    let mut dry_run = false;
    let mut yes = false;
    let mut fast = false;
    let mut help = false;
    let mut version = false;
    let mut info = false;
    let mut all = false;
    for arg in args {
        match arg.to_str() {
            Some("-n" | "--dry-run") => dry_run = true,
            Some("-y" | "--yes") => yes = true,
            // No -f: in rm and git clean it means force
            Some("--fast") => fast = true,
            Some("-h" | "--help") => help = true,
            Some("-V" | "--version") => version = true,
            Some("info") => info = true,
            Some("--all") => all = true,
            _ => return Err(format!("unknown argument '{}'", arg.display())),
        }
    }
    let modules = if fast { Modules::Keep } else { Modules::Remove };
    // --help, then --version, win over a run; --dry-run wins over --yes; --fast goes with each.
    // info only reports: a flag of a cleanup with it, or --all without it, is a mistake.
    let mode = if help {
        Mode::Help
    } else if version {
        Mode::Version
    } else if info && (dry_run || yes || fast) {
        return Err("info only reports: it takes no -n, -y or --fast".to_string());
    } else if info {
        Mode::Info(if all { Scope::All } else { Scope::Default })
    } else if all {
        return Err("--all goes only with info".to_string());
    } else if dry_run {
        Mode::Clean(Confirm::DryRun, modules)
    } else if yes {
        Mode::Clean(Confirm::Yes, modules)
    } else {
        Mode::Clean(Confirm::Ask, modules)
    };
    Ok(mode)
}

// Walks dir and plans what to remove; place: what dir is part of. It only reads: an unreadable
// directory is a warning and the walk goes on.
fn scan_directory(
    dir: &Path,
    meta: &fs::Metadata,
    place: Place,
    cutoff: SystemTime,
    plan: &mut Plan,
) {
    let in_logs = dir.file_name().is_some_and(|name| name == "logs");
    let at_home = plan.avoid.home_at(meta).map(Path::to_path_buf);
    let entries = read_entries(dir, &mut plan.warnings);
    // A manifest is a regular file of exactly this name, from the listing: a stat would follow a
    // symlink, and on a case-insensitive volume also accept cargo.toml
    let has_file = |name: &str| {
        entries
            .iter()
            .any(|entry| entry.file_name() == name && entry.file_type().is_ok_and(|t| t.is_file()))
    };
    let has_entry = |name: &str| entries.iter().any(|entry| entry.file_name() == name);
    let in_package = has_file("package.json");
    // Where programs keep their data, a git checkout is the user's work, unless that folder itself
    // is one: a tool installed so, as ~/.nvm
    let is_checkout = plan.data.as_deref() != Some(dir) && has_entry(".git");
    let goes = match place.goes {
        Goes::Nothing if is_checkout => Goes::All,
        Goes::NothingAtWork if is_checkout => Goes::Rust,
        goes => goes,
    };
    let ours = goes == Goes::All;
    // A build folder Cargo made, whatever its name and with no Cargo.toml beside it. Not a home
    // folder, whatever is in it.
    let mut builds = place.builds;
    if builds != Builds::No && at_home.is_none() && has_entry(guards::RUSTC_INFO) {
        let made = if builds == Builds::Here && goes.takes(Kind::Target) {
            guards::cargo_made(dir)
        } else {
            CargoMade::Around
        };
        match made {
            CargoMade::No => {}
            CargoMade::Around => builds = Builds::No,
            CargoMade::Shared(others) => {
                plan.kept.push(format!(
                    "Keep {}: {}: it also holds {}",
                    Kind::Target.name(),
                    dir.display(),
                    some_of(&others)
                ));
                return;
            }
            CargoMade::Whole(_) => {
                plan_or_keep(Kind::Target, dir.to_path_buf(), meta, true, plan);
                return;
            }
        }
    }
    // A key folder outside a project is a copy someone keeps: o1js writes where a program runs
    if place.in_project && ours {
        plan_keys(dir, &entries, plan);
    }
    // Of a home folder's hidden folders, those where coding agents work are scanned all the same
    if at_home.is_some() {
        scan_work_places(guards::work_places(dir), dir, cutoff, plan);
    }
    for entry in &entries {
        // file_type() does not follow symlinks: a linked directory is never entered or removed
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let file_name = entry.file_name();
        // A folder mclean set aside is being deleted, or the home caches step deletes it
        if caches::is_aside(&file_name) {
            continue;
        }
        // Programs keep their data, and tools they installed, in these: a node_modules there is no
        // build output. In the folders for media, macOS asks before a program may read them.
        if let Some(home) = &at_home
            && guards::apart_at_home(&file_name)
        {
            if !plan.passed_homes.contains(home) {
                plan.passed_homes.push(home.clone());
            }
            continue;
        }
        // A node_modules with no package.json beside it holds installed tools, npm itself in
        // Homebrew's lib/node_modules: what is build output elsewhere is a part of them. --fast
        // keeps every other one too. A kept one is never opened, so nothing below it is found. The
        // checks below guard what is entered or removed: a kept one on another volume, gone since
        // the listing, or that cannot be stat'ed needs no warning.
        if file_name == "node_modules" && (plan.modules == Modules::Keep || !in_package || !ours) {
            plan.kept_modules += u32::from(ours);
            continue;
        }
        let path = entry.path();
        // That type dates from the listing, up to a minute ago, and read_dir follows symlinks:
        // ask again, so a directory swapped for a link since then is not opened
        let meta = match entry.metadata() {
            Ok(meta) if meta.is_dir() => meta,
            Ok(_) => continue,
            Err(e) => {
                warn(
                    &mut plan.warnings,
                    &format!("cannot read {}: {e}", path.display()),
                );
                continue;
            }
        };
        // From /, a folder of macOS's Data volume / shows: the walk meets it there
        if plan.start == Path::new("/") && firmlinked(&path, &meta) {
            continue;
        }
        // A folder of macOS or installed programs: only the temporary ones in it are scanned
        if plan.avoid.system.holds(&meta) {
            for inner in plan.avoid.system.scanned_in(&path) {
                if let Ok(meta) = fs::symlink_metadata(&inner)
                    && meta.is_dir()
                    && meta.dev() == plan.dev
                {
                    let place = Place {
                        in_project: false,
                        goes,
                        builds: Builds::Below,
                    };
                    scan_directory(&inner, &meta, place, cutoff, plan);
                }
            }
            plan.passed_system.push(path);
            continue;
        }
        if meta.dev() != plan.dev {
            warn_other_volume(&path, &mut plan.warnings);
            continue;
        }
        // A home cache: its own step cleans it, by its own rules
        if plan.avoid.caches.contains_key(&file_id(&meta)) {
            continue;
        }
        // An app bundle: what is in it is the app's
        if is_app_bundle(&path, &file_name) {
            continue;
        }
        // node_modules and .next next to a package.json, target next to a Cargo.toml, and the
        // devnet, testnet and mainnet folders directly inside a logs directory
        let kind = match &*file_name.to_string_lossy() {
            // One with no package.json beside it is kept above
            "node_modules" => Kind::NodeModules,
            ".next" if in_package => Kind::Next,
            "target" if has_file("Cargo.toml") => Kind::Target,
            ".git" => continue,
            "devnet" | "testnet" | "mainnet" if in_logs => {
                if ours {
                    scan_log_folder(path, cutoff, plan);
                }
                continue;
            }
            _ => {
                // Recursively process subdirectories
                let place = Place {
                    in_project: in_package,
                    goes,
                    builds: if builds == Builds::No {
                        Builds::No
                    } else {
                        Builds::Here
                    },
                };
                scan_directory(&path, &meta, place, cutoff, plan);
                continue;
            }
        };
        // A program's own, where programs keep their data, or not Rust's, where an agent works
        if goes.takes(kind) {
            plan_or_keep(kind, path, &meta, false, plan);
        }
    }
}

// Scans the folders below home where coding agents work, for Rust build folders only
fn scan_work_places(places: Vec<PathBuf>, home: &Path, cutoff: SystemTime, plan: &mut Plan) {
    for path in places {
        let place = Place {
            in_project: false,
            goes: Goes::Rust,
            builds: if guards::built_around(&path, home) {
                Builds::No
            } else {
                Builds::Below
            },
        };
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir()
            && meta.dev() == plan.dev
            && !plan.avoid.caches.contains_key(&file_id(&meta))
        {
            scan_directory(&path, &meta, place, cutoff, plan);
        }
    }
}

// The first of some names and how many more there are
fn some_of(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [name] => name.clone(),
        [name, more @ ..] => format!("{name} and {} more", more.len()),
    }
}

// Plans a build folder's removal, or says why it stays
fn plan_or_keep(kind: Kind, path: PathBuf, meta: &fs::Metadata, told: bool, plan: &mut Plan) {
    if let Some(why) = why_kept(kind, &path, plan) {
        plan.kept
            .push(format!("Keep {}: {}: {why}", kind.name(), path.display()));
        return;
    }
    // The one sign of life in a scan that takes a minute or more
    err!("Sizing {}: {}", kind.name(), path.display());
    let dev = plan.dev;
    plan_build_dir(kind, path, meta, told, dev, plan);
}

// Why a build folder stays, if it does: a program uses it, git tracks files in it, or nobody can
// tell
fn why_kept(kind: Kind, path: &Path, plan: &mut Plan) -> Option<String> {
    match plan.avoid.uses.of(kind, path, Duration::MAX) {
        Ok(None) => {}
        Ok(Some(users)) => {
            plan.in_use += 1;
            return Some(users);
        }
        Err(e) => {
            warn_untold(&plan.avoid.uses, &e, &mut plan.warnings);
            return Some(UNTOLD.to_string());
        }
    }
    match guards::tracked(path) {
        Ok(0) => None,
        Ok(1) => Some("git tracks 1 file in it".to_string()),
        Ok(files) => Some(format!("git tracks {files} files in it")),
        Err(e) => {
            let message = format!(
                "not removing {}: cannot tell whether git tracks files in it: {e}",
                path.display()
            );
            warn(&mut plan.warnings, &message);
            Some("cannot tell whether git tracks files in it".to_string())
        }
    }
}

const UNTOLD: &str = "cannot tell which programs use it";

// Warns, once a run, that build folders stay because ps or lsof failed
fn warn_untold(uses: &guards::Uses, e: &str, warnings: &mut u32) {
    if !uses.warned.replace(true) {
        let message = format!("build folders left alone: cannot tell which programs use them: {e}");
        warn(warnings, &message);
    }
}

// Sizes a build dir and plans it, unless something below it is not on device dev: that is another
// volume mounted inside, which removing the directory would empty
fn plan_build_dir(
    kind: Kind,
    path: PathBuf,
    meta: &fs::Metadata,
    told: bool,
    dev: u64,
    plan: &mut Plan,
) {
    let owner = Owner::Dir(plan.dirs.len());
    // A map of its own: a directory dropped here must leave no links counted
    let mut shared = SharedInodes::new();
    let Some(contents) = dir_size(&path, dev, owner, &mut shared, &mut plan.warnings) else {
        let message = format!(
            "not removing {}: another volume is mounted inside it",
            path.display()
        );
        warn(&mut plan.warnings, &message);
        return;
    };
    let mut size = disk_bytes(meta) + contents;
    if kind == Kind::Target {
        // One told by its name keeps those of its own deploy folder
        let found = if told {
            guards::keypairs_in(&path).map(|keypairs| (keypairs, true))
        } else {
            guards::beside_keypairs(&path).map(|contents| match contents {
                None => (Vec::new(), true),
                Some(contents) => (contents.keypairs, !contents.going.is_empty()),
            })
        };
        let (keypairs, more) = match found {
            Ok(found) => found,
            Err(e) => {
                let message = format!("not removing {}: {e}", path.display());
                warn(&mut plan.warnings, &message);
                return;
            }
        };
        let mut folders: BTreeMap<&Path, usize> = BTreeMap::new();
        for folder in keypairs.iter().filter_map(|keypair| keypair.parent()) {
            *folders.entry(folder).or_default() += 1;
        }
        for (folder, count) in folders {
            plan.kept.push(format!(
                "Keep {count} Solana program keypair(s) in {}: no build makes the same one again",
                folder.display()
            ));
        }
        if !more {
            return;
        }
        let stays = if told {
            guards::with_tags(&path, keypairs)
        } else {
            keypairs
        };
        size = size.saturating_sub(guards::staying(&path, &stays));
    }
    merge_shared(&mut plan.shared, shared);
    plan.dirs.push(BuildDir {
        kind,
        path,
        size,
        id: file_id(meta),
        told,
        linked: HashSet::new(),
    });
}

// Plans the files of a logs/devnet, logs/testnet or logs/mainnet folder older than the cut-off
fn scan_log_folder(path: PathBuf, cutoff: SystemTime, plan: &mut Plan) {
    let mut files = Vec::new();
    let folder = plan.logs.len();
    find_old_logs(&path, cutoff, folder, &mut files, plan);
    if !files.is_empty() {
        plan.logs.push(Folder { path, files });
    }
}

// What o1js's cache adds to an entry's name for the file that says which version of it this is
const KEY_HEADER: &str = ".header";

// The entries of o1js's cache among the names of a folder's regular files, sorted. Each is two
// files, the data in <name> and its version in <name>.header, named for a program's prover or
// verification key, or for the points all programs share: srs-fp-65536, lagrange-basis-fq-16384.
// The names alone tell: no key file is opened.
pub(crate) fn key_entries<'a>(files: impl Iterator<Item = &'a OsStr>) -> Vec<&'a str> {
    let named: HashSet<&str> = files
        .filter_map(OsStr::to_str)
        .filter(|name| is_key_name(name.strip_suffix(KEY_HEADER).unwrap_or(name)))
        .collect();
    let mut entries: Vec<&str> = named
        .iter()
        .filter_map(|name| name.strip_suffix(KEY_HEADER))
        .filter(|name| named.contains(name))
        .collect();
    entries.sort_unstable();
    entries
}

// Whether o1js names a cache entry so. In a program's and a method's name it keeps only a-z, 0-9,
// _ and -.
fn is_key_name(name: &str) -> bool {
    const PROGRAM: [&str; 4] = ["step-pk-", "step-vk-", "wrap-pk-", "wrap-vk-"];
    const POINTS: [&str; 4] = [
        "srs-fp-",
        "srs-fq-",
        "lagrange-basis-fp-",
        "lagrange-basis-fq-",
    ];
    let after = |kinds: &[&str], allowed: fn(u8) -> bool| {
        kinds
            .iter()
            .filter_map(|kind| name.strip_prefix(kind))
            .any(|rest| !rest.is_empty() && rest.bytes().all(allowed))
    };
    let word = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    after(&PROGRAM, word) || after(&POINTS, |b| b.is_ascii_digit())
}

// Plans the files of o1js's cache directly in dir. The folder and whatever else is in it stay. A
// program that finds none computes them again, one that runs meanwhile too.
fn plan_keys(dir: &Path, entries: &[fs::DirEntry], plan: &mut Plan) {
    let regular: Vec<OsString> = entries
        .iter()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
        .map(fs::DirEntry::file_name)
        .collect();
    let folder = plan.keys.len();
    let mut files = Vec::new();
    for name in key_entries(regular.iter().map(OsString::as_os_str)) {
        let data = dir.join(name);
        let header = dir.join(format!("{name}{KEY_HEADER}"));
        let both = [data, header].map(|path| fs::symlink_metadata(&path).map(|meta| (path, meta)));
        // Gone or replaced since the listing: not an entry any more
        let [Ok(data), Ok(header)] = both else {
            continue;
        };
        if !data.1.is_file() || !header.1.is_file() {
            continue;
        }
        for (path, meta) in [data, header] {
            let owner = Owner::Key(folder, files.len());
            files.push(PlannedFile {
                path,
                size: file_bytes(&meta, owner, &mut plan.shared),
                id: file_id(&meta),
                mtime: mtime(&meta),
            });
        }
    }
    if !files.is_empty() {
        plan.keys.push(Folder {
            path: dir.to_path_buf(),
            files,
        });
    }
}

// Regular files below dir, at any depth, last modified before the cut-off, whatever their names.
// Directories stay, and so do symlinks and the .git directories the whole scan skips.
fn find_old_logs(
    dir: &Path,
    cutoff: SystemTime,
    folder: usize,
    files: &mut Vec<PlannedFile>,
    plan: &mut Plan,
) {
    for entry in read_entries(dir, &mut plan.warnings) {
        let path = entry.path();
        // DirEntry::metadata() does not follow symlinks: a link is neither a file nor a directory
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(e) => {
                warn(
                    &mut plan.warnings,
                    &format!("cannot read {}: {e}", path.display()),
                );
                continue;
            }
        };
        if meta.is_dir() {
            if entry.file_name() == ".git" {
                continue;
            }
            if meta.dev() != plan.dev {
                warn_other_volume(&path, &mut plan.warnings);
                continue;
            }
            find_old_logs(&path, cutoff, folder, files, plan);
        } else if meta.is_file() && is_old(&meta, cutoff) {
            let owner = Owner::Log(folder, files.len());
            files.push(PlannedFile {
                path,
                size: file_bytes(&meta, owner, &mut plan.shared),
                id: file_id(&meta),
                mtime: mtime(&meta),
            });
        }
    }
}

// Device and inode: the removal checks them again, because a directory replaced after the scan
// makes the same path name something else
fn file_id(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

// The modification time as the scan saw it, to tell a file rewritten since then
fn mtime(meta: &fs::Metadata) -> (i64, i64) {
    (meta.mtime(), meta.mtime_nsec())
}

// True when a file was last modified before the cut-off; an unreadable time keeps the file
fn is_old(meta: &fs::Metadata, cutoff: SystemTime) -> bool {
    meta.modified().is_ok_and(|modified| modified < cutoff)
}

// Files last modified before this instant, 30 days before the scan, are old
fn log_cutoff(now: SystemTime) -> SystemTime {
    now.checked_sub(LOG_MAX_AGE).unwrap_or(UNIX_EPOCH)
}

// The entries of dir sorted by name; an unreadable directory or entry is a warning
fn read_entries(dir: &Path, warnings: &mut u32) -> Vec<fs::DirEntry> {
    let mut entries = Vec::new();
    match fs::read_dir(dir) {
        Ok(read) => {
            for entry in read {
                match entry {
                    Ok(entry) => entries.push(entry),
                    Err(e) => warn(warnings, &format!("cannot read in {}: {e}", dir.display())),
                }
            }
        }
        Err(e) => warn(warnings, &format!("cannot read {}: {e}", dir.display())),
    }
    entries.sort_by_key(|entry| entry.file_name());
    entries
}

// The allocated blocks of dir's contents, as du counts them: a sparse file counts what it occupies,
// an APFS clone counts in full. Symlinks are not followed, and what cannot be read counts as 0. None
// if another volume is mounted below dir: removing dir would empty it.
fn dir_size(
    dir: &Path,
    dev: u64,
    owner: Owner,
    shared: &mut SharedInodes,
    warnings: &mut u32,
) -> Option<u64> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // Files come and go in a target a build is writing to
        Err(e) if gone(&e) => return Some(0),
        Err(e) => {
            warn(warnings, &format!("cannot size {}: {e}", dir.display()));
            return Some(0);
        }
    };
    let mut size = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        size += if meta.is_dir() {
            if meta.dev() != dev {
                return None;
            }
            disk_bytes(&meta) + dir_size(&entry.path(), dev, owner, shared, warnings)?
        } else {
            file_bytes(&meta, owner, shared)
        };
    }
    Some(size)
}

// Allocated bytes: st_blocks counts 512-byte units
fn disk_bytes(meta: &fs::Metadata) -> u64 {
    meta.blocks().saturating_mul(512)
}

// What one link to a file counts for. With more links, nothing yet: the file is recorded in
// shared, and settle_shared counts it once if every link to it is in the plan.
fn file_bytes(meta: &fs::Metadata, owner: Owner, shared: &mut SharedInodes) -> u64 {
    if meta.nlink() <= 1 {
        return disk_bytes(meta);
    }
    let file = shared.entry(file_id(meta)).or_insert(Shared {
        links_seen: 0,
        links: meta.nlink(),
        bytes: disk_bytes(meta),
        owner,
    });
    file.links_seen += 1;
    0
}

// Adds what one build dir met to the plan's record; the bytes stay with the item that met it first
fn merge_shared(into: &mut SharedInodes, from: SharedInodes) {
    for (id, file) in from {
        let seen = file.links_seen;
        into.entry(id)
            .and_modify(|known| known.links_seen += seen)
            .or_insert(file);
    }
}

// Adds each hard-linked file whose links are all in the plan, once, to the item that met it
// first. One with a link elsewhere (a node_modules hard-linked to a package store) frees nothing.
fn settle_shared(plan: &mut Plan) {
    for (id, file) in &plan.shared {
        if file.links_seen < file.links {
            continue;
        }
        match file.owner {
            Owner::Dir(dir) => {
                plan.dirs[dir].size += file.bytes;
                plan.dirs[dir].linked.insert(*id);
            }
            Owner::Log(folder, log) => plan.logs[folder].files[log].size += file.bytes,
            Owner::Key(folder, key) => plan.keys[folder].files[key].size += file.bytes,
        }
    }
}

// Scans start and sizes what it plans to remove. The walk enters no node_modules, and with
// Modules::Keep (--fast) it plans none; a .next or target is still sized and removed whole, and
// the log folders never see the flag, so their rule stays age only.
fn plan_cleanup(start: &Path, cutoff: SystemTime, modules: Modules, avoid: Avoid) -> Plan {
    let mut plan = Plan {
        start: start.to_path_buf(),
        modules,
        avoid,
        ..Plan::default()
    };
    // A start inside a home cache, or a folder set aside, is the home caches step's
    plan.held = plan.avoid.holding(start);
    if plan.held.is_some() {
        return plan;
    }
    // One in a system folder, or among a user's own apps, is in what belongs to installed programs
    if let Some(folder) = plan.avoid.system.over(start) {
        plan.held = Some(format!(
            "macOS and installed programs keep their files in {}",
            folder.display()
        ));
        return plan;
    }
    let mut goes = Goes::All;
    // The agents' folders in home folders, if start is where one works. More than one if it has a
    // home folder of its own there.
    let at_work = plan.avoid.homes.iter().filter_map(|(_, home)| {
        let places = guards::work_places(home);
        let place = places.iter().find(|place| start.starts_with(place))?;
        let name = place.strip_prefix(home).ok()?.components().next()?;
        Some(home.join(name))
    });
    let at_work: Vec<PathBuf> = at_work.collect();
    // And the places below start, if it is among an agent's own files, with that home folder
    let mut below = None;
    // The nearest home folder's rules first
    if let Some((folder, name)) = plan.avoid.home_entry(start)
        && !at_work.iter().any(|agents| agents == folder)
    {
        if name == "Applications" {
            plan.held = Some(format!("installed programs are in {}", folder.display()));
            return plan;
        }
        if guards::is_agents(name) {
            let home = folder.parent().unwrap_or(folder).to_path_buf();
            let mut places = guards::work_places(&home);
            places.retain(|place| place.starts_with(start));
            if places.is_empty() {
                plan.held = Some(format!(
                    "a coding agent keeps its programs and data in {}, and only its worktrees and scratch folders are cleaned",
                    folder.display()
                ));
                return plan;
            }
            plan.data = Some(folder.to_path_buf());
            below = Some((places, home));
        } else if guards::holds_data(name) {
            let checkout = start
                .ancestors()
                .take_while(|above| *above != folder)
                .any(guards::is_checkout);
            if !checkout {
                goes = if at_work.is_empty() {
                    Goes::Nothing
                } else {
                    Goes::NothingAtWork
                };
            }
            plan.data = Some(folder.to_path_buf());
        }
    }
    if goes == Goes::All
        && below.is_none()
        && let Some(agents) = at_work.into_iter().next()
    {
        goes = Goes::Rust;
        plan.data = Some(agents);
    }
    // A start inside a node_modules is all node_modules: nothing below it is build output, even
    // next to a package's own package.json
    if in_node_modules(start) {
        return plan;
    }
    let meta = match fs::metadata(start) {
        Ok(meta) => meta,
        Err(e) => {
            warn(
                &mut plan.warnings,
                &format!("cannot read {}: {e}", start.display()),
            );
            return plan;
        }
    };
    plan.dev = meta.dev();
    if let Some((places, home)) = below {
        scan_work_places(places, &home, cutoff, &mut plan);
    } else {
        // As for a log folder, a key folder is found from above it, not from inside. A build that
        // ran in a folder above can have the start as a part of it.
        let homes = &plan.avoid.homes;
        let in_build = start.ancestors().skip(1).any(|above| {
            fs::symlink_metadata(above.join(guards::RUSTC_INFO)).is_ok()
                && !homes.iter().any(|(_, home)| home == above)
        });
        let place = Place {
            in_project: false,
            goes,
            builds: if in_build { Builds::No } else { Builds::Below },
        };
        scan_directory(start, &meta, place, cutoff, &mut plan);
    }
    settle_shared(&mut plan);
    plan
}

// Whether dir is a node_modules or inside one, by its exact name as the walk compares it. The start
// is current_dir(), a real path, so a workspace package reached through a link in node_modules is
// not inside one.
fn in_node_modules(dir: &Path) -> bool {
    dir.components()
        .any(|part| part.as_os_str() == "node_modules")
}

// A read-only command, stopped at PROBE_LIMIT
fn probe(program: &str, args: &[&str]) -> Result<String, String> {
    run(program, args, PROBE_LIMIT)
}

// Read-only: the current docker context, if its socket is this machine's and its daemon answers,
// with the daemon's disk usage. The error says why the Docker step is skipped.
fn docker_preview(probe: &Probe<'_>) -> Result<DockerPlan, String> {
    let context = probe("docker", &CONTEXT_INSPECT)?;
    let home = std::env::home_dir().unwrap_or_default();
    let (name, host) = local_context(&context, &home)?;
    let usage = probe("docker", &["--context", name, "system", "df"])?;
    Ok(DockerPlan {
        context: name.to_string(),
        host: host.to_string(),
        usage,
    })
}

// The name and socket in `docker context inspect` output, if the socket is this machine's own: the
// system one or Docker Desktop's. A unix:// address alone proves nothing, because a socket can
// forward to another machine (ssh -L, Docker Offload).
fn local_context<'a>(inspect: &'a str, home: &Path) -> Result<(&'a str, &'a str), String> {
    // A context name has no spaces, and the trim leaves no empty name (an empty --builder would
    // mean whichever builder $BUILDX_BUILDER names)
    let Some((name, host)) = inspect.trim().split_once(' ') else {
        return Err(format!("unexpected docker context: {}", inspect.trim()));
    };
    let desktop = format!("unix://{}/.docker/run/docker.sock", home.display());
    if host != "unix:///var/run/docker.sock" && host != desktop {
        return Err(format!(
            "docker context {name} is not this machine's Docker socket ({host})"
        ));
    }
    Ok((name, host))
}

// macOS: the local Time Machine snapshots of the startup volume
fn list_snapshots(probe: &Probe<'_>) -> Result<Vec<String>, String> {
    let output = probe("tmutil", &["listlocalsnapshots", "/"])?;
    Ok(snapshot_names(&output))
}

// macOS: whether dir is on the volume thinning acts on. Both paths are compared: they share a
// device number on this Mac, but nothing promises that.
fn on_startup_volume(dir: &Path) -> bool {
    let dev = |path: &Path| fs::metadata(path).map(|meta| meta.dev()).ok();
    let here = dev(dir);
    here.is_some()
        && (here == dev(Path::new("/")) || here == dev(Path::new("/System/Volumes/Data")))
}

// What the scan plans to remove, printed before anything else can block
fn print_file_plan(plan: &Plan) {
    out!("");
    out!("Plan (nothing has been removed yet):");
    if let Some(why) = &plan.held {
        out!("Not scanned: {why}");
    }
    for home in &plan.passed_homes {
        out!(
            "Not scanned: Library, Applications, Pictures, Movies, Music and the hidden folders in {}, where programs and macOS keep their data, but for the worktrees and scratch folders of coding agents, where only Rust build folders are cleaned",
            home.display()
        );
    }
    if !plan.passed_system.is_empty() {
        let mut folders: Vec<String> = plan
            .passed_system
            .iter()
            .map(|folder| folder.display().to_string())
            .collect();
        folders.sort();
        out!(
            "Not scanned: {}, where macOS and installed programs keep their files",
            folders.join(", ")
        );
    }
    if let Some(folder) = &plan.data {
        if folder.file_name().is_some_and(guards::is_agents) {
            out!(
                "Not scanned: anything but the worktrees and scratch folders in {}, where a coding agent keeps its programs and data; only Rust build folders are cleaned there",
                folder.display()
            );
        } else {
            out!(
                "Not scanned: anything but git checkouts in {}, where programs keep their data",
                folder.display()
            );
        }
    }
    for dir in &plan.dirs {
        out!(
            "Remove {}: {} ({})",
            dir.kind.name(),
            dir.path.display(),
            format_size(dir.size)
        );
    }
    for folder in &plan.logs {
        out!(
            "Remove {} file(s) older than {LOG_MAX_AGE_DAYS} days ({}) in {}",
            folder.files.len(),
            format_size(folder.size()),
            folder.path.display()
        );
    }
    for folder in &plan.keys {
        out!(
            "Remove {} o1js prover key files ({}) in {}",
            folder.files.len(),
            format_size(folder.size()),
            folder.path.display()
        );
    }
    for line in &plan.kept {
        out!("{line}");
    }
    // Counted, never listed or sized: a list would push the Remove lines off screen, and a size
    // needs the walk that is skipped
    let fast = plan.modules == Modules::Keep;
    if plan.held.is_some() {
        // Nothing was scanned, as said above
    } else if in_node_modules(&plan.start) {
        out!(
            "Keep {}: it is part of a node_modules ({}not scanned)",
            plan.start.display(),
            if fast { "--fast: " } else { "" }
        );
    } else if fast {
        out!(
            "Keep {} node_modules (--fast: not scanned)",
            plan.kept_modules
        );
    } else if plan.kept_modules > 0 {
        out!(
            "Keep {} node_modules with no package.json beside them (not scanned)",
            plan.kept_modules
        );
    }
    let count =
        |folders: &[Folder]| -> usize { folders.iter().map(|folder| folder.files.len()).sum() };
    out!(
        "To remove: {} directories ({}), {} o1js prover key files ({}) and {} files in log folders ({}), {} in total",
        plan.dirs.len(),
        format_size(plan.dir_bytes()),
        count(&plan.keys),
        format_size(plan.key_bytes()),
        count(&plan.logs),
        format_size(plan.log_bytes()),
        format_size(plan.bytes())
    );
    if plan.warnings > 0 {
        out!("Scan warnings: {} (see above)", plan.warnings);
    }
}

// macOS: the thinning step of the plan, and with Docker the wait for its space. planned: what the
// plan removes on the startup volume. No snapshots listed means neither this directory nor the
// home folder is on it.
fn print_thin_plan(
    planned: u64,
    snapshots: Option<&Result<Vec<String>, String>>,
    docker: bool,
    wait: bool,
) {
    let Some(snapshots) = snapshots else {
        out!("No thinning: this directory is not on the startup volume");
        return;
    };
    match snapshots {
        Ok(names) => out!("Time Machine: {} local snapshot(s) of /", names.len()),
        Err(e) => err!("Warning: cannot list local snapshots: {e}"),
    }
    let thin = format!(
        "run: tmutil {} (may delete every local snapshot of /, oldest first, until 100 GB more is free)",
        THIN_ARGS.join(" ")
    );
    // What Docker's prunes free is known only once they ran
    if docker {
        out!(
            "Then, if the removals and Docker's prunes free {} or more, {thin}",
            format_size(THIN_MIN_BYTES)
        );
        if wait {
            out!(
                "Then wait up to {} s for Docker to return the pruned space to macOS (skipped if Docker frees under {}, or if local snapshots hold it and none are thinned)",
                DOCKER_WAIT.as_secs(),
                format_size(DOCKER_NOISE)
            );
        }
    } else if planned >= THIN_MIN_BYTES {
        out!(
            "Then, if {} or more was removed, {thin}",
            format_size(THIN_MIN_BYTES)
        );
    } else {
        out!(
            "No thinning: this plan removes less than {}",
            format_size(THIN_MIN_BYTES)
        );
    }
}

// The Docker step of the plan, or why there is none
fn print_docker_plan(docker: &Result<DockerPlan, String>) {
    match docker {
        Ok(docker) => {
            out!(
                "Docker (machine-wide, not only this directory), context {} at {}:",
                docker.context,
                docker.host
            );
            for args in prune_args(&docker.context) {
                out!("Run: docker {}", args.join(" "));
            }
            out!("Docker disk usage now (docker system df):");
            print_indented(&docker.usage);
        }
        Err(e) => out!("Warning: skipping Docker: {e}"),
    }
}

// Asks Proceed? [y/N]. Someone at a terminal must see the plan they answer: a stdout that cannot
// be written ends the run here, and one that goes elsewhere gets the question repeated on stderr.
// An answer piped in was given without looking anyway, like --yes.
fn show_prompt() -> bool {
    let mut stdout = io::stdout();
    let shown = write!(stdout, "Proceed? [y/N] ").and_then(|()| stdout.flush());
    if !io::stdin().is_terminal() {
        return true;
    }
    if let Err(e) = shown {
        err!("Error: cannot show the plan on stdout: {e}. Nothing was removed.");
        return false;
    }
    if !stdout.is_terminal() {
        let _ = write!(
            io::stderr(),
            "Proceed with the plan printed on stdout? [y/N] "
        );
    }
    true
}

// Reads one line: only y or yes proceeds; an empty line, EOF or a read error does not
fn confirm_proceed(input: &mut impl BufRead) -> bool {
    let mut answer = String::new();
    match input.read_line(&mut answer) {
        Ok(0) => {
            out!("");
            false
        }
        Ok(_) => is_yes(&answer),
        Err(e) => {
            err!("");
            err!("Warning: cannot read the answer: {e}");
            false
        }
    }
}

// y or yes in any case, surrounding whitespace ignored
fn is_yes(answer: &str) -> bool {
    let answer = answer.trim();
    answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes")
}

// Removes what the plan lists. Each item is checked again first: the answer may come minutes
// after the scan.
fn execute(plan: &Plan) -> Outcome {
    // What the preview already left alone counts too
    let mut outcome = Outcome {
        in_use: plan.in_use,
        ..Outcome::default()
    };
    // Programs started since the preview: each removal can take a minute, so the answer is renewed
    let uses = &plan.avoid.uses;
    uses.forget();
    for dir in &plan.dirs {
        if unused(dir, uses, &mut outcome) {
            remove_build_dir(dir, &plan.start, uses, &mut outcome);
        }
    }
    for folder in &plan.logs {
        out!(
            "Removing {} file(s) ({}) in {}",
            folder.files.len(),
            format_size(folder.size()),
            folder.path.display()
        );
        for file in &folder.files {
            remove_planned(file, &plan.start, &mut outcome, |outcome| {
                &mut outcome.old_logs
            });
        }
    }
    for folder in &plan.keys {
        out!(
            "Removing {} o1js prover key files ({}) in {}",
            folder.files.len(),
            format_size(folder.size()),
            folder.path.display()
        );
        // The header goes only once its data file is gone: without its header a data file is no
        // entry, and no later run would find it
        for entry in folder.files.chunks(2) {
            let _ = entry.iter().all(|file| {
                remove_planned(file, &plan.start, &mut outcome, |outcome| &mut outcome.keys)
            });
        }
    }
    outcome
}

// Whether no program uses a build folder by now. If one does, or nobody can tell, says that it stays.
fn unused(dir: &BuildDir, uses: &guards::Uses, outcome: &mut Outcome) -> bool {
    let why = match uses.of(dir.kind, &dir.path, uses.recent) {
        Ok(None) => return true,
        Ok(Some(users)) => {
            outcome.in_use += 1;
            users
        }
        Err(e) => {
            warn_untold(uses, &e, &mut outcome.warnings);
            UNTOLD.to_string()
        }
    };
    out!("Keep {}: {}: {why}", dir.kind.name(), dir.path.display());
    false
}

fn remove_build_dir(dir: &BuildDir, start: &Path, uses: &guards::Uses, outcome: &mut Outcome) {
    // Still the same real directory: a symlink put in its place is left alone
    let same_dir = |meta: &fs::Metadata| meta.is_dir() && file_id(meta) == dir.id;
    // Before the check: a blocked terminal must not widen the gap between the check and the removal
    out!(
        "Removing {}: {} ({})",
        dir.kind.name(),
        dir.path.display(),
        format_size(dir.size)
    );
    if !recheck(&dir.path, start, same_dir, outcome) {
        return;
    }
    if dir.told {
        remove_told(dir, start, uses, outcome);
        return;
    }
    // Asked again: a build may have made a keypair since the scan
    if dir.kind == Kind::Target {
        match guards::beside_keypairs(&dir.path) {
            Ok(None) => {}
            Ok(Some(contents)) => {
                remove_beside_keypairs(dir, start, uses, &contents, outcome);
                return;
            }
            Err(e) => {
                outcome.fail(&dir.path, e);
                return;
            }
        }
    }
    if let Err(e) = fs::remove_dir_all(&dir.path) {
        // Gone since the check: nothing was removed, so nothing is counted
        if gone(&e) {
            outcome.skip(&dir.path);
            return;
        }
        err!("Warning: Failed to remove {}: {e}", dir.path.display());
        // That removal can take minutes: the path may name something else by now, or a program
        // started that writes to it, which can be why it failed
        let no_keypairs = || match guards::beside_keypairs(&dir.path) {
            Ok(None) => true,
            _ => dir.kind != Kind::Target,
        };
        let mut again = unused(dir, uses, outcome);
        if again && !no_keypairs() {
            outcome.skip(&dir.path);
            again = false;
        }
        // Last: the questions can take seconds
        if !(again && recheck(&dir.path, start, same_dir, outcome)) {
            let left = if fs::symlink_metadata(&dir.path).is_err() {
                // Moved or removed by someone else: that is not mclean's to count
                dir.size
            } else {
                left_behind(&dir.path, dir.id, dir.size, &dir.linked)
            };
            let freed = dir.size.saturating_sub(left);
            outcome.tally(dir.kind).bytes += freed;
            if freed > 0 {
                out!("  partly removed: {} went", format_size(freed));
            }
            return;
        }
        err!("Trying alternative method...");
        if let Err(e2) = force_remove_dir(&dir.path) {
            let left = left_behind(&dir.path, dir.id, dir.size, &dir.linked);
            let freed = dir.size.saturating_sub(left);
            outcome.tally(dir.kind).bytes += freed;
            let note = if freed > 0 {
                format!(" (partly removed: {} went)", format_size(freed))
            } else {
                String::new()
            };
            outcome.fail(&dir.path, format!("{e2}{note}"));
            return;
        }
    }
    let tally = outcome.tally(dir.kind);
    tally.count += 1;
    tally.bytes += dir.size;
}

// Removes a build folder told by Cargo's files, if they still tell it: one entry after another, as
// long as it is the same folder and no program uses it, and those files last. So what an
// interrupted run leaves is told by the next one.
fn remove_told(dir: &BuildDir, start: &Path, uses: &guards::Uses, outcome: &mut Outcome) {
    let CargoMade::Whole(lock) = guards::cargo_made(&dir.path) else {
        outcome.skip(&dir.path);
        return;
    };
    let same_dir = |meta: &fs::Metadata| meta.is_dir() && file_id(meta) == dir.id;
    let last = guards::told_by(&dir.path, &lock);
    // Asked again, here and before each entry: a build may have made a keypair since the scan
    let listed = guards::keypairs_in(&dir.path).and_then(|keypairs| {
        let stays = guards::with_tags(&dir.path, keypairs);
        Ok((entries_beside(&dir.path, &last, &stays)?, stays))
    });
    let (entries, stays) = match listed {
        Ok(listed) => listed,
        Err(e) => {
            outcome.fail(&dir.path, e);
            return;
        }
    };
    let mut failed = None;
    // Each entry can take minutes: the folder can be another by the next, or in use
    let go_on = |outcome: &mut Outcome| {
        unused(dir, uses, outcome) && recheck(&dir.path, start, same_dir, outcome)
    };
    let (mut done, mut begun) = (true, false);
    for path in &entries {
        if !go_on(outcome) {
            done = false;
            break;
        }
        if !guards::keypairs_in(path).is_ok_and(|new| new.is_empty()) {
            outcome.skip(&dir.path);
            done = false;
            break;
        }
        begun = true;
        if let Err(e) = remove_entry(path, dir, start, uses) {
            failed.get_or_insert(format!("{}: {e}", path.display()));
        }
    }
    // Cargo's files go only from a folder they still tell, with nothing else left in it
    if done && failed.is_none() {
        done = go_on(outcome);
        let told = || guards::cargo_made(&dir.path) == CargoMade::Whole(lock.clone());
        let left = || entries_beside(&dir.path, &last, &stays);
        if done && !(told() && left().is_ok_and(|left| left.is_empty())) {
            outcome.skip(&dir.path);
            done = false;
        }
        if done {
            let tag = guards::tag_text(&dir.path);
            let holds = |path: &Path| stays.iter().any(|stay| stay.starts_with(path));
            failed = last
                .iter()
                .chain([&dir.path])
                .filter(|path| !holds(path))
                .map(|path| remove_empty(path).map_err(|e| format!("{}: {e}", path.display())))
                .find_map(Result::err);
            // A folder that is still there: a later build in it is to be told
            if let (Some(_), Ok(tag)) = (&failed, tag)
                && fs::symlink_metadata(&dir.path).is_ok_and(|meta| same_dir(&meta))
            {
                guards::put_tag(&dir.path, &tag);
            }
        }
    }
    let whole = done && failed.is_none();
    let left = if whole {
        0
    } else if !begun || fs::symlink_metadata(&dir.path).is_err() {
        // Nothing went, or someone moved the folder or removed it: that is not mclean's to count
        dir.size
    } else {
        let staying = guards::staying(&dir.path, &stays);
        left_behind(&dir.path, dir.id, dir.size, &dir.linked).saturating_sub(staying)
    };
    let freed = dir.size.saturating_sub(left);
    let tally = outcome.tally(dir.kind);
    tally.count += u32::from(whole);
    tally.bytes += freed;
    if let Some(e) = failed {
        outcome.fail(&dir.path, e);
    } else if !whole && freed > 0 {
        out!("  partly removed: {} went", format_size(freed));
    }
}

// What a folder holds but the paths in last and those that stay, whose folders are looked into
fn entries_beside(folder: &Path, last: &[PathBuf], stays: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        if !last.contains(&path) && !stays.iter().any(|stay| stay.starts_with(&path)) {
            found.push(path);
        } else if entry.file_type()?.is_dir() {
            found.extend(entries_beside(&path, last, stays)?);
        }
    }
    found.sort();
    Ok(found)
}

// Removes a file, a link or a folder with all in it, never what a link points to. One that is gone
// already is no error. It is in the build folder dir, which must be the planned one, reached
// through real folders, right before each removal: a link put there would lead out of it. An
// entry that could not be removed at once is tried again only if no program uses the folder by now
// and, in one told by Cargo's files, no keypair came into the entry.
fn remove_entry(
    path: &Path,
    dir: &BuildDir,
    start: &Path,
    uses: &guards::Uses,
) -> Result<(), String> {
    let id = |path: &Path| fs::symlink_metadata(path).ok().map(|meta| file_id(&meta));
    let found = match fs::symlink_metadata(path) {
        Ok(meta) => file_id(&meta),
        Err(e) if gone(&e) => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let reached = || id(&dir.path) == Some(dir.id) && real_parents(path, start);
    if !reached() {
        return Err("a folder above it changed".to_string());
    }
    let removed = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path).or_else(|e| {
            // That removal can take minutes, and the path may name something else by now; or a
            // build started that writes to it, which can be why it failed
            let quiet = matches!(uses.of(dir.kind, &dir.path, uses.recent), Ok(None))
                && (!dir.told || guards::keypairs_in(path).is_ok_and(|new| new.is_empty()));
            if quiet && id(path) == Some(found) && reached() {
                force_remove_dir(path).map_err(|e| e.to_string())
            } else {
                Err(e.to_string())
            }
        }),
        Ok(_) => fs::remove_file(path).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    match removed {
        Err(e) if fs::symlink_metadata(path).is_ok() => Err(e),
        _ => Ok(()),
    }
}

// Removes a file, or a folder if nothing is in it
fn remove_empty(path: &Path) -> io::Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir(path),
        Ok(_) => fs::remove_file(path),
        Err(e) => Err(e),
    };
    match removed {
        Err(e) if gone(&e) => Ok(()),
        removed => removed,
    }
}

// Removes what a target holds beside its keypairs
fn remove_beside_keypairs(
    dir: &BuildDir,
    start: &Path,
    uses: &guards::Uses,
    contents: &guards::Contents,
    outcome: &mut Outcome,
) {
    let mut failed = None;
    for path in &contents.going {
        if let Err(e) = remove_entry(path, dir, start, uses) {
            failed.get_or_insert(format!("{}: {e}", path.display()));
        }
    }
    let left = if failed.is_some() {
        left_behind(&dir.path, dir.id, dir.size, &dir.linked)
            .saturating_sub(contents.staying(&dir.path))
    } else {
        0
    };
    let tally = outcome.tally(dir.kind);
    tally.bytes += dir.size.saturating_sub(left);
    match failed {
        None => tally.count += 1,
        Some(e) => outcome.fail(&dir.path, e),
    }
}

// After a failed removal: what is left of the folder at path (device and inode id, size bytes when
// planned, with those of the linked files), counted as the scan counted it. A path that is gone left
// nothing; anything that cannot be checked claims nothing went.
fn left_behind(path: &Path, id: (u64, u64), size: u64, linked: &HashSet<(u64, u64)>) -> u64 {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && file_id(&meta) == id => meta,
        Err(e) if gone(&e) => return 0,
        _ => return size,
    };
    let mut warnings = 0;
    tree_bytes(path, &meta, linked, &mut warnings).unwrap_or(size)
}

// A folder's allocated bytes with everything in it, meta its lstat: a hard-linked file counts only
// if all its links are inside or it is in linked. None if another volume is mounted inside it.
fn tree_bytes(
    path: &Path,
    meta: &fs::Metadata,
    linked: &HashSet<(u64, u64)>,
    warnings: &mut u32,
) -> Option<u64> {
    let mut shared = SharedInodes::new();
    let contents = dir_size(path, meta.dev(), Owner::Dir(0), &mut shared, warnings)?;
    let shared: u64 = shared
        .iter()
        .filter(|(id, file)| file.links_seen >= file.links || linked.contains(id))
        .map(|(_, file)| file.bytes)
        .sum();
    Some(disk_bytes(meta) + contents + shared)
}

// Removes one file of a folder that stays and counts it in tally. Whether it went.
fn remove_planned(
    file: &PlannedFile,
    start: &Path,
    outcome: &mut Outcome,
    tally: fn(&mut Outcome) -> &mut Tally,
) -> bool {
    // Still the same regular file, and not written to since the scan
    let unchanged = |meta: &fs::Metadata| {
        meta.is_file() && file_id(meta) == file.id && mtime(meta) == file.mtime
    };
    if !recheck(&file.path, start, unchanged, outcome) {
        return false;
    }
    match fs::remove_file(&file.path) {
        Ok(()) => {
            let tally = tally(outcome);
            tally.count += 1;
            tally.bytes += file.size;
            return true;
        }
        Err(e) if gone(&e) => outcome.skip(&file.path),
        Err(e) => outcome.fail(&file.path, e),
    }
    false
}

// The path no longer exists, or a parent directory on it was replaced by a file
fn gone(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

// Right before a removal: whether path still is what the scan saw (want), reached through real
// directories. Something that changed or is gone is skipped; any other error is a failure.
fn recheck(
    path: &Path,
    start: &Path,
    want: impl Fn(&fs::Metadata) -> bool,
    outcome: &mut Outcome,
) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) if want(&meta) && real_parents(path, start) => true,
        Err(e) if !gone(&e) => {
            outcome.fail(path, e);
            false
        }
        _ => {
            outcome.skip(path);
            false
        }
    }
}

// Every directory between start and path is still a real one. lstat resolves the parents, so a
// parent moved away and replaced by a symlink to it would still show the planned inode.
fn real_parents(path: &Path, start: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .take_while(|dir| *dir != start)
        .all(|dir| fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()))
}

// Goes on past what it cannot remove, where remove_dir_all stops at the first error. The absolute
// path keeps it from finding a stray rm earlier on PATH.
fn force_remove_dir(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new("/bin/rm").arg("-rf").arg(dir).output()?;

    if !output.status.success() {
        return Err(format!(
            "rm command failed: {}",
            first_line(&String::from_utf8_lossy(&output.stderr))
        )
        .into());
    }

    Ok(())
}

// The first line of text and how many more there were: rm can fail on every file of a large tree
fn first_line(text: &str) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("no message").to_string();
    match lines.count() {
        0 => first,
        rest => format!("{first} (and {rest} more lines)"),
    }
}

// docker system prune -a -f, then docker builder prune -a -f; never --volumes. Both name the
// context checked as local before the prompt, so a `docker context use` meanwhile changes
// nothing. The builder is named too: without --builder, `docker builder` takes it from
// $BUILDX_BUILDER, which may name the team's shared cloud builder, and only then from the
// current context. `docker buildx use` does not change this default.
fn prune_args(context: &str) -> [Vec<&str>; 2] {
    [
        vec!["--context", context, "system", "prune", "-a", "-f"],
        vec![
            "--context",
            context,
            "builder",
            "prune",
            "-a",
            "-f",
            "--builder",
            context,
        ],
    ]
}

// Runs both prunes and reports the size each one reclaimed, adding up the sizes it can read; a
// failure is a warning and adds nothing
fn prune_docker(context: &str, outcome: &mut Outcome) {
    for args in prune_args(context) {
        out!("Running: docker {}", args.join(" "));
        match run("docker", &args, PRUNE_LIMIT) {
            Ok(output) => {
                let total = docker_total(&output);
                out!("Docker reclaimed: {}", total.unwrap_or("unknown"));
                match total.and_then(docker_bytes) {
                    Some(bytes) => {
                        outcome.docker_reclaimed = outcome.docker_reclaimed.saturating_add(bytes);
                    }
                    None => outcome.docker_unreadable = true,
                }
            }
            Err(e) => warn(&mut outcome.warnings, &e),
        }
    }
}

// The size on the Total line a prune ends with: "Total reclaimed space: 1.2GB" (system prune)
// or "Total: 1.2GB" (builder prune)
fn docker_total(output: &str) -> Option<&str> {
    let line = output.lines().rfind(|line| line.starts_with("Total"))?;
    line.split_once(':').map(|(_, size)| size.trim())
}

// The bytes in a size as Docker prints it: decimal units ("1.2GB" is 1.2e9 bytes, "2.1kB" 2100),
// binary ones read too. None for anything else, a size below zero, or one beyond u64.
fn docker_bytes(size: &str) -> Option<u64> {
    let size = size.trim();
    let number_end = size
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(size.len());
    let (number, unit) = size.split_at(number_end);
    let unit: f64 = match unit.trim_start() {
        "B" => 1.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "PB" => 1e15,
        "EB" => 1e18,
        "KiB" => 1024.0,
        "MiB" => 1_048_576.0,
        "GiB" => 1_073_741_824.0,
        "TiB" => 1_099_511_627_776.0,
        _ => return None,
    };
    let bytes = (number.parse::<f64>().ok()? * unit).round();
    // 2^64: u64::MAX as f64 rounds up to it
    (bytes.is_finite() && (0.0..18_446_744_073_709_551_616.0).contains(&bytes))
        .then_some(bytes as u64)
}

// macOS: deleted files stay allocated while a local snapshot holds them, and thinning gives that
// space back. Whether tmutil did it.
fn thin_snapshots(outcome: &mut Outcome) -> bool {
    out!(
        "Running: tmutil {} (can take a minute or two)",
        THIN_ARGS.join(" ")
    );
    match run("tmutil", &THIN_ARGS, THIN_LIMIT) {
        Ok(output) => {
            print_indented(&output);
            true
        }
        Err(e) => {
            warn(&mut outcome.warnings, &e);
            false
        }
    }
}

// macOS, after thinning: lists the local snapshots left, and returns them if that worked
fn snapshots_left(outcome: &mut Outcome) -> Option<Vec<String>> {
    match list_snapshots(&probe) {
        Ok(left) if left.is_empty() => {
            out!("Local snapshots left: none");
            Some(left)
        }
        Ok(left) => {
            out!("Local snapshots left: {}", left.len());
            for name in &left {
                out!("  {name}");
            }
            Some(left)
        }
        Err(e) => {
            warn(&mut outcome.warnings, &e);
            None
        }
    }
}

// The names tmutil listlocalsnapshots prints below its "Snapshots for disk /:" header
fn snapshot_names(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.ends_with(':'))
        .map(String::from)
        .collect()
}

// A dataless reference snapshot holds no file data, and thinning skips it
fn snapshots_holding_files(names: &[String]) -> usize {
    names
        .iter()
        .filter(|name| !name.ends_with("(dataless)"))
        .count()
}

// A later mclean run cannot do this: with nothing left to remove, it does not thin
fn print_thin_hint(names: &[String]) {
    let holding = snapshots_holding_files(names);
    if holding > 0 {
        out!(
            "{holding} local snapshot(s) of / may still hold deleted files. To free that space run: tmutil {} (may delete all of them)",
            THIN_ARGS.join(" ")
        );
    }
}

// Bytes available on the start directory's volume: df's Available column (KiB). df runs in the
// start directory, which is this process's current directory.
fn free_space() -> Result<u64, String> {
    free_space_at(Path::new("."))
}

// Bytes available on the volume of path
fn free_space_at(path: &Path) -> Result<u64, String> {
    let output = run("df", &["-kP", &path.to_string_lossy()], PROBE_LIMIT)?;
    parse_df_available(&output).ok_or_else(|| format!("unexpected df output: {}", output.trim()))
}

// Whether two folders are on one volume; one that cannot be read counts as on it
fn same_volume(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => true,
    }
}

// The Available column of df -kP, in bytes. It is the field before Capacity ("80%"): the device
// name and the mount point may contain spaces, so neither end of the line can be counted from.
fn parse_df_available(output: &str) -> Option<u64> {
    let line = output.lines().rfind(|line| !line.trim().is_empty())?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    for (i, field) in fields.iter().enumerate().skip(1) {
        if let Some(percent) = field.strip_suffix('%')
            && percent.parse::<u64>().is_ok()
        {
            return fields[i - 1].parse::<u64>().ok()?.checked_mul(1024);
        }
    }
    None
}

impl Wait {
    // The wait after the prunes, or why there is none: Err(Some(line)) when a local snapshot keeps
    // the space Docker frees, Err(None) when Docker freed too little to tell from other programs'
    // writes, or the base is missing (no Docker step, not the startup volume, or df failed).
    // thinned: thinning ran; holding: the preview listed a local snapshot holding files.
    fn new(
        base: Option<u64>,
        outcome: &Outcome,
        thinning: bool,
        holding: bool,
    ) -> Result<Wait, Option<String>> {
        let (reclaimed, unreadable) = (outcome.docker_reclaimed, outcome.docker_unreadable);
        if reclaimed < DOCKER_NOISE && !unreadable {
            return Err(None);
        }
        // Docker's space comes back only where the snapshot did not have it yet
        if holding && !thinning {
            return Err(Some(format!(
                "{}; not waited for: local snapshots of / hold Docker's older data until they are thinned",
                reclaimed_text(reclaimed, unreadable)
            )));
        }
        let base = base.ok_or(None)?;
        // Without a snapshot holding files the removed files' space was free before the base
        let held = thinning && holding;
        Ok(Wait {
            base,
            reclaimed,
            unreadable,
            thinning,
            thinned: if held { outcome.startup_bytes() } else { 0 },
            floor: if held { DOCKER_MIN } else { Duration::ZERO },
        })
    }

    // Docker's count, if every prune printed one that could be read
    fn docker(&self) -> Option<u64> {
        (!self.unreadable).then_some(self.reclaimed)
    }

    // Docker's share of a rise in free space: what is left once thinning's is taken off
    fn share(&self, free: u64) -> u64 {
        free.saturating_sub(self.base).saturating_sub(self.thinned)
    }

    // Whether the wait ends with this sample, and how. samples holds (time since the prunes ended,
    // free bytes), oldest first.
    fn decide(&self, samples: &[(Duration, u64)]) -> Option<WaitEnd> {
        let &(time, free) = samples.last()?;
        let rise = u128::from(free.saturating_sub(self.base));
        if let Some(docker) = self.docker() {
            let expected = u128::from(docker) + u128::from(self.thinned);
            if rise * 10 >= expected * 9 && time >= self.floor {
                return Some(WaitEnd::Reached);
            }
        }
        // A fall counts as flat
        let flat = samples.len() >= DOCKER_SETTLE && recent_rise(samples) <= DOCKER_NOISE;
        let share = u128::from(self.share(free));
        let half = match self.docker() {
            Some(docker) => share * 2 >= u128::from(docker),
            None => share > u128::from(DOCKER_NOISE),
        };
        if flat && (time >= DOCKER_QUIET || (time >= DOCKER_MIN && half)) {
            return Some(WaitEnd::Settled);
        }
        (time >= DOCKER_WAIT).then_some(WaitEnd::Limit)
    }

    // Whether to say that Docker's space may still come: its share is under half of its count and
    // well short of it, or the limit stopped the wait while free space was still rising
    fn hint(&self, samples: &[(Duration, u64)], end: WaitEnd) -> bool {
        let Some(&(_, free)) = samples.last() else {
            return false;
        };
        let share = self.share(free);
        let short = self.docker().is_some_and(|docker| {
            u128::from(share) * 2 < u128::from(docker) && docker - share > DOCKER_NOISE
        });
        short || (end == WaitEnd::Limit && recent_rise(samples) > DOCKER_NOISE)
    }

    // What Docker reclaimed and what free space did by the last sample
    fn rise_line(&self, (time, free): (Duration, u64)) -> String {
        let change = if free >= self.base {
            format!("rose {}", format_size(free - self.base))
        } else {
            format!("fell {}", format_size(self.base - free))
        };
        let thinning = if self.thinning { "with thinning, " } else { "" };
        format!(
            "{}; {thinning}free space {change}, measured {} s after the prunes",
            reclaimed_text(self.reclaimed, self.unreadable),
            time.as_secs()
        )
    }
}

// How much free space rose over the last DOCKER_SETTLE samples (fewer if there are not as many)
fn recent_rise(samples: &[(Duration, u64)]) -> u64 {
    let recent = &samples[samples.len().saturating_sub(DOCKER_SETTLE)..];
    match (recent.first(), recent.last()) {
        (Some(&(_, first)), Some(&(_, last))) => last.saturating_sub(first),
        _ => 0,
    }
}

// What Docker's prunes reclaimed by their own count
fn reclaimed_text(reclaimed: u64, unreadable: bool) -> String {
    let size = format_size(reclaimed);
    match (unreadable, reclaimed) {
        (false, _) => format!("Docker's prunes reclaimed {size} by Docker's count"),
        (true, 0) => "Docker's prunes reclaimed an amount mclean could not read".to_string(),
        (true, _) => format!(
            "Docker's prunes reclaimed {size} by Docker's count, plus an amount mclean could not read"
        ),
    }
}

// Samples free space until the wait ends. measure gives the time since the prunes ended and the
// free bytes; pause(due) sleeps until that time since the prunes. Samples are due DOCKER_POLL
// apart from the first, so the time df takes does not stretch the wait. A df error ends it.
fn wait_for_docker(
    wait: &Wait,
    mut measure: impl FnMut() -> Result<(Duration, u64), String>,
    mut pause: impl FnMut(Duration),
) -> Result<(WaitEnd, Vec<(Duration, u64)>), String> {
    let mut samples: Vec<(Duration, u64)> = Vec::new();
    loop {
        samples.push(measure()?);
        if let Some(end) = wait.decide(&samples) {
            return Ok((end, samples));
        }
        let first = samples[0].0;
        let count = u32::try_from(samples.len()).unwrap_or(u32::MAX);
        pause(first.saturating_add(DOCKER_POLL.saturating_mul(count)));
    }
}

// Waits for Docker's space with df, counting from pruned, and reports what arrived
fn wait_and_report(wait: &Wait, pruned: Instant) {
    let passed = pruned.elapsed();
    if passed < DOCKER_WAIT {
        let left = DOCKER_WAIT - passed;
        let seconds = left.as_secs() + u64::from(left.subsec_nanos() > 0);
        out!("Waiting up to {seconds} s for Docker to return the space to macOS...");
    }
    let measure = || free_space().map(|free| (pruned.elapsed(), free));
    let pause =
        |due: Duration| thread::sleep((pruned + due).saturating_duration_since(Instant::now()));
    match wait_for_docker(wait, measure, pause) {
        Ok((end, samples)) => {
            if let Some(&last) = samples.last() {
                out!("{}", wait.rise_line(last));
            }
            if wait.hint(&samples, end) {
                out!("{DOCKER_HINT}");
            }
        }
        Err(e) => err!("Warning: cannot measure free space while waiting for Docker: {e}"),
    }
}

// What the removals did, printed as soon as they end
fn print_removals(outcome: &Outcome, plan: &Plan, caches: &caches::CachePlan) {
    out!("");
    out!("=== Cleanup Statistics ===");
    // With --fast, "0 (0 B)" would read as none found
    match plan.modules {
        Modules::Remove => out!("Node.js modules removed: {}", outcome.node_modules),
        Modules::Keep => out!("Node.js modules removed: none (--fast keeps them)"),
    }
    out!("Rust target directories removed: {}", outcome.target_dirs);
    out!("Next.js .next directories removed: {}", outcome.next_dirs);
    out!("Old files in log folders removed: {}", outcome.old_logs);
    out!("o1js prover key files removed: {}", outcome.keys);
    // Only when the caches were looked at: "0 (0 B)" would read as none found
    if caches.home.is_some() && !caches.caches.is_empty() {
        out!("Home caches cleaned: {}", outcome.caches);
    }
    if outcome.in_use > 0 {
        out!("Left alone because a program used them: {}", outcome.in_use);
    }
    out!(
        "Total removed (files): {}",
        format_size(outcome.removed_bytes())
    );
    if outcome.skipped > 0 {
        out!("Skipped (changed since the scan): {}", outcome.skipped);
    }
    if !outcome.failures.is_empty() {
        out!("Failed to remove: {}", outcome.failures.len());
        for failure in &outcome.failures {
            out!("  {failure}");
        }
    }
}

// The last word on the run, once every step has ended
fn print_status(outcome: &Outcome) {
    if !outcome.failures.is_empty() {
        out!("Cleanup completed with failures (listed above).");
    } else if outcome.warnings > 0 || outcome.skipped > 0 {
        out!("Cleanup completed with warnings (see above).");
    } else {
        out!("Cleanup completed successfully!");
    }
    if outcome.warnings > 0 {
        out!("Warnings: {} (see above)", outcome.warnings);
    }
}

fn print_free_space(label: &str, before: Result<u64, String>, after: Result<u64, String>) {
    match (before, after) {
        (Ok(before), Ok(after)) => {
            let change = if after >= before { "gained" } else { "lost" };
            out!(
                "{label}: {} before, {} after ({change} {})",
                format_size(before),
                format_size(after),
                format_size(after.abs_diff(before))
            );
        }
        (Err(e), _) | (_, Err(e)) => err!("Warning: cannot measure free space: {e}"),
    }
}

// path with the home folder as ~
fn tilde(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

// Binary units: 1536 bytes is "1.50 KiB"
fn format_size(bytes: u64) -> String {
    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    let size = bytes as f64;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.2} KiB", size / KIB as f64)
    } else if bytes < GIB {
        format!("{:.2} MiB", size / MIB as f64)
    } else {
        format!("{:.2} GiB", size / GIB as f64)
    }
}

fn print_indented(text: &str) {
    for line in text.lines() {
        out!("  {line}");
    }
}

// Text as the terminal should get it: control characters and the direction marks that can reorder
// a line are escaped, so a directory name cannot clear the screen or draw a fake plan. A tab cannot
// draw anything, and docker and tmutil output may hold one.
thread_local! {
    // The lines held() holds back, and whether each goes to stderr
    static HELD: RefCell<Option<Vec<(bool, String)>>> = const { RefCell::new(None) };
}

// Writes a line for out! and err!, or keeps it for held()
fn emit(to_stderr: bool, text: fmt::Arguments<'_>) {
    let line = printable(text);
    let line = HELD.with_borrow_mut(|held| match held {
        Some(lines) => {
            lines.push((to_stderr, line));
            None
        }
        None => Some(line),
    });
    if let Some(line) = line {
        write_line(to_stderr, &line);
    }
}

fn write_line(to_stderr: bool, line: &str) {
    if to_stderr {
        let _ = writeln!(io::stderr(), "{line}");
    } else {
        let _ = writeln!(io::stdout(), "{line}");
    }
}

// Runs f with what it prints held back, then prints that: a stream nobody reads must not make f
// wait between steps that have to follow each other closely
fn held<T>(f: impl FnOnce() -> T) -> T {
    HELD.set(Some(Vec::new()));
    let result = f();
    for (to_stderr, line) in HELD.take().unwrap_or_default() {
        write_line(to_stderr, &line);
    }
    result
}

fn printable(text: fmt::Arguments<'_>) -> String {
    let mut shown = String::new();
    for c in text.to_string().chars() {
        let bidi = matches!(
            c,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        );
        if bidi || (c.is_control() && c != '\t') {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    shown
}

// Prints a warning and counts it
fn warn(count: &mut u32, message: &str) {
    err!("Warning: {message}");
    *count += 1;
}

fn warn_other_volume(path: &Path, warnings: &mut u32) {
    let message = format!(
        "skipping {}: another volume is mounted there",
        path.display()
    );
    warn(warnings, &message);
}

// Runs a command with stdin closed and returns what it printed; the error names the command and
// says why it failed. A command still running at the limit is stopped: a hung docker must not
// block the cleanup.
fn run(program: &str, args: &[&str], limit: Duration) -> Result<String, String> {
    run_command(Command::new(program), program, args, limit)
}

// run, for a Command that names program and may say more, such as where it runs
fn run_command(
    started: Command,
    program: &str,
    args: &[&str],
    limit: Duration,
) -> Result<String, String> {
    run_output(started, program, args, limit).map(|(stdout, _)| stdout)
}

// run_command, with what the command printed on stderr as well
fn run_output(
    mut started: Command,
    program: &str,
    args: &[&str],
    limit: Duration,
) -> Result<(String, String), String> {
    let command = format!("{program} {}", args.join(" "));
    let spawned = started
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(format!("{program} not found")),
        Err(e) => return Err(format!("{command}: {e}")),
    };
    // On threads: a full pipe would block the command, and a child of its own that keeps a pipe
    // open must not block mclean
    let stdout = read_in_background(child.stdout.take());
    let stderr = read_in_background(child.stderr.take());
    let status = match wait_within(&mut child, limit) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let seconds = limit.as_secs();
            return Err(format!("{command}: no answer after {seconds} s, stopped"));
        }
        Err(e) => return Err(format!("{command}: {e}")),
    };
    let deadline = Instant::now() + GRACE;
    let collect = |pipe: mpsc::Receiver<Vec<u8>>| {
        let mut bytes = Vec::new();
        while let Ok(chunk) = pipe.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            bytes.extend(chunk);
        }
        bytes
    };
    let (stdout, stderr) = (collect(stdout), collect(stderr));
    if status.success() {
        Ok((
            String::from_utf8_lossy(&stdout).into_owned(),
            String::from_utf8_lossy(&stderr).into_owned(),
        ))
    } else {
        let stderr = String::from_utf8_lossy(&stderr);
        Err(format!("{command} failed ({status}): {}", stderr.trim()))
    }
}

// What a pipe holds, chunk by chunk as it comes, until it closes
fn read_in_background(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            return;
        };
        let mut chunk = [0; 8192];
        while let Ok(read @ 1..) = pipe.read(&mut chunk) {
            if sender.send(chunk[..read].to_vec()).is_err() {
                return;
            }
        }
    });
    receiver
}

// The exit status, or None if child was still running at the limit and was killed. It never waits
// without a bound: a process stuck in a kernel call outlives SIGKILL.
fn wait_within(child: &mut Child, limit: Duration) -> io::Result<Option<ExitStatus>> {
    const POLL: Duration = Duration::from_millis(50);
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        thread::sleep(POLL);
    }
    let _ = child.kill();
    let deadline = Instant::now() + GRACE;
    while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
        thread::sleep(POLL);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs::File;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    pub(crate) const DAY: Duration = Duration::from_hours(24);
    const SECOND: Duration = Duration::from_secs(1);

    // A folder in no project, and in none with programs' data
    const OURS: Place = Place {
        in_project: false,
        goes: Goes::All,
        builds: Builds::Below,
    };

    // A fixed cut-off in whole seconds (14 Nov 2023), so mtimes compare exactly on any filesystem
    pub(crate) fn cutoff() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    // A fresh directory under the system temp dir, unique to this process and test
    pub(crate) fn scratch(test: &str) -> PathBuf {
        let name = format!("mclean-test-{}-{test}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        // A failed test with this pid may have left a tree that resists removal
        if fs::remove_dir_all(&dir).is_err() && fs::symlink_metadata(&dir).is_ok() {
            #[cfg(target_os = "macos")]
            let _ = Command::new("/usr/bin/chflags")
                .args(["-R", "nouchg"])
                .arg(&dir)
                .status();
            caches::make_writable(&dir);
            let _ = fs::remove_dir_all(&dir);
        }
        assert!(
            fs::symlink_metadata(&dir).is_err(),
            "{} stays",
            dir.display()
        );
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // Sets the last-modified time of path
    fn touch(path: &Path, mtime: SystemTime) {
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(mtime).unwrap();
    }

    // Writes len bytes to path, creating its parents, last modified at mtime
    pub(crate) fn put(path: &Path, len: usize, mtime: SystemTime) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "x".repeat(len)).unwrap();
        touch(path, mtime);
    }

    // A symlink at `at` that points to `target`
    pub(crate) fn link(target: &Path, at: &Path) {
        symlink(target, at).unwrap();
    }

    pub(crate) fn chmod(path: &Path, mode: u32) {
        let permissions = fs::Permissions::from_mode(mode);
        fs::set_permissions(path, permissions).unwrap();
    }

    // Every path below root, sorted, to compare a tree before and after
    pub(crate) fn listing(root: &Path) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    dirs.push(entry.path());
                }
                paths.push(entry.path());
            }
        }
        paths.sort();
        paths
    }

    fn scan(root: &Path) -> Plan {
        plan_cleanup(root, cutoff(), Modules::Remove, Avoid::default())
    }

    // The scan of a --fast run
    fn scan_fast(root: &Path) -> Plan {
        plan_cleanup(root, cutoff(), Modules::Keep, Avoid::default())
    }

    // Allocated bytes of path and everything below it, counted the way du does (these trees have
    // no hard links unless a test makes them)
    pub(crate) fn du(path: &Path) -> u64 {
        let meta = fs::symlink_metadata(path).unwrap();
        let mut bytes = meta.blocks() * 512;
        if meta.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                bytes += du(&entry.unwrap().path());
            }
        }
        bytes
    }

    fn counts(tally: &Tally) -> (u32, u64) {
        (tally.count, tally.bytes)
    }

    fn parse(args: &[&str]) -> Result<Mode, String> {
        parse_args(args.iter().map(OsString::from))
    }

    struct Broken;

    impl io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("unplugged"))
        }
    }

    #[test]
    fn flags_parse_and_anything_else_is_refused() {
        let (all, fast) = (Modules::Remove, Modules::Keep);
        assert_eq!(parse(&[]), Ok(Mode::Clean(Confirm::Ask, all)));
        assert_eq!(parse(&["-n"]), Ok(Mode::Clean(Confirm::DryRun, all)));
        assert_eq!(parse(&["--dry-run"]), Ok(Mode::Clean(Confirm::DryRun, all)));
        assert_eq!(parse(&["-y"]), Ok(Mode::Clean(Confirm::Yes, all)));
        assert_eq!(parse(&["--yes"]), Ok(Mode::Clean(Confirm::Yes, all)));
        // --dry-run wins over --yes; --help and --version win over both
        assert_eq!(
            parse(&["--yes", "-n"]),
            Ok(Mode::Clean(Confirm::DryRun, all))
        );
        assert_eq!(
            parse(&["-y", "-n", "-y"]),
            Ok(Mode::Clean(Confirm::DryRun, all))
        );
        assert_eq!(parse(&["-h"]), Ok(Mode::Help));
        assert_eq!(parse(&["--yes", "--help"]), Ok(Mode::Help));
        assert_eq!(parse(&["-V"]), Ok(Mode::Version));
        assert_eq!(parse(&["--version", "-n"]), Ok(Mode::Version));
        // --fast goes with each of them, in any order, as often as given
        assert_eq!(parse(&["--fast"]), Ok(Mode::Clean(Confirm::Ask, fast)));
        assert_eq!(
            parse(&["--fast", "-n"]),
            Ok(Mode::Clean(Confirm::DryRun, fast))
        );
        assert_eq!(
            parse(&["-y", "--fast"]),
            Ok(Mode::Clean(Confirm::Yes, fast))
        );
        let repeated = ["--fast", "--yes", "--dry-run", "--fast"];
        assert_eq!(parse(&repeated), Ok(Mode::Clean(Confirm::DryRun, fast)));
        assert_eq!(parse(&["--fast", "--help"]), Ok(Mode::Help));
        assert_eq!(parse(&["-V", "--fast"]), Ok(Mode::Version));
        // info only reports: --all goes with it, a cleanup's flags do not; --help and --version win
        let info = |scope| -> Result<Mode, String> { Ok(Mode::Info(scope)) };
        assert_eq!(parse(&["info"]), info(Scope::Default));
        assert_eq!(parse(&["info", "info"]), info(Scope::Default));
        assert_eq!(parse(&["--all", "info"]), info(Scope::All));
        assert_eq!(parse(&["info", "--all", "--all"]), info(Scope::All));
        assert_eq!(parse(&["-h", "--all"]), Ok(Mode::Help));
        assert_eq!(parse(&["--help", "info", "-n"]), Ok(Mode::Help));
        assert_eq!(parse(&["-h", "info"]), Ok(Mode::Help));
        assert_eq!(parse(&["info", "-V"]), Ok(Mode::Version));
        assert_eq!(parse(&["info", "-n", "-V"]), Ok(Mode::Version));
        let misused: [&[&str]; 7] = [
            &["--all"],
            &["--all", "--all"],
            &["info", "-n"],
            &["info", "--dry-run"],
            &["-y", "info"],
            &["info", "--yes"],
            &["info", "--fast"],
        ];
        for args in misused {
            assert!(parse(args).is_err(), "{args:?} was accepted");
        }
        let refused = [
            "--dryrun",
            "--dry-run=1",
            "-ny",
            "-Y",
            "--Yes",
            "yes",
            ".",
            "/tmp",
            "--",
            "-",
            "",
            // -f means force in rm and git clean
            "-f",
            "-F",
            "--fast=1",
            "--Fast",
            "-fast",
            "fast",
            "-nf",
            "INFO",
            "Info",
            "info=1",
            "--info",
        ];
        for bad in refused {
            let calls: [&[&str]; 4] = [
                &[bad],
                &["--dry-run", bad],
                &["--help", bad],
                &["--fast", bad],
            ];
            for args in calls {
                assert!(parse(args).is_err(), "{args:?} was accepted");
            }
        }
    }

    #[test]
    fn a_non_utf8_argument_is_refused() {
        for arg in [&b"--dry-run\xff"[..], b"--fast\xff"] {
            assert!(parse_args([OsString::from_vec(arg.to_vec())]).is_err());
        }
    }

    #[test]
    fn only_y_or_yes_proceeds() {
        let yes = ["y", "Y", "yes", "YES", "Yes", " y ", "yes\n", "\tY\r\n"];
        for answer in yes {
            assert!(is_yes(answer), "{answer:?}");
        }
        let no = ["", "\n", "n", "no", "N", "ye", "yess", "y y", "ok", "1"];
        for answer in no {
            assert!(!is_yes(answer), "{answer:?}");
        }
    }

    #[test]
    fn the_prompt_reads_one_line_and_eof_or_an_error_aborts() {
        assert!(confirm_proceed(&mut "yes\n".as_bytes()));
        assert!(confirm_proceed(&mut "Y".as_bytes()));
        assert!(!confirm_proceed(&mut "\n".as_bytes()));
        assert!(!confirm_proceed(&mut "".as_bytes()));
        assert!(!confirm_proceed(&mut "no\nyes\n".as_bytes()));
        assert!(!confirm_proceed(&mut b"\xff\n".as_slice()));
        assert!(!confirm_proceed(&mut io::BufReader::new(Broken)));
    }

    #[test]
    fn the_scan_plans_build_dirs_and_old_logs_and_removes_nothing() {
        let root = scratch("scan");
        let outside = scratch("scan-outside");
        let (old, now) = (cutoff() - DAY, SystemTime::now());
        let files = [
            ("web/package.json", 2, now),
            ("web/node_modules/a/index.js", 100, now),
            ("web/node_modules/a/package.json", 2, now),
            ("web/node_modules/a/node_modules/b.js", 50, now),
            ("web/.next/cache/page", 10, now),
            ("web/target/x", 1, now),
            ("app/Cargo.toml", 2, now),
            ("app/target/debug/app", 1000, now),
            ("app/node_modules/x.js", 1, now),
            ("app/.next/x", 1, now),
            ("bare/node_modules/x.js", 1, now),
            ("bare/.next/x", 1, now),
            ("bare/target/x", 1, now),
            ("repo/.git/sub/package.json", 1, now),
            ("repo/.git/sub/node_modules/x.js", 1, now),
            ("linked/package.json", 1, now),
            ("svc/logs/devnet/agent/agent.2023-01-01", 300, old),
            ("svc/logs/devnet/agent/agent.2026-10-31", 300, now),
            ("svc/logs/mainnet/node.2023-01-01", 7, old),
            ("svc/logs/mainnet/notes.txt", 7, old),
        ];
        for (path, len, mtime) in files {
            put(&root.join(path), len, mtime);
        }
        put(&outside.join("package.json"), 1, now);
        put(&outside.join("node_modules/x.js"), 1, now);
        // A linked node_modules next to a package.json, a linked project, and a link out of a
        // planned directory, which sizing must not follow
        let modules = outside.join("node_modules");
        link(&modules, &root.join("linked/node_modules"));
        link(&outside, &root.join("project"));
        link(&modules, &root.join("web/node_modules/a/escape"));
        let before = listing(&root);

        let plan = scan(&root);

        assert_eq!(listing(&root), before, "the scan changed the tree");
        let summary = |d: &BuildDir| (d.kind, d.path.clone(), d.size);
        let dirs: Vec<_> = plan.dirs.iter().map(summary).collect();
        let expected = [
            (
                Kind::Target,
                root.join("app/target"),
                du(&root.join("app/target")),
            ),
            (
                Kind::Next,
                root.join("web/.next"),
                du(&root.join("web/.next")),
            ),
            (
                Kind::NodeModules,
                root.join("web/node_modules"),
                du(&root.join("web/node_modules")),
            ),
        ];
        assert_eq!(dirs, expected);
        let summary = |l: &Folder| (l.path.clone(), l.files.len(), l.size());
        let logs: Vec<_> = plan.logs.iter().map(summary).collect();
        let devnet_old = du(&root.join("svc/logs/devnet/agent/agent.2023-01-01"));
        let mainnet_old = du(&root.join("svc/logs/mainnet/node.2023-01-01"))
            + du(&root.join("svc/logs/mainnet/notes.txt"));
        let expected = [
            (root.join("svc/logs/devnet"), 1, devnet_old),
            (root.join("svc/logs/mainnet"), 2, mainnet_old),
        ];
        assert_eq!(logs, expected);
        assert_eq!(plan.warnings, 0);
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn a_fast_scan_keeps_every_node_modules_the_walk_meets() {
        let root = scratch("fast");
        let outside = scratch("fast-outside");
        let (old, now) = (cutoff() - DAY, SystemTime::now());
        let files = [
            ("web/package.json", 2, now),
            ("web/node_modules/a/index.js", 100, now),
            ("web/.next/cache/page", 10, now),
            // Next.js standalone output: build output, which goes with its .next
            ("web/.next/standalone/node_modules/dep/index.js", 10, now),
            ("app/Cargo.toml", 2, now),
            ("app/target/debug/app", 1000, now),
            // Below a node_modules with no package.json beside it: neither scan goes in
            ("lone/node_modules/native/Cargo.toml", 2, now),
            ("lone/node_modules/native/target/x.o", 10, now),
            ("lone/node_modules/pkg/logs/devnet/old.2023-01-01", 10, old),
            // The log rule goes by age alone, whatever its folders are called
            ("svc/logs/devnet/node_modules/old.2023-01-01", 10, old),
            // Only the exact name is kept, as everywhere else in the walk
            ("case/Node_Modules/crate/Cargo.toml", 2, now),
            ("case/Node_Modules/crate/target/x", 1, now),
            ("near/node_modules.bak/crate/Cargo.toml", 2, now),
            ("near/node_modules.bak/crate/target/x", 1, now),
            ("near/old_node_modules/crate/Cargo.toml", 2, now),
            ("near/old_node_modules/crate/target/x", 1, now),
            // Not directories: a file named node_modules, and below, a link to one
            ("file/package.json", 1, now),
            ("file/node_modules", 1, now),
            ("linked/package.json", 1, now),
        ];
        for (path, len, mtime) in files {
            put(&root.join(path), len, mtime);
        }
        put(&outside.join("node_modules/x.js"), 1, now);
        link(
            &outside.join("node_modules"),
            &root.join("linked/node_modules"),
        );
        // A full scan cannot size this and warns; a fast one never opens it
        let locked = root.join("web/node_modules/locked");
        fs::create_dir(&locked).unwrap();
        chmod(&locked, 0o000);

        let (full, fast) = (scan(&root), scan_fast(&root));
        let readable = fs::read_dir(&locked).is_ok(); // true when the tests run as root

        chmod(&locked, 0o755);
        let under =
            |paths: &[&str]| -> Vec<PathBuf> { paths.iter().map(|p| root.join(p)).collect() };
        let dirs =
            |plan: &Plan| -> Vec<PathBuf> { plan.dirs.iter().map(|d| d.path.clone()).collect() };
        let folders =
            |plan: &Plan| -> Vec<PathBuf> { plan.logs.iter().map(|l| l.path.clone()).collect() };
        let everything = [
            "app/target",
            "case/Node_Modules/crate/target",
            "near/node_modules.bak/crate/target",
            "near/old_node_modules/crate/target",
            "web/.next",
            "web/node_modules",
        ];
        assert_eq!(dirs(&full), under(&everything));
        let kept = [
            "app/target",
            "case/Node_Modules/crate/target",
            "near/node_modules.bak/crate/target",
            "near/old_node_modules/crate/target",
            "web/.next",
        ];
        assert_eq!(dirs(&fast), under(&kept));
        // Sized whole, its standalone node_modules included
        let next = root.join("web/.next");
        let planned = fast.dirs.iter().find(|dir| dir.path == next).unwrap();
        assert_eq!(planned.size, du(&next));
        assert_eq!(folders(&full), under(&["svc/logs/devnet"]));
        assert_eq!(folders(&fast), under(&["svc/logs/devnet"]));
        assert_eq!(fast.logs[0].files.len(), 1);
        // lone's, and with --fast web's: the file and the link are not directories
        assert_eq!((full.kept_modules, fast.kept_modules), (1, 2));
        assert_eq!(full.warnings, u32::from(!readable));
        assert_eq!(fast.warnings, 0);
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn a_fast_walk_keeps_a_node_modules_it_cannot_stat() {
        let root = scratch("fast-unsearchable");
        let now = SystemTime::now();
        let web = root.join("web");
        put(&web.join("package.json"), 1, now);
        put(&web.join("node_modules/x.js"), 1, now);
        let mut fast = Plan {
            start: root.clone(),
            dev: fs::metadata(&root).unwrap().dev(),
            modules: Modules::Keep,
            ..Plan::default()
        };
        // Listable, not searchable: the listing names node_modules and a stat of it fails, as for
        // one removed since the listing (not for root, whose stat works: then this proves less)
        chmod(&web, 0o444);
        // A listing without file types (no d_type, unlike APFS) needs that stat to see a directory
        let typed = fs::read_dir(&web)
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name() == "node_modules" && entry.file_type().is_ok());

        let meta = fs::symlink_metadata(&web).unwrap();
        scan_directory(&web, &meta, OURS, cutoff(), &mut fast);

        chmod(&web, 0o755);
        assert_eq!((fast.kept_modules, fast.warnings), (u32::from(typed), 0));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn with_fast_a_file_linked_into_a_kept_node_modules_frees_nothing() {
        let root = scratch("fast-linked");
        let now = SystemTime::now();
        put(&root.join("app/Cargo.toml"), 1, now);
        // The package.json makes a full scan size web/node_modules, and so meet the second link
        put(&root.join("web/package.json"), 1, now);
        // A file of its own, so what the target frees under --fast is not 0 either way
        put(&root.join("app/target/release/app"), 20_000, now);
        let addon = root.join("app/target/release/addon.node");
        put(&addon, 50_000, now);
        let copy = root.join("web/node_modules/addon/addon.node");
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::hard_link(&addon, &copy).unwrap();
        let target = root.join("app/target");
        let (target_bytes, file_bytes) = (du(&target), du(&addon));
        assert!(target_bytes > file_bytes);

        let (full, fast) = (scan(&root), scan_fast(&root));

        // Every link planned: the target, met first, frees the file
        assert_eq!(full.dirs[0].path, target);
        assert_eq!(full.dirs[0].size, target_bytes);
        // The kept link holds its blocks: removing the target frees nothing of it
        assert_eq!(fast.dirs.len(), 1);
        assert_eq!(fast.dirs[0].size, target_bytes - file_bytes);

        let outcome = execute(&fast);

        assert!(!target.exists());
        assert_eq!(fs::metadata(&copy).unwrap().nlink(), 1);
        let freed = target_bytes - file_bytes;
        assert_eq!(counts(&outcome.target_dirs), (1, freed));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_scan_from_inside_a_node_modules_plans_nothing() {
        let root = scratch("inside-modules");
        let (old, now) = (cutoff() - DAY, SystemTime::now());
        put(&root.join("web/package.json"), 1, now);
        let modules = root.join("web/node_modules");
        put(&modules.join("pkg/package.json"), 1, now);
        put(&modules.join("pkg/.next/x"), 1, now);
        put(&modules.join("pkg/node_modules/dep.js"), 1, now);
        put(&modules.join("pkg/logs/devnet/old.2023-01-01"), 1, old);

        for start in [modules.clone(), modules.join("pkg")] {
            for plan in [scan(&start), scan_fast(&start)] {
                assert!(plan.is_empty(), "{} planned", start.display());
                assert_eq!((plan.kept_modules, plan.warnings), (0, 0));
            }
        }
        assert!(in_node_modules(Path::new("/a/node_modules")));
        assert!(in_node_modules(Path::new("/a/node_modules/b")));
        assert!(!in_node_modules(Path::new("/a/node_modules_x")));
        assert!(!in_node_modules(Path::new("/a/Node_Modules")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tools_installed_in_a_node_modules_are_kept() {
        // Homebrew's npm: what it runs from looks like a project with its build output
        let root = scratch("installed-tools");
        let now = SystemTime::now();
        let npm = root.join("homebrew/lib/node_modules/npm");
        put(&npm.join("package.json"), 1, now);
        put(&npm.join("node_modules/semver/index.js"), 100, now);
        put(&npm.join("cache/srs-fp-65536"), 100, now);
        put(&npm.join("cache/srs-fp-65536.header"), 10, now);
        put(&root.join("web/package.json"), 1, now);
        put(&root.join("web/node_modules/a.js"), 1, now);
        // From above, at and inside its folder
        let starts = [
            (root.clone(), 1),
            (root.join("homebrew"), 1),
            (root.join("homebrew/lib"), 1),
            (root.join("homebrew/lib/node_modules"), 0),
            (npm.clone(), 0),
        ];
        for (start, kept) in starts {
            let plan = scan(&start);
            let at_root = usize::from(start == root);
            assert_eq!(plan.dirs.len(), at_root, "{}", start.display());
            assert_eq!(plan.keys.len(), 0, "{}", start.display());
            assert_eq!(plan.kept_modules, kept, "{}", start.display());
            execute(&plan);
        }
        assert!(!root.join("web/node_modules").exists());
        assert!(npm.join("node_modules/semver/index.js").exists());
        assert!(npm.join("cache/srs-fp-65536").exists());
        fs::remove_dir_all(root).unwrap();
    }

    // The files of an o1js cache entry, as o1js writes them, in dir
    pub(crate) fn put_key(dir: &Path, name: &str, len: usize) {
        put(&dir.join(name), len, SystemTime::now());
        let header = dir.join(format!("{name}.header"));
        put(&header, 25, SystemTime::now());
    }

    // One name of each form o1js gives a cache entry, sorted
    pub(crate) const KEY_NAMES: [&str; 8] = [
        "lagrange-basis-fp-1024",
        "lagrange-basis-fq-16384",
        "srs-fp-65536",
        "srs-fq-32768",
        "step-pk-game-proof-program-click",
        "step-vk-add_program-add2",
        "wrap-pk-fungibletoken",
        "wrap-vk-fungibletoken",
    ];

    #[test]
    fn an_o1js_cache_entry_is_told_by_its_two_names() {
        let entries = |names: &[&str]| -> Vec<String> {
            let found = key_entries(names.iter().map(OsStr::new));
            found.into_iter().map(String::from).collect()
        };
        for name in KEY_NAMES {
            let header = format!("{name}.header");
            assert_eq!(entries(&[&header, "other", name]), [name]);
            // One without the other is no entry
            assert!(entries(&[name]).is_empty(), "{name}");
            assert!(entries(&[&header]).is_empty(), "{header}");
        }
        for name in [
            "step-pk-",
            "step-pk-add.txt",
            "Step-pk-add",
            "step-pk-Add",
            "step-sk-add",
            "my-step-pk-add",
            "srs-fp-",
            "srs-fp-65536a",
            "srs-fr-65536",
            "lagrange-basis-fp",
            "report",
            "",
        ] {
            let header = format!("{name}.header");
            assert!(entries(&[name, &header]).is_empty(), "{name}");
        }
    }

    #[test]
    fn the_o1js_keys_in_a_project_go_and_all_else_in_their_folder_stays() {
        let root = scratch("o1js");
        let outside = scratch("o1js-outside");
        let now = SystemTime::now();
        let cache = root.join("agent/cache");
        put(&root.join("agent/package.json"), 2, now);
        for (index, name) in KEY_NAMES.iter().enumerate() {
            put_key(&cache, name, 5000 * (index + 1));
        }
        // In the same folder, none an entry: other files, a data file or a header alone, a folder
        // and a link named as a data file
        let others = [
            "README",
            ".DS_Store",
            "wrap-pk-alone",
            "wrap-vk-alone.header",
        ];
        for name in others {
            put(&cache.join(name), 10, now);
        }
        put(&cache.join("step-pk-folder/x"), 10, now);
        put(&cache.join("step-pk-folder.header"), 10, now);
        link(&cache.join("README"), &cache.join("step-pk-link"));
        put(&cache.join("step-pk-link.header"), 10, now);
        // Not next to a package.json: a copy someone keeps, one deeper in a project, and the
        // project's own folder
        put_key(&root.join("kept/nft-agent"), "srs-fp-65536", 5000);
        put_key(&root.join("agent/data/keys"), "srs-fp-65536", 5000);
        put_key(&root.join("agent"), "srs-fp-65536", 5000);
        // A linked folder
        put_key(&outside, "srs-fp-65536", 5000);
        link(&outside, &root.join("agent/linked"));

        let expected: Vec<PathBuf> = KEY_NAMES
            .iter()
            .flat_map(|name| [cache.join(name), cache.join(format!("{name}.header"))])
            .collect();
        let bytes: u64 = expected.iter().map(|path| du(path)).sum();
        for plan in [scan(&root), scan_fast(&root)] {
            assert_eq!(plan.keys.len(), 1);
            assert_eq!(plan.keys[0].path, cache);
            let files = plan.keys[0].files.iter();
            let planned: Vec<PathBuf> = files.map(|file| file.path.clone()).collect();
            assert_eq!(planned, expected);
            assert_eq!((plan.key_bytes(), plan.bytes()), (bytes, bytes));
            assert!(!plan.is_empty() && plan.dirs.is_empty() && plan.logs.is_empty());
        }
        // From the folder itself, as from a log folder, nothing
        assert!(scan(&cache).is_empty());
        let before = listing(&root);

        let outcome = execute(&scan(&root));

        let left: Vec<PathBuf> = before
            .into_iter()
            .filter(|path| !expected.contains(path))
            .collect();
        assert_eq!(listing(&root), left);
        assert!(outside.join("srs-fp-65536").exists());
        assert_eq!(counts(&outcome.keys), (16, bytes));
        assert_eq!(outcome.removed_bytes(), bytes);
        assert_eq!(outcome.skipped + outcome.warnings, 0);
        assert!(outcome.failures.is_empty());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn an_o1js_header_goes_only_after_its_data_file() {
        let root = scratch("o1js-pairs");
        let now = SystemTime::now();
        put(&root.join("package.json"), 2, now);
        let cache = root.join("cache");
        let names = ["step-pk-a", "step-pk-b", "step-pk-c", "step-pk-d"];
        for name in names {
            put_key(&cache, name, 5000);
        }
        let header = |name: &str| cache.join(format!("{name}.header"));
        let plan = scan(&root);
        // Since the scan a's data was written again, b's header, and c's data is gone
        touch(&cache.join("step-pk-a"), now + SECOND);
        touch(&header("step-pk-b"), now + SECOND);
        fs::remove_file(cache.join("step-pk-c")).unwrap();

        let outcome = execute(&plan);

        assert!(cache.join("step-pk-a").exists() && header("step-pk-a").exists());
        assert!(!cache.join("step-pk-b").exists() && header("step-pk-b").exists());
        assert!(header("step-pk-c").exists());
        assert!(!cache.join("step-pk-d").exists() && !header("step-pk-d").exists());
        assert_eq!((outcome.keys.count, outcome.skipped), (3, 3));

        // A data file that cannot be removed keeps its header, and the run fails
        let plan = scan(&root);
        assert_eq!(plan.keys[0].files.len(), 2);
        chmod(&cache, 0o555);
        let outcome = execute(&plan);
        let stuck = cache.join("step-pk-a").exists(); // false when the tests run as root
        chmod(&cache, 0o755);
        assert_eq!(header("step-pk-a").exists(), stuck);
        assert_eq!(outcome.failures.len(), usize::from(stuck));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_hard_linked_o1js_key_frees_its_space_with_its_last_link() {
        let root = scratch("o1js-links");
        let outside = scratch("o1js-links-outside");
        for project in ["a", "b"] {
            put(
                &root.join(project).join("package.json"),
                2,
                SystemTime::now(),
            );
        }
        let (a, b) = (root.join("a/cache"), root.join("b/cache"));
        put_key(&a, "srs-fp-65536", 50_000);
        put_key(&a, "srs-fq-32768", 90_000);
        put(&b.join("srs-fp-65536.header"), 25, SystemTime::now());
        fs::hard_link(a.join("srs-fp-65536"), b.join("srs-fp-65536")).unwrap();
        fs::hard_link(a.join("srs-fq-32768"), outside.join("kept")).unwrap();

        let plan = scan(&root);

        // The first is counted once, the second, with a link elsewhere, not at all
        let expected = du(&a.join("srs-fp-65536"))
            + du(&a.join("srs-fp-65536.header"))
            + du(&a.join("srs-fq-32768.header"))
            + du(&b.join("srs-fp-65536.header"));
        assert_eq!(plan.keys.len(), 2);
        assert_eq!(plan.key_bytes(), expected);
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn old_logs_are_regular_files_inside_logs_network_folders() {
        let root = scratch("logs");
        let outside = scratch("logs-outside");
        let (old, now) = (cutoff() - DAY, SystemTime::now());
        // (path, last modified, planned)
        let files = [
            ("a/logs/devnet/agent/agent.2023-01-01", old, true),
            ("a/logs/devnet/agent/v2/deep.2023-01-01", old, true),
            ("a/logs/testnet/node.2023-01-01", old, true),
            ("a/logs/mainnet/notes.2023-01-01.gz", old, true),
            (
                "a/logs/mainnet/just-old.2023-01-01",
                cutoff() - SECOND,
                true,
            ),
            ("a/logs/mainnet/at-cutoff.2023-01-01", cutoff(), false),
            (
                "a/logs/mainnet/just-new.2023-01-01",
                cutoff() + SECOND,
                false,
            ),
            ("a/logs/devnet/agent/today.2026-10-31", now, false),
            ("a/logs/devnet/.DS_Store", old, true),
            ("a/logs/devnet/agent/.gitkeep", old, true),
            ("a/logs/devnet/.archive/old.2023-01-01", old, true),
            ("a/logs/devnet/.git/old.2023-01-01", old, false),
            ("a/logs/devnet/wt/.git", old, true),
            ("a/logs/devnet/agent/.github/old.2023-01-01", old, true),
            ("a/logs/devnet/agent/repo/.git/old.2023-01-01", old, false),
            ("a/logs/devnet/.fresh", now, false),
            ("a/logs/devnet/.archive/fresh", now, false),
            ("f/.hidden/logs/mainnet/old.2023-01-01", old, true),
            ("g/logs/testnet/today", now, false),
            ("a/logs/staging/old.2023-01-01", old, false),
            ("a/logs/loose.2023-01-01", old, false),
            ("a/logs/rpc/testnet/old.2023-01-01", old, false),
            ("a/devnet/old.2023-01-01", old, false),
            ("b/Logs/mainnet/old.2023-01-01", old, false),
            ("c/logs/devnet2/old.2023-01-01", old, false),
            ("e/xlogs/devnet/old.2023-01-01", old, false),
            ("e/logs-old/mainnet/old.2023-01-01", old, false),
            ("e/logs/xdevnet/old.2023-01-01", old, false),
        ];
        for (path, mtime, _) in files {
            let len = if path.ends_with(".gitkeep") { 0 } else { 10 };
            put(&root.join(path), len, mtime);
        }
        // Written today, though setting the old time moved its birth time back as well
        let active = root.join("a/logs/mainnet/active");
        put(&active, 10, old);
        touch(&active, now);
        put(&outside.join("old.2023-01-01"), 10, old);
        put(&outside.join("devnet/old.2023-01-01"), 10, old);
        fs::create_dir_all(root.join("d/logs")).unwrap();
        // A linked log file, old itself, a linked folder in a network folder, a linked network
        // folder
        let devnet = root.join("a/logs/devnet");
        let linked_log = devnet.join("linked.2023-01-01");
        link(&outside.join("old.2023-01-01"), &linked_log);
        let aged = fs::FileTimes::new().set_modified(old);
        fs::set_times_nofollow(&linked_log, aged).unwrap();
        // An old FIFO is not a regular file
        let fifo = devnet.join("old.fifo");
        let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        fs::set_times_nofollow(&fifo, aged).unwrap();
        link(&outside.join("devnet"), &devnet.join("agent/linked"));
        link(&outside.join("devnet"), &root.join("d/logs/devnet"));

        let plan = scan(&root);

        let folders: Vec<_> = plan.logs.iter().map(|l| l.path.clone()).collect();
        let networks = [
            "a/logs/devnet",
            "a/logs/mainnet",
            "a/logs/testnet",
            "f/.hidden/logs/mainnet",
        ];
        assert_eq!(folders, networks.map(|p| root.join(p)));
        let mut planned = Vec::new();
        for folder in &plan.logs {
            planned.extend(folder.files.iter().map(|f| f.path.clone()));
        }
        planned.sort();
        let mut expected: Vec<_> = files
            .iter()
            .filter(|f| f.2)
            .map(|f| root.join(f.0))
            .collect();
        expected.sort();
        assert_eq!(planned, expected);
        assert!(plan.dirs.is_empty());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn a_scan_finds_a_log_folder_from_at_or_above_its_logs_directory() {
        let root = scratch("start");
        put(
            &root.join("svc/logs/devnet/old.2023-01-01"),
            1,
            cutoff() - DAY,
        );
        for (start, folders) in [("svc", 1), ("svc/logs", 1), ("svc/logs/devnet", 0)] {
            assert_eq!(scan(&root.join(start)).logs.len(), folders, "{start}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn every_old_file_in_a_log_folder_goes_whatever_its_name() {
        let root = scratch("any-name");
        let old = cutoff() - DAY;
        let folder = root.join("svc/logs/mainnet");
        let names = [
            "agent.2023-01-01",
            "holdings-28-mar.txt",
            "agent2/agent-state-2026-02-25T22-20-17Z.json",
            "rpc/payments-rpc.tar.gz",
            "no-extension",
            ".DS_Store",
            ".archive/.hidden",
        ];
        for name in names {
            put(&folder.join(name), 5000, old);
        }
        let new = folder.join("holdings-new.txt");
        put(&new, 5000, SystemTime::now());

        let plan = scan(&root);

        assert_eq!(plan.logs[0].files.len(), names.len());
        let bytes: u64 = names.iter().map(|name| du(&folder.join(name))).sum();
        assert_eq!(plan.log_bytes(), bytes);

        let outcome = execute(&plan);

        for name in names {
            assert!(!folder.join(name).exists(), "{name} is still there");
        }
        assert!(new.exists(), "a new file was removed");
        assert!(folder.join(".archive").is_dir(), "a folder was removed");
        assert_eq!(counts(&outcome.old_logs), (names.len() as u32, bytes));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_manifest_is_a_regular_file_of_exactly_that_name() {
        let root = scratch("manifest");
        let now = SystemTime::now();
        // Each next to a build dir of its kind; none of them is a manifest
        fs::create_dir_all(root.join("dir/Cargo.toml")).unwrap();
        put(&root.join("dir/target/x"), 1, now);
        put(&root.join("real-file"), 1, now);
        fs::create_dir_all(root.join("sym")).unwrap();
        link(&root.join("real-file"), &root.join("sym/package.json"));
        put(&root.join("sym/node_modules/x.js"), 1, now);
        fs::create_dir_all(root.join("dangling")).unwrap();
        link(&root.join("no-such"), &root.join("dangling/package.json"));
        put(&root.join("dangling/.next/x"), 1, now);
        put(&root.join("lower/cargo.toml"), 1, now);
        put(&root.join("lower/target/x"), 1, now);
        put(&root.join("upper/PACKAGE.JSON"), 1, now);
        put(&root.join("upper/node_modules/x.js"), 1, now);

        let plan = scan(&root);

        let dirs: Vec<_> = plan.dirs.iter().map(|dir| dir.path.clone()).collect();
        assert!(dirs.is_empty(), "{dirs:?}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn another_volume_below_the_scan_is_left_alone() {
        let root = scratch("volume");
        let (old, now) = (cutoff() - DAY, SystemTime::now());
        put(&root.join("app/Cargo.toml"), 1, now);
        put(&root.join("app/target/debug/x"), 1, now);
        put(&root.join("svc/logs/devnet/sub/old.2023-01-01"), 1, old);
        // No subdirectory: only the check in the walk itself can tell these are on another device
        put(&root.join("flat/Cargo.toml"), 1, now);
        put(&root.join("flat/target/x"), 1, now);
        put(&root.join("svc/logs/testnet/old.2023-01-01"), 1, old);
        put(&root.join("web/package.json"), 1, now);
        put(&root.join("web/node_modules/x.js"), 1, now);
        let dev = fs::metadata(&root).unwrap().dev();
        let (mut shared, mut warnings) = (SharedInodes::new(), 0);
        let owner = Owner::Dir(0);
        // A subdirectory on a device other than the one given
        let target = root.join("app/target");
        let size = dir_size(&target, dev + 1, owner, &mut shared, &mut warnings);
        assert_eq!(size, None);
        let same = dir_size(&target, dev, owner, &mut shared, &mut warnings);
        assert!(same.is_some());
        // Every directory of the scan on another device
        let mut plan = Plan {
            start: root.clone(),
            dev: dev + 1,
            ..Plan::default()
        };
        scan_directory(
            &root,
            &fs::metadata(&root).unwrap(),
            OURS,
            cutoff(),
            &mut plan,
        );
        assert!(plan.dirs.is_empty() && plan.logs.is_empty());
        assert!(plan.warnings > 0);
        // The fast walk never opens a node_modules it meets: one on another device is kept too
        let mut fast = Plan {
            start: root.clone(),
            dev: dev + 1,
            modules: Modules::Keep,
            ..Plan::default()
        };
        let web = root.join("web");
        scan_directory(
            &web,
            &fs::metadata(&web).unwrap(),
            OURS,
            cutoff(),
            &mut fast,
        );
        assert!(fast.dirs.is_empty());
        assert_eq!((fast.kept_modules, fast.warnings), (1, 0));
        // A subdirectory of a log folder on another device
        let (mut files, mut plan) = (
            Vec::new(),
            Plan {
                dev: dev + 1,
                ..Plan::default()
            },
        );
        find_old_logs(
            &root.join("svc/logs/devnet"),
            cutoff(),
            0,
            &mut files,
            &mut plan,
        );
        assert!(files.is_empty());
        assert_eq!(plan.warnings, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_build_dir_with_another_volume_inside_leaves_no_trace() {
        let root = scratch("volume-inside");
        let now = SystemTime::now();
        let target = root.join("app/target");
        let linked = target.join("debug/x.o");
        put(&linked, 50_000, now);
        fs::hard_link(&linked, target.join("debug/y.o")).unwrap();
        // Enough files beside the subdirectory that the walk meets some of them before it
        let beside: Vec<PathBuf> = (0..8).map(|i| target.join(format!("f{i}.o"))).collect();
        for (i, file) in beside.iter().enumerate() {
            put(file, 5000, now);
            fs::hard_link(file, target.join(format!("g{i}.o"))).unwrap();
        }
        let meta = fs::symlink_metadata(&target).unwrap();
        let dev = meta.dev();
        let mut plan = Plan {
            start: root.clone(),
            dev,
            ..Plan::default()
        };

        plan_build_dir(
            Kind::Target,
            target.clone(),
            &meta,
            false,
            dev + 1,
            &mut plan,
        );

        assert!(plan.dirs.is_empty(), "it was planned");
        assert!(plan.shared.is_empty(), "its links were counted");
        assert_eq!(plan.warnings, 1);

        // The next one takes the place in the list, and its links count once
        plan_build_dir(Kind::Target, target.clone(), &meta, false, dev, &mut plan);
        settle_shared(&mut plan);

        assert_eq!(plan.dirs.len(), 1);
        let beside_bytes: u64 = beside.iter().map(|file| du(file)).sum();
        assert_eq!(plan.dirs[0].size, du(&target) - du(&linked) - beside_bytes);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_cutoff_is_30_days_before_the_scan() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert_eq!(log_cutoff(now), now - Duration::from_secs(30 * 24 * 3600));
    }

    #[test]
    fn an_unreadable_directory_is_a_warning_and_the_scan_goes_on() {
        let root = scratch("unreadable");
        let now = SystemTime::now();
        put(&root.join("locked/web/package.json"), 1, now);
        put(&root.join("locked/web/node_modules/x.js"), 1, now);
        put(&root.join("web/package.json"), 1, now);
        put(&root.join("web/node_modules/x.js"), 10, now);
        let locked = root.join("locked");
        chmod(&locked, 0o000);

        let plan = scan(&root);
        let readable = fs::read_dir(&locked).is_ok(); // true when the tests run as root

        chmod(&locked, 0o755);
        assert_eq!(plan.dirs.len(), 1 + usize::from(readable));
        assert_eq!(plan.warnings, u32::from(!readable));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unreadable_directory_in_a_build_dir_is_a_warning() {
        let root = scratch("unreadable-inside");
        let now = SystemTime::now();
        put(&root.join("web/package.json"), 1, now);
        let locked = root.join("web/node_modules/locked");
        put(&locked.join("x.js"), 1, now);
        chmod(&locked, 0o000);

        let plan = scan(&root);
        let readable = fs::read_dir(&locked).is_ok(); // true when the tests run as root

        chmod(&locked, 0o755);
        assert_eq!(plan.dirs.len(), 1);
        assert_eq!(plan.warnings, u32::from(!readable));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn execution_removes_the_plan_and_checks_each_item_again() {
        let root = scratch("execute");
        let (old, now) = (cutoff() - DAY, SystemTime::now());
        put(&root.join("web/package.json"), 1, now);
        put(&root.join("web/node_modules/a.js"), 100, now);
        put(&root.join("app/Cargo.toml"), 1, now);
        put(&root.join("app/target/debug/app"), 1000, now);
        put(&root.join("gone/Cargo.toml"), 1, now);
        put(&root.join("gone/target/x"), 1, now);
        let agent = root.join("svc/logs/mainnet/agent");
        let log = |name: &str| agent.join(format!("{name}.2023-01-01"));
        let planned = [
            ("a", 10),
            ("b", 20),
            ("c", 30),
            ("d", 40),
            ("e", 50),
            ("g", 70),
        ];
        for (name, len) in planned {
            put(&log(name), len, old);
        }
        put(&log("new"), 5, now);
        let parent = root.join("svc/logs/mainnet/parent");
        put(&parent.join("h.2023-01-01"), 80, old);
        let plan = scan(&root);
        assert_eq!(plan.dirs.len(), 3);
        assert_eq!(plan.logs[0].files.len(), 7);
        let web = du(&root.join("web/node_modules"));
        let app = du(&root.join("app/target"));
        let logs = du(&log("a")) + du(&log("e"));

        // While the prompt waits: b is written to, c is deleted, d is replaced by a symlink, g is
        // rewritten with another old time, h's parent becomes a file, gone/target goes away, and
        // an old file and a node_modules appear that are not planned
        touch(&log("b"), now);
        fs::remove_file(log("c")).unwrap();
        fs::remove_file(log("d")).unwrap();
        link(&root.join("web/package.json"), &log("d"));
        touch(&log("g"), old - DAY);
        fs::remove_dir_all(&parent).unwrap();
        fs::write(&parent, "x").unwrap();
        fs::remove_dir_all(root.join("gone/target")).unwrap();
        put(&log("f"), 60, old);
        put(&root.join("late/package.json"), 1, now);
        put(&root.join("late/node_modules/x.js"), 1, now);

        let outcome = execute(&plan);

        let removed = [
            root.join("web/node_modules"),
            root.join("app/target"),
            log("a"),
            log("e"),
        ];
        for path in &removed {
            assert!(!path.exists(), "{} is still there", path.display());
        }
        let kept = [
            root.join("web/package.json"),
            root.join("app/Cargo.toml"),
            root.join("gone/Cargo.toml"),
            root.join("late/node_modules/x.js"),
            log("b"),
            log("f"),
            log("g"),
            log("new"),
        ];
        for path in &kept {
            assert!(path.exists(), "{} was removed", path.display());
        }
        assert!(log("d").is_symlink());
        assert!(agent.is_dir(), "log folders stay");
        assert_eq!(counts(&outcome.node_modules), (1, web));
        assert_eq!(counts(&outcome.target_dirs), (1, app));
        assert_eq!(counts(&outcome.next_dirs), (0, 0));
        assert_eq!(counts(&outcome.old_logs), (2, logs));
        // b, c, d, g, h and gone/target were skipped; none of them is a failure
        assert_eq!(outcome.skipped, 6);
        assert!(outcome.failures.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_replaced_item_or_parent_is_skipped() {
        let root = scratch("swap");
        let moved = scratch("swap-moved");
        let (old, now) = (cutoff() - DAY, SystemTime::now());
        put(&root.join("app/Cargo.toml"), 1, now);
        put(&root.join("app/target/x"), 1, now);
        put(&root.join("svc/logs/devnet/agent/old.2023-01-01"), 10, old);
        put(&root.join("re/Cargo.toml"), 1, now);
        put(&root.join("re/target/x"), 1, now);
        let log = root.join("svc/logs/testnet/new.2023-01-01");
        put(&log, 10, old);
        let plan = scan(&root);
        assert_eq!(plan.dirs.len(), 2);
        assert_eq!(plan.logs.len(), 2);

        // Parents moved away and linked back: the planned inodes, reached through a symlink
        fs::rename(root.join("app"), moved.join("app")).unwrap();
        link(&moved.join("app"), &root.join("app"));
        let agent = root.join("svc/logs/devnet/agent");
        fs::rename(&agent, moved.join("agent")).unwrap();
        link(&moved.join("agent"), &agent);
        // Items replaced by new ones: the same path, type and time, other inodes
        fs::rename(root.join("re/target"), moved.join("re-target")).unwrap();
        put(&root.join("re/target/keep"), 1, now);
        fs::rename(&log, moved.join("new-log")).unwrap();
        put(&log, 10, old);

        let outcome = execute(&plan);

        assert!(moved.join("app/target/x").exists());
        assert!(moved.join("agent/old.2023-01-01").exists());
        assert!(root.join("re/target/keep").exists());
        assert!(log.exists());
        assert_eq!(outcome.skipped, 4);
        assert_eq!(outcome.removed_bytes(), 0);
        assert!(outcome.failures.is_empty());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(moved).unwrap();
    }

    #[test]
    fn a_failed_removal_is_listed_and_the_rest_goes_on() {
        let root = scratch("failure");
        let locked = root.join("logs/devnet/locked");
        put(&locked.join("stuck.2023-01-01"), 10, cutoff() - DAY);
        // Sorts after locked, so it runs after the failure
        let free = root.join("logs/devnet/z-free.2023-01-01");
        put(&free, 20, cutoff() - DAY);
        let plan = scan(&root);
        chmod(&locked, 0o555);

        let outcome = execute(&plan);
        let stuck = locked.join("stuck.2023-01-01").exists(); // false when the tests run as root

        chmod(&locked, 0o755);
        assert!(!free.exists());
        assert_eq!(outcome.failures.len(), usize::from(stuck));
        assert!(outcome.failures.iter().all(|f| f.contains("stuck")));
        assert_eq!(outcome.old_logs.count, 2 - u32::from(stuck));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_partly_removed_build_dir_counts_what_went() {
        let root = scratch("partial");
        let now = SystemTime::now();
        put(&root.join("app/Cargo.toml"), 1, now);
        let target = root.join("app/target");
        put(&target.join("free/big"), 200_000, now);
        let locked = target.join("locked");
        put(&locked.join("stuck"), 1, now);
        let plan = scan(&root);
        let size = plan.dirs[0].size;
        chmod(&locked, 0o555);

        let outcome = execute(&plan);
        let stuck = locked.join("stuck").exists(); // false when the tests run as root

        if stuck {
            chmod(&locked, 0o755);
            assert_eq!(outcome.target_dirs.count, 0);
            assert_eq!(outcome.failures.len(), 1);
            assert!(outcome.failures[0].contains("partly removed"));
            assert!(outcome.target_dirs.bytes > 0 && outcome.target_dirs.bytes < size);
        } else {
            assert_eq!(counts(&outcome.target_dirs), (1, size));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_total_removed_adds_every_kind() {
        let tally = |bytes| Tally { count: 1, bytes };
        let outcome = Outcome {
            node_modules: tally(1),
            next_dirs: tally(2),
            target_dirs: tally(4),
            old_logs: tally(8),
            keys: tally(16),
            caches: tally(32),
            ..Outcome::default()
        };
        assert_eq!(outcome.removed_bytes(), 63);
    }

    #[test]
    fn free_space_is_the_available_column_of_df() {
        let mac = "\
Filesystem   1024-blocks      Used Available Capacity  Mounted on
/dev/disk3s5   961584552 709872928 182841732    80%    /System/Volumes/Data
";
        assert_eq!(parse_df_available(mac), Some(182_841_732 * 1024));
        let spaces = "\
Filesystem    1024-blocks Used Available Capacity  Mounted on
map auto_home           0    0         0   100%    /System/Volumes/Data/home
";
        assert_eq!(parse_df_available(spaces), Some(0));
        let share = "\
Filesystem         1024-blocks Used Available Capacity Mounted on
//mike@nas/share           100   40        60      40% /Volumes/My Share
";
        assert_eq!(parse_df_available(share), Some(60 * 1024));
        assert_eq!(parse_df_available(""), None);
        assert_eq!(parse_df_available(mac.lines().next().unwrap()), None);
        assert_eq!(parse_df_available("df: .: No such file\n"), None);
    }

    #[test]
    fn the_reclaimed_size_is_read_from_both_prunes() {
        let system = "\
Deleted Images:
untagged: node:22
deleted: sha256:4f1c2d

Total reclaimed space: 1.2GB
";
        let builder = "\
ID\t\t\t\t\t\tRECLAIMABLE\tSIZE\tLAST ACCESSED
k2x9q\ttrue\t2.1kB\t2 days ago
Total:\t2.1kB
";
        // Newer buildx ends a builder prune as the system prune does
        let newer = "\
ID\t\t\t\t\t\tRECLAIMABLE\tSIZE\tLAST ACCESSED
k2x9q\ttrue\t2.1kB\t2 days ago
Total reclaimed space:\t2.1kB
";
        assert_eq!(docker_total(system), Some("1.2GB"));
        assert_eq!(docker_total(builder), Some("2.1kB"));
        assert_eq!(docker_total(newer), Some("2.1kB"));
        assert_eq!(docker_total("Total:\t0B\n"), Some("0B"));
        assert_eq!(docker_total("nothing to prune\n"), None);
    }

    #[test]
    fn docker_sizes_are_decimal() {
        let read = [
            ("1.2GB", 1_200_000_000),
            ("2.1kB", 2_100),
            ("2.1KB", 2_100),
            ("1000MB", 1_000_000_000),
            ("0B", 0),
            ("512B", 512),
            ("9.876GB", 9_876_000_000),
            ("1.2 GB", 1_200_000_000),
            (" 3TB\n", 3_000_000_000_000),
            ("18EB", 18_000_000_000_000_000_000),
            // Binary units, in case a Docker prints them
            ("1.5GiB", 1_610_612_736),
            ("4KiB", 4_096),
        ];
        for (size, bytes) in read {
            assert_eq!(docker_bytes(size), Some(bytes), "{size:?}");
        }
        let refused = [
            "unknown", "GB", "-1MB", "NaN", "inf", "20EB", "", "1.2", "1.2gb", "1.2.3GB", ".GB",
            "1e3MB", "1.2ZB",
        ];
        for size in refused {
            assert_eq!(docker_bytes(size), None, "{size:?}");
        }
    }

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    // Free space before the prunes in the wait's tests
    const BASE: u64 = 20 * GIB;

    // A wait for what Docker counted, with no thinning
    fn docker_wait(reclaimed: u64) -> Wait {
        Wait {
            base: BASE,
            reclaimed,
            unreadable: false,
            thinning: false,
            thinned: 0,
            floor: Duration::ZERO,
        }
    }

    // A wait after thinning that a local snapshot held thinned bytes for
    fn thinned_wait(reclaimed: u64, thinned: u64) -> Wait {
        Wait {
            thinning: true,
            thinned,
            floor: DOCKER_MIN,
            ..docker_wait(reclaimed)
        }
    }

    // Samples 1 s apart from 0 s, free space each rise over the base
    fn rising(rises: impl IntoIterator<Item = u64>) -> Vec<(Duration, u64)> {
        let at = |(second, rise): (usize, u64)| (SECOND * second as u32, BASE + rise);
        rises.into_iter().enumerate().map(at).collect()
    }

    // The sample a wait ends at, by its index, and how; None if it does not end
    fn ends(wait: &Wait, samples: &[(Duration, u64)]) -> Option<(usize, WaitEnd)> {
        (1..=samples.len()).find_map(|n| wait.decide(&samples[..n]).map(|end| (n - 1, end)))
    }

    fn outcome_with(reclaimed: u64, unreadable: bool, removed: u64) -> Outcome {
        Outcome {
            docker_reclaimed: reclaimed,
            docker_unreadable: unreadable,
            target_dirs: Tally {
                count: 1,
                bytes: removed,
            },
            ..Outcome::default()
        }
    }

    #[test]
    fn the_wait_needs_space_docker_can_return() {
        let base = Some(BASE);
        // Under 64 MiB is noise; a failed df or no Docker step leaves no base
        let little = outcome_with(DOCKER_NOISE - 1, false, 5 * GIB);
        assert_eq!(Wait::new(base, &little, false, false), Err(None));
        let enough = outcome_with(DOCKER_NOISE, false, 5 * GIB);
        assert_eq!(
            Wait::new(base, &enough, false, false),
            Ok(docker_wait(DOCKER_NOISE))
        );
        assert_eq!(Wait::new(None, &enough, false, false), Err(None));
        // A snapshot holding files keeps Docker's space unless it was thinned, base or not
        let pruned = outcome_with(120_000_000, false, 5 * GIB);
        let pinned = Err(Some(
            "Docker's prunes reclaimed 114.44 MiB by Docker's count; not waited for: local snapshots of / hold Docker's older data until they are thinned"
                .to_string(),
        ));
        assert_eq!(Wait::new(base, &pruned, false, true), pinned);
        assert_eq!(Wait::new(None, &pruned, false, true), pinned);
        // Thinned bytes count only when a snapshot held files: dataless ones hold none
        assert_eq!(
            Wait::new(base, &pruned, true, true),
            Ok(thinned_wait(120_000_000, 5 * GIB))
        );
        let after_dataless = Wait {
            thinning: true,
            ..docker_wait(120_000_000)
        };
        assert_eq!(Wait::new(base, &pruned, true, false), Ok(after_dataless));
        // An unreadable count is waited for, with nothing to expect
        let unknown = outcome_with(0, true, 0);
        let wait = Wait::new(base, &unknown, false, false).unwrap();
        assert_eq!(wait.docker(), None);
        assert_eq!(wait.decide(&rising([GIB])), None);
    }

    #[test]
    fn the_wait_stops_when_docker_space_arrives() {
        use WaitEnd::{Limit, Reached, Settled};
        let minute = || 0..=70;
        // 90% of what Docker counted, at the first sample; a byte less is not enough
        let wait = docker_wait(GIB);
        let ninety = (GIB * 9).div_ceil(10);
        assert_eq!(ends(&wait, &rising([ninety])), Some((0, Reached)));
        assert_eq!(wait.decide(&rising([ninety - 1])), None);
        // Arriving over 7 s
        let gradual = rising(minute().map(|second| second * GIB / 7));
        assert_eq!(ends(&wait, &gradual), Some((7, Reached)));
        // Half arrives at once between 11 and 12 s, then nothing: settled once flat for 4 s
        let wait = docker_wait(2 * GIB);
        let half = rising(minute().map(|second| if second < 12 { 0 } else { GIB }));
        assert_eq!(ends(&wait, &half), Some((16, Settled)));
        // Nothing arrives, or free space falls as a build writes: settled at 30 s
        assert_eq!(
            ends(&wait, &rising(minute().map(|_| 0))),
            Some((30, Settled))
        );
        let falling: Vec<_> = rising(minute().map(|_| 0))
            .into_iter()
            .enumerate()
            .map(|(second, (time, free))| (time, free - second as u64 * 100 * MIB))
            .collect();
        assert_eq!(ends(&wait, &falling), Some((30, Settled)));
        // A trickle of 20 MiB a second never settles nor reaches 90%: the limit
        let trickle = rising(minute().map(|second| second * 20 * MIB));
        assert_eq!(ends(&wait, &trickle), Some((60, Limit)));
        // An unreadable count: settled once more than 64 MiB arrived and 15 s passed, else at 30 s
        let unknown = Wait {
            unreadable: true,
            ..docker_wait(GIB)
        };
        let some = rising(minute().map(|second| if second < 4 { 0 } else { 500 * MIB }));
        assert_eq!(ends(&unknown, &some), Some((15, Settled)));
        let noise = rising(minute().map(|_| DOCKER_NOISE));
        assert_eq!(ends(&unknown, &noise), Some((30, Settled)));
        // Thinning took 40 s, and only its own space came back: settled after 5 samples
        let thinned = thinned_wait(GIB, 2 * GIB);
        let late: Vec<_> = (40..50)
            .map(|second| (SECOND * second, BASE + 2 * GIB))
            .collect();
        assert_eq!(ends(&thinned, &late), Some((4, Settled)));
        // Thinning took 70 s: one sample, then the limit
        let later = [(SECOND * 70, BASE)];
        assert_eq!(ends(&thinned, &later), Some((0, Limit)));
        // Thinning with no snapshot holding files: Docker's share alone reaches it
        let dataless = Wait {
            thinning: true,
            ..docker_wait(GIB)
        };
        assert_eq!(ends(&dataless, &rising([0, 0, GIB])), Some((2, Reached)));
        // Docker alone made thinning due and a snapshot held files: the snapshot's space can come
        // at once, so 90% does not end the wait before 15 s
        let docker_only = thinned_wait(1_200_000_000, 0);
        let at_once = rising(minute().map(|_| 1_200_000_000));
        assert_eq!(ends(&docker_only, &at_once), Some((15, Reached)));
        // 3 GiB thinned at once and Docker's 2 GiB at 20 s: not settled at 15 s on thinning's
        // space, reached at 20 s
        let big = thinned_wait(2 * GIB, 3 * GIB);
        let docker_later =
            rising(minute().map(|second| if second < 20 { 3 * GIB } else { 5 * GIB }));
        assert_eq!(ends(&big, &docker_later), Some((20, Reached)));
        // Samples 1.05 s apart: the limit goes by the measured times
        let drifting: Vec<_> = (0..70u64)
            .map(|n| (Duration::from_millis(n * 1050), BASE + n * 20 * MIB))
            .collect();
        let wait = docker_wait(2 * GIB);
        assert_eq!(ends(&wait, &drifting), Some((58, Limit)));
        assert!(
            wait.rise_line(drifting[58])
                .ends_with("measured 60 s after the prunes")
        );
        // Sizes near u64::MAX do not overflow
        let huge = Wait {
            base: 0,
            reclaimed: u64::MAX,
            thinning: true,
            thinned: u64::MAX,
            unreadable: false,
            floor: Duration::ZERO,
        };
        let full = [(Duration::ZERO, u64::MAX); 6];
        assert_eq!(huge.decide(&full), None);
        assert!(huge.hint(&full, Limit));
        let low = Wait {
            base: u64::MAX,
            ..docker_wait(u64::MAX)
        };
        assert_eq!(low.decide(&[(SECOND * 60, 0)]), Some(Limit));
        assert!(low.hint(&[(SECOND * 60, 0)], Limit));
    }

    #[test]
    fn the_hint_needs_a_real_shortfall() {
        use WaitEnd::{Limit, Settled};
        // Docker's share under half of its count, and more than 64 MiB short of it
        let wait = docker_wait(GIB);
        assert!(wait.hint(&rising([0, 100 * MIB]), Settled));
        // Under half, but within 64 MiB of it
        let small = docker_wait(100 * MIB);
        assert!(!small.hint(&rising([0, 40 * MIB]), Settled));
        // Thinning's space is not Docker's share
        let thinned = thinned_wait(GIB, 3 * GIB);
        assert!(thinned.hint(&rising([3 * GIB]), Settled));
        assert!(!thinned.hint(&rising([3 * GIB + GIB / 2]), Settled));
        // Stopped at the limit while still rising, though over half arrived
        let wait = docker_wait(2 * GIB);
        let trickle = rising((0..=60).map(|second| second * 20 * MIB));
        assert!(wait.hint(&trickle, Limit));
        assert!(!wait.hint(&trickle, Settled));
        // The limit at the first sample: a hint only if under half arrived
        let after = |rise| [(SECOND * 70, BASE + rise)];
        assert!(!wait.hint(&after(GIB), Limit));
        assert!(wait.hint(&after(0), Limit));
        // An unreadable count has no shortfall
        let unknown = Wait {
            unreadable: true,
            ..docker_wait(GIB)
        };
        assert!(!unknown.hint(&rising([0]), Settled));
    }

    #[test]
    fn the_rise_line_reads_right() {
        let wait = docker_wait(2 * GIB);
        let at = |seconds: f64, rise: i64| {
            (
                Duration::from_secs_f64(seconds),
                BASE.checked_add_signed(rise).unwrap(),
            )
        };
        let gib = |n: f64| (n * GIB as f64) as i64;
        assert_eq!(
            wait.rise_line(at(14.9, gib(1.5))),
            "Docker's prunes reclaimed 2.00 GiB by Docker's count; free space rose 1.50 GiB, measured 14 s after the prunes"
        );
        assert_eq!(
            wait.rise_line(at(30.0, -313 * MIB as i64)),
            "Docker's prunes reclaimed 2.00 GiB by Docker's count; free space fell 313.00 MiB, measured 30 s after the prunes"
        );
        let thinned = thinned_wait(2 * GIB, 5 * GIB);
        assert_eq!(
            thinned.rise_line(at(15.0, gib(7.4))),
            "Docker's prunes reclaimed 2.00 GiB by Docker's count; with thinning, free space rose 7.40 GiB, measured 15 s after the prunes"
        );
        let partly = Wait {
            unreadable: true,
            ..docker_wait(gib(1.12) as u64)
        };
        assert_eq!(
            partly.rise_line(at(0.2, gib(1.0))),
            "Docker's prunes reclaimed 1.12 GiB by Docker's count, plus an amount mclean could not read; free space rose 1.00 GiB, measured 0 s after the prunes"
        );
        let unknown = Wait {
            unreadable: true,
            ..docker_wait(0)
        };
        assert_eq!(
            unknown.rise_line(at(30.0, 0)),
            "Docker's prunes reclaimed an amount mclean could not read; free space rose 0 B, measured 30 s after the prunes"
        );
        let pinned = Wait::new(Some(BASE), &outcome_with(GIB, true, 0), false, true);
        assert_eq!(
            pinned,
            Err(Some(
                "Docker's prunes reclaimed 1.00 GiB by Docker's count, plus an amount mclean could not read; not waited for: local snapshots of / hold Docker's older data until they are thinned"
                    .to_string()
            ))
        );
    }

    #[test]
    fn wait_for_docker_polls_until_it_ends() {
        let ms = Duration::from_millis;
        let wait = docker_wait(GIB);
        // df took 30 ms, and the samples come late: each pause is until first + n s
        let canned = [
            (ms(30), BASE),
            (ms(1_090), BASE + GIB / 2),
            (ms(2_050), BASE + GIB),
            (ms(3_040), BASE + GIB),
        ];
        let mut answers = canned.iter().copied();
        let mut pauses = Vec::new();
        let ended = wait_for_docker(
            &wait,
            || Ok(answers.next().unwrap()),
            |due| pauses.push(due),
        );
        assert_eq!(ended, Ok((WaitEnd::Reached, canned[..3].to_vec())));
        assert_eq!(pauses, [ms(1_030), ms(2_030)]);
        // A df error ends it with that error
        let mut answers = [Ok((ms(30), BASE)), Err("df failed".to_string())].into_iter();
        let mut pauses = Vec::new();
        let ended = wait_for_docker(&wait, || answers.next().unwrap(), |due| pauses.push(due));
        assert_eq!(ended, Err("df failed".to_string()));
        assert_eq!(pauses, [ms(1_030)]);
    }

    #[test]
    fn snapshot_names_follow_the_header() {
        let listed = "\
Snapshots for disk /:
com.apple.TimeMachine.2026-10-31-140138.local
com.apple.TimeMachine.2026-10-31-150200.local
";
        let names = [
            "com.apple.TimeMachine.2026-10-31-140138.local",
            "com.apple.TimeMachine.2026-10-31-150200.local",
        ];
        assert_eq!(snapshot_names(listed), names);
        assert!(snapshot_names("Snapshots for disk /:\n").is_empty());
        assert!(snapshot_names("").is_empty());
    }

    #[test]
    fn a_dataless_snapshot_holds_no_files() {
        let names = [
            "com.apple.TimeMachine.2026-10-31-150200.local".to_string(),
            "com.apple.TimeMachine.2026-10-17-090000.local (dataless)".to_string(),
        ];
        assert_eq!(snapshots_holding_files(&names), 1);
        assert_eq!(snapshots_holding_files(&[]), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn thinning_needs_the_startup_volume() {
        assert!(on_startup_volume(Path::new("/")));
        assert!(!on_startup_volume(Path::new("/dev")));
        assert!(!on_startup_volume(Path::new("/no/such/directory")));
    }

    #[test]
    fn sizes_print_in_binary_units() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "1.50 KiB");
        assert_eq!(format_size(5 << 20), "5.00 MiB");
        assert_eq!(format_size(3 << 29), "1.50 GiB");
        assert_eq!(format_size(3 << 40), "3072.00 GiB");
    }

    #[test]
    fn sizes_are_allocated_blocks_and_each_hard_link_counts_once() {
        let root = scratch("sizes");
        let (old, now) = (cutoff() - DAY, SystemTime::now());
        // A log folder with no old file takes no place in the plan's list of folders
        put(&root.join("a/logs/devnet/today.2026-10-31"), 1, now);
        // A sparse 1 GiB file occupies next to nothing
        put(&root.join("sparse/Cargo.toml"), 1, now);
        let sparse = root.join("sparse/target/debug/big");
        put(&sparse, 0, now);
        fs::File::options()
            .write(true)
            .open(&sparse)
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        // Two links inside one target (deps and incremental) free their blocks once
        put(&root.join("app/Cargo.toml"), 1, now);
        let deps = root.join("app/target/debug/deps/x.o");
        put(&deps, 50_000, now);
        let incremental = root.join("app/target/debug/incremental/x.o");
        fs::create_dir_all(incremental.parent().unwrap()).unwrap();
        fs::hard_link(&deps, &incremental).unwrap();
        // A node_modules file linked to a store outside the plan frees nothing, nor does an old
        // log linked to a file outside its folder
        put(&root.join("web/package.json"), 1, now);
        let store = root.join("store/pkg.js");
        put(&store, 50_000, now);
        let module = root.join("web/node_modules/pkg.js");
        fs::create_dir_all(module.parent().unwrap()).unwrap();
        fs::hard_link(&store, &module).unwrap();
        let log = root.join("svc/logs/devnet/linked.2023-01-01");
        put(&log, 50_000, old);
        fs::hard_link(&log, root.join("svc/kept-copy")).unwrap();
        // Three links, two in one target and one outside it, free nothing
        put(&root.join("three/Cargo.toml"), 1, now);
        let three_a = root.join("three/target/a.o");
        let three_b = root.join("three/target/b.o");
        put(&three_a, 50_000, now);
        fs::hard_link(&three_a, &three_b).unwrap();
        fs::hard_link(&three_a, root.join("three-copy")).unwrap();
        // One file linked across two targets counts once, on the first
        put(&root.join("x1/Cargo.toml"), 1, now);
        put(&root.join("x2/Cargo.toml"), 1, now);
        let across = root.join("x1/target/s.o");
        put(&across, 50_000, now);
        fs::create_dir_all(root.join("x2/target")).unwrap();
        fs::hard_link(&across, root.join("x2/target/s.o")).unwrap();
        // Two old logs linked to each other count once, on the first
        let log_a = root.join("z/logs/mainnet/a.2023-01-01");
        put(&log_a, 50_000, old);
        fs::hard_link(&log_a, root.join("z/logs/mainnet/b.2023-01-01")).unwrap();

        let plan = scan(&root);

        let size = |path: &str| {
            let dir = plan.dirs.iter().find(|dir| dir.path == root.join(path));
            dir.unwrap().size
        };
        assert!(
            size("sparse/target") < 1 << 20,
            "a sparse file counts its length"
        );
        let file = du(&deps);
        let app = du(&root.join("app/target"));
        assert_eq!(
            size("app/target"),
            app - file,
            "the second link counted again"
        );
        let modules = du(&root.join("web/node_modules"));
        assert_eq!(size("web/node_modules"), modules - du(&module));
        let three = du(&root.join("three/target"));
        assert_eq!(size("three/target"), three - 2 * du(&three_a));
        assert_eq!(size("x1/target"), du(&root.join("x1/target")));
        let second = du(&root.join("x2/target"));
        assert_eq!(size("x2/target"), second - du(&across));
        let folder = |path: &str| {
            let found = plan.logs.iter().find(|l| l.path == root.join(path));
            found.unwrap()
        };
        assert_eq!(folder("svc/logs/devnet").size(), 0);
        let linked = folder("z/logs/mainnet");
        assert_eq!(linked.files[0].size, du(&log_a));
        assert_eq!(linked.files[1].size, 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_this_machines_docker_sockets_count_as_local() {
        let home = Path::new("/Users/me");
        let desktop = "unix:///Users/me/.docker/run/docker.sock";
        assert_eq!(
            local_context(&format!("desktop-linux {desktop}\n"), home),
            Ok(("desktop-linux", desktop))
        );
        let system = "unix:///var/run/docker.sock";
        assert_eq!(
            local_context(&format!("default {system}"), home),
            Ok(("default", system))
        );
        let refused = [
            "prod tcp://10.0.0.5:2376",
            "c ssh://me@host",
            "c unix:///tmp/prod.sock",
            "c unix:///Users/me/.docker/cloud/engine.sock",
            "c unix:///Users/other/.docker/run/docker.sock",
            "c http://unix:///var/run/docker.sock",
            "name",
            "name ",
            "",
        ];
        for bad in refused {
            assert!(local_context(bad, home).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn docker_prunes_keep_volumes_and_name_the_builder() {
        let [system, builder] = prune_args("desktop-linux");
        let context = ["--context", "desktop-linux"];
        assert_eq!(
            system,
            [&context[..], &["system", "prune", "-a", "-f"]].concat()
        );
        let prune = ["builder", "prune", "-a", "-f", "--builder", "desktop-linux"];
        assert_eq!(builder, [&context[..], &prune].concat());
        assert!(!system.contains(&"--volumes") && !builder.contains(&"--volumes"));
    }

    #[test]
    fn a_name_cannot_draw_on_the_terminal() {
        let name = "x\u{1b}[2J\nfake\u{9b}\u{202e}\u{61c}\r\tПривет";
        assert_eq!(
            printable(format_args!("Remove: {name}")),
            "Remove: x\\u{1b}[2J\\nfake\\u{9b}\\u{202e}\\u{61c}\\r\tПривет"
        );
        assert_eq!(printable(format_args!("плain 1.2GB")), "плain 1.2GB");
    }

    #[test]
    fn an_error_keeps_its_first_line_and_a_count() {
        assert_eq!(first_line("a\nb\nc\n"), "a (and 2 more lines)");
        assert_eq!(first_line("a\n"), "a");
        assert_eq!(first_line(""), "no message");
    }

    #[test]
    fn a_command_returns_its_output_or_says_why_not() {
        let limit = Duration::from_secs(20);
        let printed = run("sh", &["-c", "echo hello"], limit);
        assert_eq!(printed, Ok("hello\n".to_string()));
        let in_parts = run("sh", &["-c", "echo first; sleep 0.2; echo second"], limit);
        assert_eq!(in_parts, Ok("first\nsecond\n".to_string()));
        let failed = run("sh", &["-c", "echo nope >&2; exit 3"], limit).unwrap_err();
        assert!(failed.contains("nope"), "{failed}");
        let missing = run("mclean-no-such-program", &[], limit);
        assert_eq!(missing, Err("mclean-no-such-program not found".to_string()));
    }

    #[test]
    fn a_stuck_command_is_stopped_at_its_limit() {
        let started = Instant::now();
        let stuck = run("sh", &["-c", "exec sleep 30"], Duration::from_millis(200));
        assert!(stuck.unwrap_err().contains("no answer"));
        // A child of its own that keeps the pipes open costs only the grace period
        let left = run(
            "sh",
            &["-c", "echo kept; sleep 30 & exit 0"],
            Duration::from_secs(20),
        );
        assert_eq!(left, Ok("kept\n".to_string()));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_help_fits_100_columns() {
        for line in USAGE.lines() {
            assert!(line.chars().count() <= 96, "too wide: {line:?}");
        }
    }

    #[test]
    fn the_help_states_the_log_age() {
        let age = format!("older than {LOG_MAX_AGE_DAYS} days");
        assert!(USAGE.contains(&age));
    }

    #[test]
    fn the_help_describes_info() {
        assert!(USAGE.contains("\n       mclean info [--all]\n"));
        assert!(USAGE.contains("It removes\nand changes nothing"));
        assert!(USAGE.contains("\n      --all      With info: "));
        assert!(USAGE.contains("(info: the home folder)"));
    }

    #[test]
    fn the_help_says_what_fast_keeps() {
        assert!(USAGE.starts_with("Usage: mclean [-n | --dry-run] [-y | --yes] [--fast]\n"));
        assert!(USAGE.contains("node_modules (not with --fast)"));
        let option = concat!(
            "\n      --fast     Keep node_modules unscanned, ",
            "except in a .next, target or log folder it cleans\n"
        );
        assert!(USAGE.contains(option));
        assert!(USAGE.contains("with any .git or node_modules inside it"));
    }

    thread_local! {
        // The user database's answer in a test, and how many times it was asked
        static THEIRS: Cell<Option<PathBuf>> = const { Cell::new(None) };
        static LOOKUPS: Cell<u32> = const { Cell::new(0) };
    }

    fn theirs_home(_: u32) -> Option<PathBuf> {
        LOOKUPS.set(LOOKUPS.get() + 1);
        let home = THEIRS.take();
        THEIRS.set(home.clone());
        home
    }

    #[test]
    fn the_scan_leaves_the_home_caches_and_programs_data_alone() {
        let root = fs::canonicalize(scratch("scan-home")).unwrap();
        let home = root.join("me");
        let now = SystemTime::now();
        for dir in [
            "proj",
            ".config/tool",
            "Library/x",
            "go/pkg/mod/m@v1",
            "proj/.mclean-removing-1-0",
            "proj/sub/.mclean-removing-2-0",
        ] {
            put(&home.join(dir).join("package.json"), 10, now);
            put(&home.join(dir).join("node_modules/x"), 10, now);
        }
        let avoid = || Avoid::new(Some(&home));
        let planned = |plan: &Plan| -> Vec<PathBuf> {
            let mut found: Vec<PathBuf> = plan.dirs.iter().map(|dir| dir.path.clone()).collect();
            found.sort();
            found
        };
        // From the home folder or above it: only the project's
        for start in [&home, &root] {
            let plan = plan_cleanup(start, cutoff(), Modules::Remove, avoid());
            assert_eq!(planned(&plan), [home.join("proj/node_modules")]);
            assert_eq!(plan.passed_homes, std::slice::from_ref(&home));
            assert_eq!(plan.held, None);
        }
        // Started in a hidden folder or ~/Library: what is in no git checkout stays
        for folder in [".config", ".config/tool", "Library/x"] {
            let plan = plan_cleanup(&home.join(folder), cutoff(), Modules::Remove, avoid());
            assert!(plan.dirs.is_empty(), "{folder}");
            assert!(plan.passed_homes.is_empty());
            let data = home.join(folder.split('/').next().unwrap());
            assert_eq!(plan.data, Some(data));
        }
        let plan = plan_cleanup(&home.join("go"), cutoff(), Modules::Remove, avoid());
        assert!(plan.dirs.is_empty());
        // Without a home folder, only the folders set aside are left alone
        let plan = plan_cleanup(&home, cutoff(), Modules::Remove, Avoid::default());
        let expected = [
            home.join(".config/tool/node_modules"),
            home.join("Library/x/node_modules"),
            home.join("go/pkg/mod/m@v1/node_modules"),
            home.join("proj/node_modules"),
        ];
        assert_eq!(planned(&plan), expected);
        assert!(plan.passed_homes.is_empty());
        // A start in a home cache, or in a folder set aside, plans nothing and says why
        let start = home.join("go/pkg/mod/m@v1");
        for modules in [Modules::Remove, Modules::Keep] {
            let plan = plan_cleanup(&start.join("node_modules"), cutoff(), modules, avoid());
            assert!(plan.dirs.is_empty() && plan.kept_modules == 0);
            let held = format!(
                "{} is in the home cache {}, which the home caches below cover",
                start.join("node_modules").display(),
                home.join("go/pkg/mod").display()
            );
            assert_eq!(plan.held, Some(held));
        }
        let aside = home.join("proj/.mclean-removing-1-0");
        let plan = plan_cleanup(&aside, cutoff(), Modules::Remove, Avoid::default());
        assert!(plan.dirs.is_empty());
        let held = format!(
            "{} is in {}, which an mclean run set aside to delete",
            aside.display(),
            aside.display()
        );
        assert_eq!(plan.held, Some(held));
        // The home folder is told by its device and inode, not its name
        let other = root.join("other/me");
        fs::create_dir_all(&other).unwrap();
        let lstat = |path: &Path| fs::symlink_metadata(path).unwrap();
        assert_eq!(avoid().home_at(&lstat(&home)), Some(home.as_path()));
        assert_eq!(avoid().home_at(&lstat(&other)), None);
        assert_eq!(Avoid::default().home_at(&lstat(&home)), None);

        // Run as root, HOME is root's: the home folder of a folder's owner is left alone too, its
        // caches as well. Their folders here are the test's: the user database's answer for the
        // test's user is given, as the lookup would.
        let theirs = root.join("theirs");
        for dir in [".config/x", "Library/x", "go/pkg/mod/m@v1", "proj"] {
            put(&theirs.join(dir).join("package.json"), 10, now);
            put(&theirs.join(dir).join("node_modules/x"), 10, now);
        }
        let me = lstat(&theirs).uid();
        THEIRS.set(Some(theirs.clone()));
        let as_root = |home: Option<&Path>| Avoid {
            database: theirs_home,
            ..Avoid::new(home)
        };
        LOOKUPS.set(0);
        let plan = plan_cleanup(&root, cutoff(), Modules::Remove, as_root(Some(&home)));
        // Once per owner: the test's user, and root's for the folders above
        let owners: std::collections::HashSet<u32> =
            root.ancestors().map(|folder| lstat(folder).uid()).collect();
        assert_eq!(LOOKUPS.get(), owners.len() as u32);
        let expected = [
            home.join("proj/node_modules"),
            theirs.join("proj/node_modules"),
        ];
        assert_eq!(planned(&plan), expected);
        let mut passed = plan.passed_homes.clone();
        passed.sort();
        assert_eq!(passed, [home.clone(), theirs.clone()]);
        // A cache of a home folder the caches step does not clean is told apart, with HOME unset
        // too: the home folders above the start are looked up first
        let start = theirs.join("go/pkg/mod/m@v1");
        for home in [Some(home.as_path()), None] {
            let mut avoid = as_root(home);
            let held = avoid.holding(&start);
            let expected = format!(
                "{} is in the home cache {}, which only a run with HOME={} cleans",
                start.display(),
                theirs.join("go/pkg/mod").display(),
                theirs.display()
            );
            assert_eq!(held, Some(expected));
            assert_eq!(avoid.owners.get(&me), Some(&folder_id(&theirs)));
        }
        // The user database's home counts only as a folder its user owns, by its real path
        let link = root.join("link");
        std::os::unix::fs::symlink(&theirs, &link).unwrap();
        assert_eq!(owned_home(me, Some(link)), Some(theirs.clone()));
        assert_eq!(owned_home(me.wrapping_add(1), Some(theirs.clone())), None);
        assert_eq!(owned_home(me, Some(root.join("nowhere"))), None);
        assert_eq!(owned_home(me, None), None);
        // This user's home folder in the user database is found by its owner
        let user = database_home(me).unwrap();
        assert!(user.is_absolute() && user.is_dir(), "{}", user.display());
        let real = fs::canonicalize(&user).unwrap();
        let mut avoid = Avoid::default();
        assert_eq!(avoid.home_at(&lstat(&real)), Some(real.as_path()));
        assert_eq!(avoid.home_at(&lstat(&theirs)), None);
        fs::remove_dir_all(root).unwrap();
    }

    pub(crate) const CARGO_TAG: &str = "\
Signature: 8a477f597d28d172789f06886806bc55
# This file is a cache directory tag created by cargo.
# For information about cache directory tags see https://bford.info/cachedir/
";

    // A folder as Cargo makes one for a build
    pub(crate) fn put_cargo(dir: &Path) {
        let now = SystemTime::now();
        put(&dir.join(".rustc_info.json"), 10, now);
        fs::write(dir.join("CACHEDIR.TAG"), CARGO_TAG).unwrap();
        put(&dir.join("debug/.cargo-lock"), 0, now);
        put(&dir.join("debug/deps/x"), 5000, now);
    }

    // The build folders a plan removes, sorted
    fn removed(plan: &Plan) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = plan.dirs.iter().map(|dir| dir.path.clone()).collect();
        found.sort();
        found
    }

    // A project in dir with every kind of thing the scan removes: its paths in dir, build folders
    // first
    fn put_project(dir: &Path) {
        let now = SystemTime::now();
        put(&dir.join("package.json"), 10, now);
        put(&dir.join("node_modules/x"), 10, now);
        put(&dir.join(".next/x"), 10, now);
        put(&dir.join("Cargo.toml"), 10, now);
        put(&dir.join("target/x"), 10, now);
        put_key(&dir.join("cache"), "srs-fp-65536", 100);
        put(&dir.join("logs/devnet/old"), 10, cutoff() - DAY);
    }

    // How many of a project's build folders, key folders and log folders a plan removes
    fn kinds(plan: &Plan) -> (usize, usize, usize) {
        (plan.dirs.len(), plan.keys.len(), plan.logs.len())
    }

    #[test]
    fn among_programs_data_only_git_checkouts_are_cleaned() {
        let root = fs::canonicalize(scratch("data-checkouts")).unwrap();
        let home = root.join("me");
        // The home folder is a repository of its own (dotfiles): that makes nothing in it work
        fs::create_dir_all(home.join(".git")).unwrap();
        // A tool installed as a checkout, and a program's own packages
        fs::create_dir_all(home.join(".tool/.git")).unwrap();
        put_project(&home.join(".tool"));
        put_project(&home.join(".tool/sub"));
        for data in [".local/share", "Library/Caches"] {
            put_project(&home.join(data).join("program"));
            // Checkouts: a clone, a worktree, whose .git is a file, and one below another folder
            for (checkout, worktree) in [("work/a", false), ("work/b", true)] {
                let checkout = home.join(data).join(checkout);
                put_project(&checkout.join("app"));
                let git = checkout.join(".git");
                if worktree {
                    put(&git, 10, SystemTime::now());
                } else {
                    fs::create_dir(&git).unwrap();
                }
            }
        }
        // git cannot read these: it keeps the build folders, not the logs and keys
        let scan = |start: &str, modules: Modules| {
            let start = home.join(start);
            plan_cleanup(&start, cutoff(), modules, Avoid::new(Some(&home)))
        };
        for data in [".local/share", "Library/Caches"] {
            let top = home.join(data.split('/').next().unwrap());
            let work = format!("{data}/work");
            let checkout = format!("{data}/work/a");
            let inside = format!("{data}/work/b/app");
            for (start, checkouts) in [
                (top.strip_prefix(&home).unwrap().to_str().unwrap(), 2),
                (data, 2),
                (&work, 2),
                (&checkout, 1),
                (&inside, 1),
            ] {
                let plan = scan(start, Modules::Remove);
                assert_eq!(plan.data.as_ref(), Some(&top), "{start}");
                assert_eq!(plan.kept.len(), 3 * checkouts, "{start}: {:?}", plan.kept);
                let keys_and_logs = (plan.keys.len(), plan.logs.len());
                assert_eq!(keys_and_logs, (checkouts, checkouts), "{start}");
                assert!(plan.logs.iter().chain(&plan.keys).all(|folder| {
                    !folder
                        .path
                        .components()
                        .any(|part| part.as_os_str() == "program")
                }));
                // --fast counts only the user's
                let fast = scan(start, Modules::Keep);
                assert_eq!(fast.kept_modules as usize, checkouts, "{start}");
            }
            let program = scan(&format!("{data}/program"), Modules::Remove);
            assert_eq!(kinds(&program), (0, 0, 0));
            assert!(program.kept.is_empty());
        }
        for start in [".tool", ".tool/sub"] {
            let plan = scan(start, Modules::Remove);
            assert_eq!(kinds(&plan), (0, 0, 0), "{start}");
            assert!(plan.kept.is_empty(), "{start}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_home_folders_apps_and_media_are_passed_by() {
        let root = fs::canonicalize(scratch("home-media")).unwrap();
        let home = root.join("me");
        for folder in ["Applications", "Pictures", "Movies", "Music", "Documents"] {
            put_project(&home.join(folder).join("p"));
            // Below a project folder the names say nothing
            put_project(&home.join("Documents").join(folder));
        }
        let scan = |start: &Path| {
            let avoid = Avoid::new(Some(&home));
            plan_cleanup(start, cutoff(), Modules::Remove, avoid)
        };
        for start in [&home, &root] {
            let plan = scan(start);
            assert_eq!(kinds(&plan), (18, 6, 6));
            let documents = home.join("Documents");
            assert!(
                removed(&plan)
                    .iter()
                    .all(|path| path.starts_with(&documents))
            );
            assert_eq!(plan.passed_homes, std::slice::from_ref(&home));
        }
        // Started there, a project among the media is one; installed programs are not
        for folder in ["Pictures", "Movies", "Music"] {
            let plan = scan(&home.join(folder));
            assert_eq!(kinds(&plan), (3, 1, 1), "{folder}");
            assert_eq!((&plan.held, &plan.data), (&None, &None));
        }
        let apps = home.join("Applications");
        for start in [apps.clone(), apps.join("p")] {
            let plan = scan(&start);
            assert!(plan.is_empty());
            let held = format!("installed programs are in {}", apps.display());
            assert_eq!(plan.held, Some(held));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_system_folders_are_never_scanned() {
        let root = fs::canonicalize(scratch("system")).unwrap();
        // A Mac's folders below a root of the test's; opt and Library are shown from the Data
        // volume there, here they are only in it
        let left_alone = [
            "Applications/tool",
            "Library/tool",
            "System/Library/tool",
            "bin/tool",
            "cores/tool",
            "nix/store/tool",
            "opt/homebrew/lib/tool",
            "private/etc/tool",
            "private/var/tool",
            "private/var/root/tool",
            "sbin/tool",
            "usr/local/lib/tool",
            "System/Volumes/Data/opt/tool",
            "System/Volumes/Data/usr/local/tool",
        ];
        let scanned = [
            "Users/me/proj",
            "private/tmp/proj",
            "private/var/folders/ab/T/proj",
            "private/var/tmp/proj",
            "System/Volumes/Data/Users/me/proj",
            "System/Volumes/Data/private/var/folders/proj",
            // Names of system folders elsewhere
            "Users/me/opt/proj",
        ];
        for project in left_alone.iter().chain(&scanned) {
            put_project(&root.join(project));
        }
        // A temporary folder is no build folder itself
        put_cargo(&root.join("private/var/tmp"));
        let scan = |start: &Path, modules: Modules| {
            let avoid = Avoid {
                system: guards::System::below(&root),
                ..Avoid::default()
            };
            plan_cleanup(start, cutoff(), modules, avoid)
        };
        // From above
        let plan = scan(&root, Modules::Remove);
        let mut expected: Vec<PathBuf> = scanned
            .iter()
            .flat_map(|project| {
                [".next", "node_modules", "target"].map(|dir| root.join(project).join(dir))
            })
            .collect();
        expected.sort();
        assert_eq!(removed(&plan), expected);
        assert_eq!(kinds(&plan), (21, 7, 7));
        let mut passed = plan.passed_system.clone();
        passed.sort();
        let mut folders: Vec<PathBuf> = [
            "Applications",
            "Library",
            "System",
            "System/Volumes/Data/opt",
            "System/Volumes/Data/private/var",
            "System/Volumes/Data/usr",
            "bin",
            "cores",
            "nix",
            "opt",
            "private/etc",
            "private/var",
            "sbin",
            "usr",
        ]
        .iter()
        .map(|folder| root.join(folder))
        .collect();
        folders.sort();
        assert_eq!(passed, folders);
        // Started at one or inside it, in both modes
        for project in left_alone {
            let first = project.split('/').next().unwrap();
            for start in [root.join(project), root.join(project).join("node_modules")] {
                for modules in [Modules::Remove, Modules::Keep] {
                    let plan = scan(&start, modules);
                    assert!(plan.is_empty(), "{project}");
                    let held = plan.held.expect(project);
                    assert!(
                        held.starts_with("macOS and installed programs keep their files in "),
                        "{held}"
                    );
                }
            }
            if !["private", "System"].contains(&first) {
                let plan = scan(&root.join(first), Modules::Remove);
                let held = format!(
                    "macOS and installed programs keep their files in {}",
                    root.join(first).display()
                );
                assert_eq!(plan.held, Some(held));
            }
        }
        for project in scanned {
            let plan = scan(&root.join(project), Modules::Remove);
            assert_eq!(kinds(&plan), (3, 1, 1), "{project}");
            assert_eq!(plan.held, None);
        }
        // This Mac's own: known by their device and inode, whatever path names them
        let real = guards::System::below(Path::new("/"));
        for (path, folder) in [
            ("/Library/Caches", Some("/Library")),
            ("/usr/local", Some("/usr")),
            ("/private/var/db", Some("/private/var")),
            (
                "/System/Volumes/Data/Library",
                Some("/System/Volumes/Data/Library"),
            ),
            (
                "/System/Volumes/Data/usr/local",
                Some("/System/Volumes/Data/usr"),
            ),
            ("/System/Volumes/Data/Users", None),
            ("/System/Volumes/Data", None),
            ("/private/var/folders", None),
            ("/private/tmp", None),
            ("/Users", None),
            ("/", None),
        ] {
            assert_eq!(real.over(Path::new(path)), folder.map(Path::new), "{path}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    // An Avoid whose question about programs gets lsof's lines from answers, one by one, the last
    // again and again
    fn avoid_asking(answers: Vec<Result<String, String>>) -> Avoid {
        let left = RefCell::new(answers);
        Avoid {
            uses: guards::Uses::asking(None, move || {
                let mut left = left.borrow_mut();
                let lsof = if left.len() > 1 {
                    left.remove(0)
                } else {
                    left[0].clone()
                };
                Ok((String::new(), lsof?))
            }),
            ..Avoid::default()
        }
    }

    // lsof's lines for cargo building in target
    fn cargo_in(pid: u32, target: &Path) -> String {
        format!(
            "p{pid}\nccargo\nf5\nn{}/debug/.cargo-lock\n",
            target.display()
        )
    }

    #[test]
    fn a_build_folder_a_program_uses_is_left_alone() {
        let root = fs::canonicalize(scratch("in-use")).unwrap();
        let now = SystemTime::now();
        for project in ["a", "b", "c"] {
            put(&root.join(project).join("Cargo.toml"), 10, now);
            put(&root.join(project).join("target/debug/x"), 5000, now);
        }
        let targets = ["a", "b", "c"].map(|project| root.join(project).join("target"));
        // A file with one link in a target that stays frees nothing in one that goes
        fs::hard_link(targets[0].join("debug/x"), targets[1].join("debug/y")).unwrap();
        // a is in use when scanned; b's build starts by the time of the removals
        let both = format!("{}{}", cargo_in(70, &targets[0]), cargo_in(71, &targets[1]));
        for modules in [Modules::Remove, Modules::Keep] {
            let avoid = avoid_asking(vec![Ok(cargo_in(70, &targets[0])), Ok(both.clone())]);
            let plan = plan_cleanup(&root, cutoff(), modules, avoid);
            assert_eq!(removed(&plan), targets[1..]);
            assert_eq!(
                plan.dirs[0].size,
                du(&targets[1]) - du(&targets[1].join("debug/y"))
            );
            let kept = format!(
                "Keep target: {}: in use by cargo (pid 70)",
                targets[0].display()
            );
            assert_eq!(plan.kept, [kept]);
            assert_eq!((plan.in_use, plan.warnings), (1, 0));
            let outcome = execute(&plan);
            assert_eq!((outcome.in_use, outcome.warnings), (2, 0));
            assert_eq!(outcome.target_dirs.count, 1);
            assert!(targets[0].exists() && targets[1].exists() && !targets[2].exists());
            put(&targets[2].join("debug/x"), 5000, now);
        }
        // Nobody can tell: nothing goes, with one warning
        let failed = || Err("lsof not found".to_string());
        let plan = plan_cleanup(
            &root,
            cutoff(),
            Modules::Remove,
            avoid_asking(vec![failed()]),
        );
        assert!(plan.dirs.is_empty());
        assert_eq!((plan.kept.len(), plan.in_use, plan.warnings), (3, 0, 1));
        assert!(plan.kept[0].ends_with(": cannot tell which programs use it"));
        // Only by the time of the removals
        let answers = vec![Ok(String::new()), failed()];
        let plan = plan_cleanup(&root, cutoff(), Modules::Remove, avoid_asking(answers));
        assert_eq!(plan.dirs.len(), 3);
        let outcome = execute(&plan);
        assert_eq!((outcome.in_use, outcome.warnings), (0, 1));
        assert_eq!(outcome.target_dirs.count, 0);
        assert!(targets.iter().all(|target| target.join("debug/x").exists()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_build_folder_with_files_git_tracks_is_left_alone() {
        let root = fs::canonicalize(scratch("in-git")).unwrap();
        let now = SystemTime::now();
        for project in ["vendored", "plain"] {
            put_project(&root.join(project));
        }
        put(&root.join("vendored/node_modules/patched/x"), 10, now);
        guards::tests::put_repository(&root, &["vendored/node_modules/patched/x"]);
        let plan = scan(&root);
        let modules = root.join("vendored/node_modules");
        assert_eq!(kinds(&plan), (5, 2, 2));
        assert!(!removed(&plan).contains(&modules));
        let kept = format!(
            "Keep node_modules: {}: git tracks 1 file in it",
            modules.display()
        );
        assert_eq!(plan.kept, [kept]);
        assert_eq!((plan.in_use, plan.warnings), (0, 0));
        execute(&plan);
        assert!(modules.join("patched/x").exists() && modules.join("x").exists());
        assert!(!root.join("vendored/target").exists());
        assert!(!root.join("plain/node_modules").exists());
        // git cannot read the repository: the folders stay, each with a warning
        put_project(&root.join("plain"));
        fs::remove_file(root.join(".git/HEAD")).unwrap();
        let plan = scan(&root.join("plain"));
        assert_eq!(kinds(&plan), (0, 1, 1));
        assert_eq!((plan.kept.len(), plan.warnings), (3, 3));
        assert!(plan.kept[0].ends_with(": cannot tell whether git tracks files in it"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_targets_solana_keypairs_stay() {
        let root = scratch("solana");
        let now = SystemTime::now();
        let target = root.join("program/target");
        let keypair = target.join("deploy/program-keypair.json");
        let fill = || {
            put(&root.join("program/Cargo.toml"), 10, now);
            put(&target.join("debug/deps/x"), 9000, now);
            put(&target.join("CACHEDIR.TAG"), 10, now);
            put(&target.join("deploy/program.so"), 9000, now);
        };
        let outside = root.join("outside");
        put(&outside.join("f"), 10, now);
        for modules in [Modules::Remove, Modules::Keep] {
            fill();
            put(&keypair, 200, now);
            link(&outside, &target.join("link"));
            let plan = plan_cleanup(&root, cutoff(), modules, Avoid::default());
            let staying = [&target, &target.join("deploy"), &keypair]
                .map(|path| fs::symlink_metadata(path).unwrap().blocks() * 512);
            assert_eq!(plan.dirs.len(), 1);
            assert_eq!(plan.dirs[0].size, du(&target) - staying.iter().sum::<u64>());
            let kept = format!(
                "Keep 1 Solana program keypair(s) in {}: no build makes the same one again",
                target.join("deploy").display()
            );
            assert_eq!(plan.kept, std::slice::from_ref(&kept));
            let outcome = execute(&plan);
            assert_eq!(counts(&outcome.target_dirs), (1, plan.dirs[0].size));
            assert!(outcome.failures.is_empty());
            assert_eq!(listing(&target), [target.join("deploy"), keypair.clone()]);
            assert!(outside.join("f").exists());
            // Nothing else is left: nothing to plan, still said
            let plan = plan_cleanup(&root, cutoff(), modules, Avoid::default());
            assert!(plan.is_empty());
            assert_eq!(plan.kept, [kept]);
        }
        // A keypair a build made since the scan
        fs::remove_file(&keypair).unwrap();
        fill();
        let plan = scan(&root);
        assert!(plan.kept.is_empty());
        put(&keypair, 200, now);
        let outcome = execute(&plan);
        assert_eq!(outcome.target_dirs.count, 1);
        assert_eq!(listing(&target), [target.join("deploy"), keypair.clone()]);

        // What cannot be removed is a failure, and the rest goes
        fill();
        let stuck = target.join("debug/deps");
        chmod(&stuck, 0o555);
        let plan = scan(&root);
        let outcome = execute(&plan);
        chmod(&stuck, 0o755);
        if stuck.join("x").exists() {
            assert_eq!(outcome.failures.len(), 1);
            assert_eq!(outcome.target_dirs.count, 0);
            let left = du(&target.join("debug"));
            assert_eq!(outcome.target_dirs.bytes, plan.dirs[0].size - left);
            assert!(!target.join("deploy/program.so").exists());
        }
        assert!(keypair.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_build_folder_cargo_made_is_found_by_any_name() {
        let root = fs::canonicalize(scratch("told")).unwrap();
        let home = root.join("me");
        let now = SystemTime::now();
        let found = [
            "w/build",
            "w/app/out dir",
            "w/app/a*b",
            "w/app/[x]",
            "w/app/:out",
            "w/app/-n",
            "w/app/сборка",
            "w/app/.build",
            "w/app/.claude/worktrees/one/tgt",
            "w/target",
            "w/logs/build",
            "clone/out",
        ];
        for folder in found {
            put_cargo(&home.join(folder));
        }
        // One in it goes with it, and so does a project
        put_cargo(&home.join("w/build/tmp/inner"));
        put(&home.join("w/build/tmp/js/package.json"), 10, now);
        put(&home.join("w/build/tmp/js/node_modules/x"), 10, now);
        // What the scan passes by stays, whatever is in it
        let never = [
            "",
            "w/repo/.git/out",
            "lib/node_modules/tool/out",
            "Editor.app/Contents/out",
            "w/.mclean-removing-1-0/out",
            "go/pkg/mod/m@v1/out",
            "Library/x/out",
            ".config/x/out",
            "Applications/x/out",
            "w/logs/devnet/out",
        ];
        for folder in never {
            put_cargo(&home.join(folder));
        }
        put(&home.join("Editor.app/Contents/Info.plist"), 10, now);
        guards::tests::put_repository(&home.join("clone"), &["src/x"]);
        let mut expected = found.map(|folder| home.join(folder)).to_vec();
        expected.sort();
        let scan = |start: &Path, modules: Modules| {
            plan_cleanup(start, cutoff(), modules, Avoid::new(Some(&home)))
        };
        for modules in [Modules::Remove, Modules::Keep] {
            for start in [&root, &home] {
                let plan = scan(start, modules);
                assert_eq!(removed(&plan), expected);
                assert!(plan.dirs.iter().all(|dir| dir.kind == Kind::Target));
                for dir in &plan.dirs {
                    assert_eq!(dir.size, du(&dir.path), "{}", dir.path.display());
                }
                assert_eq!((plan.kept.len(), plan.warnings), (0, 0));
            }
            // A build ran in the home folder: what is in a project there is told all the same
            let plan = scan(&home.join("w"), modules);
            assert!(removed(&plan).contains(&home.join("w/build")));
            // The start itself is no build folder, and what is in it can be a part of a build
            for start in ["w/build", "w/build/tmp", "w/build/tmp/inner"] {
                let plan = scan(&home.join(start), modules);
                assert!(plan.dirs.iter().all(|dir| dir.kind == Kind::NodeModules));
                assert!(plan.kept.is_empty(), "{start}");
            }
        }
        // All of each goes, and nothing beside it
        let before = listing(&root);
        let plan = scan(&root, Modules::Keep);
        let outcome = execute(&plan);
        let bytes = plan.dirs.iter().map(|dir| dir.size).sum();
        assert_eq!(counts(&outcome.target_dirs), (found.len() as u32, bytes));
        assert!(outcome.failures.is_empty() && outcome.skipped == 0);
        let left: Vec<PathBuf> = before
            .into_iter()
            .filter(|path| !expected.iter().any(|folder| path.starts_with(folder)))
            .collect();
        assert_eq!(listing(&root), left);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_build_folder_that_holds_something_else_stays_whole() {
        let root = scratch("told-shared");
        let now = SystemTime::now();
        let shared = root.join("shared");
        put_cargo(&shared);
        put(&shared.join("notes/x"), 10, now);
        // What 2.7.0's rules would find in it stays as well
        put(&shared.join("notes/js/package.json"), 10, now);
        put(&shared.join("notes/js/node_modules/x"), 10, now);
        put(&shared.join("tmp/rs/Cargo.toml"), 10, now);
        put(&shared.join("tmp/rs/target/x"), 10, now);
        put_cargo(&shared.join("tmp/inner"));
        // By its name beside a Cargo.toml it goes, whatever is in it
        put(&root.join("app/Cargo.toml"), 10, now);
        put_cargo(&root.join("app/target"));
        put(&root.join("app/target/notes/x"), 10, now);
        for modules in [Modules::Remove, Modules::Keep] {
            let plan = plan_cleanup(&root, cutoff(), modules, Avoid::default());
            assert_eq!(removed(&plan), [root.join("app/target")]);
            let kept = format!("Keep target: {}: it also holds notes", shared.display());
            assert_eq!(plan.kept, [kept]);
            assert_eq!((plan.in_use, plan.warnings, plan.kept_modules), (0, 0, 0));
        }
        put(&shared.join("README.md"), 10, now);
        put(&shared.join("x.txt"), 10, now);
        let plan = scan(&root);
        let kept = format!(
            "Keep target: {}: it also holds README.md and 2 more",
            shared.display()
        );
        assert_eq!(plan.kept, [kept]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn around_a_build_only_names_tell_a_build_folder() {
        let root = scratch("told-around");
        let now = SystemTime::now();
        // A build ran in each, but it is a folder that was there, one without a lock, a project
        // and a worktree: what is in them can be a part of that build
        for folder in ["notes", "unlocked", "project", "worktree"] {
            let folder = root.join(folder);
            put_cargo(&folder);
            put_cargo(&folder.join("deep/er/out"));
            put(&folder.join("rs/Cargo.toml"), 10, now);
            put(&folder.join("rs/target/x"), 10, now);
        }
        fs::remove_file(root.join("notes/CACHEDIR.TAG")).unwrap();
        fs::remove_file(root.join("unlocked/debug/.cargo-lock")).unwrap();
        put(&root.join("project/Cargo.toml"), 10, now);
        put(&root.join("worktree/.git"), 10, now);
        let all = ["notes", "project", "unlocked"];
        let expected = all.map(|folder| root.join(folder).join("rs/target"));
        for modules in [Modules::Remove, Modules::Keep] {
            let plan = plan_cleanup(&root, cutoff(), modules, Avoid::default());
            assert_eq!(removed(&plan), expected);
            // git cannot read that worktree
            assert_eq!((plan.kept.len(), plan.warnings), (1, 1));
            // Nor from inside
            for start in ["notes", "notes/deep", "unlocked/deep/er"] {
                let start = root.join(start);
                let plan = plan_cleanup(&start, cutoff(), modules, Avoid::default());
                let by_name = usize::from(start.ends_with("notes"));
                assert_eq!(plan.dirs.len(), by_name, "{}", start.display());
            }
        }
        // Without a trace of a build in it, a folder's own are found
        put_cargo(&root.join("plain/elf"));
        assert!(removed(&scan(&root)).contains(&root.join("plain/elf")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn where_coding_agents_work_only_rust_build_folders_go() {
        let root = fs::canonicalize(scratch("agents")).unwrap();
        let home = root.join("me");
        let work = [
            ".claude/worktrees/one",
            ".claude-worktrees/one",
            ".codex/worktrees/one/deep",
            ".cursor/worktrees/one",
            ".gemini/antigravity/brain/one/scratch",
            ".gemini/antigravity-ide/worktrees/one",
        ];
        for place in work {
            let place = home.join(place);
            put_project(&place);
            put_cargo(&place.join("out"));
            put_project(&place.join("node_modules/tool"));
            put_cargo(&place.join("node_modules/tool/out"));
            put_cargo(&place.join("logs/devnet/out"));
            put_cargo(&place.join(".next/out"));
            put_project(&place.join("clone"));
            guards::tests::put_repository(&place.join("clone"), &["src/x"]);
        }
        // The agents' own, a checkout too, and other programs'
        let theirs = [
            ".claude/plugins/tool",
            ".claude/plugins/clone",
            ".claude/skills/a",
            ".codex/plugins/tool",
            ".cursor/extensions/tool",
            ".gemini/extensions/tool",
            ".gemini/antigravity/brain/one",
            ".gemini-old/antigravity/worktrees/one",
            ".claude.bak/worktrees/one",
            ".other/worktrees/one",
        ];
        for folder in theirs {
            put_project(&home.join(folder));
            put_cargo(&home.join(folder).join("out"));
        }
        guards::tests::put_repository(&home.join(".claude/plugins/clone"), &["src/x"]);
        // A project's own worktrees are the project's
        put_project(&home.join("w/.claude/worktrees/one"));
        put_cargo(&home.join("w/.claude/worktrees/one/out"));

        let rust = |places: &[&str]| -> Vec<PathBuf> {
            let mut found: Vec<PathBuf> = places
                .iter()
                .flat_map(|place| {
                    ["clone/target", "out", "target"].map(|dir| home.join(place).join(dir))
                })
                .collect();
            found.sort();
            found
        };
        let scan = |start: &Path, modules: Modules| {
            plan_cleanup(start, cutoff(), modules, Avoid::new(Some(&home)))
        };
        for modules in [Modules::Remove, Modules::Keep] {
            // From the home folder or above it
            for start in [&home, &root] {
                let plan = scan(start, modules);
                let (own, agents): (Vec<PathBuf>, Vec<PathBuf>) = removed(&plan)
                    .into_iter()
                    .partition(|dir| dir.starts_with(home.join("w")));
                assert_eq!(agents, rust(&work));
                let all = modules == Modules::Remove;
                assert_eq!(own.len(), if all { 4 } else { 3 });
                assert_eq!((plan.keys.len(), plan.logs.len()), (1, 1));
                assert_eq!(plan.kept_modules, u32::from(!all));
                assert!(plan.kept.is_empty(), "{:?}", plan.kept);
                assert_eq!(plan.passed_homes, std::slice::from_ref(&home));
                assert_eq!((&plan.data, &plan.held), (&None, &None));
            }
            // Among an agent's files: only below them, or from inside one down
            for (start, places) in [
                (".claude", &work[..1]),
                (".claude/worktrees", &work[..1]),
                (".claude/worktrees/one", &work[..1]),
                (".claude-worktrees", &work[1..2]),
                (".codex/worktrees/one", &work[2..3]),
                (".cursor", &work[3..4]),
                (".gemini", &work[4..]),
                (".gemini/antigravity", &work[4..5]),
                (".gemini/antigravity/brain/one", &work[4..5]),
                (".gemini/antigravity/brain/one/scratch", &work[4..5]),
                (".gemini/antigravity-ide", &work[5..]),
            ] {
                let plan = scan(&home.join(start), modules);
                assert_eq!(removed(&plan), rust(places), "{start}");
                assert_eq!((plan.keys.len(), plan.logs.len()), (0, 0), "{start}");
                assert_eq!((plan.kept_modules, plan.kept.len()), (0, 0), "{start}");
                let top = home.join(start.split('/').next().unwrap());
                assert_eq!((&plan.data, &plan.held), (&Some(top), &None), "{start}");
            }
            // In a checkout there
            let plan = scan(&home.join(work[0]).join("clone"), modules);
            assert_eq!(removed(&plan), [home.join(work[0]).join("clone/target")]);
            assert_eq!((plan.keys.len(), plan.logs.len()), (0, 0));
            // Elsewhere among an agent's files nothing is scanned, and that is said
            for start in [
                ".claude/plugins",
                ".claude/plugins/clone",
                ".codex/plugins",
                ".gemini/antigravity/brain/one/out",
            ] {
                let plan = scan(&home.join(start), modules);
                assert!(plan.is_empty() && plan.kept.is_empty(), "{start}");
                let top = home.join(start.split('/').next().unwrap());
                let held = format!(
                    "a coding agent keeps its programs and data in {}, and only its worktrees and scratch folders are cleaned",
                    top.display()
                );
                assert_eq!((plan.held, plan.data), (Some(held), None), "{start}");
            }
            // Other programs' folders go by the rule for them
            for start in [".gemini-old", ".claude.bak", ".other"] {
                let plan = scan(&home.join(start), modules);
                assert!(plan.is_empty() && plan.held.is_none(), "{start}");
                assert_eq!(plan.data, Some(home.join(start)));
            }
        }
        // An agent's folder is known by its name, without a place to work in too
        fs::remove_dir_all(home.join(".claude/worktrees")).unwrap();
        for start in [".claude", ".claude/plugins/clone"] {
            let plan = scan(&home.join(start), Modules::Remove);
            assert!(plan.is_empty() && plan.held.is_some(), "{start}");
        }
        // Never through a link
        fs::rename(home.join(".cursor"), root.join("cursor")).unwrap();
        link(&root.join("cursor"), &home.join(".cursor"));
        let plan = scan(&home, Modules::Remove);
        let linked = |dir: &PathBuf| dir.starts_with(home.join(".cursor"));
        assert!(!removed(&plan).iter().any(linked));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_work_place_a_build_ran_in_is_searched_by_name_only() {
        let root = fs::canonicalize(scratch("agents-around")).unwrap();
        let home = root.join("me");
        let place = home.join(".gemini/antigravity/brain/one/scratch");
        put_cargo(&place);
        put_cargo(&place.join("elf"));
        put(&place.join("rs/Cargo.toml"), 10, SystemTime::now());
        put(&place.join("rs/target/x"), 10, SystemTime::now());
        for start in [&home, &home.join(".gemini"), &place] {
            let avoid = Avoid::new(Some(&home));
            let plan = plan_cleanup(start, cutoff(), Modules::Remove, avoid);
            assert_eq!(removed(&plan), [place.join("rs/target")]);
        }
        // One that ran in the home folder is around none of them
        put(&home.join(".rustc_info.json"), 10, SystemTime::now());
        let other = home.join(".claude/worktrees/one/out");
        put_cargo(&other);
        for start in [&home, &home.join(".claude")] {
            let avoid = Avoid::new(Some(&home));
            let plan = plan_cleanup(start, cutoff(), Modules::Remove, avoid);
            assert!(removed(&plan).contains(&other), "{}", start.display());
        }
        fs::remove_dir_all(&other).unwrap();
        // It ran in the folder above the place
        let above = place.parent().unwrap();
        for file in [".rustc_info.json", "CACHEDIR.TAG"] {
            fs::rename(place.join(file), above.join(file)).unwrap();
        }
        for start in [&home, &home.join(".gemini"), above, &place] {
            let avoid = Avoid::new(Some(&home));
            let plan = plan_cleanup(start, cutoff(), Modules::Remove, avoid);
            assert_eq!(
                removed(&plan),
                [place.join("rs/target")],
                "{}",
                start.display()
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_home_folder_where_an_agent_works_is_still_where_it_works() {
        let root = fs::canonicalize(scratch("agents-home")).unwrap();
        let outer = root.join("outer");
        let inner = outer.join(".claude/worktrees/w/home");
        put_project(&inner.join("w"));
        put_cargo(&inner.join("w/out"));
        // What programs keep in that home folder is theirs all the same
        let theirs = [".tool", ".claude/plugins", "Library", "Applications"];
        for dir in theirs {
            put_project(&inner.join(dir).join("x"));
        }
        let plan = |home: &PathBuf, start: &Path| {
            let mut avoid = Avoid::new(Some(home));
            let id = |path: &Path| file_id(&fs::symlink_metadata(path).unwrap());
            avoid.homes = [&inner, &outer]
                .map(|home| (id(home), home.clone()))
                .to_vec();
            plan_cleanup(start, cutoff(), Modules::Remove, avoid)
        };
        for home in [&inner, &outer] {
            for start in [&inner.join("w"), &inner, &outer] {
                let plan = plan(home, start);
                let expected = [inner.join("w/out"), inner.join("w/target")];
                assert_eq!(removed(&plan), expected, "{}", start.display());
                assert_eq!((plan.keys.len(), plan.logs.len()), (0, 0));
            }
            // A checkout among them is the user's work, and an agent's: Rust build folders only
            for dir in [".tool", "Library"] {
                let checkout = inner.join(dir).join("src");
                put_project(&checkout);
                guards::tests::put_repository(&checkout, &["README"]);
                let plan = plan(home, &inner.join(dir));
                assert_eq!(removed(&plan), [checkout.join("target")], "{dir}");
                assert_eq!((plan.keys.len(), plan.logs.len()), (0, 0));
                fs::remove_dir_all(&checkout).unwrap();
            }
            // What is said not to be scanned is what the nearest agent keeps
            let place = inner.join(".claude/worktrees/z");
            put_project(&place);
            let agents = plan(home, &inner.join(".claude"));
            assert_eq!(removed(&agents), [place.join("target")]);
            assert_eq!(agents.data, Some(inner.join(".claude")));
            fs::remove_dir_all(&place).unwrap();
            for dir in theirs {
                let plan = plan(home, &inner.join(dir));
                assert!(plan.is_empty(), "{dir}: {:?}", removed(&plan));
                let held = [".claude/plugins", "Applications"].contains(&dir);
                assert_eq!(plan.held.is_some(), held, "{dir}");
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    // An Avoid whose question about programs runs act with the number of the question, from 1, and
    // gets lsof's lines from it. No answer is used twice.
    fn avoid_doing(act: impl Fn(u32) -> String + 'static) -> Avoid {
        let asked = Cell::new(0);
        let mut uses = guards::Uses::asking(None, move || {
            asked.set(asked.get() + 1);
            Ok((String::new(), act(asked.get())))
        });
        uses.recent = Duration::ZERO;
        Avoid {
            uses,
            ..Avoid::default()
        }
    }

    // The folder of put_cargo with more in it, for removals entry by entry: debug/b, debug/deps,
    // release, then Cargo's files
    fn put_told(root: &Path) -> PathBuf {
        let folder = root.join("w/out");
        put_cargo(&folder);
        put(&folder.join("debug/b"), 9000, SystemTime::now());
        put(&folder.join("release/c"), 9000, SystemTime::now());
        folder
    }

    #[test]
    fn a_told_build_folder_goes_as_long_as_no_program_uses_it() {
        let root = fs::canonicalize(scratch("told-in-use")).unwrap();
        let folder = put_told(&root);
        let all = listing(&folder);
        // In use when scanned
        let busy = cargo_in(70, &folder);
        let kept = format!(
            "Keep target: {}: in use by cargo (pid 70)",
            folder.display()
        );
        for modules in [Modules::Remove, Modules::Keep] {
            let plan = plan_cleanup(
                &root,
                cutoff(),
                modules,
                avoid_asking(vec![Ok(busy.clone())]),
            );
            assert!(plan.dirs.is_empty());
            assert_eq!((&plan.kept[..], plan.in_use), (&[kept.clone()][..], 1));
        }
        // From the question before the removal, each entry or Cargo's files on: what is left is
        // still told by Cargo's files, and goes with the next run
        let size = du(&folder);
        for from in 2..=6 {
            let busy = busy.clone();
            let avoid = avoid_doing(move |n| {
                if n < from {
                    String::new()
                } else {
                    busy.clone()
                }
            });
            let plan = plan_cleanup(&root, cutoff(), Modules::Remove, avoid);
            assert_eq!(plan.dirs[0].size, size);
            let outcome = execute(&plan);
            assert_eq!((outcome.in_use, outcome.skipped), (1, 0), "{from}");
            assert!(outcome.failures.is_empty());
            let left = du(&folder);
            assert_eq!(counts(&outcome.target_dirs), (0, size - left), "{from}");
            assert_eq!(left == size, from <= 3, "{from}");
            assert_eq!(listing(&folder) == all, from <= 3, "{from}");
            let told = guards::cargo_made(&folder);
            assert_eq!(told, CargoMade::Whole(folder.join("debug/.cargo-lock")));
            assert_eq!(removed(&scan(&root)), std::slice::from_ref(&folder));
            put_told(&root);
        }
        // Used by nobody to the end
        let plan = plan_cleanup(
            &root,
            cutoff(),
            Modules::Keep,
            avoid_doing(|_| String::new()),
        );
        let outcome = execute(&plan);
        assert_eq!(counts(&outcome.target_dirs), (1, size));
        assert_eq!(listing(&root), [root.join("w")]);
        // Nobody can tell at the removal
        put_told(&root);
        let answers = vec![Ok(String::new()), Err("lsof failed".to_string())];
        let plan = plan_cleanup(&root, cutoff(), Modules::Remove, avoid_asking(answers));
        let outcome = execute(&plan);
        assert_eq!((outcome.warnings, outcome.target_dirs.count), (1, 0));
        assert_eq!(listing(&folder), all);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_told_build_folder_that_changed_is_skipped() {
        let root = fs::canonicalize(scratch("told-changed")).unwrap();
        let aside = root.join("aside");
        fs::create_dir(&aside).unwrap();
        let folder = put_told(&root);
        let size = du(&folder);
        // What happens at the question of this number, whether something went, and what must stay
        type Change = fn(&Path, &Path);
        let note: Change = |folder, _| put(&folder.join("note"), 10, SystemTime::now());
        let checkout: Change = |folder, _| fs::create_dir(folder.join(".git")).unwrap();
        let untagged: Change = |folder, _| fs::remove_file(folder.join("CACHEDIR.TAG")).unwrap();
        let replaced: Change = |folder, aside| {
            fs::rename(folder, aside.join("out")).unwrap();
            put_cargo(folder);
        };
        let linked: Change = |folder, aside| {
            fs::rename(folder, aside.join("out")).unwrap();
            link(&aside.join("out"), folder);
        };
        let parent_linked: Change = |folder, aside| {
            let parent = folder.parent().unwrap();
            fs::rename(parent, aside.join("w")).unwrap();
            link(&aside.join("w"), parent);
        };
        for (change, stays) in [
            (note, "w/out/note"),
            (checkout, "w/out/.git"),
            (untagged, "w/out/.rustc_info.json"),
            (replaced, "w/out/debug/deps/x"),
            (linked, "aside/out/debug/.cargo-lock"),
            (parent_linked, "aside/w/out/debug/.cargo-lock"),
        ] {
            // Before the removal, between two entries and before Cargo's files go
            for at in [2, 4, 6] {
                let (to, by) = (folder.clone(), aside.clone());
                let avoid = avoid_doing(move |n| {
                    if n == at {
                        change(&to, &by);
                    }
                    String::new()
                });
                let plan = plan_cleanup(&root, cutoff(), Modules::Remove, avoid);
                assert_eq!(plan.dirs.len(), 1);
                let outcome = execute(&plan);
                assert_eq!((outcome.skipped, outcome.in_use), (1, 0), "{stays} {at}");
                assert_eq!(outcome.target_dirs.count, 0, "{stays} {at}");
                assert!(outcome.failures.is_empty(), "{stays} {at}");
                assert!(root.join(stays).exists(), "{stays} {at}");
                if at == 2 {
                    assert_eq!(outcome.target_dirs.bytes, 0, "{stays}");
                    let first = [folder.join("release/c"), aside.join("out/release/c")];
                    let whole = first.iter().any(|path| path.exists());
                    assert!(whole || stays.starts_with("w/out/debug"), "{stays}");
                }
                assert!(outcome.target_dirs.bytes < size);
                for path in [&root.join("w"), &aside.join("w"), &aside.join("out")] {
                    if path.is_symlink() {
                        fs::remove_file(path).unwrap();
                    } else if path.exists() {
                        fs::remove_dir_all(path).unwrap();
                    }
                }
                put_told(&root);
            }
        }
        // A build writes between the last entry and Cargo's files: they stay, all of them
        let to = folder.clone();
        let avoid = avoid_doing(move |n| {
            if n == 6 {
                put(&to.join("debug/late"), 10, SystemTime::now());
            }
            String::new()
        });
        let plan = plan_cleanup(&root, cutoff(), Modules::Remove, avoid);
        let outcome = execute(&plan);
        assert_eq!((outcome.skipped, outcome.target_dirs.count), (1, 0));
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        let kept = [
            "CACHEDIR.TAG",
            ".rustc_info.json",
            "debug",
            "debug/.cargo-lock",
            "debug/late",
        ];
        let mut kept = kept.map(|path| folder.join(path));
        kept.sort();
        assert_eq!(listing(&folder), kept);
        put_told(&root);
        // Gone meanwhile: nothing is counted
        let plan = scan(&root);
        fs::remove_dir_all(&folder).unwrap();
        let outcome = execute(&plan);
        assert_eq!((outcome.skipped, outcome.removed_bytes()), (1, 0));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_entry_goes_only_from_the_planned_folder() {
        let root = scratch("entry");
        let folder = put_told(&root);
        let aside = root.join("aside");
        fs::create_dir(&aside).unwrap();
        let dir = scan(&root).dirs.remove(0);
        let uses = Avoid::default().uses;
        let entry = folder.join("debug/deps");
        let changed = Err("a folder above it changed".to_string());
        // Moved away, with a link to it in its place: the folder, one above it and one in it
        for moved in [&folder, &root.join("w"), &folder.join("debug")] {
            let to = aside.join("moved");
            fs::rename(moved, &to).unwrap();
            link(&to, moved);
            assert_eq!(remove_entry(&entry, &dir, &root, &uses), changed);
            fs::remove_file(moved).unwrap();
            fs::rename(&to, moved).unwrap();
            assert!(entry.join("x").exists(), "{}", moved.display());
        }
        // Another folder at its path
        fs::rename(&folder, aside.join("out")).unwrap();
        put_cargo(&folder);
        assert_eq!(remove_entry(&entry, &dir, &root, &uses), changed);
        assert!(entry.join("x").exists());
        fs::remove_dir_all(&folder).unwrap();
        // Gone, then there again
        assert_eq!(remove_entry(&entry, &dir, &root, &uses), Ok(()));
        fs::rename(aside.join("out"), &folder).unwrap();
        assert_eq!(remove_entry(&entry, &dir, &root, &uses), Ok(()));
        assert!(!entry.exists() && folder.join("debug/b").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_told_build_folders_links_stay_unfollowed() {
        let root = scratch("told-links");
        let folder = put_told(&root);
        let outside = root.join("outside");
        put_cargo(&outside.join("w"));
        put(&outside.join("notes"), 10, SystemTime::now());
        let before = listing(&outside);
        let links = ["debug/link", "release/deps", "debug/deps/up"];
        for at in links {
            link(&outside, &folder.join(at));
        }
        // The folder of the lock is a link by the time one of the entries goes
        for at in 3..=6 {
            let (to, by) = (folder.clone(), outside.clone());
            let avoid = avoid_doing(move |n| {
                if n == at {
                    fs::rename(to.join("debug"), to.join("release-old")).unwrap();
                    link(&by.join("w/debug"), &to.join("debug"));
                }
                String::new()
            });
            let plan = plan_cleanup(&root.join("w"), cutoff(), Modules::Remove, avoid);
            let outcome = execute(&plan);
            assert_eq!(outcome.target_dirs.count, 0, "{at}");
            assert_eq!(listing(&outside), before, "{at}");
            fs::remove_dir_all(&folder).unwrap();
            put_told(&root);
            for at in links {
                link(&outside, &folder.join(at));
            }
        }
        // The folder of the lock is a link by the time Cargo's files go
        let (to, by) = (folder.clone(), outside.clone());
        let avoid = avoid_doing(move |n| {
            if n == 7 {
                fs::rename(to.join("debug"), to.join("release-old")).unwrap();
                link(&by.join("w/debug"), &to.join("debug"));
            }
            String::new()
        });
        let plan = plan_cleanup(&root.join("w"), cutoff(), Modules::Remove, avoid);
        let outcome = execute(&plan);
        assert_eq!((outcome.skipped, outcome.target_dirs.count), (1, 0));
        assert_eq!(listing(&outside), before);
        assert!(folder.join("CACHEDIR.TAG").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_told_build_folder_keeps_its_keypairs_and_tracked_files() {
        let root = fs::canonicalize(scratch("told-kept")).unwrap();
        let now = SystemTime::now();
        let folder = put_told(&root);
        let keypair = folder.join("deploy/program-keypair.json");
        put(&keypair, 200, now);
        put(&folder.join("deploy/program.so"), 9000, now);
        for modules in [Modules::Remove, Modules::Keep] {
            let plan = plan_cleanup(&root, cutoff(), modules, Avoid::default());
            assert_eq!(removed(&plan), std::slice::from_ref(&folder));
            let kept = format!(
                "Keep 1 Solana program keypair(s) in {}: no build makes the same one again",
                folder.join("deploy").display()
            );
            assert_eq!(plan.kept, [kept]);
            let staying = guards::staying(&folder, &[keypair.clone(), folder.join("CACHEDIR.TAG")]);
            assert_eq!(plan.dirs[0].size, du(&folder) - staying);
            let outcome = execute(&plan);
            assert_eq!(counts(&outcome.target_dirs), (1, plan.dirs[0].size));
            let tag = folder.join("CACHEDIR.TAG");
            assert_eq!(
                listing(&folder),
                [tag, folder.join("deploy"), keypair.clone()]
            );
            assert!(outcome.failures.is_empty() && outcome.skipped == 0);
            put_told(&root);
            put(&folder.join("deploy/program.so"), 9000, now);
        }
        // One a build made since the scan, while the removals run
        fs::remove_file(&keypair).unwrap();
        let made = keypair.clone();
        let avoid = avoid_doing(move |n| {
            if n == 2 {
                put(&made, 200, SystemTime::now());
            }
            String::new()
        });
        let plan = plan_cleanup(&root, cutoff(), Modules::Remove, avoid);
        assert!(plan.kept.is_empty());
        assert_eq!(execute(&plan).target_dirs.count, 1);
        let tag = folder.join("CACHEDIR.TAG");
        assert_eq!(listing(&folder), [tag, folder.join("deploy"), keypair]);

        // Files git tracks in it
        fs::remove_dir_all(&folder).unwrap();
        let folder = root.join("w/:out");
        put_cargo(&folder);
        guards::tests::put_repository(&root.join("w"), &[":out/debug/deps/x"]);
        let plan = scan(&root);
        let kept = format!("Keep target: {}: git tracks 1 file in it", folder.display());
        assert_eq!((plan.dirs.len(), &plan.kept[..]), (0, &[kept][..]));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_told_build_folder_keeps_the_keypairs_of_all_in_it() {
        let root = fs::canonicalize(scratch("told-keypairs")).unwrap();
        let now = SystemTime::now();
        let folder = put_told(&root);
        let fill = || {
            // Another build folder in it, and a project with its own, both of a Solana program
            put_cargo(&folder.join("solana"));
            put(&folder.join("solana/deploy/a.so"), 9000, now);
            put(&folder.join("tmp/prog/Cargo.toml"), 10, now);
            put(&folder.join("tmp/prog/target/debug/x"), 9000, now);
        };
        fill();
        let keypairs = [
            folder.join("solana/deploy/a-keypair.json"),
            folder.join("solana/deploy/b-keypair.json"),
            folder.join("tmp/prog/target/deploy/c-keypair.json"),
        ];
        for keypair in &keypairs {
            put(keypair, 200, now);
        }
        // Not one: no deploy folder's
        put(&folder.join("tmp/d-keypair.json"), 200, now);
        let mut left: Vec<PathBuf> = keypairs.to_vec();
        for path in [
            "solana",
            "solana/deploy",
            "tmp",
            "tmp/prog",
            "tmp/prog/target",
        ] {
            left.push(folder.join(path));
        }
        left.push(folder.join("tmp/prog/target/deploy"));
        left.push(folder.join("CACHEDIR.TAG"));
        left.push(folder.join("solana/CACHEDIR.TAG"));
        left.sort();
        for modules in [Modules::Remove, Modules::Keep] {
            let plan = plan_cleanup(&root, cutoff(), modules, Avoid::default());
            assert_eq!(removed(&plan), std::slice::from_ref(&folder));
            let keep = |count: u32, deploy: &str| {
                format!(
                    "Keep {count} Solana program keypair(s) in {}: no build makes the same one again",
                    folder.join(deploy).display()
                )
            };
            let kept = [keep(2, "solana/deploy"), keep(1, "tmp/prog/target/deploy")];
            assert_eq!(plan.kept, kept);
            let before = du(&folder);
            let outcome = execute(&plan);
            assert_eq!(listing(&folder), left);
            assert!(outcome.failures.is_empty() && outcome.skipped == 0);
            let freed = before - du(&folder);
            assert_eq!(counts(&outcome.target_dirs), (1, freed));
            assert_eq!(plan.dirs[0].size, freed);
            // Nothing more to plan, until a build runs in it again: then it is told once more
            let plan = plan_cleanup(&root, cutoff(), modules, Avoid::default());
            assert!(plan.is_empty(), "{:?}", removed(&plan));
            // As Cargo builds in a folder that is there: with no new tag. Also in the outer one alone.
            for file in [".rustc_info.json", "debug/.cargo-lock"] {
                put(&folder.join(file), 10, now);
            }
            let plan = plan_cleanup(&root, cutoff(), modules, Avoid::default());
            assert_eq!(removed(&plan), std::slice::from_ref(&folder));
            assert_eq!(plan.kept, kept);
            put_told(&root);
            fill();
        }
        // One made after the folder was listed, before the entry with it goes: it stays, and the
        // next run keeps it by the rule
        for keypair in &keypairs {
            fs::remove_file(keypair).unwrap();
        }
        for at in 3..=7 {
            let made = keypairs[0].clone();
            let avoid = avoid_doing(move |n| {
                if n == at {
                    put(&made, 200, SystemTime::now());
                }
                String::new()
            });
            let plan = plan_cleanup(&root, cutoff(), Modules::Remove, avoid);
            let outcome = execute(&plan);
            assert!(keypairs[0].exists(), "{at}");
            assert!(outcome.failures.is_empty(), "{at}: {:?}", outcome.failures);
            assert_eq!((outcome.skipped, outcome.target_dirs.count), (1, 0), "{at}");
            assert_eq!(removed(&scan(&root)), std::slice::from_ref(&folder), "{at}");
            fs::remove_file(&keypairs[0]).unwrap();
            put_told(&root);
            fill();
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_project_in_a_told_build_folder_keeps_it() {
        let root = scratch("told-project");
        let now = SystemTime::now();
        let folder = put_told(&root);
        // Built into its own folder, so with a lock one folder down
        put(&folder.join("gen/debug/.cargo-lock"), 0, now);
        put(&folder.join("gen/src/main.rs"), 10, now);
        put(&folder.join("gen/Cargo.toml"), 10, now);
        // Notes someone built beside
        put_cargo(&folder.join("r5"));
        put(&folder.join("r5/NOTES.md"), 10, now);
        for modules in [Modules::Remove, Modules::Keep] {
            let plan = plan_cleanup(&root, cutoff(), modules, Avoid::default());
            assert!(plan.dirs.is_empty());
            let kept = format!(
                "Keep target: {}: it also holds gen and 1 more",
                folder.display()
            );
            assert_eq!(plan.kept, [kept]);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn what_someone_else_does_to_a_told_build_folder_is_not_counted() {
        let root = fs::canonicalize(scratch("told-count")).unwrap();
        let folder = put_told(&root);
        let aside = root.join("aside");
        type Change = fn(&Path, &Path);
        let moved: Change = |folder, aside| fs::rename(folder, aside).unwrap();
        let removed_all: Change = |folder, _| fs::remove_dir_all(folder).unwrap();
        for change in [moved, removed_all] {
            for at in 3..=6 {
                let (to, by) = (folder.clone(), aside.clone());
                let avoid = avoid_doing(move |n| {
                    if n == at {
                        change(&to, &by);
                    }
                    String::new()
                });
                let plan = plan_cleanup(&root, cutoff(), Modules::Remove, avoid);
                let outcome = execute(&plan);
                assert_eq!((outcome.skipped, outcome.removed_bytes()), (1, 0), "{at}");
                assert!(outcome.failures.is_empty(), "{at}");
                let _ = fs::remove_dir_all(&aside);
                put_told(&root);
            }
        }
        // Nor a part of it, if it is used before anything went
        let (to, busy) = (folder.clone(), cargo_in(70, &folder));
        let avoid = avoid_doing(move |n| {
            if n < 3 {
                return String::new();
            }
            let _ = fs::remove_dir_all(to.join("release"));
            busy.clone()
        });
        let outcome = execute(&plan_cleanup(&root, cutoff(), Modules::Remove, avoid));
        assert_eq!((outcome.in_use, outcome.removed_bytes()), (1, 0));
        assert!(folder.join("debug/b").exists() && !folder.join("release").exists());
        put_told(&root);
        // A part of it that is gone by its turn is no failure
        let to = folder.clone();
        let avoid = avoid_doing(move |n| {
            if n == 3 {
                fs::remove_dir_all(to.join("debug/deps")).unwrap();
            }
            String::new()
        });
        let plan = plan_cleanup(&root, cutoff(), Modules::Remove, avoid);
        let outcome = execute(&plan);
        assert_eq!((outcome.target_dirs.count, outcome.failures.len()), (1, 0));
        assert!(!folder.exists());
        // Two folders with one file, in use before anything went: nothing did
        put_told(&root);
        let two = root.join("w/two");
        put_cargo(&two);
        fs::hard_link(folder.join("release/c"), two.join("debug/c")).unwrap();
        let busy = format!("{}{}", cargo_in(70, &folder), cargo_in(71, &two));
        let avoid = avoid_doing(move |n| if n < 3 { String::new() } else { busy.clone() });
        let plan = plan_cleanup(&root, cutoff(), Modules::Remove, avoid);
        let before = listing(&root);
        let outcome = execute(&plan);
        assert_eq!((outcome.in_use, outcome.removed_bytes()), (2, 0));
        assert_eq!(listing(&root), before);
        // The deploy folder of a target told by its name, moved away with its keypairs meanwhile
        put(&root.join("app/Cargo.toml"), 10, SystemTime::now());
        let target = root.join("app/target");
        put(&target.join("debug/x"), 9000, SystemTime::now());
        put(&target.join("deploy/p.so"), 9000, SystemTime::now());
        put(
            &target.join("deploy/p-keypair.json"),
            200,
            SystemTime::now(),
        );
        let plan = scan(&root.join("app"));
        let contents = guards::beside_keypairs(&target).unwrap().unwrap();
        fs::rename(target.join("deploy"), root.join("app/saved")).unwrap();
        let mut outcome = Outcome::default();
        remove_beside_keypairs(
            &plan.dirs[0],
            &root.join("app"),
            &plan.avoid.uses,
            &contents,
            &mut outcome,
        );
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(counts(&outcome.target_dirs), (1, plan.dirs[0].size));
        fs::remove_dir_all(root).unwrap();
    }

    // What came into a folder while it was removed, which is why the first try failed, is not
    // removed by the second. Here a folder nobody can write to makes it fail.
    #[test]
    fn the_second_try_asks_again() {
        let root = fs::canonicalize(scratch("second-try")).unwrap();
        let now = SystemTime::now();
        put(&root.join("app/Cargo.toml"), 10, now);
        let (named, told) = (root.join("app/target"), root.join("w/out"));
        for (folder, at) in [(&named, 3), (&told, 6)] {
            for used in [false, true] {
                put_told(&root);
                put(&folder.join("release/stuck/x"), 9000, now);
                chmod(&folder.join("release/stuck"), 0o555);
                let new = if used {
                    "release/new"
                } else {
                    "deploy/a-keypair.json"
                };
                let new = match folder == &told {
                    true => folder.join("release").join(new),
                    false => folder.join(new),
                };
                let (made, busy) = (new.clone(), cargo_in(70, folder));
                // Asked before the preview, each removal and, after the first try, the second
                let avoid = avoid_doing(move |n| {
                    if n != at {
                        return String::new();
                    }
                    put(&made, 200, SystemTime::now());
                    if used { busy.clone() } else { String::new() }
                });
                let start = folder.parent().unwrap();
                let plan = plan_cleanup(start, cutoff(), Modules::Remove, avoid);
                assert_eq!(removed(&plan), std::slice::from_ref(folder));
                let before = du(folder);
                let outcome = execute(&plan);
                chmod(&folder.join("release/stuck"), 0o755);
                // root can write to it
                if folder.join("release/stuck/x").exists() {
                    assert!(new.exists(), "{}: {used}", folder.display());
                    assert_eq!(outcome.target_dirs.count, 0);
                    let freed = before - (du(folder) - du(&new));
                    let claimed = outcome.target_dirs.bytes;
                    assert!(claimed <= freed, "{claimed} of {freed}");
                }
                fs::remove_dir_all(folder).unwrap();
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    // Someone puts another folder in the place of an entry, or of a folder above it, while it goes
    #[test]
    fn the_second_try_is_at_the_same_folder() {
        for above in [false, true] {
            let root = fs::canonicalize(scratch(&format!("second-{above}"))).unwrap();
            let (folder, aside) = (put_told(&root), root.join("aside"));
            let entry = folder.join("tmp");
            put(&entry.join("stuck/x"), 9000, SystemTime::now());
            chmod(&entry.join("stuck"), 0o555);
            let dir = scan(&root).dirs.remove(0);
            let (at, to, by) = (entry.clone(), folder.clone(), aside.clone());
            let avoid = avoid_doing(move |_| {
                if above {
                    fs::rename(&to, &by).unwrap();
                    link(&by, &to);
                } else {
                    fs::rename(&at, &by).unwrap();
                }
                put(&at.join("new"), 10, SystemTime::now());
                String::new()
            });
            let said = remove_entry(&entry, &dir, &root, &avoid.uses);
            // root can write to it
            if aside.exists() {
                assert!(said.is_err() && entry.join("new").exists(), "{above}");
            }
            for stuck in ["aside/stuck", "aside/tmp/stuck", "w/out/tmp/stuck"] {
                if root.join(stuck).exists() {
                    chmod(&root.join(stuck), 0o755);
                }
            }
            fs::remove_dir_all(root).unwrap();
        }
    }

    // The same of one told by its name: the question takes seconds, so it comes first
    #[test]
    fn the_second_try_is_at_the_same_named_folder() {
        for (kind, name) in [
            (Kind::Target, "target"),
            (Kind::Next, ".next"),
            (Kind::NodeModules, "node_modules"),
        ] {
            for above in [false, true] {
                let root = fs::canonicalize(scratch(&format!("second-{name}-{above}"))).unwrap();
                let (app, aside) = (root.join("w/app"), root.join("aside"));
                let now = SystemTime::now();
                put(&app.join("Cargo.toml"), 10, now);
                put(&app.join("package.json"), 10, now);
                let folder = app.join(name);
                put(&folder.join("stuck/x"), 9000, now);
                chmod(&folder.join("stuck"), 0o555);
                let (from, new) = match above {
                    true => (app.clone(), root.join("other").join(name).join("new")),
                    false => (folder.clone(), folder.join("new")),
                };
                let (to, made, other) = (aside.clone(), new.clone(), root.join("other"));
                // After the preview's question and the one before the removal
                let avoid = avoid_doing(move |n| {
                    if n == 3 {
                        fs::rename(&from, &to).unwrap();
                        put(&made, 10, SystemTime::now());
                        if above {
                            link(&other, &from);
                        }
                    }
                    String::new()
                });
                let plan = plan_cleanup(&root.join("w"), cutoff(), Modules::Remove, avoid);
                assert_eq!((plan.dirs.len(), plan.dirs[0].kind), (1, kind));
                let outcome = execute(&plan);
                // root can write to it
                if aside.exists() {
                    assert!(new.exists(), "{name} {above}");
                    assert_eq!((outcome.skipped, outcome.removed_bytes()), (1, 0));
                    let stuck = match above {
                        true => aside.join(name).join("stuck"),
                        false => aside.join("stuck"),
                    };
                    chmod(&stuck, 0o755);
                }
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    // Moved away meanwhile, with nothing in its place: none of it is counted
    #[test]
    fn a_named_target_moved_before_the_second_try_is_not_counted() {
        let root = fs::canonicalize(scratch("second-moved")).unwrap();
        let (target, aside) = (root.join("app/target"), root.join("aside"));
        put(&root.join("app/Cargo.toml"), 10, SystemTime::now());
        put(&target.join("stuck/x"), 9000, SystemTime::now());
        chmod(&target.join("stuck"), 0o555);
        let (from, to) = (target.clone(), aside.clone());
        let avoid = avoid_doing(move |n| {
            if n == 3 {
                fs::rename(&from, &to).unwrap();
            }
            String::new()
        });
        let plan = plan_cleanup(&root.join("app"), cutoff(), Modules::Remove, avoid);
        let outcome = execute(&plan);
        // root can write to it
        if aside.exists() {
            assert_eq!((outcome.skipped, outcome.removed_bytes()), (1, 0));
            chmod(&aside.join("stuck"), 0o755);
        }
        fs::remove_dir_all(root).unwrap();
    }

    // Beside a target's own keypairs all goes, those of a build in it too, as far as it can
    #[test]
    fn beside_keypairs_the_second_try_takes_what_is_left() {
        let root = fs::canonicalize(scratch("second-beside")).unwrap();
        let target = root.join("app/target");
        let now = SystemTime::now();
        put(&root.join("app/Cargo.toml"), 10, now);
        put(&target.join("deploy/p-keypair.json"), 200, now);
        for name in ["a", "b", "c", "x", "y", "z"] {
            put(
                &target.join("tmp").join(name).join("deploy/q-keypair.json"),
                200,
                now,
            );
        }
        put(&target.join("tmp/m/x"), 10, now);
        chmod(&target.join("tmp/m"), 0o555);
        let outcome = execute(&scan(&root.join("app")));
        chmod(&target.join("tmp/m"), 0o755);
        // root can write to it
        if target.join("tmp/m/x").exists() {
            assert_eq!(outcome.failures.len(), 1);
            assert_eq!(
                listing(&target),
                ["deploy", "deploy/p-keypair.json", "tmp", "tmp/m", "tmp/m/x"]
                    .map(|path| target.join(path))
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn beside_keypairs_only_what_is_in_the_planned_target_goes() {
        let root = fs::canonicalize(scratch("beside-swapped")).unwrap();
        let now = SystemTime::now();
        put(&root.join("app/Cargo.toml"), 10, now);
        let (target, aside) = (root.join("app/target"), root.join("aside"));
        put(&target.join("debug/x"), 9000, now);
        put(&target.join("deploy/p-keypair.json"), 200, now);
        let plan = scan(&root.join("app"));
        let contents = guards::beside_keypairs(&target).unwrap().unwrap();
        fs::rename(&target, &aside).unwrap();
        link(&aside, &target);
        let mut outcome = Outcome::default();
        remove_beside_keypairs(
            &plan.dirs[0],
            &root.join("app"),
            &plan.avoid.uses,
            &contents,
            &mut outcome,
        );
        assert!(aside.join("debug/x").exists());
        assert_eq!((outcome.failures.len(), outcome.target_dirs.count), (1, 0));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_an_empty_folder_goes_at_the_end() {
        let root = scratch("remove-empty");
        let folder = root.join("a");
        put(&folder.join("new"), 10, SystemTime::now());
        assert!(remove_empty(&folder).is_err() && folder.join("new").exists());
        assert!(remove_empty(&folder.join("new")).is_ok() && remove_empty(&folder).is_ok());
        assert!(remove_empty(&folder).is_ok() && !folder.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_told_build_folder_in_one_that_stays_shut_is_told_again() {
        let root = fs::canonicalize(scratch("told-shut")).unwrap();
        let folder = put_told(&root);
        let shut = root.join("w");
        chmod(&shut, 0o555);
        let outcome = execute(&scan(&root));
        chmod(&shut, 0o755);
        // root can write to it
        if folder.exists() {
            assert_eq!((outcome.failures.len(), outcome.target_dirs.count), (1, 0));
            assert_eq!(listing(&folder), [folder.join("CACHEDIR.TAG")]);
            let tag = fs::read_to_string(folder.join("CACHEDIR.TAG")).unwrap();
            assert_eq!(tag, CARGO_TAG);
        }
        // Cargo writes no tag into a folder that is there
        for file in [".rustc_info.json", "debug/.cargo-lock"] {
            put(&folder.join(file), 10, SystemTime::now());
        }
        if folder.join("CACHEDIR.TAG").exists() {
            assert_eq!(removed(&scan(&root)), std::slice::from_ref(&folder));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_folder_nobody_can_list_keeps_no_more_than_itself() {
        let root = fs::canonicalize(scratch("told-unlisted")).unwrap();
        let folder = put_told(&root);
        let shut = folder.join("tmp/shut");
        // Empty it goes too
        fs::create_dir_all(&shut).unwrap();
        chmod(&shut, 0o000);
        let plan = scan(&root);
        assert_eq!(removed(&plan), std::slice::from_ref(&folder));
        assert_eq!(execute(&plan).target_dirs.count, 1);
        assert!(!folder.exists());
        // What is in it cannot go, and the next run finds it
        put_told(&root);
        let keypair = shut.join("deploy/a-keypair.json");
        put(&keypair, 200, SystemTime::now());
        chmod(&shut, 0o000);
        let plan = scan(&root);
        let outcome = execute(&plan);
        // root can list it
        if fs::read_dir(&shut).is_err() {
            assert_eq!((outcome.failures.len(), outcome.target_dirs.count), (1, 0));
            assert!(!folder.join("release").exists());
            assert_eq!(removed(&scan(&root)), std::slice::from_ref(&folder));
        }
        chmod(&shut, 0o755);
        assert!(keypair.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_keypair_linked_to_a_file_in_the_build_folder_keeps_it() {
        let root = fs::canonicalize(scratch("told-linked")).unwrap();
        let folder = put_told(&root);
        let now = SystemTime::now();
        let deploy = folder.join("deploy");
        fs::create_dir_all(&deploy).unwrap();
        let at = deploy.join("a-keypair.json");
        put(&folder.join("release/keys/a"), 200, now);
        link(&folder.join("release/keys"), &folder.join("release/cur"));
        link(&folder, &root.join("way"));
        for to in [
            PathBuf::from("../release/./keys/a"),
            // Through a link in the folder, and through one elsewhere
            PathBuf::from("../release/cur/a"),
            root.join("way/release/keys/a"),
        ] {
            link(&to, &at);
            let plan = scan(&root);
            assert!(plan.is_empty() && plan.warnings == 1, "{}", to.display());
            fs::remove_file(&at).unwrap();
            // One made after the scan
            let plan = scan(&root);
            link(&to, &at);
            let outcome = execute(&plan);
            assert_eq!((outcome.failures.len(), outcome.removed_bytes()), (1, 0));
            assert_eq!(fs::read(&at).unwrap().len(), 200);
            fs::remove_file(&at).unwrap();
        }
        // The link stays if its file is elsewhere, gone, or a keypair that stays too
        put(&root.join("keys/a"), 200, now);
        link(&root.join("keys/a"), &at);
        link(Path::new("../release/gone"), &deploy.join("b-keypair.json"));
        put(&deploy.join("c-keypair.json"), 200, now);
        link(Path::new("c-keypair.json"), &deploy.join("d-keypair.json"));
        let plan = scan(&root);
        let kept = format!(
            "Keep 4 Solana program keypair(s) in {}: no build makes the same one again",
            deploy.display()
        );
        assert_eq!(plan.kept, [kept]);
        assert_eq!(execute(&plan).target_dirs.count, 1);
        assert_eq!(fs::read(&at).unwrap().len(), 200);
        assert!(at.is_symlink() && deploy.join("b-keypair.json").is_symlink());
        assert_eq!(fs::read(deploy.join("d-keypair.json")).unwrap().len(), 200);
        assert!(!folder.join("release").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn what_is_left_of_a_build_folder_is_not_claimed() {
        let root = fs::canonicalize(scratch("told-claims")).unwrap();
        let folder = put_told(&root);
        let now = SystemTime::now();
        // Beside a keypair, which stays anyway, and with a second link to it
        let keypair = folder.join("deploy/p-keypair.json");
        put(&keypair, 9000, now);
        let stuck = folder.join("debug/deps");
        chmod(&stuck, 0o555);
        let before = du(&folder);
        let outcome = execute(&scan(&root));
        chmod(&stuck, 0o755);
        if stuck.join("x").exists() {
            assert_eq!(counts(&outcome.target_dirs), (0, before - du(&folder)));
        }
        fs::hard_link(&keypair, root.join("saved")).unwrap();
        let plan = scan(&root);
        let before = du(&folder);
        let outcome = execute(&plan);
        let freed = before - du(&folder);
        assert_eq!(counts(&outcome.target_dirs), (1, freed));
        assert_eq!(plan.dirs[0].size, freed);
        fs::remove_dir_all(&folder).unwrap();
        // A file with a link in two of them, both used once the first entry went
        put_told(&root);
        let two = root.join("w/two");
        put_cargo(&two);
        put(&folder.join("release/big"), 900_000, now);
        fs::hard_link(folder.join("release/big"), two.join("debug/big")).unwrap();
        let entry = du(&folder.join("debug/b"));
        let busy = format!("{}{}", cargo_in(70, &folder), cargo_in(71, &two));
        let avoid = avoid_doing(move |n| if n < 4 { String::new() } else { busy.clone() });
        let plan = plan_cleanup(&root, cutoff(), Modules::Remove, avoid);
        let outcome = execute(&plan);
        assert!(!folder.join("debug/b").exists() && folder.join("release/big").exists());
        assert_eq!(
            (outcome.in_use, counts(&outcome.target_dirs)),
            (2, (0, entry))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_told_build_folder_partly_removed_is_found_again() {
        let root = scratch("told-partial");
        let folder = put_told(&root);
        // Stopped in a folder no name tells: a platform's, a profile's, a profile's in a platform's
        // and another build folder's
        let now = SystemTime::now();
        for (profile, tagged) in [
            ("sbf/release", "sbf"),
            ("zbench2", ""),
            ("sbf/zbench2", "sbf"),
            ("in/debug", "in"),
        ] {
            put(&folder.join(profile).join(".cargo-lock"), 0, now);
            put(&folder.join(profile).join("a/x"), 9000, now);
            put(&folder.join(profile).join("deps/x"), 9000, now);
            put(&folder.join(profile).join("z/x"), 9000, now);
            if !tagged.is_empty() {
                fs::write(folder.join(tagged).join("CACHEDIR.TAG"), CARGO_TAG).unwrap();
            }
            let stuck = folder.join(profile).join("deps");
            chmod(&stuck, 0o555);
            let plan = scan(&root);
            assert_eq!(removed(&plan), std::slice::from_ref(&folder), "{profile}");
            let outcome = execute(&plan);
            chmod(&stuck, 0o755);
            if stuck.join("x").exists() {
                assert_eq!((outcome.failures.len(), outcome.target_dirs.count), (1, 0));
                assert!(!folder.join("debug/b").exists(), "{profile}");
                let plan = scan(&root);
                assert_eq!(removed(&plan), std::slice::from_ref(&folder), "{profile}");
                assert_eq!(execute(&plan).target_dirs.count, 1, "{profile}");
            }
            assert!(!folder.exists(), "{profile}");
            put_told(&root);
        }
        let stuck = folder.join("debug/deps");
        chmod(&stuck, 0o555);
        let plan = scan(&root);
        let outcome = execute(&plan);
        chmod(&stuck, 0o755);
        if stuck.join("x").exists() {
            // The rest went, Cargo's files are there, and the next run finds what is left
            assert_eq!(outcome.failures.len(), 1);
            assert!(
                outcome.failures[0].contains("deps"),
                "{:?}",
                outcome.failures
            );
            let freed = plan.dirs[0].size - du(&folder);
            assert_eq!(counts(&outcome.target_dirs), (0, freed));
            assert!(freed > 0 && !folder.join("debug/b").exists());
            let plan = scan(&root);
            assert_eq!(removed(&plan), std::slice::from_ref(&folder));
            assert_eq!(execute(&plan).target_dirs.count, 1);
        }
        assert!(!folder.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_tree_a_failed_test_left_is_cleared() {
        let dir = scratch("stale");
        // What a failed test can leave: folders without write permission, and on macOS a file
        // with the user immutable flag
        put(&dir.join("ro/sub/f"), 10, SystemTime::now());
        chmod(&dir.join("ro/sub"), 0o555);
        chmod(&dir.join("ro"), 0o555);
        #[cfg(target_os = "macos")]
        {
            put(&dir.join("stuck"), 10, SystemTime::now());
            let status = Command::new("/usr/bin/chflags")
                .arg("uchg")
                .arg(dir.join("stuck"))
                .status()
                .unwrap();
            assert!(status.success());
        }
        let again = scratch("stale");
        assert_eq!(again, dir);
        assert_eq!(fs::read_dir(&again).unwrap().count(), 0);
        fs::remove_dir_all(again).unwrap();
    }

    #[test]
    fn only_what_the_startup_volume_frees_makes_thinning_due() {
        let mut outcome = Outcome::default();
        outcome.target_dirs.bytes = 3 << 30;
        outcome.caches.bytes = 2 << 30;
        assert_eq!(off_startup(&outcome, true, true), 0);
        assert_eq!(off_startup(&outcome, true, false), 2 << 30);
        assert_eq!(off_startup(&outcome, false, true), 3 << 30);
        assert_eq!(off_startup(&outcome, false, false), 5 << 30);
        // The caches freed on a home folder off the startup volume do not count
        outcome.target_dirs.bytes = 0;
        outcome.off_startup = off_startup(&outcome, true, false);
        assert_eq!(outcome.startup_bytes(), 0);
    }

    #[test]
    fn an_app_bundle_is_never_scanned() {
        let root = scratch("app-bundle");
        let now = SystemTime::now();
        // An editor's own packages, inside its bundle
        let bundle = root.join("Applications/Editor.app");
        put(&bundle.join("Contents/Info.plist"), 10, now);
        let app = bundle.join("Contents/Resources/app");
        put(&app.join("package.json"), 10, now);
        put(&app.join("node_modules/x"), 10, now);
        // A project named like a domain is no bundle: without a Contents folder, with one named
        // contents (which a case-insensitive volume's stat finds as Contents), or with one but
        // no Info.plist
        let site = root.join("site.app");
        put(&site.join("package.json"), 10, now);
        put(&site.join("node_modules/x"), 10, now);
        let notes = root.join("notes.app");
        put(&notes.join("package.json"), 10, now);
        put(&notes.join("node_modules/x"), 10, now);
        put(&notes.join("contents/first-post.md"), 10, now);
        put(&notes.join("contents/Info.plist"), 10, now);
        let cli = root.join("cli.app");
        put(&cli.join("Cargo.toml"), 10, now);
        put(&cli.join("target/x"), 10, now);
        put(&cli.join("Contents/readme.md"), 10, now);
        let plan = plan_cleanup(&root, cutoff(), Modules::Remove, Avoid::default());
        let mut found: Vec<&Path> = plan.dirs.iter().map(|dir| dir.path.as_path()).collect();
        found.sort();
        let expected = [
            cli.join("target"),
            notes.join("node_modules"),
            site.join("node_modules"),
        ];
        assert_eq!(found, expected);
        assert!(is_app_bundle(&bundle, OsStr::new("Editor.app")));
        assert!(!is_app_bundle(&bundle, OsStr::new("Editor")));
        fs::remove_dir_all(root).unwrap();
    }

    // From /, the Data volume's folders that / shows through firmlinks are walked once, there; the
    // rest of it, such as a folder a symlink at / points to (synthetic.conf), is walked in it
    #[cfg(target_os = "macos")]
    #[test]
    fn a_firmlinked_folder_is_walked_once_from_the_root() {
        let firm = |path: &str| {
            let path = Path::new(path);
            fs::symlink_metadata(path).is_ok_and(|meta| firmlinked(path, &meta))
        };
        assert!(firm("/System/Volumes/Data/Users"));
        assert!(firm("/System/Volumes/Data/usr/local") || !Path::new("/usr/local").exists());
        assert!(!firm("/System/Volumes/Data"));
        assert!(!firm("/System/Volumes/Data/usr"));
        assert!(!firm("/Users"));
        if fs::symlink_metadata("/home").is_ok_and(|meta| meta.is_symlink()) {
            assert!(!firm("/System/Volumes/Data/home"));
        }
    }

    #[test]
    fn a_folder_a_link_at_the_root_points_to_is_walked_in_the_data_volume() {
        let root = fs::canonicalize(scratch("firmlink-link")).unwrap();
        let data = root.join("System/Volumes/Data");
        fs::create_dir_all(data.join("bar/web/proj")).unwrap();
        fs::create_dir_all(data.join("plain")).unwrap();
        symlink("System/Volumes/Data/bar", root.join("bar")).unwrap();
        let shown =
            |path: &Path| shown_at(&root, &data, path, &fs::symlink_metadata(path).unwrap());
        // Through the link at the root, the very folder: not one the root shows
        for path in [
            data.join("bar"),
            data.join("bar/web"),
            data.join("bar/web/proj"),
        ] {
            assert!(!shown(&path), "{}", path.display());
        }
        // Nothing at the root, or the data folder itself
        assert!(!shown(&data.join("plain")));
        assert!(!shown(&data));
        assert!(!shown(&root.join("bar/web")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_help_says_what_the_scan_leaves_alone() {
        assert!(USAGE.contains("leaves the home caches to their own step"));
        assert!(USAGE.contains("in a home folder (HOME, or the one the user\ndatabase gives"));
        assert!(USAGE.contains("it skips Library and the hidden folders"));
        assert!(USAGE.contains("skips .git directories, app bundles"));
        assert!(USAGE.contains("not for a\ndetached container"));
        assert!(USAGE.contains("it cleans only the git checkouts below it"));
        assert!(USAGE.contains("One stays while a program uses it"));
        assert!(USAGE.contains("target's deploy/*-keypair.json files"));
        assert!(USAGE.contains("one of any name that Cargo made for its builds"));
        assert!(USAGE.contains("There it removes Rust build directories only"));
        assert!(USAGE.contains("The rest of those agents' folders it never scans"));
    }
}
