//! What of a repository's work no remote has: its refs, the commits only
//! some of them reach, and what its remotes advertise now. Nothing here
//! fetches.

use anyhow::{anyhow, Result};
use meta_plugin::display::escape;
use meta_plugin::process;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long a remote has to say what it has.
const ASK_SECONDS: u64 = 10;
/// How long ssh waits for a host to answer.
const CONNECT_SECONDS: u64 = 5;

/// A ref and the object it points at.
pub struct Ref {
    pub oid: String,
    pub name: String,
}

/// Every ref of the repository at `repo`, tracking refs included, but its
/// stash (a stash is work of its own, counted apart).
pub fn refs(repo: &Path) -> Result<Vec<Ref>> {
    let listed = super::run(repo, ["for-each-ref", "--format=%(objectname) %(refname)"])?;
    Ok(listed
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, name)| *name != "refs/stash")
        .map(|(oid, name)| Ref {
            oid: oid.to_string(),
            name: name.to_string(),
        })
        .collect())
}

/// The commits (`--oneline`) reachable from `tips` and from none of
/// `covered`, objects the repository at `repo` has. Replace refs don't
/// apply: one could graft a commit onto history a remote has.
pub fn only_here(repo: &Path, tips: &[&str], covered: &[&str]) -> Result<Vec<String>> {
    let tips = tips.iter().map(|tip| format!("{tip}\n"));
    let input: String = tips
        .chain(covered.iter().map(|oid| format!("^{oid}\n")))
        .collect();
    let args = ["--no-replace-objects", "rev-list", "--oneline", "--stdin"];
    Ok(with_input(repo, &args, &input)?
        .lines()
        .map(str::to_string)
        .collect())
}

/// What the configured remotes of a repository advertise now.
pub struct Advertised {
    /// The objects they point at that this repository has
    pub oids: Vec<String>,
    /// Their branches and tags, as object and name
    pub refs: HashSet<(String, String)>,
    /// The remotes pointing at objects this repository lacks
    pub lacking: Vec<String>,
}

impl Advertised {
    /// That the remotes have commits this clone lacks, if they do, and to
    /// fetch, `then` what.
    pub fn hint(&self, then: &str) -> String {
        match self.lacking.is_empty() {
            true => String::new(),
            false => format!(
                " (remote {} has commits this clone lacks: git fetch, then {then})",
                escape(&self.lacking.join(", "))
            ),
        }
    }
}

/// One run's answers from remotes, by URL, and the folders (prune
/// candidates) whose remotes cover nothing: deleting them deletes those.
#[derive(Default)]
pub struct Asked {
    outside: Vec<PathBuf>,
    said: Mutex<HashMap<String, Arc<OnceLock<Said>>>>,
}

/// What `git ls-remote` printed, or why it can't be told.
type Said = std::result::Result<String, String>;

impl Asked {
    pub fn new(outside: &[PathBuf]) -> Self {
        let outside = outside.iter().filter_map(|p| p.canonicalize().ok());
        Self {
            outside: outside.collect(),
            ..Self::default()
        }
    }
}

/// Ask each configured remote of the repository at `repo` which branches
/// and tags it has, each URL once per `asked`, with no prompt and for at
/// most [`ASK_SECONDS`]; a remote that is a folder inside `repo` or a
/// folder of `asked` covers nothing. One that can't be asked is an error
/// naming it; no remote is nothing advertised.
pub fn advertised(repo: &Path, asked: &Asked) -> Result<Advertised> {
    let mut outside = asked.outside.clone();
    outside.extend(repo.canonicalize().ok());
    let (mut said, listed) = (Vec::new(), super::run(repo, ["remote", "-v"])?);
    let fetch_urls = listed
        .lines()
        .filter_map(|l| l.strip_suffix(" (fetch)")?.split_once('\t'));
    for (name, url) in fetch_urls {
        let path = local_path(repo, url);
        if path
            .as_ref()
            .is_some_and(|p| outside.iter().any(|o| p.starts_with(o)))
        {
            continue;
        }
        let key = path.map_or_else(|| url.to_string(), |p| p.display().to_string());
        let lost = |_| anyhow!("remotes' answers are lost");
        let cell = asked
            .said
            .lock()
            .map_err(lost)?
            .entry(key)
            .or_default()
            .clone();
        let lines = cell.get_or_init(|| ls_remote(repo, name)).clone();
        let lines = lines
            .map_err(|why| anyhow!("remote {} can't be asked: {}", escape(name), escape(&why)))?;
        said.push((name.to_string(), lines));
    }
    let refs: HashSet<(String, String)> = (said.iter())
        .flat_map(|(_, lines)| lines.lines().filter_map(|l| l.split_once('\t')))
        .map(|(oid, name)| (oid.to_string(), name.to_string()))
        .collect();
    let all: HashSet<&str> = refs.iter().map(|(oid, _)| oid.as_str()).collect();
    let input: String = all.iter().map(|oid| format!("{oid}\n")).collect();
    let checked = with_input(repo, &["cat-file", "--batch-check=%(objectname)"], &input)?;
    let missing: HashSet<&str> = checked
        .lines()
        .filter_map(|l| l.strip_suffix(" missing"))
        .collect();
    let lacks = |lines: &String| {
        (lines.lines()).any(|l| l.split('\t').next().is_some_and(|o| missing.contains(o)))
    };
    Ok(Advertised {
        oids: all
            .difference(&missing)
            .map(|oid| oid.to_string())
            .collect(),
        lacking: said
            .iter()
            .filter(|(_, lines)| lacks(lines))
            .map(|(name, _)| name.clone())
            .collect(),
        refs,
    })
}

