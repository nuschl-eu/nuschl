// SPDX-License-Identifier: EUPL-1.2
//! The music bot's integration card: a `nuschl/kit/1` surface with the song,
//! a progress baseline, Play/Pause and Next. The bot owns the state; the
//! client interpolates the position between revisions, so a playing song
//! sends nothing per second. A press names the revision it was drawn from,
//! and a press for a replaced revision is ignored.
use crate::player::{Player, State};
use nuschl_core::integration::{Button, Icon, KIT_DATA_ID, MAX_TEXT, Node, Style, Surface};
use nuschl_protocol::plugin::{Payload, Refusal};
use nuschl_session::connection::{Command, MAX_ACTION_TARGETS};
use std::collections::HashMap;
use tokio::{
    sync::mpsc,
    time::{Duration, Instant, sleep_until},
};

/// The surface id this bot publishes.
pub const SURFACE: u32 = 1;
/// Play or pause the room.
pub const PLAY_PAUSE: u8 = 1;
/// Skip to the next queue entry.
pub const NEXT: u8 = 2;
/// Ask for the user's own page link; the bot answers with one.
pub const WEB: u8 = 3;

/// What a press asked of the bot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressed {
    /// The player changed, and the next revision follows.
    Applied,
    /// The user asked for their page; the caller sends them the link.
    Web,
}

type Presence = (u32, u64);

/// Entry numbers belong to a single player. Each revision describes one
/// attachment and the playback state under the same player lock.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Song {
    player: usize,
    entry: u64,
    paused: bool,
    buffering: bool,
    dj: bool,
}

impl Song {
    fn current(player: usize, state: &State) -> Option<Self> {
        let playing = state.now_playing()?;
        Some(Self {
            player,
            entry: playing.entry.id,
            paused: state.paused,
            buffering: playing.buffering,
            dj: state.dj.is_some(),
        })
    }
}

/// Delivery and press keys belong to a listener on the current revision.
#[derive(Default)]
struct Listener {
    request: Option<u64>,
    last_key: Option<u32>,
}

#[derive(Default)]
pub struct Cards {
    revision: u64,
    song: Option<Song>,
    listeners: HashMap<Presence, Listener>,
    request: u64,
    retry_at: Option<Instant>,
    disabled: bool,
}

impl Cards {
    /// Wake the session even if playback stays paused through a rate limit.
    pub async fn retry_due(&self) {
        match self.retry_at {
            Some(at) => sleep_until(at).await,
            None => std::future::pending().await,
        }
    }

    /// Retry only the refused recipients of this revision. Page replies use
    /// request zero and have their own lifetime.
    pub fn refused(&mut self, request: u64, reason: Refusal) {
        if self.disabled || request == 0 {
            return;
        }
        let mut matched = false;
        for listener in self.listeners.values_mut() {
            if listener.request == Some(request) {
                listener.request = None;
                matched = true;
            }
        }
        if !matched {
            return;
        }
        match reason {
            Refusal::RateLimited { retry_after_ms } => {
                let at = Instant::now() + Duration::from_millis(retry_after_ms);
                self.retry_at = self.retry_at.max(Some(at));
            }
            // The next presence update supplies the current recipients.
            Refusal::ReceiverChanged => {}
            _ => {
                self.disabled = true;
                self.retry_at = None;
            }
        }
    }

