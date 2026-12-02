mod common;

use common::{category, Repo};

/// A gone upstream is the weakest signal: a gone branch whose work is
/// proven to be in main is listed under that proof.
#[test]
fn gone_does_not_hide_stronger_categories() {
    let r = Repo::new("gone");

    r.new_branch("feat/squashed", "main");
    r.commit_file("a.txt", "a\n", "add a");
    r.checkout("main");
    r.squash_merge("feat/squashed", "squash a");

    // Landed inside a larger squash, so patch-id cannot match it.
    r.new_branch("feat/contained", "main");
    r.commit_file("c.txt", "c\n", "add c");
    r.checkout("main");
    r.write("c.txt", "c\n");
    r.write("d.txt", "d\n");
    r.commit_all("add c and d");

    r.new_branch("feat/wip", "main");
    r.commit_file("w.txt", "w\n", "work in progress");
    r.checkout("main");

    for b in ["feat/squashed", "feat/contained", "feat/wip"] {
        r.set_gone_upstream(b);
    }

    let scan = r.scan(&[]);
    assert_eq!(category(&scan, "feat/squashed").as_deref(), Some("squashed"));
    assert_eq!(category(&scan, "feat/contained").as_deref(), Some("contained"));
    assert_eq!(category(&scan, "feat/wip").as_deref(), Some("gone"));
}

#[test]
fn gone_still_listed_with_its_unmerged_commits() {
    let r = Repo::new("gone-ahead");
    r.new_branch("feat/wip", "main");
    r.commit_file("w.txt", "w\n", "one");
    r.commit_file("w.txt", "w2\n", "two");
    r.checkout("main");
    r.set_gone_upstream("feat/wip");

    let scan = r.scan(&[]);
    let c = common::candidate(&scan, "feat/wip").expect("listed");
    assert_eq!(c["category"], "gone");
    assert_eq!(c["ahead"], 2);
    assert_eq!(c["upstream"], "gone");
}
