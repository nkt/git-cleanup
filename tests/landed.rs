mod common;

use common::{candidate, category, Repo};
use serde_json::Value;

/// A merged pull request as `gh pr list --json` prints it.
fn pr(number: u64, head: &str, merge_commit: &str, merged_at: &str) -> String {
    format!(
        r#"{{"number": {number}, "headRefOid": "{head}", "mergeCommit": {{"oid": "{merge_commit}"}}, "mergedAt": "{merged_at}"}}"#
    )
}

const RECENTLY: &str = "2099-01-01T00:00:00Z";

fn evidence<'a>(scan: &'a Value, branch: &str) -> &'a Value {
    &candidate(scan, branch).expect("listed")["evidence"]
}

/// An older tip of a branch that was squash-merged: its own diff matches
/// nothing in main and main has since edited the same line.
#[test]
fn older_tip_of_a_squashed_branch_is_landed() {
    let r = Repo::new("local-ancestor");
    r.new_branch("feat/a", "main");
    let old = r.commit_file("f.txt", "one\n", "first take");
    r.commit_file("f.txt", "two\n", "second take");
    r.git(&["branch", "feat/a-old", &old]);
    r.checkout("main");
    r.squash_merge("feat/a", "feat a");

    let scan = r.scan(&[]);
    assert_eq!(category(&scan, "feat/a").as_deref(), Some("squashed"));
    assert_eq!(category(&scan, "feat/a-old").as_deref(), Some("landed"));
    let e = evidence(&scan, "feat/a-old");
    assert_eq!(e["via"], "ancestor");
    assert_eq!(e["branch"], "feat/a");
    assert_eq!(e["pr"], Value::Null);

    let off = r.scan(&["--no-landed"]);
    assert_eq!(category(&off, "feat/a-old"), None);
}

/// An agent branch cherry-picked onto a feature branch that was then
/// squash-merged; main edited the agent's file afterward.
#[test]
fn cherry_picked_into_a_squashed_branch_is_landed() {
    let r = Repo::new("local-content");
    r.new_branch("agent", "main");
    let pick = r.commit_file("g.txt", "g\n", "agent work");

    r.new_branch("feat/f", "main");
    r.git(&["cherry-pick", "-x", &pick]);
    r.commit_file("h.txt", "h\n", "more on the feature");
    r.checkout("main");
    r.squash_merge("feat/f", "feature f");
    r.commit_file("g.txt", "g, edited on main\n", "edit g");

    let scan = r.scan(&[]);
    assert_eq!(category(&scan, "feat/f").as_deref(), Some("squashed"));
    assert_eq!(category(&scan, "agent").as_deref(), Some("landed"));
    let e = evidence(&scan, "agent");
    assert_eq!(e["via"], "content-head");
    assert_eq!(e["branch"], "feat/f");
}

/// Two stacked pull requests: #2 (feat/top) squash-merged into #1's
/// branch (feat/base), #1 fixed on top and squash-merged into main, main
/// edited both files later. Neither local branch matches main by itself.
struct Stacked {
    repo: Repo,
    gh_json: String,
}

fn stacked() -> Stacked {
    let r = Repo::new("stacked");
    r.new_branch("feat/base", "main");
    let p1 = r.commit_file("a.txt", "a1\n", "base work");
    r.new_branch("feat/top", "feat/base");
    let p2 = r.commit_file("b.txt", "b1\n", "top work");

    // What GitHub did, on branches that are gone afterward.
    r.new_branch("gh-base", &p1);
    let s2 = r.squash_merge("feat/top", "top (#2)");
    let s3 = r.commit_file("a.txt", "a2\n", "fix on base");
    r.checkout("main");
    let s1 = r.squash_merge("gh-base", "base (#1)");
    r.git(&["branch", "-D", "gh-base"]);
    r.commit_file("b.txt", "b2\n", "edit b on main");

    let gh_json = format!(
        "[{}, {}]",
        pr(2, &p2, &s2, RECENTLY),
        pr(1, &s3, &s1, RECENTLY)
    );
    Stacked { repo: r, gh_json }
}

#[test]
fn stacked_pull_requests_are_followed_to_main() {
    let s = stacked();
    let r = &s.repo;
    let gh = r.fake_gh(&s.gh_json);

    let without = r.scan(&[]);
    assert_eq!(category(&without, "feat/top"), None);
    assert_eq!(category(&without, "feat/base"), None);

    let scan = r.scan_with(&[], &gh);
    assert_eq!(category(&scan, "feat/top").as_deref(), Some("landed"));
    let e = evidence(&scan, "feat/top");
    assert_eq!(e["via"], "ancestor");
    assert_eq!(e["pr"], 2);
    assert_eq!(e["chain"], serde_json::json!([2, 1]));

    // Behind its pull request's head, which reached main directly.
    assert_eq!(category(&scan, "feat/base").as_deref(), Some("landed"));
    assert_eq!(
        evidence(&scan, "feat/base")["chain"],
        serde_json::json!([1])
    );

    let off = r.scan_with(&["--no-github"], &gh);
    assert_eq!(category(&off, "feat/top"), None);
}

