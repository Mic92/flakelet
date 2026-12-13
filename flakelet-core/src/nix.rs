use crate::config::{Config, Credentials, EvalSettings};
use crate::error::{Error, Result};
use rustix::fs::{Gid, Uid};
use serde::Deserialize;
use serde_json::Value;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use url::Url;

/// Runs nix commands, optionally as an unprivileged user with a shared cache
/// and fetch credentials for private flakes.
pub struct Nix {
    /// uid/gid to drop to for evaluation and fetching (owner of the cache dir).
    eval_user: Option<(u32, u32)>,
    cache_dir: PathBuf,
    eval: EvalSettings,
    credentials: Credentials,
}

impl Nix {
    pub fn new(cfg: &Config, credentials: Option<&Credentials>) -> Self {
        // Only drop privileges when we actually are root. The eval user's
        // uid/gid is taken from the cache dir it owns; no NSS lookup needed.
        let eval_user = (rustix::process::geteuid().is_root() && cfg.eval_user.is_some())
            .then(|| rustix::fs::stat(&cfg.cache_dir).ok())
            .flatten()
            .map(|st| (st.st_uid, st.st_gid))
            .filter(|&(uid, _)| uid != 0);
        Self {
            eval_user,
            cache_dir: cfg.cache_dir.clone(),
            eval: cfg.eval.clone(),
            credentials: credentials
                .or(cfg.credentials.as_ref())
                .cloned()
                .unwrap_or_default(),
        }
    }

    /// Run as the unprivileged eval user (evaluation and fetching).
    fn run(&self, program: &str, args: &[String]) -> Result<String> {
        self.run_as(self.eval_user, program, args)
    }

    /// Run as the calling user (store writes and builds go through the daemon).
    fn run_root(&self, program: &str, args: &[String]) -> Result<String> {
        self.run_as(None, program, args)
    }

