//! Exact ancestry answers from batched Git history, with gix as a fallback.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use gix::ObjectId;
use levi_core::resolve::{AncestorSet, Ancestry, CommitOrder};

/// How many recent commits per head to consider for squash/rebase patch-id
/// matching (spec 2026-07-22). CLI-local; the fact publisher has its own knob.
const PATCH_ID_WINDOW: usize = 300;

pub struct GixAncestors<'r> {
    repo: &'r gix::Repository,
    head: Option<ObjectId>,
    cache: HashMap<String, Ancestry>,
    reachable: OnceCell<Option<CommitGraph>>,
    /// Lazily-built patch-id set of head's recent history (spec 2026-07-22).
    head_patches: Option<std::collections::HashSet<String>>,
    /// Commits per head to consider for patch-id matching; defaults to
    /// `PATCH_ID_WINDOW` but callers with a `LeviConfig` in scope should set
    /// this from `config.patch_id_window` via `with_window` (spec 2026-07-22:
    /// the CLI resolver honors the same knob as the fact publisher).
    window: usize,
}

impl<'r> GixAncestors<'r> {
    /// Resolve against the current checkout's HEAD (None on unborn HEAD).
    pub fn new(repo: &'r gix::Repository) -> Self {
        let head = repo.head_id().ok().map(|id| id.detach());
        Self::at(repo, head)
    }

    /// Resolve against an arbitrary head (e.g. a branch tip for `--branch`).
    pub fn at(repo: &'r gix::Repository, head: Option<ObjectId>) -> Self {
        Self {
            repo,
            head,
            cache: HashMap::new(),
            reachable: OnceCell::new(),
            head_patches: None,
            window: PATCH_ID_WINDOW,
        }
    }

    /// Override the patch-id window (default `PATCH_ID_WINDOW`), e.g. from
    /// `LeviConfig::patch_id_window`.
    pub fn with_window(mut self, window: usize) -> Self {
        self.window = window;
        self
    }

    fn lookup(&mut self, sha: &str) -> Ancestry {
        let Some(head) = self.head else {
            return Ancestry::No;
        };
        let Ok(anchor) = ObjectId::from_hex(sha.as_bytes()) else {
            return Ancestry::Unknown;
        };
        if self.repo.try_find_object(anchor).ok().flatten().is_none() {
            return Ancestry::Unknown;
        }
        if anchor == head {
            return Ancestry::Yes;
        }
        let graph = self
            .reachable
            .get_or_init(|| CommitGraph::load(self.repo, &[head]));
        let exact = graph.as_ref().map_or_else(
            || {
                self.repo
                    .merge_base(head, anchor)
                    .is_ok_and(|base| base.detach() == anchor)
            },
            |graph| graph.commits.contains(&anchor),
        );
        if exact {
            return Ancestry::Yes;
        }
        // Squash/rebase fallback: the exact sha isn't an ancestor, but a
        // patch-id-equivalent commit in head's recent history may be.
        if self.anchor_rewritten(sha) {
            return Ancestry::Rewritten;
        }
        Ancestry::No
    }

    fn anchor_rewritten(&mut self, sha: &str) -> bool {
        let repo_dir = self
            .repo
            .workdir()
            .unwrap_or_else(|| self.repo.git_dir())
            .to_path_buf();
        if self.head_patches.is_none() {
            let head_hex = self.head.map(|h| h.to_string());
            let set = head_hex
                .map(|h| {
                    recent_patch_ids_of(&repo_dir, &h, self.window)
                        .into_iter()
                        .map(|(patch, _sha)| patch)
                        .collect()
                })
                .unwrap_or_default();
            self.head_patches = Some(set);
        }
        let Some(anchor_patch) = patch_id(&repo_dir, sha) else {
            return false;
        };
        self.head_patches.as_ref().unwrap().contains(&anchor_patch)
    }
}

impl AncestorSet for GixAncestors<'_> {
    fn contains(&mut self, sha: &str) -> Ancestry {
        if let Some(a) = self.cache.get(sha) {
            return *a;
        }
        let a = self.lookup(sha);
        self.cache.insert(sha.to_string(), a);
        a
    }
}

/// `CommitOrder` against the real repository: is one commit an ancestor of
/// another, by gix merge-base, with the same patch-id fallback as
/// `GixAncestors` (a rewritten ancestor answers `Rewritten`).
pub struct GixOrder<'r> {
    repo: &'r gix::Repository,
    window: usize,
}

impl<'r> GixOrder<'r> {
    pub fn new(repo: &'r gix::Repository, window: usize) -> Self {
        Self { repo, window }
    }
}

impl CommitOrder for GixOrder<'_> {
    fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Ancestry {
        let Ok(descendant) = ObjectId::from_hex(descendant.as_bytes()) else {
            return Ancestry::Unknown;
        };
        if self
            .repo
            .try_find_object(descendant)
            .ok()
            .flatten()
            .is_none()
        {
            return Ancestry::Unknown;
        }
        GixAncestors::at(self.repo, Some(descendant))
            .with_window(self.window)
            .contains(ancestor)
    }
}