    pub fn sync(
        &mut self,
        index: usize,
        player: &Player,
        listeners: impl Iterator<Item = Presence>,
        commands: &mpsc::Sender<Command>,
    ) {
        if self.disabled {
            return;
        }
        let mut receivers: Vec<_> = listeners.collect();
        let audience_changed = self.listeners.len() != receivers.len()
            || receivers.iter().any(|id| !self.listeners.contains_key(id));
        let state = player.state();
        let song = Song::current(index, &state);
        if self.song != song || audience_changed {
            self.song = song;
            self.revision += 1;
            self.listeners.clear();
            self.listeners
                .extend(receivers.iter().map(|&id| (id, Listener::default())));
        } else if self.retry_at.is_none() {
            return;
        }
        if self.retry_at.is_some_and(|at| at > Instant::now()) {
            return;
        }
        self.retry_at = None;
        if receivers.is_empty() {
            return;
        }
        let surface = build(&state, self.revision, self.listeners.len());
        drop(state);
        receivers.retain(|id| self.listeners[id].request.is_none());
        let Ok(bytes) = surface.encode() else { return };
        let Ok(payload) = Payload::new(KIT_DATA_ID.into(), bytes) else {
            return;
        };
        for chunk in receivers.chunks(MAX_ACTION_TARGETS) {
            self.request += 1;
            let command = Command::PluginData {
                request: self.request,
                receivers: chunk.to_vec(),
                payload: payload.clone(),
            };
            match commands.try_send(command) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    self.retry_at = Some(Instant::now() + Duration::from_millis(100));
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return,
            }
            for id in chunk {
                self.listeners.get_mut(id).unwrap().request = Some(self.request);
            }
        }
    }

    pub fn press(
        &mut self,
        index: usize,
        player: &Player,
        sender: Presence,
        action: nuschl_core::integration::Action,
    ) -> Option<Pressed> {
        let song = self.song?;
        if self.disabled || action.surface != SURFACE || action.revision != self.revision {
            return None;
        }
        let listener = self.listeners.get_mut(&sender)?;
        listener.request?;
        if listener.last_key == Some(action.key) {
            return None;
        }
        let current = |state: &State| Song::current(index, state) == Some(song);
        let result = match action.control {
            PLAY_PAUSE if player.set_paused_if(!song.paused, current) => Pressed::Applied,
            NEXT if !song.dj && player.skip_if(current) => Pressed::Applied,
            WEB if current(&player.state()) => Pressed::Web,
            _ => return None,
        };
        listener.last_key = Some(action.key);
        Some(result)
    }
}

/// The card's nodes, or an empty surface when nothing plays.
fn build(state: &State, revision: u64, listeners: usize) -> Surface {
    let mut nodes = Vec::new();
    let Some(playing) = state.now_playing() else {
        return Surface {
            id: SURFACE,
            revision,
            nodes,
        };
    };
    let track = &playing.entry.track;
    nodes.push(Node::Text {
        style: Style::Title,
        text: text(&track.title, "Untitled", MAX_TEXT),
    });
    let subtitle = track
        .artist
        .as_deref()
        .or(track.album.as_deref())
        .unwrap_or("");
    nodes.push(Node::Text {
        style: Style::Subtitle,
        text: text(subtitle, "Unknown artist", MAX_TEXT),
    });
    let status = if state.paused {
        "Paused"
    } else if playing.buffering {
        "Buffering…"
    } else {
        "Playing"
    };
    let status = match listeners {
        0 => status.to_owned(),
        1 => format!("{status} · 1 listening"),
        count => format!("{status} · {count} listening"),
    };
    nodes.push(Node::Text {
        style: Style::Body,
        text: text(&status, "Playing", MAX_TEXT),
    });
    nodes.push(Node::Progress {
        position_ms: playing.elapsed().as_millis() as u64,
        duration_ms: u64::from(track.duration.unwrap_or(0)) * 1000,
        // The room hears nothing without a listener, so the position holds.
        advancing: !state.paused && !playing.buffering && listeners > 0,
    });
    nodes.push(Node::Buttons(vec![
        // First, so every surface starts with how to hear the bot at all. The
        // client owns this control; the id never reaches the bot.
        Button {
            id: 0,
            icon: Icon::Headphones,
            label: "Listen".into(),
            enabled: true,
        },
        Button {
            id: PLAY_PAUSE,
            icon: if state.paused {
                Icon::Play
            } else {
                Icon::Pause
            },
            label: if state.paused { "Play" } else { "Pause" }.into(),
            enabled: true,
        },
        Button {
            id: NEXT,
            icon: Icon::Next,
            label: "Next".into(),
            enabled: state.dj.is_none(),
        },
        // Drawn at the right of the same row: the page carries a token minted
        // for this user, so the bot answers the press with a link.
        Button {
            id: WEB,
            icon: Icon::Web,
            label: "Web".into(),
            enabled: true,
        },
    ]));
    // The client draws its own volume for this bot; no value crosses the wire.
    nodes.push(Node::Volume);
    Surface {
        id: SURFACE,
        revision,
        nodes,
    }
}

