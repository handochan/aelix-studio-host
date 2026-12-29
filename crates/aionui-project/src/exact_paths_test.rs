//! The behaviour of `reset_default` that `unstage_exactly` has to keep. That each
//! caller touches only the file it names is tested where the callers are.

use std::path::Path;

use git2::{IndexAddOption, ObjectType, Signature, Status};
use tempfile::TempDir;

use super::*;

fn write(dir: &Path, rel: &str, body: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, body).expect("write");
}

fn stage_everything(repo: &Repository) {
    let mut index = repo.index().expect("index");
    index.add_all(["*"], IndexAddOption::DEFAULT, None).expect("add all");
    index.update_all(["*"], None).expect("record deletions");
    index.write().expect("write index");
}

fn commit_staged(repo: &Repository) {
    let tree = repo.index().expect("index").write_tree().expect("tree");
    let tree = repo.find_tree(tree).expect("find tree");
    let sig = Signature::now("test", "test@test.local").expect("sig");
    repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
        .expect("commit");
}

fn head(repo: &Repository) -> Object<'_> {
    repo.head().expect("head").peel(ObjectType::Commit).expect("commit")
}

/// Path, stage, mode and content of every index entry.
fn entries(repo: &Repository) -> Vec<(String, u16, u32, String)> {
    let mut index = repo.index().expect("index");
    index.read(true).expect("reread");
    index
        .iter()
        .map(|e| {
            let stage = (e.flags >> 12) & 3;
            (
                String::from_utf8(e.path).expect("utf-8"),
                stage,
                e.mode,
                e.id.to_string(),
            )
        })
        .collect()
}

/// Replace the staged version of `file` by the three sides of a conflict.
fn put_in_conflict(repo: &Repository, file: &str) {
    let mut index = repo.index().expect("index");
    let mut side = index.get_path(Path::new(file), 0).expect("entry");
    index.remove_path(Path::new(file)).expect("drop");
    for stage in 1..=3 {
        side.flags = stage << 12;
        side.id = repo.blob(format!("side {stage}\n").as_bytes()).expect("blob");
        index.add(&side).expect("add side");
    }
    index.write().expect("write index");
}

/// A repository with one staged change of every kind and an unresolved conflict.
fn every_kind_of_change() -> (TempDir, Repository) {
    let tmp = TempDir::new().expect("tempdir");
    let repo = Repository::init(tmp.path()).expect("init");
    for file in [
        "changed.txt",
        "removed.txt",
        "becomes-folder",
        "dir/inner.txt",
        "clash.txt",
        "untouched.txt",
    ] {
        write(tmp.path(), file, "base\n");
    }
    stage_everything(&repo);
    commit_staged(&repo);

    write(tmp.path(), "changed.txt", "changed\n");
    write(tmp.path(), "added.txt", "added\n");
    write(tmp.path(), "dir/inner.txt", "changed\n");
    std::fs::remove_file(tmp.path().join("removed.txt")).expect("remove");
    std::fs::remove_file(tmp.path().join("becomes-folder")).expect("remove");
    write(tmp.path(), "becomes-folder/file.txt", "new\n");
    stage_everything(&repo);

    put_in_conflict(&repo, "clash.txt");
    (tmp, repo)
}

/// For ordinary names the result is the one `reset_default` gives, entry by entry.
#[test]
fn unstaging_ordinary_names_equals_reset_default() {
    for selection in [
        &["changed.txt"][..],
        &["added.txt"],
        &["removed.txt"],
        &["becomes-folder"],
        &["becomes-folder/file.txt"],
        &["dir"],
        &["dir/"],
        &["clash.txt"],
        &["untouched.txt", "not-there.txt"],
        &["added.txt", "changed.txt", "clash.txt", "dir/inner.txt", "removed.txt"],
    ] {
        let (_ours_dir, ours) = every_kind_of_change();
        let (_reference_dir, reference) = every_kind_of_change();
        assert_eq!(entries(&ours), entries(&reference), "same start");

        unstage_exactly(&ours, &head(&ours), selection.iter().copied()).expect("unstage");
        reference
            .reset_default(Some(&head(&reference)), selection)
            .expect("reset_default");

        assert_eq!(entries(&ours), entries(&reference), "selection {selection:?}");
    }
}

/// Without a path the comparison behind it would cover the whole project.
#[test]
fn unstaging_nothing_changes_nothing() {
    let (_dir, repo) = every_kind_of_change();
    let before = entries(&repo);
    unstage_exactly(&repo, &head(&repo), []).expect("nothing to do");
    assert_eq!(entries(&repo), before);
}

