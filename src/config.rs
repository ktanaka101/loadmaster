//! The two config files, as types. A repository commits `.loadmaster.toml`,
//! which declares its tasks; the machine's says what all of them share.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::num::NonZeroU32;
use std::path::{self, Path, PathBuf};
use std::thread::available_parallelism;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, Error as _};

use crate::runner::STOP_SIGNALS;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const REPO_CONFIG_FILE: &str = ".loadmaster.toml";
/// Names the machine's config file.
pub const CONFIG_ENV: &str = "LOADMASTER_CONFIG";
/// Names the directory of the queue and the history log.
pub const STATE_DIR_ENV: &str = "LOADMASTER_STATE_DIR";

/// Left out of the default capacity, for what does not run through loadmaster.
const RESERVED_CORES: u32 = 2;

/// `.loadmaster.toml`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    #[serde(skip)]
    pub path: PathBuf,
    /// The oldest loadmaster that can read the file; see [`parse`].
    #[serde(rename = "min_version")]
    _min_version: Option<String>,
    #[serde(default)]
    pub tasks: BTreeMap<String, Task>,
    #[serde(default)]
    pub resources: BTreeMap<String, Resource>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    #[serde(skip)]
    pub name: String,
    /// One line for `loadmaster guide`.
    pub description: Option<String>,
    /// About how many CPU cores it keeps busy.
    pub weight: NonZeroU32,
    /// It may start with as few cores as this, and sizes itself by the
    /// `LOADMASTER_WEIGHT` it finds in its environment.
    pub min_weight: Option<NonZeroU32>,
    /// How much of each of the file's resources it takes while it runs.
    #[serde(default)]
    pub uses: BTreeMap<String, NonZeroU32>,
    /// What it exits with when it passed.
    #[serde(default = "only_zero")]
    pub ok_exit_codes: Vec<u8>,
    /// What it stops on, cleaning up after itself: `"SIGINT"`, for example.
    #[serde(default = "sigterm", deserialize_with = "stop_signal")]
    pub stop_signal: i32,
    /// A program and its arguments, run where the file is, without a shell.
    pub cmd: Vec<String>,
}

/// How much of it jobs may use at once.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    /// On the machine, unless its config sets another.
    pub capacity: Option<NonZeroU32>,
    pub per_checkout: Option<NonZeroU32>,
}

/// `~/.config/loadmaster/config.toml`; without one, all defaults.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineFile {
    #[serde(rename = "min_version")]
    _min_version: Option<String>,
    /// The weights that may run at once.
    capacity: Option<NonZeroU32>,
    /// Start every job at once and only record it: a baseline for `report`.
    #[serde(default)]
    measure_only: bool,
    /// Start jobs with fewer cores while CPU is busy outside the queue.
    #[serde(default = "yes")]
    adapt_to_outside_cpu: bool,
    /// Capacities of resources, whatever the repositories declare.
    #[serde(default)]
    resources: BTreeMap<String, NonZeroU32>,
}

#[derive(Debug)]
pub struct MachineConfig {
    pub capacity: u32,
    /// Where it came from, in words.
    pub capacity_source: String,
    pub measure_only: bool,
    pub adapt_to_outside_cpu: bool,
    pub resources: BTreeMap<String, NonZeroU32>,
}

fn only_zero() -> Vec<u8> {
    vec![0]
}

fn sigterm() -> i32 {
    libc::SIGTERM
}

fn yes() -> bool {
    true
}

fn stop_signal<'de, D: Deserializer<'de>>(from: D) -> Result<i32, D::Error> {
    let given = String::deserialize(from)?;
    let known = STOP_SIGNALS.iter().find(|(name, _)| *name == given);
    known.map(|&(_, signal)| signal).ok_or_else(|| {
        let names = STOP_SIGNALS.map(|(name, _)| name).join(", ");
        D::Error::custom(format!("expected one of {names}"))
    })
}

impl RepoConfig {
    pub fn discover(start: &Path) -> Result<RepoConfig> {
        Self::load(locate(start)?)
    }

    pub fn load(path: PathBuf) -> Result<RepoConfig> {
        let text = read(&path)?;
        Self::parse(path, &text)
    }

    fn parse(path: PathBuf, text: &str) -> Result<RepoConfig> {
        let mut config: RepoConfig = parse(&path, text)?;
        for (name, task) in &mut config.tasks {
            task.name.clone_from(name);
            if let Some(problem) = task.problem(&config.resources) {
                bail!("{}: task `{name}` {problem}", path.display());
            }
        }
        config.path = path;
        Ok(config)
    }

