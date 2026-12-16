// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared Gerrit and Git test fixtures for the `revert` module tests.

use anyhow::{Result, anyhow};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{
    DEFAULT_DEPENDS_ON_SCAN_DEPTH, DEFAULT_MAX_DISCOVERED_CLS, RevertOptions, RevertPlan,
    RevertPlanner, STATUS_MERGED, current_commit_message,
};
use crate::gerrit::{
    ChangeDetail, CommitDetail, GerritFetcher, ParentDetail, RelatedChangeAndCommitInfo,
    RelatedCommitInfo, RevisionDetail,
};
use crate::git::GitRepo;
use crate::git::test_util::{commit_files, init_repo};
use crate::graph::{DependsOnKey, PlannedRevert};
use crate::jiri::JiriProjectMap;
use crate::message::ParsedCommitMessage;

pub(super) const FUCHSIA_HOST: &str = "fuchsia-review.googlesource.com";
pub(super) const INTERNAL_HOST: &str = "turquoise-internal-review.googlesource.com";
pub(super) const TARGET_URL: &str = "https://fuchsia-review.googlesource.com/c/fuchsia/+/123456";

/// Initializes a repository with an initial commit, so that later commits can be reverted.
pub(super) fn init_checkout(path: &Path) -> GitRepo {
    let repo = init_repo(path);
    commit_files(&repo, &[("README.md", "readme\n")], "Initial commit");
    repo
}

/// Recorded (host, change ref, message, topic) of a `revert_single` or `revert_submission`
/// call.
pub(super) type RevertCall = (String, String, String, String);
/// Recorded (host, change ref, reviewers, labels) of a `post_review` call.
pub(super) type ReviewCall = (String, String, Vec<String>, HashMap<String, i32>);

/// Scripted outcome of one `fetch_change_detail` call on a created revert.
#[derive(Debug, Clone, Copy)]
pub(super) enum Poll {
    Error,
    Status(&'static str),
}

/// Kind of a mutating Gerrit call, ordered by the step of a wave it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Call {
    Create,
    SetCommitMessage,
    PostReview,
}

#[derive(Debug, Default)]
pub(super) struct MockFetcher {
    /// (host, number or Change-Id) -> change.
    pub(super) changes: HashMap<(String, String), ChangeDetail>,
    pub(super) submitted_together: HashMap<(String, String), Vec<ChangeDetail>>,
    pub(super) related_changes: HashMap<(String, String), Vec<RelatedChangeAndCommitInfo>>,
    /// host -> searchable merged changes.
    pub(super) searchable: HashMap<String, Vec<ChangeDetail>>,
    pub(super) failing_query_hosts: HashSet<String>,
    /// Queries that fail on every host.
    pub(super) failing_queries: HashSet<String>,
    /// Queries that fail once (and are then removed) to simulate transient errors.
    pub(super) failing_queries_once: Mutex<HashSet<String>>,
    /// `(host, change_id)` pairs for which `revert_single` returns an error.
    pub(super) failing_reverts: HashSet<(String, String)>,
    pub(super) fail_set_commit_message: bool,
    pub(super) empty_revert_submission: bool,
    /// Hook triggered once when `query_changes` receives a matching query: updates `(ref, sha)`
    /// in the given repository to simulate a concurrent landing mid-plan.
    pub(super) land_on_query: Mutex<HashMap<String, (GitRepo, String, String)>>,
    pub(super) submitted_together_calls: Mutex<Vec<(String, String)>>,
    pub(super) revert_single_calls: Mutex<Vec<RevertCall>>,
    pub(super) revert_submission_calls: Mutex<Vec<RevertCall>>,
    pub(super) set_commit_message_calls: Mutex<Vec<(String, String, String)>>,
    pub(super) post_review_calls: Mutex<Vec<ReviewCall>>,
    pub(super) call_log: Mutex<Vec<Call>>,
    /// (host, number) -> created revert.
    pub(super) created: Mutex<HashMap<(String, String), ChangeDetail>>,
    /// Scripted outcomes for polls of created reverts; empty means `MERGED`.
    pub(super) polls: Mutex<VecDeque<Poll>>,
}

impl MockFetcher {
    pub(super) fn add_change(&mut self, host: &str, detail: ChangeDetail) {
        self.changes.insert((host.into(), detail.number.to_string()), detail.clone());
        self.changes.insert((host.into(), detail.change_id.clone()), detail);
    }

