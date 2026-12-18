// SPDX-License-Identifier: EUPL-1.2
//! The core: one task owns every room, every peer's WebRTC state (str0m in RTP
//! mode) and the one UDP socket. It forwards RTP packets from a publisher to
//! each subscriber with their payload and timestamp unchanged, in the codec the
//! publisher negotiated (AV1, VP9 or Opus); it never decrypts, depacketizes or
//! transcodes. A source whose packets carry the Dependency Descriptor reaches
//! each receiver in the decode target chosen for it (`quality`), with the
//! marker on the last packet of each temporal unit the receiver gets. Each
//! subscriber gets its own sequence numbers from zero: frames it skips leave no
//! gap.

use crate::{
    config::Config,
    protocol::{
        self, ClientMessage, Decoders, Mode, PeerInfo, ServerMessage, Track, TurnCredentials,
        VideoLimit, Welcome,
    },
    quality,
    rooms::{self, Bucket, Join, Nonce, PeerId, Refusal, RoomId, Rooms},
    routing::Routing,
    traffic::Traffic,
};
use nuschl_stream_quality::{
    DecodeCapacity, Kind, QualityRequest, Throttle, budget,
    dd::{self, Choice},
};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use str0m::{
    Candidate, Event, IceConnectionState, Input, Output, PacerReason, Reason, Rtc,
    bwe::{Bitrate, BweKind},
    change::{SdpAnswer, SdpOffer, SdpPendingOffer},
    format::{Codec, CodecConfig, FormatParams, PayloadParams},
    media::{Direction, Frequency, KeyframeRequestKind, MediaKind, Mid, Pt, Rid},
    net::{Protocol, Receive},
    rtp::{RtpPacket, RtpWrite},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
};

/// The payload types of the AV1 format with level-idx 9, unused by str0m's defaults.
const PT_AV1_LEVEL_9: u8 = 47;
const PT_AV1_LEVEL_9_RTX: u8 = 48;
/// Regular keyframe requests share this cooldown across a source's viewers.
const KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);
/// Give the publisher time to answer and let RTX fill any gaps in that picture.
const KEYFRAME_RETRY: Duration = Duration::from_millis(500);
const KEYFRAME_REPAIR_GRACE: Duration = Duration::from_millis(125);
/// Per-packet overhead counted against media budgets (IP, UDP, SRTP).
const PACKET_OVERHEAD: usize = 48;
/// The largest UDP datagram read; longer ones are dropped.
pub const MAX_DATAGRAM: usize = 2048;
/// A subscribe connection's bandwidth estimate before its first measurement.
const INITIAL_ESTIMATE: u64 = 2_000_000;
/// Immediate sends a connection may service before returning to socket and signalling I/O.
const PACER_BATCH: usize = 16;
/// Heap entries serviced before the event loop checks the other inputs again.
const TIMEOUT_BATCH: usize = 32;

pub enum Command {
    Join {
        id: PeerId,
        client: IpAddr,
        nonce: Nonce,
        join: Join,
        out: mpsc::Sender<ServerMessage>,
    },
    Message {
        id: PeerId,
        message: ClientMessage,
    },
    Leave {
        id: PeerId,
    },
    /// The creator's device renews the lease of `room` or ends it; the reply is
    /// the HTTP status.
    Lease {
        room: RoomId,
        host_key: rooms::Key,
        end: bool,
        reply: oneshot::Sender<u16>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Leg {
    Publish,
    Subscribe,
}

struct Source {
    mid: Mid,
    kind: MediaKind,
    /// Video sources only.
    video: Option<quality::Video>,
    /// The simulcast layer forwarded, fixed by the first packet.
    layer: Option<Option<Rid>>,
    keyframes: Keyframes,
}

#[derive(Default)]
struct Keyframes {
    last: Option<Instant>,
    replacement: Option<Replacement>,
    awaiting: bool,
}

struct Replacement {
    id: (u64, u16),
    first: u64,
    highest: u64,
    packets: u64,
    end: bool,
    missing_since: Option<Instant>,
}

impl Keyframes {
    fn regular(&self, now: Instant) -> bool {
        self.last
            .is_none_or(|at| now.saturating_duration_since(at) >= KEYFRAME_INTERVAL)
    }

    fn retry(&self, now: Instant) -> bool {
        self.last
            .is_some_and(|at| now.saturating_duration_since(at) >= KEYFRAME_RETRY)
            && self
                .replacement
                .as_ref()
                .and_then(|picture| picture.missing_since)
                .is_some_and(|at| now.saturating_duration_since(at) >= KEYFRAME_REPAIR_GRACE)
    }

    fn sent(&mut self, now: Instant) {
        self.awaiting = self.regular(now);
        if self.awaiting {
            self.last = Some(now);
        }
        self.replacement = None;
    }

    /// Observe the publisher's original sequence space. str0m emits each
    /// sequence once and gives a repaired packet its original number.
    fn packet(&mut self, frame: dd::Frame, timestamp: u64, seq: u64, now: Instant) {
        if !self.awaiting || frame.layer.spatial != 0 || frame.references().next().is_some() {
            return;
        }
        let id = (timestamp, frame.number);
        if let Some(picture) = &mut self.replacement
            && picture.id == id
            && seq >= picture.first
        {
            picture.highest = picture.highest.max(seq);
            picture.packets += 1;
            picture.end |= frame.end;
            if picture.packets <= picture.highest - picture.first {
                picture.missing_since.get_or_insert(now);
            } else {
                picture.missing_since = None;
                if picture.end {
                    self.awaiting = false;
                    self.replacement = None;
                }
            }
        } else if frame.start && !frame.late {
            self.awaiting = !frame.end;
            self.replacement = self.awaiting.then_some(Replacement {
                id,
                first: seq,
                highest: seq,
                packets: 1,
                end: false,
                missing_since: None,
            });
        }
    }
}

struct Forward {
    from: PeerId,
    source: Mid,
    kind: MediaKind,
    /// `camera`, `screen` or `audio`.
    label: &'static str,
    /// The receiver-side mid, once offered.
    mid: Option<Mid>,
    open: bool,
    stopping: bool,
    /// When the allocation first left this source without a share.
    unallocated_since: Option<Instant>,
    view: quality::View,
}

struct Peer {
    room: RoomId,
    decoders: Decoders,
    out: mpsc::Sender<ServerMessage>,
    publish: Option<Rtc>,
    subscribe: Rtc,
    pending: Option<SdpPendingOffer>,
    /// Whether the subscribe connection has offered its data channel, which keeps
    /// the transport up while no source is forwarded: a browser closes it when
    /// every media section is stopped.
    channel: bool,
    sources: Vec<Source>,
    forwards: Vec<Forward>,
    budget: Bucket,
    deadlines: [Option<Instant>; 2],
    /// The video mids of its publish connection that carry a screen.
    screens: Vec<Mid>,
    /// The modes its sender chose for its video mids.
    modes: Vec<(Mid, Mode)>,
    /// The subscribe connection's bandwidth estimate, bits per second.
    estimate: u64,
    decode: DecodeCapacity,
    decode_throttle: Throttle,
    video_limits: bool,
    screen_rate: Option<u64>,
}

impl Source {
    fn label(&self) -> &'static str {
        match &self.video {
            None => "audio",
            Some(video) if video.kind == Kind::Screen => "screen",
            Some(_) => "camera",
        }
    }
}

impl Peer {
    fn rtc(&mut self, leg: Leg) -> Option<&mut Rtc> {
        match leg {
            Leg::Publish => self.publish.as_mut(),
            Leg::Subscribe => Some(&mut self.subscribe),
        }
    }
}

pub struct Turn {
    pub urls: Vec<String>,
    pub secret: Vec<u8>,
    pub lifetime: Duration,
}

pub struct Core {
    config: Arc<Config>,
    socket: Arc<UdpSocket>,
    /// Host candidates: the media addresses with the bound port.
    local: Vec<SocketAddr>,
    crypto: Arc<str0m::crypto::CryptoProvider>,
    turn: Option<Turn>,
    rooms: Rooms,
    peers: HashMap<PeerId, Peer>,
    routing: Routing<(PeerId, Leg)>,
    timers: BinaryHeap<Reverse<(Instant, PeerId, u8)>>,
    dirty: Vec<(PeerId, Leg)>,
    kicks: Vec<(PeerId, &'static str)>,
    /// The origin of the quality logic's time.
    origin: Instant,
    traffic: Option<Traffic>,
    traffic_rate: Option<u64>,
    host_budget: Bucket,
}

fn canonical(address: SocketAddr) -> SocketAddr {
    match address.ip() {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(address, |v4| {
            SocketAddr::new(IpAddr::V4(v4), address.port())
        }),
        IpAddr::V4(_) => address,
    }
}

impl Core {
    pub fn new(
        config: Arc<Config>,
        socket: Arc<UdpSocket>,
        turn: Option<Turn>,
        mut traffic: Option<Traffic>,
    ) -> std::io::Result<Self> {
        let port = socket.local_addr()?.port();
        let local = config
            .media_addresses
            .iter()
            .map(|ip| SocketAddr::new(*ip, port))
            .collect();
        let origin = Instant::now();
        let traffic_rate = traffic
            .as_mut()
            .map(|traffic| traffic.allowance_bps(unix_seconds()));
        let host_budget = rooms::media_budget(Self::host_limit(&config, traffic_rate).0, origin);
        Ok(Self {
            rooms: Rooms::new(rooms::Limits {
                rooms: config.max_rooms,
                peers_per_room: config.max_peers_per_room,
                lifetime: Duration::from_secs(config.room_lifetime_secs),
                lease: Duration::from_secs(config.lease_secs),
                creations_per_hour: config.creations_per_hour,
                room_bitrate: config.room_bitrate,
            }),
            config,
            socket,
            local,
            crypto: Arc::new(str0m::crypto::from_feature_flags()),
            turn,
            peers: HashMap::new(),
            routing: Routing::default(),
            timers: BinaryHeap::new(),
            dirty: Vec::new(),
            kicks: Vec::new(),
            origin,
            traffic,
            traffic_rate,
            host_budget,
        })
    }

