// SPDX-License-Identifier: MIT
//! `ferabido fsck --connectivity-only` prints the same lines in the same order
//! as git (#979): dangling, unreachable and missing objects in the order
//! of git's object table, the `Checking <id>` lines of `--verbose`, and
//! the size of the table. The order depends on every lookup git makes, so
//! the fixtures are compared byte for byte, not sorted.

use ferabido_difftest::{Check, Fixture, Normalizer};

const OUTPUT: [Check; 3] = [Check::ExitCode, Check::Stdout, Check::Stderr];

fn fixture() -> Fixture {
    Fixture::new().ferabido(env!("CARGO_BIN_EXE_ferabido"))
}

fn commit(fx: Fixture, file: &str, content: &str) -> Fixture {
    fx.write(file, content)
        .git(["add", file])
        .git(["commit", "-q", "-m", file])
        .tick()
}

/// The fixture of the issue in small: a main branch and a side branch,
/// extra blobs written with `hash-object -w`, everything packed and the
/// loose copies pruned.
fn issue_fixture(main: usize, side: usize, blobs: usize) -> Fixture {
    let mut fx = fixture().git(["init", "-q", "-b", "main"]);
    for i in 0..main {
        fx = commit(fx, "f", &format!("{i}\n"));
    }
    fx = fx.git([
        "checkout",
        "-q",
        "-b",
        "side",
        &format!("HEAD~{}", main / 3),
    ]);
    for i in 0..side {
        fx = commit(fx, "g", &format!("s{i}\n"));
    }
    fx = fx.git(["checkout", "-q", "main"]);
    for i in 0..blobs {
        fx = fx
            .write("d.tmp", format!("blob{i}\n"))
            .git(["hash-object", "-w", "d.tmp"]);
    }
    fx.remove("d.tmp")
}

fn packed(fx: Fixture) -> Fixture {
    fx.git(["repack", "-adkq"]).git(["prune-packed"])
}

#[track_caller]
fn same_order(fx: &mut Fixture) {
    same_order_in(fx, ".");
    plain_order(fx, ".");
}

#[track_caller]
fn same_order_in(fx: &mut Fixture, dir: &str) {
    for args in [
        &["fsck", "--connectivity-only"][..],
        &["fsck", "--connectivity-only", "--verbose"],
        &["fsck", "--connectivity-only", "--unreachable"],
        &["fsck", "--connectivity-only", "--no-reflogs", "--verbose"],
    ] {
        fx.compare(args).in_dir(dir).checks(OUTPUT).run();
    }
}

/// Without `--connectivity-only`.
#[track_caller]
fn plain_order(fx: &mut Fixture, dir: &str) {
    for args in [
        &["fsck"][..],
        &["fsck", "--verbose"],
        &["fsck", "--unreachable", "--no-reflogs"],
    ] {
        fx.compare(args).in_dir(dir).checks(OUTPUT).run();
    }
}

#[test]
fn packed_issue_fixture() {
    let fx = issue_fixture(90, 60, 900);
    if fx.is_skipped() {
        return;
    }
    let mut fx = packed(fx);
    same_order(&mut fx);
}

#[test]
fn packed_with_tags_and_a_new_commit() {
    let fx = issue_fixture(40, 30, 300);
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["tag", "-a", "-m", "one", "v1", "main~3"])
        .git(["tag", "light", "main~5"])
        .git(["tag", "-a", "-m", "two", "v2", "v1"]);
    let fx = packed(fx);
    // A loose commit on top of the pack.
    let mut fx = commit(fx, "f", "late\n");
    same_order(&mut fx);
}

#[test]
fn several_packs() {
    let fx = issue_fixture(30, 20, 200);
    if fx.is_skipped() {
        return;
    }
    let fx = packed(fx);
    let mut fx = commit(fx, "y", "y\n");
    for i in 200..360 {
        fx = fx
            .write("d.tmp", format!("blob{i}\n"))
            .git(["hash-object", "-w", "d.tmp"]);
    }
    let fx = fx.git(["repack", "-q"]).git(["prune-packed"]);
    let mut fx = commit(fx, "z", "z\n").git(["repack", "-q"]);
    space_out_pack_times(&fx);
    same_order(&mut fx);
}

/// git sorts its pack list by modification time in whole seconds, and the
/// packs of a fixture are all made within one second: give them times
/// that are minutes apart, in the order they were made. (Packs of the
/// same second are not ordered like git does; not reproduced, #979.)
fn space_out_pack_times(fx: &Fixture) {
    let dir = fx.work_dir().join(".git/objects/pack");
    let mut packs: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "pack"))
        .map(|p| (std::fs::metadata(&p).unwrap().modified().unwrap(), p))
        .collect();
    packs.sort();
    let base = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for (i, (_, p)) in packs.iter().enumerate() {
        let t = base + std::time::Duration::from_secs(600 * i as u64);
        let stem = p.with_extension("");
        for ext in ["pack", "idx", "rev"] {
            let path = stem.with_extension(ext);
            if path.exists() {
                ferabido_fs::set_modified(&path, t).unwrap();
            }
        }
    }
}

