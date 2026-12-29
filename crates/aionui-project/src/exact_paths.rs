//! Git operations on exactly the files that are named.
//!
//! libgit2 reads the paths of a checkout, and those of its `reset_default`, as
//! patterns: `[id].tsx` also matches `i.tsx`, and a file called `*` matches the
//! whole project. Undoing one file then silently threw away edits in others.
//! Source control and the file snapshots always mean the file they name, so both
//! go through here.

use std::path::{Component, Path};

use git2::build::CheckoutBuilder;
use git2::{
    Delta, DiffOptions, ErrorCode, FileMode, Index, IndexEntry, IndexEntryExtendedFlag, IndexTime, Object, ObjectType,
    Repository,
};

/// Write the staged version of exactly `path` back to the work tree, overwriting
/// local edits. Returns `false`, and changes nothing, if there is no single staged
/// version: the file is staged as deleted, in conflict, only announced with
/// `git add -N`, or not in the index at all.
pub fn restore_staged_exactly(repo: &Repository, path: &str) -> Result<bool, git2::Error> {
    let staged = repo.index()?.get_path(checked(path)?, 0);
    let Some(staged) = staged.filter(|entry| !is_only_announced(entry)) else {
        return Ok(false);
    };
    let is_submodule = staged.mode == u32::from(FileMode::Commit);
    check_room(repo, path, is_submodule)?;
    // A checkout of the real index can also write its conflicts out again, over a
    // resolution that is half done. An index with only this file has none.
    let mut only = Index::new()?;
    only.add(&staged)?;
    repo.checkout_index(Some(&mut only), Some(&mut exact_checkout(path)))?;
    Ok(true)
}

/// Write the version in `commit` of exactly this file back to the work tree,
/// overwriting local edits. Returns `false`, and changes nothing, if `commit` does
/// not have it: a forced checkout would delete the file, and what is staged may be
/// its only copy. A folder is refused, because new files in it would be deleted.
pub fn restore_committed_exactly(repo: &Repository, commit: &Object<'_>, path: &str) -> Result<bool, git2::Error> {
    let committed = match commit.peel_to_tree()?.get_path(checked(path)?) {
        Err(err) if err.code() == ErrorCode::NotFound => return Ok(false),
        found => found?,
    };
    if committed.kind() == Some(ObjectType::Tree) {
        return Err(git2::Error::from_str(&format!("`{path}` is a folder")));
    }
    check_room(repo, path, committed.kind() == Some(ObjectType::Commit))?;
    repo.checkout_tree(commit, Some(&mut exact_checkout(path)))?;
    Ok(true)
}

/// Put exactly this file back to its version in `commit`, in the work tree and in the
/// index. Returns `false`, and changes nothing, if `commit` does not have it. A folder
/// is refused.
pub fn reset_exactly(repo: &Repository, commit: &Object<'_>, path: &str) -> Result<bool, git2::Error> {
    if !restore_committed_exactly(repo, commit, path)? {
        return Ok(false);
    }
    unstage_exactly(repo, commit, [path])?;
    Ok(true)
}

/// Whether `git add -N` announced this file. The index then has its name, but an
/// empty text, so git has no copy of what is in the work tree.
pub fn is_only_announced(entry: &IndexEntry) -> bool {
    IndexEntryExtendedFlag::from_bits_truncate(entry.flags_extended).contains(IndexEntryExtendedFlag::INTENT_TO_ADD)
}

/// Undo what is staged for exactly `paths`: the index gets back the version in
/// `commit`, and a file that `commit` does not have leaves the index. The work tree
/// is not touched. A folder stands for everything below it. If it fails, nothing
/// has changed.
///
/// This replaces libgit2's `reset_default`, which offers no way to turn its
/// patterns off.
pub fn unstage_exactly<'p>(
    repo: &Repository,
    commit: &Object<'_>,
    paths: impl IntoIterator<Item = &'p str>,
) -> Result<(), git2::Error> {
    let mut options = DiffOptions::new();
    options.reverse(true).disable_pathspec_match(true);
    let mut named = false;
    for path in paths {
        checked(path)?;
        options.pathspec(path);
        named = true;
    }
    if !named {
        // Without any path the comparison would cover the whole project.
        return Ok(());
    }

    let tree = commit.peel_to_tree()?;
    let mut index = repo.index()?;
    let diff = repo.diff_tree_to_index(Some(&tree), Some(&index), Some(&mut options))?;
    let result = put_back(&mut index, &diff).and_then(|()| index.write());
    if result.is_err() {
        // The repository keeps this index in memory. The next action would write the
        // half that was done.
        let _ = index.read(true);
    }
    result
}