    /// Returns the changes on `host` with Change-Id `change_id`, highest change number first.
    fn changes_by_change_id(&self, host: &str, change_id: &str) -> Vec<ChangeDetail> {
        let mut found: Vec<ChangeDetail> = self
            .changes
            .iter()
            .filter(|((h, key), c)| {
                h == host && *key == c.number.to_string() && c.change_id == change_id
            })
            .map(|(_, c)| c.clone())
            .collect();
        found.sort_by_key(|c| std::cmp::Reverse(c.number));
        found
    }

    fn create_revert(&self, host: &str, original: &ChangeDetail) -> ChangeDetail {
        let mut created = self.created.lock().unwrap();
        let number = 90000 + created.len() as u64;
        let rev = ChangeDetail {
            id: format!("{}~main~Irevert{number}", original.project),
            project: original.project.clone(),
            branch: original.branch.clone(),
            change_id: format!("Irevert{number}"),
            number,
            subject: format!("Revert \"{}\"", original.subject),
            status: "NEW".into(),
            current_revision: None,
            revisions: HashMap::new(),
            submitted: None,
            topic: None,
            submission_id: None,
            revert_of: Some(original.number),
        };
        created.insert((host.into(), number.to_string()), rev.clone());
        rev
    }
}

impl GerritFetcher for MockFetcher {
    fn fetch_change_detail(&self, host: &str, change_id: &str) -> Result<ChangeDetail> {
        if let Some(c) = self.created.lock().unwrap().get(&(host.into(), change_id.into())) {
            let mut c = c.clone();
            match self.polls.lock().unwrap().pop_front() {
                Some(Poll::Error) => return Err(anyhow!("transient network error")),
                Some(Poll::Status(status)) => c.status = status.into(),
                None => c.status = STATUS_MERGED.into(),
            }
            return Ok(c);
        }
        if self.changes_by_change_id(host, change_id).len() > 1 {
            return Err(anyhow!("HTTP 404: Multiple changes found for {change_id} on {host}"));
        }
        self.changes
            .get(&(host.into(), change_id.into()))
            .cloned()
            .ok_or_else(|| anyhow!("HTTP 404: change {change_id} not found on {host}"))
    }

    fn fetch_submitted_together(&self, host: &str, change_id: &str) -> Result<Vec<ChangeDetail>> {
        self.submitted_together_calls.lock().unwrap().push((host.into(), change_id.into()));
        Ok(self
            .submitted_together
            .get(&(host.into(), change_id.into()))
            .cloned()
            .unwrap_or_default())
    }

    fn fetch_related_changes(
        &self,
        host: &str,
        change_id: &str,
    ) -> Result<Vec<RelatedChangeAndCommitInfo>> {
        Ok(self.related_changes.get(&(host.into(), change_id.into())).cloned().unwrap_or_default())
    }

