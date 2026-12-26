// Home caches: what programs download or build into the home folder and fetch or build again when
// they need it. Both modes remove them, each left alone while a program uses it: ps tells which
// programs run, before the preview and again right before the removals. Right after that second ps
// every check is made and every folder that goes is renamed aside, which takes moments; only then
// are they deleted, which can take minutes. A program started meanwhile finds no cache, never half
// of one, and only what the preview listed is deleted.

use super::*;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Component;
use std::sync::atomic::{AtomicU32, Ordering};

// Run by bare name, as docker, tmutil and df are: each process's pid, its parent's and its arguments
const PS_ARGS: [&str; 3] = ["-axww", "-o", "pid=,ppid=,args="];
// A folder being deleted is renamed to this, mclean's pid and a count, in the folder it was in
pub(crate) const ASIDE: &str = ".mclean-removing-";
// npm commands that run a package's script: npm only waits for it
const SCRIPTS: [&str; 10] = [
    "run",
    "run-script",
    "rum",
    "urn",
    "start",
    "test",
    "tst",
    "t",
    "stop",
    "restart",
];
// Programs that run a script: such a process counts as the script, by its name
const INTERPRETERS: [&str; 11] = [
    "node", "nodejs", "bun", "deno", "sh", "bash", "zsh", "dash", "ksh", "ruby", "perl",
];
// The extensions a script's name loses: npm-cli.js runs as npm-cli
const SCRIPT_EXTENSIONS: [&str; 6] = [".js", ".cjs", ".mjs", ".sh", ".rb", ".py"];
// npm commands that fetch a package into npx's folder and run it, as npx does, with the
// abbreviations npm takes for them
const EXECS: [&str; 13] = [
    "exec", "exe", "x", "init", "ini", "create", "creat", "crea", "cre", "cr", "innit", "inni",
    "inn",
];
// Programs that run containers: one that names the home folder, or a folder above it, may mount it
// (docker run -v ~:/root, or -v /Users:/Users with -e HOME), and the container's programs can use
// any cache in it out of ps's sight. Lima's lima, nerdctl.lima, docker.lima and podman.lima run
// limactl shell; container is Apple's.
const CONTAINERS: [&str; 8] = [
    "docker",
    "podman",
    "nerdctl*",
    "cross",
    "limactl shell",
    "colima",
    "container",
    "finch",
];
// The files of a Pulumi plugin's version, beside its folder: they go and stay with it
const PLUGIN_FILES: [&str; 3] = [".lock", ".lastused", ".partial"];
// cross runs Cargo in a container that mounts the Cargo home
const CARGO: &[&str] = &[
    "cargo",
    "cargo-*",
    "rustc",
    "rustdoc",
    "clippy-driver",
    "cross",
];

// A cache below the home folder: what it holds, how it comes back, what of it goes and who uses it
pub(crate) struct Cache {
    pub(crate) path: &'static str,
    pub(crate) what: &'static str,
    pub(crate) back: &'static str,
    pub(crate) shape: Shape,
    // A process running one of these uses it ("cargo-*": any name that starts so)
    programs: &'static [&'static str],
    // So does one with this text in its arguments
    marks: &'static [&'static str],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Shape {
    // The folder, whole
    Whole,
    // Its entries but these
    AllBut(&'static [&'static str]),
    // Only its entries whose names match these patterns, where '*' stands for any run of characters
    Only(&'static [&'static str]),
    // Each entry no process runs from: npx's package folders
    Unused,
    // All but the newest version of each plugin, <kind>-<name>-v<version>, with the plugin's .lock,
    // .lastused and .partial files
    Plugins,
    // All but the newest store generation v<N>, never one holding links: pnpm's global virtual
    // store, which installs link into
    Generations,
    // Regular files last modified more than LOG_MAX_AGE_DAYS ago, at any depth; folders stay
    OldFiles,
    // The extension folders the editor lists in .obsolete, which it deletes as it starts: only
    // while it is not running. The editor's name, and the part of the path of its processes'
    // executables that tells them.
    Obsolete(&'static str, &'static str),
    // The tool's own command, when the tool is on PATH; "{}" stands for the cache's path
    Command(&'static str, &'static [&'static str]),
}

// In the order the preview lists them. mclean info lists each among what mclean cleans.
pub(crate) const CACHES: &[Cache] = &[
    Cache {
        path: ".npm/_cacache",
        what: "npm's download cache",
        back: "npm downloads packages again",
        shape: Shape::Whole,
        programs: &["npm", "npx"],
        marks: &[],
    },
    Cache {
        path: ".npm/_npx",
        what: "packages npx downloaded",
        back: "npx downloads a package again",
        shape: Shape::Unused,
        programs: &["npx"],
        marks: &[],
    },
    // rust-analyzer is no user: it keeps the sources it loaded in memory, and its next check, like
    // any cargo command, unpacks them again
    Cache {
        path: ".cargo/registry/src",
        what: "crates Cargo unpacked",
        back: "the next cargo command unpacks them again from its downloads, offline; until then an editor cannot open a dependency's file",
        shape: Shape::Whole,
        programs: CARGO,
        marks: &[],
    },
    Cache {
        path: ".cargo/git/checkouts",
        what: "git dependencies Cargo checked out",
        back: "the next cargo command checks them out again from its clones, offline; until then an editor cannot open a dependency's file",
        shape: Shape::Whole,
        programs: CARGO,
        marks: &[],
    },
    Cache {
        path: ".move",
        what: "Sui Move's git dependencies",
        back: "sui move build fetches them again",
        shape: Shape::AllBut(&[]),
        programs: &["sui", "move-analyzer"],
        marks: &[],
    },
    Cache {
        path: "Library/Caches/Homebrew",
        what: "Homebrew's downloads",
        back: "brew downloads a bottle again to install it",
        // What brew cleanup treats as its cache: downloads, casks' downloads, formula sources,
        // <name>--<version> entries, portable Ruby's archives and the package managers' caches of
        // source builds. The rest stays: the API's data, Ruby's compile cache, Backup (the files
        // brew link moved aside, kept nowhere else) and whatever a later Homebrew adds.
        shape: Shape::Only(&[
            "downloads",
            "Cask",
            "api-source",
            "*--*",
            "portable-ruby-*",
            "*_cache",
            "glide_home",
        ]),
        programs: &["brew"],
        marks: &[],
    },
    Cache {
        path: ".sp1/circuits",
        what: "SP1's Groth16 and PLONK circuits",
        back: "the SP1 SDK downloads them again for such a proof",
        shape: Shape::Whole,
        programs: &[],
        // A program using the SP1 SDK can have any name: one that mentions SP1 may be one
        marks: &["sp1", "SP1"],
    },
    // Where o1js caches unless a program names a folder; those in projects are the scan's
    Cache {
        path: "Library/Caches/o1js",
        what: "o1js's prover keys",
        back: "o1js computes them again at the next compile, which can take minutes",
        shape: Shape::Whole,
        // zkapp-cli's names
        programs: &["zk", "zkapp", "zkapp-cli"],
        // A program using o1js can have any name, as with SP1
        marks: &["o1js"],
    },
    Cache {
        path: ".pulumi/plugins",
        what: "Pulumi's plugins",
        back: "pulumi installs a version a program needs",
        shape: Shape::Plugins,
        programs: &["pulumi"],
        marks: &[],
    },
    Cache {
        path: "go/pkg/mod",
        what: "Go modules",
        back: "go downloads them again",
        shape: Shape::Whole,
        programs: &["go", "gopls"],
        marks: &[],
    },
    Cache {
        path: "Library/Caches/go-build",
        what: "Go's build cache",
        back: "go builds what it needs again",
        shape: Shape::Whole,
        programs: &["go"],
        marks: &[],
    },
    Cache {
        path: "Library/pnpm/store",
        what: "pnpm's older store generations",
        back: "an older pnpm that a project pins (packageManager) downloads into its generation again when it installs",
        shape: Shape::Generations,
        // Corepack runs pnpm in its own process (corepack pnpm install)
        programs: &["pnpm", "pnpx", "pn", "pnx", "corepack"],
        marks: &[],
    },
    Cache {
        path: "Library/Caches/lima",
        what: "Lima's downloads",
        back: "limactl downloads an image again to create a VM; VMs keep their own disks",
        shape: Shape::Whole,
        programs: &["limactl", "limactl shell"],
        marks: &[],
    },
    Cache {
        path: ".gradle/caches",
        what: "Gradle's caches",
        back: "Gradle downloads and builds them again",
        shape: Shape::Whole,
        programs: &["gradle", "gradlew"],
        // Its daemon is java running a class of Gradle's
        marks: &["org.gradle."],
    },
    Cache {
        path: "Library/Caches/pip",
        what: "pip's cache",
        back: "pip downloads again",
        shape: Shape::Whole,
        programs: &["pip*"],
        marks: &[],
    },
    Cache {
        path: "Library/Caches/node-gyp",
        what: "Node headers for native modules",
        back: "node-gyp downloads them again",
        shape: Shape::Whole,
        programs: &["node-gyp"],
        marks: &[],
    },
    Cache {
        path: ".cache/node/corepack",
        what: "the package managers Corepack downloaded",
        back: "Corepack downloads the version a project asks for again",
        // Its record of the default versions: without it Corepack would take the latest
        shape: Shape::AllBut(&["lastKnownGood.json"]),
        // Corepack runs pnpm and Yarn in its own process, under the names of its shims, and npm too
        // when it manages npm; npm then shows only its own title, so any npm or npx counts
        programs: &[
            "corepack", "pnpm", "pnpx", "yarn", "yarnpkg", "npm*", "npx*",
        ],
        marks: &[],
    },
    Cache {
        path: "Library/Logs",
        what: "logs and crash reports",
        back: "",
        shape: Shape::OldFiles,
        programs: &[],
        marks: &[],
    },
    Cache {
        path: ".cache/uv",
        what: "uv's cache",
        back: "",
        shape: Shape::Command("uv", &["cache", "prune", "--cache-dir", "{}"]),
        programs: &["uv", "uvx"],
        marks: &[],
    },
    Cache {
        path: ".cursor/extensions",
        what: "Cursor's extensions",
        back: "",
        shape: Shape::Obsolete("Cursor", "Cursor.app/Contents/"),
        programs: &[],
        marks: &[],
    },
    Cache {
        path: ".vscode/extensions",
        what: "VS Code's extensions",
        back: "",
        shape: Shape::Obsolete("VS Code", "Visual Studio Code.app/Contents/"),
        programs: &[],
        marks: &[],
    },
    Cache {
        path: ".vscode-insiders/extensions",
        what: "VS Code Insiders' extensions",
        back: "",
        shape: Shape::Obsolete(
            "VS Code Insiders",
            "Visual Studio Code - Insiders.app/Contents/",
        ),
        programs: &[],
        marks: &[],
    },
    Cache {
        path: ".windsurf/extensions",
        what: "Windsurf's extensions",
        back: "",
        shape: Shape::Obsolete("Windsurf", "Windsurf.app/Contents/"),
        programs: &[],
        marks: &[],
    },
];

// What an interrupted run left: a folder renamed aside and not yet deleted
pub(crate) static LEFTOVER: Cache = Cache {
    path: "",
    what: "left by an mclean run that did not finish",
    back: "",
    shape: Shape::Whole,
    programs: &[],
    marks: &[],
};

// Counts the folders this run renames aside
static ASIDE_COUNT: AtomicU32 = AtomicU32::new(0);

// Runs right before move_aside renames a folder: a test swaps the folder there
#[cfg(test)]
type Hook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    static BEFORE_RENAME: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

// ----- Processes -----

// What ps prints. Without a UTF-8 locale, as in cron, it writes a path such as ~/Проект in escapes
// that match no path.
pub(crate) fn list_processes() -> Result<String, String> {
    let mut ps = Command::new("ps");
    ps.env("LC_ALL", "en_US.UTF-8");
    run_command(ps, "ps", &PS_ARGS, PROBE_LIMIT)
}

// A process as ps showed it
#[derive(Debug)]
pub(crate) struct Proc {
    pub(crate) pid: u32,
    ppid: u32,
    args: String,
    // args with the home folder's path written ~ when it has a space, which would split a path
    // below it into words: names are read from this
    text: String,
    // What it runs, as the programs lists name it: its executable's name, or the script's an
    // interpreter runs; "npm" only for an npm command that may use the cache
    pub(crate) program: String,
}

impl Proc {
    // Whether it names folder or a path in it, or runs a container that may mount it
    pub(crate) fn reaches(&self, folder: &Path) -> bool {
        names_path(&self.args, folder) || mounts(self, folder)
    }
}

// ps's output with each path written below HOME as given rewritten below the home folder's real
// path, which every check compares with: programs build their paths from HOME
fn unaliased<'a>(output: &'a str, alias: Option<&str>, home: &Path) -> Cow<'a, str> {
    match alias {
        Some(alias) => Cow::Owned(unalias(output, alias, &home.to_string_lossy())),
        None => Cow::Borrowed(output),
    }
}

// text with alias replaced by real where it is a whole path or starts one: after the start, a space,
// '=', ':', ',' or a quote, and before the end, a '/', a space, ':', ',' or a quote
fn unalias(text: &str, alias: &str, real: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut copied, mut from) = (0, 0);
    while let Some(at) = text[from..].find(alias).map(|at| from + at) {
        let end = at + alias.len();
        let starts = text[..at]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || "=:,'\"".contains(c));
        let ends = text[end..]
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || "/:,'\"".contains(c));
        if starts && ends {
            out.push_str(&text[copied..at]);
            out.push_str(real);
            copied = end;
            from = end;
        } else {
            // An absolute path starts with '/', a byte of its own
            from = at + 1;
        }
    }
    out.push_str(&text[copied..]);
    out
}

// The processes in ps's output, but mclean's own. A line that cannot be read is left out.
pub(crate) fn processes(output: &str, me: u32, home: &Path) -> Vec<Proc> {
    let mut procs: Vec<Proc> = output
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
            let rest = rest.trim_start();
            let (ppid, args) = rest.split_once(char::is_whitespace)?;
            let (pid, ppid) = (pid.parse().ok()?, ppid.parse().ok()?);
            let args = args.trim();
            (!args.is_empty()).then(|| Proc {
                pid,
                ppid,
                args: args.to_string(),
                text: String::new(),
                program: String::new(),
            })
        })
        .filter(|proc| proc.pid != me)
        .collect();
    let npx = home.join(".npm/_npx");
    let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
    for (index, proc) in procs.iter().enumerate() {
        children.entry(proc.ppid).or_default().push(index);
    }
    // Whether a process below pid runs from a folder of npx's: then npx has its package
    let runs_package = |pid: u32| {
        let mut seen = HashSet::new();
        let mut below = vec![pid];
        while let Some(pid) = below.pop() {
            if !seen.insert(pid) {
                continue;
            }
            for &child in children.get(&pid).into_iter().flatten() {
                if names_path(&procs[child].args, &npx) {
                    return true;
                }
                below.push(procs[child].pid);
            }
        }
        false
    };
    // A home folder whose path has a space would split the name of each program installed below
    // it: for the names its path is one word
    let home_text = home.to_string_lossy();
    let spaced = home_text.contains(char::is_whitespace);
    let texts: Vec<String> = procs
        .iter()
        .map(|proc| {
            if spaced {
                proc.args.replace(&*home_text, "~")
            } else {
                proc.args.clone()
            }
        })
        .collect();
    let programs: Vec<String> = procs
        .iter()
        .zip(&texts)
        .map(|(proc, text)| program(text, || runs_package(proc.pid)))
        .collect();
    for ((proc, text), program) in procs.iter_mut().zip(texts).zip(programs) {
        proc.text = text;
        proc.program = program;
    }
    procs
}

// The name a process runs as, and the word after it that is no option: npm's command
fn command(args: &str) -> (&str, Option<&str>) {
    let words: Vec<&str> = args.split_whitespace().collect();
    fn base(word: &str) -> &str {
        word.rsplit('/').next().unwrap_or(word)
    }
    let Some(&first) = words.first() else {
        return ("", None);
    };
    let executable = base(first);
    // macOS's framework builds of Python (Homebrew's, python.org's, Apple's, and venvs made from
    // them) run as Python.app's executable, Python
    let python = executable.starts_with("python") || executable == "Python";
    // The word naming what runs, and the index of the word after it
    let (word, next) = if python {
        match python_target(&words) {
            Some(target) => target,
            None => return (executable, None),
        }
    } else if INTERPRETERS.contains(&executable) {
        match words.iter().skip(1).position(|word| !word.starts_with('-')) {
            Some(script) => (words[script + 1], script + 2),
            None => (first, 1),
        }
    } else {
        (first, 1)
    };
    let mut name = base(word);
    if name.is_empty() {
        // sh -c 'X=/a/ make': no name after the last slash
        name = executable;
    }
    for extension in SCRIPT_EXTENSIONS {
        if let Some(stem) = name.strip_suffix(extension) {
            name = stem;
            break;
        }
    }
    let verb = words[next..]
        .iter()
        .find(|word| !word.starts_with('-'))
        .copied();
    (name, verb)
}

