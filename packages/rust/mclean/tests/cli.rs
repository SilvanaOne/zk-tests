// End-to-end runs of the mclean binary in scratch trees. PATH names only a directory of fake docker,
// tmutil, df and ps, and uv where a test adds it, so the real ones cannot run; HOME is unset unless a
// test gives a scratch home.
// Fixtures are built at run time: a real mclean run from above this repo must find nothing here to
// plan.
#![cfg(target_os = "macos")]

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

const INSPECT: &str = "docker context inspect --format {{.Name}} {{.Endpoints.docker.Host}}";
const SYSTEM_DF: &str = "docker --context desktop-linux system df";
const SYSTEM_PRUNE: &str = "docker --context desktop-linux system prune -a -f";
const BUILDER_PRUNE: &str =
    "docker --context desktop-linux builder prune -a -f --builder desktop-linux";
const LIST: &str = "tmutil listlocalsnapshots /";
const THIN: &str = "tmutil thinlocalsnapshots / 99999999999 4";
const DF: &str = "df -kP .";
const PS: &str = "ps -axww -o pid=,ppid=,args=";
const LSOF: &str = "lsof -w -n -P -F pcfn";
const PROMPT: &[u8] = b"Proceed? [y/N] ";

// Each fake logs its arguments first; these bodies use shell builtins only, because PATH holds
// nothing else. FAKE_* variables choose how they fail, and $scratch is the scratch root.
// The system prune reclaims FAKE_RECLAIMED (120MB) and, unless that is 0B, leaves the mark the fake
// df returns Docker's space on.
const FAKE_DOCKER: &str = r#"
case "$*" in
  "context inspect --format {{.Name}} {{.Endpoints.docker.Host}}")
    echo "${FAKE_CONTEXT:-desktop-linux unix:///var/run/docker.sock}" ;;
  "--context desktop-linux system df")
    [ -n "$FAKE_SYSTEM_DF_FAILS" ] && { echo "daemon down" >&2; exit 1; }
    printf 'TYPE SIZE\nImages 1.2GB\n' ;;
  "--context desktop-linux system prune -a -f")
    [ -n "$FAKE_PRUNE_FAILS" ] && { echo "prune failed" >&2; exit 1; }
    reclaimed="${FAKE_RECLAIMED:-120MB}"
    [ "$reclaimed" = 0B ] || : > "$scratch/pruned"
    printf 'Deleted Images:\nuntagged: x\n\nTotal reclaimed space: %s\n' "$reclaimed" ;;
  "--context desktop-linux builder prune -a -f --builder desktop-linux")
    printf 'ID\tRECLAIMABLE\tSIZE\nTotal:\t0B\n' ;;
  *) echo "unexpected docker arguments: $*" >&2; exit 9 ;;
esac
"#;
// One snapshot, holding files unless FAKE_DATALESS is set; thinning leaves a mark for the fake df,
// or fails with FAKE_THIN_FAILS
const FAKE_TMUTIL: &str = r#"
case "$*" in
  "listlocalsnapshots /")
    [ -n "$FAKE_TMUTIL_FAILS" ] && { echo "tmutil failed" >&2; exit 1; }
    printf 'Snapshots for disk /:\ncom.apple.TimeMachine.2026-10-31-150000.local%s\n' "${FAKE_DATALESS:+ (dataless)}" ;;
  "thinlocalsnapshots / 99999999999 4")
    [ -n "$FAKE_THIN_FAILS" ] && { echo "thin failed" >&2; exit 1; }
    : > "$scratch/thinned"
    printf 'Thinned local snapshots:\n2026-10-31-150000\n' ;;
  *) echo "unexpected tmutil arguments: $*" >&2; exit 9 ;;
esac
"#;
// launchd and the FAKE_PS lines; from call FAKE_PS_FAILS_FROM on, a failure
const FAKE_PS: &str = r#"
calls=0
[ -e "$scratch/ps-calls" ] && read -r calls < "$scratch/ps-calls"
calls=$((calls + 1))
echo "$calls" > "$scratch/ps-calls"
if [ -n "$FAKE_PS_FAILS_FROM" ] && [ "$calls" -ge "$FAKE_PS_FAILS_FROM" ]; then
  echo "ps failed" >&2; exit 1
fi
printf '%s\n' "    1     0 /sbin/launchd" "$FAKE_PS"
"#;
// The FAKE_LSOF lines, or a failure from call FAKE_LSOF_FAILS_FROM on; once $scratch/lsof-now
// exists, what it holds
const FAKE_LSOF: &str = r#"
calls=0
[ -e "$scratch/lsof-calls" ] && read -r calls < "$scratch/lsof-calls"
calls=$((calls + 1))
echo "$calls" > "$scratch/lsof-calls"
if [ -n "$FAKE_LSOF_FAILS_FROM" ] && [ "$calls" -ge "$FAKE_LSOF_FAILS_FROM" ]; then
  echo "lsof failed" >&2; exit 1
fi
if [ -e "$scratch/lsof-now" ]; then
  while read -r line; do echo "$line"; done < "$scratch/lsof-now"
else
  printf '%s\n' "$FAKE_LSOF"
fi
"#;
// FAKE_TRACKED, a file git tracks in the build folder named last; or a failure
const FAKE_GIT: &str = r#"
[ -n "$FAKE_GIT_FAILS" ] && { echo "fatal: not a git repository" >&2; exit 128; }
case "$*" in
  "-c core.fsmonitor=false ls-files -z -- "*)
    name="${*: -1}"
    case "$name" in
      ":(literal,icase)"*) ;;
      *) echo "not a literal name: $name" >&2; exit 9 ;;
    esac
    [ "${name#*)}/x" = "$FAKE_TRACKED" ] && printf '%s\0' "$FAKE_TRACKED" ;;
  *) echo "unexpected git arguments: $*" >&2; exit 9 ;;
esac
exit 0
"#;
// uv's prune of the cache in the home folder, run there
const FAKE_UV: &str = r#"
case "$*" in
  "cache prune --cache-dir $HOME/.cache/uv")
    [ "$PWD" = "$HOME" ] || { echo "uv ran in $PWD" >&2; exit 8; }
    echo "Removed 2 files (1.0KiB)" ;;
  *) echo "unexpected uv arguments: $*" >&2; exit 9 ;;
esac
"#;
// 1 MiB free while FAKE_DF_MARK exists, 2 MiB once it is gone. Once a prune reclaimed something,
// FAKE_RETURNED_KIB (120 MB) more, from the first df call after FAKE_RETURN_AFTER (0) of them, as
// Docker Desktop returns it; 1 GiB more once thinned.
const FAKE_DF: &str = r#"
[ -n "$FAKE_DF_FAILS" ] && { echo "df failed" >&2; exit 1; }
available=1024
[ -n "$FAKE_DF_MARK" ] && [ ! -e "$FAKE_DF_MARK" ] && available=2048
if [ -e "$scratch/pruned" ]; then
  calls=0
  [ -e "$scratch/df-calls" ] && read -r calls < "$scratch/df-calls"
  calls=$((calls + 1))
  echo "$calls" > "$scratch/df-calls"
  [ "$calls" -gt "${FAKE_RETURN_AFTER:-0}" ] && available=$((available + ${FAKE_RETURNED_KIB:-117188}))
fi
[ -e "$scratch/thinned" ] && available=$((available + 1048576))
printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/disk3s5 4096 1024 %s 50%% /\n' "$available"
"#;

