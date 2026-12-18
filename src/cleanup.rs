//! The daemon's cleanup of empty workspaces.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::bail;

use crate::config::build_hook_env;
use crate::events::{Debouncer, Stream};
use crate::programs::run_hooks;

#[derive(Debug)]
pub struct CleanupConfig {
    pub prefix: String,
    pub on_delete: Vec<String>,
}

/// How long an empty workspace must stay removable before it is removed.
const CONFIRM_DELAY: Duration = Duration::from_millis(500);

/// How long a delete waits for the workspace's windows to close.
pub const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removable {
    /// The id the overlay and the [`Spares`] know it by.
    pub id: u64,
    pub key: char,
    /// Full name, title included.
    pub name: String,
    /// The directory recorded for it, which removing it forgets.
    pub cwd: Option<PathBuf>,
}

/// What cleanup needs from a compositor.
pub trait Source {
    /// Subscribe to window and workspace events; a read that sees none for
    /// `timeout` times out.
    fn subscribe(&mut self, timeout: Duration) -> anyhow::Result<Stream>;

    /// Whether the event on `line` can leave a workspace empty and unfocused.
    fn may_empty_a_workspace(&self, _line: &[u8]) -> bool {
        true
    }

    /// Called before every pass, also while auto-delete is off.
    fn before_pass(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// The dynamic workspaces that are empty, unfocused and not shown on any
    /// output.
    fn removable(&mut self, prefix: &str) -> anyhow::Result<Vec<Removable>>;

    /// Remove `workspace`, if it is still as it was listed, and forget what
    /// is recorded for it. Returns whether it did: `false` when something else
    /// removed it first or it was used again.
    fn remove(&mut self, prefix: &str, workspace: &Removable) -> anyhow::Result<bool>;

    /// Launch `argv` through the compositor.
    fn spawn(&mut self, argv: &[String]) -> anyhow::Result<()>;
}

/// Remove empty workspaces for the life of the process, reconnecting when the
/// event stream drops. `config` is consulted before each pass and returns
/// `None` while auto-delete is off.
pub fn run(
    source: &mut impl Source,
    spares: &Spares,
    config: &mut dyn FnMut() -> Option<CleanupConfig>,
) {
    let mut failures = Failures::default();
    loop {
        if let Err(e) = follow_events(source, spares, &mut failures, config) {
            eprintln!("warning: event cleanup failed: {e:#}, reconnecting in 5s\u{2026}");
            thread::sleep(Duration::from_secs(5));
        }
    }
}

fn follow_events(
    source: &mut impl Source,
    spares: &Spares,
    failures: &mut Failures,
    config: &mut dyn FnMut() -> Option<CleanupConfig>,
) -> anyhow::Result<()> {
    // The timeout lets a pending pass fire when no further event arrives.
    let mut stream = source.subscribe(Duration::from_millis(250))?;
    let mut debouncer = Debouncer::new(Duration::from_millis(500), Duration::from_secs(2));
    // Workspaces may have emptied before the daemon started.
    debouncer.on_event(Instant::now());
    let mut reported = String::new();
    loop {
        let emptied = stream
            .next_line()?
            .is_some_and(|line| source.may_empty_a_workspace(&line));
        if spares.take_released() || emptied {
            debouncer.on_event(Instant::now());
        }
        if !debouncer.due(Instant::now()) {
            continue;
        }
        debouncer.clear();
        let result = source.before_pass().and_then(|()| match config() {
            Some(config) => pass(source, spares, failures, &config, CONFIRM_DELAY),
            None => Ok(()),
        });
        // Passes follow every event, so a standing problem is said once.
        let problem = result.err().map(|e| format!("{e:#}")).unwrap_or_default();
        if problem != reported && !problem.is_empty() {
            eprintln!("warning: failed to clean up empty workspaces: {problem}");
        }
        reported = problem;
        // A spared workspace can be removable once its spare runs out, and a
        // failed one is due another try, with no event to say so.
        let deadlines = [spares.next_deadline(), failures.next_retry(Instant::now())];
        debouncer.recheck_at(deadlines.into_iter().flatten().min());
    }
}

/// Remove the removable workspaces that are neither spared nor waiting for a
/// retry, and run the on-delete hooks for each.
pub fn pass(
    source: &mut impl Source,
    spares: &Spares,
    failures: &mut Failures,
    config: &CleanupConfig,
    confirm_delay: Duration,
) -> anyhow::Result<()> {
    let mut removable = || -> anyhow::Result<Vec<Removable>> {
        let mut found = source.removable(&config.prefix)?;
        failures.forget_all_but(&found);
        let now = Instant::now();
        found.retain(|ws| !spares.is_spared(ws.id) && !failures.is_waiting(ws.id, now));
        Ok(found)
    };
    // Looked up twice: a workspace mid-creation is briefly empty and
    // unfocused, so only remove what still qualifies after a delay.
    let candidates: HashSet<u64> = removable()?.iter().map(|ws| ws.id).collect();
    if candidates.is_empty() {
        return Ok(());
    }
    thread::sleep(confirm_delay);

    for ws in removable()? {
        // Removing the ones before it took time, so the spares are asked again.
        if !candidates.contains(&ws.id) || spares.is_spared(ws.id) {
            continue;
        }
        match source.remove(&config.prefix, &ws) {
            Ok(true) => {
                let env =
                    build_hook_env(&ws.name, ws.key, ws.cwd.as_deref(), None, &HashMap::new());
                run_hooks(&config.on_delete, &env, |argv| source.spawn(argv));
            }
            Ok(false) => {}
            // A window that opened meanwhile keeps this one; go on with the rest.
            Err(e) => {
                let problem = format!("{e:#}");
                if failures.record(ws.id, &problem, Instant::now()) {
                    eprintln!("warning: failed to remove '{}': {problem}", ws.name);
                }
            }
        }
    }
    Ok(())
}

/// The removable workspaces that could not be removed. A try may reload the
/// compositor's config, so a standing problem must not repeat it after every
/// event, nor its warning.
#[derive(Default)]
pub struct Failures(HashMap<u64, Failure>);

struct Failure {
    problem: String,
    retry_at: Instant,
    /// Doubles with every failure in a row.
    delay: Duration,
}

impl Failures {
    const FIRST_DELAY: Duration = Duration::from_secs(5);
    const MAX_DELAY: Duration = Duration::from_hours(1);