/// An orphaned anchor, with the rewritten commit it likely became when a
/// patch-id match is found in recent history (spec §Anchoring rules:
/// "patch-id match against rewritten commits where cheap").
#[derive(Debug, Clone)]
pub struct OrphanedAnchor {
    pub sha: String,
    pub rewritten_as: Option<String>,
}

/// Orphaned-anchor detection (spec §Anchoring rules): a rebase/cherry-pick
/// moves shas, leaving an anchor unreachable from every ref — the task then
/// looks open on the rewritten history. Correct per the model, but
/// surprising, so the CLI warns and suggests a re-close. Checks only the
/// anchors passed in (the tasks being displayed) to stay cheap; patch-id
/// comparison runs only once an orphan is actually found.
pub fn orphaned_anchors(
    repo: &gix::Repository,
    anchors: impl IntoIterator<Item = String>,
) -> Vec<OrphanedAnchor> {
    // Collect ref tips once (branches, tags, remotes — not refs/levi/*).
    let mut tips: Vec<ObjectId> = Vec::new();
    if let Ok(platform) = repo.references()
        && let Ok(iter) = platform.all()
    {
        for reference in iter.flatten() {
            let name = reference.name().as_bstr().to_string();
            if name.starts_with("refs/levi/") {
                continue;
            }
            let mut reference = reference;
            if let Ok(id) = reference.peel_to_id() {
                tips.push(id.detach());
            }
        }
    }
    let graph = CommitGraph::load(repo, &tips);
    let mut orphaned = Vec::new();
    let mut seen = HashMap::new();
    for sha in anchors {
        if seen.contains_key(&sha) {
            continue;
        }
        let Ok(anchor) = ObjectId::from_hex(sha.as_bytes()) else {
            continue;
        };
        // Missing objects are "unfetched", not orphaned — different warning.
        if repo.try_find_object(anchor).ok().flatten().is_none() {
            seen.insert(sha, false);
            continue;
        }
        let reachable = graph.as_ref().map_or_else(
            || {
                tips.iter().any(|tip| {
                    *tip == anchor
                        || repo
                            .merge_base(*tip, anchor)
                            .map(|b| b.detach() == anchor)
                            .unwrap_or(false)
                })
            },
            |graph| graph.commits.contains(&anchor),
        );
        seen.insert(sha.clone(), !reachable);
        if !reachable {
            orphaned.push(sha);
        }
    }
    if orphaned.is_empty() {
        return Vec::new();
    }
    // Match orphans against recent history by patch-id: same diff under a
    // new sha is almost certainly the rebased/reworded descendant.
    let repo_dir = repo
        .workdir()
        .unwrap_or_else(|| repo.git_dir())
        .to_path_buf();
    let recent = recent_patch_ids(&repo_dir, PATCH_ID_WINDOW);
    orphaned
        .into_iter()
        .map(|sha| {
            let rewritten_as = patch_id(&repo_dir, &sha).and_then(|pid| {
                recent
                    .iter()
                    .find(|(candidate_pid, candidate_sha)| {
                        *candidate_pid == pid && *candidate_sha != sha
                    })
                    .map(|(_, candidate_sha)| candidate_sha.clone())
            });
            OrphanedAnchor { sha, rewritten_as }
        })
        .collect()
}

/// `git patch-id --stable` of one commit; None for empty diffs.
fn patch_id(repo_dir: &std::path::Path, sha: &str) -> Option<String> {
    use std::process::{Command, Stdio};
    let show = Command::new("git")
        .args(["show", sha])
        .current_dir(repo_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let out = Command::new("git")
        .args(["patch-id", "--stable"])
        .current_dir(repo_dir)
        .stdin(show.stdout?)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace().next().map(str::to_string)
}

/// (patch-id, sha) pairs for the last `limit` commits on HEAD.
fn recent_patch_ids(repo_dir: &std::path::Path, limit: usize) -> Vec<(String, String)> {
    patch_ids_of(repo_dir, &["-n", &limit.to_string()])
}

/// (patch-id, sha) pairs for the last `limit` commits reachable from `head`.
pub fn recent_patch_ids_of(
    repo_dir: &std::path::Path,
    head: &str,
    limit: usize,
) -> Vec<(String, String)> {
    patch_ids_of(repo_dir, &["-n", &limit.to_string(), head])
}

pub fn patch_id_pub(repo_dir: &std::path::Path, sha: &str) -> Option<String> {
    patch_id(repo_dir, sha)
}

/// Shared `git log -p <extra_args> | git patch-id --stable` helper. Never
/// hard-errors: any git failure yields an empty set (no false patch-id
/// matches, just a missed fallback).
fn patch_ids_of(repo_dir: &std::path::Path, extra_args: &[&str]) -> Vec<(String, String)> {
    use std::process::{Command, Stdio};
    let mut args = vec!["log", "-p", "--format=%H"];
    args.extend_from_slice(extra_args);
    let Ok(log) = Command::new("git")
        .args(&args)
        .current_dir(repo_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let Some(stdout) = log.stdout else {
        return Vec::new();
    };
    let Ok(out) = Command::new("git")
        .args(["patch-id", "--stable"])
        .current_dir(repo_dir)
        .stdin(stdout)
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some((parts.next()?.to_string(), parts.next()?.to_string()))
        })
        .collect()
}