    pub async fn run(mut self, mut commands: mpsc::Receiver<Command>) {
        let socket = self.socket.clone();
        let mut buffer = vec![0; MAX_DATAGRAM];
        let mut expiry = tokio::time::interval(Duration::from_secs(10));
        let mut quality = tokio::time::interval(Throttle::INTERVAL);
        loop {
            let next = self.timers.peek().map_or_else(
                || Instant::now() + Duration::from_secs(1),
                |Reverse((at, ..))| *at,
            );
            tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => self.command(command, Instant::now()),
                    None => return,
                },
                received = socket.recv_from(&mut buffer) => {
                    if let Ok((length, source)) = received
                        && length < buffer.len()
                    {
                        self.datagram(canonical(source), &buffer[..length], Instant::now());
                    }
                }
                _ = tokio::time::sleep_until(next.into()) => self.timeouts(Instant::now()),
                _ = quality.tick() => self.quality(Instant::now()),
                _ = expiry.tick() => {
                    self.routing.expire(Instant::now());
                    for id in self.rooms.expire(Instant::now()) {
                        self.kicks.push((id, "ended"));
                    }
                }
            }
            self.flush(Instant::now());
        }
    }

    fn command(&mut self, command: Command, now: Instant) {
        match command {
            Command::Join {
                id,
                client,
                nonce,
                join,
                out,
            } => self.join(id, client, &nonce, join, out, now),
            Command::Leave { id } => self.remove(id, None),
            Command::Lease {
                room,
                host_key,
                end,
                reply,
            } => {
                let status = match self.rooms.lease(&room, &host_key, end, now) {
                    Ok(peers) => {
                        for peer in peers {
                            self.kicks.push((peer, "ended"));
                        }
                        204
                    }
                    Err(Refusal::NoRoom) => 404,
                    Err(Refusal::Rate) => 429,
                    Err(_) => 403,
                };
                let _ = reply.send(status);
            }
            Command::Message { id, message } => {
                if let Err(reason) = self.message(id, message, now) {
                    self.kicks.push((id, reason));
                }
            }
        }
    }

    /// A connection for `route`, with its ufrag in the routing map.
    fn new_rtc(&mut self, route: (PeerId, Leg), now: Instant) -> Rtc {
        let mut builder = Rtc::builder();
        if route.1 == Leg::Subscribe {
            builder = builder.enable_bwe(Some(Bitrate::bps(INITIAL_ESTIMATE)));
        }
        let mut config = builder
            .set_crypto_provider(self.crypto.clone())
            .set_rtp_mode(true)
            .set_ice_lite(true)
            // Royalty-free codecs only: a call uses AV1 or VP9, and Opus for audio.
            .clear_codecs()
            .enable_av1(true)
            .enable_vp9(true)
            .enable_opus(true, false)
            .set_extension(quality::DESCRIPTOR_ID, quality::descriptor_extension());
        // str0m pairs AV1 formats only at equal levels. Chromium states none
        // (level-idx 5) and Firefox level-idx 9, so both are offered and accepted.
        config.codec_config().add_config(
            PT_AV1_LEVEL_9.into(),
            Some(PT_AV1_LEVEL_9_RTX.into()),
            Codec::Av1,
            Frequency::NINETY_KHZ,
            None,
            FormatParams {
                level_idx: Some(9),
                ..FormatParams::default()
            },
        );
        let mut rtc = config.build(now);
        for address in &self.local {
            if let Ok(candidate) = Candidate::host(*address, "udp") {
                rtc.add_local_candidate(candidate);
            }
        }
        let ufrag = rtc.direct_api().local_ice_credentials().ufrag;
        self.routing.add_ufrag(ufrag, route);
        rtc
    }

    /// The call codec of `room`'s peers.
    fn codec(&self, room: &RoomId) -> Option<protocol::Codec> {
        let room = self.rooms.get(room)?;
        protocol::call_codec(
            room.peers
                .iter()
                .filter_map(|(id, _)| Some(self.peers.get(id)?.decoders)),
        )
    }

    fn join(
        &mut self,
        id: PeerId,
        client: IpAddr,
        nonce: &Nonce,
        join: Join,
        out: mpsc::Sender<ServerMessage>,
        now: Instant,
    ) {
        if self.traffic.as_ref().is_some_and(Traffic::exhausted) {
            let _ = out.try_send(ServerMessage::error("traffic"));
            return;
        }
        let decoders = join.decoders;
        let role = match self.rooms.join(id, &join, nonce, client, now) {
            Ok(role) => role,
            Err(refusal) => {
                let _ = out.try_send(ServerMessage::error(refusal.reason()));
                return;
            }
        };
        let room = self.rooms.get(&join.room).expect("joined");
        let others: Vec<_> = room
            .peers
            .iter()
            .filter(|(other, _)| *other != id)
            .map(|&(id, role)| PeerInfo { id, role })
            .collect();
        let before = self.codec(&join.room).filter(|_| !others.is_empty());
        let others_decoders = others.iter().map(|other| self.peers[&other.id].decoders);
        let Some(codec) = protocol::call_codec(others_decoders.chain([decoders])) else {
            self.rooms.leave(&join.room, id);
            let _ = out.try_send(ServerMessage::error("codec"));
            return;
        };
        let turn = self.turn.as_ref().map(|turn| {
            let (username, credential) =
                rooms::turn_credentials(&turn.secret, turn.lifetime, SystemTime::now());
            TurnCredentials {
                urls: turn.urls.clone(),
                username,
                credential,
            }
        });
        let mut forwards = Vec::new();
        for other in &others {
            for source in &self.peers[&other.id].sources {
                forwards.push(forward(other.id, source.mid, source.kind, source.label()));
            }
        }
        let peer = Peer {
            room: join.room,
            decoders,
            out,
            publish: None,
            subscribe: self.new_rtc((id, Leg::Subscribe), now),
            pending: None,
            channel: false,
            sources: Vec::new(),
            forwards,
            budget: rooms::media_budget(self.config.receiver_bitrate, now),
            deadlines: [None; 2],
            screens: Vec::new(),
            modes: Vec::new(),
            estimate: INITIAL_ESTIMATE,
            decode: quality::full_capacity(),
            decode_throttle: Throttle::default(),
            video_limits: join.video_limits,
            screen_rate: join.screen_rate,
        };
        self.peers.insert(id, peer);
        // Configured egress budgets govern admission. Measured connection
        // capacity governs layer allocation after the viewer connects.
        let planned = self.plan().0;
        let rates = rates(&planned);
        let (receivers, streams) = self.streams(&planned, &rates);
        let limits = self.limits();
        if !budget::admits(&limits, receivers.len(), &streams) {
            let peer = self.peers.remove(&id).expect("inserted");
            self.rooms.leave(&peer.room, id);
            self.routing.remove(|(route, _)| route == id);
            let _ = peer.out.try_send(ServerMessage::error("bandwidth"));
            return;
        }
        // Give the estimator enough initial capacity to send the admitted
        // base layers. Their traffic lets it measure this connection.
        let base: u64 = planned
            .iter()
            .zip(&rates)
            .filter(|(source, _)| source.receiver == id)
            .filter_map(|(_, rates)| rates.first())
            .sum();
        let peer = self.peers.get_mut(&id).expect("admitted peer");
        if base > peer.estimate {
            peer.estimate = base;
            peer.subscribe.bwe().reset(Bitrate::bps(base));
        }
        self.send(
            id,
            ServerMessage::Welcome(Welcome {
                peer: id,
                role,
                peers: others.clone(),
                codec,
                turn,
            }),
        );
        for other in others {
            self.send(other.id, ServerMessage::Joined { peer: id, role });
            if before != Some(codec) {
                self.send(other.id, ServerMessage::Codec { codec });
            }
        }
        self.negotiate(id);
    }