    /// Start over with the workspaces that are not in `removable`: one that
    /// was used again can be removed as soon as it is left.
    fn forget_all_but(&mut self, removable: &[Removable]) {
        self.0
            .retain(|id, _| removable.iter().any(|ws| ws.id == *id));
    }

    fn is_waiting(&self, id: u64, now: Instant) -> bool {
        self.0.get(&id).is_some_and(|f| f.retry_at > now)
    }

    /// Note that removing `id` failed; returns whether `problem` is news.
    fn record(&mut self, id: u64, problem: &str, now: Instant) -> bool {
        let last = self.0.get(&id);
        let delay = last.map_or(Self::FIRST_DELAY, |f| (f.delay * 2).min(Self::MAX_DELAY));
        let is_news = last.is_none_or(|f| f.problem != problem);
        let failure = Failure {
            problem: problem.to_owned(),
            retry_at: now + delay,
            delay,
        };
        self.0.insert(id, failure);
        is_news
    }

    fn next_retry(&self, now: Instant) -> Option<Instant> {
        let waiting = self.0.values().map(|f| f.retry_at).filter(|at| *at > now);
        waiting.min()
    }
}

/// Wait until `open_windows`, the number of windows on the workspace `name`,
/// is 0.
///
/// # Errors
/// When a window is still open after `timeout`: an app asking to save, say.
pub fn wait_until_closed(
    name: &str,
    timeout: Duration,
    poll: Duration,
    mut open_windows: impl FnMut() -> anyhow::Result<usize>,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let open = open_windows()?;
        if open == 0 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("{open} window(s) did not close; '{name}' keeps its name");
        }
        thread::sleep(poll);
    }
}

/// The [`SpareRegistry`] the overlay and the CLI actions forwarded to the
/// daemon share with its cleanup thread.
///
/// Only takes effect in the process that runs the cleanup, the daemon.
pub struct Spares {
    registry: Mutex<SpareRegistry>,
    /// Set when a spare ends early, which no compositor event may follow.
    released: AtomicBool,
}

impl Spares {
    pub const fn new() -> Self {
        Self {
            registry: Mutex::new(SpareRegistry::new()),
            released: AtomicBool::new(false),
        }
    }