/// A folder still stands for everything below it when it is unstaged, and only that.
/// Resetting one would delete new files in it, so that is refused.
#[test]
fn a_folder_can_be_unstaged_but_not_reset() {
    for folder in ["src", "src/"] {
        let tmp = TempDir::new().expect("tempdir");
        let repo = Repository::init(tmp.path()).expect("init");
        let files = ["src/a.rs", "src/deep/b.rs", "srcs.rs"];
        for file in files {
            write(tmp.path(), file, "base\n");
        }
        stage_everything(&repo);
        commit_staged(&repo);
        for file in files {
            write(tmp.path(), file, "edited here\n");
        }
        stage_everything(&repo);

        unstage_exactly(&repo, &head(&repo), [folder]).expect("unstage");
        let staged = |file: &str| {
            repo.status_file(Path::new(file))
                .expect("status")
                .contains(Status::INDEX_MODIFIED)
        };
        assert_eq!(files.map(staged), [false, false, true], "unstage {folder}");

        write(tmp.path(), "src/new.rs", "the only copy\n");
        reset_exactly(&repo, &head(&repo), folder).expect_err("a folder is refused");
        assert_eq!(files.map(staged), [false, false, true], "reset {folder}");
        let read = |file: &str| std::fs::read_to_string(tmp.path().join(file)).expect("read");
        assert_eq!(files.map(read), ["edited here\n"; 3], "reset {folder}");
        assert_eq!(read("src/new.rs"), "the only copy\n");
    }
}

/// Resetting one file also updates its index entry. The conflicts of other files stay
/// open: git would otherwise accept a commit with conflict marks in it.
#[test]
fn resetting_a_file_keeps_the_conflicts_of_other_files() {
    let mut files = vec!["plain.txt", "[id].tsx", "#notes.md"];
    if cfg!(unix) {
        files.push("*");
    }
    for file in files {
        let tmp = TempDir::new().expect("tempdir");
        let repo = Repository::init(tmp.path()).expect("init");
        write(tmp.path(), file, "base\n");
        write(tmp.path(), "clash.txt", "base\n");
        stage_everything(&repo);
        commit_staged(&repo);
        write(tmp.path(), file, "edited here\n");
        put_in_conflict(&repo, "clash.txt");
        let before = entries(&repo);

        assert!(reset_exactly(&repo, &head(&repo), file).expect("reset"));

        assert_eq!(std::fs::read_to_string(tmp.path().join(file)).expect("read"), "base\n");
        assert_eq!(entries(&repo), before, "resetting {file:?}");
    }
}

/// A new file has no committed version to go back to. Its staged text is the only
/// copy git has, so a reset must not drop it.
#[test]
fn resetting_a_new_file_keeps_what_is_staged() {
    let (tmp, repo) = every_kind_of_change();
    let before = entries(&repo);
    assert!(
        !reset_exactly(&repo, &head(&repo), "added.txt").expect("reset"),
        "nothing to go back to"
    );
    assert_eq!(entries(&repo), before);
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("added.txt")).expect("read"),
        "added\n"
    );
}

/// A file that became a link (or the other way round) is listed twice, to come back
/// and to leave the index. Taken in that order, it ended up staged as deleted.
#[test]
fn unstaging_a_file_that_became_a_link_brings_the_file_back() {
    const FILE: u32 = 0o100644;
    const LINK: u32 = 0o120000;
    for ignore_case in [false, true] {
        for (committed, staged) in [(FILE, LINK), (LINK, FILE)] {
            let tmp = TempDir::new().expect("tempdir");
            let repo = Repository::init(tmp.path()).expect("init");
            let mut config = repo.config().expect("config");
            config.set_bool("core.ignorecase", ignore_case).expect("set");
            drop(repo);
            let repo = Repository::open(tmp.path()).expect("open");
            write(tmp.path(), "kind", "target\n");
            write(tmp.path(), "other.txt", "base\n");
            stage_everything(&repo);
            let stage_as = |mode: u32, text: &str| {
                let mut index = repo.index().expect("index");
                let mut entry = index.get_path(Path::new("kind"), 0).expect("entry");
                entry.mode = mode;
                entry.id = repo.blob(text.as_bytes()).expect("blob");
                index.add(&entry).expect("add");
                index.write().expect("write index");
            };
            stage_as(committed, "committed");
            commit_staged(&repo);
            let before = entries(&repo);
            stage_as(staged, "staged");
            assert_ne!(entries(&repo), before);

            unstage_exactly(&repo, &head(&repo), ["kind"]).expect("unstage");

            assert_eq!(
                entries(&repo),
                before,
                "{staged:o} back to {committed:o}, ignore case {ignore_case}"
            );
        }
    }
}

