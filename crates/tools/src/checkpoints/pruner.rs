//! Checked history rewrites shared by snapshot limits and store maintenance
//! (`agent/checkpoints/pruning.py::Pruner`).
//!
//! The checkpoint-take path trims snapshot counts and drops one oldest snapshot per project
//! when the store exceeds its cap, deferring `git gc` with a `.gc-pending` marker that the
//! periodic `hermes checkpoints prune` pass reclaims. Existing `checkpoints_cmd` maintenance
//! understands the same marker and preserves the same commit identities.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::git::{self, GitOutput};

pub(crate) const GC_PENDING_NAME: &str = ".gc-pending";

pub(crate) struct Pruner<'a> {
    git_bin: &'a str,
    store: PathBuf,
    cwd: PathBuf,
    timeout: Duration,
}

impl<'a> Pruner<'a> {
    pub(crate) fn new(git_bin: &'a str, store: &Path, cwd: &Path, timeout: Duration) -> Self {
        Self {
            git_bin,
            store: store.to_path_buf(),
            cwd: cwd.to_path_buf(),
            timeout,
        }
    }

    fn git(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<String, String> {
        let output = self.git_raw(args, env, timeout);
        if !output.success {
            return Err(format!(
                "checkpoint {} failed: {}",
                args.first().copied().unwrap_or("git"),
                output.stderr
            ));
        }
        Ok(output.text())
    }

    fn git_raw(&self, args: &[&str], env: &[(&str, &str)], timeout: Duration) -> GitOutput {
        git::run(
            self.git_bin,
            args,
            &self.store,
            Some(&self.cwd),
            None,
            env,
            timeout,
        )
    }

    pub(crate) fn reclaim(&self) -> Result<(), String> {
        self.git(
            &["reflog", "expire", "--expire=now", "--all"],
            &[],
            self.timeout,
        )?;
        self.git(
            &["gc", "--prune=now", "--quiet"],
            &[],
            self.timeout.saturating_mul(3),
        )?;
        // Bare stores must remain usable when gc packs all refs.
        for name in ["refs/heads", "branches"] {
            let _ = fs::create_dir_all(self.store.join(name));
        }
        let _ = fs::remove_file(self.store.join(GC_PENDING_NAME));
        Ok(())
    }

    pub(crate) fn gc_pending(&self) -> bool {
        self.store.join(GC_PENDING_NAME).exists()
    }

    fn mark_gc_pending(&self) {
        let _ = fs::write(self.store.join(GC_PENDING_NAME), b"");
    }

    fn commits(&self, reference: &str) -> Result<Vec<String>, String> {
        let commits = self
            .git(&["rev-list", "--reverse", reference], &[], self.timeout)?
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if commits.is_empty() {
            return Err(format!(
                "checkpoint ref has no readable history: {reference}"
            ));
        }
        Ok(commits)
    }

    fn rewrite(
        &self,
        reference: &str,
        original: &[String],
        keep: &[String],
        gc_now: bool,
    ) -> Result<(), String> {
        let mut parent: Option<String> = None;
        for sha in keep {
            // Preserve the original identities: CI runners may have no ambient git user, and
            // rewritten history must not depend on the host's git configuration.
            let metadata = self.git(
                &[
                    "log",
                    "-1",
                    "--format=%T%x00%an%x00%ae%x00%aI%x00%cn%x00%ce%x00%cI%x00%B",
                    sha,
                ],
                &[],
                self.timeout,
            )?;
            let fields = metadata.splitn(8, '\0').collect::<Vec<_>>();
            if fields.len() != 8 {
                return Err(format!("invalid checkpoint metadata: {sha}"));
            }
            let mut args = vec![
                "commit-tree".to_owned(),
                fields[0].to_owned(),
                "--no-gpg-sign".to_owned(),
                "-m".to_owned(),
                fields[7].to_owned(),
            ];
            if let Some(parent) = parent.as_deref() {
                args.extend(["-p".to_owned(), parent.to_owned()]);
            }
            let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
            let created = self.git(
                &refs,
                &[
                    ("GIT_AUTHOR_NAME", fields[1]),
                    ("GIT_AUTHOR_EMAIL", fields[2]),
                    ("GIT_AUTHOR_DATE", fields[3]),
                    ("GIT_COMMITTER_NAME", fields[4]),
                    ("GIT_COMMITTER_EMAIL", fields[5]),
                    ("GIT_COMMITTER_DATE", fields[6]),
                ],
                self.timeout,
            )?;
            if created.is_empty() {
                return Err("commit-tree returned no checkpoint identity".into());
            }
            parent = Some(created);
        }
        let Some(parent) = parent else {
            return Err("cannot remove a project's last snapshot".into());
        };
        // Never overwrite a snapshot published since we read this history.
        let last = original.last().map_or("", String::as_str);
        self.git(&["update-ref", reference, &parent, last], &[], self.timeout)?;
        if gc_now {
            self.reclaim()
        } else {
            self.mark_gc_pending();
            Ok(())
        }
    }

    pub(crate) fn trim(&self, reference: &str, keep_count: usize) -> Result<(), String> {
        let commits = self.commits(reference)?;
        let keep_count = keep_count.max(1);
        if commits.len() > keep_count {
            let keep = commits[commits.len() - keep_count..].to_vec();
            self.rewrite(reference, &commits, &keep, false)?;
        }
        Ok(())
    }

    pub(crate) fn drop_one_round(&self, cap_bytes: i64) -> Result<bool, String> {
        if cap_bytes <= 0 || self.gc_pending() || dir_size(&self.store) as i64 <= cap_bytes {
            return Ok(false);
        }
        let refs = self
            .git(
                &["for-each-ref", "--format=%(refname)", "refs/hermes"],
                &[],
                self.timeout,
            )?
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let mut changed = false;
        for reference in refs {
            let commits = self.commits(&reference)?;
            if commits.len() > 1 {
                self.rewrite(&reference, &commits, &commits[1..], false)?;
                changed = true;
            }
        }
        Ok(changed)
    }
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() && !metadata.is_symlink() {
            total += dir_size(&path);
        } else if metadata.is_file() {
            total += metadata.len();
        }
    }
    total
}
