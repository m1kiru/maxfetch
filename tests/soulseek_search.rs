//! Offline tests for the Soulseek live-search polling loop.
//!
//! The loop is exercised through injected closures: a fake result counter, a
//! fake snapshot reader, a fake clock and a fake "search finished" signal. No
//! client, no socket, no network.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use maxfetch::matching::group_releases;
use maxfetch::model::{Container, Quality};
use maxfetch::sources::soulseek::{
    IDLE_EXIT, PeerCandidate, PollWindows, StopReason, peers_from_results, release_from_peer,
    stream_until_idle,
};
use soulseek_rs::{File, SearchResult};

fn peer(i: usize) -> PeerCandidate {
    PeerCandidate {
        username: format!("peer{i}"),
        filename: format!("Artist - Title{i}.flac"),
        size: 1000 + i as u64,
        slots: 1,
        speed: 10,
        quality: Quality {
            lossless: true,
            container: Container::Flac,
            bit_depth: Some(16),
            sample_rate: Some(44_100),
            bitrate_kbps: None,
        },
    }
}

fn peers_for(n: usize) -> Vec<PeerCandidate> {
    (0..n).map(peer).collect()
}

/// A scripted search: each poll advances the fake clock and sets how many raw
/// results the client holds, exactly as a growing result set would.
struct Script {
    counts: Vec<usize>,
    polls: Cell<usize>,
    elapsed: Cell<Duration>,
    step: Duration,
    available: Cell<usize>,
    limit: usize,
}

impl Script {
    fn new(counts: Vec<usize>, step: Duration) -> Script {
        assert!(!counts.is_empty());
        Script {
            counts,
            polls: Cell::new(0),
            elapsed: Cell::new(Duration::ZERO),
            step,
            available: Cell::new(0),
            limit: 500,
        }
    }

    /// Panics past `limit` polls: a loop that never exits fails fast instead of
    /// hanging the suite.
    fn poll(&self) -> usize {
        let index = self.polls.get();
        assert!(
            index < self.limit,
            "poll loop did not stop after {} polls",
            self.limit
        );
        self.polls.set(index + 1);
        self.elapsed.set(self.elapsed.get() + self.step);
        let value = self
            .counts
            .get(index)
            .copied()
            .unwrap_or_else(|| *self.counts.last().expect("scripted at least one count"));
        self.available.set(value);
        value
    }

    /// Results that land between the last poll and the final read.
    fn advance_to(&self, len: usize) {
        self.available.set(len);
    }

    fn read(&self) -> Vec<PeerCandidate> {
        peers_for(self.available.get())
    }

    fn now(&self, base: Instant) -> Instant {
        base + self.elapsed.get()
    }
}

fn windows() -> PollWindows {
    PollWindows {
        idle: IDLE_EXIT,
        poll: Duration::ZERO,
    }
}

type Snapshots = Rc<RefCell<Vec<Vec<PeerCandidate>>>>;

fn snapshot_log() -> (Snapshots, impl FnMut(&[PeerCandidate])) {
    let log: Snapshots = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&log);
    (log, move |peers: &[PeerCandidate]| {
        sink.borrow_mut().push(peers.to_vec());
    })
}

#[test]
fn idle_exit_is_ten_seconds() {
    assert_eq!(IDLE_EXIT, Duration::from_secs(10));
    assert_eq!(PollWindows::default().idle, IDLE_EXIT);
}

#[test]
fn snapshots_grow_monotonically_and_are_emitted() {
    let script = Script::new(vec![1, 2, 3, 3], Duration::from_millis(100));
    let base = Instant::now();
    let (log, emit) = snapshot_log();

    let (final_peers, reason) = stream_until_idle(
        || script.poll(),
        || script.read(),
        emit,
        || script.now(base),
        || script.polls.get() >= 4,
        windows(),
    );

    let emitted: Vec<usize> = log.borrow().iter().map(Vec::len).collect();
    assert_eq!(
        emitted,
        vec![1, 2, 3],
        "one snapshot per growth, cumulative"
    );
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(final_peers.len(), 3);
    assert_eq!(
        final_peers,
        *log.borrow().last().expect("at least one snapshot")
    );
}

#[test]
fn grouped_partial_snapshots_never_shrink() {
    let script = Script::new(vec![1, 2, 3], Duration::from_millis(100));
    let base = Instant::now();
    let (log, mut emit) = snapshot_log();
    let group_sizes: Rc<RefCell<Vec<usize>>> = Rc::new(RefCell::new(Vec::new()));
    let sizes = Rc::clone(&group_sizes);

    let (_final_peers, _reason) = stream_until_idle(
        || script.poll(),
        || script.read(),
        move |peers: &[PeerCandidate]| {
            emit(peers);
            let releases: Vec<_> = peers.iter().map(release_from_peer).collect();
            sizes.borrow_mut().push(group_releases(releases, 0.0).len());
        },
        || script.now(base),
        || script.polls.get() >= 3,
        windows(),
    );

    let sizes = group_sizes.borrow();
    assert_eq!(*sizes, vec![1, 2, 3]);
    assert!(
        sizes.windows(2).all(|pair| pair[0] <= pair[1]),
        "group snapshots must not shrink: {sizes:?}"
    );
    assert_eq!(log.borrow().len(), 3);
}

