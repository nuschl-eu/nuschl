// SPDX-License-Identifier: EUPL-1.2
//! Integration surfaces ([`nuschl_core::integration`]): the cards a bot
//! publishes over plugin data. The client keeps the newest revision per
//! sender and surface, drops it when the sender's presence goes, and sends a
//! press back to the exact presence that drew it.
//!
//! The frontend draws a closed set of nodes with native widgets. The SDK
//! handles the kit's reserved data IDs internally.
use super::{
    Client,
    plugin::{MAX_KIT_REQUESTS, ReceivedPluginData},
};
use crate::server::{ServerState, Status};
use nuschl_core::integration::{Icon, KIT_ACTION_DATA_ID, Surface};
use nuschl_protocol::plugin::{Payload, Refusal};
use std::collections::VecDeque;

/// Surfaces kept per server; the oldest is dropped beyond this.
pub const MAX_SURFACES: usize = 64;

/// How long after pressing a card's web control its answer may arrive.
const WEB_REQUEST_MS: u64 = 30_000;

#[derive(Clone, Debug)]
struct PageRequest {
    request: u64,
    sender: u32,
    instance: u64,
    key: u32,
    expires: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Kit {
    next_key: u32,
    pages: VecDeque<PageRequest>,
    // Latest withdrawals, keyed by presence and surface.
    withdrawn: VecDeque<((u32, u64, u32), u64)>,
}

impl ServerState {
    pub(super) fn clear_surfaces(&mut self) {
        self.surfaces.clear();
        self.kit = Kit::default();
    }

    pub(super) fn forget_surfaces(&mut self, sender: u32) {
        self.surfaces.retain(|entry| entry.sender != sender);
        self.kit
            .withdrawn
            .retain(|((session, ..), _)| *session != sender);
        self.kit.pages.retain(|page| page.sender != sender);
    }

    pub(super) fn cancel_page(&mut self, request: u64) {
        self.kit.pages.retain(|page| page.request != request);
    }
}

/// One surface as its sender's presence announced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceivedSurface {
    pub sender: u32,
    pub sender_instance: u64,
    /// The sender's registered account, when the server gave one; a stable
    /// key for a UI's dismissal across sessions.
    pub sender_user_id: Option<u32>,
    pub surface: Surface,
    /// The client's monotonic clock when this revision arrived, for progress
    /// interpolation ([`Client::now_ms`]).
    pub received_ms: u64,
}

impl ReceivedSurface {
    fn live(&self, server: &ServerState) -> bool {
        server
            .users
            .get(&self.sender)
            .is_some_and(|user| user.instance == self.sender_instance)
    }
}

impl Client {
    /// The surfaces a current sender announced on server `index`, newest
    /// revision per `(sender, surface id)`.
    pub fn surfaces(&self, index: usize) -> Vec<&ReceivedSurface> {
        let Some(server) = self.servers.get(index) else {
            return Vec::new();
        };
        if server.status != Status::Connected {
            return Vec::new();
        }
        let mut surfaces: Vec<&ReceivedSurface> = server
            .surfaces
            .iter()
            .filter(|surface| surface.live(server))
            .collect();
        surfaces.sort_by_key(|surface| (surface.sender, surface.surface.id));
        surfaces
    }

    /// Presses `control` on the surface `id` that `sender` announced at
    /// `revision`. Only enabled remote controls on the live revision can send
    /// a press. The desktop handles the headphones control locally.
    pub fn press_surface(
        &mut self,
        index: usize,
        sender: u32,
        sender_instance: u64,
        id: u32,
        revision: u64,
        control: u8,
    ) -> Result<(), Refusal> {
        let now = self.now_ms();
        let server = self.servers.get_mut(index).ok_or(Refusal::NotConnected)?;
        if server.status != Status::Connected {
            return Err(Refusal::NotConnected);
        }
        let entry = server
            .surfaces
            .iter()
            .find(|entry| {
                entry.sender == sender
                    && entry.sender_instance == sender_instance
                    && entry.surface.id == id
                    && entry.surface.revision == revision
            })
            .filter(|entry| entry.live(server))
            .ok_or(Refusal::NotConnected)?;
        let button = entry
            .surface
            .button(control)
            .filter(|button| button.enabled && button.icon != Icon::Headphones)
            .ok_or_else(|| Refusal::Unavailable("This card control is unavailable.".into()))?;
        let web = button.icon == Icon::Web;
        let key = server.kit.next_key;
        server.kit.next_key = key.wrapping_add(1);
        let action = entry.surface.action(control, key);
        let payload = Payload::new(KIT_ACTION_DATA_ID.to_owned(), action.encode())
            .map_err(Refusal::Payload)?;
        let request = self.send_payload(index, &[(sender, sender_instance)], payload)?;
        self.plugin_data.kit_request(request);
        if web {
            let pages = &mut self.servers[index].kit.pages;
            pages.retain(|page| now <= page.expires);
            if pages.len() == MAX_KIT_REQUESTS {
                pages.pop_front();
            }
            pages.push_back(PageRequest {
                request,
                sender,
                instance: sender_instance,
                key,
                expires: now.saturating_add(WEB_REQUEST_MS),
            });
        }
        Ok(())
    }

    /// A page link a bot sent in answer to one of its card's web controls. The
    /// client hands it to the platform to open; it opens nothing without a
    /// press that just asked this sender for it.
    pub(super) fn kit_link(&mut self, index: usize, data: &ReceivedPluginData) {
        let Ok((key, url)) = nuschl_core::integration::decode_link(data.payload.data()) else {
            return;
        };
        let pages = &mut self.servers[index].kit.pages;
        let Some(position) = pages.iter().position(|page| {
            page.sender == data.sender
                && page.instance == data.sender_instance
                && page.key == key
                && self.now_ms <= page.expires
        }) else {
            return;
        };
        pages.remove(position);
        self.updates.push(crate::Update::Link(url.to_owned()));
    }

    /// A surface from the server's current connection.
    pub(super) fn kit_surface(&mut self, index: usize, data: &ReceivedPluginData) {
        let Ok(surface) = Surface::decode(data.payload.data()) else {
            return;
        };
        let server = &mut self.servers[index];
        let own = server.own_session;
        if server
            .users
            .get(&data.sender)
            .is_none_or(|user| user.instance != data.sender_instance || Some(user.session) == own)
        {
            return;
        }
        let key = (data.sender, data.sender_instance, surface.id);
        let withdrawn = &mut server.kit.withdrawn;
        if let Some(position) = withdrawn.iter().position(|(id, _)| *id == key) {
            if surface.revision <= withdrawn[position].1 {
                return;
            }
            withdrawn.remove(position);
        }
        let cards = &mut server.surfaces;
        if let Some(position) = cards
            .iter()
            .position(|entry| (entry.sender, entry.sender_instance, entry.surface.id) == key)
        {
            if surface.revision <= cards[position].surface.revision {
                return;
            }
            cards.remove(position);
        }
        if surface.nodes.is_empty() {
            if withdrawn.len() == MAX_SURFACES {
                withdrawn.pop_front();
            }
            withdrawn.push_back((key, surface.revision));
            return;
        }
        // Revisions go to the back, preserving arrival order even within a batch.
        if cards.len() == MAX_SURFACES {
            cards.remove(0);
        }
        cards.push(ReceivedSurface {
            sender: data.sender,
            sender_instance: data.sender_instance,
            sender_user_id: data.sender_user_id,
            surface,
            received_ms: self.now_ms,
        });
    }

    /// The client's monotonic clock, as last set by the platform.
    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }
}
