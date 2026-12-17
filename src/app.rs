//! Application state and the logic that drives it: navigation, selection, and the
//! partitioning of a delete request into safe / force / worktree buckets.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyModifiers};

use crate::git::{BranchInfo, GitOperations, ScanUpdate};
use crate::update;

/// What the UI is currently showing / waiting on.
pub enum Mode {
    /// Normal list navigation.
    Browsing,
    /// A confirmation modal is up because some selected branches need force-delete
    /// and/or have worktrees that must be removed first.
    Confirm(PendingDelete),
    /// A confirmed delete batch is running on a worker thread. Removing a worktree
    /// means deleting its whole directory tree, which can take a long time, so the
    /// work is off the event loop and the UI shows a spinner while it happens.
    Working(Working),
    /// Asking whether to install the release named here.
    ConfirmUpdate(String),
    /// That update is downloading and installing, also on a worker thread.
    Updating(Updating),
}

/// Live state of a running self-update.
pub struct Updating {
    rx: Receiver<UpdateStep>,
    /// The release being installed.
    pub version: String,
    /// What it is doing right now — downloading, verifying, installing.
    pub step: String,
    pub frame: usize,
}

/// Progress from the updater thread.
enum UpdateStep {
    Step(String),
    Done(std::result::Result<(), String>),
}

/// What the background version check found. The UI only nags once it is
/// `Available`, and never says anything when the network is unreachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    /// Not checked yet, check failed, or already current — nothing to show.
    Idle,
    /// A newer release exists.
    Available(String),
}

/// One branch's worth of work handed to the worker thread.
struct Job {
    name: String,
    /// `Some` when the branch is held by a worktree that has to be removed first.
    worktree: Option<PathBuf>,
}

/// What the worker thread reports back as it goes.
enum Progress {
    /// Work on this branch has started. The flag is true for a worktree removal,
    /// which is the slow case worth naming differently in the UI.
    Started { name: String, worktree: bool },
    /// The current branch is done; `Some` carries the failure.
    Finished(Option<String>),
}

/// Live state of a running delete batch. The worker owns the git side; this is
/// only what the spinner needs to draw.
pub struct Working {
    rx: Receiver<Progress>,
    /// Branch currently being worked on.
    pub current: String,
    /// True while that branch's worktree is being removed.
    pub removing_worktree: bool,
    pub done: usize,
    pub total: usize,
    /// Advances once per redraw; picks the spinner glyph.
    pub frame: usize,
    deleted: usize,
    errors: Vec<String>,
}

/// The set of branches a delete action will act on, already partitioned and
/// awaiting user confirmation for the unsafe parts.
pub struct PendingDelete {
    /// Indices needing force delete (`-D`): not fully merged.
    pub force: Vec<usize>,
    /// Indices that are checked out in a worktree (worktree removed, then branch deleted).
    pub worktree: Vec<usize>,
}

pub struct App<G: GitOperations> {
    /// Shared with the worker thread that runs a delete batch.
    git: Arc<Mutex<G>>,
    pub branches: Vec<BranchInfo>,
    pub selected: Vec<bool>,
    pub cursor: usize,
    /// First visible row index — the scroll offset that drives paging.
    pub offset: usize,
    pub mode: Mode,
    /// Transient one-line message shown in the status bar (result of the last action).
    pub status: String,
    pub should_quit: bool,
    /// Set when the user switched to a branch that lives in a linked worktree. A TUI
    /// cannot change its parent shell's directory, so we hand the path back to the
    /// caller (see `main.rs`) to print on exit for a `cd "$(gibrama)"` wrapper.
    pub switch_to_worktree: Option<PathBuf>,
    /// Set when a checkout succeeded and the tool is exiting because of it, so
    /// the caller can say which branch you landed on.
    pub switched_to: Option<String>,
    /// Carries worktree attachments and merged status in from the background
    /// scan. `None` once the scan is over.
    scan: Option<Receiver<ScanUpdate>>,
    /// Commits the scan has walked, for the "still working" line.
    pub scanned_commits: usize,
    /// Set if the scan gave up; merged status then stays unknown for good.
    pub scan_failed: Option<String>,
    /// Set when the background check finds a newer release.
    pub update: UpdateState,
    /// Carries that check's answer back from its thread.
    update_check: Option<Receiver<String>>,
}