    fn query_changes(&self, host: &str, query: &str) -> Result<Vec<ChangeDetail>> {
        if let Some((repo, git_ref, sha)) = self.land_on_query.lock().unwrap().remove(query) {
            repo.run_git(&["update-ref", &git_ref, &sha]).unwrap();
        }
        if self.failing_queries_once.lock().unwrap().remove(query) {
            return Err(anyhow!("HTTP 503: transient error"));
        }
        if self.failing_query_hosts.contains(host) || self.failing_queries.contains(query) {
            return Err(anyhow!("HTTP 403: forbidden"));
        }
        if let Some(cid) = query.split_whitespace().find_map(|t| t.strip_prefix("change:")) {
            if !cid.is_empty() && cid.bytes().all(|b| b.is_ascii_digit()) {
                return Ok(self
                    .changes
                    .get(&(host.into(), cid.into()))
                    .cloned()
                    .into_iter()
                    .collect());
            }
            return Ok(self.changes_by_change_id(host, cid));
        }
        let revert_of = query
            .split_whitespace()
            .find_map(|t| t.strip_prefix("revertof:"))
            .and_then(|n| n.parse::<u64>().ok());
        let token = query.split("message:").nth(1).map(str::trim);
        Ok(self
            .searchable
            .get(host)
            .map(|list| {
                list.iter()
                    .filter(|c| {
                        // Match against the stored full change, so that an entry stripped
                        // of its revisions is still found.
                        let full = self
                            .changes
                            .get(&(host.to_string(), c.number.to_string()))
                            .unwrap_or(c);
                        revert_of.is_none_or(|n| c.revert_of == Some(n))
                            && token.is_none_or(|t| current_commit_message(full).contains(t))
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    fn revert_submission(
        &self,
        host: &str,
        change_id: &str,
        message: Option<&str>,
        topic: Option<&str>,
    ) -> Result<Vec<ChangeDetail>> {
        self.revert_submission_calls.lock().unwrap().push((
            host.into(),
            change_id.into(),
            message.unwrap_or_default().into(),
            topic.unwrap_or_default().into(),
        ));
        self.call_log.lock().unwrap().push(Call::Create);
        if self.empty_revert_submission {
            return Ok(Vec::new());
        }
        let target = self.fetch_change_detail(host, change_id)?;
        let mut peers: Vec<ChangeDetail> = self
            .changes
            .iter()
            .filter(|((h, key), c)| {
                h == host && *key == c.number.to_string() && c.submission_id == target.submission_id
            })
            .map(|(_, c)| c.clone())
            .collect();
        peers.sort_by_key(|c| c.number);
        Ok(peers.iter().map(|c| self.create_revert(host, c)).collect())
    }

    fn revert_single(
        &self,
        host: &str,
        change_id: &str,
        message: Option<&str>,
        topic: Option<&str>,
    ) -> Result<ChangeDetail> {
        self.revert_single_calls.lock().unwrap().push((
            host.into(),
            change_id.into(),
            message.unwrap_or_default().into(),
            topic.unwrap_or_default().into(),
        ));
        self.call_log.lock().unwrap().push(Call::Create);
        if self.failing_reverts.contains(&(host.into(), change_id.into())) {
            return Err(anyhow!("HTTP 409: failed to revert {change_id} on {host}"));
        }
        let original = self.fetch_change_detail(host, change_id)?;
        Ok(self.create_revert(host, &original))
    }

    fn set_commit_message(&self, host: &str, change_id: &str, message: &str) -> Result<()> {
        self.set_commit_message_calls.lock().unwrap().push((
            host.into(),
            change_id.into(),
            message.into(),
        ));
        self.call_log.lock().unwrap().push(Call::SetCommitMessage);
        if self.fail_set_commit_message {
            return Err(anyhow!("HTTP 500: failed to update commit message"));
        }
        let created = self.created.lock().unwrap();
        let rev = created
            .get(&(host.into(), change_id.into()))
            .ok_or_else(|| anyhow!("HTTP 404: revert change {change_id} not found on {host}"))?;
        if ParsedCommitMessage::parse(message).change_id.as_deref() != Some(rev.change_id.as_str())
        {
            return Err(anyhow!("HTTP 409: wrong Change-Id footer"));
        }
        Ok(())
    }

    fn post_review(
        &self,
        host: &str,
        change_id: &str,
        reviewers: &[&str],
        labels: &HashMap<String, i32>,
    ) -> Result<()> {
        self.post_review_calls.lock().unwrap().push((
            host.into(),
            change_id.into(),
            reviewers.iter().map(|r| r.to_string()).collect(),
            labels.clone(),
        ));
        self.call_log.lock().unwrap().push(Call::PostReview);
        Ok(())
    }
}

pub(super) fn planned_revert(
    host: &str,
    number: u64,
    submission_id: Option<&str>,
    atomic_partners: Vec<DependsOnKey>,
) -> PlannedRevert {
    PlannedRevert {
        original_change_id: format!("I_{number}"),
        original_change_number: number,
        submission_id: submission_id.map(String::from),
        original_commit_sha: format!("{number:040x}"),
        project: "fuchsia".into(),
        host: host.into(),
        repo_path: PathBuf::from("/fuchsia"),
        branch: "main".into(),
        subject: format!("Change {number}"),
        raw_message: format!("Change {number}\n\nChange-Id: I_{number}"),
        original_depends_on: Vec::new(),
        atomic_partners,
    }
}

pub(super) fn change(
    project: &str,
    number: u64,
    change_id: &str,
    sha: &str,
    message: &str,
    submission_id: &str,
) -> ChangeDetail {
    let mut revisions = HashMap::new();
    revisions.insert(
        sha.to_string(),
        RevisionDetail {
            number: 1,
            commit: Some(CommitDetail {
                commit: Some(sha.to_string()),
                subject: message.lines().next().map(String::from),
                message: message.to_string(),
                parents: Vec::new(),
            }),
        },
    );
    ChangeDetail {
        id: format!("{project}~main~{change_id}"),
        project: project.into(),
        branch: "main".into(),
        change_id: change_id.into(),
        number,
        subject: message.lines().next().unwrap_or_default().into(),
        status: STATUS_MERGED.into(),
        current_revision: Some(sha.to_string()),
        revisions,
        submitted: Some("2026-08-18 12:00:00.000000000".into()),
        topic: None,
        submission_id: Some(submission_id.into()),
        revert_of: None,
    }
}

pub(super) fn options(fuchsia_dir: &Path, url: &str, upload: bool) -> RevertOptions {
    RevertOptions {
        gerrit_url: url.into(),
        reason: Some("Flaky tests".into()),
        failure_link: Some("go/bbid/123456".into()),
        bug: Some("789".into()),
        upload,
        auto_submit: true,
        dry_run: !upload,
        whole_stack: false,
        no_whole_stack: false,
        include: Vec::new(),
        max_discovered_cls: DEFAULT_MAX_DISCOVERED_CLS,
        allow_no_rollback: false,
        allow_duplicate_revert: false,
        allow_reland: false,
        depends_on_scan_depth: DEFAULT_DEPENDS_ON_SCAN_DEPTH,
        fuchsia_dir: Some(fuchsia_dir.to_path_buf()),
    }
}

pub(super) fn compute_plan<F: GerritFetcher>(
    fetcher: &F,
    opts: &RevertOptions,
) -> Result<RevertPlan> {
    let jiri_map =
        JiriProjectMap { projects: Vec::new(), fuchsia_dir: opts.fuchsia_dir.clone().unwrap() };
    RevertPlanner::new(fetcher, &jiri_map).compute_plan(opts)
}

pub(super) fn plan_ids(plan: &RevertPlan) -> Vec<Vec<String>> {
    plan.waves
        .iter()
        .map(|w| {
            w.clusters
                .iter()
                .flat_map(|c| c.changes.iter().map(|ch| ch.original_change_id.clone()))
                .collect()
        })
        .collect()
}

/// Sets up a fuchsia checkout with a single change `I_t` (number 123456).
pub(super) fn single_change_setup() -> (tempfile::TempDir, MockFetcher, String) {
    let temp_dir = tempfile::tempdir().unwrap();
    let repo = init_checkout(temp_dir.path());
    let msg = "[core] Test commit\n\nChange-Id: I_t";
    let sha = commit_files(&repo, &[("a.txt", "hello\n")], msg);
    let mut fetcher = MockFetcher::default();
    fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &sha, msg, "sub_t"));
    (temp_dir, fetcher, sha)
}

/// Sets up a checkout with change 100 (`I_r`), its revert, and its reland as change 200,
/// which reuses the Change-Id. Returns the SHAs of the original and the reland.
pub(super) fn reland_setup() -> (tempfile::TempDir, MockFetcher, String, String) {
    let temp_dir = tempfile::tempdir().unwrap();
    let repo = init_checkout(temp_dir.path());
    commit_files(&repo, &[("a.txt", "a\n"), ("b.txt", "b\n")], "Initial");
    let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+";
    let original_msg = format!("[core] Feature\n\nReviewed-on: {url}/100\nChange-Id: I_r");
    let original = commit_files(&repo, &[("a.txt", "feature\n")], &original_msg);
    commit_files(&repo, &[("a.txt", "a\n")], "Revert \"[core] Feature\"\n\nChange-Id: I_rr");
    let reland_msg = format!("[core] Feature\n\nReviewed-on: {url}/200\nChange-Id: I_r");
    let reland = commit_files(&repo, &[("b.txt", "feature\n")], &reland_msg);
    // Gerrit's revisions were rebased on submit, so neither is in local history.
    let mut fetcher = MockFetcher::default();
    let gerrit_sha = "d".repeat(40);
    fetcher
        .add_change(FUCHSIA_HOST, change("fuchsia", 100, "I_r", &gerrit_sha, &original_msg, "s1"));
    fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 200, "I_r", &gerrit_sha, &reland_msg, "s2"));
    (temp_dir, fetcher, original, reland)
}

/// Sets up fuchsia change I_a and vendor/google change I_b that depend on each other.
pub(super) fn atomic_pair_setup() -> (tempfile::TempDir, MockFetcher) {
    let temp_dir = tempfile::tempdir().unwrap();
    let fuchsia = init_checkout(temp_dir.path());
    let vendor_path = temp_dir.path().join("vendor/google");
    std::fs::create_dir_all(&vendor_path).unwrap();
    let vendor = init_checkout(&vendor_path);

    let a_msg = "[fidl] A\n\nDepends-on: turquoise-internal:I_b\nChange-Id: I_a";
    let b_msg = "[vendor] B\n\nDepends-on: fuchsia:I_a\nChange-Id: I_b";
    let a_sha = commit_files(&fuchsia, &[("a.txt", "a\n")], a_msg);
    let b_sha = commit_files(&vendor, &[("b.txt", "b\n")], b_msg);

    let mut fetcher = MockFetcher::default();
    fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 200, "I_a", &a_sha, a_msg, "sub_a"));
    fetcher.add_change(INTERNAL_HOST, change("vendor/google", 300, "I_b", &b_sha, b_msg, "sub_b"));
    (temp_dir, fetcher)
}