    fn registry(&self) -> MutexGuard<'_, SpareRegistry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn spare(&self, id: u64, duration: Duration) {
        self.registry().spare(id, Instant::now() + duration);
    }

    pub fn spare_starting(&self, id: u64) {
        self.spare(id, SPAWN_GRACE);
    }

    /// Leave workspace `id` to a delete that waits `timeout` for its windows:
    /// removing it under the delete would run the on-delete hooks twice.
    pub fn spare_closing(&self, id: u64, timeout: Duration) {
        self.spare(id, timeout + Duration::from_secs(1));
    }

    /// Leave `id`, the workspace an open overlay started from, alone until
    /// the next call; `None` once the overlay closes.
    ///
    /// A hover preview moves focus away, which would leave an empty origin
    /// removable while cancelling can still return to it.
    pub fn set_overlay_origin(&self, id: Option<u64>) {
        if self.registry().set_overlay_origin(id) {
            // Committing a preview sends no IPC, so no event would prompt a pass.
            self.released.store(true, Ordering::Relaxed);
        }
    }

    fn is_spared(&self, id: u64) -> bool {
        self.registry().is_spared(id, Instant::now())
    }

    /// Whether a spare ended early since the last call.
    pub fn take_released(&self) -> bool {
        self.released.swap(false, Ordering::Relaxed)
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.registry().next_deadline(Instant::now())
    }
}

/// How long cleanup leaves a workspace created with programs alone, so it is
/// not removed while they start: past the placement of their windows and the
/// cleanup's confirming pass.
pub const SPAWN_GRACE: Duration = Duration::from_secs(20);

/// Workspaces the daemon's cleanup must leave alone: each until a deadline,
/// and the open overlay's origin until it closes.
struct SpareRegistry {
    until: BTreeMap<u64, Instant>,
    /// Apart from `until`, so closing the overlay never cuts a deadline short.
    overlay_origin: Option<u64>,
}

impl SpareRegistry {
    const fn new() -> Self {
        Self {
            until: BTreeMap::new(),
            overlay_origin: None,
        }
    }

    /// Spare `id` until `until`, never shortening an earlier spare.
    fn spare(&mut self, id: u64, until: Instant) {
        let deadline = self.until.entry(id).or_insert(until);
        *deadline = (*deadline).max(until);
    }

    /// Replace the overlay's origin; returns whether another one stopped
    /// being spared.
    fn set_overlay_origin(&mut self, id: Option<u64>) -> bool {
        std::mem::replace(&mut self.overlay_origin, id).is_some_and(|old| Some(old) != id)
    }

    fn is_spared(&self, id: u64, now: Instant) -> bool {
        self.overlay_origin == Some(id) || self.until.get(&id).is_some_and(|&until| until > now)
    }

    /// Forget the spares that ran out and return the earliest one left.
    fn next_deadline(&mut self, now: Instant) -> Option<Instant> {
        self.until.retain(|_, until| *until > now);
        self.until.values().min().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A compositor whose workspaces are given per listing.
    #[derive(Default)]
    struct Fake<'a> {
        listings: Vec<Vec<Removable>>,
        on_listing: Option<&'a dyn Fn()>,
        /// Keys that fail to be removed, and that something else removed.
        stuck: &'static str,
        gone: &'static str,
        on_remove: Option<&'a dyn Fn()>,
        removed: String,
        spawned: Vec<Vec<String>>,
    }

    impl Source for Fake<'_> {
        fn subscribe(&mut self, _timeout: Duration) -> anyhow::Result<Stream> {
            unreachable!("passes read no events")
        }

        fn removable(&mut self, prefix: &str) -> anyhow::Result<Vec<Removable>> {
            assert_eq!(prefix, "dyn-");
            let listing = self.listings.remove(0);
            if let Some(on_listing) = self.on_listing {
                on_listing();
            }
            Ok(listing)
        }

        fn remove(&mut self, _prefix: &str, ws: &Removable) -> anyhow::Result<bool> {
            anyhow::ensure!(!self.stuck.contains(ws.key), "a window opened");
            if self.gone.contains(ws.key) {
                return Ok(false);
            }
            self.removed.push(ws.key);
            if let Some(on_remove) = self.on_remove {
                on_remove();
            }
            Ok(true)
        }