// What a Python command runs, past its options: the script, or the module -m names, glued to it
// (pre-commit's -mpip) or as the next word; with the index of the word after it. -X, -W and
// --check-hash-based-pycs take a value. -c runs a command and - reads stdin: no script.
fn python_target<'a>(words: &[&'a str]) -> Option<(&'a str, usize)> {
    let mut at = 1;
    while let Some(&word) = words.get(at) {
        at += 1;
        match word {
            "-" => return None,
            "--" => return words.get(at).map(|&script| (script, at + 1)),
            "--check-hash-based-pycs" => at += 1,
            _ if word.starts_with("--") => {}
            _ => {
                let Some(flags) = word.strip_prefix('-') else {
                    return Some((word, at));
                };
                for (index, flag) in flags.char_indices() {
                    let glued = &flags[index + flag.len_utf8()..];
                    match flag {
                        'c' => return None,
                        'm' if glued.is_empty() => {
                            return words.get(at).map(|&module| (module, at + 1));
                        }
                        'm' => return Some((glued, at)),
                        'W' | 'X' => {
                            if glued.is_empty() {
                                at += 1;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    None
}

// What a process counts as for the programs lists. npm that runs a script uses no cache; npx, or
// npm exec (or npm init, which runs a create-* package), uses its folders until the package it
// fetched runs (runs_package).
fn program(args: &str, runs_package: impl FnOnce() -> bool) -> String {
    let (name, verb) = command(args);
    let npx = |runs_package: bool| if runs_package { "npx package" } else { "npx" };
    match name {
        "npm" | "npm-cli" => match verb {
            Some(verb) if SCRIPTS.contains(&verb) => "npm script".to_string(),
            Some(verb) if EXECS.contains(&verb) => npx(runs_package()).to_string(),
            _ => "npm".to_string(),
        },
        "npx" | "npx-cli" => npx(runs_package()).to_string(),
        // Each running VM has one, which runs from its own disk; as it starts it reads the nerdctl
        // archive in Lima's downloads, which its arguments name, so they stay while it runs
        "limactl" if verb == Some("hostagent") => "limactl hostagent".to_string(),
        // Runs a command in a VM, which may run containers
        "limactl" if verb == Some("shell") => "limactl shell".to_string(),
        // Forwards file events into Colima's VM, naming the folders it mounts: it runs no container
        "colima" if verb == Some("daemon") => "colima daemon".to_string(),
        _ => name.to_string(),
    }
}

// Whether a name is one a programs list gives: exactly, or starting so for a pattern ending in '*'
fn program_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

// Whether args hold path, followed by a separator or nothing: a path inside it counts too
fn names_path(args: &str, path: &Path) -> bool {
    let path = path.to_string_lossy();
    if path.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(at) = args[from..].find(&*path) {
        let end = from + at + path.len();
        let next = args[end..].chars().next();
        if next.is_none_or(|c| !(c.is_alphanumeric() || "._-".contains(c))) {
            return true;
        }
        // The path starts with '/', a byte of its own
        from += at + 1;
    }
    false
}

// Whether args hold path as a whole: followed by nothing, whitespace, ':', ',', '=' or a quote, or by
// a '/' that is followed by one of those. A container that mounts it (docker run -v
// ~/.cargo:/cargo) reaches everything in it.
fn names_exactly(args: &str, path: &Path) -> bool {
    let path = path.to_string_lossy();
    if path.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(at) = args[from..].find(&*path) {
        let rest = &args[from + at + path.len()..];
        let rest = rest.strip_prefix('/').unwrap_or(rest);
        if rest
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || ":,='\"".contains(c))
        {
            return true;
        }
        from += at + 1;
    }
    false
}

// Whether args name a folder between home and path, exactly: then a container may run from path
// through it, out of ps's sight. Home itself does not count.
fn names_holder(args: &str, path: &Path, home: &Path) -> bool {
    let Ok(below) = path.strip_prefix(home) else {
        return false;
    };
    let parts: Vec<Component<'_>> = below.components().collect();
    let mut holder = home.to_path_buf();
    for part in &parts[..parts.len().saturating_sub(1)] {
        holder.push(part);
        if names_exactly(args, &holder) {
            return true;
        }
    }
    false
}

// Whether a process runs an executable whose path holds mark: before any option, so a shell
// command that only mentions the path does not count. A lone - between spaces is part of a
// folder's name ("Work - SSD"), never an option.
fn in_executable(args: &str, mark: &str) -> bool {
    args.find(mark).is_some_and(|at| {
        !args[..at]
            .split_whitespace()
            .any(|word| word.len() > 1 && word.starts_with('-'))
    })
}

// Whether the text of args up to the end of mark is a folder: the app's own Contents, which its
// executable runs from even when a word of the path before it reads as an option ("Work -SSD"),
// and which a command line naming it after an option never is
fn app_contents(args: &str, mark: &str) -> bool {
    args.find(mark).is_some_and(|at| {
        let contents = &args[..at + mark.len()];
        contents.starts_with('/') && Path::new(contents).is_dir()
    })
}

// Whether a process runs containers and names this folder or one above it, / aside: it may mount it
fn mounts(proc: &Proc, folder: &Path) -> bool {
    CONTAINERS
        .iter()
        .any(|pattern| program_matches(pattern, &proc.program))
        && folder
            .ancestors()
            .filter(|above| above.parent().is_some())
            .any(|above| names_exactly(&proc.args, above))
}

// The processes that use a cache as a whole: running one of its programs, with one of its marks in
// their arguments, or, for a cache removed whole, entry by entry or by its tool's command, naming
// its path or a folder holding it, or running containers with the home folder
fn whole_users<'a>(cache: &Cache, root: &Path, home: &Path, procs: &'a [Proc]) -> Vec<&'a Proc> {
    let by_path = matches!(
        cache.shape,
        Shape::Whole | Shape::AllBut(_) | Shape::Only(_) | Shape::Command(..)
    );
    procs
        .iter()
        .filter(|proc| {
            cache
                .programs
                .iter()
                .any(|pattern| program_matches(pattern, &proc.program))
                || cache.marks.iter().any(|mark| proc.args.contains(mark))
                || (by_path
                    && (names_path(&proc.args, root)
                        || names_holder(&proc.args, root, home)
                        || mounts(proc, home)))
        })
        .collect()
}

// The processes that run from an item, name it or a folder holding it exactly, or run containers
// with the home folder
fn item_users<'a>(path: &Path, home: &Path, procs: &'a [Proc]) -> Vec<&'a Proc> {
    procs
        .iter()
        .filter(|proc| {
            names_path(&proc.args, path)
                || names_holder(&proc.args, path, home)
                || mounts(proc, home)
        })
        .collect()
}

// Why a cache stays as a whole now, if it does
fn busy(cache: &Cache, root: &Path, home: &Path, procs: &[Proc]) -> Option<String> {
    if let Shape::Obsolete(editor, mark) = cache.shape {
        let running = procs
            .iter()
            .any(|proc| in_executable(&proc.text, mark) || app_contents(&proc.args, mark));
        return running.then(|| format!("{editor} is running; it deletes them as it starts"));
    }
    let users = whole_users(cache, root, home, procs);
    (!users.is_empty()).then(|| in_use(&users))
}

// Whether each item of a cache is checked on its own: a process can run from one
fn by_item(shape: Shape) -> bool {
    matches!(
        shape,
        Shape::Unused | Shape::Plugins | Shape::Generations | Shape::Obsolete(..)
    )
}

fn in_use(users: &[&Proc]) -> String {
    let users: Vec<(&str, u32)> = users
        .iter()
        .map(|user| (user.program.as_str(), user.pid))
        .collect();
    in_use_by(&users)
}

// The same, from each user's name and pid
pub(crate) fn in_use_by(users: &[(&str, u32)]) -> String {
    match users {
        [] => "in use".to_string(),
        [(name, pid)] => format!("in use by {name} (pid {pid})"),
        [(name, pid), rest @ ..] => {
            format!("in use by {name} (pid {pid} and {} more)", rest.len())
        }
    }
}

// ----- The plan -----

// One thing a cache's plan removes
#[derive(Debug)]
pub(crate) struct Item {
    pub(crate) path: PathBuf,
    pub(crate) size: u64,
    id: (u64, u64),
    // A folder, renamed aside and deleted; else a file or a symlink, unlinked
    dir: bool,
    // A file that goes for its age: its modification time, which must not change
    mtime: Option<(i64, i64)>,
}

// A cache's part of the plan
pub(crate) struct Planned {
    pub(crate) cache: &'static Cache,
    pub(crate) root: PathBuf,
    // What goes, as the preview names it ("~/.npm/_cacache", "3 older versions in ~/.pulumi/plugins"),
    // and what it says after the size
    subject: String,
    detail: String,
    pub(crate) items: Vec<Item>,
    // The line that says why the whole cache stays, when it does
    skipped: Option<String>,
    // A line for each part that stays
    kept: Vec<String>,
    // How many of those stay because a program uses them
    in_use: u32,
}

// What the home caches plan holds
#[derive(Default)]
pub(crate) struct CachePlan {
    // None when HOME cannot be used: then no cache is looked at
    pub(crate) home: Option<PathBuf>,
    // HOME as given, when it is not that real path
    alias: Option<String>,
    pub(crate) caches: Vec<Planned>,
    // Why no cache was looked at
    note: Option<String>,
    pub(crate) warnings: u32,
}

// The home folder: its real path, through which caches are found and removed, and HOME as given
// when it differs, a path through a link, which programs build the paths they show from
#[derive(Debug)]
pub(crate) struct Home {
    pub(crate) path: PathBuf,
    alias: Option<String>,
}

// Why there is no home folder to clean
#[derive(Debug)]
pub(crate) enum NoHome {
    // HOME is unset or empty: a run with a cleared environment, no warning
    Unset,
    // HOME names nothing this user can list
    Unusable(String),
}

// What planning needs to know
struct Context<'a> {
    home: &'a Path,
    // The home folder's device: a cache elsewhere is left alone
    dev: u64,
    procs: &'a [Proc],
    cutoff: SystemTime,
    path_var: Option<&'a OsStr>,
    // Who mclean runs as, and whether that is root
    euid: u32,
    root: bool,
}

impl Planned {
    fn new(cache: &'static Cache, root: PathBuf, subject: String) -> Planned {
        Planned {
            cache,
            root,
            subject,
            detail: String::new(),
            items: Vec::new(),
            skipped: None,
            kept: Vec::new(),
            in_use: 0,
        }
    }

    pub(crate) fn bytes(&self) -> u64 {
        if self.skipped.is_some() {
            return 0;
        }
        self.items.iter().map(|item| item.size).sum()
    }

    fn is_command(&self) -> bool {
        matches!(self.cache.shape, Shape::Command(..))
    }

    // Something to remove or run
    fn has_work(&self) -> bool {
        self.skipped.is_none() && (!self.items.is_empty() || self.is_command())
    }

    // The command, path standing for the cache's
    fn command(&self, path: &str) -> Option<(&'static str, Vec<String>)> {
        let Shape::Command(tool, args) = self.cache.shape else {
            return None;
        };
        let args = args
            .iter()
            .map(|arg| if *arg == "{}" { path } else { arg })
            .map(String::from)
            .collect();
        Some((tool, args))
    }
}

impl CachePlan {
    pub(crate) fn bytes(&self) -> u64 {
        self.caches.iter().map(Planned::bytes).sum()
    }

    pub(crate) fn has_work(&self) -> bool {
        self.caches.iter().any(Planned::has_work)
    }

    // For a planning thread that panicked: no cache is touched
    pub(crate) fn failed() -> CachePlan {
        err!("Warning: planning the home caches failed; they are left alone");
        CachePlan {
            note: Some("Home caches skipped: planning them failed".to_string()),
            warnings: 1,
            ..CachePlan::default()
        }
    }
}

// HOME from the environment, never the user database: it names whose caches go. A folder this user
// can list, by its real path: no path through a link is followed. Programs show paths below HOME as
// given, so that is kept too when it differs, lexically tidied.
pub(crate) fn home_folder() -> Result<Home, NoHome> {
    home_at(std::env::var_os("HOME"))
}

// The home folder HOME names, given its value
fn home_at(given: Option<OsString>) -> Result<Home, NoHome> {
    let Some(given) = given.filter(|home| !home.is_empty()) else {
        return Err(NoHome::Unset);
    };
    let given = PathBuf::from(given);
    if !given.is_absolute() {
        return Err(NoHome::Unusable(format!(
            "HOME is not an absolute path: {}",
            given.display()
        )));
    }
    let unusable = |e: io::Error| {
        NoHome::Unusable(format!(
            "cannot read the home folder {}: {e}",
            given.display()
        ))
    };
    let path = fs::canonicalize(&given).map_err(unusable)?;
    // A file, or a folder that cannot be listed, would make every cache look absent
    fs::read_dir(&path).map_err(unusable)?;
    let shown: PathBuf = given.components().collect();
    let alias = (shown != path && !shown.components().any(|part| part == Component::ParentDir))
        .then(|| shown.to_string_lossy().into_owned());
    Ok(Home { path, alias })
}

// Plans the home caches: ps (asked only with a home folder) says which programs run, and each
// cache no program uses is sized on a thread of its own. Without a home folder or ps, none is.
pub(crate) fn plan(
    home: Result<Home, NoHome>,
    ps: impl FnOnce() -> Result<String, String>,
    path_var: Option<&OsStr>,
    cutoff: SystemTime,
) -> CachePlan {
    unsafe extern "C" {
        safe fn geteuid() -> u32;
    }
    let euid = geteuid();
    plan_as(home, ps, path_var, cutoff, euid, euid == 0)
}

// The plan, run as user euid, which is root or not
fn plan_as(
    home: Result<Home, NoHome>,
    ps: impl FnOnce() -> Result<String, String>,
    path_var: Option<&OsStr>,
    cutoff: SystemTime,
    euid: u32,
    root: bool,
) -> CachePlan {
    let Home { path: home, alias } = match home {
        Ok(home) => home,
        Err(NoHome::Unset) => {
            return CachePlan {
                note: Some("Home caches skipped: HOME is not set".to_string()),
                ..CachePlan::default()
            };
        }
        Err(NoHome::Unusable(e)) => {
            err!("Warning: home caches left alone: {e}");
            return CachePlan {
                note: Some(format!("Home caches skipped: {e}")),
                warnings: 1,
                ..CachePlan::default()
            };
        }
    };
    let skipped = |note: String| {
        err!("Warning: {note}");
        CachePlan {
            home: Some(home.clone()),
            note: Some(format!("Home caches skipped: {note}")),
            warnings: 1,
            ..CachePlan::default()
        }
    };
    let dev = match fs::metadata(&home) {
        Ok(meta) => meta.dev(),
        Err(e) => return skipped(format!("cannot read {}: {e}", home.display())),
    };
    let procs = match ps() {
        Ok(output) => processes(
            &unaliased(&output, alias.as_deref(), &home),
            std::process::id(),
            &home,
        ),
        Err(e) => return skipped(format!("cannot tell which programs use them: {e}")),
    };
    let context = Context {
        home: &home,
        dev,
        procs: &procs,
        cutoff,
        path_var,
        euid,
        root,
    };
    let mut warnings = 0;
    let found: Vec<Option<Planned>> = thread::scope(|threads| {
        let context = &context;
        let running: Vec<_> = CACHES
            .iter()
            .map(|cache| {
                threads.spawn(move || {
                    let mut warnings = 0;
                    (plan_cache(cache, context, &mut warnings), warnings)
                })
            })
            .collect();
        running
            .into_iter()
            .map(|thread| match thread.join() {
                Ok((planned, more)) => {
                    warnings += more;
                    planned
                }
                Err(_) => {
                    warn(&mut warnings, "planning a home cache failed");
                    None
                }
            })
            .collect()
    });
    let mut caches: Vec<Planned> = found.into_iter().flatten().collect();
    caches.extend(leftovers(&context, &mut warnings));
    CachePlan {
        home: Some(home.clone()),
        alias,
        caches,
        note: None,
        warnings,
    }
}

// Where each cache is: the scan of the start directory leaves these to this step
pub(crate) fn roots(home: &Path) -> Vec<PathBuf> {
    CACHES.iter().map(|cache| home.join(cache.path)).collect()
}

// A cache's part of the plan; None if there is nothing to say about it
fn plan_cache(cache: &'static Cache, context: &Context<'_>, warnings: &mut u32) -> Option<Planned> {
    let home = context.home;
    let root = home.join(cache.path);
    let meta = fs::symlink_metadata(&root).ok()?;
    let at = tilde(&root, home);
    let mut planned = Planned::new(cache, root.clone(), at.clone());
    if let Shape::Command(tool, _) = cache.shape
        && !on_path(tool, context.path_var)
    {
        return None;
    }
    // Never through a link, never on another volume
    let unsafe_place = if meta.file_type().is_symlink() {
        Some("a symbolic link, never followed")
    } else if !meta.is_dir() {
        Some("not a folder")
    } else if meta.dev() != context.dev {
        Some("on another volume")
    } else if !real_parents(&root, home) {
        Some("a folder above it is a symbolic link")
    } else {
        None
    };
    if let Some(why) = unsafe_place {
        planned.skipped = Some(format!("Skip {at}: {why}"));
        return Some(planned);
    }
    // Run as root (sudo keeps HOME on macOS), a tool could leave files in another user's cache that
    // only root can change, such as uv's lock: that user's own runs would then fail
    if let Shape::Command(tool, _) = cache.shape
        && context.root
        && meta.uid() != context.euid
    {
        planned.skipped = Some(format!(
            "Skip {at}: run as root, {tool} could leave files in it that its owner cannot change"
        ));
        return Some(planned);
    }
    if let Shape::Obsolete(..) = cache.shape {
        return obsolete(planned, context, warnings);
    }
    if let Some(why) = busy(cache, &root, home, context.procs) {
        planned.skipped = Some(format!("Skip {at}: {why}"));
        planned.in_use = 1;
        return Some(planned);
    }
    if !matches!(cache.shape, Shape::Command(..)) {
        err!("Sizing {at}");
    }
    match cache.shape {
        Shape::Whole => match dir_item(root, &meta, home, warnings) {
            Ok(item) => planned.items.push(item),
            Err(line) => planned.skipped = Some(line),
        },
        Shape::AllBut(keep) => {
            for entry in read_entries(&root, warnings) {
                let name = entry.file_name();
                if keep.iter().any(|kept| name == **kept) || is_aside(&name) {
                    continue;
                }
                planned.add(entry_item(entry.path(), context, warnings));
            }
            planned.subject = format!("{} in {at}", count(planned.items.len(), "entry", "entries"));
            if !keep.is_empty() {
                planned.detail = format!(", all but {}", listed(keep));
            }
        }
        Shape::Only(patterns) => {
            for entry in read_entries(&root, warnings) {
                let name = entry.file_name();
                let wanted = patterns
                    .iter()
                    .any(|pattern| glob(pattern.as_bytes(), name.as_bytes()));
                if wanted && !is_aside(&name) {
                    planned.add(entry_item(entry.path(), context, warnings));
                }
            }
            planned.subject = format!("{} in {at}", count(planned.items.len(), "entry", "entries"));
        }
        Shape::Unused => {
            for entry in read_entries(&root, warnings) {
                if is_aside(&entry.file_name()) {
                    continue;
                }
                planned.add_unused(entry_item(entry.path(), context, warnings), context);
            }
            planned.subject = format!(
                "{} in {at}",
                count(planned.items.len(), "folder", "folders")
            );
        }
        Shape::Plugins => plugins(&mut planned, context, warnings),
        Shape::Generations => generations(&mut planned, context, warnings),
        Shape::OldFiles => {
            old_files(&root, context, &mut planned.items);
            planned.subject = format!(
                "{} older than {LOG_MAX_AGE_DAYS} days in {at}",
                count(planned.items.len(), "file", "files")
            );
        }
        Shape::Command(..) => return Some(planned),
        Shape::Obsolete(..) => unreachable!("planned above"),
    }
    let silent = planned.items.is_empty() && planned.kept.is_empty() && planned.skipped.is_none();
    (!silent).then_some(planned)
}

impl Planned {
    fn add(&mut self, item: Option<Result<Item, String>>) {
        match item {
            Some(Ok(item)) => self.items.push(item),
            Some(Err(line)) => self.kept.push(line),
            None => {}
        }
    }

    // An item, unless a process runs from it
    fn add_unused(&mut self, item: Option<Result<Item, String>>, context: &Context<'_>) {
        if let Some(Ok(item)) = &item {
            let users = item_users(&item.path, context.home, context.procs);
            if !users.is_empty() {
                let at = tilde(&item.path, context.home);
                self.kept.push(format!("Keep {at}: {}", in_use(&users)));
                self.in_use += 1;
                return;
            }
        }
        self.add(item);
    }
}

// The editor's obsolete extension folders: listed to remove when it is not running, else a line
// that says it will
fn obsolete(mut planned: Planned, context: &Context<'_>, warnings: &mut u32) -> Option<Planned> {
    let root = planned.root.clone();
    let list = root.join(".obsolete");
    // A regular file, read without following a link
    let content = fs::symlink_metadata(&list)
        .ok()
        .filter(fs::Metadata::is_file)
        .and_then(|_| fs::read_to_string(&list).ok())?;
    let mut found = Vec::new();
    for name in obsolete_names(&content) {
        let path = root.join(&name);
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.is_dir()
            && meta.dev() == context.dev
        {
            found.push((path, meta));
        }
    }
    if found.is_empty() {
        return None;
    }
    err!("Sizing {}", tilde(&root, context.home));
    let mut items = Vec::new();
    for (path, meta) in found {
        match dir_item(path, &meta, context.home, warnings) {
            Ok(item) => items.push(item),
            Err(line) => planned.kept.push(line),
        }
    }
    let at = tilde(&root, context.home);
    let what = |n: usize| count(n, "older extension version", "older extension versions");
    if let Some(why) = busy(planned.cache, &root, context.home, context.procs) {
        let bytes: u64 = items.iter().map(|item| item.size).sum();
        planned.subject = format!("{} in {at}", what(items.len()));
        planned.skipped = Some(format!(
            "Keep {} ({}): {why}",
            planned.subject,
            format_size(bytes)
        ));
        planned.in_use = 1;
        return Some(planned);
    }
    for item in items {
        planned.add_unused(Some(Ok(item)), context);
    }
    planned.subject = format!("{} in {at}", what(planned.items.len()));
    planned.detail = ", which the editor marked obsolete".to_string();
    Some(planned)
}

// The names in an editor's .obsolete, a JSON object of extension folder names: every string in it
// followed by a colon. A name that could leave the folder is ignored.
fn obsolete_names(content: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut chars = content.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '"' {
            continue;
        }
        let mut name = String::new();
        while let Some(c) = chars.next() {
            match c {
                '"' => break,
                '\\' => name.extend(chars.next()),
                c => name.push(c),
            }
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let key = chars.peek() == Some(&':');
        if key && !name.is_empty() && name != "." && name != ".." && !name.contains('/') {
            names.push(name);
        }
    }
    names
}

// Pulumi's plugins: every version but the newest of each, with its files
fn plugins(planned: &mut Planned, context: &Context<'_>, warnings: &mut u32) {
    let root = planned.root.clone();
    let mut by_plugin: BTreeMap<String, Vec<(Vec<u64>, PathBuf)>> = BTreeMap::new();
    for entry in read_entries(&root, warnings) {
        let path = entry.path();
        let is_dir = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
        let name = entry.file_name();
        let Some((plugin, version)) = name.to_str().and_then(|name| plugin_version(name)) else {
            continue;
        };
        if is_dir {
            let versions = by_plugin.entry(plugin.to_string()).or_default();
            versions.push((version_key(version), path));
        }
    }
    let mut versions = 0;
    for found in by_plugin.into_values() {
        let Some(newest) = found.iter().map(|(key, _)| key).max().cloned() else {
            continue;
        };
        // A tie with the newest stays: "7.0.0" and "7.0.0-rc.1" compare the same
        for (key, path) in found {
            if key == newest {
                continue;
            }
            let before = planned.items.len();
            planned.add_unused(entry_item(path.clone(), context, warnings), context);
            if planned.items.len() == before {
                continue;
            }
            versions += 1;
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            for suffix in PLUGIN_FILES {
                let file = root.join(format!("{name}{suffix}"));
                if fs::symlink_metadata(&file).is_ok_and(|meta| meta.is_file()) {
                    planned.add(entry_item(file, context, warnings));
                }
            }
        }
    }
    let at = tilde(&root, context.home);
    planned.subject = format!(
        "{} in {at}",
        count(versions, "older version", "older versions")
    );
    planned.detail = ", the newest of each plugin kept".to_string();
}

// pnpm's store generations: all but the newest, and none that installs link into
fn generations(planned: &mut Planned, context: &Context<'_>, warnings: &mut u32) {
    let root = planned.root.clone();
    let mut found: Vec<(u64, PathBuf)> = read_entries(&root, warnings)
        .into_iter()
        .filter(|entry| fs::symlink_metadata(entry.path()).is_ok_and(|meta| meta.is_dir()))
        .filter_map(|entry| Some((generation(entry.file_name().to_str()?)?, entry.path())))
        .collect();
    found.sort();
    let Some(&(newest, _)) = found.last() else {
        return;
    };
    let mut names = Vec::new();
    for (number, path) in found {
        if number == newest {
            continue;
        }
        if holds_links(&path) {
            let at = tilde(&path, context.home);
            planned.kept.push(format!(
                "Keep {at}: installs link into it (pnpm's global virtual store)"
            ));
            continue;
        }
        let before = planned.items.len();
        planned.add_unused(entry_item(path, context, warnings), context);
        if planned.items.len() > before {
            names.push(format!("v{number}"));
        }
    }
    planned.subject = format!("{} in {}", names.join(", "), tilde(&root, context.home));
    planned.detail = format!(", the newest (v{newest}) kept");
}

// Regular files below dir last modified before the cut-off. A folder that cannot be read, or on
// another volume, is left alone without a word: macOS's own logs hold some.
fn old_files(dir: &Path, context: &Context<'_>, items: &mut Vec<Item>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // Not followed: a symlink is neither a file nor a folder here
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            if meta.dev() == context.dev {
                old_files(&entry.path(), context, items);
            }
        } else if meta.is_file() && is_old(&meta, context.cutoff) {
            items.push(Item {
                path: entry.path(),
                size: freed_by_unlink(&meta),
                id: file_id(&meta),
                dir: false,
                mtime: Some(mtime(&meta)),
            });
        }
    }
}