/// Sets up fuchsia target I_t with a one-way prerequisite I_p and a reverse dependency I_r.
pub(super) fn reverse_dependency_setup() -> (tempfile::TempDir, MockFetcher) {
    let temp_dir = tempfile::tempdir().unwrap();
    let fuchsia = init_checkout(temp_dir.path());
    let vendor_path = temp_dir.path().join("vendor/google");
    std::fs::create_dir_all(&vendor_path).unwrap();
    let vendor = init_checkout(&vendor_path);

    let p_msg = "[vendor] Prerequisite\n\nChange-Id: I_p";
    let t_msg = "[core] Target\n\nDepends-on: turquoise-internal:I_p\nChange-Id: I_t";
    let r_msg = "[vendor] Reverse dep\n\nDepends-on: fuchsia:I_t\nChange-Id: I_r";
    let p_sha = commit_files(&vendor, &[("p.txt", "p\n")], p_msg);
    let t_sha = commit_files(&fuchsia, &[("t.txt", "t\n")], t_msg);
    let r_sha = commit_files(&vendor, &[("r.txt", "r\n")], r_msg);

    let p = change("vendor/google", 400, "I_p", &p_sha, p_msg, "sub_p");
    let t = change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t");
    let r = change("vendor/google", 401, "I_r", &r_sha, r_msg, "sub_r");
    let mut fetcher = MockFetcher::default();
    fetcher.add_change(INTERNAL_HOST, p.clone());
    fetcher.add_change(FUCHSIA_HOST, t.clone());
    fetcher.add_change(INTERNAL_HOST, r.clone());
    fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![t]);
    fetcher.searchable.insert(INTERNAL_HOST.into(), vec![p, r]);
    (temp_dir, fetcher)
}