        fn spawn(&mut self, argv: &[String]) -> anyhow::Result<()> {
            self.spawned.push(argv.to_vec());
            Ok(())
        }
    }

    /// One workspace per key, with its position in the alphabet as its id.
    fn workspaces(keys: &str) -> Vec<Removable> {
        let workspace = |key: char| Removable {
            id: u64::from(key) - u64::from('a') + 1,
            key,
            name: format!("dyn-{key} Notes"),
            cwd: Some(format!("/home/u/{key}").into()),
        };
        keys.chars().map(workspace).collect()
    }

    fn clean_up(fake: &mut Fake<'_>, spares: &Spares) {
        let config = CleanupConfig {
            prefix: "dyn-".to_string(),
            on_delete: vec!["hook".to_string()],
        };
        pass(
            fake,
            spares,
            &mut Failures::default(),
            &config,
            Duration::ZERO,
        )
        .unwrap();
        assert!(fake.listings.is_empty(), "every expected listing is made");
    }

    #[test]
    fn pass_removes_what_stays_removable_and_runs_its_hooks() {
        // a is focused or filled between the listings, d only empties then.
        let mut fake = Fake {
            listings: vec![workspaces("abc"), workspaces("bcd")],
            ..Fake::default()
        };
        clean_up(&mut fake, &Spares::new());
        assert_eq!(fake.removed, "bc");
        assert_eq!(fake.spawned.len(), 2);
        for (argv, key) in fake.spawned.iter().zip(["b", "c"]) {
            assert!(argv.contains(&format!("NDW_WORKSPACE_NAME=dyn-{key} Notes")));
            assert!(argv.contains(&format!("NDW_WORKSPACE_KEY={key}")));
            assert!(argv.contains(&format!("NDW_CWD=/home/u/{key}")));
            assert_eq!(argv.last().unwrap(), "hook");
        }
    }

    #[test]
    fn pass_goes_on_after_a_workspace_it_cannot_remove() {
        let mut fake = Fake {
            listings: vec![workspaces("abc"), workspaces("abc")],
            stuck: "a",
            gone: "b",
            ..Fake::default()
        };
        clean_up(&mut fake, &Spares::new());
        assert_eq!(fake.removed, "c");
        // Only for the one this pass removed.
        assert_eq!(fake.spawned.len(), 1);
    }

    #[test]
    fn pass_does_not_repeat_a_failure_after_every_event() {
        let config = CleanupConfig {
            prefix: "dyn-".to_string(),
            on_delete: Vec::new(),
        };
        let mut failures = Failures::default();
        let mut run = |stuck, listings: &[&str]| {
            let mut fake = Fake {
                listings: listings.iter().map(|keys| workspaces(keys)).collect(),
                stuck,
                ..Fake::default()
            };
            pass(
                &mut fake,
                &Spares::new(),
                &mut failures,
                &config,
                Duration::ZERO,
            )
            .unwrap();
            assert!(fake.listings.is_empty(), "every expected listing is made");
            fake.removed
        };
        assert_eq!(run("a", &["ab", "ab"]), "b");
        // Nothing left to try, so not even a second listing.
        assert_eq!(run("", &["a"]), "");
        // Used in the meantime, it is removed as soon as it is empty again.
        assert_eq!(run("", &[""]), "");
        assert_eq!(run("", &["a", "a"]), "a");
    }

    #[test]
    fn failures_back_off_and_are_news_once() {
        let mut failures = Failures::default();
        let t0 = Instant::now();
        let first = t0 + Failures::FIRST_DELAY;
        assert!(failures.record(1, "timed out", t0));
        assert!(failures.is_waiting(1, t0));
        assert_eq!(failures.next_retry(t0), Some(first));
        assert!(!failures.is_waiting(1, first));
        assert_eq!(failures.next_retry(first), None);

        assert!(!failures.record(1, "timed out", first));
        assert!(failures.is_waiting(1, first + Failures::FIRST_DELAY));
        assert!(failures.record(1, "another reason", first));
        for _ in 0..40 {
            failures.record(1, "another reason", first);
        }
        assert_eq!(
            failures.next_retry(first),
            Some(first + Failures::MAX_DELAY)
        );
    }

    #[test]
    fn pass_leaves_spared_workspaces() {
        let spares = Spares::new();
        spares.spare_starting(1);
        spares.spare_closing(2, Duration::from_secs(5));
        spares.set_overlay_origin(Some(3));
        let mut fake = Fake {
            listings: vec![workspaces("abcd"), workspaces("abcd")],
            ..Fake::default()
        };
        clean_up(&mut fake, &spares);
        assert_eq!(fake.removed, "d");

        // Nothing but spared ones: no second listing.
        fake.listings = vec![workspaces("abc")];
        clean_up(&mut fake, &spares);
        assert!(!spares.take_released());

        // The overlay closed, so its origin is due another pass.
        spares.set_overlay_origin(None);
        assert!(spares.take_released());
        assert!(!spares.take_released());
        fake.listings = vec![workspaces("abc"), workspaces("abc")];
        clean_up(&mut fake, &spares);
        assert_eq!(fake.removed, "dc");
    }

    #[test]
    fn pass_honours_a_spare_that_starts_before_the_second_listing() {
        let spares = Spares::new();
        let listed = std::cell::Cell::new(0);
        let spare_later = || {
            listed.set(listed.get() + 1);
            if listed.get() == 2 {
                spares.spare_starting(1);
            }
        };
        let mut fake = Fake {
            listings: vec![workspaces("a"), workspaces("a")],
            on_listing: Some(&spare_later),
            ..Fake::default()
        };
        clean_up(&mut fake, &spares);
        assert_eq!(fake.removed, "");
    }

    #[test]
    fn pass_honours_a_spare_that_starts_while_it_removes() {
        let spares = Spares::new();
        let open_overlay = || spares.set_overlay_origin(Some(2));
        let mut fake = Fake {
            listings: vec![workspaces("abc"), workspaces("abc")],
            on_remove: Some(&open_overlay),
            ..Fake::default()
        };
        clean_up(&mut fake, &spares);
        assert_eq!(fake.removed, "ac");
    }

    #[test]
    fn wait_until_closed_waits_for_the_last_window() {
        let mut open = vec![0, 1, 2];
        let wait = |timeout, open: &mut Vec<usize>| {
            wait_until_closed("dyn-a Notes", timeout, Duration::ZERO, || {
                Ok(open.pop().unwrap())
            })
        };
        wait(Duration::from_secs(60), &mut open).unwrap();
        assert!(open.is_empty());

        let error = wait(Duration::ZERO, &mut vec![2]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "2 window(s) did not close; 'dyn-a Notes' keeps its name"
        );
    }

    #[test]
    fn spare_registry_spares_until_the_deadline() {
        let mut registry = SpareRegistry::new();
        let t0 = Instant::now();
        registry.spare(4, t0 + SPAWN_GRACE);

        assert!(registry.is_spared(4, t0));
        assert!(!registry.is_spared(5, t0));
        assert!(!registry.is_spared(4, t0 + SPAWN_GRACE));
    }

    #[test]
    fn spare_registry_keeps_the_later_deadline() {
        let mut registry = SpareRegistry::new();
        let t0 = Instant::now();
        registry.spare(4, t0 + Duration::from_secs(20));
        registry.spare(4, t0 + Duration::from_secs(5));

        assert!(registry.is_spared(4, t0 + Duration::from_secs(10)));
    }

    #[test]
    fn spare_registry_spares_the_overlay_origin_until_released() {
        let mut registry = SpareRegistry::new();
        let t0 = Instant::now();

        assert!(!registry.set_overlay_origin(Some(4)));
        assert!(registry.is_spared(4, t0 + Duration::from_secs(3600)));
        assert_eq!(registry.next_deadline(t0), None);
        // Setting the same origin again releases nothing.
        assert!(!registry.set_overlay_origin(Some(4)));
        assert!(registry.set_overlay_origin(Some(5)));
        assert!(!registry.is_spared(4, t0));
        assert!(registry.set_overlay_origin(None));
        assert!(!registry.is_spared(5, t0));
        assert!(!registry.set_overlay_origin(None));
    }

    #[test]
    fn spare_registry_origin_release_keeps_a_deadline() {
        let mut registry = SpareRegistry::new();
        let t0 = Instant::now();
        registry.spare(4, t0 + SPAWN_GRACE);
        registry.set_overlay_origin(Some(4));
        registry.set_overlay_origin(None);

        assert!(registry.is_spared(4, t0));
    }

    #[test]
    fn spare_registry_next_deadline_forgets_expired_spares() {
        let mut registry = SpareRegistry::new();
        let t0 = Instant::now();
        registry.spare(4, t0 + Duration::from_secs(5));
        registry.spare(5, t0 + Duration::from_secs(15));

        assert_eq!(
            registry.next_deadline(t0),
            Some(t0 + Duration::from_secs(5))
        );
        assert_eq!(
            registry.next_deadline(t0 + Duration::from_secs(5)),
            Some(t0 + Duration::from_secs(15))
        );
        assert_eq!(registry.until.len(), 1);
        assert_eq!(registry.next_deadline(t0 + Duration::from_secs(15)), None);
    }
}