    pub fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("/"))
    }

    pub fn checkout(&self) -> PathBuf {
        checkout_of(&self.path)
    }

    pub fn task(&self, name: &str) -> Result<&Task> {
        self.tasks.get(name).with_context(|| {
            let tasks: Vec<&str> = self.tasks.keys().map(String::as_str).collect();
            format!(
                "{} has no task `{name}`; it has: {}",
                self.path.display(),
                tasks.join(", ")
            )
        })
    }
}

impl Task {
    fn problem(&self, resources: &BTreeMap<String, Resource>) -> Option<String> {
        let undeclared = self.uses.keys().find(|name| !resources.contains_key(*name));
        let description = self.description.as_deref().map(str::trim);
        if self.min_weight.is_some_and(|least| least > self.weight) {
            Some("has a min_weight above its weight".to_owned())
        } else if let Some(name) = undeclared {
            Some(format!("uses `{name}`, which [resources] does not declare"))
        } else if self.ok_exit_codes.is_empty() {
            Some("has no exit code in ok_exit_codes".to_owned())
        } else if self.cmd.first().is_none_or(String::is_empty) {
            Some("has no program in cmd".to_owned())
        } else if description.is_some_and(|text| text.is_empty() || text.contains('\n')) {
            Some("has a description that is not one line".to_owned())
        } else {
            None
        }
    }
}

