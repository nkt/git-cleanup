mod common;

use common::{category, Repo};

/// The patch-id scan of main starts below every branch's merge-base,
/// including when commit times tie, as they do within one second (branches
/// are scanned by name, so the later fork comes first here).
#[test]
fn squash_scan_covers_every_merge_base() {
    let r = Repo::new("squash-scan");

    r.new_branch("feat/b-early", "main");
    r.commit_file("a.txt", "a\n", "add a");
    r.checkout("main");
    r.squash_merge("feat/b-early", "squash a");
    r.commit_file("b.txt", "b\n", "add b");

    // Forks after the squash, so its merge-base is newer than early's.
    r.new_branch("feat/a-late", "main");
    r.commit_file("l.txt", "l\n", "late work");
    r.checkout("main");

    let scan = r.scan(&[]);
    assert_eq!(category(&scan, "feat/b-early").as_deref(), Some("squashed"));
    assert_eq!(category(&scan, "feat/a-late"), None);
}