// A scratch directory: bin/ with the fakes, tree/ to run in, outside/ for what must survive, home/
// for a test that gives mclean a home folder, and the fakes' log. All of it goes when the test ends,
// also when it fails.
struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn new(test: &str) -> Scratch {
        // Canonical: temp_dir() is below the symlink /var, and mclean prints the real path
        let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
        let root = temp.join(format!("mclean-cli-{}-{test}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let scratch = Scratch { root };
        for dir in ["bin", "tree", "outside", "home"] {
            fs::create_dir(scratch.root.join(dir)).unwrap();
        }
        scratch.fake("docker", FAKE_DOCKER);
        scratch.fake("tmutil", FAKE_TMUTIL);
        scratch.fake("df", FAKE_DF);
        scratch.fake("ps", FAKE_PS);
        scratch.fake("lsof", FAKE_LSOF);
        scratch.fake("git", FAKE_GIT);
        scratch
    }

    fn fake(&self, name: &str, body: &str) {
        let path = self.root.join("bin").join(name);
        let script = format!(
            "#!/bin/bash\nscratch='{}'\necho \"{name} $*\" >> '{}'\n{body}",
            self.root.display(),
            self.log().display()
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn log(&self) -> PathBuf {
        self.root.join("calls.log")
    }

    fn tree(&self, path: &str) -> PathBuf {
        self.root.join("tree").join(path)
    }

    fn outside(&self, path: &str) -> PathBuf {
        self.root.join("outside").join(path)
    }

    fn home(&self, path: &str) -> PathBuf {
        self.root.join("home").join(path)
    }

    // mclean in tree/, with stdin closed and PATH always set: libc falls back to /usr/bin:/bin
    // without it, which holds the real tmutil
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mclean"));
        command
            .env_clear()
            .env("PATH", self.root.join("bin"))
            .current_dir(self.root.join("tree"))
            .stdin(Stdio::null());
        command
    }

    // The same, once the preflight has shown the fakes are what runs
    fn mclean(&self) -> Command {
        preflight();
        self.command()
    }

    // The same with home/ as the home folder
    fn mclean_at_home(&self) -> Command {
        let mut command = self.mclean();
        command.env("HOME", self.root.join("home"));
        command
    }

    // Every call in order
    fn all_calls(&self) -> Vec<String> {
        match fs::read_to_string(self.log()) {
            Ok(calls) => calls.lines().map(String::from).collect(),
            Err(_) => Vec::new(),
        }
    }

    // The calls but the questions about build folders, ps and right after it lsof: how many there
    // are depends on how long the removals take
    fn calls(&self) -> Vec<String> {
        let mut calls: Vec<String> = Vec::new();
        for call in self.all_calls() {
            if call != LSOF {
                calls.push(call);
            } else if calls.last().is_some_and(|last| last == PS) {
                calls.pop();
            }
        }
        calls
    }

    // Every path in tree/, outside/ and home/, links not followed
    fn listing(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let mut dirs = vec![
            self.root.join("tree"),
            self.root.join("outside"),
            self.root.join("home"),
        ];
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

    // A tree with something of every kind: a full run removes BUILD_DIRS, OLD_LOGS and O1JS_KEYS (a
    // --fast one keeps js/node_modules), and keeps OLD_KEPT, O1JS_KEPT and the rest
    fn project_tree(&self) {
        for path in [
            "js/package.json",
            "js/node_modules/a/index.js",
            "js/.next/cache/x",
            "rs/Cargo.toml",
            "rs/target/debug/app",
            "lone/node_modules/keep.js",
            "lone/.next/keep",
            "lone/target/keep",
            "svc/logs/devnet/agent/agent.2026-10-31",
        ] {
            put(&self.tree(path));
        }
        for path in O1JS_KEYS.iter().chain(O1JS_KEPT) {
            put(&self.tree(path));
        }
        for path in OLD_LOGS.iter().chain(OLD_KEPT) {
            put_old(&self.tree(path));
        }
        put(&self.outside("package.json"));
        put(&self.outside("node_modules/o.js"));
        put_old(&self.outside("logs/devnet/old.2026-01-01"));
        symlink(self.outside(""), self.tree("svc/link-out")).unwrap();
        symlink(
            self.outside("node_modules/o.js"),
            self.tree("js/node_modules/out.js"),
        )
        .unwrap();
    }

    // Found only by walking into a node_modules with no package.json beside it, which no run does:
    // a target and an old log
    fn inside_node_modules(&self) {
        put(&self.tree("lone/node_modules/native/Cargo.toml"));
        put(&self.tree("lone/node_modules/native/target/x.o"));
        put_old(&self.tree("lone/node_modules/pkg/logs/devnet/old.2026-01-01"));
    }

    // A home folder with a small cache of each kind, and the processes FAKE_PS shows using some:
    // rustc (Cargo's sources) and a server npx fetched (its folder). Gradle's caches are a link out.
    fn home_caches(&self) -> String {
        for path in HOME_GONE.iter().chain(HOME_KEPT) {
            put(&self.home(path));
        }
        put_old(&self.home(HOME_OLD_LOG));
        fs::write(
            self.home(".cursor/extensions/.obsolete"),
            r#"{"pub.ext-1.0.0":true}"#,
        )
        .unwrap();
        put(&self.outside("gradle/caches/kept"));
        fs::create_dir(self.home(".gradle")).unwrap();
        symlink(self.outside("gradle/caches"), self.home(".gradle/caches")).unwrap();
        self.fake("uv", FAKE_UV);
        let server = self.home(".npm/_npx/1a2b/node_modules/.bin/server");
        format!(
            "   40     1 /opt/rust/bin/rustc --crate-name serde\n   50     1 node {}",
            server.display()
        )
    }

    fn assert_home_caches_cleaned(&self) {
        for gone in HOME_GONE_ROOTS {
            assert!(!self.home(gone).exists(), "{gone} is still there");
        }
        for kept in HOME_KEPT {
            assert!(self.home(kept).exists(), "{kept} was removed");
        }
        assert!(self.home("Library/Logs/DiagnosticReports").is_dir());
        assert!(self.home(".cursor/extensions/.obsolete").is_file());
        assert!(self.home(".gradle/caches").is_symlink());
        assert!(self.outside("gradle/caches/kept").exists());
        // Nothing is left renamed aside
        let aside = self
            .listing()
            .into_iter()
            .find(|path| path.to_string_lossy().contains(".mclean-removing-"));
        assert_eq!(aside, None);
    }

    fn assert_planned_items_gone(&self) {
        for path in BUILD_DIRS.iter().chain(OLD_LOGS).chain(O1JS_KEYS) {
            assert!(!self.tree(path).exists(), "{path} is still there");
        }
    }

    fn assert_the_rest_stays(&self) {
        for path in OLD_KEPT.iter().chain(O1JS_KEPT) {
            assert!(self.tree(path).exists(), "{path} was removed");
        }
        // A run empties these: the folders stay
        assert!(self.tree("svc/logs/testnet").is_dir());
        assert!(self.tree("svc/logs/mainnet/sub/deep").is_dir());
        for path in [
            "js/package.json",
            "rs/Cargo.toml",
            "lone/node_modules/keep.js",
            "lone/.next/keep",
            "lone/target/keep",
            "svc/logs/devnet/agent/agent.2026-10-31",
        ] {
            assert!(self.tree(path).exists(), "{path} was removed");
        }
        assert!(self.tree("svc/link-out").is_symlink());
        assert!(self.outside("node_modules/o.js").exists());
        assert!(self.outside("logs/devnet/old.2026-01-01").exists());
    }
}

const BUILD_DIRS: &[&str] = &["js/node_modules", "js/.next", "rs/target"];
// In home/: the files of the caches a confirmed run removes, and what goes of them
const HOME_GONE: &[&str] = &[
    ".npm/_cacache/index-v5/aa/bb",
    ".npm/_npx/3c4d/node_modules/tool/index.js",
    "Library/Caches/o1js/step-pk-add-add",
    "Library/Caches/Homebrew/downloads/abc--jq-1.7.tar.gz",
    ".pulumi/plugins/resource-aws-v7.9.0/pulumi-resource-aws",
    ".pulumi/plugins/resource-aws-v7.9.0.lock",
    "Library/pnpm/store/v3/files/00/a",
    "Library/pnpm/store/v10/files/00/a",
    ".cursor/extensions/pub.ext-1.0.0/package.json",
];
const HOME_GONE_ROOTS: &[&str] = &[
    ".npm/_cacache",
    ".npm/_npx/3c4d",
    "Library/Caches/o1js",
    "Library/Caches/Homebrew/downloads",
    ".pulumi/plugins/resource-aws-v7.9.0",
    ".pulumi/plugins/resource-aws-v7.9.0.lock",
    "Library/pnpm/store/v3",
    "Library/pnpm/store/v10",
    "Library/Logs/DiagnosticReports/old.ips",
    ".cursor/extensions/pub.ext-1.0.0",
];
const HOME_OLD_LOG: &str = "Library/Logs/DiagnosticReports/old.ips";
// What stays: in use, the newest, what a cache keeps, and caches mclean does not remove
const HOME_KEPT: &[&str] = &[
    ".npm/_npx/1a2b/node_modules/server/index.js",
    ".cargo/registry/src/index.crates.io-1/serde-1.0.0/lib.rs",
    ".cargo/registry/cache/index.crates.io-1/serde-1.0.0.crate",
    "Library/Caches/Homebrew/api/formula.jws.json",
    "Library/Caches/Homebrew/.cleaned",
    ".pulumi/plugins/resource-aws-v7.10.0/pulumi-resource-aws",
    ".pulumi/plugins/resource-aws-v7.10.0.lock",
    "Library/pnpm/store/v11/files/00/a",
    ".cursor/extensions/pub.ext-1.1.0/package.json",
    ".cache/uv/CACHEDIR.TAG",
    "Library/Logs/new.log",
    ".yarn/berry/cache/a.zip",
];
const OLD_LOGS: &[&str] = &[
    "svc/logs/devnet/agent/agent.2026-01-01",
    "svc/logs/mainnet/sub/deep/node.2026-01-01",
    "svc/logs/testnet/x.2026-01-01.pre-rebuild-073743",
    "svc/logs/mainnet/holdings.txt",
    "svc/logs/mainnet/.DS_Store",
];
// o1js's keys in a project, and what stays: another file beside them, and keys outside a project
const O1JS_KEYS: &[&str] = &[
    "js/cache/step-pk-add-add",
    "js/cache/step-pk-add-add.header",
    "js/cache/srs-fp-65536",
    "js/cache/srs-fp-65536.header",
];
const O1JS_KEPT: &[&str] = &[
    "js/cache/README",
    "moved/agent/srs-fp-65536",
    "moved/agent/srs-fp-65536.header",
];
const OLD_KEPT: &[&str] = &[
    "svc/logs/mainnet/.git/old.2026-01-01",
    "svc/logs/other/old.2026-01-01",
    "svc/logs/loose.2026-01-01",
    "svc/logs/rpc/testnet/old.2026-01-01",
    "svc/devnet/old.2026-01-01",
    "svc/.git/logs/devnet/old.2026-01-01",
];

impl Drop for Scratch {
    fn drop(&mut self) {
        // Make locked directories removable. set_permissions follows links, and fixtures hold links
        // out by design, so only real directories are touched.
        let mut dirs = vec![self.root.clone()];
        while let Some(dir) = dirs.pop() {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    dirs.push(entry.path());
                }
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

// PATH is the only thing between these tests and the real tmutil and docker: it holds only while
// mclean calls them by bare name. So the first run is a dry one, whose probes only read, and every
// other test waits for it to show that the fakes answered.
fn preflight() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        let scratch = Scratch::new("preflight");
        let status = scratch.command().arg("--dry-run").status().unwrap();
        assert!(status.success());
        let calls = scratch.calls();
        let fakes_ran = [INSPECT, LIST, SYSTEM_DF]
            .iter()
            .all(|call| calls.iter().any(|logged| logged == call));
        assert!(fakes_ran, "the fakes did not answer: {calls:?}");
    });
}

fn put(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "data").unwrap();
}

// A file last modified 60 days ago
fn put_old(path: &Path) {
    put(path);
    let old = SystemTime::now() - Duration::from_hours(60 * 24);
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

// Runs command with answer on stdin. A whole line: a stdin pipe's EOF cannot be relied on, because a
// parallel test's child can inherit the write end.
fn answering(command: &mut Command, answer: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(answer.as_bytes()).unwrap();
    drop(stdin);
    child.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

// The calls of a confirmed run with Docker up to the prunes: the probes, free space before the
// removals and right before the prunes, both prunes; then tail
fn pruned_then(tail: &[&'static str]) -> Vec<&'static str> {
    let mut calls = vec![
        INSPECT,
        SYSTEM_DF,
        LIST,
        DF,
        DF,
        SYSTEM_PRUNE,
        BUILDER_PRUNE,
    ];
    calls.extend_from_slice(tail);
    calls
}

fn assert_has(output: &str, wanted: &str) {
    assert!(output.contains(wanted), "no {wanted:?} in:\n{output}");
}

fn assert_lacks(output: &str, unwanted: &str) {
    assert!(!output.contains(unwanted), "{unwanted:?} in:\n{output}");
}

// A locked directory stops this user: not so for root, or on a filesystem that ignores modes
fn modes_are_enforced(scratch: &Scratch) -> bool {
    let probe = scratch.root.join("probe");
    fs::create_dir(&probe).unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o555)).unwrap();
    let enforced = File::create(probe.join("x")).is_err();
    if !enforced {
        let _ = writeln!(
            io::stderr(),
            "skipped: directory modes are not enforced here"
        );
    }
    enforced
}

#[test]
fn bad_arguments_exit_2_and_touch_nothing() {
    let scratch = Scratch::new("bad-arguments");
    scratch.project_tree();
    let before = scratch.listing();
    // The last: a typo after flags that would remove without asking still starts nothing
    let bad: [&[&str]; 9] = [
        &["--bogus"],
        &["somepath"],
        &["--dryrun"],
        &["-ny"],
        &[""],
        &["-f"],
        &["--fast=1"],
        &["--Fast"],
        &["-y", "--fast", "somepath"],
    ];
    for args in bad {
        let output = scratch.mclean().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_has(&text(&output.stderr), "Usage: mclean");
    }
    assert_eq!(scratch.listing(), before);
    assert!(scratch.calls().is_empty());
}

#[test]
fn version_and_help_run_nothing() {
    let scratch = Scratch::new("version");
    scratch.project_tree();
    let before = scratch.listing();
    let version = format!("mclean {}\n", env!("CARGO_PKG_VERSION"));
    for args in [&["--version"][..], &["--fast", "-V"]] {
        let output = scratch.mclean().args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}");
        assert_eq!(text(&output.stdout), version, "{args:?}");
    }
    let output = scratch.mclean().arg("-h").output().unwrap();
    assert!(output.status.success());
    assert_has(&text(&output.stdout), "Usage: mclean");
    let output = scratch
        .mclean()
        .args(["--fast", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = text(&output.stdout);
    assert_has(
        &stdout,
        "Usage: mclean [-n | --dry-run] [-y | --yes] [--fast]\n",
    );
    assert_has(
        &stdout,
        concat!(
            "      --fast     Keep node_modules unscanned, ",
            "except in a .next, target or log folder it cleans\n"
        ),
    );
    assert_eq!(scratch.listing(), before);
    assert!(scratch.calls().is_empty());
}

#[test]
fn a_dry_run_wins_over_yes_and_only_reads() {
    let scratch = Scratch::new("dry-run");
    scratch.project_tree();
    let before = scratch.listing();
    let output = scratch
        .mclean()
        .args(["--dry-run", "--yes"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(scratch.listing(), before);
    assert_eq!(scratch.calls(), [INSPECT, SYSTEM_DF, LIST]);
    let stdout = text(&output.stdout);
    for line in [
        format!("Remove target: {}", scratch.tree("rs/target").display()),
        format!("Remove .next: {}", scratch.tree("js/.next").display()),
        format!(
            "Remove node_modules: {}",
            scratch.tree("js/node_modules").display()
        ),
        format!(
            "Remove 1 file(s) older than 30 days (4.00 KiB) in {}",
            scratch.tree("svc/logs/devnet").display()
        ),
        format!(
            "Remove 3 file(s) older than 30 days (12.00 KiB) in {}",
            scratch.tree("svc/logs/mainnet").display()
        ),
        format!(
            "Remove 4 o1js prover key files (16.00 KiB) in {}",
            scratch.tree("js/cache").display()
        ),
        "Keep 1 node_modules with no package.json beside them (not scanned)\n".to_string(),
        ", 4 o1js prover key files (16.00 KiB) and 5 files in log folders".to_string(),
        "Run: docker --context desktop-linux system prune -a -f".to_string(),
        "Run: docker --context desktop-linux builder prune -a -f --builder desktop-linux"
            .to_string(),
        "context desktop-linux at unix:///var/run/docker.sock".to_string(),
        "and 5 files in log folders (20.00 KiB), ".to_string(),
        "Time Machine: 1 local snapshot(s) of /".to_string(),
        "Then, if the removals and Docker's prunes free 1.00 GiB or more, run: tmutil thinlocalsnapshots / 99999999999 4 (may delete every local snapshot of /".to_string(),
        "Then wait up to 60 s for Docker to return the pruned space to macOS".to_string(),
        "Dry run: nothing was removed.".to_string(),
    ] {
        assert_has(&stdout, &line);
    }
    // In the order they would run
    let prunes = stdout.find("Run: docker").unwrap();
    assert!(prunes < stdout.find("Time Machine: ").unwrap());
    assert_lacks(&stdout, "Proceed?");
    assert_lacks(&stdout, "--fast");
}

#[test]
fn declining_removes_nothing() {
    let scratch = Scratch::new("declining");
    scratch.project_tree();
    let before = scratch.listing();
    for answer in ["n\n", "\n", "yess\n"] {
        let output = answering(&mut scratch.mclean(), answer);
        assert_eq!(output.status.code(), Some(1), "{answer:?}");
        assert_has(&text(&output.stdout), "Proceed? [y/N] ");
        assert_has(&text(&output.stdout), "Aborted: nothing was removed.");
    }
    let output = answering(scratch.mclean().arg("--fast"), "n\n");
    assert_eq!(output.status.code(), Some(1));
    assert_has(&text(&output.stdout), "Aborted: nothing was removed.");
    // EOF
    let output = scratch.mclean().output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(scratch.listing(), before);
    let probes_only = scratch
        .calls()
        .iter()
        .all(|call| [INSPECT, SYSTEM_DF, LIST].contains(&call.as_str()));
    assert!(probes_only, "{:?}", scratch.calls());
}

// Removals, then the prunes, each once and in order, and the free space measured around them. The
// snapshot holds files and the run frees less than 1 GiB: nothing is thinned, so the run does not
// wait for Docker's space.
fn assert_a_confirmed_run(scratch: &Scratch, output: &Output) {
    assert_eq!(output.status.code(), Some(0));
    scratch.assert_planned_items_gone();
    scratch.assert_the_rest_stays();
    assert_eq!(scratch.calls(), pruned_then(&[DF]));
    let stdout = text(&output.stdout);
    for line in [
        "Node.js modules removed: 1 (",
        "Rust target directories removed: 1 (",
        "Next.js .next directories removed: 1 (",
        "Old files in log folders removed: 5 (",
        "o1js prover key files removed: 4 (16.00 KiB)\n",
        "Total removed (files): ",
        "Docker reclaimed: 120MB",
        "Docker reclaimed: 0B",
        "Docker's prunes reclaimed 114.44 MiB by Docker's count; not waited for: local snapshots of / hold Docker's older data until they are thinned\n",
        "Cleanup completed successfully!",
        "Free space: 1.00 MiB before, 116.44 MiB after (gained 115.44 MiB)",
        "1 local snapshot(s) of / may still hold deleted files. To free that space run: tmutil thinlocalsnapshots / 99999999999 4",
    ] {
        assert_has(&stdout, line);
    }
    assert_lacks(&stdout, "Waiting up to");
    assert_lacks(&stdout, "--fast");
}

#[test]
fn answering_yes_removes_the_plan_and_prunes_in_order() {
    let scratch = Scratch::new("answer-yes");
    scratch.project_tree();
    let mut command = scratch.mclean();
    command.env("FAKE_DF_MARK", scratch.tree("js/node_modules"));
    let output = answering(&mut command, "y\n");
    assert_a_confirmed_run(&scratch, &output);
}

#[test]
fn yes_needs_no_answer() {
    let scratch = Scratch::new("flag-yes");
    scratch.project_tree();
    let output = scratch
        .mclean()
        .arg("-y")
        .env("FAKE_DF_MARK", scratch.tree("js/node_modules"))
        .output()
        .unwrap();
    assert_a_confirmed_run(&scratch, &output);
    assert_lacks(&text(&output.stdout), "Proceed?");
}

#[test]
fn a_fast_dry_run_plans_all_but_node_modules() {
    let scratch = Scratch::new("fast-dry-run");
    scratch.project_tree();
    scratch.inside_node_modules();
    let before = scratch.listing();
    // Without --fast js/node_modules goes too, and nothing in lone/node_modules
    let output = scratch.mclean().arg("-n").output().unwrap();
    assert!(output.status.success());
    let stdout = text(&output.stdout);
    let modules = scratch.tree("js/node_modules");
    assert_has(
        &stdout,
        &format!("Remove node_modules: {}", modules.display()),
    );
    assert_lacks(&stdout, "lone/node_modules");

    let output = scratch
        .mclean()
        .args(["--fast", "--dry-run", "--yes"])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(scratch.listing(), before);
    assert_eq!(
        scratch.calls(),
        [INSPECT, SYSTEM_DF, LIST, INSPECT, SYSTEM_DF, LIST]
    );
    let stdout = text(&output.stdout);
    for line in [
        format!(
            "mclean v{} (dry run, nothing will be removed; --fast, keeps node_modules): scanning {}\n",
            env!("CARGO_PKG_VERSION"),
            scratch.root.join("tree").display()
        ),
        format!("Remove target: {}", scratch.tree("rs/target").display()),
        format!("Remove .next: {}", scratch.tree("js/.next").display()),
        "Keep 2 node_modules (--fast: not scanned)\n".to_string(),
        "To remove: 2 directories (".to_string(),
        ", 4 o1js prover key files (16.00 KiB) and 5 files".to_string(),
        "and 5 files in log folders (20.00 KiB), ".to_string(),
        "Dry run: nothing was removed.".to_string(),
    ] {
        assert_has(&stdout, &line);
    }
    // After the Remove lines, before the total
    let keep = stdout.find("\nKeep 2 node_modules").unwrap();
    assert!(stdout.rfind("\nRemove ").unwrap() < keep);
    assert!(keep < stdout.find("\nTo remove: ").unwrap());
    assert_lacks(&stdout, "Remove node_modules");
    assert_lacks(&stdout, "lone/node_modules");
    let stderr = text(&output.stderr);
    assert_has(&stderr, "Sizing target: ");
    assert_lacks(&stderr, "Sizing node_modules");
}

#[test]
fn fast_removes_all_but_node_modules_and_prunes_in_order() {
    let scratch = Scratch::new("fast-yes");
    scratch.project_tree();
    scratch.inside_node_modules();
    // js/node_modules stays, so the free space moves when rs/target goes
    let output = scratch
        .mclean()
        .args(["-y", "--fast"])
        .env("FAKE_DF_MARK", scratch.tree("rs/target"))
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0));
    let gone = ["js/.next", "rs/target"];
    for path in gone.iter().chain(OLD_LOGS).chain(O1JS_KEYS) {
        assert!(!scratch.tree(path).exists(), "{path} is still there");
    }
    scratch.assert_the_rest_stays();
    for path in [
        "js/node_modules/a/index.js",
        "lone/node_modules/native/target/x.o",
        "lone/node_modules/pkg/logs/devnet/old.2026-01-01",
    ] {
        assert!(scratch.tree(path).exists(), "{path} was removed");
    }
    assert!(scratch.tree("js/node_modules/out.js").is_symlink());
    assert_eq!(scratch.calls(), pruned_then(&[DF]));
    let stdout = text(&output.stdout);
    for line in [
        "(--yes, removes without asking; --fast, keeps node_modules): scanning ",
        "Keep 2 node_modules (--fast: not scanned)\n",
        "Node.js modules removed: none (--fast keeps them)\n",
        "Rust target directories removed: 1 (",
        "Next.js .next directories removed: 1 (",
        "Old files in log folders removed: 5 (",
        "o1js prover key files removed: 4 (16.00 KiB)\n",
        "Docker reclaimed: 120MB",
        "Cleanup completed successfully!",
        "Free space: 1.00 MiB before, 116.44 MiB after (gained 115.44 MiB)",
    ] {
        assert_has(&stdout, line);
    }
    assert_lacks(&stdout, "Removing node_modules");
    // The tally it replaces would read as none found
    assert_lacks(&stdout, "Node.js modules removed: 0");
    assert_lacks(&stdout, "Proceed?");
}

#[test]
fn fast_with_only_node_modules_and_docker_down_has_nothing_to_clean() {
    let scratch = Scratch::new("fast-nothing");
    put(&scratch.tree("js/package.json"));
    put(&scratch.tree("js/node_modules/a.js"));
    // Without -y a plan would stop at the prompt; with it, a planned node_modules would go
    for args in [&["--fast"][..], &["--fast", "-y"]] {
        let output = scratch
            .mclean()
            .args(args)
            .env("FAKE_SYSTEM_DF_FAILS", "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        let stdout = text(&output.stdout);
        for line in [
            "Keep 1 node_modules (--fast: not scanned)\n",
            "To remove: 0 directories (0 B), 0 o1js prover key files (0 B) and 0 files in log folders (0 B), 0 B in total\n",
            "Nothing to clean.\n",
        ] {
            assert_has(&stdout, line);
        }
        assert_lacks(&stdout, "Proceed?");
        assert!(scratch.tree("js/node_modules/a.js").exists(), "{args:?}");
    }
    assert_eq!(
        scratch.calls(),
        [INSPECT, SYSTEM_DF, LIST, INSPECT, SYSTEM_DF, LIST]
    );
}

#[test]
fn a_run_from_inside_a_node_modules_scans_nothing() {
    let scratch = Scratch::new("inside-modules");
    put(&scratch.tree("js/package.json"));
    put(&scratch.tree("js/node_modules/pkg/package.json"));
    put(&scratch.tree("js/node_modules/pkg/.next/x"));
    fs::remove_file(scratch.root.join("bin/docker")).unwrap();
    let before = scratch.listing();
    let modules = scratch.tree("js/node_modules");
    let pkg = scratch.tree("js/node_modules/pkg");
    // From the node_modules itself, and from deeper inside
    let runs: [(&Path, &[&str], &str); 4] = [
        (&modules, &["--fast", "-y"], "--fast: "),
        (&pkg, &["--fast", "-n"], "--fast: "),
        (&modules, &["-n"], ""),
        (&pkg, &["-y"], ""),
    ];
    for (start, args, fast) in runs {
        let output = scratch
            .mclean()
            .current_dir(start)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        let stdout = text(&output.stdout);
        let kept = format!(
            "Keep {}: it is part of a node_modules ({fast}not scanned)\n",
            start.display()
        );
        assert_has(&stdout, &kept);
        assert_has(&stdout, "Nothing to clean.\n");
        assert_lacks(&stdout, "Keep 0 node_modules");
    }
    assert_eq!(scratch.listing(), before);
    assert_eq!(scratch.calls(), [LIST, LIST, LIST, LIST]);
}

// Clones of a 4 MiB seed in dir, which must not exist yet; count gets the size of a clone
fn put_clones(scratch: &Scratch, dir: &Path, count: impl Fn(u64) -> u64) {
    let seed = scratch.root.join("seed");
    let mut file = File::create(&seed).unwrap();
    file.write_all(&vec![7; 4 << 20]).unwrap();
    file.sync_all().unwrap();
    fs::create_dir_all(dir).unwrap();
    fs::copy(&seed, dir.join("c0")).unwrap();
    let each = fs::metadata(dir.join("c0")).unwrap().blocks() * 512;
    for clone in 1..count(each) {
        fs::copy(&seed, dir.join(format!("c{clone}"))).unwrap();
    }
}

// A run with clones of one seed in a target, each counting in full. They cost almost no disk, so a
// real 1 GiB is not needed. count gets the size of a clone; env goes to mclean. Returns the calls
// and the output.
fn run_with_clones(
    test: &str,
    count: impl Fn(u64) -> u64,
    env: &[(&str, &str)],
) -> (Vec<String>, String) {
    let scratch = Scratch::new(test);
    put(&scratch.tree("rs/Cargo.toml"));
    put_clones(&scratch, &scratch.tree("rs/target"), count);
    let output = scratch
        .mclean()
        .arg("-y")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(output.status.success());
    (scratch.calls(), text(&output.stdout))
}

#[test]
fn thinning_starts_at_one_gib_and_comes_after_the_prunes() {
    const GIB: u64 = 1 << 30;
    let below = |each| (GIB - 1) / each;
    // Just under 1 GiB of removals, and Docker frees nothing: no thinning, and no wait
    let (calls, stdout) = run_with_clones("below-gib", below, &[("FAKE_RECLAIMED", "0B")]);
    assert_eq!(calls, pruned_then(&[DF]));
    assert_has(
        &stdout,
        "Then, if the removals and Docker's prunes free 1.00 GiB or more, run: tmutil thinlocalsnapshots / 99999999999 4",
    );
    assert_has(&stdout, "may still hold deleted files");
    assert_lacks(&stdout, "Waiting up to");
    assert_lacks(&stdout, "Docker's prunes reclaimed");

    // The same removals and 120 MB from Docker pass 1 GiB: thinning after the prunes, then the wait
    // (the snapshot is dataless, so the 15 s floor does not apply), then the snapshots left
    let env = [("FAKE_DATALESS", "1")];
    let (calls, stdout) = run_with_clones("docker-tips-it", below, &env);
    assert_eq!(calls, pruned_then(&[THIN, DF, LIST, DF]));
    assert_has(&stdout, "may delete every local snapshot");
    assert_has(&stdout, "Waiting up to ");
    assert_has(
        &stdout,
        "Docker's prunes reclaimed 114.44 MiB by Docker's count; with thinning, free space rose 1.11 GiB, measured ",
    );
    assert_has(&stdout, "Local snapshots left: 1");
    let thin = stdout.find("Running: tmutil").unwrap();
    assert!(stdout.find("Docker reclaimed: 0B").unwrap() < thin);
    assert!(thin < stdout.find("Waiting up to").unwrap());
    assert!(stdout.find("Waiting up to").unwrap() < stdout.find("Local snapshots left").unwrap());
    assert_lacks(&stdout, "may still hold deleted files");

    // 1 GiB of removals alone: thinning, and with nothing from Docker, no wait
    let at = |each| (GIB - 1) / each + 1;
    let (calls, stdout) = run_with_clones("at-gib", at, &[("FAKE_RECLAIMED", "0B")]);
    assert_eq!(calls, pruned_then(&[THIN, LIST, DF]));
    assert_has(&stdout, "Local snapshots left: 1");
    assert_lacks(&stdout, "Waiting up to");
}

#[test]
fn a_failed_removal_exits_1_and_the_rest_goes_on() {
    let scratch = Scratch::new("failed-removal");
    if !modes_are_enforced(&scratch) {
        return;
    }
    put(&scratch.tree("app/Cargo.toml"));
    let locked = scratch.tree("app/target/locked");
    put(&locked.join("stuck.o"));
    // Sorts after app, so it runs after the failure
    put(&scratch.tree("web/package.json"));
    put(&scratch.tree("web/node_modules/a.js"));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

    let output = scratch.mclean().arg("-y").output().unwrap();

    assert_eq!(output.status.code(), Some(1));
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert_has(&stdout, "Cleanup completed with failures");
    assert_has(&stdout, "Failed to remove: 1");
    assert_has(&stdout, "Rust target directories removed: 0");
    assert_has(&stderr, "Trying alternative method");
    assert_has(&stderr, "rm command failed");
    assert!(locked.join("stuck.o").exists());
    assert!(scratch.tree("app/Cargo.toml").exists());
    assert!(!scratch.tree("web/node_modules").exists());
    let calls = scratch.calls();
    assert!(calls.iter().any(|call| call == SYSTEM_PRUNE));
    assert!(calls.iter().any(|call| call == BUILDER_PRUNE));
}

#[test]
fn a_context_on_another_machine_is_never_pruned() {
    for (test, context) in [
        ("tcp", "remote tcp://10.0.0.1:2376"),
        ("ssh", "box ssh://me@box"),
        ("forwarded", "fwd unix:///tmp/prod.sock"),
        ("no-host", "onlyname"),
    ] {
        let scratch = Scratch::new(&format!("context-{test}"));
        scratch.project_tree();
        let output = scratch
            .mclean()
            .arg("-y")
            .env("FAKE_CONTEXT", context)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{context}");
        scratch.assert_planned_items_gone();
        let stdout = text(&output.stdout);
        assert_has(&stdout, "Warning: skipping Docker");
        assert_has(&stdout, "Docker skipped: ");
        assert_has(&stdout, "Cleanup completed with warnings");
        assert_eq!(scratch.calls(), [INSPECT, LIST, DF, DF], "{context}");
    }
}

#[test]
fn no_docker_is_a_warning() {
    let scratch = Scratch::new("no-docker");
    scratch.project_tree();
    fs::remove_file(scratch.root.join("bin/docker")).unwrap();
    let output = scratch.mclean().arg("-y").output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    scratch.assert_planned_items_gone();
    let stdout = text(&output.stdout);
    assert_has(&stdout, "Warning: skipping Docker: docker not found");
    assert_has(&stdout, "Docker skipped: docker not found");
    assert_has(&stdout, "Cleanup completed with warnings");
}

#[test]
fn a_daemon_that_is_down_is_a_warning() {
    let scratch = Scratch::new("daemon-down");
    scratch.project_tree();
    let output = scratch
        .mclean()
        .arg("-y")
        .env("FAKE_SYSTEM_DF_FAILS", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    scratch.assert_planned_items_gone();
    let stdout = text(&output.stdout);
    assert_has(&stdout, "Warning: skipping Docker");
    // Without Docker the plan's own size decides, and nothing is waited for
    assert_has(&stdout, "No thinning: this plan removes less than 1.00 GiB");
    assert_lacks(&stdout, "Then wait up to");
    assert_eq!(scratch.calls(), [INSPECT, SYSTEM_DF, LIST, DF, DF]);
}

#[test]
fn a_failed_prune_is_a_warning_and_the_next_one_still_runs() {
    let scratch = Scratch::new("prune-fails");
    scratch.project_tree();
    let output = scratch
        .mclean()
        .arg("-y")
        .env("FAKE_PRUNE_FAILS", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert_has(&stdout, "Cleanup completed with warnings");
    assert_has(&stdout, "Warnings: 1");
    assert_has(&text(&output.stderr), "prune failed");
    // The failed prune counts nothing, the other one 0B: nothing to wait for
    assert_eq!(scratch.calls(), pruned_then(&[DF]));
    assert_lacks(&stdout, "Docker's prunes reclaimed");
}

#[test]
fn df_and_tmutil_problems_are_warnings() {
    let scratch = Scratch::new("df-fails");
    scratch.project_tree();
    let output = scratch
        .mclean()
        .arg("-y")
        .env("FAKE_DF_FAILS", "1")
        .env("FAKE_TMUTIL_FAILS", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    scratch.assert_planned_items_gone();
    let stderr = text(&output.stderr);
    assert_has(&stderr, "Warning: cannot list local snapshots");
    assert_has(&stderr, "Warning: cannot measure free space");
    let stdout = text(&output.stdout);
    assert_has(&stdout, "Cleanup completed with warnings");
    // No base to compare with: no wait
    assert_lacks(&stdout, "Waiting up to");
}

#[test]
fn off_the_startup_volume_nothing_is_thinned() {
    let scratch = Scratch::new("other-volume");
    let output = scratch
        .mclean()
        .current_dir("/dev")
        .arg("--dry-run")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = text(&output.stdout);
    assert_has(
        &stdout,
        "No thinning: this directory is not on the startup volume",
    );
    assert_lacks(&stdout, "tmutil");
    assert_lacks(&stdout, "Then wait up to");
    assert_eq!(scratch.calls(), [INSPECT, SYSTEM_DF]);
}

#[test]
fn an_empty_tree_without_docker_has_nothing_to_clean() {
    let scratch = Scratch::new("empty-no-docker");
    fs::remove_file(scratch.root.join("bin/docker")).unwrap();
    let output = scratch.mclean().output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert_has(&stdout, "Nothing to clean.");
    assert_has(&stdout, "may still hold deleted files");
    assert_lacks(&stdout, "Proceed?");
    // --fast still says what it keeps: none here
    let output = scratch.mclean().arg("--fast").output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert_has(&stdout, "Keep 0 node_modules (--fast: not scanned)\n");
    assert_has(&stdout, "Nothing to clean.");
}

#[test]
fn an_empty_tree_with_docker_still_asks_and_prunes() {
    let scratch = Scratch::new("empty-docker");
    let output = answering(&mut scratch.mclean(), "y\n");
    assert_eq!(output.status.code(), Some(0));
    assert_has(&text(&output.stdout), "Total removed (files): 0 B");
    assert_eq!(scratch.calls(), pruned_then(&[DF]));
}

#[test]
fn without_a_snapshot_holding_files_the_run_waits_for_docker() {
    let scratch = Scratch::new("wait");
    scratch.project_tree();
    let output = scratch
        .mclean()
        .arg("-y")
        .env("FAKE_DF_MARK", scratch.tree("js/node_modules"))
        .env("FAKE_DATALESS", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    // One sample: Docker's 120 MB is there at once
    assert_eq!(scratch.calls(), pruned_then(&[DF, DF]));
    let stdout = text(&output.stdout);
    for line in [
        "Waiting up to 60 s for Docker to return the space to macOS...\n",
        "Docker's prunes reclaimed 114.44 MiB by Docker's count; free space rose 114.44 MiB, measured 0 s after the prunes\n",
        "Cleanup completed successfully!",
        "Free space: 1.00 MiB before, 116.44 MiB after (gained 115.44 MiB)",
    ] {
        assert_has(&stdout, line);
    }
    // After the prunes, before the status
    let wait = stdout.find("Waiting up to").unwrap();
    assert!(stdout.find("Docker reclaimed: 0B").unwrap() < wait);
    assert!(wait < stdout.find("Cleanup completed").unwrap());
    assert_lacks(&stdout, "may still hold deleted files");
    assert_lacks(&stdout, "Docker may still be returning space");
}

#[test]
fn docker_alone_can_make_thinning_due() {
    let scratch = Scratch::new("docker-thins");
    let output = scratch
        .mclean()
        .arg("-y")
        .env("FAKE_RECLAIMED", "1.2GB")
        .env("FAKE_RETURNED_KIB", "1171875")
        .env("FAKE_DATALESS", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(scratch.calls(), pruned_then(&[THIN, DF, LIST, DF]));
    let stdout = text(&output.stdout);
    for line in [
        "Total removed (files): 0 B",
        "Docker reclaimed: 1.2GB",
        "Running: tmutil thinlocalsnapshots / 99999999999 4",
        "Docker's prunes reclaimed 1.12 GiB by Docker's count; with thinning, free space rose 2.12 GiB, measured ",
    ] {
        assert_has(&stdout, line);
    }
}

#[test]
fn the_wait_polls_until_the_space_arrives() {
    let scratch = Scratch::new("wait-polls");
    let started = Instant::now();
    let output = scratch
        .mclean()
        .arg("-y")
        .env("FAKE_DATALESS", "1")
        .env("FAKE_RETURN_AFTER", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    // Nothing at the first sample, Docker's space at the second, 1 s later
    assert_eq!(scratch.calls(), pruned_then(&[DF, DF, DF]));
    assert!(started.elapsed() >= Duration::from_secs(1));
    let stdout = text(&output.stdout);
    assert_has(
        &stdout,
        "Docker's prunes reclaimed 114.44 MiB by Docker's count; free space rose 114.44 MiB, measured 1 s after the prunes\n",
    );
    assert_lacks(&stdout, "Docker may still be returning space");
}

#[test]
fn nothing_reclaimed_means_no_wait() {
    // Nothing, and less than other programs' noise
    for reclaimed in ["0B", "2.1kB"] {
        let scratch = Scratch::new(&format!("no-wait-{reclaimed}"));
        let output = scratch
            .mclean()
            .arg("-y")
            .env("FAKE_RECLAIMED", reclaimed)
            .env("FAKE_DATALESS", "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(scratch.calls(), pruned_then(&[DF]), "{reclaimed}");
        let stdout = text(&output.stdout);
        assert_has(&stdout, &format!("Docker reclaimed: {reclaimed}\n"));
        assert_lacks(&stdout, "Waiting up to");
        assert_lacks(&stdout, "Docker's prunes reclaimed");
    }
}

#[test]
fn a_failed_thinning_means_no_wait() {
    const GIB: u64 = 1 << 30;
    // 1 GiB of removals and Docker's 120 MB make thinning due, but it fails: the snapshot still
    // holds Docker's older data, so there is nothing to wait for
    let at = |each| (GIB - 1) / each + 1;
    let (calls, stdout) = run_with_clones("thin-fails", at, &[("FAKE_THIN_FAILS", "1")]);
    assert_eq!(calls, pruned_then(&[THIN, LIST, DF]));
    assert_has(
        &stdout,
        "Docker's prunes reclaimed 114.44 MiB by Docker's count; not waited for: local snapshots of / hold Docker's older data until they are thinned\n",
    );
    assert_lacks(&stdout, "Waiting up to");
}

#[test]
fn a_count_mclean_cannot_read_is_still_reported() {
    let scratch = Scratch::new("unreadable-count");
    let output = scratch
        .mclean()
        .arg("-y")
        .env("FAKE_RECLAIMED", "1.2ZB")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(scratch.calls(), pruned_then(&[DF]));
    let stdout = text(&output.stdout);
    assert_has(&stdout, "Docker reclaimed: 1.2ZB\n");
    assert_has(
        &stdout,
        "Docker's prunes reclaimed an amount mclean could not read; not waited for: local snapshots of / hold Docker's older data until they are thinned\n",
    );
}

#[test]
fn an_unreadable_start_directory_exits_1_before_anything_runs() {
    let scratch = Scratch::new("unreadable-start");
    if !modes_are_enforced(&scratch) {
        return;
    }
    let tree = scratch.tree("");
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o311)).unwrap();
    let output = scratch.mclean().arg("-y").output().unwrap();
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_has(&text(&output.stderr), "cannot read the current directory");
    assert!(scratch.calls().is_empty());
}

#[test]
fn a_closed_stdout_and_stderr_do_not_stop_the_run() {
    // Only stdout closed
    let scratch = Scratch::new("closed-stdout");
    scratch.project_tree();
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    let status = scratch
        .mclean()
        .arg("-y")
        .stdout(writer)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(0));
    scratch.assert_planned_items_gone();
    assert_eq!(scratch.calls(), pruned_then(&[DF]));

    // Both, with a warning on the way: no docker
    let scratch = Scratch::new("closed-both");
    scratch.project_tree();
    fs::remove_file(scratch.root.join("bin/docker")).unwrap();
    let (reader, writer) = io::pipe().unwrap();
    let stderr = writer.try_clone().unwrap();
    drop(reader);
    let status = scratch
        .mclean()
        .arg("-y")
        .stdout(writer)
        .stderr(stderr)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(0));
    scratch.assert_planned_items_gone();

    // A bad argument still exits 2
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    let status = scratch
        .mclean()
        .arg("--bogus")
        .stderr(writer)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
}

#[test]
fn a_name_in_the_tree_cannot_draw_on_the_terminal() {
    let scratch = Scratch::new("hostile-name");
    let name = "x\u{1b}[2J\nRemove target: fake (1 B)";
    put(&scratch.tree(&format!("{name}/package.json")));
    put(&scratch.tree(&format!("{name}/node_modules/a.js")));
    let output = scratch.mclean().arg("--dry-run").output().unwrap();
    let stdout = text(&output.stdout);
    assert_lacks(&stdout, "\u{1b}");
    assert_lacks(&stdout, "\nRemove target: fake");
    assert_has(&stdout, "x\\u{1b}[2J\\nRemove target: fake (1 B)");
    assert!(!text(&output.stderr).contains('\u{1b}'));
}

// Reads stdout up to the prompt, swaps things while mclean waits there, answers yes
#[test]
fn a_swap_at_the_prompt_is_skipped() {
    let scratch = Scratch::new("swap");
    put(&scratch.tree("web/package.json"));
    put(&scratch.tree("web/node_modules/w.js"));
    put_old(&scratch.tree("svc/logs/devnet/agent/thesis.2026-01-01"));
    // Outside: the same shape, so only their identity tells them from the planned items
    put(&scratch.outside("proj/package.json"));
    put(&scratch.outside("proj/node_modules/v.js"));
    put_old(&scratch.outside("victim/thesis.2026-01-01"));

    let mut child = scratch
        .mclean()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut seen = Vec::new();
    while !seen.ends_with(PROMPT) {
        let mut buffer = [0; 4096];
        let read = stdout.read(&mut buffer).unwrap();
        assert!(read > 0, "no prompt in:\n{}", text(&seen));
        seen.extend_from_slice(&buffer[..read]);
    }
    assert!(scratch.tree("web/node_modules/w.js").exists());
    assert_eq!(scratch.calls(), [INSPECT, SYSTEM_DF, LIST]);

    let moved = scratch.root.join("moved");
    fs::create_dir(&moved).unwrap();
    fs::rename(scratch.tree("web"), moved.join("web")).unwrap();
    symlink(scratch.outside("proj"), scratch.tree("web")).unwrap();
    let agent = scratch.tree("svc/logs/devnet/agent");
    fs::rename(&agent, moved.join("agent")).unwrap();
    symlink(scratch.outside("victim"), &agent).unwrap();

    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"y\n").unwrap();
    drop(stdin);
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let status = child.wait().unwrap();

    assert_eq!(status.code(), Some(0));
    assert!(scratch.outside("proj/node_modules/v.js").exists());
    assert!(scratch.outside("victim/thesis.2026-01-01").exists());
    assert!(moved.join("web/node_modules/w.js").exists());
    assert!(moved.join("agent/thesis.2026-01-01").exists());
    assert_has(&rest, "Skipped (changed since the scan): 2\n");
    assert_has(&rest, "Cleanup completed with warnings");
}

// lsof's lines for cargo building in target
fn cargo_in(target: &Path) -> String {
    let target = fs::canonicalize(target).unwrap();
    let lock = target.join("debug/.cargo-build-lock");
    format!("p70\nccargo\nfcwd\nn/\nf5\nn{}", lock.display())
}

#[test]
fn a_target_in_use_stays_in_both_modes() {
    for (mode, args) in [("plain", &["-y"][..]), ("fast", &["-y", "--fast"])] {
        let scratch = Scratch::new(&format!("in-use-{mode}"));
        scratch.project_tree();
        let target = scratch.tree("rs/target");
        let output = scratch
            .mclean()
            .args(args)
            .env("FAKE_LSOF", cargo_in(&target))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert!(scratch.tree("rs/target/debug/app").exists());
        assert!(!scratch.tree("js/.next").exists());
        assert_eq!(scratch.tree("js/node_modules").exists(), mode == "fast");
        let stdout = text(&output.stdout);
        let kept = format!(
            "Keep target: {}: in use by cargo (pid 70)\n",
            target.display()
        );
        for line in [
            kept.as_str(),
            "Rust target directories removed: 0 (0 B)\n",
            "Left alone because a program used them: 1\n",
            "Cleanup completed successfully!",
        ] {
            assert_has(&stdout, line);
        }
        // It is not sized, and the plan says it before the total
        assert_lacks(&text(&output.stderr), "Sizing target");
        assert!(stdout.find(&kept).unwrap() < stdout.find("\nTo remove: ").unwrap());
        // ps and lsof for the preview, and both again for the removals
        let calls = scratch.all_calls();
        assert_eq!(calls[..2], [PS, LSOF]);
        let removals = calls.iter().skip(2).position(|call| call == LSOF).unwrap() + 2;
        assert_eq!(calls[removals - 1], PS);
        assert!(calls.iter().position(|call| call == DF).unwrap() < removals);
    }
}

#[test]
fn a_build_started_at_the_prompt_keeps_its_target() {
    let scratch = Scratch::new("in-use-later");
    scratch.project_tree();
    let target = scratch.tree("rs/target");
    let mut child = scratch
        .mclean()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut seen = Vec::new();
    while !seen.ends_with(PROMPT) {
        let mut buffer = [0; 4096];
        let read = stdout.read(&mut buffer).unwrap();
        assert!(read > 0, "no prompt in:\n{}", text(&seen));
        seen.extend_from_slice(&buffer[..read]);
    }
    assert_has(
        &text(&seen),
        &format!("Remove target: {}", target.display()),
    );
    fs::write(scratch.root.join("lsof-now"), cargo_in(&target) + "\n").unwrap();
    child.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert!(scratch.tree("rs/target/debug/app").exists());
    assert!(!scratch.tree("js/node_modules").exists());
    let kept = format!(
        "Keep target: {}: in use by cargo (pid 70)\n",
        target.display()
    );
    assert_has(&rest, &kept);
    assert_lacks(&rest, "Removing target");
    assert_has(&rest, "Left alone because a program used them: 1\n");
}

#[test]
fn without_ps_or_lsof_no_build_folder_goes() {
    // From the first question on, or only by the time of the removals
    for (name, from) in [("LSOF", "1"), ("LSOF", "2"), ("PS", "1"), ("PS", "2")] {
        let scratch = Scratch::new(&format!("untold-{name}-{from}"));
        scratch.project_tree();
        let output = scratch
            .mclean()
            .arg("-y")
            .env(format!("FAKE_{name}_FAILS_FROM"), from)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        for path in BUILD_DIRS {
            assert!(scratch.tree(path).exists(), "{path} was removed");
        }
        // The rest goes as ever
        for path in OLD_LOGS.iter().chain(O1JS_KEYS) {
            assert!(!scratch.tree(path).exists(), "{path} is still there");
        }
        let stdout = text(&output.stdout);
        let kept = format!(
            "Keep target: {}: cannot tell which programs use it\n",
            scratch.tree("rs/target").display()
        );
        assert_has(&stdout, &kept);
        assert_has(&stdout, "Warnings: 1 (see above)\n");
        let stderr = text(&output.stderr);
        let warning = "Warning: build folders left alone: cannot tell which programs use them: ";
        assert_eq!(stderr.matches(warning).count(), 1, "{stderr}");
    }
}

#[test]
fn what_no_build_brings_back_stays() {
    let scratch = Scratch::new("kept-in-git");
    scratch.project_tree();
    fs::create_dir(scratch.tree(".git")).unwrap();
    put(&scratch.tree("rs/target/deploy/app-keypair.json"));
    let output = scratch
        .mclean()
        .arg("-y")
        .env("FAKE_TRACKED", "js/node_modules/x")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(scratch.tree("js/node_modules/a/index.js").exists());
    assert!(scratch.tree("rs/target/deploy/app-keypair.json").exists());
    assert!(!scratch.tree("rs/target/debug").exists());
    assert!(!scratch.tree("js/.next").exists());
    let stdout = text(&output.stdout);
    for line in [
        format!(
            "Keep node_modules: {}: git tracks 1 file in it\n",
            scratch.tree("js/node_modules").display()
        ),
        format!(
            "Keep 1 Solana program keypair(s) in {}: no build makes the same one again\n",
            scratch.tree("rs/target/deploy").display()
        ),
        "Rust target directories removed: 1 (".to_string(),
    ] {
        assert_has(&stdout, &line);
    }
    assert_lacks(&stdout, "Left alone because a program used them");
    // git fails: the build folders stay
    let scratch = Scratch::new("git-fails");
    scratch.project_tree();
    fs::create_dir(scratch.tree(".git")).unwrap();
    let output = scratch
        .mclean()
        .arg("-y")
        .env("FAKE_GIT_FAILS", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    for path in BUILD_DIRS {
        assert!(scratch.tree(path).exists(), "{path} was removed");
    }
    assert_has(&text(&output.stdout), "Warnings: 3 (see above)\n");
}

#[test]
fn started_among_programs_data_only_checkouts_are_cleaned() {
    let scratch = Scratch::new("data-start");
    for dir in [".local/share/tool", ".local/share/work/clone"] {
        put(&scratch.home(&format!("{dir}/Cargo.toml")));
        put(&scratch.home(&format!("{dir}/target/x")));
    }
    fs::create_dir(scratch.home(".local/share/work/clone/.git")).unwrap();
    for (start, args) in [(".local", &["-n"][..]), (".local/share", &["-y", "--fast"])] {
        let output = scratch
            .mclean_at_home()
            .current_dir(scratch.home(start))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        let stdout = text(&output.stdout);
        let place = format!(
            "Not scanned: anything but git checkouts in {}, where programs keep their data\n",
            scratch.home(".local").display()
        );
        assert_has(&stdout, &place);
        let target = scratch.home(".local/share/work/clone/target");
        assert_has(&stdout, &format!("Remove target: {}", target.display()));
        assert_lacks(&stdout, "share/tool");
    }
    assert!(!scratch.home(".local/share/work/clone/target").exists());
    assert!(scratch.home(".local/share/tool/target/x").exists());
}

// A folder as Cargo makes one for a build
fn put_cargo(dir: &Path) {
    put(&dir.join(".rustc_info.json"));
    put(&dir.join("debug/.cargo-lock"));
    put(&dir.join("debug/deps/x"));
    let tag = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";
    fs::write(dir.join("CACHEDIR.TAG"), tag).unwrap();
}

// The build folders a preview says it removes, sorted: "Remove target: <path> (<size>)"
fn planned_dirs(stdout: &str) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("Remove "))
        .filter_map(|line| line.split_once(": ").map(|(_, dir)| dir))
        .filter(|dir| dir.starts_with('/'))
        .filter_map(|dir| dir.rsplit_once(" (").map(|(path, _)| PathBuf::from(path)))
        .collect();
    dirs.sort();
    dirs
}

// Projects in the home folder and where coding agents work, and what those keep there. The Rust
// build folders of the agents' places, and all that goes with it or stays.
fn agents_home(scratch: &Scratch) -> Vec<PathBuf> {
    let home = |path: &str| scratch.home(path);
    let work = [
        ".claude/worktrees/one",
        ".claude-worktrees/one",
        ".codex/worktrees/one",
        ".cursor/worktrees/one",
        ".gemini/antigravity/brain/one/scratch",
        ".gemini/antigravity/worktrees/one",
    ];
    let theirs = [".claude/plugins/tool", ".gemini/extensions/tool", ".tool"];
    for dir in work.iter().chain(&theirs).chain(&["w/app"]) {
        let dir = home(dir);
        for file in [
            "Cargo.toml",
            "target/debug/x",
            "package.json",
            "node_modules/a/x",
            ".next/x",
            "src/main.rs",
        ] {
            put(&dir.join(file));
        }
        put_old(&dir.join("logs/devnet/old"));
        put_cargo(&dir.join("out dir"));
    }
    put_cargo(&home("w/shared"));
    put(&home("w/shared/notes/x"));
    let mut rust: Vec<PathBuf> = work
        .iter()
        .flat_map(|dir| ["out dir", "target"].map(|name| home(dir).join(name)))
        .collect();
    rust.sort();
    rust
}

#[test]
fn where_coding_agents_work_only_rust_build_folders_go() {
    let scratch = Scratch::new("agents");
    let rust = agents_home(&scratch);
    let home = scratch.home("");
    let gemini: Vec<PathBuf> = rust
        .iter()
        .filter(|dir| dir.starts_with(scratch.home(".gemini")))
        .cloned()
        .collect();
    let of = |name: &str| scratch.home("w/app").join(name);
    let project = |fast: bool| {
        let mut dirs = vec![of(".next"), of("out dir"), of("target")];
        if !fast {
            dirs.push(of("node_modules"));
        }
        dirs.push(of("logs/devnet/old"));
        dirs
    };
    let all = |fast: bool| [rust.clone(), project(fast)].concat();
    let holding = format!(
        "Keep target: {}: it also holds notes\n",
        scratch.home("w/shared").display()
    );
    let not_scanned = format!(
        "Not scanned: anything but the worktrees and scratch folders in {}, where a coding agent keeps its programs and data; only Rust build folders are cleaned there\n",
        scratch.home(".gemini").display()
    );
    let nothing = format!(
        "Not scanned: a coding agent keeps its programs and data in {}, and only its worktrees and scratch folders are cleaned\n",
        scratch.home(".claude").display()
    );
    for (start, going, said) in [
        ("", [all(false), all(true)], &holding),
        (".gemini", [gemini.clone(), gemini], &not_scanned),
        (".claude/plugins", [vec![], vec![]], &nothing),
    ] {
        for (going, args) in going.iter().zip([&["-n"][..], &["-n", "--fast"]]) {
            agents_home(&scratch);
            let before = scratch.listing();
            let run = |args: &[&str]| {
                let mut run = scratch.mclean_at_home();
                let output = run.current_dir(home.join(start)).args(args).output();
                let output = output.unwrap();
                assert_eq!(output.status.code(), Some(0), "{start} {args:?}");
                text(&output.stdout)
            };
            // The preview names them all and touches nothing
            let stdout = run(args);
            assert_has(&stdout, said);
            let mut dirs: Vec<PathBuf> = going.clone();
            dirs.retain(|path| !path.ends_with("old"));
            dirs.sort();
            assert_eq!(planned_dirs(&stdout), dirs, "{start} {args:?}");
            assert_eq!(scratch.listing(), before, "{start} {args:?}");
            // A confirmed run removes those, whole, and nothing else
            let stdout = run(&[&["-y"], &args[1..]].concat());
            assert_lacks(&stdout, "Skipped");
            let left: Vec<PathBuf> = before
                .iter()
                .filter(|path| !going.iter().any(|gone| path.starts_with(gone)))
                .cloned()
                .collect();
            assert_eq!(scratch.listing(), left, "{start} {args:?}");
        }
    }
}

// The real git, on an index of the test's. A variable says how to read names or names another
// repository, as a hook of that one gets them; and git's messages are read in English.
#[test]
fn files_git_tracks_are_found_whatever_its_variables_say() {
    let scratch = Scratch::new("pathspecs");
    let git = |args: &[&str]| {
        let mut git = Command::new("/usr/bin/git");
        git.current_dir(scratch.tree("")).args(args);
        git.env("GIT_CONFIG_GLOBAL", "/dev/null");
        assert!(git.status().unwrap().success(), "{args:?}");
    };
    put_cargo(&scratch.tree("w/out"));
    git(&["init", "--quiet"]);
    git(&["add", "w/out/debug/deps/x"]);
    let real = "[ \"$LC_ALL\" = C ] || exit 1; exec /usr/bin/git \"$@\"";
    scratch.fake("git", real);
    let other = scratch.outside("other");
    fs::create_dir_all(&other).unwrap();
    git(&["init", "--quiet", other.to_str().unwrap()]);
    let kept = format!(
        "Keep target: {}: git tracks 1 file in it\n",
        scratch.tree("w/out").display()
    );
    for (variable, value) in [
        ("GIT_LITERAL_PATHSPECS", PathBuf::from("1")),
        ("GIT_DIR", other.join(".git")),
        ("GIT_INDEX_FILE", other.join(".git/index")),
        ("GIT_WORK_TREE", scratch.root.clone()),
    ] {
        let mut run = scratch.mclean();
        run.arg("-n").env("HOME", scratch.home(""));
        let output = run.env(variable, value).output();
        assert_has(&text(&output.unwrap().stdout), &kept);
    }
}

#[test]
fn a_build_folder_cargo_made_stays_while_a_program_uses_it() {
    for args in [&["-y"][..], &["-y", "--fast"]] {
        let scratch = Scratch::new("told-in-use");
        let (busy, idle) = (scratch.tree("w/busy"), scratch.tree("w/idle"));
        put_cargo(&busy);
        put_cargo(&idle);
        let output = scratch
            .mclean()
            .args(args)
            .env("FAKE_LSOF", cargo_in(&busy))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        let stdout = text(&output.stdout);
        let kept = format!("Keep target: {}: in use by cargo (pid ", busy.display());
        assert_has(&stdout, &kept);
        assert_has(&stdout, "Rust target directories removed: 1 (");
        assert!(busy.join("debug/deps/x").exists() && !idle.exists());
    }
}

// The real folder, in a dry run: the rule is all that keeps the walk out
#[cfg(target_os = "macos")]
#[test]
fn a_run_from_a_system_folder_scans_nothing() {
    let scratch = Scratch::new("system-start");
    for (start, folder) in [("/Library/Fonts", "/Library"), ("/usr/share", "/usr")] {
        let output = scratch
            .mclean()
            .arg("-n")
            .current_dir(start)
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = text(&output.stdout);
        let held =
            format!("Not scanned: macOS and installed programs keep their files in {folder}\n");
        assert_has(&stdout, &held);
        assert_has(&stdout, "To remove: 0 directories (0 B), ");
        assert_lacks(&stdout, "Keep ");
    }
}

// The info tests stop before HOME is read: a whole run walks the real /Applications and
// /opt/homebrew, and a parsing mistake must never walk the home folder during make check. The unit
// tests in src/info.rs run all of it on scratch trees.
#[test]
fn info_arguments() {
    let scratch = Scratch::new("info-arguments");
    scratch.project_tree();
    let before = scratch.listing();
    // A cleanup's flags with info, or --all without it, start nothing
    let refused: [&[&str]; 8] = [
        &["--all"],
        &["--all", "-y"],
        &["info", "-n"],
        &["info", "--dry-run"],
        &["-y", "info"],
        &["info", "--yes"],
        &["info", "--fast"],
        &["info", "--info"],
    ];
    for args in refused {
        let output = scratch.mclean().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_has(&text(&output.stderr), "Usage: mclean");
    }
    let output = scratch.mclean().args(["info", "--help"]).output().unwrap();
    assert!(output.status.success());
    assert_has(&text(&output.stdout), "\n       mclean info [--all]\n");
    let output = scratch.mclean().args(["-V", "info"]).output().unwrap();
    assert!(output.status.success());
    let version = format!("mclean {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(text(&output.stdout), version);
    assert_eq!(scratch.listing(), before);
    assert!(scratch.calls().is_empty());
}

#[test]
fn info_needs_home() {
    let scratch = Scratch::new("info-home");
    // Scratch::command clears the environment, so the first has no HOME at all
    let homes = [
        None,
        Some(PathBuf::new()),
        Some(PathBuf::from("relative/home")),
        Some(scratch.root.join("missing")),
    ];
    for home in &homes {
        let mut command = scratch.mclean();
        command.arg("info");
        if let Some(home) = home {
            command.env("HOME", home);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{home:?}");
        assert!(output.stdout.is_empty(), "{home:?}");
        assert_has(&text(&output.stderr), "Error: ");
    }
    assert!(scratch.calls().is_empty());
}

#[test]
fn info_all_needs_a_terminal() {
    let scratch = Scratch::new("info-all");
    // stdin is closed: nobody could answer macOS
    let output = scratch
        .mclean()
        .args(["info", "--all"])
        .env("HOME", scratch.tree(""))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let refusal = "mclean info --all can make macOS ask for access; run it in a terminal";
    assert_has(&text(&output.stderr), refusal);
    assert!(scratch.calls().is_empty());
}

// The calls as strings: some are built at run time
fn owned(calls: &[&str]) -> Vec<String> {
    calls.iter().map(|call| call.to_string()).collect()
}

#[test]
fn home_caches_go_in_a_confirmed_run_but_what_a_program_uses() {
    let scratch = Scratch::new("home-caches");
    let ps = scratch.home_caches();
    let output = scratch
        .mclean_at_home()
        .arg("-y")
        .env("FAKE_PS", &ps)
        .output()
        .unwrap();
    let stdout = text(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    scratch.assert_home_caches_cleaned();
    // ps for the preview and again right before the caches go, which is before the prunes; uv runs
    // on its cache
    let uv = format!(
        "uv cache prune --cache-dir {}",
        scratch.home(".cache/uv").display()
    );
    let mut expected = owned(&[PS, INSPECT, SYSTEM_DF, LIST, DF, PS]);
    expected.push(uv);
    expected.extend(owned(&[DF, SYSTEM_PRUNE, BUILDER_PRUNE, DF]));
    assert_eq!(scratch.calls(), expected);
    for line in [
        "Home caches (machine-wide; programs download or rebuild them when needed):\n",
        "Remove ~/.npm/_cacache (",
        "): npm's download cache; npm downloads packages again\n",
        "Remove 1 folder in ~/.npm/_npx (",
        "Keep ~/.npm/_npx/1a2b: in use by server (pid 50)\n",
        "Skip ~/.cargo/registry/src: in use by rustc (pid 40)\n",
        "Remove 1 entry in ~/Library/Caches/Homebrew (",
        "): Homebrew's downloads; brew downloads a bottle again to install it\n",
        "Remove 1 older version in ~/.pulumi/plugins (",
        "), the newest of each plugin kept: Pulumi's plugins; pulumi installs a version a program needs\n",
        "Remove v3, v10 in ~/Library/pnpm/store (",
        "), the newest (v11) kept: pnpm's older store generations; an older pnpm that a project pins (packageManager) downloads into its generation again when it installs\n",
        "Remove 1 file older than 30 days in ~/Library/Logs (",
        "Run: uv cache prune --cache-dir ~/.cache/uv (uv's cache: it removes only what nothing uses)\n",
        "Remove 1 older extension version in ~/.cursor/extensions (",
        "), which the editor marked obsolete: Cursor's extensions\n",
        "Skip ~/.gradle/caches: a symbolic link, never followed\n",
        "Home caches to remove: ",
        "Then wait up to 60 s for Docker",
        // The run: every folder set aside, uv, then the deletions
        "Removing ~/.npm/_cacache (",
        "  Removed 2 files (1.0KiB)\n",
        "Deleting the 8 folders set aside (",
        "Home caches cleaned: 9 (",
        "Left alone because a program used them: 2\n",
        "Cleanup completed successfully!",
    ] {
        assert_has(&stdout, line);
    }
    // Before Docker's prunes, after the preview; nothing is deleted before all is set aside
    let removing = stdout.find("Removing ~/.npm/_cacache").unwrap();
    assert!(stdout.find("Home caches to remove: ").unwrap() < removing);
    let deleting = stdout.find("Deleting the 8 folders set aside").unwrap();
    let last_set_aside = stdout.rfind("Removing ").unwrap();
    assert!(last_set_aside < stdout.find("Running: uv").unwrap());
    assert!(stdout.find("Running: uv").unwrap() < deleting);
    assert!(deleting < stdout.find("Docker reclaimed: 120MB").unwrap());
    assert_lacks(&stdout, "yarn");
}

#[test]
fn the_scan_leaves_the_home_caches_and_programs_data_alone() {
    let scratch = Scratch::new("home-scan");
    // Installed tools and programs keep node_modules by a package.json too
    for dir in [
        "proj",
        ".npm/_npx/3c4d",
        ".config/tool",
        "Library/pnpm/global/5",
        "go/pkg/mod/example.com/m@v1.0.0",
        "work/.mclean-removing-99-0",
    ] {
        put(&scratch.home(&format!("{dir}/package.json")));
        put(&scratch.home(&format!("{dir}/node_modules/x/index.js")));
    }
    let home = fs::canonicalize(scratch.home("")).unwrap();
    let before = scratch.listing();
    let planned = |stdout: &str| -> Vec<String> {
        stdout
            .lines()
            .filter_map(|line| line.strip_prefix("Remove node_modules: "))
            .filter_map(|rest| rest.rsplit_once(" (").map(|(path, _)| path.to_string()))
            .collect()
    };
    // From the home folder: only the project's
    let output = scratch
        .mclean_at_home()
        .arg("-n")
        .current_dir(&home)
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = text(&output.stdout);
    let project = home.join("proj/node_modules").display().to_string();
    assert_eq!(planned(&stdout), [project]);
    let skipped = format!(
        "Not scanned: Library, Applications, Pictures, Movies, Music and the hidden folders in {}, where programs and macOS keep their data, but for the worktrees and scratch folders of coding agents, where only Rust build folders are cleaned\n",
        home.display()
    );
    assert_has(&stdout, &skipped);
    // The home caches go by their own rules
    assert_has(&stdout, "Remove 1 folder in ~/.npm/_npx (");
    assert_has(&stdout, "Remove ~/go/pkg/mod (");
    assert_lacks(&stdout, ".mclean-removing-99-0");
    // From inside a cache: nothing for the scan, with or without --fast
    let inside = home.join(".npm/_npx/3c4d");
    for args in [&["-n"][..], &["-n", "--fast"]] {
        let output = scratch
            .mclean_at_home()
            .args(args)
            .current_dir(&inside)
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = text(&output.stdout);
        let held = format!(
            "Not scanned: {} is in the home cache {}, which the home caches below cover\n",
            inside.display(),
            home.join(".npm/_npx").display()
        );
        assert_has(&stdout, &held);
        assert!(planned(&stdout).is_empty(), "{stdout}");
        assert_lacks(&stdout, "--fast: not scanned");
        assert_has(&stdout, "Remove 1 folder in ~/.npm/_npx (");
    }
    assert_eq!(scratch.listing(), before);
}

#[test]
fn a_dry_run_lists_the_home_caches_in_both_modes_and_removes_none() {
    let scratch = Scratch::new("home-dry-run");
    let ps = scratch.home_caches();
    let before = scratch.listing();
    for args in [&["-n"][..], &["-n", "--fast"]] {
        let output = scratch
            .mclean_at_home()
            .args(args)
            .env("FAKE_PS", &ps)
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = text(&output.stdout);
        assert_has(&stdout, "Remove ~/.npm/_cacache (");
        assert_has(
            &stdout,
            "Skip ~/.cargo/registry/src: in use by rustc (pid 40)",
        );
        assert_has(&stdout, "Dry run: nothing was removed.");
    }
    assert_eq!(scratch.listing(), before);
    // ps for each preview; uv never
    let preview = [PS, INSPECT, SYSTEM_DF, LIST];
    assert_eq!(scratch.calls(), [preview, preview].concat());
}

#[test]
fn without_ps_no_home_cache_goes() {
    // ps fails for the preview: no cache is looked at
    let scratch = Scratch::new("home-no-ps");
    let ps = scratch.home_caches();
    let before = scratch.listing();
    let output = scratch
        .mclean_at_home()
        .arg("-y")
        .env("FAKE_PS", &ps)
        .env("FAKE_PS_FAILS_FROM", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert_has(
        &stdout,
        "Home caches skipped: cannot tell which programs use them: ",
    );
    assert_has(
        &text(&output.stderr),
        "Warning: cannot tell which programs use them: ",
    );
    assert_has(&stdout, "Cleanup completed with warnings (see above).");
    assert_lacks(&stdout, "Home caches cleaned");
    assert_eq!(scratch.listing(), before);
    assert_eq!(scratch.calls(), [&[PS][..], &pruned_then(&[DF])].concat());

    // ps fails right before the removals: all stay
    let scratch = Scratch::new("home-ps-fails-later");
    let ps = scratch.home_caches();
    let before = scratch.listing();
    let output = scratch
        .mclean_at_home()
        .arg("-y")
        .env("FAKE_PS", &ps)
        .env("FAKE_PS_FAILS_FROM", "2")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert_has(&stdout, "Remove ~/.npm/_cacache (");
    assert_has(
        &text(&output.stderr),
        "Warning: home caches left alone: cannot tell which programs use them: ",
    );
    assert_has(&stdout, "Home caches cleaned: 0 (0 B)\n");
    assert_lacks(&stdout, "Removing ~/");
    assert_eq!(scratch.listing(), before);
    let expected = [
        PS,
        INSPECT,
        SYSTEM_DF,
        LIST,
        DF,
        PS,
        DF,
        SYSTEM_PRUNE,
        BUILDER_PRUNE,
        DF,
    ];
    assert_eq!(scratch.calls(), expected);
}

#[test]
fn home_cache_removals_count_toward_thinning() {
    const GIB: u64 = 1 << 30;
    let scratch = Scratch::new("home-thin");
    put_clones(&scratch, &scratch.home(".npm/_cacache"), |each| {
        (GIB - 1) / each + 1
    });
    let output = scratch
        .mclean_at_home()
        .arg("-y")
        .env("FAKE_RECLAIMED", "0B")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = text(&output.stdout);
    assert_has(&stdout, "Home caches cleaned: 1 (");
    assert!(!scratch.home(".npm/_cacache").exists());
    let expected = [
        PS,
        INSPECT,
        SYSTEM_DF,
        LIST,
        DF,
        PS,
        DF,
        SYSTEM_PRUNE,
        BUILDER_PRUNE,
        THIN,
        LIST,
        DF,
    ];
    assert_eq!(scratch.calls(), expected);
    assert_has(&stdout, "Local snapshots left: 1");
}

#[test]
fn only_an_absolute_home_is_used() {
    let scratch = Scratch::new("home-relative");
    // A relative HOME would be read from the start directory
    put(&scratch.tree("home/.npm/_cacache/a"));
    let before = scratch.listing();
    for (home, why) in [
        ("home", "HOME is not an absolute path: home"),
        ("", "HOME is not set"),
    ] {
        let output = scratch
            .mclean()
            .arg("-y")
            .env("HOME", home)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_has(
            &text(&output.stdout),
            &format!("Home caches skipped: {why}\n"),
        );
    }
    assert_eq!(scratch.listing(), before);
    // Without a home folder ps is never asked
    assert!(!scratch.calls().iter().any(|call| call == PS));
    // With nothing else to do, a HOME that cannot be used is a reason, an unset one is not
    for (home, nothing) in [
        ("home", "Nothing to clean in what could be read.\n"),
        ("", "Nothing to clean.\n"),
    ] {
        let output = scratch
            .mclean()
            .arg("-y")
            .env("HOME", home)
            .env("FAKE_SYSTEM_DF_FAILS", "1")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_has(&text(&output.stdout), nothing);
    }
    assert_eq!(scratch.listing(), before);
}

#[test]
fn the_home_folders_volume_is_measured_when_the_start_is_elsewhere() {
    let scratch = Scratch::new("home-volume");
    put(&scratch.home(".npm/_cacache/x"));
    let output = scratch
        .mclean_at_home()
        .current_dir("/dev")
        .arg("-y")
        .output()
        .unwrap();
    let stdout = text(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    assert!(!scratch.home(".npm/_cacache").exists());
    let home = fs::canonicalize(scratch.root.join("home")).unwrap();
    let df_home = format!("df -kP {}", home.display());
    let calls = scratch.calls();
    let measured = calls.iter().filter(|call| **call == df_home).count();
    assert_eq!(measured, 2, "{calls:?}");
    let line = format!("Free space on the volume of {}: ", home.display());
    assert_has(&stdout, &line);
}
