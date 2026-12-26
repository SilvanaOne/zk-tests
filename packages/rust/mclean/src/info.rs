// mclean info: what fills this Mac's disk and what else could be freed by hand. Read-only: it lists
// folders, reads their entries' metadata and runs read-only commands. It opens no file but the
// cache tags (CACHEDIR.TAG) of a folder a build ran in and of the build folders in it, never follows
// a link, never leaves a volume, and leaves the folders macOS guards alone unless asked.

use super::*;

#[cfg(test)]
use super::guards::SF_DATALESS;
use super::guards::{is_dataless, is_photos_library};

use super::caches::{
    ASIDE, CACHES, Cache, LEFTOVER, Shape, aside_folders, generation, glob, holds_links, is_aside,
    name_and_version, plugin_version, version_key,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, c_int};
use std::num::NonZero;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::ffi::OsStrExt;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

unsafe extern "C" {
    // <sys/resource.h>: sets this process's policy for one kind of I/O
    fn setiopolicy_np(iotype: c_int, scope: c_int, policy: c_int) -> c_int;
    safe fn getuid() -> u32;
}

const IOPOL_TYPE_VFS_ATIME_UPDATES: c_int = 2;
const IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES: c_int = 3;
const IOPOL_SCOPE_PROCESS: c_int = 0;
const IOPOL_ATIME_UPDATES_OFF: c_int = 1;
const IOPOL_MATERIALIZE_DATALESS_FILES_OFF: c_int = 1;
// Where macOS keeps each user's temp folder T and cache folder C: <here>/xx/<user>/T
const PER_USER_FOLDERS: &str = "/private/var/folders";
// Most folders above the current directory: a bound, never reached
const DEEPEST: usize = 256;

// st_flags: a folder macOS keeps from every app, Full Disk Access or not
const UF_DATAVAULT: u32 = 0x80;
// System Integrity Protection
const SF_RESTRICTED: u32 = 0x8_0000;

// Items under "Could be freed by hand" show from this size
const SHOWN_MIN: u64 = 100 << 20;
// Folders under "Largest folders", and app data, show from this size
const LARGE_MIN: u64 = 1 << 30;
// Folders this many levels below a root have a size of their own
const SIZED_DEPTH: usize = 2;
const WORKERS: usize = 8;
const PROGRESS: Duration = Duration::from_secs(5);
// The report's lines wrap at this width
const WIDTH: usize = 100;
// Most rows of a catalog entry matched more than once
const PARTS_SHOWN: usize = 10;
// Catalog entries the report names when the walk found none
const LOOKED_FOR: [&str; 2] = ["iPhone and iPad update images", "macOS installers"];

// The folders info measures outside the home folder
const SYSTEM_ROOTS: [(&str, Take); 11] = [
    ("/Applications", Take::Entries),
    ("/opt/homebrew", Take::Whole),
    ("/usr/local", Take::Whole),
    ("/Users/Shared", Take::Whole),
    ("/Library/Application Support", Take::Entries),
    ("/Library/Caches", Take::Whole),
    ("/Library/Logs", Take::Whole),
    ("/Library/Audio", Take::Whole),
    ("/Library/Developer/CoreSimulator", Take::Whole),
    ("/Library/Updates", Take::Whole),
    ("/private/tmp", Take::Owned),
];

// The entries of ~/Library info measures; every other one is apps' or Apple's own data
const LIBRARY_ALLOWED: [&str; 7] = [
    "Caches",
    "Application Support",
    "Developer",
    "Logs",
    "pnpm",
    "Android",
    "iTunes",
];
// Other apps' data and personal data: never opened, not even with --all
const LIBRARY_NEVER: [&str; 7] = [
    "Containers",
    "Group Containers",
    "Daemon Containers",
    "Calendars",
    "Reminders",
    "Contacts",
    "HomeKit",
];
const SUPPORT_NEVER: [&str; 4] = [
    "AddressBook",
    "CallHistoryDB",
    "CallHistoryTransactions",
    "com.apple.TCC",
];
// Apple's own stores in ~/Library/Application Support: not opened without --all
const SUPPORT_CLOSED: [&str; 7] = [
    "CloudDocs",
    "FaceTime",
    "FileProvider",
    "Knowledge",
    "com.apple.sharedfilelist",
    "identityservicesd",
    "iCloud",
];
// Real folders (not links) in ~ whose names start so belong to the older Dropbox, Google Drive and
// OneDrive apps
const HOME_CLOUD: [&str; 3] = ["Dropbox", "Google Drive", "OneDrive"];

const CLOUD_HINT: &str = "make folders online-only in Finder; online-only files use no space";
const ICLOUD_HINT: &str = "iCloud Drive; online-only files use no space";
const PHOTOS_HINT: &str = "Photos > Settings > iCloud > Optimize Mac Storage";
const TRASH_HINT: &str =
    "empty it, or Finder > Settings > Remove items from the Trash after 30 days";
const CACHE_NOTE: &str = "macOS's per-user cache folder (C)";
const BACKUPS_HINT: &str = "iPhone and iPad backups: Finder > the device > Manage Backups";
const CWD_NOTE: &str =
    "holds the current directory; run mclean info in a terminal to measure it (macOS may ask once)";
const CLOUD_CWD_NOTE: &str = "holds the current directory; run mclean info in a terminal to measure the cloud folder holding it (macOS may ask once)";
const NO_GUARD_NOTE: &str =
    "not listed: mclean could not keep listings from downloading cloud files";

// How a system root is measured
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Take {
    // The folder itself
    Whole,
    // Each entry, under a total for the folder
    Entries,
    // Each entry this user owns, under a total (/private/tmp)
    Owned,
}

// Why a place is not opened
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Tier {
    // macOS asks before the app may read it; --all opens it
    Ask,
    // Needs Full Disk Access, or is Apple's own data; --all tries it
    Closed,
    // Other apps' data and personal data: never opened
    Never,
}

// Where info looks; main reads it from this process, tests build their own
#[derive(Clone)]
pub(crate) struct Places {
    pub(crate) home: PathBuf,
    // stdin is a terminal, so macOS can ask about the guarded folder holding the current directory
    pub(crate) terminal: bool,
    // The current directory, read only in a terminal and only when ~/Library/CloudStorage holds it:
    // it names the provider's folder there. getcwd opens the folder, which can make macOS ask.
    pub(crate) cwd: Option<PathBuf>,
    // The current directory and every folder above it, by device and inode, from lstat alone
    pub(crate) holding_cwd: HashSet<(u64, u64)>,
    // Listings cannot download cloud files: the cloud folders can be measured
    pub(crate) cloud_guard: bool,
    pub(crate) uid: u32,
    pub(crate) system: Vec<(PathBuf, Take)>,
    // The folders of macOS and installed programs, which mclean's scan leaves alone
    pub(crate) guarded: guards::System,
    // The per-user temp folder T and cache folder C
    pub(crate) temp: Option<PathBuf>,
    pub(crate) cache: Option<PathBuf>,
}

// One entry of a listing: its name and its lstat, which follows no link
pub(crate) struct Entry {
    pub(crate) name: OsString,
    pub(crate) meta: io::Result<fs::Metadata>,
}

// Lists a folder: fs::read_dir, or a recording one in tests
pub(crate) type Lister<'a> = dyn Fn(&Path) -> io::Result<Vec<Entry>> + Sync + 'a;

// The commands and listings info uses, injected so that tests need neither
pub(crate) struct Io<'a> {
    pub(crate) probe: &'a Probe<'a>,
    pub(crate) list: &'a Lister<'a>,
}

// Runs mclean info; exits 0 also when some places cannot be read
pub(crate) fn main(scope: Scope) -> ExitCode {
    let terminal = io::stdin().is_terminal();
    // A prompt waits for an answer, and without a terminal nobody may be there to give it
    if scope == Scope::All && !terminal {
        err!("mclean: mclean info --all can make macOS ask for access; run it in a terminal");
        return ExitCode::from(2);
    }
    let home = match home_folder() {
        Ok(home) => home,
        Err(e) => {
            err!("Error: {e}");
            return ExitCode::FAILURE;
        }
    };
    // SAFETY: plain integers in, an int out; it changes only this process's I/O policy
    let guarded = unsafe {
        setiopolicy_np(
            IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES,
            IOPOL_SCOPE_PROCESS,
            IOPOL_MATERIALIZE_DATALESS_FILES_OFF,
        )
    } == 0;
    if !guarded {
        err!(
            "Warning: cannot keep listings from downloading cloud files ({}); cloud folders stay unmeasured",
            io::Error::last_os_error()
        );
    }
    // SAFETY: as above. Without it a listing would still only read; this keeps access times too.
    unsafe {
        setiopolicy_np(
            IOPOL_TYPE_VFS_ATIME_UPDATES,
            IOPOL_SCOPE_PROCESS,
            IOPOL_ATIME_UPDATES_OFF,
        );
    }
    let uid = getuid();
    let (temp, cache) = user_folders(std::env::var_os("TMPDIR"), uid, Path::new(PER_USER_FOLDERS));
    let holding_cwd = folders_holding(Path::new("."));
    let cwd = cwd_in_cloud_storage(&home, terminal, &holding_cwd, std::env::current_dir);
    let places = Places {
        home,
        terminal,
        cwd,
        holding_cwd,
        cloud_guard: guarded,
        uid,
        system: SYSTEM_ROOTS
            .iter()
            .map(|&(path, take)| (PathBuf::from(path), take))
            .collect(),
        guarded: guards::System::below(Path::new("/")),
        temp,
        cache,
    };
    let app = terminal_app(
        std::env::var("__CFBundleIdentifier").ok().as_deref(),
        std::env::var("TERM_PROGRAM").ok().as_deref(),
    );
    out!(
        "mclean v{VERSION} info: what fills this Mac's disk and what else could be freed by hand."
    );
    out!(
        "Read-only: nothing is removed or changed (asking Docker for its disk usage can wake its VM)."
    );
    if scope == Scope::All {
        out!(
            "macOS may ask once per folder whether {app} may access it. 'Don't Allow' leaves that folder unmeasured, and macOS remembers it for {app} until you change it in System Settings > Privacy & Security > Files & Folders."
        );
    }
    err!("Measuring the home folder and the system's folders (a minute or two)...");
    let started = Instant::now();
    let io = Io {
        probe: &probe_in_root,
        list: &list_dir,
    };
    let report = report(&places, scope, &io);
    for line in render(&report, &places, scope, &app, started.elapsed()) {
        out!("{line}");
    }
    ExitCode::SUCCESS
}

// HOME from the environment, never the user database: it names whose files to measure
fn home_folder() -> Result<PathBuf, String> {
    let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) else {
        return Err("HOME is not set: mclean info measures the home folder it names".to_string());
    };
    let unreadable = |e: io::Error| {
        format!(
            "cannot read the home folder {}: {e}",
            Path::new(&home).display()
        )
    };
    if !Path::new(&home).is_absolute() {
        return Err(unreadable(io::Error::other("not an absolute path")));
    }
    let home = fs::canonicalize(&home).map_err(unreadable)?;
    fs::read_dir(&home)
        .map_err(|e| format!("cannot read the home folder {}: {e}", home.display()))?;
    Ok(home)
}

// macOS's per-user temp folder T, as $TMPDIR names it from login on, and the cache folder C beside
// it: real paths of this user's folders in base/xx/<user>/. confstr would name them as well, but it
// creates them when they are missing. A $TMPDIR set elsewhere, or relative, names neither.
fn user_folders(
    tmpdir: Option<OsString>,
    uid: u32,
    base: &Path,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let mine = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && meta.uid() == uid)
    };
    let temp = tmpdir
        // Only an absolute one: resolving a relative path reads the current directory (getcwd)
        .filter(|dir| Path::new(dir).is_absolute())
        .and_then(|dir| fs::canonicalize(dir).ok())
        .filter(|temp| {
            let per_user = temp.parent().and_then(Path::parent);
            temp.file_name() == Some(OsStr::new("T"))
                && per_user.and_then(Path::parent) == Some(base)
                && mine(temp)
        });
    let cache = temp
        .as_deref()
        .and_then(Path::parent)
        .map(|per_user| per_user.join("C"))
        .filter(|cache| mine(cache));
    (temp, cache)
}

// The device and inode of dir and of every folder above it, from lstat of dir, dir/.., dir/../..
// up to /. getcwd would read the folders, and macOS can ask before that; lstat never makes it ask.
fn folders_holding(dir: &Path) -> HashSet<(u64, u64)> {
    let mut ids = HashSet::new();
    let mut at = dir.to_path_buf();
    for _ in 0..DEEPEST {
        let Ok(meta) = fs::symlink_metadata(&at) else {
            break;
        };
        // The parent of / is / itself
        if !ids.insert((meta.dev(), meta.ino())) {
            break;
        }
        at.push("..");
    }
    ids
}

// The current directory, read only where it is needed: in a terminal, with ~/Library/CloudStorage
// holding it, to name the provider's folder. getcwd opens the folder, which can make macOS ask.
fn cwd_in_cloud_storage(
    home: &Path,
    terminal: bool,
    holding_cwd: &HashSet<(u64, u64)>,
    current_dir: impl FnOnce() -> io::Result<PathBuf>,
) -> Option<PathBuf> {
    let storage = fs::symlink_metadata(home.join("Library/CloudStorage")).ok()?;
    let holds = holding_cwd.contains(&(storage.dev(), storage.ino()));
    (terminal && holds).then(current_dir).and_then(Result::ok)
}

// A read-only command, run in /: one run in the current directory could read a folder macOS guards
fn probe_in_root(program: &str, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new(program);
    command.current_dir("/");
    run_command(command, program, args, PROBE_LIMIT)
}

// The app macOS names in its prompts and lists under Full Disk Access: the one the terminal runs in
fn terminal_app(bundle: Option<&str>, program: Option<&str>) -> String {
    let known = match bundle {
        Some("com.todesktop.230313mzl4w4u92") => Some("Cursor"),
        Some("com.apple.Terminal") => Some("Terminal"),
        Some("com.googlecode.iterm2") => Some("iTerm"),
        Some("com.microsoft.VSCode") => Some("Visual Studio Code"),
        Some("dev.warp.Warp-Stable") => Some("Warp"),
        Some("com.mitchellh.ghostty") => Some("Ghostty"),
        _ => None,
    };
    known
        .or(program.filter(|program| !program.is_empty()))
        .unwrap_or("your terminal app")
        .to_string()
}

fn list_dir(dir: &Path) -> io::Result<Vec<Entry>> {
    fs::read_dir(dir)?
        .map(|entry| {
            entry.map(|entry| Entry {
                name: entry.file_name(),
                meta: entry.metadata(),
            })
        })
        .collect()
}

// What listing a cloud-only folder gives when downloads are off: EDEADLK
fn is_cloud_error(e: &io::Error) -> bool {
    e.kind() == ErrorKind::Deadlock
}

// ----- The catalog: what could be freed by hand, and how -----

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    // What mclean removes: its home caches
    Mclean,
    Safe,
    Tool,
    Decision,
    // Sized for a rule, never listed itself
    Sized,
}

// How a row's folders are versions of one thing
#[derive(Clone, Copy, Debug, PartialEq)]
enum Scheme {
    // Cellar/<formula>/<version>
    Cellar,
    // <publisher.name>-<version>[-<platform>]
    Extension,
    // <kind>-<name>-v<version>
    Plugin,
    // v<N>: pnpm's store generations
    Generation,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Rule {
    Plain,
    // A file, sized from its folder's listing
    File,
    // Not names starting with '_': Lima's own folders
    NoUnderscore,
    // Only a folder holding a folder of this name (opam 2's .opam-switch)
    Holding(&'static str),
    // Not the release active_release links to
    NotActive,
    // A catch-all: only what no other row matched, from this size, less the rows inside it
    Rest(u64),
    // Versions of one thing: all but the newest are listed
    Versions(Scheme),
}

// Paths are home-relative unless absolute; '*' matches within one component, and {a,b} is either
const CATALOG: &[(&str, Group, &str, &str, Rule)] = &[
    // Safe to delete: rebuilt or downloaded again when needed
    (
        "Library/Caches/Yarn",
        Group::Safe,
        "Yarn's cache",
        "delete the folder (yarn cache clean inside a Yarn 2+ project empties that project's own cache instead)",
        Rule::Plain,
    ),
    (
        ".yarn/berry/cache",
        Group::Decision,
        "Yarn's cache, which Plug'n'Play projects run from",
        "delete it, then run yarn install in each Plug'n'Play project before running it",
        Rule::Plain,
    ),
    (
        ".bun/install/cache",
        Group::Safe,
        "Bun's cache",
        "bun pm cache rm",
        Rule::Plain,
    ),
    (
        ".cargo/registry",
        Group::Safe,
        "crates Cargo downloaded",
        "delete it; Cargo fetches them again (--offline builds fail until then)",
        Rule::Plain,
    ),
    (
        ".cargo/git",
        Group::Safe,
        "git dependencies Cargo downloaded",
        "delete it; Cargo fetches them again (--offline builds fail until then)",
        Rule::Plain,
    ),
    (
        ".m2/repository",
        Group::Safe,
        "Maven's downloads, and your own mvn install artifacts",
        "delete it; rebuild your own afterwards",
        Rule::Plain,
    ),
    (
        "Library/Caches/ms-playwright",
        Group::Safe,
        "Playwright's test browsers",
        "npx playwright uninstall --all",
        Rule::Plain,
    ),
    (
        "Library/Caches/Cypress",
        Group::Safe,
        "Cypress's test browsers",
        "cypress cache clear",
        Rule::Plain,
    ),
    (
        ".cache/puppeteer",
        Group::Safe,
        "Puppeteer's test browsers",
        "delete it",
        Rule::Plain,
    ),
    (
        "Library/Caches/CocoaPods",
        Group::Safe,
        "CocoaPods' cache",
        "pod cache clean --all",
        Rule::Plain,
    ),
    (
        "Library/Caches/org.swift.swiftpm",
        Group::Safe,
        "SwiftPM's cache",
        "delete it with Xcode quit",
        Rule::Plain,
    ),
    (
        "Library/Caches/*-updater",
        Group::Safe,
        "app updates already downloaded",
        "delete it with the app quit",
        Rule::Plain,
    ),
    (
        "Library/Caches/*ShipIt*",
        Group::Safe,
        "app updates already downloaded",
        "delete it with the app quit",
        Rule::Plain,
    ),
    (
        "Library/Developer/Xcode/DerivedData",
        Group::Safe,
        "Xcode's build data",
        "delete it with Xcode quit",
        Rule::Plain,
    ),
    (
        "Library/Caches/com.apple.dt.Xcode",
        Group::Safe,
        "Xcode's cache",
        "delete it with Xcode quit",
        Rule::Plain,
    ),
    (
        "Library/Developer/CoreSimulator/Caches",
        Group::Safe,
        "the simulators' cache",
        "delete it with Xcode quit",
        Rule::Plain,
    ),
    (
        "Library/Application Support/{Cursor,Code,Windsurf}/{CachedData,CachedExtensionVSIXs,Cache,Code Cache,GPUCache,logs}",
        Group::Safe,
        "editor caches",
        "delete it with the editor quit",
        Rule::Plain,
    ),
    (
        "Library/Logs",
        Group::Safe,
        "logs and crash reports",
        "mclean removes files older than 30 days; delete newer ones you do not need",
        Rule::Plain,
    ),
    (
        "Library/iTunes/*Software Updates/*.ipsw",
        Group::Safe,
        "iPhone and iPad update images",
        "delete them; keep one for an update not yet installed",
        Rule::File,
    ),
    (
        "/Applications/Install macOS*.app",
        Group::Safe,
        "macOS installers",
        "delete it; softwareupdate --fetch-full-installer gets one again",
        Rule::Plain,
    ),
    // Your decision: projects can run from it
    (
        "Library/pnpm/store",
        Group::Decision,
        "pnpm's store (shares blocks with node_modules: frees less than shown)",
        "a generation in it (v10/, v11/ ...) that holds links/ is pnpm's global virtual store, which pnpm, its global packages or projects may run from. pnpm store prune deletes files no project hard-links to and, since pnpm 10.27, what in links/ only a project moved or deleted since its install used: a moved project then needs pnpm install",
        Rule::Plain,
    ),
    // Free with its tool's command
    (
        ".cache/uv",
        Group::Tool,
        "uv's cache (clones: frees less than shown)",
        "mclean runs uv cache prune, which removes what nothing uses; uv cache clean removes all",
        Rule::Plain,
    ),
    (
        ".cache/huggingface",
        Group::Tool,
        "Hugging Face models",
        "hf cache prune (unused revisions); hf cache rm <repo>",
        Rule::Plain,
    ),
    (
        "Library/Developer/CoreSimulator/Devices",
        Group::Tool,
        "simulators",
        "xcrun simctl delete unavailable",
        Rule::Plain,
    ),
    (
        "Library/Developer/Xcode/UserData/Previews",
        Group::Tool,
        "SwiftUI previews' simulators",
        "xcrun simctl --set previews delete all",
        Rule::Plain,
    ),
    // Your decision: data, VMs, versions you may still use
    (
        "Virtual Machines*",
        Group::Decision,
        "virtual machines",
        "delete VMs you no longer use, in their app",
        Rule::Plain,
    ),
    (
        "Parallels",
        Group::Decision,
        "virtual machines",
        "delete VMs you no longer use, in their app",
        Rule::Plain,
    ),
    (
        "/Users/Shared/Parallels",
        Group::Decision,
        "virtual machines",
        "delete VMs you no longer use, in their app",
        Rule::Plain,
    ),
    (
        ".lima/*",
        Group::Decision,
        "Lima VMs with their disks",
        "limactl delete <vm> deletes the VM and its data",
        Rule::NoUnderscore,
    ),
    (
        ".lima/_disks/*",
        Group::Decision,
        "Lima disks",
        "limactl disk delete <disk>",
        Rule::Plain,
    ),
    (
        ".colima",
        Group::Decision,
        "Colima's VMs",
        "colima delete keeps container data unless --data",
        Rule::Plain,
    ),
    (
        ".ollama/models",
        Group::Decision,
        "local AI models",
        "ollama rm <model>",
        Rule::Plain,
    ),
    (
        ".lmstudio/models",
        Group::Decision,
        "local AI models",
        "delete them in LM Studio's model list",
        Rule::Plain,
    ),
    (
        ".rustup/toolchains/*",
        Group::Decision,
        "Rust toolchains",
        "rustup toolchain uninstall <name>",
        Rule::Plain,
    ),
    (
        ".nvm/versions/node/*",
        Group::Decision,
        "Node versions",
        "nvm uninstall <version>",
        Rule::Plain,
    ),
    (
        ".pyenv/versions/*",
        Group::Decision,
        "Python versions",
        "pyenv uninstall <version>",
        Rule::Plain,
    ),
    (
        ".elan/toolchains/*",
        Group::Decision,
        "Lean toolchains",
        "elan toolchain uninstall <name> (elan toolchain gc lists unused ones)",
        Rule::Plain,
    ),
    (
        ".opam/*",
        Group::Decision,
        "opam switches",
        "opam switch remove <switch>",
        Rule::Holding(".opam-switch"),
    ),
    (
        ".opam/download-cache",
        Group::Decision,
        "opam's downloads",
        "opam clean",
        Rule::Plain,
    ),
    (
        ".daml/sdk/*",
        Group::Decision,
        "Daml SDKs",
        "daml uninstall <version> (not the one ~/.daml/bin/daml runs)",
        Rule::Plain,
    ),
    (
        ".dpm/cache",
        Group::Decision,
        "Daml and Canton components installed by dpm; dpm itself runs from here",
        "dpm uninstall <sdk-version>; never delete the folder",
        Rule::Plain,
    ),
    (
        ".local/share/solana/install/releases/*",
        Group::Decision,
        "Solana releases not in use",
        "delete the ones you no longer need (agave-install gc only trims them to the 5 newest)",
        Rule::NotActive,
    ),
    (
        ".serverless/releases/*",
        Group::Decision,
        "Serverless Framework releases",
        "delete older ones",
        Rule::Plain,
    ),
    (
        "Library/Developer/Xcode/*DeviceSupport/*",
        Group::Decision,
        "device symbols",
        "delete versions you no longer debug",
        Rule::Plain,
    ),
    (
        "/Library/Developer/CoreSimulator",
        Group::Decision,
        "simulator runtimes",
        "Xcode > Settings > Components",
        Rule::Plain,
    ),
    (
        "Library/Android/sdk",
        Group::Decision,
        "the Android SDK",
        "Android Studio's SDK Manager",
        Rule::Plain,
    ),
    (
        ".android/avd",
        Group::Decision,
        "Android emulators",
        "Android Studio's Device Manager",
        Rule::Plain,
    ),
    (
        ".gemini/antigravity*",
        Group::Decision,
        "Antigravity conversations and their artifacts (brain)",
        "delete old conversations in Antigravity",
        Rule::Plain,
    ),
    (
        ".claude/projects",
        Group::Decision,
        "Claude Code transcripts, and each project's memory/ (keep it)",
        "lower cleanupPeriodDays (default 30) in ~/.claude/settings.json: Claude Code deletes older transcripts for good at its next start; never delete the folder",
        Rule::Plain,
    ),
    (
        "/private/tmp/claude-<uid>",
        Group::Decision,
        "Claude Code's temporary files",
        "delete it with no Claude Code session running",
        Rule::Plain,
    ),
    (
        "/private/tmp/*",
        Group::Decision,
        "temporary files",
        "delete only folders you recognize, with the program that made them quit; leave *.sock, *lock* and com.apple.*",
        Rule::Rest(0),
    ),
    (
        "Library/Application Support/Cursor/User/globalStorage/state.vscdb",
        Group::Decision,
        "Cursor's chat history (known to grow)",
        "do not delete it; see Cursor's guidance",
        Rule::File,
    ),
    (
        "iCloud Drive (Archive)*",
        Group::Decision,
        "a copy kept when iCloud Desktop & Documents was turned off",
        "delete it once the files are in iCloud",
        Rule::Plain,
    ),
    (
        "Library/Developer/Xcode/Archives",
        Group::Decision,
        "app archives with their symbols",
        "keep those of versions still in use",
        Rule::Plain,
    ),
    // Measured only by --all, or when one holds the current directory
    (
        ".Trash",
        Group::Decision,
        "the Trash",
        TRASH_HINT,
        Rule::Plain,
    ),
    (
        "Library/Application Support/MobileSync/Backup",
        Group::Decision,
        "iPhone and iPad backups",
        "Finder > the device > Manage Backups",
        Rule::Plain,
    ),
    (
        "Pictures/*.photoslibrary",
        Group::Decision,
        "a Photos library",
        PHOTOS_HINT,
        Rule::Plain,
    ),
    (
        "Library/CloudStorage/*",
        Group::Decision,
        "files a cloud app keeps on this Mac",
        CLOUD_HINT,
        Rule::Plain,
    ),
    (
        "{Dropbox*,Google Drive*,OneDrive*}",
        Group::Decision,
        "files a cloud app keeps on this Mac",
        CLOUD_HINT,
        Rule::Plain,
    ),
    (
        "Library/Mobile Documents",
        Group::Decision,
        "iCloud Drive files kept on this Mac",
        "Finder: Remove Download on what you do not need offline, or Optimize Mac Storage in iCloud Drive's settings",
        Rule::Plain,
    ),
    (
        "Library/Application Support/*",
        Group::Decision,
        "app data",
        "manage it in the app",
        Rule::Rest(LARGE_MIN),
    ),
    (
        "/Library/Application Support/*",
        Group::Decision,
        "app data",
        "manage it in the app",
        Rule::Rest(LARGE_MIN),
    ),
    // Versions: older ones are listed under "Free with its tool's command". The rows for what
    // mclean cleans come from its table of home caches (cache_rows).
    (
        "/opt/homebrew/Cellar/*/*",
        Group::Sized,
        "",
        "",
        Rule::Versions(Scheme::Cellar),
    ),
    (
        "/usr/local/Cellar/*/*",
        Group::Sized,
        "",
        "",
        Rule::Versions(Scheme::Cellar),
    ),
];

const TEMP_WHAT: &str = "your apps' temporary files (T)";
const TEMP_HOW: &str = "macOS deletes files here older than 3 days every night; delete only what you recognize, with the program that made it quit";

// A catalog row, its path filled in
struct Row {
    path: PathBuf,
    group: Group,
    what: &'static str,
    how: &'static str,
    rule: Rule,
}

// One component of a row's path
enum Part {
    Exact(Vec<u8>),
    // Alternatives, each of which may hold '*'
    Glob(Vec<Vec<u8>>),
}

struct Catalog {
    rows: Vec<Row>,
    // Each row's parts, and the rows by how many parts they have, folders and files apart
    parts: Vec<Vec<Part>>,
    dirs: HashMap<usize, Vec<usize>>,
    files: HashMap<usize, Vec<usize>>,
}

impl Part {
    fn matches(&self, name: &[u8]) -> bool {
        match self {
            Part::Exact(exact) => exact == name,
            Part::Glob(choices) => choices.iter().any(|choice| glob(choice, name)),
        }
    }
}

impl Catalog {
    // The rows with home, the uid, the temp folder and the screenshot folder filled in. Those two,
    // and the home folder's own components, match exactly.
    fn new(home: &Path, uid: u32, temp: Option<&Path>, shots: Option<&Path>) -> Catalog {
        let mut catalog = Catalog {
            rows: Vec::new(),
            parts: Vec::new(),
            dirs: HashMap::new(),
            files: HashMap::new(),
        };
        // What an interrupted mclean run left comes first: it wins a tie with a row around it
        let rows = leftover_rows()
            .into_iter()
            .chain(CATALOG.iter().map(|&(path, group, what, how, rule)| {
                (
                    path.replace("<uid>", &uid.to_string()),
                    group,
                    what,
                    how,
                    rule,
                )
            }))
            .chain(CACHES.iter().flat_map(cache_rows));
        for (path, group, what, how, rule) in rows {
            let (full, exact) = if path.starts_with('/') {
                (PathBuf::from(&path), 0)
            } else {
                (home.join(&path), home.components().count())
            };
            let row = Row {
                path: full,
                group,
                what,
                how,
                rule,
            };
            catalog.add(row, exact);
        }
        // A screenshot folder that is also the home folder, one above it or one of its standard
        // folders holds more than screenshots
        let general = |shots: &&Path| {
            let standard = [
                "Desktop",
                "Documents",
                "Downloads",
                "Library",
                "Movies",
                "Music",
                "Pictures",
                "Public",
            ];
            home.starts_with(shots)
                || (shots.parent() == Some(home)
                    && standard.iter().any(|name| shots.ends_with(name)))
        };
        let found = [
            (temp, TEMP_WHAT, TEMP_HOW),
            (
                shots.filter(|shots| !general(shots)),
                "screenshots",
                "delete what you no longer need",
            ),
        ];
        for (path, what, how) in found {
            if let Some(path) = path {
                let row = Row {
                    path: path.to_path_buf(),
                    group: Group::Decision,
                    what,
                    how,
                    rule: Rule::Plain,
                };
                catalog.add(row, usize::MAX);
            }
        }
        catalog
    }

    // The first `exact` components match as they are, the rest as patterns
    fn add(&mut self, row: Row, exact: usize) {
        let parts: Vec<Part> = row
            .path
            .components()
            .enumerate()
            .map(|(index, component)| {
                let bytes = component.as_os_str().as_bytes();
                if index < exact || !bytes.iter().any(|&b| b == b'*' || b == b'{') {
                    return Part::Exact(bytes.to_vec());
                }
                let choices = match bytes.strip_prefix(b"{").and_then(|b| b.strip_suffix(b"}")) {
                    Some(inner) => inner.split(|&b| b == b',').map(<[u8]>::to_vec).collect(),
                    None => vec![bytes.to_vec()],
                };
                Part::Glob(choices)
            })
            .collect();
        let index = self.rows.len();
        let by_length = if row.rule == Rule::File {
            &mut self.files
        } else {
            &mut self.dirs
        };
        by_length.entry(parts.len()).or_default().push(index);
        self.parts.push(parts);
        self.rows.push(row);
    }

    // The row for parent/name, which has comps components: the one with the most exact
    // components, then one that is no catch-all, then the first
    fn find(&self, parent: &Path, name: &OsStr, comps: usize, file: bool) -> Option<usize> {
        let rows = if file { &self.files } else { &self.dirs }.get(&comps)?;
        let mut found: Option<usize> = None;
        for &index in rows {
            let (last, rest) = self.parts[index].split_last()?;
            let fits = last.matches(name.as_bytes())
                && parent
                    .components()
                    .rev()
                    .zip(rest.iter().rev())
                    .all(|(component, part)| part.matches(component.as_os_str().as_bytes()));
            if !fits
                || (self.rows[index].rule == Rule::NoUnderscore
                    && name.as_bytes().starts_with(b"_"))
            {
                continue;
            }
            let rank = |row: usize| {
                let exact = self.parts[row]
                    .iter()
                    .filter(|part| matches!(part, Part::Exact(_)))
                    .count();
                (exact, !matches!(self.rows[row].rule, Rule::Rest(_)))
            };
            if found.is_none_or(|earlier| rank(index) > rank(earlier)) {
                found = Some(index);
            }
        }
        found
    }

    // The folder a row needs to see in its folder
    fn marker(&self, row: usize) -> Option<&'static str> {
        match self.rows[row].rule {
            Rule::Holding(marker) => Some(marker),
            _ => None,
        }
    }
}

// The folders an mclean run set aside to delete and did not, where it sets them aside
fn leftover_rows() -> Vec<(String, Group, &'static str, &'static str, Rule)> {
    aside_folders()
        .into_iter()
        .map(|folder| {
            let path = if folder.is_empty() {
                format!("{ASIDE}*")
            } else {
                format!("{folder}/{ASIDE}*")
            };
            let how = "the next mclean run deletes it";
            (path, Group::Mclean, LEFTOVER.what, how, Rule::Plain)
        })
        .collect()
}

// The rows of what mclean cleans, from its table of home caches. A Versions row holds the cache's
// texts for the older versions it lists. Logs and uv's cache, of which mclean removes a part, have
// rows of their own in CATALOG.
fn cache_rows(cache: &'static Cache) -> Vec<(String, Group, &'static str, &'static str, Rule)> {
    let (path, what, back) = (cache.path, cache.what, cache.back);
    let versions = |pattern: &str, scheme| {
        vec![(
            format!("{path}/{pattern}"),
            Group::Sized,
            what,
            back,
            Rule::Versions(scheme),
        )]
    };
    match cache.shape {
        Shape::Whole | Shape::Unused => {
            vec![(path.to_string(), Group::Mclean, what, back, Rule::Plain)]
        }
        Shape::AllBut(kept) => {
            // Sized, so the cache's row leaves them out; one that is a file matches no row
            let mut rows = vec![(path.to_string(), Group::Mclean, what, back, Rule::Plain)];
            rows.extend(
                kept.iter()
                    .map(|name| (format!("{path}/{name}"), Group::Sized, "", "", Rule::Plain)),
            );
            rows
        }
        // Its folders and its files, one item between them
        Shape::Only(patterns) => {
            let path = format!("{path}/{{{}}}", patterns.join(","));
            vec![
                (path.clone(), Group::Mclean, what, back, Rule::Plain),
                (path, Group::Mclean, what, back, Rule::File),
            ]
        }
        Shape::Plugins => versions("*", Scheme::Plugin),
        Shape::Generations => versions("v*", Scheme::Generation),
        Shape::Obsolete(..) => versions("*", Scheme::Extension),
        Shape::OldFiles | Shape::Command(..) => Vec::new(),
    }
}

// ----- The roots of the walk -----

// A folder (or file) with a size of its own in the report
#[derive(Debug)]
pub(crate) struct Node {
    pub(crate) path: PathBuf,
    // What the report calls it, if not its path
    name: Option<String>,
    parent: Option<usize>,
    // A total of the roots below it, never listed itself
    rollup: bool,
    // The catalog row it matched, and whether that row's marker folder was seen in it
    hit: Option<usize>,
    confirmed: bool,
    // Its own bytes during the walk; with those of the nodes below it once rolled up
    pub(crate) bytes: u64,
}

impl Node {
    fn new(path: PathBuf, parent: Option<usize>) -> Node {
        Node {
            path,
            name: None,
            parent,
            rollup: false,
            hit: None,
            confirmed: true,
            bytes: 0,
        }
    }
}

// A place that is not opened, and why
#[derive(Debug)]
pub(crate) struct Unopened {
    pub(crate) path: PathBuf,
    pub(crate) tier: Tier,
    pub(crate) note: Option<String>,
}

// A guarded place: opened only if the scope allows it
struct Place {
    path: PathBuf,
    tier: Tier,
    note: Option<&'static str>,
    // A cloud provider's folder: listed only with downloads off
    cloud: bool,
    // Opened when it holds the current directory, in a terminal. ~/Library/CloudStorage is not:
    // only the provider's folder holding it is, since each provider asks on its own.
    for_cwd: bool,
    // The total it counts toward once opened
    parent: Option<usize>,
}

impl Place {
    fn new(path: PathBuf, tier: Tier, note: Option<&'static str>, parent: Option<usize>) -> Place {
        Place {
            path,
            tier,
            note,
            cloud: false,
            for_cwd: true,
            parent,
        }
    }