/// A line the kit accepts: one line without control characters, `fallback`
/// when the source held nothing else, and never cut through a UTF-8 sequence.
/// Metadata arrives as the library sends it, and an empty title would make the
/// whole surface invalid, which would leave the previous card up for the song.
fn text(source: &str, fallback: &str, max: usize) -> String {
    let clean: String = source.chars().filter(|c| !c.is_control()).collect();
    let clean = clean.trim();
    let cut = clean[..clean.floor_char_boundary(max)].trim_end();
    if cut.is_empty() { fallback } else { cut }.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::tests::playing;

    #[test]
    fn text_clips_on_character_boundaries() {
        assert_eq!(text("short", "Untitled", 10), "short");
        assert_eq!(text("äöü", "Untitled", 3), "ä");
        assert_eq!(text("   ", "Untitled", 10), "Untitled");
        assert_eq!(text("äöü", "Untitled", 2), "ä");
        assert_eq!(text("äöü", "Untitled", 1), "Untitled");
    }

    #[test]
    fn text_drops_control_characters_and_keeps_a_line() {
        assert_eq!(text("Tab\there", "Untitled", 20), "Tabhere");
        assert_eq!(text("Line\nBreak", "Untitled", 20), "LineBreak");
        assert_eq!(text("", "Unknown artist", 20), "Unknown artist");
    }

    fn next_card(queue: &mut mpsc::Receiver<Command>) -> (u64, Vec<Presence>, Surface) {
        let Command::PluginData {
            request,
            receivers,
            payload,
        } = queue.try_recv().unwrap()
        else {
            panic!("expected a card");
        };
        assert_eq!(payload.data_id(), KIT_DATA_ID);
        (request, receivers, Surface::decode(payload.data()).unwrap())
    }

    const A: Presence = (1, 11);
    const B: Presence = (2, 22);

    #[test]
    fn each_listener_has_their_own_press_keys() {
        let player = playing("Song");
        let (commands, mut queue) = mpsc::channel(8);
        let mut cards = Cards::default();
        cards.sync(0, &player, [A, B].into_iter(), &commands);
        let (_, _, card) = next_card(&mut queue);
        let web = card.action(WEB, 0);
        assert_eq!(cards.press(0, &player, A, web), Some(Pressed::Web));
        assert_eq!(cards.press(0, &player, (1, 99), web), None);
        assert_eq!(
            cards.press(0, &player, B, card.action(PLAY_PAUSE, 0)),
            Some(Pressed::Applied)
        );
        assert!(player.state().paused);
        cards.sync(0, &player, [A, B].into_iter(), &commands);
        assert_eq!(cards.press(0, &player, A, web), None);
        let (_, _, paused) = next_card(&mut queue);
        let page = paused.action(WEB, 1);
        for listener in [A, B] {
            assert_eq!(cards.press(0, &player, listener, page), Some(Pressed::Web));
        }
        assert_eq!(cards.press(0, &player, A, page), None);
        assert_eq!(
            cards.press(0, &player, A, paused.action(WEB, 2)),
            Some(Pressed::Web)
        );
    }

    #[test]
    fn attaching_another_player_replaces_the_song_and_its_controls() {
        let first = playing("First");
        let second = playing("Second");
        let (commands, mut queue) = mpsc::channel(8);
        let mut cards = Cards::default();
        cards.sync(0, &first, [A].into_iter(), &commands);
        let (_, _, old) = next_card(&mut queue);
        let skip = old.action(NEXT, 0);
        assert_eq!(cards.press(1, &second, A, skip), None);
        cards.sync(1, &second, [A].into_iter(), &commands);
        let (_, _, new) = next_card(&mut queue);
        assert!(new.revision > old.revision);
        assert!(matches!(&new.nodes[0], Node::Text { text, .. } if text == "Second"));
        assert_eq!(cards.press(1, &second, A, skip), None);
        assert_eq!(
            cards.press(1, &second, A, new.action(NEXT, 1)),
            Some(Pressed::Applied)
        );
        cards.sync(1, &second, [A].into_iter(), &commands);
        assert!(next_card(&mut queue).2.nodes.is_empty());
    }

    #[test]
    fn dj_mode_disables_next_and_keeps_room_pause() {
        let player = playing("Song");
        let (commands, mut queue) = mpsc::channel(8);
        let mut cards = Cards::default();
        cards.sync(0, &player, [A].into_iter(), &commands);
        let (_, _, old) = next_card(&mut queue);
        player.set_dj(true);
        assert_eq!(cards.press(0, &player, A, old.action(NEXT, 0)), None);
        cards.sync(0, &player, [A].into_iter(), &commands);
        let (_, _, dj) = next_card(&mut queue);
        assert!(!dj.button(NEXT).unwrap().enabled);
        assert_eq!(cards.press(0, &player, A, dj.action(NEXT, 1)), None);
        assert_eq!(
            cards.press(0, &player, A, dj.action(PLAY_PAUSE, 2)),
            Some(Pressed::Applied)
        );
        assert!(player.state().paused);
    }

    #[test]
    fn permanent_refusal_stops_card_sends_for_the_connection() {
        let player = playing("Song");
        for reason in [Refusal::ServerTooOld, Refusal::EndToEnd] {
            let (commands, mut queue) = mpsc::channel(8);
            let mut cards = Cards::default();
            cards.sync(0, &player, [A].into_iter(), &commands);
            let (request, _, _) = next_card(&mut queue);
            cards.refused(request, reason);
            cards.sync(0, &player, [A].into_iter(), &commands);
            cards.sync(0, &player, [A, B].into_iter(), &commands);
            assert!(queue.is_empty());
            assert!(cards.retry_at.is_none());
        }
    }

    #[test]
    fn a_replaced_receiver_waits_for_the_current_presence() {
        let player = playing("Song");
        let (commands, mut queue) = mpsc::channel(8);
        let mut cards = Cards::default();
        cards.sync(0, &player, [A].into_iter(), &commands);
        let (request, _, card) = next_card(&mut queue);
        cards.refused(request, Refusal::ReceiverChanged);
        cards.sync(0, &player, [A].into_iter(), &commands);
        assert!(queue.is_empty());
        assert_eq!(cards.press(0, &player, A, card.action(WEB, 0)), None);
        let replacement = (A.0, A.1 + 1);
        cards.sync(0, &player, [replacement].into_iter(), &commands);
        assert_eq!(next_card(&mut queue).1, [replacement]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_queue_delivers_the_latest_revision_after_it_drains() {
        let player = playing("Song");
        let (commands, mut queue) = mpsc::channel(1);
        let mut cards = Cards::default();
        commands.try_send(Command::AcceptPluginData(true)).unwrap();
        cards.sync(0, &player, [A].into_iter(), &commands);
        player.set_paused(true);
        cards.sync(0, &player, [B].into_iter(), &commands);
        queue.try_recv().unwrap();
        cards.retry_due().await;
        cards.sync(0, &player, [B].into_iter(), &commands);
        let (_, listeners, card) = next_card(&mut queue);
        assert_eq!(listeners, [B]);
        assert_eq!(card.button(PLAY_PAUSE).unwrap().icon, Icon::Play);
        assert_eq!(cards.press(0, &player, A, card.action(WEB, 0)), None);
    }

    #[tokio::test(start_paused = true)]
    async fn only_refused_receivers_retry_at_the_session_deadline() {
        let player = playing("Song");
        let (commands, mut queue) = mpsc::channel(8);
        let mut cards = Cards::default();
        let listeners = || (1..=MAX_ACTION_TARGETS as u32 + 5).map(|id| (id, 1));
        cards.sync(0, &player, listeners(), &commands);
        let (_, first, _) = next_card(&mut queue);
        let (request, second, card) = next_card(&mut queue);
        assert_eq!((first.len(), second.len()), (MAX_ACTION_TARGETS, 5));
        cards.refused(0, Refusal::ServerTooOld);
        cards.refused(
            request,
            Refusal::RateLimited {
                retry_after_ms: 500,
            },
        );
        let start = Instant::now();
        cards.sync(0, &player, listeners(), &commands);
        assert!(queue.is_empty());
        cards.retry_due().await;
        assert_eq!(start.elapsed(), Duration::from_millis(500));
        cards.sync(0, &player, listeners(), &commands);
        let (_, retried, retry) = next_card(&mut queue);
        assert_eq!(retried, second);
        assert_eq!(retry.revision, card.revision);
        cards.refused(request, Refusal::ServerTooOld);
        cards.sync(0, &player, listeners(), &commands);
        assert!(queue.is_empty());
        assert!(!cards.disabled);
    }
}