    fn message(
        &mut self,
        id: PeerId,
        message: ClientMessage,
        now: Instant,
    ) -> Result<(), &'static str> {
        let room = self.peers.get(&id).ok_or("unknown")?.room;
        match message {
            ClientMessage::Join { .. } => return Err("joined"),
            ClientMessage::Offer { .. }
                if self.traffic.as_ref().is_some_and(Traffic::exhausted) =>
            {
                return Err("traffic");
            }
            ClientMessage::Offer { sdp, screens } => {
                let offer = SdpOffer::from_sdp_string(&sdp).map_err(|_| "sdp")?;
                let limit = self.config.max_sources_per_peer;
                self.peers.get_mut(&id).expect("exists").screens = screens
                    .iter()
                    .take(limit)
                    .map(|mid| Mid::from(mid.as_str()))
                    .collect();
                if self.peers[&id].publish.is_none() {
                    let rtc = self.new_rtc((id, Leg::Publish), now);
                    self.peers.get_mut(&id).expect("exists").publish = Some(rtc);
                }
                let rtc = self
                    .peers
                    .get_mut(&id)
                    .and_then(|p| p.publish.as_mut())
                    .expect("exists");
                let answer = rtc.sdp_api().accept_offer(offer).map_err(|_| "sdp")?;
                self.send(
                    id,
                    ServerMessage::Answer {
                        sdp: answer.to_sdp_string(),
                    },
                );
                self.dirty.push((id, Leg::Publish));
            }
            ClientMessage::Modes { modes } => {
                let limit = self.config.max_sources_per_peer;
                let peer = self.peers.get_mut(&id).expect("exists");
                peer.modes = modes
                    .into_iter()
                    .take(limit)
                    .map(|(mid, mode)| (Mid::from(mid.as_str()), mode))
                    .collect();
                for source in &mut peer.sources {
                    if let Some(video) = &mut source.video {
                        video.mode = mode(&peer.modes, source.mid, video.kind);
                    }
                }
            }
            ClientMessage::Answer { sdp } => {
                let answer = SdpAnswer::from_sdp_string(&sdp).map_err(|_| "sdp")?;
                let peer = self.peers.get_mut(&id).expect("exists");
                let pending = peer.pending.take().ok_or("unexpected answer")?;
                peer.subscribe
                    .sdp_api()
                    .accept_answer(pending, answer)
                    .map_err(|_| "sdp")?;
                let mut opened = Vec::new();
                for forward in peer
                    .forwards
                    .iter_mut()
                    .filter(|f| f.mid.is_some() && !f.open)
                {
                    forward.open = true;
                    if !forward.stopping {
                        opened.push((forward.from, forward.source));
                    }
                }
                // A layered source's selector asks once the receiver has a target.
                for (from, source) in opened {
                    let layered = self.peers.get(&from).is_some_and(|p| {
                        p.sources.iter().any(|s| {
                            s.mid == source && s.video.as_ref().is_some_and(|v| v.layers.layered())
                        })
                    });
                    if !layered {
                        self.keyframe(from, source, now);
                    }
                }
                self.dirty.push((id, Leg::Subscribe));
                self.negotiate(id);
            }
            ClientMessage::Quality { request } => {
                let request = protocol::from_hex::<{ QualityRequest::SIZE }>(&request)
                    .and_then(|bytes| QualityRequest::from_bytes(&bytes))
                    .ok_or("quality")?;
                let since = now.saturating_duration_since(self.origin);
                let publisher = self.peers.get(&request.publisher);
                let sources: Vec<Mid> = publisher
                    .map(|p| {
                        p.sources
                            .iter()
                            .filter(|s| s.video.as_ref().is_some_and(|v| v.kind == request.kind))
                            .map(|s| s.mid)
                            .collect()
                    })
                    .unwrap_or_default();
                let peer = self.peers.get_mut(&id).expect("exists");
                for forward in peer
                    .forwards
                    .iter_mut()
                    .filter(|f| f.from == request.publisher && sources.contains(&f.source))
                {
                    // A sooner request is dropped; the receiver sends its latest later.
                    if forward.view.throttle.allow(since) {
                        forward.view.request = Some(usize::from(request.tier));
                    }
                }
            }
            ClientMessage::Capacity { decode } => {
                let decode = protocol::from_hex::<{ DecodeCapacity::SIZE }>(&decode)
                    .and_then(|bytes| DecodeCapacity::from_bytes(&bytes))
                    .ok_or("capacity")?;
                let since = now.saturating_duration_since(self.origin);
                let peer = self.peers.get_mut(&id).expect("exists");
                if peer.decode_throttle.allow(since) {
                    peer.decode = decode;
                }
            }
            ClientMessage::Key { to, data } => {
                if !protocol::valid_key_message(&data) {
                    return Err("key");
                }
                if to != id && self.peers.get(&to).is_some_and(|peer| peer.room == room) {
                    self.send(to, ServerMessage::Key { from: id, data });
                }
            }
            ClientMessage::Remove { peer } => {
                if !self.rooms.is_host(&room, id) {
                    return Err("not_allowed");
                }
                if peer != id && self.peers.get(&peer).is_some_and(|p| p.room == room) {
                    self.kicks.push((peer, "removed"));
                }
            }
            ClientMessage::End => {
                let peers = self.rooms.end(&room, id).map_err(|r| r.reason())?;
                for peer in peers {
                    self.kicks.push((peer, "ended"));
                }
            }
        }
        Ok(())
    }

    /// Offers pending changes on `id`'s subscribe connection, one offer at a time.
    fn negotiate(&mut self, id: PeerId) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        if peer.pending.is_some() {
            return;
        }
        // Without a pending offer, every forward with a mid is open.
        let mut api = peer.subscribe.sdp_api();
        if !std::mem::replace(&mut peer.channel, true) {
            api.add_channel("sfu".into());
        }
        peer.forwards
            .retain_mut(|forward| match (forward.mid, forward.stopping) {
                (None, true) => false,
                (Some(mid), true) => {
                    api.stop_media(mid);
                    false
                }
                (None, false) => {
                    forward.mid = Some(api.add_media(
                        forward.kind,
                        Direction::SendOnly,
                        Some(forward.from.to_string()),
                        Some(forward.source.to_string()),
                        None,
                    ));
                    true
                }
                (Some(_), false) => true,
            });
        let Some((offer, pending)) = api.apply() else {
            return;
        };
        peer.pending = Some(pending);
        let tracks = peer
            .forwards
            .iter()
            .filter_map(|f| {
                Some(Track {
                    mid: f.mid?.to_string(),
                    peer: f.from,
                    source: f.source.to_string(),
                    kind: f.label.into(),
                })
            })
            .collect();
        self.send(
            id,
            ServerMessage::Offer {
                sdp: offer.to_sdp_string(),
                tracks,
            },
        );
    }

    fn send(&mut self, id: PeerId, message: ServerMessage) {
        if let Some(peer) = self.peers.get(&id)
            && peer.out.try_send(message).is_err()
        {
            // A peer that does not read its messages leaves.
            self.kicks.push((id, "slow"));
        }
    }

    fn remove(&mut self, id: PeerId, reason: Option<&'static str>) {
        let before = self.peers.get(&id).and_then(|peer| self.codec(&peer.room));
        let Some(peer) = self.peers.remove(&id) else {
            return;
        };
        if let Some(reason) = reason {
            let _ = peer.out.try_send(ServerMessage::error(reason));
        }
        self.rooms.leave(&peer.room, id);
        self.routing.remove(|(route, _)| route == id);
        let others: Vec<PeerId> = self
            .rooms
            .get(&peer.room)
            .map(|room| room.peers.iter().map(|(id, _)| *id).collect())
            .unwrap_or_default();
        let codec = self
            .codec(&peer.room)
            .filter(|&codec| Some(codec) != before);
        for other in others {
            if let Some(codec) = codec {
                self.send(other, ServerMessage::Codec { codec });
            }
            if let Some(other_peer) = self.peers.get_mut(&other) {
                for forward in other_peer.forwards.iter_mut().filter(|f| f.from == id) {
                    forward.stopping = true;
                }
            }
            self.send(other, ServerMessage::Left { peer: id });
            self.negotiate(other);
        }
    }

    fn datagram(&mut self, source: SocketAddr, data: &[u8], now: Instant) {
        let Some((id, leg)) = self.routing.route(source, data) else {
            return;
        };
        let Some(&destination) = self.local.iter().find(|a| a.is_ipv4() == source.is_ipv4()) else {
            return;
        };
        let Ok(contents) = data.try_into() else {
            return;
        };
        let input = Input::Receive(
            now,
            Receive {
                proto: Protocol::Udp,
                source,
                destination,
                contents,
            },
        );
        let Some(rtc) = self.peers.get_mut(&id).and_then(|p| p.rtc(leg)) else {
            return;
        };
        if rtc.handle_input(input).is_err() {
            self.kicks.push((id, "media"));
            return;
        }
        self.drain(id, leg, now);
    }

    fn timeouts(&mut self, now: Instant) {
        for _ in 0..TIMEOUT_BATCH {
            let Some(&Reverse((at, id, leg))) = self.timers.peek() else {
                break;
            };
            if at > now {
                break;
            }
            self.timers.pop();
            let leg = if leg == 0 {
                Leg::Publish
            } else {
                Leg::Subscribe
            };
            let Some(peer) = self.peers.get_mut(&id) else {
                continue;
            };
            if peer.deadlines[leg as usize] != Some(at) {
                continue;
            }
            peer.deadlines[leg as usize] = None;
            if let Some(rtc) = peer.rtc(leg)
                && rtc.handle_input(Input::Timeout(now)).is_err()
            {
                self.kicks.push((id, "media"));
                continue;
            }
            self.drain(id, leg, now);
        }
    }

    /// Drains the connections that changed and disconnects kicked peers.
    fn flush(&mut self, now: Instant) {
        loop {
            if let Some((id, leg)) = self.dirty.pop() {
                self.drain(id, leg, now);
            } else if let Some((id, reason)) = self.kicks.pop() {
                self.remove(id, Some(reason));
            } else {
                return;
            }
        }
    }

    /// Polls one connection until it waits: sends its datagrams and handles
    /// its events.
    fn drain(&mut self, id: PeerId, leg: Leg, mut now: Instant) {
        let mut immediate = 0;
        loop {
            let Some(peer) = self.peers.get_mut(&id) else {
                return;
            };
            let Some(rtc) = peer.rtc(leg) else {
                return;
            };
            if !rtc.is_alive() {
                self.kicks.push((id, "media"));
                return;
            }
            match rtc.poll_output() {
                Err(_) => {
                    self.kicks.push((id, "media"));
                    return;
                }
                Ok(Output::Timeout(at)) => {
                    // str0m asks for a new clock reading after each paced send.
                    // Service due work here because Tokio timers run in milliseconds.
                    if leg == Leg::Subscribe
                        && immediate < PACER_BATCH
                        && rtc.last_timeout_reason() == Reason::Pacer(PacerReason::Immediate)
                    {
                        let current = Instant::now();
                        if at <= current {
                            if rtc.handle_input(Input::Timeout(current)).is_err() {
                                self.kicks.push((id, "media"));
                                return;
                            }
                            now = current;
                            immediate += 1;
                            continue;
                        }
                    }
                    if peer.deadlines[leg as usize] != Some(at) {
                        peer.deadlines[leg as usize] = Some(at);
                        self.timers.push(Reverse((at, id, leg as u8)));
                    }
                    return;
                }
                Ok(Output::Transmit(transmit)) => {
                    self.routing.learn(transmit.destination, (id, leg), now);
                    if let Some(traffic) = &mut self.traffic {
                        let overhead = if transmit.destination.is_ipv4() {
                            28
                        } else {
                            48
                        };
                        match traffic.charge(transmit.contents.len() + overhead, unix_seconds()) {
                            Ok(true) => {}
                            Ok(false) => continue,
                            Err(error) => {
                                tracing::warn!(%error, "reserving the SFU traffic budget");
                                continue;
                            }
                        }
                    }
                    let mut destination = transmit.destination;
                    if let (IpAddr::V4(v4), Ok(local)) =
                        (destination.ip(), self.socket.local_addr())
                        && local.is_ipv6()
                    {
                        destination =
                            SocketAddr::new(IpAddr::V6(v4.to_ipv6_mapped()), destination.port());
                    }
                    // A full socket buffer drops the datagram, as the network would.
                    let _ = self.socket.try_send_to(&transmit.contents, destination);
                }
                Ok(Output::Event(event)) => self.event(id, leg, event, now),
            }
        }
    }

    fn event(&mut self, id: PeerId, leg: Leg, event: Event, now: Instant) {
        match (leg, event) {
            (_, Event::IceConnectionStateChange(IceConnectionState::Disconnected)) => {
                self.kicks.push((id, "media"));
            }
            (Leg::Publish, Event::MediaAdded(added)) if added.direction.is_receiving() => {
                self.add_source(id, added.mid, added.kind);
            }
            (Leg::Publish, Event::MediaChanged(changed)) if !changed.direction.is_receiving() => {
                self.remove_source(id, changed.mid);
            }
            (Leg::Publish, Event::RtpPacket(packet)) => self.forward(id, packet, now),
            (Leg::Subscribe, Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. })) => {
                if let Some(peer) = self.peers.get_mut(&id) {
                    peer.estimate = estimate.as_u64();
                }
            }
            (Leg::Subscribe, Event::KeyframeRequest(request)) => {
                let Some(peer) = self.peers.get(&id) else {
                    return;
                };
                if let Some(forward) = peer
                    .forwards
                    .iter()
                    .find(|f| f.mid == Some(request.mid) && !f.view.backlog.recovering())
                {
                    let (from, source) = (forward.from, forward.source);
                    self.keyframe(from, source, now);
                }
            }
            _ => {}
        }
    }

    fn add_source(&mut self, id: PeerId, mid: Mid, kind: MediaKind) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        if peer.sources.iter().any(|s| s.mid == mid) {
            return;
        }
        if peer.sources.len() >= self.config.max_sources_per_peer {
            self.kicks.push((id, "sources"));
            return;
        }
        let video = (kind == MediaKind::Video).then(|| {
            let kind = if peer.screens.contains(&mid) {
                Kind::Screen
            } else {
                Kind::Camera
            };
            quality::Video::new(kind, mode(&peer.modes, mid, kind))
        });
        peer.sources.push(Source {
            mid,
            kind,
            video,
            layer: None,
            keyframes: Keyframes::default(),
        });
        let label = peer.sources.last().expect("pushed").label();
        let room = peer.room;
        let others: Vec<PeerId> = self.rooms.get(&room).map_or_else(Vec::new, |r| {
            r.peers
                .iter()
                .map(|(p, _)| *p)
                .filter(|p| *p != id)
                .collect()
        });
        for other in others {
            if let Some(peer) = self.peers.get_mut(&other) {
                peer.forwards.push(forward(id, mid, kind, label));
                self.negotiate(other);
            }
        }
    }

    /// A publisher stopped a source: its forwards end on every subscribe connection.
    fn remove_source(&mut self, id: PeerId, mid: Mid) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        let count = peer.sources.len();
        peer.sources.retain(|source| source.mid != mid);
        if peer.sources.len() == count {
            return;
        }
        let others: Vec<PeerId> = self.peers.keys().copied().filter(|p| *p != id).collect();
        for other in others {
            let peer = self.peers.get_mut(&other).expect("listed");
            let mut stopped = false;
            for forward in peer
                .forwards
                .iter_mut()
                .filter(|f| f.from == id && f.source == mid)
            {
                forward.stopping = true;
                stopped = true;
            }
            if stopped {
                self.negotiate(other);
            }
        }
    }

    fn forward(&mut self, from: PeerId, packet: RtpPacket, now: Instant) {
        let Some(publisher) = self.peers.get_mut(&from) else {
            return;
        };
        let room = publisher.room;
        let Some(rtc) = publisher.publish.as_mut() else {
            return;
        };
        let Some((mid, rid)) = rtc
            .direct_api()
            .stream_rx(&packet.header.ssrc)
            .map(|stream| (stream.mid(), stream.rid()))
        else {
            return;
        };
        let Some(params) = rtc
            .codec_config()
            .params()
            .iter()
            .find(|p| p.pt() == packet.header.payload_type)
            .copied()
        else {
            return;
        };
        let native_screen = publisher.screen_rate.is_some();
        let Some(source) = publisher.sources.iter_mut().find(|s| s.mid == mid) else {
            return;
        };
        let descriptor = packet
            .header
            .ext_vals
            .user_values
            .get::<quality::Descriptor>();
        // None: no descriptor, every receiver gets every packet. Some(None): a
        // descriptor this source's structure cannot read yet, which a key frame
        // brings.
        let since = now.saturating_duration_since(self.origin);
        let timestamp = packet.time.numer();
        let frame = match (&mut source.video, descriptor) {
            (Some(video), Some(descriptor)) => Some(video.layers.packet(
                &descriptor.0,
                packet.payload.len(),
                timestamp,
                since,
            )),
            _ => None,
        };
        let targets = source
            .video
            .as_ref()
            .map(|video| (video.layers.generation(), video.layers.lowest()));
        // Q1 hook: per-receiver layer choice (docs/video-plan.md §5.3) replaces
        // this. Today every receiver gets the first layer a source sends, and
        // all of a single stream's packets, including every temporal layer.
        if *source.layer.get_or_insert(rid) != rid {
            return;
        }
        let video = source.kind == MediaKind::Video;
        let bound = source
            .video
            .as_ref()
            .map_or(quality::QUEUE_BOUND, quality::Video::bound);
        let payload = packet.payload.len();
        let cost = (payload + PACKET_OVERHEAD) as u64;
        if native_screen
            && params.spec().codec == Codec::Av1
            && source
                .video
                .as_ref()
                .is_some_and(|video| video.kind == Kind::Screen)
            && let Some(Some(frame)) = frame
        {
            source
                .keyframes
                .packet(frame, timestamp, *packet.seq_no, now);
        }
        let retry = source.keyframes.retry(now);
        let can_request = retry || source.keyframes.regular(now);
        let receivers: Vec<PeerId> = self.rooms.get(&room).map_or_else(Vec::new, |r| {
            r.peers
                .iter()
                .map(|(p, _)| *p)
                .filter(|p| *p != from)
                .collect()
        });
        let mut keyframe = matches!(frame, Some(None));
        let (_, host_limit) = Self::host_limit(&self.config, self.traffic_rate);
        for id in receivers {
            let Some(peer) = self.peers.get_mut(&id) else {
                continue;
            };
            let Some(forward) = peer
                .forwards
                .iter_mut()
                .find(|f| f.from == from && f.source == mid && f.open)
            else {
                continue;
            };
            let Some(out_mid) = forward.mid else {
                continue;
            };
            let Some(pt) = peer
                .subscribe
                .media(out_mid)
                .map(|media| media.remote_pts().to_vec())
                .and_then(|pts| receiver_pt(peer.subscribe.codec_config(), &pts, params))
            else {
                continue;
            };
            let mut api = peer.subscribe.direct_api();
            let Some(stream) = api.stream_tx_by_mid(out_mid, None) else {
                continue;
            };
            let room_budget = &mut self.rooms.get_mut(&room).expect("room").budget;
            let arrival = quality::Arrival {
                frame,
                video,
                seq: *packet.seq_no,
                timestamp,
                marker: packet.header.marker,
                payload,
                cost,
                bound,
                can_request,
                targets,
            };
            let bitrate = peer.estimate.min(self.config.receiver_bitrate);
            let budgets = [&mut peer.budget, room_budget];
            let (out, wants) = forward.view.admit(
                &arrival,
                stream.queue_info(),
                bitrate,
                budgets,
                Some((&mut self.host_budget, host_limit)),
                now,
            );
            keyframe |= wants;
            let Some((seq, marker)) = out else {
                continue;
            };
            stream.write_rtp(
                RtpWrite::new(
                    pt,
                    seq.into(),
                    packet.header.timestamp,
                    packet.timestamp,
                    packet.payload.clone(),
                )
                .marker(marker)
                .ext_vals(quality::forwarded(&packet.header.ext_vals))
                .nackable(video),
            );
            self.dirty.push((id, Leg::Subscribe));
        }
        if keyframe || retry {
            self.keyframe(from, mid, now);
        }
    }

    /// The decode targets and publisher demands for each video source.
    fn plan(&self) -> (Vec<Planned>, HashMap<(PeerId, Mid), Demand>) {
        let mut demands: HashMap<(PeerId, Mid), Demand> = HashMap::new();
        let mut planned = Vec::new();
        let limits = self.limits();
        let (host, rooms, viewers) = self.screen_shares();
        let (_, host_limit) = Self::host_limit(&self.config, self.traffic_rate);
        for (&id, peer) in &self.peers {
            for (index, forward) in peer.forwards.iter().enumerate() {
                if forward.stopping {
                    continue;
                }
                let Some(publisher) = self.peers.get(&forward.from) else {
                    continue;
                };
                let Some(video) = publisher
                    .sources
                    .iter()
                    .find(|s| s.mid == forward.source)
                    .and_then(|s| s.video.as_ref())
                else {
                    continue;
                };
                let (requested, mut limit) = quality::tier(video.kind, &forward.view, peer.decode);
                let backlog = &forward.view.backlog;
                let tier = backlog.tier(requested);
                if let Some(active) = backlog
                    .limit()
                    .filter(|_| tier < requested || backlog.recovering())
                {
                    limit = active;
                }
                // A late queue takes away what the source's mode gives up; the
                // budgets lower the rest.
                let smooth = video.smooth();
                let choices = video
                    .layers
                    .choices(video.kind, requested, smooth, backlog.steps());
                let demand = demands.entry((forward.from, forward.source)).or_default();
                let publisher_limit =
                    if limit == VideoLimit::WithinTarget && tier < video.kind.top() {
                        VideoLimit::ReceiverQuality
                    } else {
                        limit
                    };
                demand.request(tier, publisher_limit);
                demand.wanted = demand.wanted.max(requested);
                let screen_rate = publisher.screen_rate.filter(|_| video.kind == Kind::Screen);
                let single_layer =
                    (screen_rate.is_some() || backlog.limited()) && video.layers.targets() <= 1;
                if backlog.limited() && single_layer {
                    let (configured, configured_limit) =
                        if self.config.receiver_bitrate <= self.config.room_bitrate {
                            (self.config.receiver_bitrate, VideoLimit::SfuViewer)
                        } else {
                            (self.config.room_bitrate, VideoLimit::SfuRoom)
                        };
                    let affordable = video.kind.affordable(configured);
                    let cap = if affordable < tier {
                        (affordable, configured_limit)
                    } else {
                        (tier, publisher_limit)
                    };
                    demand.shared_cap = demand.shared_cap.min(cap);
                }
                let mut probe = video.kind.ladder()[requested].ceiling;
                if let Some(screen_rate) = screen_rate {
                    let viewer = viewers[&id];
                    let (configured, configured_limit) = [
                        (host.rate(limits.host), host_limit),
                        (rooms[&peer.room].rate(limits.room), VideoLimit::SfuRoom),
                        (viewer.rate(limits.receiver), VideoLimit::SfuViewer),
                    ]
                    .into_iter()
                    .fold((u64::MAX, VideoLimit::WithinTarget), std::cmp::min);
                    let (ceiling, mut cap) = screen_budget(
                        (configured, configured_limit),
                        viewer.rate(peer.estimate),
                        screen_rate,
                    );
                    probe = ceiling;
                    // The forwarding queue can temporarily cap the encoder at
                    // the receiver's reduced tier.
                    if backlog.limited() {
                        cap = cap.min((video.kind.ladder()[tier].ceiling, limit));
                    }
                    demand.screen_rate(cap, single_layer);
                    if limit == VideoLimit::WithinTarget {
                        limit = cap.1;
                    }
                }
                let screen_rate_cap = screen_rate.is_some()
                    && choices
                        .first()
                        .zip(choices.last())
                        .is_some_and(|(first, last)| first.layer.spatial == last.layer.spatial);
                planned.push(Planned {
                    receiver: id,
                    forward: index,
                    choices,
                    screen_rate_cap,
                    measured: video.layers.measured(),
                    meanwhile: forward
                        .view
                        .selector
                        .current()
                        .and_then(|c| video.layers.base(c)),
                    generation: video.layers.generation(),
                    mode: video.mode,
                    ceiling: probe,
                    limit,
                });
            }
        }
        (planned, demands)
    }

    /// Split configured egress across simultaneously forwarded screens. Reserve
    /// enough for each receiver's camera tiers and Opus sources.
    fn screen_shares(
        &self,
    ) -> (
        ScreenShare,
        HashMap<RoomId, ScreenShare>,
        HashMap<PeerId, ScreenShare>,
    ) {
        let mut host = ScreenShare::default();
        let mut rooms: HashMap<_, ScreenShare> = HashMap::new();
        let mut viewers = HashMap::new();
        for (&id, peer) in &self.peers {
            let mut usage = ScreenShare::default();
            for forward in peer.forwards.iter().filter(|f| !f.stopping) {
                match forward.label {
                    "screen" => usage.screens += 1,
                    "camera" => {
                        let (tier, _) = quality::tier(Kind::Camera, &forward.view, peer.decode);
                        usage.reserved += Kind::Camera.ladder()[tier].ceiling;
                    }
                    _ => usage.reserved += 256_000,
                }
            }
            host.reserve(usage);
            rooms.entry(peer.room).or_default().reserve(usage);
            viewers.insert(id, usage);
        }
        (host, rooms, viewers)
    }

    fn host_limit(config: &Config, traffic_rate: Option<u64>) -> (u64, VideoLimit) {
        let upload = config.upload_bitrate / 10 * 7;
        traffic_rate
            .filter(|&rate| rate < upload)
            .map_or((upload, VideoLimit::SfuHost), |rate| {
                (rate, VideoLimit::TrafficBudget)
            })
    }

    fn limits(&self) -> budget::Limits {
        budget::Limits {
            host: Self::host_limit(&self.config, self.traffic_rate).0,
            room: self.config.room_bitrate,
            receiver: self.config.receiver_bitrate,
        }
    }

    /// Q1's budget inputs for `planned`: each receiver's bandwidth estimate and
    /// one stream per receiver and source.
    fn streams<'a>(
        &self,
        planned: &[Planned],
        rates: &'a [Vec<u64>],
    ) -> (Vec<u64>, Vec<budget::Stream<'a>>) {
        let mut rooms = HashMap::new();
        let mut receivers = HashMap::new();
        let mut estimates = Vec::new();
        let mut streams = Vec::new();
        for (planned, rates) in planned.iter().zip(rates) {
            let peer = &self.peers[&planned.receiver];
            let next = rooms.len();
            let room = *rooms.entry(peer.room).or_insert(next);
            let receiver = *receivers.entry(planned.receiver).or_insert_with(|| {
                estimates.push(peer.estimate);
                estimates.len() - 1
            });
            let pace = peer.forwards[planned.forward].view.pace;
            streams.push(budget::Stream {
                room,
                receiver,
                rates,
                current: pace.map_or(0, |p| p.seat(&planned.choices) + 1),
                screen_rate_cap: planned.screen_rate_cap,
            });
        }
        (estimates, streams)
    }

    /// Once a second: shares the budgets (Q1's `allocate`) over every
    /// receiver's layered sources, moves each receiver's decode target toward
    /// its share at Q1's `Stepper` pace, asks each subscribe connection's
    /// bandwidth estimator to probe for the receiver's tiers, and tells each
    /// publisher the new demand for each of its sources that changed.
    fn quality(&mut self, now: Instant) {
        let since = now.saturating_duration_since(self.origin);
        if let Some(traffic) = &mut self.traffic {
            self.traffic_rate = Some(traffic.allowance_bps(unix_seconds()));
            if let Err(error) = traffic.publish_usage() {
                tracing::warn!(%error, "writing the SFU traffic usage");
            }
        }
        let (host_rate, host_limit) = Self::host_limit(&self.config, self.traffic_rate);
        self.host_budget
            .retune(rooms::media_budget(host_rate, now), now);
        for peer in self.peers.values_mut() {
            for forward in &mut peer.forwards {
                forward.view.backlog.tick(now);
            }
        }
        let (planned, demands) = self.plan();
        let rates = rates(&planned);
        let (receivers, streams) = self.streams(&planned, &rates);
        let shares = budget::allocate(&self.limits(), &receivers, &streams);
        let mut desired: HashMap<PeerId, u64> = HashMap::new();
        for (planned, share) in planned.into_iter().zip(shares) {
            *desired.entry(planned.receiver).or_default() += planned.ceiling;
            let peer = self.peers.get_mut(&planned.receiver).expect("listed");
            let forward = &mut peer.forwards[planned.forward];
            let view = &mut forward.view;
            let mut limit = match share.limited_by {
                Some(budget::Limit::Host) => host_limit,
                Some(budget::Limit::Room) => VideoLimit::SfuRoom,
                Some(budget::Limit::Viewer) => VideoLimit::SfuViewer,
                Some(budget::Limit::Network) => VideoLimit::ReceiverBandwidth,
                None => planned.limit,
            };
            let layers = if share.layers == 0 && !planned.choices.is_empty() {
                // Measurements can briefly outlast a burst. Keep the base
                // layer for one interval under packet budgets and queue limits.
                let began = *forward.unallocated_since.get_or_insert(now);
                usize::from(
                    view.selector.current().is_some()
                        && now.saturating_duration_since(began) < Throttle::INTERVAL,
                )
            } else {
                forward.unallocated_since = None;
                share.layers
            };
            if layers == 0 && !planned.choices.is_empty() {
                view.backlog.overloaded(limit);
            }
            let target = layers.checked_sub(1).map(|ceiling| {
                let smooth = planned.mode.prefer == protocol::Prefer::Smooth;
                let (point, target) = dd::pick(
                    &planned.choices,
                    ceiling,
                    smooth,
                    planned.measured,
                    &mut view.pace,
                    since,
                );
                if limit == VideoLimit::WithinTarget && point < ceiling {
                    limit = VideoLimit::QualityRecovery;
                }
                target
            });
            if peer.video_limits
                && forward.open
                && !forward.stopping
                && view.reported_limit != Some(limit)
                && peer.out.capacity() > crate::OUTGOING / 2
                && let Some(mid) = forward.mid
                && view.limit_throttle.allow(since)
                && peer
                    .out
                    .try_send(ServerMessage::VideoLimit {
                        mid: mid.to_string(),
                        peer: forward.from,
                        limit,
                    })
                    .is_ok()
            {
                view.reported_limit = Some(limit);
            }
            if forward.open
                && !forward.stopping
                && view.reported_mode != Some(planned.mode)
                && peer.out.capacity() > crate::OUTGOING / 2
                && let Some(mid) = forward.mid
                && peer
                    .out
                    .try_send(ServerMessage::Mode {
                        mid: mid.to_string(),
                        peer: forward.from,
                        mode: planned.mode,
                    })
                    .is_ok()
            {
                view.reported_mode = Some(planned.mode);
            }
            view.selector.meanwhile(planned.meanwhile);
            view.selector.want(target);
            view.generation = Some(planned.generation);
        }
        for (id, desired) in desired {
            let peer = self.peers.get_mut(&id).expect("listed");
            let desired = desired.min(self.config.receiver_bitrate);
            peer.subscribe
                .bwe()
                .set_bitrate(Bitrate::bps(0), Bitrate::bps(desired));
            self.dirty.push((id, Leg::Subscribe));
        }
        let mut messages = Vec::new();
        for (&id, peer) in &mut self.peers {
            for source in &mut peer.sources {
                let Some(video) = &mut source.video else {
                    continue;
                };
                if let Some(demand) = demands.get(&(id, source.mid)) {
                    let (tier, bitrate, limit) = demand.cap(video.kind);
                    let limit = peer.video_limits.then_some(limit);
                    let (height, fps) = demand.picture(video.kind, tier, video.smooth());
                    if video.update_demand((tier, height, fps, bitrate, limit), since) {
                        let request = QualityRequest {
                            publisher: id,
                            kind: video.kind,
                            tier: tier as u8,
                        };
                        messages.push((
                            id,
                            ServerMessage::Quality {
                                request: hex::encode(request.to_bytes()),
                                source: source.mid.to_string(),
                                max_height: height,
                                max_fps: fps,
                                max_bitrate: bitrate,
                                limit,
                            },
                        ));
                    }
                }
            }
        }
        for (id, message) in messages {
            self.send(id, message);
        }
    }

    /// A source can retry once when its replacement picture has unrepaired
    /// ingress loss. All viewers share that retry and the regular cooldown.
    fn keyframe(&mut self, from: PeerId, mid: Mid, now: Instant) {
        let Some(peer) = self.peers.get_mut(&from) else {
            return;
        };
        let Some(source) = peer.sources.iter_mut().find(|s| s.mid == mid) else {
            return;
        };
        if source.kind != MediaKind::Video
            || !(source.keyframes.regular(now) || source.keyframes.retry(now))
        {
            return;
        }
        let rid = source.layer.flatten();
        if let Some(rtc) = peer.publish.as_mut()
            && let Some(stream) = rtc.direct_api().stream_rx_by_mid(mid, rid)
        {
            stream.request_keyframe(KeyframeRequestKind::Pli);
            source.keyframes.sent(now);
            self.dirty.push((from, Leg::Publish));
        }
    }
}