/// The nearest `.loadmaster.toml` from `start` upward, within its repository:
/// one further up is another's, as the main checkout's is to a worktree inside
/// it, and its tasks would check that one's code.
pub fn locate(start: &Path) -> Result<PathBuf> {
    let mut searched = start;
    for dir in start.ancestors() {
        searched = dir;
        let path = dir.join(REPO_CONFIG_FILE);
        if path.is_file() {
            return Ok(path);
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    bail!(
        "no {REPO_CONFIG_FILE} in {} or its parents up to {}; `loadmaster guide` says how to set \
         one up",
        start.display(),
        searched.display()
    )
}

/// The directory of a `.loadmaster.toml`, resolved, so that every path to it
/// is the same checkout.
fn checkout_of(config: &Path) -> PathBuf {
    let dir = config.parent().unwrap_or(Path::new("/"));
    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned())
}

/// The checkout that this process runs in.
pub fn this_checkout() -> Result<PathBuf> {
    Ok(checkout_of(&locate(&current_dir()?)?))
}

/// What the worktrees of one repository share, since they run the same tasks:
/// its main git directory, and where in the worktree the checkout is. A checkout
/// outside git, or one that is gone, is known by its path.
pub fn workload(checkout: &Path) -> String {
    let of_repository = || {
        let mut ancestors = checkout.ancestors().filter(|_| checkout.exists());
        let root = ancestors.find(|dir| dir.join(".git").symlink_metadata().is_ok())?;
        let shared = main_git_dir(&root.join(".git"))?.display().to_string();
        let within = checkout.strip_prefix(root).ok()?;
        Some(if within == Path::new("") {
            shared
        } else {
            format!("{shared}:{}", within.display())
        })
    };
    of_repository().unwrap_or_else(|| checkout.display().to_string())
}

/// In a linked worktree, `.git` is a file that leads to it.
fn main_git_dir(git: &Path) -> Option<PathBuf> {
    if git.is_dir() {
        return fs::canonicalize(git).ok();
    }
    let text = fs::read_to_string(git).ok()?;
    let own = git.parent()?.join(text.strip_prefix("gitdir:")?.trim());
    let main = match fs::read_to_string(own.join("commondir")) {
        Ok(main) => own.join(main.trim()),
        Err(_) => own,
    };
    fs::canonicalize(main).ok()
}

impl MachineConfig {
    pub fn load() -> Result<MachineConfig> {
        let named = named_machine_config()?;
        let must_exist = named.is_some();
        let path = match named {
            Some(path) => path,
            None => xdg_dir("XDG_CONFIG_HOME", ".config")?.join("config.toml"),
        };
        let text = match fs::read_to_string(&path) {
            // A typo in the name would give this process another capacity than the
            // others.
            Err(e) if e.kind() == io::ErrorKind::NotFound && !must_exist => String::new(),
            _ => read(&path)?,
        };
        Self::parse(&path, &text)
    }

    fn parse(path: &Path, text: &str) -> Result<MachineConfig> {
        let file: MachineFile = parse(path, text)?;
        let (capacity, capacity_source) = match file.capacity {
            Some(capacity) => (capacity.get(), format!("set in {}", path.display())),
            None => {
                let cores = available_parallelism().map_or(1, |n| n.get() as u32);
                (
                    cores.saturating_sub(RESERVED_CORES).max(1),
                    format!("default: {cores} cores minus {RESERVED_CORES}"),
                )
            }
        };
        Ok(MachineConfig {
            capacity,
            capacity_source,
            measure_only: file.measure_only,
            adapt_to_outside_cpu: file.adapt_to_outside_cpu,
            resources: file.resources,
        })
    }
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

/// Its `min_version` first, so that an older loadmaster does not stop at a key
/// that it does not know.
fn parse<T: DeserializeOwned>(path: &Path, text: &str) -> Result<T> {
    #[derive(Deserialize)]
    struct Needs {
        min_version: Option<String>,
    }
    let parsed = || {
        let needs: Needs = toml::from_str(text)?;
        if let Some(needed) = needs.min_version {
            ensure!(
                version(&needed)? <= version(VERSION)?,
                "it needs loadmaster {needed} or newer: upgrade loadmaster"
            );
        }
        Ok(toml::from_str(text)?)
    };
    parsed().with_context(|| format!("loadmaster {VERSION} cannot use {}", path.display()))
}

fn version(text: &str) -> Result<Vec<u64>> {
    let parts: Result<_, _> = text.split('.').map(str::parse).collect();
    parts.with_context(|| format!("`{text}` is not a version such as 0.5.0"))
}

pub fn current_dir() -> Result<PathBuf> {
    env::current_dir().context("cannot read the current directory")
}

pub fn named_machine_config() -> Result<Option<PathBuf>> {
    path_in(CONFIG_ENV)
}

pub fn state_dir() -> Result<PathBuf> {
    match path_in(STATE_DIR_ENV)? {
        Some(dir) => Ok(dir),
        None => xdg_dir("XDG_STATE_HOME", ".local/state"),
    }
}

/// Absolute, since a task that it is passed on to runs in another directory.
fn path_in(var: &str) -> Result<Option<PathBuf>> {
    let Some(value) = env::var_os(var).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let path = path::absolute(value).with_context(|| format!("cannot use {var}"))?;
    Ok(Some(path))
}

fn xdg_dir(var: &str, in_home: &str) -> Result<PathBuf> {
    let dir = match absolute_path_in(var) {
        Some(dir) => dir,
        None => home()
            .context("cannot find the home directory: set HOME")?
            .join(in_home),
    };
    Ok(dir.join("loadmaster"))
}

/// Not `env::home_dir`, which finds the real one where HOME is not set: a test
/// that clears its environment would join the real queue.
pub fn home() -> Option<PathBuf> {
    absolute_path_in("HOME")
}

/// The XDG specification has relative paths ignored.
fn absolute_path_in(var: &str) -> Option<PathBuf> {
    let path = env::var_os(var).map(PathBuf::from);
    path.filter(|path| path.is_absolute())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(text: &str) -> Result<RepoConfig> {
        RepoConfig::parse("/repo/.loadmaster.toml".into(), text)
    }

    fn machine(text: &str) -> Result<MachineConfig> {
        MachineConfig::parse(Path::new("/m.toml"), text)
    }

    #[test]
    fn every_key_is_read() {
        let config = repo(
            r#"
            min_version = "0.15"

            [resources.db]
            capacity = 2
            per_checkout = 1

            [resources.gpu]

            [tasks.lint]
            weight = 1
            cmd = ["npx", "biome", "check", "."]

            [tasks.e2e]
            description = "Browser tests"
            weight = 4
            min_weight = 2
            uses = { db = 1, gpu = 3 }
            ok_exit_codes = [0, 2]
            stop_signal = "SIGINT"
            cmd = ["npx", "playwright", "test"]
            "#,
        )
        .unwrap();
        let limits = |name: &str| {
            let resource = &config.resources[name];
            [resource.capacity, resource.per_checkout].map(|limit| limit.map(NonZeroU32::get))
        };
        assert_eq!(limits("db"), [Some(2), Some(1)]);
        assert_eq!(limits("gpu"), [None, None]);

        let e2e = config.task("e2e").unwrap();
        assert_eq!(e2e.name, "e2e");
        assert_eq!(e2e.description.as_deref(), Some("Browser tests"));
        assert_eq!((e2e.weight.get(), e2e.min_weight.unwrap().get()), (4, 2));
        assert_eq!((e2e.uses["db"].get(), e2e.uses["gpu"].get()), (1, 3));
        assert_eq!(e2e.ok_exit_codes, [0, 2]);
        assert_eq!(e2e.stop_signal, libc::SIGINT);
        assert_eq!(e2e.cmd, ["npx", "playwright", "test"]);

        let lint = config.task("lint").unwrap();
        assert!(lint.description.is_none() && lint.min_weight.is_none() && lint.uses.is_empty());
        assert_eq!(lint.ok_exit_codes, [0]);
        assert_eq!(lint.stop_signal, libc::SIGTERM);

        let set = machine(
            "min_version = \"0.15\"\ncapacity = 8\nmeasure_only = true\n\
             adapt_to_outside_cpu = false\n[resources]\ndb = 3\n",
        )
        .unwrap();
        assert_eq!((set.capacity, set.resources["db"].get()), (8, 3));
        assert!(set.measure_only && !set.adapt_to_outside_cpu);
        let default = machine("").unwrap();
        assert!(!default.measure_only && default.adapt_to_outside_cpu);
        let cores = available_parallelism().unwrap().get() as u32;
        assert_eq!(default.capacity, cores.saturating_sub(2).max(1));
    }

    #[test]
    fn what_makes_no_sense_is_refused() {
        let task = |lines: &str| format!("[tasks.t]\nweight = 2\ncmd = [\"x\"]\n{lines}\n");
        for (text, why) in [
            (task("retries = 1"), "unknown field `retries`"),
            ("[task.t]".to_owned(), "unknown field `task`"),
            (
                "[resources.db]\nsize = 1".to_owned(),
                "unknown field `size`",
            ),
            (
                "[tasks.t]\nweight = 0\ncmd = [\"x\"]".to_owned(),
                "integer `0`",
            ),
            (
                "[tasks.t]\nweight = 1\ncmd = \"npm test\"".to_owned(),
                "a sequence",
            ),
            (
                "[tasks.t]\nweight = 1\ncmd = []".to_owned(),
                "has no program",
            ),
            (
                "[tasks.t]\nweight = 1\ncmd = [\"\"]".to_owned(),
                "has no program",
            ),
            (task("min_weight = 3"), "min_weight above its weight"),
            (
                task("uses = { db = 1 }"),
                "`db`, which [resources] does not",
            ),
            (task("ok_exit_codes = []"), "no exit code"),
            (task("ok_exit_codes = [256]"), "integer `256`"),
            (task("description = \" \""), "not one line"),
            (task("description = \"a\\nb\""), "not one line"),
            (
                task("stop_signal = \"SIGKILL\""),
                "expected one of SIGTERM, SIGINT",
            ),
        ] {
            let error = format!("{:#}", repo(&text).unwrap_err());
            assert!(error.contains(why), "{text}: {error}");
            assert!(error.contains("/repo/.loadmaster.toml"), "{error}");
        }
        for (text, why) in [
            ("capacity = 0", "integer `0`"),
            ("capasity = 8", "unknown field `capasity`"),
            ("[resources]\ndb = 0", "integer `0`"),
        ] {
            let error = format!("{:#}", machine(text).unwrap_err());
            assert!(error.contains(why), "{text}: {error}");
        }
    }

    #[test]
    fn a_file_names_the_oldest_loadmaster_that_can_read_it() {
        for enough in ["0", "0.1", "0.1.0", VERSION] {
            assert!(repo(&format!("min_version = \"{enough}\"")).is_ok());
        }
        for (needed, why) in [
            ("99", "needs loadmaster 99 or newer"),
            ("0.999.0", "needs loadmaster 0.999.0 or newer"),
            ("latest", "`latest` is not a version"),
        ] {
            let text = format!("min_version = \"{needed}\"\nnot_known_yet = 1");
            for error in [repo(&text).unwrap_err(), machine(&text).unwrap_err()] {
                let error = format!("{error:#}");
                assert!(error.contains(why), "{error}");
            }
        }
    }

    #[test]
    fn a_worktree_shares_its_repositorys_workload_but_not_its_config() {
        let dir = tempfile::tempdir().unwrap();
        let main = fs::canonicalize(dir.path()).unwrap().join("main");
        let worktree = main.join(".claude/worktrees/wt");
        let own_git_dir = main.join(".git/worktrees/wt");
        for dir in [&main.join("web"), &worktree.join("web"), &own_git_dir] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(own_git_dir.join("commondir"), "../..\n").unwrap();
        let link = format!("gitdir: {}\n", own_git_dir.display());
        fs::write(worktree.join(".git"), link).unwrap();
        let config = main.join(REPO_CONFIG_FILE);
        fs::write(&config, "").unwrap();

        assert_eq!(locate(&main.join("web")).unwrap(), config);
        assert!(locate(&worktree.join("web")).is_err());

        let shared = main.join(".git").display().to_string();
        for checkout in [&main, &worktree] {
            assert_eq!(workload(checkout), shared);
            assert_eq!(workload(&checkout.join("web")), format!("{shared}:web"));
        }
        let gone = main.join("gone");
        assert_eq!(workload(&gone), gone.display().to_string());
        fs::write(worktree.join(".git"), "gitdir: /nowhere\n").unwrap();
        assert_eq!(workload(&worktree), worktree.display().to_string());
    }
}