    fn cloud(path: PathBuf, note: &'static str, parent: Option<usize>) -> Place {
        Place {
            cloud: true,
            ..Place::new(path, Tier::Ask, Some(note), parent)
        }
    }
}

// What the walk starts from
struct Start {
    nodes: Vec<Node>,
    items: Vec<Item>,
    // Build output that is a root itself: its kind, its own blocks and its node
    builds: Vec<(Kind, u64, usize)>,
    // The home folder, by device and inode
    home: Option<(u64, u64)>,
    // Files with more than one link met before the walk, in ~ or as roots: node, folder, the file
    linked: Vec<(usize, PathBuf, Sighting)>,
    protected: HashSet<(u64, u64)>,
    // The home caches, and the folders where coding agents work, by device and inode: where in
    // these Cargo's own files tell build output
    caches: HashSet<(u64, u64)>,
    work: HashMap<(u64, u64), Builds>,
    unopened: Vec<Unopened>,
    cloud: Vec<PathBuf>,
}

fn push_total(nodes: &mut Vec<Node>, path: PathBuf, parent: Option<usize>) -> usize {
    nodes.push(Node {
        rollup: true,
        ..Node::new(path, parent)
    });
    nodes.len() - 1
}

// Whether a listing holds a package.json and a Cargo.toml: regular files of exactly these names, as
// mclean's scan sees them
fn manifests(entries: &[Entry]) -> (bool, bool) {
    let has_file = |name: &str| {
        entries
            .iter()
            .any(|entry| entry.name == name && entry.meta.as_ref().is_ok_and(fs::Metadata::is_file))
    };
    (has_file("package.json"), has_file("Cargo.toml"))
}

// Whether a build ran in the folder of a listing
fn ran_in(entries: &[Entry]) -> bool {
    entries.iter().any(|entry| entry.name == guards::RUSTC_INFO)
}

// The build output a folder of this name is, next to those manifests, as mclean's scan finds it
fn build_kind(name: &OsStr, (js, rs): (bool, bool)) -> Option<Kind> {
    match name.to_str() {
        Some("node_modules") if js => Some(Kind::NodeModules),
        Some(".next") if js => Some(Kind::Next),
        Some("target") if rs => Some(Kind::Target),
        _ => None,
    }
}

// The roots and the places left out, from listing home, ~/Library and the folders whose entries
// are roots. Everything else about them comes from lstat, which never makes macOS ask.
fn start(places: &Places, scope: Scope, io: &Io<'_>, catalog: &Catalog) -> Start {
    let all = scope == Scope::All;
    let home = &places.home;
    let library = home.join("Library");
    let list = |dir: &Path| (io.list)(dir).unwrap_or_default();
    // The build output each listing holds: a root can be build output itself
    let mut beside: HashMap<PathBuf, Kind> = HashMap::new();
    // The folders among them with a package.json
    let mut packages: HashSet<PathBuf> = HashSet::new();
    // And those a build ran in
    let mut built: HashSet<PathBuf> = HashSet::new();
    let mut note_builds = |dir: &Path, entries: &[Entry]| {
        let found = manifests(entries);
        if found.0 {
            packages.insert(dir.to_path_buf());
        }
        if dir != home && ran_in(entries) {
            built.insert(dir.to_path_buf());
        }
        for entry in entries {
            if let Some(kind) = build_kind(&entry.name, found) {
                beside.insert(dir.join(&entry.name), kind);
            }
        }
    };
    let home_id = fs::symlink_metadata(home)
        .ok()
        .filter(fs::Metadata::is_dir)
        .map(|meta| (meta.dev(), meta.ino()));
    let mut nodes = Vec::new();
    let tilde = push_total(&mut nodes, home.clone(), None);
    let files = nodes.len();
    nodes.push(Node {
        name: Some("~ (files)".to_string()),
        ..Node::new(home.clone(), Some(tilde))
    });
    let lib = push_total(&mut nodes, library.clone(), Some(tilde));
    let support = push_total(&mut nodes, library.join("Application Support"), Some(lib));
    let caches = push_total(&mut nodes, library.join("Caches"), Some(lib));
    let mut roots: Vec<(PathBuf, Option<usize>)> = Vec::new();
    let mut guarded: Vec<Place> = Vec::new();
    let mut linked = Vec::new();

    let entries = list(home);
    note_builds(home, &entries);
    for entry in entries {
        let Ok(meta) = &entry.meta else {
            continue;
        };
        let path = home.join(&entry.name);
        if !meta.is_dir() {
            // A file with more links counts once, for the folder whose path sorts first
            if meta.is_file() && meta.nlink() > 1 {
                let file = Sighting {
                    id: (meta.dev(), meta.ino()),
                    bytes: disk_bytes(meta),
                    links: meta.nlink(),
                    target: None,
                };
                linked.push((files, home.clone(), file));
            } else {
                nodes[files].bytes += disk_bytes(meta);
            }
            continue;
        }
        let name = entry.name.to_string_lossy();
        match &*name {
            "Library" => {}
            "Desktop" | "Documents" | "Downloads" => {
                guarded.push(Place::new(path, Tier::Ask, None, Some(tilde)));
            }
            ".Trash" => guarded.push(Place::new(
                path,
                Tier::Closed,
                Some(TRASH_HINT),
                Some(tilde),
            )),
            _ if HOME_CLOUD.iter().any(|prefix| name.starts_with(prefix)) => {
                guarded.push(Place::cloud(path, CLOUD_HINT, Some(tilde)));
            }
            _ if is_photos_library(&entry.name) => {
                guarded.push(Place::new(path, Tier::Ask, Some(PHOTOS_HINT), Some(tilde)));
            }
            _ => roots.push((path, Some(tilde))),
        }
    }

    let entries = list(&library);
    note_builds(&library, &entries);
    for entry in entries {
        let Ok(meta) = &entry.meta else {
            continue;
        };
        let path = library.join(&entry.name);
        if !meta.is_dir() {
            roots.push((path, Some(lib)));
            continue;
        }
        let name = entry.name.to_string_lossy();
        match &*name {
            "Caches" => {
                let inner = list(&path);
                note_builds(&path, &inner);
                let found = inner.into_iter().map(|e| (path.join(e.name), Some(caches)));
                roots.extend(found);
            }
            "Application Support" => {
                let inner = list(&path);
                note_builds(&path, &inner);
                for entry in inner {
                    let at = path.join(&entry.name);
                    match entry.name.to_str() {
                        Some(name) if SUPPORT_NEVER.contains(&name) => {
                            guarded.push(Place::new(at, Tier::Never, None, None));
                        }
                        Some("MobileSync") => {
                            guarded.push(Place::new(
                                at,
                                Tier::Closed,
                                Some(BACKUPS_HINT),
                                Some(support),
                            ));
                        }
                        Some(name) if SUPPORT_CLOSED.contains(&name) => {
                            guarded.push(Place::new(at, Tier::Closed, None, Some(support)));
                        }
                        _ => roots.push((at, Some(support))),
                    }
                }
            }
            name if LIBRARY_ALLOWED.contains(&name) => roots.push((path, Some(lib))),
            name if LIBRARY_NEVER.contains(&name) => {
                guarded.push(Place::new(path, Tier::Never, None, None));
            }
            // Each provider's folder asks; the folder of them is not even listed without --all
            "CloudStorage" if all => {
                let total = push_total(&mut nodes, path.clone(), Some(lib));
                let providers = list(&path);
                note_builds(&path, &providers);
                for provider in providers {
                    guarded.push(Place::cloud(
                        path.join(provider.name),
                        CLOUD_HINT,
                        Some(total),
                    ));
                }
            }
            "CloudStorage" => {
                // The one provider holding the current directory, named from its path
                let holding = places.cwd.as_ref().and_then(|cwd| {
                    let inside = cwd.strip_prefix(&path).ok()?;
                    Some(path.join(inside.components().next()?))
                });
                if let Some(provider) = holding {
                    guarded.push(Place::cloud(provider, CLOUD_HINT, Some(lib)));
                }
                guarded.push(Place {
                    for_cwd: false,
                    ..Place::cloud(path, CLOUD_HINT, Some(lib))
                });
            }
            "Mobile Documents" => guarded.push(Place::cloud(path, ICLOUD_HINT, Some(lib))),
            _ => guarded.push(Place::new(path, Tier::Closed, None, Some(lib))),
        }
    }

    for (path, take) in &places.system {
        match take {
            Take::Whole => roots.push((path.clone(), None)),
            // The home folder's entries are roots already, and its own files "~ (files)"; Apple's
            // TCC folder in it (HOME=/Library/Application Support) stays unopened all the same
            Take::Entries if path == home => {
                let tcc = path.join("com.apple.TCC");
                if fs::symlink_metadata(&tcc).is_ok() {
                    guarded.push(Place::new(tcc, Tier::Never, None, None));
                }
            }
            Take::Owned if path == home => {}
            Take::Entries => {
                let total = push_total(&mut nodes, path.clone(), None);
                let entries = list(path);
                note_builds(path, &entries);
                for entry in entries {
                    let at = path.join(&entry.name);
                    if entry.name == "com.apple.TCC" {
                        guarded.push(Place::new(at, Tier::Never, None, None));
                    } else {
                        roots.push((at, Some(total)));
                    }
                }
            }
            Take::Owned => {
                let total = push_total(&mut nodes, path.clone(), None);
                nodes[total].name = Some(format!("{} (yours)", path.display()));
                let entries = list(path);
                note_builds(path, &entries);
                for entry in entries {
                    if entry
                        .meta
                        .as_ref()
                        .is_ok_and(|meta| meta.uid() == places.uid)
                    {
                        roots.push((path.join(entry.name), Some(total)));
                    }
                }
            }
        }
    }
    if let Some(temp) = &places.temp {
        roots.push((temp.clone(), None));
    }
    if let Some(cache) = &places.cache {
        guarded.push(Place::new(
            cache.clone(),
            Tier::Closed,
            Some(CACHE_NOTE),
            None,
        ));
    }

    let holding_cwd = &places.holding_cwd;
    let mut protected = HashSet::new();
    let mut unopened = Vec::new();
    for place in guarded {
        let id = fs::symlink_metadata(&place.path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()));
        let holds_cwd = id.is_some_and(|id| holding_cwd.contains(&id));
        let downloads_off = !place.cloud || places.cloud_guard;
        let open = match place.tier {
            Tier::Never => false,
            _ if all => downloads_off,
            Tier::Ask => place.for_cwd && holds_cwd && places.terminal && downloads_off,
            Tier::Closed => false,
        };
        if open {
            roots.push((place.path, place.parent));
            continue;
        }
        let Some(id) = id else {
            continue;
        };
        protected.insert(id);
        let note = if place.tier != Tier::Never && !downloads_off {
            Some(NO_GUARD_NOTE)
        } else if place.tier == Tier::Ask && holds_cwd && !places.terminal {
            Some(if place.for_cwd {
                CWD_NOTE
            } else {
                CLOUD_CWD_NOTE
            })
        } else {
            place.note
        };
        unopened.push(Unopened {
            path: place.path,
            tier: place.tier,
            note: note.map(String::from),
        });
    }

    // The home caches, by device and inode: mclean's scan leaves them to their own step
    let ids = |folders: Vec<PathBuf>| -> HashSet<(u64, u64)> {
        folders
            .iter()
            .filter_map(|folder| fs::symlink_metadata(folder).ok())
            .filter(fs::Metadata::is_dir)
            .map(|meta| (meta.dev(), meta.ino()))
            .collect()
    };
    let cache_ids = ids(super::caches::roots(home));
    let mut work = HashMap::new();
    for place in guards::work_places(home) {
        let builds = if guards::built_around(&place, home) {
            Builds::No
        } else {
            Builds::Below
        };
        work.extend(ids(vec![place]).into_iter().map(|id| (id, builds)));
    }
    // Each root once: one inside another is part of it
    roots.sort_by(|a, b| a.0.cmp(&b.0));
    let mut items = Vec::new();
    let mut cloud = Vec::new();
    let mut builds = Vec::new();
    let mut outer: Option<PathBuf> = None;
    for (path, parent) in roots {
        if outer.as_ref().is_some_and(|outer| path.starts_with(outer)) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        outer = Some(path.clone());
        let dir = meta.is_dir();
        let id = (meta.dev(), meta.ino());
        // Mounted from another device: never entered
        let mounted = path
            .parent()
            .and_then(|up| fs::symlink_metadata(up).ok())
            .is_some_and(|up| up.dev() != meta.dev());
        if dir && mounted {
            continue;
        }
        let name = path.file_name().unwrap_or_default();
        // A Photos library opens by default only when it holds the current directory, in a terminal
        let photos = is_photos_library(name);
        let holds_cwd = holding_cwd.contains(&id);
        if dir && (protected.contains(&id) || (!all && photos && !(holds_cwd && places.terminal))) {
            let note = match (photos, holds_cwd) {
                (true, true) => Some(CWD_NOTE),
                (true, false) => Some(PHOTOS_HINT),
                (false, _) => None,
            };
            unopened.push(Unopened {
                path,
                tier: Tier::Ask,
                note: note.map(String::from),
            });
            continue;
        }
        let comps = path.components().count();
        let hit = path
            .parent()
            .and_then(|up| catalog.find(up, name, comps, !dir));
        let marker = hit.and_then(|row| catalog.marker(row));
        // A file with more links counts once, for the folder whose path sorts first
        let shared = meta.is_file() && meta.nlink() > 1;
        let node = nodes.len();
        nodes.push(Node {
            hit,
            confirmed: marker.is_none(),
            bytes: if shared { 0 } else { disk_bytes(&meta) },
            ..Node::new(path.clone(), parent)
        });
        if shared {
            let file = Sighting {
                id,
                bytes: disk_bytes(&meta),
                links: meta.nlink(),
                target: None,
            };
            let folder = path.parent().map(Path::to_path_buf).unwrap_or_default();
            linked.push((node, folder, file));
        }
        if !dir {
            continue;
        }
        if is_dataless(meta.st_flags()) {
            cloud.push(path);
            continue;
        }
        let in_project = path.parent().is_some_and(|up| packages.contains(up));
        // What mclean's scan leaves alone, run in the home folder: the home caches, folders set
        // aside, ~/Library, the hidden folders and those for apps and media in home, the system
        // folders, app bundles, a node_modules with no package.json beside it. Of the hidden
        // folders, those where coding agents work are scanned, for Rust build folders only.
        let rust_only = work.contains_key(&id);
        let untouched = cache_ids.contains(&id)
            || is_aside(name)
            || path.starts_with(&library)
            || (path.parent() == Some(home.as_path()) && guards::apart_at_home(name) && !rust_only)
            || places.guarded.over(&path).is_some()
            || super::is_app_bundle(&path, name)
            || (name == "node_modules" && !in_project);
        // Build output and log folders as mclean's scan finds them, the root itself included
        let build = beside.get(&path).filter(|_| !untouched).map(|&kind| {
            builds.push((kind, disk_bytes(&meta), node));
            builds.len() - 1
        });
        let network = matches!(name.to_str(), Some("devnet" | "testnet" | "mainnet"));
        let in_logs = path.parent().and_then(Path::file_name) == Some(OsStr::new("logs"));
        let logs = !untouched && network && in_logs;
        let git = name == ".git";
        // A root with no total was not listed with others: a scan would start in it
        let ran = path.parent().is_some_and(|up| built.contains(up));
        let builds_by = match parent {
            _ if ran => Builds::No,
            None => Builds::Below,
            Some(_) => work.get(&id).copied().unwrap_or(Builds::Here),
        };
        items.push(Item {
            path,
            comps,
            node,
            root: node,
            depth: 0,
            dev: meta.dev(),
            flags: meta.st_flags(),
            build,
            git,
            logs,
            untouched,
            rust_only,
            builds: builds_by,
            in_project,
            home: Some(id) == home_id,
            marker,
        });
    }
    Start {
        nodes,
        items,
        builds,
        home: home_id,
        linked,
        protected,
        caches: cache_ids,
        work,
        unopened,
        cloud,
    }
}

// ----- The walk -----

// A folder the walk lists
struct Item {
    path: PathBuf,
    // Components of path, to match catalog rows
    comps: usize,
    // The node its bytes go to, its root's node, and how far below the root it is
    node: usize,
    root: usize,
    depth: usize,
    // The root's device: the walk never leaves it
    dev: u64,
    // Its st_flags, which say why it may not be readable
    flags: u32,
    // The build output it is part of, as mclean's scan finds it, and whether it is inside a .git or
    // a log folder (logs/devnet, logs/testnet, logs/mainnet)
    build: Option<usize>,
    git: bool,
    logs: bool,
    // In what mclean's scan leaves alone: a home cache, a folder set aside, a system folder,
    // ~/Library, a hidden folder or one for apps or media in the home folder, an app bundle, a
    // node_modules with no package.json beside it, a build folder that holds something else. No
    // build output, log folder or o1js cache is found there.
    untouched: bool,
    // Where a coding agent works: only Rust build folders are found there
    rust_only: bool,
    // Where Cargo's own files tell build output
    builds: Builds,
    // A package.json is beside it: mclean's scan cleans an o1js cache in it
    in_project: bool,
    // It is the home folder: a root, or met in a folder that holds it. Its own files count before
    // the walk, as "~ (files)".
    home: bool,
    // The folder its node's catalog row needs to see in it
    marker: Option<&'static str>,
}