pub fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[derive(Clone, Copy, Default)]
struct ScreenShare {
    screens: u64,
    reserved: u64,
}

impl ScreenShare {
    fn reserve(&mut self, other: Self) {
        self.screens += other.screens;
        self.reserved += other.reserved;
    }

    fn rate(self, wire_budget: u64) -> u64 {
        wire_budget.saturating_sub(self.reserved * 10 / 9) / self.screens.max(1)
    }
}

/// A wire-rate probe and a video payload ceiling, with space for packet headers.
fn screen_budget(
    configured: (u64, VideoLimit),
    estimated: u64,
    encoder: u64,
) -> (u64, (u64, VideoLimit)) {
    let probe = configured.0.min(budget::wire_rate(encoder));
    let cap = (configured.0.saturating_mul(9) / 10, configured.1)
        .min((
            estimated.saturating_mul(9) / 10,
            VideoLimit::ReceiverBandwidth,
        ))
        .min((encoder, VideoLimit::WithinTarget));
    (probe, cap)
}

/// One receiver's stream of one video source, for the budgets.
struct Planned {
    receiver: PeerId,
    /// An index into the receiver's forwards.
    forward: usize,
    /// The decode targets its tier allows, lowest first; none without a descriptor.
    choices: Vec<Choice>,
    screen_rate_cap: bool,
    /// Whether a full second has measured the source's rates.
    measured: bool,
    /// The target to forward while a spatial downswitch waits for a key
    /// picture: the current spatial layer's lowest temporal layer.
    meanwhile: Option<dd::Wanted>,
    /// The source's target list the choices index.
    generation: u32,
    mode: Mode,
    /// The most its tier needs, bits per second.
    ceiling: u64,
    limit: VideoLimit,
}

