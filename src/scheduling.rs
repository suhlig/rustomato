use super::hooks::{self, HookContext, HookEvent};
use super::persistence::{PersistenceError, Repository};
use super::{Annotation, InterruptLog, InterruptionKind, Kind, Schedulable, SqlUuid, Status};
use indicatif::{ProgressBar, ProgressStyle};
use std::fmt;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

/// Sessions shorter than this (elapsed wall-clock seconds) are considered a
/// user error and are removed from the database instead of being recorded.
pub const MIN_RECORDED_SESSION_SECS: i64 = 120;

/// Auto-selected break duration in minutes for the given number of consecutive
/// finished pomodori.
pub fn auto_break_minutes(consecutive_pomodoros: i64) -> i64 {
    if consecutive_pomodoros > 0 && consecutive_pomodoros % 4 == 0 {
        15
    } else {
        5
    }
}

static CTRLC_INIT: Once = Once::new();
static CTRLC_PRESSED: AtomicBool = AtomicBool::new(false);

/// Install the single Ctrl-C handler for the process lifetime.
fn init_ctrlc_handler() {
    CTRLC_INIT.call_once(|| {
        ctrlc::set_handler(|| {
            CTRLC_PRESSED.store(true, Ordering::SeqCst);
        })
        .expect("Error setting Ctrl-C handler");
    });
}

pub struct Scheduler {
    repo: Repository,
    root: PathBuf,
    verbose: bool,
    no_hooks: bool,
}

#[derive(PartialEq, Eq, Clone, Debug)]
pub enum SchedulingError {
    ExecutionError(String),
    AlreadyRunning(u32),
    HookRejected,
    NoActiveSchedulable,
    NothingToAnnotate,
    NothingToCancel,
    CannotResolveTarget(String),
    TooShort,
}

impl fmt::Display for SchedulingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SchedulingError::ExecutionError(msg) => write!(f, "{}", msg),
            SchedulingError::AlreadyRunning(pid) => {
                write!(
                    f,
                    "another pomodoro or break is already running (pid {}). Wait for it to end, cancel it, or use --force",
                    pid
                )
            }
            SchedulingError::HookRejected => {
                write!(f, "a before-hook rejected the operation")
            }
            SchedulingError::NoActiveSchedulable => {
                write!(f, "nothing active to interrupt")
            }

            SchedulingError::NothingToAnnotate => {
                write!(f, "nothing active or previously done to annotate")
            }
            SchedulingError::CannotResolveTarget(msg) => {
                write!(f, "{}", msg)
            }
            SchedulingError::NothingToCancel => {
                write!(f, "nothing active to cancel")
            }
            SchedulingError::TooShort => {
                write!(
                    f,
                    "session lasted less than {} minutes; not recorded",
                    MIN_RECORDED_SESSION_SECS / 60
                )
            }
        }
    }
}

impl Scheduler {
    pub fn new(repo: Repository, root: PathBuf, verbose: bool, no_hooks: bool) -> Self {
        Self {
            repo,
            root,
            verbose,
            no_hooks,
        }
    }

    /// Run a hook, optionally modifying the `HookContext` before execution.
    fn run_hook_with(
        &self,
        event: HookEvent,
        schedulable: &Schedulable,
        modify: impl FnOnce(&mut HookContext),
    ) -> Result<(), SchedulingError> {
        let mut ctx = HookContext::from_schedulable(&self.root, schedulable, self.verbose);
        modify(&mut ctx);
        hooks::run_hook(event, &ctx, self.no_hooks).map_err(|e| {
            eprintln!("Error: Hook {} failed: {}", event, e);
            SchedulingError::HookRejected
        })
    }

    /// Convenience wrapper to run a hook without extra context.
    fn run_hook(&self, event: HookEvent, schedulable: &Schedulable) -> Result<(), SchedulingError> {
        self.run_hook_with(event, schedulable, |_| {})
    }

    /// Run an after-hook, optionally modifying the `HookContext`. Failures are only logged.
    fn run_hook_after_with(
        &self,
        event: HookEvent,
        schedulable: &Schedulable,
        modify: impl FnOnce(&mut HookContext),
    ) {
        if let Err(e) = self.run_hook_with(event, schedulable, modify)
            && self.verbose
        {
            eprintln!("Warning: after-hook {} reported: {}", event, e);
        }
    }