// The folders, home-relative ("" for home itself), where caches' items are renamed aside: a whole
// cache's parent, else the cache's own folder. mclean info looks there too.
pub(crate) fn aside_folders() -> Vec<&'static str> {
    let mut folders = Vec::new();
    for cache in CACHES {
        let folder = match cache.shape {
            Shape::OldFiles | Shape::Command(..) => continue,
            Shape::Whole => cache.path.rsplit_once('/').map_or("", |(parent, _)| parent),
            _ => cache.path,
        };
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders
}

// Folders an earlier run renamed aside and did not delete, in the folders where caches' items are
// renamed: each planned on its own, unless the mclean that renamed it still runs
fn leftovers(context: &Context<'_>, warnings: &mut u32) -> Vec<Planned> {
    let mut found = Vec::new();
    for folder in aside_folders() {
        let folder = context.home.join(folder);
        // Only through real folders on the home folder's volume
        let real = fs::symlink_metadata(&folder)
            .is_ok_and(|meta| meta.is_dir() && meta.dev() == context.dev);
        if !real || !real_parents(&folder, context.home) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = aside_pid(&name) else {
                continue;
            };
            let running = context
                .procs
                .iter()
                .any(|proc| proc.pid == pid && proc.program == "mclean");
            if running {
                continue;
            }
            let path = entry.path();
            let mut planned = Planned::new(&LEFTOVER, path.clone(), tilde(&path, context.home));
            planned.add(entry_item(path, context, warnings));
            if !planned.items.is_empty() || !planned.kept.is_empty() {
                found.push(planned);
            }
        }
    }
    found.sort_by(|a, b| a.root.cmp(&b.root));
    found
}

// An entry of a cache to remove: a folder, sized whole, or a file or symlink. None if it is gone;
// a line saying why it stays if another volume is there.
fn entry_item(
    path: PathBuf,
    context: &Context<'_>,
    warnings: &mut u32,
) -> Option<Result<Item, String>> {
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_dir() {
        return Some(Ok(Item {
            size: freed_by_unlink(&meta),
            id: file_id(&meta),
            dir: false,
            mtime: None,
            path,
        }));
    }
    if meta.dev() != context.dev {
        let at = tilde(&path, context.home);
        return Some(Err(format!("Keep {at}: another volume is mounted there")));
    }
    Some(dir_item(path, &meta, context.home, warnings))
}

// A folder to remove whole, sized, unless another volume is mounted inside it
fn dir_item(
    path: PathBuf,
    meta: &fs::Metadata,
    home: &Path,
    warnings: &mut u32,
) -> Result<Item, String> {
    match tree_bytes(&path, meta, &HashSet::new(), warnings) {
        Some(size) => Ok(Item {
            size,
            id: file_id(meta),
            dir: true,
            mtime: None,
            path,
        }),
        None => {
            let at = tilde(&path, home);
            warn(
                warnings,
                &format!("not removing {at}: another volume is mounted inside it"),
            );
            Err(format!("Keep {at}: another volume is mounted inside it"))
        }
    }
}

// What unlinking a file or symlink frees: its blocks if this is its only link
fn freed_by_unlink(meta: &fs::Metadata) -> u64 {
    if !meta.is_dir() && meta.nlink() <= 1 {
        disk_bytes(meta)
    } else {
        0
    }
}

// Whether a tool is an executable file in a folder PATH names; relative folders do not count
fn on_path(tool: &str, path_var: Option<&OsStr>) -> bool {
    let Some(path_var) = path_var else {
        return false;
    };
    std::env::split_paths(path_var)
        .filter(|dir| dir.is_absolute())
        .any(|dir| {
            fs::metadata(dir.join(tool))
                .is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
        })
}

// A folder renamed aside, by an earlier run or this one: the scan never enters one
pub(crate) fn is_aside(name: &OsStr) -> bool {
    name.as_bytes().starts_with(ASIDE.as_bytes())
}

// The pid in the name of a folder renamed aside: .mclean-removing-<pid>-<count>
fn aside_pid(name: &OsStr) -> Option<u32> {
    let rest = name.to_str()?.strip_prefix(ASIDE)?;
    let (pid, number) = rest.split_once('-')?;
    number.parse::<u32>().ok()?;
    pid.parse().ok()
}

// "1 file", "3 files"
fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

