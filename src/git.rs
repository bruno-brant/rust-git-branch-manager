//! All git interaction lives here. We use `git2` (libgit2) for everything except
//! worktree *removal*, where libgit2's pruning is too weak to match
//! `git worktree remove`, so we shell out to the `git` binary for that one step.

use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use anyhow::{anyhow, Context, Result};
use git2::{build::CheckoutBuilder, BranchType, Repository};

/// A single local branch and everything the UI needs to know about it.
#[derive(Clone, Debug)]
pub struct BranchInfo {
    pub name: String,
    /// The currently checked-out branch (HEAD of the main worktree). Never deletable.
    pub is_head: bool,
    /// Tip is reachable from HEAD → safe to delete with `-d`; `Some(false)` means
    /// deletion requires force (`-D`). `None` until the history scan has answered:
    /// that scan walks the whole history and is the slow part of starting up, so
    /// the list is shown before it finishes.
    pub is_merged: Option<bool>,
    /// `Some(path)` if this branch is checked out in a linked worktree.
    pub worktree: Option<PathBuf>,
}

impl BranchInfo {
    /// A branch we can never delete: it's HEAD of the main working tree.
    pub fn is_blocked(&self) -> bool {
        self.is_head
    }
}

/// The git operations `App` depends on. Abstracting these behind a trait keeps the
/// application's state logic (navigation, paging, the delete-partitioning rules)
/// testable without a real repository — tests supply a mock implementation.
pub trait GitOperations {
    /// Current local branches, without the parts that need a history walk: names,
    /// which one is HEAD, and nothing else. Fast enough to draw immediately.
    fn list_branches(&self) -> Result<Vec<BranchInfo>>;
    /// Start resolving the slow parts — worktree attachments, then merged status —
    /// on a background thread, reporting them as they land.
    ///
    /// The thread works from its own repository handle rather than this one, so a
    /// scan of a huge history never holds up a switch or a delete.
    fn start_scan(&self) -> Receiver<ScanUpdate>;
    /// Delete a branch. Does not enforce the merged check (the caller gates that).
    fn delete_branch(&self, name: &str) -> Result<()>;
    /// Remove a branch's linked worktree, then delete the branch.
    fn remove_worktree_and_branch(&self, name: &str, worktree_path: &Path) -> Result<()>;
    /// Check out a branch in *this* working tree. Refuses (via libgit2) when local
    /// changes would be overwritten. Not valid for branches held by a worktree —
    /// the caller routes those to the worktree-switch path instead.
    fn switch_branch(&self, name: &str) -> Result<()>;
}

/// What the background scan has worked out so far.
#[derive(Debug)]
pub enum ScanUpdate {
    /// Branch name -> the worktree holding it. Cheap, so this arrives first.
    Worktrees(HashMap<String, PathBuf>),
    /// Commits walked so far, so a long scan can show it is moving.
    Progress(usize),
    /// Branches decided since the last batch: name, and whether it is merged.
    /// They arrive as the walk passes each branch's date rather than all at the
    /// end, so one ancient branch cannot hold up the other five hundred.
    Resolved(Vec<(String, bool)>),
    /// Every branch has an answer. The scan is over.
    Done,
    /// The scan could not finish. Merged status stays unknown.
    Failed(String),
}

/// Production `GitOperations` backed by a real libgit2 `Repository`.
pub struct RealGit {
    repo: Repository,
    /// Kept so the scan thread can open a handle of its own.
    path: PathBuf,
}

impl RealGit {
    pub fn new(repo: Repository) -> Self {
        let path = repo.path().to_path_buf();
        Self { repo, path }
    }
}