#[test]
fn idle_window_exits_ten_seconds_after_the_last_growth() {
    let script = Script::new(vec![2], Duration::from_secs(1));
    let base = Instant::now();

    let (final_peers, reason) = stream_until_idle(
        || script.poll(),
        || script.read(),
        |_| {},
        || script.now(base),
        || false,
        windows(),
    );

    assert_eq!(reason, StopReason::Idle);
    assert_eq!(final_peers.len(), 2);
    // The first poll counts as the growth, so the window closes 10s after it.
    assert!(
        script.elapsed.get() >= IDLE_EXIT,
        "exited before the idle window: {:?}",
        script.elapsed.get()
    );
    assert!(
        script.elapsed.get() <= IDLE_EXIT + Duration::from_secs(1),
        "idle exit is not prompt: {:?}",
        script.elapsed.get()
    );
}

#[test]
fn growth_resets_the_idle_window() {
    let mut counts = vec![1; 8];
    counts.extend(std::iter::repeat_n(2, 40));
    let script = Script::new(counts, Duration::from_secs(1));
    let base = Instant::now();
    let (log, emit) = snapshot_log();

    let (_final_peers, reason) = stream_until_idle(
        || script.poll(),
        || script.read(),
        emit,
        || script.now(base),
        || false,
        windows(),
    );

    assert_eq!(reason, StopReason::Idle);
    let emitted: Vec<usize> = log.borrow().iter().map(Vec::len).collect();
    assert_eq!(
        emitted,
        vec![1, 2],
        "growth to 2 emits once, not repeatedly"
    );
    // Growth at t=8s must push the deadline to t=18s; measuring from the start
    // would have exited at t=11s.
    assert!(
        script.elapsed.get() >= IDLE_EXIT + Duration::from_secs(8),
        "idle window was not reset by growth: {:?}",
        script.elapsed.get()
    );
}

#[test]
fn emit_time_does_not_eat_the_idle_budget() {
    // The count grows once; the emit call itself is slow (grouping a large
    // snapshot). The idle window must start after the emit returns, or the
    // search reports "idle" while it is still working.
    let script = Script::new(vec![1], Duration::from_secs(1));
    let base = Instant::now();
    let emit_cost = Rc::new(Cell::new(Duration::ZERO));
    let cost = Rc::clone(&emit_cost);
    let mut first = true;

    let (_final_peers, reason) = stream_until_idle(
        || script.poll(),
        || script.read(),
        move |_| {
            if first {
                first = false;
                cost.set(Duration::from_secs(12));
            }
        },
        || script.now(base) + emit_cost.get(),
        || false,
        windows(),
    );

    assert_eq!(reason, StopReason::Idle);
    assert!(
        script.polls.get() > 1,
        "the loop exited after {} poll(s): a slow emit consumed the whole idle budget",
        script.polls.get()
    );
    // The deadline is measured from the end of the emit, so total time is the
    // emit plus the full idle window.
    assert!(
        script.elapsed.get() + emit_cost.get() >= IDLE_EXIT + Duration::from_secs(12),
        "idle window was measured from the start of the emit: {:?}",
        script.elapsed.get() + emit_cost.get()
    );
}

#[test]
fn completed_search_stops_early_and_final_read_wins() {
    let script = Script::new(vec![1, 1], Duration::from_millis(100));
    let base = Instant::now();
    let (log, emit) = snapshot_log();

    let (final_peers, reason) = stream_until_idle(
        || script.poll(),
        || script.read(),
        emit,
        || script.now(base),
        || {
            let done = script.polls.get() >= 2;
            if done {
                // A result that arrived after the last poll: the final read
                // must still return it.
                script.advance_to(2);
            }
            done
        },
        windows(),
    );

    assert_eq!(reason, StopReason::Completed);
    let emitted: Vec<usize> = log.borrow().iter().map(Vec::len).collect();
    assert_eq!(emitted, vec![1], "no extra snapshot for an unchanged count");
    assert_eq!(final_peers.len(), 2, "final read is authoritative");
    // Far inside the idle window: the finished signal wins.
    assert!(script.elapsed.get() < IDLE_EXIT);
}

#[test]
fn peers_from_results_maps_supported_files_and_skips_the_rest() {
    let mut attribs = HashMap::new();
    attribs.insert(4, 44_100u32);
    attribs.insert(5, 16u32);
    let results = vec![SearchResult {
        token: 7,
        username: "peer42".into(),
        slots: 3,
        speed: 900,
        files: vec![
            File {
                username: "peer42".into(),
                name: "Music\\Artist - Song.flac".into(),
                size: 1234,
                attribs: attribs.clone(),
            },
            File {
                username: "peer42".into(),
                name: "Music\\Artist - Notes.txt".into(),
                size: 4,
                attribs: HashMap::new(),
            },
        ],
    }];

    let peers = peers_from_results(&results);

    assert_eq!(peers.len(), 1, "unsupported extension is dropped");
    let peer = &peers[0];
    assert_eq!(peer.username, "peer42");
    assert_eq!(peer.filename, "Music\\Artist - Song.flac");
    assert_eq!(peer.size, 1234);
    assert_eq!(peer.slots, 3);
    assert_eq!(peer.speed, 900);
    assert!(peer.quality.lossless);
    assert_eq!(peer.quality.container, Container::Flac);
    assert_eq!(peer.quality.bit_depth, Some(16));
    assert_eq!(peer.quality.sample_rate, Some(44_100));
    assert_eq!(peer.quality.bitrate_kbps, None);
}