// "a", "a and b", "a, b and c"
fn listed(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [only] => (*only).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

// ----- The preview -----

pub(crate) fn print_plan(plan: &CachePlan) {
    if let Some(note) = &plan.note {
        out!("{note}");
        return;
    }
    if plan.caches.is_empty() {
        out!("Home caches: none found");
        return;
    }
    out!("Home caches (machine-wide; programs download or rebuild them when needed):");
    for planned in &plan.caches {
        if let Some(line) = &planned.skipped {
            out!("{line}");
        } else if let Some((tool, args)) = plan
            .home
            .as_ref()
            .and_then(|home| planned.command(&tilde(&planned.root, home)))
        {
            out!(
                "Run: {tool} {} ({}: it removes only what nothing uses)",
                args.join(" "),
                planned.cache.what
            );
        } else if !planned.items.is_empty() {
            let back = if planned.cache.back.is_empty() {
                String::new()
            } else {
                format!("; {}", planned.cache.back)
            };
            out!(
                "Remove {} ({}){}: {}{back}",
                planned.subject,
                format_size(planned.bytes()),
                planned.detail,
                planned.cache.what
            );
        }
        for line in &planned.kept {
            out!("{line}");
        }
    }
    out!(
        "Home caches to remove: {} in all",
        format_size(plan.bytes())
    );
}

// ----- The removal -----

// What the first pass leaves to the second, with the index of its cache in the plan
enum Pending<'a> {
    // A folder renamed aside, and the item it is
    Aside(PathBuf, &'a Item),
    // A file that goes for its age: no program keeps it, so it can wait
    Old(&'a Item),
}

// What moving an item out of programs' way did
enum Moved {
    // A file or symlink unlinked, and what that freed
    Freed(u64),
    // A folder renamed to this
    Aside(PathBuf),
    // Nothing: it changed, is gone, or the rename failed
    Stayed,
}

// Removes the planned caches, after asking ps again which programs run: a cache, or an item, one
// uses now stays. Two passes, so the checks are never older than the moment the first takes: it
// checks each cache and item and moves what goes out of the way at once, a folder renamed aside;
// the commands run next; the second deletes, which can take minutes. Each item is checked again
// before it moves, and under its new name.
pub(crate) fn execute(
    plan: &CachePlan,
    ps: impl FnOnce() -> Result<String, String>,
    outcome: &mut Outcome,
) {
    let Some(home) = &plan.home else {
        return;
    };
    // What the preview already left alone counts too
    outcome.in_use += plan
        .caches
        .iter()
        .map(|planned| planned.in_use)
        .sum::<u32>();
    if !plan.has_work() {
        return;
    }
    let procs = match ps() {
        Ok(output) => processes(
            &unaliased(&output, plan.alias.as_deref(), home),
            std::process::id(),
            home,
        ),
        Err(e) => {
            let message =
                format!("home caches left alone: cannot tell which programs use them: {e}");
            warn(&mut outcome.warnings, &message);
            return;
        }
    };
    let mut cleaned = vec![false; plan.caches.len()];
    // What it says waits until it is done: a stream nobody reads must not stretch the moments
    // after ps
    let (pending, commands) = held(|| set_aside(plan, home, &procs, &mut cleaned, outcome));
    for planned in commands {
        run_tool(planned, home, outcome);
    }
    delete(&pending, home, &mut cleaned, outcome);
    outcome.caches.count += cleaned.iter().map(|&done| u32::from(done)).sum::<u32>();
}

// The first pass: each cache and item checked against procs, and what goes moved out of the way.
// What is left to delete, and the caches whose command runs.
fn set_aside<'a>(
    plan: &'a CachePlan,
    home: &Path,
    procs: &[Proc],
    cleaned: &mut [bool],
    outcome: &mut Outcome,
) -> (Vec<(usize, Pending<'a>)>, Vec<&'a Planned>) {
    let mut pending = Vec::new();
    let mut commands = Vec::new();
    for (index, planned) in plan.caches.iter().enumerate() {
        if !planned.has_work() {
            continue;
        }
        // The preview's ps may predate the run that set it aside
        let deleting = std::ptr::eq(planned.cache, &LEFTOVER)
            .then(|| planned.root.file_name().and_then(aside_pid))
            .flatten()
            .filter(|&pid| {
                procs
                    .iter()
                    .any(|proc| proc.pid == pid && proc.program == "mclean")
            });
        if let Some(pid) = deleting {
            out!(
                "Skipped {}: the mclean run that set it aside (pid {pid}) is deleting it",
                planned.subject
            );
            outcome.in_use += 1;
            continue;
        }
        if let Some(why) = busy(planned.cache, &planned.root, home, procs) {
            out!("Skipped {}: {why}", planned.subject);
            outcome.in_use += 1;
            continue;
        }
        if planned.is_command() {
            commands.push(planned);
            continue;
        }
        out!(
            "Removing {} ({})",
            planned.subject,
            format_size(planned.bytes())
        );
        // Plugin versions that stay, whatever the reason: their files stay with them
        let mut kept: Vec<&Path> = Vec::new();
        for item in &planned.items {
            if kept.iter().any(|folder| is_plugin_file(&item.path, folder)) {
                continue;
            }
            if by_item(planned.cache.shape) {
                let users = item_users(&item.path, home, procs);
                let linked = planned.cache.shape == Shape::Generations && holds_links(&item.path);
                if !users.is_empty() || linked {
                    let why = if linked {
                        "installs link into it now".to_string()
                    } else {
                        in_use(&users)
                    };
                    out!("Kept {}: {why}", tilde(&item.path, home));
                    outcome.in_use += 1;
                    kept.push(&item.path);
                    continue;
                }
            }
            if planned.cache.shape == Shape::OldFiles {
                pending.push((index, Pending::Old(item)));
                continue;
            }
            match move_aside(item, home, outcome) {
                Moved::Freed(bytes) => {
                    outcome.caches.bytes += bytes;
                    cleaned[index] = true;
                }
                Moved::Aside(aside) => pending.push((index, Pending::Aside(aside, item))),
                // Changed, put back, or not renamed: still there
                Moved::Stayed => {
                    if item.dir && fs::symlink_metadata(&item.path).is_ok() {
                        kept.push(&item.path);
                    }
                }
            }
        }
    }
    (pending, commands)
}

// Whether path is one of the files of the plugin version in folder
fn is_plugin_file(path: &Path, folder: &Path) -> bool {
    path.as_os_str()
        .as_bytes()
        .strip_prefix(folder.as_os_str().as_bytes())
        .is_some_and(|rest| PLUGIN_FILES.iter().any(|file| rest == file.as_bytes()))
}

// The second pass: the folders set aside deleted, the old files unlinked
fn delete(
    pending: &[(usize, Pending<'_>)],
    home: &Path,
    cleaned: &mut [bool],
    outcome: &mut Outcome,
) {
    let folders: Vec<u64> = pending
        .iter()
        .filter_map(|(_, pending)| match pending {
            Pending::Aside(_, item) => Some(item.size),
            Pending::Old(_) => None,
        })
        .collect();
    if !folders.is_empty() {
        out!(
            "Deleting the {} set aside ({})",
            count(folders.len(), "folder", "folders"),
            format_size(folders.iter().sum())
        );
    }
    for (index, pending) in pending {
        let freed = match pending {
            Pending::Aside(aside, item) => delete_aside(aside, item, outcome),
            Pending::Old(item) => remove_file_item(item, home, outcome),
        };
        if let Some(bytes) = freed {
            outcome.caches.bytes += bytes;
            cleaned[*index] = true;
        }
    }
}

// Runs a cache's command in the home folder, so a project's settings cannot point it elsewhere,
// and prints what it said. A failure is a warning.
fn run_tool(planned: &Planned, home: &Path, outcome: &mut Outcome) {
    let Some((tool, args)) = planned.command(&planned.root.to_string_lossy()) else {
        return;
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    out!("Running: {tool} {}", args.join(" "));
    let mut command = Command::new(tool);
    command.current_dir(home);
    match run_output(command, tool, &args, PRUNE_LIMIT) {
        Ok((stdout, stderr)) => {
            print_indented(&stdout);
            print_indented(&stderr);
            outcome.caches.count += 1;
        }
        Err(e) => warn(&mut outcome.warnings, &e),
    }
}

// Moves an item that is still what the plan saw out of programs' way: a folder is renamed aside,
// in its own folder, and checked again under its new name; a file or symlink is unlinked
fn move_aside(item: &Item, home: &Path, outcome: &mut Outcome) -> Moved {
    if !item.dir {
        return match remove_file_item(item, home, outcome) {
            Some(bytes) => Moved::Freed(bytes),
            None => Moved::Stayed,
        };
    }
    let same = |meta: &fs::Metadata| meta.is_dir() && file_id(meta) == item.id;
    if !recheck(&item.path, home, same, outcome) {
        return Moved::Stayed;
    }
    let aside = aside_path(&item.path);
    #[cfg(test)]
    BEFORE_RENAME.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(&item.path);
        }
    });
    if let Err(e) = fs::rename(&item.path, &aside) {
        if gone(&e) {
            outcome.skip(&item.path);
        } else {
            outcome.fail(&item.path, e);
        }
        return Moved::Stayed;
    }
    // Swapped since the check: put it back
    if !fs::symlink_metadata(&aside).is_ok_and(|meta| same(&meta)) {
        match fs::rename(&aside, &item.path) {
            Ok(()) => outcome.skip(&item.path),
            Err(e) => outcome.fail(
                &item.path,
                format!(
                    "it changed, and putting it back from {} failed: {e}",
                    aside.display()
                ),
            ),
        }
        return Moved::Stayed;
    }
    Moved::Aside(aside)
}

// A name no entry has yet, next to path, to rename it aside to: .mclean-removing-<pid>-<count>. An
// earlier process with this pid may have left some.
fn aside_path(path: &Path) -> PathBuf {
    loop {
        let number = ASIDE_COUNT.fetch_add(1, Ordering::Relaxed);
        let aside = path.with_file_name(format!("{ASIDE}{}-{number}", std::process::id()));
        if fs::symlink_metadata(&aside).is_err() {
            return aside;
        }
    }
}

// Unlinks a file or symlink that is still what the plan saw, and for an old file not written to
// since; the bytes it freed, or None if it stayed
fn remove_file_item(item: &Item, home: &Path, outcome: &mut Outcome) -> Option<u64> {
    let same = |meta: &fs::Metadata| {
        !meta.is_dir()
            && file_id(meta) == item.id
            && item.mtime.is_none_or(|planned| mtime(meta) == planned)
    };
    if !recheck(&item.path, home, same, outcome) {
        return None;
    }
    match fs::remove_file(&item.path) {
        Ok(()) => Some(item.size),
        Err(e) if gone(&e) => {
            outcome.skip(&item.path);
            None
        }
        Err(e) => {
            outcome.fail(&item.path, e);
            None
        }
    }
}

// Deletes a folder renamed aside. Folders without write permission (Go's module cache) are opened
// up after a first try; rm -rf goes past what it cannot remove. What it frees, also in part.
fn delete_aside(aside: &Path, item: &Item, outcome: &mut Outcome) -> Option<u64> {
    // Gone: something else deleted it, and freed what it held
    if fs::symlink_metadata(aside).is_err_and(|e| gone(&e)) {
        outcome.skip(aside);
        return None;
    }
    let Err(first) = fs::remove_dir_all(aside) else {
        return Some(item.size);
    };
    make_writable(aside);
    if fs::remove_dir_all(aside).is_ok() || force_remove_dir(aside).is_ok() {
        return Some(item.size);
    }
    let freed = item
        .size
        .saturating_sub(left_behind(aside, item.id, item.size, &HashSet::new()));
    let note = if freed > 0 {
        format!(", {} of it went", format_size(freed))
    } else {
        String::new()
    };
    outcome.fail(
        &item.path,
        format!("{first} (what is left is in {}{note})", aside.display()),
    );
    (freed > 0).then_some(freed)
}

// Gives each real folder in dir, and dir, its owner's read, write and search permission. Each is
// opened and checked to be the folder listed, so no symlink put in its place is followed.
pub(crate) fn make_writable(dir: &Path) {
    let Ok(listed) = fs::symlink_metadata(dir) else {
        return;
    };
    if !listed.is_dir() {
        return;
    }
    if listed.mode() & 0o700 != 0o700
        && let Ok(folder) = fs::File::open(dir)
        && folder
            .metadata()
            .is_ok_and(|opened| file_id(&opened) == file_id(&listed))
    {
        let mode = (listed.mode() & 0o7777) | 0o700;
        let _ = folder.set_permissions(fs::Permissions::from_mode(mode));
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            make_writable(&entry.path());
        }
    }
}

// ----- Versions, shared with mclean info -----

// An editor extension's or a Pulumi plugin's name and version: the version follows mark and a
// digit, and ends at the next '-' ("openai.chatgpt-26.1215.61830-darwin-arm64", "-")
pub(crate) fn name_and_version<'a>(folder: &'a str, mark: &str) -> Option<(&'a str, &'a str)> {
    let mut from = 0;
    while let Some(at) = folder[from..].find(mark) {
        let start = from + at + mark.len();
        if folder[start..].starts_with(|c: char| c.is_ascii_digit()) {
            let version = &folder[start..];
            let end = version.find('-').unwrap_or(version.len());
            return Some((&folder[..from + at], &version[..end]));
        }
        from = start;
    }
    None
}

// A Pulumi plugin's folder: <kind>-<name>-v<version>, as name and version. The version is three
// numbers (what follows a '-' is dropped, as name_and_version does); a folder an install left,
// <folder>.tmp<digits>, is none, as Pulumi itself reads them.
pub(crate) fn plugin_version(folder: &str) -> Option<(&str, &str)> {
    let leftover = folder.rsplit_once(".tmp").is_some_and(|(_, digits)| {
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    });
    if leftover {
        return None;
    }
    let (name, version) = name_and_version(folder, "-v")?;
    let numbers: Vec<&str> = version.split('.').collect();
    let semver = numbers.len() == 3
        && numbers
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    semver.then_some((name, version))
}

