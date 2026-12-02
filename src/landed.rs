//! The `landed` category: branches whose work reached main through
//! another branch or a merged pull request, so neither ancestry, nor
//! patch-id, nor a no-op merge into main finds them. Typical case: agent
//! branches cherry-picked (and squashed together) onto a feature branch,
//! fixed on top, then squash-merged, possibly through a stacked PR.
//!
//! Every match is a proof about content, never a match by name or topic:
//! the tip is an ancestor of the holder, or merging the tip into the
//! holder changes nothing (`git merge-tree --write-tree`).

use crate::dbg_log;
use crate::git::{commit_time, short_oid, MergeTree};
use git2::{Oid, Repository};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Slack for clock skew when comparing commit and merge times.
const SLACK_SECS: i64 = 86_400;
/// Commits read from one pull request's history, newest first.
const MAX_PR_COMMITS: usize = 250;
/// Environment override for the `gh` executable.
const GH_ENV: &str = "GIT_CLEANUP_GH";

#[derive(Debug, Clone, Copy)]
pub struct LandedCfg {
    /// Ask GitHub (`gh`) for merged pull requests.
    pub github: bool,
    /// How many recent merged pull requests to read.
    pub github_limit: u32,
    /// Fetch pull-request heads missing locally.
    pub fetch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// The tip is the holder or one of its ancestors.
    Ancestor,
    /// Merging the tip into the holder's tip changes nothing.
    ContentHead,
    /// Merging the tip into a commit of a merged pull request changes
    /// nothing; the pull request edited the work afterward.
    ContentHistory,
}