/// Maximum receiver demand with a shared cap when the publisher sends one layer.
struct Demand {
    requested: (usize, VideoLimit),
    /// The highest tier a receiver asks for and decodes, before the budgets.
    wanted: usize,
    shared_cap: (usize, VideoLimit),
    screen_rate: Option<(u64, VideoLimit)>,
}

impl Demand {
    fn request(&mut self, tier: usize, limit: VideoLimit) {
        let (highest, current_limit) = self.requested;
        if tier > highest || tier == highest && limit < current_limit {
            self.requested = (tier, limit);
        }
    }

    fn screen_rate(&mut self, cap: (u64, VideoLimit), single_layer: bool) {
        self.screen_rate = Some(self.screen_rate.map_or(cap, |previous| {
            if single_layer {
                previous.min(cap)
            } else {
                previous.max(cap)
            }
        }));
    }

    /// The picture height and frame rate of `tier`. Below the tier receivers
    /// want, a Sharp source keeps that tier's height and a Smooth one its frame
    /// rate.
    fn picture(&self, kind: Kind, tier: usize, smooth: bool) -> (u16, u8) {
        let (wanted, cap) = (kind.ladder()[self.wanted.max(tier)], kind.ladder()[tier]);
        if smooth {
            (cap.height, wanted.fps)
        } else {
            (wanted.height, cap.fps)
        }
    }