    /// Convenience wrapper to run an after-hook without extra context.
    fn run_hook_after(&self, event: HookEvent, schedulable: &Schedulable) {
        self.run_hook_after_with(event, schedulable, |_| {});
    }

    /// Log an externally completed schedulable (pomodoro or break).
    pub fn log(&self, schedulable: &Schedulable) -> Result<Schedulable, SchedulingError> {
        let (before, after) = match schedulable.kind {
            Kind::Pomodoro => (HookEvent::BeforeLogPomodoro, HookEvent::AfterLogPomodoro),
            Kind::Break => (HookEvent::BeforeLogBreak, HookEvent::AfterLogBreak),
        };

        self.run_hook(before, schedulable)?;

        let saved = self
            .repo
            .save_external_finished(schedulable)
            .map_err(map_exec_err)?;

        self.run_hook_after(after, &saved);

        Ok(saved)
    }

    /// Common implementation for recording an interruption.
    fn interrupt_inner(
        &self,
        kind: InterruptionKind,
        target: &Schedulable,
    ) -> Result<Schedulable, SchedulingError> {
        // Run before-interrupt hook
        self.run_hook_with(HookEvent::BeforeInterruptPomodoro, target, |ctx| {
            ctx.interrupt_kind = Some(kind.as_str().to_string());
        })?;

        // Increment the counter
        let updated = self
            .repo
            .record_interrupt(target.uuid)
            .map_err(map_exec_err)?;

        // Save to interrupt log
        let interrupt_log = InterruptLog {
            uuid: SqlUuid::default(),
            schedulable_uuid: target.uuid,
            kind,
            created_at: crate::now(),
        };
        self.repo
            .save_interrupt(&interrupt_log)
            .map_err(map_exec_err)?;

        // Run after-interrupt hook
        self.run_hook_after_with(HookEvent::AfterInterruptPomodoro, &updated, |ctx| {
            ctx.interrupt_kind = Some(kind.as_str().to_string());
        });

        Ok(updated)
    }

    /// Record an interruption. Uses the unified target resolution:
    /// tries the active pomodoro first (`0`), then falls back to
    /// the most recent pomodoro (`-1`).
    pub fn interrupt(&self, kind: InterruptionKind) -> Result<Schedulable, SchedulingError> {
        let target = resolve_target(&self.repo, "0", Some(Kind::Pomodoro))
            .or_else(|_| resolve_target(&self.repo, "-1", Some(Kind::Pomodoro)))?;

        self.interrupt_inner(kind, &target)
    }

    /// Record an interruption on a specific target (resolved via `--target`).
    pub fn interrupt_target(
        &self,
        kind: InterruptionKind,
        raw_target: &str,
    ) -> Result<Schedulable, SchedulingError> {
        let target = resolve_target(&self.repo, raw_target, Some(Kind::Pomodoro))?;

        if target.kind != Kind::Pomodoro {
            return Err(SchedulingError::CannotResolveTarget(format!(
                "'{}' is a break; interruptions can only be recorded on pomodori",
                raw_target
            )));
        }

        self.interrupt_inner(kind, &target)
    }

    /// Cancel the given pomodoro: clears `finished_at`, sets `cancelled_at`,
    /// runs the before/after-cancel hooks and persists.
    fn cancel_pomodoro(&self, schedulable: &mut Schedulable) -> Result<(), SchedulingError> {
        self.run_hook(HookEvent::BeforeCancelPomodoro, schedulable)?;
        schedulable.cancelled_at = crate::now();
        schedulable.finished_at = 0;
        self.repo.save(schedulable).map_err(map_exec_err)?;
        self.run_hook_after(HookEvent::AfterCancelPomodoro, schedulable);
        Ok(())
    }

