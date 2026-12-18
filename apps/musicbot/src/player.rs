// SPDX-License-Identifier: EUPL-1.2
//! A queue and its playback. Each player encodes once for attached Mumble
//! channels and shares unducked PCM with browser listeners; with nobody it waits.
//! In DJ mode (`dj.rs`) two decks are mixed into the same outputs.
use crate::{
    decode::{self, CHANNELS, Decoding, FRAME},
    subsonic::{Library, LibraryIdentity, Track},
};

mod dj;
mod dsp;

use axum::body::Bytes;
pub use dj::{
    DECKS, DeckSong, Dj, DjError, MAX_TRANSITION_SECONDS, MIN_TRANSITION_SECONDS, TEMPO_RANGES,
};
pub use dsp::{Curve, EQ_MAX_DB, EQ_MIN_DB};
use nuschl_ipc::musicbot::{Client, Role};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Notify, broadcast, mpsc::error::TryRecvError, watch},
    time::{Instant, sleep, sleep_until},
};

const TICK: Duration = Duration::from_millis(20);
/// Mumble's per-packet overhead (IP, UDP, encryption, voice header), rounded
/// up, at 50 packets per second.
const OVERHEAD_BPS: u32 = 64 * 8 * 50;
const MIN_BITRATE: u32 = 6_000;
/// After this many frames without audio from the decoder, talking ends.
const UNDERRUN_END: u32 = 10;
/// After this many frames without audio, viewers see the song buffering.
const UNDERRUN_SHOWN: u32 = 5;
/// A short, bounded PCM window; lagging browsers discard it and rejoin live.
const BROWSER_FRAMES: usize = 16;

/// Zero means this destination cannot support even the minimum Opus rate.
pub(crate) fn bitrate_for_bandwidth(configured: u32, bandwidth: u32) -> u32 {
    let available = bandwidth.saturating_sub(OVERHEAD_BPS);
    if available < MIN_BITRATE {
        0
    } else {
        available.min(configured.max(MIN_BITRATE))
    }
}
pub const MAX_QUEUE: usize = 5000;
pub const MAX_HISTORY: usize = 1000;
/// The longest a queue may stay quiet after the last word (the web page's limit).
pub const MAX_DUCK_HOLD: Duration = Duration::from_secs(10);
/// How much of the way to the target gain each frame goes: getting quieter
/// takes about 60 ms, getting louder again about half a second.
const DUCK_ATTACK: f32 = 0.5;
const DUCK_RELEASE: f32 = 0.08;

/// Lowering the music while people in the channel speak (voice activity,
/// not merely an open microphone: `vad.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ducking {
    pub enabled: bool,
    /// The music's volume while ducked, in percent of its normal volume.
    pub level: u8,
    /// How long the music stays quieter after the last speech.
    pub hold: Duration,
    /// How readily sound counts as speech, in percent.
    pub sensitivity: u8,
}

impl Default for Ducking {
    fn default() -> Self {
        Self {
            enabled: true,
            level: 30,
            hold: Duration::from_millis(800),
            sensitivity: 50,
        }
    }
}

/// An encoded 20 ms frame; `end` closes a transmission.
#[derive(Debug)]
pub struct Packet {
    pub opus: Vec<u8>,
    pub end: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub id: u64,
    pub track: Track,
    pub added_by: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HistoryOutcome {
    Completed,
    Skipped,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryItem {
    /// Monotonic ending-order ID, independent of the queue entry ID.
    pub id: u64,
    pub entry: Entry,
    pub source: Option<LibraryIdentity>,
    pub started_at_ms: Option<i64>,
    pub ended_at_ms: i64,
    /// Duration of frames successfully sent to either output, not track position.
    pub played_ms: u64,
    pub position_ms: u64,
    pub outcome: HistoryOutcome,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Playing {
    pub entry: Entry,
    /// The position, in frames.
    pub frames: u64,
    pub source: Option<LibraryIdentity>,
    pub started_at_ms: Option<i64>,
    pub played_ms: u64,
    /// Waiting for audio from the library.
    pub buffering: bool,
    /// Counts seeks, so that the decoder restarts at the new position.
    generation: u64,
}

impl Playing {
    /// A song about to start, at its beginning, without a library identity yet.
    fn new(entry: Entry) -> Self {
        Self {
            entry,
            frames: 0,
            source: None,
            started_at_ms: None,
            played_ms: 0,
            buffering: true,
            generation: 0,
        }
    }

    pub fn elapsed(&self) -> Duration {
        Duration::from_millis(self.frames.saturating_mul(20))
    }

    fn record_audio(&mut self, now: impl FnOnce() -> i64) {
        if self.started_at_ms.is_none() {
            self.started_at_ms = Some(now());
        }
        self.played_ms = self.played_ms.saturating_add(20);
    }
}

#[derive(Debug)]
pub struct State {
    pub current: Option<Playing>,
    pub queue: VecDeque<Entry>,
    pub paused: bool,
    pub volume: u8,
    pub ducking: Ducking,
    /// Why the last song stopped early.
    pub error: Option<String>,
    pub next_id: u64,
    pub history: VecDeque<HistoryItem>,
    pub next_history_id: u64,
    /// DJ mode, while it is on.
    pub dj: Option<Dj>,
    /// DJ mode's queue per deck, kept while DJ mode is off.
    pub deck_queues: [VecDeque<Entry>; DECKS],
}

impl State {
    fn start_next(&mut self, source: impl FnOnce(&Track) -> Option<LibraryIdentity>) -> bool {
        if self.current.is_some() || self.paused || self.dj.is_some() {
            return false;
        }
        let Some(entry) = self.queue.pop_front() else {
            return false;
        };
        self.error = None;
        let mut playing = Playing::new(entry);
        playing.source = source(&playing.entry.track);
        self.current = Some(playing);
        true
    }

    /// The song the room hears: the queue's current song or, in DJ mode, the
    /// deck song whose heard play started last (else the lead deck's song).
    pub fn now_playing(&self) -> Option<&Playing> {
        self.current
            .as_ref()
            .or_else(|| self.dj.as_ref()?.now_playing())
    }

    fn fail(
        &mut self,
        entry: u64,
        generation: u64,
        error: String,
        now: impl FnOnce() -> i64,
    ) -> bool {
        if !self.matches(entry, generation) {
            return false;
        }
        let title = &self.current.as_ref().unwrap().entry.track.title;
        let error = format!("{title}: {error}");
        self.error = Some(error.clone());
        self.finish_current(HistoryOutcome::Failed, Some(error), now);
        true
    }

    fn matches(&self, entry: u64, generation: u64) -> bool {
        self.current
            .as_ref()
            .is_some_and(|playing| playing.entry.id == entry && playing.generation == generation)
    }

    /// Completion belongs to the decoder generation, not merely its queue entry.
    fn finish(
        &mut self,
        entry: u64,
        generation: u64,
        outcome: HistoryOutcome,
        error: Option<String>,
        now: impl FnOnce() -> i64,
    ) -> bool {
        if !self.matches(entry, generation) {
            return false;
        }
        self.finish_current(outcome, error, now);
        true
    }

    fn finish_current(
        &mut self,
        outcome: HistoryOutcome,
        error: Option<String>,
        now: impl FnOnce() -> i64,
    ) {
        if let Some(playing) = self.current.take() {
            self.finish_play(playing, outcome, error, now);
        }
    }

    /// Records a finished play in the history: every failure, and other
    /// endings once audio of the play reached an output.
    fn finish_play(
        &mut self,
        playing: Playing,
        outcome: HistoryOutcome,
        error: Option<String>,
        now: impl FnOnce() -> i64,
    ) {
        if outcome != HistoryOutcome::Failed && playing.started_at_ms.is_none() {
            return;
        }
        let position_ms = playing.frames.saturating_mul(20);
        let id = self.next_history_id;
        self.next_history_id = self.next_history_id.saturating_add(1);
        self.history.push_front(HistoryItem {
            id,
            entry: playing.entry,
            source: playing.source,
            started_at_ms: playing.started_at_ms,
            ended_at_ms: now(),
            played_ms: playing.played_ms,
            position_ms,
            outcome,
            error,
        });
        self.history.truncate(MAX_HISTORY);
    }
}

/// State restored before playback starts. Entry IDs remain stable for open viewers.
pub struct Restored {
    pub paused: bool,
    pub volume: u8,
    pub ducking: Ducking,
    pub current: Option<RestoredCurrent>,
    pub queue: Vec<Entry>,
    pub deck_queues: [Vec<Entry>; DECKS],
    pub next_id: u64,
    pub history: VecDeque<HistoryItem>,
    pub next_history_id: u64,
}

pub struct RestoredCurrent {
    pub entry: Entry,
    pub position: Duration,
    pub source: Option<LibraryIdentity>,
    pub started_at_ms: Option<i64>,
    pub played_ms: u64,
}

/// Tells the web page's viewers that something changed: a counter they watch.
#[derive(Clone)]
pub struct Changes(Arc<watch::Sender<u64>>);

impl Default for Changes {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(0)))
    }
}