    fn cap(&self, kind: Kind) -> (usize, u64, VideoLimit) {
        let (tier, mut limit) = if self.shared_cap.0 < self.requested.0 {
            self.shared_cap
        } else {
            self.requested
        };
        let mut bitrate = kind.ladder()[tier].ceiling;
        if let Some((rate, reason)) = self.screen_rate {
            // Round down to avoid retuning encoders for tiny estimate changes.
            bitrate = (rate / 100_000 * 100_000).max(64_000);
            if limit == VideoLimit::WithinTarget || reason == VideoLimit::TrafficBudget {
                limit = reason;
            }
        }
        (tier, bitrate, limit)
    }
}

impl Default for Demand {
    fn default() -> Self {
        Self {
            requested: (0, VideoLimit::ForwardingBacklog),
            wanted: 0,
            shared_cap: (usize::MAX, VideoLimit::WithinTarget),
            screen_rate: None,
        }
    }
}

fn rates(planned: &[Planned]) -> Vec<Vec<u64>> {
    planned
        .iter()
        .map(|p| p.choices.iter().map(|c| c.rate).collect())
        .collect()
}

/// The receiver's payload type, among its negotiated `pts`, for packets sent in
/// `sent`: the same format, else any AV1 format for AV1. An AV1 format's
/// level-idx states what its side receives (AV1 RTP §7.2), so it says nothing
/// about the stream a publisher sends.
fn receiver_pt(config: &CodecConfig, pts: &[Pt], sent: PayloadParams) -> Option<Pt> {
    let negotiated = |p: &&PayloadParams| pts.contains(&p.pt());
    let exact = config.match_params(sent).filter(negotiated);
    let av1 = || {
        let mut params = config.params().iter().filter(negotiated);
        params.find(|p| sent.spec().codec == Codec::Av1 && p.spec().codec == Codec::Av1)
    };
    exact.or_else(av1).map(|p| p.pt())
}