// Why a folder could not be listed
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Refusal {
    // EPERM: macOS privacy protection, which Full Disk Access lifts
    Privacy,
    // EACCES: the folder's own owner or mode
    Permissions,
    // EPERM on a data vault: macOS keeps it from every app
    Vault,
    // EPERM under System Integrity Protection
    Sip,
    Other(String),
}

// What a cleanup would count a hard-linked file for
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Build(usize),
    Logs,
    // The keys in the folder that holds it
    Keys,
}

// A folder holding an o1js cache
struct Keys {
    // The node its bytes count in
    node: usize,
    // mclean's scan cleans it: a package.json is beside it
    in_project: bool,
    // What its keys take, a hard-linked one counted as the scan does
    bytes: u64,
}

// A file with more than one link: its blocks count once, for the folder whose path sorts first,
// whichever thread met it first
struct Linked {
    bytes: u64,
    links: u64,
    seen: u64,
    folder: Arc<Path>,
    node: usize,
    // Counted for build output or old logs as settle_shared does: when all its links are there,
    // and none is in build output a cleanup keeps
    target: Option<Target>,
    planned: bool,
    // The build output its links were met in, while all were planned: the first, then any other
    build: Option<usize>,
    more_builds: Vec<usize>,
}

struct Sighting {
    id: (u64, u64),
    bytes: u64,
    links: u64,
    target: Option<Target>,
}

// A folder found in a listing
struct Child {
    item: Item,
    // It gets a node of its own, for the row it matched if any
    sized: bool,
    hit: Option<usize>,
    // It starts build output of this kind
    build: Option<Kind>,
    // Its own blocks
    bytes: u64,
}

// What one listing found, worked out without the lock
#[derive(Default)]
struct Batch {
    // Bytes for the item's node, its build output and old log files
    own: u64,
    build: u64,
    old_logs: Tally,
    // The bytes of o1js's cache in the listing, if it holds one
    keys: Option<u64>,
    children: Vec<Child>,
    // Catalog rows that are files: path, bytes, row
    files: Vec<(PathBuf, u64, usize)>,
    linked: Vec<Sighting>,
    // The listing holds the folder the item's row needs
    marked: bool,
    active: Option<PathBuf>,
    refused: Option<Refusal>,
    cloud: Vec<PathBuf>,
    // Guarded places in the listing, and whether each holds the current directory
    skipped: Vec<(PathBuf, bool)>,
    // A folder in it is on another device: build output the item is in stays, as in mclean's scan
    foreign: bool,
}

// What every worker reads
struct Rules {
    catalog: Catalog,
    protected: HashSet<(u64, u64)>,
    // The home caches, the folders where coding agents work, and the home folder, by device and
    // inode
    caches: HashSet<(u64, u64)>,
    work: HashMap<(u64, u64), Builds>,
    home: Option<(u64, u64)>,
    scope: Scope,
    // The current directory and the folders above it, and whether macOS may ask about them
    holding_cwd: HashSet<(u64, u64)>,
    terminal: bool,
    cutoff: SystemTime,
    // The folder whose active_release names the Solana release in use
    solana: PathBuf,
}

// The walk's state, under one lock
#[derive(Default)]
struct Walk {
    stack: Vec<Item>,
    // Items queued or being listed: the walk ends at 0
    pending: usize,
    nodes: Vec<Node>,
    // Build output: its kind, its bytes, and the node of the folder it starts at
    builds: Vec<(Kind, u64, usize)>,
    // Build output with another device inside: mclean's scan keeps it, so it counts for nothing
    dropped: HashSet<usize>,
    old_logs: Tally,
    // The old log files' bytes by the node they count in
    log_bytes: HashMap<usize, u64>,
    keys: BTreeMap<PathBuf, Keys>,
    linked: HashMap<(u64, u64), Linked>,
    // Folders that could not be listed, by root and why: how many below it, 0 for the root itself
    refused: HashMap<(usize, Refusal), u32>,
    cloud: Vec<PathBuf>,
    // Guarded places met below a root, and whether each holds the current directory
    skipped: Vec<(PathBuf, bool)>,
    active: Option<PathBuf>,
    folders: u64,
    bytes: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// Lists every item and what it holds, on up to WORKERS threads, printing progress to stderr
fn walk_roots(
    items: Vec<Item>,
    nodes: Vec<Node>,
    builds: Vec<(Kind, u64, usize)>,
    rules: &Rules,
    io: &Io<'_>,
) -> Walk {
    let pending = items.len();
    let state = Mutex::new(Walk {
        stack: items,
        pending,
        nodes,
        builds,
        ..Walk::default()
    });
    let wake = Condvar::new();
    let workers = thread::available_parallelism()
        .map_or(1, NonZero::get)
        .min(WORKERS);
    let (done, finished) = mpsc::channel::<()>();
    let (state_ref, wake_ref) = (&state, &wake);
    thread::scope(|threads| {
        for _ in 0..workers {
            let done = done.clone();
            threads.spawn(move || {
                // Dropped as the worker ends, by a panic too, so the loop below ends
                let _done = done;
                work(state_ref, wake_ref, rules, io);
            });
        }
        drop(done);
        while let Err(RecvTimeoutError::Timeout) = finished.recv_timeout(PROGRESS) {
            let walk = lock(state_ref);
            err!(
                "Measured {} in {} folders...",
                format_size(walk.bytes),
                thousands(walk.folders)
            );
        }
    });
    state.into_inner().unwrap_or_else(PoisonError::into_inner)
}

// Takes items until none is left or being listed
fn work(state: &Mutex<Walk>, wake: &Condvar, rules: &Rules, io: &Io<'_>) {
    loop {
        let item = {
            let mut walk = lock(state);
            loop {
                if let Some(item) = walk.stack.pop() {
                    break item;
                }
                if walk.pending == 0 {
                    return;
                }
                walk = wake.wait(walk).unwrap_or_else(PoisonError::into_inner);
            }
        };
        let mut finish = Finish {
            state,
            wake,
            item,
            batch: None,
        };
        let listing = (io.list)(&finish.item.path);
        if let Ok(entries) = &listing
            && let Some(bytes) = settle_build(&mut finish.item, entries)
        {
            let mut walk = lock(state);
            walk.builds.push((Kind::Target, bytes, finish.item.node));
            finish.item.build = Some(walk.builds.len() - 1);
        }
        finish.batch = Some(examine(&finish.item, listing, rules));
    }
}

// Adds an item's batch and counts it done when dropped, also by a panic, so no worker waits forever
struct Finish<'a> {
    state: &'a Mutex<Walk>,
    wake: &'a Condvar,
    item: Item,
    batch: Option<Batch>,
}

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        let mut walk = lock(self.state);
        let queued = match self.batch.take() {
            Some(batch) => walk.apply(&self.item, batch),
            None => false,
        };
        walk.pending -= 1;
        if queued || walk.pending == 0 {
            self.wake.notify_all();
        }
    }
}

// Goes by Cargo's own files in a folder, as mclean's scan does, where the listing shows that a build
// ran in it: the folder's own blocks if it is build output, whatever its name
fn settle_build(item: &mut Item, entries: &[Entry]) -> Option<u64> {
    let elsewhere = item.untouched || item.git || item.logs || item.home || item.build.is_some();
    if elsewhere || item.builds == Builds::No || !ran_in(entries) {
        return None;
    }
    let made = if item.builds == Builds::Here {
        guards::cargo_made(&item.path)
    } else {
        CargoMade::Around
    };
    match made {
        CargoMade::No => None,
        CargoMade::Around => {
            item.builds = Builds::No;
            None
        }
        CargoMade::Shared(_) => {
            item.untouched = true;
            None
        }
        CargoMade::Whole(_) => {
            let meta = fs::symlink_metadata(&item.path);
            Some(meta.map_or(0, |meta| disk_bytes(&meta)))
        }
    }
}

// Works out what a listing holds
fn examine(item: &Item, listing: io::Result<Vec<Entry>>, rules: &Rules) -> Batch {
    let mut batch = Batch::default();
    let entries = match listing {
        Ok(entries) => entries,
        Err(e) if is_cloud_error(&e) => {
            batch.cloud.push(item.path.clone());
            return batch;
        }
        Err(e) if gone(&e) => return batch,
        Err(e) => {
            batch.refused = Some(refusal(&e, item.flags));
            return batch;
        }
    };
    let found = manifests(&entries);
    // opam 2 keeps a switch's state in a folder named .opam-switch
    batch.marked = item.marker.is_some_and(|marker| {
        entries.iter().any(|entry| {
            entry.name == marker && entry.meta.as_ref().is_ok_and(fs::Metadata::is_dir)
        })
    });
    let in_logs = item.path.file_name().is_some_and(|name| name == "logs");
    let solana = item.path == rules.solana;
    // Where build output and log folders can start: not inside either, nor in a .git, nor in what
    // mclean's scan leaves alone
    let free = item.build.is_none() && !item.git && !item.logs && !item.untouched;
    let keys: HashSet<&str> = if free && !item.rust_only {
        let files = entries
            .iter()
            .filter(|entry| entry.meta.as_ref().is_ok_and(fs::Metadata::is_file))
            .map(|entry| entry.name.as_os_str());
        super::key_entries(files).into_iter().collect()
    } else {
        HashSet::new()
    };
    let is_key = |name: &OsStr| {
        let name = name.to_str();
        name.is_some_and(|name| keys.contains(name.strip_suffix(KEY_HEADER).unwrap_or(name)))
    };
    batch.keys = (!keys.is_empty()).then_some(0);
    for entry in &entries {
        let Ok(meta) = &entry.meta else {
            continue;
        };
        let bytes = disk_bytes(meta);
        let name = entry.name.as_os_str();
        if meta.is_dir() {
            // Another volume mounted here: never entered, and removing build output holding it
            // would empty it
            if meta.dev() != item.dev {
                batch.foreign |= item.build.is_some();
                continue;
            }
            let path = item.path.join(name);
            let id = (meta.dev(), meta.ino());
            // A Photos library opens by default only when it holds the current directory, in a
            // terminal
            let holds_cwd = rules.holding_cwd.contains(&id);
            let guarded = rules.protected.contains(&id)
                || (rules.scope == Scope::Default
                    && is_photos_library(name)
                    && !(holds_cwd && rules.terminal));
            if guarded {
                batch.skipped.push((path, holds_cwd));
                continue;
            }
            if is_dataless(meta.st_flags()) {
                batch.cloud.push(path);
                continue;
            }
            // The home folder's Library, hidden folders and those for apps and media, where the
            // walk meets the home folder in a folder holding it; an app bundle, which mclean's scan
            // never enters. Where a coding agent works, all but Rust build folders.
            let place = rules.work.get(&id).copied();
            let work = place.is_some();
            let kind = build_kind(name, found);
            let network = matches!(name.to_str(), Some("devnet" | "testnet" | "mainnet"));
            let not_rust = kind.is_some_and(|kind| kind != Kind::Target) || (in_logs && network);
            let untouched = (item.untouched && !work)
                || rules.caches.contains(&id)
                || is_aside(name)
                || (item.home && guards::apart_at_home(name) && !work)
                || super::is_app_bundle(&path, name)
                || (name == "node_modules" && !found.0)
                || (item.rust_only && not_rust);
            let build = kind.filter(|_| free && !untouched);
            let comps = item.comps + 1;
            let hit = rules.catalog.find(&item.path, name, comps, false);
            let depth = item.depth + 1;
            batch.children.push(Child {
                sized: depth <= SIZED_DEPTH || hit.is_some(),
                hit,
                build,
                bytes,
                item: Item {
                    path,
                    comps,
                    node: item.node,
                    root: item.root,
                    depth,
                    dev: item.dev,
                    flags: meta.st_flags(),
                    build: item.build,
                    git: item.git || name == ".git",
                    logs: item.logs || (free && !untouched && in_logs && network),
                    untouched,
                    rust_only: item.rust_only || work,
                    builds: match (place, item.builds) {
                        (Some(builds), _) => builds,
                        (None, Builds::No) => Builds::No,
                        (None, _) => Builds::Here,
                    },
                    in_project: found.0,
                    home: rules.home == Some(id),
                    marker: hit.and_then(|row| rules.catalog.marker(row)),
                },
            });
            continue;
        }
        // Counted before the walk, which may never reach the home folder
        if item.home {
            continue;
        }
        if solana && name == "active_release" && meta.is_symlink() {
            let link = item.path.join(name);
            batch.active = fs::read_link(&link).ok().map(|to| item.path.join(to));
        }
        let file = meta.is_file();
        let old = item.logs && !item.git && file && is_old(meta, rules.cutoff);
        if old {
            batch.old_logs.count += 1;
        }
        let key = file && is_key(name);
        if file && meta.nlink() > 1 {
            let target = match item.build {
                Some(build) => Some(Target::Build(build)),
                None if key && item.in_project => Some(Target::Keys),
                None => old.then_some(Target::Logs),
            };
            batch.linked.push(Sighting {
                id: (meta.dev(), meta.ino()),
                bytes,
                links: meta.nlink(),
                target,
            });
            continue;
        }
        if item.build.is_some() {
            batch.build += bytes;
        }
        if old {
            batch.old_logs.bytes += bytes;
        }
        if key {
            *batch.keys.get_or_insert(0) += bytes;
        }
        let row = file
            .then(|| rules.catalog.find(&item.path, name, item.comps + 1, true))
            .flatten();
        match row {
            Some(row) => batch.files.push((item.path.join(name), bytes, row)),
            None => batch.own += bytes,
        }
    }
    batch
}

fn refusal(e: &io::Error, flags: u32) -> Refusal {
    const EPERM: i32 = 1;
    const EACCES: i32 = 13;
    match e.raw_os_error() {
        Some(EPERM) if flags & UF_DATAVAULT != 0 => Refusal::Vault,
        Some(EPERM) if flags & SF_RESTRICTED != 0 => Refusal::Sip,
        Some(EPERM) => Refusal::Privacy,
        Some(EACCES) => Refusal::Permissions,
        _ => Refusal::Other(e.to_string()),
    }
}

impl Walk {
    // Adds what one listing found, under the lock. Whether it queued folders.
    fn apply(&mut self, item: &Item, batch: Batch) -> bool {
        let node = item.node;
        self.folders += 1;
        self.bytes += batch.own;
        self.nodes[node].bytes += batch.own;
        if let Some(build) = item.build {
            self.builds[build].1 += batch.build;
        }
        self.old_logs.count += batch.old_logs.count;
        self.old_logs.bytes += batch.old_logs.bytes;
        if batch.old_logs.bytes > 0 {
            *self.log_bytes.entry(node).or_default() += batch.old_logs.bytes;
        }
        if let Some(bytes) = batch.keys {
            let in_project = item.in_project;
            let keys = Keys {
                node,
                in_project,
                bytes,
            };
            self.keys.insert(item.path.clone(), keys);
        }
        if batch.marked {
            self.nodes[node].confirmed = true;
        }
        if batch.foreign
            && let Some(build) = item.build
        {
            self.dropped.insert(build);
        }
        if let Some(refusal) = batch.refused {
            let below = self.refused.entry((item.root, refusal)).or_default();
            *below += u32::from(item.depth > 0);
        }
        self.cloud.extend(batch.cloud);
        self.skipped.extend(batch.skipped);
        if batch.active.is_some() {
            self.active = batch.active;
        }
        for (path, bytes, row) in batch.files {
            self.bytes += bytes;
            self.nodes.push(Node {
                hit: Some(row),
                bytes,
                ..Node::new(path, Some(node))
            });
        }
        if !batch.linked.is_empty() {
            let folder: Arc<Path> = Arc::from(item.path.as_path());
            for sighting in batch.linked {
                self.sight(node, &folder, sighting);
            }
        }
        let queued = !batch.children.is_empty();
        for child in batch.children {
            let mut next = child.item;
            if child.sized {
                self.nodes.push(Node {
                    hit: child.hit,
                    confirmed: next.marker.is_none(),
                    ..Node::new(next.path.clone(), Some(node))
                });
                next.node = self.nodes.len() - 1;
            }
            if let Some(kind) = child.build {
                self.builds.push((kind, 0, next.node));
                next.build = Some(self.builds.len() - 1);
            }
            self.nodes[next.node].bytes += child.bytes;
            if let Some(build) = next.build {
                self.builds[build].1 += child.bytes;
            }
            self.bytes += child.bytes;
            self.stack.push(next);
            self.pending += 1;
        }
        queued
    }

    // One link of a hard-linked file, met in folder, whose bytes go to node
    fn sight(&mut self, node: usize, folder: &Arc<Path>, seen: Sighting) {
        let build = match seen.target {
            Some(Target::Build(build)) => Some(build),
            _ => None,
        };
        let Some(linked) = self.linked.get_mut(&seen.id) else {
            self.linked.insert(
                seen.id,
                Linked {
                    bytes: seen.bytes,
                    links: seen.links,
                    seen: 1,
                    folder: Arc::clone(folder),
                    node,
                    target: seen.target,
                    planned: seen.target.is_some(),
                    build,
                    more_builds: Vec::new(),
                },
            );
            return;
        };
        linked.seen += 1;
        linked.planned &= seen.target.is_some();
        if !linked.planned {
            linked.more_builds = Vec::new();
        } else if let Some(build) = build {
            match linked.build {
                None => linked.build = Some(build),
                Some(first) if first != build && !linked.more_builds.contains(&build) => {
                    linked.more_builds.push(build);
                }
                Some(_) => {}
            }
        }
        if **folder < *linked.folder {
            linked.folder = Arc::clone(folder);
            linked.node = node;
            linked.target = seen.target;
        }
    }

    // Adds the hard-linked files, then rolls every node's bytes up into its parents
    fn settle(&mut self) {
        for linked in self.linked.values() {
            self.nodes[linked.node].bytes += linked.bytes;
            let kept = linked
                .build
                .iter()
                .chain(&linked.more_builds)
                .any(|build| self.dropped.contains(build));
            if linked.planned && linked.seen >= linked.links && !kept {
                match linked.target {
                    Some(Target::Build(build)) => self.builds[build].1 += linked.bytes,
                    Some(Target::Logs) => {
                        self.old_logs.bytes += linked.bytes;
                        *self.log_bytes.entry(linked.node).or_default() += linked.bytes;
                    }
                    Some(Target::Keys) => {
                        if let Some(keys) = self.keys.get_mut(&*linked.folder) {
                            keys.bytes += linked.bytes;
                        }
                    }
                    None => {}
                }
            }
        }
        // A node comes after its parent
        for index in (0..self.nodes.len()).rev() {
            if let Some(parent) = self.nodes[index].parent {
                let bytes = self.nodes[index].bytes;
                self.nodes[parent].bytes += bytes;
            }
        }
    }
}

// 418233 as "418,233"
fn thousands(count: u64) -> String {
    let digits = count.to_string();
    let mut shown = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            shown.push(',');
        }
        shown.push(digit);
    }
    shown
}

// ----- The commands -----

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Container {
    name: String,
    size: u64,
    used: u64,
    free: u64,
    volumes: Vec<Volume>,
    // It holds the startup volume
    root: bool,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Volume {
    name: String,
    role: String,
    mount: String,
    consumed: u64,
    reserve: Option<u64>,
}

// The APFS container holding / in `diskutil apfs list`
fn apfs_list(output: &str) -> Option<Container> {
    let mut containers: Vec<Container> = Vec::new();
    for raw in output.lines() {
        let line = raw.trim_start_matches(['|', ' ', '+', '-', '>', '<']);
        if let Some(rest) = line.strip_prefix("Container ") {
            containers.push(Container {
                name: rest
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_string(),
                ..Container::default()
            });
            continue;
        }
        let Some(container) = containers.last_mut() else {
            continue;
        };
        if line.starts_with("Volume ") {
            container.volumes.push(Volume::default());
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        // A number mclean cannot read shows as 0, not as no disk at all
        let bytes = value
            .split_whitespace()
            .next()
            .and_then(|number| number.parse::<u64>().ok());
        let root_mount = matches!(value, "/" | "/System/Volumes/Data");
        match (key.trim(), container.volumes.last_mut()) {
            ("Size (Capacity Ceiling)", None) => container.size = bytes.unwrap_or_default(),
            ("Capacity In Use By Volumes", None) => container.used = bytes.unwrap_or_default(),
            ("Capacity Not Allocated", None) => container.free = bytes.unwrap_or_default(),
            ("APFS Volume Disk (Role)", Some(volume)) => {
                let role = value
                    .split_once('(')
                    .map_or("", |(_, role)| role.trim_end_matches(')'));
                if role != "No specific role" {
                    volume.role = role.to_string();
                }
            }
            ("Name", Some(volume)) => {
                let name = value
                    .strip_suffix(" (Case-insensitive)")
                    .or_else(|| value.strip_suffix(" (Case-sensitive)"))
                    .unwrap_or(value);
                volume.name = name.to_string();
            }
            ("Mount Point", Some(volume)) => {
                volume.mount = value.to_string();
                container.root |= root_mount;
            }
            ("Snapshot Mount Point", Some(_)) => container.root |= value == "/",
            ("Capacity Consumed", Some(volume)) => volume.consumed = bytes.unwrap_or_default(),
            ("Capacity Reserve", Some(volume)) => volume.reserve = bytes,
            _ => {}
        }
    }
    containers.into_iter().find(|container| container.root)
}

// Swap in use, from `sysctl -n vm.swapusage`: "total = 38912.00M  used = 37481.31M  free = ..."
fn swap_used(output: &str) -> Option<u64> {
    let after = output.split("used = ").nth(1)?;
    let megabytes: f64 = after
        .split_whitespace()
        .next()?
        .strip_suffix('M')?
        .parse()
        .ok()?;
    (megabytes.is_finite() && megabytes >= 0.0).then(|| (megabytes * 1_048_576.0).round() as u64)
}

// A disk image attached now, and where its volumes are mounted
#[derive(Debug, PartialEq)]
pub(crate) struct Image {
    path: PathBuf,
    mounts: Vec<String>,
}

// The images in `hdiutil info`: an image-path line, then device lines whose third tab-separated
// field is a mount point
fn mounted_images(output: &str) -> Vec<Image> {
    let mut images: Vec<Image> = Vec::new();
    for line in output.lines() {
        if let Some((key, value)) = line.split_once(" : ")
            && key.trim() == "image-path"
        {
            images.push(Image {
                path: PathBuf::from(value.trim()),
                mounts: Vec::new(),
            });
        } else if line.starts_with("/dev/")
            && let Some(image) = images.last_mut()
            && let Some(mount) = line.split('\t').nth(2).map(str::trim)
            && !mount.is_empty()
        {
            image.mounts.push(mount.to_string());
        }
    }
    images
}

// Where screenshots go, from `defaults read com.apple.screencapture location`
fn screenshot_folder(output: &str, home: &Path) -> Option<PathBuf> {
    let location = output.trim();
    let path = match location.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) => home.join(rest.strip_prefix('/')?),
        None => PathBuf::from(location),
    };
    path.is_absolute().then_some(path)
}

// The Local Volumes row of `docker system df`: TYPE (two words) TOTAL ACTIVE SIZE RECLAIMABLE
fn docker_volumes(usage: &str) -> Option<u64> {
    let line = usage
        .lines()
        .find(|line| line.starts_with("Local Volumes"))?;
    docker_bytes(line.split_whitespace().nth(4)?)
}

// What the commands said
struct Probes {
    container: Result<Container, String>,
    swap: Option<u64>,
    images: Vec<Image>,
    snapshots: Result<Vec<String>, String>,
    docker: Result<DockerPlan, String>,
}

impl Probes {
    fn run(io: &Io<'_>) -> Probes {
        let container = (io.probe)("/usr/sbin/diskutil", &["apfs", "list"]).and_then(|output| {
            apfs_list(&output).ok_or_else(|| "no APFS container holds /".to_string())
        });
        let swap = (io.probe)("/usr/sbin/sysctl", &["-n", "vm.swapusage"])
            .ok()
            .and_then(|output| swap_used(&output));
        let images = (io.probe)("/usr/bin/hdiutil", &["info"])
            .map(|output| mounted_images(&output))
            .unwrap_or_default();
        Probes {
            container,
            swap,
            images,
            snapshots: list_snapshots(io.probe),
            docker: docker_preview(io.probe),
        }
    }
}

// ----- The report -----

// A catalog row's path the walk met, with the bytes no row inside it took
#[derive(Debug)]
pub(crate) struct Hit {
    row: usize,
    path: PathBuf,
    bytes: u64,
}

// Older versions of one thing
#[derive(Debug)]
pub(crate) struct Older {
    // Mclean when mclean removes them
    group: Group,
    label: String,
    how: String,
    newest: String,
    count: usize,
    bytes: u64,
    // Their nodes, which the hits above them leave out
    nodes: Vec<usize>,
}

pub(crate) struct Report {
    probes: Probes,
    pub(crate) nodes: Vec<Node>,
    rows: Vec<Row>,
    builds: [Tally; 3],
    old_logs: Tally,
    // The o1js caches mclean's scan cleans, and those kept outside a project, with their bytes
    keys: Tally,
    kept_keys: Vec<(PathBuf, u64)>,
    pub(crate) hits: Vec<Hit>,
    pub(crate) older: Vec<Older>,
    pub(crate) unopened: Vec<Unopened>,
    // What could not be listed: a root, why, and how many folders below it (0: the root itself)
    pub(crate) refused: Vec<(PathBuf, Refusal, u32)>,
    pub(crate) cloud: Vec<PathBuf>,
}