/// A pull request merged into a branch that never reached main proves
/// nothing.
#[test]
fn pull_request_into_an_unlanded_branch_is_not_landed() {
    let s = stacked();
    let r = &s.repo;
    let top = r.rev("feat/top");
    let base = r.rev("feat/base");
    // #2 merged into feat/base at its old tip; #1 is not merged at all.
    let gh = r.fake_gh(&format!("[{}]", pr(2, &top, &base, RECENTLY)));
    let scan = r.scan_with(&[], &gh);
    assert_eq!(category(&scan, "feat/top"), None);
    assert_eq!(category(&scan, "feat/base"), None);
}

/// Agent work cherry-picked into a pull request that then edited it, as
/// a head session does; plus branches that must stay.
struct History {
    repo: Repo,
    pick: String,
    head: String,
    squash: String,
}

fn history() -> History {
    let r = Repo::new("history");
    r.new_branch("agent", "main");
    let agent = r.commit_file("g.txt", "line one\nline two\n", "agent: add g");

    // A different wording of the same change: must not count.
    r.new_branch("agent-other", "main");
    r.commit_file("g.txt", "line one\nline 2\n", "other agent: add g");

    // Work that went nowhere.
    r.new_branch("wip", "main");
    r.commit_file("w.txt", "w\n", "unrelated");

    r.new_branch("gh-pr", "main");
    r.git(&["cherry-pick", "-x", &agent]);
    let pick = r.rev("HEAD");
    let head = r.commit_file("g.txt", "line one\nline two, reviewed\n", "review fix");
    r.checkout("main");
    let squash = r.squash_merge("gh-pr", "feature (#3)");
    r.git(&["branch", "-D", "gh-pr"]);
    History {
        repo: r,
        pick,
        head,
        squash,
    }
}

#[test]
fn cherry_picked_then_edited_in_a_merged_pr_is_landed() {
    let h = history();
    let r = &h.repo;
    let gh = r.fake_gh(&format!("[{}]", pr(3, &h.head, &h.squash, RECENTLY)));

    let scan = r.scan_with(&[], &gh);
    assert_eq!(category(&scan, "agent").as_deref(), Some("landed"));
    let e = evidence(&scan, "agent");
    assert_eq!(e["via"], "content-history");
    assert_eq!(e["pr"], 3);
    assert_eq!(e["commit"], h.pick.as_str());
    let detail = candidate(&scan, "agent").expect("listed")["detail"]
        .as_str()
        .unwrap_or_default();
    assert!(detail.contains("edited later in the PR"), "{detail}");

    assert_eq!(category(&scan, "agent-other"), None);
    assert_eq!(category(&scan, "wip"), None);
}

#[test]
fn github_unavailable_or_stale_proves_nothing() {
    let h = history();
    let r = &h.repo;

    // No gh at all.
    assert_eq!(category(&r.scan(&[]), "agent"), None);

    // gh fails (not authenticated, offline): the scan still succeeds.
    let failing = r.fake_gh("not json");
    assert_eq!(category(&r.scan_with(&[], &failing), "agent"), None);

    // Merged before the agent's commit existed: cannot hold it.
    let stale = r.fake_gh(&format!(
        "[{}]",
        pr(3, &h.head, &h.squash, "2000-01-01T00:00:00Z")
    ));
    assert_eq!(category(&r.scan_with(&[], &stale), "agent"), None);
}

/// An agent branched off the feature branch, not main, and the feature
/// later dropped a file it had added before the agent started. The agent
/// still holds that file, so judging against main's merge-base would say
/// the feature lacks the agent's work.
#[test]
fn agent_forked_from_a_feature_that_dropped_a_file_is_landed() {
    let r = Repo::new("forked-agent");
    r.new_branch("feat/f", "main");
    r.write("a.txt", "dropped later\n");
    r.write("c.txt", "kept\n");
    r.commit_all("feature start");
    r.new_branch("agent", "feat/f");
    let work = r.commit_file("g.txt", "g\n", "agent work");
    r.checkout("feat/f");
    r.git(&["cherry-pick", "-x", &work]);
    r.git(&["rm", "-q", "a.txt"]);
    r.commit_all("drop a");
    r.checkout("main");
    r.squash_merge("feat/f", "feature f");
    r.commit_file("g.txt", "g, edited on main\n", "edit g");

    let scan = r.scan(&[]);
    assert_eq!(category(&scan, "feat/f").as_deref(), Some("squashed"));
    assert_eq!(category(&scan, "agent").as_deref(), Some("landed"));
    assert_eq!(evidence(&scan, "agent")["via"], "content-head");
}