/// The mode a sender chose in `modes` for its video source at `mid`.
fn mode(modes: &[(Mid, Mode)], mid: Mid, kind: Kind) -> Mode {
    modes.iter().find(|(m, _)| *m == mid).map_or_else(
        || Mode::default_for(kind == Kind::Screen),
        |(_, mode)| *mode,
    )
}

fn forward(from: PeerId, source: Mid, kind: MediaKind, label: &'static str) -> Forward {
    Forward {
        from,
        source,
        kind,
        label,
        view: quality::View::default(),
        mid: None,
        open: false,
        stopping: false,
        unallocated_since: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use str0m::rtp::StreamTxQueueInfo;

    struct QueueSample {
        at: Instant,
        stalled: bool,
    }

    impl StreamTxQueueInfo for QueueSample {
        fn created_at(&self) -> Instant {
            self.at
        }

        fn byte_size(&self) -> usize {
            if self.stalled { 100_000 } else { 0 }
        }

        fn packet_count(&self) -> usize {
            usize::from(self.stalled)
        }

        fn first_unsent(&self) -> Option<Instant> {
            self.stalled.then_some(self.at - Duration::from_secs(1))
        }
    }

    async fn screen_with_two_viewers(room_bitrate: u64) -> Core {
        let address = SocketAddr::from(([127, 0, 0, 1], 0));
        let socket = Arc::new(UdpSocket::bind(address).await.unwrap());
        let config = Arc::new(Config {
            room_bitrate,
            ..Config::default()
        });
        let mut core = Core::new(config, socket, None, None).unwrap();
        let now = core.origin;
        let (admit, host, nonce) = ([1; 32], [2; 32], [3; 32]);
        let room = ([0; 16], rooms::verifier(&host));
        for id in 1..=3 {
            core.join(
                id,
                address.ip(),
                &nonce,
                Join {
                    room,
                    proof: rooms::prove(&admit, rooms::ADMIT_LABEL, &nonce),
                    host_proof: (id == 1).then(|| rooms::prove(&host, rooms::HOST_LABEL, &nonce)),
                    create: (id == 1).then_some((admit, host)),
                    decoders: Decoders::new(&[protocol::Codec::Av1]).unwrap(),
                    video_limits: true,
                    screen_rate: None,
                },
                mpsc::channel(16).0,
                now,
            );
        }
        let mid = Mid::from("screen");
        core.peers.get_mut(&1).unwrap().screens.push(mid);
        core.add_source(1, mid, MediaKind::Video);
        core
    }

    fn send(
        core: &mut Core,
        seq: u64,
        key: bool,
        payload: usize,
        millis: u64,
        stall_one_queue: bool,
    ) -> [(bool, bool); 2] {
        let now = core.origin;
        let room = core.peers[&1].room;
        let [hi, lo] = (seq as u16).to_be_bytes();
        let elapsed = Duration::from_millis(millis);
        let timestamp = millis * 90;
        let descriptor = if key {
            vec![0xc0, hi, lo, 0x80, 0, 0x3a, 0x40, 0]
        } else {
            vec![0xc1, hi, lo]
        };
        let layers = &mut core.peers.get_mut(&1).unwrap().sources[0]
            .video
            .as_mut()
            .unwrap()
            .layers;
        let frame = layers
            .packet(&descriptor, payload, timestamp, elapsed)
            .unwrap();
        let targets = Some((layers.generation(), layers.lowest()));
        core.quality(now + elapsed);
        let room = &mut core.rooms.get_mut(&room).unwrap().budget;
        [2, 3].map(|id| {
            let Some(peer) = core.peers.get_mut(&id) else {
                return (false, false);
            };
            let arrival = quality::Arrival {
                frame: Some(Some(frame)),
                video: true,
                seq,
                timestamp,
                marker: true,
                payload,
                cost: (payload + PACKET_OVERHEAD) as u64,
                bound: quality::QUEUE_BOUND,
                can_request: true,
                targets,
            };
            let (out, keyframe) = peer.forwards[0].view.admit(
                &arrival,
                Some(&QueueSample {
                    at: now + elapsed,
                    stalled: stall_one_queue && id == 2,
                }),
                peer.estimate,
                [&mut peer.budget, room],
                Some((&mut core.host_budget, VideoLimit::SfuHost)),
                now + elapsed,
            );
            (out.is_some(), keyframe)
        })
    }

    #[tokio::test]
    async fn the_remaining_viewer_keeps_receiving_across_frame_number_wrap() {
        let mut core = screen_with_two_viewers(12_000_000).await;
        for seq in 0..70_000u64 {
            if seq == 32_000 {
                core.remove(3, None);
            }
            let key = seq.is_multiple_of(300) || matches!(seq, 32_768 | 65_536);
            let delivered = send(&mut core, seq, key, 500, seq * 1000 / 30, false);
            assert_eq!(delivered[0], (true, false), "frame {seq}");
            if seq < 32_000 {
                assert_eq!(delivered[1], (true, false), "second viewer, frame {seq}");
            }
        }
    }

    #[tokio::test]
    async fn a_transient_room_share_dip_keeps_the_active_base_layer() {
        let mut core = screen_with_two_viewers(12_000).await;
        let now = core.origin;
        let forwarded = [(true, false); 2];
        let stopped = [(false, false); 2];
        assert_eq!(send(&mut core, 1, true, 1000, 0, false), forwarded);
        assert_eq!(send(&mut core, 2, false, 800, 50, false), forwarded);
        // The last window measured 14.4 kb/s per viewer against a 12 kb/s
        // room. The room bucket still has credit for both smaller frames.
        assert_eq!(send(&mut core, 3, false, 500, 1000, false), forwarded);
        // Both subscribers keep the chain as the estimate catches up.
        assert_eq!(send(&mut core, 4, false, 500, 2000, false), forwarded);

        let estimate = |core: &mut Core, bitrate| {
            for id in [2, 3] {
                core.peers.get_mut(&id).unwrap().estimate = bitrate;
            }
        };
        // A share that stays too small still stops forwarding.
        estimate(&mut core, 1000);
        assert_eq!(send(&mut core, 5, false, 500, 3000, false), forwarded);
        assert_eq!(send(&mut core, 6, false, 500, 4000, false), stopped);
        estimate(&mut core, INITIAL_ESTIMATE);
        assert_eq!(send(&mut core, 7, true, 500, 5000, false), forwarded);

        // During the next grace interval, one viewer's queue is too old and
        // the other viewer's packet costs more than the room bucket holds.
        estimate(&mut core, 1000);
        assert_eq!(send(&mut core, 8, false, 5000, 6000, true), stopped);
        for (id, limit) in [(2, VideoLimit::ForwardingBacklog), (3, VideoLimit::SfuRoom)] {
            let backlog = &mut core.peers.get_mut(&id).unwrap().forwards[0].view.backlog;
            backlog.tick(now + Duration::from_secs(6));
            assert_eq!(backlog.limit(), Some(limit));
        }
    }

    #[test]
    fn a_gap_in_a_requested_keyframe_has_one_early_retry() {
        let descriptor = include_str!("../tests/fixtures/chrome-l2t2-key.txt")
            .lines()
            .find(|line| line.starts_with("0 "))
            .unwrap()
            .split_whitespace()
            .nth(5)
            .unwrap();
        let start = dd::Layers::default()
            .packet(&hex::decode(descriptor).unwrap(), 1000, 0, Duration::ZERO)
            .unwrap();
        let mut middle = start;
        middle.start = false;
        let mut end = middle;
        end.end = true;

        for repair in [false, true] {
            let now = Instant::now();
            let mut requests = Keyframes::default();
            assert!(requests.regular(now));
            requests.sent(now);
            requests.packet(start, 10, 100, now);
            requests.packet(end, 10, 103, now + Duration::from_millis(420));
            assert!(!requests.retry(now + KEYFRAME_RETRY));
            let ready = now + Duration::from_millis(420) + KEYFRAME_REPAIR_GRACE;
            if repair {
                middle.late = true;
                requests.packet(middle, 10, 102, ready);
                requests.packet(middle, 10, 101, ready);
            }
            assert!(!requests.regular(ready));
            assert_eq!(requests.retry(ready), !repair);
            if !repair {
                requests.sent(ready);
                requests.packet(start, 20, 104, ready);
                requests.packet(end, 20, 106, ready);
                assert!(!requests.retry(ready + KEYFRAME_RETRY));
                assert!(requests.regular(now + KEYFRAME_INTERVAL));
            }
        }
    }

    #[test]
    fn screen_reservations_leave_room_for_a_camera_and_two_active_shares() {
        let usage = ScreenShare {
            screens: 1,
            reserved: 4_000_000,
        };
        assert_eq!(usage.rate(25_000_000), 20_555_556);
        let mut room = usage;
        room.reserve(usage);
        assert_eq!(room.rate(25_000_000), 8_055_556);
        assert_eq!(room.rate(3_000_000), 0);
    }

    #[test]
    fn screen_budget_leaves_wire_headroom_and_keeps_the_negotiated_payload_ceiling() {
        let configured = (112_000_000, VideoLimit::SfuViewer);
        for encoder in [
            protocol::LEGACY_MAX_SCREEN_BITRATE,
            protocol::MAX_SCREEN_BITRATE,
        ] {
            let (probe, cap) = screen_budget(configured, 112_000_000, encoder);
            assert!(probe > encoder);
            assert_eq!(cap, (encoder, VideoLimit::WithinTarget));
        }
        let (_, cap) = screen_budget(
            (0, VideoLimit::TrafficBudget),
            112_000_000,
            protocol::MAX_SCREEN_BITRATE,
        );
        assert_eq!(cap, (0, VideoLimit::TrafficBudget));
    }

    #[test]
    fn screen_geometry_and_path_rate_are_independent() {
        let mut shared = Demand::default();
        let mut layered = Demand::default();
        for (demand, single_layer) in [(&mut shared, true), (&mut layered, false)] {
            demand.request(2, VideoLimit::WithinTarget);
            assert_eq!(demand.cap(Kind::Screen).1, 8_000_000);
            demand.screen_rate((23_031_000, VideoLimit::SfuViewer), single_layer);
            assert_eq!(
                demand.cap(Kind::Screen),
                (2, 23_000_000, VideoLimit::SfuViewer)
            );
            demand.screen_rate((9_000_000, VideoLimit::ReceiverBandwidth), single_layer);
        }
        assert_eq!(
            shared.cap(Kind::Screen),
            (2, 9_000_000, VideoLimit::ReceiverBandwidth)
        );
        assert_eq!(
            layered.cap(Kind::Screen),
            (2, 23_000_000, VideoLimit::SfuViewer)
        );
    }

    #[test]
    fn a_lowered_demand_keeps_what_the_mode_keeps() {
        let mut demand = Demand::default();
        demand.request(0, VideoLimit::ForwardingBacklog);
        demand.wanted = 3;
        assert_eq!(demand.picture(Kind::Screen, 0, false), (2160, 15));
        assert_eq!(demand.picture(Kind::Screen, 0, true), (720, 60));
        demand.wanted = 0;
        assert_eq!(demand.picture(Kind::Screen, 0, false), (720, 15));
    }

    fn av1(pt: u8, profile: u8, level_idx: u8) -> PayloadParams {
        let format = FormatParams {
            profile: Some(profile),
            level_idx: Some(level_idx),
            ..FormatParams::default()
        };
        let spec = str0m::format::CodecSpec {
            codec: Codec::Av1,
            clock_rate: Frequency::NINETY_KHZ,
            channels: None,
            format,
        };
        PayloadParams::new(pt.into(), None, spec)
    }

    #[test]
    fn av1_goes_to_the_receivers_av1_format_at_any_level() {
        let config = CodecConfig::new_from_payload_params(vec![av1(45, 0, 5), av1(47, 0, 9)]);
        let (both, firefox) = ([45.into(), 47.into()], [47.into()]);
        assert_eq!(receiver_pt(&config, &both, av1(35, 0, 5)), Some(45.into()));
        assert_eq!(receiver_pt(&config, &both, av1(35, 0, 9)), Some(47.into()));
        assert_eq!(
            receiver_pt(&config, &firefox, av1(35, 0, 5)),
            Some(47.into())
        );
        assert_eq!(
            receiver_pt(&config, &[], av1(35, 0, 5)),
            None,
            "not negotiated"
        );
    }
}