// Measures the places and asks the commands; it lists folders only through io.list
pub(crate) fn report(places: &Places, scope: Scope, io: &Io<'_>) -> Report {
    // Before the walk, which matches the folder it names
    let shots = (io.probe)(
        "/usr/bin/defaults",
        &["read", "com.apple.screencapture", "location"],
    )
    .ok()
    .and_then(|output| screenshot_folder(&output, &places.home));
    let catalog = Catalog::new(
        &places.home,
        places.uid,
        places.temp.as_deref(),
        shots.as_deref(),
    );
    let start = start(places, scope, io, &catalog);
    let rules = Rules {
        catalog,
        protected: start.protected,
        caches: start.caches,
        work: start.work,
        home: start.home,
        scope,
        holding_cwd: places.holding_cwd.clone(),
        terminal: places.terminal,
        cutoff: log_cutoff(SystemTime::now()),
        solana: places.home.join(".local/share/solana/install"),
    };
    let (mut walk, probes) = thread::scope(|threads| {
        let probes = threads.spawn(|| Probes::run(io));
        let walk = walk_roots(start.items, start.nodes, start.builds, &rules, io);
        (walk, probes.join())
    });
    // The links met before the walk: where each counts depends only on the folders' paths
    for (node, folder, file) in start.linked {
        walk.sight(node, &Arc::from(folder), file);
    }
    walk.settle();
    let probes = probes.unwrap_or_else(|_| Probes {
        container: Err("the commands could not be read".to_string()),
        swap: None,
        images: Vec::new(),
        snapshots: Err("the commands could not be read".to_string()),
        docker: Err("the commands could not be read".to_string()),
    });
    let mut older = older_versions(&walk.nodes, &rules.catalog, &places.home);
    let hits = hits(&walk, &rules.catalog, &mut older);
    let mut builds = [Tally::default(), Tally::default(), Tally::default()];
    for (index, &(kind, bytes, _)) in walk.builds.iter().enumerate() {
        if walk.dropped.contains(&index) {
            continue;
        }
        let tally = &mut builds[kind as usize];
        tally.count += 1;
        tally.bytes += bytes;
    }
    let mut keys = Tally::default();
    let mut kept_keys = Vec::new();
    for (path, folder) in &walk.keys {
        if folder.in_project {
            keys.count += 1;
            keys.bytes += folder.bytes;
        } else {
            kept_keys.push((path.clone(), folder.bytes));
        }
    }
    let mut unopened = start.unopened;
    unopened.extend(walk.skipped.iter().map(|(path, holds_cwd)| {
        let photos = is_photos_library(path.file_name().unwrap_or_default());
        // One holding the current directory is skipped only without a terminal
        let note = match (photos, holds_cwd) {
            (true, true) => Some(CWD_NOTE),
            (true, false) => Some(PHOTOS_HINT),
            (false, _) => None,
        };
        Unopened {
            path: path.clone(),
            tier: Tier::Ask,
            note: note.map(String::from),
        }
    }));
    unopened.sort_by(|a, b| a.path.cmp(&b.path));
    unopened.dedup_by(|a, b| a.path == b.path);
    let mut refused: Vec<(PathBuf, Refusal, u32)> = walk
        .refused
        .iter()
        .map(|((root, refusal), count)| (walk.nodes[*root].path.clone(), refusal.clone(), *count))
        .collect();
    refused.sort();
    let mut cloud = start.cloud;
    cloud.extend(walk.cloud.iter().cloned());
    cloud.sort();
    Report {
        probes,
        nodes: walk.nodes,
        rows: rules.catalog.rows,
        builds,
        old_logs: walk.old_logs,
        keys,
        kept_keys,
        hits,
        older,
        unopened,
        refused,
        cloud,
    }
}

// The catalog rows the walk met, each byte counted once: a hit gives up what hits inside it hold,
// and the older versions listed. What mclean removes, build output, old log files and o1js's keys,
// comes off the hit or older version holding it, and so do the keys listed on their own.
fn hits(walk: &Walk, catalog: &Catalog, older: &mut [Older]) -> Vec<Hit> {
    let nodes = &walk.nodes;
    let shown = |index: usize| -> Option<usize> {
        let node = &nodes[index];
        let row = node.hit.filter(|_| node.confirmed)?;
        match catalog.rows[row].rule {
            Rule::Versions(_) => None,
            Rule::NotActive
                if walk
                    .active
                    .as_ref()
                    .is_some_and(|active| active.starts_with(&node.path)) =>
            {
                None
            }
            _ => Some(row),
        }
    };
    // Each listed older version's node, and its entry in older
    let listed: HashMap<usize, usize> = older
        .iter()
        .enumerate()
        .flat_map(|(at, older)| older.nodes.iter().map(move |&node| (node, at)))
        .collect();
    let mut net: Vec<u64> = nodes.iter().map(|node| node.bytes).collect();
    for index in 0..nodes.len() {
        if shown(index).is_none() && !listed.contains_key(&index) {
            continue;
        }
        let mut up = nodes[index].parent;
        while let Some(parent) = up {
            if shown(parent).is_some() {
                net[parent] = net[parent].saturating_sub(nodes[index].bytes);
                break;
            }
            up = nodes[parent].parent;
        }
    }
    let builds = walk
        .builds
        .iter()
        .enumerate()
        .filter(|(index, _)| !walk.dropped.contains(index))
        .map(|(_, &(_, bytes, node))| (node, bytes));
    let logs = walk.log_bytes.iter().map(|(&node, &bytes)| (node, bytes));
    let keys = walk.keys.values().map(|keys| (keys.node, keys.bytes));
    for (node, bytes) in builds.chain(logs).chain(keys) {
        let mut up = Some(node);
        while let Some(index) = up {
            if let Some(&at) = listed.get(&index) {
                older[at].bytes = older[at].bytes.saturating_sub(bytes);
                break;
            }
            if shown(index).is_some() {
                net[index] = net[index].saturating_sub(bytes);
                break;
            }
            up = nodes[index].parent;
        }
    }
    (0..nodes.len())
        .filter_map(|index| {
            let row = shown(index)?;
            let least = match catalog.rows[row].rule {
                Rule::Rest(least) => least.max(1),
                _ => 1,
            };
            (net[index] >= least).then(|| Hit {
                row,
                path: nodes[index].path.clone(),
                bytes: net[index],
            })
        })
        .collect()
}

// Every version but the newest of each thing the Versions rows size. A tie with the newest stays,
// as in mclean ("7.0.0" and "7.0.0-rc.1"), and so does a pnpm store generation installs link into.
fn older_versions(nodes: &[Node], catalog: &Catalog, home: &Path) -> Vec<Older> {
    // Each version's numbers, name, bytes and node, and whether it stays whatever its age
    type Versions = Vec<(Vec<u64>, String, u64, usize, bool)>;
    let mut groups: BTreeMap<(PathBuf, String), (usize, Versions)> = BTreeMap::new();
    for (index, node) in nodes.iter().enumerate() {
        let Some(row) = node.hit else {
            continue;
        };
        let Rule::Versions(scheme) = catalog.rows[row].rule else {
            continue;
        };
        let (Some(parent), Some(name)) = (
            node.path.parent(),
            node.path.file_name().and_then(OsStr::to_str),
        ) else {
            continue;
        };
        let found = match scheme {
            Scheme::Cellar => Some(("", name)),
            Scheme::Extension => name_and_version(name, "-"),
            Scheme::Plugin => plugin_version(name),
            Scheme::Generation => generation(name).map(|_| ("", name)),
        };
        let Some((key, version)) = found else {
            continue;
        };
        let stays = scheme == Scheme::Generation && holds_links(&node.path);
        let group = groups
            .entry((parent.to_path_buf(), key.to_string()))
            .or_insert((row, Vec::new()));
        group.1.push((
            version_key(version),
            version.to_string(),
            node.bytes,
            index,
            stays,
        ));
    }
    let mut older = Vec::new();
    for ((folder, key), (row, versions)) in groups {
        let Rule::Versions(scheme) = catalog.rows[row].rule else {
            continue;
        };
        let Some((newest_key, newest)) = versions
            .iter()
            .max_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)))
            .map(|version| (version.0.clone(), version.1.clone()))
        else {
            continue;
        };
        let listed: Vec<_> = versions
            .iter()
            .filter(|version| version.0 != newest_key && !version.4)
            .collect();
        if listed.is_empty() {
            continue;
        }
        let at = tilde(&folder, home);
        // The texts of mclean's rows are its cache's
        let back = catalog.rows[row].how.to_string();
        let (group, label, how) = match scheme {
            Scheme::Cellar => {
                let formula = file_name(&folder);
                (
                    Group::Tool,
                    at,
                    format!("brew cleanup {formula} (keeps the newest)"),
                )
            }
            Scheme::Extension => (
                Group::Tool,
                format!("{at}/{key}-*"),
                "the editor deletes those it marked obsolete as it starts; mclean does while the editor is not running"
                    .to_string(),
            ),
            Scheme::Plugin => (Group::Mclean, format!("{at}/{key}-v*"), back),
            Scheme::Generation => (Group::Mclean, format!("{at}/v*"), back),
        };
        older.push(Older {
            group,
            label,
            how,
            newest,
            count: listed.len(),
            bytes: listed.iter().map(|version| version.2).sum(),
            nodes: listed.iter().map(|version| version.3).collect(),
        });
    }
    older
}

// text in lines of at most WIDTH columns, each after indent spaces
fn wrap(text: &str, indent: usize) -> Vec<String> {
    wrap_at(text, indent, indent)
}

// text in lines of at most WIDTH columns: the first after first spaces (text's own leading spaces
// count toward them), the rest after rest spaces. A word longer than a line stays whole.
fn wrap_at(text: &str, first: usize, rest: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut indent = first;
    for word in text.split_whitespace() {
        let wide = indent + line.chars().count() + 1 + word.chars().count() > WIDTH;
        if !line.is_empty() && wide {
            lines.push(format!("{:indent$}{line}", ""));
            line.clear();
            indent = rest;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    lines.push(format!("{:indent$}{line}", ""));
    lines
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

// A size in a column of 11, then text, wrapped below it
fn sized(bytes: u64, text: &str) -> Vec<String> {
    let mut lines = wrap(text, 13);
    lines[0] = format!("{:>11}  {}", format_size(bytes), lines[0].trim_start());
    lines
}

// An item under "Could be freed by hand", or a home cache mclean cleans
struct Shown {
    group: Group,
    bytes: u64,
    text: String,
    how: String,
    // Its paths when it has several: name and bytes, and what is not listed of them
    parts: Vec<(String, u64)>,
    more: (usize, u64),
    paths: Vec<PathBuf>,
}

// An item's lines: its size and text, what to do, and its largest parts
fn item_lines(item: &Shown) -> Vec<String> {
    let mut lines = sized(item.bytes, &item.text);
    if !item.how.is_empty() {
        lines.extend(wrap(&item.how, 13));
    }
    for (name, bytes) in &item.parts {
        lines.push(format!("{:>24}  {name}", format_size(*bytes)));
    }
    if item.more.0 > 0 {
        lines.push(format!(
            "{:>24}  and {} more",
            format_size(item.more.1),
            item.more.0
        ));
    }
    lines
}

fn render(
    report: &Report,
    places: &Places,
    scope: Scope,
    app: &str,
    took: Duration,
) -> Vec<String> {
    let home = &places.home;
    let mut lines = Vec::new();
    let probes = &report.probes;

    // The disk
    lines.push(String::new());
    match &probes.container {
        Ok(container) => {
            lines.push(format!(
                "Disk (APFS container {}): {} in all, {} used, {} free",
                container.name,
                format_size(container.size),
                format_size(container.used),
                format_size(container.free)
            ));
            let mut volumes: Vec<&Volume> = container.volumes.iter().collect();
            volumes.sort_by(|a, b| b.consumed.cmp(&a.consumed).then(a.name.cmp(&b.name)));
            for volume in volumes {
                let mut text = volume.name.clone();
                if !volume.role.is_empty() && volume.role != volume.name {
                    text += &format!(" ({})", volume.role);
                }
                if volume.mount.starts_with('/') {
                    text += &format!(" at {}", volume.mount);
                }
                if let Some(reserve) = volume.reserve {
                    text += &format!(", with a reserve of {}", format_size(reserve));
                }
                lines.extend(sized(volume.consumed, &text));
            }
        }
        Err(e) => lines.push(format!("Disk: cannot read diskutil apfs list: {e}")),
    }
    if let Some(swap) = probes.swap {
        lines.extend(wrap(
            &format!(
                "Swap in use: {} (a restart or quitting memory-heavy apps frees it)",
                format_size(swap)
            ),
            0,
        ));
    }
    for image in &probes.images {
        let mounted = if image.mounts.is_empty() {
            String::new()
        } else {
            format!(", mounted at {}", image.mounts.join(", "))
        };
        let size = image_bytes(&image.path)
            .map(|bytes| format!(" ({})", format_size(bytes)))
            .unwrap_or_default();
        lines.extend(wrap(
            &format!(
                "Disk image attached: {}{size}{mounted}: {}",
                tilde(&image.path, home),
                image_advice(&image.path, home)
            ),
            0,
        ));
    }
    match &probes.snapshots {
        Ok(names) if snapshots_holding_files(names) > 0 => lines.extend(wrap(
            &format!(
                "Local snapshots of /: {}. They keep deleted files' space until thinned; mclean thins them after a cleanup of 1 GiB or more, or run tmutil {} (may delete all of them)",
                names.len(),
                THIN_ARGS.join(" ")
            ),
            0,
        )),
        Ok(names) if names.is_empty() => lines.push("Local snapshots of /: none".to_string()),
        Ok(names) => lines.push(format!(
            "Local snapshots of /: {} (dataless: they hold no files)",
            names.len()
        )),
        Err(e) => lines.push(format!("Local snapshots of /: cannot list them: {e}")),
    }
    lines.extend(wrap(
        "Finder's 'available' can be higher: purgeable space, such as local snapshots and iCloud files macOS can remove from this Mac.",
        0,
    ));

    // What mclean cleans
    lines.push(String::new());
    lines.push("What mclean cleans, found in the measured places:".to_string());
    let kinds = [Kind::NodeModules, Kind::Next, Kind::Target];
    let builds: Vec<String> = kinds
        .iter()
        .zip(&report.builds)
        .map(|(kind, tally)| {
            format!(
                "{} {} ({})",
                tally.count,
                kind.name(),
                format_size(tally.bytes)
            )
        })
        .collect();
    lines.push(format!("  build output: {}", builds.join(", ")));
    lines.push(format!(
        "  files older than {LOG_MAX_AGE_DAYS} days in logs/devnet, logs/testnet and logs/mainnet: {} ({})",
        report.old_logs.count,
        format_size(report.old_logs.bytes)
    ));
    lines.push(format!(
        "  o1js prover keys in projects: {} folders ({})",
        report.keys.count,
        format_size(report.keys.bytes)
    ));
    let shown = freeable(report, home);
    let caches: Vec<&Shown> = shown
        .iter()
        .filter(|item| item.group == Group::Mclean)
        .collect();
    if caches.is_empty() {
        lines.push(format!(
            "  home caches: none of {} or more",
            format_size(SHOWN_MIN)
        ));
    } else {
        let total: u64 = caches.iter().map(|item| item.bytes).sum();
        lines.push(format!(
            "  home caches, each skipped while a program uses it: {} in all",
            format_size(total)
        ));
        for item in caches {
            lines.extend(item_lines(item));
        }
    }
    lines.push(
        "  Run mclean -n (or mclean -n --fast) in a project folder to see the list. A folder in use stays.".to_string(),
    );
    match &probes.docker {
        Ok(docker) => {
            lines.push(format!(
                "  Docker, context {} (docker system df):",
                docker.context
            ));
            lines.extend(docker.usage.lines().map(|line| format!("    {line}")));
            lines.extend(wrap(
                "mclean's prunes free images, containers and build cache, and keep volumes. docker volume prune deletes the data in unused anonymous volumes for good (-a: named ones too). Docker Desktop > Settings > Resources shows its disk image's real size. In Troubleshoot > Clean / Purge data, select only the inactive store or VM.",
                2,
            ));
        }
        Err(e) => lines.push(format!("  Docker: {e}")),
    }

    // Could be freed by hand
    lines.push(String::new());
    lines.push("Could be freed by hand (beyond what mclean removes):".to_string());
    let groups = [
        (
            Group::Safe,
            "Safe to delete: rebuilt or downloaded again when needed",
        ),
        (Group::Tool, "Free with its tool's command"),
        (
            Group::Decision,
            "Your decision: data, VMs, versions you may still use",
        ),
    ];
    for (group, title) in groups {
        let items: Vec<&Shown> = shown.iter().filter(|item| item.group == group).collect();
        if items.is_empty() {
            continue;
        }
        let total: u64 = items.iter().map(|item| item.bytes).sum();
        lines.push(format!("{title}: {} in all", format_size(total)));
        for item in items {
            lines.extend(item_lines(item));
        }
    }
    let missing: Vec<&str> = LOOKED_FOR
        .into_iter()
        .filter(|what| {
            !report
                .hits
                .iter()
                .any(|hit| report.rows[hit.row].what == *what)
        })
        .collect();
    if !missing.is_empty() {
        lines.push(format!("None found: {}", missing.join(", ")));
    }
    let above: HashSet<&Path> = shown
        .iter()
        .flat_map(|item| item.paths.iter().map(PathBuf::as_path))
        .collect();

    // Largest folders
    lines.push(String::new());
    lines.push(format!(
        "Largest folders ({} or more; \"(above)\": listed above):",
        format_size(LARGE_MIN)
    ));
    let nodes = &report.nodes;
    let named = |index: usize| -> String {
        let node = &nodes[index];
        let name = node.name.clone().unwrap_or_else(|| tilde(&node.path, home));
        if above.contains(node.path.as_path()) && node.name.is_none() {
            format!("{name} (above)")
        } else {
            name
        }
    };
    let children = |parent: Option<usize>, least: u64| -> Vec<usize> {
        let mut found: Vec<usize> = (0..nodes.len())
            .filter(|&index| nodes[index].parent == parent && nodes[index].bytes >= least)
            .collect();
        found.sort_by(|&a, &b| {
            nodes[b]
                .bytes
                .cmp(&nodes[a].bytes)
                .then(nodes[a].path.cmp(&nodes[b].path))
        });
        found
    };
    let total = |path: &Path| {
        (0..nodes.len()).find(|&index| nodes[index].rollup && nodes[index].path == path)
    };
    if let Some(tilde_node) = total(home) {
        lines.push("  In your home folder:".to_string());
        for index in children(Some(tilde_node), LARGE_MIN) {
            lines.extend(sized(nodes[index].bytes, &named(index)));
            for inner in children(Some(index), LARGE_MIN).into_iter().take(3) {
                let name = nodes[inner]
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                let mark = if above.contains(nodes[inner].path.as_path()) {
                    " (above)"
                } else {
                    ""
                };
                lines.push(format!(
                    "{:>24}  {name}{mark}",
                    format_size(nodes[inner].bytes)
                ));
            }
        }
    }
    let library = home.join("Library");
    let supports = [
        library.join("Application Support"),
        library.join("Caches"),
        PathBuf::from("/Library/Application Support"),
    ];
    let mut entries: Vec<usize> = supports
        .iter()
        .filter_map(|path| total(path))
        .flat_map(|parent| children(Some(parent), LARGE_MIN))
        .collect();
    entries.sort_by(|&a, &b| {
        nodes[b]
            .bytes
            .cmp(&nodes[a].bytes)
            .then(nodes[a].path.cmp(&nodes[b].path))
    });
    if !entries.is_empty() {
        lines.push(
            "  In ~/Library/Application Support, ~/Library/Caches and /Library/Application Support:"
                .to_string(),
        );
        for index in entries {
            lines.extend(sized(nodes[index].bytes, &named(index)));
        }
    }
    let elsewhere: Vec<usize> = children(None, LARGE_MIN)
        .into_iter()
        .filter(|&index| nodes[index].path != *home)
        .collect();
    if !elsewhere.is_empty() {
        lines.push("  Elsewhere:".to_string());
        for index in elsewhere {
            lines.extend(sized(nodes[index].bytes, &named(index)));
        }
    }
    if let Some(apps) = total(Path::new("/Applications")) {
        let largest: Vec<usize> = children(Some(apps), 1).into_iter().take(10).collect();
        if !largest.is_empty() {
            lines.push("  Largest apps:".to_string());
            for index in largest {
                lines.extend(sized(nodes[index].bytes, &named(index)));
            }
        }
    }

    // Not measured
    lines.push(String::new());
    lines.push("Not measured:".to_string());
    let of_tier = |tier: Tier| -> Vec<&Unopened> {
        report
            .unopened
            .iter()
            .filter(|place| place.tier == tier)
            .collect()
    };
    let place_line = |place: &Unopened| -> Vec<String> {
        let text = match &place.note {
            Some(note) => format!("{}: {note}", tilde(&place.path, home)),
            None => tilde(&place.path, home),
        };
        wrap_at(&text, 4, 6)
    };
    let asked = of_tier(Tier::Ask);
    if !asked.is_empty() {
        lines.push(
            match scope {
                Scope::Default => {
                    "  Skipped because macOS would ask (mclean info --all measures them):"
                }
                Scope::All => "  Not opened:",
            }
            .to_string(),
        );
        for place in asked {
            lines.extend(place_line(place));
        }
    }
    let closed = of_tier(Tier::Closed);
    if !closed.is_empty() {
        lines.push("  Not opened (mclean info --all tries them):".to_string());
        // The plain folders of ~/Library on one line, each other place on its own
        let (plain, noted): (Vec<&Unopened>, Vec<&Unopened>) = closed.iter().partition(|place| {
            place.note.is_none() && place.path.parent() == Some(library.as_path())
        });
        for place in noted {
            lines.extend(place_line(place));
        }
        if !plain.is_empty() {
            let names: Vec<String> = plain.iter().map(|place| file_name(&place.path)).collect();
            let notable: Vec<&str> = ["Mail", "Messages", "Safari", "Photos"]
                .into_iter()
                .filter(|notable| names.iter().any(|name| name == notable))
                .collect();
            let such = if notable.is_empty() {
                String::new()
            } else {
                format!(", such as {}", notable.join(", "))
            };
            let folders = if names.len() == 1 {
                "folder"
            } else {
                "folders"
            };
            let text = format!(
                "~/Library: {} more {folders} of Apple's and apps' data{such}",
                names.len()
            );
            lines.extend(wrap_at(&text, 4, 6));
        }
    }
    // What could not be read, by cause
    let mut causes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (path, refusal, count) in &report.refused {
        let cause = match refusal {
            Refusal::Privacy => "needs Full Disk Access".to_string(),
            Refusal::Permissions => "no read permission (the folder's owner or mode)".to_string(),
            Refusal::Vault => "blocked by macOS".to_string(),
            Refusal::Sip => "managed by macOS (SIP)".to_string(),
            Refusal::Other(e) => e.clone(),
        };
        let place = match count {
            0 => tilde(path, home),
            1 => format!("{} (1 folder in it)", tilde(path, home)),
            _ => format!("{} ({count} folders in it)", tilde(path, home)),
        };
        causes.entry(cause).or_default().push(place);
    }
    if !causes.is_empty() {
        lines.push("  Could not be read:".to_string());
        for (cause, places) in &causes {
            let shown = &places[..places.len().min(PARTS_SHOWN)];
            let mut text = format!("{cause}: {}", shown.join(", "));
            if places.len() > shown.len() {
                text += &format!(" and {} more", places.len() - shown.len());
            }
            lines.extend(wrap_at(&text, 4, 6));
        }
    }
    let refused_access = report
        .refused
        .iter()
        .any(|(_, refusal, _)| *refusal == Refusal::Privacy);
    if refused_access || !closed.is_empty() {
        lines.extend(wrap_at(
            &format!(
                "  Full Disk Access: System Settings > Privacy & Security > Full Disk Access > {app}, then restart {app}. It applies to everything you run in {app}, AI agents and extensions included. To measure once, grant it to Terminal instead, run mclean info --all there, then turn it off."
            ),
            2,
            4,
        ));
    }
    let never = of_tier(Tier::Never);
    if !never.is_empty() {
        lines.push("  Other apps' data and personal data, never opened:".to_string());
        let mut by_folder: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for place in never {
            let folder = place
                .path
                .parent()
                .map(|up| tilde(up, home))
                .unwrap_or_default();
            by_folder
                .entry(folder)
                .or_default()
                .push(file_name(&place.path));
        }
        for (folder, names) in by_folder {
            lines.extend(wrap_at(&format!("{folder}: {}", names.join(", ")), 4, 6));
        }
    }
    if !report.cloud.is_empty() {
        let examples: Vec<String> = report
            .cloud
            .iter()
            .take(3)
            .map(|path| tilde(path, home))
            .collect();
        let text = format!(
            "  Cloud-only folders, which use no space: {} (such as {})",
            report.cloud.len(),
            examples.join(", ")
        );
        lines.extend(wrap_at(&text, 2, 4));
    }
    lines.extend(wrap_at(
        "  Managed by macOS: Apple Intelligence models, the Spotlight index, purgeable space (System Settings > General > Storage)",
        2,
        4,
    ));

    // The footer
    lines.push(String::new());
    lines.push(
        "Sizes are allocated blocks; a hard-linked file counts once and an APFS clone in full, as in du."
            .to_string(),
    );
    let measured: u64 = nodes
        .iter()
        .filter(|node| node.parent.is_none())
        .map(|node| node.bytes)
        .sum();
    let data = probes.container.as_ref().ok().and_then(|container| {
        container
            .volumes
            .iter()
            .find(|volume| volume.role == "Data")
            .map(|volume| volume.consumed)
    });
    let of = data.map_or_else(String::new, |data| {
        format!(" of the {} used on the Data volume", format_size(data))
    });
    lines.extend(wrap(
        &format!(
            "Measured {}{of}; the rest is in the places above, local snapshots, other users' files and system data.",
            format_size(measured)
        ),
        0,
    ));
    lines.push(format!("Done in {} s.", took.as_secs()));
    lines
}

// A row's path up to its first pattern: "~/.rustup/toolchains" of "~/.rustup/toolchains/*"
fn fixed_part(path: &Path) -> PathBuf {
    path.components()
        .take_while(|part| {
            !part
                .as_os_str()
                .as_bytes()
                .iter()
                .any(|&b| b == b'*' || b == b'{')
        })
        .collect()
}

// An attached image's size, when it is one file: a .sparsebundle is a folder, whose own blocks are
// not its size
fn image_bytes(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)
        .map(|meta| disk_bytes(&meta))
}

fn image_advice(path: &Path, home: &Path) -> &'static str {
    let dmg = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("dmg"));
    if dmg && path.starts_with(home) {
        "eject it; delete the image file if done"
    } else {
        "attached by macOS or an app: leave it"
    }
}

