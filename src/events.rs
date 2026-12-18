//! Reading a compositor's event stream.

use std::io::{BufRead, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};

use crate::backend::OverlayEvent;

/// How long an open overlay's stream waits for an event, and so how soon it
/// notices that the overlay closed.
pub const OVERLAY_TIMEOUT: Duration = Duration::from_millis(500);

/// The lines of an event stream whose reads time out.
pub struct Stream {
    reader: Box<dyn BufRead>,
    /// The line so far. Bytes, so a UTF-8 sequence cut by a timeout survives.
    partial: Vec<u8>,
}

impl Stream {
    /// `reader` fails a read with a timeout error when no event arrives.
    pub fn new(reader: Box<dyn BufRead>) -> Self {
        Self {
            reader,
            partial: Vec::new(),
        }
    }

    /// The next line, or `None` when the read times out; what it had read of
    /// a line by then starts the next call's.
    ///
    /// # Errors
    /// When the stream closes or a read fails with anything but a timeout.
    pub fn next_line(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        match self.reader.read_until(b'\n', &mut self.partial) {
            Ok(0) => bail!("event stream closed"),
            Ok(_) => Ok(Some(std::mem::take(&mut self.partial))),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
            Err(e) => Err(e).context("failed to read the event stream"),
        }
    }
}

/// Forward what `classify` makes of each event line, or of a timeout
/// (`None`), to `on_event` while `alive` is true. Reconnects when the stream
/// drops.
pub fn forward_to_overlay(
    alive: &AtomicBool,
    mut connect: impl FnMut() -> anyhow::Result<Stream>,
    mut classify: impl FnMut(Option<&[u8]>) -> Option<OverlayEvent>,
    on_event: &mut dyn FnMut(OverlayEvent),
) {
    let mut follow = || -> anyhow::Result<()> {
        let mut stream = connect()?;
        while alive.load(Ordering::Relaxed) {
            if let Some(event) = classify(stream.next_line()?.as_deref()) {
                on_event(event);
            }
        }
        Ok(())
    };
    while alive.load(Ordering::Relaxed) {
        if let Err(e) = follow() {
            eprintln!("warning: overlay event stream failed: {e:#}, reconnecting in 1s\u{2026}");
            thread::sleep(Duration::from_secs(1));
        }
    }
}

/// Trailing-edge debounce: due once events have been quiet for `quiet`, or
/// `max_wait` after the first pending event so a busy stream cannot starve it.
/// Also due at a [`Debouncer::recheck_at`] time, event or not.
pub struct Debouncer {
    quiet: Duration,
    max_wait: Duration,
    /// `(first, last)` event times since the last [`Debouncer::clear`].
    pending: Option<(Instant, Instant)>,
    recheck: Option<Instant>,
}

impl Debouncer {
    pub const fn new(quiet: Duration, max_wait: Duration) -> Self {
        Self {
            quiet,
            max_wait,
            pending: None,
            recheck: None,
        }
    }

    pub fn on_event(&mut self, now: Instant) {
        let first = self.pending.map_or(now, |(first, _)| first);
        self.pending = Some((first, now));
    }

    /// Also be due at `at`, until the next [`Debouncer::clear`].
    pub fn recheck_at(&mut self, at: Option<Instant>) {
        self.recheck = at;
    }

    pub fn due(&self, now: Instant) -> bool {
        self.recheck.is_some_and(|at| now >= at)
            || self.pending.is_some_and(|(first, last)| {
                now.duration_since(last) >= self.quiet || now.duration_since(first) >= self.max_wait
            })
    }