/// Apply a comparison from the index (old side) to a commit (new side) to the index.
fn put_back(index: &mut Index, diff: &git2::Diff<'_>) -> Result<(), git2::Error> {
    // A file that became a link, or the other way round, is listed twice: first to
    // come back and then to leave the index. In that order it would end up staged as
    // deleted, so everything that leaves goes first.
    let (leaving, coming_back): (Vec<_>, Vec<_>) = diff.deltas().partition(|d| d.status() == Delta::Deleted);
    for delta in leaving {
        let path = readable(delta.old_file())?;
        index.conflict_remove(path)?;
        index.remove(path, 0)?;
    }
    for delta in coming_back {
        match index.conflict_remove(readable(delta.old_file())?) {
            // Staged as deleted: the index has no entry that could be in conflict.
            Err(err) if err.code() == ErrorCode::NotFound => {}
            result => result?,
        }
        let committed = delta.new_file();
        let unknown = IndexTime::new(0, 0);
        index.add(&IndexEntry {
            ctime: unknown,
            mtime: unknown,
            dev: 0,
            ino: 0,
            mode: committed.mode().into(),
            uid: 0,
            gid: 0,
            file_size: 0,
            id: committed.id(),
            flags: 0,
            flags_extended: 0,
            path: committed.path_bytes().unwrap_or_default().to_vec(),
        })?;
    }
    Ok(())
}

fn readable(file: git2::DiffFile<'_>) -> Result<&Path, git2::Error> {
    file.path()
        .ok_or_else(|| git2::Error::from_str("a staged file has no readable name"))
}

/// A forced checkout makes room for the file it writes. It deletes a file that stands
/// where a folder of `path` or a submodule belongs, and a whole folder that stands in
/// the place of `path`. Git has no copy of them, so the user has to move them first.
fn check_room(repo: &Repository, path: &str, is_submodule: bool) -> Result<(), git2::Error> {
    let Some(workdir) = repo.workdir() else {
        return Ok(());
    };
    let mut place = workdir.to_path_buf();
    let mut parts = Path::new(path).components().peekable();
    while let Some(part) = parts.next() {
        place.push(part);
        let Ok(found) = std::fs::symlink_metadata(&place) else {
            return Ok(());
        };
        if found.is_dir() != (is_submodule || parts.peek().is_some()) {
            let name = place.strip_prefix(workdir).unwrap_or(&place).display();
            return Err(git2::Error::from_str(&format!("`{name}` is in the way")));
        }
    }
    Ok(())
}

/// git2 panics on some names instead of returning an error: on a NUL byte, and in
/// places on a path that is empty or does not start inside the repository.
fn checked(path: &str) -> Result<&Path, git2::Error> {
    let inside = matches!(Path::new(path).components().next(), Some(Component::Normal(_)));
    if !inside || path.contains('\0') {
        return Err(git2::Error::from_str("not the name of a file in the repository"));
    }
    Ok(Path::new(path))
}

/// A checkout that overwrites exactly `path` and leaves the index alone.
fn exact_checkout(path: &str) -> CheckoutBuilder<'static> {
    let mut builder = CheckoutBuilder::new();
    // Updating the index would also drop the conflicts of other files when the name
    // is `*` or starts with `#`: libgit2 then takes it to mean every conflict.
    builder
        .force()
        .update_index(false)
        .disable_pathspec_match(true)
        .path(path);
    // libgit2 narrows its scan to the common start of all paths and drops the
    // backslashes from that, so `a\b` alone would not be found. A second path keeps
    // the name out of it. It selects nothing: git never tracks `.git`.
    builder.path(".git");
    builder
}

#[cfg(test)]
#[path = "exact_paths_test.rs"]
mod exact_paths_test;