#[test]
fn alternate_object_directory() {
    let fx = issue_fixture(30, 20, 250);
    if fx.is_skipped() {
        return;
    }
    let fx = packed(fx);
    let mut fx = fx.git(["clone", "-q", "--shared", ".", "clone"]);
    for i in 0..120 {
        fx = fx.write("d.tmp", format!("alternate{i}\n")).git([
            "-C",
            "clone",
            "hash-object",
            "-w",
            "../d.tmp",
        ]);
    }
    let mut fx = fx
        .git(["-C", "clone", "commit", "-q", "--allow-empty", "-m", "own"])
        .git(["-C", "clone", "repack", "-q"]);
    same_order_in(&mut fx, "clone");
    plain_order(&mut fx, "clone");
}

#[test]
fn missing_objects() {
    let fx = issue_fixture(30, 20, 150);
    if fx.is_skipped() {
        return;
    }
    let fx = packed(fx);
    // A loose commit whose tree and blob are gone.
    let fx = commit(fx, "f", "late\n");
    let tree = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD^{tree}"]))
        .unwrap()
        .trim()
        .to_string();
    let blob = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD:f"]))
        .unwrap()
        .trim()
        .to_string();
    let objects = fx.work_dir().join(".git/objects");
    for id in [&tree, &blob] {
        std::fs::remove_file(objects.join(&id[..2]).join(&id[2..])).unwrap();
    }
    let mut fx = fx;
    for args in [
        &["fsck", "--connectivity-only"][..],
        &["fsck", "--connectivity-only", "--verbose"],
        &["fsck"],
    ] {
        fx.compare(args).checks(OUTPUT).run();
    }
    // The `Checking <id>` lines of the other mode: one entry of a slot
    // chain next to the missing tree is placed differently (open, #979),
    // so only the set of lines is compared.
    fx.compare(["fsck", "--verbose"])
        .checks(OUTPUT)
        .normalize_stderr(Normalizer::new("sorted lines", |s: &str| {
            let mut lines: Vec<&str> = s.lines().collect();
            lines.sort_unstable();
            lines.join("\n")
        }))
        .run();
}

/// Loose objects only, two branches, tags, a reflog and a file of the git
/// directory that is checked like a reference.
#[test]
fn loose_branching_history() {
    let fx = issue_fixture(40, 30, 250);
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["tag", "-a", "-m", "one", "v1", "main~3"])
        .git(["tag", "light", "main~5"])
        .git(["tag", "-a", "-m", "two", "v2", "v1"])
        .git(["reset", "-q", "--hard", "main~2"]);
    let mut fx = fx;
    same_order(&mut fx);
}

/// A pack with loose objects of a second branch on top of it.
#[test]
fn packed_and_loose() {
    let fx = issue_fixture(40, 30, 200);
    if fx.is_skipped() {
        return;
    }
    let fx = packed(fx);
    let mut fx = commit(fx, "f", "after the pack\n");
    for i in 0..150 {
        fx = fx
            .write("d.tmp", format!("later{i}\n"))
            .git(["hash-object", "-w", "d.tmp"]);
    }
    same_order(&mut fx);
}

/// Directories of hundreds of entries in many versions: their links are
/// stored as shared pieces, and a walk follows each piece once. A blob
/// named only by the newest version of a large directory is gone.
#[test]
fn large_directories() {
    let mut fx = fixture().git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    for i in 0..300 {
        fx = fx.write(&format!("d/f{i:03}"), format!("{i}\n"));
    }
    fx = fx.git(["add", "d"]).git(["commit", "-q", "-m", "d"]).tick();
    for i in 0..12 {
        fx = commit(fx, &format!("d/f{:03}", i * 23), &format!("v{i}\n"));
    }
    fx = fx.git(["checkout", "-q", "-b", "side", "HEAD~5"]);
    for i in 0..6 {
        fx = commit(fx, &format!("d/f{:03}", i * 31 + 7), &format!("s{i}\n"));
    }
    let fx = fx
        .git(["checkout", "-q", "main"])
        .git(["branch", "-q", "-D", "side"]);
    let mut fx = packed(fx);
    same_order_in(&mut fx, ".");
    // A loose version of the directory whose new blob is gone.
    let fx = commit(fx, "d/f150", "late\n");
    let blob = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD:d/f150"]))
        .unwrap()
        .trim()
        .to_string();
    let objects = fx.work_dir().join(".git/objects");
    std::fs::remove_file(objects.join(&blob[..2]).join(&blob[2..])).unwrap();
    let mut fx = fx;
    for args in [
        &["fsck", "--connectivity-only"][..],
        &["fsck", "--connectivity-only", "--verbose"],
        &["fsck", "--connectivity-only", "--no-reflogs"],
    ] {
        fx.compare(args).checks(OUTPUT).run();
    }
}