// Whether name matches pattern, where '*' stands for any run of bytes
pub(crate) fn glob(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if pattern.get(p) == Some(&b'*') {
            star = Some((p, n));
            p += 1;
        } else if pattern.get(p) == Some(&name[n]) {
            p += 1;
            n += 1;
        } else if let Some((at, from)) = star {
            p = at + 1;
            n = from + 1;
            star = Some((at, from + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&b| b == b'*')
}

// Numbers of a version, to compare by: 1.10 is newer than 1.9
pub(crate) fn version_key(version: &str) -> Vec<u64> {
    version
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().unwrap_or(u64::MAX))
        .collect()
}

// A pnpm store generation's number: v10 is 10
pub(crate) fn generation(name: &str) -> Option<u64> {
    let number = name.strip_prefix('v')?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}

// Whether a pnpm store generation holds a global virtual store, which installs link into
pub(crate) fn holds_links(generation: &Path) -> bool {
    fs::symlink_metadata(generation.join("links")).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{DAY, chmod, cutoff, du, link, listing, put, scratch};

    fn new() -> SystemTime {
        cutoff() + DAY
    }

    fn old() -> SystemTime {
        cutoff() - DAY
    }

    fn proc(pid: u32, ppid: u32, args: &str) -> String {
        format!("{pid:>6} {ppid:>6} {args}")
    }

    fn procs(lines: &[String], home: &Path) -> Vec<Proc> {
        processes(&lines.join("\n"), 1, home)
    }

    fn programs(lines: &[String], home: &Path) -> Vec<(u32, String)> {
        procs(lines, home)
            .into_iter()
            .map(|proc| (proc.pid, proc.program))
            .collect()
    }

    // The plan of home with these processes and PATH
    fn plan_with(home: &Path, lines: &[String], path_var: Option<&OsStr>) -> CachePlan {
        let output = lines.join("\n");
        plan(found(home), || Ok(output), path_var, cutoff())
    }

    // A home folder at its real path
    fn found(home: &Path) -> Result<Home, NoHome> {
        Ok(Home {
            path: home.to_path_buf(),
            alias: None,
        })
    }

    fn planned<'a>(plan: &'a CachePlan, path: &str) -> &'a Planned {
        plan.caches
            .iter()
            .find(|planned| planned.cache.path == path)
            .unwrap_or_else(|| panic!("{path} is not planned"))
    }

    fn items(planned: &Planned, home: &Path) -> Vec<String> {
        let mut found: Vec<String> = planned
            .items
            .iter()
            .map(|item| tilde(&item.path, home))
            .collect();
        found.sort();
        found
    }

    fn real(dir: &Path) -> PathBuf {
        fs::canonicalize(dir).unwrap()
    }

    fn skipped_in(plan: &CachePlan, path: &str) -> String {
        let planned = planned(plan, path);
        planned
            .skipped
            .clone()
            .unwrap_or_else(|| panic!("{path} is not skipped"))
    }

    #[test]
    fn processes_are_read_by_what_they_run() {
        let home = Path::new("/Users/me");
        let lines = [
            proc(
                10,
                1,
                "/opt/homebrew/bin/node /x/lib/node_modules/npm/bin/npm-cli.js install",
            ),
            proc(11, 1, "npm install left-pad"),
            proc(12, 1, "npm run dev"),
            proc(13, 1, "npm start"),
            proc(
                14,
                1,
                "node --max-old-space-size=4096 /x/bin/npm-cli.js test",
            ),
            proc(15, 1, "npm cre vite@latest app"),
            proc(16, 1, "npm exe tsx x.ts"),
            proc(17, 1, "npm ini foo"),
            proc(20, 1, "npm exec @scope/mcp"),
            proc(
                21,
                20,
                "node /Users/me/.npm/_npx/abc123/node_modules/.bin/mcp",
            ),
            proc(22, 1, "npm exec esbuild"),
            proc(23, 22, "esbuild --watch"),
            proc(24, 1, "/usr/local/bin/node /x/bin/npx-cli.js cowsay"),
            proc(30, 1, "/Users/me/.cargo/bin/rustc --crate-name x"),
            proc(31, 1, "cargo-clippy clippy"),
            proc(
                40,
                1,
                "/bin/bash -p /opt/homebrew/Library/Homebrew/brew.sh install jq",
            ),
            proc(
                41,
                1,
                "/x/portable-ruby/current/bin/ruby -W1 /opt/homebrew/Library/Homebrew/brew.rb",
            ),
            proc(42, 1, "/usr/bin/python3 -m pip install x"),
            proc(
                43,
                1,
                "/opt/homebrew/bin/python3.13 /Users/me/.venv/bin/pip3 install x",
            ),
            // macOS's framework builds of Python run as Python.app's Python
            proc(
                44,
                1,
                "/opt/homebrew/Cellar/python@3.15/3.15.3/Frameworks/Python.framework/Versions/3.15/Resources/Python.app/Contents/MacOS/Python /opt/homebrew/bin/pip3 install -r r.txt",
            ),
            proc(
                45,
                1,
                "/Library/Frameworks/Python.framework/Versions/3.12/Resources/Python.app/Contents/MacOS/Python -m pip install x",
            ),
            // pre-commit's form, glued; options with a value before -m; -m among other flags;
            // a command or stdin runs no script
            proc(
                46,
                1,
                "/Users/me/.cache/pre-commit/repoabc/py_env-python3.13/bin/python -mpip install . black==24.1.0",
            ),
            proc(
                47,
                1,
                "/Library/Frameworks/Python.framework/Versions/3.12/Resources/Python.app/Contents/MacOS/Python -mpip install x",
            ),
            proc(48, 1, "python3 -X utf8 -W ignore -m pip install x"),
            proc(49, 1, "python3 -Xutf8 -Im pip install x"),
            proc(
                52,
                1,
                "python3 --check-hash-based-pycs never -E /Users/me/.venv/bin/pip download x",
            ),
            proc(53, 1, "python3 -c import pip"),
            // A value glued to -W or -X ends the word: its letters are no options
            proc(
                57,
                1,
                "python3 -Wignore::DeprecationWarning -m pip install x",
            ),
            proc(58, 1, "python3 -Xfrozen_modules=off -m pip install x"),
            // and takes no word after it
            proc(
                59,
                1,
                "python3 -Wignore::DeprecationWarning /Users/me/.venv/bin/pip install x",
            ),
            proc(54, 1, "python3.12 - pip"),
            // After --, a word is the script even if it starts with -
            proc(55, 1, "python3 -- -m pip"),
            proc(50, 1, "limactl hostagent --pidfile x default"),
            proc(51, 1, "/opt/homebrew/bin/limactl start default"),
            proc(
                56,
                1,
                "limactl shell --preserve-env default nerdctl run --rm -v /Users/me:/root node:22",
            ),
            proc(60, 1, "-zsh"),
            proc(1, 0, "/sbin/launchd"),
        ];
        let found = programs(&lines, home);
        let expected = [
            (10, "npm"),
            (11, "npm"),
            (12, "npm script"),
            (13, "npm script"),
            (14, "npm script"),
            // npm's abbreviations of exec and init
            (15, "npx"),
            (16, "npx"),
            (17, "npx"),
            (20, "npx package"),
            (21, "mcp"),
            // A package that does not show its folder may still be fetching
            (22, "npx"),
            (23, "esbuild"),
            (24, "npx"),
            (30, "rustc"),
            (31, "cargo-clippy"),
            (40, "brew"),
            (41, "brew"),
            (42, "pip"),
            (43, "pip3"),
            (44, "pip3"),
            (45, "pip"),
            (46, "pip"),
            (47, "pip"),
            (48, "pip"),
            (49, "pip"),
            (52, "pip"),
            (53, "python3"),
            (57, "pip"),
            (58, "pip"),
            (59, "pip"),
            (54, "python3.12"),
            (55, "-m"),
            (50, "limactl hostagent"),
            (51, "limactl"),
            (56, "limactl shell"),
            (60, "-zsh"),
        ];
        let expected: Vec<(u32, String)> = expected
            .iter()
            .map(|(pid, program)| (*pid, (*program).to_string()))
            .collect();
        // mclean's own process (pid 1 here) is left out
        assert_eq!(found, expected);
        // Lines without a pid, a parent or arguments are left out
        let odd = "garbage\n  7\n 8 9\n x 1 sh\n 9 x sh\n 10 1 sh";
        let read: Vec<u32> = processes(odd, 1, home)
            .iter()
            .map(|proc| proc.pid)
            .collect();
        assert_eq!(read, [10]);
    }

    #[test]
    fn a_path_counts_only_whole() {
        let path = Path::new("/Users/me/.npm/_npx/abc");
        assert!(names_path("node /Users/me/.npm/_npx/abc/x.js", path));
        assert!(names_path("x --dir=/Users/me/.npm/_npx/abc", path));
        assert!(names_path("x /Users/me/.npm/_npx/abc:/y", path));
        assert!(!names_path("node /Users/me/.npm/_npx/abcd/x.js", path));
        assert!(!names_path("node /Users/me/.npm/_npx/abc.old/x.js", path));
        assert!(!names_path("node /Users/me/.npm/_npx/ab", path));
        // A later match counts after an earlier longer name
        assert!(names_path(
            "x /Users/me/.npm/_npx/abcd /Users/me/.npm/_npx/abc",
            path
        ));
        assert!(program_matches("cargo-*", "cargo-watch"));
        assert!(!program_matches("cargo-*", "cargo"));
        assert!(program_matches("pip*", "pip3.12"));
        assert!(!program_matches("go", "gopls"));
        let mark = "Cursor.app/Contents/";
        assert!(in_executable(
            "/Applications/Cursor.app/Contents/MacOS/Cursor",
            mark
        ));
        let helper = "/Applications/Cursor.app/Contents/Frameworks/Cursor Helper (Plugin).app/Contents/MacOS/Cursor Helper (Plugin) --type=utility";
        assert!(in_executable(helper, mark));
        // A dash inside a word is no option
        assert!(in_executable(
            "/Applications/Dev-Tools/Cursor.app/Contents/MacOS/Cursor",
            mark
        ));
        assert!(!in_executable(
            "/bin/zsh -c ls /Applications/Cursor.app/Contents/",
            mark
        ));
    }

    #[test]
    fn a_cache_a_program_uses_is_skipped_whole() {
        let root = real(&scratch("caches-busy"));
        let home = &root;
        put(&home.join(".npm/_cacache/content/a"), 3000, new());
        put(
            &home.join(".cargo/registry/src/index/x-1.0/lib.rs"),
            3000,
            new(),
        );
        put(&home.join(".cargo/git/checkouts/y/z"), 3000, new());
        put(&home.join(".gradle/caches/x"), 3000, new());
        put(&home.join(".sp1/circuits/groth16/v5/pk"), 3000, new());
        put(&home.join("Library/Caches/lima/download/x"), 3000, new());
        let src = home.join(".cargo/registry/src/index/x-1.0/lib.rs");
        let lines = [
            proc(70, 1, &format!("rustc --crate-name x {}", src.display())),
            proc(71, 1, "npm run build"),
            proc(
                72,
                1,
                "/usr/bin/java -cp x org.gradle.launcher.daemon.bootstrap.GradleDaemon 8.10",
            ),
            proc(73, 1, "limactl hostagent default"),
            proc(74, 1, "/x/target/release/sp1-bench --prove"),
        ];
        let plan = plan_with(home, &lines, None);
        let skipped = |path: &str| planned(&plan, path).skipped.clone();
        let rustc = "in use by rustc (pid 70)";
        for path in [".cargo/registry/src", ".cargo/git/checkouts"] {
            let line = skipped(path).unwrap();
            assert!(line.ends_with(rustc), "{line}");
        }
        assert!(
            skipped(".gradle/caches")
                .unwrap()
                .ends_with("in use by java (pid 72)")
        );
        assert!(
            skipped(".sp1/circuits")
                .unwrap()
                .ends_with("in use by sp1-bench (pid 74)")
        );
        // npm running a script, and a VM's host agent, use none
        assert_eq!(skipped(".npm/_cacache"), None);
        assert_eq!(skipped("Library/Caches/lima"), None);
        assert_eq!(
            plan.bytes(),
            du(&home.join(".npm/_cacache")) + du(&home.join("Library/Caches/lima"))
        );
        // cross, between its containers
        let lines = [proc(75, 1, "cross build --target x86_64-unknown-linux-gnu")];
        let plan = plan_with(home, &lines, None);
        for path in [".cargo/registry/src", ".cargo/git/checkouts"] {
            let line = skipped_in(&plan, path);
            assert!(line.ends_with("in use by cross (pid 75)"), "{line}");
        }
        // o1js: a program whose arguments name it, or zkapp-cli
        put(&home.join("Library/Caches/o1js/srs-fp-65536"), 3000, new());
        let path = "Library/Caches/o1js";
        for (line, user) in [
            ("node /x/node_modules/o1js/dist/node/index.js", "index"),
            ("node /opt/homebrew/bin/zk deploy", "zk"),
        ] {
            let line = skipped_in(&plan_with(home, &[proc(76, 1, line)], None), path);
            assert!(
                line.ends_with(&format!("in use by {user} (pid 76)")),
                "{line}"
            );
        }
        let plan = plan_with(home, &[proc(76, 1, "node server.js")], None);
        assert!(planned(&plan, path).has_work());
        // Several users: the first, and how many more
        let lines = [
            proc(70, 1, "cargo build"),
            proc(71, 70, "rustc --crate-name a"),
            proc(72, 70, "rustc --crate-name b"),
        ];
        let plan = plan_with(home, &lines, None);
        let line = planned(&plan, ".cargo/registry/src")
            .skipped
            .clone()
            .unwrap();
        assert_eq!(
            line,
            "Skip ~/.cargo/registry/src: in use by cargo (pid 70 and 2 more)"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn each_shape_plans_what_it_removes() {
        let root = real(&scratch("caches-shapes"));
        let home = &root;
        let at = |path: &str| home.join(path);
        put(&at(".npm/_cacache/index-v5/a"), 5000, new());
        put(&at(".npm/_npx/aaa/node_modules/x/index.js"), 5000, new());
        put(&at(".npm/_npx/bbb/node_modules/y/index.js"), 5000, new());
        put(
            &at("Library/Caches/Homebrew/api/formula.jws.json"),
            5000,
            new(),
        );
        put(&at("Library/Caches/Homebrew/bootsnap/x"), 5000, new());
        put(&at("Library/Caches/Homebrew/.cleaned"), 0, new());
        put(
            &at("Library/Caches/Homebrew/downloads/abc--jq.tar.gz"),
            5000,
            new(),
        );
        link(
            Path::new("downloads/abc--jq.tar.gz"),
            &at("Library/Caches/Homebrew/jq--1.7"),
        );
        put(&at("Library/Caches/Homebrew/go_cache/x"), 5000, new());
        put(
            &at("Library/Caches/Homebrew/portable-ruby-3.4.4.arm64_big_sur.bottle.tar.gz"),
            5000,
            new(),
        );
        // What brew link moved aside, kept nowhere else, and a cache of brew's own
        put(&at("Library/Caches/Homebrew/Backup/jq/bin/jq"), 5000, new());
        put(
            &at("Library/Caches/Homebrew/descriptions.json"),
            5000,
            new(),
        );
        // Pulumi left an install's folder and a version that is no release
        put(
            &at(".pulumi/plugins/resource-aws-v9.0.0.tmp123456/bin"),
            5000,
            new(),
        );
        put(&at(".pulumi/plugins/resource-aws-v8.0/bin"), 5000, new());
        put(
            &at(".pulumi/plugins/resource-aws-v9.0.0-alpha.1.tmp123456/bin"),
            5000,
            new(),
        );
        for version in ["6.9.0", "6.10.0", "7.0.0-rc.1"] {
            put(
                &at(&format!(".pulumi/plugins/resource-aws-v{version}/bin")),
                5000,
                new(),
            );
        }
        put(&at(".pulumi/plugins/resource-aws-v7.0.0/bin"), 5000, new());
        put(&at(".pulumi/plugins/resource-aws-v6.9.0.lock"), 0, new());
        put(
            &at(".pulumi/plugins/resource-aws-v6.9.0.lastused"),
            10,
            new(),
        );
        put(&at(".pulumi/plugins/resource-aws-v6.9.0.partial"), 0, new());
        put(&at(".pulumi/plugins/resource-aws-v7.0.0.lock"), 0, new());
        put(
            &at(".pulumi/plugins/language-yaml-v1.39.2/bin"),
            5000,
            new(),
        );
        put(&at("Library/pnpm/store/v3/files/00/a"), 5000, new());
        put(&at("Library/pnpm/store/v10/files/00/a"), 5000, new());
        put(&at("Library/pnpm/store/v10/links/x"), 10, new());
        put(&at("Library/pnpm/store/v11/files/00/a"), 5000, new());
        put(&at("Library/Logs/old.log"), 5000, old());
        put(&at("Library/Logs/App/older.log"), 5000, old());
        put(&at("Library/Logs/App/new.log"), 5000, new());
        link(&at("Library/Logs/old.log"), &at("Library/Logs/link.log"));
        // Another link keeps its blocks: it frees nothing
        put(&at("Library/Logs/shared.log"), 5000, old());
        fs::hard_link(at("Library/Logs/shared.log"), at("shared.log")).unwrap();
        put(&at(".cache/node/corepack/lastKnownGood.json"), 100, new());
        put(
            &at(".cache/node/corepack/v1/pnpm/9.0.0/pnpm.cjs"),
            5000,
            new(),
        );
        let mcp = at(".npm/_npx/bbb/node_modules/.bin/mcp");
        let lines = [proc(80, 1, &format!("node {}", mcp.display()))];
        let plan = plan_with(home, &lines, None);
        assert_eq!(
            items(planned(&plan, ".npm/_cacache"), home),
            ["~/.npm/_cacache"]
        );
        let npx = planned(&plan, ".npm/_npx");
        assert_eq!(items(npx, home), ["~/.npm/_npx/aaa"]);
        assert_eq!(npx.kept, ["Keep ~/.npm/_npx/bbb: in use by mcp (pid 80)"]);
        let brew = planned(&plan, "Library/Caches/Homebrew");
        let found = items(brew, home);
        assert_eq!(
            found,
            [
                "~/Library/Caches/Homebrew/downloads",
                "~/Library/Caches/Homebrew/go_cache",
                "~/Library/Caches/Homebrew/jq--1.7",
                "~/Library/Caches/Homebrew/portable-ruby-3.4.4.arm64_big_sur.bottle.tar.gz",
            ]
        );
        assert_eq!(brew.subject, "4 entries in ~/Library/Caches/Homebrew");
        assert_eq!(brew.detail, "");
        // 7.0.0 is the newest; the release candidate ties with it and stays. The install's folder and
        // the version that is no release are no versions: both stay.
        let pulumi = planned(&plan, ".pulumi/plugins");
        assert_eq!(
            items(pulumi, home),
            [
                "~/.pulumi/plugins/resource-aws-v6.10.0",
                "~/.pulumi/plugins/resource-aws-v6.9.0",
                "~/.pulumi/plugins/resource-aws-v6.9.0.lastused",
                "~/.pulumi/plugins/resource-aws-v6.9.0.lock",
                "~/.pulumi/plugins/resource-aws-v6.9.0.partial",
            ]
        );
        assert_eq!(pulumi.subject, "2 older versions in ~/.pulumi/plugins");
        let pnpm = planned(&plan, "Library/pnpm/store");
        assert_eq!(items(pnpm, home), ["~/Library/pnpm/store/v3"]);
        assert_eq!(
            pnpm.kept,
            ["Keep ~/Library/pnpm/store/v10: installs link into it (pnpm's global virtual store)"]
        );
        assert_eq!(pnpm.subject, "v3 in ~/Library/pnpm/store");
        assert_eq!(pnpm.detail, ", the newest (v11) kept");
        let logs = planned(&plan, "Library/Logs");
        assert_eq!(
            items(logs, home),
            [
                "~/Library/Logs/App/older.log",
                "~/Library/Logs/old.log",
                "~/Library/Logs/shared.log"
            ]
        );
        assert_eq!(logs.subject, "3 files older than 30 days in ~/Library/Logs");
        let corepack = planned(&plan, ".cache/node/corepack");
        assert_eq!(items(corepack, home), ["~/.cache/node/corepack/v1"]);
        // Sizes are du's
        assert_eq!(
            planned(&plan, ".npm/_cacache").bytes(),
            du(&at(".npm/_cacache"))
        );
        let homebrew = du(&at("Library/Caches/Homebrew/downloads"))
            + du(&at("Library/Caches/Homebrew/go_cache"))
            + du(&at(
                "Library/Caches/Homebrew/portable-ruby-3.4.4.arm64_big_sur.bottle.tar.gz",
            ))
            + fs::symlink_metadata(at("Library/Caches/Homebrew/jq--1.7"))
                .unwrap()
                .blocks()
                * 512;
        assert_eq!(brew.bytes(), homebrew);
        assert_eq!(logs.bytes(), 2 * du(&at("Library/Logs/old.log")));
        // Nothing went
        assert!(at(".npm/_cacache/index-v5/a").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_removal_takes_what_was_planned_and_leaves_the_rest() {
        let root = real(&scratch("caches-remove"));
        let home = &root;
        let at = |path: &str| home.join(path);
        put(&at(".npm/_cacache/index-v5/a"), 5000, new());
        put(&at(".npm/_npx/aaa/node_modules/x/index.js"), 5000, new());
        put(&at(".npm/_npx/bbb/node_modules/y/index.js"), 5000, new());
        put(&at(".npm/_logs/debug.log"), 10, new());
        put(
            &at("Library/Caches/Homebrew/api/formula.jws.json"),
            5000,
            new(),
        );
        put(
            &at("Library/Caches/Homebrew/downloads/abc--jq.tar.gz"),
            5000,
            new(),
        );
        put(&at("Library/Logs/old.log"), 5000, old());
        put(&at("Library/Logs/new.log"), 5000, new());
        put(&at(".pulumi/plugins/resource-aws-v6.9.0/bin"), 5000, new());
        put(&at(".pulumi/plugins/resource-aws-v6.9.0.lock"), 0, new());
        put(&at(".pulumi/plugins/resource-aws-v7.10.0/bin"), 5000, new());
        // Go's module folders are read-only
        put(&at("go/pkg/mod/example.com/m@v1.0.0/go.mod"), 50, new());
        chmod(&at("go/pkg/mod/example.com/m@v1.0.0"), 0o555);
        chmod(&at("go/pkg/mod/example.com"), 0o555);
        put(&at("Library/pnpm/store/v3/files/00/a"), 5000, new());
        put(&at("Library/pnpm/store/v11/files/00/b"), 5000, new());
        let plan = plan_with(home, &[], None);
        let planned_bytes = plan.bytes();
        let v3 = planned(&plan, "Library/pnpm/store").bytes();
        // pnpm made the older generation a global virtual store since the preview
        put(&at("Library/pnpm/store/v3/links/x"), 10, new());
        // A process started since the preview runs from bbb
        let bbb = at(".npm/_npx/bbb/node_modules/y/index.js");
        let now = [proc(81, 1, &format!("node {}", bbb.display()))].join("\n");
        let mut outcome = Outcome::default();
        execute(&plan, || Ok(now), &mut outcome);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.in_use, 2);
        assert_eq!(outcome.caches.count, 6);
        assert_eq!(
            outcome.caches.bytes,
            planned_bytes - du(&at(".npm/_npx/bbb")) - v3
        );
        let left: Vec<String> = listing(home).iter().map(|path| tilde(path, home)).collect();
        let expected = [
            "~/.npm",
            "~/.npm/_logs",
            "~/.npm/_logs/debug.log",
            "~/.npm/_npx",
            "~/.npm/_npx/bbb",
            "~/.npm/_npx/bbb/node_modules",
            "~/.npm/_npx/bbb/node_modules/y",
            "~/.npm/_npx/bbb/node_modules/y/index.js",
            "~/.pulumi",
            "~/.pulumi/plugins",
            "~/.pulumi/plugins/resource-aws-v7.10.0",
            "~/.pulumi/plugins/resource-aws-v7.10.0/bin",
            "~/Library",
            "~/Library/Caches",
            "~/Library/Caches/Homebrew",
            "~/Library/Caches/Homebrew/api",
            "~/Library/Caches/Homebrew/api/formula.jws.json",
            "~/Library/Logs",
            "~/Library/Logs/new.log",
            "~/Library/pnpm",
            "~/Library/pnpm/store",
            "~/Library/pnpm/store/v11",
            "~/Library/pnpm/store/v11/files",
            "~/Library/pnpm/store/v11/files/00",
            "~/Library/pnpm/store/v11/files/00/b",
            "~/Library/pnpm/store/v3",
            "~/Library/pnpm/store/v3/files",
            "~/Library/pnpm/store/v3/files/00",
            "~/Library/pnpm/store/v3/files/00/a",
            "~/Library/pnpm/store/v3/links",
            "~/Library/pnpm/store/v3/links/x",
            "~/go",
            "~/go/pkg",
        ];
        assert_eq!(left, expected);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_link_another_volume_or_a_swap_is_never_followed() {
        let root = real(&scratch("caches-links"));
        let home = root.join("home");
        let outside = root.join("outside");
        put(&outside.join("keep/a"), 5000, new());
        put(&outside.join("Caches/pip/b"), 5000, new());
        // A cache that is a link, one below a linked folder, and a link inside a cache
        fs::create_dir_all(home.join(".npm")).unwrap();
        link(&outside.join("keep"), &home.join(".npm/_cacache"));
        fs::create_dir_all(home.join("Library")).unwrap();
        link(&outside.join("Caches"), &home.join("Library/Caches"));
        put(&home.join(".gradle/caches/x"), 5000, new());
        link(&outside.join("keep"), &home.join(".gradle/caches/out"));
        let plan = plan_with(&home, &[], None);
        let skipped = |path: &str| planned(&plan, path).skipped.clone().unwrap();
        assert_eq!(
            skipped(".npm/_cacache"),
            "Skip ~/.npm/_cacache: a symbolic link, never followed"
        );
        assert_eq!(
            skipped("Library/Caches/pip"),
            "Skip ~/Library/Caches/pip: a folder above it is a symbolic link"
        );
        // The link inside counts its own blocks only
        let gradle = planned(&plan, ".gradle/caches");
        assert_eq!(gradle.bytes(), du(&home.join(".gradle/caches")));
        // Replaced after the preview: left alone
        let before = listing(&root);
        fs::rename(home.join(".gradle/caches"), home.join(".gradle/moved")).unwrap();
        fs::create_dir(home.join(".gradle/caches")).unwrap();
        let mut outcome = Outcome::default();
        execute(&plan, || Ok(String::new()), &mut outcome);
        assert_eq!(outcome.skipped, 1);
        assert_eq!(outcome.caches.count, 0);
        assert!(home.join(".gradle/caches").is_dir());
        assert!(home.join(".gradle/moved/x").exists());
        assert!(outside.join("keep/a").exists());
        assert!(outside.join("Caches/pip/b").exists());
        assert_eq!(before.len() + 1, listing(&root).len());
        // On another device: planned as such, never sized
        let context = Context {
            home: &home,
            dev: u64::MAX,
            procs: &[],
            cutoff: cutoff(),
            path_var: None,
            euid: 1,
            root: false,
        };
        let mut warnings = 0;
        let gradle_cache = CACHES
            .iter()
            .find(|cache| cache.path == ".gradle/caches")
            .unwrap();
        let other = plan_cache(gradle_cache, &context, &mut warnings).unwrap();
        assert_eq!(
            other.skipped.unwrap(),
            "Skip ~/.gradle/caches: on another volume"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_hard_link_out_of_a_cache_frees_nothing() {
        let root = real(&scratch("caches-hard-link"));
        let home = &root;
        put(
            &home.join("Library/pnpm/store/v3/files/00/a"),
            50_000,
            new(),
        );
        put(
            &home.join("Library/pnpm/store/v3/files/00/b"),
            50_000,
            new(),
        );
        put(&home.join("Library/pnpm/store/v11/files/00/c"), 5000, new());
        // A project's node_modules holds a link to a, so it stays allocated
        put(&home.join("project/package.json"), 10, new());
        fs::create_dir_all(home.join("project/node_modules")).unwrap();
        fs::hard_link(
            home.join("Library/pnpm/store/v3/files/00/a"),
            home.join("project/node_modules/a"),
        )
        .unwrap();
        let plan = plan_with(home, &[], None);
        let shared = fs::metadata(home.join("project/node_modules/a"))
            .unwrap()
            .blocks()
            * 512;
        let v3 = du(&home.join("Library/pnpm/store/v3"));
        assert_eq!(planned(&plan, "Library/pnpm/store").bytes(), v3 - shared);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_editor_removes_its_obsolete_versions_itself_while_it_runs() {
        let root = real(&scratch("caches-editor"));
        let home = &root;
        let extensions = home.join(".cursor/extensions");
        for name in [
            "a.b-1.0.0",
            "a.b-1.1.0",
            "c.d-2.0.0-darwin-arm64",
            "c.d-2.1.0-darwin-arm64",
        ] {
            put(&extensions.join(name).join("package.json"), 5000, new());
        }
        let list =
            r#"{"a.b-1.0.0":true, "c.d-2.0.0-darwin-arm64" : true,"gone-1.0.0":true,"../x":true}"#;
        fs::write(extensions.join(".obsolete"), list).unwrap();
        assert_eq!(
            obsolete_names(list),
            ["a.b-1.0.0", "c.d-2.0.0-darwin-arm64", "gone-1.0.0"]
        );
        assert_eq!(obsolete_names(r#"{"a\"b":true}"#), ["a\"b"]);
        let running = [proc(
            82,
            1,
            "/Applications/Cursor.app/Contents/MacOS/Cursor",
        )];
        let plan = plan_with(home, &running, None);
        let cursor = planned(&plan, ".cursor/extensions");
        let bytes =
            du(&extensions.join("a.b-1.0.0")) + du(&extensions.join("c.d-2.0.0-darwin-arm64"));
        let expected = format!(
            "Keep 2 older extension versions in ~/.cursor/extensions ({}): Cursor is running; it deletes them as it starts",
            format_size(bytes)
        );
        assert_eq!(cursor.skipped.as_deref(), Some(expected.as_str()));
        assert_eq!(plan.bytes(), 0);
        // Quit, with a process still running from one version
        let from = extensions.join("c.d-2.0.0-darwin-arm64/server.js");
        let lines = [proc(83, 1, &format!("node {}", from.display()))];
        let plan = plan_with(home, &lines, None);
        let cursor = planned(&plan, ".cursor/extensions");
        assert_eq!(items(cursor, home), ["~/.cursor/extensions/a.b-1.0.0"]);
        let kept = "Keep ~/.cursor/extensions/c.d-2.0.0-darwin-arm64: in use by server (pid 83)";
        assert_eq!(cursor.kept, [kept]);
        // Started again before the removal: nothing goes. The version in use at the preview counts
        // too.
        let mut outcome = Outcome::default();
        execute(&plan, || Ok(running.join("\n")), &mut outcome);
        assert_eq!(outcome.in_use, 2);
        assert!(extensions.join("a.b-1.0.0").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn without_home_or_ps_no_cache_is_planned() {
        let root = real(&scratch("caches-no-ps"));
        put(&root.join(".npm/_cacache/a"), 5000, new());
        let asked = std::cell::Cell::new(false);
        let plan_no_home = plan(
            Err(NoHome::Unset),
            || {
                asked.set(true);
                Ok(String::new())
            },
            None,
            cutoff(),
        );
        assert!(!asked.get());
        assert_eq!(
            plan_no_home.note.as_deref(),
            Some("Home caches skipped: HOME is not set")
        );
        // A cleared environment is no problem
        assert_eq!(plan_no_home.warnings, 0);
        assert!(!plan_no_home.has_work());
        // A HOME that cannot be used is
        let unusable = plan(
            Err(NoHome::Unusable(
                "HOME is not an absolute path: home".to_string(),
            )),
            || {
                asked.set(true);
                Ok(String::new())
            },
            None,
            cutoff(),
        );
        assert!(!asked.get());
        assert_eq!(
            unusable.note.as_deref(),
            Some("Home caches skipped: HOME is not an absolute path: home")
        );
        assert_eq!(unusable.warnings, 1);
        assert!(!unusable.has_work());
        let failed = plan(
            found(&root),
            || Err("ps not found".to_string()),
            None,
            cutoff(),
        );
        assert_eq!(
            failed.note.as_deref(),
            Some("Home caches skipped: cannot tell which programs use them: ps not found")
        );
        assert_eq!(failed.warnings, 1);
        assert!(!failed.has_work());
        // ps failing before the removal leaves everything
        let plan = plan_with(&root, &[], None);
        assert!(plan.has_work());
        let mut outcome = Outcome::default();
        execute(&plan, || Err("ps failed".to_string()), &mut outcome);
        assert_eq!(outcome.warnings, 1);
        assert!(root.join(".npm/_cacache/a").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_command_runs_only_when_its_tool_is_on_path() {
        let root = real(&scratch("caches-command"));
        let home = root.join("home");
        put(&home.join(".cache/uv/a"), 5000, new());
        let bin = root.join("bin");
        put(&bin.join("uv"), 10, new());
        let path_var = std::env::join_paths([Path::new("relative"), &bin]).unwrap();
        // Not executable yet
        let plan = plan_with(&home, &[], Some(&path_var));
        assert!(
            plan.caches
                .iter()
                .all(|planned| planned.cache.path != ".cache/uv")
        );
        chmod(&bin.join("uv"), 0o755);
        // Reached only through a relative folder, which depends on where mclean runs: not used
        let cwd = std::env::current_dir().unwrap();
        let up = "../".repeat(cwd.components().count() - 1);
        let relative = PathBuf::from(up).join(bin.strip_prefix("/").unwrap());
        assert!(relative.join("uv").is_file());
        let plan = plan_with(&home, &[], Some(relative.as_os_str()));
        assert!(
            plan.caches
                .iter()
                .all(|planned| planned.cache.path != ".cache/uv")
        );
        let plan = plan_with(&home, &[], Some(&path_var));
        let uv = planned(&plan, ".cache/uv");
        assert!(uv.has_work());
        let dir = home.join(".cache/uv").display().to_string();
        let (tool, args) = uv.command(&dir).unwrap();
        assert_eq!(tool, "uv");
        assert_eq!(args, ["cache", "prune", "--cache-dir", dir.as_str()]);
        assert_eq!(plan.bytes(), 0);
        let busy = plan_with(&home, &[proc(84, 1, "uv pip install x")], Some(&path_var));
        let line = planned(&busy, ".cache/uv").skipped.clone().unwrap();
        assert_eq!(line, "Skip ~/.cache/uv: in use by uv (pid 84)");
        // Run as root in another user's cache, never; in root's own, as its owner or as another
        // user who is not root, as any other. The cache's owner stands for root here.
        let owner = fs::symlink_metadata(home.join(".cache/uv")).unwrap().uid();
        let as_user = |euid: u32, root: bool| {
            let ps = || Ok(String::new());
            plan_as(found(&home), ps, Some(&path_var), cutoff(), euid, root)
        };
        let plan = as_user(owner.wrapping_add(1), true);
        let uv = planned(&plan, ".cache/uv");
        let line = "Skip ~/.cache/uv: run as root, uv could leave files in it that its owner cannot change";
        assert_eq!(uv.skipped.as_deref(), Some(line));
        assert!(!uv.has_work() && uv.in_use == 0);
        for (euid, root) in [
            (owner, true),
            (owner, false),
            (owner.wrapping_add(1), false),
        ] {
            let plan = as_user(euid, root);
            assert!(planned(&plan, ".cache/uv").has_work(), "{euid} {root}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn what_an_interrupted_run_left_goes_next_time() {
        let root = real(&scratch("caches-leftover"));
        let home = &root;
        put(
            &home.join(".npm/.mclean-removing-77-0/index-v5/a"),
            5000,
            new(),
        );
        put(
            &home.join(".npm/.mclean-removing-78-0/index-v5/a"),
            5000,
            new(),
        );
        put(&home.join(".npm/_npx/.mclean-removing-77-1/x"), 5000, new());
        put(&home.join(".npm/.mclean-removing-x/y"), 5000, new());
        // Left by a run started after the preview's ps, and by one whose pid another program has
        // by the removal
        for pid in [79, 80] {
            put(
                &home.join(format!(".npm/.mclean-removing-{pid}-0/index-v5/a")),
                5000,
                new(),
            );
        }
        // pid 78 is an mclean still running
        let plan = plan_with(home, &[proc(78, 1, "/Users/me/.cargo/bin/mclean -y")], None);
        let left: Vec<String> = plan
            .caches
            .iter()
            .filter(|planned| std::ptr::eq(planned.cache, &LEFTOVER))
            .map(|planned| planned.subject.clone())
            .collect();
        assert_eq!(
            left,
            [
                "~/.npm/.mclean-removing-77-0",
                "~/.npm/.mclean-removing-79-0",
                "~/.npm/.mclean-removing-80-0",
                "~/.npm/_npx/.mclean-removing-77-1"
            ]
        );
        let leftovers: u64 = plan
            .caches
            .iter()
            .filter(|planned| planned.subject.contains("-77-") || planned.subject.contains("-80-"))
            .map(Planned::bytes)
            .sum();
        // npx's folder sees it as no package of its own
        assert!(
            plan.caches
                .iter()
                .all(|planned| planned.cache.path != ".npm/_npx")
        );
        // pid 79 runs as mclean now: it is deleting its own, which counts as left alone. pid 80
        // runs as another program.
        let mut outcome = Outcome::default();
        let running = [proc(79, 1, "mclean"), proc(80, 1, "/usr/bin/vim")].join("\n");
        execute(&plan, || Ok(running), &mut outcome);
        let left = [
            ".mclean-removing-78-0",
            ".mclean-removing-79-0",
            ".mclean-removing-x",
            "_npx",
        ];
        let names = |dir: &Path| -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&home.join(".npm")), left);
        assert!(names(&home.join(".npm/_npx")).is_empty());
        assert!(outcome.failures.is_empty() && outcome.skipped == 0);
        assert_eq!(outcome.caches.bytes, leftovers);
        assert_eq!(outcome.in_use, 1);
        assert_eq!(aside_pid(OsStr::new(".mclean-removing-12-3")), Some(12));
        assert_eq!(aside_pid(OsStr::new(".mclean-removing-12")), None);
        fs::remove_dir_all(root).unwrap();
    }

    // A file with the user immutable flag: neither its owner nor rm can delete it
    #[cfg(target_os = "macos")]
    fn chflags(flags: &str, path: &Path) {
        let status = Command::new("/usr/bin/chflags")
            .arg(flags)
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_folder_is_renamed_aside_before_it_is_deleted() {
        let root = real(&scratch("caches-aside"));
        let home = &root;
        put(&home.join(".npm/_cacache/content/a"), 5000, new());
        put(&home.join(".npm/_cacache/content/stuck"), 5000, new());
        let plan = plan_with(home, &[], None);
        let item = &planned(&plan, ".npm/_cacache").items[0];
        chflags("uchg", &home.join(".npm/_cacache/content/stuck"));
        let mut outcome = Outcome::default();
        let Moved::Aside(moved) = move_aside(item, home, &mut outcome) else {
            panic!("not set aside");
        };
        // npm finds no cache at all, from the first pass on
        assert!(!home.join(".npm/_cacache").exists());
        assert!(moved.join("content/a").exists());
        let freed = delete_aside(&moved, item, &mut outcome);
        // What is left is aside, named in the failure
        let aside: Vec<PathBuf> = listing(&home.join(".npm"))
            .into_iter()
            .filter(|path| path.parent() == Some(&home.join(".npm")))
            .collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        let name = aside[0].file_name().unwrap();
        assert_eq!(aside_pid(name), Some(std::process::id()));
        assert_eq!(outcome.failures.len(), 1);
        assert!(outcome.failures[0].contains(&aside[0].display().to_string()));
        assert!(freed.is_some_and(|bytes| bytes > 0 && bytes < item.size));
        // The next run deletes it once it can: this pid is no mclean in the next run's ps
        chflags("nouchg", &aside[0].join("content/stuck"));
        let plan = plan_with(home, &[], None);
        let left = plan
            .caches
            .iter()
            .find(|planned| std::ptr::eq(planned.cache, &LEFTOVER))
            .unwrap();
        assert_eq!(left.root, aside[0]);
        let mut outcome = Outcome::default();
        execute(&plan, || Ok(String::new()), &mut outcome);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert!(listing(&home.join(".npm")).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn versions_and_generations_compare_by_number() {
        let chatgpt = "openai.chatgpt-26.1215.61830-darwin-arm64";
        assert_eq!(
            name_and_version(chatgpt, "-"),
            Some(("openai.chatgpt", "26.1215.61830"))
        );
        assert_eq!(
            plugin_version("resource-aws-native-v1.79.0"),
            Some(("resource-aws-native", "1.79.0"))
        );
        // A pre-release ties with its release; an install's folder and a version that is not three
        // numbers are none
        assert_eq!(
            plugin_version("resource-aws-v7.0.0-alpha.1"),
            Some(("resource-aws", "7.0.0"))
        );
        assert_eq!(plugin_version("resource-aws-v7.0.0.tmp123456"), None);
        assert_eq!(plugin_version("resource-aws-v7.0"), None);
        assert_eq!(plugin_version("resource-aws-v7.0.0.lock"), None);
        assert_eq!(plugin_version("resource-aws-v7..0"), None);
        assert!(version_key("7.10.0") > version_key("7.9.0"));
        assert_eq!(generation("v10"), Some(10));
        assert_eq!(generation("v"), None);
        assert_eq!(generation("v1x"), None);
        assert_eq!(generation("links"), None);
        assert_eq!(listed(&["a"]), "a");
        assert_eq!(listed(&["a", "b", "c"]), "a, b and c");
        assert_eq!(count(1, "file", "files"), "1 file");
    }

    #[test]
    fn a_pattern_matches_a_whole_name() {
        assert!(glob(b"*--*", b"jq--1.7.1"));
        assert!(!glob(b"*--*", b"jq-1.7.1"));
        assert!(glob(
            b"portable-ruby-*",
            b"portable-ruby-3.4.4.arm64_big_sur.bottle.tar.gz"
        ));
        assert!(glob(b"*_cache", b"go_cache"));
        assert!(!glob(b"*_cache", b"go_cache.json"));
        assert!(glob(b"downloads", b"downloads"));
        assert!(!glob(b"downloads", b"downloads2"));
        assert!(!glob(b"downloads", b"download"));
        assert!(glob(b"a*b*c", b"aXbYbZc"));
        assert!(!glob(b"a*b*c", b"aXbYbZ"));
        assert!(glob(b"*", b""));
        assert!(!glob(b"", b"a"));
    }

    #[test]
    fn a_folder_holding_a_cache_counts_named_whole() {
        let home = Path::new("/Users/me");
        let src = home.join(".cargo/registry/src");
        let holds = |args: &str| names_holder(args, &src, home);
        // cross mounts the Cargo home into its container, where cargo runs out of ps's sight
        assert!(holds(
            "docker run --rm -v /Users/me/.cargo:/Users/me/.cargo:z img"
        ));
        assert!(holds("docker run -v /Users/me/.cargo/registry:/x img"));
        assert!(holds(
            "docker run --mount=type=bind,source=/Users/me/.cargo,target=/c img"
        ));
        assert!(holds("x '/Users/me/.cargo/'"));
        assert!(holds("x /Users/me/.cargo"));
        // A program in it, another folder in it, or a longer name is no such folder
        assert!(!holds("/Users/me/.cargo/bin/just build"));
        assert!(!holds("tail -f /Users/me/.cargo/registry/index/x"));
        assert!(!holds("x /Users/me/.cargo-old"));
        // Neither is the home folder, nor the cache itself, which names_path tells
        assert!(!holds("docker run -v /Users/me:/Users/me img"));
        assert!(!holds("x /Users/me/.cargo/registry/src"));
        assert!(!names_holder("x /tmp", Path::new("/tmp/a/b"), home));
        // So such a process keeps the caches below that folder
        let lines = [proc(
            10,
            1,
            "docker run --rm -v /Users/me/.cargo:/cargo img cargo build",
        )];
        let running = procs(&lines, home);
        let cargo = CACHES
            .iter()
            .find(|cache| cache.path == ".cargo/registry/src")
            .unwrap();
        assert_eq!(
            busy(cargo, &src, home, &running).as_deref(),
            Some("in use by docker (pid 10)")
        );
        let npx = home.join(".npm/_npx/abc");
        assert!(item_users(&npx, home, &running).is_empty());
        let mounted = [proc(11, 1, "docker run -v /Users/me/.npm/_npx:/n img")];
        assert_eq!(item_users(&npx, home, &procs(&mounted, home)).len(), 1);
    }

    #[test]
    fn npm_init_runs_a_package_as_npx_does() {
        let home = Path::new("/Users/me");
        let lines = [
            proc(10, 1, "npm create vite@latest"),
            proc(11, 1, "npm init next-app"),
            proc(12, 1, "npm innit x"),
            proc(13, 1, "npm x cowsay"),
            proc(14, 1, "npm exec --yes -- tsx"),
            proc(15, 1, "npm create next-app"),
            proc(
                16,
                15,
                "node /Users/me/.npm/_npx/abc/node_modules/.bin/create-next-app",
            ),
        ];
        let expected = [
            (10, "npx"),
            (11, "npx"),
            (12, "npx"),
            (13, "npx"),
            (14, "npx"),
            (15, "npx package"),
            (16, "create-next-app"),
        ];
        let expected: Vec<(u32, String)> = expected
            .iter()
            .map(|(pid, program)| (*pid, (*program).to_string()))
            .collect();
        assert_eq!(programs(&lines, home), expected);
    }

    #[test]
    fn paths_through_home_as_given_are_read_as_its_real_path() {
        let (alias, real) = ("/Users/me", "/Volumes/Data/Users/me");
        assert_eq!(
            unalias("node /Users/me/.npm/_npx/a/x.js", alias, real),
            "node /Volumes/Data/Users/me/.npm/_npx/a/x.js"
        );
        // The real path holds the alias: it stays as it is
        assert_eq!(
            unalias("node /Volumes/Data/Users/me/x", alias, real),
            "node /Volumes/Data/Users/me/x"
        );
        // Only whole paths, after a separator
        assert_eq!(
            unalias("x /Users/meg/y /tmp/Users/me/y /Users/me", alias, real),
            "x /Users/meg/y /tmp/Users/me/y /Volumes/Data/Users/me"
        );
        assert_eq!(
            unalias(
                "x --dir=/Users/me/y -v /Users/me:/c '/Users/me/z' \"/Users/me\"",
                alias,
                real
            ),
            "x --dir=/Volumes/Data/Users/me/y -v /Volumes/Data/Users/me:/c '/Volumes/Data/Users/me/z' \"/Volumes/Data/Users/me\""
        );
        assert_eq!(
            unalias("/Users/me/x", alias, real),
            "/Volumes/Data/Users/me/x"
        );
        assert!(matches!(
            unaliased("x", None, Path::new(real)),
            Cow::Borrowed("x")
        ));
    }

    #[test]
    fn home_is_the_real_folder_home_names() {
        let root = real(&scratch("caches-home"));
        let home = root.join("real-home");
        put(&home.join(".gradle/caches/x"), 5000, new());
        let given = root.join("home");
        link(&home, &given);
        // HOME through a link: the real folder, and HOME as programs show it
        let found = home_at(Some(given.clone().into_os_string())).unwrap();
        assert_eq!(found.path, home);
        assert_eq!(found.alias.as_deref(), given.to_str());
        // A process names the cache through HOME as given
        let lines = [proc(
            10,
            1,
            &format!("tail -f {}/.gradle/caches/x", given.display()),
        )];
        let output = lines.join("\n");
        let busy = plan(Ok(found), || Ok(output), None, cutoff());
        let line = planned(&busy, ".gradle/caches").skipped.clone().unwrap();
        assert_eq!(line, "Skip ~/.gradle/caches: in use by tail (pid 10)");
        // Started after the preview: the second ps reads it the same way
        let found = home_at(Some(given.clone().into_os_string())).unwrap();
        let free = plan(Ok(found), || Ok(String::new()), None, cutoff());
        assert!(planned(&free, ".gradle/caches").has_work());
        let mut outcome = Outcome::default();
        execute(&free, || Ok(lines.join("\n")), &mut outcome);
        assert_eq!(outcome.in_use, 1);
        assert!(home.join(".gradle/caches/x").exists());
        // Written untidily, the real folder has no alias
        let untidy = format!("{}/./", home.display());
        assert_eq!(home_at(Some(untidy.into())).unwrap().alias, None);
        // Unset or empty: no warning; relative, missing, a file or unreadable: why
        assert!(matches!(home_at(None), Err(NoHome::Unset)));
        assert!(matches!(home_at(Some(OsString::new())), Err(NoHome::Unset)));
        let why = |given: &Path| match home_at(Some(given.as_os_str().to_owned())) {
            Err(NoHome::Unusable(why)) => why,
            other => panic!("{other:?}"),
        };
        assert_eq!(why(Path::new("home")), "HOME is not an absolute path: home");
        let file = root.join("file");
        put(&file, 10, new());
        for unusable in [root.join("missing"), file] {
            let line = why(&unusable);
            let start = format!("cannot read the home folder {}: ", unusable.display());
            assert!(line.starts_with(&start), "{line}");
        }
        // As root, or where modes are not enforced, the folder stays readable
        chmod(&home, 0o000);
        let denied = fs::read_dir(&home).is_err();
        let found = home_at(Some(home.as_os_str().to_owned()));
        chmod(&home, 0o755);
        match found {
            Err(NoHome::Unusable(line)) => assert!(line.contains("ermission denied"), "{line}"),
            other => assert!(!denied && other.is_ok(), "{other:?}"),
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corepack_stays_while_npm_runs() {
        let root = real(&scratch("caches-corepack"));
        let home = &root;
        put(
            &home.join(".cache/node/corepack/v1/npm/11.0.0/bin/npm-cli.js"),
            5000,
            new(),
        );
        put(
            &home.join(".cache/node/corepack/lastKnownGood.json"),
            100,
            new(),
        );
        // npm that Corepack manages shows only its own title, even running a script
        for (args, program) in [("npm run dev", "npm script"), ("npx tsc", "npx")] {
            let plan = plan_with(home, &[proc(10, 1, args)], None);
            let line = planned(&plan, ".cache/node/corepack")
                .skipped
                .clone()
                .unwrap();
            assert_eq!(
                line,
                format!("Skip ~/.cache/node/corepack: in use by {program} (pid 10)")
            );
        }
        let plan = plan_with(home, &[], None);
        let corepack = planned(&plan, ".cache/node/corepack");
        assert_eq!(items(corepack, home), ["~/.cache/node/corepack/v1"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn every_folder_is_set_aside_before_any_is_deleted() {
        let root = real(&scratch("caches-two-passes"));
        let home = &root;
        let at = |path: &str| home.join(path);
        put(&at(".npm/_cacache/index-v5/a"), 5000, new());
        put(&at(".npm/_npx/aaa/x"), 5000, new());
        put(&at(".gradle/caches/x"), 5000, new());
        put(&at("Library/Logs/old.log"), 5000, old());
        let plan = plan_with(home, &[], None);
        let mut outcome = Outcome::default();
        let mut cleaned = vec![false; plan.caches.len()];
        let (pending, commands) = set_aside(&plan, home, &[], &mut cleaned, &mut outcome);
        assert!(commands.is_empty());
        // After the first pass no cache is where it was and nothing is deleted yet; an old file waits
        for path in [".npm/_cacache", ".npm/_npx/aaa", ".gradle/caches"] {
            assert!(!at(path).exists(), "{path}");
        }
        assert!(at("Library/Logs/old.log").exists());
        let asides: Vec<&PathBuf> = pending
            .iter()
            .filter_map(|(_, pending)| match pending {
                Pending::Aside(aside, _) => Some(aside),
                Pending::Old(_) => None,
            })
            .collect();
        assert_eq!(asides.len(), 3);
        for aside in &asides {
            assert!(aside.is_dir(), "{}", aside.display());
            assert!(is_aside(aside.file_name().unwrap()));
        }
        assert_eq!(outcome.caches.bytes, 0);
        // The second pass deletes them
        delete(&pending, home, &mut cleaned, &mut outcome);
        assert!(asides.iter().all(|aside| !aside.exists()));
        assert!(!at("Library/Logs/old.log").exists());
        assert_eq!(outcome.caches.bytes, plan.bytes());
        assert!(cleaned.iter().all(|&done| done));
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_name_set_aside_is_never_one_that_exists() {
        let root = real(&scratch("caches-aside-names"));
        let pid = std::process::id();
        // An earlier process with this pid left folders under the next names
        let from = ASIDE_COUNT.load(Ordering::Relaxed);
        for number in from..from + 50 {
            put(&root.join(format!("{ASIDE}{pid}-{number}/x")), 10, new());
        }
        let aside = aside_path(&root.join("cache"));
        assert!(fs::symlink_metadata(&aside).is_err(), "{}", aside.display());
        assert_eq!(aside.parent(), Some(root.as_path()));
        assert_eq!(aside_pid(aside.file_name().unwrap()), Some(pid));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_file_changed_since_the_preview_stays() {
        let root = real(&scratch("caches-files-changed"));
        let home = &root;
        let at = |path: &str| home.join(path);
        for log in ["rewritten.log", "swapped.log", "old.log"] {
            put(&at(&format!("Library/Logs/{log}")), 5000, old());
        }
        put(&at(".pulumi/plugins/resource-aws-v6.9.0/bin"), 5000, new());
        put(&at(".pulumi/plugins/resource-aws-v6.9.0.lock"), 0, new());
        put(&at(".pulumi/plugins/resource-aws-v7.0.0/bin"), 5000, new());
        let plan = plan_with(home, &[], None);
        // Written to since the preview: no longer old
        put(&at("Library/Logs/rewritten.log"), 5000, new());
        // Replaced by another file of that name, made before the planned one goes, so no inode
        // number can be reused: not the file planned. Nor is the plugin's lock.
        let replace = |path: &str, mtime: SystemTime| {
            let new_file = at(&format!("{path}.new"));
            put(&new_file, 10, mtime);
            fs::rename(&new_file, at(path)).unwrap();
        };
        replace("Library/Logs/swapped.log", old());
        replace(".pulumi/plugins/resource-aws-v6.9.0.lock", new());
        let mut outcome = Outcome::default();
        execute(&plan, || Ok(String::new()), &mut outcome);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.skipped, 3);
        for kept in [
            "Library/Logs/rewritten.log",
            "Library/Logs/swapped.log",
            ".pulumi/plugins/resource-aws-v6.9.0.lock",
        ] {
            assert!(at(kept).exists(), "{kept}");
        }
        assert!(!at("Library/Logs/old.log").exists());
        assert!(!at(".pulumi/plugins/resource-aws-v6.9.0").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_cache_reached_through_a_link_since_the_preview_stays() {
        let root = real(&scratch("caches-parent-link"));
        let home = &root;
        put(&home.join(".gradle/caches/x"), 5000, new());
        let plan = plan_with(home, &[], None);
        // ~/.gradle moved, and a link to it put in its place: the planned folder, through a link
        fs::rename(home.join(".gradle"), home.join("gradle-moved")).unwrap();
        link(&home.join("gradle-moved"), &home.join(".gradle"));
        let mut outcome = Outcome::default();
        execute(&plan, || Ok(String::new()), &mut outcome);
        assert_eq!((outcome.skipped, outcome.caches.count), (1, 0));
        assert!(home.join("gradle-moved/caches/x").exists());
        let names: Vec<PathBuf> = listing(&home.join("gradle-moved"));
        assert!(
            names
                .iter()
                .all(|path| !is_aside(path.file_name().unwrap())),
            "{names:?}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_space_in_the_home_folder_keeps_the_names_of_programs_below_it() {
        let home = Path::new("/Volumes/Data Drive/Users/me");
        let lines = [
            proc(
                10,
                1,
                "/Volumes/Data Drive/Users/me/.rustup/toolchains/stable-aarch64-apple-darwin/bin/cargo build",
            ),
            proc(
                11,
                1,
                "/Volumes/Data Drive/Users/me/.nvm/versions/node/v22.1.0/bin/node /Volumes/Data Drive/Users/me/.nvm/versions/node/v22.1.0/bin/pnpm install",
            ),
            proc(12, 1, "/Volumes/Data Drive/Users/me/.cargo/bin/mclean -y"),
        ];
        let expected = [(10, "cargo"), (11, "pnpm"), (12, "mclean")];
        let expected: Vec<(u32, String)> = expected
            .iter()
            .map(|(pid, program)| (*pid, (*program).to_string()))
            .collect();
        assert_eq!(programs(&lines, home), expected);
        // Through HOME as given, a link to that folder
        let output = proc(10, 1, "/Users/me/.cargo/bin/cargo build");
        let read = processes(&unaliased(&output, Some("/Users/me"), home), 1, home);
        assert_eq!(read[0].program, "cargo");
        // A " -" in its path is no option: an editor installed below it runs, a command that
        // names the editor's path after an option does not. Below the home folder the path counts
        // as one word, so a word of it that reads as an option ("-SSD") is none either.
        let cursor = CACHES
            .iter()
            .find(|cache| cache.path == ".cursor/extensions")
            .unwrap();
        let busy_with = |home: &Path, line: &str| {
            let procs = procs(&[proc(13, 1, line)], home);
            busy(cursor, &home.join(cursor.path), home, &procs)
        };
        for home in [
            "/Volumes/Work - SSD/Users/me",
            "/Volumes/Work -SSD Drive/Users/me",
        ] {
            let home = Path::new(home);
            let editor = format!(
                "{}/Applications/Cursor.app/Contents/MacOS/Cursor",
                home.display()
            );
            assert!(busy_with(home, &editor).is_some(), "{editor}");
            let shell = format!("/bin/zsh -c ls {editor}");
            assert_eq!(busy_with(home, &shell), None, "{shell}");
        }
        // A lone " - " is none outside the home folder either: the volume's own Applications, or
        // a folder of /Applications
        let home = Path::new("/Volumes/Work - SSD/Users/me");
        for editor in [
            "/Volumes/Work - SSD/Applications/Cursor.app/Contents/MacOS/Cursor",
            "/Applications/Dev - Tools/Cursor.app/Contents/Frameworks/Cursor Helper (Plugin).app/Contents/MacOS/Cursor Helper (Plugin) --type=utility",
        ] {
            assert!(busy_with(home, editor).is_some(), "{editor}");
        }
        assert_eq!(
            busy_with(home, "-zsh -c ls /Applications/Cursor.app/Contents/"),
            None
        );
    }

    #[test]
    fn an_editor_in_a_folder_whose_name_reads_as_an_option_runs() {
        // The path up to the app's Contents is a folder on disk: the editor runs from it, even
        // with a word before it that starts with -
        let root = real(&scratch("caches-app-folder"));
        let home = root.join("home");
        let cursor = CACHES
            .iter()
            .find(|cache| cache.path == ".cursor/extensions")
            .unwrap();
        let busy_with = |line: &str| {
            let procs = procs(&[proc(13, 1, line)], &home);
            busy(cursor, &home.join(cursor.path), &home, &procs)
        };
        for folder in ["Work -SSD", "Backup -- 2024"] {
            let app = root.join(folder).join("Applications/Cursor.app");
            fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
            let app = app.display();
            for line in [
                format!("{app}/Contents/MacOS/Cursor"),
                format!(
                    "{app}/Contents/Frameworks/Cursor Helper (Plugin).app/Contents/MacOS/Cursor Helper (Plugin) --type=utility"
                ),
            ] {
                assert!(busy_with(&line).is_some(), "{line}");
            }
            // A command that names it after an option does not run it
            for line in [
                format!("/bin/zsh -c ls {app}/Contents/"),
                format!("-zsh -c ls {app}/Contents/"),
            ] {
                assert_eq!(busy_with(&line), None, "{line}");
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_container_with_the_home_folder_uses_every_cache() {
        let root = real(&scratch("caches-container"));
        let home = root.join("home");
        put(&home.join(".npm/_cacache/a"), 3000, new());
        put(&home.join(".npm/_npx/aaa/node_modules/x/i.js"), 3000, new());
        put(&home.join(".cache/uv/archive-v0/x"), 3000, new());
        put(&home.join("Library/pnpm/store/v3/files/a"), 3000, new());
        put(&home.join("Library/pnpm/store/v10/files/a"), 3000, new());
        put(&home.join("Library/Caches/lima/x"), 3000, new());
        let bin = root.join("bin");
        put(&bin.join("uv"), 10, new());
        chmod(&bin.join("uv"), 0o755);
        let path_var = bin.clone().into_os_string();
        let path_var = Some(path_var.as_os_str());
        let h = home.display();
        let skipped = |line: &str, path: &str| {
            let plan = plan_with(&home, &[proc(30, 1, line)], path_var);
            let planned = planned(&plan, path);
            planned.skipped.is_some() || (planned.items.is_empty() && planned.in_use > 0)
        };
        // The home folder mounted whole, or a folder above it, by any program that runs containers;
        // Lima's wrappers run limactl shell
        let r = root.display();
        for line in [
            format!("docker run --rm -v {h}:/root node:22 npm ci"),
            format!("/opt/homebrew/bin/podman run -v {h}:{h} -w {h}/proj img make"),
            format!("limactl shell --preserve-env default nerdctl run --rm -v {h}:/root node:22"),
            format!(
                "limactl shell --instance default nerdctl run --mount type=bind,source={h},target=/root img"
            ),
            format!("colima nerdctl -- run -v {h}:/root img"),
            format!("container run -v {h}:/root img"),
            format!("finch run -v {h}:/root img"),
            format!("docker run --rm -e HOME -v {r}:{r} -w {h}/proj node:22 npm ci"),
        ] {
            for path in [
                ".npm/_cacache",
                ".npm/_npx",
                ".cache/uv",
                "Library/pnpm/store",
            ] {
                assert!(skipped(&line, path), "{path}: {line}");
            }
        }
        // A folder below it, / itself, or the home folder named by a program that runs no
        // container
        for line in [
            format!("docker run -v {h}/proj:/app img"),
            "docker run -v /:/host img".to_string(),
            format!("/bin/zsh -c cd {h}"),
            format!("limactl start --mount {h}"),
            format!(
                "/opt/homebrew/bin/colima daemon start default --inotify --inotify-runtime docker --inotify-dir {h}"
            ),
        ] {
            assert!(!skipped(&line, ".npm/_cacache"), "{line}");
        }
        // uv's cache, or a folder holding it: its prune waits
        for line in [
            format!("docker run -v {h}/.cache/uv:/root/.cache/uv img uv sync"),
            format!("docker run -v {h}/.cache:/root/.cache img"),
        ] {
            assert!(skipped(&line, ".cache/uv"), "{line}");
        }
        // pnpm run by Corepack
        let line = "node /usr/local/bin/corepack pnpm@9.15.0 install";
        assert!(skipped(line, "Library/pnpm/store"));
        // Lima's commands use its downloads. A VM's host agent runs from the VM's disk, but names
        // the nerdctl archive it reads as it starts; without containerd it names none.
        assert!(skipped("limactl shell default", "Library/Caches/lima"));
        let agent = format!(
            "/opt/homebrew/bin/limactl hostagent --pidfile {h}/.lima/default/ha.pid --socket {h}/.lima/default/ha.sock --guestagent /opt/homebrew/share/lima/lima-guestagent.Linux-aarch64.gz --nerdctl-archive {h}/Library/Caches/lima/download/by-url-sha256/abc/data default"
        );
        assert!(skipped(&agent, "Library/Caches/lima"));
        let agent = format!(
            "/opt/homebrew/bin/limactl hostagent --pidfile {h}/.lima/default/ha.pid --socket {h}/.lima/default/ha.sock default"
        );
        assert!(!skipped(&agent, "Library/Caches/lima"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_plugin_version_kept_at_removal_keeps_its_files() {
        let root = real(&scratch("caches-plugin-kept"));
        let home = &root;
        let plugins = home.join(".pulumi/plugins");
        let files = [
            "resource-aws-v6.9.0.lock",
            "resource-aws-v6.9.0.lastused",
            "resource-aws-v6.9.0.partial",
        ];
        let setup = || {
            put(
                &plugins.join("resource-aws-v7.0.0/pulumi-resource-aws"),
                5000,
                new(),
            );
            put(
                &plugins.join("resource-aws-v6.9.0/pulumi-resource-aws"),
                5000,
                new(),
            );
            for file in files {
                put(&plugins.join(file), 10, new());
            }
            let plan = plan_with(home, &[], None);
            let expected = [
                "~/.pulumi/plugins/resource-aws-v6.9.0",
                "~/.pulumi/plugins/resource-aws-v6.9.0.lastused",
                "~/.pulumi/plugins/resource-aws-v6.9.0.lock",
                "~/.pulumi/plugins/resource-aws-v6.9.0.partial",
            ];
            assert_eq!(items(planned(&plan, ".pulumi/plugins"), home), expected);
            plan
        };
        let there = |name: &str| plugins.join(name).exists();
        let version = plugins.join("resource-aws-v6.9.0");
        // A provider of that version started since the preview
        let plan = setup();
        let provider = version.join("pulumi-resource-aws");
        let line = proc(85, 1, &provider.display().to_string());
        let mut outcome = Outcome::default();
        execute(&plan, || Ok(line), &mut outcome);
        for name in ["resource-aws-v6.9.0"].into_iter().chain(files) {
            assert!(there(name), "{name}");
        }
        let done = (outcome.caches.count, outcome.caches.bytes, outcome.in_use);
        assert_eq!(done, (0, 0, 1));
        assert!(outcome.failures.is_empty() && outcome.skipped == 0);
        // Pulumi installed that version again since: a new folder, its .partial rewritten in
        // place. The folder stays as changed, and its files with it.
        let plan = setup();
        // Moved, not deleted: a file system that reuses inode numbers (ext4) could give the new
        // folder the old one's
        fs::rename(&version, home.join("old-version")).unwrap();
        put(&version.join("README.md"), 10, new());
        fs::write(plugins.join(files[2]), "again").unwrap();
        let mut outcome = Outcome::default();
        execute(&plan, || Ok(String::new()), &mut outcome);
        for name in ["resource-aws-v6.9.0"].into_iter().chain(files) {
            assert!(there(name), "{name}");
        }
        let done = (outcome.caches.count, outcome.caches.bytes, outcome.skipped);
        assert_eq!(done, (0, 0, 1));
        assert!(outcome.failures.is_empty());
        // Gone since the preview: its files go
        fs::remove_dir_all(&plugins).unwrap();
        let plan = setup();
        fs::remove_dir_all(&version).unwrap();
        let mut outcome = Outcome::default();
        execute(&plan, || Ok(String::new()), &mut outcome);
        assert!(files.iter().all(|name| !there(name)));
        assert_eq!(outcome.caches.count, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_aside_gone_before_its_deletion_frees_nothing() {
        let root = real(&scratch("caches-vanished"));
        let item = Item {
            path: root.join("x"),
            size: 4096,
            id: (1, 2),
            dir: true,
            mtime: None,
        };
        let mut outcome = Outcome::default();
        let aside = root.join(".mclean-removing-1-0");
        assert_eq!(delete_aside(&aside, &item, &mut outcome), None);
        assert_eq!(outcome.skipped, 1);
        assert!(outcome.failures.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn what_the_first_pass_says_waits_until_it_is_done() {
        let seen = held(|| {
            out!("first");
            err!("second");
            HELD.with_borrow(Clone::clone)
        });
        let lines = vec![(false, "first".to_string()), (true, "second".to_string())];
        assert_eq!(seen, Some(lines));
        assert_eq!(HELD.with_borrow(Clone::clone), None);
    }

    #[test]
    fn a_mount_of_any_cache_counts_and_leftovers_are_found_once() {
        let root = real(&scratch("caches-mounts"));
        let home = root.join("home");
        put(&home.join(".move/git/dep/Move.toml"), 3000, new());
        put(
            &home.join("Library/Caches/Homebrew/downloads/x"),
            3000,
            new(),
        );
        put(
            &home.join(".cache/node/corepack/v1/pnpm/9.0.0/x"),
            3000,
            new(),
        );
        put(
            &home.join(".cache/node/corepack/.mclean-removing-77-0/x"),
            3000,
            new(),
        );
        put(&home.join(".npm/.mclean-removing-78-0/x"), 3000, new());
        put(&home.join("elsewhere/.mclean-removing-79-0/x"), 3000, new());
        let h = home.display();
        for (line, path) in [
            (
                format!("docker run -v {h}/.move:/root/.move img sui move build"),
                ".move",
            ),
            (
                format!("docker run -v {h}/Library/Caches/Homebrew:/cache img"),
                "Library/Caches/Homebrew",
            ),
        ] {
            let plan = plan_with(&home, &[proc(30, 1, &line)], None);
            let skipped = skipped_in(&plan, path);
            assert!(skipped.ends_with("in use by docker (pid 30)"), "{skipped}");
        }
        // pid 78 runs, but not as mclean: its leftover is one
        let plan = plan_with(&home, &[proc(78, 1, "/usr/bin/vim")], None);
        let mut found: Vec<String> = plan
            .caches
            .iter()
            .flat_map(|planned| planned.items.iter().map(|item| tilde(&item.path, &home)))
            .filter(|item| item.contains(ASIDE))
            .collect();
        found.sort();
        let expected = [
            "~/.cache/node/corepack/.mclean-removing-77-0",
            "~/.npm/.mclean-removing-78-0",
        ];
        assert_eq!(found, expected);
        // A cache's folder reached through a link is not looked in
        fs::rename(home.join(".npm"), home.join("elsewhere/npm")).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere/npm"), home.join(".npm")).unwrap();
        let plan = plan_with(&home, &[], None);
        let leftovers = plan
            .caches
            .iter()
            .filter(|planned| std::ptr::eq(planned.cache, &LEFTOVER))
            .count();
        assert_eq!(leftovers, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_folder_swapped_right_before_its_rename_is_put_back() {
        let root = real(&scratch("caches-swap-race"));
        let home = &root;
        put(&home.join(".gradle/caches/a"), 3000, new());
        let plan = plan_with(home, &[], None);
        // Between the check and the rename, another folder takes the planned one's place
        let cache = home.join(".gradle/caches");
        let moved = home.join("moved");
        let (from, to) = (cache.clone(), moved.clone());
        BEFORE_RENAME.set(Some(Box::new(move |path: &Path| {
            if path == from {
                fs::rename(&from, &to).unwrap();
                fs::create_dir(&from).unwrap();
                fs::write(from.join("new"), "x").unwrap();
            }
        })));
        let mut outcome = Outcome::default();
        execute(&plan, || Ok(String::new()), &mut outcome);
        BEFORE_RENAME.set(None);
        // It is back under its name, whole, and nothing was deleted or set aside
        assert!(cache.join("new").is_file());
        assert!(moved.join("a").is_file());
        let left: Vec<OsString> = fs::read_dir(home.join(".gradle"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["caches"]);
        assert_eq!((outcome.skipped, outcome.caches.count), (1, 0));
        assert!(outcome.failures.is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}