/// The caller retries a failed selection file by file, with the index that the
/// repository holds in memory. A half-done change in there would be written by the
/// next success.
#[test]
fn a_failed_unstage_changes_nothing() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = Repository::init(tmp.path()).expect("init");
    write(tmp.path(), "a.txt", "base\n");
    stage_everything(&repo);
    // A commit with a path that git refuses to put into an index.
    let blob = repo.blob(b"base\n").expect("blob");
    let odb = repo.odb().expect("odb");
    let tree_of = |entries: &[(&str, &str, git2::Oid)]| {
        let mut raw = Vec::new();
        for (mode, name, id) in entries {
            raw.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            raw.extend_from_slice(id.as_bytes());
        }
        odb.write(ObjectType::Tree, &raw).expect("tree")
    };
    let inner = tree_of(&[("100644", ".git", blob)]);
    let outer = tree_of(&[("100644", "a.txt", blob), ("40000", "z", inner)]);
    let sig = Signature::now("test", "test@test.local").expect("sig");
    let tree = repo.find_tree(outer).expect("find tree");
    repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
        .expect("commit");
    write(tmp.path(), "a.txt", "staged\n");
    stage_everything(&repo);
    let staged = repo
        .index()
        .expect("index")
        .get_path(Path::new("a.txt"), 0)
        .expect("entry")
        .id;

    unstage_exactly(&repo, &head(&repo), ["a.txt", "z"]).expect_err("z/.git is refused");

    let in_memory = repo
        .index()
        .expect("index")
        .get_path(Path::new("a.txt"), 0)
        .expect("entry")
        .id;
    assert_eq!(in_memory, staged, "a.txt is still staged");
}

/// git2 panics on some of these names.
#[test]
fn a_name_outside_the_repository_is_an_error() {
    let (_dir, repo) = every_kind_of_change();
    let before = entries(&repo);
    for name in ["", "a\0b", "/changed.txt", "../changed.txt", "./changed.txt"] {
        assert!(restore_staged_exactly(&repo, name).is_err(), "{name:?}");
        assert!(
            restore_committed_exactly(&repo, &head(&repo), name).is_err(),
            "{name:?}"
        );
        assert!(reset_exactly(&repo, &head(&repo), name).is_err(), "{name:?}");
        assert!(
            unstage_exactly(&repo, &head(&repo), ["changed.txt", name]).is_err(),
            "{name:?}"
        );
    }
    assert_eq!(entries(&repo), before);
}

/// A submodule is a folder in the work tree. A new file in its place must stay, and so
/// must the edits inside the submodule.
#[test]
fn a_submodule_needs_a_folder_in_its_place() {
    let (tmp, repo) = every_kind_of_change();
    let mut index = repo.index().expect("index");
    let mut link = index.get_path(Path::new("untouched.txt"), 0).expect("entry");
    link.path = b"sub".to_vec();
    link.mode = 0o160000;
    link.id = head(&repo).id();
    index.add(&link).expect("add submodule");
    index.write().expect("write index");

    write(tmp.path(), "sub", "the only copy\n");
    restore_staged_exactly(&repo, "sub").expect_err("a file is in the way");
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("sub")).expect("read"),
        "the only copy\n"
    );

    std::fs::remove_file(tmp.path().join("sub")).expect("remove");
    write(tmp.path(), "sub/edited.txt", "edited inside\n");
    assert!(restore_staged_exactly(&repo, "sub").expect("a folder is right"));
    let inside = std::fs::read_to_string(tmp.path().join("sub/edited.txt")).expect("read");
    assert_eq!(inside, "edited inside\n");
}

/// `git add -N` puts the name into the index with an empty text. Restoring that would
/// empty the file.
#[test]
fn an_announced_file_has_no_staged_version() {
    let (tmp, repo) = every_kind_of_change();
    let mut index = repo.index().expect("index");
    let mut announced = index.get_path(Path::new("untouched.txt"), 0).expect("entry");
    announced.path = b"new.txt".to_vec();
    announced.id = repo.blob(b"").expect("empty blob");
    announced.flags = git2::IndexEntryFlag::EXTENDED.bits();
    announced.flags_extended = IndexEntryExtendedFlag::INTENT_TO_ADD.bits();
    index.add(&announced).expect("announce");
    index.write().expect("write index");
    write(tmp.path(), "new.txt", "the only copy\n");

    assert!(!restore_staged_exactly(&repo, "new.txt").expect("answered"));

    let kept = std::fs::read_to_string(tmp.path().join("new.txt")).expect("read");
    assert_eq!(kept, "the only copy\n");
}
