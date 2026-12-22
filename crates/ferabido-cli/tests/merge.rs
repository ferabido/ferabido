// SPDX-License-Identifier: MIT
//! Differential tests of `merge` (#57): `HEAD`, refs, reflogs, the index
//! with its conflict stages, the work tree, the state files (`MERGE_HEAD`,
//! `MERGE_MSG`, `MERGE_MODE`, `SQUASH_MSG`, `AUTO_MERGE`, `ORIG_HEAD`,
//! `MERGE_AUTOSTASH`) and every message, against the reference git.

use ferabido_difftest::{Check, Comparison, Fixture};

/// `main` changes f (last line) and g on top of `init` (f, g, d/x);
/// `side` changes f (first line) and adds h, then s2 (annotated tag `vs`);
/// `conf` changes g (conflicts with main); `md` deletes g
/// (modify/delete); `ahead` is main plus a commit; `orphan` is unrelated.
/// `main` is checked out.
fn fixture() -> Fixture {
    Fixture::new()
        .ferabido(env!("CARGO_BIN_EXE_ferabido"))
        .git(["init", "-q", "-b", "main"])
        .write("f", "1\n2\n3\n4\n5\n")
        .write("g", "g\n")
        .write("d/x", "x\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "init"])
        .git(["tag", "v0"])
        .git(["branch", "side"])
        .git(["branch", "conf"])
        .git(["branch", "md"])
        .tick()
        .write("f", "1\n2\n3\n4\n5x\n")
        .write("g", "main g\n")
        .git(["commit", "-q", "-a", "-m", "main1"])
        .git(["checkout", "-q", "side"])
        .tick()
        .write("f", "1x\n2\n3\n4\n5\n")
        .write("h", "h\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "side1"])
        .tick()
        .write("s2", "s2\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "side2\n\nbody of side2"])
        .git(["tag", "-a", "-m", "tag message", "vs"])
        .git(["update-ref", "refs/remotes/origin/side", "HEAD"])
        .git(["checkout", "-q", "conf"])
        .tick()
        .write("g", "conf g\n")
        .git(["commit", "-q", "-a", "-m", "conf1"])
        .git(["checkout", "-q", "md"])
        .git(["rm", "-q", "g"])
        .git(["commit", "-q", "-m", "md1"])
        .git(["checkout", "-q", "--orphan", "orphan"])
        .git(["rm", "-q", "-r", "-f", "."])
        .write("o", "o\n")
        .git(["add", "o"])
        .git(["commit", "-q", "-m", "orphan1"])
        .git(["checkout", "-q", "-f", "main"])
        .git(["branch", "ahead"])
        .git(["checkout", "-q", "ahead"])
        .tick()
        .write("n", "n\n")
        .git(["add", "n"])
        .git(["commit", "-q", "-m", "ahead1"])
        .git(["checkout", "-q", "main"])
        .tick()
}

fn files(c: Comparison<'_>) -> Comparison<'_> {
    c.git_file("MERGE_MODE")
        .git_file("SQUASH_MSG")
        .git_file("AUTO_MERGE")
        .git_file("MERGE_AUTOSTASH")
}

/// Runs each case in a fresh fixture prepared by `prep`; reports every
/// differing case.
fn cases(prep: impl Fn(Fixture) -> Fixture, cases: &[&[&str]]) {
    cases_skipping(prep, &[], cases);
}

/// [`cases`] without the checks `skip`.
fn cases_skipping(prep: impl Fn(Fixture) -> Fixture, skip: &[Check], cases: &[&[&str]]) {
    let mut failed = Vec::new();
    for args in cases {
        let fx = prep(fixture());
        if fx.is_skipped() {
            return;
        }
        let mut fx = fx;
        let mut c = files(fx.compare(*args));
        for check in skip {
            c = c.skip(*check);
        }
        if let Err(m) = c.try_run() {
            failed.push(m.to_string());
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
}

/// Several annotated tags: each tag message gets a comment naming it.
#[test]
fn several_tag_messages() {
    cases(
        |fx| fx.git(["tag", "-a", "-m", "ahead tag\n\nmore", "va", "ahead"]),
        &[
            &[
                "-c",
                "alias.t=!git fetch -q . tag vs tag va && git fmt-merge-msg <.git/FETCH_HEAD",
                "t",
            ],
            &[
                "-c",
                "core.commentChar=;",
                "-c",
                "alias.t=!git fetch -q . tag vs ahead && git fmt-merge-msg <.git/FETCH_HEAD",
                "t",
            ],
            &[
                "-c",
                "core.commentChar=;",
                "-c",
                "alias.t=!git fetch -q . tag vs tag va && git fmt-merge-msg <.git/FETCH_HEAD",
                "t",
            ],
        ],
    );
}

#[test]
fn merge_clean() {
    cases(
        |fx| fx,
        &[
            &["merge", "side"],
            &["merge", "-q", "side"],
            &["merge", "-v", "side"],
            &["merge", "-n", "side"],
            &["merge", "--no-stat", "side"],
            &["-c", "merge.stat=false", "merge", "side"],
            &["-c", "merge.stat=false", "merge", "--stat", "side"],
            &["merge", "--no-commit", "side"],
            &["merge", "--no-commit", "--no-ff", "side"],
            &["merge", "--squash", "side"],
            &["merge", "--log", "side"],
            &["merge", "--log=1", "side"],
            &["-c", "merge.log=true", "merge", "side"],
            &["-c", "merge.log=1", "merge", "side"],
            &["merge", "--no-log", "side"],
            &["merge", "-m", "my message", "side"],
            &["merge", "-m", "a", "-m", "b", "--log", "side"],
            &["merge", "--signoff", "side"],
            &["merge", "--into-name", "foo", "side"],
            &["-c", "merge.suppressDest=", "merge", "side"],
            &[
                "-c",
                "merge.suppressDest=ma*",
                "merge",
                "--into-name",
                "mx",
                "side",
            ],
            &["merge", "vs"],
            &["merge", "--log", "vs"],
            &["merge", "side~1"],
            &["merge", "side^"],
            &["merge", "side^0"],
            &["merge", "--log", "side~1"],
            &["merge", "origin/side"],
            &["merge", "refs/heads/side"],
            &["merge", "side", "side"],
            &["merge", "-s", "ours", "side"],
            &["merge", "-s", "recursive", "side"],
            &["merge", "-s", "ort", "side"],
            &["merge", "-s", "foo", "side"],
            &["merge", "-X", "foo", "side"],
            &["merge", "--allow-unrelated-histories", "orphan"],
            &["merge", "orphan"],
            &["merge", "--ff-only", "side"],
            &["-c", "merge.ff=only", "merge", "side"],
            &["-c", "advice.diverging=false", "merge", "--ff-only", "side"],
            &["merge", "--compact-summary", "side"],
            &["-c", "merge.stat=compact", "merge", "side"],
            &["-c", "merge.stat=compact", "merge", "--stat", "side"],
            &["merge", "--cleanup=scissors", "-e", "side"],
        ],
    );
    // A name that exists only as remote-tracking branches.
    cases(
        |fx| {
            fx.git(["update-ref", "refs/remotes/origin/nl", "side"])
                .git(["update-ref", "refs/remotes/up/nl", "side"])
                .git(["update-ref", "refs/remotes/up/other", "side"])
        },
        &[&["merge", "nl"], &["merge", "other"], &["merge", "nothere"]],
    );
    cases(
        |fx| {
            fx.git(["update-ref", "refs/remotes/origin/nl", "side"])
                .git(["update-ref", "refs/heads/origin/nl", "side"])
        },
        &[&["merge", "nl"]],
    );
}

/// `FETCH_HEAD` as written by `fetch`.
#[test]
fn merge_fetch_head() {
    let line = |flag: &str, desc: &str, rev: &str, fx: &Fixture| {
        let id = String::from_utf8(fx.git_stdout(["rev-parse", rev])).unwrap();
        format!("{}\t{flag}\t{desc}\n", id.trim())
    };
    let with = |entries: &'static [(&'static str, &'static str, &'static str)]| {
        move |fx: Fixture| {
            let text: String = entries.iter().map(|(f, d, r)| line(f, d, r, &fx)).collect();
            fx.write(".git/FETCH_HEAD", text)
        }
    };
    cases(
        with(&[("", "branch 'side' of ../x", "side")]),
        &[&["merge", "FETCH_HEAD"], &["merge", "--log", "FETCH_HEAD"]],
    );
    cases(
        with(&[("", "'abc' of ../x", "side")]),
        &[&["merge", "FETCH_HEAD"]],
    );
    cases(with(&[("", "../x", "side")]), &[&["merge", "FETCH_HEAD"]]);
    // "of ." is left out; the --log headings name the source.
    cases(
        with(&[("", "branch 'side' of .", "side")]),
        &[&["merge", "FETCH_HEAD"], &["merge", "--log", "FETCH_HEAD"]],
    );
    cases(
        with(&[("", "remote-tracking branch 'origin/side' of .", "side")]),
        &[&["merge", "--log", "FETCH_HEAD"]],
    );
    cases(
        with(&[("", "remote-tracking branch 'origin/side' of ../y", "side")]),
        &[&["merge", "--log", "FETCH_HEAD"]],
    );
    cases(
        with(&[("", "'x' of .", "side")]),
        &[&["merge", "--log", "FETCH_HEAD"]],
    );
    cases(
        with(&[("", ".", "side")]),
        &[&["merge", "--log", "FETCH_HEAD"]],
    );
    cases(
        with(&[("not-for-merge", "branch 'side' of ../x", "side")]),
        &[&["merge", "FETCH_HEAD"]],
    );
    cases(|fx| fx, &[&["merge", "FETCH_HEAD"]]);
}

#[test]
fn merge_fast_forward() {
    cases(
        |fx| fx,
        &[
            &["merge", "ahead"],
            &["merge", "-q", "ahead"],
            &["merge", "--ff-only", "ahead"],
            &["merge", "--no-ff", "ahead"],
            &["-c", "merge.ff=false", "merge", "ahead"],
            &["-c", "merge.ff=false", "merge", "--ff", "ahead"],
            &["merge", "--squash", "ahead"],
            &["merge", "--no-commit", "ahead"],
            &["merge", "-n", "ahead"],
            &["merge", "-s", "ours", "ahead"],
            &["merge", "--no-ff", "--no-commit", "ahead"],
        ],
    );
}

#[test]
fn merge_up_to_date_and_errors() {
    cases(
        |fx| fx,
        &[
            &["merge", "main"],
            &["merge", "v0"],
            &["merge", "HEAD"],
            &["merge", "-q", "v0"],
            &["merge", "nope"],
            &["merge"],
            &["merge", "--abort"],
            &["merge", "--continue"],
            &["merge", "--quit"],
            &["merge", "--abort", "side"],
            &["merge", "--continue", "side"],
            &["merge", "--squash", "--no-ff", "side"],
            &["merge", "--squash", "--commit", "side"],
            &["merge", "-h"],
        ],
    );
}

#[test]
fn merge_conflicts() {
    cases(
        |fx| fx,
        &[
            &["merge", "conf"],
            &["merge", "-q", "conf"],
            &["merge", "md"],
            &["merge", "--squash", "conf"],
            &["merge", "--no-commit", "conf"],
            &["merge", "--no-ff", "conf"],
            &["merge", "-m", "custom", "conf"],
            &["-c", "merge.conflictStyle=diff3", "merge", "conf"],
            &["-c", "core.commentChar=;", "merge", "conf"],
            &["merge", "-X", "ours", "conf"],
            &["merge", "-X", "theirs", "conf"],
            &["merge", "-X", "theirs", "md"],
            &["-c", "commit.cleanup=scissors", "merge", "conf"],
            &["-c", "commit.cleanup=scissors", "merge", "--squash", "conf"],
        ],
    );
}

/// What follows a conflicted merge.
#[test]
fn merge_after_conflict() {
    let conflicted = |fx: Fixture| fx.git_output_ok(&["merge", "conf"]);
    cases(
        conflicted,
        &[
            &["merge", "--abort"],
            &["merge", "--quit"],
            &["merge", "--continue"],
            &["merge", "side"],
            &["status"],
            &["commit", "-q", "-a", "-m", "resolved"],
        ],
    );
    let resolved = |fx: Fixture| {
        fx.git_output_ok(&["merge", "conf"])
            .write("g", "resolved\n")
            .git(["add", "g"])
    };
    cases(
        resolved,
        &[
            &["merge", "--continue"],
            &["merge", "side"],
            &["merge", "--abort"],
            &["commit", "--no-edit"],
        ],
    );
    // Local changes survive an abort.
    cases(
        |fx| {
            fx.write("d/x", "local\n")
                .write("u", "untracked\n")
                .git_output_ok(&["merge", "conf"])
        },
        &[&["merge", "--abort"]],
    );
    // Committing a squash.
    cases(
        |fx| fx.git(["merge", "-q", "--squash", "side"]),
        &[&["commit", "--no-edit"], &["commit", "-m", "given"]],
    );
    cases(
        |fx| {
            fx.git_output_ok(&["merge", "--squash", "conf"])
                .write("g", "resolved\n")
                .git(["add", "g"])
        },
        &[&["commit", "--no-edit"]],
    );
    cases(
        |fx| fx.git(["merge", "-q", "--no-commit", "side"]),
        &[
            &["merge", "--abort"],
            &["merge", "--continue"],
            &["merge", "side"],
        ],
    );
}

/// `--autostash` and `merge.autoStash`: the stash (`MERGE_AUTOSTASH`,
/// `refs/stash`), when it is applied and what happens when that
/// conflicts.
#[test]
fn merge_autostash() {
    let dirty = |fx: Fixture| fx.write("d/x", "dirty\n");
    cases(
        dirty,
        &[
            &["merge", "--autostash", "side"],
            &["merge", "--autostash", "-q", "side"],
            &["merge", "--autostash", "ahead"],
            &["merge", "--autostash", "conf"],
            &["merge", "--autostash", "--no-commit", "side"],
            &["merge", "--autostash", "--squash", "side"],
            &["merge", "--autostash", "--ff-only", "side"],
            &["merge", "--autostash", "v0"],
            &["merge", "--autostash", "-s", "ours", "side"],
            &["-c", "merge.autostash=true", "merge", "side"],
        ],
    );
    // Without the stash git records the local changes in internal commits
    // on the way, which ferabido does not.
    cases_skipping(
        dirty,
        &[Check::Objects],
        &[
            &[
                "-c",
                "merge.autostash=true",
                "merge",
                "--no-autostash",
                "side",
            ],
            &["merge", "--no-autostash", "side"],
        ],
    );
    // Staged changes, a clean tree, changes the merge result conflicts with.
    cases(
        |fx| fx.write("d/x", "staged\n").git(["add", "d/x"]),
        &[&["merge", "--autostash", "side"]],
    );
    cases(|fx| fx, &[&["merge", "--autostash", "side"]]);
    cases(
        |fx| fx.write("h", "untracked\n").write("f", "dirty\n"),
        &[
            &["merge", "--autostash", "side"],
            &["merge", "--autostash", "ahead"],
        ],
    );
    cases(
        |fx| fx.write("f", "1\n2\n3\n4\nlocal\n"),
        &[&["merge", "--autostash", "side"]],
    );
    // The stash waits for the end of a stopped merge.
    let stopped = |fx: Fixture| dirty(fx).git_output_ok(&["merge", "--autostash", "conf"]);
    cases(
        stopped,
        &[
            &["merge", "--abort"],
            &["merge", "--quit"],
            &["commit", "-q", "-a", "-m", "resolved"],
            &["status"],
        ],
    );
    cases(
        |fx| stopped(fx).write("g", "resolved\n").git(["add", "g"]),
        &[&["merge", "--continue"], &["commit", "--no-edit"]],
    );
    cases(
        |fx| dirty(fx).git(["merge", "-q", "--autostash", "--squash", "side"]),
        &[&["commit", "--no-edit"]],
    );
    cases(
        |fx| {
            fx.write("g", "dirty g\n")
                .git_output_ok(&["merge", "--autostash", "conf"])
                .write("g", "resolved\n")
                .git(["add", "g"])
        },
        &[&["commit", "-q", "-m", "resolved"]],
    );
}

/// Local changes and untracked files.
#[test]
fn merge_local_changes() {
    // Staged changes refuse a true merge. git also records internal
    // commits and a reflog entry "updating HEAD" on the way, which ferabido
    // does not.
    let staged = || fixture().write("d/x", "staged\n").git(["add", "d/x"]);
    let mut fx = staged();
    if fx.is_skipped() {
        return;
    }
    files(fx.compare(["merge", "side"]))
        .skip(Check::Objects)
        .skip(Check::Reflogs)
        .run();
    cases(|_| staged(), &[&["merge", "ahead"]]);
    // A dirty file the merge does not touch is kept. (git stores the
    // local changes in internal commits on the way.)
    cases_skipping(
        |fx| fx.write("d/x", "dirty\n"),
        &[Check::Objects],
        &[&["merge", "side"], &["merge", "ahead"], &["merge", "conf"]],
    );
    // A dirty file the merge changes refuses it.
    cases_skipping(
        |fx| fx.write("f", "dirty\n"),
        &[Check::Objects],
        &[&["merge", "side"], &["merge", "ahead"]],
    );
    // Untracked files in the way.
    cases(
        |fx| fx.write("h", "untracked\n").write("n", "untracked\n"),
        &[&["merge", "side"], &["merge", "ahead"]],
    );
}

/// A signed tag goes into a `mergetag` header (t4202 `--show-signature`
/// for merged tags); an unsigned one does not. The signature is not
/// checked, so a made-up one does.
#[test]
fn merge_signed_tag() {
    let signed = |fx: Fixture| {
        let id = String::from_utf8(fx.git_stdout(["rev-parse", "side"])).unwrap();
        let tag = format!(
            "object {}\ntype commit\ntag sig\ntagger C O Mitter <committer@example.com> 1112912053 -0700\n\n\
             signed tag\n\n-----BEGIN PGP SIGNATURE-----\n\nabc\n-----END PGP SIGNATURE-----\n",
            id.trim()
        );
        let fx = fx.write(".git/tag.txt", tag);
        let tag_id =
            String::from_utf8(fx.git_stdout(["hash-object", "-t", "tag", "-w", ".git/tag.txt"]))
                .unwrap();
        let fx = fx.git(["update-ref", "refs/tags/sig", tag_id.trim()]);
        let sig2 = String::from_utf8(fx.git_stdout(["rev-parse", "ahead"])).unwrap();
        let tag2 = format!(
            "object {}\ntype commit\ntag sig2\ntagger C O Mitter <committer@example.com> 1112912053 -0700\n\n\
             second\n-----BEGIN SSH SIGNATURE-----\nxyz\n-----END SSH SIGNATURE-----\n",
            sig2.trim()
        );
        let fx = fx.write(".git/tag2.txt", tag2);
        let tag2_id =
            String::from_utf8(fx.git_stdout(["hash-object", "-t", "tag", "-w", ".git/tag2.txt"]))
                .unwrap();
        fx.git(["update-ref", "refs/tags/sig2", tag2_id.trim()])
    };
    cases(
        signed,
        &[
            &["merge", "--no-ff", "-m", "msg", "sig"],
            &["merge", "-m", "msg", "sig", "vs"],
            &["merge", "-m", "msg", "--no-ff", "sig2"],
            &["merge", "-m", "msg", "--no-ff", "vs"],
            &["merge", "-m", "msg", "--no-ff", "sig^0"],
        ],
    );
}

/// Merging into an unborn branch, from a detached HEAD, with an upstream.
#[test]
fn merge_special_heads() {
    cases(
        |fx| {
            fx.git(["checkout", "-q", "--orphan", "new"])
                .git(["rm", "-q", "-r", "-f", "."])
        },
        &[
            &["merge", "side"],
            &["merge", "side", "conf"],
            &["merge", "--squash", "side"],
        ],
    );
    cases(
        |fx| fx.git(["checkout", "-q", "--detach"]),
        &[&["merge", "side"], &["merge", "ahead"], &["merge"]],
    );
    cases(
        |fx| {
            fx.git(["config", "branch.main.remote", "."]).git([
                "config",
                "branch.main.merge",
                "refs/heads/side",
            ])
        },
        &[
            &["merge"],
            &["-c", "merge.defaultToUpstream=false", "merge"],
        ],
    );
    cases(
        |fx| fx.git(["config", "branch.main.remote", "origin"]),
        &[&["merge"]],
    );
    // `@{upstream}` names the remote-tracking branch in the message
    // (t1507: "Merge remote-tracking branch 'origin/side'").
    cases(
        |fx| {
            fx.git(["config", "remote.origin.url", "../x"])
                .git([
                    "config",
                    "remote.origin.fetch",
                    "+refs/heads/*:refs/remotes/origin/*",
                ])
                .git(["config", "branch.main.remote", "origin"])
                .git(["config", "branch.main.merge", "refs/heads/side"])
                .git(["branch", "other", "ahead"])
                .git(["config", "branch.other.remote", "origin"])
                .git(["config", "branch.other.merge", "refs/heads/side"])
        },
        &[
            &["merge", "@{u}"],
            &["merge", "main@{upstream}"],
            &["merge", "-s", "ours", "other@{u}"],
            &["merge", "other@{U}~1"],
            &["merge", "ahead@{u}"],
        ],
    );
    cases(
        |fx| fx.git(["config", "branch.main.mergeOptions", "--no-ff -q"]),
        &[&["merge", "ahead"]],
    );
}

/// The merge hooks.
#[test]
fn merge_hooks() {
    let hooks = |fx: Fixture| {
        let mut fx = fx;
        for h in [
            "pre-merge-commit",
            "prepare-commit-msg",
            "commit-msg",
            "post-merge",
        ] {
            fx = fx.write_executable(
                format!(".git/hooks/{h}"),
                format!(
                    "#!/bin/sh\necho \"{h} $* [$GIT_REFLOG_ACTION] [$GIT_EDITOR] [$GIT_INDEX_FILE]\"\n"
                ),
            );
        }
        fx
    };
    cases(
        hooks,
        &[
            &["merge", "side"],
            &["merge", "--no-verify", "side"],
            &["merge", "ahead"],
            &["merge", "--squash", "side"],
            &["merge", "conf"],
        ],
    );
    let failing = |fx: Fixture| {
        hooks(fx).write_executable(
            ".git/hooks/pre-merge-commit",
            "#!/bin/sh\necho nope\nexit 1\n",
        )
    };
    cases(
        failing,
        &[&["merge", "side"], &["merge", "--no-verify", "side"]],
    );
    // `reference-transaction` runs for the branch update, its standard
    // output goes to standard error (t1800). Only the branch is shown:
    // git also reports `preparing` and the `AUTO_MERGE` updates.
    let transaction = |fx: Fixture| {
        fx.write_executable(
            ".git/hooks/reference-transaction",
            "#!/bin/sh\nwhile read o n r; do\n  case \"$1 $r\" in\n  \"prepared refs/heads/\"*|\"committed refs/heads/\"*) echo \"$1 $o $n $r\";;\n  esac\ndone\n",
        )
    };
    cases(
        transaction,
        &[&["merge", "side"], &["merge", "ahead"], &["merge", "conf"]],
    );
    let refusing = |fx: Fixture| {
        fx.write_executable(
            ".git/hooks/reference-transaction",
            "#!/bin/sh\ncat >/dev/null\ntest \"$1\" != prepared\n",
        )
    };
    cases(refusing, &[&["merge", "side"]]);
    let editor = |fx: Fixture| {
        fx.write_executable(
            ".git/ed.sh",
            "#!/bin/sh\ncat \"$1\" >&2\necho edited >> \"$1\"\n",
        )
        .write_executable(".git/empty.sh", "#!/bin/sh\n: > \"$1\"\n")
    };
    cases(
        editor,
        &[
            &["-c", "core.editor=.git/ed.sh", "merge", "-e", "side"],
            &[
                "-c",
                "core.editor=.git/ed.sh",
                "merge",
                "-e",
                "-m",
                "given",
                "side",
            ],
            &["-c", "core.editor=.git/empty.sh", "merge", "-e", "side"],
            &["-c", "core.editor=.git/ed.sh", "merge", "--no-edit", "side"],
        ],
    );
}

trait FixtureExt {
    fn git_output_ok(self, args: &[&str]) -> Fixture;
}

impl FixtureExt for Fixture {
    /// Runs a reference git command that may fail (a conflicted merge).
    fn git_output_ok(self, args: &[&str]) -> Fixture {
        let _ = self.git_output(args.iter().copied());
        self
    }
}

/// An index of more than 20,000 entries, which `merge` keeps from its
/// look for conflicts for the read of the fast-forward (only indexes this
/// large are kept): `side` changes, deletes and adds a file on top of
/// `main`.
fn large_fixture() -> Fixture {
    let mut fx = Fixture::new()
        .ferabido(env!("CARGO_BIN_EXE_ferabido"))
        .git(["init", "-q", "-b", "main"])
        // No automatic gc: it would pack the 20,000 loose objects in the
        // background while the fixture is copied.
        .git(["config", "gc.auto", "0"])
        .git(["config", "maintenance.auto", "false"]);
    for d in 0..100 {
        for f in 0..201 {
            fx = fx.write(format!("d{d:03}/f{f:03}"), format!("{d} {f}\n"));
        }
    }
    fx.git(["add", "."])
        .git(["commit", "-q", "-m", "init"])
        .git(["checkout", "-q", "-b", "side"])
        .tick()
        .write("d000/f000", "changed\n")
        .remove("d001/f001")
        .write("d099/new", "new\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "side1"])
        .git(["checkout", "-q", "main"])
        .tick()
}

#[test]
fn fast_forward_of_a_large_index() {
    let preps: [&dyn Fn(Fixture) -> Fixture; 3] = [
        &|fx| fx,
        // A local change the merge leaves alone.
        &|fx| fx.write("d050/f005", "local\n"),
        // A local change of a file the merge changes: refused.
        &|fx| fx.write("d000/f000", "local\n"),
    ];
    let mut failed = Vec::new();
    for prep in preps {
        let fx = prep(large_fixture());
        if fx.is_skipped() {
            return;
        }
        let mut fx = fx;
        let args = ["merge", "--ff-only", "side"];
        if let Err(m) = fx.compare(args).checks(Check::ALL).try_run() {
            failed.push(m.to_string());
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
}