// The items under "Could be freed by hand", largest first in each group
fn freeable(report: &Report, home: &Path) -> Vec<Shown> {
    let mut shown = Vec::new();
    // Rows with the same folder before their patterns, description and advice make one item:
    // Library/Caches/*-updater and Library/Caches/*ShipIt* are both app updates
    type Kind = (PathBuf, &'static str, &'static str);
    let mut by_kind: BTreeMap<Kind, (Group, Vec<&Hit>)> = BTreeMap::new();
    for hit in &report.hits {
        let row = &report.rows[hit.row];
        // Sized only so the row above it leaves it out
        if row.group == Group::Sized {
            continue;
        }
        let kind = (fixed_part(&row.path), row.what, row.how);
        let item = by_kind.entry(kind).or_insert((row.group, Vec::new()));
        item.1.push(hit);
    }
    for ((fixed, what, how), (group, mut hits)) in by_kind {
        hits.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.path.cmp(&b.path)));
        let bytes: u64 = hits.iter().map(|hit| hit.bytes).sum();
        if bytes < SHOWN_MIN {
            continue;
        }
        let (text, parts, more) = if let [hit] = hits[..] {
            (
                format!("{}: {what}", tilde(&hit.path, home)),
                Vec::new(),
                (0, 0),
            )
        } else {
            let listed: Vec<&&Hit> = hits
                .iter()
                .filter(|hit| hit.bytes >= SHOWN_MIN)
                .take(PARTS_SHOWN)
                .collect();
            let parts: Vec<(String, u64)> = listed
                .iter()
                .map(|hit| {
                    let name = match hit.path.strip_prefix(&fixed) {
                        Ok(below) => below.display().to_string(),
                        Err(_) => tilde(&hit.path, home),
                    };
                    (name, hit.bytes)
                })
                .collect();
            let listed_bytes: u64 = parts.iter().map(|part| part.1).sum();
            let more = (hits.len() - parts.len(), bytes - listed_bytes);
            let text = format!("{}: {what} ({})", tilde(&fixed, home), hits.len());
            (text, parts, more)
        };
        shown.push(Shown {
            group,
            bytes,
            text,
            how: how.to_string(),
            parts,
            more,
            paths: hits.iter().map(|hit| hit.path.clone()).collect(),
        });
    }
    for (path, bytes) in &report.kept_keys {
        if *bytes < SHOWN_MIN {
            continue;
        }
        shown.push(Shown {
            group: Group::Decision,
            bytes: *bytes,
            text: format!("{}: o1js prover keys kept outside a project", tilde(path, home)),
            how: "delete them when no longer needed; o1js computes keys again when it compiles, which can take minutes".to_string(),
            parts: Vec::new(),
            more: (0, 0),
            paths: vec![path.clone()],
        });
    }
    let probes = &report.probes;
    for older in &report.older {
        if older.bytes < SHOWN_MIN {
            continue;
        }
        shown.push(Shown {
            group: older.group,
            bytes: older.bytes,
            text: format!(
                "{}: {} older version(s) (newest kept: {})",
                older.label, older.count, older.newest
            ),
            how: older.how.clone(),
            parts: Vec::new(),
            more: (0, 0),
            paths: Vec::new(),
        });
    }
    let mut extra = |group: Group, bytes: u64, text: String, how: &str| {
        shown.push(Shown {
            group,
            bytes,
            text,
            how: how.to_string(),
            parts: Vec::new(),
            more: (0, 0),
            paths: Vec::new(),
        });
    };
    if let Ok(container) = &probes.container {
        for volume in &container.volumes {
            if volume.mount == "/nix" {
                extra(
                    Group::Tool,
                    volume.consumed,
                    "/nix: the Nix store, a volume of its own".to_string(),
                    "nix-collect-garbage (-d also deletes old generations)",
                );
            }
            if let Some(reserve) = volume.reserve.filter(|&reserve| reserve >= SHOWN_MIN) {
                extra(
                    Group::Decision,
                    reserve,
                    format!("the {} volume's reserve: space kept for it", volume.name),
                    "set by the app that made the volume; ask its maker before changing it",
                );
            }
        }
    }
    if let Some(swap) = probes.swap.filter(|&swap| swap >= SHOWN_MIN) {
        extra(
            Group::Decision,
            swap,
            "swap: memory moved to disk".to_string(),
            "a restart, or quitting memory-heavy apps, frees it",
        );
    }
    for image in &probes.images {
        let Some(bytes) = image_bytes(&image.path) else {
            continue;
        };
        if bytes >= SHOWN_MIN {
            extra(
                Group::Decision,
                bytes,
                format!("{}: a disk image, attached", tilde(&image.path, home)),
                image_advice(&image.path, home),
            );
        }
    }
    if let Ok(docker) = &probes.docker
        && let Some(volumes) = docker_volumes(&docker.usage).filter(|&bytes| bytes >= SHOWN_MIN)
    {
        extra(
            Group::Decision,
            volumes,
            "Docker volumes (mclean's prunes keep them)".to_string(),
            "docker volume prune deletes the data in unused anonymous volumes for good (-a: named ones too)",
        );
    }
    shown.sort_by(|a, b| {
        a.group
            .cmp(&b.group)
            .then(b.bytes.cmp(&a.bytes))
            .then(a.text.cmp(&b.text))
    });
    shown
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{
        DAY, KEY_NAMES, chmod, cutoff, du, link, listing, put, put_cargo, put_key, scratch,
    };

    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    const SWAP: &str = "total = 44032.00M  used = 42384.81M  free = 1647.19M  (encrypted)\n";
    const SNAPSHOTS: &str =
        "Snapshots for disk /:\ncom.apple.TimeMachine.2026-12-22-112000.local\n";
    const DOCKER_DF: &str = "\
TYPE            TOTAL     ACTIVE    SIZE      RECLAIMABLE
Images          12        3         3.1GB     2.4GB (77%)
Containers      3         1         1.2MB     1.1MB (91%)
Local Volumes   7         2         5.3GB     4.9GB (92%)
Build Cache     0         0         0B        0B
";

    // diskutil apfs list on a Mac with Nix and a reserved volume, a disk image attached; made-up UUIDs
    const DISKUTIL: &str = r"APFS Containers (4 found)
|
+-- Container disk3 00000000-0000-0000-0000-000000000001
|   ====================================================
|   APFS Container Reference:     disk3
|   Size (Capacity Ceiling):      994662584320 B (994.7 GB)
|   Capacity In Use By Volumes:   970036981760 B (970.0 GB) (97.5% used)
|   Capacity Not Allocated:       24625602560 B (24.6 GB) (2.5% free)
|   |
|   +-< Physical Store disk0s2 00000000-0000-0000-0000-000000000002
|   |   -----------------------------------------------------------
|   |   APFS Physical Store Disk:   disk0s2
|   |   Size:                       994662584320 B (994.7 GB)
|   |
|   +-> Volume disk3s1 00000000-0000-0000-0000-000000000003
|   |   ---------------------------------------------------
|   |   APFS Volume Disk (Role):   disk3s1 (System)
|   |   Name:                      Macintosh HD (Case-insensitive)
|   |   Mount Point:               Not Mounted
|   |   Capacity Consumed:         13755154432 B (13.8 GB)
|   |   Sealed:                    Yes
|   |   FileVault:                 Yes (Unlocked)
|   |   Encrypted:                 No
|   |   |
|   |   Snapshot:                  00000000-0000-0000-0000-000000000004
|   |   Snapshot Disk:             disk3s1s1
|   |   Snapshot Mount Point:      /
|   |   Snapshot Sealed:           Yes
|   |
|   +-> Volume disk3s2 00000000-0000-0000-0000-000000000005
|   |   ---------------------------------------------------
|   |   APFS Volume Disk (Role):   disk3s2 (Preboot)
|   |   Name:                      Preboot (Case-insensitive)
|   |   Mount Point:               /System/Volumes/Preboot
|   |   Capacity Consumed:         9615101952 B (9.6 GB)
|   |   Sealed:                    No
|   |   FileVault:                 No
|   |
|   +-> Volume disk3s3 00000000-0000-0000-0000-000000000006
|   |   ---------------------------------------------------
|   |   APFS Volume Disk (Role):   disk3s3 (Recovery)
|   |   Name:                      Recovery (Case-insensitive)
|   |   Mount Point:               /Volumes/Recovery
|   |   Capacity Consumed:         1519611904 B (1.5 GB)
|   |   Sealed:                    No
|   |   FileVault:                 No
|   |
|   +-> Volume disk3s5 00000000-0000-0000-0000-000000000007
|   |   ---------------------------------------------------
|   |   APFS Volume Disk (Role):   disk3s5 (Data)
|   |   Name:                      Data (Case-insensitive)
|   |   Mount Point:               /System/Volumes/Data
|   |   Capacity Consumed:         872355835904 B (872.4 GB)
|   |   Sealed:                    No
|   |   FileVault:                 Yes (Unlocked)
|   |
|   +-> Volume disk3s6 00000000-0000-0000-0000-000000000008
|   |   ---------------------------------------------------
|   |   APFS Volume Disk (Role):   disk3s6 (VM)
|   |   Name:                      VM (Case-insensitive)
|   |   Mount Point:               /System/Volumes/VM
|   |   Capacity Consumed:         46182502400 B (46.2 GB)
|   |   Sealed:                    No
|   |   FileVault:                 No
|   |
|   +-> Volume disk3s7 00000000-0000-0000-0000-000000000009
|   |   ---------------------------------------------------
|   |   APFS Volume Disk (Role):   disk3s7 (No specific role)
|   |   Name:                      Devicescape (Case-insensitive)
|   |   Mount Point:               /Volumes/Devicescape
|   |   Capacity Consumed:         10000003072 B (10.0 GB)
|   |   Capacity Reserve:          10000003072 B (10.0 GB)
|   |   Capacity Quota:            None
|   |   Sealed:                    No
|   |   FileVault:                 Yes (Unlocked)
|   |
|   +-> Volume disk3s8 00000000-0000-0000-0000-000000000010
|       ---------------------------------------------------
|       APFS Volume Disk (Role):   disk3s8 (No specific role)
|       Name:                      Nix Store (Case-insensitive)
|       Mount Point:               /nix
|       Capacity Consumed:         15433740288 B (15.4 GB)
|       Sealed:                    No
|       FileVault:                 Yes (Unlocked)
|
+-- Container disk5 00000000-0000-0000-0000-000000000011
    ====================================================
    APFS Container Reference:     disk5
    Size (Capacity Ceiling):      452272128 B (452.3 MB)
    Capacity In Use By Volumes:   387129344 B (387.1 MB) (85.6% used)
    Capacity Not Allocated:       65142784 B (65.1 MB) (14.4% free)
    |
    +-< Physical Store disk4s1 00000000-0000-0000-0000-000000000012
    |   -----------------------------------------------------------
    |   APFS Physical Store Disk:   disk4s1
    |   Size:                       452272128 B (452.3 MB)
    |
    +-> Volume disk5s1 00000000-0000-0000-0000-000000000013
        ---------------------------------------------------
        APFS Volume Disk (Role):   disk5s1 (No specific role)
        Name:                      Grok Bot Installer (Case-insensitive)
        Mount Point:               /Volumes/Grok Bot Installer
        Capacity Consumed:         385429504 B (385.4 MB)
        Sealed:                    No
        FileVault:                 No