impl GitOperations for RealGit {
    fn list_branches(&self) -> Result<Vec<BranchInfo>> {
        list_branches(&self.repo)
    }
    fn start_scan(&self) -> Receiver<ScanUpdate> {
        let path = self.path.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let repo = match Repository::open(&path) {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(ScanUpdate::Failed(e.to_string()));
                    return;
                }
            };
            // Worktrees first: milliseconds, and they change what the list says
            // about which branches can be deleted at all.
            match worktree_branch_map(&repo) {
                Ok(map) => {
                    if tx.send(ScanUpdate::Worktrees(map)).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(ScanUpdate::Failed(e.to_string()));
                    return;
                }
            }
            let report = |batch: Vec<(String, bool)>| {
                let _ = tx.send(ScanUpdate::Resolved(batch));
            };
            match resolve_merged(&repo, &report, &|n| {
                let _ = tx.send(ScanUpdate::Progress(n));
            }) {
                Ok(()) => {
                    let _ = tx.send(ScanUpdate::Done);
                }
                Err(e) => {
                    let _ = tx.send(ScanUpdate::Failed(e.to_string()));
                }
            }
        });
        rx
    }
    fn delete_branch(&self, name: &str) -> Result<()> {
        delete_branch(&self.repo, name)
    }
    fn remove_worktree_and_branch(&self, name: &str, worktree_path: &Path) -> Result<()> {
        remove_worktree_and_branch(&self.repo, name, worktree_path)
    }
    fn switch_branch(&self, name: &str) -> Result<()> {
        switch_branch(&self.repo, name)
    }
}

/// Open the repository discovered from the current working directory.
pub fn open_repo() -> Result<Repository> {
    Repository::discover(".").context("not inside a git repository")
}

