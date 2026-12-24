//! Partial working-tree support (git cone-mode sparse checkout + partial clone).
//!
//! Kept behind its own trait because only git offers it: backends without it
//! return `None` from [`super::Scm::sparse`], and callers must refuse instead of
//! quietly falling back to a full checkout.

use anyhow::{anyhow, Context, Result};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use super::git::GitScm;
use crate::tr;

/// Operations on a repository whose working tree may hold only some directories.
pub trait SparseCheckout {
    /// Whether the working tree is currently restricted to some directories.
    fn is_enabled(&self) -> Result<bool>;

    /// Included directories, one per line as git prints them (names with special
    /// characters come back C-quoted; [`SparseCheckout::restore`] accepts them).
    fn list(&self) -> Result<Vec<String>>;

    /// Restrict the working tree to exactly these directories plus root files.
    fn set(&self, dirs: &[String]) -> Result<()>;

    /// Include more directories, fetching their content on demand.
    fn add(&self, dirs: &[String]) -> Result<()>;

    /// Put back a list previously returned by [`SparseCheckout::list`].
    fn restore(&self, lines: &[String]) -> Result<()>;

    /// Return to a full working tree.
    fn disable(&self) -> Result<()>;

    /// Tracked files below `dir` that are deliberately absent from the working tree.
    fn skipped_files(&self, dir: &str) -> Result<Vec<String>>;

    /// Files below `dir` in the current commit, whether checked out or not.
    fn committed_files(&self, dir: &str) -> Result<Vec<String>>;

    /// Tracked files whose working-tree content differs from the index.
    fn modified_files(&self) -> Result<Vec<String>>;

    /// Whether history was cloned without file content.
    fn is_partial_clone(&self) -> bool;
}

fn split_nul(bytes: &[u8]) -> impl Iterator<Item = String> + '_ {
    bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
}

impl GitScm {
    /// Clone without file content and with only root files checked out.
    ///
    /// Servers that do not support `--filter` make git warn and send everything;
    /// the working tree is still restricted.
    pub fn clone_sparse(url: &str, path: &Path) -> Result<Self> {
        Self::clone_with_args(url, path, &["--filter=blob:none", "--sparse"])
    }

    /// Unlike `run_git`, keeps leading and trailing bytes intact.
    fn run_git_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        let output = self.run_git_output(args)?;
        if !output.status.success() {
            return Err(anyhow!(tr!(
                "git {} 失败: {}",
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(output.stdout)
    }

    fn config_bool(&self, key: &str) -> Result<Option<bool>> {
        let output = self.run_git_output(&["config", "--type=bool", "--get", key])?;
        match output.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim() == "true",
            )),
            Some(1) => Ok(None),
            _ => Err(anyhow!(
                "failed to read git config {key}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
        }
    }
}

impl SparseCheckout for GitScm {
    fn is_enabled(&self) -> Result<bool> {
        if self.config_bool("core.sparseCheckout")? != Some(true) {
            return Ok(false);
        }
        anyhow::ensure!(
            self.config_bool("core.sparseCheckoutCone")? != Some(false),
            tr!("同步仓库用了自定义的稀疏检出规则，ccs 无法判断哪些项目被隐藏；\
             请先在仓库里运行 `git sparse-checkout disable`", "The sync repository uses custom sparse-checkout rules, so ccs cannot tell which projects are hidden; run `git sparse-checkout disable` in the repository first"));
        Ok(true)
    }

    fn list(&self) -> Result<Vec<String>> {
        let output =
            self.run_git_bytes(&["-c", "core.quotePath=false", "sparse-checkout", "list"])?;
        Ok(String::from_utf8_lossy(&output)
            .lines()
            .map(str::to_string)
            .collect())
    }

    // Directories go through argv, not stdin: on macOS git normalizes argv to the
    // same Unicode form it stores paths in, which it does not do for stdin.
    fn set(&self, dirs: &[String]) -> Result<()> {
        let mut args = vec!["sparse-checkout", "set", "--cone"];
        args.extend(dirs.iter().map(String::as_str));
        self.run_git_bytes(&args).map(|_| ())
    }

    fn add(&self, dirs: &[String]) -> Result<()> {
        let mut args = vec!["sparse-checkout", "add"];
        args.extend(dirs.iter().map(String::as_str));
        self.run_git_bytes(&args).map(|_| ())
    }

    fn restore(&self, lines: &[String]) -> Result<()> {
        let mut child = Command::new("git")
            .args(["sparse-checkout", "set", "--cone", "--stdin"])
            .current_dir(self.workdir())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| {
                tr!(
                    "无法运行 'git sparse-checkout set'",
                    "Failed to run 'git sparse-checkout set'"
                )
            })?;
        let mut stdin = child.stdin.take().context("git stdin unavailable")?;
        stdin.write_all(lines.join("\n").as_bytes())?;
        drop(stdin);
        let status = child.wait()?;
        anyhow::ensure!(
            status.success(),
            tr!(
                "git sparse-checkout set 失败: {status}",
                "git sparse-checkout set failed: {status}"
            )
        );
        Ok(())
    }

    fn disable(&self) -> Result<()> {
        self.run_git_bytes(&["sparse-checkout", "disable"])
            .map(|_| ())
    }

    fn skipped_files(&self, dir: &str) -> Result<Vec<String>> {
        let output = self.run_git_bytes(&["ls-files", "-t", "-z", "--", dir])?;
        Ok(split_nul(&output)
            .filter_map(|line| line.strip_prefix("S ").map(str::to_string))
            .collect())
    }

    fn committed_files(&self, dir: &str) -> Result<Vec<String>> {
        // A repository without commits simply has no projects yet.
        let head = self.run_git_output(&["rev-parse", "--verify", "--quiet", "HEAD"])?;
        if !head.status.success() {
            return Ok(Vec::new());
        }
        let path = format!("{dir}/");
        let output =
            self.run_git_bytes(&["ls-tree", "-r", "-z", "--name-only", "HEAD", "--", &path])?;
        Ok(split_nul(&output).collect())
    }

    fn modified_files(&self) -> Result<Vec<String>> {
        let output = self.run_git_bytes(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=no",
            "--no-renames",
        ])?;
        Ok(split_nul(&output)
            .filter(|line| line.len() > 3 && line.as_bytes()[1] != b' ')
            .map(|line| line[3..].to_string())
            .collect())
    }

    fn is_partial_clone(&self) -> bool {
        self.config_bool("remote.origin.promisor").ok().flatten() == Some(true)
    }
}