    pub fn clear(&mut self) {
        self.pending = None;
        self.recheck = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleanup::SPAWN_GRACE;
    use std::io::{BufReader, Write as _};
    use std::os::unix::net::UnixStream;

    /// A stream with a short timeout, and the end the compositor writes to.
    fn stream_pair() -> (Stream, UnixStream) {
        let (reader, writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        (Stream::new(Box::new(BufReader::new(reader))), writer)
    }

    #[test]
    fn next_line_keeps_a_line_split_mid_codepoint() {
        let (mut stream, mut writer) = stream_pair();
        let line = "{\"name\":\"Caf\u{e9}\"}\n".as_bytes();
        // Just after the lead byte of the two-byte 'é'.
        let split = line.iter().position(|&b| b == 0xC3).unwrap() + 1;

        writer.write_all(&line[..split]).unwrap();
        assert_eq!(stream.next_line().unwrap(), None);
        writer.write_all(&line[split..]).unwrap();
        assert_eq!(stream.next_line().unwrap().as_deref(), Some(line));

        drop(writer);
        assert!(stream.next_line().is_err());
    }

    #[test]
    fn overlay_events_survive_a_dropped_stream_and_stop_with_the_overlay() {
        let alive = AtomicBool::new(true);
        let mut connections = 0;
        let mut events = Vec::new();
        forward_to_overlay(
            &alive,
            || {
                connections += 1;
                let (stream, mut writer) = stream_pair();
                writer.write_all(b"event\nother\n").unwrap();
                Ok(stream)
            },
            |line| (line? == b"event\n").then_some(OverlayEvent::Structural),
            &mut |event| {
                events.push(event);
                alive.store(events.len() < 2, Ordering::Relaxed);
            },
        );
        assert_eq!(connections, 2);
        assert_eq!(events, [OverlayEvent::Structural; 2]);
    }

    fn test_debouncer() -> Debouncer {
        Debouncer::new(Duration::from_millis(500), Duration::from_secs(2))
    }

    #[test]
    fn debouncer_idle_is_never_due() {
        let debouncer = test_debouncer();
        assert!(!debouncer.due(Instant::now() + Duration::from_secs(60)));
    }

    #[test]
    fn debouncer_fires_after_quiet_period_without_further_events() {
        let mut debouncer = test_debouncer();
        let t0 = Instant::now();
        debouncer.on_event(t0);

        assert!(!debouncer.due(t0 + Duration::from_millis(499)));
        assert!(debouncer.due(t0 + Duration::from_millis(500)));
    }

    #[test]
    fn debouncer_events_extend_the_quiet_period() {
        let mut debouncer = test_debouncer();
        let t0 = Instant::now();
        debouncer.on_event(t0);
        debouncer.on_event(t0 + Duration::from_millis(400));

        assert!(!debouncer.due(t0 + Duration::from_millis(600)));
        assert!(debouncer.due(t0 + Duration::from_millis(900)));
    }

    #[test]
    fn debouncer_busy_stream_fires_at_max_wait() {
        let mut debouncer = test_debouncer();
        let t0 = Instant::now();
        for i in 0..=20 {
            debouncer.on_event(t0 + Duration::from_millis(i * 100));
        }

        assert!(debouncer.due(t0 + Duration::from_millis(2000)));
    }

    #[test]
    fn debouncer_clear_resets_pending() {
        let mut debouncer = test_debouncer();
        let t0 = Instant::now();
        debouncer.on_event(t0);
        debouncer.clear();

        assert!(!debouncer.due(t0 + Duration::from_secs(10)));
    }

    #[test]
    fn debouncer_fires_at_recheck_without_events() {
        let mut debouncer = test_debouncer();
        let t0 = Instant::now();
        debouncer.recheck_at(Some(t0 + SPAWN_GRACE));

        assert!(!debouncer.due(t0 + SPAWN_GRACE.saturating_sub(Duration::from_millis(100))));
        assert!(debouncer.due(t0 + SPAWN_GRACE));
    }

    #[test]
    fn debouncer_clear_drops_recheck() {
        let mut debouncer = test_debouncer();
        let t0 = Instant::now();
        debouncer.recheck_at(Some(t0 + SPAWN_GRACE));
        debouncer.clear();

        assert!(!debouncer.due(t0 + SPAWN_GRACE));
    }
}