impl Via {
    pub fn label(self) -> &'static str {
        match self {
            Via::Ancestor => "ancestor",
            Via::ContentHead => "content-head",
            Via::ContentHistory => "content-history",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Evidence {
    pub via: Via,
    /// Pull requests from the one holding the work to the one merged into
    /// main (stacked pull requests); empty for a local proof.
    pub chain: Vec<u64>,
    /// Local branch holding the work, for a local proof.
    pub branch: Option<String>,
    /// Commit holding the work.
    pub commit: Oid,
}

/// A local branch already proven to be in main (squashed or contained).
pub struct LocalProof {
    pub name: String,
    pub category: &'static str,
    pub tip: Oid,
}

pub struct Ctx<'r, 'a> {
    pub repo: &'r Repository,
    /// What main is compared against (remote main when it is fresher).
    pub base_oid: Oid,
    pub remote: &'a str,
    pub cfg: LandedCfg,
}

enum Source {
    Branch {
        name: String,
        category: &'static str,
    },
    Pr {
        chain: Vec<u64>,
    },
}

/// A set of commits known to have reached main.
struct Holder {
    head: Oid,
    head_tree: Oid,
    /// Commits of a pull request below its head, newest first, with their
    /// tree and commit time; empty for a local branch, whose earlier
    /// commits may exist nowhere else once it is deleted.
    history: Vec<(Oid, Oid, i64)>,
    /// Latest time the holder can have received the work.
    until: i64,
    source: Source,
}

/// What a tip changed since it left main: each path with its blob at the
/// tip and at the merge-base with main. A holder lacking these changes
/// cannot hold the tip, which skips most merge-tree calls.
struct TipFacts {
    tip: Oid,
    time: i64,
    paths: Vec<(PathBuf, Option<Oid>, Option<Oid>)>,
}

/// Judge `targets`; the result is index-aligned, None where unproven.
pub fn detect(
    ctx: &Ctx<'_, '_>,
    targets: &[Oid],
    local: &[LocalProof],
) -> Vec<Option<(Evidence, String)>> {
    let repo = ctx.repo;
    let mut merge = MergeTree::new();
    let facts: Vec<Option<TipFacts>> = targets
        .iter()
        .map(|&tip| tip_facts(repo, ctx.base_oid, tip))
        .collect();
    let mut found: Vec<Option<(Evidence, String)>> = vec![None; targets.len()];

    let local_holders: Vec<Holder> = local
        .iter()
        .filter_map(|p| {
            let tree = repo.find_commit(p.tip).ok()?.tree_id();
            Some(Holder {
                head: p.tip,
                head_tree: tree,
                history: Vec::new(),
                until: i64::MAX,
                source: Source::Branch {
                    name: p.name.clone(),
                    category: p.category,
                },
            })
        })
        .collect();
    judge_all(repo, &facts, &local_holders, &mut merge, &mut found);

    let remaining: Vec<&TipFacts> = facts
        .iter()
        .zip(&found)
        .filter(|(_, f)| f.is_none())
        .filter_map(|(t, _)| t.as_ref())
        .collect();
    if !ctx.cfg.github || remaining.is_empty() {
        return found;
    }
    let oldest = remaining.iter().map(|t| t.time).min().unwrap_or(i64::MAX);
    let t = std::time::Instant::now();
    match github_holders(ctx, oldest) {
        Ok(holders) => {
            dbg_log!(
                "landed: {} PR holder(s) ready in {:?}",
                holders.len(),
                t.elapsed()
            );
            judge_all(repo, &facts, &holders, &mut merge, &mut found);
        }
        Err(e) => dbg_log!("landed: github unavailable ({e})"),
    }
    dbg_log!("landed: {} merge-tree run(s)", merge.calls);
    found
}

/// The strongest proof for each open target: ancestry of a holder first,
/// then a no-op merge into a holder's tip, then into a commit of a pull
/// request's history. Each merge round runs as one batch.
fn judge_all(
    repo: &Repository,
    facts: &[Option<TipFacts>],
    holders: &[Holder],
    merge: &mut MergeTree,
    found: &mut [Option<(Evidence, String)>],
) {
    if holders.is_empty() {
        return;
    }
    for (slot, t) in found.iter_mut().zip(facts) {
        let (None, Some(t)) = (&slot, t) else {
            continue;
        };
        let ancestor = live(holders, t).find(|&h| {
            let head = holders[h].head;
            head == t.tip || repo.graph_descendant_of(head, t.tip).unwrap_or(false)
        });
        if let Some(h) = ancestor {
            *slot = Some(proof(Via::Ancestor, &holders[h], holders[h].head, t.tip));
        }
    }
    for via in [Via::ContentHead, Via::ContentHistory] {
        // (target, holder, commit, tree), in order of preference per target.
        let mut pairs: Vec<(usize, usize, Oid, Oid)> = Vec::new();
        for (i, (slot, t)) in found.iter().zip(facts).enumerate() {
            let (None, Some(t)) = (slot, t) else { continue };
            for h in live(holders, t) {
                let holder = &holders[h];
                let head = [(holder.head, holder.head_tree, i64::MAX)];
                let commits: &[(Oid, Oid, i64)] = match via {
                    Via::ContentHead => &head,
                    _ => &holder.history,
                };
                for &(commit, tree, time) in commits {
                    if time < t.time - SLACK_SECS {
                        break;
                    }
                    if could_hold(repo, commit, tree, t) {
                        pairs.push((i, h, commit, tree));
                    }
                }
            }
        }
        let merges: Vec<(Oid, Oid, Oid)> = pairs
            .iter()
            .filter_map(|&(i, _, commit, tree)| Some((commit, tree, facts[i].as_ref()?.tip)))
            .collect();
        dbg_log!("landed: {} {} merge(s) to try", merges.len(), via.label());
        for (&(i, h, commit, _), noop) in pairs.iter().zip(merge.noop_many(&merges)) {
            if found[i].is_some() || noop != Some(true) {
                continue;
            }
            if let Some(t) = &facts[i] {
                found[i] = Some(proof(via, &holders[h], commit, t.tip));
            }
        }
    }
}

/// Holders that may hold `t`: one that stopped taking work before the tip
/// existed cannot.
fn live<'a>(holders: &'a [Holder], t: &'a TipFacts) -> impl Iterator<Item = usize> + 'a {
    (0..holders.len()).filter(move |&h| holders[h].until >= t.time - SLACK_SECS)
}

fn proof(via: Via, holder: &Holder, commit: Oid, tip: Oid) -> (Evidence, String) {
    let detail = describe(via, holder, commit);
    dbg_log!("landed: {} {detail}", short_oid(tip));
    let (chain, branch) = match &holder.source {
        Source::Branch { name, .. } => (Vec::new(), Some(name.clone())),
        Source::Pr { chain } => (chain.clone(), None),
    };
    (
        Evidence {
            via,
            chain,
            branch,
            commit,
        },
        detail,
    )
}

fn tip_facts(repo: &Repository, base_oid: Oid, tip: Oid) -> Option<TipFacts> {
    let mb = repo.merge_base(base_oid, tip).ok()?;
    if mb == tip {
        return None;
    }
    let from = repo.find_commit(mb).ok()?.tree().ok()?;
    let to = repo.find_commit(tip).ok()?.tree().ok()?;
    let diff = repo.diff_tree_to_tree(Some(&from), Some(&to), None).ok()?;
    let blob = |id: Oid| (!id.is_zero()).then_some(id);
    let paths: Vec<_> = diff
        .deltas()
        .filter_map(|d| {
            let path = d.new_file().path().or_else(|| d.old_file().path())?;
            Some((
                path.to_path_buf(),
                blob(d.new_file().id()),
                blob(d.old_file().id()),
            ))
        })
        .collect();
    if paths.is_empty() {
        return None;
    }
    Some(TipFacts {
        tip,
        time: commit_time(repo, tip),
        paths,
    })
}

/// Necessary for a no-op merge of the tip into `commit`: no path where
/// the tip differs from their merge-base while `commit` still has the
/// merge-base's version (the merge would bring the tip's version in).
/// Checking only the paths the tip changed since main keeps it cheap and
/// still necessary.
///
/// Before that, a cheaper test on trees alone: `commit` differs from
/// main's version on at least one of those paths. A commit holding none
/// of the tip's changes fails it; it can only pass the exact test when it
/// reverted everything the tip's base had added, so skipping it loses
/// nothing in practice and never adds a match.
fn could_hold(repo: &Repository, commit: Oid, tree: Oid, t: &TipFacts) -> bool {
    let Ok(tree) = repo.find_tree(tree) else {
        return false;
    };
    let blob = |tree: &git2::Tree<'_>, path: &PathBuf| tree.get_path(path).ok().map(|e| e.id());
    if t.paths
        .iter()
        .all(|(path, _, at_main)| blob(&tree, path) == *at_main)
    {
        return false;
    }
    let Ok(mb) = repo.merge_base(commit, t.tip) else {
        return false;
    };
    let Ok(base) = repo.find_commit(mb).and_then(|c| c.tree()) else {
        return false;
    };
    t.paths.iter().all(|(path, at_tip, _)| {
        let at_base = blob(&base, path);
        *at_tip == at_base || blob(&tree, path) != at_base
    })
}

fn describe(via: Via, holder: &Holder, commit: Oid) -> String {
    match &holder.source {
        Source::Branch { name, category } => match via {
            Via::Ancestor => format!("part of {name} ({category})"),
            _ => format!("every change in {name} ({category})"),
        },
        Source::Pr { chain } => {
            let pr = chain.first().copied().unwrap_or_default();
            let via_text = if chain.len() > 1 {
                let rest: Vec<String> = chain[1..].iter().map(|n| format!("#{n}")).collect();
                format!(", landed via {}", rest.join(" → "))
            } else {
                String::new()
            };
            match via {
                Via::Ancestor => format!("in merged PR #{pr}{via_text}"),
                Via::ContentHead => format!("every change in merged PR #{pr}{via_text}"),
                Via::ContentHistory => format!(
                    "every change in merged PR #{pr} at {}, edited later in the PR{via_text}",
                    short_oid(commit)
                ),
            }
        }
    }
}

struct PullRequest {
    number: u64,
    head: Oid,
    merge_commit: Option<Oid>,
    merged_at: Option<i64>,
}

/// Merged pull requests that reached main, as holders. `oldest` is the
/// commit time of the oldest tip still to judge: a pull request merged
/// before it cannot hold its work.
fn github_holders(ctx: &Ctx<'_, '_>, oldest: i64) -> Result<Vec<Holder>, String> {
    let repo = ctx.repo;
    let url = repo
        .find_remote(ctx.remote)
        .ok()
        .and_then(|r| r.url().map(str::to_string))
        .ok_or_else(|| format!("remote {} has no URL", ctx.remote))?;
    let slug = github_repo(&url).ok_or_else(|| format!("{url} is not a GitHub URL"))?;
    let t = std::time::Instant::now();
    let prs: Vec<PullRequest> = merged_prs(&slug, ctx.cfg.github_limit)?
        .into_iter()
        .filter(|p| p.merged_at.is_none_or(|t| t >= oldest - SLACK_SECS))
        .collect();
    dbg_log!(
        "landed: {} merged PR(s) of {slug} recent enough ({:?})",
        prs.len(),
        t.elapsed()
    );

    let missing: Vec<u64> = prs
        .iter()
        .filter(|p| repo.find_commit(p.head).is_err())
        .map(|p| p.number)
        .collect();
    if !missing.is_empty() {
        if ctx.cfg.fetch {
            if let Err(e) = fetch_pr_heads(ctx.remote, &missing) {
                dbg_log!("landed: fetching PR heads failed ({e})");
            }
        } else {
            dbg_log!("landed: {} PR head(s) not local, no fetch", missing.len());
        }
    }

    let chains = landed_chains(repo, ctx.base_oid, &prs);
    let mut holders = Vec::new();
    for pr in &prs {
        let Some(chain) = chains.get(&pr.number) else {
            dbg_log!("landed: PR #{} did not reach main", pr.number);
            continue;
        };
        let Ok(head) = repo.find_commit(pr.head) else {
            continue;
        };
        let history = pr_history(repo, pr, ctx.base_oid).unwrap_or_default();
        holders.push(Holder {
            head: pr.head,
            head_tree: head.tree_id(),
            history,
            until: pr.merged_at.unwrap_or(i64::MAX),
            source: Source::Pr {
                chain: chain.clone(),
            },
        });
    }
    // The most direct proof first: a pull request merged into main before
    // one stacked on another.
    holders.sort_by_key(|h| match &h.source {
        Source::Pr { chain } => chain.len(),
        Source::Branch { .. } => 0,
    });
    Ok(holders)
}

/// Pull requests that reached main, each with its chain: merged straight
/// into main (the merge commit is in main), or into a branch whose own
/// pull request then reached main (the merge commit is in that pull
/// request's head). Each link is checked by ancestry, not by branch name.
fn landed_chains(repo: &Repository, base_oid: Oid, prs: &[PullRequest]) -> HashMap<u64, Vec<u64>> {
    let reaches =
        |from: Oid, to: Oid| from == to || repo.graph_descendant_of(from, to).unwrap_or(false);
    let mut chains: HashMap<u64, Vec<u64>> = HashMap::new();
    loop {
        let mut changed = false;
        for pr in prs {
            if chains.contains_key(&pr.number) {
                continue;
            }
            let Some(mc) = pr.merge_commit else { continue };
            if repo.find_commit(mc).is_err() {
                continue;
            }
            let chain = if reaches(base_oid, mc) {
                Some(vec![pr.number])
            } else {
                prs.iter().find_map(|q| {
                    let tail = chains.get(&q.number)?;
                    reaches(q.head, mc).then(|| {
                        let mut c = vec![pr.number];
                        c.extend(tail);
                        c
                    })
                })
            };
            if let Some(c) = chain {
                chains.insert(pr.number, c);
                changed = true;
            }
        }
        if !changed {
            return chains;
        }
    }
}

/// Commits of the pull request below its head: reachable from the head
/// but not from the branch it merged into, nor from main.
fn pr_history(repo: &Repository, pr: &PullRequest, base_oid: Oid) -> Option<Vec<(Oid, Oid, i64)>> {
    let mut walk = repo.revwalk().ok()?;
    walk.set_sorting(git2::Sort::TIME).ok()?;
    walk.push(pr.head).ok()?;
    walk.hide(base_oid).ok()?;
    if let Some(parent) = pr
        .merge_commit
        .and_then(|mc| repo.find_commit(mc).ok())
        .and_then(|c| c.parent_id(0).ok())
    {
        walk.hide(parent).ok()?;
    }
    Some(
        walk.filter_map(Result::ok)
            .filter(|&oid| oid != pr.head)
            .take(MAX_PR_COMMITS)
            .filter_map(|oid| {
                let c = repo.find_commit(oid).ok()?;
                Some((oid, c.tree_id(), c.time().seconds()))
            })
            .collect(),
    )
}

fn merged_prs(slug: &str, limit: u32) -> Result<Vec<PullRequest>, String> {
    let gh = std::env::var_os(GH_ENV).unwrap_or_else(|| OsString::from("gh"));
    let out = Command::new(&gh)
        .args(["pr", "list", "--repo", slug, "--state", "merged", "--limit"])
        .arg(limit.max(1).to_string())
        .args(["--json", "number,headRefOid,mergeCommit,mergedAt"])
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {}: {e}", gh.to_string_lossy()))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        return Err(msg.lines().next().unwrap_or("gh failed").trim().to_string());
    }
    parse_prs(&out.stdout)
}

fn parse_prs(json: &[u8]) -> Result<Vec<PullRequest>, String> {
    let value: serde_json::Value =
        serde_json::from_slice(json).map_err(|e| format!("unreadable gh output: {e}"))?;
    let items = value.as_array().ok_or("gh output is not a list")?;
    Ok(items
        .iter()
        .filter_map(|pr| {
            Some(PullRequest {
                number: pr["number"].as_u64()?,
                head: Oid::from_str(pr["headRefOid"].as_str()?).ok()?,
                merge_commit: pr["mergeCommit"]["oid"]
                    .as_str()
                    .and_then(|s| Oid::from_str(s).ok()),
                merged_at: pr["mergedAt"].as_str().and_then(parse_rfc3339),
            })
        })
        .collect())
}

/// One fetch for every missing head; GitHub keeps `refs/pull/<n>/head`
/// after the branch is deleted. Only objects are written, no refs.
fn fetch_pr_heads(remote: &str, numbers: &[u64]) -> Result<(), String> {
    let out = Command::new("git")
        .args(["fetch", "--quiet", "--no-write-fetch-head", remote])
        .args(numbers.iter().map(|n| format!("refs/pull/{n}/head")))
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        dbg_log!("landed: fetched {} PR head(s)", numbers.len());
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// `[HOST/]OWNER/REPO` for gh from a remote URL (https, ssh, scp-like).
pub fn github_repo(url: &str) -> Option<String> {
    let (authority, path) = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?,
        None => {
            let (host, path) = url.split_once(':')?;
            if host.contains('/') {
                return None; // a local path
            }
            (host, path)
        }
    };
    let host = authority.rsplit('@').next()?;
    let host = host.split(':').next()?;
    if host.is_empty() {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    if owner.is_empty() || name.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(if host == "github.com" {
        format!("{owner}/{name}")
    } else {
        format!("{host}/{owner}/{name}")
    })
}

/// Seconds since the epoch for `YYYY-MM-DDTHH:MM:SS[.frac]Z` (what the
/// GitHub API returns); offsets other than Z are not expected.
fn parse_rfc3339(s: &str) -> Option<i64> {
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3_600 + mm * 60 + ss)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_repo_from_urls() {
        let cases = [
            ("https://github.com/acme/demo.git", Some("acme/demo")),
            ("https://github.com/acme/demo", Some("acme/demo")),
            (
                "https://user:token@github.com/acme/demo.git",
                Some("acme/demo"),
            ),
            ("git@github.com:acme/demo.git", Some("acme/demo")),
            ("ssh://git@github.com:22/acme/demo.git", Some("acme/demo")),
            (
                "https://ghe.example.com/acme/demo.git",
                Some("ghe.example.com/acme/demo"),
            ),
            ("/srv/git/demo.git", None),
            ("file:///srv/git/demo.git", None),
            ("https://gitlab.com/group/sub/demo.git", None),
        ];
        for (url, want) in cases {
            assert_eq!(github_repo(url).as_deref(), want, "{url}");
        }
    }

    #[test]
    fn rfc3339_to_epoch() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-12-02T09:05:08Z"), Some(1_796_202_308));
        assert_eq!(parse_rfc3339("2000-02-29T12:00:00.5Z"), Some(951_825_600));
        assert_eq!(parse_rfc3339("garbage"), None);
    }

    #[test]
    fn prs_from_gh_json() {
        let json = br#"[
            {"number": 2, "headRefOid": "1111111111111111111111111111111111111111",
             "mergeCommit": {"oid": "2222222222222222222222222222222222222222"},
             "mergedAt": "2026-12-02T09:05:08Z"},
            {"number": 3, "headRefOid": "3333333333333333333333333333333333333333",
             "mergeCommit": null, "mergedAt": null},
            {"number": "bad"}
        ]"#;
        let prs = parse_prs(json).expect("parses");
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].number, 2);
        assert!(prs[0].merge_commit.is_some());
        assert_eq!(prs[0].merged_at, Some(1_796_202_308));
        assert!(prs[1].merge_commit.is_none());
    }
}