impl<G: GitOperations + Send + 'static> App<G> {
    pub fn new(git: G) -> Result<Self> {
        // Names only — everything slow is resolved by the scan, so the list is on
        // screen immediately even in a repository with a huge history.
        let branches = git.list_branches()?;
        let selected = vec![false; branches.len()];
        let scan = Some(git.start_scan());
        Ok(Self {
            git: Arc::new(Mutex::new(git)),
            branches,
            selected,
            cursor: 0,
            offset: 0,
            mode: Mode::Browsing,
            status: String::new(),
            should_quit: false,
            switch_to_worktree: None,
            switched_to: None,
            scan,
            scanned_commits: 0,
            scan_failed: None,
            update: UpdateState::Idle,
            update_check: None,
        })
    }

    /// The git layer. A poisoned lock means a worker thread panicked mid-delete;
    /// the data behind it is still a valid `GitOperations`, so carry on with it
    /// rather than taking the whole UI down.
    fn git(&self) -> MutexGuard<'_, G> {
        self.git.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Re-read branches from disk and reset selection, keeping the cursor in range.
    /// The slow parts start over in the background, exactly as at startup.
    pub fn refresh(&mut self) -> Result<()> {
        let (branches, scan) = {
            let git = self.git();
            (git.list_branches()?, git.start_scan())
        };
        self.scan = Some(scan);
        self.scanned_commits = 0;
        self.scan_failed = None;
        self.branches = branches;
        self.selected = vec![false; self.branches.len()];
        if self.cursor >= self.branches.len() {
            self.cursor = self.branches.len().saturating_sub(1);
        }
        self.clamp_offset_to_cursor(usize::MAX);
        Ok(())
    }

    // --- Navigation -------------------------------------------------------

    pub fn move_down(&mut self, n: usize) {
        if self.branches.is_empty() {
            return;
        }
        self.cursor = (self.cursor + n).min(self.branches.len() - 1);
    }

    pub fn move_up(&mut self, n: usize) {
        self.cursor = self.cursor.saturating_sub(n);
    }

    /// Keep `offset` such that the cursor stays within the visible window of
    /// `view_height` rows. Called by the renderer once it knows the area height.
    pub fn clamp_offset_to_cursor(&mut self, view_height: usize) {
        if view_height == 0 {
            return;
        }
        if self.cursor < self.offset {
            self.offset = self.cursor;
        } else if self.cursor >= self.offset + view_height {
            self.offset = self.cursor + 1 - view_height;
        }
        // Don't leave blank space at the bottom when the list shrank.
        let max_offset = self.branches.len().saturating_sub(view_height);
        if self.offset > max_offset {
            self.offset = max_offset;
        }
    }

    // --- Selection --------------------------------------------------------

    /// Toggle selection on the branch under the cursor. HEAD/blocked branches
    /// cannot be selected.
    pub fn toggle_selection(&mut self) {
        if let Some(b) = self.branches.get(self.cursor) {
            if b.is_blocked() {
                self.status = format!("'{}' is the current branch and can't be deleted", b.name);
                return;
            }
            self.selected[self.cursor] = !self.selected[self.cursor];
        }
    }

    /// The indices the next delete will act on: explicitly selected branches, or —
    /// if nothing is selected — the branch under the cursor (when deletable).
    fn target_indices(&self) -> Vec<usize> {
        let explicit: Vec<usize> = self
            .selected
            .iter()
            .enumerate()
            .filter(|(_, &s)| s)
            .map(|(i, _)| i)
            .collect();
        if !explicit.is_empty() {
            return explicit;
        }
        match self.branches.get(self.cursor) {
            Some(b) if !b.is_blocked() => vec![self.cursor],
            _ => Vec::new(),
        }
    }

    // --- Switch flow ------------------------------------------------------

    /// Triggered by `Enter` or `s`. Switches to the branch under the cursor —
    /// selection is ignored, since only one branch can be checked out at a time.
    ///
    /// Switching is the end of a session: once it succeeds the tool exits, leaving
    /// the shell on the branch that was asked for. A switch that does not happen
    /// stays put instead, so the reason is still on screen.
    ///
    /// Three cases:
    /// - it is already HEAD → nothing to do, and nothing to leave for;
    /// - it is checked out in a linked worktree → git forbids a second checkout, so
    ///   we record the worktree path and quit, letting the shell wrapper `cd` there;
    /// - otherwise → check it out here and quit.
    pub fn switch_branch(&mut self) -> Result<()> {
        let Some(b) = self.branches.get(self.cursor) else {
            self.status = "no branch to switch to".into();
            return Ok(());
        };

        if b.is_head {
            self.status = format!("already on '{}'", b.name);
            return Ok(());
        }

        if let Some(path) = b.worktree.clone() {
            self.status = format!("'{}' is checked out in {}", b.name, path.display());
            self.switch_to_worktree = Some(path);
            self.should_quit = true;
            return Ok(());
        }

        let name = b.name.clone();
        let result = self.git().switch_branch(&name);
        match result {
            Ok(()) => {
                self.status = format!("switched to '{name}'");
                self.switched_to = Some(name);
                self.should_quit = true;
            }
            // A refused checkout — uncommitted work in the way, most often — is
            // the one case where staying matters: quitting would wipe the
            // explanation off the screen along with the alternate screen.
            Err(e) => self.status = format!("could not switch to '{name}': {e}"),
        }
        Ok(())
    }

    // --- Delete flow ------------------------------------------------------

    /// Triggered by `d`. Deletes everything safe immediately; if anything needs
    /// force or worktree removal, stash it in a `PendingDelete` and switch to the
    /// confirmation modal. Returns without prompting if nothing is left over.
    pub fn request_delete(&mut self) -> Result<()> {
        let targets = self.target_indices();
        if targets.is_empty() {
            self.status = "nothing to delete (select branches with Space)".into();
            return Ok(());
        }

        // Deleting turns on merged status: merged branches go immediately, the
        // rest need confirming. Rather than guess while the scan is still
        // running, say so and let the user press `d` again in a moment.
        let unknown = targets.iter().any(|&i| {
            let b = &self.branches[i];
            !b.is_blocked() && b.worktree.is_none() && b.is_merged.is_none()
        });
        if unknown && self.scan_failed.is_none() {
            self.status = "still working out which branches are merged — one moment".into();
            return Ok(());
        }

        let mut safe = Vec::new();
        let mut force = Vec::new();
        let mut worktree = Vec::new();
        let mut blocked = 0;

        for i in targets {
            let b = &self.branches[i];
            if b.is_blocked() {
                blocked += 1;
            } else if b.worktree.is_some() {
                worktree.push(i);
            } else if b.is_merged == Some(true) {
                safe.push(i);
            } else {
                // Unmerged, or unknown because the scan failed: either way this
                // goes through confirmation rather than being deleted outright.
                force.push(i);
            }
        }

        // Delete the safe ones right away.
        let mut deleted = 0;
        let mut errors = Vec::new();
        for &i in &safe {
            let name = self.branches[i].name.clone();
            let result = self.git().delete_branch(&name);
            match result {
                Ok(()) => deleted += 1,
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        }

        if force.is_empty() && worktree.is_empty() {
            self.finish_delete(deleted, blocked, errors)?;
        } else {
            // Remaining unsafe work needs confirmation.
            if deleted > 0 {
                self.status = format!("deleted {deleted} merged branch(es); confirming the rest…");
            }
            self.mode = Mode::Confirm(PendingDelete { force, worktree });
        }
        Ok(())
    }

    /// User answered `y` in the confirmation modal: force-delete the unmerged ones
    /// and remove worktrees (then delete those branches).
    pub fn confirm_delete(&mut self) -> Result<()> {
        let pending = match std::mem::replace(&mut self.mode, Mode::Browsing) {
            Mode::Confirm(p) => p,
            other => {
                self.mode = other;
                return Ok(());
            }
        };

        let mut jobs: Vec<Job> = Vec::new();
        for &i in &pending.force {
            jobs.push(Job {
                name: self.branches[i].name.clone(),
                worktree: None,
            });
        }
        for &i in &pending.worktree {
            jobs.push(Job {
                name: self.branches[i].name.clone(),
                worktree: self.branches[i].worktree.clone(),
            });
        }
        if jobs.is_empty() {
            return self.finish_delete(0, 0, Vec::new());
        }

        let total = jobs.len();
        let current = jobs[0].name.clone();
        let removing_worktree = jobs[0].worktree.is_some();

        // The work runs on a worker thread so the event loop keeps redrawing:
        // `git worktree remove` deletes an entire directory tree, which on a large
        // checkout takes long enough that a frozen screen looks like a hang.
        let (tx, rx) = mpsc::channel();
        let git = Arc::clone(&self.git);
        thread::spawn(move || {
            for job in jobs {
                let started = Progress::Started {
                    name: job.name.clone(),
                    worktree: job.worktree.is_some(),
                };
                if tx.send(started).is_err() {
                    return; // UI is gone; nothing left to report to
                }
                let result = {
                    let git = git.lock().unwrap_or_else(|e| e.into_inner());
                    match &job.worktree {
                        Some(path) => git.remove_worktree_and_branch(&job.name, path),
                        None => git.delete_branch(&job.name),
                    }
                };
                let failure = result.err().map(|e| format!("{}: {e}", job.name));
                if tx.send(Progress::Finished(failure)).is_err() {
                    return;
                }
            }
            // Dropping `tx` here is what tells the UI the batch is over.
        });

        self.mode = Mode::Working(Working {
            rx,
            current,
            removing_worktree,
            done: 0,
            total,
            frame: 0,
            deleted: 0,
            errors: Vec::new(),
        });
        Ok(())
    }

    /// Kick off the version check on a background thread. The UI never waits on
    /// it: a slow or unreachable network must not delay the branch list, and a
    /// failed check simply never reports anything.
    pub fn start_update_check(&mut self) {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            if let Ok(update::Status::Available(v)) = update::check() {
                let _ = tx.send(v);
            }
        });
        self.update_check = Some(rx);
    }

    /// Ask before installing. Nothing is downloaded until the user says yes.
    pub fn request_update(&mut self) {
        match &self.update {
            UpdateState::Available(v) => self.mode = Mode::ConfirmUpdate(v.clone()),
            UpdateState::Idle => {
                self.status = format!("no update available (v{})", update::CURRENT)
            }
        }
    }

    /// The user answered `y` to the update prompt.
    pub fn confirm_update(&mut self) {
        let version = match std::mem::replace(&mut self.mode, Mode::Browsing) {
            Mode::ConfirmUpdate(v) => v,
            other => {
                self.mode = other;
                return;
            }
        };

        let (tx, rx) = mpsc::channel();
        let target = version.clone();
        thread::spawn(move || {
            let report = tx.clone();
            let progress = move |step: &str| {
                let _ = report.send(UpdateStep::Step(step.to_string()));
            };
            let outcome = update::install(&target, &progress).map_err(|e| e.to_string());
            let _ = tx.send(UpdateStep::Done(outcome));
        });

        self.mode = Mode::Updating(Updating {
            rx,
            version,
            step: "starting".into(),
            frame: 0,
        });
    }

    /// The user declined the update prompt.
    pub fn cancel_update(&mut self) {
        self.mode = Mode::Browsing;
        self.status = "update skipped".into();
    }

    /// True while worktrees and merged status are still being worked out.
    pub fn is_scanning(&self) -> bool {
        self.scan.is_some()
    }

    /// Take in whatever the background scan has worked out. Each update is
    /// applied to the rows already on screen, so the list fills in rather than
    /// appearing all at once.
    fn poll_scan(&mut self) {
        let Some(rx) = &self.scan else { return };
        loop {
            match rx.try_recv() {
                Ok(ScanUpdate::Worktrees(map)) => {
                    for b in &mut self.branches {
                        b.worktree = map.get(&b.name).cloned();
                    }
                }
                Ok(ScanUpdate::Progress(n)) => self.scanned_commits = n,
                Ok(ScanUpdate::Resolved(batch)) => {
                    // Answers arrive in batches as the walk passes each branch's
                    // date, so the column fills in rather than flipping at the end.
                    for (name, merged) in batch {
                        if let Some(b) = self.branches.iter_mut().find(|b| b.name == name) {
                            b.is_merged = Some(merged);
                        }
                    }
                }
                Ok(ScanUpdate::Done) => {
                    // Anything the scan never spoke about is not merged.
                    for b in &mut self.branches {
                        b.is_merged.get_or_insert(false);
                    }
                    self.scan = None;
                    return;
                }
                Ok(ScanUpdate::Failed(e)) => {
                    self.scan_failed = Some(e);
                    self.scan = None;
                    return;
                }
                Err(TryRecvError::Empty) => return,
                // The thread ended without a verdict; treat it as a failure
                // rather than waiting for something that is never coming.
                Err(TryRecvError::Disconnected) => {
                    if self.scan_failed.is_none() {
                        self.scan_failed = Some("the scan stopped unexpectedly".into());
                    }
                    self.scan = None;
                    return;
                }
            }
        }
    }

    /// Absorb whatever the update check and the updater thread have reported.
    fn poll_update(&mut self) {
        if let Some(rx) = &self.update_check {
            match rx.try_recv() {
                Ok(version) => {
                    self.update = UpdateState::Available(version);
                    self.update_check = None;
                }
                Err(TryRecvError::Disconnected) => self.update_check = None,
                Err(TryRecvError::Empty) => {}
            }
        }

        let finished = match &mut self.mode {
            Mode::Updating(u) => {
                u.frame = u.frame.wrapping_add(1);
                loop {
                    match u.rx.try_recv() {
                        Ok(UpdateStep::Step(step)) => u.step = step,
                        Ok(UpdateStep::Done(outcome)) => break Some(outcome),
                        Err(TryRecvError::Empty) => break None,
                        // The thread died without reporting; treat it as a failure
                        // rather than leaving a spinner up forever.
                        Err(TryRecvError::Disconnected) => {
                            break Some(Err("the updater stopped unexpectedly".into()))
                        }
                    }
                }
            }
            _ => return,
        };

        let Some(outcome) = finished else { return };
        let version = match std::mem::replace(&mut self.mode, Mode::Browsing) {
            Mode::Updating(u) => u.version,
            _ => return,
        };
        self.status = match outcome {
            // The running process keeps the old image until it exits, so say so
            // rather than letting someone wonder why nothing changed.
            Ok(()) => {
                self.update = UpdateState::Idle;
                format!("updated to {version} — restart to use it")
            }
            Err(e) => format!("update failed: {e}"),
        };
    }

    /// Called once per event-loop iteration. Advances the spinner, absorbs whatever
    /// the worker has reported, and finishes the batch when the worker hangs up.
    /// A no-op unless a delete batch is running.
    pub fn tick(&mut self) -> Result<()> {
        self.poll_scan();
        self.poll_update();
        let worker_done = match &mut self.mode {
            Mode::Working(w) => {
                w.frame = w.frame.wrapping_add(1);
                loop {
                    match w.rx.try_recv() {
                        Ok(Progress::Started { name, worktree }) => {
                            w.current = name;
                            w.removing_worktree = worktree;
                        }
                        Ok(Progress::Finished(failure)) => {
                            w.done += 1;
                            match failure {
                                Some(e) => w.errors.push(e),
                                None => w.deleted += 1,
                            }
                        }
                        Err(TryRecvError::Empty) => break false,
                        Err(TryRecvError::Disconnected) => break true,
                    }
                }
            }
            _ => return Ok(()),
        };

        if !worker_done {
            return Ok(());
        }
        match std::mem::replace(&mut self.mode, Mode::Browsing) {
            Mode::Working(w) => self.finish_delete(w.deleted, 0, w.errors),
            _ => Ok(()),
        }
    }

    /// How long the event loop should wait for a key before redrawing. Short while
    /// the spinner is running so it animates; relaxed otherwise.
    pub fn poll_interval(&self) -> Duration {
        match self.mode {
            Mode::Working(_) | Mode::Updating(_) => Duration::from_millis(80),
            _ if self.is_scanning() => Duration::from_millis(80),
            _ => Duration::from_millis(200),
        }
    }

    /// Block until a running delete batch finishes, applying its results.
    #[cfg(test)]
    fn wait_for_work(&mut self) -> Result<()> {
        while matches!(self.mode, Mode::Working(_)) {
            self.tick()?;
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    /// User answered `n`/Esc in the modal.
    pub fn cancel_confirm(&mut self) {
        self.mode = Mode::Browsing;
        self.status = "cancelled".into();
    }

    fn finish_delete(&mut self, deleted: usize, blocked: usize, errors: Vec<String>) -> Result<()> {
        self.refresh()?;
        let mut parts = vec![format!("deleted {deleted} branch(es)")];
        if blocked > 0 {
            parts.push(format!("{blocked} skipped (current branch)"));
        }
        if !errors.is_empty() {
            parts.push(format!("{} error(s): {}", errors.len(), errors.join("; ")));
        }
        self.status = parts.join(" — ");
        Ok(())
    }
}

/// Map a key press to an action. Lives here rather than in `main.rs` so the
/// bindings themselves are covered by tests — `main.rs` keeps only the
/// terminal and event-loop plumbing.
pub fn handle_key<G: GitOperations + Send + 'static>(
    app: &mut App<G>,
    code: KeyCode,
    mods: KeyModifiers,
) -> Result<()> {
    // The page step is approximate; the renderer re-clamps the offset to keep the
    // cursor visible regardless of exact terminal height.
    const PAGE: usize = 10;

    match &app.mode {
        Mode::Confirm(_) => match code {
            KeyCode::Char('y') | KeyCode::Char('Y') => app.confirm_delete()?,
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => app.cancel_confirm(),
            _ => {}
        },
        Mode::ConfirmUpdate(_) => match code {
            KeyCode::Char('y') | KeyCode::Char('Y') => app.confirm_update(),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => app.cancel_update(),
            _ => {}
        },
        // Downloading and swapping the binary: same rule as a delete batch.
        Mode::Updating(_) => {
            if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
                app.should_quit = true;
            }
        }
        // A delete batch is running. Keys are swallowed rather than queued against a
        // branch list that is about to change under them — except Ctrl-C, which stays
        // an escape hatch: if git wedges on a huge worktree the user is otherwise
        // trapped. Quitting abandons the worker mid-removal, so `git worktree prune`
        // may be needed afterwards; being unable to leave at all is worse.
        Mode::Working(_) => {
            if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
                app.should_quit = true;
            }
        }
        Mode::Browsing => match code {
            KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
            KeyCode::Char('c') if mods.contains(KeyModifiers::CONTROL) => app.should_quit = true,
            KeyCode::Up | KeyCode::Char('k') => app.move_up(1),
            KeyCode::Down | KeyCode::Char('j') => app.move_down(1),
            KeyCode::PageUp => app.move_up(PAGE),
            KeyCode::PageDown => app.move_down(PAGE),
            KeyCode::Home => app.move_up(usize::MAX),
            KeyCode::End => app.move_down(usize::MAX),
            KeyCode::Char(' ') => app.toggle_selection(),
            // Enter is the default action, and switching — not deleting — is what
            // that should mean. `s` stays as an alias.
            KeyCode::Enter | KeyCode::Char('s') => app.switch_branch()?,
            KeyCode::Char('d') => app.request_delete()?,
            KeyCode::Char('r') => app.refresh()?,
            KeyCode::Char('u') => app.request_update(),
            _ => {}
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    /// In-memory `GitOperations` mock. Holds a mutable branch list so that a delete
    /// followed by `refresh()` reflects the new state, exactly like the real repo.
    /// Records every delete/worktree-removal call for assertions, and can be told to
    /// fail deletion of specific branches to exercise error reporting.
    struct MockGit {
        branches: RefCell<Vec<BranchInfo>>,
        deleted: RefCell<Vec<String>>,
        worktrees_removed: RefCell<Vec<String>>,
        switched: RefCell<Vec<String>>,
        fail_on: Vec<String>,
        /// When set, every delete blocks until the test sends on the paired
        /// sender — the only way to observe a batch while it is still running.
        gate: Option<Receiver<()>>,
        /// When set, `start_scan` hands back a channel that stays open and
        /// silent, so a test can look at the app mid-scan.
        withhold_scan: bool,
        /// Keeps those senders alive; dropping one would end the scan.
        held_scans: RefCell<Vec<mpsc::Sender<ScanUpdate>>>,
    }

    impl MockGit {
        fn new(branches: Vec<BranchInfo>) -> Self {
            Self {
                branches: RefCell::new(branches),
                deleted: RefCell::new(Vec::new()),
                worktrees_removed: RefCell::new(Vec::new()),
                switched: RefCell::new(Vec::new()),
                fail_on: Vec::new(),
                gate: None,
                withhold_scan: false,
                held_scans: RefCell::new(Vec::new()),
            }
        }

        /// Hand back a scan that never reports, leaving merged status unknown.
        fn scan_withheld(mut self) -> Self {
            self.withhold_scan = true;
            self
        }

        /// Hold every delete until the returned sender is used.
        fn gated(&mut self) -> mpsc::Sender<()> {
            let (tx, rx) = mpsc::channel();
            self.gate = Some(rx);
            tx
        }

        fn wait_at_gate(&self) {
            if let Some(gate) = &self.gate {
                let _ = gate.recv();
            }
        }

        fn failing_on(mut self, names: &[&str]) -> Self {
            self.fail_on = names.iter().map(|s| s.to_string()).collect();
            self
        }

        fn remove_branch(&self, name: &str) {
            self.branches.borrow_mut().retain(|b| b.name != name);
        }

        /// Move the HEAD flag onto `name`, as a real checkout would.
        fn move_head(&self, name: &str) {
            for b in self.branches.borrow_mut().iter_mut() {
                b.is_head = b.name == name;
            }
        }
    }

    impl GitOperations for MockGit {
        /// Like the real one: names and HEAD only. Worktrees and merged status
        /// are the scan's job, so tests exercise the same two-stage path the
        /// application does.
        fn list_branches(&self) -> Result<Vec<BranchInfo>> {
            Ok(self
                .branches
                .borrow()
                .iter()
                .map(|b| BranchInfo {
                    worktree: None,
                    is_merged: None,
                    ..b.clone()
                })
                .collect())
        }
        fn start_scan(&self) -> Receiver<ScanUpdate> {
            let (tx, rx) = mpsc::channel();
            if self.withhold_scan {
                self.held_scans.borrow_mut().push(tx);
                return rx;
            }
            let branches = self.branches.borrow();
            let worktrees = branches
                .iter()
                .filter_map(|b| b.worktree.clone().map(|p| (b.name.clone(), p)))
                .collect();
            let merged: Vec<(String, bool)> = branches
                .iter()
                .map(|b| (b.name.clone(), b.is_merged == Some(true)))
                .collect();
            let _ = tx.send(ScanUpdate::Worktrees(worktrees));
            let _ = tx.send(ScanUpdate::Resolved(merged));
            let _ = tx.send(ScanUpdate::Done);
            rx
        }
        fn delete_branch(&self, name: &str) -> Result<()> {
            self.wait_at_gate();
            if self.fail_on.iter().any(|n| n == name) {
                return Err(anyhow!("simulated failure"));
            }
            self.deleted.borrow_mut().push(name.to_string());
            self.remove_branch(name);
            Ok(())
        }
        fn remove_worktree_and_branch(&self, name: &str, _path: &Path) -> Result<()> {
            self.wait_at_gate();
            if self.fail_on.iter().any(|n| n == name) {
                return Err(anyhow!("simulated failure"));
            }
            self.worktrees_removed.borrow_mut().push(name.to_string());
            self.deleted.borrow_mut().push(name.to_string());
            self.remove_branch(name);
            Ok(())
        }
        fn switch_branch(&self, name: &str) -> Result<()> {
            if self.fail_on.iter().any(|n| n == name) {
                return Err(anyhow!("simulated failure"));
            }
            self.switched.borrow_mut().push(name.to_string());
            self.move_head(name);
            Ok(())
        }
    }

    // --- Builders ---------------------------------------------------------

    fn branch(name: &str) -> BranchInfo {
        BranchInfo {
            name: name.to_string(),
            is_head: false,
            is_merged: Some(true),
            worktree: None,
        }
    }
    fn head(name: &str) -> BranchInfo {
        BranchInfo {
            is_head: true,
            ..branch(name)
        }
    }
    fn unmerged(name: &str) -> BranchInfo {
        BranchInfo {
            is_merged: Some(false),
            ..branch(name)
        }
    }
    fn worktree(name: &str, path: &str) -> BranchInfo {
        BranchInfo {
            worktree: Some(PathBuf::from(path)),
            ..branch(name)
        }
    }

    /// The mock behind the shared handle, for asserting on what git was asked to do.
    fn g(app: &App<MockGit>) -> MutexGuard<'_, MockGit> {
        app.git.lock().unwrap()
    }

    /// An app that has had one pass of the event loop, so the background scan's
    /// results are in — which is the state any key press meets in practice.
    fn app_with(branches: Vec<BranchInfo>) -> App<MockGit> {
        let mut app = App::new(MockGit::new(branches)).unwrap();
        app.tick().unwrap();
        app
    }

    // --- Key bindings -----------------------------------------------------
    //
    // These cover the mapping itself, not just the actions behind it: the point
    // of moving delete off Enter is that Enter must not delete, and only a test
    // at this level catches that regressing.

    fn press(app: &mut App<MockGit>, code: KeyCode) {
        handle_key(app, code, KeyModifiers::NONE).unwrap();
    }

    #[test]
    fn enter_switches_and_never_deletes() {
        let mut app = app_with(vec![head("main"), branch("a")]);
        app.cursor = 1;
        press(&mut app, KeyCode::Enter);
        assert_eq!(*g(&app).switched.borrow(), vec!["a"], "Enter switches");
        assert!(
            g(&app).deleted.borrow().is_empty(),
            "Enter must never delete"
        );
        assert_eq!(app.branches.len(), 2, "nothing removed");
    }

    // --- Working (the spinner while a batch runs) -------------------------
    //
    // Deleting happens on a worker thread so the UI can animate. These pin the
    // part that is easy to get wrong: that the work still actually happens, and
    // that the modal state in between behaves.

    /// Puts `app` into a running batch that is blocked until the returned sender
    /// is used: one unmerged branch, selected, confirmed.
    fn start_gated_delete(app: &mut App<MockGit>) -> mpsc::Sender<()> {
        app.selected = vec![true; app.branches.len()];
        // The gate goes up only after `request_delete`: the merged branches it
        // deletes inline run on this thread, and gating those would deadlock.
        app.request_delete().unwrap();
        let release = app.git.lock().unwrap().gated();
        app.confirm_delete().unwrap();
        release
    }

    #[test]
    fn y_starts_the_work_and_the_work_completes() {
        let mut app = app_with(vec![unmerged("danger")]);
        let release = start_gated_delete(&mut app);

        assert!(
            matches!(app.mode, Mode::Working(_)),
            "confirming enters the working state instead of blocking the UI"
        );
        release.send(()).unwrap();
        app.wait_for_work().unwrap();

        assert_eq!(*g(&app).deleted.borrow(), vec!["danger"], "y deletes");
        assert!(
            matches!(app.mode, Mode::Browsing),
            "and returns to the list"
        );
        assert!(app.status.contains("deleted 1"), "status: {}", app.status);
    }

    #[test]
    fn the_spinner_advances_while_the_work_runs() {
        let mut app = app_with(vec![unmerged("danger")]);
        let release = start_gated_delete(&mut app);

        let frame_of = |app: &App<MockGit>| match &app.mode {
            Mode::Working(w) => w.frame,
            _ => panic!("expected to still be working"),
        };
        let before = frame_of(&app);
        app.tick().unwrap();
        app.tick().unwrap();
        assert!(
            frame_of(&app) > before,
            "the spinner has to move while git is busy — that is the whole point"
        );

        release.send(()).unwrap();
        app.wait_for_work().unwrap();
    }

    #[test]
    fn keys_do_nothing_while_the_work_runs() {
        let mut app = app_with(vec![unmerged("danger"), branch("bystander")]);
        let release = start_gated_delete(&mut app);

        for key in [KeyCode::Char('d'), KeyCode::Char('q'), KeyCode::Enter] {
            press(&mut app, key);
            assert!(
                matches!(app.mode, Mode::Working(_)),
                "{key:?} left the batch"
            );
            assert!(!app.should_quit, "{key:?} quit mid-delete");
        }

        release.send(()).unwrap();
        app.wait_for_work().unwrap();
    }

    #[test]
    fn ctrl_c_is_still_an_escape_hatch_while_working() {
        let mut app = app_with(vec![unmerged("danger")]);
        let release = start_gated_delete(&mut app);

        handle_key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).unwrap();
        assert!(app.should_quit, "Ctrl-C has to work even mid-delete");

        release.send(()).unwrap();
        app.wait_for_work().unwrap();
    }

    #[test]
    fn the_event_loop_polls_faster_while_working() {
        let mut app = app_with(vec![unmerged("danger")]);
        let idle = app.poll_interval();
        let release = start_gated_delete(&mut app);
        assert!(
            app.poll_interval() < idle,
            "a spinner needs redraws more often than an idle list does"
        );
        release.send(()).unwrap();
        app.wait_for_work().unwrap();
    }

    #[test]
    fn a_failure_in_the_worker_is_reported_not_swallowed() {
        let mut app = app_with(vec![unmerged("danger")]);
        *app.git.lock().unwrap() = MockGit::new(vec![unmerged("danger")]).failing_on(&["danger"]);
        app.selected = vec![true];
        app.request_delete().unwrap();
        app.confirm_delete().unwrap();
        app.wait_for_work().unwrap();

        assert!(app.git.lock().unwrap().deleted.borrow().is_empty());
        assert!(app.status.contains("error"), "status: {}", app.status);
        assert!(app.status.contains("danger"), "status: {}", app.status);
    }

    // --- Progressive loading ----------------------------------------------
    //
    // Resolving merged status walks the whole history, which takes tens of
    // seconds on a large repository. The list must be usable before that
    // finishes, which is what these pin.

    #[test]
    fn branches_are_listed_before_the_scan_has_answered() {
        let app = App::new(MockGit::new(vec![head("main"), branch("a")]).scan_withheld()).unwrap();

        assert_eq!(app.branches.len(), 2, "the list is on screen immediately");
        assert!(app.is_scanning(), "and the slow part is still running");
        assert!(
            app.branches.iter().all(|b| b.is_merged.is_none()),
            "merged status is not yet known, and is not guessed at"
        );
        assert!(app.branches[0].is_head, "HEAD is known from the start");
    }

    #[test]
    fn switching_works_while_the_scan_is_still_running() {
        let mut app =
            App::new(MockGit::new(vec![head("main"), branch("a")]).scan_withheld()).unwrap();
        app.cursor = 1;
        press(&mut app, KeyCode::Enter);

        assert_eq!(
            *g(&app).switched.borrow(),
            vec!["a"],
            "switching needs no merged status, so it must not wait for one"
        );
        assert!(app.should_quit);
    }

    #[test]
    fn deleting_waits_for_the_scan_rather_than_guessing() {
        let mut app =
            App::new(MockGit::new(vec![head("main"), branch("a")]).scan_withheld()).unwrap();
        app.cursor = 1;
        press(&mut app, KeyCode::Char('d'));

        assert!(
            g(&app).deleted.borrow().is_empty(),
            "a branch of unknown status must not be deleted outright"
        );
        assert!(
            matches!(app.mode, Mode::Browsing),
            "and must not be half-asked about"
        );
        assert!(app.status.contains("one moment"), "status: {}", app.status);
    }

    #[test]
    fn the_scan_fills_the_list_in_as_it_answers() {
        let mut app = App::new(MockGit::new(vec![
            head("main"),
            branch("merged-one"),
            unmerged("unmerged-one"),
            worktree("parked", "/tmp/wt"),
        ]))
        .unwrap();
        assert!(app.is_scanning());

        app.tick().unwrap();

        assert!(!app.is_scanning(), "the scan is done");
        let by_name = |n: &str| app.branches.iter().find(|b| b.name == n).unwrap().clone();
        assert_eq!(by_name("merged-one").is_merged, Some(true));
        assert_eq!(by_name("unmerged-one").is_merged, Some(false));
        assert_eq!(
            by_name("parked").worktree.as_deref(),
            Some(Path::new("/tmp/wt")),
            "worktree attachments arrive from the scan too"
        );
    }

    #[test]
    fn a_failed_scan_routes_deletes_through_confirmation_rather_than_blocking_them() {
        let mut app =
            App::new(MockGit::new(vec![head("main"), branch("a")]).scan_withheld()).unwrap();
        // The scan thread dying is reported as a failure, not waited on forever.
        app.scan = None;
        app.scan_failed = Some("boom".into());
        app.cursor = 1;
        press(&mut app, KeyCode::Char('d'));

        assert!(
            matches!(app.mode, Mode::Confirm(_)),
            "unknown status is treated as unmerged, so the user is asked"
        );
        assert!(
            g(&app).deleted.borrow().is_empty(),
            "nothing deleted without a yes"
        );
    }

    #[test]
    fn refresh_starts_the_scan_again() {
        let mut app = app_with(vec![head("main"), branch("a")]);
        assert!(!app.is_scanning());
        app.refresh().unwrap();
        assert!(
            app.is_scanning() || app.branches.iter().all(|b| b.is_merged.is_some()),
            "refresh re-runs the slow part instead of keeping stale answers"
        );
    }

    // --- Update check, prompt, and install --------------------------------

    /// Point the updater at a path that cannot exist, so a confirmed update
    /// fails locally and instantly instead of reaching GitHub.
    fn offline_update_source() -> std::sync::MutexGuard<'static, ()> {
        let guard = crate::update::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::set_var("GIBRAMA_BASE_URL", "file:///nonexistent-gbm-release");
        guard
    }

    fn wait_for_update(app: &mut App<MockGit>) {
        for _ in 0..5_000 {
            app.tick().unwrap();
            if !matches!(app.mode, Mode::Updating(_)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("the updater never finished");
    }

    #[test]
    fn u_with_nothing_available_says_so_rather_than_prompting() {
        let mut app = app_with(vec![head("main")]);
        press(&mut app, KeyCode::Char('u'));
        assert!(
            matches!(app.mode, Mode::Browsing),
            "no prompt without a release"
        );
        assert!(app.status.contains("no update"), "status: {}", app.status);
    }

    #[test]
    fn an_available_release_is_offered_and_can_be_declined() {
        let mut app = app_with(vec![head("main")]);
        app.update = UpdateState::Available("v9.9.9".into());

        press(&mut app, KeyCode::Char('u'));
        match &app.mode {
            Mode::ConfirmUpdate(v) => assert_eq!(v, "v9.9.9"),
            _ => panic!("u should ask before downloading anything"),
        }

        press(&mut app, KeyCode::Char('n'));
        assert!(matches!(app.mode, Mode::Browsing));
        assert!(app.status.contains("skipped"), "status: {}", app.status);
        assert_eq!(
            app.update,
            UpdateState::Available("v9.9.9".into()),
            "declining keeps the offer; it is not the same as being up to date"
        );
    }

    #[test]
    fn y_installs_and_a_failure_is_reported_not_swallowed() {
        let _env = offline_update_source();
        let mut app = app_with(vec![head("main")]);
        app.update = UpdateState::Available("v9.9.9".into());

        press(&mut app, KeyCode::Char('u'));
        press(&mut app, KeyCode::Char('y'));
        assert!(
            matches!(app.mode, Mode::Updating(_)),
            "y starts the install behind a spinner"
        );

        wait_for_update(&mut app);
        assert!(
            app.status.contains("update failed"),
            "a download that cannot succeed has to say so, got: {}",
            app.status
        );
        std::env::remove_var("GIBRAMA_BASE_URL");
    }

    #[test]
    fn keys_do_nothing_mid_update_except_ctrl_c() {
        let _env = offline_update_source();
        let mut app = app_with(vec![head("main"), branch("a")]);
        app.update = UpdateState::Available("v9.9.9".into());
        press(&mut app, KeyCode::Char('u'));
        press(&mut app, KeyCode::Char('y'));

        press(&mut app, KeyCode::Char('d'));
        assert!(
            g(&app).deleted.borrow().is_empty(),
            "d must not delete mid-update"
        );
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.should_quit, "q must not quit mid-update");

        handle_key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).unwrap();
        assert!(app.should_quit, "Ctrl-C stays the escape hatch");

        wait_for_update(&mut app);
        std::env::remove_var("GIBRAMA_BASE_URL");
    }

    #[test]
    fn the_update_check_never_blocks_startup() {
        // The check runs on its own thread; `start_update_check` has to return
        // immediately whatever the network is doing.
        let _env = offline_update_source();
        let mut app = app_with(vec![head("main")]);
        let before = std::time::Instant::now();
        app.start_update_check();
        assert!(
            before.elapsed() < Duration::from_millis(50),
            "starting the check took {:?}",
            before.elapsed()
        );
        assert_eq!(
            app.update,
            UpdateState::Idle,
            "nothing is claimed until it answers"
        );
        std::env::remove_var("GIBRAMA_BASE_URL");
    }

    #[test]
    fn d_deletes() {
        let mut app = app_with(vec![head("main"), branch("a")]);
        app.cursor = 1;
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(*g(&app).deleted.borrow(), vec!["a"]);
    }

    #[test]
    fn s_still_switches() {
        let mut app = app_with(vec![head("main"), branch("a")]);
        app.cursor = 1;
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(*g(&app).switched.borrow(), vec!["a"]);
        assert!(g(&app).deleted.borrow().is_empty());
    }

    #[test]
    fn space_selects_and_d_deletes_the_selection() {
        let mut app = app_with(vec![head("main"), branch("a"), branch("b")]);
        app.cursor = 2;
        press(&mut app, KeyCode::Char(' '));
        assert!(app.selected[2]);
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(*g(&app).deleted.borrow(), vec!["b"]);
    }

    #[test]
    fn in_the_modal_d_is_not_yes() {
        let mut app = app_with(vec![unmerged("danger")]);
        app.selected = vec![true];
        press(&mut app, KeyCode::Char('d'));
        assert!(
            matches!(app.mode, Mode::Confirm(_)),
            "unmerged needs confirming"
        );
        press(&mut app, KeyCode::Char('d'));
        assert!(g(&app).deleted.borrow().is_empty(), "d must not confirm");
        press(&mut app, KeyCode::Char('y'));
        app.wait_for_work().unwrap();
        assert_eq!(*g(&app).deleted.borrow(), vec!["danger"]);
    }

    #[test]
    fn q_quits() {
        let mut app = app_with(vec![branch("a")]);
        press(&mut app, KeyCode::Char('q'));
        assert!(app.should_quit);
    }

    // --- Navigation -------------------------------------------------------

    #[test]
    fn move_down_and_up_clamp_at_bounds() {
        let mut app = app_with(vec![branch("a"), branch("b"), branch("c")]);
        assert_eq!(app.cursor, 0);
        app.move_up(1); // already at top
        assert_eq!(app.cursor, 0);
        app.move_down(10); // past the end
        assert_eq!(app.cursor, 2);
        app.move_up(1);
        assert_eq!(app.cursor, 1);
    }

    #[test]
    fn navigation_on_empty_list_is_safe() {
        let mut app = app_with(vec![]);
        app.move_down(5);
        app.move_up(5);
        assert_eq!(app.cursor, 0);
    }

    // --- Paging / offset --------------------------------------------------

    #[test]
    fn offset_follows_cursor_below_the_viewport() {
        // 10 branches, viewport of 3 rows.
        let mut app = app_with((0..10).map(|i| branch(&format!("b{i}"))).collect());
        app.cursor = 5;
        app.clamp_offset_to_cursor(3);
        // cursor 5 must be visible in [offset, offset+3): offset = 5+1-3 = 3
        assert_eq!(app.offset, 3);
        assert!(app.cursor >= app.offset && app.cursor < app.offset + 3);
    }

    #[test]
    fn offset_follows_cursor_above_the_viewport() {
        let mut app = app_with((0..10).map(|i| branch(&format!("b{i}"))).collect());
        app.offset = 5;
        app.cursor = 2;
        app.clamp_offset_to_cursor(3);
        assert_eq!(app.offset, 2);
    }

    #[test]
    fn offset_never_leaves_blank_space_at_bottom() {
        let mut app = app_with((0..5).map(|i| branch(&format!("b{i}"))).collect());
        app.offset = 99; // nonsense large offset
        app.cursor = 4;
        app.clamp_offset_to_cursor(3);
        // max_offset = 5 - 3 = 2
        assert_eq!(app.offset, 2);
    }

    #[test]
    fn zero_height_viewport_does_not_panic() {
        let mut app = app_with(vec![branch("a")]);
        app.clamp_offset_to_cursor(0); // must be a no-op, no divide/underflow
        assert_eq!(app.offset, 0);
    }

    // --- Selection --------------------------------------------------------

    #[test]
    fn space_toggles_selection() {
        let mut app = app_with(vec![branch("a"), branch("b")]);
        app.cursor = 1;
        app.toggle_selection();
        assert!(app.selected[1]);
        app.toggle_selection();
        assert!(!app.selected[1]);
    }

    #[test]
    fn head_branch_cannot_be_selected() {
        let mut app = app_with(vec![head("main"), branch("a")]);
        app.cursor = 0;
        app.toggle_selection();
        assert!(!app.selected[0], "HEAD must not become selected");
        assert!(app.status.contains("current branch"));
    }

    // --- Switching --------------------------------------------------------

    #[test]
    fn switch_checks_out_the_branch_under_the_cursor() {
        let mut app = app_with(vec![head("main"), branch("feature")]);
        app.cursor = 1;
        app.switch_branch().unwrap();
        assert_eq!(*g(&app).switched.borrow(), vec!["feature"]);
        assert!(app.status.contains("switched to 'feature'"));
        assert!(app.switch_to_worktree.is_none());
        // Switching is the end of a session: the checkout is done, so leave.
        assert!(app.should_quit, "a successful switch exits");
        assert_eq!(app.switched_to.as_deref(), Some("feature"));
    }

    #[test]
    fn a_refused_switch_keeps_the_app_open_with_the_reason() {
        let git = MockGit::new(vec![head("main"), branch("dirty")]).failing_on(&["dirty"]);
        let mut app = App::new(git).unwrap();
        app.cursor = 1;
        app.switch_branch().unwrap();
        assert!(
            !app.should_quit,
            "quitting would take the explanation off the screen with it"
        );
        assert_eq!(app.switched_to, None);
        assert!(app.status.contains("could not switch"), "{}", app.status);
    }

    #[test]
    fn switching_to_the_branch_already_checked_out_is_not_a_reason_to_leave() {
        let mut app = app_with(vec![head("main"), branch("other")]);
        app.cursor = 0;
        app.switch_branch().unwrap();
        assert!(
            !app.should_quit,
            "nothing happened, so there is nothing to exit for"
        );
        assert_eq!(app.switched_to, None);
        assert!(app.status.contains("already on"), "{}", app.status);
    }

    #[test]
    fn enter_switches_and_exits() {
        let mut app = app_with(vec![head("main"), branch("a")]);
        app.cursor = 1;
        press(&mut app, KeyCode::Enter);
        assert_eq!(*g(&app).switched.borrow(), vec!["a"]);
        assert!(app.should_quit, "Enter is switch-and-go");
        assert_eq!(app.switched_to.as_deref(), Some("a"));
    }

    #[test]
    fn switch_ignores_selection_and_uses_the_cursor() {
        let mut app = app_with(vec![head("main"), branch("a"), branch("b")]);
        app.selected = vec![false, true, false];
        app.cursor = 2;
        app.switch_branch().unwrap();
        assert_eq!(*g(&app).switched.borrow(), vec!["b"]);
    }

    #[test]
    fn switch_to_current_branch_is_a_no_op() {
        let mut app = app_with(vec![head("main"), branch("a")]);
        app.cursor = 0;
        app.switch_branch().unwrap();
        assert!(g(&app).switched.borrow().is_empty());
        assert!(app.status.contains("already on 'main'"));
    }

    #[test]
    fn switch_to_worktree_branch_hands_back_the_path_and_quits() {
        let mut app = app_with(vec![head("main"), worktree("wt", "/tmp/wt")]);
        app.cursor = 1;
        app.switch_branch().unwrap();
        // No checkout attempted here — git allows one working tree per branch.
        assert!(g(&app).switched.borrow().is_empty());
        assert_eq!(app.switch_to_worktree, Some(PathBuf::from("/tmp/wt")));
        assert!(app.should_quit);
        assert!(app.status.contains("/tmp/wt"), "status: {}", app.status);
    }

    #[test]
    fn switch_on_empty_list_is_safe() {
        let mut app = app_with(vec![]);
        app.switch_branch().unwrap();
        assert!(g(&app).switched.borrow().is_empty());
        assert!(app.status.contains("no branch"));
    }

    #[test]
    fn failed_switch_is_reported_and_leaves_head_alone() {
        let git = MockGit::new(vec![head("main"), branch("dirty")]).failing_on(&["dirty"]);
        let mut app = App::new(git).unwrap();
        app.cursor = 1;
        app.switch_branch().unwrap();
        assert!(g(&app).switched.borrow().is_empty());
        assert!(
            app.status.contains("could not switch to 'dirty'"),
            "status: {}",
            app.status
        );
        assert!(app.branches[0].is_head, "HEAD must not move on failure");
    }

    // --- Delete partitioning ---------------------------------------------

    #[test]
    fn delete_with_no_selection_deletes_branch_under_cursor() {
        let mut app = app_with(vec![branch("a"), branch("b")]);
        app.cursor = 1;
        app.request_delete().unwrap();
        assert_eq!(*g(&app).deleted.borrow(), vec!["b"]);
        assert!(matches!(app.mode, Mode::Browsing));
    }

    #[test]
    fn delete_on_head_with_no_selection_deletes_nothing() {
        let mut app = app_with(vec![head("main")]);
        app.cursor = 0;
        app.request_delete().unwrap();
        assert!(g(&app).deleted.borrow().is_empty());
        assert!(app.status.contains("nothing to delete"));
    }

    #[test]
    fn merged_branches_delete_immediately_without_confirm() {
        let mut app = app_with(vec![branch("a"), branch("b"), branch("c")]);
        app.selected = vec![true, false, true];
        app.request_delete().unwrap();
        assert!(
            matches!(app.mode, Mode::Browsing),
            "no confirm needed for merged"
        );
        assert_eq!(*g(&app).deleted.borrow(), vec!["a", "c"]);
        // refresh ran: deleted branches gone from the list.
        assert_eq!(app.branches.len(), 1);
        assert_eq!(app.branches[0].name, "b");
    }

    #[test]
    fn unmerged_branch_requires_confirmation() {
        let mut app = app_with(vec![branch("a"), unmerged("danger")]);
        app.selected = vec![true, true];
        app.request_delete().unwrap();
        // merged "a" already deleted; unmerged "danger" parked in confirm.
        assert_eq!(*g(&app).deleted.borrow(), vec!["a"]);
        match &app.mode {
            Mode::Confirm(p) => {
                assert_eq!(p.force.len(), 1);
                assert!(p.worktree.is_empty());
            }
            _ => panic!("expected a Confirm modal"),
        }
    }

    #[test]
    fn confirm_yes_force_deletes_the_unmerged() {
        let mut app = app_with(vec![unmerged("danger")]);
        app.selected = vec![true];
        app.request_delete().unwrap();
        assert!(matches!(app.mode, Mode::Confirm(_)));
        app.confirm_delete().unwrap();
        app.wait_for_work().unwrap();
        assert_eq!(*g(&app).deleted.borrow(), vec!["danger"]);
        assert!(matches!(app.mode, Mode::Browsing));
        assert!(app.branches.is_empty());
    }

    #[test]
    fn confirm_no_cancels_and_keeps_branch() {
        let mut app = app_with(vec![unmerged("danger")]);
        app.selected = vec![true];
        app.request_delete().unwrap();
        app.cancel_confirm();
        assert!(g(&app).deleted.borrow().is_empty());
        assert!(matches!(app.mode, Mode::Browsing));
        assert!(app.status.contains("cancelled"));
    }

    #[test]
    fn worktree_branch_routes_to_confirm_and_removes_worktree_on_yes() {
        let mut app = app_with(vec![worktree("wt", "/tmp/wt")]);
        app.selected = vec![true];
        app.request_delete().unwrap();
        match &app.mode {
            Mode::Confirm(p) => {
                assert_eq!(p.worktree.len(), 1);
                assert!(p.force.is_empty());
            }
            _ => panic!("expected confirm for worktree branch"),
        }
        app.confirm_delete().unwrap();
        app.wait_for_work().unwrap();
        assert_eq!(*g(&app).worktrees_removed.borrow(), vec!["wt"]);
        assert_eq!(*g(&app).deleted.borrow(), vec!["wt"]);
    }

    #[test]
    fn mixed_batch_partitions_into_safe_force_and_worktree() {
        let mut app = app_with(vec![
            head("main"),
            branch("merged"),
            unmerged("force-me"),
            worktree("wt", "/tmp/wt"),
        ]);
        // select everything (HEAD selection is ignored by request_delete anyway)
        app.selected = vec![true, true, true, true];
        app.request_delete().unwrap();
        // safe one deleted now
        assert_eq!(*g(&app).deleted.borrow(), vec!["merged"]);
        match &app.mode {
            Mode::Confirm(p) => {
                assert_eq!(p.force.len(), 1);
                assert_eq!(p.worktree.len(), 1);
            }
            _ => panic!("expected confirm"),
        }
    }

    #[test]
    fn delete_errors_are_reported_in_status() {
        let git = MockGit::new(vec![branch("a"), branch("b")]).failing_on(&["b"]);
        let mut app = App::new(git).unwrap();
        app.tick().unwrap(); // let the scan's merged status land
        app.selected = vec![true, true];
        app.request_delete().unwrap();
        // "a" deleted, "b" failed.
        assert_eq!(*g(&app).deleted.borrow(), vec!["a"]);
        assert!(app.status.contains("error"), "status: {}", app.status);
    }

    #[test]
    fn refresh_clears_selection_and_clamps_cursor() {
        let mut app = app_with(vec![branch("a"), branch("b"), branch("c")]);
        app.cursor = 2;
        app.selected = vec![true, true, true];
        // shrink the underlying repo to a single branch, then refresh.
        *g(&app).branches.borrow_mut() = vec![branch("only")];
        app.refresh().unwrap();
        assert_eq!(app.branches.len(), 1);
        assert_eq!(app.cursor, 0);
        assert!(app.selected.iter().all(|&s| !s));
    }
}