/// Sets up target I_t whose revert conflicts with later commits. Returns the SHAs of the
/// target, the conflicting downstream commit, and an unrelated later commit.
pub(super) fn conflict_setup() -> (tempfile::TempDir, MockFetcher) {
    let temp_dir = tempfile::tempdir().unwrap();
    let repo = init_checkout(temp_dir.path());
    commit_files(&repo, &[("a.txt", "l1\nl2\nl3\n"), ("b.txt", "b\n")], "Initial");
    let t_msg = "[core] Target\n\nChange-Id: I_t";
    let t_sha = commit_files(&repo, &[("a.txt", "l1\nX\nl3\n")], t_msg);
    let l_msg = "[core] Later\n\nReviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/202\nChange-Id: I_l";
    let l_sha = commit_files(&repo, &[("a.txt", "l1\nY\nl3\n")], l_msg);
    // Unrelated later commit touching a different file must not be pulled in.
    commit_files(&repo, &[("b.txt", "b2\n")], "[core] Unrelated\n\nChange-Id: I_u");

    let mut fetcher = MockFetcher::default();
    fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
    fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 202, "I_l", &l_sha, l_msg, "sl"));
    (temp_dir, fetcher)
}

pub(super) fn related_entry(
    detail: &ChangeDetail,
    commit_sha: &str,
    parent_sha: Option<&str>,
) -> RelatedChangeAndCommitInfo {
    RelatedChangeAndCommitInfo {
        project: detail.project.clone(),
        change_id: detail.change_id.clone(),
        change_number: detail.number,
        revision_number: 1,
        current_revision_number: 1,
        status: detail.status.clone(),
        commit: RelatedCommitInfo {
            commit: commit_sha.to_string(),
            subject: detail.subject.clone(),
            parents: parent_sha
                .map(|p| vec![ParentDetail { commit: p.to_string(), subject: None }])
                .unwrap_or_default(),
        },
    }
}