/// A close that exists in the log but doesn't apply on this checkout — the
/// fix is real, it just lives on ancestry we don't have. Agents should merge
/// or cherry-pick it rather than re-implement (lv-98bf).
#[derive(Debug, Clone)]
pub struct ElsewhereClose {
    pub anchor: String,
    pub at: String,
    pub by: String,
    /// Local branches whose tips contain the anchor.
    pub branches: Vec<String>,
}

/// Local branch tips, collected once per invocation for containment checks.
pub struct BranchTips {
    tips: Vec<(String, ObjectId)>,
    graph: OnceCell<Option<CommitGraph>>,
}

impl BranchTips {
    pub fn new(repo: &gix::Repository) -> Self {
        let mut tips = Vec::new();
        if let Ok(platform) = repo.references()
            && let Ok(iter) = platform.prefixed("refs/heads/")
        {
            for reference in iter.flatten() {
                let name = reference
                    .name()
                    .as_bstr()
                    .to_string()
                    .trim_start_matches("refs/heads/")
                    .to_string();
                let mut reference = reference;
                if let Ok(id) = reference.peel_to_id() {
                    tips.push((name, id.detach()));
                }
            }
        }
        Self {
            tips,
            graph: OnceCell::new(),
        }
    }

    fn containing(&self, repo: &gix::Repository, sha: &str) -> Vec<String> {
        let Ok(anchor) = ObjectId::from_hex(sha.as_bytes()) else {
            return Vec::new();
        };
        let graph = self.graph.get_or_init(|| {
            let heads: Vec<_> = self.tips.iter().map(|(_, id)| *id).collect();
            CommitGraph::load(repo, &heads)
        });
        let descendants = graph.as_ref().map(|graph| graph.descendants(anchor));
        self.tips
            .iter()
            .filter(|(_, tip)| {
                descendants.as_ref().map_or_else(
                    || {
                        *tip == anchor
                            || repo
                                .merge_base(*tip, anchor)
                                .map(|b| b.detach() == anchor)
                                .unwrap_or(false)
                    },
                    |descendants| descendants.contains(tip),
                )
            })
            .map(|(name, _)| name.clone())
            .collect()
    }
}

struct CommitGraph {
    commits: HashSet<ObjectId>,
    children: HashMap<ObjectId, Vec<ObjectId>>,
}

impl CommitGraph {
    fn load(repo: &gix::Repository, tips: &[ObjectId]) -> Option<Self> {
        if tips.is_empty() {
            return Some(Self {
                commits: HashSet::new(),
                children: HashMap::new(),
            });
        }
        // Native Git applies shallow boundaries even when older objects remain locally available.
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut git = Command::new("git")
            .args(["rev-list", "--parents", "--stdin"])
            .current_dir(repo.workdir().unwrap_or_else(|| repo.git_dir()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut input = git.stdin.take()?;
        let written = tips.iter().try_for_each(|tip| writeln!(input, "{tip}"));
        drop(input);
        let out = git.wait_with_output().ok()?;
        if written.is_err() || !out.status.success() {
            return None;
        }
        let mut commits = HashSet::new();
        let mut children: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
        for line in out
            .stdout
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
        {
            let mut ids = line
                .split(|b| b.is_ascii_whitespace())
                .filter(|id| !id.is_empty());
            let id = ObjectId::from_hex(ids.next()?).ok()?;
            let parent_ids: Vec<_> = ids.map(ObjectId::from_hex).collect::<Result<_, _>>().ok()?;
            for parent in &parent_ids {
                children.entry(*parent).or_default().push(id);
            }
            commits.insert(id);
        }
        Some(Self { commits, children })
    }

    fn descendants(&self, anchor: ObjectId) -> HashSet<ObjectId> {
        let mut seen = HashSet::new();
        let mut pending = vec![anchor];
        while let Some(id) = pending.pop() {
            if seen.insert(id) {
                pending.extend(self.children.get(&id).into_iter().flatten().copied());
            }
        }
        seen
    }
}

/// Non-applying closes for one task: `to_status == Closed`, anchored, and the
/// anchor is definitively *not* in this checkout's ancestry (unknown anchors
/// are already surfaced as partial resolution, not here).
pub fn elsewhere_closes(
    repo: &gix::Repository,
    changes: &[&levi_core::StatusChange],
    anc: &mut GixAncestors,
    tips: &BranchTips,
) -> Vec<ElsewhereClose> {
    changes
        .iter()
        .filter(|c| matches!(c.to_status, levi_core::StatusKind::Closed))
        .filter_map(|c| {
            let sha = c.anchor_commit.as_ref()?;
            if anc.contains(sha) != Ancestry::No {
                return None;
            }
            Some(ElsewhereClose {
                anchor: sha.clone(),
                at: c.created.clone(),
                by: c.by_dev.clone(),
                branches: tips.containing(repo, sha),
            })
        })
        .collect()
}
