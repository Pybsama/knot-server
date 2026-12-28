//! `.knot/`, where the indexer keeps the state of a checkout. It is the
//! server's, but a repository can commit a `.knot` too: a link, or one in it,
//! through which its jobs wrote over the state of another repository or a file
//! outside the workspace (issue #105); or a state, which its jobs took for
//! their own. None of it reaches the checkout, as nothing by that name is
//! mirrored from a local source.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

fn state_dir(checkout: &Path) -> PathBuf {
    checkout.join(".knot")
}

/// Where the state waits while git writes the files of the checkout: no
/// repository can commit anything into `.git`.
fn aside_dir(checkout: &Path) -> PathBuf {
    checkout.join(".git").join("knot-state")
}

/// Whether `path` is a directory, and not a link to one.
fn is_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|found| found.is_dir())
}

/// Remove `path`, a directory with what it holds or a link alone. Returns
/// whether there was one.
fn remove(path: &Path) -> anyhow::Result<bool> {
    let removed = if is_directory(path) {
        fs::remove_dir_all(path)
    } else {
        // Windows removes a link to a directory as it does a directory.
        fs::remove_file(path).or_else(|e| fs::remove_dir(path).map_err(|_| e))
    };
    match removed {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// Whether `checkout` has a saved state of its own, and not one that a link
/// leads to.
pub fn is_own(checkout: &Path) -> bool {
    let dir = state_dir(checkout);
    let file = fs::symlink_metadata(dir.join("index_state.json"));
    is_directory(&dir) && file.is_ok_and(|found| found.is_file())
}

/// Remove the `.knot` of `checkout` if it is a link, or else the links in it.
/// A server up to 0.28.1 left there those the repository commits, and wrote
/// through them: also through one named as the file the indexer writes before
/// it renames it over the state, `index_state.json.<pid>.tmp`.
pub fn remove_links(checkout: &Path) -> anyhow::Result<()> {
    let dir = state_dir(checkout);
    let paths = if is_directory(&dir) {
        fs::read_dir(&dir)
            .and_then(|held| held.map(|entry| Ok(entry?.path())).collect())
            .with_context(|| format!("reading {}", dir.display()))?
    } else {
        vec![dir]
    };
    for path in paths {
        let Ok(target) = fs::read_link(&path) else {
            continue;
        };
        remove(&path)?;
        tracing::warn!(
            "Removed the link {}: an earlier version may have written an index state to {}",
            path.display(),
            target.display()
        );
    }
    Ok(())
}

/// Run `git`, which writes the files of `checkout`, with the state out of its
/// reach: it would replace it with the `.knot` the repository commits.
pub async fn protect_from(
    checkout: &Path,
    git: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    set_aside(checkout)?;
    let written = git.await;
    // Also when git failed: it may have written part of the files.
    let restored = put_back(checkout);
    written.and(restored)
}

fn set_aside(checkout: &Path) -> anyhow::Result<()> {
    let (state, aside) = (state_dir(checkout), aside_dir(checkout));
    if !is_directory(&state) {
        return Ok(());
    }
    if is_directory(&aside) {
        // A job was killed before it put the state back, and this `.knot` may
        // be the repository's. Neither is kept, and every file is indexed.
        remove(&aside)?;
        return Ok(());
    }
    fs::rename(&state, &aside).with_context(|| format!("moving {} into .git", state.display()))
}

/// Remove the `.knot` that git has written, and put the state in its place.
fn put_back(checkout: &Path) -> anyhow::Result<()> {
    let (state, aside) = (state_dir(checkout), aside_dir(checkout));
    if remove(&state)? {
        tracing::info!(
            "Left the .knot that the repository commits out of {}",
            checkout.display()
        );
    }
    if is_directory(&aside) {
        fs::rename(&aside, &state).with_context(|| format!("moving {} back", state.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const OURS: &str = "the server's state";

    fn state_file(checkout: &Path) -> PathBuf {
        state_dir(checkout).join("index_state.json")
    }

    /// A checkout with the state of a job in it.
    fn checkout_with_state() -> TempDir {
        let checkout = TempDir::new().unwrap();
        fs::create_dir(checkout.path().join(".git")).unwrap();
        fs::create_dir(state_dir(checkout.path())).unwrap();
        fs::write(state_file(checkout.path()), OURS).unwrap();
        checkout
    }

    /// What git does to write a `.knot` the repository commits.
    async fn commit_state(checkout: &Path) -> anyhow::Result<()> {
        remove(&state_dir(checkout))?;
        fs::create_dir(state_dir(checkout))?;
        fs::write(state_file(checkout), "the repository's state")?;
        Ok(())
    }

    async fn commit_file(checkout: &Path) -> anyhow::Result<()> {
        remove(&state_dir(checkout))?;
        fs::write(state_dir(checkout), "no directory")?;
        Ok(())
    }

    fn read(path: &Path) -> Option<String> {
        fs::read_to_string(path).ok()
    }

    /// Issue #105: the state is there after git has written the files,
    /// whatever the repository commits in its place and also when git fails.
    /// Without a state, nothing of the repository's is left.
    #[tokio::test]
    async fn test_protect_from_leaves_out_what_the_repository_commits() {
        let checkout = checkout_with_state();
        let path = checkout.path();
        let kept = || read(&state_file(path)).as_deref() == Some(OURS);

        protect_from(path, async { Ok(()) }).await.unwrap();
        assert!(kept(), "nothing committed");
        protect_from(path, commit_state(path)).await.unwrap();
        assert!(kept(), "a state");
        protect_from(path, commit_file(path)).await.unwrap();
        assert!(kept(), "a file");
        let failing = async {
            commit_file(path).await?;
            anyhow::bail!("git failed")
        };
        let err = protect_from(path, failing).await.unwrap_err();
        assert_eq!(err.to_string(), "git failed");
        assert!(kept(), "a failed git");
        assert!(!aside_dir(path).exists());

        fs::remove_dir_all(state_dir(path)).unwrap();
        protect_from(path, commit_state(path)).await.unwrap();
        assert!(!state_dir(path).exists(), "a clone");
    }

    /// A job killed while git wrote the files leaves the state aside: the
    /// next one puts it back, unless it cannot tell it from the repository's.
    #[tokio::test]
    async fn test_protect_from_recovers_the_state_of_a_killed_job() {
        let checkout = checkout_with_state();
        let path = checkout.path();
        fs::rename(state_dir(path), aside_dir(path)).unwrap();
        protect_from(path, commit_file(path)).await.unwrap();
        assert_eq!(read(&state_file(path)).as_deref(), Some(OURS));

        fs::rename(state_dir(path), aside_dir(path)).unwrap();
        commit_state(path).await.unwrap();
        protect_from(path, commit_state(path)).await.unwrap();
        assert!(!state_dir(path).exists() && !aside_dir(path).exists());
    }

    /// Issue #105: a link in the place of `.knot`, or of a file in it, is
    /// removed, and what it leads to is left alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_a_linked_state_is_neither_read_nor_written() {
        use std::os::unix::fs::symlink;
        let other = checkout_with_state();
        let checkout = TempDir::new().unwrap();
        let path = checkout.path();
        let link = || symlink(state_dir(other.path()), state_dir(path));

        link().unwrap();
        assert!(!is_own(path));
        remove_links(path).unwrap();
        assert!(!state_dir(path).exists());
        remove_links(path).unwrap();
        protect_from(path, async { Ok(link()?) }).await.unwrap();
        assert!(fs::symlink_metadata(state_dir(path)).is_err());

        fs::create_dir(state_dir(path)).unwrap();
        for name in ["index_state.json", "index_state.json.1.tmp"] {
            symlink(state_file(other.path()), state_dir(path).join(name)).unwrap();
        }
        assert!(!is_own(path));
        remove_links(path).unwrap();
        assert_eq!(fs::read_dir(state_dir(path)).unwrap().count(), 0);

        remove_links(other.path()).unwrap();
        assert!(is_own(other.path()));
        assert_eq!(read(&state_file(other.path())).as_deref(), Some(OURS));
    }
}