    /// Finish the given schedulable: clears `cancelled_at`, sets `finished_at`,
    /// runs the before/after-finish hooks and persists.
    fn finish(&self, schedulable: &mut Schedulable) -> Result<(), SchedulingError> {
        let event = match schedulable.kind {
            Kind::Pomodoro => HookEvent::BeforeFinishPomodoro,
            Kind::Break => HookEvent::BeforeFinishBreak,
        };
        self.run_hook(event, schedulable)?;

        schedulable.finished_at = crate::now();
        schedulable.cancelled_at = 0;
        self.repo.save(schedulable).map_err(map_exec_err)?;

        let after_event = match schedulable.kind {
            Kind::Pomodoro => HookEvent::AfterFinishPomodoro,
            Kind::Break => HookEvent::AfterFinishBreak,
        };
        self.run_hook_after(after_event, schedulable);
        Ok(())
    }

    /// Close out a schedulable — cancel pomodoro, finish break.
    /// Runs before/after hooks and persists.
    fn close_out(&self, schedulable: &mut Schedulable) -> Result<(), SchedulingError> {
        match schedulable.kind {
            Kind::Pomodoro => self.cancel_pomodoro(schedulable),
            Kind::Break => self.finish(schedulable),
        }
    }

    /// Cancel the currently active schedulable.
    /// Pomodoro → cancel (cancelled_at). Break → finish (finished_at).
    /// Returns `NothingToCancel` if nothing is active.
    pub fn cancel(&self) -> Result<Schedulable, SchedulingError> {
        let active = self.repo.active().map_err(map_exec_err)?;

        let mut schedulable = active.ok_or(SchedulingError::NothingToCancel)?;
        if self.discard_if_too_short(&schedulable)? {
            return Err(SchedulingError::TooShort);
        }
        self.close_out(&mut schedulable)?;
        Ok(schedulable)
    }

    /// Whether `rustomato start` should start a pomodoro or a break: a break is
    /// chosen when the most recently ended entry is a finished pomodoro that
    /// finished less than the auto-selected break duration ago.
    pub fn next_kind_at(&self, now_ts: i64) -> Result<Kind, SchedulingError> {
        let Some(last) = self.repo.most_recently_ended().map_err(map_exec_err)? else {
            return Ok(Kind::Pomodoro);
        };
        if last.kind != Kind::Pomodoro || last.finished_at == 0 {
            return Ok(Kind::Pomodoro);
        }
        let count = self
            .repo
            .consecutive_pomodoro_count_at(now_ts)
            .map_err(map_exec_err)?;
        let break_secs = auto_break_minutes(count) * 60;
        let since = now_ts - last.finished_at;
        if since >= 0 && since < break_secs {
            Ok(Kind::Break)
        } else {
            Ok(Kind::Pomodoro)
        }
    }

    /// Like [`next_kind_at`](Self::next_kind_at), using the current time.
    pub fn next_kind(&self) -> Result<Kind, SchedulingError> {
        self.next_kind_at(crate::now())
    }