    fn run_as(&self, user: Option<(u32, u32)>, program: &str, args: &[String]) -> Result<String> {
        let mut cmd = Command::new(program);
        if let Some((uid, gid)) = user {
            cmd.uid(uid).gid(gid);
        }
        cmd.args(args);
        // When dropping privileges, HOME must be readable by the eval user
        // (~/.nix-defexpr etc.); the cache dir is owned by it. Otherwise keep
        // the caller's environment (check/driver run as a normal user).
        if self.eval_user.is_some() {
            cmd.env("HOME", &self.cache_dir)
                .env("XDG_CACHE_HOME", &self.cache_dir);
        }
        self.apply_credentials(&mut cmd)?;
        let out = cmd.output().map_err(|source| Error::Spawn {
            program: program.into(),
            source,
        })?;
        if !out.status.success() {
            return Err(Error::Command {
                program: program.into(),
                args: args.join(" "),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn apply_credentials(&self, cmd: &mut Command) -> Result<()> {
        let creds = &self.credentials;
        let mut nix_config = String::new();
        if let Some(netrc) = &creds.netrc_file {
            nix_config.push_str(&format!("netrc-file = {}\n", safe_path(netrc)?));
        }
        if let Some(tokens) = &creds.access_tokens_file {
            // Tokens go through the environment, never onto the command line.
            let data = fs::read_to_string(tokens)
                .map_err(Error::io(format!("read {}", tokens.display())))?;
            let tokens = data.split_whitespace().collect::<Vec<_>>().join(" ");
            nix_config.push_str(&format!("access-tokens = {tokens}\n"));
        }
        if !nix_config.is_empty() {
            cmd.env("NIX_CONFIG", nix_config);
        }
        if let Some(key) = &creds.ssh_key_file {
            let mut ssh = format!(
                "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes",
                safe_path(key)?
            );
            if let Some(known_hosts) = &creds.ssh_known_hosts_file {
                ssh.push_str(&format!(
                    " -o UserKnownHostsFile={}",
                    safe_path(known_hosts)?
                ));
            }
            cmd.env("GIT_SSH_COMMAND", ssh);
        }
        Ok(())
    }

    /// Locked flake URL, suitable for a pure builtins.getFlake.
    /// `refresh` bypasses the tarball/eval caches to see new upstream revisions.
    pub fn locked_url(&self, flake: &str, refresh: bool) -> Result<LockedFlake> {
        let mut a = args(&["flake", "metadata", "--json"]);
        if refresh {
            a.push("--refresh".into());
        }
        a.push(flake.into());
        let out = self.run("nix", &a)?;
        let meta: FlakeMetadata =
            serde_json::from_str(&out).map_err(Error::json("parse flake metadata"))?;
        Ok(LockedFlake {
            url: with_nar_hash(meta.url, &meta.locked),
            rev: meta.locked.rev.unwrap_or(meta.locked.nar_hash),
        })
    }

    /// Add a rendered driver expression to the store.
    pub fn add_driver(&self, driver_file: &Path) -> Result<PathBuf> {
        self.run_root(
            "nix",
            &args(&[
                "store",
                "add",
                "--mode",
                "flat",
                "--name",
                "flakelet-driver.nix",
                &driver_file.display().to_string(),
            ]),
        )
        .map(PathBuf::from)
    }

    /// Evaluate a driver expression with nix-eval-jobs. With `gc_roots_dir`
    /// the evaluated derivations are rooted there, so they survive a garbage
    /// collection until a later build picks them up.
    pub fn eval_driver(&self, driver: &Path, gc_roots_dir: Option<&Path>) -> Result<Vec<EvalJob>> {
        let workers = self.eval.workers.unwrap_or(1);
        let max_memory = self
            .eval
            .max_memory_mb
            .unwrap_or_else(default_max_memory_mb);
        let mut a = args(&[
            "--workers",
            &workers.to_string(),
            "--max-memory-size",
            &max_memory.to_string(),
        ]);
        if let Some(dir) = gc_roots_dir {
            // nix-eval-jobs runs as the eval user; it must be able to create
            // the root symlinks in this directory.
            fs::create_dir_all(dir).map_err(Error::io(format!("create {}", dir.display())))?;
            if let Some((uid, gid)) = self.eval_user {
                rustix::fs::chown(dir, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)))
                    .map_err(|e| Error::io(format!("chown {}", dir.display()))(e.into()))?;
            }
            a.extend(["--gc-roots-dir".into(), dir.display().to_string()]);
        }
        a.push(driver.display().to_string());
        let out = self.run("nix-eval-jobs", &a)?;
        let mut jobs = Vec::new();
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            let job: EvalJob =
                serde_json::from_str(line).map_err(Error::json("parse nix-eval-jobs output"))?;
            if let Some(message) = job.error {
                let message = strip_eval_trace(&message);
                let own = format!("flakelet {}: ", job.attr);
                let message = message.strip_prefix(&own).unwrap_or(&message).to_string();
                return Err(Error::Eval {
                    attr: job.attr,
                    message,
                });
            }
            jobs.push(job);
        }
        Ok(jobs)
    }

    /// Store paths of the flake source and all its inputs (fetches them if needed),
    /// so they can be gc-rooted for offline re-evaluation.
    pub fn flake_source_paths(&self, flake: &str) -> Result<Vec<String>> {
        let out = self.run("nix", &args(&["flake", "archive", "--json", flake]))?;
        let tree: Value =
            serde_json::from_str(&out).map_err(Error::json("parse nix flake archive output"))?;
        let mut paths = Vec::new();
        collect_archive_paths(&tree, &mut paths);
        Ok(paths)
    }

    /// Build a flake attribute (e.g. a machine's rendered config.json for
    /// `check --machine`) and return its output path.
    pub fn build_attr(&self, installable: &str) -> Result<PathBuf> {
        let out = self.run_root(
            "nix",
            &args(&["build", "--print-out-paths", "--no-link", installable]),
        )?;
        out.lines()
            .next()
            .map(PathBuf::from)
            .ok_or_else(|| Error::NoBuildOutput(installable.into()))
    }

    /// Human-readable closure diff between two store paths
    /// (`nix store diff-closures`).
    pub fn diff_closures(&self, old: &Path, new: &Path) -> Result<String> {
        self.run_root(
            "nix",
            &args(&[
                "store",
                "diff-closures",
                &old.display().to_string(),
                &new.display().to_string(),
            ]),
        )
    }

    /// Build a derivation and return its output path. With an out-link the
    /// result is protected as an indirect gc root.
    pub fn build(&self, drv_path: &str, out_link: Option<&Path>) -> Result<PathBuf> {
        let mut a = args(&["build", &format!("{drv_path}^*"), "--print-out-paths"]);
        match out_link {
            Some(path) => a.extend(["--out-link".into(), path.display().to_string()]),
            None => a.push("--no-link".into()),
        }
        let out = self.run_root("nix", &a)?;
        out.lines()
            .next()
            .map(PathBuf::from)
            .ok_or_else(|| Error::NoBuildOutput(drv_path.into()))
    }
}

fn with_nar_hash(mut url: Url, locked: &LockedNode) -> String {
    // Nix passes the narHash of a git URL on to the remote; the revision
    // already pins the tree.
    let pinned_by_rev = locked.kind == "git" && locked.rev.is_some();
    if !pinned_by_rev && !url.query_pairs().any(|(key, _)| key == "narHash") {
        url.query_pairs_mut()
            .append_pair("narHash", &locked.nar_hash);
    }
    url.into()
}

/// Credential paths end up in NIX_CONFIG lines and the GIT_SSH_COMMAND shell
/// string; whitespace or quotes there would inject config or shell words.
fn safe_path(path: &Path) -> Result<&str> {
    path.to_str()
        .filter(|s| {
            !s.chars()
                .any(|c| c.is_whitespace() || c == '\'' || c == '"')
        })
        .ok_or_else(|| Error::UnsafeCredentialPath(path.into()))
}

/// Half of MemAvailable, capped at 4 GiB, so eval cannot starve the machine.
fn default_max_memory_mb() -> u64 {
    let available_kb = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemAvailable:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(4 * 1024 * 1024);
    (available_kb / 2 / 1024).clamp(512, 4096)
}

/// `nix flake archive --json` output: nested { path, inputs: { <name>: ... } }.
/// The trace above the last `error:` paragraph is the driver's
/// derivationStrict boilerplate. The position of a throw is below it.
fn strip_eval_trace(message: &str) -> String {
    let trimmed = message.trim();
    match trimmed.rfind("\n\n") {
        Some(i) if trimmed[i..].trim_start().starts_with("error:") => trimmed[i..]
            .trim_start()
            .trim_start_matches("error:")
            .trim()
            .to_string(),
        _ => trimmed.trim_start_matches("error:").trim().to_string(),
    }
}

fn collect_archive_paths(value: &Value, out: &mut Vec<String>) {
    let Some(obj) = value.as_object() else { return };
    if let Some(path) = obj.get("path").and_then(|p| p.as_str()) {
        out.push(path.to_string());
    }
    for input in obj
        .get("inputs")
        .and_then(|i| i.as_object())
        .into_iter()
        .flatten()
    {
        collect_archive_paths(input.1, out);
    }
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

pub struct LockedFlake {
    pub url: String,
    pub rev: String,
}

#[derive(Debug, Deserialize)]
pub struct EvalJob {
    pub attr: String,
    #[serde(rename = "drvPath")]
    pub drv_path: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Deserialize)]
struct FlakeMetadata {
    url: Url,
    locked: LockedNode,
}

#[derive(Deserialize)]
struct LockedNode {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "narHash")]
    nar_hash: String,
    rev: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_trace_is_stripped() {
        let msg = "error:\n       … while calling the 'derivationStrict' builtin\n\n       (stack trace truncated; use '--show-trace')\n\n       error: cannot add a string\n       at /nix/store/x/flake.nix:1:2:\n";
        assert_eq!(
            strip_eval_trace(msg),
            "cannot add a string\n       at /nix/store/x/flake.nix:1:2:"
        );
        assert_eq!(strip_eval_trace("error: plain"), "plain");
    }

    #[test]
    fn credential_paths_with_shell_metacharacters_are_rejected() {
        assert_eq!(
            safe_path(Path::new("/run/secrets/key")).unwrap(),
            "/run/secrets/key"
        );
        for bad in ["/run/a b", "/run/a\nnetrc-file = /x", "/run/a'", "/run/a\""] {
            assert!(
                safe_path(Path::new(bad)).is_err(),
                "{bad} should be rejected"
            );
        }
    }

    fn with_hash(url: &str, kind: &str, rev: Option<&str>, nar_hash: &str) -> String {
        let locked = LockedNode {
            kind: kind.into(),
            nar_hash: nar_hash.into(),
            rev: rev.map(Into::into),
        };
        with_nar_hash(Url::parse(url).unwrap(), &locked)
    }

    #[test]
    fn nar_hash_is_not_appended_twice() {
        let github = |url, nar_hash| with_hash(url, "github", Some("rev"), nar_hash);
        assert_eq!(
            github("github:a/b/rev", "sha256-x+y/z="),
            "github:a/b/rev?narHash=sha256-x%2By%2Fz%3D"
        );
        assert_eq!(
            github("github:a/b/rev?dir=sub", "sha256-x"),
            "github:a/b/rev?dir=sub&narHash=sha256-x"
        );
        assert_eq!(
            github("github:a/b/rev?narHash=sha256-x", "sha256-x"),
            "github:a/b/rev?narHash=sha256-x"
        );
    }

    #[test]
    fn git_urls_are_pinned_by_rev_only() {
        let url = "git+https://knot.example/me/svc?ref=refs/heads/main&rev=abc";
        assert_eq!(with_hash(url, "git", Some("abc"), "sha256-x"), url);
        assert_eq!(
            with_hash("git+file:///srv/svc", "git", None, "sha256-x"),
            "git+file:///srv/svc?narHash=sha256-x"
        );
    }
}