impl Changes {
    pub fn notify(&self) {
        self.0.send_modify(|count| *count = count.wrapping_add(1));
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.subscribe()
    }
}

pub struct Player {
    pub name: String,
    state: Mutex<State>,
    wake: Notify,
    packets: broadcast::Sender<Arc<Packet>>,
    /// The room's PCM for browser listeners.
    browser: Feed,
    /// Each deck's PCM before its channel fader, for headphone cue in a browser.
    cues: [Feed; DECKS],
    /// Bandwidth limits of the attached connections, by channel.
    limits: Mutex<BTreeMap<usize, u32>>,
    /// When somebody in an attached channel last spoke.
    speech: Mutex<Option<Instant>>,
    changes: Changes,
}

/// A channel's attachment to a player: its packets, until dropped.
pub struct Subscription {
    pub player: usize,
    pub packets: broadcast::Receiver<Arc<Packet>>,
    owner: Arc<Player>,
    channel: usize,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        lock(&self.owner.limits).remove(&self.channel);
        // One listener fewer: the position may stop advancing.
        self.owner.changes.notify();
        self.owner.wake.notify_one();
    }
}

#[derive(Clone, Debug)]
struct BrowserRecord {
    generation: u64,
    bytes: Bytes,
}

/// A bounded live PCM fanout for browsers. A reset (byte 0) starts a new
/// generation; records of an older one are dropped.
struct Feed {
    sender: broadcast::Sender<BrowserRecord>,
    generation: AtomicU64,
}

impl Feed {
    fn new() -> Self {
        Self {
            sender: broadcast::channel(BROWSER_FRAMES).0,
            generation: AtomicU64::new(0),
        }
    }

    fn listeners(&self) -> usize {
        self.sender.receiver_count()
    }

    /// Called with the state lock held, so a reset cannot precede stale PCM.
    fn reset(&self) {
        let generation = self
            .generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let _ = self.sender.send(BrowserRecord {
            generation,
            bytes: Bytes::from_static(&[0]),
        });
    }

    /// Sends one frame to the listeners; false without any.
    fn send(&self, frame: &[f32]) -> bool {
        if self.listeners() == 0 {
            return false;
        }
        let mut bytes = Vec::with_capacity(1 + FRAME * CHANNELS * 4);
        bytes.push(1);
        // The decode worker's PCM is only checked to be finite; browsers
        // get full scale at most, as the Mumble path's gain stage ensures.
        for sample in frame {
            bytes.extend_from_slice(&sample.clamp(-1.0, 1.0).to_le_bytes());
        }
        self.sender
            .send(BrowserRecord {
                generation: self.generation.load(Ordering::Acquire),
                bytes: Bytes::from(bytes),
            })
            .is_ok()
    }
}

/// Which of a player's browser streams a subscription follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Listen {
    /// What the room hears.
    Room,
    /// One deck before its channel fader.
    Cue(usize),
}

/// A browser's live PCM subscription. Dropping it releases its listener.
pub(crate) struct BrowserSubscription {
    records: Option<broadcast::Receiver<BrowserRecord>>,
    owner: Arc<Player>,
    stream: Listen,
    generation: u64,
    reset: bool,
}

