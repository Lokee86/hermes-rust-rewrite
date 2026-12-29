//! Watch the checkout's actual HEAD and active ref. Cargo treats a missing
//! input as dirty, including the nonexistent .git/HEAD of a linked worktree.
use std::path::{Path, PathBuf};

pub(crate) const SOURCE_REVISION_KEYS: (&str, &str) = (
    "MERCURY_DESKTOP_SOURCE_REVISION",
    "HERMES_DESKTOP_SOURCE_REVISION",
);

pub(crate) fn inputs(root: &Path, git: impl Fn(&[&str]) -> Option<String>) -> Vec<PathBuf> {
    let existing = |name: &str| {
        git(&["rev-parse", "--git-path", name])
            .filter(|path| !path.contains(['\n', '\r']))
            .map(|path| root.join(path))
            .filter(|path| path.is_file())
    };
    let mut files: Vec<_> = existing("HEAD").into_iter().collect();
    if let Some(branch) = git(&["symbolic-ref", "--quiet", "HEAD"]) {
        if let Some(path) = existing(&branch) {
            files.push(path);
        } else {
            // A packed branch can become a loose ref on the next commit.
            // The checkout log follows that transition without watching
            // every other branch in the common Git directory.
            files.extend(existing("packed-refs"));
            files.extend(existing("logs/HEAD"));
        }
    }
    files
}