/// The branch list, without anything that needs a history walk.
///
/// This is what the UI draws first: on a 300,000-commit repository it costs
/// about 2ms, against 1.9s for the walk that resolves merged status. Worktree
/// attachments and merged status arrive later, from [`GitOperations::start_scan`].
pub fn list_branches(repo: &Repository) -> Result<Vec<BranchInfo>> {
    // Resolve which branch is HEAD once, rather than asking per branch.
    let head_branch = repo
        .head()
        .ok()
        .filter(|h| h.is_branch())
        .and_then(|h| h.shorthand().map(str::to_string));

    let mut out = Vec::new();
    for entry in repo.branches(Some(BranchType::Local))? {
        let (branch, _) = entry?;
        let name = match branch.name()? {
            Some(n) => n.to_string(),
            None => continue, // non-UTF8 branch name; skip
        };
        out.push(BranchInfo {
            is_head: head_branch.as_deref() == Some(name.as_str()),
            worktree: None,
            is_merged: None,
            name,
        });
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Work out which branches are merged into HEAD, reporting each answer as it is
/// reached rather than all at the end.
///
/// Walks HEAD's history once, newest first, looking only for branch tips. Three
/// things keep that walk short on a repository with millions of commits:
///
/// - a branch is answered the moment its tip is reached;
/// - a branch is answered *no* once the walk is older than its tip, since
///   everything still to come is older still;
/// - the walk ends as soon as every branch has an answer.
///
/// So the cost tracks how far back the branches reach, not how long the history
/// is. Branches sitting near the tip — which is most of them, most of the time —
/// are all answered in the first fraction of a second.
///
/// Each cutoff carries a day of slack for clock skew. A commit dated far enough
/// behind its place in the graph to fall outside that would be answered *no*
/// early, costing a confirmation prompt, never data: nothing is called merged
/// without the walk actually reaching its tip.
pub fn resolve_merged(
    repo: &Repository,
    report: &dyn Fn(Vec<(String, bool)>),
    progress: &dyn Fn(usize),
) -> Result<()> {
    /// Slack on the "older than this tip" cutoff, for commits whose recorded
    /// time runs behind their place in the graph.
    const SKEW_SLACK: i64 = 24 * 60 * 60;
    /// How often to report: often enough to look alive, rarely enough to cost
    /// nothing beside the walk.
    const CHECK_EVERY: usize = 10_000;

    // Several branches can sit on the same commit, so a tip maps to names.
    let mut wanted: HashMap<git2::Oid, Vec<String>> = HashMap::new();
    // Tips newest first: these expire as the walk descends past them.
    let mut pending: BinaryHeap<(i64, git2::Oid)> = BinaryHeap::new();
    for entry in repo.branches(Some(BranchType::Local))? {
        let (branch, _) = entry?;
        let Some(name) = branch.name()?.map(str::to_string) else {
            continue;
        };
        let Some(tip) = branch.get().target() else {
            continue;
        };
        wanted.entry(tip).or_default().push(name);
        if let Ok(c) = repo.find_commit(tip) {
            pending.push((c.time().seconds(), tip));
        }
    }
    if wanted.is_empty() {
        return Ok(());
    }

    let Some(head_oid) = repo.head().ok().and_then(|h| h.target()) else {
        // Unborn HEAD: nothing is merged into nothing.
        let all = wanted.into_values().flatten().map(|n| (n, false)).collect();
        report(all);
        return Ok(());
    };

    // The traversal is done by hand rather than with a sorted revwalk. libgit2
    // prepares a sorted walk in full before yielding anything: measured on three
    // million commits, `Sort::TIME` takes 22.8s to produce its *first* commit,
    // against 0.1ms unsorted. That preparation walks the whole history, which is
    // exactly what this is here to avoid.
    let mut heap: BinaryHeap<(i64, git2::Oid)> = BinaryHeap::new();
    let mut queued: HashSet<git2::Oid> = HashSet::new();
    if let Ok(head) = repo.find_commit(head_oid) {
        heap.push((head.time().seconds(), head_oid));
        queued.insert(head_oid);
    }

    let mut batch: Vec<(String, bool)> = Vec::new();
    let mut walked = 0usize;
    while let Some((time, oid)) = heap.pop() {
        walked += 1;

        if let Some(names) = wanted.remove(&oid) {
            batch.extend(names.into_iter().map(|n| (n, true)));
        }
        // Any tip newer than where the walk has reached can no longer turn up.
        while let Some(&(tip_time, tip)) = pending.peek() {
            if tip_time <= time + SKEW_SLACK {
                break;
            }
            pending.pop();
            if let Some(names) = wanted.remove(&tip) {
                batch.extend(names.into_iter().map(|n| (n, false)));
            }
        }
        if wanted.is_empty() {
            break;
        }

        if walked.is_multiple_of(CHECK_EVERY) {
            progress(walked);
            if !batch.is_empty() {
                report(std::mem::take(&mut batch));
            }
        }

        let Ok(commit) = repo.find_commit(oid) else {
            continue; // shallow clone or a missing object: that path just ends
        };
        for parent in commit.parent_ids() {
            if queued.insert(parent) {
                if let Ok(p) = repo.find_commit(parent) {
                    heap.push((p.time().seconds(), parent));
                }
            }
        }
    }

    // Whatever the walk never reached is not merged.
    batch.extend(wanted.into_values().flatten().map(|n| (n, false)));
    progress(walked);
    if !batch.is_empty() {
        report(batch);
    }
    Ok(())
}

/// Every merged branch, in one call. [`resolve_merged`] reports progressively;
/// this is for callers that only want the answer.
pub fn merged_branches(repo: &Repository, progress: &dyn Fn(usize)) -> Result<HashSet<String>> {
    let merged = std::sync::Mutex::new(HashSet::new());
    resolve_merged(
        repo,
        &|batch| {
            let mut m = merged.lock().unwrap_or_else(|e| e.into_inner());
            m.extend(batch.into_iter().filter(|(_, ok)| *ok).map(|(n, _)| n));
        },
        progress,
    )?;
    Ok(merged.into_inner().unwrap_or_else(|e| e.into_inner()))
}

/// The branch list with everything resolved, in one synchronous call. The UI
/// does this in stages instead; this is for callers that just want the answer.
pub fn list_branches_complete(repo: &Repository) -> Result<Vec<BranchInfo>> {
    let worktrees = worktree_branch_map(repo)?;
    let merged = merged_branches(repo, &|_| {})?;
    let mut branches = list_branches(repo)?;
    for b in &mut branches {
        b.worktree = worktrees.get(&b.name).cloned();
        b.is_merged = Some(merged.contains(&b.name));
    }
    Ok(branches)
}

/// Map of branch name -> worktree path, for branches checked out in linked worktrees.
fn worktree_branch_map(repo: &Repository) -> Result<HashMap<String, PathBuf>> {
    let mut map = HashMap::new();
    let names = repo.worktrees()?;
    for wt_name in names.iter().flatten() {
        let wt = match repo.find_worktree(wt_name) {
            Ok(w) => w,
            Err(_) => continue,
        };
        let path = wt.path().to_path_buf();
        // Open the worktree as a repo to learn which branch its HEAD points at.
        if let Ok(wt_repo) = Repository::open(&path) {
            if let Ok(head) = wt_repo.head() {
                if head.is_branch() {
                    if let Some(shorthand) = head.shorthand() {
                        map.insert(shorthand.to_string(), path);
                    }
                }
            }
        }
    }
    Ok(map)
}

/// Delete a branch via libgit2. libgit2 does not enforce the merged check, so this
/// is used for both the safe and force paths — the caller gates which branches reach here.
pub fn delete_branch(repo: &Repository, name: &str) -> Result<()> {
    let mut branch = repo
        .find_branch(name, BranchType::Local)
        .with_context(|| format!("branch '{name}' not found"))?;
    branch
        .delete()
        .with_context(|| format!("failed to delete branch '{name}'"))?;
    Ok(())
}

/// Check out `name` in this working tree: update the files, then move HEAD.
///
/// The checkout is a *safe* one — libgit2 aborts rather than clobbering
/// uncommitted work, which is what `git switch` does too. Files are written
/// before HEAD moves so that a refused checkout leaves HEAD where it was.
///
/// A branch that is checked out in a linked worktree must not come through here:
/// git allows only one working tree per branch, so the caller offers to jump to
/// that worktree instead.
pub fn switch_branch(repo: &Repository, name: &str) -> Result<()> {
    if repo.is_bare() {
        return Err(anyhow!("cannot switch branches in a bare repository"));
    }

    let branch = repo
        .find_branch(name, BranchType::Local)
        .with_context(|| format!("branch '{name}' not found"))?;
    let reference = branch.get();
    let refname = reference
        .name()
        .ok_or_else(|| anyhow!("branch '{name}' has a non-UTF8 ref name"))?
        .to_string();
    let target = reference
        .peel(git2::ObjectType::Commit)
        .with_context(|| format!("branch '{name}' does not point at a commit"))?;

    repo.checkout_tree(&target, Some(CheckoutBuilder::new().safe()))
        .with_context(|| {
            format!("failed to check out '{name}' — commit or stash your local changes first")
        })?;
    repo.set_head(&refname)
        .with_context(|| format!("checked out '{name}' but failed to move HEAD"))?;
    Ok(())
}

/// Remove a linked worktree, then delete its branch. libgit2's worktree pruning is
/// limited, so we use `git worktree remove` for a clean removal (handles the admin
/// files and locking correctly), then delete the branch with libgit2.
pub fn remove_worktree_and_branch(
    repo: &Repository,
    name: &str,
    worktree_path: &Path,
) -> Result<()> {
    let workdir = repo
        .workdir()
        .or_else(|| Some(repo.path()))
        .ok_or_else(|| anyhow!("repository has no working directory"))?;

    // `output()` rather than `status()`: the TUI owns the terminal, so the child's
    // stdout/stderr must be captured instead of inherited, or git's messages land
    // on the alternate screen. Captured stderr also makes the failure explain itself.
    let out = Command::new("git")
        .current_dir(workdir)
        .arg("worktree")
        .arg("remove")
        .arg("--force")
        .arg(worktree_path)
        .output()
        .context("failed to invoke `git worktree remove`")?;

    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        let why = why.trim();
        return Err(anyhow!(
            "`git worktree remove {}` failed{}",
            worktree_path.display(),
            if why.is_empty() {
                String::new()
            } else {
                format!(": {why}")
            }
        ));
    }

    // The worktree no longer holds the branch checked out; now it's deletable.
    delete_branch(repo, name)
}