impl BrowserSubscription {
    pub(crate) async fn recv(&mut self) -> Option<Bytes> {
        let owner = self.owner.clone();
        let feed = owner.feed(self.stream);
        loop {
            let generation = feed.generation.load(Ordering::Acquire);
            if self.generation != generation {
                self.records = Some(feed.sender.subscribe());
                self.generation = generation;
                self.reset = true;
            }
            if std::mem::take(&mut self.reset) {
                return Some(Bytes::from_static(&[0]));
            }
            match self.records.as_mut().unwrap().recv().await {
                Ok(record) => {
                    if record.generation == self.generation
                        && record.generation == feed.generation.load(Ordering::Acquire)
                    {
                        return Some(record.bytes);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.records = Some(feed.sender.subscribe());
                    self.reset = true;
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

impl Drop for BrowserSubscription {
    fn drop(&mut self) {
        drop(self.records.take());
        self.owner.changes.notify();
        self.owner.wake.notify_one();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn wall_clock_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis().min(i64::MAX as u128) as i64,
        Err(error) => -(error.duration().as_millis().min(i64::MAX as u128) as i64),
    }
}

impl Player {
    pub fn new(name: String, volume: u8, ducking: Ducking, changes: Changes) -> Self {
        Self {
            name,
            state: Mutex::new(State {
                current: None,
                queue: VecDeque::new(),
                paused: false,
                volume: volume.min(100),
                ducking,
                error: None,
                next_id: 1,
                history: VecDeque::new(),
                next_history_id: 1,
                dj: None,
                deck_queues: [VecDeque::new(), VecDeque::new()],
            }),
            wake: Notify::new(),
            // About a second; a slower connection skips ahead.
            packets: broadcast::channel(50).0,
            browser: Feed::new(),
            cues: [Feed::new(), Feed::new()],
            limits: Mutex::new(BTreeMap::new()),
            speech: Mutex::new(None),
            changes,
        }
    }

    /// Somebody in a channel that plays this queue speaks.
    pub fn heard_speech(&self) {
        *lock(&self.speech) = Some(Instant::now());
    }

    /// Whether the music is lowered for speech right now.
    pub fn ducked(&self, ducking: &Ducking) -> bool {
        ducking.enabled && lock(&self.speech).is_some_and(|spoken| spoken.elapsed() < ducking.hold)
    }

    pub fn set_ducking(&self, ducking: Ducking) {
        self.change(|state| {
            state.ducking = Ducking {
                level: ducking.level.min(100),
                hold: ducking.hold.min(MAX_DUCK_HOLD),
                sensitivity: ducking.sensitivity.min(100),
                ..ducking
            }
        });
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn change<R>(&self, change: impl FnOnce(&mut State) -> R) -> R {
        let result = change(&mut self.state());
        self.wake.notify_one();
        self.changes.notify();
        result
    }

    /// Attaches channel `channel`; a zero budget prevents transmission.
    pub fn subscribe(
        self: &Arc<Self>,
        index: usize,
        channel: usize,
        max_bandwidth: u32,
    ) -> Subscription {
        lock(&self.limits).insert(channel, max_bandwidth);
        let subscription = Subscription {
            player: index,
            packets: self.packets.subscribe(),
            owner: self.clone(),
            channel,
        };
        self.wake.notify_one();
        self.changes.notify();
        subscription
    }

    pub(crate) fn subscribe_browser(self: &Arc<Self>, stream: Listen) -> BrowserSubscription {
        // Register at a state boundary, not halfway through sending a frame.
        let _state = self.state();
        let feed = self.feed(stream);
        let subscription = BrowserSubscription {
            records: Some(feed.sender.subscribe()),
            owner: self.clone(),
            stream,
            generation: feed.generation.load(Ordering::Acquire),
            reset: true,
        };
        self.wake.notify_one();
        self.changes.notify();
        subscription
    }

    fn feed(&self, stream: Listen) -> &Feed {
        match stream {
            Listen::Room => &self.browser,
            Listen::Cue(deck) => &self.cues[deck.min(DECKS - 1)],
        }
    }

    /// Called with the state lock held, so a reset cannot precede stale PCM.
    fn reset_browser(&self) {
        self.browser.reset();
    }

    pub(crate) fn update_bandwidth(&self, channel: usize, bandwidth: u32) {
        let changed = {
            let mut limits = lock(&self.limits);
            if let Some(limit) = limits.get_mut(&channel) {
                if *limit == bandwidth {
                    false
                } else {
                    *limit = bandwidth;
                    true
                }
            } else {
                false
            }
        };
        if changed {
            self.wake.notify_one();
            self.changes.notify();
        }
    }

    /// Mumble channels and browsers that hear the room.
    pub fn listeners(&self) -> usize {
        self.packets.receiver_count() + self.browser.listeners()
    }

    /// Browsers that hear a deck's cue.
    pub fn cue_listeners(&self) -> [usize; DECKS] {
        [0, 1].map(|deck| self.cues[deck].listeners())
    }

    /// Adds songs in order at `index` (clamped; `None`: at the end); returns
    /// how many fit.
    pub fn enqueue(&self, tracks: Vec<Track>, added_by: &str, index: Option<usize>) -> usize {
        self.change(|state| {
            let room = MAX_QUEUE.saturating_sub(state.queue.len());
            let first = index.unwrap_or(usize::MAX).min(state.queue.len());
            let mut added = 0;
            for (at, track) in (first..).zip(tracks.into_iter().take(room)) {
                let id = state.next_id;
                state.next_id += 1;
                state.queue.insert(
                    at,
                    Entry {
                        id,
                        track,
                        added_by: added_by.to_owned(),
                    },
                );
                added += 1;
            }
            added
        })
    }

    pub fn remove(&self, entry: u64) {
        self.change(|state| state.queue.retain(|queued| queued.id != entry));
    }

    /// Moves an entry to `index` of the queue without it (clamped).
    pub fn move_to(&self, entry: u64, index: usize) {
        self.change(|state| {
            let Some(position) = state.queue.iter().position(|queued| queued.id == entry) else {
                return;
            };
            if let Some(moved) = state.queue.remove(position) {
                let index = index.min(state.queue.len());
                state.queue.insert(index, moved);
            }
        });
    }

    /// Continues the current song at `position` (clamped to its length).
    pub fn seek(&self, position: Duration) {
        self.change(|state| {
            if let Some(playing) = state.current.as_mut() {
                let length = playing
                    .entry
                    .track
                    .duration
                    .map_or(u64::MAX, |seconds| u64::from(seconds) * 50);
                playing.frames =
                    (position.as_millis() / TICK.as_millis()).min(u128::from(length)) as u64;
                playing.generation += 1;
                playing.buffering = true;
                self.reset_browser();
            }
        });
    }

    /// Restores a saved queue before it plays, retaining entry IDs and position.
    pub fn restore(&self, restored: Restored) {
        self.change(|state| {
            self.reset_browser();
            state.current = restored.current.map(|current| {
                let frames = current.position.as_millis() / TICK.as_millis();
                let length = current
                    .entry
                    .track
                    .duration
                    .map_or(u64::MAX, |seconds| u64::from(seconds) * 50);
                Playing {
                    entry: current.entry,
                    frames: frames.min(u128::from(length)) as u64,
                    source: current.source,
                    started_at_ms: current.started_at_ms,
                    played_ms: current.played_ms,
                    buffering: true,
                    generation: 0,
                }
            });
            state.queue = restored.queue.into_iter().take(MAX_QUEUE).collect();
            state.deck_queues = restored
                .deck_queues
                .map(|queue| queue.into_iter().take(MAX_QUEUE).collect());
            let largest = state
                .queue
                .iter()
                .chain(state.deck_queues.iter().flatten())
                .map(|entry| entry.id)
                .chain(state.current.iter().map(|playing| playing.entry.id))
                .max()
                .unwrap_or(0);
            state.next_id = restored.next_id.max(largest.saturating_add(1));
            state.history = restored.history;
            state
                .history
                .make_contiguous()
                .sort_unstable_by_key(|item| std::cmp::Reverse(item.id));
            state.next_history_id = restored.next_history_id.max(1).max(
                state
                    .history
                    .front()
                    .map_or(1, |item| item.id.saturating_add(1)),
            );
            state.history.truncate(MAX_HISTORY);
            state.paused = restored.paused;
            state.volume = restored.volume.min(100);
            state.ducking = restored.ducking;
        });
    }

    /// Startup restoration cannot resume a current track from a removed library.
    pub(crate) fn fail_restored(&self, error: String) {
        self.change(|state| {
            if let Some(playing) = &state.current
                && state.fail(playing.entry.id, playing.generation, error, wall_clock_ms)
            {
                self.reset_browser();
            }
        });
    }

    pub fn clear(&self) {
        self.change(|state| state.queue.clear());
    }

    /// Ends the current song; the next one starts unless paused.
    pub fn skip(&self) {
        self.skip_if(|_| true);
    }

    /// Check the card's snapshot and apply its control under one lock.
    pub fn skip_if(&self, current: impl FnOnce(&State) -> bool) -> bool {
        self.change(|state| {
            if state.current.is_none() || !current(state) {
                return false;
            }
            state.finish_current(HistoryOutcome::Skipped, None, wall_clock_ms);
            self.reset_browser();
            true
        })
    }

    pub fn set_paused(&self, paused: bool) {
        self.set_paused_if(paused, |_| true);
    }

    pub fn set_paused_if(&self, paused: bool, current: impl FnOnce(&State) -> bool) -> bool {
        self.change(|state| {
            if state.paused == paused || !current(state) {
                return false;
            }
            state.paused = paused;
            self.reset_browser();
            true
        })
    }

    pub fn set_volume(&self, volume: u8) {
        self.change(|state| state.volume = volume.min(100));
    }

    /// The bitrate for the attached connections: the configured one, or less
    /// where a server allows less.
    fn bitrate(&self, configured: u32) -> u32 {
        lock(&self.limits)
            .values()
            .map(|limit| bitrate_for_bandwidth(configured, *limit))
            .fold(configured, u32::min)
    }

    /// Send original PCM before the isolated encoder's ducked native packet.
    /// The caller holds the state lock through both outputs and accounting.
    fn broadcast_frame(
        &self,
        playing: &mut Playing,
        frame: &[f32],
        opus: Option<Vec<u8>>,
        now: impl FnOnce() -> i64,
    ) -> bool {
        let (browser_sent, native_sent) = self.send_room(frame, opus);
        if browser_sent || native_sent {
            playing.frames = playing.frames.saturating_add(1);
            playing.record_audio(now);
        }
        native_sent
    }

    /// Sends a frame to browser listeners and its Opus packet to Mumble;
    /// returns whether each output took it.
    fn send_room(&self, frame: &[f32], opus: Option<Vec<u8>>) -> (bool, bool) {
        let browser_sent = self.browser.send(frame);
        let native_sent = opus.is_some_and(|opus| {
            self.packets
                .send(Arc::new(Packet { opus, end: false }))
                .is_ok()
        });
        (browser_sent, native_sent)
    }

    fn native_bitrate(&self, configured: u32) -> u32 {
        if self.packets.receiver_count() > 0 {
            self.bitrate(configured)
        } else {
            0
        }
    }

    fn has_output(&self, configured: u32) -> bool {
        self.browser.listeners() > 0 || self.native_bitrate(configured) > 0
    }

    /// Plays the queue for as long as the program runs.
    /// `preload` is the bot's preload pool and this player's index in it.
    pub async fn run(
        self: Arc<Self>,
        libraries: Arc<Vec<Library>>,
        configured_bitrate: u32,
        codec_worker: PathBuf,
        preload: Option<(Arc<crate::preload::Pool>, usize)>,
    ) {
        let output = Output::new(
            Client::new(Role::Encode, codec_worker.clone()),
            configured_bitrate,
        );
        let start = {
            let libraries = libraries.clone();
            move |track, start| decode::start(libraries.clone(), codec_worker.clone(), track, start)
        };
        self.play(libraries, configured_bitrate, output, start, preload)
            .await
    }

    /// The playback loop; `start` starts a decoder for a song.
    async fn play(
        self: Arc<Self>,
        libraries: Arc<Vec<Library>>,
        configured_bitrate: u32,
        mut out: Output,
        mut start: impl FnMut(Track, decode::Start) -> Decoding,
        preload: Option<(Arc<crate::preload::Pool>, usize)>,
    ) {
        // At most one raw frame survives an asynchronous encode. A pause or
        // temporarily absent listener cannot consume it without advancing time.
        let mut held: Option<Vec<f32>> = None;
        let mut decoding: Option<Decoding> = None;
        let mut underrun = 0;
        let mut deadline: Option<Instant> = None;
        loop {
            if self.state().dj.is_some() {
                // The queue's decoder continues as deck A's when it plays its song.
                self.run_dj(
                    &mut out,
                    configured_bitrate,
                    &libraries,
                    &mut start,
                    (decoding.take(), held.take()),
                    preload.clone(),
                )
                .await;
                underrun = 0;
                deadline = None;
                continue;
            }
            if self.poll_decoder(&mut decoding, held.is_some()).await {
                if out.talking {
                    self.end(&mut out).await;
                }
                continue;
            }
            if out.encoder.retirement_pending() {
                if let Some(running) = decoding.as_mut() {
                    running.request_cancel();
                }
                if !self.retire_encoder(&mut out).await {
                    continue;
                }
            }
            if out.reset_encoder && !self.clear_encoder(&mut out).await {
                continue;
            }
            let replace = {
                let mut state = self.state();
                if state.start_next(|track| libraries.get(track.library).map(Library::identity)) {
                    self.reset_browser();
                    self.changes.notify();
                }
                match &state.current {
                    Some(playing) => !decoding.as_ref().is_some_and(|running| {
                        running.entry == playing.entry.id
                            && running.generation == playing.generation
                    }),
                    None => decoding.is_some(),
                }
            };
            if replace {
                held = None;
                if let Some(previous) = decoding.as_mut() {
                    let finished = previous.frames.is_closed() && previous.frames.is_empty();
                    previous.request_cancel();
                    if out.talking && !finished {
                        self.end(&mut out).await;
                    }
                    if !previous.retired() {
                        self.wait_for_retirement().await;
                        continue;
                    }
                }
                // A seek or skip may have arrived while the old read was stopping.
                let request = {
                    let mut state = self.state();
                    state.current.as_mut().map(|playing| {
                        if playing.source.is_none() {
                            playing.source = libraries
                                .get(playing.entry.track.library)
                                .map(Library::identity);
                        }
                        let start = decode::Start {
                            entry: playing.entry.id,
                            generation: playing.generation,
                            frames: playing.frames,
                        };
                        (playing.entry.track.clone(), start)
                    })
                };
                decoding = request.map(|(track, request)| start(track, request));
                underrun = 0;
                deadline = None;
            }
            let (paused, volume, ducking) = {
                let state = self.state();
                (state.paused, state.volume, state.ducking)
            };
            let Some(running) = decoding
                .as_mut()
                .filter(|_| !paused && self.has_output(configured_bitrate))
            else {
                if out.talking {
                    self.end(&mut out).await;
                }
                deadline = None;
                // Woken by changes; the timeout notices channels leaving.
                tokio::select! {
                    _ = self.wake.notified() => {}
                    _ = sleep(Duration::from_millis(500)) => {}
                }
                continue;
            };
            let next = deadline.get_or_insert_with(Instant::now);
            sleep_until(*next).await;
            *next += TICK;
            let now = Instant::now();
            if *next + TICK * 10 < now {
                // Far behind (a suspended machine): resume from now.
                *next = now;
            }
            let ducked = self.ducked(&ducking);
            if ducked != out.was_ducked {
                out.was_ducked = ducked;
                self.changes.notify();
            }
            let receive = {
                let state = self.state();
                if state.paused
                    || !self.has_output(configured_bitrate)
                    || !state.matches(running.entry, running.generation)
                {
                    continue;
                }
                held.take()
                    .map(|frame| Ok(Ok(frame)))
                    .unwrap_or_else(|| running.frames.try_recv())
            };
            match receive {
                Ok(Ok(frame)) => {
                    let bitrate = self.native_bitrate(configured_bitrate);
                    if out.talking && bitrate == 0 {
                        self.end(&mut out).await;
                    }
                    // Browser-only frames neither wait for nor reset the encoder.
                    let encoded = if bitrate > 0 {
                        let target = target_gain(volume, &ducking, ducked);
                        let next = next_gain(out.gain, target);
                        let mut samples = frame.clone();
                        apply_gain(&mut samples, out.gain, next);
                        Some((out.encoder.encode(samples, bitrate).await, next))
                    } else {
                        None
                    };
                    // Revalidate after IPC, before any broadcast/accounting.
                    // Seek, skip, pause and destination changes remain immediate
                    // while the unique encoder owns its one outstanding request.
                    let mut state = self.state();
                    if !state.matches(running.entry, running.generation) {
                        out.reset_encoder |= encoded.is_some();
                        continue;
                    }
                    if state.paused
                        || !self.has_output(configured_bitrate)
                        || (encoded.is_some() && self.native_bitrate(configured_bitrate) < bitrate)
                    {
                        held = Some(frame);
                        out.reset_encoder |= encoded.is_some();
                        continue;
                    }
                    let opus = match encoded {
                        Some((Ok(opus), next)) => {
                            out.last_bitrate = bitrate;
                            out.gain = next;
                            Some(opus)
                        }
                        Some((Err(error), _)) => {
                            if state.fail(running.entry, running.generation, error, wall_clock_ms) {
                                self.reset_browser();
                            }
                            self.changes.notify();
                            continue;
                        }
                        None => None,
                    };
                    let playing = state.current.as_mut().unwrap();
                    out.talking |= self.broadcast_frame(playing, &frame, opus, wall_clock_ms);
                    if std::mem::take(&mut playing.buffering) {
                        self.changes.notify();
                    }
                    underrun = 0;
                }
                Ok(Err(error)) => {
                    let mut state = self.state();
                    if state.fail(running.entry, running.generation, error, wall_clock_ms) {
                        self.reset_browser();
                        self.changes.notify();
                    }
                }
                Err(TryRecvError::Empty) => {
                    underrun += 1;
                    if underrun == UNDERRUN_END && out.talking {
                        self.end(&mut out).await;
                    }
                    let mut state = self.state();
                    if state.matches(running.entry, running.generation)
                        && underrun >= UNDERRUN_SHOWN
                        && let Some(playing) = state.current.as_mut()
                        && !std::mem::replace(&mut playing.buffering, true)
                    {
                        self.reset_browser();
                        self.changes.notify();
                    }
                }
                // A closed PCM pipe is not final success: the supervisor's
                // network result and actual retirement are checked above.
                Err(TryRecvError::Disconnected) => {}
            }
        }
    }

    /// Returns true while the original decoder still owns this player's slot.
    async fn poll_decoder(&self, decoding: &mut Option<Decoding>, held_frame: bool) -> bool {
        if let Some(running) = decoding.as_mut()
            && let Some(outcome) = running.poll_outcome(held_frame).await
        {
            self.decode_outcome(running.entry, running.generation, outcome);
            running.request_cancel();
        }
        if decoding.as_ref().is_some_and(Decoding::retiring) {
            if !decoding.as_ref().is_some_and(Decoding::retired) {
                self.wait_for_retirement().await;
                return true;
            }
            *decoding = None;
        }
        false
    }

    fn decode_outcome(&self, entry: u64, generation: u64, outcome: Result<(), String>) {
        let mut state = self.state();
        let changed = match outcome {
            Ok(()) => state.finish(
                entry,
                generation,
                HistoryOutcome::Completed,
                None,
                wall_clock_ms,
            ),
            Err(error) => state.fail(entry, generation, error, wall_clock_ms),
        };
        if changed {
            self.reset_browser();
            self.changes.notify();
        }
    }

    async fn wait_for_retirement(&self) {
        // The existing owner remains in its single slot. Control callbacks can
        // still update state, but no queued song/download/codec is started here.
        tokio::select! {
            _ = self.wake.notified() => {}
            _ = sleep(Duration::from_millis(50)) => {}
        }
    }

    /// A frame of silence that closes the transmission, so clients stop
    /// showing the bot as talking.
    async fn end(&self, out: &mut Output) {
        out.talking = false;
        if let Ok(opus) = out
            .encoder
            .encode(vec![0.; FRAME * CHANNELS], out.last_bitrate)
            .await
        {
            let _ = self.packets.send(Arc::new(Packet { opus, end: true }));
        }
    }

    /// Closes a retiring encoder; false while it still holds its process.
    async fn retire_encoder(&self, out: &mut Output) -> bool {
        if out.encoder.close().await.is_err() {
            self.wait_for_retirement().await;
            return false;
        }
        out.reset_encoder = false;
        true
    }

    /// Forgets the encoder's history after a frame it encoded was not sent.
    async fn clear_encoder(&self, out: &mut Output) -> bool {
        if let Err(error) = out.encoder.clear().await {
            tracing::warn!("{}: encoder reset failed: {error}", self.name);
            sleep(Duration::from_millis(500)).await;
            return false;
        }
        out.reset_encoder = false;
        true
    }
}

/// The encoder and the transmission's state, shared by queue and DJ playback.
struct Output {
    encoder: Client,
    /// Mumble shows the bot talking; a silent end frame closes it.
    talking: bool,
    last_bitrate: u32,
    /// The encoder encoded a frame that was not sent.
    reset_encoder: bool,
    /// The gain of the last frame; changes are ramped so they do not click.
    gain: f32,
    was_ducked: bool,
}

impl Output {
    fn new(encoder: Client, bitrate: u32) -> Self {
        Self {
            encoder,
            talking: false,
            last_bitrate: bitrate,
            reset_encoder: false,
            gain: 0.0,
            was_ducked: false,
        }
    }
}

/// The music's gain for a volume in percent (squared, so the slider follows
/// loudness rather than amplitude), lowered while ducked.
fn target_gain(volume: u8, ducking: &Ducking, ducked: bool) -> f32 {
    let gain = (f32::from(volume) / 100.0).powi(2);
    if ducked {
        gain * f32::from(ducking.level) / 100.0
    } else {
        gain
    }
}

/// One frame's step towards `target`: quickly down, slowly up.
fn next_gain(current: f32, target: f32) -> f32 {
    let rate = if target < current {
        DUCK_ATTACK
    } else {
        DUCK_RELEASE
    };
    let next = current + (target - current) * rate;
    // Close enough is there; otherwise the last steps never end.
    if (target - next).abs() < 1e-4 {
        target
    } else {
        next
    }
}

/// Scales a frame by a gain that moves linearly from `from` to `to`.
fn apply_gain(frame: &mut [f32], from: f32, to: f32) {
    let frames = (frame.len() / CHANNELS).max(1) as f32;
    for (index, samples) in frame.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
        let gain = from + (to - from) * (index + 1) as f32 / frames;
        for sample in samples {
            *sample = (*sample * gain).clamp(-1.0, 1.0);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track {
            library: 0,
            id: id.into(),
            title: id.into(),
            artist: None,
            album: None,
            album_id: None,
            artist_id: None,
            duration: None,
            track: None,
            suffix: None,
            content_type: None,
            cover_art: None,
            bpm: None,
        }
    }

    fn queued(player: &Player) -> Vec<String> {
        player
            .state()
            .queue
            .iter()
            .map(|entry| entry.track.id.clone())
            .collect()
    }

    fn player() -> Player {
        Player::new("test".into(), 50, Ducking::default(), Changes::default())
    }

    pub(crate) fn playing(title: &str) -> Player {
        let player = player();
        player.enqueue(vec![track(title)], "DJ", None);
        start_next(&player);
        player
    }

    fn start_next(player: &Player) -> (u64, u64) {
        let mut state = player.state();
        assert!(state.start_next(|_| None));
        let playing = state.current.as_ref().unwrap();
        (playing.entry.id, playing.generation)
    }

    #[tokio::test]
    async fn retiring_decoder_keeps_its_slot_while_controls_remain_responsive() {
        let player = player();
        player.enqueue(vec![track("first"), track("next")], "ada", None);
        let (entry, generation) = start_next(&player);
        let decode::tests::Controlled {
            mut decoding,
            sender: _sender,
            terminal,
            finish,
        } = decode::tests::controlled();
        decoding.entry = entry;
        decoding.generation = generation;
        let mut slot = Some(decoding);
        terminal.send(Err("decoder stopped".into())).unwrap();
        assert!(player.poll_decoder(&mut slot, false).await);
        assert_eq!(queued(&player), ["next"]);
        assert_eq!(player.state().history[0].outcome, HistoryOutcome::Failed);
        player.set_paused(true);
        player.set_volume(17);
        player.enqueue(vec![track("later")], "ada", None);
        assert_eq!(player.state().volume, 17);
        for _ in 0..3 {
            assert!(player.poll_decoder(&mut slot, false).await);
            assert_eq!(slot.as_ref().unwrap().entry, entry);
            assert_eq!(queued(&player), ["next", "later"]);
        }
        finish.send(Ok(())).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while player.poll_decoder(&mut slot, false).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(slot.is_none());
        player.set_paused(false);
        assert!(player.state().start_next(|_| None));
        assert_eq!(
            player.state().current.as_ref().unwrap().entry.track.id,
            "next"
        );
    }

    #[test]
    fn decode_outcome_cannot_finish_or_fail_a_replacement_generation() {
        let player = player();
        player.enqueue(vec![track("a")], "ada", None);
        let (entry, generation) = start_next(&player);
        player.seek(Duration::from_secs(2));
        player.decode_outcome(entry, generation, Ok(()));
        player.decode_outcome(entry, generation, Err("old failure".into()));
        assert!(player.state().current.is_some());
        assert!(player.state().history.is_empty());
        assert!(player.state().error.is_none());
        player.decode_outcome(entry, generation + 1, Err("late network failure".into()));
        assert_eq!(player.state().history[0].outcome, HistoryOutcome::Failed);
    }

    #[tokio::test]
    async fn decoder_done_is_not_successful_history_before_the_final_read_result() {
        let player = player();
        player.enqueue(vec![track("a")], "ada", None);
        let (entry, generation) = start_next(&player);
        let decode::tests::Controlled {
            mut decoding,
            sender: _sender,
            terminal,
            finish,
        } = decode::tests::controlled();
        decoding.entry = entry;
        decoding.generation = generation;
        let mut slot = Some(decoding);
        terminal.send(Ok(())).unwrap();
        assert!(!player.poll_decoder(&mut slot, false).await);
        assert!(player.state().history.is_empty());
        assert!(player.state().current.is_some());
        finish
            .send(Err("late network read failure".into()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while slot.is_some() {
                player.poll_decoder(&mut slot, false).await;
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(player.state().history[0].outcome, HistoryOutcome::Failed);
        assert!(
            player.state().history[0]
                .error
                .as_ref()
                .unwrap()
                .contains("late network")
        );
    }

    fn audio(player: &Player, entry: u64, generation: u64, now: impl FnOnce() -> i64) -> bool {
        let mut state = player.state();
        if state.paused || !state.matches(entry, generation) {
            return false;
        }
        player.broadcast_frame(
            state.current.as_mut().unwrap(),
            &[0.0; FRAME * CHANNELS],
            Some(vec![1, 2, 3]),
            now,
        )
    }

    fn browser_audio(player: &Player, entry: u64, generation: u64, sample: f32) -> bool {
        let mut state = player.state();
        if state.paused || !player.has_output(96_000) || !state.matches(entry, generation) {
            return false;
        }
        let playing = state.current.as_mut().unwrap();
        let before = playing.frames;
        player.broadcast_frame(playing, &[sample; FRAME * CHANNELS], None, || 1000);
        playing.frames > before
    }

    fn pcm(record: &Bytes) -> Vec<f32> {
        assert_eq!(record.len(), 1 + FRAME * CHANNELS * 4);
        assert_eq!(record[0], 1);
        record[1..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect()
    }

    #[tokio::test]
    async fn browser_listeners_bypass_native_bandwidth_and_release_playback() {
        let player = Arc::new(player());
        let native = player.subscribe(0, 0, 0);
        assert!(!player.has_output(96_000));
        let mut browser = player.subscribe_browser(Listen::Room);
        assert_eq!(player.listeners(), 2);
        assert!(player.has_output(96_000));
        assert_eq!(browser.recv().await.unwrap().as_ref(), &[0]);
        player.enqueue(vec![track("a")], "ada", None);
        let (entry, generation) = start_next(&player);
        assert!(browser_audio(&player, entry, generation, 0.5));
        assert!(
            pcm(&browser.recv().await.unwrap())
                .iter()
                .all(|sample| *sample == 0.5)
        );
        assert_eq!(player.state().current.as_ref().unwrap().played_ms, 20);
        drop(native);
        assert_eq!(player.listeners(), 1);
        assert!(
            player.has_output(96_000),
            "a browser alone keeps playback active"
        );
        assert!(browser_audio(&player, entry, generation, 0.25));
        drop(browser);
        assert_eq!(player.listeners(), 0);
        assert!(!player.has_output(96_000));
        assert!(!browser_audio(&player, entry, generation, 1.0));
        let state = player.state();
        let playing = state.current.as_ref().unwrap();
        assert_eq!((playing.frames, playing.played_ms), (2, 40));
    }

    #[tokio::test]
    async fn browsers_share_original_pcm_and_dual_outputs_count_once() {
        let player = Arc::new(player());
        let mut native = player.subscribe(0, 0, u32::MAX);
        let mut first = player.subscribe_browser(Listen::Room);
        let mut second = player.subscribe_browser(Listen::Room);
        assert_eq!(first.recv().await.unwrap().as_ref(), &[0]);
        assert_eq!(second.recv().await.unwrap().as_ref(), &[0]);
        player.enqueue(vec![track("a")], "ada", None);
        start_next(&player);
        let original: Vec<f32> = (0..FRAME * CHANNELS)
            .map(|sample| {
                ((sample / CHANNELS) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.8
            })
            .collect();
        {
            let mut state = player.state();
            assert!(player.broadcast_frame(
                state.current.as_mut().unwrap(),
                &original,
                Some(vec![7, 8, 9]),
                || 1000
            ));
        }
        let a = first.recv().await.unwrap();
        let b = second.recv().await.unwrap();
        assert_eq!(
            a.as_ptr(),
            b.as_ptr(),
            "all browsers share one serialized allocation"
        );
        assert_eq!(pcm(&a), original);
        assert_eq!(native.packets.try_recv().unwrap().opus, [7, 8, 9]);
        {
            let mut state = player.state();
            let playing = state.current.as_mut().unwrap();
            assert_eq!((playing.frames, playing.played_ms), (1, 20));
            assert!(
                !player.broadcast_frame(playing, &original, None, || panic!("already started"))
            );
            assert_eq!(
                (playing.frames, playing.played_ms),
                (2, 40),
                "a frame without native audio still counts browser delivery"
            );
        }
        player.skip();
        assert_eq!(player.state().history[0].played_ms, 40);
    }

    #[tokio::test]
    async fn browser_pcm_is_clamped_to_full_scale() {
        let player = Arc::new(player());
        let mut browser = player.subscribe_browser(Listen::Room);
        assert_eq!(browser.recv().await.unwrap().as_ref(), &[0]);
        player.enqueue(vec![track("a")], "ada", None);
        start_next(&player);
        let frame: Vec<f32> = (0..FRAME * CHANNELS)
            .map(|index| match index % 4 {
                0 => 1e30,
                1 => -7.5,
                2 => 0.25,
                _ => -1.0,
            })
            .collect();
        {
            let mut state = player.state();
            player.broadcast_frame(state.current.as_mut().unwrap(), &frame, None, || 1000);
        }
        let sent = pcm(&browser.recv().await.unwrap());
        assert!(sent.iter().all(|sample| (-1.0..=1.0).contains(sample)));
        assert_eq!(&sent[..4], &[1.0, -1.0, 0.25, -1.0]);
    }

    #[tokio::test]
    async fn browser_seek_pause_and_skip_reset_without_stale_audio() {
        let player = Arc::new(player());
        let mut browser = player.subscribe_browser(Listen::Room);
        assert_eq!(browser.recv().await.unwrap().as_ref(), &[0]);
        player.enqueue(vec![track("a"), track("b")], "ada", None);
        let (entry, generation) = start_next(&player);
        assert!(browser_audio(&player, entry, generation, 0.1));
        player.seek(Duration::from_secs(2));
        assert!(!browser_audio(&player, entry, generation, 0.2));
        assert_eq!(browser.recv().await.unwrap().as_ref(), &[0]);
        assert!(browser_audio(&player, entry, generation + 1, 0.3));
        assert!(
            pcm(&browser.recv().await.unwrap())
                .iter()
                .all(|sample| *sample == 0.3)
        );
        assert!(browser_audio(&player, entry, generation + 1, 0.4));
        player.set_paused(true);
        assert_eq!(browser.recv().await.unwrap().as_ref(), &[0]);
        assert!(!browser_audio(&player, entry, generation + 1, 0.5));
        player.set_paused(false);
        assert_eq!(browser.recv().await.unwrap().as_ref(), &[0]);
        assert!(browser_audio(&player, entry, generation + 1, 0.6));
        player.skip();
        assert_eq!(browser.recv().await.unwrap().as_ref(), &[0]);
        assert!(!browser_audio(&player, entry, generation + 1, 0.7));
        let (next, next_generation) = start_next(&player);
        assert!(browser_audio(&player, next, next_generation, 0.8));
        assert!(
            pcm(&browser.recv().await.unwrap())
                .iter()
                .all(|sample| *sample == 0.8)
        );
    }

    #[tokio::test]
    async fn slow_browser_resets_and_discards_backlog_at_the_live_edge() {
        let player = Arc::new(player());
        let mut browser = player.subscribe_browser(Listen::Room);
        assert_eq!(browser.recv().await.unwrap().as_ref(), &[0]);
        player.enqueue(vec![track("a")], "ada", None);
        let (entry, generation) = start_next(&player);
        for _ in 0..BROWSER_FRAMES * 4 {
            assert!(browser_audio(&player, entry, generation, 0.1));
        }
        assert_eq!(browser.recv().await.unwrap().as_ref(), &[0]);
        assert!(browser_audio(&player, entry, generation, 0.9));
        assert!(
            pcm(&browser.recv().await.unwrap())
                .iter()
                .all(|sample| *sample == 0.9)
        );
    }

    #[test]
    fn history_counts_successful_packets_once_for_a_shared_queue() {
        let player = Arc::new(player());
        player.enqueue(vec![track("a")], "ada", None);
        let (entry, generation) = start_next(&player);
        assert!(!audio(&player, entry, generation, || panic!(
            "no receiver, no start clock"
        )));
        assert_eq!(player.state().current.as_ref().unwrap().started_at_ms, None);
        let mut first = player.subscribe(0, 1, u32::MAX);
        let mut second = player.subscribe(0, 2, u32::MAX);
        assert!(audio(&player, entry, generation, || 1000));
        assert!(audio(&player, entry, generation, || panic!(
            "read clock only at start"
        )));
        assert_eq!(first.packets.try_recv().unwrap().opus, [1, 2, 3]);
        assert_eq!(second.packets.try_recv().unwrap().opus, [1, 2, 3]);
        player.set_paused(true);
        assert!(!audio(&player, entry, generation, || panic!("paused")));
        player.set_paused(false);
        player.seek(Duration::from_secs(4));
        assert!(!audio(&player, entry, generation, || panic!(
            "stale seek audio"
        )));
        assert!(audio(&player, entry, generation + 1, || panic!(
            "seek retains start"
        )));
        let mut state = player.state();
        assert!(state.finish(
            entry,
            generation + 1,
            HistoryOutcome::Completed,
            None,
            || 5000
        ));
        assert!(!state.finish(
            entry,
            generation + 1,
            HistoryOutcome::Completed,
            None,
            || panic!("duplicate EOF")
        ));
        assert_eq!(state.history.len(), 1);
        let item = &state.history[0];
        assert_eq!(item.started_at_ms, Some(1000));
        assert_eq!(item.ended_at_ms, 5000);
        assert_eq!(
            item.played_ms, 60,
            "not listener count, pauses or sought position"
        );
        assert_eq!(item.position_ms, 4020);
        assert_eq!(item.outcome, HistoryOutcome::Completed);
        assert_eq!(state.next_history_id, 2);
    }

    #[test]
    fn stale_seek_completion_and_failure_cannot_end_the_current_play() {
        let player = Arc::new(player());
        let _listener = player.subscribe(0, 0, u32::MAX);
        player.enqueue(vec![track("a"), track("b")], "ada", None);
        let (entry, generation) = start_next(&player);
        assert!(audio(&player, entry, generation, || 10));
        player.seek(Duration::from_secs(2));
        {
            let mut state = player.state();
            assert!(!state.finish(
                entry,
                generation,
                HistoryOutcome::Completed,
                None,
                || panic!("stale EOF")
            ));
            assert!(
                !state.fail(entry, generation, "old decoder".into(), || panic!(
                    "stale error"
                ))
            );
            assert!(!state.finish(
                entry + 1,
                generation + 1,
                HistoryOutcome::Completed,
                None,
                || panic!("wrong entry")
            ));
            assert!(state.history.is_empty());
            assert!(state.error.is_none());
            assert!(state.fail(entry, generation + 1, "decode failed".into(), || 20));
            assert!(!state.finish(
                entry,
                generation + 1,
                HistoryOutcome::Completed,
                None,
                || panic!("error already archived")
            ));
        }
        let (next, next_generation) = start_next(&player);
        let state = player.state();
        assert_eq!(next, entry + 1);
        assert_eq!(next_generation, 0);
        assert!(
            state.error.is_none(),
            "a new song clears only the live error"
        );
        assert_eq!(state.history[0].error.as_deref(), Some("a: decode failed"));
        assert_eq!(state.history[0].outcome, HistoryOutcome::Failed);
        assert_eq!(state.history[0].played_ms, 20);
        assert_eq!(state.history[0].position_ms, 2000);
    }

    #[test]
    fn a_restored_play_resumes_its_original_start_and_packet_duration() {
        let player = Arc::new(player());
        let source = LibraryIdentity {
            name: "original library".into(),
            url: "http://library.example".into(),
        };
        player.restore(Restored {
            paused: true,
            volume: 50,
            ducking: Ducking::default(),
            current: Some(RestoredCurrent {
                entry: Entry {
                    id: 41,
                    track: track("a"),
                    added_by: "ada".into(),
                },
                position: Duration::from_secs(5),
                source: Some(source.clone()),
                started_at_ms: Some(1000),
                played_ms: 80,
            }),
            queue: Vec::new(),
            deck_queues: Default::default(),
            next_id: 42,
            history: VecDeque::new(),
            next_history_id: 1,
        });
        let _listener = player.subscribe(0, 0, u32::MAX);
        assert!(!audio(&player, 41, 0, || panic!("restored pause")));
        player.set_paused(false);
        assert!(audio(&player, 41, 0, || panic!(
            "restart must not reset first audio"
        )));
        player.seek(Duration::from_secs(2));
        assert!(audio(&player, 41, 1, || panic!(
            "seek must not reset first audio"
        )));
        let mut state = player.state();
        assert!(state.finish(41, 1, HistoryOutcome::Completed, None, || 9000));
        assert_eq!(state.history.len(), 1);
        let item = &state.history[0];
        assert_eq!(item.started_at_ms, Some(1000));
        assert_eq!(
            item.played_ms, 120,
            "saved audio plus only two newly broadcast packets"
        );
        assert_eq!(item.position_ms, 2020);
        assert_eq!(item.source.as_ref(), Some(&source));
        assert_eq!(item.entry.id, 41);
        assert_eq!(state.next_history_id, 2);
    }

    #[test]
    fn queued_removals_and_unplayed_skips_do_not_create_history() {
        let player = Arc::new(player());
        player.enqueue(
            vec![track("removed"), track("skipped"), track("cleared")],
            "ada",
            None,
        );
        let removed = player.state().queue[0].id;
        player.remove(removed);
        start_next(&player);
        player.skip();
        player.clear();
        player.skip();
        player.enqueue(vec![track("empty")], "ada", None);
        let (empty, generation) = start_next(&player);
        player.seek(Duration::from_secs(4));
        assert!(player.state().finish(
            empty,
            generation + 1,
            HistoryOutcome::Completed,
            None,
            || panic!("never-started EOF is not a play"),
        ));
        {
            let state = player.state();
            assert!(state.history.is_empty());
            assert_eq!(state.next_history_id, 1);
        }
        player.enqueue(vec![track("failed")], "ada", None);
        let (entry, generation) = start_next(&player);
        assert!(
            player
                .state()
                .fail(entry, generation, "no audio".into(), || 100)
        );
        {
            let state = player.state();
            let failed = &state.history[0];
            assert_eq!(failed.started_at_ms, None);
            assert_eq!(failed.played_ms, 0);
            assert_eq!(failed.outcome, HistoryOutcome::Failed);
        }
        let _listener = player.subscribe(0, 0, u32::MAX);
        player.enqueue(vec![track("played")], "ada", None);
        let (entry, generation) = start_next(&player);
        assert!(audio(&player, entry, generation, || 200));
        player.skip();
        player.skip();
        let state = player.state();
        assert_eq!(state.history.len(), 2);
        assert_eq!(state.history[0].outcome, HistoryOutcome::Skipped);
        assert_eq!(state.history[0].played_ms, 20);
        assert_eq!(state.history[0].id, 2);
        assert_eq!(state.next_history_id, 3);
    }

    #[test]
    fn retained_history_is_newest_first_with_monotonic_ending_ids() {
        let player = player();
        for n in 0..MAX_HISTORY + 3 {
            player.enqueue(vec![track(&n.to_string())], "ada", None);
            let (entry, generation) = start_next(&player);
            assert!(
                player
                    .state()
                    .fail(entry, generation, "failed".into(), || n as i64)
            );
        }
        let state = player.state();
        assert_eq!(state.history.len(), MAX_HISTORY);
        assert_eq!(state.history.front().unwrap().id, (MAX_HISTORY + 3) as u64);
        assert_eq!(state.history.back().unwrap().id, 4);
        assert_eq!(state.next_history_id, (MAX_HISTORY + 4) as u64);
        assert!(
            state
                .history
                .iter()
                .zip(state.history.iter().skip(1))
                .all(|(newer, older)| newer.id == older.id + 1)
        );
    }

    #[test]
    fn a_racing_skip_waits_for_the_transmitted_packet_to_be_recorded() {
        let player = Arc::new(player());
        let mut listener = player.subscribe(0, 0, u32::MAX);
        player.enqueue(vec![track("a")], "ada", None);
        let (entry, generation) = start_next(&player);
        let mut state = player.state();
        let (ready, started) = std::sync::mpsc::channel();
        let skipping = player.clone();
        let thread = std::thread::spawn(move || {
            ready.send(()).unwrap();
            skipping.skip();
        });
        started.recv().unwrap();
        assert!(player.broadcast_frame(
            state.current.as_mut().unwrap(),
            &[0.0; FRAME * CHANNELS],
            Some(vec![1]),
            || 100,
        ));
        assert!(
            state.history.is_empty(),
            "skip cannot finish while sending holds the state lock"
        );
        drop(state);
        thread.join().unwrap();
        assert_eq!(listener.packets.try_recv().unwrap().opus, [1]);
        assert!(!audio(&player, entry, generation, || panic!(
            "stale skip audio"
        )));
        assert!(matches!(
            listener.packets.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        let state = player.state();
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].played_ms, 20);
        assert_eq!(state.history[0].outcome, HistoryOutcome::Skipped);
    }

    #[test]
    fn moving_places_the_entry_at_the_index_of_the_queue_without_it() {
        let player = player();
        player.enqueue(
            vec![track("a"), track("b"), track("c"), track("d")],
            "ada",
            None,
        );
        let ids: Vec<u64> = player.state().queue.iter().map(|entry| entry.id).collect();
        // Dragging "a" below "c": index 2 of [b, c, d].
        player.move_to(ids[0], 2);
        assert_eq!(queued(&player), ["b", "c", "a", "d"]);
        player.move_to(ids[3], 0);
        assert_eq!(queued(&player), ["d", "b", "c", "a"]);
        player.move_to(ids[1], 99);
        assert_eq!(queued(&player), ["d", "c", "a", "b"]);
        player.move_to(12345, 0);
        player.remove(ids[0]);
        assert_eq!(queued(&player), ["d", "c", "b"]);
    }

    #[test]
    fn songs_are_inserted_in_order_where_dropped() {
        let player = player();
        player.enqueue(vec![track("a"), track("b")], "ada", None);
        player.enqueue(vec![track("one"), track("two")], "ada", Some(1));
        assert_eq!(queued(&player), ["a", "one", "two", "b"]);
        player.enqueue(vec![track("first")], "ada", Some(0));
        player.enqueue(vec![track("last")], "ada", Some(99));
        assert_eq!(queued(&player), ["first", "a", "one", "two", "b", "last"]);
    }

    #[test]
    fn queue_is_bounded() {
        let player = player();
        let many = (0..MAX_QUEUE + 3).map(|n| track(&n.to_string())).collect();
        assert_eq!(player.enqueue(many, "ada", None), MAX_QUEUE);
        assert_eq!(player.enqueue(vec![track("x")], "ada", Some(0)), 0);
    }

    #[test]
    fn seeking_restarts_decoding_at_the_position_within_the_song() {
        let player = player();
        let mut song = track("a");
        song.duration = Some(10);
        player.restore(Restored {
            paused: false,
            volume: 50,
            ducking: Ducking::default(),
            current: Some(RestoredCurrent {
                entry: Entry {
                    id: 1,
                    track: song,
                    added_by: "ada".into(),
                },
                position: Duration::ZERO,
                source: None,
                started_at_ms: None,
                played_ms: 0,
            }),
            queue: Vec::new(),
            deck_queues: Default::default(),
            next_id: 2,
            history: VecDeque::new(),
            next_history_id: 1,
        });
        let generation = player.state().current.as_ref().unwrap().generation;
        player.seek(Duration::from_millis(4_010));
        let state = player.state();
        let playing = state.current.as_ref().unwrap();
        assert_eq!(playing.elapsed(), Duration::from_secs(4));
        assert_eq!(playing.generation, generation + 1);
        drop(state);
        player.seek(Duration::from_secs(60));
        assert_eq!(
            player.state().current.as_ref().unwrap().elapsed(),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn changes_reach_viewers() {
        let changes = Changes::default();
        let mut watching = changes.subscribe();
        let player = Arc::new(Player::new("test".into(), 50, Ducking::default(), changes));
        player.set_volume(70);
        assert!(watching.has_changed().unwrap());
        watching.borrow_and_update();
        let attached = player.subscribe(0, 0, u32::MAX);
        assert!(watching.has_changed().unwrap());
        watching.borrow_and_update();
        drop(attached);
        assert!(
            watching.has_changed().unwrap(),
            "a listener leaving is a change"
        );
    }

    #[test]
    fn bitrate_follows_the_strictest_server() {
        let player = Arc::new(player());
        assert_eq!(player.bitrate(96_000), 96_000);
        let generous = player.subscribe(0, 0, 558_000);
        let strict = player.subscribe(0, 1, 72_000);
        assert_eq!(player.bitrate(96_000), 72_000 - OVERHEAD_BPS);
        player.update_bandwidth(1, 32_000);
        assert_eq!(player.bitrate(96_000), 6_400);
        player.update_bandwidth(1, OVERHEAD_BPS + MIN_BITRATE - 1);
        assert_eq!(player.bitrate(96_000), 0);
        player.update_bandwidth(1, OVERHEAD_BPS + MIN_BITRATE);
        assert_eq!(player.bitrate(96_000), MIN_BITRATE);
        drop(strict);
        assert_eq!(player.bitrate(96_000), 96_000);
        player.update_bandwidth(0, 0);
        assert_eq!(player.bitrate(96_000), 0);
        player.update_bandwidth(0, 558_000);
        assert_eq!(player.bitrate(96_000), 96_000);
        drop(generous);
        assert_eq!(player.listeners(), 0);
    }

    #[test]
    fn bandwidth_never_raises_the_codec_rate_past_the_server_budget() {
        for (bandwidth, expected) in [
            (0, 0),
            (OVERHEAD_BPS, 0),
            (OVERHEAD_BPS + MIN_BITRATE - 1, 0),
            (OVERHEAD_BPS + MIN_BITRATE, MIN_BITRATE),
            (32_000, 6_400),
            (72_000, 46_400),
            (121_600, 96_000),
        ] {
            let rate = bitrate_for_bandwidth(96_000, bandwidth);
            assert_eq!(rate, expected);
            if rate > 0 {
                assert!(rate + OVERHEAD_BPS <= bandwidth);
            }
        }
    }

    #[test]
    fn ducking_lowers_quickly_and_recovers_slowly() {
        let ducking = Ducking::default();
        let normal = target_gain(100, &ducking, false);
        let ducked = target_gain(100, &ducking, true);
        assert_eq!((normal, ducked), (1.0, 0.3));
        assert_eq!(
            target_gain(
                100,
                &Ducking {
                    level: 0,
                    ..ducking
                },
                true
            ),
            0.0
        );
        // Down to within 5 % of the ducked level in five frames (100 ms).
        let mut gain = normal;
        for _ in 0..5 {
            gain = next_gain(gain, ducked);
        }
        assert!(gain - ducked < 0.05 * (normal - ducked), "{gain}");
        // Back up takes longer than 200 ms but arrives.
        for _ in 0..10 {
            gain = next_gain(gain, normal);
        }
        assert!(gain < 0.9, "{gain}");
        for _ in 0..200 {
            gain = next_gain(gain, normal);
        }
        assert_eq!(gain, normal);
    }

    #[test]
    fn a_gain_change_is_ramped_within_the_frame() {
        let mut frame = vec![1.0; FRAME * CHANNELS];
        apply_gain(&mut frame, 1.0, 0.0);
        // Both channels of a frame get the same gain; it falls monotonically.
        assert_eq!(frame[0], frame[1]);
        assert!(
            frame
                .chunks(2)
                .zip(frame.chunks(2).skip(1))
                .all(|(a, b)| b[0] <= a[0])
        );
        assert_eq!(frame[FRAME * CHANNELS - 1], 0.0);
        assert!(frame[0] > 0.99);
    }

    #[tokio::test(start_paused = true)]
    async fn speech_ducks_for_the_hold_time_only() {
        let player = player();
        let ducking = player.state().ducking;
        assert!(!player.ducked(&ducking));
        player.heard_speech();
        assert!(player.ducked(&ducking));
        assert!(!player.ducked(&Ducking {
            enabled: false,
            ..ducking
        }));
        tokio::time::advance(ducking.hold).await;
        assert!(!player.ducked(&ducking));
    }
}