/// Sets up a 4-CL relation chain (`I_parent -> I_t -> I_c1 -> I_c2`) that landed in separate
/// submissions without physical merge conflicts.
pub(super) fn separate_submission_stack_setup() -> (tempfile::TempDir, MockFetcher) {
    let temp_dir = tempfile::tempdir().unwrap();
    let repo = init_checkout(temp_dir.path());
    let p_msg = "[stack] Parent below target\n\nChange-Id: I_parent";
    let t_msg = "[stack] Target CL 0\n\nChange-Id: I_t";
    let c1_msg = "[stack] Child CL 1\n\nChange-Id: I_c1";
    let c2_msg = "[stack] Child CL 2\n\nChange-Id: I_c2";

    let p_sha = commit_files(&repo, &[("p.txt", "p\n")], p_msg);
    let t_sha = commit_files(&repo, &[("t.txt", "t\n")], t_msg);
    let c1_sha = commit_files(&repo, &[("c1.txt", "c1\n")], c1_msg);
    let c2_sha = commit_files(&repo, &[("c2.txt", "c2\n")], c2_msg);

    let p = change("fuchsia", 123455, "I_parent", &p_sha, p_msg, "sub_p");
    let t = change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t");
    let c1 = change("fuchsia", 123457, "I_c1", &c1_sha, c1_msg, "sub_c1");
    let c2 = change("fuchsia", 123458, "I_c2", &c2_sha, c2_msg, "sub_c2");

    // Gerrit's `/revisions/current/related` orders the stack top-down (tip first, base last).
    let chain = vec![
        related_entry(&c2, &c2_sha, Some(&c1_sha)),
        related_entry(&c1, &c1_sha, Some(&t_sha)),
        related_entry(&t, &t_sha, Some(&p_sha)),
        related_entry(&p, &p_sha, None),
    ];

    let mut fetcher = MockFetcher::default();
    for ch in [&p, &t, &c1, &c2] {
        fetcher.add_change(FUCHSIA_HOST, ch.clone());
        fetcher.related_changes.insert((FUCHSIA_HOST.into(), ch.number.to_string()), chain.clone());
    }
    (temp_dir, fetcher)
}

/// Commits `content` to `a.txt` with a Gerrit `Reviewed-on` footer for change `number`.
pub(super) fn commit_reviewed(
    repo: &GitRepo,
    content: &str,
    msg: &str,
    number: u64,
) -> (String, String) {
    let full_msg =
        format!("{msg}\nReviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/{number}");
    let sha = commit_files(repo, &[("a.txt", content)], &full_msg);
    (sha, full_msg)
}

/// Returns a merged revert of change `revert_of` with number `number`.
pub(super) fn revert_change(number: u64, revert_of: u64) -> ChangeDetail {
    let change_id = format!("I_rev{number}");
    let msg = format!("Revert \"{revert_of}\"\n\nChange-Id: {change_id}");
    let mut rev = change("fuchsia", number, &change_id, &"a".repeat(40), &msg, "s_rev");
    rev.revert_of = Some(revert_of);
    rev
}

/// Returns the `(number, commit SHA)` of every planned revert, in plan order.
pub(super) fn plan_numbers_and_shas(plan: &RevertPlan) -> Vec<(u64, String)> {
    plan.reverts.iter().map(|p| (p.original_change_number, p.original_commit_sha.clone())).collect()
}

/// Returns the change number of every planned revert, in plan order.
pub(super) fn plan_numbers(plan: &RevertPlan) -> Vec<u64> {
    plan.reverts.iter().map(|p| p.original_change_number).collect()
}
