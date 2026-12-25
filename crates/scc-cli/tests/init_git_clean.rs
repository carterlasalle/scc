//! `scc init`/`scc index` must not dirty the working tree. The `.scc/`
//! ignore rules go to the untracked `<git-dir>/info/exclude`, so a clean
//! checkout stays clean and the recorded revision is a bare `<sha>` rather
//! than `<sha>-dirty` (carterlasalle/scc#33).

mod common;

use common::run_ok;
use std::process::Command;

// trace:exempt reason=internal-detail  # git driver for the regression
fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "`git {}` failed:\n{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

// trace:exempt reason=internal-detail  # fixture factory
fn committed_checkout(root: &std::path::Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "SCC Test"][..],
        &["config", "commit.gpgsign", "false"][..],
        &["add", "-A"][..],
        &["commit", "-qm", "i"][..],
    ] {
        git(root, args);
    }
}

#[test]
// trace:exempt reason=integration-test
fn init_and_index_leave_the_first_revision_clean() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    std::fs::write(root.join(".gitignore"), "__pycache__/\n").unwrap();
    committed_checkout(root);
    let ignore_before = std::fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(git(root, &["status", "--short"]).is_empty(), "fixture starts clean");

    run_ok(root, &["init"]);
    run_ok(root, &["index", "--quiet"]);

    let status = git(root, &["status", "--short"]);
    assert!(status.is_empty(), "working tree dirty after init+index:\n{status}");
    assert_eq!(
        ignore_before,
        std::fs::read_to_string(root.join(".gitignore")).unwrap(),
        "the tracked .gitignore must not be rewritten"
    );
    let status_out = run_ok(root, &["status"]);
    assert!(!status_out.contains("-dirty"), "revision stamped dirty:\n{status_out}");
    // The exclusion still reaches git: the cache is on disk but ignored
    // (check-ignore exits 0 only for an ignored path).
    assert!(root.join(".scc/scc.db").exists(), "index wrote its cache");
    git(root, &["check-ignore", ".scc/scc.db"]);
}

#[test]
// trace:exempt reason=integration-test
fn init_does_not_create_a_gitignore_in_a_checkout_that_lacks_one() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    committed_checkout(root);

    run_ok(root, &["init"]);

    assert!(!root.join(".gitignore").exists(), "init created a tracked file");
    assert!(git(root, &["status", "--short"]).is_empty(), "init dirtied the tree");
}