    /// Remove a live session that lasted less than [`MIN_RECORDED_SESSION_SECS`].
    /// Returns `true` if the row was discarded.
    fn discard_if_too_short(&self, schedulable: &Schedulable) -> Result<bool, SchedulingError> {
        let elapsed = crate::now() - schedulable.started_at;
        if elapsed < MIN_RECORDED_SESSION_SECS {
            self.repo.delete(schedulable.uuid).map_err(map_exec_err)?;
            if self.verbose {
                eprintln!(
                    "Discarding {} that lasted only {}s (minimum {}s)",
                    schedulable.kind, elapsed, MIN_RECORDED_SESSION_SECS
                );
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Kill and close out whatever is currently active, if anything.
    pub fn force_close_active(&self) -> Result<Option<Schedulable>, SchedulingError> {
        let Some(mut active) = self.repo.active().map_err(map_exec_err)? else {
            return Ok(None);
        };
        if super::pid_is_alive(active.pid) {
            eprintln!("Killing active pid {} ...", active.pid);
            super::kill_process(active.pid);
        }
        if !self.discard_if_too_short(&active)? {
            self.close_out(&mut active)?;
        }
        Ok(Some(active))
    }

    /// Cancel a specific pomodoro or break identified by `--target`.
    ///
    /// For a pomodoro: sets `cancelled_at` (even if it was previously finished).
    /// For a break: sets `finished_at` ("cancel" on a break finishes it).
    ///
    /// Returns an error if the target is already in the terminal state
    /// (pomodoro already cancelled, break already finished).
    pub fn cancel_target(&self, raw_target: &str) -> Result<Schedulable, SchedulingError> {
        let mut target = resolve_target(&self.repo, raw_target, None)?;

        match target.kind {
            Kind::Pomodoro => {
                if target.cancelled_at != 0 {
                    return Err(SchedulingError::CannotResolveTarget(
                        "pomodoro is already cancelled".to_string(),
                    ));
                }
                self.cancel_pomodoro(&mut target)?;
                Ok(target)
            }
            Kind::Break => {
                if target.finished_at != 0 {
                    return Err(SchedulingError::CannotResolveTarget(
                        "break is already finished".to_string(),
                    ));
                }
                self.finish(&mut target)?;
                Ok(target)
            }
        }
    }

    /// Delete a specific pomodoro or break identified by `--target`.
    ///
    /// Hard-deletes the entry from the database (annotations and interrupt_log
    /// are removed via ON DELETE CASCADE).
    ///
    /// Returns an error if the target is currently active (use cancel + delete
    /// instead, or wait for it to finish).
    pub fn delete_target(&self, raw_target: &str) -> Result<Schedulable, SchedulingError> {
        let target = resolve_target(&self.repo, raw_target, None)?;

        // Disallow deleting the currently active entry
        if matches!(target.status(), Status::Active) {
            return Err(SchedulingError::CannotResolveTarget(
                "cannot delete an active entry; cancel it first".to_string(),
            ));
        }

        let before_event = match target.kind {
            Kind::Pomodoro => HookEvent::BeforeDeletePomodoro,
            Kind::Break => HookEvent::BeforeDeleteBreak,
        };
        self.run_hook(before_event, &target)?;

        self.repo.delete(target.uuid).map_err(map_exec_err)?;

        let after_event = match target.kind {
            Kind::Pomodoro => HookEvent::AfterDeletePomodoro,
            Kind::Break => HookEvent::AfterDeleteBreak,
        };
        self.run_hook_after(after_event, &target);

        Ok(target)
    }

    /// Access the underlying repository (used in tests).
    pub fn repo(&self) -> &Repository {
        &self.repo
    }

    /// Annotate the active schedulable, or the most recently ended one.
    pub fn annotate(&self, text: &str) -> Result<Annotation, SchedulingError> {
        let active = self.repo.active().map_err(map_exec_err)?;

        let target = match active {
            Some(s) => s,
            None => {
                // Nothing active — annotate the most recently ended
                self.repo
                    .most_recently_ended()
                    .map_err(map_exec_err)?
                    .ok_or(SchedulingError::NothingToAnnotate)?
            }
        };

        self.save_annotation_for(&target, text)
    }

    /// Annotate a schedulable of the given kind. If active and matches kind,
    /// annotates it; otherwise falls back to the most recently finished of that kind.
    pub fn annotate_for_kind(&self, text: &str, kind: Kind) -> Result<Annotation, SchedulingError> {
        let active = self.repo.active().map_err(map_exec_err)?;

        let target = match active {
            Some(s) if s.kind == kind => s,
            _ => {
                // Active is a different kind or nothing active —
                // find most recently finished of the desired kind
                match kind {
                    Kind::Pomodoro => self
                        .repo
                        .most_recently_finished_pomodoro()
                        .map_err(map_exec_err)?
                        .ok_or(SchedulingError::NothingToAnnotate)?,
                    Kind::Break => self
                        .repo
                        .most_recently_finished_break()
                        .map_err(map_exec_err)?
                        .ok_or(SchedulingError::NothingToAnnotate)?,
                }
            }
        };

        self.save_annotation_for(&target, text)
    }

    /// Resolve a `--target` specifier to a `Schedulable`, then annotate it.
    /// `kind` filters which kind of schedulable `-N` resolves to.
    pub fn annotate_target(
        &self,
        text: &str,
        raw_target: &str,
        kind: Option<Kind>,
    ) -> Result<Annotation, SchedulingError> {
        let target = resolve_target(&self.repo, raw_target, kind)?;
        self.save_annotation_for(&target, text)
    }

    // ── Target resolution ──────────────────────────────────

    /// Save an annotation for the given target, running before/after hooks.
    fn save_annotation_for(
        &self,
        target: &Schedulable,
        text: &str,
    ) -> Result<Annotation, SchedulingError> {
        let before_event = match target.kind {
            Kind::Pomodoro => HookEvent::BeforeAnnotatePomodoro,
            Kind::Break => HookEvent::BeforeAnnotateBreak,
        };

        self.run_hook_with(before_event, target, |ctx| {
            ctx.annotation = Some(text.to_string());
        })?;

        // Save the annotation
        let annotation = Annotation {
            uuid: SqlUuid::default(),
            schedulable_uuid: target.uuid,
            body: text.to_string(),
            created_at: crate::now(),
        };
        let saved = self
            .repo
            .save_annotation(&annotation)
            .map_err(map_exec_err)?;

        // Run after hook
        let after_event = match target.kind {
            Kind::Pomodoro => HookEvent::AfterAnnotatePomodoro,
            Kind::Break => HookEvent::AfterAnnotateBreak,
        };
        self.run_hook_after_with(after_event, target, |ctx| {
            ctx.annotation = Some(text.to_string());
        });

        Ok(saved)
    }

    pub fn run(
        &self,
        mut schedulable: Schedulable,
        force: bool,
    ) -> Result<Schedulable, SchedulingError> {
        schedulable.started_at = crate::now();

        // --- force: kill any existing active schedulable, then close it out ---
        if force {
            self.force_close_active()?;
        }

        // --- before-start-{kind} ---
        let event = match schedulable.kind {
            Kind::Pomodoro => HookEvent::BeforeStartPomodoro,
            Kind::Break => HookEvent::BeforeStartBreak,
        };
        self.run_hook(event, &schedulable)?;

        // --- insert into database (active) ---
        let mut schedulable = match self.repo.save(&schedulable) {
            Ok(v) => v,
            Err(e) => match e {
                PersistenceError::AlreadyRunning(pid) => {
                    return Err(SchedulingError::AlreadyRunning(pid));
                }
                other => return Err(map_exec_err(other)),
            },
        };

        // --- after-start-{kind} ---
        let event = match schedulable.kind {
            Kind::Pomodoro => HookEvent::AfterStartPomodoro,
            Kind::Break => HookEvent::AfterStartBreak,
        };
        self.run_hook_after(event, &schedulable);

        if self.verbose {
            let uuid_str = format!("{}", schedulable.uuid);
            eprintln!("  Started {} {}", schedulable.kind, &uuid_str[..8]);
        }

        // --- wait for timer or Ctrl-C ---
        let cancelled = waiter(
            schedulable.started_at,
            schedulable.duration,
            schedulable.kind,
        );

        if self.discard_if_too_short(&schedulable)? {
            return Err(SchedulingError::TooShort);
        }

        if schedulable.kind == Kind::Pomodoro && cancelled {
            // Ctrl-C during a pomodoro → cancel
            self.close_out(&mut schedulable)?;
        } else {
            // Timer expired → finish (Ctrl-C during a break finishes it too)
            self.finish(&mut schedulable)?;
        }

        Ok(schedulable)
    }
}

/// Resolve a target string to a Schedulable.
///
/// - `"0"` → entry with a PID (active or stale). Error if none.
/// - `"-N"` (1..=9) → Nth most recently started, optionally filtered by `kind`.
/// - Otherwise tries a timestamp (HH:MM, RFC 3339, …), then a UUID prefix.
pub fn resolve_target(
    repo: &Repository,
    raw: &str,
    kind: Option<Kind>,
) -> Result<Schedulable, SchedulingError> {
    // 0 → entry with a PID (active or stale)
    if raw == "0" {
        let active = repo
            .active()
            .map_err(map_exec_err)?
            .ok_or(SchedulingError::NoActiveSchedulable)?;
        if let Some(k) = kind
            && active.kind != k
        {
            return Err(SchedulingError::CannotResolveTarget(format!(
                "active entry is a {}, not {}",
                active.kind, k
            )));
        }
        return Ok(active);
    }

    // -N (1..=9): Nth most recently started, optionally filtered by kind.
    // Excludes the active entry (which has its own target `0`), so that
    // `-1` always means "the one before the currently running one".
    if let Some(n) = parse_negative_index(raw) {
        let exclude = repo.active().ok().flatten().map(|s| s.uuid);
        return repo
            .nth_most_recently_started(n, kind, exclude)
            .map_err(map_exec_err)?
            .ok_or_else(|| {
                SchedulingError::CannotResolveTarget(format!("no entry at position -{}", n))
            });
    }

    // Timestamp (HH:MM, RFC 3339, ISO 8601, or Unix timestamp)
    if let Ok(ts) = super::parse_timestamp(raw)
        && let Some(s) = repo.find_by_timestamp(ts).map_err(map_exec_err)?
    {
        return Ok(s);
    }

    // UUID prefix (abbreviated or full)
    if let Ok(s) = repo.find_by_uuid_prefix(raw) {
        return Ok(s);
    }

    Err(SchedulingError::CannotResolveTarget(format!(
        "cannot resolve '{}' to a pomodoro or break; try a UUID prefix, -1..-9, or a timestamp",
        raw
    )))
}

/// Hides the terminal cursor while alive; restores it on drop.
struct CursorGuard;

impl CursorGuard {
    fn hide() -> Option<Self> {
        if std::io::stderr().is_terminal() {
            use std::io::Write;
            let _ = write!(std::io::stderr(), "\x1b[?25l");
            Some(CursorGuard)
        } else {
            None
        }
    }
}

impl Drop for CursorGuard {
    fn drop(&mut self) {
        use std::io::Write;
        let _ = write!(std::io::stderr(), "\x1b[?25h");
    }
}

fn waiter(started_at: i64, duration: i64, kind: Kind) -> bool {
    init_ctrlc_handler();

    // Show the progress bar only when attached to a terminal (stderr)
    let pb = std::io::stderr().is_terminal().then(|| {
        let bar = ProgressBar::new((60 * duration) as u64);
        bar.set_style(
            ProgressStyle::with_template("{msg} [{wide_bar}]")
                .unwrap()
                .progress_chars("=> "),
        );
        bar
    });

    let label = match kind {
        Kind::Pomodoro => "Pomodoro",
        Kind::Break => "Break",
    };

    let total_secs = duration * 60;

    thread::spawn(move || {
        let _cursor = CursorGuard::hide();

        loop {
            let elapsed_secs = (crate::now() - started_at).max(0);
            if elapsed_secs >= total_secs {
                if let Some(ref pb) = pb {
                    pb.finish_and_clear();
                }
                return false;
            }

            let remaining_secs = total_secs - elapsed_secs;
            let em = elapsed_secs / 60;
            let es = elapsed_secs % 60;
            let rm = remaining_secs / 60;
            let rs = remaining_secs % 60;

            if let Some(ref pb) = pb {
                pb.set_message(format!(
                    "{} {:02}:{:02} / {:02}:{:02}",
                    label, em, es, rm, rs,
                ));
                pb.set_position(elapsed_secs as u64);
            }

            if CTRLC_PRESSED.swap(false, Ordering::SeqCst) {
                if let Some(ref pb) = pb {
                    pb.finish_and_clear();
                }
                return true;
            }

            thread::sleep(Duration::from_millis(25));
        }
    })
    .join()
    .expect("waiter thread panicked")
}

/// Convert a `PersistenceError` to `SchedulingError::ExecutionError`,
/// carrying the original message so it can be reported exactly once.
fn map_exec_err(e: PersistenceError) -> SchedulingError {
    SchedulingError::ExecutionError(e.to_string())
}

/// Parse `-N` where N is 1..=9 and return `Some(N)`, or `None`.
fn parse_negative_index(raw: &str) -> Option<u32> {
    if raw.len() == 2 && raw.starts_with('-') {
        let digit = raw.as_bytes()[1];
        if (b'1'..=b'9').contains(&digit) {
            return Some((digit - b'0') as u32);
        }
    }
    None
}