/// What the tracking refs among `refs` of the configured remotes of the
/// repository at `repo` had at the last fetch, asking no remote: no tags.
pub fn fetched(repo: &Path, refs: &[Ref]) -> Result<Advertised> {
    let remotes = super::run(repo, ["remote"])?;
    let tracking = (refs.iter()).filter(|r| {
        (remotes.lines()).any(|name| r.name.starts_with(&format!("refs/remotes/{name}/")))
    });
    Ok(Advertised {
        oids: tracking.map(|r| r.oid.clone()).collect(),
        refs: HashSet::new(),
        lacking: Vec::new(),
    })
}

/// The folder a remote's URL names, if it is one there (resolved).
fn local_path(repo: &Path, url: &str) -> Option<PathBuf> {
    let path = match url.strip_prefix("file://") {
        Some(path) => PathBuf::from(path),
        None if Path::new(url).is_absolute() => PathBuf::from(url),
        None if url.contains("://") || url.split('/').next().is_some_and(|h| h.contains(':')) => {
            return None
        }
        None => repo.join(url),
    };
    path.canonicalize().ok()
}

/// What `git ls-remote --heads --tags` says of `remote` (every line a ref),
/// or why it can't be told: git's last line of error output, or that it
/// didn't answer in time or said what isn't a ref.
fn ls_remote(repo: &Path, remote: &str) -> Said {
    use std::io::Read;
    let mut command = super::git(repo);
    command
        .args(["ls-remote", "--heads", "--tags", "--", remote])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    no_prompts(&mut command, repo);
    let mut child =
        process::spawn_group(&mut command).map_err(|e| format!("git can't start ({e})"))?;
    // read while it runs: a long list would fill the pipe and stall git
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            pipe.map_or(Ok(0), |mut pipe| pipe.read_to_string(&mut text))
                .map(|_| text)
        })
    };
    let out = read(child.stdout().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = read(child.stderr().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let Some(status) = wait_at_most(&mut child, ASK_SECONDS) else {
        return Err(format!("it didn't answer within {ASK_SECONDS} seconds"));
    };
    let (Ok(Ok(out)), Ok(Ok(err))) = (out.join(), err.join()) else {
        return Err("its answer can't be read".to_string());
    };
    let oid = |o: &str| o.len() >= 40 && o.bytes().all(|b| b.is_ascii_hexdigit());
    match status.success() {
        true if out
            .lines()
            .all(|l| l.split_once('\t').is_some_and(|(o, _)| oid(o))) =>
        {
            Ok(out)
        }
        true => Err("it said what isn't a ref".to_string()),
        false => Err(err
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("no stderr")
            .to_string()),
    }
}

/// What `git <args>` in `repo` prints with `input` on its stdin; an error
/// when git fails. Objects a partial clone lacks aren't fetched.
fn with_input(repo: &Path, args: &[&str], input: &str) -> Result<String> {
    let mut command = super::git(repo);
    command
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = process::spawn(&mut command)?.exchange(input.as_bytes())?;
    anyhow::ensure!(
        output.status.success(),
        "git {} failed in {}:{}",
        args.join(" "),
        meta_plugin::display::escape_path(repo),
        meta_plugin::display::program_output(&output.stderr)
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// How `child` exited, if it does within `secs` seconds; otherwise (or when
/// it can't be waited on) it is stopped and the answer is None.
pub fn wait_at_most(child: &mut process::Owned, secs: u64) -> Option<ExitStatus> {
    let limit = Instant::now() + Duration::from_secs(secs);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < limit => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                child.stop(true);
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// `command` never waits for a person: no password prompt, and ssh gives up
/// on a host that doesn't answer. The ssh command the user set still runs.
pub fn no_prompts<'a>(command: &'a mut Command, repo: &Path) -> &'a mut Command {
    command.env("GIT_TERMINAL_PROMPT", "0");
    let ssh = std::env::var("GIT_SSH_COMMAND")
        .ok()
        .filter(|ssh| !ssh.is_empty())
        .or_else(|| {
            super::lookup(repo, ["config", "--get", "core.sshCommand"])
                .ok()
                .flatten()
        });
    // `GIT_SSH` is a program git runs without a shell: no options to add,
    // and a `GIT_SSH_COMMAND` would replace it
    let program_set = std::env::var_os("GIT_SSH").is_some_and(|ssh| !ssh.is_empty());
    if ssh.is_some() || !program_set {
        let ssh = ssh.unwrap_or_else(|| "ssh".to_string());
        command.env(
            "GIT_SSH_COMMAND",
            format!("{ssh} -o BatchMode=yes -o ConnectTimeout={CONNECT_SECONDS}"),
        );
    }
    command
}