";

    // hdiutil info with that image attached
    const HDIUTIL: &str = concat!(
        "framework       : 710\n",
        "driver          : 710\n",
        "================================================\n",
        "image-path      : /Users/me/Downloads/Grok_Bot_1.11.1.dmg\n",
        "image-alias     : /Users/me/Downloads/Grok_Bot_1.11.1.dmg\n",
        "shadow-path     : <none>\n",
        "icon-path       : <none>\n",
        "image-type      : read-only disk image\n",
        "system-image    : false\n",
        "blockcount      : 883424\n",
        "blocksize       : 512\n",
        "writeable       : false\n",
        "autodiskmount   : TRUE\n",
        "removable       : TRUE\n",
        "image-encrypted : false\n",
        "mounting user   : me\n",
        "mounting mode   : -r--r-----\n",
        "process ID      : 44965\n",
        "framework name  : DiskImages2\n",
        "/dev/disk4\tGUID_partition_scheme\t\n",
        "/dev/disk4s1\t00000000-0000-0000-0000-000000000014\t\n",
        "/dev/disk5\t00000000-0000-0000-0000-000000000015\t\n",
        "/dev/disk5s1\t00000000-0000-0000-0000-000000000016\t/Volumes/Grok Bot Installer\n",
    );

    // What one run of info did: the report, the folders it listed (sorted) and the lines it prints
    struct Run {
        report: Report,
        listed: Vec<PathBuf>,
        lines: Vec<String>,
    }

    // The commands as a Mac with Docker Desktop answers them; defaults names the screenshot folder
    fn commands(shots: Option<PathBuf>) -> impl Fn(&str, &[&str]) -> Result<String, String> + Sync {
        move |program, args| match (program, args) {
            ("/usr/sbin/diskutil", ["apfs", "list"]) => Ok(DISKUTIL.to_string()),
            ("/usr/sbin/sysctl", ["-n", "vm.swapusage"]) => Ok(SWAP.to_string()),
            ("/usr/bin/hdiutil", ["info"]) => Ok("framework : 710\n".to_string()),
            ("/usr/bin/defaults", ["read", "com.apple.screencapture", "location"]) => shots
                .as_ref()
                .map(|path| format!("{}\n", path.display()))
                .ok_or_else(|| "the domain/default pair does not exist".to_string()),
            ("tmutil", ["listlocalsnapshots", "/"]) => Ok(SNAPSHOTS.to_string()),
            ("docker", ["context", "inspect", ..]) => {
                Ok("desktop-linux unix:///var/run/docker.sock\n".to_string())
            }
            ("docker", ["--context", "desktop-linux", "system", "df"]) => Ok(DOCKER_DF.to_string()),
            _ => Err(format!("unexpected command: {program} {args:?}")),
        }
    }

    // Places with only a home folder: no system folder, no T or C, and the current directory
    // elsewhere
    fn places(home: &Path) -> Places {
        Places {
            home: home.to_path_buf(),
            terminal: false,
            cwd: None,
            holding_cwd: HashSet::new(),
            cloud_guard: true,
            uid: getuid(),
            system: Vec::new(),
            guarded: guards::System::below(Path::new("/")),
            temp: None,
            cache: None,
        }
    }

    // The places with the current directory in dir, as main reads it with or without a terminal
    fn inside(places: &Places, dir: &Path, terminal: bool) -> Places {
        let holding_cwd = folders_holding(dir);
        let current_dir = || Ok(dir.to_path_buf());
        Places {
            terminal,
            cwd: cwd_in_cloud_storage(&places.home, terminal, &holding_cwd, current_dir),
            holding_cwd,
            ..places.clone()
        }
    }

    // Runs info on places with canned commands, recording every folder it lists
    fn measure(places: &Places, scope: Scope, shots: Option<PathBuf>) -> Run {
        let listed = Mutex::new(Vec::new());
        let list = |dir: &Path| {
            lock(&listed).push(dir.to_path_buf());
            list_dir(dir)
        };
        let probe = commands(shots);
        let io = Io {
            probe: &probe,
            list: &list,
        };
        let report = report(places, scope, &io);
        let lines = render(&report, places, scope, "Cursor", Duration::ZERO);
        let mut listed = listed.into_inner().unwrap();
        listed.sort();
        Run {
            report,
            listed,
            lines,
        }
    }

    // A fresh scratch tree, by its real path: the walk compares real paths
    fn tree(test: &str) -> (PathBuf, PathBuf) {
        let root = fs::canonicalize(scratch(test)).unwrap();
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        (root, home)
    }

    fn fill(home: &Path, files: &[&str]) {
        for file in files {
            put(&home.join(file), 8192, SystemTime::now());
        }
    }

    // The bytes of the first node at path: for the home folder, its total
    fn bytes_of(report: &Report, path: &Path) -> Option<u64> {
        report
            .nodes
            .iter()
            .find(|node| node.path == path)
            .map(|node| node.bytes)
    }

    // The blocks of path itself
    fn own(path: &Path) -> u64 {
        fs::symlink_metadata(path).map_or(0, |meta| disk_bytes(&meta))
    }

    fn row_of(catalog: &Catalog, path: &str, file: bool) -> Option<usize> {
        let path = Path::new(path);
        let comps = path.components().count();
        catalog.find(path.parent()?, path.file_name()?, comps, file)
    }

    fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
        items.sort();
        items
    }

    #[test]
    fn diskutil_gives_the_container_holding_the_startup_volume() {
        let container = apfs_list(DISKUTIL).unwrap();
        assert_eq!(container.name, "disk3");
        let sizes = (container.size, container.used, container.free);
        assert_eq!(sizes, (994_662_584_320, 970_036_981_760, 24_625_602_560));
        let names: Vec<&str> = container.volumes.iter().map(|v| v.name.as_str()).collect();
        let all = [
            "Macintosh HD",
            "Preboot",
            "Recovery",
            "Data",
            "VM",
            "Devicescape",
            "Nix Store",
        ];
        assert_eq!(names, all);
        let volume = |name: &str| container.volumes.iter().find(|v| v.name == name).unwrap();
        assert_eq!(volume("Macintosh HD").role, "System");
        assert_eq!(volume("Macintosh HD").mount, "Not Mounted");
        assert_eq!(volume("Data").role, "Data");
        assert_eq!(volume("Data").consumed, 872_355_835_904);
        assert_eq!(volume("Devicescape").role, "");
        assert_eq!(volume("Devicescape").reserve, Some(10_000_003_072));
        assert_eq!(volume("Data").reserve, None);
        assert_eq!(volume("Nix Store").mount, "/nix");
        // The image's container holds no startup volume, and without one there is none
        let elsewhere = DISKUTIL
            .replace("/System/Volumes/Data", "/Volumes/Data")
            .replace(
                "Snapshot Mount Point:      /",
                "Snapshot Mount Point:      /x",
            );
        assert_eq!(apfs_list(&elsewhere), None);
        assert_eq!(apfs_list(""), None);
        // A number it cannot read is 0
        let odd = DISKUTIL.replace("24625602560 B", "many B");
        assert_eq!(apfs_list(&odd).unwrap().free, 0);
    }

    #[test]
    fn the_other_commands_are_read() {
        let used = (42_384.81_f64 * 1_048_576.0).round() as u64;
        assert_eq!(swap_used(SWAP), Some(used));
        assert_eq!(
            swap_used("total = 0.00M  used = 0.00M  free = 0.00M"),
            Some(0)
        );
        assert_eq!(swap_used("vm.swapusage: no"), None);
        assert_eq!(swap_used("used = -1.00M"), None);
        let image = Image {
            path: PathBuf::from("/Users/me/Downloads/Grok_Bot_1.11.1.dmg"),
            mounts: vec!["/Volumes/Grok Bot Installer".to_string()],
        };
        assert_eq!(mounted_images(HDIUTIL), [image]);
        assert_eq!(mounted_images("framework : 710\n"), []);
        let home = Path::new("/Users/me");
        let shots = Some(PathBuf::from("/Users/me/Screenshots"));
        assert_eq!(screenshot_folder("~/Screenshots\n", home), shots);
        assert_eq!(screenshot_folder("~", home), Some(home.to_path_buf()));
        let volume = Some(PathBuf::from("/Volumes/x/Shots"));
        assert_eq!(screenshot_folder("/Volumes/x/Shots", home), volume);
        assert_eq!(screenshot_folder("Shots", home), None);
        assert_eq!(screenshot_folder("~other/Shots", home), None);
        assert_eq!(docker_volumes(DOCKER_DF), Some(5_300_000_000));
        assert_eq!(docker_volumes("TYPE TOTAL\n"), None);
        let cursor = Some("com.todesktop.230313mzl4w4u92");
        assert_eq!(terminal_app(cursor, Some("vscode")), "Cursor");
        assert_eq!(terminal_app(Some("com.apple.Terminal"), None), "Terminal");
        assert_eq!(
            terminal_app(Some("org.example"), Some("WezTerm")),
            "WezTerm"
        );
        assert_eq!(terminal_app(None, Some("")), "your terminal app");
    }

    #[test]
    fn versions_are_read_from_folder_names() {
        let chatgpt = "openai.chatgpt-26.1215.61830-darwin-arm64";
        let found = Some(("openai.chatgpt", "26.1215.61830"));
        assert_eq!(name_and_version(chatgpt, "-"), found);
        let python = Some(("ms-python.python", "2024.1.0"));
        assert_eq!(name_and_version("ms-python.python-2024.1.0", "-"), python);
        let aws = Some(("resource-aws", "7.58.0"));
        assert_eq!(name_and_version("resource-aws-v7.58.0", "-v"), aws);
        assert_eq!(name_and_version("no-version", "-"), None);
        assert_eq!(name_and_version("resource-aws-7.58.0", "-v"), None);
        assert!(version_key("1.10") > version_key("1.9"));
        assert!(version_key("2.1.10") > version_key("2.1.9"));
        assert!(version_key("3.4.1_1") > version_key("3.4.1"));
    }

    #[test]
    fn the_most_specific_catalog_row_wins() {
        let home = Path::new("/Users/me");
        let temp = Path::new("/private/var/folders/xy/z/T");
        let shots = Path::new("/Users/me/Screenshots");
        let catalog = Catalog::new(home, 501, Some(temp), Some(shots));
        let what =
            |path: &str, file: bool| row_of(&catalog, path, file).map(|row| catalog.rows[row].what);
        let cases = [
            ("/Users/me/.npm/_cacache", Some("npm's download cache")),
            ("/Users/me/.opam/download-cache", Some("opam's downloads")),
            ("/Users/me/.opam/default", Some("opam switches")),
            (
                "/private/tmp/claude-501",
                Some("Claude Code's temporary files"),
            ),
            ("/private/tmp/claude-502", Some("temporary files")),
            ("/Users/me/.lima/default", Some("Lima VMs with their disks")),
            ("/Users/me/.lima/_config", None),
            ("/Users/me/.lima/_disks/data", Some("Lima disks")),
            ("/Users/me/.lima/_disk/data", None),
            (
                "/Users/me/Library/Application Support/Code/Cache",
                Some("editor caches"),
            ),
            ("/Users/me/Library/Application Support/Code/User", None),
            (
                "/Users/me/Library/Application Support/Garmin",
                Some("app data"),
            ),
            (
                "/Users/me/Library/Caches/cursor-updater",
                Some("app updates already downloaded"),
            ),
            (
                "/Users/me/Library/Caches/com.x.ShipIt",
                Some("app updates already downloaded"),
            ),
            ("/Users/me/Library/Caches/updater", None),
            (
                "/Applications/Install macOS Tahoe.app",
                Some("macOS installers"),
            ),
            (
                "/Users/me/Virtual Machines.localized",
                Some("virtual machines"),
            ),
            (
                "/Users/me/Dropbox (Personal)",
                Some("files a cloud app keeps on this Mac"),
            ),
            ("/Users/me/.cache/huggingface", Some("Hugging Face models")),
            ("/private/var/folders/xy/z/T", Some(TEMP_WHAT)),
            ("/Users/me/Screenshots", Some("screenshots")),
            ("/Users/me/.npm", None),
            ("/Users/other/.npm/_cacache", None),
        ];
        for (path, expected) in cases {
            assert_eq!(what(path, false), expected, "{path}");
        }
        let ipsw = "/Users/me/Library/iTunes/iPhone Software Updates/iPhone_18.2.ipsw";
        assert_eq!(what(ipsw, true), Some("iPhone and iPad update images"));
        assert_eq!(what(ipsw, false), None);
        assert_eq!(what("/Users/me/.npm/_cacache", true), None);
        // A screenshot folder that holds more than screenshots is no row
        for general in [
            "/Users/me",
            "/Users",
            "/",
            "/Users/me/Pictures",
            "/Users/me/Desktop",
        ] {
            let catalog = Catalog::new(home, 501, None, Some(Path::new(general)));
            let row = row_of(&catalog, general, false).map(|row| catalog.rows[row].what);
            assert_ne!(row, Some("screenshots"), "{general}");
        }
        let nested = Path::new("/Users/me/Desktop/Shots");
        let catalog = Catalog::new(home, 501, None, Some(nested));
        let row = row_of(&catalog, "/Users/me/Desktop/Shots", false);
        assert_eq!(row.map(|row| catalog.rows[row].what), Some("screenshots"));
        // The home folder's own components match as they are, a '*' too
        let starry = Catalog::new(Path::new("/Users/a*b"), 501, None, None);
        assert!(row_of(&starry, "/Users/a*b/.npm/_cacache", false).is_some());
        assert!(row_of(&starry, "/Users/aXb/.npm/_cacache", false).is_none());
        assert!(glob(b"a*b*c", b"aXbYbZc"));
        assert!(!glob(b"a*b*c", b"aXbYbZ"));
        assert!(glob(b"Virtual Machines*", b"Virtual Machines"));
        assert!(glob(b"*", b""));
    }

    #[test]
    fn the_walk_never_opens_a_protected_place() {
        let (root, home) = tree("info-protected");
        let protected = [
            "Desktop",
            "Documents",
            "Downloads",
            "Library/CloudStorage",
            "Library/Mobile Documents",
            "Library/Containers",
            "Library/Reminders",
            "Library/Biome",
            "Library/Photos",
            "Pictures/P.photoslibrary",
            "Dropbox",
            ".Trash",
        ];
        fill(
            &home,
            &[
                "Desktop/f",
                "Desktop/ds/f",
                "Desktop/Shots/s.png",
                "Documents/f",
                "Downloads/f",
                "Library/CloudStorage/Dropbox/f",
                "Library/Mobile Documents/f",
                "Library/Containers/x/f",
                "Library/Reminders/f",
                "Library/Biome/f",
                "Library/Photos/Libraries/S.photoslibrary/f",
                "Pictures/P.photoslibrary/f",
                "Pictures/p.jpg",
                "Dropbox/f",
                ".Trash/f",
                "proj/a",
                "Library/Caches/Homebrew/b",
                "Library/Developer/Xcode/x",
            ],
        );
        // Links into protected places, from home and from a folder the walk enters
        link(
            &home.join("Library/CloudStorage/Dropbox"),
            &home.join("Drive"),
        );
        let device_support = home.join("Library/Developer/Xcode/iOS DeviceSupport");
        link(Path::new("../../../Desktop/ds"), &device_support);
        let before = listing(&root);
        let places = places(&home);
        let shots = Some(home.join("Desktop/Shots"));
        let at = |path: &str| home.join(path);

        let run = measure(&places, Scope::Default, shots.clone());
        for path in &run.listed {
            let inside = protected.iter().any(|place| path.starts_with(at(place)));
            let linked = path.starts_with(at("Drive")) || path.starts_with(&device_support);
            assert!(!inside && !linked, "listed {}", path.display());
        }
        let measured = du(&at("proj")) + du(&at("Pictures")) - du(&at("Pictures/P.photoslibrary"))
            + own(&at("Drive"))
            + du(&at("Library/Caches/Homebrew"))
            + du(&at("Library/Developer"));
        assert_eq!(bytes_of(&run.report, &home), Some(measured));
        // Each named once, by the folder left closed
        let unopened: Vec<PathBuf> = run.report.unopened.iter().map(|p| p.path.clone()).collect();
        assert_eq!(unopened, sorted(protected.map(at).to_vec()));
        assert!(
            run.report
                .hits
                .iter()
                .all(|hit| !hit.path.starts_with(at("Desktop")))
        );
        let lines = run.lines.join("\n");
        assert!(
            lines.contains(
                "\n  Skipped because macOS would ask (mclean info --all measures them):\n"
            )
        );
        assert!(lines.contains(&format!("\n    ~/Library/CloudStorage: {CLOUD_HINT}\n")));
        assert!(lines.contains(&format!(
            "\n    ~/Pictures/P.photoslibrary: {PHOTOS_HINT}\n"
        )));
        assert!(lines.contains(
            "\n    ~/Library: 2 more folders of Apple's and apps' data, such as Photos\n"
        ));
        assert!(lines.contains(&format!("\n    ~/.Trash: {TRASH_HINT}\n")));
        assert!(lines.contains("\n    ~/Library: Containers, Reminders\n"));

        // Nor does a system folder that holds the home folder, which the walk enters whole
        let mut above = places.clone();
        above.system = vec![(root.clone(), Take::Whole)];
        let run = measure(&above, Scope::Default, None);
        assert!(run.listed.contains(&at("Library/Caches/Homebrew")));
        for path in &run.listed {
            let inside = protected.iter().any(|place| path.starts_with(at(place)));
            let linked = path.starts_with(at("Drive")) || path.starts_with(&device_support);
            assert!(!inside && !linked, "listed {}", path.display());
        }

        // --all opens them all, but other apps' and personal data, and follows no link
        let run = measure(&places, Scope::All, shots);
        for path in &run.listed {
            let never = path.starts_with(at("Library/Containers"))
                || path.starts_with(at("Library/Reminders"));
            let linked = path.starts_with(at("Drive")) || path.starts_with(&device_support);
            assert!(!never && !linked, "listed {}", path.display());
        }
        let mut once = run.listed.clone();
        once.dedup();
        assert_eq!(once, run.listed);
        let opened = [
            "Desktop/ds",
            "Library/CloudStorage/Dropbox",
            "Library/Mobile Documents",
            "Library/Biome",
            "Library/Photos/Libraries/S.photoslibrary",
            "Pictures/P.photoslibrary",
            "Dropbox",
            ".Trash",
        ];
        for place in opened {
            assert!(run.listed.contains(&at(place)), "{place} was not listed");
        }
        // Everything but the totals' own blocks and the two folders never opened
        let totals: u64 = ["", "Library", "Library/Caches", "Library/CloudStorage"]
            .map(|path| own(&at(path)))
            .iter()
            .sum();
        let never = du(&at("Library/Containers")) + du(&at("Library/Reminders"));
        assert_eq!(
            bytes_of(&run.report, &home),
            Some(du(&home) - totals - never)
        );
        let unopened: Vec<PathBuf> = run.report.unopened.iter().map(|p| p.path.clone()).collect();
        assert_eq!(
            unopened,
            [at("Library/Containers"), at("Library/Reminders")]
        );
        assert!(
            run.report
                .hits
                .iter()
                .any(|hit| hit.path == at("Desktop/Shots"))
        );
        assert!(run.report.hits.iter().any(|hit| hit.path == at(".Trash")));
        assert_eq!(listing(&root), before);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unreadable_folders_are_counted_not_printed() {
        let (root, home) = tree("info-unreadable");
        fill(
            &home,
            &["proj/locked/f", "proj/locked/inner/f", "proj/open/f"],
        );
        fill(&home, &["shut/f"]);
        let locked = home.join("proj/locked");
        let shut = home.join("shut");
        chmod(&locked, 0o000);
        chmod(&shut, 0o000);
        // root reads it anyway
        let readable = fs::read_dir(&locked).is_ok();
        let run = measure(&places(&home), Scope::Default, None);
        chmod(&locked, 0o755);
        chmod(&shut, 0o755);
        if !readable {
            // One folder below a root that was measured, and a root that was not
            let refused = [
                (home.join("proj"), Refusal::Permissions, 1),
                (shut, Refusal::Permissions, 0),
            ];
            assert_eq!(run.report.refused, refused);
            let line = "    no read permission (the folder's owner or mode): ~/proj (1 folder in it), ~/shut";
            assert!(
                run.lines.iter().any(|shown| shown == line),
                "{:?}",
                run.lines
            );
            // Not a reason to grant Full Disk Access
            assert!(
                !run.lines
                    .iter()
                    .any(|shown| shown.contains("Full Disk Access"))
            );
            assert!(!run.listed.contains(&locked.join("inner")));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_folder_holding_the_current_directory_is_measured_in_a_terminal() {
        let (root, home) = tree("info-cwd");
        fill(
            &home,
            &[
                "Documents/proj/f",
                "Documents/Old.photoslibrary/f",
                "Downloads/f",
                "Library/CloudStorage/Dropbox/x/f",
                "Library/CloudStorage/GoogleDrive-a/f",
                "Pictures/P.photoslibrary/sub/f",
                "Pictures/P.photoslibrary/Q.photoslibrary/f",
                "Pictures/R.photoslibrary/f",
                "X.photoslibrary/sub/f",
            ],
        );
        let at = |path: &str| home.join(path);
        let base = places(&home);
        let run = measure(
            &inside(&base, &at("Documents/proj"), true),
            Scope::Default,
            None,
        );
        assert!(run.listed.contains(&at("Documents/proj")));
        let photos = at("Documents/Old.photoslibrary");
        let closed =
            |path: &PathBuf| path.starts_with(&photos) || path.starts_with(at("Downloads"));
        assert!(!run.listed.iter().any(closed));
        let documents = du(&at("Documents")) - du(&photos);
        assert_eq!(bytes_of(&run.report, &at("Documents")), Some(documents));
        assert!(run.report.unopened.iter().any(|place| place.path == photos));

        // Without a terminal nobody may be there to answer macOS
        let run = measure(
            &inside(&base, &at("Documents/proj"), false),
            Scope::Default,
            None,
        );
        assert!(
            !run.listed
                .iter()
                .any(|path| path.starts_with(at("Documents")))
        );
        let note = |run: &Run, path: &Path| {
            let place = run.report.unopened.iter().find(|place| place.path == path);
            place.and_then(|place| place.note.clone())
        };
        assert_eq!(note(&run, &at("Documents")).as_deref(), Some(CWD_NOTE));
        assert!(
            run.lines
                .iter()
                .any(|line| line.contains("run mclean info in a terminal"))
        );

        // In a cloud folder, only that provider's folder is opened
        let dropbox = at("Library/CloudStorage/Dropbox/x");
        let cloud = |path: &&PathBuf| path.starts_with(at("Library/CloudStorage"));
        let run = measure(&inside(&base, &dropbox, true), Scope::Default, None);
        assert!(run.listed.contains(&dropbox));
        let opened: Vec<&PathBuf> = run.listed.iter().filter(cloud).collect();
        let provider = [at("Library/CloudStorage/Dropbox"), dropbox.clone()];
        assert_eq!(opened, provider.iter().collect::<Vec<_>>());
        // and only while listings cannot download it
        let mut unguarded = inside(&base, &dropbox, true);
        unguarded.cloud_guard = false;
        let run = measure(&unguarded, Scope::Default, None);
        assert!(!run.listed.iter().any(|path| cloud(&path)));
        assert_eq!(note(&run, &provider[0]).as_deref(), Some(NO_GUARD_NOTE));
        // Without a terminal the provider is not even named: that takes reading the current
        // directory
        let run = measure(&inside(&base, &dropbox, false), Scope::Default, None);
        assert!(!run.listed.iter().any(|path| cloud(&path)));
        let storage = at("Library/CloudStorage");
        assert_eq!(note(&run, &storage).as_deref(), Some(CLOUD_CWD_NOTE));
        assert!(
            !run.report
                .unopened
                .iter()
                .any(|place| place.path == provider[0])
        );

        // A Photos library holding it opens too, in a terminal; one inside it stays closed
        let library = at("Pictures/P.photoslibrary");
        let run = measure(
            &inside(&base, &library.join("sub"), true),
            Scope::Default,
            None,
        );
        assert!(run.listed.contains(&library.join("sub")));
        let nested = library.join("Q.photoslibrary");
        let shut = |path: &&PathBuf| {
            path.starts_with(&nested) || path.starts_with(at("Pictures/R.photoslibrary"))
        };
        assert!(!run.listed.iter().any(|path| shut(&path)));
        assert_eq!(
            bytes_of(&run.report, &library),
            Some(du(&library) - du(&nested))
        );
        assert_eq!(note(&run, &nested).as_deref(), Some(PHOTOS_HINT));
        let run = measure(
            &inside(&base, &library.join("sub"), false),
            Scope::Default,
            None,
        );
        assert!(!run.listed.iter().any(|path| path.starts_with(&library)));
        assert_eq!(note(&run, &library).as_deref(), Some(CWD_NOTE));
        // and so does one in the home folder, which is a guarded place of its own
        let top = at("X.photoslibrary");
        let run = measure(&inside(&base, &top.join("sub"), true), Scope::Default, None);
        assert!(run.listed.contains(&top.join("sub")));
        assert_eq!(bytes_of(&run.report, &top), Some(du(&top)));
        let run = measure(
            &inside(&base, &top.join("sub"), false),
            Scope::Default,
            None,
        );
        assert!(!run.listed.iter().any(|path| path.starts_with(&top)));
        assert_eq!(note(&run, &top).as_deref(), Some(CWD_NOTE));
        // and so does one that is a root itself, an entry of /private/tmp; its sibling stays closed
        let tmp = root.join("tmp");
        fill(&tmp, &["T.photoslibrary/sub/f", "U.photoslibrary/f"]);
        let (entry, sibling) = (tmp.join("T.photoslibrary"), tmp.join("U.photoslibrary"));
        let mut owned = base.clone();
        owned.system = vec![(tmp, Take::Owned)];
        let run = measure(
            &inside(&owned, &entry.join("sub"), true),
            Scope::Default,
            None,
        );
        assert!(run.listed.contains(&entry.join("sub")));
        assert_eq!(bytes_of(&run.report, &entry), Some(du(&entry)));
        assert!(!run.listed.iter().any(|path| path.starts_with(&sibling)));
        assert_eq!(note(&run, &sibling).as_deref(), Some(PHOTOS_HINT));
        let run = measure(
            &inside(&owned, &entry.join("sub"), false),
            Scope::Default,
            None,
        );
        assert!(!run.listed.iter().any(|path| path.starts_with(&entry)));
        assert_eq!(note(&run, &entry).as_deref(), Some(CWD_NOTE));
        assert_eq!(note(&run, &sibling).as_deref(), Some(PHOTOS_HINT));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_current_directory_is_read_only_in_a_terminal_inside_cloud_storage() {
        let (root, home) = tree("info-read-cwd");
        fill(
            &home,
            &["Documents/proj/f", "Library/CloudStorage/Dropbox/x/f"],
        );
        // What cwd_in_cloud_storage gives, and how often it ran getcwd
        let read = |dir: &Path, terminal: bool| {
            let mut calls = 0;
            let cwd = cwd_in_cloud_storage(&home, terminal, &folders_holding(dir), || {
                calls += 1;
                Ok(dir.to_path_buf())
            });
            (cwd, calls)
        };
        let dropbox = home.join("Library/CloudStorage/Dropbox/x");
        assert_eq!(read(&dropbox, true), (Some(dropbox.clone()), 1));
        // Anywhere else, or without a terminal, it never runs
        assert_eq!(read(&dropbox, false), (None, 0));
        assert_eq!(read(&home.join("Documents/proj"), true), (None, 0));
        assert_eq!(read(&home.join("Library"), true), (None, 0));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn roots_are_checked_before_they_are_read() {
        let (root, home) = tree("info-roots");
        fill(&root, &["real/f", "file", "tmp/mine/f", "outer/inner/f"]);
        link(&root.join("real"), &root.join("link"));
        let mut places = places(&home);
        places.system = vec![
            (root.join("link"), Take::Whole),
            (root.join("file"), Take::Whole),
            (root.join("missing"), Take::Whole),
            (root.join("outer/inner"), Take::Whole),
            (root.join("outer"), Take::Whole),
            (root.join("tmp"), Take::Owned),
        ];
        // The temp folder's entries are another user's
        places.uid = getuid().wrapping_add(1);
        let run = measure(&places, Scope::Default, None);
        let tops = |run: &Run| {
            let tops = run.report.nodes.iter().filter(|node| node.parent.is_none());
            sorted(
                tops.map(|node| (node.path.clone(), node.bytes))
                    .collect::<Vec<_>>(),
            )
        };
        let expected = vec![
            (root.join("file"), du(&root.join("file"))),
            (home.clone(), 0),
            (root.join("link"), own(&root.join("link"))),
            (root.join("outer"), du(&root.join("outer"))),
            (root.join("tmp"), 0),
        ];
        assert_eq!(tops(&run), expected);
        let system: Vec<&PathBuf> = run
            .listed
            .iter()
            .filter(|path| path.starts_with(&root) && !path.starts_with(&home))
            .collect();
        let listed = [
            root.join("outer"),
            root.join("outer/inner"),
            root.join("tmp"),
        ];
        assert_eq!(system, listed.iter().collect::<Vec<_>>());
        // This user's own entries are measured, under a total named for them
        places.uid = getuid();
        let run = measure(&places, Scope::Default, None);
        assert_eq!(
            bytes_of(&run.report, &root.join("tmp")),
            Some(du(&root.join("tmp/mine")))
        );
        let name = format!("{} (yours)", root.join("tmp").display());
        assert!(
            run.report
                .nodes
                .iter()
                .any(|node| node.name.as_ref() == Some(&name))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sizes_match_du_and_a_hard_link_goes_to_the_first_path() {
        let (root, home) = tree("info-sizes");
        let now = SystemTime::now();
        put(&home.join(".npm/_cacache/content/a"), 100_000, now);
        put(&home.join(".npm/_cacache/index"), 5_000, now);
        put(&home.join(".cargo/registry/cache/b"), 50_000, now);
        put(&home.join("deep/1/2/3/4/f"), 30_000, now);
        put(&home.join("top.txt"), 20_000, now);
        let shared = home.join(".npm/_cacache/content/a");
        fs::hard_link(&shared, home.join(".cargo/registry/cache/a")).unwrap();
        let before = listing(&root);
        let places = places(&home);
        let run = measure(&places, Scope::Default, None);
        let blocks = own(&shared);
        let hit = |path: &str| {
            let found = run
                .report
                .hits
                .iter()
                .find(|hit| hit.path == home.join(path));
            found.map(|hit| hit.bytes)
        };
        // ~/.cargo sorts before ~/.npm, so the shared file counts there
        assert_eq!(
            hit(".cargo/registry"),
            Some(du(&home.join(".cargo/registry")))
        );
        assert_eq!(
            hit(".npm/_cacache"),
            Some(du(&home.join(".npm/_cacache")) - blocks)
        );
        assert_eq!(
            bytes_of(&run.report, &home.join("deep")),
            Some(du(&home.join("deep")))
        );
        let files = run
            .report
            .nodes
            .iter()
            .find(|node| node.name.is_some())
            .unwrap();
        assert_eq!(files.bytes, du(&home.join("top.txt")));
        assert_eq!(
            bytes_of(&run.report, &home),
            Some(du(&home) - own(&home) - blocks)
        );
        // Folders 3 levels below a root have no size of their own
        assert!(bytes_of(&run.report, &home.join("deep/1/2")).is_some());
        assert!(bytes_of(&run.report, &home.join("deep/1/2/3")).is_none());
        // The same tree gives the same report, whichever thread met which link first
        for _ in 0..3 {
            assert_eq!(measure(&places, Scope::Default, None).lines, run.lines);
        }
        assert_eq!(listing(&root), before);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn build_output_is_tallied_like_mclean_scans() {
        let (root, home) = tree("info-builds");
        let work = home.join("w");
        let (new, old) = (SystemTime::now(), cutoff() - DAY);
        let files = [
            ("app/package.json", new),
            ("app/node_modules/m/f", new),
            ("app/.next/f", new),
            ("rs/Cargo.toml", new),
            ("rs/target/debug/deps/x", new),
            ("rs/target/debug/f", new),
            ("outside/y", new),
            ("lib/node_modules/f", new),
            ("lib/target/f", new),
            // Tools installed in a node_modules with no package.json beside it
            ("lib/node_modules/npm/package.json", new),
            ("lib/node_modules/npm/node_modules/f", new),
            ("lib/node_modules/npm/logs/devnet/old.log", old),
            ("web/package.json", new),
            ("web/node_modules/a/package.json", new),
            ("web/node_modules/a/node_modules/f", new),
            ("repo/.git/x/package.json", new),
            ("repo/.git/x/node_modules/f", new),
            ("logs/devnet/old.log", old),
            ("logs/devnet/new.log", new),
            ("logs/devnet/.git/old", old),
            ("logs/testnet/sub/old.log", old),
            ("logs/devnet/app/package.json", new),
            ("logs/devnet/app/node_modules/f", old),
            ("other/logs/mainnet/old.log", old),
            // An app bundle's own packages, and a project named like a domain, which is none
            ("Editor.app/Contents/Info.plist", new),
            ("Editor.app/Contents/Resources/app/package.json", new),
            ("Editor.app/Contents/Resources/app/node_modules/f", new),
            ("notes.app/package.json", new),
            ("notes.app/node_modules/f", new),
            ("notes.app/contents/Info.plist", new),
        ];
        for (file, mtime) in files {
            put(&work.join(file), 9_000, mtime);
        }
        // Such a node_modules in the home folder itself
        fill(
            &home,
            &[
                "node_modules/npm/package.json",
                "node_modules/npm/node_modules/f",
            ],
        );
        // A pair inside one target counts once; a link from outside makes a file count in none
        let debug = work.join("rs/target/debug");
        fs::hard_link(debug.join("deps/x"), debug.join("x")).unwrap();
        fs::hard_link(work.join("outside/y"), debug.join("y")).unwrap();
        let run = measure(&places(&home), Scope::Default, None);
        let plan = plan_cleanup(&work, cutoff(), Modules::Remove, Avoid::new(Some(&home)));
        let kinds = [Kind::NodeModules, Kind::Next, Kind::Target];
        for (tally, kind) in run.report.builds.iter().zip(kinds) {
            let dirs: Vec<&BuildDir> = plan.dirs.iter().filter(|dir| dir.kind == kind).collect();
            let planned = (
                dirs.len() as u32,
                dirs.iter().map(|dir| dir.size).sum::<u64>(),
            );
            assert_eq!((tally.count, tally.bytes), planned, "{}", kind.name());
        }
        let counts: Vec<u32> = run.report.builds.iter().map(|tally| tally.count).collect();
        assert_eq!(counts, [3, 1, 1]);
        let logs: usize = plan.logs.iter().map(|folder| folder.files.len()).sum();
        let found = (
            run.report.old_logs.count as usize,
            run.report.old_logs.bytes,
        );
        assert_eq!(found, (logs, plan.log_bytes()));
        assert_eq!(logs, 4);
        let line = run
            .lines
            .iter()
            .find(|line| line.starts_with("  build output: "))
            .unwrap();
        assert!(
            line.starts_with("  build output: 3 node_modules ("),
            "{line}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn build_folders_cargo_made_are_tallied_like_mclean_scans() {
        let (root, home) = tree("info-told");
        let tmp = root.join("tmp");
        let project = |dir: &Path| {
            for file in [
                "package.json",
                "node_modules/m/f",
                ".next/f",
                "Cargo.toml",
                "target/f",
            ] {
                put(&dir.join(file), 9_000, SystemTime::now());
            }
            put(&dir.join("logs/devnet/old"), 9_000, cutoff() - DAY);
            put_key(&dir.join("cache"), "srs-fp-65536", 9_000);
            put_cargo(&dir.join("out"));
            // Not found where only Rust build folders are: they are in what stays there
            put_cargo(&dir.join("node_modules/tool/out"));
            put_cargo(&dir.join("logs/devnet/out"));
            put_cargo(&dir.join(".next/out"));
        };
        for dir in [
            "w/app",
            "w/app/.claude/worktrees/one",
            // Where coding agents work. A build ran in two of the places themselves, below.
            ".claude/worktrees/one",
            ".claude-worktrees/one",
            ".codex/worktrees/one",
            ".cursor/worktrees/one",
            ".gemini/antigravity/brain/one/scratch",
            ".gemini/antigravity-ide/worktrees/one",
            // Their own files, and another program's
            ".claude/plugins/tool",
            ".gemini/antigravity/brain/one",
            ".other/worktrees/one",
        ] {
            project(&home.join(dir));
        }
        for dir in [
            // Roots themselves
            "build",
            ".claude-worktrees",
            ".claude-worktrees/build",
            ".codex/worktrees",
            "w/deep/build/tmp/nested",
            "w/deep/build",
            // One that holds something else, and a folder a build ran in
            "w/shared",
            "w/shared/tmp/inner",
            "w/notes",
            "w/notes/inner",
            "w/repo/.git/build",
        ] {
            put_cargo(&home.join(dir));
        }
        fill(
            &home,
            &["w/shared/notes", "w/notes/Cargo.toml", "w/notes/target/f"],
        );
        // A build ran in a folder above a place, and one in the home folder, which is around none
        fill(
            &home,
            &[
                ".gemini/antigravity-ide/.rustc_info.json",
                ".rustc_info.json",
            ],
        );
        // Below a listed folder: its entries are roots
        put_cargo(&tmp.join("build"));
        put_cargo(&tmp.join("around"));
        fs::remove_file(tmp.join("around/CACHEDIR.TAG")).unwrap();
        put_cargo(&tmp.join("around/inner"));
        // A root a scan would start in: it goes by the folders in it. And a listed folder a build
        // ran in.
        let (whole, ran, started) = (root.join("whole"), root.join("ran"), root.join("started"));
        for dir in [&whole, &ran, &started] {
            put_cargo(dir);
            put_cargo(&dir.join("inner"));
        }
        fs::remove_file(whole.join(".rustc_info.json")).unwrap();
        fill(&ran, &["app/Cargo.toml", "app/target/f"]);
        // A file with a link in two of them counts once, one linked elsewhere in none
        let deps = |folder: &str| home.join(folder).join("debug/deps/x");
        fs::hard_link(deps("build"), home.join("w/deep/build/debug/linked")).unwrap();
        fs::hard_link(deps("w/app/out"), home.join("w/elsewhere")).unwrap();

        let mut places = places(&home);
        places.system = vec![
            (tmp.clone(), Take::Owned),
            (whole.clone(), Take::Whole),
            (started.clone(), Take::Whole),
            (ran.clone(), Take::Entries),
        ];
        let run = measure(&places, Scope::Default, None);
        let plans = [&home, &tmp, &whole, &started, &ran].map(|start| {
            let avoid = Avoid::new(Some(&home));
            plan_cleanup(start, cutoff(), Modules::Remove, avoid)
        });
        for (tally, kind) in
            run.report
                .builds
                .iter()
                .zip([Kind::NodeModules, Kind::Next, Kind::Target])
        {
            let dirs: Vec<&BuildDir> = plans
                .iter()
                .flat_map(|plan| &plan.dirs)
                .filter(|dir| dir.kind == kind)
                .collect();
            let planned = (
                dirs.len() as u32,
                dirs.iter().map(|dir| dir.size).sum::<u64>(),
            );
            assert_eq!((tally.count, tally.bytes), planned, "{}", kind.name());
        }
        let counts: Vec<u32> = run.report.builds.iter().map(|tally| tally.count).collect();
        // Rust: out and target in the two projects and in three places, by its name only in the two
        // a build ran in and the one below another; ~/build, w/deep/build, tmp/build and whole/inner; and the two beside a
        // Cargo.toml in folders a build ran in
        assert_eq!(counts, [2, 2, 2 * 5 + 3 + 4 + 2]);
        let logs: usize = plans.iter().map(|plan| plan.logs.len()).sum();
        assert_eq!((run.report.old_logs.count as usize, logs), (2, 2));
        let keys: usize = plans.iter().map(|plan| plan.keys.len()).sum();
        assert_eq!((run.report.keys.count as usize, keys), (2, 2));
        // The keys in the agents' folders are not listed as someone's copies either
        assert_eq!(run.report.kept_keys, []);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn o1js_keys_are_tallied_like_mclean_scans() {
        let (root, home) = tree("info-o1js");
        let key = |dir: &str, name: &str| put_key(&home.join(dir), name, 9_000);
        // Cleaned: in a project, and next to a package.json in the home folder itself
        fill(
            &home,
            &["package.json", "w/app/package.json", "w/web/package.json"],
        );
        for name in KEY_NAMES {
            key("w/app/cache", name);
        }
        key("w/web/keys", "srs-fp-65536");
        key("cache", "step-pk-a");
        fill(&home, &["w/app/cache/README", "w/app/cache/wrap-pk-alone"]);
        // A key linked in both projects counts once, one linked elsewhere not at all
        let app = home.join("w/app/cache");
        let web = home.join("w/web/keys");
        fs::remove_file(web.join("srs-fp-65536")).unwrap();
        fs::hard_link(app.join("srs-fp-65536"), web.join("srs-fp-65536")).unwrap();
        fs::hard_link(app.join("srs-fq-32768"), home.join("w/copy")).unwrap();
        // Kept by hand: no package.json beside them. The screenshot folder has a row of its own.
        key("moved/agent", "srs-fp-65536");
        key("Shots/agent", "srs-fp-65536");
        fill(&home, &["Shots/a.png"]);
        // Neither: in build output, a .git, an installed tool, a hidden folder of the home folder
        // and the home folder itself; and o1js's own cache, a home cache
        for dir in [
            "w/app/node_modules/m/cache",
            "w/app/.git/cache",
            "lib/node_modules/npm/cache",
            ".tool/cache",
            "",
            "Library/Caches/o1js",
        ] {
            key(dir, "srs-fp-65536");
        }
        fill(
            &home,
            &[
                "w/app/node_modules/m/package.json",
                "lib/node_modules/npm/package.json",
                ".tool/package.json",
            ],
        );

        let shots = home.join("Shots");
        let run = measure(&places(&home), Scope::Default, Some(shots.clone()));

        let plan = plan_cleanup(&home, cutoff(), Modules::Remove, Avoid::new(Some(&home)));
        let planned: Vec<&Path> = plan.keys.iter().map(|keys| keys.path.as_path()).collect();
        assert_eq!(planned, [home.join("cache"), app, web]);
        let keys = &run.report.keys;
        assert_eq!((keys.count, keys.bytes), (3, plan.key_bytes()));
        let entry = |dir: &str| du(&home.join(dir)) - own(&home.join(dir));
        let kept = [
            (shots.join("agent"), entry("Shots/agent")),
            (home.join("moved/agent"), entry("moved/agent")),
        ];
        assert_eq!(run.report.kept_keys, kept);
        // Listed on their own, so not in the row that holds them too
        let of = |path: &Path| {
            let hit = run.report.hits.iter().find(|hit| hit.path == path);
            hit.map(|hit| hit.bytes)
        };
        assert_eq!(of(&shots), Some(du(&shots) - entry("Shots/agent")));
        let cache = home.join("Library/Caches/o1js");
        assert_eq!(of(&cache), Some(du(&cache)));
        let line = format!(
            "  o1js prover keys in projects: 3 folders ({})",
            format_size(plan.key_bytes())
        );
        assert!(run.lines.contains(&line), "{line}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn build_output_at_a_root_is_tallied_too() {
        let (root, home) = tree("info-root-builds");
        let tmp = root.join("tmp");
        fill(
            &home,
            &[
                "package.json",
                "node_modules/m/f",
                "Cargo.toml",
                "target/debug/f",
                "repo/.git/x/package.json",
                "repo/.git/x/node_modules/f",
                "app/package.json",
                "app/node_modules/f",
                // Left alone by mclean's scan from the home folder: programs' data, a home cache
                // and a folder set aside
                ".config/tool/package.json",
                ".config/tool/node_modules/f",
                "Library/pnpm/global/5/package.json",
                "Library/pnpm/global/5/node_modules/f",
                "go/pkg/mod/m@v1/package.json",
                "go/pkg/mod/m@v1/node_modules/f",
                "app/.mclean-removing-1-0/package.json",
                "app/.mclean-removing-1-0/node_modules/f",
                // The user's own apps, which may hold tools with their packages
                "Applications/tool/package.json",
                "Applications/tool/node_modules/f",
            ],
        );
        // An app bundle as a root, and a project named like a domain, which is no bundle
        fill(
            &tmp,
            &[
                "package.json",
                "node_modules/f",
                ".next/f",
                "Tool.app/Contents/Info.plist",
                "Tool.app/Contents/Resources/app/package.json",
                "Tool.app/Contents/Resources/app/node_modules/f",
                "site.app/package.json",
                "site.app/node_modules/f",
            ],
        );
        // A system folder, and a temporary one in another
        let (opt, folders) = (root.join("opt/homebrew"), root.join("private/var/folders"));
        for place in [&opt, &folders] {
            fill(
                place,
                &[
                    "tool/package.json",
                    "tool/node_modules/f",
                    "tool/logs/devnet/f",
                ],
            );
            put(&place.join("tool/logs/devnet/old"), 9_000, cutoff() - DAY);
            put_key(&place.join("tool/cache"), "srs-fp-65536", 9_000);
        }
        let mut places = places(&home);
        places.system = vec![
            (tmp.clone(), Take::Owned),
            (opt.clone(), Take::Whole),
            (folders.clone(), Take::Whole),
        ];
        places.guarded = guards::System::below(&root);
        let run = measure(&places, Scope::Default, None);
        let plans = [&home, &tmp, &opt, &folders].map(|start| {
            let avoid = Avoid {
                system: guards::System::below(&root),
                ..Avoid::new(Some(&home))
            };
            plan_cleanup(start, cutoff(), Modules::Remove, avoid)
        });
        let kinds = [Kind::NodeModules, Kind::Next, Kind::Target];
        for (tally, kind) in run.report.builds.iter().zip(kinds) {
            let dirs: Vec<&BuildDir> = plans
                .iter()
                .flat_map(|plan| &plan.dirs)
                .filter(|dir| dir.kind == kind)
                .collect();
            let planned = (
                dirs.len() as u32,
                dirs.iter().map(|dir| dir.size).sum::<u64>(),
            );
            assert_eq!((tally.count, tally.bytes), planned, "{}", kind.name());
        }
        let counts: Vec<u32> = run.report.builds.iter().map(|tally| tally.count).collect();
        assert_eq!(counts, [5, 1, 1]);
        // The temporary folder's only
        assert_eq!((run.report.old_logs.count, run.report.keys.count), (1, 1));
        assert_eq!(plans.iter().map(|plan| plan.logs.len()).sum::<usize>(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn build_output_with_another_volume_inside_counts_for_nothing() {
        let (root, home) = tree("info-foreign");
        fill(
            &home,
            &[
                "app/package.json",
                "app/node_modules/f",
                "web/package.json",
                "web/node_modules/f",
                "web/node_modules/mnt/f",
            ],
        );
        // Linked from both, and app sorts first: with web's kept, removing app's frees none of it
        let app = home.join("app/node_modules");
        put(&app.join("shared"), 9_000, SystemTime::now());
        fs::hard_link(app.join("shared"), home.join("web/node_modules/shared")).unwrap();
        // mnt stands for a volume mounted in web's: its entry reads as /dev, another device
        let web = home.join("web/node_modules");
        let list = |dir: &Path| -> io::Result<Vec<Entry>> {
            let mut entries = list_dir(dir)?;
            for entry in &mut entries {
                if dir == web && entry.name == "mnt" {
                    entry.meta = fs::symlink_metadata("/dev");
                }
            }
            Ok(entries)
        };
        let probe = commands(None);
        let io = Io {
            probe: &probe,
            list: &list,
        };
        let report = report(&places(&home), Scope::Default, &io);
        let modules = &report.builds[Kind::NodeModules as usize];
        let shared = own(&app.join("shared"));
        assert_eq!((modules.count, modules.bytes), (1, du(&app) - shared));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_link_into_dropped_build_output_counts_for_nothing_whichever_is_met_first() {
        // One file linked from three node_modules and an old log folder; a's path sorts first
        let folders = [
            "/a/node_modules",
            "/b/node_modules",
            "/c/node_modules",
            "/logs/devnet",
        ];
        let targets = [
            Target::Build(0),
            Target::Build(1),
            Target::Build(2),
            Target::Logs,
        ];
        let orders = [[0, 1, 2, 3], [3, 2, 1, 0], [1, 0, 3, 2], [2, 3, 0, 1]];
        for dropped in [None, Some(0), Some(1), Some(2)] {
            for order in orders {
                let mut walk = Walk {
                    nodes: folders
                        .iter()
                        .map(|folder| Node::new(PathBuf::from(folder), None))
                        .collect(),
                    builds: vec![(Kind::NodeModules, 0, 0); 3],
                    ..Walk::default()
                };
                walk.dropped.extend(dropped);
                for at in order {
                    let seen = Sighting {
                        id: (1, 1),
                        bytes: 4096,
                        links: 4,
                        target: Some(targets[at]),
                    };
                    walk.sight(at, &Arc::from(Path::new(folders[at])), seen);
                }
                walk.settle();
                let builds: Vec<u64> = walk.builds.iter().map(|build| build.1).collect();
                // Removing the others frees nothing while one is kept; else a's counts it once
                let expected = if dropped.is_some() {
                    [0; 3]
                } else {
                    [4096, 0, 0]
                };
                assert_eq!(
                    builds, expected,
                    "dropped {dropped:?}, met in order {order:?}"
                );
                assert_eq!(walk.old_logs.bytes, 0);
                assert_eq!(walk.nodes[0].bytes, 4096);
            }
        }
    }

    #[test]
    fn log_folders_at_a_root_are_found_like_mclean_scans() {
        // A home folder named logs: ~/devnet and ~/testnet are log folders, as mclean run in ~ finds
        // them, and the node_modules in one is no build output
        let root = fs::canonicalize(scratch("info-logs-home")).unwrap();
        let home = root.join("logs");
        let (new, old) = (SystemTime::now(), cutoff() - DAY);
        let files = [
            ("devnet/old.log", old),
            ("devnet/sub/old.log", old),
            ("devnet/new.log", new),
            ("devnet/.git/old", old),
            ("testnet/package.json", new),
            ("testnet/node_modules/f", new),
            ("app/package.json", new),
            ("app/node_modules/f", new),
        ];
        for (file, mtime) in files {
            put(&home.join(file), 9_000, mtime);
        }
        let run = measure(&places(&home), Scope::Default, None);
        let plan = plan_cleanup(&home, cutoff(), Modules::Remove, Avoid::new(Some(&home)));
        assert_eq!(plan.dirs.len(), 1);
        let modules = &run.report.builds[Kind::NodeModules as usize];
        assert_eq!((modules.count, modules.bytes), (1, plan.dirs[0].size));
        let logs: usize = plan.logs.iter().map(|folder| folder.files.len()).sum();
        let found = (
            run.report.old_logs.count as usize,
            run.report.old_logs.bytes,
        );
        assert_eq!(found, (logs, plan.log_bytes()));
        assert_eq!(logs, 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_hard_link_at_the_top_counts_once() {
        let (root, home) = tree("info-top-links");
        fill(&home, &[".npm/_cacache/a", ".npm/_cacache/index", "proj/b"]);
        fs::hard_link(home.join(".npm/_cacache/a"), home.join("a-link")).unwrap();
        let sys = root.join("sys");
        fill(&sys, &["dir/c"]);
        fs::hard_link(sys.join("dir/c"), sys.join("c-link")).unwrap();
        let mut places = places(&home);
        places.system = vec![
            (sys.join("dir"), Take::Whole),
            (sys.join("c-link"), Take::Whole),
        ];
        let run = measure(&places, Scope::Default, None);
        // The link in ~ itself sorts first: "~ (files)" holds the file, the npm cache does not
        let a = own(&home.join("a-link"));
        assert_eq!(
            bytes_of(&run.report, &home),
            Some(du(&home) - own(&home) - a)
        );
        let files = run.report.nodes.iter().find(|node| node.name.is_some());
        assert_eq!(files.map(|node| node.bytes), Some(a));
        let cache = home.join(".npm/_cacache");
        let hit = run.report.hits.iter().find(|hit| hit.path == cache);
        assert_eq!(hit.map(|hit| hit.bytes), Some(du(&cache) - a));
        // So does a root that is a file, whose folder is sys
        let c = own(&sys.join("c-link"));
        assert_eq!(bytes_of(&run.report, &sys.join("c-link")), Some(c));
        assert_eq!(
            bytes_of(&run.report, &sys.join("dir")),
            Some(du(&sys.join("dir")) - c)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rows_needing_a_marker_or_a_link_are_decided_by_the_walk() {
        let (root, home) = tree("info-markers");
        let releases = ".local/share/solana/install/releases";
        fill(
            &home,
            &[
                // opam 2 keeps a switch's state in a folder; a file of that name is no switch
                ".opam/default/.opam-switch/switch-state",
                ".opam/default/lib/f",
                ".opam/old/.opam-switch",
                ".opam/old/lib/f",
                ".opam/download-cache/f",
                ".lima/default/diffdisk",
                ".lima/_config/f",
                ".lima/_disks/data/datadisk",
                &format!("{releases}/2.1.0/solana-release/f"),
                &format!("{releases}/1.18.0/solana-release/f"),
            ],
        );
        link(
            Path::new("releases/2.1.0/solana-release"),
            &home.join(".local/share/solana/install/active_release"),
        );
        let run = measure(&places(&home), Scope::Default, None);
        let found: Vec<(PathBuf, &str, u64)> = run
            .report
            .hits
            .iter()
            .map(|hit| (hit.path.clone(), run.report.rows[hit.row].what, hit.bytes))
            .collect();
        let row = |path: &str, what| (home.join(path), what, du(&home.join(path)));
        let expected = vec![
            row(".lima/_disks/data", "Lima disks"),
            row(".lima/default", "Lima VMs with their disks"),
            row(&format!("{releases}/1.18.0"), "Solana releases not in use"),
            row(".opam/default", "opam switches"),
            row(".opam/download-cache", "opam's downloads"),
        ];
        assert_eq!(sorted(found), expected);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_disk_image_is_sized_only_when_it_is_one_file() {
        let (root, home) = tree("info-images");
        fill(&home, &["Disk.dmg", "Bundle.sparsebundle/bands/0"]);
        let (dmg, bundle) = (home.join("Disk.dmg"), home.join("Bundle.sparsebundle"));
        let hdiutil = format!(
            "image-path      : {}\n/dev/disk8s1\tx\t/Volumes/Disk\nimage-path      : {}\n/dev/disk9s1\tx\t/Volumes/Bundle\n",
            dmg.display(),
            bundle.display()
        );
        let answers = commands(None);
        let probe = |program: &str, args: &[&str]| match program {
            "/usr/bin/hdiutil" => Ok(hdiutil.clone()),
            _ => answers(program, args),
        };
        let io = Io {
            probe: &probe,
            list: &list_dir,
        };
        let places = places(&home);
        let report = report(&places, Scope::Default, &io);
        assert_eq!(image_bytes(&dmg), Some(own(&dmg)));
        assert_eq!(image_bytes(&bundle), None);
        let text = flat(&render(
            &report,
            &places,
            Scope::Default,
            "Cursor",
            Duration::ZERO,
        ));
        let sentences = [
            format!(
                "Disk image attached: ~/Disk.dmg ({}), mounted at /Volumes/Disk: eject it",
                format_size(own(&dmg))
            ),
            "Disk image attached: ~/Bundle.sparsebundle, mounted at /Volumes/Bundle: attached by macOS or an app: leave it".to_string(),
        ];
        for sentence in sentences {
            assert!(text.contains(&sentence), "missing: {sentence}\n{text}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_per_user_folders_come_from_tmpdir_only_when_it_names_them() {
        let (root, _) = tree("info-user-folders");
        let base = root.join("folders");
        let per_user = base.join("xy/abc");
        let (temp, cache) = (per_user.join("T"), per_user.join("C"));
        fs::create_dir_all(&temp).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(root.join("elsewhere/T")).unwrap();
        let uid = getuid();
        let found = |tmpdir: &Path| user_folders(Some(tmpdir.into()), uid, &base);
        let both = (Some(temp.clone()), Some(cache.clone()));
        assert_eq!(found(&temp), both);
        // macOS sets it with a slash at the end
        assert_eq!(found(Path::new(&format!("{}/", temp.display()))), both);
        // Through a link, as /var/folders/xx/<user>/T/ reaches /private/var/folders
        link(&base, &root.join("var"));
        assert_eq!(found(&root.join("var/xy/abc/T/")), both);
        // Not resolved when relative: that would read the current directory
        let here = std::env::current_dir().unwrap();
        let up = "../".repeat(here.components().count() - 1);
        let relative = Path::new(&up).join(temp.strip_prefix("/").unwrap());
        assert!(fs::canonicalize(&relative).is_ok_and(|real| real == temp));
        assert_eq!(found(&relative), (None, None));
        // Not macOS's T: elsewhere, a level up, named otherwise, another user's
        assert_eq!(found(&root.join("elsewhere/T")), (None, None));
        assert_eq!(found(&per_user), (None, None));
        assert_eq!(found(&cache), (None, None));
        let other = user_folders(Some(temp.clone().into()), uid.wrapping_add(1), &base);
        assert_eq!(other, (None, None));
        // Missing, unset or empty: nothing, and nothing is made
        fs::remove_dir(&cache).unwrap();
        assert_eq!(found(&temp), (Some(temp.clone()), None));
        fs::remove_dir(&temp).unwrap();
        assert_eq!(found(&temp), (None, None));
        assert_eq!(user_folders(None, uid, &base), (None, None));
        assert_eq!(
            user_folders(Some(OsString::new()), uid, &base),
            (None, None)
        );
        let left = [
            root.join("elsewhere"),
            root.join("elsewhere/T"),
            base.clone(),
            base.join("xy"),
            per_user,
            root.join("home"),
            root.join("var"),
        ];
        assert_eq!(listing(&root), left);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_folders_holding_a_directory_come_from_lstat() {
        let (root, home) = tree("info-holding");
        fill(&home, &["a/b/f"]);
        let dir = home.join("a/b");
        let ids: HashSet<(u64, u64)> = dir
            .ancestors()
            .map(|up| {
                let meta = fs::symlink_metadata(up).unwrap();
                (meta.dev(), meta.ino())
            })
            .collect();
        assert_eq!(folders_holding(&dir), ids);
        assert!(folders_holding(&root.join("missing")).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn commands_run_in_the_root_folder() {
        assert_eq!(
            probe_in_root("sh", &["-c", "pwd -P"]),
            Ok("/\n".to_string())
        );
        let failed = probe_in_root("sh", &["-c", "exit 3"]).unwrap_err();
        assert!(failed.starts_with("sh -c exit 3 failed"), "{failed}");
    }

    #[test]
    fn older_versions_are_the_ones_below_the_newest_version() {
        let (root, home) = tree("info-versions");
        let now = SystemTime::now();
        let folders = [
            (
                ".cursor/extensions/openai.chatgpt-26.1215.61830-darwin-arm64/f",
                30_000,
            ),
            (
                ".cursor/extensions/openai.chatgpt-26.1110.1-darwin-arm64/f",
                20_000,
            ),
            (".cursor/extensions/openai.chatgpt-25.9.0/f", 10_000),
            (".cursor/extensions/anthropic.claude-code-2.1.9/f", 10_000),
            (".cursor/extensions/anthropic.claude-code-2.1.10/f", 10_000),
            (".cursor/extensions/single.ext-1.0.0/f", 10_000),
            (".cursor/extensions/.obsolete", 100),
            (".cursor/extensions/extensions.json", 100),
            (".pulumi/plugins/resource-aws-v7.58.0/f", 10_000),
            (".pulumi/plugins/resource-aws-v7.9.0/f", 10_000),
            (".pulumi/plugins/resource-aws-v7.58.0.lock", 0),
            // A tie with the newest stays, as in mclean
            (".pulumi/plugins/resource-aws-v7.58.0-rc.1/f", 10_000),
            // The newest store generation stays, and so does one installs link into
            ("Library/pnpm/store/v3/f", 10_000),
            ("Library/pnpm/store/v10/links/f", 10_000),
            ("Library/pnpm/store/v11/f", 10_000),
        ];
        for (path, len) in folders {
            put(&home.join(path), len, now);
        }
        let run = measure(&places(&home), Scope::Default, None);
        let size = |path: &str| du(&home.join(".cursor/extensions").join(path));
        type Found = (Group, String, String, String, usize, u64, Vec<PathBuf>);
        let found: Vec<Found> = run
            .report
            .older
            .iter()
            .map(|older| {
                let (label, how) = (older.label.clone(), older.how.clone());
                let nodes = older
                    .nodes
                    .iter()
                    .map(|&node| run.report.nodes[node].path.clone())
                    .collect();
                let (newest, count) = (older.newest.clone(), older.count);
                (older.group, label, how, newest, count, older.bytes, nodes)
            })
            .collect();
        let row = |group: Group, label: &str, how: &str, newest: &str, paths: &[&str]| {
            let paths: Vec<PathBuf> = paths.iter().map(|path| home.join(path)).collect();
            let bytes = paths.iter().map(|path| du(path)).sum();
            let (label, how, newest) = (label.to_string(), how.to_string(), newest.to_string());
            (group, label, how, newest, paths.len(), bytes, paths)
        };
        let editor = "the editor deletes those it marked obsolete as it starts; mclean does while the editor is not running";
        let expected = [
            row(
                Group::Tool,
                "~/.cursor/extensions/anthropic.claude-code-*",
                editor,
                "2.1.10",
                &[".cursor/extensions/anthropic.claude-code-2.1.9"],
            ),
            row(
                Group::Tool,
                "~/.cursor/extensions/openai.chatgpt-*",
                editor,
                "26.1215.61830",
                &[
                    ".cursor/extensions/openai.chatgpt-25.9.0",
                    ".cursor/extensions/openai.chatgpt-26.1110.1-darwin-arm64",
                ],
            ),
            row(
                Group::Mclean,
                "~/.pulumi/plugins/resource-aws-v*",
                "pulumi installs a version a program needs",
                "7.58.0",
                &[".pulumi/plugins/resource-aws-v7.9.0"],
            ),
            row(
                Group::Mclean,
                "~/Library/pnpm/store/v*",
                "an older pnpm that a project pins (packageManager) downloads into its generation again when it installs",
                "v11",
                &["Library/pnpm/store/v3"],
            ),
        ];
        let mut found = found;
        for older in &mut found {
            older.6.sort();
        }
        assert_eq!(found, expected);
        assert_eq!(
            size("openai.chatgpt-25.9.0") + size("openai.chatgpt-26.1110.1-darwin-arm64"),
            expected[1].5
        );
        // The store's row leaves out the generation listed above
        let store = home.join("Library/pnpm/store");
        let net = run
            .report
            .hits
            .iter()
            .find(|hit| hit.path == store)
            .unwrap();
        assert_eq!(net.bytes, du(&store) - du(&store.join("v3")));
        // Homebrew keeps each version of a formula in its Cellar folder
        let catalog = Catalog::new(&home, 501, None, None);
        let node = |path: &str, bytes: u64| Node {
            hit: row_of(&catalog, path, false),
            bytes,
            ..Node::new(PathBuf::from(path), None)
        };
        let nodes = [
            node("/opt/homebrew/Cellar/node/22.1.0", 3),
            node("/opt/homebrew/Cellar/node/23.10.0", 5),
            node("/opt/homebrew/Cellar/node/23.9.0_1", 7),
            node("/opt/homebrew/Cellar/jq/1.7.1", 9),
        ];
        let older = older_versions(&nodes, &catalog, &home);
        let found: Vec<_> = older
            .iter()
            .map(|older| {
                (
                    older.group,
                    older.label.as_str(),
                    older.how.as_str(),
                    older.newest.as_str(),
                    older.count,
                    older.bytes,
                )
            })
            .collect();
        let cellar = "/opt/homebrew/Cellar/node";
        let how = "brew cleanup node (keeps the newest)";
        assert_eq!(found, [(Group::Tool, cellar, how, "23.10.0", 2, 10)]);
        fs::remove_dir_all(root).unwrap();
    }

    // The report's lines as one text, with runs of spaces as one: to find wrapped sentences
    fn flat(lines: &[String]) -> String {
        lines
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn the_report_groups_sorts_and_hides_small_items() {
        let home = PathBuf::from("/Users/me");
        let catalog = Catalog::new(&home, 501, None, None);
        let hit = |path: &str, bytes: u64| Hit {
            row: row_of(&catalog, path, false).unwrap(),
            path: PathBuf::from(path),
            bytes,
        };
        let hits = vec![
            hit("/Users/me/.npm/_cacache", 44 * GIB),
            // Sized only to leave it out of the row above: never listed
            hit(
                "/Users/me/.cache/node/corepack/lastKnownGood.json",
                200 * MIB,
            ),
            hit("/Users/me/.cargo/registry", 3 * GIB),
            hit("/Users/me/.cargo/git", 3 * GIB),
            hit("/Users/me/Library/Caches/pip", 50 * MIB),
            hit(
                "/Users/me/.rustup/toolchains/stable-aarch64-apple-darwin",
                2 * GIB,
            ),
            hit(
                "/Users/me/.rustup/toolchains/nightly-aarch64-apple-darwin",
                GIB,
            ),
            hit(
                "/Users/me/.rustup/toolchains/1.90.0-aarch64-apple-darwin",
                60 * MIB,
            ),
            hit("/Users/me/Library/pnpm/store", 4 * GIB),
            hit("/Users/me/Library/Application Support/Garmin", 12 * GIB),
            hit("/Users/me/Library/Caches/cursor-updater", 300 * MIB),
            hit("/Users/me/Library/Caches/com.x.ShipIt", 200 * MIB),
        ];
        let mut nodes = Vec::new();
        let mut add = |path: &str, parent: Option<usize>, bytes: u64, rollup: bool| {
            nodes.push(Node {
                rollup,
                bytes,
                ..Node::new(PathBuf::from(path), parent)
            });
            nodes.len() - 1
        };
        let tilde = add("/Users/me", None, 100 * GIB, true);
        let files = add("/Users/me", Some(tilde), MIB, false);
        let library = add("/Users/me/Library", Some(tilde), 20 * GIB, true);
        let support = add(
            "/Users/me/Library/Application Support",
            Some(library),
            15 * GIB,
            true,
        );
        add(
            "/Users/me/Library/Application Support/Garmin",
            Some(support),
            12 * GIB,
            false,
        );
        add(
            "/Users/me/Library/Application Support/Small",
            Some(support),
            900 * MIB,
            false,
        );
        let npm = add("/Users/me/.npm", Some(tilde), 45 * GIB, false);
        add("/Users/me/.npm/_cacache", Some(npm), 44 * GIB, false);
        add("/Users/me/.npm/_npx", Some(npm), GIB, false);
        add("/opt/homebrew", None, 19 * GIB, false);
        let apps = add("/Applications", None, 50 * GIB, true);
        add("/Applications/Xcode.app", Some(apps), 4 * GIB, false);
        add("/Applications/Tiny.app", Some(apps), 2 * MIB, false);
        let tmp = add("/private/tmp", None, 11 * GIB, true);
        add("/usr/local", None, 200 * MIB, false);
        nodes[files].name = Some("~ (files)".to_string());
        nodes[tmp].name = Some("/private/tmp (yours)".to_string());
        let docker = DockerPlan {
            context: "desktop-linux".to_string(),
            host: "unix:///var/run/docker.sock".to_string(),
            usage: DOCKER_DF.to_string(),
        };
        let probes = Probes {
            container: apfs_list(DISKUTIL).ok_or_else(String::new),
            swap: swap_used(SWAP),
            images: mounted_images(HDIUTIL),
            snapshots: Ok(snapshot_names(SNAPSHOTS)),
            docker: Ok(docker),
        };
        let unopened = |path: PathBuf, tier: Tier| Unopened {
            path,
            tier,
            note: None,
        };
        let report = Report {
            probes,
            nodes,
            rows: catalog.rows,
            builds: [
                Tally {
                    count: 3,
                    bytes: 5 * GIB,
                },
                Tally::default(),
                Tally {
                    count: 1,
                    bytes: 2 * GIB,
                },
            ],
            old_logs: Tally {
                count: 2,
                bytes: 10 * KIB,
            },
            keys: Tally {
                count: 4,
                bytes: 3 * GIB,
            },
            kept_keys: vec![
                (home.join("moved/nft-agent"), 6 * GIB),
                (home.join("moved/small"), MIB),
            ],
            hits,
            older: vec![
                Older {
                    group: Group::Tool,
                    label: "~/.cursor/extensions/openai.chatgpt-*".to_string(),
                    how: "uninstall them in the editor".to_string(),
                    newest: "26.1215.61830".to_string(),
                    count: 5,
                    bytes: 5 * GIB + GIB / 2,
                    nodes: Vec::new(),
                },
                Older {
                    group: Group::Mclean,
                    label: "~/.pulumi/plugins/resource-aws-v*".to_string(),
                    how: "pulumi installs a version a program needs".to_string(),
                    newest: "7.10.0".to_string(),
                    count: 3,
                    bytes: 2 * GIB,
                    nodes: Vec::new(),
                },
            ],
            unopened: vec![
                unopened(home.join("Desktop"), Tier::Ask),
                unopened(home.join("Library/Mail"), Tier::Closed),
                unopened(home.join("Library/Containers"), Tier::Never),
            ],
            refused: vec![
                (PathBuf::from("/Library/Updates"), Refusal::Sip, 0),
                (
                    home.join("Library/Application Support/com.apple.x"),
                    Refusal::Vault,
                    0,
                ),
                (
                    home.join("Library/Caches/com.apple.Safari"),
                    Refusal::Privacy,
                    2,
                ),
            ],
            cloud: vec![home.join("Library/Mobile Documents/a")],
        };
        let lines = render(
            &report,
            &places(&home),
            Scope::Default,
            "Cursor",
            Duration::from_secs(3),
        );
        for line in &lines {
            assert!(line.chars().count() <= WIDTH, "too wide: {line:?}");
        }
        // A row sized only to be left out of another is no item, so no "(above)" mark either
        let items = freeable(&report, &home);
        assert!(items.iter().all(|item| item.group != Group::Sized));
        assert!(items.iter().all(|item| {
            !item
                .paths
                .iter()
                .any(|path| path.ends_with("lastKnownGood.json"))
        }));
        let size = |bytes: u64| format!("{:>11}", format_size(bytes));
        let part = |bytes: u64| format!("{:>24}", format_size(bytes));
        let nix = 15_433_740_288;
        let reserve = 10_000_003_072;
        let swap = swap_used(SWAP).unwrap();
        let expected = [
            // The disk
            format!(
                "Disk (APFS container disk3): {} in all, {} used, {} free",
                format_size(994_662_584_320),
                format_size(970_036_981_760),
                format_size(24_625_602_560)
            ),
            format!("{}  Data at /System/Volumes/Data", size(872_355_835_904)),
            format!("{}  Macintosh HD (System)", size(13_755_154_432)),
            format!(
                "{}  Devicescape at /Volumes/Devicescape, with a reserve of {}",
                size(reserve),
                format_size(reserve)
            ),
            // What mclean cleans
            "  build output: 3 node_modules (5.00 GiB), 0 .next (0 B), 1 target (2.00 GiB)".to_string(),
            "  files older than 30 days in logs/devnet, logs/testnet and logs/mainnet: 2 (10.00 KiB)"
                .to_string(),
            "  o1js prover keys in projects: 4 folders (3.00 GiB)".to_string(),
            // The home caches, largest first: pip's 50 MiB is too small to list
            format!(
                "  home caches, each skipped while a program uses it: {} in all",
                format_size(46 * GIB)
            ),
            format!("{}  ~/.npm/_cacache: npm's download cache", size(44 * GIB)),
            "             npm downloads packages again".to_string(),
            format!(
                "{}  ~/.pulumi/plugins/resource-aws-v*: 3 older version(s) (newest kept: 7.10.0)",
                size(2 * GIB)
            ),
            "             pulumi installs a version a program needs".to_string(),
            "  Run mclean -n (or mclean -n --fast) in a project folder to see the list. A folder in use stays.".to_string(),
            "  Docker, context desktop-linux (docker system df):".to_string(),
            "    Local Volumes   7         2         5.3GB     4.9GB (92%)".to_string(),
            // Could be freed by hand, largest first in each group, ties by text
            "Could be freed by hand (beyond what mclean removes):".to_string(),
            format!(
                "Safe to delete: rebuilt or downloaded again when needed: {} in all",
                format_size(6 * GIB + 500 * MIB)
            ),
            format!("{}  ~/.cargo/git: git dependencies Cargo downloaded", size(3 * GIB)),
            format!("{}  ~/.cargo/registry: crates Cargo downloaded", size(3 * GIB)),
            // Two rows of one kind make one item
            format!(
                "{}  ~/Library/Caches: app updates already downloaded (2)",
                size(500 * MIB)
            ),
            "             delete it with the app quit".to_string(),
            format!("{}  cursor-updater", part(300 * MIB)),
            format!("{}  com.x.ShipIt", part(200 * MIB)),
            format!(
                "Free with its tool's command: {} in all",
                format_size(nix + 5 * GIB + GIB / 2)
            ),
            format!("{}  /nix: the Nix store, a volume of its own", size(nix)),
            format!(
                "{}  ~/.cursor/extensions/openai.chatgpt-*: 5 older version(s) (newest kept: 26.1215.61830)",
                size(5 * GIB + GIB / 2)
            ),
            format!(
                "Your decision: data, VMs, versions you may still use: {} in all",
                format_size(swap + 25 * GIB + 60 * MIB + reserve + 5_300_000_000)
            ),
            format!("{}  swap: memory moved to disk", size(swap)),
            format!("{}  ~/Library/Application Support/Garmin: app data", size(12 * GIB)),
            format!(
                "{}  the Devicescape volume's reserve: space kept for it",
                size(reserve)
            ),
            format!(
                "{}  ~/moved/nft-agent: o1js prover keys kept outside a project",
                size(6 * GIB)
            ),
            "             delete them when no longer needed; o1js computes keys again when it compiles, which can"
                .to_string(),
            "             take minutes".to_string(),
            format!("{}  Docker volumes (mclean's prunes keep them)", size(5_300_000_000)),
            // pnpm runs from its store: a decision, not a command to run
            format!(
                "{}  ~/Library/pnpm/store: pnpm's store (shares blocks with node_modules: frees less than",
                size(4 * GIB)
            ),
            "             shown)".to_string(),
            "             a generation in it (v10/, v11/ ...) that holds links/ is pnpm's global virtual store,"
                .to_string(),
            "             which pnpm, its global packages or projects may run from. pnpm store prune deletes"
                .to_string(),
            "             files no project hard-links to and, since pnpm 10.27, what in links/ only a project"
                .to_string(),
            "             moved or deleted since its install used: a moved project then needs pnpm install"
                .to_string(),
            format!("{}  ~/.rustup/toolchains: Rust toolchains (3)", size(3 * GIB + 60 * MIB)),
            "             rustup toolchain uninstall <name>".to_string(),
            format!("{}  stable-aarch64-apple-darwin", part(2 * GIB)),
            format!("{}  nightly-aarch64-apple-darwin", part(GIB)),
            format!("{}  and 1 more", part(60 * MIB)),
            "None found: iPhone and iPad update images, macOS installers".to_string(),
            // Largest folders, with what is listed above marked
            "  In your home folder:".to_string(),
            format!("{}  ~/.npm", size(45 * GIB)),
            format!("{}  _cacache (above)", part(44 * GIB)),
            format!("{}  _npx", part(GIB)),
            format!("{}  ~/Library", size(20 * GIB)),
            format!("{}  Application Support", part(15 * GIB)),
            "  In ~/Library/Application Support, ~/Library/Caches and /Library/Application Support:"
                .to_string(),
            format!("{}  ~/Library/Application Support/Garmin (above)", size(12 * GIB)),
            "  Elsewhere:".to_string(),
            format!("{}  /Applications", size(50 * GIB)),
            format!("{}  /opt/homebrew", size(19 * GIB)),
            format!("{}  /private/tmp (yours)", size(11 * GIB)),
            "  Largest apps:".to_string(),
            format!("{}  /Applications/Xcode.app", size(4 * GIB)),
            format!("{}  /Applications/Tiny.app", size(2 * MIB)),
            // Not measured
            "  Skipped because macOS would ask (mclean info --all measures them):".to_string(),
            "    ~/Desktop".to_string(),
            "  Not opened (mclean info --all tries them):".to_string(),
            "    ~/Library: 1 more folder of Apple's and apps' data, such as Mail".to_string(),
            "  Could not be read:".to_string(),
            "    blocked by macOS: ~/Library/Application Support/com.apple.x".to_string(),
            "    managed by macOS (SIP): /Library/Updates".to_string(),
            "    needs Full Disk Access: ~/Library/Caches/com.apple.Safari (2 folders in it)"
                .to_string(),
            "  Other apps' data and personal data, never opened:".to_string(),
            "    ~/Library: Containers".to_string(),
            "  Cloud-only folders, which use no space: 1 (such as ~/Library/Mobile Documents/a)"
                .to_string(),
            "Done in 3 s.".to_string(),
        ];
        // In this order, each a line of its own
        let mut from = 0;
        for line in &expected {
            let at = lines[from..].iter().position(|shown| shown == line);
            let at = at.unwrap_or_else(|| panic!("missing or out of order: {line:?}\n{lines:#?}"));
            from += at + 1;
        }
        // Small items are not listed: pip's 50 MiB, the 900 MiB folder, /usr/local and 1 MiB of keys
        for hidden in [
            "pip",
            "Small",
            "/usr/local",
            "~ (files)",
            "Homebrew",
            "moved/small",
        ] {
            assert!(
                !lines.iter().any(|line| line.contains(hidden)),
                "{hidden} is shown"
            );
        }
        let text = flat(&lines);
        let sentences = [
            "Swap in use: 41.39 GiB (a restart or quitting memory-heavy apps frees it)",
            "Disk image attached: ~/Downloads/Grok_Bot_1.11.1.dmg, mounted at /Volumes/Grok Bot Installer: eject it; delete the image file if done",
            "Local snapshots of /: 1. They keep deleted files' space until thinned; mclean thins them after a cleanup of 1 GiB or more, or run tmutil thinlocalsnapshots / 99999999999 4 (may delete all of them)",
            "Full Disk Access: System Settings > Privacy & Security > Full Disk Access > Cursor, then restart Cursor.",
            "Measured 180.20 GiB of the 812.44 GiB used on the Data volume;",
        ];
        for sentence in sentences {
            assert!(text.contains(sentence), "missing: {sentence}");
        }
    }

    #[test]
    fn a_catch_all_lists_only_what_no_other_row_holds() {
        let home = PathBuf::from("/Users/me");
        let catalog = Catalog::new(&home, 501, None, None);
        let node = |path: &str, parent: Option<usize>, bytes: u64, file: bool| Node {
            hit: row_of(&catalog, path, file),
            bytes,
            ..Node::new(PathBuf::from(path), parent)
        };
        let cursor = "/Users/me/Library/Application Support/Cursor";
        let releases = "/Users/me/.local/share/solana/install/releases";
        let mut nodes = vec![
            node("/Users/me/Library/Application Support", None, 0, false),
            node(cursor, Some(0), 6 * GIB, false),
            node(&format!("{cursor}/Cache"), Some(1), GIB, false),
            node(&format!("{cursor}/User"), Some(1), 4 * GIB, false),
            node(
                &format!("{cursor}/User/globalStorage"),
                Some(3),
                3 * GIB,
                false,
            ),
            node(
                &format!("{cursor}/User/globalStorage/state.vscdb"),
                Some(4),
                2 * GIB,
                true,
            ),
            node(
                "/Users/me/Library/Application Support/Small",
                Some(0),
                900 * MIB,
                false,
            ),
            node("/private/tmp", None, 0, false),
            node("/private/tmp/claude-501", Some(7), 8 * GIB, false),
            node("/private/tmp/sdk-target", Some(7), 2 * GIB, false),
            node("/private/tmp/empty", Some(7), 0, false),
            node("/Users/me/.opam/default", None, 5 * GIB, false),
            node("/Users/me/.opam/4.14", None, 3 * GIB, false),
            node(&format!("{releases}/2.1.0"), None, GIB, false),
            node(&format!("{releases}/1.18.0"), None, GIB, false),
        ];
        // No .opam-switch folder was seen in ~/.opam/default
        nodes[11].confirmed = false;
        let active = PathBuf::from(format!("{releases}/2.1.0/solana-release"));
        let walk = Walk {
            nodes,
            active: Some(active),
            ..Walk::default()
        };
        let found: Vec<(String, u64)> = hits(&walk, &catalog, &mut [])
            .iter()
            .map(|hit| (hit.path.display().to_string(), hit.bytes))
            .collect();
        let expected = [
            (cursor.to_string(), 3 * GIB),
            (format!("{cursor}/Cache"), GIB),
            (format!("{cursor}/User/globalStorage/state.vscdb"), 2 * GIB),
            ("/private/tmp/claude-501".to_string(), 8 * GIB),
            ("/private/tmp/sdk-target".to_string(), 2 * GIB),
            ("/Users/me/.opam/4.14".to_string(), 3 * GIB),
            (format!("{releases}/1.18.0"), GIB),
        ];
        assert_eq!(found, expected);
    }

    #[test]
    fn what_mclean_cleans_is_left_out_of_the_rows_around_it() {
        let home = PathBuf::from("/Users/me");
        let catalog = Catalog::new(&home, 501, None, None);
        let node = |path: &str, parent: Option<usize>, bytes: u64| Node {
            hit: row_of(&catalog, path, false),
            bytes,
            ..Node::new(PathBuf::from(path), parent)
        };
        let registry = "/Users/me/.cargo/registry";
        let brew = "/Users/me/Library/Caches/Homebrew";
        let store = "/Users/me/Library/pnpm/store";
        let nodes = vec![
            node(registry, None, 10 * GIB),
            node(&format!("{registry}/src"), Some(0), 7 * GIB),
            node(&format!("{registry}/cache"), Some(0), 2 * GIB),
            node(brew, None, 7 * GIB),
            node(&format!("{brew}/api"), Some(3), GIB),
            node(&format!("{brew}/bootsnap"), Some(3), GIB),
            node(&format!("{brew}/downloads"), Some(3), 3 * GIB),
            node(&format!("{brew}/Backup"), Some(3), GIB),
            node(store, None, 8 * GIB),
            node(&format!("{store}/v10"), Some(8), 3 * GIB),
            node(&format!("{store}/v11"), Some(8), 5 * GIB),
            // What interrupted runs left: in a cache's parent, in a cache, among an editor's
            // versions
            node("/Users/me/.npm", None, 4 * GIB),
            node("/Users/me/.npm/_npx", Some(11), 2 * GIB),
            node("/Users/me/.npm/_npx/.mclean-removing-77-1", Some(12), GIB),
            node("/Users/me/.npm/.mclean-removing-77-0", Some(11), GIB),
            node(
                "/Users/me/.cursor/extensions/.mclean-removing-5-0",
                None,
                GIB,
            ),
        ];
        let walk = Walk {
            nodes,
            ..Walk::default()
        };
        let mut older = older_versions(&walk.nodes, &catalog, &home);
        let found: Vec<(String, Group, u64)> = hits(&walk, &catalog, &mut older)
            .iter()
            .map(|hit| {
                let group = catalog.rows[hit.row].group;
                (hit.path.display().to_string(), group, hit.bytes)
            })
            .collect();
        let expected = [
            // Cargo's downloads stay; what it unpacked goes
            (registry.to_string(), Group::Safe, 3 * GIB),
            (format!("{registry}/src"), Group::Mclean, 7 * GIB),
            // Homebrew's downloads go; its API data, Ruby's compile cache and Backup stay, unlisted
            (format!("{brew}/downloads"), Group::Mclean, 3 * GIB),
            // The older generation is listed on its own
            (store.to_string(), Group::Decision, 5 * GIB),
            ("/Users/me/.npm/_npx".to_string(), Group::Mclean, GIB),
            (
                "/Users/me/.npm/_npx/.mclean-removing-77-1".to_string(),
                Group::Mclean,
                GIB,
            ),
            (
                "/Users/me/.npm/.mclean-removing-77-0".to_string(),
                Group::Mclean,
                GIB,
            ),
            (
                "/Users/me/.cursor/extensions/.mclean-removing-5-0".to_string(),
                Group::Mclean,
                GIB,
            ),
        ];
        assert_eq!(found, expected);
        let left = row_of(&catalog, "/Users/me/.npm/.mclean-removing-77-0", false).unwrap();
        assert_eq!(catalog.rows[left].what, LEFTOVER.what);
        assert_eq!(catalog.rows[left].how, "the next mclean run deletes it");
        let older: Vec<_> = older
            .iter()
            .map(|older| (older.group, older.label.as_str(), older.count, older.bytes))
            .collect();
        assert_eq!(
            older,
            [(Group::Mclean, "~/Library/pnpm/store/v*", 1, 3 * GIB)]
        );
    }

    #[test]
    fn each_home_cache_mclean_cleans_has_its_rows() {
        let home = PathBuf::from("/Users/me");
        let catalog = Catalog::new(&home, 501, None, None);
        let rows_at = |path: String| -> Vec<&Row> {
            let path = home.join(path);
            catalog.rows.iter().filter(|row| row.path == path).collect()
        };
        for cache in CACHES {
            let path = cache.path.to_string();
            let (rows, group, rule) = match cache.shape {
                Shape::Whole | Shape::AllBut(_) | Shape::Unused => {
                    (rows_at(path), Group::Mclean, Rule::Plain)
                }
                // One row for the folders it names, one for the files
                Shape::Only(patterns) => {
                    let rows = rows_at(format!("{path}/{{{}}}", patterns.join(",")));
                    let rules: Vec<(Group, Rule)> =
                        rows.iter().map(|row| (row.group, row.rule)).collect();
                    assert_eq!(
                        rules,
                        [(Group::Mclean, Rule::Plain), (Group::Mclean, Rule::File)],
                        "{}",
                        cache.path
                    );
                    continue;
                }
                Shape::Plugins => (
                    rows_at(format!("{path}/*")),
                    Group::Sized,
                    Rule::Versions(Scheme::Plugin),
                ),
                Shape::Generations => (
                    rows_at(format!("{path}/v*")),
                    Group::Sized,
                    Rule::Versions(Scheme::Generation),
                ),
                Shape::Obsolete(..) => (
                    rows_at(format!("{path}/*")),
                    Group::Sized,
                    Rule::Versions(Scheme::Extension),
                ),
                // A part goes: the row lists the whole, and says what mclean does
                Shape::OldFiles | Shape::Command(..) => {
                    let rows = rows_at(path);
                    assert_eq!(rows.len(), 1, "{}", cache.path);
                    assert!(rows[0].how.contains("mclean"), "{}", cache.path);
                    continue;
                }
            };
            assert_eq!(rows.len(), 1, "{}", cache.path);
            assert_eq!(
                (rows[0].group, rows[0].rule),
                (group, rule),
                "{}",
                cache.path
            );
            if let Shape::AllBut(kept) = cache.shape {
                for name in kept {
                    let rows = rows_at(format!("{}/{name}", cache.path));
                    assert_eq!(rows.len(), 1, "{}/{name}", cache.path);
                    assert_eq!(rows[0].group, Group::Sized, "{}/{name}", cache.path);
                }
            }
        }
        // Each folder where caches' folders are set aside has a row for what a run left there
        for folder in aside_folders() {
            let rows = rows_at(format!("{folder}/{ASIDE}*"));
            assert_eq!(rows.len(), 1, "{folder}");
            assert_eq!(
                (rows[0].group, rows[0].what),
                (Group::Mclean, LEFTOVER.what)
            );
        }
        // And every row mclean's own is a cache's, or one of those: no row says mclean cleans what
        // it does not
        let cached: HashSet<PathBuf> = CACHES.iter().map(|cache| home.join(cache.path)).collect();
        let asides: HashSet<PathBuf> = aside_folders()
            .iter()
            .map(|folder| home.join(folder).join(format!("{ASIDE}*")))
            .collect();
        for row in &catalog.rows {
            if row.group == Group::Mclean {
                let known = cached.contains(&fixed_part(&row.path)) || asides.contains(&row.path);
                assert!(known, "{}", row.path.display());
            }
        }
        // No two rows share a path, but a folder's and a file's
        let mut paths: Vec<(&PathBuf, bool)> = catalog
            .rows
            .iter()
            .map(|row| (&row.path, row.rule == Rule::File))
            .collect();
        let count = paths.len();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), count);
    }

    #[test]
    fn info_runs_only_read_only_commands() {
        let (root, home) = tree("info-commands");
        fill(&home, &["proj/f"]);
        let calls = Mutex::new(Vec::new());
        let answers = commands(None);
        let probe = |program: &str, args: &[&str]| {
            lock(&calls).push(format!("{program} {}", args.join(" ")));
            answers(program, args)
        };
        let io = Io {
            probe: &probe,
            list: &list_dir,
        };
        let report = report(&places(&home), Scope::Default, &io);
        assert!(report.probes.docker.is_ok());
        let calls = sorted(calls.into_inner().unwrap());
        let expected = [
            "/usr/bin/defaults read com.apple.screencapture location",
            "/usr/bin/hdiutil info",
            "/usr/sbin/diskutil apfs list",
            "/usr/sbin/sysctl -n vm.swapusage",
            "docker --context desktop-linux system df",
            "docker context inspect --format {{.Name}} {{.Endpoints.docker.Host}}",
            "tmutil listlocalsnapshots /",
        ];
        assert_eq!(calls, expected);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cloud_placeholders_are_not_entered() {
        assert!(is_dataless(SF_DATALESS));
        assert!(is_dataless(SF_DATALESS | UF_DATAVAULT));
        assert!(!is_dataless(UF_DATAVAULT | SF_RESTRICTED));
        assert!(is_cloud_error(&io::Error::from_raw_os_error(11)));
        assert!(!is_cloud_error(&io::Error::from_raw_os_error(1)));
        let rules = Rules {
            catalog: Catalog::new(Path::new("/Users/me"), 501, None, None),
            protected: HashSet::new(),
            caches: HashSet::new(),
            work: HashMap::new(),
            home: None,
            scope: Scope::Default,
            holding_cwd: HashSet::new(),
            terminal: false,
            cutoff: cutoff(),
            solana: PathBuf::new(),
        };
        let item = Item {
            path: PathBuf::from("/Users/me/Library/Mobile Documents/x"),
            comps: 6,
            node: 0,
            root: 0,
            depth: 0,
            dev: 1,
            flags: SF_DATALESS,
            build: None,
            git: false,
            logs: false,
            untouched: true,
            rust_only: false,
            builds: Builds::Here,
            in_project: false,
            home: false,
            marker: None,
        };
        // A folder that is cloud-only counts nothing and is named once
        let cloud_only = examine(&item, Err(io::Error::from_raw_os_error(11)), &rules);
        assert_eq!(cloud_only.cloud, std::slice::from_ref(&item.path));
        assert!(cloud_only.refused.is_none() && cloud_only.children.is_empty());
        // One gone since its parent was listed is nothing at all
        let vanished = examine(&item, Err(io::Error::from_raw_os_error(2)), &rules);
        assert!(vanished.cloud.is_empty() && vanished.refused.is_none());
        let eperm = io::Error::from_raw_os_error(1);
        assert_eq!(refusal(&eperm, UF_DATAVAULT), Refusal::Vault);
        assert_eq!(refusal(&eperm, SF_RESTRICTED), Refusal::Sip);
        assert_eq!(refusal(&eperm, 0), Refusal::Privacy);
        let eacces = io::Error::from_raw_os_error(13);
        assert_eq!(refusal(&eacces, UF_DATAVAULT), Refusal::Permissions);
        let eio = refusal(&io::Error::from_raw_os_error(5), 0);
        assert!(matches!(eio, Refusal::Other(_)));
    }

    #[test]
    fn long_lines_wrap_at_100_columns() {
        let lines = wrap_at(&format!("  {}", "word ".repeat(60)), 2, 4);
        assert!(lines.len() > 2);
        assert!(lines.iter().all(|line| line.chars().count() <= WIDTH));
        assert!(lines[0].starts_with("  word") && !lines[0].starts_with("   "));
        assert!(lines[1].starts_with("    word") && !lines[1].starts_with("     "));
        let long = "x".repeat(120);
        assert_eq!(wrap(&format!("a {long} b"), 0), ["a", long.as_str(), "b"]);
        let lines = sized(5 * GIB, &"y ".repeat(60));
        assert!(lines[0].starts_with("   5.00 GiB  y y"));
        assert!(lines[1].starts_with("             y"));
        assert!(!lines[1].starts_with("              "));
    }

    #[test]
    fn what_mclean_cleans_inside_a_row_counts_once() {
        let (root, home) = tree("info-cleaned-once");
        let temp = root.join("T");
        put(&temp.join("proj/Cargo.toml"), 10, SystemTime::now());
        put(
            &temp.join("proj/target/debug/big"),
            101 << 20,
            SystemTime::now(),
        );
        put(
            &temp.join("proj/logs/devnet/old.log"),
            3 << 20,
            cutoff() - DAY,
        );
        put(&temp.join("other/x"), 5 << 20, SystemTime::now());
        fill(&home, &["proj/f"]);
        let mut places = places(&home);
        places.temp = Some(temp.clone());
        let run = measure(&places, Scope::Default, None);
        let target = &run.report.builds[Kind::Target as usize];
        let logs = &run.report.old_logs;
        assert_eq!((target.count, logs.count), (1, 1));
        assert!(target.bytes >= 101 << 20 && logs.bytes >= 3 << 20);
        // T's row keeps what mclean leaves there
        let hit = run.report.hits.iter().find(|hit| hit.path == temp).unwrap();
        let whole = bytes_of(&run.report, &temp).unwrap();
        assert_eq!(hit.bytes, whole - target.bytes - logs.bytes);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn build_output_in_an_older_version_comes_off_it() {
        let home = PathBuf::from("/Users/me");
        let catalog = Catalog::new(&home, 501, None, None);
        let node = |path: &str, parent: Option<usize>, bytes: u64| Node {
            hit: row_of(&catalog, path, false),
            bytes,
            ..Node::new(PathBuf::from(path), parent)
        };
        let cellar = "/opt/homebrew/Cellar/node";
        let nodes = vec![
            node(cellar, None, 3 * GIB),
            node(&format!("{cellar}/24.1.0"), Some(0), GIB),
            node(&format!("{cellar}/25.0.0"), Some(0), 2 * GIB),
            // npm's dependencies in the older version, beside npm's package.json
            node(
                &format!("{cellar}/24.1.0/lib/node_modules/npm/node_modules"),
                Some(1),
                0,
            ),
        ];
        let walk = Walk {
            nodes,
            builds: vec![(Kind::NodeModules, 100 * MIB, 3)],
            ..Walk::default()
        };
        let mut older = older_versions(&walk.nodes, &catalog, &home);
        assert_eq!(older.len(), 1);
        assert_eq!(older[0].bytes, GIB);
        hits(&walk, &catalog, &mut older);
        assert_eq!(older[0].bytes, GIB - 100 * MIB);
    }

    #[test]
    fn a_home_folder_inside_a_measured_folder_keeps_its_rules() {
        let (root, home) = tree("info-home-inside");
        fill(
            &home,
            &[
                "package.json",
                "proj/package.json",
                "proj/node_modules/f",
                ".config/tool/package.json",
                ".config/tool/node_modules/f",
                ".config/x/logs/devnet/f",
                "Library/pnpm/global/5/package.json",
                "Library/pnpm/global/5/node_modules/f",
                ".next/f",
            ],
        );
        put(&home.join(".config/x/logs/devnet/old"), 10, cutoff() - DAY);
        put(&home.join("notes.txt"), 20_000, SystemTime::now());
        fs::hard_link(home.join("package.json"), home.join("linked.json")).unwrap();
        // As /Users/Shared, /private/tmp or T can hold HOME
        let mut places = places(&home);
        places.system = vec![(root.clone(), Take::Whole)];
        let run = measure(&places, Scope::Default, None);
        let counts: Vec<u32> = run.report.builds.iter().map(|tally| tally.count).collect();
        assert_eq!(counts, [1, 0, 0]);
        assert_eq!(run.report.old_logs.count, 0);
        // As mclean's scan plans it, from there or from the home folder
        for start in [&root, &home] {
            let plan = plan_cleanup(start, cutoff(), Modules::Remove, Avoid::new(Some(&home)));
            let found: Vec<&Path> = plan.dirs.iter().map(|dir| dir.path.as_path()).collect();
            assert_eq!(found, [home.join("proj/node_modules")]);
        }
        // The home folder's own files count once, in the folder that holds it or is it
        let measured = |report: &Report| -> u64 {
            report
                .nodes
                .iter()
                .filter(|node| node.parent.is_none())
                .map(|node| node.bytes)
                .sum()
        };
        let files = |report: &Report| {
            let files = report.nodes.iter().find(|node| node.name.is_some());
            files.map(|node| node.bytes)
        };
        // du counts the second link too
        let link = own(&home.join("linked.json"));
        let own_files = own(&home.join("notes.txt")) + own(&home.join("package.json"));
        assert_eq!(measured(&run.report), du(&root) - link);
        assert_eq!(files(&run.report), Some(own_files));
        places.system = vec![(home.clone(), Take::Whole)];
        let run = measure(&places, Scope::Default, None);
        assert_eq!(measured(&run.report), du(&home) - link);
        assert_eq!(files(&run.report), Some(own_files));
        // HOME as a place measured by its entries (HOME=/tmp, which is /private/tmp): as the home
        // folder alone
        places.system = Vec::new();
        let alone = measured(&measure(&places, Scope::Default, None).report);
        for take in [Take::Owned, Take::Entries] {
            places.system = vec![(home.clone(), take)];
            let run = measure(&places, Scope::Default, None);
            assert_eq!(measured(&run.report), alone);
            assert_eq!(files(&run.report), Some(own_files));
        }
        // HOME=/Library/Application Support: Apple's TCC folder in it stays unopened, with --all
        // too
        let tcc = home.join("com.apple.TCC");
        fill(&tcc, &["TCC.db"]);
        places.system = vec![(home.clone(), Take::Entries)];
        for scope in [Scope::Default, Scope::All] {
            let run = measure(&places, scope, None);
            assert!(!run.listed.iter().any(|path| path.starts_with(&tcc)));
            let unopened = run.report.unopened.iter().find(|place| place.path == tcc);
            assert!(unopened.is_some_and(|place| place.tier == Tier::Never));
            assert_eq!(measured(&run.report), alone);
        }
        fs::remove_dir_all(&tcc).unwrap();
        // Below a folder the walk cannot list, in a measured folder: the home folder's own files
        // still count, once
        let team = root.join("team");
        let deep = team.join("me");
        fill(&deep, &["top.txt", "proj/f"]);
        places.home = deep.clone();
        places.system = vec![(root.clone(), Take::Whole)];
        chmod(&team, 0o311);
        let run = measure(&places, Scope::Default, None);
        chmod(&team, 0o755);
        assert_eq!(files(&run.report), Some(own(&deep.join("top.txt"))));
        fs::remove_dir_all(root).unwrap();
    }
}
